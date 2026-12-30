//! Broadcast audio and PES events an import rides out without losing the rest of the program:
//! ADTS frames of several raw data blocks, E-AC-3 substreams, MP3 on an MPEG audio stream type,
//! Opus behind another registration, padding PES, and private PES whose PTS are opaque.

use std::time::Duration;

use super::catalog::Ext;
use super::fixture::{Mux, clock_field, pes_bare, pes_with};
use crate::catalog::Stream;
use crate::codec::aac::adts;
use moq_net::Timestamp;

const PMT_PID: u16 = 0x20;
const AUDIO_PID: u16 = 0x101;
const OTHER_PID: u16 = 0x102;

/// A program of `(stream_type, pid, descriptors)`, clocked by the first stream's PID.
fn program(streams: &[(u8, u16, &[u8])]) -> Mux {
	let mut mux = Mux::default();
	mux.pat(&[(1, PMT_PID)]).pmt_with(PMT_PID, 1, streams[0].1, streams, 0);
	mux
}

/// A PES on `pid` presenting at `pts` (90 kHz).
fn pes(mux: &mut Mux, pid: u16, pts: u64, payload: &[u8]) {
	mux.whole(pid, &pes_with(0xc0, 0x84, 0x80, &clock_field(0b0010, pts), 0, payload));
}

/// One AAC-LC, 48 kHz stereo ADTS frame holding `blocks`, protected (with the position table and
/// a CRC after each block) or not.
fn adts_frame(blocks: &[&[u8]], protected: bool) -> Vec<u8> {
	let count = blocks.len();
	let table = match protected {
		true => 2 * count,
		false => 0,
	};
	let crcs = if protected && count > 1 { 2 * count } else { 0 };
	let body: usize = blocks.iter().map(|block| block.len()).sum();
	let mut frame = adts::write_header(2, 48_000, 2, table + body + crcs).unwrap().to_vec();
	frame[6] = (frame[6] & !3) | (count as u8 - 1);
	if protected {
		frame[1] &= !1;
		let mut position = 0;
		for block in &blocks[..count - 1] {
			position += block.len() + 2;
			frame.extend_from_slice(&(position as u16).to_be_bytes());
		}
		frame.extend_from_slice(&[0xc0, 0xc0]);
	}
	for block in blocks {
		frame.extend_from_slice(block);
		if protected && count > 1 {
			frame.extend_from_slice(&[0xcc, 0xcc]);
		}
	}
	frame
}

/// One MPEG-2 Layer II frame (8 kbps, 16 kHz, mono: 72 bytes) filled with `fill`.
fn mp2_frame(fill: u8) -> Vec<u8> {
	let mut frame = vec![0xFF, 0xF5, 0x18, 0xC0];
	frame.resize(72, fill);
	frame
}

/// One MPEG-1 Layer III frame (128 kbps, 44.1 kHz: 417 bytes).
fn mp3_frame() -> Vec<u8> {
	let mut frame = vec![0xFF, 0xFB, 0x90, 0x44];
	frame.resize(417, 0x00);
	frame
}

/// One E-AC-3 sync frame of 128 bytes (48 kHz, 6 blocks, 3/2 + LFE) of substream `id`, dependent
/// or independent, filled with `fill`.
fn eac3_frame(dependent: bool, id: u8, fill: u8) -> Vec<u8> {
	let mut frame = vec![0x0B, 0x77, u8::from(dependent) << 6 | id << 3, 63, 0x3F, 0x80];
	frame.resize(128, fill);
	frame
}

/// One AC-3 sync frame of 128 bytes (48 kHz, 32 kbps, bsid 8, 3/2 + LFE) filled with `fill`.
fn ac3_frame(fill: u8) -> Vec<u8> {
	let mut frame = vec![0x0B, 0x77, 0x00, 0x00, 0x00, 0x40, 0xE1];
	frame.resize(128, fill);
	frame
}

/// A PID or language must be visible from the first snapshot through the last one
/// offering the live rendition, even when the PMT withdraws the stream.
#[kio::test]
async fn first_catalog_identifies_lazy_audio() {
	for (kind, frame) in [
		(0x0f, adts_frame(&[&[0x30; 8]], false)),
		(0x04, mp2_frame(1)),
		(0x81, ac3_frame(1)),
		(0x87, eac3_frame(false, 0, 1)),
	] {
		let mut mux = program(&[(kind, AUDIO_PID, b"\x0a\x04eng\0")]);
		pes(&mut mux, AUDIO_PID, 90_000, &frame.repeat(3));
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = crate::catalog::Producer::new(
			&mut broadcast,
			crate::catalog::Config::default().with_catalog(crate::catalog::hang::Catalog::<Ext>::default()),
		)
		.unwrap();
		// Read in order. A live-edge consumer can skip the split snapshot.
		let track = broadcast
			.consume()
			.track(crate::catalog::CatalogFormat::Hang.track())
			.unwrap();
		let mut reader = hang::catalog::Consumer::<Ext>::new(track, Duration::from_secs(1));
		assert!(reader.poll_next(&kio::Waiter::noop()).is_pending());
		let mut import = super::Import::new(broadcast, catalog.reserve());
		import.decode_at(&mux.bytes(), None).unwrap();
		let first = reader.next().await.unwrap().unwrap().value;
		let name = first.audio.renditions.keys().next().unwrap();
		let entry = &first.ext.mpegts.tracks[name];
		assert_eq!(entry.pid, AUDIO_PID);
		assert_eq!(entry.descriptors[0].tag, 0x0a);
		assert_eq!(entry.descriptors[0].data, &b"eng\0"[..]);
		assert_eq!(first.audio.renditions[name].lang.as_deref(), Some("en"), "{kind:#04x}");

		let offset = mux.bytes().len();
		mux.pmt_at(1, PMT_PID, 1, AUDIO_PID, &[], 0);
		import.decode_at(&mux.bytes()[offset..], None).unwrap();
		let mut retired = false;
		while let std::task::Poll::Ready(next) = reader.poll_next(&kio::Waiter::noop()) {
			let snapshot = next.unwrap().unwrap().value;
			let finished = snapshot.audio.renditions[name].end.is_some();
			let carried = snapshot.ext.mpegts.tracks.get(name);
			assert_eq!(carried, (!finished).then_some(entry), "{kind:#04x}");
			retired |= finished;
		}
		assert!(retired);
	}
}

/// An imported program, its catalog carrying the `mpegts` section.
struct Imported {
	consumer: moq_net::broadcast::Consumer,
	catalog: crate::catalog::Producer<Ext>,
	import: super::Import<Ext>,
}

fn import(data: &[u8]) -> Imported {
	import_chunks(&[data])
}

fn import_chunks(chunks: &[&[u8]]) -> Imported {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let catalog = crate::catalog::Producer::new(
		&mut broadcast,
		crate::catalog::Config::default().with_catalog(crate::catalog::hang::Catalog::<Ext>::default()),
	)
	.unwrap();
	let mut import = super::Import::new(broadcast, catalog.reserve());
	for chunk in chunks {
		import.decode_at(chunk, None).unwrap();
	}
	import.finish_in_place().unwrap();
	Imported {
		consumer,
		catalog,
		import,
	}
}

impl Imported {
	/// The codecs of the audio renditions in the catalog, sorted.
	fn codecs(&self) -> Vec<String> {
		let mut codecs: Vec<_> = self
			.catalog
			.snapshot()
			.audio
			.renditions
			.values()
			.map(|config| config.codec.to_string())
			.collect();
		codecs.sort();
		codecs
	}

	/// Every frame of the audio rendition of `codec`.
	async fn frames(&self, codec: &str) -> Vec<crate::container::Frame> {
		let snapshot = self.catalog.snapshot();
		let (name, _) = snapshot
			.audio
			.renditions
			.iter()
			.find(|(_, config)| config.codec.to_string() == codec)
			.expect("the rendition");
		let track = self
			.consumer
			.track(name)
			.unwrap()
			.subscribe(crate::container::test_util::live(Duration::from_secs(30)))
			.await
			.unwrap();
		let mut reader =
			crate::container::Consumer::new(track, crate::catalog::hang::Wire::legacy(crate::container::Kind::Audio));
		let mut frames = Vec::new();
		while let Ok(Ok(Some(frame))) = kio::clock::timeout(Duration::from_millis(50), reader.read_frame()).await {
			frames.push(frame);
		}
		frames
	}

	fn stats(&self, pid: u16) -> super::stats::Stream {
		self.import.stats().streams.get(&pid).cloned().unwrap_or_default()
	}
}

/// `micros` after one second, the PTS of 90 000 every test starts at.
fn at(micros: u64) -> Timestamp {
	Timestamp::from_micros(1_000_000 + micros).unwrap()
}

/// A protected ADTS frame of several raw data blocks publishes each block as an AAC frame of its
/// own, without the CRCs, 1024 samples apart.
#[tokio::test(start_paused = true)]
async fn adts_blocks_publish_one_frame_each() {
	let blocks: Vec<Vec<u8>> = (1..=6u8).map(|k| vec![k * 0x10; usize::from(k) + 4]).collect();
	let frames: Vec<u8> = blocks
		.chunks(2)
		.flat_map(|pair| adts_frame(&[&pair[0], &pair[1]], true))
		.collect();
	let mut mux = program(&[(0x0f, AUDIO_PID, &[])]);
	pes(&mut mux, AUDIO_PID, 90_000, &frames);

	let imported = import(&mux.bytes());
	let published = imported.frames("mp4a.40.2").await;
	let payloads: Vec<_> = published.iter().map(|frame| frame.payload.to_vec()).collect();
	assert_eq!(payloads, blocks);
	for (k, frame) in published.iter().enumerate() {
		let expected = at(k as u64 * 1024 * 1_000_000 / 48_000);
		let error = frame
			.timestamp
			.as_micros()
			.unwrap()
			.abs_diff(expected.as_micros().unwrap());
		assert!(error <= 1, "block {k} at {:?}, not {expected:?}", frame.timestamp);
	}
}

/// Nothing says where each raw data block of an unprotected ADTS frame begins, so its PID is
/// refused, rather than published as one frame or scanned until the import gives up. The
/// program's other audio carries on.
#[tokio::test(start_paused = true)]
async fn unprotected_adts_blocks_refuse_only_their_pid() {
	let frame = adts_frame(&[&[0x10; 6], &[0x20; 6]], false);
	let mut mux = program(&[(0x0f, AUDIO_PID, &[]), (0x03, OTHER_PID, &[])]);
	for i in 0..4 {
		pes(
			&mut mux,
			AUDIO_PID,
			90_000 + i * 3_840,
			&[frame.as_slice(), &frame].concat(),
		);
		pes(
			&mut mux,
			OTHER_PID,
			90_000 + i * 12_960,
			&[mp2_frame(1), mp2_frame(2)].concat(),
		);
	}

	let imported = import(&mux.bytes());
	assert_eq!(imported.codecs(), ["mp2"]);
	assert_eq!(imported.stats(AUDIO_PID).refused, 1);
	assert_eq!(imported.frames("mp2").await.len(), 8);
}

/// One unprotected multi-block ADTS frame that a scan finds after damage, followed by a frame of
/// the stream's own shape, is a chance header rather than the stream: the PID carries on.
#[tokio::test(start_paused = true)]
async fn a_lone_unprotected_adts_candidate_keeps_its_pid() {
	let frame = adts_frame(&[&[0x10; 8]], false);
	let lone = adts_frame(&[&[0x10; 6], &[0x20; 6]], false);
	let mut mux = program(&[(0x0f, AUDIO_PID, &[])]);
	pes(&mut mux, AUDIO_PID, 90_000, &[frame.as_slice(), &frame].concat());
	pes(
		&mut mux,
		AUDIO_PID,
		90_000 + 3_840,
		&[&[0x00][..], &lone, &frame, &frame, &frame].concat(),
	);
	pes(
		&mut mux,
		AUDIO_PID,
		90_000 + 4 * 3_840,
		&[frame.as_slice(), &frame].concat(),
	);

	let imported = import(&mux.bytes());
	assert_eq!(imported.stats(AUDIO_PID).refused, 0);
	assert_eq!(imported.codecs(), ["mp4a.40.2"]);
	assert!(imported.frames("mp4a.40.2").await.len() >= 6);
}

/// MP3 on an MPEG audio stream type (0x03 names every layer) refuses its PID once two of its frames
/// line up, rather than scanning past the resync budget and ending the import. The program's other
/// audio carries on.
#[tokio::test(start_paused = true)]
async fn mp3_on_an_mpeg_audio_stream_type_refuses_only_its_pid() {
	// Well past the resync budget in all.
	let mp3 = mp3_frame();
	let mut mux = program(&[(0x03, AUDIO_PID, &[]), (0x0f, OTHER_PID, &[])]);
	let aac = adts_frame(&[&[0x30; 8]], false);
	for i in 0..50 {
		pes(&mut mux, AUDIO_PID, 90_000 + i * 4 * 2_351, &mp3.repeat(4));
		pes(&mut mux, OTHER_PID, 90_000 + i * 1_920, &aac);
	}

	let imported = import(&mux.bytes());
	assert_eq!(imported.codecs(), ["mp4a.40.2"]);
	assert_eq!(imported.stats(AUDIO_PID).refused, 1);
	assert_eq!(imported.frames("mp4a.40.2").await.len(), 50);
}

/// A mux sending one MP3 frame per PES refuses its PID all the same: the second frame, in the next
/// PES, confirms the first.
#[tokio::test(start_paused = true)]
async fn mp3_one_frame_per_pes_refuses_only_its_pid() {
	let mut mux = program(&[(0x03, AUDIO_PID, &[]), (0x0f, OTHER_PID, &[])]);
	let aac = adts_frame(&[&[0x30; 8]], false);
	// 200 frames, past the resync budget.
	for i in 0..200 {
		pes(&mut mux, AUDIO_PID, 90_000 + i * 2_351, &mp3_frame());
		pes(&mut mux, OTHER_PID, 90_000 + i * 1_920, &aac);
	}

	let imported = import(&mux.bytes());
	assert_eq!(imported.codecs(), ["mp4a.40.2"]);
	assert_eq!(imported.stats(AUDIO_PID).refused, 1);
}

/// An E-AC-3 stream without the independent substream 0 its spec requires carries nothing, so its PID
/// is refused once a resync budget of frames passes, rather than holding the catalog back forever.
#[tokio::test(start_paused = true)]
async fn eac3_without_substream_zero_refuses_only_its_pid() {
	let mut mux = program(&[(0x87, AUDIO_PID, &[]), (0x0f, OTHER_PID, &[])]);
	let aac = adts_frame(&[&[0x30; 8]], false);
	let unit = [eac3_frame(false, 1, 0x30), eac3_frame(true, 1, 0x40)].concat();
	// 300 units of 256 bytes, past the budget.
	for i in 0..300 {
		pes(&mut mux, AUDIO_PID, 90_000 + i * 2_880, &unit);
		pes(&mut mux, OTHER_PID, 90_000 + i * 1_920, &aac);
	}

	let imported = import(&mux.bytes());
	assert_eq!(imported.codecs(), ["mp4a.40.2"]);
	assert_eq!(imported.stats(AUDIO_PID).refused, 1);
}

/// A DVB AC-3 descriptor labelling a pure E-AC-3 stream carries none of its frames, so its PID is
/// refused once a resync budget of them passes, rather than ending the import.
#[tokio::test(start_paused = true)]
async fn eac3_under_a_dvb_ac3_descriptor_refuses_only_its_pid() {
	const DVB_AC3: &[u8] = &[0x6a, 0x01, 0x00];
	let mut mux = program(&[(0x06, AUDIO_PID, DVB_AC3), (0x0f, OTHER_PID, &[])]);
	let aac = adts_frame(&[&[0x30; 8]], false);
	for i in 0..300 {
		pes(
			&mut mux,
			AUDIO_PID,
			90_000 + i * 2_880,
			&eac3_frame(false, 0, 0x10).repeat(2),
		);
		pes(&mut mux, OTHER_PID, 90_000 + i * 1_920, &aac);
	}

	let imported = import(&mux.bytes());
	assert_eq!(imported.codecs(), ["mp4a.40.2"]);
	assert_eq!(imported.stats(AUDIO_PID).refused, 1);
}

/// While a pure E-AC-3 stream under a DVB AC-3 descriptor runs down its budget, its catalog
/// reservation is released, so the program's other tracks are listed without waiting for it.
#[tokio::test(start_paused = true)]
async fn eac3_under_a_dvb_ac3_descriptor_withholds_no_catalog() {
	const DVB_AC3: &[u8] = &[0x6a, 0x01, 0x00];
	let mut mux = program(&[(0x06, AUDIO_PID, DVB_AC3), (0x0f, OTHER_PID, &[])]);
	let aac = adts_frame(&[&[0x30; 8]], false);
	// Well short of the budget.
	for i in 0..20 {
		pes(
			&mut mux,
			AUDIO_PID,
			90_000 + i * 2_880,
			&eac3_frame(false, 0, 0x10).repeat(2),
		);
		pes(&mut mux, OTHER_PID, 90_000 + i * 1_920, &aac);
	}

	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let catalog = crate::catalog::Producer::new(
		&mut broadcast,
		crate::catalog::Config::default().with_catalog(crate::catalog::hang::Catalog::<Ext>::default()),
	)
	.unwrap();
	let mut import = super::Import::new(broadcast, catalog.reserve());
	import.decode_at(&mux.bytes(), None).unwrap();

	let track = consumer.track(crate::catalog::CatalogFormat::Hang.track()).unwrap();
	let mut reader = crate::catalog::hang::Consumer::<Ext>::new(track);
	let published = kio::clock::timeout(Duration::from_millis(50), reader.next())
		.await
		.expect("the catalog was published")
		.unwrap()
		.expect("a catalog");
	let codecs: Vec<_> = published
		.value
		.audio
		.renditions
		.values()
		.map(|config| config.codec.to_string())
		.collect();
	assert_eq!(codecs, ["mp4a.40.2"]);
}

/// A 7.1 stream under a DVB AC-3 descriptor whose first AC-3 core is damaged resyncs on the
/// E-AC-3 dependent substream after it. Skipping that substream keeps the catalog withheld, so the
/// first catalog lists the AC-3 track rather than the program without it.
#[tokio::test(start_paused = true)]
async fn a_damaged_first_ac3_core_withholds_the_catalog_until_the_core() {
	const DVB_AC3: &[u8] = &[0x6a, 0x01, 0x00];
	let mut mux = program(&[(0x06, AUDIO_PID, DVB_AC3), (0x0f, OTHER_PID, &[])]);
	let aac = adts_frame(&[&[0x30; 8]], false);
	pes(&mut mux, OTHER_PID, 90_000, &aac);
	pes(
		&mut mux,
		AUDIO_PID,
		90_000,
		&[vec![0x00; 128], eac3_frame(true, 0, 0x20)].concat(),
	);
	// The next core arrives split over two PES. Its header confirms the substream, and the core
	// itself waits for the rest of its bytes.
	let core = ac3_frame(0x01);
	pes(&mut mux, AUDIO_PID, 92_880, &core[..64]);
	// The frame after it confirms the first AAC frame, which configures the AAC track.
	pes(&mut mux, OTHER_PID, 91_920, &aac);
	let skipped = mux.bytes();
	pes(
		&mut mux,
		AUDIO_PID,
		92_880,
		&[&core[64..], &eac3_frame(true, 0, 0x21)].concat(),
	);
	for i in 2..5 {
		pes(
			&mut mux,
			AUDIO_PID,
			92_880 + (i - 1) * 2_880,
			&[ac3_frame(i as u8), eac3_frame(true, 0, 0x20)].concat(),
		);
		pes(&mut mux, OTHER_PID, 90_000 + i * 1_920, &aac);
	}
	let all = mux.bytes();

	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let catalog = crate::catalog::Producer::new(
		&mut broadcast,
		crate::catalog::Config::default().with_catalog(crate::catalog::hang::Catalog::<Ext>::default()),
	)
	.unwrap();
	let mut import = super::Import::new(broadcast, catalog.reserve());
	let track = consumer.track(crate::catalog::CatalogFormat::Hang.track()).unwrap();
	let mut reader = crate::catalog::hang::Consumer::<Ext>::new(track);

	import.decode_at(&skipped, None).unwrap();
	assert!(
		kio::clock::timeout(Duration::from_millis(50), reader.next())
			.await
			.is_err(),
		"no catalog before the AC-3 track is configured"
	);

	import.decode_at(&all[skipped.len()..], None).unwrap();
	let published = kio::clock::timeout(Duration::from_millis(50), reader.next())
		.await
		.expect("the catalog was published")
		.unwrap()
		.expect("a catalog");
	let mut codecs: Vec<_> = published
		.value
		.audio
		.renditions
		.values()
		.map(|config| config.codec.to_string())
		.collect();
	codecs.sort();
	assert_eq!(codecs, ["ac-3", "mp4a.40.2"]);
}

/// A DVB AC-3 descriptor labelling a 7.1 stream, an AC-3 core extended by an E-AC-3 dependent
/// substream, carries the AC-3 core and passes over the substream, rather than ending the import.
#[tokio::test(start_paused = true)]
async fn ac3_core_under_a_dvb_ac3_descriptor_carries_the_core() {
	const DVB_AC3: &[u8] = &[0x6a, 0x01, 0x00];
	let mut mux = program(&[(0x06, AUDIO_PID, DVB_AC3)]);
	let mut expected = Vec::new();
	// Past the resync budget, which a scan for AC-3 sync would exhaust.
	for i in 0..300u64 {
		let core = ac3_frame(i as u8);
		pes(
			&mut mux,
			AUDIO_PID,
			90_000 + i * 2_880,
			&[core.clone(), eac3_frame(true, 0, 0x20)].concat(),
		);
		expected.push(core);
	}

	let imported = import(&mux.bytes());
	assert_eq!(
		imported.stats(AUDIO_PID).resyncs,
		0,
		"the substream doesn't read as lost sync"
	);
	assert_eq!(imported.stats(AUDIO_PID).refused, 0);
	let snapshot = imported.catalog.snapshot();
	let config = snapshot.audio.renditions.values().next().expect("the AC-3 track");
	assert_eq!(config.channel_count, 6);
	let published = imported.frames("ac-3").await;
	let payloads: Vec<_> = published.iter().map(|frame| frame.payload.to_vec()).collect();
	assert_eq!(payloads, expected);
	assert_eq!(
		published[1].timestamp,
		at(32_000),
		"the substream doesn't move the clock"
	);
}

/// E-AC-3's dependent substreams (7.1 and up) and additional programs are passed over whole: the
/// track carries independent substream 0, which plays alone, at its own pace.
#[tokio::test(start_paused = true)]
async fn eac3_carries_independent_substream_zero() {
	let mut mux = program(&[(0x87, AUDIO_PID, &[])]);
	let mut expected = Vec::new();
	for i in 0..4u8 {
		let core = eac3_frame(false, 0, 0x10 + i);
		let unit = [
			core.clone(),
			eac3_frame(true, 0, 0x20 + i),
			eac3_frame(false, 1, 0x30 + i),
		]
		.concat();
		pes(&mut mux, AUDIO_PID, 90_000 + u64::from(i) * 2_880, &unit);
		expected.push(core);
	}

	let imported = import(&mux.bytes());
	assert_eq!(imported.stats(AUDIO_PID).resyncs, 0, "no substream reads as lost sync");
	let snapshot = imported.catalog.snapshot();
	let config = snapshot.audio.renditions.values().next().expect("the E-AC-3 track");
	assert_eq!(config.channel_count, 6);
	let published = imported.frames("ec-3").await;
	let payloads: Vec<_> = published.iter().map(|frame| frame.payload.to_vec()).collect();
	assert_eq!(payloads, expected);
	let times: Vec<_> = published.iter().map(|frame| frame.timestamp).collect();
	assert_eq!(times, [at(0), at(32_000), at(64_000), at(96_000)]);
}

/// An E-AC-3 stream whose independent substream 0 is an AC-3 frame, extended by an E-AC-3 dependent
/// substream (another 7.1 layout), carries the AC-3 core.
#[tokio::test(start_paused = true)]
async fn eac3_carries_an_ac3_core() {
	let mut mux = program(&[(0x87, AUDIO_PID, &[])]);
	let mut expected = Vec::new();
	for i in 0..4u8 {
		let core = ac3_frame(0x10 + i);
		pes(
			&mut mux,
			AUDIO_PID,
			90_000 + u64::from(i) * 2_880,
			&[core.clone(), eac3_frame(true, 0, 0x20)].concat(),
		);
		expected.push(core);
	}

	let imported = import(&mux.bytes());
	assert_eq!(imported.stats(AUDIO_PID).resyncs, 0);
	let payloads: Vec<_> = imported
		.frames("ec-3")
		.await
		.iter()
		.map(|frame| frame.payload.to_vec())
		.collect();
	assert_eq!(payloads, expected);
}

/// Opus is found by its registration descriptor wherever it sits, not only when it is the first.
#[tokio::test(start_paused = true)]
async fn opus_registration_behind_another() {
	let descriptors = [
		0x05, 4, b'H', b'D', b'M', b'V', // a mux's own registration first
		0x05, 4, b'O', b'p', b'u', b's', 0x7f, 2, 0x80, 0x02,
	];
	let mut mux = program(&[(0x06, AUDIO_PID, &descriptors)]);
	pes(&mut mux, AUDIO_PID, 90_000, &[0x7f, 0xe0, 3, 0xf8, 0xff, 0xfe]);

	let imported = import(&mux.bytes());
	assert_eq!(imported.codecs(), ["opus"]);
	assert_eq!(imported.frames("opus").await.len(), 1);
}

/// A padding PES between two that split a frame is filler: the frame joins across it.
#[tokio::test(start_paused = true)]
async fn padding_pes_on_an_audio_pid_is_passed_over() {
	let frames: Vec<Vec<u8>> = (1..=3u8).map(|k| adts_frame(&[&[k * 0x10; 40]], false)).collect();
	let joined = frames.concat();
	let cut = frames[0].len() + 20;
	let mut mux = program(&[(0x0f, AUDIO_PID, &[])]);
	pes(&mut mux, AUDIO_PID, 90_000, &joined[..cut]);
	mux.whole(AUDIO_PID, &pes_bare(0xbe, &[0xff; 64]));
	pes(&mut mux, AUDIO_PID, 90_000 + 2 * 1_920, &joined[cut..]);

	let imported = import(&mux.bytes());
	let published = imported.frames("mp4a.40.2").await;
	assert_eq!(published.len(), 3, "every frame, the split one joined");
	assert_eq!(imported.stats(AUDIO_PID).discarded, 0, "nothing scanned past");
}

/// A private PES's PTS is opaque: one far from the media's, ahead of it, neither unwraps nor
/// anchors the program clock, so the audio keeps its own time.
#[tokio::test(start_paused = true)]
async fn private_pes_pts_leave_the_media_clock_alone() {
	const KLVA: &[u8] = &[0x05, 0x04, b'K', b'L', b'V', b'A'];
	let mut mux = program(&[(0x0f, AUDIO_PID, &[]), (0x06, OTHER_PID, KLVA)]);
	mux.packet(AUDIO_PID, super::fixture::Flags::pcr(80_000 * 300));
	// Just behind the 33-bit wrap: read as media, the audio after it would land a wrap later.
	mux.whole(
		OTHER_PID,
		&pes_with(0xbd, 0x84, 0x80, &clock_field(0b0010, (1 << 33) - 90_000), 0, b"klv"),
	);
	let frame = adts_frame(&[&[0x10; 8]], false);
	pes(&mut mux, AUDIO_PID, 90_000, &[frame.as_slice(), &frame].concat());

	let imported = import(&mux.bytes());
	let published = imported.frames("mp4a.40.2").await;
	assert_eq!(published.first().map(|frame| frame.timestamp), Some(at(0)));
}

/// Small opening frames, such as an encoder's priming, don't inflate the burst of a PES still
/// arriving, and nothing takes it past the second a decoder may buffer.
#[test]
fn a_pes_in_pieces_never_overstates_its_burst() {
	let _clock = crate::clock::mock();
	let frame = |size: usize| adts_frame(&[&vec![0x30; size]], false);
	let varied = [vec![frame(23); 2], vec![frame(363); 6]].concat().concat();
	let silent = [vec![frame(8); 30], vec![frame(500); 5]].concat().concat();
	for (payload, expected) in [(varied, 127), (silent, 1000)] {
		let mut mux = program(&[(0x0f, AUDIO_PID, b"")]);
		pes(&mut mux, AUDIO_PID, 90_000, &payload);
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = crate::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
		let mut import = super::Import::new(broadcast, catalog.reserve());
		for data in mux.bytes().chunks(188) {
			import.decode_at(data, None).unwrap();
		}
		let snapshot = catalog.snapshot();
		let jitter = snapshot.audio.renditions.values().next().unwrap().jitter.unwrap();
		assert_eq!(jitter.as_millis(), expected);
	}
}

/// The first PES declares the audio it holds: the frames wait for the last of them to be muxed.
/// Arriving packet by packet, frames of one size still give the same answer, at once.
#[kio::test]
async fn the_first_pes_declares_its_burst() {
	let ms = Duration::from_millis;
	for (kind, frame, count, expected) in [
		(0x0f, adts_frame(&[&[0x30; 300]], false), 8, Some(171)),
		(0x0f, adts_frame(&[&[0x30; 300]], false), 7, Some(150)),
		(0x0f, adts_frame(&[&[0x30; 300]], false), 2, Some(43)),
		(0x0f, adts_frame(&[&[0x30; 300]], false), 1, None),
		(0x04, mp2_frame(1), 10, Some(720)),
		(0x81, ac3_frame(1), 4, Some(128)),
	] {
		let mut mux = program(&[(kind, AUDIO_PID, b"")]);
		pes(&mut mux, AUDIO_PID, 90_000, &frame.repeat(count));
		// A PES of one frame is confirmed by the next, which is no part of its burst.
		pes(&mut mux, AUDIO_PID, 180_000, &frame.repeat(count));
		for chunk in [188, mux.bytes().len()] {
			let mut broadcast = moq_net::broadcast::Info::new().produce();
			let catalog = crate::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
			let mut consumer = catalog.consume().unwrap();
			let mut import = super::Import::new(broadcast, catalog.reserve());
			let mut first = None;
			for data in mux.bytes().chunks(chunk) {
				import.decode_at(data, None).unwrap();
				if let std::task::Poll::Ready(next) = Stream::poll_next(&mut consumer, &kio::Waiter::noop()) {
					first.get_or_insert(next.unwrap().unwrap().value);
				}
			}
			let first = first.expect("published without waiting for an estimate");
			let config = first.audio.renditions.values().next().unwrap();
			assert_eq!(config.jitter, expected.map(ms), "{kind:#04x} x{count} in {chunk}");
		}
	}
}

/// Opus is listed by its descriptors, so its first PES declares a burst only while something else
/// still withholds the catalog.
#[test]
fn opus_declares_its_burst_before_the_catalog_goes_out() {
	let _clock = crate::clock::mock();
	let descriptors = [0x05, 4, b'O', b'p', b'u', b's', 0x7f, 2, 0x80, 2];
	// Six 20 ms packets, each behind its control header.
	let packets = [0x7f, 0xe0, 3, 0xf8, 1, 2].repeat(6);
	for (alone, expected) in [(false, Some(Duration::from_millis(120))), (true, None)] {
		let mut mux = match alone {
			true => program(&[(0x06, AUDIO_PID, &descriptors)]),
			false => program(&[(0x06, AUDIO_PID, &descriptors), (0x0f, OTHER_PID, b"")]),
		};
		pes(&mut mux, AUDIO_PID, 90_000, &packets);
		pes(
			&mut mux,
			OTHER_PID,
			90_000,
			&adts_frame(&[&[0x30; 300]], false).repeat(2),
		);
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = crate::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
		let mut import = super::Import::new(broadcast, catalog.reserve());
		import.decode_at(&mux.bytes(), None).unwrap();
		let snapshot = catalog.snapshot();
		let opus = &snapshot.audio.renditions;
		let opus = opus.values().find(|audio| audio.codec.to_string() == "opus").unwrap();
		assert_eq!(opus.jitter, expected);
	}
}

/// Streams a PMT adds and drops take effect in the catalog at their own media times, however fast the
/// file is read.
#[tokio::test(start_paused = true)]
async fn pmt_changes_are_stamped_at_their_media_time() {
	const ADDED: u16 = AUDIO_PID + 1;
	let aac = adts_frame(&[&[0x30; 8]], false);
	let mut mux = program(&[(0x0f, AUDIO_PID, b"")]);
	for index in 0..60 {
		pes(&mut mux, AUDIO_PID, 90_000 * (index + 1), &aac.repeat(3));
	}
	let first = mux.out.len();
	let both: &[(u8, u16, &[u8])] = &[(0x0f, AUDIO_PID, b""), (0x81, ADDED, b"")];
	mux.pmt_at(1, PMT_PID, 1, AUDIO_PID, both, 0);
	for index in 60..90 {
		pes(&mut mux, AUDIO_PID, 90_000 * (index + 1), &aac.repeat(3));
		pes(&mut mux, ADDED, 90_000 * (index + 1), &ac3_frame(1).repeat(3));
	}
	let second = mux.out.len();
	mux.pmt_at(2, PMT_PID, 1, ADDED, &[(0x81, ADDED, b"")], 0);
	for index in 90..100 {
		pes(&mut mux, ADDED, 90_000 * (index + 1), &ac3_frame(1).repeat(3));
	}
	let Imported { consumer, .. } = &import_chunks(&[&mux.out[..first], &mux.out[first..second], &mux.out[second..]]);

	let snapshots = crate::container::test_util::live_snapshots(consumer).await;
	let listed: Vec<_> = (snapshots.chunk_by(|a, b| a.1 == b.1)).map(|same| same[0]).collect();
	// The last snapshot is too far past the first for the catalog track to still hold it.
	let [(added, 2), (finished, 1), (_, 0)] = listed[..] else {
		panic!("{snapshots:?}");
	};
	assert_eq!(added, 61_000, "{snapshots:?}");
	// The last frame of its last PES, a packet or two past its PTS.
	assert!((90_000..90_100).contains(&finished), "{snapshots:?}");
}

/// Audio a PMT adds is listed from its first frame, a little behind the program as it is, however late
/// the stream arrives and whatever private data comes with it.
#[tokio::test(start_paused = true)]
async fn a_late_pmt_lists_audio_from_its_first_frame() {
	const CUES: u16 = AUDIO_PID + 1;
	const ADDED: u16 = AUDIO_PID + 2;
	let aac = adts_frame(&[&[0x30; 8]], false);
	let mut mux = program(&[(0x0f, AUDIO_PID, b"")]);
	for second in 1..=4 {
		pes(&mut mux, AUDIO_PID, 90_000 * second, &aac.repeat(3));
	}
	let Imported {
		consumer, mut import, ..
	} = {
		let first = mux.bytes();
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let consumer = broadcast.consume();
		let config = crate::catalog::Config::default().with_catalog(crate::catalog::hang::Catalog::<Ext>::default());
		let catalog = crate::catalog::Producer::new(&mut broadcast, config).unwrap();
		let mut import = super::Import::new(broadcast, catalog.reserve());
		import.decode_at(&first, None).unwrap();
		Imported {
			consumer,
			catalog,
			import,
		}
	};
	tokio::time::advance(std::time::Duration::from_secs(20)).await;
	let read = mux.bytes().len();
	let streams: &[(u8, u16, &[u8])] = &[(0x0f, AUDIO_PID, b""), (0x86, CUES, b""), (0x81, ADDED, b"")];
	mux.pmt_at(1, PMT_PID, 1, AUDIO_PID, streams, 0);
	pes(&mut mux, ADDED, 90_000 * 4 - 4_500, &ac3_frame(1).repeat(3));
	for second in 5..=6 {
		pes(&mut mux, AUDIO_PID, 90_000 * second, &aac.repeat(3));
		pes(&mut mux, ADDED, 90_000 * second - 4_500, &ac3_frame(1).repeat(3));
	}
	import.decode_at(&mux.bytes()[read..], None).unwrap();
	import.finish_in_place().unwrap();

	let snapshots = crate::container::test_util::snapshots(&consumer).await;
	let added = snapshots.iter().find(|(_, listed)| *listed == 2);
	assert_eq!(added, Some(&(3_950, 2)), "{snapshots:?}");
}

/// Opus audio added mid-stream by a PMT waits for its first PES so it is listed at its own PTS
/// rather than the program's later video/audio PTS.
#[tokio::test(start_paused = true)]
async fn a_late_pmt_lists_opus_from_its_first_frame() {
	const ADDED: u16 = AUDIO_PID + 1;
	let aac = adts_frame(&[&[0x30; 8]], false);
	let descriptors = [0x05, 4, b'O', b'p', b'u', b's', 0x7f, 2, 0x80, 0x02];
	let packet = [0x7f, 0xe0, 3, 0xf8, 0xff, 0xfe];
	let mut mux = program(&[(0x0f, AUDIO_PID, b"")]);
	for second in 1..=4 {
		pes(&mut mux, AUDIO_PID, 90_000 * second + 72_000, &aac.repeat(3));
	}
	let first = mux.bytes().len();
	let streams: &[(u8, u16, &[u8])] = &[(0x0f, AUDIO_PID, b""), (0x06, ADDED, &descriptors)];
	mux.pmt_at(1, PMT_PID, 1, AUDIO_PID, streams, 0);
	pes(&mut mux, ADDED, 90_000 * 4 + 9_000, &packet);
	let all = mux.bytes();
	let Imported { consumer, .. } = &import_chunks(&[&all[..first], &all[first..]]);

	let snapshots = crate::container::test_util::snapshots(consumer).await;
	let added = snapshots.iter().find(|(_, listed)| *listed == 2);
	assert_eq!(added, Some(&(4_100, 2)), "{snapshots:?}");
}

//! Helpers shared by the `export` tests here and the private ones in `src/container/fmp4/export_test.rs`.

use super::media::Live;
use bytes::{Bytes, BytesMut};
use mp4_atom::DecodeMaybe;
use std::io::Cursor;

/// A millisecond track: the frames written here carry timestamps.
pub(crate) fn timed() -> moq_net::track::Info {
	moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI)
}

/// The media track's full max age, so an exporter started after publishing
/// can still read every fresh group. These tests write or import a whole broadcast
/// and only then export it, which the
/// exporter's default [`std::time::Duration::ZERO`](std::time::Duration::ZERO) collapses to the
/// live edge: completeness has to be asked for, exactly as a real recorder does.
pub(crate) const RECORDING_MAX_DELAY: std::time::Duration = std::time::Duration::from_secs(30);

/// A live A/V broadcast: one Legacy Opus track beside the H.264 one.
pub(crate) fn live_av() -> (Live, moq_mux::container::Producer<moq_mux::catalog::hang::Wire>) {
	use ::hang::catalog::{AudioCodec, AudioConfig, Container};

	let mut live = Live::avc3();
	let audio = live.add_track(".opus", |catalog, name| {
		let mut config = AudioConfig::new(AudioCodec::Opus, 48_000, 2);
		config.container = Container::Legacy;
		catalog.modify(None).unwrap().audio.renditions.insert(name, config);
	});
	(live, audio)
}

/// The `(video, audio)` track ids declared by an init segment.
pub(crate) fn track_ids(init: &Bytes) -> (u32, u32) {
	let mut cursor = Cursor::new(init.as_ref());
	let mut video = None;
	let mut audio = None;
	while let Some(atom) = mp4_atom::Any::decode_maybe(&mut cursor).expect("decode init") {
		let mp4_atom::Any::Moov(moov) = atom else {
			continue;
		};
		for trak in &moov.trak {
			let id = trak.tkhd.track_id;
			let slot = match trak.mdia.hdlr.handler.to_string().as_str() {
				"vide" => &mut video,
				"soun" => &mut audio,
				other => panic!("unexpected handler {other}"),
			};
			assert!(
				slot.replace(id).is_none(),
				"several traks of one kind: ids are ambiguous"
			);
		}
	}
	(video.expect("a video trak"), audio.expect("an audio trak"))
}

/// The `(track_id, sample count)` of every `traf` in a media fragment.
pub(crate) fn traf_samples(fragment: &Bytes) -> Vec<(u32, usize)> {
	let mut cursor = Cursor::new(fragment.as_ref());
	let mut trafs = Vec::new();
	while let Some(atom) = mp4_atom::Any::decode_maybe(&mut cursor).expect("decode fragment") {
		let mp4_atom::Any::Moof(moof) = atom else {
			continue;
		};
		for traf in moof.traf {
			let samples = traf.trun.iter().map(|trun| trun.samples.len()).sum();
			trafs.push((traf.tfhd.track_id, samples));
		}
	}
	trafs
}

/// The presentation time each fragment starts at (its `tfdt`), in seconds, read
/// at the timescale its track declares in the init segment.
pub(crate) fn fragment_starts(init: &Bytes, fragments: &[moq_mux::container::fmp4::Fragment]) -> Vec<(u32, f64)> {
	let mut cursor = Cursor::new(init.as_ref());
	let mut scales = std::collections::BTreeMap::new();
	while let Some(atom) = mp4_atom::Any::decode_maybe(&mut cursor).expect("decode init") {
		if let mp4_atom::Any::Moov(moov) = atom {
			for trak in &moov.trak {
				scales.insert(trak.tkhd.track_id, f64::from(trak.mdia.mdhd.timescale));
			}
		}
	}
	fragments
		.iter()
		.map(|fragment| {
			let traf = super::first_traf(&fragment.data);
			let track_id = traf.tfhd.track_id;
			let tfdt = traf.tfdt.expect("a tfdt").base_media_decode_time;
			(track_id, tfdt as f64 / scales[&track_id])
		})
		.collect()
}

/// Every track's own fragments must ascend in start time, whatever the order
/// they are interleaved in.
pub(crate) fn assert_each_track_ascends(init: &Bytes, fragments: &[moq_mux::container::fmp4::Fragment]) {
	let starts = fragment_starts(init, fragments);
	let mut previous: std::collections::BTreeMap<u32, f64> = std::collections::BTreeMap::new();
	for (id, start) in &starts {
		if let Some(previous) = previous.insert(*id, *start) {
			assert!(
				*start > previous,
				"track {id} starts at {start}s after starting at {previous}s: {starts:?}",
			);
		}
	}
}

/// The `mfhd` sequence numbers must ascend from one fragment to the next, which
/// is what ISO/IEC 14496-12 section 8.8.5 asks of a file.
pub(crate) fn assert_ascending_sequence_numbers(fragments: &[moq_mux::container::fmp4::Fragment]) {
	let numbers: Vec<u32> = fragments
		.iter()
		.map(|fragment| {
			let mut cursor = Cursor::new(fragment.data.as_ref());
			while let Some(atom) = mp4_atom::Any::decode_maybe(&mut cursor).expect("decode fragment") {
				if let mp4_atom::Any::Moof(moof) = atom {
					return moof.mfhd.sequence_number;
				}
			}
			panic!("a fragment with no moof");
		})
		.collect();
	for pair in numbers.windows(2) {
		assert!(
			pair[1] > pair[0],
			"sequence numbers must ascend in file order, got {numbers:?}",
		);
	}
}

/// Every media fragment the exporter can produce without waiting for more input.
pub(crate) async fn drain_now(
	exporter: &mut moq_mux::container::fmp4::Export<moq_mux::catalog::Consumer>,
) -> Vec<moq_mux::container::fmp4::Fragment> {
	let mut fragments = Vec::new();
	while let Ok(next) = kio::clock::timeout(std::time::Duration::from_millis(1), exporter.next_chunk()).await {
		match next.expect("exporter failed") {
			Some(chunk) => fragments.push(chunk.fragment().expect("a media fragment after the init")),
			None => break,
		}
	}
	fragments
}

/// One Annex-B access unit at `timestamp_us`.
pub(crate) fn annexb_frame(timestamp_us: u64, nals: &[&[u8]]) -> moq_mux::container::Frame {
	let mut payload = BytesMut::new();
	for nal in nals {
		payload.extend_from_slice(&[0, 0, 0, 1]);
		payload.extend_from_slice(nal);
	}
	{
		let mut value =
			moq_mux::container::Frame::new(moq_net::Timestamp::from_micros(timestamp_us).unwrap(), payload.freeze());
		value.keyframe = true;
		value
	}
}

/// The video sample entry declared by an init segment.
pub(crate) fn video_codec(init: &Bytes) -> mp4_atom::Codec {
	let mut cursor = Cursor::new(init.as_ref());
	while let Some(atom) = mp4_atom::Any::decode_maybe(&mut cursor).expect("decode init") {
		let mp4_atom::Any::Moov(moov) = atom else {
			continue;
		};
		for trak in &moov.trak {
			if trak.mdia.hdlr.handler.to_string() == "vide" {
				return trak.mdia.minf.stbl.stsd.codecs[0].clone();
			}
		}
	}
	panic!("no video trak in the init");
}

/// High 10: chroma format and bit depth are not in the codec string, so fMP4
/// export keeps waiting for the SPS.
pub(crate) fn wait_for_sps(live: &mut Live) {
	use ::hang::catalog::VideoCodec;

	let mut catalog = live.catalog.modify(None).unwrap();
	let config = catalog.video.renditions.values_mut().next().expect("video");
	let VideoCodec::H264(h264) = &mut config.codec else {
		panic!("expected H.264");
	};
	h264.profile = 110;
}

/// The next chunk, required to be ready without another frame arriving.
pub(crate) async fn chunk_now(
	exporter: &mut moq_mux::container::fmp4::Export<moq_mux::catalog::Consumer>,
) -> moq_mux::container::fmp4::Chunk {
	kio::clock::timeout(std::time::Duration::from_millis(1), exporter.next_chunk())
		.await
		.expect("waited for a successor frame")
		.expect("exporter failed")
		.expect("expected a chunk")
}

/// A 20 ms Opus packet (TOC config 1, one frame).
pub(crate) const OPUS: &[u8] = &[0x08, 0xaa, 0xbb, 0xcc];

/// The samples each track id carries across `fragments`.
pub(crate) fn samples_per_track(
	fragments: &[moq_mux::container::fmp4::Fragment],
) -> std::collections::BTreeMap<u32, usize> {
	let mut samples = std::collections::BTreeMap::new();
	for fragment in fragments {
		for (id, count) in traf_samples(&fragment.data) {
			*samples.entry(id).or_default() += count;
		}
	}
	samples
}

/// [`Export::stats`](moq_mux::container::fmp4::Export::stats) counts each track's samples as the
/// fragments handed out carry them.
pub(crate) fn assert_stats_match<S: moq_mux::catalog::Stream>(
	exporter: &moq_mux::container::fmp4::Export<S>,
	fragments: &[moq_mux::container::fmp4::Fragment],
) -> moq_mux::container::fmp4::stats::Export {
	let stats = exporter.stats();
	let counted: std::collections::BTreeMap<u32, usize> = stats
		.tracks
		.iter()
		.map(|(id, track)| (*id, track.samples as usize))
		.collect();
	assert_eq!(counted, samples_per_track(fragments), "{stats:?}");
	stats
}

/// The first error the exporter returns, skipping any chunks before it.
pub(crate) async fn error_now(
	exporter: &mut moq_mux::container::fmp4::Export<moq_mux::catalog::Consumer>,
) -> moq_mux::Error {
	loop {
		match kio::clock::timeout(std::time::Duration::from_millis(1), exporter.next_chunk())
			.await
			.expect("the exporter stalled instead of failing")
		{
			Ok(Some(_)) => continue,
			Ok(None) => panic!("the export ended instead of failing"),
			Err(err) => return err,
		}
	}
}

/// The single track's media timescale, from an init segment.
pub(crate) fn timescale(init: &Bytes) -> u32 {
	let mut cursor = Cursor::new(init.as_ref());
	while let Some(atom) = mp4_atom::Any::decode_maybe(&mut cursor).expect("decode init") {
		if let mp4_atom::Any::Moov(moov) = atom {
			return moov.trak[0].mdia.mdhd.timescale;
		}
	}
	panic!("no moov");
}

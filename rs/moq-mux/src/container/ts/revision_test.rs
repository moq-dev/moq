//! A program whose PMT revises mid-stream, imported and exported again: the export announces
//! each revision with a PMT at the next `version_number`, its PAT unchanged.

use std::time::Duration;

use super::catalog::Ext;
use super::fixture::{Flags, MS, Mux};
use crate::container::Frame;

const PMT_PID: u16 = 0x20;
/// The PMT PID the export gives a program that recorded none.
const OWN_PMT_PID: u16 = 0x1000;
const CLOCK_PID: u16 = 0x1ff;
const AUDIO_PID: u16 = 0x101;
const DATA_PID: u16 = 0x102;
const OTHER_AUDIO_PID: u16 = 0x103;

const AUDIO: u8 = 0x0f;
const PRIVATE: u8 = 0x06;
const METADATA: u8 = 0x15;

/// ISO 639 language descriptors for English and French.
const ENG: &[u8] = &[0x0a, 0x04, b'e', b'n', b'g', 0x00];
const FRA: &[u8] = &[0x0a, 0x04, b'f', b'r', b'a', 0x00];
/// `metadata_descriptor` for asynchronous KLV (ISO 13818-1 2.6.60).
const KLV: &[u8] = &[0x26, 0x09, 0x01, 0x00, 0xff, b'K', b'L', b'V', b'A', 0x0f, 0x00];

/// How long the export holds each frame.
const DELAY: Duration = Duration::from_secs(2);

/// How many PCR intervals the first span runs for: three seconds.
const OPENING: u64 = 75;

/// A PMT the export wrote: its program number, `version_number`, PCR PID, program descriptors,
/// and each stream as `(stream_type, PID, descriptor bytes)`.
#[derive(Debug, PartialEq)]
struct Table {
	program: u16,
	version: u8,
	pcr_pid: u16,
	info: Vec<u8>,
	streams: Vec<(u8, u16, Vec<u8>)>,
}

/// One span of the source: the streams its PMT lists.
struct Span<'a> {
	streams: &'a [(u8, u16, &'a [u8])],
}

/// Import `spans` one by one, each opened by a PAT and a PMT at the next version and running
/// for `intervals` PCRs 40 ms apart (the first for three seconds), with a PES of AAC frames on
/// each audio stream, back to back across them, and a PES on each private one every interval.
/// The export polls after each, as a live one keeps up with the catalog, and runs to its end
/// after the last. Returns every PMT it wrote, each run of repeats once.
async fn reexport(spans: &[Span<'_>], intervals: u64) -> Vec<Table> {
	let spans: Vec<_> = spans.iter().map(|span| (PMT_PID, span)).collect();
	tables(&reexport_frames(&spans, OPENING, intervals, Feed::Live).await, PMT_PID)
}

enum Feed {
	/// Publish each span at its time on the source clock.
	Live,
	/// Push revisions as soon as the first tables are queued, before any slot goes out, so they can
	/// replace them.
	Buffered { rate: u64 },
}

/// [`reexport`], each span's PAT naming its PMT on the PID beside it and the first running for
/// `opening` intervals. Returns every frame the export wrote.
async fn reexport_frames(spans: &[(u16, &Span<'_>)], opening: u64, intervals: u64, feed: Feed) -> Vec<Frame> {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let mut catalog = crate::catalog::Producer::new(
		&mut broadcast,
		crate::catalog::Config::default().with_catalog(crate::catalog::hang::Catalog::<Ext>::default()),
	)
	.unwrap();
	let mut import = super::Import::new(broadcast, catalog.reserve());

	let mut ticks = 1_000 * MS;
	let start = kio::clock::now();
	// Where each audio stream's next frame presents, in 90 kHz ticks.
	let mut audio = std::collections::HashMap::new();
	let mut export: Option<super::Export<crate::catalog::Consumer<Ext>>> = None;
	let mut frames = Vec::new();
	for (version, &(pmt_pid, span)) in spans.iter().enumerate() {
		if matches!(feed, Feed::Live)
			&& let Some(export) = &mut export
		{
			let at = start.saturating_add(Duration::from_millis(ticks / MS - 1_000));
			while let Ok(frame) = kio::clock::timeout_at(at, export.next()).await {
				frames.push(frame.unwrap().expect("the source is still open"));
			}
		}
		let mut mux = Mux::default();
		mux.pat(&[(1, pmt_pid)])
			.pmt_at(version as u8 % 32, pmt_pid, 1, CLOCK_PID, span.streams, 0);
		// The import publishes its catalog once it has measured the multiplex rate.
		let intervals = if version == 0 { opening } else { intervals };
		for _ in 0..intervals {
			mux.packet(CLOCK_PID, Flags::pcr(ticks));
			let (start, end) = (ticks / 300 + 9_000, (ticks + 40 * MS) / 300 + 9_000);
			for &(stream_type, pid, _) in span.streams {
				match stream_type {
					// Back to back, so the stream ends only where the span drops it: a gap between
					// frames would end each PES's group short of the next.
					AUDIO => {
						let next: &mut u64 = audio.entry(pid).or_insert(start);
						*next = (*next).max(start);
						let frames = (end - *next).div_ceil(AAC_TICKS);
						mux.whole(pid, &aac(*next, pid as u8, frames as usize));
						*next += frames * AAC_TICKS;
					}
					PRIVATE => {
						mux.whole(pid, &pes(0xbd, pid as u8));
					}
					_ => {
						mux.whole(pid, &pes(0xfc, pid as u8));
					}
				}
			}
			ticks += 40 * MS;
		}
		import.decode_at(&mux.bytes(), None).unwrap();
		let export = match &mut export {
			Some(export) => export,
			None => {
				let source = crate::source::announced(&consumer).await;
				let opened = super::export_test::open_ts(source, crate::catalog::CatalogFormat::Hang, DELAY)
					.await
					.unwrap();
				let opened = match feed {
					Feed::Live => opened,
					Feed::Buffered { rate } => opened.with_mux_rate(rate).unwrap(),
				};
				let export = export.insert(opened.with_replay());
				match feed {
					// The first frame out carries the tables built from this span alone.
					Feed::Live => {
						let first = kio::clock::timeout(DELAY * 2, export.next()).await;
						frames.push(first.expect("a first frame").unwrap().unwrap());
					}
					Feed::Buffered { .. } => {
						while !export.queued() {
							let out = kio::clock::timeout(Duration::from_millis(1), export.next()).await;
							assert!(out.is_err(), "a slot went out before the tables were seen queued");
						}
						continue;
					}
				}
				export
			}
		};
		settle(export, &mut frames).await;
	}
	let mut mux = Mux::default();
	mux.packet(CLOCK_PID, Flags::pcr(ticks));
	import.decode_at(&mux.bytes(), None).unwrap();
	let _finished = import.finish().unwrap();
	catalog.finish().unwrap();

	drain(&mut export.unwrap(), &mut frames).await;
	frames
}

/// Run `export` until it waits on its source, as a live one keeps up with each catalog
/// snapshot as it comes.
async fn settle<S: crate::catalog::Stream>(export: &mut super::Export<S>, frames: &mut Vec<Frame>)
where
	S::Ext: super::catalog::Catalog,
{
	while let Ok(frame) = kio::clock::timeout(Duration::from_millis(1), export.next()).await {
		frames.push(frame.unwrap().expect("the export runs on"));
	}
}

/// Run `export` to its end.
async fn drain<S: crate::catalog::Stream>(export: &mut super::Export<S>, frames: &mut Vec<Frame>)
where
	S::Ext: super::catalog::Catalog,
{
	loop {
		match kio::clock::timeout(DELAY * 10, export.next())
			.await
			.expect("the export ends")
		{
			Ok(Some(frame)) => frames.push(frame),
			Ok(None) => break,
			Err(err) => panic!("the export failed: {err}"),
		}
	}
}

/// How long an AAC frame of 1024 samples at 48 kHz lasts, in 90 kHz ticks.
const AAC_TICKS: u64 = 1024 * 90_000 / 48_000;

/// A PES of `count` ADTS AAC frames back to back, the first presenting at `pts`, their payload
/// filled with `fill`.
fn aac(pts: u64, fill: u8, count: usize) -> Vec<u8> {
	let mut frame = super::adts::write_header(2, 48_000, 2, 64).unwrap().to_vec();
	frame.resize(7 + 64, fill);
	let frame = frame.repeat(count);
	let field = [
		0x21 | ((pts >> 29) & 0x0e) as u8,
		(pts >> 22) as u8,
		1 | ((pts >> 14) & 0xfe) as u8,
		(pts >> 7) as u8,
		1 | ((pts << 1) & 0xfe) as u8,
	];
	let mut pes = vec![0, 0, 1, 0xc0];
	pes.extend_from_slice(&((3 + field.len() + frame.len()) as u16).to_be_bytes());
	pes.extend_from_slice(&[0x80, 0x80, field.len() as u8]);
	pes.extend_from_slice(&field);
	pes.extend_from_slice(&frame);
	pes
}

/// A PES of `stream_id` without a PTS, its payload filled with `fill`.
fn pes(stream_id: u8, fill: u8) -> Vec<u8> {
	let payload = [fill; 24];
	let mut pes = vec![0, 0, 1, stream_id];
	pes.extend_from_slice(&((3 + payload.len()) as u16).to_be_bytes());
	pes.extend_from_slice(&[0x84, 0x00, 0x00]);
	pes.extend_from_slice(&payload);
	pes
}

/// Every packet in `frames`.
fn packets(frames: &[Frame]) -> impl Iterator<Item = &[u8; 188]> {
	frames
		.iter()
		.flat_map(|frame| frame.payload.as_chunks::<188>().0.iter())
}

/// The PID of `packet`.
fn pid(packet: &[u8; 188]) -> u16 {
	u16::from(packet[1] & 0x1f) << 8 | u16::from(packet[2])
}

/// Every PMT on `pmt_pid` in `frames`, each run of repeats once.
fn tables(frames: &[Frame], pmt_pid: u16) -> Vec<Table> {
	let mut out: Vec<Table> = Vec::new();
	for (_, table) in tables_at(frames, pmt_pid) {
		if out.last() != Some(&table) {
			out.push(table);
		}
	}
	out
}

/// Every PMT copy on `pmt_pid` in `frames`, with the index of the packet it ends in.
fn tables_at(frames: &[Frame], pmt_pid: u16) -> Vec<(usize, Table)> {
	let mut out = Vec::new();
	let mut section = Vec::new();
	for (index, packet) in packets(frames).enumerate() {
		if pid(packet) != pmt_pid {
			continue;
		}
		let mut at = 4;
		if packet[3] & 0x20 != 0 {
			at += 1 + usize::from(packet[4]);
		}
		if packet[1] & 0x40 != 0 {
			section = packet[at + 1 + usize::from(packet[at])..].to_vec();
		} else if !section.is_empty() {
			section.extend_from_slice(&packet[at..]);
		} else {
			continue;
		}
		let len = 3 + (usize::from(section[1] & 0x0f) << 8 | usize::from(section[2]));
		if section.len() < len {
			continue;
		}
		let whole = std::mem::take(&mut section);
		let section = &whole[..len];
		let pmt = super::psi::Pmt::parse(section).expect("a whole PMT");
		let bytes = |descriptors: &[kodecs_mpegts::descriptor::Descriptor]| {
			descriptors
				.iter()
				.flat_map(|d| [vec![d.tag, d.data.len() as u8], d.data.to_vec()].concat())
				.collect::<Vec<u8>>()
		};
		let table = Table {
			program: pmt.program_number,
			version: (section[5] >> 1) & 0x1f,
			pcr_pid: pmt.pcr_pid.map_or(0x1fff, |pid| pid.as_u16()),
			info: bytes(&pmt.program_info),
			streams: pmt
				.streams
				.iter()
				.map(|es| (es.stream_type, es.pid.as_u16(), bytes(&es.descriptors)))
				.collect(),
		};
		out.push((index, table));
	}
	out
}

/// Every PAT in `frames` as its `version_number` and PMT PID, each run of repeats once.
fn pats(frames: &[Frame]) -> Vec<(u8, u16)> {
	let mut out = Vec::new();
	for pat in packets(frames).filter_map(pat) {
		if out.last() != Some(&pat) {
			out.push(pat);
		}
	}
	out
}

/// The `version_number` and PMT PID of the PAT `packet` starts, if it starts one.
fn pat(packet: &[u8; 188]) -> Option<(u8, u16)> {
	if pid(packet) != 0 || packet[1] & 0x40 == 0 {
		return None;
	}
	let mut at = 4;
	if packet[3] & 0x20 != 0 {
		at += 1 + usize::from(packet[4]);
	}
	let section = &packet[at + 1 + usize::from(packet[at])..];
	Some((
		(section[5] >> 1) & 0x1f,
		u16::from(section[10] & 0x1f) << 8 | u16::from(section[11]),
	))
}

/// Each table's version and streams as `(stream_type, PID)`.
fn layouts(tables: &[Table]) -> Vec<(u8, Vec<(u8, u16)>)> {
	tables
		.iter()
		.map(|table| {
			let streams = table
				.streams
				.iter()
				.map(|&(stream_type, pid, _)| (stream_type, pid))
				.collect();
			(table.version, streams)
		})
		.collect()
}

#[tokio::test(start_paused = true)]
async fn a_stream_added_mid_stream_revises_the_pmt() {
	let tables = reexport(
		&[
			Span {
				streams: &[(AUDIO, AUDIO_PID, &[])],
			},
			Span {
				streams: &[(AUDIO, AUDIO_PID, &[]), (PRIVATE, DATA_PID, &[])],
			},
		],
		25,
	)
	.await;
	assert_eq!(
		layouts(&tables),
		vec![
			(0, vec![(AUDIO, AUDIO_PID)]),
			(1, vec![(AUDIO, AUDIO_PID), (PRIVATE, DATA_PID)]),
		]
	);
	assert!(
		tables.iter().all(|table| table.pcr_pid == AUDIO_PID),
		"the clock stays put"
	);
}

#[tokio::test(start_paused = true)]
async fn a_stream_removed_mid_stream_leaves_the_pmt_once_it_ends() {
	let tables = reexport(
		&[
			Span {
				streams: &[(AUDIO, AUDIO_PID, &[]), (PRIVATE, DATA_PID, &[])],
			},
			Span {
				streams: &[(AUDIO, AUDIO_PID, &[])],
			},
		],
		25,
	)
	.await;
	assert_eq!(
		layouts(&tables),
		vec![
			(0, vec![(AUDIO, AUDIO_PID), (PRIVATE, DATA_PID)]),
			(1, vec![(AUDIO, AUDIO_PID)]),
		]
	);
}

/// A changed `stream_type` keeps the PID, and the PMT names the new type at the next version.
#[tokio::test(start_paused = true)]
async fn a_retyped_stream_revises_its_entry_in_place() {
	let tables = reexport(
		&[
			Span {
				streams: &[(AUDIO, AUDIO_PID, &[]), (PRIVATE, DATA_PID, &[])],
			},
			Span {
				streams: &[(AUDIO, AUDIO_PID, &[]), (METADATA, DATA_PID, KLV)],
			},
		],
		25,
	)
	.await;
	assert_eq!(
		layouts(&tables),
		vec![
			(0, vec![(AUDIO, AUDIO_PID), (PRIVATE, DATA_PID)]),
			(1, vec![(AUDIO, AUDIO_PID), (METADATA, DATA_PID)]),
		]
	);
	assert_eq!(tables[1].streams[1].2, KLV);
}

/// An audio language retag reopens the rendition, which takes the PID and the clock over: the
/// clock stays on the PID through the gap between the old rendition retiring and the new one
/// listing with its first frame.
#[tokio::test(start_paused = true)]
async fn a_descriptor_change_revises_the_entry_and_keeps_the_clock() {
	let eng = Span {
		streams: &[(AUDIO, AUDIO_PID, ENG)],
	};
	let fra = Span {
		streams: &[(AUDIO, AUDIO_PID, FRA)],
	};
	let frames = reexport_frames(&[(PMT_PID, &eng), (PMT_PID, &fra)], OPENING, 25, Feed::Live).await;
	let clocks: Vec<u16> = packets(&frames)
		.filter(|packet| packet[3] & 0x20 != 0 && packet[4] > 0 && packet[5] & 0x10 != 0)
		.map(pid)
		.collect();
	assert!(!clocks.is_empty());
	assert!(clocks.iter().all(|&clock| clock == AUDIO_PID), "the clock left its PID");
	assert_eq!(
		tables(&frames, PMT_PID),
		vec![
			Table {
				program: 1,
				version: 0,
				pcr_pid: AUDIO_PID,
				info: Vec::new(),
				streams: vec![(AUDIO, AUDIO_PID, ENG.to_vec())],
			},
			Table {
				program: 1,
				version: 1,
				pcr_pid: AUDIO_PID,
				info: Vec::new(),
				streams: vec![(AUDIO, AUDIO_PID, FRA.to_vec())],
			},
		]
	);
}

/// A catalog update between a retagged rendition retiring and its replacement listing leaves
/// the replacement its recorded PID, which the clock kept waiting for it.
#[tokio::test(start_paused = true)]
async fn a_catalog_update_before_the_replacement_lists_keeps_its_pid() {
	let (mut broadcast, consumer, mut catalog) = broadcast();
	let (name, mut old) = aac_track(&mut broadcast, &mut catalog, Some(AUDIO_PID));
	let mut frames = Vec::new();
	let start = kio::clock::now();
	let mut export = export_of(&consumer).await;
	live(&mut export, &mut frames, start, &mut [(&mut old, 0x21)], 0, 3_000).await;

	// The retag: the old rendition leaves and ends, the new one is cataloged on its PID.
	remove(&mut catalog, &name);
	let (_, mut new) = aac_track(&mut broadcast, &mut catalog, Some(AUDIO_PID));
	let _finished = old.finish().unwrap();
	kio::clock::sleep(DELAY * 2).await;
	settle(&mut export, &mut frames).await;
	// Another snapshot before the new rendition's first frame.
	let (_, mut other) = aac_track(&mut broadcast, &mut catalog, None);
	settle(&mut export, &mut frames).await;
	live(
		&mut export,
		&mut frames,
		start,
		&mut [(&mut new, 0x22), (&mut other, 0x23)],
		6_000,
		8_000,
	)
	.await;
	let _finished = new.finish().unwrap();
	let _finished = other.finish().unwrap();
	catalog.finish().unwrap();
	drain(&mut export, &mut frames).await;

	assert!(
		!marks(&frames, AUDIO_PID, &[0x22]).is_empty(),
		"the replacement left its PID"
	);
	let clocks: Vec<u16> = packets(&frames)
		.filter(|packet| packet[3] & 0x20 != 0 && packet[4] > 0 && packet[5] & 0x10 != 0)
		.map(pid)
		.collect();
	assert!(clocks.iter().all(|&clock| clock == AUDIO_PID), "the clock left its PID");
}

/// A listed track keeps the descriptors its packets went out under: a catalog revising them
/// under the same name revises nothing, as a revised stream comes under a new name.
#[tokio::test(start_paused = true)]
async fn a_listed_track_keeps_its_descriptors() {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let mut catalog = crate::catalog::Producer::new(
		&mut broadcast,
		crate::catalog::Config::default().with_catalog(crate::catalog::hang::Catalog::<Ext>::default()),
	)
	.unwrap();
	let (name, mut audio) = aac_track(&mut broadcast, &mut catalog, Some(AUDIO_PID));
	let language = |language: &[u8]| super::catalog::Descriptor {
		tag: language[0],
		data: bytes::Bytes::copy_from_slice(&language[2..]),
	};
	catalog
		.modify(None)
		.unwrap()
		.ext
		.mpegts
		.tracks
		.get_mut(&name)
		.unwrap()
		.descriptors = vec![language(ENG)];
	let mut frames = Vec::new();
	let start = kio::clock::now();
	let mut export = export_of(&consumer).await;
	live(&mut export, &mut frames, start, &mut [(&mut audio, 0x21)], 0, 3_000).await;
	catalog
		.modify(None)
		.unwrap()
		.ext
		.mpegts
		.tracks
		.get_mut(&name)
		.unwrap()
		.descriptors = vec![language(FRA)];
	live(&mut export, &mut frames, start, &mut [(&mut audio, 0x21)], 3_000, 6_000).await;
	let _finished = audio.finish().unwrap();
	catalog.finish().unwrap();
	drain(&mut export, &mut frames).await;

	let tables = tables(&frames, OWN_PMT_PID);
	let streams: Vec<_> = tables.iter().map(|table| table.streams.clone()).collect();
	assert_eq!(streams, [vec![(AUDIO, AUDIO_PID, ENG.to_vec())]]);
}

/// The PCR leaves a PID only with the track it rode on, for the next audio track.
#[tokio::test(start_paused = true)]
async fn the_clock_moves_only_when_its_track_retires() {
	let tables = reexport(
		&[
			Span {
				streams: &[(AUDIO, AUDIO_PID, ENG), (AUDIO, OTHER_AUDIO_PID, FRA)],
			},
			Span {
				streams: &[(AUDIO, OTHER_AUDIO_PID, FRA)],
			},
		],
		25,
	)
	.await;
	let clocks: Vec<(u8, u16)> = tables.iter().map(|table| (table.version, table.pcr_pid)).collect();
	assert_eq!(clocks, vec![(0, AUDIO_PID), (1, OTHER_AUDIO_PID)]);
	assert_eq!(tables[1].streams, vec![(AUDIO, OTHER_AUDIO_PID, FRA.to_vec())]);
}

/// The PCR leaves the PID of a track that retires only behind a PMT naming the PID it moves
/// to: a receiver holding the PMT before finds the clock on the PID that one names.
#[tokio::test(start_paused = true)]
async fn the_clock_moves_behind_the_pmt_naming_its_pid() {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let mut catalog = crate::catalog::Producer::new(
		&mut broadcast,
		crate::catalog::Config::default().with_catalog(crate::catalog::hang::Catalog::<Ext>::default()),
	)
	.unwrap();
	let (name, mut clock) = aac_track(&mut broadcast, &mut catalog, Some(AUDIO_PID));
	let (_, mut other) = aac_track(&mut broadcast, &mut catalog, Some(OTHER_AUDIO_PID));
	let mut frames = Vec::new();
	let start = kio::clock::now();
	let mut export = export_of(&consumer).await;
	live(
		&mut export,
		&mut frames,
		start,
		&mut [(&mut clock, 0x21), (&mut other, 0x21)],
		0,
		3_000,
	)
	.await;
	remove(&mut catalog, &name);
	let _finished = clock.finish().unwrap();
	live(&mut export, &mut frames, start, &mut [(&mut other, 0x21)], 3_000, 6_000).await;
	let _finished = other.finish().unwrap();
	catalog.finish().unwrap();
	drain(&mut export, &mut frames).await;

	let mut named = None;
	let mut clocks = Vec::new();
	for frame in &frames {
		for packet in packets(std::slice::from_ref(frame)) {
			if packet[3] & 0x20 != 0 && packet[4] > 0 && packet[5] & 0x10 != 0 {
				if let Some(named) = named {
					assert_eq!(pid(packet), named, "a PCR on a PID the PMT out does not name");
				}
				clocks.push(pid(packet));
			}
		}
		if let Some(table) = tables(std::slice::from_ref(frame), OWN_PMT_PID).last() {
			named = Some(table.pcr_pid);
		}
	}
	clocks.dedup();
	assert_eq!(clocks, [AUDIO_PID, OTHER_AUDIO_PID]);
}

/// A PID the PMT dropped can come back as another stream.
#[tokio::test(start_paused = true)]
async fn a_pid_removed_can_return_as_another_stream() {
	let tables = reexport(
		&[
			Span {
				streams: &[(AUDIO, AUDIO_PID, &[]), (PRIVATE, DATA_PID, &[])],
			},
			Span {
				streams: &[(AUDIO, AUDIO_PID, &[])],
			},
			Span {
				streams: &[(AUDIO, AUDIO_PID, &[]), (METADATA, DATA_PID, KLV)],
			},
		],
		25,
	)
	.await;
	assert_eq!(
		layouts(&tables),
		vec![
			(0, vec![(AUDIO, AUDIO_PID), (PRIVATE, DATA_PID)]),
			(1, vec![(AUDIO, AUDIO_PID)]),
			(2, vec![(AUDIO, AUDIO_PID), (METADATA, DATA_PID)]),
		]
	);
}

/// A changed `program_info` is a revision of its own.
#[tokio::test(start_paused = true)]
async fn a_program_descriptor_change_revises_the_pmt() {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let mut catalog = crate::catalog::Producer::new(
		&mut broadcast,
		crate::catalog::Config::default().with_catalog(crate::catalog::hang::Catalog::<Ext>::default()),
	)
	.unwrap();
	let (_, mut audio) = aac_track(&mut broadcast, &mut catalog, Some(AUDIO_PID));
	let mut frames = Vec::new();
	let start = kio::clock::now();
	let mut export = export_of(&consumer).await;
	live(&mut export, &mut frames, start, &mut [(&mut audio, 0x21)], 0, 3_000).await;
	catalog.modify(None).unwrap().ext.mpegts.program_descriptors = vec![super::catalog::Descriptor {
		tag: 0x80,
		data: bytes::Bytes::from_static(&[0xaa; 6]),
	}];
	live(&mut export, &mut frames, start, &mut [(&mut audio, 0x21)], 3_000, 6_000).await;
	let _finished = audio.finish().unwrap();
	catalog.finish().unwrap();
	drain(&mut export, &mut frames).await;

	let versions: Vec<(u8, Vec<u8>)> = tables(&frames, OWN_PMT_PID)
		.into_iter()
		.map(|table| (table.version, table.info))
		.collect();
	assert_eq!(
		versions,
		vec![(0, Vec::new()), (1, vec![0x80, 6, 0xaa, 0xaa, 0xaa, 0xaa, 0xaa, 0xaa])]
	);
}

/// Layouts that change faster than the export lags behind its source still reach the wire
/// as a run of versions, each one up from the last and differing from it: a table copied into
/// a frame queued behind a revision never goes out after it, and a revision overtaken before
/// any frame carried it takes no version.
#[tokio::test(start_paused = true)]
async fn each_version_out_follows_the_last_by_one_change() {
	let with: &[(u8, u16, &[u8])] = &[(AUDIO, AUDIO_PID, &[]), (PRIVATE, DATA_PID, &[])];
	let without: &[(u8, u16, &[u8])] = &[(AUDIO, AUDIO_PID, &[])];
	let spans: Vec<Span> = (0..12)
		.map(|i| Span {
			streams: if i % 2 == 0 { with } else { without },
		})
		.collect();
	let tables = reexport(&spans, 10).await;
	assert!(tables.len() > 2, "{tables:?}");
	for pair in tables.windows(2) {
		assert_eq!(pair[1].version, (pair[0].version + 1) % 32, "{tables:?}");
		assert_ne!(pair[1].streams, pair[0].streams, "{tables:?}");
	}
}

/// The `version_number` runs on from 31 to 0.
#[tokio::test(start_paused = true)]
async fn the_version_wraps_after_31() {
	let with: &[(u8, u16, &[u8])] = &[(AUDIO, AUDIO_PID, &[]), (PRIVATE, DATA_PID, &[])];
	let without: &[(u8, u16, &[u8])] = &[(AUDIO, AUDIO_PID, &[])];
	let spans: Vec<Span> = (0..34)
		.map(|i| Span {
			streams: if i % 2 == 0 { with } else { without },
		})
		.collect();
	// Each span outlasts the export's lag behind its source: a PID dropped for less is
	// listed again before the table dropping it goes out.
	let tables = reexport(&spans, 40).await;
	let versions: Vec<u8> = tables.iter().map(|table| table.version).collect();
	let expected: Vec<u8> = (0..34).map(|i| i % 32).collect();
	assert_eq!(versions, expected);
	for (i, table) in tables.iter().enumerate() {
		assert_eq!(table.streams.len(), if i % 2 == 0 { 2 } else { 1 }, "revision {i}");
	}
}

/// A track's writer, its frames in the legacy container.
type Writer = crate::container::Producer<crate::catalog::hang::Wire>;

/// Open an AAC track on `broadcast` and list it in `catalog`, with `pid` recorded if given.
fn aac_track(
	broadcast: &mut moq_net::broadcast::Producer,
	catalog: &mut crate::catalog::Producer<Ext>,
	pid: Option<u16>,
) -> (String, Writer) {
	let track = broadcast
		.create_track(
			broadcast.unique_name(".aac"),
			hang::container::track_info(hang::catalog::PRIORITY.audio),
		)
		.unwrap();
	let name = track.name().to_string();
	let mut config = hang::catalog::AudioConfig::new(hang::catalog::AAC { profile: 2 }, 48_000, 2);
	config.description = Some(bytes::Bytes::from_static(&[0x11, 0x90]));
	config.container = hang::catalog::Container::Legacy;
	let mut guard = catalog.modify(None).unwrap();
	guard.audio.renditions.insert(name.clone(), config);
	if let Some(pid) = pid {
		guard
			.ext
			.mpegts
			.tracks
			.insert(name.clone(), super::catalog::Track::new(pid));
	}
	drop(guard);
	let container = crate::catalog::hang::Wire::legacy(crate::container::Kind::Audio);
	(name, Writer::new(track, container))
}

/// Write an AAC frame at `millis` to each of `tracks`.
fn write_aac(tracks: &mut [&mut Writer], millis: u64) {
	for track in tracks {
		write_marked(track, millis, 0x21);
	}
}

/// Write an AAC frame at `millis` to `track`, its payload filled with `mark`.
fn write_marked(track: &mut Writer, millis: u64, mark: u8) {
	let mut payload = vec![mark; 16];
	payload[0] = 0x21;
	track
		.write(Frame {
			timestamp: moq_net::Timestamp::from_micros(millis * 1_000).unwrap(),
			decode: None,
			duration: None,
			payload: bytes::Bytes::from(payload),
			keyframe: true,
		})
		.unwrap();
	track.cut(None).unwrap();
}

/// The marks of the frames ([`write_marked`]) that went out on `pid`, in order.
fn marks(frames: &[Frame], pid: u16, marks: &[u8]) -> Vec<u8> {
	let mut payload = Vec::new();
	for packet in packets(frames).filter(|packet| self::pid(packet) == pid && packet[3] & 0x10 != 0) {
		let at = if packet[3] & 0x20 != 0 {
			5 + usize::from(packet[4])
		} else {
			4
		};
		payload.extend_from_slice(&packet[at..]);
	}
	let mut out = Vec::new();
	for (at, run) in payload.windows(15).enumerate() {
		let mark = run[0];
		if marks.contains(&mark) && run.iter().all(|&byte| byte == mark) && (at == 0 || payload[at - 1] != mark) {
			out.push(mark);
		}
	}
	out
}

/// The export of `consumer`.
async fn export_of(consumer: &moq_net::broadcast::Consumer) -> super::Export<crate::catalog::Consumer<Ext>> {
	let source = crate::source::announced(consumer).await;
	let opened = super::export_test::open_ts(source, crate::catalog::CatalogFormat::Hang, DELAY)
		.await
		.unwrap();
	opened.with_replay()
}

/// Open the export of `consumer` once its first frame is out.
async fn open(
	consumer: &moq_net::broadcast::Consumer,
	frames: &mut Vec<Frame>,
) -> super::Export<crate::catalog::Consumer<Ext>> {
	let mut export = export_of(consumer).await;
	let out = kio::clock::timeout(DELAY * 2, export.next()).await;
	frames.push(out.expect("the tables went out").unwrap().unwrap());
	settle(&mut export, frames).await;
	export
}

/// Take `name` out of the catalog.
fn remove(catalog: &mut crate::catalog::Producer<Ext>, name: &str) {
	let mut guard = catalog.modify(None).unwrap();
	guard.audio.renditions.remove(name);
	guard.ext.mpegts.tracks.remove(name);
}

/// A track the catalog lists after the tables went out, but before its PID is recorded,
/// takes the frames it holds along to the recorded PID when that arrives.
#[tokio::test(start_paused = true)]
async fn a_pid_recorded_after_its_track_takes_the_held_frames_along() {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let mut catalog = crate::catalog::Producer::new(
		&mut broadcast,
		crate::catalog::Config::default().with_catalog(crate::catalog::hang::Catalog::<Ext>::default()),
	)
	.unwrap();
	let (_, mut first) = aac_track(&mut broadcast, &mut catalog, Some(AUDIO_PID));
	for millis in (0..3_000).step_by(20) {
		write_aac(&mut [&mut first], millis);
	}
	let source = crate::source::announced(&consumer).await;
	let opened = super::export_test::open_ts(source, crate::catalog::CatalogFormat::Hang, DELAY)
		.await
		.unwrap();
	let mut export = opened.with_replay();
	let out = kio::clock::timeout(DELAY * 2, export.next()).await;
	let mut frames = vec![out.expect("the tables went out").unwrap().unwrap()];
	settle(&mut export, &mut frames).await;

	let (name, mut second) = aac_track(&mut broadcast, &mut catalog, None);
	settle(&mut export, &mut frames).await;
	for millis in (3_000..3_500).step_by(20) {
		write_aac(&mut [&mut first, &mut second], millis);
	}
	settle(&mut export, &mut frames).await;
	catalog
		.modify(None)
		.unwrap()
		.ext
		.mpegts
		.tracks
		.insert(name, super::catalog::Track::new(OTHER_AUDIO_PID));
	settle(&mut export, &mut frames).await;
	for millis in (3_500..6_000).step_by(20) {
		write_aac(&mut [&mut first, &mut second], millis);
	}
	let _finished = first.finish().unwrap();
	let _finished = second.finish().unwrap();
	catalog.finish().unwrap();
	drain(&mut export, &mut frames).await;

	let tables = tables(&frames, OWN_PMT_PID);
	assert_eq!(
		tables.last().expect("a PMT").streams,
		vec![(AUDIO, AUDIO_PID, Vec::new()), (AUDIO, OTHER_AUDIO_PID, Vec::new())]
	);
	let carried: std::collections::BTreeSet<u16> = packets(&frames)
		.filter(|packet| packet[1] & 0x40 != 0 && packet[3] & 0x10 != 0)
		.filter(|packet| {
			let at = if packet[3] & 0x20 != 0 {
				5 + usize::from(packet[4])
			} else {
				4
			};
			packet[at..].starts_with(&[0, 0, 1])
		})
		.map(pid)
		.collect();
	assert_eq!(
		carried,
		[AUDIO_PID, OTHER_AUDIO_PID].into(),
		"no PES left on another PID"
	);
}

/// The next frame `export` writes.
async fn next<S: crate::catalog::Stream>(export: &mut super::Export<S>) -> Frame
where
	S::Ext: super::catalog::Catalog,
{
	let out = kio::clock::timeout(DELAY * 4, export.next()).await;
	out.expect("a frame").unwrap().expect("the export runs on")
}

/// A track not listed yet, whose first frame is held behind the old generation's tail, takes
/// that frame along to the PID recorded meanwhile.
#[tokio::test(start_paused = true)]
async fn a_pid_recorded_while_its_frame_is_held_takes_the_frame_along() {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let mut catalog = crate::catalog::Producer::new(
		&mut broadcast,
		crate::catalog::Config::default().with_catalog(crate::catalog::hang::Catalog::<Ext>::default()),
	)
	.unwrap();
	let (_, mut first) = aac_track(&mut broadcast, &mut catalog, Some(AUDIO_PID));
	for millis in (0..3_000).step_by(20) {
		write_aac(&mut [&mut first], millis);
	}
	let mut frames = Vec::new();
	let mut export = open(&consumer, &mut frames).await;
	while export.buffered() > 0 {
		frames.push(next(&mut export).await);
	}
	let (name, mut second) = aac_track(&mut broadcast, &mut catalog, None);
	settle(&mut export, &mut frames).await;
	write_aac(&mut [&mut second], 3_000);
	for millis in (3_020..3_500).step_by(20) {
		write_aac(&mut [&mut first, &mut second], millis);
	}
	settle(&mut export, &mut frames).await;
	tokio::time::advance(DELAY * 2).await;
	let held = export.hold_next().expect("a frame due");
	assert_ne!(held, AUDIO_PID, "the second track's frame is held");
	catalog
		.modify(None)
		.unwrap()
		.ext
		.mpegts
		.tracks
		.insert(name, super::catalog::Track::new(OTHER_AUDIO_PID));
	let _finished = first.finish().unwrap();
	let _finished = second.finish().unwrap();
	catalog.finish().unwrap();
	drain(&mut export, &mut frames).await;

	assert_eq!(
		tables(&frames, OWN_PMT_PID).last().expect("a PMT").streams,
		vec![(AUDIO, AUDIO_PID, Vec::new()), (AUDIO, OTHER_AUDIO_PID, Vec::new())]
	);
}

/// A track whose frame is held behind the old generation's tail stays until that frame goes,
/// even once it ends and leaves the catalog.
#[tokio::test(start_paused = true)]
async fn a_track_ending_while_its_frame_is_held_stays_for_the_frame() {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let mut catalog = crate::catalog::Producer::new(
		&mut broadcast,
		crate::catalog::Config::default().with_catalog(crate::catalog::hang::Catalog::<Ext>::default()),
	)
	.unwrap();
	let (_, mut first) = aac_track(&mut broadcast, &mut catalog, Some(AUDIO_PID));
	for millis in (0..3_000).step_by(20) {
		write_aac(&mut [&mut first], millis);
	}
	let mut frames = Vec::new();
	let mut export = open(&consumer, &mut frames).await;
	while export.buffered() > 0 {
		frames.push(next(&mut export).await);
	}
	let (name, mut second) = aac_track(&mut broadcast, &mut catalog, Some(OTHER_AUDIO_PID));
	settle(&mut export, &mut frames).await;
	write_marked(&mut second, 3_000, 0x31);
	for millis in (3_020..3_500).step_by(20) {
		write_aac(&mut [&mut first], millis);
	}
	settle(&mut export, &mut frames).await;
	tokio::time::advance(DELAY * 2).await;
	assert_eq!(
		export.hold_next(),
		Some(OTHER_AUDIO_PID),
		"the second track's frame is held"
	);
	let _finished = second.finish().unwrap();
	remove(&mut catalog, &name);
	let _finished = first.finish().unwrap();
	catalog.finish().unwrap();
	drain(&mut export, &mut frames).await;

	assert_eq!(
		marks(&frames, OTHER_AUDIO_PID, &[0x31]),
		[0x31],
		"the held frame went out"
	);
}

/// A track taking a PID over goes out behind everything the track before it there sent, even a
/// tail sent further ahead of its decode time than the new track's first frame: none of the
/// old stream goes out under the PMT revised for the new one.
#[tokio::test(start_paused = true)]
async fn a_track_taking_a_pid_over_goes_out_behind_the_tail_before_it() {
	const OLD: u8 = 0xa5;
	const NEW: u8 = 0x5a;
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let mut catalog = crate::catalog::Producer::new(
		&mut broadcast,
		crate::catalog::Config::default().with_catalog(crate::catalog::hang::Catalog::<Ext>::default()),
	)
	.unwrap();
	let (name, mut old) = aac_track(&mut broadcast, &mut catalog, Some(AUDIO_PID));
	let (_, mut other) = aac_track(&mut broadcast, &mut catalog, Some(OTHER_AUDIO_PID));
	let mut frames = Vec::new();
	let start = kio::clock::now();
	let mut export = export_of(&consumer).await;
	live(
		&mut export,
		&mut frames,
		start,
		&mut [(&mut old, OLD), (&mut other, 0x21)],
		0,
		3_000,
	)
	.await;

	// The old stream's tail goes out ahead of its time, running on past where the new one starts.
	for millis in (3_000..3_800).step_by(20) {
		write_marked(&mut old, millis, OLD);
	}
	let _finished = old.finish().unwrap();
	remove(&mut catalog, &name);
	settle(&mut export, &mut frames).await;
	let (_, mut new) = aac_track(&mut broadcast, &mut catalog, Some(AUDIO_PID));
	settle(&mut export, &mut frames).await;
	live(
		&mut export,
		&mut frames,
		start,
		&mut [(&mut new, NEW), (&mut other, 0x21)],
		3_000,
		5_000,
	)
	.await;
	let _finished = new.finish().unwrap();
	let _finished = other.finish().unwrap();
	catalog.finish().unwrap();
	drain(&mut export, &mut frames).await;

	let marks = marks(&frames, AUDIO_PID, &[OLD, NEW]);
	let first = marks
		.iter()
		.position(|&mark| mark == NEW)
		.expect("the new stream went out");
	assert!(marks[..first].contains(&OLD), "the old stream went out first");
	assert!(
		marks[first..].iter().all(|&mark| mark == NEW),
		"the old stream's tail went out after the new one began: {marks:x?}"
	);
}

/// A PID the PMT stops listing is gone rather than quiet, so a stream returning on it counts
/// its silence from its own listing, not from the last unit of the stream before it.
#[tokio::test(start_paused = true)]
async fn a_pid_that_leaves_the_pmt_is_gone_until_it_returns() {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let mut catalog = crate::catalog::Producer::new(
		&mut broadcast,
		crate::catalog::Config::default().with_catalog(crate::catalog::hang::Catalog::<Ext>::default()),
	)
	.unwrap();
	let (name, mut old) = aac_track(&mut broadcast, &mut catalog, Some(AUDIO_PID));
	let (_, mut other) = aac_track(&mut broadcast, &mut catalog, Some(OTHER_AUDIO_PID));
	let mut frames = Vec::new();
	let start = kio::clock::now();
	let mut export = export_of(&consumer).await;
	live(
		&mut export,
		&mut frames,
		start,
		&mut [(&mut old, 0x21), (&mut other, 0x21)],
		0,
		2_000,
	)
	.await;
	let _finished = old.finish().unwrap();
	remove(&mut catalog, &name);
	live(&mut export, &mut frames, start, &mut [(&mut other, 0x21)], 2_000, 5_000).await;
	assert!(!export.stats().streams.contains_key(&AUDIO_PID), "the PID left the PMT");
	assert_eq!(
		export.liveness(AUDIO_PID).1,
		None,
		"a PID the PMT left is gone, not quiet"
	);

	let (_, mut new) = aac_track(&mut broadcast, &mut catalog, Some(AUDIO_PID));
	settle(&mut export, &mut frames).await;
	live(
		&mut export,
		&mut frames,
		start,
		&mut [(&mut new, 0x21), (&mut other, 0x21)],
		5_000,
		7_500,
	)
	.await;
	let (_, quiet) = export.liveness(AUDIO_PID);
	assert!(
		quiet.is_some_and(|quiet| quiet < Duration::from_secs(1)),
		"the returned stream is quiet for {quiet:?}"
	);
}

/// A track whose first frame is held behind a generation boundary, then moved onto a PID taken
/// over, goes out behind the tail there all the same: the held frame drops.
#[tokio::test(start_paused = true)]
async fn a_held_frame_moved_onto_a_pid_taken_over_waits_for_the_tail() {
	const OLD: u8 = 0xa5;
	const NEW: u8 = 0x5a;
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let mut catalog = crate::catalog::Producer::new(
		&mut broadcast,
		crate::catalog::Config::default().with_catalog(crate::catalog::hang::Catalog::<Ext>::default()),
	)
	.unwrap();
	let (old_name, mut old) = aac_track(&mut broadcast, &mut catalog, Some(AUDIO_PID));
	for millis in (0..3_000).step_by(20) {
		write_marked(&mut old, millis, OLD);
	}
	let mut frames = Vec::new();
	let mut export = open(&consumer, &mut frames).await;
	while export.buffered() > 0 {
		frames.push(next(&mut export).await);
	}
	let (name, mut new) = aac_track(&mut broadcast, &mut catalog, None);
	settle(&mut export, &mut frames).await;
	write_marked(&mut new, 3_000, NEW);
	for millis in (3_020..3_500).step_by(20) {
		write_marked(&mut old, millis, OLD);
		write_marked(&mut new, millis, NEW);
	}
	settle(&mut export, &mut frames).await;
	tokio::time::advance(DELAY * 2).await;
	let held = export.hold_next().expect("a frame due");
	assert_ne!(held, AUDIO_PID, "the new track's frame is held");
	{
		let mut guard = catalog.modify(None).unwrap();
		guard.audio.renditions.remove(&old_name);
		guard.ext.mpegts.tracks.remove(&old_name);
		guard
			.ext
			.mpegts
			.tracks
			.insert(name, super::catalog::Track::new(AUDIO_PID));
	}
	for millis in (3_500..4_000).step_by(20) {
		write_marked(&mut old, millis, OLD);
		write_marked(&mut new, millis, NEW);
	}
	let _finished = old.finish().unwrap();
	let _finished = new.finish().unwrap();
	catalog.finish().unwrap();
	drain(&mut export, &mut frames).await;

	let marks = marks(&frames, AUDIO_PID, &[OLD, NEW]);
	let first = marks
		.iter()
		.position(|&mark| mark == NEW)
		.expect("the new stream went out");
	assert!(
		marks[first..].iter().all(|&mark| mark == NEW),
		"the old stream's tail went out after the new one began: {marks:x?}"
	);
}
/// A track recorded on the PID of a stream the catalog dropped that never ends cuts that stream:
/// what it already sent drains, then each track recorded there follows in turn.
#[tokio::test(start_paused = true)]
async fn a_pid_taken_from_a_stream_that_never_ends_cuts_it() {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let mut catalog = crate::catalog::Producer::new(
		&mut broadcast,
		crate::catalog::Config::default().with_catalog(crate::catalog::hang::Catalog::<Ext>::default()),
	)
	.unwrap();
	let (name, mut old) = aac_track(&mut broadcast, &mut catalog, Some(AUDIO_PID));
	let mut frames = Vec::new();
	let start = kio::clock::now();
	let mut export = export_of(&consumer).await;
	live(&mut export, &mut frames, start, &mut [(&mut old, 0x21)], 0, 2_000).await;
	remove(&mut catalog, &name);
	for round in 0..4 {
		let (name, mut successor) = aac_track(&mut broadcast, &mut catalog, Some(AUDIO_PID));
		let from = 2_000 + u64::from(round) * 500;
		live(
			&mut export,
			&mut frames,
			start,
			&mut [(&mut old, 0x21), (&mut successor, 0x31 + round)],
			from,
			from + 500,
		)
		.await;
		remove(&mut catalog, &name);
		let _finished = successor.finish().unwrap();
	}
	catalog.finish().unwrap();
	drain(&mut export, &mut frames).await;
	let mut marks = marks(&frames, AUDIO_PID, &[0x21, 0x31, 0x32, 0x33, 0x34]);
	marks.dedup();
	assert_eq!(marks, [0x21, 0x31, 0x32, 0x33, 0x34]);
	drop(old);
}

/// A track the catalog records on the PMT's PID as it moves the PMT takes another, and the
/// PMT moves behind a new PAT, still the program the first named.
#[tokio::test(start_paused = true)]
async fn a_track_recorded_on_the_pmt_pid_after_the_catalog_moves_it_takes_another() {
	let program = |pmt_pid: u16, program_number: u16| super::catalog::Program {
		transport_stream_id: 1,
		program_number,
		pmt_pid,
	};
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let mut catalog = crate::catalog::Producer::new(
		&mut broadcast,
		crate::catalog::Config::default().with_catalog(crate::catalog::hang::Catalog::<Ext>::default()),
	)
	.unwrap();
	catalog.modify(None).unwrap().ext.mpegts.program = Some(program(PMT_PID, 1));
	let (_, mut first) = aac_track(&mut broadcast, &mut catalog, Some(AUDIO_PID));
	let mut frames = Vec::new();
	let start = kio::clock::now();
	let mut export = export_of(&consumer).await;
	live(&mut export, &mut frames, start, &mut [(&mut first, 0x21)], 0, 3_000).await;
	catalog.modify(None).unwrap().ext.mpegts.program = Some(program(OWN_PMT_PID, 7));
	let (_, mut added) = aac_track(&mut broadcast, &mut catalog, Some(PMT_PID));
	live(
		&mut export,
		&mut frames,
		start,
		&mut [(&mut first, 0x21), (&mut added, 0x21)],
		3_000,
		6_000,
	)
	.await;
	let _finished = first.finish().unwrap();
	let _finished = added.finish().unwrap();
	catalog.finish().unwrap();
	drain(&mut export, &mut frames).await;

	assert_eq!(pats(&frames), [(0, PMT_PID), (1, OWN_PMT_PID)]);
	let tables = tables(&frames, OWN_PMT_PID);
	let pids: Vec<u16> = tables.last().unwrap().streams.iter().map(|es| es.1).collect();
	assert_eq!(pids.len(), 2, "{tables:?}");
	assert!(!pids.contains(&PMT_PID) && !pids.contains(&OWN_PMT_PID), "{tables:?}");
	assert!(tables.iter().all(|table| table.program == 1), "{tables:?}");
}

/// The program a catalog records, its PMT on `pmt_pid`.
fn program(pmt_pid: u16) -> super::catalog::Program {
	super::catalog::Program {
		transport_stream_id: 1,
		program_number: 1,
		pmt_pid,
	}
}

/// A catalog that moves the PMT to another PID is followed by a PAT at the next version
/// naming it, and from then on the PMT rides the new PID alone.
#[tokio::test(start_paused = true)]
async fn a_moved_pmt_moves_behind_a_new_pat() {
	const MOVED_PMT_PID: u16 = 0x30;
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let mut catalog = crate::catalog::Producer::new(
		&mut broadcast,
		crate::catalog::Config::default().with_catalog(crate::catalog::hang::Catalog::<Ext>::default()),
	)
	.unwrap();
	catalog.modify(None).unwrap().ext.mpegts.program = Some(program(PMT_PID));
	let (_, mut audio) = aac_track(&mut broadcast, &mut catalog, Some(AUDIO_PID));
	let mut frames = Vec::new();
	let start = kio::clock::now();
	let mut export = export_of(&consumer).await;
	live(&mut export, &mut frames, start, &mut [(&mut audio, 0x21)], 0, 3_000).await;
	catalog.modify(None).unwrap().ext.mpegts.program = Some(program(MOVED_PMT_PID));
	live(&mut export, &mut frames, start, &mut [(&mut audio, 0x21)], 3_000, 6_000).await;
	let _finished = audio.finish().unwrap();
	catalog.finish().unwrap();
	drain(&mut export, &mut frames).await;

	assert_eq!(pats(&frames), [(0, PMT_PID), (1, MOVED_PMT_PID)]);
	assert_eq!(
		layouts(&tables(&frames, MOVED_PMT_PID)),
		[(0, vec![(AUDIO, AUDIO_PID)])]
	);
	let moved = packets(&frames)
		.position(|packet| pat(packet) == Some((1, MOVED_PMT_PID)))
		.expect("the PAT naming the new PID");
	assert!(
		packets(&frames).take(moved).all(|packet| pid(packet) != MOVED_PMT_PID),
		"no PMT on the new PID before the PAT naming it"
	);
	assert!(
		packets(&frames).skip(moved).all(|packet| pid(packet) != PMT_PID),
		"no PMT on the old PID after the PAT that moved it"
	);
}

/// A catalog that moves the PMT onto the PID a stream it lists rides fails the export: the
/// PMT cannot follow it there.
#[tokio::test(start_paused = true)]
async fn a_pmt_moved_onto_a_stream_fails_the_export() {
	let (mut broadcast, consumer, mut catalog) = broadcast();
	catalog.modify(None).unwrap().ext.mpegts.program = Some(program(PMT_PID));
	let (_, mut audio) = aac_track(&mut broadcast, &mut catalog, Some(AUDIO_PID));
	let mut frames = Vec::new();
	let start = kio::clock::now();
	let mut export = export_of(&consumer).await;
	live(&mut export, &mut frames, start, &mut [(&mut audio, 0x21)], 0, 3_000).await;
	catalog.modify(None).unwrap().ext.mpegts.program = Some(program(AUDIO_PID));
	let err = kio::clock::timeout(DELAY * 2, async {
		loop {
			if let Err(err) = export.next().await {
				return err;
			}
		}
	})
	.await
	.expect("the export fails");
	assert!(err.to_string().contains("another stream rides"), "{err}");
	assert_eq!(pats(&frames), [(0, PMT_PID)]);
}

/// A catalog that moves the PMT onto the PID of a stream it dropped moves it once that stream
/// has drained: the stream's packets all go out ahead of the PAT naming its PID, and only the
/// PMT rides it after.
#[tokio::test(start_paused = true)]
async fn a_pmt_moved_onto_a_draining_stream_waits_for_it() {
	let (mut broadcast, consumer, mut catalog) = broadcast();
	catalog.modify(None).unwrap().ext.mpegts.program = Some(program(PMT_PID));
	let (_, mut audio) = aac_track(&mut broadcast, &mut catalog, Some(AUDIO_PID));
	let (name, mut leaving) = aac_track(&mut broadcast, &mut catalog, Some(OTHER_AUDIO_PID));
	let mut frames = Vec::new();
	let start = kio::clock::now();
	let mut export = export_of(&consumer).await;
	live(
		&mut export,
		&mut frames,
		start,
		&mut [(&mut audio, 0x21), (&mut leaving, 0x22)],
		0,
		3_000,
	)
	.await;
	remove(&mut catalog, &name);
	catalog.modify(None).unwrap().ext.mpegts.program = Some(program(OTHER_AUDIO_PID));
	live(
		&mut export,
		&mut frames,
		start,
		&mut [(&mut audio, 0x21), (&mut leaving, 0x22)],
		3_000,
		4_000,
	)
	.await;
	let _finished = leaving.finish().unwrap();
	live(&mut export, &mut frames, start, &mut [(&mut audio, 0x21)], 4_000, 6_000).await;
	let _finished = audio.finish().unwrap();
	catalog.finish().unwrap();
	drain(&mut export, &mut frames).await;

	assert_eq!(pats(&frames), [(0, PMT_PID), (1, OTHER_AUDIO_PID)]);
	let moved = packets(&frames)
		.position(|packet| pat(packet) == Some((1, OTHER_AUDIO_PID)))
		.expect("the PAT naming the new PID");
	// What each unit starting on the PID opens: a PES, or a section behind its pointer field.
	let starts = |packets: Vec<&[u8; 188]>| -> Vec<u8> {
		packets
			.into_iter()
			.filter(|packet| pid(packet) == OTHER_AUDIO_PID && packet[1] & 0x40 != 0)
			.map(|packet| {
				let at = match packet[3] & 0x20 != 0 {
					true => 5 + usize::from(packet[4]),
					false => 4,
				};
				match packet[at..at + 3] == [0, 0, 1] {
					true => 0xff,
					false => packet[at + 1 + usize::from(packet[at])],
				}
			})
			.collect()
	};
	let before = starts(packets(&frames).take(moved).collect());
	assert!(
		!before.is_empty() && before.iter().all(|&start| start == 0xff),
		"{before:?}"
	);
	let after = starts(packets(&frames).skip(moved).collect());
	assert!(
		!after.is_empty() && after.iter().all(|&start| start == 0x02),
		"{after:?}"
	);
}

/// A catalog that stops recording a PMT PID while a move waits for a draining stream cancels
/// the move: the PMT stays where it is once the stream has drained.
#[tokio::test(start_paused = true)]
async fn a_catalog_dropping_the_pmt_pid_cancels_a_waiting_move() {
	let (mut broadcast, consumer, mut catalog) = broadcast();
	catalog.modify(None).unwrap().ext.mpegts.program = Some(program(PMT_PID));
	let (_, mut audio) = aac_track(&mut broadcast, &mut catalog, Some(AUDIO_PID));
	let (name, mut leaving) = aac_track(&mut broadcast, &mut catalog, Some(OTHER_AUDIO_PID));
	let mut frames = Vec::new();
	let start = kio::clock::now();
	let mut export = export_of(&consumer).await;
	let mut tracks = [(&mut audio, 0x21), (&mut leaving, 0x22)];
	live(&mut export, &mut frames, start, &mut tracks, 0, 3_000).await;
	remove(&mut catalog, &name);
	catalog.modify(None).unwrap().ext.mpegts.program = Some(program(OTHER_AUDIO_PID));
	live(&mut export, &mut frames, start, &mut tracks, 3_000, 3_500).await;
	catalog.modify(None).unwrap().ext.mpegts.program = None;
	live(&mut export, &mut frames, start, &mut tracks, 3_500, 4_000).await;
	let _finished = leaving.finish().unwrap();
	live(&mut export, &mut frames, start, &mut [(&mut audio, 0x21)], 4_000, 6_000).await;
	let _finished = audio.finish().unwrap();
	catalog.finish().unwrap();
	drain(&mut export, &mut frames).await;

	assert_eq!(pats(&frames), [(0, PMT_PID)]);
}

/// A catalog that gives a stream back the PID the PMT waits to move onto fails the export.
#[tokio::test(start_paused = true)]
async fn a_stream_returning_to_the_pid_the_pmt_waits_for_fails_the_export() {
	let (mut broadcast, consumer, mut catalog) = broadcast();
	catalog.modify(None).unwrap().ext.mpegts.program = Some(program(PMT_PID));
	let (_, mut audio) = aac_track(&mut broadcast, &mut catalog, Some(AUDIO_PID));
	let (name, mut leaving) = aac_track(&mut broadcast, &mut catalog, Some(OTHER_AUDIO_PID));
	let config = catalog.snapshot().audio.renditions[&name].clone();
	let mut frames = Vec::new();
	let start = kio::clock::now();
	let mut export = export_of(&consumer).await;
	let mut tracks = [(&mut audio, 0x21), (&mut leaving, 0x22)];
	live(&mut export, &mut frames, start, &mut tracks, 0, 3_000).await;
	remove(&mut catalog, &name);
	catalog.modify(None).unwrap().ext.mpegts.program = Some(program(OTHER_AUDIO_PID));
	live(&mut export, &mut frames, start, &mut tracks, 3_000, 3_500).await;
	{
		let mut guard = catalog.modify(None).unwrap();
		guard.audio.renditions.insert(name.clone(), config);
		guard
			.ext
			.mpegts
			.tracks
			.insert(name, super::catalog::Track::new(OTHER_AUDIO_PID));
	}
	let err = kio::clock::timeout(DELAY * 2, async {
		loop {
			if let Err(err) = export.next().await {
				return err;
			}
		}
	})
	.await
	.expect("the export fails");
	assert!(err.to_string().contains("another stream rides"), "{err}");
	assert_eq!(pats(&frames), [(0, PMT_PID)]);
}

/// A move landing while a copy of the tables is on its way waits for that copy: at a rate low
/// enough that a copy spans slots, every PMT packet rides the PID the PAT before it names, and
/// no two PATs at one version name different PIDs.
#[tokio::test(start_paused = true)]
async fn a_pmt_moved_while_its_tables_go_out_moves_behind_them() {
	const MOVED_PMT_PID: u16 = 0x30;
	let (mut broadcast, consumer, mut catalog) = broadcast();
	catalog.modify(None).unwrap().ext.mpegts.program = Some(program(PMT_PID));
	let (_, mut audio) = aac_track(&mut broadcast, &mut catalog, Some(AUDIO_PID));
	let mut frames = Vec::new();
	let start = kio::clock::now();
	let mut export = export_of(&consumer).await.with_mux_rate(rate(4)).unwrap();
	for millis in (0..6_000).step_by(50) {
		kio::clock::sleep_until(start.saturating_add(Duration::from_millis(millis))).await;
		match millis {
			// Three packets of PMT from here, in slots of four.
			2_500 => {
				catalog.modify(None).unwrap().ext.mpegts.program_descriptors = (0x80..0x82)
					.map(|tag| super::catalog::Descriptor {
						tag,
						data: bytes::Bytes::from(vec![tag; 250]),
					})
					.collect();
			}
			// Back and forth, landing at each point of the copies going out.
			3_000..4_000 => {
				let pmt_pid = match millis / 50 % 2 {
					0 => MOVED_PMT_PID,
					_ => PMT_PID,
				};
				catalog.modify(None).unwrap().ext.mpegts.program = Some(program(pmt_pid));
			}
			_ => {}
		}
		write_marked(&mut audio, millis, 0x21);
		settle(&mut export, &mut frames).await;
	}
	let _finished = audio.finish().unwrap();
	catalog.finish().unwrap();
	drain(&mut export, &mut frames).await;

	let pats = pats(&frames);
	assert!(pats.len() > 2, "{pats:?}");
	let mut named = std::collections::HashMap::new();
	for &(version, pmt_pid) in &pats {
		assert_eq!(*named.entry(version).or_insert(pmt_pid), pmt_pid, "{pats:?}");
	}
	let mut pmt_pid = None;
	for packet in packets(&frames) {
		if let Some((_, pid)) = pat(packet) {
			pmt_pid = Some(pid);
		}
		if [PMT_PID, MOVED_PMT_PID].contains(&pid(packet)) {
			assert_eq!(Some(pid(packet)), pmt_pid, "a PMT packet off the PID its PAT names");
		}
	}
}

/// A PMT moved before any table has gone out: every PMT packet rides the PID the PAT before it
/// names, whether or not the tables on the old PID still go out, and the export ends on the new.
#[tokio::test(start_paused = true)]
async fn a_pmt_moved_before_its_tables_go_out_moves_behind_them() {
	const MOVED_PMT_PID: u16 = 0x30;
	let span = Span {
		streams: &[(AUDIO, AUDIO_PID, &[])],
	};
	let frames = reexport_frames(
		&[(PMT_PID, &span), (MOVED_PMT_PID, &span)],
		OPENING,
		25,
		Feed::Buffered { rate: 150_400 },
	)
	.await;
	assert_eq!(pats(&frames), [(0, PMT_PID), (1, MOVED_PMT_PID)]);
	assert_eq!(
		layouts(&tables(&frames, MOVED_PMT_PID)),
		[(0, vec![(AUDIO, AUDIO_PID)])]
	);
	let mut named = None;
	for packet in packets(&frames) {
		named = pat(packet).map(|(_, pid)| pid).or(named);
		if [PMT_PID, MOVED_PMT_PID].contains(&pid(packet)) {
			assert_eq!(Some(pid(packet)), named, "a PMT packet off the PID its PAT names");
		}
	}
}

/// An SCTE-35 `splice_null` section.
const CUE: &[u8] = &[
	0xfc, 0x30, 0x1b, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xff, 0xf0, 0x0a, 0x05, 0x00, 0x00, 0x2b, 0xb4, 0x7f,
	0xdf, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0xad, 0x25, 0xe8, 0x39,
];

#[tokio::test(start_paused = true)]
async fn a_failed_track_drains_before_its_pmt_entry_is_withdrawn() {
	let (mut broadcast, consumer, mut catalog) = broadcast();
	let (_, mut failed) = aac_track(&mut broadcast, &mut catalog, Some(AUDIO_PID));
	let (_, mut kept) = aac_track(&mut broadcast, &mut catalog, Some(OTHER_AUDIO_PID));
	let mut export = export_of(&consumer).await;
	let start = kio::clock::now();
	let mut frames = Vec::new();
	live(
		&mut export,
		&mut frames,
		start,
		&mut [(&mut failed, 0x41), (&mut kept, 0x42)],
		0,
		3_000,
	)
	.await;
	drop(failed);
	live(&mut export, &mut frames, start, &mut [(&mut kept, 0x42)], 3_000, 7_000).await;

	assert_eq!(
		layouts(&tables(&frames, OWN_PMT_PID)),
		[
			(0, vec![(AUDIO, AUDIO_PID), (AUDIO, OTHER_AUDIO_PID)]),
			(1, vec![(AUDIO, OTHER_AUDIO_PID)])
		]
	);
	let (withdrawn, table) = tables_at(&frames, OWN_PMT_PID)
		.into_iter()
		.find(|(_, table)| table.version == 1)
		.unwrap();
	assert_eq!(table.pcr_pid, OTHER_AUDIO_PID);
	let packets: Vec<_> = packets(&frames).collect();
	assert!(packets[withdrawn + 1..].iter().all(|packet| pid(packet) != AUDIO_PID));
	assert_eq!(marks(&frames, AUDIO_PID, &[0x41]).len(), 150);
	assert!(marks(&frames, OTHER_AUDIO_PID, &[0x42]).len() > 150);
}

#[tokio::test(start_paused = true)]
async fn a_cue_just_past_its_placement_still_goes_out_before_the_splice() {
	let (mut broadcast, consumer, mut catalog) = broadcast();
	let (_, mut audio) = aac_track(&mut broadcast, &mut catalog, Some(AUDIO_PID));
	let cue = broadcast.unique_track(".scte35", hang::container::track_info(hang::catalog::PRIORITY.video));
	catalog.modify(None).unwrap().ext.mpegts.tracks.insert(
		cue.name().to_string(),
		super::catalog::Track {
			pid: DATA_PID,
			verbatim: Some(super::catalog::Verbatim::new(0x86, super::catalog::Framing::Section)),
			..super::catalog::Track::new(DATA_PID)
		},
	);
	let mut cue = Writer::new(cue, crate::catalog::hang::Wire::legacy(crate::container::Kind::Data));
	let mut export = export_of(&consumer).await;
	let start = kio::clock::now();
	let mut frames = Vec::new();
	live(&mut export, &mut frames, start, &mut [(&mut audio, 0x41)], 0, 5_020).await;
	kio::clock::sleep_until(start.saturating_add(Duration::from_millis(5_011))).await;

	let time_signal = |splice_ms: u32| {
		let mut section = vec![0xfc, 0x30, 0x16, 0, 0];
		section.extend_from_slice(&90_000u32.to_be_bytes()); // pts_adjustment: one second
		section.extend_from_slice(&[0, 0xff, 0xf0, 5, 6, 0xfe]);
		section.extend_from_slice(&(splice_ms * 90 - 90_000).to_be_bytes());
		section.extend_from_slice(&[0, 0]);
		section.extend_from_slice(&super::psi::CRC.checksum(&section).to_be_bytes());
		section
	};
	let upcoming = time_signal(4_000);
	let expired = time_signal(3_005);
	for (placement, section) in [(3_000, &upcoming), (3_001, &expired)] {
		cue.write(Frame {
			timestamp: moq_net::Timestamp::from_millis(placement).unwrap(),
			decode: None,
			duration: None,
			payload: bytes::Bytes::copy_from_slice(section),
			keyframe: true,
		})
		.unwrap();
		cue.cut(None).unwrap();
	}
	live(&mut export, &mut frames, start, &mut [(&mut audio, 0x41)], 5_020, 7_000).await;

	let frame = frames
		.iter()
		.find(|frame| frame.payload.windows(upcoming.len()).any(|payload| payload == upcoming))
		.expect("the timed cue survived");
	let stamp = Duration::try_from(frame.timestamp).unwrap();
	assert!(
		(Duration::from_secs(3)..Duration::from_secs(4)).contains(&stamp),
		"{stamp:?}"
	);
	assert!(
		frames
			.iter()
			.all(|frame| { !frame.payload.windows(expired.len()).any(|payload| payload == expired) })
	);
}

/// Two streams starting together each revise the tables, the first behind a cue that waits for its
/// placement. The revisions still go out in order: where both are due at once, the later alone.
#[tokio::test(start_paused = true)]
async fn revisions_due_together_go_out_in_order() {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let mut catalog = crate::catalog::Producer::new(
		&mut broadcast,
		crate::catalog::Config::default().with_catalog(crate::catalog::hang::Catalog::<Ext>::default()),
	)
	.unwrap();
	let (_, mut first) = aac_track(&mut broadcast, &mut catalog, Some(AUDIO_PID));
	let mut frames = Vec::new();
	let start = kio::clock::now();
	let mut export = export_of(&consumer).await;
	live(&mut export, &mut frames, start, &mut [(&mut first, 0x21)], 0, 3_000).await;

	// A cue and an AAC track start together, the cue muxed first, on the lower PID: its
	// revision waits with it for its placement, the AAC track's goes out now.
	let track = broadcast.unique_track(".scte35", hang::container::track_info(hang::catalog::PRIORITY.video));
	let entry = super::catalog::Track {
		pid: DATA_PID,
		descriptors: Vec::new(),
		verbatim: Some(super::catalog::Verbatim::new(0x86, super::catalog::Framing::Section)),
		pes_packet: None,
	};
	catalog
		.modify(None)
		.unwrap()
		.ext
		.mpegts
		.tracks
		.insert(track.name().to_string(), entry);
	let mut cue = Writer::new(track, crate::catalog::hang::Wire::legacy(crate::container::Kind::Data));
	let (_, mut added) = aac_track(&mut broadcast, &mut catalog, Some(OTHER_AUDIO_PID));
	settle(&mut export, &mut frames).await;
	kio::clock::sleep_until(start.saturating_add(Duration::from_millis(3_000))).await;
	cue.write(Frame {
		timestamp: moq_net::Timestamp::from_millis(3_000).unwrap(),
		decode: None,
		duration: None,
		payload: bytes::Bytes::from_static(CUE),
		keyframe: true,
	})
	.unwrap();
	cue.cut(None).unwrap();
	live(
		&mut export,
		&mut frames,
		start,
		&mut [(&mut first, 0x21), (&mut added, 0x21)],
		3_000,
		6_000,
	)
	.await;
	for track in [&mut first, &mut added, &mut cue] {
		track.finish_in_place().unwrap();
	}
	catalog.finish().unwrap();
	drain(&mut export, &mut frames).await;

	let tables = tables(&frames, OWN_PMT_PID);
	for pair in tables.windows(2) {
		let ahead = (pair[1].version + 32 - pair[0].version) % 32;
		assert!((1..=2).contains(&ahead), "{tables:?}");
	}
	let pids: Vec<u16> = tables.last().unwrap().streams.iter().map(|es| es.1).collect();
	assert_eq!(pids, [AUDIO_PID, DATA_PID, OTHER_AUDIO_PID], "{tables:?}");
}

/// A stream taking a PID over from a buffered one goes out on its own model, not the one
/// before it: a private section larger than the AAC buffer before it still goes out.
#[tokio::test(start_paused = true)]
async fn a_stream_taking_a_pid_over_leaves_the_buffer_before_it() {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let mut catalog = crate::catalog::Producer::new(
		&mut broadcast,
		crate::catalog::Config::default().with_catalog(crate::catalog::hang::Catalog::<Ext>::default()),
	)
	.unwrap();
	let (_, mut first) = aac_track(&mut broadcast, &mut catalog, Some(AUDIO_PID));
	let (name, mut before) = aac_track(&mut broadcast, &mut catalog, Some(DATA_PID));
	let mut frames = Vec::new();
	let start = kio::clock::now();
	let mut export = export_of(&consumer).await;
	live(
		&mut export,
		&mut frames,
		start,
		&mut [(&mut first, 0x21), (&mut before, 0x21)],
		0,
		3_000,
	)
	.await;
	remove(&mut catalog, &name);
	let _finished = before.finish().unwrap();
	live(&mut export, &mut frames, start, &mut [(&mut first, 0x21)], 3_000, 6_000).await;

	let track = broadcast.unique_track(".private", hang::container::track_info(hang::catalog::PRIORITY.video));
	let entry = super::catalog::Track {
		pid: DATA_PID,
		descriptors: Vec::new(),
		verbatim: Some(super::catalog::Verbatim::new(0x05, super::catalog::Framing::Section)),
		pes_packet: None,
	};
	catalog
		.modify(None)
		.unwrap()
		.ext
		.mpegts
		.tracks
		.insert(track.name().to_string(), entry);
	let mut private = Writer::new(track, crate::catalog::hang::Wire::legacy(crate::container::Kind::Data));
	settle(&mut export, &mut frames).await;
	kio::clock::sleep_until(start.saturating_add(Duration::from_millis(6_000))).await;
	let mut section = vec![0x80, 0x7f, 0xfd];
	section.resize(4_096, 0xab);
	private
		.write(Frame {
			timestamp: moq_net::Timestamp::from_millis(6_000).unwrap(),
			decode: None,
			duration: None,
			payload: bytes::Bytes::from(section),
			keyframe: true,
		})
		.unwrap();
	private.cut(None).unwrap();
	live(&mut export, &mut frames, start, &mut [(&mut first, 0x21)], 6_000, 9_000).await;
	for track in [&mut first, &mut private] {
		track.finish_in_place().unwrap();
	}
	catalog.finish().unwrap();
	drain(&mut export, &mut frames).await;

	let layout = layouts(&tables(&frames, OWN_PMT_PID));
	assert_eq!(layout.last().unwrap().1, [(AUDIO, AUDIO_PID), (0x05, DATA_PID)]);
	let sent = packets(&frames).filter(|packet| pid(packet) == DATA_PID && packet[4..].iter().all(|&b| b == 0xab));
	assert_eq!(sent.count(), 4_096 / 184 - 1, "the section went out whole");
}
/// A stream added while one that left drains, the two too many for a section beside the rest,
/// fails the export: a PMT that cannot list its program is refused, not cut short.
#[tokio::test(start_paused = true)]
async fn a_stream_too_many_for_the_pmt_section_fails_the_export() {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let mut catalog = crate::catalog::Producer::new(
		&mut broadcast,
		crate::catalog::Config::default().with_catalog(crate::catalog::hang::Catalog::<Ext>::default()),
	)
	.unwrap();
	// A stream with 255 bytes of descriptors: three fit a section, four do not.
	fn track(
		broadcast: &mut moq_net::broadcast::Producer,
		catalog: &mut crate::catalog::Producer<Ext>,
		pid: u16,
	) -> (String, Writer) {
		let (name, writer) = aac_track(broadcast, catalog, Some(pid));
		let descriptor = super::catalog::Descriptor {
			tag: 0x80,
			data: bytes::Bytes::from(vec![pid as u8; 250]),
		};
		catalog
			.modify(None)
			.unwrap()
			.ext
			.mpegts
			.tracks
			.get_mut(&name)
			.unwrap()
			.descriptors = vec![descriptor];
		(name, writer)
	}
	let (_, mut first) = track(&mut broadcast, &mut catalog, AUDIO_PID);
	let (_, mut second) = track(&mut broadcast, &mut catalog, OTHER_AUDIO_PID);
	let (name, mut leaving) = track(&mut broadcast, &mut catalog, 0x105);
	let mut frames = Vec::new();
	let start = kio::clock::now();
	let mut export = export_of(&consumer).await;
	let mut tracks = [(&mut first, 0x21), (&mut second, 0x21), (&mut leaving, 0x21)];
	live(&mut export, &mut frames, start, &mut tracks, 0, 3_000).await;
	remove(&mut catalog, &name);
	let (_, mut added) = track(&mut broadcast, &mut catalog, 0x106);
	let mut tracks = [
		(&mut first, 0x21),
		(&mut second, 0x21),
		(&mut leaving, 0x21),
		(&mut added, 0x21),
	];
	let err = kio::clock::timeout(DELAY * 2, async {
		loop {
			for (track, mark) in tracks.iter_mut() {
				write_marked(track, start.elapsed().as_millis() as u64, *mark);
			}
			kio::clock::sleep(Duration::from_millis(20)).await;
			while let Ok(next) = kio::clock::timeout(Duration::from_millis(1), export.next()).await {
				if let Err(err) = next {
					return err;
				}
			}
		}
	})
	.await
	.expect("the export fails");
	assert!(err.to_string().contains("exceeds 1021 bytes"), "{err}");
}

/// Tracks the catalog takes back before sending anything, their sources left open, go with
/// it, each on a PID of its own as they are.
#[tokio::test(start_paused = true)]
async fn tracks_withdrawn_before_sending_anything_go() {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let mut catalog = crate::catalog::Producer::new(
		&mut broadcast,
		crate::catalog::Config::default().with_catalog(crate::catalog::hang::Catalog::<Ext>::default()),
	)
	.unwrap();
	let (_, mut first) = aac_track(&mut broadcast, &mut catalog, Some(AUDIO_PID));
	let mut frames = Vec::new();
	let start = kio::clock::now();
	let mut export = export_of(&consumer).await;
	live(&mut export, &mut frames, start, &mut [(&mut first, 0x21)], 0, 3_000).await;
	let mut open = Vec::new();
	for at in (3_000..8_000).step_by(1_000) {
		let (name, withdrawn) = aac_track(&mut broadcast, &mut catalog, None);
		live(&mut export, &mut frames, start, &mut [(&mut first, 0x21)], at, at + 500).await;
		remove(&mut catalog, &name);
		live(
			&mut export,
			&mut frames,
			start,
			&mut [(&mut first, 0x21)],
			at + 500,
			at + 1_000,
		)
		.await;
		open.push(withdrawn);
	}
	assert_eq!(export.tracks(), 1);
	let _finished = first.finish().unwrap();
	catalog.finish().unwrap();
	drain(&mut export, &mut frames).await;
	drop(open);
}

/// Write a frame stamped `millis`, filled with its mark, to each of `tracks` for each 20 ms
/// from `from` to `to`, `millis` after `start`, as a live source does, the export keeping up.
async fn live<S: crate::catalog::Stream>(
	export: &mut super::Export<S>,
	frames: &mut Vec<Frame>,
	start: kio::clock::Instant,
	tracks: &mut [(&mut Writer, u8)],
	from: u64,
	to: u64,
) where
	S::Ext: super::catalog::Catalog,
{
	for millis in (from..to).step_by(20) {
		kio::clock::sleep_until(start.saturating_add(Duration::from_millis(millis))).await;
		for (track, mark) in tracks.iter_mut() {
			write_marked(track, millis, *mark);
		}
		settle(export, frames).await;
	}
}

/// A broadcast and its `mpegts` catalog.
fn broadcast() -> (
	moq_net::broadcast::Producer,
	moq_net::broadcast::Consumer,
	crate::catalog::Producer<Ext>,
) {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let catalog = crate::catalog::Producer::new(
		&mut broadcast,
		crate::catalog::Config::default().with_catalog(crate::catalog::hang::Catalog::<Ext>::default()),
	)
	.unwrap();
	(broadcast, consumer, catalog)
}

/// The rate of `packets` a slot.
fn rate(packets: u64) -> u64 {
	packets * 188 * 8 * 40
}

/// The PCR moves only once the whole PMT naming its new PID is out: at a rate low enough
/// that the PMT spans slots, no PCR goes out there before the PMT's last packet.
#[tokio::test(start_paused = true)]
async fn the_clock_moves_behind_the_last_packet_of_the_pmt_naming_its_pid() {
	let (mut broadcast, consumer, mut catalog) = broadcast();
	let (name, mut clock) = aac_track(&mut broadcast, &mut catalog, Some(AUDIO_PID));
	let (_, mut other) = aac_track(&mut broadcast, &mut catalog, Some(OTHER_AUDIO_PID));
	let mut frames = Vec::new();
	let start = kio::clock::now();
	let mut export = export_of(&consumer).await.with_mux_rate(rate(4)).unwrap();
	// Frames 50 ms apart, for room beside the tables; the second track's from 500 ms, for room
	// beside the first tables.
	for millis in (0..6_000).step_by(50) {
		kio::clock::sleep_until(start.saturating_add(Duration::from_millis(millis))).await;
		match millis {
			..3_000 => write_marked(&mut clock, millis, 0x21),
			// The revision moving the clock lays three packets of PMT, in slots of four.
			3_000 => {
				let mut guard = catalog.modify(None).unwrap();
				guard.audio.renditions.remove(&name);
				guard.ext.mpegts.tracks.remove(&name);
				guard.ext.mpegts.program_descriptors = (0x80..0x82)
					.map(|tag| super::catalog::Descriptor {
						tag,
						data: bytes::Bytes::from(vec![tag; 250]),
					})
					.collect();
				drop(guard);
				clock.finish_in_place().unwrap();
			}
			_ => {}
		}
		if millis >= 500 {
			write_marked(&mut other, millis, 0x21);
		}
		settle(&mut export, &mut frames).await;
	}
	let _finished = other.finish().unwrap();
	catalog.finish().unwrap();
	drain(&mut export, &mut frames).await;

	let ends: Vec<(usize, u16)> = tables_at(&frames, OWN_PMT_PID)
		.into_iter()
		.map(|(at, table)| (at, table.pcr_pid))
		.collect();
	let mut clocks = Vec::new();
	for (index, packet) in packets(&frames).enumerate() {
		if packet[3] & 0x20 != 0 && packet[4] > 0 && packet[5] & 0x10 != 0 {
			if let Some(&(_, named)) = ends.iter().take_while(|(at, _)| *at < index).last() {
				assert_eq!(pid(packet), named, "a PCR on a PID no whole PMT out names");
			}
			clocks.push(pid(packet));
		}
	}
	clocks.dedup();
	assert_eq!(clocks, [AUDIO_PID, OTHER_AUDIO_PID]);
}

/// A multiplex rate that changes with a revision applies behind it: the slots up to the one
/// the revised PMT starts out in are padded to the old rate, those after it to the new.
#[tokio::test(start_paused = true)]
async fn a_rate_change_applies_behind_the_revision_it_comes_with() {
	const OLD: u64 = 20;
	const NEW: u64 = 30;
	let (mut broadcast, consumer, mut catalog) = broadcast();
	catalog.modify(None).unwrap().ext.mpegts.mux_rate = Some(rate(OLD));
	let (_, mut audio) = aac_track(&mut broadcast, &mut catalog, Some(AUDIO_PID));
	let mut frames = Vec::new();
	let start = kio::clock::now();
	let mut export = export_of(&consumer).await;
	live(&mut export, &mut frames, start, &mut [(&mut audio, 0x21)], 0, 3_000).await;
	{
		let mut guard = catalog.modify(None).unwrap();
		guard.ext.mpegts.mux_rate = Some(rate(NEW));
		guard.ext.mpegts.program_descriptors = vec![super::catalog::Descriptor {
			tag: 0x80,
			data: bytes::Bytes::from_static(&[1, 2, 3, 4]),
		}];
	}
	live(&mut export, &mut frames, start, &mut [(&mut audio, 0x21)], 3_000, 6_000).await;
	let _finished = audio.finish().unwrap();
	catalog.finish().unwrap();
	drain(&mut export, &mut frames).await;

	let frames = super::fixture::slots(&frames);
	let revised = frames
		.iter()
		.position(|frame| {
			tables(std::slice::from_ref(frame), OWN_PMT_PID)
				.iter()
				.any(|table| table.version == 1)
		})
		.expect("a revised PMT");
	let counts: Vec<u64> = frames.iter().map(|frame| frame.payload.len() as u64 / 188).collect();
	// Each recorded rate gains a packet a slot for the export's own clock and framing.
	assert!(
		counts[revised - 20..=revised].iter().all(|&n| n == OLD + 1),
		"{revised}: {counts:?}"
	);
	assert!(
		counts[revised + 1..revised + 20].iter().all(|&n| n == NEW + 1),
		"{revised}: {counts:?}"
	);
}

/// A slower rate sends audio further ahead, so it waits for the frames keyed before it, and the
/// revision that brought it goes out at the faster rate. The first unit past those frames leads
/// the tables again, putting the slower rate in force, rather than the next 500 ms table repeat.
#[tokio::test(start_paused = true)]
async fn a_slower_rate_takes_over_past_the_frames_keyed_before_it() {
	for change in [3_000, 3_400] {
		let counts = rerated(change, &[(change, Some(rate(4)))]).await;
		// Each recorded rate gains a packet a slot for the export's own clock and framing.
		let switch = counts.iter().position(|&(_, n)| n == 5).expect("the slower rate");
		let (at, _) = counts[switch];
		assert!(
			at <= Duration::from_millis(change + 200),
			"changed at {change} ms, in force from {at:?}"
		);
		assert!(counts[..switch].iter().all(|&(_, n)| n == 21), "{counts:?}");
	}
}

/// The tables that put a slower rate in force, past the frames keyed before it, lead the next
/// AAC frame as any revision does: its program config element repeats behind them, for a
/// receiver that tunes in there.
#[tokio::test(start_paused = true)]
async fn a_slower_rate_takes_over_with_the_program_config() {
	let mut quad = vec![0x11, 0x80, 0x04, 0xC4, 0x04, 0x00, 0x21, 0x10, 0x0C];
	quad.extend_from_slice(b"Lavc63.1.101");
	let (mut broadcast, consumer, mut catalog) = broadcast();
	catalog.modify(None).unwrap().ext.mpegts.mux_rate = Some(rate(20));
	let (name, mut audio) = aac_track(&mut broadcast, &mut catalog, Some(AUDIO_PID));
	{
		let mut guard = catalog.modify(None).unwrap();
		let config = guard.audio.renditions.get_mut(&name).unwrap();
		config.channel_count = 4;
		config.description = Some(bytes::Bytes::from(quad));
	}
	let mut frames = Vec::new();
	let start = kio::clock::now();
	let mut export = export_of(&consumer).await;
	// Past the revision, so the rate waits for frames keyed before it rather than riding it.
	live(&mut export, &mut frames, start, &mut [(&mut audio, 0x21)], 0, 3_400).await;
	catalog.modify(None).unwrap().ext.mpegts.mux_rate = Some(rate(4));
	live(&mut export, &mut frames, start, &mut [(&mut audio, 0x21)], 3_400, 6_000).await;
	let _finished = audio.finish().unwrap();
	catalog.finish().unwrap();
	drain(&mut export, &mut frames).await;

	let slots = super::fixture::slots(&frames);
	// Each recorded rate gains a packet a slot for the export's own clock and framing.
	let switch = slots
		.iter()
		.position(|frame| frame.payload.len() / 188 == 5)
		.expect("the slower rate");
	let before = slots[..switch].iter().map(|frame| frame.payload.len() / 188).sum();
	// Each PAT, and each AAC PES a program config element leads, as (packet, is a PAT). A PES
	// carrying the element may trail its tables by older frames, while a table copy covers it.
	let mut events = Vec::new();
	for (index, packet) in packets(&slots).enumerate() {
		if pid(packet) == 0 && packet[1] & 0x40 != 0 {
			events.push((index, true));
		}
		if pid(packet) != AUDIO_PID || packet[1] & 0x40 == 0 {
			continue;
		}
		let at = match packet[3] & 0x20 != 0 {
			true => 5 + usize::from(packet[4]),
			false => 4,
		};
		let data = &packet[at + 9 + usize::from(packet[at + 8])..];
		let header = super::adts::Header::parse(data).unwrap();
		// ID_PCE in the first three bits of the raw data block.
		if data[header.header_len] >> 5 == 5 {
			events.push((index, false));
		}
	}
	for pair in events.windows(2) {
		assert!(
			pair[0].1 || pair[1].1,
			"the element rides only with the tables: {pair:?}"
		);
	}
	// The last tables before the slower rate are the ones that carried it.
	let led = events
		.iter()
		.rposition(|&(index, pat)| pat && index < before)
		.expect("the tables carrying the slower rate");
	assert_eq!(
		events.get(led + 1).map(|&(_, pat)| pat),
		Some(false),
		"the program config element follows the tables carrying the rate"
	);
}

/// A faster rate replacing a slower one still waiting for the frames keyed before it takes over as
/// soon as it would have alone: it sends audio no further ahead than the rate in force.
#[tokio::test(start_paused = true)]
async fn a_faster_rate_replacing_a_waiting_slower_one_takes_over_without_the_wait() {
	for change in [3_000, 3_400] {
		let alone = rerated(change, &[(change + 40, Some(rate(30)))]).await;
		let (alone, _) = *alone.iter().find(|&&(_, n)| n == 31).expect("the faster rate");
		let replaced = rerated(change, &[(change, Some(rate(4))), (change + 40, Some(rate(30)))]).await;
		let (faster, _) = *replaced.iter().find(|&&(_, n)| n == 31).expect("the faster rate");
		assert!(
			faster <= alone,
			"replaced at {change} ms: in force from {faster:?}, alone from {alone:?}"
		);
		assert!(
			replaced.iter().all(|&(_, n)| n != 5),
			"the slower rate never takes over"
		);
	}
}

/// A rate removed while a slower one still waits for the frames keyed before it leaves the output
/// unpadded without that wait: unpadded audio goes no further ahead than either rate sends it.
#[tokio::test(start_paused = true)]
async fn a_rate_removed_while_a_slower_one_waits_unpads_without_the_wait() {
	for change in [3_000, 3_400] {
		let slower = rerated(change, &[(change, Some(rate(4)))]).await;
		let (slower, _) = *slower.iter().find(|&&(_, n)| n == 5).expect("the slower rate");
		let removed = rerated(change, &[(change, Some(rate(4))), (change + 40, None)]).await;
		let (unpadded, _) = *removed.iter().find(|&&(_, n)| n < 21).expect("unpadded");
		assert!(
			unpadded < slower,
			"removed at {change} ms: unpadded from {unpadded:?}, the slower rate from {slower:?}"
		);
	}
}

/// A rate that changes mid-stream counts on from the last byte the old one laid, so every PCR
/// stays the time of its first byte across the change: what each interval between two carries
/// takes exactly as long at the rate it went out at, the old or the new. A PCR is the time of its
/// tenth byte, so the interval across the change has all but the last ten at the old. Both rates leave a
/// fraction of a packet a slot, so the new one counted from the start of the timeline would
/// put the first PCR at it up to a packet off.
#[tokio::test(start_paused = true)]
async fn a_rate_change_keeps_each_pcr_on_its_byte() {
	const OLD: u64 = 700_001;
	const WRAP: u128 = (1 << 33) * 300;
	for new in [333_333, 1_234_567] {
		let ts: Vec<u8> = super::fixture::slots(&rerated_slots(Some(OLD), 3_000, &[(3_000, Some(new))]).await)
			.iter()
			.flat_map(|frame| frame.payload.to_vec())
			.collect();
		let pcrs: Vec<(usize, u128)> = ts
			.chunks(188)
			.enumerate()
			.filter(|(_, packet)| packet[3] & 0x20 != 0 && packet[4] >= 7 && packet[5] & 0x10 != 0)
			.map(|(index, packet)| {
				let base = packet[6..10]
					.iter()
					.fold(0u128, |base, &byte| base << 8 | u128::from(byte))
					<< 1 | u128::from(packet[10] >> 7);
				(
					index,
					base * 300 + (u128::from(packet[10] & 1) << 8 | u128::from(packet[11])),
				)
			})
			.collect();
		let mut phases = Vec::new();
		for pair in pcrs.windows(2) {
			let ((from, before), (to, after)) = (pair[0], pair[1]);
			let bits = (to - from) as u128 * 188 * 8;
			// The clock backs off through the 33-bit wrap at the start.
			let ticks = (after + WRAP - before) % WRAP;
			let [old, new] = [OLD, new].map(|rate| u128::from(rate + kodecs_mpegts::schedule::PACKET));
			// Up to the tenth byte of the first packet at the new rate.
			let across = (bits - 80) * 27_000_000 / old + 80 * 27_000_000 / new;
			let phase = [bits * 27_000_000 / old, across, bits * 27_000_000 / new]
				.iter()
				.position(|&expected| ticks.abs_diff(expected) <= 2);
			phases.push(phase.unwrap_or_else(|| panic!("{new} b/s: {ticks} ticks for {bits} bits at packet {from}")));
		}
		assert!(phases.is_sorted(), "{new} b/s: {phases:?}");
		let across = phases.iter().filter(|&&phase| phase == 1).count();
		assert!(
			across <= 1 && phases.contains(&0) && phases.contains(&2),
			"{new} b/s: {phases:?}"
		);
	}
}

/// Export AAC padded to 20 packets a slot, changing the recorded rate as `changes` say, and each
/// slot's timestamp and packet count.
async fn rerated(from: u64, changes: &[(u64, Option<u64>)]) -> Vec<(Duration, u64)> {
	super::fixture::slots(&rerated_slots(Some(rate(20)), from, changes).await)
		.iter()
		.map(|frame| {
			let at = Duration::from_micros(frame.timestamp.as_micros().unwrap() as u64);
			(at, frame.payload.len() as u64 / 188)
		})
		.collect()
}

/// Export AAC padded to `initial` recorded, changing it as `changes` say, until 3 s past `from`.
async fn rerated_slots(initial: Option<u64>, from: u64, changes: &[(u64, Option<u64>)]) -> Vec<Frame> {
	let (mut broadcast, consumer, mut catalog) = broadcast();
	catalog.modify(None).unwrap().ext.mpegts.mux_rate = initial;
	let (_, mut audio) = aac_track(&mut broadcast, &mut catalog, Some(AUDIO_PID));
	let mut frames = Vec::new();
	let start = kio::clock::now();
	let mut export = export_of(&consumer).await;
	let mut at = 0;
	for &(change, rate) in changes {
		live(&mut export, &mut frames, start, &mut [(&mut audio, 0x21)], at, change).await;
		catalog.modify(None).unwrap().ext.mpegts.mux_rate = rate;
		at = change;
	}
	live(
		&mut export,
		&mut frames,
		start,
		&mut [(&mut audio, 0x21)],
		at,
		from + 3_000,
	)
	.await;
	let _finished = audio.finish().unwrap();
	catalog.finish().unwrap();
	drain(&mut export, &mut frames).await;
	frames
}

/// A track the catalog withdraws before the PMT lists it, while its first frames wait in the
/// jitter buffer, and lists again under the same name is the same stream: it is read on.
#[tokio::test(start_paused = true)]
async fn a_track_withdrawn_before_its_listing_is_read_on_when_it_returns() {
	withdraw_and_return(false).await;
}

/// As above, with the first frames it sent before leaving going out, which lists it, and the
/// rest still waiting when it returns.
#[tokio::test(start_paused = true)]
async fn a_track_withdrawn_before_its_listing_is_read_on_when_it_returns_listed() {
	withdraw_and_return(true).await;
}

/// Withdraw a track whose first frames wait in the jitter buffer, let some of them go out when
/// `listed`, and list it again: the frames it sends after returning go out.
async fn withdraw_and_return(listed: bool) {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let mut catalog = crate::catalog::Producer::new(
		&mut broadcast,
		crate::catalog::Config::default().with_catalog(crate::catalog::hang::Catalog::<Ext>::default()),
	)
	.unwrap();
	let (_, mut first) = aac_track(&mut broadcast, &mut catalog, Some(AUDIO_PID));
	let mut frames = Vec::new();
	let start = kio::clock::now();
	let mut export = export_of(&consumer).await;
	live(&mut export, &mut frames, start, &mut [(&mut first, 0x21)], 0, 2_000).await;

	let (name, mut second) = aac_track(&mut broadcast, &mut catalog, Some(OTHER_AUDIO_PID));
	live(
		&mut export,
		&mut frames,
		start,
		&mut [(&mut first, 0x21), (&mut second, 0x31)],
		2_000,
		2_100,
	)
	.await;
	let config = catalog.modify(None).unwrap().audio.renditions[&name].clone();
	remove(&mut catalog, &name);
	settle(&mut export, &mut frames).await;
	let back = match listed {
		true => 2_050 + DELAY.as_millis() as u64,
		false => 2_100,
	};
	live(&mut export, &mut frames, start, &mut [(&mut first, 0x21)], 2_100, back).await;
	assert_eq!(
		marks(&frames, OTHER_AUDIO_PID, &[0x31]).is_empty(),
		!listed,
		"its frames went out before it returned"
	);
	let mut guard = catalog.modify(None).unwrap();
	guard.audio.renditions.insert(name.clone(), config);
	guard
		.ext
		.mpegts
		.tracks
		.insert(name, super::catalog::Track::new(OTHER_AUDIO_PID));
	drop(guard);
	live(
		&mut export,
		&mut frames,
		start,
		&mut [(&mut first, 0x21), (&mut second, 0x32)],
		back,
		back + 1_000,
	)
	.await;
	let _finished = first.finish().unwrap();
	let _finished = second.finish().unwrap();
	catalog.finish().unwrap();
	drain(&mut export, &mut frames).await;

	assert_eq!(
		marks(&frames, OTHER_AUDIO_PID, &[0x31, 0x32]).last(),
		Some(&0x32),
		"the returned track went out"
	);
}

/// A stream waiting for a PID that one before it still drains keeps off that PID's buffer, a
/// rate change between them too: a private section larger than the AAC buffer after it goes out.
#[tokio::test(start_paused = true)]
async fn a_stream_waiting_for_a_pid_leaves_its_buffer_through_a_rate_change() {
	let (mut broadcast, consumer, mut catalog) = broadcast();
	catalog.modify(None).unwrap().ext.mpegts.mux_rate = Some(rate(20));
	let (_, mut first) = aac_track(&mut broadcast, &mut catalog, Some(AUDIO_PID));
	let track = broadcast.unique_track(".private", hang::container::track_info(hang::catalog::PRIORITY.video));
	let private_name = track.name().to_string();
	let entry = super::catalog::Track {
		pid: DATA_PID,
		descriptors: Vec::new(),
		verbatim: Some(super::catalog::Verbatim::new(0x05, super::catalog::Framing::Section)),
		pes_packet: None,
	};
	catalog
		.modify(None)
		.unwrap()
		.ext
		.mpegts
		.tracks
		.insert(private_name.clone(), entry);
	let mut private = Writer::new(track, crate::catalog::hang::Wire::legacy(crate::container::Kind::Data));
	let mut frames = Vec::new();
	let start = kio::clock::now();
	let mut export = export_of(&consumer).await;
	live(&mut export, &mut frames, start, &mut [(&mut first, 0x21)], 0, 3_000).await;
	let mut section = vec![0x80, 0x7f, 0xfd];
	section.resize(4_096, 0xab);
	private
		.write(Frame {
			timestamp: moq_net::Timestamp::from_millis(3_000).unwrap(),
			decode: None,
			duration: None,
			payload: bytes::Bytes::from(section),
			keyframe: true,
		})
		.unwrap();
	private.cut(None).unwrap();
	live(&mut export, &mut frames, start, &mut [(&mut first, 0x21)], 3_000, 3_100).await;
	// The section is still held when the catalog hands its PID to AAC and raises the rate.
	{
		let mut guard = catalog.modify(None).unwrap();
		guard.ext.mpegts.tracks.remove(&private_name);
		guard.ext.mpegts.mux_rate = Some(rate(30));
	}
	let _finished = private.finish().unwrap();
	let (_, mut after) = aac_track(&mut broadcast, &mut catalog, Some(DATA_PID));
	live(
		&mut export,
		&mut frames,
		start,
		&mut [(&mut first, 0x21), (&mut after, 0x22)],
		3_100,
		9_000,
	)
	.await;
	for track in [&mut first, &mut after] {
		track.finish_in_place().unwrap();
	}
	catalog.finish().unwrap();
	drain(&mut export, &mut frames).await;

	let sent = packets(&frames).filter(|packet| pid(packet) == DATA_PID && packet[4..].iter().all(|&b| b == 0xab));
	assert_eq!(sent.count(), 4_096 / 184 - 1, "the section went out whole");
	assert!(
		!marks(&frames, DATA_PID, &[0x22]).is_empty(),
		"the AAC after it went out"
	);
}

/// The empty PMT leaves room for a matching track to join the same program, whether
/// the last match retired or its PID stopped matching while the source stayed live.
#[tokio::test(start_paused = true)]
async fn selection_waits_through_an_empty_program() {
	for padding in [None, Some(rate(12))] {
		selection_gap(padding).await;
	}
}

async fn selection_gap(padding: Option<u64>) {
	let (mut broadcast, consumer, mut catalog) = broadcast();
	let (name, mut first) = aac_track(&mut broadcast, &mut catalog, Some(AUDIO_PID));
	let (_, mut ignored) = aac_track(&mut broadcast, &mut catalog, Some(DATA_PID));
	let mut export = export_of(&consumer).await.with_tracks([
		super::TrackFilter::Pid(AUDIO_PID),
		super::TrackFilter::Pid(OTHER_AUDIO_PID),
	]);
	if let Some(rate) = padding {
		export = export.with_mux_rate(rate).unwrap();
	}
	let mut frames = Vec::new();
	let start = kio::clock::now();
	live(
		&mut export,
		&mut frames,
		start,
		&mut [(&mut first, 0x21), (&mut ignored, 0x22)],
		0,
		3_000,
	)
	.await;
	let demand = first.demand();
	assert!(demand.wanted());
	assert!(!ignored.demand().wanted());
	let _retired = if padding.is_some() {
		remove(&mut catalog, &name);
		Some(first.finish().unwrap())
	} else {
		catalog.modify(None).unwrap().ext.mpegts.tracks.remove(&name);
		None
	};
	live(
		&mut export,
		&mut frames,
		start,
		&mut [(&mut ignored, 0x22)],
		3_000,
		6_000,
	)
	.await;
	assert!(!demand.wanted(), "padding={padding:?}");
	assert!(export.stats().streams.is_empty());
	let empty = tables(&frames, OWN_PMT_PID).pop().unwrap();
	assert!(empty.streams.is_empty());
	assert!(packets(&frames).any(|packet| pid(packet) == empty.pcr_pid && packet[5] & 0x10 != 0));
	let (_, mut second) = aac_track(&mut broadcast, &mut catalog, Some(OTHER_AUDIO_PID));
	live(
		&mut export,
		&mut frames,
		start,
		&mut [(&mut second, 0x23)],
		6_000,
		9_000,
	)
	.await;
	let _end = second.finish().unwrap();
	catalog.finish().unwrap();
	drain(&mut export, &mut frames).await;
	let pmts = tables(&frames, OWN_PMT_PID);
	assert_eq!(
		layouts(&pmts),
		[
			(0, vec![(AUDIO, AUDIO_PID)]),
			(1, vec![]),
			(2, vec![(AUDIO, OTHER_AUDIO_PID)])
		]
	);
	assert_eq!(pmts[0].pcr_pid, AUDIO_PID);
	assert_ne!(pmts[1].pcr_pid, 0x1fff);
	assert_eq!(pmts[2].pcr_pid, OTHER_AUDIO_PID);
	assert!(!marks(&frames, OTHER_AUDIO_PID, &[0x23]).is_empty());
	assert!(packets(&frames).all(|packet| pid(packet) != DATA_PID));
}

/// The last stream can leave just as the catalog closes, with no later media to carry the PMT.
#[tokio::test(start_paused = true)]
async fn selection_drains_the_last_revision() {
	for delay in [Duration::ZERO, DELAY] {
		let (mut broadcast, consumer, mut catalog) = broadcast();
		let (name, mut audio) = aac_track(&mut broadcast, &mut catalog, Some(AUDIO_PID));
		let source = crate::source::announced(&consumer).await;
		let mut export = super::export_test::open_ts(source, crate::catalog::CatalogFormat::Hang, delay)
			.await
			.unwrap()
			.with_replay()
			.with_tracks([super::TrackFilter::Pid(AUDIO_PID)]);
		let mut frames = Vec::new();
		live(
			&mut export,
			&mut frames,
			kio::clock::now(),
			&mut [(&mut audio, 0x21)],
			0,
			3_000,
		)
		.await;
		assert!(!frames.is_empty());
		remove(&mut catalog, &name);
		// The catalog and the last group can arrive on different streams in either order.
		settle(&mut export, &mut frames).await;
		write_marked(&mut audio, 3_000, 0x31);
		let _end = audio.finish().unwrap();
		catalog.finish().unwrap();
		drain(&mut export, &mut frames).await;
		assert_eq!(marks(&frames, AUDIO_PID, &[0x31]), [0x31]);
		assert_eq!(
			layouts(&tables(&frames, OWN_PMT_PID)),
			[(0, vec![(AUDIO, AUDIO_PID)]), (1, vec![])],
			"delay {delay:?}"
		);
	}
}

/// Take only the cue, ignoring the recorded rate and the audio stream which provided the PCR.
#[tokio::test(start_paused = true)]
async fn selection_can_export_only_sections() {
	let (mut broadcast, consumer, mut catalog) = broadcast();
	let (_, audio) = aac_track(&mut broadcast, &mut catalog, Some(AUDIO_PID));
	let cue = broadcast.unique_track(".scte35", hang::container::track_info(hang::catalog::PRIORITY.text));
	let mut entry = super::Track::new(DATA_PID);
	entry.verbatim = Some(super::Verbatim::new(0x86, super::Framing::Section));
	{
		let mut snapshot = catalog.modify(None).unwrap();
		snapshot.ext.mpegts.mux_rate = Some(rate(20));
		snapshot.ext.mpegts.tracks.insert(cue.name().into(), entry);
	}
	let mut cue = Writer::new(cue, crate::catalog::hang::Wire::legacy(crate::container::Kind::Data));
	for ms in [1000, 1100] {
		cue.write(crate::container::test_util::raw_frame(
			ms * 1000,
			super::export_test::CUE,
			true,
		))
		.unwrap();
	}
	let _end = cue.finish().unwrap();
	catalog.finish().unwrap();
	for (before, after) in [(false, false), (true, false), (false, true)] {
		let mut export = export_of(&consumer).await;
		if before {
			export = export.with_mux_rate(rate(10)).unwrap();
		}
		export = export.with_tracks([super::TrackFilter::Kind(super::TrackKind::Scte35)]);
		if after {
			export = export.with_mux_rate(rate(10)).unwrap();
		}
		let mut frames = Vec::new();
		drain(&mut export, &mut frames).await;
		let pmts = tables(&frames, OWN_PMT_PID);
		assert_eq!(layouts(&pmts), [(0, vec![(0x86, DATA_PID)])]);
		let clock = pmts[0].pcr_pid;
		assert!(![DATA_PID, 0x1fff].contains(&clock));
		assert!(packets(&frames).any(|packet| pid(packet) == clock && packet[5] & 0x10 != 0));
		assert!(packets(&frames).any(|packet| pid(packet) == DATA_PID));
		assert_eq!(packets(&frames).any(|packet| pid(packet) == 0x1fff), before || after);
		assert!(!audio.demand().wanted());
	}
}

//! Two-second HLS segments over in-memory MoQ tracks. Run with
//! `cargo bench -p moq-hls --bench hls_export`.

use std::{fmt, sync::Arc, time::Duration};

use bytes::{Bytes, BytesMut};
use futures::{FutureExt, future::join_all};
use hang::catalog::{AudioCodec, AudioConfig, VideoCodec, VideoConfig};
use moq_hls::{
	bench::{FRAGMENTS, HOLD, RANGES},
	export::{Broadcaster, Config, Rendition, Resource, Route, renditions::Event, segments},
};
use moq_mux::catalog::hang::Catalog;
use moq_net::{Timestamp, track};
use swole::bench;

#[derive(Clone, Copy)]
struct Case {
	groups: u64,
	segments: usize,
	renditions: usize,
	waiters: usize,
}

impl fmt::Display for Case {
	fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
		write!(
			f,
			"{}g_{}s_{}r_{}w",
			self.groups, self.segments, self.renditions, self.waiters
		)
	}
}

const VIDEO: Case = Case {
	groups: 1,
	segments: 1,
	renditions: 1,
	waiters: 1,
};

fn overlaps() -> Vec<Case> {
	[1, 20, 100]
		.into_iter()
		.flat_map(|groups| {
			[1, 16, 128].map(|waiters| Case {
				groups,
				waiters,
				..VIDEO
			})
		})
		.collect()
}

fn spans() -> Vec<Case> {
	[1, 20, 100]
		.into_iter()
		.flat_map(|groups| {
			[1, 8, 32].map(|segments| Case {
				groups,
				segments,
				..VIDEO
			})
		})
		.collect()
}

fn windows() -> Vec<Case> {
	[8, 32, 128]
		.into_iter()
		.flat_map(|segments| {
			[1, 4, 8].map(|renditions| Case {
				segments,
				renditions,
				..VIDEO
			})
		})
		.collect()
}

fn recordings() -> Vec<Case> {
	[16, 128]
		.into_iter()
		.flat_map(|segments| {
			[1, 4].map(|renditions| Case {
				segments,
				renditions,
				..VIDEO
			})
		})
		.collect()
}

struct Fixture {
	case: Case,
	export: Broadcaster,
	renditions: Vec<Arc<Rendition>>,
	ids: Vec<segments::Id>,
	reference: Bytes,
	_tracks: Vec<track::Producer>,
	_catalog: moq_json::snapshot::Producer<Catalog>,
	_broadcast: moq_net::broadcast::Producer,
	_driver: moq_hls::export::Driver,
	runtime: tokio::runtime::Runtime,
}

// VP8 at 30 fps, or 20 ms Opus packets grouped in ones or fives.
fn publish(track: &track::Producer, groups: u64, segment: u64) {
	let frames = if groups == 1 { 60 } else { 100 / groups };
	for index in 0..groups {
		let start = segment * 2000 + index * 2000 / groups;
		let mut group: Option<moq_net::group::Producer> = None;
		for frame in 0..frames {
			let payload: &[u8] = match (groups, frame) {
				(1, 0) => &[0x10, 0, 0, 0x9d, 1, 0x2a, 0x40, 1, 0xf0, 0],
				(1, _) => &[0x31, 0, 0],
				_ => &[0xf8, 0xff, 0xfe],
			};
			let timestamp = Timestamp::from_millis(start + frame * 2000 / (groups * frames)).unwrap();
			let sample = hang::container::Frame {
				timestamp,
				payload: Bytes::from_static(payload),
			};
			if let Some(group) = &mut group {
				sample.write_to(group).unwrap();
			} else {
				let mut buf = BytesMut::new();
				sample.encode(&mut buf).unwrap();
				group = Some(
					track
						.append_group(moq_net::frame::Frame::new(timestamp, buf.freeze()))
						.unwrap(),
				);
			}
		}
		group.unwrap().finish_at(start + 2000 / groups).unwrap();
	}
}

fn fixture(case: Case) -> Fixture {
	build(case, false)
}

fn live(case: Case) -> Fixture {
	build(case, true)
}

fn build(case: Case, live: bool) -> Fixture {
	let runtime = tokio::runtime::Builder::new_current_thread()
		.enable_all()
		.start_paused(true)
		.build()
		.unwrap();
	let _entered = runtime.enter();
	let mut info = moq_net::broadcast::Info::new();
	info.identity = Some("bench".parse().unwrap());
	let broadcast = info.produce();
	let mut catalog = Catalog::default();
	catalog.sync.interval = Some(Duration::from_secs(2));
	let mut tracks = Vec::new();
	for i in 0..case.renditions {
		let name = format!("media{i}");
		let info = track::Info::default()
			.with_timescale(moq_net::Timescale::MILLI)
			.with_max_age(None);
		tracks.push(broadcast.create_track(name.clone(), info).unwrap());
		if case.groups == 1 {
			let mut config = VideoConfig::new(VideoCodec::VP8);
			config.coded_width = Some(320);
			config.coded_height = Some(240);
			config.framerate = Some(30.0);
			catalog.video.renditions.insert(name, config);
		} else {
			catalog
				.audio
				.renditions
				.insert(name, AudioConfig::new(AudioCodec::Opus, 48_000, 2));
		}
	}
	let track = broadcast
		.create_track(hang::Catalog::DEFAULT_NAME, hang::Catalog::default_track_info())
		.unwrap();
	let mut publisher = moq_json::snapshot::Producer::new(track, Default::default());
	publisher.update(&catalog, Timestamp::ZERO).unwrap();
	let origin = moq_tokio::origin::spawn();
	let source = moq_mux::Source::new(origin.consume(), broadcast.consume());
	let mut config = Config::default();
	config.window = Duration::from_secs(2 * case.segments as u64);
	let (export, mut driver) = Broadcaster::new(source, config);
	let waiter = kio::Waiter::noop();
	assert!(driver.poll(&waiter).is_pending());
	let mut renditions = Vec::new();
	let mut events = export.renditions();
	for _ in 0..case.renditions {
		let Some(Event::Added(rendition)) = events.next().now_or_never().unwrap().unwrap() else {
			panic!("missing rendition")
		};
		renditions.push(rendition);
	}
	// Advance the index as we publish so even the longest window starts at zero,
	// before the live subscription's join point moves past the first GOP.
	let first = usize::from(live);
	for sequence in 0..case.segments + first {
		for track in &tracks {
			publish(track, case.groups, sequence as u64);
		}
		assert!(driver.poll(&waiter).is_pending());
	}
	if !live {
		for track in &tracks {
			drop(track.clone().finish().unwrap());
		}
		assert!(driver.poll(&waiter).is_pending());
	}
	let mut cursor = renditions[0].segments();
	let reference = runtime
		.block_on(kio::wait(|waiter| {
			assert!(driver.poll(waiter).is_pending());
			cursor.poll_next(waiter)
		}))
		.unwrap()
		.unwrap()
		.media
		.unwrap();
	// Each part is a moof/mdat pair. Check the payload across the entire segment.
	let mut remaining = &reference[..];
	let mut payload = 0;
	while !remaining.is_empty() {
		for kind in [b"moof", b"mdat"] {
			assert_eq!(&remaining[4..8], kind);
			let size = u32::from_be_bytes(remaining[..4].try_into().unwrap()) as usize;
			assert!(size >= 8);
			if kind == b"mdat" {
				payload += size - 8;
			}
			remaining = &remaining[size..];
		}
	}
	assert_eq!(payload, if case.groups == 1 { 10 + 59 * 3 } else { 100 * 3 });
	let master = export.master_playlist(None);
	assert_eq!(
		m3u8_rs::parse_master_playlist_res(master.as_bytes())
			.unwrap()
			.variants
			.len(),
		case.renditions
	);
	let mut ids = Vec::new();
	for rendition in &renditions {
		let media = rendition.media_playlist(None).unwrap().unwrap();
		let playlist = m3u8_rs::parse_media_playlist_res(media.as_bytes()).unwrap();
		assert_eq!(playlist.segments.len(), case.segments);
		assert_eq!(playlist.end_list, !live);
		assert_eq!(playlist.media_sequence, first as u64);
		for (i, entry) in playlist.segments.iter().enumerate() {
			let route = Route::parse(&format!(
				"/live/@token/{}/{}/{}",
				rendition.kind.as_str(),
				rendition.name,
				entry.uri
			))
			.unwrap();
			let Resource::Segment { segment, .. } = route.resource else {
				panic!("not a segment")
			};
			assert_eq!(segment.at, segments::At::Sequence((first + i) as u64));
			if case.renditions == 1 {
				ids.push(segment);
			}
		}
	}
	drop(_entered);
	Fixture {
		case,
		export,
		renditions,
		ids,
		reference,
		_driver: driver,
		_tracks: tracks,
		_catalog: publisher,
		_broadcast: broadcast,
		runtime,
	}
}

#[bench(args = overlaps(), setup = fixture)]
fn segment_coalesce(f: &Fixture) {
	RANGES.set((0, 0));
	FRAGMENTS.set(0);
	HOLD.with(|hold| *hold.lock() = true);
	// Poll every request before letting even a fully cached range resolve.
	let mut requests = join_all((0..f.case.waiters).map(|_| f.renditions[0].segment(&f.ids[0])));
	assert!((&mut requests).now_or_never().is_none());
	HOLD.with(|hold| *hold.lock() = false);
	for result in f.runtime.block_on(requests) {
		assert_eq!(result.unwrap().unwrap(), f.reference);
	}
	assert_eq!(RANGES.get(), (1, f.case.groups as usize));
	assert_eq!(FRAGMENTS.get(), 1);
}

#[bench(args = spans(), setup = fixture)]
fn segment_transmux(f: &Fixture) {
	RANGES.set((0, 0));
	FRAGMENTS.set(0);
	for id in &f.ids {
		let bytes = f.runtime.block_on(f.renditions[0].segment(id)).unwrap().unwrap();
		assert!(!bytes.is_empty());
	}
	assert_eq!(
		RANGES.get(),
		(f.case.segments, f.case.segments * f.case.groups as usize)
	);
	assert_eq!(FRAGMENTS.get(), f.case.segments);
}

#[bench(args = windows(), setup = live)]
fn playlist(f: &Fixture) {
	std::hint::black_box(f.export.master_playlist(None));
	for rendition in &f.renditions {
		std::hint::black_box(rendition.media_playlist(None).unwrap().unwrap());
	}
}

#[bench(args = recordings(), setup = fixture)]
fn vod_segments(f: &Fixture) {
	for rendition in &f.renditions {
		let mut cursor = rendition.segments();
		for i in 0..f.case.segments {
			let segment = f.runtime.block_on(cursor.next()).unwrap().unwrap();
			assert_eq!(segment.segment, i as u64);
			assert!(!segment.media.unwrap().is_empty());
		}
		assert!(f.runtime.block_on(cursor.next()).unwrap().is_none());
	}
}

fn main() {
	swole::main();
}

#[cfg(feature = "server")]
#[path = "hls_export/reload.rs"]
mod reload;

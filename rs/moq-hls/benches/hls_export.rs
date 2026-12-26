//! Two-second HLS segments over in-memory MoQ tracks. Run with
//! `cargo bench -p moq-hls --bench hls_export`.

use std::{fmt, sync::Arc, time::Duration};

use bytes::{Bytes, BytesMut};
use futures_util::{FutureExt, future::join_all};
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

impl Case {
	/// Responses one round of a fan-out returns: one to every waiter on every rendition.
	fn responses(self) -> usize {
		self.renditions * self.waiters
	}
}

const WAITERS: [usize; 3] = [1, 16, 128];

/// Waiters over the groups in a segment, then over the renditions requested at once.
fn overlaps() -> Vec<Case> {
	[(1, 1), (20, 1), (100, 1), (1, 4), (1, 16)]
		.into_iter()
		.flat_map(|(groups, renditions)| {
			WAITERS.map(|waiters| Case {
				groups,
				renditions,
				waiters,
				..VIDEO
			})
		})
		.collect()
}

/// Waiters on each rendition over the renditions, at a live window of eight segments.
fn audiences() -> Vec<Case> {
	[1, 4, 16]
		.into_iter()
		.flat_map(|renditions| {
			WAITERS.map(|waiters| Case {
				segments: 8,
				renditions,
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
	/// Each rendition's segments, in order.
	ids: Vec<Vec<segments::Id>>,
	/// Each rendition's first segment.
	references: Vec<Bytes>,
	/// The master playlist, and each rendition's media playlist.
	master: String,
	media: Vec<String>,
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

/// Sample bytes in a segment's fragments, one per part, each a `moof` before its `mdat`.
fn samples(mut segment: &[u8]) -> usize {
	let mut bytes = 0;
	while !segment.is_empty() {
		for kind in [b"moof", b"mdat"] {
			let size = u32::from_be_bytes(segment[..4].try_into().unwrap()) as usize;
			assert_eq!(&segment[4..8], kind);
			if kind == b"mdat" {
				bytes += size - 8;
			}
			segment = &segment[size..];
		}
	}
	bytes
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
	let mut publisher =
		moq_json::snapshot::Producer::new(track, moq_json::snapshot::Config::default().with_deltas(false));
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
	let payload = if case.groups == 1 { 10 + 59 * 3 } else { 100 * 3 };
	let references: Vec<_> = renditions
		.iter()
		.map(|rendition| {
			// A segment of many groups yields partway, waking itself, so run each read to its end.
			let mut cursor = rendition.segments();
			let segment = runtime
				.block_on(kio::wait(|waiter| {
					assert!(driver.poll(waiter).is_pending());
					cursor.poll_next(waiter)
				}))
				.unwrap()
				.unwrap();
			let media = segment.media.unwrap();
			assert_eq!(samples(&media), payload);
			media
		})
		.collect();
	let master = export.master_playlist(None);
	assert_eq!(
		m3u8_rs::parse_master_playlist_res(master.as_bytes())
			.unwrap()
			.variants
			.len(),
		case.renditions
	);
	let mut ids = Vec::new();
	let mut media = Vec::new();
	for rendition in &renditions {
		let body = rendition.media_playlist(None).unwrap().unwrap();
		let playlist = m3u8_rs::parse_media_playlist_res(body.as_bytes()).unwrap();
		let mut listed = Vec::new();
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
			listed.push(segment);
		}
		ids.push(listed);
		media.push(body);
	}
	drop(_entered);
	Fixture {
		case,
		export,
		renditions,
		ids,
		references,
		master,
		media,
		_driver: driver,
		_tracks: tracks,
		_catalog: publisher,
		_broadcast: broadcast,
		runtime,
	}
}

/// Every waiter on every rendition asks for the same segment at once, and each rendition
/// answers its own from one fetch.
#[bench(args = overlaps(), setup = fixture, items = Case::responses)]
fn segment_coalesce(f: &Fixture) {
	RANGES.set((0, 0));
	FRAGMENTS.set(0);
	HOLD.with(|hold| *hold.lock() = true);
	// Poll every request before letting even a fully cached range resolve.
	let mut requests = join_all(
		f.renditions
			.iter()
			.zip(&f.ids)
			.flat_map(|(rendition, ids)| (0..f.case.waiters).map(|_| rendition.segment(&ids[0]))),
	);
	assert!((&mut requests).now_or_never().is_none());
	HOLD.with(|hold| *hold.lock() = false);
	let responses = f.runtime.block_on(requests);
	assert_eq!(responses.len(), f.case.responses());
	for (responses, reference) in responses.chunks(f.case.waiters).zip(&f.references) {
		for response in responses {
			assert_eq!(response.as_ref().unwrap().as_ref().unwrap(), reference);
		}
	}
	let renditions = f.case.renditions;
	assert_eq!(RANGES.get(), (renditions, renditions * f.case.groups as usize));
	assert_eq!(FRAGMENTS.get(), renditions);
}

#[bench(args = spans(), setup = fixture)]
fn segment_transmux(f: &Fixture) {
	RANGES.set((0, 0));
	FRAGMENTS.set(0);
	for id in &f.ids[0] {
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

/// Every waiter on every rendition asks for the master playlist, which lists each rendition,
/// so a response grows with the renditions but never with the waiters. The server renders each
/// without waiting, so the requests run one after another.
#[bench(args = audiences(), setup = live, items = Case::responses)]
fn playlist_master_fanout(f: &Fixture) {
	for _ in 0..f.case.responses() {
		assert_eq!(f.export.master_playlist(None), f.master);
	}
}

/// Every waiter on every rendition asks for its media playlist at once, as the server does,
/// checking its init segment and window, so a response costs the same over both axes.
#[bench(args = audiences(), setup = live, items = Case::responses)]
fn playlist_media_fanout(f: &Fixture) {
	let requests = join_all(
		f.renditions
			.iter()
			.flat_map(|rendition| (0..f.case.waiters).map(|_| rendition.playlist(None))),
	);
	let responses = f.runtime.block_on(requests);
	assert_eq!(responses.len(), f.case.responses());
	for (responses, reference) in responses.chunks(f.case.waiters).zip(&f.media) {
		for response in responses {
			assert_eq!(response.as_ref().unwrap().as_ref().unwrap(), reference);
		}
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

//! Exports of a catalog as large as readers accept: 256 renditions in 1 MiB of JSON, so with names
//! of up to 4 KiB each, or fewer with longer ones. The time per frame should follow neither.
//!
//! Run with `cargo bench -p moq-mux --bench catalog_limits`.

use std::fmt;
use std::sync::LazyLock;
use std::task::Poll;
use std::time::Duration;

use bytes::Bytes;
use hang::catalog::{AAC, AudioConfig};
use moq_mux::catalog::hang::Wire;
use moq_mux::container::{Frame, Kind};
use moq_net::Timestamp;

/// `count` audio renditions with names of `name` bytes that differ only at the end, named
/// `<count>x<name>`.
#[derive(Clone, Copy)]
struct Case {
	count: usize,
	name: usize,
}

impl fmt::Display for Case {
	fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
		write!(f, "{}x{}", self.count, self.name)
	}
}

fn cases() -> Vec<Case> {
	[(1, 16), (1, 900_000), (2, 450_000), (256, 16), (256, 3800)]
		.into_iter()
		.map(|(count, name)| Case { count, name })
		.collect()
}

/// Frames queued on each track.
const FRAMES: usize = 32;

static PAUSED: LazyLock<tokio::runtime::Runtime> = LazyLock::new(|| {
	tokio::runtime::Builder::new_current_thread()
		.enable_all()
		.start_paused(true)
		.build()
		.unwrap()
});

type Audio = moq_mux::container::Producer<Wire, AudioConfig>;

struct Published {
	case: Case,
	source: moq_mux::Source,
	stream: Option<moq_mux::catalog::Consumer>,
	catalog: moq_mux::catalog::Producer,
	tracks: Vec<Audio>,
	ended: Vec<moq_mux::container::Finished<Wire, AudioConfig>>,
	_route: moq_net::origin::Route,
	_origin: moq_net::origin::Producer,
	driver: tokio::task::JoinHandle<moq_net::Error>,
}

impl Drop for Published {
	fn drop(&mut self) {
		self.driver.abort();
	}
}

async fn published(case: Case, frames: usize) -> Published {
	let (origin, driver) = moq_net::origin::Producer::new(Default::default());
	let driver = tokio::spawn(moq_net::clock::run(driver));
	let route = origin.route("bench", moq_net::origin::RouteOptions::hidden()).unwrap();
	let catalog = moq_mux::catalog::Producer::new(&mut route.broadcast().clone(), Default::default()).unwrap();
	let stream = catalog.consume().unwrap();
	let reserved = catalog.reserve();
	let pad = "n".repeat(case.name - 5);
	let mut tracks: Vec<Audio> = (0..case.count)
		.map(|index| {
			let info = catalog.track_info(hang::catalog::PRIORITY.audio);
			let track = route
				.broadcast()
				.create_track(format!("{pad}{index:05}"), info)
				.unwrap();
			let mut config = AudioConfig::new(AAC { profile: 2 }, 44100, 2);
			config.description = Some(Bytes::from_static(&[0x12, 0x10]));
			reserved.audio(track, Wire::legacy(Kind::Audio), config).unwrap()
		})
		.collect();
	drop(reserved);
	for index in 0..frames {
		for track in &mut tracks {
			let timestamp = Timestamp::from_millis(index as u64 * 20).unwrap();
			let frame = Frame::new(timestamp, Bytes::from_static(b"audio-frame"));
			track.write(frame.with_keyframe(index == 0)).unwrap();
		}
	}
	route.announce().unwrap();
	let resolved = origin.consume().request("bench", None).await.unwrap();
	Published {
		case,
		source: moq_mux::Source::new(origin.consume(), resolved),
		stream: Some(stream),
		catalog,
		tracks,
		ended: Vec::new(),
		_route: route,
		_origin: origin,
		driver,
	}
}

/// Every queued frame of a finished broadcast, exported.
mod frames {
	use swole::bench;

	use super::{Case, FRAMES, PAUSED, Published, cases, published};

	struct Opened<E> {
		export: E,
		published: Published,
	}

	fn finished(case: Case) -> Published {
		let mut published = PAUSED.block_on(published(case, FRAMES));
		for track in published.tracks.drain(..) {
			published.ended.push(track.finish().unwrap());
		}
		published.catalog.finish().unwrap();
		published
	}

	type Mkv = moq_mux::container::mkv::Export<moq_mux::catalog::Consumer>;
	type Ts = moq_mux::container::ts::Export<moq_mux::catalog::Consumer>;
	type Fmp4 = moq_mux::container::fmp4::Export<moq_mux::catalog::Consumer>;
	type Flv = moq_mux::container::flv::Export<moq_mux::catalog::Consumer>;

	fn mkv_opened(case: Case) -> Opened<Mkv> {
		let mut published = finished(case);
		let stream = published.stream.take().unwrap();
		let export = Mkv::new(published.source.clone(), stream).with_fragment_duration(std::time::Duration::ZERO);
		Opened { export, published }
	}

	#[bench(args = cases(), setup = mkv_opened, items = |case: Case| case.count * FRAMES)]
	fn mkv(mut opened: Opened<Mkv>) -> Published {
		let chunks = PAUSED.block_on(async {
			let mut chunks = 0;
			while opened.export.next().await.unwrap().is_some() {
				chunks += 1;
			}
			chunks
		});
		assert_eq!(chunks, 1 + opened.published.case.count * FRAMES);
		opened.published
	}

	/// A program carries at most as many audio streams as its PMT section has room for.
	fn ts_cases() -> Vec<Case> {
		[(1, 16), (1, 900_000), (2, 450_000), (32, 16), (32, 25_000)]
			.into_iter()
			.map(|(count, name)| Case { count, name })
			.collect()
	}

	fn ts_opened(case: Case) -> Opened<Ts> {
		let mut published = finished(case);
		let stream = published.stream.take().unwrap();
		let export = Ts::new(published.source.clone(), stream, std::time::Duration::ZERO);
		Opened { export, published }
	}

	#[bench(args = ts_cases(), setup = ts_opened, items = |case: Case| case.count * FRAMES)]
	fn ts(mut opened: Opened<Ts>) -> Published {
		let bytes = PAUSED.block_on(async {
			let mut bytes = 0;
			while let Some(chunk) = opened.export.next().await.unwrap() {
				bytes += chunk.payload.len();
			}
			bytes
		});
		assert!(bytes > opened.published.case.count * FRAMES * 188);
		opened.published
	}

	fn fmp4_opened(case: Case) -> Opened<Fmp4> {
		let mut published = finished(case);
		let stream = published.stream.take().unwrap();
		let export = Fmp4::new(published.source.clone(), stream).with_fragment_duration(std::time::Duration::ZERO);
		Opened { export, published }
	}

	#[bench(args = cases(), setup = fmp4_opened, items = |case: Case| case.count * FRAMES)]
	fn fmp4(mut opened: Opened<Fmp4>) -> Published {
		let chunks = PAUSED.block_on(async {
			let mut chunks = 0;
			while opened.export.next().await.unwrap().is_some() {
				chunks += 1;
			}
			chunks
		});
		assert_eq!(chunks, 1 + opened.published.case.count * FRAMES);
		opened.published
	}

	fn flv_opened(case: Case) -> Opened<Flv> {
		let mut published = finished(case);
		let stream = published.stream.take().unwrap();
		let export = Flv::new(published.source.clone(), stream).with_multitrack(case.count > 1);
		Opened { export, published }
	}

	#[bench(args = cases(), setup = flv_opened, items = |case: Case| case.count * FRAMES)]
	fn flv(mut opened: Opened<Flv>) -> Published {
		let chunks = PAUSED.block_on(async {
			let mut chunks = 0;
			while opened.export.next().await.unwrap().is_some() {
				chunks += 1;
			}
			chunks
		});
		assert_eq!(chunks, 1 + opened.published.case.count * FRAMES);
		opened.published
	}
}

/// A live export taking one catalog update.
struct Live<E> {
	export: E,
	park: kio::Park,
	published: Published,
	bitrate: u64,
}

impl<E> Live<E> {
	fn bump_bitrate(&mut self) {
		self.bitrate += 1;
		let bitrate = self.bitrate;
		self.published
			.catalog
			.mutate(
				|catalog| {
					let config = catalog.audio.renditions.values_mut().next().unwrap();
					config.bitrate = Some(bitrate);
				},
				None,
			)
			.unwrap();
	}
}

type LiveMkv = Live<moq_mux::container::mkv::Export<moq_mux::catalog::Consumer>>;
type LiveFmp4 = Live<moq_mux::container::fmp4::Export<moq_mux::catalog::Consumer>>;
type LiveFlv = Live<moq_mux::container::flv::Export<moq_mux::catalog::Consumer>>;

impl LiveMkv {
	fn poll(&mut self) -> Poll<()> {
		let _runtime = PAUSED.enter();
		let cx = std::task::Context::from_waker(std::task::Waker::noop());
		let export = &mut self.export;
		self.park
			.poll(&cx, |waiter| export.poll_next(waiter))
			.map(|chunk| assert!(chunk.unwrap().is_some(), "a live export ended"))
	}
}

impl LiveFmp4 {
	fn poll(&mut self) -> Poll<()> {
		let _runtime = PAUSED.enter();
		let cx = std::task::Context::from_waker(std::task::Waker::noop());
		let export = &mut self.export;
		self.park
			.poll(&cx, |waiter| export.poll_next(waiter))
			.map(|chunk| assert!(chunk.unwrap().is_some(), "a live export ended"))
	}
}

impl LiveFlv {
	fn poll(&mut self) -> Poll<()> {
		let _runtime = PAUSED.enter();
		let cx = std::task::Context::from_waker(std::task::Waker::noop());
		let export = &mut self.export;
		self.park
			.poll(&cx, |waiter| export.poll_next(waiter))
			.map(|chunk| assert!(chunk.unwrap().is_some(), "a live export ended"))
	}
}

fn live_mkv(case: Case) -> LiveMkv {
	PAUSED.block_on(async {
		let mut published = published(case, 1).await;
		let stream = published.stream.take().unwrap();
		let export = moq_mux::container::mkv::Export::new(published.source.clone(), stream);
		let mut live = Live {
			export,
			park: Default::default(),
			published,
			bitrate: 0,
		};
		let export = &mut live.export;
		while kio::clock::timeout(Duration::from_millis(10), export.next())
			.await
			.is_ok()
		{}
		live
	})
}

fn live_fmp4(case: Case) -> LiveFmp4 {
	PAUSED.block_on(async {
		let mut published = published(case, 1).await;
		let stream = published.stream.take().unwrap();
		let export = moq_mux::container::fmp4::Export::new(published.source.clone(), stream);
		let mut live = Live {
			export,
			park: Default::default(),
			published,
			bitrate: 0,
		};
		let export = &mut live.export;
		while kio::clock::timeout(Duration::from_millis(10), export.next())
			.await
			.is_ok()
		{}
		live
	})
}

fn live_flv(case: Case) -> LiveFlv {
	PAUSED.block_on(async {
		let mut published = published(case, 1).await;
		let stream = published.stream.take().unwrap();
		let export =
			moq_mux::container::flv::Export::new(published.source.clone(), stream).with_multitrack(case.count > 1);
		let mut live = Live {
			export,
			park: Default::default(),
			published,
			bitrate: 0,
		};
		let export = &mut live.export;
		while kio::clock::timeout(Duration::from_millis(10), export.next())
			.await
			.is_ok()
		{}
		live
	})
}

#[swole::bench(args = cases(), setup = live_mkv)]
fn mkv_catalog_update(live: &mut LiveMkv) {
	live.bump_bitrate();
	assert!(live.poll().is_pending());
}

#[swole::bench(args = cases(), setup = live_fmp4)]
fn fmp4_catalog_update(live: &mut LiveFmp4) {
	live.bump_bitrate();
	assert!(live.poll().is_pending());
}

#[swole::bench(args = cases(), setup = live_flv)]
fn flv_catalog_update(live: &mut LiveFlv) {
	live.bump_bitrate();
	assert!(live.poll().is_pending());
}

fn main() {
	swole::main();
}

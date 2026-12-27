//! HLS export of a catalog as large as readers accept: 256 renditions in 1 MiB of JSON, so with
//! names of up to 4 KiB each, beside a small one.
//!
//! Run with `cargo bench -p moq-hls --bench catalog_limits`.

use std::fmt;
use std::time::Duration;

use hang::catalog::{AudioCodec, AudioConfig, Include};
use moq_hls::Server;
use moq_hls::export::master::{self, AudioVariant};
use moq_hls::export::{Broadcaster, Config, renditions::Event};
use moq_mux::catalog::hang::Catalog;
use moq_net::Timestamp;
use swole::bench;

/// `count` renditions with names of `name` bytes that differ only at the end, named `<count>x<name>`.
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

impl Case {
	fn names(self) -> impl Iterator<Item = String> {
		let pad = "n".repeat(self.name - 5);
		(0..self.count).map(move |index| format!("{pad}{index:05}"))
	}
}

fn cases() -> Vec<Case> {
	[(16, 16), (256, 16), (256, 3900)]
		.into_iter()
		.map(|(count, name)| Case { count, name })
		.collect()
}

fn variant(name: String) -> AudioVariant {
	AudioVariant {
		uri: "media.m3u8".into(),
		bandwidth: 128_000,
		codec: "opus".into(),
		name,
	}
}

/// Labels that each collide with every suffix handed out before them: half one label, then that
/// label with one more `~` each time.
fn colliding(case: Case) -> Vec<AudioVariant> {
	let label = "n".repeat(case.name);
	let half = case.count / 2;
	(0..case.count)
		.map(|index| variant(format!("{label}{}", "~".repeat(index.saturating_sub(half)))))
		.collect()
}

#[bench(args = cases(), setup = colliding)]
fn master_labels(audio: &[AudioVariant]) -> String {
	master::render(&[], audio)
}

/// The master a recording renders after every segment, whose names a file system holds to 255 bytes.
fn recorded(count: usize) -> Vec<AudioVariant> {
	Case { count, name: 255 }.names().map(variant).collect()
}

#[bench(args = [16, 256], setup = recorded)]
fn recorded_master(audio: &[AudioVariant]) -> String {
	master::render(&[], audio)
}

fn publish(broadcast: &moq_net::broadcast::Producer, catalog: &Catalog) -> moq_json::snapshot::Producer<Catalog> {
	let track = broadcast
		.create_track(hang::Catalog::DEFAULT_NAME, hang::Catalog::default_track_info())
		.unwrap();
	let mut producer =
		moq_json::snapshot::Producer::new(track, moq_json::snapshot::Config::default().with_deltas(false));
	producer.update(catalog, Timestamp::ZERO).unwrap();
	producer
}

fn runtime() -> tokio::runtime::Runtime {
	tokio::runtime::Builder::new_current_thread()
		.enable_all()
		.start_paused(true)
		.build()
		.unwrap()
}

struct Listed {
	case: Case,
	export: Broadcaster,
	_driver: moq_hls::export::Driver,
	_catalog: moq_json::snapshot::Producer<Catalog>,
	_broadcast: moq_net::broadcast::Producer,
	_runtime: tokio::runtime::Runtime,
}

fn listed(case: Case) -> Listed {
	let runtime = runtime();
	let entered = runtime.enter();
	let mut info = moq_net::broadcast::Info::new();
	info.identity = Some("bench".parse().unwrap());
	let broadcast = info.produce();
	let mut catalog = Catalog::default();
	catalog.sync.interval = Some(Duration::from_secs(2));
	for name in case.names() {
		let config = AudioConfig::new(AudioCodec::Opus, 48_000, 2);
		catalog.audio.renditions.insert(name, config);
	}
	let publisher = publish(&broadcast, &catalog);
	let origin = moq_tokio::origin::spawn();
	let source = moq_mux::Source::new(origin.consume(), broadcast.consume());
	let (export, mut driver) = Broadcaster::new(source, Config::default());
	assert!(driver.poll(&kio::Waiter::noop()).is_pending());
	drop(entered);
	Listed {
		case,
		export,
		_driver: driver,
		_catalog: publisher,
		_broadcast: broadcast,
		_runtime: runtime,
	}
}

/// A new recording takes every rendition's `Added` event.
#[bench(args = cases(), setup = listed, items = |case: Case| case.count)]
fn rendition_events(listed: &Listed) {
	let mut events = listed.export.renditions();
	let waiter = kio::Waiter::noop();
	for _ in 0..listed.case.count {
		let std::task::Poll::Ready(Ok(Some(Event::Added(_)))) = events.poll_next(&waiter) else {
			panic!("missing rendition")
		};
	}
}

/// Requests for a master waiting while its `includes` come online one at a time.
#[derive(Clone, Copy)]
struct Waiting {
	includes: usize,
	requests: usize,
}

impl fmt::Display for Waiting {
	fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
		write!(f, "{}i_{}w", self.includes, self.requests)
	}
}

fn waits() -> Vec<Waiting> {
	[16, 256]
		.into_iter()
		.flat_map(|includes| [0, 1, 64].map(|requests| Waiting { includes, requests }))
		.collect()
}

struct Pending {
	broadcasters: Vec<tokio::task::JoinHandle<()>>,
	broadcaster: Broadcaster,
	routes: Vec<moq_net::origin::Route>,
	_catalogs: Vec<moq_json::snapshot::Producer<Catalog>>,
	_parent: moq_net::origin::Route,
	_server: Server,
	_origin: moq_net::origin::Producer,
	runtime: tokio::runtime::Runtime,
}

fn pending(case: Waiting) -> Pending {
	let runtime = runtime();
	let (broadcasters, broadcaster, routes, catalogs, parent, server, origin) = runtime.block_on(async {
		let origin = moq_tokio::origin::spawn();
		let mut root = Catalog::default();
		root.sync.interval = Some(Duration::from_secs(2));
		let mut routes = Vec::new();
		let mut catalogs = Vec::new();
		let hidden = || moq_net::origin::RouteOptions::hidden().with_identity(moq_net::Identity::random(), 0);
		for index in 0..case.includes {
			let route = origin.route(format!("room/c{index:05}"), hidden()).unwrap();
			catalogs.push(publish(route.broadcast(), &root));
			routes.push(route);
		}
		for index in 0..case.includes {
			let path = moq_net::path::Relative::new(&format!("./c{index:05}")).unwrap();
			root.include.insert(format!("c{index:05}"), Include::new(path));
		}
		let parent = origin.route("room/live", hidden()).unwrap();
		catalogs.push(publish(parent.broadcast(), &root));
		parent.announce().unwrap();
		let server = Server::new(origin.consume(), Default::default());
		let broadcaster = server.broadcaster("room/live").await.unwrap();
		let broadcasters = (0..case.requests)
			.map(|_| {
				let broadcaster = broadcaster.clone();
				tokio::spawn(async move { broadcaster.advertised().await })
			})
			.collect();
		for _ in 0..100 {
			tokio::task::yield_now().await;
		}
		(broadcasters, broadcaster, routes, catalogs, parent, server, origin)
	});
	Pending {
		broadcasters,
		broadcaster,
		routes,
		_catalogs: catalogs,
		_parent: parent,
		_server: server,
		_origin: origin,
		runtime,
	}
}

/// Each include's announcement wakes every waiting request.
#[bench(args = waits(), setup = pending)]
fn waiting_masters(mut pending: Pending) -> Pending {
	pending.runtime.block_on(async {
		for route in &pending.routes {
			route.announce().unwrap();
			for _ in 0..4 {
				tokio::task::yield_now().await;
			}
		}
		pending.broadcaster.advertised().await;
		for request in pending.broadcasters.drain(..) {
			request.await.unwrap();
		}
	});
	pending
}

fn main() {
	swole::main();
}

#[path = "../tests/fixtures/history.rs"]
mod history;

#[bench]
fn shared_catalog_history() {
	runtime().block_on(history::join());
}

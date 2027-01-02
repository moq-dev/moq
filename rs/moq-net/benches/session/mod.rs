//! End-to-end session benchmarks with no sockets: publishing clients, a mesh of
//! model or production relay nodes, and
//! viewing clients, all connected over the in-memory mock transport.
//!
//! `session_delivery_*` times one round: every watched broadcast writes a group
//! and every viewer reads one group per broadcast it watches. Each group sweeps
//! one or two axes of a [`Shape`] (relays, publisher sessions, broadcasts per
//! publisher, viewers, broadcasts per viewer, frame size) with the rest held
//! fixed, so a cost that grows with a table instead of the touched path shows
//! as a slope. Unwatched broadcasts stay announced and silent: their cost is the
//! route table they occupy, not a publisher writing into its own cache.
//!
//! Each round's cache tick runs before it, outside the measurement.
//! `session_group_open` compares one group per frame with one open group. Its live
//! cases fill the reader's budget first, then age one gap per new group over lite-07.
//! `session_delivery_group_cost` sweeps publishers and viewers independently for SUBSCRIBE
//! and FETCH; its constrained cases release held streams only after a real blocked write.
//! A one-relay FETCH fixture asserts one upstream request per group during setup.
//! `session_delivery_fetch_range` FETCHes missing groups independently, swept over burst length;
//! `session_delivery_fetch_span` reads the same bursts through one bounded subscription each.
//! `session_range_updates` widens established draft-22 subscriptions over a fresh cached
//! burst's largest group, swept over burst length and concurrent requests. Narrowing and
//! writing the next burst happen outside timing; the update and largest-group fill count.
//! `session_delivery_credit` grants a viewer one uni stream at a time, swept over its
//! subscriptions and the backlog each holds, so every group waits for a stream grant. A
//! publisher that parks state per backlogged group pays for it on each grant, which shows
//! as a slope over the backlog.
//! `session_delivery_scale` (whole groups) and `session_delivery_paced` (frame by frame, as
//! live media arrives) cross publisher sessions with viewer sessions and count delivered
//! frames, so a relay cost that grows with either table lifts the time per frame. Publishers
//! beyond the viewers stay silent, and viewers beyond the publishers share broadcasts.
//! `session_delivery_prefixes` holds silent broadcasts open on one viewer session beside the
//! one it watches, against a fixed route table. Each is an announce request the session
//! keeps, so a per-group cost that grows with them shows as a slope over `follow`.
//! `session_delivery_datagram` writes to a datagram track per broadcast instead of groups:
//! one datagram per track per round across publisher and viewer axes, then larger payloads
//! and cadences, on moq-lite and moq-transport-22. Throughput counts delivered datagrams,
//! each checked for its key and payload, so a lost one fails.
//! Delivery uses expiry-only pools: history expires between rounds outside timing,
//! so byte pressure cannot shed unread frames during a batch.
//! `SESSION_EXPIRY_ONLY=1` advances the cache clock by a second instead of the 30s
//! expiry window, retaining 30 rounds for profiling. Every 10s of a long run it appends groups
//! written and charged cache bytes, between rounds, to `moq-session-cache-<pid>.log` in the
//! temporary directory, which outlasts the run: swole discards a passing run's stderr.
//!
//! `session_join_*` times a new viewer connecting, resolving a broadcast, and
//! receiving its latest group, swept over what the relays already announce.
//!
//! `relay_join_audience` times viewers joining one track that others already watch, swept over
//! that audience and over how many join together. Nothing is written meanwhile, so the audience
//! costs only what a join wakes it for: a slope over `audience` is work every viewer repeats
//! per join.
//!
//! `session_announce` times one broadcast announced and withdrawn beside many a publisher
//! already announces, until every viewer session saw both, swept over those broadcasts and
//! the viewers: a change's cost grows with the viewers it reaches, never with the claims held.
//!
//! `session_dash_*` models a dashboard aggregator: one session following
//! every node's per-project stats broadcast, each announced by a peer relay, at
//! one small frame per track per tick. Throughput counts tracks, so a flat
//! items/s across a sweep means the cost per track stays constant.
//!
//! `session_high_streams` holds 1,000 to 10,000 moq-lite-07 tracks on one viewer session,
//! [`DENSE_TRACKS`] per broadcast, and times a tick where 1% or 10% of them each deliver a
//! `moq-json` snapshot, deflated and plain: a per-update cost that grows with the idle
//! subscriptions beside it shows as a slope over `tracks`. Every snapshot is checked whole.
//! `session_reconnect_storm` connects a fresh session to a relay whose 1,000 to 10,000 tracks a
//! resident viewer keeps live, subscribes to every one in one burst, and reads each track's
//! first snapshot; the session stays held until after the call, so `retained_bytes` per item
//! includes the viewer origin and cache, both session halves and the in-memory link.
//! Neither dense scenario records a second copy of every snapshot in the mock.
//! Both grant stream credit without limit, so they measure software cost: each lite-07
//! subscription holds a bidi stream, and a production endpoint's 10,000-stream grant
//! (`moq_tokio::quic::DEFAULT_MAX_STREAMS`) stalls a 10,000-track session's last subscribe.
//!
//! `session_idle` times one second of idle viewer sessions, swept over sessions.
//! Sweep held consumers per session too: only held consumers request PROBE or transport estimates.
//! Nothing else happens, so it measures the sessions' own work. Paused time skips waiting.
//!
//! `session_churn_*` times one request opened and closed by a session that already
//! holds others open, swept over sessions and requests held per session, so a slope
//! here is per-request bookkeeping growing with the sessions or the requests.
//!
//! `session_fanout_threads` serves one broadcast's one-frame groups through one relay to 64
//! viewers on multi-threaded runtimes; compare their process CPU, which `swole bench`
//! reports. Each group wakes every subscription's serve task at once, so a read path that
//! makes them take one shared lock many times pays for it in lock waits and wakes across
//! workers: the `workers=16` rows climb above the `workers=1` ones.
//!
//! Everything else runs on one current-thread runtime, so the only work measured is
//! protocol and relay work, never scheduling across threads.
//!
//! Run with `cargo bench -p moq-net --features _fuzz --bench session`, which runs each case
//! once, or time them with swole.

#![expect(
	deprecated,
	reason = "tests and benches end groups without a declared end until 0.23 removes the call"
)]
#![expect(
	dead_code,
	reason = "the model and relay entry points use different scenario subsets"
)]
#![expect(
	clippy::disallowed_types,
	reason = "benchmarks time work independently of the protocol clock"
)]
#![expect(
	clippy::disallowed_methods,
	reason = "custom timings measure the real time the work took, not the ambient clock"
)]

#[path = "../../tests/integration/support/harness.rs"]
mod harness;
#[path = "../../tests/integration/support/lite07.rs"]
mod lite07;
#[path = "../../tests/integration/support/mock.rs"]
pub(crate) mod mock;
pub(crate) mod watches;

use std::fmt;
use std::time::{Duration, Instant};

use bytes::Bytes;
pub(crate) use harness::MockConnectOptions;
use harness::{MockPair, connect_mock};
use mock::{MockSession, MockStats};
use moq_net::frame::Frame;
use moq_net::{Timestamp, Version, broadcast, cache, datagram, group, origin, track};

/// A millisecond track: the frames written here carry timestamps.
fn timed() -> track::Info {
	track::Info::default()
		.with_max_age(None)
		.with_timescale(moq_net::Timescale::MILLI)
}

/// The lite draft production negotiates, the next one (opt-in), and the newest
/// IETF draft.
const VERSIONS: [&str; 3] = ["moq-lite-06", "moq-lite-07", "moq-transport-22"];

/// Frames per group, so per-frame and per-group costs both appear.
const FRAMES: usize = 4;

/// Distinct datagram payloads a datagram round cycles through by sequence.
const DATAGRAM_PAYLOADS: usize = 16;

const TRACK: &str = "video";

/// The datagram track's name. Lite-05/06 carry a name's stream and datagram tracks on one
/// subscription, so a name of its own keeps the stream rounds from carrying datagrams.
const DATAGRAMS: &str = "audio";

/// Lite 06 is what the dash session and cluster peers negotiate today.
const DASH_VERSIONS: [&str; 2] = ["moq-lite-06", "moq-transport-22"];

/// A stats frame: a small JSON snapshot.
const DASH_FRAME: usize = 128;

/// Initial budgets for join and churn fixtures. Delivery rooms use expiry-only pools.
const RELAY_CACHE: u64 = 16 * 1024 * 1024;
const CLIENT_CACHE: u64 = 1024 * 1024;

/// How a fetching viewer reads each round's burst of finished groups.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Fetch {
	/// One request per group, by key.
	Groups,
	/// One subscription bounded to the burst.
	Span,
}

/// One topology: publishers and viewers spread round-robin over a full mesh of
/// relays.
#[derive(Clone, Copy)]
struct Shape {
	/// Relays, each peered with every other.
	relays: usize,
	/// Publisher sessions.
	publishers: usize,
	/// Broadcasts each publisher session announces.
	broadcasts: usize,
	/// Viewer sessions.
	viewers: usize,
	/// Broadcasts each viewer subscribes to.
	watch: usize,
	/// Further broadcasts each viewer watches the announcements of without subscribing,
	/// each keeping one more announce request open on its session.
	follow: usize,
	/// Payload bytes per frame.
	frame: usize,
	/// Frames in a complete group.
	group_frames: usize,
	/// Write one frame per round, as a live source does, instead of a whole group.
	paced: bool,
	/// Whole groups each watched broadcast writes per round, so a serve loop finds a
	/// backlog ready: the group rate a round stands in for.
	burst: usize,
	/// Cached groups per track before a join, whose older groups the live budget skips.
	history: usize,
	/// Bytes queued before a mock stream applies backpressure.
	window: usize,
	/// Group streams a viewer's relay may have open toward it at once.
	credit: Option<usize>,
	/// Publish compressed groups and exercise negotiated versus plain fallback egress.
	compress: bool,
	/// Read each round's groups by key rather than through a live subscription.
	fetch: Option<Fetch>,
	/// Deliver each round as `burst` datagrams of `frame` bytes per watched broadcast's
	/// datagram track instead of groups.
	datagrams: bool,
	/// The metadata sweep (lite-07 only): `Some(true)` reads each group as a metadata
	/// subscription, frame headers alone, and `Some(false)` is its payload baseline.
	meta: Option<bool>,
}

impl Shape {
	/// A 16-publisher, 16-viewer room on one relay, each viewer watching one
	/// broadcast with small frames, so sweeps measure per-message costs.
	const BASE: Self = Self {
		relays: 1,
		publishers: 16,
		broadcasts: 1,
		viewers: 16,
		watch: 1,
		follow: 0,
		frame: 64,
		group_frames: FRAMES,
		paced: false,
		burst: 1,
		history: 1,
		window: 1024 * 1024,
		credit: None,
		fetch: None,
		compress: false,
		datagrams: false,
		meta: None,
	};

	/// What each viewer subscribes with: a burst is a backlog, which the default
	/// subscription writes off as late.
	fn subscription(&self) -> Option<track::Subscription> {
		(self.burst > 1).then(|| {
			track::Subscription::default().with_ranges([track::Range::from(track::Start::Live {
				min: None,
				max: Some(Duration::from_secs(30)),
			})])
		})
	}

	fn total(&self) -> usize {
		self.publishers * self.broadcasts
	}

	/// Datagrams every viewer reads in one datagram round.
	fn objects(&self) -> usize {
		self.viewers * self.watch * self.burst
	}

	/// Whether `version` carries this shape. Datagram tracks run on moq-lite and on
	/// moq-transport-22, which maps one to OBJECT_DATAGRAM at object ID 0.
	fn runs_on(&self, version: &str) -> bool {
		let datagrams =
			!self.datagrams || version.parse::<Version>().unwrap().is_lite() || version == "moq-transport-22";
		// A lite-05/06 copy is live-only: it refuses a fetch by key.
		let fetch = self.fetch.is_none() || version != "moq-lite-06";
		datagrams && fetch && (self.meta.is_none() || version == "moq-lite-07")
	}

	/// The broadcasts viewer `viewer` watches: a contiguous window starting at
	/// `viewer * watch`, so viewers spread over the broadcasts before any doubles up.
	fn watching(&self, viewer: usize) -> impl Iterator<Item = usize> {
		let (watch, total) = (self.watch, self.total());
		(0..watch).map(move |k| (viewer * watch + k) % total)
	}

	/// Frames each group gets per round.
	fn frames(&self) -> usize {
		if self.paced { 1 } else { self.group_frames }
	}

	/// Frames every viewer reads in one round, summed over the viewers.
	fn delivered(&self) -> usize {
		self.viewers * self.watch * self.burst * self.frames()
	}

	/// Payload bytes every viewer reads in one round.
	fn expected(&self) -> usize {
		self.delivered() * self.frame
	}

	fn id(&self, version: &str) -> String {
		// The credit sweep names only what it varies, keeping its names short.
		if let Some(credit) = self.credit {
			return format!("{version}/watch={}/burst={}/credit={credit}", self.watch, self.burst);
		}
		if self.follow > 0 {
			return format!("{version}/broadcasts={}/follow={}", self.broadcasts, self.follow);
		}
		if self.datagrams {
			return format!(
				"{version}/publishers={}/viewers={}/payload={}/cadence={}",
				self.publishers, self.viewers, self.frame, self.burst
			);
		}
		if let Some(meta) = self.meta {
			return format!(
				"{version}/relays={}/viewers={}/watch={}/frame={}/{}",
				self.relays,
				self.viewers,
				self.watch,
				self.frame,
				if meta { "meta" } else { "payload" }
			);
		}
		if let Some(fetch) = self.fetch
			&& self.burst > 1
		{
			return format!(
				"{version}/publishers={}/viewers={}/burst={}/{}",
				self.publishers,
				self.viewers,
				self.burst,
				match fetch {
					Fetch::Groups => "fetch",
					Fetch::Span => "span",
				}
			);
		}
		format!(
			"{version}/relays={}/publishers={}/broadcasts={}/viewers={}/watch={}/frame={}{}{}{}{}{}{}",
			self.relays,
			self.publishers,
			self.broadcasts,
			self.viewers,
			self.watch,
			self.frame,
			if self.group_frames != FRAMES {
				format!("/frames={}", self.group_frames)
			} else {
				String::new()
			},
			if self.paced {
				"/paced".to_string()
			} else {
				String::new()
			},
			if self.burst > 1 {
				format!("/burst={}", self.burst)
			} else {
				String::new()
			},
			if self.window < 1024 * 1024 {
				format!("/window={}", self.window)
			} else {
				String::new()
			},
			if self.fetch.is_some() { "/fetch" } else { "" },
			if self.history > 1 {
				format!("/history={}", self.history)
			} else {
				String::new()
			},
		)
	}
}

/// A current-thread runtime for one benchmark cell: the sessions a cell leaves behind stop
/// with its runtime instead of running inside the next cell's setup and samples.
fn runtime() -> tokio::runtime::Runtime {
	tokio::runtime::Builder::new_current_thread()
		.enable_time()
		.build()
		.unwrap()
}

/// How long a lite-07 origin's route node holds a closed session's claims in case another
/// session serves them: its debounce, 32 hops of 25 ms (`route::relay::debounce`).
const ROUTE_LINGER: Duration = Duration::from_millis(32 * 25);

/// Drop what a cell built on `rt` and assert every task its sessions and origins spawned
/// ends with it: a task that outlives its handles leaks for as long as a relay runs. The
/// origins may first wait out [`ROUTE_LINGER`], on a paused clock so the wait costs nothing,
/// or by moving a manual clock the runtime has installed.
fn retire<T>(rt: &tokio::runtime::Runtime, built: T) {
	drop(built);
	rt.block_on(async {
		tokio::time::pause();
		// Each close reaches the next driver on its following poll; this many passes is far
		// more than any teardown chain takes.
		let settle = || async {
			for _ in 0..1024 {
				if rt.metrics().num_alive_tasks() == 0 {
					break;
				}
				tokio::task::yield_now().await;
			}
		};
		settle().await;
		match kio::clock::Installed::current() {
			Some(clock) => {
				clock.advance(ROUTE_LINGER).expect("the linger fits the clock");
			}
			None => tokio::time::sleep(ROUTE_LINGER).await,
		}
		settle().await;
	});
	assert_eq!(rt.metrics().num_alive_tasks(), 0, "tasks outlived the cell's handles");
}

/// A multi-threaded runtime with `workers` threads, for the scenarios compared in process CPU.
fn threaded(workers: usize) -> tokio::runtime::Runtime {
	tokio::runtime::Builder::new_multi_thread()
		.worker_threads(workers)
		.enable_time()
		.build()
		.unwrap()
}

/// Append the next group on a [`timed`] track, opened by `first`, one millisecond past its
/// largest start or at 0 on an empty track, so groups keep the key order a counter would give
/// them.
fn append_next(track: &track::Producer, first: &Bytes) -> group::Producer {
	let key = track.largest().map_or(0, |largest| largest.group + 1);
	track
		.append_group(Frame::new(Timestamp::from_millis(key).unwrap(), first.clone()))
		.unwrap()
}

/// Where a group on a [`timed`] track starts, as its frames' timestamp.
fn at(group: &group::Producer) -> Timestamp {
	Timestamp::from_millis(group.start).unwrap()
}

/// The groups from the one starting at `key` onward.
fn from(key: u64) -> track::Range {
	track::Range::from(track::Start::Time(key))
}

fn write_group(track: &track::Producer, payload: &Bytes, frames: usize) -> u64 {
	let mut group = append_next(track, payload);
	let timestamp = at(&group);
	for _ in 1..frames {
		group.write_frame(Frame::new(timestamp, payload.clone())).unwrap();
	}
	let group = group.finish().unwrap();
	group.start
}

/// Read one whole group, returning its payload bytes so skipped work can't look
/// like a speedup.
async fn read_group(subscriber: &mut track::Subscriber) -> usize {
	let mut group = subscriber.recv_group().await.unwrap().expect("track ended");
	let mut bytes = 0;
	while let Some(frame) = group.read_frame().await.unwrap() {
		bytes += frame.payload.len();
	}
	bytes
}

/// The bytes the next group's frames declare, read as a metadata subscription reads them: the
/// same total [`read_group`] reads, with no payload behind it.
async fn read_headers(subscriber: &mut moq_net::meta::Subscriber) -> usize {
	let mut group = subscriber.recv_group().await.unwrap().expect("track ended");
	let mut bytes = 0;
	while let Some(header) = group.next_header().await.unwrap() {
		bytes += header.size as usize;
	}
	bytes
}

fn path(broadcast: usize) -> String {
	format!("room/{broadcast}")
}

/// The relay implementation a shared scenario drives.
pub(crate) trait Backend {
	type Relay: Clone;

	fn relay(id: u64, capacity: Option<u64>) -> (Self::Relay, cache::Pool);
	fn origin(relay: &Self::Relay) -> &origin::Producer;
	async fn connect(options: MockConnectOptions, relay: &Self::Relay, hidden: bool) -> Pair;
}

/// The model-only relay used by the original session benchmark.
pub(crate) struct Model;

impl Backend for Model {
	type Relay = origin::Producer;

	fn relay(id: u64, capacity: Option<u64>) -> (Self::Relay, cache::Pool) {
		// A relay forwards the routes it learns, as moq-relay's cluster does; off, a
		// moq-lite-07 viewer never learns the publisher's broadcasts.
		make_origin(id, capacity, true)
	}

	fn origin(relay: &Self::Relay) -> &origin::Producer {
		relay
	}

	async fn connect(options: MockConnectOptions, _relay: &Self::Relay, _hidden: bool) -> Pair {
		let pair = connect_mock(options).await;
		Pair {
			client: pair.client,
			server_transport: pair.server_transport,
			server: Some(pair.server),
			discovery: pair.client_discovery,
			task: None,
		}
	}
}

/// A client session and the receiving transport whose delivery the scenario counts.
pub(crate) struct Pair {
	pub client: moq_net::Session,
	pub server_transport: MockSession,
	pub server: Option<moq_net::Session>,
	pub discovery: Option<moq_net::origin::Routes>,
	pub task: Option<tokio::task::JoinHandle<()>>,
}

impl Drop for Pair {
	fn drop(&mut self) {
		if let Some(task) = self.task.take() {
			task.abort();
		}
	}
}

/// Cached once in setup so no measured call reads the environment (`getenv` scans host env).
static SESSION_EXPIRY_ONLY: std::sync::LazyLock<bool> =
	std::sync::LazyLock::new(|| std::env::var_os("SESSION_EXPIRY_ONLY").is_some());

pub(crate) fn expiry_only() -> bool {
	*SESSION_EXPIRY_ONLY
}

fn make_origin(id: u64, capacity: Option<u64>, proxy: bool) -> (origin::Producer, cache::Pool) {
	let mut config = origin::Config::new(std::num::NonZeroU64::new(id).unwrap());
	let profiling = expiry_only();
	let pool = cache::Pool::new(if capacity.is_none() || profiling {
		cache::Config::default().with_expiry(cache::DEFAULT_EXPIRY)
	} else {
		cache::Config::default().with_capacity(capacity)
	});
	config.pool = pool.clone();
	config.proxy = proxy;
	let (producer, driver) = origin::Producer::new(config);
	harness::spawn(driver);
	(producer, pool)
}

/// Relays and publishers, before any viewer joins. Holds every handle that
/// keeps a session or broadcast alive.
struct Cluster<B: Backend> {
	expiry: bool,
	version: Version,
	window: usize,
	credit: Option<usize>,
	/// Whether each viewer asks its relay about everything, rather than only what it reads.
	discovers_all: bool,
	relays: Vec<B::Relay>,
	/// One track per broadcast, indexed like [`path`].
	tracks: Vec<track::Producer>,
	/// One datagram track per broadcast, indexed like [`path`], for datagram shapes only.
	datagrams: Vec<datagram::Producer>,
	_broadcasts: Vec<origin::Route>,
	/// Each publisher's origin, indexed like `publisher`.
	origins: Vec<origin::Producer>,
	_pairs: Vec<Pair>,
	next_hop: u64,
	/// The relay and publisher caches; each viewer owns its own.
	pools: Vec<cache::Pool>,
}

impl<B: Backend> Cluster<B> {
	async fn new(version: &str, shape: Shape, expiry: bool) -> Self {
		let mut this = Self {
			expiry,
			version: version.parse().unwrap(),
			window: shape.window,
			credit: shape.credit,
			// Asking about everything would cover every followed broadcast with one request.
			discovers_all: shape.follow == 0,
			relays: Vec::new(),
			tracks: Vec::new(),
			datagrams: Vec::new(),
			_broadcasts: Vec::new(),
			origins: Vec::new(),
			_pairs: Vec::new(),
			next_hop: 0,
			pools: Vec::new(),
		};

		for _ in 0..shape.relays {
			this.next_hop += 1;
			let (relay, pool) = B::relay(this.next_hop, (!expiry).then_some(RELAY_CACHE));
			this.relays.push(relay);
			this.pools.push(pool);
		}

		// Peer every pair the way a cluster dial does: each side publishes its
		// whole origin, hidden broadcasts included, and subscribes into it.
		for server in 0..shape.relays {
			for client in 0..server {
				let client = B::origin(&this.relays[client])
					.clone()
					.with_link(moq_net::origin::Link::Peer);
				let target = &this.relays[server];
				let server = B::origin(target).clone().with_link(moq_net::origin::Link::Peer);
				let mut options = MockConnectOptions::new(this.version);
				options.transport.stream_buffer = this.window;
				options.client_publish = Some(client.consume().with_hidden(true));
				options.client_subscribe = Some(client);
				options.server_publish = Some(server.consume().with_hidden(true));
				options.server_subscribe = Some(server);
				this._pairs.push(B::connect(options, target, false).await);
			}
		}

		for publisher in 0..shape.publishers {
			let (origin, pool) = this.origin(CLIENT_CACHE);
			this.pools.push(pool);
			for index in 0..shape.broadcasts {
				let broadcast = origin
					.route(
						path(publisher * shape.broadcasts + index),
						origin::RouteOptions::default(),
					)
					.unwrap();
				this.tracks.push(
					broadcast
						.broadcast()
						.create_track(
							TRACK,
							timed().with_compression(match shape.compress {
								true => moq_net::track::Compression::Deflate,
								false => moq_net::track::Compression::None,
							}),
						)
						.unwrap(),
				);
				if shape.datagrams {
					let info = datagram::Info::default().with_timescale(moq_net::Timescale::MILLI);
					this.datagrams
						.push(broadcast.broadcast().create_datagrams(DATAGRAMS, info).unwrap());
				}
				this._broadcasts.push(broadcast);
			}

			let mut options = MockConnectOptions::new(this.version);
			options.transport.stream_buffer = this.window;
			options.client_publish = Some(origin.consume());
			let target = &this.relays[publisher % shape.relays];
			options.server_subscribe = Some(B::origin(target).clone());
			this._pairs.push(B::connect(options, target, false).await);
			this.origins.push(origin);
		}

		this
	}

	fn origin(&mut self, capacity: u64) -> (origin::Producer, cache::Pool) {
		self.next_hop += 1;
		make_origin(self.next_hop, (!self.expiry).then_some(capacity), false)
	}

	/// Connect a viewer session to `relay`.
	async fn join(&mut self, relay: usize, hidden: bool) -> Viewer {
		let (origin, pool) = self.origin(CLIENT_CACHE);
		let mut options = MockConnectOptions::new(self.version);
		options.transport.stream_buffer = self.window;
		// Draft 22 keeps its SETUP stream open beside the groups, and moq-lite-07 the
		// relay's Announce Stream: neither may take the one grant the groups share.
		let persistent = !self.version.is_lite() || self.version.as_str() == "moq-lite-07";
		options.transport.max_concurrent_uni_streams = self.credit.map(|credit| credit + usize::from(persistent));
		options.client_discovers_all = self.discovers_all;
		// Hidden included, as the dash's `.stats/` scope sees its subtree.
		options.server_publish = Some(B::origin(&self.relays[relay]).consume().with_hidden(true));
		options.client_subscribe = Some(origin.clone());
		let pair = B::connect(options, &self.relays[relay], hidden).await;

		Viewer {
			following: Vec::new(),
			subscribers: Vec::new(),
			metas: Vec::new(),
			datagrams: Vec::new(),
			fetches: Vec::new(),
			blocked: 0,
			_pair: pair,
			origin,
			pool,
		}
	}
}

struct Viewer {
	/// Announcements watched without a subscription, one announce request each.
	following: Vec<moq_net::origin::Routes>,
	subscribers: Vec<track::Subscriber>,
	/// Metadata subscriptions, read beside `subscribers`.
	metas: Vec<moq_net::meta::Subscriber>,
	/// Datagram track consumers, in the order of the broadcasts watched.
	datagrams: Vec<datagram::Consumer>,
	fetches: Vec<(usize, track::Consumer)>,
	blocked: usize,
	_pair: Pair,
	origin: origin::Producer,
	pool: cache::Pool,
}

impl Viewer {
	/// Watch the announcements under `path` until it is announced, subscribing to nothing.
	async fn follow(&mut self, path: &str) {
		let mut announced = self
			.origin
			.consume()
			.scope(path, &moq_net::Prefixes::all())
			.unwrap()
			.routes();
		let event = kio::wait(|waiter| {
			if let std::task::Poll::Ready(err) = self._pair.client.poll_closed(waiter) {
				panic!("session closed while following {path}: {err}");
			}
			let event = announced.poll_next(waiter);
			// A refused request can leave the session open but finish discovery empty.
			assert!(
				event.is_ready() || announced.poll_synced(waiter).is_pending(),
				"discovery finished without announcing {path}"
			);
			event
		})
		.await
		.expect("announcement cursor closed");
		assert!(
			matches!(
				event,
				moq_net::origin::RouteEvent {
					kind: moq_net::origin::RouteKind::Start,
					..
				}
			),
			"{event:?}"
		);
		self.following.push(announced);
	}

	/// Resolve `path` and consume its datagram track, once its publisher answers.
	async fn watch_datagrams(&mut self, path: &str) {
		let broadcast = self
			.origin
			.consume()
			.follow(path, None)
			.unwrap()
			.available()
			.await
			.unwrap()
			.unwrap();
		let consumer = broadcast.datagrams(DATAGRAMS).unwrap();
		consumer.info().await.unwrap();
		self.datagrams.push(consumer);
	}

	/// Resolve `path` and subscribe to the metadata of its `track`.
	async fn watch_meta(&mut self, path: &str, track: &str, subscription: Option<track::Subscription>) {
		let broadcast = self
			.origin
			.consume()
			.follow(path, None)
			.unwrap()
			.available()
			.await
			.unwrap()
			.unwrap();
		self.metas
			.push(broadcast.meta(track).unwrap().subscribe(subscription).await.unwrap());
	}

	/// Resolve `path` and subscribe to each of its `tracks`.
	async fn watch(&mut self, path: &str, tracks: &[impl AsRef<str>], subscription: Option<track::Subscription>) {
		let broadcast = self
			.origin
			.consume()
			.follow(path, None)
			.unwrap()
			.available()
			.await
			.unwrap()
			.unwrap();
		for track in tracks {
			self.subscribers.push(
				broadcast
					.track(track.as_ref())
					.unwrap()
					.subscribe(subscription.clone())
					.await
					.unwrap(),
			);
		}
	}
}

/// A cluster with its viewers attached.
pub(crate) struct Room<B: Backend> {
	cluster: Cluster<B>,
	viewers: Vec<Viewer>,
	/// Broadcasts at least one viewer watches; only these write each round.
	watched: Vec<usize>,
	payload: Bytes,
	shape: Shape,
	/// Frames written so far, so paced rounds know where each group starts and ends.
	written: usize,
	/// Groups finished so far across every watched broadcast.
	groups: usize,
	/// The group each watched broadcast is writing, when paced.
	writing: Vec<Option<group::Producer>>,
	/// The group each viewer's subscriber is reading, when paced, flattened in viewer order.
	reading: Vec<Option<group::Consumer>>,
	/// Distinct datagram payloads, picked by sequence so a crossed or stale delivery fails.
	payloads: Vec<Bytes>,
	/// The sequence each broadcast's next datagram takes.
	next: Vec<u64>,
	cache_now: moq_net::clock::Instant,
	/// Under `SESSION_EXPIRY_ONLY`, the cache report.
	report: Option<Report>,
}

impl<B: Backend> Room<B> {
	async fn new(version: &str, shape: Shape) -> Self {
		assert!(
			shape.watch + shape.follow <= shape.total(),
			"a viewer can't watch or follow more broadcasts than exist"
		);
		assert!(!shape.paced || shape.burst == 1, "a paced round writes one frame");
		assert!(
			shape.fetch.is_none() || !shape.paced,
			"fetch rounds read finished groups"
		);
		let mut cluster = Cluster::<B>::new(version, shape, true).await;

		let mut viewers = Vec::new();
		let mut watched = vec![false; shape.total()];
		for viewer_index in 0..shape.viewers {
			let broadcasts: Vec<_> = shape.watching(viewer_index).collect();
			for &broadcast in &broadcasts {
				watched[broadcast] = true;
			}
			// Offset by one so a viewer lands on a different relay than the
			// publisher it watches whenever there is more than one.
			let mut viewer = cluster.join((viewer_index + 1) % shape.relays, false).await;
			for broadcast in broadcasts {
				if shape.datagrams {
					viewer.watch_datagrams(&path(broadcast)).await;
				} else if shape.fetch.is_some() {
					let source = viewer
						.origin
						.consume()
						.follow(path(broadcast), None)
						.unwrap()
						.available()
						.await
						.unwrap()
						.unwrap();
					viewer.fetches.push((broadcast, source.track(TRACK).unwrap()));
				} else if shape.meta == Some(true) {
					viewer.watch_meta(&path(broadcast), TRACK, shape.subscription()).await;
				} else {
					viewer.watch(&path(broadcast), &[TRACK], shape.subscription()).await;
				}
			}
			// The followed broadcasts sit just past the watched window, so they stay silent.
			for k in 0..shape.follow {
				viewer
					.follow(&path((viewer_index * shape.watch + shape.watch + k) % shape.total()))
					.await;
			}
			viewers.push(viewer);
		}

		let mut room = Self {
			cluster,
			viewers,
			watched: watched
				.iter()
				.enumerate()
				.filter(|(_, w)| **w)
				.map(|(i, _)| i)
				.collect(),
			payload: Bytes::from(vec![0; shape.frame]),
			shape,
			written: 0,
			groups: 0,
			writing: Vec::new(),
			reading: Vec::new(),
			payloads: (0..DATAGRAM_PAYLOADS)
				.map(|index| Bytes::from(vec![index as u8; shape.frame]))
				.collect(),
			next: vec![0; shape.total()],
			cache_now: moq_net::clock::Instant::now(),
			report: expiry_only().then(Report::open),
		};
		room.writing.resize_with(room.watched.len(), || None);
		room.reading.resize_with(shape.viewers * shape.watch, || None);

		let blocked_before: usize = room
			.viewers
			.iter()
			.map(|viewer| viewer._pair.server_transport.blocked_writes())
			.sum();
		if shape.datagrams {
			room.sync_datagrams().await;
		}
		// Warm every path so the timed rounds skip first-group setup.
		for _ in 0..shape.group_frames / shape.frames() {
			room.tick();
			room.round().await;
		}
		// Exercise turnover as well as the empty cache, even in a run that makes one call.
		for _ in 0..4 {
			room.tick();
			room.round().await;
		}
		if shape.window < shape.frame * shape.group_frames {
			let blocked: usize = room
				.viewers
				.iter()
				.map(|viewer| viewer._pair.server_transport.blocked_writes())
				.sum();
			assert!(
				blocked > blocked_before,
				"the constrained fixture must exercise flow control"
			);
		}
		if shape.fetch == Some(Fetch::Groups) && shape.relays == 1 {
			// Every request names one group and its type encodes in one byte. moq-lite-07 has no
			// FETCH: it asks for a held group with a SUBSCRIBE bounded to it.
			let kind = match room.cluster.version.as_str() {
				"moq-lite-07" => 2,
				_ => 0x16,
			};
			let upstream_fetches = room
				.cluster
				._pairs
				.iter()
				.map(|pair| {
					pair.server_transport
						.bidi_types()
						.into_iter()
						.filter(|found| *found == kind)
						.count()
				})
				.sum::<usize>();
			assert_eq!(upstream_fetches, room.groups, "one upstream request per group");
		}
		room
	}

	fn pools(&self) -> impl Iterator<Item = &cache::Pool> {
		let viewers = self.viewers.iter().map(|viewer| &viewer.pool);
		self.cluster.pools.iter().chain(viewers)
	}

	/// Advance the cache/model clock outside timing to expire old batches.
	/// Each round completes its reads before this step; pending read deadlines
	/// share this clock too.
	fn tick(&mut self) {
		self.cache_now = self.cache_now.saturating_add(if expiry_only() {
			Duration::from_secs(1)
		} else {
			cache::DEFAULT_EXPIRY
		});
		for pool in self.pools() {
			pool.poll(self.cache_now, &kio::Waiter::noop());
		}
		// Between rounds, so the report stays out of every measurement.
		let charged = || self.pools().map(cache::Pool::used).sum::<u64>();
		if let Some(report) = &self.report
			&& report.due()
		{
			let line = format!("groups={} charged={}", self.groups, charged());
			self.report.as_mut().expect("checked above").write(&line);
		}
	}

	async fn round(&mut self) {
		if self.shape.paced {
			return self.paced_round().await;
		}
		if self.shape.datagrams {
			return self.datagram_round().await;
		}
		self.group_round().await;
	}

	async fn group_round(&mut self) {
		let constrained = self.shape.window < self.shape.frame * self.shape.group_frames;
		if constrained {
			for viewer in &mut self.viewers {
				viewer.blocked = viewer._pair.server_transport.blocked_writes();
				viewer._pair.server_transport.split_unis();
				if self.cluster.version.is_lite() {
					viewer._pair.server_transport.split_responses();
				}
			}
		}
		let mut newest = vec![0; self.cluster.tracks.len()];
		for &broadcast in &self.watched {
			for _ in 0..self.shape.burst {
				newest[broadcast] =
					write_group(&self.cluster.tracks[broadcast], &self.payload, self.shape.group_frames);
			}
		}
		let mut bytes = 0;
		// A fetching viewer reads the whole burst in one pass, by group or as a span.
		// Live subscriptions take turns so one backlog never delays another.
		let passes = if self.shape.fetch.is_some() {
			1
		} else {
			self.shape.burst
		};
		let burst = self.shape.burst as u64;
		let fetch = self.shape.fetch;
		for _ in 0..passes {
			for viewer in &mut self.viewers {
				let transport = &viewer._pair.server_transport;
				let read = async {
					let mut bytes = 0;
					for (broadcast, track) in &viewer.fetches {
						let newest = newest[*broadcast];
						let oldest = newest + 1 - burst;
						match fetch {
							Some(Fetch::Groups) => {
								for key in oldest..=newest {
									let mut group = track.fetch_group(key, None).await.unwrap();
									while let Some(frame) = group.read_frame().await.unwrap() {
										bytes += frame.payload.len();
									}
								}
							}
							Some(Fetch::Span) => {
								// Keys are the groups' start times in milliseconds (`append_next`).
								let range = from(oldest).with_end(newest).with_order(track::Order::Ascending);
								let mut span = track.subscribe(track::Subscription::from(range)).await.unwrap();
								for _ in oldest..=newest {
									bytes += read_group(&mut span).await;
								}
							}
							None => unreachable!("only fetching viewers hold fetch tracks"),
						}
					}
					for subscriber in &mut viewer.subscribers {
						bytes += read_group(subscriber).await;
					}
					for subscriber in &mut viewer.metas {
						bytes += read_headers(subscriber).await;
					}
					bytes
				};
				bytes += if constrained {
					let release = async {
						transport.blocked_after(viewer.blocked).await;
						transport.release_split();
					};
					futures_util::future::join(read, release).await.0
				} else {
					read.await
				};
			}
		}
		assert_eq!(bytes, self.shape.expected());
		self.groups += self.shape.burst * self.watched.len();
		for &broadcast in &self.watched {
			self.next[broadcast] = newest[broadcast] + 1;
		}
	}

	/// Write the next datagram into every watched track.
	fn write_datagrams(&mut self) {
		for &broadcast in &self.watched {
			let sequence = self.next[broadcast];
			let payload = self.payloads[sequence as usize % DATAGRAM_PAYLOADS].clone();
			let track = &mut self.cluster.datagrams[broadcast];
			let key = Timestamp::from_millis(sequence).expect("a bench key fits");
			track.write(datagram::Datagram::new(key, payload)).unwrap();
			self.next[broadcast] = sequence + 1;
		}
	}

	/// Line every viewer up on the same next key before the strict rounds.
	///
	/// A consumer is live once its track's info arrives, but on lite-05/06 the SUBSCRIBE
	/// that carries the datagrams follows that answer, so a datagram may still miss it.
	/// moq-transport's SUBSCRIBE is that answer. Write until every viewer has read one, then
	/// a last one each viewer reads through: the memory transport keeps a subscription's
	/// datagrams in order, so nothing earlier arrives after.
	async fn sync_datagrams(&mut self) {
		let waiter = kio::Waiter::noop();
		let mut reached = vec![false; self.shape.viewers * self.shape.watch];
		for attempt in 0.. {
			if !reached.contains(&false) {
				break;
			}
			// Fail rather than spin: a viewer the datagrams never reach is a broken path.
			assert!(attempt < 1024, "datagrams never reached every viewer");
			self.write_datagrams();
			tokio::task::yield_now().await;
			let consumers = self.viewers.iter_mut().flat_map(|viewer| &mut viewer.datagrams);
			for (consumer, reached) in consumers.zip(&mut reached) {
				while let std::task::Poll::Ready(Ok(Some(_))) = consumer.poll_recv(&waiter) {
					*reached = true;
				}
			}
		}
		self.write_datagrams();
		for (index, viewer) in self.viewers.iter_mut().enumerate() {
			for (consumer, broadcast) in viewer.datagrams.iter_mut().zip(self.shape.watching(index)) {
				let last = self.next[broadcast] - 1;
				// Bounded as above: a last datagram that never arrives fails the run.
				let mut attempts = 0;
				loop {
					match consumer.poll_recv(&waiter) {
						std::task::Poll::Ready(Ok(Some(datagram))) if datagram.timestamp.value() == last => break,
						std::task::Poll::Ready(Ok(Some(_))) => continue,
						std::task::Poll::Ready(end) => panic!("the datagram track ended: {end:?}"),
						std::task::Poll::Pending => {
							attempts += 1;
							assert!(attempts < 1024, "the last datagram never reached a viewer");
							tokio::task::yield_now().await;
						}
					}
				}
			}
		}
	}

	/// `burst` datagrams into every watched track, then every one out to each viewer
	/// watching it. The memory transport loses none below its queue bound, so each must
	/// arrive in order with its payload: a dropped datagram fails rather than looking
	/// cheaper.
	async fn datagram_round(&mut self) {
		for _ in 0..self.shape.burst {
			self.write_datagrams();
		}
		let burst = self.shape.burst as u64;
		let mut delivered = 0;
		for (index, viewer) in self.viewers.iter_mut().enumerate() {
			for (consumer, broadcast) in viewer.datagrams.iter_mut().zip(self.shape.watching(index)) {
				let first = self.next[broadcast] - burst;
				for sequence in first..first + burst {
					let datagram = consumer.recv().await.unwrap().expect("track ended");
					assert_eq!(datagram.timestamp.value(), sequence, "datagram lost or reordered");
					assert_eq!(
						datagram.payload,
						self.payloads[sequence as usize % DATAGRAM_PAYLOADS],
						"datagram payload"
					);
					delivered += 1;
				}
			}
		}
		assert_eq!(delivered, self.shape.objects());
	}

	/// One frame into every watched group and one frame out to every viewer, so each
	/// hop serves a group frame by frame across its configured frame count.
	async fn paced_round(&mut self) {
		let last = self.written % self.shape.group_frames == self.shape.group_frames - 1;
		self.written += 1;

		for (writing, &broadcast) in self.writing.iter_mut().zip(&self.watched) {
			match writing {
				Some(group) => group.write_frame(Frame::new(at(group), self.payload.clone())).unwrap(),
				None => *writing = Some(append_next(&self.cluster.tracks[broadcast], &self.payload)),
			}
			if last {
				writing.take().expect("written above").finish().unwrap();
			}
		}
		if last {
			self.groups += self.watched.len();
		}

		let mut bytes = 0;
		let subscribers = self.viewers.iter_mut().flat_map(|viewer| &mut viewer.subscribers);
		for (subscriber, reading) in subscribers.zip(&mut self.reading) {
			if reading.is_none() {
				*reading = Some(subscriber.recv_group().await.unwrap().expect("track ended"));
			}
			let frame = reading.as_mut().unwrap().read_frame().await.unwrap();
			bytes += frame.expect("group ended early").payload.len();
			if last {
				let end = reading.take().unwrap().read_frame().await.unwrap();
				assert!(end.is_none(), "group did not end after its last frame");
			}
		}
		assert_eq!(bytes, self.shape.expected());
	}
}

/// A fixture beside the runtime it runs on. Dropping it [`retire`]s the fixture when built
/// with [`Running::retired`], and otherwise drops it before the runtime.
pub(crate) struct Running<T> {
	fixture: Option<T>,
	runtime: tokio::runtime::Runtime,
	retire: bool,
}

impl<T> Running<T> {
	/// Build a fixture on `runtime` whose tasks must all end with it.
	fn retired(runtime: tokio::runtime::Runtime, build: impl Future<Output = T>) -> Self {
		Self {
			fixture: Some(runtime.block_on(build)),
			runtime,
			retire: true,
		}
	}

	/// Build a fixture on `runtime`, dropped without waiting for its tasks.
	fn dropped(runtime: tokio::runtime::Runtime, build: impl Future<Output = T>) -> Self {
		Self {
			fixture: Some(runtime.block_on(build)),
			runtime,
			retire: false,
		}
	}

	fn parts(&mut self) -> (&tokio::runtime::Runtime, &mut T) {
		(
			&self.runtime,
			self.fixture.as_mut().expect("dropped only with its runtime"),
		)
	}
}

impl<T> Drop for Running<T> {
	fn drop(&mut self) {
		let fixture = self.fixture.take();
		match self.retire {
			true => retire(&self.runtime, fixture),
			false => {
				let _context = self.runtime.enter();
				drop(fixture);
			}
		}
	}
}

/// Frames per sample, enough to amortize the one group opening in the open-group control.
const GROUP_OPEN_FRAMES: usize = 64;

#[derive(Clone, Copy)]
enum Timeline {
	Untimed,
	Timed,
	/// One group per second of media time, so even under a profiler the timestamps drive expiry.
	Live {
		groups: usize,
	},
}

#[derive(Clone, Copy)]
pub(crate) struct GroupOpenCase {
	viewers: usize,
	timeline: Timeline,
	frames_per_group: usize,
}

impl GroupOpenCase {
	pub(crate) fn frames(self) -> usize {
		GROUP_OPEN_FRAMES * self.viewers
	}

	fn stamp(self, group: u64, frame: u64) -> Timestamp {
		match self.timeline {
			Timeline::Untimed => Timestamp::unscaled(group),
			// A 50 Hz stream leaves unused keys between successive group starts.
			Timeline::Timed => Timestamp::from_millis((group + frame) * 20).unwrap(),
			Timeline::Live { .. } => Timestamp::from_millis((group + frame) * 1000).unwrap(),
		}
	}
}

impl fmt::Display for GroupOpenCase {
	fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
		write!(f, "viewers={},", self.viewers)?;
		match self.timeline {
			Timeline::Live { groups } => write!(f, "live_groups={groups}"),
			timeline => write!(
				f,
				"timed={},frames_per_group={}",
				matches!(timeline, Timeline::Timed),
				self.frames_per_group
			),
		}
	}
}

pub(crate) fn group_open_cases() -> impl Iterator<Item = GroupOpenCase> {
	[1, 16].into_iter().flat_map(|viewers| {
		let controls = [Timeline::Timed, Timeline::Untimed]
			.into_iter()
			.flat_map(move |timeline| {
				[1, GROUP_OPEN_FRAMES]
					.into_iter()
					.map(move |frames_per_group| GroupOpenCase {
						viewers,
						timeline,
						frames_per_group,
					})
			});
		controls.chain([64, 1024].map(|groups| GroupOpenCase {
			viewers,
			timeline: Timeline::Live { groups },
			frames_per_group: 1,
		}))
	})
}

/// A published track and its readers over direct lite-07 sessions, one hop with no relay.
pub(crate) struct GroupOpen {
	case: GroupOpenCase,
	producer: track::Producer,
	subscribers: Vec<track::Subscriber>,
	_route: origin::Route,
	_origins: Vec<origin::Producer>,
	_pairs: Vec<MockPair>,
	payload: Bytes,
	next: u64,
}

pub(crate) fn group_opening(case: GroupOpenCase) -> Running<GroupOpen> {
	let mut room = Running::retired(runtime(), async move {
		let (publisher, _) = make_origin(1, Some(RELAY_CACHE), false);
		let route = publisher.route("group-open", origin::RouteOptions::default()).unwrap();
		let info = match case.timeline {
			Timeline::Untimed => track::Info::default().with_max_age(None),
			_ => timed(),
		};
		let producer = route.broadcast().create_track(TRACK, info).unwrap();
		let mut subscribers = Vec::with_capacity(case.viewers);
		let mut pairs = Vec::with_capacity(case.viewers);
		let mut origins = Vec::with_capacity(case.viewers + 1);
		origins.push(publisher);
		for viewer in 0..case.viewers {
			let (origin, _) = make_origin(viewer as u64 + 2, Some(CLIENT_CACHE), false);
			let mut options = MockConnectOptions::new("moq-lite-07".parse().unwrap());
			options.server_publish = Some(origins[0].consume());
			options.client_subscribe = Some(origin.clone());
			pairs.push(connect_mock(options).await);
			let broadcast = origin
				.consume()
				.follow("group-open", None)
				.unwrap()
				.available()
				.await
				.unwrap()
				.unwrap();
			let subscription = match case.timeline {
				Timeline::Live { groups } => Some(track::Subscription::from(
					track::Range::from(track::Start::Live {
						min: None,
						max: Some(Duration::from_secs(groups as u64)),
					})
					.with_order(track::Order::Ascending),
				)),
				_ => None,
			};
			let subscriber = broadcast.track(TRACK).unwrap().subscribe(subscription).await.unwrap();
			subscribers.push(subscriber);
			origins.push(origin);
		}

		let payload = Bytes::from_static(&[15; 64]);
		let first = producer
			.append_group(Frame::new(case.stamp(0, 0), payload.clone()))
			.unwrap();
		first.finish().unwrap();
		for subscriber in &mut subscribers {
			assert_eq!(read_group(subscriber).await, payload.len());
		}
		GroupOpen {
			case,
			producer,
			subscribers,
			_route: route,
			_origins: origins,
			_pairs: pairs,
			payload,
			next: 1,
		}
	});
	if let Timeline::Live { groups } = case.timeline {
		for _ in 0..groups.div_ceil(GROUP_OPEN_FRAMES) {
			group_open_round(&mut room);
		}
	}
	room
}

/// Write and read each frame before writing the next, as a live publisher does.
pub(crate) fn group_open_round(fixture: &mut Running<GroupOpen>) {
	let (runtime, fixture) = fixture.parts();
	runtime.block_on(async {
		let case = fixture.case;
		let mut groups = Vec::with_capacity(case.viewers);
		for _ in 0..(GROUP_OPEN_FRAMES / case.frames_per_group) {
			let start = case.stamp(fixture.next, 0);
			let first = Frame::new(start, fixture.payload.clone());
			let mut group = fixture.producer.append_group(first).unwrap();
			for frame in 0..case.frames_per_group as u64 {
				let stamp = case.stamp(fixture.next, frame);
				if frame == 0 {
					for subscriber in &mut fixture.subscribers {
						let group = subscriber.recv_group().await.unwrap().unwrap();
						assert_eq!(group.start, start.value());
						groups.push(group);
					}
				} else {
					group.write_frame(Frame::new(stamp, fixture.payload.clone())).unwrap();
				}
				for group in &mut groups {
					let received = group.read_frame().await.unwrap().unwrap();
					assert_eq!(received.timestamp, stamp);
					assert_eq!(received.payload, fixture.payload);
				}
			}
			group.finish().unwrap();
			for mut group in groups.drain(..) {
				assert!(group.read_frame().await.unwrap().is_none());
			}
			fixture.next += match case.timeline {
				Timeline::Untimed => 1,
				_ => case.frames_per_group as u64,
			};
		}
	});
}

/// One delivery case: a version and a [`Shape`] it runs on, named by [`Shape::id`].
#[derive(Clone, Copy)]
pub(crate) struct Case {
	version: &'static str,
	shape: Shape,
}

impl Case {
	/// Payload bytes every viewer reads in one round.
	pub(crate) fn bytes(self) -> usize {
		self.shape.expected()
	}

	/// Frames every viewer reads in one round.
	pub(crate) fn frames(self) -> usize {
		self.shape.delivered()
	}

	/// Datagrams every viewer reads in one datagram round.
	pub(crate) fn objects(self) -> usize {
		self.shape.objects()
	}
}

impl fmt::Display for Case {
	fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
		f.write_str(&self.shape.id(self.version))
	}
}

/// Every [`VERSIONS`] entry crossed with `shapes`, keeping only the versions a shape runs on
/// when `filter` is set.
fn cases(shapes: impl IntoIterator<Item = Shape>, filter: bool) -> Vec<Case> {
	let shapes: Vec<_> = shapes.into_iter().collect();
	VERSIONS
		.into_iter()
		.flat_map(|version| {
			shapes
				.iter()
				.filter(move |shape| !filter || shape.runs_on(version))
				.map(move |&shape| Case { version, shape })
		})
		.collect()
}

/// Groups written and cache bytes charged, appended every 10s to a file that outlasts the run.
pub(crate) struct Report {
	file: std::fs::File,
	began: Instant,
	next: Duration,
}

impl Report {
	const EVERY: Duration = Duration::from_secs(10);

	fn open() -> Self {
		let path = std::env::temp_dir().join(format!("moq-session-cache-{}.log", std::process::id()));
		let file = std::fs::OpenOptions::new()
			.create(true)
			.append(true)
			.open(&path)
			.unwrap_or_else(|e| panic!("cannot open {}: {e}", path.display()));
		eprintln!("session: cache samples go to {}", path.display());
		Self {
			file,
			began: Instant::now(),
			next: Self::EVERY,
		}
	}

	fn due(&self) -> bool {
		self.began.elapsed() >= self.next
	}

	fn write(&mut self, sample: &str) {
		use std::io::Write;
		let elapsed = self.began.elapsed().as_secs_f64();
		writeln!(self.file, "elapsed={elapsed:.1}s {sample}").expect("write the cache sample");
		self.next += Self::EVERY;
	}
}

/// A delivery room on its own current-thread runtime.
pub(crate) type Delivering<B> = Running<Room<B>>;

pub(crate) fn delivering<B: Backend>(case: Case) -> Delivering<B> {
	let rt = runtime();
	// A datagram track ages what it holds on the clock it captured, here every track in the
	// room: frozen, so a slow round measures its cost rather than losing the datagrams it
	// held past their age. `retire` moves it past the route linger.
	if case.shape.datagrams {
		kio::clock::Manual::new().install(rt.handle());
	}
	Running::retired(rt, Room::<B>::new(case.version, case.shape))
}

/// Advance the cache clock before a round, outside the measurement: its cost grows with the
/// number of pools, not with the delivery being measured.
pub(crate) fn tick<B: Backend>(room: &mut Delivering<B>) {
	let (runtime, room) = room.parts();
	let _context = runtime.enter();
	room.tick();
}

pub(crate) fn round<B: Backend>(room: &mut Delivering<B>) {
	let (runtime, room) = room.parts();
	runtime.block_on(room.round());
}

/// Delivery cases over `shapes`, each on the versions it runs on.
fn delivery(shapes: impl IntoIterator<Item = Shape>) -> Vec<Case> {
	cases(shapes, true)
}

/// Metadata subscriptions against the same rooms read with the payload, swept over relay depth,
/// viewers, and tracks each viewer watches, at a frame large enough that payload dominates: the
/// headers' cost must not grow with the payload they stand for.
pub(crate) fn delivery_meta() -> Vec<Case> {
	let mut shapes = Vec::new();
	for relays in [1, 3] {
		for viewers in [1, 64] {
			for watch in [1, 8] {
				for meta in [false, true] {
					shapes.push(Shape {
						relays,
						viewers,
						watch,
						frame: 16 * 1024,
						meta: Some(meta),
						..Shape::BASE
					});
				}
			}
		}
	}
	delivery(shapes)
}

/// Small-group cost over independent publisher/viewer axes, with both egress request paths.
pub(crate) fn delivery_group_cost() -> Vec<Case> {
	delivery([1, 16].into_iter().flat_map(|publishers| {
		[1, 16, 64].into_iter().flat_map(move |viewers| {
			[64, 1024 * 1024].into_iter().flat_map(move |window| {
				[None, Some(Fetch::Groups)].map(move |fetch| Shape {
					publishers,
					viewers,
					window,
					fetch,
					..Shape::BASE
				})
			})
		})
	}))
}

/// Complete datagram delivery: per-object cost over independent publisher and viewer axes at
/// a small payload and one datagram per track per round, then payload size and cadence at 16
/// publishers and 16 viewers. 64 per round fills what a datagram track holds for an unread
/// consumer exactly.
pub(crate) fn delivery_datagram() -> Vec<Case> {
	let base = Shape {
		datagrams: true,
		..Shape::BASE
	};
	let cost = [1, 16].into_iter().flat_map(move |publishers| {
		[1, 16, 64].map(move |viewers| Shape {
			publishers,
			viewers,
			..base
		})
	});
	let payload = [1024].map(|frame| Shape { frame, ..base });
	let cadence = [16, 64].map(|burst| Shape { burst, ..base });
	delivery(cost.chain(payload).chain(cadence))
}

/// Cached FETCH write cost across independent publishers, viewers, and group lengths.
pub(crate) fn delivery_fetch_frames() -> Vec<Case> {
	delivery([1, 4].into_iter().flat_map(|publishers| {
		[1, 16].into_iter().flat_map(move |viewers| {
			[4, 256].map(move |group_frames| Shape {
				publishers,
				viewers,
				group_frames,
				fetch: Some(Fetch::Groups),
				..Shape::BASE
			})
		})
	}))
}

/// Independent one-group FETCHes across publishers, viewers, and burst lengths.
pub(crate) fn delivery_fetch_range() -> Vec<Case> {
	fetch_bursts(Fetch::Groups)
}

/// `delivery_fetch_range`'s rows read through one bounded subscription per burst instead,
/// the shape lite-07 amortizes: its per-request stream setup is paid once per burst.
pub(crate) fn delivery_fetch_span() -> Vec<Case> {
	fetch_bursts(Fetch::Span)
}

fn fetch_bursts(fetch: Fetch) -> Vec<Case> {
	delivery([1, 16].into_iter().flat_map(|publishers| {
		[1, 16].into_iter().flat_map(move |viewers| {
			[2, 16].map(move |burst| Shape {
				publishers,
				viewers,
				burst,
				fetch: Some(fetch),
				..Shape::BASE
			})
		})
	}))
}

pub(crate) fn delivery_compression() -> Vec<Case> {
	delivery([1, 16].into_iter().flat_map(|publishers| {
		[1, 16].map(move |viewers| Shape {
			publishers,
			viewers,
			compress: true,
			frame: 1024,
			..Shape::BASE
		})
	}))
}

/// Live media over independent publishers and viewers: every hop serves each group frame by
/// frame. The 256-publisher rows are [`delivery_scale`]'s alone, to keep this one short.
pub(crate) fn delivery_paced() -> Vec<Case> {
	delivery([1, 16].into_iter().flat_map(|publishers| {
		[1, 16, 256].map(move |viewers| Shape {
			publishers,
			viewers,
			paced: true,
			..Shape::BASE
		})
	}))
}

/// Whole groups over independent publishers and viewers.
pub(crate) fn delivery_scale() -> Vec<Case> {
	delivery([1, 16, 256].into_iter().flat_map(|publishers| {
		[1, 16, 256].map(move |viewers| Shape {
			publishers,
			viewers,
			..Shape::BASE
		})
	}))
}

/// One publisher session announcing many broadcasts, most of them unwatched.
pub(crate) fn delivery_broadcasts() -> Vec<Case> {
	delivery([16, 256, 4096].map(|broadcasts| Shape {
		publishers: 1,
		broadcasts,
		..Shape::BASE
	}))
}

/// Each viewer watches many broadcasts over one session, like a conference.
pub(crate) fn delivery_watch() -> Vec<Case> {
	delivery([1, 16, 256].map(|watch| Shape {
		publishers: 1,
		broadcasts: 256,
		watch,
		..Shape::BASE
	}))
}

/// One viewer session holding many silent broadcasts open beside the one it watches: each is
/// an announce request on the session, against a fixed route table. A wake for the watched
/// group should not cost a poll per held request.
pub(crate) fn delivery_prefixes() -> Vec<Case> {
	// Reserve one of the session's 1,024 discovery streams for the watched broadcast.
	delivery([1, 64, 1023].map(|follow| Shape {
		publishers: 1,
		broadcasts: 1025,
		viewers: 1,
		follow,
		..Shape::BASE
	}))
}

pub(crate) fn delivery_frame() -> Vec<Case> {
	delivery([64, 1024, 16 * 1024].map(|frame| Shape { frame, ..Shape::BASE }))
}

/// One session serving a backlog on each of its subscriptions: the serve loop that a
/// `kio::coop::Budget` bounds per poll.
pub(crate) fn delivery_burst() -> Vec<Case> {
	delivery(
		[(1, 1), (1, 8), (1, 64), (8, 1), (8, 8), (16, 16), (16, 64)].map(|(watch, burst)| Shape {
			publishers: 1,
			broadcasts: 16,
			viewers: 1,
			watch,
			burst,
			..Shape::BASE
		}),
	)
}

/// The same backlog behind one uni stream grant at a time.
pub(crate) fn delivery_credit() -> Vec<Case> {
	delivery([1, 16, 64].into_iter().flat_map(|watch| {
		[1, 16, 64].map(move |burst| Shape {
			publishers: 1,
			broadcasts: 64,
			viewers: 1,
			watch,
			burst,
			credit: Some(1),
			..Shape::BASE
		})
	}))
}

pub(crate) fn delivery_relays() -> Vec<Case> {
	delivery([1, 2, 4, 8].map(|relays| Shape {
		relays,
		viewers: 64,
		..Shape::BASE
	}))
}

/// Largest-group fills, swept over cached backlog (`groups_<span>`) and concurrent requests.
#[derive(Clone, Copy)]
pub(crate) struct Span {
	span: u64,
	pub(crate) requests: usize,
}

impl fmt::Display for Span {
	fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
		write!(f, "groups_{}/{}", self.span, self.requests)
	}
}

pub(crate) fn spans() -> Vec<Span> {
	[2u64, 16]
		.into_iter()
		.flat_map(|span| [1usize, 16].map(|requests| Span { span, requests }))
		.collect()
}

/// Draft-22 viewers each holding a subscription a cached burst ahead of the publisher.
pub(crate) struct RangeUpdates<B: Backend> {
	cluster: Cluster<B>,
	viewers: Vec<Viewer>,
	payload: Bytes,
	span: u64,
	/// The first group of the burst [`narrow`] writes next.
	next: u64,
	/// One past the burst [`narrow`] wrote, which [`range_update`] widens over.
	future: u64,
}

pub(crate) fn range_updates<B: Backend>(case: Span) -> Running<RangeUpdates<B>> {
	Running::dropped(runtime(), async move {
		let mut cluster = Cluster::<B>::new(
			"moq-transport-22",
			Shape {
				publishers: 1,
				..Shape::BASE
			},
			false,
		)
		.await;
		let mut viewers = Vec::new();
		for _ in 0..case.requests {
			let mut viewer = cluster.join(0, false).await;
			viewer
				.watch(
					&path(0),
					&[TRACK],
					Some(track::Subscription::default().with_ranges([from(case.span)])),
				)
				.await;
			viewers.push(viewer);
		}
		RangeUpdates {
			cluster,
			viewers,
			payload: Bytes::from_static(&[0; 64]),
			span: case.span,
			next: 0,
			future: 0,
		}
	})
}

/// Narrow every subscription past a fresh burst and write the burst, outside the measurement.
pub(crate) fn narrow<B: Backend>(fixture: &mut Running<RangeUpdates<B>>) {
	let (runtime, fixture) = fixture.parts();
	runtime.block_on(async {
		let future = fixture.next + fixture.span;
		for viewer in &mut fixture.viewers {
			viewer.subscribers[0]
				.update(track::Subscription::default().with_ranges([from(future)]))
				.unwrap();
		}
		let track = &mut fixture.cluster.tracks[0];
		let viewers = &mut fixture.viewers;
		kio::wait(|waiter| {
			for viewer in viewers.iter_mut() {
				assert!(viewer.subscribers[0].poll_recv_group(waiter).is_pending());
			}
			loop {
				if track
					.subscription()
					.is_some_and(|subscription| subscription.ranges == [from(future)])
				{
					return std::task::Poll::Ready(());
				}
				if track.poll_subscription_changed(waiter).is_pending() {
					return std::task::Poll::Pending;
				}
			}
		})
		.await;
		for key in fixture.next..future {
			assert_eq!(write_group(track, &fixture.payload, 1), key);
		}
		fixture.future = future;
	});
}

/// Widen every subscription over the burst's largest group and read it.
pub(crate) fn range_update<B: Backend>(fixture: &mut Running<RangeUpdates<B>>) {
	let (runtime, fixture) = fixture.parts();
	runtime.block_on(async {
		let future = fixture.future;
		for viewer in &mut fixture.viewers {
			viewer.subscribers[0]
				.update(track::Subscription::default().with_ranges([from(future - 1)]))
				.unwrap();
		}
		for viewer in &mut fixture.viewers {
			assert_eq!(read_group(&mut viewer.subscribers[0]).await, fixture.payload.len());
		}
		fixture.next = future;
	});
}

/// A cluster with history cached on every track, which new viewers join.
pub(crate) struct Joining<B: Backend> {
	cluster: Cluster<B>,
	shape: Shape,
	/// Broadcasts published to relay 0, joined from the last relay: every join is local on
	/// one relay and crosses one peer hop on a mesh.
	hosted: Vec<usize>,
	joins: usize,
	/// The viewer the last join connected, left after the measurement.
	joined: Option<Viewer>,
}

pub(crate) fn joining<B: Backend>(case: Case) -> Running<Joining<B>> {
	let Case { version, shape } = case;
	Running::retired(runtime(), async move {
		let cluster = Cluster::<B>::new(version, shape, false).await;
		let payload = Bytes::from(vec![0; shape.frame]);
		for track in &cluster.tracks {
			for key in 0..shape.history as u64 {
				let start = Timestamp::from_millis(key).unwrap();
				let mut group = track.append_group(Frame::new(start, payload.clone())).unwrap();
				for _ in 1..shape.group_frames {
					group.write_frame(Frame::new(start, payload.clone())).unwrap();
				}
				group.finish().unwrap();
			}
		}
		Joining {
			cluster,
			shape,
			hosted: (0..shape.total())
				.filter(|broadcast| (broadcast / shape.broadcasts) % shape.relays == 0)
				.collect(),
			joins: 0,
			joined: None,
		}
	})
}

/// Connect a viewer, resolve a hosted broadcast, and read its latest group.
pub(crate) fn join<B: Backend>(fixture: &mut Running<Joining<B>>) {
	let (runtime, fixture) = fixture.parts();
	let broadcast = fixture.hosted[fixture.joins % fixture.hosted.len()];
	fixture.joins += 1;
	let shape = fixture.shape;
	let viewer = runtime.block_on(async {
		let mut viewer = fixture.cluster.join(shape.relays - 1, false).await;
		viewer.watch(&path(broadcast), &[TRACK], None).await;
		let bytes = read_group(&mut viewer.subscribers[0]).await;
		assert_eq!(bytes, shape.group_frames * shape.frame);
		viewer
	});
	fixture.joined = Some(viewer);
}

/// Teardown is a leaving viewer's cost, not a joining one's.
pub(crate) fn leave<B: Backend>(fixture: &mut Running<Joining<B>>) {
	let (runtime, fixture) = fixture.parts();
	let joined = fixture.joined.take();
	runtime.block_on(async {
		drop(joined);
		tokio::task::yield_now().await;
	});
}

pub(crate) fn join_broadcasts() -> Vec<Case> {
	cases(
		[1, 2, 8].into_iter().flat_map(|relays| {
			[1, 64, 1024].map(move |broadcasts| Shape {
				publishers: 1,
				broadcasts,
				relays,
				..Shape::BASE
			})
		}),
		false,
	)
}

/// A live join skips a cached prefix. Sweep publishers against that prefix so resolving one
/// start cannot hide a scan of unrelated publishers or group IDs.
pub(crate) fn join_stale() -> Vec<Case> {
	cases(
		[1, 8, 32].into_iter().flat_map(|publishers| {
			[1, 64, 1024].map(move |history| Shape {
				publishers,
				history,
				..Shape::BASE
			})
		}),
		false,
	)
}

pub(crate) fn join_relays() -> Vec<Case> {
	cases([1, 2, 8].map(|relays| Shape { relays, ..Shape::BASE }), false)
}

/// `joins` viewers joining together on one track `audience` others already watch, over
/// moq-lite-07, whose upstream answers each join.
#[derive(Clone, Copy)]
pub(crate) struct Audience {
	audience: usize,
	joins: usize,
}

impl fmt::Display for Audience {
	fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
		write!(f, "audience={}/joins={}", self.audience, self.joins)
	}
}

impl Audience {
	pub(crate) fn joins(self) -> usize {
		self.joins
	}
}

pub(crate) fn audiences() -> Vec<Audience> {
	[1, 100, 500, 2000]
		.into_iter()
		.flat_map(|audience| [1, 8, 32].map(|joins| Audience { audience, joins }))
		.collect()
}

/// An audience that read the latest group and waits for the next.
pub(crate) struct Watched<B: Backend> {
	cluster: Cluster<B>,
	joins: usize,
	_audience: Vec<Viewer>,
	/// The viewers the last call joined, left after the measurement.
	joined: Vec<Viewer>,
}

impl<B: Backend> Watched<B> {
	/// Connect `count` viewers, then subscribe them all at once and read each one's latest group.
	async fn join(cluster: &mut Cluster<B>, count: usize) -> Vec<Viewer> {
		let mut viewers = Vec::with_capacity(count);
		for _ in 0..count {
			viewers.push(cluster.join(0, false).await);
		}
		futures_util::future::join_all(viewers.iter_mut().map(async |viewer| {
			viewer.watch(&path(0), &[TRACK], None).await;
			assert_eq!(read_group(&mut viewer.subscribers[0]).await, Shape::BASE.frame);
		}))
		.await;
		viewers
	}
}

pub(crate) fn watching<B: Backend>(case: Audience) -> Running<Watched<B>> {
	let shape = Shape {
		publishers: 1,
		..Shape::BASE
	};
	Running::retired(runtime(), async move {
		let mut cluster = Cluster::<B>::new("moq-lite-07", shape, false).await;
		let payload = Bytes::from(vec![0; shape.frame]);
		let group = cluster.tracks[0]
			.append_group(Frame::new(Timestamp::from_millis(0).unwrap(), payload))
			.unwrap();
		group.finish().unwrap();
		let audience = Watched::join(&mut cluster, case.audience).await;
		Watched {
			cluster,
			joins: case.joins,
			_audience: audience,
			joined: Vec::new(),
		}
	})
}

pub(crate) fn join_watched<B: Backend>(fixture: &mut Running<Watched<B>>) {
	let (runtime, fixture) = fixture.parts();
	fixture.joined = runtime.block_on(Watched::join(&mut fixture.cluster, fixture.joins));
}

/// Let the joined viewers leave, and everything they wake settle, outside the measurement.
pub(crate) fn leave_watched<B: Backend>(fixture: &mut Running<Watched<B>>) {
	let (runtime, fixture) = fixture.parts();
	let joined = std::mem::take(&mut fixture.joined);
	runtime.block_on(async {
		drop(joined);
		for _ in 0..16 {
			tokio::task::yield_now().await;
		}
	});
}

/// One more broadcast announced and withdrawn beside `broadcasts` a publisher already
/// announces through one relay, until each of `viewers` sessions saw both.
#[derive(Clone, Copy)]
pub(crate) struct Announce {
	version: &'static str,
	broadcasts: usize,
	viewers: usize,
}

impl fmt::Display for Announce {
	fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
		write!(
			f,
			"{}/broadcasts={}/viewers={}",
			self.version, self.broadcasts, self.viewers
		)
	}
}

pub(crate) fn announces() -> Vec<Announce> {
	VERSIONS
		.into_iter()
		.flat_map(|version| {
			[(16, 1), (4096, 1), (16, 64), (4096, 64)].map(|(broadcasts, viewers)| Announce {
				version,
				broadcasts,
				viewers,
			})
		})
		.collect()
}

/// A publisher's broadcasts and every viewer session's announcements of them.
pub(crate) struct Announcing<B: Backend> {
	cluster: Cluster<B>,
	routes: Vec<(Viewer, origin::Routes)>,
	/// The next fresh path: a broadcast's identity never comes back.
	next: usize,
}

pub(crate) fn announcing<B: Backend>(case: Announce) -> Running<Announcing<B>> {
	let Announce {
		version,
		broadcasts,
		viewers,
	} = case;
	Running::retired(runtime(), async move {
		let shape = Shape {
			publishers: 1,
			broadcasts,
			viewers,
			..Shape::BASE
		};
		let mut cluster = Cluster::<B>::new(version, shape, false).await;
		let mut routes = Vec::new();
		for _ in 0..viewers {
			let viewer = cluster.join(0, false).await;
			let mut announced = viewer.origin.consume().routes();
			for _ in 0..broadcasts {
				let event = announced.next().await.expect("announced");
				assert_eq!(event.kind, origin::RouteKind::Start);
			}
			routes.push((viewer, announced));
		}
		Announcing {
			cluster,
			routes,
			next: broadcasts,
		}
	})
}

pub(crate) fn announce<B: Backend>(fixture: &mut Running<Announcing<B>>) {
	let (runtime, fixture) = fixture.parts();
	runtime.block_on(async {
		let route = fixture.cluster.origins[0]
			.route(path(fixture.next), origin::RouteOptions::default())
			.unwrap();
		fixture.next += 1;
		for (_, announced) in fixture.routes.iter_mut() {
			let event = announced.next().await.expect("announced");
			assert_eq!(event.kind, origin::RouteKind::Start);
		}
		drop(route);
		for (_, announced) in fixture.routes.iter_mut() {
			let event = announced.next().await.expect("withdrawn");
			assert_eq!(event.kind, origin::RouteKind::End);
		}
	});
}

/// The dashboard aggregator's load: one session on relay 0 following every
/// node's per-project stats broadcast. Every other relay is a node publishing
/// `.stats/<project>/node/<node>` into its own origin, as `moq-relay`'s stats
/// producer does, so relay 0 reaches each one over a peer session.
#[derive(Clone, Copy)]
struct Dash {
	/// Relays in the mesh: relay 0 hosts the dash session, the rest are nodes.
	relays: usize,
	/// Projects with a stats broadcast on every node.
	projects: usize,
	/// Tracks per stats broadcast.
	tracks: usize,
}

impl Dash {
	fn total(&self) -> usize {
		(self.relays - 1) * self.projects * self.tracks
	}

	fn id(&self, version: &str) -> String {
		format!(
			"{version}/relays={}/projects={}/tracks={}/total={}",
			self.relays,
			self.projects,
			self.tracks,
			self.total()
		)
	}
}

/// A mesh of stats-publishing nodes with the dash session attached.
pub(crate) struct DashRoom<B: Backend> {
	_cluster: Cluster<B>,
	tracks: Vec<track::Producer>,
	_broadcasts: Vec<origin::Route>,
	dash: Viewer,
	payload: Bytes,
}

impl<B: Backend> DashRoom<B> {
	async fn new(version: &str, shape: Dash) -> Self {
		assert!(shape.relays > 1, "the dash needs a peer node");
		let mut cluster = Cluster::<B>::new(
			version,
			Shape {
				relays: shape.relays,
				publishers: 0,
				viewers: 0,
				..Shape::BASE
			},
			false,
		)
		.await;

		let names: Vec<_> = (0..shape.tracks).map(|track| format!("stat{track}")).collect();
		let mut tracks = Vec::new();
		let mut broadcasts = Vec::new();
		let mut paths = Vec::new();
		for node in 1..shape.relays {
			for project in 0..shape.projects {
				let path = format!(".stats/{project}/node/{node}");
				let broadcast = B::origin(&cluster.relays[node])
					.route(path.as_str(), origin::RouteOptions::default())
					.unwrap();
				for name in &names {
					tracks.push(broadcast.broadcast().create_track(name.as_str(), timed()).unwrap());
				}
				broadcasts.push(broadcast);
				paths.push(path);
			}
		}

		let mut dash = cluster.join(0, true).await;
		for path in &paths {
			dash.watch(path, &names, None).await;
		}

		let mut room = Self {
			_cluster: cluster,
			tracks,
			_broadcasts: broadcasts,
			dash,
			payload: Bytes::from(vec![0; DASH_FRAME]),
		};
		room.round().await;
		room
	}

	/// One stats tick: every track writes a single-frame group and the dash
	/// reads it.
	async fn round(&mut self) {
		for track in &self.tracks {
			write_group(track, &self.payload, 1);
		}
		let mut bytes = 0;
		for subscriber in &mut self.dash.subscribers {
			bytes += read_group(subscriber).await;
		}
		assert_eq!(bytes, self.tracks.len() * DASH_FRAME);
	}
}

/// One dash case: a version and a [`Dash`].
#[derive(Clone, Copy)]
pub(crate) struct Dashing {
	version: &'static str,
	shape: Dash,
}

impl Dashing {
	/// Tracks the dash reads each tick.
	pub(crate) fn total(self) -> usize {
		self.shape.total()
	}
}

impl fmt::Display for Dashing {
	fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
		f.write_str(&self.shape.id(self.version))
	}
}

fn dashes(shapes: impl IntoIterator<Item = Dash>) -> Vec<Dashing> {
	let shapes: Vec<_> = shapes.into_iter().collect();
	DASH_VERSIONS
		.into_iter()
		.flat_map(|version| shapes.iter().map(move |&shape| Dashing { version, shape }))
		.collect()
}

/// Production (2026-09): ~34 nodes x >=5 projects x ~24 tracks.
const PROD: Dash = Dash {
	relays: 35,
	projects: 5,
	tracks: 24,
};

/// More broadcasts at a fixed track count per broadcast.
pub(crate) fn dash_projects() -> Vec<Dashing> {
	dashes([1, 4, 16].map(|projects| Dash {
		relays: 5,
		projects,
		..PROD
	}))
}

/// More tracks per broadcast at a fixed broadcast count.
pub(crate) fn dash_tracks() -> Vec<Dashing> {
	dashes([6, 24, 96].map(|tracks| Dash {
		relays: 5,
		projects: 4,
		tracks,
	}))
}

/// More peer sessions carrying the same 32 broadcasts, then the production shape.
pub(crate) fn dash_relays() -> Vec<Dashing> {
	dashes(
		[2, 3, 5, 9, 17, 33]
			.map(|relays| Dash {
				relays,
				projects: 32 / (relays - 1),
				..PROD
			})
			.into_iter()
			.chain([PROD]),
	)
}

pub(crate) fn dashing<B: Backend>(case: Dashing) -> Running<DashRoom<B>> {
	Running::retired(runtime(), DashRoom::new(case.version, case.shape))
}

pub(crate) fn dash<B: Backend>(room: &mut Running<DashRoom<B>>) {
	let (runtime, room) = room.parts();
	runtime.block_on(room.round());
}

/// Versions for the churn sweep: the newest moq-transport draft and lite.
const CHURN_VERSIONS: [&str; 2] = ["moq-transport-22", "moq-lite-06"];

/// Sessions on one relay, each holding `held` subscriptions open while it churns one more.
#[derive(Clone, Copy)]
struct Churn {
	sessions: usize,
	held: usize,
}

impl Churn {
	fn id(&self, version: &str) -> String {
		format!("{version}/sessions={}/held={}", self.sessions, self.held)
	}
}

/// One churn case: a version and a [`Churn`].
#[derive(Clone, Copy)]
pub(crate) struct Churning {
	version: &'static str,
	shape: Churn,
}

impl fmt::Display for Churning {
	fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
		f.write_str(&self.shape.id(self.version))
	}
}

fn churns(shapes: impl IntoIterator<Item = Churn>) -> Vec<Churning> {
	let shapes: Vec<_> = shapes.into_iter().collect();
	CHURN_VERSIONS
		.into_iter()
		.flat_map(|version| shapes.iter().map(move |&shape| Churning { version, shape }))
		.collect()
}

pub(crate) fn churn_sessions() -> Vec<Churning> {
	churns([1, 16, 128].map(|sessions| Churn { sessions, held: 16 }))
}

pub(crate) fn churn_held() -> Vec<Churning> {
	churns(
		[1, 4, 16]
			.into_iter()
			.flat_map(|sessions| [1, 64, 1024].map(move |held| Churn { sessions, held })),
	)
}

pub(crate) fn churning<B: Backend>(case: Churning) -> Running<ChurnRoom<B>> {
	Running::retired(runtime(), ChurnRoom::new(case.version, case.shape))
}

pub(crate) fn churn<B: Backend>(room: &mut Running<ChurnRoom<B>>) {
	let (runtime, room) = room.parts();
	runtime.block_on(room.churn());
}

/// One relay publishing a broadcast with `held` shared tracks plus one churn track per session.
pub(crate) struct ChurnRoom<B: Backend> {
	_cluster: Cluster<B>,
	_held: Vec<track::Producer>,
	_viewers: Vec<Viewer>,
	/// Each session's view of the broadcast, to open the churned subscription on.
	broadcasts: Vec<broadcast::Consumer>,
	/// The relay's side of each session's churn track, to wait out its close.
	churn: Vec<track::Producer>,
	/// The session the next churn goes to.
	next: usize,
}

impl<B: Backend> ChurnRoom<B> {
	async fn new(version: &str, shape: Churn) -> Self {
		let mut cluster = Cluster::<B>::new(
			version,
			Shape {
				relays: 1,
				publishers: 1,
				viewers: 0,
				..Shape::BASE
			},
			false,
		)
		.await;
		let published = cluster._broadcasts[0].broadcast();
		let held: Vec<_> = (0..shape.held).map(|i| format!("held{i}")).collect();
		let tracks: Vec<_> = held
			.iter()
			.map(|name| {
				published
					.create_track(name.as_str(), moq_net::track::Info::default().with_max_age(None))
					.unwrap()
			})
			.collect();
		let churn: Vec<_> = (0..shape.sessions)
			.map(|i| {
				published
					.create_track(format!("churn{i}"), moq_net::track::Info::default().with_max_age(None))
					.unwrap()
			})
			.collect();

		let mut viewers = Vec::new();
		let mut broadcasts = Vec::new();
		for _ in 0..shape.sessions {
			let mut viewer = cluster.join(0, false).await;
			viewer.watch(&path(0), &held, None).await;
			broadcasts.push(
				viewer
					.origin
					.consume()
					.follow(path(0), None)
					.unwrap()
					.available()
					.await
					.unwrap()
					.unwrap(),
			);
			viewers.push(viewer);
		}
		Self {
			_cluster: cluster,
			_held: tracks,
			_viewers: viewers,
			broadcasts,
			churn,
			next: 0,
		}
	}

	/// Open and close one subscription, round-robin over the sessions.
	async fn churn(&mut self) {
		let session = self.next;
		self.next = (self.next + 1) % self.broadcasts.len();
		let track = self.broadcasts[session].track(&format!("churn{session}")).unwrap();
		let mut subscriber = track.subscribe(None).await.unwrap();
		// Keep the reader polled while its per-route subscription resolves. No
		// groups are produced here, so this starts demand without consuming data.
		kio::wait(|waiter| {
			assert!(subscriber.poll_recv_group(waiter).is_pending());
			while std::task::ready!(self.churn[session].poll_subscription_changed(waiter))
				.unwrap()
				.is_none()
			{}
			std::task::Poll::Ready(())
		})
		.await;
		drop(subscriber);
		drop(track);
		let mut demand = self.churn[session].demand();
		while demand.wanted_changed().await.unwrap() {}
	}
}

pub(crate) struct IdleRoom {
	_viewers: Vec<(MockPair, Vec<moq_net::bandwidth::Consumer>)>,
}

impl IdleRoom {
	async fn new(version: &str, sessions: usize, consumers: usize) -> Self {
		let (relay, driver) = origin::Producer::new(origin::Config::new(std::num::NonZeroU64::new(1).unwrap()));
		harness::spawn(driver);
		let mut viewers = Vec::new();
		for _ in 0..sessions {
			let mut options = MockConnectOptions::new(version.parse().unwrap());
			options.server_publish = Some(relay.consume());
			// A QUIC backend reports both; Lite serves PROBE, IETF samples on demand.
			options.stats = MockStats {
				estimated_send_rate: Some(1_000_000),
				rtt: Some(Duration::from_millis(40)),
			};
			let pair = connect_mock(options).await;
			let mut probes = Vec::new();
			for _ in 0..consumers {
				let mut probe = if version.parse::<Version>().unwrap().is_lite() {
					pair.client.recv_bandwidth().unwrap()
				} else {
					pair.server.send_bandwidth().unwrap()
				};
				probe.changed().await.unwrap();
				probes.push(probe);
			}
			viewers.push((pair, probes));
		}
		Self { _viewers: viewers }
	}
}

/// Idle viewer sessions, each holding `consumers` PROBE or transport-estimate consumers.
#[derive(Clone, Copy)]
pub(crate) struct Idle {
	version: &'static str,
	pub(crate) sessions: usize,
	consumers: usize,
}

impl fmt::Display for Idle {
	fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
		write!(
			f,
			"{}/sessions={}/consumers={}",
			self.version, self.sessions, self.consumers
		)
	}
}

pub(crate) fn idles() -> Vec<Idle> {
	["moq-lite-06", "moq-transport-22"]
		.into_iter()
		.flat_map(|version| {
			[1, 64, 1024].into_iter().flat_map(move |sessions| {
				[0, 1, 8].map(move |consumers| Idle {
					version,
					sessions,
					consumers,
				})
			})
		})
		.collect()
}

/// Its own runtime, so its paused clock and sessions end with the case.
pub(crate) fn idling(case: Idle) -> Running<IdleRoom> {
	Running::dropped(runtime(), async move {
		tokio::time::pause();
		IdleRoom::new(case.version, case.sessions, case.consumers).await
	})
}

/// Let a second of protocol time pass. Paused time skips the wait itself.
pub(crate) fn idle(room: &mut Running<IdleRoom>) {
	// The timer arms when built, which needs the runtime, so build it inside.
	room.runtime
		.block_on(async { kio::clock::sleep(Duration::from_secs(1)).await });
}

/// One relay serving one broadcast's one-frame groups to viewers on a multi-threaded runtime
/// of `workers` threads, as the relay load harness's `fanout` workload does; see the module
/// docs.
#[derive(Clone, Copy)]
pub(crate) struct Fanout {
	version: &'static str,
	workers: usize,
}

impl Fanout {
	const SHAPE: Shape = Shape {
		publishers: 1,
		viewers: 64,
		frame: 400,
		group_frames: 1,
		..Shape::BASE
	};

	/// Groups delivered per round: one to each viewer.
	pub(crate) fn groups(self) -> usize {
		Self::SHAPE.viewers
	}
}

impl fmt::Display for Fanout {
	fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
		write!(f, "{}/workers={}", self.version, self.workers)
	}
}

pub(crate) fn fanouts() -> Vec<Fanout> {
	[1, 16]
		.into_iter()
		.flat_map(|workers| ["moq-lite-06", "moq-lite-07"].map(|version| Fanout { version, workers }))
		.collect()
}

pub(crate) fn fanning<B: Backend>(case: Fanout) -> Delivering<B> {
	Running::dropped(threaded(case.workers), Room::<B>::new(case.version, Fanout::SHAPE))
}

/// Withdraw a batch across a full mesh of `relays`, `broadcasts` at once.
#[derive(Clone, Copy)]
pub(crate) struct Withdrawal {
	relays: usize,
	broadcasts: usize,
}

impl fmt::Display for Withdrawal {
	fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
		write!(f, "{}r_{}b", self.relays, self.broadcasts)
	}
}

/// Sweeping both peers and prefixes.
pub(crate) fn withdrawals() -> Vec<Withdrawal> {
	[4, 8, 16]
		.into_iter()
		.flat_map(|relays| [1, 32].map(|broadcasts| Withdrawal { relays, broadcasts }))
		.collect()
}

/// A mesh with every broadcast announced to the last relay, ready to withdraw them.
pub(crate) struct Withdrawing<B: Backend> {
	announced: origin::Routes,
	live: Vec<origin::Route>,
	broadcasts: usize,
	_cluster: Cluster<B>,
}

/// Paused protocol time lets the quiet-point timeout drain pending work without including a
/// real wait in the measurement.
pub(crate) fn withdrawing<B: Backend>(case: Withdrawal) -> Running<Withdrawing<B>> {
	let Withdrawal { relays, broadcasts } = case;
	Running::dropped(runtime(), async move {
		tokio::time::pause();
		let shape = Shape {
			relays,
			publishers: 0,
			..Shape::BASE
		};
		let cluster = Cluster::<B>::new("moq-lite-06", shape, false).await;
		let mut announced = B::origin(cluster.relays.last().unwrap()).consume().routes();
		let live: Vec<_> = (0..broadcasts)
			.map(|i| {
				B::origin(&cluster.relays[i % (relays - 1)])
					.route(path(i), origin::RouteOptions::default())
					.unwrap()
			})
			.collect();
		while kio::clock::timeout(Duration::from_secs(1), announced.next())
			.await
			.is_ok()
		{}
		Withdrawing {
			announced,
			live,
			broadcasts,
			_cluster: cluster,
		}
	})
}

/// Withdraw every broadcast and wait until the last relay saw each go.
pub(crate) fn withdraw<B: Backend>(mut fixture: Running<Withdrawing<B>>) -> Running<Withdrawing<B>> {
	let (runtime, fixture_ref) = fixture.parts();
	runtime.block_on(async {
		drop(std::mem::take(&mut fixture_ref.live));
		let mut retracted = 0;
		while let Ok(Some(event)) = kio::clock::timeout(Duration::from_secs(1), fixture_ref.announced.next()).await {
			assert!(
				matches!(
					event,
					moq_net::origin::RouteEvent {
						kind: moq_net::origin::RouteKind::End,
						..
					}
				),
				"{event:?}"
			);
			retracted += 1;
		}
		assert_eq!(retracted, fixture_ref.broadcasts);
	});
	fixture
}

/// The version the high stream-count sweeps run on: the lite draft whose one session carries
/// every subscription, and every group, as a stream of its own.
const DENSE_VERSION: &str = "moq-lite-07";

/// Tracks per broadcast in the high stream-count sweeps, about what a stats broadcast holds.
const DENSE_TRACKS: usize = 25;

/// Distinct snapshots the dense tracks cycle through, picked by track and group start, so a
/// crossed, stale, or corrupt delivery fails.
const SNAPSHOTS: usize = 16;

/// `moq-json` snapshot frames: with deltas off, each frame is the whole value as JSON, here a
/// telemetry document of about 1 KiB whose repeated keys a deflated track squeezes.
fn snapshots() -> Vec<Bytes> {
	(0..SNAPSHOTS)
		.map(|i| {
			let peers: Vec<_> = (0..8)
				.map(|peer| {
					serde_json::json!({
						"peer": format!("relay-{peer}.example"),
						"rtt_us": 12_000 + 97 * peer + i,
						"bytes_sent": 1_000_000 * (i + 1) + peer,
						"bytes_received": 750_000 * (i + 1) + peer,
						"subscriptions": 40 + peer,
					})
				})
				.collect();
			let value = serde_json::json!({
				"node": "relay-0.example",
				"version": i,
				"sessions": { "open": 1_000 + i, "closed": 37 * i },
				"peers": peers,
			});
			Bytes::from(serde_json::to_vec(&value).unwrap())
		})
		.collect()
}

/// The snapshot track `index` carries in the group starting at `start`.
fn snapshot(snapshots: &[Bytes], index: usize, start: u64) -> &Bytes {
	&snapshots[(index + start as usize) % SNAPSHOTS]
}

/// Write the next single-frame group on track `index`, carrying the snapshot it picks.
fn write_snapshot(track: &track::Producer, index: usize, snapshots: &[Bytes]) {
	let start = track.largest().map_or(0, |largest| largest.group + 1);
	append_next(track, snapshot(snapshots, index, start)).finish().unwrap();
}

/// Read the next group of track `index`, asserting it holds exactly the snapshot it picks.
async fn read_snapshot(subscriber: &mut track::Subscriber, index: usize, snapshots: &[Bytes]) {
	let mut group = subscriber.recv_group().await.unwrap().expect("track ended");
	let frame = group.read_frame().await.unwrap().expect("a snapshot frame");
	assert_eq!(&frame.payload, snapshot(snapshots, index, group.start));
	assert!(
		group.read_frame().await.unwrap().is_none(),
		"one frame per snapshot group"
	);
}

/// One relay with a publisher session announcing `tracks` tracks, [`DENSE_TRACKS`] per
/// broadcast, each holding one snapshot group.
struct Dense<B: Backend> {
	cluster: Cluster<B>,
	paths: Vec<String>,
	names: Vec<String>,
	tracks: Vec<track::Producer>,
	_broadcasts: Vec<origin::Route>,
	snapshots: Vec<Bytes>,
	cache_now: moq_net::clock::Instant,
}

impl<B: Backend> Dense<B> {
	async fn new(tracks: usize, compress: bool) -> Self {
		assert_eq!(tracks % DENSE_TRACKS, 0, "whole broadcasts only");
		let shape = Shape {
			publishers: 0,
			viewers: 0,
			..Shape::BASE
		};
		// Expiry-only pools: a tick between calls expires history, so no capacity sheds an
		// unread snapshot.
		let mut cluster = Cluster::<B>::new(DENSE_VERSION, shape, true).await;
		let (origin, pool) = cluster.origin(CLIENT_CACHE);
		cluster.pools.push(pool);

		let compression = match compress {
			true => track::Compression::Deflate,
			false => track::Compression::None,
		};
		let snapshots = snapshots();
		let names: Vec<_> = (0..DENSE_TRACKS).map(|track| format!("stat{track}")).collect();
		let mut paths = Vec::new();
		let mut producers = Vec::new();
		let mut broadcasts = Vec::new();
		for broadcast in 0..tracks / DENSE_TRACKS {
			let route = origin.route(path(broadcast), origin::RouteOptions::default()).unwrap();
			for name in &names {
				let track = route
					.broadcast()
					.create_track(name.as_str(), timed().with_compression(compression))
					.unwrap();
				write_snapshot(&track, producers.len(), &snapshots);
				producers.push(track);
			}
			paths.push(path(broadcast));
			broadcasts.push(route);
		}

		let mut options = MockConnectOptions::new(cluster.version);
		options.client_publish = Some(origin.consume());
		options.server_subscribe = Some(B::origin(&cluster.relays[0]).clone());
		let pair = B::connect(options, &cluster.relays[0], false).await;
		pair.server_transport.stop_recording();
		cluster._pairs.push(pair);
		cluster.origins.push(origin);

		Self {
			cluster,
			paths,
			names,
			tracks: producers,
			_broadcasts: broadcasts,
			snapshots,
			cache_now: moq_net::clock::Instant::now(),
		}
	}

	/// Connect a fresh session, subscribe to every track in one burst, in [`Self::tracks`]
	/// order, and read each track's first delivered snapshot.
	async fn viewer(&mut self) -> Viewer {
		let mut viewer = self.cluster.join(0, false).await;
		viewer._pair.server_transport.stop_recording();
		let origin = viewer.origin.consume();
		let broadcasts = futures_util::future::join_all(self.paths.iter().map(|path| {
			let mut follow = origin.follow(path, None).unwrap();
			async move { follow.available().await.unwrap().unwrap() }
		}))
		.await;
		let subscribes = broadcasts.iter().flat_map(|broadcast| {
			self.names
				.iter()
				.map(|name| broadcast.track(name.as_str()).unwrap().subscribe(None))
		});
		viewer.subscribers = futures_util::future::try_join_all(subscribes).await.unwrap();
		futures_util::future::join_all(
			viewer
				.subscribers
				.iter_mut()
				.enumerate()
				.map(|(index, subscriber)| read_snapshot(subscriber, index, &self.snapshots)),
		)
		.await;
		viewer
	}

	/// Expire every cached group older than the window, `viewer`'s included, outside timing.
	fn tick(&mut self, viewer: &Viewer) {
		self.cache_now = self.cache_now.saturating_add(cache::DEFAULT_EXPIRY);
		for pool in self.cluster.pools.iter().chain([&viewer.pool]) {
			pool.poll(self.cache_now, &kio::Waiter::noop());
		}
	}
}

/// One high stream-count case: tracks on one viewer session, the percent of them updating
/// each tick, and whether the tracks deflate their snapshots.
#[derive(Clone, Copy)]
pub(crate) struct Sparse {
	tracks: usize,
	percent: usize,
	compress: bool,
}

impl Sparse {
	/// Tracks updated, and so snapshots delivered, per tick.
	pub(crate) fn updated(self) -> usize {
		self.tracks * self.percent / 100
	}
}

impl fmt::Display for Sparse {
	fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
		write!(
			f,
			"{DENSE_VERSION}/tracks={}/update={}%/{}",
			self.tracks,
			self.percent,
			if self.compress { "deflate" } else { "plain" }
		)
	}
}

/// Tracks on one session against the share of them updating each tick, deflated and plain: a
/// cost per update that grows with the idle tracks beside it shows as a slope over `tracks`.
pub(crate) fn high_streams() -> Vec<Sparse> {
	let mut cases = Vec::new();
	for compress in [true, false] {
		for tracks in [1_000, 4_000, 10_000] {
			for percent in [1, 10] {
				cases.push(Sparse {
					tracks,
					percent,
					compress,
				});
			}
		}
	}
	cases
}

/// A viewer session subscribed to every track of a [`Dense`] relay.
pub(crate) struct SparseRoom<B: Backend> {
	dense: Dense<B>,
	viewer: Viewer,
	updated: usize,
	/// The first track the next tick updates, so every track takes its turn.
	next: usize,
}

impl<B: Backend> SparseRoom<B> {
	/// One tick: the next `updated` tracks each write a snapshot group and the viewer reads it.
	async fn round(&mut self) {
		let total = self.dense.tracks.len();
		let turn = || (0..self.updated).map(|i| (self.next + i) % total);
		for track in turn() {
			write_snapshot(&self.dense.tracks[track], track, &self.dense.snapshots);
		}
		for track in turn() {
			read_snapshot(&mut self.viewer.subscribers[track], track, &self.dense.snapshots).await;
		}
		self.next = (self.next + self.updated) % total;
	}
}

pub(crate) fn sparse<B: Backend>(case: Sparse) -> Running<SparseRoom<B>> {
	Running::retired(runtime(), async move {
		let mut dense = Dense::<B>::new(case.tracks, case.compress).await;
		let viewer = dense.viewer().await;
		SparseRoom {
			dense,
			viewer,
			updated: case.updated(),
			next: 0,
		}
	})
}

pub(crate) fn sparse_tick<B: Backend>(room: &mut Running<SparseRoom<B>>) {
	let (runtime, room) = room.parts();
	let _context = runtime.enter();
	room.dense.tick(&room.viewer);
}

pub(crate) fn sparse_round<B: Backend>(room: &mut Running<SparseRoom<B>>) {
	let (runtime, room) = room.parts();
	runtime.block_on(room.round());
}

/// One reconnect storm: the live tracks a fresh session subscribes to at once.
#[derive(Clone, Copy)]
pub(crate) struct Storm {
	tracks: usize,
}

impl Storm {
	pub(crate) fn tracks(self) -> usize {
		self.tracks
	}
}

impl fmt::Display for Storm {
	fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
		write!(f, "{DENSE_VERSION}/tracks={}", self.tracks)
	}
}

pub(crate) fn reconnect_storms() -> Vec<Storm> {
	[1_000, 4_000, 10_000].map(|tracks| Storm { tracks }).into()
}

/// A [`Dense`] relay whose tracks a resident viewer keeps live, so a reconnecting session
/// finds each one subscribed upstream and its latest snapshot cached.
pub(crate) struct Storming<B: Backend> {
	dense: Dense<B>,
	_resident: Viewer,
	/// The session the last storm connected, left after the measurement, so `retained_bytes`
	/// counts what it holds per subscribed track.
	joined: Option<Viewer>,
}

pub(crate) fn storming<B: Backend>(case: Storm) -> Running<Storming<B>> {
	Running::retired(runtime(), async move {
		let mut dense = Dense::<B>::new(case.tracks, false).await;
		let resident = dense.viewer().await;
		Storming {
			dense,
			_resident: resident,
			joined: None,
		}
	})
}

/// A reconnect: a fresh session subscribing to every track at once, as [`Dense::viewer`].
pub(crate) fn storm<B: Backend>(fixture: &mut Running<Storming<B>>) {
	let (runtime, fixture) = fixture.parts();
	fixture.joined = Some(runtime.block_on(fixture.dense.viewer()));
}

/// Teardown is a leaving session's cost, not a storm's. A storm writes nothing, so no
/// history builds up between calls to expire.
pub(crate) fn unstorm<B: Backend>(fixture: &mut Running<Storming<B>>) {
	let (runtime, fixture) = fixture.parts();
	let joined = fixture.joined.take();
	runtime.block_on(async {
		drop(joined);
		tokio::task::yield_now().await;
	});
}

/// Stamp the scenarios both the model and the relay run as benchmarks on `$backend`, a
/// [`Backend`] in scope where this expands.
macro_rules! benches {
	($backend:ident) => {
		$crate::session::benches!(@delivery $backend, session_delivery_compression, delivery_compression, bytes = bytes);
		$crate::session::benches!(@delivery $backend, session_delivery_paced, delivery_paced, items = frames);
		$crate::session::benches!(@delivery $backend, session_delivery_scale, delivery_scale, items = frames);
		$crate::session::benches!(@delivery $backend, session_delivery_broadcasts, delivery_broadcasts, bytes = bytes);
		$crate::session::benches!(@delivery $backend, session_delivery_watch, delivery_watch, bytes = bytes);
		$crate::session::benches!(@delivery $backend, session_delivery_prefixes, delivery_prefixes, bytes = bytes);
		$crate::session::benches!(@delivery $backend, session_delivery_frame, delivery_frame, bytes = bytes);
		$crate::session::benches!(@delivery $backend, session_delivery_burst, delivery_burst, bytes = bytes);
		$crate::session::benches!(@delivery $backend, session_delivery_credit, delivery_credit, bytes = bytes);
		$crate::session::benches!(@delivery $backend, session_delivery_relays, delivery_relays, bytes = bytes);
		$crate::session::benches!(@delivery $backend, session_delivery_group_cost, delivery_group_cost, bytes = bytes);
		$crate::session::benches!(@delivery $backend, session_delivery_datagram, delivery_datagram, items = objects);
		$crate::session::benches!(@delivery $backend, session_delivery_fetch_frames, delivery_fetch_frames, bytes = bytes);
		$crate::session::benches!(@delivery $backend, session_delivery_fetch_range, delivery_fetch_range, bytes = bytes);
		$crate::session::benches!(@delivery $backend, session_delivery_fetch_span, delivery_fetch_span, bytes = bytes);

		$crate::session::benches!(@join $backend, session_join_broadcasts, join_broadcasts);
		$crate::session::benches!(@join $backend, session_join_stale, join_stale);
		$crate::session::benches!(@join $backend, session_join_relays, join_relays);

		#[swole::bench(
			args = $crate::session::announces(),
			setup = $crate::session::announcing::<$backend>
		)]
		fn session_announce(fixture: &mut $crate::session::Running<$crate::session::Announcing<$backend>>) {
			$crate::session::announce(fixture);
		}

		$crate::session::benches!(@churn $backend, session_churn_sessions, churn_sessions);
		$crate::session::benches!(@churn $backend, session_churn_held, churn_held);

		$crate::session::benches!(@dash $backend, session_dash_projects, dash_projects);
		$crate::session::benches!(@dash $backend, session_dash_tracks, dash_tracks);
		$crate::session::benches!(@dash $backend, session_dash_relays, dash_relays);

		#[swole::bench(
			args = $crate::session::high_streams(),
			setup = $crate::session::sparse::<$backend>,
			before = $crate::session::sparse_tick::<$backend>,
			items = $crate::session::Sparse::updated
		)]
		fn session_high_streams(room: &mut $crate::session::Running<$crate::session::SparseRoom<$backend>>) {
			$crate::session::sparse_round(room);
		}

		#[swole::bench(
			args = $crate::session::reconnect_storms(),
			setup = $crate::session::storming::<$backend>,
			after = $crate::session::unstorm::<$backend>,
			items = $crate::session::Storm::tracks
		)]
		fn session_reconnect_storm(fixture: &mut $crate::session::Running<$crate::session::Storming<$backend>>) {
			$crate::session::storm(fixture);
		}

		#[swole::bench(
			args = $crate::session::withdrawals(),
			setup = $crate::session::withdrawing::<$backend>
		)]
		fn session_withdrawal(
			fixture: $crate::session::Running<$crate::session::Withdrawing<$backend>>,
		) -> $crate::session::Running<$crate::session::Withdrawing<$backend>> {
			$crate::session::withdraw(fixture)
		}
	};
	(@delivery $backend:ident, $name:ident, $cases:ident, $unit:ident = $count:ident) => {
		#[swole::bench(
			args = $crate::session::$cases(),
			setup = $crate::session::delivering::<$backend>,
			before = $crate::session::tick::<$backend>,
			$unit = $crate::session::Case::$count
		)]
		fn $name(room: &mut $crate::session::Delivering<$backend>) {
			$crate::session::round(room);
		}
	};
	(@join $backend:ident, $name:ident, $cases:ident) => {
		#[swole::bench(
			args = $crate::session::$cases(),
			setup = $crate::session::joining::<$backend>,
			after = $crate::session::leave::<$backend>
		)]
		fn $name(fixture: &mut $crate::session::Running<$crate::session::Joining<$backend>>) {
			$crate::session::join(fixture);
		}
	};
	(@churn $backend:ident, $name:ident, $cases:ident) => {
		#[swole::bench(
			args = $crate::session::$cases(),
			setup = $crate::session::churning::<$backend>,
			items = |_| 1
		)]
		fn $name(room: &mut $crate::session::Running<$crate::session::ChurnRoom<$backend>>) {
			$crate::session::churn(room);
		}
	};
	(@dash $backend:ident, $name:ident, $cases:ident) => {
		#[swole::bench(
			args = $crate::session::$cases(),
			setup = $crate::session::dashing::<$backend>,
			items = $crate::session::Dashing::total
		)]
		fn $name(room: &mut $crate::session::Running<$crate::session::DashRoom<$backend>>) {
			$crate::session::dash(room);
		}
	};
}
pub(crate) use benches;

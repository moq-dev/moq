//! Relays over QUIC on kio's simulator, each call one seeded run with no sockets or host clock:
//! every relay serves a moq-tokio [`Server`](moq_tokio::Server) on its own simulated host, and
//! every client and peer dial crosses a seeded path whose access links queue until they drop
//! (bufferbloat), never losing packets at random.
//!
//! - `slow_viewer_isolation`: one publisher's video and audio through one relay to fast viewers
//!   and bufferbloated slow ones, swept over viewers and the slow share. Fast viewers must read
//!   every group whole however many slow ones share the relay.
//! - `cluster_failover`: an edge -> core -> edge cluster with a costlier backup core, swept over
//!   active subscriptions and how the primary leaves the path: its link to the viewer's edge
//!   cut, or a graceful `GOAWAY` drain. Every broadcast must move to the backup and every
//!   subscription must read every group from the first one it receives after the cut.
//! - `mixed_priority`: bulk video beside high-priority control groups and telemetry datagrams
//!   over one bufferbloated link that goes dark for a second, swept over link headroom and the
//!   control rate. Every control group must arrive whole.
//! - `join_ramp`: viewers of every broadcast joining all at once across one relay, swept over
//!   broadcasts and subscriptions per connection. A group from a subscription's live floor on
//!   is lost while the join ramps up at most; once it settles, none is.
//! - `listed_ranges`: one viewer whose subscription lists many ranges beside one following
//!   the live edge, swept over the ranges, up to `limits.client.ranges`, and what they ask
//!   for. Every group a range names must arrive whole.
//! - `tunnel_setup`: requests through tunnels across a chain of relays, swept over the relays,
//!   the tunnels dialed at once, and whether a request leaves with its dial or waits for the
//!   answer. Every reply must take the one round trip, or two, that it says.
//! - `tunnel_bulk`: bulk tunnels sharing one bufferbloated link with an interactive one, half of
//!   them unread until the rest are done, swept over the tunnels and the bytes in each. Every
//!   byte must arrive.
//! - `flow_load`: datagram flows across two relays to a client behind a bufferbloated link, beside
//!   an interactive tunnel, swept over the flows and the share of the link they offer. Half of it
//!   must arrive whole; twice it records what is lost, and what is left for the tunnel.
//! - `push_fan_in`: producers pushing a track each across two relays to one collector behind a
//!   bufferbloated link, swept over the producers and the load they offer that link. Every push
//!   must be taken once and end cleanly, and every group must arrive whole while the link has room.
//!
//! Beside swole's compute and memory measures, each call records the shared
//! [`simulation::Outcomes`] and its own counters. A call returns the relays' clusters, so
//! `retained_bytes` reads what the relays still hold once the run ends.
//!
//! Run with `cargo bench -p moq-relay --features test-support --bench relay_sim`, and replay or
//! pick a seed with `KIO_SIM_SEED`.
#![expect(
	deprecated,
	reason = "tests and benches end groups without a declared end until 0.23 removes the call"
)]

#[path = "../../kuic/benches/simulation/mod.rs"]
mod simulation;

use std::{
	cell::{Cell, RefCell},
	collections::{BTreeMap, BTreeSet},
	fmt,
	net::{IpAddr, Ipv4Addr, SocketAddr},
	time::Duration,
};

use futures_util::{StreamExt as _, stream::FuturesUnordered};
use kio::clock::Instant;
use moq_net::{
	Timescale, Timestamp,
	frame::Frame,
	origin,
	track::{self, Range, Start, Subscription},
};
use moq_relay::{auth, cluster, shutdown};
use moq_tokio::quic::driver::sim::{Bottleneck, Link, Network, Path};
use simulation::{Outcomes, run, seeds};
use swole::Counter;

/// Where each relay serves, on its own host.
const PORT: u16 = 443;
/// Where each client binds, on its own host.
const CLIENT_PORT: u16 = 4433;
/// The one-way latency of every path.
const LATENCY: Duration = Duration::from_millis(10);
/// How long a scenario may take, in simulated time, before it counts as stalled.
const TIMEOUT: Duration = Duration::from_secs(120);
/// How long a draining relay waits before closing the sessions it still serves.
const DRAIN_DEADLINE: Duration = Duration::from_secs(5);

/// The `n`th relay's host.
fn relay_ip(n: u8) -> IpAddr {
	IpAddr::V4(Ipv4Addr::new(10, 0, 0, n))
}

/// The `n`th client's host, each its own machine.
fn client_ip(n: usize) -> IpAddr {
	let [hi, lo] = u16::try_from(n).expect("client count").to_be_bytes();
	IpAddr::V4(Ipv4Addr::new(10, 1, hi, lo))
}

/// A server identity for `localhost`, generated once per case rather than per call, and the
/// fingerprints that trust it.
///
/// Also runs an empty simulation, so the simulator reads its environment settings here
/// rather than in a measured call.
fn identity() -> moq_tokio::tls::Serve {
	kio::clock::sim::run_seeded(0, async {});
	let _ = rind_rustls::default_provider().install_default();
	let mut listen = moq_tokio::tls::Listen::default();
	listen.generate = vec!["localhost".into()];
	listen.load().expect("generate identity")
}

/// One case and the identity its relays serve, built before the call.
struct Fixture<C> {
	case: C,
	tls: moq_tokio::tls::Serve,
}

/// Everything public to anyone.
fn public() -> auth::Auth {
	let mut config = auth::Config::default();
	config.public = vec![moq_auth::Prefix::all()];
	config
		.init("bench", &moq_tokio::tls::Connect::default(), false)
		.expect("auth init")
}

/// One relay on its own simulated host.
struct Relay {
	addr: SocketAddr,
	cluster: cluster::Cluster,
	/// Starts the relay's graceful drain.
	drain: shutdown::Trigger,
	/// Resolves once a drain ends and the relay stops listening.
	closed: Cell<Option<futures_channel::oneshot::Receiver<shutdown::Drained>>>,
}

impl Relay {
	/// Serve a relay on the host at `ip`, dialing each of `peers` as a cluster peer at its
	/// cost from its own listening socket. Its cache never expires idle groups, so no sweep
	/// runs in a call.
	async fn start(network: &Network, tls: &moq_tokio::tls::Serve, ip: IpAddr, peers: &[(&Relay, u64)]) -> Self {
		Self::serve(network, tls, ip, peers, public(), false).await
	}

	/// [`Self::start`], admitting by `auth` and carrying tunnels, flows, and pushes if `kixel`.
	async fn serve(
		network: &Network,
		tls: &moq_tokio::tls::Serve,
		ip: IpAddr,
		peers: &[(&Relay, u64)],
		auth: auth::Auth,
		kixel: bool,
	) -> Self {
		let addr = SocketAddr::new(ip, PORT);
		let mut config = cluster::Config::default();
		config.connect = peers
			.iter()
			.map(|(peer, cost)| cluster::Peer::new(format!("moqt://{}/", peer.addr)).with_cost(*cost))
			.collect();
		let mut cache = moq_relay::cache::Config::default();
		cache.duration = Some(Duration::MAX.into());
		cache.headroom = Some(moq_relay::Size::NONE);
		let mut options = cluster::Options::new(config).with_cache(cache.init().expect("cache"));
		options.kixel.enabled = kixel;
		let (cluster, driver) = cluster::Cluster::new(options).expect("cluster init");
		drop(kio::clock::sim::spawn(async move {
			if let Err(err) = driver.run().await {
				panic!("cluster driver failed: {err:#}");
			}
		}));

		// The drain waits on handshakes in flight as well as served sessions, as a relay's does.
		let (drain, observer) = shutdown::Observer::new(DRAIN_DEADLINE);
		let mut server = moq_tokio::server::Config::default();
		server.admission = observer.admission().clone();
		server.listen.bind = Some(moq_tokio::listen::Bind::Addr(addr));
		server.tls = Some(tls.clone());
		server.sim = Some(network.host(ip));
		server.link = moq_relay::links(&cluster, server.quic.resolve().receive_window);
		let mut listener = server.init().expect("init server").listen().await.expect("listen");
		let dialer = listener.dialer().expect("QUIC listener");

		let mut connect = moq_tokio::connect::Config::default();
		connect.tls.fingerprint = listener.certificates().fingerprints();
		let started = cluster
			.clone()
			.with_connect(connect, Default::default())
			.with_dialer(dialer)
			.start()
			.await
			.expect("cluster start");
		drop(kio::clock::sim::spawn(async move {
			if let Err(err) = started.run().await {
				panic!("cluster run failed: {err:#}");
			}
		}));

		let served = cluster.clone();
		let (stopped, closed) = futures_channel::oneshot::channel();
		drop(kio::clock::sim::spawn(async move {
			let accept = async {
				while let Ok(peer) = listener.accept_peer().await {
					let connection =
						moq_relay::accepted(peer, served.clone(), auth.clone()).with_shutdown(observer.clone());
					drop(kio::clock::sim::spawn(connection.run()));
				}
			};
			let drained =
				match futures_util::future::select(std::pin::pin!(accept), std::pin::pin!(observer.drained())).await {
					futures_util::future::Either::Left(((), _)) => return,
					futures_util::future::Either::Right((drained, _)) => drained,
				};
			listener.close().await;
			let _ = stopped.send(drained);
		}));

		Self {
			addr,
			cluster,
			drain,
			closed: Cell::new(Some(closed)),
		}
	}

	/// A client on the host at `ip`, which dials this relay at [`Self::url`].
	fn client(&self, network: &Network, ip: IpAddr, tls: &moq_tokio::tls::Serve) -> moq_tokio::Client {
		let mut config = moq_tokio::client::Config::default();
		config.connect.bind = Some(SocketAddr::new(ip, CLIENT_PORT));
		config.connect.tls.fingerprint = tls.certificates().fingerprints();
		config.sim = Some(moq_tokio::client::Sim::Host(network.host(ip)));
		config.init().expect("init client")
	}

	fn url(&self) -> url::Url {
		format!("moqt://{}/", self.addr).parse().unwrap()
	}
}

/// Set the path both ways between `a` and `b`: [`LATENCY`] each way, and from `a` to `b`
/// through `downlink` when set.
fn link(network: &Network, a: SocketAddr, b: SocketAddr, downlink: Option<Bottleneck>) {
	let mut link = Link::default();
	link.bottleneck = downlink;
	network.path(a, b, |path| *path = Path { latency: LATENCY, link });
	network.path(b, a, |path| {
		*path = Path {
			latency: LATENCY,
			link: Link::default(),
		}
	});
}

/// A bufferbloated access link: `bytes_per_second` with a queue holding `depth` of it, which
/// drops only once full.
fn bufferbloat(bytes_per_second: u64, depth: Duration) -> Bottleneck {
	let buffer = u32::try_from(bytes_per_second * depth.as_millis() as u64 / 1000).expect("queue size");
	Bottleneck::new(bytes_per_second, buffer, false)
}

/// Every group within `max` of the live edge.
fn live(max: Option<Duration>) -> Subscription {
	Subscription::default().with_ranges([Range::from(Start::Live { min: None, max })])
}

/// Every group of `track` from its latest on.
async fn from_latest(track: track::Consumer) -> track::Subscriber {
	let mut reader = track.subscribe(None).await.expect("subscribe");
	let latest = reader.largest().await.expect("the latest group");
	let from = Subscription::default().with_ranges([Range::from(Start::Time(latest.group))]);
	reader.update(from).expect("open");
	reader
}

/// A millisecond track that keeps every group.
fn timed(priority: i8) -> track::Info {
	track::Info::default()
		.with_timescale(Timescale::MILLI)
		.with_max_age(None)
		.with_priority(priority)
}

/// The broadcast at `path` once `origin`'s session has learned of it.
async fn request(origin: &origin::Producer, path: &str) -> moq_net::broadcast::Consumer {
	let available = origin.consume().follow(path, None).expect("follow").available().await;
	available.expect("available").expect("the broadcast resolves")
}

/// The payload of frame `frame` of group `group`, which a reader checks byte for byte.
fn payload(group: u64, frame: usize, size: usize) -> Vec<u8> {
	vec![(group as u8) ^ (frame as u8); size]
}

/// Write group `group` of `frames` frames of `size` bytes, `spacing` apart, the first at
/// `group_start` milliseconds.
async fn write_group(
	track: &track::Producer,
	group: u64,
	group_start: u64,
	frames: usize,
	spacing: Duration,
	size: usize,
) {
	let at = |frame: usize| Timestamp::from_millis(group_start + frame as u64 * spacing.as_millis() as u64).unwrap();
	let mut producer = track
		.append_group(Frame::new(at(0), payload(group, 0, size)))
		.expect("append group");
	for frame in 1..frames {
		kio::clock::sleep(spacing).await;
		producer
			.write_frame(Frame::new(at(frame), payload(group, frame, size)))
			.expect("write frame");
	}
	producer.finish().expect("finish group");
}

/// What a reader saw of one track.
#[derive(Default)]
struct Read {
	/// Each group read whole, by sequence, with when its last frame arrived.
	whole: BTreeMap<u64, Instant>,
	/// Groups that ended in an error before their last frame, by sequence.
	evicted: BTreeSet<u64>,
	/// The track's [`track::Subscriber::floor`] once it first delivered a group.
	floor: Option<u64>,
}

impl Read {
	/// Groups `0..groups` neither read whole nor evicted.
	fn skipped(&self, groups: u64) -> u64 {
		(0..groups)
			.filter(|sequence| !self.whole.contains_key(sequence) && !self.evicted.contains(sequence))
			.count() as u64
	}
}

/// Read every group of `track` until it ends, checking each frame byte for byte: groups start
/// every `interval` and hold `frames` frames of `size` bytes.
async fn read_track(mut track: track::Subscriber, interval: Duration, frames: usize, size: usize) -> Read {
	let read = RefCell::new(Read::default());
	let mut groups = FuturesUnordered::new();
	let mut ended = false;
	loop {
		tokio::select! {
			biased;
			Some(()) = groups.next(), if !groups.is_empty() => {}
			group = track.recv_group(), if !ended => match group {
				Ok(Some(group)) => {
					let floor = read.borrow().floor.or(track.floor());
					read.borrow_mut().floor = floor;
					groups.push(read_group(group, &read, interval, frames, size));
				}
				// A track torn down rather than finished ends its reads as well.
				Ok(None) | Err(_) => ended = true,
			},
			else => break,
		}
	}
	drop(groups);
	read.into_inner()
}

async fn read_group(
	mut group: moq_net::group::Consumer,
	read: &RefCell<Read>,
	interval: Duration,
	frames: usize,
	size: usize,
) {
	let sequence = group.start / interval.as_millis() as u64;
	for frame in 0..frames {
		match group.read_frame().await {
			Ok(Some(received)) => {
				assert_eq!(received.payload.len(), size, "group {sequence} frame {frame} cut short");
				assert!(
					received
						.payload
						.iter()
						.all(|&byte| byte == payload(sequence, frame, 1)[0]),
					"group {sequence} frame {frame} corrupted"
				);
			}
			Ok(None) => panic!("group {sequence} ended after {frame} of {frames} frames"),
			Err(_) => {
				read.borrow_mut().evicted.insert(sequence);
				return;
			}
		}
	}
	// A track delivers each group once, across routes too.
	read.borrow_mut().whole.insert(sequence, kio::clock::now());
}

/// The seed every case runs: `KIO_SIM_SEED`, or the first of the shared defaults. Paths here
/// impair only by queueing, never by drawing loss or jitter, so another seed replays nearly
/// the same run at twice the cost.
fn seed() -> u64 {
	seeds()[0]
}

/// Bound a scenario by [`TIMEOUT`], naming it when it stalls.
async fn within<T>(scenario: &str, future: impl Future<Output = T>) -> T {
	kio::clock::timeout(TIMEOUT, future)
		.await
		.unwrap_or_else(|_| panic!("{scenario} stalled"))
}

mod isolation {
	//! Fast and bufferbloated slow viewers of one publisher through one relay.

	use super::*;

	/// The video's groups: a 500 ms GOP of 15 frames at 30 fps, about 720 kbps.
	const GOP: Duration = Duration::from_millis(500);
	const VIDEO_FRAMES: usize = 15;
	const VIDEO_SPACING: Duration = Duration::from_millis(33);
	const VIDEO_FRAME: usize = 3_000;
	/// The audio's groups: one 160-byte frame every 20 ms, about 64 kbps.
	const AUDIO_INTERVAL: Duration = Duration::from_millis(20);
	const AUDIO_FRAME: usize = 160;
	/// How long the publisher writes.
	const DURATION: Duration = Duration::from_secs(3);
	/// The stream's rate in bytes a second.
	const RATE: u64 = (VIDEO_FRAMES * VIDEO_FRAME) as u64 * 2 + AUDIO_FRAME as u64 * 50;

	/// How stale a superseded group may get before a viewer gives up on it.
	const MAX_LATENCY: Duration = Duration::from_millis(500);

	#[derive(Clone, Copy)]
	struct Case {
		seed: u64,
		viewers: usize,
		slow_percent: usize,
	}

	impl fmt::Display for Case {
		fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
			write!(f, "{}viewers-{}slow-seed{}", self.viewers, self.slow_percent, self.seed)
		}
	}

	fn cases() -> Vec<Case> {
		let seed = seed();
		[8, 32, 64]
			.into_iter()
			.flat_map(|viewers| {
				[0, 25, 50].map(|slow_percent| Case {
					seed,
					viewers,
					slow_percent,
				})
			})
			.collect()
	}

	fn setup(case: Case) -> Fixture<Case> {
		Fixture { case, tls: identity() }
	}

	/// Fast viewers get 4x the stream's rate behind a 50 ms queue; slow ones half of it behind
	/// a 2 s queue, so their queue fills and drops rather than losing packets at random.
	///
	/// Records fast viewers' group delivery as `delivery_*`, slow viewers' groups skipped and
	/// evicted, and `slow_delivered_groups`.
	#[swole::bench(args = cases(), setup = setup)]
	fn slow_viewer_isolation(Fixture { case, tls }: Fixture<Case>) -> cluster::Cluster {
		static SLOW_DELIVERED: Counter = Counter::new("slow_delivered_groups");
		run(case.seed, async move |udp| {
			let network = Network::from_udp(udp);
			let relay = Relay::start(&network, &tls, relay_ip(1), &[]).await;
			let outcomes = within("slow_viewer_isolation", scenario(&network, &tls, &relay, case)).await;
			SLOW_DELIVERED.add(outcomes.1);
			(outcomes.0, relay.cluster)
		})
	}

	async fn scenario(network: &Network, tls: &moq_tokio::tls::Serve, relay: &Relay, case: Case) -> (Outcomes, u64) {
		let publisher_ip = client_ip(0);
		link(network, relay.addr, SocketAddr::new(publisher_ip, CLIENT_PORT), None);
		let slow = case.viewers * case.slow_percent / 100;
		for viewer in 0..case.viewers {
			let downlink = match viewer < slow {
				true => bufferbloat(RATE / 2, Duration::from_secs(2)),
				false => bufferbloat(RATE * 4, Duration::from_millis(50)),
			};
			link(
				network,
				relay.addr,
				SocketAddr::new(client_ip(viewer + 1), CLIENT_PORT),
				Some(downlink),
			);
		}

		let origin = moq_tokio::origin::spawn();
		let broadcast = origin.route("live", Default::default()).expect("route");
		let video = broadcast.broadcast().create_track("video", timed(0)).expect("track");
		let audio = broadcast.broadcast().create_track("audio", timed(1)).expect("track");
		broadcast.announce().expect("announce");
		let _publisher = relay
			.client(network, publisher_ip, tls)
			.with_publisher(&origin)
			.connect(relay.url());

		// Every viewer subscribes before the first group, so each must read the whole stream.
		let published = Cell::new(None::<Instant>);
		let (subscribed, mut ready) = futures_channel::mpsc::unbounded();
		let viewers = (0..case.viewers).map(|viewer| {
			let subscribed = &subscribed;
			let client = relay.client(network, client_ip(viewer + 1), tls);
			async move {
				let remote = moq_tokio::origin::spawn();
				let _session = client.with_subscriber(remote.clone()).connect(relay.url());
				let broadcast = request(&remote, "live").await;
				let subscribe = |name| broadcast.track(name).unwrap().subscribe(live(Some(MAX_LATENCY)));
				let (video, audio) = futures_util::future::join(subscribe("video"), subscribe("audio")).await;
				let (video, audio) = (video.expect("subscribe"), audio.expect("subscribe"));
				subscribed.unbounded_send(()).unwrap();
				futures_util::future::join(
					read_track(video, GOP, VIDEO_FRAMES, VIDEO_FRAME),
					read_track(audio, AUDIO_INTERVAL, 1, AUDIO_FRAME),
				)
				.await
			}
		});
		let publish = async {
			for _ in 0..case.viewers {
				ready.next().await.expect("a viewer subscribed");
			}
			let start = kio::clock::now();
			published.set(Some(start));
			let video = async {
				for group in 0..(DURATION.as_millis() / GOP.as_millis()) as u64 {
					let at = group * GOP.as_millis() as u64;
					write_group(&video, group, at, VIDEO_FRAMES, VIDEO_SPACING, VIDEO_FRAME).await;
					kio::clock::sleep_until(start.saturating_add(GOP * (group as u32 + 1))).await;
				}
			};
			let audio = async {
				for group in 0..(DURATION.as_millis() / AUDIO_INTERVAL.as_millis()) as u64 {
					let at = group * AUDIO_INTERVAL.as_millis() as u64;
					write_group(&audio, group, at, 1, Duration::ZERO, AUDIO_FRAME).await;
					kio::clock::sleep_until(start.saturating_add(AUDIO_INTERVAL * (group as u32 + 1))).await;
				}
			};
			futures_util::future::join(video, audio).await;
		};
		let (reads, ()) = futures_util::future::join(futures_util::future::join_all(viewers), async {
			publish.await;
			let _video = video.clone().finish().expect("finish");
			let _audio = audio.clone().finish().expect("finish");
		})
		.await;

		let start = published.get().expect("published");
		let video_groups = DURATION.as_millis() as u64 / GOP.as_millis() as u64;
		let audio_groups = DURATION.as_millis() as u64 / AUDIO_INTERVAL.as_millis() as u64;
		let mut outcomes = Outcomes::default();
		let mut slow_delivered = 0;
		for (viewer, (video, audio)) in reads.into_iter().enumerate() {
			let tracks = [
				(video, video_groups, GOP, VIDEO_SPACING * (VIDEO_FRAMES as u32 - 1)),
				(audio, audio_groups, AUDIO_INTERVAL, Duration::ZERO),
			];
			for (read, groups, interval, last_frame) in tracks {
				if viewer < slow {
					slow_delivered += read.whole.len() as u64;
					outcomes.evicted += read.evicted.len() as u64;
					outcomes.skipped += read.skipped(groups);
					continue;
				}
				assert_eq!(
					read.whole.keys().copied().collect::<Vec<_>>(),
					(0..groups).collect::<Vec<_>>(),
					"fast viewer {viewer} missed groups beside {slow} slow ones"
				);
				for (sequence, arrived) in read.whole {
					let published = start.saturating_add(interval * sequence as u32 + last_frame);
					outcomes.delivery.push(arrived - published);
				}
			}
		}
		(outcomes, slow_delivered)
	}
}

mod failover {
	//! An edge -> core -> edge cluster with a second core to fail over to.

	use super::*;

	/// Each subscription's groups: one 200-byte frame every 500 ms.
	const INTERVAL: Duration = Duration::from_millis(500);
	const FRAME: usize = 200;
	/// Subscriptions per broadcast.
	const TRACKS: usize = 10;
	/// How long after every subscription reads its first group the primary core leaves the path.
	const CUT: Duration = Duration::from_secs(1);
	/// Groups published after the primary core is gone that every subscription reads before
	/// the run ends.
	const RESUMED: u64 = 4;
	/// What each edge charges to pull through the backup core, past any route through the
	/// primary, whose links cost 1.
	const BACKUP: u64 = 100;
	/// Each core link's media direction, ingest to core and core to viewer's edge, drains at
	/// 1 MB/s behind a 250 ms queue, so the backup's catch-up burst can overflow it.
	const CORE_RATE: u64 = 1_000_000;
	const CORE_QUEUE: Duration = Duration::from_millis(250);

	#[derive(Clone, Copy)]
	enum Cut {
		/// The link between the primary core and the viewer's edge drops every datagram.
		Abrupt,
		/// The primary core drains with a `GOAWAY`, then its links drop every datagram.
		Goaway,
	}

	#[derive(Clone, Copy)]
	struct Case {
		seed: u64,
		subscriptions: usize,
		cut: Cut,
	}

	impl fmt::Display for Case {
		fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
			let cut = match self.cut {
				Cut::Abrupt => "abrupt",
				Cut::Goaway => "goaway",
			};
			write!(f, "{}subs-{cut}-seed{}", self.subscriptions, self.seed)
		}
	}

	fn cases() -> Vec<Case> {
		let seed = seed();
		[10, 100, 500]
			.into_iter()
			.flat_map(|subscriptions| {
				[Cut::Abrupt, Cut::Goaway].map(|cut| Case {
					seed,
					subscriptions,
					cut,
				})
			})
			.collect()
	}

	fn setup(case: Case) -> Fixture<Case> {
		Fixture { case, tls: identity() }
	}

	/// The publisher's edge and the viewer's edge each dial a primary core and a costlier
	/// backup. Once every subscription reads its first group through the primary, it leaves
	/// the path, and every broadcast must move to the backup.
	///
	/// Records `failover_gap_ms`, the longest any subscription went without a group past its
	/// interval, groups lost across the gap as `skipped_groups`, and as `retransmit_bytes` the
	/// STREAM payload bytes any endpoint sent again from the cut until every track ended,
	/// whether QUIC declared them lost or a probe timeout resent them into the dead path.
	#[swole::bench(args = cases(), setup = setup)]
	fn cluster_failover(Fixture { case, tls }: Fixture<Case>) -> Vec<cluster::Cluster> {
		static RETRANSMIT: Counter = Counter::new("retransmit_bytes");
		run(case.seed, async move |udp| {
			let network = Network::from_udp(udp);
			let primary = Relay::start(&network, &tls, relay_ip(2), &[]).await;
			let backup = Relay::start(&network, &tls, relay_ip(3), &[]).await;
			let cores = [(&primary, 1), (&backup, BACKUP)];
			let ingest = Relay::start(&network, &tls, relay_ip(1), &cores).await;
			let egress = Relay::start(&network, &tls, relay_ip(4), &cores).await;
			for core in [&primary, &backup] {
				link(
					&network,
					ingest.addr,
					core.addr,
					Some(bufferbloat(CORE_RATE, CORE_QUEUE)),
				);
				link(
					&network,
					core.addr,
					egress.addr,
					Some(bufferbloat(CORE_RATE, CORE_QUEUE)),
				);
			}
			let relays = [&ingest, &primary, &egress];
			let (outcomes, retransmitted) = within("cluster_failover", scenario(&network, &tls, relays, case)).await;
			RETRANSMIT.add(retransmitted);
			(
				outcomes,
				[&ingest, &primary, &backup, &egress]
					.map(|relay| relay.cluster.clone())
					.to_vec(),
			)
		})
	}

	/// Wait until every one of `paths` is available on `origin` at a route cost `ready` accepts.
	async fn routed(origin: &origin::Producer, paths: &[String], ready: impl Fn(u64) -> bool) {
		let mut routes = origin.consume().routes();
		let mut costs = BTreeMap::new();
		while !paths
			.iter()
			.all(|path| costs.get(path).is_some_and(|cost| ready(*cost)))
		{
			let event = routes.next().await.expect("origin closed");
			let path = event.announce.prefix.as_str().to_string();
			match event.announce.route.available() {
				true => costs.insert(path, event.announce.route.cost().value()),
				false => costs.remove(&path),
			};
		}
	}

	async fn scenario(
		network: &Network,
		tls: &moq_tokio::tls::Serve,
		relays: [&Relay; 3],
		case: Case,
	) -> (Outcomes, u64) {
		let [ingest, primary, egress] = relays;
		let (publisher_ip, viewer_ip) = (client_ip(0), client_ip(1));
		link(network, ingest.addr, SocketAddr::new(publisher_ip, CLIENT_PORT), None);
		link(network, egress.addr, SocketAddr::new(viewer_ip, CLIENT_PORT), None);

		let paths: Vec<_> = (0..case.subscriptions.div_ceil(TRACKS))
			.map(|b| format!("live{b}"))
			.collect();
		let origin = moq_tokio::origin::spawn();
		let mut tracks = Vec::new();
		let mut routes = Vec::new();
		for (b, path) in paths.iter().enumerate() {
			let route = origin.route(path.as_str(), Default::default()).expect("route");
			for t in 0..TRACKS.min(case.subscriptions - b * TRACKS) {
				tracks.push(
					route
						.broadcast()
						.create_track(format!("t{t}"), timed(0))
						.expect("track"),
				);
			}
			route.announce().expect("announce");
			routes.push(route);
		}
		let _publisher = ingest
			.client(network, publisher_ip, tls)
			.with_publisher(&origin)
			.connect(ingest.url());
		// Every broadcast reaches the viewer's edge through the primary before anyone reads it.
		routed(&egress.cluster.origin, &paths, |cost| cost < BACKUP).await;

		let remote = moq_tokio::origin::spawn();
		let _viewer = egress
			.client(network, viewer_ip, tls)
			.with_subscriber(remote.clone())
			.connect(egress.url());

		// Once every subscription reads its first group, the primary leaves the path. The
		// publisher writes until every subscription has read `RESUMED` groups published after
		// it is gone, then finishes every track.
		let next_group = Cell::new(0u64);
		let gone_group = Cell::new(None::<u64>);
		let cut_at = Cell::new(None::<Instant>);
		let retransmitted_before = Cell::new(0);
		let resumed = Cell::new(0usize);
		let (first, mut firsts) = futures_channel::mpsc::unbounded();
		let write = async {
			let start = kio::clock::now();
			let mut group = 0u64;
			while resumed.get() < case.subscriptions {
				let at = group * INTERVAL.as_millis() as u64;
				for track in &tracks {
					write_group(track, group, at, 1, Duration::ZERO, FRAME).await;
				}
				group += 1;
				next_group.set(group);
				kio::clock::sleep_until(start.saturating_add(INTERVAL * group as u32)).await;
			}
			for track in tracks.iter().cloned() {
				let _finished = track.finish().expect("finish");
			}
			group
		};
		let cut = async {
			for _ in 0..case.subscriptions {
				firsts.next().await.expect("a subscription's first group");
			}
			kio::clock::sleep(CUT).await;
			cut_at.set(Some(kio::clock::now()));
			retransmitted_before.set(kuic::sim::retransmitted_stream_bytes());
			let mut gone = vec![egress.addr];
			if let Cut::Goaway = case.cut {
				primary.drain.start();
				// Every broadcast moves to the backup before the drain's deadline closes the
				// primary's sessions; `closed` fires only once those have left, so it can't bound it.
				let mut closed = primary.closed.take().expect("serving");
				let deadline = std::pin::pin!(kio::clock::sleep(DRAIN_DEADLINE));
				let ended = futures_util::future::select(&mut closed, deadline);
				let moved = std::pin::pin!(routed(&egress.cluster.origin, &paths, |cost| cost >= BACKUP));
				match futures_util::future::select(moved, ended).await {
					futures_util::future::Either::Left(((), ended)) => {
						drop(ended);
						let _drained = closed.await.expect("drained");
					}
					futures_util::future::Either::Right(_) => panic!("the drain ended before every broadcast moved"),
				}
				// Drained, so nothing may reach it from here on.
				gone.push(ingest.addr);
			}
			for peer in gone {
				network.path(primary.addr, peer, |path| path.link.loss = 1.0);
				network.path(peer, primary.addr, |path| path.link.loss = 1.0);
			}
			gone_group.set(Some(next_group.get()));
		};
		let read = (0..case.subscriptions).map(|index| {
			let (remote, gone_group, first, resumed) = (&remote, &gone_group, &first, &resumed);
			async move {
				let broadcast = request(remote, &format!("live{}", index / TRACKS)).await;
				let mut track = from_latest(broadcast.track(&format!("t{}", index % TRACKS)).unwrap()).await;
				// When each group first arrived whole.
				let mut arrivals = BTreeMap::new();
				let mut after_cut = 0;
				while let Ok(Some(mut group)) = track.recv_group().await {
					let sequence = group.start / INTERVAL.as_millis() as u64;
					// A group the cut tore down is counted missing below.
					let Ok(Some(frame)) = group.read_frame().await else {
						continue;
					};
					assert_eq!(frame.payload, payload(sequence, 0, FRAME), "group {sequence} corrupted");
					arrivals.insert(sequence, kio::clock::now());
					if arrivals.len() == 1 {
						first.unbounded_send(()).expect("cutting");
					}
					if gone_group.get().is_some_and(|gone| sequence >= gone) {
						after_cut += 1;
						if after_cut == RESUMED {
							resumed.set(resumed.get() + 1);
						}
					}
				}
				assert!(after_cut >= RESUMED, "subscription {index} never resumed");
				arrivals
			}
		});
		let (reads, groups, ()) = futures_util::future::join3(futures_util::future::join_all(read), write, cut).await;
		// Every broadcast moved to the backup.
		routed(&egress.cluster.origin, &paths, |cost| cost >= BACKUP).await;
		let retransmitted = kuic::sim::retransmitted_stream_bytes() - retransmitted_before.get();

		let cut = cut_at.get().expect("cut");
		let mut outcomes = Outcomes::default();
		for (index, arrivals) in reads.into_iter().enumerate() {
			let mut times: Vec<_> = arrivals.values().copied().collect();
			times.sort();
			let gap = times.windows(2).map(|pair| pair[1] - pair[0]).max().unwrap_or_default();
			outcomes.failover_gap = outcomes.failover_gap.max(gap.saturating_sub(INTERVAL));
			// From the first group delivered after the cut, every later one arrives.
			let (from, _) = arrivals
				.iter()
				.filter(|(_, at)| **at > cut)
				.min_by_key(|(_, at)| **at)
				.expect("a group after the cut");
			let missing: Vec<_> = (*from..groups)
				.filter(|sequence| !arrivals.contains_key(sequence))
				.collect();
			assert!(
				missing.is_empty(),
				"subscription {index} broke after resuming: {missing:?}"
			);
			let first = *arrivals.keys().next().expect("a group");
			outcomes.skipped += (groups - first) - arrivals.len() as u64;
		}
		drop(routes);
		(outcomes, retransmitted)
	}
}

mod priority {
	//! Bulk video beside high-priority control and telemetry over one bufferbloated link.

	use super::*;

	/// The video's groups: a 1 s GOP of 30 frames of 8 KB, about 2 Mbps.
	const GOP: Duration = Duration::from_secs(1);
	const VIDEO_FRAMES: usize = 30;
	const VIDEO_SPACING: Duration = Duration::from_millis(33);
	const VIDEO_FRAME: usize = 8_000;
	const VIDEO_RATE: u64 = (VIDEO_FRAMES * VIDEO_FRAME) as u64;
	/// Each control group and telemetry datagram.
	const CONTROL_FRAME: usize = 64;
	/// How long the publisher writes.
	const DURATION: Duration = Duration::from_secs(5);
	/// When the viewer's link goes dark, and for how long.
	const OUTAGE: (Duration, Duration) = (Duration::from_secs(2), Duration::from_secs(1));
	/// How stale a superseded video group may get before the viewer gives up on it.
	const MAX_LATENCY: Duration = Duration::from_millis(500);
	/// A wait between control groups past this counts as a stall, for its time past the
	/// control interval.
	const STALL: Duration = Duration::from_millis(100);

	#[derive(Clone, Copy)]
	enum Headroom {
		/// The link carries 90% of the video's rate.
		Tight,
		/// The link carries 150% of it.
		Moderate,
	}

	#[derive(Clone, Copy)]
	struct Case {
		seed: u64,
		headroom: Headroom,
		control_hz: u64,
	}

	impl fmt::Display for Case {
		fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
			let headroom = match self.headroom {
				Headroom::Tight => "tight",
				Headroom::Moderate => "moderate",
			};
			write!(f, "{headroom}-{}hz-seed{}", self.control_hz, self.seed)
		}
	}

	fn cases() -> Vec<Case> {
		let seed = seed();
		[Headroom::Tight, Headroom::Moderate]
			.into_iter()
			.flat_map(|headroom| {
				[20, 100].map(|control_hz| Case {
					seed,
					headroom,
					control_hz,
				})
			})
			.collect()
	}

	fn setup(case: Case) -> Fixture<Case> {
		Fixture { case, tls: identity() }
	}

	/// The viewer's link queues a second of its rate before dropping, and drops everything
	/// during the outage. Records control group delivery as `delivery_*`, each wait between
	/// control groups past [`STALL`] as `stall_ms` (its time past the control interval), video
	/// groups skipped and evicted, and telemetry datagrams sent but never received as
	/// `datagrams_lost`.
	#[swole::bench(args = cases(), setup = setup)]
	fn mixed_priority(Fixture { case, tls }: Fixture<Case>) -> cluster::Cluster {
		static DATAGRAMS_LOST: Counter = Counter::new("datagrams_lost");
		run(case.seed, async move |udp| {
			let network = Network::from_udp(udp);
			let relay = Relay::start(&network, &tls, relay_ip(1), &[]).await;
			let (outcomes, lost) = within("mixed_priority", scenario(&network, &tls, &relay, case)).await;
			DATAGRAMS_LOST.add(lost);
			(outcomes, relay.cluster)
		})
	}

	async fn scenario(network: &Network, tls: &moq_tokio::tls::Serve, relay: &Relay, case: Case) -> (Outcomes, u64) {
		let (publisher_ip, viewer_ip) = (client_ip(0), client_ip(1));
		let viewer = SocketAddr::new(viewer_ip, CLIENT_PORT);
		link(network, relay.addr, SocketAddr::new(publisher_ip, CLIENT_PORT), None);
		let rate = match case.headroom {
			Headroom::Tight => VIDEO_RATE * 9 / 10,
			Headroom::Moderate => VIDEO_RATE * 3 / 2,
		};
		link(
			network,
			relay.addr,
			viewer,
			Some(bufferbloat(rate, Duration::from_secs(1))),
		);

		let interval = Duration::from_secs(1) / case.control_hz as u32;
		let origin = moq_tokio::origin::spawn();
		let broadcast = origin.route("live", Default::default()).expect("route");
		let video = broadcast.broadcast().create_track("video", timed(0)).expect("track");
		let control = broadcast
			.broadcast()
			.create_track("control", timed(100))
			.expect("track");
		let mut telemetry = broadcast
			.broadcast()
			.create_datagrams(
				"telemetry",
				moq_net::datagram::Info::default()
					.with_timescale(Timescale::MILLI)
					.with_priority(100),
			)
			.expect("datagrams");
		broadcast.announce().expect("announce");
		let _publisher = relay
			.client(network, publisher_ip, tls)
			.with_publisher(&origin)
			.connect(relay.url());

		let remote = moq_tokio::origin::spawn();
		let _viewer = relay
			.client(network, viewer_ip, tls)
			.with_subscriber(remote.clone())
			.connect(relay.url());
		let watched = request(&remote, "live").await;
		let subscribe = |name, max| watched.track(name).unwrap().subscribe(live(max));
		let (video_reader, control_reader) =
			futures_util::future::join(subscribe("video", Some(MAX_LATENCY)), subscribe("control", None)).await;
		let (video_reader, control_reader) = (video_reader.expect("subscribe"), control_reader.expect("subscribe"));
		let mut datagrams = watched.datagrams("telemetry").expect("datagrams");
		// Answered once the publisher reads the subscription, so every datagram it sends next
		// is owed to the viewer.
		datagrams.info().await.expect("datagrams subscribe");

		let start = kio::clock::now();
		let datagrams_received = Cell::new(0u64);
		let publish = async {
			let video = async {
				for group in 0..DURATION.as_secs() / GOP.as_secs() {
					let at = group * GOP.as_millis() as u64;
					write_group(&video, group, at, VIDEO_FRAMES, VIDEO_SPACING, VIDEO_FRAME).await;
					kio::clock::sleep_until(start.saturating_add(GOP * (group as u32 + 1))).await;
				}
				let _video = video.clone().finish().expect("finish");
			};
			let control = async {
				for group in 0..case.control_hz * DURATION.as_secs() {
					let at = group * interval.as_millis() as u64;
					write_group(&control, group, at, 1, Duration::ZERO, CONTROL_FRAME).await;
					telemetry
						.write(moq_net::datagram::Datagram::new(
							Timestamp::from_millis(at).unwrap(),
							payload(group, 0, CONTROL_FRAME),
						))
						.expect("write datagram");
					kio::clock::sleep_until(start.saturating_add(interval * (group as u32 + 1))).await;
				}
				let _control = control.clone().finish().expect("finish");
			};
			let outage = async {
				kio::clock::sleep_until(start.saturating_add(OUTAGE.0)).await;
				let set = |loss| {
					network.path(relay.addr, viewer, |path| path.link.loss = loss);
					network.path(viewer, relay.addr, |path| path.link.loss = loss);
				};
				set(1.0);
				kio::clock::sleep(OUTAGE.1).await;
				set(0.0);
			};
			futures_util::future::join3(video, control, outage).await;
		};
		let receive = async {
			while let Ok(Some(_)) = datagrams.recv().await {
				datagrams_received.set(datagrams_received.get() + 1);
			}
		};
		let reads = async {
			futures_util::future::join(
				read_track(video_reader, GOP, VIDEO_FRAMES, VIDEO_FRAME),
				read_track(control_reader, interval, 1, CONTROL_FRAME),
			)
			.await
		};
		// Datagrams never end on their own: stop reading them a round trip after both tracks
		// end, so the last ones still in flight land.
		let ((), (video, control)) = futures_util::future::join(publish, async {
			let mut receive = std::pin::pin!(receive);
			let reads = match futures_util::future::select(std::pin::pin!(reads), receive.as_mut()).await {
				futures_util::future::Either::Left((reads, _)) => reads,
				futures_util::future::Either::Right(_) => panic!("the telemetry ended before the tracks"),
			};
			let settle = std::pin::pin!(kio::clock::sleep(LATENCY * 4));
			if let futures_util::future::Either::Left(_) = futures_util::future::select(receive, settle).await {
				panic!("the telemetry ended before the tracks");
			}
			reads
		})
		.await;

		let control_groups = case.control_hz * DURATION.as_secs();
		assert_eq!(
			control.whole.keys().copied().collect::<Vec<_>>(),
			(0..control_groups).collect::<Vec<_>>(),
			"control groups went missing"
		);
		let mut outcomes = Outcomes::default();
		for (sequence, arrived) in &control.whole {
			outcomes
				.delivery
				.push(*arrived - start.saturating_add(interval * *sequence as u32));
		}
		// A stall is a wait between arrivals, in whatever order the groups landed.
		let mut arrivals: Vec<_> = control.whole.values().copied().collect();
		arrivals.sort();
		let mut previous = start;
		for arrived in arrivals {
			let wait = arrived - previous;
			if wait > STALL {
				outcomes.stall += wait - interval;
			}
			previous = arrived;
		}
		let video_groups = DURATION.as_secs() / GOP.as_secs();
		outcomes.evicted = video.evicted.len() as u64;
		outcomes.skipped = video.skipped(video_groups);
		(outcomes, control_groups.saturating_sub(datagrams_received.get()))
	}
}

mod ramp {
	//! Viewers of every broadcast joining across one relay all at once.

	use super::*;

	/// Each track's groups: one 1000-byte frame every 200 ms.
	const INTERVAL: Duration = Duration::from_millis(200);
	const FRAME: usize = 1_000;
	/// How long the publisher writes before the viewers join, and after.
	const WARMUP: Duration = Duration::from_millis(500);
	const RAMP: Duration = Duration::from_secs(1);
	const STEADY: Duration = Duration::from_secs(1);
	/// How stale a superseded group may get before a viewer gives up on it.
	const MAX_LATENCY: Duration = Duration::from_millis(500);

	#[derive(Clone, Copy)]
	struct Case {
		seed: u64,
		broadcasts: usize,
		subscriptions: usize,
	}

	impl fmt::Display for Case {
		fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
			write!(
				f,
				"{}broadcasts-{}subs-seed{}",
				self.broadcasts, self.subscriptions, self.seed
			)
		}
	}

	/// Each axis swept around 50 broadcasts of 20 subscriptions, which both share.
	fn cases() -> Vec<Case> {
		let seed = seed();
		[(10, 20), (50, 20), (100, 20), (50, 4), (50, 40)]
			.map(|(broadcasts, subscriptions)| Case {
				seed,
				broadcasts,
				subscriptions,
			})
			.to_vec()
	}

	fn setup(case: Case) -> Fixture<Case> {
		Fixture { case, tls: identity() }
	}

	/// One publisher writes `broadcasts` broadcasts of `subscriptions` tracks; a viewer per
	/// broadcast joins all of its tracks at once over a link with twice their rate behind a
	/// 250 ms queue. A subscription owes each group from its live floor on; it records those
	/// lost within [`RAMP`] of its request as `skipped_groups`, and fails on any lost after.
	#[swole::bench(args = cases(), setup = setup)]
	fn join_ramp(Fixture { case, tls }: Fixture<Case>) -> cluster::Cluster {
		run(case.seed, async move |udp| {
			let network = Network::from_udp(udp);
			let relay = Relay::start(&network, &tls, relay_ip(1), &[]).await;
			let outcomes = within("join_ramp", scenario(&network, &tls, &relay, case)).await;
			(outcomes, relay.cluster)
		})
	}

	async fn scenario(network: &Network, tls: &moq_tokio::tls::Serve, relay: &Relay, case: Case) -> Outcomes {
		let publisher_ip = client_ip(0);
		link(network, relay.addr, SocketAddr::new(publisher_ip, CLIENT_PORT), None);
		let rate = (case.subscriptions * FRAME) as u64 * 5;
		for viewer in 0..case.broadcasts {
			let addr = SocketAddr::new(client_ip(viewer + 1), CLIENT_PORT);
			link(
				network,
				relay.addr,
				addr,
				Some(bufferbloat(rate * 2, Duration::from_millis(250))),
			);
		}

		let origin = moq_tokio::origin::spawn();
		let mut tracks = Vec::new();
		let mut routes = Vec::new();
		for b in 0..case.broadcasts {
			let route = origin
				.route(format!("live{b}").as_str(), Default::default())
				.expect("route");
			for t in 0..case.subscriptions {
				tracks.push(
					route
						.broadcast()
						.create_track(format!("t{t}"), timed(0))
						.expect("track"),
				);
			}
			route.announce().expect("announce");
			routes.push(route);
		}
		let _publisher = relay
			.client(network, publisher_ip, tls)
			.with_publisher(&origin)
			.connect(relay.url());

		let start = kio::clock::now();
		let groups = ((WARMUP + RAMP + STEADY).as_millis() / INTERVAL.as_millis()) as u64;
		let write = async {
			for group in 0..groups {
				let at = group * INTERVAL.as_millis() as u64;
				for track in &tracks {
					write_group(track, group, at, 1, Duration::ZERO, FRAME).await;
				}
				kio::clock::sleep_until(start.saturating_add(INTERVAL * (group as u32 + 1))).await;
			}
			for track in tracks.iter().cloned() {
				let _finished = track.finish().expect("finish");
			}
		};
		let viewers = (0..case.broadcasts).map(|viewer| {
			let client = relay.client(network, client_ip(viewer + 1), tls);
			async move {
				kio::clock::sleep_until(start.saturating_add(WARMUP)).await;
				let remote = moq_tokio::origin::spawn();
				let _session = client.with_subscriber(remote.clone()).connect(relay.url());
				let broadcast = request(&remote, &format!("live{viewer}")).await;
				let reads = (0..case.subscriptions).map(|t| {
					let track = broadcast.track(&format!("t{t}")).unwrap();
					async move {
						let requested = kio::clock::now();
						let subscriber = track.subscribe(live(Some(MAX_LATENCY))).await.expect("subscribe");
						(requested, read_track(subscriber, INTERVAL, 1, FRAME).await)
					}
				});
				futures_util::future::join_all(reads).await
			}
		});
		let (reads, ()) = futures_util::future::join(futures_util::future::join_all(viewers), write).await;

		let mut outcomes = Outcomes::default();
		let mut steady = 0;
		for (requested, read) in reads.into_iter().flatten() {
			outcomes.evicted += read.evicted.len() as u64;
			// The live floor the join resolved to, or with no group read, the first group
			// published once it was requested.
			let floor = match read.floor {
				Some(floor) => floor / INTERVAL.as_millis() as u64,
				None => (0..groups)
					.find(|group| start.saturating_add(INTERVAL * *group as u32) >= requested)
					.unwrap_or(groups),
			};
			for group in floor..groups {
				let published = start.saturating_add(INTERVAL * group as u32);
				match read.whole.get(&group) {
					Some(arrived) => outcomes.delivery.push(*arrived - published),
					None if published.saturating_duration_since(requested) < RAMP => outcomes.skipped += 1,
					None => steady += 1,
				}
			}
		}
		assert_eq!(steady, 0, "groups lost once the join settled");
		drop(routes);
		outcomes
	}
}

mod listed {
	//! One subscription listing many ranges beside a viewer following the live edge.

	use super::*;

	/// The track's groups: one 100-byte frame every 10 ms.
	const INTERVAL: Duration = Duration::from_millis(10);
	const FRAME: usize = 100;
	/// Groups published once the ranges are asked for, on a track still live.
	const LIVE: u64 = 50;

	/// What each range asks for.
	#[derive(Clone, Copy, PartialEq)]
	enum Ask {
		/// One group from before the relay's copy starts, on a live track.
		History,
		/// The same, once the track has ended.
		Ended,
		/// The live edge, each with a max age and an end of its own.
		Joins,
	}

	#[derive(Clone, Copy)]
	struct Case {
		seed: u64,
		ask: Ask,
		ranges: u64,
	}

	impl fmt::Display for Case {
		fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
			let ask = match self.ask {
				Ask::History => "history",
				Ask::Ended => "ended",
				Ask::Joins => "joins",
			};
			write!(f, "{ask}-{}ranges-seed{}", self.ranges, self.seed)
		}
	}

	/// The last count is the most a client may list: `limits.client.ranges` past the first.
	fn cases() -> Vec<Case> {
		let seed = seed();
		let most = moq_relay::limits::Client::default().ranges as u64 + 1;
		[Ask::History, Ask::Ended, Ask::Joins]
			.into_iter()
			.flat_map(|ask| [1, 10, 100, most].map(|ranges| Case { seed, ask, ranges }))
			.collect()
	}

	fn setup(case: Case) -> Fixture<Case> {
		Fixture { case, tls: identity() }
	}

	/// Records each group's delivery to the viewer listing the ranges: from its SUBSCRIBE for
	/// history, and from its publication for a live join.
	#[swole::bench(args = cases(), setup = setup)]
	fn listed_ranges(Fixture { case, tls }: Fixture<Case>) -> cluster::Cluster {
		run(case.seed, async move |udp| {
			let network = Network::from_udp(udp);
			let relay = Relay::start(&network, &tls, relay_ip(1), &[]).await;
			let outcomes = within("listed_ranges", scenario(&network, &tls, &relay, case)).await;
			(outcomes, relay.cluster)
		})
	}

	async fn scenario(network: &Network, tls: &moq_tokio::tls::Serve, relay: &Relay, case: Case) -> Outcomes {
		for client in 0..3 {
			link(
				network,
				relay.addr,
				SocketAddr::new(client_ip(client), CLIENT_PORT),
				None,
			);
		}
		let interval = INTERVAL.as_millis() as u64;
		let origin = moq_tokio::origin::spawn();
		let route = origin.route("live", Default::default()).expect("route");
		let track = route.broadcast().create_track("video", timed(0)).expect("track");
		route.announce().expect("announce");
		let _publisher = relay
			.client(network, client_ip(0), tls)
			.with_publisher(&origin)
			.connect(relay.url());

		// A group apart, so no two ranges are one run.
		let history = case.ranges * 2;
		for group in 0..=history {
			write_group(&track, group, group * interval, 1, Duration::ZERO, FRAME).await;
		}

		let watch = async |client: usize, subscription: Subscription| {
			let remote = moq_tokio::origin::spawn();
			let session = relay
				.client(network, client_ip(client), tls)
				.with_subscriber(remote.clone())
				.connect(relay.url());
			let broadcast = request(&remote, "live").await;
			let reader = broadcast.track("video").unwrap().subscribe(subscription).await;
			(session, remote, reader.expect("subscribe"))
		};
		// The relay's copy starts at this viewer's join, past the history.
		let (_edge, _edge_origin, mut edge) = watch(1, Subscription::default()).await;
		let joined = edge.recv_group().await.expect("live").expect("the newest group");
		assert_eq!(joined.start, history * interval);
		if case.ask == Ask::Ended {
			let _finished = track.clone().finish().expect("finish");
			assert!(edge.recv_group().await.expect("ended").is_none());
		}

		let asked = kio::clock::now();
		let ranges = (0..case.ranges).map(|index| match case.ask {
			Ask::History | Ask::Ended => {
				let start = index * 2 * interval;
				Range::from(Start::Time(start)).with_end(start)
			}
			Ask::Joins => Range::from(Start::LATEST).with_end((history + LIVE + 1 + index) * interval),
		});
		let (_viewer, _viewer_origin, viewer) = watch(2, Subscription::default().with_ranges(ranges)).await;

		let start = kio::clock::now();
		let write = async {
			if case.ask == Ask::Ended {
				return;
			}
			for group in 1..=LIVE {
				let sequence = history + group;
				write_group(&track, sequence, sequence * interval, 1, Duration::ZERO, FRAME).await;
				kio::clock::sleep_until(start.saturating_add(INTERVAL * group as u32)).await;
			}
			let _finished = track.clone().finish().expect("finish");
		};
		let (read, ()) = futures_util::future::join(read_track(viewer, INTERVAL, 1, FRAME), write).await;

		let wanted: Vec<_> = match case.ask {
			Ask::History | Ask::Ended => (0..case.ranges).map(|index| index * 2).collect(),
			Ask::Joins => (history..=history + LIVE).collect(),
		};
		assert_eq!(
			read.whole.keys().copied().collect::<Vec<_>>(),
			wanted,
			"groups went missing"
		);
		let mut outcomes = Outcomes::default();
		for (sequence, arrived) in read.whole {
			let from = match sequence > history {
				true => start.saturating_add(INTERVAL * (sequence - history - 1) as u32),
				false => asked,
			};
			outcomes.delivery.push(arrived - from);
		}
		outcomes
	}
}

mod tunnels {
	//! 1:1 byte streams and datagrams between clients of a chain of relays.

	use super::*;
	use bytes::Bytes;
	use kixel_net::{
		datagram,
		link::{Attach, Service},
		stream::{self, Acceptor, Claim, Dial, Port, RecvStream, SendStream, Switch},
		transport::poll::{RecvStream as _, SendStream as _},
	};

	/// Long enough for a claim to cross every relay.
	pub const SETTLE: Duration = Duration::from_secs(1);

	fn fixture<C>(case: C) -> Fixture<C> {
		Fixture { case, tls: identity() }
	}

	/// A client that opens and accepts tunnels and flows.
	struct End {
		switch: Switch,
		port: Port,
		flows: datagram::Switch,
		flow_port: datagram::Port,
		_link: moq_tokio::link::Link,
		_client: moq_tokio::Client,
	}

	/// Everyone may dial, accept, push, and listen anywhere, and whoever presents a peer's certificate relays.
	pub fn admits() -> auth::Auth {
		let (auth, mut admissions) = auth::Auth::embedded("bench");
		drop(kio::clock::sim::spawn(async move {
			let mut leases = Vec::new();
			while let Some(admission) = admissions.next().await {
				let everywhere = moq_net::Prefixes::all;
				let mut grant = moq_auth::Grant::new(everywhere(), everywhere());
				(grant.dial, grant.accept) = (everywhere(), everywhere());
				(grant.push, grant.listen) = (everywhere(), everywhere());
				grant.metadata = BTreeMap::from([("user".to_owned(), "bench".to_owned())]);
				// Relays dial from the port they serve.
				if admission.request.remote.is_some_and(|remote| remote.port() == PORT) {
					grant.link = Some(moq_auth::Link::Peer);
				}
				let (lease, consumer) = moq_auth::lease::Producer::new(grant);
				leases.push(lease);
				admission.grant(consumer);
			}
		}));
		auth
	}

	/// `count` relays in a row, each dialing the one before, over clean links.
	pub async fn chain(network: &Network, tls: &moq_tokio::tls::Serve, count: usize) -> Vec<Relay> {
		let mut relays: Vec<Relay> = Vec::new();
		for at in 0..count {
			let ip = relay_ip(at as u8 + 1);
			let peers: Vec<_> = relays.last().map(|peer| (peer, 1)).into_iter().collect();
			for (peer, _) in &peers {
				link(network, peer.addr, SocketAddr::new(ip, PORT), None);
			}
			let relay = Relay::serve(network, tls, ip, &peers, admits(), true).await;
			relays.push(relay);
		}
		relays
	}

	impl End {
		/// The `n`th client, of `relay`, whose bytes to it cross `downlink`.
		async fn new(
			network: &Network,
			tls: &moq_tokio::tls::Serve,
			relay: &Relay,
			n: usize,
			downlink: Option<Bottleneck>,
		) -> Self {
			let ip = client_ip(n);
			link(network, relay.addr, SocketAddr::new(ip, CLIENT_PORT), downlink);
			let client = relay.client(network, ip, tls);
			let dialed = client.link(relay.url(), Default::default()).await.expect("dial");
			let (switch, timers) = Switch::new(None, kio::clock::now());
			drop(kio::clock::sim::spawn(async move { match timers.run().await {} }));
			let (flows, timers) = datagram::Switch::new(None, kio::clock::now());
			drop(kio::clock::sim::spawn(async move { match timers.run().await {} }));
			let config = kixel_net::link::Config::new()
				.with_grant(moq_net::auth::Grant::tunnel())
				.with_service(Service::Stream, Attach::new(switch.node().clone()))
				.with_service(Service::Datagram, Attach::new(flows.node().clone()));
			let link = dialed.start(config).expect("link");
			let service = link.service(Service::Stream).expect("attached above");
			let config = stream::Config::new(stream::Role::Client);
			let (port, driver) = switch
				.attach(&service, config, kio::clock::now())
				.expect("this switch's link");
			drop(kio::clock::sim::spawn(driver.run()));
			let service = link.service(Service::Datagram).expect("attached above");
			let config = datagram::Config::new(stream::Role::Client);
			let (flow_port, driver) = flows.attach(&service, config).expect("this switch's link");
			drop(kio::clock::sim::spawn(driver.run()));
			link.peer().await.expect("admitted");
			Self {
				switch,
				port,
				flows,
				flow_port,
				_link: link,
				_client: client,
			}
		}

		fn accept(&self, prefix: &str) -> Acceptor {
			let claim = Claim::new(moq_net::Path::new(prefix).unwrap());
			self.switch.accept(claim).expect("not accepted yet")
		}

		fn dial(&self, path: &str) -> (SendStream, stream::Answer) {
			let dialed = self
				.port
				.dial(Dial::new(moq_net::Path::new(path).unwrap()))
				.expect("dial");
			(dialed.send, dialed.answer)
		}
	}

	async fn write(send: &mut SendStream, mut bytes: Bytes) {
		while !bytes.is_empty() {
			send.write_buf(&mut bytes).await.expect("write");
		}
	}

	/// Read `len` bytes that are all `byte`.
	async fn read(recv: &mut RecvStream, len: usize, byte: u8) {
		let mut left = len;
		while left > 0 {
			let chunk = recv
				.read_chunk(left)
				.await
				.expect("read")
				.expect("the stream ended early");
			assert!(chunk.iter().all(|&got| got == byte), "bytes of another tunnel");
			left -= chunk.len();
		}
	}

	/// Answer every tunnel dialed to `acceptor` with as many bytes as it is sent.
	fn echo(acceptor: Acceptor) {
		drop(kio::clock::sim::spawn(async move {
			loop {
				let (mut send, mut recv) = acceptor.accept().await.accept();
				drop(kio::clock::sim::spawn(async move {
					while let Ok(Some(chunk)) = recv.read_chunk(usize::MAX).await {
						write(&mut send, chunk).await;
					}
					let _finished = send.finish();
				}));
			}
		}));
	}

	#[derive(Clone, Copy)]
	enum Request {
		/// It leaves with the dial.
		First,
		/// It leaves once the acceptor took the tunnel.
		Answered,
	}

	#[derive(Clone, Copy)]
	struct Setup {
		seed: u64,
		relays: usize,
		dials: usize,
		request: Request,
	}

	impl fmt::Display for Setup {
		fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
			let request = match self.request {
				Request::First => "first",
				Request::Answered => "answered",
			};
			write!(
				f,
				"{}relays-{}dials-{request}-seed{}",
				self.relays, self.dials, self.seed
			)
		}
	}

	fn setups() -> Vec<Setup> {
		let seed = seed();
		let mut cases = Vec::new();
		for relays in [1, 2, 4] {
			for dials in [1, 64] {
				for request in [Request::First, Request::Answered] {
					cases.push(Setup {
						seed,
						relays,
						dials,
						request,
					});
				}
			}
		}
		cases
	}

	/// What a request and its reply hold: little enough for every dial to fit the first
	/// congestion window, past which a round trip more is the path's to charge.
	const REQUEST: usize = 64;

	/// Records the time from a dial to the last byte of its reply as `delivery_*`.
	#[swole::bench(args = setups(), setup = fixture)]
	fn tunnel_setup(Fixture { case, tls }: Fixture<Setup>) -> Vec<cluster::Cluster> {
		run(case.seed, async move |udp| {
			let network = Network::from_udp(udp);
			let relays = chain(&network, &tls, case.relays).await;
			let outcomes = within("tunnel_setup", async {
				let near = End::new(&network, &tls, &relays[0], 0, None).await;
				let far = End::new(&network, &tls, relays.last().unwrap(), 1, None).await;
				echo(far.accept("svc"));
				kio::clock::sleep(SETTLE).await;
				let dials = (0..case.dials).map(|_| async {
					let start = kio::clock::now();
					let (mut send, mut answer) = near.dial("svc/request");
					let mut back = match case.request {
						Request::First => {
							write(&mut send, Bytes::from_static(&[7; REQUEST])).await;
							answer.accepted().await.expect("accepted")
						}
						Request::Answered => {
							let back = answer.accepted().await.expect("accepted");
							write(&mut send, Bytes::from_static(&[7; REQUEST])).await;
							back
						}
					};
					read(&mut back, REQUEST, 7).await;
					kio::clock::now() - start
				});
				let delivery = futures_util::future::join_all(dials).await;
				let trips = match case.request {
					Request::First => 1,
					Request::Answered => 2,
				};
				// Each hop's packets may wait for others, but never for another round trip.
				let trip = LATENCY * 2 * (case.relays as u32 + 1);
				let expected = trip * trips..trip * trips + trip / 2;
				for took in &delivery {
					assert!(expected.contains(took), "{took:?} for {trips} round trips of {trip:?}");
				}
				Outcomes {
					delivery,
					..Default::default()
				}
			})
			.await;
			(outcomes, relays.into_iter().map(|relay| relay.cluster).collect())
		})
	}

	#[derive(Clone, Copy)]
	struct Bulk {
		seed: u64,
		streams: usize,
		bytes: usize,
	}

	impl fmt::Display for Bulk {
		fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
			write!(f, "{}streams-{}KiB-seed{}", self.streams, self.bytes / 1024, self.seed)
		}
	}

	fn bulks() -> Vec<Bulk> {
		let seed = seed();
		[1, 8, 64]
			.into_iter()
			.flat_map(|streams| {
				[64, 512].map(|kib| Bulk {
					seed,
					streams,
					bytes: kib * 1024,
				})
			})
			.collect()
	}

	/// The acceptor's link, in bytes a second, behind a second of queue.
	const RATE: u64 = 4_000_000;
	/// How often the interactive tunnel sends, and what.
	const PING: (Duration, usize) = (Duration::from_millis(50), 64);

	/// Two relays, and a client of the second that accepts all of it over a slow link. Every other
	/// bulk tunnel is read only once the others are done, as by a far end that stalls.
	///
	/// Records each interactive round trip as `delivery_*`, and `goodput_percent`: the bulk bytes
	/// read, of what the link could have carried from the first dial to the last byte.
	#[swole::bench(args = bulks(), setup = fixture)]
	fn tunnel_bulk(Fixture { case, tls }: Fixture<Bulk>) -> Vec<cluster::Cluster> {
		static GOODPUT: Counter = Counter::new("goodput_percent");
		run(case.seed, async move |udp| {
			let network = Network::from_udp(udp);
			let relays = chain(&network, &tls, 2).await;
			let outcomes = within("tunnel_bulk", async {
				let near = End::new(&network, &tls, &relays[0], 0, None).await;
				let slow = bufferbloat(RATE, Duration::from_secs(1));
				let far = End::new(&network, &tls, &relays[1], 1, Some(slow)).await;
				echo(far.accept("ping"));
				let acceptor = far.accept("bulk");
				kio::clock::sleep(SETTLE).await;

				let (mut ping, mut answer) = near.dial("ping");
				let mut pong = answer.accepted().await.expect("accepted");
				let start = kio::clock::now();
				let done = Cell::new(false);
				let pings = async {
					let mut delivery = Vec::new();
					while !done.get() {
						let sent = kio::clock::now();
						write(&mut ping, Bytes::from_static(&[9; PING.1])).await;
						read(&mut pong, PING.1, 9).await;
						delivery.push(kio::clock::now() - sent);
						kio::clock::sleep_until(sent.saturating_add(PING.0)).await;
					}
					delivery
				};
				let writes = futures_util::future::join_all((0..case.streams).map(|stream| {
					let (mut send, mut answer) = near.dial(&format!("bulk/{stream}"));
					async move {
						let _back = answer.accepted().await.expect("accepted");
						write(&mut send, Bytes::from(vec![stream as u8; case.bytes])).await;
						send.finish().expect("finish");
						// It is over once the acceptor read all of it.
						send.closed().await.expect("read whole");
					}
				}));
				let reads = async {
					let mut stalled = Vec::new();
					let mut prompt = Vec::new();
					for _ in 0..case.streams {
						let incoming = acceptor.accept().await;
						let stream: u8 = incoming.path().as_str().rsplit('/').next().unwrap().parse().unwrap();
						let (send, recv) = incoming.accept();
						match stream % 2 {
							0 => prompt.push((stream, send, recv)),
							_ => stalled.push((stream, send, recv)),
						}
					}
					for streams in [prompt, stalled] {
						futures_util::future::join_all(streams.into_iter().map(
							|(stream, _send, mut recv)| async move {
								read(&mut recv, case.bytes, stream).await;
								assert!(recv.read_chunk(1).await.expect("read").is_none(), "more than was sent");
							},
						))
						.await;
					}
					let took = kio::clock::now() - start;
					done.set(true);
					took
				};
				let (delivery, _, took) = futures_util::future::join3(pings, writes, reads).await;
				let sent = (case.streams * case.bytes) as f64;
				GOODPUT.add((sent * 100.0 / (RATE as f64 * took.as_secs_f64())) as u64);
				Outcomes {
					delivery,
					..Default::default()
				}
			})
			.await;
			(outcomes, relays.into_iter().map(|relay| relay.cluster).collect())
		})
	}

	#[derive(Clone, Copy)]
	struct Load {
		seed: u64,
		flows: u64,
		/// What they offer, of what the slow link carries.
		percent: u64,
	}

	impl fmt::Display for Load {
		fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
			write!(f, "{}flows-{}percent-seed{}", self.flows, self.percent, self.seed)
		}
	}

	fn loads() -> Vec<Load> {
		let seed = seed();
		[1, 8, 64]
			.into_iter()
			.flat_map(|flows| [50, 200].map(|percent| Load { seed, flows, percent }))
			.collect()
	}

	/// What each datagram holds: its number, then filler.
	const PAYLOAD: usize = 1000;
	/// How long the flows send.
	const SENDING: Duration = Duration::from_secs(5);

	/// Two relays, and a client of the second that accepts flows over a slow link while it echoes a
	/// tunnel.
	///
	/// Records each datagram's way across as `delivery_*`, `lost_percent` of those sent,
	/// `goodput_percent` of the link while they were, the interactive tunnel's `ping_max_us`, and the
	/// longest another flow took to open and end meanwhile, `turnover_max_us`.
	#[swole::bench(args = loads(), setup = fixture)]
	fn flow_load(Fixture { case, tls }: Fixture<Load>) -> Vec<cluster::Cluster> {
		static LOST: Counter = Counter::new("lost_percent");
		static GOODPUT: Counter = Counter::new("goodput_percent");
		static PING_MAX: Counter = Counter::new("ping_max_us");
		static TURNOVER_MAX: Counter = Counter::new("turnover_max_us");
		run(case.seed, async move |udp| {
			let network = Network::from_udp(udp);
			let relays = chain(&network, &tls, 2).await;
			let outcomes = within("flow_load", async {
				let near = End::new(&network, &tls, &relays[0], 0, None).await;
				let slow = bufferbloat(RATE, Duration::from_secs(1));
				let far = End::new(&network, &tls, &relays[1], 1, Some(slow)).await;
				echo(far.accept("ping"));
				let claim = Claim::new(moq_net::Path::new("flow").unwrap());
				let acceptor = far.flows.accept(claim).expect("not accepted yet");
				kio::clock::sleep(SETTLE).await;

				let (mut ping, mut answer) = near.dial("ping");
				let mut pong = answer.accepted().await.expect("accepted");
				let mut flows = Vec::new();
				for flow in 0..case.flows {
					let path = moq_net::Path::new(&format!("flow/{flow}")).unwrap();
					let mut dialing = near.flow_port.dial(Dial::new(path)).expect("dial");
					let far = acceptor.accept().await.accept();
					flows.push((dialing.accepted().await.expect("accepted"), far));
				}

				let start = kio::clock::now();
				let interval =
					Duration::from_nanos(PAYLOAD as u64 * case.flows * 100 * 1_000_000_000 / (RATE * case.percent));
				let count = (SENDING.as_nanos() / interval.as_nanos()) as u32;
				let sent_at = |n: u32| start.saturating_add(interval * n);
				let pings = async {
					let mut longest = Duration::ZERO;
					while kio::clock::now() - start < SENDING {
						let sent = kio::clock::now();
						write(&mut ping, Bytes::from_static(&[9; PING.1])).await;
						read(&mut pong, PING.1, 9).await;
						longest = longest.max(kio::clock::now() - sent);
						kio::clock::sleep_until(sent.saturating_add(PING.0)).await;
					}
					longest
				};
				let turnovers = async {
					let mut longest = Duration::ZERO;
					while kio::clock::now() - start < SENDING {
						let opened = kio::clock::now();
						let path = moq_net::Path::new("flow/brief").unwrap();
						let mut dialing = near.flow_port.dial(Dial::new(path)).expect("dial");
						let far = acceptor.accept().await.accept();
						drop(dialing.accepted().await.expect("accepted"));
						assert_eq!(far.recv().await.expect("a clean end"), None);
						longest = longest.max(kio::clock::now() - opened);
						kio::clock::sleep(PING.0).await;
					}
					longest
				};
				let crossings = futures_util::future::join_all(flows.into_iter().map(|(near, far)| async move {
					let sends = async move {
						for n in 0..count {
							kio::clock::sleep_until(sent_at(n)).await;
							let mut payload = vec![0; PAYLOAD];
							payload[..4].copy_from_slice(&n.to_be_bytes());
							near.send(payload).expect("open");
						}
						// What is on its way arrives before the flow ends.
						kio::clock::sleep(SETTLE * 2).await;
					};
					let reads = async move {
						let mut delivery = Vec::new();
						while let Some(payload) = far.recv().await.expect("open") {
							assert_eq!(payload.len(), PAYLOAD);
							let n = u32::from_be_bytes(payload[..4].try_into().unwrap());
							delivery.push((n, kio::clock::now()));
						}
						delivery
					};
					futures_util::future::join(sends, reads).await.1
				}));
				let (longest, turnover, crossed) = futures_util::future::join3(pings, turnovers, crossings).await;

				let arrived: Vec<_> = crossed.into_iter().flatten().collect();
				let during = arrived.iter().filter(|(_, at)| *at - start <= SENDING).count();
				let sent = u64::from(count) * case.flows;
				let lost = 100 - arrived.len() as u64 * 100 / sent;
				let goodput = (during * PAYLOAD) as f64 * 100.0 / (RATE as f64 * SENDING.as_secs_f64());
				LOST.add(lost);
				GOODPUT.add(goodput as u64);
				PING_MAX.add(longest.as_micros() as u64);
				TURNOVER_MAX.add(turnover.as_micros() as u64);
				if case.percent < 100 {
					assert_eq!(arrived.len() as u64, sent, "lost some of what the link has room for");
				}
				Outcomes {
					delivery: arrived.into_iter().map(|(n, at)| at - sent_at(n)).collect(),
					..Default::default()
				}
			})
			.await;
			(outcomes, relays.into_iter().map(|relay| relay.cluster).collect())
		})
	}
}

mod pushes {
	//! Tracks pushed by many clients to one.

	use super::{
		tunnels::{SETTLE, chain},
		*,
	};
	use kixel_net::link::{Attach, Service};
	use moq_net::link::push::{Claim, Limits, Offer, Port, Switch, Tune};

	/// Each producer's groups, of one frame.
	const INTERVAL: Duration = Duration::from_millis(100);
	const GROUPS: u64 = 20;
	/// The collector's link, in bytes a second, and what its queue holds before it drops.
	const RATE: u64 = 1_000_000;
	const QUEUE: Duration = Duration::from_millis(250);
	/// How stale a superseded group may get before it is given up.
	const MAX_DELAY: Duration = Duration::from_millis(500);

	#[derive(Clone, Copy)]
	struct Case {
		seed: u64,
		producers: usize,
		/// What the producers offer the collector's link, as a percentage of its rate.
		load: u64,
	}

	impl fmt::Display for Case {
		fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
			write!(f, "{}producers-{}load-seed{}", self.producers, self.load, self.seed)
		}
	}

	fn cases() -> Vec<Case> {
		let seed = seed();
		[1, 16, 128]
			.into_iter()
			.flat_map(|producers| [50, 100, 200].map(|load| Case { seed, producers, load }))
			.collect()
	}

	fn setup(case: Case) -> Fixture<Case> {
		Fixture { case, tls: identity() }
	}

	/// A client that pushes and listens.
	struct End {
		switch: Switch,
		port: Port,
		_link: moq_tokio::link::Link,
		_client: moq_tokio::Client,
	}

	impl End {
		/// The `n`th client, of `relay`, whose bytes to it cross `downlink`.
		async fn new(
			network: &Network,
			tls: &moq_tokio::tls::Serve,
			relay: &Relay,
			n: usize,
			downlink: Option<Bottleneck>,
		) -> Self {
			let ip = client_ip(n);
			link(network, relay.addr, SocketAddr::new(ip, CLIENT_PORT), downlink);
			let client = relay.client(network, ip, tls);
			let dialed = client.link(relay.url(), Default::default()).await.expect("dial");
			let (switch, timers) = Switch::new(None, kio::clock::now());
			drop(kio::clock::sim::spawn(async move { match timers.run().await {} }));
			let config = kixel_net::link::Config::new()
				.with_grant(moq_net::auth::Grant::all())
				.with_service(Service::MoqPush, Attach::new(switch.node().clone()));
			let link = dialed.start(config).expect("link");
			let (port, driver) = switch
				.attach(
					&link,
					kixel_net::stream::Role::Client,
					Limits::default(),
					kio::clock::now(),
				)
				.expect("this switch's link");
			drop(kio::clock::sim::spawn(driver.run()));
			link.peer().await.expect("admitted");
			Self {
				switch,
				port,
				_link: link,
				_client: client,
			}
		}
	}

	/// Records each group's delivery from its publication, those given up as `skipped_groups`, and
	/// `goodput_percent`: the bytes of the groups read whole, of what the link could have carried
	/// from the first group to the last arrival.
	#[swole::bench(args = cases(), setup = setup)]
	fn push_fan_in(Fixture { case, tls }: Fixture<Case>) -> Vec<cluster::Cluster> {
		run(case.seed, async move |udp| {
			let network = Network::from_udp(udp);
			let relays = chain(&network, &tls, 2).await;
			let outcomes = within("push_fan_in", scenario(&network, &tls, &relays, case)).await;
			(outcomes, relays.into_iter().map(|relay| relay.cluster).collect())
		})
	}

	async fn scenario(network: &Network, tls: &moq_tokio::tls::Serve, relays: &[Relay], case: Case) -> Outcomes {
		static GOODPUT: Counter = Counter::new("goodput_percent");
		let offered = RATE * case.load / 100 * INTERVAL.as_millis() as u64 / 1000;
		let size = offered as usize / case.producers;

		let slow = bufferbloat(RATE, QUEUE);
		let collector = End::new(network, tls, &relays[1], 0, Some(slow)).await;
		let claim = Claim::new(moq_net::Path::new("logs").unwrap());
		let listener = collector.switch.listen(claim).expect("not claimed yet");
		let producers = (0..case.producers).map(|n| End::new(network, tls, &relays[0], n + 1, None));
		let producers = futures_util::future::join_all(producers).await;
		kio::clock::sleep(SETTLE).await;

		let tracks: Vec<_> = producers
			.iter()
			.enumerate()
			.map(|(n, producer)| {
				let mut broadcast = moq_net::broadcast::Info::new();
				broadcast.pool = producer.switch.pool().clone();
				let track = broadcast.produce().create_track("stderr", timed(0)).expect("track");
				let path = moq_net::Path::new(&format!("logs/{n}")).unwrap();
				let push = (producer.port).publish(Offer::new(path, track.name()), &track);
				(track, push.expect("publish"))
			})
			.collect();
		// Oldest first, as a collector of logs reads. Newest first, a group the link takes longer than
		// an interval to carry never gets to finish.
		let tune = Tune::default()
			.with_max_delay(MAX_DELAY)
			.with_order(track::Order::Ascending);
		let mut taken = BTreeMap::new();
		for _ in 0..case.producers {
			let incoming = listener.accept().await;
			let path = incoming.offer().path.clone();
			let twice = taken.insert(path, incoming.accept(tune));
			assert!(twice.is_none(), "a push came twice");
		}
		kio::clock::sleep(SETTLE).await;

		let start = kio::clock::now();
		let writes = async {
			for group in 0..GROUPS {
				let at = group * INTERVAL.as_millis() as u64;
				for (track, _) in &tracks {
					write_group(track, group, at, 1, Duration::ZERO, size).await;
				}
				kio::clock::sleep_until(start.saturating_add(INTERVAL * (group as u32 + 1))).await;
			}
			let ends = tracks.into_iter().map(|(track, push)| async move {
				let _finished = track.finish().expect("finish");
				push.closed().await.expect("the collector has all of it");
			});
			futures_util::future::join_all(ends).await;
		};
		let reads = futures_util::future::join_all(taken.into_values().map(|mut track| async move {
			let read = RefCell::new(Read::default());
			let mut groups = FuturesUnordered::new();
			let mut ended = false;
			loop {
				tokio::select! {
					biased;
					Some(()) = groups.next(), if !groups.is_empty() => {}
					group = track.recv_group(), if !ended => match group.expect("cut") {
						Some(group) => groups.push(read_group(group, &read, INTERVAL, 1, size)),
						None => ended = true,
					},
					else => break,
				}
			}
			drop(groups);
			read.into_inner()
		}));
		let (reads, ()) = futures_util::future::join(reads, writes).await;

		let mut outcomes = Outcomes::default();
		let mut last = start;
		for read in &reads {
			outcomes.evicted += read.evicted.len() as u64;
			outcomes.skipped += read.skipped(GROUPS);
			for (group, arrived) in &read.whole {
				last = last.max(*arrived);
				(outcomes.delivery).push(*arrived - start.saturating_add(INTERVAL * *group as u32));
			}
		}
		if case.load < 100 {
			assert_eq!(outcomes.skipped + outcomes.evicted, 0, "groups lost with room to spare");
		}
		let got = (outcomes.delivery.len() * size) as f64;
		GOODPUT.add((got * 100.0 / (RATE as f64 * (last - start).as_secs_f64())) as u64);
		outcomes
	}
}

fn main() {
	swole::main();
}

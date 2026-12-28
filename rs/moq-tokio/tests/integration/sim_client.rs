//! moq-tokio's [`Client`](moq_tokio::Client) and [`Server`](moq_tokio::Server) over QUIC on kio's
//! simulator: each binds its endpoint on a simulated host instead of a UDP socket, so the whole
//! dial, from the Happy Eyeballs race through the reconnect loop, runs with no sockets and no
//! host clock.

use moq_net::frame::Frame;
use std::{
	net::{IpAddr, Ipv4Addr, SocketAddr},
	time::Duration,
};

use kio::clock::Instant;
use moq_net::{Timescale, Timestamp, track};
use moq_tokio::quic::driver::sim::{Bottleneck, Link, Network, Path};

const CLIENT: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2));
const PORT: u16 = 443;

/// The groups the publisher writes, one every [`INTERVAL`]
const GROUPS: u64 = 20;
const INTERVAL: Duration = Duration::from_millis(100);
const FRAME: usize = 4_000;

/// How long a run may take before it counts as stalled, in simulated time
const TIMEOUT: Duration = Duration::from_secs(60);

fn server_addr(last: u8) -> SocketAddr {
	SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, last)), PORT)
}

/// A publisher dials a server over raw QUIC and over WebTransport, across a lossy path, and the
/// server receives every group whole.
#[test]
fn transports() {
	for (scheme, transport) in [
		("moqt", moq_tokio::Transport::Quic),
		("https", moq_tokio::Transport::WebTransport),
	] {
		for seed in 0..2 {
			kio::clock::sim::run(async move {
				let network = Network::new(seed);
				let server = server_addr(1);
				let mut server = Server::start(&network, server).await;
				let (connection, publisher) =
					publish(&network, &[server.addr], scheme, &server.fingerprints, |client| {
						let lossy = Path {
							latency: Duration::from_millis(30),
							link: lossy_link(),
						};
						network.path(client, server.addr, |path| *path = lossy.clone());
						network.path(server.addr, client, |path| *path = lossy);
					});
				let connection = kio::clock::timeout(TIMEOUT, connection)
					.await
					.expect("never connected")
					.expect("the dial failed");
				let groups = kio::clock::timeout(TIMEOUT, async {
					let session = server.sessions.recv().await.expect("the server stopped");
					let ((), groups) = futures_util::future::join(publisher.run(), read(&server.origin)).await;
					drop(session);
					groups
				})
				.await
				.unwrap_or_else(|_| panic!("{scheme} seed {seed}: the track never finished"));
				assert_eq!(groups, (0..GROUPS).collect::<Vec<_>>(), "{scheme} seed {seed}");
				assert_eq!(connection.live().unwrap().transport, transport, "{scheme} seed {seed}");
			});
		}
	}
}

/// WebTransport costs one round trip over raw QUIC, its CONNECT, and no more: the server sends
/// its HTTP/3 SETTINGS in its first 1-RTT flight (0.5-RTT data), so the client holds them by the
/// time its own handshake completes and sends its CONNECT at once.
#[test]
fn webtransport_startup() {
	const LATENCY: Duration = Duration::from_millis(50);
	const RTT: Duration = Duration::from_millis(100);
	let startup = |scheme: &'static str| {
		kio::clock::sim::run(async move {
			let network = Network::new(1);
			let server = Server::start(&network, server_addr(1)).await;
			let start = Instant::now();
			let (connection, _publisher) = publish(&network, &[server.addr], scheme, &server.fingerprints, |client| {
				let path = Path {
					latency: LATENCY,
					link: Link::default(),
				};
				network.path(client, server.addr, |p| *p = path.clone());
				network.path(server.addr, client, |p| *p = path);
			});
			let _connection = kio::clock::timeout(TIMEOUT, connection)
				.await
				.expect("never connected")
				.expect("the dial failed");
			Instant::now() - start
		})
	};
	let quic = startup("moqt");
	let webtransport = startup("https");
	// Each round trip also carries the packets' transmission times, a few microseconds.
	let extra = webtransport.saturating_sub(quic);
	assert!(
		extra > RTT / 2 && extra < RTT * 3 / 2,
		"raw QUIC connected after {quic:?}, WebTransport after {webtransport:?}"
	);
}

/// Happy Eyeballs across two addresses: the first answers over a path whose handshake takes
/// seconds, so the client dials the second after the race delay, and that one wins.
#[test]
fn happy_eyeballs() {
	kio::clock::sim::run(async {
		let network = Network::new(1);
		let (slow, fast) = (server_addr(1), server_addr(3));
		let mut slow_server = Server::start(&network, slow).await;
		let mut fast_server = Server::start(&network, fast).await;
		let mut fingerprints = slow_server.fingerprints.clone();
		fingerprints.extend(fast_server.fingerprints.clone());

		let start = Instant::now();
		let (connection, _publisher) = publish(&network, &[slow, fast], "moqt", &fingerprints, |client| {
			for server in [slow, fast] {
				let latency = match server == slow {
					true => Duration::from_secs(2),
					false => Duration::from_millis(20),
				};
				let path = Path {
					latency,
					link: Link::default(),
				};
				network.path(client, server, |p| *p = path.clone());
				network.path(server, client, |p| *p = path);
			}
		});
		let connection = kio::clock::timeout(TIMEOUT, connection)
			.await
			.expect("never connected")
			.expect("the dial failed");
		let elapsed = Instant::now() - start;
		// The second address is dialed only once the race delay lapses, then needs a handshake.
		assert!(
			elapsed >= Duration::from_millis(250) && elapsed < Duration::from_secs(2),
			"connected after {elapsed:?}"
		);
		let _session = fast_server.sessions.recv().await.expect("the fast server stopped");
		// The slow handshake never finished before the winner's cancelled it.
		kio::clock::sleep(Duration::from_secs(10)).await;
		assert!(
			slow_server.sessions.try_recv().is_err(),
			"the slow address also connected"
		);
		assert_eq!(connection.connects(), 1);
	});
}

/// Path MTU discovery is on by default: the client probes past 1200 bytes on a 1500-byte path,
/// and when the path shrinks to QUIC's 1200-byte floor mid-broadcast, dropping larger datagrams
/// without a word, it falls back and every group still arrives.
#[test]
fn a_shrinking_path_mtu_falls_back_to_the_floor() {
	kio::clock::sim::run(async {
		let network = Network::new(1);
		let mut server = Server::start(&network, server_addr(1)).await;
		let addr = server.addr;
		let mut client = None;
		let (connection, publisher) = publish(&network, &[addr], "moqt", &server.fingerprints.clone(), |from| {
			client = Some(from);
			// 2 Mbit/s behind 100 ms of queue, so the probes queue as the media does.
			let mut link = Link::default();
			link.bottleneck = Some(Bottleneck::timed(250_000, Duration::from_millis(100)));
			link.set_mtu(Some(1500));
			let path = Path {
				latency: Duration::from_millis(20),
				link,
			};
			network.path(from, addr, |p| *p = path.clone());
			network.path(addr, from, |p| *p = path);
		});
		let client = client.expect("paths set");
		let connection = kio::clock::timeout(TIMEOUT, connection)
			.await
			.expect("never connected")
			.expect("the dial failed");
		let session = kio::clock::timeout(TIMEOUT, server.sessions.recv())
			.await
			.expect("never connected")
			.expect("the server stopped");

		let shrink = async {
			kio::clock::sleep(INTERVAL * (GROUPS / 2) as u32).await;
			for (from, to) in [(client, addr), (addr, client)] {
				network.path(from, to, |path| path.link.set_mtu(Some(1200)));
			}
		};
		let groups = kio::clock::timeout(TIMEOUT, async {
			let ((), groups, ()) = futures_util::future::join3(publisher.run(), read(&server.origin), shrink).await;
			groups
		})
		.await
		.expect("the track never finished");
		assert_eq!(groups, (0..GROUPS).collect::<Vec<_>>());
		let oversized: u64 = [(client, addr), (addr, client)]
			.into_iter()
			.map(|(from, to)| network.path(from, to, |path| path.link.oversized()))
			.sum();
		assert!(oversized > 0, "nothing ever sent past 1200 bytes");
		assert_eq!(connection.connects(), 1, "the shrink cost the session");
		drop(session);
	});
}

/// The server restarts on the same address: the client's reconnect loop redials it over QUIC
/// and the broadcast reaches the new server.
#[test]
fn reconnect() {
	kio::clock::sim::run(async {
		let network = Network::new(1);
		let addr = server_addr(1);
		// One identity across the restart, so the pinned fingerprint still matches.
		let tls = identity();
		let mut server = Server::with_identity(&network, addr, tls.clone()).await;
		let (connection, publisher) = publish(&network, &[addr], "moqt", &server.fingerprints.clone(), |_| {});
		let connection = kio::clock::timeout(TIMEOUT, connection)
			.await
			.expect("never connected")
			.expect("the dial failed");
		let _publisher = publisher;
		let session = kio::clock::timeout(TIMEOUT, server.sessions.recv())
			.await
			.expect("never connected")
			.expect("the server stopped");
		announced(&server.origin).await;
		assert_eq!(connection.connects(), 1);

		// Past the default healthy bar, so the restart is retried rather than ending the loop.
		kio::clock::sleep(Duration::from_secs(1)).await;
		server.stop().await;
		drop(session);
		let mut server = Server::with_identity(&network, addr, tls).await;
		let _session = kio::clock::timeout(TIMEOUT, server.sessions.recv())
			.await
			.unwrap_or_else(|_| panic!("never reconnected"))
			.expect("the server stopped");
		announced(&server.origin).await;
		assert_eq!(connection.connects(), 2);
	});
}

/// A single-socket listener builds one embedder generator and observes all server-issued IDs.
#[test]
fn listener_uses_embedder_cid_generator() {
	kio::clock::sim::run(async {
		let network = Network::new(0);
		let addr = server_addr(1);
		let recorder = crate::cids::Recorder::default();
		let mut server = Server::with_cids(&network, addr, identity(), Some(recorder.cids())).await;
		let (connection, _publisher) = publish(&network, &[addr], "moqt", &server.fingerprints.clone(), |_| {});
		let _connection = kio::clock::timeout(TIMEOUT, connection)
			.await
			.expect("never connected")
			.expect("dial failed");
		let _session = kio::clock::timeout(TIMEOUT, server.sessions.recv())
			.await
			.expect("never connected")
			.expect("server stopped");
		let built = recorder.built();
		assert_eq!(built.len(), 1);
		assert_eq!((built[0].worker, &built[0].shard), (0, &None));
		assert!(built[0].issued().len() >= 2, "server issued too few IDs");
	});
}

/// A server accepting on a simulated host, relaying what its sessions publish
struct Server {
	addr: SocketAddr,
	fingerprints: Vec<String>,
	origin: moq_net::origin::Producer,
	sessions: futures_channel::mpsc::UnboundedReceiver<moq_net::Session>,
	stop: Option<futures_channel::oneshot::Sender<()>>,
	stopped: Option<futures_channel::oneshot::Receiver<()>>,
}

/// A fresh served identity for `localhost`
fn identity() -> moq_tokio::tls::Serve {
	let _ = rind_rustls::default_provider().install_default();
	let mut listen = moq_tokio::tls::Listen::default();
	listen.generate = vec!["localhost".into()];
	listen.load().expect("generate identity")
}

impl Server {
	/// A server with a fresh identity
	async fn start(network: &Network, addr: SocketAddr) -> Self {
		Self::with_identity(network, addr, identity()).await
	}

	async fn with_identity(network: &Network, addr: SocketAddr, tls: moq_tokio::tls::Serve) -> Self {
		Self::with_cids(network, addr, tls, None).await
	}

	async fn with_cids(
		network: &Network,
		addr: SocketAddr,
		tls: moq_tokio::tls::Serve,
		cids: Option<moq_tokio::quic::Cids>,
	) -> Self {
		let mut config = moq_tokio::server::Config::default();
		config.listen.bind = Some(moq_tokio::listen::Bind::Addr(addr));
		config.tls = Some(tls);
		config.listen.cids = cids;
		config.sim = Some(network.host(addr.ip()));
		let mut listener = config.init().expect("init server").listen().await.expect("listen");
		assert_eq!(listener.local_addr().expect("bound"), addr);
		let fingerprints = listener.certificates().fingerprints();

		// A relay carries what it learned on to its other peers.
		let mut relay = moq_net::origin::Config::default();
		relay.proxy = true;
		let origin = moq_tokio::origin::spawn_config(relay);
		let (accepted, sessions) = futures_channel::mpsc::unbounded();
		let (stop, mut stopping) = futures_channel::oneshot::channel();
		let (done, stopped) = futures_channel::oneshot::channel();
		let subscriber = origin.clone();
		drop(kio::clock::sim::spawn(async move {
			loop {
				tokio::select! {
					biased;
					Ok(()) = &mut stopping => break,
					request = listener.accept() => {
						let Ok(request) = request else { break };
						let request = request.with_publisher(&subscriber).with_subscriber(subscriber.clone());
						if let Ok(session) = request.ok().await {
							let _ = accepted.unbounded_send(session);
						}
					}
				}
			}
			listener.close().await;
			let _ = done.send(());
		}));
		Self {
			addr,
			fingerprints,
			origin,
			sessions,
			stop: Some(stop),
			stopped: Some(stopped),
		}
	}

	/// Close every connection and release the address.
	async fn stop(&mut self) {
		let _ = self.stop.take().expect("running").send(());
		let _ = self.stopped.take().expect("running").await;
	}
}

/// A publisher on [`CLIENT`] dialing `servers` in order over `scheme`, trusting `fingerprints`.
///
/// The client binds a fixed address, which `paths` is handed to set the paths from and to it.
fn publish(
	network: &Network,
	servers: &[SocketAddr],
	scheme: &str,
	fingerprints: &[String],
	paths: impl FnOnce(SocketAddr),
) -> (moq_tokio::Connecting, Publisher) {
	let mut connect = moq_tokio::connect::Config::default();
	connect.bind = Some(SocketAddr::new(CLIENT, 4433));
	connect.tls.fingerprint = fingerprints.to_vec();
	let mut config = moq_tokio::client::Config::default();
	config.connect = connect;
	config.sim = Some(moq_tokio::client::Sim::Host(network.host(CLIENT)));
	paths(SocketAddr::new(CLIENT, 4433));

	let origin = moq_tokio::origin::spawn();
	let broadcast = origin
		.route("live", moq_net::origin::RouteOptions::default())
		.expect("route");
	let track = broadcast
		.broadcast()
		.create_track(
			"video",
			track::Info::default()
				.with_timescale(Timescale::MILLI)
				.with_max_age(None),
		)
		.expect("track");
	broadcast.announce().expect("announce");

	let url: url::Url = format!("{scheme}://localhost:{PORT}/").parse().unwrap();
	let addr = moq_tokio::connect::Addr::pinned(url, servers.iter().copied()).expect("pinned");
	let client = config.init().expect("init client").with_publisher(&origin);
	let connection = client.connect(addr);
	(
		connection,
		Publisher {
			_broadcast: broadcast,
			track,
		},
	)
}

struct Publisher {
	_broadcast: moq_net::origin::Route,
	track: moq_net::track::Producer,
}

impl Publisher {
	/// Write [`GROUPS`] one-frame groups once someone subscribes, then finish the track.
	async fn run(&self) {
		let mut source = self.track.clone();
		while source.subscription_changed().await.unwrap().is_none() {}
		for sequence in 0..GROUPS {
			let timestamp = Timestamp::from_millis(sequence * INTERVAL.as_millis() as u64).unwrap();
			let group = source
				.append_group(Frame::new(timestamp, vec![sequence as u8; FRAME]))
				.unwrap();
			group.finish().unwrap();
			kio::clock::sleep(INTERVAL).await;
		}
		let _source = source.finish().unwrap();
	}
}

/// Wait until `origin` holds the publisher's broadcast.
async fn announced(origin: &moq_net::origin::Producer) {
	let mut announced = origin.consume().announced();
	let present = async {
		while let Some(event) = announced.next().await {
			if let moq_net::announce::Event::Present(route) = event
				&& route.prefix.as_str() == "live"
			{
				return;
			}
		}
		panic!("the origin closed");
	};
	kio::clock::timeout(TIMEOUT, present).await.expect("never announced");
}

/// Subscribe to the publisher's track through `origin` and return each whole group's sequence.
async fn read(origin: &moq_net::origin::Producer) -> Vec<u64> {
	let remote = origin.consume().request("live", None).await.unwrap();
	let mut reader = remote
		.track("video")
		.unwrap()
		// A budget spanning the run, so recovery has to deliver every group, however late.
		.subscribe(
			track::Subscription::default().with_ranges([track::Range::from(track::Start::Live {
				min: None,
				max: Some(TIMEOUT),
			})]),
		)
		.await
		.unwrap();
	let mut groups = Vec::new();
	while let Some(mut group) = reader.recv_group().await.unwrap() {
		// Each group is keyed by its frame's millisecond, one interval apart.
		let sequence = group.start / INTERVAL.as_millis() as u64;
		let frame = group.read_frame().await.unwrap().expect("a group is cut short");
		assert_eq!(frame.payload.len(), FRAME, "group {sequence} is cut short");
		assert!(
			frame.payload.iter().all(|&byte| byte == sequence as u8),
			"group {sequence} is corrupted"
		);
		groups.push(sequence);
	}
	groups.sort();
	groups
}

fn lossy_link() -> Link {
	let mut link = Link::default();
	link.loss = 0.05;
	link.duplicate = 0.01;
	link.jitter = Duration::from_millis(5);
	link.reorder = 0.02;
	link.reorder_delay = Duration::from_millis(20);
	link
}

/// How long each session on a bouncing fleet lives before its server sends the GOAWAY. Twice
/// the 50ms healthy bar [`client`] takes from [`bounced_backoff`], so every session counts as healthy.
const LIFE: Duration = Duration::from_millis(100);

/// Send every session `server` accepts the GOAWAY `uri(n)` once it has lived [`LIFE`], `n`
/// counting its sessions, and report each accept's time on `log`. Each session is held until
/// the client leaves it, as a draining relay does.
fn bounce(
	mut server: Server,
	log: futures_channel::mpsc::UnboundedSender<Instant>,
	uri: impl Fn(usize) -> String + 'static,
) {
	drop(kio::clock::sim::spawn(async move {
		for n in 0.. {
			let Ok(session) = server.sessions.recv().await else {
				return;
			};
			let _ = log.unbounded_send(Instant::now());
			let uri = uri(n);
			drop(kio::clock::sim::spawn(async move {
				kio::clock::sleep(LIFE).await;
				let _ = session.goaway(moq_net::goaway::Goaway::redirect(uri));
				let _ = session.closed().await;
			}));
		}
	}));
}

/// A backoff starting at 50ms that doubles up to `max`, giving up after `timeout`.
fn bounced_backoff(max: Duration, timeout: Option<Duration>) -> moq_tokio::Backoff {
	let mut backoff = moq_tokio::Backoff::default();
	backoff.initial = Some((Duration::from_millis(50)).into());
	backoff.multiplier = 2;
	backoff.max = Some((max).into());
	backoff.timeout = Some((timeout).into());
	backoff
}

/// Two servers on one host redirecting every session to each other once it has lived
/// [`LIFE`], minting a fresh credential in the query each time when `rotate` is set. Returns
/// a client of `backoff` connecting to the first, and a receiver of every accept's time across
/// both.
async fn ping_pong(
	network: &Network,
	rotate: bool,
	backoff: moq_tokio::Backoff,
) -> (moq_tokio::Connecting, futures_channel::mpsc::UnboundedReceiver<Instant>) {
	let [a, b] = [0, 1].map(fleet_addr);
	let tls = identity();
	let server_a = Server::with_identity(network, a, tls.clone()).await;
	let server_b = Server::with_identity(network, b, tls).await;
	let fingerprints = server_a.fingerprints.clone();
	let (log, accepts) = futures_channel::mpsc::unbounded();
	let to = move |addr: SocketAddr| {
		move |n: usize| match rotate {
			true => format!("moqt://{addr}/?jwt={n}"),
			false => format!("moqt://{addr}/"),
		}
	};
	bounce(server_a, log.clone(), to(b));
	bounce(server_b, log, to(a));
	(redialer(network, &fingerprints, backoff, a), accepts)
}

/// The `n`th server of a fleet sharing one host, so a redirect between them stays on it.
fn fleet_addr(n: u16) -> SocketAddr {
	SocketAddr::new(server_addr(1).ip(), PORT + n)
}

/// A client on [`CLIENT`] following GOAWAYs under `backoff`, connecting to `server`.
fn redialer(
	network: &Network,
	fingerprints: &[String],
	backoff: moq_tokio::Backoff,
	server: SocketAddr,
) -> moq_tokio::Connecting {
	client(network, CLIENT, fingerprints, backoff).connect(server_url(server))
}

fn server_url(server: SocketAddr) -> url::Url {
	format!("moqt://{server}/").parse().unwrap()
}

/// A client on `host` following GOAWAYs under `backoff`, which counts a session as healthy once it
/// outlives the initial delay `backoff` sets.
fn client(network: &Network, host: IpAddr, fingerprints: &[String], backoff: moq_tokio::Backoff) -> moq_tokio::Client {
	let mut connect = moq_tokio::connect::Config::default();
	connect.bind = Some(SocketAddr::new(host, 4433));
	connect.tls.fingerprint = fingerprints.to_vec();
	let mut config = moq_tokio::client::Config::default();
	config.healthy = backoff.initial.map(Into::into);
	connect.backoff = backoff;
	config.connect = connect;
	config.sim = Some(moq_tokio::client::Sim::Host(network.host(host)));
	config.init().expect("init client")
}

/// How long the client took to redial after each of `hops` GOAWAYs: the time between two
/// accepts, less the [`LIFE`] the first one served before its GOAWAY.
async fn redial_waits(accepts: &mut futures_channel::mpsc::UnboundedReceiver<Instant>, hops: usize) -> Vec<Duration> {
	let mut last = kio::clock::timeout(TIMEOUT, accepts.recv())
		.await
		.expect("never connected")
		.expect("the servers stopped");
	let mut waits = Vec::new();
	for hop in 0..hops {
		let next = kio::clock::timeout(TIMEOUT, accepts.recv())
			.await
			.unwrap_or_else(|_| panic!("hop {hop}: never redialed"))
			.expect("the servers stopped");
		waits.push(next - last - LIFE);
		last = next;
	}
	waits
}

/// Two servers that each outlive the initial backoff can still bounce the client between them
/// forever. The first move is a healthy migration; every return after it is a loop that waits
/// out the jittered backoff, between a quarter of a delay escalating to the cap and all of it. The
/// redirects are still honoured: a loop is something to slow down, not a failure.
///
/// On the simulator, so each session lives exactly [`LIFE`]: on the host clock a stalled
/// runtime stretches one past the cap, which rightly starts a new run of redirects.
#[test]
fn two_peers_redirecting_to_each_other_escalate_the_backoff() {
	for rotate in [false, true] {
		kio::clock::sim::run(async move {
			let network = Network::new(1);
			let backoff = bounced_backoff(Duration::from_millis(400), None);
			let (_connection, mut accepts) = ping_pong(&network, rotate, backoff).await;

			let delays = [0, 50, 100, 200, 400, 400].map(Duration::from_millis);
			let waits = redial_waits(&mut accepts, delays.len()).await;
			for (hop, (wait, delay)) in waits.into_iter().zip(delays).enumerate() {
				// The clean path's dial and handshake add only the simulator's per-step nanoseconds.
				assert!(
					wait >= delay / 4 && wait <= delay + Duration::from_micros(10),
					"rotate {rotate}, hop {hop}: waited {wait:?} against a {delay:?} backoff"
				);
			}
		});
	}
}

/// The retry window still ends a redirect loop. Without the loop guard it never would: every
/// hop is healthy and restarts the window.
#[test]
fn a_redirect_loop_stops_at_the_retry_window() {
	kio::clock::sim::run(async {
		let network = Network::new(1);
		let backoff = bounced_backoff(Duration::from_millis(400), Some(Duration::from_millis(300)));
		let (connection, mut accepts) = ping_pong(&network, false, backoff).await;
		let closed = async { connection.await?.closed().await };
		tokio::pin!(closed);
		for hop in 0.. {
			tokio::select! {
				res = &mut closed => {
					let err = res.expect_err("the loop ended without an error");
					assert!(
						matches!(&err, moq_tokio::Error::Reconnect(msg) if msg.contains("redirect loop")),
						"{err}"
					);
					return;
				}
				accept = accepts.recv() => {
					accept.expect("the servers stopped");
					assert!(hop < 10, "the loop never gave up");
				}
			}
		}
	});
}

/// Run `hops` migrations of a connection whose retry window is shorter than a session's
/// life. A healthy migration restarts the window, while any hop scored as a loop spends it
/// and ends the connection, so this fails on a backoff the hops should never take.
async fn migrates_without_backing_off(
	connection: moq_tokio::Connecting,
	accepts: &mut futures_channel::mpsc::UnboundedReceiver<Instant>,
	hops: usize,
) {
	tokio::select! {
		_ = redial_waits(accepts, hops) => {}
		res = async { connection.await?.closed().await } => panic!("a migration backed off: {res:?}"),
	}
}

/// A loop no faster than the capped delay already redials as slowly as the backoff would, so
/// each hop starts a new run and migrates at once.
#[test]
fn a_loop_no_faster_than_the_capped_delay_migrates_without_backing_off() {
	kio::clock::sim::run(async {
		let network = Network::new(1);
		// The cap is the initial delay, well under each session's life.
		let backoff = bounced_backoff(Duration::from_millis(50), Some(Duration::from_millis(60)));
		let (connection, mut accepts) = ping_pong(&network, false, backoff).await;
		migrates_without_backing_off(connection, &mut accepts, 6).await;
	});
}

/// A one-way rolling restart never revisits a server, and a GOAWAY back to the same place,
/// named or empty, is a restart rather than a move. None of them backs off.
#[test]
fn a_one_way_rolling_restart_migrates_without_backing_off() {
	kio::clock::sim::run(async {
		let network = Network::new(1);
		let [a, b, c] = [0, 1, 2].map(fleet_addr);
		let tls = identity();
		let server_a = Server::with_identity(&network, a, tls.clone()).await;
		let server_b = Server::with_identity(&network, b, tls.clone()).await;
		let server_c = Server::with_identity(&network, c, tls).await;
		let fingerprints = server_a.fingerprints.clone();
		let (log, mut accepts) = futures_channel::mpsc::unbounded();
		bounce(server_a, log.clone(), move |_| format!("moqt://{b}/"));
		bounce(server_b, log.clone(), move |_| format!("moqt://{c}/"));
		// The last server restarts in place, alternating a named URI and an empty one.
		bounce(server_c, log, move |n| match n % 2 {
			0 => format!("moqt://{c}/"),
			_ => String::new(),
		});

		let backoff = bounced_backoff(Duration::from_millis(400), Some(Duration::from_millis(60)));
		let connection = redialer(&network, &fingerprints, backoff, a);
		migrates_without_backing_off(connection, &mut accepts, 6).await;
	});
}

/// A viewer reads a group whole from one relay, then follows a GOAWAY to another that is still
/// pulling the same group over a slow link, and looks there for more of it. The next group makes
/// that second copy stale under the default budget, so its publisher resets it, which takes nothing
/// from the group the viewer has: it ends where the first relay closed it.
#[test]
fn a_migrated_viewer_keeps_a_group_the_next_relay_never_finished() {
	kio::clock::sim::run(async {
		/// More than a sender's first flight, so a reset still finds bytes to cancel.
		const LARGE: usize = 64_000;
		// The publisher reaches each relay from a host of its own, so only one path is slow.
		let [near, far] = [3, 4].map(|host| IpAddr::V4(Ipv4Addr::new(10, 0, 0, host)));
		let network = Network::new(1);
		let [a, b] = [0, 1].map(fleet_addr);
		let tls = identity();
		let mut first = Server::with_identity(&network, a, tls.clone()).await;
		let mut second = Server::with_identity(&network, b, tls).await;
		// A frame takes seconds to reach the second relay.
		network.path(SocketAddr::new(far, 4433), b, |path| {
			path.link.bottleneck = Some(Bottleneck::timed(LARGE as u64 / 4, TIMEOUT));
		});
		let fingerprints = first.fingerprints.clone();
		let client = |host| client(&network, host, &fingerprints, moq_tokio::Backoff::default());

		let published = moq_tokio::origin::spawn();
		let broadcast = published.route("live", Default::default()).expect("route");
		let info = track::Info::default().with_timescale(Timescale::MILLI);
		let track = broadcast.broadcast().create_track("video", info).expect("track");
		broadcast.announce().expect("announce");
		let append = |sequence: u64| {
			let timestamp = Timestamp::from_millis(sequence).unwrap();
			let group = track.append_group(Frame::new(timestamp, vec![sequence as u8; LARGE]));
			group.unwrap().finish().unwrap();
		};
		append(0);

		let mut held = Vec::new();
		for (host, address, server) in [(near, a, &mut first), (far, b, &mut second)] {
			let connection = client(host).with_publisher(&published).connect(server_url(address));
			held.push((connection, server.sessions.recv().await.expect("the server stopped")));
			announced(&server.origin).await;
		}
		let viewer = moq_tokio::origin::spawn();
		let _connection = client(CLIENT).with_subscriber(viewer.clone()).connect(server_url(a));
		let session = first.sessions.recv().await.expect("the first server stopped");
		announced(&viewer).await;
		let remote = viewer.consume().request("live", None).await.unwrap();
		let mut reader = remote.track("video").unwrap().subscribe(None).await.unwrap();
		let mut group = reader.recv_group().await.unwrap().expect("group 0");
		let frame = group.read_frame().await.unwrap().expect("a frame");
		assert_eq!(frame.payload.len(), LARGE);

		session
			.goaway(moq_net::goaway::Goaway::redirect(server_url(b).to_string()))
			.expect("send goaway");
		let _session = second.sessions.recv().await.expect("the second server stopped");
		// Long enough to move there and look, though not for the frame to arrive.
		kio::clock::sleep(Duration::from_millis(500)).await;
		let end = kio::clock::timeout(Duration::from_secs(1), group.read_frame()).await;
		assert!(end.is_err(), "the second relay's copy was not read: {end:?}");
		append(1);
		let end = kio::clock::timeout(TIMEOUT, group.read_frame())
			.await
			.expect("never ended");
		assert!(matches!(end, Ok(None)), "group 0 was read whole: {end:?}");
		let mut next = kio::clock::timeout(TIMEOUT, reader.recv_group())
			.await
			.expect("no next group")
			.unwrap()
			.expect("group 1");
		assert_eq!(next.start, 1);
		assert_eq!(next.read_frame().await.unwrap().expect("a frame").payload.len(), LARGE);
	});
}

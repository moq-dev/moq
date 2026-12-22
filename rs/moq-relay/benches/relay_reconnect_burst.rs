//! A relay crashing under a fleet of reconnecting clients, on kio's simulator: the relay and every
//! client bind simulated hosts, so each call replays one whole scenario (the fleet joining, the
//! crash, every client redialing under its default [`moq_tokio::Backoff`]) with no sockets and no
//! host clock.
//!
//! Each client publishes its own broadcast through the relay over a 1 Mbit/s access link with a
//! bufferbloated bottleneck queue each way. The fleet joins spread over a PING interval, as a
//! long-lived fleet's PINGs are, and every client must be serving before the crash. The relay then
//! goes silent mid-flight, releases its address, and after the outage a fresh relay with the same
//! identity binds it.
//! The call ends once the new relay serves every client's broadcast at once, so a client that never
//! came back, or dropped again, fails the call rather than reading as a fast recovery.
//!
//! Swept over fleet size, bottleneck queue depth, and how clients learn the relay is gone:
//!
//! - `idle`: the default. A restarted relay draws a fresh stateless reset key, so clients wait out
//!   their 10 s idle timeout, each at its own PING phase.
//! - `close`: the relay closes every connection as it goes down, so the whole fleet learns at once
//!   and only the redial jitter spreads the herd: the worst case for burst density. Redials that
//!   land in the outage wait on QUIC's handshake retransmission, which this exercises too, and
//!   `recovery_ms` includes the outage.
//!
//! Shared `listen.reset.secret` restart behavior is covered by the reset-secret integration tests.
//! This benchmark keeps its reconnect sweep on the default per-process reset key.
//!
//! Besides swole's own measures, each call reports in simulated time:
//!
//! - `detect_ms`: from the crash until the last client noticed it.
//! - `recovery_ms`: the longest any client took from noticing to serving again.
//! - `total_ms`: from the crash until every client serves again.
//! - `peak_handshakes_10ms`: the most handshakes the new relay accepted in one 10 ms window, each
//!   timed as its MoQ setup request arrives, when `accept` returns it and before admission.
//! - `handshakes`: every handshake the new relay accepted, at least one per client.
//! - `queue_drops`: datagrams the full bottleneck queues dropped from the crash on.
//!
//! The time it reports is the host time from the crash until every client serves again, so the
//! fleet joining stays out of it; swole's instruction and allocation counts cover the whole call.
//! Everything a call creates drops before it returns, so `retained_bytes` reads what a crashed
//! and recovered relay leaks.
//!
//! Every call replays the same seed, connection IDs included, so its simulated measures repeat
//! exactly; set `KIO_SIM_SEED` to run another. Fleets of 100, 1,000, and
//! 10,000 clients run by default, a 10,000-client call taking about half a minute and 4 GiB;
//! `RECONNECT_BURST_CLIENTS` replaces them with a comma-separated list, such as `100`.
//!
//! Set `RECONNECT_BURST_OUTAGE_MS=0` to restart immediately after shutdown instead of waiting
//! one second from the crash.
//!
//! Run with `cargo bench -p moq-relay --features test-support --bench relay_reconnect_burst`.

use std::{
	collections::HashMap,
	fmt,
	net::{IpAddr, Ipv4Addr, SocketAddr},
	time::Duration,
};

use futures::channel::mpsc;
use kio::clock::Instant;
use moq_relay::{Connection, auth, cluster};
use moq_tokio::{
	connection::Phase,
	quic::driver::sim::{Bottleneck, Network, udp},
};
use rand::RngExt as _;
use swole::{Counter, Iterations, bench};

/// The seed every call replays unless `KIO_SIM_SEED` names another.
const SEED: u64 = 1;
/// Where the relay serves.
const RELAY: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)), 443);
/// Where each client binds, on its own host.
const CLIENT_PORT: u16 = 4433;
/// The one-way latency of every access link, after any queueing.
const LATENCY: Duration = Duration::from_millis(20);
/// Each access link's rate each way, 1 Mbit/s: a relay's handshake flight outruns it.
const RATE: u64 = 125_000;
/// How long the fleet takes to join: the default PING interval, 3/10 of the 10 s idle timeout, so
/// each client's PINGs fall at its own phase of it, as a long-lived fleet's do.
const JOIN: Duration = Duration::from_secs(3);
/// How long the last client to join serves before the crash: past the default 1 s healthy bar, so
/// every client backs off as from a healthy session.
const SETTLE: Duration = Duration::from_secs(2);
/// How long the relay is down, as a supervisor restarting the process takes: longer than the
/// first redial waits, so early redials find no relay and retry their handshakes.
const DEFAULT_OUTAGE: Duration = Duration::from_secs(1);
/// The width of a handshake-rate window.
const WINDOW: Duration = Duration::from_millis(10);
/// How long a scenario may take, in simulated time, before it counts as stalled.
const TIMEOUT: Duration = Duration::from_secs(120);

/// Clients in the fleet, unless `RECONNECT_BURST_CLIENTS` names others.
const CLIENTS: [usize; 3] = [100, 1_000, 10_000];

/// How deep each access link's bottleneck queue is.
#[derive(Clone, Copy)]
enum Queue {
	/// 5 ms, under one full datagram at [`RATE`]: a burst of full datagrams tail-drops, and the dropped
	/// datagrams wait for QUIC's loss recovery.
	Shallow,
	/// 500 ms: a handshake flight queues whole and nothing drops.
	Deep,
}

impl Queue {
	fn depth(self) -> Duration {
		match self {
			Self::Shallow => Duration::from_millis(5),
			Self::Deep => Duration::from_millis(500),
		}
	}
}

/// How the fleet learns the relay is gone.
#[derive(Clone, Copy)]
enum Detect {
	/// A fresh reset key: each client waits out its idle timeout.
	Idle,
	/// The relay closes every connection as it goes down.
	Close,
}

#[derive(Clone, Copy)]
struct Case {
	clients: usize,
	queue: Queue,
	detect: Detect,
	outage: Duration,
}

impl fmt::Display for Case {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		let queue = match self.queue {
			Queue::Shallow => "shallow",
			Queue::Deep => "deep",
		};
		let detect = match self.detect {
			Detect::Idle => "idle",
			Detect::Close => "close",
		};
		write!(f, "{}-{queue}-{detect}", self.clients)?;
		if self.outage != DEFAULT_OUTAGE {
			write!(f, "-{}ms", self.outage.as_millis())?;
		}
		Ok(())
	}
}

fn cases() -> Vec<Case> {
	let clients = match std::env::var("RECONNECT_BURST_CLIENTS") {
		Ok(list) => list
			.split(',')
			.map(|n| n.trim().parse().expect("RECONNECT_BURST_CLIENTS lists client counts"))
			.collect(),
		Err(_) => CLIENTS.to_vec(),
	};
	let outage = match std::env::var("RECONNECT_BURST_OUTAGE_MS") {
		Ok(ms) => Duration::from_millis(ms.parse().expect("outage in milliseconds")),
		Err(std::env::VarError::NotPresent) => DEFAULT_OUTAGE,
		Err(err) => panic!("{err}"),
	};
	let mut cases = Vec::new();
	for clients in clients {
		for queue in [Queue::Shallow, Queue::Deep] {
			for detect in [Detect::Idle, Detect::Close] {
				cases.push(Case {
					clients,
					queue,
					detect,
					outage,
				});
			}
		}
	}
	cases
}

/// What a case's calls share, built once outside them.
struct Fixture {
	case: Case,
	seed: u64,
	/// The relay's identity, which survives its restart so the pinned fingerprint still matches.
	tls: moq_tokio::tls::Serve,
}

fn fixture(case: Case) -> Fixture {
	let seed = match std::env::var("KIO_SIM_SEED") {
		Ok(seed) => seed.parse().expect("KIO_SIM_SEED must be a u64"),
		Err(_) => SEED,
	};
	// Read the simulator's environment settings here rather than in a measured call.
	kio::clock::sim::run_seeded(seed, async {});
	let _ = rind_rustls::default_provider().install_default();
	let mut listen = moq_tokio::tls::Listen::default();
	listen.generate = vec!["localhost".into()];
	let tls = listen.load().expect("generate identity");
	Fixture { case, seed, tls }
}

/// One call's observations, in simulated time unless named otherwise.
struct Outcome {
	/// Host time from the crash until every client served again.
	elapsed: Duration,
	detect: Duration,
	recovery: Duration,
	total: Duration,
	peak_handshakes: u64,
	handshakes: u64,
	queue_drops: u64,
}

impl Outcome {
	fn report(&self) {
		static DETECT: Counter = Counter::new("detect_ms");
		static RECOVERY: Counter = Counter::new("recovery_ms");
		static TOTAL: Counter = Counter::new("total_ms");
		static PEAK: Counter = Counter::new("peak_handshakes_10ms");
		static HANDSHAKES: Counter = Counter::new("handshakes");
		static DROPS: Counter = Counter::new("queue_drops");
		DETECT.add(self.detect.as_millis() as u64);
		RECOVERY.add(self.recovery.as_millis() as u64);
		TOTAL.add(self.total.as_millis() as u64);
		PEAK.add(self.peak_handshakes);
		HANDSHAKES.add(self.handshakes);
		DROPS.add(self.queue_drops);
	}
}

/// `clients` clients publish through a relay that crashes and restarts; returns the host time
/// each recovery took, from the crash until every client served again.
#[bench(args = cases(), setup = fixture, items = |case: Case| case.clients)]
fn reconnect_burst(fixture: &Fixture, iterations: Iterations) -> Duration {
	let mut elapsed = Duration::ZERO;
	for _ in iterations {
		let outcome = simulate(fixture);
		outcome.report();
		elapsed += outcome.elapsed;
	}
	elapsed
}

fn simulate(fixture: &Fixture) -> Outcome {
	kio::clock::sim::run_seeded(fixture.seed, async {
		kio::clock::timeout(TIMEOUT, scenario(fixture))
			.await
			.unwrap_or_else(|_| panic!("{}: the scenario stalled", fixture.case))
	})
}

async fn scenario(fixture: &Fixture) -> Outcome {
	let case = fixture.case;
	// Keep link draws independent of kio's application RNG.
	let udp = udp::Network::new(fixture.seed ^ u64::from_le_bytes(*b"udp-path"));
	let network = Network::from_udp(udp.clone());
	let auth = public();

	let relay = Relay::start(&network, fixture, &auth).await;
	let ips: Vec<IpAddr> = (0..case.clients).map(client_ip).collect();
	for &ip in &ips {
		let client = SocketAddr::new(ip, CLIENT_PORT);
		for (from, to) in [(client, RELAY), (RELAY, client)] {
			network.path(from, to, |path| {
				path.latency = LATENCY;
				path.link.bottleneck = Some(Bottleneck::timed(RATE, case.queue.depth()));
			});
		}
	}

	// The fleet joins, each client after its own delay, and each reports when it first notices
	// its session is gone.
	let (noticed, mut notices) = mpsc::unbounded();
	for (n, &ip) in ips.iter().enumerate() {
		let delay = JOIN.mul_f64(kio::clock::rng().random::<f64>());
		let client = publish(&network, ip, n, &relay.fingerprints, delay, noticed.clone());
		// Each client runs until the simulation ends.
		drop(kio::clock::sim::spawn(client));
	}
	drop(noticed);
	relay.served(case.clients).await;
	kio::clock::sleep(SETTLE).await;
	assert!(
		notices.try_recv().is_err(),
		"{case}: a client lost its session before the crash"
	);

	// The crash. Measure the outage from the crash, including shutdown.
	let crashed = Instant::now();
	#[expect(
		clippy::disallowed_methods,
		clippy::disallowed_types,
		reason = "the bench times the recovery on the host clock"
	)]
	let host = std::time::Instant::now();
	let drops = udp.totals().queue_drops;
	let stop = async {
		match case.detect {
			Detect::Close => relay.stop().await,
			Detect::Idle => {
				// The relay goes silent: whatever it sends as it goes down never arrives.
				let cut = |loss| {
					for &ip in &ips {
						network.path(RELAY, SocketAddr::new(ip, CLIENT_PORT), |path| path.link.loss = loss);
					}
				};
				cut(1.0);
				relay.stop().await;
				cut(0.0);
			}
		}
	};
	stop.await;
	if !case.outage.is_zero() {
		let restart = crashed.saturating_add(case.outage);
		assert!(Instant::now() <= restart, "{case}: shutdown outlived the outage");
		kio::clock::sleep_until(restart).await;
	}
	let relay = Relay::start(&network, fixture, &auth).await;
	let served = relay.served(case.clients).await;
	#[expect(
		clippy::disallowed_methods,
		reason = "the bench times the recovery on the host clock"
	)]
	let elapsed = host.elapsed();

	// Every client noticed before it reconnected, and each notices once.
	let mut detected = HashMap::with_capacity(case.clients);
	while let Ok((n, at)) = notices.try_recv() {
		detected.insert(n, at);
	}
	assert_eq!(detected.len(), case.clients, "{case}: a client never noticed the crash");
	let detect = detected.values().map(|&at| at - crashed).max().expect("a client");
	let recovery = served.iter().map(|(n, &at)| at - detected[n]).max().expect("a client");
	let total = served.values().map(|&at| at - crashed).max().expect("a client");

	let accepts = relay.accepts();
	let mut windows: HashMap<u128, u64> = HashMap::new();
	for at in &accepts {
		*windows
			.entry((*at - crashed).as_nanos() / WINDOW.as_nanos())
			.or_default() += 1;
	}
	let queue_drops = udp.totals().queue_drops - drops;
	// Each queue depth must act as named, or its row measures the other regime.
	match case.queue {
		Queue::Shallow => assert!(queue_drops > 0, "{case}: the shallow queue never dropped"),
		Queue::Deep => assert_eq!(queue_drops, 0, "{case}: the deep queue dropped"),
	}

	Outcome {
		elapsed,
		detect,
		recovery,
		total,
		peak_handshakes: windows.values().copied().max().unwrap_or(0),
		handshakes: accepts.len() as u64,
		queue_drops,
	}
}

/// The `n`th client's host, each its own machine.
fn client_ip(n: usize) -> IpAddr {
	let n = u16::try_from(n).expect("client count");
	let [hi, lo] = n.to_be_bytes();
	IpAddr::V4(Ipv4Addr::new(10, 1, hi, lo))
}

/// Everything public to anyone.
fn public() -> auth::Auth {
	let mut config = auth::Config::default();
	config.public = vec![moq_auth::Prefix::all()];
	config
		.init("bench", &moq_tokio::tls::Connect::default(), false)
		.expect("auth init")
}

/// Client `n` on `ip`: after `delay`, publish its broadcast through the relay for good, sending
/// `noticed` the moment its first session stops serving.
fn publish(
	network: &Network,
	ip: IpAddr,
	n: usize,
	fingerprints: &[String],
	delay: Duration,
	noticed: mpsc::UnboundedSender<(usize, Instant)>,
) -> impl Future<Output = ()> + 'static {
	let mut config = moq_tokio::client::Config::default();
	config.connect.bind = Some(SocketAddr::new(ip, CLIENT_PORT));
	config.connect.tls.fingerprint = fingerprints.to_vec();
	config.sim = Some(moq_tokio::client::Sim::Host(network.host(ip)));
	async move {
		kio::clock::sleep(delay).await;
		let origin = moq_tokio::origin::spawn();
		let route = origin
			.route(format!("client/{n}"), moq_net::origin::RouteOptions::default())
			.expect("route");
		route.announce().expect("announce");

		let client = config.init().expect("init client").with_publisher(&origin);
		let url: url::Url = "moqt://localhost/".parse().unwrap();
		let addr = moq_tokio::connect::Addr::pinned(url, [RELAY]).expect("pinned");
		let connecting = client.connect(addr);
		let monitor = connecting.monitor();
		let _connection = connecting.await.expect("dial");

		let mut revision = 0;
		loop {
			let observation = monitor
				.lifecycle_changed(revision)
				.await
				.expect("the connection closed");
			revision = observation.lifecycle_revision;
			if !matches!(observation.phase, Phase::Connected { .. }) {
				let _ = noticed.unbounded_send((n, Instant::now()));
				break;
			}
		}
		// Keep publishing, reconnecting as it must.
		std::future::pending::<()>().await;
		drop(route);
	}
}

/// A relay serving on [`RELAY`], with a cluster of its own, as a restarted process has.
struct Relay {
	fingerprints: Vec<String>,
	cluster: cluster::Cluster,
	/// When `accept` returned each handshake, its MoQ setup request in.
	accepts: mpsc::UnboundedReceiver<Instant>,
	stop: futures::channel::oneshot::Sender<()>,
	stopped: futures::channel::oneshot::Receiver<()>,
}

impl Relay {
	async fn start(network: &Network, fixture: &Fixture, auth: &auth::Auth) -> Self {
		let (cluster, driver) = cluster::Cluster::new(cluster::Options::default()).expect("cluster init");
		drop(kio::clock::sim::spawn(async move {
			if let Err(err) = driver.run().await {
				panic!("cluster driver failed: {err:#}");
			}
		}));

		let mut config = moq_tokio::server::Config::default();
		config.listen.bind = Some(moq_tokio::listen::Bind::Addr(RELAY));
		config.tls = Some(fixture.tls.clone());
		config.sim = Some(network.host(RELAY.ip()));
		let mut listener = config.init().expect("init relay").listen().await.expect("listen");
		let fingerprints = listener.certificates().fingerprints();

		let (accepted, accepts) = mpsc::unbounded();
		let (stop, mut stopping) = futures::channel::oneshot::channel();
		let (done, stopped) = futures::channel::oneshot::channel();
		let (serving, auth) = (cluster.clone(), auth.clone());
		drop(kio::clock::sim::spawn(async move {
			// Each session runs on its own task, so a burst is accepted concurrently.
			let mut sessions = Vec::new();
			loop {
				futures::select_biased! {
					_ = stopping => break,
					request = futures::FutureExt::fuse(listener.accept()) => {
						let Ok(request) = request else { break };
						let _ = accepted.unbounded_send(Instant::now());
						let connection = Connection::new(request, serving.clone(), auth.clone());
						sessions.push(kio::clock::sim::spawn(connection.run()));
					}
				}
			}
			listener.close().await;
			// A crashed process's sessions go with it.
			for session in sessions {
				session.abort();
			}
			let _ = done.send(());
		}));
		Self {
			fingerprints,
			cluster,
			accepts,
			stop,
			stopped,
		}
	}

	/// Wait until the relay serves every one of `clients` clients' broadcasts at once, returning
	/// when each last became available.
	async fn served(&self, clients: usize) -> HashMap<usize, Instant> {
		use moq_net::origin::{RouteEvent, RouteKind};

		let mut routes = self.cluster.origin.consume().routes();
		let mut served = HashMap::with_capacity(clients);
		while served.len() < clients {
			let Some(RouteEvent { kind, announce, .. }) = routes.next().await else {
				panic!("the relay's origin closed");
			};
			let n: usize = announce
				.prefix
				.as_str()
				.strip_prefix("client/")
				.and_then(|n| n.parse().ok())
				.unwrap_or_else(|| panic!("an unexpected broadcast {}", announce.prefix));
			let available = match kind {
				RouteKind::Start | RouteKind::Update | RouteKind::Restart => announce.route.available(),
				RouteKind::End | RouteKind::Offline => false,
				other => panic!("an unexpected route change {other:?}"),
			};
			match available {
				true => {
					served.entry(n).or_insert_with(Instant::now);
				}
				false => {
					served.remove(&n);
				}
			}
		}
		served
	}

	/// Close every connection and release the address.
	async fn stop(self) {
		let _ = self.stop.send(());
		let _ = self.stopped.await;
	}

	/// When `accept` returned each handshake so far.
	fn accepts(mut self) -> Vec<Instant> {
		let mut accepts = Vec::new();
		while let Ok(at) = self.accepts.try_recv() {
			accepts.push(at);
		}
		accepts
	}
}

fn main() {
	swole::main();
}

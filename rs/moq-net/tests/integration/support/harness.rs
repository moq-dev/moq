//! Test harness that produces a connected `(client, server)` pair of
//! [`moq_net::Session`]s over the in-memory mock transport.
//!
//! The harness runs the full MoQ handshake (Client::connect + Server::accept)
//! over a [`super::mock::MockSession`] pair and spawns both protocol drivers, giving tests
//! two live sessions ready for pub/sub without any real QUIC or network I/O.

use std::sync::{
	Arc,
	atomic::{AtomicBool, AtomicUsize, Ordering},
};
use std::task::{Context, Poll, Wake, Waker};

use moq_net::{Client, Server, Session, Version, origin};

use super::mock::{MockSession, MockStats, create_mock_session_pair};

/// The current ambient instant.
pub fn now() -> moq_net::clock::Instant {
	kio::clock::now()
}

/// Run a protocol driver in the background: on `kio::clock`'s sim in tests, on tokio in
/// the benches.
pub fn spawn<D: moq_net::clock::Driver + Send + Unpin + 'static>(mut driver: D) {
	match kio::clock::sim::is_running() {
		true => drop(kio::clock::sim::spawn(kio::clock::drive(move |now, waiter| {
			moq_net::clock::Driver::poll(&mut driver, now, waiter)
		}))),
		false => drop(tokio::spawn(moq_net::clock::run(driver))),
	}
}

/// Server driver work done in polls a wake caused. `KIO_SIM_PROBE=1` polls a stalled task once
/// more before time moves, and the driver works in that poll as in any other; counting only
/// woken polls keeps the probe out of the numbers while every timer or channel wake still counts.
#[derive(Clone, Default)]
pub struct DriverWork {
	polls: kio::Shared<usize>,
	stats_reads: Arc<AtomicUsize>,
	// Set by a wake and taken by the next task poll.
	woken: Arc<AtomicBool>,
	// Whether the task poll in progress was woken, so every driver poll inside it counts.
	active: Arc<AtomicBool>,
}

impl DriverWork {
	/// Driver polls a wake caused.
	pub fn polls(&self) -> usize {
		*self.polls.read()
	}

	/// Wait for a driver poll to make a condition true, without advancing simulated time.
	pub async fn at_this_instant(&self, ready: impl Fn() -> bool) {
		let at = now();
		drop(
			self.polls
				.wait(|_| {
					let done = ready();
					assert_eq!(now(), at, "driver missed the deadline");
					if done { Poll::Ready(()) } else { Poll::Pending }
				})
				.await,
		);
	}

	/// Transport stats reads made inside those polls.
	pub fn stats_reads(&self) -> usize {
		self.stats_reads.load(Ordering::Relaxed)
	}
}

/// A waker that flags its task as woken before waking it.
struct Flag {
	woken: Arc<AtomicBool>,
	inner: Waker,
}

impl Wake for Flag {
	fn wake(self: Arc<Self>) {
		self.wake_by_ref();
	}

	fn wake_by_ref(self: &Arc<Self>) {
		self.woken.store(true, Ordering::Relaxed);
		self.inner.wake_by_ref();
	}
}

/// Run the server's [`Controlled`] driver on the sim, marking which task polls a wake caused.
fn spawn_measured<D: moq_net::clock::Driver + Send + Unpin + 'static>(mut driver: Controlled<D>, work: DriverWork) {
	assert!(kio::clock::sim::is_running(), "server_work measures sim runs only");
	// The first poll runs the handshake's work, so it counts.
	work.woken.store(true, Ordering::Relaxed);
	let mut inner = Box::pin(kio::clock::drive(move |now, waiter| {
		moq_net::clock::Driver::poll(&mut driver, now, waiter)
	}));
	// Reused while the task's waker is unchanged: a fresh waker per poll would look like a new
	// task to `will_wake` and stack duplicate registrations, each a wake of its own.
	let mut wakers: Option<(Waker, Waker)> = None;
	drop(kio::clock::sim::spawn(std::future::poll_fn(move |cx| {
		let flag = match &wakers {
			Some((task, flag)) if task.will_wake(cx.waker()) => flag.clone(),
			_ => {
				let flag = Waker::from(Arc::new(Flag {
					woken: work.woken.clone(),
					inner: cx.waker().clone(),
				}));
				wakers = Some((cx.waker().clone(), flag.clone()));
				flag
			}
		};
		work.active
			.store(work.woken.swap(false, Ordering::Relaxed), Ordering::Relaxed);
		let result = inner.as_mut().poll(&mut Context::from_waker(&flag));
		work.active.store(false, Ordering::Relaxed);
		result
	})));
}

struct Controlled<D> {
	driver: D,
	work: Option<(DriverWork, MockSession)>,
	gate: Option<kio::Consumer<bool>>,
}

impl<D: moq_net::clock::Driver> moq_net::clock::Driver for Controlled<D> {
	fn poll(
		&mut self,
		now: moq_net::clock::Instant,
		waiter: &kio::Waiter,
	) -> Result<Option<moq_net::clock::Instant>, moq_net::Error> {
		if let Some(gate) = &self.gate
			&& gate
				.poll(waiter, |open| if **open { Poll::Ready(()) } else { Poll::Pending })
				.is_pending()
		{
			return Ok(None);
		}
		let Some((work, transport)) = self
			.work
			.as_ref()
			.filter(|(work, _)| work.active.load(Ordering::Relaxed))
		else {
			return self.driver.poll(now, waiter);
		};
		let reads = transport.stats_reads();
		let result = self.driver.poll(now, waiter);
		*work.polls.lock() += 1;
		work.stats_reads
			.fetch_add(transport.stats_reads() - reads, Ordering::Relaxed);
		result
	}
}

/// Wait for a subscription to reach `track`. Demand alone does not say one has: on
/// moq-lite 05 and later a TRACK stream is demand before its SUBSCRIBE arrives.
pub async fn subscribed(track: &moq_net::track::Producer) {
	let mut track = track.clone();
	while track.subscription_changed().await.expect("track open").is_none() {}
}

/// Options for [`connect_mock`].
pub struct MockConnectOptions {
	/// The MoQ version to negotiate (determines the ALPN protocol string).
	pub version: Version,
	/// In-memory stream flow-control settings; ALPN comes from `version`.
	pub transport: moq_net::transport::memory::Config,
	/// Origin whose broadcasts the client publishes to the server.
	pub client_publish: Option<origin::Consumer>,
	/// Origin the client inserts remote broadcasts into.
	pub client_subscribe: Option<origin::Producer>,
	/// Origin whose broadcasts the server publishes to the client.
	pub server_publish: Option<origin::Consumer>,
	/// Origin the server inserts remote broadcasts into.
	pub server_subscribe: Option<origin::Producer>,
	/// One-way delay for stream data in each direction.
	pub latency: std::time::Duration,
	/// What the client may make the server's session hold, when not the default.
	pub server_limits: Option<moq_net::session::Limits>,
	/// The extensions the client offers.
	pub client_extensions: Extensions,
	/// The extensions the server offers.
	pub server_extensions: Extensions,
	/// The price the client puts on the link, when not the default.
	pub cost: Option<u64>,
	/// The price the server puts on the link, when not the default.
	pub server_cost: Option<u64>,
	/// What both transports report as their connection statistics.
	pub stats: MockStats,
	/// Whether both transports have a sender that probes up to a target.
	pub probe: bool,
	/// The context the client records under.
	pub client_stats: moq_net::stats::Session,
	/// The context the server records under.
	pub server_stats: moq_net::stats::Session,
	/// The allocator the server's session shares, when not one of its own.
	pub server_allocator: Option<moq_net::bandwidth::Allocator>,
	/// Count the server driver's woken work into this when supplied.
	pub server_work: Option<DriverWork>,
	/// Hold an announcement stream over the client's whole subscribe origin for
	/// the pair's lifetime, so the client asks the server about everything it may,
	/// the way a reader listing everything would. Clear it to test discovery
	/// following the readers.
	pub client_discovers_all: bool,
	/// Pause the receiving driver while its transport keeps delivering data.
	pub server_gate: Option<kio::Consumer<bool>>,
	/// What the client advertises as its implementation, when not the default.
	pub client_implementation: Option<String>,
	/// What the server advertises as its implementation, when not the default.
	pub server_implementation: Option<String>,
	/// Run a moq-lite-07 session as the MoQ service of a Kixel link, whose data plane is the same.
	/// [`over_links`] sets it for a whole test.
	pub link: bool,
}

impl MockConnectOptions {
	/// Create options for the given version with no origins attached.
	pub fn new(version: Version) -> Self {
		Self {
			version,
			transport: Default::default(),
			client_publish: None,
			client_subscribe: None,
			server_publish: None,
			server_subscribe: None,
			latency: std::time::Duration::ZERO,
			server_limits: None,
			client_extensions: Default::default(),
			server_extensions: Default::default(),
			cost: None,
			server_cost: None,
			stats: MockStats::default(),
			probe: false,
			client_stats: Default::default(),
			server_stats: Default::default(),
			server_allocator: None,
			server_work: None,
			client_discovers_all: true,
			server_gate: None,
			client_implementation: None,
			server_implementation: None,
			link: LINKS.get().is_some(),
		}
	}
}

thread_local! {
	/// How many links [`over_links`] opened, while it runs a test.
	static LINKS: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

/// Run `test`, whose moq-lite-07 sessions run over Kixel links. Panics if it opened none.
pub fn over_links(test: fn()) {
	LINKS.set(Some(0));
	test();
	assert_ne!(LINKS.take(), Some(0), "the test opened no link");
}

/// The SETUP extensions a side offers, which moq-net sets only through hidden doors.
#[derive(Clone, Copy, Debug)]
pub struct Extensions {
	/// MoQ Solicit, which every session offers: off acts as a moq-transport peer without it.
	pub solicit: bool,
	/// The `ietf` extension, which only moq-relay offers.
	pub ietf: bool,
}

impl Default for Extensions {
	fn default() -> Self {
		Self {
			solicit: true,
			ietf: false,
		}
	}
}

/// A connected mock pair. Both protocol drivers run on spawned tasks for the
/// lifetime of their session.
pub struct MockPair {
	pub client: Session,
	pub server: Session,
	/// The client's end of the mock transport, for steering delivery.
	pub client_transport: MockSession,
	/// The server's end of the mock transport, for steering delivery.
	pub server_transport: MockSession,
	/// See [`MockConnectOptions::client_discovers_all`].
	pub client_discovery: Option<moq_net::origin::Routes>,
}

/// Run the MoQ handshake over the mock transport, returning connected sessions.
///
/// Both sides negotiate the version via ALPN (the mock reports the protocol
/// string matching the requested version), mirroring a real QUIC transport
/// where ALPN selects the wire format before the connection starts.
///
/// # Panics
///
/// Panics if the handshake fails on either side (test-only code).
pub async fn connect_mock(opts: MockConnectOptions) -> MockPair {
	if opts.link && opts.version.to_string() == "moq-lite-07" {
		return connect_link(opts).await;
	}
	let protocol = opts.version.alpn();
	let mut transport = opts.transport;
	transport.protocol = Some(protocol.to_string());
	let (client_transport, server_transport) = create_mock_session_pair(transport);
	client_transport.set_latency(opts.latency);
	client_transport.set_stats(opts.stats);
	server_transport.set_stats(opts.stats);
	client_transport.set_probe(opts.probe);
	server_transport.set_probe(opts.probe);
	let transports = (client_transport.clone(), server_transport.clone());

	let mut client = Client::new()
		.with_stats(opts.client_stats)
		.with_versions(opts.version.into())
		.with_solicit(opts.client_extensions.solicit)
		.with_ietf(opts.client_extensions.ietf);
	if let Some(cost) = opts.cost {
		client = client.with_cost(cost);
	}
	if let Some(implementation) = opts.client_implementation {
		client = client.with_implementation(implementation);
	}
	if let Some(publish) = &opts.client_publish {
		client = client.with_publisher(publish.clone());
	}
	let client_discovery = opts
		.client_subscribe
		.as_ref()
		.filter(|_| opts.client_discovers_all)
		.map(|subscribe| subscribe.consume().routes());
	if let Some(subscribe) = opts.client_subscribe {
		client = client.with_subscriber(subscribe);
	}

	let mut server = Server::new()
		.with_stats(opts.server_stats)
		.with_versions(opts.version.into())
		.with_solicit(opts.server_extensions.solicit)
		.with_ietf(opts.server_extensions.ietf);
	if let Some(allocator) = &opts.server_allocator {
		server = server.with_allocator(allocator.clone());
	}
	if let Some(publish) = &opts.server_publish {
		server = server.with_publisher(publish.clone());
	}
	if let Some(subscribe) = opts.server_subscribe {
		server = server.with_subscriber(subscribe);
	}
	if let Some(limits) = opts.server_limits {
		server = server.with_limits(limits);
	}
	if let Some(implementation) = opts.server_implementation {
		server = server.with_implementation(implementation);
	}
	if let Some(cost) = opts.server_cost {
		server = server.with_cost(cost);
	}

	// Run both handshakes concurrently and spawn each side's driver
	// the moment its handshake resolves: on moq-transport the server's accept blocks
	// on the client's SETUP, which only reaches the wire once the client's
	// machine is polled (and vice versa for the server's own SETUP).
	let client_fut = async {
		let (session, driver) = client
			.connect(now(), client_transport)
			.await
			.expect("client handshake failed");
		spawn(driver);
		session
	};
	let server_fut = async {
		let (session, driver) = server
			.accept(now(), server_transport)
			.await
			.expect("server handshake failed");
		let controlled = Controlled {
			driver,
			work: opts.server_work.clone().map(|work| (work, transports.1.clone())),
			gate: opts.server_gate,
		};
		match opts.server_work {
			Some(work) => spawn_measured(controlled, work),
			None => spawn(controlled),
		}
		session
	};
	let (client_session, server_session) = futures_util::future::join(client_fut, server_fut).await;

	MockPair {
		client: client_session,
		server: server_session,
		client_transport: transports.0,
		server_transport: transports.1,
		client_discovery,
	}
}

/// [`connect_mock`] with the session as the MoQ service of a link.
async fn connect_link(opts: MockConnectOptions) -> MockPair {
	use kixel_net::link;

	LINKS.set(LINKS.get().map(|links| links + 1));
	let mut transport = opts.transport;
	transport.protocol = Some(kixel_net::ALPN.to_string());
	let (client_transport, server_transport) = create_mock_session_pair(transport);
	client_transport.set_latency(opts.latency);
	for transport in [&client_transport, &server_transport] {
		transport.set_stats(opts.stats);
		transport.set_probe(opts.probe);
	}

	let config = |moq: &moq_net::link::Service, cost: Option<u64>| {
		(moq.config().expect("a link expresses the handles")).with_cost(cost.unwrap_or(1))
	};
	let service = |publish: Option<origin::Consumer>,
	               subscribe: Option<origin::Producer>,
	               stats,
	               implementation: Option<String>| {
		let mut moq = moq_net::link::Service::new().with_stats(stats);
		if let Some(implementation) = implementation {
			moq = moq.with_implementation(implementation);
		}
		if let Some(publish) = publish {
			moq = moq.with_publisher(publish);
		}
		if let Some(subscribe) = subscribe {
			moq = moq.with_subscriber(subscribe);
		}
		moq
	};
	let client_discovery = (opts.client_subscribe.as_ref())
		.filter(|_| opts.client_discovers_all)
		.map(|subscribe| subscribe.consume().routes());
	let near = service(
		opts.client_publish,
		opts.client_subscribe,
		opts.client_stats,
		opts.client_implementation,
	);
	let mut far = service(
		opts.server_publish,
		opts.server_subscribe,
		opts.server_stats,
		opts.server_implementation,
	);
	if let Some(limits) = opts.server_limits {
		far = far.with_limits(limits);
	}

	// Each end declares what the other adds, where a session takes what each adds itself: the
	// dialer's price goes for both, unless the server has its own.
	let near_config = config(&near, opts.server_cost.or(opts.cost));
	let (near_link, driver) = link::connect(client_transport.clone(), near_config, now()).expect("link");
	spawn(LinkDriver(driver));
	let (client, driver) = near.start(&near_link, now()).expect("start");
	spawn(driver);

	let mut accept = link::Accept::new(server_transport.clone());
	let request = accept.request().await.expect("link request");
	let far_config = config(&far, opts.cost.or(opts.server_cost));
	let (far_link, driver) = request.ok(far_config, now()).expect("link");
	// A paused process pauses both.
	spawn(Controlled {
		driver: LinkDriver(driver),
		work: None,
		gate: opts.server_gate.clone(),
	});
	let (server, driver) = far.start(&far_link, now()).expect("start");
	let controlled = Controlled {
		driver,
		work: (opts.server_work.clone()).map(|work| (work, server_transport.clone())),
		gate: opts.server_gate,
	};
	match opts.server_work {
		Some(work) => spawn_measured(controlled, work),
		None => spawn(controlled),
	}

	MockPair {
		client,
		server,
		client_transport,
		server_transport,
		client_discovery,
	}
}

/// A link's driver, run as a session's is.
struct LinkDriver(kixel_net::link::Driver<MockSession>);

impl moq_net::clock::Driver for LinkDriver {
	fn poll(
		&mut self,
		now: moq_net::clock::Instant,
		waiter: &kio::Waiter,
	) -> Result<Option<moq_net::clock::Instant>, moq_net::Error> {
		self.0.poll(now, waiter).map_err(|_| moq_net::Error::Closed)
	}
}

/// Peer two relays the way `moq-relay`'s cluster does: one session, both directions.
pub async fn peer(version: Version, a: &origin::Producer, b: &origin::Producer) -> MockPair {
	peer_with_latency(version, a, b, std::time::Duration::ZERO).await
}

/// [`peer`] over a link with a one-way `latency`.
pub async fn peer_with_latency(
	version: Version,
	a: &origin::Producer,
	b: &origin::Producer,
	latency: std::time::Duration,
) -> MockPair {
	let a = a.clone().with_link(moq_net::origin::Link::Peer);
	let b = b.clone().with_link(moq_net::origin::Link::Peer);
	let mut options = MockConnectOptions::new(version);
	options.client_publish = Some(a.consume().with_hidden(true));
	options.client_subscribe = Some(a);
	options.server_publish = Some(b.consume().with_hidden(true));
	options.server_subscribe = Some(b);
	options.latency = latency;
	connect_mock(options).await
}

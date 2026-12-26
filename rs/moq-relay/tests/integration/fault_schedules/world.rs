//! The simulated network and its relays, and the faults that hit them.

use std::{
	cell::RefCell,
	collections::BTreeMap,
	net::{IpAddr, Ipv4Addr, SocketAddr},
	rc::Rc,
	time::Duration,
};

use futures_channel::oneshot;
use kio::clock::Instant;
use moq_net::cache::PoolWeak;
use moq_relay::{auth, cluster};
use moq_tokio::quic::driver::sim::{Bottleneck, Network, Path};

use super::{
	CACHE, COLLAPSED, EVENTS, HEALTHY, IDLE, PING, QUEUE,
	client::{Slot, Stop},
	ledger::Ledger,
	schedule::{Case, Client, Fault, Kind, Link, ROLES},
};
use crate::memory;

const PORT: u16 = 443;
/// Where each client binds, on a host of its own.
const CLIENT_PORT: u16 = 4433;

/// What the relays' links to each other run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Mesh {
	/// moq-lite-07, as a relay's default configuration does.
	Lite07,
	/// Kixel links, once every relay enables them.
	Kixel,
}

impl Mesh {
	/// The protocol its links negotiate.
	pub fn protocol(self) -> &'static str {
		match self {
			Self::Lite07 => "moq-lite-07",
			Self::Kixel => kixel_net::ALPN,
		}
	}
}

/// Everything one case runs on.
pub struct World {
	mesh: Mesh,
	pub case: Case,
	/// The case's faults as they turned out: a relay frees its address only once its
	/// connections close, which a stretched round trip takes past the fault's end.
	faults: RefCell<Vec<Fault>>,
	pub ledger: Ledger,
	network: Network,
	tls: moq_tokio::tls::Serve,
	auth: auth::Auth,
	/// Each relay, `None` while it is down.
	relays: RefCell<Vec<Option<Relay>>>,
	/// The cache of every relay that ever ran, which must go with it.
	pools: RefCell<Vec<PoolWeak>>,
	impaired: RefCell<Impaired>,
	pub slots: RefCell<BTreeMap<Client, Slot>>,
	/// Clients that ever joined, so each binds a host of its own.
	joined: RefCell<u16>,
}

/// The faults each link and relay is under now, counted, since they may overlap.
#[derive(Default)]
struct Impaired {
	cut: BTreeMap<Link, usize>,
	collapsed: BTreeMap<Link, usize>,
	/// Relays that hear and say nothing.
	dark: BTreeMap<usize, usize>,
}

/// What a relay holds for its clients and peers, which returns to where it was once they leave.
#[derive(Debug, PartialEq, Eq)]
pub struct Tables {
	routes: Vec<String>,
	sessions: u64,
	/// Live announces, broadcasts, and subscriptions, both ways.
	announces: u64,
	broadcasts: u64,
	/// Subscriptions it holds upstream, and serves.
	upstream: u64,
	downstream: u64,
	/// Sessions holding a subscription.
	subscribers: Option<u64>,
	cached: u64,
}

impl Tables {
	/// Whether what `after` holds over `before` is a routing loop alone: relays without a route
	/// serving each other every subscription they hold.
	pub fn looped(before: &[Self], after: &[Self]) -> bool {
		let grew = |count: fn(&Self) -> u64| {
			let total = |tables: &[Self]| tables.iter().map(count).sum::<u64>();
			total(after).saturating_sub(total(before))
		};
		let settled = |tables: &Self| (tables.routes.clone(), tables.sessions, tables.announces);
		let upstream = grew(|tables| tables.upstream);
		before.iter().map(settled).eq(after.iter().map(settled))
			&& upstream > 1
			&& upstream == grew(|tables| tables.downstream)
	}

	/// Whether a [`looped`](Self::looped) loop runs through all three relays, each without a route
	/// and serving as many subscriptions as every one of them holds. Loops between two relays
	/// never balance so: they leave the third out, or share one relay that holds more.
	pub fn ringed(before: &[Self], after: &[Self]) -> bool {
		let held = after[0].upstream;
		after.len() == 3
			&& Self::looped(before, after)
			&& after.iter().all(|tables| {
				tables.routes.is_empty()
					&& tables.announces == 0
					&& tables.upstream == held
					&& tables.downstream == held
			})
	}
}

/// Only a loop through all three relays is the known one: loops between two still fail a sweep.
#[test]
fn a_ring_is_no_loop_between_two_relays() {
	// Each relay's subscriptions, upstream and downstream.
	let tables = |held: &[(u64, u64)]| -> Vec<Tables> {
		held.iter()
			.map(|&(upstream, downstream)| Tables {
				routes: Vec::new(),
				sessions: 2,
				announces: 0,
				broadcasts: upstream,
				upstream,
				downstream,
				subscribers: Some(downstream),
				cached: 0,
			})
			.collect()
	};
	for (held, ringed) in [
		(&[(1, 1), (1, 1), (1, 1)][..], true),
		(&[(2, 2), (2, 2), (2, 2)], true),
		(&[(1, 1), (1, 1)], false),
		(&[(1, 1), (0, 0), (1, 1)], false),
		// Two loops sharing a relay, then a loop with a reader hanging off it.
		(&[(1, 1), (2, 2), (1, 1)], false),
		(&[(1, 1), (1, 2), (1, 0)], false),
	] {
		let (before, after) = (tables(&vec![(0, 0); held.len()]), tables(held));
		assert!(Tables::looped(&before, &after), "{held:?}");
		assert_eq!(Tables::ringed(&before, &after), ringed, "{held:?}");
	}
}

impl World {
	/// A mesh of the case's relays, each path at its healthy rate, with no clients yet.
	pub async fn start(mesh: Mesh, case: Case) -> Rc<Self> {
		let relays = case.relays;
		let world = Rc::new(Self {
			mesh,
			faults: RefCell::new(case.faults.clone()),
			case,
			ledger: Ledger::default(),
			network: Network::new(kio::clock::seed()),
			tls: identity(),
			auth: memory::public(&[""], &[], &[]),
			relays: RefCell::new((0..relays).map(|_| None).collect()),
			pools: Default::default(),
			impaired: Default::default(),
			slots: Default::default(),
			joined: Default::default(),
		});
		for a in 0..relays {
			for b in a + 1..relays {
				world.connect(relay_addr(a), relay_addr(b));
			}
		}
		for relay in 0..relays {
			world.start_relay(relay).await;
		}
		world
	}

	/// The case, with each fault that healed lasting as long as it did.
	pub fn happened(&self) -> Case {
		Case {
			faults: self.faults.borrow().clone(),
			..self.case.clone()
		}
	}

	/// Inject fault `index` when it is due, then heal it.
	pub async fn inject(self: Rc<Self>, index: usize) {
		let fault = self.case.faults[index];
		sleep_until(fault.start()).await;
		tracing::info!(target: EVENTS, ?fault, "start");
		self.fault(index, fault).await;
		tracing::info!(target: EVENTS, ?fault, "healed");
		let ended = now().max(fault.end()) - fault.start();
		self.faults.borrow_mut()[index].lasts = ended.as_nanos().div_ceil(1_000_000) as u64;
	}

	async fn fault(self: &Rc<Self>, index: usize, fault: Fault) {
		match fault.kind {
			Kind::Partition(link) => {
				self.impair(link, |faults| &mut faults.cut, 1);
				sleep_until(fault.end()).await;
				self.impair(link, |faults| &mut faults.cut, -1);
				kio::sim_sometimes!(
					fault.end() - fault.start() < IDLE,
					"a partition healed before the idle timeout"
				);
				kio::sim_sometimes!(
					fault.end() - fault.start() > IDLE,
					"a partition outlived the idle timeout"
				);
			}
			Kind::Collapse(link) => {
				// A client may be replaced meanwhile, on a path of its own.
				let ends = self.ends(link);
				let before = self.dropped(ends);
				self.impair(link, |faults| &mut faults.collapsed, 1);
				sleep_until(fault.end()).await;
				self.impair(link, |faults| &mut faults.collapsed, -1);
				let after = self.dropped(ends);
				let full = self.fills(index);
				for (way, media) in self.case.carries(link).into_iter().enumerate() {
					let dropped = after[way] - before[way];
					kio::sim_sometimes!(dropped > 0, "a collapsed link overflowed its queue");
					kio::sim_always!(
						!media || !full || dropped > 0,
						"a collapse overflows its queue",
						"{fault:?} dropped {dropped} datagrams"
					);
				}
			}
			Kind::Restart(relay) => {
				// Already down: the restart under way covers this one too.
				let Some(running) = self.relays.borrow_mut()[relay].take() else {
					return;
				};
				self.darken(relay, 1);
				running.stop().await;
				sleep_until(fault.end()).await;
				self.darken(relay, -1);
				self.start_relay(relay).await;
				kio::sim_sometimes!("a relay restarted");
			}
			Kind::Vanish(client) => {
				// Already gone: its replacement is on its way.
				let Some(slot) = self.slots.borrow_mut().remove(&client) else {
					return;
				};
				self.cut(slot.addr, relay_addr(self.case.relay(client)), true);
				slot.stop(Stop::Vanish).await;
				sleep_until(fault.end()).await;
				self.join(client);
				kio::sim_sometimes!("a client was replaced");
			}
		}
	}

	/// Whether a fault so far may have ended a session: any but a collapse, which only slows one.
	pub fn severed(&self) -> bool {
		self.case
			.faults
			.iter()
			.any(|fault| fault.start() <= now() && !matches!(fault.kind, Kind::Collapse(_)))
	}

	/// Whether the collapse `index` alone hits a flow for long enough that media must overrun
	/// its queue: a second of media, less what the queue holds and the link serves meanwhile.
	fn fills(&self, index: usize) -> bool {
		let fault = &self.case.faults[index];
		fault.end() - fault.start() >= Duration::from_secs(2)
			&& self.relays.borrow().iter().all(Option::is_some)
			&& !self.happened().masked(index)
	}

	/// The datagrams tail-dropped so far each way between `ends`.
	fn dropped(&self, ends: Option<(SocketAddr, SocketAddr)>) -> [u64; 2] {
		let Some((a, b)) = ends else { return [0; 2] };
		[(a, b), (b, a)].map(|(from, to)| {
			self.network.path(from, to, |path| {
				path.link.bottleneck.as_ref().expect("a bottleneck").stats.dropped
			})
		})
	}

	/// Give `client`'s slot a client on a host of its own.
	pub fn join(self: &Rc<Self>, client: Client) {
		let host = {
			let mut joined = self.joined.borrow_mut();
			*joined += 1;
			*joined
		};
		let [hi, lo] = host.to_be_bytes();
		let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 1, hi, lo)), CLIENT_PORT);
		self.connect(addr, relay_addr(self.case.relay(client)));
		tracing::info!(target: EVENTS, ?client, %addr, "join");
		let slot = Slot::start(self.clone(), client, addr);
		self.slots.borrow_mut().insert(client, slot);
		self.apply(Link::Client(client));
	}

	/// A dialer for `client`'s relay from `addr`, and that relay's URL.
	pub fn dialer(&self, client: Client, addr: SocketAddr) -> (moq_tokio::Client, url::Url) {
		let mut config = moq_tokio::client::Config::default();
		config.connect = self.dial();
		config.connect.bind = Some(addr);
		config.quic = quic();
		config.sim = Some(moq_tokio::client::Sim::Host(self.network.host(addr.ip())));
		let url = format!("moqt://{}/", relay_addr(self.case.relay(client)));
		(config.init().expect("init client"), url.parse().unwrap())
	}

	/// What each relay holds now. Every relay is up.
	pub fn tables(&self) -> Vec<Tables> {
		let relays = self.relays.borrow();
		relays
			.iter()
			.map(|relay| relay.as_ref().expect("up").tables())
			.collect()
	}

	/// The protocol of each session every relay serves.
	pub fn protocols(&self) -> Vec<String> {
		let relays = self.relays.borrow();
		(relays.iter().flatten())
			.flat_map(|relay| relay.sessions.list(&Default::default()))
			.map(|session| session.alpn.expect("QUIC negotiates one"))
			.collect()
	}

	/// Stop every relay, and require each that ever ran to have let go of its cache.
	pub async fn stop(&self) {
		let relays: Vec<_> = self.relays.borrow_mut().iter_mut().filter_map(Option::take).collect();
		futures_util::future::join_all(relays.into_iter().map(Relay::stop)).await;
	}

	/// The relays, of all that ever ran, whose cache something still holds.
	pub fn held(&self) -> usize {
		self.pools
			.borrow()
			.iter()
			.filter(|pool| pool.upgrade().is_some())
			.count()
	}

	/// The dial settings every client and peer uses. Retries never give up, but a dial does: a
	/// handshake's probes back off without bound, so one begun into a fault outlasts it by as
	/// long again.
	fn dial(&self) -> moq_tokio::connect::Config {
		let mut connect = moq_tokio::connect::Config::default();
		connect.timeout = Some(IDLE.into());
		connect.tls.fingerprint = self.tls.certificates().fingerprints();
		connect.backoff.initial = Some(Duration::from_millis(50).into());
		connect.backoff.max = Some(Duration::from_millis(200).into());
		connect
	}

	async fn start_relay(&self, index: usize) {
		let relay = Relay::start(self, index).await;
		self.pools.borrow_mut().push(relay.pool.downgrade());
		self.relays.borrow_mut()[index] = Some(relay);
	}

	/// Open a healthy path both ways between `a` and `b`.
	fn connect(&self, a: SocketAddr, b: SocketAddr) {
		for (from, to) in [(a, b), (b, a)] {
			self.network.path(from, to, |path| {
				*path = Path::default();
				path.latency = Duration::from_millis(self.case.latency);
				path.link.bottleneck = Some(Bottleneck::timed(HEALTHY, QUEUE));
			});
		}
	}

	fn cut(&self, a: SocketAddr, b: SocketAddr, cut: bool) {
		for (from, to) in [(a, b), (b, a)] {
			self.network
				.path(from, to, |path| path.link.loss = if cut { 1.0 } else { 0.0 });
		}
	}

	/// The addresses `link` joins, or `None` while its client is gone.
	fn ends(&self, link: Link) -> Option<(SocketAddr, SocketAddr)> {
		Some(match link {
			Link::Peer(a, b) => (relay_addr(a), relay_addr(b)),
			Link::Client(client) => (
				self.slots.borrow().get(&client)?.addr,
				relay_addr(self.case.relay(client)),
			),
		})
	}

	fn impair(&self, link: Link, which: impl Fn(&mut Impaired) -> &mut BTreeMap<Link, usize>, by: isize) {
		{
			let mut impaired = self.impaired.borrow_mut();
			let count = which(&mut impaired).entry(link).or_default();
			*count = count.checked_add_signed(by).expect("a fault heals once");
		}
		self.apply(link);
	}

	fn darken(&self, relay: usize, by: isize) {
		{
			let mut impaired = self.impaired.borrow_mut();
			let count = impaired.dark.entry(relay).or_default();
			*count = count.checked_add_signed(by).expect("a relay returns once");
		}
		let peers = (0..self.case.relays)
			.filter(|&peer| peer != relay)
			.map(|peer| Link::Peer(relay.min(peer), relay.max(peer)));
		let clients = (self.case.clients())
			.filter(|&client| self.case.relay(client) == relay)
			.map(Link::Client);
		peers.chain(clients).for_each(|link| self.apply(link));
	}

	/// Set `link`'s paths to what its faults leave of them.
	fn apply(&self, link: Link) {
		let Some((a, b)) = self.ends(link) else { return };
		let impaired = self.impaired.borrow();
		let under = |faults: Option<&usize>| faults.is_some_and(|&count| count > 0);
		let relays = match link {
			Link::Peer(a, b) => vec![a, b],
			Link::Client(client) => vec![self.case.relay(client)],
		};
		let cut = under(impaired.cut.get(&link)) || relays.iter().any(|relay| under(impaired.dark.get(relay)));
		let rate = match under(impaired.collapsed.get(&link)) {
			true => COLLAPSED,
			false => HEALTHY,
		};
		self.cut(a, b, cut);
		for (from, to) in [(a, b), (b, a)] {
			self.network.path(from, to, |path| {
				path.link.bottleneck.as_mut().expect("a bottleneck").set_rate(rate)
			});
		}
	}
}

/// One relay process: everything it runs, from its listener to its peer dials.
struct Relay {
	cluster: cluster::Cluster,
	pool: moq_net::cache::Pool,
	sessions: moq_relay::session::Registry,
	/// The cluster's driver and its peer dials.
	tasks: [kio::clock::sim::JoinHandle<()>; 2],
	stop: oneshot::Sender<()>,
	stopped: oneshot::Receiver<()>,
}

impl Relay {
	/// Serve on relay `index`'s address, dialing every relay below it as a cluster peer.
	async fn start(world: &World, index: usize) -> Self {
		let mut config = cluster::Config::default();
		config.connect = (0..index)
			.map(|peer| cluster::Peer::new(format!("moqt://{}/", relay_addr(peer))))
			.collect();
		let mut cache = moq_relay::cache::Config::default();
		cache.duration = Some(CACHE.into());
		// No governor, which would read the host's memory.
		cache.headroom = Some(moq_relay::Size::NONE);
		let cache = cache.init().expect("cache");
		let pool = cache.pool.clone();
		let mut stats = moq_relay::stats::Config::default();
		stats.mode = Some(moq_relay::stats::Mode::Aggregate);
		let mut options = cluster::Options::new(config).with_cache(cache).with_stats(stats);
		options.kixel.enabled = world.mesh == Mesh::Kixel;
		let (cluster, driver) = cluster::Cluster::new(options).expect("cluster init");
		let driver = kio::clock::sim::spawn(async move {
			let ran = driver.run().await;
			kio::sim_always!(ran.is_ok(), "a cluster driver never fails", "{ran:?}");
		});

		let addr = relay_addr(index);
		let mut server = moq_tokio::server::Config::default();
		server.listen.bind = Some(moq_tokio::listen::Bind::Addr(addr));
		server.quic = quic();
		server.tls = Some(world.tls.clone());
		server.sim = Some(world.network.host(addr.ip()));
		server.link = moq_relay::links(&cluster, server.quic.resolve().receive_window);
		let mut listener = server.init().expect("init server").listen().await.expect("listen");
		let dialer = listener.dialer().expect("a QUIC listener");
		let started = cluster
			.clone()
			.with_connect(world.dial(), quic())
			.with_dialer(dialer)
			.start()
			.await
			.expect("cluster start");
		let dials = kio::clock::sim::spawn(async move {
			let ran = started.run().await;
			kio::sim_always!(ran.is_ok(), "a cluster keeps running", "{ran:?}");
		});

		let (stop, mut stopping) = oneshot::channel();
		let (done, stopped) = oneshot::channel();
		let (serving, auth) = (cluster.clone(), world.auth.clone());
		let sessions = moq_relay::session::Registry::new();
		let registry = sessions.clone();
		drop(kio::clock::sim::spawn(async move {
			let mut running = Vec::new();
			loop {
				tokio::select! {
					biased;
					_ = &mut stopping => break,
					peer = listener.accept_peer() => {
						let peer = peer.expect("the listener serves until stopped");
						let connection = moq_relay::accepted(peer, serving.clone(), auth.clone())
							.with_sessions(registry.clone());
						running.push(Session(kio::clock::sim::spawn(connection.run())));
					}
				}
			}
			drop(running);
			drop(serving);
			listener.close().await;
			let _ = done.send(());
		}));
		Self {
			cluster,
			pool,
			sessions,
			tasks: [driver, dials],
			stop,
			stopped,
		}
	}

	/// Drop everything the relay runs, resolving once its address is free. What its sessions
	/// say on the way out reaches nobody when the relay is dark.
	async fn stop(self) {
		self.tasks.iter().for_each(kio::clock::sim::JoinHandle::abort);
		let _ = self.stop.send(());
		drop((self.cluster, self.pool));
		self.stopped.await.expect("the relay stops");
	}

	fn tables(&self) -> Tables {
		use futures_util::FutureExt as _;
		use moq_net::{origin::RouteKind, stats::Role};

		let mut routes = Vec::new();
		let mut announced = self.cluster.origin.consume().with_hidden(true).routes();
		while let Some(Some(event)) = announced.next().now_or_never() {
			if !matches!(event.kind, RouteKind::End | RouteKind::Offline) {
				routes.push(event.announce.prefix.to_string());
			}
		}
		routes.sort();
		let snapshot = self.cluster.stats.snapshot();
		let mut traffic = moq_net::stats::Traffic::default();
		let (mut upstream, mut downstream) = (0, 0);
		for (_, role, row) in snapshot.traffic() {
			match role {
				Role::Publisher => downstream += row.active_subscriptions(),
				Role::Subscriber => upstream += row.active_subscriptions(),
			}
			traffic.add(row);
		}
		let mut presence = moq_net::stats::Presence::default();
		snapshot.sessions().into_iter().for_each(|(_, row)| presence.add(row));
		Tables {
			routes,
			sessions: presence.active(),
			announces: traffic.announces_started - traffic.announces_ended,
			broadcasts: traffic.active_broadcasts(),
			upstream,
			downstream,
			subscribers: presence.subscribers,
			cached: self.pool.used(),
		}
	}
}

/// A session's task, which goes with the relay.
struct Session(kio::clock::sim::JoinHandle<()>);

impl Drop for Session {
	fn drop(&mut self) {
		self.0.abort();
	}
}

/// One certificate for every relay, whose validity never follows the host's clock: its length
/// sets the handshake's datagram sizes, and so the schedule.
fn identity() -> moq_tokio::tls::Serve {
	let _ = rind_rustls::default_provider().install_default();
	let dir = tempfile::tempdir().expect("a certificate directory");
	let (cert, key) = crate::certificate(dir.path());
	let mut listen = moq_tokio::tls::Listen::default();
	listen.cert = vec![cert];
	listen.key = vec![key];
	// Reloaded by hand, so no file watcher's thread wakes the run.
	listen.reload = Some(Default::default());
	listen.load().expect("load the certificate")
}

/// The QUIC tuning on both ends of every session.
fn quic() -> moq_tokio::quic::Config {
	let mut quic = moq_tokio::quic::Config::default();
	quic.idle_timeout = Some(IDLE.into());
	quic.ping_interval = Some(PING.into());
	quic
}

fn relay_addr(index: usize) -> SocketAddr {
	let host = u8::try_from(index + 1).expect("few relays");
	SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, host)), PORT)
}

/// The time since the run began.
pub fn now() -> Duration {
	kio::clock::now() - Instant::ZERO
}

pub async fn sleep_until(at: Duration) {
	kio::clock::sleep_until(Instant::ZERO.saturating_add(at)).await;
}

const _: () = assert!(ROLES.len() == 4, "a broadcast has one client per role");

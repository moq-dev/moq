//! What the links between relays carry: tunnels, beside MoQ sessions. Over QUIC between simulated
//! hosts.

use std::{
	collections::{BTreeMap, HashMap},
	net::{IpAddr, Ipv4Addr, SocketAddr},
	sync::{
		Arc, Mutex,
		atomic::{AtomicBool, AtomicUsize, Ordering},
	},
	task::Poll,
	time::Duration,
};

use bytes::Bytes;
use futures_util::FutureExt as _;
use kio::clock::sim;
use kixel_net::{
	Path, Prefix, Prefixes,
	auth::Grant,
	datagram,
	link::{self, Attach, CloseCode, Presented, ResetCode, Service, Verdict},
	stream::{
		self, Acceptor, Claim, Dial, Dialed, Error, Incoming, Metadata, Port, RecvStream, RefuseCode, Role, SendStream,
		Switch,
	},
	transport::poll::{RecvStream as _, SendStream as _},
};
use moq_auth::lease;
use moq_tokio::quic::driver::sim::Network;

use super::token::Credential;
use super::*;
use crate::{
	Connection,
	session::{Filter, Registry},
	shutdown,
};

mod embed;
mod push;

/// Long enough that only a hang reaches it, in simulated time.
const TIMEOUT: Duration = Duration::from_secs(120);
/// Long enough for claims to settle across every hop.
const SETTLE: Duration = Duration::from_secs(5);
/// How long a draining relay waits.
const DRAIN: Duration = Duration::from_secs(30);
/// What a client may send a relay in all.
const WINDOW: u64 = 4 << 20;

/// Run `test` on the simulator, on a thread with room for the relay's large futures.
fn run<F: Future<Output = ()> + 'static>(test: fn() -> F) {
	std::thread::Builder::new()
		.stack_size(32 * 1024 * 1024)
		.spawn(move || sim::run(async move { kio::clock::timeout(TIMEOUT, test()).await }))
		.unwrap()
		.join()
		.expect("test thread panicked")
		.expect("timed out")
}

async fn settle() {
	kio::clock::sleep(SETTLE).await;
}

/// An auth server that knows what each token is granted.
#[derive(Clone, Default)]
struct Authority(Arc<Mutex<Tokens>>);

#[derive(Default)]
struct Tokens {
	grants: HashMap<String, moq_auth::Grant>,
	/// What was admitted, by token.
	leases: Vec<(String, lease::Producer)>,
}

impl Authority {
	fn spawn() -> (auth::Auth, Self) {
		let (auth, mut admissions) = auth::Auth::embedded("sim");
		let authority = Self::default();
		let tokens = authority.0.clone();
		sim::spawn(async move {
			while let Some(admission) = admissions.next().await {
				let token = (admission.request.token.as_ref())
					.map(|token| String::from_utf8(token.value.to_vec()).unwrap())
					.unwrap_or_default();
				let mut tokens = tokens.lock().unwrap();
				match tokens.grants.get(&token).cloned() {
					Some(grant) => {
						let (producer, consumer) = lease::Producer::new(grant);
						tokens.leases.push((token, producer));
						admission.grant(consumer);
					}
					None => admission.refuse(auth::Error::Refused(Default::default())),
				}
			}
		});
		(auth, authority)
	}

	/// What `token` is granted from now on, on live connections too.
	fn grant(&self, token: &str, grant: moq_auth::Grant) {
		let mut tokens = self.0.lock().unwrap();
		for (held, lease) in &tokens.leases {
			if held == token {
				lease.update(grant.clone());
			}
		}
		tokens.grants.insert(token.to_owned(), grant);
	}

	fn revoke(&self, token: &str) {
		let mut tokens = self.0.lock().unwrap();
		tokens.grants.remove(token);
		tokens.leases.retain(|(held, _)| held != token);
	}

	/// How many sessions `token` was admitted on since it was last revoked.
	fn admitted(&self, token: &str) -> usize {
		let tokens = self.0.lock().unwrap();
		tokens.leases.iter().filter(|(held, _)| held == token).count()
	}

	/// Send whoever holds `token` to a connection of their own.
	fn reconnect(&self, token: &str) {
		let mut tokens = self.0.lock().unwrap();
		for (_, lease) in tokens.leases.extract_if(.., |(held, _)| held == token) {
			lease.revoke(lease::Reason::Reconnect);
		}
	}
}

fn prefixes(prefixes: &[&str]) -> Prefixes {
	(prefixes.iter())
		.map(|prefix| prefix.parse::<Prefix>().unwrap())
		.collect()
}

/// A grant of tunnels alone.
fn grant(dial: &[&str], accept: &[&str]) -> moq_auth::Grant {
	let mut grant = moq_auth::Grant::new(Prefixes::new(), Prefixes::new());
	grant.dial = prefixes(dial);
	grant.accept = prefixes(accept);
	grant
}

/// `grant`, whose bearer the auth server calls `user`.
fn named(mut grant: moq_auth::Grant, user: &str) -> moq_auth::Grant {
	grant.metadata = BTreeMap::from([("user".to_owned(), user.to_owned())]);
	grant
}

/// Another relay's grant.
fn linked(mut grant: moq_auth::Grant) -> moq_auth::Grant {
	grant.link = Some(moq_auth::Link::Peer);
	grant
}

fn who(user: &str) -> Metadata {
	Metadata::new([("user", user)]).unwrap()
}

fn path(path: &str) -> Path {
	Path::new(path).unwrap()
}

/// Relays and clients, each on a host of its own.
struct Net {
	network: Network,
	hosts: u8,
}

impl Net {
	fn new() -> Self {
		Self {
			network: Network::new(1),
			hosts: 0,
		}
	}

	fn host(&mut self) -> IpAddr {
		self.hosts += 1;
		IpAddr::V4(Ipv4Addr::new(10, 0, 0, self.hosts))
	}

	/// A relay that dials `peers` and takes any certificate for theirs.
	async fn relay(&mut self, peers: Vec<Peer>) -> Relay {
		self.relay_with(peers, |_| {}).await
	}

	/// [`Self::relay`], with the rest of its options.
	async fn relay_with(&mut self, peers: Vec<Peer>, options: impl FnOnce(&mut Options)) -> Relay {
		self.relay_with_mode(peers, options, true, None).await
	}

	/// A relay whose generated identity is also the trust root for its cluster dials.
	async fn relay_with_identity(&mut self, peers: Vec<Peer>, options: impl FnOnce(&mut Options)) -> Relay {
		self.relay_with_mode(peers, options, false, None).await
	}

	/// A relay whose cluster dials trust `peer`, before and after it [renews](Leaves::renew).
	async fn relay_with_trust(&mut self, peers: Vec<Peer>, options: impl FnOnce(&mut Options), peer: &Relay) -> Relay {
		let trust = peer.leaves.fingerprints.clone();
		self.relay_with_mode(peers, options, false, Some(trust)).await
	}

	async fn relay_with_mode(
		&mut self,
		peers: Vec<Peer>,
		options: impl FnOnce(&mut Options),
		insecure: bool,
		trust: Option<[String; 2]>,
	) -> Relay {
		moq_tokio::crypto::install_default();
		let addr = SocketAddr::new(self.host(), 443);
		// No timer keeps the simulation from settling.
		let cache = crate::cache::Config {
			duration: Some(Duration::MAX.into()),
			headroom: Some(crate::Size::NONE),
			..Default::default()
		};
		let config = Config {
			connect: peers,
			..Default::default()
		};
		let (stop, observer) = shutdown::Observer::new(DRAIN);
		let mut set = Options::new(config).with_cache(cache.init().unwrap());
		set.sim = Some(moq_tokio::client::Sim::Host(self.network.host(addr.ip())));
		set.shutdown = Some(observer.clone());
		set.kixel.enabled = Some(true);
		options(&mut set);
		let lan = set.config.lan.enabled();

		let (cluster, driver) = Cluster::new(set).unwrap();
		sim::spawn(async move { driver.run().await.expect("cluster driver failed") });

		let mut config = moq_tokio::server::Config::default();
		config.listen.bind = Some(moq_tokio::listen::Bind::Addr(addr));
		let (leaves, tls) = Leaves::generate();
		match insecure {
			true => config.listen.tls.generate = vec!["localhost".into()],
			false => config.tls = Some(tls),
		}
		config.sim = Some(self.network.host(addr.ip()));
		config.link = cluster.links(WINDOW);
		let mut listener = config.init().unwrap().listen().await.unwrap();
		let fingerprint = listener.certificates().fingerprints().remove(0);
		let mut connect = moq_tokio::connect::Config::default();
		if insecure {
			connect.tls.insecure = Some(true);
		} else {
			let trust = trust.unwrap_or_else(|| leaves.fingerprints.clone());
			connect.tls.fingerprint.extend(trust);
		}
		let cluster = cluster.with_connect(connect.into());
		// Discovery would multicast on the host's network.
		if !lan {
			let started = cluster.clone().start().await.unwrap();
			sim::spawn(async move { started.run().await.expect("cluster failed") });
		}
		let (auth, authority) = Authority::spawn();
		let sessions = Registry::new();
		let (serving, served, registry) = (cluster.clone(), observer.clone(), sessions.clone());
		sim::spawn(async move {
			while let Ok(peer) = listener.accept_peer().await {
				let connection = Connection::peer(peer, serving.clone(), auth.clone())
					.with_shutdown(served.clone())
					.with_sessions(registry.clone());
				sim::spawn(connection.run());
			}
		});
		Relay {
			addr,
			fingerprint,
			leaves,
			cluster,
			authority,
			sessions,
			stop,
			observer,
		}
	}

	/// A client of `relay`, whose tunnels go nowhere else.
	async fn client(&mut self, relay: &Relay, token: &str) -> End {
		self.admitted(relay, token, Role::Client).await
	}

	/// One that says who dials, as only a relay may.
	async fn claimant(&mut self, relay: &Relay, token: &str) -> End {
		self.admitted(relay, token, Role::Mesh).await
	}

	async fn admitted(&mut self, relay: &Relay, token: &str, role: Role) -> End {
		let end = self.reach(&format!("moqt://{}/", relay.addr), token, role).await;
		end.link.peer().await.expect("refused");
		end
	}

	/// A client of `relay` that reads broadcasts over a MoQ session of its own.
	async fn viewer(&mut self, relay: &Relay, token: &str) -> Viewer {
		self.session(relay, token, false).await
	}

	/// One that publishes what is on its origin too, over a link if `link`.
	async fn session(&mut self, relay: &Relay, token: &str, link: bool) -> Viewer {
		let mut config = moq_tokio::client::Config::default();
		config.connect.tls.insecure = Some(true);
		let host = self.host();
		config.sim = Some(moq_tokio::client::Sim::Host(self.network.host(host)));
		let origin = moq_tokio::origin::spawn();
		let mut client = (config.init().unwrap())
			.with_publisher(&origin)
			.with_subscriber(origin.scope("", &Prefixes::all()).unwrap())
			.with_credentials(vec![token.parse::<moq_net::auth::Token>().unwrap()]);
		if link {
			client = client.with_link(Default::default());
		}
		let url = format!("moqt://{}/", relay.addr);
		Viewer {
			_connection: client.connect(url.parse::<url::Url>().unwrap()).await.unwrap(),
			origin,
		}
	}

	/// Impair `from`'s dials to `to`, both ways. Each leaves from a port of its own, from the first
	/// ephemeral one up.
	fn impair(&self, from: &Relay, to: &Relay, set: impl Fn(&mut moq_tokio::quic::driver::sim::Path)) {
		for port in 49152..49160 {
			let from = SocketAddr::new(from.addr.ip(), port);
			for (from, to) in [(from, to.addr), (to.addr, from)] {
				self.network.path(from, to, &set);
			}
		}
	}

	/// Start a link before the relay answers it.
	async fn reach(&mut self, url: &str, token: &str, role: Role) -> End {
		let mut config = moq_tokio::client::Config::default();
		config.connect.tls.insecure = Some(true);
		let host = self.host();
		config.sim = Some(moq_tokio::client::Sim::Host(self.network.host(host)));
		let client = config.init().unwrap();
		let url: url::Url = url.parse().unwrap();
		let dialed = client.link(url, Default::default()).await.unwrap();

		let (switch, timers) = Switch::new(None, kio::clock::now());
		sim::spawn(async move { match timers.run().await {} });
		let (flows, timers) = datagram::Switch::new(None, kio::clock::now());
		sim::spawn(async move { match timers.run().await {} });
		let mut config = link::Config::new()
			.with_grant(Grant::tunnel())
			.with_service(Service::Stream, Attach::new(switch.node().clone()))
			.with_service(Service::Datagram, Attach::new(flows.node().clone()));
		if !token.is_empty() {
			config = config.with_credential(link::Credential::new(token.to_owned()).unwrap());
		}
		let link = dialed.start(config).unwrap();
		let service = link.service(Service::Stream).unwrap();
		let (port, driver) = switch
			.attach(&service, stream::Config::new(role.clone()), kio::clock::now())
			.unwrap();
		sim::spawn(driver.run());
		let service = link.service(Service::Datagram).unwrap();
		let (flow_port, driver) = flows.attach(&service, datagram::Config::new(role)).unwrap();
		sim::spawn(driver.run());
		End {
			link,
			switch,
			port,
			flows,
			flow_port,
			_client: client,
		}
	}
}

/// The two certificates of a relay with an identity, which serves the first until it renews.
#[derive(Clone)]
struct Leaves {
	fingerprints: [String; 2],
	renewed: Arc<Renewed>,
}

/// Answers handshakes with the second certificate while `serving`.
#[derive(Debug)]
struct Renewed {
	leaf: Arc<dyn rustls::server::ResolvesServerCert>,
	serving: AtomicBool,
	/// The handshakes it answered.
	dials: AtomicUsize,
}

impl rustls::server::ResolvesServerCert for Renewed {
	fn resolve(&self, hello: rustls::server::ClientHello<'_>) -> Option<Arc<rustls::sign::CertifiedKey>> {
		if !self.serving.load(Ordering::Relaxed) {
			return None;
		}
		self.dials.fetch_add(1, Ordering::Relaxed);
		self.leaf.resolve(hello)
	}
}

impl Leaves {
	fn generate() -> (Self, moq_tokio::tls::Serve) {
		let [first, second] = [(); 2].map(|()| moq_tokio::tls::Identity::generate(["localhost"]).unwrap());
		let fingerprints = [&first, &second].map(|leaf| leaf.fingerprint().to_owned());
		let listen = |identity| {
			let mut tls = moq_tokio::tls::Listen::default();
			tls.identity = Some(identity);
			// A listener that asks for certificates resumes nothing, so every dial meets the leaf served then.
			tls.client_auth = moq_tokio::tls::ClientAuth::Any { require: false };
			tls
		};
		let renewed = Arc::new(Renewed {
			leaf: listen(second).server_config(Vec::new()).unwrap().cert_resolver.clone(),
			serving: Default::default(),
			dials: Default::default(),
		});
		let mut tls = listen(first);
		tls.resolver = Some(renewed.clone());
		(Self { fingerprints, renewed }, tls.load().unwrap())
	}

	/// Serve the second certificate to dials from now on, or the first again.
	fn renew(&self, renewed: bool) {
		self.renewed.serving.store(renewed, Ordering::Relaxed);
	}

	/// How many dials met the second certificate.
	fn renewed(&self) -> usize {
		self.renewed.dials.load(Ordering::Relaxed)
	}

	/// What pins the first and the second certificate.
	fn pins(&self) -> [[u8; 32]; 2] {
		[0, 1].map(|leaf| moq_tokio::tls::parse_fingerprint(&self.fingerprints[leaf]).unwrap())
	}
}

struct Relay {
	addr: SocketAddr,
	fingerprint: String,
	leaves: Leaves,
	cluster: Cluster,
	authority: Authority,
	sessions: Registry,
	stop: shutdown::Trigger,
	observer: shutdown::Observer,
}

impl Relay {
	/// Dial a peer for as long as the simulation runs, as `target` says.
	fn dial(&self, target: &tokio::sync::watch::Sender<DialTarget>) {
		let cluster = self.cluster.clone();
		let dial = cluster.shared.nodes.dial(&target.borrow().key);
		let credential = Credential {
			peer: target.subscribe(),
			cluster: None,
		};
		sim::spawn(cluster.supervise_remote(credential, dial));
	}

	/// Offer a route at `at` until it drops.
	fn live(&self, at: &str) -> moq_net::origin::Route {
		(self.cluster.origin)
			.route(at, moq_net::origin::RouteOptions::default())
			.unwrap()
	}

	/// What the route at `at` costs from here, or `None` without one.
	fn cost(&self, at: &str) -> Option<u64> {
		let mut routes = self.cluster.origin.consume().with_hidden(true).routes();
		std::iter::from_fn(|| routes.try_next())
			.filter(|route| route.announce.prefix.as_str() == at)
			.map(|route| route.announce.route.cost().value())
			.last()
	}

	/// Publish a track at `at` that keeps every group.
	fn publish(&self, at: &str) -> Publisher {
		let route = self.live(at);
		let info = (moq_net::track::Info::default())
			.with_timescale(moq_net::Timescale::MILLI)
			.with_max_age(None);
		let track = route.broadcast().create_track("video", info).unwrap();
		route.announce().unwrap();
		Publisher { track, _route: route }
	}

	/// The protocol of each session it accepted, one per relay or client.
	fn protocols(&self) -> Vec<String> {
		let sessions = self.sessions.list(&Filter::default()).into_iter();
		sessions.map(|session| session.alpn.unwrap()).collect()
	}

	/// How another relay names this one, presenting `token`.
	fn peer(&self, token: &str) -> Peer {
		format!("moqt://{}/?jwt={token}", self.addr).parse().unwrap()
	}
}

/// A track, and the broadcast that carries it.
struct Publisher {
	track: moq_net::track::Producer,
	_route: moq_net::origin::Route,
}

impl Publisher {
	/// Write a group every [`INTERVAL`], of [`GROUP`] bytes, at each of `keys`.
	async fn write(&mut self, keys: std::ops::Range<u64>) {
		for key in keys {
			let at = moq_net::Timestamp::from_millis(key).unwrap();
			let frame = moq_net::frame::Frame::new(at, vec![key as u8; GROUP]);
			self.track.append_group(frame).unwrap().finish().unwrap();
			kio::clock::sleep(INTERVAL).await;
		}
	}
}

/// How often a [`Publisher`] writes a group.
const INTERVAL: Duration = Duration::from_millis(100);
/// How large each is: 2 Mbit/s.
const GROUP: usize = 25_000;

/// A client that reads broadcasts.
struct Viewer {
	origin: moq_net::origin::Producer,
	_connection: moq_tokio::Connection,
}

impl Viewer {
	async fn track(&self, at: &str) -> moq_net::track::Consumer {
		let live = self.origin.consume().follow(at, None).unwrap().available().await;
		live.unwrap().expect("no such broadcast").track("video").unwrap()
	}

	/// Read `keys` of the broadcast at `at` in order, whole and with none missing, returning the
	/// longest any took after the one before it.
	async fn read(&self, at: &str, keys: std::ops::Range<u64>) -> Duration {
		use moq_net::track::{Item, Order, Range, Subscription};
		let every = Subscription::default().with_ranges([Range::ALL.with_order(Order::Ascending)]);
		let mut groups = self.track(at).await.subscribe(every).await.unwrap().ordered();
		let (mut waited, mut last) = (Duration::ZERO, None);
		for key in keys {
			let mut group = loop {
				match groups.next_item().await.unwrap() {
					Some(Item::Group(group)) => break group,
					// Keys nothing was written at.
					Some(Item::Gap { range, .. }) => assert!(!range.contains(&key), "group {key} is missing"),
					_ => panic!("the track ended before group {key}"),
				}
			};
			assert_eq!(group.start, key);
			let frame = group.read_frame().await.unwrap().unwrap();
			assert!(frame.payload.len() == GROUP && frame.payload.iter().all(|&byte| byte == key as u8));
			let now = kio::clock::now();
			waited = waited.max(last.replace(now).map_or(Duration::ZERO, |last| now - last));
		}
		waited
	}
}

/// A client's end of its link.
struct End {
	link: moq_tokio::link::Link,
	switch: Switch,
	port: Port,
	flows: datagram::Switch,
	flow_port: datagram::Port,
	_client: moq_tokio::Client,
}

impl End {
	fn accept(&self, prefix: &str) -> Acceptor {
		self.switch.accept(Claim::new(path(prefix))).unwrap()
	}

	fn dial(&self, at: &str) -> Dialed {
		self.port.dial(dial(at)).unwrap()
	}

	/// Why a dial of `at` fails.
	async fn refused(&self, at: &str) -> RefuseCode {
		refusal(self.dial(at)).await
	}

	async fn present(&self, token: &str) -> Presented {
		let presented = self.link.present(link::Credential::new(token.to_owned()).unwrap());
		match presented.verdict(None).await.unwrap() {
			Verdict::Granted(_) => presented,
			Verdict::Refused(refusal) => panic!("{refusal:?}"),
		}
	}
}

fn dial(at: &str) -> Dial {
	Dial::new(path(at)).with_protocol("test")
}

async fn refusal(mut dialed: Dialed) -> RefuseCode {
	match dialed.answer.accepted().await {
		Err(Error::Refused(code)) => code,
		Err(err) => panic!("{err}"),
		Ok(_) => panic!("accepted"),
	}
}

async fn write(send: &mut SendStream, mut bytes: Bytes) -> Result<(), Error> {
	while !bytes.is_empty() {
		send.write_buf(&mut bytes).await?;
	}
	Ok(())
}

/// The next `len` bytes, as text.
async fn read(recv: &mut RecvStream, len: usize) -> Result<String, Error> {
	let mut text = Vec::new();
	while text.len() < len {
		let chunk = recv.read_chunk(len - text.len()).await?;
		text.extend_from_slice(&chunk.expect("the stream ended early"));
	}
	Ok(String::from_utf8(text).unwrap())
}

/// Both ends of an open tunnel.
struct Tunnel {
	near: (SendStream, RecvStream),
	far: (SendStream, RecvStream),
	/// What the acceptor heard of the dialer.
	said: Metadata,
}

impl Tunnel {
	/// Dial `at` from `near`, which `accepts` hears.
	async fn open(near: &End, at: &str, accepts: &Acceptor) -> Self {
		Self::over(near.dial(at), accepts).await
	}

	async fn over(dialed: Dialed, accepts: &Acceptor) -> Self {
		let Dialed { send, mut answer, .. } = dialed;
		let incoming: Incoming = accepts.accept().await;
		let said = incoming.metadata().clone();
		let far = incoming.accept();
		let recv = answer.accepted().await.unwrap();
		let mut tunnel = Self {
			near: (send, recv),
			far,
			said,
		};
		tunnel.crosses().await.unwrap();
		tunnel
	}

	/// Bytes still cross it both ways.
	async fn crosses(&mut self) -> Result<(), Error> {
		write(&mut self.near.0, Bytes::from_static(b"ping")).await?;
		assert_eq!(read(&mut self.far.1, 4).await?, "ping");
		write(&mut self.far.0, Bytes::from_static(b"pong")).await?;
		assert_eq!(read(&mut self.near.1, 4).await?, "pong");
		Ok(())
	}

	/// What each end is told once a relay cuts it.
	async fn cut(&mut self) -> [Error; 2] {
		let ends = [&mut self.near.1, &mut self.far.1];
		let mut errs = Vec::new();
		for end in ends {
			errs.push(match end.read_chunk(1).await {
				Err(err) => err,
				Ok(chunk) => panic!("still open: {chunk:?}"),
			});
		}
		errs.try_into().unwrap()
	}
}

/// Two relays, the second dialing the first as `peer`, once they are linked.
async fn pair(net: &mut Net, peer: impl FnOnce(Peer) -> Peer) -> (Relay, Relay) {
	let b = net.relay(vec![]).await;
	b.authority.grant("relay", linked(grant(&[""], &[""])));
	let a = net.relay(vec![peer(b.peer("relay"))]).await;
	settle().await;
	(a, b)
}

/// The auth server that admitted the dialer says who it is, and every relay past the first says
/// the same, whichever of two relays dialed the other.
#[test]
fn metadata_reaches_the_acceptor_as_the_first_relay_said_it() {
	run(|| async {
		let mut net = Net::new();
		let (a, b) = pair(&mut net, |peer| peer).await;
		for (near, far) in [(&a, &b), (&b, &a)] {
			near.authority.grant("alice", named(grant(&["svc"], &[]), "alice"));
			near.authority.grant("nobody", grant(&["svc"], &[]));
			// Whoever accepts is told of the dialer, never of itself.
			far.authority.grant("server", named(grant(&[], &["svc"]), "server"));
			let server = net.client(far, "server").await;
			let accepts = server.accept("svc/files");
			let alice = net.client(near, "alice").await;
			let nobody = net.client(near, "nobody").await;
			settle().await;

			for (client, said) in [(&alice, who("alice")), (&nobody, Metadata::default())] {
				let dialed = client
					.port
					.dial(dial("svc/files/a/b").with_protocol("nobody knows this"))
					.unwrap();
				let incoming = accepts.accept().await;
				assert_eq!(incoming.path().as_str(), "svc/files/a/b");
				assert_eq!(incoming.prefix().as_str(), "svc/files");
				assert_eq!(incoming.protocol(), "nobody knows this");
				assert_eq!(*incoming.metadata(), said);
				incoming.refuse(RefuseCode::UNSUPPORTED_PROTOCOL);
				assert_eq!(refusal(dialed).await, RefuseCode::UNSUPPORTED_PROTOCOL);
				Tunnel::open(client, "svc/files", &accepts).await;
			}
		}
	});
}

/// Paths are relative to each grant's root, and a grant's mounts name no way to dial.
#[test]
fn each_end_dials_and_accepts_beneath_its_root() {
	run(|| async {
		let mut net = Net::new();
		let relay = net.relay(vec![]).await;
		let mut near = named(grant(&["svc"], &[]), "alice");
		near.root = Some("tenant".into());
		near.mounts = BTreeMap::from([("svc/shared".into(), "other/svc".into())]);
		relay.authority.grant("alice", near);
		let mut far = grant(&[], &[""]);
		far.root = Some("tenant/svc".into());
		relay.authority.grant("server", far);
		relay.authority.grant("other", grant(&[], &["other"]));

		let server = net.client(&relay, "server").await;
		let other = net.client(&relay, "other").await;
		let (accepts, _elsewhere) = (server.accept("files"), other.accept("other/svc"));
		let alice = net.client(&relay, "alice").await;
		settle().await;

		let tunnel = Tunnel::open(&alice, "svc/files", &accepts).await;
		assert_eq!(tunnel.said, who("alice"));
		assert_eq!(alice.refused("svc/shared").await, RefuseCode::UNROUTABLE);
	});
}

/// Who dials is the relay's to say: one that another relay's grant does not back speaks for itself.
#[test]
fn a_client_may_not_say_who_dials() {
	run(|| async {
		let mut net = Net::new();
		let relay = net.relay(vec![]).await;
		relay.authority.grant("alice", named(grant(&[""], &[]), "alice"));
		let word = linked(named(grant(&[""], &[]), "a relay"));
		relay.authority.grant("relay", word);
		relay.authority.grant("server", grant(&[], &[""]));
		let server = net.client(&relay, "server").await;
		let accepts = server.accept("svc");
		let alice = net.client(&relay, "alice").await;
		let pretender = net.claimant(&relay, "alice").await;
		let link = net.claimant(&relay, "relay").await;
		settle().await;

		let claiming = |end: &End| end.port.dial(dial("svc").with_metadata(who("bob"))).unwrap();
		// Each dial alone is refused, and the connection stays.
		assert_eq!(refusal(claiming(&pretender)).await, RefuseCode::UNAUTHORIZED);
		assert_eq!(pretender.refused("svc").await, RefuseCode::UNAUTHORIZED);
		let tunnel = Tunnel::open(&alice, "svc", &accepts).await;
		assert_eq!(tunnel.said, who("alice"));
		// A link's word is taken, and its own metadata never put in its place.
		let tunnel = Tunnel::over(claiming(&link), &accepts).await;
		assert_eq!(tunnel.said, who("bob"));
		let tunnel = Tunnel::open(&link, "svc", &accepts).await;
		assert_eq!(tunnel.said, Metadata::default());
	});
}

/// `publish` and `subscribe` carry no tunnel, and each of `dial` and `accept` only its own.
#[test]
fn each_verb_is_granted_alone() {
	run(|| async {
		let mut net = Net::new();
		let relay = net.relay(vec![]).await;
		let media = moq_auth::Grant::new(moq_auth::Prefix::all(), moq_auth::Prefix::all());
		relay.authority.grant("media", media);
		relay.authority.grant("dials", grant(&["svc"], &[]));
		relay.authority.grant("accepts", grant(&[], &["svc"]));

		let url = format!("moqt://{}/", relay.addr);
		for token in ["unknown", ""] {
			let refused = net.reach(&url, token, Role::Client).await;
			let closed = refused.link.closed().await;
			assert_eq!(closed.code(), CloseCode::UNAUTHORIZED, "{token:?}: {closed}");
		}

		let media = net.client(&relay, "media").await;
		let dials = net.client(&relay, "dials").await;
		let accepts = net.client(&relay, "accepts").await;
		let _unheard = media.accept("svc/media");
		let _outside = accepts.accept("other");
		let _ungranted = dials.accept("svc/dials");
		let serving = accepts.accept("svc/accepts");
		settle().await;
		Tunnel::open(&dials, "svc/accepts", &serving).await;
		assert_eq!(media.refused("svc/accepts").await, RefuseCode::UNAUTHORIZED);
		for ungranted in ["svc/dials", "svc/media"] {
			assert_eq!(dials.refused(ungranted).await, RefuseCode::UNROUTABLE);
		}
		assert_eq!(dials.refused("other").await, RefuseCode::UNAUTHORIZED);
		assert_eq!(accepts.refused("svc/accepts").await, RefuseCode::UNAUTHORIZED);
	});
}

/// A new token takes over from the one before it without cutting a tunnel, and the end of the last
/// one that covers it does.
#[test]
fn a_tunnel_lasts_as_long_as_any_token_that_covers_it() {
	run(|| async {
		let mut net = Net::new();
		let relay = net.relay(vec![]).await;
		relay.authority.grant("old", named(grant(&["svc"], &[]), "old"));
		relay.authority.grant("new", named(grant(&["svc"], &[]), "new"));
		relay.authority.grant("other", grant(&["other"], &[]));
		relay.authority.grant("server", grant(&[], &[""]));
		let server = net.client(&relay, "server").await;
		let accepts = server.accept("svc");
		let alice = net.client(&relay, "old").await;
		settle().await;

		let mut tunnel = Tunnel::open(&alice, "svc", &accepts).await;
		let _new = alice.present("new").await;
		let _other = alice.present("other").await;
		assert_eq!(Tunnel::open(&alice, "svc", &accepts).await.said, who("new"));
		relay.authority.revoke("old");
		settle().await;
		tunnel.crosses().await.unwrap();

		relay.authority.revoke("new");
		let reset = Error::Reset(ResetCode::UNAUTHORIZED);
		assert_eq!(tunnel.cut().await, [reset, reset]);
		// What is left still holds the link.
		assert_eq!(alice.refused("svc").await, RefuseCode::UNAUTHORIZED);
		assert_eq!(alice.refused("other").await, RefuseCode::UNROUTABLE);
	});
}

/// A re-check that takes a path away cuts the tunnels on it, whichever end lost it. One that only
/// says something else of the dialer changes what the next tunnel hears.
#[test]
fn a_recheck_cuts_only_what_it_takes_away() {
	run(|| async {
		let mut net = Net::new();
		let (a, b) = pair(&mut net, |peer| peer).await;
		a.authority.grant("alice", named(grant(&["svc", "keep"], &[]), "alice"));
		b.authority.grant("server", grant(&[], &["svc", "keep"]));
		let server = net.client(&b, "server").await;
		let (svc, keep) = (server.accept("svc"), server.accept("keep"));
		let alice = net.client(&a, "alice").await;
		settle().await;

		let mut kept = Tunnel::open(&alice, "keep", &keep).await;
		let mut cut = Tunnel::open(&alice, "svc", &svc).await;
		a.authority
			.grant("alice", named(grant(&["svc", "keep"], &[]), "renamed"));
		settle().await;
		cut.crosses().await.unwrap();
		assert_eq!(Tunnel::open(&alice, "svc", &svc).await.said, who("renamed"));

		let reset = Error::Reset(ResetCode::UNAUTHORIZED);
		a.authority.grant("alice", grant(&["keep"], &[]));
		assert_eq!(cut.cut().await, [reset, reset]);
		assert_eq!(alice.refused("svc").await, RefuseCode::UNAUTHORIZED);

		a.authority.grant("alice", grant(&["svc", "keep"], &[]));
		settle().await;
		let mut cut = Tunnel::open(&alice, "svc", &svc).await;
		b.authority.grant("server", grant(&[], &["keep"]));
		assert_eq!(cut.cut().await, [reset, reset]);
		settle().await;
		assert_eq!(alice.refused("svc").await, RefuseCode::UNROUTABLE);
		kept.crosses().await.unwrap();
	});
}

/// A peer whose entry sets a scope carries no tunnel until the entry names where, each way alone.
#[test]
fn a_scoped_peer_carries_tunnels_only_where_named() {
	run(|| async {
		let scopes: [(&[&str], &[&str]); 4] = [(&[], &[]), (&["svc"], &[]), (&[], &["svc"]), (&["svc"], &["svc"])];
		for (dials, accepts) in scopes {
			let mut net = Net::new();
			let (a, b) = pair(&mut net, |peer| {
				let peer = peer.with_import(prefixes(&["media"]));
				let peer = match dials {
					[] => peer,
					dials => peer.with_dial(prefixes(dials)),
				};
				match accepts {
					[] => peer,
					accepts => peer.with_accept(prefixes(accepts)),
				}
			})
			.await;
			for relay in [&a, &b] {
				relay.authority.grant("client", grant(&[""], &[""]));
			}
			let near = net.client(&a, "client").await;
			let far = net.client(&b, "client").await;
			let (at_near, at_far) = (near.accept("svc/near"), far.accept("svc/far"));
			let _outside = far.accept("other");
			settle().await;

			// What A's entry for B lets B accept, A's client may reach there.
			match accepts {
				[] => assert_eq!(near.refused("svc/far").await, RefuseCode::UNROUTABLE),
				_ => drop(Tunnel::open(&near, "svc/far", &at_far).await),
			}
			match dials {
				[] => assert_eq!(far.refused("svc/near").await, RefuseCode::UNROUTABLE),
				_ => drop(Tunnel::open(&far, "svc/near", &at_near).await),
			}
			assert_eq!(near.refused("other").await, RefuseCode::UNROUTABLE);
		}
	});
}

/// A relay whose peers carry only tunnels links to them all the same.
#[test]
fn a_peer_may_carry_tunnels_alone() {
	run(|| async {
		let mut net = Net::new();
		let (a, b) = pair(&mut net, |peer| {
			let peer = peer.with_import(Prefixes::new()).with_export(Prefixes::new());
			peer.with_dial(Prefixes::all()).with_accept(Prefixes::all())
		})
		.await;
		// No MoQ session: only the link.
		let listed = b.sessions.list(&Filter::default());
		assert_eq!(listed.len(), 1, "{listed:?}");
		a.authority.grant("client", grant(&[""], &[]));
		b.authority.grant("client", grant(&[], &[""]));
		let far = net.client(&b, "client").await;
		let accepts = far.accept("svc");
		let near = net.client(&a, "client").await;
		settle().await;
		Tunnel::open(&near, "svc", &accepts).await;
	});
}

/// Pinning a live tunnel dial builds a pinned replacement, then rejects the old leaf on rotation.
#[test]
fn a_live_tunnel_dial_reconciles_leaf_pins() {
	run(|| async {
		let mut net = Net::new();
		let remote = net
			.relay_with_identity(vec![], |options| options.kixel.enabled = Some(true))
			.await;
		let mut relay_grant = moq_auth::Grant::new(Prefixes::all(), Prefixes::all());
		relay_grant.dial = Prefixes::all();
		relay_grant.accept = Prefixes::all();
		remote.authority.grant("relay", linked(relay_grant));
		let dialer = net
			.relay_with_trust(vec![], |options| options.kixel.enabled = Some(true), &remote)
			.await;
		let target = DialTarget::from_peer(
			&remote
				.peer("relay")
				.with_import(Prefixes::all())
				.with_export(Prefixes::all())
				.with_dial(Prefixes::all())
				.with_accept(Prefixes::all()),
		)
		.unwrap();
		let target = tokio::sync::watch::Sender::new(target);
		let _live = dialer.live("live");
		dialer.dial(&target);
		let accepts = remote
			.cluster
			.kixel()
			.unwrap()
			.tunnels()
			.accept(Claim::new(path("svc")))
			.unwrap();
		settle().await;
		assert!(remote.cost("live").is_some(), "the unpinned dial did not connect");
		let dialed = dialer
			.cluster
			.kixel()
			.unwrap()
			.tunnels()
			.dial(dial("svc"), None)
			.await
			.unwrap();
		Tunnel::over(dialed, &accepts).await;

		// [] -> [current] must replace the unpinned client with one carrying a leaf verifier.
		let current = moq_tokio::tls::parse_fingerprint(&remote.fingerprint).unwrap();
		target.send_modify(|target| {
			target.fingerprints = [current].into_iter().collect();
		});
		settle().await;
		assert!(
			remote.cost("live").is_some(),
			"pinning the current leaf dropped the tunnel"
		);
		let dialed = dialer
			.cluster
			.kixel()
			.unwrap()
			.tunnels()
			.dial(dial("svc"), None)
			.await
			.unwrap();
		let mut tunnel = Tunnel::over(dialed, &accepts).await;
		let session_ids = || {
			remote
				.sessions
				.list(&Filter::default())
				.into_iter()
				.map(|session| session.id)
				.collect::<Vec<_>>()
		};
		let pinned_session_ids = session_ids();
		assert_eq!(
			pinned_session_ids.len(),
			1,
			"the pinned replacement was not the only live session"
		);

		// [current] -> [current, other] keeps the same connection and its tunnels.
		let other = moq_tokio::tls::parse_fingerprint(&"11".repeat(32)).unwrap();
		target.send_modify(|target| {
			target.fingerprints = [current, other].into_iter().collect();
		});
		settle().await;
		assert_eq!(
			session_ids(),
			pinned_session_ids,
			"adding an allowed leaf redialed the session"
		);
		tunnel.crosses().await.unwrap();

		// [current, other] -> [other] revokes the current session and its route.
		target.send_modify(|target| {
			target.fingerprints = [other].into_iter().collect();
		});
		settle().await;
		assert!(
			remote.cost("live").is_none(),
			"the revoked current leaf kept the tunnel dial alive"
		);
		drop(tunnel);

		// [other] -> [] takes the changed-dial path without a revocation abort.
		target.send_modify(|target| target.fingerprints.clear());
		settle().await;
		assert!(
			remote.cost("live").is_some(),
			"unpinning the live leaf dropped the tunnel"
		);
		let dialed = dialer
			.cluster
			.kixel()
			.unwrap()
			.tunnels()
			.dial(dial("svc"), None)
			.await
			.unwrap();
		Tunnel::over(dialed, &accepts).await;

		// A replacement carrying the revoked leaf must not be accepted after the change.
		let admissions_before_revocation = remote.authority.0.lock().unwrap().leases.len();
		let revoked = moq_tokio::tls::parse_fingerprint(&"00".repeat(32)).unwrap();
		target.send_modify(|target| {
			target.fingerprints = [revoked].into_iter().collect();
		});
		settle().await;
		assert!(
			remote.authority.0.lock().unwrap().leases.len() == admissions_before_revocation,
			"the revoked leaf was accepted as a new session"
		);
		assert!(
			remote.cost("live").is_none(),
			"the revoked leaf kept the tunnel dial alive"
		);
	});
}

/// A relay with two leaves, and another that trusts both and is about to dial it.
async fn renewing(net: &mut Net) -> (Relay, Relay) {
	let remote = net.relay_with_identity(vec![], |_| {}).await;
	for token in ["relay", "rotated"] {
		remote.authority.grant(token, linked(grant(&[""], &[""])));
	}
	let dialer = net.relay_with_trust(vec![], |_| {}, &remote).await;
	(dialer, remote)
}

/// A session of `a` with `b` retiring for a successor that never serves, as `peer` changes.
async fn retiring(net: &mut Net, a: &Relay, b: &Relay, pins: &[[u8; 32]], peer: dial::PeerTarget) {
	let link = a.cluster.dialed();
	let connect = |target: &DialTarget| {
		let dialer = a.cluster.dialer(target, &link, moq_net::NodeId::random());
		let token = "relay".parse().unwrap();
		let id = a.cluster.next_connection_id();
		dialer.unwrap().unwrap().connect(id, vec![token])
	};
	let mut target = DialTarget::from_peer(&b.peer("relay")).unwrap();
	target.fingerprints = pins.iter().copied().collect();
	let mut leg = connect(&target);
	settle().await;
	leg.changed().await.unwrap();
	assert_eq!(b.authority.admitted("relay"), 1, "the leg did not connect");

	target.url = format!("moqt://{}/", net.host()).parse().unwrap();
	let nowhere = connect(&target);
	let dial = a.cluster.shared.nodes.dial(&target.key);
	sim::spawn(async move {
		let successor = nowhere.connecting.monitor();
		leg.retire(Some(successor), peer, &dial, DRAIN).await;
		// Whole, as its client closes with it.
		drop(nowhere);
	});
	settle().await;
	assert_eq!(b.sessions.list(&Filter::default()).len(), 1, "the leg left too soon");
}

/// A retiring unpinned leg must stop redialing even before its successor syncs.
#[test]
fn a_retiring_link_never_dials_a_revoked_leaf() {
	run(|| async {
		let mut net = Net::new();
		let (a, b) = renewing(&mut net).await;
		let [current, _] = b.leaves.pins();
		let mut target = DialTarget::from_peer(&b.peer("relay")).unwrap();
		target.fingerprints = [current].into();
		let peer = tokio::sync::watch::Sender::new(target);
		retiring(&mut net, &a, &b, &[], peer.subscribe()).await;

		b.leaves.renew(true);
		b.authority.reconnect("relay");
		settle().await;
		assert_eq!(
			b.authority.admitted("relay"),
			0,
			"the old token reached the revoked leaf"
		);
		assert_eq!(b.leaves.renewed(), 0);
		let listed = b.sessions.list(&Filter::default());
		assert!(listed.is_empty(), "the revoked leaf still serves: {listed:?}");
	});
}

/// A retiring session keeps a verifier of its own, which must refuse a leaf the peer no longer
/// allows before the dial presents a token to it, whether the leaf was revoked before or since.
#[test]
fn a_retiring_link_presents_nothing_to_a_revoked_leaf() {
	run(|| async {
		for before in [true, false] {
			let mut net = Net::new();
			let (a, b) = renewing(&mut net).await;
			let [current, next] = b.leaves.pins();
			let mut target = DialTarget::from_peer(&b.peer("relay")).unwrap();
			target.fingerprints = match before {
				true => [current].into(),
				false => [current, next].into(),
			};
			let peer = tokio::sync::watch::Sender::new(target);
			retiring(&mut net, &a, &b, &[current, next], peer.subscribe()).await;

			if !before {
				peer.send_modify(|target| target.fingerprints = [current].into());
				settle().await;
			}
			b.leaves.renew(true);
			b.authority.reconnect("relay");
			settle().await;
			assert!(b.leaves.renewed() > 0, "nothing met the revoked leaf, before: {before}");
			let admitted = b.authority.admitted("relay");
			assert_eq!(admitted, 0, "a revoked leaf was presented the token, before: {before}");
		}
	});
}

#[test]
fn pinning_stops_unpinned_reconnects_before_the_replacement_serves() {
	run(|| async {
		let mut net = Net::new();
		let (a, b) = renewing(&mut net).await;
		let target = tokio::sync::watch::Sender::new(DialTarget::from_peer(&b.peer("relay")).unwrap());
		a.dial(&target);
		settle().await;
		assert_eq!(b.authority.admitted("relay"), 1);

		// Both leaves are trusted, but only the one already serving is pinned.
		b.leaves.renew(true);
		let [current, _] = b.leaves.pins();
		target.send_modify(|target| target.fingerprints = [current].into());
		settle().await;
		assert!(b.leaves.renewed() > 0);
		assert_eq!(b.sessions.list(&Filter::default()).len(), 1);
		b.authority.reconnect("relay");
		settle().await;
		assert_eq!(
			b.authority.admitted("relay"),
			0,
			"a redial presented its token to the unpinned leaf"
		);
	});
}

#[test]
fn pinning_preserves_tunnels_through_goaway() {
	run(|| pin_with_tunnel(true));
}

#[test]
fn pinning_preserves_tunnels_through_delayed_takeover() {
	run(|| pin_with_tunnel(false));
}

async fn pin_with_tunnel(goaway: bool) {
	let mut net = Net::new();
	let (a, b) = renewing(&mut net).await;
	let peer = |token| b.peer(token).with_dial(Prefixes::all()).with_accept(Prefixes::all());
	let _initial = a.cluster.connect(peer("relay")).unwrap();
	a.authority.grant("alice", grant(&[""], &[]));
	b.authority.grant("server", grant(&[], &[""]));
	let server = net.client(&b, "server").await;
	let accepts = server.accept("svc");
	let alice = net.client(&a, "alice").await;
	settle().await;
	let mut tunnel = Tunnel::open(&alice, "svc", &accepts).await;

	b.leaves.renew(true);
	let pinned = |token| peer(token).with_fingerprints([b.leaves.fingerprints[0].clone()]);
	let _pinned = a.cluster.connect(pinned("relay")).unwrap();
	settle().await;
	assert!(b.leaves.renewed() > 0);
	let _rotated;
	if goaway {
		b.authority.reconnect("relay");
		settle().await;
		assert_eq!(b.authority.admitted("relay"), 0);
	} else {
		kio::clock::sleep(DRAIN).await;
		b.leaves.renew(false);
		_rotated = a.cluster.connect(pinned("rotated")).unwrap();
		settle().await;
		assert_eq!(b.authority.admitted("rotated"), 1);
	}
	tunnel.crosses().await.unwrap();
	if goaway {
		assert_eq!(a.cluster.peers().snapshot().peers[0].connections.len(), 1);
		drop(tunnel);
		settle().await;
		assert!(a.cluster.peers().snapshot().peers[0].connections.is_empty());
	}
}

/// A session dialed without pins serves on until its pinned replacement does, but a token rotated
/// meanwhile is for the replacement alone: the old one may be handed over to any trusted leaf.
#[test]
fn a_rotated_token_waits_for_the_pinned_link() {
	run(|| async {
		let mut net = Net::new();
		let (a, b) = renewing(&mut net).await;
		let target = tokio::sync::watch::Sender::new(DialTarget::from_peer(&b.peer("relay")).unwrap());
		a.dial(&target);
		settle().await;
		assert_eq!(b.authority.admitted("relay"), 1, "the dial did not connect");

		// The replacement meets the renewed leaf, which its pins refuse.
		b.leaves.renew(true);
		let [current, _] = b.leaves.pins();
		target.send_modify(|target| target.fingerprints = [current].into());
		settle().await;
		target.send_modify(|target| target.token = Some("rotated".to_owned()));
		settle().await;
		assert!(b.leaves.renewed() > 0, "no replacement met the renewed leaf");
		assert_eq!(b.sessions.list(&Filter::default()).len(), 1, "the allowed session left");
		assert_eq!(b.authority.admitted("rotated"), 0, "the unpinned session presented it");

		b.leaves.renew(false);
		kio::clock::sleep(SETTLE * 6).await;
		assert_eq!(
			b.authority.admitted("rotated"),
			1,
			"the pinned session did not present it"
		);
		assert_eq!(
			b.sessions.list(&Filter::default()).len(),
			1,
			"the old session outlived it"
		);
	});
}

/// Any host may join a LAN with no secret, so nothing it or this relay dials there carries a
/// tunnel. One that proves it holds the secret is a relay like any other.
#[test]
fn a_lan_neighbour_carries_tunnels_only_by_a_secret() {
	run(|| async {
		for secret in [None, Some("shared")] {
			let lan = LanConfig {
				enabled: Some(true),
				secret: secret.map(Into::into),
				..Default::default()
			};
			let mut net = Net::new();
			let relay = net.relay_with(vec![], |options| options.config.lan = lan.clone()).await;
			relay.cluster.set_lan_credential("proof");
			let granted = relay.cluster.lan_peer_grant();
			assert_eq!(!granted.dial.is_empty(), secret.is_some());
			assert_eq!(!granted.push.is_empty(), secret.is_some());
			assert_eq!(!granted.listen.is_empty(), secret.is_some());

			// A neighbour that dialed in.
			let url = format!("moqt://{}{}/proof", relay.addr, CLUSTER_PATH);
			let neighbour = net.reach(&url, "", Role::Mesh).await;
			neighbour.link.peer().await.unwrap();
			let accepts = relay
				.cluster
				.kixel()
				.unwrap()
				.tunnels()
				.accept(Claim::new(path("svc")))
				.unwrap();
			settle().await;
			match secret {
				None => assert_eq!(neighbour.refused("svc").await, RefuseCode::UNAUTHORIZED),
				Some(_) => {
					let dialed = neighbour.port.dial(dial("svc").with_metadata(who("alice"))).unwrap();
					assert_eq!(Tunnel::over(dialed, &accepts).await.said, who("alice"));
				}
			}

			// One that only advertised itself, which another relay dials.
			let dialer = net.relay(vec![]).await;
			let url: url::Url = url.parse().unwrap();
			let target = DialTarget {
				key: PeerKey::canonicalize(&format!("moqt://{}/", relay.addr)),
				url: url.clone(),
				urls: vec![url],
				cost: None,
				fingerprints: [moq_tokio::tls::parse_fingerprint(&relay.fingerprint).unwrap()]
					.into_iter()
					.collect(),
				lan: true,
				upstream: false,
				priority: lan.priority(),
				scope: lan.scope(),
				token: None,
			};
			let target = tokio::sync::watch::Sender::new(target);
			let _live = dialer.live("live");
			dialer.dial(&target);
			let accepts = (dialer.cluster.kixel().unwrap().tunnels())
				.accept(Claim::new(path("lan")))
				.unwrap();
			settle().await;
			assert!(relay.cost("live").is_some(), "no MoQ from who dials");
			let tunnels = relay.cluster.kixel().unwrap().tunnels();
			match secret {
				None => {
					let refused = tunnels.dial(dial("lan"), None).await.map(drop);
					assert_eq!(refused, Err(Error::Refused(RefuseCode::UNROUTABLE)));
				}
				Some(_) => {
					let dialed = tunnels.dial(dial("lan"), None).await.unwrap();
					Tunnel::over(dialed, &accepts).await;
				}
			}
		}
	});
}

/// A relay's own dials say what its configuration does, and never pass for a client's.
#[test]
fn a_relay_dials_and_accepts_for_itself() {
	run(|| async {
		let mut net = Net::new();
		let b = net.relay(vec![]).await;
		b.authority.grant("relay", linked(grant(&[""], &[""])));
		let peers = vec![b.peer("relay")];
		let a = net
			.relay_with(peers, |options| {
				options.kixel.metadata = BTreeMap::from([("user".to_owned(), "relay a".to_owned())]);
			})
			.await;
		b.authority.grant("alice", named(grant(&["ops"], &["svc"]), "alice"));
		let alice = net.client(&b, "alice").await;
		let svc = alice.accept("svc");
		let ops = a
			.cluster
			.kixel()
			.unwrap()
			.tunnels()
			.accept(Claim::new(path("ops")))
			.unwrap();
		settle().await;

		let tunnels = a.cluster.kixel().unwrap().tunnels();
		let dialed = tunnels.dial(dial("svc"), None).await.unwrap();
		assert_eq!(Tunnel::over(dialed, &svc).await.said, who("relay a"));
		let dialed = tunnels.dial(dial("svc"), Some(who("a job"))).await.unwrap();
		assert_eq!(Tunnel::over(dialed, &svc).await.said, who("a job"));
		assert_eq!(Tunnel::open(&alice, "ops", &ops).await.said, who("alice"));
	});
}

/// Have `a` dial `b`, presenting `token` until the sender says another.
fn follow(a: &Relay, b: &Relay, token: &str) -> impl Fn(&str) + use<> {
	let rotate = tokio::sync::watch::Sender::new(DialTarget::from_peer(&b.peer(token)).unwrap());
	a.dial(&rotate);
	move |token| rotate.send_modify(|target| target.token = Some(token.to_owned()))
}

/// The token a peer is dialed with is renewed on the live link, and one it refuses is tried again.
#[test]
fn a_peer_link_presents_a_rotated_token() {
	run(|| async {
		let mut net = Net::new();
		let b = net.relay(vec![]).await;
		b.authority.grant("first", linked(grant(&[""], &[""])));
		b.authority.grant("server", grant(&[], &[""]));
		let server = net.client(&b, "server").await;
		let accepts = server.accept("svc");
		let a = net.relay(vec![]).await;
		a.authority.grant("alice", grant(&[""], &[]));
		let alice = net.client(&a, "alice").await;

		let rotate = follow(&a, &b, "first");
		settle().await;
		let mut tunnel = Tunnel::open(&alice, "svc", &accepts).await;

		// Not known yet: the link keeps the token it has until a retry is granted.
		rotate("second");
		settle().await;
		tunnel.crosses().await.unwrap();
		b.authority.grant("second", linked(grant(&[""], &[""])));
		kio::clock::sleep(SETTLE * 6).await;
		b.authority.revoke("first");
		settle().await;
		tunnel.crosses().await.unwrap();
		Tunnel::open(&alice, "svc", &accepts).await;
	});
}

/// A relay that leaves is dialed again elsewhere only once it is back, and one that drains keeps
/// the tunnels it has until they end.
#[test]
fn a_draining_relay_waits_for_its_tunnels() {
	run(|| async {
		let mut net = Net::new();
		let (a, b) = pair(&mut net, |peer| peer).await;
		a.authority.grant("alice", grant(&[""], &[]));
		b.authority.grant("server", grant(&[], &[""]));
		let server = net.client(&b, "server").await;
		let accepts = server.accept("svc");
		let alice = net.client(&a, "alice").await;
		settle().await;
		let mut tunnel = Tunnel::open(&alice, "svc", &accepts).await;

		// The relay that dialed the other leaves: its client hears so, and its tunnel lasts.
		a.stop.start();
		let goaway = alice.link.draining();
		kio::wait(|waiter| goaway.poll(waiter)).await.unwrap();
		settle().await;
		tunnel.crosses().await.unwrap();
		assert!(a.observer.deadline().is_some());

		drop(tunnel);
		alice.link.close(CloseCode::NO_ERROR, "leaving");
		kio::clock::timeout(DRAIN / 2, a.observer.drained())
			.await
			.expect("the drain waited on nothing");
	});
}

/// A peer that asks its links to leave is dialed again, and the tunnels over the old one end on
/// their own time.
#[test]
fn a_replaced_link_keeps_its_tunnels() {
	run(|| async {
		let mut net = Net::new();
		let (a, b) = pair(&mut net, |peer| {
			peer.with_import(Prefixes::new())
				.with_export(Prefixes::new())
				.with_dial(Prefixes::all())
				.with_accept(Prefixes::all())
		})
		.await;
		a.authority.grant("alice", grant(&[""], &[]));
		b.authority.grant("server", grant(&[], &[""]));
		let server = net.client(&b, "server").await;
		let accepts = server.accept("svc");
		let alice = net.client(&a, "alice").await;
		settle().await;
		let links = || b.sessions.list(&Filter::default()).len() - 1;
		let mut tunnel = Tunnel::open(&alice, "svc", &accepts).await;
		assert_eq!(links(), 1);

		b.authority.reconnect("relay");
		settle().await;
		assert_eq!(links(), 2);
		tunnel.crosses().await.unwrap();
		drop(tunnel);
		settle().await;
		assert_eq!(links(), 1, "the old link outlived its last tunnel");
		Tunnel::open(&alice, "svc", &accepts).await;
	});
}

/// A link with no tunnel over it gives way to another without a moment when nothing leads on.
#[test]
fn a_replaced_link_never_loses_its_claims() {
	run(|| async {
		let mut net = Net::new();
		let (a, b) = pair(&mut net, |peer| {
			peer.with_import(Prefixes::new())
				.with_export(Prefixes::new())
				.with_dial(Prefixes::all())
				.with_accept(Prefixes::all())
		})
		.await;
		const LATENCY: Duration = Duration::from_millis(20);
		// Long enough that a link is up well before it has heard the claims behind it.
		net.impair(&a, &b, |path| path.latency = LATENCY);
		b.authority.grant("server", grant(&[], &[""]));
		let server = net.client(&b, "server").await;
		let accepts = server.accept("svc");
		sim::spawn(async move {
			loop {
				drop(accepts.accept().await.accept());
			}
		});
		settle().await;

		let links = || {
			let listed = b.sessions.list(&Filter::default());
			listed.into_iter().map(|session| session.id).collect::<Vec<_>>()
		};
		let before = links();
		b.authority.reconnect("relay");
		// Nothing is over the old link by the time the new one is answered, so nothing holds it.
		while links() == before {
			kio::clock::sleep(Duration::from_millis(1)).await;
		}
		kio::clock::sleep(LATENCY).await;
		let mut dials = Vec::new();
		for _ in 0..40 {
			kio::clock::sleep(Duration::from_millis(5)).await;
			let mut dialed = a
				.cluster
				.kixel()
				.unwrap()
				.tunnels()
				.dial(dial("svc"), None)
				.await
				.expect("no way on");
			dials.push(sim::spawn(async move { dialed.answer.accepted().await.map(drop) }));
		}
		for dialed in dials {
			dialed.await.unwrap().expect("cut on the way");
		}
		settle().await;
		assert_eq!(links().len(), before.len(), "the old link outlived its last tunnel");
		assert_ne!(links(), before);
	});
}

/// A token whose grant no live link can take is presented on another, which takes over.
#[test]
fn a_refused_token_moves_to_a_new_link() {
	run(|| async {
		let mut net = Net::new();
		let b = net.relay(vec![]).await;
		b.authority.grant("first", linked(grant(&[""], &[""])));
		let mut elsewhere = linked(grant(&[""], &[""]));
		elsewhere.root = Some("org".to_owned());
		b.authority.grant("second", elsewhere);
		b.authority.grant("server", grant(&[], &[""]));
		let server = net.client(&b, "server").await;
		let (top, org) = (server.accept("svc"), server.accept("org/svc"));
		let a = net.relay(vec![]).await;
		a.authority.grant("alice", grant(&[""], &[]));
		let alice = net.client(&a, "alice").await;

		let rotate = follow(&a, &b, "first");
		settle().await;
		let mut tunnel = Tunnel::open(&alice, "svc", &top).await;

		rotate("second");
		settle().await;
		tunnel.crosses().await.unwrap();
		Tunnel::open(&alice, "svc", &org).await;
		drop(tunnel);
		settle().await;
		b.authority.revoke("first");
		settle().await;
		Tunnel::open(&alice, "svc", &org).await;
	});
}

/// A peer dialed at another price keeps the tunnels it has, over the link they are on. One no longer
/// dialed, or dialed for less, has nothing left of what it lost at once, on any link.
#[test]
fn a_repriced_peer_keeps_its_tunnels_until_removed_or_narrowed() {
	run(|| async {
		for removed in [true, false] {
			let mut net = Net::new();
			let b = net.relay(vec![]).await;
			b.authority.grant("relay", linked(grant(&[""], &[""])));
			let a = net.relay(vec![]).await;
			for relay in [&a, &b] {
				relay.authority.grant("client", grant(&[""], &[""]));
			}
			let alone = |peer: Peer| peer.with_import(Prefixes::new()).with_export(Prefixes::new());
			let all = |peer: Peer| alone(peer).with_dial(Prefixes::all()).with_accept(Prefixes::all());
			let dialed = a.cluster.connect(all(b.peer("relay")).with_cost(1)).unwrap();
			let near = net.client(&a, "client").await;
			let far = net.client(&b, "client").await;
			let (at_near, at_far) = (near.accept("near"), far.accept("far"));
			settle().await;
			let links = || b.sessions.list(&Filter::default()).len() - 1;
			let mut out = Tunnel::open(&near, "far", &at_far).await;
			let mut inward = Tunnel::open(&far, "near", &at_near).await;
			assert_eq!(links(), 1);

			let dearer = all(b.peer("relay")).with_cost(10).with_priority(-1);
			let repriced = a.cluster.connect(dearer).unwrap();
			drop(dialed);
			settle().await;
			assert_eq!(links(), 2);
			out.crosses().await.unwrap();
			inward.crosses().await.unwrap();
			let mut kept = Tunnel::open(&near, "far", &at_far).await;
			drop((out, inward));
			settle().await;
			assert_eq!(links(), 1, "the old link outlived its last tunnel");
			kept.crosses().await.unwrap();

			let dearest = a.cluster.connect(all(b.peer("relay")).with_cost(20)).unwrap();
			drop(repriced);
			settle().await;
			let mut newest = Tunnel::open(&far, "near", &at_near).await;
			assert_eq!(links(), 2);

			// All but the way in.
			let _less = (!removed).then(|| {
				let less = alone(b.peer("relay")).with_accept(Prefixes::all());
				a.cluster.connect(less).unwrap()
			});
			drop(dearest);
			let lost = Error::Reset(ResetCode::SESSION_CLOSED);
			for tunnel in [&mut kept, &mut newest] {
				let cut = kio::clock::timeout(Duration::from_secs(1), tunnel.cut()).await;
				assert_eq!(cut.expect("cut only after a grace"), [lost, lost]);
			}
			settle().await;
			match removed {
				true => assert_eq!(near.refused("far").await, RefuseCode::UNROUTABLE),
				false => drop(Tunnel::open(&near, "far", &at_far).await),
			}
			assert_eq!(far.refused("near").await, RefuseCode::UNROUTABLE);
		}
	});
}

/// A peer dialed at another price offers its routes at that price, over one session.
#[test]
fn a_repriced_peer_offers_its_routes_anew() {
	run(|| async {
		let mut net = Net::new();
		let b = net.relay(vec![]).await;
		b.authority
			.grant("relay", linked(moq_auth::Grant::new(Prefixes::all(), Prefixes::all())));
		let a = net.relay(vec![]).await;
		let _live = b.live("live");
		let mut held = Vec::new();
		for price in [3, 9] {
			held.push(a.cluster.connect(b.peer("relay").with_cost(price)).unwrap());
			settle().await;
			assert_eq!(a.cost("live"), Some(price));
			assert_eq!(b.sessions.list(&Filter::default()).len(), 1);
			assert_eq!(a.cluster.peers().snapshot().peers[0].connections.len(), 1);
		}
	});
}

/// A link that outlived the token it was dialed with keeps the one it was renewed with while its
/// tunnels end, whether another link replaces it or this relay leaves.
#[test]
fn a_renewed_link_keeps_its_token_to_the_end() {
	run(|| async {
		for leaves in [true, false] {
			let mut net = Net::new();
			let b = net.relay(vec![]).await;
			for token in ["first", "second"] {
				b.authority.grant(token, linked(grant(&[""], &[""])));
			}
			let mut elsewhere = linked(grant(&[""], &[""]));
			elsewhere.root = Some("org".to_owned());
			b.authority.grant("third", elsewhere);
			b.authority.grant("server", grant(&[], &[""]));
			let server = net.client(&b, "server").await;
			let accepts = server.accept("svc");
			let a = net.relay(vec![]).await;
			a.authority.grant("alice", grant(&[""], &[]));
			let alice = net.client(&a, "alice").await;

			let rotate = follow(&a, &b, "first");
			settle().await;
			let mut tunnel = Tunnel::open(&alice, "svc", &accepts).await;
			rotate("second");
			settle().await;
			b.authority.revoke("first");
			settle().await;
			tunnel.crosses().await.unwrap();

			match leaves {
				true => a.stop.start(),
				false => rotate("third"),
			}
			settle().await;
			tunnel.crosses().await.unwrap();
		}
	});
}

/// A link closes once the relay that replaced it has nothing left to send, which a slow reader at
/// the other relay is nowhere near done with. It reads all of it, whichever token still covers the
/// tunnel, though the relay had paused the stream as the link closed.
#[test]
fn a_slow_reader_outlasts_the_link_it_reads_from() {
	run(|| async {
		const HEAD: usize = 2_000_000;
		const TAIL: usize = 400_000;
		for renewed in [false, true] {
			let mut net = Net::new();
			let b = net.relay(vec![]).await;
			for token in ["first", "second"] {
				b.authority.grant(token, linked(grant(&[""], &[""])));
			}
			let mut elsewhere = linked(grant(&[""], &[""]));
			elsewhere.root = Some("org".to_owned());
			b.authority.grant("third", elsewhere);
			let tunnels = b.cluster.kixel().unwrap().tunnels();
			let accepts = tunnels.accept(Claim::new(path("svc"))).unwrap();
			let a = net.relay(vec![]).await;
			a.authority.grant("alice", grant(&[""], &[]));
			let alice = net.client(&a, "alice").await;

			let rotate = follow(&a, &b, "first");
			settle().await;
			let Tunnel { near, far, .. } = Tunnel::open(&alice, "svc", &accepts).await;
			if renewed {
				rotate("second");
				settle().await;
				b.authority.revoke("first");
				settle().await;
			}
			let links = || b.sessions.list(&Filter::default()).len();
			rotate("third");
			settle().await;
			assert_eq!(links(), 2);

			let ((mut send, _back), (mut reply, mut recv)) = (near, far);
			reply.finish().unwrap();
			let sent: Vec<u8> = (0..HEAD + TAIL).map(|at| (at / 1000) as u8).collect();
			let (head, tail) = sent.split_at(HEAD);
			let mut read = Vec::new();
			// Read as fast as it comes, so the relay grants the stream far more than it reads ahead.
			let writing = async { write(&mut send, head.to_vec().into()).await.unwrap() };
			let reading = async {
				while read.len() < HEAD {
					read.extend(recv.read_chunk(usize::MAX).await.unwrap().unwrap());
				}
			};
			futures_util::future::join(writing, reading).await;
			settle().await;

			// The rest crosses at once, and the relay pauses the stream until the reader makes room.
			let bytes = tail.to_vec();
			sim::spawn(async move {
				write(&mut send, bytes.into()).await.unwrap();
				send.finish().unwrap();
				let _ = send.closed().await;
			});
			let mut left = None;
			while let Some(chunk) = recv.read_chunk(2000).await.expect("cut short") {
				read.extend_from_slice(&chunk);
				if left.is_none() && links() == 1 {
					left = Some(sent.len() - read.len());
				}
				kio::clock::sleep(Duration::from_millis(20)).await;
			}
			assert!(read == sent);
			// More than the relay reads ahead, so some waited in the transport.
			let left = left.expect("the old link outlived its last tunnel");
			assert!(left > 128 << 10, "only {left} bytes were left");
		}
	});
}

/// Dials reach a peer again once it is back.
#[test]
fn a_lost_link_is_dialed_again() {
	run(|| async {
		let mut net = Net::new();
		let (a, b) = pair(&mut net, |peer| peer).await;
		a.authority.grant("alice", grant(&[""], &[]));
		b.authority.grant("server", grant(&[], &[""]));
		let server = net.client(&b, "server").await;
		let accepts = server.accept("svc");
		let alice = net.client(&a, "alice").await;
		settle().await;
		let mut tunnel = Tunnel::open(&alice, "svc", &accepts).await;

		// Its lease ending closes the link, and the tunnel with it.
		b.authority.revoke("relay");
		let [near, _far] = tunnel.cut().await;
		assert_eq!(near, Error::Reset(ResetCode::SESSION_CLOSED));
		assert_eq!(alice.refused("svc").await, RefuseCode::UNROUTABLE);
		b.authority.grant("relay", linked(grant(&[""], &[""])));
		kio::clock::sleep(SETTLE * 6).await;
		Tunnel::open(&alice, "svc", &accepts).await;
	});
}

/// A flow `near` dials at `at` to `acceptor`: the dialer's end, then the acceptor's.
async fn flow(near: &End, at: &str, acceptor: &datagram::Acceptor) -> (datagram::Flow, datagram::Flow) {
	let mut dialing = near.flow_port.dial(dial(at)).unwrap();
	let far = acceptor.accept().await.accept();
	let flow = (dialing.accepted().await.unwrap(), far);
	flow_crosses(&flow).await;
	flow
}

/// Nothing here loses a packet, so every datagram arrives.
async fn flow_crosses((near, far): &(datagram::Flow, datagram::Flow)) {
	for (from, to) in [(near, far), (far, near)] {
		let payload = vec![7; from.max_datagram_size()];
		from.send(payload.clone()).unwrap();
		assert_eq!(to.recv().await.unwrap().unwrap(), payload);
	}
}

async fn flow_refused(near: &End, at: &str) -> RefuseCode {
	match near.flow_port.dial(dial(at)).unwrap().accepted().await {
		Err(Error::Refused(code)) => code,
		other => panic!("{other:?}"),
	}
}

/// Flows cross relays under the same grants as tunnels, by claims of their own: what a grant says
/// of MoQ opens none, one that no longer covers a flow cuts it, and each client has room for so
/// many.
#[test]
fn datagram_flows_cross_relays_under_their_grants() {
	run(|| async {
		let mut net = Net::new();
		let b = net.relay(vec![]).await;
		b.authority.grant("relay", linked(grant(&[""], &[""])));
		let a = net
			.relay_with(vec![b.peer("relay")], |options| options.kixel.client.flows = 2)
			.await;
		a.authority.grant("alice", named(grant(&["svc"], &[]), "alice"));
		let everything = moq_auth::Grant::new(Prefixes::all(), Prefixes::all());
		for relay in [&a, &b] {
			relay.authority.grant("viewer", everything.clone());
		}
		b.authority.grant("server", grant(&[], &["svc"]));
		let server = net.client(&b, "server").await;
		let publisher = net.client(&b, "viewer").await;
		let alice = net.client(&a, "alice").await;
		let viewer = net.client(&a, "viewer").await;
		let accepts = server.flows.accept(Claim::new(path("svc"))).unwrap();
		let _ungranted = publisher.flows.accept(Claim::new(path("svc/media"))).unwrap();
		let _tunnels = server.accept("svc/tunnel");
		settle().await;

		assert_eq!(flow_refused(&viewer, "svc").await, RefuseCode::UNAUTHORIZED);
		// The claim nobody granted is not taken, and that of a tunnel is not a flow's.
		for at in ["svc/media", "svc/tunnel"] {
			let mut dialing = alice.flow_port.dial(dial(at)).unwrap();
			let incoming = accepts.accept().await;
			assert_eq!(*incoming.metadata(), who("alice"));
			incoming.refuse(RefuseCode::REFUSED);
			dialing.accepted().await.unwrap_err();
		}

		let first = flow(&alice, "svc/1", &accepts).await;
		let second = flow(&alice, "svc/2", &accepts).await;
		assert_eq!(flow_refused(&alice, "svc/3").await, RefuseCode::NO_CAPACITY);
		// Tunnels have room of their own.
		assert_eq!(alice.refused("svc/3").await, RefuseCode::UNROUTABLE);

		let cut = Err(Error::Reset(ResetCode::UNAUTHORIZED));
		a.authority.grant("alice", grant(&["svc/2"], &[]));
		assert_eq!((first.0.recv().await, first.1.recv().await), (cut.clone(), cut.clone()));
		assert_eq!(flow_refused(&alice, "svc/1").await, RefuseCode::UNAUTHORIZED);
		flow_crosses(&second).await;
		b.authority.grant("server", grant(&[], &["other"]));
		assert_eq!((second.0.recv().await, second.1.recv().await), (cut.clone(), cut));
	});
}

/// What an end sent before it was done with a flow reaches the other, across relays, though the end
/// shares a packet with it, or they wait in line for seconds.
#[test]
fn the_last_datagrams_of_a_flow_come_before_its_end() {
	run(|| async {
		let mut net = Net::new();
		let b = net.relay(vec![]).await;
		b.authority.grant("relay", linked(grant(&[""], &[""])));
		b.authority.grant("server", grant(&[], &["svc"]));
		let a = net.relay(vec![b.peer("relay")]).await;
		a.authority.grant("client", grant(&["svc"], &[]));
		// Room for all of the longest burst below, which takes over 2 s to cross.
		net.impair(&a, &b, |path| {
			path.link.bottleneck = Some(moq_tokio::quic::driver::sim::Bottleneck::timed(
				25_000,
				Duration::from_secs(4),
			));
		});
		let server = net.client(&b, "server").await;
		let client = net.client(&a, "client").await;
		let accepts = server.flows.accept(Claim::new(path("svc"))).unwrap();
		settle().await;

		for (count, size) in [(1, 1), (100, 1), (60, 1000)] {
			let (near, far) = flow(&client, "svc/a", &accepts).await;
			let (idle, other) = flow(&client, "svc/b", &accepts).await;
			for (from, to) in [(near, far), (other, idle)] {
				for n in 0..count {
					from.send(vec![n; size]).unwrap();
				}
				drop(from);
				for n in 0..count {
					assert_eq!(to.recv().await, Ok(Some(vec![n; size].into())), "{count} of {size}");
				}
				assert_eq!(to.recv().await, Ok(None));
			}
		}
	});
}

/// Each side of a client's link keeps to its own limits.
#[test]
fn a_client_past_its_limit_is_refused() {
	run(|| async {
		let mut net = Net::new();
		let relay = net.relay_with(vec![], |options| options.kixel.client.tunnels = 2).await;
		relay.authority.grant("alice", grant(&[""], &["loop"]));
		relay.authority.grant("server", grant(&[], &["svc"]));
		let alice = net.client(&relay, "alice").await;
		let server = net.client(&relay, "server").await;
		let (accepts, _own) = (server.accept("svc"), alice.accept("loop"));
		settle().await;
		// A relay never sends a dial back over the link it came in on.
		assert_eq!(alice.refused("loop").await, RefuseCode::UNROUTABLE);
		let _held = [
			Tunnel::open(&alice, "svc", &accepts).await,
			Tunnel::open(&alice, "svc", &accepts).await,
		];
		assert_eq!(alice.refused("svc").await, RefuseCode::NO_CAPACITY);
	});
}

/// Clients behind another relay that accept at one prefix share its tunnels, and one with no room
/// hands a dial on to the other with the bytes it came with.
#[test]
fn clients_that_accept_alike_share_the_tunnels() {
	run(|| async {
		let mut net = Net::new();
		let (a, b) = pair(&mut net, |peer| peer).await;
		a.authority.grant("alice", grant(&["svc"], &[]));
		b.authority.grant("server", grant(&[], &["svc"]));
		let (one, two) = (net.client(&b, "server").await, net.client(&b, "server").await);
		let (first, second) = (one.accept("svc"), two.accept("svc"));
		let alice = net.client(&a, "alice").await;
		settle().await;

		// With as many on each, the next goes to either.
		let mut held = Vec::new();
		for _ in 0..4 {
			let Dialed {
				mut send, mut answer, ..
			} = alice.dial("svc");
			write(&mut send, Bytes::from_static(b"ping")).await.unwrap();
			let (at, incoming) = kio::wait(|waiter| {
				let polls = [&first, &second].map(|accepts| accepts.poll_accept(waiter));
				(polls.into_iter().enumerate())
					.find_map(|(at, poll)| match poll {
						Poll::Ready(incoming) => Some(Poll::Ready((at, incoming))),
						Poll::Pending => None,
					})
					.unwrap_or(Poll::Pending)
			})
			.await;
			let mut full = incoming;
			assert_eq!(read(full.recv(), 4).await.unwrap(), "ping");
			full.refuse(RefuseCode::NO_CAPACITY);
			let mut incoming = [&second, &first][at].accept().await;
			assert_eq!(read(incoming.recv(), 4).await.unwrap(), "ping");
			held.push((send, incoming.accept(), answer.accepted().await.unwrap()));
		}

		let dialed = alice.dial("svc");
		let mut answer = dialed.answer;
		for _ in 0..2 {
			let incoming = kio::wait(|waiter| {
				let polls = [&first, &second].map(|accepts| accepts.poll_accept(waiter));
				(polls.into_iter()).find(Poll::is_ready).unwrap_or(Poll::Pending)
			})
			.await;
			incoming.refuse(RefuseCode::NO_CAPACITY);
		}
		assert_eq!(
			answer.accepted().await.unwrap_err(),
			Error::Refused(RefuseCode::NO_CAPACITY)
		);
	});
}

/// A client that claims too much loses its own link, and the relays keep theirs.
#[test]
fn a_client_that_claims_too_much_ends_alone() {
	run(|| async {
		let mut net = Net::new();
		let b = net.relay(vec![]).await;
		b.authority.grant("relay", linked(grant(&[""], &[""])));
		b.authority.grant("server", grant(&[], &["svc"]));
		let a = net
			.relay_with(vec![b.peer("relay")], |options| options.client.announces = 4)
			.await;
		a.authority.grant("alice", grant(&["svc"], &[]));
		a.authority.grant("greedy", grant(&[], &["greedy"]));
		let server = net.client(&b, "server").await;
		let accepts = server.accept("svc");
		let alice = net.client(&a, "alice").await;
		let greedy = net.client(&a, "greedy").await;
		settle().await;
		let mut tunnel = Tunnel::open(&alice, "svc", &accepts).await;

		let mut held: Vec<_> = (0..4).map(|i| greedy.accept(&format!("greedy/{i}"))).collect();
		settle().await;
		assert!(
			greedy.link.closed().now_or_never().is_none(),
			"refused what it may claim"
		);
		held.push(greedy.accept("greedy/4"));
		let closed = greedy.link.closed().await;
		let link::Error::Closed { code, .. } = &closed else {
			panic!("{closed:?}");
		};
		assert_eq!(*code, CloseCode::TOO_MANY_REQUESTS);
		tunnel.crosses().await.unwrap();
	});
}

/// One link carries a broadcast once for every reader behind it, whatever the tunnels beside it
/// carry: neither one that fills the link nor one whose reader is slow delays a group or takes one
/// from the cache.
#[test]
fn a_fan_out_shares_its_link_with_bulk_tunnels() {
	use moq_tokio::quic::driver::sim::Bottleneck;
	run(|| async {
		const GROUPS: u64 = 40;
		const VIEWERS: usize = 8;
		const MEDIA: usize = GROUPS as usize * GROUP;
		/// Bytes per second across the link: five times the media.
		const RATE: usize = 1_250_000;
		const QUEUE: Duration = Duration::from_millis(200);
		/// What each tunnel carries, and how fast the slow one is read: either outlasts the media.
		const BULK: [usize; 2] = [5 * MEDIA, 3 * MEDIA / 2];
		const SLOW: usize = RATE / 4;

		let mut net = Net::new();
		let counted = |options: &mut Options| options.stats = moq_net::stats::Registry::aggregate(Default::default());
		let b = net.relay_with(vec![], counted).await;
		// Each verb reaches its own part of what is there.
		let mut peer = linked(grant(&["svc"], &[]));
		peer.subscribe = prefixes(&["live"]).into();
		b.authority.grant("relay", peer);
		b.authority.grant("server", grant(&[], &[""]));
		let holding = |options: &mut Options| {
			// Room for the media, and not for the tunnels beside it.
			options.cache.as_ref().unwrap().pool.resize(2 * MEDIA as u64);
		};
		let a = net.relay_with(vec![b.peer("relay")], holding).await;
		a.authority.grant("dialer", grant(&[""], &[]));
		let reads = moq_auth::Grant::new(Prefixes::new(), Prefixes::all());
		a.authority.grant("viewer", reads);
		net.impair(&a, &b, |path| {
			path.latency = Duration::from_millis(20);
			path.link.bottleneck = Some(Bottleneck::timed(RATE as u64, QUEUE));
		});
		let server = net.client(&b, "server").await;
		let accepts = server.accept("svc");
		let _other_verb = (server.accept("live"), b.live("svc"));
		let mut live = b.publish("live");
		let dialer = net.client(&a, "dialer").await;
		let mut viewers = Vec::new();
		for _ in 0..VIEWERS {
			viewers.push(net.viewer(&a, "viewer").await);
		}
		settle().await;
		assert_eq!(b.protocols(), [kixel_net::ALPN; 2], "the relay's link and the server's");

		let bulk = async |bytes: usize, rate: Option<usize>| {
			let Tunnel { near, far, .. } = Tunnel::open(&dialer, "svc", &accepts).await;
			let (mut send, mut recv) = (far.0, near.1);
			let sends = async {
				write(&mut send, vec![b'x'; bytes].into()).await.unwrap();
				send.finish().unwrap();
			};
			let reads = async {
				let mut read = 0;
				while let Some(chunk) = recv.read_chunk(usize::MAX).await.unwrap() {
					read += chunk.len();
					if let Some(rate) = rate {
						kio::clock::sleep(Duration::from_secs(1) * chunk.len() as u32 / rate as u32).await;
					}
				}
				assert_eq!(read, bytes);
			};
			tokio::join!(sends, reads);
			kio::clock::now()
		};
		let media = async {
			// Every reader waits by then, so none has a backlog.
			kio::clock::sleep(INTERVAL).await;
			live.write(0..GROUPS).await;
			kio::clock::now()
		};
		let viewing = futures_util::future::join_all(viewers.iter().map(|viewer| viewer.read("live", 0..GROUPS)));
		let (waits, written, full, slow) = tokio::join!(viewing, media, bulk(BULK[0], None), bulk(BULK[1], Some(SLOW)));
		assert!(full > written && slow > written, "a tunnel ended before the media");
		let waited = waits.into_iter().max().unwrap();
		// What is in the link's queue is all a group waits for.
		assert!(
			waited <= INTERVAL + QUEUE,
			"a group came {waited:?} after the one before it"
		);

		// Every group is still there, without a word from the other relay.
		net.impair(&a, &b, |path| path.link.loss = 1.0);
		let late = net.viewer(&a, "viewer").await;
		let track = late.track("live").await;
		for key in 0..GROUPS {
			let mut group = track.fetch_group(key, None).await.unwrap();
			assert_eq!(group.read_frame().await.unwrap().unwrap().payload.len(), GROUP);
		}
		let served: Vec<_> = (b.cluster.stats.snapshot().traffic().into_iter())
			.filter(|(_, role, _)| *role == moq_net::stats::Role::Publisher)
			.map(|(_, _, row)| (row.subscriptions_started, row.fetches, row.groups))
			.collect();
		assert_eq!(served, [(1, 0, GROUPS)], "one copy crossed for every reader");

		assert_eq!(a.cost("svc"), None, "subscribed to what it may only dial");
		assert_eq!(dialer.refused("live").await, RefuseCode::UNROUTABLE);
	});
}

/// Relays link only where both are told to, and speak moq-lite-07 otherwise, with broadcasts crossing
/// either way.
#[test]
fn relays_speak_moq_lite_unless_both_take_links() {
	run(|| async {
		for (dials, accepts) in [(false, false), (true, false), (false, true), (true, true)] {
			let mut net = Net::new();
			// Off is the default.
			let set = |links: bool| {
				move |options: &mut Options| {
					options.kixel = Default::default();
					options.kixel.enabled = links.then_some(true);
				}
			};
			let b = net.relay_with(vec![], set(accepts)).await;
			let all = moq_auth::Grant::new(Prefixes::all(), Prefixes::all());
			b.authority.grant("relay", linked(all));
			let a = net.relay_with(vec![b.peer("relay")], set(dials)).await;
			let _live = (a.live("a"), b.live("b"));
			settle().await;
			let protocol = match dials && accepts {
				true => kixel_net::ALPN,
				false => "moq-lite-07",
			};
			assert_eq!(b.protocols(), [protocol], "{dials} to {accepts}");
			assert!(a.cost("b").is_some() && b.cost("a").is_some(), "{dials} to {accepts}");
		}
	});
}

/// A reader two relays from the publisher moves between a path over links and one over moq-lite-07,
/// whichever it starts on, and misses nothing.
#[test]
fn a_reader_fails_over_between_links_and_moq_lite() {
	// Past the time a dead connection takes to be noticed.
	const GROUPS: u64 = 200;
	run(|| async {
		for links_first in [true, false] {
			let mut net = Net::new();
			let all = || linked(moq_auth::Grant::new(Prefixes::all(), Prefixes::all()));
			let source = net.relay(vec![]).await;
			source.authority.grant("relay", all());
			let linking = net.relay(vec![source.peer("relay")]).await;
			let older = |options: &mut Options| options.kixel.enabled = Some(false);
			let plain = net.relay_with(vec![source.peer("relay")], older).await;
			let (first, second) = match links_first {
				true => (&linking, &plain),
				false => (&plain, &linking),
			};
			for relay in [first, second] {
				relay.authority.grant("relay", all());
			}
			let edge = net
				.relay(vec![
					first.peer("relay").with_cost(1),
					second.peer("relay").with_cost(10),
				])
				.await;
			edge.authority
				.grant("viewer", moq_auth::Grant::new(Prefixes::new(), Prefixes::all()));
			let mut live = source.publish("live");
			let viewer = net.viewer(&edge, "viewer").await;
			settle().await;
			assert_eq!(linking.protocols(), [kixel_net::ALPN]);
			assert_eq!(plain.protocols(), ["moq-lite-07"]);
			let mut hops = source.protocols();
			hops.sort();
			assert_eq!(hops, [kixel_net::ALPN, "moq-lite-07"]);

			let cost = edge.cost("live").unwrap();
			let cut = async {
				kio::clock::sleep(10 * INTERVAL).await;
				net.impair(&edge, first, |path| path.link.loss = 1.0);
			};
			tokio::join!(viewer.read("live", 0..GROUPS), live.write(0..GROUPS), cut);
			assert!(edge.cost("live").unwrap() > cost, "still over the path that was cut");
		}
	});
}

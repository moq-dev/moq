//! Tunnels across relays, over QUIC between simulated hosts.

use std::{
	collections::{BTreeMap, HashMap},
	net::{IpAddr, Ipv4Addr, SocketAddr},
	sync::{Arc, Mutex},
};

use bytes::Bytes;
use futures::FutureExt as _;
use kio::clock::sim;
use kixel_net::{
	Path, Prefix, Prefixes,
	link::{Attach, CloseCode, Presented, ResetCode, Service},
	stream::{
		self, Acceptor, Claim, Dial, Dialed, Error, Incoming, Metadata, Port, RecvStream, RefuseCode, Role, SendStream,
		Switch,
	},
	transport::poll::{RecvStream as _, SendStream as _},
};
use moq_auth::lease;
use moq_tokio::quic::driver::sim::Network;

use super::*;
use crate::{
	Connection,
	cluster::{Config, LanConfig, Options, Peer as ClusterPeer, PeerKey},
	session::{Filter, Registry},
	shutdown,
};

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
	async fn relay(&mut self, peers: Vec<ClusterPeer>) -> Relay {
		self.relay_with(peers, |_| {}).await
	}

	/// [`Self::relay`], with the rest of its options.
	async fn relay_with(&mut self, peers: Vec<ClusterPeer>, options: impl FnOnce(&mut Options)) -> Relay {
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
		set.kixel.enabled = true;
		options(&mut set);
		let lan = set.config.lan.enabled;

		let (cluster, driver) = Cluster::new(set).unwrap();
		sim::spawn(async move { driver.run().await.expect("cluster driver failed") });
		let mut connect = moq_tokio::connect::Config::default();
		connect.tls.insecure = Some(true);
		let cluster = cluster.with_connect(connect, Default::default());
		// Discovery would multicast on the host's network.
		if !lan {
			let started = cluster.clone().start().await.unwrap();
			sim::spawn(async move { started.run().await.expect("cluster failed") });
		}

		let mut config = moq_tokio::server::Config::default();
		config.listen.bind = Some(moq_tokio::listen::Bind::Addr(addr));
		config.listen.tls.generate = vec!["localhost".into()];
		config.sim = Some(self.network.host(addr.ip()));
		config.link = cluster.links(WINDOW);
		let mut listener = config.init().unwrap().listen().await.unwrap();
		let fingerprint = listener.certificates().fingerprints().remove(0);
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
		let mut config = link::Config::new()
			.with_grant(Grant::tunnel())
			.with_service(Service::Stream, Attach::new(switch.node().clone()));
		if !token.is_empty() {
			config = config.with_credential(link::Credential::new(token.to_owned()).unwrap());
		}
		let link = dialed.start(config).unwrap();
		let service = link.service(Service::Stream).unwrap();
		let (port, driver) = switch
			.attach(&service, stream::Config::new(role), kio::clock::now())
			.unwrap();
		sim::spawn(driver.run());
		End {
			link,
			switch,
			port,
			_client: client,
		}
	}
}

struct Relay {
	addr: SocketAddr,
	fingerprint: String,
	cluster: Cluster,
	authority: Authority,
	sessions: Registry,
	stop: shutdown::Trigger,
	observer: shutdown::Observer,
}

impl Relay {
	/// How another relay names this one, presenting `token`.
	fn peer(&self, token: &str) -> ClusterPeer {
		format!("moqt://{}/?jwt={token}", self.addr).parse().unwrap()
	}
}

/// A client's end of its link.
struct End {
	link: moq_tokio::link::Link,
	switch: Switch,
	port: Port,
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
async fn pair(net: &mut Net, peer: impl FnOnce(ClusterPeer) -> ClusterPeer) -> (Relay, Relay) {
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
		for token in ["media", "unknown", ""] {
			let refused = net.reach(&url, token, Role::Client).await;
			let closed = refused.link.closed().await;
			assert_eq!(closed.code(), CloseCode::UNAUTHORIZED, "{token:?}: {closed}");
		}

		let dials = net.client(&relay, "dials").await;
		let accepts = net.client(&relay, "accepts").await;
		let _outside = accepts.accept("other");
		let _ungranted = dials.accept("svc/dials");
		let serving = accepts.accept("svc/accepts");
		settle().await;
		Tunnel::open(&dials, "svc/accepts", &serving).await;
		assert_eq!(dials.refused("svc/dials").await, RefuseCode::UNROUTABLE);
		assert_eq!(dials.refused("other").await, RefuseCode::UNAUTHORIZED);
		assert_eq!(accepts.refused("svc/accepts").await, RefuseCode::UNAUTHORIZED);
	});
}

/// A relay forwards what comes before the answer, however much, to an acceptor that wants it all.
#[test]
fn a_first_flight_may_outgrow_every_buffer() {
	run(|| async {
		const FLIGHT: usize = 1 << 20;
		let mut net = Net::new();
		let (a, b) = pair(&mut net, |peer| peer).await;
		a.authority.grant("alice", grant(&[""], &[]));
		b.authority.grant("server", grant(&[], &[""]));
		let server = net.client(&b, "server").await;
		let accepts = server.accept("svc");
		let alice = net.client(&a, "alice").await;
		settle().await;

		let Dialed {
			mut send, mut answer, ..
		} = alice.dial("svc");
		let writes = async {
			write(&mut send, vec![b'x'; FLIGHT].into()).await.unwrap();
			send.finish().unwrap();
			answer.accepted().await.unwrap()
		};
		let reads = async {
			let mut incoming = accepts.accept().await;
			let mut read = 0;
			while let Some(chunk) = incoming.recv().read_chunk(usize::MAX).await.unwrap() {
				read += chunk.len();
			}
			assert_eq!(read, FLIGHT);
			let (mut send, _recv) = incoming.accept();
			write(&mut send, Bytes::from_static(b"done")).await.unwrap();
			send.finish().unwrap();
		};
		let (mut recv, ()) = tokio::join!(writes, reads);
		assert_eq!(read(&mut recv, 4).await.unwrap(), "done");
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

/// Any host may join a LAN with no secret, so nothing it or this relay dials there carries a
/// tunnel. One that proves it holds the secret is a relay like any other.
#[test]
fn a_lan_neighbour_carries_tunnels_only_by_a_secret() {
	run(|| async {
		for secret in [None, Some("shared")] {
			let lan = LanConfig {
				enabled: true,
				secret: secret.map(Into::into),
				..Default::default()
			};
			let mut net = Net::new();
			let relay = net.relay_with(vec![], |options| options.config.lan = lan.clone()).await;
			relay.cluster.set_lan_credential("proof");
			let granted = relay.cluster.lan_peer_grant();
			assert_eq!(!granted.dial.is_empty(), secret.is_some());

			// A neighbour that dialed in.
			let url = format!("moqt://{}{}/proof", relay.addr, super::super::CLUSTER_PATH);
			let neighbour = net.reach(&url, "", Role::Mesh).await;
			match secret {
				None => {
					let closed = neighbour.link.closed().await;
					assert_eq!(closed.code(), CloseCode::UNAUTHORIZED, "{closed}");
				}
				Some(_) => {
					neighbour.link.peer().await.unwrap();
					let accepts = relay
						.cluster
						.tunnels()
						.unwrap()
						.accept(Claim::new(path("svc")))
						.unwrap();
					settle().await;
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
				fingerprint: Some(relay.fingerprint.clone()),
				lan: true,
				upstream: false,
				priority: lan.priority(),
				scope: lan.scope(),
				token: None,
			};
			let credential = Credential::new(
				tokio::sync::watch::channel(target).1,
				&tokio::sync::watch::channel(None).1,
			);
			let mut dialing = std::pin::pin!(super::run(&dialer.cluster, credential));
			let ended = kio::clock::timeout(SETTLE, dialing.as_mut()).await.is_ok();
			assert_eq!(ended, secret.is_none(), "dialed one that is not believed");
			if !ended {
				let accepts = dialer
					.cluster
					.tunnels()
					.unwrap()
					.accept(Claim::new(path("lan")))
					.unwrap();
				settle().await;
				let dialed = relay.cluster.tunnels().unwrap().dial(dial("lan")).await.unwrap();
				Tunnel::over(dialed, &accepts).await;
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
		let ops = a.cluster.tunnels().unwrap().accept(Claim::new(path("ops"))).unwrap();
		settle().await;

		let tunnels = a.cluster.tunnels().unwrap();
		let dialed = tunnels.dial(dial("svc")).await.unwrap();
		assert_eq!(Tunnel::over(dialed, &svc).await.said, who("relay a"));
		let dialed = tunnels.dial(dial("svc").with_metadata(who("a job"))).await.unwrap();
		assert_eq!(Tunnel::over(dialed, &svc).await.said, who("a job"));
		assert_eq!(Tunnel::open(&alice, "ops", &ops).await.said, who("alice"));
	});
}

/// Dial tunnels from `a` to `b`, presenting `token` until the sender says another.
fn follow(a: &Relay, b: &Relay, token: &str) -> impl Fn(&str) + use<> {
	let (rotate, peer) = tokio::sync::watch::channel(DialTarget::from_peer(&b.peer(token)).unwrap());
	let cluster = a.cluster.clone();
	sim::spawn(async move { super::run(&cluster, Credential { peer, cluster: None }).await });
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
		// Long enough that a link is up well before it has heard the claims behind it. Every link
		// leaves from a port of its own, from the first ephemeral one up.
		for port in 49152..49160 {
			let from = SocketAddr::new(a.addr.ip(), port);
			for (from, to) in [(from, b.addr), (b.addr, from)] {
				(net.network).path(from, to, |path| path.latency = LATENCY);
			}
		}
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
			let mut dialed = a.cluster.tunnels().unwrap().dial(dial("svc")).await.expect("no way on");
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
			let alone = |peer: ClusterPeer| peer.with_import(Prefixes::new()).with_export(Prefixes::new());
			let all = |peer: ClusterPeer| alone(peer).with_dial(Prefixes::all()).with_accept(Prefixes::all());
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

/// A peer's MoQ session is dialed anew at another price, beside the link that is replaced.
#[test]
fn a_repriced_peer_offers_its_routes_anew() {
	run(|| async {
		let mut net = Net::new();
		let b = net.relay(vec![]).await;
		b.authority
			.grant("relay", linked(moq_auth::Grant::new(Prefixes::all(), Prefixes::all())));
		let a = net.relay(vec![]).await;
		let _live = (b.cluster.origin)
			.route("live", moq_net::origin::RouteOptions::default())
			.unwrap();
		let cost = || {
			let mut routes = a.cluster.origin.consume().routes();
			std::iter::from_fn(|| routes.try_next())
				.filter(|route| route.announce.prefix.as_str() == "live")
				.map(|route| route.announce.route.cost().value())
				.last()
		};
		let mut held = Vec::new();
		for price in [3, 9] {
			held.push(a.cluster.connect(b.peer("relay").with_cost(price)).unwrap());
			settle().await;
			assert_eq!(cost(), Some(price));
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

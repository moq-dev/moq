//! Upgrading a relay in place: the new relay takes over the old one's sockets and
//! serves beside it while the old one drains.
//!
//! Linux-only, as handoff is: the QUIC port is handed on as a reuseport group,
//! steered by a socket filter.
#![cfg(target_os = "linux")]

use std::path::Path;
use std::time::Duration;

use bytes::Bytes;
use futures_util::FutureExt;
use kixel_net::{
	stream::{Acceptor, Claim, Dial, Dialed, Error, Metadata, RecvStream, RefuseCode, SendStream},
	transport::poll::{RecvStream as _, SendStream as _},
};
use moq_net::origin::RouteKind;
use moq_net::stats::{Presence, Registry, Tier};
use moq_relay::{Config, Relay};
use tokio::sync::oneshot;

use crate::{certificate, tunnels::End};

/// Out of reach of any test: a stall on a loaded host must not end a session or a
/// drain the test expects to outlast it. Each wait below follows an event instead of
/// a deadline, and nextest's slow-timeout bounds a real hang.
const NEVER: Duration = Duration::from_secs(600);

/// QUIC whose idle timeout no stall reaches.
fn quic() -> moq_tokio::quic::Config {
	let mut quic = moq_tokio::quic::Config::default();
	quic.idle_timeout = Some(NEVER.into());
	quic
}

/// The tier a relay's links to other relays count under.
const CLUSTER: &str = "cluster";
/// The tier a dialing cluster peer's sessions count under, apart from the handoff link's.
const PEER: &str = "peer";

/// The QUIC backend a relay serves on.
#[derive(Clone, Copy, Debug)]
enum Backend {
	Tokio,
	#[cfg(uring)]
	Uring,
}

/// One config for every relay, as an upgrade restarts with the same file: each
/// listener on an ephemeral port, which a relay taking over reads as "whatever
/// the old one bound".
fn config(dir: &Path, cert: &Path, key: &Path, backend: Backend) -> Config {
	let mut config = Config::default();
	config.listen.config.bind = Some("127.0.0.1:0".parse().unwrap());
	config.listen.config.tls.cert = vec![cert.to_path_buf()];
	config.listen.config.tls.key = vec![key.to_path_buf()];
	config.listen.config.tcp.bind = Some("127.0.0.1:0".parse().unwrap());
	config.listen.config.tcp.tls = Some(false);
	config.web.http.listen = Some("127.0.0.1:0".parse().unwrap());
	config.internal.listen = Some("127.0.0.1:0".parse().unwrap());
	config.runtime.workers = moq_relay::runtime::Workers::Count(std::num::NonZeroU16::new(2).unwrap());
	config.runtime.pin = Some(false);
	config.auth.public = vec![moq_auth::Prefix::all()];
	config.stats.mode = Some(moq_relay::stats::Mode::Full);
	config.stats.node = Some("test".into());
	config.stats.interval = Some(Duration::from_millis(50).into());
	// Apart from the clients the tests count.
	config.cluster.tier = Some(CLUSTER.into());
	config.handoff.socket = Some(dir.join("handoff.sock"));
	config.quic = quic();
	config.drain_timeout = Some(NEVER.into());
	match backend {
		Backend::Tokio => {}
		#[cfg(uring)]
		Backend::Uring => config.runtime.io_uring = Some(true),
	}
	config
}

/// The client sessions of the relay behind `registry`.
fn presence(registry: &Registry) -> Presence {
	presence_in(registry, &Tier::default())
}

/// The sessions of the relay behind `registry` that count under `tier`.
fn presence_in(registry: &Registry, tier: &Tier) -> Presence {
	registry
		.snapshot()
		.sessions()
		.into_iter()
		.find(|(row, _)| row == tier)
		.map_or(Presence::default(), |(_, presence)| presence)
}

/// Sessions of the dialing cluster peer that left the relay behind `registry`.
fn moved(registry: &Registry) -> u64 {
	presence_in(registry, &Tier::new(moq_net::Path::from_static(PEER))).sessions_ended
}

/// Sessions the relay behind `registry` serves now.
fn active(registry: &Registry) -> u64 {
	presence(registry).active()
}

/// Wait until the relay behind `registry` serves `count` sessions.
///
/// The registry has no change notification, so this polls; a sleep lets the runtime
/// park between polls instead of spinning a core the relays need on a loaded host.
async fn serving(registry: &Registry, count: u64) {
	while active(registry) != count {
		kio::clock::sleep(Duration::from_millis(5)).await;
	}
}

fn dial() -> moq_tokio::connect::Config {
	let mut config = moq_tokio::connect::Config::default();
	config.tls.insecure = Some(true);
	config.bind = Some("127.0.0.1:0".parse().unwrap());
	config
}

async fn established(client: moq_tokio::Client, url: &str) -> moq_tokio::Connection {
	client
		.connect(url.parse::<url::Url>().unwrap())
		.await
		.unwrap_or_else(|err| panic!("connect failed to {url}: {err:?}"))
}

/// A session that leaves on the relay's GOAWAY.
async fn connect(url: &str) -> moq_tokio::Connection {
	established(dial().init(quic()).unwrap().with_reconnect(false), url).await
}

/// A session that ignores the relay's GOAWAY and stays through its drain until the relay
/// closes it.
///
/// Under [`moq_tokio::Restart::Handoff`] a GOAWAY that drains a session before it is
/// healthy changes nothing, and this healthy bar outlasts the test.
async fn stays(url: &str) -> moq_tokio::Connection {
	established(staying(), url).await
}

/// The client behind [`stays`].
fn staying() -> moq_tokio::Client {
	let mut config = moq_tokio::client::Config::from(dial());
	config.healthy = Some(Duration::from_secs(3600));
	config.quic = quic();
	config.init().unwrap().with_restart(moq_tokio::Restart::Handoff)
}

/// Wait for the GOAWAY a draining relay sends `connection`.
async fn drained(connection: &moq_tokio::Connection) {
	let draining = connection.live().unwrap().draining;
	let goaway = kio::wait(|waiter| draining.poll(waiter)).await.unwrap();
	assert_eq!(goaway.uri(), "");
}

#[tokio::test]
async fn a_new_relay_takes_over_while_the_old_one_drains() {
	takes_over(Backend::Tokio, Backend::Tokio).await;
}

#[cfg(uring)]
#[tokio::test]
async fn an_io_uring_relay_takes_over() {
	if crate::runtime_uring::supported() {
		takes_over(Backend::Uring, Backend::Uring).await;
	}
}

/// Both backends hand on the same group, with connection IDs in the same layout.
#[cfg(uring)]
#[tokio::test]
async fn a_relay_takes_over_from_tokio_to_uring() {
	if crate::runtime_uring::supported() {
		takes_over(Backend::Tokio, Backend::Uring).await;
	}
}

/// The new relay serves every listener the old one did, on the same sockets: new
/// sessions reach it while the old one's stay, until those leave and it exits.
/// Only then does the new relay publish the node's stats, and only then may a
/// third relay take over.
async fn takes_over(from: Backend, to: Backend) {
	kio::clock::host_time(); // real relays on real sockets
	moq_tokio::crypto::install_default();
	let dir = tempfile::tempdir().unwrap();
	let (cert, key) = certificate(dir.path());

	let old = Relay::load(config(dir.path(), &cert, &key, from))
		.await
		.unwrap()
		.with_signals(false);
	let addr = old.quic_addr().unwrap();
	let tcp = old.tcp_addr().unwrap();
	let http = old.web_addrs().http.unwrap();
	let internal = old.internal().addr().unwrap();
	let old_stats = old.cluster().stats.clone();
	let _old_whole = old_stats.level(moq_net::Path::empty());
	// Holds the old relay's drain open, as a session that stays to the deadline would:
	// a client leaves on GOAWAY at once.
	let staying = old.shutdown().admission().enter().unwrap();
	let ready = old.ready();
	let old_running = tokio::spawn(old.run());
	ready.wait().await.unwrap();

	let quic = format!("https://{addr}/handoff");
	let held = connect(&quic).await;
	serving(&old_stats, 1).await;

	let new = Relay::load(config(dir.path(), &cert, &key, to))
		.await
		.unwrap()
		.with_signals(false);
	assert_eq!(new.quic_addr(), Some(addr));
	assert_eq!(new.tcp_addr(), Some(tcp));
	assert_eq!(new.web_addrs().http, Some(http));
	assert_eq!(new.internal().addr(), Some(internal));
	let new_stats = new.cluster().stats.clone();
	let _new_whole = new_stats.level(moq_net::Path::empty());
	let new_origin = new.cluster().origin.consume();
	let trigger = new.shutdown_trigger().clone();
	let ready = new.ready();
	let new_running = tokio::spawn(new.run());
	ready.wait().await.unwrap();

	// The old relay drains once the new one serves.
	drained(&held).await;

	// New sessions, by either transport, reach the new relay.
	let fresh = connect(&quic).await;
	let stream = connect(&format!("tcp://{tcp}/handoff")).await;
	serving(&new_stats, 2).await;
	assert_eq!(
		presence(&old_stats).sessions_started,
		1,
		"a new session reached the draining relay"
	);

	// The group has room for two generations, both in use.
	let refused = Relay::load(config(dir.path(), &cert, &key, to))
		.await
		.err()
		.expect("a third relay took over while the old one served");
	assert!(format!("{refused:#}").contains("refused"), "{refused:#}");

	// One identity of the node's stats at a time: the old relay's, so far.
	let mut stats = new_origin.follow(".stats/node/test", None).unwrap();
	assert!(
		stats.available().now_or_never().is_none(),
		"published the node's stats beside the old relay"
	);

	drop((held, staying));
	old_running.await.unwrap().unwrap();
	// The node's stats, held until the old relay exited.
	stats.available().await.unwrap().unwrap();

	// Every handshake reaches the new relay now, and a third may take over.
	let last = connect(&quic).await;
	serving(&new_stats, 3).await;

	trigger.start();
	drop((fresh, stream, last));
	new_running.await.unwrap().unwrap();
}

/// A new relay that dies while the old one drains takes none of the old one's
/// sessions with it: they still reach the old relay, and the next relay takes over
/// from it on the same sockets.
#[tokio::test]
async fn the_old_relay_outlives_a_new_one_that_dies() {
	kio::clock::host_time(); // real relays on real sockets
	moq_tokio::crypto::install_default();
	let dir = tempfile::tempdir().unwrap();
	let (cert, key) = certificate(dir.path());
	// Neither an idle session nor the drain deadline ends a session (see `NEVER`), so
	// only a close that reaches the old relay ends one there.
	let config = || config(dir.path(), &cert, &key, Backend::Tokio);

	let old = Relay::load(config()).await.unwrap().with_signals(false);
	let addr = old.quic_addr().unwrap();
	let tcp = old.tcp_addr().unwrap();
	let old_stats = old.cluster().stats.clone();
	let staying = old.shutdown().admission().enter().unwrap();
	let ready = old.ready();
	let old_running = tokio::spawn(old.run());
	ready.wait().await.unwrap();

	let quic_url = format!("https://{addr}/handoff");
	let first = stays(&quic_url).await;
	let second = stays(&quic_url).await;
	serving(&old_stats, 2).await;

	let new = Relay::load(config()).await.unwrap().with_signals(false);
	let ready = new.ready();
	let new_running = tokio::spawn(new.run());
	ready.wait().await.unwrap();
	drained(&first).await;

	// The new relay dies, and every socket it held goes with it.
	new_running.abort();
	assert!(new_running.await.unwrap_err().is_cancelled());

	// A session of the old relay still reaches it: its close arrives there.
	drop(first);
	serving(&old_stats, 1).await;

	// The next relay takes over from the old one, on the same sockets.
	let next = Relay::load(config())
		.await
		.expect("the old relay refused the next one")
		.with_signals(false);
	assert_eq!(next.quic_addr(), Some(addr));
	assert_eq!(next.tcp_addr(), Some(tcp));
	let next_stats = next.cluster().stats.clone();
	let trigger = next.shutdown_trigger().clone();
	let ready = next.ready();
	let next_running = tokio::spawn(next.run());
	ready.wait().await.unwrap();
	let fresh = connect(&quic_url).await;
	let stream = connect(&format!("tcp://{tcp}/handoff")).await;
	serving(&next_stats, 2).await;

	drop((second, staying));
	old_running.await.unwrap().unwrap();

	trigger.start();
	drop((fresh, stream));
	next_running.await.unwrap().unwrap();
}

/// Holds back the first cluster peer to dial a relay, for a replacement slow to establish.
struct Hold {
	/// Sent once the peer's dial is waiting for its answer.
	arrived: oneshot::Sender<()>,
	/// Admits it.
	release: oneshot::Receiver<()>,
}

/// Admit every session to everything, a dial of the root as a cluster peer's. A client's
/// tunnels say the path it asked for.
fn admit(relay: &mut Relay, mut hold: Option<Hold>) {
	let mut admissions = relay.admissions().expect("embedded auth");
	tokio::spawn(async move {
		let mut leases = Vec::new();
		while let Some(admission) = admissions.next().await {
			let mut grant = moq_auth::Grant::new(moq_auth::Prefix::all(), moq_auth::Prefix::all());
			(grant.dial, grant.accept) = (moq_auth::Prefix::all().into(), moq_auth::Prefix::all().into());
			grant.metadata.insert("path".into(), admission.request.path.clone());
			grant.root = Some(String::new());
			if admission.request.path == "/" {
				if let Some(hold) = hold.take() {
					hold.arrived.send(()).expect("wait for the peer's dial");
					hold.release.await.expect("release the peer");
				}
				grant.link = Some(moq_auth::Link::Peer);
				grant.tier = Some(PEER.into());
			}
			let (lease, consumer) = moq_auth::lease::Producer::new(grant);
			admission.grant(consumer);
			leases.push(lease);
		}
	});
}

/// One publisher's broadcast, and a reader of its track elsewhere.
struct Feed {
	name: &'static str,
	/// Keeps the broadcast announced.
	route: moq_net::origin::Route,
	track: moq_net::track::Producer,
	reader: moq_net::track::Subscriber,
}

impl Feed {
	/// Publish `name` on `from`, and read it on `to` once its route gets there.
	async fn start(name: &'static str, from: &moq_net::origin::Producer, to: &moq_net::origin::Producer) -> Self {
		let route = from.route(name, moq_net::origin::RouteOptions::default()).unwrap();
		let track = route.broadcast().create_track("video", crate::timed()).unwrap();
		let remote = to.consume().follow(name, None).unwrap().available().await;
		let reader = remote.unwrap().unwrap().track("video").unwrap().subscribe(None).await;
		let mut feed = Self {
			name,
			route,
			track,
			reader: reader.unwrap(),
		};
		feed.reads().await;
		feed
	}

	/// Publish a group and wait for the reader to read it whole.
	async fn reads(&mut self) {
		let sequence = self.track.largest().map_or(0, |largest| largest.group + 1);
		let timestamp = moq_net::Timestamp::from_millis(sequence).unwrap();
		let group = self
			.track
			.append_group(moq_net::frame::Frame::new(timestamp, b"frame".as_ref()))
			.unwrap();
		group.finish().unwrap();
		loop {
			let group = self.reader.recv_group().await;
			let group = group.unwrap_or_else(|err| panic!("reading {} failed: {err}", self.name));
			let mut group = group.unwrap_or_else(|| panic!("{} ended", self.name));
			if group.start < sequence {
				continue;
			}
			let frame = group.read_frame().await.unwrap().expect("a group without its frame");
			assert_eq!(frame.timestamp, timestamp);
			assert_eq!(frame.payload.as_ref(), b"frame");
			assert!(group.read_frame().await.unwrap().is_none(), "a second frame");
			return;
		}
	}

	/// Lose the publisher without finishing the track, leaving the reader.
	fn crash(self) -> moq_net::track::Subscriber {
		self.reader
	}
}

/// Wait for `reader` to end short of its track, as one nothing serves any more does.
async fn ends(reader: &mut moq_net::track::Subscriber) {
	while let Ok(group) = reader.recv_group().await {
		assert!(group.is_some(), "the track finished");
	}
}

fn claim(path: &str) -> Claim {
	Claim::new(kixel_net::Path::new(path).unwrap())
}

/// Both ends of an open tunnel.
struct Tunnel {
	/// The dialer's end, then the acceptor's.
	ends: [(SendStream, RecvStream); 2],
	/// What the acceptor was told of who dialed.
	metadata: Metadata,
}

impl Tunnel {
	/// Open one to `accepts` with `dial`, once the claim there gets here.
	async fn open(dial: impl AsyncFn(Dial) -> Result<Dialed, Error>, accepts: &Acceptor) -> Self {
		let mut dialed = loop {
			match dial(Dial::new(accepts.claim().prefix.clone())).await {
				Ok(dialed) => break dialed,
				// Claims have no other notification, so this polls as `serving` does.
				Err(Error::Refused(RefuseCode::UNROUTABLE)) => kio::clock::sleep(Duration::from_millis(5)).await,
				Err(err) => panic!("dial failed: {err}"),
			}
		};
		let incoming = accepts.accept().await;
		let metadata = incoming.metadata().clone();
		let far = incoming.accept();
		let recv = dialed.answer.accepted().await.unwrap();
		let mut tunnel = Self {
			ends: [(dialed.send, recv), far],
			metadata,
		};
		tunnel.talks().await;
		tunnel
	}

	/// Send a word each way.
	async fn talks(&mut self) {
		let [near, far] = &mut self.ends;
		for (send, recv) in [(&mut near.0, &mut far.1), (&mut far.0, &mut near.1)] {
			send.write_buf(&mut Bytes::from_static(b"word")).await.unwrap();
			let heard = recv.read_chunk(usize::MAX).await.unwrap();
			assert_eq!(heard.as_deref(), Some(b"word".as_ref()));
		}
	}

	/// End both ways.
	async fn finishes(mut self) {
		for (send, _) in &mut self.ends {
			send.finish().unwrap();
		}
		for (_, recv) in &mut self.ends {
			assert!(recv.read_chunk(usize::MAX).await.unwrap().is_none());
		}
	}
}

/// Read the node's stats on `origin` for as long as any relay publishes them, as a
/// collector does, reporting each broadcast it reads a frame of.
fn collect(
	origin: &moq_net::origin::Producer,
) -> (tokio::sync::mpsc::UnboundedReceiver<()>, tokio::task::JoinHandle<()>) {
	let (report, reports) = tokio::sync::mpsc::unbounded_channel();
	let mut node = origin.consume().follow(".stats/node/test", None).unwrap();
	let reading = tokio::spawn(async move {
		// `None` is a gap between two of them.
		while let Ok(broadcast) = node.available().await {
			let Some(broadcast) = broadcast else { continue };
			let mut totals = moq_stats::consume::Consumer::new(broadcast).totals().unwrap();
			if let Ok(Some(_)) = totals.next().await {
				let _ = report.send(());
			}
			while let Ok(Some(_)) = totals.next().await {}
		}
	});
	(reports, reading)
}

#[tokio::test]
async fn sessions_that_stay_on_the_old_relay_keep_the_cluster() {
	keeps_the_cluster(Backend::Tokio, [false, false]).await;
}

#[tokio::test]
async fn tunnels_that_stay_on_the_old_relay_keep_the_cluster() {
	keeps_the_cluster(Backend::Tokio, [true, true]).await;
}

/// An upgrade that turns tunnels on hands off to a link without them.
#[tokio::test]
async fn sessions_keep_the_cluster_as_tunnels_turn_on() {
	keeps_the_cluster(Backend::Tokio, [false, true]).await;
}

/// As does one that turns them off.
#[tokio::test]
async fn sessions_keep_the_cluster_as_tunnels_turn_off() {
	keeps_the_cluster(Backend::Tokio, [true, false]).await;
}

#[tokio::test]
async fn sessions_keep_the_cluster_while_its_peer_is_slow_to_move() {
	slow_to_move(Backend::Tokio, None).await;
}

#[tokio::test]
async fn a_broadcast_withdrawn_while_its_peer_is_slow_to_move_ends() {
	slow_to_move(Backend::Tokio, Some(Loss::Withdrawn)).await;
}

#[tokio::test]
async fn a_broadcast_that_crashes_while_its_peer_is_slow_to_move_ends() {
	slow_to_move(Backend::Tokio, Some(Loss::Crashed)).await;
}

#[cfg(uring)]
#[tokio::test]
async fn sessions_that_stay_on_an_io_uring_relay_keep_the_cluster() {
	if crate::runtime_uring::supported() {
		keeps_the_cluster(Backend::Uring, [false, false]).await;
	}
}

#[cfg(uring)]
#[tokio::test]
async fn io_uring_sessions_keep_the_cluster_while_its_peer_is_slow_to_move() {
	if crate::runtime_uring::supported() {
		slow_to_move(Backend::Uring, None).await;
	}
}

#[cfg(uring)]
#[tokio::test]
async fn tunnels_that_stay_on_an_io_uring_relay_keep_the_cluster() {
	if crate::runtime_uring::supported() {
		keeps_the_cluster(Backend::Uring, [true, true]).await;
	}
}

/// The dialing peer's `goaway.handover`.
const HANDOVER: Duration = Duration::from_millis(200);
/// How long a relay keeps a route whose session closed, for it to come back.
const DEBOUNCE: Duration = Duration::from_millis(800);

/// How the peer's broadcast goes away while the peer moves.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Loss {
	/// Unannounced, its publisher still up.
	Withdrawn,
	/// Its publisher gone without finishing it.
	Crashed,
}

async fn keeps_the_cluster(backend: Backend, kixel: [bool; 2]) {
	hands_off(backend, kixel, None).await;
}

/// [`keeps_the_cluster`], the new relay admitting the peer only long after the peer's old
/// session would have closed had its handover run from the GOAWAY, and the old relay forgotten
/// its routes. The peer's broadcast may go away meanwhile.
async fn slow_to_move(backend: Backend, loss: Option<Loss>) {
	hands_off(backend, [false, false], Some(loss)).await;
}

/// A publisher and a subscriber that ignore the old relay's GOAWAY stay on it, while the
/// cluster peer that dialed it moves to the new one. Each still reaches the peer, and the
/// peer them: the broadcasts read before the handoff and those announced after it. Only
/// they hold the old relay's drain, which ends once they leave, whatever a collector of
/// the node's stats still reads. Other nodes' stats cross like any other broadcast.
///
/// `kixel` is whether the old and the new relay take tunnels. Where both do, so does a client
/// that stays, both ways, and one of the old relay's own then holds the drain by itself.
///
/// `slow` is whether the peer is [`slow_to_move`], and what it loses meanwhile.
async fn hands_off(backend: Backend, kixel: [bool; 2], slow: Option<Option<Loss>>) {
	kio::clock::host_time(); // real relays on real sockets
	moq_tokio::crypto::install_default();
	let dir = tempfile::tempdir().unwrap();
	let (cert, key) = certificate(dir.path());
	let config = |kixel| {
		let mut config = config(dir.path(), &cert, &key, backend);
		config.auth.public.clear();
		config.kixel.enabled = Some(kixel);
		config
	};
	let [on_old, on_new] = kixel;
	let tunnels = on_old && on_new;

	let mut old = Relay::load(config(on_old)).await.unwrap().with_signals(false);
	admit(&mut old, None);
	let old_tunnels = old.cluster().kixel().map(|kixel| kixel.tunnels());
	let addr = old.quic_addr().unwrap();
	let old_id = old.cluster().id();
	let old_stats = old.cluster().stats.clone();
	let _old_whole = old_stats.level(moq_net::Path::empty());
	let old_drain = old.shutdown().clone();
	let ready = old.ready();
	let old_running = tokio::spawn(old.run());
	ready.wait().await.unwrap();

	// Another node of the cluster, which dials this one.
	let mut config_peer = Config::default();
	config_peer.listen.config.bind = Some("127.0.0.1:0".parse().unwrap());
	config_peer.listen.config.tls.generate = vec!["localhost".into()];
	config_peer.quic = quic();
	config_peer.connect.tls.insecure = Some(true);
	config_peer.connect.websocket.enabled = Some(false);
	config_peer.connect.goaway.handover = Some(HANDOVER.into());
	config_peer.cluster.connect = vec![moq_relay::cluster::Peer::new(format!("https://{addr}/"))];
	config_peer.kixel.enabled = Some(on_old || on_new);
	if config_peer.kixel.enabled.unwrap_or_default() {
		config_peer.kixel.metadata.insert("service".into(), "peer".into());
	}
	// A session counts as healthy at once, so the GOAWAY moves it however fast the test is.
	let peer = Relay::builder(config_peer).with_connect_healthy(Duration::from_millis(1));
	let mut peer = peer.load().await.unwrap().with_signals(false);
	admit(&mut peer, None);
	let peer_tunnels = peer.cluster().kixel().map(|kixel| kixel.tunnels());
	let peer_origin = peer.cluster().origin.clone();
	let peer_trigger = peer.shutdown_trigger().clone();
	let peer_running = tokio::spawn(peer.run());

	let url = format!("https://{addr}/client");
	let published = moq_tokio::origin::spawn();
	let publisher = established(staying().with_publisher(published.consume()), &url).await;
	let subscribed = moq_tokio::origin::spawn();
	let subscriber = established(staying().with_subscriber(subscribed.clone()), &url).await;
	let mut outward = Feed::start("outward", &published, &peer_origin).await;
	let mut inward = Feed::start("inward", &peer_origin, &subscribed).await;
	// Another node's stats, beside the ones both relays publish under one name.
	let mut sibling = Feed::start("client/.stats/node/peer", &peer_origin, &subscribed).await;
	let (mut collected, collector) = collect(&peer_origin);
	collected
		.recv()
		.await
		.expect("the collector reads the old relay's stats");
	let staying = match tunnels {
		true => Some(End::link(&dial().init(quic()).unwrap(), url.parse().unwrap()).await),
		false => None,
	};
	let clients = 2 + u64::from(tunnels);

	let mut new = Relay::load(config(on_new)).await.unwrap().with_signals(false);
	let (arrived, arrival) = oneshot::channel();
	let (release, released) = oneshot::channel();
	let hold = Hold {
		arrived,
		release: released,
	};
	admit(&mut new, slow.map(|_| hold));
	assert_eq!(new.quic_addr(), Some(addr));
	// A relay never uses a route that names its own ID, so one shared across the handoff
	// would have each relay refuse the other's.
	assert_ne!(new.cluster().id(), old_id, "both relays route under one ID");
	let _new_whole = new.cluster().stats.level(moq_net::Path::empty());
	let new_trigger = new.shutdown_trigger().clone();
	let ready = new.ready();
	let new_running = tokio::spawn(new.run());
	ready.wait().await.unwrap();
	drained(&publisher).await;
	drained(&subscriber).await;

	let lost = slow.flatten();
	if slow.is_some() {
		arrival.await.expect("the peer dials the new relay");
		// Real time has to pass: nothing marks a deadline that must not fire.
		kio::clock::sleep((HANDOVER + DEBOUNCE) * 2).await;
		outward.reads().await;
		inward.reads().await;
		match lost {
			None => {}
			Some(Loss::Withdrawn) => {
				let mut routes = subscribed.consume().routes();
				inward.route.withdraw();
				while kio::wait(|waiter| routes.poll_next(waiter)).await.unwrap().kind != RouteKind::End {}
				// Tracks in flight outlive the route, for as long as the session they came on.
				inward.reads().await;
			}
			Some(Loss::Crashed) => {
				// The session the peer is leaving takes new broadcasts until it has moved.
				let next = Feed::start("next", &peer_origin, &subscribed).await;
				let mut reader = std::mem::replace(&mut inward, next).crash();
				ends(&mut reader).await;
			}
		}
		assert_eq!(moved(&old_stats), 0, "the peer left before the new relay admitted it");
		release.send(()).unwrap();
	}

	// The peer leaves within `goaway.handover`, so nothing reaches it from the old relay
	// but through the new one.
	while moved(&old_stats) == 0 {
		kio::clock::sleep(Duration::from_millis(5)).await;
	}
	assert_eq!(active(&old_stats), clients, "a client left the old relay");

	outward.reads().await;
	match lost {
		// Nothing announces it for its reader to resume from.
		Some(Loss::Withdrawn) => ends(&mut inward.reader).await,
		_ => inward.reads().await,
	}
	let later = Feed::start("later/outward", &published, &peer_origin).await;
	let after = Feed::start("later/inward", &peer_origin, &subscribed).await;
	sibling.reads().await;
	let sibling_after = Feed::start("client/.stats/node/later", &peer_origin, &subscribed).await;
	// The client's tunnels to the moved peer and back, and one of the old relay's own.
	let mut held = None;
	if let (Some(client), Some(old), Some(peer)) = (&staying, &old_tunnels, &peer_tunnels) {
		let accepts = peer.accept(claim("svc/peer")).unwrap();
		let outward = Tunnel::open(async |dial| client.switch.dial(&dial).await, &accepts).await;
		assert_eq!(outward.metadata.get("path"), Some("/client"));
		let accepts = client.switch.accept(claim("svc/client")).unwrap();
		let inward = Tunnel::open(async |dial| peer.dial(dial, None).await, &accepts).await;
		assert_eq!(inward.metadata.get("service"), Some("peer"));
		tokio::join!(outward.finishes(), inward.finishes());

		let accepts = old.accept(claim("svc/old")).unwrap();
		held = Some(Tunnel::open(async |dial| peer.dial(dial, None).await, &accepts).await);
	}
	assert_eq!(active(&old_stats), clients, "a client left the old relay");
	assert!(!old_running.is_finished(), "the old relay exited under its clients");

	// The feeds first, so nothing they leave behind is what ends the drain.
	drop((outward, inward, later, after, sibling, sibling_after));
	drop((publisher, subscriber, staying));
	if let Some(mut held) = held {
		// The last client leaves, and the tunnel alone keeps the link.
		serving(&old_stats, 0).await;
		for _ in 0..100 {
			held.talks().await;
		}
		assert!(!old_running.is_finished(), "the old relay exited under a tunnel");
		held.finishes().await;
	}
	old_running.await.unwrap().unwrap();
	assert_eq!(old_drain.drained().await.forced, 0, "the drain cut a session off");
	collected
		.recv()
		.await
		.expect("the collector reads the new relay's stats");

	// Nothing reads through the peer's link to the new relay any more, so it closes at once.
	collector.abort();
	peer_trigger.start();
	peer_running.await.unwrap().unwrap();
	new_trigger.start();
	new_running.await.unwrap().unwrap();
}

/// A stand-in that takes its relay with it when dropped, such as on a failed
/// assertion; a relay it already left is [`Reap`]'s.
struct StandIn(tokio::process::Child);

impl Drop for StandIn {
	fn drop(&mut self) {
		if let Some(pid) = self.0.id() {
			for relay in children(pid) {
				// SAFETY: kill has no memory-safety preconditions.
				unsafe { libc::kill(relay, libc::SIGKILL) };
			}
		}
	}
}

impl std::ops::Deref for StandIn {
	type Target = tokio::process::Child;
	fn deref(&self) -> &Self::Target {
		&self.0
	}
}

impl std::ops::DerefMut for StandIn {
	fn deref_mut(&mut self) -> &mut Self::Target {
		&mut self.0
	}
}

/// A relay a stand-in left to this test, killed if the test ends before reaping it.
struct Reap(Option<libc::pid_t>);

impl Reap {
	/// Wait for the relay to exit, reaping it so the guard never signals a reused pid.
	async fn exited(&mut self) -> libc::c_int {
		let relay = self.0.expect("reaped already");
		let status = tokio::task::spawn_blocking(move || {
			let mut status = 0;
			// SAFETY: waitpid writes only to `status`.
			let reaped = unsafe { libc::waitpid(relay, &mut status, 0) };
			assert_eq!(reaped, relay);
			status
		})
		.await
		.unwrap();
		self.0 = None;
		status
	}
}

impl Drop for Reap {
	fn drop(&mut self) {
		if let Some(relay) = self.0 {
			// SAFETY: kill has no memory-safety preconditions; the pid is not yet reaped,
			// so it is still the relay's.
			unsafe { libc::kill(relay, libc::SIGKILL) };
		}
	}
}

fn relay_command() -> tokio::process::Command {
	let mut command = tokio::process::Command::new(
		std::env::var_os("CARGO_BIN_EXE_moq-relay").expect("cargo sets CARGO_BIN_EXE_moq-relay"),
	);
	// Isolate relay config while keeping the parent's sanitizer suppressions.
	command.env_clear();
	if let Some(options) = std::env::var_os("TSAN_OPTIONS") {
		command.env("TSAN_OPTIONS", options);
	}
	command
}

/// Start `moq-relay --handoff-supervise` with its config in the environment, which
/// is all it reads: the test's own would reach it too.
fn stand_in(dir: &Path, cert: &Path, key: &Path, notify: &Path) -> StandIn {
	stand_in_draining(dir, cert, key, notify, &format!("{}s", NEVER.as_secs()))
}

/// [`stand_in`], with a `drain_timeout` of `drain`.
fn stand_in_draining(dir: &Path, cert: &Path, key: &Path, notify: &Path, drain: &str) -> StandIn {
	let child = relay_command()
		.arg("--handoff-supervise")
		.env("MOQ_LISTEN", "127.0.0.1:0")
		.env("MOQ_LISTEN_TLS_CERT", cert)
		.env("MOQ_LISTEN_TLS_KEY", key)
		.env("MOQ_RUNTIME_WORKERS", "1")
		.env("MOQ_AUTH_PUBLIC", "")
		.env("MOQ_HANDOFF_SOCKET", dir.join("handoff.sock"))
		.env("NOTIFY_SOCKET", notify)
		.env("MOQ_DRAIN_TIMEOUT", drain)
		.kill_on_drop(true)
		.spawn()
		.expect("start the stand-in");
	StandIn(child)
}

/// A restart whose next relay never takes over, such as one that fails to start,
/// leaves the old relay outside the service: it drains once `drain_timeout`
/// passes with no successor, rather than holding the port forever.
#[tokio::test]
async fn a_relay_no_successor_takes_over_from_drains() {
	kio::clock::host_time(); // real relays in real processes
	// SAFETY: prctl with these arguments has no memory-safety preconditions.
	assert_eq!(unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) }, 0);

	let dir = tempfile::tempdir().unwrap();
	let (cert, key) = certificate(dir.path());
	let notify_path = dir.path().join("notify");
	let notify = tokio::net::UnixDatagram::bind(&notify_path).unwrap();

	let mut stand_in = stand_in_draining(dir.path(), &cert, &key, &notify_path, "1s");
	ready(&notify, &mut stand_in).await;
	let relays = children(stand_in.id().unwrap());
	assert_eq!(relays.len(), 1, "the stand-in runs one relay: {relays:?}");
	let mut left = Reap(Some(relays[0]));

	let started = kio::clock::now();
	// SAFETY: kill has no memory-safety preconditions.
	assert_eq!(
		unsafe { libc::kill(stand_in.id().unwrap() as libc::pid_t, libc::SIGUSR2) },
		0
	);
	let status = stand_in.wait().await.unwrap();
	assert_eq!(status.code(), Some(0), "{status}");

	let status = left.exited().await;
	assert!(
		libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0,
		"the relay exited with {status:#x}"
	);
	assert!(
		started.elapsed() >= Duration::from_secs(1),
		"drained before its window for a successor passed"
	);
}

/// Start a relay process with its config in the environment, serving QUIC on `port`
/// with a shared reset key, and sessions that outlast the test unless closed.
fn relay(dir: &Path, cert: &Path, key: &Path, port: u16, notify: &Path) -> tokio::process::Child {
	relay_command()
		.env("MOQ_LISTEN", format!("127.0.0.1:{port}"))
		.env("MOQ_LISTEN_TLS_CERT", cert)
		.env("MOQ_LISTEN_TLS_KEY", key)
		.env("MOQ_LISTEN_RESET_SECRET", dir.join("reset.key"))
		.env("MOQ_QUIC_IDLE_TIMEOUT", format!("{}s", NEVER.as_secs()))
		.env("MOQ_DRAIN_TIMEOUT", format!("{}s", NEVER.as_secs()))
		.env("MOQ_RUNTIME_WORKERS", "2")
		.env("MOQ_AUTH_PUBLIC", "")
		.env("MOQ_HANDOFF_SOCKET", dir.join("handoff.sock"))
		.env("NOTIFY_SOCKET", notify)
		.kill_on_drop(true)
		.spawn()
		.expect("start the relay")
}

/// A new relay killed while the old one drains leaves its clients to the old one,
/// which takes their packets back and, sharing the reset key, answers them with a
/// stateless reset, so they reconnect rather than wait out their idle timeout.
#[tokio::test]
async fn a_killed_relay_s_clients_are_reset_by_the_one_it_replaced() {
	kio::clock::host_time(); // real relays in real processes
	moq_tokio::crypto::install_default();
	let dir = tempfile::tempdir().unwrap();
	let (cert, key) = certificate(dir.path());
	std::fs::write(dir.path().join("reset.key"), "ab".repeat(32)).unwrap();
	let notify_path = dir.path().join("notify");
	let notify = tokio::net::UnixDatagram::bind(&notify_path).unwrap();
	let port = std::net::UdpSocket::bind("127.0.0.1:0")
		.unwrap()
		.local_addr()
		.unwrap()
		.port();
	let url = format!("https://127.0.0.1:{port}/handoff");
	let mut quic = quic();
	// Keeps sending, so a reset comes back at once.
	quic.ping_interval = Some(Duration::from_millis(200).into());

	let mut old = relay(dir.path(), &cert, &key, port, &notify_path);
	ready(&notify, &mut old).await;
	// Holds the old relay in its drain once the new one takes over.
	let _kept = stays(&url).await;

	let mut new = relay(dir.path(), &cert, &key, port, &notify_path);
	ready(&notify, &mut new).await;
	let orphan = established(dial().init(quic).unwrap(), &url).await;
	// Past the default healthy bar, so the reset reconnects rather than ending the loop.
	kio::clock::sleep(Duration::from_secs(1)).await;

	let monitor = orphan.monitor();
	let mut watch = monitor.lifecycle();
	let mut seen = watch.current();
	let before = seen.disconnects;
	new.kill().await.unwrap();
	// A redial can hide the disconnected phase before kill returns. The drop
	// still counts, and the idle timeout outlasts the test.
	while seen.disconnects == before {
		seen = watch.changed().await.unwrap();
	}
	// Reap the draining relay before exiting; `kill_on_drop` only signals it without waiting,
	// which can leave inherited stdio handles open past test exit under nextest.
	old.kill().await.unwrap();
}

/// Wait for a READY notification on `notify`, as a service manager does, failing
/// if `process` exits first: however long a loaded host takes to start a relay, one
/// that will report READY is still running.
async fn ready(notify: &tokio::net::UnixDatagram, process: &mut tokio::process::Child) {
	let mut message = [0; 1024];
	loop {
		tokio::select! {
			len = notify.recv(&mut message) => {
				if std::str::from_utf8(&message[..len.unwrap()])
					.unwrap()
					.lines()
					.any(|line| line == "READY=1")
				{
					return;
				}
			}
			status = process.wait() => panic!("exited before READY: {}", status.unwrap()),
		}
	}
}

/// The processes whose parent is `parent`.
fn children(parent: u32) -> Vec<libc::pid_t> {
	std::fs::read_dir("/proc")
		.unwrap()
		.filter_map(|entry| {
			let pid: libc::pid_t = entry.ok()?.file_name().to_str()?.parse().ok()?;
			let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
			// The command name is parenthesized and may hold anything; the parent's pid
			// is the second field after it.
			let rest = stat.get(stat.rfind(')')? + 2..)?;
			let ppid: u32 = rest.split(' ').nth(1)?.parse().ok()?;
			(ppid == parent).then_some(pid)
		})
		.collect()
}

/// What a service manager does across a restart with `KillMode=process` and
/// `RestartKillSignal=SIGUSR2`: the stand-in exits on SIGUSR2 and leaves its relay
/// serving, the next stand-in's relay takes over and reports ready through it, and
/// the old relay exits once drained. A stop's SIGTERM drains the relay and exits.
#[tokio::test]
async fn a_restart_starts_the_new_relay_beside_the_old() {
	kio::clock::host_time(); // real relays in real processes
	// Adopt the relay a stand-in leaves behind, as the service manager does, so its
	// exit is this test's to wait on.
	// SAFETY: prctl with these arguments has no memory-safety preconditions.
	assert_eq!(unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) }, 0);

	let dir = tempfile::tempdir().unwrap();
	let (cert, key) = certificate(dir.path());
	let notify_path = dir.path().join("notify");
	let notify = tokio::net::UnixDatagram::bind(&notify_path).unwrap();

	let mut old = stand_in(dir.path(), &cert, &key, &notify_path);
	ready(&notify, &mut old).await;
	let relays = children(old.id().unwrap());
	assert_eq!(relays.len(), 1, "the stand-in runs one relay: {relays:?}");
	let relay = relays[0];
	let mut left = Reap(Some(relay));

	// The restart's stop: the stand-in leaves, its relay stays.
	// SAFETY: kill has no memory-safety preconditions.
	assert_eq!(
		unsafe { libc::kill(old.id().unwrap() as libc::pid_t, libc::SIGUSR2) },
		0
	);
	let status = old.wait().await.unwrap();
	assert_eq!(status.code(), Some(0), "{status}");
	let mut status = 0;
	// SAFETY: waitpid writes only to `status`.
	let reaped = unsafe { libc::waitpid(relay, &mut status, libc::WNOHANG) };
	assert_eq!(reaped, 0, "the old relay exited with its stand-in");

	// The restart's start: the new relay takes over, and the old one drains.
	let mut new = stand_in(dir.path(), &cert, &key, &notify_path);
	ready(&notify, &mut new).await;
	let status = left.exited().await;
	assert!(
		libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0,
		"the old relay exited with {status:#x}"
	);

	// A stop drains the relay, and the stand-in exits with it.
	// SAFETY: kill has no memory-safety preconditions.
	assert_eq!(
		unsafe { libc::kill(new.id().unwrap() as libc::pid_t, libc::SIGTERM) },
		0
	);
	let status = new.wait().await.unwrap();
	assert_eq!(status.code(), Some(0), "{status}");

	// SIGUSR1, a heap profile's signal, reaches the relay rather than ending the
	// stand-in. Built without jemalloc, the relay dies of it, and the stand-in exits
	// as a shell reports that.
	#[cfg(not(feature = "jemalloc"))]
	{
		let mut last = stand_in(dir.path(), &cert, &key, &notify_path);
		ready(&notify, &mut last).await;
		// SAFETY: kill has no memory-safety preconditions.
		assert_eq!(
			unsafe { libc::kill(last.id().unwrap() as libc::pid_t, libc::SIGUSR1) },
			0
		);
		let status = last.wait().await.unwrap();
		assert_eq!(status.code(), Some(128 + libc::SIGUSR1), "{status}");
	}

	// Each stand-in removed the socket its relay notified it on.
	let left: Vec<_> = std::fs::read_dir(dir.path())
		.unwrap()
		.map(|entry| entry.unwrap().file_name())
		.filter(|name| name.to_string_lossy().ends_with(".notify"))
		.collect();
	assert!(left.is_empty(), "{left:?}");
}

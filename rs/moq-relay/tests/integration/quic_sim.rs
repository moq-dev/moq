//! The relay over QUIC on kio's simulator: each relay accepts on a moq-tokio
//! [`Server`](moq_tokio::Server) bound on a simulated host, its peers dial over moq-tokio
//! [`Client`](moq_tokio::Client)s bound there too, and every datagram crosses a seeded,
//! impaired path. No sockets and no host clock.

use moq_net::frame::Frame;
use std::{
	net::{IpAddr, Ipv4Addr, SocketAddr},
	time::Duration,
};

use moq_relay::{Connection, auth, cluster};
use moq_tokio::quic::driver::sim::{Link, Network, Path};

use crate::memory;

pub(crate) const PORT: u16 = 443;
/// Where each client binds, on its own host
const CLIENT_PORT: u16 = 4433;
pub(crate) const PUBLISHER: IpAddr = ip(2);
pub(crate) const SUBSCRIBER: IpAddr = ip(3);

/// The groups the publisher writes, one every [`INTERVAL`]
const GROUPS: u64 = 20;
const INTERVAL: Duration = Duration::from_millis(100);
const FRAME: usize = 4_000;

/// How long a run may take before it counts as stalled, in simulated time
const TIMEOUT: Duration = Duration::from_secs(60);

pub(crate) const fn ip(last: u8) -> IpAddr {
	IpAddr::V4(Ipv4Addr::new(10, 0, 0, last))
}

/// A publisher and a subscriber on either side of one relay, across lossy paths.
#[test]
fn one_relay() {
	memory::run(|| async {
		for seed in 0..2 {
			let network = Network::new(seed);
			let relay = SocketAddr::new(ip(1), PORT);
			let auth = memory::public(&[""], &[], &[]);
			let cluster = memory::start(memory::cluster(), moq_tokio::connect::Config::default()).await;
			let relay = serve(&network, relay, &cluster, &auth).await;
			for client in [PUBLISHER, SUBSCRIBER] {
				lossy(&network, SocketAddr::new(client, CLIENT_PORT), relay.addr);
			}

			let groups = kio::clock::timeout(TIMEOUT, deliver(&network, &relay, &relay))
				.await
				.unwrap_or_else(|_| panic!("seed {seed}: the track never finished"));
			assert_eq!(groups, (0..GROUPS).collect::<Vec<_>>(), "seed {seed}");
		}
	});
}

/// A publisher on relay A and a subscriber on relay B, which dials A as its cluster peer over
/// QUIC, every hop across a lossy path.
#[test]
fn two_relays() {
	memory::run(|| async {
		let network = Network::new(1);
		let auth = memory::public(&[""], &[], &[]);

		let cluster_a = memory::start(memory::cluster(), moq_tokio::connect::Config::default()).await;
		let a = serve(&network, SocketAddr::new(ip(1), PORT), &cluster_a, &auth).await;
		let (b, _cluster_b) = peered(&network, &a, &auth, &[]).await;
		lossy(&network, SocketAddr::new(PUBLISHER, CLIENT_PORT), a.addr);
		lossy(&network, SocketAddr::new(SUBSCRIBER, CLIENT_PORT), b.addr);

		let groups = kio::clock::timeout(TIMEOUT, deliver(&network, &a, &b))
			.await
			.expect("the track never finished");
		assert_eq!(groups, (0..GROUPS).collect::<Vec<_>>());
	});
}

/// A reader of every group, in key order, behind two relays reads the first group first, never
/// a gap below it, once a holder's live join warmed relay B's copy of a time-keyed track at it. The track keeps every group, so only relay A's answer
/// to B's range update says what lies below. Every hop is lossy, under two seeds.
#[test]
fn a_reader_behind_a_warmed_relay_starts_at_the_first_group() {
	memory::run(|| async {
		for seed in 0..2 {
			let stage = std::cell::Cell::new("starting");
			let item = kio::clock::timeout(TIMEOUT, warmed(seed, &stage))
				.await
				.unwrap_or_else(|_| panic!("seed {seed}: stalled at {}", stage.get()));
			assert_eq!(item, format!("group {WARMED_KEY}"), "seed {seed}");
		}
	});
}

/// The only group's key: milliseconds since the epoch, so far above 0.
const WARMED_KEY: u64 = 1_795_510_341_688;

/// A publisher on relay A, and on relay B a holder joining 30 s behind the live edge, then a
/// reader of every group: what the reader reads first. `stage` names the step it waits on.
async fn warmed(seed: u64, stage: &std::cell::Cell<&'static str>) -> String {
	use moq_net::track::{Item, Order, Range, Start, Subscription};

	let network = Network::new(seed);
	let auth = memory::public(&[""], &[], &[]);
	let cluster_a = memory::start(memory::cluster(), moq_tokio::connect::Config::default()).await;
	let a = serve_on(
		&network,
		SocketAddr::new(ip(1), PORT),
		&cluster_a,
		&auth,
		speaking(&[lite07()]),
	)
	.await;
	let (b, _cluster_b) = peered(&network, &a, &auth, &[lite07()]).await;
	let reader_ip = ip(5);
	for (client, relay) in [(PUBLISHER, &a), (SUBSCRIBER, &b), (reader_ip, &b)] {
		lossy(&network, SocketAddr::new(client, CLIENT_PORT), relay.addr);
	}

	let origin = moq_tokio::origin::spawn();
	let broadcast = origin
		.route("live", moq_net::origin::RouteOptions::default())
		.expect("route");
	let info = moq_net::track::Info::default()
		.with_timescale(moq_net::Timescale::MILLI)
		.with_max_age(None);
	let mut track = broadcast.broadcast().create_track("text", info).expect("track");
	broadcast.announce().expect("announce");
	let _publisher = client_on(&network, PUBLISHER, &a, lite07())
		.with_publisher(&origin)
		.connect(url(&a));
	let at = moq_net::Timestamp::from_millis(WARMED_KEY).unwrap();
	track.write_frame(Frame::new(at, &b"x"[..])).unwrap();

	let holder = moq_tokio::origin::spawn();
	let _holder = client_on(&network, SUBSCRIBER, &b, lite07())
		.with_subscriber(holder.clone())
		.connect(url(&b));
	let reader = moq_tokio::origin::spawn();
	let _reader = client_on(&network, reader_ip, &b, lite07())
		.with_subscriber(reader.clone())
		.connect(url(&b));

	let join = Range::from(Start::Live {
		min: None,
		max: Some(Duration::from_secs(30)),
	});
	let join = Subscription::default().with_ranges([join.with_order(Order::Ascending)]);
	stage.set("the holder's broadcast resolving");
	let mut holder = available(&holder)
		.await
		.track("text")
		.unwrap()
		.subscribe(join)
		.await
		.unwrap();
	stage.set("the holder reading the group");
	holder.recv_group().await.unwrap().expect("the holder reads the group");

	let every = Subscription::default().with_ranges([Range::ALL.with_order(Order::Ascending)]);
	stage.set("the reader's broadcast resolving");
	let remote = available(&reader).await;
	stage.set("the reader waiting at key 0");
	let mut ordered = remote.track("text").unwrap().subscribe(every).await.unwrap().ordered();
	match ordered.next_item().await.unwrap() {
		Some(Item::Group(group)) => format!("group {}", group.start),
		Some(Item::Gap { range, error, .. }) => format!("gap {range:?} {error}"),
		Some(_) => "another item".to_string(),
		None => "end".to_string(),
	}
}

/// The broadcast `live` once `origin`'s session has learned of it.
async fn available(origin: &moq_net::origin::Producer) -> moq_net::broadcast::Consumer {
	let available = origin.consume().follow("live", None).unwrap().available().await;
	available.unwrap().expect("the broadcast resolves")
}

/// The version [`warmed`] runs on: the one whose subscriptions carry ranges, which a copy
/// changes with SUBSCRIBE_UPDATE as its readers come and go.
fn lite07() -> moq_net::Version {
	"moq-lite-07".parse().unwrap()
}

/// Relay B on its own host, dialing `a` as its cluster peer over a lossy path, speaking only
/// `versions`, or the default ones when empty.
async fn peered(
	network: &Network,
	a: &Relay,
	auth: &auth::Auth,
	versions: &[moq_net::Version],
) -> (Relay, cluster::Cluster) {
	let b = SocketAddr::new(ip(4), PORT);
	let mut config = cluster::Config::default();
	config.connect = vec![cluster::Peer::new(format!("moqt://{}/", a.addr))];
	let mut cache = moq_relay::cache::Config::default();
	// Past what the pool counts in milliseconds, so it never expires idle groups.
	cache.duration = Some(Duration::MAX.into());
	// And no governor, whose timer would never let the simulation settle.
	cache.headroom = Some(moq_relay::Size::NONE);
	let mut options = cluster::Options::new(config).with_cache(cache.init().expect("cache"));
	options.sim = Some(moq_tokio::client::Sim::Host(network.host(b.ip())));
	// A fixed port, which the static peer dials share, so the test can impair that path.
	let peer = SocketAddr::new(b.ip(), CLIENT_PORT);
	let mut connect = moq_tokio::connect::Config::default();
	connect.bind = Some(peer);
	connect.tls.fingerprint = a.fingerprints.clone();
	if !versions.is_empty() {
		connect.version = versions.to_vec();
	}
	let cluster = memory::start(memory::spawn_cluster(options), connect).await;
	let relay = serve_on(network, b, &cluster, auth, speaking(versions)).await;
	lossy(network, peer, a.addr);
	(relay, cluster)
}

/// A relay serving on a simulated host
pub(crate) struct Relay {
	pub(crate) addr: SocketAddr,
	pub(crate) fingerprints: Vec<String>,
}

/// Serve `cluster` on `addr` through `auth`: each session the server accepts runs a relay
/// [`Connection`] on its own simulator task.
pub(crate) async fn serve(network: &Network, addr: SocketAddr, cluster: &cluster::Cluster, auth: &auth::Auth) -> Relay {
	serve_on(network, addr, cluster, auth, moq_tokio::server::Config::default()).await
}

/// A server accepting only `versions`, or the default ones when empty.
fn speaking(versions: &[moq_net::Version]) -> moq_tokio::server::Config {
	let mut config = moq_tokio::server::Config::default();
	config.listen.version = versions.to_vec();
	config
}

/// [`serve`] listening with `config`.
async fn serve_on(
	network: &Network,
	addr: SocketAddr,
	cluster: &cluster::Cluster,
	auth: &auth::Auth,
	config: moq_tokio::server::Config,
) -> Relay {
	let (mut listener, relay) = listen(network, addr, config).await;
	let (cluster, auth) = (cluster.clone(), auth.clone());
	drop(kio::clock::sim::spawn(async move {
		while let Ok(request) = listener.accept().await {
			let (cluster, auth) = (cluster.clone(), auth.clone());
			drop(kio::clock::sim::spawn(Connection::new(request, cluster, auth).run()));
		}
	}));
	relay
}

/// A QUIC listener on `addr`, with a generated certificate and the rest of `config`
async fn listen(
	network: &Network,
	addr: SocketAddr,
	mut config: moq_tokio::server::Config,
) -> (moq_tokio::Listener, Relay) {
	let _ = rind_rustls::default_provider().install_default();
	config.listen.bind = Some(moq_tokio::listen::Bind::Addr(addr));
	config.listen.tls.generate = vec!["localhost".into()];
	config.sim = Some(network.host(addr.ip()));
	let listener = config.init().expect("init server").listen().await.expect("listen");
	let fingerprints = listener.certificates().fingerprints();
	(listener, Relay { addr, fingerprints })
}

/// A drain deadline does not wait for a WebTransport peer that vanished to acknowledge
/// the close capsule, which it never will. The listener closes
/// after the drain, as `Relay::run`'s does.
#[test]
fn a_drain_waits_on_no_vanished_peer() {
	memory::run(|| async {
		let network = Network::new(0);
		let addr = SocketAddr::new(ip(1), PORT);
		let auth = memory::public(&[""], &[], &[]);
		let cluster = memory::start(memory::cluster(), moq_tokio::connect::Config::default()).await;
		let (trigger, observer) = moq_relay::shutdown::Observer::new(Duration::ZERO);
		let (mut listener, relay) = listen(&network, addr, moq_tokio::server::Config::default()).await;
		let served = kio::clock::sim::spawn(async move {
			let accept = async {
				while let Ok(request) = listener.accept().await {
					let connection =
						Connection::new(request, cluster.clone(), auth.clone()).with_shutdown(observer.clone());
					drop(kio::clock::sim::spawn(connection.run()));
				}
			};
			futures_util::future::select(std::pin::pin!(accept), std::pin::pin!(observer.drained())).await;
			listener.close().await;
		});

		let url: url::Url = format!("https://{addr}/").parse().unwrap();
		let _vanished = client(&network, PUBLISHER, &relay)
			.with_reconnect(false)
			.connect(url)
			.await
			.expect("connect");
		let gone = SocketAddr::new(PUBLISHER, CLIENT_PORT);
		for (from, to) in [(gone, addr), (addr, gone)] {
			network.path(from, to, |path| path.link.loss = 1.0);
		}

		trigger.start();
		kio::clock::timeout(Duration::from_secs(1), served)
			.await
			.expect("the drain waited on the vanished peer")
			.unwrap();
	});
}

/// Publish [`GROUPS`] groups to `publish` from [`PUBLISHER`], subscribe from `subscribe` on
/// [`SUBSCRIBER`], and return the sequence of every group that arrived whole.
async fn deliver(network: &Network, publish: &Relay, subscribe: &Relay) -> Vec<u64> {
	let origin = moq_tokio::origin::spawn();
	let broadcast = origin
		.route("live", moq_net::origin::RouteOptions::default())
		.expect("route");
	let track = broadcast
		.broadcast()
		.create_track(
			"video",
			moq_net::track::Info::default()
				.with_timescale(moq_net::Timescale::MILLI)
				.with_max_age(None),
		)
		.expect("track");
	broadcast.announce().expect("announce");
	let _publisher = client(network, PUBLISHER, publish)
		.with_publisher(&origin)
		.connect(url(publish));

	let viewer = moq_tokio::origin::spawn();
	let _subscriber = client(network, SUBSCRIBER, subscribe)
		.with_subscriber(viewer.clone())
		.connect(url(subscribe));

	let write = async {
		let mut source = track.clone();
		while source.subscription_changed().await.unwrap().is_none() {}
		for sequence in 0..GROUPS {
			let timestamp = moq_net::Timestamp::from_millis(sequence * INTERVAL.as_millis() as u64).unwrap();
			let group = source
				.append_group(Frame::new(timestamp, vec![sequence as u8; FRAME]))
				.unwrap();
			group.finish().unwrap();
			kio::clock::sleep(INTERVAL).await;
		}
		let _source = source.finish().unwrap();
	};
	let read = async {
		let remote = loop {
			match viewer.consume().request("live", None).await {
				Ok(remote) => break remote,
				// Not announced across the relays yet.
				Err(_) => kio::clock::sleep(Duration::from_millis(50)).await,
			}
		};
		let mut reader = remote
			.track("video")
			.unwrap()
			// A budget spanning the run, so recovery has to deliver every group, however late.
			.subscribe(
				moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::from(
					moq_net::track::Start::Live {
						min: None,
						max: Some(TIMEOUT),
					},
				)]),
			)
			.await
			.unwrap();
		let mut groups = Vec::new();
		while let Some(mut group) = reader.recv_group().await.unwrap() {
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
	};
	let ((), groups) = futures_util::future::join(write, read).await;
	drop(broadcast);
	groups
}

/// A client on the host at `ip`, trusting `relay`'s certificate
fn client(network: &Network, ip: IpAddr, relay: &Relay) -> moq_tokio::Client {
	client_with(network, ip, relay, moq_tokio::client::Config::default())
}

/// [`client`] offering only `version`.
fn client_on(network: &Network, ip: IpAddr, relay: &Relay, version: moq_net::Version) -> moq_tokio::Client {
	let mut config = moq_tokio::client::Config::default();
	config.connect.version = vec![version];
	client_with(network, ip, relay, config)
}

/// [`client`] with the rest of `config`.
fn client_with(
	network: &Network,
	ip: IpAddr,
	relay: &Relay,
	mut config: moq_tokio::client::Config,
) -> moq_tokio::Client {
	config.connect.bind = Some(SocketAddr::new(ip, CLIENT_PORT));
	config.connect.tls.fingerprint = relay.fingerprints.clone();
	config.sim = Some(moq_tokio::client::Sim::Host(network.host(ip)));
	config.init().expect("init client")
}

fn url(relay: &Relay) -> url::Url {
	format!("moqt://{}/", relay.addr).parse().unwrap()
}

/// Make both directions between `a` and `b` lossy, with latency
fn lossy(network: &Network, a: SocketAddr, b: SocketAddr) {
	let mut link = Link::default();
	link.loss = 0.05;
	link.duplicate = 0.01;
	link.jitter = Duration::from_millis(5);
	link.reorder = 0.02;
	link.reorder_delay = Duration::from_millis(20);
	let path = Path {
		latency: Duration::from_millis(20),
		link,
	};
	network.path(a, b, |p| *p = path.clone());
	network.path(b, a, |p| *p = path);
}

/// The bytes the bulk transfer carries in one group: past the 32 MB live tail, so a hop
/// that sheds rather than paces loses some
const BULK: usize = 40 * 1024 * 1024;
/// The size of each frame of [`BULK`]
const CHUNK: usize = 8 * 1024;

/// A group carries a bulk transfer through a relay without loss: the writer waits on `ready`
/// before each frame, and the reader drains at its own pace, slower than the writer, so
/// every hop has to pace its ingest to that reader rather than shed.
///
/// A paused stream must hold no more than the credit its session reserves for it, or the
/// connection window fills with bytes nobody takes and the transport evicts the stream.
#[test]
fn a_group_carries_a_bulk_transfer_losslessly() {
	memory::run(|| bulk(1, CHUNK, BULK, None));
}

/// Many groups on one connection each carry a bulk transfer without loss, every one read
/// slower than it is written, so every hop has all of them paused at once. A group that
/// could not pause would read on, which the bytes each hop carried show.
#[test]
fn concurrent_groups_carry_bulk_transfers_losslessly() {
	memory::run(|| bulk(SESSIONS, 64 * 1024, 1024 * 1024, Some(WINDOW)));
}

/// [`concurrent_groups_carry_bulk_transfers_losslessly`] at [`MANY`] sessions, past what any
/// fixed credit per paused stream fits in half the connection window. Every one still
/// pauses, since a paused stream holds a share of that half set by its slot, not by how many
/// pause.
///
/// Their read-ahead together passes the relay session's live-edge budget, which sheds the
/// lowest priorities first: only the [`LOSSLESS`] highest must arrive whole.
#[test]
#[ignore = "a hundred bulk transfers, about a minute in debug: run in release by `just rs quic-sim`"]
fn many_groups_carry_their_highest_priorities_losslessly() {
	memory::run(|| bulk(MANY, 64 * 1024, 1024 * 1024, None));
}

/// How many bulk transfers share one connection in
/// [`concurrent_groups_carry_bulk_transfers_losslessly`]: past the two that fit half the
/// connection window when each paused stream holds its whole [`WINDOW`]. Each costs the same
/// CPU to simulate, about 6 MiB into the relay and 3 MiB out before it pauses, so more is left
/// to [`MANY`].
const SESSIONS: usize = 3;

/// The stream receive window in [`concurrent_groups_carry_bulk_transfers_losslessly`], a
/// quarter of the connection's. A hop reads about twice it ahead of a slow reader, so it also
/// sets how many bytes the run simulates.
const WINDOW: u64 = moq_tokio::quic::DEFAULT_RECEIVE_WINDOW / 4;

/// How many share one in [`many_groups_carry_their_highest_priorities_losslessly`]. Past a
/// couple of hundred, the frames in flight at once each hold credit until they seal, and that
/// fills the connection window whatever the paused streams hold.
const MANY: usize = 100;

/// How many of the highest-priority tracks [`bulk`] reads whole. A session past its 256 MiB
/// live-edge budget sheds every frame readers took first, and each group's ingest runs at most
/// half the 32 MiB live tail ahead of its reader, so this many fit with room to spare however
/// the rest are shed. Measured, a group holds about 8 MiB ahead, so about 30 survive.
const LOSSLESS: usize = 12;

/// Write `tracks` tracks of one group each, [`BULK`] bytes in `chunk`-byte frames, through
/// one relay, and read the first `read` bytes of each slower than they are written. Track `i`
/// has publisher priority `i - 128`, ordered for up to 256 tracks: the [`LOSSLESS`] highest
/// must arrive whole, and a lower one may end early with an error but never delivers a wrong
/// frame.
///
/// Every endpoint grants each stream `window`, or the default when `None`. With one set, every
/// track must also pause on both hops, having carried no more than its reader's pace allows.
async fn bulk(tracks: usize, chunk: usize, read: usize, window: Option<u64>) {
	// Every hop carries what is read. On each, a group also reads ahead of the next hop by its
	// stream's window and as much again for the credit it gives up, and all of them hold at
	// most the connection window besides.
	let paced = window.map(|window| {
		let least = (tracks * read) as u64;
		let ahead = tracks as u64 * 2 * window + moq_tokio::quic::DEFAULT_RECEIVE_WINDOW;
		(least..=least + 2 * ahead, least..=least + ahead)
	});
	let network = Network::new(0);
	let auth = memory::public(&[""], &[], &[]);
	let cluster = memory::start(memory::cluster(), moq_tokio::connect::Config::default()).await;
	let mut server = moq_tokio::server::Config::default();
	server.quic.stream_receive_window = window;
	let relay = serve_on(&network, SocketAddr::new(ip(1), PORT), &cluster, &auth, server).await;
	let client = |ip| {
		let mut config = moq_tokio::client::Config::default();
		config.quic.stream_receive_window = window;
		client_with(&network, ip, &relay, config)
	};

	let origin = moq_tokio::origin::spawn();
	let broadcast = origin
		.route("bulk", moq_net::origin::RouteOptions::default())
		.expect("route");
	let sources: Vec<_> = (0..tracks)
		.map(|index| {
			broadcast
				.broadcast()
				.create_track(
					format!("data{index}"),
					moq_net::track::Info::default()
						.with_priority(i8::try_from(index as i64 - 128).expect("at most 256 tracks")),
				)
				.expect("track")
		})
		.collect();
	broadcast.announce().expect("announce");
	let publisher = client(PUBLISHER)
		.with_publisher(&origin)
		.connect(url(&relay))
		.await
		.expect("connect the publisher");

	let viewer = moq_tokio::origin::spawn();
	let subscriber = client(SUBSCRIBER)
		.with_subscriber(viewer.clone())
		.connect(url(&relay))
		.await
		.expect("connect the subscriber");

	let write = |mut track: moq_net::track::Producer| async move {
		while track.subscription_changed().await.unwrap().is_none() {}
		let mut group = track
			.append_group(Frame::new(moq_net::Timestamp::unscaled(0), vec![0u8; chunk]))
			.unwrap();
		let info = moq_net::frame::Info {
			size: chunk as u64,
			timestamp: moq_net::Timestamp::unscaled(0),
		};
		for index in 1..BULK / chunk {
			group.ready(&info).await;
			group
				.write_frame(Frame::new(moq_net::Timestamp::unscaled(0), vec![index as u8; chunk]))
				.unwrap();
			// Other tasks run between frames, as on a real runtime.
			kio::clock::sim::yield_now().await;
		}
		group.finish().unwrap();
		// Held until the reads end: dropping a track unfinished aborts it.
		futures_util::future::pending::<()>().await;
	};
	let read = |index: usize| {
		let viewer = viewer.clone();
		let name = format!("data{index}");
		let lossless = index + LOSSLESS >= tracks;
		async move {
			let remote = loop {
				match viewer.consume().request("bulk", None).await {
					Ok(remote) => break remote,
					// Not announced through the relay yet.
					Err(_) => kio::clock::sleep(Duration::from_millis(50)).await,
				}
			};
			let consumer = remote
				.track(&name)
				.unwrap()
				.subscribe(
					moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::from(
						moq_net::track::Start::Live {
							min: None,
							max: Some(Duration::from_secs(600)),
						},
					)]),
				)
				.await
				.unwrap();
			let mut ordered = consumer.ordered();
			let mut group = ordered.next_group().await.unwrap().expect("a group");
			for index in 0..read / chunk {
				let frame = match group.read_frame().await {
					Ok(frame) => frame.unwrap_or_else(|| panic!("{name} ended at frame {index}")),
					// Shed by the budget, which a lower priority may be.
					Err(_) if !lossless => return,
					Err(err) => panic!("{name} frame {index}: {err}"),
				};
				assert_eq!(frame.payload.len(), chunk, "{name} frame {index} is cut short");
				assert!(
					frame.payload.iter().all(|&byte| byte == index as u8),
					"{name} frame {index} is corrupted"
				);
				// A consumer draining at about 64 MB/s, slower than the writer.
				kio::clock::sleep(Duration::from_micros(chunk as u64 / 64)).await;
			}
			// A group read whole ends cleanly right after, never with more or a failure.
			if read == BULK {
				let end = group
					.read_frame()
					.await
					.unwrap_or_else(|err| panic!("{name} end: {err}"));
				assert!(end.is_none(), "{name} carries more than {BULK} bytes");
			}
		}
	};
	let writes = futures_util::future::join_all(sources.into_iter().map(write));
	let reads = futures_util::future::join_all((0..tracks).map(read));
	kio::clock::timeout(Duration::from_secs(600), async {
		futures_util::pin_mut!(writes, reads);
		futures_util::future::select(writes, reads).await;
	})
	.await
	.expect("the transfer stalled");

	let Some((ingest, delivery)) = paced else { return };
	// The first read asks for a fresh sample, which the session takes before time moves on.
	let (publisher, subscriber) = (publisher.monitor(), subscriber.monitor());
	let _ = (publisher.stats(), subscriber.stats());
	kio::clock::sleep(Duration::from_millis(1)).await;
	let ingested = publisher.stats().and_then(|stats| stats.bytes_sent);
	let delivered = subscriber.stats().and_then(|stats| stats.bytes_received);
	for (hop, bytes, paced) in [("ingested", ingested, ingest), ("delivered", delivered, delivery)] {
		let bytes = bytes.expect("the session counts bytes");
		assert!(
			paced.contains(&bytes),
			"{hop} {bytes} bytes, outside {paced:?}: past it, a track never paused"
		);
	}
}

/// A zero-age live subscription can retire an earlier group as soon as its successor starts.
/// That reset must not cut off a second reader that joined at the successor.
#[test]
fn late_viewer_drains_after_publisher_close() {
	memory::run(|| async {
		use moq_net::{Timescale, Timestamp, track};

		let network = Network::new(0);
		let auth = memory::public(&[""], &[], &[]);
		let cluster = memory::start(memory::cluster(), moq_tokio::connect::Config::default()).await;
		let relay = serve(&network, SocketAddr::new(ip(1), PORT), &cluster, &auth).await;
		let origin = moq_tokio::origin::spawn();
		let publisher = client(&network, PUBLISHER, &relay)
			.with_publisher(&origin)
			.connect(url(&relay));
		let route = origin.route("live", Default::default()).unwrap();
		let info = track::Info::default().with_timescale(Timescale::MILLI);
		let track = route.broadcast().create_track("video", info).unwrap();
		let broadcast = available(&cluster.origin).await;
		let mut early = broadcast.track("video").unwrap().subscribe(None).await.unwrap();
		let frame = |ms: u8| Frame::new(Timestamp::from_millis(ms.into()).unwrap(), vec![ms]);
		let first = track.append_group(frame(0)).unwrap();
		let mut head = early.recv_group().await.unwrap().unwrap();
		assert!(head.read_frame().await.unwrap().is_some());

		first.finish_at(100).unwrap();
		let mut last = track.append_group(frame(100)).unwrap();
		let mut next = early.recv_group().await.unwrap().unwrap();
		assert!(next.read_frame().await.unwrap().is_some());
		assert!(head.read_frame().await.is_err());

		let mut late = broadcast.track("video").unwrap().subscribe(None).await.unwrap();
		let mut group = late.recv_group().await.unwrap().unwrap();
		assert_eq!(group.start, 100);
		last.write_frame(frame(150)).unwrap();
		last.finish_at(200).unwrap();
		drop(track.finish().unwrap());
		publisher.close().await.unwrap();
		broadcast.closed().await;

		for ms in [100, 150] {
			assert_eq!(&group.read_frame().await.unwrap().unwrap().payload[..], &[ms]);
		}
		assert!(group.read_frame().await.unwrap().is_none());
		assert_eq!(group.end(), Some(200));
		assert_eq!(late.finished().await.unwrap().group, 101);
		assert!(late.recv_group().await.unwrap().is_none());
	});
}

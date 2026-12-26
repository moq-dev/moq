//! MoQ sessions over QUIC on kio's simulator: no sockets and no host clock, with the
//! path's latency, bandwidth, loss, and reordering drawn from a seed.
//!
//! A publisher serves a track of one-frame groups to a subscriber across the simulated path.
//! The bottleneck runs below the track's bitrate behind a deep but finite queue, and the run
//! checks that the queue overflowed, so the loss came from the sender filling it.

use moq_net::frame::Frame;
use std::{net::SocketAddr, time::Duration};

use kio::clock::Instant;
use moq_net::{Timescale, Timestamp, Version, origin, track};
use moq_tokio::quic::driver::{
	self,
	sim::{Bottleneck, Link, Network, Path},
};
use moq_tokio::quic::web;

const VERSIONS: [&str; 2] = ["moq-lite-06", "moq-transport-22"];

const SERVER: SocketAddr = SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::new(10, 0, 0, 1)), 443);
const CLIENT: SocketAddr = SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::new(10, 0, 0, 2)), 4433);

/// The groups the publisher writes, one every [`INTERVAL`]
const GROUPS: u64 = 40;
const INTERVAL: Duration = Duration::from_millis(100);
/// Each group's single frame: 8 KB every 100 ms, about 640 kbps
const FRAME: usize = 8_000;

/// How long a run may take before it counts as stalled, in simulated time
const TIMEOUT: Duration = Duration::from_secs(60);

/// When each group arrived whole, by sequence, as the subscriber saw it
type Arrivals = Vec<(u64, Instant)>;

/// A clean path each way.
#[test]
fn clean() {
	for version in VERSIONS {
		let arrivals = run(version, 1, Path::default(), Path::default()).0;
		assert_eq!(sequences(&arrivals), (0..GROUPS).collect::<Vec<_>>(), "{version}");
	}
}

/// A bottleneck below the track's bitrate behind a deep but finite queue: the queue overflows,
/// and every group still arrives whole, late.
#[test]
fn congested() {
	for version in VERSIONS {
		let (up, down) = congested_paths();
		let (arrivals, network) = run(version, 7, up, down);
		assert_eq!(sequences(&arrivals), (0..GROUPS).collect::<Vec<_>>(), "{version}");
		let stats = network.path(SERVER, CLIENT, |path| {
			path.link.bottleneck.as_ref().unwrap().stats.clone()
		});
		assert!(
			stats.dropped > 0,
			"{version}: the sender never filled the queue: {stats:?}"
		);
	}
}

/// The same seed replays the run exactly, down to when each packet reached the bottleneck and
/// each group arrived. Random impairments ride the congested path, whose pacing comes from the
/// sender's controller, so both the impairments and the controller's probing must replay. One
/// seed's run may not hinge on a probe draw, so several seeds replay.
#[test]
fn replays() {
	let replay = |seed| {
		let (mut up, mut down) = congested_paths();
		up.link = lossy_link();
		let mut bottleneck = down.link.bottleneck.take().unwrap();
		bottleneck.trace = Some(Vec::new());
		down.link = lossy_link();
		down.link.bottleneck = Some(bottleneck);
		let (arrivals, network) = run(VERSIONS[0], seed, up, down);
		let trace = network.path(SERVER, CLIENT, |path| path.link.bottleneck.take().unwrap().trace);
		(arrivals, trace)
	};
	for seed in 0..4 {
		assert!(replay(seed) == replay(seed), "seed {seed} did not replay");
	}
}

/// A clean uplink, and a downlink bottlenecked below the track's bitrate behind a deep but
/// finite queue
fn congested_paths() -> (Path, Path) {
	let mut link = Link::default();
	// 500 kbps, under the track's 640 kbps, behind a 16 KB queue: 256 ms, six round trips.
	link.bottleneck = Some(Bottleneck::new(62_500, 16_000, false));
	let down = Path {
		latency: Duration::from_millis(20),
		link,
	};
	let up = Path {
		latency: Duration::from_millis(20),
		..Path::default()
	};
	(up, down)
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

fn sequences(arrivals: &Arrivals) -> Vec<u64> {
	arrivals.iter().map(|&(sequence, _)| sequence).collect()
}

/// Serve [`GROUPS`] groups from [`SERVER`] to a subscriber at [`CLIENT`], with `up` carrying
/// the client's datagrams and `down` the server's, on a fresh simulator seeded with `seed`.
fn run(version: &str, seed: u64, up: Path, down: Path) -> (Arrivals, Network) {
	let version: Version = version.parse().unwrap();
	kio::clock::sim::run_seeded(seed, async move {
		let network = Network::new(seed);
		network.path(CLIENT, SERVER, |path| *path = up);
		network.path(SERVER, CLIENT, |path| *path = down);
		let arrivals = kio::clock::timeout(TIMEOUT, serve(&network, version, seed))
			.await
			.unwrap_or_else(|_| panic!("{version} seed {seed}: the track never finished"));
		(arrivals, network)
	})
}

async fn serve(network: &Network, version: Version, seed: u64) -> Arrivals {
	let (server_config, client_config) = tls(version.alpn());
	let server =
		driver::endpoint::Endpoint::new(endpoint(seed, 1).with_server(server_config), network.bind(SERVER)).unwrap();
	let client = driver::endpoint::Endpoint::new(endpoint(seed, 2), network.bind(CLIENT)).unwrap();

	let publisher = origin_producer();
	let viewer = origin_producer();
	let broadcast = publisher
		.route("live", moq_net::origin::RouteOptions::hidden())
		.unwrap();
	let source = broadcast
		.broadcast()
		.create_track(
			"video",
			track::Info::default()
				.with_timescale(Timescale::MILLI)
				.with_max_age(None),
		)
		.unwrap();
	broadcast.announce().unwrap();

	let accept = async {
		let conn = server.accept().await.unwrap().accept().unwrap().await.unwrap();
		let session = web::Session::raw(conn);
		let (session, driver) = moq_net::Server::new()
			.with_versions(version.into())
			.with_publisher(publisher.consume())
			.accept(kio::clock::now(), session)
			.await
			.unwrap();
		spawn(driver);
		session
	};
	let connect = async {
		let conn = client
			.connect(&client_config, SERVER, "localhost")
			.unwrap()
			.await
			.unwrap();
		let session = web::Session::raw(conn);
		let (session, driver) = moq_net::Client::new()
			.with_versions(version.into())
			.with_subscriber(viewer.clone())
			.connect(kio::clock::now(), session)
			.await
			.unwrap();
		spawn(driver);
		session
	};
	let (_server_session, _client_session) = futures_util::future::join(accept, connect).await;

	let consumer = viewer.consume();
	let remote = consumer.request("live", None).await.unwrap();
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

	let publish = async {
		let mut source = source.clone();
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
	};
	let read = async {
		let mut arrivals = Vec::new();
		while let Some(mut group) = reader.recv_group().await.unwrap() {
			// Each group is keyed by its frame's millisecond, one interval apart.
			let sequence = group.start / INTERVAL.as_millis() as u64;
			let frame = group.read_frame().await.unwrap().expect("a group is cut short");
			assert_eq!(frame.payload.len(), FRAME, "group {sequence} is cut short");
			assert!(
				frame.payload.iter().all(|&byte| byte == sequence as u8),
				"group {sequence} is corrupted"
			);
			arrivals.push((sequence, kio::clock::now()));
		}
		arrivals
	};
	let ((), mut arrivals) = futures_util::future::join(publish, read).await;
	arrivals.sort_by_key(|&(sequence, _)| sequence);
	arrivals
}

/// An endpoint whose timing-relevant randomness, such as packet-number skips and congestion
/// probing, `seed` and `host` replay
pub(super) fn endpoint(seed: u64, host: u8) -> driver::endpoint::Config {
	let mut rng_seed = [host; 32];
	rng_seed[..8].copy_from_slice(&seed.to_le_bytes());
	let mut config = driver::endpoint::Config::default();
	config.rng_seed = Some(rng_seed);
	config
}

/// A self-signed certificate for `localhost`, and the configs that serve and trust it with `alpn`
mod tls;
pub(super) use tls::tls;

pub(super) fn origin_producer() -> origin::Producer {
	let (origin, driver) = origin::Producer::new(origin::Config::default());
	spawn(driver);
	origin
}

/// Run a protocol driver on the simulator for as long as the run lasts
pub(super) fn spawn<D: moq_net::clock::Driver + Unpin + 'static>(mut driver: D) {
	drop(kio::clock::sim::spawn(kio::clock::drive(move |now, waiter| {
		moq_net::clock::Driver::poll(&mut driver, now, waiter)
	})));
}

/// How often each side probes a quiet peer, which turns stale after two of these unheard
const PROBE: Duration = Duration::from_secs(1);
const STALE: Duration = Duration::from_secs(2);
/// The idle timeout, the only thing that closes a quiet peer
const IDLE: Duration = Duration::from_secs(10);

/// Collapse a path's rate to nothing: its queue holds one packet and drops the rest, as a
/// bufferbloated link does once its queue fills
fn collapse(network: &Network) {
	for (from, to) in [(CLIENT, SERVER), (SERVER, CLIENT)] {
		network.path(from, to, |path| {
			path.link.bottleneck = Some(Bottleneck::timed(1, Duration::from_millis(200)))
		});
	}
}

fn heal(network: &Network) {
	for (from, to) in [(CLIENT, SERVER), (SERVER, CLIENT)] {
		network.path(from, to, |path| path.link = Link::default());
	}
}

/// A server publishing `publisher` and a client subscribing into `viewer`, both probing every
/// [`PROBE`] under an [`IDLE`] timeout, over a 20 ms path, as raw QUIC or, when `webtransport`,
/// WebTransport negotiating `version` as its subprotocol
async fn probing_pair(
	network: &Network,
	version: Version,
	publisher: &origin::Producer,
	viewer: &origin::Producer,
	webtransport: bool,
) -> (moq_net::Session, moq_net::Session) {
	for (from, to) in [(CLIENT, SERVER), (SERVER, CLIENT)] {
		network.path(from, to, |path| path.latency = Duration::from_millis(20));
	}
	let (mut server_config, mut client_config) = tls(if webtransport { web::ALPN } else { version.alpn() });
	for transport in [&mut server_config.transport, &mut client_config.transport] {
		transport.idle_timeout = Some(IDLE);
		transport.limits.ping_interval = Some(PROBE);
	}
	let server =
		driver::endpoint::Endpoint::new(endpoint(3, 1).with_server(server_config), network.bind(SERVER)).unwrap();
	let client = driver::endpoint::Endpoint::new(endpoint(3, 2), network.bind(CLIENT)).unwrap();
	let accept = async {
		let conn = server.accept().await.unwrap().accept().unwrap().await.unwrap();
		let session = match webtransport {
			true => {
				let response = web::ConnectResponse::new(http::StatusCode::OK).with_protocol(version.alpn());
				let request = web::Request::accept(conn).await.unwrap();
				request.respond(response).await.unwrap()
			}
			false => web::Session::raw(conn),
		};
		let (session, driver) = moq_net::Server::new()
			.with_versions(version.into())
			.with_publisher(publisher.consume())
			.accept(kio::clock::now(), session)
			.await
			.unwrap();
		spawn(driver);
		session
	};
	let connect = async {
		let conn = client
			.connect(&client_config, SERVER, "localhost")
			.unwrap()
			.await
			.unwrap();
		let session = match webtransport {
			true => {
				let url = url::Url::parse("https://localhost/").unwrap();
				let request = web::ConnectRequest::new(url).with_protocol(version.alpn());
				web::Session::connect(conn, request).await.unwrap()
			}
			false => web::Session::raw(conn),
		};
		let (session, driver) = moq_net::Client::new()
			.with_versions(version.into())
			.with_subscriber(viewer.clone())
			.connect(kio::clock::now(), session)
			.await
			.unwrap();
		spawn(driver);
		session
	};
	futures_util::future::join(accept, connect).await
}

/// Both sides of an idle session stay live, turn stale within [`STALE`] once the path
/// collapses into a full queue, live again within a probe once it heals before [`IDLE`], and
/// close as an idle timeout once it stays dead past [`IDLE`].
#[test]
fn liveness() {
	use moq_net::transport::Liveness;
	for version in VERSIONS {
		let version: Version = version.parse().unwrap();
		kio::clock::sim::run(async move {
			let network = Network::new(3);
			let (server, client) = probing_pair(&network, version, &origin_producer(), &origin_producer(), false).await;

			// Idle well past `STALE`: the probes keep both sides live.
			kio::clock::sleep(5 * STALE).await;
			assert_eq!(client.liveness(), Some(Liveness::Live), "{version}");
			assert_eq!(server.liveness(), Some(Liveness::Live), "{version}");

			collapse(&network);
			let collapsed = kio::clock::now();
			let stale = kio::clock::timeout(IDLE, client.liveness_changed(Liveness::Live)).await;
			assert_eq!(stale, Ok(Some(Liveness::Stale)), "{version}");
			let after = kio::clock::now() - collapsed;
			// Packets already past the queue still arrive, a round trip at most.
			assert!(
				after <= STALE + Duration::from_millis(40),
				"{version}: stale {after:?} after the collapse"
			);

			heal(&network);
			let healed = kio::clock::now();
			let live = kio::clock::timeout(IDLE, client.liveness_changed(Liveness::Stale)).await;
			assert_eq!(live, Ok(Some(Liveness::Live)), "{version}");
			let after = kio::clock::now() - healed;
			assert!(
				after <= PROBE + Duration::from_millis(100),
				"{version}: live {after:?} after healing"
			);

			collapse(&network);
			let collapsed = kio::clock::now();
			let err = kio::clock::timeout(2 * IDLE, client.closed()).await.unwrap();
			assert!(matches!(err, moq_net::Error::IdleTimeout), "{version}: {err:?}");
			let after = kio::clock::now() - collapsed;
			// The first probe after the last packet heard restarts the idle timer (RFC 9000
			// §10.1), so it closes up to a probe past `IDLE`.
			assert!(
				after > IDLE - PROBE && after <= IDLE + PROBE + Duration::from_millis(40),
				"{version}: closed {after:?} after the collapse"
			);
			let ended = kio::clock::timeout(IDLE, client.liveness_changed(Liveness::Stale)).await;
			assert_eq!(ended, Ok(None), "{version}");
		});
	}
}

#[test]
fn webtransport_idle_timeout() {
	use moq_net::transport::{CloseKind, Error as _};

	kio::clock::sim::run(async {
		let network = Network::new(1);
		let (mut server_config, mut client_config) = tls(web::ALPN);
		server_config.transport.idle_timeout = Some(IDLE);
		client_config.transport.idle_timeout = Some(IDLE);
		let server =
			driver::endpoint::Endpoint::new(endpoint(1, 1).with_server(server_config), network.bind(SERVER)).unwrap();
		let client = driver::endpoint::Endpoint::new(endpoint(1, 2), network.bind(CLIENT)).unwrap();
		let accept = async {
			let conn = server.accept().await.unwrap().accept().unwrap().await.unwrap();
			web::Request::accept(conn).await.unwrap().ok().await.unwrap()
		};
		let connect = async {
			let conn = client
				.connect(&client_config, SERVER, "localhost")
				.unwrap()
				.await
				.unwrap();
			web::Session::connect(conn, url::Url::parse("https://localhost/").unwrap())
				.await
				.unwrap()
		};
		let (server, client) = futures_util::future::join(accept, connect).await;

		collapse(&network);
		for session in [client, server] {
			let cause = session.connection().closed().await;
			assert!(matches!(cause, driver::connection::Error::TimedOut), "{cause:?}");
			// Let the CONNECT capsule reader handle the lost stream before observing the close.
			kio::clock::sim::yield_now().await;
			assert_eq!(session.closed().await.close_kind(), CloseKind::IdleTimeout);
		}
	});
}

/// A stale session's routes drain, and only while it is stale: a reader of the subscriber's
/// origin sees the route start draining once the path collapses into a full queue, at its real
/// cost, and stop once the path heals, the session never closing.
#[test]
fn stale_routes_drain() {
	use moq_net::transport::Liveness;
	for version in ["moq-lite-06", "moq-lite-07", "moq-transport-22"] {
		let version: Version = version.parse().unwrap();
		kio::clock::sim::run(async move {
			let network = Network::new(3);
			let publisher = origin_producer();
			let viewer = origin_producer();
			let broadcast = publisher.route("live", origin::RouteOptions::default()).unwrap();
			broadcast.announce().unwrap();
			let mut routes = viewer.consume().routes();
			let (_server, client) = probing_pair(&network, version, &publisher, &viewer, false).await;

			// The next route the reader sees at `live`, which demotion and recovery must never
			// withdraw: a drain is an update in place.
			let mut next = async || loop {
				let event = kio::clock::timeout(IDLE, routes.next())
					.await
					.expect("a route in time")
					.expect("the cursor is open");
				if event.announce.prefix.as_str() == "live" {
					assert!(
						!matches!(event.kind, origin::RouteKind::End | origin::RouteKind::Offline),
						"{version}: the route was withdrawn ({:?})",
						event.kind
					);
					return event.announce.route;
				}
			};
			let live = next().await;
			assert!(!live.draining(), "{version}");

			collapse(&network);
			let stale = kio::clock::timeout(IDLE, client.liveness_changed(Liveness::Live)).await;
			assert_eq!(stale, Ok(Some(Liveness::Stale)), "{version}");
			let drained = next().await;
			assert!(drained.draining(), "{version}");
			assert_eq!(
				drained.cost(),
				live.cost(),
				"{version}: a draining route keeps its cost"
			);

			heal(&network);
			let live = kio::clock::timeout(IDLE, client.liveness_changed(Liveness::Stale)).await;
			assert_eq!(live, Ok(Some(Liveness::Live)), "{version}");
			assert!(!next().await.draining(), "{version}");
			assert_eq!(client.liveness(), Some(Liveness::Live), "{version}");
		});
	}
}

#[test]
fn mixed_udp_replay() {
	use kuic::sim::udp;
	let run = |seed| {
		kio::clock::sim::run_seeded(seed, async move {
			let udp = udp::Network::new(seed);
			let quic = Network::from_udp(udp.clone());
			let a = udp.bind(CLIENT).unwrap();
			let b = udp.bind(SERVER).unwrap();
			let (server, client) = tls("moq-lite-07");
			let listener = quic
				.endpoint(
					SocketAddr::new(SERVER.ip(), 0),
					driver::endpoint::Config::default().with_server(server),
				)
				.unwrap();
			let dialer = quic
				.endpoint(SocketAddr::new(CLIENT.ip(), 0), Default::default())
				.unwrap();
			let mut trace = Vec::new();
			udp.path(CLIENT, SERVER, |path| path.link.jitter = Duration::from_millis(5));
			for n in 0..8 {
				let start = kio::clock::now();
				a.send(SERVER, None, &[0x80, n]);
				let packet = b.recv().await;
				assert_eq!(packet.from, CLIENT);
				assert_eq!(packet.contents, [0x80, n]);
				trace.push(kio::clock::now() - start);
			}
			let totals = udp.totals();
			assert_eq!(totals.wire_bytes, 16);
			assert_eq!(totals.queue_drops, 0);
			let connect = dialer.connect(&client, listener.local_addr(), "localhost").unwrap();
			let accept = async { listener.accept().await.unwrap().accept().unwrap().await.unwrap() };
			let (sender, _receiver) = futures_util::future::join(connect, accept).await;
			let _sender = sender.unwrap();
			assert!(udp.totals().wire_bytes > 16);
			a.send(SERVER, None, &[0x80]);
			assert_eq!(b.recv().await.contents, [0x80]);
			trace
		})
	};
	assert_eq!(run(7), run(7));
	assert_ne!(run(7), run(8));
}

#[test]
#[should_panic(expected = "RFC 9000 §17.2")]
fn quic_observer_rejects_truncated_header() {
	use driver::endpoint::AsyncUdpSocket;
	kio::clock::sim::run_seeded(7, async {
		Network::new(7)
			.bind(CLIENT)
			.try_send(&kuic_sock::udp::Transmit {
				destination: SERVER,
				contents: &[0x80],
				ecn: None,
				segment_size: None,
				src_ip: None,
			})
			.unwrap();
	});
}

/// A subscription whose WebTransport session dies under it ends with the session's cause: a
/// path that stays dead past [`IDLE`] fails the reader with the idle timeout, not the bare
/// cancel of a connection this side closed itself.
#[test]
fn a_dead_session_fails_its_subscription_with_the_cause() {
	for version in ["moq-lite-06", "moq-lite-07"] {
		let version: Version = version.parse().unwrap();
		kio::clock::sim::run(async move {
			let network = Network::new(4);
			let publisher = origin_producer();
			let viewer = origin_producer();
			let broadcast = publisher.route("live", origin::RouteOptions::hidden()).unwrap();
			let mut source = broadcast
				.broadcast()
				.create_track("video", track::Info::default().with_timescale(Timescale::MILLI))
				.unwrap();
			broadcast.announce().unwrap();
			let (_server, client) = probing_pair(&network, version, &publisher, &viewer, true).await;

			let remote = viewer.consume().request("live", None).await.unwrap();
			let mut reader = remote
				.track("video")
				.unwrap()
				.subscribe(track::Subscription::default())
				.await
				.unwrap();
			while source.subscription_changed().await.unwrap().is_none() {}
			source
				.append_group(Frame::new(Timestamp::from_millis(0).unwrap(), vec![0u8; 16]))
				.unwrap()
				.finish()
				.unwrap();
			let group = kio::clock::timeout(IDLE, reader.recv_group()).await;
			assert!(
				matches!(group, Ok(Ok(Some(_)))),
				"{version}: no group before the collapse"
			);

			collapse(&network);
			let err = kio::clock::timeout(2 * IDLE, reader.recv_group()).await.unwrap();
			assert!(
				matches!(err, Err(moq_net::Error::IdleTimeout)),
				"{version}: the reader saw {:?}",
				err.err()
			);
			let closed = kio::clock::timeout(IDLE, client.closed()).await.unwrap();
			assert!(matches!(closed, moq_net::Error::IdleTimeout), "{version}: {closed:?}");
		});
	}
}

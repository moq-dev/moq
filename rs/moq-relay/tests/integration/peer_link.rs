//! A cluster peer link over a session the embedder runs itself, from
//! [`Cluster::peer_link`](moq_relay::cluster::Cluster::peer_link), on the
//! in-memory transport and kio's simulator.

use std::time::Duration;

use moq_net::frame::Frame;
use moq_net::transport::memory;
use moq_relay::cluster::Cluster;

use crate::memory::{cluster, newest};

/// Long enough that only a hang reaches it; simulated time skips straight there.
const TIMEOUT: Duration = Duration::from_secs(60);

/// Links `dialer` to `acceptor` over a fresh in-memory session, each side running
/// the handles its cluster gives a peer link.
async fn link(dialer: &Cluster, acceptor: &Cluster) -> moq_net::Session {
	let version = newest();
	let mut config = memory::Config::default();
	config.protocol = Some(version.alpn().to_string());
	let (dialed, accepted) = memory::pair(config);

	let dialing = dialer.peer_link(false);
	let accepting = acceptor.peer_link(false);
	let client = moq_net::Client::new()
		.with_versions(version.into())
		.with_publisher(dialing.publisher)
		.with_subscriber(dialing.subscriber)
		.with_limits(dialing.limits)
		.with_stats(dialing.stats);
	let server = moq_net::Server::new()
		.with_versions(version.into())
		.with_publisher(accepting.publisher)
		.with_subscriber(accepting.subscriber)
		.with_limits(accepting.limits)
		.with_stats(accepting.stats);
	// The accepting side runs on its own task: from lite-05 on, the SETUP it waits
	// for is written by the dialer's driver, which runs once `connect` returns.
	drop(kio::clock::sim::spawn(async move {
		let (session, driver) = server
			.accept(moq_net::clock::Instant::now(), accepted)
			.await
			.expect("accepted link");
		drop(kio::clock::sim::spawn(moq_net::clock::run(driver)));
		session.closed().await;
	}));
	let (session, driver) = client
		.connect(moq_net::clock::Instant::now(), dialed)
		.await
		.expect("dialed link");
	drop(kio::clock::sim::spawn(moq_net::clock::run(driver)));
	session
}

/// Waits until `origin` lists an active route at `path`, hidden ones included.
async fn routed(origin: &moq_net::origin::Producer, path: &str) {
	let mut routes = origin.consume().with_hidden(true).routes();
	kio::clock::timeout(TIMEOUT, async {
		loop {
			match routes.next().await.expect("origin closed") {
				moq_net::origin::RouteEvent {
					kind: moq_net::origin::RouteKind::Start | moq_net::origin::RouteKind::Update,
					announce,
					..
				} if announce.prefix.as_str() == path => return,
				_ => {}
			}
		}
	})
	.await
	.unwrap_or_else(|_| panic!("{path} never reached the linked relay"));
}

/// A broadcast on either relay reaches the other over the link, hidden ones too,
/// and a viewer on the far relay reads its frames.
#[kio::test]
async fn an_embedder_link_carries_broadcasts_both_ways() {
	let (a, b) = (cluster(), cluster());
	let _link = link(&a, &b).await;

	let broadcast = a
		.origin
		.route("live/cam", moq_net::origin::RouteOptions::default())
		.expect("create broadcast");
	let info = moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI);
	let track = broadcast.broadcast().create_track("video", info).expect("create track");
	let group = track
		.append_group(Frame::new(moq_net::Timestamp::from_millis(0).unwrap(), b"cam".as_ref()))
		.expect("append group");
	group.finish().expect("finish group");
	let _hidden = a
		.origin
		.route(".hidden/a", moq_net::origin::RouteOptions::default())
		.expect("create hidden");
	let _back = b
		.origin
		.route("live/back", moq_net::origin::RouteOptions::default())
		.expect("create broadcast");

	routed(&b.origin, "live/cam").await;
	routed(&b.origin, ".hidden/a").await;
	routed(&a.origin, "live/back").await;

	let remote = kio::clock::timeout(TIMEOUT, async {
		b.origin
			.consume()
			.follow("live/cam", None)
			.unwrap()
			.available()
			.await
			.unwrap()
			.unwrap()
	})
	.await
	.expect("broadcast available");
	let mut sub = remote.track("video").unwrap().subscribe(None).await.unwrap();
	let mut got = kio::clock::timeout(TIMEOUT, sub.recv_group())
		.await
		.expect("group timeout")
		.unwrap()
		.unwrap();
	let frame = got.read_frame().await.unwrap().unwrap();
	assert_eq!(frame.payload, b"cam".as_ref());
}

//! A moq-lite-07 viewer behind a moq-transport peer link asks for history and learns the
//! fate of every group it asked for: the group, or an error. It never waits forever.
//!
//! The edge relay reaches the origin relay over moq-transport, and the viewer's fetches
//! reach the edge as one range of groups it does not hold. A moq-transport publisher
//! refuses a FETCH spanning more than one group until `quest/m3/ietf-range-fetch.md`
//! serves ranges, so the edge has to get past that refusal or report it.
//!
//! The relays run on kio's simulator, so a hang shows up as a timeout in simulated time.

use std::time::Duration;

use moq_net::frame::Frame;
use moq_relay::sim::{self, Net};
use moq_relay::{cluster, shutdown};

use crate::memory;

/// Long enough that only a hang reaches it; simulated time skips straight there.
const TIMEOUT: Duration = Duration::from_secs(15);
const PATH: &str = "live";
const TRACK: &str = "video";
/// Groups written before anyone subscribes, so all but the newest are history the edge
/// never received.
const GROUPS: u64 = 16;

fn version(name: &str) -> moq_net::Version {
	name.parse().expect("parse version")
}

/// Write group `group`, keyed by its index in milliseconds.
fn write_group(track: &mut moq_net::track::Producer, group: u64) {
	let timestamp = moq_net::Timestamp::from_millis(group).expect("timestamp");
	let writer = track
		.append_group(Frame::new(timestamp, payload(group)))
		.expect("append group");
	writer.finish().expect("finish group");
}

fn payload(group: u64) -> Vec<u8> {
	format!("group {group}").into_bytes()
}

#[test]
fn history_across_a_transport_peer_never_hangs() {
	memory::run(|| history_across_a_transport_peer("moq-transport-18"));
	memory::run(|| history_across_a_transport_peer("moq-transport-20"));
	memory::run(|| history_across_a_transport_peer("moq-transport-22"));
}

async fn history_across_a_transport_peer(link: &'static str) {
	let net = Net::new();
	let auth = memory::public(&[""], &[], &[]);

	// The origin relay accepts the edge's dial on the version the edge offers.
	let origin = memory::spawn_cluster(net.options("origin", &[]));
	net.relay("origin", &origin, &auth, &shutdown::Observer::disabled());
	let origin = memory::start(origin, moq_tokio::connect::Config::default()).await;
	let edge = memory::spawn_cluster(net.options("edge", &["origin"]));
	net.relay("edge", &edge, &auth, &shutdown::Observer::disabled());
	let mut connect = moq_tokio::connect::Config::default();
	connect.version = vec![version(link)];
	let edge: cluster::Cluster = memory::start(edge, connect).await;
	kio::clock::sim::idle().await;
	assert_eq!(net.accepted("origin"), 1, "{link}: the edge dialed the origin");

	// The publisher keeps every group, so the origin can always reach each one.
	let published = sim::origin();
	let broadcast = published
		.route(PATH, moq_net::origin::RouteOptions::default())
		.expect("create broadcast");
	let info = moq_net::track::Info::default()
		.with_timescale(moq_net::Timescale::MILLI)
		.with_max_age(None);
	let mut track = broadcast.broadcast().create_track(TRACK, info).expect("create track");
	for group in 0..GROUPS {
		write_group(&mut track, group);
	}
	let _publisher = kio::clock::timeout(
		TIMEOUT,
		memory::connect(
			moq_net::Client::new().with_publisher(published.consume()),
			version("moq-lite-07-wip"),
			&origin,
			&auth,
		),
	)
	.await
	.expect("publisher connect timed out")
	.expect("publisher connect failed");

	let viewed = sim::origin();
	let _viewer = kio::clock::timeout(
		TIMEOUT,
		memory::connect(
			moq_net::Client::new().with_subscriber(viewed.clone()),
			version("moq-lite-07-wip"),
			&edge,
			&auth,
		),
	)
	.await
	.expect("viewer connect timed out")
	.expect("viewer connect failed");
	let remote = kio::clock::timeout(TIMEOUT, viewed.consume().follow(PATH, None).unwrap().available())
		.await
		.expect("never announced")
		.expect("broadcast unroutable")
		.expect("the first change is an identity");
	let remote = remote.track(TRACK).expect("track");
	let mut live = kio::clock::timeout(TIMEOUT, remote.subscribe(None))
		.await
		.expect("subscribe timed out")
		.expect("subscribe rejected");
	let newest = kio::clock::timeout(TIMEOUT, live.recv_group())
		.await
		.expect("no live group")
		.expect("live subscription failed")
		.expect("track ended");
	assert_eq!(
		newest.start,
		GROUPS - 1,
		"{link}: the live subscription starts at the newest group"
	);

	// Ask for every earlier group at once, so the viewer folds them into one range.
	let fetches = (0..GROUPS - 1).map(|group| {
		let fetching = remote.fetch_group(group, None);
		async move {
			let fetched = kio::clock::timeout(TIMEOUT, async {
				let mut fetched = fetching.await?;
				fetched.read_frame().await
			});
			match fetched.await {
				Ok(Ok(Some(frame))) => {
					assert_eq!(
						frame.payload,
						payload(group),
						"{link}: group {group} carried another payload"
					);
					(group, Ok(()))
				}
				Ok(Ok(None)) => panic!("{link}: group {group} finished with no frame"),
				Ok(Err(err)) => (group, Err(Some(err))),
				Err(_) => (group, Err(None)),
			}
		}
	});
	let outcomes = futures::future::join_all(fetches).await;
	let hung: Vec<u64> = (outcomes.iter())
		.filter(|(_, outcome)| matches!(outcome, Err(None)))
		.map(|(group, _)| *group)
		.collect();
	assert!(
		hung.is_empty(),
		"{link}: groups {hung:?} never answered within {TIMEOUT:?}"
	);
}

//! A GOAWAY migration closes the old session once nothing flows on it, rather than holding
//! it to the handover cap.

use moq_net::frame::Frame;
use std::time::Duration;

/// The only version whose routes carry the epoch that lets a subscription resume across
/// the move.
const LITE_07: &str = "moq-lite-07";

/// The client's handover cap, far past [`TIMEOUT`]: the GOAWAY names no deadline, so only
/// the early close can end the old session within a test.
const HANDOVER: Duration = Duration::from_secs(3600);

const TIMEOUT: Duration = Duration::from_secs(10);

/// Groups each viewer reads between two steps.
const GROUPS: usize = 10;

/// The publisher's default zero max age would clamp the viewer to the live edge.
const BUDGET: Duration = Duration::from_secs(5);

/// A millisecond track: the frames written here carry timestamps.
fn timed() -> moq_net::track::Info {
	moq_net::track::Info::default()
		.with_timescale(moq_net::Timescale::MILLI)
		.with_max_age(BUDGET)
}

/// A relay: one origin every accepted session publishes from and subscribes into,
/// speaking `versions`, or the defaults when empty. Returns the port it listens on and
/// each session it accepts.
async fn relay(
	origin: &moq_net::origin::Producer,
	versions: Vec<moq_net::Version>,
) -> (u16, tokio::sync::mpsc::UnboundedReceiver<moq_net::Session>) {
	relay_into(origin, origin.clone(), versions).await
}

/// A relay as [`relay`], subscribing into `ingress` instead, whose scope is the grant a
/// client's publications are checked against.
async fn relay_into(
	origin: &moq_net::origin::Producer,
	ingress: moq_net::origin::Producer,
	versions: Vec<moq_net::Version>,
) -> (u16, tokio::sync::mpsc::UnboundedReceiver<moq_net::Session>) {
	let mut listen = moq_tokio::listen::Config::default();
	listen.tcp.bind = Some("127.0.0.1:0".parse().unwrap());
	if !versions.is_empty() {
		listen.version = versions;
	}
	let mut server = listen
		.init(Default::default())
		.expect("init server")
		.listen()
		.await
		.expect("bind tcp listener");
	let port = server.tcp_local_addr().expect("tcp listener bound").port();
	let (accepted, sessions) = tokio::sync::mpsc::unbounded_channel();
	let origin = origin.clone();
	tokio::spawn(async move {
		while let Ok(request) = server.accept().await {
			let request = request.with_publisher(&origin).with_subscriber(ingress.clone());
			if let Ok(session) = request.ok().await {
				let _ = accepted.send(session);
			}
		}
	});
	(port, sessions)
}

/// A client sharing `origin` with the relay on `port`, speaking `versions`, or the
/// defaults when empty.
async fn connect(
	origin: &moq_net::origin::Producer,
	port: u16,
	versions: Vec<moq_net::Version>,
) -> moq_tokio::Connection {
	let mut config = moq_tokio::connect::Config::default();
	if !versions.is_empty() {
		config.version = versions;
	}
	config.goaway.handover = Some(HANDOVER.into());
	// Healthy well before the GOAWAY, so the replacement dials without a backoff.
	let mut client = moq_tokio::client::Config::default();
	client.connect = config;
	client.healthy = Some(Duration::from_millis(100));
	let connecting = client
		.init()
		.expect("init client")
		.with_publisher(origin)
		.with_subscriber(origin.clone())
		.connect(format!("tcp://127.0.0.1:{port}/").parse::<url::Url>().unwrap());
	kio::clock::timeout(TIMEOUT, connecting)
		.await
		.expect("the client never connected")
		.expect("connect failed")
}

/// Append one complete group carrying its own sequence number.
fn append(track: &moq_net::track::Producer) {
	let start = track.largest().map_or(0, |largest| largest.group + 1);
	let group = track
		.append_group(Frame::new(
			moq_net::Timestamp::from_millis(start).unwrap(),
			start.to_string().into_bytes(),
		))
		.expect("append group");
	group.finish().expect("finish group");
}

/// Announce `name` on `origin`, and publish a group carrying its own sequence number every
/// 20ms for the rest of the test.
fn publish(origin: &moq_net::origin::Producer, name: &str) {
	let broadcast = origin
		.route(name, moq_net::origin::RouteOptions::default())
		.expect("announce");
	let track = broadcast
		.broadcast()
		.create_track("video", timed())
		.expect("create track");
	tokio::spawn(async move {
		let _broadcast = broadcast;
		loop {
			append(&track);
			kio::clock::sleep(Duration::from_millis(20)).await;
		}
	});
}

/// Read `name`'s track through `origin`, sending each group's sequence once its payload
/// checks out. Dropping the receiver ends the subscription.
fn view(origin: &moq_net::origin::Producer, name: &str) -> tokio::sync::mpsc::UnboundedReceiver<u64> {
	let (seen, sequences) = tokio::sync::mpsc::unbounded_channel();
	let consumer = origin.consume();
	let name = name.to_string();
	tokio::spawn(async move {
		let broadcast = consumer
			.follow(name.as_str(), None)
			.expect("follow")
			.available()
			.await
			.expect("the broadcast resolves")
			.unwrap();
		// A budget, so a group the move delays is late rather than skipped.
		let subscription = moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::from(
			moq_net::track::Start::Live {
				min: None,
				max: Some(BUDGET),
			},
		)]);
		let mut track = broadcast
			.track("video")
			.expect("track")
			.subscribe(subscription)
			.await
			.expect("subscribe")
			.ordered();
		while let Some(mut group) = track.next_group().await.expect("the subscription failed") {
			let frame = group.read_frame().await.expect("read frame").expect("an empty group");
			assert_eq!(frame.payload[..], group.start.to_string().into_bytes()[..]);
			if seen.send(group.start).is_err() {
				return;
			}
		}
		panic!("the subscription ended");
	});
	sequences
}

/// Receive `count` sequences, after any already queued.
async fn read(sequences: &mut tokio::sync::mpsc::UnboundedReceiver<u64>, count: usize, into: &mut Vec<u64>) {
	for _ in 0..count {
		let sequence = kio::clock::timeout(TIMEOUT, sequences.recv())
			.await
			.expect("no group arrived")
			.expect("the viewer stopped");
		into.push(sequence);
	}
}

/// Every group from the first read through the last arrived exactly once.
fn assert_contiguous(who: &str, sequences: &[u64]) {
	for pair in sequences.windows(2) {
		assert_eq!(pair[1], pair[0] + 1, "{who} skipped or repeated a group: {sequences:?}");
	}
}

/// Wait for `old` to close, and check it closed cleanly rather than at a cap.
async fn assert_closes(old: &moq_net::Session) {
	let closed = kio::clock::timeout(TIMEOUT, old.closed())
		.await
		.expect("the old session waited for the handover cap");
	assert!(
		matches!(closed, moq_net::Error::Session(moq_net::SessionError::Cancel)),
		"the old session ended with {closed} rather than closing cleanly"
	);
}

/// A stalled viewer can have two complete groups waiting even before GOAWAY.
#[tokio::test(start_paused = true)]
async fn a_viewer_drains_a_backlog_in_order() {
	let origin = moq_tokio::origin::spawn();
	let broadcast = origin.route("down", Default::default()).unwrap();
	let track = broadcast.broadcast().create_track("video", timed()).unwrap();
	let mut viewer = view(&origin, "down");
	append(&track);
	assert_eq!(viewer.recv().await, Some(0));

	// On the current-thread runtime the viewer cannot run between these appends.
	append(&track);
	append(&track);
	assert_eq!(viewer.recv().await, Some(1));
	assert_eq!(viewer.recv().await, Some(2));
}

/// A client publishing one track and reading another through a relay migrates on the
/// relay's GOAWAY. With an epoch, both subscriptions resume on the replacement at a group
/// boundary, which leaves the old session carrying nothing, so it closes long before the
/// handover cap.
#[tokio::test]
async fn a_migrated_session_closes_once_nothing_flows() {
	let versions = vec![LITE_07.parse().unwrap()];
	let origin = moq_tokio::origin::spawn();
	let (port, mut sessions) = relay(&origin, versions.clone()).await;
	let local = moq_tokio::origin::spawn();
	let _connection = connect(&local, port, versions).await;
	let old = kio::clock::timeout(TIMEOUT, sessions.recv())
		.await
		.expect("the client never connected")
		.expect("the relay stopped");

	// Each broadcast mints an identity the migration carries across sessions.
	publish(&local, "up");
	publish(&origin, "down");
	let mut upstream = view(&origin, "up");
	let mut downstream = view(&local, "down");
	let (mut up, mut down) = (Vec::new(), Vec::new());
	read(&mut upstream, GROUPS, &mut up).await;
	read(&mut downstream, GROUPS, &mut down).await;

	old.goaway(moq_net::goaway::Goaway::new()).expect("send goaway");
	// Held, since dropping the last handle closes the replacement.
	let _replacement = kio::clock::timeout(TIMEOUT, sessions.recv())
		.await
		.expect("the client never redialed")
		.expect("the relay stopped");
	assert_closes(&old).await;

	// Delivery carries on through the replacement without a hole or a repeat.
	read(&mut upstream, GROUPS, &mut up).await;
	read(&mut downstream, GROUPS, &mut down).await;
	assert_contiguous("the relay", &up);
	assert_contiguous("the client", &down);
	assert!(sessions.try_recv().is_err(), "the client dialed past its replacement");
}

/// Without an epoch, as below lite-07, a subscription stays on the identity it started on,
/// so the old session keeps serving it after the replacement is up. It closes once the
/// application lets that subscription go, not at the handover cap.
#[tokio::test]
async fn a_predecessor_serves_until_its_last_subscription_leaves() {
	let versions: Vec<moq_net::Version> = vec!["moq-lite-06".parse().unwrap()];
	let origin = moq_tokio::origin::spawn();
	let (port, mut sessions) = relay(&origin, versions.clone()).await;
	let local = moq_tokio::origin::spawn();
	let _connection = connect(&local, port, versions).await;
	let old = kio::clock::timeout(TIMEOUT, sessions.recv())
		.await
		.expect("the client never connected")
		.expect("the relay stopped");

	publish(&origin, "down");
	let mut downstream = view(&local, "down");
	let mut down = Vec::new();
	read(&mut downstream, GROUPS, &mut down).await;

	old.goaway(moq_net::goaway::Goaway::new()).expect("send goaway");
	// Held, since dropping the last handle closes the replacement.
	let _replacement = kio::clock::timeout(TIMEOUT, sessions.recv())
		.await
		.expect("the client never redialed")
		.expect("the relay stopped");

	// These groups can only come through the old session, which the subscription stays on.
	read(&mut downstream, GROUPS, &mut down).await;
	assert_contiguous("the client", &down);
	assert!(
		futures_util::FutureExt::now_or_never(old.closed()).is_none(),
		"the old session closed while it still served a subscription"
	);

	drop(downstream);
	assert_closes(&old).await;
	assert!(sessions.try_recv().is_err(), "the client dialed past its replacement");
}

/// A replacement and its draining predecessor share the client's origin, so each sees
/// what the other learned from the relay. Neither checks that against its publish grant:
/// the relay is where it came from, not something this client publishes.
#[tokio::test]
async fn a_replacement_does_not_check_what_its_predecessor_learned() {
	let versions = vec![LITE_07.parse().unwrap()];
	let origin = moq_tokio::origin::spawn();
	let only = moq_net::Prefixes::from(moq_net::Prefix::try_from("up").unwrap());
	let ingress = origin.scope("", &only).expect("scope");
	let (port, mut sessions) = relay_into(&origin, ingress, versions.clone()).await;
	let local = moq_tokio::origin::spawn();
	let connection = connect(&local, port, versions).await;
	let old = kio::clock::timeout(TIMEOUT, sessions.recv())
		.await
		.expect("the client never connected")
		.expect("the relay stopped");

	publish(&origin, "down");
	let mut downstream = view(&local, "down");
	let mut down = Vec::new();
	read(&mut downstream, GROUPS, &mut down).await;

	old.goaway(moq_net::goaway::Goaway::new()).expect("send goaway");
	let replacement = kio::clock::timeout(TIMEOUT, sessions.recv())
		.await
		.expect("the client never redialed")
		.expect("the relay stopped");

	// The old session still serves `down` into the shared origin while the replacement runs.
	read(&mut downstream, GROUPS, &mut down).await;
	assert_contiguous("the client", &down);
	assert!(
		futures_util::FutureExt::now_or_never(replacement.closed()).is_none(),
		"the replacement closed while its predecessor served a subscription"
	);
	drop(downstream);
	assert_closes(&old).await;
	assert!(futures_util::FutureExt::now_or_never(replacement.closed()).is_none());
	assert_eq!(connection.connects(), 2, "the client dialed past its replacement");
}

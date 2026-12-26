#![cfg(feature = "async")]

//! GOAWAY behavior tests over the in-memory mock transport.
//!
//! The mock delivers all queued bytes deterministically (no real QUIC or
//! network I/O), so these tests are reliable without sleeps: every wait is on
//! an observable event.

use crate::support;
use support::AppendNext;

use std::time::Duration;

use moq_net::{Version, goaway::Goaway};
use support::Draining;
use support::harness::{MockConnectOptions, MockPair, connect_mock};
use support::mock::create_mock_session_pair;

/// A millisecond track: the frames written here carry timestamps.
fn timed() -> moq_net::track::Info {
	moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI)
}

/// Build an origin producer, spawning its driver on the ambient runtime.
fn produce_origin() -> moq_net::origin::Producer {
	let mut config = moq_net::origin::Config::default();
	config.proxy = true;
	let (producer, driver) = moq_net::origin::Producer::new(config);
	support::harness::spawn(driver);
	producer
}

/// Maximum time any single test may run before being treated as a deadlock.
const TEST_TIMEOUT: Duration = Duration::from_secs(10);

/// Every version with GOAWAY support, across both wires and their distinct
/// channels: the lite Goaway control stream and the IETF SETUP uni streams.
const GOAWAY_VERSIONS: &[&str] = &[
	"moq-lite-04",
	"moq-lite-05",
	"moq-transport-18",
	"moq-transport-22",
	"moq-transport-23",
];

/// A full receive window or missing FIN ACK cannot hold a drain beyond its local deadline.
async fn closes_stalled_goaway(version: Version, writes: bool) {
	let pair = connect_mock(MockConnectOptions::new(version)).await;
	kio::clock::sim::idle().await;
	let before = pair.server_transport.blocked_writes();
	if writes {
		pair.server_transport.hold_writes();
	} else {
		pair.server_transport.hold_fin_acknowledgements();
	}
	let started = kio::clock::now();
	let timeout = Duration::from_secs(1);
	pair.server.goaway(Goaway::new().with_timeout(Some(timeout))).unwrap();
	let reason = kio::clock::timeout(timeout * 2, pair.server.closed())
		.await
		.unwrap_or_else(|_| panic!("{version}: a stalled GOAWAY held the session past its deadline"));
	assert!(
		matches!(reason, moq_net::Error::Session(moq_net::SessionError::GoawayTimeout)),
		"{version}: {reason}"
	);
	assert_eq!(kio::clock::now() - started, timeout, "{version}: drain window moved");
	if writes {
		assert!(
			pair.server_transport.blocked_writes() > before,
			"{version}: GOAWAY never tried to write"
		);
	}
}

#[kio::test]
async fn a_stalled_lite_goaway_is_still_closed_at_the_deadline() {
	for name in ["moq-lite-04", "moq-lite-05", "moq-lite-06", "moq-lite-07"] {
		let version = name.parse().unwrap();
		for writes in [false, true] {
			closes_stalled_goaway(version, writes).await;
		}
	}
}

#[kio::test]
async fn a_stalled_ietf_goaway_is_still_closed_at_the_deadline() {
	for version in support::every_version()
		.into_iter()
		.filter(|version| !version.is_lite())
	{
		closes_stalled_goaway(version, true).await;
	}
}

/// Server drains with a redirect URI; the client observes it through
/// `Session::draining()`. Exercises every GOAWAY channel in the version
/// matrix, in both directions.
#[kio::test]
async fn goaway_send_receive_all_versions() {
	for version in GOAWAY_VERSIONS {
		kio::clock::timeout(TEST_TIMEOUT, async {
			let version: Version = version.parse().unwrap();
			let pair = connect_mock(MockConnectOptions::new(version)).await;

			// Server -> client.
			pair.server
				.goaway(Goaway::redirect("https://new.example.com"))
				.expect("send goaway");

			let goaway = pair
				.client
				.draining()
				.recv()
				.await
				.expect("session closed before GOAWAY");
			assert_eq!(goaway.uri(), "https://new.example.com", "version {version}");
			assert!(pair.client.draining().peek().is_some(), "version {version}");
			// No deadline was advertised.
			assert_eq!(goaway.timeout(), None, "version {version}");

			// A session sends at most one GOAWAY: a second is refused, not silently
			// swapped in behind the peer's back.
			let err = pair
				.server
				.goaway(Goaway::redirect("https://second.example.com"))
				.expect_err("a session sends one GOAWAY");
			assert!(matches!(err, moq_net::Error::Duplicate), "version {version}");

			// Client leaves; the drain completes.
			drop(pair.client);
			pair.server.closed().await;
		})
		.await
		.unwrap_or_else(|_| panic!("test timed out on {version} (likely a mock deadlock)"));
	}
}

/// The IETF GOAWAY carries a timeout on the wire; the receiver observes the
/// sender's advertised deadline.
#[kio::test]
async fn goaway_wire_timeout_moq_transport() {
	kio::clock::timeout(TEST_TIMEOUT, async {
		let version: Version = "moq-transport-18".parse().unwrap();
		let pair = connect_mock(MockConnectOptions::new(version)).await;

		pair.server
			.goaway(Goaway::redirect("moqt://relay.example/").with_timeout(Some(Duration::from_secs(5))))
			.expect("send goaway");

		let goaway = pair
			.client
			.draining()
			.recv()
			.await
			.expect("session closed before GOAWAY");
		assert_eq!(goaway.uri(), "moqt://relay.example/");
		assert_eq!(goaway.timeout(), Some(Duration::from_secs(5)));

		drop(pair.client);
		pair.server.closed().await;
	})
	.await
	.expect("test timed out (likely a mock deadlock)");
}

/// The client also drains the server: GOAWAY is symmetric.
#[kio::test]
async fn goaway_client_to_server_moq_lite_04() {
	kio::clock::timeout(TEST_TIMEOUT, async {
		let version: Version = "moq-lite-04".parse().unwrap();
		let pair = connect_mock(MockConnectOptions::new(version)).await;

		pair.client.goaway(Goaway::new()).expect("send goaway");

		let goaway = pair
			.server
			.draining()
			.recv()
			.await
			.expect("session closed before GOAWAY");
		assert_eq!(goaway.uri(), "", "empty URI = reconnect to the same endpoint");
		assert!(pair.server.draining().peek().is_some());

		drop(pair.server);
		pair.client.closed().await;
	})
	.await
	.expect("test timed out (likely a mock deadlock)");
}

/// A version with no GOAWAY message (moq-lite-03 and earlier) still drains: the
/// deadline is the sender's own timer, so the session closes on schedule even
/// though the peer is never told why. Callers do not branch on the version.
#[kio::test]
async fn goaway_drains_without_a_wire_message_moq_lite_03() {
	kio::clock::timeout(TEST_TIMEOUT, async {
		let version: Version = "moq-lite-03".parse().unwrap();
		let pair = connect_mock(MockConnectOptions::new(version)).await;

		pair.server
			.goaway(Goaway::new().with_timeout(Some(Duration::from_secs(1))))
			.expect("drain is available on every version");

		// Nothing reaches the peer, since this version has no GOAWAY message.
		assert!(pair.client.draining().peek().is_none());

		// The deadline still force-closes the session on schedule.
		let err = pair.server.closed().await;
		assert!(
			matches!(err, moq_net::Error::Session(moq_net::SessionError::GoawayTimeout)),
			"expected a GoawayTimeout close, got {err}"
		);
	})
	.await
	.expect("test timed out (a version without GOAWAY must still honor the deadline)");
}

/// A moq-transport client cannot tell a server where to reconnect, so naming a
/// URI is refused locally instead of getting the session closed by the peer.
#[kio::test]
async fn goaway_client_redirect_refused_moq_transport_18() {
	kio::clock::timeout(TEST_TIMEOUT, async {
		let version: Version = "moq-transport-18".parse().unwrap();
		let pair = connect_mock(MockConnectOptions::new(version)).await;

		let err = pair
			.client
			.goaway(Goaway::redirect("https://elsewhere.example/"))
			.expect_err("a client may not name a redirect URI");
		assert!(matches!(err, moq_net::Error::ProtocolViolation));
		// The refusal is local, so nothing was claimed: the client may still send the
		// empty-URI GOAWAY it was always allowed to send.
		pair.client.goaway(Goaway::new()).expect("an empty URI is legal");

		// An empty URI ("I am leaving") is what a client may send. Check it from the
		// server side, which is the direction allowed to redirect at all.
		pair.server.goaway(Goaway::new()).expect("send goaway");
		let goaway = pair
			.client
			.draining()
			.recv()
			.await
			.expect("session closed before GOAWAY");
		assert_eq!(goaway.uri(), "");
	})
	.await
	.expect("test timed out (likely a mock deadlock)");
}

/// The draining side force-closes the session when the peer overstays the
/// deadline, and the peer observes the GOAWAY_TIMEOUT close code.
#[kio::test]
async fn goaway_timeout_force_close_moq_transport_17() {
	kio::clock::timeout(TEST_TIMEOUT, async {
		let version: Version = "moq-transport-18".parse().unwrap();
		let pair = connect_mock(MockConnectOptions::new(version)).await;

		pair.server
			.goaway(Goaway::redirect("moqt://relay.example/").with_timeout(Some(Duration::from_millis(100))))
			.expect("send goaway");

		// The client observes the GOAWAY but deliberately does NOT leave.
		let goaway = pair
			.client
			.draining()
			.recv()
			.await
			.expect("session closed before GOAWAY");
		assert_eq!(goaway.timeout(), Some(Duration::from_millis(100)));

		// The deadline fires and the driver force-closes with GOAWAY_TIMEOUT (0x10),
		// which the peer decodes back through the session registry.
		let reason = pair.client.closed().await;
		assert!(
			matches!(reason, moq_net::Error::Session(moq_net::SessionError::GoawayTimeout)),
			"peer should observe the GoawayTimeout close: {reason}"
		);
	})
	.await
	.expect("test timed out (likely a mock deadlock)");
}

/// Regression: a duplicate GOAWAY (a protocol violation; a peer sends at most
/// one per session) is ignored rather than replacing the first payload, since
/// an observer may already be acting on the first URI.
///
/// The public API's drain claim only ever sends one GOAWAY per session, so the
/// handshake is hand-rolled to keep a raw transport clone for injecting
/// wire-level GOAWAY control streams.
#[kio::test]
async fn duplicate_goaway_keeps_first_payload_moq_lite_04() {
	/// Open a raw lite Goaway control stream:
	/// `[ControlType::Goaway][message size][uri length][uri bytes]`.
	/// Varints under 64 encode as a single byte, so the frame is hand-rolled.
	/// Returns the recv half so the caller can wait for the peer to fully
	/// process (and drop) the stream.
	async fn send_goaway_raw<S: moq_net::transport::poll::Session>(session: &mut S, uri: &str) -> S::RecvStream {
		use moq_net::transport::poll::SendStream as _;
		assert!(uri.len() < 63, "helper only encodes single-byte varints");
		// Message body = [uri length varint][uri bytes]; the size prefix covers it.
		let mut frame = vec![0x05u8, uri.len() as u8 + 1, uri.len() as u8];
		frame.extend_from_slice(uri.as_bytes());

		let (mut send, recv) = session
			.open_bi(Default::default())
			.await
			.map_err(|e| e.to_string())
			.expect("open_bi");
		let n = send.write(&frame).await.map_err(|e| e.to_string()).expect("write");
		assert_eq!(n, frame.len());
		send.finish().map_err(|e| e.to_string()).expect("finish");
		recv
	}

	/// Block until the peer closes its half of the stream, i.e. it finished
	/// processing the control message and dropped the stream.
	async fn wait_processed<R: moq_net::transport::poll::RecvStream>(mut recv: R) {
		while let Ok(Some(_)) = recv.read_chunk(usize::MAX).await {}
	}

	kio::clock::timeout(TEST_TIMEOUT, async {
		let version: Version = "moq-lite-04".parse().unwrap();

		let mut mock = moq_net::transport::memory::Config::default();
		mock.protocol = Some(version.alpn().to_string());
		let (client_transport, server_transport) = create_mock_session_pair(mock);
		let server_raw = server_transport.clone();

		let client = moq_net::Client::new().with_versions(version.into());
		let server = moq_net::Server::new().with_versions(version.into());
		let (client_result, server_result) = futures_util::future::join(
			client.connect(support::harness::now(), client_transport),
			server.accept(support::harness::now(), server_transport),
		)
		.await;
		let (client_session, client_driver) = client_result.expect("client handshake failed");
		support::harness::spawn(client_driver);
		let (_server_session, server_driver) = server_result.expect("server handshake failed");
		support::harness::spawn(server_driver);

		// First GOAWAY: observed with its URI. Waiting for the peer to close the
		// stream guarantees the control message was fully processed.
		let mut server_raw = server_raw;
		let recv_a = send_goaway_raw(&mut server_raw, "a").await;
		wait_processed(recv_a).await;
		let goaway = client_session
			.draining()
			.recv()
			.await
			.expect("session closed before GOAWAY");
		assert_eq!(goaway.uri(), "a");
		assert!(client_session.draining().peek().is_some());

		// Second GOAWAY: once the client has fully processed the stream, the
		// observed payload must still carry the FIRST URI.
		let recv_b = send_goaway_raw(&mut server_raw, "bb").await;
		wait_processed(recv_b).await;

		let goaway = client_session
			.draining()
			.recv()
			.await
			.expect("session closed before GOAWAY");
		assert_eq!(goaway.uri(), "a", "duplicate GOAWAY must not replace the first payload");
	})
	.await
	.expect("test timed out (likely a mock deadlock)");
}

/// After a received GOAWAY, a new subscription still opens on the draining
/// session, which is the only route, while an existing one keeps delivering.
async fn goaway_keeps_new_subscribes(version: Version) {
	kio::clock::timeout(TEST_TIMEOUT, async {
		// Server publishes a broadcast with one live track.
		let pub_origin = produce_origin();
		let broadcast = pub_origin
			.route("test", moq_net::origin::RouteOptions::hidden())
			.expect("create broadcast");
		broadcast.announce().expect("announce");
		let track = broadcast
			.broadcast()
			.create_track("video", timed())
			.expect("create track");
		// A second track with content ready for the subscribe opened after the GOAWAY.
		let audio = broadcast
			.broadcast()
			.create_track("audio", timed())
			.expect("create track");
		let audio_group = audio.append_next(b"audio".as_ref()).expect("append group");
		audio_group.finish().expect("finish group");

		// Client consumes into its own origin.
		let sub_origin = produce_origin();

		let mut opts = MockConnectOptions::new(version);
		opts.server_publish = Some(pub_origin.consume());
		opts.client_subscribe = Some(sub_origin.clone());
		let MockPair { client, server, .. } = connect_mock(opts).await;

		// Subscribe BEFORE the GOAWAY and receive a first group.
		let sub = sub_origin.consume();
		let bc = sub
			.follow("test", None)
			.unwrap()
			.available()
			.await
			.expect("broadcast resolves")
			.unwrap();
		let mut existing = bc.track("video").unwrap().subscribe(None).await.expect("subscribe");

		let group = track.append_next(b"before".as_ref()).expect("append group");
		group.finish().expect("finish group");

		let mut group_sub = existing
			.recv_group()
			.await
			.expect("recv_group")
			.expect("track closed prematurely");
		let frame = group_sub.read_frame().await.expect("read frame").expect("frame");
		assert_eq!(&frame.payload[..], b"before");

		// Server drains; the client observes the GOAWAY.
		server
			.goaway(moq_net::goaway::Goaway::redirect("https://elsewhere.example/"))
			.expect("send goaway");
		client.draining().recv().await.expect("goaway");
		assert!(client.draining().peek().is_some());

		// A NEW subscription opens on the draining session rather than failing:
		// with no replacement route yet, it is still the best path.
		let mut late = bc
			.track("audio")
			.unwrap()
			.subscribe(None)
			.await
			.expect("subscribe after GOAWAY");
		let mut group_sub = late
			.recv_group()
			.await
			.expect("recv_group")
			.expect("track closed prematurely");
		let frame = group_sub.read_frame().await.expect("read frame").expect("frame");
		assert_eq!(&frame.payload[..], b"audio");

		// The EXISTING subscription keeps flowing.
		let group = track.append_next(b"after".as_ref()).expect("append group");
		group.finish().expect("finish group");

		let mut group_sub = existing
			.recv_group()
			.await
			.expect("recv_group")
			.expect("track closed prematurely");
		let frame = group_sub.read_frame().await.expect("read frame").expect("frame");
		assert_eq!(
			&frame.payload[..],
			b"after",
			"existing subscription must keep flowing after GOAWAY"
		);
	})
	.await
	.expect("test timed out (likely a mock deadlock)");
}

#[kio::test]
async fn goaway_keeps_new_subscribes_moq_lite_04() {
	goaway_keeps_new_subscribes("moq-lite-04".parse().unwrap()).await;
}

#[kio::test]
async fn goaway_keeps_new_subscribes_moq_lite_05() {
	goaway_keeps_new_subscribes("moq-lite-05".parse().unwrap()).await;
}

#[kio::test]
async fn goaway_keeps_new_subscribes_moq_transport_22() {
	goaway_keeps_new_subscribes("moq-transport-22".parse().unwrap()).await;
}

/// A GOAWAY ranks the peer's routes below every other eligible route, whatever their
/// link preference, so the origin stops preferring a connection that is about to close.
/// The drain is local selection state, not a price: the route keeps its real cost.
///
/// The peer sends nothing after the GOAWAY, which is the case that matters: the
/// subscriber has to react to the signal itself, not to a later announce that a
/// draining peer has no reason to send.
async fn goaway_drains_routes(version: Version) {
	kio::clock::timeout(TEST_TIMEOUT, async {
		// A publisher of its own identity at `test`, behind its own session.
		let publish = || {
			let origin = produce_origin();
			let route = origin
				.route("test", moq_net::origin::RouteOptions::hidden())
				.expect("create broadcast");
			route.announce().expect("announce");
			(origin, route)
		};

		let sub_origin = produce_origin();
		let mut announced = sub_origin.consume().routes();

		// A standby on a demoted link serves until the primary lands.
		let (standby_origin, _standby) = publish();
		let mut opts = MockConnectOptions::new(version);
		opts.server_publish = Some(standby_origin.consume());
		opts.client_subscribe = Some(sub_origin.clone().with_priority(moq_net::origin::Priority::new(-1)));
		let _standby_pair = connect_mock(opts).await;
		let standby = route_at(&mut announced, |_| true).await.identity().clone();

		// The primary outranks it by preference.
		let (primary_origin, _primary) = publish();
		let mut opts = MockConnectOptions::new(version);
		opts.server_publish = Some(primary_origin.consume());
		opts.client_subscribe = Some(sub_origin.clone());
		let MockPair { client, server, .. } = connect_mock(opts).await;
		route_at(&mut announced, |route| *route.identity() != standby).await;

		server.goaway(Goaway::new()).expect("send goaway");
		client.draining().recv().await.expect("goaway");

		// Nothing else is sent on the announce stream, so this only resolves if the
		// subscriber acted on the GOAWAY rather than on another message: the draining
		// primary ranks below even the demoted standby.
		route_at(&mut announced, |route| *route.identity() == standby).await;
	})
	.await
	.expect("test timed out (likely a route that never drained)");
}

/// A session's own GOAWAY drains its routes here as the peer's does: a primary that outranks
/// its standby by preference ranks below it once this side leaves it, so readers move to the
/// standby rather than holding the session until it closes. The peer sends nothing, so only
/// the local signal can move the route, and the duplicate check on the peer's GOAWAY is
/// untouched: the peer may still send its own.
async fn our_goaway_drains_routes(version: Version) {
	kio::clock::timeout(TEST_TIMEOUT, async {
		let publish = || {
			let origin = produce_origin();
			let route = origin
				.route("test", moq_net::origin::RouteOptions::hidden())
				.expect("create broadcast");
			route.announce().expect("announce");
			(origin, route)
		};

		let sub_origin = produce_origin();
		let mut announced = sub_origin.consume().routes();

		let (standby_origin, _standby) = publish();
		let mut opts = MockConnectOptions::new(version);
		opts.server_publish = Some(standby_origin.consume());
		opts.client_subscribe = Some(sub_origin.clone().with_priority(moq_net::origin::Priority::new(-1)));
		let _standby_pair = connect_mock(opts).await;
		let standby = route_at(&mut announced, |_| true).await.identity().clone();

		let (primary_origin, _primary) = publish();
		let mut opts = MockConnectOptions::new(version);
		opts.server_publish = Some(primary_origin.consume());
		opts.client_subscribe = Some(sub_origin.clone());
		let MockPair { client, server, .. } = connect_mock(opts).await;
		route_at(&mut announced, |route| *route.identity() != standby).await;

		client.goaway(Goaway::new()).expect("send goaway");
		route_at(&mut announced, |route| *route.identity() == standby).await;

		// The peer's own GOAWAY is still its first, not a duplicate that closes the session.
		server.goaway(Goaway::new()).expect("the peer sends its own");
		client.draining().recv().await.expect("the peer's goaway");
		kio::clock::sleep(Duration::from_secs(1)).await;
		assert!(
			kio::clock::timeout(Duration::ZERO, client.closed()).await.is_err(),
			"the peer's GOAWAY read as a duplicate"
		);
	})
	.await
	.expect("test timed out (likely a route that never drained)");
}

#[kio::test]
async fn our_goaway_drains_routes_moq_lite_04() {
	our_goaway_drains_routes("moq-lite-04".parse().unwrap()).await;
}

#[kio::test]
async fn our_goaway_drains_routes_moq_lite_07() {
	our_goaway_drains_routes("moq-lite-07".parse().unwrap()).await;
}

#[kio::test]
async fn our_goaway_drains_routes_moq_transport_18() {
	our_goaway_drains_routes("moq-transport-18".parse().unwrap()).await;
}

/// The next route `announced` delivers at `test` that `ready` accepts.
async fn route_at(
	announced: &mut moq_net::origin::Routes,
	ready: impl Fn(&moq_net::origin::RouteInfo) -> bool,
) -> moq_net::origin::RouteInfo {
	loop {
		let moq_net::origin::RouteEvent {
			kind:
				moq_net::origin::RouteKind::Start | moq_net::origin::RouteKind::Update | moq_net::origin::RouteKind::Restart,
			announce: update,
			..
		} = announced.next().await.expect("update")
		else {
			continue;
		};
		if update.prefix.as_str() == "test" && ready(&update.route) {
			return update.route;
		}
	}
}

#[kio::test]
async fn goaway_drains_routes_moq_lite_04() {
	goaway_drains_routes("moq-lite-04".parse().unwrap()).await;
}

#[kio::test]
async fn goaway_drains_routes_moq_transport_18() {
	goaway_drains_routes("moq-transport-18".parse().unwrap()).await;
}

over_a_link!(
	a_stalled_lite_goaway_is_still_closed_at_the_deadline,
	our_goaway_drains_routes_moq_lite_07,
);

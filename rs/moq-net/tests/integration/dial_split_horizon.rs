#![cfg(feature = "async")]

//! A dialed session must not be offered a route learned from its peer, and a
//! SUBSCRIBE that arrives for that route must not be sent back to the peer that
//! announced it.
//!
//! The anonymous dial is the hard case: when the peer declares no hop, the
//! accepting side already stamps one, and the dialing side has to as well.

use crate::support;

use std::time::Duration;

use moq_net::{Client, Server, Session, Version, origin, stats};
use std::num::NonZeroU64;
use support::{
	harness::{now, spawn},
	mock::create_mock_session_pair,
};

/// Long enough, in virtual time, for an announce or subscribe to cross the mock link.
const SETTLE: Duration = Duration::from_secs(1);

fn produce(hop: NonZeroU64) -> origin::Producer {
	let (producer, driver) = origin::Producer::new(origin::Config::new(hop));
	spawn(driver);
	producer
}

/// One dial from `dialer` to `edge`, held open for the test.
struct Link {
	_client: Session,
	_server: Session,
	/// Stats on the accepted session, so an announce or subscribe that arrives
	/// there is visible without reading the wire.
	registry: stats::Registry,
}

async fn dial(version: Version, dialer: &origin::Producer, edge: &origin::Producer) -> Link {
	dial_as(version, dialer, edge, None).await
}

/// [`dial`], with the dialer assigning the session `peer_node` instead of a fresh id.
async fn dial_as(
	version: Version,
	dialer: &origin::Producer,
	edge: &origin::Producer,
	peer_node: Option<NonZeroU64>,
) -> Link {
	let registry = stats::Registry::new(stats::Config::new());
	let session_stats = registry
		.tier(stats::Tier::default())
		.session(moq_net::stats::SessionInfo::new(moq_net::Path::from_static("")));
	let mut mock = moq_net::transport::memory::Config::default();
	mock.protocol = Some(version.alpn().to_string());
	let (client_transport, server_transport) = create_mock_session_pair(mock);

	// Cluster dials publish and subscribe through a peer handle, which is what
	// records the announcing session on the route.
	let dialer_origin = dialer.clone().with_link(moq_net::origin::Link::Peer);
	let edge_origin = edge.clone().with_link(moq_net::origin::Link::Peer);
	let mut client = Client::new()
		.with_versions(version.into())
		.with_publisher(dialer_origin.consume().with_hidden(true))
		.with_subscriber(dialer_origin);
	if let Some(node) = peer_node {
		client = client.with_peer_node(node.into());
	}
	let server = Server::new()
		.with_versions(version.into())
		.with_stats(session_stats)
		.with_publisher(edge_origin.consume().with_hidden(true))
		.with_subscriber(edge_origin);

	let client = async {
		let (session, driver) = client
			.connect(now(), client_transport)
			.await
			.expect("client handshake failed");
		spawn(driver);
		session
	};
	let server = async {
		let (session, driver) = server
			.accept(now(), server_transport)
			.await
			.expect("server handshake failed");
		spawn(driver);
		session
	};
	let (client, server) = futures::join!(client, server);
	Link {
		_client: client,
		_server: server,
		registry,
	}
}

fn traffic(registry: &stats::Registry, role: stats::Role) -> stats::Traffic {
	registry
		.snapshot()
		.traffic()
		.into_iter()
		.find(|(_, row, _)| *row == role)
		.map(|(_, _, traffic)| traffic)
		.unwrap_or_default()
}

/// The hop the dialer attributed `path` to, once that announce has arrived.
async fn learned_hop(dialer: &origin::Producer, path: &str) -> u64 {
	let mut announced = dialer.consume().routes();
	let event = kio::clock::timeout(SETTLE, async {
		loop {
			let event = announced.next().await.expect("announce cursor closed");
			let announce = match event {
				moq_net::origin::RouteEvent {
					kind:
						moq_net::origin::RouteKind::Start
						| moq_net::origin::RouteKind::Update
						| moq_net::origin::RouteKind::Restart,
					announce,
					..
				} => announce,
				moq_net::origin::RouteEvent {
					kind: moq_net::origin::RouteKind::End | moq_net::origin::RouteKind::Offline,
					..
				} => continue,
				other => panic!("unexpected route event {other:?}"),
			};
			if announce.prefix.as_str() == path {
				return announce;
			}
		}
	})
	.await
	.unwrap_or_else(|_| panic!("{path}: the dialer never learned the namespace"));

	event
		.route
		.peer_node()
		.unwrap_or_else(|| panic!("{path}: a route learned from the peer looks local"))
		.get()
}

fn hop(id: u64) -> NonZeroU64 {
	NonZeroU64::new(id).unwrap()
}

/// A route reads the id the dialer assigned the session, never the hop the edge declares,
/// and the same id on lite-06, whose AnnounceOk names the edge, as on lite-07 and on
/// moq-transport with the Cluster extension.
#[kio::test]
async fn peer_node_is_the_assigned_id_on_every_version() {
	for version in ["moq-lite-06", "moq-lite-07-wip", "moq-transport-18"] {
		let version: Version = version.parse().unwrap();
		let dialer = produce(hop(1));
		let edge = produce(hop(2));
		let _link = dial_as(version, &dialer, &edge, Some(hop(9))).await;

		let _room = edge.route("room", moq_net::origin::RouteOptions::default()).unwrap();
		assert_eq!(learned_hop(&dialer, "room").await, 9, "{version:?}");
	}
}

/// Edges that declare their own hop over the MoQ Cluster extension.
#[kio::test]
async fn dialed_named_session_does_not_echo_or_route_subscribe_back() {
	split_horizon("moq-transport-18", [hop(2), hop(3)]).await;
}

/// moq-lite-01 carries no hop, so neither side declares one.
#[kio::test]
async fn dialed_anonymous_session_does_not_echo_or_route_subscribe_back() {
	split_horizon("moq-lite-01", [hop(2), hop(3)]).await;
}

/// Edges dialed by one origin each get their own hop. The edge that
/// announced a namespace is not told about it, and the other edge is. A
/// subscribe from that other edge is fetched from the announcer and is not
/// sent back to the subscriber.
async fn split_horizon(version: &str, [publisher_hop, subscriber_hop]: [NonZeroU64; 2]) {
	let version: Version = version.parse().unwrap();
	let dialer = produce(hop(1));
	let publisher = produce(publisher_hop);
	let subscriber = produce(subscriber_hop);
	let to_publisher = dial(version, &dialer, &publisher).await;
	let to_subscriber = dial(version, &dialer, &subscriber).await;

	let broadcast = publisher
		.route("room", moq_net::origin::RouteOptions::hidden())
		.unwrap();
	let track = broadcast.broadcast().create_track("video", None).unwrap();
	broadcast.announce().unwrap();

	let publisher_hop = learned_hop(&dialer, "room").await;
	assert_ne!(
		publisher_hop, 0,
		"an anonymous dial still needs a hop, or its routes echo"
	);

	// The other edge learns the namespace, attributed to a different hop, so the
	// two dials are not one endpoint.
	let mut subscriber_announced = subscriber.consume().routes();
	let subscriber_saw = kio::clock::timeout(SETTLE, subscriber_announced.next())
		.await
		.expect("the other edge never learned the namespace")
		.expect("announce cursor closed");
	let moq_net::origin::RouteEvent {
		kind: moq_net::origin::RouteKind::Start,
		announce: subscriber_saw,
		..
	} = subscriber_saw
	else {
		panic!("the other edge's first event was not the namespace: {subscriber_saw:?}");
	};
	assert_eq!(subscriber_saw.prefix.as_str(), "room");
	let subscriber_hop = subscriber_saw
		.route
		.peer_node()
		.expect("the forwarded route looks local")
		.get();
	assert_ne!(subscriber_hop, publisher_hop, "each dial gets its own hop");
	assert_ne!(subscriber_hop, 0);

	kio::clock::sleep(SETTLE).await;

	let echoed = traffic(&to_publisher.registry, stats::Role::Subscriber);
	assert_eq!(
		echoed.announces_started, 0,
		"the announcing edge was offered its own namespace back"
	);
	let forwarded = traffic(&to_subscriber.registry, stats::Role::Subscriber);
	assert!(
		forwarded.announces_started >= 1,
		"the other edge was not offered the namespace"
	);

	// The subscribe arrives on the dialer's session with the other edge. It has
	// to be fetched from the announcer, and not turned into a subscribe on the
	// session it arrived on.
	let viewed = subscriber
		.consume()
		.request("room", None)
		.await
		.expect("subscriber resolves the namespace");
	let subscription = moq_net::track::Subscription::default();
	let _reader = viewed
		.track("video")
		.unwrap()
		.subscribe(subscription)
		.await
		.expect("subscriber subscribes");
	kio::clock::timeout(SETTLE, crate::support::wanted(track.demand()))
		.await
		.expect("the subscribe never reached the announcer")
		.unwrap();

	kio::clock::sleep(SETTLE).await;

	let from_announcer = traffic(&to_publisher.registry, stats::Role::Publisher);
	assert_eq!(
		from_announcer.subscriptions_started, 1,
		"the subscribe was not routed to the edge that announced it"
	);
	let back_to_subscriber = traffic(&to_subscriber.registry, stats::Role::Publisher);
	assert_eq!(
		back_to_subscriber.subscriptions_started, 0,
		"the subscribe was routed back to the edge that sent it"
	);
}

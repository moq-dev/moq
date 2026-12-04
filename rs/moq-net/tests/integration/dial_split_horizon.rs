#![cfg(feature = "async")]

//! A dialed session must not be offered a route learned from its peer, and a
//! SUBSCRIBE that arrives for that route must not be sent back to the peer that
//! announced it.
//!
//! The anonymous dial is the hard case: when the peer declares no hop, the
//! accepting side already stamps one, and the dialing side has to as well.

use crate::support;

use std::time::Duration;

use moq_net::{Client, NodeId, Server, Session, Version, origin, stats};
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

/// [`produce`], forwarding like a relay, so a moq-lite-07 session on it declares its
/// node in SETUP as older versions always do.
fn produce_declaring(hop: NonZeroU64) -> origin::Producer {
	let mut config = origin::Config::new(hop);
	config.proxy = true;
	let (producer, driver) = origin::Producer::new(config);
	spawn(driver);
	producer
}

/// One dial from `dialer` to `edge`, held open for the test.
struct Link {
	client: Session,
	server: Session,
	/// The node the dialer declared, as the edge's handshake read it.
	declared: Option<NodeId>,
	/// Stats on the accepted session, so an announce or subscribe that arrives
	/// there is visible without reading the wire.
	registry: stats::Registry,
}

/// The node ids each end of a dial pins for its peer instead of a fresh one.
#[derive(Clone, Copy, Default)]
struct Pins {
	/// What the dialer assigns the edge, through `Client::with_peer_node`.
	dialer: Option<NodeId>,
	/// What the edge assigns the dialer, through `server::Handshake::with_peer_node`.
	edge: Option<NodeId>,
}

async fn dial(version: Version, dialer: &origin::Producer, edge: &origin::Producer) -> Link {
	dial_pinned(version, dialer, edge, Pins::default()).await
}

/// [`dial`], with either end pinning the node it assigns the other.
async fn dial_pinned(version: Version, dialer: &origin::Producer, edge: &origin::Producer, pins: Pins) -> Link {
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
	if let Some(node) = pins.dialer {
		client = client.with_peer_node(node);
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
		let mut handshake = server
			.handshake(now(), server_transport)
			.await
			.expect("server handshake failed");
		let declared = handshake.declared_node();
		if let Some(node) = pins.edge {
			handshake = handshake.with_peer_node(node);
		}
		let (session, driver) = handshake.ok().await.expect("server handshake failed");
		spawn(driver);
		(session, declared)
	};
	let (client, (server, declared)) = futures::join!(client, server);
	Link {
		client,
		server,
		declared,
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

/// The node `origin` attributed `path` to, once that announce has arrived.
async fn learned_node(origin: &origin::Producer, path: &str) -> NodeId {
	let mut announced = origin.consume().routes();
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
	.unwrap_or_else(|_| panic!("{path}: the origin never learned the namespace"));

	event
		.route
		.peer_node()
		.unwrap_or_else(|| panic!("{path}: a route learned from the peer looks local"))
}

fn hop(id: u64) -> NonZeroU64 {
	NonZeroU64::new(id).unwrap()
}

fn node(id: u64) -> NodeId {
	NodeId::new(id).unwrap()
}

/// Versions whose peers declare their node in different places: lite-06 in its
/// AnnounceOk, lite-07 in its SETUP, and moq-transport through the Cluster extension.
const DECLARING: [&str; 3] = ["moq-lite-06", "moq-lite-07-wip", "moq-transport-18"];

/// A route reads the id the dialer pinned for the session, never the node the edge
/// declares, and the same id on every version.
#[kio::test]
async fn peer_node_is_the_dialer_pinned_id_on_every_version() {
	for version in DECLARING {
		let version: Version = version.parse().unwrap();
		let dialer = produce_declaring(hop(1));
		let edge = produce_declaring(hop(2));
		let pins = Pins {
			dialer: Some(node(9)),
			..Pins::default()
		};
		let link = dial_pinned(version, &dialer, &edge, pins).await;
		// Both ends share one setup, so the dialer's declaration seen at the edge shows
		// the edge declares its own node 2 too: a declared id that won would read 2.
		assert_eq!(link.declared, Some(node(1)), "{version:?}: no node declared");
		assert_eq!(link.client.peer_node(), node(9), "{version:?}");

		let _room = edge.route("room", moq_net::origin::RouteOptions::default()).unwrap();
		assert_eq!(learned_node(&dialer, "room").await, node(9), "{version:?}");
	}
}

/// The accepting side reads the id it pinned on the handshake, never the hop the dialing
/// edge declares, and the same id on every version.
#[kio::test]
async fn peer_node_is_the_acceptor_pinned_id_on_every_version() {
	for version in DECLARING {
		let version: Version = version.parse().unwrap();
		let edge = produce_declaring(hop(2));
		let acceptor = produce_declaring(hop(1));
		let pins = Pins {
			edge: Some(node(9)),
			..Pins::default()
		};
		// The edge dials and declares node 2; the acceptor assigns it 9.
		let link = dial_pinned(version, &edge, &acceptor, pins).await;
		assert_eq!(link.declared, Some(node(2)), "{version:?}: no node declared");
		assert_eq!(link.server.peer_node(), node(9), "{version:?}");

		let _room = edge.route("room", moq_net::origin::RouteOptions::default()).unwrap();
		assert_eq!(learned_node(&acceptor, "room").await, node(9), "{version:?}");
	}
}

/// Without a pin, a route reads the random id its session assigned, which the session
/// reports too, so a caller matches the two directly.
#[kio::test]
async fn peer_node_matches_the_unpinned_session() {
	for version in DECLARING {
		let version: Version = version.parse().unwrap();
		let dialer = produce_declaring(hop(1));
		let edge = produce_declaring(hop(2));
		let link = dial(version, &dialer, &edge).await;
		assert_eq!(link.declared, Some(node(1)), "{version:?}: no node declared");
		// Each end declares its node, so a session reporting the peer's declared id in
		// place of the one it assigned shows here, whatever the routes then agree on.
		assert_ne!(
			link.client.peer_node(),
			node(2),
			"{version:?}: the dialer reports the declared node"
		);
		assert_ne!(
			link.server.peer_node(),
			node(1),
			"{version:?}: the edge reports the declared node"
		);

		let _from_edge = edge
			.route("from-edge", moq_net::origin::RouteOptions::default())
			.unwrap();
		let _from_dialer = dialer
			.route("from-dialer", moq_net::origin::RouteOptions::default())
			.unwrap();
		assert_eq!(
			learned_node(&dialer, "from-edge").await,
			link.client.peer_node(),
			"{version:?}"
		);
		assert_eq!(
			learned_node(&edge, "from-dialer").await,
			link.server.peer_node(),
			"{version:?}"
		);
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

	// An anonymous dial still needs a node, or its routes echo; `learned_node` fails
	// without one.
	let publisher_node = learned_node(&dialer, "room").await;
	assert_eq!(publisher_node, to_publisher.client.peer_node());

	// The other edge learns the namespace, attributed to a different node, so the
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
	let subscriber_node = subscriber_saw
		.route
		.peer_node()
		.expect("the forwarded route looks local");
	assert_eq!(subscriber_node, to_subscriber.server.peer_node());
	assert_ne!(subscriber_node, publisher_node, "each dial gets its own node");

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

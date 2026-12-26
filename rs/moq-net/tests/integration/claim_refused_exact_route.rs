#![cfg(feature = "async")]

//! A track a claim route refuses ends once the exact route wins its path.
//!
//! Node `B` claims `mesh/B` and announces `mesh/B/renew/.client` on an identity of its own.
//! A viewer that asks for the track before the announcement reaches it resolves through the
//! claim and subscribes naming the claim's identity, which `B` refuses `Unroutable` for that
//! path. The announcement then makes another identity win the path: the viewer's front must
//! not ask the claim again, and a relay between them must pass the refusal on, or the track
//! hangs.
//!
//! The exact route can also come from the subscriber's side: a claim that parks a request
//! until another node's route reaches it, then releases it, cannot route the request back to
//! where it came from, so its release is the refusal.

use crate::support;
use support::AppendNext;

use std::{cell::RefCell, rc::Rc, time::Duration};

use moq_net::{Version, origin, track};
use support::harness::{MockConnectOptions, MockPair, connect_mock};

fn produce_origin(hop: u64) -> origin::Producer {
	let mut config = origin::Config::new(std::num::NonZeroU64::new(hop).unwrap());
	config.proxy = true;
	let (producer, driver) = origin::Producer::new(config);
	support::harness::spawn(driver);
	producer
}

fn lite07() -> Version {
	"moq-lite-07".parse().unwrap()
}

const PATH: &str = "mesh/B/renew/.client";

/// One way across the link: long enough for a request to overtake an announcement.
const LATENCY: Duration = Duration::from_millis(100);

/// Have `to` pull everything `from` publishes.
async fn link(from: &origin::Producer, to: &origin::Producer) -> MockPair {
	let mut options = MockConnectOptions::new(lite07());
	options.server_publish = Some(from.consume());
	options.client_subscribe = Some(to.clone());
	options.latency = LATENCY;
	connect_mock(options).await
}

/// A mesh link: each side pulls what the other publishes, over one session.
async fn peer(a: &origin::Producer, b: &origin::Producer) -> MockPair {
	let a = a.clone().with_link(origin::Link::Peer);
	let b = b.clone().with_link(origin::Link::Peer);
	let mut options = MockConnectOptions::new(lite07());
	options.client_publish = Some(a.consume().with_hidden(true));
	options.client_subscribe = Some(a);
	options.server_publish = Some(b.consume().with_hidden(true));
	options.server_subscribe = Some(b);
	options.latency = LATENCY;
	connect_mock(options).await
}

/// Node `B`'s claim over `mesh/B`, which covers every path beneath it and answers none: each
/// request it gets is refused.
fn refusing_claim(node: &origin::Producer) -> Rc<origin::Claim> {
	let claim = Rc::new(node.claim("mesh/B", origin::RouteOptions::default()).unwrap());
	let handler = claim.clone();
	drop(kio::clock::sim::spawn(async move {
		while let Some(request) = handler.requested().await {
			drop(request);
		}
	}));
	claim
}

/// Node `B`'s claim over `mesh/B` with the default options, holding each request it gets
/// until the test drops them.
fn parking_claim(node: &origin::Producer) -> (origin::Claim, Rc<RefCell<Vec<origin::Request>>>) {
	let claim = node.claim("mesh/B", origin::RouteOptions::default()).unwrap();
	let parked = Rc::new(RefCell::new(Vec::new()));
	let requests = claim.clone();
	let held = parked.clone();
	drop(kio::clock::sim::spawn(async move {
		while let Some(request) = requests.requested().await {
			held.borrow_mut().push(request);
		}
	}));
	(claim, parked)
}

/// Announce the exact route on `node`, whose `video` track holds one frame.
fn announce(node: &origin::Producer) -> (origin::Route, track::Producer) {
	let route = node.route(PATH, origin::RouteOptions::hidden()).unwrap();
	let producer = route
		.broadcast()
		.create_track(
			"video",
			track::Info::default().with_timescale(moq_net::Timescale::MILLI),
		)
		.unwrap();
	let group = producer.append_next(b"x".to_vec()).unwrap();
	group.finish().unwrap();
	route.announce().unwrap();
	(route, producer)
}

/// Ask `viewer` for the track in the background.
fn read(viewer: &origin::Producer) -> kio::clock::sim::JoinHandle<Result<(), moq_net::Error>> {
	let viewer = viewer.consume();
	kio::clock::sim::spawn(async move {
		let broadcast = viewer.request(PATH, None).await?;
		let mut subscription = broadcast.track("video").unwrap().subscribe(None).await?;
		subscription.recv_group().await.map(|_| ())
	})
}

/// The track ends `Unroutable`, and a new request reads the winner's.
async fn assert_refused_then_winner(
	read: kio::clock::sim::JoinHandle<Result<(), moq_net::Error>>,
	viewer: &origin::Producer,
) {
	let ended = kio::clock::timeout(Duration::from_secs(10), read)
		.await
		.expect("the track hung")
		.expect("the read panicked")
		.expect_err("the claim's refusal stands");
	assert!(
		matches!(ended, moq_net::Error::Stream(moq_net::StreamError::Unroutable)),
		"{ended:?}"
	);

	// The requester resolves the winner anew, on a fresh front.
	let broadcast = viewer.consume().request(PATH, None).await.unwrap();
	let mut subscription = broadcast.track("video").unwrap().subscribe(None).await.unwrap();
	let mut group = subscription.recv_group().await.unwrap().expect("a group");
	let frame = group.read_frame().await.unwrap().expect("a frame");
	assert_eq!(&frame.payload[..], b"x");
}

/// The viewer's own front is refused, then learns of the exact route: it was stranded on the
/// claim, and asked it again.
#[kio::test]
async fn a_track_the_claim_refused_ends_once_the_exact_route_wins() {
	let viewer = produce_origin(1);
	let node = produce_origin(2);
	let _claim = refusing_claim(&node);
	let _link = link(&node, &viewer).await;
	kio::clock::sleep(LATENCY * 5).await;

	// The viewer asks first, and the node announces while the refusal is on its way, so the
	// announcement reaches the viewer only after the refusal did.
	let read = read(&viewer);
	kio::clock::sleep(LATENCY * 3 / 2).await;
	let _exact = announce(&node);
	assert_refused_then_winner(read, &viewer).await;
}

/// A relay between them learns of the exact route before the viewer's subscription arrives,
/// so its front for the claim's identity is refused with the winner known, and passes the
/// refusal on; the viewer learns of the exact route first and was left waiting on the relay.
#[kio::test]
async fn a_relay_passes_the_claims_refusal_on_once_the_exact_route_wins() {
	let viewer = produce_origin(1);
	let relay = produce_origin(2);
	let node = produce_origin(3);
	let _claim = refusing_claim(&node);
	let _links = [link(&node, &relay).await, link(&relay, &viewer).await];
	kio::clock::sleep(LATENCY * 5).await;

	let _exact = announce(&node);
	kio::clock::sleep(LATENCY / 2).await;
	let read = read(&viewer);
	assert_refused_then_winner(read, &viewer).await;
}

/// The claim one relay over a mesh link from the viewer's, and the exact route from a node on
/// the viewer's relay. The claim holds the subscription until that route reaches it, then
/// releases it: the relay's front for the claim's identity is refused, and the viewer's ends.
#[kio::test]
async fn a_claim_releasing_once_the_exact_route_reaches_it_ends_the_track() {
	let viewer = produce_origin(1);
	let relay = produce_origin(2);
	let node = produce_origin(3);
	let publisher = produce_origin(4);
	let (_claim, parked) = parking_claim(&node);
	let _links = [
		peer(&relay, &node).await,
		link(&relay, &viewer).await,
		link(&publisher, &relay).await,
	];
	kio::clock::sleep(LATENCY * 5).await;

	let read = read(&viewer);
	kio::clock::sleep(LATENCY * 10).await;
	assert_eq!(parked.borrow().len(), 1, "the subscription never reached the claim");
	let _exact = announce(&publisher);
	kio::clock::sleep(LATENCY * 10).await;
	parked.borrow_mut().clear();
	assert_refused_then_winner(read, &viewer).await;
}

/// A node uplinked to the viewer's relay, as a device is to its CDN: it sends the relay only
/// what it ingests and takes the relay's routes as an upstream's. A claim on a client of the
/// node parks the viewer's subscription; the exact route then wins the path at the viewer's
/// relay, so the node hears it only from the upstream it serves, which its split horizon and
/// upstream marking hide from that subscription. The claim's release must still end the
/// viewer's track.
#[kio::test]
async fn a_node_passes_the_refusal_on_when_only_its_upstream_holds_the_winner() {
	let viewer = produce_origin(1);
	let node = produce_origin(2);
	let client = produce_origin(3);
	let (_claim, parked) = parking_claim(&client);
	let mut options = MockConnectOptions::new(lite07());
	options.client_publish = Some(node.consume().local().with_hidden(true));
	options.client_subscribe = Some(node.clone().with_link(origin::Link::Upstream));
	options.server_publish = Some(viewer.consume().with_hidden(true));
	options.server_subscribe = Some(viewer.clone());
	options.latency = LATENCY;
	let _links = [link(&client, &node).await, connect_mock(options).await];
	kio::clock::sleep(LATENCY * 5).await;

	let read = read(&viewer);
	kio::clock::sleep(LATENCY * 10).await;
	assert_eq!(parked.borrow().len(), 1, "the subscription never reached the claim");
	let _exact = announce(&viewer);
	kio::clock::sleep(LATENCY * 10).await;
	parked.borrow_mut().clear();
	assert_refused_then_winner(read, &viewer).await;
}

over_a_link!(
	a_claim_releasing_once_the_exact_route_reaches_it_ends_the_track,
	a_node_passes_the_refusal_on_when_only_its_upstream_holds_the_winner,
	a_relay_passes_the_claims_refusal_on_once_the_exact_route_wins,
	a_track_the_claim_refused_ends_once_the_exact_route_wins,
);

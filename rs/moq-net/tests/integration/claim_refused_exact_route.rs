#![cfg(feature = "async")]

//! A track a claim route refuses by identity ends once the exact route wins its path.
//!
//! Node `B` claims `mesh/B` and announces `mesh/B/renew/.client` on its own identity. A
//! viewer on relay `R` that asks for the track before the announcement reaches `R` resolves
//! through the claim, whose identity `B` has no route for at that path, so `B` refuses the
//! track `Unroutable`. The announcement then makes another identity win the path: the
//! viewer's front must not ask the claim again, or the track hangs.

use crate::support;
use support::AppendNext;

use std::{rc::Rc, time::Duration};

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
	"moq-lite-07-wip".parse().unwrap()
}

/// One way across the link: long enough for a request to overtake an announcement.
const PATH: &str = "mesh/B/renew/.client";

const LATENCY: Duration = Duration::from_millis(100);

/// Have `to` pull everything `from` publishes.
async fn link(from: &origin::Producer, to: &origin::Producer) -> MockPair {
	let mut options = MockConnectOptions::new(lite07());
	options.server_publish = Some(from.consume());
	options.client_subscribe = Some(to.clone());
	options.latency = LATENCY;
	connect_mock(options).await
}

#[kio::test]
async fn a_track_the_claim_refused_ends_once_the_exact_route_wins() {
	let relay = produce_origin(1);
	let node = produce_origin(2);
	let claim = Rc::new(
		node.claim(
			"mesh/B",
			origin::RouteOptions::default().with_identity(moq_net::Identity::random(), 0),
		)
		.unwrap(),
	);
	// The claim covers every path beneath it and answers none: each request it gets is refused.
	let handler = claim.clone();
	drop(kio::clock::sim::spawn(async move {
		while let Some(request) = handler.requested().await {
			drop(request);
		}
	}));
	let _link = link(&node, &relay).await;
	kio::clock::sleep(LATENCY * 5).await;

	// The viewer asks first, through the claim, which refuses. The node announces the exact route
	// while the refusal is on its way, so it reaches the relay only after the refusal did.
	let viewer = relay.consume();
	let read = kio::clock::sim::spawn(async move {
		let broadcast = viewer.request(PATH, None).await?;
		let mut subscription = broadcast.track("video").unwrap().subscribe(None).await?;
		subscription.recv_group().await.map(|_| ())
	});
	kio::clock::sleep(LATENCY * 3 / 2).await;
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

	let ended = kio::clock::timeout(Duration::from_secs(10), read)
		.await
		.expect("the track hung")
		.expect("the read panicked")
		.expect_err("the claim's refusal stands");
	assert!(
		matches!(
			ended,
			moq_net::Error::Unroutable | moq_net::Error::Stream(moq_net::StreamError::Unroutable)
		),
		"{ended:?}"
	);

	// The requester resolves the winner anew, on a fresh front.
	let broadcast = relay.consume().request(PATH, None).await.unwrap();
	let mut subscription = broadcast.track("video").unwrap().subscribe(None).await.unwrap();
	let mut group = subscription.recv_group().await.unwrap().expect("a group");
	let frame = group.read_frame().await.unwrap().expect("a frame");
	assert_eq!(&frame.payload[..], b"x");
}

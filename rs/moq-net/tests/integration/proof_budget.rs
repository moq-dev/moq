#![cfg(feature = "async")]

//! A relay ends the lite-07 subscription whose proof its cache can no longer hold, and a fresh
//! one resumes the track on the same route: its readers miss nothing.

use std::collections::BTreeSet;
use std::time::Duration;

use moq_net::frame::Frame;
use moq_net::track::{Range, Start, Subscription};
use moq_net::{Timestamp, Version, cache, origin, stats, track};

use crate::route_change::{produce_origin, settle, timed};
use crate::support::harness::{MockConnectOptions, connect_mock, spawn};

/// Too small to prove a track of [`GROUPS`] with a gap below each.
const CAPACITY: u64 = 64 << 10;

/// Every group from the oldest, however late.
fn everything() -> Subscription {
	Subscription::default().with_ranges([Range::from(Start::Oldest)])
}

/// Every group arriving within a while, and how the track ended if it did.
async fn read(reader: &mut track::Subscriber, seen: &mut BTreeSet<u64>) -> Option<moq_net::Error> {
	loop {
		match kio::clock::timeout(Duration::from_millis(100), reader.recv_group()).await {
			Ok(Ok(group)) => {
				let group = group.expect("still live");
				assert!(seen.insert(group.start), "group {} was delivered twice", group.start);
			}
			Ok(Err(err)) => return Some(err),
			Err(_) => return None,
		}
	}
}

/// A publisher and a relay on the one route there is, reading through a relay whose pool holds
/// `capacity` bytes.
struct Fixture {
	registry: stats::Registry,
	pool: cache::Pool,
	live: moq_net::broadcast::Consumer,
	sparse: track::Requests,
	quiet: track::Requests,
	_keep: Box<dyn std::any::Any>,
}

impl Fixture {
	async fn new(capacity: u64) -> Self {
		let version: Version = "moq-lite-07".parse().unwrap();
		let publisher = produce_origin(1);
		let pool = cache::Pool::new(cache::Config::default().with_capacity(capacity));
		let mut config = origin::Config::new(std::num::NonZeroU64::new(2).unwrap());
		config.proxy = true;
		config.pool = pool.clone();
		let (relay, driver) = origin::Producer::new(config);
		spawn(driver);

		let registry = stats::Registry::new(Default::default());
		let mut options = MockConnectOptions::new(version);
		options.server_publish = Some(publisher.consume().with_hidden(true));
		options.client_subscribe = Some(relay.clone());
		options.server_stats = registry
			.tier(stats::Tier::default())
			.session(stats::SessionInfo::new(moq_net::Path::from_static("")));
		let link = connect_mock(options).await;

		let route = publisher.route("live", origin::RouteOptions::hidden()).unwrap();
		let sparse = route.broadcast().create_track("sparse", timed()).unwrap();
		let quiet = route.broadcast().create_track("quiet", timed()).unwrap();
		route.announce().unwrap();
		settle().await;

		let live = relay
			.consume()
			.follow("live", None)
			.unwrap()
			.available()
			.await
			.unwrap()
			.unwrap();
		Self {
			registry,
			pool,
			live,
			// Held, so the publisher may still create what lies between and says nothing of it.
			sparse: sparse.requests(),
			quiet: quiet.requests(),
			_keep: Box::new((publisher, relay, link, route, sparse, quiet)),
		}
	}

	async fn subscribe(&self, track: &str) -> track::Subscriber {
		self.live.track(track).unwrap().subscribe(everything()).await.unwrap()
	}

	/// The subscriptions the relay ever opened upstream.
	fn subscriptions(&self) -> u64 {
		let mut report = stats::Report::default();
		self.registry.report(&mut report, crate::support::harness::now());
		report.traffic[0].publisher.subscriptions_started
	}
}

fn write(writer: &track::Requests, key: u64) {
	let frame = Frame::new(Timestamp::from_millis(key).unwrap(), b"x".as_slice());
	writer.create_group(frame).unwrap().finish_at(key + 1).unwrap();
}

const GROUPS: u64 = 600;

/// The relay ends the subscription fragmenting its proof, whose reader resumes on the same route
/// once a fresh one can prove the track. The other track's subscription is left alone.
#[kio::test]
async fn an_ended_subscription_resumes_on_the_same_route() {
	let fixture = Fixture::new(16 * CAPACITY).await;
	let mut sparse = fixture.subscribe("sparse").await;
	let mut quiet = fixture.subscribe("quiet").await;
	let (mut sparse_seen, mut quiet_seen) = (BTreeSet::new(), BTreeSet::new());

	for key in 0..4 {
		write(&fixture.quiet, 2 * key);
	}
	for key in 0..GROUPS {
		write(&fixture.sparse, 2 * key);
	}
	assert!(read(&mut sparse, &mut sparse_seen).await.is_none());
	assert_eq!(fixture.subscriptions(), 2, "an ample pool holds the proof");
	assert!(fixture.pool.pinned() > CAPACITY);

	// Memory pressure dips the capacity just as the publisher creates what lay between.
	fixture.pool.resize(CAPACITY);
	fixture.pool.resize(16 * CAPACITY);
	for key in 0..GROUPS {
		write(&fixture.sparse, 2 * key + 1);
	}
	assert_eq!(
		read(&mut sparse, &mut sparse_seen).await.map(|err| err.to_string()),
		None
	);
	assert_eq!(read(&mut quiet, &mut quiet_seen).await.map(|err| err.to_string()), None);

	assert_eq!(sparse_seen, (0..2 * GROUPS).collect());
	assert_eq!(quiet_seen, (0..4).map(|key| 2 * key).collect());
	assert_eq!(fixture.subscriptions(), 3, "one end, one resume");
	assert!(fixture.pool.pinned() < CAPACITY / 8, "the proof is let go");
}

/// Gaps that never close leave a fresh subscription no better off. One that proved nothing new ends
/// the track, retryably, rather than asking the route again and again; a later reader asks anew.
#[kio::test]
async fn a_proof_that_never_fits_ends_the_track_instead_of_looping() {
	let fixture = Fixture::new(CAPACITY).await;
	let mut sparse = fixture.subscribe("sparse").await;
	let mut quiet = fixture.subscribe("quiet").await;
	let (mut sparse_seen, mut quiet_seen) = (BTreeSet::new(), BTreeSet::new());

	for key in 0..4 {
		write(&fixture.quiet, 2 * key);
	}
	for key in 0..GROUPS {
		write(&fixture.sparse, 2 * key);
	}
	let err = read(&mut sparse, &mut sparse_seen).await.expect("the proof never fits");
	assert!(
		matches!(err, moq_net::Error::Stream(moq_net::StreamError::Cancel)),
		"{err}"
	);
	drop(sparse);
	assert_eq!(fixture.subscriptions(), 3, "one end, one resume");
	settle().await;
	assert_eq!(fixture.subscriptions(), 3, "nothing asks again on its own");
	assert!(fixture.pool.pinned() < CAPACITY / 8, "the proof is let go");

	assert!(read(&mut quiet, &mut quiet_seen).await.is_none());
	assert_eq!(quiet_seen, (0..4).map(|key| 2 * key).collect());

	for key in 0..GROUPS {
		write(&fixture.sparse, 2 * key + 1);
	}
	let mut sparse = fixture.subscribe("sparse").await;
	sparse_seen.clear();
	assert!(read(&mut sparse, &mut sparse_seen).await.is_none());
	assert_eq!(sparse_seen, (0..2 * GROUPS).collect());
	assert_eq!(fixture.subscriptions(), 4);
}

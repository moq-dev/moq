#![cfg(feature = "async")]

//! A subscriber's announce consumers sync once the session has delivered its
//! peer's initial announcements: exactly on versions that mark the boundary, and
//! on the answer, as a best effort, on the rest.

use std::collections::BTreeSet;
use std::task::Poll;
use std::time::Duration;

use moq_net::{Version, origin};

use crate::support;
use support::harness::{MockConnectOptions, connect_mock};

/// Long enough, in virtual time, for anything in flight to reach the far side, past
/// the time a claim no route reaches is shown unavailable.
const SETTLE: Duration = Duration::from_secs(2);

fn produce_origin(hop: u64) -> origin::Producer {
	let mut config = origin::Config::new(std::num::NonZeroU64::new(hop).unwrap());
	config.proxy = true;
	let (producer, driver) = origin::Producer::new(config);
	support::harness::spawn(driver);
	producer
}

/// Read events until the consumer syncs, returning the prefixes then announced.
/// Sync is checked whenever no event is ready, so a consumer that syncs early is
/// caught at that moment rather than at the next event.
async fn read_until_synced(announced: &mut origin::Routes) -> BTreeSet<String> {
	let mut seen = BTreeSet::new();
	let read = kio::wait(|waiter| {
		loop {
			let event = match announced.poll_next(waiter) {
				Poll::Ready(event) => event.expect("the cursor stays open"),
				Poll::Pending => return announced.poll_synced(waiter),
			};
			match event {
				origin::RouteEvent {
					kind: origin::RouteKind::Start | origin::RouteKind::Restart,
					announce,
					..
				} => {
					seen.insert(announce.prefix.to_string());
				}
				origin::RouteEvent {
					kind: origin::RouteKind::End | origin::RouteKind::Offline,
					announce,
					..
				} => {
					seen.remove(announce.prefix.as_str());
				}
				origin::RouteEvent {
					kind: origin::RouteKind::Update,
					..
				} => {}
				other => panic!("unexpected route event {other:?}"),
			}
		}
	});
	kio::clock::timeout(SETTLE, read).await.expect("synced in time");
	seen
}

/// Connect a subscriber to a publisher holding two broadcasts, and return what its
/// origin's consumer had read when it synced.
async fn synced(version: &str) -> BTreeSet<String> {
	let publisher = produce_origin(1);
	let a = publisher.route("a", moq_net::origin::RouteOptions::hidden()).unwrap();
	a.announce().unwrap();
	let b = publisher.route("b", moq_net::origin::RouteOptions::hidden()).unwrap();
	b.announce().unwrap();

	let subscriber = produce_origin(2);
	let mut options = MockConnectOptions::new(version.parse::<Version>().unwrap());
	options.server_publish = Some(publisher.consume());
	options.client_subscribe = Some(subscriber.clone());
	let _pair = connect_mock(options).await;

	let mut announced = subscriber.consume().routes();
	read_until_synced(&mut announced).await
}

fn both() -> BTreeSet<String> {
	["a", "b"].into_iter().map(String::from).collect()
}

/// Every version that marks the boundary syncs with the whole initial set.
#[kio::test]
async fn an_exact_boundary_catches_up_with_the_initial_set() {
	for version in [
		"moq-lite-05",
		"moq-lite-06",
		"moq-lite-07",
		"moq-transport-18",
		"moq-transport-22",
	] {
		assert_eq!(synced(version).await, both(), "{version}");
	}
}

/// Versions without a boundary still sync, so nothing waiting on it hangs.
#[kio::test]
async fn a_best_effort_boundary_still_catches_up() {
	for version in ["moq-lite-03", "moq-lite-04"] {
		synced(version).await;
	}
}

/// A second session into the same origin, as a reconnect makes, syncs too: the
/// consumer waits on every current session.
#[kio::test]
async fn a_second_session_catches_up() {
	let publisher = produce_origin(1);
	let a = publisher.route("a", moq_net::origin::RouteOptions::hidden()).unwrap();
	a.announce().unwrap();

	let subscriber = produce_origin(2);
	let connect = || {
		let mut options = MockConnectOptions::new("moq-lite-07".parse::<Version>().unwrap());
		options.server_publish = Some(publisher.consume());
		options.client_subscribe = Some(subscriber.clone());
		connect_mock(options)
	};
	let first = connect().await;
	let mut announced = subscriber.consume().routes();
	assert_eq!(
		read_until_synced(&mut announced).await,
		["a"].into_iter().map(String::from).collect()
	);

	let second = connect().await;
	drop(first);
	kio::clock::sleep(SETTLE).await;
	read_until_synced(&mut announced).await;
	drop(second);
}

/// A cut session's claim is shown unavailable, then let go. A session redialed after
/// that tells the claim again, and the consumer stays unsynced until it is in: synced
/// still means every route the peer announced is shown.
#[kio::test]
async fn a_redial_syncs_once_its_claims_are_in() {
	let publisher = produce_origin(1);
	let a = publisher.route("a", moq_net::origin::RouteOptions::hidden()).unwrap();
	a.announce().unwrap();

	let subscriber = produce_origin(2);
	let connect = || {
		let mut options = MockConnectOptions::new("moq-lite-07".parse::<Version>().unwrap());
		options.server_publish = Some(publisher.consume());
		options.client_subscribe = Some(subscriber.clone());
		connect_mock(options)
	};
	let first = connect().await;
	let mut announced = subscriber.consume().routes();
	assert_eq!(
		read_until_synced(&mut announced).await,
		BTreeSet::from(["a".to_string()])
	);

	first.client.abort(moq_net::Error::Stream(moq_net::StreamError::Cancel));
	first.server.abort(moq_net::Error::Stream(moq_net::StreamError::Cancel));
	let gone = kio::clock::timeout(SETTLE, async {
		loop {
			let event = announced.next().await.expect("the cursor stays open");
			match event.kind {
				origin::RouteKind::Update => assert!(!event.announce.route.available(), "{event:?}"),
				_ => break event,
			}
		}
	})
	.await
	.expect("let go in time");
	assert_eq!(gone.kind, origin::RouteKind::Offline);

	let _second = connect().await;
	assert_eq!(
		read_until_synced(&mut announced).await,
		BTreeSet::from(["a".to_string()])
	);
}

/// A cold relay's empty set is complete before an upstream joins it.
#[kio::test]
async fn a_cold_relay_syncs_then_forwards_upstream_routes_as_live() {
	let relay = produce_origin(2);
	let subscriber = produce_origin(3);
	let version: Version = "moq-lite-07".parse().unwrap();
	let mut downstream = MockConnectOptions::new(version);
	downstream.server_publish = Some(relay.consume());
	downstream.client_subscribe = Some(subscriber.clone());
	let _downstream = connect_mock(downstream).await;
	let mut announced = subscriber.consume().routes();
	kio::wait(|waiter| announced.poll_synced(waiter)).await;
	assert!(announced.try_next().is_none());

	let upstream = produce_origin(1);
	let broadcast = upstream
		.route("room/cam", moq_net::origin::RouteOptions::hidden())
		.unwrap();
	broadcast.announce().unwrap();
	let mut options = MockConnectOptions::new(version);
	options.server_publish = Some(upstream.consume());
	options.client_subscribe = Some(relay.clone());
	let _upstream = connect_mock(options).await;
	let event = announced.next().await.unwrap();
	assert!(
		matches!(event, origin::RouteEvent { kind: origin::RouteKind::Start, announce: route, .. } if route.prefix.as_str() == "room/cam")
	);
	assert!(announced.poll_synced(&kio::Waiter::noop()).is_ready());
}

over_a_link!(
	a_cold_relay_syncs_then_forwards_upstream_routes_as_live,
	a_redial_syncs_once_its_claims_are_in,
	a_second_session_catches_up,
	an_exact_boundary_catches_up_with_the_initial_set,
);

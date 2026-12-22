#![cfg(feature = "async")]

//! A request made while a session covering its path still delivers its initial announcements
//! waits for them, so this origin's own claims and broadcasts rank against the routes the peer
//! is about to report rather than answer first.

use crate::support;
use support::AppendNext;

use std::{cell::Cell, rc::Rc, task::Poll, time::Duration};

use moq_net::{Error, Version, origin, track};
use support::harness::{MockConnectOptions, MockPair, connect_mock};

/// One-way delay on the link, so a peer's initial set lands a round trip after the ask.
const LATENCY: Duration = Duration::from_millis(50);

fn produce_origin(hop: u64) -> origin::Producer {
	let mut config = origin::Config::new(std::num::NonZeroU64::new(hop).unwrap());
	config.proxy = true;
	let (producer, driver) = origin::Producer::new(config);
	support::harness::spawn(driver);
	producer
}

/// Have `to` pull what `from` publishes, asking only about what `to`'s readers watch, or about
/// everything when `discovers_all`.
async fn link(version: &str, from: &origin::Producer, to: &origin::Producer, discovers_all: bool) -> MockPair {
	let mut options = MockConnectOptions::new(version.parse::<Version>().unwrap());
	options.server_publish = Some(from.consume());
	options.client_subscribe = Some(to.clone());
	options.client_discovers_all = discovers_all;
	options.latency = LATENCY;
	connect_mock(options).await
}

/// A `video` track on `broadcast` whose one frame is `payload`.
fn video(broadcast: &moq_net::broadcast::Producer, payload: &str) -> track::Producer {
	let track = broadcast
		.create_track(
			"video",
			track::Info::default().with_timescale(moq_net::Timescale::MILLI),
		)
		.unwrap();
	track
		.append_next(payload.as_bytes().to_vec())
		.unwrap()
		.finish()
		.unwrap();
	track
}

/// Claim `prefix` on `origin` at `cost`, serving each request a broadcast whose `video` track
/// names `name`, or refusing it when `full`. Counts the requests its handler hears.
fn claim(origin: &origin::Producer, prefix: &str, cost: u64, name: &'static str, full: bool) -> Rc<Cell<usize>> {
	let claim = origin
		.claim(prefix, origin::RouteOptions::default().with_cost(cost))
		.unwrap();
	let heard = Rc::new(Cell::new(0));
	let counted = heard.clone();
	drop(kio::clock::sim::spawn(async move {
		let mut served = Vec::new();
		while let Some(request) = claim.requested().await {
			counted.set(counted.get() + 1);
			if full {
				request.reject(Error::Stream(moq_net::StreamError::Unroutable));
				continue;
			}
			let broadcast = moq_net::broadcast::Info::new().produce();
			let track = video(&broadcast, name);
			request.serve(&broadcast);
			served.push((broadcast, track));
		}
	}));
	heard
}

/// The first frame of `video` at `path` through `origin`.
async fn first(origin: &origin::Producer, path: &str) -> Result<String, Error> {
	let broadcast = origin.consume().request(path, None).await?;
	let mut subscription = broadcast.track("video")?.subscribe(None).await?;
	let mut group = kio::clock::timeout(Duration::from_secs(10), subscription.recv_group())
		.await
		.expect("subscription hung")?
		.expect("the track ended before a group");
	let frame = group.read_frame().await?.expect("a frame");
	Ok(String::from_utf8(frame.payload.to_vec()).unwrap())
}

/// On versions carrying route cost (lite-06 onward), both hosts claim `pipe/u`: `near` at a high
/// cost, refusing or accepting, and `far` cheaply. A request as the session comes up resolves
/// through `far`, and `near`'s handler never hears it, whether the session already asks about
/// everything or only about what the request watches.
#[kio::test]
async fn a_request_ranks_a_costly_local_claim_against_a_syncing_peer() {
	for version in ["moq-lite-06", "moq-lite-07", "moq-lite-08-wip"] {
		for discovers_all in [false, true] {
			for full in [true, false] {
				let far = produce_origin(10);
				let near = produce_origin(1);
				let _cheap = claim(&far, "pipe/u", 0, "far", false);
				let costly = claim(&near, "pipe/u", 1000, "near", full);
				let _link = link(version, &far, &near, discovers_all).await;

				let answer = kio::clock::timeout(Duration::from_secs(5), first(&near, "pipe/u/job"))
					.await
					.expect("the request hung");
				let context = format!("{version}, discovers_all: {discovers_all}, full: {full}");
				assert_eq!(answer.expect(&context), "far", "{context}");
				assert_eq!(costly.get(), 0, "the costly local claim was asked ({context})");
			}
		}
	}
}

/// When `routes` has read everything its sources announced before they synced.
async fn synced(routes: &mut origin::Routes) -> kio::clock::Instant {
	kio::wait(|waiter| {
		while let Poll::Ready(Some(_)) = routes.poll_next(waiter) {}
		routes.poll_synced(waiter)
	})
	.await;
	kio::clock::Instant::now()
}

/// A broadcast published on `near` itself waits out a fresh session's initial set too: it
/// resolves the moment the session syncs (at once on versions without a sync boundary, else a
/// round trip or so after the ask), and at once after.
#[kio::test]
async fn a_local_broadcast_waits_for_covering_announcements() {
	for version in [
		"moq-lite-03",
		"moq-lite-04",
		"moq-lite-05",
		"moq-lite-06",
		"moq-lite-07",
		"moq-lite-08-wip",
		"moq-transport-18",
		"moq-transport-23",
	] {
		let far = produce_origin(10);
		let near = produce_origin(1);
		let route = near.route("live", origin::RouteOptions::hidden()).unwrap();
		let _track = video(route.broadcast(), "near");
		route.announce().unwrap();
		let _link = link(version, &far, &near, false).await;

		let request = near.consume().request("live", None);
		// Covers what the request does, so it shares the session's ask rather than add one.
		let mut routes = near
			.consume()
			.scope("live", &moq_net::Prefixes::all())
			.unwrap()
			.covering()
			.routes();
		let resolved = async {
			let broadcast = request.await.expect(version);
			(broadcast, kio::clock::Instant::now())
		};
		let ((broadcast, resolved), synced) = kio::clock::timeout(Duration::from_secs(5), async {
			futures::join!(resolved, synced(&mut routes))
		})
		.await
		.expect("the request hung");
		assert_eq!(broadcast.info().identity, Some(route.identity()), "{version}");
		assert_eq!(resolved, synced, "{version}: resolved apart from the session's sync");

		// Synced now: the next request resolves without waiting on the link.
		let start = kio::clock::Instant::now();
		kio::clock::timeout(Duration::from_secs(5), near.consume().request("live", None))
			.await
			.expect("the request hung")
			.expect(version);
		assert_eq!(kio::clock::Instant::now(), start, "{version}");
	}
}

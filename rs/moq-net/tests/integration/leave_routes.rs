#![cfg(feature = "async")]

//! Leaving a lite-07 session with this side's own GOAWAY demotes that session's routes here
//! alone: the peer is healthy, so the mesh is told nothing.
//!
//! Relay `S` peers with publisher `P` over a cheap session, and with `W`, which counts what
//! `S` sends it. `S` leaves the cheap session, by `Session::goaway` or `Reconnect::handover`,
//! and a dearer successor to `P` comes up. `S`'s readers move to the successor, which ranks
//! as usual rather than as draining, and `W` hears no DRAIN.

use crate::{mesh_withdraw::produce_origin, support};

use std::time::Duration;

use moq_net::{
	Path, Version,
	goaway::Goaway,
	origin,
	reconnect::{self, Action, Reconnect},
	stats,
};
use support::harness::{MockConnectOptions, MockPair, connect_mock, now};
use url::Url;

/// Only a route that never moves reaches it.
const TIMEOUT: Duration = Duration::from_secs(10);

/// What a successor costs over the old session's link.
const DEARER: u64 = 5;

/// How `S` leaves its cheap session to `P`.
#[derive(Clone, Copy, Debug)]
enum Leave {
	/// `Session::goaway`.
	Goaway,
	/// [`Reconnect::handover`].
	Handover,
}

#[derive(Clone, Debug, thiserror::Error)]
enum Failed {
	#[error(transparent)]
	Net(#[from] moq_net::Error),
	#[error(transparent)]
	Policy(#[from] reconnect::Failure),
}

/// Peer `client` with `server` as moq-relay's cluster does, the client pricing the link at
/// `cost`, counting the server's side under `stats`.
async fn peer(
	client: &origin::Producer,
	server: &origin::Producer,
	cost: Option<u64>,
	stats: stats::Session,
) -> MockPair {
	let client = client.clone().with_link(origin::Link::Peer);
	let server = server.clone().with_link(origin::Link::Peer);
	let mut options = MockConnectOptions::new("moq-lite-07".parse::<Version>().unwrap());
	options.client_publish = Some(client.consume().with_hidden(true));
	options.client_subscribe = Some(client);
	options.server_publish = Some(server.consume().with_hidden(true));
	options.server_subscribe = Some(server);
	options.cost = cost;
	options.server_stats = stats;
	connect_mock(options).await
}

/// The next action of `machine` that is not a wait, sleeping on the simulated clock meanwhile.
async fn next(machine: &mut Reconnect<Url, Failed>) -> Action<Url, Failed> {
	let mut sleep: Option<kio::clock::Sleep> = None;
	kio::wait(|waiter| {
		loop {
			match machine.poll(now(), waiter) {
				Action::Wait(Some(at)) => {
					let timer = sleep.get_or_insert_with(|| kio::clock::sleep_until(at));
					if timer.deadline() != at {
						timer.reset(at);
					}
					if waiter.poll_future(std::pin::Pin::new(timer)).is_pending() {
						return std::task::Poll::Pending;
					}
				}
				Action::Wait(None) => return std::task::Poll::Pending,
				action => return std::task::Poll::Ready(action),
			}
		}
	})
	.await
}

/// The route `origin` holds at `room` now.
async fn current(origin: &origin::Producer) -> origin::RouteInfo {
	let mut routes = origin.consume().routes();
	loop {
		let event = routes.next().await.expect("origin open");
		if event.announce.prefix.as_str() == "room" {
			return event.announce.route;
		}
	}
}

/// The next route `routes` delivers at `room` that `ready` accepts.
async fn route_at(routes: &mut origin::Routes, ready: impl Fn(&origin::RouteInfo) -> bool) -> origin::RouteInfo {
	loop {
		let event = routes.next().await.expect("origin open");
		let live = matches!(
			event.kind,
			origin::RouteKind::Start | origin::RouteKind::Update | origin::RouteKind::Restart
		);
		if live && event.announce.prefix.as_str() == "room" && ready(&event.announce.route) {
			return event.announce.route;
		}
	}
}

/// Every DRAIN `W` heard from `S`.
fn drains(registry: &stats::Registry) -> u64 {
	let mut report = stats::Report::default();
	registry.report(&mut report, moq_net::clock::Instant::now());
	let entry = (report.sessions.iter())
		.find(|entry| entry.label.as_str() == "s")
		.expect("a row for S");
	entry.presence.routes.received.drain
}

async fn leaving_demotes_only_the_session(leave: Leave) {
	let registry = stats::Registry::new(stats::Config::new());
	let tier = registry.tier(stats::Tier::default());
	let [p, s, w] = [1, 2, 3].map(produce_origin);
	let _s_w = peer(
		&s,
		&w,
		None,
		tier.session(stats::SessionInfo::new(Path::from_static("s"))),
	)
	.await;
	let broadcast = p.route("room", origin::RouteOptions::hidden()).unwrap();
	broadcast.announce().unwrap();
	let mut routes = s.consume().routes();

	let mut machine: Reconnect<Url, Failed> = Reconnect::new(
		reconnect::Config::default(),
		vec!["https://p:1/".parse().unwrap()],
		now(),
	)
	.unwrap();
	assert!(matches!(next(&mut machine).await, Action::Dial(_)));
	let old = peer(&s, &p, None, Default::default()).await;
	machine.connected(now(), old.client.clone());
	assert!(matches!(next(&mut machine).await, Action::Established(_)));
	let cheap = kio::clock::timeout(TIMEOUT, route_at(&mut routes, |route| !route.draining()))
		.await
		.expect("S learns the room over the old session")
		.cost();

	match leave {
		Leave::Goaway => old.client.goaway(Goaway::new()).expect("send goaway"),
		Leave::Handover => {
			// Past the healthy bar, so the handover starts at once.
			kio::clock::sleep(Duration::from_secs(2)).await;
			machine.handover(now());
			assert!(matches!(next(&mut machine).await, Action::Migrating));
			assert!(matches!(next(&mut machine).await, Action::Dial(_)));
		}
	}
	// Our own GOAWAY demotes the old session's routes here, though nothing replaces them yet.
	kio::clock::timeout(TIMEOUT, route_at(&mut routes, |route| route.draining()))
		.await
		.expect("the old session's routes rank as draining");

	let successor = peer(&s, &p, Some(DEARER), Default::default()).await;
	if let Leave::Handover = leave {
		machine.connected(now(), successor.client.clone());
		assert!(matches!(next(&mut machine).await, Action::Established(_)));
	}
	// The reader moves to the dearer successor, whose routes to the healthy `P` rank as usual.
	let moved = kio::clock::timeout(TIMEOUT, route_at(&mut routes, |route| !route.draining()))
		.await
		.expect("the reader moves to a successor ranked as usual");
	assert!(moved.cost() > cheap, "{:?} over {cheap:?}", moved.cost());

	kio::clock::sleep(Duration::from_secs(1)).await;
	assert_eq!(drains(&registry), 0, "S named the healthy P draining");
	assert!(!current(&w).await.draining(), "W ranks the room as draining");
	drop((old, successor, machine));
}

#[kio::test]
async fn our_goaway_demotes_only_its_session() {
	leaving_demotes_only_the_session(Leave::Goaway).await;
}

#[kio::test]
async fn a_handover_demotes_only_its_session() {
	leaving_demotes_only_the_session(Leave::Handover).await;
}

#![cfg(feature = "async")]

//! Leaving a lite-07 session with this side's own GOAWAY demotes that session's routes here
//! alone: the peer is healthy, so the mesh is told nothing.
//!
//! Relay `S` peers with publisher `P` over a cheap session, and with `W`, which counts what
//! `S` sends it. `S` leaves the cheap session, by `Session::goaway` or for the transport it prefers,
//! and a dearer successor to `P` comes up. `S`'s readers move to the successor, which ranks
//! as usual rather than as draining, and `W` hears no DRAIN. Leaving for the preferred transport
//! says nothing of `S` either: `P`'s readers of what `S` publishes move the same way, and `P`'s
//! neighbour hears no DRAIN. `Session::goaway` does, since a relay sends it to shut down.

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
	/// The session runs on a fallback, and a probe reaches the preferred transport.
	Fallback,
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

/// The route `origin` holds at `prefix` now.
async fn current(origin: &origin::Producer, prefix: &str) -> origin::RouteInfo {
	let mut routes = origin.consume().routes();
	loop {
		let event = routes.next().await.expect("origin open");
		if event.announce.prefix.as_str() == prefix {
			return event.announce.route;
		}
	}
}

/// The next route `routes` delivers at `prefix` that `ready` accepts.
async fn route_at(
	routes: &mut origin::Routes,
	prefix: &str,
	ready: impl Fn(&origin::RouteInfo) -> bool,
) -> origin::RouteInfo {
	loop {
		let event = routes.next().await.expect("origin open");
		let live = matches!(
			event.kind,
			origin::RouteKind::Start | origin::RouteKind::Update | origin::RouteKind::Restart
		);
		if live && event.announce.prefix.as_str() == prefix && ready(&event.announce.route) {
			return event.announce.route;
		}
	}
}

/// Every DRAIN a neighbour heard from the relay it labels `from`.
fn drains(registry: &stats::Registry, from: &str) -> u64 {
	let mut report = stats::Report::default();
	registry.report(&mut report, moq_net::clock::Instant::now());
	let entry = (report.sessions.iter())
		.find(|entry| entry.label.as_str() == from)
		.expect("a row for the relay");
	entry.presence.routes.received.drain
}

async fn leaving_demotes_only_the_session(leave: Leave) {
	let registry = stats::Registry::new(stats::Config::new());
	let tier = registry.tier(stats::Tier::default());
	let [p, s, w, x] = [1, 2, 3, 4].map(produce_origin);
	let _p_x = peer(
		&p,
		&x,
		None,
		tier.session(stats::SessionInfo::new(Path::from_static("p"))),
	)
	.await;
	let den = s.route("den", origin::RouteOptions::hidden()).unwrap();
	den.announce().unwrap();
	let mut dens = p.consume().routes();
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
	let cheap = kio::clock::timeout(TIMEOUT, route_at(&mut routes, "room", |route| !route.draining()))
		.await
		.expect("S learns the room over the old session")
		.cost();

	kio::clock::timeout(TIMEOUT, route_at(&mut dens, "den", |route| !route.draining()))
		.await
		.expect("P learns the den over the old session");

	match leave {
		Leave::Goaway => old.client.goaway(Goaway::new()).expect("send goaway"),
		Leave::Fallback => {
			machine.fallback(now());
			assert!(matches!(next(&mut machine).await, Action::Probe(_)));
			assert!(machine.probed(now(), Ok(())));
			assert!(matches!(next(&mut machine).await, Action::Migrating));
		}
	}
	// Our own GOAWAY demotes the old session's routes here, though nothing replaces them yet.
	kio::clock::timeout(TIMEOUT, route_at(&mut routes, "room", |route| route.draining()))
		.await
		.expect("the old session's routes rank as draining");
	kio::clock::timeout(TIMEOUT, route_at(&mut dens, "den", |route| route.draining()))
		.await
		.expect("the old session's routes rank as draining at the peer");

	let successor = peer(&s, &p, Some(DEARER), Default::default()).await;
	if let Leave::Fallback = leave {
		machine.connected(now(), successor.client.clone());
		assert!(matches!(next(&mut machine).await, Action::Established(_)));
	}
	// The reader moves to the dearer successor, whose routes to the healthy `P` rank as usual.
	let moved = kio::clock::timeout(TIMEOUT, route_at(&mut routes, "room", |route| !route.draining()))
		.await
		.expect("the reader moves to a successor ranked as usual");
	assert!(moved.cost() > cheap, "{:?} over {cheap:?}", moved.cost());

	kio::clock::sleep(Duration::from_secs(1)).await;
	assert_eq!(drains(&registry, "s"), 0, "S named the healthy P draining");
	assert!(!current(&w, "room").await.draining(), "W ranks the room as draining");
	if let Leave::Fallback = leave {
		kio::clock::timeout(TIMEOUT, route_at(&mut dens, "den", |route| !route.draining()))
			.await
			.expect("P's reader moves to a successor ranked as usual");
		assert_eq!(drains(&registry, "p"), 0, "P named the healthy S draining");
		assert!(
			!current(&x, "den").await.draining(),
			"P's neighbour ranks the den as draining"
		);
	}
	drop((old, successor, machine));
}

#[kio::test]
async fn our_goaway_demotes_only_its_session() {
	leaving_demotes_only_the_session(Leave::Goaway).await;
}

#[kio::test]
async fn leaving_a_fallback_demotes_only_its_session() {
	leaving_demotes_only_the_session(Leave::Fallback).await;
}

#![cfg(feature = "async")]

//! A relay counts what its route layer does under each peer's label, alike over moq-lite-07 and
//! over a Kixel link.
//!
//! The chain `D - C - R - A` carries `D`'s broadcasts to `A`. `R` counts its sessions
//! with `C` and `A` under their own labels. `D` drains and then leaves, so `C` tells `R`
//! with a draining ROUTE and then DEAD, and `R` passes each on to `A`. Each changes `R`'s route to
//! `D`, which `R` charges to `C`'s label with every broadcast it rewrote.

use crate::{mesh_withdraw::produce_origin, support};

use std::{task::Poll, time::Duration};

use moq_net::{Path, Prefixes, Version, goaway::Goaway, origin, stats, transport::poll};
use support::{
	harness::{MockConnectOptions, MockPair, connect_mock},
	lite07::{ANNOUNCE_END, ANNOUNCE_REQUEST, ANNOUNCE_STREAM},
	mock::MockSession,
};

const BROADCASTS: u64 = 3;

/// Peer `client` with `server` as moq-relay's cluster does, counting the server's side
/// under `stats`.
async fn peer(client: &origin::Producer, server: &origin::Producer, stats: stats::Session) -> MockPair {
	let client = client.clone().with_link(origin::Link::Peer);
	let server = server.clone().with_link(origin::Link::Peer);
	let mut options = MockConnectOptions::new("moq-lite-07".parse::<Version>().unwrap());
	options.client_publish = Some(client.consume().with_hidden(true));
	options.client_subscribe = Some(client);
	options.server_publish = Some(server.consume().with_hidden(true));
	options.server_subscribe = Some(server);
	options.server_stats = stats;
	connect_mock(options).await
}

/// What `R` counted under `label`.
fn routes(registry: &stats::Registry, label: &str) -> stats::Routes {
	let mut report = stats::Report::default();
	registry.report(&mut report, moq_net::clock::Instant::now());
	let entry = (report.sessions.iter())
		.find(|entry| entry.label.as_str() == label)
		.unwrap_or_else(|| panic!("no row for {label}"));
	entry.presence.routes
}

/// Withdrawals of `dead` closed sessions, and no DRAIN, which only older relays send.
fn withdrawals(dead: u64) -> stats::Withdrawals {
	let mut withdrawals = stats::Withdrawals::default();
	withdrawals.dead = dead;
	withdrawals
}

async fn settle() {
	kio::clock::sleep(Duration::from_secs(1)).await;
}

#[kio::test]
async fn a_relay_counts_its_route_layer_per_peer_label() {
	let registry = stats::Registry::new(stats::Config::new());
	let tier = registry.tier(stats::Tier::default());
	let label = |name: &'static str| tier.session(stats::SessionInfo::new(Path::from_static(name)));
	let [d, c, r, a] = [1, 2, 3, 4].map(produce_origin);
	let d_c = peer(&d, &c, Default::default()).await;
	let _c_r = peer(&c, &r, label("c")).await;
	let _a_r = peer(&a, &r, label("a")).await;
	let _broadcasts: Vec<_> = (0..BROADCASTS)
		.map(|i| {
			let broadcast = d.route(format!("room/{i}"), origin::RouteOptions::hidden()).unwrap();
			broadcast.announce().unwrap();
			broadcast
		})
		.collect();
	settle().await;

	// `R` learned the route to `D` with its claims.
	let c_routes = routes(&registry, "c");
	assert_eq!((c_routes.changed, c_routes.rewritten), (1, BROADCASTS), "{c_routes:?}");
	// Nothing withdrew a route yet, and `A` caused no change.
	assert_eq!(c_routes.received, withdrawals(0), "{c_routes:?}");
	assert_eq!(routes(&registry, "a"), stats::Routes::default());

	// `D` drains: `C` offers `R` its route to `D` again as draining, withdrawing nothing.
	d_c.client.goaway(Goaway::new()).unwrap();
	settle().await;
	let c_routes = routes(&registry, "c");
	assert_eq!(c_routes.received, withdrawals(0), "{c_routes:?}");
	assert_eq!(
		(c_routes.changed, c_routes.rewritten),
		(2, 2 * BROADCASTS),
		"{c_routes:?}"
	);
	assert_eq!(routes(&registry, "a").sent, withdrawals(0));

	// `D` leaves: `C` names the closed session to `R`, which passes it on.
	drop(d_c);
	settle().await;
	let c_routes = routes(&registry, "c");
	assert_eq!(c_routes.received, withdrawals(1), "{c_routes:?}");
	// The route's end takes its claims with it: they are rewritten as claims ending, not
	// behind the route.
	assert_eq!(
		(c_routes.changed, c_routes.rewritten),
		(3, 2 * BROADCASTS),
		"{c_routes:?}"
	);
	let a_routes = routes(&registry, "a");
	assert_eq!(a_routes.sent, withdrawals(1), "{a_routes:?}");
	assert_eq!(a_routes.received, withdrawals(0), "{a_routes:?}");
	assert_eq!((a_routes.changed, a_routes.rewritten), (0, 0), "{a_routes:?}");
	// No route or session was refused anywhere.
	for routes in [c_routes, a_routes] {
		assert_eq!(routes.refused, Default::default());
		assert_eq!(routes.closed, Default::default());
	}
}

over_a_link!(a_relay_counts_its_route_layer_per_peer_label,);

/// The lite-07 ROUTE_END and DEAD messages, which a link's Route Stream numbers alike.
const ROUTE_END: u8 = 8;
const DEAD: u8 = 9;

fn publish(origin: &origin::Producer, path: &str) -> origin::Route {
	let route = origin.route(path, origin::RouteOptions::hidden()).unwrap();
	route.announce().unwrap();
	route
}

/// An origin that never forwards.
fn edge(hop: u64) -> origin::Producer {
	let (producer, driver) = origin::Producer::new(origin::Config::new(std::num::NonZeroU64::new(hop).unwrap()));
	support::harness::spawn(driver);
	producer
}

/// How many announcements started and ended, and their bytes.
type Announced = (u64, u64, u64);

/// Everything `registry` counted of announcements, by path and side, and of the route layer.
#[derive(Debug, Default, PartialEq)]
struct Readout {
	/// As publisher and then as subscriber.
	announces: Vec<(String, [Announced; 2])>,
	routes: stats::Routes,
}

fn read(registry: &stats::Registry) -> Readout {
	let mut report = stats::Report::default();
	registry.report(&mut report, moq_net::clock::Instant::now());
	let side = |traffic: &stats::Traffic| {
		(
			traffic.announces_started,
			traffic.announces_ended,
			traffic.announced_bytes,
		)
	};
	let mut announces: Vec<_> = (report.traffic.iter())
		.map(|entry| {
			(
				entry.path.to_string(),
				[side(&entry.publisher), side(&entry.subscriber)],
			)
		})
		.collect();
	announces.sort();
	let mut routes = stats::Routes::default();
	report
		.sessions
		.iter()
		.for_each(|entry| routes.add(entry.presence.routes));
	Readout { announces, routes }
}

/// A registry, and a session it counts.
fn counted() -> (stats::Registry, stats::Session) {
	let registry = stats::Registry::new(stats::Config::new());
	let session = (registry.tier(stats::Tier::default())).session(stats::SessionInfo::new(Path::from_static("peer")));
	(registry, session)
}

/// What a relay counts of a viewer it tells of its broadcasts, some of them mounted, as they come
/// and go and the viewer leaves.
async fn announcing(link: bool, viewer: origin::Producer) -> Vec<Readout> {
	let relay = produce_origin(1);
	let view = (relay.scope("room", &Prefixes::all()).unwrap())
		.mount("lib", "shared")
		.unwrap();
	let mut published =
		["room/show", "room/other", "room/shared/song", "elsewhere"].map(|path| Some(publish(&relay, path)));
	let (registry, session) = counted();
	let mut options = MockConnectOptions::new("moq-lite-07".parse().unwrap());
	options.link = link;
	options.server_publish = Some(view.consume().with_hidden(true));
	options.server_stats = session;
	options.client_subscribe = Some(viewer);
	let pair = connect_mock(options).await;
	settle().await;
	let mut read = vec![read(&registry)];
	published[0] = None;
	published[2] = None;
	settle().await;
	read.push(self::read(&registry));
	drop(pair);
	settle().await;
	read.push(self::read(&registry));
	read
}

/// The same broadcasts told over a link count as many announcements, under the same names, as over
/// moq-lite-07.
#[kio::test]
async fn announcements_count_alike_over_a_link() {
	let session = announcing(false, edge(2)).await;
	let started: Vec<_> = (session[0].announces.iter())
		.filter(|(_, [(started, ..), _])| *started > 0)
		.map(|(path, _)| path.as_str())
		.collect();
	assert_eq!(
		started,
		["room/lib/song", "room/other", "room/shared/song", "room/show"]
	);
	let live = |readout: &Readout| -> u64 {
		(readout.announces.iter())
			.map(|(_, [(started, ended, _), _])| started - ended)
			.sum()
	};
	assert_eq!([0, 1, 2].map(|at| live(&session[at])), [4, 1, 0]);
	assert_eq!(announcing(true, edge(2)).await, session);
}

/// What a relay counts of the peer it exchanges routes with, as the broadcasts it passes on come and
/// go with the relay behind it.
async fn passing_on(link: bool) -> Vec<Readout> {
	let [far, relay, near] = [1, 2, 3].map(produce_origin);
	let (registry, session) = counted();
	let connect = |client: &origin::Producer, server_stats| {
		let peer = |origin: &origin::Producer| origin.clone().with_link(origin::Link::Peer);
		let [client, server] = [client, &relay].map(peer);
		let mut options = MockConnectOptions::new("moq-lite-07".parse().unwrap());
		options.link = link;
		options.client_publish = Some(client.consume().with_hidden(true));
		options.client_subscribe = Some(client);
		options.server_publish = Some(server.consume().with_hidden(true));
		options.server_subscribe = Some(server);
		options.server_stats = server_stats;
		connect_mock(options)
	};
	let behind = connect(&far, stats::Session::default()).await;
	let _near = connect(&near, session).await;
	let first = publish(&far, "a");
	let _second = publish(&far, "b");
	let _back = publish(&near, "back");
	settle().await;
	let mut seen = vec![read(&registry)];
	drop(first);
	settle().await;
	seen.push(read(&registry));
	drop(behind);
	settle().await;
	seen.push(read(&registry));
	seen
}

#[kio::test]
async fn routed_announcements_and_withdrawals_count_alike_over_a_link() {
	let session = passing_on(false).await;
	let publisher = |readout: &Readout, path: &str| {
		let announces = readout.announces.iter().find(|(at, _)| at == path);
		announces.map(|(_, [(started, ended, _), _])| (*started, *ended))
	};
	assert_eq!(publisher(&session[0], "a"), Some((1, 0)));
	assert_eq!(publisher(&session[1], "a"), Some((1, 1)));
	assert_eq!(publisher(&session[2], "b"), Some((1, 1)));
	assert_eq!(session[2].routes.sent, withdrawals(1));
	assert_eq!(passing_on(true).await, session);
}

/// A claim too deep beneath where the session starts, and one outside what the relay takes, are each
/// refused for their own reason.
#[kio::test]
async fn refusals_count_alike_over_a_link() {
	let refused = async |link| {
		let source = edge(1);
		let relay = produce_origin(2);
		let deep = vec!["d"; Path::MAX_PARTS].join("/");
		let _published = [deep.as_str(), "private/x", "show"].map(|path| publish(&source, path));
		let (registry, session) = counted();
		let mut options = MockConnectOptions::new("moq-lite-07".parse().unwrap());
		options.link = link;
		options.server_publish = Some(source.consume().with_hidden(true));
		let rooted = relay.scope("root", &Prefixes::all()).unwrap();
		options.client_subscribe = Some(rooted.exclude("private").unwrap());
		options.client_stats = session;
		let _pair = connect_mock(options).await;
		settle().await;
		read(&registry)
	};
	let session = refused(false).await;
	let counts = session.routes.refused;
	assert_eq!((counts.path, counts.scope, counts.total()), (1, 1, 2), "{counts:?}");
	assert_eq!(refused(true).await, session);
}

/// How a client ends its session.
#[derive(Clone, Copy, Debug)]
enum Offence {
	/// It says this on its Announce Stream, ahead of its next claim.
	Says(&'static [u8]),
	/// It opens a second one.
	Again,
	/// It claims past the relay's cap.
	Claims,
	/// It closes the session, which is no close of the route layer's.
	Leaves,
}

/// What a relay counts of a client that commits `offence`.
async fn closed(link: bool, routes: bool, offence: Offence) -> stats::RouteCloses {
	let relay = produce_origin(1).with_link(origin::Link::Peer);
	let client = match routes {
		true => produce_origin(2).with_link(origin::Link::Peer),
		false => edge(2),
	};
	let (registry, session) = counted();
	let mut options = MockConnectOptions::new("moq-lite-07".parse().unwrap());
	options.link = link;
	options.client_publish = Some(client.consume().with_hidden(true));
	options.client_subscribe = Some(client.clone());
	options.server_publish = Some(relay.consume().with_hidden(true));
	options.server_subscribe = Some(relay.clone());
	options.server_stats = session;
	options.server_limits = Some(moq_net::session::Limits::default());
	if let (Offence::Claims, Some(limits)) = (offence, &mut options.server_limits) {
		limits.announces = 3;
	}
	let pair = connect_mock(options).await;
	// The relay asks for claims as someone comes to want them.
	let _wanted = relay.consume().routes();
	let _first = publish(&client, "first");
	settle().await;
	assert_eq!(pair.server_transport.close_reason(), None);

	let _second = open(&pair.client_transport, link, offence);
	let _claims: Vec<_> = (0..8).map(|at| publish(&client, &format!("claim/{at}"))).collect();
	settle().await;
	assert!(pair.server_transport.close_reason().is_some(), "the relay carries on");
	read(&registry).routes.closed
}

/// Commit what of `offence` takes the transport, returning what must outlive it.
fn open(transport: &MockSession, link: bool, offence: Offence) -> Option<<MockSession as poll::Session>::SendStream> {
	match offence {
		Offence::Says(bytes) => transport.interject(ANNOUNCE_STREAM, bytes),
		Offence::Again => {
			let waiter = &kio::Waiter::noop();
			let Poll::Ready(Ok(mut stream)) = poll::Session::poll_open_uni(transport, waiter, Default::default())
			else {
				panic!("streams are free");
			};
			// A link's says which service it is for, and whether its sender would route.
			let header: &[u8] = if link {
				&[ANNOUNCE_STREAM, 0x20, 0]
			} else {
				&[ANNOUNCE_STREAM]
			};
			assert!(poll::SendStream::poll_write(&mut stream, waiter, header).is_ready());
			return Some(stream);
		}
		Offence::Claims => {}
		Offence::Leaves => poll::Session::close(transport, 0, "bye"),
	}
	None
}

/// A session that breaks a rule of the route layer closes for the same reason over a link as over
/// moq-lite-07.
#[kio::test]
async fn closes_count_alike_over_a_link() {
	use stats::RouteClose;
	// Each message is its type, its length, and its body.
	const END_OF_NOTHING: &[u8] = &[ANNOUNCE_END as u8, 2, 60, 0];
	const ROUTE_END_OF_NOTHING: &[u8] = &[ROUTE_END, 1, 0];
	// The session 9 the relay 7 had with the relay 8.
	const DEAD_ELSEWHERE: &[u8] = &[DEAD, 5, 7, 0, 9, 8, 0];
	const CUT_SHORT: &[u8] = &[ANNOUNCE_REQUEST as u8, 0];
	for (routes, offence, reason) in [
		(false, Offence::Says(END_OF_NOTHING), Some(RouteClose::Malformed)),
		(true, Offence::Says(END_OF_NOTHING), Some(RouteClose::Malformed)),
		(true, Offence::Says(ROUTE_END_OF_NOTHING), Some(RouteClose::Malformed)),
		(false, Offence::Says(CUT_SHORT), Some(RouteClose::Malformed)),
		(false, Offence::Again, Some(RouteClose::Malformed)),
		(true, Offence::Again, Some(RouteClose::Malformed)),
		(false, Offence::Says(ROUTE_END_OF_NOTHING), Some(RouteClose::Role)),
		(false, Offence::Says(DEAD_ELSEWHERE), Some(RouteClose::Role)),
		(true, Offence::Says(DEAD_ELSEWHERE), Some(RouteClose::Unasked)),
		(false, Offence::Claims, Some(RouteClose::Other)),
		(true, Offence::Claims, Some(RouteClose::Other)),
		(false, Offence::Leaves, None),
	] {
		for link in [false, true] {
			let counts = closed(link, routes, offence).await;
			let what = format!("link={link} routes={routes} {offence:?}: {counts:?}");
			assert_eq!(counts.total(), u64::from(reason.is_some()), "{what}");
			assert!(reason.is_none_or(|reason| counts.count(reason) == 1), "{what}");
		}
	}
}

/// A DEAD from a routing peer that has yet to answer what the relay asks of it closes the session, and
/// counts as received all the same.
#[kio::test]
async fn an_early_dead_counts_alike_over_a_link() {
	// The session 9 the relay 7 had with the relay 8.
	const DEAD_ELSEWHERE: &[u8] = &[DEAD, 5, 7, 0, 9, 8, 0];
	let early = async |link| {
		let [relay, client] = [1, 2].map(|hop| produce_origin(hop).with_link(origin::Link::Peer));
		let (registry, session) = counted();
		let mut options = MockConnectOptions::new("moq-lite-07".parse().unwrap());
		options.link = link;
		options.client_publish = Some(client.consume().with_hidden(true));
		options.client_subscribe = Some(client.clone());
		options.server_publish = Some(relay.consume().with_hidden(true));
		options.server_subscribe = Some(relay.clone());
		options.server_stats = session;
		// The relay's request is still on its way once the client's stream opens.
		options.latency = Duration::from_millis(100);
		let pair = connect_mock(options).await;
		while pair.client_transport.uni_writes(ANNOUNCE_STREAM).is_empty() {
			kio::clock::sleep(Duration::from_millis(1)).await;
		}
		pair.client_transport.interject(ANNOUNCE_STREAM, DEAD_ELSEWHERE);
		settle().await;
		assert!(pair.server_transport.close_reason().is_some(), "the relay carries on");
		read(&registry).routes
	};
	let session = early(false).await;
	assert_eq!(session.closed.count(stats::RouteClose::Unasked), 1, "{session:?}");
	assert_eq!(session.received, withdrawals(1), "{session:?}");
	assert_eq!(early(true).await, session);
}

/// Who a relay holds announcements for.
#[derive(Clone, Copy, Debug)]
enum Holding {
	/// A client that claims.
	Client,
	/// A peer that offers routes.
	Peer,
	/// A viewer asking beneath what the relay claims.
	Viewer,
}

/// The most announcements each tier of a relay saw its session hold, as five are made, four end, the
/// session changes tiers, and two more are made: past `limit`, the session closes instead.
async fn peaks(link: bool, holding: Holding, limit: usize) -> Vec<u64> {
	let registry = stats::Registry::new(stats::Config::new());
	let tiers = ["silver", "gold"].map(|tier| stats::Tier::new(Path::from_static(tier)));
	let label = Path::from_static("peer");
	let session = (registry.tier(tiers[0].clone())).session(stats::SessionInfo::new(label.clone()));
	let peaks = || {
		let mut report = stats::Report::default();
		registry.report(&mut report, moq_net::clock::Instant::now());
		let peak = |tier: &stats::Tier| {
			let entry = report.sessions.iter().find(|entry| entry.tier == *tier);
			entry.map(|entry| entry.presence.announces_peak)
		};
		tiers.iter().filter_map(peak).collect::<Vec<_>>()
	};

	let peer = |origin: origin::Producer| origin.with_link(origin::Link::Peer);
	let relay = peer(produce_origin(1));
	let client = match holding {
		Holding::Peer => peer(produce_origin(2)),
		Holding::Client | Holding::Viewer => edge(2),
	};
	let mut options = MockConnectOptions::new("moq-lite-07".parse().unwrap());
	options.link = link;
	options.client_publish = Some(client.consume().with_hidden(true));
	options.client_subscribe = Some(client.clone());
	options.server_publish = Some(relay.consume().with_hidden(true));
	options.server_subscribe = Some(relay.clone());
	options.server_stats = session.clone();
	// A viewer asks for all of them itself, not for everything.
	options.client_discovers_all = !matches!(holding, Holding::Viewer);
	let mut limits = moq_net::session::Limits::default();
	limits.announces = limit;
	options.server_limits = Some(limits);
	let pair = connect_mock(options).await;
	let _wanted = relay.consume().routes();

	// What makes the relay hold one more, until it drops.
	let hold = |at: usize| -> Box<dyn std::any::Any> {
		match holding {
			Holding::Client | Holding::Peer => Box::new(publish(&client, &format!("show/{at}"))),
			Holding::Viewer => {
				let below = Prefixes::from(format!("show/{at}").parse::<moq_net::Prefix>().unwrap());
				Box::new(client.consume().scope("", &below).unwrap().routes())
			}
		}
	};
	let _above = matches!(holding, Holding::Viewer).then(|| publish(&relay, "show"));
	let mut held: Vec<_> = (0..5).map(hold).collect();
	settle().await;
	if pair.server_transport.close_reason().is_some() {
		return peaks();
	}
	held.truncate(1);
	// What a viewer asks for lingers after its reader.
	kio::clock::sleep(Duration::from_secs(3)).await;
	session.retag(tiers[1].clone(), label);
	// The old tier's last, as its row goes once read.
	let carried = peaks();
	held.extend((5..7).map(hold));
	settle().await;
	assert_eq!(pair.server_transport.close_reason(), None);
	[carried, peaks()].concat()
}

/// The most announcements a session held reads the same over a link as over moq-lite-07, on each tier
/// it was on, and never past the limit.
#[kio::test]
async fn announces_peak_counts_alike_over_a_link() {
	for (holding, limit, expected) in [
		(Holding::Client, 100, &[5, 1, 3][..]),
		// Its route counts too.
		(Holding::Peer, 100, &[6, 2, 4]),
		(Holding::Viewer, 100, &[5, 1, 3]),
		(Holding::Client, 4, &[4]),
		(Holding::Peer, 4, &[4]),
	] {
		for link in [false, true] {
			assert_eq!(
				peaks(link, holding, limit).await,
				expected,
				"link={link} {holding:?} {limit}"
			);
		}
	}
}

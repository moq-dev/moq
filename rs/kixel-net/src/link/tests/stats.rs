//! What a link's route layer counts for the service's stats.

use std::sync::{Arc, Mutex};

use super::*;
use crate::{
	Prefixes,
	route::{Close, Stats, node::Change},
};

/// What was counted, and which claims are told now.
#[derive(Clone, Debug, Default, PartialEq)]
struct Counted {
	/// Every claim ever told, in order.
	told: Vec<String>,
	live: Vec<String>,
	dead_sent: u64,
	dead_received: u64,
	path: u64,
	scope: u64,
	closed: Vec<Close>,
	/// The routes and claims held, at each change.
	held: Vec<usize>,
}

#[derive(Clone, Default)]
struct Counts(Arc<Mutex<Counted>>);

struct Guard(Counts, String);

impl Drop for Guard {
	fn drop(&mut self) {
		let live = &mut self.0.0.lock().unwrap().live;
		let at = live.iter().position(|path| *path == self.1).expect("told once");
		live.remove(at);
	}
}

impl Stats for Counts {
	fn announce(&self, path: &Path) -> Option<Box<dyn std::marker::Send + Sync>> {
		let mut counted = self.0.lock().unwrap();
		counted.told.push(path.to_string());
		counted.live.push(path.to_string());
		Some(Box::new(Guard(self.clone(), path.to_string())))
	}

	fn claims(&self, held: usize) {
		self.0.lock().unwrap().held.push(held);
	}

	fn withdrawal_dead(&self, received: bool) {
		let mut counted = self.0.lock().unwrap();
		match received {
			true => counted.dead_received += 1,
			false => counted.dead_sent += 1,
		}
	}

	fn route_closed(&self, reason: Close) {
		self.0.lock().unwrap().closed.push(reason);
	}

	fn refuse_path(&self, count: u64) {
		self.0.lock().unwrap().path += count;
	}

	fn refuse_scoped(&self, count: u64) {
		self.0.lock().unwrap().scope += count;
	}

	fn refuse_looped(&self, _: u64) {}

	fn route_changed(&self, _: u64) {}
}

impl Counts {
	fn read(&self) -> Counted {
		self.0.lock().unwrap().clone()
	}

	/// The claims told now, in order of path.
	fn live(&self) -> Vec<String> {
		let mut live = self.read().live;
		live.sort();
		live
	}

	/// Have the MoQ service of `config` count here, attached as `edit` says.
	fn on(&self, mut config: Config, edit: impl FnOnce(Attach) -> Attach) -> Config {
		let attach = config.services.remove(&Service::Moq).unwrap();
		config.with_service(Service::Moq, edit(attach).with_stats(Arc::new(self.clone())))
	}
}

fn setup(id: Option<u64>) -> wire::Setup {
	wire::Setup {
		node: id.map(node),
		services: [Service::Moq].into(),
		..Default::default()
	}
}

/// A link that counts, up to where the peer has yet to answer what it is asked.
fn unanswered(id: Option<u64>, edit: impl FnOnce(Config) -> Config) -> (Victim, Send, Counts) {
	let counts = Counts::default();
	let mut victim = Victim::new(setup(id), |config| counts.on(edit(config), |attach| attach));
	let route = victim.auth_all().route(id.is_some());
	victim.poll().unwrap();
	(victim, route, counts)
}

/// [`unanswered`], and answered.
fn answered(id: Option<u64>, edit: impl FnOnce(Config) -> Config) -> (Victim, Send, Counts) {
	let (mut victim, mut route, counts) = unanswered(id, edit);
	send(&mut route, &Route::Ok);
	victim.poll().unwrap();
	(victim, route, counts)
}

fn same(config: Config) -> Config {
	config
}

fn request(remove: &[u64], add: &[&str]) -> Route {
	Route::Request {
		remove: remove.to_vec(),
		add: add.iter().map(|at| (path(at), false)).collect(),
	}
}

fn deep(depth: usize) -> String {
	vec!["d"; depth].join("/")
}

fn floor(revision: u64) -> Route {
	Route::Floor { route: 0, revision }
}

/// The session `far` had with the peer, which the peer's [`offer`] of `far` crosses.
fn dead(far: u64) -> Route {
	Route::Dead {
		hop: Hop {
			node: NodeName::new(node(2)),
			session: 1,
		},
		far: NodeName::new(node(far)),
	}
}

fn own(victim: &Victim, at: &str, change: Change) {
	let service = victim.link.service(Service::Moq).unwrap();
	let broadcast = (path(at), "i".parse().unwrap());
	service.node().own(Default::default(), broadcast, change);
}

/// Everything the peer sends that ends the link for the route layer counts once, by its kind.
#[test]
fn a_route_layer_close_counts_once_by_its_kind() {
	let rooted = |config: Config| {
		let mut config = config;
		let attach = config.services.remove(&Service::Moq).unwrap();
		config.with_service(Service::Moq, attach.with_root(path("root")))
	};
	let watching = |config: Config| {
		let mut config = config;
		let attach = config.services.remove(&Service::Moq).unwrap();
		config.with_service(Service::Moq, attach.with_watch([path("in")]))
	};
	let capped = |config: Config| {
		config.with_limits(Limits {
			claims: 1,
			..Limits::default()
		})
	};
	type Edit = fn(Config) -> Config;
	type Case = (Option<u64>, bool, Edit, Vec<Route>, Close);
	let synced = || Route::Synced { prefix: 0 };
	let end = |id| Route::End { id, lost: false };
	let update = |id| Route::Update { id, claim: attrs() };

	// What the peer sends once it answered what it was asked, or before.
	let cases: Vec<Case> = vec![
		(None, false, same, vec![claim("a")], Close::Unasked),
		(Some(2), false, same, vec![offer(&[2])], Close::Unasked),
		(Some(2), false, same, vec![dead(3)], Close::Unasked),
		(None, true, watching, vec![claim("out/a")], Close::Unasked),
		(Some(2), true, same, vec![dead(3)], Close::Unasked),
		(None, false, same, vec![offer(&[2])], Close::Role),
		(None, true, same, vec![offer(&[2])], Close::Role),
		(None, true, same, vec![Route::OfferEnd { id: 0 }], Close::Role),
		(None, true, same, vec![floor(1)], Close::Role),
		(None, true, same, vec![dead(3)], Close::Role),
		(Some(2), true, same, vec![request(&[], &["part"])], Close::Role),
		(None, true, capped, vec![claim("a"), claim("b")], Close::Other),
		(Some(2), true, capped, vec![offer(&[2]), offer(&[3, 2])], Close::Other),
		(None, false, same, vec![synced()], Close::Malformed),
		(None, false, same, vec![end(0)], Close::Malformed),
		(None, true, same, vec![Route::Ok], Close::Malformed),
		(None, true, same, vec![synced(), synced()], Close::Malformed),
		(None, true, same, vec![end(0)], Close::Malformed),
		(None, true, same, vec![update(0)], Close::Malformed),
		(None, true, same, vec![claim("a"), claim("a")], Close::Malformed),
		(None, true, same, vec![request(&[0], &[])], Close::Malformed),
		(None, true, same, vec![request(&[], &["a", "a/b"])], Close::Malformed),
		(
			None,
			true,
			rooted,
			vec![request(&[], &[&deep(Path::MAX_PARTS)])],
			Close::Malformed,
		),
		(Some(2), true, same, vec![offer(&[3])], Close::Malformed),
		(Some(2), true, same, vec![Route::OfferEnd { id: 0 }], Close::Malformed),
		(Some(2), true, same, vec![floor(1)], Close::Malformed),
		(
			Some(2),
			true,
			same,
			vec![offer(&[2]), claim("a"), offer(&[2])],
			Close::Malformed,
		),
		(
			Some(2),
			true,
			same,
			vec![offer(&[2]), claim("a"), dead(3)],
			Close::Malformed,
		),
		(
			Some(2),
			true,
			same,
			vec![offer(&[2]), claim("a"), claim("a"), floor(1)],
			Close::Malformed,
		),
	];
	for (id, answer, edit, script, reason) in cases {
		let (mut victim, mut route, counts) = match answer {
			true => answered(id, edit),
			false => unanswered(id, edit),
		};
		assert_eq!(counts.read().closed, []);
		script.iter().for_each(|msg| send(&mut route, msg));
		victim.poll().expect_err("the link carries on");
		assert_eq!(counts.read().closed, [reason], "{id:?} {answer} {script:?}");
		// A notice counts whatever it is refused for, but for its place or its sender's role.
		let dead = matches!(script[..], [Route::Dead { .. }]) && reason == Close::Unasked;
		assert_eq!(
			counts.read().dead_received,
			u64::from(dead),
			"{id:?} {answer} {script:?}"
		);
		drop(victim);
		assert_eq!(counts.read().closed, [reason], "{id:?} {answer} {script:?}");
	}
}

/// So does what the peer does to its stream, rather than says on it.
#[test]
fn a_broken_route_stream_counts_as_malformed() {
	type Break = fn(&Victim, &mut Send);
	let breaks: [Break; 4] = [
		|_, route| route.reset(7),
		|_, route| write(route, &[0x3f, 0]),
		|victim, _| std::mem::forget(victim.route(false)),
		// Only the first of these ends the link.
		|victim, _| (0..3).for_each(|_| std::mem::forget(victim.route(false))),
	];
	for (at, act) in breaks.into_iter().enumerate() {
		let (mut victim, mut route, counts) = answered(None, same);
		act(&victim, &mut route);
		victim.poll().expect_err("the link carries on");
		assert_eq!(counts.read().closed, [Close::Malformed], "{at}");
	}
}

/// A peer that names no node may not offer to exchange routes.
#[test]
fn routes_from_a_peer_without_a_node_count_as_its_role() {
	let counts = Counts::default();
	let mut victim = Victim::new(setup(None), |config| counts.on(config, |attach| attach));
	victim.auth_all();
	let _route = victim.route(true);
	victim.poll().expect_err("the link carries on");
	assert_eq!(counts.read().closed, [Close::Role]);
}

/// A peer that stops reading its Route Stream is given up on, and counted once it is.
#[test]
fn a_peer_that_stops_reading_counts_as_stalled() {
	let (peer, session) = memory::pair(memory::Config {
		stream_buffer: 256,
		..Default::default()
	});
	once(&peer, wire::stream::SETUP, &setup(None));
	let counts = Counts::default();
	let mut victim = Victim::over(peer, session, |config| counts.on(config, |attach| attach));
	let mut route = victim.auth_all().route(false);
	send(&mut route, &Route::Ok);
	send(&mut route, &request(&[], &[""]));
	for at in 0..100 {
		own(&victim, &format!("show/{at}"), Change::Live(attrs()));
	}
	victim.poll().unwrap();
	assert!(!counts.live().is_empty());
	assert_eq!(counts.read().closed, []);

	victim.now = victim.now.saturating_add(Limits::default().patience);
	assert!(matches!(victim.poll(), Err(Error::Timeout(_))));
	assert_eq!(counts.read().closed, [Close::Stalled]);
	assert_eq!(counts.live(), [""; 0]);
}

/// The router's own refusals each have a kind.
#[test]
fn every_route_error_has_a_kind() {
	use crate::route::Error::*;
	let kinds = [
		(ZeroCost, Close::Other),
		(UnknownNeighbor, Close::Other),
		(Duplicate, Close::Other),
		(Malformed, Close::Malformed),
		(Nested, Close::Malformed),
		(UnknownPrefix, Close::Malformed),
		(Role, Close::Role),
		(Partial, Close::Role),
		(Unasked, Close::Unasked),
		(Unrouted, Close::Unasked),
	];
	for (err, kind) in kinds {
		assert_eq!(Close::from(err), kind, "{err:?}");
	}
}

/// What ends the service or the link otherwise is no close of the route layer's.
#[test]
fn other_ends_count_no_close() {
	/// The Route Stream the link opened.
	fn told(victim: &Victim) -> Recv {
		loop {
			let Poll::Ready(Ok(stream)) = victim.peer.poll_accept_uni(&noop()) else {
				panic!("the link opened a Route Stream");
			};
			let mut reader = Reader::<memory::Session>::new(stream);
			if let Poll::Ready(crate::link::stream::Recv::Message(wire::stream::ROUTE)) = reader.poll_varint(&noop()) {
				return reader.into_inner();
			}
		}
	}
	type End = fn(&mut Victim, &mut Send);
	let ends: [(&str, Option<u64>, End, bool); 6] = [
		("a finish", None, |_, route| route.finish().unwrap(), true),
		(
			"a service off",
			None,
			|victim, _| told(victim).stop(ResetCode::NOT_SUPPORTED.0),
			true,
		),
		("a stop", None, |victim, _| told(victim).stop(7), false),
		("a close", None, |victim, _| victim.peer.close(0, "bye"), false),
		(
			"a reset by a close",
			None,
			|victim, route| {
				route.reset(7);
				victim.peer.close(0, "bye");
			},
			false,
		),
		(
			"a narrowed grant",
			Some(2),
			|victim, _| victim.link.grant(Grant::default()),
			false,
		),
	];
	for (what, id, act, lives) in ends {
		let (mut victim, mut route, counts) = answered(id, same);
		act(&mut victim, &mut route);
		assert_eq!(victim.poll().is_ok(), lives, "{what}");
		assert_eq!(counts.read().closed, [], "{what}");
	}
}

/// Claims this end tells above what the peer asks for run past the peer's limit without the peer
/// breaking a rule.
#[test]
fn claims_told_past_the_limit_count_no_close() {
	let (mut victim, mut route, counts) = answered(None, |config| {
		config.with_limits(Limits {
			claims: 1,
			..Limits::default()
		})
	});
	own(&victim, "a", Change::Live(attrs()));
	send(&mut route, &request(&[], &["a/1", "a/2"]));
	assert!(matches!(victim.poll(), Err(Error::TooMany(_))));
	assert_eq!(counts.read().closed, []);
	assert_eq!(counts.read().held, [0; 0], "nor count as held");
}

/// A claim counts as told from when the peer hears of it, by the router's name for where the peer
/// sees it, until the peer hears it ended.
#[test]
fn a_told_claim_counts_until_it_ends() {
	let subscribe = |at: &str| Grant::all().with_subscribe(Prefixes::from(at.parse::<crate::Prefix>().unwrap()));
	let counts = Counts::default();
	let mut victim = Victim::new(setup(None), |config| {
		counts.on(config, |attach| {
			(attach.with_root(path("room"))).with_mount(Mount::new(path("room/lib"), path("shared")))
		})
	});
	for at in ["room/show", "room/x/a", "shared/song", "elsewhere"] {
		own(&victim, at, Change::Live(attrs()));
	}
	let mut route = victim.auth_all().route(false);
	send(&mut route, &Route::Ok);
	victim.poll().unwrap();
	assert_eq!(counts.live(), [""; 0], "the peer asked for nothing yet");

	send(&mut route, &request(&[], &["show", "lib", "x"]));
	victim.poll().unwrap();
	let all = ["room/lib/song", "room/show", "room/x/a"];
	assert_eq!(counts.live(), all);

	// An update tells of no other claim.
	let cost = Claim { cost: 5, ..attrs() };
	own(&victim, "room/show", Change::Live(cost));
	victim.poll().unwrap();
	assert_eq!(counts.live(), all);
	assert_eq!(counts.read().told.len(), 3);

	// Its publisher ends one.
	own(&victim, "shared/song", Change::Ended);
	victim.poll().unwrap();
	assert_eq!(counts.live(), all[1..]);

	// The peer's grant leaves one out, and covers it again.
	victim.link.grant(subscribe("x"));
	victim.poll().unwrap();
	assert_eq!(counts.live(), all[2..]);
	victim.link.grant(Grant::all());
	victim.poll().unwrap();
	assert_eq!(counts.live(), all[1..]);
	assert_eq!(counts.read().told.len(), 4);

	// The peer asks for one no longer.
	send(&mut route, &request(&[2], &[]));
	victim.poll().unwrap();
	assert_eq!(counts.live(), all[1..2]);

	// The peer finishes its stream, which ends the service and not the link.
	route.finish().unwrap();
	victim.poll().unwrap();
	assert_eq!(counts.live(), [""; 0]);
	assert_eq!(counts.read().told.len(), 4);
}

/// Claims told to a peer that exchanges routes count alike, and all go with the link.
#[test]
fn a_routed_claim_counts_until_it_ends() {
	let (mut victim, mut route, counts) = answered(Some(2), same);
	send(&mut route, &request(&[], &[""]));
	for at in ["a", "b", "c"] {
		own(&victim, at, Change::Live(attrs()));
	}
	victim.poll().unwrap();
	assert_eq!(counts.live(), ["a", "b", "c"]);
	own(&victim, "b", Change::Ended);
	victim.poll().unwrap();
	assert_eq!(counts.live(), ["a", "c"]);
	drop(victim.driver);
	assert_eq!(counts.live(), [""; 0]);
	assert_eq!(counts.read().told, ["a", "b", "c"]);
}

/// A notice that a session closed counts on the link it arrives on, and on each it is passed to.
#[test]
fn a_dead_session_counts_both_ways() {
	let router = Node::origin(node(1), true, kio::clock::Deadlines::new(Instant::now()));
	let attached = |config: Config| config.with_service(Service::Moq, Attach::new(router.clone()));
	let (mut from, mut near, received) = answered(Some(2), attached);
	let (mut to, mut far, sent) = answered(Some(4), attached);
	send(&mut far, &request(&[], &[""]));
	for msg in [offer(&[3, 2]), claim("a"), floor(1)] {
		send(&mut near, &msg);
	}
	from.poll().unwrap();
	to.poll().unwrap();
	assert_eq!((received.read().dead_received, sent.read().dead_sent), (0, 0));

	send(&mut near, &dead(3));
	from.poll().unwrap();
	to.poll().unwrap();
	let counts = [received, sent].map(|counts| {
		let counted = counts.read();
		(counted.dead_received, counted.dead_sent)
	});
	assert_eq!(counts, [(1, 0), (0, 1)]);
}

/// A claim at a path this node cannot hold is told from one the peer may not make, or the
/// service would not take.
#[test]
fn refused_claims_count_by_why() {
	let publish = |at: &str| Grant::all().with_publish(Prefixes::from(at.parse::<crate::Prefix>().unwrap()));
	let counts = Counts::default();
	let mut victim = Victim::new(setup(None), |config| {
		counts
			.on(config, |attach| {
				(attach.with_root(path("room"))).with_takes(|at| *at != path("room/d/no"))
			})
			.with_grant(publish("d"))
	});
	let mut route = victim.auth_all().route(false);
	send(&mut route, &Route::Ok);
	victim.poll().unwrap();
	let mut refused = |at: &str| {
		send(&mut route, &claim(at));
		victim.poll().unwrap();
		let counted = counts.read();
		(counted.path, counted.scope)
	};
	assert_eq!(refused("d/yes"), (0, 0));
	assert_eq!(refused("other"), (0, 1));
	assert_eq!(refused("d/no"), (0, 2));
	assert_eq!(refused(&deep(Path::MAX_PARTS)), (1, 2));
	assert_eq!(refused(&deep(Path::MAX_PARTS - 1)), (1, 2));
	assert_eq!(counts.read().closed, []);
}

/// Every change to what the link holds against its limit is told, across all its services, and
/// nothing past the limit is.
#[test]
fn what_the_link_holds_is_told_at_each_change() {
	let limits = |claims| {
		move |config: Config| {
			config.with_limits(Limits {
				claims,
				..Limits::default()
			})
		}
	};
	let end = |id| Route::End { id, lost: false };
	let (mut victim, mut route, counts) = answered(None, limits(3));
	for msg in [claim("a"), claim("b"), end(0), claim("c")] {
		send(&mut route, &msg);
	}
	victim.poll().unwrap();
	assert_eq!(counts.read().held, [1, 2, 1, 2]);

	// One told above what the peer asks for counts beside them, until it ends.
	own(&victim, "x", Change::Live(attrs()));
	send(&mut route, &request(&[], &["x/1"]));
	victim.poll().unwrap();
	assert_eq!(counts.read().held[4..], [3]);
	own(&victim, "x", Change::Ended);
	victim.poll().unwrap();
	assert_eq!(counts.read().held[5..], [2]);

	// The one past the limit ends the link, which then holds nothing.
	send(&mut route, &claim("d"));
	send(&mut route, &claim("e"));
	assert!(matches!(victim.poll(), Err(Error::TooMany(_))));
	assert_eq!(counts.read().held[6..], [3, 0]);

	// A route counts as a claim does, and goes with its claims.
	let (mut victim, mut route, counts) = answered(Some(2), limits(3));
	for msg in [offer(&[2]), claim("a"), floor(1), Route::OfferEnd { id: 0 }] {
		send(&mut route, &msg);
	}
	victim.poll().unwrap();
	assert_eq!(counts.read().held, [1, 2, 1, 0]);

	// A service that ends takes its own along.
	let (mut victim, mut route, counts) = answered(None, limits(3));
	send(&mut route, &claim("a"));
	route.finish().unwrap();
	victim.poll().unwrap();
	assert_eq!(counts.read().held, [1, 0]);
}

use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

use super::outbox::RAW;
use super::*;
use crate::route::relay::{Edit, Hop, Offer, Role};

fn id(relay: u64) -> NodeName {
	NodeName::new(crate::NodeId::new(relay).unwrap())
}

/// An own claim filed as having crossed a marked link.
const MARKED: Filing = Filing {
	marked: true,
	remote: false,
};

fn node() -> (Node, Deadlines) {
	let clock = Deadlines::new(Instant::now());
	(Node::new(id(1), true, clock.clone()), clock)
}

/// A link to a neighbour in `role`.
fn port(role: Role) -> Port {
	Port {
		cost: 1,
		priority: 0,
		upstream: false,
		local: false,
		view_local: false,
		role,
	}
}

/// A neighbour that forwards nothing and is asked for everything.
fn publisher(node: &Node, tag: u64) -> Stream {
	let stream = node.connect(tag, port(Role::Scoped(vec![Path::empty()]))).unwrap();
	assert!(matches!(stream.try_wire(), Some(Msg::Ask(_))), "the node asks at once");
	stream.recv(Msg::Edited).unwrap();
	stream
}

/// A neighbour that forwards nothing, is asked for nothing, and asks for everything.
fn viewer(node: &Node, tag: u64) -> Stream {
	let stream = node.connect(tag, port(Role::Scoped(Vec::new()))).unwrap();
	let ask = Edit {
		remove: Vec::new(),
		add: vec![Path::empty()],
	};
	stream.recv(Msg::Ask(ask)).unwrap();
	stream.flush();
	stream
}

fn cast(path: &str) -> Broadcast {
	(Path::new(path).unwrap(), "i".parse().unwrap())
}

fn live(epoch: u64) -> Change {
	Change::Live(Claim {
		item: Attr { epoch, above: 0 },
		cost: 0,
		priority: i8::MAX,
		draining: false,
		unavailable: false,
		chain: Vec::new(),
		marked: false,
	})
}

/// `stream`'s peer announces `change` to `broadcast`.
fn announce(stream: &Stream, broadcast: &Broadcast, change: Change) {
	let changes = vec![(broadcast.clone(), change)];
	stream.recv(Msg::Announce { changes }).unwrap();
	stream.flush();
}

/// The claims queued for `stream`'s peer: each path, and whether it is live.
fn told(stream: &Stream) -> Vec<(String, bool)> {
	std::iter::from_fn(|| stream.try_wire())
		.filter_map(|msg| match msg {
			Msg::Announce { changes } => Some(changes),
			_ => None,
		})
		.flatten()
		.map(|((path, _), change)| (path.to_string(), matches!(change, Change::Live(_))))
		.collect()
}

fn serves(stream: &Stream) -> Vec<Output> {
	std::iter::from_fn(|| stream.try_serve()).collect()
}

/// Confirm every claim `stream` was handed, returning how many there were.
fn confirm(stream: &Stream) -> usize {
	let serves = serves(stream);
	for serve in &serves {
		if let Output::Serve {
			origin, path, identity, ..
		} = serve
		{
			stream.serving(*origin, &(path.clone(), identity.clone()), true);
		}
	}
	serves.len()
}

/// Fire the node's next timer.
fn expire(node: &Node, clock: &Deadlines) {
	let Poll::Ready(Some(at)) = node.poll_deadline(None, &kio::Waiter::noop()) else {
		panic!("no timer is armed");
	};
	clock.advance(at);
	node.timeout();
}

/// What a closed session left behind, and how the node let go of it.
struct Left(Arc<AtomicU8>);

impl Left {
	const HELD: u8 = 0;
	/// Another session serves the claim.
	const MOVED: u8 = 1;
	/// The node let go of the claim, and every copy with it.
	const LOST: u8 = 2;
	const ENDED: u8 = 3;
	const WITHDRAWN: u8 = 4;
}

impl Orphan for Left {
	fn release(self: Box<Self>, gone: Gone) {
		let how = match gone {
			Gone::Moved => Self::MOVED,
			Gone::Lost => Self::LOST,
			Gone::Ended => Self::ENDED,
			Gone::Withdrawn => Self::WITHDRAWN,
		};
		self.0.store(how, Ordering::SeqCst);
	}
}

/// A neighbour reading the local view is told the own claims that entered the origin
/// here and the claims a local neighbour gives, never one that entered elsewhere, and
/// loses an own claim refiled as remote.
#[test]
fn a_local_view_is_told_only_what_entered_here() {
	let (node, _clock) = node();
	let reader = Port {
		view_local: true,
		..port(Role::Scoped(Vec::new()))
	};
	let viewer = node.connect(1, reader).unwrap();
	let ask = Edit {
		remove: Vec::new(),
		add: vec![Path::empty()],
	};
	viewer.recv(Msg::Ask(ask)).unwrap();
	viewer.flush();
	let remote = Filing {
		marked: false,
		remote: true,
	};
	node.own(Filing::default(), cast("own"), live(0));
	node.own(remote, cast("forwarded"), live(0));
	// A peer's claims across a grant, and a client's.
	let peer = publisher(&node, 2);
	announce(&peer, &cast("peer"), live(0));
	let client = node
		.connect(
			3,
			Port {
				local: true,
				..port(Role::Scoped(vec![Path::empty()]))
			},
		)
		.unwrap();
	client.recv(Msg::Edited).unwrap();
	announce(&client, &cast("client"), live(0));
	let mut seen = told(&viewer);
	seen.sort();
	assert_eq!(seen, [("client".to_string(), true), ("own".to_string(), true)]);

	node.own(remote, cast("own"), live(0));
	assert_eq!(told(&viewer), [("own".to_string(), false)]);
	node.own(Filing::default(), cast("own"), live(0));
	assert_eq!(told(&viewer), [("own".to_string(), true)]);
}

/// Of two sessions giving a claim, only the one whose copy is closest to its path and
/// then newest serves it: the other is unserved once the first serves.
#[test]
fn only_the_closest_newest_copy_is_served() {
	let attr = |epoch, above| {
		Change::Live(Claim {
			item: Attr { epoch, above },
			cost: 0,
			priority: i8::MAX,
			draining: false,
			unavailable: false,
			marked: false,
			chain: Vec::new(),
		})
	};
	for (worse, better) in [(attr(1, 0), attr(2, 0)), (attr(0, 1), attr(0, 0))] {
		let (node, _clock) = node();
		let room = cast("room");
		let first = publisher(&node, 1);
		let second = publisher(&node, 2);
		announce(&first, &room, worse);
		assert_eq!(confirm(&first), 1);
		announce(&second, &room, better);
		assert_eq!(confirm(&second), 1);
		let serves = serves(&first);
		assert!(
			matches!(serves.as_slice(), [Output::Unserve { gone: Gone::Moved, .. }]),
			"{serves:?}"
		);
	}
}

/// A session refused a claim it may not carry leaves the request unroutable instead of
/// waiting forever.
#[test]
fn a_refused_claim_answers_the_request() {
	let (node, _clock) = node();
	let room = cast("room");
	let publisher = publisher(&node, 1);
	announce(&publisher, &room, live(0));
	for serve in serves(&publisher) {
		if let Output::Serve {
			origin, path, identity, ..
		} = serve
		{
			publisher.serving(origin, &(path, identity), false);
		}
	}
	assert_eq!(
		node.poll_forward(2, None, &room, &kio::Waiter::noop()),
		Poll::Ready(None)
	);
}

/// A forwarding neighbour's claim is served naming the node that claims it, and a
/// request naming that node follows the session the route leaves on.
#[test]
fn a_routed_claim_names_its_node() {
	let (node, _clock) = node();
	let room = cast("room");
	let far = id(9);
	let relay = node.connect(1, port(Role::Routing(id(7)))).unwrap();
	relay.recv(Msg::Edited).unwrap();
	let offer = Offer {
		path: [
			Hop { node: far, session: 0 },
			Hop {
				node: id(7),
				session: 4,
			},
		]
		.into(),
		draining: false,
		priority: i8::MAX,
		cost: 3,
		marked: false,
	};
	let offer = Some(offer);
	relay.recv(Msg::Route { origin: far, offer }).unwrap();
	let changes = vec![(room.clone(), live(0))];
	let claims = Msg::Claims {
		origin: far,
		changes,
		floor: 1,
	};
	relay.recv(claims).unwrap();
	relay.flush();

	let serves = serves(&relay);
	let [Output::Serve { origin, served, .. }] = serves.as_slice() else {
		panic!("one claim to serve: {serves:?}");
	};
	assert_eq!((*origin, served.named), (far, Some(far)));
	// The link's cost is added to the route's.
	assert_eq!(served.cost, 4);
	relay.serving(far, &room, true);
	let waiter = kio::Waiter::noop();
	assert_eq!(
		node.poll_forward(2, Some(far), &room, &waiter),
		Poll::Ready(Some(Via::Route { node: far }))
	);
	assert_eq!(node.poll_forward(2, Some(id(8)), &room, &waiter), Poll::Ready(None));
}

/// A prefix whose initial set arrived counts as synced only with every claim in it served, even
/// for a reader polling between the messages and the flush that ends their burst. That reader
/// leaves the burst whole for the other sessions.
#[test]
fn a_synced_prefix_has_its_claims_served() {
	let (node, _clock) = node();
	let stream = publisher(&node, 1);
	let other = viewer(&node, 2);
	told(&other);
	let missing = BTreeSet::from([Path::empty()]);
	assert_eq!(stream.unsynced(), missing);
	let changes = vec![(cast("room"), live(0))];
	stream.recv(Msg::Announce { changes }).unwrap();
	stream.recv(Msg::Synced(Path::empty())).unwrap();
	assert_eq!(stream.unsynced(), missing);
	assert!(serves(&stream).is_empty());
	assert!(told(&other).is_empty());
	stream.flush();
	assert_eq!(stream.unsynced(), BTreeSet::new());
	assert_eq!(serves(&stream).len(), 1);
	assert_eq!(told(&other), [("room".to_string(), true)]);
}

/// `relay`, a routing neighbour, offers the route to `far` at `cost`, or ends it.
fn route(stream: &Stream, relay: u64, far: NodeName, cost: Option<Metric>) {
	let offer = cost.map(|cost| Offer {
		path: [
			Hop { node: far, session: 0 },
			Hop {
				node: id(relay),
				session: 1,
			},
		]
		.into(),
		draining: false,
		priority: i8::MAX,
		cost,
		marked: false,
	});
	stream.recv(Msg::Route { origin: far, offer }).unwrap();
	if cost.is_some() {
		let changes = vec![(cast("room"), live(0))];
		let claims = Msg::Claims {
			origin: far,
			changes,
			floor: 1,
		};
		stream.recv(claims).unwrap();
	}
	stream.flush();
}

/// Whether `stream` last heard it serves the closest way, and at what turn.
fn turn(stream: &Stream) -> Option<(bool, u64)> {
	(serves(stream).into_iter().rev()).find_map(|output| match output {
		Output::Serve { served, .. } => Some((served.primary, served.turn)),
		Output::Unserve { .. } => None,
	})
}

/// Each time the closest way moves to another session, the way it leaves and the one it
/// reaches are served at the same turn, newer than every turn before it, so a session yet to
/// hear it was replaced reads as older than either.
#[test]
fn the_closest_way_moves_between_sessions_in_turns() {
	let (node, _clock) = node();
	let far = id(9);
	let [a, b, c] = [7, 6, 5].map(|relay| {
		let stream = node.connect(relay, port(Role::Routing(id(relay)))).unwrap();
		stream.recv(Msg::Edited).unwrap();
		stream
	});
	route(&a, 7, far, Some(5));
	let (primary, first) = turn(&a).unwrap();
	assert!(primary && first > 0);
	route(&b, 6, far, Some(4));
	let (primary, second) = turn(&b).unwrap();
	assert!(primary && second > first);
	assert_eq!(turn(&a), Some((false, second)));
	route(&c, 5, far, Some(3));
	let (primary, third) = turn(&c).unwrap();
	assert!(primary && third > second);
	assert_eq!(turn(&b), Some((false, third)));
	assert_eq!(turn(&a), None, "a way that was not the closest hears nothing");
}

/// The closest way's route ends and returns before the session standing in confirms, so its
/// slot never left: it takes a turn no older than the stand-in's all the same.
#[test]
fn a_returning_closest_way_takes_a_new_turn() {
	let (node, _clock) = node();
	let far = id(9);
	let [a, b] = [7, 6].map(|relay| {
		let stream = node.connect(relay, port(Role::Routing(id(relay)))).unwrap();
		stream.recv(Msg::Edited).unwrap();
		stream
	});
	route(&a, 7, far, Some(3));
	a.serving(far, &cast("room"), true);
	let (_, first) = turn(&a).unwrap();
	route(&b, 6, far, Some(4));
	route(&a, 7, far, None);
	let (primary, stood_in) = turn(&b).unwrap();
	assert!(primary && stood_in > first);

	route(&a, 7, far, Some(3));
	let (primary, returned) = turn(&a).expect("served again");
	assert!(primary && returned > stood_in);
	assert_eq!(turn(&b), Some((false, returned)));
}

/// A routed claim told unavailable while its route stays is served unavailable, once
/// however often it changes, and a request naming its node goes nowhere until a flush
/// serves it available again.
#[test]
fn an_unavailable_routed_claim_takes_no_request() {
	let (node, _clock) = node();
	let room = cast("room");
	let far = id(9);
	let relay = node.connect(1, port(Role::Routing(id(7)))).unwrap();
	relay.recv(Msg::Edited).unwrap();
	let offer = Offer {
		path: [
			Hop { node: far, session: 0 },
			Hop {
				node: id(7),
				session: 4,
			},
		]
		.into(),
		draining: false,
		priority: i8::MAX,
		cost: 3,
		marked: false,
	};
	relay
		.recv(Msg::Route {
			origin: far,
			offer: Some(offer),
		})
		.unwrap();
	let claims = |cost, unavailable, floor| Msg::Claims {
		origin: far,
		changes: vec![(
			room.clone(),
			Change::Live(Claim {
				item: Attr { epoch: 0, above: 0 },
				cost,
				priority: i8::MAX,
				draining: false,
				unavailable,
				marked: false,
				chain: Vec::new(),
			}),
		)],
		floor,
	};
	relay.recv(claims(0, false, 1)).unwrap();
	relay.flush();
	assert_eq!(confirm(&relay), 1);

	relay.recv(claims(0, true, 2)).unwrap();
	relay.flush();
	let serves = serves(&relay);
	let [Output::Serve { served, .. }] = serves.as_slice() else {
		panic!("served unavailable: {serves:?}");
	};
	assert!(!served.available);
	relay.recv(claims(5, true, 3)).unwrap();
	relay.flush();
	assert!(self::serves(&relay).is_empty(), "already served unavailable");
	let waiter = kio::Waiter::noop();
	assert_eq!(node.poll_forward(2, Some(far), &room, &waiter), Poll::Ready(None));

	// The router takes the claim back available at once, but a request goes by what the
	// session serves, which only the flush brings in line.
	relay.recv(claims(5, false, 4)).unwrap();
	assert_eq!(node.poll_forward(2, Some(far), &room, &waiter), Poll::Ready(None));
	relay.flush();
	assert_eq!(
		node.poll_forward(2, Some(far), &room, &waiter),
		Poll::Ready(Some(Via::Route { node: far }))
	);
}

/// Once nothing owns the origin, the node releases each orphan as lost, and a session
/// still open keeps serving its claims.
#[test]
fn releasing_orphans_keeps_the_open_sessions_claims() {
	let (node, _clock) = node();
	let (room, other) = (cast("room"), cast("other"));
	let first = publisher(&node, 1);
	let second = publisher(&node, 2);
	let _viewer = viewer(&node, 3);
	announce(&first, &room, live(0));
	announce(&second, &other, live(0));
	confirm(&first);
	confirm(&second);
	let left = Arc::new(AtomicU8::new(Left::HELD));
	first.orphan(node.me(), &room, Box::new(Left(left.clone())));
	drop(first);

	node.release_orphans();
	assert_eq!(left.load(Ordering::SeqCst), Left::LOST);
	assert_eq!(
		node.poll_forward(3, None, &other, &kio::Waiter::noop()),
		Poll::Ready(Some(Via::Route { node: node.me() }))
	);
}

/// A claim another session takes over keeps its showing, and one shown again after the
/// node let go of it gets a new one, so the origin never retires the new copies with the
/// old.
#[test]
fn a_claim_shown_again_is_a_new_showing() {
	let lifecycle = |stream: &Stream| {
		let serves = serves(stream);
		let [
			Output::Serve {
				origin,
				path,
				identity,
				served,
			},
		] = serves.as_slice()
		else {
			panic!("one claim to serve: {serves:?}");
		};
		stream.serving(*origin, &(path.clone(), identity.clone()), true);
		served.lifecycle
	};
	let (node, clock) = node();
	let room = cast("room");
	let first = publisher(&node, 1);
	announce(&first, &room, live(0));
	let shown = lifecycle(&first);
	let left = Arc::new(AtomicU8::new(Left::HELD));
	first.orphan(node.me(), &room, Box::new(Left(left.clone())));
	drop(first);

	let second = publisher(&node, 2);
	announce(&second, &room, live(0));
	assert_eq!(lifecycle(&second), shown, "taken over, not shown again");
	assert_eq!(left.load(Ordering::SeqCst), Left::MOVED);
	let left = Arc::new(AtomicU8::new(Left::HELD));
	second.orphan(node.me(), &room, Box::new(Left(left.clone())));
	drop(second);
	expire(&node, &clock);
	assert_eq!(left.load(Ordering::SeqCst), Left::LOST);

	let third = publisher(&node, 3);
	announce(&third, &room, live(0));
	assert_ne!(lifecycle(&third), shown, "shown again after the node let go");
}

/// A mount is a key of its own on the session: it is told what it asks for, never asks
/// the peer itself however much its session does, and closing the session closes it too.
#[test]
fn a_mount_asks_on_its_own_key() {
	let (node, _clock) = node();
	node.own(Filing::default(), cast("a/x"), live(0));
	node.own(Filing::default(), cast("b/y"), live(0));
	let session = publisher(&node, 1);
	let mount = session.mount().unwrap();
	let ask = Edit {
		remove: Vec::new(),
		add: vec![Path::new("b").unwrap()],
	};
	mount.recv(Msg::Ask(ask)).unwrap();
	mount.flush();
	let sent: Vec<Msg> = std::iter::from_fn(|| mount.try_wire()).collect();
	assert!(!sent.iter().any(|msg| matches!(msg, Msg::Ask(_))), "{sent:?}");
	let mounted: Vec<_> = (sent.into_iter())
		.filter_map(|msg| match msg {
			Msg::Announce { changes } => Some(changes),
			_ => None,
		})
		.flatten()
		.map(|((path, _), change)| (path.to_string(), matches!(change, Change::Live(_))))
		.collect();
	assert_eq!(mounted, [("b/y".to_string(), true)]);
	assert!(told(&session).is_empty());

	drop(session);
	node.own(Filing::default(), cast("b/z"), live(0));
	assert!(told(&mount).is_empty(), "the mount closed with its session");
}

/// A session that is leaving is queued nothing more, and loses what was queued.
#[test]
fn a_muted_session_is_sent_nothing() {
	let (node, _clock) = node();
	let viewer = viewer(&node, 1);
	node.own(Filing::default(), cast("a"), live(0));
	viewer.mute();
	assert!(viewer.try_wire().is_none(), "what was queued is dropped");
	node.own(Filing::default(), cast("b"), live(0));
	assert!(viewer.try_wire().is_none(), "nothing more is queued");
}

/// A request from a session still goes nowhere back to it once another session closes.
#[test]
fn a_closed_session_leaves_the_others_requests_alone() {
	let (node, _clock) = node();
	let room = cast("room");
	let publisher = publisher(&node, 1);
	announce(&publisher, &room, live(0));
	assert_eq!(confirm(&publisher), 1);
	drop(viewer(&node, 2));
	let waiter = kio::Waiter::noop();
	assert_eq!(node.poll_forward(1, None, &room, &waiter), Poll::Ready(None));
}

/// When one of two sessions serving a claim closes, the other keeps serving it as it
/// was, unchanged, and requests go to it at once.
#[test]
fn a_closed_session_leaves_the_others_slots_alone() {
	let (node, _clock) = node();
	let room = cast("room");
	let first = publisher(&node, 1);
	let second = publisher(&node, 2);
	let _viewer = viewer(&node, 3);
	announce(&first, &room, live(0));
	announce(&second, &room, live(0));
	confirm(&first);
	confirm(&second);
	drop(first);
	// The claim is restated from the second session now, which only that moves.
	let moved = serves(&second);
	assert!(
		matches!(&moved[..], [Output::Serve { served, .. }] if served.exported),
		"the second session only takes over the export: {moved:?}"
	);
	assert_eq!(
		node.poll_forward(3, None, &room, &kio::Waiter::noop()),
		Poll::Ready(Some(Via::Route { node: node.me() }))
	);
}

struct Flag(AtomicBool);

impl std::task::Wake for Flag {
	fn wake(self: Arc<Self>) {
		self.0.store(true, Ordering::SeqCst);
	}
}

impl Flag {
	fn woken(&self) -> bool {
		self.0.swap(false, Ordering::SeqCst)
	}
}

fn flag() -> (Arc<Flag>, kio::Waiter) {
	let flag = Arc::new(Flag(AtomicBool::new(false)));
	let waiter = kio::Waiter::new(std::task::Waker::from(flag.clone()));
	(flag, waiter)
}

/// A request waiting on a claim wakes when the session confirms it, and when the claim
/// changes, and not when nothing it follows does.
#[test]
fn a_waiting_request_wakes_when_its_claim_moves() {
	let (node, _clock) = node();
	let room = cast("room");
	let (flag, waiter) = flag();
	let publisher = publisher(&node, 1);
	let _viewer = viewer(&node, 2);
	announce(&publisher, &room, live(0));
	assert!(node.poll_forward(2, None, &room, &waiter).is_pending());
	publisher.flush();
	assert!(!flag.woken(), "nothing changed");
	assert_eq!(confirm(&publisher), 1);
	assert!(flag.woken(), "the session serves the claim");

	assert!(node.poll_forward(2, None, &cast("other"), &waiter).is_ready());
	let hall = cast("hall");
	announce(&publisher, &hall, live(0));
	assert!(node.poll_forward(2, None, &hall, &waiter).is_pending());
	flag.woken();
	announce(&publisher, &hall, Change::Ended);
	assert!(flag.woken(), "the claim went");
	assert_eq!(node.poll_forward(2, None, &hall, &waiter), Poll::Ready(None));
}

/// Between a peer's `recv` bringing in a better route and its `flush` creating the new
/// session's lane slot, a concurrent request for the already-shown claim must wait for the
/// flush rather than fail `Unroutable`.
#[test]
fn a_request_waits_for_a_new_session_to_flush_into_lanes() {
	let (node, _clock) = node();
	let room = cast("room");
	let far = id(9);
	let route = |via: u64, cost| Msg::Route {
		origin: far,
		offer: Some(Offer {
			path: [
				Hop { node: far, session: 0 },
				Hop {
					node: id(via),
					session: 1,
				},
			]
			.into(),
			draining: false,
			priority: i8::MAX,
			cost,
			marked: false,
		}),
	};
	let claims = Msg::Claims {
		origin: far,
		changes: vec![(room.clone(), live(0))],
		floor: 1,
	};
	let viewer = viewer(&node, 5);
	let slow = node.connect(1, port(Role::Routing(id(7)))).unwrap();
	slow.recv(Msg::Edited).unwrap();
	slow.recv(route(7, 5)).unwrap();
	slow.recv(claims.clone()).unwrap();
	slow.flush();
	assert_eq!(confirm(&slow), 1);
	assert_eq!(told(&viewer), [("room".to_string(), true)]);

	// A cheaper peer's messages land in the router before its flush updates `lanes`.
	let fast = node.connect(2, port(Role::Routing(id(8)))).unwrap();
	fast.recv(Msg::Edited).unwrap();
	fast.recv(route(8, 1)).unwrap();
	fast.recv(claims).unwrap();
	let (flag, waiter) = flag();
	assert!(node.poll_forward(5, Some(far), &room, &waiter).is_pending());
	assert!(node.poll_forward(5, None, &room, &waiter).is_pending());

	fast.flush();
	assert!(flag.woken(), "flush updated lanes");
	assert!(node.poll_forward(5, Some(far), &room, &waiter).is_pending());
	assert_eq!(confirm(&fast), 1);
	assert_eq!(
		node.poll_forward(5, Some(far), &room, &waiter),
		Poll::Ready(Some(Via::Route { node: far }))
	);
	assert_eq!(
		node.poll_forward(5, None, &room, &waiter),
		Poll::Ready(Some(Via::Route { node: far }))
	);
}

/// A request from the only neighbour whose copy holds a claim fails once every route to the
/// claim's node leads back to that neighbour, whichever route is cheaper: nothing else will
/// ever hold the claim.
#[test]
fn a_request_from_the_only_holder_fails_once_only_its_route_is_left() {
	for (asker_cost, reopened_cost) in [(2, 1), (1, 2)] {
		let (node, _clock) = node();
		let room = cast("room");
		let far = id(9);
		let route = |via: u64, cost| Msg::Route {
			origin: far,
			offer: Some(Offer {
				path: [
					Hop { node: far, session: 0 },
					Hop {
						node: id(via),
						session: 1,
					},
				]
				.into(),
				draining: false,
				priority: i8::MAX,
				cost,
				marked: false,
			}),
		};
		let asker = node.connect(1, port(Role::Routing(id(7)))).unwrap();
		asker.recv(Msg::Edited).unwrap();
		asker.recv(route(7, asker_cost)).unwrap();
		asker
			.recv(Msg::Claims {
				origin: far,
				changes: vec![(room.clone(), live(0))],
				floor: 1,
			})
			.unwrap();
		asker.flush();
		confirm(&asker);
		assert_eq!(
			node.poll_forward(1, Some(far), &room, &kio::Waiter::noop()),
			Poll::Ready(None)
		);

		let reopened = node.connect(2, port(Role::Routing(id(8)))).unwrap();
		reopened.recv(Msg::Edited).unwrap();
		reopened.recv(route(8, reopened_cost)).unwrap();
		reopened.flush();
		let (flag, waiter) = flag();
		assert!(node.poll_forward(1, Some(far), &room, &waiter).is_pending());

		drop(reopened);
		assert!(flag.woken(), "the other route went");
		assert_eq!(node.poll_forward(1, Some(far), &room, &waiter), Poll::Ready(None));
	}
}

/// A copy its publisher withdraws as another session's copy shows the claim again at
/// once still ends, though it waits for that session to serve the claim: the wait keeps
/// why it is leaving.
#[test]
fn a_withdrawn_copy_waiting_on_another_session_still_ends() {
	let (node, _clock) = node();
	let room = cast("room");
	let first = publisher(&node, 1);
	announce(&first, &room, live(0));
	assert_eq!(confirm(&first), 1);
	let second = publisher(&node, 2);

	// Taken in together: the reader ends the claim and shows it again in one flush.
	first
		.recv(Msg::Announce {
			changes: vec![(room.clone(), Change::Ended)],
		})
		.unwrap();
	announce(&second, &room, live(0));
	let handed = serves(&second);
	assert!(matches!(handed.as_slice(), [Output::Serve { .. }]), "{handed:?}");
	assert_eq!(serves(&first), [], "kept until the other session serves it");

	second.serving(node.me(), &room, true);
	let unserved = serves(&first);
	assert!(
		matches!(
			unserved.as_slice(),
			[Output::Unserve {
				gone: Gone::Withdrawn,
				..
			}]
		),
		"{unserved:?}"
	);
}

#[test]
fn stats_callbacks_run_outside_the_node_lock() {
	struct Reentrant {
		node: Node,
		looped: std::sync::atomic::AtomicU64,
		changed: std::sync::atomic::AtomicU64,
	}

	impl crate::route::Stats for Reentrant {
		fn refuse_looped(&self, count: u64) {
			let _ = self.node.me();
			self.looped.fetch_add(count, Ordering::Relaxed);
		}

		fn route_changed(&self, rewritten: u64) {
			let _ = self.node.me();
			self.changed.fetch_add(1 + rewritten, Ordering::Relaxed);
		}
	}

	let (node, _clock) = node();
	let stats = Arc::new(Reentrant {
		node: node.clone(),
		looped: std::sync::atomic::AtomicU64::new(0),
		changed: std::sync::atomic::AtomicU64::new(0),
	});
	let relay = node
		.connect(1, port(Role::Routing(id(7))))
		.unwrap()
		.with_stats(stats.clone());
	relay.recv(Msg::Edited).unwrap();

	// Valid route triggers `route_changed` during flush.
	let far = id(9);
	relay
		.recv(Msg::Route {
			origin: far,
			offer: Some(Offer {
				path: vec![
					Hop { node: far, session: 0 },
					Hop {
						node: id(7),
						session: 2,
					},
				]
				.into(),
				draining: false,
				priority: i8::MAX,
				cost: 2,
				marked: false,
			}),
		})
		.unwrap();
	relay.flush();
	assert!(stats.changed.load(Ordering::Relaxed) >= 1);

	// Looped claim chain mentioning `node.me().relay` triggers `refuse_looped` during `note`.
	let scoped = publisher(&node, 2).with_stats(stats.clone());
	announce(
		&scoped,
		&cast("looped"),
		Change::Live(Claim {
			item: Attr { epoch: 0, above: 0 },
			cost: 0,
			priority: i8::MAX,
			draining: false,
			unavailable: false,
			chain: vec![node.me().relay],
			marked: false,
		}),
	);
	assert!(stats.looped.load(Ordering::Relaxed) >= 1);
}

#[test]
fn stats_observers_drop_outside_the_node_lock() {
	struct Reentrant {
		node: Node,
		dropped: Arc<std::sync::atomic::AtomicU64>,
	}

	impl crate::route::Stats for Reentrant {
		fn refuse_looped(&self, _: u64) {}
		fn route_changed(&self, _: u64) {}
	}

	impl Drop for Reentrant {
		fn drop(&mut self) {
			let _ = self.node.me();
			self.dropped.fetch_add(1, Ordering::Relaxed);
		}
	}

	let (node, _clock) = node();
	let dropped = Arc::new(std::sync::atomic::AtomicU64::new(0));
	let observer = || {
		Arc::new(Reentrant {
			node: node.clone(),
			dropped: dropped.clone(),
		})
	};
	// The stream holds the only reference, so replacing it and dropping the stream each
	// drop an observer whose destructor locks the node.
	let relay = node
		.connect(1, port(Role::Routing(id(7))))
		.unwrap()
		.with_stats(observer())
		.with_stats(observer());
	assert_eq!(dropped.load(Ordering::Relaxed), 1);
	drop(relay);
	assert_eq!(dropped.load(Ordering::Relaxed), 2);
}

/// A routing neighbour asking for the whole tree, synced and ready to receive `Msg::Claims`.
fn routing_peer(node: &Node, tag: u64, peer_id: u64) -> Stream {
	let stream = node.connect(tag, port(Role::Routing(id(peer_id)))).unwrap();
	let ask = Edit {
		remove: Vec::new(),
		add: vec![Path::empty()],
	};
	stream.recv(Msg::Ask(ask)).unwrap();
	stream.flush();
	// Drain initial Ask/Edited/Synced.
	while stream.try_wire().is_some() {}
	stream
}

/// Every `Msg::Claims` queued for a routing neighbour: `(origin, change_count, floor)`.
fn claim_batches(stream: &Stream) -> Vec<(NodeName, usize, crate::route::Rev)> {
	std::iter::from_fn(|| stream.try_wire())
		.filter_map(|msg| match msg {
			Msg::Claims { origin, changes, floor } => Some((origin, changes.len(), floor)),
			_ => None,
		})
		.collect()
}

/// An overlong (`MAX_HOPS`) claim in `own_batch` only withdraws or drops itself and never
/// rejects valid sibling claims in the same batch.
#[test]
fn own_batch_overlong_claim_only_affects_itself() {
	let (node, _clock) = node();
	let peer = routing_peer(&node, 1, 2);
	let me = node.me();

	let bad = cast("bad");
	let good = cast("good");
	let never = cast("never");

	node.own(Filing::default(), bad.clone(), live(0));
	assert_eq!(claim_batches(&peer), vec![(me, 1, 1)]);

	let overlong = Change::Live(Claim {
		item: Attr { epoch: 0, above: 0 },
		cost: 0,
		priority: i8::MAX,
		draining: false,
		unavailable: false,
		chain: (10..10 + crate::route::MAX_HOPS as u64)
			.map(|n| Id::new(n).unwrap())
			.collect(),
		marked: false,
	});
	node.own_batch([
		(Filing::default(), bad.clone(), overlong.clone()),
		(Filing::default(), good.clone(), live(0)),
		(Filing::default(), never, overlong),
	]);

	let msgs: Vec<_> = std::iter::from_fn(|| peer.try_wire())
		.filter_map(|msg| match msg {
			Msg::Claims { origin, changes, floor } => Some((origin, changes, floor)),
			_ => None,
		})
		.collect();
	assert_eq!(msgs.len(), 1);
	let (origin, changes, floor) = &msgs[0];
	assert_eq!(*origin, me);
	assert_eq!(*floor, 2);
	assert_eq!(changes.len(), 2);
	assert!(changes.iter().any(|(b, c)| *b == good && matches!(c, Change::Live(_))));
	assert!(changes.iter().any(|(b, c)| *b == bad && *c == Change::Lost));
}

/// Ending a claim under `me` whose `withdraw` holds a stale copy queued under `me_marked`
/// in the same `restate_batch` withdraws the copy rather than republishing it as live. Both
/// came from a peer, since what a client gave stands until it ends it.
#[test]
fn restate_batch_does_not_republish_copy_held_by_withdraw() {
	let (node, _clock) = node();
	let peer = routing_peer(&node, 1, 2);
	let me = node.me();
	let me_marked = NodeName { marked: true, ..me };
	let [unmarked, marked] = [false, true].map(|marked| Filing { marked, remote: true });

	let identity: Identity = "x".parse().unwrap();
	let root: Broadcast = (Path::new("live").unwrap(), identity.clone());
	let copy: Broadcast = (Path::new("live/sub").unwrap(), identity);
	let claim = |above: u64, cost: u64| {
		Change::Live(Claim {
			item: Attr { epoch: 0, above },
			cost,
			priority: 0,
			draining: false,
			unavailable: false,
			chain: vec![Id::new(50).unwrap()],
			marked: false,
		})
	};

	node.own_batch([
		(unmarked, root.clone(), claim(0, 1)),
		(marked, copy.clone(), claim(1, 1)),
	]);
	let _ = claim_batches(&peer);

	// Ending `root` on `me` holds `copy` on `me_marked` via `withdraw`; the queued cost
	// update for `copy` in the same batch must not resurrect it as `Live`.
	node.own_batch([
		(unmarked, root.clone(), Change::Ended),
		(marked, copy.clone(), claim(1, 5)),
	]);

	let msgs: Vec<_> = std::iter::from_fn(|| peer.try_wire())
		.filter_map(|msg| match msg {
			Msg::Claims { origin, changes, .. } => Some((origin, changes)),
			_ => None,
		})
		.collect();
	assert_eq!(msgs.len(), 2);
	assert_eq!(msgs[0].0, me);
	assert!(msgs[0].1.iter().any(|(b, c)| *b == root && *c == Change::Ended));
	assert_eq!(msgs[1].0, me_marked);
	assert!(msgs[1].1.iter().any(|(b, c)| *b == copy && *c == Change::Ended));
	assert!(
		!msgs[1]
			.1
			.iter()
			.any(|(b, c)| *b == copy && matches!(c, Change::Live(_)))
	);
}

/// Moving A from unmarked to marked and B from marked to unmarked in one batch preserves
/// arrival-before-departure across three floors: `me` adds B, `me_marked` adds A and
/// removes B, then `me` removes A.
#[test]
fn own_batch_opposite_direction_moves_preserve_arrival_before_departure() {
	let (node, _clock) = node();
	let peer = routing_peer(&node, 1, 2);
	let me = node.me();
	let me_marked = NodeName { marked: true, ..me };

	let a = cast("a");
	let b = cast("b");
	node.own_batch([(Filing::default(), a.clone(), live(0)), (MARKED, b.clone(), live(0))]);
	let _ = claim_batches(&peer);

	node.own_batch([(MARKED, a.clone(), live(0)), (Filing::default(), b.clone(), live(0))]);

	let msgs: Vec<_> = std::iter::from_fn(|| peer.try_wire())
		.filter_map(|msg| match msg {
			Msg::Claims { origin, changes, .. } => Some((origin, changes)),
			_ => None,
		})
		.collect();
	assert_eq!(msgs.len(), 3);
	assert_eq!(msgs[0].0, me);
	assert_eq!(msgs[0].1.len(), 1);
	assert!(msgs[0].1.iter().any(|(x, c)| *x == b && matches!(c, Change::Live(_))));

	assert_eq!(msgs[1].0, me_marked);
	assert_eq!(msgs[1].1.len(), 2);
	assert!(msgs[1].1.iter().any(|(x, c)| *x == a && matches!(c, Change::Live(_))));
	assert!(msgs[1].1.iter().any(|(x, c)| *x == b && *c == Change::Lost));

	assert_eq!(msgs[2].0, me);
	assert_eq!(msgs[2].1.len(), 1);
	assert!(msgs[2].1.iter().any(|(x, c)| *x == a && *c == Change::Lost));
}

/// A slow peer cannot replay both sides of every swap. It gets the final two
/// revisions, with no history of the short-lived broadcasts in between.
#[test]
fn unread_opposite_direction_moves_converge_at_the_latest_floors() {
	let (node, _clock) = node();
	let mut mirror = Mirror::routing(&node, 1, 2);
	let mut a = cast("a");
	let mut b = cast("b");
	let publish = |a: &Broadcast, b: &Broadcast| {
		node.own_batch([(Filing::default(), a.clone(), live(0)), (MARKED, b.clone(), live(0))]);
	};
	publish(&a, &b);
	mirror.read_all();
	for i in 0..=2 * RAW {
		let fleeting = cast(&format!("fleeting/{i}"));
		node.own(Filing::default(), fleeting.clone(), live(0));
		node.own(Filing::default(), fleeting, Change::Ended);
		std::mem::swap(&mut a, &mut b);
		publish(&a, &b);
	}
	// Two origins with one arrival and one withdrawal each.
	assert_eq!(mirror.stream.pending(), 6);
	mirror.read(2);
	assert!(mirror.stream.try_wire().is_none());
	let me = node.me();
	let state = node.lock();
	for origin in [me, NodeName { marked: true, ..me }] {
		let (floor, claims) = state.router.own_as(origin);
		assert!(mirror.router.copies().contains(&(origin, floor, &claims)));
	}
}

/// splitmix64, so every run builds the same churn.
struct Rng(u64);

impl Rng {
	fn next(&mut self) -> u64 {
		self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
		let mut z = self.0;
		z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
		z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
		z ^ (z >> 31)
	}

	fn below(&mut self, n: u64) -> u64 {
		self.next() % n
	}
}

/// The neighbour's end of a session with `node`: its own router, which checks everything
/// it reads, asking `node` for everything as `role` does from its side.
struct Mirror {
	stream: Stream,
	router: Router<Key, Identity, Attr>,
	/// How many closed sessions, draining routes, and route ends it read.
	dead: usize,
	draining: usize,
	ended: usize,
}

impl Mirror {
	/// The key `node` files under at the neighbour.
	const NODE: Key = 0;

	/// `node`'s session with the neighbour named `peer_id`, `ours` as `node` sees it and
	/// `theirs` as the neighbour sees `node`.
	fn new(node: &Node, tag: u64, peer_id: u64, ours: Role, theirs: Role) -> Self {
		let stream = node.connect(tag, port(ours)).unwrap();
		let mut router = Router::new(id(peer_id), relay::debounce(relay::HOP));
		router.clock(node.lock().clock.now());
		router.connect(Self::NODE, port(theirs)).unwrap();
		let mirror = Self {
			stream,
			router,
			dead: 0,
			draining: 0,
			ended: 0,
		};
		mirror.ask();
		mirror
	}

	/// A routing neighbour asking for the whole tree.
	fn routing(node: &Node, tag: u64, peer_id: u64) -> Self {
		Self::new(node, tag, peer_id, Role::Routing(id(peer_id)), Role::Routing(node.me()))
	}

	/// A scoped neighbour asking for everything, and asked for nothing.
	fn scoped(node: &Node, tag: u64, peer_id: u64) -> Self {
		Self::new(
			node,
			tag,
			peer_id,
			Role::Scoped(Vec::new()),
			Role::Scoped(vec![Path::empty()]),
		)
	}

	/// What the neighbour asks `node` for reaches it.
	fn ask(&self) {
		let mut router = self.router.clone();
		for (_, msg) in router.drain() {
			if matches!(msg, Msg::Ask(_)) {
				self.stream.recv(msg).unwrap();
			}
		}
		self.stream.flush();
	}

	/// The neighbour reads up to `count` messages `node` sent it, each of which it must take.
	fn read(&mut self, count: usize) {
		for _ in 0..count {
			let Some(msg) = self.stream.try_wire() else {
				return;
			};
			match &msg {
				Msg::Dead { .. } => self.dead += 1,
				Msg::Drain { .. } => panic!("a GOAWAY is its session's alone, and names no node"),
				Msg::Route { offer: Some(offer), .. } if offer.draining => self.draining += 1,
				Msg::Route { offer: None, .. } => self.ended += 1,
				_ => {}
			}
			if let Err(err) = self.router.recv(Self::NODE, msg.clone()) {
				panic!("the neighbour refused {msg:?}: {err}");
			}
			// What it says back never reaches `node`: only its first ask matters here.
			self.router.drain();
		}
	}

	fn read_all(&mut self) {
		self.read(usize::MAX);
	}
}

/// Change a random handful of `names`, filed at random, as the origin's own claims.
fn churn(node: &Node, rng: &mut Rng, names: &[Broadcast], epoch: u64) {
	let batch: Vec<_> = (0..1 + rng.below(8))
		.map(|_| {
			let broadcast = names[rng.below(names.len() as u64) as usize].clone();
			let filing = match rng.below(2) {
				0 => Filing::default(),
				_ => MARKED,
			};
			let change = match rng.below(4) {
				0 => Change::Ended,
				1 => Change::Lost,
				_ => live(epoch),
			};
			(filing, broadcast, change)
		})
		.collect();
	node.own_batch(batch);
}

/// A routing neighbour that stops reading while the origin's own claims churn, moving
/// between its two identities, is left at most a delta as large as the table, and once it
/// reads, it takes every message and ends with the origin's claims.
#[test]
fn unread_routing_churn_stays_bounded_and_converges() {
	let (node, _clock) = node();
	let mut mirror = Mirror::routing(&node, 1, 2);
	mirror.read_all();
	let me = node.me();
	let me_marked = NodeName { marked: true, ..me };

	const LIVE: usize = 40;
	let names: Vec<Broadcast> = (0..LIVE).map(|i| cast(&format!("feed/{i}"))).collect();
	let mut rng = Rng(7);
	for round in 0..2_000 {
		churn(&node, &mut rng, &names, round);
		// Claims announced and withdrawn while unread are never sent.
		let fleeting: Vec<_> = (0..4).map(|i| cast(&format!("fleeting/{round}/{i}"))).collect();
		node.own_batch(fleeting.iter().map(|b| (Filing::default(), b.clone(), live(0))));
		node.own_batch(fleeting.iter().map(|b| (Filing::default(), b.clone(), Change::Ended)));
		// Each claim is pending at most once per identity, beside each identity's route.
		let pending = mirror.stream.pending();
		assert!(pending <= 2 * (LIVE + 1) + RAW, "round {round}: {pending} pending");
		// It reads nothing for a long while, then now and then a little.
		if round >= 1_000 && rng.below(10) == 0 {
			mirror.read(rng.below(4) as usize);
		}
	}
	mirror.read_all();
	let state = node.lock();
	for origin in [me, me_marked] {
		let (_, claims) = state.router.own_as(origin);
		let copies: Vec<_> = (mirror.router.copies().into_iter())
			.filter(|(id, _, _)| *id == origin)
			.map(|(_, _, items)| items.clone())
			.collect();
		assert!(!copies.is_empty(), "{origin:?}: no copy");
		for copy in copies {
			assert_eq!(copy, claims, "{origin:?}");
		}
	}
}

/// A scoped neighbour that stops reading while the origin's own claims churn is left at
/// most a delta as large as the table, and once it reads, it shows what the origin does.
#[test]
fn unread_scoped_churn_stays_bounded_and_converges() {
	let (node, _clock) = node();
	let mut mirror = Mirror::scoped(&node, 1, 2);
	mirror.read_all();

	const LIVE: usize = 40;
	let names: Vec<Broadcast> = (0..LIVE).map(|i| cast(&format!("feed/{i}"))).collect();
	let mut rng = Rng(11);
	for round in 0..2_000 {
		churn(&node, &mut rng, &names, round);
		let fleeting: Vec<_> = (0..4).map(|i| cast(&format!("fleeting/{round}/{i}"))).collect();
		node.own_batch(fleeting.iter().map(|b| (Filing::default(), b.clone(), live(0))));
		node.own_batch(fleeting.iter().map(|b| (Filing::default(), b.clone(), Change::Ended)));
		let pending = mirror.stream.pending();
		assert!(pending <= LIVE + RAW, "round {round}: {pending} pending");
		if round >= 1_000 && rng.below(10) == 0 {
			mirror.read(rng.below(4) as usize);
		}
	}
	mirror.read_all();
	let state = node.lock();
	let shown = |shown: &BTreeMap<(Identity, Path), crate::route::Shown<Attr>>| -> BTreeMap<_, _> {
		(shown.iter())
			.map(|(key, shown)| (key.clone(), shown.item.clone()))
			.collect()
	};
	assert_eq!(shown(mirror.router.shown()), shown(state.router.shown()));
}

fn pump((near, away): &(Stream, Stream)) {
	loop {
		let mut moved = false;
		while let Some(msg) = away.try_wire() {
			near.recv(msg).unwrap();
			moved = true;
		}
		near.flush();
		while let Some(msg) = near.try_wire() {
			away.recv(msg).unwrap();
			moved = true;
		}
		away.flush();
		if !moved {
			break;
		}
	}
}

/// Each relay goes away before its first route reaches the slow neighbour.
#[test]
fn unread_routing_departed_relays_leave_no_notices() {
	let (node, clock) = node();
	let mut mirror = Mirror::routing(&node, 1, 2);
	mirror.read_all();
	for relay in 3..(3 + 3 * RAW as u64) {
		let far = Node::new(id(relay), true, clock.clone());
		far.own_batch([(Filing::default(), cast("feed"), live(relay))]);
		let near = node.connect(relay, port(Role::Routing(far.me()))).unwrap();
		let away = far.connect(relay, port(Role::Routing(node.me()))).unwrap();
		let session = (near, away);
		pump(&session);
		session.0.goaway();
		pump(&session);
		drop(session);
	}
	let pending = mirror.stream.pending();
	assert!(pending <= RAW, "{pending} pending with no live relays");
	mirror.read_all();
}

/// A routing neighbour that stops reading while a neighbour behind this node reconnects
/// and churns its claims is left a bounded delta: no closed session it never held a route
/// through, and once it reads, it takes every message and ends with
/// the far node's claims.
#[test]
fn unread_routing_neighbour_reconnect_churn_stays_bounded() {
	let clock = Deadlines::new(Instant::now());
	let node = Node::new(id(1), true, clock.clone());
	let far = Node::new(id(3), true, clock);
	let mut mirror = Mirror::routing(&node, 1, 2);
	mirror.read_all();

	// One session between `node` and `far`, pumped both ways until quiet.
	let link = |tag: u64| {
		let near = node.connect(tag, port(Role::Routing(id(3)))).unwrap();
		let away = far.connect(tag, port(Role::Routing(id(1)))).unwrap();
		(near, away)
	};

	// Each copy the neighbour holds of the far node's claims matches them.
	let converged = |mirror: &Mirror| {
		let far_id = far.me();
		let state = far.lock();
		for origin in [far_id, NodeName { marked: true, ..far_id }] {
			let (_, claims) = state.router.own_as(origin);
			let copies: Vec<_> = (mirror.router.copies().into_iter())
				.filter(|(id, _, _)| *id == origin)
				.map(|(_, _, items)| items.clone())
				.collect();
			assert!(claims.is_empty() || !copies.is_empty(), "{origin:?}: no copy");
			for copy in copies {
				assert_eq!(copy, claims, "{origin:?}");
			}
		}
	};

	const LIVE: usize = 20;
	let names: Vec<Broadcast> = (0..LIVE).map(|i| cast(&format!("far/{i}"))).collect();
	let mut rng = Rng(13);
	let mut session = link(100);
	pump(&session);
	for round in 0..600 {
		churn(&far, &mut rng, &names, round);
		pump(&session);
		match rng.below(6) {
			// The session closes, naming its hop dead to the neighbour, and opens anew.
			0 => {
				drop(session);
				session = link(101 + round);
				pump(&session);
			}
			1 => {
				session.0.goaway();
				pump(&session);
			}
			_ => {}
		}
		// The far node's two identities, each a route and its claims, and a notice or two.
		let pending = mirror.stream.pending();
		assert!(pending <= 2 * (LIVE + 1) + 4 + RAW, "round {round}: {pending} pending");
		// It reads nothing for a while, then a little now and then, then keeps up only
		// at times, so what is queued is sent now as queued and now coalesced.
		match round {
			..150 => {}
			150..300 if rng.below(8) == 0 => mirror.read(rng.below(6) as usize),
			150..300 => {}
			_ if rng.below(3) == 0 => {
				mirror.read_all();
				converged(&mirror);
			}
			_ => {}
		}
	}
	mirror.read_all();
	assert!(
		mirror.dead > 0 && mirror.draining > 0 && mirror.ended > 0,
		"{} closed sessions, {} draining routes, {} route ends",
		mirror.dead,
		mirror.draining,
		mirror.ended
	);
	converged(&mirror);
}

#[test]
fn independent_watches_share_split_horizon() {
	let (node, _) = node();
	let first = viewer(&node, 1);
	let sending = publisher(&node, 1);
	let second = viewer(&node, 1);
	let other = viewer(&node, 2);
	announce(&sending, &cast("a"), live(1));
	assert!(told(&first).is_empty());
	assert!(told(&second).is_empty());
	assert_eq!(told(&other), [("a".into(), true)]);
	first.finished();
	assert_eq!(
		node.poll_forward(1, None, &cast("a"), &kio::Waiter::noop()),
		Poll::Ready(None)
	);
	drop(first);
	announce(&sending, &cast("b"), live(2));
	assert!(told(&second).is_empty());
	assert_eq!(told(&other), [("b".into(), true)]);
	assert_eq!(
		node.poll_forward(1, None, &cast("b"), &kio::Waiter::noop()),
		Poll::Ready(None)
	);
	// Even when every watch on that session has closed, its retained claims
	// must not be echoed as unavailable to a new watch on the same session.
	drop(second);
	drop(sending);
	let reopened = viewer(&node, 1);
	assert!(told(&reopened).is_empty());
}

/// A peer that finishes what it says loses what it gave, orphans aside, and is still told what
/// it asked for on the same key: never its own claims, and moved with a later grant change.
#[test]
fn a_finished_peer_is_still_answered() {
	let (node, _) = node();
	let peer = publisher(&node, 1);
	let add = vec![Path::empty()];
	peer.recv(Msg::Ask(Edit {
		remove: Vec::new(),
		add,
	}))
	.unwrap();
	let other = publisher(&node, 2);
	let reader = viewer(&node, 3);
	announce(&other, &cast("theirs"), live(1));
	announce(&peer, &cast("kept"), live(1));
	announce(&peer, &cast("gone"), live(1));
	assert_eq!(told(&peer), [("theirs".into(), true)]);
	assert_eq!(told(&reader).len(), 3);
	assert_eq!(confirm(&peer), 2);
	announce(&peer, &cast("unserved"), live(1));

	let how = Arc::new(AtomicU8::new(Left::HELD));
	peer.orphan(node.me(), &cast("kept"), Box::new(Left(how.clone())));
	peer.retract();
	assert!(serves(&peer).is_empty(), "it serves nothing more");
	assert!(told(&peer).is_empty(), "nothing it holds changed");
	let changes = vec![(cast("gone"), live(2))];
	assert!(peer.recv(Msg::Announce { changes }).is_err());

	// Another session takes over what it left behind, which it is now told of.
	announce(&other, &cast("kept"), live(1));
	confirm(&other);
	assert_eq!(how.load(Ordering::Relaxed), Left::MOVED);
	announce(&other, &cast("later"), live(1));
	assert_eq!(told(&peer), [("kept".into(), true), ("later".into(), true)]);

	// A narrowed grant ends what it no longer shows.
	peer.reshape(Edit {
		remove: vec![Path::empty()],
		add: vec![Path::new("later").unwrap()],
	})
	.unwrap();
	assert_eq!(told(&peer), [("kept".into(), false), ("theirs".into(), false)]);
}

/// Where claims are filed for the reshape differential: the prefixes it moves between, the
/// boundaries between them, a hidden path, and subtrees both sides of a move keep.
const RESHAPED: &[&str] = &[
	"",
	"a",
	"a/live",
	"a/live/x",
	"a/live/x/y",
	"a/.h",
	"a/.h/z",
	"a/other",
	"b",
	"b/c",
];

/// The sets of prefixes the reader moves between, each one a reader may ask for at once.
const ASKS: &[&[&str]] = &[
	&[""],
	&["a"],
	&["a/live"],
	&["a/live/x", "a/other"],
	&["a/.h", "a/live"],
	&["a", "b"],
	&["a/live", "b/c"],
	&["b"],
	&[],
];

/// What a peer asks for is resolved as it reads, a bounded part at a time, however much there is:
/// a peer that reads nothing leaves the rest unresolved.
#[test]
fn an_unread_ask_queues_nothing_but_its_marker() {
	let (node, _) = node();
	let claims = (0..300).map(|i| (Filing::default(), cast(&format!("a/{i}")), live(0)));
	node.own_batch(claims);
	let reader = viewer(&node, 1);
	assert_eq!(reader.pending(), 1, "the marker");
	assert_eq!(reader.try_wire(), Some(Msg::Edited));
	assert!(reader.try_wire().is_some());
	assert!(reader.pending() < 2 * RAW, "{} queued", reader.pending());
	assert_eq!(told(&reader).len(), 299);
	assert_eq!(reader.pending(), 0);
}

/// Changes that never stop, the peer's own among them, cannot hold back what it asked for.
#[test]
fn an_ask_is_answered_under_constant_change() {
	let polled = |stream: &Stream| match stream.poll_wire(&kio::Waiter::noop()) {
		Poll::Ready(msg) => Some(msg),
		Poll::Pending => None,
	};
	let ways: [fn(&Stream) -> Option<Msg>; 2] = [polled, Stream::try_wire];
	for next in ways {
		let (node, _) = node();
		node.own_batch((0..40).map(|i| (Filing::default(), cast(&format!("a/{i}")), live(0))));
		let reader = publisher(&node, 1);
		let ask = Edit {
			remove: Vec::new(),
			add: vec![Path::empty()],
		};
		reader.recv(Msg::Ask(ask)).unwrap();
		node.lock().queues[&reader.key].lock().step = Some(4);
		let mut held = BTreeSet::new();
		for read in 1.. {
			// More changes than it reads.
			for i in 0..2 {
				node.own(Filing::default(), cast(&format!("a/{i}")), live(read));
			}
			announce(&reader, &cast("own"), live(read));
			match next(&reader).expect("always more to read") {
				Msg::Announce { changes } => held.extend(changes.into_iter().map(|((path, _), _)| path)),
				Msg::Synced(_) => break,
				_ => {}
			}
			assert!(read < 200, "{} held, and no SYNCED", held.len());
		}
		assert_eq!(held.len(), 40);
	}
}

/// A request that finds a claim its session handed over but has yet to flush waits for the flush
/// to have it served, rather than be told nothing holds the claim.
#[test]
fn a_request_for_an_unflushed_claim_waits() {
	let (node, _) = node();
	let room = cast("room");
	let giver = publisher(&node, 1);
	let changes = vec![(room.clone(), live(0))];
	giver.recv(Msg::Announce { changes }).unwrap();
	let (woken, waiter) = flag();
	assert!(node.poll_forward(2, None, &room, &waiter).is_pending());
	giver.flush();
	assert!(woken.woken());
	assert_eq!(confirm(&giver), 1);
	assert!(matches!(
		node.poll_forward(2, None, &room, &waiter),
		Poll::Ready(Some(_))
	));
}

/// A claim above several of a peer's prefixes counts once for each, as soon as the node holds it,
/// though the peer reads nothing.
#[test]
fn claims_above_a_prefix_count_unread() {
	let (node, _) = node();
	let reader = node.connect(1, port(Role::Scoped(Vec::new()))).unwrap();
	let ask = Edit {
		remove: Vec::new(),
		add: (0..8).map(|i| Path::new(&format!("a/{i}")).unwrap()).collect(),
	};
	reader.recv(Msg::Ask(ask)).unwrap();
	reader.flush();
	while reader.try_wire().is_some() {}
	let (woken, waiter) = flag();
	assert!(reader.poll_broader(0, &waiter).is_pending());
	node.own(Filing::default(), cast("a"), live(0));
	assert!(woken.woken());
	assert_eq!(reader.poll_broader(0, &waiter), Poll::Ready(8));
	assert!(reader.poll_broader(8, &waiter).is_pending());
	node.own(Filing::default(), cast("a"), Change::Ended);
	assert_eq!(reader.poll_broader(8, &waiter), Poll::Ready(0));
}

/// A peer reading a stream as it arrives: what it holds, and what each marker it awaits drops.
struct Holder {
	stream: Stream,
	/// Each claim it holds, as it was last told.
	held: BTreeMap<Broadcast, Claim>,
	/// The prefixes asked for now, as the node sees them.
	asks: BTreeSet<Path>,
	/// What each `Edited` still to come drops at both sides: an edit's removed prefixes, or
	/// nothing for a reshape.
	markers: std::collections::VecDeque<Vec<Path>>,
}

impl Holder {
	fn new(node: &Node, tag: u64) -> Self {
		Self {
			stream: node.connect(tag, port(Role::Scoped(Vec::new()))).unwrap(),
			held: BTreeMap::new(),
			asks: BTreeSet::new(),
			markers: Default::default(),
		}
	}

	/// Move to asking for `next`, in place or as the peer's own edit that drops what it removes.
	fn ask(&mut self, next: &[&str], reshape: bool) {
		let next: BTreeSet<Path> = next.iter().map(|path| Path::new(path).unwrap()).collect();
		let edit = Edit {
			remove: self.asks.difference(&next).cloned().collect(),
			add: next.difference(&self.asks).cloned().collect(),
		};
		match reshape {
			true => {
				self.stream.reshape(edit).unwrap();
				self.markers.push_back(Vec::new());
			}
			false => {
				self.markers.push_back(edit.remove.clone());
				self.stream.recv(Msg::Ask(edit)).unwrap();
			}
		}
		self.stream.flush();
		self.asks = next;
	}

	/// Read up to `count` messages, each in order with the markers before it.
	fn read(&mut self, count: usize) {
		for _ in 0..count {
			let Some(msg) = self.stream.try_wire() else {
				return;
			};
			match msg {
				Msg::Edited => {
					let removed: BTreeSet<Path> = self
						.markers
						.pop_front()
						.expect("a marker answers an edit")
						.into_iter()
						.collect();
					self.held
						.retain(|(path, _), _| !crate::route::within_any(path, &removed));
				}
				Msg::Announce { changes } => {
					for (broadcast, change) in changes {
						match change {
							Change::Live(claim) => _ = self.held.insert(broadcast, claim),
							_ => assert!(self.held.remove(&broadcast).is_some(), "{broadcast:?} ends, never held"),
						}
					}
				}
				Msg::Synced(_) => {}
				msg => panic!("a scoped reader is sent {msg:?}"),
			}
		}
	}
}

/// A reader that reshapes what it asks for, in place or by its own edits, while claims churn
/// and it reads late, ends up holding exactly what a fresh reader of the same prefixes is
/// told: the stream keeps every change on its side of each marker, however it coalesces.
#[test]
fn a_reshaped_reader_holds_what_a_fresh_one_is_told() {
	for seed in 0..48 {
		let (node, clock) = node();
		let mut rng = Rng(seed);
		let identities: Vec<Identity> = ["i", "j"].map(|id| id.parse().unwrap()).to_vec();
		let mut reader = Holder::new(&node, 1);
		if rng.below(2) == 0 {
			node.lock().queues[&reader.stream.key].lock().eager = true;
		}
		// What it asks for arrives a few claims at a time, with changes and edits in between.
		node.lock().queues[&reader.stream.key].lock().step = Some(1 + rng.below(4) as usize);
		for step in 0..120 {
			match rng.below(10) {
				0..=2 => {
					let batch: Vec<_> = (0..1 + rng.below(3))
						.map(|_| {
							let path = Path::new(RESHAPED[rng.below(RESHAPED.len() as u64) as usize]).unwrap();
							let identity = identities[rng.below(2) as usize].clone();
							let change = match rng.below(5) {
								0 => Change::Ended,
								1 => Change::Lost,
								_ => live(rng.below(3)),
							};
							(Filing::default(), (path, identity), change)
						})
						.collect();
					node.own_batch(batch);
				}
				3..=4 => reader.ask(ASKS[rng.below(ASKS.len() as u64) as usize], true),
				5 => reader.ask(ASKS[rng.below(ASKS.len() as u64) as usize], false),
				6 => {
					if let Poll::Ready(Some(_)) = node.poll_deadline(None, &kio::Waiter::noop()) {
						expire(&node, &clock);
					}
				}
				_ => reader.read(rng.below(6) as usize),
			}
			if step % 20 != 19 {
				continue;
			}
			reader.read(usize::MAX);
			let mut fresh = Holder::new(&node, 2);
			let asks: Vec<&str> = reader.asks.iter().map(Path::as_str).collect();
			fresh.ask(&asks, false);
			fresh.read(usize::MAX);
			assert_eq!(reader.held, fresh.held, "seed {seed}, step {step}: asking for {asks:?}");
		}
	}
}

/// A reshape's changes stay between its marker and its SYNCED: behind everything an edit before
/// it asked for and ahead of a later one, whether the peer keeps up or its queue coalesces. What
/// changes meanwhile is told at once, inside the edit in effect.
#[test]
fn a_reshape_keeps_its_place_in_the_queue() {
	let sent = |eager: bool| {
		let (node, _) = node();
		let reader = viewer(&node, 1);
		node.lock().queues[&reader.key].lock().eager = eager;
		while reader.try_wire().is_some() {}
		node.own(Filing::default(), cast("a/x"), live(0));
		node.own(Filing::default(), cast("a/y"), live(0));
		let edit = |remove: &[&str], add: &[&str]| Edit {
			remove: remove.iter().map(|path| Path::new(path).unwrap()).collect(),
			add: add.iter().map(|path| Path::new(path).unwrap()).collect(),
		};
		// The peer's edit, still unread, then a reshape of what it asks for, then another edit.
		reader.recv(Msg::Ask(edit(&[""], &["a", "b"]))).unwrap();
		node.own(Filing::default(), cast("b/y"), live(0));
		reader.reshape(edit(&["a"], &["a/x"])).unwrap();
		node.own(Filing::default(), cast("a/x/z"), live(0));
		reader.recv(Msg::Ask(edit(&["b"], &[]))).unwrap();
		reader.flush();
		std::iter::from_fn(|| reader.try_wire())
			.flat_map(|msg| match msg {
				Msg::Announce { changes } => (changes.iter())
					.map(|((path, _), change)| format!("{path} {}", matches!(change, Change::Live(_))))
					.collect(),
				Msg::Synced(path) => vec![format!("Synced {path}")],
				msg => vec![format!("{msg:?}")],
			})
			.collect::<Vec<String>>()
	};
	let reshaped = ["Edited", "a/y false", "Synced a/x", "Edited"];
	let kept_up = [
		"a/x true",
		"a/y true",
		"Edited",
		"b/y true",
		"a/x/z true",
		"a/x true",
		"a/y true",
		"Synced a",
		"Synced b",
	];
	assert_eq!(sent(false), [&kept_up[..], &reshaped].concat());
	// Coalesced, the peer's edits retire what they drop before it was sent: what the root read
	// queued.
	let coalesced = [
		"Edited",
		"a/x/z true",
		"b/y true",
		"a/x true",
		"a/y true",
		"Synced a",
		"Synced b",
	];
	assert_eq!(sent(true), [&coalesced[..], &reshaped].concat());
}

mod turnover;

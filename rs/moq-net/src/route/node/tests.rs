use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

use super::outbox::RAW;
use super::*;
use crate::route::relay::{Edit, Hop, Offer, Role};

fn id(relay: u64) -> NodeName {
	NodeName { relay, marked: false }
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

/// The origin's own claims are told to a session that asks for them, and are never
/// handed to a session to serve: the origin's table already holds them.
#[test]
fn own_claims_are_told_and_never_served() {
	let (node, _clock) = node();
	let room = cast("room");
	node.own(Filing::default(), room.clone(), live(0));
	let viewer = viewer(&node, 1);
	assert_eq!(told(&viewer), [("room".to_string(), true)]);
	assert!(serves(&viewer).is_empty());

	node.own(Filing::default(), room, Change::Ended);
	assert_eq!(told(&viewer), [("room".to_string(), false)]);
}

/// An own claim refiled as having crossed a marked link leaves its unmarked filing, so a
/// marked neighbour stops being told it, and is told it again once filed back.
#[test]
fn an_own_claim_refiled_as_marked_is_withdrawn_from_a_marked_neighbour() {
	let (node, _clock) = node();
	let room = cast("room");
	let marked = Port {
		upstream: true,
		..port(Role::Scoped(Vec::new()))
	};
	let viewer = node.connect(1, marked).unwrap();
	let ask = Edit {
		remove: Vec::new(),
		add: vec![Path::empty()],
	};
	viewer.recv(Msg::Ask(ask)).unwrap();
	viewer.flush();
	node.own(Filing::default(), room.clone(), live(0));
	assert_eq!(told(&viewer), [("room".to_string(), true)]);
	node.own(MARKED, room.clone(), live(0));
	assert_eq!(told(&viewer), [("room".to_string(), false)]);
	node.own(Filing::default(), room, live(0));
	assert_eq!(told(&viewer), [("room".to_string(), true)]);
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

/// A claim a neighbour announces is handed back to that session to serve, naming no
/// node, since the neighbour is where requests for it go.
#[test]
fn a_claim_is_served_through_the_session_that_gave_it() {
	let (node, _clock) = node();
	let room = cast("room");
	let publisher = publisher(&node, 1);
	let viewer = viewer(&node, 2);
	announce(&publisher, &room, live(0));

	let serves = serves(&publisher);
	let [Output::Serve { path, served, .. }] = serves.as_slice() else {
		panic!("one claim to serve: {serves:?}");
	};
	assert_eq!((path, served.named, served.available), (&room.0, None, true));
	assert_eq!(told(&viewer), [("room".to_string(), true)]);
	assert!(self::serves(&viewer).is_empty(), "a viewer serves nothing");
	// It is never told back to the session it came from.
	assert!(told(&publisher).is_empty());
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

/// A request naming no node goes to the session serving the claim, once that session
/// confirmed it, and never back to the session it came from.
#[test]
fn a_request_waits_for_the_session_to_serve_the_claim() {
	let (node, _clock) = node();
	let room = cast("room");
	let waiter = kio::Waiter::noop();
	let publisher = publisher(&node, 1);
	let _viewer = viewer(&node, 2);
	announce(&publisher, &room, live(0));
	assert!(node.poll_forward(2, None, &room, &waiter).is_pending());

	assert_eq!(confirm(&publisher), 1);
	let Poll::Ready(Some(Via::Route { node: named })) = node.poll_forward(2, None, &room, &waiter) else {
		panic!("the request follows the claim");
	};
	assert_eq!(named, node.me(), "a claim adopted from an endpoint is this node's");
	assert_eq!(node.poll_forward(1, None, &room, &waiter), Poll::Ready(None));
	assert_eq!(node.poll_forward(2, None, &cast("other"), &waiter), Poll::Ready(None));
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

/// A session that closes leaves what it served as an orphan, which the node holds while
/// the reader still shows the claim and releases as lost, every copy with it, once the
/// debounce runs out.
#[test]
fn an_orphan_is_released_when_the_reader_lets_go() {
	let (node, clock) = node();
	let room = cast("room");
	let publisher = publisher(&node, 1);
	announce(&publisher, &room, live(0));
	assert_eq!(confirm(&publisher), 1);
	let left = Arc::new(AtomicU8::new(Left::HELD));
	publisher.orphan(node.me(), &room, Box::new(Left(left.clone())));
	drop(publisher);
	assert_eq!(
		left.load(Ordering::SeqCst),
		Left::HELD,
		"the reader still shows the claim"
	);

	expire(&node, &clock);
	assert_eq!(left.load(Ordering::SeqCst), Left::LOST);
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

/// A session that returns before the debounce runs out takes the claim over: the orphan
/// is released only once the new session serves it, so the origin never drops the claim.
#[test]
fn an_orphan_is_released_once_another_session_serves_the_claim() {
	let (node, _clock) = node();
	let room = cast("room");
	let first = publisher(&node, 1);
	announce(&first, &room, live(0));
	assert_eq!(confirm(&first), 1);
	let left = Arc::new(AtomicU8::new(Left::HELD));
	first.orphan(node.me(), &room, Box::new(Left(left.clone())));
	drop(first);

	let second = publisher(&node, 2);
	announce(&second, &room, live(0));
	assert_eq!(left.load(Ordering::SeqCst), Left::HELD, "nothing serves the claim yet");
	assert_eq!(confirm(&second), 1);
	assert_eq!(left.load(Ordering::SeqCst), Left::MOVED);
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

/// The origin's own copy of a claim never waits to be served, so a session refusing the
/// claim still releases the orphan another session left.
#[test]
fn an_orphan_is_released_once_every_session_refuses_the_claim() {
	let (node, _clock) = node();
	let room = cast("room");
	node.own(Filing::default(), room.clone(), live(0));
	let first = publisher(&node, 1);
	announce(&first, &room, live(0));
	assert_eq!(confirm(&first), 1);
	let left = Arc::new(AtomicU8::new(Left::HELD));
	first.orphan(node.me(), &room, Box::new(Left(left.clone())));
	drop(first);

	let second = publisher(&node, 2);
	announce(&second, &room, live(0));
	assert_eq!(left.load(Ordering::SeqCst), Left::HELD);
	second.serving(node.me(), &room, false);
	assert_eq!(left.load(Ordering::SeqCst), Left::MOVED);
}

/// A claim its publisher withdraws stops being served as ended, so the origin withdraws
/// it rather than showing it offline.
#[test]
fn a_withdrawn_claim_is_unserved_as_ended() {
	let (node, _clock) = node();
	let room = cast("room");
	let publisher = publisher(&node, 1);
	announce(&publisher, &room, live(0));
	assert_eq!(confirm(&publisher), 1);
	announce(&publisher, &room, Change::Ended);
	let serves = serves(&publisher);
	assert!(
		matches!(serves.as_slice(), [Output::Unserve { gone: Gone::Ended, .. }]),
		"{serves:?}"
	);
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

/// A neighbour that routes to a node before its claims arrive serves none of them, and is
/// handed each once its own copy holds it, though nothing changed of the claim here.
#[test]
fn a_neighbour_serves_a_claim_once_its_copy_holds_it() {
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
	let lagging = node.connect(1, port(Role::Routing(id(7)))).unwrap();
	lagging.recv(Msg::Edited).unwrap();
	let ahead = node.connect(2, port(Role::Routing(id(8)))).unwrap();
	ahead.recv(Msg::Edited).unwrap();
	lagging.recv(route(7, 1)).unwrap();
	lagging.flush();
	ahead.recv(route(8, 2)).unwrap();
	ahead.recv(claims.clone()).unwrap();
	ahead.flush();
	assert!(serves(&lagging).is_empty(), "its copy lacks the claim");
	assert_eq!(confirm(&ahead), 1);
	let waiter = kio::Waiter::noop();
	assert_eq!(
		node.poll_forward(3, Some(far), &room, &waiter),
		Poll::Ready(Some(Via::Route { node: far }))
	);

	lagging.recv(claims).unwrap();
	lagging.flush();
	assert_eq!(confirm(&lagging), 1);
}

/// The neighbour whose copy holds a claim leaves while another still routes to its node
/// with a copy that lacks it. The node keeps showing the claim available, so a request for
/// it waits for that copy rather than fail: nothing the node shows would change once the
/// copy arrives, so a request refused meanwhile would never be asked again.
#[test]
fn a_request_for_a_claim_shown_available_waits_for_a_copy_that_holds_it() {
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
	let lagging = node.connect(1, port(Role::Routing(id(7)))).unwrap();
	lagging.recv(Msg::Edited).unwrap();
	let ahead = node.connect(2, port(Role::Routing(id(8)))).unwrap();
	ahead.recv(Msg::Edited).unwrap();
	lagging.recv(route(7, 1)).unwrap();
	lagging.flush();
	ahead.recv(route(8, 2)).unwrap();
	ahead.recv(claims.clone()).unwrap();
	ahead.flush();
	assert_eq!(confirm(&ahead), 1);
	assert_eq!(told(&viewer), [("room".to_string(), true)]);

	drop(ahead);
	assert!(told(&viewer).is_empty(), "the claim still shows available");
	assert!(serves(&lagging).is_empty(), "its copy lacks the claim");
	let (flag, waiter) = flag();
	assert!(node.poll_forward(5, None, &room, &waiter).is_pending());
	assert!(node.poll_forward(5, Some(far), &room, &waiter).is_pending());

	lagging.recv(claims).unwrap();
	lagging.flush();
	assert_eq!(confirm(&lagging), 1);
	assert!(flag.woken(), "a way appeared");
	assert_eq!(
		node.poll_forward(5, None, &room, &waiter),
		Poll::Ready(Some(Via::Route { node: far }))
	);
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

/// A neighbour asks for a claim this node knows only from that neighbour's own copy,
/// though it now routes to the claim's node another way: a link to it reopened, and its
/// routes arrive before the claims behind them. The way back to the asker is none, so the
/// request waits for the new route's copy rather than fail: the asker heard the claim
/// from this node over the new route, and nothing it hears changes when that copy
/// arrives, so a request refused meanwhile would never be asked again. It waits too when
/// the asker's route is the cheaper one, since the new route still avoids the asker.
#[test]
fn a_request_from_the_only_holder_waits_for_another_copy() {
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
		let claims = Msg::Claims {
			origin: far,
			changes: vec![(room.clone(), live(0))],
			floor: 1,
		};
		let asker = node.connect(1, port(Role::Routing(id(7)))).unwrap();
		asker.recv(Msg::Edited).unwrap();
		asker.recv(route(7, asker_cost)).unwrap();
		asker.recv(claims.clone()).unwrap();
		asker.flush();
		assert_eq!(confirm(&asker), 1);
		let reopened = node.connect(2, port(Role::Routing(id(8)))).unwrap();
		reopened.recv(Msg::Edited).unwrap();
		reopened.recv(route(8, reopened_cost)).unwrap();
		reopened.flush();
		assert!(serves(&reopened).is_empty(), "its copy lacks the claim");
		let (flag, waiter) = flag();
		assert!(node.poll_forward(1, Some(far), &room, &waiter).is_pending());

		reopened.recv(claims).unwrap();
		reopened.flush();
		assert_eq!(confirm(&reopened), 1);
		assert!(flag.woken(), "a way appeared");
		assert_eq!(
			node.poll_forward(1, Some(far), &room, &waiter),
			Poll::Ready(Some(Via::Route { node: far }))
		);
	}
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

/// A request waiting for a way to a claim fails once the node no longer routes to the
/// claim's node, which shows the claim unavailable.
#[test]
fn a_request_waiting_for_a_way_fails_once_its_route_goes() {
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
	let viewer = viewer(&node, 5);
	let lagging = node.connect(1, port(Role::Routing(id(7)))).unwrap();
	lagging.recv(Msg::Edited).unwrap();
	let ahead = node.connect(2, port(Role::Routing(id(8)))).unwrap();
	ahead.recv(Msg::Edited).unwrap();
	lagging.recv(route(7, 1)).unwrap();
	lagging.flush();
	ahead.recv(route(8, 2)).unwrap();
	ahead
		.recv(Msg::Claims {
			origin: far,
			changes: vec![(room.clone(), live(0))],
			floor: 1,
		})
		.unwrap();
	ahead.flush();
	confirm(&ahead);
	drop(ahead);
	told(&viewer);
	let (flag, waiter) = flag();
	assert!(node.poll_forward(5, None, &room, &waiter).is_pending());

	lagging
		.recv(Msg::Route {
			origin: far,
			offer: None,
		})
		.unwrap();
	lagging.flush();
	assert!(flag.woken(), "the route went");
	assert_eq!(node.poll_forward(5, None, &room, &waiter), Poll::Ready(None));
	assert_eq!(node.poll_forward(5, Some(far), &room, &waiter), Poll::Ready(None));
}

/// A request waiting for a way to a claim fails once the neighbour reports a session on
/// the route's path closed: the route ends, but its copy of the claim stays known.
#[test]
fn a_request_waiting_for_a_way_fails_once_its_route_ends() {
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
	let viewer = viewer(&node, 5);
	let lagging = node.connect(1, port(Role::Routing(id(7)))).unwrap();
	lagging.recv(Msg::Edited).unwrap();
	let ahead = node.connect(2, port(Role::Routing(id(8)))).unwrap();
	ahead.recv(Msg::Edited).unwrap();
	lagging.recv(route(7, 1)).unwrap();
	lagging.flush();
	ahead.recv(route(8, 2)).unwrap();
	ahead
		.recv(Msg::Claims {
			origin: far,
			changes: vec![(room.clone(), live(0))],
			floor: 1,
		})
		.unwrap();
	ahead.flush();
	confirm(&ahead);
	drop(ahead);
	told(&viewer);
	let (flag, waiter) = flag();
	assert!(node.poll_forward(5, None, &room, &waiter).is_pending());

	lagging
		.recv(Msg::Dead {
			hop: Hop {
				node: id(7),
				session: 1,
			},
			far,
		})
		.unwrap();
	lagging.flush();
	assert!(flag.woken(), "the route ended");
	assert_eq!(node.poll_forward(5, None, &room, &waiter), Poll::Ready(None));
	assert_eq!(node.poll_forward(5, Some(far), &room, &waiter), Poll::Ready(None));
}

/// A request waiting for a way to a claim fails once a claim of better precedence outranks
/// it, as the node then shows the broadcast by that claim, which its sender asks anew.
#[test]
fn a_request_waiting_for_a_way_fails_once_its_claim_is_outranked() {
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
	let viewer = viewer(&node, 5);
	let publisher = publisher(&node, 6);
	let lagging = node.connect(1, port(Role::Routing(id(7)))).unwrap();
	lagging.recv(Msg::Edited).unwrap();
	let ahead = node.connect(2, port(Role::Routing(id(8)))).unwrap();
	ahead.recv(Msg::Edited).unwrap();
	lagging.recv(route(7, 1)).unwrap();
	lagging.flush();
	ahead.recv(route(8, 2)).unwrap();
	ahead
		.recv(Msg::Claims {
			origin: far,
			changes: vec![(room.clone(), live(0))],
			floor: 1,
		})
		.unwrap();
	ahead.flush();
	confirm(&ahead);
	drop(ahead);
	told(&viewer);
	let (flag, waiter) = flag();
	assert!(node.poll_forward(5, Some(far), &room, &waiter).is_pending());

	announce(&publisher, &room, live(1));
	confirm(&publisher);
	assert!(flag.woken(), "a newer claim arrived");
	assert_eq!(told(&viewer), [("room".to_string(), true)], "shown by the newer claim");
	assert_eq!(node.poll_forward(5, Some(far), &room, &waiter), Poll::Ready(None));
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

/// Batching own claims assigns one revision and emits one `Msg::Claims` (`ANNOUNCE_FLOOR`)
/// per changed claimant (`me` and/or `me_marked`), rather than one per claim.
#[test]
fn own_batch_emits_one_revision_and_floor_per_changed_claimant() {
	let (node, _clock) = node();
	let peer = routing_peer(&node, 1, 2);
	let me = node.me();
	let me_marked = NodeName { marked: true, ..me };

	// Seed one unmarked claim so the route to `me` is already open on `peer`.
	node.own(Filing::default(), cast("seed"), live(0));
	let seeded = claim_batches(&peer);
	assert_eq!(seeded, vec![(me, 1, 1)]);

	// Announcing N unmarked claims in one batch produces 1 revision and 1 floor.
	let names: Vec<Broadcast> = (0..10).map(|i| cast(&format!("live/{i}"))).collect();
	node.own_batch(names.iter().map(|b| (Filing::default(), b.clone(), live(0))));
	assert_eq!(claim_batches(&peer), vec![(me, 10, 2)]);

	// Withdrawing all N unmarked claims in one batch produces 1 revision and 1 floor.
	node.own_batch(names.iter().map(|b| (Filing::default(), b.clone(), Change::Lost)));
	assert_eq!(claim_batches(&peer), vec![(me, 10, 3)]);

	// Seed one marked claim so `me_marked`'s route is open too.
	node.own(MARKED, cast("seed-marked"), live(0));
	assert_eq!(claim_batches(&peer), vec![(me_marked, 1, 1)]);

	// A batch changing both unmarked (`me`) and marked (`me_marked`) claims emits 1 floor
	// per changed claimant (2 total, not 10).
	let unmarked_batch: Vec<Broadcast> = (0..5).map(|i| cast(&format!("u/{i}"))).collect();
	let marked_batch: Vec<Broadcast> = (0..5).map(|i| cast(&format!("m/{i}"))).collect();
	node.own_batch(
		(unmarked_batch.iter().map(|b| (Filing::default(), b.clone(), live(0))))
			.chain(marked_batch.iter().map(|b| (MARKED, b.clone(), live(0)))),
	);
	assert_eq!(claim_batches(&peer), vec![(me, 5, 4), (me_marked, 5, 2)]);

	// Withdrawing both sets in one pass emits 1 floor per changed claimant (2 total, not 10).
	node.own_batch(
		(unmarked_batch
			.iter()
			.map(|b| (Filing::default(), b.clone(), Change::Ended)))
		.chain(marked_batch.iter().map(|b| (MARKED, b.clone(), Change::Lost))),
	);
	assert_eq!(claim_batches(&peer), vec![(me, 5, 5), (me_marked, 5, 3)]);

	// Moving claims from unmarked to marked publishes the destination claimant (`me_marked`)
	// before withdrawing from the old claimant (`me`), still 1 floor per claimant.
	node.own_batch(unmarked_batch.iter().map(|b| (Filing::default(), b.clone(), live(0))));
	let _ = claim_batches(&peer);
	node.own_batch(unmarked_batch.iter().map(|b| (MARKED, b.clone(), live(0))));
	assert_eq!(claim_batches(&peer), vec![(me_marked, 5, 4), (me, 5, 7)]);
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
		chain: (10..10 + crate::route::MAX_HOPS as u64).collect(),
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

/// When an unmarked publisher ends and a marked backup takes over the same path with a
/// different identity in one batch, the marked successor publishes before the unmarked
/// predecessor ends.
#[test]
fn own_batch_marked_takeover_announces_successor_before_ending_unmarked() {
	let (node, _clock) = node();
	let peer = routing_peer(&node, 1, 2);
	let me = node.me();
	let me_marked = NodeName { marked: true, ..me };

	let old: Broadcast = (Path::new("live").unwrap(), "old".parse().unwrap());
	let new: Broadcast = (Path::new("live").unwrap(), "new".parse().unwrap());
	node.own(Filing::default(), old.clone(), live(0));
	node.own(MARKED, cast("seed-marked"), live(0));
	let _ = claim_batches(&peer);

	node.own_batch([
		(Filing::default(), old.clone(), Change::Ended),
		(MARKED, new.clone(), live(0)),
	]);

	let msgs: Vec<_> = std::iter::from_fn(|| peer.try_wire())
		.filter_map(|msg| match msg {
			Msg::Claims { origin, changes, .. } => Some((origin, changes)),
			_ => None,
		})
		.collect();
	assert_eq!(msgs.len(), 2);
	assert_eq!(msgs[0].0, me_marked);
	assert!(msgs[0].1.iter().any(|(b, c)| *b == new && matches!(c, Change::Live(_))));
	assert_eq!(msgs[1].0, me);
	assert!(msgs[1].1.iter().any(|(b, c)| *b == old && *c == Change::Ended));
}

/// Ending a claim under `me` whose `withdraw` holds a stale copy queued under `me_marked`
/// in the same `restate_batch` withdraws the copy rather than republishing it as live.
#[test]
fn restate_batch_does_not_republish_copy_held_by_withdraw() {
	let (node, _clock) = node();
	let peer = routing_peer(&node, 1, 2);
	let me = node.me();
	let me_marked = NodeName { marked: true, ..me };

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
			chain: vec![50],
			marked: false,
		})
	};

	node.own_batch([
		(Filing::default(), root.clone(), claim(0, 1)),
		(MARKED, copy.clone(), claim(1, 1)),
	]);
	let _ = claim_batches(&peer);

	// Ending `root` on `me` holds `copy` on `me_marked` via `withdraw`; the queued cost
	// update for `copy` in the same batch must not resurrect it as `Live`.
	node.own_batch([
		(Filing::default(), root.clone(), Change::Ended),
		(MARKED, copy.clone(), claim(1, 5)),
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
	/// How many closed sessions, draining nodes, and route ends it read.
	dead: usize,
	drain: usize,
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
			drain: 0,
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
				Msg::Drain { .. } => self.drain += 1,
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
/// and churns its claims is left a bounded delta: no closed session or draining node it
/// never held a route through, and once it reads, it takes every message and ends with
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
		mirror.dead > 0 && mirror.drain > 0 && mirror.ended > 0,
		"{} closed sessions, {} draining nodes, {} route ends",
		mirror.dead,
		mirror.drain,
		mirror.ended
	);
	converged(&mirror);
}

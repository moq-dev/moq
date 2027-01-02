use crate::discovery::Change::{Close, Open};
use crate::lite::{AnnounceBroadcast as Wire, PathRef, test_transport::SinkSession};
use crate::{
	Error, Identity, Path,
	auth::Permit,
	route::{
		NodeName,
		node::{self, Attr, Msg},
		relay::{self, Claim, Hop, Offer},
	},
};

use super::{Routed, Subscriber};

/// The forwarding node the peer declares.
const PEER: NodeName = NodeName {
	relay: crate::NodeId::new(7).unwrap(),
	marked: false,
};

fn subscriber() -> (Subscriber, crate::origin::Consumer) {
	super::super::tests::restart_subscriber(SinkSession::new(Default::default()), false)
}

/// A subscriber whose origin forwards, as a relay's does.
fn forwarding() -> (Subscriber, crate::origin::Consumer) {
	super::super::tests::restart_subscriber(SinkSession::new(Default::default()), true)
}

/// The peer's route to `node`, which it reaches itself or through the hops after it.
fn route(node: NodeName) -> Wire {
	let path: Vec<Hop> = [node, PEER]
		.into_iter()
		.take(if node == PEER { 1 } else { 2 })
		.enumerate()
		.map(|(session, node)| Hop {
			node,
			session: session as u64,
		})
		.collect();
	Wire::Route {
		offer: Offer {
			min_rtt: None,
			path: path.into(),
			draining: false,
			priority: i8::MAX,
			cost: 0,
			marked: false,
		},
	}
}

/// [`route`], which the peer ranks as draining.
fn draining(node: NodeName) -> Wire {
	let Wire::Route { mut offer } = route(node) else {
		unreachable!()
	};
	offer.draining = true;
	Wire::Route { offer }
}

fn claim(above: u64) -> Claim<Attr> {
	Claim {
		min_rtt: None,
		hops: None,
		item: Attr::new(0).with_above(above),
		cost: 0,
		priority: i8::MAX,
		draining: false,
		unavailable: false,
		chain: Vec::new(),
		marked: false,
	}
}

fn start(path: &'static str) -> Wire {
	Wire::Start {
		suffix: PathRef::literal(Path::from_static(path)),
		identity: Identity::random(),
		claim: claim(0),
	}
}

fn limited(prefix: &str) -> Permit {
	Permit::limited(crate::Prefix::try_from(prefix).unwrap().into())
}

/// Send the peer what the node asks of it, which the peer answers at once, then serve
/// what the node hands the session.
fn pump(routed: &mut Routed) {
	let stream = routed.stream();
	routed.flush();
	while let Some(msg) = stream.try_wire() {
		if let Msg::Ask(edit) = msg {
			assert!(!routed.ask(edit).is_empty(), "an edit is at least one request");
			routed.receive(Wire::Ok).unwrap();
		}
	}
	routed.flush();
	while let Some(output) = stream.try_serve() {
		routed.output(output);
	}
}

/// A session with a peer that declared no Node ID, asked for everything.
fn asking(subscriber: &Subscriber, permit: &Permit) -> Routed {
	let mut routed = Routed::new(subscriber, 1, permit, None, None).unwrap();
	routed.update([Open(Path::empty(), subscriber.origin.snapshot(""))]);
	pump(&mut routed);
	routed
}

/// A session with the forwarding node [`PEER`].
fn routing(subscriber: &Subscriber) -> Routed {
	let mut routed = Routed::new(subscriber, 1, &Permit::default(), None, Some(PEER)).unwrap();
	pump(&mut routed);
	routed
}

/// The claims the session serves into the origin that a route reaches, by path.
fn served(routed: &Routed) -> Vec<String> {
	let mut served: Vec<String> = (routed.served.claims.iter())
		.filter(|(_, served)| served.route.route.available)
		.map(|((_, path, _), _)| path.to_string())
		.collect();
	served.sort();
	served
}

/// A peer that exchanges no routes has each claim served as it arrives, and withdrawn
/// as it ends, with no route or floor.
#[kio::test]
async fn a_claim_is_served_as_it_arrives() {
	let (subscriber, consumer) = subscriber();
	let mut cursor = consumer.routes();
	let mut routed = asking(&subscriber, &Permit::default());
	routed.receive(start("room")).unwrap();
	pump(&mut routed);
	assert_eq!(served(&routed), ["room"]);
	cursor.expect_next_active("room").await;

	routed.receive(Wire::End { id: 0, lost: false }).unwrap();
	pump(&mut routed);
	assert!(served(&routed).is_empty());
	cursor.expect_next_ended("room").await;
}

/// A claim is charged the bytes of the path it resolves to, not of the message: a few bytes
/// naming a base past the session's byte budget close the session, however few claims it
/// holds, and an ended claim gives its bytes back.
#[kio::test]
async fn claim_paths_are_charged_by_their_bytes() {
	let (session, _consumer) = subscriber();
	let mut routed = asking(&session, &Permit::default());
	routed.bytes = crate::session::Slots::new(100);
	let long = "x".repeat(60);
	let start = |suffix: PathRef| Wire::Start {
		suffix,
		identity: Identity::random(),
		claim: claim(0),
	};
	routed
		.receive(start(PathRef::literal(Path::new(&long).unwrap())))
		.unwrap();
	// Keeps the whole 60-byte segment of the claim before it and adds two bytes.
	let copy = || PathRef {
		base: 1,
		keep: 1,
		rest: Path::from_static("y"),
	};
	routed.receive(start(copy())).unwrap_err();

	// An ended claim's bytes go to the next.
	let (session, _consumer) = subscriber();
	let mut routed = asking(&session, &Permit::default());
	routed.bytes = crate::session::Slots::new(100);
	for id in 0..3 {
		routed
			.receive(start(PathRef::literal(Path::new(&long).unwrap())))
			.unwrap();
		routed.receive(Wire::End { id, lost: false }).unwrap();
	}
}

/// A session whose peer declared no Node ID asks it only for what the origin's readers
/// want, and for nothing once none does.
#[kio::test]
async fn a_session_asks_for_what_its_readers_want() {
	let (subscriber, _consumer) = subscriber();
	let mut routed = Routed::new(&subscriber, 1, &Permit::default(), None, None).unwrap();
	let stream = routed.stream();
	assert_eq!(stream.try_wire(), None, "nothing is wanted yet");

	let room = Path::from_static("room");
	routed.update([Open(room.clone(), subscriber.origin.snapshot("room"))]);
	let Some(Msg::Ask(edit)) = stream.try_wire() else {
		panic!("the node asks for the prefix");
	};
	assert_eq!(
		(edit.remove.as_slice(), edit.add.as_slice()),
		(&[][..], &[room.clone()][..])
	);
	let requests = routed.ask(edit);
	assert_eq!(
		requests,
		[Wire::Request {
			more: false,
			remove: Vec::new(),
			add: vec![(room.clone(), true)],
		}]
	);
	routed.receive(Wire::Ok).unwrap();

	routed.update([Close(room)]);
	let Some(Msg::Ask(edit)) = stream.try_wire() else {
		panic!("the node stops asking for the prefix");
	};
	assert_eq!(
		routed.ask(edit),
		[Wire::Request {
			more: false,
			remove: vec![0],
			add: Vec::new(),
		}]
	);
}

/// A peer slow to answer an edit is sent no more of them: what the readers want by
/// the time it answers goes out as the next one.
#[kio::test]
async fn interest_changes_wait_for_the_unanswered_edit() {
	let (subscriber, _consumer) = subscriber();
	let mut routed = Routed::new(&subscriber, 1, &Permit::default(), None, None).unwrap();
	let stream = routed.stream();
	let room = Path::from_static("room");
	routed.update([Open(room.clone(), subscriber.origin.snapshot("room"))]);
	let Some(Msg::Ask(edit)) = stream.try_wire() else {
		panic!("the node asks for the prefix");
	};
	routed.ask(edit);

	// Unanswered: readers come and go, and nothing more is asked.
	let other = Path::from_static("other");
	for _ in 0..8 {
		routed.update([Open(other.clone(), subscriber.origin.snapshot("other"))]);
		routed.update([Close(other.clone())]);
	}
	routed.update([Open(other.clone(), subscriber.origin.snapshot("other"))]);
	assert_eq!(stream.try_wire(), None, "an edit is still unanswered");
	assert_eq!(routed.edits.len(), 1);

	routed.receive(Wire::Ok).unwrap();
	let Some(Msg::Ask(edit)) = stream.try_wire() else {
		panic!("the answer asks for what is wanted now");
	};
	assert_eq!((edit.remove.as_slice(), edit.add.as_slice()), (&[][..], &[other][..]));
	assert_eq!(stream.try_wire(), None);
}

#[kio::test]
async fn disjoint_edit_does_not_hold_an_empty_snapshot() {
	let (subscriber, consumer) = subscriber();
	let mut routed = Routed::new(&subscriber, 1, &Permit::default(), None, None).unwrap();
	let a = consumer.scope("a", &crate::Prefixes::all()).unwrap();
	let reader = a.routes();
	let mut other = Routed::new(&subscriber, 1, &Permit::default(), None, None).unwrap();
	other.update([Open(Path::from_static("a"), subscriber.origin.snapshot("a"))]);
	pump(&mut other);
	let mut request = std::pin::pin!(consumer.request("a", None));
	routed.update([Open(Path::from_static("a"), subscriber.origin.snapshot("a"))]);
	pump(&mut routed);
	assert!(futures_util::poll!(request.as_mut()).is_pending());
	routed.update([Open(Path::from_static("b"), subscriber.origin.snapshot("b"))]);
	let Some(Msg::Ask(edit)) = routed.stream().try_wire() else {
		panic!("expected b")
	};
	routed.ask(edit);
	routed.receive(Wire::Synced { prefix: 0 }).unwrap();
	routed.release();
	assert!(reader.poll_synced(&kio::Waiter::noop()).is_pending());
	assert!(futures_util::poll!(request.as_mut()).is_pending());
	other.receive(Wire::Synced { prefix: 0 }).unwrap();
	other.release();
	assert!(reader.poll_synced(&kio::Waiter::noop()).is_ready());
	assert!(futures_util::poll!(request.as_mut()).is_ready());
	let child = a.scope("child", &crate::Prefixes::all()).unwrap().routes();
	routed.update([Open(
		Path::from_static("a/child"),
		subscriber.origin.snapshot("a/child"),
	)]);
	routed.release();
	assert!(child.poll_synced(&kio::Waiter::noop()).is_ready());
}

#[kio::test]
async fn cancelling_a_queued_parent_reconsiders_its_child() {
	let (subscriber, consumer) = subscriber();
	let mut routed = Routed::new(&subscriber, 1, &Permit::default(), None, None).unwrap();
	let reader = consumer.scope("a/x", &crate::Prefixes::all()).unwrap().routes();
	let open = |path: &'static str| Open(Path::from_static(path), subscriber.origin.snapshot(path));
	routed.update([open("a/x")]);
	pump(&mut routed);
	routed.update([open("b")]);
	let Some(Msg::Ask(edit)) = routed.stream().try_wire() else {
		panic!("expected b")
	};
	routed.ask(edit);
	routed.update([open("a")]);
	routed.receive(Wire::Synced { prefix: 0 }).unwrap();
	routed.release();
	assert!(reader.poll_synced(&kio::Waiter::noop()).is_pending());
	routed.update([Close(Path::from_static("a"))]);
	routed.release();
	assert!(reader.poll_synced(&kio::Waiter::noop()).is_ready());
}

/// Both ends drop every claim within a prefix an edit removes when its ANNOUNCE_OK
/// arrives: the claim's Announce ID is retired with no ANNOUNCE_END, and no route
/// reaches it any longer.
#[kio::test]
async fn an_answered_edit_drops_the_claims_of_a_removed_prefix() {
	let (subscriber, _consumer) = subscriber();
	let mut routed = asking(&subscriber, &Permit::default());
	routed.receive(start("room")).unwrap();
	pump(&mut routed);
	assert_eq!(served(&routed), ["room"]);

	routed.update([Close(Path::empty())]);
	pump(&mut routed);
	assert!(served(&routed).is_empty());
	let again = routed.receive(Wire::End { id: 0, lost: false });
	assert!(matches!(again, Err(Error::ProtocolViolation)), "{again:?}");
}

#[kio::test]
async fn removal_retires_only_the_named_subtree_even_when_the_root_overflows() {
	let (mut subscriber, _consumer) = subscriber();
	subscriber.origin = subscriber.origin.scope("root", &crate::Prefixes::all()).unwrap();
	let mut routed = Routed::new(&subscriber, 1, &Permit::default(), None, None).unwrap();
	for prefix in ["a", "ab"] {
		routed.update([Open(Path::from_static(prefix), subscriber.origin.snapshot(prefix))]);
	}
	pump(&mut routed);
	for name in ["a", "a/live", "ab/live"] {
		routed.receive(start(name)).unwrap();
	}
	let long = Path::new(&format!("a/{}", "x".repeat(Path::MAX_BYTES - 2))).unwrap();
	routed
		.receive(Wire::Start {
			suffix: PathRef::literal(long),
			identity: Identity::random(),
			claim: claim(0),
		})
		.unwrap();
	assert!(routed.claims[&3].path.is_none());
	routed.update([Close(Path::from_static("a"))]);
	pump(&mut routed);
	assert_eq!(routed.claims.len(), 1);
	routed.receive(Wire::End { id: 2, lost: false }).unwrap();
}

/// What the peer sends counts against the session's announce cap, one slot per claim filed
/// at one place, so the claims held never pass it.
#[kio::test]
async fn claims_never_pass_the_announce_cap() {
	let (mut subscriber, _consumer) = subscriber();
	subscriber.announces = crate::session::Slots::new(2);
	let mut routed = asking(&subscriber, &Permit::default());
	routed.receive(start("a")).unwrap();
	routed.receive(start("b")).unwrap();
	assert!(routed.receive(start("c")).is_err());

	// An ended claim frees its slot.
	let (mut subscriber, _consumer) = self::subscriber();
	subscriber.announces = crate::session::Slots::new(2);
	let mut routed = asking(&subscriber, &Permit::default());
	routed.receive(start("a")).unwrap();
	routed.receive(start("b")).unwrap();
	routed.receive(Wire::End { id: 0, lost: false }).unwrap();
	routed.receive(start("c")).unwrap();
}

/// A permit whose limit is each of `prefixes`.
fn limited_to(prefixes: &[&str]) -> Permit {
	Permit::limited(
		(prefixes.iter())
			.map(|prefix| crate::Prefix::try_from(*prefix).unwrap())
			.collect(),
	)
}

/// What of the session's announce slots and bytes is taken.
fn taken(subscriber: &Subscriber, slots: usize, bytes: usize) -> (usize, usize) {
	(
		slots - subscriber.announces.available(),
		bytes - subscriber.announce_bytes.available(),
	)
}

/// A claim takes a slot, and its path's bytes, for each place it is filed at, and one filed
/// nowhere takes its own. A permit change moves what each takes, whichever is refiled first.
#[kio::test]
async fn a_claim_is_counted_at_each_place_it_is_filed() {
	const SLOTS: usize = 5;
	const BYTES: usize = 20;
	let subscriber = || {
		let (mut subscriber, consumer) = subscriber();
		subscriber.announces = crate::session::Slots::new(SLOTS);
		subscriber.announce_bytes = crate::session::Slots::new(BYTES);
		(subscriber, consumer)
	};
	let (subscriber, _consumer) = subscriber();
	let taken = || taken(&subscriber, SLOTS, BYTES);
	let mut routed = asking(&subscriber, &limited_to(&["a/1", "a/2", "a/3", "b/1"]));
	routed.receive(start("a")).unwrap();
	assert_eq!(taken(), (3, 9));
	routed.receive(start("b")).unwrap();
	assert_eq!(taken(), (4, 12));
	routed.receive(start("c/d")).unwrap();
	assert_eq!(taken(), (5, 15));
	pump(&mut routed);
	assert_eq!(served(&routed), ["a/1", "a/2", "a/3", "b/1"]);

	// The places move between the claims with every slot taken, and back.
	for _ in 0..8 {
		routed.limit(&limited_to(&["a/1", "b/1", "b/2", "b/3"])).unwrap();
		assert_eq!(taken(), (5, 15));
		routed.limit(&limited_to(&["a/1", "a/2", "a/3", "b/1"])).unwrap();
		assert_eq!(taken(), (5, 15));
	}
	routed.limit(&Permit::default()).unwrap();
	assert_eq!(taken(), (3, 5));

	for id in 0..3 {
		routed.receive(Wire::End { id, lost: false }).unwrap();
	}
	assert_eq!(taken(), (0, 0));

	// Filed at more places than are left, it passes the cap, as one claim too many does.
	routed.limit(&limited_to(&["a/1", "a/2", "a/3"])).unwrap();
	routed.receive(start("a")).unwrap();
	assert!(matches!(routed.receive(start("a")), Err(Error::TooManyRequests)));
	assert_eq!(routed.cause(), Some(crate::stats::RouteClose::Other));
}

/// A claim above a prefix of the limit that is too deep beneath the session's root is filed at,
/// and counted at, the others alone.
#[kio::test]
async fn a_claim_is_not_filed_too_deep_beneath_the_root() {
	let (mut subscriber, _consumer) = subscriber();
	subscriber.origin = subscriber.origin.scope("t", &crate::Prefixes::all()).unwrap();
	let deep = ["d"; Path::MAX_PARTS].join("/");
	let mut routed = asking(&subscriber, &limited_to(&[&deep, "a", "b"]));
	routed.receive(start("")).unwrap();
	pump(&mut routed);
	assert_eq!(served(&routed), ["t/a", "t/b"]);
	assert_eq!(taken(&subscriber, usize::MAX, usize::MAX), (2, 2));
}

/// A limit leaves out the claims it does not admit, and a change of limit brings them
/// in and out again.
#[kio::test]
async fn the_limit_admits_each_claim() {
	let (subscriber, _consumer) = subscriber();
	let public = limited("live/a/public");
	let everything = limited("live");

	let mut routed = asking(&subscriber, &public);
	for msg in [start("live/a/public/x"), start("live/a/private/y")] {
		routed.receive(msg).unwrap();
	}
	pump(&mut routed);
	assert_eq!(served(&routed), ["live/a/public/x"]);

	routed.limit(&everything).unwrap();
	pump(&mut routed);
	assert_eq!(served(&routed), ["live/a/private/y", "live/a/public/x"]);

	routed.limit(&public).unwrap();
	pump(&mut routed);
	assert_eq!(served(&routed), ["live/a/public/x"]);
}

/// A claim broader than the limit is filed at each prefix of the limit beneath it, as many
/// segments above it as it is broader, and moves as the limit does.
#[kio::test]
async fn a_claim_broader_than_the_limit_is_filed_at_the_limit() {
	let (subscriber, consumer) = subscriber();
	let mut cursor = consumer.routes();
	let mut routed = asking(&subscriber, &limited("customer"));
	routed.receive(start("")).unwrap();
	pump(&mut routed);
	assert_eq!(served(&routed), ["customer"]);
	assert_eq!(cursor.expect_next_active("customer").await.lane.above, 1);

	let both = Permit::limited(
		["customer/a/b", "other"]
			.map(|prefix| crate::Prefix::try_from(prefix).unwrap())
			.into_iter()
			.collect(),
	);
	routed.limit(&both).unwrap();
	pump(&mut routed);
	assert_eq!(served(&routed), ["customer/a/b", "other"]);

	// A claim within the limit stays where it is.
	routed.receive(start("other/x")).unwrap();
	pump(&mut routed);
	assert_eq!(served(&routed), ["customer/a/b", "other", "other/x"]);
	let above = |path: &str| {
		let ((_, _, _), entry) = (routed.served.claims.iter())
			.find(|((_, served, _), _)| served.as_str() == path)
			.expect("served");
		entry.route.route.lane.above
	};
	assert_eq!((above("customer/a/b"), above("other"), above("other/x")), (3, 1, 0));
}

/// A grant can split one want across several requests. A sibling sorting
/// between the want and its descendants neither blocks nor releases it.
#[kio::test]
async fn a_reader_waits_for_every_granted_child() {
	let (subscriber, consumer) = subscriber();
	let permit = Permit::granting(
		["room/a/x", "room/a/y", "room/a!"]
			.map(|path| crate::Prefix::try_from(path).unwrap())
			.into_iter()
			.collect(),
	);
	let mut routed = Routed::new(&subscriber, 1, &permit, None, None).unwrap();
	let mut watch = |path: &'static str| {
		let routes = consumer.scope(path, &crate::Prefixes::all()).unwrap().routes();
		routed.update([Open(Path::from_static(path), subscriber.origin.snapshot(path))]);
		routes
	};
	let parent = watch("room/a");
	let sibling = watch("room/a!");
	pump(&mut routed);
	let synced = |reader: &crate::origin::Routes| reader.poll_synced(&kio::Waiter::noop()).is_ready();
	for (prefix, expected) in [(1, (false, false)), (0, (true, false)), (2, (true, true))] {
		routed.receive(Wire::Synced { prefix }).unwrap();
		routed.release();
		assert_eq!((synced(&parent), synced(&sibling)), expected);
	}
	routed.receive(Wire::Synced { prefix: 0 }).unwrap_err();
}

/// A grant change holds unsynced only the readers whose prefix it newly shows something
/// in, until an answer after it is in; a reader it misses, and every reader on a
/// narrowing, stays synced, since nothing new can arrive there.
#[kio::test]
async fn a_grant_change_unsyncs_only_the_readers_it_can_show_more() {
	let (subscriber, consumer) = subscriber();
	let granting = |paths: &[&str]| {
		Permit::granting(
			paths
				.iter()
				.map(|path| crate::Prefix::try_from(*path).unwrap())
				.collect(),
		)
	};
	let all = crate::Prefixes::all();
	let everything = consumer.routes();
	let a = consumer.scope("a", &all).unwrap().routes();
	let synced = |routes: &crate::origin::Routes| routes.poll_synced(&kio::Waiter::noop()).is_ready();
	let answer = |routed: &mut Routed, prefix: u64| {
		pump(routed);
		routed.receive(Wire::Synced { prefix }).unwrap();
		routed.release();
	};

	let mut routed = Routed::new(&subscriber, 1, &granting(&["a"]), None, None).unwrap();
	routed.update([Open(Path::empty(), subscriber.origin.snapshot(""))]);
	answer(&mut routed, 0);
	assert!(synced(&everything) && synced(&a));

	// `b` joins the grant: the whole tree waits for it, and `a` cannot gain from it.
	routed.limit(&granting(&["a", "b"])).unwrap();
	assert!(!synced(&everything), "the whole tree holds the new region");
	assert!(synced(&a), "a region the change misses stays synced");
	answer(&mut routed, 1);
	assert!(synced(&everything));

	// A narrowing shows nothing new.
	routed.limit(&granting(&["a"])).unwrap();
	assert!(
		synced(&everything) && synced(&a),
		"a narrowing keeps every reader synced"
	);

	// Two gains before an answer hold only what each shows.
	routed.limit(&granting(&["a", "b"])).unwrap();
	routed.limit(&granting(&["a", "b", "c"])).unwrap();
	assert!(!synced(&everything));
	assert!(synced(&a), "neither gain shows `a` anything new");

	// Narrowed within a gain still unanswered, what it keeps is still held.
	let bc = consumer.scope("b/c", &all).unwrap().routes();
	let bd = consumer.scope("b/d", &all).unwrap().routes();
	routed.limit(&granting(&["a", "b/c"])).unwrap();
	assert!(!synced(&bc), "`b/c` may still be in the unheard answer");
	assert!(synced(&bd), "`b/d` is no longer shown");
	answer(&mut routed, 2);
	assert!(synced(&everything) && synced(&bc));
}

#[kio::test]
async fn another_grant_does_not_postpone_an_acknowledged_gain() {
	let (subscriber, consumer) = subscriber();
	let grant = |paths: &[&str]| Permit::granting(paths.iter().map(|p| crate::Prefix::try_from(*p).unwrap()).collect());
	let mut routed = Routed::new(&subscriber, 1, &grant(&[]), None, None).unwrap();
	let a = consumer.scope("a", &crate::Prefixes::all()).unwrap().routes();
	let all = consumer.routes();
	routed.update([Open(Path::empty(), subscriber.origin.snapshot(""))]);
	routed.release();
	routed.limit(&grant(&["a"])).unwrap();
	let Some(Msg::Ask(edit)) = routed.stream().try_wire() else {
		panic!("expected a")
	};
	routed.ask(edit);
	routed.limit(&grant(&["a", "b"])).unwrap();
	routed.receive(Wire::Ok).unwrap();
	routed.receive(Wire::Synced { prefix: 0 }).unwrap();
	routed.release();
	assert!(a.poll_synced(&kio::Waiter::noop()).is_ready());
	assert!(all.poll_synced(&kio::Waiter::noop()).is_pending());
}

/// A grant change that shows more within a prefix asked, though within no reader's, still
/// sends an edit: a reader arriving there before its answer waits for it, since the peer
/// may already have sent what the change shows.
#[kio::test]
async fn a_grant_change_under_a_coarsened_ask_holds_the_readers_that_arrive() {
	let (subscriber, consumer) = subscriber();
	let wants = prefixes("a", 17, 4000);
	let granting = |more: &[&str]| {
		Permit::granting(
			(wants.iter().map(|want| crate::Prefix::try_from(want.as_str()).unwrap()))
				.chain(more.iter().map(|prefix| crate::Prefix::try_from(*prefix).unwrap()))
				.collect(),
		)
	};
	// The grant covers each want and nothing else under `a`.
	let mut routed = Routed::new(&subscriber, 1, &granting(&[]), None, None).unwrap();
	// Too many to ask for one by one: the session asks for `a`.
	for want in wants.iter().cloned() {
		routed.update([Open(want.clone(), subscriber.origin.snapshot(want))]);
	}
	pump(&mut routed);
	let asked: Vec<u64> = routed.asked.keys().copied().collect();
	assert_eq!(asked.len(), 1);
	routed.receive(Wire::Synced { prefix: asked[0] }).unwrap();
	routed.release();

	routed.limit(&granting(&["a/new"])).unwrap();
	let fresh = Path::from_static("a/new/x");
	let reader = consumer.scope(fresh.as_str(), &crate::Prefixes::all());
	let reader = reader.unwrap().routes();
	routed.update([Open(fresh.clone(), subscriber.origin.snapshot(fresh))]);
	routed.release();
	let synced = |routes: &crate::origin::Routes| routes.poll_synced(&kio::Waiter::noop()).is_ready();
	assert!(!synced(&reader), "the change's answer is still to come");
	pump(&mut routed);
	routed.release();
	assert!(synced(&reader));
}

/// A peer that leaves an edit unanswered while its grant keeps changing holds one prefix
/// per want and prefix it still grants, however many changes it sends; and a region too
/// deep to lie beneath the session's root shows nothing there, holding no reader back.
#[kio::test]
async fn grant_changes_hold_only_what_the_grant_still_shows() {
	let (mut subscriber, _consumer) = subscriber();
	subscriber.origin = subscriber.origin.scope("r", &crate::Prefixes::all()).unwrap();
	let granting = |prefixes: &[String]| {
		Permit::granting(
			(prefixes.iter())
				.map(|prefix| crate::Prefix::try_from(prefix.as_str()).unwrap())
				.collect(),
		)
	};
	let held = ["a".to_string(), "c".to_string()];
	let mut routed = Routed::new(&subscriber, 1, &granting(&held[..1]), None, None).unwrap();
	routed.update([Open(Path::empty(), subscriber.origin.snapshot(""))]);
	routed.update([Open(Path::from_static("a"), subscriber.origin.snapshot("a"))]);
	pump(&mut routed);
	let stream = routed.stream();
	// The answer never comes.
	routed.limit(&granting(&held)).unwrap();
	assert!(matches!(stream.try_wire(), Some(Msg::Ask(_))));
	// Each gain the grant takes back again lets go of what it held.
	for i in 0..64 {
		let mut more = held.to_vec();
		more.push(format!("b{i}"));
		routed.limit(&granting(&more)).unwrap();
		routed.limit(&granting(&held)).unwrap();
	}
	assert_eq!(routed.gained.len(), 1, "only `c` is held, for the whole tree");

	let mut deep = held.to_vec();
	deep.push("x".repeat(crate::Path::MAX_BYTES));
	routed.limit(&granting(&deep)).unwrap();
	assert_eq!(routed.gained.len(), 1);
}

/// A forwarding neighbour's claims wait for the floor that closes their batch, and are
/// served under the route the floor names.
#[kio::test]
async fn a_routing_neighbours_claims_wait_for_their_floor() {
	let (subscriber, consumer) = forwarding();
	let mut cursor = consumer.routes();
	let mut routed = routing(&subscriber);
	routed.receive(route(PEER)).unwrap();
	routed.receive(start("live/a")).unwrap();
	pump(&mut routed);
	assert!(served(&routed).is_empty(), "no floor closed the batch");

	routed.receive(Wire::Floor { id: 0, revision: 1 }).unwrap();
	pump(&mut routed);
	assert_eq!(served(&routed), ["live/a"]);
	let shown = cursor.expect_next_active("live/a").await;
	assert!(shown.available);
}

/// Published Lite 07 never permits the same floor again, even for an identical claim.
#[kio::test]
async fn lite07_rejects_a_repeated_floor() {
	let (subscriber, _consumer) = forwarding();
	let mut routed = routing(&subscriber);
	routed.receive(route(PEER)).unwrap();
	routed.receive(start("live/a")).unwrap();
	routed.receive(Wire::Floor { id: 0, revision: 1 }).unwrap();
	routed.receive(Wire::Change { id: 0, claim: claim(0) }).unwrap();
	assert!(matches!(
		routed.receive(Wire::Floor { id: 0, revision: 1 }),
		Err(Error::ProtocolViolation)
	));
}

/// A routing neighbour that withholds the floor holds one change per claim here,
/// however often it updates the claim, and none for a claim it starts and ends.
#[kio::test]
async fn a_batch_keeps_one_change_per_claim() {
	let (subscriber, _consumer) = forwarding();
	let mut routed = routing(&subscriber);
	routed.receive(route(PEER)).unwrap();
	routed.receive(start("live/a")).unwrap();
	for cost in 0..64 {
		let mut claim = claim(0);
		claim.cost = cost;
		routed.receive(Wire::Change { id: 0, claim }).unwrap();
	}
	assert_eq!(routed.pending.changes.len(), 1);
	for id in 1..64 {
		routed.receive(start("live/b")).unwrap();
		routed.receive(Wire::End { id, lost: false }).unwrap();
	}
	assert_eq!(routed.pending.changes.len(), 1);

	routed.receive(Wire::Floor { id: 0, revision: 1 }).unwrap();
	pump(&mut routed);
	assert_eq!(served(&routed), ["live/a"]);

	// One the node was told ends at the next floor.
	routed.receive(Wire::End { id: 0, lost: false }).unwrap();
	assert_eq!(routed.pending.changes.len(), 1);
	routed.receive(Wire::Floor { id: 0, revision: 2 }).unwrap();
	pump(&mut routed);
	assert!(served(&routed).is_empty());
}

/// Only its floor closes a batch of claim messages: anything else between them closes
/// the session, as does a floor naming a route the peer never sent.
#[kio::test]
async fn a_batch_ends_only_at_its_floor() {
	let (subscriber, _consumer) = forwarding();
	for (what, msg) in [
		("a route", route(PEER)),
		("a synced", Wire::Synced { prefix: 0 }),
		("a drain", Wire::Drain { node: PEER }),
	] {
		let mut routed = routing(&subscriber);
		routed.receive(route(PEER)).unwrap();
		routed.receive(start("live/a")).unwrap();
		let inside = routed.receive(msg);
		assert!(matches!(inside, Err(Error::ProtocolViolation)), "{what}: {inside:?}");
	}

	let mut routed = routing(&subscriber);
	routed.receive(route(PEER)).unwrap();
	routed.receive(start("live/a")).unwrap();
	let unknown = routed.receive(Wire::Floor { id: 5, revision: 1 });
	assert!(matches!(unknown, Err(Error::ProtocolViolation)), "{unknown:?}");
}

/// A ROUTE naming a node the stream already has a route to replaces that route under
/// the same Route ID, and one naming another node takes the next.
#[kio::test]
async fn a_route_to_the_same_node_keeps_its_route_id() {
	let (subscriber, _consumer) = forwarding();
	let other = NodeName {
		relay: crate::NodeId::new(9).unwrap(),
		marked: false,
	};
	let mut routed = routing(&subscriber);
	routed.receive(route(PEER)).unwrap();
	routed.receive(route(PEER)).unwrap();
	routed.receive(route(other)).unwrap();
	assert_eq!(routed.named[&PEER], 0);
	assert_eq!(routed.named[&other], 1);

	// Each floor files its batch under its own node.
	routed.receive(start("live/a")).unwrap();
	routed.receive(Wire::Floor { id: 0, revision: 1 }).unwrap();
	routed.receive(start("live/b")).unwrap();
	routed.receive(Wire::Floor { id: 1, revision: 1 }).unwrap();
	pump(&mut routed);
	assert_eq!(served(&routed), ["live/a", "live/b"]);
	let nodes: std::collections::BTreeSet<NodeName> = routed.served.claims.keys().map(|(node, _, _)| *node).collect();
	assert_eq!(nodes, [PEER, other].into_iter().collect());
}

/// ROUTE_END retires the route's ID and every claim under it, with no ANNOUNCE_END, so
/// naming either again closes the session.
#[kio::test]
async fn a_route_end_retires_its_claims() {
	let (subscriber, _consumer) = forwarding();
	let mut routed = routing(&subscriber);
	routed.receive(route(PEER)).unwrap();
	routed.receive(start("live/a")).unwrap();
	routed.receive(Wire::Floor { id: 0, revision: 1 }).unwrap();
	pump(&mut routed);
	assert_eq!(served(&routed), ["live/a"]);

	routed.receive(Wire::RouteEnd { id: 0 }).unwrap();
	pump(&mut routed);
	assert!(served(&routed).is_empty());
	for (what, msg) in [
		("the claim", Wire::End { id: 0, lost: false }),
		("the route", Wire::RouteEnd { id: 0 }),
	] {
		let again = routed.receive(msg);
		assert!(matches!(again, Err(Error::ProtocolViolation)), "{what}: {again:?}");
	}
}

/// A forwarding neighbour is trusted with the whole tree, so a permit that confines it
/// ends the session rather than narrowing what it sends.
#[kio::test]
async fn a_routing_neighbour_keeps_a_whole_permit() {
	let (subscriber, _consumer) = forwarding();
	let mut routed = routing(&subscriber);
	routed.limit(&Permit::default()).unwrap();
	// A grant that names everything confines nothing, as a relay's token for a peer does.
	routed.limit(&limited("")).unwrap();
	let narrowed = routed.limit(&limited("live"));
	assert!(
		matches!(narrowed, Err(Error::Stream(crate::StreamError::Unauthorized))),
		"{narrowed:?}"
	);
}

/// A session that closes leaves what it served in the origin, shown but unavailable,
/// for the node to hand to another session or let go.
#[kio::test]
async fn a_closed_session_leaves_its_claims_unavailable() {
	let (subscriber, consumer) = subscriber();
	let mut cursor = consumer.routes();
	let mut routed = asking(&subscriber, &Permit::default());
	routed.receive(start("room")).unwrap();
	pump(&mut routed);
	assert!(cursor.expect_next_active("room").await.available);

	drop(routed);
	assert!(!cursor.expect_next_active("room").await.available);
}

/// What a closed session leaves behind holds the origin, so the origin's teardown lets go
/// of the node holding it, or the two keep each other alive.
#[kio::test]
async fn a_torn_down_origin_lets_go_of_what_closed_sessions_left() {
	let (subscriber, consumer) = subscriber();
	let node = subscriber.origin.route_node().downgrade();
	let mut routed = asking(&subscriber, &Permit::default());
	routed.receive(start("room")).unwrap();
	pump(&mut routed);
	drop(routed);
	assert!(node.alive(), "the origin keeps what the session left");

	drop((subscriber, consumer));
	// The origin's driver tears it down once it sees the last owner gone.
	kio::clock::sleep(std::time::Duration::from_millis(1)).await;
	assert!(!node.alive(), "the node outlived its origin");
}

/// A reader waiting on what a closed session left does not hold up an origin nothing owns:
/// the claim goes offline, the request concludes, and the origin tears down.
#[kio::test]
async fn an_unowned_origin_lets_go_of_a_request_waiting_on_what_closed_sessions_left() {
	let (subscriber, consumer) = subscriber();
	let node = subscriber.origin.route_node().downgrade();
	let mut routed = asking(&subscriber, &Permit::default());
	routed.receive(start("room")).unwrap();
	pump(&mut routed);
	drop(routed);

	let mut request = std::pin::pin!(consumer.request("room", None));
	kio::clock::sleep(std::time::Duration::from_millis(1)).await;
	assert!(
		futures_util::poll!(request.as_mut()).is_pending(),
		"an owned origin waits for a session to serve the claim again"
	);

	drop(subscriber);
	let resolved = kio::clock::timeout(std::time::Duration::from_secs(1), request).await;
	assert!(matches!(resolved, Ok(Err(_))), "{:?}", resolved.map(|r| r.map(|_| ())));
	kio::clock::sleep(std::time::Duration::from_millis(1)).await;
	assert!(!node.alive(), "the node outlived its origin");
}

/// Prefixes named `head/0`, `head/1`, ... each padded to about `bytes`.
fn prefixes(head: &str, count: usize, bytes: usize) -> std::collections::BTreeSet<Path> {
	(0..count)
		.map(|i| Path::new(&format!("{head}/{i}{}", "x".repeat(bytes))).expect("a path"))
		.collect()
}

#[test]
fn a_set_past_one_request_is_asked_for_more_coarsely() {
	let fits =
		|set: &std::collections::BTreeSet<Path>| crate::lite::request_fits(set.iter(), crate::lite::Version::Lite07);
	let path = |path: &str| Path::new(path).expect("a path");

	// A set that fits is asked for as it is.
	let small = prefixes("a", 16, 64);
	assert_eq!(super::coarsen(small.clone(), &Default::default()), small);

	// Without a confined grant, what the prefixes share stands for them.
	let wide = prefixes("a", 17, 4000);
	assert!(!fits(&wide));
	assert_eq!(
		super::coarsen(wide.clone(), &Default::default()),
		[path("a")].into_iter().collect()
	);

	// Within a grant, each region's prefixes give way inside it, the largest group first,
	// and nothing is asked for above a region.
	let regions: std::collections::BTreeSet<Path> = [path("a"), path("b")].into_iter().collect();
	let mut both = wide.clone();
	both.extend(prefixes("b", 2, 64));
	let asked = super::coarsen(both, &regions);
	assert!(fits(&asked));
	assert!(asked.contains(&path("a")));
	assert_eq!(asked.len(), 3);

	// One prefix alone in each region gives way to its region.
	let regions: std::collections::BTreeSet<Path> = (0..17).map(|i| path(&format!("r{i}"))).collect();
	let alone: std::collections::BTreeSet<Path> = (regions.iter())
		.map(|region| path(&format!("{region}/{}", "x".repeat(4000))))
		.collect();
	assert!(!fits(&alone));
	let asked = super::coarsen(alone, &regions);
	assert!(fits(&asked));
	assert!(
		asked
			.iter()
			.all(|prefix| regions.iter().any(|region| prefix.has_prefix(region)))
	);
	assert_eq!(asked.len(), 17);

	// Regions too many on their own give way to the longest prefix at least two of them
	// share, up to the root, and none goes unasked.
	let mut regions = prefixes("g/h", 16, 4000);
	let lone = prefixes("g/i", 1, 4000);
	regions.extend(lone.iter().cloned());
	regions.insert(path("k"));
	assert!(!fits(&regions));
	let mut expected = lone;
	expected.extend([path("g/h"), path("k")]);
	assert_eq!(super::coarsen(regions.clone(), &regions), expected);
	let regions: std::collections::BTreeSet<Path> =
		(0..17).map(|i| path(&format!("r{i}/{}", "x".repeat(4000)))).collect();
	assert_eq!(
		super::coarsen(regions.clone(), &regions),
		[Path::empty()].into_iter().collect()
	);
}

/// A claim whose path this node cannot resolve lies in a prefix it cannot name, so
/// removing another prefix leaves it for the peer to end by its id.
#[kio::test]
async fn an_unresolved_claim_outlives_another_prefixs_removal() {
	let (subscriber, _consumer) = subscriber();
	let mut routed = Routed::new(&subscriber, 1, &Permit::default(), None, None).unwrap();
	routed.update([Open(Path::from_static("a"), subscriber.origin.snapshot("a"))]);
	routed.update([Open(Path::from_static("b"), subscriber.origin.snapshot("b"))]);
	pump(&mut routed);

	// A base and a rest that each fit a path, and together do not.
	let long = "x".repeat(Path::MAX_BYTES - 8);
	let literal = Wire::Start {
		suffix: PathRef::literal(Path::new(&format!("a/{long}")).unwrap()),
		identity: Identity::random(),
		claim: claim(0),
	};
	let unresolved = || Wire::Start {
		suffix: PathRef {
			base: 1,
			keep: 2,
			rest: Path::new(&long).unwrap(),
		},
		identity: Identity::random(),
		claim: claim(0),
	};
	routed.receive(literal).unwrap();
	routed.receive(unresolved()).unwrap();
	routed.receive(unresolved()).unwrap();
	assert!(routed.claims[&1].relative.is_none() && routed.claims[&2].relative.is_none());

	routed.update([Close(Path::from_static("b"))]);
	pump(&mut routed);
	routed.receive(Wire::End { id: 1, lost: false }).unwrap();

	// Once no earlier prefix is left for it to lie in, it goes with the rest.
	routed.update([Close(Path::from_static("a"))]);
	pump(&mut routed);
	assert!(routed.claims.is_empty());
	let ended = routed.receive(Wire::End { id: 2, lost: false });
	assert!(matches!(ended, Err(Error::ProtocolViolation)), "{ended:?}");
}

/// The node shows a peer's claim to the sessions it reaches before the session serving it
/// lands its route in the origin, each on its own task. A reader asking for the claim the
/// moment it hears of it waits for that route, and is not refused for want of it.
#[kio::test]
async fn a_request_for_a_claim_shown_waits_for_its_route() {
	use crate::model::ProduceTest;
	const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
	let version = crate::Version::lite(crate::lite::Version::Lite07);
	let (subscriber, _consumer) = forwarding();
	let mut upstream = asking(&subscriber, &Permit::default());

	// A reader on lite-07, served from the relay's origin.
	let reader = crate::origin::Config::new(std::num::NonZeroU64::new(3).unwrap()).produce();
	let (client, server) = crate::transport::memory::pair({
		let mut config = crate::transport::memory::Config::default();
		config.protocol = Some(version.alpn().to_string());
		config
	});
	let dial = crate::Client::new()
		.with_versions(version.into())
		.with_subscriber(reader.clone());
	let serve = crate::Server::new().with_versions(version.into()).with_publisher(
		subscriber
			.origin
			.consume()
			.with_unlisted(|_| panic!("an announced claim still landing its route is not an unlisted miss")),
	);
	let (_client, _server) = futures_util::future::join(
		async {
			let (session, driver) = dial.connect(kio::clock::now(), client).await.unwrap();
			drop(kio::clock::sim::spawn(crate::clock::run(driver)));
			session
		},
		async {
			let (session, driver) = serve.accept(kio::clock::now(), server).await.unwrap();
			drop(kio::clock::sim::spawn(crate::clock::run(driver)));
			session
		},
	)
	.await;

	// The claim reaches the node, which shows it to the reader, while the session it
	// arrived on has yet to land its route.
	upstream.receive(start("live")).unwrap();
	upstream.flush();
	let live = kio::clock::timeout(TIMEOUT, reader.consume().follow("live", None).unwrap().available())
		.await
		.expect("the reader hears of the claim")
		.unwrap()
		.expect("the claim is shown");
	// It asks at once, and its request reaches the relay before the route does.
	let _subscribing = kio::clock::sim::spawn(async move { live.track("video").unwrap().subscribe(None).await });
	kio::clock::sleep(std::time::Duration::from_millis(100)).await;

	// The route lands, and the request goes on to the session serving the claim. Refused
	// instead, the reader would wait for a route change that never comes.
	let stream = upstream.stream();
	while let Some(output) = stream.try_serve() {
		upstream.output(output);
	}
	let minted = kio::clock::timeout(
		TIMEOUT,
		kio::wait(|waiter| {
			upstream.poll(waiter);
			subscriber.sources.poll_pop(waiter)
		}),
	)
	.await
	.expect("the request reaches the claim")
	.unwrap();
	assert_eq!(minted.path.as_str(), "live");
}

/// Count `subscriber`'s sessions under the label `peer`.
fn counted(subscriber: &mut Subscriber) -> crate::stats::Registry {
	let registry = crate::stats::Registry::new(crate::stats::Config::new());
	let session = (registry.tier(crate::stats::Tier::default()))
		.session(crate::stats::SessionInfo::new(Path::from_static("peer")));
	subscriber.origin = subscriber.origin.clone().with_stats(session);
	registry
}

/// What `registry`'s one label counted on the route layer.
fn routes(registry: &crate::stats::Registry) -> crate::stats::Routes {
	let sessions = registry.snapshot().sessions();
	let [(_, presence)] = sessions.as_slice() else {
		panic!("one label: {sessions:?}");
	};
	presence.routes
}

/// A claim the limit leaves out counts as refused once, as it starts, and not again as it
/// changes or as a later limit takes it in and out.
#[kio::test]
async fn a_claim_outside_the_limit_counts_once() {
	let (mut subscriber, _consumer) = subscriber();
	let registry = counted(&mut subscriber);
	let public = limited("live/a/public");
	let mut routed = asking(&subscriber, &public);
	for msg in [start("live/a/public/x"), start("live/a/private/y")] {
		routed.receive(msg).unwrap();
	}
	routed.receive(Wire::Change { id: 1, claim: claim(1) }).unwrap();
	routed.limit(&limited("live")).unwrap();
	routed.limit(&public).unwrap();
	pump(&mut routed);
	let refused = routes(&registry).refused;
	assert_eq!((refused.scope, refused.total()), (1, 1), "{refused:?}");
}

/// A claim no broadcast may be named by never reaches the node, so no other session hears of
/// it, and costs its peer nothing else.
#[kio::test]
async fn an_unpublishable_claim_is_refused_alone() {
	for refused in ["live/a\nb", "live/../b", "live/*"] {
		let (mut subscriber, _consumer) = forwarding();
		let registry = counted(&mut subscriber);
		let mut routed = asking(&subscriber, &Permit::default());
		for msg in [start("live/a"), start(refused), start("live/c")] {
			routed.receive(msg).unwrap();
		}
		pump(&mut routed);
		assert_eq!(served(&routed), ["live/a", "live/c"]);
		assert!(routed.claims[&1].filed.is_empty(), "{refused:?} reached the node");
		let counts = routes(&registry).refused;
		assert_eq!((counts.scope, counts.total()), (1, 1), "{counts:?}");
		routed.receive(Wire::End { id: 1, lost: false }).unwrap();
		pump(&mut routed);
		assert_eq!(served(&routed), ["live/a", "live/c"]);
	}
}

/// A second routing neighbour of `subscriber`'s node, asking for the whole tree.
fn neighbour(subscriber: &Subscriber) -> node::Stream {
	let port = relay::Port {
		min_rtt: None,
		cost: 1,
		priority: 0,
		upstream: false,
		local: false,
		view_local: false,
		reach: false,
		role: relay::Role::Routing(NodeName::new(crate::NodeId::new(99).unwrap())),
	};
	let stream = subscriber.origin.route_node().connect(u64::MAX, port).unwrap();
	let whole = relay::Edit {
		remove: Vec::new(),
		add: vec![Path::empty()],
	};
	stream.recv(Msg::Ask(whole)).unwrap();
	stream
}

/// The paths of the claims, live or not, that the node told `stream` of since the last call.
fn told(stream: &node::Stream) -> Vec<String> {
	stream.flush();
	let mut told = Vec::new();
	while let Some(msg) = stream.try_wire() {
		if let Msg::Claims { changes, .. } = msg {
			told.extend(changes.into_iter().map(|((path, _), _)| path.to_string()));
		}
	}
	told
}

/// TEMPORARY MIGRATION, delete at the 0.24 version cut (see `path::sendable`): nor does a claim at
/// a path 0.22 refuses, whose relays would end their whole announce stream on it.
#[kio::test]
async fn a_claim_0_22_refuses_is_refused_alone() {
	let deep: &'static str = [r"a\/b"; Path::MAX_PARTS].join("/").leak();
	for refused in [r"live/a\/", r"live/a\//b", deep] {
		let (mut subscriber, _consumer) = forwarding();
		let registry = counted(&mut subscriber);
		let mut routed = asking(&subscriber, &Permit::default());
		for msg in [start("live/a"), start(refused), start("live/c")] {
			routed.receive(msg).unwrap();
		}
		pump(&mut routed);
		assert_eq!(served(&routed), ["live/a", "live/c"]);
		let counts = routes(&registry).refused;
		assert_eq!((counts.scope, counts.total()), (1, 1), "{counts:?}");
		routed.receive(Wire::End { id: 1, lost: false }).unwrap();
		pump(&mut routed);
		assert_eq!(served(&routed), ["live/a", "live/c"]);

		let (subscriber, _consumer) = forwarding();
		let mut routed = routing(&subscriber);
		let other = neighbour(&subscriber);
		routed.receive(route(PEER)).unwrap();
		routed.receive(start(refused)).unwrap();
		routed.receive(start("live/c")).unwrap();
		routed.receive(Wire::Floor { id: 0, revision: 1 }).unwrap();
		pump(&mut routed);
		assert_eq!(served(&routed), ["live/c"]);
		// Nor does the node hold it, so no other neighbour is told of it, now or as it changes.
		assert_eq!(told(&other), ["live/c"]);
		routed.receive(Wire::Change { id: 0, claim: claim(0) }).unwrap();
		routed.receive(Wire::Floor { id: 0, revision: 2 }).unwrap();
		pump(&mut routed);
		routed.receive(Wire::End { id: 0, lost: false }).unwrap();
		routed.receive(Wire::Floor { id: 0, revision: 3 }).unwrap();
		pump(&mut routed);
		assert!(told(&other).is_empty());
		assert_eq!(served(&routed), ["live/c"]);
	}
}

/// A forwarding neighbour's claim under such a name, from a relay that still admits one, is
/// not served here, and its session stays up.
#[kio::test]
async fn a_routing_neighbours_unpublishable_claim_is_not_served() {
	let (subscriber, _consumer) = forwarding();
	let mut routed = routing(&subscriber);
	routed.receive(route(PEER)).unwrap();
	routed.receive(start("live/a\nb")).unwrap();
	routed.receive(start("live/c")).unwrap();
	routed.receive(Wire::Floor { id: 0, revision: 1 }).unwrap();
	pump(&mut routed);
	assert_eq!(served(&routed), ["live/c"]);
}

/// A routing neighbour's withdrawals count as received, and an input the route layer
/// refuses counts the session closed by its kind.
#[kio::test]
async fn a_routing_neighbours_withdrawals_and_errors_count() {
	let (mut subscriber, _consumer) = forwarding();
	let registry = counted(&mut subscriber);
	let mut routed = routing(&subscriber);
	let far = NodeName {
		relay: crate::NodeId::new(8).unwrap(),
		..PEER
	};
	routed.receive(route(far)).unwrap();
	routed.receive(Wire::Drain { node: far }).unwrap();
	let hop = Hop { node: PEER, session: 1 };
	routed.receive(Wire::Dead { hop, far }).unwrap();
	pump(&mut routed);
	let counted = routes(&registry);
	assert_eq!((counted.received.drain, counted.received.dead), (1, 1), "{counted:?}");
	assert_eq!(counted.closed, Default::default());

	// A route whose path does not end at the neighbour that sent it.
	let Wire::Route { mut offer } = route(far) else {
		unreachable!()
	};
	offer.path = vec![Hop { node: far, session: 0 }].into();
	let err = routed.receive(Wire::Route { offer });
	assert!(matches!(err, Err(Error::ProtocolViolation)), "{err:?}");
	// The session's route stream counts the close, by the kind the route layer gave.
	assert_eq!(routed.closed(), crate::stats::RouteClose::Malformed);
}

/// An older relay names a neighbour that sent GOAWAY in a DRAIN, which the session takes,
/// counts, and otherwise ignores: only the relay's own route drains what it serves. One
/// naming a node on no route it offered closes the session.
#[kio::test]
async fn an_older_relays_drain_is_counted_and_ignored() {
	let (mut subscriber, _consumer) = forwarding();
	let registry = counted(&mut subscriber);
	let mut routed = routing(&subscriber);
	let node = |id| NodeName {
		relay: crate::NodeId::new(id).unwrap(),
		..PEER
	};
	routed.receive(route(node(8))).unwrap();
	routed.receive(start("live/a")).unwrap();
	routed.receive(Wire::Floor { id: 0, revision: 1 }).unwrap();
	pump(&mut routed);
	let drains = |routed: &Routed| -> Vec<bool> {
		(routed.served.claims.values())
			.map(|served| served.route.route.draining)
			.collect()
	};
	assert_eq!(drains(&routed), [false]);

	routed.receive(Wire::Drain { node: node(8) }).unwrap();
	pump(&mut routed);
	assert_eq!(drains(&routed), [false]);
	routed.receive(draining(node(8))).unwrap();
	pump(&mut routed);
	assert_eq!(drains(&routed), [true]);
	let counted = routes(&registry);
	assert_eq!((counted.received.drain, counted.sent.drain), (1, 0), "{counted:?}");

	let err = routed.receive(Wire::Drain { node: node(9) });
	assert!(matches!(err, Err(Error::ProtocolViolation)), "{err:?}");
}

/// A peer that declared no Node ID sends no routes: the close it earns is its role's.
#[kio::test]
async fn a_route_from_a_non_routing_peer_closes_for_its_role() {
	let (subscriber, _consumer) = subscriber();
	let mut routed = asking(&subscriber, &Permit::default());
	let err = routed.receive(route(PEER));
	assert!(matches!(err, Err(Error::ProtocolViolation)), "{err:?}");
	assert_eq!(routed.closed(), crate::stats::RouteClose::Role);
	// Noted once: an error the route layer gives no kind counts as malformed.
	assert_eq!(routed.closed(), crate::stats::RouteClose::Malformed);
}

/// A claim a peer forwards whose chain already names this relay came back to it: the node
/// takes it as lost, keeps the session, and counts it as looped.
#[kio::test]
async fn a_claim_back_through_this_relay_counts_as_looped() {
	let (mut subscriber, _consumer) = forwarding();
	let registry = counted(&mut subscriber);
	let mut routed = asking(&subscriber, &Permit::default());
	let mut looped = claim(0);
	looped.chain = vec![routed.me.relay];
	let start = |claim| Wire::Start {
		suffix: PathRef::literal(Path::from_static("live/a")),
		identity: Identity::random(),
		claim,
	};
	routed.receive(start(looped)).unwrap();
	pump(&mut routed);
	assert!(served(&routed).is_empty());
	let refused = routes(&registry).refused;
	assert_eq!((refused.looped, refused.total()), (1, 1), "{refused:?}");
}

/// A claim the origin refuses to serve counts once as its slot turns refused, not again
/// each time the node hands it over with its route changed.
#[kio::test]
async fn a_claim_refused_in_serve_counts_once_across_route_changes() {
	let (mut subscriber, _consumer) = forwarding();
	let registry = counted(&mut subscriber);
	subscriber.origin = subscriber.origin.exclude("live").unwrap();
	let mut routed = routing(&subscriber);
	let far = NodeName {
		relay: crate::NodeId::new(8).unwrap(),
		..PEER
	};
	routed.receive(route(far)).unwrap();
	routed.receive(start("live/a")).unwrap();
	routed.receive(Wire::Floor { id: 0, revision: 1 }).unwrap();
	pump(&mut routed);
	assert!(served(&routed).is_empty());
	assert_eq!(routes(&registry).refused.scope, 1);

	// The route drains, so the node hands the claim over again with its new rank.
	routed.receive(draining(far)).unwrap();
	pump(&mut routed);
	let refused = routes(&registry).refused;
	assert_eq!((refused.scope, refused.total()), (1, 1), "{refused:?}");
}

/// A session that once held a burst of the peer's routes and claims gives back the room for
/// them once they end, rather than holding it for as long as the session lives.
#[kio::test]
async fn ended_routes_and_claims_give_back_their_room() {
	const BURST: u64 = 1024;
	// Far below room for the whole burst, whatever the table rounds to.
	const DRAINED: usize = BURST as usize / 8;

	let (subscriber, _consumer) = forwarding();
	let mut routed = routing(&subscriber);
	routed.receive(route(PEER)).unwrap();
	for i in 0..BURST {
		let suffix = PathRef::literal(Path::new(&format!("live/{i}")).unwrap());
		let identity = Identity::random();
		let claim = claim(0);
		routed
			.receive(Wire::Start {
				suffix,
				identity,
				claim,
			})
			.unwrap();
	}
	assert_eq!(routed.pending.live.len(), BURST as usize);
	routed.receive(Wire::Floor { id: 0, revision: 1 }).unwrap();
	pump(&mut routed);
	assert_eq!(served(&routed).len(), BURST as usize);

	for id in 0..BURST {
		routed.receive(Wire::End { id, lost: false }).unwrap();
	}
	routed.receive(Wire::Floor { id: 0, revision: 2 }).unwrap();
	pump(&mut routed);
	assert!(served(&routed).is_empty());

	// Routes to as many other nodes, each ended.
	for relay in 0..BURST {
		let node = NodeName {
			relay: crate::NodeId::new(100 + relay).unwrap(),
			marked: false,
		};
		routed.receive(route(node)).unwrap();
	}
	for id in 1..=BURST {
		routed.receive(Wire::RouteEnd { id }).unwrap();
	}
	pump(&mut routed);

	let tables = [
		("claims", routed.claims.capacity()),
		("served", routed.served.claims.capacity()),
		("batch", routed.pending.live.capacity()),
		("routes", routed.routes.capacity()),
		("named", routed.named.capacity()),
	];
	for (table, capacity) in tables {
		assert!(capacity <= DRAINED, "{table}: {capacity}");
	}
}

/// A peer's claim on a node limited to exact paths is filed where the origin files a producer's:
/// at each exact path beneath it that the permit covers and the origin publishes, in the space
/// of the origin's root. At an exact path, it is filed only there when shown where it was made,
/// since it may be a broadcast, and at the exact paths beneath too when shown beneath that.
#[test]
fn a_claim_on_an_exact_origin_is_filed_at_its_exact_paths() {
	let paths = |paths: &[&str]| paths.iter().map(|path| Path::new(path).unwrap()).collect::<Vec<_>>();
	let (origin, _driver) =
		crate::origin::Producer::new(crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()));
	let filed = |origin: &crate::origin::Producer, permit: &Permit, path: &str, above: u64| {
		super::filing(
			origin,
			origin.root(),
			&crate::auth::Members::from(origin.allowed()).intersect(&crate::auth::View::from(permit).limit),
			&Path::new(path).unwrap(),
			&claim(above),
		)
		.iter()
		.map(ToString::to_string)
		.collect::<Vec<_>>()
	};

	// Only what the permit covers.
	let exact = origin.scope_exact("", &paths(&["room", "lobby"])).unwrap();
	assert_eq!(filed(&exact, &limited("room"), "", 0), ["room"]);
	assert_eq!(filed(&exact, &Permit::default(), "", 0), ["lobby", "room"]);

	// Between nested exact paths, at the deeper one; at an exact path, only there, since the
	// peer's announcement may be a broadcast, unless shown beneath where the claim was made.
	let nested = origin.scope_exact("t", &paths(&["room", "room/a/b"])).unwrap();
	assert_eq!(filed(&nested, &Permit::default(), "t/room/a", 0), ["t/room/a/b"]);
	assert_eq!(filed(&nested, &Permit::default(), "t/room", 0), ["t/room"]);
	assert_eq!(
		filed(&nested, &Permit::default(), "t/room", 1),
		["t/room", "t/room/a/b"]
	);

	// Not at an exact path the origin no longer publishes.
	let excluded = nested.exclude("room/a/b").unwrap();
	assert!(filed(&excluded, &Permit::default(), "t/room/a", 0).is_empty());
}

/// A limit change re-files only the claims a changed prefix reaches, which leaves every
/// claim filed where re-filing them all would: checked over seeded runs of claims and limits
/// drawn from one small tree, so they nest, overlap, and repeat: 128 runs on an origin
/// without exact paths, then 128 on origins limited to exact paths, with claims shown at or
/// beneath where they were made, each from its own seed.
#[kio::test]
async fn a_limit_change_files_every_claim_as_a_full_refile_would() {
	const PATHS: [&str; 10] = ["a", "a/b", "a/b!", "a/b!/c", "a/b/c", "a/c", "b", "b/a", "b/a/d", "c"];
	for (exact, mut seed) in [(false, 0x5eed_f11e_u64), (true, 0x5eed_e8ac)] {
		let mut next = move |below: usize| {
			seed ^= seed << 13;
			seed ^= seed >> 7;
			seed ^= seed << 17;
			(seed % below as u64) as usize
		};
		for _ in 0..128 {
			let (mut subscriber, _consumer) = subscriber();
			if exact {
				let exact: Vec<Path> = (0..4).map(|_| Path::new(PATHS[next(PATHS.len())]).unwrap()).collect();
				subscriber.origin = subscriber.origin.scope_exact("", &exact).unwrap();
			}
			let mut routed = asking(&subscriber, &Permit::default());
			for _ in 0..next(12) {
				let path = Path::new(PATHS[next(PATHS.len())]).unwrap();
				// Shown beneath where it was made, a claim spreads over the exact paths beneath it.
				let above = match exact {
					true => next(path.parts().count() + 1) as u64,
					false => 0,
				};
				let start = Wire::Start {
					suffix: PathRef::literal(path),
					identity: Identity::random(),
					claim: claim(above),
				};
				routed.receive(start).unwrap();
			}
			for _ in 0..8 {
				let permit = match next(4) {
					0 => Permit::default(),
					_ => Permit::limited(
						(0..next(4))
							.map(|_| crate::Prefix::try_from(PATHS[next(PATHS.len())]).unwrap())
							.collect(),
					),
				};
				routed.limit(&permit).unwrap();
				let scope = permit.limiting(subscriber.origin.allowed());
				for wire in routed.claims.values() {
					let path = wire.path.as_ref().unwrap();
					let relative = path.strip_prefix(&routed.root).unwrap();
					// Nothing is filed for a path the origin would refuse, and an origin limited to exact
					// paths files where it files a producer's claim.
					let covers = |at: &Path| {
						at.strip_prefix(&routed.root)
							.is_some_and(|at| scope.matches(at.as_str()))
					};
					let spread = wire.claim.item.above > 0;
					let exact = match subscriber.origin.publishable(path) {
						true => (subscriber.origin.filed_exact(path, spread, covers))
							.map(|filed| filed.into_iter().map(|(at, _)| at).collect()),
						false => Some(Vec::new()),
					};
					let mut filing: Vec<_> = exact.unwrap_or_else(|| {
						crate::origin::filed(&scope, &relative, |p| {
							routed
								.root
								.join(p)
								.is_ok_and(|path| subscriber.origin.publishable(&path))
						})
						.into_iter()
						.map(|(p, _)| routed.root.join(&p).unwrap())
						.collect()
					});
					filing.sort();
					assert_eq!(wire.filed, filing, "{path} under {permit:?}");
				}
			}
		}
	}
}

/// A claim broader than a limit prefix holding an escaped `/` is `Above` it by the
/// prefix's segments, not by every `/` in it, so the receiver's bound still admits it.
#[kio::test]
async fn a_claim_filed_at_an_escaped_limit_counts_its_segments() {
	let (subscriber, consumer) = subscriber();
	let mut cursor = consumer.routes();
	let mut routed = asking(&subscriber, &limited(r"a\/b/c"));
	routed.receive(start("")).unwrap();
	pump(&mut routed);
	assert_eq!(served(&routed), [r"a\/b/c"]);
	assert_eq!(cursor.expect_next_active(r"a\/b/c").await.lane.above, 2);
}

/// A claim before the peer's first ANNOUNCE_OK answers nothing it was asked, so it closes
/// the session as unasked, even one the limit leaves out, which never reaches the node.
#[kio::test]
async fn a_claim_before_the_first_answer_is_unasked() {
	for path in ["room", "other/x"] {
		let (subscriber, _consumer) = subscriber();
		let mut routed = Routed::new(&subscriber, 1, &limited("room"), None, None).unwrap();
		let err = routed.receive(start(path));
		assert!(matches!(err, Err(Error::ProtocolViolation)), "{err:?}");
		assert_eq!(routed.closed(), crate::stats::RouteClose::Unasked);
	}
}

/// A second live claim of the same path and Identity under another Announce ID breaks the
/// rule for a peer that exchanges no routes, wherever the node files it. Once the first
/// ends, the pair is free again.
#[kio::test]
async fn a_second_live_claim_of_one_broadcast_is_refused() {
	for permit in [Permit::default(), limited("elsewhere")] {
		let (subscriber, _consumer) = subscriber();
		let mut routed = asking(&subscriber, &permit);
		let identity = Identity::random();
		let start = || Wire::Start {
			suffix: PathRef::literal(Path::from_static("room")),
			identity: identity.clone(),
			claim: claim(0),
		};
		routed.receive(start()).unwrap();
		// Another Identity at the same path is another broadcast.
		routed.receive(self::start("room")).unwrap();
		let err = routed.receive(start());
		assert!(matches!(err, Err(Error::ProtocolViolation)), "{err:?}");

		drop(routed);
		let (subscriber, _consumer) = self::subscriber();
		let mut routed = asking(&subscriber, &permit);
		routed.receive(start()).unwrap();
		routed.receive(Wire::End { id: 0, lost: false }).unwrap();
		routed.receive(start()).unwrap();
	}
}

/// The paths a fresh listing of `consumer` shows a route at that a route reaches.
async fn reachable(consumer: &crate::origin::Consumer) -> Vec<String> {
	let mut cursor = consumer.routes();
	listed(&mut cursor, &mut Default::default()).await
}

/// The paths `cursor` shows a route at that a route reaches, with what it showed before in `shown`.
async fn listed(
	cursor: &mut crate::origin::Routes,
	shown: &mut std::collections::BTreeMap<String, bool>,
) -> Vec<String> {
	use crate::origin::RouteKind;
	while let Ok(Some(event)) = kio::clock::timeout(std::time::Duration::from_secs(1), cursor.next()).await {
		let prefix = event.announce.prefix.to_string();
		match event.kind {
			RouteKind::End | RouteKind::Offline => shown.remove(&prefix),
			_ => shown.insert(prefix, event.announce.route.available),
		};
	}
	(shown.iter())
		.filter(|(_, available)| **available)
		.map(|(prefix, _)| prefix.clone())
		.collect()
}

/// A subscriber whose origin is limited to exactly `paths`, with the consumer of the whole origin.
fn exact(paths: &[&str]) -> (Subscriber, crate::origin::Consumer) {
	let (mut subscriber, consumer) = subscriber();
	let paths: Vec<Path> = paths.iter().map(|path| Path::new(path).unwrap()).collect();
	subscriber.origin = subscriber.origin.scope_exact("", &paths).unwrap();
	(subscriber, consumer)
}

/// A claim at `path` from the peer.
fn started(path: &'static str, claim: Claim<Attr>) -> Wire {
	Wire::Start {
		suffix: PathRef::literal(Path::from_static(path)),
		identity: Identity::random(),
		claim,
	}
}

/// A peer's claim filed between nested exact paths keeps the lowest link priority on its way, as
/// every claim the node serves does, so a route through a demoted upstream still ranks behind.
#[kio::test]
async fn a_claim_between_exact_paths_keeps_its_link_priority() {
	let (subscriber, consumer) = exact(&["room", "room/a/b"]);
	let mut cursor = consumer.routes();
	let mut routed = asking(&subscriber, &Permit::default());
	routed
		.receive(started(
			"room/a",
			Claim {
				priority: -3,
				..claim(0)
			},
		))
		.unwrap();
	pump(&mut routed);
	assert_eq!(cursor.expect_next_active("room/a/b").await.lane.above, 1);
	let [(_, served)] = routed.served.claims.iter().collect::<Vec<_>>()[..] else {
		panic!("served once");
	};
	assert_eq!(served.route.route.lane.priority, Some(-3));
}

/// A peer's claim first heard unavailable between nested exact paths is not filed at all, as the
/// node holds back any claim no route was ever heard to reach, so it never shadows a working route.
#[kio::test]
async fn an_unavailable_claim_between_exact_paths_shadows_nothing() {
	let (subscriber, consumer) = exact(&["room", "room/a/b"]);
	let _working = subscriber.origin.claim("room", Default::default()).unwrap();
	let mut routed = asking(&subscriber, &Permit::default());
	routed
		.receive(started(
			"room/a",
			Claim {
				unavailable: true,
				..claim(0)
			},
		))
		.unwrap();
	pump(&mut routed);
	assert!(served(&routed).is_empty());
	assert_eq!(reachable(&consumer).await, ["room", "room/a/b"]);
	let mut listing = consumer.routes();
	while let Ok(Some(event)) = kio::clock::timeout(std::time::Duration::from_secs(1), listing.next()).await {
		assert!(event.announce.route.node.is_none(), "{event:?}");
	}
}

/// A peer that finished its stream answers nothing more: a later permit change files none of its
/// claims again, between exact paths or not.
#[kio::test]
async fn a_permit_change_after_finish_files_nothing() {
	let (subscriber, consumer) = exact(&["room/a", "room/b"]);
	let mut routed = asking(&subscriber, &Permit::default());
	routed.receive(start("room")).unwrap();
	pump(&mut routed);
	assert_eq!(reachable(&consumer).await, ["room/a", "room/b"]);

	routed.finish();
	pump(&mut routed);
	assert!(reachable(&consumer).await.is_empty());
	routed.limit(&limited("room/a")).unwrap();
	pump(&mut routed);
	assert!(reachable(&consumer).await.is_empty());
	routed.limit(&Permit::default()).unwrap();
	pump(&mut routed);
	assert!(reachable(&consumer).await.is_empty());
}

/// A peer that leaves before its initial set is in releases the origin's readers, but the
/// session never reads as holding that set.
#[kio::test]
async fn a_peer_leaving_first_never_syncs_the_session() {
	let (mut subscriber, _consumer) = exact(&["room"]);
	let (landing, unsynced) = crate::model::Landing::new();
	subscriber.origin = subscriber.origin.clone().with_landing(landing);
	let mut routed = asking(&subscriber, &Permit::default());
	assert_eq!(*unsynced.read(), 1);
	routed.finish();
	routed.finish();
	routed.release();
	assert_eq!(*unsynced.read(), 1);
}

/// A claim of `identity` at `path` from the peer.
fn started_as(path: &str, identity: &Identity, claim: Claim<Attr>) -> Wire {
	Wire::Start {
		suffix: PathRef::literal(Path::new(path).unwrap()),
		identity: identity.clone(),
		claim,
	}
}

/// What the session serves into the origin that a route reaches: each path and identity with the
/// Above, epoch and cost of the claim the node holds there.
fn held(routed: &Routed) -> std::collections::BTreeMap<(Path, Identity), (u8, u64, crate::origin::Cost)> {
	(routed.served.claims.iter())
		.filter(|(_, served)| served.route.route.available)
		.map(|((_, path, identity), served)| {
			let route = &served.route.route;
			(
				(path.clone(), identity.clone()),
				(route.lane.above, route.epoch, route.cost),
			)
		})
		.collect()
}

/// A source claiming the root through exact `room` and `room/a/b` shows its claim at both, and a
/// node limited to those paths files the first at both too. Either claim ending leaves the other
/// filed at `room/a/b`, and the filing goes only with the last of them.
#[kio::test]
async fn overlapping_filings_of_one_identity_outlive_either_claim() {
	for first in [0, 1] {
		let (subscriber, _consumer) = exact(&["room", "room/a/b"]);
		let mut routed = asking(&subscriber, &Permit::default());
		let identity = Identity::random();
		routed.receive(started_as("room", &identity, claim(1))).unwrap();
		routed.receive(started_as("room/a/b", &identity, claim(3))).unwrap();
		pump(&mut routed);
		assert_eq!(served(&routed), ["room", "room/a/b"], "{first}");

		// A broadcast takes over one of the source's paths, which moves the claim it showed there:
		// lost, since the claim itself goes on. An ended claim ends every copy the node holds.
		routed.receive(Wire::End { id: first, lost: true }).unwrap();
		pump(&mut routed);
		let left: &[&str] = match first {
			0 => &["room/a/b"],
			_ => &["room", "room/a/b"],
		};
		assert_eq!(served(&routed), left, "{first}");
		let deeper = (Path::from_static("room/a/b"), identity.clone());
		assert_eq!(held(&routed)[&deeper].0, 3, "{first}");

		routed
			.receive(Wire::End {
				id: 1 - first,
				lost: true,
			})
			.unwrap();
		pump(&mut routed);
		assert!(served(&routed).is_empty(), "{first}");
	}
}

/// The node holds, at each place and for each identity, the claim a fresh look at every live claim
/// of the peer ranks first, however the peer's claims of one identity overlap as they start,
/// change and end and as the permit moves: checked over seeded runs on origins limited to exact
/// paths drawn from one small tree, so they nest, with claims of two identities shown at or
/// beneath where they were made.
#[kio::test]
async fn overlapping_claims_are_held_as_a_fresh_look_would() {
	const PATHS: [&str; 8] = ["a", "a/b", "a/b/c", "a/b/c/d", "a/c", "b", "b/a", "b/a/d"];
	let mut seed: u64 = 0x5eed_0f1a;
	let mut next = move |below: usize| {
		seed ^= seed << 13;
		seed ^= seed >> 7;
		seed ^= seed << 17;
		(seed % below as u64) as usize
	};
	let identities = [Identity::random(), Identity::random()];
	for _ in 0..128 {
		let exact: Vec<&str> = (0..4).map(|_| PATHS[next(PATHS.len())]).collect();
		let (subscriber, _consumer) = self::exact(&exact);
		let mut routed = asking(&subscriber, &Permit::default());
		// The live claims by Announce ID: path, identity and claim.
		let mut live: std::collections::BTreeMap<u64, (Path, Identity, Claim<Attr>)> = Default::default();
		let mut started = 0;
		for _ in 0..24 {
			match next(6) {
				0..=2 => {
					let path = Path::new(PATHS[next(PATHS.len())]).unwrap();
					let identity = identities[next(identities.len())].clone();
					if live.values().any(|(at, of, _)| *at == path && *of == identity) {
						continue;
					}
					// Of a cost of its own, so the node shows which of two claims tying otherwise it holds.
					let claim = Claim {
						item: Attr::new(next(2) as u64).with_above(next(path.parts().count() + 1) as u64),
						cost: next(4) as u64,
						..claim(0)
					};
					routed
						.receive(started_as(path.as_str(), &identity, claim.clone()))
						.unwrap();
					live.insert(started, (path, identity, claim));
					started += 1;
				}
				3 if !live.is_empty() => {
					let id = *live.keys().nth(next(live.len())).unwrap();
					let (path, _, claim) = live.get_mut(&id).unwrap();
					claim.item.above = next(path.parts().count() + 1) as u64;
					let claim = claim.clone();
					routed.receive(Wire::Change { id, claim }).unwrap();
				}
				4 if !live.is_empty() => {
					let id = *live.keys().nth(next(live.len())).unwrap();
					live.remove(&id);
					// Lost, as a claim moved off a path is: an ended one ends every copy of it.
					routed.receive(Wire::End { id, lost: true }).unwrap();
				}
				5 => {
					let permit = match next(3) {
						0 => Permit::default(),
						_ => limited(PATHS[next(PATHS.len())]),
					};
					routed.limit(&permit).unwrap();
				}
				_ => continue,
			}
			pump(&mut routed);

			// Each live claim's filing, and the claim ranking first at each place: the closest to
			// its own path, then the newest, then the one shown deepest. Its cost carries the link's.
			let mut expected: std::collections::BTreeMap<(Path, Identity), _> = Default::default();
			for (path, identity, claim) in live.values() {
				let depth = path.parts().count();
				for at in super::filing(&subscriber.origin, &routed.root, &routed.scope, path, claim) {
					let above = claim.item.above + (at.parts().count() - depth) as u64;
					let rank = (above, std::cmp::Reverse(claim.item.epoch), std::cmp::Reverse(depth));
					let held = (above as u8, claim.item.epoch, crate::origin::Cost::new(claim.cost + 1));
					let first = expected.entry((at, identity.clone())).or_insert((rank, held));
					if rank < first.0 {
						*first = (rank, held);
					}
				}
			}
			let expected: std::collections::BTreeMap<_, _> =
				(expected.into_iter()).map(|(key, (_, held))| (key, held)).collect();
			assert_eq!(held(&routed), expected, "exact {exact:?}");

			// Each claim is counted at each place it is filed, or once while it is filed nowhere.
			let mut counted = (0, 0);
			for wire in routed.claims.values() {
				counted.0 += wire.filed.len().max(1);
				counted.1 += match wire.filed.is_empty() {
					true => wire.path.as_ref().unwrap().len(),
					false => wire.filed.iter().map(|at| at.len()).sum(),
				};
			}
			assert_eq!(taken(&subscriber, usize::MAX, usize::MAX), counted, "exact {exact:?}");
		}
	}
}

/// A peer's claim at exact `room` with nested exact `room/a/b` changes how far above `room` it was
/// made, in the same run: shown where it was made, the filing at `room` serves `room/a/b` too, and
/// shown beneath, it serves only `room`, whichever way the change goes. A covering listing for a
/// reader limited to `room/a/b`, open across the change, shows it at `room` only while it serves
/// that, and a request for `room/a/b` is served through it.
#[kio::test]
async fn a_change_of_above_moves_what_an_exact_filing_serves() {
	const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
	let (subscriber, consumer) = exact(&["room", "room/a/b"]);
	let deeper = consumer.scope_exact("", &[Path::from_static("room/a/b")]).unwrap();
	let identity = Identity::random();
	let change = |above| Wire::Change {
		id: 0,
		claim: claim(above),
	};
	for (start, then) in [(1, 0), (0, 1)] {
		let mut routed = asking(&subscriber, &Permit::default());
		// The peer's initial set is in, so a request no longer waits for it.
		routed.receive(Wire::Synced { prefix: 0 }).unwrap();
		routed.release();
		routed.receive(started_as("room", &identity, claim(start))).unwrap();
		pump(&mut routed);
		let mut listing = deeper.clone().covering().routes();
		let mut shown = Default::default();
		let before: &[&str] = match start {
			0 => &["room"],
			_ => &["room/a/b"],
		};
		assert_eq!(listed(&mut listing, &mut shown).await, before);
		routed.receive(change(then)).unwrap();
		pump(&mut routed);
		match then {
			0 => {
				assert_eq!(served(&routed), ["room"]);
				assert_eq!(listed(&mut listing, &mut shown).await, ["room"]);
				let _request = kio::clock::sim::spawn({
					let consumer = consumer.clone();
					async move { consumer.request("room/a/b", None).await.map(|_| ()) }
				});
				let minted = kio::clock::timeout(
					TIMEOUT,
					kio::wait(|waiter| {
						routed.poll(waiter);
						subscriber.sources.poll_pop(waiter)
					}),
				)
				.await
				.expect("the request reaches the claim at `room`")
				.unwrap();
				assert_eq!(minted.path.as_str(), "room/a/b");
			}
			_ => {
				assert_eq!(served(&routed), ["room", "room/a/b"]);
				assert_eq!(listed(&mut listing, &mut shown).await, ["room/a/b"]);
			}
		}
		routed.receive(Wire::End { id: 0, lost: false }).unwrap();
		pump(&mut routed);
		assert!(served(&routed).is_empty());
	}
}

#[kio::test]
async fn initially_unavailable_filing_cannot_hide_a_covering_claim() {
	let (subscriber, _consumer) = exact(&["room", "room/a/b"]);
	let mut routed = asking(&subscriber, &Permit::default());
	let identity = Identity::random();
	let mut unavailable = claim(3);
	unavailable.unavailable = true;
	routed
		.receive(started_as("room/a/b", &identity, unavailable.clone()))
		.unwrap();
	routed.receive(started_as("room", &identity, claim(1))).unwrap();
	pump(&mut routed);
	assert_eq!(served(&routed), ["room", "room/a/b"]);

	routed.receive(Wire::Change { id: 0, claim: claim(3) }).unwrap();
	routed
		.receive(Wire::Change {
			id: 0,
			claim: unavailable,
		})
		.unwrap();
	pump(&mut routed);
	assert_eq!(served(&routed), ["room"]);

	// Revoking the filing forgets the run. Widening cannot take it again while unavailable.
	routed.limit(&limited("elsewhere")).unwrap();
	routed.limit(&Permit::default()).unwrap();
	pump(&mut routed);
	assert_eq!(served(&routed), ["room", "room/a/b"]);
}

#[kio::test]
async fn looped_filing_cannot_displace_a_covering_claim() {
	let (subscriber, _consumer) = exact(&["room", "room/a/b"]);
	let mut routed = asking(&subscriber, &Permit::default());
	let identity = Identity::random();
	routed.receive(started_as("room", &identity, claim(1))).unwrap();
	let mut looped = claim(3);
	looped.chain.push(routed.me.relay);
	routed
		.receive(started_as("room/a/b", &identity, looped.clone()))
		.unwrap();
	pump(&mut routed);
	assert_eq!(served(&routed), ["room", "room/a/b"]);
	routed.limit(&limited("elsewhere")).unwrap();
	routed.limit(&Permit::default()).unwrap();
	pump(&mut routed);
	assert_eq!(served(&routed), ["room", "room/a/b"]);

	let mut clean = claim(3);
	clean.cost = 7;
	routed.receive(Wire::Change { id: 1, claim: clean }).unwrap();
	pump(&mut routed);
	let deeper = (Path::from_static("room/a/b"), identity);
	assert_eq!(held(&routed)[&deeper].2, crate::origin::Cost::new(8));
	routed.receive(Wire::Change { id: 1, claim: looped }).unwrap();
	pump(&mut routed);
	assert_eq!(served(&routed), ["room", "room/a/b"]);
}

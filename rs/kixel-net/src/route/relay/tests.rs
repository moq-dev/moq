use super::*;

const ROOT: &str = "";

fn p(path: &str) -> Path {
	Path::new(path).expect("a path")
}

fn node(relay: Id) -> NodeName {
	NodeName { relay, marked: false }
}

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

type Relay = Router<usize, u64, u64>;

fn relay(me: Id) -> Relay {
	Router::new(node(me), debounce(HOP))
}

/// Connect `peer` and exchange asks, as the session's first messages do.
fn open<A: Item>(router: &mut Router<usize, u64, A>, peer: usize, role: Role) {
	router.connect(peer, port(role.clone())).unwrap();
	router.recv(peer, Msg::Edited).unwrap();
	let ask = match role {
		Role::Routing(_) => vec![p(ROOT)],
		Role::Scoped(_) | Role::Endpoint => Vec::new(),
	};
	if !ask.is_empty() {
		router
			.edit(
				peer,
				Edit {
					remove: Vec::new(),
					add: ask,
				},
			)
			.unwrap();
	}
}

fn live(cost: Metric) -> Change<u64> {
	Change::Live(Claim {
		item: 0,
		cost,
		priority: i8::MAX,
		draining: false,
		unavailable: false,
		chain: Vec::new(),
		marked: false,
	})
}

/// A route from routing neighbour `via`, as `node(via)`, to forwarding node `origin`.
fn route(origin: Id, via: Id, cost: Metric) -> Msg<u64, Run> {
	let path = vec![
		Hop {
			node: node(origin),
			session: 0,
		},
		Hop {
			node: node(via),
			session: 1,
		},
	];
	Msg::Route {
		origin: node(origin),
		offer: Some(Offer {
			path: path.into(),
			draining: false,
			priority: i8::MAX,
			cost,
			marked: false,
		}),
	}
}

/// Attributes with an epoch and a distance, as a restarted publisher's claims, or a
/// broader claim presented at a narrower path, carry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Run {
	epoch: u64,
	above: u64,
}

impl Item for Run {
	fn lowered(&self, by: u64) -> Self {
		Self {
			above: self.above + by,
			..*self
		}
	}

	fn above(&self) -> u64 {
		self.above
	}

	fn epoch(&self) -> u64 {
		self.epoch
	}
}

/// A claim exactly at its path, at `epoch`.
fn run(epoch: u64) -> Run {
	Run { epoch, above: 0 }
}

fn claim(item: Run, cost: Metric) -> Change<Run> {
	Change::Live(Claim {
		item,
		cost,
		priority: i8::MAX,
		draining: false,
		unavailable: false,
		chain: Vec::new(),
		marked: false,
	})
}

/// A request for a path under a claim follows the most specific claim covering it, as
/// a neighbour asking for that path is shown.
#[test]
fn a_request_follows_the_claim_covering_it() {
	let mut router = relay(1);
	open(&mut router, 2, Role::Endpoint);
	open(&mut router, 3, Role::Endpoint);
	let announce = |path: &str| Msg::Announce {
		changes: vec![((p(path), 7), live(0))],
	};
	router.recv(2, announce("live")).unwrap();
	router.recv(3, announce("live/a")).unwrap();
	let me = router.me();
	for (path, endpoint) in [("live", 2), ("live/b/x", 2), ("live/a", 3), ("live/a/x", 3)] {
		let broadcast = (p(path), 7);
		assert_eq!(router.pick(&broadcast), Some(me), "{path}");
		assert_eq!(router.step(me, &broadcast, None), Some(Next::Local(endpoint)), "{path}");
	}
	for broadcast in [(p("other"), 7), (p("live/a"), 8)] {
		assert_eq!(router.pick(&broadcast), None, "{broadcast:?}");
		assert_eq!(router.step(me, &broadcast, None), None, "{broadcast:?}");
	}
	// The narrower claim lost, a request under it fails closed, even one already
	// naming this node, until the reader lets it go.
	router
		.recv(
			3,
			Msg::Announce {
				changes: vec![((p("live/a"), 7), Change::Lost)],
			},
		)
		.unwrap();
	let under = (p("live/a/x"), 7);
	assert_eq!(router.pick(&under), None);
	assert_eq!(router.step(me, &under, None), None);
	router.timeout(router.deadline().expect("a debounce"));
	assert_eq!(router.pick(&under), Some(me));
	assert_eq!(router.step(me, &under, None), Some(Next::Local(2)));
}

/// A neighbour routes to a node before that node's claims reach it, and refuses a request
/// for one it has not heard. A request follows a claim only through a neighbour whose own
/// copy holds it, and through the cheaper one once that copy catches up.
#[test]
fn a_request_follows_only_a_neighbour_that_holds_the_claim() {
	let mut router = Router::<usize, u64, Run>::new(node(1), debounce(HOP));
	open(&mut router, 2, Role::Routing(node(2)));
	open(&mut router, 3, Role::Routing(node(3)));
	let broadcast = (p("live"), 7);
	let claims = |floor| Msg::Claims {
		origin: node(5),
		changes: vec![(broadcast.clone(), claim(run(1), 0))],
		floor,
	};
	// Both route to node 5, the cheaper through 2, whose copy of its claims is empty.
	router.recv(2, route(5, 2, 1)).unwrap();
	router.recv(3, route(5, 3, 2)).unwrap();
	router.recv(3, claims(1)).unwrap();
	assert_eq!(router.best(node(5)).map(|(via, _)| via), Some(2));
	let ways = |router: &Router<usize, u64, Run>| {
		(router.ways(&broadcast).into_iter())
			.map(|way| (way.next, way.closest))
			.collect::<Vec<_>>()
	};
	assert_eq!(ways(&router), [(Next::Via(3), true)]);
	assert_eq!(router.step(node(5), &broadcast, None), Some(Next::Via(3)));
	router.recv(2, claims(1)).unwrap();
	assert_eq!(ways(&router), [(Next::Via(2), true), (Next::Via(3), false)]);
	assert_eq!(router.step(node(5), &broadcast, None), Some(Next::Via(2)));
}

/// Each claimant's best route is the way this node sends on, whichever claimant a reader
/// here follows: `exported` marks one way per claimant, `closest` one per broadcast.
#[test]
fn each_claimant_exports_its_best_way() {
	let mut router = Router::<usize, u64, Run>::new(node(1), debounce(HOP));
	open(&mut router, 2, Role::Routing(node(2)));
	open(&mut router, 3, Role::Routing(node(3)));
	let broadcast = (p("live"), 7);
	// Node 5 is cheaper through 2 than through 3; node 4, only through 3, costs more still.
	for (origin, via, cost) in [(5, 2, 1), (5, 3, 2), (4, 3, 3)] {
		router.recv(via, route(origin, via as Id, cost)).unwrap();
		let claims = Msg::Claims {
			origin: node(origin),
			changes: vec![(broadcast.clone(), claim(run(1), 0))],
			floor: 1,
		};
		router.recv(via, claims).unwrap();
	}
	let mut ways: Vec<_> = (router.ways(&broadcast).into_iter())
		.map(|way| (way.origin, way.next, way.closest, way.exported))
		.collect();
	ways.sort_by_key(|(origin, next, ..)| {
		let (Next::Via(session) | Next::Local(session)) = *next;
		(origin.relay, session)
	});
	assert_eq!(
		ways,
		[
			(node(4), Next::Via(3), false, true),
			(node(5), Next::Via(2), true, true),
			(node(5), Next::Via(3), false, false),
		]
	);
}

/// Of the neighbours giving this node its own claim, only the one it restates the claim
/// from is the way it sends on.
#[test]
fn an_own_claim_exports_only_its_source() {
	let mut router = Router::<usize, u64, Run>::new(node(1), debounce(HOP));
	open(&mut router, 2, Role::Endpoint);
	open(&mut router, 3, Role::Endpoint);
	let broadcast = (p("live"), 7);
	for (peer, cost) in [(2, 0), (3, 5)] {
		let announce = Msg::Announce {
			changes: vec![(broadcast.clone(), claim(run(1), cost))],
		};
		router.recv(peer, announce).unwrap();
	}
	let ways: Vec<_> = (router.ways(&broadcast).into_iter())
		.map(|way| (way.next, way.exported))
		.collect();
	assert_eq!(ways, [(Next::Local(2), true), (Next::Local(3), false)]);
}

/// A request naming a forwarding node whose claims this node has yet to hear follows the
/// route to that node, but never back to the neighbour that asked.
#[test]
fn a_request_for_an_unheard_claim_follows_the_route_but_not_back() {
	let mut router = Router::<usize, u64, Run>::new(node(1), debounce(HOP));
	open(&mut router, 2, Role::Routing(node(2)));
	router.recv(2, route(5, 2, 1)).unwrap();
	let broadcast = (p("live"), 7);
	assert_eq!(router.step(node(5), &broadcast, None), Some(Next::Via(2)));
	assert_eq!(router.step(node(5), &broadcast, Some(2)), None);
}

/// A neighbour whose copy holds the claim only unavailable refuses a request for it too,
/// though this node knows it available from another. Its copy catching up makes it a way.
#[test]
fn a_request_skips_a_neighbour_that_holds_the_claim_unavailable() {
	let mut router = Router::<usize, u64, Run>::new(node(1), debounce(HOP));
	open(&mut router, 2, Role::Routing(node(2)));
	open(&mut router, 3, Role::Routing(node(3)));
	let broadcast = (p("live"), 7);
	let claims = |unavailable, floor| Msg::Claims {
		origin: node(5),
		changes: vec![(
			broadcast.clone(),
			match claim(run(1), 0) {
				Change::Live(claim) => Change::Live(Claim { unavailable, ..claim }),
				other => other,
			},
		)],
		floor,
	};
	router.recv(2, route(5, 2, 1)).unwrap();
	router.recv(3, route(5, 3, 2)).unwrap();
	router.recv(2, claims(true, 1)).unwrap();
	router.recv(3, claims(false, 2)).unwrap();
	let ways = |router: &Router<usize, u64, Run>| {
		(router.ways(&broadcast).into_iter())
			.map(|way| (way.next, way.closest))
			.collect::<Vec<_>>()
	};
	assert_eq!(ways(&router), [(Next::Via(3), true)]);
	assert_eq!(router.step(node(5), &broadcast, None), Some(Next::Via(3)));
	router.recv(2, claims(false, 3)).unwrap();
	assert_eq!(ways(&router), [(Next::Via(2), true), (Next::Via(3), false)]);
	assert_eq!(router.step(node(5), &broadcast, None), Some(Next::Via(2)));
}

/// Among claims of one Identity at one path, one exactly there outranks a broader one
/// shown there, and among those a newer epoch outranks an older one however much
/// cheaper the older is, or whether a route reaches the newer: among a node's
/// endpoints and among forwarding nodes alike.
#[test]
fn the_newest_run_of_the_closest_claim_serves() {
	let mut router = Router::<usize, u64, Run>::new(node(1), debounce(HOP));
	open(&mut router, 2, Role::Endpoint);
	open(&mut router, 3, Role::Endpoint);
	let broadcast = (p("live"), 7);
	let announce = |change| Msg::Announce {
		changes: vec![(broadcast.clone(), change)],
	};
	router.recv(2, announce(claim(run(1), 0))).unwrap();
	router.recv(3, announce(claim(run(2), 9))).unwrap();
	let me = router.me();
	assert_eq!(
		router.step(me, &broadcast, None),
		Some(Next::Local(3)),
		"a newer epoch, however dear"
	);
	assert_eq!(router.own().1[&broadcast].item, run(2));
	router.recv(2, announce(claim(Run { epoch: 3, above: 1 }, 0))).unwrap();
	assert_eq!(
		router.step(me, &broadcast, None),
		Some(Next::Local(3)),
		"a broader claim, however new"
	);
	open(&mut router, 4, Role::Routing(node(4)));
	router.recv(4, route(5, 4, 1)).unwrap();
	let claims = |item, floor| Msg::Claims {
		origin: node(5),
		changes: vec![(broadcast.clone(), claim(item, 0))],
		floor,
	};
	router.recv(4, claims(run(1), 1)).unwrap();
	assert_eq!(router.pick(&broadcast), Some(me), "an older claim, however close");
	router.recv(4, claims(run(2), 2)).unwrap();
	assert_eq!(router.pick(&broadcast), Some(node(5)), "the same run, closer");
	assert_eq!(
		router.step(me, &broadcast, None),
		Some(Next::Local(3)),
		"named, its own run serves"
	);
	router.recv(4, claims(Run { epoch: 4, above: 1 }, 3)).unwrap();
	assert_eq!(router.pick(&broadcast), Some(me), "a broader claim, however new");
	router.recv(4, claims(run(3), 4)).unwrap();
	assert_eq!(router.pick(&broadcast), Some(node(5)), "a newer claim");
	assert_eq!(
		router.step(me, &broadcast, None),
		None,
		"named, its older run never serves"
	);
	// The newer claim's route goes while its claim stays known: the older run never
	// stands in for it.
	router.recv(4, route(5, 4, Metric::MAX)).unwrap();
	assert_eq!(router.best(node(5)), None);
	assert_eq!(router.pick(&broadcast), None);
	assert_eq!(router.step(me, &broadcast, None), None, "named, still closed");
	let shown = &router.shown()[&(7, p("live"))];
	assert_eq!((shown.item, shown.available), (run(3), false));
}

/// What `out` tells `peer` of `broadcast`, last first.
fn told_of<A: Clone>(out: &[(usize, Msg<u64, A>)], peer: usize, broadcast: &Broadcast<u64>) -> Option<Change<A>> {
	(out.iter().rev())
		.filter(|(to, _)| *to == peer)
		.filter_map(|(_, msg)| match msg {
			Msg::Announce { changes } => changes
				.iter()
				.rev()
				.find(|(at, _)| at == broadcast)
				.map(|(_, change)| change.clone()),
			_ => None,
		})
		.next()
}

/// The claims of one prefix rank as one tier wherever each is filed: a request under a
/// copy filed deeper, Above its own prefix, takes the tier's best claim a route reaches,
/// and the broader filing's once the copy's route goes, and a neighbour asking at the
/// copy's path is told the claim a request there takes.
#[test]
fn a_claim_prefix_ranks_as_one_tier_wherever_filed() {
	let mut router = Router::<usize, u64, Run>::new(node(1), debounce(HOP));
	open(&mut router, 2, Role::Endpoint);
	open(&mut router, 4, Role::Routing(node(4)));
	let announce = Msg::Announce {
		changes: vec![((p("src"), 7), claim(run(1), 5))],
	};
	router.recv(2, announce).unwrap();
	router.recv(4, route(5, 4, 1)).unwrap();
	let copy = Msg::Claims {
		origin: node(5),
		changes: vec![((p("src/a"), 7), claim(Run { epoch: 1, above: 1 }, 0))],
		floor: 1,
	};
	router.recv(4, copy).unwrap();
	open(&mut router, 3, Role::Endpoint);
	router.drain();
	let edit = Edit {
		remove: Vec::new(),
		add: vec![p("src/a")],
	};
	router.edit(3, edit).unwrap();
	let at = (p("src/a"), 7);
	let told = |out: &[(usize, Msg<u64, Run>)]| match told_of(out, 3, &at) {
		Some(Change::Live(claim)) => Some((claim.item, claim.unavailable, claim.cost)),
		other => panic!("{other:?}"),
	};
	assert_eq!(
		told(&router.drain()),
		Some((Run { epoch: 1, above: 1 }, false, 2)),
		"the copy, cheaper"
	);
	let me = router.me();
	let under = (p("src/a/b"), 7);
	assert_eq!(router.pick(&under), Some(node(5)), "the tier's cheaper claim");
	assert_eq!(router.step(node(5), &under, None), Some(Next::Via(4)));
	assert_eq!(
		router.step(me, &under, None),
		Some(Next::Local(2)),
		"named, its own claim of the tier serves"
	);
	// The copy's route goes while the copy stays known: the broader filing serves.
	router.recv(4, route(5, 4, Metric::MAX)).unwrap();
	assert!(!router.shown()[&(7, p("src/a"))].available);
	assert_eq!(router.pick(&under), Some(me));
	assert_eq!(router.step(me, &under, None), Some(Next::Local(2)));
	assert_eq!(
		told(&router.drain()),
		Some((Run { epoch: 1, above: 1 }, false, 6)),
		"the endpoint's claim, lowered"
	);
	// A newer run of the tier filed deeper supersedes it, reachable or not.
	let newer = Msg::Claims {
		origin: node(5),
		changes: vec![((p("src/a"), 7), claim(Run { epoch: 2, above: 1 }, 0))],
		floor: 2,
	};
	router.recv(4, newer).unwrap();
	assert_eq!(router.pick(&under), None);
	assert_eq!(router.step(me, &under, None), None, "named, its older run never serves");
	assert_eq!(told(&router.drain()), Some((Run { epoch: 2, above: 1 }, true, 0)));
	// A claim exactly at a narrower path shadows the whole tier, unreachable or not.
	let narrow = Msg::Claims {
		origin: node(5),
		changes: vec![((p("src/a/b"), 7), claim(run(1), 0))],
		floor: 3,
	};
	router.recv(4, narrow).unwrap();
	assert_eq!(router.pick(&(p("src/a"), 7)), None);
	assert_eq!(router.step(me, &under, None), None);
}

/// A request naming a node follows the filing of its tier where that node's claim is
/// available, not a deeper filing of the same claim it holds unavailable.
#[test]
fn a_named_request_follows_the_available_filing_of_its_tier() {
	let mut router = Router::<usize, u64, Run>::new(node(1), debounce(HOP));
	open(&mut router, 4, Role::Routing(node(4)));
	router.recv(4, route(5, 4, 1)).unwrap();
	let unavailable = match claim(Run { epoch: 1, above: 1 }, 0) {
		Change::Live(claim) => Change::Live(Claim {
			unavailable: true,
			..claim
		}),
		other => other,
	};
	let claims = Msg::Claims {
		origin: node(5),
		changes: vec![((p("src"), 7), claim(run(1), 3)), ((p("src/a"), 7), unavailable)],
		floor: 1,
	};
	router.recv(4, claims).unwrap();
	let under = (p("src/a/b"), 7);
	assert_eq!(router.pick(&under), Some(node(5)));
	assert_eq!(router.filed(node(5), &under, None), Some(p("src")));
	assert_eq!(router.step(node(5), &under, None), Some(Next::Via(4)));
}

/// A request naming a node whose claims a more specific claim shadows here, as an asker
/// that is not told that claim does, follows the filing of the node's claim that a way
/// serves, not a deeper one the exact claim outranks there.
#[test]
fn a_named_request_outside_its_tier_follows_a_filing_with_a_way() {
	let mut router = Router::<usize, u64, Run>::new(node(1), debounce(HOP));
	open(&mut router, 3, Role::Routing(node(3)));
	open(&mut router, 4, Role::Routing(node(4)));
	router.recv(3, route(6, 3, 1)).unwrap();
	router.recv(4, route(5, 4, 1)).unwrap();
	let exact = Msg::Claims {
		origin: node(6),
		changes: vec![((p("src/a"), 7), claim(run(1), 0))],
		floor: 1,
	};
	router.recv(3, exact).unwrap();
	let claims = Msg::Claims {
		origin: node(5),
		changes: vec![
			((p("src"), 7), claim(run(1), 0)),
			((p("src/a"), 7), claim(Run { epoch: 1, above: 1 }, 0)),
		],
		floor: 1,
	};
	router.recv(4, claims).unwrap();
	let under = (p("src/a/b"), 7);
	assert_eq!(router.pick(&under), Some(node(6)));
	assert_eq!(router.filed(node(5), &under, None), Some(p("src")));
	assert_eq!(router.step(node(5), &under, None), Some(Next::Via(4)));
	let ways = |at: &str| {
		(router.ways(&(p(at), 7)).into_iter())
			.map(|way| way.origin)
			.collect::<Vec<_>>()
	};
	assert_eq!((ways("src"), ways("src/a")), (vec![node(5)], vec![node(6)]));
}

/// Of a named node's equal copies outside the tier, a request follows one a next hop
/// holds available, not a broader filing no neighbour can serve that wins where it is
/// filed.
#[test]
fn a_named_request_outside_its_tier_follows_a_copy_a_next_hop_holds() {
	let mut router = Router::<usize, u64, Run>::new(node(1), debounce(HOP));
	open(&mut router, 3, Role::Routing(node(3)));
	open(&mut router, 4, Role::Routing(node(4)));
	router.recv(3, route(6, 3, 1)).unwrap();
	router.recv(4, route(5, 4, 1)).unwrap();
	let exact = Msg::Claims {
		origin: node(6),
		changes: vec![((p("src/a"), 7), claim(run(1), 0))],
		floor: 1,
	};
	router.recv(3, exact).unwrap();
	let unavailable = match claim(run(1), 0) {
		Change::Live(claim) => Change::Live(Claim {
			unavailable: true,
			..claim
		}),
		other => other,
	};
	let claims = Msg::Claims {
		origin: node(5),
		changes: vec![
			((p("src"), 7), unavailable),
			((p("src/a"), 7), claim(Run { epoch: 1, above: 1 }, 0)),
		],
		floor: 1,
	};
	router.recv(4, claims).unwrap();
	let under = (p("src/a/b"), 7);
	assert_eq!(router.pick(&under), Some(node(6)));
	assert_eq!(router.filed(node(5), &under, None), Some(p("src/a")));
	assert_eq!(router.step(node(5), &under, None), Some(Next::Via(4)));
	assert_eq!(router.step(node(5), &under, Some(4)), None, "never back to the asker");
}

/// Of a named node's equal copies outside the tier, a request follows one this node
/// knows available, whose lane it keeps, not one a lagging neighbour still holds after
/// this node learned it unavailable.
#[test]
fn a_named_request_outside_its_tier_follows_a_copy_known_available() {
	let mut router = Router::<usize, u64, Run>::new(node(1), debounce(HOP));
	for peer in [2, 3, 4] {
		open(&mut router, peer, Role::Routing(node(peer as Id)));
	}
	router.recv(2, route(6, 2, 1)).unwrap();
	router.recv(3, route(5, 3, 1)).unwrap();
	router.recv(4, route(5, 4, 2)).unwrap();
	let exact = Msg::Claims {
		origin: node(6),
		changes: vec![((p("src/a/b"), 7), claim(run(1), 0))],
		floor: 1,
	};
	router.recv(2, exact).unwrap();
	let live = Msg::Claims {
		origin: node(5),
		changes: vec![
			((p("src"), 7), claim(run(1), 0)),
			((p("src/a"), 7), claim(Run { epoch: 1, above: 1 }, 0)),
		],
		floor: 1,
	};
	router.recv(3, live.clone()).unwrap();
	router.recv(4, live).unwrap();
	let unavailable = match claim(Run { epoch: 1, above: 1 }, 0) {
		Change::Live(claim) => Change::Live(Claim {
			unavailable: true,
			..claim
		}),
		other => other,
	};
	let revised = Msg::Claims {
		origin: node(5),
		changes: vec![((p("src/a"), 7), unavailable)],
		floor: 2,
	};
	router.recv(3, revised).unwrap();
	let under = (p("src/a/b"), 7);
	assert_eq!(router.pick(&under), Some(node(6)));
	assert_eq!(router.filed(node(5), &under, None), Some(p("src")));
	assert_eq!(router.step(node(5), &under, None), Some(Next::Via(3)));
	let ways = (router.ways(&(p("src"), 7)).into_iter())
		.map(|way| way.next)
		.collect::<Vec<_>>();
	assert_eq!(ways, vec![Next::Via(3), Next::Via(4)]);
}

/// Of a named node's copies outside the tier that rank alike, a request follows the
/// deepest.
#[test]
fn a_named_request_outside_its_tier_follows_the_deepest_of_equal_copies() {
	let mut router = Router::<usize, u64, Run>::new(node(1), debounce(HOP));
	for peer in [2, 3] {
		open(&mut router, peer, Role::Routing(node(peer as Id)));
	}
	router.recv(2, route(6, 2, 1)).unwrap();
	router.recv(3, route(5, 3, 1)).unwrap();
	let exact = Msg::Claims {
		origin: node(6),
		changes: vec![((p("src/a/b"), 7), claim(run(1), 0))],
		floor: 1,
	};
	router.recv(2, exact).unwrap();
	let claims = Msg::Claims {
		origin: node(5),
		changes: vec![
			((p("src"), 7), claim(run(1), 0)),
			((p("src/a"), 7), claim(Run { epoch: 1, above: 1 }, 0)),
		],
		floor: 1,
	};
	router.recv(3, claims).unwrap();
	let under = (p("src/a/b"), 7);
	assert_eq!(router.pick(&under), Some(node(6)));
	assert_eq!(router.filed(node(5), &under, None), Some(p("src/a")));
}

/// A relay that owns a claim serves a request naming it under a copy of the same claim
/// filed deeper, which a downstream relay ranks below it: the two agree on the tier.
#[test]
fn a_request_named_by_the_tier_downstream_is_served_upstream() {
	// P (5) holds the claim only at `src/a`, across a grant of that path; R (1) owns it
	// at `src` and links P and D (3).
	let mut mesh: BTreeMap<Id, Router<usize, u64, Run>> = [1, 3, 5]
		.into_iter()
		.map(|id| (id, Router::new(node(id), debounce(HOP))))
		.collect();
	let link = |mesh: &mut BTreeMap<Id, Router<usize, u64, Run>>, a: Id, b: Id| {
		for (x, y) in [(a, b), (b, a)] {
			let router = mesh.get_mut(&x).unwrap();
			router.connect(10 * y as usize, port(Role::Routing(node(y)))).unwrap();
		}
	};
	link(&mut mesh, 1, 5);
	link(&mut mesh, 1, 3);
	settle(&mut mesh);
	let grant = mesh.get_mut(&5).unwrap();
	open(grant, 1, Role::Scoped(vec![p("src/a")]));
	let copy = Msg::Announce {
		changes: vec![((p("src/a"), 7), claim(Run { epoch: 1, above: 1 }, 0))],
	};
	grant.recv(1, copy).unwrap();
	let owner = mesh.get_mut(&1).unwrap();
	open(owner, 2, Role::Endpoint);
	let own = Msg::Announce {
		changes: vec![((p("src"), 7), claim(run(1), 0))],
	};
	owner.recv(2, own).unwrap();
	settle(&mut mesh);
	let under = (p("src/a/b"), 7);
	let downstream = &mesh[&3];
	assert_eq!(downstream.pick(&under), Some(node(1)), "the cheaper claim of the tier");
	assert_eq!(downstream.step(node(1), &under, None), Some(Next::Via(10)));
	assert_eq!(mesh[&1].step(node(1), &under, Some(30)), Some(Next::Local(2)));
}

/// A route whose cost a link would carry past the metric is never used, and never wraps
/// round to a cheap one. A claim's cost saturates at the wire ceiling instead, so it
/// never decides whether the claim can serve.
#[test]
fn a_route_past_the_metric_is_never_used() {
	let mut router = Router::<usize, u64, Run>::new(node(1), debounce(HOP));
	open(&mut router, 2, Role::Routing(node(2)));
	router.recv(2, route(5, 2, Metric::MAX)).unwrap();
	assert_eq!(router.best(node(5)), None);
	router.recv(2, route(5, 2, 1)).unwrap();
	assert!(router.best(node(5)).is_some());
	let far = (p("far"), 7);
	let claims = Msg::Claims {
		origin: node(5),
		changes: vec![(far.clone(), claim(run(0), Metric::MAX - 1))],
		floor: 1,
	};
	router.recv(2, claims).unwrap();
	assert!(router.shown()[&(7, p("far"))].available);
	assert_eq!(router.pick(&far), Some(node(5)));
	open(&mut router, 3, Role::Endpoint);
	router.drain();
	let edit = Edit {
		remove: Vec::new(),
		add: vec![p(ROOT)],
	};
	router.edit(3, edit).unwrap();
	let told = router.drain().into_iter().any(|(to, msg)| {
		to == 3
			&& matches!(&msg, Msg::Announce { changes } if changes.iter().any(|(broadcast, change)| {
				*broadcast == far && matches!(change, Change::Live(claim) if claim.cost == MAX_COST)
			}))
	});
	assert!(told, "told at the metric's ceiling");
	let announce = Msg::Announce {
		changes: vec![((p("near"), 7), claim(run(0), Metric::MAX))],
	};
	router.recv(3, announce).unwrap();
	assert_eq!(router.own().1[&(p("near"), 7)].cost, MAX_COST, "an endpoint's claim");
}

/// A route that moves onto another path at the same rank changes no way to its claims,
/// so its caller relanes none of them; one that costs more does.
#[test]
fn a_route_logs_a_change_only_when_its_ways_do() {
	let mut router = Router::<usize, u64, Run>::new(node(1), debounce(HOP));
	router.follow();
	open(&mut router, 2, Role::Routing(node(2)));
	router.recv(2, route(5, 2, 1)).unwrap();
	assert_eq!(router.changes().routes, BTreeSet::from([node(5)]), "a new route");
	let mut moved = route(5, 2, 1);
	if let Msg::Route { offer: Some(offer), .. } = &mut moved {
		let mut path = offer.path.to_vec();
		path.insert(
			1,
			Hop {
				node: node(4),
				session: 1,
			},
		);
		offer.path = path.into();
	}
	router.recv(2, moved).unwrap();
	assert!(router.changes().routes.is_empty(), "the same rank on another path");
	router.recv(2, route(5, 2, 2)).unwrap();
	assert_eq!(router.changes().routes, BTreeSet::from([node(5)]), "a dearer route");
}

/// A claim reached over a route ranks as the route does too: draining if the route is,
/// at the lower of the two priorities, and at the sum of the two costs. Beside it, this
/// node's own copy leads to the neighbour that gave it.
#[test]
fn a_way_ranks_with_the_route_it_takes() {
	let mut router = Router::<usize, u64, Run>::new(node(1), debounce(HOP));
	open(&mut router, 2, Role::Routing(node(2)));
	let Msg::Route {
		origin,
		offer: Some(offer),
	} = route(5, 2, 3)
	else {
		unreachable!("a live route");
	};
	let offer = Offer {
		draining: true,
		priority: -3,
		..offer
	};
	router
		.recv(
			2,
			Msg::Route {
				origin,
				offer: Some(offer),
			},
		)
		.unwrap();
	let broadcast = (p("live"), 7);
	let claims = Msg::Claims {
		origin: node(5),
		changes: vec![(broadcast.clone(), claim(run(0), 2))],
		floor: 1,
	};
	router.recv(2, claims).unwrap();
	open(&mut router, 3, Role::Endpoint);
	let announce = Msg::Announce {
		changes: vec![(broadcast.clone(), claim(run(0), 0))],
	};
	router.recv(3, announce).unwrap();
	let ways = router.ways(&broadcast);
	let [own, routed] = ways.as_slice() else {
		panic!("two ways: {ways:?}");
	};
	assert_eq!((own.origin, &own.next), (node(1), &Next::Local(3)));
	assert_eq!((routed.origin, &routed.next), (node(5), &Next::Via(2)));
	let claim = &routed.claim;
	assert_eq!((claim.draining, claim.priority, claim.cost), (true, -3, 6));
}

/// Of the neighbours that gave this node a claim, only those whose own copy is of the
/// best precedence and available serve it.
#[test]
fn a_way_leads_only_to_a_giver_that_can_serve() {
	let mut router = Router::<usize, u64, Run>::new(node(1), debounce(HOP));
	let broadcast = (p("live"), 7);
	let give = |router: &mut Router<usize, u64, Run>, peer, item, unavailable| {
		open(router, peer, Role::Endpoint);
		let Change::Live(claim) = claim(item, 0) else {
			unreachable!("a live claim");
		};
		let change = Change::Live(Claim { unavailable, ..claim });
		let announce = Msg::Announce {
			changes: vec![(broadcast.clone(), change)],
		};
		router.recv(peer, announce).unwrap();
	};
	give(&mut router, 2, run(1), false);
	give(&mut router, 3, run(0), false);
	give(&mut router, 4, run(1), true);
	let next: Vec<_> = (router.ways(&broadcast).into_iter()).map(|way| way.next).collect();
	assert_eq!(next, [Next::Local(2)]);
}

/// A route as long as the longest path is held, but never used: no link could extend
/// it. One hop shorter, it is.
#[test]
fn a_route_at_the_longest_path_is_never_used() {
	let mut router = Router::<usize, u64, Run>::new(node(1), debounce(HOP));
	open(&mut router, 2, Role::Routing(node(2)));
	let route = |hops: usize| {
		let between = (10..).take(hops - 2).map(|relay| Hop {
			node: node(relay),
			session: 1,
		});
		let path: Vec<Hop> = std::iter::once(Hop {
			node: node(5),
			session: 0,
		})
		.chain(between)
		.chain([Hop {
			node: node(2),
			session: 1,
		}])
		.collect();
		let offer = Offer {
			path: path.into(),
			draining: false,
			priority: i8::MAX,
			cost: 1,
			marked: false,
		};
		Msg::Route {
			origin: node(5),
			offer: Some(offer),
		}
	};
	router.recv(2, route(MAX_HOPS)).unwrap();
	assert_eq!(router.best(node(5)), None);
	router.recv(2, route(MAX_HOPS - 1)).unwrap();
	assert!(router.best(node(5)).is_some());
}

/// A viewer is withdrawn with the cause of the claim it was shown, never with a broader
/// claim's: one shown the exact claim at its prefix hears it lost even as a broader
/// claim above ends in the same batch, and one shown only the broader claim hears it
/// ended. With a debounce, the lost claim is first shown unavailable, and lost when the
/// relay's reader goes offline.
#[test]
fn a_withdrawal_carries_the_cause_of_the_claim_shown() {
	let viewer = |router: &mut Relay, peer: usize, prefix: &str| {
		open(router, peer, Role::Endpoint);
		let edit = Edit {
			remove: Vec::new(),
			add: vec![p(prefix)],
		};
		router.edit(peer, edit).unwrap();
	};
	let told = |out: &[(usize, Msg<u64, u64>)], peer: usize| -> Vec<(Path, Change<u64>)> {
		(out.iter())
			.filter(|(to, _)| *to == peer)
			.filter_map(|(_, msg)| match msg {
				Msg::Announce { changes } => Some(changes.clone()),
				_ => None,
			})
			.flatten()
			.map(|((path, _), change)| (path, change))
			.collect()
	};
	let batch = Msg::Announce {
		changes: vec![((p("a"), 7), Change::Ended), ((p("a/b"), 7), Change::Lost)],
	};
	for debounce in [Duration::ZERO, super::debounce(HOP)] {
		let mut router: Relay = Router::new(node(1), debounce);
		open(&mut router, 2, Role::Endpoint);
		let announce = Msg::Announce {
			changes: vec![((p("a"), 7), live(0)), ((p("a/b"), 7), live(0))],
		};
		router.recv(2, announce).unwrap();
		viewer(&mut router, 3, "a/b");
		viewer(&mut router, 4, "a/c");
		router.drain();
		router.recv(2, batch.clone()).unwrap();
		let out = router.drain();
		let (exact, broader) = (told(&out, 3), told(&out, 4));
		assert_eq!(broader, [(p("a/c"), Change::Ended)], "{debounce:?}");
		let lost = (p("a/b"), Change::Lost);
		if debounce.is_zero() {
			assert_eq!(exact, [lost], "{debounce:?}");
			continue;
		}
		assert!(
			matches!(exact.as_slice(), [(path, Change::Live(claim))] if *path == p("a/b") && claim.unavailable),
			"{exact:?}"
		);
		router.timeout(router.deadline().expect("a debounce"));
		assert_eq!(told(&router.drain(), 3), [lost]);
	}
}

/// A neighbour that asks while a lost claim waits out the debounce is told what one
/// that asked before is: the lost claim, unavailable, not the broader claim above it,
/// which the reader does not show there yet, nor nothing when no claim is left. Both
/// are shown the broader one, or the loss, once the lost claim goes offline.
#[test]
fn an_ask_during_the_debounce_is_told_what_an_earlier_one_is() {
	let ask = |router: &mut Relay, peer: usize| {
		open(router, peer, Role::Endpoint);
		let edit = Edit {
			remove: Vec::new(),
			add: vec![p("a/b")],
		};
		router.edit(peer, edit).unwrap();
	};
	let told = |out: &[(usize, Msg<u64, u64>)], peer: usize| -> Vec<Change<u64>> {
		(out.iter())
			.filter(|(to, _)| *to == peer)
			.filter_map(|(_, msg)| match msg {
				Msg::Announce { changes } => Some(changes.clone()),
				_ => None,
			})
			.flatten()
			.inspect(|((path, _), _)| assert_eq!(*path, p("a/b")))
			.map(|(_, change)| change)
			.collect()
	};
	let mut router = relay(1);
	open(&mut router, 2, Role::Endpoint);
	let announce = Msg::Announce {
		changes: vec![((p("a"), 7), live(0)), ((p("a/b"), 7), live(0))],
	};
	router.recv(2, announce).unwrap();
	ask(&mut router, 3);
	router.drain();
	let lost = Msg::Announce {
		changes: vec![((p("a/b"), 7), Change::Lost)],
	};
	router.recv(2, lost).unwrap();
	ask(&mut router, 4);
	let out = router.drain();
	let (before, after) = (told(&out, 3), told(&out, 4));
	assert!(
		matches!(before.as_slice(), [Change::Live(claim)] if claim.unavailable),
		"{before:?}"
	);
	assert_eq!(after, before, "the same unavailable claim");
	router.timeout(router.deadline().expect("a debounce"));
	let out = router.drain();
	let (before, after) = (told(&out, 3), told(&out, 4));
	assert!(
		matches!(before.as_slice(), [Change::Live(claim)] if !claim.unavailable),
		"{before:?}"
	);
	assert_eq!(after, before, "the broader claim");

	// With nothing above it, a neighbour asking a prefix over the lost claim is told it
	// too, and lost with the earlier asker when it goes.
	let mut router = relay(1);
	open(&mut router, 2, Role::Endpoint);
	router
		.recv(
			2,
			Msg::Announce {
				changes: vec![((p("a/b"), 7), live(0))],
			},
		)
		.unwrap();
	ask(&mut router, 3);
	router
		.recv(
			2,
			Msg::Announce {
				changes: vec![((p("a/b"), 7), Change::Lost)],
			},
		)
		.unwrap();
	router.drain();
	open(&mut router, 4, Role::Endpoint);
	let edit = Edit {
		remove: Vec::new(),
		add: vec![p("a")],
	};
	router.edit(4, edit).unwrap();
	let after = told(&router.drain(), 4);
	assert!(
		matches!(after.as_slice(), [Change::Live(claim)] if claim.unavailable),
		"{after:?}"
	);
	router.timeout(router.deadline().expect("a debounce"));
	let out = router.drain();
	assert_eq!(told(&out, 3), [Change::Lost]);
	assert_eq!(told(&out, 4), [Change::Lost]);
}

/// A scoped neighbour's claim whose chain this relay would carry to the longest path
/// is not taken, and the message carrying it stands: this relay never sends a chain a
/// neighbour refuses.
#[test]
fn a_chain_is_never_carried_past_the_longest_path() {
	let mut router = relay(1);
	open(&mut router, 2, Role::Scoped(vec![p(ROOT)]));
	open(&mut router, 3, Role::Routing(node(3)));
	router.drain();
	let chained = |len: usize| {
		Change::Live(Claim {
			chain: (100..100 + len as Id).collect(),
			marked: false,
			..match live(0) {
				Change::Live(claim) => claim,
				_ => unreachable!(),
			}
		})
	};
	let announce = Msg::Announce {
		changes: vec![
			((p("short"), 7), chained(MAX_HOPS - 2)),
			((p("long"), 7), chained(MAX_HOPS - 1)),
		],
	};
	router.recv(2, announce).unwrap();
	let own = router.own().1;
	assert_eq!(own[&(p("short"), 7)].chain.len(), MAX_HOPS - 1);
	assert!(!own.contains_key(&(p("long"), 7)));
	for (_, msg) in router.drain() {
		if let Msg::Claims { changes, .. } | Msg::Announce { changes } = &msg {
			assert!(well_built(changes), "{msg:?}");
		}
	}
}

/// A live claim with `chain`.
fn chained(chain: Vec<Id>) -> Change<Run> {
	let Change::Live(claim) = claim(run(0), 0) else {
		unreachable!("a live claim");
	};
	Change::Live(Claim { chain, ..claim })
}

/// What `peer` was told of each broadcast's chain.
fn chains(out: Vec<(usize, Msg<u64, Run>)>, peer: usize) -> BTreeMap<Broadcast<u64>, Vec<Id>> {
	(out.into_iter())
		.filter(|(to, _)| *to == peer)
		.flat_map(|(_, msg)| match msg {
			Msg::Announce { changes } => changes,
			_ => Vec::new(),
		})
		.filter_map(|(broadcast, change)| match change {
			Change::Live(claim) => Some((broadcast, claim.chain)),
			_ => None,
		})
		.collect()
}

/// A claim's chain names the relay that announced it and, for each grant it crossed,
/// the relay that exported it and the one that adopted it: a relay names itself as a
/// claim enters its routing domain and as it leaves, once where it does both.
#[test]
fn a_chain_names_each_relay_a_claim_entered_or_left_a_domain_by() {
	let mut router = Router::<usize, u64, Run>::new(node(1), debounce(HOP));
	open(&mut router, 2, Role::Endpoint);
	open(&mut router, 3, Role::Scoped(vec![p(ROOT)]));
	open(&mut router, 4, Role::Routing(node(4)));
	open(&mut router, 5, Role::Scoped(vec![p(ROOT)]));
	router
		.recv(
			2,
			Msg::Announce {
				changes: vec![((p("own"), 7), claim(run(0), 0))],
			},
		)
		.unwrap();
	router
		.recv(
			3,
			Msg::Announce {
				changes: vec![((p("adopted"), 7), chained(vec![8, 9]))],
			},
		)
		.unwrap();
	router.recv(4, route(4, 4, 1)).unwrap();
	router
		.recv(
			4,
			Msg::Claims {
				origin: node(4),
				changes: vec![((p("routed"), 7), chained(vec![4]))],
				floor: 1,
			},
		)
		.unwrap();
	let own = router.own().1;
	assert_eq!(own[&(p("own"), 7)].chain, [1], "the announcing relay");
	assert_eq!(own[&(p("adopted"), 7)].chain, [8, 9, 1], "the adopter");
	router.drain();
	let edit = Edit {
		remove: Vec::new(),
		add: vec![p(ROOT)],
	};
	router.edit(5, edit).unwrap();
	let told = chains(router.drain(), 5);
	assert_eq!(
		told,
		BTreeMap::from([
			((p("own"), 7), vec![1]),
			((p("adopted"), 7), vec![8, 9, 1]),
			((p("routed"), 7), vec![4, 1]),
		]),
		"the exporter, once where it announced the claim"
	);
}

/// A node across a grant takes no claim that crossed it before, in whichever role,
/// nor one naming another relay twice: such a claim left that relay's routing domain
/// and came back. A relay is named by its Relay, so the same holds where the grant is
/// marked and the claim would go under the marked Node ID.
#[test]
fn a_claim_naming_a_relay_twice_is_not_taken() {
	for upstream in [false, true] {
		let mut router = Router::<usize, u64, Run>::new(node(1), debounce(HOP));
		let port = Port {
			upstream,
			..port(Role::Scoped(vec![p(ROOT)]))
		};
		router.connect(2, port).unwrap();
		router.recv(2, Msg::Edited).unwrap();
		let refused = [
			("announced", vec![1, 5, 6]),
			("exported", vec![4, 1, 6, 7]),
			("adopted", vec![4, 5, 1, 7]),
			("revisits", vec![4, 5, 6, 5, 8]),
		];
		let changes = (refused.iter().cloned())
			.chain([("fresh", vec![4, 5, 6])])
			.map(|(path, chain)| ((p(path), 7), chained(chain)))
			.collect();
		router.recv(2, Msg::Announce { changes }).unwrap();
		let own: Vec<Broadcast<u64>> = (router.own().1.into_keys())
			.chain(router.own_as(router.me_marked()).1.into_keys())
			.collect();
		assert_eq!(own, [(p("fresh"), 7)], "upstream {upstream}");
	}
}

/// Two grants announce one publisher's claim again under two claimants, so the two
/// copies reach a node as different claims. Once its publisher ends the claim the
/// node hears of first, the other copy, the same announcer at no newer epoch, is never
/// shown, nor this node's own taken from it; a newer epoch from that announcer is.
#[test]
fn a_copy_of_an_ended_claim_is_never_shown() {
	let mut router = Router::<usize, u64, Run>::new(node(1), debounce(HOP));
	open(&mut router, 2, Role::Routing(node(2)));
	open(&mut router, 4, Role::Routing(node(4)));
	open(&mut router, 5, Role::Scoped(vec![p(ROOT)]));
	router.recv(2, route(2, 2, 1)).unwrap();
	router.recv(4, route(4, 4, 2)).unwrap();
	let copy = |chain: Vec<Id>, epoch: u64| {
		let Change::Live(claim) = chained(chain) else {
			unreachable!("a live claim");
		};
		Change::Live(Claim {
			item: run(epoch),
			..claim
		})
	};
	let broadcast = (p("live"), 7);
	let claims = |origin: Id, change: Change<Run>, floor: Rev| Msg::Claims {
		origin: node(origin),
		changes: vec![(broadcast.clone(), change)],
		floor,
	};
	router.recv(2, claims(2, copy(vec![9, 2], 0), 1)).unwrap();
	router.recv(4, claims(4, copy(vec![9, 4], 0), 1)).unwrap();
	let given = vec![(broadcast.clone(), copy(vec![9, 8], 0))];
	router.recv(5, Msg::Announce { changes: given }).unwrap();
	let shown = |router: &Router<usize, u64, Run>| router.shown().contains_key(&(7, p("live")));
	assert!(shown(&router));

	router.recv(2, claims(2, Change::Ended, 2)).unwrap();
	assert!(!shown(&router), "the copies are of the ended claim");
	assert!(router.own().1.is_empty(), "nor is the node's own taken from one");

	router.recv(4, claims(4, copy(vec![9, 4], 1), 2)).unwrap();
	assert!(shown(&router), "a newer epoch is a new claim");

	// That newer claim ends too: node 4 held a copy of the older end, which says
	// nothing of the newer one, and node 2's copy of it is held back.
	router.recv(2, claims(2, copy(vec![9, 2], 1), 3)).unwrap();
	router.recv(4, claims(4, Change::Ended, 3)).unwrap();
	assert!(!shown(&router), "node 2's copy is of the newer ended claim");
}

/// A claimant whose last route goes holds no copy of an ended claim any more, so one
/// it claims again once it returns, at the same epoch, shows.
#[test]
fn a_holder_that_returns_claims_again() {
	let mut router = Router::<usize, u64, Run>::new(node(1), debounce(HOP));
	open(&mut router, 2, Role::Routing(node(2)));
	open(&mut router, 4, Role::Routing(node(4)));
	router.recv(2, route(2, 2, 1)).unwrap();
	router.recv(4, route(4, 4, 2)).unwrap();
	let broadcast = (p("live"), 7);
	let claims = |origin: Id, change: Change<Run>, floor: Rev| Msg::Claims {
		origin: node(origin),
		changes: vec![(broadcast.clone(), change)],
		floor,
	};
	router.recv(2, claims(2, chained(vec![9, 2]), 1)).unwrap();
	router.recv(4, claims(4, chained(vec![9, 4]), 1)).unwrap();
	router.recv(2, claims(2, Change::Ended, 2)).unwrap();
	let shown = |router: &Router<usize, u64, Run>| router.shown().contains_key(&(7, p("live")));
	assert!(!shown(&router), "node 4's copy is of the ended claim");

	// Moving to another announcer's claim and back at the same epoch: no copy any more.
	router.recv(4, claims(4, chained(vec![10, 4]), 2)).unwrap();
	router.recv(4, claims(4, chained(vec![9, 4]), 3)).unwrap();
	assert!(shown(&router), "node 4 let go of its copy");
	router.recv(2, claims(2, chained(vec![9, 2]), 3)).unwrap();
	router.recv(2, claims(2, Change::Ended, 4)).unwrap();
	assert!(!shown(&router), "node 4 holds a copy again");

	router.disconnect(4);
	open(&mut router, 4, Role::Routing(node(4)));
	router.recv(4, route(4, 4, 2)).unwrap();
	router.recv(4, claims(4, chained(vec![9, 4]), 1)).unwrap();
	assert!(shown(&router), "claimed again after it let go");
}

/// A claimant that restates its copy of an ended claim, the same announcer at the same
/// epoch, still holds that copy: only another announcer's claim or a newer epoch lets
/// it go.
#[test]
fn a_holder_restating_its_copy_still_holds_it() {
	let mut router = Router::<usize, u64, Run>::new(node(1), debounce(HOP));
	open(&mut router, 2, Role::Routing(node(2)));
	open(&mut router, 4, Role::Routing(node(4)));
	router.recv(2, route(2, 2, 1)).unwrap();
	router.recv(4, route(4, 4, 2)).unwrap();
	let broadcast = (p("live"), 7);
	let claims = |origin: Id, change: Change<Run>, floor: Rev| Msg::Claims {
		origin: node(origin),
		changes: vec![(broadcast.clone(), change)],
		floor,
	};
	let copy = |chain: Vec<Id>, epoch: u64, cost: Metric| {
		let Change::Live(claim) = chained(chain) else {
			unreachable!("a live claim");
		};
		Change::Live(Claim {
			item: run(epoch),
			cost,
			..claim
		})
	};
	router.recv(2, claims(2, copy(vec![9, 2], 1, 0), 1)).unwrap();
	router.recv(4, claims(4, copy(vec![9, 4], 1, 0), 1)).unwrap();
	router.recv(2, claims(2, Change::Ended, 2)).unwrap();
	let shown = |router: &Router<usize, u64, Run>| router.shown().contains_key(&(7, p("live")));
	assert!(!shown(&router), "node 4's copy is of the ended claim");

	router.recv(4, claims(4, copy(vec![9, 4], 1, 5), 2)).unwrap();
	assert!(!shown(&router), "a restated copy is still the copy");
	router.recv(4, claims(4, copy(vec![9, 4], 0, 5), 3)).unwrap();
	assert!(!shown(&router), "an older epoch is a copy too");

	// A newer epoch lets the copy go, so the ended epoch claimed again after it shows.
	router.recv(4, claims(4, copy(vec![9, 4], 2, 5), 4)).unwrap();
	router.recv(4, claims(4, copy(vec![9, 4], 1, 5), 5)).unwrap();
	assert!(shown(&router), "node 4 let go of its copy");
}

/// The same for a copy a scoped neighbour gives: restated, it is still held back, and
/// another announcer's claim or a newer epoch lets it go.
#[test]
fn a_neighbour_restating_its_copy_still_holds_it() {
	let mut router = Router::<usize, u64, Run>::new(node(1), debounce(HOP));
	open(&mut router, 2, Role::Routing(node(2)));
	open(&mut router, 5, Role::Scoped(vec![p(ROOT)]));
	router.recv(2, route(2, 2, 1)).unwrap();
	let broadcast = (p("live"), 7);
	let claims = |change: Change<Run>, floor: Rev| Msg::Claims {
		origin: node(2),
		changes: vec![(broadcast.clone(), change)],
		floor,
	};
	let give = |chain: Vec<Id>, epoch: u64, cost: Metric| {
		let Change::Live(claim) = chained(chain) else {
			unreachable!("a live claim");
		};
		let change = Change::Live(Claim {
			item: run(epoch),
			cost,
			..claim
		});
		Msg::Announce {
			changes: vec![(broadcast.clone(), change)],
		}
	};
	let shown = |router: &Router<usize, u64, Run>| router.shown().contains_key(&(7, p("live")));
	router.recv(2, claims(chained(vec![9, 2]), 1)).unwrap();
	router.recv(5, give(vec![9, 8], 0, 0)).unwrap();
	router.recv(2, claims(Change::Ended, 2)).unwrap();
	assert!(!shown(&router), "the given copy is of the ended claim");

	router.recv(5, give(vec![9, 8], 0, 5)).unwrap();
	assert!(!shown(&router), "a restated copy is still the copy");

	// Another announcer's claim lets the copy go.
	router.recv(5, give(vec![10, 8], 0, 5)).unwrap();
	router.recv(5, give(vec![9, 8], 0, 5)).unwrap();
	assert!(shown(&router), "the neighbour let go of its copy");

	// So does a newer epoch.
	router.recv(2, claims(chained(vec![9, 2]), 3)).unwrap();
	router.recv(2, claims(Change::Ended, 4)).unwrap();
	assert!(!shown(&router), "the neighbour holds a copy again");
	router.recv(5, give(vec![9, 8], 1, 5)).unwrap();
	router.recv(5, give(vec![9, 8], 0, 5)).unwrap();
	assert!(shown(&router), "the neighbour let go of its copy");
}

/// A claimant's copy that a newer route's first claims overtake holds no copy any more:
/// the revisions it skipped can hide an end and the same claim announced again, which
/// the claims alone cannot tell from no change at all.
#[test]
fn a_holder_overtaken_by_a_newer_route_claims_again() {
	let mut router = Router::<usize, u64, Run>::new(node(1), debounce(HOP));
	open(&mut router, 2, Role::Routing(node(2)));
	open(&mut router, 4, Role::Routing(node(4)));
	open(&mut router, 5, Role::Routing(node(5)));
	router.recv(2, route(2, 2, 1)).unwrap();
	router.recv(4, route(4, 4, 2)).unwrap();
	router.recv(5, route(4, 5, 3)).unwrap();
	let broadcast = (p("live"), 7);
	let claims = |origin: Id, change: Change<Run>, floor: Rev| Msg::Claims {
		origin: node(origin),
		changes: vec![(broadcast.clone(), change)],
		floor,
	};
	router.recv(2, claims(2, chained(vec![9, 2]), 1)).unwrap();
	router.recv(4, claims(4, chained(vec![9, 4]), 1)).unwrap();
	router.recv(2, claims(2, Change::Ended, 2)).unwrap();
	let shown = |router: &Router<usize, u64, Run>| router.shown().contains_key(&(7, p("live")));
	assert!(!shown(&router), "node 4's copy is of the ended claim");

	// One skipped revision changes each claim once at most: an unchanged copy is still
	// the one held.
	router.recv(5, claims(4, chained(vec![9, 4]), 2)).unwrap();
	assert!(!shown(&router), "one revision cannot end and claim again");

	// Node 4 ended its copy at 3 and claimed it again at 4; the route through 6 brings 4
	// before the route through 4 brings 3.
	open(&mut router, 6, Role::Routing(node(6)));
	router.recv(6, route(4, 6, 4)).unwrap();
	router.recv(6, claims(4, chained(vec![9, 4]), 4)).unwrap();
	assert!(shown(&router), "node 4 may have claimed it again");
}

/// An end reaches only where its own presentation does: a scoped neighbour that names
/// another announcer, with a prefix above its grant, and ends that claim, holds back no
/// copy outside the grant.
#[test]
fn an_end_reaches_no_copy_outside_its_presentation() {
	let mut router = Router::<usize, u64, Run>::new(node(1), debounce(HOP));
	open(&mut router, 2, Role::Routing(node(2)));
	open(&mut router, 3, Role::Scoped(vec![p("a/x")]));
	router.recv(2, route(2, 2, 1)).unwrap();
	let at = |chain: Vec<Id>, above: u64| {
		let Change::Live(claim) = chained(chain) else {
			unreachable!("a live claim");
		};
		Change::Live(Claim {
			item: Run { epoch: 0, above },
			..claim
		})
	};
	// Announcer 9's claim at `a`, presented at `a/v`.
	let changes = vec![((p("a/v"), 7), at(vec![9, 2], 1))];
	router
		.recv(
			2,
			Msg::Claims {
				origin: node(2),
				changes,
				floor: 1,
			},
		)
		.unwrap();
	assert!(router.shown().contains_key(&(7, p("a/v"))));

	let given = |change| Msg::Announce {
		changes: vec![((p("a/x/y"), 7), change)],
	};
	router.recv(3, given(at(vec![9], 2))).unwrap();
	router.recv(3, given(Change::Ended)).unwrap();
	assert!(router.shown().contains_key(&(7, p("a/v"))), "outside the grant");
}

/// A relay that let go of a holder it was overtaken on passes the skipped revisions on
/// as one: a neighbour whose copy was in step lets go of that holder too, rather than
/// hold back for good a claim the relay shows.
#[test]
fn a_holder_overtaken_upstream_claims_again_downstream() {
	let mut router = Router::<usize, u64, Run>::new(node(1), debounce(HOP));
	open(&mut router, 2, Role::Routing(node(2)));
	open(&mut router, 4, Role::Routing(node(4)));
	router.recv(2, route(2, 2, 1)).unwrap();
	router.recv(4, route(4, 4, 2)).unwrap();
	let live = (p("live"), 7);
	let claims = |origin: Id, changes, floor: Rev| Msg::Claims {
		origin: node(origin),
		changes,
		floor,
	};
	router
		.recv(2, claims(2, vec![(live.clone(), chained(vec![9, 2]))], 1))
		.unwrap();
	router
		.recv(4, claims(4, vec![(live.clone(), chained(vec![9, 4]))], 1))
		.unwrap();
	router
		.recv(2, claims(2, vec![(live.clone(), Change::Ended)], 2))
		.unwrap();
	let shown = |router: &Router<usize, u64, Run>| router.shown().contains_key(&(7, p("live")));
	assert!(!shown(&router), "node 4's copy is of the ended claim");

	// The neighbour skipped node 4's end at 2 and its claim again at 3, and passes on
	// what differs at 4: only another broadcast.
	let other = vec![((p("other"), 7), chained(vec![8, 4]))];
	router.recv(4, claims(4, other, 4)).unwrap();
	assert!(shown(&router), "node 4 may have claimed it again");
}

/// Ending an announcer's exact claim leaves its broader claim presented at the same
/// path: that one is no copy of what ended.
#[test]
fn ending_an_exact_claim_leaves_a_broader_one() {
	let mut router = Router::<usize, u64, Run>::new(node(1), debounce(HOP));
	open(&mut router, 2, Role::Routing(node(2)));
	open(&mut router, 4, Role::Routing(node(4)));
	router.recv(2, route(2, 2, 1)).unwrap();
	router.recv(4, route(4, 4, 2)).unwrap();
	let broadcast = (p("live"), 7);
	let claims = |origin: Id, change: Change<Run>, floor: Rev| Msg::Claims {
		origin: node(origin),
		changes: vec![(broadcast.clone(), change)],
		floor,
	};
	let Change::Live(broader) = chained(vec![9, 4]) else {
		unreachable!("a live claim");
	};
	let broader = Claim {
		item: Run { epoch: 0, above: 1 },
		..broader
	};
	router.recv(2, claims(2, chained(vec![9, 2]), 1)).unwrap();
	router.recv(4, claims(4, Change::Live(broader), 1)).unwrap();
	router.recv(2, claims(2, Change::Ended, 2)).unwrap();
	let shown = router.shown();
	let shown = shown.get(&(7, p("live"))).expect("the broader claim shows");
	assert_eq!(shown.item.above, 1);
}

/// A copy of an ended claim presented at a deeper path, lowered by as many segments,
/// is held back there too, while another claim of the announcer at that path is not.
#[test]
fn a_copy_presented_below_an_ended_claim_is_never_shown() {
	let mut router = Router::<usize, u64, Run>::new(node(1), debounce(HOP));
	open(&mut router, 2, Role::Routing(node(2)));
	open(&mut router, 4, Role::Routing(node(4)));
	router.recv(2, route(2, 2, 1)).unwrap();
	router.recv(4, route(4, 4, 2)).unwrap();
	let at = |path: &str, origin: Id, above: u64, floor: Rev| {
		let Change::Live(claim) = chained(vec![9, origin]) else {
			unreachable!("a live claim");
		};
		Msg::Claims {
			origin: node(origin),
			changes: vec![(
				(p(path), 7),
				Change::Live(Claim {
					item: Run { epoch: 0, above },
					..claim
				}),
			)],
			floor,
		}
	};
	router.recv(2, at("live", 2, 0, 1)).unwrap();
	router.recv(4, at("live/hd", 4, 1, 1)).unwrap();
	router.recv(4, at("live/hd/a", 4, 0, 2)).unwrap();
	let shown = |router: &Router<usize, u64, Run>, path: &str| router.shown().contains_key(&(7, p(path)));
	assert!(shown(&router, "live/hd"));

	let ended = Msg::Claims {
		origin: node(2),
		changes: vec![((p("live"), 7), Change::Ended)],
		floor: 2,
	};
	router.recv(2, ended).unwrap();
	assert!(!shown(&router, "live/hd"), "node 4's copy is of the ended claim");
	assert!(shown(&router, "live/hd/a"), "node 4's own claim there is no copy");
}

/// A reader below an ended claim that shows another claim there, lost in the same
/// message, shows it unavailable for the debounce rather than ending it, nearer than the
/// ended claim's copy or at its distance, while that copy stays held back. A copy of the
/// ended claim the same message loses ends with it, whether or not another node holds it:
/// the publisher's end covers every copy.
#[test]
fn a_claim_lost_beside_an_ended_one() {
	// The lost claim's chain and distance, whether node 4 holds a copy of the ended claim
	// there, and whether the lost claim waits out the debounce rather than ending.
	for (chain, above, other, waits) in [
		(vec![8, 2], 0, true, true),
		(vec![8, 2], 1, true, true),
		(vec![9, 2], 1, true, false),
		(vec![9, 2], 1, false, false),
	] {
		let case = format!("{chain:?} above {above}, other holder {other}");
		let mut router = Router::<usize, u64, Run>::new(node(1), debounce(HOP));
		open(&mut router, 2, Role::Routing(node(2)));
		if other {
			open(&mut router, 4, Role::Routing(node(4)));
		}
		router.recv(2, route(2, 2, 1)).unwrap();
		if other {
			router.recv(4, route(4, 4, 2)).unwrap();
		}
		let live = |path: &str, chain: Vec<Id>, above: u64| {
			let Change::Live(claim) = chained(chain) else {
				unreachable!("a live claim");
			};
			let item = Run { epoch: 0, above };
			((p(path), 7), Change::Live(Claim { item, ..claim }))
		};
		let claims = |origin: Id, changes, floor: Rev| Msg::Claims {
			origin: node(origin),
			changes,
			floor,
		};
		let changes = vec![live("live", vec![9, 2], 0), live("live/hd", chain.clone(), above)];
		router.recv(2, claims(2, changes, 1)).unwrap();
		if other {
			router
				.recv(4, claims(4, vec![live("live/hd", vec![9, 4], 1)], 1))
				.unwrap();
		}
		assert!(router.shown().contains_key(&(7, p("live/hd"))), "{case}");

		let changes = vec![((p("live"), 7), Change::Ended), ((p("live/hd"), 7), Change::Lost)];
		router.recv(2, claims(2, changes, 2)).unwrap();
		let shown = router.shown().get(&(7, p("live/hd"))).cloned();
		match waits {
			true => {
				let shown = shown.expect("the lost claim shows for the debounce");
				assert_eq!((shown.item.above, shown.available), (above, false), "{case}");
			}
			false => assert!(shown.is_none(), "{case}: ended, not lost"),
		}
	}
}

/// A copy the ending message loses ends only its own path: another announcer's claim lost
/// earlier under the ended one still waits out its debounce.
#[test]
fn a_lost_copy_beside_an_ended_claim_ends_no_other_path() {
	let mut router = Router::<usize, u64, Run>::new(node(1), debounce(HOP));
	open(&mut router, 2, Role::Routing(node(2)));
	open(&mut router, 4, Role::Routing(node(4)));
	router.recv(2, route(2, 2, 1)).unwrap();
	router.recv(4, route(4, 4, 2)).unwrap();
	let live = |path: &str, identity: u64, chain: Vec<Id>, above: u64| {
		let Change::Live(claim) = chained(chain) else {
			unreachable!("a live claim");
		};
		let item = Run { epoch: 0, above };
		((p(path), identity), Change::Live(Claim { item, ..claim }))
	};
	let claims = |origin: Id, changes, floor: Rev| Msg::Claims {
		origin: node(origin),
		changes,
		floor,
	};
	let changes = vec![live("live", 7, vec![9, 2], 0), live("live/sd", 7, vec![9, 2], 1)];
	router.recv(2, claims(2, changes, 1)).unwrap();
	// Another announcer's claim, and another identity that keeps its path claimed.
	let changes = vec![live("live/hd", 7, vec![10, 4], 0), live("live/hd", 8, vec![10, 4], 0)];
	router.recv(4, claims(4, changes, 1)).unwrap();
	router
		.recv(4, claims(4, vec![((p("live/hd"), 7), Change::Lost)], 2))
		.unwrap();
	let hd = (7, p("live/hd"));
	assert!(!router.shown()[&hd].available, "lost, waiting out the debounce");

	let changes = vec![((p("live"), 7), Change::Ended), ((p("live/sd"), 7), Change::Lost)];
	router.recv(2, claims(2, changes, 2)).unwrap();
	assert!(!router.shown().contains_key(&(7, p("live/sd"))), "ended, not lost");
	assert!(router.shown().contains_key(&hd), "still waiting out the debounce");
}

/// A publisher that withdraws its claim and announces it again at the same epoch, as
/// `origin::Route::withdraw` and `announce` do, is shown at once: only the copies that
/// stood when the end arrived are held back.
#[test]
fn a_claim_announced_again_at_the_same_epoch_shows_at_once() {
	let mut router = Router::<usize, u64, Run>::new(node(1), debounce(HOP));
	open(&mut router, 2, Role::Routing(node(2)));
	open(&mut router, 3, Role::Scoped(vec![p(ROOT)]));
	router.recv(2, route(2, 2, 1)).unwrap();
	let broadcast = (p("live"), 7);
	let given = |change: Change<Run>| Msg::Announce {
		changes: vec![(broadcast.clone(), change)],
	};
	let claims = |change: Change<Run>, floor: Rev| Msg::Claims {
		origin: node(2),
		changes: vec![(broadcast.clone(), change)],
		floor,
	};
	router.recv(3, given(chained(vec![9]))).unwrap();
	router.recv(2, claims(chained(vec![9, 2]), 1)).unwrap();
	let own = |router: &Router<usize, u64, Run>| router.own().1.contains_key(&broadcast);
	assert!(own(&router));

	router.recv(3, given(Change::Ended)).unwrap();
	assert!(
		!router.shown().contains_key(&(7, p("live"))),
		"node 2's copy is of the ended claim"
	);
	router.recv(3, given(chained(vec![9]))).unwrap();
	assert!(own(&router), "announced again, the claim is no copy");
	router.recv(2, claims(Change::Ended, 2)).unwrap();
	assert!(own(&router));
}

/// A relay never tells a claim whose chain its own Relay would carry to the longest
/// path, which no node could send.
#[test]
fn a_chain_is_never_told_past_the_longest_path() {
	let mut router = Router::<usize, u64, Run>::new(node(1), debounce(HOP));
	open(&mut router, 2, Role::Routing(node(2)));
	open(&mut router, 3, Role::Scoped(vec![p(ROOT)]));
	router.recv(2, route(2, 2, 1)).unwrap();
	let changes = [("short", MAX_HOPS - 2), ("long", MAX_HOPS - 1)]
		.map(|(path, len)| ((p(path), 7), chained((100..100 + len as Id - 1).chain([2]).collect())))
		.to_vec();
	router
		.recv(
			2,
			Msg::Claims {
				origin: node(2),
				changes,
				floor: 1,
			},
		)
		.unwrap();
	router.drain();
	let edit = Edit {
		remove: Vec::new(),
		add: vec![p(ROOT)],
	};
	router.edit(3, edit).unwrap();
	let told = chains(router.drain(), 3);
	assert_eq!(told.keys().cloned().collect::<Vec<_>>(), [(p("short"), 7)]);
	assert_eq!(told[&(p("short"), 7)].len(), MAX_HOPS - 1);
}

/// An endpoint names itself in no chain, so it takes and tells a claim one hop longer
/// than a relay does: from a scoped neighbour, and on to one.
#[test]
fn an_endpoint_names_itself_in_no_chain() {
	let mut router = Router::<usize, u64, Run>::new(node(1), debounce(HOP));
	router.endpoint();
	open(&mut router, 4, Role::Scoped(vec![p(ROOT)]));
	let longest: Vec<Id> = (100..100 + MAX_HOPS as Id - 1).collect();
	let changes = vec![((p("taken"), 7), chained(longest.clone()))];
	router.recv(4, Msg::Announce { changes }).unwrap();
	let own = router.own().1;
	assert!(
		matches!(own.get(&(p("taken"), 7)), Some(claim) if claim.chain == longest),
		"{own:?}"
	);

	let mut router = Router::<usize, u64, Run>::new(node(1), debounce(HOP));
	router.endpoint();
	open(&mut router, 2, Role::Routing(node(2)));
	open(&mut router, 3, Role::Scoped(vec![p(ROOT)]));
	router.recv(2, route(2, 2, 1)).unwrap();
	let long: Vec<Id> = (100..100 + MAX_HOPS as Id - 2).chain([2]).collect();
	let changes = vec![((p("long"), 7), chained(long.clone()))];
	router
		.recv(
			2,
			Msg::Claims {
				origin: node(2),
				changes,
				floor: 1,
			},
		)
		.unwrap();
	router.drain();
	let edit = Edit {
		remove: Vec::new(),
		add: vec![p(ROOT)],
	};
	router.edit(3, edit).unwrap();
	let told = chains(router.drain(), 3);
	assert_eq!(told.get(&(p("long"), 7)), Some(&long));
}

/// A message that changes one claim twice is one the rule never sends, so it is
/// refused whole, from a routing neighbour or an endpoint.
#[test]
fn a_claim_changed_twice_in_one_message_is_refused() {
	let mut router = relay(1);
	open(&mut router, 2, Role::Routing(node(2)));
	open(&mut router, 3, Role::Endpoint);
	let offer = Offer {
		path: vec![
			Hop {
				node: node(5),
				session: 0,
			},
			Hop {
				node: node(2),
				session: 1,
			},
		]
		.into(),
		draining: false,
		priority: i8::MAX,
		cost: 1,
		marked: false,
	};
	let route = Msg::Route {
		origin: node(5),
		offer: Some(offer),
	};
	router.recv(2, route).unwrap();
	let broadcast = (p("live"), 7);
	let claims = |changes, floor| Msg::Claims {
		origin: node(5),
		changes,
		floor,
	};
	router.recv(2, claims(vec![(broadcast.clone(), live(0))], 1)).unwrap();
	let twice = vec![(broadcast.clone(), Change::Ended), (broadcast.clone(), live(0))];
	assert_eq!(router.recv(2, claims(twice.clone(), 2)), Err(Error::Malformed));
	assert_eq!(router.pick(&broadcast), Some(node(5)), "nothing of it applied");
	router
		.recv(2, claims(vec![(broadcast.clone(), Change::Ended)], 2))
		.unwrap();
	assert_eq!(router.pick(&broadcast), None);
	let announce = Msg::Announce { changes: twice };
	assert_eq!(router.recv(3, announce), Err(Error::Malformed));
	assert!(router.own().1.is_empty());
}

/// The reader keeps nothing of claims that came and went, ended or lost.
#[test]
fn a_claim_that_went_leaves_nothing_in_the_reader() {
	let mut router = relay(1);
	open(&mut router, 2, Role::Endpoint);
	let announce = |path: &str, change| Msg::Announce {
		changes: vec![((p(path), 7), change)],
	};
	router.recv(2, announce("ended", live(0))).unwrap();
	router.recv(2, announce("ended", Change::Ended)).unwrap();
	router.recv(2, announce("lost", live(0))).unwrap();
	router.recv(2, announce("lost", Change::Lost)).unwrap();
	router.timeout(router.deadline().expect("a debounce"));
	router.events();
	assert!(router.shown().is_empty());
}

/// A neighbour asking a prefix under a broader claim is told it there, lowered by the
/// segments between the two.
#[test]
fn a_broader_claim_is_told_lowered_to_the_prefix_asked() {
	let mut router = Router::<usize, u64, Run>::new(node(1), debounce(HOP));
	open(&mut router, 2, Role::Endpoint);
	let announce = Msg::Announce {
		changes: vec![((p("a"), 7), claim(run(1), 0))],
	};
	router.recv(2, announce).unwrap();
	open(&mut router, 3, Role::Endpoint);
	router.drain();
	let edit = Edit {
		remove: Vec::new(),
		add: vec![p("a/b/c")],
	};
	router.edit(3, edit).unwrap();
	let told: Vec<_> = (router.drain().into_iter())
		.filter(|(to, _)| *to == 3)
		.filter_map(|(_, msg)| match msg {
			Msg::Announce { changes } => Some(changes),
			_ => None,
		})
		.flatten()
		.collect();
	assert!(
		matches!(told.as_slice(), [((path, 7), Change::Live(claim))] if *path == p("a/b/c") && claim.item == Run { epoch: 1, above: 2 }),
		"{told:?}"
	);
}

/// A prefix nested in one already asked for, above or below it, is refused, whichever
/// side asks.
#[test]
fn a_nested_prefix_is_refused() {
	let mut router = relay(1);
	router.connect(2, port(Role::Scoped(Vec::new()))).unwrap();
	let add = |path: &str| Edit {
		remove: Vec::new(),
		add: vec![p(path)],
	};
	router.edit(2, add("a/b")).unwrap();
	assert_eq!(router.edit(2, add("a")), Err(Error::Nested), "above");
	assert_eq!(router.edit(2, add("a/b/c")), Err(Error::Nested), "below");
	router.edit(2, add("a/c")).unwrap();
	router.ask(2, add("x/y")).unwrap();
	assert_eq!(router.ask(2, add("x")), Err(Error::Nested), "above");
	assert_eq!(router.ask(2, add("x/y/z")), Err(Error::Nested), "below");
	router.ask(2, add("x/z")).unwrap();
}

/// A prefix this node removes and adds again in one edit is asked for afresh once
/// answered: what it covered goes, and the peer's SYNCED for it is expected again.
#[test]
fn a_prefix_asked_again_in_one_edit_is_asked_afresh() {
	let mut router = relay(1);
	router.connect(2, port(Role::Scoped(Vec::new()))).unwrap();
	let room = (p("live/room"), 7);
	router
		.ask(
			2,
			Edit {
				remove: Vec::new(),
				add: vec![p("live")],
			},
		)
		.unwrap();
	router.recv(2, Msg::Edited).unwrap();
	let announce = Msg::Announce {
		changes: vec![(room.clone(), live(0))],
	};
	router.recv(2, announce.clone()).unwrap();
	router.recv(2, Msg::Synced(p("live"))).unwrap();
	assert_eq!(router.is_synced(2, &p("live")), Some(true));
	assert!(router.peers[&2].given.contains_key(&room));

	router
		.ask(
			2,
			Edit {
				remove: vec![p("live")],
				add: vec![p("live")],
			},
		)
		.unwrap();
	router.recv(2, Msg::Edited).unwrap();
	assert_eq!(router.is_synced(2, &p("live")), Some(false));
	assert!(!router.peers[&2].given.contains_key(&room), "the peer dropped it too");
	router.recv(2, announce).unwrap();
	router.recv(2, Msg::Synced(p("live"))).unwrap();
	assert_eq!(router.is_synced(2, &p("live")), Some(true));
	assert!(router.peers[&2].given.contains_key(&room));
}

/// A request from a marked neighbour never follows a claim that reached this node
/// over a marked link, which that neighbour is never told; another neighbour's may.
#[test]
fn a_marked_request_never_follows_a_marked_claim() {
	let mut router = relay(1);
	let marked = |role| Port {
		upstream: true,
		..port(role)
	};
	router.connect(2, marked(Role::Endpoint)).unwrap();
	router.recv(2, Msg::Edited).unwrap();
	router.connect(3, marked(Role::Endpoint)).unwrap();
	open(&mut router, 4, Role::Endpoint);
	let room = (p("room"), 7);
	let announce = Msg::Announce {
		changes: vec![(room.clone(), live(0))],
	};
	router.recv(2, announce).unwrap();
	// A claim taken over a marked link is filed under the marked identity.
	let marked_me = marked_id(router.me());
	assert!(!router.admits(3, marked_me, &room));
	assert!(router.admits(4, marked_me, &room));
}

/// What a neighbour holds of what this node sent it: each route with its origin's
/// claims, and each claim told.
#[test]
fn a_neighbour_holds_each_route_and_claim_sent() {
	let mut router = relay(1);
	open(&mut router, 2, Role::Endpoint);
	let changes = ["a", "b", "c"].map(|path| ((p(path), 7), live(0)));
	router
		.recv(
			2,
			Msg::Announce {
				changes: changes.into(),
			},
		)
		.unwrap();
	open(&mut router, 3, Role::Endpoint);
	let edit = Edit {
		remove: Vec::new(),
		add: vec![p(ROOT)],
	};
	router.edit(3, edit).unwrap();
	open(&mut router, 4, Role::Routing(node(4)));
	router.drain();
	assert_eq!(router.held(3), 3, "three claims told");
	assert_eq!(router.held(4), 4, "its route to this node, with three claims");
	assert_eq!(router.held(5), 0, "no such neighbour");
}

/// A lost claim waiting out the debounce, or one no route reaches, is shown unavailable
/// to a neighbour that asks, even one unmarked when its source was marked, but never
/// back to its source, marked or not.
#[test]
fn an_unavailable_claim_is_shown_to_every_asker_but_its_source() {
	let mut router = relay(1);
	let marked = Port {
		upstream: true,
		..port(Role::Endpoint)
	};
	router.connect(2, marked).unwrap();
	router.recv(2, Msg::Edited).unwrap();
	open(&mut router, 3, Role::Endpoint);
	let all = || Edit {
		remove: Vec::new(),
		add: vec![p(ROOT)],
	};
	router.edit(2, all()).unwrap();
	router.edit(3, all()).unwrap();
	let announce = |path: &str, change| Msg::Announce {
		changes: vec![((p(path), 7), change)],
	};
	router.recv(2, announce("room", live(0))).unwrap();
	router.recv(3, announce("hall", live(0))).unwrap();
	router.recv(3, announce("yard", live(0))).unwrap();
	router.drain();
	router.recv(2, announce("room", Change::Lost)).unwrap();
	router.recv(3, announce("hall", Change::Lost)).unwrap();
	let told = |to: usize, out: &[(usize, Msg<u64, u64>)]| -> Vec<Change<u64>> {
		(out.iter())
			.filter(|(peer, _)| *peer == to)
			.filter_map(|(_, msg)| match msg {
				Msg::Announce { changes } => Some(changes.clone()),
				_ => None,
			})
			.flatten()
			.map(|(_, change)| change)
			.collect()
	};
	let out = router.drain();
	assert!(
		matches!(told(2, &out).as_slice(), [Change::Live(claim)] if claim.unavailable),
		"hall, to a marked neighbour: {out:?}"
	);
	assert!(
		matches!(told(3, &out).as_slice(), [Change::Live(claim)] if claim.unavailable),
		"room, to an unmarked neighbour: {out:?}"
	);
	// So is a claim its source tells unavailable, which no route reaches.
	let Change::Live(unavailable) = live(0) else {
		unreachable!("a live claim");
	};
	let unavailable = Change::Live(Claim {
		unavailable: true,
		..unavailable
	});
	router.recv(3, announce("yard", unavailable)).unwrap();
	let out = router.drain();
	assert!(told(3, &out).is_empty(), "{out:?}");
	assert!(
		matches!(told(2, &out).as_slice(), [Change::Live(claim)] if claim.unavailable),
		"{out:?}"
	);
}

/// A message outside the sender's role is refused, and so is one a routing neighbour
/// sends before it answered what this node asked.
#[test]
fn a_message_outside_its_role_is_refused() {
	let mut router = Router::<usize, u64, Run>::new(node(1), debounce(HOP));
	router.connect(2, port(Role::Routing(node(2)))).unwrap();
	assert_eq!(router.recv(2, route(5, 2, 1)), Err(Error::Unasked));
	router.recv(2, Msg::Edited).unwrap();
	let announce = Msg::Announce {
		changes: vec![((p("room"), 7), claim(run(0), 0))],
	};
	assert_eq!(router.recv(2, announce), Err(Error::Role));
	open(&mut router, 3, Role::Endpoint);
	let claims = Msg::Claims {
		origin: node(5),
		changes: Vec::new(),
		floor: 1,
	};
	let dead = Msg::Dead {
		hop: Hop {
			node: node(3),
			session: 1,
		},
		far: node(5),
	};
	for msg in [route(5, 3, 1), claims, dead, Msg::Drain { node: node(5) }] {
		assert_eq!(router.recv(3, msg.clone()), Err(Error::Role), "{msg:?}");
	}
}

/// A routing neighbour that stops asking holds nothing this node sent it, and is sent
/// nothing more.
#[test]
fn a_routing_neighbour_that_stops_asking_holds_nothing() {
	let mut router = relay(1);
	open(&mut router, 2, Role::Endpoint);
	let announce = |path: &str| Msg::Announce {
		changes: vec![((p(path), 7), live(0))],
	};
	router.recv(2, announce("room")).unwrap();
	open(&mut router, 3, Role::Routing(node(3)));
	router.drain();
	assert_eq!(router.held(3), 2, "this node's route, with its claim");
	let edit = Edit {
		remove: vec![p(ROOT)],
		add: Vec::new(),
	};
	router.edit(3, edit).unwrap();
	assert_eq!(router.held(3), 0);
	router.drain();
	router.recv(2, announce("hall")).unwrap();
	let out = router.drain();
	assert!(out.iter().all(|(to, _)| *to != 3), "{out:?}");
}

/// A claim chain as long as the longest path is malformed: the rule never builds one.
#[test]
fn a_chain_at_the_longest_path_is_malformed() {
	let mut router = relay(1);
	open(&mut router, 2, Role::Endpoint);
	let announce = |path: &str, hops: usize| {
		let Change::Live(claim) = live(0) else {
			unreachable!("a live claim");
		};
		let chain = (10..).take(hops).collect();
		Msg::Announce {
			changes: vec![((p(path), 7), Change::Live(Claim { chain, ..claim }))],
		}
	};
	assert_eq!(router.recv(2, announce("long", MAX_HOPS)), Err(Error::Malformed));
	router.recv(2, announce("short", MAX_HOPS - 1)).unwrap();
}

/// A copy that lagged and then overtakes another tells what it lacks as lost, unless
/// its message ended it, which shows at once.
#[test]
fn a_lagging_copy_ends_only_what_its_message_ends() {
	use super::super::Kind;
	let mut router = Router::<usize, u64, Run>::new(node(1), debounce(HOP));
	open(&mut router, 2, Role::Routing(node(2)));
	open(&mut router, 3, Role::Routing(node(3)));
	router.recv(2, route(5, 2, 1)).unwrap();
	router.recv(3, route(5, 3, 2)).unwrap();
	let changes = ["a", "b"].map(|path| ((p(path), 7), claim(run(0), 0)));
	let claims = Msg::Claims {
		origin: node(5),
		changes: changes.into(),
		floor: 1,
	};
	router.recv(2, claims).unwrap();
	router.events();
	let claims = Msg::Claims {
		origin: node(5),
		changes: vec![((p("b"), 7), Change::Ended)],
		floor: 2,
	};
	router.recv(3, claims).unwrap();
	let kinds: Vec<_> = (router.events().into_iter())
		.map(|event| (event.claim.to_string(), event.kind))
		.collect();
	assert_eq!(
		kinds,
		[("a".to_string(), Kind::Unavailable), ("b".to_string(), Kind::End)]
	);
}

/// A lost claim goes offline when its debounce fires, never earlier because a later
/// input touched it after its deadline passed.
#[test]
fn a_lost_claim_goes_offline_only_when_its_timer_fires() {
	use super::super::Kind;
	let mut router = Router::<usize, u64, Run>::new(node(1), debounce(HOP));
	open(&mut router, 2, Role::Endpoint);
	open(&mut router, 3, Role::Routing(node(3)));
	router.recv(3, route(5, 3, 1)).unwrap();
	let room = (p("room"), 7);
	let announce = |change| Msg::Announce {
		changes: vec![(room.clone(), change)],
	};
	router.recv(2, announce(claim(run(0), 0))).unwrap();
	router.recv(2, announce(Change::Lost)).unwrap();
	router.events();
	let due = router.deadline().expect("a debounce");
	router.clock(due);
	let claims = Msg::Claims {
		origin: node(5),
		changes: vec![(room.clone(), Change::Lost)],
		floor: 1,
	};
	router.recv(3, claims).unwrap();
	assert!(router.events().is_empty());
	router.timeout(due);
	let kinds: Vec<_> = router.events().into_iter().map(|event| event.kind).collect();
	assert_eq!(kinds, [Kind::Offline]);
}

/// A neighbour is shown, while a lost broadcast waits out its debounce, the claim the
/// reader showed, even when a claim of lower precedence was lost with it.
#[test]
fn a_lost_broadcast_shows_the_claim_the_reader_showed() {
	let mut router = Router::<usize, u64, Run>::new(node(1), debounce(HOP));
	open(&mut router, 2, Role::Routing(node(2)));
	router.recv(2, route(5, 2, 1)).unwrap();
	router.recv(2, route(6, 2, 1)).unwrap();
	let room = (p("room"), 7);
	let claims = |origin, epoch| Msg::Claims {
		origin: node(origin),
		changes: vec![(room.clone(), claim(run(epoch), 0))],
		floor: 1,
	};
	router.recv(2, claims(5, 1)).unwrap();
	router.recv(2, claims(6, 0)).unwrap();
	open(&mut router, 3, Role::Endpoint);
	let edit = Edit {
		remove: Vec::new(),
		add: vec![p(ROOT)],
	};
	router.edit(3, edit).unwrap();
	router.drain();
	router.disconnect(2);
	let told: Vec<_> = (router.drain().into_iter())
		.filter(|(to, _)| *to == 3)
		.filter_map(|(_, msg)| match msg {
			Msg::Announce { changes } => Some(changes),
			_ => None,
		})
		.flatten()
		.collect();
	assert!(
		matches!(told.as_slice(), [(_, Change::Live(claim))] if claim.unavailable && claim.item == run(1)),
		"{told:?}"
	);
}

/// A claim lost while it waits out its debounce keeps the mark of the route it came on:
/// a marked neighbour is never shown it unavailable when it came over a marked link,
/// and is shown it when it came over a plain one.
#[test]
fn a_lost_claim_keeps_the_mark_of_its_route() {
	for marked in [false, true] {
		let mut router = Router::<usize, u64, Run>::new(node(1), debounce(HOP));
		let port = |role, upstream| Port { upstream, ..port(role) };
		router.connect(2, port(Role::Routing(node(2)), marked)).unwrap();
		router.recv(2, Msg::Edited).unwrap();
		router.recv(2, route(5, 2, 1)).unwrap();
		let claims = Msg::Claims {
			origin: node(5),
			changes: vec![((p("room"), 7), claim(run(1), 0))],
			floor: 1,
		};
		router.recv(2, claims).unwrap();
		let ask = |router: &mut Router<usize, u64, Run>, peer| {
			router.recv(peer, Msg::Edited).unwrap();
			let edit = Edit {
				remove: Vec::new(),
				add: vec![p(ROOT)],
			};
			router.edit(peer, edit).unwrap();
		};
		router.connect(3, port(Role::Endpoint, false)).unwrap();
		ask(&mut router, 3);
		router.connect(4, port(Role::Scoped(vec![p(ROOT)]), true)).unwrap();
		ask(&mut router, 4);
		router.drain();

		router.disconnect(2);
		let told = |out: &[(usize, Msg<u64, Run>)], peer| {
			(out.iter())
				.filter(|(to, _)| *to == peer)
				.filter_map(|(_, msg)| match msg {
					Msg::Announce { changes } => Some(changes.clone()),
					_ => None,
				})
				.flatten()
				.collect::<Vec<_>>()
		};
		let out = router.drain();
		let unavailable =
			|told: &[(Broadcast<u64>, Change<Run>)]| matches!(told, [(_, Change::Live(claim))] if claim.unavailable);
		assert!(unavailable(&told(&out, 3)), "marked={marked}: {out:?}");
		assert_eq!(unavailable(&told(&out, 4)), !marked, "marked={marked}: {out:?}");
	}
}

/// A claim outside what this node asked a scoped neighbour for is refused whole.
#[test]
fn a_claim_outside_the_grant_is_refused() {
	let mut router = relay(1);
	open(&mut router, 2, Role::Scoped(vec![p("a")]));
	let inside = ((p("a/x"), 7), live(0));
	let outside = ((p("b/x"), 7), live(0));
	let err = router.recv(
		2,
		Msg::Announce {
			changes: vec![inside.clone(), outside],
		},
	);
	assert_eq!(err, Err(Error::Unasked));
	assert!(router.shown().is_empty(), "nothing of it applied");
	router.recv(2, Msg::Announce { changes: vec![inside] }).unwrap();
	assert_eq!(router.shown().len(), 1);
}

/// A routing neighbour forwards for the whole domain, so it asks for all of it.
#[test]
fn a_routing_neighbour_asks_for_the_whole_tree() {
	let mut router = relay(1);
	router.connect(2, port(Role::Routing(node(2)))).unwrap();
	let edit = Edit {
		remove: Vec::new(),
		add: vec![p("a")],
	};
	assert_eq!(router.edit(2, edit), Err(Error::Partial));
}

/// A neighbour's answer to a prefix this node asks for is synced once it says so, and
/// a prefix not asked for has no answer to wait on.
#[test]
fn a_prefix_is_synced_once_its_answer_says_so() {
	let mut router = relay(1);
	router
		.connect(2, port(Role::Scoped(vec![p("a"), p("a/b"), p("c")])))
		.unwrap();
	let asked: Vec<Msg<u64, u64>> = router.drain().into_iter().map(|(_, msg)| msg).collect();
	let edit = Edit {
		remove: Vec::new(),
		add: vec![p("a"), p("c")],
	};
	assert_eq!(asked, vec![Msg::Ask(edit)], "the wider of two nested regions");
	assert_eq!(router.is_synced(2, &p("a")), Some(false));
	assert_eq!(
		router.recv(2, Msg::Synced(p("a"))),
		Err(Error::Unasked),
		"before the marker"
	);
	router.recv(2, Msg::Edited).unwrap();
	router.recv(2, Msg::Synced(p("a"))).unwrap();
	assert_eq!(router.is_synced(2, &p("a")), Some(true));
	assert_eq!(router.is_synced(2, &p("c")), Some(false));
	assert_eq!(router.is_synced(2, &p("a/b")), None);
	assert_eq!(router.recv(2, Msg::Synced(p("d"))), Err(Error::Unasked));
}

/// Nothing a neighbour sends counts until its answer begins at the marker.
#[test]
fn nothing_counts_before_the_marker() {
	let mut router = relay(1);
	router.connect(2, port(Role::Endpoint)).unwrap();
	let changes = vec![((p("a"), 7), live(0))];
	assert_eq!(router.recv(2, Msg::Announce { changes }), Err(Error::Unasked));
}

/// Claims and news must name a route the neighbour offered, and a route must lead to
/// its origin through its sender.
#[test]
fn news_about_no_route_is_refused() {
	let mut router = relay(1);
	open(&mut router, 2, Role::Routing(node(2)));
	let hop = Hop {
		node: node(3),
		session: 4,
	};
	assert_eq!(router.recv(2, Msg::Dead { hop, far: node(5) }), Err(Error::Unrouted));
	assert_eq!(router.recv(2, Msg::Drain { node: node(5) }), Err(Error::Unrouted));
	let claims = Msg::Claims {
		origin: node(5),
		changes: Vec::new(),
		floor: 1,
	};
	assert_eq!(router.recv(2, claims), Err(Error::Unrouted));
	let offer = |path: Vec<Hop>| Offer {
		path: path.into(),
		draining: false,
		priority: i8::MAX,
		cost: 1,
		marked: false,
	};
	let origin = Hop {
		node: node(5),
		session: 0,
	};
	let sender = Hop {
		node: node(2),
		session: 1,
	};
	// Not through its sender.
	let route = Msg::Route {
		origin: node(5),
		offer: Some(offer(vec![origin, hop])),
	};
	assert_eq!(router.recv(2, route), Err(Error::Malformed));
	// Through this relay.
	let me = Hop {
		node: NodeName {
			relay: 1,
			marked: false,
		},
		session: 3,
	};
	let route = Msg::Route {
		origin: node(5),
		offer: Some(offer(vec![origin, me, sender])),
	};
	assert_eq!(router.recv(2, route), Err(Error::Malformed));
	let route = Msg::Route {
		origin: node(5),
		offer: Some(offer(vec![origin, sender])),
	};
	router.recv(2, route).unwrap();
	// A dead hop the route crosses, with the wrong node at its far end.
	assert_eq!(
		router.recv(
			2,
			Msg::Dead {
				hop: sender,
				far: node(9)
			}
		),
		Err(Error::Malformed)
	);
	let dead = Msg::Dead {
		hop: sender,
		far: node(5),
	};
	router.recv(2, dead.clone()).unwrap();
	// It ended the route: no live one crosses the hop or names the node now.
	assert_eq!(router.recv(2, dead), Err(Error::Unrouted));
	assert_eq!(router.recv(2, Msg::Drain { node: node(5) }), Err(Error::Unrouted));
}

/// Relays exchanging messages until none is left. Each keys a neighbour as
/// `10 * relay + link`, so two relays may hold more than one session.
struct Mesh(BTreeMap<Id, Relay>);

/// Deliver what each of `relays` sends until none sends more. A key below 10 is an
/// endpoint's or scoped neighbour's, which hears nothing.
fn settle<A: Item>(relays: &mut BTreeMap<Id, Router<usize, u64, A>>) {
	loop {
		let mut sent = Vec::new();
		for (&id, router) in relays.iter_mut() {
			for (key, msg) in router.drain() {
				sent.push((key / 10, 10 * id as usize + key % 10, msg));
			}
		}
		let mut delivered = false;
		for (to, from, msg) in sent {
			if let Some(router) = relays.get_mut(&(to as Id)) {
				router.recv(from, msg).unwrap();
				delivered = true;
			}
		}
		if !delivered {
			return;
		}
	}
}

impl Mesh {
	fn new(relays: &[Id]) -> Self {
		Self(relays.iter().map(|&id| (id, relay(id))).collect())
	}

	fn link(&mut self, a: Id, b: Id, link: usize) {
		for (x, y) in [(a, b), (b, a)] {
			let (key, router) = (10 * y as usize + link, self.0.get_mut(&x).unwrap());
			router.connect(key, port(Role::Routing(node(y)))).unwrap();
		}
		self.settle();
	}

	fn close(&mut self, a: Id, b: Id, link: usize) {
		for (x, y) in [(a, b), (b, a)] {
			self.0.get_mut(&x).unwrap().disconnect(10 * y as usize + link);
		}
		self.settle();
	}

	/// An endpoint at `relay` claims `live`, so the relay offers a route to itself.
	fn claim(&mut self, relay: Id) {
		let router = self.0.get_mut(&relay).unwrap();
		open(router, 0, Role::Endpoint);
		let changes = vec![((p("live"), 7), live(0))];
		router.recv(0, Msg::Announce { changes }).unwrap();
		self.settle();
	}

	fn settle(&mut self) {
		settle(&mut self.0);
	}

	fn routes(&self, at: Id, to: Id) -> bool {
		self.0[&at].best(node(to)).is_some()
	}
}

/// Two sessions between the same pair of relays: whichever closes first, even the one
/// the route crosses, a relay that reaches the far one only through them keeps its
/// route.
#[test]
fn a_second_session_keeps_the_route() {
	for (older, used) in [(1, 1), (1, 2), (2, 1), (2, 2)] {
		let mut mesh = Mesh::new(&[1, 2, 3]);
		mesh.link(1, 2, older);
		mesh.link(1, 2, 3 - older);
		mesh.link(1, 3, 1);
		mesh.claim(2);
		assert!(mesh.routes(3, 2), "routed before any close");
		// Close the link the route crosses, or the other one, first.
		let via = mesh.0[&1].best(node(2)).expect("a route").0 % 10;
		let first = if used == 1 { via } else { 3 - via };
		mesh.close(1, 2, first);
		assert!(mesh.routes(3, 2), "closing link {first} first keeps the route");
		mesh.close(1, 2, 3 - first);
		assert!(!mesh.routes(3, 2), "both closed");
	}
}

/// A routing neighbour naming made-up relays on its routes, and each of their sessions
/// closed, grows the floors only by what its live routes hold, and they go with it.
#[test]
fn a_peer_naming_made_up_relays_leaves_no_floors() {
	let mut router = relay(1);
	open(&mut router, 2, Role::Routing(node(2)));
	for made_up in 100..300 {
		let through = Hop {
			node: node(made_up),
			session: 1,
		};
		let path = vec![
			Hop {
				node: node(5),
				session: 0,
			},
			through,
			Hop {
				node: node(2),
				session: 1,
			},
		];
		let offer = Offer {
			path: path.into(),
			draining: false,
			priority: i8::MAX,
			cost: 2,
			marked: false,
		};
		let route = Msg::Route {
			origin: node(5),
			offer: Some(offer),
		};
		router.recv(2, route).unwrap();
		let dead = Msg::Dead {
			hop: through,
			far: node(5),
		};
		router.recv(2, dead).unwrap();
		// The pairs one route joins, and as many it stopped joining.
		assert!(router.kept().closed <= 4, "{:?}", router.kept());
	}
	router.disconnect(2);
	assert_eq!(router.kept().closed, 0);
}

/// A claim lost with nothing to replace it shows unavailable for the debounce, then
/// offline; one that returns meanwhile shows available again, and never went away.
#[test]
fn a_lost_claim_waits_out_the_debounce() {
	let mut router = relay(1);
	open(&mut router, 2, Role::Endpoint);
	let claim = |change| Msg::Announce {
		changes: vec![((p("live"), 7), change)],
	};
	let kinds = |router: &mut Relay| router.events().into_iter().map(|event| event.kind).collect::<Vec<_>>();
	router.recv(2, claim(live(0))).unwrap();
	assert_eq!(kinds(&mut router), [super::super::Kind::Start]);
	router.recv(2, claim(Change::Lost)).unwrap();
	assert_eq!(kinds(&mut router), [super::super::Kind::Unavailable]);
	let half = Instant::ZERO.saturating_add(debounce(HOP) / 2);
	router.timeout(half);
	router.recv(2, claim(live(0))).unwrap();
	assert_eq!(kinds(&mut router), [super::super::Kind::Available]);
	assert_eq!(router.deadline(), None);
	router.recv(2, claim(Change::Lost)).unwrap();
	let due = router.deadline().expect("a deadline");
	assert_eq!(due, half.saturating_add(debounce(HOP)));
	router.timeout(due.saturating_sub(Duration::from_millis(1)));
	assert_eq!(kinds(&mut router), [super::super::Kind::Unavailable]);
	router.timeout(due);
	assert_eq!(kinds(&mut router), [super::super::Kind::Offline]);
	// A publisher ending its claim shows at once.
	router.recv(2, claim(live(0))).unwrap();
	router.recv(2, claim(Change::Ended)).unwrap();
	let kinds = kinds(&mut router);
	assert_eq!(kinds, [super::super::Kind::Start, super::super::Kind::End]);
	assert_eq!(router.deadline(), None);
}

/// A claim a scoped neighbour tells unavailable stays, and a request naming this node
/// fails closed meanwhile. Lost, it waits only what is left of the debounce from when
/// the reader first showed it unavailable, so a domain past a grant lets it go about
/// when the neighbour's reader did, not a debounce later.
#[test]
fn a_claim_told_unavailable_waits_from_then() {
	use super::super::Kind;
	let mut router = relay(1);
	open(&mut router, 2, Role::Scoped(vec![p(ROOT)]));
	let claim = |change| Msg::Announce {
		changes: vec![((p("live"), 7), change)],
	};
	let unavailable = match live(0) {
		Change::Live(claim) => Change::Live(Claim {
			unavailable: true,
			..claim
		}),
		_ => unreachable!(),
	};
	let kinds = |router: &mut Relay| router.events().into_iter().map(|event| event.kind).collect::<Vec<_>>();
	let request = (p("live/x"), 7);
	router.recv(2, claim(live(0))).unwrap();
	assert_eq!(router.step(node(1), &request, None), Some(Next::Local(2)));
	let since = Instant::ZERO;
	router.recv(2, claim(unavailable.clone())).unwrap();
	assert_eq!(kinds(&mut router), [Kind::Start, Kind::Unavailable]);
	assert_eq!(router.step(node(1), &request, None), None, "fails closed");
	assert_eq!(router.pick(&request), None, "fails closed");
	assert_eq!(router.deadline(), None, "a claim kept waits for nothing");
	router.timeout(since.saturating_add(debounce(HOP) / 2));
	router.recv(2, claim(Change::Lost)).unwrap();
	assert_eq!(router.deadline(), Some(since.saturating_add(debounce(HOP))));
	router.timeout(since.saturating_add(debounce(HOP)));
	assert_eq!(kinds(&mut router), [Kind::Offline]);
	// Unavailable for the whole debounce before it is lost, it goes at once.
	router.recv(2, claim(live(0))).unwrap();
	router.recv(2, claim(unavailable)).unwrap();
	let since = since.saturating_add(debounce(HOP));
	router.timeout(since.saturating_add(debounce(HOP)));
	router.recv(2, claim(Change::Lost)).unwrap();
	assert_eq!(kinds(&mut router), [Kind::Start, Kind::Unavailable, Kind::Offline]);
	assert_eq!(router.deadline(), None);
}

/// A scoped neighbour's claim first told unavailable is not there: nothing can serve
/// it, so it is not taken until it is told available. Of the claims neighbours gave at
/// one precedence, an available one is announced and serves, and with every one
/// unavailable a request naming this node fails closed. A newer run first told
/// unavailable leaves an older one standing, as one never told would, whether a new
/// neighbour tells it or one that gave the older run, which no longer gives that run.
/// Taken, the newer run outranks the older one, unavailable or not.
#[test]
fn a_claim_first_told_unavailable_is_not_there() {
	use super::super::Kind;
	let mut router = Router::<usize, u64, Run>::new(node(1), debounce(HOP));
	for peer in [2, 3, 4] {
		open(&mut router, peer, Role::Scoped(vec![p(ROOT)]));
	}
	let broadcast = (p("live"), 7);
	let told = |epoch, unavailable| {
		let Change::Live(claim) = claim(run(epoch), 0) else {
			unreachable!()
		};
		Msg::Announce {
			changes: vec![(broadcast.clone(), Change::Live(Claim { unavailable, ..claim }))],
		}
	};
	let me = router.me();
	let own = |router: &Router<usize, u64, Run>| {
		(router.own().1.get(&broadcast)).map(|claim| (claim.item.epoch, claim.unavailable))
	};

	router.recv(2, told(1, true)).unwrap();
	assert_eq!(own(&router), None, "first told unavailable");
	assert_eq!(router.pick(&broadcast), None);
	assert!(router.events().is_empty());
	router.recv(2, told(1, false)).unwrap();
	assert_eq!(own(&router), Some((1, false)), "then available");
	assert_eq!(router.step(me, &broadcast, None), Some(Next::Local(2)));

	// Two neighbours give the run; the one still available serves.
	router.recv(3, told(1, false)).unwrap();
	router.recv(2, told(1, true)).unwrap();
	assert_eq!(own(&router), Some((1, false)));
	assert_eq!(router.step(me, &broadcast, None), Some(Next::Local(3)));
	router.recv(3, told(1, true)).unwrap();
	assert_eq!(own(&router), Some((1, true)), "every one unavailable");
	assert_eq!(router.step(me, &broadcast, None), None, "fails closed");
	assert_eq!(router.pick(&broadcast), None, "fails closed");
	router.recv(2, told(1, false)).unwrap();
	assert_eq!(router.step(me, &broadcast, None), Some(Next::Local(2)));
	assert_eq!(
		(router.events().into_iter().map(|event| event.kind)).collect::<Vec<_>>(),
		[Kind::Start, Kind::Unavailable, Kind::Available]
	);

	// A newer run first told unavailable is not there either, from a neighbour that
	// gave the older run, which it no longer gives, or from a new one.
	router.recv(3, told(1, false)).unwrap();
	router.recv(2, told(2, true)).unwrap();
	assert_eq!(own(&router), Some((1, false)), "the older run stands");
	assert_eq!(
		router.step(me, &broadcast, None),
		Some(Next::Local(3)),
		"where it is still given"
	);
	router.recv(4, told(2, true)).unwrap();
	assert_eq!(own(&router), Some((1, false)), "the older run stands");
	assert_eq!(router.step(me, &broadcast, None), Some(Next::Local(3)));
	router.recv(4, told(2, false)).unwrap();
	assert_eq!(own(&router), Some((2, false)), "taken, the newer run outranks");
	assert_eq!(router.step(me, &broadcast, None), Some(Next::Local(4)));
	router.recv(4, told(2, true)).unwrap();
	assert_eq!(own(&router), Some((2, true)), "unavailable or not");
	assert_eq!(router.step(me, &broadcast, None), None);
	// The last neighbour giving the older run moves to the newer one unavailable: the
	// older run is lost, and the newer one, which neighbour 4 gave, stays.
	router.recv(3, told(2, true)).unwrap();
	assert_eq!(own(&router), Some((2, true)));
	let lost = Msg::Announce {
		changes: vec![(broadcast.clone(), Change::Lost)],
	};
	router.recv(4, lost).unwrap();
	assert_eq!(own(&router), None, "no neighbour gives either run");
}

/// An endpoint asking for a prefix under a broader claim is shown that claim at the
/// prefix, and an edit swaps what it is shown in place.
#[test]
fn an_endpoint_is_shown_what_covers_its_prefix() {
	let mut router = relay(1);
	open(&mut router, 2, Role::Endpoint);
	router
		.recv(
			2,
			Msg::Announce {
				changes: vec![((p("live"), 7), live(0)), ((p("live/a/x"), 8), live(0))],
			},
		)
		.unwrap();
	open(&mut router, 3, Role::Endpoint);
	router.drain();
	router
		.edit(
			3,
			Edit {
				remove: Vec::new(),
				add: vec![p("live/a")],
			},
		)
		.unwrap();
	let out = router.drain();
	let told: Vec<&Msg<u64, u64>> = (out.iter()).filter(|(to, _)| *to == 3).map(|(_, msg)| msg).collect();
	let shown = |path: &str, identity: u64| {
		told.iter().any(|msg| {
				matches!(msg, Msg::Announce { changes } if changes.iter().any(|((at, id), change)| *at == p(path) && *id == identity && matches!(change, Change::Live(_))))
			})
	};
	assert!(shown("live/a", 7), "the broader claim at the prefix: {told:?}");
	assert!(shown("live/a/x", 8), "the claim inside: {told:?}");
	assert_eq!(told.first(), Some(&&Msg::Edited));
	assert_eq!(told.last(), Some(&&Msg::Synced(p("live/a"))));
	// Withdrawing the broader claim withdraws what stood for it.
	router
		.recv(
			2,
			Msg::Announce {
				changes: vec![((p("live"), 7), Change::Ended)],
			},
		)
		.unwrap();
	let out = router.drain();
	assert!(out.iter().any(|(to, msg)| *to == 3
		&& matches!(msg, Msg::Announce { changes } if changes == &vec![((p("live/a"), 7), Change::Ended)])));
	// Removing a prefix and adding it again in one edit, as a peer changing what it
	// asks of the prefix does, tells what it covers again: the peer dropped it.
	router
		.edit(
			3,
			Edit {
				remove: vec![p("live/a")],
				add: vec![p("live/a")],
			},
		)
		.unwrap();
	let out = router.drain();
	let told: Vec<&Msg<u64, u64>> = (out.iter()).filter(|(to, _)| *to == 3).map(|(_, msg)| msg).collect();
	assert_eq!(told.first(), Some(&&Msg::Edited));
	assert!(
			told.iter().any(|msg| matches!(msg, Msg::Announce { changes } if changes.iter().any(|((at, id), change)| *at == p("live/a/x") && *id == 8 && matches!(change, Change::Live(_))))),
			"the claim inside is told again: {told:?}"
		);
	assert_eq!(told.last(), Some(&&Msg::Synced(p("live/a"))));
	// Swapping its prefix in place drops what the old one covered, silently.
	router
		.edit(
			3,
			Edit {
				remove: vec![p("live/a")],
				add: vec![p("other")],
			},
		)
		.unwrap();
	let out = router.drain();
	let told: Vec<&Msg<u64, u64>> = (out.iter()).filter(|(to, _)| *to == 3).map(|(_, msg)| msg).collect();
	assert_eq!(told, [&Msg::Edited, &Msg::Synced(p("other"))]);
	assert_eq!(router.kept().told, 0);
}

/// A claim moving to an identity that never announced reaches a routing neighbour
/// under the new identity before it leaves the old one.
#[test]
fn a_claim_moving_identity_is_routed_before_it_leaves() {
	let mut router = relay(1);
	router
		.connect(
			2,
			Port {
				upstream: true,
				..port(Role::Endpoint)
			},
		)
		.unwrap();
	router.recv(2, Msg::Edited).unwrap();
	open(&mut router, 3, Role::Routing(node(3)));
	open(&mut router, 5, Role::Endpoint);
	router.drain();

	let broadcast = (p("live"), 7);
	let give = |change| Msg::Announce {
		changes: vec![(broadcast.clone(), change)],
	};
	router.recv(5, give(live(0))).unwrap();
	router.recv(2, give(live(0))).unwrap();
	router.drain();
	assert!(
		router.own().1.contains_key(&broadcast),
		"the unmarked giver is preferred"
	);

	router.recv(5, give(Change::Lost)).unwrap();
	let out: Vec<_> = (router.drain().into_iter())
		.filter(|(to, _)| *to == 3)
		.map(|(_, msg)| msg)
		.collect();
	let me = router.me();
	let me_marked = router.me_marked();
	let routed = out
		.iter()
		.position(|msg| matches!(msg, Msg::Route { origin, offer: Some(_) } if *origin == me_marked));
	let left = out.iter().position(|msg| {
		matches!(msg, Msg::Claims { origin, changes, .. }
				if *origin == me && changes.iter().any(|(_, change)| *change == Change::Lost))
	});
	let (Some(routed), Some(left)) = (routed, left) else {
		panic!("the move was not told: {out:?}");
	};
	assert!(routed < left, "the old identity left first: {out:?}");
	assert!(router.own_as(me_marked).1.contains_key(&broadcast));
}

/// A route that starts in the same batch as another node's withdrawal is forwarded
/// ahead of it, as a claim moving between a node's two identities needs at each hop.
#[test]
fn a_route_started_before_a_withdrawal_is_forwarded_before_it() {
	let mut router = relay(1);
	open(&mut router, 2, Role::Routing(node(2)));
	open(&mut router, 3, Role::Routing(node(3)));
	router.drain();

	let route = |origin: Id| Msg::Route {
		origin: node(origin),
		offer: Some(Offer {
			path: vec![
				Hop {
					node: node(origin),
					session: 0,
				},
				Hop {
					node: node(2),
					session: 1,
				},
			]
			.into(),
			draining: false,
			priority: i8::MAX,
			cost: 1,
			marked: false,
		}),
	};
	let broadcast = (p("live"), 7);
	let claims = |origin: Id, change, floor| Msg::Claims {
		origin: node(origin),
		changes: vec![(broadcast.clone(), change)],
		floor,
	};
	router.recv(2, route(2)).unwrap();
	router.recv(2, claims(2, live(0), 1)).unwrap();
	router.drain();

	router.recv(2, route(20)).unwrap();
	router.recv(2, claims(20, live(0), 1)).unwrap();
	router.recv(2, claims(2, Change::Lost, 2)).unwrap();
	let out: Vec<_> = (router.drain().into_iter())
		.filter(|(to, _)| *to == 3)
		.map(|(_, msg)| msg)
		.collect();
	let routed = out
		.iter()
		.position(|msg| matches!(msg, Msg::Route { origin, offer: Some(_) } if *origin == node(20)));
	let left = out.iter().position(|msg| {
		matches!(msg, Msg::Claims { origin, changes, .. }
				if *origin == node(2) && changes.iter().any(|(_, change)| *change == Change::Lost))
	});
	let (Some(routed), Some(left)) = (routed, left) else {
		panic!("the move was not forwarded: {out:?}");
	};
	assert!(routed < left, "the withdrawal went first: {out:?}");
	assert!(
		out[routed..left].iter().any(
			|msg| matches!(msg, Msg::Claims { origin, changes, .. } if *origin == node(20) && !changes.is_empty())
		),
		"the new route came without its claim: {out:?}"
	);
}

/// A route that turns marked ends at an upstream before the upstream hears another
/// claim of it.
#[test]
fn a_route_turning_marked_ends_at_an_upstream_before_its_claims() {
	let mut router = relay(1);
	let upstream = |router: &mut Relay, peer: usize| {
		router
			.connect(
				peer,
				Port {
					upstream: true,
					..port(Role::Routing(node(peer as Id)))
				},
			)
			.unwrap();
		router.recv(peer, Msg::Edited).unwrap();
		router
			.edit(
				peer,
				Edit {
					remove: Vec::new(),
					add: vec![p(ROOT)],
				},
			)
			.unwrap();
	};
	open(&mut router, 3, Role::Routing(node(3)));
	upstream(&mut router, 4);
	upstream(&mut router, 6);
	router.drain();

	let route = |via: Id| Msg::Route {
		origin: node(9),
		offer: Some(Offer {
			path: vec![
				Hop {
					node: node(9),
					session: 0,
				},
				Hop {
					node: node(via),
					session: 1,
				},
			]
			.into(),
			draining: false,
			priority: i8::MAX,
			cost: 1,
			marked: false,
		}),
	};
	let claims = |broadcast: (Path, u64), floor| Msg::Claims {
		origin: node(9),
		changes: vec![(broadcast, live(0))],
		floor,
	};
	router.recv(3, route(3)).unwrap();
	router.recv(4, route(4)).unwrap();
	router.recv(3, claims((p("live"), 7), 1)).unwrap();
	let out = router.drain();
	assert!(
		(out.iter()).any(|(to, msg)| *to == 6 && matches!(msg, Msg::Route { offer: Some(_), .. })),
		"the unmarked route reaches the other upstream: {out:?}"
	);

	router
		.recv(
			3,
			Msg::Route {
				origin: node(9),
				offer: None,
			},
		)
		.unwrap();
	router.recv(4, claims((p("more"), 7), 2)).unwrap();
	let out: Vec<_> = (router.drain().into_iter())
		.filter(|(to, _)| *to == 6)
		.map(|(_, msg)| msg)
		.collect();
	let ended = out
		.iter()
		.position(|msg| matches!(msg, Msg::Route { origin, offer: None } if *origin == node(9)));
	let told = out.iter().position(
		|msg| matches!(msg, Msg::Claims { origin, changes, .. } if *origin == node(9) && !changes.is_empty()),
	);
	assert!(ended.is_some(), "the marked route stays at the upstream: {out:?}");
	assert!(
		told.is_none_or(|told| told > ended.unwrap()),
		"told a claim first: {out:?}"
	);
}

/// A neighbour that keeps a route that turned marked hears the mark before another
/// claim of it, so it never passes the claim to its own upstream as unmarked.
#[test]
fn a_route_turning_marked_is_remarked_before_its_claims() {
	let mut router = relay(1);
	open(&mut router, 3, Role::Routing(node(3)));
	open(&mut router, 5, Role::Routing(node(5)));
	router
		.connect(
			4,
			Port {
				upstream: true,
				..port(Role::Routing(node(4)))
			},
		)
		.unwrap();
	router.recv(4, Msg::Edited).unwrap();
	router
		.edit(
			4,
			Edit {
				remove: Vec::new(),
				add: vec![p(ROOT)],
			},
		)
		.unwrap();
	router.drain();

	let route = |via: Id| Msg::Route {
		origin: node(9),
		offer: Some(Offer {
			path: vec![
				Hop {
					node: node(9),
					session: 0,
				},
				Hop {
					node: node(via),
					session: 1,
				},
			]
			.into(),
			draining: false,
			priority: i8::MAX,
			cost: 1,
			marked: false,
		}),
	};
	let claims = |broadcast: (Path, u64), floor| Msg::Claims {
		origin: node(9),
		changes: vec![(broadcast, live(0))],
		floor,
	};
	router.recv(3, route(3)).unwrap();
	router.recv(4, route(4)).unwrap();
	router.recv(3, claims((p("live"), 7), 1)).unwrap();
	router.drain();

	router
		.recv(
			3,
			Msg::Route {
				origin: node(9),
				offer: None,
			},
		)
		.unwrap();
	router.recv(4, claims((p("more"), 7), 2)).unwrap();
	let out: Vec<_> = (router.drain().into_iter())
		.filter(|(to, _)| *to == 5)
		.map(|(_, msg)| msg)
		.collect();
	let remarked = out
		.iter()
		.position(|msg| matches!(msg, Msg::Route { origin, offer: Some(offer) } if *origin == node(9) && offer.marked));
	let told = out.iter().position(
		|msg| matches!(msg, Msg::Claims { origin, changes, .. } if *origin == node(9) && !changes.is_empty()),
	);
	let (Some(remarked), Some(told)) = (remarked, told) else {
		panic!("the change was not told: {out:?}");
	};
	assert!(remarked < told, "told a claim before the mark: {out:?}");
}

/// A marked route that stops reaching its node leaves the node's claims marked, so an
/// upstream is not told them, even unavailable, and a plain neighbour is told them
/// unavailable and marked. While the route reaches them, each way to them is marked.
#[test]
fn claims_keep_their_mark_once_no_route_reaches_them() {
	let mut router = relay(1);
	let upstream = |role| Port {
		upstream: true,
		..port(role)
	};
	router.connect(4, upstream(Role::Routing(node(4)))).unwrap();
	router.recv(4, Msg::Edited).unwrap();
	router.connect(6, upstream(Role::Scoped(vec![p(ROOT)]))).unwrap();
	router.recv(6, Msg::Edited).unwrap();
	router
		.edit(
			6,
			Edit {
				remove: Vec::new(),
				add: vec![p(ROOT)],
			},
		)
		.unwrap();
	open(&mut router, 7, Role::Scoped(vec![p(ROOT)]));
	router
		.edit(
			7,
			Edit {
				remove: Vec::new(),
				add: vec![p(ROOT)],
			},
		)
		.unwrap();
	router.drain();

	let sender = Hop {
		node: node(4),
		session: 1,
	};
	let route = Msg::Route {
		origin: node(9),
		offer: Some(Offer {
			path: vec![
				Hop {
					node: node(9),
					session: 0,
				},
				sender,
			]
			.into(),
			draining: false,
			priority: i8::MAX,
			cost: 1,
			marked: false,
		}),
	};
	router.recv(4, route).unwrap();
	let claims = Msg::Claims {
		origin: node(9),
		changes: vec![((p("live"), 7), live(0))],
		floor: 1,
	};
	router.recv(4, claims).unwrap();
	let ways = router.ways(&(p("live"), 7));
	assert!(!ways.is_empty() && ways.iter().all(|way| way.claim.marked), "{ways:?}");
	router
		.recv(
			4,
			Msg::Dead {
				hop: sender,
				far: node(9),
			},
		)
		.unwrap();
	let out = router.drain();
	let told: Vec<_> = (out.iter())
		.filter(|(to, msg)| *to == 6 && matches!(msg, Msg::Announce { changes } if !changes.is_empty()))
		.collect();
	assert!(told.is_empty(), "the upstream was told the claim: {told:?}");
	let plain: Vec<_> = (out.iter())
		.filter(|(to, _)| *to == 7)
		.filter_map(|(_, msg)| match msg {
			Msg::Announce { changes } => Some(changes),
			_ => None,
		})
		.flatten()
		.collect();
	assert!(
		matches!(plain.last(), Some((_, Change::Live(claim))) if claim.unavailable && claim.marked),
		"{plain:?}"
	);
}

/// A path names a marked Node ID only as the node it leads to, followed by that node
/// itself, unmarked, at session 0; anything else is refused. The marked hop counts
/// toward the longest path like any other.
#[test]
fn a_marked_node_id_leads_a_path_and_counts_as_a_hop() {
	let mut router = relay(1);
	open(&mut router, 2, Role::Routing(node(2)));
	let marked = NodeName {
		marked: true,
		..node(5)
	};
	let hop = |node: NodeName, session| Hop { node, session };
	let offer = |path: Vec<Hop>| Offer {
		path: path.into(),
		draining: false,
		priority: i8::MAX,
		cost: 1,
		marked: true,
	};
	let send = |router: &mut Relay, origin: NodeName, path: Vec<Hop>| {
		router.recv(
			2,
			Msg::Route {
				origin,
				offer: Some(offer(path)),
			},
		)
	};
	let sender = hop(node(2), 1);
	// Alone, followed by another node, by itself at a session, or past the first hop.
	for path in [
		vec![hop(marked, 0), sender],
		vec![hop(marked, 0), hop(node(6), 0), sender],
		vec![hop(marked, 0), hop(node(5), 3), sender],
	] {
		assert_eq!(
			send(&mut router, marked, path.clone()),
			Err(Error::Malformed),
			"{path:?}"
		);
	}
	assert_eq!(
		send(&mut router, node(5), vec![hop(node(5), 0), hop(marked, 0), sender]),
		Err(Error::Malformed)
	);
	send(&mut router, marked, vec![hop(marked, 0), hop(node(5), 0), sender]).unwrap();
	assert!(router.best(marked).is_some());

	// A marked identity holds no session, so a neighbour naming itself by one is refused
	// the route to itself, the marked hop alone.
	let named = NodeName {
		marked: true,
		..node(3)
	};
	open(&mut router, 3, Role::Routing(named));
	let own = Msg::Route {
		origin: named,
		offer: Some(Offer {
			cost: 0,
			..offer(vec![hop(named, 0)])
		}),
	};
	assert_eq!(router.recv(3, own), Err(Error::Malformed));

	// Through relays 10 and up, as long as the path may be, the marked hop included,
	// it is heard and never used, as any route at the longest path.
	let through = |len: usize| {
		let mut path = vec![hop(marked, 0), hop(node(5), 0)];
		path.extend((10..).take(len - 3).map(|relay| hop(node(relay), 1)));
		path.push(sender);
		path
	};
	send(&mut router, marked, through(MAX_HOPS - 1)).unwrap();
	assert!(router.best(marked).is_some(), "one hop short of the longest path");
	send(&mut router, marked, through(MAX_HOPS)).unwrap();
	assert!(
		router.best(marked).is_none(),
		"the marked hop counts toward the longest path"
	);
	assert_eq!(send(&mut router, marked, through(MAX_HOPS + 1)), Err(Error::Malformed));
}

/// A route that turns marked at the same rank re-tells a scoped neighbour each claim
/// it reaches, now marked.
#[test]
fn a_route_turning_marked_at_equal_rank_retells_its_claims() {
	let mut router = relay(1);
	open(&mut router, 3, Role::Routing(node(3)));
	router
		.connect(
			4,
			Port {
				upstream: true,
				..port(Role::Routing(node(4)))
			},
		)
		.unwrap();
	router.recv(4, Msg::Edited).unwrap();
	router
		.edit(
			4,
			Edit {
				remove: Vec::new(),
				add: vec![p(ROOT)],
			},
		)
		.unwrap();
	open(&mut router, 5, Role::Scoped(vec![p(ROOT)]));
	router
		.edit(
			5,
			Edit {
				remove: Vec::new(),
				add: vec![p(ROOT)],
			},
		)
		.unwrap();
	router.drain();

	let route = |via: Id| Msg::Route {
		origin: node(9),
		offer: Some(Offer {
			path: vec![
				Hop {
					node: node(9),
					session: 0,
				},
				Hop {
					node: node(via),
					session: 1,
				},
			]
			.into(),
			draining: false,
			priority: i8::MAX,
			cost: 1,
			marked: false,
		}),
	};
	router.recv(3, route(3)).unwrap();
	router.recv(4, route(4)).unwrap();
	let broadcast = (p("live"), 7);
	let claims = Msg::Claims {
		origin: node(9),
		changes: vec![(broadcast.clone(), live(0))],
		floor: 1,
	};
	router.recv(3, claims).unwrap();
	let told = |out: Vec<(usize, Msg<u64, u64>)>| {
		(out.into_iter()).find_map(|(to, msg)| match msg {
			Msg::Announce { changes } if to == 5 => (changes.into_iter())
				.find(|(told, _)| told.0 == broadcast.0)
				.and_then(|(_, change)| match change {
					Change::Live(claim) => Some(claim),
					_ => None,
				}),
			_ => None,
		})
	};
	let first = told(router.drain()).expect("the scoped neighbour is told the claim");
	assert!(!first.marked, "the unmarked route is preferred");

	router
		.recv(
			3,
			Msg::Route {
				origin: node(9),
				offer: None,
			},
		)
		.unwrap();
	let again = told(router.drain()).expect("the scoped neighbour is told the claim again");
	assert!(again.marked, "now reached over a marked link");
}

/// A claim taken over a marked link goes under the node's marked identity, whose route
/// is marked: an unmarked routing neighbour gets the route with the claim, a marked one
/// neither, and the node's own copy stays whole for every neighbour. A scoped neighbour
/// is told the claim with its mark, and files it under its own marked identity.
#[test]
fn a_claim_taken_over_a_marked_link_goes_under_the_marked_identity() {
	let mut router = relay(1);
	let marked = Port {
		upstream: true,
		..port(Role::Endpoint)
	};
	router.connect(2, marked.clone()).unwrap();
	router.recv(2, Msg::Edited).unwrap();
	open(&mut router, 3, Role::Routing(node(3)));
	router
		.connect(
			4,
			Port {
				role: Role::Routing(node(4)),
				..marked
			},
		)
		.unwrap();
	router.recv(4, Msg::Edited).unwrap();
	router
		.edit(
			4,
			Edit {
				remove: Vec::new(),
				add: vec![p(ROOT)],
			},
		)
		.unwrap();
	open(&mut router, 5, Role::Scoped(vec![p(ROOT)]));
	router
		.edit(
			5,
			Edit {
				remove: Vec::new(),
				add: vec![p(ROOT)],
			},
		)
		.unwrap();
	router.drain();

	let local = Msg::Announce {
		changes: vec![((p("local"), 8), live(0))],
	};
	router.recv(5, local).unwrap();
	router.drain();
	let upstream = Msg::Announce {
		changes: vec![((p("live"), 7), live(0))],
	};
	router.recv(2, upstream).unwrap();
	let out = router.drain();

	let me_marked = router.me_marked();
	assert_ne!(me_marked, router.me());
	assert!(
		!router.own().1.contains_key(&(p("live"), 7)),
		"filed under the node's own ID"
	);
	assert!(router.own().1.contains_key(&(p("local"), 8)));
	let (_, marked_claims) = router.own_as(me_marked);
	assert!(marked_claims[&(p("live"), 7)].marked);

	let to = |peer: usize| -> Vec<&Msg<u64, u64>> {
		(out.iter()).filter(|(to, _)| *to == peer).map(|(_, msg)| msg).collect()
	};
	let routed = |msgs: &[&Msg<u64, u64>]| {
		msgs.iter()
			.any(|msg| matches!(msg, Msg::Route { origin, offer: Some(_) } if *origin == me_marked))
	};
	let unmarked = to(3);
	assert!(
		routed(&unmarked),
		"an unmarked neighbour is offered the marked identity: {unmarked:?}"
	);
	let offer = unmarked.iter().find_map(|msg| match msg {
		Msg::Route {
			origin,
			offer: Some(offer),
		} if *origin == me_marked => Some(offer),
		_ => None,
	});
	assert!(offer.expect("the route").marked, "the route is marked from the start");
	let upstream = to(4);
	assert!(!routed(&upstream), "a marked neighbour is offered it: {upstream:?}");
	assert!(
		!upstream
			.iter()
			.any(|msg| matches!(msg, Msg::Claims { changes, .. } if !changes.is_empty())),
		"a marked neighbour heard a claim: {upstream:?}"
	);
	let scoped = to(5);
	let told = scoped.iter().find_map(|msg| match msg {
		Msg::Announce { changes } => changes.iter().find(|((path, _), _)| *path == p("live")),
		_ => None,
	});
	let Some((_, Change::Live(told))) = told else {
		panic!("the scoped neighbour was not told the claim: {scoped:?}");
	};
	assert!(told.marked, "the scoped neighbour is told the mark");

	// Across the grant, the claim lands under the receiver's marked identity, never
	// offered to its own marked neighbour.
	let mut far = relay(10);
	open(&mut far, 11, Role::Scoped(vec![p(ROOT)]));
	far.connect(
		12,
		Port {
			upstream: true,
			..port(Role::Routing(node(12)))
		},
	)
	.unwrap();
	far.recv(12, Msg::Edited).unwrap();
	far.edit(
		12,
		Edit {
			remove: Vec::new(),
			add: vec![p(ROOT)],
		},
	)
	.unwrap();
	far.drain();
	let changes = vec![((p("live"), 7), Change::Live(told.clone()))];
	far.recv(11, Msg::Announce { changes }).unwrap();
	let out = far.drain();
	assert!(far.own().1.is_empty());
	assert!(far.own_as(far.me_marked()).1.contains_key(&(p("live"), 7)));
	assert!(
		!out.iter()
			.any(|(to, msg)| *to == 12 && matches!(msg, Msg::Route { offer: Some(_), .. } | Msg::Claims { .. })),
		"a marked neighbour heard of it: {out:?}"
	);
}

/// Among claims of equal rank, one no marked link reached is closest, as a route is
/// chosen, so an upstream is told it rather than nothing. Node 4's claim reaches this
/// node over a link it marked and node 5's over one it did not, at the same rank, and
/// node 4 names the lower Node ID.
#[test]
fn an_unmarked_claim_is_closest_among_equal_ranks() {
	let mut router: Router<usize, u64, Run> = Router::new(node(1), debounce(HOP));
	let upstream = |role| Port {
		upstream: true,
		..port(role)
	};
	router.connect(2, upstream(Role::Routing(node(2)))).unwrap();
	router.recv(2, Msg::Edited).unwrap();
	open(&mut router, 3, Role::Routing(node(3)));
	router.connect(6, upstream(Role::Scoped(vec![p(ROOT)]))).unwrap();
	router.recv(6, Msg::Edited).unwrap();
	let all = Edit {
		remove: Vec::new(),
		add: vec![p(ROOT)],
	};
	router.edit(2, all.clone()).unwrap();
	router.edit(6, all).unwrap();
	router.drain();

	let room = (p("live"), 7);
	for (origin, via) in [(4, 2), (5, 3)] {
		router.recv(via, route(origin, via as Id, 1)).unwrap();
		let claims = Msg::Claims {
			origin: node(origin),
			changes: vec![(room.clone(), claim(run(0), 0))],
			floor: 1,
		};
		router.recv(via, claims).unwrap();
	}
	let out = router.drain();
	let told = (out.iter()).any(|(to, msg)| {
			*to == 6 && matches!(msg, Msg::Announce { changes } if changes.iter().any(|(at, change)| *at == room && matches!(change, Change::Live(_))))
		});
	assert!(told, "the upstream was told nothing: {out:?}");
	assert_eq!(router.pick(&room), Some(node(5)), "the unmarked claim is closest");
}

/// A route that turns marked at the same rank, through the same session and path,
/// changes which of two equal-rank claims is closest, so it is logged as a change to
/// the ways (#9114 logs only those) and the closest way moves with it. Node 4's claim
/// reaches this node over a link it marked and node 5's over one it did not; then node
/// 5's route turns marked, and node 4's gains an unmarked one.
#[test]
fn a_route_flipping_which_claim_is_unmarked_reaches_its_followers() {
	let mut router: Router<usize, u64, Run> = Router::new(node(1), debounce(HOP));
	router.follow();
	router
		.connect(
			2,
			Port {
				upstream: true,
				..port(Role::Routing(node(2)))
			},
		)
		.unwrap();
	router.recv(2, Msg::Edited).unwrap();
	open(&mut router, 3, Role::Routing(node(3)));
	router.drain();

	let room = (p("live"), 7);
	for (origin, via) in [(4, 2), (5, 3)] {
		router.recv(via, route(origin, via as Id, 1)).unwrap();
		let claims = Msg::Claims {
			origin: node(origin),
			changes: vec![(room.clone(), claim(run(0), 0))],
			floor: 1,
		};
		router.recv(via, claims).unwrap();
	}
	router.drain();
	router.changes();
	assert_eq!(router.pick(&room), Some(node(5)), "the unmarked claim is closest");

	let closest = |router: &Router<usize, u64, Run>| {
		(router.ways(&room).into_iter())
			.filter(|way| way.closest)
			.map(|way| (way.origin, way.next, way.claim.marked))
			.collect::<Vec<_>>()
	};
	let mut marked = route(5, 3, 1);
	if let Msg::Route { offer: Some(offer), .. } = &mut marked {
		offer.marked = true;
	}
	router.recv(3, marked).unwrap();
	router.drain();
	assert_eq!(
		router.changes().routes,
		BTreeSet::from([node(5)]),
		"the mark alone moved"
	);
	assert_eq!(router.pick(&room), Some(node(4)), "both marked: the lower Node ID");
	assert_eq!(closest(&router), vec![(node(4), Next::Via(2), true)]);

	// A route that starts brings the claims as they stand.
	router.recv(3, route(4, 3, 1)).unwrap();
	let claims = Msg::Claims {
		origin: node(4),
		changes: vec![(room.clone(), claim(run(0), 0))],
		floor: 1,
	};
	router.recv(3, claims).unwrap();
	router.drain();
	assert_eq!(router.changes().routes, BTreeSet::from([node(4)]), "an unmarked route");
	assert_eq!(router.pick(&room), Some(node(4)), "the unmarked claim is closest");
	assert_eq!(closest(&router), vec![(node(4), Next::Via(3), false)]);
}

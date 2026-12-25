use super::*;

fn id(raw: u64) -> Id {
	Id::new(raw).unwrap()
}

const ROOT: &str = "";

fn p(path: &str) -> Path {
	Path::new(path).expect("a path")
}

fn node(relay: u64) -> NodeName {
	NodeName::new(id(relay))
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

fn relay(me: u64) -> Relay {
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
fn route(origin: u64, via: u64, cost: Metric) -> Msg<u64, Run> {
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
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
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
		router.recv(via, route(origin, via as u64, cost)).unwrap();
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
		(origin.relay.get(), session)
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

/// A request naming a forwarding node that holds no covering claim here goes nowhere,
/// though a route to that node exists, and does not wait: no claim of it is shown, so
/// nothing will make its sender retry. Once the claim arrives it follows the route, but
/// never back to the neighbour that asked.
#[test]
fn a_request_for_an_unheard_claim_is_unroutable() {
	let mut router = Router::<usize, u64, Run>::new(node(1), debounce(HOP));
	open(&mut router, 2, Role::Routing(node(2)));
	router.recv(2, route(5, 2, 1)).unwrap();
	let broadcast = (p("live"), 7);
	assert_eq!(router.step(node(5), &broadcast, None), None);
	assert!(!router.awaits(node(5), &broadcast, None));

	let claims = Msg::Claims {
		origin: node(5),
		changes: vec![(broadcast.clone(), claim(run(1), 0))],
		floor: 1,
	};
	router.recv(2, claims).unwrap();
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
	assert!(!router.blocks(&under), "a claim of the tier is available");
	assert!(!router.blocks(&(p("other"), 7)), "no claim of the tier is known");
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
	assert!(router.blocks(&under), "the newer run blocks its tier");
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

/// Of a named node's equal copies outside the tier, a request follows one this node
/// knows available, whose lane it keeps, not one a lagging neighbour still holds after
/// this node learned it unavailable.
#[test]
fn a_named_request_outside_its_tier_follows_a_copy_known_available() {
	let mut router = Router::<usize, u64, Run>::new(node(1), debounce(HOP));
	for peer in [2, 3, 4] {
		open(&mut router, peer, Role::Routing(node(peer as u64)));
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
		open(&mut router, peer, Role::Routing(node(peer as u64)));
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

/// A live claim with `chain`.
fn chained(chain: Vec<u64>) -> Change<Run> {
	let Change::Live(claim) = claim(run(0), 0) else {
		unreachable!("a live claim");
	};
	Change::Live(Claim {
		chain: chain.into_iter().map(id).collect(),
		..claim
	})
}

/// What `peer` was told of each broadcast's chain.
fn chains(out: Vec<(usize, Msg<u64, Run>)>, peer: usize) -> BTreeMap<Broadcast<u64>, Vec<u64>> {
	(out.into_iter())
		.filter(|(to, _)| *to == peer)
		.flat_map(|(_, msg)| match msg {
			Msg::Announce { changes } => changes,
			_ => Vec::new(),
		})
		.filter_map(|(broadcast, change)| match change {
			Change::Live(claim) => Some((broadcast, claim.chain.into_iter().map(Id::get).collect())),
			_ => None,
		})
		.collect()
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
	let claims = |origin: u64, change: Change<Run>, floor: Rev| Msg::Claims {
		origin: node(origin),
		changes: vec![(broadcast.clone(), change)],
		floor,
	};
	let copy = |chain: Vec<u64>, epoch: u64, cost: Metric| {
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

	// A slow link collapsed two updates to a different broadcast.
	router
		.recv(
			4,
			Msg::Claims {
				origin: node(4),
				changes: vec![((p("other"), 7), copy(vec![9, 4], 1, 0))],
				floor: 5,
			},
		)
		.unwrap();
	assert!(!shown(&router), "an unrelated revision gap cannot revive the copy");

	// A newer epoch lets the copy go, so the ended epoch claimed again after it shows.
	router.recv(4, claims(4, copy(vec![9, 4], 2, 5), 6)).unwrap();
	router.recv(4, claims(4, copy(vec![9, 4], 1, 5), 7)).unwrap();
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
	let give = |chain: Vec<u64>, epoch: u64, cost: Metric| {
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
	let mut downstream = Router::<usize, u64, Run>::new(node(8), debounce(HOP));
	open(&mut router, 8, Role::Routing(node(8)));
	open(&mut downstream, 1, Role::Routing(node(1)));
	router.drain();
	let forward = |router: &mut Router<usize, u64, Run>, downstream: &mut Router<usize, u64, Run>| {
		for (peer, msg) in router.drain() {
			if peer == 8 {
				downstream.recv(1, msg).unwrap();
			}
		}
	};
	open(&mut router, 2, Role::Routing(node(2)));
	open(&mut router, 4, Role::Routing(node(4)));
	open(&mut router, 5, Role::Routing(node(5)));
	router.recv(2, route(2, 2, 1)).unwrap();
	router.recv(4, route(4, 4, 2)).unwrap();
	router.recv(5, route(4, 5, 3)).unwrap();
	let broadcast = (p("live"), 7);
	let claims = |origin: u64, change: Change<Run>, floor: Rev| Msg::Claims {
		origin: node(origin),
		changes: vec![(broadcast.clone(), change)],
		floor,
	};
	router.recv(2, claims(2, chained(vec![9, 2]), 1)).unwrap();
	router.recv(4, claims(4, chained(vec![9, 4]), 1)).unwrap();
	let shown = |router: &Router<usize, u64, Run>| router.shown().contains_key(&(7, p("live")));
	forward(&mut router, &mut downstream);
	assert!(shown(&downstream));
	router.recv(2, claims(2, Change::Ended, 2)).unwrap();
	forward(&mut router, &mut downstream);
	assert!(!shown(&downstream));
	assert!(!shown(&router), "node 4's copy is of the ended claim");

	// One skipped revision changes each claim once at most: an unchanged copy is still
	// the one held.
	router.recv(5, claims(4, chained(vec![9, 4]), 2)).unwrap();
	forward(&mut router, &mut downstream);
	assert!(!shown(&downstream));
	assert!(!shown(&router), "one revision cannot end and claim again");

	// Node 4 ended its copy at 3 and claimed it again at 4; the route through 6 brings 4
	// before the route through 4 brings 3.
	open(&mut router, 6, Role::Routing(node(6)));
	router.recv(6, route(4, 6, 4)).unwrap();
	router.recv(6, claims(4, chained(vec![9, 4]), 4)).unwrap();
	assert!(shown(&router), "node 4 may have claimed it again");
	forward(&mut router, &mut downstream);
	assert!(shown(&downstream), "the next relay also sees the reannouncement");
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
	let claims = |origin: u64, change: Change<Run>, floor: Rev| Msg::Claims {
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

/// Ending one filing of a claim leaves the claim where its claimant still files it, as one
/// origin's handles scoped to `live` and `live/hd` file one claim at both: what stands at
/// and below the deeper filing is a copy of a claim that has not ended. With no deeper
/// filing, each copy presented there is of the ended one and is held back.
#[test]
fn ending_one_filing_of_a_claim_leaves_a_deeper_one() {
	for filed in [true, false] {
		let mut router = Router::<usize, u64, Run>::new(node(1), debounce(HOP));
		open(&mut router, 2, Role::Routing(node(2)));
		open(&mut router, 4, Role::Routing(node(4)));
		router.recv(2, route(2, 2, 1)).unwrap();
		router.recv(4, route(4, 4, 2)).unwrap();
		// Announcer 9's claim of the root, filed or presented `above` segments below it.
		let live = |path: &str, chain: Vec<u64>, above: u64| {
			let Change::Live(claim) = chained(chain) else {
				unreachable!("a live claim");
			};
			let item = Run { epoch: 0, above };
			((p(path), 7), Change::Live(Claim { item, ..claim }))
		};
		let claims = |origin: u64, changes, floor: Rev| Msg::Claims {
			origin: node(origin),
			changes,
			floor,
		};
		let mut changes = vec![live("live", vec![9, 2], 1)];
		if filed {
			changes.push(live("live/hd", vec![9, 2], 2));
		}
		router.recv(2, claims(2, changes, 1)).unwrap();
		let copies = vec![live("live/hd", vec![9, 4], 2), live("live/hd/x", vec![9, 4], 3)];
		router.recv(4, claims(4, copies, 1)).unwrap();

		router
			.recv(2, claims(2, vec![((p("live"), 7), Change::Ended)], 2))
			.unwrap();
		let shown = router.shown();
		assert!(!shown.contains_key(&(7, p("live"))), "filed {filed}: the ended filing");
		for path in ["live/hd", "live/hd/x"] {
			assert_eq!(shown.contains_key(&(7, p(path))), filed, "filed {filed}: {path}");
		}
	}
}

/// A deeper filing spares only the copies at its own epoch: a copy of the ended epoch
/// there is held back, and the deeper filing's own later end holds back the copies it
/// spared. A deeper filing already held back as a copy of an earlier end spares nothing.
#[test]
fn a_deeper_filing_spares_only_copies_at_its_epoch() {
	let mut router = Router::<usize, u64, Run>::new(node(1), debounce(HOP));
	for peer in [2, 4, 5] {
		open(&mut router, peer as usize, Role::Routing(node(peer)));
		router.recv(peer as usize, route(peer, peer, 1)).unwrap();
	}
	let live = |path: &str, chain: Vec<u64>, epoch: u64, above: u64| {
		let Change::Live(claim) = chained(chain) else {
			unreachable!("a live claim");
		};
		(
			(p(path), 7),
			Change::Live(Claim {
				item: Run { epoch, above },
				..claim
			}),
		)
	};
	let claims = |origin: u64, changes, floor: Rev| Msg::Claims {
		origin: node(origin),
		changes,
		floor,
	};
	let ended = |path: &str| ((p(path), 7), Change::Ended);
	let shown = |router: &Router<usize, u64, Run>, path: &str| router.shown().contains_key(&(7, p(path)));

	// Node 2 files announcer 9's root claim at `live` at epoch 2 and at `live/hd` at epoch 1.
	let changes = vec![live("live", vec![9, 2], 2, 1), live("live/hd", vec![9, 2], 1, 2)];
	router.recv(2, claims(2, changes, 1)).unwrap();
	// Node 4 holds an epoch-2 copy at `live/hd/x` and an epoch-1 copy at `live/hd/y`.
	let changes = vec![live("live/hd/x", vec![9, 4], 2, 3), live("live/hd/y", vec![9, 4], 1, 3)];
	router.recv(4, claims(4, changes, 1)).unwrap();

	router.recv(2, claims(2, vec![ended("live")], 2)).unwrap();
	assert!(shown(&router, "live/hd"), "the deeper filing stands");
	assert!(!shown(&router, "live/hd/x"), "a copy of the ended epoch is held back");
	assert!(
		shown(&router, "live/hd/y"),
		"a copy at the deeper filing's epoch is spared"
	);

	router.recv(2, claims(2, vec![ended("live/hd")], 3)).unwrap();
	assert!(
		!shown(&router, "live/hd/y"),
		"the deeper filing's own end holds it back"
	);

	// Node 5 files the claim at `live` and `live/hd` at epoch 3, and node 4 at `live/hd`
	// alone. Node 4's end holds back node 5's filing at `live/hd` as a copy, which then
	// spares nothing when node 5 ends `live`: node 2's copy there, claimed between the
	// two ends, is held back.
	router
		.recv(4, claims(4, vec![live("live/hd", vec![9, 4], 3, 2)], 2))
		.unwrap();
	let changes = vec![live("live", vec![9, 5], 3, 1), live("live/hd", vec![9, 5], 3, 2)];
	router.recv(5, claims(5, changes, 1)).unwrap();
	router.recv(4, claims(4, vec![ended("live/hd")], 3)).unwrap();
	assert!(
		!shown(&router, "live/hd"),
		"node 5's filing there is a copy of node 4's"
	);
	router
		.recv(2, claims(2, vec![live("live/hd", vec![9, 2], 3, 2)], 4))
		.unwrap();
	assert!(shown(&router, "live/hd"), "node 2's copy came after the end");
	router.recv(5, claims(5, vec![ended("live")], 2)).unwrap();
	assert!(!shown(&router, "live/hd"), "node 5's held filing spares nothing");
}

/// A copy this node adopted as presented at a prefix it asked a neighbour for is no filing
/// of its own, so it spares nothing when the claim it was presented from ends; one filed
/// inside a prefix asked for stands for itself and does, even while a neighbour asked
/// for exactly its path, which may only present it, is the one this node takes it from.
#[test]
fn an_adopted_presentation_is_no_filing() {
	// What node 5 is asked for, and whether node 6 also gives the claim at `room/a/b`.
	for (asked, beneath, spared) in [
		("room/a/b", false, false),
		("room/a", false, true),
		("room/a/b", true, true),
	] {
		let case = format!("asked {asked}, given beneath {beneath}");
		let mut router = Router::<usize, u64, Run>::new(node(1), debounce(HOP));
		open(&mut router, 5, Role::Scoped(vec![p(asked)]));
		open(&mut router, 6, Role::Scoped(vec![p("room")]));
		let give = |path: &str, change: Change<Run>| Msg::Announce {
			changes: vec![((p(path), 7), change)],
		};
		let copy = |above: u64| {
			let Change::Live(claim) = chained(vec![9, 8]) else {
				unreachable!("a live claim");
			};
			Change::Live(Claim {
				item: Run { epoch: 0, above },
				..claim
			})
		};
		// Node 5 wins the tie, so it is the copy's source.
		router.recv(5, give("room/a/b", copy(3))).unwrap();
		router.recv(6, give("room", copy(1))).unwrap();
		if beneath {
			router.recv(6, give("room/a/b", copy(3))).unwrap();
		}
		let shown = |router: &Router<usize, u64, Run>| router.shown().contains_key(&(7, p("room/a/b")));
		assert!(shown(&router), "{case}");

		router.recv(6, give("room", Change::Ended)).unwrap();
		assert_eq!(shown(&router), spared, "{case}");
		router.recv(5, give("room/a/b", copy(3))).unwrap();
		assert_eq!(shown(&router), spared, "{case}: restated");
	}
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
		let live = |path: &str, chain: Vec<u64>, above: u64| {
			let Change::Live(claim) = chained(chain) else {
				unreachable!("a live claim");
			};
			let item = Run { epoch: 0, above };
			((p(path), 7), Change::Live(Claim { item, ..claim }))
		};
		let claims = |origin: u64, changes, floor: Rev| Msg::Claims {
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
	let live = |path: &str, identity: u64, chain: Vec<u64>, above: u64| {
		let Change::Live(claim) = chained(chain) else {
			unreachable!("a live claim");
		};
		let item = Run { epoch: 0, above };
		((p(path), identity), Change::Live(Claim { item, ..claim }))
	};
	let claims = |origin: u64, changes, floor: Rev| Msg::Claims {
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
		.map(|(path, len)| ((p(path), 7), chained((100..100 + len as u64 - 1).chain([2]).collect())))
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
	let longest: Vec<u64> = (100..100 + MAX_HOPS as u64 - 1).collect();
	let changes = vec![((p("taken"), 7), chained(longest.clone()))];
	router.recv(4, Msg::Announce { changes }).unwrap();
	let own = router.own().1;
	assert!(
		matches!(own.get(&(p("taken"), 7)), Some(claim) if claim.chain.iter().map(|id| id.get()).eq(longest.iter().copied())),
		"{own:?}"
	);

	let mut router = Router::<usize, u64, Run>::new(node(1), debounce(HOP));
	router.endpoint();
	open(&mut router, 2, Role::Routing(node(2)));
	open(&mut router, 3, Role::Scoped(vec![p(ROOT)]));
	router.recv(2, route(2, 2, 1)).unwrap();
	let long: Vec<u64> = (100..100 + MAX_HOPS as u64 - 2).chain([2]).collect();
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
				add: vec![p("live"), p("lively")],
			},
		)
		.unwrap();
	router.recv(2, Msg::Edited).unwrap();
	let announce = Msg::Announce {
		changes: vec![(room.clone(), live(0))],
	};
	router.recv(2, announce.clone()).unwrap();
	let sibling = (p("lively"), 7);
	let exact = (p("live"), 8);
	router
		.recv(
			2,
			Msg::Announce {
				changes: vec![
					(sibling.clone(), live(0)),
					(exact.clone(), live(0)),
					((room.0.clone(), 9), live(0)),
				],
			},
		)
		.unwrap();
	router.recv(2, Msg::Synced(p("live"))).unwrap();
	assert_eq!(router.is_synced(2, &p("live")), Some(true));
	assert!(router.peers[&2].given(&room).is_some());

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
	assert!(router.peers[&2].given(&room).is_none(), "the peer dropped it too");
	assert_eq!(router.peers[&2].broadcasts().collect::<Vec<_>>(), [sibling]);
	router.recv(2, announce).unwrap();
	router.recv(2, Msg::Synced(p("live"))).unwrap();
	assert_eq!(router.is_synced(2, &p("live")), Some(true));
	assert!(router.peers[&2].given(&room).is_some());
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
		let chain = (10..).take(hops).map(id).collect();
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
			relay: id(1),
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
struct Mesh(BTreeMap<u64, Relay>);

/// Deliver what each of `relays` sends until none sends more. A key below 10 is an
/// endpoint's or scoped neighbour's, which hears nothing.
fn settle<A: Item>(relays: &mut BTreeMap<u64, Router<usize, u64, A>>) {
	loop {
		let mut sent = Vec::new();
		for (&id, router) in relays.iter_mut() {
			for (key, msg) in router.drain() {
				sent.push((key / 10, 10 * id as usize + key % 10, msg));
			}
		}
		let mut delivered = false;
		for (to, from, msg) in sent {
			if let Some(router) = relays.get_mut(&(to as u64)) {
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
	fn new(relays: &[u64]) -> Self {
		Self(relays.iter().map(|&id| (id, relay(id))).collect())
	}

	fn link(&mut self, a: u64, b: u64, link: usize) {
		for (x, y) in [(a, b), (b, a)] {
			let (key, router) = (10 * y as usize + link, self.0.get_mut(&x).unwrap());
			router.connect(key, port(Role::Routing(node(y)))).unwrap();
		}
		self.settle();
	}

	fn close(&mut self, a: u64, b: u64, link: usize) {
		for (x, y) in [(a, b), (b, a)] {
			self.0.get_mut(&x).unwrap().disconnect(10 * y as usize + link);
		}
		self.settle();
	}

	/// An endpoint at `relay` claims `live`, so the relay offers a route to itself.
	fn claim(&mut self, relay: u64) {
		let router = self.0.get_mut(&relay).unwrap();
		open(router, 0, Role::Endpoint);
		let changes = vec![((p("live"), 7), live(0))];
		router.recv(0, Msg::Announce { changes }).unwrap();
		self.settle();
	}

	fn settle(&mut self) {
		settle(&mut self.0);
	}

	/// `from` sends `to` GOAWAY on one of their sessions.
	fn goaway(&mut self, from: u64, to: u64, link: usize) {
		self.0.get_mut(&to).unwrap().goaway(10 * from as usize + link);
		self.settle();
	}

	fn routes(&self, at: u64, to: u64) -> bool {
		self.0[&at].best(node(to)).is_some()
	}

	/// The relay `at` sends to for `to`, and whether that route ranks as draining.
	fn next(&self, at: u64, to: u64) -> (u64, bool) {
		let (via, offer) = self.0[&at].best(node(to)).expect("a route");
		(via as u64 / 10, offer.draining)
	}
}

/// A relay whose lease asks it to reconnect sends GOAWAY on a session it then replaces:
/// only what crosses the old session drains, and the replacement clears it mesh-wide.
#[test]
fn a_reconnect_clears_the_drain() {
	let mut mesh = Mesh::new(&[1, 2, 3]);
	mesh.link(1, 2, 1);
	mesh.link(1, 3, 1);
	mesh.claim(2);
	mesh.goaway(2, 1, 1);
	assert_eq!(mesh.next(1, 2), (2, true));
	assert_eq!(mesh.next(3, 2), (1, true), "the drain travels with the route");
	mesh.link(1, 2, 2);
	assert_eq!(mesh.next(1, 2), (2, false), "the replacement is healthy");
	assert_eq!(mesh.next(3, 2), (1, false));
	mesh.close(1, 2, 1);
	assert_eq!(mesh.next(1, 2), (2, false));
	assert_eq!(mesh.next(3, 2), (1, false));
}

/// A relay shutting down sends GOAWAY on every session, parallel ones included. Every route
/// through it then drains, so relays past its neighbours go around it, and only then.
#[test]
fn a_shutdown_is_routed_around() {
	// 3 reaches 4 through 1 and 2, or by the longer way through 5, 6, and 7.
	let mut mesh = Mesh::new(&[1, 2, 3, 4, 5, 6, 7]);
	mesh.link(1, 2, 1);
	mesh.link(1, 2, 2);
	for (a, b) in [(2, 4), (1, 3), (3, 5), (5, 6), (6, 7), (7, 4)] {
		mesh.link(a, b, 1);
	}
	mesh.claim(4);
	assert_eq!(mesh.next(3, 4), (1, false));
	mesh.goaway(2, 1, 1);
	assert_eq!(mesh.next(3, 4), (1, false), "a parallel session still serves");
	mesh.goaway(2, 1, 2);
	assert_eq!(mesh.next(3, 4), (5, false));
	mesh.goaway(2, 4, 1);
	assert_eq!(mesh.next(3, 4), (5, false));
	assert_eq!(mesh.next(1, 4), (3, false), "its neighbour goes around it too");
}

/// An older relay still names a neighbour that sent GOAWAY, even one only replacing a
/// session. A named node changes no route and is told to nobody, while the older relay's own
/// route still says it drains.
#[test]
fn an_older_relays_drain_is_ignored() {
	let mut mesh = Mesh::new(&[2, 3, 4]);
	mesh.link(2, 3, 1);
	mesh.link(3, 4, 1);
	mesh.claim(2);
	// Relay 1, older, reaches 2 as well.
	let router = mesh.0.get_mut(&3).unwrap();
	open(router, 10, Role::Routing(node(1)));
	router.recv(10, unit_route(2, 1, false)).unwrap();
	mesh.settle();
	let router = mesh.0.get_mut(&3).unwrap();
	router.recv(10, Msg::Drain { node: node(2) }).unwrap();
	assert_eq!(router.drain(), [], "nothing to tell anyone");
	let draining = |router: &Relay| -> Vec<_> {
		(router.usable(node(2)).into_iter())
			.map(|best| (best.via, best.offer.draining))
			.collect()
	};
	assert_eq!(draining(router), [(10, false), (21, false)]);
	router.recv(10, unit_route(2, 1, true)).unwrap();
	assert_eq!(draining(router), [(10, true), (21, false)]);
	// It names only a node on a live route it offered.
	assert_eq!(router.recv(10, Msg::Drain { node: node(9) }), Err(Error::Unrouted));
}

/// [`route`], as [`Relay`] takes it.
fn unit_route(origin: u64, via: u64, draining: bool) -> Msg<u64, u64> {
	let Msg::Route { origin, offer } = route(origin, via, 1) else {
		unreachable!()
	};
	let offer = offer.map(|offer| Offer { draining, ..offer });
	Msg::Route { origin, offer }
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

/// A relay that finishes what it says while its session stays open loses its routes mesh-wide,
/// and is still told the others', new ones included, until the session closes.
#[test]
fn a_finished_neighbour_is_still_answered() {
	// 1 finishes toward 2, which 3 reaches 1 through.
	let mut mesh = Mesh::new(&[1, 2, 3]);
	mesh.link(1, 2, 1);
	mesh.link(2, 3, 1);
	mesh.claim(1);
	mesh.claim(3);
	assert!(mesh.routes(3, 1) && mesh.routes(1, 3));

	mesh.0.get_mut(&2).unwrap().retract(11);
	mesh.settle();
	assert!(!mesh.routes(2, 1) && !mesh.routes(3, 1), "what it said goes");
	assert!(mesh.routes(1, 3), "what it was told stays");
	let router = mesh.0.get_mut(&2).unwrap();
	assert_eq!(router.recv(11, unit_route(1, 1, false)), Err(Error::Unasked));
	assert_eq!(router.recv(11, Msg::Edited), Err(Error::Unasked));

	mesh.claim(2);
	assert!(mesh.routes(1, 2), "a later route still reaches it");
	mesh.close(2, 3, 1);
	assert!(!mesh.routes(1, 3), "and so does a later end");
	mesh.close(1, 2, 1);
	assert!(!mesh.routes(1, 2));
	mesh.link(1, 2, 2);
	assert!(mesh.routes(1, 2) && mesh.routes(2, 1), "a new session starts afresh");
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

/// A scoped upstream is shown the closest claim it may be told: when the closest
/// claimant's claim reached this node over a marked link, the next claimant's unmarked
/// one, rather than nothing, and a request from it follows that claim. Once the unmarked
/// claim goes, the upstream is told it went.
#[test]
fn an_upstream_is_shown_the_closest_unmarked_claim() {
	let mut router = Router::<usize, u64, Run>::new(node(1), debounce(HOP));
	let upstream = |role| Port {
		upstream: true,
		..port(role)
	};
	// Node 5, cheap, only over a marked link; node 4, dearer, over a plain one.
	router.connect(2, upstream(Role::Routing(node(2)))).unwrap();
	router.recv(2, Msg::Edited).unwrap();
	open(&mut router, 3, Role::Routing(node(3)));
	router.connect(6, upstream(Role::Scoped(vec![p(ROOT)]))).unwrap();
	router.recv(6, Msg::Edited).unwrap();
	let ask = Edit {
		remove: Vec::new(),
		add: vec![p(ROOT)],
	};
	router.edit(6, ask).unwrap();
	router.drain();

	let broadcast = (p("live"), 7);
	for (origin, via, cost) in [(5, 2, 1), (4, 3, 5)] {
		router.recv(via, route(origin, via as u64, cost)).unwrap();
		let claims = Msg::Claims {
			origin: node(origin),
			changes: vec![(broadcast.clone(), claim(run(1), 0))],
			floor: 1,
		};
		router.recv(via, claims).unwrap();
	}
	let told = |out: &[(usize, Msg<u64, Run>)]| {
		(out.iter())
			.filter(|(to, _)| *to == 6)
			.filter_map(|(_, msg)| match msg {
				Msg::Announce { changes } => Some(changes.clone()),
				_ => None,
			})
			.flatten()
			.collect::<Vec<_>>()
	};
	let out = router.drain();
	let shown = told(&out);
	assert!(
		matches!(shown.last(), Some((_, Change::Live(claim))) if !claim.marked && !claim.unavailable && claim.cost == 6),
		"the upstream is shown node 4's claim: {shown:?}"
	);
	assert_eq!(
		router.pick(&broadcast),
		Some(node(5)),
		"a plain request takes the closest"
	);
	assert_eq!(
		router.pick_for(&broadcast, Some(6)),
		Some(node(4)),
		"the upstream's, what it was shown"
	);
	assert!(router.admits(6, node(4), &broadcast));

	let ended = Msg::Claims {
		origin: node(4),
		changes: vec![(broadcast.clone(), Change::Ended)],
		floor: 2,
	};
	router.recv(3, ended).unwrap();
	let out = router.drain();
	let shown = told(&out);
	assert!(
		matches!(shown.last(), Some((_, Change::Ended | Change::Lost))),
		"the upstream is told it went: {shown:?}"
	);
	assert_eq!(router.pick_for(&broadcast, Some(6)), None);
}

/// A claim whose chain this node's stamp would carry to the longest path is told to no
/// one, so a neighbour is shown the next claimant's instead, and a request from it
/// follows that one; one relay short of it, the closer claim is still shown.
#[test]
fn a_claim_too_long_to_export_yields_to_the_next() {
	for (len, shown_cost) in [(MAX_HOPS - 1, 6), (MAX_HOPS - 2, 2)] {
		let mut router = Router::<usize, u64, Run>::new(node(1), debounce(HOP));
		open(&mut router, 2, Role::Routing(node(2)));
		open(&mut router, 3, Role::Routing(node(3)));
		router.connect(6, port(Role::Scoped(vec![p(ROOT)]))).unwrap();
		router.recv(6, Msg::Edited).unwrap();
		let ask = Edit {
			remove: Vec::new(),
			add: vec![p(ROOT)],
		};
		router.edit(6, ask).unwrap();
		router.drain();

		let broadcast = (p("live"), 7);
		// Node 5, cheap, with a chain of `len` relays; node 4, dearer, with none.
		for (origin, via, cost, chain) in [
			(5, 2, 1, (100..100 + len as u64).map(id).collect()),
			(4, 3, 5, Vec::new()),
		] {
			router.recv(via, route(origin, via as u64, cost)).unwrap();
			let Change::Live(claimed) = claim(run(1), 0) else {
				unreachable!()
			};
			let claims = Msg::Claims {
				origin: node(origin),
				changes: vec![(broadcast.clone(), Change::Live(Claim { chain, ..claimed }))],
				floor: 1,
			};
			router.recv(via, claims).unwrap();
		}
		let out = router.drain();
		let shown: Vec<_> = (out.iter())
			.filter(|(to, _)| *to == 6)
			.filter_map(|(_, msg)| match msg {
				Msg::Announce { changes } => Some(changes.clone()),
				_ => None,
			})
			.flatten()
			.collect();
		assert!(
			matches!(shown.last(), Some((_, Change::Live(claim))) if claim.cost == shown_cost),
			"len={len}: {shown:?}"
		);
		let picked = if shown_cost == 6 { node(4) } else { node(5) };
		assert_eq!(router.pick_for(&broadcast, Some(6)), Some(picked), "len={len}");
	}
}

/// Every claim lost at once, a scoped upstream waits out the debounce shown the claim it
/// may be told, unavailable, rather than told at once it went: the marked claim the
/// debounce prefers is skipped for it.
#[test]
fn an_upstream_waits_out_the_debounce_on_the_claim_it_was_shown() {
	let mut router = Router::<usize, u64, Run>::new(node(1), debounce(HOP));
	open(&mut router, 2, Role::Routing(node(2)));
	router
		.connect(
			6,
			Port {
				upstream: true,
				..port(Role::Scoped(vec![p(ROOT)]))
			},
		)
		.unwrap();
	router.recv(6, Msg::Edited).unwrap();
	let ask = Edit {
		remove: Vec::new(),
		add: vec![p(ROOT)],
	};
	router.edit(6, ask).unwrap();

	let broadcast = (p("live"), 7);
	// Node 4's claim, cheap, crossed a marked link on its way; node 5's, dearer, did not.
	for (origin, cost, marked) in [(4, 1, true), (5, 5, false)] {
		router.recv(2, route(origin, 2, cost)).unwrap();
		let Change::Live(claimed) = claim(run(1), 0) else {
			unreachable!()
		};
		let claims = Msg::Claims {
			origin: node(origin),
			changes: vec![(broadcast.clone(), Change::Live(Claim { marked, ..claimed }))],
			floor: 1,
		};
		router.recv(2, claims).unwrap();
	}
	let told = |out: &[(usize, Msg<u64, Run>)]| {
		(out.iter())
			.filter(|(to, _)| *to == 6)
			.filter_map(|(_, msg)| match msg {
				Msg::Announce { changes } => Some(changes.clone()),
				_ => None,
			})
			.flatten()
			.collect::<Vec<_>>()
	};
	let shown = told(&router.drain());
	assert!(
		matches!(shown.last(), Some((_, Change::Live(claim))) if !claim.marked && !claim.unavailable),
		"{shown:?}"
	);

	router.disconnect(2);
	let shown = told(&router.drain());
	assert!(
		matches!(shown.last(), Some((_, Change::Live(claim))) if !claim.marked && claim.unavailable),
		"shown node 5's claim unavailable: {shown:?}"
	);
}

/// What `out` says to `peer`, one line a message or claim change: a marker, or a claim's path,
/// Identity, and whether it is live, at how many segments above, or gone.
fn said(out: &[(usize, Msg<u64, Run>)], peer: usize) -> Vec<String> {
	let mut said = Vec::new();
	for (_, msg) in out.iter().filter(|(to, _)| *to == peer) {
		match msg {
			Msg::Edited => said.push("Edited".to_string()),
			Msg::Synced(prefix) => said.push(format!("Synced {prefix}")),
			Msg::Announce { changes } => said.extend(changes.iter().map(|((path, id), change)| match change {
				Change::Live(claim) => format!("{path} {id} live^{}", claim.item.above),
				Change::Ended => format!("{path} {id} ended"),
				Change::Lost => format!("{path} {id} lost"),
			})),
			msg => said.push(format!("{msg:?}")),
		}
	}
	said
}

fn reshape(router: &mut Router<usize, u64, Run>, peer: usize, remove: &[&str], add: &[&str]) -> Vec<String> {
	let edit = Edit {
		remove: remove.iter().map(|path| p(path)).collect(),
		add: add.iter().map(|path| p(path)).collect(),
	};
	router.reshape(peer, edit).unwrap();
	said(&router.drain(), peer)
}

/// An endpoint giving claims at `a` (1), `a/live` (2), `a/live/x` (3), and `a/other` (4), and
/// another asking for `a`.
fn reshaping() -> Router<usize, u64, Run> {
	let mut router: Router<usize, u64, Run> = Router::new(node(1), debounce(HOP));
	open(&mut router, 2, Role::Endpoint);
	let changes = [("a", 1), ("a/live", 2), ("a/live/x", 3), ("a/other", 4)]
		.map(|(path, id)| ((p(path), id), claim(run(0), 0)))
		.to_vec();
	router.recv(2, Msg::Announce { changes }).unwrap();
	open(&mut router, 3, Role::Endpoint);
	let edit = Edit {
		remove: Vec::new(),
		add: vec![p("a")],
	};
	router.edit(3, edit).unwrap();
	router.drain();
	router
}

/// Reshaping what a neighbour asks for tells it only what reads otherwise, after a marker and
/// before each added prefix's SYNCED: narrowing `a` to `a/live` ends what lay beside `a/live`
/// and presents the claim of `a` at `a/live`, and widening back undoes just that. The claims
/// within `a/live`, which both read alike, are never told again, and the router's check
/// rebuilds what it was told from scratch after each.
#[test]
fn a_reshape_tells_only_what_reads_otherwise() {
	let mut router = reshaping();
	assert_eq!(
		reshape(&mut router, 3, &["a"], &["a/live"]),
		[
			"Edited",
			"a 1 lost",
			"a/other 4 lost",
			"a/live 1 live^1",
			"Synced a/live"
		]
	);
	assert_eq!(
		reshape(&mut router, 3, &["a/live"], &["a"]),
		["Edited", "a/live 1 lost", "a 1 live^0", "a/other 4 live^0", "Synced a"]
	);
	// Asking for the same prefix again in place reads it alike: only the marker and its SYNCED.
	assert_eq!(reshape(&mut router, 3, &["a"], &["a"]), ["Edited", "Synced a"]);
	// Moving beside it ends all of it, even what lay below the new prefix's sibling.
	assert_eq!(
		reshape(&mut router, 3, &["a"], &["b"]),
		[
			"Edited",
			"a 1 lost",
			"a/live 2 lost",
			"a/live/x 3 lost",
			"a/other 4 lost",
			"Synced b"
		]
	);
	assert_eq!(router.kept().told, 0);
	// A routing neighbour asks for the whole tree or nothing, and an edit is checked as one.
	open(&mut router, 4, Role::Routing(node(4)));
	let edit = Edit {
		remove: Vec::new(),
		add: vec![p("a")],
	};
	assert_eq!(router.reshape(4, edit), Err(Error::Partial));
	let edit = Edit {
		remove: vec![p("a")],
		add: Vec::new(),
	};
	assert_eq!(router.reshape(3, edit), Err(Error::UnknownPrefix));
}

/// Reshaping costs what moves, however many claims both sides keep showing: narrowing and
/// widening a read over ten claims does the same work as over a thousand.
#[test]
fn a_reshape_costs_what_moves_not_what_stays() {
	let work = |kept: u64| {
		let mut router = reshaping();
		let changes = (0..kept).map(|n| ((p(&format!("a/live/x/{n}")), 10 + n), claim(run(0), 0)));
		let changes = changes.collect();
		router.recv(2, Msg::Announce { changes }).unwrap();
		router.drain();
		let before = router.work_done();
		reshape(&mut router, 3, &["a"], &["a/live"]);
		reshape(&mut router, 3, &["a/live"], &["a"]);
		router.work_done() - before
	};
	assert_eq!(work(10), work(1_000));
}

mod anycast;
mod copies;
mod exports;
mod limits;

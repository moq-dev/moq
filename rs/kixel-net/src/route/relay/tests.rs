use super::super::Kind;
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
		min_rtt: None,
		cost: 1,
		priority: 0,
		upstream: false,
		local: false,
		view_local: false,
		reach: true,
		role,
	}
}

type Relay = Router<usize, u64, u64>;

fn relay(me: u64) -> Relay {
	Router::new(node(me), debounce(HOP))
}

type Runs = Router<usize, u64, Run>;

/// Node 1, whose claims carry a [`Run`].
fn runs() -> Runs {
	Router::new(node(1), debounce(HOP))
}

/// Node 1 beside each of `peers`, forwarding nodes a later one of which costs more to reach.
fn claimants(peers: &[u64]) -> Runs {
	let mut router = runs();
	for (at, &peer) in peers.iter().enumerate() {
		open(&mut router, peer as usize, Role::Routing(node(peer)));
		router.recv(peer as usize, route(peer, peer, 1 + at as u64)).unwrap();
	}
	router
}

fn paths(paths: &[&str]) -> Vec<Path> {
	paths.iter().map(|path| p(path)).collect()
}

fn swap(remove: &[&str], add: &[&str]) -> Edit {
	Edit {
		remove: paths(remove),
		add: paths(add),
	}
}

fn asks(add: &[&str]) -> Edit {
	swap(&[], add)
}

fn hop(node: NodeName, session: u64) -> Hop {
	Hop { node, session }
}

/// A route to `origin` along `path`.
fn along<A>(origin: NodeName, path: Vec<Hop>, cost: Metric, marked: bool) -> Msg<u64, A> {
	let offer = Offer {
		min_rtt: None,
		path: path.into(),
		draining: false,
		priority: i8::MAX,
		cost,
		marked,
	};
	Msg::Route {
		origin,
		offer: Some(offer),
	}
}

/// `change` to identity 7 at `path`.
fn at<A>(path: &str, change: Change<A>) -> (Broadcast<u64>, Change<A>) {
	((p(path), 7), change)
}

fn claims<A>(origin: u64, changes: Vec<(Broadcast<u64>, Change<A>)>, floor: Rev) -> Msg<u64, A> {
	claims_from(node(origin), changes, floor)
}

fn claims_from<A>(origin: NodeName, changes: Vec<(Broadcast<u64>, Change<A>)>, floor: Rev) -> Msg<u64, A> {
	Msg::Claims { origin, changes, floor }
}

fn announce<A>(changes: Vec<(Broadcast<u64>, Change<A>)>) -> Msg<u64, A> {
	Msg::Announce { changes }
}

fn with<A>(change: Change<A>, edit: impl FnOnce(&mut Claim<A>)) -> Change<A> {
	let Change::Live(mut claim) = change else {
		unreachable!("a live claim");
	};
	edit(&mut claim);
	Change::Live(claim)
}

fn unavailable<A>(change: Change<A>) -> Change<A> {
	with(change, |claim| claim.unavailable = true)
}

/// Every claim change `out` tells `peer`, in order.
fn told<A: Clone>(out: &[(usize, Msg<u64, A>)], peer: usize) -> Vec<(Broadcast<u64>, Change<A>)> {
	(out.iter())
		.filter_map(|(to, msg)| match msg {
			Msg::Announce { changes } if *to == peer => Some(changes.clone()),
			_ => None,
		})
		.flatten()
		.collect()
}

/// Whether readers here are shown identity 7 at `path`.
fn shows(router: &Runs, path: &str) -> bool {
	router.shown().contains_key(&(7, p(path)))
}

fn kinds<A: Item>(router: &mut Router<usize, u64, A>) -> Vec<Kind> {
	router.events().into_iter().map(|event| event.kind).collect()
}

/// A marked link to a neighbour in `role`.
fn upstream(role: Role) -> Port {
	Port {
		upstream: true,
		..port(role)
	}
}

/// Connect `peer`, which answers what this node asks it for.
fn connect<A: Item>(router: &mut Router<usize, u64, A>, peer: usize, port: Port) {
	router.connect(peer, port).unwrap();
	router.recv(peer, Msg::Edited).unwrap();
}

fn alive<A>(item: A, cost: Metric) -> Change<A> {
	Change::Live(Claim {
		min_rtt: None,
		hops: None,
		item,
		cost,
		priority: i8::MAX,
		draining: false,
		unavailable: false,
		chain: Vec::new(),
		marked: false,
	})
}

/// Connect `peer` and exchange asks, as the session's first messages do.
fn open<A: Item>(router: &mut Router<usize, u64, A>, peer: usize, role: Role) {
	let whole = matches!(role, Role::Routing(_));
	connect(router, peer, port(role));
	if whole {
		router.edit(peer, asks(&[ROOT])).unwrap();
	}
}

fn live(cost: Metric) -> Change<u64> {
	alive(0, cost)
}

/// A route from routing neighbour `via`, as `node(via)`, to forwarding node `origin`.
fn route(origin: u64, via: u64, cost: Metric) -> Msg<u64, Run> {
	let path = vec![hop(node(origin), 0), hop(node(via), 1)];
	along(node(origin), path, cost, false)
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
	alive(item, cost)
}

/// A claim made at `epoch`, `above` segments up, that came through `chain`.
fn filed(chain: &[u64], epoch: u64, above: u64) -> Change<Run> {
	with(chained(chain.to_vec()), |claim| claim.item = Run { epoch, above })
}

/// One claim of `src`, filed there and at `src/a`.
fn twice_filed() -> Vec<(Broadcast<u64>, Change<Run>)> {
	vec![at("src", filed(&[], 1, 0)), at("src/a", filed(&[], 1, 1))]
}

/// Each claimant's best route is the way this node sends on, whichever claimant a reader
/// here follows: `exported` marks one way per claimant, `closest` one per broadcast.
#[test]
fn each_claimant_exports_its_best_way() {
	let mut router = runs();
	open(&mut router, 2, Role::Routing(node(2)));
	open(&mut router, 3, Role::Routing(node(3)));
	// Node 5 is cheaper through 2 than through 3; node 4, only through 3, costs more still.
	for (origin, via, cost) in [(5, 2, 1), (5, 3, 2), (4, 3, 3)] {
		router.recv(via, route(origin, via as u64, cost)).unwrap();
		let changes = vec![at("live", claim(run(1), 0))];
		router.recv(via, claims(origin, changes, 1)).unwrap();
	}
	let mut ways: Vec<_> = (router.ways(&(p("live"), 7)).into_iter())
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
	let mut router = runs();
	open(&mut router, 2, Role::Routing(node(2)));
	router.recv(2, route(5, 2, 1)).unwrap();
	let broadcast = (p("live"), 7);
	assert_eq!(router.step(node(5), &broadcast, None), None);
	assert!(!router.awaits(node(5), &broadcast, None));

	router
		.recv(2, claims(5, vec![at("live", claim(run(1), 0))], 1))
		.unwrap();
	assert_eq!(router.step(node(5), &broadcast, None), Some(Next::Via(2)));
	assert_eq!(router.step(node(5), &broadcast, Some(2)), None);
}

/// A neighbour whose copy holds the claim only unavailable refuses a request for it too,
/// though this node knows it available from another. Its copy catching up makes it a way.
#[test]
fn a_request_skips_a_neighbour_that_holds_the_claim_unavailable() {
	let mut router = runs();
	let broadcast = (p("live"), 7);
	let told = |change, floor| claims(5, vec![at("live", change)], floor);
	for (peer, cost) in [(2, 1), (3, 2)] {
		open(&mut router, peer, Role::Routing(node(peer as u64)));
		router.recv(peer, route(5, peer as u64, cost)).unwrap();
	}
	router.recv(2, told(unavailable(claim(run(1), 0)), 1)).unwrap();
	router.recv(3, told(claim(run(1), 0), 2)).unwrap();
	let ways = |router: &Runs| {
		(router.ways(&broadcast).into_iter())
			.map(|way| (way.next, way.closest))
			.collect::<Vec<_>>()
	};
	assert_eq!(ways(&router), [(Next::Via(3), true)]);
	assert_eq!(router.step(node(5), &broadcast, None), Some(Next::Via(3)));
	router.recv(2, told(claim(run(1), 0), 3)).unwrap();
	assert_eq!(ways(&router), [(Next::Via(2), true), (Next::Via(3), false)]);
	assert_eq!(router.step(node(5), &broadcast, None), Some(Next::Via(2)));
}

/// The claims of one prefix rank as one tier wherever each is filed: a request under a
/// copy filed deeper, Above its own prefix, takes the tier's best claim a route reaches,
/// and the broader filing's once the copy's route goes, and a neighbour asking at the
/// copy's path is told the claim a request there takes.
#[test]
fn a_claim_prefix_ranks_as_one_tier_wherever_filed() {
	let mut router = runs();
	open(&mut router, 2, Role::Endpoint);
	open(&mut router, 4, Role::Routing(node(4)));
	let presented = |epoch| Run { epoch, above: 1 };
	router.recv(2, announce(vec![at("src", claim(run(1), 5))])).unwrap();
	router.recv(4, route(5, 4, 1)).unwrap();
	let copy = vec![at("src/a", claim(presented(1), 0))];
	router.recv(4, claims(5, copy, 1)).unwrap();
	open(&mut router, 3, Role::Endpoint);
	router.drain();
	router.edit(3, asks(&["src/a"])).unwrap();
	let shown = |out: &[(usize, Msg<u64, Run>)]| match told(out, 3).last() {
		Some((_, Change::Live(claim))) => (claim.item, claim.unavailable, claim.cost),
		other => panic!("{other:?}"),
	};
	assert_eq!(shown(&router.drain()), (presented(1), false, 2), "the copy, cheaper");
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
		shown(&router.drain()),
		(presented(1), false, 6),
		"the endpoint's claim, lowered"
	);
	// A newer run of the tier filed deeper supersedes it, reachable or not.
	let newer = vec![at("src/a", claim(presented(2), 0))];
	router.recv(4, claims(5, newer, 2)).unwrap();
	assert_eq!(router.pick(&under), None);
	assert!(router.blocks(&under), "the newer run blocks its tier");
	assert_eq!(router.step(me, &under, None), None, "named, its older run never serves");
	assert_eq!(shown(&router.drain()), (presented(2), true, 0));
	// A claim exactly at a narrower path shadows the whole tier, unreachable or not.
	let narrow = vec![at("src/a/b", claim(run(1), 0))];
	router.recv(4, claims(5, narrow, 3)).unwrap();
	assert_eq!(router.pick(&(p("src/a"), 7)), None);
	assert_eq!(router.step(me, &under, None), None);
}

/// A request naming a node whose claims a more specific claim shadows here, as an asker
/// that is not told that claim does, follows the filing of the node's claim that a way
/// serves, not a deeper one the exact claim outranks there.
#[test]
fn a_named_request_outside_its_tier_follows_a_filing_with_a_way() {
	let mut router = runs();
	open(&mut router, 3, Role::Routing(node(3)));
	open(&mut router, 4, Role::Routing(node(4)));
	router.recv(3, route(6, 3, 1)).unwrap();
	router.recv(4, route(5, 4, 1)).unwrap();
	router
		.recv(3, claims(6, vec![at("src/a", filed(&[], 1, 0))], 1))
		.unwrap();
	router.recv(4, claims(5, twice_filed(), 1)).unwrap();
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
	let mut router = runs();
	for (peer, origin, cost) in [(2, 6, 1), (3, 5, 1), (4, 5, 2)] {
		open(&mut router, peer, Role::Routing(node(peer as u64)));
		router.recv(peer, route(origin, peer as u64, cost)).unwrap();
	}
	let under = (p("src/a/b"), 7);
	router
		.recv(2, claims(6, vec![at("src/a/b", filed(&[], 1, 0))], 1))
		.unwrap();
	router.recv(3, claims(5, twice_filed(), 1)).unwrap();
	router.recv(4, claims(5, twice_filed(), 1)).unwrap();
	let revised = vec![at("src/a", unavailable(filed(&[], 1, 1)))];
	router.recv(3, claims(5, revised, 2)).unwrap();
	assert_eq!(router.pick(&under), Some(node(6)));
	assert_eq!(router.filed(node(5), &under, None), Some(p("src")));
	assert_eq!(router.step(node(5), &under, None), Some(Next::Via(3)));
	let ways: Vec<_> = router.ways(&(p("src"), 7)).into_iter().map(|way| way.next).collect();
	assert_eq!(ways, [Next::Via(3), Next::Via(4)]);
}

/// Of a named node's copies outside the tier that rank alike, a request follows the
/// deepest.
#[test]
fn a_named_request_outside_its_tier_follows_the_deepest_of_equal_copies() {
	let mut router = runs();
	for (peer, origin) in [(2, 6), (3, 5)] {
		open(&mut router, peer, Role::Routing(node(peer as u64)));
		router.recv(peer, route(origin, peer as u64, 1)).unwrap();
	}
	let under = (p("src/a/b"), 7);
	router
		.recv(2, claims(6, vec![at("src/a/b", filed(&[], 1, 0))], 1))
		.unwrap();
	router.recv(3, claims(5, twice_filed(), 1)).unwrap();
	assert_eq!(router.pick(&under), Some(node(6)));
	assert_eq!(router.filed(node(5), &under, None), Some(p("src/a")));
}

/// A live claim with `chain`.
fn chained(chain: Vec<u64>) -> Change<Run> {
	with(claim(run(0), 0), |claim| {
		claim.chain = chain.into_iter().map(id).collect()
	})
}

/// A claimant that restates its copy of an ended claim, the same announcer at the same
/// epoch, still holds that copy: only another announcer's claim or a newer epoch lets
/// it go.
#[test]
fn a_holder_restating_its_copy_still_holds_it() {
	let mut router = claimants(&[2, 4]);
	let tell = |router: &mut Runs, origin: u64, change, floor| {
		router
			.recv(origin as usize, claims(origin, vec![at("live", change)], floor))
			.unwrap();
	};
	let copy = |epoch, cost| with(filed(&[9, 4], epoch, 0), |claim| claim.cost = cost);
	tell(&mut router, 2, filed(&[9, 2], 1, 0), 1);
	tell(&mut router, 4, copy(1, 0), 1);
	tell(&mut router, 2, Change::Ended, 2);
	assert!(!shows(&router, "live"), "node 4's copy is of the ended claim");

	tell(&mut router, 4, copy(1, 5), 2);
	assert!(!shows(&router, "live"), "a restated copy is still the copy");
	tell(&mut router, 4, copy(0, 5), 3);
	assert!(!shows(&router, "live"), "an older epoch is a copy too");

	// A slow link collapsed two updates to a different broadcast.
	router.recv(4, claims(4, vec![at("other", copy(1, 0))], 5)).unwrap();
	assert!(
		!shows(&router, "live"),
		"an unrelated revision gap cannot revive the copy"
	);

	// A newer epoch lets the copy go, so the ended epoch claimed again after it shows.
	tell(&mut router, 4, copy(2, 5), 6);
	tell(&mut router, 4, copy(1, 5), 7);
	assert!(shows(&router, "live"), "node 4 let go of its copy");
}

/// The same for a copy a scoped neighbour gives: restated, it is still held back, and
/// another announcer's claim or a newer epoch lets it go.
#[test]
fn a_neighbour_restating_its_copy_still_holds_it() {
	let mut router = claimants(&[2]);
	open(&mut router, 5, Role::Scoped(vec![p(ROOT)]));
	let tell = |router: &mut Runs, change, floor| {
		router.recv(2, claims(2, vec![at("live", change)], floor)).unwrap();
	};
	let give = |router: &mut Runs, announcer, epoch, cost| {
		let change = with(filed(&[announcer, 8], epoch, 0), |claim| claim.cost = cost);
		router.recv(5, announce(vec![at("live", change)])).unwrap();
	};
	tell(&mut router, filed(&[9, 2], 0, 0), 1);
	give(&mut router, 9, 0, 0);
	tell(&mut router, Change::Ended, 2);
	assert!(!shows(&router, "live"), "the given copy is of the ended claim");

	give(&mut router, 9, 0, 5);
	assert!(!shows(&router, "live"), "a restated copy is still the copy");

	// Another announcer's claim lets the copy go.
	give(&mut router, 10, 0, 5);
	give(&mut router, 9, 0, 5);
	assert!(shows(&router, "live"), "the neighbour let go of its copy");

	// So does a newer epoch.
	tell(&mut router, filed(&[9, 2], 0, 0), 3);
	tell(&mut router, Change::Ended, 4);
	assert!(!shows(&router, "live"), "the neighbour holds a copy again");
	give(&mut router, 9, 1, 5);
	give(&mut router, 9, 0, 5);
	assert!(shows(&router, "live"), "the neighbour let go of its copy");
}

/// A claimant's copy that a newer route's first claims overtake holds no copy any more:
/// the revisions it skipped can hide an end and the same claim announced again, which
/// the claims alone cannot tell from no change at all.
#[test]
fn a_holder_overtaken_by_a_newer_route_claims_again() {
	let mut router = runs();
	let mut downstream = Runs::new(node(8), debounce(HOP));
	open(&mut router, 8, Role::Routing(node(8)));
	open(&mut downstream, 1, Role::Routing(node(1)));
	router.drain();
	for (peer, origin) in [(2, 2), (4, 4), (5, 4)] {
		open(&mut router, peer, Role::Routing(node(peer as u64)));
		router.recv(peer, route(origin, peer as u64, peer as u64 - 1)).unwrap();
	}
	// Whether this node shows the claim after `peer` tells it, and whether the next relay does.
	let mut tell = |router: &mut Runs, peer, origin, change, floor| {
		router
			.recv(peer, claims(origin, vec![at("live", change)], floor))
			.unwrap();
		for (peer, msg) in router.drain() {
			if peer == 8 {
				downstream.recv(1, msg).unwrap();
			}
		}
		(shows(router, "live"), shows(&downstream, "live"))
	};
	tell(&mut router, 2, 2, filed(&[9, 2], 0, 0), 1);
	let shown = tell(&mut router, 4, 4, filed(&[9, 4], 0, 0), 1);
	assert_eq!(shown, (true, true));
	let shown = tell(&mut router, 2, 2, Change::Ended, 2);
	assert_eq!(shown, (false, false), "node 4's copy is of the ended claim");

	// One skipped revision changes each claim once at most: an unchanged copy is still
	// the one held.
	let shown = tell(&mut router, 5, 4, filed(&[9, 4], 0, 0), 2);
	assert_eq!(shown, (false, false), "one revision cannot end and claim again");

	// Node 4 ended its copy at 3 and claimed it again at 4; the route through 6 brings 4
	// before the route through 4 brings 3.
	open(&mut router, 6, Role::Routing(node(6)));
	router.recv(6, route(4, 6, 4)).unwrap();
	let shown = tell(&mut router, 6, 4, filed(&[9, 4], 0, 0), 4);
	assert_eq!(shown, (true, true), "node 4 may have claimed it again");
}

/// Ending an announcer's exact claim leaves its broader claim presented at the same
/// path: that one is no copy of what ended.
#[test]
fn ending_an_exact_claim_leaves_a_broader_one() {
	let mut router = claimants(&[2, 4]);
	router
		.recv(2, claims(2, vec![at("live", filed(&[9, 2], 0, 0))], 1))
		.unwrap();
	router
		.recv(4, claims(4, vec![at("live", filed(&[9, 4], 0, 1))], 1))
		.unwrap();
	router.recv(2, claims(2, vec![at("live", Change::Ended)], 2)).unwrap();
	let shown = router.shown().get(&(7, p("live"))).expect("the broader claim shows");
	assert_eq!(shown.item.above, 1);
}

/// Ending one filing of a claim leaves the claim where its claimant still files it, as one
/// origin's handles scoped to `live` and `live/hd` file one claim at both: what stands at
/// and below the deeper filing is a copy of a claim that has not ended. With no deeper
/// filing, each copy presented there is of the ended one and is held back.
#[test]
fn ending_one_filing_of_a_claim_leaves_a_deeper_one() {
	for deeper in [true, false] {
		let mut router = claimants(&[2, 4]);
		// Announcer 9's claim of the root, filed or presented some segments below it.
		let mut changes = vec![at("live", filed(&[9, 2], 0, 1))];
		if deeper {
			changes.push(at("live/hd", filed(&[9, 2], 0, 2)));
		}
		router.recv(2, claims(2, changes, 1)).unwrap();
		let copies = vec![
			at("live/hd", filed(&[9, 4], 0, 2)),
			at("live/hd/x", filed(&[9, 4], 0, 3)),
		];
		router.recv(4, claims(4, copies, 1)).unwrap();

		router.recv(2, claims(2, vec![at("live", Change::Ended)], 2)).unwrap();
		assert!(!shows(&router, "live"), "filed {deeper}: the ended filing");
		for path in ["live/hd", "live/hd/x"] {
			assert_eq!(shows(&router, path), deeper, "filed {deeper}: {path}");
		}
	}
}

/// A deeper filing spares only the copies at its own epoch: a copy of the ended epoch
/// there is held back, and the deeper filing's own later end holds back the copies it
/// spared. A deeper filing already held back as a copy of an earlier end spares nothing.
#[test]
fn a_deeper_filing_spares_only_copies_at_its_epoch() {
	let mut router = claimants(&[2, 4, 5]);
	let tell = |router: &mut Runs, origin: u64, changes, floor| {
		router.recv(origin as usize, claims(origin, changes, floor)).unwrap();
	};
	// Announcer 9's root claim as `node` files it at `path`.
	let file = |path, node, epoch, above| at(path, filed(&[9, node], epoch, above));
	let ended = |path| vec![at(path, Change::Ended)];

	tell(&mut router, 2, vec![file("live", 2, 2, 1), file("live/hd", 2, 1, 2)], 1);
	tell(
		&mut router,
		4,
		vec![file("live/hd/x", 4, 2, 3), file("live/hd/y", 4, 1, 3)],
		1,
	);
	tell(&mut router, 2, ended("live"), 2);
	assert!(shows(&router, "live/hd"), "the deeper filing stands");
	assert!(!shows(&router, "live/hd/x"), "a copy of the ended epoch is held back");
	assert!(
		shows(&router, "live/hd/y"),
		"a copy at the deeper filing's epoch is spared"
	);

	tell(&mut router, 2, ended("live/hd"), 3);
	assert!(
		!shows(&router, "live/hd/y"),
		"the deeper filing's own end holds it back"
	);

	// Node 5 files the claim at `live` and `live/hd` at epoch 3, and node 4 at `live/hd`
	// alone. Node 4's end holds back node 5's filing at `live/hd` as a copy, which then
	// spares nothing when node 5 ends `live`: node 2's copy there, claimed between the
	// two ends, is held back.
	tell(&mut router, 4, vec![file("live/hd", 4, 3, 2)], 2);
	tell(&mut router, 5, vec![file("live", 5, 3, 1), file("live/hd", 5, 3, 2)], 1);
	tell(&mut router, 4, ended("live/hd"), 3);
	assert!(
		!shows(&router, "live/hd"),
		"node 5's filing there is a copy of node 4's"
	);
	tell(&mut router, 2, vec![file("live/hd", 2, 3, 2)], 4);
	assert!(shows(&router, "live/hd"), "node 2's copy came after the end");
	tell(&mut router, 5, ended("live"), 2);
	assert!(!shows(&router, "live/hd"), "node 5's held filing spares nothing");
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
		let mut router = runs();
		open(&mut router, 5, Role::Scoped(vec![p(asked)]));
		open(&mut router, 6, Role::Scoped(vec![p("room")]));
		let give = |path, above| announce(vec![at(path, filed(&[9, 8], 0, above))]);
		// Node 5 wins the tie, so it is the copy's source.
		router.recv(5, give("room/a/b", 3)).unwrap();
		router.recv(6, give("room", 1)).unwrap();
		if beneath {
			router.recv(6, give("room/a/b", 3)).unwrap();
		}
		assert!(shows(&router, "room/a/b"), "{case}");

		router.recv(6, announce(vec![at("room", Change::Ended)])).unwrap();
		assert_eq!(shows(&router, "room/a/b"), spared, "{case}");
		router.recv(5, give("room/a/b", 3)).unwrap();
		assert_eq!(shows(&router, "room/a/b"), spared, "{case}: restated");
	}
}

/// A reader below an ended claim that shows another claim there, lost in the same
/// message, shows it unavailable for the debounce rather than ending it, nearer than the
/// ended claim's copy or at its distance, while that copy stays held back. A copy of the
/// ended claim the same message loses ends with it, whether or not another node holds it:
/// the publisher's end covers every copy.
#[test]
fn a_claim_lost_beside_an_ended_one() {
	// The lost claim's announcer and distance, whether node 4 holds a copy of the ended claim
	// there, and whether the lost claim waits out the debounce rather than ending.
	for (announcer, above, other, waits) in [
		(8, 0, true, true),
		(8, 1, true, true),
		(9, 1, true, false),
		(9, 1, false, false),
	] {
		let case = format!("announcer {announcer} above {above}, other holder {other}");
		let mut router = claimants(if other { &[2, 4] } else { &[2] });
		let changes = vec![
			at("live", filed(&[9, 2], 0, 0)),
			at("live/hd", filed(&[announcer, 2], 0, above)),
		];
		router.recv(2, claims(2, changes, 1)).unwrap();
		if other {
			let copy = vec![at("live/hd", filed(&[9, 4], 0, 1))];
			router.recv(4, claims(4, copy, 1)).unwrap();
		}
		assert!(shows(&router, "live/hd"), "{case}");

		let changes = vec![at("live", Change::Ended), at("live/hd", Change::Lost)];
		router.recv(2, claims(2, changes, 2)).unwrap();
		let shown = router.shown().get(&(7, p("live/hd")));
		assert_eq!(
			shown.map(|shown| (shown.item.above, shown.available)),
			waits.then_some((above, false)),
			"{case}"
		);
	}
}

/// A copy the ending message loses ends only its own path: another announcer's claim lost
/// earlier under the ended one still waits out its debounce.
#[test]
fn a_lost_copy_beside_an_ended_claim_ends_no_other_path() {
	let mut router = claimants(&[2, 4]);
	let changes = vec![at("live", filed(&[9, 2], 0, 0)), at("live/sd", filed(&[9, 2], 0, 1))];
	router.recv(2, claims(2, changes, 1)).unwrap();
	// Another announcer's claim, and another identity that keeps its path claimed.
	let other = filed(&[10, 4], 0, 0);
	let changes = vec![at("live/hd", other.clone()), ((p("live/hd"), 8), other)];
	router.recv(4, claims(4, changes, 1)).unwrap();
	router.recv(4, claims(4, vec![at("live/hd", Change::Lost)], 2)).unwrap();
	assert!(
		!router.shown()[&(7, p("live/hd"))].available,
		"lost, waiting out the debounce"
	);

	let changes = vec![at("live", Change::Ended), at("live/sd", Change::Lost)];
	router.recv(2, claims(2, changes, 2)).unwrap();
	assert!(!shows(&router, "live/sd"), "ended, not lost");
	assert!(shows(&router, "live/hd"), "still waiting out the debounce");
}

#[test]
fn a_lost_marked_copy_after_an_end_stays_ended() {
	let mut router = claimants(&[2]);
	let marked = marked_id(node(4));
	router
		.recv(
			2,
			along(marked, vec![hop(marked, 0), hop(node(4), 0), hop(node(2), 1)], 2, true),
		)
		.unwrap();
	router
		.recv(2, claims(2, vec![at("live", filed(&[9, 2], 0, 0))], 1))
		.unwrap();
	router
		.recv(
			2,
			claims_from(
				marked,
				vec![at("live", with(filed(&[9, 4], 0, 0), |claim| claim.marked = true))],
				1,
			),
		)
		.unwrap();
	assert!(shows(&router, "live"));
	router.events();
	router.recv(2, claims(2, vec![at("live", Change::Ended)], 2)).unwrap();
	assert_eq!(kinds(&mut router), [Kind::End]);
	router
		.recv(2, claims_from(marked, vec![at("live", Change::Lost)], 2))
		.unwrap();
	router.timeout(Instant::ZERO.saturating_add(debounce(HOP)));
	assert_eq!(kinds(&mut router), []);
}

/// The changes `out` tells routing neighbour `peer` of `origin`'s claims, in order.
fn relayed(out: &[(usize, Msg<u64, Run>)], peer: usize, origin: NodeName) -> Vec<Change<Run>> {
	(out.iter())
		.filter_map(|(to, msg)| match msg {
			Msg::Claims {
				origin: by, changes, ..
			} if *to == peer && *by == origin => Some(changes.clone()),
			_ => None,
		})
		.flatten()
		.map(|(_, change)| change)
		.collect()
}

/// A scoped giver that moves to a newer run it cannot serve yet, then ends it, ends the
/// broadcast at a routing neighbour too. The run is adopted as any claim is, so over an
/// upstream link it stays under the marked claimant that announced the older one.
#[test]
fn a_late_scoped_end_reaches_routing_neighbours() {
	for marked in [false, true] {
		let mut router = runs();
		let source = Role::Scoped(vec![p(ROOT)]);
		connect(&mut router, 2, if marked { upstream(source) } else { port(source) });
		open(&mut router, 3, Role::Routing(node(3)));
		let (owner, other) = match marked {
			true => (router.me_marked(), router.me()),
			false => (router.me(), router.me_marked()),
		};
		let taken = |epoch| {
			with(filed(&[1], epoch, 0), |claim| {
				claim.cost = 1;
				claim.priority = 0;
				claim.marked = marked;
			})
		};
		for (change, told) in [
			(claim(run(0), 0), taken(0)),
			(unavailable(claim(run(1), 0)), unavailable(taken(1))),
			(Change::Ended, Change::Ended),
		] {
			router.recv(2, announce(vec![at("live", change)])).unwrap();
			let out = router.drain();
			assert_eq!(relayed(&out, 3, owner), [told], "marked={marked}: {out:?}");
			assert_eq!(relayed(&out, 3, other), [], "marked={marked}: {out:?}");
		}
		assert_eq!(kinds(&mut router).last(), Some(&Kind::End), "marked={marked}");
	}
}

/// An explicit end after a newer run first told unavailable reaches this relay's own
/// reader at once, whether or not a routing neighbour has the replacement held here.
#[test]
fn a_late_end_of_a_newer_run_reaches_the_reader() {
	for routed in [false, true] {
		for marked in [false, true] {
			let mut router = runs();
			let source = Role::Scoped(vec![p(ROOT)]);
			connect(&mut router, 2, if marked { upstream(source) } else { port(source) });
			if routed {
				open(&mut router, 3, Role::Routing(node(3)));
			}
			let why = format!("routed={routed} marked={marked}");
			router.recv(2, announce(vec![at("live", claim(run(0), 0))])).unwrap();
			router.drain();
			assert_eq!(kinds(&mut router), [Kind::Start], "{why}");
			router
				.recv(2, announce(vec![at("live", unavailable(claim(run(1), 0)))]))
				.unwrap();
			router.drain();
			router.events();
			assert!(shows(&router, "live"), "{why}");
			router.recv(2, announce(vec![at("live", Change::Ended)])).unwrap();
			assert_eq!(kinds(&mut router), [Kind::End], "{why}");
			assert_eq!(router.deadline(), None, "{why}: nothing waits out the debounce");
		}
	}
}

/// A broadcast withdrawn while its peer moves from a draining session to a new one ends
/// once, at the reader and at a routing neighbour, however far the move got: with the old
/// session's end, unless the new one serves the run already, whose copy ends by its own.
#[test]
fn a_broadcast_withdrawn_during_a_move_ends() {
	// What the new session gave before the withdrawal: nothing, a run it cannot serve
	// yet, or the run itself.
	for (moved, last) in [
		(None, 2),
		(Some(unavailable(filed(&[9], 1, 0))), 2),
		(Some(filed(&[9], 1, 0)), 4),
	] {
		let mut router = runs();
		open(&mut router, 2, Role::Scoped(vec![p(ROOT)]));
		open(&mut router, 3, Role::Routing(node(3)));
		router.recv(2, announce(vec![at("live", filed(&[9], 0, 0))])).unwrap();
		assert_eq!(
			relayed(&router.drain(), 3, router.me()).len(),
			1,
			"told before the move"
		);
		router.goaway(2);
		open(&mut router, 4, Role::Scoped(vec![p(ROOT)]));
		router
			.recv(2, announce(vec![at("live", unavailable(filed(&[9], 1, 0)))]))
			.unwrap();
		if let Some(change) = moved.clone() {
			router.recv(4, announce(vec![at("live", change)])).unwrap();
		}
		router.drain();
		router.events();

		for session in [2, 4] {
			router.recv(session, announce(vec![at("live", Change::Ended)])).unwrap();
			let out = router.drain();
			let ends = session == last;
			let shown: &[Kind] = if ends { &[Kind::End] } else { &[] };
			assert_eq!(kinds(&mut router), shown, "{moved:?}: session {session}");
			let ended = relayed(&out, 3, router.me()).contains(&Change::Ended);
			assert_eq!(ended, ends, "{moved:?}: session {session}: {out:?}");
		}
		router.disconnect(2);
		router.timeout(Instant::ZERO.saturating_add(debounce(HOP)));
		assert_eq!(kinds(&mut router), [], "{moved:?}");
		assert!(!shows(&router, "live"), "{moved:?}");
	}
}

/// A relay and a subscriber that asks it for `live`, which the subscriber holds, and what
/// the relay's giver says of it goes through [`give_live`].
fn subscribed() -> (Runs, Runs) {
	let mut relay = runs();
	open(&mut relay, 2, Role::Scoped(vec![p(ROOT)]));
	relay.connect(3, port(Role::Scoped(vec![]))).unwrap();
	let mut reader = Runs::new(node(5), debounce(HOP));
	reader.connect(1, port(Role::Scoped(vec![]))).unwrap();
	give_live(&mut relay, claim(run(1), 0));
	reask(&mut reader, &mut relay, swap(&[], &["live"]));
	hear(&mut reader, &mut relay);
	assert_eq!(kinds(&mut reader), [Kind::Start]);
	(relay, reader)
}

fn give_live(relay: &mut Runs, change: Change<Run>) {
	relay.take(2, announce(vec![at("live", change)])).unwrap();
}

/// `reader` edits what it asks `relay` for, which takes the edit and has yet to answer it.
fn reask(reader: &mut Runs, relay: &mut Runs, edit: Edit) {
	reader.ask(1, edit).unwrap();
	for (_, msg) in reader.drain() {
		relay.take(3, msg).unwrap();
	}
}

/// `reader` reads all `relay` has to say, some of what it asks for at a time.
fn hear(reader: &mut Runs, relay: &mut Runs) {
	loop {
		for queued in relay.fill(3, 1) {
			reader.recv(1, queued.msg).unwrap();
		}
		if !relay.filling(3) {
			return;
		}
	}
}

/// What `reader` heard of whether the broadcast is there, but for whether it is available.
fn comes_and_goes(reader: &mut Runs) -> Vec<Kind> {
	let mut kinds = kinds(reader);
	kinds.retain(|kind| matches!(kind, Kind::Start | Kind::End | Kind::Offline));
	kinds
}

/// A broadcast that ends once an edit dropped it, before the edit's answer tells it again,
/// ends at a subscriber that still asks for it rather than going offline there. One that was
/// lost meanwhile goes offline, and one that was announced again starts again.
#[test]
fn a_broadcast_that_ends_behind_an_edit_ends() {
	for (removed, added) in [("live", ROOT), ("live", "live"), (ROOT, "live")] {
		for (changes, heard) in [
			(vec![Change::Ended], vec![Kind::End]),
			(vec![Change::Ended, claim(run(2), 0)], vec![Kind::End, Kind::Start]),
			(vec![Change::Lost], vec![Kind::Offline]),
			(vec![Change::Lost, Change::Ended], vec![Kind::End]),
			(vec![claim(run(2), 0), Change::Ended], vec![Kind::End]),
		] {
			let why = format!("{removed:?} to {added:?}: {changes:?}");
			let (mut relay, mut reader) = subscribed();
			if removed == ROOT {
				reask(&mut reader, &mut relay, swap(&["live"], &[ROOT]));
				hear(&mut reader, &mut relay);
				reader.events();
			}
			reask(&mut reader, &mut relay, swap(&[removed], &[added]));
			for change in changes {
				give_live(&mut relay, change);
			}
			hear(&mut reader, &mut relay);
			for router in [&mut relay, &mut reader] {
				router.timeout(Instant::ZERO.saturating_add(debounce(HOP)));
			}
			hear(&mut reader, &mut relay);
			reader.timeout(Instant::ZERO.saturating_add(debounce(HOP) * 2));
			assert_eq!(comes_and_goes(&mut reader), heard, "{why}");
			relay.check();
		}
	}
}

/// Behind a second edit that cut the answer to the first short, an end is told if that edit
/// still asks for the broadcast, and not once it stops, which would be more than it asks for.
#[test]
fn an_end_behind_two_edits_is_told_only_if_asked_for() {
	for (last, heard) in [("live", Kind::End), ("other", Kind::Offline)] {
		let (mut relay, mut reader) = subscribed();
		reask(&mut reader, &mut relay, swap(&["live"], &[ROOT]));
		reask(&mut reader, &mut relay, swap(&[ROOT], &[last]));
		while !relay.peers[&3].asks.contains(&p(last)) {
			for queued in relay.fill(3, 1) {
				reader.recv(1, queued.msg).unwrap();
			}
		}
		assert!(relay.filling(3), "the second edit is yet to be answered");
		give_live(&mut relay, Change::Ended);
		hear(&mut reader, &mut relay);
		reader.timeout(Instant::ZERO.saturating_add(debounce(HOP)));
		assert_eq!(comes_and_goes(&mut reader), [heard], "{last:?}");
		relay.check();
	}
}

/// An explicit end after an unavailable scoped claim reaches this relay's own reader.
#[test]
fn a_late_scoped_end_reaches_the_reader() {
	let mut router = runs();
	open(&mut router, 2, Role::Scoped(vec![p(ROOT)]));
	router.recv(2, announce(vec![at("live", claim(run(0), 0))])).unwrap();
	assert_eq!(kinds(&mut router), [Kind::Start]);
	router
		.recv(2, announce(vec![at("live", unavailable(claim(run(0), 0)))]))
		.unwrap();
	assert_eq!(kinds(&mut router), [Kind::Unavailable]);
	router.recv(2, announce(vec![at("live", Change::Ended)])).unwrap();
	assert_eq!(kinds(&mut router), [Kind::End]);
}

/// A publisher that withdraws its claim and announces it again at the same epoch, as
/// `origin::Route::withdraw` and `announce` do, is shown at once: only the copies that
/// stood when the end arrived are held back.
#[test]
fn a_claim_announced_again_at_the_same_epoch_shows_at_once() {
	let mut router = claimants(&[2]);
	open(&mut router, 3, Role::Scoped(vec![p(ROOT)]));
	let own = |router: &Runs| router.own().1.contains_key(&(p("live"), 7));
	let given = |change| announce(vec![at("live", change)]);
	router.recv(3, given(filed(&[9], 0, 0))).unwrap();
	router
		.recv(2, claims(2, vec![at("live", filed(&[9, 2], 0, 0))], 1))
		.unwrap();
	assert!(own(&router));

	router.recv(3, given(Change::Ended)).unwrap();
	assert!(!shows(&router, "live"), "node 2's copy is of the ended claim");
	router.recv(3, given(filed(&[9], 0, 0))).unwrap();
	assert!(own(&router), "announced again, the claim is no copy");
	router.recv(2, claims(2, vec![at("live", Change::Ended)], 2)).unwrap();
	assert!(own(&router));
}

/// A relay never tells a claim whose chain its own Relay would carry to the longest
/// path, which no node could send.
#[test]
fn a_chain_is_never_told_past_the_longest_path() {
	let mut router = claimants(&[2]);
	open(&mut router, 3, Role::Scoped(vec![p(ROOT)]));
	let changes = [("short", MAX_HOPS - 2), ("long", MAX_HOPS - 1)]
		.map(|(path, len)| at(path, chained((100..100 + len as u64 - 1).chain([2]).collect())));
	router.recv(2, claims(2, changes.into(), 1)).unwrap();
	router.drain();
	router.edit(3, asks(&[ROOT])).unwrap();
	let told = told(&router.drain(), 3);
	let [((path, 7), Change::Live(claim))] = &told[..] else {
		panic!("{told:?}")
	};
	assert_eq!((path, claim.chain.len()), (&p("short"), MAX_HOPS - 1));
}

/// An endpoint names itself in no chain, so it takes and tells a claim one hop longer
/// than a relay does: from a scoped neighbour, and on to one.
#[test]
fn an_endpoint_names_itself_in_no_chain() {
	let hops = |last| {
		(100..100 + MAX_HOPS as u64 - 2)
			.chain([last])
			.map(id)
			.collect::<Vec<_>>()
	};
	let of = |chain: &[Id]| with(claim(run(0), 0), |claim| claim.chain = chain.to_vec());
	let mut router = runs();
	router.endpoint();
	open(&mut router, 4, Role::Scoped(vec![p(ROOT)]));
	let longest = hops(99);
	router.recv(4, announce(vec![at("taken", of(&longest))])).unwrap();
	let own = router.own().1;
	assert_eq!(own.get(&(p("taken"), 7)).map(|claim| &claim.chain), Some(&longest));

	let mut router = runs();
	router.endpoint();
	open(&mut router, 2, Role::Routing(node(2)));
	open(&mut router, 3, Role::Scoped(vec![p(ROOT)]));
	router.recv(2, route(2, 2, 1)).unwrap();
	let long = hops(2);
	router.recv(2, claims(2, vec![at("long", of(&long))], 1)).unwrap();
	router.drain();
	router.edit(3, asks(&[ROOT])).unwrap();
	let told = told(&router.drain(), 3);
	assert!(
		matches!(&told[..], [((path, 7), Change::Live(claim))] if *path == p("long") && claim.chain == long),
		"{told:?}"
	);
}

/// A message that changes one claim twice is one the rule never sends, so it is
/// refused whole, from a routing neighbour or an endpoint.
#[test]
fn a_claim_changed_twice_in_one_message_is_refused() {
	let mut router = runs();
	open(&mut router, 2, Role::Routing(node(2)));
	open(&mut router, 3, Role::Endpoint);
	router.recv(2, route(5, 2, 1)).unwrap();
	let broadcast = (p("live"), 7);
	let live = || at("live", claim(run(0), 0));
	let ended = || at("live", Change::Ended);
	router.recv(2, claims(5, vec![live()], 1)).unwrap();
	let twice = vec![ended(), live()];
	assert_eq!(router.recv(2, claims(5, twice.clone(), 2)), Err(Error::Malformed));
	assert_eq!(router.pick(&broadcast), Some(node(5)), "nothing of it applied");
	router.recv(2, claims(5, vec![ended()], 2)).unwrap();
	assert_eq!(router.pick(&broadcast), None);
	assert_eq!(router.recv(3, announce(twice)), Err(Error::Malformed));
	assert!(router.own().1.is_empty());
}

/// A prefix nested in one already asked for, above or below it, is refused, whichever
/// side asks.
#[test]
fn a_nested_prefix_is_refused() {
	let mut router = relay(1);
	router.connect(2, port(Role::Scoped(Vec::new()))).unwrap();
	for side in [Relay::edit, Relay::ask] {
		side(&mut router, 2, asks(&["a/b"])).unwrap();
		assert_eq!(side(&mut router, 2, asks(&["a"])), Err(Error::Nested), "above");
		assert_eq!(side(&mut router, 2, asks(&["a/b/c"])), Err(Error::Nested), "below");
		side(&mut router, 2, asks(&["a/c"])).unwrap();
	}
}

/// A prefix this node removes and adds again in one edit is asked for afresh once
/// answered: what it covered goes, and the peer's SYNCED for it is expected again.
#[test]
fn a_prefix_asked_again_in_one_edit_is_asked_afresh() {
	let mut router = relay(1);
	router.connect(2, port(Role::Scoped(Vec::new()))).unwrap();
	let room = (p("live/room"), 7);
	router.ask(2, asks(&["live", "lively"])).unwrap();
	router.recv(2, Msg::Edited).unwrap();
	let sibling = (p("lively"), 7);
	let others = [sibling.clone(), (p("live"), 8), (p("live/room"), 9)].map(|broadcast| (broadcast, live(0)));
	router.recv(2, announce(vec![at("live/room", live(0))])).unwrap();
	router.recv(2, announce(others.into())).unwrap();
	router.recv(2, Msg::Synced(p("live"))).unwrap();
	assert_eq!(router.is_synced(2, &p("live")), Some(true));
	assert!(router.peers[&2].given(&room).is_some());

	router.ask(2, swap(&["live"], &["live"])).unwrap();
	router.recv(2, Msg::Edited).unwrap();
	assert_eq!(router.is_synced(2, &p("live")), Some(false));
	assert!(router.peers[&2].given(&room).is_none(), "the peer dropped it too");
	assert_eq!(router.peers[&2].broadcasts().collect::<Vec<_>>(), [sibling]);
	router.recv(2, announce(vec![at("live/room", live(0))])).unwrap();
	router.recv(2, Msg::Synced(p("live"))).unwrap();
	assert_eq!(router.is_synced(2, &p("live")), Some(true));
	assert!(router.peers[&2].given(&room).is_some());
}

/// A request from a marked neighbour never follows a claim that reached this node
/// over a marked link, which that neighbour is never told; another neighbour's may.
#[test]
fn a_marked_request_never_follows_a_marked_claim() {
	let mut router = relay(1);
	connect(&mut router, 2, upstream(Role::Endpoint));
	connect(&mut router, 3, upstream(Role::Endpoint));
	open(&mut router, 4, Role::Endpoint);
	router.recv(2, announce(vec![at("room", live(0))])).unwrap();
	// A claim taken over a marked link is filed under the marked identity.
	let marked_me = marked_id(router.me());
	let room = (p("room"), 7);
	assert!(!router.admits(3, marked_me, &room));
	assert!(router.admits(4, marked_me, &room));
}

/// What a neighbour holds of what this node sent it: each route with its origin's
/// claims, and each claim told.
#[test]
fn a_neighbour_holds_each_route_and_claim_sent() {
	let mut router = relay(1);
	open(&mut router, 2, Role::Endpoint);
	let changes = ["a", "b", "c"].map(|path| at(path, live(0)));
	router.recv(2, announce(changes.into())).unwrap();
	open(&mut router, 3, Role::Endpoint);
	router.edit(3, asks(&[ROOT])).unwrap();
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
	connect(&mut router, 2, upstream(Role::Endpoint));
	open(&mut router, 3, Role::Endpoint);
	router.edit(2, asks(&[ROOT])).unwrap();
	router.edit(3, asks(&[ROOT])).unwrap();
	let tell = |router: &mut Relay, peer, path, change| router.recv(peer, announce(vec![at(path, change)])).unwrap();
	tell(&mut router, 2, "room", live(0));
	tell(&mut router, 3, "hall", live(0));
	tell(&mut router, 3, "yard", live(0));
	router.drain();
	tell(&mut router, 2, "room", Change::Lost);
	tell(&mut router, 3, "hall", Change::Lost);
	let out = router.drain();
	for (peer, whose) in [(2, "hall"), (3, "room")] {
		let told = told(&out, peer);
		assert!(
			matches!(&told[..], [((path, _), Change::Live(claim))] if *path == p(whose) && claim.unavailable),
			"{whose}, to {peer}: {told:?}"
		);
	}
	// So is a claim its source tells unavailable, which no route reaches.
	tell(&mut router, 3, "yard", unavailable(live(0)));
	let out = router.drain();
	assert!(told(&out, 3).is_empty(), "{out:?}");
	assert!(
		matches!(&told(&out, 2)[..], [(_, Change::Live(claim))] if claim.unavailable),
		"{out:?}"
	);
}

/// A message outside the sender's role is refused, and so is one a routing neighbour
/// sends before it answered what this node asked.
#[test]
fn a_message_outside_its_role_is_refused() {
	let mut router = runs();
	router.connect(2, port(Role::Routing(node(2)))).unwrap();
	assert_eq!(router.recv(2, route(5, 2, 1)), Err(Error::Unasked));
	router.recv(2, Msg::Edited).unwrap();
	let given = announce(vec![at("room", claim(run(0), 0))]);
	assert_eq!(router.recv(2, given), Err(Error::Role));
	open(&mut router, 3, Role::Endpoint);
	let dead = Msg::Dead {
		hop: hop(node(3), 1),
		far: node(5),
	};
	for msg in [
		route(5, 3, 1),
		claims(5, Vec::new(), 1),
		dead,
		Msg::Drain { node: node(5) },
	] {
		assert_eq!(router.recv(3, msg.clone()), Err(Error::Role), "{msg:?}");
	}
}

/// A routing neighbour that stops asking holds nothing this node sent it, and is sent
/// nothing more.
#[test]
fn a_routing_neighbour_that_stops_asking_holds_nothing() {
	let mut router = relay(1);
	open(&mut router, 2, Role::Endpoint);
	router.recv(2, announce(vec![at("room", live(0))])).unwrap();
	open(&mut router, 3, Role::Routing(node(3)));
	router.drain();
	assert_eq!(router.held(3), 2, "this node's route, with its claim");
	router.edit(3, swap(&[ROOT], &[])).unwrap();
	assert_eq!(router.held(3), 0);
	router.drain();
	router.recv(2, announce(vec![at("hall", live(0))])).unwrap();
	let out = router.drain();
	assert!(out.iter().all(|(to, _)| *to != 3), "{out:?}");
}

/// A claim chain as long as the longest path is malformed: the rule never builds one.
#[test]
fn a_chain_at_the_longest_path_is_malformed() {
	let mut router = runs();
	open(&mut router, 2, Role::Endpoint);
	let of = |hops| announce(vec![at("room", chained((10..).take(hops).collect()))]);
	assert_eq!(router.recv(2, of(MAX_HOPS)), Err(Error::Malformed));
	router.recv(2, of(MAX_HOPS - 1)).unwrap();
}

/// A copy that lagged and then overtakes another tells what it lacks as lost, unless
/// its message ended it, which shows at once.
#[test]
fn a_lagging_copy_ends_only_what_its_message_ends() {
	let mut router = runs();
	for (peer, cost) in [(2, 1), (3, 2)] {
		open(&mut router, peer, Role::Routing(node(peer as u64)));
		router.recv(peer, route(5, peer as u64, cost)).unwrap();
	}
	let changes = ["a", "b"].map(|path| at(path, claim(run(0), 0)));
	router.recv(2, claims(5, changes.into(), 1)).unwrap();
	router.events();
	router.recv(3, claims(5, vec![at("b", Change::Ended)], 2)).unwrap();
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
	let mut router = runs();
	open(&mut router, 2, Role::Endpoint);
	open(&mut router, 3, Role::Routing(node(3)));
	router.recv(3, route(5, 3, 1)).unwrap();
	router.recv(2, announce(vec![at("room", claim(run(0), 0))])).unwrap();
	router.recv(2, announce(vec![at("room", Change::Lost)])).unwrap();
	router.events();
	let due = router.deadline().expect("a debounce");
	router.clock(due);
	router.recv(3, claims(5, vec![at("room", Change::Lost)], 1)).unwrap();
	assert!(router.events().is_empty());
	router.timeout(due);
	assert_eq!(kinds(&mut router), [Kind::Offline]);
}

/// A neighbour is shown, while a lost broadcast waits out its debounce, the claim the
/// reader showed, even when a claim of lower precedence was lost with it.
#[test]
fn a_lost_broadcast_shows_the_claim_the_reader_showed() {
	let mut router = runs();
	open(&mut router, 2, Role::Routing(node(2)));
	for (origin, epoch) in [(5, 1), (6, 0)] {
		router.recv(2, route(origin, 2, 1)).unwrap();
		let changes = vec![at("room", claim(run(epoch), 0))];
		router.recv(2, claims(origin, changes, 1)).unwrap();
	}
	open(&mut router, 3, Role::Endpoint);
	router.edit(3, asks(&[ROOT])).unwrap();
	router.drain();
	router.disconnect(2);
	let told = told(&router.drain(), 3);
	assert!(
		matches!(&told[..], [(_, Change::Live(claim))] if claim.unavailable && claim.item == run(1)),
		"{told:?}"
	);
}

/// A claim lost while it waits out its debounce keeps the mark of the route it came on:
/// a marked neighbour is never shown it unavailable when it came over a marked link,
/// and is shown it when it came over a plain one.
#[test]
fn a_lost_claim_keeps_the_mark_of_its_route() {
	for marked in [false, true] {
		let mut router = runs();
		let source = Role::Routing(node(2));
		connect(&mut router, 2, if marked { upstream(source) } else { port(source) });
		router.recv(2, route(5, 2, 1)).unwrap();
		router
			.recv(2, claims(5, vec![at("room", claim(run(1), 0))], 1))
			.unwrap();
		connect(&mut router, 3, port(Role::Endpoint));
		connect(&mut router, 4, upstream(Role::Scoped(vec![p(ROOT)])));
		router.edit(3, asks(&[ROOT])).unwrap();
		router.edit(4, asks(&[ROOT])).unwrap();
		router.drain();

		router.disconnect(2);
		let out = router.drain();
		let unavailable = |peer| matches!(&told(&out, peer)[..], [(_, Change::Live(claim))] if claim.unavailable);
		assert!(unavailable(3), "marked={marked}: {out:?}");
		assert_eq!(unavailable(4), !marked, "marked={marked}: {out:?}");
	}
}

/// A claim outside what this node asked a scoped neighbour for is refused whole.
#[test]
fn a_claim_outside_the_grant_is_refused() {
	let mut router = relay(1);
	open(&mut router, 2, Role::Scoped(vec![p("a")]));
	let inside = at("a/x", live(0));
	let both = vec![inside.clone(), at("b/x", live(0))];
	assert_eq!(router.recv(2, announce(both)), Err(Error::Unasked));
	assert!(router.shown().is_empty(), "nothing of it applied");
	router.recv(2, announce(vec![inside])).unwrap();
	assert_eq!(router.shown().len(), 1);
}

/// A routing neighbour forwards for the whole domain, so it asks for all of it.
#[test]
fn a_routing_neighbour_asks_for_the_whole_tree() {
	let mut router = relay(1);
	router.connect(2, port(Role::Routing(node(2)))).unwrap();
	assert_eq!(router.edit(2, asks(&["a"])), Err(Error::Partial));
}

/// Claims and news must name a route the neighbour offered, and a route must lead to
/// its origin through its sender.
#[test]
fn news_about_no_route_is_refused() {
	let mut router = relay(1);
	open(&mut router, 2, Role::Routing(node(2)));
	let (origin, sender) = (hop(node(5), 0), hop(node(2), 1));
	let elsewhere = hop(node(3), 4);
	let dead = |hop, far| Msg::Dead { hop, far: node(far) };
	let drain = || Msg::Drain { node: node(5) };
	for news in [dead(elsewhere, 5), drain(), claims(5, Vec::new(), 1)] {
		assert_eq!(router.recv(2, news), Err(Error::Unrouted));
	}
	// Not through its sender, or through this relay.
	for path in [vec![origin, elsewhere], vec![origin, hop(node(1), 3), sender]] {
		assert_eq!(router.recv(2, along(node(5), path, 1, false)), Err(Error::Malformed));
	}
	router.recv(2, along(node(5), vec![origin, sender], 1, false)).unwrap();
	// A dead hop the route crosses, with the wrong node at its far end.
	assert_eq!(router.recv(2, dead(sender, 9)), Err(Error::Malformed));
	router.recv(2, dead(sender, 5)).unwrap();
	// It ended the route: no live one crosses the hop or names the node now.
	assert_eq!(router.recv(2, dead(sender, 5)), Err(Error::Unrouted));
	assert_eq!(router.recv(2, drain()), Err(Error::Unrouted));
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
	let mut router = relay(1);
	open(&mut router, 2, Role::Scoped(vec![p(ROOT)]));
	let tell = |router: &mut Relay, change| router.recv(2, announce(vec![at("live", change)])).unwrap();
	let request = (p("live/x"), 7);
	tell(&mut router, live(0));
	assert_eq!(router.step(node(1), &request, None), Some(Next::Local(2)));
	let since = Instant::ZERO;
	tell(&mut router, unavailable(live(0)));
	assert_eq!(kinds(&mut router), [Kind::Start, Kind::Unavailable]);
	assert_eq!(router.step(node(1), &request, None), None, "fails closed");
	assert_eq!(router.pick(&request), None, "fails closed");
	assert_eq!(router.deadline(), None, "a claim kept waits for nothing");
	router.timeout(since.saturating_add(debounce(HOP) / 2));
	tell(&mut router, Change::Lost);
	assert_eq!(router.deadline(), Some(since.saturating_add(debounce(HOP))));
	router.timeout(since.saturating_add(debounce(HOP)));
	assert_eq!(kinds(&mut router), [Kind::Offline]);
	// Unavailable for the whole debounce before it is lost, it goes at once.
	tell(&mut router, live(0));
	tell(&mut router, unavailable(live(0)));
	let since = since.saturating_add(debounce(HOP));
	router.timeout(since.saturating_add(debounce(HOP)));
	tell(&mut router, Change::Lost);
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
	let mut router = runs();
	for peer in [2, 3, 4] {
		open(&mut router, peer, Role::Scoped(vec![p(ROOT)]));
	}
	const UP: bool = true;
	const DOWN: bool = false;
	// Each telling, then the run this node holds as its own and whether it is available, and
	// which neighbour a request naming this node goes to: nowhere fails closed.
	for (peer, epoch, up, own, serves, why) in [
		(2, 1, DOWN, None, None, "first told unavailable"),
		(2, 1, UP, Some((1, UP)), Some(2), "then available"),
		// Two neighbours give the run; the one still available serves.
		(3, 1, UP, Some((1, UP)), Some(2), "given twice"),
		(2, 1, DOWN, Some((1, UP)), Some(3), "one still available"),
		(3, 1, DOWN, Some((1, DOWN)), None, "every one unavailable"),
		(2, 1, UP, Some((1, UP)), Some(2), "available again"),
		// A newer run first told unavailable is not there either, from a neighbour that
		// gave the older run, which it no longer gives, or from a new one.
		(3, 1, UP, Some((1, UP)), Some(2), "both give the older run"),
		(2, 2, DOWN, Some((1, UP)), Some(3), "served where it is still given"),
		(4, 2, DOWN, Some((1, UP)), Some(3), "the older run stands"),
		(4, 2, UP, Some((2, UP)), Some(4), "taken, the newer run outranks"),
		(4, 2, DOWN, Some((2, DOWN)), None, "unavailable or not"),
		// The last neighbour giving the older run moves to the newer one unavailable: the
		// older run is lost, and the newer one, which neighbour 4 gave, stays.
		(3, 2, DOWN, Some((2, DOWN)), None, "the older run is lost"),
	] {
		let change = claim(run(epoch), 0);
		let change = if up { change } else { unavailable(change) };
		router.recv(peer, announce(vec![at("live", change)])).unwrap();
		let broadcast = (p("live"), 7);
		let held = router.own().1;
		let held = held.get(&broadcast).map(|claim| (claim.item.epoch, !claim.unavailable));
		assert_eq!(held, own, "{why}");
		let to = router.step(router.me(), &broadcast, None);
		assert_eq!(to, serves.map(Next::Local), "{why}");
		if serves.is_none() {
			assert_eq!(router.pick(&broadcast), None, "{why}");
		}
		let told = match why {
			"then available" => vec![Kind::Start],
			"every one unavailable" => vec![Kind::Unavailable],
			"available again" => vec![Kind::Available],
			_ if epoch == 2 => {
				router.events();
				continue;
			}
			_ => Vec::new(),
		};
		assert_eq!(kinds(&mut router), told, "{why}");
	}
	router.recv(4, announce(vec![at("live", Change::Lost)])).unwrap();
	assert!(router.own().1.is_empty(), "no neighbour gives either run");
}

/// An endpoint asking for a prefix under a broader claim is shown that claim at the
/// prefix, and an edit swaps what it is shown in place.
#[test]
fn an_endpoint_is_shown_what_covers_its_prefix() {
	let mut router = runs();
	open(&mut router, 2, Role::Endpoint);
	let inside = ((p("live/a/x"), 8), claim(run(0), 0));
	let changes = vec![at("live", claim(run(0), 0)), inside];
	router.recv(2, announce(changes)).unwrap();
	open(&mut router, 3, Role::Endpoint);
	router.drain();
	router.edit(3, asks(&["live/a"])).unwrap();
	let mut shown = said(&router.drain(), 3);
	shown[1..3].sort();
	assert_eq!(
		shown,
		["Edited", "live/a 7 live^1", "live/a/x 8 live^0", "Synced live/a"]
	);
	// Withdrawing the broader claim withdraws what stood for it.
	router.recv(2, announce(vec![at("live", Change::Ended)])).unwrap();
	assert_eq!(said(&router.drain(), 3), ["live/a 7 ended"]);
	// Removing a prefix and adding it again in one edit, as a peer changing what it
	// asks of the prefix does, tells what it covers again: the peer dropped it.
	router.edit(3, swap(&["live/a"], &["live/a"])).unwrap();
	assert_eq!(
		said(&router.drain(), 3),
		["Edited", "live/a/x 8 live^0", "Synced live/a"]
	);
	// Swapping its prefix in place drops what the old one covered, silently.
	router.edit(3, swap(&["live/a"], &["other"])).unwrap();
	assert_eq!(said(&router.drain(), 3), ["Edited", "Synced other"]);
	assert_eq!(router.kept().told, 0);
}

/// A claim moving to an identity that never announced reaches a routing neighbour
/// under the new identity before it leaves the old one.
#[test]
fn a_claim_moving_identity_is_routed_before_it_leaves() {
	let mut router = relay(1);
	connect(&mut router, 2, upstream(Role::Endpoint));
	open(&mut router, 3, Role::Routing(node(3)));
	open(&mut router, 5, Role::Endpoint);
	let given = |change| announce(vec![at("live", change)]);
	router.recv(5, given(live(0))).unwrap();
	router.recv(2, given(live(0))).unwrap();
	router.drain();
	let broadcast = (p("live"), 7);
	assert!(
		router.own().1.contains_key(&broadcast),
		"the unmarked giver is preferred"
	);

	router.recv(5, given(Change::Lost)).unwrap();
	let (me, me_marked) = (router.me(), router.me_marked());
	let out = router.drain();
	let position = |found: &dyn Fn(&Msg<u64, u64>) -> bool| {
		let at = out.iter().position(|(to, msg)| *to == 3 && found(msg));
		at.unwrap_or_else(|| panic!("the move was not told: {out:?}"))
	};
	let routed = position(&|msg| matches!(msg, Msg::Route { origin, offer: Some(_) } if *origin == me_marked));
	let left = position(&|msg| {
		matches!(msg, Msg::Claims { origin, changes, .. }
			if *origin == me && changes.iter().any(|(_, change)| *change == Change::Lost))
	});
	assert!(routed < left, "the old identity left first: {out:?}");
	assert!(router.own_as(me_marked).1.contains_key(&broadcast));
}

/// A marked route that stops reaching its node leaves the node's claims marked, so an
/// upstream is not told them, even unavailable, and a plain neighbour is told them
/// unavailable and marked. While the route reaches them, each way to them is marked.
#[test]
fn claims_keep_their_mark_once_no_route_reaches_them() {
	let mut router = runs();
	connect(&mut router, 4, upstream(Role::Routing(node(4))));
	connect(&mut router, 6, upstream(Role::Scoped(vec![p(ROOT)])));
	open(&mut router, 7, Role::Scoped(vec![p(ROOT)]));
	router.edit(6, asks(&[ROOT])).unwrap();
	router.edit(7, asks(&[ROOT])).unwrap();
	router.recv(4, route(9, 4, 1)).unwrap();
	router
		.recv(4, claims(9, vec![at("live", claim(run(0), 0))], 1))
		.unwrap();
	let ways = router.ways(&(p("live"), 7));
	assert!(!ways.is_empty() && ways.iter().all(|way| way.claim.marked), "{ways:?}");
	let dead = Msg::Dead {
		hop: hop(node(4), 1),
		far: node(9),
	};
	router.recv(4, dead).unwrap();
	let out = router.drain();
	let shown = told(&out, 6);
	assert!(shown.is_empty(), "the upstream was told the claim: {shown:?}");
	let plain = told(&out, 7);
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
	let marked = marked_id(node(5));
	let sender = hop(node(2), 1);
	// Alone, followed by another node, by itself at a session, or past the first hop.
	for (origin, path) in [
		(marked, vec![hop(marked, 0), sender]),
		(marked, vec![hop(marked, 0), hop(node(6), 0), sender]),
		(marked, vec![hop(marked, 0), hop(node(5), 3), sender]),
		(node(5), vec![hop(node(5), 0), hop(marked, 0), sender]),
	] {
		let msg = along(origin, path.clone(), 1, true);
		assert_eq!(router.recv(2, msg), Err(Error::Malformed), "{path:?}");
	}
	let whole = vec![hop(marked, 0), hop(node(5), 0), sender];
	router.recv(2, along(marked, whole, 1, true)).unwrap();
	assert!(router.best(marked).is_some());

	// A marked identity holds no session, so a neighbour naming itself by one is refused
	// the route to itself, the marked hop alone.
	let named = marked_id(node(3));
	open(&mut router, 3, Role::Routing(named));
	let own = along(named, vec![hop(named, 0)], 0, true);
	assert_eq!(router.recv(3, own), Err(Error::Malformed));

	// Through relays 10 and up, as long as the path may be, the marked hop included,
	// it is heard and never used, as any route at the longest path.
	let through = |len: usize| {
		let mut path = vec![hop(marked, 0), hop(node(5), 0)];
		path.extend((10..).take(len - 3).map(|relay| hop(node(relay), 1)));
		path.push(sender);
		along(marked, path, 1, true)
	};
	router.recv(2, through(MAX_HOPS - 1)).unwrap();
	assert!(router.best(marked).is_some(), "one hop short of the longest path");
	router.recv(2, through(MAX_HOPS)).unwrap();
	assert!(
		router.best(marked).is_none(),
		"the marked hop counts toward the longest path"
	);
	assert_eq!(router.recv(2, through(MAX_HOPS + 1)), Err(Error::Malformed));
}

/// A scoped upstream is shown the closest claim it may be told: when the closest
/// claimant's claim reached this node over a marked link, the next claimant's unmarked
/// one, rather than nothing, and a request from it follows that claim. Once the unmarked
/// claim goes, the upstream is told it went.
#[test]
fn an_upstream_is_shown_the_closest_unmarked_claim() {
	let mut router = runs();
	// Node 5, cheap, only over a marked link; node 4, dearer, over a plain one.
	connect(&mut router, 2, upstream(Role::Routing(node(2))));
	open(&mut router, 3, Role::Routing(node(3)));
	connect(&mut router, 6, upstream(Role::Scoped(vec![p(ROOT)])));
	router.edit(6, asks(&[ROOT])).unwrap();
	for (origin, via, cost) in [(5, 2, 1), (4, 3, 5)] {
		router.recv(via, route(origin, via as u64, cost)).unwrap();
		let changes = vec![at("live", claim(run(1), 0))];
		router.recv(via, claims(origin, changes, 1)).unwrap();
	}
	let shown = told(&router.drain(), 6);
	assert!(
		matches!(shown.last(), Some((_, Change::Live(claim))) if !claim.marked && !claim.unavailable && claim.cost == 6),
		"the upstream is shown node 4's claim: {shown:?}"
	);
	let broadcast = (p("live"), 7);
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

	router.recv(3, claims(4, vec![at("live", Change::Ended)], 2)).unwrap();
	let shown = told(&router.drain(), 6);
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
	for (len, cost, picked) in [(MAX_HOPS - 1, 6, node(4)), (MAX_HOPS - 2, 2, node(5))] {
		let mut router = runs();
		open(&mut router, 2, Role::Routing(node(2)));
		open(&mut router, 3, Role::Routing(node(3)));
		connect(&mut router, 6, port(Role::Scoped(vec![p(ROOT)])));
		router.edit(6, asks(&[ROOT])).unwrap();
		// Node 5, cheap, with a chain of `len` relays; node 4, dearer, with none.
		let long = (100..100 + len as u64).collect();
		for (origin, via, cost, chain) in [(5, 2, 1, long), (4, 3, 5, Vec::new())] {
			router.recv(via, route(origin, via as u64, cost)).unwrap();
			router
				.recv(via, claims(origin, vec![at("live", chained(chain))], 1))
				.unwrap();
		}
		let shown = told(&router.drain(), 6);
		assert!(
			matches!(shown.last(), Some((_, Change::Live(claim))) if claim.cost == cost),
			"len={len}: {shown:?}"
		);
		assert_eq!(router.pick_for(&(p("live"), 7), Some(6)), Some(picked), "len={len}");
	}
}

/// Every claim lost at once, a scoped upstream waits out the debounce shown the claim it
/// may be told, unavailable, rather than told at once it went: the marked claim the
/// debounce prefers is skipped for it.
#[test]
fn an_upstream_waits_out_the_debounce_on_the_claim_it_was_shown() {
	let mut router = runs();
	open(&mut router, 2, Role::Routing(node(2)));
	connect(&mut router, 6, upstream(Role::Scoped(vec![p(ROOT)])));
	router.edit(6, asks(&[ROOT])).unwrap();
	// Node 4's claim, cheap, crossed a marked link on its way; node 5's, dearer, did not.
	for (origin, cost, marked) in [(4, 1, true), (5, 5, false)] {
		router.recv(2, route(origin, 2, cost)).unwrap();
		let change = with(claim(run(1), 0), |claim| claim.marked = marked);
		router.recv(2, claims(origin, vec![at("live", change)], 1)).unwrap();
	}
	for unavailable in [false, true] {
		if unavailable {
			router.disconnect(2);
		}
		let shown = told(&router.drain(), 6);
		assert!(
			matches!(shown.last(), Some((_, Change::Live(claim))) if !claim.marked && claim.unavailable == unavailable),
			"shown node 5's claim, unavailable {unavailable}: {shown:?}"
		);
	}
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

fn reshape(router: &mut Runs, peer: usize, remove: &[&str], add: &[&str]) -> Vec<String> {
	router.reshape(peer, swap(remove, add)).unwrap();
	said(&router.drain(), peer)
}

/// An endpoint giving claims at `a` (1), `a/live` (2), `a/live/x` (3), and `a/other` (4), and
/// another asking for `a`.
fn reshaping() -> Runs {
	let mut router = runs();
	open(&mut router, 2, Role::Endpoint);
	let changes = [("a", 1), ("a/live", 2), ("a/live/x", 3), ("a/other", 4)]
		.map(|(path, id)| ((p(path), id), claim(run(0), 0)))
		.to_vec();
	router.recv(2, announce(changes)).unwrap();
	open(&mut router, 3, Role::Endpoint);
	router.edit(3, asks(&["a"])).unwrap();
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
	assert_eq!(router.reshape(4, asks(&["a"])), Err(Error::Partial));
	assert_eq!(router.reshape(3, swap(&["a"], &[])), Err(Error::UnknownPrefix));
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
mod reach;

fn measured(hops: Option<u8>, min_rtt: Option<u64>) -> Claim<u64> {
	let Change::Live(mut claim) = live(0) else {
		unreachable!()
	};
	claim.hops = hops;
	claim.min_rtt = min_rtt;
	claim
}

#[test]
fn path_measurements_never_break_a_tie() {
	let origin = node(2);
	let mut offer = Offer::own(origin, origin, false).unwrap();
	offer.cost = 1;
	let base = measured(None, None);
	let joined = claim_order(&base, Some(&offer), origin);
	let rank = offer.rank();
	for min_rtt in [None, Some(0), Some(90), Some(MAX_COST)] {
		offer.min_rtt = min_rtt;
		assert_eq!(offer.rank(), rank);
		for hops in [None, Some(0), Some(1), Some(32)] {
			let claim = measured(hops, min_rtt);
			assert_eq!(claim.rank(), base.rank());
			assert_eq!(claim_order(&claim, None, origin), claim_order(&base, None, origin));
			assert_eq!(claim_order(&claim, Some(&offer), origin), joined);
		}
	}
}

#[test]
fn remote_trunk_restates_rtt_and_equal_cost_detours() {
	// A publisher is 7 ms from ingest 2. Edge 1 tells a viewer over a scoped link.
	let mut edge = relay(1);
	let origin = node(2);
	connect(
		&mut edge,
		2,
		Port {
			min_rtt: Some(30),
			cost: 3,
			..port(Role::Routing(origin))
		},
	);
	connect(
		&mut edge,
		3,
		Port {
			min_rtt: Some(40),
			..port(Role::Routing(node(3)))
		},
	);
	open(&mut edge, 4, Role::Scoped(vec![p(ROOT)]));
	edge.edit(4, asks(&[ROOT])).unwrap();
	edge.recv(
		2,
		Msg::Route {
			origin,
			offer: Offer::own(origin, origin, false),
		},
	)
	.unwrap();
	let live = Change::Live(measured(Some(1), Some(7)));
	edge.recv(2, claims(2, vec![at("cam", live)], 1)).unwrap();
	let check = |edge: &mut Relay, via, hops, ms| {
		let (peer, offer) = edge.best(origin).unwrap();
		assert_eq!((peer, offer.cost), (via, 3));
		let changes = told(&edge.drain(), 4);
		let [(_, Change::Live(claim))] = &changes[..] else {
			panic!("expected one restatement, got {changes:?}")
		};
		assert_eq!((claim.hops, claim.min_rtt), (Some(hops), ms));
	};
	check(&mut edge, 2, 2, Some(37));
	let detour = Offer {
		path: vec![hop(origin, 0), hop(node(3), 1)].into(),
		cost: 2,
		priority: i8::MAX,
		draining: false,
		marked: false,
		min_rtt: Some(50),
	};
	edge.recv(
		3,
		Msg::Route {
			origin,
			offer: Some(detour.clone()),
		},
	)
	.unwrap();
	edge.recv(
		3,
		claims(2, vec![at("cam", Change::Live(measured(Some(1), Some(7))))], 1),
	)
	.unwrap();
	assert!(told(&edge.drain(), 4).is_empty());
	edge.set_min_rtt(2, Some(90));
	check(&mut edge, 2, 2, Some(97));
	edge.set_min_rtt(2, None);
	check(&mut edge, 2, 2, None);
	edge.set_min_rtt(2, Some(90));
	check(&mut edge, 2, 2, Some(97));
	// Same cost, mark and baseline. Only the number of physical links changes.
	edge.recv(2, Msg::Route { origin, offer: None }).unwrap();
	check(&mut edge, 3, 3, Some(97));

	// The same neighbour can change its own path with no change in price or RTT.
	let longer = Offer {
		path: vec![hop(origin, 0), hop(node(5), 1), hop(node(3), 2)].into(),
		..detour
	};
	edge.recv(
		3,
		Msg::Route {
			origin,
			offer: Some(longer),
		},
	)
	.unwrap();
	check(&mut edge, 3, 4, Some(97));

	// While the last route is gone, the ingest's 7 ms is only a partial path.
	edge.recv(3, Msg::Route { origin, offer: None }).unwrap();
	let changes = told(&edge.drain(), 4);
	let [(_, Change::Live(offline))] = &changes[..] else {
		panic!("expected an unavailable claim, got {changes:?}")
	};
	assert!(offline.unavailable);
	assert_eq!((offline.hops, offline.min_rtt), (None, None));
}

#[test]
fn refreshing_an_adopted_claim_always_starts_at_the_peer() {
	let mut router = relay(1);
	open(&mut router, 2, Role::Endpoint);
	open(&mut router, 3, Role::Endpoint);
	router.edit(3, asks(&[ROOT])).unwrap();
	let original = Change::Live(measured(Some(1), Some(11)));
	router.recv(2, announce(vec![at("cam", original)])).unwrap();
	for (link, expected) in [
		(None, None),
		(Some(0), Some(11)),
		(Some(10), Some(21)),
		(Some(80), Some(91)),
		(None, None),
	] {
		router.set_min_rtt(2, link);
		let changes = told(&router.drain(), 3);
		let [(_, Change::Live(claim))] = &changes[..] else {
			panic!("{changes:?}")
		};
		assert_eq!((claim.cost, claim.hops, claim.min_rtt), (1, Some(2), expected));
		router.set_min_rtt(2, link);
		assert!(router.drain().is_empty());
	}
	let link = Port {
		min_rtt: Some(20),
		..port(Role::Endpoint)
	};
	let adopt = |claim: Claim<u64>| claim.adopted(id(1), true, &link);
	let legacy = adopt(measured(None, None)).unwrap();
	assert_eq!((legacy.hops, legacy.min_rtt), (None, None));
	assert!(adopt(measured(Some(32), Some(0))).is_none());
	let last = adopt(measured(Some(31), Some(MAX_COST - 1))).unwrap();
	assert_eq!((last.hops, last.min_rtt), (Some(32), Some(MAX_COST)));
}

#[test]
fn scoped_measurements_follow_the_selected_copy_at_the_same_floor() {
	for first in [2, 3] {
		let mut edge = diamond();
		let copy = |via| claims(5, vec![cam((via == 2).then_some(7))], 1);
		let check = |edge: &mut Relay, expected| assert_eq!(camera(&edge.drain()), expected);
		edge.recv(first, copy(first)).unwrap();
		if first == 3 {
			check(&mut edge, (None, None));
		}
		edge.recv(5 - first, copy(5 - first)).unwrap();
		check(&mut edge, (Some(3), Some(57)));
		edge.recv(3, branch(3, 1)).unwrap();
		check(&mut edge, (None, None));
		edge.recv(3, branch(3, 3)).unwrap();
		check(&mut edge, (Some(3), Some(57)));
		// The legacy copy advances a different broadcast. This one remains current.
		edge.recv(3, claims(5, vec![at("other", live(0))], 2)).unwrap();
		edge.drain();
		edge.set_min_rtt(2, Some(70));
		check(&mut edge, (Some(3), Some(97)));
	}
}

#[test]
fn a_claim_beyond_the_physical_limit_cannot_hide_an_eligible_peer() {
	let mut edge = relay(1);
	for via in [2, 3] {
		let origin = node(via);
		open(&mut edge, via as usize, Role::Routing(origin));
		edge.recv(
			via as usize,
			Msg::Route {
				origin,
				offer: Offer::own(origin, origin, false),
			},
		)
		.unwrap();
	}
	open(&mut edge, 4, Role::Scoped(vec![p(ROOT)]));
	edge.edit(4, asks(&[ROOT])).unwrap();
	let offer = |via, hops, floor| {
		let mut claim = measured(Some(hops), Some(7));
		claim.cost = via - 2;
		claims(via, vec![at("cam", Change::Live(claim))], floor)
	};
	edge.recv(2, offer(2, 32, 1)).unwrap();
	edge.recv(3, offer(3, 1, 1)).unwrap();
	let check = |edge: &mut Relay, via, hops| {
		let changes = told(&edge.drain(), 4);
		let [(_, Change::Live(claim))] = &changes[..] else {
			panic!("{changes:?}")
		};
		assert_eq!(claim.hops, Some(hops));
		assert_eq!(edge.pick_for(&(p("cam"), 7), Some(4)), Some(node(via)));
	};
	check(&mut edge, 3, 2);
	edge.recv(2, offer(2, 31, 2)).unwrap();
	check(&mut edge, 2, 32);
}

/// Relay 1 reaches 5 through 2 (measured) or 3 (legacy), and routes it to 6.
fn diamond() -> Relay {
	let mut hub = relay(1);
	for via in [2, 3] {
		connect(
			&mut hub,
			via,
			Port {
				min_rtt: Some(30),
				..port(Role::Routing(node(via as u64)))
			},
		);
		hub.recv(via, branch(via as u64, via as u64)).unwrap();
	}
	open(&mut hub, 6, Role::Routing(node(6)));
	open(&mut hub, 4, Role::Scoped(vec![p(ROOT)]));
	hub.edit(4, asks(&[ROOT])).unwrap();
	hub
}

fn branch(via: u64, cost: Metric) -> Msg<u64, u64> {
	Msg::Route {
		origin: node(5),
		offer: Some(Offer {
			path: vec![hop(node(5), 0), hop(node(via), 1)].into(),
			cost,
			priority: i8::MAX,
			draining: false,
			marked: false,
			min_rtt: (via == 2).then_some(20),
		}),
	}
}

fn cam(ms: Option<u64>) -> (Broadcast<u64>, Change<u64>) {
	at("cam", Change::Live(measured(ms.map(|_| 1), ms)))
}

fn camera(out: &[(usize, Msg<u64, u64>)]) -> (Option<u8>, Option<u64>) {
	let changes: Vec<_> = told(out, 4)
		.into_iter()
		.filter(|((path, _), _)| *path == p("cam"))
		.collect();
	let [(_, Change::Live(claim))] = &changes[..] else {
		panic!("{out:?}")
	};
	(claim.hops, claim.min_rtt)
}

#[test]
fn routing_measurements_follow_the_selected_copy_across_two_relays() {
	for first in [2, 3] {
		let mut hub = diamond();
		let mut edge = relay(6);
		connect(
			&mut edge,
			1,
			Port {
				min_rtt: Some(10),
				..port(Role::Routing(node(1)))
			},
		);
		open(&mut edge, 4, Role::Scoped(vec![p(ROOT)]));
		edge.edit(4, asks(&[ROOT])).unwrap();
		let mut check = |hub: &mut Relay, ms: Option<u64>| {
			for (to, msg) in hub.drain() {
				if to == 6 && matches!(msg, Msg::Route { .. } | Msg::Claims { .. }) {
					edge.take(1, msg).unwrap();
				}
			}
			// As a link does, apply the route and claim batches from this read together.
			edge.catch_up();
			assert_eq!(camera(&edge.drain()), (ms.map(|_| 4), ms));
		};
		let copy = |via| claims(5, vec![cam((via == 2).then_some(7))], 1);
		// A new subscriber gets the current projection in the route's initial snapshot.
		hub.recv(first, copy(first)).unwrap();
		if first == 3 {
			check(&mut hub, None);
		}
		hub.recv(5 - first, copy(5 - first)).unwrap();
		check(&mut hub, Some(67));
		hub.recv(3, branch(3, 1)).unwrap();
		check(&mut hub, None);
		open(&mut hub, 7, Role::Routing(node(7)));
		assert!(
			hub.drain()
				.into_iter()
				.any(|(to, msg)| to == 7 && msg == claims(5, vec![cam(None)], 1))
		);
		hub.recv(3, branch(3, 3)).unwrap();
		check(&mut hub, Some(67));
	}
}

#[test]
fn routing_measurements_catch_up_on_an_unrelated_delta() {
	for intermediate in [false, true] {
		let mut hub = diamond();
		hub.recv(2, claims(5, vec![cam(Some(7))], 1)).unwrap();
		assert_eq!(camera(&hub.drain()), (Some(3), Some(57)));
		let other = at("other", live(0));
		// The backup overtakes with a snapshot. Its floor also covers the earlier cam change.
		let floor = if intermediate { 3 } else { 2 };
		hub.recv(3, claims(5, vec![cam(None), other.clone()], floor)).unwrap();
		assert_eq!(camera(&hub.drain()), (None, None));
		let now = if intermediate { 9 } else { 7 };
		if intermediate {
			hub.recv(2, claims(5, vec![cam(Some(now))], 2)).unwrap();
			assert!(told(&hub.drain(), 4).is_empty());
		}
		hub.recv(2, claims(5, vec![other], floor)).unwrap();
		let out = hub.drain();
		assert_eq!(camera(&out), (Some(3), Some(50 + now)));
		assert!(
			out.into_iter()
				.any(|(to, msg)| to == 6 && msg == claims(5, vec![cam(Some(now))], floor))
		);
	}
}

#[test]
fn routing_measurements_cannot_rewrite_a_claim_at_its_floor() {
	let mut hub = diamond();
	hub.recv(2, claims(5, vec![cam(Some(7))], 1)).unwrap();
	hub.drain();
	for changes in [
		Vec::new(),
		vec![at("cam", Change::Ended)],
		vec![at("cam", Change::Lost)],
		vec![at("cam", live(1))],
		vec![at("cam", alive(1, 0))],
		vec![cam(None), at("another", live(0))],
	] {
		assert_eq!(hub.recv(2, claims(5, changes, 1)), Err(Error::Malformed));
	}
	assert_eq!(hub.recv(2, claims(5, vec![cam(None)], 0)), Err(Error::Malformed));
	assert!(hub.drain().is_empty());
	hub.recv(2, claims(5, vec![cam(None)], 1)).unwrap();
	assert_eq!(camera(&hub.drain()), (None, None));
	// Two coalesced refreshes can return to the measurements this peer already has.
	hub.recv(2, claims(5, vec![cam(None)], 1)).unwrap();
	assert!(hub.drain().is_empty());
}

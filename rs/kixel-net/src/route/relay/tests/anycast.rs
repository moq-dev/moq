//! What a request naming no Identity costs, however many claim its path.

use super::*;

type R = Router<usize, u64, Run>;

const VIA: usize = 2;
/// Well past what one request looks at.
const CLAIMANTS: u64 = 3 * MAX_ANYCAST as u64 / 2;

/// The relays that claim, all reached through [`VIA`].
fn claimants() -> impl Iterator<Item = u64> {
	(0..CLAIMANTS).map(|at| 100 + at)
}

fn copy(chain: Vec<u64>) -> Change<Run> {
	let Change::Live(claim) = chained(chain) else {
		unreachable!("a live claim");
	};
	Change::Live(Claim { item: run(1), ..claim })
}

fn tell(router: &mut R, origin: u64, change: Change<Run>, floor: Rev) {
	let claims = Msg::Claims {
		origin: node(origin),
		changes: vec![((p("svc"), 7), change)],
		floor,
	};
	router.recv(VIA, claims).unwrap();
}

/// A node that hears every claimant claim `svc` under one Identity, `chain` naming how each came
/// by it. A later claimant costs less to reach.
fn crowded(chain: impl Fn(u64) -> Vec<u64>) -> R {
	let mut router = R::new(node(1), debounce(HOP));
	open(&mut router, VIA, Role::Routing(node(VIA as u64)));
	// Rebuilding every index after each of so many would take minutes.
	router.checked = false;
	for origin in claimants() {
		router.recv(VIA, route(origin, VIA as u64, 10_000 - origin)).unwrap();
		tell(&mut router, origin, copy(chain(origin)), 1);
	}
	router.check();
	router
}

/// What `svc/x` leads to, and the claims looked at to say so.
fn resolve(router: &R) -> (BTreeMap<u64, NodeName>, usize) {
	let work = router.work_done();
	let found = router.covering(&p("svc/x"), None, None);
	(found, router.work_done() - work)
}

/// Past the paths above the request, only claims cost.
const PATHS: usize = 4;

/// The claimants past the bound are never looked at, the cheapest included.
#[test]
fn a_crowded_identity_costs_no_more_than_the_bound() {
	let router = crowded(|origin| vec![origin]);
	let (found, work) = resolve(&router);
	let last = node(100 + MAX_ANYCAST as u64 - 1);
	assert_eq!(found, BTreeMap::from([(7, last)]), "the cheapest of those looked at");
	assert!(work <= MAX_ANYCAST + PATHS, "{work}");
	assert_eq!(router.pick(&(p("svc/x"), 7)), Some(node(100 + CLAIMANTS - 1)));
}

/// A copy of an ended claim is no way anywhere, yet passing it over costs as much as a claim.
#[test]
fn stale_copies_count_toward_the_bound() {
	const PUBLISHER: u64 = 9;
	let mut router = crowded(|origin| vec![PUBLISHER, origin]);
	// Its own, whose end tells that the rest are copies.
	let ended = 50;
	router.recv(VIA, route(ended, VIA as u64, 1)).unwrap();
	tell(&mut router, ended, copy(vec![PUBLISHER, ended]), 1);
	tell(&mut router, ended, Change::Ended, 2);
	assert_eq!(router.pick(&(p("svc/x"), 7)), None, "only copies are left");
	let (found, work) = resolve(&router);
	assert_eq!(found, BTreeMap::new());
	assert!(work <= MAX_ANYCAST + PATHS, "{work}");
}

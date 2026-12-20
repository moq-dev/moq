//! Compare settled requests to the graph and the publishers alone. On positive,
//! equal-priority peer links with no drains, the cheapest path to any publisher of
//! the winning tier is attainable. Other policies need not have that property.
//! Tied paths and tied publishers are interchangeable.

use std::cmp::Reverse;

use super::algebra::Rng;
use super::multi::Tie;
use super::multicast::{RelaySim, quiesce};
use super::*;
use crate::route::node::Attr;

/// Floyd-Warshall on open links. Publishers can end a path but never relay one.
fn distances(sim: &RelaySim, relays: usize, nodes: usize) -> Vec<Vec<Option<Metric>>> {
	let mut cost = vec![vec![None; nodes]; relays];
	for (from, row) in cost.iter_mut().enumerate() {
		for (to, cell) in row.iter_mut().enumerate() {
			*cell = sim.cost(from, to);
		}
		row[from] = Some(0);
	}
	for via in 0..relays {
		let remaining = cost[via].clone();
		for row in &mut cost {
			let Some(first) = row[via] else { continue };
			for (cell, &last) in row.iter_mut().zip(&remaining) {
				if let Some(last) = last
					&& cell.is_none_or(|old| first + last < old)
				{
					*cell = Some(first + last);
				}
			}
		}
	}
	cost
}

type Rank = (Reverse<u64>, Reverse<u64>, Metric);

/// Compare whole segments without using the router's prefix index or rank functions.
fn rank(query: &Path, filing: &Path, item: &Attr, cost: Metric) -> Option<Rank> {
	let depth = filing.parts().count();
	if !query.parts().take(depth).eq(filing.parts()) {
		return None;
	}
	Some((Reverse(depth as u64 - item.above), Reverse(item.epoch), cost))
}

/// Follow the pinned request and price what it actually traverses. A next hop
/// alone cannot serve a request. Node::forward also needs an available filing.
fn served(sim: &RelaySim, from: Node, query: &Path, id: Id) -> Option<Rank> {
	let (hops, fed) = sim.chase(from, id, query)?;
	assert!(fed, "{from} requesting {query} of {id} stopped or looped: {hops:?}");
	let request = (query.clone(), id);
	let first = sim.router(from).unwrap();
	let origin = first.pick(&request).unwrap();
	let filing = first.filed(origin, &request, None).expect("a filing");
	let (publisher, transit) = hops.split_last().unwrap();
	assert_eq!(origin, sim.id(transit.last().copied().unwrap_or(from)));
	let item = &sim.claims(*publisher)[&(filing.clone(), id)];
	let mut seen = BTreeSet::new();
	let mut cost = 0;
	let mut at = from;
	let mut asker = None;
	for &next in &hops {
		assert!(seen.insert(at), "loop from {from}: {hops:?}");
		cost += sim.cost(at, next).expect("every hop is open");
		let router = sim.router(at).unwrap();
		let held = router.filed(origin, &request, asker).expect("a filing");
		assert_eq!(held, filing, "changed filing at {at}");
		let shown = &router.shown()[&(id, held)];
		assert!(shown.available);
		assert_eq!(&shown.item, item, "stale claim at {at}");
		asker = Some(at);
		at = next;
	}
	Some(rank(query, &filing, item, cost).expect("the served claim covers the request"))
}

fn check(sim: &RelaySim, relays: usize, nodes: usize) {
	let costs = distances(sim, relays, nodes);
	for (from, row) in costs.iter().enumerate() {
		for path in ["pid", "pid/show", "pid/show/hd", "pid/showcase", "pid2/show"] {
			let query = p(path);
			for id in [1, 2] {
				let expected = (relays..nodes)
					.filter_map(|publisher| {
						let cost = row[publisher]?;
						sim.claims(publisher)
							.iter()
							.filter(|((_, named), _)| *named == id)
							.filter_map(|((filing, _), item)| rank(&query, filing, item, cost))
							.min()
					})
					.min();
				let actual = served(sim, from, &query, id);
				assert_eq!(actual, expected, "from {from} for {path} of {id}");
			}
		}
	}
}

/// While the winning claim is still shown unavailable, neither a broader
/// prefix nor a previous epoch can fill in, even for a request naming its relay.
#[test]
fn a_lost_winner_blocks_fallback_until_offline() {
	for winner in [Attr { epoch: 1, above: 0 }, Attr { epoch: 3, above: 1 }] {
		let mut sim = RelaySim::new(4, relay::debounce(HOP));
		sim.link(0, 1, 1, Tie::Peer);
		for publisher in [2, 3] {
			sim.client(publisher);
			sim.publish(publisher, 1);
			sim.link(publisher, publisher - 2, 1, Tie::Peer);
		}
		sim.announce(2, "pid", Some(Attr { epoch: 2, above: 0 }));
		sim.announce(3, "pid/show", Some(winner));
		quiesce(&mut sim);
		let request = (p("pid/show/hd"), 1);
		let pick = |sim: &RelaySim| sim.router(0).unwrap().pick(&request);
		assert_eq!(pick(&sim), Some(sim.id(1)));
		sim.close(0, 1);
		let router = sim.router(0).unwrap();
		assert!(!router.shown()[&(1, p("pid/show"))].available);
		assert_eq!(pick(&sim), None);
		assert_eq!(router.step(sim.id(0), &request, None), None);
		quiesce(&mut sim);
		assert_eq!(pick(&sim), Some(sim.id(0)));
	}
}

/// Vary the interleaving of FIFO sessions before draining the remaining rounds.
fn scatter(sim: &mut RelaySim, rng: &mut Rng) {
	for _ in 0..rng.below(40) {
		let ready = sim.ready();
		if ready.is_empty() {
			break;
		}
		let ((from, to), _) = rng.pick(&ready);
		sim.deliver(from, to);
		if rng.one_in(2) {
			sim.flush();
		}
	}
}

fn replay(seed: u64) {
	eprintln!("Replay with MOQ_ROUTE_SEED={seed} MOQ_ROUTE_CASES=1");
	let mut rng = Rng(seed ^ 0x6d6f_7100_0000_0001);
	let relays = 4 + rng.below(4) as usize;
	let [broad, left, right, clamped, other] = std::array::from_fn(|i| relays + i);
	let nodes = other + 1;
	// Every relay watches pid, even if discovery later becomes lazy.
	// Viewer links are outside the graph used to compute publisher distances.
	let mut sim = RelaySim::new(nodes + relays, relay::debounce(HOP));
	for a in 0..relays {
		let viewer = nodes + a;
		sim.client(viewer);
		sim.link(viewer, a, 1, Tie::Peer);
		sim.ask(viewer, a, "pid");
		for b in a + 1..relays {
			if b == a + 1 || (a == 0 && b == relays - 1) || rng.one_in(3) {
				sim.link(a, b, 1 + rng.below(8), Tie::Peer);
			}
		}
	}
	for (publisher, home) in [
		(broad, 0),
		(left, 1),
		(right, relays - 1),
		(clamped, relays - 2),
		(other, 0),
	] {
		sim.client(publisher);
		sim.publish(publisher, if publisher == other { 2 } else { 1 });
		sim.link(publisher, home, 1 + rng.below(4), Tie::Peer);
	}
	// Changing the number of messages must not change the price of a reopened link.
	let mut schedule = Rng(rng.0 ^ 0x5eed);
	let settle = |sim: &mut RelaySim, rng: &mut Rng| {
		scatter(sim, rng);
		quiesce(sim);
		check(sim, relays, nodes);
	};
	let exact = |epoch| Some(Attr { epoch, above: 0 });
	sim.announce(broad, "pid", exact(9));
	sim.announce(left, "pid/show", exact(1));
	sim.announce(right, "pid/show", exact(1));
	sim.announce(other, "pid/show", exact(8));
	settle(&mut sim, &mut schedule);

	// A copy of pid/show clamped to hd competes only under hd. An exact claim
	// there wins even over a newer run of the broader prefix.
	sim.announce(clamped, "pid/show/hd", Some(Attr { epoch: 2, above: 1 }));
	settle(&mut sim, &mut schedule);
	sim.announce(left, "pid/show/hd", exact(1));
	sim.announce(right, "pid/show", exact(3));
	settle(&mut sim, &mut schedule);

	// Cut the ring while a withdrawal is travelling, then change the claims on
	// both sides. Rejoin over newly priced links with those changes in flight.
	sim.claim(left, "pid/show/hd", false);
	scatter(&mut sim, &mut schedule);
	let cut: Vec<_> = sim
		.up()
		.iter()
		.copied()
		.filter(|&(a, b)| a < relays / 2 && b >= relays / 2 && b < relays)
		.collect();
	for &(a, b) in &cut {
		sim.close(a, b);
	}
	settle(&mut sim, &mut schedule);
	sim.announce(left, "pid/show", exact(4));
	sim.claim(right, "pid/show", false);
	scatter(&mut sim, &mut schedule);
	for (a, b) in cut {
		sim.link(a, b, 1 + rng.below(8), Tie::Peer);
	}
	settle(&mut sim, &mut schedule);
	sim.claim(left, "pid/show", false);
	sim.claim(clamped, "pid/show/hd", false);
	settle(&mut sim, &mut schedule);
	sim.claim(broad, "pid", false);
	settle(&mut sim, &mut schedule);
}

#[test]
fn prefix_anycast_matches_the_graph() {
	for seed in 0..8 {
		replay(seed);
	}
}

#[test]
#[ignore = "fresh seeds nightly via just test route-sweep"]
fn sweep_prefix_anycast() {
	let setting = |name: &str, default| std::env::var(name).map_or(default, |s| s.parse::<u64>().expect(name));
	let first = setting("MOQ_ROUTE_SEED", 0);
	let cases = setting("MOQ_ROUTE_CASES", 500);
	assert!(cases > 0, "MOQ_ROUTE_CASES must be positive");
	for seed in first..first.checked_add(cases).expect("seed range overflow") {
		replay(seed);
	}
}

/// Relay 2 can reach 0 directly or via 1. Its preference may hide the cheap
/// path from 3, where *every* path starts at priority zero and thus ties on
/// priority. Measure that gap without requiring any particular export policy.
#[test]
#[ignore = "a benchmark; run nightly by just test route-bench"]
fn benchmark_anycast_priority() {
	println!("direct_priority,direct_cost,chosen_cost,cheapest_cost");
	for priority in [5, 10] {
		for cost in [1, 5, 100] {
			let mut sim = RelaySim::new(8, relay::debounce(HOP));
			sim.priced(0, 2, (cost, priority), Tie::Peer);
			sim.priced(0, 1, (1, 5), Tie::Peer);
			sim.priced(1, 2, (1, 5), Tie::Peer);
			sim.link(2, 3, 1, Tie::Peer);
			sim.link(4, 3, 10, Tie::Peer);
			sim.client(7);
			sim.link(7, 3, 1, Tie::Peer);
			sim.ask(7, 3, "pid");
			for (publisher, home) in [(5, 0), (6, 4)] {
				sim.client(publisher);
				sim.publish(publisher, 1);
				sim.link(publisher, home, 1, Tie::Peer);
				sim.claim(publisher, "pid", true);
			}
			quiesce(&mut sim);
			let (_, _, chosen) = served(&sim, 3, &p("pid/show"), 1).expect("a live publisher");
			let cheapest = distances(&sim, 5, 7)[3][5..].iter().flatten().min().copied().unwrap();
			println!("{priority},{cost},{chosen},{cheapest}");
		}
	}
}

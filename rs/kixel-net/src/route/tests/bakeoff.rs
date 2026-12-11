//! The bake-off's meshes and failure schedules: every arm builds the same [`Mesh`],
//! sees the same failure at the same instant, and is measured by the same [`Lab`]:
//! messages, hops of delay until every relay's request reaches its publisher for good,
//! the relay-rounds a reader went unfed meanwhile, loops among selected routes, and
//! what readers were shown.

use std::collections::BTreeSet;

use super::compare::*;
use super::multi::Tie;
use super::*;

/// How long a silent death takes its neighbours to notice, in hops of delay: an idle
/// timeout of 3 s.
pub(super) const IDLE: usize = 120;

/// A mesh to measure.
pub(super) struct Shape {
	pub name: &'static str,
	pub mesh: Mesh,
}

fn pair(a: Node, b: Node) -> (Node, Node) {
	(a.min(b), a.max(b))
}

/// Publishers spread over `relays`, the first on the first.
fn spread(relays: &[Node], publishers: usize) -> Vec<Node> {
	(0..publishers).map(|index| relays[index * 7 % relays.len()]).collect()
}

/// CDN tiers: two cores per region, each region's cores linked to each other and
/// to both cores of the regions beside it, and every edge on both of its region's
/// cores, which it marks as upstream. Edges of one region peer when `peered`.
/// Publishers join edges.
pub(super) fn tiers(regions: usize, edges: usize, peered: bool, publishers: usize) -> Mesh {
	let core = |region: usize, side: usize| 2 * (region % regions) + side;
	let edge = |region: usize, index: usize| 2 * regions + region * edges + index;
	let mut links = BTreeSet::new();
	let mut ties = BTreeMap::new();
	for region in 0..regions {
		links.insert(pair(core(region, 0), core(region, 1)));
		if regions > 1 {
			for (a, b) in [(0, 0), (0, 1), (1, 0), (1, 1)] {
				links.insert(pair(core(region, a), core(region + 1, b)));
			}
		}
		for index in 0..edges {
			for side in 0..2 {
				// Cores come first, so the pair already orders the edge second.
				links.insert((core(region, side), edge(region, index)));
				ties.insert((edge(region, index), core(region, side)), Tie::Up);
			}
			for other in index + 1..edges {
				if peered {
					links.insert((edge(region, index), edge(region, other)));
				}
			}
		}
	}
	let all: Vec<Node> = (0..regions * edges).map(|index| 2 * regions + index).collect();
	Mesh {
		relays: 2 * regions + regions * edges,
		links: links.into_iter().map(|(a, b)| (a, b, 1)).collect(),
		ties,
		homes: spread(&all, publishers),
		claims: 1,
	}
}

/// A ring with a chord from every relay at each power of two: log N of them.
pub(super) fn chords(relays: usize, publishers: usize) -> Mesh {
	let mut links = BTreeSet::new();
	let mut step = 1;
	while step <= relays / 2 {
		for a in 0..relays {
			links.insert(pair(a, (a + step) % relays));
		}
		step *= 2;
	}
	Mesh {
		relays,
		links: links
			.into_iter()
			.filter(|(a, b)| a != b)
			.map(|(a, b)| (a, b, 1))
			.collect(),
		ties: BTreeMap::new(),
		homes: spread(&(0..relays).collect::<Vec<_>>(), publishers),
		claims: 1,
	}
}

fn sparse(relays: usize, publishers: usize, rng: &mut XorShift) -> Mesh {
	Mesh {
		homes: spread(&(0..relays).collect::<Vec<_>>(), publishers),
		claims: 1,
		..Mesh::sparse(relays, rng)
	}
}

pub(super) fn clique(relays: usize, publishers: usize) -> Mesh {
	Mesh {
		homes: spread(&(0..relays).collect::<Vec<_>>(), publishers),
		claims: 1,
		..Mesh::clique(relays, 1)
	}
}

/// A chorded ring of `core` relays with `leaves` more, each on two of them and
/// marking both links, like a relay on a camera. Publishers join leaves.
fn leafy(core: usize, leaves: usize, publishers: usize) -> Mesh {
	let mut mesh = chords(core, 1);
	for leaf in 0..leaves {
		for at in [leaf * 3 % core, (leaf * 3 + core / 2) % core] {
			mesh.links.push((at, core + leaf, 1));
			mesh.ties.insert((core + leaf, at), Tie::Up);
		}
	}
	mesh.relays = core + leaves;
	mesh.homes = spread(&(core..core + leaves).collect::<Vec<_>>(), publishers);
	mesh
}

/// `count` chorded rings of `size` relays, each joined to the next by `joins`
/// scoped links, and the last to the first when `ring`. Publishers join the first.
/// `None` when a mesh of `size` has no room for its gateways.
fn joined(count: usize, size: usize, joins: usize, ring: bool, publishers: usize) -> Option<Mesh> {
	// A mesh that is both entered and left, any but the ends of a chain, leaves by
	// relays past the ones it is entered by, so a claim crosses it between grants.
	let through = ring || count > 2;
	let exit = match through {
		true => (size / 2).max(1 + joins),
		false => size / 2,
	};
	if size < 2 || exit + joins > size {
		return None;
	}
	let one = chords(size, 1);
	let mut mesh = Mesh {
		relays: count * size,
		links: Vec::new(),
		ties: BTreeMap::new(),
		homes: spread(&(0..size).collect::<Vec<_>>(), publishers),
		claims: 1,
	};
	for at in 0..count {
		(mesh.links).extend(
			one.links
				.iter()
				.map(|&(a, b, cost)| (at * size + a, at * size + b, cost)),
		);
		if at + 1 == count && !(ring && count > 2) {
			continue;
		}
		let next = (at + 1) % count;
		for join in 0..joins {
			let (a, b) = (at * size + exit + join, next * size + 1 + join);
			mesh.links.push((a, b, 1));
			mesh.ties.insert((a, b), Tie::Scoped);
		}
	}
	Some(mesh)
}

/// Every shape, at about `relays` relays each.
pub(super) fn shapes(relays: usize, publishers: usize) -> Vec<Shape> {
	let mut rng = XorShift(0x6d6f_7100 + relays as u64);
	let open = |name, mesh| Shape { name, mesh };
	let grants = |name, mesh: Option<Mesh>| mesh.map(|mesh| Shape { name, mesh });
	let (regions, edges) = match relays {
		..12 => (2, 2),
		12..24 => (3, 3),
		24..48 => (4, 6),
		_ => (6, 8),
	};
	let mut shapes = vec![
		open("tiers", tiers(regions, edges, true, publishers)),
		open("tiers_unpeered", tiers(regions, edges, false, publishers)),
		open("chords", chords(relays, publishers)),
		open("sparse", sparse(relays, publishers, &mut rng)),
		open("clique", clique(relays, publishers)),
		open("leaves", leafy(relays / 2, relays - relays / 2, publishers)),
	];
	// A mesh too small for its gateways is left out.
	shapes.extend(
		[
			grants("two_meshes_one_grant", joined(2, relays / 2, 1, false, publishers)),
			grants("two_meshes_two_grants", joined(2, relays / 2, 2, false, publishers)),
			grants("three_meshes_chain", joined(3, relays / 3, 1, false, publishers)),
			grants("three_meshes_ring", joined(3, relays / 3, 1, true, publishers)),
		]
		.into_iter()
		.flatten(),
	);
	shapes
}

/// The failures measured, each from a settled mesh.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Failure {
	/// A link relays route over closes cleanly, and every relay still has a path.
	Close,
	/// It returns.
	Reopen,
	/// It closes and reopens eight times, a hop of delay apart: faster than any timer.
	Flap,
	/// It and a link sharing no relay with it close at the same instant.
	Twin,
	/// Every link between the far half of the mesh and the publisher's half closes.
	Partition,
	/// They return.
	Heal,
	/// The relay the most others route through dies, noticed a hop of delay apart.
	Death,
	/// It restarts.
	Restart,
	/// The same death, noticed over an idle timeout.
	SlowDeath,
	/// The relay with the most neighbours dies, noticed over an idle timeout.
	HubDeath,
	/// A publisher on two relays loses the session to one.
	LoseOne,
	/// Then to the other.
	LoseBoth,
	/// A publisher's session closes and it joins a neighbouring relay at once.
	Move,
	/// The relay the most others route through sends GOAWAY.
	Goaway,
	/// Then closes every session.
	Drained,
	/// The publisher's own relay dies.
	Home,
	/// The publisher's session closes.
	Leave,
}

impl Failure {
	pub fn as_str(self) -> &'static str {
		match self {
			Self::Close => "link_closes",
			Self::Reopen => "link_reopens",
			Self::Flap => "link_flaps",
			Self::Twin => "two_links_close_at_once",
			Self::Partition => "partition",
			Self::Heal => "partition_heals",
			Self::Death => "transit_dies",
			Self::Restart => "transit_restarts",
			Self::SlowDeath => "transit_dies_slowly",
			Self::HubDeath => "hub_dies_slowly",
			Self::LoseOne => "two_homes_lose_one",
			Self::LoseBoth => "two_homes_lose_both",
			Self::Move => "publisher_moves",
			Self::Goaway => "transit_goaway",
			Self::Drained => "transit_drained",
			Self::Home => "home_dies",
			Self::Leave => "publisher_leaves",
		}
	}
}

/// What one failure cost and showed.
#[derive(Clone, Debug)]
pub(super) struct Row {
	pub cost: Cost,
	pub faults: Faults,
	/// Dead hops and draining nodes left once it settled.
	pub pending: usize,
	/// The hops every relay's request crosses once it settled, summed.
	pub hops: usize,
	/// Whether every relay with a path routed to its publisher once it settled.
	pub right: Result<(), String>,
	/// Per publisher and relay, the nodes its request visits once it settled, and
	/// whether it reached the publisher.
	pub answers: Vec<Vec<Option<Chased>>>,
}

/// The nodes a request visits, and whether it reached its publisher.
pub(super) type Chased = (Vec<Node>, bool);

fn observe(lab: &mut Lab, change: &dyn Fn(&mut Lab)) -> Row {
	let before = lab.net.faults();
	let cost = lab.measure(change);
	let after = lab.net.faults();
	Row {
		cost,
		faults: Faults {
			false_ends: after.false_ends - before.false_ends,
			revivals: after.revivals - before.revivals,
		},
		pending: lab.net.held().pending,
		hops: lab.hops(),
		right: match cost.settled {
			true => lab.check(),
			false => Err("never settled".into()),
		},
		answers: (0..lab.mesh.homes.len())
			.map(|index| {
				let (_, id) = lab.mesh.publisher(index);
				(0..lab.mesh.relays).map(|relay| lab.net.chase(relay, id)).collect()
			})
			.collect(),
	}
}

/// The relay the most others route through toward the first publisher, its own aside.
pub(super) fn transit(mesh: &Mesh, tree: &[Option<Node>]) -> Option<Node> {
	let mut through = vec![0; mesh.relays];
	for relay in 0..mesh.relays {
		let mut at = relay;
		while let Some(next) = tree[at] {
			through[next] += 1;
			at = next;
		}
	}
	(0..mesh.relays)
		.filter(|relay| !mesh.homes.contains(relay) && through[*relay] > 0)
		.max_by_key(|&relay| (through[relay], std::cmp::Reverse(relay)))
}

/// How far each relay is from the first publisher's along the cheapest-path tree.
fn depths(tree: &[Option<Node>]) -> Vec<usize> {
	(0..tree.len())
		.map(|relay| std::iter::successors(tree[relay], |&at| tree[at]).count())
		.collect()
}

/// Run every failure on `mesh` under `arm`, each from a settled mesh.
pub(super) fn fail(arm: Arm, mesh: &Mesh, coarse: bool) -> Vec<(Failure, Row)> {
	fail_only(arm, mesh, coarse, None)
}

/// Run only the requested subset of failures (or all when `only` is `None`), skipping
/// unrelated scenario groups while keeping prerequisite steps (such as Goaway before Drained).
pub(super) fn fail_only(arm: Arm, mesh: &Mesh, coarse: bool, only: Option<&[Failure]>) -> Vec<(Failure, Row)> {
	let want = |f: Failure| only.is_none_or(|set| set.contains(&f));
	let want_any = |fs: &[Failure]| fs.iter().copied().any(want);
	let tree = mesh.tree();
	let depth = depths(&tree);
	let fresh = || {
		let mut lab = Lab::new(arm, mesh);
		lab.coarse = coarse;
		lab
	};
	let mut out = Vec::new();
	let (node, _) = mesh.publisher(0);
	let home = mesh.homes[0];
	let degree = |relay: Node| mesh.links.iter().filter(|&&(a, b, _)| a == relay || b == relay).count();

	if want_any(&[Failure::Close, Failure::Reopen, Failure::Flap, Failure::Twin]) {
		let mut lab = fresh();
		if let Some((a, b)) = lab.tree_link(0, true, &tree) {
			out.push((Failure::Close, observe(&mut lab, &|lab| lab.cut(a, b))));
			if want_any(&[Failure::Reopen, Failure::Flap, Failure::Twin]) {
				out.push((Failure::Reopen, observe(&mut lab, &|lab| lab.mend(a, b))));
			}
			if want_any(&[Failure::Flap, Failure::Twin]) {
				let flap = observe(&mut lab, &|lab| {
					for _ in 0..8 {
						lab.cut(a, b);
						lab.pass(1);
						lab.mend(a, b);
						lab.pass(1);
					}
				});
				out.push((Failure::Flap, flap));
			}
			if want(Failure::Twin) {
				// The link farthest from the publisher that shares no relay with the first.
				let other = (mesh.links.iter())
					.filter(|&&(c, d, _)| ![c, d].contains(&a) && ![c, d].contains(&b) && ![c, d].contains(&home))
					.max_by_key(|&&(c, d, _)| (depth[c] + depth[d], c, d));
				if let Some(&(c, d, _)) = other {
					let twin = observe(&mut lab, &|lab| {
						lab.cut(a, b);
						lab.cut(c, d);
					});
					out.push((Failure::Twin, twin));
				}
			}
		}
	}

	if want_any(&[Failure::Partition, Failure::Heal]) {
		// The half of the relays farthest from the publisher lose every link to the rest.
		let mut far: Vec<Node> = (0..mesh.relays).filter(|&relay| relay != home).collect();
		far.sort_by_key(|&relay| (std::cmp::Reverse(depth[relay]), relay));
		let far: BTreeSet<Node> = far.into_iter().take(mesh.relays / 2).collect();
		let crossing: Vec<(Node, Node)> = (mesh.links.iter())
			.filter(|&&(a, b, _)| far.contains(&a) != far.contains(&b))
			.map(|&(a, b, _)| (a, b))
			.collect();
		let mut lab = fresh();
		let partition = observe(&mut lab, &|lab| {
			for &(a, b) in &crossing {
				lab.cut(a, b);
			}
		});
		out.push((Failure::Partition, partition));
		if want(Failure::Heal) {
			let heal = observe(&mut lab, &|lab| {
				for &(a, b) in &crossing {
					lab.mend(a, b);
				}
			});
			out.push((Failure::Heal, heal));
		}
	}

	let transit = transit(mesh, &tree);
	if let Some(relay) = transit {
		if want_any(&[Failure::Death, Failure::Restart]) {
			let mut lab = fresh();
			out.push((Failure::Death, observe(&mut lab, &|lab| lab.crash(relay))));
			if want(Failure::Restart) {
				out.push((Failure::Restart, observe(&mut lab, &|lab| lab.revive(relay))));
			}
		}
		if want(Failure::SlowDeath) {
			let mut lab = fresh();
			let slow = observe(&mut lab, &|lab| lab.crash_over(relay, IDLE));
			out.push((Failure::SlowDeath, slow));
		}
		if want_any(&[Failure::Goaway, Failure::Drained]) {
			let mut lab = fresh();
			out.push((Failure::Goaway, observe(&mut lab, &|lab| lab.net.goaway(relay))));
			if want(Failure::Drained) {
				let drained = observe(&mut lab, &|lab| {
					for peer in lab.links_of(relay) {
						lab.cut(relay, peer);
					}
				});
				out.push((Failure::Drained, drained));
			}
		}
	}
	if want(Failure::HubDeath) {
		let hub = (0..mesh.relays)
			.filter(|relay| !mesh.homes.contains(relay) && Some(*relay) != transit)
			.max_by_key(|&relay| (degree(relay), std::cmp::Reverse(relay)));
		if let Some(relay) = hub {
			let mut lab = fresh();
			let slow = observe(&mut lab, &|lab| lab.crash_over(relay, IDLE));
			out.push((Failure::HubDeath, slow));
		}
	}

	if want_any(&[Failure::LoseOne, Failure::LoseBoth]) {
		// A second home as far from the first as the mesh allows.
		let second = (0..mesh.relays)
			.filter(|&relay| relay != home)
			.max_by_key(|&relay| (depth[relay], std::cmp::Reverse(relay)))
			.expect("two relays");
		let mut lab = fresh();
		lab.attach(node, second);
		assert!(lab.settle());
		out.push((Failure::LoseOne, observe(&mut lab, &|lab| lab.cut(node, home))));
		if want(Failure::LoseBoth) {
			out.push((Failure::LoseBoth, observe(&mut lab, &|lab| lab.cut(node, second))));
		}
	}

	if want(Failure::Move) {
		let next = (mesh.links.iter()).find_map(|&(a, b, _)| match home {
			_ if a == home => Some(b),
			_ if b == home => Some(a),
			_ => None,
		});
		if let Some(next) = next {
			let mut lab = fresh();
			let moved = observe(&mut lab, &|lab| {
				lab.cut(node, home);
				lab.attach(node, next);
			});
			out.push((Failure::Move, moved));
		}
	}

	if want(Failure::Leave) {
		let mut lab = fresh();
		out.push((Failure::Leave, observe(&mut lab, &|lab| lab.cut(node, home))));
	}
	if want(Failure::Home) {
		let mut lab = fresh();
		out.push((Failure::Home, observe(&mut lab, &|lab| lab.crash(home))));
	}
	out
}

/// Every failure on every shape under `arm`: it settles, every relay with a path
/// routes to its publisher, no reader sees an end the publisher never made or a
/// life it had seen end, and, the readers' debounce outlasting the hunting, a failure
/// that brings nothing back never shows a reader a claim start again. On three meshes
/// in a ring that includes the chain stopping a claim circling: once the publisher
/// leaves, every relay lets go.
pub(super) fn carries(arm: Arm, relays: usize) {
	for shape in shapes(relays, 2) {
		for (failure, row) in fail(arm, &shape.mesh, relays > 16) {
			let case = format!("{}: {} on {}", arm.name(), failure.as_str(), shape.name);
			assert_eq!(row.right, Ok(()), "{case}");
			assert_eq!(row.faults, Faults::default(), "{case}");
			// A relay that sent GOAWAY stays named while routes cross it.
			if failure != Failure::Goaway {
				assert_eq!(row.pending, 0, "{case}");
			}
			if !matches!(failure, Failure::Heal | Failure::Restart) {
				assert_eq!(row.cost.sent.starts, 0, "{case}: a reader saw a claim start again");
			}
		}
	}
}

/// With routes only to relays that announce, a publisher leaving still changes no
/// route, since its relay's route stands, but one arriving at a relay that never
/// announced starts that relay's route at every node. Across a scoped grant a
/// leaving claim can do the same: a gateway that hears the other mesh's echo of it
/// for a moment announces it again, its first claim.
#[test]
fn a_first_claim_starts_a_route() {
	let (mut echoed, mut started) = (0, 0);
	for shape in shapes(9, 2) {
		let scoped = shape.mesh.ties.values().any(|tie| *tie == Tie::Scoped);
		for (failure, row) in fail(Arm::RELAY, &shape.mesh, false) {
			let case = format!("{} on {}", failure.as_str(), shape.name);
			match failure {
				Failure::Leave | Failure::LoseOne | Failure::LoseBoth if scoped => echoed += row.cost.sent.msgs,
				Failure::Leave | Failure::LoseOne | Failure::LoseBoth => {
					assert_eq!(row.cost.sent.msgs, 0, "{case}")
				}
				// Unless the relay it moves to has announced before.
				Failure::Move => started += row.cost.sent.msgs,
				_ => {}
			}
		}
	}
	assert!(started > 0, "no move started a route");
	assert!(echoed > 0, "no gateway announced an echo");
}

/// A relay with nothing to announce costs no route anywhere: the routes a mesh
/// holds follow the relays that announce, not the relays.
#[test]
fn a_relay_with_no_claim_offers_no_route() {
	let held = |arm: Arm, publishers: usize| {
		let lab = Lab::new(arm, &tiers(3, 3, true, publishers));
		lab.net.held()
	};
	for publishers in [1, 2, 9] {
		// The prototype as tuned offers a route to every relay.
		let all = held(Arm::TUNED, publishers);
		let lean = held(Arm::RELAY, publishers);
		assert!(
			lean.offers * 15 <= all.offers * publishers.min(9) + all.offers,
			"{publishers} publishers: {all:?} {lean:?}"
		);
	}
}

/// A failure costs route messages per forwarding node, never per publisher behind it.
/// Every relay a publisher joins is one, so it is measured with the same relays
/// behind more publishers.
#[test]
fn a_failure_costs_the_same_with_more_publishers() {
	let cost = |mesh: &Mesh| {
		let rows = fail_only(Arm::RELAY, mesh, false, Some(&[Failure::Close, Failure::Partition]));
		let of = |failure: Failure| {
			rows.iter()
				.find(|(found, _)| *found == failure)
				.map(|(_, row)| row.cost.sent.msgs)
		};
		(of(Failure::Close), of(Failure::Partition))
	};
	let few = tiers(3, 3, true, 3);
	let many = Mesh {
		homes: few.homes.iter().cycle().take(12).copied().collect(),
		..few.clone()
	};
	assert_eq!(cost(&few), cost(&many));
}

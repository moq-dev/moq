//! Every order in which [`RelaySim`] can deliver, flush a router, let a reader's debounce
//! run out, change a claim, and open or close a link on a small mesh, searched by klaw
//! on [`relay::Router`].
//!
//! A router reads any burst before it answers, so flushing one is a step of its own and
//! every batching is an order. The interest exchange that opens a session crosses as the
//! router flushes, as [`RelaySim`] carries it. A state is the whole [`RelaySim`],
//! keyed without traffic counters and logs, with each reader deadline by how far
//! off it is. A broken property prints the path to it as [`RelaySim`] calls.
//!
//! The properties: no reader sees an end its publisher never made (NoFalseEnd) or a life
//! it saw end start again (NoRevival); every copy of a forwarding node's claims at a floor
//! is that node's claims at that revision (Truthful); messages per change stay within a
//! budget per link and forwarding node (Budget); and once nothing is in flight, nothing
//! waits to flush, and no debounce runs, each relay shows exactly the claims a path of
//! open sessions carries, every request reaches its publisher, every route leads to its
//! forwarding node, and nothing about a closed session is left (QuietIsSettled). Requests
//! name an origin and must stop even when selected routes temporarily loop.

use std::{
	collections::{BTreeSet, VecDeque},
	fmt,
	hash::{Hash, Hasher},
	panic::{AssertUnwindSafe, catch_unwind},
};

use crate::route::relay;
use klaw::{Disabled, Fair, Fairness, Machine, Property};

use super::multi::Tie;
use super::multicast::RelaySim;
use super::*;

/// How far the search may go.
#[derive(Clone, Debug)]
struct Bounds {
	/// The paths the publisher may claim at, each life a new Identity.
	claims: &'static [&'static str],
	/// Claims announced or withdrawn.
	changes: u32,
	/// Links opened or closed.
	flaps: u32,
}

/// One step of a path, printed as the [`RelaySim`] call that replays it.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Step {
	Deliver(Node, Node),
	Flush(Node),
	Fire(Node),
	Announce(&'static str, Id),
	Withdraw(&'static str),
	Open(Node, Node),
	Close(Node, Node),
}

impl fmt::Debug for Step {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Deliver(from, to) => write!(f, "sim.deliver({from}, {to});"),
			Self::Flush(node) => write!(f, "sim.flush_node({node});"),
			Self::Fire(node) => write!(f, "sim.fire({node});"),
			Self::Announce(claim, id) => write!(f, "sim.publish(P, {id}); sim.claim(P, {claim:?}, true);"),
			Self::Withdraw(claim) => write!(f, "sim.claim(P, {claim:?}, false);"),
			Self::Open(a, b) => write!(f, "sim.open({a}, {b});"),
			Self::Close(a, b) => write!(f, "sim.close({a}, {b});"),
		}
	}
}

/// The mesh a search starts from: relays, one publisher, and the links that may flap.
struct Mesh {
	sim: RelaySim,
	relays: usize,
	publisher: Node,
	links: Vec<(Node, Node)>,
	/// The Identity the publisher's next claim serves.
	next: Id,
}

/// A searched state: the [`RelaySim`], and what the properties and bounds remember.
#[derive(Clone)]
struct World<'a> {
	search: &'a Search<'a>,
	sim: RelaySim,
	changes: u32,
	flaps: u32,
	next: Id,
	/// The broadcasts each reader saw end, and how many times it had forgotten each then.
	ended: BTreeSet<(Node, Path, Id, u32)>,
	/// Messages sent since the network was last quiet.
	burst: usize,
	/// External changes since the network was last quiet.
	churn: usize,
}

impl World<'_> {
	fn key(&self) -> impl Eq + Hash + '_ {
		(
			self.sim.model_state(),
			self.changes,
			self.flaps,
			self.next,
			&self.ended,
			self.burst,
			self.churn,
		)
	}

	fn queued(&self) -> usize {
		self.sim.ready().iter().map(|(_, count)| count).sum()
	}

	/// Every reader connected to a live publisher can see and reach its current claim.
	fn delivered(&self) -> bool {
		let sim = &self.sim;
		let reachable = self.search.reach(sim, &[self.search.publisher]);
		sim.claims(self.search.publisher).iter().all(|((path, id), item)| {
			reachable
				.iter()
				.filter_map(|&n| sim.router(n).map(|r| (n, r)))
				.all(|(n, r)| {
					r.shown()
						.get(&(*id, path.clone()))
						.is_some_and(|s| s.available && s.item == *item)
						&& sim.chase(n, *id, path).is_some_and(|(_, reached)| reached)
				})
		})
	}

	/// Trace the selected graph even during churn. Unlike a request, each
	/// selection is made without knowing which neighbour asked.
	fn loops(&self) -> bool {
		(0..self.search.relays).any(|start| {
			let router = self.sim.router(start).unwrap();
			router.routes().into_iter().any(|origin| {
				let mut at = start;
				for _ in 0..self.search.relays {
					let Some((next, _)) = self.sim.router(at).unwrap().best(origin) else {
						return false;
					};
					at = next;
					if at == start {
						return true;
					}
				}
				false
			})
		})
	}

	fn settled(&self) -> bool {
		self.search.quiet(&self.sim)
	}
}

impl PartialEq for World<'_> {
	fn eq(&self, other: &Self) -> bool {
		self.key() == other.key()
	}
}

impl Eq for World<'_> {}

impl Hash for World<'_> {
	fn hash<H: Hasher>(&self, state: &mut H) {
		self.key().hash(state);
	}
}

impl fmt::Debug for World<'_> {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(
			f,
			"{} queued, {} sent for {} changes",
			self.queued(),
			self.burst,
			self.churn
		)
	}
}

impl Machine for World<'_> {
	type Event = Step;

	fn step(&self, step: Step, cx: &mut klaw::Step<'_, Self>) -> Result<(), Disabled> {
		if let Err((rule, why)) = self.search.apply(cx.mutate(), &step) {
			cx.emit(|| why);
			cx.rule(Err(rule));
		}
		Ok(())
	}

	fn invariant(&self) -> Result<(), &'static str> {
		self.search.check(self).map_err(|(rule, why)| {
			eprintln!("{rule}: {why}");
			rule
		})
	}

	fn events(&self, out: &mut Vec<Step>) {
		self.search.steps(self, out);
	}

	fn quiet(&self) -> Result<(), &'static str> {
		Ok(())
	}
}

impl Fair for World<'_> {
	type Class = Step;

	fn fairness(&self, event: &Step, _: &Self, out: &mut Vec<Fairness<Step>>) {
		match event {
			Step::Deliver(..) | Step::Flush(_) | Step::Fire(_) => out.push(Fairness::Weak(*event)),
			_ => {}
		}
	}
}

struct Search<'a> {
	bounds: &'a Bounds,
	relays: usize,
	publisher: Node,
	links: Vec<(Node, Node)>,
	/// Messages one change may cost: four per direction of each link for every
	/// forwarding node and every claim.
	budget: usize,
}

impl<'a> Search<'a> {
	fn new(mesh: &Mesh, bounds: &'a Bounds) -> Self {
		Self {
			bounds,
			relays: mesh.relays,
			publisher: mesh.publisher,
			links: mesh.links.clone(),
			budget: 4 * (2 * mesh.links.len()) * (mesh.relays + bounds.claims.len()),
		}
	}

	fn start(&self, mut mesh: Mesh) -> World<'_> {
		mesh.sim.events.clear();
		mesh.sim.auto = false;
		World {
			search: self,
			sim: mesh.sim,
			changes: 0,
			flaps: 0,
			next: mesh.next,
			ended: BTreeSet::new(),
			burst: 0,
			churn: 1,
		}
	}

	/// Nothing in flight, nothing waiting to flush, and no debounce running.
	fn quiet(&self, sim: &RelaySim) -> bool {
		sim.ready().is_empty() && (0..self.relays).all(|node| !sim.pending(node)) && sim.timers().is_empty()
	}

	/// Every step enabled in `world`.
	fn steps(&self, world: &World, out: &mut Vec<Step>) {
		let sim = &world.sim;
		out.extend(sim.ready().into_iter().map(|((from, to), _)| Step::Deliver(from, to)));
		out.extend((0..self.relays).filter(|&node| sim.pending(node)).map(Step::Flush));
		out.extend(sim.timers().into_iter().map(Step::Fire));
		if world.changes < self.bounds.changes {
			for &claim in self.bounds.claims {
				match sim.claims(self.publisher).keys().any(|(path, _)| *path == p(claim)) {
					true => out.push(Step::Withdraw(claim)),
					false => out.push(Step::Announce(claim, world.next)),
				}
			}
		}
		if world.flaps < self.bounds.flaps {
			for &(a, b) in &self.links {
				match sim.up().contains(&(a.min(b), a.max(b))) {
					true => out.push(Step::Close(a, b)),
					false => out.push(Step::Open(a, b)),
				}
			}
		}
	}

	/// Take `step` and check every property, catching a router's or the sim's assertion.
	fn apply(&self, world: &mut World, step: &Step) -> Result<(), (&'static str, String)> {
		let quiet = self.quiet(&world.sim);
		let queued = world.queued();
		let taken = catch_unwind(AssertUnwindSafe(|| self.take(world, step)));
		if let Err(panic) = taken {
			let message = (panic.downcast_ref::<String>().cloned())
				.or_else(|| panic.downcast_ref::<&str>().map(|s| s.to_string()))
				.unwrap_or_default();
			return Err(("Panic", message));
		}
		// What this step sent: every queue now, less what was there and stayed.
		let consumed = usize::from(matches!(step, Step::Deliver(..)));
		let sent = (world.queued() + consumed).saturating_sub(queued);
		let external = matches!(
			step,
			Step::Announce(..) | Step::Withdraw(_) | Step::Open(..) | Step::Close(..)
		);
		world.burst = if external && quiet { 0 } else { world.burst } + sent;
		if external {
			world.churn = if quiet { 0 } else { world.churn } + 1;
		}
		for event in std::mem::take(&mut world.sim.events) {
			let (id, path) = event.broadcast;
			match event.kind {
				Kind::End if event.live => {
					let why = format!("node {} saw {path} of {id} end", event.node);
					return Err(("NoFalseEnd", why));
				}
				Kind::End => {
					world.ended.insert((event.node, path, id, event.forgot));
				}
				// Excused once the node forgot it, as `search.rs` excuses the path rule.
				Kind::Start if world.ended.contains(&(event.node, path.clone(), id, event.forgot)) => {
					let why = format!("node {} saw {path} of {id} start again", event.node);
					return Err(("NoRevival", why));
				}
				_ => {}
			}
		}
		Ok(())
	}

	fn take(&self, world: &mut World, step: &Step) {
		let sim = &mut world.sim;
		match *step {
			Step::Deliver(from, to) => assert!(sim.deliver(from, to)),
			Step::Flush(node) => sim.flush_node(node),
			Step::Fire(node) => sim.fire(node),
			Step::Announce(claim, id) => {
				sim.publish(self.publisher, id);
				sim.claim(self.publisher, claim, true);
				world.next += 1;
				world.changes += 1;
			}
			Step::Withdraw(claim) => {
				sim.claim(self.publisher, claim, false);
				world.changes += 1;
			}
			Step::Open(a, b) => {
				sim.open(a, b);
				world.flaps += 1;
			}
			Step::Close(a, b) => {
				sim.close(a, b);
				sim.show();
				world.flaps += 1;
			}
		}
	}

	fn check(&self, world: &World) -> Result<(), (&'static str, String)> {
		let sim = &world.sim;
		self.truthful(sim).map_err(|why| ("Truthful", why))?;
		if world.burst > self.budget * world.churn {
			let why = format!(
				"{} messages for {} changes, over {} each",
				world.burst, world.churn, self.budget
			);
			return Err(("Budget", why));
		}
		// Follow actual named requests, including claims withdrawn upstream but
		// still visible here. A walk longer than this mesh is a forwarding loop.
		for node in 0..self.relays {
			for (id, path) in sim.router(node).unwrap().shown().keys() {
				if let Some((hops, _)) = sim.chase(node, *id, path)
					&& hops.len() > self.relays
				{
					return Err(("BoundedRequest", format!("{node} -> {hops:?}")));
				}
			}
		}
		if world.loops() && self.quiet(sim) {
			return Err(("QuietLoop", "selected next hops form a cycle".into()));
		}
		if self.quiet(sim) {
			self.settled(sim).map_err(|why| ("QuietIsSettled", why))?;
		}
		Ok(())
	}

	/// Every copy a relay holds of a forwarding node's claims is that node's claims at the
	/// copy's floor.
	fn truthful(&self, sim: &RelaySim) -> Result<(), String> {
		for node in 0..self.relays {
			let Some(router) = sim.router(node) else { continue };
			for (origin, floor, items) in router.copies() {
				let truth = sim.truth(origin, floor);
				if truth != Some(items) {
					return Err(format!(
						"node {node} holds {origin:?}'s claims at {floor} as {items:?}, where it announced {truth:?}"
					));
				}
			}
		}
		Ok(())
	}

	/// The relays a path of open sessions joins to `from`, `from` included.
	fn reach(&self, sim: &RelaySim, from: &[Node]) -> BTreeSet<Node> {
		let mut seen: BTreeSet<Node> = from.iter().copied().collect();
		let mut queue: VecDeque<Node> = from.iter().copied().collect();
		while let Some(at) = queue.pop_front() {
			for &(a, b) in sim.up() {
				let next = match at {
					_ if at == a => b,
					_ if at == b => a,
					_ => continue,
				};
				if next < self.relays && seen.insert(next) {
					queue.push_back(next);
				}
			}
		}
		seen
	}

	/// Each relay shows exactly the claims a path of open sessions carries to it, available,
	/// and a request for each reaches the publisher; every route a relay holds leads over
	/// open sessions to its forwarding node, and it holds one to every forwarding node
	/// such a path joins it to; and no relay remembers a closed session or a drain.
	fn settled(&self, sim: &RelaySim) -> Result<(), String> {
		let homes: Vec<Node> = (sim.up().iter())
			.filter_map(|&(a, b)| match self.publisher {
				_ if a == self.publisher => Some(b),
				_ if b == self.publisher => Some(a),
				_ => None,
			})
			.collect();
		let carried = match homes.is_empty() {
			true => BTreeSet::new(),
			false => self.reach(sim, &homes),
		};
		let claims = sim.claims(self.publisher);
		for node in 0..self.relays {
			let router = sim.router(node).expect("a relay");
			for (claim, id) in claims.keys() {
				let shown = router.shown().get(&(*id, claim.clone()));
				match carried.contains(&node) {
					true if shown.is_none_or(|shown| !shown.available) => {
						return Err(format!("node {node} shows {claim} of {id} as {shown:?}"));
					}
					true if sim.chase(node, *id, claim).is_none_or(|(_, reached)| !reached) => {
						return Err(format!("a request for {claim} of {id} from node {node} stops short"));
					}
					_ => {}
				}
			}
			for (id, claim) in router.shown().keys() {
				if !carried.contains(&node) || !claims.contains_key(&(claim.clone(), *id)) {
					return Err(format!("node {node} still shows {claim} of {id}"));
				}
			}
			// Routes: to every forwarding node an open path joins, and over open sessions.
			let joined = self.reach(sim, &[node]);
			for other in (0..self.relays).filter(|&other| other != node) {
				let origin = sim.router(other).expect("a relay").me();
				let announced = sim.router(other).expect("a relay").own().0 > 0;
				let want = announced && joined.contains(&other);
				if router.best(origin).is_some() != want {
					return Err(format!(
						"node {node} {} a route to {origin:?}",
						if want { "lacks" } else { "holds" }
					));
				}
				if want {
					let (mut at, mut hops) = (node, 0);
					while at != other {
						let Some((via, _)) = sim.router(at).and_then(|router| router.best(origin)) else {
							return Err(format!("node {node}'s route to {origin:?} stops at {at}"));
						};
						if !sim.up().contains(&(at.min(via), at.max(via))) || hops > self.relays {
							return Err(format!("node {node}'s route to {origin:?} breaks at {at}"));
						}
						(at, hops) = (via, hops + 1);
					}
				}
			}
			for origin in router.routes() {
				let current = (0..self.relays).any(|other| {
					let router = sim.router(other).expect("a relay");
					router.me() == origin || router.me_marked() == origin
				});
				if !current {
					return Err(format!("node {node} holds a route to {origin:?}, which is gone"));
				}
			}
			let kept = router.kept();
			if kept.pending > 0 {
				return Err(format!("node {node} still remembers {kept:?}"));
			}
		}
		Ok(())
	}
}

/// Three relays in a triangle with a publisher on relay 0, every session open and its
/// interest exchanged, the publisher's first claim in flight. Every link may flap.
fn triangle() -> Mesh {
	let mut mesh = unanswered();
	settle(&mut mesh.sim);
	mesh.sim.claim(mesh.publisher, "x", true);
	mesh
}

/// The triangle with every session just opened and nothing flushed.
fn unanswered() -> Mesh {
	let mut sim = RelaySim::new(4, relay::debounce(HOP));
	sim.client(3);
	sim.publish(3, 100);
	sim.auto = false;
	for (a, b) in [(0, 1), (0, 2), (1, 2)] {
		sim.link(a, b, 1, Tie::Peer);
	}
	sim.link(3, 0, 1, Tie::Peer);
	Mesh {
		sim,
		relays: 3,
		publisher: 3,
		links: vec![(0, 1), (0, 2), (1, 2), (3, 0)],
		next: 101,
	}
}

/// Relay 1 behind relay 0 and its publisher, relays 2 and 3 behind relay 1, and relay 4
/// behind both, everything settled: relay 4 hears two routes through the link from 0 to 1,
/// so whichever neighbour names it closed first, the other's route still names it. That
/// link may close.
fn diamond() -> Mesh {
	let mut sim = RelaySim::new(6, relay::debounce(HOP));
	sim.client(5);
	sim.publish(5, 100);
	sim.auto = false;
	for (a, b) in [(0, 1), (1, 2), (1, 3), (2, 4), (3, 4)] {
		sim.link(a, b, 1, Tie::Peer);
	}
	sim.link(5, 0, 1, Tie::Peer);
	sim.claim(5, "x", true);
	settle(&mut sim);
	Mesh {
		sim,
		relays: 5,
		publisher: 5,
		links: vec![(0, 1)],
		next: 101,
	}
}

/// Flush and deliver until nothing is in flight.
fn settle(sim: &mut RelaySim) {
	loop {
		sim.flush();
		let ready = sim.ready();
		if ready.is_empty() {
			return;
		}
		for ((from, to), _) in ready {
			while sim.deliver(from, to) {}
		}
	}
}

/// One claim change and one flap.
const ONE: Bounds = Bounds {
	claims: &["x"],
	changes: 1,
	flaps: 1,
};

fn run(mesh: Mesh, bounds: &Bounds) {
	let search = Search::new(&mesh, bounds);
	verify(klaw::checker(search.start(mesh)));
}

fn verify<'a>(checker: klaw::Checker<'a, World<'a>>) -> klaw::Report<'a, World<'a>> {
	// No fairness on churn: it can stop at any prefix, even before the first change.
	let report = checker
		// Keeping each world to match it exactly takes four times the memory, and half as much
		// CPU again.
		.fingerprint()
		.live(&[
			Property::settles("Settles", World::settled),
			Property::settles("Delivered", World::delivered),
		])
		.unwrap();
	eprintln!("{:?}", report.stats);
	report
}

/// The triangle from its publisher's first claim, in the merge gate.
#[test]
#[cfg_attr(miri, ignore = "searches thousands of states")]
fn every_order_on_a_triangle_keeps_the_multicast_rules() {
	run(triangle(), &ONE);
}

/// The diamond's shared link closing, with one claim change: the dead hop a relay keeps
/// for a route that still names it, until that route goes.
#[test]
#[cfg_attr(miri, ignore = "searches thousands of states")]
fn every_order_past_a_shared_hop_keeps_the_multicast_rules() {
	run(diamond(), &ONE);
}

// What the gate leaves to Nightly (`test/route-sweep.sh`).

/// The triangle from its sessions' first flush: every order of the interest exchange,
/// the first claim, and the route starts it brings.
#[test]
#[ignore = "every ordering; run nightly by just test route-sweep"]
fn every_order_from_the_first_flush_keeps_the_multicast_rules() {
	let mut mesh = unanswered();
	mesh.sim.claim(mesh.publisher, "x", true);
	run(mesh, &ONE);
}

/// The diamond with any of its links, the publisher's included, closing or opening.
#[test]
#[ignore = "every ordering; run nightly by just test route-sweep"]
fn every_order_past_any_diamond_link_keeps_the_multicast_rules() {
	let mut mesh = diamond();
	mesh.links = vec![(0, 1), (1, 2), (1, 3), (2, 4), (3, 4), (5, 0)];
	run(mesh, &ONE);
}

/// The triangle with a link that may close and open again, so a later session of one
/// pair of relays races what is left of the earlier one.
#[test]
#[ignore = "every ordering; run nightly by just test route-sweep"]
fn every_order_through_a_reopened_link_keeps_the_multicast_rules() {
	run(triangle(), &Bounds { flaps: 2, ..ONE });
}

/// Both direct links fail before either reader hears the other one's withdrawal.
/// The selected routes loop. A request names relay 0 and cannot bounce back.
#[test]
fn two_cuts_form_a_transient_loop() {
	let mut mesh = triangle();
	settle(&mut mesh.sim);
	mesh.links = vec![(0, 1), (0, 2)];
	let bounds = Bounds {
		changes: 0,
		flaps: 2,
		..ONE
	};
	let search = Search::new(&mesh, &bounds);
	// QuietLoop and Settles together require this cycle to clear.
	let report = verify(klaw::checker(search.start(mesh)).cover("transient loop", World::loops));
	let trace = report.witness("transient loop").unwrap();
	assert_eq!(trace.events, [Step::Close(0, 1), Step::Close(0, 2)]);
	let looped = trace.replay().finish();
	for node in [1, 2] {
		assert_eq!(looped.sim.chase(node, 100, &p("x")), Some((vec![3 - node], false)));
	}
}

/// A smaller mesh can exhaust two changes per path in the ordinary gate.
/// The far reader sees a real end, then a fresh identity at the same path.
#[test]
#[cfg_attr(miri, ignore = "exhaustive schedule search")]
fn claim_lifetimes_and_progress_witnesses() {
	let mut sim = RelaySim::new(3, relay::debounce(HOP));
	sim.client(2);
	sim.publish(2, 100);
	sim.link(2, 0, 1, Tie::Peer);
	sim.link(0, 1, 1, Tie::Peer);
	sim.claim(2, "x", true);
	let mesh = Mesh {
		sim,
		publisher: 2,
		relays: 2,
		links: vec![(0, 1)],
		next: 101,
	};
	let bounds = Bounds { changes: 2, ..ONE };
	let search = Search::new(&mesh, &bounds);
	let init = search.start(mesh);
	assert!(!init.settled() && !init.delivered());
	let report = verify(
		klaw::checker(init)
			.cover("delivered", |s| {
				s.settled() && s.delivered() && s.changes == 0 && s.flaps == 0
			})
			.cover("debounced", |s| s.sim.timers().contains(&1))
			.cover("republished", |s| {
				s.ended.contains(&(1, p("x"), 100, 0))
					&& s.settled() && s.delivered()
					&& s.sim.router(1).unwrap().shown().contains_key(&(101, p("x")))
			}),
	);
	let reached = |goal| report.witness(goal).unwrap().replay().finish();
	let ready = reached("delivered");
	assert!(ready.burst > 0 && !ready.sim.router(1).unwrap().copies().is_empty());
	assert!(reached("debounced").flaps > 0);
}

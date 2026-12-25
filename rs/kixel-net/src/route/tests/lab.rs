//! One script on a mesh of [`relay::Router`]s.
//!
//! A [`Lab`] builds a mesh, applies one change at a time, and delivers in rounds: every
//! message queued when a round starts crosses its link in that round, so a round is one
//! hop of delay.

use std::collections::BTreeSet;

use super::multi::{self, Tie};
use super::multicast::RelaySim;
use super::*;

/// What readers were shown that the publishers never did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Faults {
	/// Ends shown while the publisher still claimed.
	pub false_ends: usize,
	/// Starts of a life the same reader had seen end.
	pub revivals: usize,
}

/// What the routers sent and showed so far.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Sent {
	/// Route messages of every kind.
	pub msgs: usize,
	/// Claims sent, each once per session it crossed.
	pub claims: usize,
	/// Claims a reader saw go offline: its relay let go of their route.
	pub offline: usize,
	/// Claims a reader saw start.
	pub starts: usize,
}

impl std::ops::Sub for Sent {
	type Output = Self;

	fn sub(self, was: Self) -> Self {
		Self {
			msgs: self.msgs - was.msgs,
			claims: self.claims - was.claims,
			offline: self.offline - was.offline,
			starts: self.starts - was.starts,
		}
	}
}

impl RelaySim {
	/// Configure a link between peers and open it.
	fn join(&mut self, a: Node, b: Node, cost: Metric) {
		self.link(a, b, cost, Tie::Peer);
	}

	/// The process at `node` is gone: nothing more passes between it and `peer`,
	/// either way, though `peer` has yet to notice.
	fn mute(&mut self, node: Node, peer: Node) {
		self.hold(node, peer);
		self.hold(peer, node);
	}

	/// Whether `node` shows `id`'s claim, and as available.
	pub(super) fn showing(&self, node: Node, id: Id, claim: &str) -> Option<bool> {
		let shown = self.router(node)?.shown().get(&(id, p(claim)))?;
		Some(shown.available)
	}

	fn tally(&self) -> Sent {
		let count = |kind| self.events.iter().filter(|event| event.kind == kind).count();
		Sent {
			msgs: self.stats.route_msgs,
			claims: self.stats.claim_items,
			offline: count(Kind::Offline),
			starts: count(Kind::Start),
		}
	}

	pub(super) fn faults(&self) -> Faults {
		Faults {
			false_ends: multi::false_ends(&self.events),
			revivals: multi::revivals(&self.events),
		}
	}
}

/// A mesh of relays, each publisher attached to one of them.
#[derive(Clone, Debug)]
pub(super) struct Mesh {
	pub relays: usize,
	pub links: Vec<(Node, Node, Metric)>,
	/// The links that are not between peers, keyed as `links` orders their ends.
	pub ties: BTreeMap<(Node, Node), Tie>,
	/// The relay each publisher attaches to.
	pub homes: Vec<Node>,
	/// Claims each publisher announces.
	pub claims: usize,
}

impl Mesh {
	/// A deterministic cheapest-path tree, to choose which link or transit
	/// relay to fail. Ties use the next relay's number.
	pub fn tree(&self) -> Vec<Option<Node>> {
		let home = self.homes[0];
		let mut best = vec![None; self.relays];
		best[home] = Some((0, home));
		let mut pending = BTreeSet::from([(0, home)]);
		while let Some((cost, at)) = pending.pop_first() {
			if best[at].is_none_or(|(best, _)| cost != best) {
				continue;
			}
			for &(a, b, link) in &self.links {
				let peer = match at {
					_ if at == a => b,
					_ if at == b => a,
					_ => continue,
				};
				let candidate = (cost + link, at);
				if best[peer].is_none_or(|best| candidate < best) {
					best[peer] = Some(candidate);
					pending.insert((candidate.0, peer));
				}
			}
		}
		best.into_iter()
			.enumerate()
			.map(|(node, best)| best.and_then(|(_, next)| (node != home).then_some(next)))
			.collect()
	}

	/// A ring, the publisher on relay 0.
	pub fn ring(relays: usize) -> Self {
		let links = (0..relays).map(|a| (a, (a + 1) % relays, 1)).collect();
		Self {
			relays,
			links,
			ties: BTreeMap::new(),
			homes: vec![0],
			claims: 4,
		}
	}

	/// Every relay linked to every other, with `publishers` on relay 0.
	pub fn clique(relays: usize, publishers: usize) -> Self {
		let links = (0..relays)
			.flat_map(|a| (a + 1..relays).map(move |b| (a, b, 1)))
			.collect();
		Self {
			relays,
			links,
			ties: BTreeMap::new(),
			homes: vec![0; publishers],
			claims: 4,
		}
	}

	/// The mesh sweep's shape: a random spanning tree, then up to as many links
	/// again, with two publishers on random relays.
	pub fn sparse(relays: usize, rng: &mut XorShift) -> Self {
		let mut linked = BTreeSet::new();
		for b in 1..relays {
			linked.insert((rng.next(b as u64) as usize, b));
		}
		for _ in 0..rng.next(relays as u64 + 1) {
			let (a, b) = (rng.next(relays as u64) as usize, rng.next(relays as u64) as usize);
			if a != b {
				linked.insert((a.min(b), a.max(b)));
			}
		}
		let links = linked.into_iter().map(|(a, b)| (a, b, 1 + rng.next(3))).collect();
		let homes = (0..2).map(|_| rng.next(relays as u64) as usize).collect();
		Self {
			relays,
			links,
			ties: BTreeMap::new(),
			homes,
			claims: 4,
		}
	}

	pub fn publisher(&self, index: usize) -> (Node, Id) {
		(self.relays + index, 100 + index as Id)
	}

	pub fn claim(index: usize) -> String {
		format!("live/{index}")
	}
}

/// How a relay's route fares against the mesh as it really is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Walk {
	/// Its next hops lead to the publisher over open links.
	Reached,
	/// They stop at a relay with no route, or cross a closed link.
	Broken,
	Loop,
}

/// What converging on one change cost.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Cost {
	pub sent: Sent,
	/// Deliveries after which some relay's next hops led round a loop, on a [`Lab`] that
	/// [watches](Lab::watch) for them.
	pub loops: usize,
	/// Hops of delay so far.
	rounds: usize,
	/// Hops of delay until every relay's requests reach the publisher for good, on a
	/// [`Lab`] that watches.
	reroute: usize,
	/// Whether it settled at all.
	pub settled: bool,
}

pub(super) struct Lab {
	pub net: RelaySim,
	pub mesh: Mesh,
	/// Open links, relay to relay and publisher to relay.
	up: BTreeSet<(Node, Node)>,
	/// Links opened beyond the mesh's own.
	linked: BTreeSet<(Node, Node)>,
	down: BTreeSet<Node>,
	order: XorShift,
	/// The order a dying relay's neighbours notice in.
	notice: XorShift,
	cost: Cost,
	/// Look for loops after every delivery.
	pub watch: bool,
}

fn pair(a: Node, b: Node) -> (Node, Node) {
	(a.min(b), a.max(b))
}

impl Lab {
	/// Build `mesh`, with every publisher announcing, and let it settle.
	pub fn new(mesh: &Mesh) -> Self {
		Self::with(relay::debounce(HOP), mesh)
	}

	/// The same with readers that show a lost claim unavailable for `debounce`.
	pub fn with(debounce: Duration, mesh: &Mesh) -> Self {
		let mut lab = Self {
			net: RelaySim::new(mesh.relays + mesh.homes.len(), debounce),
			mesh: mesh.clone(),
			up: BTreeSet::new(),
			linked: BTreeSet::new(),
			down: BTreeSet::new(),
			order: XorShift(0x5eed_0001),
			notice: XorShift(0x5eed_0002),
			cost: Cost::default(),
			watch: false,
		};
		for &(a, b, cost) in &mesh.links {
			// A tie is keyed from the relay that marks the link.
			match (mesh.ties.get(&(a, b)), mesh.ties.get(&(b, a))) {
				(Some(&tie), _) => lab.net.link(a, b, cost, tie),
				(None, Some(&tie)) => lab.net.link(b, a, cost, tie),
				(None, None) => lab.net.link(a, b, cost, Tie::Peer),
			}
			lab.up.insert(pair(a, b));
		}
		lab.settle();
		for index in 0..mesh.homes.len() {
			lab.arrive(index);
		}
		lab
	}

	/// Publisher `index` joins its relay for the first time and announces its claims.
	pub fn arrive(&mut self, index: usize) {
		let (node, id) = self.mesh.publisher(index);
		let home = self.mesh.homes[index];
		self.net.client(node);
		self.net.join(node, home, 1);
		self.up.insert(pair(node, home));
		self.net.publish(node, id);
		for claim in 0..self.mesh.claims {
			self.net.claim(node, &Mesh::claim(claim), true);
		}
		self.settle();
	}

	pub fn is_up(&self, a: Node, b: Node) -> bool {
		self.up.contains(&pair(a, b))
	}

	fn peers(&self, node: Node) -> Vec<Node> {
		(self.up.iter())
			.filter_map(|&(a, b)| match node {
				_ if node == a => Some(b),
				_ if node == b => Some(a),
				_ => None,
			})
			.collect()
	}

	/// The relays with a path to publisher `index` over open links.
	pub fn reach(&self, index: usize) -> BTreeSet<Node> {
		self.reach_over(&self.up, index)
	}

	fn reach_over(&self, up: &BTreeSet<(Node, Node)>, index: usize) -> BTreeSet<Node> {
		let (node, _) = self.mesh.publisher(index);
		// A route that crossed a marked link never crosses another, so a relay is
		// reached with or without one behind it.
		let mut seen = BTreeSet::from([(node, false)]);
		let mut queue = vec![(node, false)];
		while let Some((at, marked)) = queue.pop() {
			for &(a, b) in up {
				let peer = match at {
					_ if at == a => b,
					_ if at == b => a,
					_ => continue,
				};
				// `peer` learns it from `at`, and marks it if `at` is its upstream. A
				// scoped link starts the claim afresh.
				let tie = |from: Node, to: Node| self.mesh.ties.get(&(from, to)).copied();
				if marked && tie(at, peer) == Some(Tie::Up) {
					continue;
				}
				let scoped = tie(at, peer).or(tie(peer, at)) == Some(Tie::Scoped);
				let marked = !scoped && (marked || tie(peer, at) == Some(Tie::Up));
				// A publisher forwards nothing, and neither does a relay that died,
				// whether or not its neighbours have noticed.
				if peer < self.mesh.relays && !self.down.contains(&peer) && seen.insert((peer, marked)) {
					queue.push((peer, marked));
				}
			}
		}
		(seen.into_iter().map(|(relay, _)| relay))
			.filter(|&relay| relay != node)
			.collect()
	}

	fn walk(&self, from: Node, index: usize) -> Option<Walk> {
		let (origin, id) = self.mesh.publisher(index);
		let nodes = self.mesh.relays + self.mesh.homes.len();
		let (hops, here) = self.net.chase(from, id, &p(&Mesh::claim(0)))?;
		let mut at = from;
		for &next in &hops {
			if !self.is_up(at, next) || self.down.contains(&next) {
				return Some(Walk::Broken);
			}
			at = next;
		}
		Some(match () {
			_ if hops.len() > nodes => Walk::Loop,
			_ if here && at == origin => Walk::Reached,
			_ => Walk::Broken,
		})
	}

	/// Whether any relay's next hops lead round a loop.
	fn looping(&self) -> bool {
		(0..self.mesh.homes.len())
			.any(|index| (0..self.mesh.relays).any(|relay| self.walk(relay, index) == Some(Walk::Loop)))
	}

	/// Whether some relay's requests miss a publisher it has a path to, or go to one it
	/// has not.
	fn misrouted(&self) -> bool {
		(0..self.mesh.homes.len()).any(|index| {
			let reach = self.reach(index);
			(0..self.mesh.relays)
				.filter(|relay| !self.down.contains(relay))
				.any(|relay| match self.walk(relay, index) {
					Some(walk) => walk != Walk::Reached,
					None => reach.contains(&relay),
				})
		})
	}

	fn note(&mut self) {
		if self.watch && self.misrouted() {
			self.cost.reroute = self.cost.rounds + 1;
		}
	}

	/// Deliver everything queued now: one hop of delay. False if nothing was and no
	/// timer runs.
	pub fn round(&mut self) -> bool {
		let mut ready = self.net.ready();
		if ready.is_empty() && !self.net.tick() && self.net.ready().is_empty() {
			return false;
		}
		let idle = ready.is_empty();
		// Queues drain in a seeded random order, each in its own.
		for i in (1..ready.len()).rev() {
			ready.swap(i, self.order.next(i as u64 + 1) as usize);
		}
		for ((from, to), count) in ready {
			for _ in 0..count {
				self.net.deliver(from, to);
				self.cost.loops += usize::from(self.watch && self.looping());
			}
		}
		if !idle {
			self.net.tick();
		}
		self.cost.rounds += 1;
		self.note();
		true
	}

	/// Deliver in rounds until nothing is left. False if that never happens.
	pub fn settle(&mut self) -> bool {
		for _ in 0..2_000 {
			if !self.round() {
				return true;
			}
		}
		false
	}

	/// Apply `change`, settle, and report what that cost.
	pub fn measure(&mut self, change: &dyn Fn(&mut Self)) -> Cost {
		let before = self.net.tally();
		self.cost = Cost::default();
		change(self);
		// What the change left wrong before any message moved.
		self.note();
		self.cost.settled = self.settle();
		self.cost.sent = self.net.tally() - before;
		self.cost
	}

	pub fn cut(&mut self, a: Node, b: Node) {
		self.net.close(a, b);
		self.up.remove(&pair(a, b));
	}

	pub fn mend(&mut self, a: Node, b: Node) {
		self.net.open(a, b);
		self.up.insert(pair(a, b));
	}

	/// Open a link the mesh does not have, configuring it the first time.
	pub fn attach(&mut self, a: Node, b: Node) {
		match self.linked.insert(pair(a, b)) {
			true => self.net.join(a, b, 1),
			false => self.net.open(a, b),
		}
		self.up.insert(pair(a, b));
	}

	/// The process at `relay` exits. Each neighbour notices in turn, a hop of delay apart.
	pub fn crash(&mut self, relay: Node) {
		let mut peers = self.peers(relay);
		for &peer in &peers {
			self.net.mute(relay, peer);
		}
		for i in (1..peers.len()).rev() {
			peers.swap(i, self.notice.next(i as u64 + 1) as usize);
		}
		self.down.insert(relay);
		for peer in peers {
			self.net.sever(relay, peer);
			self.up.remove(&pair(relay, peer));
			self.round();
		}
		self.net.reset(relay);
	}

	/// Let `rounds` hops of delay pass, delivering whatever is queued in each.
	pub fn pass(&mut self, rounds: usize) {
		for _ in 0..rounds {
			self.round();
		}
	}

	/// The process at `relay` exits, and its neighbours notice spread evenly over
	/// `rounds` hops of delay, as an idle timeout leaves them.
	pub fn crash_over(&mut self, relay: Node, rounds: usize) {
		let mut peers = self.peers(relay);
		for &peer in &peers {
			self.net.mute(relay, peer);
		}
		for i in (1..peers.len()).rev() {
			peers.swap(i, self.notice.next(i as u64 + 1) as usize);
		}
		self.down.insert(relay);
		let gap = rounds / peers.len().max(2).saturating_sub(1);
		for (i, peer) in peers.into_iter().enumerate() {
			if i > 0 {
				self.pass(gap);
			}
			self.net.sever(relay, peer);
			self.up.remove(&pair(relay, peer));
		}
		self.net.reset(relay);
	}

	/// Every node `node` has an open link to.
	pub fn links_of(&self, node: Node) -> Vec<Node> {
		self.peers(node)
	}

	/// `relay` starts again with no state, and its links and publishers reconnect.
	pub fn revive(&mut self, relay: Node) {
		self.down.remove(&relay);
		let links: Vec<(Node, Node)> = (self.mesh.links.iter().map(|&(a, b, _)| (a, b)))
			.chain((0..self.mesh.homes.len()).map(|index| (self.mesh.publisher(index).0, self.mesh.homes[index])))
			.filter(|&(a, b)| a == relay || b == relay)
			.collect();
		for (a, b) in links {
			if !self.down.contains(&a) && !self.down.contains(&b) && !self.is_up(a, b) {
				self.mend(a, b);
			}
		}
	}

	/// `relay` restarts at once: every session of its closes together and reopens.
	pub fn restart(&mut self, relay: Node) {
		let peers = self.peers(relay);
		for &peer in &peers {
			self.net.mute(relay, peer);
		}
		for peer in peers {
			self.net.sever(relay, peer);
			self.up.remove(&pair(relay, peer));
		}
		self.net.reset(relay);
		self.revive(relay);
		// Unlike after a crash, the links the mesh lacks reconnect too, such as a
		// publisher's second home.
		let linked: Vec<(Node, Node)> = (self.linked.iter().copied())
			.filter(|&(a, b)| (a == relay || b == relay) && !self.is_up(a, b))
			.collect();
		for (a, b) in linked {
			self.mend(a, b);
		}
	}

	/// Deliver one message from a queue `pick` chooses. False if none waits.
	pub fn deliver(&mut self, pick: &mut XorShift) -> bool {
		let ready = self.net.ready();
		if ready.is_empty() {
			return false;
		}
		let ((from, to), _) = ready[pick.next(ready.len() as u64) as usize];
		self.net.deliver(from, to);
		true
	}

	/// Every relay with a path to a publisher routes to it and shows its claims as
	/// available, and every other relay holds nothing of it.
	pub fn check(&self) -> Result<(), String> {
		for index in 0..self.mesh.homes.len() {
			let (_, id) = self.mesh.publisher(index);
			let reach = self.reach(index);
			for relay in (0..self.mesh.relays).filter(|relay| !self.down.contains(relay)) {
				let walk = self.walk(relay, index);
				let shows = self.net.showing(relay, id, &Mesh::claim(0));
				let want = match reach.contains(&relay) {
					true => (Some(Walk::Reached), Some(true)),
					false => (None, None),
				};
				if (walk, shows) != want {
					return Err(format!(
						"relay {relay} has {walk:?} to publisher {index} and shows {shows:?}, not {want:?}"
					));
				}
			}
		}
		Ok(())
	}

	/// The link of a publisher's cheapest-path tree that the most relays route
	/// over, among those whose loss leaves every relay a path (`detour`) or cuts
	/// some off.
	pub fn tree_link(&self, index: usize, detour: bool, tree: &[Option<Node>]) -> Option<(Node, Node)> {
		let mut uses: BTreeMap<(Node, Node), usize> = BTreeMap::new();
		for relay in 0..self.mesh.relays {
			let mut at = relay;
			while let Some(next) = tree[at] {
				*uses.entry(pair(at, next)).or_default() += 1;
				at = next;
			}
		}
		let before = self.reach(index).len();
		let mut links: Vec<((Node, Node), usize)> = uses.into_iter().collect();
		links.sort_by_key(|&(link, uses)| (std::cmp::Reverse(uses), link));
		links.into_iter().map(|(link, _)| link).find(|&(a, b)| {
			let mut up = self.up.clone();
			up.remove(&pair(a, b));
			(self.reach_over(&up, index).len() == before) == detour
		})
	}
}

/// The changes [`run`] makes, in order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Change {
	/// A publisher joins and announces its claims.
	Arrive,
	/// A link relays route over closes, and every relay still has a path.
	Detour,
	/// That link returns.
	Shortcut,
	/// A link closes and cuts some relays off.
	Cut,
	/// That link returns.
	Mend,
	/// A relay that others route through dies. Its neighbours notice one by one.
	Transit,
	/// It restarts.
	Restart,
	/// The publisher's own relay dies.
	Home,
	/// The publisher's session closes.
	Leave,
	/// The publisher's session closes and it reconnects to the same relay at once.
	Rejoin,
	/// The publisher's session closes and it reconnects at once through another relay.
	Move,
	/// The publisher withdraws one claim.
	Withdraw,
}

/// Run every change on `mesh`, each from a settled mesh, checking the mesh is right
/// whenever it settles.
pub(super) fn run(mesh: &Mesh) -> Vec<(Change, Cost)> {
	let mut out = Vec::new();
	let mut lab = Lab::new(mesh);
	lab.watch = true;
	let tree = mesh.tree();
	let mut apply = |lab: &mut Lab, change: Change, apply: &dyn Fn(&mut Lab)| {
		let cost = lab.measure(apply);
		assert!(cost.settled, "{change:?} never settles on {mesh:?}");
		if let Err(err) = lab.check() {
			panic!("after {change:?} on {mesh:?}: {err}");
		}
		out.push((change, cost));
	};
	// The last publisher leaves a settled mesh and comes back.
	let last = mesh.homes.len() - 1;
	let (node, _) = mesh.publisher(last);
	let home = mesh.homes[last];
	apply(&mut lab, Change::Leave, &|lab| lab.cut(node, home));
	apply(&mut lab, Change::Arrive, &|lab| lab.mend(node, home));
	apply(&mut lab, Change::Rejoin, &|lab| {
		lab.cut(node, home);
		lab.mend(node, home);
	});
	// A relay next to its home, so the publisher's new route takes a detour no longer
	// than the old one did.
	let next = (mesh.links.iter()).find_map(|&(a, b, _)| match home {
		_ if a == home => Some(b),
		_ if b == home => Some(a),
		_ => None,
	});
	if let Some(next) = next {
		apply(&mut lab, Change::Move, &|lab| {
			lab.cut(node, home);
			lab.attach(node, next);
		});
		lab.cut(node, next);
		lab.mend(node, home);
		assert!(lab.settle());
	}

	for (detour, down, up) in [
		(true, Change::Detour, Change::Shortcut),
		(false, Change::Cut, Change::Mend),
	] {
		if let Some((a, b)) = lab.tree_link(0, detour, &tree) {
			apply(&mut lab, down, &|lab| lab.cut(a, b));
			apply(&mut lab, up, &|lab| lab.mend(a, b));
		}
	}

	// The relay the most others route through, the publisher's own aside.
	let (node, _) = mesh.publisher(0);
	let mut through = vec![0; mesh.relays];
	for relay in 0..mesh.relays {
		let mut at = relay;
		while let Some(next) = tree[at] {
			through[next] += 1;
			at = next;
		}
	}
	let transit = (0..mesh.relays)
		.filter(|relay| !mesh.homes.contains(relay) && through[*relay] > 0)
		.max_by_key(|&relay| (through[relay], std::cmp::Reverse(relay)));
	if let Some(relay) = transit {
		apply(&mut lab, Change::Transit, &|lab| lab.crash(relay));
		apply(&mut lab, Change::Restart, &|lab| lab.revive(relay));
	}

	apply(&mut lab, Change::Withdraw, &|lab| {
		lab.net.claim(node, &Mesh::claim(1), false)
	});
	lab.net.claim(node, &Mesh::claim(1), true);
	assert!(lab.settle());

	let home = mesh.homes[0];
	apply(&mut lab, Change::Home, &|lab| lab.crash(home));
	out
}

/// Random meshes of three to five relays where links flap, the publisher's most of all,
/// relays restart, and every message is delivered in a random order. Once the churn
/// stops the mesh must settle and be right. With `two_homes` the publisher also
/// joins a second relay, and its flaps pick either link. Returns what the routers sent
/// from each settled mesh to the next.
pub(super) fn churn(cases: std::ops::Range<usize>, two_homes: bool) -> Sent {
	let mut total = Sent::default();
	for case in cases {
		let mut script = XorShift(0x0bad_c0de + case as u64 * 0x9e37_79b9);
		let mut pick = XorShift(0x5eed_0002 + case as u64);
		let relays = 3 + script.next(3) as usize;
		let mut links = Vec::new();
		for a in 0..relays {
			for b in a + 1..relays {
				if b == a + 1 || script.chance(50) {
					links.push((a, b, 1 + script.next(3)));
				}
			}
		}
		let mesh = Mesh {
			relays,
			links,
			ties: BTreeMap::new(),
			homes: vec![script.next(relays as u64) as usize],
			claims: 2,
		};
		let mut lab = Lab::new(&mesh);
		let (node, _) = mesh.publisher(0);
		let mut homes = vec![mesh.homes[0]];
		if two_homes {
			homes.push((mesh.homes[0] + 1 + script.next(relays as u64 - 1) as usize) % relays);
			lab.attach(node, homes[1]);
			assert!(lab.settle());
		}
		let before = lab.net.tally();
		for step in 0..300 {
			match script.next(40) {
				0 | 1 => {
					let (a, b) = match script.chance(60) {
						true if two_homes => (node, homes[script.next(2) as usize]),
						true => (node, mesh.homes[0]),
						false => {
							let (a, b, _) = mesh.links[script.next(mesh.links.len() as u64) as usize];
							(a, b)
						}
					};
					match lab.is_up(a, b) {
						true => lab.cut(a, b),
						false => lab.mend(a, b),
					}
				}
				2 if case % 4 == 0 && script.chance(25) => {
					let relay = script.next(relays as u64) as usize;
					lab.restart(relay);
					assert!(homes.iter().all(|&home| home != relay || lab.is_up(node, home)));
				}
				_ => {
					lab.deliver(&mut pick);
				}
			}
			// A step is one delivery, so a hop of delay is several of them.
			if step % 8 == 7 {
				lab.net.tick();
			}
		}
		assert!(lab.settle(), "case {case} never settles on {mesh:?}");
		if let Err(err) = lab.check() {
			panic!("case {case} on {mesh:?}: {err}");
		}
		let sent = lab.net.tally() - before;
		total.msgs += sent.msgs;
		total.claims += sent.claims;
		total.offline += sent.offline;
		total.starts += sent.starts;
	}
	total
}

/// Every change settles, and loops no request unless a relay died: its neighbours then
/// route through each other until the news of every closed session is in. In a clique a
/// path change carries no claim changes, and a detour takes no claim offline on either
/// shape.
#[test]
fn path_changes_keep_claims() {
	for (mesh, clique) in [(Mesh::clique(6, 1), true), (Mesh::ring(6), false)] {
		let costs: BTreeMap<_, _> = run(&mesh).into_iter().collect();
		for (change, cost) in &costs {
			assert!(cost.settled, "{change:?}");
			assert!(*change == Change::Home || cost.loops == 0, "{change:?}");
		}
		if clique {
			for change in [Change::Detour, Change::Home] {
				assert_eq!(costs[&change].sent.claims, 0, "{change:?}");
			}
		}
		assert_eq!(costs[&Change::Detour].sent.offline, 0, "a detour keeps claims");
	}
}

/// What random churn makes the routers send, with the publisher on one relay and on two.
#[test]
#[ignore = "a benchmark; Nightly reports it"]
fn benchmark_route_churn() {
	println!("homes,route_messages,claim_messages");
	for (homes, two) in [(1, false), (2, true)] {
		let sent = churn(0..400, two);
		println!("{homes},{},{}", sent.msgs, sent.claims);
	}
}

/// The mean cost of converging after each change, by mesh shape, over fixed seeds.
#[test]
#[ignore = "a benchmark; Nightly reports it"]
fn benchmark_route_changes() {
	const RELAYS: usize = 24;
	let mut rng = XorShift(0x6d6f_7100 + RELAYS as u64);
	let shapes = [
		("ring", vec![Mesh::ring(RELAYS)]),
		("clique", vec![Mesh::clique(RELAYS, 1)]),
		("clique_8_publishers", vec![Mesh::clique(RELAYS, 8)]),
		("sparse", (0..16).map(|_| Mesh::sparse(RELAYS, &mut rng)).collect()),
	];
	println!("shape,change,route_messages,claim_messages,loop_messages,reroute_ms");
	for (shape, meshes) in &shapes {
		let mut all: BTreeMap<Change, Vec<Cost>> = BTreeMap::new();
		for (change, cost) in meshes.iter().flat_map(run) {
			all.entry(change).or_default().push(cost);
		}
		for (change, costs) in all {
			let mean = |field: fn(&Cost) -> usize| costs.iter().map(field).sum::<usize>() as f64 / costs.len() as f64;
			println!(
				"{shape},{change:?},{:.1},{:.1},{:.1},{:.1}",
				mean(|cost| cost.sent.msgs),
				mean(|cost| cost.sent.claims),
				mean(|cost| cost.loops),
				mean(|cost| cost.reroute) * HOP.as_secs_f64() * 1000.0,
			);
		}
	}
}

//! [`relay::Router`], the multicast epic's rule as it ships, on the bake-off's network.
//!
//! [`RelaySim`] wires one router per relay through [`MultiSim`]'s ordered, holdable
//! queues, so the bake-off's [`Lab`] measures it beside the prototype. The interest
//! exchange that opens a session (ANNOUNCE_REQUEST, its marker, and SYNCED) crosses at
//! once and counts only in [`RelaySim::mesh`]. Everything after it waits its turn.
//! Each round of deliveries takes [`HOP`] on a mocked clock, which
//! only the readers' debounce reads.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::hash::Hash;
use std::rc::Rc;

use kio::clock::Instant;

use crate::route::node::Attr;
use crate::route::prefix::within;
use crate::route::relay::{self, Claim, Msg, Next, NodeName, Port, Role};

use super::bakeoff::{Failure, Row, carries, fail, fail_only, shapes};
use super::compare::{Arm, Chan, Faults, Held, Lab, Mesh, Net, Sent, churn, run, tally};
use super::multi::{self, Seen, Tie};
use super::*;

pub(super) type Router = relay::Router<Node, Id, Attr>;
type Message = Msg<Id, Attr>;

impl Stats {
	fn record(&mut self, msg: &Message) {
		match msg {
			Msg::Route { .. } | Msg::Dead { .. } | Msg::Drain { .. } => {
				self.route_msgs += 1;
				self.route_items += 1;
			}
			Msg::Claims { changes, .. } | Msg::Announce { changes } => {
				self.claim_msgs += 1;
				self.claim_items += changes.len();
			}
			Msg::Ask(_) | Msg::Edited | Msg::Synced(_) => self.interest_msgs += 1,
		}
	}
}

/// What sits at a simulated node.
#[derive(Clone, Debug)]
enum Spot {
	Relay(Rc<Router>),
	/// A publisher: an endpoint that never forwards.
	Endpoint {
		/// The Identity its next claim serves.
		id: Option<Id>,
		/// Its claims, each with the Identity it serves.
		claims: BTreeMap<(Path, Id), Attr>,
		/// What each relay asked it for.
		asked: BTreeMap<Node, BTreeSet<Path>>,
	},
}

/// A claim change one node told another, and when it arrived.
#[derive(Clone, Debug)]
pub(super) struct Told {
	pub at: Instant,
	pub from: Node,
	pub to: Node,
	pub claim: Path,
	pub id: Id,
	pub change: relay::Change<Attr>,
}

/// A network of [`relay::Router`]s and endpoints.
#[derive(Clone)]
pub(super) struct RelaySim {
	spots: Vec<Spot>,
	restarts: Vec<u32>,
	/// Each side's cost, priority and mark, keyed from that side.
	ports: BTreeMap<(Node, Node), (Metric, i8, bool)>,
	ties: BTreeMap<(Node, Node), Tie>,
	up: BTreeSet<(Node, Node)>,
	queues: BTreeMap<(Node, Node), VecDeque<Message>>,
	held: BTreeSet<(Node, Node)>,
	lives: BTreeMap<multi::Broadcast, u64>,
	pub stats: Stats,
	/// Only traffic between relays, including edits even when they cross immediately.
	pub mesh: Stats,
	/// Messages each node sent, the interest exchange left out.
	pub sent: BTreeMap<Node, usize>,
	pub events: Vec<Seen>,
	/// Every claim change delivered to an endpoint or across a grant, in order.
	pub told: Vec<Told>,
	now: Instant,
	debounce: Duration,
	/// Each forwarding node's claims at every revision, kept past its restart.
	histories: BTreeMap<NodeName, Vec<relay::Claims<Id, Attr>>>,
	/// Whether each router rebuilds its indexes after every input to compare.
	checked: bool,
	/// Every router sends what it has after each change to the network, as the bake-off
	/// runs it; the search flushes each router as a step of its own instead.
	pub auto: bool,
}

fn pair(a: Node, b: Node) -> (Node, Node) {
	(a.min(b), a.max(b))
}

/// A claim as its publisher makes it.
fn own(item: Attr) -> Claim<Attr> {
	Claim {
		item,
		cost: 0,
		priority: i8::MAX,
		draining: false,
		unavailable: false,
		chain: Vec::new(),
		marked: false,
	}
}

impl RelaySim {
	/// `nodes` relays, whose readers show a lost claim unavailable for `debounce`.
	pub fn new(nodes: usize, debounce: Duration) -> Self {
		let mut sim = Self {
			spots: Vec::new(),
			restarts: vec![0; nodes],
			ports: BTreeMap::new(),
			ties: BTreeMap::new(),
			up: BTreeSet::new(),
			queues: BTreeMap::new(),
			held: BTreeSet::new(),
			lives: BTreeMap::new(),
			stats: Stats::default(),
			mesh: Stats::default(),
			sent: BTreeMap::new(),
			events: Vec::new(),
			told: Vec::new(),
			now: Instant::ZERO,
			debounce,
			histories: BTreeMap::new(),
			checked: true,
			auto: true,
		};
		sim.spots = (0..nodes).map(|node| Spot::Relay(Rc::new(sim.fresh(node)))).collect();
		sim
	}

	/// The simulated time.
	pub fn now(&self) -> Instant {
		self.now
	}

	/// How `node` names itself on a path as it runs now: a restart is a new relay.
	pub fn id(&self, node: Node) -> NodeName {
		let generation = u64::from(self.restarts[node]);
		NodeName::new(crate::NodeId::new((node as u64 + 1) | generation << 32).unwrap())
	}

	fn fresh(&self, node: Node) -> Router {
		let mut router = Router::new(self.id(node), self.debounce);
		router.clock(self.now);
		if !self.checked {
			router.unchecked();
		}
		router
	}

	/// Stop every router rebuilding its indexes after each input, now and after a restart:
	/// for a benchmark's mesh, where it would cost more than the routers.
	pub fn unchecked(&mut self) {
		self.checked = false;
		for node in 0..self.spots.len() {
			if let Some(router) = self.relay(node) {
				router.unchecked();
			}
		}
	}

	/// `origin`'s claims at revision `floor`, as it announced them.
	pub fn truth(&self, origin: NodeName, floor: Rev) -> Option<&relay::Claims<Id, Attr>> {
		let current = (0..self.spots.len())
			.filter_map(|node| self.router(node))
			.find_map(|router| router.history(origin));
		let history = current.or_else(|| self.histories.get(&origin).map(Vec::as_slice))?;
		history.get(usize::try_from(floor).ok()?)
	}

	/// Whether `node` has output waiting for its next flush.
	pub fn pending(&self, node: Node) -> bool {
		self.router(node).is_some_and(Router::pending)
	}

	/// `node` sends what it has: [`Self::flush`] for one router.
	pub fn flush_node(&mut self, node: Node) {
		let Some(router) = self.relay(node) else {
			return;
		};
		let out = router.drain();
		let mut exchanged = Vec::new();
		for (to, msg) in out {
			match msg {
				Msg::Ask(_) | Msg::Edited | Msg::Synced(_) => exchanged.push((node, to, msg)),
				msg => self.send(node, to, msg),
			}
		}
		for (from, to, msg) in exchanged {
			self.exchange(from, to, msg);
		}
		self.show();
	}

	/// `node`'s next reader deadline passes.
	pub fn fire(&mut self, node: Node) {
		let Some(router) = self.relay(node) else {
			return;
		};
		if let Some(at) = router.deadline() {
			router.timeout(at);
		}
		self.show();
	}

	/// The nodes with a reader deadline set.
	pub fn timers(&self) -> Vec<Node> {
		(0..self.spots.len())
			.filter(|&node| self.router(node).is_some_and(|router| router.deadline().is_some()))
			.collect()
	}

	/// The open links.
	pub fn up(&self) -> &BTreeSet<(Node, Node)> {
		&self.up
	}

	/// What a request crossing an open link from `a` to `b` costs.
	pub fn cost(&self, a: Node, b: Node) -> Option<Metric> {
		self.up.contains(&pair(a, b)).then(|| self.ports[&(a, b)].0)
	}

	/// The claims the publisher at `node` makes now, each with its Identity.
	pub fn claims(&self, node: Node) -> &BTreeMap<(Path, Id), Attr> {
		match &self.spots[node] {
			Spot::Endpoint { claims, .. } => claims,
			Spot::Relay(_) => panic!("node {node} is a relay"),
		}
	}

	/// The mesh configuration is fixed for each search. Exclude only observations
	/// (traffic counters and logs), retaining the histories used by the truth oracle.
	pub fn model_state(&self) -> impl Eq + Hash + '_ {
		#[derive(PartialEq, Eq, Hash)]
		enum State<R, E> {
			Relay(R),
			Endpoint(E),
		}
		let spots: Vec<_> = self
			.spots
			.iter()
			.map(|spot| match spot {
				Spot::Relay(router) => State::Relay(router.model_state()),
				Spot::Endpoint { id, claims, asked } => State::Endpoint((id, claims, asked)),
			})
			.collect();
		(
			spots,
			&self.restarts,
			&self.up,
			&self.queues,
			&self.held,
			&self.lives,
			&self.histories,
		)
	}

	pub fn router(&self, node: Node) -> Option<&Router> {
		match &self.spots[node] {
			Spot::Relay(router) => Some(router),
			Spot::Endpoint { .. } => None,
		}
	}

	fn relay(&mut self, node: Node) -> Option<&mut Router> {
		match &mut self.spots[node] {
			Spot::Relay(router) => Some(Rc::make_mut(router)),
			Spot::Endpoint { .. } => None,
		}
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

	pub fn link(&mut self, a: Node, b: Node, cost: Metric, tie: Tie) {
		self.priced(a, b, (cost, 0), tie);
	}

	pub fn priced(&mut self, a: Node, b: Node, (cost, priority): (Metric, i8), tie: Tie) {
		// Each side's port describes the node at the other end.
		self.ports.insert((a, b), (cost, priority, tie == Tie::Up));
		self.ports.insert((b, a), (cost, priority, false));
		self.ties.insert(pair(a, b), tie);
		self.open(a, b);
	}

	/// How `x` sees `y` on the session opening now.
	fn port(&self, x: Node, y: Node) -> Port {
		let (cost, priority, upstream) = self.ports[&(x, y)];
		let role = match (&self.spots[y], self.ties[&pair(x, y)]) {
			(Spot::Endpoint { .. }, _) => Role::Endpoint,
			(_, Tie::Scoped) => Role::Scoped(vec![Path::empty()]),
			_ => Role::Routing(self.id(y)),
		};
		Port {
			cost,
			priority,
			upstream,
			local: false,
			view_local: false,
			role,
		}
	}

	pub fn open(&mut self, a: Node, b: Node) {
		assert!(self.up.insert(pair(a, b)), "{a}-{b} already up");
		for (x, y) in [(a, b), (b, a)] {
			let port = self.port(x, y);
			if let Some(router) = self.relay(x) {
				router.connect(y, port).expect("a new session");
			}
		}
		if self.auto {
			self.flush();
		}
	}

	/// `peer` lets go of its session to `node`.
	fn drop_session(&mut self, node: Node, peer: Node) {
		match &mut self.spots[peer] {
			Spot::Relay(router) => Rc::make_mut(router).disconnect(node),
			Spot::Endpoint { asked, .. } => {
				asked.remove(&node);
			}
		}
	}

	pub fn close(&mut self, a: Node, b: Node) {
		self.up.remove(&pair(a, b));
		for (x, y) in [(a, b), (b, a)] {
			self.queues.remove(&(x, y));
			self.held.remove(&(x, y));
			self.drop_session(x, y);
		}
		if self.auto {
			self.flush();
		}
	}

	/// `peer` notices its session to `node` closed, which `node` has yet to.
	pub fn sever(&mut self, node: Node, peer: Node) {
		self.up.remove(&pair(node, peer));
		for key in [(node, peer), (peer, node)] {
			self.queues.remove(&key);
			self.held.remove(&key);
		}
		self.drop_session(node, peer);
		if self.auto {
			self.flush();
		}
	}

	/// The process at `node` exits: its sessions close and its state is lost.
	pub fn reset(&mut self, node: Node) {
		for peer in self.peers(node) {
			self.close(node, peer);
		}
		self.restarts[node] += 1;
		if let Spot::Relay(router) = &self.spots[node] {
			for id in [router.me(), router.me_marked()] {
				let history = router.history(id).expect("an identity of its own").to_vec();
				self.histories.insert(id, history);
			}
			self.spots[node] = Spot::Relay(Rc::new(self.fresh(node)));
		}
	}

	pub fn goaway(&mut self, node: Node) {
		for peer in self.peers(node) {
			if let Some(router) = self.relay(peer) {
				router.goaway(node);
			}
		}
		if self.auto {
			self.flush();
		}
	}

	/// `at` hears its session to `peer` turn stale, or live again.
	pub fn stale(&mut self, at: Node, peer: Node, stale: bool) {
		if let Some(router) = self.relay(at) {
			router.stale(peer, stale);
		}
		if self.auto {
			self.flush();
		}
	}

	/// `peer` sends GOAWAY on its session to `at` alone.
	pub fn goaway_to(&mut self, at: Node, peer: Node) {
		if let Some(router) = self.relay(at) {
			router.goaway(peer);
		}
		if self.auto {
			self.flush();
		}
	}

	pub fn client(&mut self, node: Node) {
		self.spots[node] = Spot::Endpoint {
			id: None,
			claims: BTreeMap::new(),
			asked: BTreeMap::new(),
		};
	}

	pub fn publish(&mut self, node: Node, named: Id) {
		let Spot::Endpoint { id, .. } = &mut self.spots[node] else {
			panic!("node {node} is a relay");
		};
		*id = Some(named);
	}

	pub fn claim(&mut self, node: Node, claim: &str, live: bool) {
		self.announce(node, claim, live.then_some(Attr { epoch: 0, above: 0 }));
	}

	/// Start or update a claim, or end it with `None`. Reopening a session replays its latest attributes.
	pub fn announce(&mut self, node: Node, claim: &str, item: Option<Attr>) {
		let claim = p(claim);
		let Spot::Endpoint { id, claims, asked } = &mut self.spots[node] else {
			panic!("node {node} is a relay");
		};
		let held = claims.keys().find(|(path, _)| *path == claim).cloned();
		let (id, change) = match item {
			Some(item) => {
				let key = held.unwrap_or_else(|| (claim.clone(), id.expect("a publisher")));
				match claims.insert(key.clone(), item.clone()) {
					Some(old) if old == item => return,
					Some(_) => {}
					None => *self.lives.entry((key.1, claim.clone())).or_default() += 1,
				}
				(key.1, relay::Change::Live(own(item)))
			}
			None => {
				let Some(gone) = held else { return };
				claims.remove(&gone);
				(gone.1, relay::Change::Ended)
			}
		};
		let tell: Vec<Node> = (asked.iter())
			.filter(|(_, prefixes)| prefixes.iter().any(|prefix| within(&claim, prefix)))
			.map(|(peer, _)| *peer)
			.collect();
		for peer in tell {
			let changes = vec![((claim.clone(), id), change.clone())];
			self.send(node, peer, Msg::Announce { changes });
		}
	}

	fn send(&mut self, from: Node, to: Node, msg: Message) {
		// What a dead process still had to say goes nowhere once its link is down, and
		// never onto the session that replaces it.
		if !self.up.contains(&pair(from, to)) {
			return;
		}
		self.stats.record(&msg);
		if self.router(from).is_some() && self.router(to).is_some() {
			self.mesh.record(&msg);
		}
		*self.sent.entry(from).or_default() += 1;
		self.queues.entry((from, to)).or_default().push_back(msg);
	}

	/// Hand `to` a message of the interest exchange, and answer it at once if `to` is a
	/// publisher.
	fn exchange(&mut self, from: Node, to: Node, msg: Message) {
		if self.router(from).is_some() && self.router(to).is_some() {
			self.mesh.record(&msg);
		}
		let Spot::Endpoint { claims, asked, .. } = &mut self.spots[to] else {
			let router = self.relay(to).expect("a relay");
			if let Err(err) = router.recv(from, msg.clone()) {
				panic!("{to} refused {msg:?} from {from}: {err}");
			}
			return;
		};
		// A publisher asks nothing, and answers what it is asked.
		let Msg::Ask(edit) = msg else {
			return;
		};
		let asks = asked.entry(from).or_default();
		for prefix in &edit.remove {
			asks.remove(prefix);
		}
		asks.extend(edit.add.iter().cloned());
		let changes: Vec<_> = (claims.iter())
			.filter(|((claim, _), _)| edit.add.iter().any(|prefix| within(claim, prefix)))
			.map(|(claim, item)| (claim.clone(), relay::Change::Live(own(item.clone()))))
			.collect();
		self.exchange(to, from, Msg::Edited);
		if !changes.is_empty() {
			self.send(to, from, Msg::Announce { changes });
		}
		for prefix in edit.add {
			self.exchange(to, from, Msg::Synced(prefix));
		}
	}

	/// The endpoint at `node` asks `relay` for `prefix`.
	pub fn ask(&mut self, node: Node, relay: Node, prefix: &str) {
		self.edit(
			node,
			relay,
			relay::Edit {
				remove: Vec::new(),
				add: vec![p(prefix)],
			},
		);
	}

	pub fn edit(&mut self, node: Node, relay: Node, edit: relay::Edit) {
		self.exchange(node, relay, Msg::Ask(edit));
		if self.auto {
			self.flush();
		}
	}

	pub fn hold(&mut self, from: Node, to: Node) {
		self.held.insert((from, to));
	}

	pub fn release(&mut self, from: Node, to: Node) {
		self.held.remove(&(from, to));
	}

	pub fn ready(&self) -> Vec<((Node, Node), usize)> {
		(self.queues.iter())
			.filter(|(key, queue)| !queue.is_empty() && !self.held.contains(key))
			.map(|(key, queue)| (*key, queue.len()))
			.collect()
	}

	pub fn deliver(&mut self, from: Node, to: Node) -> bool {
		let Some(msg) = self.queues.get_mut(&(from, to)).and_then(VecDeque::pop_front) else {
			return false;
		};
		if let Msg::Announce { changes } = &msg {
			for ((claim, id), change) in changes {
				let (at, claim, change) = (self.now, claim.clone(), change.clone());
				self.told.push(Told {
					at,
					from,
					to,
					claim,
					id: *id,
					change,
				});
			}
		}

		if let Some(router) = self.relay(to)
			&& let Err(err) = router.recv(from, msg.clone())
		{
			panic!("{to} refused {msg:?} from {from}: {err}");
		}
		self.stats.delivered += 1;
		// A relay reads a burst first and answers when the round ends.
		self.show();
		true
	}

	fn live(&self, broadcast: &multi::Broadcast) -> bool {
		self.spots.iter().enumerate().any(|(node, spot)| match spot {
			Spot::Endpoint { claims, .. } => {
				claims.contains_key(&(broadcast.1.clone(), broadcast.0)) && !self.peers(node).is_empty()
			}
			Spot::Relay(_) => false,
		})
	}

	/// Move every router's output onto the queues, the interest exchange across at once,
	/// and log the reader events.
	pub fn flush(&mut self) {
		loop {
			let mut exchanged = Vec::new();
			for node in 0..self.spots.len() {
				let Some(router) = self.relay(node) else {
					continue;
				};
				for (to, msg) in router.drain() {
					match msg {
						Msg::Ask(_) | Msg::Edited | Msg::Synced(_) => exchanged.push((node, to, msg)),
						msg => self.send(node, to, msg),
					}
				}
			}
			if exchanged.is_empty() {
				break;
			}
			for (from, to, msg) in exchanged {
				self.exchange(from, to, msg);
			}
		}
		self.show();
	}

	/// One hop of delay passes: what the round left goes out, and a reader whose debounce
	/// ran out shows its claim offline. Whether a debounce still runs.
	pub fn tick(&mut self) -> bool {
		self.flush();
		self.now = self.now.saturating_add(HOP);
		let now = self.now;
		let mut waiting = false;
		for node in 0..self.spots.len() {
			if let Some(router) = self.relay(node) {
				router.timeout(now);
				waiting |= router.deadline().is_some();
			}
		}
		// What a reader going offline tells endpoints and scoped neighbours goes out now.
		self.flush();
		waiting
	}

	pub(super) fn show(&mut self) {
		for node in 0..self.spots.len() {
			// Keep unchanged routers shared across the search frontier.
			if !self.router(node).is_some_and(Router::has_events) {
				continue;
			}
			let Some(router) = self.relay(node) else {
				continue;
			};
			let forgot = router.forgets();
			for event in router.events() {
				let broadcast = (event.id, event.claim);
				let seen = Seen {
					node,
					live: self.live(&broadcast),
					life: self.lives.get(&broadcast).copied().unwrap_or(0),
					broadcast,
					kind: event.kind,
					forgot,
				};
				self.events.push(seen);
			}
		}
	}

	/// The nodes a request from `from` for `claim` of `id` visits, and whether it ended at
	/// a publisher. `None` when `from` knows no claim it can reach. A chain longer than
	/// the network loops.
	pub fn chase(&self, from: Node, id: Id, claim: &Path) -> Option<(Vec<Node>, bool)> {
		let broadcast = (claim.clone(), id);
		let (mut at, mut named, mut hops) = (from, None, Vec::new());
		// The relay a request came from, which it never goes back to.
		let mut asker = None;
		while hops.len() <= self.spots.len() {
			let router = match &self.spots[at] {
				Spot::Endpoint { claims, .. } => {
					return Some((
						hops,
						claims.keys().any(|(path, named)| *named == id && within(claim, path)),
					));
				}
				Spot::Relay(router) => router,
			};
			let Some(origin) = named.or_else(|| router.pick_for(&broadcast, asker)) else {
				return (!hops.is_empty()).then_some((hops, false));
			};
			match router.step(origin, &broadcast, asker) {
				// A request names the forwarding node its first hop chose.
				Some(Next::Via(next)) => {
					named = Some(origin);
					hops.push(next);
					asker = Some(at);
					at = next;
				}
				// Past a claim's announcer the next node chooses again.
				Some(Next::Local(next)) => {
					named = None;
					hops.push(next);
					asker = Some(at);
					at = next;
				}
				None => return Some((hops, false)),
			}
		}
		Some((hops, false))
	}

	pub fn kept(&self) -> relay::Kept {
		let mut out = relay::Kept::default();
		for router in (0..self.spots.len()).filter_map(|node| self.router(node)) {
			let kept = router.kept();
			out.routes += kept.routes;
			out.used += kept.used;
			out.hops += kept.hops;
			out.sent += kept.sent;
			out.items += kept.items;
			out.heard += kept.heard;
			out.told += kept.told;
			out.pending += kept.pending;
			out.closed += kept.closed;
			out.waiting += kept.waiting;
		}
		out
	}
}

impl Net for RelaySim {
	fn client(&mut self, node: Node) {
		RelaySim::client(self, node);
	}

	fn link(&mut self, a: Node, b: Node, cost: Metric, tie: Tie) {
		RelaySim::link(self, a, b, cost, tie);
	}

	fn goaway(&mut self, node: Node) {
		RelaySim::goaway(self, node);
	}

	fn open(&mut self, a: Node, b: Node) {
		RelaySim::open(self, a, b);
	}

	fn close(&mut self, a: Node, b: Node) {
		RelaySim::close(self, a, b);
	}

	fn mute(&mut self, node: Node, peer: Node) {
		self.hold(node, peer);
		self.hold(peer, node);
	}

	fn sever(&mut self, node: Node, peer: Node) {
		RelaySim::sever(self, node, peer);
	}

	fn reset(&mut self, node: Node) {
		RelaySim::reset(self, node);
	}

	fn publish(&mut self, node: Node, id: Id) {
		RelaySim::publish(self, node, id);
	}

	fn claim(&mut self, node: Node, claim: &str, live: bool) {
		RelaySim::claim(self, node, claim, live);
	}

	fn ready(&self) -> Vec<(Chan, usize)> {
		RelaySim::ready(self)
	}

	fn step(&mut self, (from, to): Chan) {
		self.deliver(from, to);
	}

	fn tick(&mut self) -> bool {
		RelaySim::tick(self)
	}

	fn chase(&self, from: Node, id: Id) -> Option<(Vec<Node>, bool)> {
		RelaySim::chase(self, from, id, &p(&Mesh::claim(0)))
	}

	fn showing(&self, node: Node, id: Id, claim: &str) -> Option<bool> {
		let shown = self.router(node)?.shown().get(&(id, p(claim)))?;
		Some(shown.available)
	}

	fn sent(&self) -> Sent {
		let (offline, unavailable, starts) = tally(self.events.iter().map(|event| event.kind));
		Sent {
			msgs: self.stats.route_msgs,
			items: self.stats.route_items,
			claims: self.stats.claim_items,
			offline,
			unavailable,
			starts,
		}
	}

	fn held(&self) -> Held {
		let kept = self.kept();
		Held {
			routes: kept.used,
			offers: kept.routes,
			claims: kept.items + kept.heard + kept.told,
			pending: kept.pending,
		}
	}

	fn floors(&self, nodes: &[Node]) -> usize {
		(nodes.iter())
			.filter_map(|&node| self.router(node))
			.map(|router| router.kept().closed)
			.sum()
	}

	fn faults(&self) -> Faults {
		Faults {
			false_ends: multi::false_ends(&self.events),
			revivals: multi::revivals(&self.events),
		}
	}
}

/// It carries every change of the path rule's comparison, and is right whenever it
/// settles.
#[test]
fn the_router_converges_on_every_shape() {
	let mut rng = XorShift(0x6d6f_7100);
	let mut meshes = vec![Mesh::ring(6), Mesh::clique(6, 1), Mesh::clique(4, 3)];
	meshes.extend((0..8).map(|_| Mesh::sparse(6, &mut rng)));
	for mesh in &meshes {
		run(Arm::RELAY, mesh);
	}
}

/// Under churn it settles and is right once it does.
#[test]
fn the_router_settles_after_churn() {
	for two_homes in [false, true] {
		churn(Arm::RELAY, 0..60, two_homes);
	}
}

/// Every failure on every shape of the bake-off: it settles, every relay with a path
/// routes to its publisher, no reader sees an end the publisher never made or a life it
/// had seen end, nothing waits on another node once it settles, and a failure that brings
/// nothing back never shows a reader a claim start again (the gate's only check that the
/// debounce outlasts a failure).
#[test]
fn the_router_carries_every_failure_on_every_shape() {
	carries(Arm::RELAY, 9);
}

/// The same at the quest's largest size, where the debounce still outlasts every failure.
#[test]
#[ignore = "a sweep; run nightly by just test route-sweep"]
fn sweep_the_router_carries_every_failure_at_32_relays() {
	carries(Arm::RELAY, 32);
}

/// The readers' debounce, a hop for each node a route may cross, outlasts the hunting a
/// failure causes: [`carries`] checks a failure that brings nothing back never shows a
/// reader a claim start again, only unavailable for a while. Without it a reader lets go
/// and takes the claim back on most failures, and on every relay when a publisher moves.
#[test]
fn the_debounce_outlasts_a_failure() {
	let undebounced = Arm::Relay(Duration::ZERO);
	let restarted = shapes(9, 2).iter().any(|shape| {
		(fail_only(undebounced, &shape.mesh, false, Some(&[Failure::Move])).iter())
			.any(|(_, row)| row.cost.sent.starts > 0)
	});
	assert!(
		restarted,
		"without a debounce, no move showed a reader a claim start again"
	);
}

/// What one failure's row says, by field.
fn routing(row: &Row) -> Vec<(&'static str, String)> {
	let cost = &row.cost;
	vec![
		("route_msgs", format!("{}", cost.sent.msgs)),
		("claim_items", format!("{}", cost.sent.claims)),
		("settle_rounds", format!("{}", cost.rounds)),
		("starts", format!("{}", cost.sent.starts)),
		("offline", format!("{}", cost.sent.offline)),
		("fed_rounds", format!("{}", cost.right)),
		("stale", format!("{}", cost.stale)),
		("dark", format!("{}", cost.dark)),
		("loops", format!("{}", cost.loops)),
		("settled", format!("{}", cost.settled)),
		("faults", format!("{:?}", row.faults)),
		("pending", format!("{}", row.pending)),
		("hops", format!("{}", row.hops)),
		("right", format!("{:?}", row.right)),
		("answers", format!("{:?}", row.answers)),
	]
}

/// The fields of two rows that differ, each named and shown as the prototype's and this
/// router's.
fn differ(kept: &Row, relay: &Row) -> Vec<(&'static str, String)> {
	(routing(kept).into_iter().zip(routing(relay)))
		.filter(|((_, a), (_, b))| a != b)
		.map(|((field, a), (_, b))| match field {
			"answers" => (field, "answers".to_string()),
			_ => (field, format!("{field} {a}->{b}")),
		})
		.collect()
}

/// Where the router tells a scoped neighbour a claim unavailable that the prototype
/// withdraws, by failure and shape.
const UNAVAILABLE: [(&str, &str); 5] = [
	("home_dies", "two_meshes_one_grant"),
	("home_dies", "two_meshes_two_grants"),
	("home_dies", "three_meshes_chain"),
	("hub_dies_slowly", "three_meshes_chain"),
	("home_dies", "three_meshes_ring"),
];

/// The production router, its readers letting go at once as the prototype's do, gives
/// the prototype's answers on every shape and failure of the bake-off at the same cost:
/// the same next hops for every request once it settles, the same route messages, the
/// same rounds, and the same reader events.
///
/// It sends fewer claims in one case. A relay that loses every route to a forwarding node
/// and then hears a lagging neighbour's copy of its claims within one burst passes them
/// on in the prototype, at a floor its neighbours already hold, on routes it withdraws
/// in the same burst (`home_dies` on `tiers`); this router withdraws those routes first.
///
/// It differs in more, by design (`UNAVAILABLE`). While a claim is known but no route
/// reaches it, the router tells a scoped neighbour what its reader shows, the claim
/// unavailable, where the prototype withdraws it. A relay that loses its last route to
/// the publisher's home before it hears the home's claims withdrawn therefore tells the
/// next mesh the claim unavailable and then lost, and the adopter there passes on both.
/// That costs more claims, and on the two-mesh shapes one more round, and fewer far
/// readers let go and start the claim again. On the ring of grants, both rules route the
/// two ends of one grant to each other for a moment, each on the copy of the claim that
/// came the other way round (`home_dies`); the adopter's unavailable is one more message
/// delivered while that lasts, and it clears in the same round.
///
/// And where a claim moves to another node, the router forwards the new node's route
/// before the old node's withdrawal at every hop, so some readers never see it offline
/// and never start it again: fewer of each, by as many.
///
/// And a request follows a claim only through a neighbour whose copy of the claimant's
/// claims holds it, where the prototype follows the route alone. While links flap, a
/// neighbour's route can arrive before its copy of the claims, and a request through it
/// would come back: fewer loops. Nor does a request ever go back to the relay it came from,
/// where the prototype's circles while a GOAWAY spreads route by route (`transit_goaway` on
/// `sparse`): fewer loops there leave fewer relays stale, for fewer rounds.
#[test]
fn the_router_gives_the_prototypes_answers() {
	let mut out = Vec::new();
	for shape in shapes(9, 2) {
		let kept = fail(Arm::KEPT, &shape.mesh, false);
		let relay = fail(Arm::Relay(Duration::ZERO), &shape.mesh, false);
		assert_eq!(kept.len(), relay.len(), "{}", shape.name);
		for ((failure, kept), (_, relay)) in kept.iter().zip(&relay) {
			let (a, b) = (&kept.cost, &relay.cost);
			let unavailable = UNAVAILABLE.contains(&(failure.as_str(), shape.name));
			// Each reader that never saw the claim go offline also never started it again.
			let kept_up = b.sent.starts < a.sent.starts
				&& a.sent.starts - b.sent.starts == a.sent.offline.saturating_sub(b.sent.offline);
			let excused = |field: &str| match field {
				"starts" | "offline" if kept_up => true,
				"claim_items" if a.sent.claims > b.sent.claims => true,
				"claim_items" => unavailable,
				"settle_rounds" => unavailable && b.rounds == a.rounds + 1,
				"starts" => unavailable && b.sent.starts < a.sent.starts,
				"offline" => unavailable && b.sent.offline < a.sent.offline,
				"loops" if b.loops < a.loops => true,
				"stale" if b.loops < a.loops => b.stale < a.stale,
				"fed_rounds" if b.loops < a.loops => b.right < a.right,
				"loops" => unavailable && shape.name == "three_meshes_ring" && b.loops == a.loops + 1,
				_ => false,
			};
			let fields: Vec<String> = (differ(kept, relay).into_iter())
				.filter(|(field, _)| !excused(field))
				.map(|(_, shown)| shown)
				.collect();
			if !fields.is_empty() {
				out.push(format!("{} on {}: {}", failure.as_str(), shape.name, fields.join(", ")));
			}
		}
	}
	assert!(out.is_empty(), "{}", out.join("\n"));
}

/// Deliver and flush round by round, the clock advancing a hop each, until nothing is in
/// flight and no debounce runs.
pub(super) fn quiesce(sim: &mut RelaySim) {
	for _ in 0..200 {
		let ready = sim.ready();
		for &((from, to), count) in &ready {
			for _ in 0..count {
				sim.deliver(from, to);
			}
		}
		let waiting = sim.tick();
		if ready.is_empty() && !waiting && sim.ready().is_empty() {
			return;
		}
	}
	panic!("never settles");
}

/// A claim that crosses a grant and comes back over another is refused by the relay it
/// left by and by the relay that announced it, since its chain names both: only the
/// adopters named it before, so the exporter took the echo and announced it as its own,
/// and the announcer kept it once its publisher left, a request there going round both
/// meshes. Mesh 0-1 grants the claim to mesh 2-3 at 1, and 3 grants it back to `back`
/// over a dearer grant, so 3 holds 2's copy rather than one of its own.
#[test]
fn a_claim_never_comes_back_over_a_grant() {
	for back in [1, 0] {
		let mut sim = RelaySim::new(5, relay::debounce(HOP));
		sim.client(4);
		sim.publish(4, 100);
		sim.link(4, 0, 1, Tie::Peer);
		sim.link(0, 1, 1, Tie::Peer);
		sim.link(2, 3, 1, Tie::Peer);
		sim.link(1, 2, 1, Tie::Scoped);
		sim.link(3, back, 10, Tie::Scoped);
		sim.claim(4, "live", true);
		quiesce(&mut sim);
		let broadcast = (p("live"), 100);
		let echo = |sim: &RelaySim| sim.router(back).expect("a relay").own().1.contains_key(&broadcast);
		assert_eq!(
			sim.chase(3, 100, &p("live")),
			Some((vec![2, 1, 0, 4], true)),
			"back {back}"
		);
		match back {
			1 => assert!(!echo(&sim), "the exporter took the echo"),
			_ => {
				// Only the announcer's own publisher leaving shows whether it held an echo.
				sim.auto = false;
				sim.claim(4, "live", false);
				sim.deliver(4, 0);
				assert!(!echo(&sim), "the announcer kept the echo");
			}
		}
	}
}

/// Two relays that share a draining neighbour and a scoped link each hold the other's
/// copy of its claim. The copy says it is draining too, so neither prefers it to its own
/// route and the two never trade places.
#[test]
fn a_claim_across_a_grant_keeps_its_drain() {
	let mut sim = RelaySim::new(4, relay::debounce(HOP));
	sim.client(3);
	sim.publish(3, 100);
	sim.link(0, 1, 1, Tie::Peer);
	sim.link(0, 2, 1, Tie::Peer);
	sim.link(1, 2, 1, Tie::Scoped);
	sim.link(3, 0, 1, Tie::Peer);
	sim.claim(3, "live/0", true);
	quiesce(&mut sim);
	// Both read the GOAWAY before either hears from the other.
	sim.goaway(0);
	quiesce(&mut sim);
	let broadcast = (p("live/0"), 100);
	for relay in [1, 2] {
		let router = sim.router(relay).expect("a relay");
		assert_eq!(router.pick(&broadcast), Some(sim.id(0)), "relay {relay}");
	}
}

/// A scoped neighbour that sends GOAWAY is draining for the claims it gave, so a node
/// holding the same claim from another neighbour announces that one instead.
#[test]
fn a_scoped_neighbour_draining_drains_its_claims() {
	// A publisher on 0 and 2, each of which grants 1 the claim, 0 the cheaper.
	let mut sim = RelaySim::new(4, relay::debounce(HOP));
	sim.client(3);
	sim.publish(3, 100);
	sim.link(3, 0, 1, Tie::Peer);
	sim.link(3, 2, 1, Tie::Peer);
	sim.link(0, 1, 1, Tie::Scoped);
	sim.link(2, 1, 2, Tie::Scoped);
	sim.claim(3, "live/0", true);
	quiesce(&mut sim);
	let broadcast = (p("live/0"), 100);
	let source = |sim: &RelaySim| sim.router(1).expect("a relay").step(sim.id(1), &broadcast, None);
	assert_eq!(source(&sim), Some(Next::Local(0)));
	sim.goaway(0);
	quiesce(&mut sim);
	assert_eq!(source(&sim), Some(Next::Local(2)));
}

/// A routing neighbour gone stale drains every route through it, at the relays past it
/// too, so a request two hops away moves to the path around it; heard again, it takes
/// the route back.
#[test]
fn a_stale_neighbour_drains_its_routes_until_heard() {
	// A publisher on 0; 3 reaches it through 1, or dearer through 2, and 4 through 3.
	let mut sim = RelaySim::new(6, relay::debounce(HOP));
	sim.client(5);
	sim.publish(5, 100);
	sim.link(5, 0, 1, Tie::Peer);
	sim.link(0, 1, 1, Tie::Peer);
	sim.link(0, 2, 1, Tie::Peer);
	sim.link(1, 3, 1, Tie::Peer);
	sim.link(2, 3, 3, Tie::Peer);
	sim.link(3, 4, 1, Tie::Peer);
	sim.claim(5, "live", true);
	quiesce(&mut sim);
	let near = Some((vec![3, 1, 0, 5], true));
	assert_eq!(sim.chase(4, 100, &p("live")), near);

	sim.stale(1, 0, true);
	quiesce(&mut sim);
	assert_eq!(sim.chase(4, 100, &p("live")), Some((vec![3, 2, 0, 5], true)));

	sim.stale(1, 0, false);
	quiesce(&mut sim);
	assert_eq!(sim.chase(4, 100, &p("live")), near);
}

/// A stale publisher drains the claims it gave, at the relays they reach too, so a
/// request moves to its other uplink; heard again, it takes the claims back, unless it
/// sent GOAWAY meanwhile, which lasts.
#[test]
fn a_stale_publisher_drains_its_claims_until_heard() {
	// A publisher with uplinks 0 and 1; 2 reaches 0 cheaper, and 3 through 2.
	let mut sim = RelaySim::new(5, relay::debounce(HOP));
	sim.client(4);
	sim.publish(4, 100);
	sim.link(4, 0, 1, Tie::Peer);
	sim.link(4, 1, 1, Tie::Peer);
	sim.link(0, 2, 1, Tie::Peer);
	sim.link(1, 2, 5, Tie::Peer);
	sim.link(2, 3, 1, Tie::Peer);
	sim.claim(4, "live", true);
	quiesce(&mut sim);
	let near = Some((vec![2, 0, 4], true));
	let far = Some((vec![2, 1, 4], true));
	assert_eq!(sim.chase(3, 100, &p("live")), near);

	sim.stale(0, 4, true);
	quiesce(&mut sim);
	assert_eq!(sim.chase(3, 100, &p("live")), far);

	sim.stale(0, 4, false);
	quiesce(&mut sim);
	assert_eq!(sim.chase(3, 100, &p("live")), near);

	sim.stale(0, 4, true);
	sim.goaway_to(0, 4);
	sim.stale(0, 4, false);
	quiesce(&mut sim);
	assert_eq!(sim.chase(3, 100, &p("live")), far, "a GOAWAY outlasts staleness");
}

/// A relay that takes a newer copy of a node's claims from another neighbour tells its
/// own neighbours the floor even when nothing in the copy differs from what it had, so
/// one that heard a claim in between, by a route since gone, lets go of it.
#[test]
fn a_newer_floor_travels_with_nothing_changed() {
	// 0 announces. 3 hears it through 1, and later 2; 4 hears it through 3 and 5.
	let mut sim = RelaySim::new(7, relay::debounce(HOP));
	sim.client(6);
	sim.publish(6, 100);
	for (a, b) in [(0, 1), (0, 2), (1, 3), (3, 4), (0, 5), (5, 4), (6, 0)] {
		sim.link(a, b, 1, Tie::Peer);
	}
	sim.claim(6, "live/a", true);
	quiesce(&mut sim);
	let shown = |sim: &RelaySim, relay: Node| sim.showing(relay, 100, "live/b");

	// 3 misses the claim starting, which reaches 4 through 5.
	sim.hold(1, 3);
	sim.hold(4, 3);
	sim.claim(6, "live/b", true);
	quiesce(&mut sim);
	assert_eq!((shown(&sim, 3), shown(&sim, 4)), (None, Some(true)));

	// 5 misses it ending, and then 4 loses its route through 5.
	sim.hold(0, 5);
	sim.claim(6, "live/b", false);
	quiesce(&mut sim);
	sim.close(5, 4);
	quiesce(&mut sim);
	assert_eq!(shown(&sim, 4), Some(true), "nothing has told it yet");

	// 3 hears a newer copy from 2 that matches what it holds.
	sim.link(2, 3, 1, Tie::Peer);
	quiesce(&mut sim);
	assert_eq!(shown(&sim, 4), None);
}

/// What a relay tells an endpoint or scoped neighbour of a claim, as it reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Said {
	Live,
	Unavailable,
	Lost,
	Ended,
}

/// A mesh where relay 1 serves a viewer endpoint asking for the whole tree, and a scoped
/// neighbour, relay 2, which relay 3 reads beyond. The publisher's home is relay 0, and
/// relay 5 is the one it moves to.
mod watch {
	use super::*;

	pub const HOME: Node = 0;
	pub const RELAY: Node = 1;
	pub const SCOPED: Node = 2;
	pub const FAR: Node = 3;
	pub const PUBLISHER: Node = 4;
	pub const NEXT: Node = 5;
	pub const VIEWER: Node = 6;
	pub const CLAIM: &str = "live";

	/// The mesh, settled, with relay 2's grant open or still to open.
	pub fn mesh(granted: bool) -> RelaySim {
		let mut sim = RelaySim::new(7, relay::debounce(HOP));
		sim.client(PUBLISHER);
		sim.publish(PUBLISHER, 100);
		sim.client(VIEWER);
		sim.link(HOME, RELAY, 1, Tie::Peer);
		sim.link(NEXT, RELAY, 1, Tie::Peer);
		if granted {
			sim.link(RELAY, SCOPED, 1, Tie::Scoped);
		}
		sim.link(SCOPED, FAR, 1, Tie::Peer);
		sim.link(PUBLISHER, HOME, 1, Tie::Peer);
		sim.link(VIEWER, RELAY, 1, Tie::Peer);
		sim.ask(VIEWER, RELAY, "");
		sim.claim(PUBLISHER, CLAIM, true);
		quiesce(&mut sim);
		sim
	}

	/// What relay 1 told `to` of the claim from the `since`th change on, each with when it
	/// arrived, a run of the same kind said once.
	pub fn said(sim: &RelaySim, to: Node, since: usize) -> Vec<(Instant, Said)> {
		let mut out: Vec<(Instant, Said)> = Vec::new();
		for told in &sim.told[since..] {
			if (told.from, told.to, &told.claim) != (RELAY, to, &p(CLAIM)) {
				continue;
			}
			let said = match &told.change {
				relay::Change::Live(claim) if claim.unavailable => Said::Unavailable,
				relay::Change::Live(_) => Said::Live,
				relay::Change::Lost => Said::Lost,
				relay::Change::Ended => Said::Ended,
			};
			if out.last().is_none_or(|(_, last)| *last != said) {
				out.push((told.at, said));
			}
		}
		out
	}

	/// What `node`'s reader showed from the `since`th event on.
	pub fn read(sim: &RelaySim, node: Node, since: usize) -> Vec<Kind> {
		(sim.events[since..].iter())
			.filter(|seen| seen.node == node)
			.map(|seen| seen.kind)
			.collect()
	}

	/// Deliver every message ready now, the first half of a round. Whether any was.
	pub fn deliver(sim: &mut RelaySim) -> bool {
		let ready = sim.ready();
		for &((from, to), count) in &ready {
			for _ in 0..count {
				sim.deliver(from, to);
			}
		}
		!ready.is_empty()
	}
}

/// An endpoint or scoped neighbour is told what the relay's own reader shows, never more:
/// unavailable at once and never withdrawn while the claim is known or may return, and
/// lost only when the relay's reader goes offline. A publisher that moves leaves a viewer
/// and a scoped neighbour unavailable for a hop and then live again, and the mesh beyond
/// the grant sees the same, with no withdrawal and no new start. A publisher that leaves
/// is withdrawn one debounce later, and the mesh beyond the grant lets it go then too;
/// one that ends its claim is withdrawn at once.
#[test]
fn a_viewer_is_told_what_the_relay_reads() {
	use watch::*;
	let kinds = |said: Vec<(Instant, Said)>| said.into_iter().map(|(_, said)| said).collect::<Vec<_>>();
	let mut sim = mesh(true);
	for to in [VIEWER, SCOPED] {
		assert_eq!(kinds(said(&sim, to, 0)), [Said::Live], "{to} before");
	}

	// The move the bake-off's `Failure::Move` makes.
	let (told, events) = (sim.told.len(), sim.events.len());
	sim.close(PUBLISHER, HOME);
	sim.link(PUBLISHER, NEXT, 1, Tie::Peer);
	quiesce(&mut sim);
	for to in [VIEWER, SCOPED] {
		assert_eq!(
			kinds(said(&sim, to, told)),
			[Said::Unavailable, Said::Live],
			"{to} on a move"
		);
	}
	assert_eq!(read(&sim, RELAY, events), [Kind::Unavailable, Kind::Available]);
	assert_eq!(
		read(&sim, FAR, events),
		[Kind::Unavailable, Kind::Available],
		"beyond the grant"
	);

	// A failure that brings nothing back.
	let (told, events, left) = (sim.told.len(), sim.events.len(), sim.now());
	sim.close(PUBLISHER, NEXT);
	// As `quiesce`, noting when the mesh beyond the grant lets the claim go.
	let mut far = None;
	for _ in 0..200 {
		let delivered = deliver(&mut sim);
		let waiting = sim.tick();
		if far.is_none() && read(&sim, FAR, events).contains(&Kind::Offline) {
			far = Some(sim.now());
		}
		if !delivered && !waiting && sim.ready().is_empty() {
			break;
		}
	}
	for to in [VIEWER, SCOPED] {
		let said = said(&sim, to, told);
		assert_eq!(kinds(said.clone()), [Said::Unavailable, Said::Lost], "{to} on a leave");
		let (unavailable, lost) = (said[0].0, said[1].0);
		assert!(unavailable <= left.saturating_add(2 * HOP), "{to}: told at once");
		assert!(
			lost >= left.saturating_add(relay::debounce(HOP)),
			"{to}: lost only after the debounce"
		);
	}
	assert_eq!(read(&sim, RELAY, events), [Kind::Unavailable, Kind::Offline]);
	assert_eq!(
		read(&sim, FAR, events),
		[Kind::Unavailable, Kind::Offline],
		"beyond the grant"
	);
	// It showed the claim unavailable from the start, so it waits no second debounce.
	let lost = said(&sim, SCOPED, told)[1].0;
	let far = far.expect("offline beyond the grant");
	assert!(
		far <= lost.saturating_add(2 * HOP),
		"beyond the grant: {far:?}, told lost {lost:?}"
	);

	// A publisher that ends its claim is withdrawn at once, as ended.
	let mut sim = mesh(true);
	let (told, events) = (sim.told.len(), sim.events.len());
	sim.claim(PUBLISHER, CLAIM, false);
	quiesce(&mut sim);
	for to in [VIEWER, SCOPED] {
		assert_eq!(kinds(said(&sim, to, told)), [Said::Ended], "{to} on an end");
	}
	assert_eq!(read(&sim, FAR, events), [Kind::End], "beyond the grant");
}

/// A gateway whose first session to the mesh opens while the claim it is told is
/// unavailable takes none: nothing can serve it, so the gateway's reader shows nothing,
/// it announces nothing, and no route starts toward it. Its mesh hears of the claim one
/// message after the gateway is told it is live again, and never if it is lost.
#[test]
fn a_gateway_takes_no_claim_it_first_hears_unavailable() {
	use watch::*;
	let kinds = |said: Vec<(Instant, Said)>| said.into_iter().map(|(_, said)| said).collect::<Vec<_>>();
	for returns in [true, false] {
		let mut sim = mesh(false);
		let (told, events, left) = (sim.told.len(), sim.events.len(), sim.now());
		sim.close(PUBLISHER, HOME);
		// Bounded as `quiesce` is, so a relay that never reads the claim unavailable fails.
		for _ in 0..200 {
			if !read(&sim, RELAY, events).is_empty() {
				break;
			}
			deliver(&mut sim);
			sim.tick();
		}
		assert_eq!(read(&sim, RELAY, events), [Kind::Unavailable]);
		let route_msgs = sim.stats.route_msgs;
		sim.link(RELAY, SCOPED, 1, Tie::Scoped);
		for _ in 0..3 {
			deliver(&mut sim);
			sim.tick();
		}
		assert!(
			sim.now() < left.saturating_add(relay::debounce(HOP)),
			"under the debounce"
		);
		assert_eq!(
			kinds(said(&sim, SCOPED, told)),
			[Said::Unavailable],
			"returns: {returns}"
		);
		let gateway = sim.id(SCOPED);
		let unseen = |sim: &RelaySim| {
			assert!(
				sim.router(SCOPED).expect("a relay").own().1.is_empty(),
				"the gateway takes nothing"
			);
			assert!(read(sim, SCOPED, events).is_empty(), "the gateway's reader");
			assert!(read(sim, FAR, events).is_empty(), "its mesh");
			assert!(
				!sim.router(FAR).expect("a relay").routes().contains(&gateway),
				"no route to it"
			);
			assert_eq!(sim.stats.route_msgs, route_msgs, "no route message");
			assert_eq!(sim.chase(FAR, 100, &p(CLAIM)), None);
		};
		unseen(&sim);

		if !returns {
			quiesce(&mut sim);
			assert_eq!(kinds(said(&sim, SCOPED, told)), [Said::Unavailable, Said::Lost]);
			unseen(&sim);
			continue;
		}
		sim.link(PUBLISHER, NEXT, 1, Tie::Peer);
		let mut heard = None;
		for _ in 0..200 {
			let delivered = deliver(&mut sim);
			if heard.is_none() && !read(&sim, FAR, events).is_empty() {
				heard = Some(sim.now());
			}
			let waiting = sim.tick();
			if !delivered && !waiting && sim.ready().is_empty() {
				break;
			}
		}
		let said = said(&sim, SCOPED, told);
		assert_eq!(kinds(said.clone()), [Said::Unavailable, Said::Live]);
		assert_eq!(read(&sim, SCOPED, events), [Kind::Start]);
		assert_eq!(read(&sim, FAR, events), [Kind::Start], "its mesh");
		assert_eq!(
			heard,
			Some(said[1].0.saturating_add(HOP)),
			"one message after the gateway"
		);
		assert_eq!(
			sim.chase(FAR, 100, &p(CLAIM)),
			Some((vec![SCOPED, RELAY, NEXT, PUBLISHER], true))
		);
		assert!(
			sim.router(FAR).expect("a relay").routes().contains(&gateway),
			"a route to it"
		);
	}
}

/// A route learned over an upstream link is marked, and a marked route is never sent over
/// another upstream link. Relay 3 hears two routes of equal rank to relay 0: through 2,
/// over a link it marked upstream, and through 1, over a peer link. Were the mark below the
/// next hop in use, 3 would keep whichever came first, and with 2's first 4 would be
/// offered nothing. Unmarked first, 3 moves to 1's route whichever came first, and offers
/// it to 4, its own upstream.
#[test]
fn an_equal_route_in_use_never_leaves_a_neighbour_without_one() {
	let settled = |first: Node, second: Node| {
		let mut sim = RelaySim::new(6, relay::debounce(HOP));
		sim.client(5);
		sim.publish(5, 100);
		sim.link(5, 0, 1, Tie::Peer);
		sim.link(0, 1, 1, Tie::Peer);
		sim.link(0, 2, 1, Tie::Peer);
		sim.link(3, 2, 1, Tie::Up);
		sim.link(3, 1, 1, Tie::Peer);
		sim.link(3, 4, 1, Tie::Up);
		let origin = sim.id(0);
		let via = |sim: &RelaySim, relay: Node| sim.router(relay)?.best(origin).map(|(via, _)| via);
		sim.hold(second, 3);
		sim.claim(5, "live/0", true);
		quiesce(&mut sim);
		assert_eq!(via(&sim, 3), Some(first));
		sim.release(second, 3);
		quiesce(&mut sim);
		(via(&sim, 3), via(&sim, 4).is_some(), sim.showing(4, 100, "live/0"))
	};
	assert_eq!(settled(1, 2), (Some(1), true, Some(true)), "the unmarked route first");
	assert_eq!(settled(2, 1), (Some(1), true, Some(true)), "the marked route first");
}

/// Under `claimed` a relay offers a route to itself from its first claim on, for good.
/// Relay 2 has no endpoint: it can only announce a claim relay 1 grants it. Relay 1 grants
/// its closest claim, unless that is the one relay 2 granted it. 2's grant, over 2's cheap
/// route to 0, beats 1's own dear route. If 2's grant reaches 1 first, 1 never grants 2
/// anything and 2 never announces. If 1 hears 0's claim first, it grants it to 2, which
/// announces; 1 then takes 2's cheaper grant and withdraws its own, and 2 keeps a route
/// to itself with no claim behind it. A known limit, as in the prototype.
#[test]
fn whether_a_relay_announces_hangs_on_arrival_order() {
	let settled = |late: (Node, Node)| {
		let mut sim = RelaySim::new(4, relay::debounce(HOP));
		sim.client(3);
		sim.publish(3, 100);
		sim.link(3, 0, 1, Tie::Peer);
		sim.link(0, 2, 1, Tie::Peer);
		sim.link(0, 1, 3, Tie::Peer);
		sim.link(1, 2, 1, Tie::Scoped);
		sim.hold(late.0, late.1);
		sim.claim(3, "live/0", true);
		quiesce(&mut sim);
		sim.release(late.0, late.1);
		quiesce(&mut sim);
		let relay = sim.router(2).expect("a relay");
		let claimed = relay.step(sim.id(2), &(p("live/0"), 100), None).is_some();
		let routed = sim.router(0).expect("a relay").best(sim.id(2)).is_some();
		(relay.announced(), claimed, routed)
	};
	assert_eq!(settled((0, 1)), (false, false, false), "2's grant first");
	assert_eq!(settled((2, 1)), (true, false, true), "0's claim first at 1");
}

/// The floor's growth with identities that never return: each round a relay under a new
/// identity joins a ring as a chord with a publisher of its own, announces, and leaves for
/// good. A floor no heard route joins is kept only while such floors number no more than
/// the pairs heard routes join, so the departures stop adding to the table once those
/// floors fill that room.
#[test]
fn a_relay_that_leaves_for_good_takes_its_floors() {
	let (stable, rounds) = (8, 12);
	let mut sim = RelaySim::new(stable + 2 * rounds + 1, relay::debounce(HOP));
	let home = stable + 2 * rounds;
	sim.client(home);
	sim.publish(home, 1);
	for a in 0..stable {
		sim.link(a, (a + 1) % stable, 1, Tie::Peer);
	}
	sim.link(home, 0, 1, Tie::Peer);
	sim.claim(home, "live/0", true);
	quiesce(&mut sim);
	let floors = |sim: &RelaySim| -> Vec<usize> {
		(0..stable)
			.map(|relay| sim.router(relay).expect("a relay").kept().closed)
			.collect()
	};
	assert_eq!(floors(&sim), vec![0; stable]);
	let mut sums = Vec::new();
	for round in 0..rounds {
		let (relay, client) = (stable + 2 * round, stable + 2 * round + 1);
		let (a, b) = (round % stable, (round + stable / 2) % stable);
		sim.client(client);
		sim.publish(client, 100 + round as Id);
		sim.link(relay, a, 1, Tie::Peer);
		sim.link(relay, b, 1, Tie::Peer);
		sim.link(client, relay, 1, Tie::Peer);
		sim.claim(client, &format!("live/r{round}"), true);
		quiesce(&mut sim);
		for peer in [a, b, client] {
			sim.close(relay, peer);
		}
		quiesce(&mut sim);
		let kept = floors(&sim);
		println!("after {} departures: {kept:?}", round + 1);
		// Two sessions each, a pair each way.
		assert!(kept.iter().all(|&entries| entries <= 4 * (round + 1)), "{kept:?}");
		sums.push(kept.iter().sum::<usize>());
	}
	let (early, late) = sums.split_at(rounds / 2);
	let most = early.iter().max().expect("a round");
	assert!(late.iter().all(|sum| sum <= most), "{sums:?}");
}

/// What the floors cost on the bake-off's shapes as half the relays restart, one at a
/// time and over and over, each under a new Relay ID: the floor entries a relay of the
/// other half, which never restarts, holds on average after each round of restarts. A
/// restart clears a relay's own table, so a restarted relay's says nothing about growth.
#[test]
#[ignore = "a benchmark; run nightly by just test route-bench"]
fn benchmark_relay_floor_growth() {
	println!("shape,relays,links,replaced,floors_per_lasting_relay");
	for relays in [12, 32] {
		for shape in shapes(relays, 2) {
			let mesh = &shape.mesh;
			// The odd relays come and go; the even ones, every publisher's first home
			// among them, stay.
			let replaced: Vec<Node> = (1..mesh.relays).step_by(2).collect();
			let lasting: Vec<Node> = (0..mesh.relays).step_by(2).collect();
			let mut sim = RelaySim::new(mesh.relays + mesh.homes.len(), relay::debounce(HOP));
			sim.unchecked();
			let mut lab = Lab::with(Box::new(sim), mesh);
			let mut count = 0;
			for _ in 0..4 {
				for &relay in &replaced {
					lab.crash(relay);
					lab.settle();
					lab.revive(relay);
					lab.settle();
					count += 1;
				}
				let held = lab.net.floors(&lasting);
				println!(
					"{},{},{},{count},{:.1}",
					shape.name,
					mesh.relays,
					mesh.links.len(),
					held as f64 / lasting.len() as f64,
				);
			}
		}
	}
}

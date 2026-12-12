//! What one session has yet to send its peer, kept as large as the state it changes.
//!
//! The router queues every change as it happens, while the peer reads at its own pace. A
//! log of those changes grows with how often the table changes while the peer falls
//! behind, so the outbox keeps only where each route and claim must end up, against what
//! the peer already holds, and sends that once the session's writer is ready: a peer that
//! falls behind reads one delta of the table, however often it changed meanwhile.
//! Once several origins compete for the writer, let their delta finish. Further changes
//! coalesce into the next delta so a busy origin cannot keep a withdrawal waiting forever.
//!
//! What it sends is what the router would have, but coalesced: each route's latest offer,
//! and each claimant's claims as of its latest floor. A route withdrawn and offered again
//! is ended first, so the peer drops its copy as the router assumed. A claim that started
//! and went while queued is never sent. Markers (`Edited`, `Synced`) are never moved:
//! what was queued before one goes before it. Within that, a closed session (`Dead`) goes
//! first, while the routes it names stand at the peer. Send each origin's complete delta
//! at its latest floor, ordering replacements at a path before withdrawals. Only a cycle
//! of moves can force a gap after coalescing, since no origin in the cycle can go first
//! without withdrawing a claim. For endpoint or scoped announcements, withdrawals make
//! room first, unless what arrives at its path stands in for it.
//!
//! A peer that keeps up never meets any of that: what the router queues waits as queued
//! while the outbox holds nothing coalesced, until a later flush brings it past [`RAW`]
//! changes, when all of it is coalesced until sent.

use std::{
	collections::{BTreeMap, BTreeSet, VecDeque, btree_map::Entry},
	sync::Arc,
};

use crate::Path;

use super::{Broadcast, Change, Claim, Msg, Output};
use crate::route::{
	Rev,
	relay::{Edit, Hop, NodeName, Offer, Queued, precedence},
};

/// How many changes later flushes may add to what waits as queued before the outbox
/// coalesces it: a peer reading a little behind is still sent each change as queued.
pub(super) const RAW: usize = 64;

/// What a session has yet to act on.
#[derive(Default)]
pub(super) struct Outbox {
	/// Edits of what this node asks the peer for, oldest first. They answer nothing the
	/// peer asked, so they order with nothing else sent.
	asks: VecDeque<Edit>,
	/// What the router queued, as it queued it, while `epochs` is empty.
	raw: VecDeque<Queued<crate::Identity, super::Attr>>,
	/// The flush of the router `raw` last took a message from.
	flush: u64,
	/// How many changes `raw` holds.
	weight: usize,
	/// What it has yet to send, cut at each marker, oldest first.
	epochs: VecDeque<Epoch>,
	/// The route of each forwarding node the peer holds from this node, as sent.
	wire: BTreeMap<NodeName, Wired>,
	/// Sequence for breaking ties between independent claims messages.
	seq: u64,
	pub serve: VecDeque<Output>,
	/// The session is leaving: it sends nothing more.
	muted: bool,
	/// Coalesce everything, as if the peer had fallen behind.
	#[cfg(test)]
	eager: bool,
}

/// A route the peer holds.
struct Wired {
	path: Arc<[Hop]>,
	/// A closed session it names ended it at the peer, until the next offer.
	ended: bool,
}

/// What was queued between two markers, and the markers that close it.
#[derive(Default)]
struct Epoch {
	/// The routes and claims of each forwarding node.
	origins: BTreeMap<NodeName, Origin>,
	phase: Phase,
	/// Closed sessions to name, each with its far end, in the order the router named them.
	dead: VecDeque<(Hop, NodeName)>,
	/// Nodes that sent GOAWAY.
	drain: BTreeSet<NodeName>,
	/// Claims to announce.
	arrive: BTreeMap<Broadcast, Arrive>,
	/// Claims the peer holds that go, and why.
	depart: BTreeMap<Broadcast, Change>,
	/// Those of `depart` another claim arriving at the same path stands in for, which go
	/// once it arrived.
	replaced: BTreeMap<Broadcast, Change>,
	/// The markers after it: nothing queued later joins it.
	markers: VecDeque<Marker>,
}

#[derive(Default)]
enum Phase {
	#[default]
	Collecting,
	Offering,
	/// Claims and route withdrawals in reverse send order, fixed until sent.
	Ordered(Vec<NodeName>),
}

enum Marker {
	/// An `Edited`, which drops every route at both sides when `cleared`.
	Edited {
		cleared: bool,
	},
	Synced(Path),
}

/// What to send of one forwarding node's route.
#[derive(Default)]
enum Route {
	/// Nothing.
	#[default]
	Same,
	Offer(Offer),
	/// End the route the peer holds.
	End,
	/// End the route the peer holds, then offer this one: its copy of the claims starts
	/// empty again, as the router assumes after a withdrawal.
	Reset(Offer),
}

/// One forwarding node's route and claims to send.
struct Origin {
	route: Route,
	/// The peer's copy of the claims starts empty before these: the route starts here.
	fresh: bool,
	claims: BTreeMap<Broadcast, Pending>,
	/// The newest floor queued, even when the changes cancel out.
	floor: Option<Rev>,
	/// When its newest claims message was queued.
	seq: u64,
}

struct Pending {
	change: Change,
	/// The peer held the claim before this epoch.
	held: bool,
}

/// A claim to announce to an endpoint or scoped neighbour.
struct Arrive {
	claim: Claim,
	/// The peer held the claim before this epoch.
	held: bool,
	/// The claim's run as it was available, when it turned unavailable since: a neighbour
	/// takes a run only once told it available, so that goes first.
	taken: Option<Claim>,
}

impl Origin {
	fn new(route: Route, fresh: bool) -> Self {
		Self {
			route,
			fresh,
			claims: BTreeMap::new(),
			floor: None,
			seq: 0,
		}
	}

	/// The peer drops its copy of the claims.
	fn clear(&mut self) {
		self.claims.clear();
		self.floor = None;
		self.fresh = true;
	}

	/// Queue one claims message's changes, with whether the peer held each claim before
	/// it as the router sees it.
	fn queue(&mut self, changes: Vec<(Broadcast, Change)>, mut existed: Vec<bool>) {
		existed.resize(changes.len(), true);
		for ((broadcast, change), existed) in changes.into_iter().zip(existed) {
			self.change(broadcast, change, existed);
		}
	}

	fn change(&mut self, broadcast: Broadcast, change: Change, existed: bool) {
		let live = matches!(change, Change::Live(_));
		let fresh = self.fresh;
		match self.claims.entry(broadcast) {
			Entry::Vacant(entry) => {
				let held = existed && !fresh;
				if live || held {
					entry.insert(Pending { change, held });
				}
			}
			Entry::Occupied(mut entry) => {
				// A claim the peer never held that goes again is never sent.
				match live || entry.get().held {
					true => entry.get_mut().change = change,
					false => _ = entry.remove(),
				}
			}
		}
	}

	/// Whether it has nothing left to send.
	fn idle(&self) -> bool {
		matches!(self.route, Route::Same) && self.floor.is_none()
	}
}

impl Epoch {
	/// Only the front epoch can be partway through sending its routes. A slow
	/// writer therefore adds at most one extra delta between markers.
	fn accepts_changes(&self) -> bool {
		self.markers.is_empty() && matches!(self.phase, Phase::Collecting)
	}

	fn is_empty(&self) -> bool {
		self.origins.is_empty()
			&& self.dead.is_empty()
			&& self.drain.is_empty()
			&& self.arrive.is_empty()
			&& self.depart.is_empty()
			&& self.replaced.is_empty()
	}

	/// The next message of what was queued before the markers, or `None` once all of it
	/// is sent or says nothing to the peer as `wire` stands.
	fn next(&mut self, wire: &BTreeMap<NodeName, Wired>) -> Option<Msg> {
		// A lone origin can still cancel its pending claims after the offer.
		// Once origins compete, none may keep jumping ahead of the others.
		if self.origins.len() > 1 && matches!(self.phase, Phase::Collecting) {
			self.phase = Phase::Offering;
		}
		let live = |wire: &BTreeMap<NodeName, Wired>, named: &dyn Fn(&Hop) -> bool| {
			(wire.values()).any(|wired| !wired.ended && wired.path.iter().any(named))
		};
		// A closed session, while the routes naming it stand at the peer: those the router
		// sent since come after it, and a route the peer no longer holds names nothing.
		while let Some((hop, far)) = self.dead.pop_front() {
			if live(wire, &|named| *named == hop) {
				return Some(Msg::Dead { hop, far });
			}
		}
		// A draining node, before a route naming it goes.
		let draining = (self.drain.iter()).find(|node| live(wire, &|hop| hop.node == **node));
		if let Some(node) = draining.copied() {
			self.drain.remove(&node);
			return Some(Msg::Drain { node });
		}
		if let Some(msg) = self.next_origin() {
			return Some(msg);
		}
		// What starts or changes, before any claim of it.
		let offered =
			(self.origins.iter_mut()).find(|(_, origin)| matches!(origin.route, Route::Offer(_) | Route::Reset(_)));
		if let Some((&id, origin)) = offered {
			let msg = match std::mem::take(&mut origin.route) {
				Route::Reset(offer) if wire.contains_key(&id) => {
					origin.route = Route::Offer(offer);
					Msg::Route {
						origin: id,
						offer: None,
					}
				}
				Route::Reset(offer) | Route::Offer(offer) => Msg::Route {
					origin: id,
					offer: Some(offer),
				},
				Route::Same | Route::End => unreachable!("found above"),
			};
			if origin.idle() {
				self.origins.remove(&id);
			}
			return Some(msg);
		}
		// Claims of a route the peer does not hold say nothing to it.
		self.origins.retain(|id, _| wire.contains_key(id));
		if !self.origins.is_empty() {
			self.phase = Phase::Ordered(self.order_origins());
			return self.next_origin();
		}
		// A draining node a route sent here names.
		while let Some(node) = self.drain.pop_first() {
			if live(wire, &|hop| hop.node == node) {
				return Some(Msg::Drain { node });
			}
		}
		// What goes first, making room for what arrives, unless something arrives at its
		// path to stand in for it.
		while let Some(entry) = self.depart.first_entry() {
			let (broadcast, change) = entry.remove_entry();
			let below = self.arrive.range(..&broadcast).next_back();
			let above = self.arrive.range(&broadcast..).next();
			if below
				.into_iter()
				.chain(above)
				.any(|(arriving, _)| arriving.0 == broadcast.0)
			{
				self.replaced.insert(broadcast, change);
				continue;
			}
			let changes = vec![(broadcast, change)];
			return Some(Msg::Announce { changes });
		}
		if let Some(mut entry) = self.arrive.first_entry() {
			let broadcast = entry.key().clone();
			let claim = match entry.get_mut().taken.take() {
				Some(taken) => {
					entry.get_mut().held = true;
					taken
				}
				None => entry.remove().claim,
			};
			let changes = vec![(broadcast, Change::Live(claim))];
			return Some(Msg::Announce { changes });
		}
		if let Some((broadcast, change)) = self.replaced.pop_first() {
			let changes = vec![(broadcast, change)];
			return Some(Msg::Announce { changes });
		}
		None
	}

	/// Visit each replacement before the origin withdrawing its path. A floor must
	/// describe a complete revision even if a peer saw it via a different route.
	fn order_origins(&self) -> Vec<NodeName> {
		if self.origins.len() <= 1 {
			return self.origins.keys().copied().collect();
		}
		let mut order = Vec::with_capacity(self.origins.len());
		let mut arrivals = BTreeMap::<&Path, Vec<NodeName>>::new();
		let mut roots = Vec::new();
		for (&id, origin) in &self.origins {
			if matches!(origin.route, Route::End) {
				continue;
			}
			roots.push((origin.seq, id));
			for ((path, _), pending) in &origin.claims {
				if matches!(pending.change, Change::Live(_)) {
					arrivals.entry(path).or_default().push(id);
				}
			}
		}

		// Iterative depth-first traversal: peer-controlled chains can be deep. Consume
		// each arrival once, even if many origins withdraw the same path. A visited
		// origin has either finished or is an ancestor, in which case the move cycles.
		let visit = |id| {
			let paths = self.origins[&id]
				.claims
				.iter()
				.filter_map(|((path, _), pending)| (!matches!(pending.change, Change::Live(_))).then_some(path));
			(id, paths.peekable())
		};
		roots.sort_unstable();
		let mut visited = BTreeSet::new();
		let mut stack = Vec::new();
		for (_, root) in roots {
			if !visited.insert(root) {
				continue;
			}
			stack.push(visit(root));
			while let Some((id, paths)) = stack.last_mut() {
				let Some(path) = paths.peek() else {
					order.push(*id);
					stack.pop();
					continue;
				};
				if let Some(next) = arrivals.get_mut(path).and_then(Vec::pop) {
					if visited.insert(next) {
						stack.push(visit(next));
					}
				} else {
					paths.next();
				}
			}
		}
		// Route withdrawals follow all replacement claims.
		order.extend(
			self.origins
				.iter()
				.filter_map(|(&id, origin)| matches!(origin.route, Route::End).then_some(id)),
		);
		order.reverse();
		order
	}

	fn next_origin(&mut self) -> Option<Msg> {
		let Phase::Ordered(order) = &mut self.phase else {
			return None;
		};
		let id = order.pop()?;
		let origin = self.origins.remove(&id).expect("scheduled origin");
		if matches!(origin.route, Route::End) {
			return Some(Msg::Route {
				origin: id,
				offer: None,
			});
		}
		let changes = origin
			.claims
			.into_iter()
			.map(|(broadcast, pending)| (broadcast, pending.change))
			.collect();
		Some(Msg::Claims {
			origin: id,
			changes,
			floor: origin.floor.expect("scheduled revision"),
		})
	}
}

impl Outbox {
	/// Whether nothing is left to send.
	pub fn is_empty(&self) -> bool {
		self.asks.is_empty() && self.raw.is_empty() && self.epochs.is_empty()
	}

	/// Drop the epochs at either end left with nothing to send, so none is ever held.
	fn trim(&mut self) {
		let spent = |epoch: &Epoch| epoch.is_empty() && epoch.markers.is_empty();
		while self.epochs.front().is_some_and(spent) {
			self.epochs.pop_front();
		}
		while self.epochs.back().is_some_and(spent) {
			self.epochs.pop_back();
		}
	}

	/// The epoch what is queued now joins.
	fn open(&mut self) -> &mut Epoch {
		if self.epochs.back().is_none_or(|epoch| !epoch.accepts_changes()) {
			self.epochs.push_back(Epoch::default());
		}
		self.epochs.back_mut().expect("opened above")
	}

	/// Whether a live route the peer holds or one queued to it names this node.
	fn names(&self, node: NodeName) -> bool {
		let named = |hop: &Hop| hop.node == node;
		let wired = (self.wire.values()).any(|wired| !wired.ended && wired.path.iter().any(named));
		let queued = (self.epochs.iter().flat_map(|epoch| epoch.origins.values())).any(|origin| match &origin.route {
			Route::Offer(offer) | Route::Reset(offer) => offer.path.iter().any(named),
			Route::Same | Route::End => false,
		});
		wired || queued
	}

	/// Take what the router queued for the peer, in its `flush`th flush.
	pub fn push(&mut self, queued: Queued<crate::Identity, super::Attr>, flush: u64) {
		if self.muted {
			return;
		}
		if let Msg::Ask(edit) = queued.msg {
			self.asks.push_back(edit);
			return;
		}
		#[cfg(test)]
		let eager = self.eager;
		#[cfg(not(test))]
		let eager = false;
		// The peer read nearly everything before this flush: what it reads next is this, as
		// queued.
		let weight = weight(&queued.msg);
		let room = self.raw.is_empty() || self.flush == flush || self.weight + weight <= RAW;
		if !eager && self.epochs.is_empty() && room {
			self.flush = flush;
			self.weight += weight;
			self.raw.push_back(queued);
			return;
		}
		// The peer fell behind: coalesce what it has yet to read, and what follows until sent.
		self.weight = 0;
		for queued in std::mem::take(&mut self.raw).into_iter().chain([queued]) {
			self.queue(queued);
		}
		self.trim();
	}

	fn queue(&mut self, queued: Queued<crate::Identity, super::Attr>) {
		let Queued { msg, existed, cleared } = queued;
		match msg {
			Msg::Ask(edit) => self.asks.push_back(edit),
			Msg::Edited => self.mark(Marker::Edited { cleared }),
			Msg::Synced(prefix) => self.mark(Marker::Synced(prefix)),
			Msg::Route { origin, offer } => self.route(origin, offer, existed.first().copied().unwrap_or(true)),
			Msg::Claims { origin, changes, floor } => {
				self.seq += 1;
				let seq = self.seq;
				let epoch = self.open();
				let pending = (epoch.origins.entry(origin)).or_insert_with(|| Origin::new(Route::Same, false));
				// The router sends no claims behind a route's end until it starts again.
				if matches!(pending.route, Route::End) {
					return;
				}
				pending.floor = Some(floor);
				pending.seq = seq;
				pending.queue(changes, existed);
			}
			Msg::Dead { hop, far } => {
				// Only a route the peer holds by the time it is sent can be named: a route
				// still queued in this epoch goes after it.
				let wired = (self.wire.values()).any(|wired| !wired.ended && wired.path.contains(&hop));
				let earlier = self.epochs.len().saturating_sub(match self.epochs.back() {
					Some(epoch) if epoch.accepts_changes() => 1,
					_ => 0,
				});
				let queued = (self
					.epochs
					.iter()
					.take(earlier)
					.flat_map(|epoch| epoch.origins.values()))
				.any(
					|origin| matches!(&origin.route, Route::Offer(offer) | Route::Reset(offer) if offer.path.contains(&hop)),
				);
				let dead = &mut self.open().dead;
				if (wired || queued) && !dead.iter().any(|(named, _)| *named == hop) {
					dead.push_back((hop, far));
				}
			}
			Msg::Drain { node } => {
				if self.names(node) {
					self.open().drain.insert(node);
				}
			}
			Msg::Announce { changes } => {
				let epoch = self.open();
				let existed = existed.into_iter().chain(std::iter::repeat(true));
				for ((broadcast, change), existed) in changes.into_iter().zip(existed) {
					epoch.announce(broadcast, change, existed);
				}
			}
		}
	}

	fn mark(&mut self, marker: Marker) {
		match self.epochs.back_mut() {
			Some(epoch) => epoch.markers.push_back(marker),
			None => self.epochs.push_back(Epoch {
				markers: VecDeque::from([marker]),
				..Epoch::default()
			}),
		}
	}

	/// The router offered `origin`'s route, or ended it with `None`. With `held`, the peer
	/// held a route to it before, as the router sees it.
	fn route(&mut self, id: NodeName, offer: Option<Offer>, held: bool) {
		let wired = self.wire.contains_key(&id);
		let epoch = self.open();
		let mut entry = match epoch.origins.entry(id) {
			Entry::Vacant(entry) => {
				entry.insert(match offer {
					Some(offer) => Origin::new(Route::Offer(offer), !held),
					None => Origin::new(Route::End, true),
				});
				return;
			}
			Entry::Occupied(entry) => entry,
		};
		let origin = entry.get_mut();
		let previous = std::mem::take(&mut origin.route);
		match offer {
			Some(offer) => {
				origin.route = match previous {
					Route::End | Route::Reset(_) => Route::Reset(offer),
					Route::Same | Route::Offer(_) => Route::Offer(offer),
				};
			}
			// A route that started in this epoch and never reached the peer.
			None if matches!(previous, Route::Offer(_)) && origin.fresh && !wired => {
				entry.remove();
			}
			None => {
				origin.route = Route::End;
				origin.clear();
			}
		}
		// A queued offer can be the last route naming a draining node. Forget its
		// notice now: a slow peer may never pop any of these short-lived routes.
		if !epoch.drain.is_empty()
			&& let Route::Offer(old) | Route::Reset(old) = previous
		{
			for hop in old.path.iter() {
				if self.open().drain.contains(&hop.node) && !self.names(hop.node) {
					self.open().drain.remove(&hop.node);
				}
			}
		}
	}

	/// The next message to send, if any.
	pub fn pop(&mut self) -> Option<Msg> {
		let msg = self.next();
		self.trim();
		msg
	}

	fn next(&mut self) -> Option<Msg> {
		if let Some(edit) = self.asks.pop_front() {
			return Some(Msg::Ask(edit));
		}
		let (msg, cleared) = self.take()?;
		self.sent(&msg, cleared);
		Some(msg)
	}

	/// The next message, and whether it is an `Edited` at which both sides drop every route.
	fn take(&mut self) -> Option<(Msg, bool)> {
		if let Some(Queued { msg, cleared, .. }) = self.raw.pop_front() {
			self.weight -= weight(&msg);
			return Some((msg, cleared));
		}
		while let Some(epoch) = self.epochs.front_mut() {
			if let Some(msg) = epoch.next(&self.wire) {
				return Some((msg, false));
			}
			match epoch.markers.pop_front() {
				Some(Marker::Edited { cleared }) => return Some((Msg::Edited, cleared)),
				Some(Marker::Synced(prefix)) => return Some((Msg::Synced(prefix), false)),
				None => _ = self.epochs.pop_front(),
			}
		}
		None
	}

	/// Track what the peer holds once `msg` reaches it.
	fn sent(&mut self, msg: &Msg, cleared: bool) {
		match msg {
			Msg::Route {
				origin,
				offer: Some(offer),
			} => {
				let path = offer.path.clone();
				self.wire.insert(*origin, Wired { path, ended: false });
			}
			Msg::Route { origin, offer: None } => _ = self.wire.remove(origin),
			Msg::Dead { hop, .. } => {
				for wired in self.wire.values_mut() {
					wired.ended |= wired.path.contains(hop);
				}
			}
			Msg::Edited if cleared => self.wire.clear(),
			_ => {}
		}
	}

	/// The session is leaving: nothing more is sent.
	pub fn mute(&mut self) {
		self.muted = true;
		self.asks.clear();
		self.raw.clear();
		self.weight = 0;
		self.epochs.clear();
		self.wire.clear();
	}

	/// How many routes, claims, and notices are queued, for bounds checks.
	#[cfg(test)]
	pub fn pending(&self) -> usize {
		let epoch = |epoch: &Epoch| {
			let origins: usize = epoch.origins.values().map(|origin| 1 + origin.claims.len()).sum();
			origins
				+ epoch.dead.len()
				+ epoch.drain.len()
				+ epoch.arrive.len()
				+ epoch.depart.len()
				+ epoch.replaced.len()
				+ epoch.markers.len()
		};
		self.asks.len() + self.weight + self.epochs.iter().map(epoch).sum::<usize>()
	}
}

/// How many changes `msg` carries.
fn weight(msg: &Msg) -> usize {
	match msg {
		Msg::Claims { changes, .. } | Msg::Announce { changes } => 1 + changes.len(),
		_ => 1,
	}
}

impl Epoch {
	fn announce(&mut self, broadcast: Broadcast, change: Change, existed: bool) {
		match change {
			Change::Live(claim) => {
				let was = self.arrive.remove(&broadcast);
				let departed = self
					.depart
					.remove(&broadcast)
					.or_else(|| self.replaced.remove(&broadcast));
				let held = match departed {
					Some(_) => true,
					None => was.as_ref().map_or(existed, |was| was.held),
				};
				// The run as it was available, if this turns it unavailable.
				let run = |was: &Claim| precedence(&was.item) == precedence(&claim.item);
				let taken = (was.filter(|_| claim.unavailable))
					.and_then(|was| match was.claim.unavailable {
						false => Some(was.claim),
						true => was.taken,
					})
					.filter(run);
				self.arrive.insert(broadcast, Arrive { claim, held, taken });
			}
			gone => {
				if let Some(was) = self.replaced.get_mut(&broadcast) {
					*was = gone;
					return;
				}
				let held = match self.arrive.remove(&broadcast) {
					Some(was) => was.held,
					None => existed || self.depart.contains_key(&broadcast),
				};
				if held {
					self.depart.insert(broadcast, gone);
				}
			}
		}
	}
}

#[cfg(test)]
mod tests;

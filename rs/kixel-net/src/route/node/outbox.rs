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
//! and went while queued is never sent, unless the peer held it until an edit dropped it: only
//! its end tells the peer that it was not lost. Markers (`Edited`, `Synced`) are never moved:
//! edits retire unsent snapshots, but surviving changes stay on their side of each marker.
//! Within that, a closed session (`Dead`) goes
//! before changes to routes it names, while they stand at the peer. Send each origin's complete delta
//! at its latest floor, ordering replacements at a path before withdrawals. Only a cycle
//! of moves can force a gap after coalescing, since no origin in the cycle can go first
//! without withdrawing a claim. For endpoint or scoped announcements, withdrawals make
//! room first. A different identity at the same path can stand in for one that goes.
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
	relay::{Clear, Edit, Held, Hop, NodeName, Offer, Queued, Reach, precedence},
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
	/// How many claims broader than a prefix the peer asks for the node told it, at each.
	pub presented: usize,
	/// The session is leaving: it sends nothing more.
	muted: bool,
	/// The router has yet to queue some of what the peer asked for.
	filling: bool,
	/// How many messages were sent since it last queued some.
	popped: usize,
	/// Coalesce everything, as if the peer had fallen behind.
	#[cfg(test)]
	pub(super) eager: bool,
	/// Take this much of what the peer asked for at once, in place of [`RAW`].
	#[cfg(test)]
	pub(super) step: Option<usize>,
}

/// A route the peer holds.
struct Wired {
	/// A route reset implicitly withdraws all of these, including claims the
	/// router no longer knows about when the peer catches up.
	claims: BTreeSet<Broadcast>,
	/// Those the peer was told have another way than the route, or none.
	reach: BTreeMap<Broadcast, Reach>,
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
	/// Claims an edit dropped that ended before the peer was sent them again. Each is
	/// announced, then ended: `None` once it was.
	parting: BTreeMap<Broadcast, Option<Claim>>,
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
	Announcing,
	/// Claims and route withdrawals in reverse send order, fixed until sent.
	Ordered(Vec<Step>),
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Step {
	Origin(NodeName),
	Dead(Hop, NodeName),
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
	/// What to tell of the ways to claims, once the peer holds these.
	reach: BTreeMap<Broadcast, Reach>,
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
	/// The peer held the claim until an edit dropped it, and was not sent it since.
	dropped: bool,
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
			reach: BTreeMap::new(),
			floor: None,
			seq: 0,
		}
	}

	/// The peer drops its copy of the claims.
	fn clear(&mut self) {
		self.claims.clear();
		self.reach.clear();
		self.floor = None;
		self.fresh = true;
	}

	fn change(&mut self, broadcast: Broadcast, change: Change, existed: bool) {
		let live = matches!(change, Change::Live(_));
		let fresh = self.fresh;
		if !live {
			self.reach.remove(&broadcast);
		} else if (self.claims.get(&broadcast)).is_some_and(|pending| !matches!(pending.change, Change::Live(_))) {
			// It comes back before the peer hears that it went, and starts out with a way,
			// whatever the peer was told.
			self.reach.insert(broadcast.clone(), Reach::Open);
		}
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
		matches!(self.route, Route::Same) && self.floor.is_none() && self.reach.is_empty()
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
			&& !matches!(&self.phase, Phase::Ordered(order) if !order.is_empty())
			&& self.parting.is_empty()
			&& self.arrive.is_empty()
			&& self.depart.is_empty()
			&& self.replaced.is_empty()
	}

	/// The next message of what was queued before the markers, or `None` once all of it
	/// is sent or says nothing to the peer as `wire` stands.
	fn next(&mut self, wire: &BTreeMap<NodeName, Wired>) -> Option<Msg> {
		// A lone origin can still cancel its pending claims after the offer.
		// Once origins compete, none may keep jumping ahead of the others.
		if matches!(self.phase, Phase::Collecting) && (!self.origins.is_empty() || !self.dead.is_empty()) {
			self.origins.retain(|id, origin| {
				wire.contains_key(id) || matches!(origin.route, Route::Offer(_) | Route::Reset(_))
			});
			if self.origins.len() > 1 || !self.dead.is_empty() {
				self.phase = Phase::Ordered(self.order_origins(wire));
			}
		}
		// Each turn takes an origin off that has nothing left to say, which may bring a closed
		// session up next.
		loop {
			if let Some(msg) = self.next_dead(wire) {
				return Some(msg);
			}
			if !self.settle(wire) {
				break;
			}
		}
		if !self.origins.is_empty() {
			return Some(self.next_origin(wire));
		}
		// Freeze the scoped delta too. Repeated changes to one path must not
		// indefinitely postpone the withdrawal of another.
		if !self.depart.is_empty() || !self.parting.is_empty() || !self.arrive.is_empty() {
			self.phase = Phase::Announcing;
		}
		// Free every unrelated slot before starting replacements.
		while let Some((broadcast, change)) = self.depart.pop_first() {
			if !self.arrive.contains_key(&broadcast) && self.replacement(&broadcast).is_some() {
				self.replaced.insert(broadcast, change);
				continue;
			}
			return Some(Msg::Announce {
				changes: vec![(broadcast, change)],
			});
		}
		// Before the same claim starts again.
		if let Some(mut parting) = self.parting.first_entry() {
			let broadcast = parting.key().clone();
			let change = match parting.get_mut().take() {
				Some(claim) => Change::Live(claim),
				None => {
					parting.remove();
					Change::Ended
				}
			};
			return Some(Msg::Announce {
				changes: vec![(broadcast, change)],
			});
		}
		// Start a replacement and retire its predecessor in the same write.
		// The next path can reuse the spare slot even at the announce cap.
		if let Some((broadcast, change)) = self.replaced.pop_first() {
			let mut changes = Vec::with_capacity(2);
			if let Some(key) = self.replacement(&broadcast).cloned() {
				changes.push(self.arrival(key));
			}
			changes.push((broadcast, change));
			return Some(Msg::Announce { changes });
		}
		let key = self.arrive.first_key_value()?.0.clone();
		Some(Msg::Announce {
			changes: vec![self.arrival(key)],
		})
	}

	fn replacement(&self, broadcast: &Broadcast) -> Option<&Broadcast> {
		let below = self.arrive.range(..broadcast).next_back();
		let above = self.arrive.range(broadcast..).next();
		below
			.into_iter()
			.chain(above)
			.find(|(key, _)| key.0 == broadcast.0)
			.map(|(key, _)| key)
	}

	fn arrival(&mut self, key: Broadcast) -> (Broadcast, Change) {
		let Entry::Occupied(mut entry) = self.arrive.entry(key.clone()) else {
			unreachable!("pending arrival")
		};
		let claim = match entry.get_mut().taken.take() {
			Some(taken) => {
				entry.get_mut().held = true;
				taken
			}
			None => entry.remove().claim,
		};
		(key, Change::Live(claim))
	}

	/// Visit each replacement before the origin withdrawing its path. A floor must
	/// describe a complete revision even if a peer saw it via a different route.
	fn order_origins(&mut self, wire: &BTreeMap<NodeName, Wired>) -> Vec<Step> {
		// A single Dead cuts every route through its hop at once. Schedule
		// these routes together, after replacements for any of their paths
		// but with the notice before any offer can remove its witness.
		let mut cuts = BTreeMap::new();
		let mut affected = BTreeMap::<Step, Vec<&Wired>>::new();
		let mut withdrawals = BTreeMap::<Step, Vec<&Path>>::new();
		let mut roots = Vec::new();
		if !self.dead.is_empty() {
			let notices: BTreeMap<_, _> = self
				.dead
				.drain(..)
				.enumerate()
				.map(|(index, (hop, far))| (hop, (index, Step::Dead(hop, far))))
				.collect();
			for (&id, wired) in wire {
				if wired.ended {
					continue;
				}
				// Only the earliest notice owns the origin's messages, but any
				// notice on its path can be scheduled first and cut its claims.
				let notices = wired.path.iter().filter_map(|hop| notices.get(hop));
				if let Some(&(_, step)) = notices.clone().min() {
					cuts.insert(id, step);
					for &(_, notice) in notices {
						affected.entry(notice).or_default().push(wired);
					}
				}
			}
		}

		let mut arrivals = BTreeMap::<&Path, Vec<Step>>::new();
		for (&id, origin) in &self.origins {
			let step = cuts.get(&id).copied().unwrap_or(Step::Origin(id));
			let mut released = 0;
			let mut added = 0;
			if let Some(wired) = wire.get(&id)
				&& matches!(origin.route, Route::End | Route::Reset(_))
			{
				released += wired.claims.len() + 1;
				if !cuts.contains_key(&id) {
					affected.entry(step).or_default().push(wired);
				}
			}
			if origin.fresh && matches!(origin.route, Route::Offer(_) | Route::Reset(_)) {
				added += 1;
			}
			for ((path, _), pending) in &origin.claims {
				if matches!(pending.change, Change::Live(_)) {
					added += usize::from(!pending.held);
					arrivals.entry(path).or_default().push(step);
				} else {
					released += 1;
					withdrawals.entry(step).or_default().push(path);
				}
			}
			// A later cost update must not push a slot-releasing revision
			// behind an unrelated start. Handoffs still take precedence.
			roots.push((added.cmp(&released), origin.seq, id, step));
		}
		roots.sort_unstable();
		let mut members = BTreeMap::<Step, Vec<NodeName>>::new();
		for &(_, _, id, step) in &roots {
			if matches!(step, Step::Dead(..)) {
				members.entry(step).or_default().push(id);
			}
		}

		// Iterative depth-first traversal: peer-controlled chains can be deep. Consume
		// each arrival once, even if many origins withdraw the same path. A visited
		// origin has either finished or is an ancestor, in which case the move cycles.
		let mut order = Vec::new();
		// Borrow the claims instead of copying the paths for each closed hop.
		// A nested visit can cut a route before the outer visit finishes.
		let mut visit = |step| {
			let implicit = affected
				.remove(&step)
				.into_iter()
				.flatten()
				.flat_map(|wired| wired.claims.iter().map(|(path, _)| path));
			let explicit = withdrawals.remove(&step).into_iter().flatten();
			(step, implicit.chain(explicit).rev().peekable())
		};
		let mut visited = BTreeSet::new();
		let mut stack = Vec::new();
		for root in roots.into_iter().map(|(_, _, _, step)| step).chain(cuts.into_values()) {
			if !visited.insert(root) {
				continue;
			}
			stack.push(visit(root));
			while let Some((id, paths)) = stack.last_mut() {
				let Some(path) = paths.peek() else {
					order.push(*id);
					if let Some(group) = members.remove(id) {
						order.extend(group.into_iter().map(Step::Origin));
					}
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
		order.reverse();
		order
	}

	/// The closed session to name next. Only a route still standing at the peer can witness one.
	fn next_dead(&mut self, wire: &BTreeMap<NodeName, Wired>) -> Option<Msg> {
		let Phase::Ordered(order) = &mut self.phase else {
			return None;
		};
		while let Some(&Step::Dead(hop, far)) = order.last() {
			order.pop();
			if (wire.values()).any(|wired| !wired.ended && wired.path.contains(&hop)) {
				return Some(Msg::Dead { hop, far });
			}
		}
		None
	}

	/// The forwarding node whose route and claims go next.
	fn upcoming(&self) -> Option<NodeName> {
		match &self.phase {
			Phase::Ordered(order) => match order.last()? {
				Step::Origin(id) => Some(*id),
				Step::Dead(..) => None,
			},
			_ => self.origins.first_key_value().map(|(id, _)| *id),
		}
	}

	/// Once the claims of the origin that goes next were sent, forget what is left to tell of
	/// the ways to them that the peer knows already, or that is of a claim it doesn't hold.
	/// Whether that was all there was of the origin.
	fn settle(&mut self, wire: &BTreeMap<NodeName, Wired>) -> bool {
		let Some(id) = self.upcoming() else { return false };
		let Some(origin) = self.origins.get_mut(&id) else {
			return false;
		};
		if !matches!(origin.route, Route::Same) || origin.floor.is_some() {
			return false;
		}
		let wired = wire.get(&id);
		while let Some(first) = origin.reach.first_entry() {
			let news = wired.is_some_and(|wired| {
				let was = wired.reach.get(first.key()).copied().unwrap_or(Reach::Open);
				was != *first.get() && wired.claims.contains(first.key())
			});
			if news {
				return false;
			}
			first.remove();
		}
		self.finish(id);
		true
	}

	/// Nothing is left to say of this origin.
	fn finish(&mut self, id: NodeName) {
		self.origins.remove(&id);
		if let Phase::Ordered(order) = &mut self.phase {
			order.pop();
		}
	}

	/// Keep a reset's withdrawal, new offer and snapshot together in dependency order.
	fn next_origin(&mut self, wire: &BTreeMap<NodeName, Wired>) -> Msg {
		let id = self.upcoming().expect("a scheduled origin");
		let origin = self.origins.get_mut(&id).expect("pending origin");
		let msg = match std::mem::take(&mut origin.route) {
			Route::Reset(offer) if wire.contains_key(&id) => {
				origin.route = Route::Offer(offer);
				Msg::Route {
					origin: id,
					offer: None,
				}
			}
			Route::Offer(offer) | Route::Reset(offer) => Msg::Route {
				origin: id,
				offer: Some(offer),
			},
			Route::End => Msg::Route {
				origin: id,
				offer: None,
			},
			Route::Same if origin.floor.is_none() => {
				let (broadcast, reach) = origin.reach.pop_first().expect("a way to tell of");
				Msg::Reach {
					origin: id,
					broadcast,
					reach,
				}
			}
			Route::Same => {
				// A receiver charges Starts immediately but applies the delta only
				// at its floor. Release slots first, even for a lower-sorting Start.
				let mut changes: Vec<_> = std::mem::take(&mut origin.claims)
					.into_iter()
					.map(|(broadcast, pending)| (broadcast, pending.change))
					.collect();
				changes.sort_by_key(|(_, change)| matches!(change, Change::Live(_)));
				Msg::Claims {
					origin: id,
					changes,
					floor: origin.floor.take().expect("scheduled revision"),
				}
			}
		};
		if origin.idle() {
			self.finish(id);
		}
		msg
	}
}

impl Outbox {
	/// Whether nothing is left to send.
	pub fn is_empty(&self) -> bool {
		self.asks.is_empty() && self.raw.is_empty() && self.epochs.is_empty()
	}

	/// Whether the router has yet to queue some of what the peer asked for.
	pub fn filling(&self) -> bool {
		self.filling
	}

	/// How much of what the peer asked for the router queues at once.
	pub fn chunk(&self) -> usize {
		#[cfg(test)]
		if let Some(step) = self.step {
			return step;
		}
		RAW
	}

	/// Whether the router has yet to queue some of what the peer asked for changed.
	pub fn fill(&mut self, filling: bool) {
		self.filling = filling && !self.muted;
		self.popped = 0;
	}

	/// Whether as many messages were sent since the router last queued some of what the peer
	/// asked for as it queues at once: under constant change nothing else would let it.
	pub fn starved(&self) -> bool {
		self.filling && self.popped >= self.chunk()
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
		let room = self.raw.is_empty()
			|| (self.flush == flush && matches!(queued.clear, Clear::None))
			|| self.weight + weight <= RAW;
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
		let Queued { msg, existed, clear } = queued;
		match msg {
			Msg::Ask(edit) => self.asks.push_back(edit),
			Msg::Edited => self.edited(clear),
			Msg::Synced(prefix) => self.mark(Marker::Synced(prefix)),
			Msg::Route { origin, offer } => self.route(origin, offer, existed.at(0)),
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
				for (index, (broadcast, change)) in changes.into_iter().enumerate() {
					pending.change(broadcast, change, existed.at(index));
				}
			}
			Msg::Reach {
				origin,
				broadcast,
				reach,
			} => {
				let epoch = self.open();
				let pending = (epoch.origins.entry(origin)).or_insert_with(|| Origin::new(Route::Same, false));
				if !matches!(pending.route, Route::End) {
					pending.reach.insert(broadcast, reach);
				}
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
			// The router never sends one.
			Msg::Drain { .. } => {}
			Msg::Announce { changes } => {
				let epoch = self.open();
				let dropped = matches!(existed, Held::Dropped);
				for (index, (broadcast, change)) in changes.into_iter().enumerate() {
					epoch.announce(broadcast, change, existed.at(index), dropped);
				}
			}
		}
	}

	/// An edit drops these reads at both ends, even if a snapshot was only partly sent.
	/// Keep each response, joining adjacent marker queues as their deltas disappear.
	fn edited(&mut self, clear: Clear) {
		let removed = match clear {
			Clear::None => return self.mark(Marker::Edited { cleared: false }),
			Clear::Routes => None,
			Clear::Prefixes(paths) => Some(paths.into_iter().collect()),
		};
		// A later epoch may withdraw a start retired here. Only the first
		// withdrawal of a claim already sent has an observer.
		let mut absent = BTreeSet::new();
		// A claim an earlier edit dropped, started again and ended since, is still told both.
		let ended: BTreeSet<Broadcast> = (self.epochs.iter())
			.flat_map(|epoch| epoch.depart.iter().chain(&epoch.replaced))
			.filter(|(_, change)| matches!(change, Change::Ended))
			.map(|(key, _)| key.clone())
			.collect();
		for mut epoch in std::mem::take(&mut self.epochs) {
			if let Some(paths) = &removed {
				let removed = |(path, _): &Broadcast| crate::route::within_any(path, paths);
				let mut keep = |key: &Broadcast, _: &mut Change| !removed(key) || absent.insert(key.clone());
				epoch.depart.retain(&mut keep);
				epoch.replaced.retain(keep);
				epoch.arrive.retain(|key, arrival| {
					if !removed(key) || (arrival.dropped && ended.contains(key)) {
						return true;
					}
					if !arrival.held {
						absent.insert(key.clone());
					}
					false
				});
			} else {
				epoch = Epoch {
					markers: epoch.markers,
					..Epoch::default()
				};
			}
			if epoch.is_empty()
				&& let Some(previous) = self.epochs.back_mut()
			{
				previous.markers.append(&mut epoch.markers);
			} else {
				self.epochs.push_back(epoch);
			}
		}
		self.mark(Marker::Edited {
			cleared: removed.is_none(),
		});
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
	}

	/// The next message to send, if any.
	pub fn pop(&mut self) -> Option<Msg> {
		let msg = self.next();
		self.trim();
		self.popped = self.popped.saturating_add(1);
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
		if let Some(Queued { msg, clear, .. }) = self.raw.pop_front() {
			self.weight -= weight(&msg);
			return Some((msg, matches!(clear, Clear::Routes)));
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
				let wired = self.wire.entry(*origin).or_insert_with(|| Wired {
					claims: BTreeSet::new(),
					reach: BTreeMap::new(),
					path: path.clone(),
					ended: false,
				});
				wired.path = path;
				wired.ended = false;
			}
			Msg::Claims { origin, changes, .. } => {
				if let Some(wired) = self.wire.get_mut(origin) {
					for (key, change) in changes {
						if matches!(change, Change::Live(_)) {
							wired.claims.insert(key.clone());
						} else {
							wired.claims.remove(key);
							wired.reach.remove(key);
						}
					}
				}
			}
			Msg::Reach {
				origin,
				broadcast,
				reach,
			} => {
				if let Some(wired) = self.wire.get_mut(origin) {
					match reach {
						Reach::Open => wired.reach.remove(broadcast),
						_ => wired.reach.insert(broadcast.clone(), *reach),
					};
				}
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
		self.filling = false;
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
			let origins = epoch
				.origins
				.values()
				.map(|origin| 1 + origin.claims.len() + origin.reach.len());
			let origins: usize = origins.sum();
			origins
				+ epoch.dead.len()
				+ epoch.parting.len()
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
	/// With `existed`, the peer held the claim before it, and with `dropped`, until an edit
	/// dropped it.
	fn announce(&mut self, broadcast: Broadcast, change: Change, existed: bool, dropped: bool) {
		match change {
			Change::Live(claim) => {
				let was = self.arrive.remove(&broadcast);
				// A held claim's withdrawal must precede its restart, even at the same path.
				let held = self.depart.contains_key(&broadcast) || was.as_ref().map_or(existed, |was| was.held);
				let dropped = dropped || was.as_ref().is_some_and(|was| was.dropped);
				// The run as it was available, if this turns it unavailable.
				let run = |was: &Claim| precedence(&was.item) == precedence(&claim.item);
				let taken = (was.filter(|_| claim.unavailable))
					.and_then(|was| match was.claim.unavailable {
						false => Some(was.claim),
						true => was.taken,
					})
					.filter(run);
				let arrive = Arrive {
					claim,
					held,
					dropped,
					taken,
				};
				self.arrive.insert(broadcast, arrive);
			}
			gone => {
				let held = match self.arrive.remove(&broadcast) {
					// Only its end says that it was not lost.
					Some(was) if was.dropped && !was.held && matches!(gone, Change::Ended) => {
						self.parting.insert(broadcast, Some(was.taken.unwrap_or(was.claim)));
						return;
					}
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

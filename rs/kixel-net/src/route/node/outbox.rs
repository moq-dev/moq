//! What one session has yet to send its peer, kept as large as the state it changes.
//!
//! The router queues every change as it happens, while the peer reads at its own pace. A
//! log of those changes grows with how often the table changes while the peer falls
//! behind, so the outbox keeps only where each route and claim must end up, against what
//! the peer already holds, and sends that once the session's writer is ready: a peer that
//! falls behind reads one delta of the table, however often it changed meanwhile.
//!
//! What it sends is what the router would have, but coalesced: each route's latest offer,
//! and each claimant's claims as of its latest floor. A route withdrawn and offered again
//! is ended first, so the peer drops its copy as the router assumed. A claim that started
//! and went while queued is never sent. Markers (`Edited`, `Synced`) are never moved:
//! what was queued before one goes before it. Within that, a closed session (`Dead`) goes
//! first, while the routes it names stand at the peer, then what starts, then what
//! changes, then what goes, so a claim moving between claimants arrives before it leaves.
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
	/// Counts the claims messages queued, so changes coalesced from them go in that order.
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
	/// Closed sessions to name, each with its far end, in the order the router named them.
	dead: VecDeque<(Hop, NodeName)>,
	/// Nodes that sent GOAWAY.
	drain: BTreeSet<NodeName>,
	/// Claims to announce.
	arrive: BTreeMap<Broadcast, Arrive>,
	/// Claims the peer holds that go, and why.
	depart: BTreeMap<Broadcast, Change>,
	/// The markers after it: nothing queued later joins it.
	markers: VecDeque<Marker>,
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
	claims: Claims,
	/// How many of `claims` are live.
	lives: usize,
	/// The newest floor queued, and the one queued before it, which the arrivals may go
	/// ahead under.
	floor: Option<Rev>,
	mid: Option<Rev>,
	/// When its newest claims message was queued.
	seq: u64,
}

/// The claim changes to send one forwarding node's peer.
enum Claims {
	/// One message's, as the router queued it, each claim once: what a peer that keeps up
	/// is sent, unchanged.
	One(Vec<(Broadcast, Change)>, Vec<bool>),
	/// Several messages', coalesced per claim.
	Many(BTreeMap<Broadcast, Pending>),
}

impl Default for Claims {
	fn default() -> Self {
		Self::Many(BTreeMap::new())
	}
}

impl Claims {
	fn len(&self) -> usize {
		match self {
			Self::One(changes, _) => changes.len(),
			Self::Many(claims) => claims.len(),
		}
	}

	/// The changes coalesced per claim.
	fn many(&mut self) -> &mut BTreeMap<Broadcast, Pending> {
		if let Self::One(changes, held) = self {
			let changes = std::mem::take(changes).into_iter().zip(std::mem::take(held));
			let claims = changes
				.map(|((broadcast, change), held)| (broadcast, Pending { change, held }))
				.collect();
			*self = Self::Many(claims);
		}
		match self {
			Self::Many(claims) => claims,
			Self::One(..) => unreachable!("coalesced above"),
		}
	}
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
			claims: Claims::default(),
			lives: 0,
			floor: None,
			mid: None,
			seq: 0,
		}
	}

	/// The peer drops its copy of the claims.
	fn clear(&mut self) {
		self.claims = Claims::default();
		self.lives = 0;
		self.floor = None;
		self.mid = None;
		self.fresh = true;
	}

	/// Queue one claims message's changes, with whether the peer held each claim before
	/// it as the router sees it.
	fn queue(&mut self, changes: Vec<(Broadcast, Change)>, mut existed: Vec<bool>) {
		existed.resize(changes.len(), true);
		// The first since the last sent goes as it came, unless a claim in it never reached
		// the peer and goes.
		if self.claims.len() == 0 {
			let held: Vec<bool> = existed.iter().map(|existed| *existed && !self.fresh).collect();
			let gone = |((_, change), held): (&(Broadcast, Change), &bool)| !held && !matches!(change, Change::Live(_));
			if !changes.iter().zip(&held).any(gone) {
				self.lives = (changes.iter())
					.filter(|(_, change)| matches!(change, Change::Live(_)))
					.count();
				self.claims = Claims::One(changes, held);
				return;
			}
		}
		for ((broadcast, change), existed) in changes.into_iter().zip(existed) {
			self.change(broadcast, change, existed);
		}
	}

	fn change(&mut self, broadcast: Broadcast, change: Change, existed: bool) {
		let live = matches!(change, Change::Live(_));
		let fresh = self.fresh;
		match self.claims.many().entry(broadcast) {
			Entry::Vacant(entry) => {
				let held = existed && !fresh;
				if live || held {
					self.lives += usize::from(live);
					entry.insert(Pending { change, held });
				}
			}
			Entry::Occupied(mut entry) => {
				let was = matches!(entry.get().change, Change::Live(_));
				self.lives = self.lives + usize::from(live) - usize::from(was);
				// A claim the peer never held that goes again is never sent.
				match live || entry.get().held {
					true => entry.get_mut().change = change,
					false => _ = entry.remove(),
				}
			}
		}
	}

	/// Take every claim, or only the live ones, as changes to send.
	fn take(&mut self, lives: bool) -> Vec<(Broadcast, Change)> {
		self.lives = 0;
		let claims = match (std::mem::take(&mut self.claims), lives) {
			(Claims::One(changes, _), false) => return changes,
			(claims, false) => claims,
			(mut claims, true) => {
				let (live, gone) = std::mem::take(claims.many())
					.into_iter()
					.partition(|(_, pending)| matches!(pending.change, Change::Live(_)));
				self.claims = Claims::Many(gone);
				Claims::Many(live)
			}
		};
		let Claims::Many(claims) = claims else {
			unreachable!("returned above")
		};
		claims
			.into_iter()
			.map(|(broadcast, pending)| (broadcast, pending.change))
			.collect()
	}

	/// Whether it has nothing left to send.
	fn idle(&self) -> bool {
		matches!(self.route, Route::Same) && self.floor.is_none()
	}
}

impl Epoch {
	fn is_empty(&self) -> bool {
		self.origins.is_empty()
			&& self.dead.is_empty()
			&& self.drain.is_empty()
			&& self.arrive.is_empty()
			&& self.depart.is_empty()
	}

	/// The next message of what was queued before the markers, or `None` once all of it
	/// is sent or says nothing to the peer as `wire` stands.
	fn next(&mut self, wire: &mut BTreeMap<NodeName, Wired>) -> Option<Msg> {
		let live = |wire: &BTreeMap<NodeName, Wired>, named: &dyn Fn(&Hop) -> bool| {
			(wire.values()).any(|wired| !wired.ended && wired.path.iter().any(named))
		};
		// A closed session, while the routes naming it stand at the peer: those the router
		// sent since come after it, and a route the peer no longer holds names nothing.
		while let Some((hop, far)) = self.dead.pop_front() {
			if live(wire, &|named| *named == hop) {
				for wired in wire.values_mut() {
					wired.ended |= wired.path.contains(&hop);
				}
				return Some(Msg::Dead { hop, far });
			}
		}
		// A draining node, before a route naming it goes.
		let draining = (self.drain.iter()).find(|node| live(wire, &|hop| hop.node == **node));
		if let Some(node) = draining.copied() {
			self.drain.remove(&node);
			return Some(Msg::Drain { node });
		}
		// What starts or changes, before any claim of it.
		let offered =
			(self.origins.iter_mut()).find(|(_, origin)| matches!(origin.route, Route::Offer(_) | Route::Reset(_)));
		if let Some((&id, origin)) = offered {
			let msg = match std::mem::take(&mut origin.route) {
				Route::Reset(offer) if wire.remove(&id).is_some() => {
					origin.route = Route::Offer(offer);
					Msg::Route {
						origin: id,
						offer: None,
					}
				}
				Route::Reset(offer) | Route::Offer(offer) => {
					let path = offer.path.clone();
					wire.insert(id, Wired { path, ended: false });
					Msg::Route {
						origin: id,
						offer: Some(offer),
					}
				}
				Route::Same | Route::End => unreachable!("found above"),
			};
			if origin.idle() {
				self.origins.remove(&id);
			}
			return Some(msg);
		}
		// Claims of a route the peer does not hold say nothing to it.
		self.origins.retain(|id, origin| {
			if !wire.contains_key(id) && !matches!(origin.route, Route::End) {
				origin.claims = Claims::default();
				origin.lives = 0;
				origin.floor = None;
			}
			!origin.idle()
		});
		if let Some(msg) = self.claims() {
			return Some(msg);
		}
		// What goes, once what replaces it arrived.
		while let Some((id, _)) = self.origins.pop_first() {
			if wire.remove(&id).is_some() {
				return Some(Msg::Route {
					origin: id,
					offer: None,
				});
			}
		}
		// A draining node a route sent here names.
		while let Some(node) = self.drain.pop_first() {
			if live(wire, &|hop| hop.node == node) {
				return Some(Msg::Drain { node });
			}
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
		if let Some((broadcast, change)) = self.depart.pop_first() {
			let changes = vec![(broadcast, change)];
			return Some(Msg::Announce { changes });
		}
		None
	}

	/// The next claims message: arrivals, then batches that both arrive and go in one
	/// revision, then what goes, each in the order queued.
	fn claims(&mut self) -> Option<Msg> {
		let pending = |origin: &Origin| origin.floor.is_some() && !matches!(origin.route, Route::End);
		let gone = |origin: &Origin| origin.claims.len() - origin.lives;
		let first = |stage: &dyn Fn(&Origin) -> bool| {
			(self.origins.iter())
				.filter(|(_, origin)| pending(origin) && stage(origin))
				.min_by_key(|(_, origin)| origin.seq)
				.map(|(id, _)| *id)
		};
		// Arrivals alone, or ahead of what goes under the floor before the newest.
		let arrive = |origin: &Origin| origin.lives > 0 && (gone(origin) == 0 || origin.mid.is_some());
		if let Some(id) = first(&arrive) {
			let origin = self.origins.get_mut(&id).expect("found above");
			let (changes, floor) = match gone(origin) {
				0 => (origin.take(false), origin.floor.take().expect("pending")),
				_ => (origin.take(true), origin.mid.take().expect("split")),
			};
			if origin.floor.is_none() {
				origin.mid = None;
			}
			if origin.idle() {
				self.origins.remove(&id);
			}
			return Some(Msg::Claims {
				origin: id,
				changes,
				floor,
			});
		}
		let id = first(&|origin| origin.lives > 0).or_else(|| first(&|_| true))?;
		let origin = self.origins.get_mut(&id).expect("found above");
		let changes = origin.take(false);
		let floor = origin.floor.take().expect("pending");
		origin.mid = None;
		if origin.idle() {
			self.origins.remove(&id);
		}
		Some(Msg::Claims {
			origin: id,
			changes,
			floor,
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
		if self.epochs.back().is_none_or(|epoch| !epoch.markers.is_empty()) {
			self.epochs.push_back(Epoch::default());
		}
		self.epochs.back_mut().expect("opened above")
	}

	/// Whether a route the peer holds, live, or one queued to it names a hop `named`.
	fn names(&self, named: impl Fn(&Hop) -> bool) -> bool {
		let wired = (self.wire.values()).any(|wired| !wired.ended && wired.path.iter().any(&named));
		let queued = (self.epochs.iter().flat_map(|epoch| epoch.origins.values())).any(|origin| match &origin.route {
			Route::Offer(offer) | Route::Reset(offer) => offer.path.iter().any(&named),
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
				pending.mid = pending.floor.replace(floor);
				pending.seq = seq;
				pending.queue(changes, existed);
			}
			Msg::Dead { hop, far } => {
				// Only a route the peer holds by the time it is sent can be named: a route
				// still queued in this epoch goes after it.
				let wired = (self.wire.values()).any(|wired| !wired.ended && wired.path.contains(&hop));
				let earlier = self.epochs.len().saturating_sub(match self.epochs.back() {
					Some(epoch) if epoch.markers.is_empty() => 1,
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
				if self.names(|hop| hop.node == node) {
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
		let epoch = self.open();
		match (epoch.origins.entry(id), offer) {
			(Entry::Vacant(entry), Some(offer)) => {
				entry.insert(Origin::new(Route::Offer(offer), !held));
			}
			(Entry::Vacant(entry), None) => {
				let mut origin = Origin::new(Route::End, true);
				origin.clear();
				entry.insert(origin);
			}
			(Entry::Occupied(mut entry), Some(offer)) => {
				let origin = entry.get_mut();
				origin.route = match std::mem::take(&mut origin.route) {
					Route::End | Route::Reset(_) => Route::Reset(offer),
					Route::Same | Route::Offer(_) => Route::Offer(offer),
				};
			}
			(Entry::Occupied(mut entry), None) => {
				let origin = entry.get_mut();
				// A route that started in this epoch never reached the peer.
				let started = matches!(origin.route, Route::Offer(_)) && origin.fresh;
				match started {
					true => _ = entry.remove(),
					false => {
						origin.route = Route::End;
						origin.clear();
					}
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
		if let Some(Queued {
			msg,
			existed: _,
			cleared,
		}) = self.raw.pop_front()
		{
			self.weight -= weight(&msg);
			self.sent(&msg, cleared);
			return Some(msg);
		}
		while let Some(epoch) = self.epochs.front_mut() {
			if let Some(msg) = epoch.next(&mut self.wire) {
				return Some(msg);
			}
			match epoch.markers.pop_front() {
				Some(Marker::Edited { cleared }) => {
					if cleared {
						self.wire.clear();
					}
					return Some(Msg::Edited);
				}
				Some(Marker::Synced(prefix)) => return Some(Msg::Synced(prefix)),
				None => _ = self.epochs.pop_front(),
			}
		}
		None
	}

	/// Track what the peer holds once `msg`, sent as the router queued it, reaches it.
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
				let held = match self.depart.remove(&broadcast) {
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

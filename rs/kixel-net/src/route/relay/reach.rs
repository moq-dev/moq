//! Whether a request has a way from here: the one rule behind where [`Router::step`] and
//! [`Router::standing`] send it, what a client is shown, and what a routing neighbour is
//! told of the claims it holds.
//!
//! A neighbour says of each claim it gives whether it has a way ([`Reach`]), and one that
//! refused a request has none for a while. Taken at their word, relays could each count on
//! the next one's other way in a circle that leads nowhere. So a detour leaves the routes
//! the relays offer only once: a relay calls its way a [`Reach::Detour`] only if it leads
//! through a neighbour whose own is [`Reach::Open`], and those follow the offered routes,
//! which cross no node twice.

use std::{
	cmp::Reverse,
	collections::{BTreeMap, BTreeSet},
	fmt,
};

use kio::clock::Instant;

use super::{
	Best, Broadcast, Change, ClaimOrder, Error, Holder, Item, Key, Metric, Msg, Next, NodeName, Queued, Reach, Router,
	ancestors, claim_order, order, precedence,
};
use crate::Path;

/// Whether one next hop, or the best of several, takes a request: the better first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Lead<N> {
	/// It goes there. For a routing neighbour that sent it, that is this much of a way.
	To(Next<N>, Reach),
	/// A route leads there whose neighbour has yet to hear of the claim.
	Soon,
	/// It has none now, and may again.
	Shut,
	/// It leads back to who asks: nothing but a change of that opens it.
	Barred,
}

/// Where a request that names no node stands ([`Router::standing`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Standing<N> {
	/// It follows `origin`'s claim filed at `filing`.
	#[non_exhaustive]
	Open {
		/// The forwarding node whose claim it follows.
		origin: NodeName,
		/// Where that claim is filed.
		filing: Path,
		/// Where it goes from here.
		next: Next<N>,
		/// How good a way that is for a routing neighbour that sent it.
		reach: Reach,
	},
	/// It waits for a claim that is about to have a way.
	Soon,
	/// Every claim it may follow has lost its way, and may have one again.
	Shut,
	/// No claim that it may follow ever leads to someone who may serve it, or there is none.
	Barred,
}

/// The requests that a claim is chosen for, where only one that has a way for them will do:
/// those at `path` that `asker` sent.
#[derive(Clone, Copy)]
pub(super) struct Open<'a, N> {
	pub path: &'a Path,
	pub asker: Option<N>,
}

/// How the givers of one claim order: draining, priority, cost, mark, and session.
type Giver<N> = (bool, Reverse<i8>, Metric, bool, N);

impl<N> Lead<N> {
	/// How far it is from being a way.
	fn depth(&self) -> u8 {
		match self {
			Self::To(..) => 0,
			Self::Soon => 1,
			Self::Shut => 2,
			Self::Barred => 3,
		}
	}

	/// The next hop, if there is one now.
	pub(super) fn next(self) -> Option<Next<N>> {
		match self {
			Self::To(next, _) => Some(next),
			Self::Soon | Self::Shut | Self::Barred => None,
		}
	}
}

impl<N: Key, I: Ord + Clone + fmt::Debug, A: Item> Router<N, I, A> {
	// --- What takes a request ---

	/// Whether `peer` is a stream of the session that `asker` is one of, which is never sent
	/// back what it asks for.
	fn is_behind(&self, asker: Option<N>, peer: N) -> bool {
		asker.is_some_and(|asker| {
			asker == peer || (self.tag(asker).zip(self.tag(peer))).is_some_and(|(asker, peer)| asker == peer)
		})
	}

	/// Whether `peer` refused a request at `path` that follows `claim`, or one for the claim
	/// itself, a while ago.
	fn is_refused(&self, peer: N, claim: &Broadcast<I>, path: &Path) -> bool {
		if self.refused.is_empty() {
			return false;
		}
		let refused = |broadcast: &Broadcast<I>| (self.refused.get(broadcast)).is_some_and(|by| by.contains_key(&peer));
		refused(claim) || (claim.0 != *path && refused(&(path.clone(), claim.1.clone())))
	}

	/// Whether a request at `path` from `asker` that follows this node's own `claim` may go
	/// to `peer`, which gave it.
	pub(super) fn lead_to(&self, peer: N, claim: &Broadcast<I>, path: &Path, asker: Option<N>) -> Lead<N> {
		if self.is_behind(asker, peer) {
			return Lead::Barred;
		}
		if self.is_refused(peer, claim, path) {
			return Lead::Shut;
		}
		Lead::To(Next::Local(peer), Reach::Open)
	}

	/// The same for `origin`'s claim and `route`, one usable to it.
	pub(super) fn lead_by(
		&self,
		origin: NodeName,
		route: &Best<N>,
		claim: &Broadcast<I>,
		path: &Path,
		asker: Option<N>,
	) -> Lead<N> {
		if self.is_behind(asker, route.via) {
			return Lead::Barred;
		}
		let node = asker.and_then(|asker| self.peers.get(&asker)?.routing());
		if node.is_some_and(|node| route.offer.visits(node)) {
			return Lead::Barred;
		}
		if self.is_refused(route.via, claim, path) {
			return Lead::Shut;
		}
		if !self.holds(origin, route.via, claim) {
			return Lead::Soon;
		}
		match self.reach_of(origin, route.via, claim) {
			Reach::Shut => Lead::Shut,
			reach => Lead::To(Next::Via(route.via), reach),
		}
	}

	/// What `via` last said of its way to `origin`'s claim.
	fn reach_of(&self, origin: NodeName, via: N, broadcast: &Broadcast<I>) -> Reach {
		(self.heard.get(&origin))
			.and_then(|offers| offers.get(&via)?.reach.get(broadcast).copied())
			.unwrap_or(Reach::Open)
	}

	/// The best next hop for a request at `path` from `asker` that follows `origin`'s `claim`,
	/// available or not.
	pub(super) fn leads(&self, origin: NodeName, claim: &Broadcast<I>, path: &Path, asker: Option<N>) -> Lead<N> {
		match self.is_self(origin) {
			true => self.leads_to(origin, claim, path, asker),
			false => self.leads_by(origin, claim, path, asker),
		}
	}

	/// Of this node's own claim: the neighbour it restates the claim from, else the best
	/// other one that gave it.
	fn leads_to(&self, origin: NodeName, claim: &Broadcast<I>, path: &Path, asker: Option<N>) -> Lead<N> {
		let Some(source) = self.sources.get(claim) else {
			return Lead::Shut;
		};
		let first = self.lead_to(source.peer, claim, path, asker);
		if let Lead::To(..) = first {
			return first;
		}
		let mut none = first;
		let held = self.claim_of(origin, claim);
		let Some((held, givers)) = held.zip(self.givers.get(claim)) else {
			return none;
		};
		let port = asker.and_then(|asker| self.peers.get(&asker)).map(|asker| &asker.port);
		let (upstream, view_local) = port.map_or((false, false), |port| (port.upstream, port.view_local));
		let mut pick: Option<(Giver<N>, Lead<N>)> = None;
		for (&peer, given) in givers {
			self.visit();
			let giver = &self.peers[&peer];
			if peer == source.peer
				|| given.unavailable
				|| precedence(&given.item) != precedence(&held.item)
				|| self.stale_copy(claim, given, Holder::Peer(peer))
				|| (upstream && given.marked)
				|| (view_local && !giver.port.local)
			{
				continue;
			}
			let lead = self.lead_to(peer, claim, path, asker);
			if !matches!(lead, Lead::To(..)) {
				if lead.depth() < none.depth() {
					none = lead;
				}
				continue;
			}
			let key = (
				given.draining || giver.demoted(),
				Reverse(given.priority),
				given.cost,
				given.marked,
				peer,
			);
			if pick.as_ref().is_none_or(|(best, _)| key < *best) {
				pick = Some((key, lead));
			}
		}
		pick.map_or(none, |(_, lead)| lead)
	}

	/// Of another node's claim: the route to it, which this node offers on, else the best
	/// other usable one.
	fn leads_by(&self, origin: NodeName, claim: &Broadcast<I>, path: &Path, asker: Option<N>) -> Lead<N> {
		let Some(best) = self.best.get(&origin) else {
			return Lead::Shut;
		};
		let first = self.lead_by(origin, best, claim, path, asker);
		if let Lead::To(..) = first {
			return first;
		}
		let mut none = first;
		let mut pick = None;
		for route in self.usable(origin) {
			if route.via == best.via {
				continue;
			}
			match self.lead_by(origin, &route, claim, path, asker) {
				Lead::To(_, reach) => {
					let key = (reach, order(&route, Some(best.via)));
					if pick.as_ref().is_none_or(|(best, _)| key < *best) {
						pick = Some((key, route.via));
					}
				}
				lead if lead.depth() < none.depth() => none = lead,
				_ => {}
			}
		}
		match pick {
			// About to go by the route it offers.
			Some((_, via)) if first == Lead::Soon => Lead::To(Next::Via(via), Reach::Open),
			Some(((reach, _), via)) => Lead::To(Next::Via(via), aside(reach)),
			None => none,
		}
	}

	/// Whether a request that follows `origin`'s `claim`, available, has or is about to have
	/// a next hop.
	pub(super) fn is_open(&self, origin: NodeName, claim: &Broadcast<I>, path: &Path, asker: Option<N>) -> bool {
		matches!(self.leads(origin, claim, path, asker), Lead::To(..) | Lead::Soon)
	}

	/// Whether `asker`, or this node itself, may follow `origin`'s `claim`, given that it
	/// reaches here.
	pub(super) fn follows(&self, asker: Option<N>, origin: NodeName, claim: &Broadcast<I>) -> bool {
		let Some(asker) = asker else {
			return true;
		};
		match self.exchanges(asker) {
			// A routing neighbour holds claims whose chain no grant would take.
			true => self.admits(asker, origin, claim),
			false => self.tellable(asker, origin, claim),
		}
	}

	/// Where a request for `broadcast` that names no node goes that `asker` sent, or this node
	/// itself: along the closest claim of its tier that `asker` may follow and that has a way.
	pub fn standing(&self, broadcast: &Broadcast<I>, asker: Option<N>) -> Standing<N> {
		let (path, identity) = broadcast;
		let mut none = Standing::Barred;
		// The closest claim, whether it has a way or not: the one that every node's offered
		// routes lead to.
		let mut closest: Option<ClaimOrder> = None;
		let mut pick: Option<(ClaimOrder, Path, Lead<N>)> = None;
		for (filing, at) in self.tier(path, identity, ancestors(path).rev()) {
			let claim = (filing, identity.clone());
			let mut claims = self.claims_of(&claim).peekable();
			if claims.peek().is_none() {
				// Lost, and shown until its debounce ends.
				none = Standing::Shut;
			}
			for (origin, held) in claims {
				if !self.follows(asker, origin, &claim) || precedence(&held.item) != at {
					continue;
				}
				let own = self.is_self(origin);
				let route = (!own).then(|| self.best.get(&origin)).flatten().map(|best| &best.offer);
				if held.unavailable || (route.is_none() && !own) {
					none = Standing::Shut;
					continue;
				}
				let key = claim_order(held, route, origin);
				if closest.is_none_or(|closest| key < closest) {
					closest = Some(key);
				}
				if pick.as_ref().is_some_and(|(best, ..)| key >= *best) {
					continue;
				}
				match self.leads(origin, &claim, path, asker) {
					Lead::Barred => {}
					Lead::Shut => none = Standing::Shut,
					lead => pick = Some((key, claim.0.clone(), lead)),
				}
			}
		}
		let Some((key, filing, lead)) = pick else {
			return none;
		};
		let Lead::To(next, reach) = lead else {
			return Standing::Soon;
		};
		let reach = match next {
			// It ends here.
			Next::Local(_) => reach,
			Next::Via(_) if closest == Some(key) => reach,
			Next::Via(_) => aside(reach),
		};
		// Some request leaves that way for another if there is one, so nobody else may leave
		// theirs for this one.
		let reach = match reach {
			Reach::Open if self.strays(next, broadcast) => Reach::Detour,
			reach => reach,
		};
		if reach == Reach::Shut && self.is_told(asker) {
			return Standing::Shut;
		}
		let (.., origin) = key;
		Standing::Open {
			origin,
			filing,
			next,
			reach,
		}
	}

	// --- What changes it ---

	/// `peer` said that it has no way for a request for `broadcast`: none goes there before
	/// `until`.
	pub(crate) fn refuse(&mut self, peer: N, broadcast: &Broadcast<I>, until: Instant) {
		if !self.peers.contains_key(&peer) {
			return;
		}
		match (self.refused.entry(broadcast.clone()).or_default()).insert(peer, until) {
			Some(was) => {
				self.refusals.remove(&(was, broadcast.clone(), peer));
			}
			None => self.stray(peer, broadcast),
		}
		self.refusals.insert((until, broadcast.clone(), peer));
		self.doubt(broadcast);
		self.done();
	}

	/// Whether anyone refused a request for `broadcast` a while ago.
	pub(crate) fn refuses(&self, broadcast: &Broadcast<I>) -> bool {
		self.refused.contains_key(broadcast)
	}

	/// Nobody asks for `broadcast` any more. Who refused it is forgotten, unless a claim is
	/// filed there, which stays without that way: shown again at once, it would be asked for
	/// at once.
	pub(crate) fn pardon(&mut self, broadcast: &Broadcast<I>) {
		let claimed = (self.claimants.get(&broadcast.0)).is_some_and(|claims| claims.contains_key(&broadcast.1));
		if claimed {
			return;
		}
		let Some(peers) = self.refused.remove(broadcast) else {
			return;
		};
		for (peer, until) in peers {
			self.refusals.remove(&(until, broadcast.clone(), peer));
			self.unstray(peer, broadcast);
		}
		self.relented = true;
		self.doubt(broadcast);
		self.done();
	}

	/// Heed `peer`'s refusal of `broadcast` no more.
	fn relent(&mut self, peer: N, broadcast: &Broadcast<I>) {
		let mut refused = false;
		if let Some(peers) = self.refused.get_mut(broadcast) {
			refused = peers.remove(&peer).is_some();
			if peers.is_empty() {
				self.refused.remove(broadcast);
			}
		}
		if refused {
			self.unstray(peer, broadcast);
		}
		self.relented = true;
		self.doubt(broadcast);
	}

	/// A request for `broadcast` may leave the way over `peer` from now on.
	fn stray(&mut self, peer: N, broadcast: &Broadcast<I>) {
		for above in ancestors(&broadcast.0) {
			let claim = (above, broadcast.1.clone());
			*(self.strays.entry(claim.clone()).or_default()).entry(peer).or_default() += 1;
			self.unsure.insert(claim);
		}
	}

	/// It takes that way again.
	fn unstray(&mut self, peer: N, broadcast: &Broadcast<I>) {
		for above in ancestors(&broadcast.0) {
			let claim = (above, broadcast.1.clone());
			if let Some(peers) = self.strays.get_mut(&claim) {
				if let Some(count) = peers.get_mut(&peer) {
					*count -= 1;
					if *count == 0 {
						peers.remove(&peer);
					}
				}
				if peers.is_empty() {
					self.strays.remove(&claim);
				}
			}
			self.unsure.insert(claim);
		}
	}

	/// Whether a request for `broadcast`, or for one below it, may leave the way over `next`.
	fn strays(&self, next: Next<N>, broadcast: &Broadcast<I>) -> bool {
		let (Next::Local(peer) | Next::Via(peer)) = next;
		(self.strays.get(broadcast)).is_some_and(|peers| peers.contains_key(&peer))
	}

	/// The claims of `origin` that a request may leave its way under.
	fn strays_of(&self, origin: NodeName) -> Vec<Broadcast<I>> {
		let Some(known) = self.known.get(&origin) else {
			return Vec::new();
		};
		// Whichever are fewer, since many routes may change at once.
		self.count(known.items.len().min(self.strays.len()));
		match known.items.len() < self.strays.len() {
			true => (known.items.keys())
				.filter(|broadcast| self.strays.contains_key(broadcast))
				.cloned()
				.collect(),
			false => (self.strays.keys())
				.filter(|broadcast| known.items.contains_key(broadcast))
				.cloned()
				.collect(),
		}
	}

	/// Whether `asker` is a routing neighbour that is told which claims have no way.
	fn is_told(&self, asker: Option<N>) -> bool {
		(asker.and_then(|asker| self.peers.get(&asker))).is_some_and(|peer| peer.port.reach && peer.routing().is_some())
	}

	/// Relent of each refusal that ended by now. Whether there was one.
	pub(super) fn relent_due(&mut self) {
		while (self.refusals.first()).is_some_and(|(until, ..)| *until <= self.now) {
			let (_, broadcast, peer) = self.refusals.pop_first().expect("a refusal");
			self.relent(peer, &broadcast);
		}
	}

	/// The session to `peer` closed: nothing of what it refused is left.
	pub(super) fn unreach(&mut self, peer: N) {
		let refused: Vec<_> = (self.refusals.extract_if(.., |(.., by)| *by == peer)).collect();
		for (_, broadcast, peer) in refused {
			self.relent(peer, &broadcast);
		}
	}

	/// A request at `broadcast` may go elsewhere than it did, or nowhere.
	fn doubt(&mut self, broadcast: &Broadcast<I>) {
		self.dirty.insert(broadcast.clone());
		// This node's own claim may come from another neighbour, or be available again.
		if self.givers.contains_key(broadcast) {
			self.restate_batch([(broadcast.clone(), Change::Lost)]);
		}
	}

	/// The routes to `origin` changed. Each of its claims that doesn't simply follow the best
	/// one may stand otherwise.
	pub(super) fn reroute(&mut self, origin: NodeName) {
		self.rerouted.insert(origin);
		let heard = (self.heard.get(&origin).into_iter().flat_map(BTreeMap::values))
			.flat_map(|heard| heard.reach.keys())
			.cloned();
		let found: Vec<_> = heard.chain(self.strays_of(origin)).collect();
		self.dirty.extend(found);
	}

	// --- What routing neighbours say of it, and are told ---

	/// `from` says whether it has a way to `origin`'s claim, which it gave.
	pub(super) fn hear_reach(
		&mut self,
		from: N,
		origin: NodeName,
		broadcast: Broadcast<I>,
		reach: Reach,
	) -> Result<(), Error> {
		if !self.peers[&from].port.reach {
			return Err(Error::Role);
		}
		let heard = (self.heard.get_mut(&origin))
			.and_then(|offers| offers.get_mut(&from))
			.filter(|heard| heard.items.contains_key(&broadcast))
			.ok_or(Error::Unrouted)?;
		match reach {
			Reach::Open => heard.reach.remove(&broadcast),
			_ => heard.reach.insert(broadcast.clone(), reach),
		};
		self.dirty.insert(broadcast);
		Ok(())
	}

	/// Tell each routing neighbour that takes it which of the claims it holds from here have a
	/// way for its requests, where that changed since it was last told.
	pub(super) fn signal(&mut self) {
		let mut due = std::mem::take(&mut self.unsure);
		let rerouted = std::mem::take(&mut self.rerouted);
		let peers: BTreeSet<N> = (self.routing.iter().copied())
			.filter(|peer| self.peers[peer].port.reach)
			.collect();
		if peers.is_empty() {
			return;
		}
		self.collect_mixed(&rerouted, &mut due);
		for origin in rerouted {
			self.collect_rerouted(origin, &mut due);
		}
		for broadcast in &due {
			self.signal_claim(&peers, broadcast);
		}
		#[cfg(test)]
		if self.checked {
			self.check_signal(&peers);
		}
	}

	/// Add to `due` each broadcast that a request may follow a claim filed above for instead,
	/// by one of the nodes the routes to which changed.
	fn collect_mixed(&self, rerouted: &BTreeSet<NodeName>, due: &mut BTreeSet<Broadcast<I>>) {
		if rerouted.is_empty() {
			return;
		}
		for (identity, path) in self.raised.mixed() {
			self.visit();
			let below = ancestors(path).any(|above| {
				let raised = self.is_raised(identity, path, &above);
				raised && (self.claimants_of(&(above, identity.clone())).iter()).any(|origin| rerouted.contains(origin))
			});
			if below {
				due.insert((path.clone(), identity.clone()));
			}
		}
	}

	/// Add to `due` each broadcast that may have another way than before, now that the routes
	/// to `origin` changed. Those are few, whatever `origin` claims: any other of its claims
	/// has the offered route for whoever holds it, before and after.
	fn collect_rerouted(&self, origin: NodeName, due: &mut BTreeSet<Broadcast<I>>) {
		// Another node claims it too.
		let ranked = self.ranked.get(&origin).into_iter().flatten();
		due.extend(ranked.filter(|broadcast| self.shared(broadcast)).cloned());
		// A neighbour said that it has another way, or none, or refused a request.
		let heard = self.heard.get(&origin).into_iter().flat_map(BTreeMap::values);
		due.extend(heard.flat_map(|heard| heard.reach.keys()).cloned());
		due.extend(self.strays_of(origin));
		// Or did, when the neighbours were last told.
		for peer in self.sent_to.get(&origin).into_iter().flatten() {
			due.extend(
				self.reaches
					.get(&(*peer, origin))
					.into_iter()
					.flat_map(BTreeMap::keys)
					.cloned(),
			);
		}
	}

	fn signal_claim(&mut self, peers: &BTreeSet<N>, broadcast: &Broadcast<I>) {
		let plain = self.is_plain(broadcast);
		if plain && self.reaches.is_empty() {
			return;
		}
		let mut told: Vec<(N, NodeName, Reach)> = Vec::new();
		// One request each, however many nodes claim it.
		let mut found: BTreeMap<N, Reach> = BTreeMap::new();
		for origin in self.claimants_of(broadcast) {
			let available = (self.claim_of(origin, broadcast)).is_some_and(|claim| !claim.unavailable);
			for &peer in (self.sent_to.get(&origin).into_iter().flatten()).filter(|peer| peers.contains(peer)) {
				self.visit();
				let reach = match plain || !available {
					true => Reach::Open,
					false => *(found.entry(peer)).or_insert_with(|| self.reach_for(peer, broadcast)),
				};
				told.push((peer, origin, reach));
			}
		}
		for (peer, origin, reach) in told {
			let claims = self.reaches.entry((peer, origin)).or_default();
			let was = match reach {
				Reach::Open => claims.remove(broadcast),
				_ => claims.insert(broadcast.clone(), reach),
			};
			if claims.is_empty() {
				self.reaches.remove(&(peer, origin));
			}
			if was.unwrap_or(Reach::Open) != reach {
				let msg = Msg::Reach {
					origin,
					broadcast: broadcast.clone(),
					reach,
				};
				self.out.push((peer, Queued::new(msg)));
			}
		}
	}

	/// The nodes that claim `broadcast`.
	pub(super) fn claimants_of(&self, (path, identity): &Broadcast<I>) -> Vec<NodeName> {
		let claims = self.claimants.get(path).and_then(|claims| claims.get(identity));
		claims.into_iter().flatten().copied().collect()
	}

	/// What `peer` is to be told of a request for `broadcast`.
	fn reach_for(&self, peer: N, broadcast: &Broadcast<I>) -> Reach {
		match self.standing(broadcast, Some(peer)) {
			Standing::Open { reach, .. } => reach,
			Standing::Soon => Reach::Open,
			Standing::Shut | Standing::Barred => Reach::Shut,
		}
	}

	/// Whether a request for `broadcast` from whoever is offered a route to its only claimant
	/// follows that route, as nearly every one does.
	fn is_plain(&self, broadcast: &Broadcast<I>) -> bool {
		let claimants = self.claimants_of(broadcast);
		let Some(&origin) = claimants.first() else {
			return true;
		};
		let Some(claim) = self.claim_of(origin, broadcast) else {
			return false;
		};
		if claimants.len() > 1 || claim.unavailable || self.strays.contains_key(broadcast) {
			return false;
		}
		let (path, identity) = broadcast;
		let tier = self.tier(path, identity, ancestors(path).rev());
		if tier.is_empty() || (tier.iter()).any(|(filing, at)| filing != path || precedence(&claim.item) != *at) {
			return false;
		}
		if self.is_self(origin) {
			return self.sources.contains_key(broadcast);
		}
		(self.best.get(&origin)).is_some_and(|best| {
			matches!(
				self.lead_by(origin, best, broadcast, path, None),
				Lead::To(_, Reach::Open)
			)
		})
	}

	/// `peer` holds `origin`'s claims from here no more.
	pub(super) fn unsignal(&mut self, peer: N, origin: NodeName) {
		self.reaches.remove(&(peer, origin));
	}

	/// `origin` claims `broadcast` no more, so nobody holds what they were told of its way.
	pub(super) fn unsignal_claim(&mut self, origin: NodeName, broadcast: &Broadcast<I>) {
		if self.reaches.is_empty() {
			return;
		}
		for &peer in self.sent_to.get(&origin).into_iter().flatten() {
			if let Some(claims) = self.reaches.get_mut(&(peer, origin)) {
				claims.remove(broadcast);
				if claims.is_empty() {
					self.reaches.remove(&(peer, origin));
				}
			}
		}
	}

	/// Each routing neighbour that takes it was told the way to every available claim that it
	/// holds, as it stands now.
	#[cfg(test)]
	fn check_signal(&self, peers: &BTreeSet<N>) {
		let work = self.work.get();
		for (origin, holders) in &self.sent_to {
			let items = self.known.get(origin).into_iter().flat_map(|known| known.items.keys());
			let available: Vec<_> = items
				.filter(|broadcast| (self.claim_of(*origin, broadcast)).is_some_and(|claim| !claim.unavailable))
				.collect();
			for peer in holders.intersection(peers) {
				// Only a client reads the local view, and no route goes to one.
				if self.peers[peer].port.view_local {
					continue;
				}
				let told = self.reaches.get(&(*peer, *origin));
				for &broadcast in &available {
					let was = told.and_then(|told| told.get(broadcast)).copied();
					assert_eq!(
						was.unwrap_or(Reach::Open),
						self.reach_for(*peer, broadcast),
						"what {peer:?} was told of the way to {broadcast:?} of {origin:?}"
					);
				}
				for broadcast in told.into_iter().flat_map(BTreeMap::keys) {
					assert!(available.contains(&broadcast), "a way to what {peer:?} doesn't hold");
				}
			}
		}
		assert!(
			(self.reaches.iter()).all(|((peer, origin), told)| {
				!told.is_empty() && self.sent_to.get(origin).is_some_and(|holders| holders.contains(peer))
			}),
			"ways told to no holder"
		);
		self.work.set(work);
	}
}

/// How good a way is that leaves the offered routes for a neighbour whose own way is `reach`.
fn aside(reach: Reach) -> Reach {
	match reach {
		Reach::Open => Reach::Detour,
		Reach::Detour | Reach::Shut => Reach::Shut,
	}
}

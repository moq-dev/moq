//! What a Route Stream receives: the routes and claims the peer answers with.
//!
//! Everything goes to the service's route node. A peer exchanging no routes may claim only
//! what its grant covers whole: the rest is held here, filed once a grant covers it, and
//! taken back from the node once none does. One the service would not take is never filed.

use std::{
	collections::{BTreeMap, BTreeSet, HashMap, VecDeque},
	sync::Arc,
};

use super::{Error, Limits, error::Fault, rooted::Rooted};
use crate::{
	Identity, Path, Prefixes,
	route::{
		self,
		node::{Broadcast, Change, Claim, Msg},
		relay::{Edit, NodeName},
	},
	wire::Route,
};

/// What every Route Stream of a link makes this side hold, never past its [`Limits`].
pub(super) struct Usage {
	/// Routes and claims, and claims broader than a prefix the peer asks for, once for each.
	claims: usize,
	/// Bytes of the claims' paths and identities.
	bytes: usize,
	/// Told of every change to `claims`: those of each service, since the limit spans them all.
	stats: Vec<Arc<dyn route::Stats>>,
}

impl Usage {
	pub(super) fn new(stats: Vec<Arc<dyn route::Stats>>) -> Self {
		Self {
			claims: 0,
			bytes: 0,
			stats,
		}
	}

	fn set(&mut self, claims: usize) {
		if std::mem::replace(&mut self.claims, claims) != claims {
			self.stats.iter().for_each(|stats| stats.claims(claims));
		}
	}

	fn take(&mut self, limits: &Limits, bytes: usize) -> Result<(), Fault> {
		let (claims, bytes) = (self.claims + 1, self.bytes + bytes);
		if claims > limits.claims || bytes > limits.claim_bytes {
			return Err(Fault::Route(route::Close::Other, Error::TooMany("claims")));
		}
		self.bytes = bytes;
		self.set(claims);
		Ok(())
	}

	/// The peer is told `now` claims broader than one of its prefixes rather than `was`, which
	/// stands if this fails.
	pub(super) fn present(&mut self, limits: &Limits, was: usize, now: usize) -> Result<(), Error> {
		let claims = self.claims - was + now;
		if claims > limits.claims {
			return Err(Error::TooMany("claims"));
		}
		self.set(claims);
		Ok(())
	}

	/// The peer is told none of the `was` it was charged for.
	pub(super) fn release_presented(&mut self, was: usize) {
		self.set(self.claims - was);
	}

	fn release(&mut self, bytes: usize) {
		self.bytes -= bytes;
		self.set(self.claims - 1);
	}

	/// The link is over, and holds nothing.
	pub(super) fn clear(&mut self) {
		self.bytes = 0;
		self.set(0);
	}
}

/// A prefix this side asks for.
struct Asked {
	path: Path,
	synced: bool,
}

/// An edit the peer has yet to answer.
struct Editing {
	remove: Vec<u64>,
	add: Vec<(u64, Path)>,
}

/// A live claim of the peer's.
struct Held {
	broadcast: Broadcast,
	claim: Claim,
	/// The node holds it.
	filed: bool,
	/// The forwarding node whose route's floor closed over it, of a peer that exchanges routes.
	origin: Option<NodeName>,
}

impl Held {
	fn bytes(&self) -> usize {
		self.broadcast.0.len() + self.broadcast.1.as_str().len()
	}
}

/// A route the peer offers.
struct Offered {
	origin: NodeName,
	claims: BTreeMap<Broadcast, u64>,
}

/// The latest change to a claim since the last floor.
struct Pending {
	broadcast: Broadcast,
	change: Change,
	/// The claim started since the floor too, so the node never heard of it.
	fresh: bool,
}

pub(super) struct Heard {
	/// The peer exchanges routes.
	routing: bool,
	/// What it may claim, when it does not.
	allowed: Prefixes,
	/// The most any of its claims ranks at, when it does not. The node applies it to routes.
	priority: i8,
	/// Whether this side also wants hidden claims.
	hidden: bool,
	/// The node's edits the peer has yet to be sent: one at a time is unanswered.
	asks: VecDeque<Edit>,
	editing: Option<Editing>,
	asked: BTreeMap<u64, Asked>,
	/// The Prefix ID of each path asked for, unanswered edits included.
	ids: BTreeMap<Path, u64>,
	next_prefix: u64,
	answered: bool,
	claims: HashMap<u64, Held>,
	/// The Claim ID of each broadcast, for a peer exchanging no routes.
	by_broadcast: BTreeMap<Path, BTreeMap<Identity, u64>>,
	next_claim: u64,
	routes: HashMap<u64, Offered>,
	named: HashMap<NodeName, u64>,
	next_route: u64,
	/// The claim changes since the last floor.
	batch: BTreeMap<u64, Pending>,
}

impl Heard {
	pub fn new(routing: bool, allowed: Prefixes, priority: i8, hidden: bool) -> Self {
		Self {
			routing,
			allowed,
			priority,
			hidden,
			asks: VecDeque::new(),
			editing: None,
			asked: BTreeMap::new(),
			ids: BTreeMap::new(),
			next_prefix: 0,
			answered: false,
			claims: HashMap::new(),
			by_broadcast: BTreeMap::new(),
			next_claim: 0,
			routes: HashMap::new(),
			named: HashMap::new(),
			next_route: 0,
			batch: BTreeMap::new(),
		}
	}

	/// The most a claim ranks at, before the peer sent one.
	pub fn prioritize(&mut self, priority: i8) {
		self.priority = priority;
	}

	/// Whether a batch of claims is still open, which nothing else may interrupt.
	pub fn batching(&self) -> bool {
		!self.batch.is_empty()
	}

	/// Whether the peer sent every claim it held of all this side asks it for.
	pub fn synced(&self) -> bool {
		self.answered && self.editing.is_none() && self.asks.is_empty() && self.asked.values().all(|asked| asked.synced)
	}

	/// The node edits what this side asks the peer for.
	pub fn ask(&mut self, edit: Edit, out: &mut Vec<Route>) {
		self.asks.push_back(edit);
		self.pump(out);
	}

	fn pump(&mut self, out: &mut Vec<Route>) {
		if self.editing.is_some() {
			return;
		}
		let Some(edit) = self.asks.pop_front() else { return };
		// The node validated the edit, so it asked for whatever it removes.
		let remove: Vec<u64> = (edit.remove.iter()).filter_map(|path| self.ids.remove(path)).collect();
		let mut add = Vec::new();
		for path in edit.add {
			let id = self.next_prefix;
			self.next_prefix += 1;
			self.ids.insert(path.clone(), id);
			add.push((id, path));
		}
		out.push(Route::Request {
			remove: remove.clone(),
			add: add.iter().map(|(_, path)| (path.clone(), self.hidden)).collect(),
		});
		self.editing = Some(Editing { remove, add });
	}

	/// Take in a message, its CLAIM_REQUESTs aside. What it changes reaches the node's other
	/// links at its next flush.
	pub fn recv(
		&mut self,
		stream: &Rooted,
		msg: Route,
		limits: &Limits,
		usage: &mut Usage,
		out: &mut Vec<Route>,
	) -> Result<(), Fault> {
		let routes = matches!(
			msg,
			Route::Floor { .. } | Route::Offer(_) | Route::OfferEnd { .. } | Route::Dead { .. } | Route::Reach { .. }
		);
		if routes && !self.routing {
			return Err(Fault::role("a route from a peer that exchanges none"));
		}
		let batched = matches!(
			msg,
			Route::Start { .. } | Route::Update { .. } | Route::End { .. } | Route::Floor { .. }
		);
		if !self.batch.is_empty() && !batched {
			return Err(Fault::malformed("a message inside a batch of claims"));
		}
		// It counts as received even when it is refused for coming before the first CLAIM_OK.
		if matches!(msg, Route::Dead { .. }) {
			stream.dead(true);
		}
		if !self.answered && !matches!(msg, Route::Ok) {
			return Err(match msg {
				Route::Start { .. } | Route::Offer(_) | Route::Dead { .. } => {
					Fault::unasked("a claim or route before the first CLAIM_OK")
				}
				_ => Fault::malformed("a message before the first CLAIM_OK"),
			});
		}
		match msg {
			Route::Ok => {
				self.ok(stream, usage)?;
				self.pump(out);
				Ok(())
			}
			Route::Synced { prefix } => {
				let asked = (self.asked.get_mut(&prefix)).filter(|asked| !asked.synced);
				let asked = asked.ok_or(Fault::malformed("SYNCED for no such prefix"))?;
				asked.synced = true;
				stream.recv(Msg::Synced(asked.path.clone()))
			}
			Route::Start { path, identity, claim } => self.start(stream, (path, identity), claim, limits, usage),
			Route::Update { id, claim } => self.update(stream, id, claim),
			Route::End { id, lost } => self.end(stream, id, lost, usage),
			Route::Floor { route, revision } => self.floor(stream, route, revision),
			Route::Offer(offer) => {
				let Some(origin) = offer.path.first().map(|hop| hop.node) else {
					return Err(Fault::malformed("a route of no hops"));
				};
				if !self.named.contains_key(&origin) {
					usage.take(limits, 0)?;
					self.named.insert(origin, self.next_route);
					self.routes.insert(
						self.next_route,
						Offered {
							origin,
							claims: BTreeMap::new(),
						},
					);
					self.next_route += 1;
				}
				let offer = Some(offer);
				stream.recv(Msg::Route { origin, offer })
			}
			Route::OfferEnd { id } => {
				let route = (self.routes.remove(&id)).ok_or(Fault::malformed("ROUTE_END for no such route"))?;
				self.named.remove(&route.origin);
				usage.release(0);
				route.claims.values().for_each(|id| self.forget(*id, usage));
				stream.recv(Msg::Route {
					origin: route.origin,
					offer: None,
				})
			}
			Route::Dead { hop, far } => stream.recv(Msg::Dead { hop, far }),
			Route::Reach { id, reach } => {
				let held = self.claims.get(&id);
				let (origin, broadcast) = held
					.and_then(|held| Some((held.origin?, held.broadcast.clone())))
					.ok_or(Fault::malformed("CLAIM_REACH for no such claim"))?;
				stream.recv(Msg::Reach {
					origin,
					broadcast,
					reach,
				})
			}
			Route::Request { .. } => Err(Fault::malformed("a CLAIM_REQUEST inside a batch of claims")),
		}
	}

	/// What the peer may claim changed: file what it now covers, and take back the rest.
	pub fn permit(&mut self, stream: &Rooted, allowed: Prefixes) -> Result<(), Fault> {
		if self.routing || self.allowed == allowed {
			return Ok(());
		}
		self.allowed = allowed;
		let mut changes = Vec::new();
		for held in self.claims.values_mut() {
			let filed = self.allowed.matches(held.broadcast.0.as_str()) && stream.takes(&held.broadcast.0);
			if std::mem::replace(&mut held.filed, filed) != filed {
				let change = match filed {
					true => Change::Live(held.claim.clone()),
					false => Change::Lost,
				};
				changes.push((held.broadcast.clone(), change));
			}
		}
		if !changes.is_empty() {
			stream.recv(Msg::Announce { changes })?;
			stream.flush();
		}
		Ok(())
	}

	/// Let go of everything, once the node did.
	pub fn clear(&mut self, usage: &mut Usage) {
		self.claims.values().for_each(|held| usage.release(held.bytes()));
		self.routes.values().for_each(|_| usage.release(0));
		self.claims.clear();
		self.by_broadcast.clear();
		self.batch.clear();
		self.routes.clear();
		self.named.clear();
	}

	/// Let go of the claim `id`, which the node no longer holds.
	fn forget(&mut self, id: u64, usage: &mut Usage) {
		let Some(held) = self.claims.remove(&id) else { return };
		usage.release(held.bytes());
		let (path, identity) = &held.broadcast;
		if let Some(identities) = self.by_broadcast.get_mut(path) {
			identities.remove(identity);
			if identities.is_empty() {
				self.by_broadcast.remove(path);
			}
		}
	}

	/// CLAIM_OK: the unanswered edit takes effect here. Both sides drop what it removes.
	fn ok(&mut self, stream: &Rooted, usage: &mut Usage) -> Result<(), Fault> {
		let editing = (self.editing.take()).ok_or(Fault::malformed("CLAIM_OK answers no CLAIM_REQUEST"))?;
		self.answered = true;
		for id in editing.remove {
			let Some(asked) = self.asked.remove(&id) else { continue };
			if self.routing {
				// It asked for the whole tree, and now for nothing.
				self.clear(usage);
				continue;
			}
			let gone: Vec<u64> = (self.by_broadcast.get_key_value(&asked.path).into_iter())
				.chain(route::below(&self.by_broadcast, &asked.path))
				.flat_map(|(_, identities)| identities.values().copied())
				.collect();
			gone.into_iter().for_each(|id| self.forget(id, usage));
		}
		for (id, path) in editing.add {
			self.asked.insert(id, Asked { path, synced: false });
		}
		stream.recv(Msg::Edited)
	}

	fn start(
		&mut self,
		stream: &Rooted,
		broadcast: Broadcast,
		mut claim: Claim,
		limits: &Limits,
		usage: &mut Usage,
	) -> Result<(), Fault> {
		let id = self.next_claim;
		self.next_claim += 1;
		usage.take(limits, broadcast.0.len() + broadcast.1.as_str().len())?;
		if self.routing {
			self.batch.insert(
				id,
				Pending {
					broadcast: broadcast.clone(),
					change: Change::Live(claim.clone()),
					fresh: true,
				},
			);
			let held = Held {
				broadcast,
				claim,
				filed: true,
				origin: None,
			};
			self.claims.insert(id, held);
			return Ok(());
		}
		let (path, identity) = &broadcast;
		let asked = |head: &str| self.ids.get(head).is_some_and(|id| self.asked.contains_key(id));
		// One an unanswered edit removes stays asked for until its CLAIM_OK.
		let removing = || {
			let removing = (self.editing.iter()).flat_map(|editing| &editing.remove);
			(removing.filter_map(|id| self.asked.get(id))).any(|asked| route::within(path, &asked.path))
		};
		if !route::heads(path).any(asked) && !removing() {
			return Err(Fault::unasked("a claim outside every requested prefix"));
		}
		let identities = self.by_broadcast.entry(path.clone()).or_default();
		if identities.insert(identity.clone(), id).is_some() {
			return Err(Fault::malformed("two live claims of one path and Identity"));
		}
		claim.priority = claim.priority.min(self.priority);
		let filed = self.allowed.matches(path.as_str()) && stream.takes(path);
		if filed {
			let changes = vec![(broadcast.clone(), Change::Live(claim.clone()))];
			stream.recv(Msg::Announce { changes })?;
		} else {
			stream.refuse(path);
		}
		let held = Held {
			broadcast,
			claim,
			filed,
			origin: None,
		};
		self.claims.insert(id, held);
		Ok(())
	}

	fn update(&mut self, stream: &Rooted, id: u64, mut claim: Claim) -> Result<(), Fault> {
		let held = (self.claims.get_mut(&id)).ok_or(Fault::malformed("CLAIM_UPDATE for no such claim"))?;
		if claim.item.above > held.broadcast.0.parts().count() as u64 {
			return Err(Fault::malformed("a claim above the root"));
		}
		if self.routing {
			held.claim = claim.clone();
			let pending = self.batch.entry(id).or_insert_with(|| Pending {
				broadcast: held.broadcast.clone(),
				change: Change::Lost,
				fresh: false,
			});
			pending.change = Change::Live(claim);
			return Ok(());
		}
		claim.priority = claim.priority.min(self.priority);
		held.claim = claim.clone();
		if !held.filed {
			return Ok(());
		}
		let changes = vec![(held.broadcast.clone(), Change::Live(claim))];
		stream.recv(Msg::Announce { changes })
	}

	fn end(&mut self, stream: &Rooted, id: u64, lost: bool, usage: &mut Usage) -> Result<(), Fault> {
		let change = match lost {
			true => Change::Lost,
			false => Change::Ended,
		};
		let held = (self.claims.get(&id)).ok_or(Fault::malformed("CLAIM_END for no such claim"))?;
		let (broadcast, filed) = (held.broadcast.clone(), held.filed);
		self.forget(id, usage);
		if !self.routing {
			return match filed {
				true => stream.recv(Msg::Announce {
					changes: vec![(broadcast, change)],
				}),
				false => Ok(()),
			};
		}
		if self.batch.get(&id).is_some_and(|pending| pending.fresh) {
			self.batch.remove(&id);
			return Ok(());
		}
		let pending = Pending {
			broadcast,
			change,
			fresh: false,
		};
		self.batch.insert(id, pending);
		Ok(())
	}

	/// CLAIM_FLOOR: the batch is all of the route's, and brings its claims to `revision`.
	fn floor(&mut self, stream: &Rooted, id: u64, revision: route::Rev) -> Result<(), Fault> {
		let route = (self.routes.get_mut(&id)).ok_or(Fault::malformed("CLAIM_FLOOR for no such route"))?;
		let mut changes = Vec::new();
		let mut named = BTreeSet::new();
		for (claim, pending) in std::mem::take(&mut self.batch) {
			let owner = route.claims.get(&pending.broadcast);
			// A claim stays under the route whose floor first closed over it.
			let valid = match pending.fresh {
				true => owner.is_none(),
				false => owner == Some(&claim),
			};
			if !valid || !named.insert(pending.broadcast.clone()) {
				return Err(Fault::malformed("a batch of claims its route does not hold"));
			}
			if let Some(held) = self.claims.get_mut(&claim) {
				held.origin = Some(route.origin);
			}
			match &pending.change {
				Change::Live(_) => _ = route.claims.insert(pending.broadcast.clone(), claim),
				Change::Ended | Change::Lost => _ = route.claims.remove(&pending.broadcast),
			}
			changes.push((pending.broadcast, pending.change));
		}
		stream.recv(Msg::Claims {
			origin: route.origin,
			changes,
			floor: revision,
		})
	}
}

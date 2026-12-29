//! What a Route Stream sends: the routes and claims answering what the peer asks for.
//!
//! The service's route node decides what to tell. A peer exchanging routes hears all of it.
//! Any other peer hears only what both grants cover, so each prefix it asks for is read from
//! the node region by region, and a grant change reshapes those reads in place.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use super::{error::Fault, rooted::Rooted};
use crate::{
	Identity, Path,
	route::{
		self,
		node::{Broadcast, Change, Claim, Msg},
		relay::{Edit, NodeName, Offer},
	},
	wire::{MAX_PREFIX_BYTES, MAX_PREFIXES, Route, prefix_size},
};

/// A prefix the peer asks for.
struct Prefix {
	path: Path,
	/// It also wants the claims below a segment starting with `.`.
	hidden: bool,
	/// What the node is asked for in its place. `None` until the node is.
	reads: Option<BTreeSet<Path>>,
}

/// An edit of the peer's the node has yet to be asked for.
struct Request {
	remove: Vec<Prefix>,
	add: Vec<u64>,
}

/// An edit the node is putting into effect, one at a time.
struct Editing {
	/// What the peer's edit removed. `None` when a grant change made it.
	removed: Option<Vec<Path>>,
	/// The reads whose claims are still to come, with the prefix each answers.
	waits: BTreeMap<Path, u64>,
	/// How many of them each prefix the peer added still waits for.
	unsynced: BTreeMap<u64, usize>,
}

/// A claim the peer holds, counted until it drops.
struct Announced {
	id: u64,
	_guard: Option<Box<dyn Send + Sync>>,
}

/// A claim the node told, and what the peer holds of it.
struct Told {
	claim: Claim,
	sent: Option<Announced>,
}

/// A route the peer holds.
struct Sent {
	id: u64,
	claims: HashMap<Broadcast, Announced>,
}

pub(super) struct Answer {
	/// The peer exchanges routes, so it hears everything.
	routing: bool,
	/// What it may be told of, when it does not.
	regions: BTreeSet<Path>,
	/// What it asks for, by Prefix ID, its latest edit included.
	prefixes: BTreeMap<u64, Prefix>,
	by_path: BTreeMap<Path, u64>,
	/// The bytes they take in a CLAIM_REQUEST.
	size: usize,
	next_prefix: u64,
	request: Option<Request>,
	editing: Option<Editing>,
	/// The reads no longer match `regions`.
	stale: bool,
	told: BTreeMap<Path, BTreeMap<Identity, Told>>,
	next_claim: u64,
	routes: HashMap<NodeName, Sent>,
	next_route: u64,
}

impl Answer {
	pub fn new(routing: bool, regions: BTreeSet<Path>) -> Self {
		Self {
			routing,
			regions,
			prefixes: BTreeMap::new(),
			by_path: BTreeMap::new(),
			size: 0,
			next_prefix: 0,
			request: None,
			editing: None,
			stale: false,
			told: BTreeMap::new(),
			next_claim: 0,
			routes: HashMap::new(),
			next_route: 0,
		}
	}

	/// CLAIM_REQUEST: the peer edits what it asks for.
	pub fn request(&mut self, stream: &mut Rooted, remove: Vec<u64>, add: Vec<(Path, bool)>) -> Result<(), Fault> {
		let unanswered = (self.editing.as_ref()).is_some_and(|editing| editing.removed.is_some());
		if unanswered || self.request.is_some() {
			return Err(Fault::malformed("a CLAIM_REQUEST before the last was answered"));
		}
		let mut removed = Vec::new();
		for id in remove {
			let prefix =
				(self.prefixes.remove(&id)).ok_or(Fault::malformed("a CLAIM_REQUEST removes no such prefix"))?;
			self.by_path.remove(&prefix.path);
			self.size -= prefix_size(&prefix.path);
			removed.push(prefix);
		}
		let mut added = Vec::new();
		for (path, hidden) in add {
			let above = route::heads(&path).any(|head| self.by_path.contains_key(head));
			if above || route::below(&self.by_path, &path).next().is_some() {
				return Err(Fault::malformed("one requested prefix inside another"));
			}
			self.size += prefix_size(&path);
			let id = self.next_prefix;
			self.next_prefix += 1;
			self.by_path.insert(path.clone(), id);
			self.prefixes.insert(
				id,
				Prefix {
					path,
					hidden,
					reads: None,
				},
			);
			added.push(id);
		}
		if self.prefixes.len() > MAX_PREFIXES || self.size > MAX_PREFIX_BYTES {
			return Err(Fault::malformed("too many requested prefixes"));
		}
		self.request = Some(Request {
			remove: removed,
			add: added,
		});
		self.pump(stream)
	}

	/// What the peer may be told of changed.
	pub fn permit(&mut self, stream: &mut Rooted, regions: BTreeSet<Path>, out: &mut Vec<Route>) -> Result<(), Fault> {
		if self.routing || self.regions == regions {
			return Ok(());
		}
		self.regions = regions;
		self.stale = true;
		// At once, rather than when the node gets to it: what a grant no longer covers is not
		// told again meanwhile. What goes is told first, so a peer at its cap has room.
		let all: Vec<Broadcast> = (self.told.iter())
			.flat_map(|(path, told)| told.keys().map(|identity| (path.clone(), identity.clone())))
			.collect();
		let (stay, go): (Vec<_>, Vec<_>) = all.into_iter().partition(|(path, _)| self.shows(path));
		for (path, identity) in go.into_iter().chain(stay) {
			self.sync(stream, &path, &identity, false, out);
		}
		self.pump(stream)
	}

	/// Take in what the node says next.
	pub fn output(&mut self, stream: &mut Rooted, msg: Msg, out: &mut Vec<Route>) -> Result<(), Fault> {
		match msg {
			Msg::Route { origin, offer } => self.route(origin, offer, out),
			Msg::Claims { origin, changes, floor } => self.claims(stream, origin, changes, floor, out),
			Msg::Dead { hop, far } => {
				stream.dead(false);
				out.push(Route::Dead { hop, far });
			}
			Msg::Reach {
				origin,
				broadcast,
				reach,
			} => {
				let held = self.routes.get(&origin).and_then(|sent| sent.claims.get(&broadcast));
				out.extend(held.map(|held| Route::Reach { id: held.id, reach }));
			}
			Msg::Announce { changes } => {
				for ((path, identity), change) in changes {
					self.announce(stream, path, identity, change, out);
				}
			}
			Msg::Edited => {
				self.edited(out);
				self.pump(stream)?;
			}
			Msg::Synced(read) => {
				self.synced(&read, out);
				self.pump(stream)?;
			}
			// The other half asks, and the router never sends a drain.
			Msg::Ask(_) | Msg::Drain { .. } => {}
		}
		Ok(())
	}

	/// What the node is asked for in place of `prefix`: itself, or each region within it, as
	/// `stream` reads them.
	fn narrow(&self, stream: &Rooted, prefix: &Path) -> BTreeSet<Path> {
		stream.reads(match self.routing || route::within_any(prefix, &self.regions) {
			true => BTreeSet::from([prefix.clone()]),
			false => route::within_set(&self.regions, prefix).cloned().collect(),
		})
	}

	/// Whether the peer is told of a claim at `path`.
	fn shows(&self, path: &Path) -> bool {
		let Some(id) = route::heads(path).find_map(|head| self.by_path.get(head)) else {
			return false;
		};
		let prefix = &self.prefixes[id];
		let below = path.strip_prefix(&prefix.path);
		(prefix.hidden || below.is_some_and(|below| !below.is_hidden())) && route::within_any(path, &self.regions)
	}

	/// Ask the node for the next edit, unless it is still putting one into effect. A grant
	/// change goes before a request, so the CLAIM_OK of the request follows what it shows.
	fn pump(&mut self, stream: &mut Rooted) -> Result<(), Fault> {
		if self.editing.is_some() {
			return Ok(());
		}
		loop {
			if std::mem::take(&mut self.stale) {
				let mut edit = Edit::default();
				let mut waits = BTreeMap::new();
				let moved: Vec<(u64, BTreeSet<Path>)> = (self.prefixes.iter())
					.filter(|(_, prefix)| prefix.reads.is_some())
					.map(|(id, prefix)| (*id, self.narrow(stream, &prefix.path)))
					.collect();
				for (id, reads) in moved {
					let prefix = self.prefixes.get_mut(&id).expect("listed above");
					let before = prefix.reads.replace(reads.clone()).unwrap_or_default();
					edit.remove.extend(before.difference(&reads).cloned());
					for read in reads.difference(&before) {
						edit.add.push(read.clone());
						waits.insert(read.clone(), id);
					}
				}
				if edit == Edit::default() {
					continue;
				}
				stream.reshape(edit)?;
				self.editing = Some(Editing {
					removed: None,
					waits,
					unsynced: BTreeMap::new(),
				});
			} else if let Some(request) = self.request.take() {
				let mut edit = Edit::default();
				let mut removed = Vec::new();
				for prefix in request.remove {
					edit.remove.extend(prefix.reads.unwrap_or_default());
					removed.push(prefix.path);
				}
				let mut waits = BTreeMap::new();
				let mut unsynced = BTreeMap::new();
				for id in request.add {
					let reads = self.narrow(stream, &self.prefixes[&id].path);
					edit.add.extend(reads.iter().cloned());
					waits.extend(reads.iter().map(|read| (read.clone(), id)));
					unsynced.insert(id, reads.len());
					self.prefixes.get_mut(&id).expect("added by the request").reads = Some(reads);
				}
				stream.ask(edit)?;
				self.editing = Some(Editing {
					removed: Some(removed),
					waits,
					unsynced,
				});
			} else {
				return Ok(());
			}
			stream.flush();
			return Ok(());
		}
	}

	/// The edit takes effect here, for both sides.
	fn edited(&mut self, out: &mut Vec<Route>) {
		let Some(editing) = &mut self.editing else { return };
		if let Some(removed) = editing.removed.take() {
			out.push(Route::Ok);
			for prefix in &removed {
				let gone: Vec<Path> = (self.told.get_key_value(prefix).into_iter())
					.chain(route::below(&self.told, prefix))
					.map(|(path, _)| path.clone())
					.collect();
				gone.iter().for_each(|path| _ = self.told.remove(path));
				// A peer exchanging routes only ever asks for the whole tree.
				self.routes.clear();
			}
			// One outside the grants has nothing to wait for.
			editing.unsynced.retain(|id, reads| {
				if *reads == 0 {
					out.push(Route::Synced { prefix: *id });
				}
				*reads > 0
			});
		}
		if editing.waits.is_empty() {
			self.editing = None;
		}
	}

	/// The node told every claim within `read`.
	fn synced(&mut self, read: &Path, out: &mut Vec<Route>) {
		let Some(editing) = &mut self.editing else { return };
		if let Some(id) = editing.waits.remove(read)
			&& let Some(reads) = editing.unsynced.get_mut(&id)
		{
			*reads -= 1;
			if *reads == 0 {
				editing.unsynced.remove(&id);
				out.push(Route::Synced { prefix: id });
			}
		}
		if editing.waits.is_empty() {
			self.editing = None;
		}
	}

	fn announce(&mut self, stream: &Rooted, path: Path, identity: Identity, change: Change, out: &mut Vec<Route>) {
		match change {
			Change::Live(claim) => {
				let told = self.told.entry(path.clone()).or_default();
				let sent = told.remove(&identity).and_then(|told| told.sent);
				told.insert(identity.clone(), Told { claim, sent });
				self.sync(stream, &path, &identity, true, out);
			}
			change => {
				let Some(told) = self.told.get_mut(&path) else { return };
				let gone = told.remove(&identity);
				if told.is_empty() {
					self.told.remove(&path);
				}
				if let Some(sent) = gone.and_then(|gone| gone.sent) {
					out.push(Route::End {
						id: sent.id,
						lost: change == Change::Lost,
					});
				}
			}
		}
	}

	/// Bring what the peer holds of a told claim in line with what it may be told.
	fn sync(&mut self, stream: &Rooted, path: &Path, identity: &Identity, changed: bool, out: &mut Vec<Route>) {
		let shows = self.shows(path);
		let Some(told) = self.told.get_mut(path).and_then(|told| told.get_mut(identity)) else {
			return;
		};
		match (&told.sent, shows) {
			(None, true) => {
				told.sent = Some(Announced {
					id: self.next_claim,
					_guard: stream.announce(path),
				});
				self.next_claim += 1;
				out.push(Route::Start {
					path: path.clone(),
					identity: identity.clone(),
					claim: told.claim.clone(),
				});
			}
			(Some(sent), true) if changed => out.push(Route::Update {
				id: sent.id,
				claim: told.claim.clone(),
			}),
			(Some(sent), false) => {
				// Its publisher never ended it.
				out.push(Route::End {
					id: sent.id,
					lost: true,
				});
				told.sent = None;
			}
			_ => {}
		}
	}

	fn route(&mut self, origin: NodeName, offer: Option<Offer>, out: &mut Vec<Route>) {
		match offer {
			Some(offer) => {
				let next = &mut self.next_route;
				self.routes.entry(origin).or_insert_with(|| {
					let id = *next;
					*next += 1;
					Sent {
						id,
						claims: HashMap::new(),
					}
				});
				out.push(Route::Offer(offer));
			}
			// The claims under it go with it.
			None => out.extend(self.routes.remove(&origin).map(|sent| Route::OfferEnd { id: sent.id })),
		}
	}

	fn claims(
		&mut self,
		stream: &Rooted,
		origin: NodeName,
		changes: Vec<(Broadcast, Change)>,
		revision: route::Rev,
		out: &mut Vec<Route>,
	) {
		let Some(sent) = self.routes.get_mut(&origin) else {
			return;
		};
		for (broadcast, change) in changes {
			let id = sent.claims.get(&broadcast).map(|held| held.id);
			match (id, change) {
				(Some(id), Change::Live(claim)) => out.push(Route::Update { id, claim }),
				(None, Change::Live(claim)) => {
					let (path, identity) = broadcast.clone();
					let held = Announced {
						id: self.next_claim,
						_guard: stream.announce(&path),
					};
					out.push(Route::Start { path, identity, claim });
					sent.claims.insert(broadcast, held);
					self.next_claim += 1;
				}
				(Some(id), change) => {
					sent.claims.remove(&broadcast);
					out.push(Route::End {
						id,
						lost: change == Change::Lost,
					});
				}
				(None, _) => {}
			}
		}
		out.push(Route::Floor {
			route: sent.id,
			revision,
		});
	}
}

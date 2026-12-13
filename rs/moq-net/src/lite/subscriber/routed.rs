//! Lite-07: what the peer sends on its Announce Stream as a publisher, feeding the
//! origin's route node.
//!
//! The session asks the peer for a set of prefixes. A peer that forwards and is trusted
//! with the whole tree answers with routes, and under each the claims of the node it
//! leads to, a batch of them closed by its ANNOUNCE_FLOOR. Any other peer answers with
//! claims alone, each taking effect as it arrives. Everything goes to the
//! [`route::Node`], which decides which session serves each claim it shows, and the
//! session puts the ones it is handed into the origin, minting a source per request.

use std::{
	collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque},
	ops::Bound,
	sync::Arc,
	task::Poll,
};

use crate::{
	Error, Identity, Path, lite,
	route::{
		self, NodeName,
		node::{self, Change, Claim, Msg},
		relay,
	},
	stats::{RouteClose, RouteRefusal, Withdrawal},
	util::shrink,
};

use super::{AnnouncedRoute, Subscriber};

#[cfg(feature = "_fuzz")]
mod bench;
#[cfg(feature = "_fuzz")]
pub use bench::{ClaimBench, ClaimShape};

/// A prefix this session asked the peer for, by its Prefix ID.
struct Asked {
	/// Absolute.
	path: Path,
	/// Relative to the session, as the wire names it.
	relative: Path,
	/// The peer answered the ANNOUNCE_REQUEST adding it, so its stream may name it.
	live: bool,
}

/// An ANNOUNCE_REQUEST the peer has not answered yet.
struct Editing {
	/// What this answer can certify, narrowed by any revocations before it arrives.
	grant: Option<crate::Prefixes>,
	remove: Vec<u64>,
	add: Vec<u64>,
}

/// One live claim the peer sent, by its Announce ID.
struct WireClaim {
	/// Absolute: the origin node keys every claim from the origin's root. `None` when
	/// it is no path this node can hold, which the claim then never has.
	path: Option<Path>,
	/// Relative to the session, as the wire names it.
	relative: Option<Path>,
	identity: Identity,
	claim: Claim,
	/// The node whose claim it is, once a floor closed the batch that started it.
	origin: Option<NodeName>,
	/// The absolute paths the node holds it at (see [`Routed::filing`]): none when the
	/// session may carry nothing beneath it.
	filed: Vec<Path>,
	/// The bytes of its path, charged to the session's budget while it lives.
	_bytes: crate::session::Slot,
}

/// A change to the claim with an Announce ID, waiting for the floor that closes its batch.
struct Pending {
	id: u64,
	broadcast: node::Broadcast,
	change: Change,
}

/// The claim changes since the last floor, at most one per claim, in the order each
/// claim first changed. A peer that withholds the floor then holds no more here than
/// the claims it keeps live and those the last floor left it.
#[derive(Default)]
struct Batch {
	changes: BTreeMap<u64, Pending>,
	/// Where each live claim's change is.
	live: HashMap<u64, u64>,
	next: u64,
}

impl Batch {
	fn is_empty(&self) -> bool {
		self.changes.is_empty()
	}

	fn push(&mut self, pending: Pending) -> u64 {
		let at = self.next;
		self.next += 1;
		self.changes.insert(at, pending);
		at
	}

	/// The claim `id` started or changed: only its latest state is kept.
	fn live(&mut self, id: u64, broadcast: node::Broadcast, change: Change) {
		match self.live.get(&id).and_then(|at| self.changes.get_mut(at)) {
			Some(pending) => pending.change = change,
			None => {
				let at = self.push(Pending { id, broadcast, change });
				self.live.insert(id, at);
			}
		}
	}

	/// The claim `id` ended. One the node was never `told`, started within this batch,
	/// leaves nothing to tell.
	fn end(&mut self, id: u64, broadcast: node::Broadcast, change: Change, told: bool) {
		match (self.live.remove(&id), told) {
			(Some(at), false) => {
				self.changes.remove(&at);
			}
			(Some(at), true) => {
				if let Some(pending) = self.changes.get_mut(&at) {
					pending.change = change;
				}
			}
			(None, _) => {
				self.push(Pending { id, broadcast, change });
			}
		}
	}

	fn take(&mut self) -> impl Iterator<Item = Pending> + use<> {
		self.live.clear();
		std::mem::take(&mut self.changes).into_values()
	}
}

/// A claim the node serves through this session.
struct ServedClaim {
	/// The node every request names, or `None` when the peer selects.
	named: Option<NodeName>,
	route: AnnouncedRoute<ServedKey>,
}

/// A served claim's claimant, its path, and the identity it serves.
type ServedKey = (NodeName, Path, Identity);

/// What a closed session leaves in the origin of a claim it served.
struct Left(crate::origin::Claim);

impl node::Orphan for Left {
	fn release(self: Box<Self>, gone: node::Gone) {
		release(self.0, gone);
	}
}

/// Let go of a copy of a claim the origin holds, for the reason `gone` gives.
fn release(claim: crate::origin::Claim, gone: node::Gone) {
	match gone {
		// Dropped, it goes offline, while another copy serves.
		node::Gone::Moved => drop(claim),
		node::Gone::Lost => claim.retire(false),
		node::Gone::Ended => claim.retire(true),
		node::Gone::Withdrawn => claim.withdrawn(),
		_ => claim.retire(false),
	}
}

/// The route layer a lite-07 session's peer feeds.
pub(in crate::lite) struct Routed {
	stream: Arc<node::Stream>,
	/// How the origin's node names itself.
	me: NodeName,
	/// The peer forwards and is trusted with the whole tree: it sends routes.
	routing: bool,
	/// The permit the session filed under. The node holds the peer's claims only where
	/// its limit admits them (see [`filing`]).
	permit: crate::auth::Permit,
	root: Path,
	/// The session's origin handle, whose exclusions and mounts also gate the claims.
	origin: crate::origin::Producer,
	/// What the origin's handle allows, relative to the root.
	allowed: crate::Prefixes,
	/// What the origin's handle and the permit's limit both allow, relative to the root: where
	/// the node may hold the peer's claims.
	scope: crate::Prefixes,
	/// The prefixes the origin wants of the peer, relative to the root, each holding the
	/// origin's readers unsynced until the peer's initial set for it is in.
	wants: BTreeMap<Path, Option<crate::model::Snapshot>>,
	/// The prefixes asked of the peer.
	asked: BTreeMap<u64, Asked>,
	/// Live requests still missing SYNCED, relative to the session like the wants.
	unsynced: BTreeSet<Path>,
	/// Current authorized requests without a surviving, synced answer, including unsent ones.
	missing: BTreeSet<Path>,
	/// What of the grant the peer's answers already cover, `None` for everything: what
	/// a grant change shows beyond it may already be in the peer's answer, unheard here.
	covered: Option<crate::Prefixes>,
	/// What the grant shows beyond `covered` within the wants, held until an answer after
	/// it is in: one per want and prefix of the grant, however often it changes.
	gained: Vec<Gain>,
	/// The grant showed more since the last edit: the next is sent even when it changes
	/// nothing, since its ANNOUNCE_OK follows what the change shows under a wider prefix.
	regranted: bool,
	/// The last acknowledged grant. Initial sets within it may still be outstanding.
	acknowledged: Option<crate::Prefixes>,
	next_prefix: u64,
	/// The edits the peer has yet to answer, oldest first.
	edits: VecDeque<Editing>,
	/// The peer finished its stream: it answers nothing more.
	finished: bool,
	/// This side finished its stream: it asks for nothing more.
	silent: bool,
	/// The node each live Route ID leads to, and the Announce IDs of its claims.
	routes: HashMap<u64, (NodeName, BTreeSet<u64>)>,
	/// The live Route ID of each node: the stream carries at most one.
	named: HashMap<NodeName, u64>,
	next_route: u64,
	claims: HashMap<u64, WireClaim>,
	/// The Announce IDs of the claims at each absolute path, so a limit change visits only
	/// the claims its changed prefixes reach.
	by_path: BTreeMap<Path, BTreeSet<u64>>,
	/// The path and Identity of each live claim of a peer that exchanges no routes, which
	/// names each at most once.
	shown: HashSet<(Path, Identity)>,
	/// The peer sent its first ANNOUNCE_OK: before it, the stream answers nothing asked.
	answered: bool,
	/// The claim changes since the last floor.
	pending: Batch,
	decoder: lite::AnnounceDecoder,
	/// The session's announce cap: one slot per live route and claim.
	slots: crate::session::Slots,
	/// The session's budget for the bytes of its claims' paths.
	bytes: crate::session::Slots,
	held: Vec<crate::session::Slot>,
	served: HashMap<ServedKey, ServedClaim>,
	/// Served claims whose request queue woke since the last pass.
	ready: kio::Queue<ServedKey>,
	/// Why the last error closes the session, when the route layer said.
	cause: Option<RouteClose>,
}

/// What a grant change newly shows within a want: the readers at `held` wait for an
/// answer after it.
struct Gain {
	want: Path,
	/// The prefix of the grant that showed it.
	prefix: crate::Prefix,
	/// The deeper of the want and the prefix, relative to the root.
	held: Path,
	/// Holds the readers until dropped.
	_snapshot: crate::model::Snapshot,
}

/// The absolute prefixes a session asks a peer that grants `permit` for, to serve
/// `wants`: the wider of any two nested, and few enough to fit one ANNOUNCE_REQUEST.
fn asks(
	root: &Path,
	permit: &crate::auth::Permit,
	wants: &BTreeMap<Path, Option<crate::model::Snapshot>>,
) -> BTreeSet<Path> {
	let granted = permit.granted_regions();
	let confined = granted.is_some();
	let regions: BTreeSet<Path> = granted.unwrap_or_default().into_iter().collect();
	let mut relative: BTreeSet<Path> = BTreeSet::new();
	for want in wants.keys() {
		// Whichever of the two lies within the other: each region within the want, and the want
		// within a region above it, each found by lookup rather than a scan of the grant.
		if !regions.is_empty() {
			relative.extend(route::within_set(&regions, want).cloned());
		}
		if !confined || route::within_any(want, &regions) {
			relative.insert(want.clone());
		}
	}
	(coarsen(widest(&relative), &regions).iter())
		.filter_map(|prefix| root.join(prefix).ok())
		.collect()
}

/// The prefixes of `set` that lie inside no other.
fn widest(set: &BTreeSet<Path>) -> BTreeSet<Path> {
	set.iter()
		.filter(|prefix| !route::ancestors(prefix).any(|above| above != **prefix && set.contains(&above)))
		.cloned()
		.collect()
}

/// `set`, asked for more coarsely until it fits the Adds of one ANNOUNCE_REQUEST, which
/// the peer refuses a larger set by closing the session: the prefixes inside one of the
/// grant's `regions`, or all of them without a confined grant, give way to the longest
/// prefix they share, the largest such group first, and then a prefix alone in its
/// region gives way to the region. Either lies inside the region, so the session asks
/// for more than it wants and never for more than it is granted. Regions too many on
/// their own give way to the longest prefix any of them share, up to the root: the peer
/// answers a prefix wider than the grant region by region, so none goes unasked.
fn coarsen(mut set: BTreeSet<Path>, regions: &BTreeSet<Path>) -> BTreeSet<Path> {
	while !lite::request_fits(set.iter(), lite::Version::Lite07) {
		// Each prefix files under the widest region holding it.
		let mut groups: BTreeMap<Option<&Path>, Vec<&Path>> = BTreeMap::new();
		for prefix in &set {
			let region = route::heads(prefix).find_map(|head| regions.get(head));
			groups.entry(region).or_default().push(prefix);
		}
		let bytes = |group: &[&Path]| group.iter().map(|prefix| prefix.as_str().len()).sum::<usize>();
		let shared = (groups.values())
			.filter(|group| group.len() > 1)
			.max_by_key(|group| bytes(group))
			.map(|group| {
				(route::ancestors(group[0]).rev())
					.find(|above| group.iter().all(|prefix| route::within(prefix, above)))
					.unwrap_or_default()
			});
		let region = || {
			(groups.iter())
				.filter_map(|(region, group)| Some(((*region)?, group)))
				.filter(|(region, group)| group[0] != *region)
				.max_by_key(|(_, group)| bytes(group))
				.map(|(region, _)| region.clone())
		};
		// Nothing is left to widen within a region: the regions alone pass one request.
		let wider = shared.or_else(region).unwrap_or_else(|| deepest_shared(&set));
		set.insert(wider);
		set = widest(&set);
	}
	set
}

/// The longest prefix at least two of `set` lie within, the root at the least.
fn deepest_shared(set: &BTreeSet<Path>) -> Path {
	let mut counts: BTreeMap<Path, usize> = BTreeMap::new();
	for prefix in set {
		for above in route::ancestors(prefix).filter(|above| above != prefix) {
			*counts.entry(above).or_default() += 1;
		}
	}
	(counts.into_iter())
		.filter(|(_, count)| *count > 1)
		.map(|(above, _)| above)
		.max_by_key(|above| above.parts().count())
		.unwrap_or_default()
}

impl Routed {
	/// File the session with the origin's node. `answering` is the handle the session
	/// answers the peer from when it is on the same node: the two directions then share
	/// one key. With `routing`, the peer forwards and is trusted with the whole tree.
	pub(in crate::lite) fn new(
		subscriber: &Subscriber,
		link_cost: u64,
		permit: &crate::auth::Permit,
		answering: Option<&crate::origin::Consumer>,
		routing: Option<NodeName>,
	) -> Result<Self, Error> {
		let root = subscriber.origin.root().clone();
		let node = subscriber.origin.route_node();
		let forwards = subscriber.origin.proxy();
		let role = match routing {
			Some(peer) => relay::Role::Routing(peer),
			// Asked as the origin's readers come to want something.
			None => relay::Role::Scoped(Vec::new()),
		};
		let port = relay::Port {
			// A zero-cost link never reaches here: SETUP refuses it on lite-07.
			cost: link_cost.max(1),
			priority: subscriber.origin.priority().value(),
			// A node that never forwards marks every link, so nothing it learns on one
			// reaches another.
			upstream: !forwards
				|| subscriber.origin.link() == crate::origin::Link::Upstream
				|| answering.is_some_and(|origin| origin.upstream()),
			local: subscriber.origin.link() == crate::origin::Link::Local,
			view_local: answering.is_some_and(|origin| origin.local_view()),
			role,
		};
		let stream = (node.connect(subscriber.peer_setup.tag(), port))
			// Said here, since the peer is told only that it broke the protocol.
			.inspect_err(|err| tracing::warn!(%err, peer = ?routing, "the route layer refused the session"))
			.map_err(|err| {
				subscriber.origin.stats().route_closed(route::close(err));
				Error::ProtocolViolation
			})?
			.with_clock(subscriber.runtime.clone())
			.with_stats(Arc::new(subscriber.origin.stats().clone()));
		let allowed = subscriber.origin.allowed();
		Ok(Self {
			me: node.me(),
			stream: Arc::new(stream),
			routing: routing.is_some(),
			permit: permit.clone(),
			root,
			origin: subscriber.origin.clone(),
			scope: permit.limiting(allowed.clone()),
			allowed,
			wants: BTreeMap::new(),
			asked: BTreeMap::new(),
			unsynced: BTreeSet::new(),
			missing: BTreeSet::new(),
			covered: permit.grant().cloned(),
			gained: Vec::new(),
			regranted: false,
			acknowledged: permit.grant().cloned(),
			next_prefix: 0,
			edits: VecDeque::new(),
			finished: false,
			silent: false,
			routes: HashMap::new(),
			named: HashMap::new(),
			next_route: 0,
			claims: HashMap::new(),
			by_path: BTreeMap::new(),
			shown: HashSet::new(),
			answered: false,
			pending: Batch::default(),
			decoder: Default::default(),
			slots: subscriber.announces.clone(),
			bytes: subscriber.announce_bytes.clone(),
			held: Vec::new(),
			served: HashMap::new(),
			ready: Default::default(),
			cause: None,
		})
	}

	/// Why the error this session last returned closes it, as its stats count it: what
	/// the route layer said, or else a message the rule never builds.
	pub(in crate::lite) fn closed(&mut self) -> RouteClose {
		self.cause.take().unwrap_or(RouteClose::Malformed)
	}

	/// Why the last error closes the session, only when the route layer said.
	pub(in crate::lite) fn cause(&mut self) -> Option<RouteClose> {
		self.cause.take()
	}

	/// The session's key on the node.
	pub(in crate::lite) fn stream(&self) -> Arc<node::Stream> {
		self.stream.clone()
	}

	/// Apply one burst of demand, holding each snapshot until its initial set is in.
	pub(super) fn update(&mut self, changes: impl IntoIterator<Item = crate::discovery::Change>) {
		for change in changes {
			match change {
				crate::discovery::Change::Open(prefix, snapshot) => {
					self.wants.insert(prefix, Some(snapshot));
				}
				crate::discovery::Change::Close(prefix) => {
					self.wants.remove(&prefix);
					self.gained.retain(|gain| gain.want != prefix);
				}
			}
		}
		self.reask();
	}

	/// Ask the peer for what the session wants of it now, if that changed. A routing
	/// neighbour is always asked for the whole tree.
	fn reask(&mut self) {
		if self.routing || self.finished || self.silent {
			return;
		}
		let wanted = asks(&self.root, &self.permit, &self.wants);
		// asking includes the edit in flight. Intersect it with live, synced IDs so
		// neither a retiring parent nor its pending replacement can certify a reader.
		let asking = self.stream.asking();
		self.missing = wanted.iter().filter_map(|path| path.strip_prefix(&self.root)).collect();
		for asked in self.asked.values() {
			if asked.live && asking.contains(&asked.path) && !self.unsynced.contains(&asked.relative) {
				self.missing.remove(&asked.relative);
			}
		}
		// One edit at a time: its answer asks again for what the readers want by then, so
		// a peer slow to answer holds one edit here, however often they come and go.
		if !self.stream.answered() {
			return;
		}
		let edit = relay::Edit {
			remove: asking.difference(&wanted).cloned().collect(),
			add: wanted.difference(&asking).cloned().collect(),
		};
		let regranted = std::mem::take(&mut self.regranted);
		if edit.remove.is_empty() && edit.add.is_empty() && !regranted {
			return;
		}
		// Refused only for a set with one prefix inside another, which `asks` never builds.
		let _ = self.stream.ask(edit);
	}

	/// Release each snapshot once every request covering its authorized regions has synced.
	/// The caller serves what the node queued first.
	pub(in crate::lite) fn release(&mut self) {
		let done = self.finished || self.silent;
		if !done && self.routing && !self.stream.answered() {
			return;
		}
		// Coarsening can put the request above the want. A grant can split it
		// across several requests below. Look up both without visiting siblings.
		let missing = if self.routing { &self.unsynced } else { &self.missing };
		let widening: BTreeSet<Path> = match self.acknowledged.as_ref() == self.permit.grant() {
			true => BTreeSet::new(),
			false => (self.permit.beyond(self.acknowledged.as_ref()).into_iter())
				.map(|(_, region)| region)
				.filter(|region| self.root.join(region).is_ok())
				.collect(),
		};
		let answered = |prefix: &Path| {
			done || (!overlapping(&widening, prefix)
				&& !route::within_any(prefix, missing)
				&& route::within_set(missing, prefix).next().is_none())
		};
		for (want, snapshot) in &mut self.wants {
			if snapshot.is_some() && answered(want) {
				*snapshot = None;
			}
		}
		let (released, held): (Vec<Gain>, Vec<Gain>) = std::mem::take(&mut self.gained)
			.into_iter()
			.partition(|gain| answered(&gain.held));
		self.gained = held;
		// The peer's answers now cover each released prefix, and once nothing is held, the
		// whole grant.
		if self.gained.is_empty() {
			if self.covered.as_ref() != self.permit.grant() {
				self.covered = self.permit.grant().cloned();
			}
		} else if let Some(covered) = self.covered.as_mut() {
			for gain in released {
				if !self.gained.iter().any(|held| held.prefix == gain.prefix) {
					covered.insert(gain.prefix);
				}
			}
		}
	}

	/// The peer finished its stream: it is leaving, and answers nothing more.
	pub(in crate::lite) fn finish(&mut self) {
		self.finished = true;
		self.orphan();
		self.stream.finished();
	}

	/// Leave what the session served in the origin, serving nothing, until another
	/// session serves it or the node's reader lets it go.
	fn orphan(&mut self) {
		// Taken rather than drained, so the table's room goes with it.
		for ((origin, path, identity), mut served) in std::mem::take(&mut self.served) {
			// No longer any showing's closest way, so it never holds back a live one.
			let lane = crate::origin::Lane {
				primary: false,
				..served.route.route.lane.clone()
			};
			let unavailable = served.route.route.clone().with_available(false).with_lane(lane);
			served.route.update(unavailable);
			served.route.dynamic.disown();
			let left = Left(served.route.dynamic.clone());
			self.stream.orphan(origin, &(path, identity), Box::new(left));
		}
	}

	/// Give back what a burst of routes and claims grew the session's tables to, which
	/// would otherwise hold their peak for as long as the session lives.
	fn trim(&mut self) {
		shrink(&mut self.routes);
		shrink(&mut self.named);
		shrink(&mut self.claims);
		shrink(&mut self.shown);
		shrink(&mut self.held);
		shrink(&mut self.pending.live);
		shrink(&mut self.served);
	}

	/// This side finished its stream: the prefixes asked of the peer stay as they are.
	pub(in crate::lite) fn silence(&mut self) {
		self.silent = true;
	}

	/// The node asks the peer for other prefixes: the ANNOUNCE_REQUESTs of the edit.
	pub(in crate::lite) fn ask(&mut self, edit: relay::Edit) -> Vec<lite::AnnounceBroadcast> {
		if self.finished || self.silent {
			return Vec::new();
		}
		let mut editing = Editing {
			grant: self.permit.grant().cloned(),
			remove: Vec::new(),
			add: Vec::new(),
		};
		for path in &edit.remove {
			// The latest one asked: an earlier one of the same path was removed since.
			let id = self.asked.iter().rev().find(|(_, asked)| asked.path == *path);
			if let Some((id, _)) = id {
				editing.remove.push(*id);
			}
		}
		let mut add = Vec::new();
		for path in edit.add {
			// Asked for within the root, so named beneath it.
			let Some(relative) = path.strip_prefix(&self.root) else {
				continue;
			};
			let id = self.next_prefix;
			self.next_prefix += 1;
			let asked = Asked {
				path,
				relative: relative.clone(),
				live: false,
			};
			self.asked.insert(id, asked);
			editing.add.push(id);
			// Hidden claims too: the session mirrors the peer into the origin, and each
			// local reader opts in on its own.
			add.push((relative, true));
		}
		let requests = lite::request_parts(editing.remove.clone(), add, lite::Version::Lite07);
		self.edits.push_back(editing);
		requests
	}

	/// ANNOUNCE_OK: the oldest edit takes effect on the peer's stream. Both ends drop
	/// every claim within a prefix it removed, and every route when it leaves a routing
	/// neighbour asked for nothing.
	fn ok(&mut self) -> Result<(), Error> {
		let editing = self.edits.pop_front().ok_or(Error::ProtocolViolation)?;
		self.answered = true;
		let mut removed = Vec::new();
		for id in &editing.remove {
			if let Some(asked) = self.asked.remove(id) {
				self.unsynced.remove(&asked.relative);
				removed.push(asked.relative);
			}
		}
		// Whether a prefix in effect before the edit survives it: the peer's claims within
		// one stay.
		let survives = self.asked.values().any(|asked| asked.live);
		for id in &editing.add {
			if let Some(asked) = self.asked.get_mut(id) {
				asked.live = true;
				self.unsynced.insert(asked.relative.clone());
			}
		}
		if !removed.is_empty() {
			// A claim whose path this node could not resolve lies in a prefix it cannot
			// name. The peer may still hold it, and ends it by its id, so it goes only when
			// no earlier prefix is left for it to lie in.
			let within = |claim: &WireClaim| match &claim.relative {
				Some(path) => removed.iter().any(|prefix| route::within(path, prefix)),
				None => !survives,
			};
			let gone: Vec<u64> = (self.claims.iter())
				.filter(|(_, claim)| within(claim))
				.map(|(id, _)| *id)
				.collect();
			for id in gone {
				self.retire(id)?;
			}
			if self.routing {
				self.held.truncate(self.held.len().saturating_sub(self.routes.len()));
				self.routes.clear();
				self.named.clear();
			}
		}
		self.stream
			.recv(Msg::Edited)
			.map_err(|err| refused(err, &mut self.cause))?;
		self.acknowledged = editing.grant;
		self.reask();
		Ok(())
	}

	/// Apply one message the peer sent on its stream as a publisher.
	pub(in crate::lite) fn receive(&mut self, announce: lite::AnnounceBroadcast) -> Result<(), Error> {
		use lite::AnnounceBroadcast as Wire;
		// Only its floor closes a batch of claim messages.
		let claim = matches!(
			announce,
			Wire::Start { .. } | Wire::Change { .. } | Wire::End { .. } | Wire::Floor { .. }
		);
		if !claim && !self.pending.is_empty() {
			return Err(Error::ProtocolViolation);
		}
		// Only two nodes that both declared a Node ID exchange routes.
		let route = matches!(
			announce,
			Wire::Route { .. } | Wire::RouteEnd { .. } | Wire::Dead { .. } | Wire::Drain { .. } | Wire::Floor { .. }
		);
		if route && !self.routing {
			self.cause = Some(RouteClose::Role);
			return Err(Error::ProtocolViolation);
		}
		match announce {
			Wire::Ok => self.ok()?,
			Wire::Synced { prefix } => {
				let asked = self.asked.get(&prefix).filter(|asked| asked.live).ok_or(Error::ProtocolViolation)?;
				if !self.unsynced.remove(&asked.relative) {
					return Err(Error::ProtocolViolation);
				}
				if !self.edits.iter().any(|edit| edit.remove.contains(&prefix)) {
					self.missing.remove(&asked.relative);
				}
				self.stream
					.recv(Msg::Synced(asked.path.clone()))
					.map_err(|err| refused(err, &mut self.cause))?;
			}
			Wire::Route { offer } => {
				let origin = offer.path.first().ok_or(Error::ProtocolViolation)?.node;
				if !self.named.contains_key(&origin) {
					self.held.push(
						self.slots
							.acquire()
							.inspect_err(|_| self.cause = Some(RouteClose::Other))?,
					);
					let id = self.next_route;
					self.next_route += 1;
					self.named.insert(origin, id);
					self.routes.insert(id, (origin, BTreeSet::new()));
				}
				let offer = Some(offer);
				self.stream
					.recv(Msg::Route { origin, offer })
					.map_err(|err| refused(err, &mut self.cause))?;
			}
			Wire::RouteEnd { id } => {
				let (origin, claims) = self.routes.remove(&id).ok_or(Error::ProtocolViolation)?;
				self.named.remove(&origin);
				self.held.pop();
				// The route's end retires every claim under it.
				for claim in claims {
					self.retire(claim)?;
				}
				let offer = None;
				self.stream
					.recv(Msg::Route { origin, offer })
					.map_err(|err| refused(err, &mut self.cause))?;
			}
			Wire::Dead { hop, far } => {
				self.origin.stats().withdrawal(Withdrawal::Dead, true);
				self.stream
					.recv(Msg::Dead { hop, far })
					.map_err(|err| refused(err, &mut self.cause))?
			}
			Wire::Drain { node } => {
				self.origin.stats().withdrawal(Withdrawal::Drain, true);
				self.stream
					.recv(Msg::Drain { node })
					.map_err(|err| refused(err, &mut self.cause))?
			}
			Wire::Floor { id, revision } => self.floor(id, revision)?,
			Wire::Start {
				suffix,
				identity,
				claim,
			} => {
				if !self.answered {
					return Err(refused(route::Error::Unasked, &mut self.cause));
				}
				let relative = self.decoder.start(Some(suffix))?;
				let id = self.decoder.last();
				// Kept per path the wire names, so a claim this node cannot file still counts.
				if !self.routing
					&& let Some(relative) = &relative
					&& !self.shown.insert((relative.clone(), identity.clone()))
				{
					return Err(Error::ProtocolViolation);
				}
				let path = relative.as_ref().and_then(|relative| self.root.join(relative).ok());
				// Fields valid alone can still resolve to a path this node cannot hold. The
				// claim keeps its id, and reaches no reader here.
				if path.is_none() {
					self.origin.stats().refuse_route(RouteRefusal::Path);
				}
				self.above(relative.as_ref(), &claim)?;
				self.held.push(
					self.slots
						.acquire()
						.inspect_err(|_| self.cause = Some(RouteClose::Other))?,
				);
				// A few bytes naming a base can resolve to a long path, so what it holds is
				// charged by the path, not by the message.
				let bytes = (self.bytes)
					.take(relative.as_ref().map_or(0, |relative| relative.len()))
					.inspect_err(|_| self.cause = Some(RouteClose::Other))?;
				let wire = WireClaim {
					path,
					relative,
					identity,
					claim,
					origin: None,
					filed: Vec::new(),
					_bytes: bytes,
				};
				if let Some(path) = &wire.path {
					self.by_path.entry(path.clone()).or_default().insert(id);
				}
				self.claims.insert(id, wire);
				self.changed(id, true)?;
			}
			Wire::Change { id, claim } => {
				let wire = self.claims.get(&id).ok_or(Error::ProtocolViolation)?;
				self.above(wire.relative.as_ref(), &claim)?;
				self.claims.get_mut(&id).expect("checked above").claim = claim;
				self.changed(id, false)?;
			}
			Wire::End { id, lost } => {
				let wire = self.retire(id)?;
				let change = match lost {
					true => Change::Lost,
					false => Change::Ended,
				};
				let broadcast = wire.path.map(|path| (path, wire.identity.clone()));
				if self.routing {
					if let Some((_, claims)) = wire
						.origin
						.and_then(|origin| self.routes.get_mut(self.named.get(&origin)?))
					{
						claims.remove(&id);
					}
					// Every forwarding node holds every path another does.
					let broadcast = broadcast.ok_or(Error::ProtocolViolation)?;
					self.pending.end(id, broadcast, change, wire.origin.is_some());
				} else if !wire.filed.is_empty() {
					let changes = (wire.filed.into_iter())
						.map(|path| ((path, wire.identity.clone()), change.clone()))
						.collect();
					self.stream
						.recv(Msg::Announce { changes })
						.map_err(|err| refused(err, &mut self.cause))?;
				}
			}
			// The peer's own requests go to the half answering them, and lite-07 has its
			// own form of a claim.
			Wire::Request { .. }
			| Wire::Active { .. }
			| Wire::Ended { .. }
			| Wire::EndedId { .. }
			| Wire::Update { .. }
			// Decoding refuses an unknown lite-07 type; only lite-06 skips one.
			| Wire::Skipped => {
				return Err(Error::ProtocolViolation);
			}
		}
		self.trim();
		Ok(())
	}

	/// Let go of the claim with Announce ID `id`.
	fn forget(&mut self, id: u64) -> Option<WireClaim> {
		let wire = self.claims.remove(&id)?;
		if let Some(path) = &wire.path
			&& let Some(ids) = self.by_path.get_mut(path)
		{
			ids.remove(&id);
			if ids.is_empty() {
				self.by_path.remove(path);
			}
		}
		Some(wire)
	}

	/// A claim is no more than the segments of the path the peer names broader than the
	/// path it is shown at.
	fn above(&self, relative: Option<&Path>, claim: &Claim) -> Result<(), Error> {
		match relative.is_none_or(|path| claim.item.above <= path.parts().count() as u64) {
			true => Ok(()),
			false => Err(Error::ProtocolViolation),
		}
	}

	/// Retire the live claim with Announce ID `id`, giving back its slot.
	fn retire(&mut self, id: u64) -> Result<WireClaim, Error> {
		self.decoder.end(id)?;
		let wire = self.forget(id).ok_or(Error::ProtocolViolation)?;
		self.held.pop();
		if let Some(relative) = &wire.relative {
			self.shown.remove(&(relative.clone(), wire.identity.clone()));
		}
		Ok(wire)
	}

	/// The claim with Announce ID `id` started, when `fresh`, or changed: a routing
	/// neighbour's waits for its floor, and any other goes to the node at once.
	fn changed(&mut self, id: u64, fresh: bool) -> Result<(), Error> {
		let wire = self.claims.get_mut(&id).expect("a live claim");
		let broadcast = wire.path.clone().map(|path| (path, wire.identity.clone()));
		let change = Change::Live(wire.claim.clone());
		if self.routing {
			// Every forwarding node holds every path another does.
			let broadcast = broadcast.ok_or(Error::ProtocolViolation)?;
			self.pending.live(id, broadcast, change);
			return Ok(());
		}
		// A claim at no path this node can hold reaches no reader here.
		let Some((path, identity)) = broadcast else {
			return Ok(());
		};
		let filing = filing(&self.origin, &self.root, &self.scope, &path);
		// Counted once per claim: as it starts, or as a change takes it out of scope.
		if filing.is_empty() && (fresh || !wire.filed.is_empty()) {
			self.origin.stats().refuse_route(RouteRefusal::Scope);
		}
		let changes = refile(wire, &identity, filing, true);
		match changes.is_empty() {
			true => Ok(()),
			false => self
				.stream
				.recv(Msg::Announce { changes })
				.map_err(|err| refused(err, &mut self.cause)),
		}
	}

	/// ANNOUNCE_FLOOR: the claim changes since the last one are those of the node the
	/// route with Route ID `id` leads to, complete as of its `revision`.
	fn floor(&mut self, id: u64, revision: route::Rev) -> Result<(), Error> {
		let (origin, claims) = self.routes.get_mut(&id).ok_or(Error::ProtocolViolation)?;
		let origin = *origin;
		let mut changes = Vec::new();
		for pending in self.pending.take() {
			let broadcast = pending.broadcast;
			if let Some(wire) = self.claims.get_mut(&pending.id) {
				// A claim stays under the route it started under.
				if wire.origin.is_some_and(|was| was != origin) {
					return Err(Error::ProtocolViolation);
				}
				wire.origin = Some(origin);
				claims.insert(pending.id);
			}
			changes.push((broadcast, pending.change));
		}
		let floor = revision;
		self.stream
			.recv(Msg::Claims { origin, changes, floor })
			.map_err(|err| refused(err, &mut self.cause))
	}

	/// Tell the node's other sessions what the messages received changed.
	#[cfg(test)]
	pub(in crate::lite) fn flush(&self) {
		self.stream.flush();
	}

	/// The peer sent a GOAWAY: what it gave ranks below everything else. Idempotent.
	pub(in crate::lite) fn goaway(&mut self) {
		self.stream.goaway();
	}

	/// The peer went unheard for twice its PING interval, or was heard again: what
	/// it gave ranks below everything else while it is stale.
	pub(in crate::lite) fn stale(&mut self, stale: bool) {
		self.stream.stale(stale);
	}

	/// The session's permit changed. A routing neighbour's must stay whole. For any
	/// other, a new limit changes which of the peer's claims the node holds, and what
	/// the peer granted changes the prefixes asked of it.
	pub(in crate::lite) fn limit(&mut self, permit: &crate::auth::Permit) -> Result<(), Error> {
		if self.routing {
			return match whole(permit) {
				true => Ok(()),
				false => Err(Error::Stream(crate::StreamError::Unauthorized)),
			};
		}
		let same = permit.same_limit(&self.permit);
		// What is asked of the peer follows only the grant's regions that overlap a want.
		let mut reask = false;
		// What a grant change newly shows within a prefix asked may already be in the
		// peer's answer, unheard here: the next edit goes, since its answer follows the
		// change, and the readers there and any reader arriving before that answer wait
		// for it. Elsewhere, and on a narrowing, nothing new can arrive, and a reader stays
		// synced.
		if !permit.same_grant(&self.permit) {
			let all = crate::Prefixes::all();
			let before = self.permit.grant().unwrap_or(&all);
			for prefix in crate::auth::differing(before, permit.grant().unwrap_or(&all)) {
				if let Ok(region) = Path::new(prefix.as_str()) {
					reask |= reaching(&self.wants, &region).next().is_some();
				}
			}
			// The peer's answers cover only what the new grant still shows of what they did.
			if let Some(granted) = permit.grant() {
				let narrow = |previous: &mut Option<crate::Prefixes>| {
					*previous = Some(match previous {
						Some(before) => before.intersect(granted),
						None => granted.clone(),
					});
				};
				narrow(&mut self.covered);
				narrow(&mut self.acknowledged);
				for edit in &mut self.edits {
					narrow(&mut edit.grant);
				}
			}
			let asking = self.stream.asking();
			let mut before: HashMap<(Path, crate::Prefix), Gain> = (std::mem::take(&mut self.gained).into_iter())
				.map(|gain| ((gain.want.clone(), gain.prefix.clone()), gain))
				.collect();
			for (granted, region) in permit.beyond(self.covered.as_ref()) {
				// Too deep to lie beneath the root, it shows nothing here.
				let Ok(absolute) = self.root.join(&region) else {
					continue;
				};
				if overlapping(&asking, &absolute) {
					self.regranted = true;
					reask = true;
				}
				for (want, _) in reaching(&self.wants, &region) {
					self.regranted = true;
					reask = true;
					// Held already: keep its snapshot, so its readers wait on unbroken.
					if let Some(kept) = before.remove(&(want.clone(), granted.clone())) {
						self.gained.push(kept);
						continue;
					}
					let held = match region.has_prefix(want) {
						true => region.clone(),
						false => want.clone(),
					};
					self.gained.push(Gain {
						want: want.clone(),
						prefix: granted.clone(),
						_snapshot: self.origin.snapshot(held.clone()),
						held,
					});
				}
			}
			// What the grant no longer shows beyond what is covered can bring nothing more.
			drop(before);
		}
		self.permit = permit.clone();
		if reask {
			self.reask();
		}
		if same {
			return Ok(());
		}
		let scope = self.permit.limiting(self.allowed.clone());
		let before = std::mem::replace(&mut self.scope, scope);
		let moved = moved(&self.by_path, &self.root, &before, &self.scope);
		let mut changes = Vec::new();
		for id in moved {
			let wire = self.claims.get_mut(&id).expect("indexed claims are held");
			let path = wire.path.clone().expect("indexed claims have a path");
			let filing = filing(&self.origin, &self.root, &self.scope, &path);
			let identity = wire.identity.clone();
			changes.extend(refile(wire, &identity, filing, false));
		}
		for change in changes {
			let changes = vec![change];
			self.stream
				.recv(Msg::Announce { changes })
				.map_err(|err| refused(err, &mut self.cause))?;
		}
		self.stream.flush();
		Ok(())
	}

	/// Act on a change to what the node serves through this session.
	pub(in crate::lite) fn output(&mut self, subscriber: &Subscriber, output: node::Output) {
		match output {
			node::Output::Serve {
				origin,
				path,
				identity,
				served,
				..
			} => {
				let key = (origin, path, identity);
				let served = self.serve(subscriber, &key, served);
				// Dropped, a claim this session may no longer carry goes offline rather
				// than ending: its publisher never withdrew it.
				if served.is_err() {
					self.served.remove(&key);
				}
				let (origin, path, identity) = key;
				let refused = self.stream.serving(origin, &(path, identity), served.is_ok());
				// Counted as the claim's slot turns refused, not on each update behind it.
				if refused && let Err(Some(kind)) = served {
					self.origin.stats().refuse_route(kind);
				}
			}
			node::Output::Unserve {
				origin,
				path,
				identity,
				gone,
				..
			} => {
				if let Some(served) = self.served.remove(&(origin, path, identity)) {
					release(served.route.dynamic, gone);
				}
			}
			_ => {}
		}
		self.trim();
	}

	/// Serve a claim through this session, or update how it is served. Fails when the
	/// session may not carry it, with the reason its stats count the refusal under.
	///
	/// The root and limit checks count nothing: a claim the peer sent outside them was
	/// refused as it arrived, and the node may hand this session another session's claim.
	fn serve(
		&mut self,
		subscriber: &Subscriber,
		key: &ServedKey,
		served: node::Served,
	) -> Result<(), Option<RouteRefusal>> {
		let (origin, claim, identity) = key;
		let Some(path) = claim.strip_prefix(&self.root) else {
			// Outside the session's root, so nothing a request could name here.
			return Err(None);
		};
		// The node may hand over a claim another session of the same peer carries, which
		// is served here only if this session may carry it too.
		if !self.permit.within_limit(path.as_str()) {
			return Err(None);
		}
		// The chain a claim travels to a lite-06 peer: the relays it entered or left a
		// routing domain by, then the node claiming it, so a relay it reaches back through
		// recognizes it. A chain already naming this node looped back across lite-06, and
		// the hop limit bounds the whole path across both versions.
		// A forwarding node that announced the claim already ends the chain.
		let claimant = (*origin != self.me && !served.chain.contains(&origin.relay)).then_some(origin.relay);
		let relays = (served.chain.iter().copied())
			.chain(claimant)
			.filter(|relay| *relay != self.me.relay);
		let mut hops = crate::Hops::new();
		for relay in relays {
			let pushed = route::hop(relay).is_some_and(|hop| hops.push(hop).is_ok());
			if !pushed {
				return Err(Some(RouteRefusal::Looped));
			}
		}
		if subscriber.names_self(&hops) || hops.len() > self.origin.max_hops().get() {
			tracing::debug!(route = %subscriber.log_path(&path), node = ?origin, "dropping looped claim");
			return Err(Some(RouteRefusal::Looped));
		}
		let lane = crate::origin::Lane {
			primary: served.primary,
			exported: served.exported,
			priority: Some(served.priority),
			// A receiver refuses a claim above its path by more than the path's segments.
			above: u8::try_from(served.attr.above).unwrap_or(u8::MAX),
			lifecycle: served.lifecycle,
		};
		// A claim no route reaches is unavailable: it stays shown, and serves nothing.
		let route = crate::origin::RouteInfo::new()
			.with_identity(identity.clone(), served.attr.epoch)
			.with_hops(hops)
			.with_cost(served.cost)
			.with_via(subscriber.via(None))
			.with_peer_node(subscriber.peer_node)
			.with_node(Some(*origin))
			.with_lane(lane)
			.with_draining(served.draining)
			.with_available(served.available)
			.with_marked(served.marked);
		if let Some(entry) = self.served.get_mut(key)
			&& entry.route.route.epoch == route.epoch
		{
			entry.named = served.named;
			entry.route.update(route);
			return Ok(());
		}
		// A new epoch replaces the old route, attached before it goes.
		tracing::debug!(route = %subscriber.log_path(&path), node = ?origin, "announce");
		match subscriber.origin.forward(&path, route.clone()) {
			Ok(dynamic) => {
				let wake = crate::util::QueueWake::new(key.clone(), self.ready.clone());
				let entry = AnnouncedRoute::new(route, dynamic, wake);
				entry.waker.wake_by_ref();
				let served = ServedClaim {
					named: served.named,
					route: entry,
				};
				self.served.insert(key.clone(), served);
				Ok(())
			}
			// Outside our origin's scope.
			Err(_) => Err(Some(RouteRefusal::Scope)),
		}
	}

	/// Serve requests on every claim whose queue woke.
	pub(in crate::lite) fn poll(&mut self, subscriber: &Subscriber, waiter: &kio::Waiter) {
		while let Poll::Ready(Ok(key)) = self.ready.poll_pop(waiter) {
			let Some(entry) = self.served.get_mut(&key) else {
				continue;
			};
			super::mint_sources(subscriber, &mut entry.route, entry.named);
		}
	}
}

impl Drop for Routed {
	fn drop(&mut self) {
		// The session closed.
		self.orphan();
	}
}

/// The node refuses what no node following the rule sends, closing the session for the
/// `cause` it notes.
fn refused(err: route::Error, cause: &mut Option<RouteClose>) -> Error {
	*cause = Some(route::close(err));
	Error::ProtocolViolation
}

/// Where the node files the peer's claim at the absolute `path`, as the origin files a
/// producer's claim: there when `scope`, the permit's limit within the origin's, covers it, and
/// otherwise at each of their prefixes beneath it, so a route through the session serves
/// the whole subtree it is filed at. None when the origin would refuse it (an excluded
/// subtree or a mount) or the session may carry nothing beneath it.
fn filing(origin: &crate::origin::Producer, root: &Path, scope: &crate::Prefixes, path: &Path) -> Vec<Path> {
	let Some(relative) = path.strip_prefix(root) else {
		return Vec::new();
	};
	if !origin.publishable(path) {
		return Vec::new();
	}
	let publishable = |prefix: &Path| root.join(prefix).is_ok_and(|prefix| origin.publishable(&prefix));
	(crate::origin::filed(scope, &relative, publishable).into_iter())
		.filter_map(|(prefix, _)| root.join(&prefix).ok())
		.collect()
}

/// File `wire`, a claim of `identity`, at `filing` instead of where it is: what the node
/// should hear, each place it holds live, as many segments above it as it lies beneath the
/// claim's path, then each it leaves lost. With `changed`, the claim itself changed, so
/// every place it stays is told again.
fn refile(
	wire: &mut WireClaim,
	identity: &Identity,
	filing: Vec<Path>,
	changed: bool,
) -> Vec<(node::Broadcast, Change)> {
	let depth = wire.path.as_ref().map_or(0, |path| path.parts().count());
	let mut changes = Vec::new();
	for path in &filing {
		if !changed && wire.filed.contains(path) {
			continue;
		}
		let mut claim = wire.claim.clone();
		claim.item.above = claim.item.above.saturating_add((path.parts().count() - depth) as u64);
		changes.push(((path.clone(), identity.clone()), Change::Live(claim)));
	}
	for path in &wire.filed {
		if !filing.contains(path) {
			changes.push(((path.clone(), identity.clone()), Change::Lost));
		}
	}
	wire.filed = filing;
	changes
}

/// The entries of `map` at or beneath `region`, and at each path above it: those a change at
/// `region` reaches, found without visiting the rest.
fn reaching<'a, V>(map: &'a BTreeMap<Path, V>, region: &'a Path) -> impl Iterator<Item = (&'a Path, &'a V)> {
	let above = route::heads(region).filter_map(|head| map.get_key_value(head));
	above.chain(route::below(map, region))
}

/// Whether some path of `set` lies at, above, or beneath `region`.
fn overlapping(set: &BTreeSet<Path>, region: &Path) -> bool {
	!set.is_empty() && (route::within_any(region, set) || route::within_set(set, region).next().is_some())
}

/// The Announce IDs of the claims in `by_path` whose filing a scope change from `before` to
/// `after` (each relative to `root`) can move (see [`filing`]): those its covering changed for,
/// and those above a member either holds that the other lacks.
///
/// Costs work in the members that differ, the members of the other scope beneath them, and the
/// claims it returns, never in the claims both scopes cover alike: a claim beneath a member one
/// scope lost stays where it is when the other covers it too, so the walk beneath each member
/// skips the subtrees the other scope's members beneath it cover.
fn moved(
	by_path: &BTreeMap<Path, BTreeSet<u64>>,
	root: &Path,
	before: &crate::Prefixes,
	after: &crate::Prefixes,
) -> BTreeSet<u64> {
	let mut moved = BTreeSet::new();
	let absolute = |prefix: &crate::Prefix| Path::new(prefix.as_str()).ok().and_then(|path| root.join(&path).ok());
	for prefix in crate::auth::differing(before, after) {
		// A prefix too long for a path holds no claim, and files none.
		let Some(region) = absolute(prefix) else {
			continue;
		};
		// Above it, a claim files at the members beneath it, which changed.
		for head in route::heads(&region).filter(|head| *head != region.as_str()) {
			moved.extend(by_path.get(head).into_iter().flatten());
		}
		// At and beneath it, a claim moves only where the other scope covers it otherwise: not
		// where a member of the other at or above it covers it as this one did, nor within a
		// member of the other beneath it.
		let other = match before.iter().any(|member| member == prefix) {
			true => after,
			false => before,
		};
		if other.matches(prefix.as_str()) {
			continue;
		}
		let skips: BTreeSet<Path> = beneath(other, prefix).filter_map(absolute).collect();
		moved.extend(by_path.get(&region).into_iter().flatten());
		let end = (!region.is_empty()).then(|| format!("{region}0"));
		let end = end.as_deref().map_or(Bound::Unbounded, Bound::Excluded);
		let mut from = match region.is_empty() {
			true => Bound::Excluded(String::new()),
			false => Bound::Included(format!("{region}/")),
		};
		while let Some((path, ids)) = by_path.range::<str, _>((from.as_ref().map(String::as_str), end)).next() {
			// Past a skipped member's own path lie its siblings, then its subtree.
			from = match route::heads(path).find(|head| skips.contains(*head)) {
				Some(skip) if skip != path.as_str() => Bound::Included(format!("{skip}0")),
				Some(_) => Bound::Excluded(path.to_string()),
				None => {
					moved.extend(ids);
					Bound::Excluded(path.to_string())
				}
			};
		}
	}
	moved
}

/// The members of `prefixes` strictly beneath `prefix`, which sort right after it.
fn beneath<'a>(prefixes: &'a crate::Prefixes, prefix: &'a crate::Prefix) -> impl Iterator<Item = &'a crate::Prefix> {
	let members = prefixes.iter().as_slice();
	let at = members.partition_point(|member| member <= prefix);
	members[at..].iter().take_while(move |member| {
		let mut parts = kixel_net::path::parts(member.as_str());
		kixel_net::path::parts(prefix.as_str()).all(|part| parts.next() == Some(part))
	})
}

/// Whether `permit` trusts the peer with the whole tree: neither grant confines it,
/// whether by setting no prefixes or by the empty one, which covers everything.
pub(in crate::lite) fn whole(permit: &crate::auth::Permit) -> bool {
	permit.matches("")
}

#[cfg(test)]
mod tests;

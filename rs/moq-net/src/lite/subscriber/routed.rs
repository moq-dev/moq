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
	cmp::Reverse,
	collections::{BTreeMap, BTreeSet, HashMap, VecDeque},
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

/// The prefixes the origin wants, each holding its readers unsynced until answered. Boxed, as in
/// [`Routed::asked`]: a map's leaf reserves room for 11 entries, and most sessions hold one.
type Wants = BTreeMap<Path, Option<Box<crate::model::Snapshot>>>;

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
	/// This answer certifies only gains already observed when sent.
	epoch: u64,
	remove: Vec<u64>,
	add: Vec<u64>,
}

/// What triggered a new filing of a scoped claim.
enum Refile<'a> {
	Start,
	Change(&'a Claim),
	/// A permit change. Without `grow`, a claim that would take more slots or bytes than it
	/// holds gives back what it no longer needs and stays filed where it was.
	Permit {
		grow: bool,
	},
}

/// One live route the peer sent, by its Route ID.
struct LiveRoute {
	/// The node it leads to.
	origin: NodeName,
	/// The Announce IDs of that node's claims.
	claims: BTreeSet<u64>,
	/// Its slot of the session's announce cap.
	_slot: crate::session::Slot,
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
	/// The absolute paths the node holds it at (see [`filing`]), sorted: none when the session
	/// may carry nothing beneath it. Another of the peer's claims of the same identity may be
	/// filed at one of them too; the node holds whichever ranks first (see
	/// [`Routed::reconcile`]).
	filed: Vec<Path>,
	/// Its slots of the session's announce cap: one for each place in `filed`, or one while it
	/// is filed nowhere.
	slots: crate::session::Slot,
	/// The bytes of the path of each of those places, relative to the session, charged to the
	/// session's budget: those of `relative` while it is filed nowhere.
	bytes: crate::session::Slot,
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
	permit: crate::auth::View,
	regions: BTreeSet<Path>,
	root: Path,
	/// The session's half this feeds, whose origin handle's exclusions and mounts also gate the
	/// claims.
	subscriber: Subscriber,
	/// What the origin's handle allows, relative to the root.
	allowed: crate::auth::Members,
	/// What the origin's handle and the permit's limit both allow, relative to the root: where
	/// the node may hold the peer's claims.
	scope: crate::auth::Members,
	/// The prefixes the origin wants of the peer, relative to the root, each holding the
	/// origin's readers unsynced until the peer's initial set for it is in.
	wants: Wants,
	/// The prefixes asked of the peer.
	asked: BTreeMap<u64, Box<Asked>>,
	/// The latest Prefix ID sent for each absolute path, excluding retiring IDs.
	ids: BTreeMap<Path, u64>,
	/// Absolute paths whose desired membership differs from `asking`. Edits cancel
	/// here while the peer is still answering the last one.
	changed: BTreeSet<Path>,
	/// Size of the exact, relative request before any coarsening.
	size: lite::RequestSize,
	/// What the session's key asks the peer for, absolute, the edit in flight included: the
	/// node's set as [`Self::send_edit`] last edited it, the only one that does, so a grant change
	/// reads it without the node's lock or a copy.
	asking: BTreeSet<Path>,
	/// Live requests still missing SYNCED, relative to the session like the wants.
	unsynced: BTreeSet<Path>,
	/// Current authorized requests without a surviving, synced answer, including unsent ones.
	missing: BTreeSet<Path>,
	/// An OK certifies gains through its send epoch. A narrowing inherits the
	/// unanswered parent's epoch, but a revoke and re-add must wait for a fresh OK.
	epoch: u64,
	widening: BTreeMap<Path, u64>,
	/// Initial snapshots may still be outstanding after the OK.
	gained: BTreeMap<Path, Vec<Gain>>,
	/// The grant showed more since the last edit: the next is sent even when it changes
	/// nothing, since its ANNOUNCE_OK follows what the change shows under a wider prefix.
	regranted: bool,
	next_prefix: u64,
	/// The edits the peer has yet to answer, oldest first.
	edits: VecDeque<Editing>,
	/// The peer finished its stream: it answers nothing more.
	finished: bool,
	/// This side finished its stream: it asks for nothing more.
	silent: bool,
	routes: HashMap<u64, LiveRoute>,
	/// The live Route ID of each node: the stream carries at most one.
	named: HashMap<NodeName, u64>,
	next_route: u64,
	claims: HashMap<u64, WireClaim>,
	/// Index by wire path so even a claim too long to join to the root retires with its prefix.
	by_relative: BTreeMap<Path, BTreeSet<u64>>,
	/// Claims whose wire path itself could not be resolved.
	unresolved: BTreeSet<u64>,
	/// The Announce ID of each live claim of a peer that exchanges no routes, by its Identity
	/// and then its wire path, which the peer names each at most once: the claims of one
	/// identity that may be filed at a path are those shown at or above it.
	shown: HashMap<Identity, BTreeMap<Path, u64>>,
	/// The peer sent its first ANNOUNCE_OK: before it, the stream answers nothing asked.
	answered: bool,
	/// The claim changes since the last floor.
	pending: Batch,
	decoder: lite::AnnounceDecoder,
	/// The session's announce cap: one slot per live route, and per place each claim is filed at.
	slots: crate::session::Slots,
	/// The session's budget for the bytes of its claims' paths.
	bytes: crate::session::Slots,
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
	/// The deeper of the want and the prefix, relative to the root.
	held: Path,
	/// Holds the readers until dropped.
	_snapshot: crate::model::Snapshot,
}

/// The exact requests before coarsening, relative to the session root.
fn asks(regions: &BTreeSet<Path>, wants: &Wants) -> BTreeSet<Path> {
	let mut relative: BTreeSet<Path> = BTreeSet::new();
	for want in wants.keys() {
		// Whichever of the two lies within the other: each region within the want, and the want
		// within a region above it, each found by lookup rather than a scan of the grant.
		relative.extend(route::within_set(regions, want).cloned());
		if route::within_any(want, regions) {
			relative.insert(want.clone());
		}
	}
	widest(&relative)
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
		permit: impl Into<crate::auth::View>,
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
		let allowed = crate::auth::Members::from(subscriber.origin.allowed());
		let permit = permit.into();
		Ok(Self {
			me: node.me(),
			stream: Arc::new(stream),
			routing: routing.is_some(),
			regions: permit.granted.paths().collect(),
			root,
			subscriber: subscriber.clone(),
			scope: allowed.intersect(&permit.limit),
			allowed,
			permit,
			wants: BTreeMap::new(),
			asked: BTreeMap::new(),
			ids: BTreeMap::new(),
			changed: BTreeSet::new(),
			size: lite::RequestSize::new(lite::Version::Lite07),
			asking: BTreeSet::new(),
			unsynced: BTreeSet::new(),
			missing: BTreeSet::new(),
			epoch: 0,
			widening: BTreeMap::new(),
			gained: BTreeMap::new(),
			regranted: false,
			next_prefix: 0,
			edits: VecDeque::new(),
			finished: false,
			silent: false,
			routes: HashMap::new(),
			named: HashMap::new(),
			next_route: 0,
			claims: HashMap::new(),
			by_relative: BTreeMap::new(),
			unresolved: BTreeSet::new(),
			shown: HashMap::new(),
			answered: false,
			pending: Batch::default(),
			decoder: Default::default(),
			slots: subscriber.announces.clone(),
			bytes: subscriber.announce_bytes.clone(),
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
					self.wants.insert(prefix, Some(Box::new(snapshot)));
				}
				crate::discovery::Change::Close(prefix) => {
					self.wants.remove(&prefix);
					self.gained.retain(|_, gains| {
						gains.retain(|gain| gain.want != prefix);
						!gains.is_empty()
					});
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
		let mut wanted = asks(&self.regions, &self.wants);
		self.size = lite::RequestSize::new(lite::Version::Lite07);
		for path in &wanted {
			self.size.add(path);
		}
		if !self.size.fits() {
			wanted = coarsen(wanted, &self.regions);
		}
		let wanted: BTreeSet<_> = wanted.iter().filter_map(|path| self.root.join(path).ok()).collect();
		self.changed = self.asking.symmetric_difference(&wanted).cloned().collect();
		self.missing.clear();
		for path in wanted {
			if let Some(relative) = path.strip_prefix(&self.root)
				&& !self.synced(&path, &relative)
			{
				self.missing.insert(relative);
			}
		}
		self.send_edit();
	}

	/// A synced answer survives only while its ID is live and its path stays in the
	/// node's set, including the edit queued there but not yet sent on the wire.
	fn synced(&self, path: &Path, relative: &Path) -> bool {
		self.asking.contains(path)
			&& self
				.ids
				.get(path)
				.and_then(|id| self.asked.get(id))
				.is_some_and(|ask| ask.live)
			&& !self.unsynced.contains(relative)
	}

	/// Each exact request belongs to just one disjoint grant region. Only the wants
	/// reaching a changed region can change their part of the request.
	fn adjust(&mut self, regions: &BTreeSet<Path>, add: bool) {
		for region in regions {
			let requests = if route::heads(region).any(|head| self.wants.contains_key(head)) {
				BTreeSet::from([region.clone()])
			} else {
				widest(
					&route::below(&self.wants, region)
						.map(|(want, _)| want.clone())
						.collect(),
				)
			};
			for relative in requests {
				if add {
					self.size.add(&relative);
				} else {
					self.size.remove(&relative);
				}
				let Ok(path) = self.root.join(&relative) else { continue };
				if add && !self.synced(&path, &relative) {
					self.missing.insert(relative);
				} else {
					self.missing.remove(&relative);
				}
				if self.asking.contains(&path) == add {
					self.changed.remove(&path);
				} else {
					self.changed.insert(path);
				}
			}
		}
	}

	fn send_edit(&mut self) {
		if self.routing || self.finished || self.silent {
			return;
		}
		debug_assert_eq!(self.asking, self.stream.asking(), "only this edits what the key asks");
		#[cfg(debug_assertions)]
		if self.size.fits() {
			let wanted = asks(&self.regions, &self.wants);
			debug_assert!(lite::request_fits(wanted.iter(), lite::Version::Lite07));
			let paths: BTreeSet<_> = wanted.iter().filter_map(|p| self.root.join(p).ok()).collect();
			debug_assert_eq!(
				self.changed,
				self.asking.symmetric_difference(&paths).cloned().collect()
			);
			let mut missing: BTreeSet<_> = paths.iter().filter_map(|p| p.strip_prefix(&self.root)).collect();
			for ask in self.asked.values() {
				if ask.live && self.asking.contains(&ask.path) && !self.unsynced.contains(&ask.relative) {
					missing.remove(&ask.relative);
				}
			}
			debug_assert_eq!(self.missing, missing);
		}
		// Only one edit in flight. Its OK flushes whatever still differs by then.
		if (self.changed.is_empty() && !self.regranted) || !self.stream.answered() {
			return;
		}
		let (remove, add) = self
			.changed
			.iter()
			.cloned()
			.partition(|path| self.asking.contains(path));
		if self.stream.ask(relay::Edit { remove, add }).is_ok() {
			self.regranted = false;
			for path in std::mem::take(&mut self.changed) {
				if !self.asking.remove(&path) {
					self.asking.insert(path);
				}
			}
		}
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
		let widening = &self.widening;
		let answered = |prefix: &Path| {
			done || (reaching(widening, prefix).next().is_none()
				&& !route::within_any(prefix, missing)
				&& route::within_set(missing, prefix).next().is_none())
		};
		for (want, snapshot) in &mut self.wants {
			if snapshot.is_some() && answered(want) {
				*snapshot = None;
			}
		}
		self.gained.retain(|_, gains| {
			gains.retain(|gain| !answered(&gain.held));
			!gains.is_empty()
		});
	}

	/// The peer finished its stream: it is leaving, and answers nothing more.
	pub(in crate::lite) fn finish(&mut self) {
		if !self.finished {
			// Leaving, it may never deliver what this session replaced another for.
			self.subscriber.origin.unsync();
		}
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
		shrink(&mut self.pending.live);
		shrink(&mut self.served);
		// An emptied set keeps a leaf with room for 11 paths, and both rest empty once synced.
		for set in [&mut self.unsynced, &mut self.missing] {
			if set.is_empty() {
				*set = BTreeSet::new();
			}
		}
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
			epoch: self.epoch,
			remove: Vec::new(),
			add: Vec::new(),
		};
		for path in &edit.remove {
			// The latest one asked: an earlier one of the same path was removed since.
			if let Some(id) = self.ids.remove(path) {
				editing.remove.push(id);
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
			self.ids.insert(path.clone(), id);
			let asked = Box::new(Asked {
				path,
				relative: relative.clone(),
				live: false,
			});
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
		// one stay. Prefix IDs increase and OKs arrive in order, so live IDs come first.
		let survives = self.asked.first_key_value().is_some_and(|(_, asked)| asked.live);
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
			let mut gone = Vec::new();
			for prefix in removed {
				if let Some(ids) = self.by_relative.get(&prefix) {
					gone.extend(ids.iter().copied());
				}
				for (_, ids) in route::below(&self.by_relative, &prefix) {
					gone.extend(ids.iter().copied());
				}
			}
			if !survives {
				gone.extend(self.unresolved.iter().copied());
			}
			// The node lets go of every claim within a removed prefix itself, and no claim that
			// stays is filed there: the prefixes in effect never nest, so one shown above it
			// lies in the removed prefix too.
			for id in gone {
				self.retire(id)?;
			}
			if self.routing {
				self.routes.clear();
				self.named.clear();
			}
		}
		self.stream
			.recv(Msg::Edited)
			.map_err(|err| refused(err, &mut self.cause))?;
		self.widening.retain(|_, epoch| *epoch > editing.epoch);
		self.send_edit();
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
				if self.asking.contains(&asked.path) && self.ids.get(&asked.path) == Some(&prefix) {
					self.missing.remove(&asked.relative);
				}
				self.stream
					.recv(Msg::Synced(asked.path.clone()))
					.map_err(|err| refused(err, &mut self.cause))?;
			}
			Wire::Route { offer } => {
				let origin = offer.path.first().ok_or(Error::ProtocolViolation)?.node;
				if !self.named.contains_key(&origin) {
					let slot = (self.slots.acquire()).inspect_err(|_| self.cause = Some(RouteClose::Other))?;
					let id = self.next_route;
					self.next_route += 1;
					self.named.insert(origin, id);
					let route = LiveRoute {
						origin,
						claims: BTreeSet::new(),
						_slot: slot,
					};
					self.routes.insert(id, route);
				}
				let offer = Some(offer);
				self.stream
					.recv(Msg::Route { origin, offer })
					.map_err(|err| refused(err, &mut self.cause))?;
			}
			Wire::RouteEnd { id } => {
				let LiveRoute { origin, claims, .. } = self.routes.remove(&id).ok_or(Error::ProtocolViolation)?;
				self.named.remove(&origin);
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
				self.subscriber.origin.stats().withdrawal(Withdrawal::Dead, true);
				self.stream
					.recv(Msg::Dead { hop, far })
					.map_err(|err| refused(err, &mut self.cause))?
			}
			Wire::Drain { node } => {
				self.subscriber.origin.stats().withdrawal(Withdrawal::Drain, true);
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
				if !self.routing && let Some(relative) = &relative {
					let shown = self.shown.entry(identity.clone()).or_default();
					if shown.contains_key(relative) {
						return Err(Error::ProtocolViolation);
					}
					shown.insert(relative.clone(), id);
				}
				let path = (relative.as_ref()).and_then(|relative| crate::path::reroot(&self.root, relative));
				// Fields valid alone can still resolve to a path this node cannot hold. The
				// claim keeps its id, and reaches no reader here.
				if path.is_none() {
					self.subscriber.origin.stats().refuse_route(RouteRefusal::Path);
				}
				self.above(relative.as_ref(), &claim)?;
				let slots = (self.slots.acquire()).inspect_err(|_| self.cause = Some(RouteClose::Other))?;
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
					slots,
					bytes,
				};
				if let Some(relative) = &wire.relative {
					self.by_relative.entry(relative.clone()).or_default().insert(id);
				} else {
					self.unresolved.insert(id);
				}
				self.claims.insert(id, wire);
				self.refile(id, Refile::Start)?;
			}
			Wire::Change { id, claim } => {
				let wire = self.claims.get(&id).ok_or(Error::ProtocolViolation)?;
				self.above(wire.relative.as_ref(), &claim)?;
				let held = &mut self.claims.get_mut(&id).expect("checked above").claim;
				let was = std::mem::replace(held, claim);
				self.refile(id, Refile::Change(&was))?;
			}
			Wire::End { id, lost } => {
				let wire = self.retire(id)?;
				let change = match lost {
					true => Change::Lost,
					false => Change::Ended,
				};
				let broadcast = wire.path.clone().map(|path| (path, wire.identity.clone()));
				if self.routing {
					if let Some(route) = wire
						.origin
						.and_then(|origin| self.routes.get_mut(self.named.get(&origin)?))
					{
						route.claims.remove(&id);
					}
					// Every forwarding node holds every path another does.
					let broadcast = broadcast.ok_or(Error::ProtocolViolation)?;
					self.pending.end(id, broadcast, change, wire.origin.is_some());
				} else if let Some(path) = &wire.path {
					// Another of the peer's claims of the identity may still be filed where it was.
					let was = (wire.filed.as_slice(), &wire.claim);
					let changes = self.reconcile(id, &wire.identity, path, was, (&[], &wire.claim), &change);
					self.announce(changes)?;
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
		if let Some(relative) = &wire.relative {
			let ids = self.by_relative.get_mut(relative).expect("indexed claim");
			ids.remove(&id);
			if ids.is_empty() {
				self.by_relative.remove(relative);
			}
		} else {
			self.unresolved.remove(&id);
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

	/// Retire the live claim with Announce ID `id`, giving back its slots as it drops.
	fn retire(&mut self, id: u64) -> Result<WireClaim, Error> {
		self.decoder.end(id)?;
		let wire = self.forget(id).ok_or(Error::ProtocolViolation)?;
		if let Some(relative) = &wire.relative
			&& let Some(shown) = self.shown.get_mut(&wire.identity)
		{
			shown.remove(relative);
			if shown.is_empty() {
				self.shown.remove(&wire.identity);
			}
		}
		Ok(wire)
	}

	/// Routing neighbours wait for their floor. For scoped peers, apply the node's admission
	/// rules to each announcement before combining overlapping filings. Returns whether the claim
	/// is filed where it belongs now, which only a [`Refile::Permit`] may put off.
	fn refile(&mut self, id: u64, cause: Refile<'_>) -> Result<bool, Error> {
		if self.routing {
			let wire = &self.claims[&id];
			// Every forwarding node holds every path another does.
			let path = wire.path.clone().ok_or(Error::ProtocolViolation)?;
			self.pending
				.live(id, (path, wire.identity.clone()), Change::Live(wire.claim.clone()));
			return Ok(true);
		}
		let wire = self.claims.get_mut(&id).expect("a live claim");
		// A claim at no path this node can hold reaches no reader here.
		let Some(path) = wire.path.clone() else {
			return Ok(true);
		};
		let mut filing = filing(&self.subscriber.origin, &self.root, &self.scope, &path, &wire.claim);
		let was = match cause {
			Refile::Change(previous) => Some(previous),
			_ => None,
		};
		if filing.is_empty() {
			if matches!(cause, Refile::Start) || (was.is_some() && !wire.filed.is_empty()) {
				self.subscriber.origin.stats().refuse_route(RouteRefusal::Scope);
			}
		} else if !relay::takes(&wire.claim.chain, self.me.relay, self.subscriber.origin.proxy()) {
			if !matches!(cause, Refile::Permit { .. }) {
				self.subscriber.origin.stats().refuse_route(RouteRefusal::Looped);
			}
			filing.clear();
		} else if wire.claim.unavailable {
			// Only a previously admitted run at this very place can turn unavailable. A permit
			// widening cannot establish a new run, even if another announcement serves it.
			if was.is_some_and(|previous| relay::precedence(&previous.item) != relay::precedence(&wire.claim.item)) {
				filing.clear();
			} else {
				filing = merged(&wire.filed, &filing)
					.filter(|(_, before, after)| *before && *after)
					.map(|(at, _, _)| at.clone())
					.collect();
			}
		}
		// Every place holds a route of its own, so each is paid for before the node hears of it.
		let slots = filing.len().max(1);
		let bytes = match filing.is_empty() {
			true => wire.relative.as_ref().map_or(0, |relative| relative.len()),
			false => (filing.iter())
				.filter_map(|at| at.strip_prefix(&self.root))
				.map(|at| at.len())
				.sum(),
		};
		let put_off = matches!(cause, Refile::Permit { grow: false })
			&& (slots > wire.slots.count() || bytes > wire.bytes.count());
		let (slots, bytes) = match put_off {
			true => (slots.min(wire.slots.count()), bytes.min(wire.bytes.count())),
			false => (slots, bytes),
		};
		(wire.slots.resize(&self.slots, slots))
			.and_then(|()| wire.bytes.resize(&self.bytes, bytes))
			.inspect_err(|_| self.cause = Some(RouteClose::Other))?;
		if put_off {
			return Ok(false);
		}
		let filed = std::mem::replace(&mut wire.filed, filing);
		let wire = &self.claims[&id];
		let was = (filed.as_slice(), was.unwrap_or(&wire.claim));
		let now = (wire.filed.as_slice(), &wire.claim);
		let changes = self.reconcile(id, &wire.identity, &path, was, now, &Change::Lost);
		self.announce(changes)?;
		Ok(true)
	}

	/// Tell the node `changes` to the peer's claims, if any.
	fn announce(&mut self, changes: Vec<(node::Broadcast, Change)>) -> Result<(), Error> {
		if changes.is_empty() {
			return Ok(());
		}
		self.stream
			.recv(Msg::Announce { changes })
			.map_err(|err| refused(err, &mut self.cause))
	}

	/// What the node should hear as the claim `id` of `identity`, shown at the absolute `path`,
	/// moves from its filing and claim `was` to `now`. The node holds one claim of the peer's per
	/// identity and place: of its live claims filed there, the one that ranks first by
	/// [`relay::precedence`], then the deepest shown. Each place the claim wins is told it, each it
	/// stops winning is told the one that wins there now, and each left with none is told `gone`.
	/// A place it keeps with an unchanged claim is not looked at.
	fn reconcile(
		&self,
		id: u64,
		identity: &Identity,
		path: &Path,
		was: (&[Path], &Claim),
		now: (&[Path], &Claim),
		gone: &Change,
	) -> Vec<(node::Broadcast, Change)> {
		let depth = path.parts().count();
		let mine = |held: bool, claim: &Claim, at: &Path| held.then(|| ranked(claim, depth, at));
		let mut changes = Vec::new();
		for (at, before, after) in merged(was.0, now.0) {
			if before && after && was.1 == now.1 {
				continue;
			}
			let other = self.contributor(at, identity, id);
			let wins = |mine: &Option<(Rank, Claim)>| {
				(mine.as_ref()).is_some_and(|(rank, _)| other.as_ref().is_none_or(|(theirs, _)| rank < theirs))
			};
			let (before, after) = (mine(before, was.1, at), mine(after, now.1, at));
			let (won, winning) = (wins(&before), wins(&after));
			let change = match (winning, after, other) {
				(true, Some((_, claim)), _) if !won || before.is_none_or(|(_, held)| held != claim) => {
					Change::Live(claim)
				}
				(false, _, Some((_, claim))) if won => Change::Live(claim),
				(false, _, None) if won => gone.clone(),
				_ => continue,
			};
			changes.push(((at.clone(), identity.clone()), change));
		}
		changes
	}

	/// The peer's live claim of `identity` other than `except` that the node should hold at the
	/// absolute `at`, ranked: looked up at each path at or above it, as only a claim shown there
	/// is filed there.
	fn contributor(&self, at: &Path, identity: &Identity, except: u64) -> Option<(Rank, Claim)> {
		let shown = self.shown.get(identity)?;
		let relative = at.strip_prefix(&self.root)?;
		(route::heads(&relative))
			.filter_map(|head| shown.get(head))
			.filter(|id| **id != except)
			.filter_map(|id| {
				let wire = self.claims.get(id)?;
				wire.filed.binary_search(at).ok()?;
				Some(ranked(&wire.claim, wire.path.as_ref()?.parts().count(), at))
			})
			.min_by(|(a, _), (b, _)| a.cmp(b))
	}

	/// ANNOUNCE_FLOOR: the claim changes since the last one are those of the node the
	/// route with Route ID `id` leads to, complete as of its `revision`.
	fn floor(&mut self, id: u64, revision: route::Rev) -> Result<(), Error> {
		let route = self.routes.get_mut(&id).ok_or(Error::ProtocolViolation)?;
		let origin = route.origin;
		let mut changes = Vec::new();
		for pending in self.pending.take() {
			let broadcast = pending.broadcast;
			if let Some(wire) = self.claims.get_mut(&pending.id) {
				// A claim stays under the route it started under.
				if wire.origin.is_some_and(|was| was != origin) {
					return Err(Error::ProtocolViolation);
				}
				wire.origin = Some(origin);
				route.claims.insert(pending.id);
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

	/// This side is leaving the session: every route over it ranks below everything else at both
	/// ends, while neither node is named draining to anybody. Idempotent.
	pub(in crate::lite) fn leave(&mut self) {
		self.stream.leave();
	}

	/// The peer turned stale, or live again: what it gave ranks below everything else
	/// while it is stale.
	pub(in crate::lite) fn stale(&mut self, stale: bool) {
		self.stream.stale(stale);
	}

	pub(super) fn whole(&self) -> bool {
		self.permit.granted.matches("") && self.permit.limit.matches("")
	}

	pub(super) fn poll_permit(&mut self, auth: &crate::auth::Link, waiter: &kio::Waiter) -> Result<(), Error> {
		while let Poll::Ready(change) = auth.poll_changes(crate::auth::Direction::Subscribe, &mut self.permit, waiter) {
			self.apply(change)?;
		}
		Ok(())
	}

	/// Test and benchmark injection of a complete replacement.
	#[cfg(any(test, feature = "_fuzz"))]
	fn limit(&mut self, permit: &crate::auth::Permit) -> Result<(), Error> {
		let next = crate::auth::View::from(permit);
		self.apply(crate::auth::Changes {
			granted: crate::auth::Delta::between(&self.permit.granted, &next.granted),
			limit: crate::auth::Delta::between(&self.permit.limit, &next.limit),
		})
	}

	fn apply(&mut self, change: crate::auth::Changes) -> Result<(), Error> {
		self.permit.granted.apply(&change.granted);
		self.permit.limit.apply(&change.limit);
		if self.routing {
			return match self.whole() {
				true => Ok(()),
				false => Err(Error::Stream(crate::StreamError::Unauthorized)),
			};
		}
		if !change.granted.is_empty() {
			self.regrant(change.granted);
		}
		if change.limit.is_empty() {
			return Ok(());
		}
		let mut delta = crate::auth::Delta::default();
		delta.intersect(&change.limit, &self.allowed);
		self.scope.apply(&delta);
		// A peer that finished answers nothing more: what it gave stays let go.
		if self.finished {
			return Ok(());
		}
		let regions = route::Moved::scopes(&Path::empty(), &delta);
		let moved: BTreeSet<u64> = regions
			.iter()
			.flat_map(|region| region.reach(&self.by_relative))
			.flat_map(|(_, ids)| ids.iter().copied())
			.collect();
		// One claim at a time, so each is judged against the others as the node holds them. Those
		// taking more go last, so places moving between claims fit whatever order they are in.
		let mut growing = Vec::new();
		for id in moved {
			if !self.refile(id, Refile::Permit { grow: false })? {
				growing.push(id);
			}
		}
		for id in growing {
			self.refile(id, Refile::Permit { grow: true })?;
		}
		self.stream.flush();
		Ok(())
	}

	/// Only a widening can deliver a previously unheard answer. Keep its readers
	/// unsynced through the first OK after it, then through their initial sets.
	fn regrant(&mut self, delta: crate::auth::Delta) {
		self.epoch += 1;
		let gone = paths(delta.gone.iter());
		let came = paths(delta.came.iter());
		let mut reask = false;
		for region in gone.iter().chain(&came) {
			reask |= reaching(&self.wants, region).next().is_some();
		}
		// Keep the old holds alive until their replacements have been acquired.
		let mut previous = BTreeMap::new();
		for region in &gone {
			self.regions.remove(region);
			previous.insert(region, (self.widening.remove(region), self.gained.remove(region)));
		}
		for region in &came {
			self.regions.insert(region.clone());
			let Ok(absolute) = self.root.join(region) else {
				continue;
			};
			let inherited = route::ancestors(region).find_map(|p| previous.get(&p));
			let epoch = match inherited {
				Some((None, None)) => continue,
				Some((epoch, _)) => *epoch,
				None => Some(self.epoch),
			};
			let gains: Vec<_> = reaching(&self.wants, region)
				.map(|(want, _)| {
					let held = if region.has_prefix(want) {
						region.clone()
					} else {
						want.clone()
					};
					Gain {
						want: want.clone(),
						_snapshot: self.subscriber.origin.snapshot(held.clone()),
						held,
					}
				})
				.collect();
			let needed = !gains.is_empty() || overlapping(&self.asking, &absolute);
			if needed && let Some(epoch) = epoch {
				self.widening.insert(region.clone(), epoch);
				if inherited.is_none() {
					self.regranted = true;
					reask = true;
				}
			}
			if !gains.is_empty() {
				self.gained.insert(region.clone(), gains);
			}
		}
		if !reask || self.finished || self.silent {
			return;
		}
		if self.size.fits() {
			self.adjust(&gone, false);
			self.adjust(&came, true);
			if self.size.fits() {
				self.send_edit();
				return;
			}
		}
		// Coarsening can change the grouping of otherwise untouched siblings.
		self.reask();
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
					self.subscriber.origin.stats().refuse_route(kind);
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
		if !self.permit.limit.matches(path.as_str()) {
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
			if hops.push(relay.into()).is_err() {
				return Err(Some(RouteRefusal::Looped));
			}
		}
		if subscriber.names_self(&hops) || hops.len() > self.subscriber.origin.max_hops().get() {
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
		// The publisher excludes the same identity when it serves this peer, on this session or
		// a sibling. Routes are exchanged only after SETUP. A scoped peer's claim may beat its
		// SETUP, but a peer with an identity to declare already ends that claim's chain.
		let declared = match subscriber.peer_setup.poll_hop(&kio::Waiter::noop()) {
			Poll::Ready(declared) => declared,
			Poll::Pending => None,
		};
		// A claim no route reaches is unavailable: it stays shown, and serves nothing.
		let route = crate::origin::RouteInfo::new()
			.with_identity(identity.clone(), served.attr.epoch)
			.with_hops(hops)
			.with_cost(served.cost)
			.with_via(subscriber.via(declared))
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

/// Where the node files the peer's `claim` at the absolute `path`, as the origin files a
/// producer's claim: there when `scope`, the permit's limit within the origin's, covers it, and
/// otherwise at each of their prefixes beneath it, so a route through the session serves
/// the whole subtree it is filed at. An origin limited to exact paths files it at each exact
/// path beneath it, and at `path` itself when that is one: only there when the claim is shown at
/// the prefix it was made at, since it may be a broadcast that serves nothing deeper. A filing
/// beneath where the claim was made serves only its own path, as
/// [`forward`](crate::origin::Producer::forward) files what the node hands back. None when the
/// origin would refuse it (an excluded subtree or a mount) or the session may carry nothing
/// beneath it.
fn filing(
	origin: &crate::origin::Producer,
	root: &Path,
	scope: &crate::auth::Members,
	path: &Path,
	claim: &Claim,
) -> Vec<Path> {
	let Some(relative) = path.strip_prefix(root) else {
		return Vec::new();
	};
	if !origin.publishable(path) {
		return Vec::new();
	}
	let covers = |at: &Path| at.strip_prefix(root).is_some_and(|at| scope.matches(at.as_str()));
	let mut filed: Vec<Path> = match origin.filed_exact(path, claim.item.above > 0, covers) {
		Some(filed) => filed.into_iter().map(|(at, _)| at).collect(),
		None if scope.matches(relative.as_str()) => return vec![path.clone()],
		None => {
			let Ok(prefix) = crate::Prefix::try_from(relative.as_str()) else {
				return Vec::new();
			};
			(scope.beneath(&prefix))
				.filter_map(|p| Path::new(p.as_str()).ok())
				.filter_map(|p| root.join(&p).ok())
				.filter(|p| origin.publishable(p))
				.collect()
		}
	};
	// Sorted, so the claims filed at a place are found by lookup and a refiling by a merge.
	filed.sort_unstable();
	filed.dedup();
	filed
}

/// How the node ranks one of the peer's claims of an identity at a place: by
/// [`relay::precedence`], then the deepest shown.
type Rank = (relay::Precedence, Reverse<usize>);

/// `claim`, shown at a path `depth` segments deep, as filed at the absolute `at` at or beneath
/// it: as many segments more above it as it lies beneath, ranked there.
fn ranked(claim: &Claim, depth: usize, at: &Path) -> (Rank, Claim) {
	let mut claim = claim.clone();
	claim.item.above = (claim.item.above).saturating_add((at.parts().count() - depth) as u64);
	((relay::precedence(&claim.item), Reverse(depth)), claim)
}

/// Each path of the sorted `was` and `now` once, in order, with whether it is in each.
fn merged<'a>(was: &'a [Path], now: &'a [Path]) -> impl Iterator<Item = (&'a Path, bool, bool)> {
	let (mut was, mut now) = (was.iter().peekable(), now.iter().peekable());
	std::iter::from_fn(move || match (was.peek(), now.peek()) {
		(Some(a), Some(b)) if a == b => {
			now.next();
			was.next().map(|path| (path, true, true))
		}
		(Some(a), Some(b)) if a < b => was.next().map(|path| (path, true, false)),
		(_, Some(_)) => now.next().map(|path| (path, false, true)),
		(Some(_), None) => was.next().map(|path| (path, true, false)),
		(None, None) => None,
	})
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

/// Grant members too long for a path cannot be requested.
fn paths<'a>(members: impl Iterator<Item = &'a crate::Prefix>) -> BTreeSet<Path> {
	members.filter_map(|p| Path::new(p.as_str()).ok()).collect()
}

#[cfg(test)]
mod tests;

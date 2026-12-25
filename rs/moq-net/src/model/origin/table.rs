//! Prefix route trie, dominator tracking, selections, watches, snapshots, and interests.

use super::*;

/// The announced routes, keyed by prefix: a trie with one node per path
/// segment. Every question about a path walks its segments, so the cost of an
/// announcement, a cursor registration, or a request is bounded by the tree
/// around that path and never by the size of the table.
#[derive(Default)]
pub(super) struct RouteTable {
	pub(super) root: RouteNode,
	/// The identities demoted at each path; see [`OriginState::demote`]. Empty unless a front
	/// with standbys on proved one silent, so ranking costs nothing for them otherwise.
	pub(super) demoted: HashMap<Path, Vec<Demotion>>,
	/// Whether a route change lifted or rewrote a verdict since the last sync: a verdict falls
	/// back past a live identity a cursor cannot see to one it can, so every cursor beneath
	/// ranks again, even one that cannot see the route that changed.
	pub(super) reconciled: bool,
	/// How many routes it holds.
	len: usize,
	/// What changed among the routes of identities limited to exact paths, for the sessions
	/// judging their claims ([`Consumer::serves`]).
	pub(super) limited: limited::Changes,
}

/// An identity proven silent at a path while another, proven live there, advanced; see
/// [`OriginState::demote`].
pub(super) struct Demotion {
	pub(super) silent: Identity,
	pub(super) live: Identity,
	/// The newest epoch of `silent` among its live routes announced at the path itself when it
	/// was proven silent, the tier a judge serves: a newer one there, its publisher restarted, is
	/// heard afresh. A claim covering the path from above keeps epochs of its own.
	pub(super) epoch: u64,
}

/// One prefix in the [`RouteTable`]: what is announced exactly there, which
/// cursors hang there, and the prefixes one segment below.
#[derive(Default)]
pub(super) struct RouteNode {
	/// Routes announced exactly at this prefix.
	pub(super) entries: Entries,
	/// Cursors with an interest head at this prefix (see [`TableCursor::heads`]).
	cursors: Vec<ConsumerId>,
	/// Cursors at this node or below. An announcement walks only the subtrees
	/// that hold one, so a deep table of routes nobody watches costs nothing.
	pub(super) cursors_below: usize,
	/// Who is waiting on the routes covering this prefix: the fronts serving it
	/// and the requesters parked on it (see [`Watch`]).
	pub(super) watches: Vec<(u64, WatchProducer)>,
	/// Watches at this node or below, so a route change walks only the subtrees
	/// holding one.
	pub(super) watches_below: usize,
	/// Snapshots in flight at exactly this prefix; see [`Snapshot`].
	pub(super) snapshots: Vec<SnapshotEntry>,
	/// Snapshots at this node or below, so a cursor registering walks only the
	/// subtrees holding one.
	snapshots_below: usize,
	/// Readers asking sessions to discover routes at or beneath exactly this
	/// prefix; see [`Interest`].
	pub(super) interests: usize,
	/// Interests at this node or below, so finding the narrower ones a change
	/// covers or uncovers walks only the subtrees holding one.
	interests_below: usize,
	/// The routes above this prefix as cursors rooted exactly here rank them, while one is.
	pub(super) rooted: Option<Box<Rooted>>,
	/// Cursor roots at this node or below, so a route change finds the ones it ranks
	/// beneath it walking only the subtrees holding one.
	roots_below: usize,
	children: HashMap<String, RouteNode>,
}

/// The best live routes filed above a cursor root, in the order its root row ranks them (see
/// [`RouteTable::best_at_root`]). That order hashes the root, not the prefix each route is filed
/// at, so the routes cannot share their own node's ranking. Each root keeps the front of its own,
/// updated as a route arrives, changes, or leaves, so a cursor's root row costs work in the routes
/// ranked ahead of its winner, never in every route stacked above it.
///
/// Only the front, at most [`Rooted::DEPTH`] rows, so what a root retains is bounded however
/// many routes are stacked above it and however many distinct roots a session's cursors name.
/// It refills from a scan of the routes above once a departure empties it, and a root row whose
/// winner lies past it scans them too; a winner usually leads, so both are rare.
pub(super) struct Rooted {
	/// The absolute root.
	root: Path,
	/// The cursors rooted here.
	cursors: usize,
	/// The best live routes above the root by [`Rooted::key`], each with how deep it is filed:
	/// always the first `ranked.len()` of them all.
	pub(super) ranked: BTreeSet<(RootKey, usize)>,
	/// How many live routes above the root rank behind `ranked`, left out of it.
	pub(super) unranked: usize,
}

/// How a root row ranks a route filed above the root: the most specific claim, then one that
/// serves the root, then [`route_order`] resolving it. Lower wins.
pub(super) type RootKey = (Reverse<usize>, bool, RouteOrder);

impl Rooted {
	pub(super) fn key(root: &Path, entry: &RouteEntry) -> RootKey {
		(
			Reverse(entry.specificity()),
			!entry.serves(root),
			route_order(root, entry),
		)
	}

	/// The most rows a root keeps: enough that a root row's winner is almost always among them.
	pub(super) const DEPTH: usize = 16;

	/// The front of the live routes above `root`, ranked afresh.
	fn rank(table: &RouteTable, root: &Path, cursors: usize) -> Self {
		let mut rooted = Self {
			root: root.clone(),
			cursors,
			ranked: BTreeSet::new(),
			unranked: 0,
		};
		for (depth, entries) in table.ancestors(root).enumerate() {
			for entry in entries.iter() {
				rooted.insert(depth, entry);
			}
		}
		rooted
	}

	/// File `entry`, `depth` segments deep, if live.
	fn insert(&mut self, depth: usize, entry: &RouteEntry) {
		if !entry.live() {
			return;
		}
		let row = (Self::key(&self.root, entry), depth);
		// Behind the whole front while routes are left out, one of those may rank ahead of it.
		if self.unranked > 0 && self.ranked.last().is_none_or(|last| row > *last) {
			self.unranked += 1;
			return;
		}
		self.ranked.insert(row);
		if self.ranked.len() > Self::DEPTH {
			self.ranked.pop_last();
			self.unranked += 1;
		}
	}

	/// Undo [`Self::insert`] of `entry`, as it was filed.
	fn remove(&mut self, depth: usize, entry: &RouteEntry) {
		if entry.live() && !self.ranked.remove(&(Self::key(&self.root, entry), depth)) {
			self.unranked -= 1;
		}
	}

	/// Whether the front is empty while routes rank behind it: it must be ranked afresh.
	pub(super) fn drained(&self) -> bool {
		self.ranked.is_empty() && self.unranked > 0
	}
}

/// One identity's routes at a prefix, and their newest epoch, so a route at it is known
/// unsuperseded without a scan of the others.
#[derive(Default)]
pub(super) struct Identified {
	pub(super) ids: BTreeSet<u64>,
	/// The newest epoch among the routes, live or not.
	pub(super) newest: u64,
	/// How many routes hold [`Self::newest`].
	pub(super) at_newest: usize,
}

/// The routes announced at one prefix, indexed so that a route arriving, changing, or
/// leaving costs work in what it changes, never in every route held there: a peer may
/// stack as many claims at one path as its announce cap allows.
#[derive(Default)]
pub(super) struct Entries {
	/// Every route, by id.
	by_id: BTreeMap<u64, RouteEntry>,
	/// The live routes in the order a cursor presenting this prefix ranks them (see
	/// [`Entries::ranking`]).
	pub(super) ranked: BTreeSet<Ranking>,
	/// The live `node.is_none()` routes in [`Self::ranking`] order, so `NodeFilter::Own`
	/// cursors never walk stacked lite-07 claims at the same prefix.
	pub(super) own_ranked: BTreeSet<Ranking>,
	/// Every route by identity: the epochs and closest ways that rank a route are among
	/// its identity's.
	pub(super) identities: HashMap<Identity, Identified>,
	/// The live routes by the last hop of their chain: the peer they came from.
	senders: HashMap<Hop, BTreeSet<u64>>,
	/// Every route by each hop of its chain: the ones a withdrawal through a hop marks stale.
	pub(super) hops: HashMap<Hop, BTreeSet<u64>>,
	/// How many routes each announcing session (`via`) sent, so a split horizon finds whether one
	/// came from a peer without a scan of them all.
	vias: HashMap<Hop, usize>,
	/// How many routes a handler's job serves.
	pub(super) jobs: usize,
	/// TEMPORARY MIGRATION (lite-06 -> lite-07): count of pre-lite-07 peer transit routes
	/// (`node.is_none() && link != Link::Local && link != Link::Upstream`).
	pub(super) legacy_peer: usize,
	/// TEMPORARY MIGRATION (lite-06 -> lite-07): count of pre-lite-07 upstream transit routes
	/// (`node.is_none() && link == Link::Upstream`).
	pub(super) legacy_upstream: usize,
	/// TEMPORARY MIGRATION (lite-06 -> lite-07): indexed live/available exported lite-07 dominators
	/// at this prefix, so dominance checks and wakeups never scan all routes at a prefix.
	dominators: Option<Box<Dominators>>,
}

/// TEMPORARY MIGRATION (lite-06 -> lite-07): summary of one eligible lite-07 dominator.
#[derive(Clone, Copy, PartialEq, Eq)]
struct DominatorSummary {
	upstream_visible: bool,
	above: u8,
	kind: DominatorKind,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DominatorKind {
	/// Real (non-minted) lite-07 claim (0 lite-06 hops): dominates any legacy transit
	/// route with `entry_priority >= priority`. Because lite-06 carries no `Identity`,
	/// a real lite-07 claim at the same path intentionally suppresses remote lite-06
	/// transit routes until it becomes unavailable.
	Real { priority: Reverse<Priority> },
	/// Minted lite-07 claim: dominates matching-origin legacy transit routes on
	/// `(Reverse(priority), lite06_hops, cost)` and anonymous-only ones on `(Reverse(priority), cost)`.
	Minted {
		first_hop: Option<u64>,
		hop_rank: (Reverse<Priority>, usize, Cost),
		anon_rank: (Reverse<Priority>, Cost),
	},
}

impl DominatorSummary {
	fn of(entry: &RouteEntry) -> Option<Self> {
		let node = entry.node?;
		// Only the claimant's exported way, the one the route layer sends on ([`dominated_by`]).
		if !entry.lane.exported || !entry.live() || !entry.available || !entry.authorizes_subtree() {
			return None;
		}
		let priority = Reverse(entry.link_priority());
		let kind = match entry.identity.is_minted() {
			false => DominatorKind::Real { priority },
			true => DominatorKind::Minted {
				first_hop: first_identified_hop(&entry.hops),
				hop_rank: (priority, lite06_hops_before(&entry.hops, node.relay.get()), entry.cost),
				anon_rank: (priority, entry.cost),
			},
		};
		Some(Self {
			upstream_visible: upstream_visible(entry),
			above: entry.lane.above,
			kind,
		})
	}
}

/// TEMPORARY MIGRATION (lite-06 -> lite-07): per-prefix index of eligible lite-07 dominators.
#[derive(Default)]
pub(super) struct Dominators {
	/// `[1]` = every claimant's exported way a scoped upstream is told ([`upstream_visible`];
	/// dominates both peer and upstream legacy routes); `[0]` = every other exported way
	/// (dominates `Link::Upstream` legacy routes only).
	buckets: [DominatorBucket; 2],
	count: usize,
}

type DominatorRanks<K> = BTreeMap<u8, BTreeMap<K, usize>>;
type MintedHopRank = (Reverse<Priority>, usize, Cost);

#[derive(Default)]
struct DominatorBucket {
	real: DominatorRanks<Reverse<Priority>>,
	minted_by_hop: HashMap<u64, DominatorRanks<MintedHopRank>>,
	minted_any: DominatorRanks<(Reverse<Priority>, Cost)>,
}

impl Dominators {
	fn add_rank<K: Ord>(by_above: &mut BTreeMap<u8, BTreeMap<K, usize>>, above: u8, key: K) {
		*by_above.entry(above).or_default().entry(key).or_default() += 1;
	}

	fn remove_rank<K: Ord>(by_above: &mut BTreeMap<u8, BTreeMap<K, usize>>, above: u8, key: &K) {
		let Some(ranks) = by_above.get_mut(&above) else {
			return;
		};
		if let Some(count) = ranks.get_mut(key) {
			*count -= 1;
			if *count == 0 {
				ranks.remove(key);
			}
		}
		if ranks.is_empty() {
			by_above.remove(&above);
		}
	}

	fn min_changed<K: Ord>(by_above: &BTreeMap<u8, BTreeMap<K, usize>>, above: u8, key: &K, added: bool) -> bool {
		let best = by_above.get(&above).and_then(BTreeMap::first_key_value);
		match added {
			true => best.is_some_and(|(min, &count)| min == key && count == 1),
			false => best.is_none_or(|(min, _)| min > key),
		}
	}

	fn insert(&mut self, summary: DominatorSummary) {
		let bucket = &mut self.buckets[usize::from(summary.upstream_visible)];
		self.count += 1;
		match summary.kind {
			DominatorKind::Real { priority } => Self::add_rank(&mut bucket.real, summary.above, priority),
			DominatorKind::Minted {
				first_hop,
				hop_rank,
				anon_rank,
			} => {
				if let Some(first) = first_hop {
					let by_above = bucket.minted_by_hop.entry(first).or_default();
					Self::add_rank(by_above, summary.above, hop_rank);
				}
				Self::add_rank(&mut bucket.minted_any, summary.above, anon_rank);
			}
		}
	}

	fn remove(&mut self, summary: DominatorSummary) {
		let bucket = &mut self.buckets[usize::from(summary.upstream_visible)];
		self.count -= 1;
		match summary.kind {
			DominatorKind::Real { priority } => Self::remove_rank(&mut bucket.real, summary.above, &priority),
			DominatorKind::Minted {
				first_hop,
				hop_rank,
				anon_rank,
			} => {
				if let Some(first) = first_hop
					&& let Some(by_above) = bucket.minted_by_hop.get_mut(&first)
				{
					Self::remove_rank(by_above, summary.above, &hop_rank);
					if by_above.is_empty() {
						bucket.minted_by_hop.remove(&first);
					}
				}
				Self::remove_rank(&mut bucket.minted_any, summary.above, &anon_rank);
			}
		}
	}

	fn affected_by(&self, summary: DominatorSummary, added: bool) -> bool {
		let bucket = &self.buckets[usize::from(summary.upstream_visible)];
		match summary.kind {
			DominatorKind::Real { priority } => Self::min_changed(&bucket.real, summary.above, &priority, added),
			DominatorKind::Minted {
				first_hop,
				hop_rank,
				anon_rank,
			} => {
				let hop_changed = first_hop.is_some_and(|first| match bucket.minted_by_hop.get(&first) {
					Some(by_above) => Self::min_changed(by_above, summary.above, &hop_rank, added),
					None => !added,
				});
				hop_changed || Self::min_changed(&bucket.minted_any, summary.above, &anon_rank, added)
			}
		}
	}

	fn dominates(&self, entry: &RouteEntry) -> bool {
		let entry_priority = Reverse(entry.link_priority());
		let entry_first = first_identified_hop(&entry.hops);
		let entry_hops = entry.hops.iter().filter(|hop| hop.id() != 0).count();
		let buckets = match entry.link == Link::Upstream {
			true => &self.buckets[..],
			false => &self.buckets[1..],
		};
		buckets.iter().any(|bucket| {
			if bucket
				.real
				.range(..=entry.lane.above)
				.any(|(_, ranks)| ranks.first_key_value().is_some_and(|(best, _)| *best <= entry_priority))
			{
				return true;
			}
			match entry_first {
				Some(first) => bucket.minted_by_hop.get(&first).is_some_and(|by_above| {
					by_above.range(..=entry.lane.above).any(|(_, ranks)| {
						ranks
							.first_key_value()
							.is_some_and(|(best, _)| *best < (entry_priority, entry_hops, entry.cost))
					})
				}),
				None => bucket.minted_any.range(..=entry.lane.above).any(|(_, ranks)| {
					ranks
						.first_key_value()
						.is_some_and(|(best, _)| *best < (entry_priority, entry.cost))
				}),
			}
		})
	}
}

/// Where a live route ranks among those at its own prefix: the most specific claim (the
/// least above it), then one that serves the prefix, then its [`route_order`].
pub(super) type Ranking = (u8, bool, RouteOrder);

impl Entries {
	fn ranking(entry: &RouteEntry) -> Option<Ranking> {
		entry.live().then(|| {
			(
				entry.lane.above,
				!entry.serves(&entry.prefix),
				route_order(&entry.prefix, entry),
			)
		})
	}

	fn index(&mut self, entry: &RouteEntry) {
		if let Some(ranking) = Self::ranking(entry) {
			self.ranked.insert(ranking);
			if entry.node.is_none() {
				self.own_ranked.insert(ranking);
			}
			if let Some(sender) = entry.hops.iter().last() {
				self.senders.entry(*sender).or_default().insert(entry.id);
			}
		}
		let identified = self.identities.entry(entry.identity.clone()).or_default();
		identified.ids.insert(entry.id);
		match entry.epoch.cmp(&identified.newest) {
			std::cmp::Ordering::Greater => {
				identified.newest = entry.epoch;
				identified.at_newest = 1;
			}
			std::cmp::Ordering::Equal => identified.at_newest += 1,
			std::cmp::Ordering::Less => {}
		}
		for hop in entry.hops.iter() {
			self.hops.entry(*hop).or_default().insert(entry.id);
		}
		*self.vias.entry(entry.via).or_default() += 1;
		self.jobs += usize::from(entry.job.is_some());
		if entry.node.is_none() && entry.link != Link::Local {
			if entry.link == Link::Upstream {
				self.legacy_upstream += 1;
			} else {
				self.legacy_peer += 1;
			}
		}
		if let Some(summary) = DominatorSummary::of(entry) {
			self.dominators.get_or_insert_default().insert(summary);
		}
	}

	fn unindex(&mut self, entry: &RouteEntry) {
		fn take<K: std::hash::Hash + Eq>(map: &mut HashMap<K, BTreeSet<u64>>, key: &K, id: u64) {
			if let Some(ids) = map.get_mut(key) {
				ids.remove(&id);
				if ids.is_empty() {
					map.remove(key);
				}
			}
		}
		if let Some(ranking) = Self::ranking(entry) {
			self.ranked.remove(&ranking);
			if entry.node.is_none() {
				self.own_ranked.remove(&ranking);
			}
			if let Some(sender) = entry.hops.iter().last() {
				take(&mut self.senders, sender, entry.id);
			}
		}
		if let Some(identified) = self.identities.get_mut(&entry.identity) {
			identified.ids.remove(&entry.id);
			if identified.ids.is_empty() {
				self.identities.remove(&entry.identity);
			} else if entry.epoch == identified.newest {
				identified.at_newest -= 1;
				// The last at the newest epoch left: rank the rest, which it superseded, afresh.
				if identified.at_newest == 0 {
					let epochs = identified
						.ids
						.iter()
						.filter_map(|id| self.by_id.get(id))
						.map(|other| other.epoch);
					identified.newest = epochs.clone().max().unwrap_or_default();
					identified.at_newest = epochs.filter(|epoch| *epoch == identified.newest).count();
				}
			}
		}
		for hop in entry.hops.iter() {
			take(&mut self.hops, hop, entry.id);
		}
		if let Some(count) = self.vias.get_mut(&entry.via) {
			*count -= 1;
			if *count == 0 {
				self.vias.remove(&entry.via);
			}
		}
		self.jobs -= usize::from(entry.job.is_some());
		if entry.node.is_none() && entry.link != Link::Local {
			if entry.link == Link::Upstream {
				self.legacy_upstream -= 1;
			} else {
				self.legacy_peer -= 1;
			}
		}
		if let Some(summary) = DominatorSummary::of(entry)
			&& let Some(dominators) = &mut self.dominators
		{
			dominators.remove(summary);
			if dominators.count == 0 {
				self.dominators = None;
			}
		}
	}

	/// Whether this prefix holds any pre-lite-07 peer/upstream transit route.
	pub(super) fn has_legacy_transit(&self) -> bool {
		self.legacy_peer > 0 || self.legacy_upstream > 0
	}

	/// Whether adding (`added`) or removing (`!added`) `entry` could change whether any
	/// pre-lite-07 transit route at this prefix is dominated.
	pub(super) fn dominance_affected_by(&self, entry: &RouteEntry, added: bool) -> bool {
		let Some(summary) = DominatorSummary::of(entry) else {
			return false;
		};
		let has_target = match summary.upstream_visible {
			true => self.legacy_peer > 0 || self.legacy_upstream > 0,
			false => self.legacy_upstream > 0,
		};
		if !has_target {
			return false;
		}
		match &self.dominators {
			Some(dominators) => dominators.affected_by(summary, added),
			None => !added,
		}
	}

	/// Whether a live lite-07 route at this prefix strictly dominates `entry`.
	pub(super) fn dominated(&self, entry: &RouteEntry) -> bool {
		if entry.node.is_some() || entry.link == Link::Local {
			return false;
		}
		self.dominators
			.as_ref()
			.is_some_and(|dominators| dominators.dominates(entry))
	}

	fn is_empty(&self) -> bool {
		self.by_id.is_empty()
	}

	pub(super) fn iter(&self) -> impl Iterator<Item = &RouteEntry> + Clone {
		self.by_id.values()
	}

	pub(super) fn get(&self, id: u64) -> Option<&RouteEntry> {
		self.by_id.get(&id)
	}

	pub(super) fn insert(&mut self, entry: RouteEntry) {
		self.index(&entry);
		if let Some(old) = self.by_id.insert(entry.id, entry) {
			// Route ids are never reused.
			debug_assert!(false, "route {} inserted twice", old.id);
			self.unindex(&old);
		}
	}

	pub(super) fn remove(&mut self, id: u64) -> Option<RouteEntry> {
		let entry = self.by_id.remove(&id)?;
		self.unindex(&entry);
		Some(entry)
	}

	/// Change the route `id` in place, re-indexing it.
	pub(super) fn edit<R>(&mut self, id: u64, f: impl FnOnce(&mut RouteEntry) -> R) -> Option<R> {
		let mut entry = self.by_id.remove(&id)?;
		self.unindex(&entry);
		let result = f(&mut entry);
		self.index(&entry);
		self.by_id.insert(id, entry);
		Some(result)
	}

	/// The newest epoch among the routes of `identity`, live or not.
	fn newest(&self, identity: &Identity) -> Option<u64> {
		self.identities.get(identity).map(|identified| identified.newest)
	}

	/// The routes of `identity`.
	pub(super) fn of(&self, identity: &Identity) -> impl Iterator<Item = &RouteEntry> + Clone {
		(self
			.identities
			.get(identity)
			.into_iter()
			.flat_map(|identified| &identified.ids))
		.filter_map(|id| self.by_id.get(id))
	}

	/// The ids of the routes whose chain passes through `hop`.
	pub(super) fn through(&self, hop: &Hop) -> Vec<u64> {
		self.hops
			.get(hop)
			.map(|ids| ids.iter().copied().collect())
			.unwrap_or_default()
	}

	/// Whether a live route came from `peer`: the last hop of its chain.
	pub(super) fn sent_by(&self, peer: &Hop) -> bool {
		self.senders.contains_key(peer)
	}

	/// Whether some route here, live or not, passes through `peer` or was announced by it: one
	/// [`RouteEntry::visible_to`] hides from it.
	pub(super) fn hides_from(&self, peer: &Hop) -> bool {
		self.hops.contains_key(peer) || self.vias.contains_key(peer)
	}

	/// Live routes in [`Self::ranking`] order. An own-only cursor skips stacked peer claims.
	fn ordered(&self, own: bool) -> impl Iterator<Item = &RouteEntry> {
		let ranked = if own { &self.own_ranked } else { &self.ranked };
		ranked
			.iter()
			.filter_map(|(_, _, (_, _, Reverse(id)))| self.by_id.get(id))
	}

	/// The best visible route presenting this prefix, judged among routes filed here alone.
	pub(super) fn best(&self, own: bool, visible: impl Fn(&RouteEntry) -> bool) -> Option<&RouteEntry> {
		let mut showings = HashMap::new();
		self.ordered(own).find(|entry| {
			visible(entry) && wins(entry, std::iter::once(self), &|_, other| visible(other), &mut showings)
		})
	}
}

/// The newest epoch per claim and the closest ways of one identity's visible routes.
pub(super) struct Showing<'a> {
	epochs: Epochs<'a>,
	closest: Closest<'a>,
}

/// Whether the visible `entry` wins among its identity's routes across `nodes`. Most candidates
/// are at the newest epoch and no standby, so need no scan or allocation. Otherwise share the
/// scan across every copy, including those ranked past a cursor root's front.
pub(super) fn wins<'a>(
	entry: &'a RouteEntry,
	nodes: impl Iterator<Item = &'a Entries> + Clone,
	visible: &impl Fn(&Entries, &RouteEntry) -> bool,
	showings: &mut HashMap<&'a Identity, Showing<'a>>,
) -> bool {
	let standby = entry.node.is_some() && !entry.lane.primary;
	if !standby
		&& !nodes
			.clone()
			.any(|entries| entries.newest(&entry.identity).is_some_and(|epoch| epoch > entry.epoch))
	{
		return true;
	}
	let showing = showings.entry(&entry.identity).or_insert_with(|| {
		let routes = nodes.flat_map(|entries| entries.of(&entry.identity).filter(move |other| visible(entries, other)));
		let epochs = Epochs::of(routes.clone());
		let closest = Closest::of(routes.filter(|other| !epochs.superseded(other)));
		Showing { epochs, closest }
	});
	!showing.epochs.superseded(entry) && !showing.closest.standby(entry)
}

/// What a [`Watch`] observes: bumped by every change to a route covering its
/// path (a broadcast published here is one) and by the origin's teardown.
#[derive(Default)]
pub(super) struct Watched {
	generation: u64,
}

pub(super) enum WatchProducer {
	Changes(kio::Producer<Watched>),
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	Selection(kio::Producer<Selected>),
}

pub(super) struct Selected {
	pub(super) path: Path,
	pub(super) via: Hop,
	pub(super) identity: Identity,
	/// The selection period, closed when the peer stops selecting the identity.
	pub(super) current: Option<kio::Producer<()>>,
	/// Open until another identity of the peer takes the path, which may answer a
	/// request still unanswered. A withdrawal alone leaves it open, and a period the
	/// identity wins again keeps it.
	pub(super) answering: Option<kio::Producer<()>>,
}

/// How a [`Selected`] period changes.
pub(super) enum Change {
	/// A new period: nothing refused in the last one revives.
	Start,
	/// The peer no longer selects the identity.
	End,
	/// Another identity of the peer took the path.
	Replace,
}

impl Selected {
	/// How the period changes now that the peer's best route is `best`, if it does.
	fn change(&self, best: Option<&RouteEntry>) -> Option<Change> {
		let Some(best) = best else {
			self.current.as_ref()?;
			return Some(Change::End);
		};
		if best.identity == self.identity {
			return self.current.is_none().then_some(Change::Start);
		}
		if self.current.is_none() {
			// Withdrawn earlier: the identity taking the path now may answer what is left.
			return self.answering.is_some().then_some(Change::Replace);
		}
		Some(Change::Replace)
	}

	fn apply(&mut self, change: Change) {
		match change {
			Change::Start => {
				if self.answering.is_none() {
					self.answering = Some(kio::Producer::default());
				}
				self.current = Some(kio::Producer::default());
			}
			Change::End => self.current = None,
			Change::Replace => {
				self.current = None;
				self.answering = None;
			}
		}
	}
}

/// The lifetime of path requests while this peer still selects the held identity.
pub(crate) struct Selection {
	pub(super) shared: kio::Shared<SendCell<OriginState>>,
	pub(super) path: Path,
	pub(super) id: u64,
	pub(super) signal: kio::Consumer<Selected>,
}

impl Selection {
	pub(in crate::model) fn current(&self) -> kio::Consumer<()> {
		self.signal
			.read()
			.current
			.as_ref()
			.map(kio::Producer::consume)
			.unwrap_or_else(|| kio::Producer::new(()).consume())
	}

	/// Closed once another identity takes the path, for a request already sent.
	pub(in crate::model) fn answering(&self) -> kio::Consumer<()> {
		self.signal
			.read()
			.answering
			.as_ref()
			.map(kio::Producer::consume)
			.unwrap_or_else(|| kio::Producer::new(()).consume())
	}
}

impl Drop for Selection {
	fn drop(&mut self) {
		self.shared.lock().routes.remove_watch(&self.path, self.id);
	}
}

/// A registration in the route table for changes to the routes covering one
/// path. The table pokes it; the holder waits on it, so an announcement wakes
/// only the fronts and requesters it can affect rather than every one of them.
/// Dropping it unregisters, which takes the table lock: never drop one while
/// holding it.
pub(super) struct Watch {
	pub(super) shared: kio::Shared<SendCell<OriginState>>,
	pub(super) path: Path,
	pub(super) id: u64,
	pub(super) signal: kio::Consumer<Watched>,
}

impl Watch {
	/// The generation to wait past with [`Self::poll_changed`]. Read under the
	/// table lock, alongside the decision it guards, so a poke between the two
	/// cannot be missed: a poke takes that same lock first.
	pub(super) fn seen(&self) -> u64 {
		self.signal.read().generation
	}

	/// Ready once the routes covering the path moved past `seen`.
	pub(super) fn poll_changed(&self, waiter: &kio::Waiter, seen: u64) -> Poll<()> {
		self.signal
			.poll(waiter, |watched| match watched.generation != seen {
				true => Poll::Ready(()),
				false => Poll::Pending,
			})
			.map(|_| ())
	}
}

impl Drop for Watch {
	fn drop(&mut self) {
		self.shared.lock().routes.remove_watch(&self.path, self.id);
	}
}

/// A snapshot in flight, as the route table holds it.
pub(super) struct SnapshotEntry {
	pub(super) id: u64,
	/// The link its routes arrive on, so a horizon hiding them never waits on it.
	pub(super) link: Link,
	/// The absolute prefix, so a cursor that could see nothing at or beneath it never waits
	/// on it.
	pub(super) prefix: Path,
}

/// A session still delivering its peer's initial announcements under a prefix.
///
/// Every announce consumer whose scope the prefix overlaps is unsynced
/// (see [`Routes::poll_synced`]) until this drops: once the session
/// has inserted the announcements its peer counted, or it gave up on them.
pub(crate) struct Snapshot {
	pub(super) shared: Option<kio::Shared<SendCell<OriginState>>>,
	pub(super) prefix: Path,
	pub(super) id: u64,
	/// The session's count this snapshot is on, which its landing takes it off.
	pub(super) landing: Landing,
}

impl Snapshot {
	/// A snapshot nothing waits on.
	pub(crate) fn landed() -> Self {
		Self {
			shared: None,
			prefix: Path::default(),
			id: 0,
			landing: Landing::default(),
		}
	}

	/// Release the readers waiting on a request whose version marks no end to its initial set,
	/// so nothing says when they hold it. The session never reads as synced afterwards, since
	/// closing another over it could show its peer's routes gone.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn land_unmarked(mut self) {
		self.landing = Landing::default();
	}
}

impl Drop for Snapshot {
	fn drop(&mut self) {
		if let Some(shared) = self.shared.take() {
			shared.lock().remove_snapshot(&self.prefix, self.id);
			// After the cursors it held are released, so a session that reads as synced
			// never has a reader that does not.
			self.landing.land();
		}
	}
}

/// How many snapshots a session's announce requests have yet to land, which
/// `Session::poll_synced` waits on. The default counts nothing.
#[derive(Clone, Default)]
pub(crate) struct Landing(Option<kio::Producer<usize>>);

impl Landing {
	/// A count starting at zero, and what reads it. The reader sees it closed once the
	/// session and every snapshot it took are gone.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn new() -> (Self, kio::Consumer<usize>) {
		let count = kio::Producer::new(0);
		let consumer = count.consume();
		(Self(Some(count)), consumer)
	}

	/// Count one more thing the session has yet to hear, until the guard drops.
	pub(super) fn owe(&self) -> Owed {
		self.add();
		Owed(self.clone())
	}

	pub(super) fn add(&self) {
		if let Some(count) = &self.0
			&& let Ok(mut count) = count.write()
		{
			*count += 1;
		}
	}

	fn land(&self) {
		if let Some(count) = &self.0
			&& let Ok(mut count) = count.write()
		{
			*count -= 1;
		}
	}
}

/// Something other than a snapshot that a session has yet to hear, from [`Producer::owe`].
pub(crate) struct Owed(Landing);

impl Drop for Owed {
	fn drop(&mut self) {
		self.0.land();
	}
}

/// Counts an absolute prefix as one readers want discovered until dropped: a
/// session fed into the origin asks its peer about the broadest such prefixes.
/// Dropping it takes the table lock: never drop one while holding it.
pub(super) struct Interest {
	shared: kio::Shared<SendCell<OriginState>>,
	prefix: Path,
}

impl Interest {
	/// Count `prefix` under the held table lock.
	pub(super) fn new(state: &mut OriginState, shared: &kio::Shared<SendCell<OriginState>>, prefix: Path) -> Self {
		state.add_interest(shared, &prefix);
		Self {
			shared: shared.clone(),
			prefix,
		}
	}
}

impl Drop for Interest {
	fn drop(&mut self) {
		self.shared.lock().remove_interest(&self.shared, &self.prefix);
	}
}

/// A session registered for [`Interests`], as the table holds it.
pub(super) struct Listener {
	pub(super) id: u64,
	/// The session's root, absolute: what it asks about is named relative to it.
	pub(super) root: Path,
	/// The broadest prefixes the session may ask about, relative to `root`.
	pub(super) heads: Vec<Path>,
	/// The absolute prefixes the session may publish under.
	pub(super) allowed: Prefixes,
	/// The link the session's routes arrive on, which its snapshots wait for.
	pub(super) link: Link,
	/// Counts the session's snapshots still landing.
	pub(super) landing: Landing,
	pub(super) queue: kio::Queue<InterestChange>,
}

impl Listener {
	/// What the session asks about, relative to its root, for an interest at the
	/// absolute `prefix`: each head an interest above it covers, since the scope
	/// may ask for no more, or the prefix itself inside a head.
	pub(super) fn asks(&self, prefix: &Path) -> Vec<Path> {
		let Some(relative) = prefix.strip_prefix(&self.root) else {
			return match self.root.has_prefix(prefix) {
				true => self.heads.clone(),
				false => Vec::new(),
			};
		};
		let mut out = Vec::new();
		for head in &self.heads {
			if head.has_prefix(&relative) {
				out.push(head.clone());
			} else if relative.has_prefix(head) {
				return match self.allowed.overlaps(prefix.as_str()) {
					true => vec![relative],
					false => Vec::new(),
				};
			}
		}
		out
	}
}

/// What a session asks its peer about, as it changes: the broadest prefixes
/// readers of the origin want discovered, mapped onto the session's scope.
pub(crate) struct Interests {
	pub(super) shared: kio::Shared<SendCell<OriginState>>,
	pub(super) id: u64,
	pub(super) queue: kio::Queue<InterestChange>,
}

impl Interests {
	/// The next change, or `None` once the origin closed.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn poll_next(&self, waiter: &kio::Waiter) -> Poll<Option<InterestChange>> {
		Poll::Ready(ready!(self.queue.poll_pop(waiter)).ok())
	}
}

impl Drop for Interests {
	fn drop(&mut self) {
		// Only the table's copy of the queue goes here; the changes still queued drop with
		// this handle's, after the lock is released, since each may hold a snapshot.
		self.shared.lock().listeners.retain(|listener| listener.id != self.id);
	}
}

/// One change to what a session asks its peer about; see [`Interests`].
#[cfg_attr(
	not(feature = "async"),
	expect(dead_code, reason = "only async sessions consume discovery changes")
)]
pub(crate) struct InterestChange {
	/// The prefix, relative to the session's root.
	pub prefix: Path,
	/// Whether readers now want the prefix discovered, or no longer do.
	pub wanted: bool,
	/// Set when wanted: holds the readers under the prefix short of synced from
	/// the moment they asked, until the request the session opens for it
	/// delivers the peer's initial set, or the session drops it unasked.
	pub snapshot: Option<Snapshot>,
}

/// What a registration adds to the subtree counts on its walk.
#[derive(Clone, Copy)]
pub(super) struct Below {
	cursors: usize,
	watches: usize,
	snapshots: usize,
	interests: usize,
	roots: usize,
}

impl Below {
	const NONE: Self = Self {
		cursors: 0,
		watches: 0,
		snapshots: 0,
		interests: 0,
		roots: 0,
	};
	const CURSOR: Self = Self {
		cursors: 1,
		..Self::NONE
	};
	pub(super) const WATCH: Self = Self {
		watches: 1,
		..Self::NONE
	};
	pub(super) const SNAPSHOT: Self = Self {
		snapshots: 1,
		..Self::NONE
	};
	pub(super) const INTEREST: Self = Self {
		interests: 1,
		..Self::NONE
	};
	const ROOT: Self = Self { roots: 1, ..Self::NONE };
}

impl RouteNode {
	/// Nothing here and nothing below: the node can be pruned.
	pub(super) fn is_empty(&self) -> bool {
		self.entries.is_empty()
			&& self.cursors.is_empty()
			&& self.watches.is_empty()
			&& self.snapshots.is_empty()
			&& self.interests == 0
			&& self.rooted.is_none()
			&& self.children.is_empty()
	}

	/// The node `parts` below this one, if the table has it.
	pub(super) fn find<'a>(&self, mut parts: impl Iterator<Item = &'a str>) -> Option<&Self> {
		match parts.next() {
			None => Some(self),
			Some(part) => self.children.get(part)?.find(parts),
		}
	}

	/// The node `parts` below this one, created along the way when missing.
	/// `below` is added to the subtree counts at every node on the walk.
	pub(super) fn reach<'a>(&mut self, mut parts: impl Iterator<Item = &'a str>, below: Below) -> &mut Self {
		self.cursors_below += below.cursors;
		self.watches_below += below.watches;
		self.snapshots_below += below.snapshots;
		self.interests_below += below.interests;
		self.roots_below += below.roots;
		match parts.next() {
			None => self,
			Some(part) => self.children.entry(part.to_string()).or_default().reach(parts, below),
		}
	}

	/// Run `f` on the node `parts` below this one, then prune every node the
	/// edit emptied. `below` is subtracted from the subtree counts at every node
	/// on the walk. `None` when the node does not exist, leaving the table as is.
	pub(super) fn edit<'a, R>(
		&mut self,
		mut parts: impl Iterator<Item = &'a str>,
		below: Below,
		f: impl FnOnce(&mut Self) -> R,
	) -> Option<R> {
		let result = match parts.next() {
			None => f(self),
			Some(part) => {
				let child = self.children.get_mut(part)?;
				let result = child.edit(parts, below, f)?;
				if child.is_empty() {
					self.children.remove(part);
				}
				result
			}
		};
		self.cursors_below -= below.cursors;
		self.watches_below -= below.watches;
		self.snapshots_below -= below.snapshots;
		self.interests_below -= below.interests;
		self.roots_below -= below.roots;
		Some(result)
	}

	/// Wake route watchers, and revoke only leases whose selected identity changed.
	fn poke(&self, routes: Option<&RouteTable>) {
		for (_, watch) in &self.watches {
			match watch {
				WatchProducer::Changes(watch) => {
					if let Ok(mut watched) = watch.write() {
						watched.generation += 1;
					}
				}
				WatchProducer::Selection(watch) => {
					if let Ok(mut selected) = watch.write() {
						let change = match routes {
							Some(routes) => selected.change(routes.best_route(
								&selected.path,
								Horizon::default(),
								&HashSet::new(),
								|entry| entry.via == selected.via,
							)),
							None => selected.current.is_some().then_some(Change::End),
						};
						// Only a change wakes the requests waiting on the selection.
						if let Some(change) = change {
							selected.apply(change);
						}
					}
				}
			}
		}
	}

	/// Wake only the watched subtrees covered by this route.
	fn poke_below(&self, routes: &RouteTable) {
		if self.watches_below == 0 {
			return;
		}
		self.poke(Some(routes));
		for child in self.children.values() {
			child.poke_below(routes);
		}
	}

	/// Visit this node and everything below it.
	pub(super) fn walk<'a>(&'a self, visit: &mut impl FnMut(&'a Self)) {
		visit(self);
		for child in self.children.values() {
			child.walk(visit);
		}
	}

	/// Collect the snapshots at this node and below, skipping subtrees with none.
	pub(super) fn collect_snapshots<'a>(&'a self, out: &mut Vec<&'a SnapshotEntry>) {
		if self.snapshots_below == 0 {
			return;
		}
		out.extend(&self.snapshots);
		for child in self.children.values() {
			child.collect_snapshots(out);
		}
	}

	/// Collect the cursor roots strictly beneath this node, skipping subtrees with none: the
	/// ones a route filed here ranks at. Lends the node's routes alongside, for a change to them.
	fn collect_roots<'a>(&'a mut self, out: &mut Vec<&'a mut Rooted>) -> &'a mut Entries {
		// Checked first, so a node with many children and no root beneath walks none of them.
		if self.roots_below != self.rooted.as_ref().map_or(0, |rooted| rooted.cursors) {
			Self::collect_child_roots(&mut self.children, out);
		}
		&mut self.entries
	}

	fn collect_child_roots<'a>(children: &'a mut HashMap<String, RouteNode>, out: &mut Vec<&'a mut Rooted>) {
		for child in children.values_mut() {
			if child.roots_below == 0 {
				continue;
			}
			let beneath = child.roots_below != child.rooted.as_ref().map_or(0, |rooted| rooted.cursors);
			out.extend(child.rooted.as_deref_mut());
			if beneath {
				Self::collect_child_roots(&mut child.children, out);
			}
		}
	}

	/// Collect the cursors at this node and below, skipping subtrees with none.
	fn collect_cursors(&self, out: &mut Vec<ConsumerId>) {
		if self.cursors_below == 0 {
			return;
		}
		out.extend(&self.cursors);
		for child in self.children.values() {
			child.collect_cursors(out);
		}
	}

	/// Collect the broadest interests strictly beneath this node, which sits at
	/// `at`: each one no other interest beneath this node covers.
	pub(super) fn collect_interests(&self, at: &Path, out: &mut Vec<Path>) {
		for (part, child) in &self.children {
			if child.interests_below == 0 {
				continue;
			}
			let path = at.rejoin(&Path::new(part).expect("a segment of a path fits"));
			match child.interests > 0 {
				true => out.push(path),
				false => child.collect_interests(&path, out),
			}
		}
	}
}

impl RouteTable {
	/// The route a request for `path` resolves to: the most specific claim covering it, then
	/// the first eligible serving one in [`route_order`]. Ranked as a cursor presenting `path`
	/// at its root ranks it ([`Self::best_at_root`]), so a peer stacking claims at `path` costs
	/// work only in those ranked above the winner. A most specific tier with nothing serving
	/// `path` still shadows what is broader, and resolves to nothing.
	///
	/// An identity demoted at `path` ([`Self::demoted_at`]) ranks behind every other there.
	pub(super) fn best_route(
		&self,
		path: &Path,
		horizon: Horizon,
		excluded: &HashSet<u64>,
		only: impl Fn(&RouteEntry) -> bool,
	) -> Option<&RouteEntry> {
		let own = horizon.node == NodeFilter::Own;
		let best = |admit: &dyn Fn(&Identity) -> bool| {
			let visible = |_: &Entries, entry: &RouteEntry| {
				entry.live()
					&& entry.authorizes(path)
					&& horizon.admits(entry)
					&& !excluded.contains(&entry.id)
					&& admit(&entry.identity)
					&& only(entry)
			};
			(self.best_at_root(path, own, visible)).filter(|entry| entry.serves(path))
		};
		Self::demoting(&self.demoted_at(path, horizon.node), best)
	}

	/// Whether a peer's request for `path`, which found no route, asked a broadcast published here
	/// above `path` that has no such path, so its refusal is final.
	///
	/// The peer is told a claim on everything beneath the broadcast, even one from a handle
	/// limited to exact paths. A more specific route serving `path`, even one `horizon` hides from
	/// the peer, is what it should ask instead; a claim no more specific never takes over.
	pub(super) fn absent(&self, path: &Path, horizon: Horizon, identity: Option<&Identity>) -> bool {
		let live = self.covering(path).filter(|entry| entry.live());
		let asked = (live.clone())
			.filter(|entry| entry.source.is_some() && entry.prefix != *path && horizon.admits(entry))
			.filter(|entry| identity.is_none_or(|identity| *identity == entry.identity))
			.map(RouteEntry::specificity)
			.max();
		asked.is_some_and(|asked| {
			!(live.clone()).any(|entry| entry.specificity() > asked && entry.serves(path) && entry.authorizes(path))
		})
	}

	/// Whether `entry`, at `path`, is a route a judge of `serving` may watch as its rival, through
	/// those of `horizons` that admit it: another identity's route a probe costs no payload
	/// through ([`RouteEntry::probeable`]), the one its identity serves the path through. Only routes
	/// announced at the path itself, the tier of a winner the judge serves
	/// ([`RouteEntry::specificity`]): a claim covering it from above answers on demand, so asking
	/// one, even a tier-mate of a winning claim such as another worker's of the same pool, would
	/// start a job. An application's claim at the path itself would too
	/// ([`RouteEntry::answers_on_demand`]).
	fn rival_of<'a>(
		&'a self,
		path: &Path,
		horizons: &[Horizon],
		serving: &Identity,
		entry: &'a RouteEntry,
		showings: &mut HashMap<&'a Identity, Showing<'a>>,
	) -> Option<Rival> {
		let depth = path.parts().count();
		let visible = |_: &Entries, entry: &RouteEntry| {
			entry.live()
				&& entry.authorizes(path)
				&& entry.serves(path)
				&& entry.specificity() == depth
				&& horizons.iter().any(|horizon| horizon.admits(entry))
				&& entry.identity != *serving
				&& entry.probeable()
				&& !entry.answers_on_demand()
		};
		let eligible = entry.prefix == *path && visible(self.node(path)?, entry);
		(eligible && wins(entry, self.nodes(path), &visible, showings)).then(|| Rival {
			route: entry.id,
			identity: entry.identity.clone(),
			horizons: (horizons.iter())
				.filter(|horizon| horizon.admits(entry))
				.copied()
				.collect(),
		})
	}

	/// The rival a judge of `serving` at `path` watches through `route`, if that still is one: a
	/// lookup, so a judge pays nothing for the other routes at the path changing, and a route
	/// superseded by a newer epoch of its identity is no rival.
	pub(super) fn rival_at(&self, path: &Path, horizons: &[Horizon], serving: &Identity, route: u64) -> Option<Rival> {
		let entry = self.node(path)?.get(route)?;
		self.rival_of(path, horizons, serving, entry, &mut HashMap::new())
	}

	/// The route of `identity` a judge of `serving` at `path` may watch as its rival, its best
	/// one there, if it has one: a lookup among that identity's own routes, taken when a pass
	/// reaches it.
	pub(super) fn rival(
		&self,
		path: &Path,
		horizons: &[Horizon],
		serving: &Identity,
		identity: &Identity,
	) -> Option<Rival> {
		let entries = self.node(path)?;
		let mut showings = HashMap::new();
		(entries.of(identity))
			.filter_map(|entry| {
				let rival = self.rival_of(path, horizons, serving, entry, &mut showings)?;
				Some((Entries::ranking(entry)?, rival))
			})
			.min_by(|(a, _), (b, _)| a.cmp(b))
			.map(|(_, rival)| rival)
	}

	/// The other identities at `path` a judge of `serving` may watch as its rival, best first and
	/// those a verdict demoted there last: the members of a pass. One walk of the path's own
	/// ranking, taken only once a pass ends.
	pub(super) fn rival_identities(&self, path: &Path, horizons: &[Horizon], serving: &Identity) -> VecDeque<Identity> {
		let Some(entries) = self.node(path) else {
			return VecDeque::new();
		};
		let own = horizons.iter().all(|horizon| horizon.node == NodeFilter::Own);
		let mut showings = HashMap::new();
		let mut seen = HashSet::new();
		let mut identities: Vec<Identity> = Vec::new();
		for entry in entries.ordered(own) {
			if seen.contains(&entry.identity) || self.rival_of(path, horizons, serving, entry, &mut showings).is_none()
			{
				continue;
			}
			seen.insert(&entry.identity);
			identities.push(entry.identity.clone());
		}
		let demoted = self.demoted_at(path, NodeFilter::Any);
		identities.sort_by_key(|identity| demoted.iter().any(|(silent, _)| *silent == identity));
		identities.into()
	}

	/// The verdicts in force at `path` for a reader of `node`'s routes, as (silent, live): each
	/// identity proven silent there, and the furthest replacement down its chain of verdicts that
	/// still has an available route announced at the path itself, past any in between that cannot
	/// reach it for now. One with none in reach is suspended, not forgotten. Only a reader of every
	/// node's routes ranks by them: this node's own claims and a request naming a claim's node rank
	/// as the route layer does, which demotes nothing.
	pub(super) fn demoted_at(&self, path: &Path, node: NodeFilter) -> Vec<(&Identity, &Identity)> {
		if self.demoted.is_empty() || node != NodeFilter::Any {
			return Vec::new();
		}
		let Some(demotions) = self.demoted.get(path) else {
			return Vec::new();
		};
		(demotions.iter())
			.filter_map(|demotion| {
				let mut live = &demotion.live;
				let mut reached = self.exact(path, live, true).then_some(live);
				// Each verdict demotes the identity its live one replaced no more, so the chain ends.
				for _ in 0..demotions.len() {
					let Some(next) = demotions.iter().find(|next| next.silent == *live) else {
						break;
					};
					live = &next.live;
					if self.exact(path, live, true) {
						reached = Some(live);
					}
				}
				Some((&demotion.silent, reached?))
			})
			.collect()
	}

	/// What `best` picks among the routes of the identities it admits, past the `demotions` in
	/// force: a winner proven silent gives way to the identity proven live in its place, down a
	/// chain of verdicts, or failing that to the best identity no verdict demoted, or stands
	/// when nothing else serves.
	pub(super) fn demoting<'a>(
		demotions: &[(&Identity, &Identity)],
		best: impl Fn(&dyn Fn(&Identity) -> bool) -> Option<&'a RouteEntry>,
	) -> Option<&'a RouteEntry> {
		let winner = best(&|_| true)?;
		let mut replacement = &winner.identity;
		// Each verdict demotes the identity its live one replaced no more, so the chain ends.
		for _ in 0..demotions.len() {
			match demotions.iter().find(|(silent, _)| *silent == replacement) {
				Some((_, live)) => replacement = live,
				None => break,
			}
		}
		if *replacement == winner.identity {
			return Some(winner);
		}
		let silent = |identity: &Identity| demotions.iter().any(|(silent, _)| *silent == identity);
		best(&|identity| identity == replacement)
			.or_else(|| best(&|identity| !silent(identity)))
			.or(Some(winner))
	}

	/// Whether a live route of `identity` announced at `path` itself, the tier a judge serves and
	/// watches, stands there, and when `available`, can reach it. A claim covering the path from
	/// above answers on demand, so it neither keeps a verdict nor proves anything.
	pub(super) fn exact(&self, path: &Path, identity: &Identity, available: bool) -> bool {
		let depth = path.parts().count();
		(self.node(path).into_iter().flat_map(Entries::iter)).any(|entry| {
			entry.identity == *identity
				&& entry.live()
				&& entry.specificity() == depth
				&& (!available || entry.available)
		})
	}

	/// Forget the demotions naming `identity` at `path`, once no live route of it announced there
	/// itself remains: a demoted identity that announces again ranks as any other, and one
	/// demoted for an identity that left serves again, unless that one was demoted in turn, when
	/// it gives way to its own replacement instead: an identity proven silent stays out while the
	/// chain still ends in one proven live. A verdict binds the two identities' routes at the path
	/// itself, so a route anywhere else changes none.
	fn undemote(&mut self, path: &Path, identity: &Identity) {
		let names = |demotion: &Demotion| demotion.silent == *identity || demotion.live == *identity;
		if !self
			.demoted
			.get(path)
			.is_some_and(|demotions| demotions.iter().any(names))
			|| self.exact(path, identity, false)
		{
			return;
		}
		self.reconciled = true;
		let Some(demotions) = self.demoted.get_mut(path) else {
			return;
		};
		let onward = (demotions.iter())
			.find(|demotion| demotion.silent == *identity)
			.map(|demotion| demotion.live.clone());
		demotions.retain_mut(|demotion| {
			if demotion.silent == *identity {
				return false;
			}
			if demotion.live != *identity {
				return true;
			}
			match &onward {
				Some(onward) if *onward != demotion.silent => {
					demotion.live = onward.clone();
					true
				}
				_ => false,
			}
		});
		if demotions.is_empty() {
			self.demoted.remove(path);
		}
	}

	/// Forget the verdicts that proved `identity` silent at `prefix`, when a live route of it with
	/// `specificity` announced at that path itself announces an `epoch` past the one it was proven
	/// silent at: its publisher restarted, so it is heard afresh. Verdicts naming it live, those for an
	/// alternate route at the same epoch, and a claim covering the path from above, whose epochs
	/// are its own, leave them standing.
	fn reheard(&mut self, prefix: &Path, identity: &Identity, epoch: u64, specificity: usize) {
		if specificity != prefix.parts().count() {
			return;
		}
		let Some(demotions) = self.demoted.get_mut(prefix) else {
			return;
		};
		let stale = |demotion: &Demotion| demotion.silent == *identity && demotion.epoch < epoch;
		if !demotions.iter().any(stale) {
			return;
		}
		demotions.retain(|demotion| !stale(demotion));
		self.reconciled = true;
		if demotions.is_empty() {
			self.demoted.remove(prefix);
		}
	}

	/// [`Self::best_route`] among the routes of `identity` alone: what a request pinned to it,
	/// or a front sticking to it, resolves to. Reads only that identity's routes at each node
	/// covering `path`, however many others a peer stacks there.
	///
	/// Judged as [`Self::best_at_root`] judges one identity: its epochs and closest ways across
	/// every filing, then the most specific claim and [`route_order`].
	pub(super) fn best_of(
		&self,
		path: &Path,
		horizon: Horizon,
		excluded: &HashSet<u64>,
		identity: &Identity,
	) -> Option<&RouteEntry> {
		let visible = |entry: &&RouteEntry| {
			entry.live() && entry.authorizes(path) && horizon.admits(entry) && !excluded.contains(&entry.id)
		};
		let candidates = (self.nodes(path).flat_map(|entries| entries.of(identity))).filter(visible);
		let epochs = Epochs::of(candidates.clone());
		let closest = Closest::of(candidates.clone().filter(|entry| !epochs.superseded(entry)));
		(candidates.filter(|entry| !epochs.superseded(entry) && !closest.standby(entry)))
			.min_by_key(|entry| {
				(
					Reverse(entry.specificity()),
					!entry.serves(path),
					route_order(path, entry),
				)
			})
			.filter(|entry| entry.serves(path))
	}

	/// Every route of `identity` [`Self::best_route`] would choose among were it the only one,
	/// best first: the most specific tier's serving routes at their newest epoch. Reads only that
	/// identity's routes, however many others a peer stacks at the path.
	pub(super) fn ranked(
		&self,
		path: &Path,
		horizon: Horizon,
		excluded: &HashSet<u64>,
		identity: &Identity,
	) -> Vec<&RouteEntry> {
		let (above, at) = self.split(path);
		let candidates = (above.iter().copied().chain(at).enumerate())
			.flat_map(|(depth, node)| {
				(node.entries.of(identity))
					.map(move |entry| (depth.saturating_sub(usize::from(entry.lane.above)), entry))
			})
			.filter(|(_, entry)| entry.live())
			.filter(|(_, entry)| entry.authorizes(path))
			.filter(|(_, entry)| horizon.admits(entry))
			.filter(|(_, entry)| !excluded.contains(&entry.id));
		let Some(specificity) = candidates.clone().map(|(specific, _)| specific).max() else {
			return Vec::new();
		};
		let tier = (candidates.filter(|(specific, _)| *specific == specificity)).map(|(_, entry)| entry);
		let epochs = Epochs::of(tier.clone());
		let mut ranked: Vec<&RouteEntry> = (tier.filter(|entry| entry.serves(path)))
			.filter(|entry| !epochs.superseded(entry))
			.collect();
		ranked.sort_by_cached_key(|entry| route_order(path, entry));
		ranked
	}

	/// The nodes above `path` and the node at it, as far as the table has them.
	/// The entries of those nodes are exactly the routes covering `path`.
	pub(super) fn split(&self, path: &Path) -> (Vec<&RouteNode>, Option<&RouteNode>) {
		let mut above = Vec::new();
		let mut node = &self.root;
		for part in path.parts() {
			above.push(node);
			match node.children.get(part) {
				Some(child) => node = child,
				None => return (above, None),
			}
		}
		(above, Some(node))
	}

	/// The routes covering `path`: those announced at it and at every prefix of it.
	pub(super) fn covering(&self, path: &Path) -> impl Iterator<Item = &RouteEntry> + Clone {
		self.nodes(path).flat_map(Entries::iter)
	}

	/// The routes announced at `path` and at each prefix of it, the root's first.
	pub(super) fn nodes(&self, path: &Path) -> impl Iterator<Item = &Entries> + Clone {
		// Walked lazily rather than through [`Self::split`], which allocates: the
		// announce sync asks this per cursor presenting a prefix as its root.
		let mut parts = path.parts();
		let mut next = Some(&self.root);
		std::iter::from_fn(move || {
			let node = next?;
			next = parts.next().and_then(|part| node.children.get(part));
			Some(&node.entries)
		})
	}

	/// The route a cursor presents at its own `root`, among the routes covering it that
	/// `visible` admits (given each route's own node), which must admit only live ones: the
	/// most specific claim, then the first eligible one in [`route_order`] resolving `root`,
	/// wherever each claim of that tier is filed, so the stream advertises what a request for
	/// `root` resolves to. One that cannot serve `root`, such as a broadcast published above it,
	/// still shadows broader claims but ranks behind every tier-mate that can. Only
	/// `node.is_none()` routes are walked at `root` when `own`.
	///
	/// The routes filed at `root` are walked in its node's ranking, which orders them as a
	/// request for `root` does, and those filed above it in the front a cursor rooted there keeps
	/// ([`Rooted`]), so a peer stacking claims costs work only in those ranked ahead of the
	/// winner. Past that front, or at a root no cursor registered with [`Self::add_root`], the
	/// routes above are scanned and ranked instead. Epochs and closest ways are judged across
	/// both, since a claim filed at `root` but shown above it is in the same tier, and the same
	/// claim, as one filed where it is shown.
	pub(super) fn best_at_root<'a>(
		&'a self,
		root: &Path,
		own: bool,
		visible: impl Fn(&Entries, &RouteEntry) -> bool,
	) -> Option<&'a RouteEntry> {
		let visible = &visible;
		let mut showings = HashMap::new();
		let mut judge = |entries: &Entries, entry: &'a RouteEntry| {
			visible(entries, entry) && wins(entry, self.nodes(root), visible, &mut showings)
		};
		let at = self.root.find(root.parts());
		let rooted = at.and_then(|node| node.rooted.as_deref());
		let front =
			(rooted.into_iter().flat_map(|rooted| &rooted.ranked)).find_map(|((_, _, (_, _, Reverse(id))), depth)| {
				let entries = self.ancestors(root).nth(*depth)?;
				let entry = entries.get(*id)?;
				judge(entries, entry).then_some(entry)
			});
		let best_above = match front {
			Some(entry) => Some(entry),
			// The winner, if any, ranks past the front, or no cursor keeps one here.
			None if rooted.is_none_or(|rooted| rooted.unranked > 0) => {
				let above = (self.ancestors(root))
					.flat_map(|entries| entries.iter().map(move |entry| (entries, entry)))
					.filter(|(_, entry)| entry.live());
				// A one-off request usually needs just the leader's visibility check. A
				// registered front has already rejected it. Past a losing leader, take the
				// linear minimum, skipping hidden and superseded routes before hashing.
				let first = if rooted.is_none() {
					above.clone().min_by_key(|(_, entry)| Rooted::key(root, entry))
				} else {
					None
				};
				match first {
					Some((entries, entry)) if judge(entries, entry) => Some(entry),
					_ => above
						.filter(|(entries, entry)| judge(entries, entry))
						.map(|(_, entry)| entry)
						.min_by_key(|entry| Rooted::key(root, entry)),
				}
			}
			None => None,
		};
		let best_at = at.and_then(|node| {
			let entries = &node.entries;
			entries.ordered(own).find(|entry| judge(entries, entry))
		});
		best_above
			.into_iter()
			.chain(best_at)
			.min_by_key(|entry| Rooted::key(root, entry))
	}

	/// The routes filed above `root`, shallowest first. Walked lazily rather than through
	/// [`Self::split`], which allocates: the announce sync asks this per cursor presenting a
	/// prefix as its root.
	pub(super) fn ancestors<'b>(&'b self, root: &Path) -> impl Iterator<Item = &'b Entries> + Clone {
		let mut parts = root.parts();
		let mut next = Some(&self.root);
		std::iter::from_fn(move || {
			let node = next?;
			next = node.children.get(parts.next()?);
			Some(&node.entries)
		})
	}

	/// Whether the live route `id` still covers `path`.
	pub(super) fn covers(&self, path: &Path, id: u64) -> bool {
		self.covering(path).any(|entry| entry.id == id && entry.live())
	}

	/// The routes announced exactly at `prefix`, indexed.
	pub(super) fn node(&self, prefix: &Path) -> Option<&Entries> {
		self.root.find(prefix.parts()).map(|node| &node.entries)
	}

	/// The node at `prefix`, for a change in place.
	fn node_mut(&mut self, prefix: &Path) -> Option<&mut RouteNode> {
		let mut node = &mut self.root;
		for part in prefix.parts() {
			node = node.children.get_mut(part)?;
		}
		Some(node)
	}

	/// Every route in the table, for the teardown.
	pub(super) fn entries(&self) -> impl Iterator<Item = &RouteEntry> {
		let mut nodes = Vec::new();
		self.root.walk(&mut |node| nodes.push(node));
		nodes.into_iter().flat_map(|node| node.entries.iter())
	}

	/// Add a route at its prefix, creating the nodes down to it.
	pub(super) fn insert(&mut self, entry: RouteEntry) {
		// A route announcing a newer epoch of an identity proven silent, its publisher restarted,
		// lifts the verdict even while an older route of it lingers.
		let reheard = (!self.demoted.is_empty() && entry.live()).then(|| {
			(
				entry.prefix.clone(),
				entry.identity.clone(),
				entry.epoch,
				entry.specificity(),
			)
		});
		self.len += 1;
		if !entry.exact.is_whole() {
			self.limited.add(&entry.identity);
		}
		if entry.live() {
			self.limited.record(&entry.identity, &entry.prefix, self.len);
		}
		let mut roots = Vec::new();
		let entries = (self.root.reach(entry.prefix.parts(), Below::NONE)).collect_roots(&mut roots);
		if !roots.is_empty() {
			let depth = entry.prefix.parts().count();
			for rooted in roots {
				rooted.insert(depth, &entry);
			}
		}
		entries.insert(entry);
		if let Some((prefix, identity, epoch, specificity)) = reheard {
			self.reheard(&prefix, &identity, epoch, specificity);
		}
	}

	/// Rank afresh the fronts that `roots` drained.
	fn refill(&mut self, roots: Vec<Path>) {
		for root in roots {
			let Some(node) = self.root.find(root.parts()) else {
				continue;
			};
			let cursors = node.rooted.as_ref().map_or(0, |rooted| rooted.cursors);
			let rooted = Rooted::rank(self, &root, cursors);
			if let Some(node) = self.node_mut(&root) {
				node.rooted = Some(Box::new(rooted));
			}
		}
	}

	/// The route `id` announced at `prefix`.
	pub(super) fn entry(&self, prefix: &Path, id: u64) -> Option<&RouteEntry> {
		self.node(prefix)?.get(id)
	}

	/// Change the route `id` announced at `prefix` in place, re-ranking it at the cursor roots
	/// beneath.
	pub(super) fn edit<R>(&mut self, prefix: &Path, id: u64, f: impl FnOnce(&mut RouteEntry) -> R) -> Option<R> {
		if self.demoted.is_empty() {
			return self.edit_entry(prefix, id, f);
		}
		let live = |table: &Self| {
			(table.node(prefix).and_then(|entries| entries.get(id)))
				.filter(|entry| entry.live())
				.map(|entry| (entry.identity.clone(), entry.epoch, entry.specificity()))
		};
		let before = live(self);
		let result = self.edit_entry(prefix, id, f)?;
		let after = live(self);
		// A route withdrawn, gone stale, moved to another identity, or announced from above in
		// place leaves its identity's verdicts as a removal would.
		if let Some((identity, _, specificity)) = &before
			&& after
				.as_ref()
				.is_none_or(|(now, _, then)| now != identity || then != specificity)
		{
			self.undemote(prefix, identity);
		}
		// One announcing, or announcing again, a newer epoch than its identity was proven silent
		// at, its publisher restarted, is heard afresh.
		if let Some((identity, epoch, specificity)) = after {
			self.reheard(prefix, &identity, epoch, specificity);
		}
		Some(result)
	}

	/// [`Self::edit_ranked`], recording what moves what an identity limited to exact paths serves:
	/// the route going live or not, taking another identity, or an Above that starts or stops
	/// limiting it to its own path.
	fn edit_entry<R>(&mut self, prefix: &Path, id: u64, f: impl FnOnce(&mut RouteEntry) -> R) -> Option<R> {
		if self.limited.is_empty() {
			return self.edit_ranked(prefix, id, f);
		}
		let judged = |table: &Self| {
			let entry = table.entry(prefix, id)?;
			let limited = !entry.exact.is_whole();
			Some((
				entry.identity.clone(),
				limited,
				entry.live().then(|| entry.serves_only_its_prefix()),
			))
		};
		let before = judged(self)?;
		let result = self.edit_ranked(prefix, id, f)?;
		let after = judged(self)?;
		if before != after {
			// Recorded while still counted, so the identity's last limited route is too.
			self.limited.record(&before.0, prefix, self.len);
			if before.1 && before.0 != after.0 {
				self.limited.remove(&before.0);
				self.limited.add(&after.0);
			}
			if before.0 != after.0 {
				self.limited.record(&after.0, prefix, self.len);
			}
		}
		Some(result)
	}

	fn edit_ranked<R>(&mut self, prefix: &Path, id: u64, f: impl FnOnce(&mut RouteEntry) -> R) -> Option<R> {
		let mut roots = Vec::new();
		let entries = self.node_mut(prefix)?.collect_roots(&mut roots);
		if roots.is_empty() {
			return entries.edit(id, f);
		}
		let depth = prefix.parts().count();
		for rooted in &mut roots {
			rooted.remove(depth, entries.get(id)?);
		}
		let result = entries.edit(id, f)?;
		let entry = entries.get(id)?;
		for rooted in &mut roots {
			rooted.insert(depth, entry);
		}
		let drained = (roots.into_iter().filter(|rooted| rooted.drained()))
			.map(|rooted| rooted.root.clone())
			.collect();
		self.refill(drained);
		Some(result)
	}

	/// Take the route `id` out of `prefix`, pruning the nodes it leaves empty.
	pub(super) fn remove(&mut self, prefix: &Path, id: u64) -> Option<RouteEntry> {
		let mut drained = Vec::new();
		let entry = self
			.root
			.edit(prefix.parts(), Below::NONE, |node| {
				let mut roots = Vec::new();
				let entry = node.collect_roots(&mut roots).remove(id)?;
				if !roots.is_empty() {
					let depth = prefix.parts().count();
					for rooted in roots {
						rooted.remove(depth, &entry);
						if rooted.drained() {
							drained.push(rooted.root.clone());
						}
					}
				}
				Some(entry)
			})
			.flatten();
		if !drained.is_empty() {
			self.refill(drained);
		}
		if let Some(entry) = &entry {
			self.len -= 1;
			if entry.live() {
				self.limited.record(&entry.identity, &entry.prefix, self.len);
			}
			if !entry.exact.is_whole() {
				self.limited.remove(&entry.identity);
			}
			self.undemote(&entry.prefix, &entry.identity);
		}
		entry
	}

	/// Count a cursor rooted at the absolute `root`, ranking the routes above it for its root
	/// row when it is the first there.
	pub(super) fn add_root(&mut self, root: &Path) {
		let ranked = match self.root.find(root.parts()).is_some_and(|node| node.rooted.is_some()) {
			true => None,
			false => Some(Rooted::rank(self, root, 0)),
		};
		let node = self.root.reach(root.parts(), Below::ROOT);
		if let Some(ranked) = ranked {
			node.rooted = Some(Box::new(ranked));
		}
		if let Some(rooted) = node.rooted.as_mut() {
			rooted.cursors += 1;
		}
	}

	/// Undo one [`Self::add_root`] of `root`.
	pub(super) fn remove_root(&mut self, root: &Path) {
		self.root.edit(root.parts(), Below::ROOT, |node| {
			if let Some(rooted) = node.rooted.as_mut() {
				rooted.cursors -= 1;
				if rooted.cursors == 0 {
					node.rooted = None;
				}
			}
		});
	}

	/// Hang a cursor at one of its heads, counting it down the walk.
	pub(super) fn add_cursor(&mut self, head: &Path, id: ConsumerId) {
		self.root.reach(head.parts(), Below::CURSOR).cursors.push(id);
	}

	/// Take a cursor off one of its heads, pruning the nodes it leaves empty. Only
	/// ever called for a head the cursor was added at, or the counts drift.
	pub(super) fn remove_cursor(&mut self, head: &Path, id: ConsumerId) {
		self.root.edit(head.parts(), Below::CURSOR, |node| {
			node.cursors.retain(|cursor| *cursor != id)
		});
	}

	/// Register a watch on the routes covering `path`; see [`Watch`].
	pub(super) fn add_watch(&mut self, path: &Path, id: u64) -> kio::Consumer<Watched> {
		let producer = kio::Producer::<Watched>::default();
		let consumer = producer.consume();
		self.root
			.reach(path.parts(), Below::WATCH)
			.watches
			.push((id, WatchProducer::Changes(producer)));
		consumer
	}

	/// Take a watch off its path, pruning the nodes it leaves empty. Only ever
	/// called for a path the watch was added at, or the counts drift.
	fn remove_watch(&mut self, path: &Path, id: u64) {
		self.root.edit(path.parts(), Below::WATCH, |node| {
			node.watches.retain(|(watch, _)| *watch != id)
		});
	}

	/// Whether an interest strictly above `path` covers it.
	pub(super) fn interest_above(&self, path: &Path) -> bool {
		let mut node = &self.root;
		for part in path.parts() {
			if node.interests > 0 {
				return true;
			}
			match node.children.get(part) {
				Some(child) => node = child,
				None => return false,
			}
		}
		false
	}

	/// The interests at `path` or, failing that, the broadest beneath it: what a
	/// session joining now asks about under `path`.
	pub(super) fn interests_from(&self, path: &Path) -> Vec<Path> {
		let Some(node) = self.root.find(path.parts()) else {
			return Vec::new();
		};
		if node.interests > 0 {
			return vec![path.clone()];
		}
		let mut out = Vec::new();
		node.collect_interests(path, &mut out);
		out
	}

	/// Wake the watches of every path a route at `prefix` covers.
	pub(super) fn poke_below(&self, prefix: &Path) {
		if let (_, Some(node)) = self.split(prefix) {
			node.poke_below(self);
		}
	}

	/// Wake every watch: the origin is tearing down.
	pub(super) fn poke_all(&self) {
		self.root.walk(&mut |node| node.poke(None));
	}

	/// The cursors a route at `prefix` can present on: a cursor sees a route
	/// only when one of its heads is on the walk down to the prefix or somewhere
	/// beneath it, so those are the only cursors visited.
	pub(super) fn cursors_touching(&self, prefix: &Path) -> Vec<ConsumerId> {
		let (above, at) = self.split(prefix);
		let mut cursors: Vec<ConsumerId> = above.iter().flat_map(|node| node.cursors.iter().copied()).collect();
		if let Some(node) = at {
			node.collect_cursors(&mut cursors);
		}
		// A cursor with several heads can be reached more than once.
		cursors.sort_unstable();
		cursors.dedup();
		cursors
	}
}

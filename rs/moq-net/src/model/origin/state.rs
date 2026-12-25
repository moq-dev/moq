//! Shared origin state coordinating the route table, cursors, fronts, and judges.

use super::*;

/// What changed at a prefix for [`OriginState::sync_changed`].
pub(super) enum Changed<'a> {
	/// Anything: every cursor looks again.
	Any,
	/// Only the route with this id arrived.
	Added(u64),
	/// Only this route left.
	Removed(&'a RouteEntry),
}

/// The origin's shared state: the route table, the announce cursors observing
/// it, and the remotely-served fronts.
///
/// Carried in a [`kio::Shared`], so producers, consumers, and handlers work
/// under one lock. Broadcasts published here are route table entries like the
/// routes announced from elsewhere; this holds everything that serves a path.
pub(super) struct OriginState {
	// See [`Config::update_hold`]. No `Default`: every origin takes it from its
	// config, so no path silently disables the hold.
	pub(super) update_hold: Duration,

	// The announced routes, keyed by prefix. The table holds one entry per live
	// advertisement, not one per broadcast consumer.
	pub(super) routes: RouteTable,
	#[cfg(feature = "_relay")]
	pub(super) changes: Option<stats::Changes>,
	// RouteInfo ids.
	pub(super) next_route: u64,
	pub(super) next_watch: u64,
	next_snapshot: u64,

	// The registered announce cursors, each with its own coalescing buffer. Each
	// also hangs in the route table at its heads, which is how an announcement
	// finds the cursors it can present on.
	pub(super) cursors: HashMap<ConsumerId, TableCursor>,

	// The remotely-served fronts; see [`FrontKey`]. Each is a broadcast whose
	// watcher task materializes it from the best covering route and switches it
	// between routes, so a route change is invisible to subscribers. Weak, so a
	// front dies with its watcher and a later request re-creates it.
	pub(super) fronts: WeakCache<FrontKey, RemoteFront>,

	// Peers that withdrew a prefix while routes there still passed through them,
	// which are stale. See [`Claim::withdrawn`].
	pub(super) withdrawn: HashMap<Path, HashSet<Hop>>,

	// Set when the origin's driver dropped: new requests fail with `Closed`
	// immediately and handlers observe the end instead of parking forever.
	pub(super) closed: bool,

	// The sessions asking their peer about only what readers here want
	// discovered; see [`Interests`].
	pub(super) listeners: Vec<Listener>,
	pub(super) next_listener: u64,

	// The route layer node this origin's lite-07 sessions share, and the feeder the
	// driver owns; see [`Consumer::route_node`]. Weak, since the feeder's cursors hold
	// this state.
	pub(super) route_node: Option<(crate::route::Node, std::sync::Weak<std::sync::Mutex<OwnClaims>>)>,

	// Whether each front's read payload tracks keep a standby; see [`Config::standby`].
	pub(super) standby: bool,

	// The judge of each identity at each path, which the fronts serving it share while any
	// lives; see [`crate::model::rival`]. Weak, so the judge ends with the last of them.
	pub(super) judges: HashMap<(Path, Identity), kio::Weak<Probes>>,
}

impl OriginState {
	pub(super) fn new(update_hold: Duration, standby: bool) -> Self {
		Self {
			standby,
			update_hold,
			routes: RouteTable::default(),
			#[cfg(feature = "_relay")]
			changes: None,
			next_route: 0,
			next_watch: 0,
			next_snapshot: 0,
			cursors: HashMap::new(),
			fronts: WeakCache::default(),
			withdrawn: HashMap::new(),
			closed: false,
			listeners: Vec::new(),
			next_listener: 0,
			route_node: None,
			judges: HashMap::new(),
		}
	}

	/// Whether a peer in `hops` withdrew `prefix`.
	pub(super) fn withdrawn_through(&self, prefix: &Path, hops: &Hops) -> bool {
		if self.withdrawn.is_empty() {
			return false;
		}
		self.withdrawn
			.get(prefix)
			.is_some_and(|peers| hops.iter().any(|hop| peers.contains(hop)))
	}

	/// Retire every other copy at its prefix of the claim `entry` follows: the same
	/// identity and showing ([`Lane::lifecycle`]), whichever forwarding node claims it and at
	/// any epoch, since a copy another claimant announced again, or one whose session has yet
	/// to take a newer epoch, would otherwise be left as the fallback. See [`Claim::retire`].
	///
	/// Returns whether it retired any copy (one not retired already, live or not).
	pub(super) fn retire_copies(&mut self, entry: &RouteEntry) -> bool {
		if entry.node.is_none() {
			return false;
		}
		let Some(entries) = self.routes.node(&entry.prefix) else {
			return false;
		};
		let copies: Vec<u64> = (entries.of(&entry.identity))
			.filter(|other| other.node.is_some() && other.lane.lifecycle == entry.lane.lifecycle && !other.retired)
			.map(|other| other.id)
			.collect();
		for id in &copies {
			self.routes.edit(&entry.prefix, *id, |other| other.retired = true);
		}
		!copies.is_empty()
	}

	/// Recompute which entries at `prefix` are stale after the withdrawal through `peer`
	/// began or ended: only the routes whose chain passes through it can change.
	pub(super) fn restale(&mut self, prefix: &Path, peer: Hop) {
		let peers = self.withdrawn.get(prefix);
		let Some(entries) = self.routes.node(prefix) else {
			return;
		};
		let mut changed = false;
		for id in entries.through(&peer) {
			let next_route = &mut self.next_route;
			self.routes.edit(prefix, id, |entry| {
				let stale = peers.is_some_and(|peers| entry.hops.iter().any(|hop| peers.contains(hop)));
				if entry.stale != stale {
					entry.stale = stale;
					changed = true;
					// Back in contention, it ranks as newly arrived.
					if entry.live() {
						entry.since = *next_route;
						*next_route += 1;
					}
				}
			});
		}
		if changed {
			self.sync_route(prefix, Gone::End);
		}
	}

	/// A route at `prefix` was announced or restarted with `hops`. When its sender,
	/// the chain's last hop, had withdrawn the prefix, routes through it are live
	/// once more.
	pub(super) fn reannounced(&mut self, prefix: &Path, hops: &Hops) {
		if let Some(sender) = hops.iter().last()
			&& self.withdrawn.get_mut(prefix).is_some_and(|peers| peers.remove(sender))
		{
			self.restale(prefix, *sender);
			self.prune_withdrawn(prefix);
		}
	}

	/// Forget the withdrawals at `prefix` that no longer hide a route.
	pub(super) fn prune_withdrawn(&mut self, prefix: &Path) {
		if self.withdrawn.is_empty() {
			return;
		}
		let Some(peers) = self.withdrawn.get_mut(prefix) else {
			return;
		};
		let entries = self.routes.node(prefix);
		peers.retain(|peer| entries.is_some_and(|entries| entries.hops.contains_key(peer)));
		if peers.is_empty() {
			self.withdrawn.remove(prefix);
		}
	}

	/// Re-deliver the best route at every presented prefix `prefix` maps to, on
	/// every cursor it can present on. Called after an entry covering `prefix`
	/// was added, updated, or removed.
	pub(super) fn sync_route(&mut self, prefix: &Path, gone: Gone) {
		self.sync_changed(prefix, gone, Changed::Any);
	}

	/// [`Self::sync_route`] after `changed`, when given, was the only route at `prefix` to
	/// arrive or leave: a cursor that cannot see it ranks nothing differently, since a route
	/// it cannot see neither wins nor supersedes, so it is skipped. A peer stacking claims
	/// at a path its own session's cursors never show then costs those cursors nothing.
	pub(super) fn sync_changed(&mut self, prefix: &Path, gone: Gone, changed: Changed<'_>) {
		#[cfg(feature = "_relay")]
		if let Some(changes) = &self.changes {
			changes.notify();
		}
		let reconciled = std::mem::take(&mut self.routes.reconciled);
		// Split borrows: the recompute reads `routes` while mutating a cursor.
		let routes = &self.routes;
		let (changed_entry, added, left) = match changed {
			Changed::Any => (None, false, None),
			Changed::Added(id) => (routes.entry(prefix, id), true, None),
			Changed::Removed(entry) => (Some(entry), false, Some(entry.id)),
		};
		let dominance_changed = changed_entry.is_some_and(|entry| {
			entry.node.is_some()
				&& routes
					.node(prefix)
					.is_some_and(|entries| entries.dominance_affected_by(entry, added))
		});
		// A verdict falls back past a live identity a cursor cannot see to one it can, so a route it
		// cannot see may still move what it lists at the verdict's path, as may one lifting the
		// last. A verdict binds routes filed at its path itself, so only a change there can.
		let demoted_here = reconciled || routes.demoted.contains_key(prefix);
		for id in routes.cursors_touching(prefix) {
			let Some(cursor) = self.cursors.get_mut(&id) else {
				continue;
			};
			let unseen = !(dominance_changed && cursor.horizon.node == NodeFilter::Own)
				&& !demoted_here
				&& changed_entry.is_some_and(|changed| !cursor.visible(changed));
			// The entry that left is asked about once more just above, and never again.
			if let Some(left) = left {
				let shared = cursor
					.shared
					.get_mut()
					.unwrap_or_else(std::sync::PoisonError::into_inner);
				shared.remove(&(left, false));
				shared.remove(&(left, true));
			}
			if unseen {
				continue;
			}
			if let Some(presented) = cursor.presented(prefix) {
				// A cursor root can collapse several covering prefixes into one; any other
				// presentation is of this exact prefix, whose ranking the table keeps.
				Self::sync_cursor(routes, cursor, &presented, gone);
			}
		}
		// The fronts and requesters under the prefix re-select from the table.
		routes.poke_below(prefix);
	}

	/// Demote `silent` at `path`, which a front proved delivers nothing there while `live`
	/// advances: an unpinned request and every cursor but those feeding this node's own claims
	/// rank it behind every other identity at the path for as long as `live` has an available
	/// route announced at the path itself, so a follower moves to `live` as it would to any other
	/// winner. Proof that `live` went silent in turn lifts it, as does either's last route at the
	/// path itself leaving, or `silent` announcing a newer epoch there, its publisher restarted;
	/// nothing else does, readers leaving included, so it never takes the path back while `live`
	/// delivers. `live` is demoted no more.
	pub(super) fn demote(&mut self, path: &Path, silent: Identity, live: Identity) {
		// A verdict binds the two identities' routes at the path itself, which a judge serves and
		// watches; one that left since proves nothing.
		if !self.routes.exact(path, &silent, false) || !self.routes.exact(path, &live, false) {
			return;
		}
		let depth = path.parts().count();
		let epoch = (self.routes.node(path).into_iter().flat_map(Entries::iter))
			.filter(|entry| entry.identity == silent && entry.live() && entry.specificity() == depth)
			.map(|entry| entry.epoch)
			.max()
			.unwrap_or(0);
		let demotions = self.routes.demoted.entry(path.clone()).or_default();
		demotions.retain(|demotion| demotion.silent != live && demotion.silent != silent);
		demotions.push(Demotion { silent, live, epoch });
		self.sync_route(path, Gone::End);
	}

	/// Start a [`Snapshot`] at the absolute `prefix` for the routes arriving on `link`.
	pub(super) fn snapshot(
		&mut self,
		shared: &kio::Shared<SendCell<OriginState>>,
		prefix: Path,
		link: Link,
		landing: &Landing,
	) -> Snapshot {
		// A prefix past the depth limit can carry no route, so nothing waits on it.
		if crate::path::wire_depth(&prefix) > Path::MAX_PARTS || self.closed {
			return Snapshot::landed();
		}
		landing.add();
		let id = self.next_snapshot;
		self.next_snapshot += 1;
		self.add_snapshot(
			&prefix,
			SnapshotEntry {
				id,
				link,
				prefix: prefix.clone(),
			},
		);
		Snapshot {
			shared: Some(shared.clone()),
			prefix,
			id,
			landing: landing.clone(),
		}
	}

	/// Count the absolute `head` as a prefix readers want discovered, telling the
	/// listeners when that changes the covering set.
	pub(super) fn add_interest(&mut self, shared: &kio::Shared<SendCell<OriginState>>, head: &Path) {
		let node = self.routes.root.reach(head.parts(), Below::INTEREST);
		node.interests += 1;
		if node.interests > 1 || self.listeners.is_empty() {
			return;
		}
		let mut narrower = Vec::new();
		node.collect_interests(head, &mut narrower);
		if self.routes.interest_above(head) {
			return;
		}
		// Asked for before the narrower ones it covers are let go, so nothing retracts.
		self.emit(shared, head, true);
		for prefix in narrower {
			self.emit(shared, &prefix, false);
		}
	}

	/// Undo one [`Self::add_interest`] of `head`.
	pub(super) fn remove_interest(&mut self, shared: &kio::Shared<SendCell<OriginState>>, head: &Path) {
		let listening = !self.listeners.is_empty();
		let narrower = self.routes.root.edit(head.parts(), Below::INTEREST, |node| {
			node.interests -= 1;
			(node.interests == 0 && listening).then(|| {
				let mut narrower = Vec::new();
				node.collect_interests(head, &mut narrower);
				narrower
			})
		});
		let Some(Some(narrower)) = narrower else {
			return;
		};
		if self.routes.interest_above(head) {
			return;
		}
		for prefix in narrower {
			self.emit(shared, &prefix, true);
		}
		self.emit(shared, head, false);
	}

	/// Tell every listener the covering set of interests gained or lost the
	/// absolute `prefix`.
	fn emit(&mut self, shared: &kio::Shared<SendCell<OriginState>>, prefix: &Path, wanted: bool) {
		let mut changes = Vec::new();
		for listener in &self.listeners {
			for relative in listener.asks(prefix) {
				// A head too long to root covers no path, so nothing reads it.
				let Ok(absolute) = listener.root.join(&relative) else {
					continue;
				};
				changes.push((
					listener.queue.clone(),
					absolute,
					relative,
					listener.link,
					listener.landing.clone(),
				));
			}
		}
		for (queue, absolute, prefix, link, landing) in changes {
			let snapshot = wanted.then(|| self.snapshot(shared, absolute, link, &landing));
			// A listener still registered has an open queue, except after the teardown,
			// whose snapshots are landed: dropping a refused one never takes this lock.
			let _ = queue.try_push(InterestChange {
				prefix,
				wanted,
				snapshot,
			});
		}
	}

	/// Register a [`Watch`] on the routes covering `path`.
	pub(super) fn watch(&mut self, shared: &kio::Shared<SendCell<OriginState>>, path: &Path) -> Watch {
		let id = self.next_watch;
		self.next_watch += 1;
		let signal = self.routes.add_watch(path, id);
		Watch {
			shared: shared.clone(),
			path: path.clone(),
			id,
			signal,
		}
	}

	/// Recompute the best visible route presenting at `presented` (relative) for
	/// one cursor and deliver the change, if any.
	fn sync_cursor(routes: &RouteTable, cursor: &mut TableCursor, presented: &Path, gone: Gone) {
		// The entries presenting here are the ones announced at the absolute
		// prefix, or, for the cursor's own root, at the root and every prefix
		// above it (all of which present as the empty path). Among them, the most
		// specific claim wins outright, its tier ranked wherever each claim is filed,
		// so the metadata a cursor advertises matches what a request through it resolves.
		let own = cursor.horizon.node == NodeFilter::Own;
		let absolute = match presented.is_empty() {
			true => cursor.root.clone(),
			false => cursor.root.rejoin(presented),
		};
		let best = match presented.is_empty() {
			// Resolved as a request resolves it, demotions included.
			true if cursor.lookup => {
				let visible = |entry: &RouteEntry| cursor.visible(entry);
				routes.best_route(&cursor.root, cursor.horizon, &HashSet::new(), visible)
			}
			root => {
				let ranks_above = root && cursor.ranks_above();
				let best = |admit: &dyn Fn(&Identity) -> bool| {
					let visible = |entries: &Entries, entry: &RouteEntry| {
						cursor.visible(entry)
							&& entry.permits(&absolute)
							&& !(own && entries.has_legacy_transit() && entries.dominated(entry))
							&& admit(&entry.identity)
					};
					match ranks_above {
						true => routes.best_at_root(&absolute, own, visible),
						false => (routes.node(&absolute))
							.and_then(|entries| entries.best(own, |entry| visible(entries, entry))),
					}
				};
				RouteTable::demoting(&routes.demoted_at(&absolute, cursor.horizon.node), best)
			}
		};

		// A scope can file distinct announcements at the same prefix. Losing that overlap
		// doesn't withdraw the broader claim. A restart at the same announced prefix still
		// ends the old run so its readers can drain it.
		let displaced_current = own
			&& cursor.current.get(presented).is_some_and(|last| {
				best.is_none_or(|winner| winner.identity != last.identity)
					&& routes.node(&last.prefix).is_some_and(|entries| {
						entries.of(&last.identity).any(|entry| {
							cursor.visible(entry)
								&& entry.permits(&absolute)
								&& (entries.dominated(entry) || best.is_some_and(|winner| winner.below != entry.below))
						})
					})
			});
		let gone = if displaced_current { Gone::Offline } else { gone };

		cursor.update(presented, best, gone);
	}

	/// Register a cursor and replay the current best route per presented prefix.
	pub(super) fn register_cursor(
		&mut self,
		shared: &kio::Shared<SendCell<OriginState>>,
		id: ConsumerId,
		mut cursor: TableCursor,
	) {
		// First, so the snapshots a session takes for these interests hold the cursor
		// unsynced from the start, through the scan below.
		if cursor.interested {
			for head in &cursor.heads {
				self.add_interest(shared, head);
			}
		}

		// Before the replay, which ranks the cursor's root row from it.
		if cursor.ranks_above() {
			self.routes.add_root(&cursor.root);
		}

		// The routes a cursor can see sit on the walk down to one of its heads or
		// somewhere beneath it, so only those subtrees are replayed.
		let mut presented: BTreeSet<Path> = BTreeSet::new();
		for head in &cursor.heads {
			let (above, at) = self.routes.split(head);
			let mut nodes = above;
			if let Some(node) = at {
				node.walk(&mut |node| nodes.push(node));
			}
			for entry in nodes.into_iter().flat_map(|node| node.entries.iter()) {
				if let Some(p) = cursor.presented(&entry.prefix) {
					presented.insert(p);
				}
			}
		}
		for p in &presented {
			Self::sync_cursor(&self.routes, &mut cursor, p, Gone::End);
		}
		for head in &cursor.heads {
			self.routes.add_cursor(head, id);
		}

		// The snapshots in flight it can see sit where its routes would, each counted once.
		let mut snapshots = Vec::new();
		for head in &cursor.heads {
			let (above, at) = self.routes.split(head);
			snapshots.extend(above.into_iter().flat_map(|node| node.snapshots.iter()));
			if let Some(node) = at {
				node.collect_snapshots(&mut snapshots);
			}
		}
		snapshots.retain(|snapshot| cursor.awaits(snapshot));
		snapshots.sort_unstable_by_key(|snapshot| snapshot.id);
		snapshots.dedup_by_key(|snapshot| snapshot.id);
		if !snapshots.is_empty() {
			cursor
				.state
				.read()
				.waiting
				.fetch_add(snapshots.len(), Ordering::Relaxed);
		}

		self.cursors.insert(id, cursor);
	}

	/// Hold every cursor `snapshot` can present on unsynced until it lands.
	fn add_snapshot(&mut self, prefix: &Path, snapshot: SnapshotEntry) {
		for id in self.routes.cursors_touching(prefix) {
			if let Some(cursor) = self.cursors.get(&id)
				&& cursor.awaits(&snapshot)
			{
				cursor.state.read().waiting.fetch_add(1, Ordering::Relaxed);
			}
		}
		self.routes
			.root
			.reach(prefix.parts(), Below::SNAPSHOT)
			.snapshots
			.push(snapshot);
	}

	/// The snapshot `id` at `prefix` landed: release the cursors it held.
	pub(super) fn remove_snapshot(&mut self, prefix: &Path, id: u64) {
		let removed = self.routes.root.edit(prefix.parts(), Below::SNAPSHOT, |node| {
			let index = node.snapshots.iter().position(|snapshot| snapshot.id == id)?;
			Some(node.snapshots.swap_remove(index))
		});
		let Some(Some(snapshot)) = removed else {
			return;
		};
		for id in self.routes.cursors_touching(prefix) {
			let Some(cursor) = self.cursors.get(&id).filter(|cursor| cursor.awaits(&snapshot)) else {
				continue;
			};
			// Only the last landing changes what a synced waiter sees, so only it takes the
			// write guard and wakes. It zeroes the count and owes the queue in one critical
			// section, so no poll sees nothing waiting before the owed set is in. The table
			// lock keeps the count from moving between the two guards.
			{
				let state = cursor.state.read();
				if state.waiting.load(Ordering::Relaxed) > 1 {
					state.waiting.fetch_sub(1, Ordering::Relaxed);
					continue;
				}
			}
			match cursor.state.write() {
				Ok(mut state) => {
					state.waiting.store(0, Ordering::Relaxed);
					state.owe();
				}
				Err(state) => state.waiting.store(0, Ordering::Relaxed),
			}
		}
	}

	/// The best served route covering `path` (absolute) for a requester seeing
	/// `horizon`, skipping the `excluded` entry ids.
	///
	/// The most specific claim wins outright, so a narrow advertise-only
	/// announcement shadows a broad served one: requests under it resolve
	/// unroutable instead of being routed around it. A claim's specificity is its own
	/// prefix, wherever it is filed (see [`RouteEntry::specificity`]), and the claims of
	/// the winning tier rank together: the best served one by [`route_order`].
	///
	/// Only announced routes are candidates: an unannounced broadcast serves
	/// nobody, and does not shadow anything either. Routes `excluded` for the
	/// front's path are skipped. The hash tie-break is keyed on `path`, so
	/// equal-cost advertisers of one prefix share its paths. A broadcast
	/// published on this origin competes on cost like any other route and wins a
	/// tie. Only entries passing `only` are candidates at all, so the rest neither
	/// win nor shadow.
	pub(super) fn best_route(
		&self,
		path: &Path,
		horizon: Horizon,
		excluded: &HashSet<u64>,
		only: impl Fn(&RouteEntry) -> bool,
	) -> Option<&RouteEntry> {
		self.routes.best_route(path, horizon, excluded, only)
	}

	/// Whether `identity` still serves `path` as a request would resolve it now: the winning
	/// route carries it, or, for a request `pinned` to it, a route of its own remains. The
	/// rule [`Consumer::lookup`] resolves by.
	pub(super) fn still_serves(&self, path: &Path, horizon: Horizon, identity: &Identity, pinned: bool) -> bool {
		let Some(best) = self.best_route(path, horizon, &HashSet::new(), |_| true) else {
			return false;
		};
		if best.identity == *identity {
			return true;
		}
		pinned
			&& (self.routes)
				.best_of(path, horizon, &HashSet::new(), identity)
				.is_some()
	}
}

/// One-shot result of a dynamic broadcast request.
///
/// Stays `None` until a handler [`serve`](Request::serve)s (yielding the served
/// broadcast) or [`reject`](Request::reject)s (yielding an error). The producer is
/// dropped right after writing, closing the channel; kio checks the value before the closed
/// flag, so an awaiting requester still observes the final result.
#[derive(Default)]
pub(super) struct PendingBroadcast {
	pub(super) resolved: Option<Result<broadcast::Consumer, Error>>,
}

/// A front's verdict, which its requesters wait on: the identity it resolved, or the
/// error that ended it unresolved. A request joins the front only while that identity
/// still wins at the epoch the front serves, or before then, while the identity it
/// selected does. Each requester holds the front's broadcast from the moment it joins, so
/// this carries no handle that would keep the front held.
pub(super) enum PendingFront {
	/// Selected under the table lock so a requester never joins a beaten route.
	Selected(Incarnation),
	Serving(Incarnation),
	/// Existing requesters still get the last answer, but nobody can join between sources.
	Detached(Incarnation),
	Failed {
		error: Error,
		refused: bool,
	},
}

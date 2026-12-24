use super::*;

/// Why a reader gives up a group.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Stale {
	/// Past the reader's own budget, which a wider one may overturn.
	Budget,
	/// Past the track's max age, the publisher's, which no wider budget overturns.
	MaxAge,
}

/// One poll's view of how far this subscription may drift: the clamped budget and the
/// live edge to measure a candidate group against. Resolved once, then applied to every
/// group that poll considers.
#[derive(Clone)]
pub(super) struct Drift {
	/// The budget the reader asked for, before the track's max age clamps it. Only this tells
	/// a finite reader from an unlimited one, so what lies below the cache's floor is judged
	/// by it: see [`TrackState::cache_floor`].
	pub(super) asked: Budget,
	/// [`Self::asked`], clamped to [`Self::bound`]: how long a superseded group stays fresh.
	pub(super) budget: Budget,
	/// The budget to name when a publisher limit clamps what the reader can deliver.
	pub(super) naming: Option<Budget>,
	/// The track's max age bound, which no widening passes: a verdict at it is final.
	pub(super) bound: Option<Duration>,
	pub(super) edge: Edge,
	/// The groups this reader reads; see [`Coverage`].
	pub(super) coverage: Coverage,
}

/// The groups a reader reads, and the exclusive end it stops at, or `None` before its ranges
/// resolve.
pub(in super::super) type Coverage = Option<(Cover, Option<u64>)>;

/// Whether a reader judging under `budget` with `coverage` is settled by `hole` over a run
/// from `start`. Any hole but a received stale one settles every reader. A stale verdict
/// holds for a reader no wider than the budget it was judged under that reads every group
/// above the run's start: its own successor and edge are then no older than those the
/// verdict was judged against, since a group's verdict looks only above it. An uncapped
/// reader reads them past the live edge; a capped one only when the upstream judged within
/// that very cap, else the verdict may rest on groups above the cap it never sees. Any other
/// reader treats the run as unknown, and fills it on a request of its own: the upstream
/// subscription never delivers a group it dropped.
pub(in super::super) fn settles(budget: &Budget, coverage: &Coverage, start: u64, hole: &Hole) -> bool {
	let Some(stale) = hole.stale_budget() else {
		return true;
	};
	// A reader whose budget varies by group is held to its widest.
	let budget = match budget.is_uniform() {
		true => budget.at(start),
		false => budget.widest(),
	};
	let Some((groups, cap)) = coverage else {
		return false;
	};
	let cap = bound(groups, *cap);
	if cap.is_some() && hole.stale_cap() != cap {
		return false;
	}
	let Some(above) = start.checked_add(1) else {
		return budget <= stale;
	};
	// Whether the reader reads every group of `run`, an exclusive end of `u64::MAX` past the
	// live edge.
	let reads = |run: ops::Range<u64>| {
		let open = run.end == u64::MAX;
		if cap.is_some_and(|cap| open || run.end > cap) {
			return false;
		}
		groups.first(run.start, run.start).is_some_and(|held| match open {
			true => *held.end() == u64::MAX,
			false => *held.end() >= run.end - 1,
		})
	};
	// Nothing above the run within the cap: the upstream judged it from no more.
	let end = cap.unwrap_or(u64::MAX);
	budget <= stale && (above >= end || reads(above..end))
}

/// Where `hole` over `run` starts settling a reader judging under `budget` with `coverage`:
/// the run's start, or else the start of one of the reader's ranges inside it, that piece
/// judged as a run of its own, since the keys below it lie outside what the reader reads.
/// `None` when no part of it settles the reader; see [`settles`].
pub(super) fn settled_from(budget: &Budget, coverage: &Coverage, run: &ops::Range<u64>, hole: &Hole) -> Option<u64> {
	if settles(budget, coverage, run.start, hole) {
		return Some(run.start);
	}
	let (groups, _) = coverage.as_ref()?;
	(groups.runs(run.start.saturating_add(1)))
		.map(|held| *held.start())
		.take_while(|start| *start < run.end)
		.find(|start| settles(budget, coverage, *start, hole))
}

/// The exclusive end a reader of `groups` stops at: its own `cap`, or where its ranges end,
/// whichever is lower, `None` when it reads on past the live edge.
pub(super) fn bound(groups: &Cover, cap: Option<u64>) -> Option<u64> {
	let ends = groups.highest().and_then(|top| top.checked_add(1));
	match (cap, ends) {
		(Some(cap), Some(ends)) => Some(cap.min(ends)),
		(cap, ends) => cap.or(ends),
	}
}

/// The starts at which a received stale run settles a reader whose coverage grew from `old`
/// to `new` under the same budget and did not before, or `None` inside for none: `None` when
/// the coverage changed other than by growing. See [`settles`]: an uncapped reader is
/// settled by a run whose next key the open run of its groups holds, and that run's start
/// only falls as the groups grow; a capped reader's groups growing may settle runs anywhere
/// below its cap, so that is a rescan.
pub(super) fn settling(old: &Coverage, new: &Coverage) -> Option<Option<ops::Range<u64>>> {
	let ((old, old_cap), (new, cap)) = match (old, new) {
		(None, None) => return Some(None),
		(Some(old), Some(new)) => (old, new),
		_ => return None,
	};
	let (old_cap, cap) = (bound(old, *old_cap), bound(new, *cap));
	if old_cap != cap || !old.gained(new, 0, u64::MAX).is_empty() {
		return None;
	}
	if cap.is_some() {
		return new.gained(old, 0, u64::MAX).is_empty().then_some(None);
	}
	// The lowest start settled: the one just below the open run, or only the last key.
	let settled = |groups: &Cover| groups.open_from().map_or(u64::MAX, |start| start.saturating_sub(1));
	let run = settled(new)..settled(old);
	Some((!run.is_empty()).then_some(run))
}

impl Drift {
	/// The runs of `keys` below the cache's floor for this reader, lowest first: past judging
	/// across the gap a resumed feed left, whatever the cache holds there. Key by key, since a
	/// history range beside a live join still reads below it; see [`TrackState::cache_floor`].
	pub(super) fn below_floor(&self, state: &TrackState, keys: ops::Range<u64>) -> Vec<ops::Range<u64>> {
		let Some(floor) = state.data.upstream.live_floor.filter(|floor| keys.start < *floor) else {
			return Vec::new();
		};
		(self.asked.runs(keys.start..keys.end.min(floor)).into_iter())
			.filter(|(run, budget)| run.start < state.cache_floor(*budget))
			.map(|(run, _)| run)
			.collect()
	}

	/// The rest of `keys`, cut where the budget changes, each stretch with its budget.
	pub(super) fn judged(&self, state: &TrackState, keys: ops::Range<u64>) -> Vec<(ops::Range<u64>, Duration)> {
		let below = self.below_floor(state, keys.clone());
		if below.is_empty() || keys.is_empty() {
			return self.budget.runs(keys);
		}
		let mut judged = RangeSet::from_iter([keys]);
		for run in below {
			judged.remove(run);
		}
		judged.iter().flat_map(|run| self.budget.runs(run.clone())).collect()
	}

	pub(super) fn named(&self, key: u64) -> Duration {
		self.naming.as_ref().unwrap_or(&self.budget).at(key)
	}

	/// The budget to name for group `key`, given up for `stale`: one past the track's max age
	/// names at least that bound, so the verdict settles every reader, however wide.
	pub(super) fn named_for(&self, key: u64, stale: Stale) -> Duration {
		let named = self.named(key);
		match (stale, self.bound) {
			(Stale::MaxAge, Some(bound)) => named.max(bound),
			_ => named,
		}
	}

	/// Whether `hole`, over a run from `start`, settles this reader; see [`settles`].
	pub(super) fn settles(&self, start: u64, hole: &Hole) -> bool {
		settles(&self.budget, &self.coverage, start, hole)
	}
}

/// Keeps one handed-out group tied to the subscription whose cursor selected it.
pub(super) struct GroupExpiry {
	pub(super) reading: Reading,
	pub(super) subscription: kio::Consumer<demand::Prefs>,
	/// The groups whose landing above supersedes this one.
	pub(super) successors: Successors,
	pub(super) key: u64,
	pub(super) superseded: Superseded,
}

/// The groups a [`GroupExpiry`] measures drift within.
pub(super) enum Successors {
	/// What the cursor that handed the group out can be served; see [`Cursor::published`].
	Cursor(kio::Consumer<Published>),
	/// The group moved onto another copy: the logical reader's window, below its local cap.
	/// Not the cursor's, which a route switch capped at the boundary, nor the new copy's own,
	/// which starts there. Indexed on whichever copy it is judged on.
	Reader(Arc<Live>),
}

/// Keeps one fetched group tied to the publisher's max age.
pub(super) struct FetchExpiry {
	pub(super) reading: Reading,
	pub(super) key: u64,
	pub(super) priority: i8,
	pub(super) superseded: Superseded,
}

/// The track demand a handed-out group holds for its readers, and the frames they take,
/// until one of them reads the group's end: from then on the track owes it nothing.
pub(super) struct Reading {
	held: Mutex<Option<Active>>,
	// A replacement may come through a nested front. It needs the demand, but
	// only the cache that delivered the group can judge it, while that copy lives.
	source: Option<kio::ConsumerPassive<TrackState>>,
	cache: Arc<cache::Track>,
}

impl Reading {
	pub(super) fn new(track: kio::Consumer<TrackState>, cache: Arc<cache::Track>) -> Self {
		Self {
			source: Some(track.passive()),
			cache,
			held: Mutex::new(Some(Backend::Cached(track))),
		}
	}

	/// The same hold on the copy a reader moved to, unless the group already ended.
	fn moved(&self, replacement: &super::super::resume::Replacement) -> Self {
		let held = self.held.lock().unwrap_or_else(PoisonError::into_inner).is_some();
		replacement.copy.with_backend(|track| {
			let cache = replacement.group.source().clone();
			let source = match track {
				Some(Backend::Cached(copy)) => Some(copy.clone()),
				Some(Backend::Routed(_)) | None => cache.track().map(|copy| copy.passive().consume_passive()),
			};
			Self {
				held: Mutex::new(track.filter(|_| held).map(|track| track.join(None).0)),
				source,
				cache,
			}
		})
	}

	/// A group with nothing above it cannot expire. Park before taking the track lock.
	fn watch_landing(&self, key: u64, waiter: &kio::Waiter) -> Option<&Self> {
		self.cache.wakes().watch_landing(key, waiter).then_some(self)
	}

	/// Judge under the publisher's bound, but name a publisher expiry by the reader's
	/// budget since the group is gone for every wider budget too.
	fn expired(
		&self,
		key: u64,
		servable: &Servable,
		budget: Duration,
		superseded: &Superseded,
		waiter: &kio::Waiter,
	) -> group::Verdict {
		let judge = |state: &TrackState| {
			let judged = clamp_max_delay(budget, state.max_age_bound());
			match state.poll_judged(key, servable, judged, Some(superseded), waiter) {
				group::Verdict::Fresh(lapses) => group::Verdict::Fresh(lapses),
				group::Verdict::Stale(_) => group::Verdict::Stale(state.stale_name(budget)),
			}
		};
		match &self.source {
			Some(copy) => judge(&copy.read()),
			// A nested front can hand out finished history after producer upgrades stop.
			None => self.cache.read_track(judge).unwrap_or(group::Verdict::Fresh(None)),
		}
	}

	pub(super) fn release(&self) {
		let track = self.held.lock().unwrap_or_else(PoisonError::into_inner).take();
		// Dropped outside the lock: the last reader leaving wakes the track's watchers.
		drop(track);
	}
}

/// The successor a handed-out group was last judged by, so the group stays judgeable once
/// the cache evicts both; see [`TrackState::superseded_at`]. Each reader keeps its own, so
/// the memory is bounded by the groups readers hold.
#[derive(Default)]
pub(super) struct Superseded(pub(super) Mutex<Option<Successor>>);

/// A successor, when it arrived, and whether it has since failed.
pub(super) struct Successor {
	pub(super) key: u64,
	pub(super) arrived: crate::clock::Instant,
	pub(super) fate: group::Fate,
}

impl group::Expiry for FetchExpiry {
	fn for_replacement(&self, replacement: &super::super::resume::Replacement) -> Arc<dyn group::Expiry> {
		Arc::new(Self {
			reading: self.reading.moved(replacement),
			key: self.key,
			priority: self.priority,
			superseded: Superseded::default(),
		})
	}

	fn asking(&self) -> Asking {
		Asking {
			priority: self.priority,
			order: Order::Ascending,
			max_age: std::time::Duration::MAX,
		}
	}

	fn ended(&self) {
		self.reading.release();
	}

	fn aged(&self, budget: Duration, _: Option<&super::super::resume::Recover>, waiter: &kio::Waiter) -> bool {
		let Some(copy) = self.reading.watch_landing(self.key, waiter) else {
			return false;
		};
		copy.expired(self.key, &Servable::ALL, budget, &self.superseded, waiter)
			.stale()
			.is_some()
	}

	fn judge(&self, recover: Option<&super::super::resume::Recover>, waiter: &kio::Waiter) -> group::Verdict {
		// Parked first, so a group landing above while this judges wakes it.
		let Some(copy) = self.reading.watch_landing(self.key, waiter) else {
			return group::Verdict::Fresh(None);
		};
		let route = recover.and_then(|recover| recover.poll_budget(waiter));
		let budget = route.map_or(Duration::MAX, |route| route.at(self.key));
		copy.expired(self.key, &Servable::ALL, budget, &self.superseded, waiter)
	}
}

impl group::Expiry for GroupExpiry {
	fn for_replacement(&self, replacement: &super::super::resume::Replacement) -> Arc<dyn group::Expiry> {
		Arc::new(Self {
			reading: self.reading.moved(replacement),
			subscription: self.subscription.clone(),
			successors: Successors::Reader(Arc::default()),
			key: self.key,
			superseded: Superseded::default(),
		})
	}

	fn asking(&self) -> Asking {
		let subscription = self.subscription.read();
		Asking {
			priority: subscription.policy().priority,
			order: subscription.policy().order,
			max_age: std::time::Duration::MAX,
		}
	}

	fn ended(&self) {
		self.reading.release();
	}

	/// As [`Self::judge`], under `budget` rather than the subscription's.
	fn aged(&self, budget: Duration, recover: Option<&super::super::resume::Recover>, waiter: &kio::Waiter) -> bool {
		let Some(copy) = self.reading.watch_landing(self.key, waiter) else {
			return false;
		};
		let servable = match &self.successors {
			Successors::Cursor(published) => {
				let mut servable = Servable::ALL;
				let _ = published.poll(waiter, |current| {
					servable = current.servable.clone();
					Poll::<()>::Pending
				});
				servable
			}
			Successors::Reader(live) => Servable::within(recover.and_then(|recover| recover.window(waiter)), live),
		};
		copy.expired(self.key, &servable, budget, &self.superseded, waiter)
			.stale()
			.is_some()
	}

	/// A group nothing ever landed above has no successor, so neither clock can convict it:
	/// that verdict, the common one at the live edge, takes neither the track's lock, the
	/// subscription's, nor a logical reader's. Nothing it skips parking on can move it until
	/// a group lands above, which wakes the read; a reader's preferences reach its copies
	/// without this poll, since every update mirrors them at once.
	fn judge(&self, recover: Option<&super::super::resume::Recover>, waiter: &kio::Waiter) -> group::Verdict {
		// Parked first, so a group landing above while this judges wakes it.
		let Some(copy) = self.reading.watch_landing(self.key, waiter) else {
			return group::Verdict::Fresh(None);
		};
		let mut budget = recover.and_then(|recover| recover.poll_budget(waiter));
		let mut servable = Servable::ALL;
		match &self.successors {
			Successors::Cursor(published) => {
				let _ = published.poll(waiter, |current| {
					servable = current.servable.clone();
					budget.get_or_insert_with(|| current.budget.clone());
					Poll::<()>::Pending
				});
			}
			// Without a reader, as for a nested front's, every group.
			Successors::Reader(live) => {
				servable = Servable::within(recover.and_then(|recover| recover.window(waiter)), live);
			}
		}
		// Without a window to place the ranges, the widest any of them gives.
		let budget = budget.unwrap_or_else(|| {
			let mut widest = Duration::default();
			let _ = self.subscription.poll(waiter, |subscription| {
				widest = subscription.widest();
				Poll::<()>::Pending
			});
			Budget::uniform(widest)
		});

		copy.expired(self.key, &servable, budget.at(self.key), &self.superseded, waiter)
	}
}

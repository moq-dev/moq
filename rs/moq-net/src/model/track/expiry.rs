use super::*;

/// Why a reader gives up a group.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Stale {
	/// Past the reader's own budget, which a wider one may overturn.
	Budget,
	/// Past the track's max age, the publisher's, which no wider budget overturns.
	MaxAge,
	/// Below the cache's floor, which only an unlimited budget reads below, whatever max age
	/// clamps it: see [`TrackState::cache_floor`].
	Floor,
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
	/// The groups the reader's verdicts rest on, `None` until its ranges are placed; see
	/// [`settles`].
	pub(super) judged: Option<Servable>,
}

/// Whether a reader judging under `budget` against the groups in `judged` is settled by `hole`
/// over `run`. Any hole but a received stale one settles every reader. A stale verdict holds for
/// a reader no wider than the budget it was judged under, whatever its ranges: it is judged
/// against every group above, as the upstream judged it, and any group landing since only ages
/// it further. A capped reader has yet to see the groups past its cap, so it settles only on a
/// verdict judged within that very cap, and one whose ranges are not placed yet, so `None`,
/// settles on none. Any other reader treats the run as unknown, and fills it on a request of its
/// own: the upstream subscription never delivers a group it dropped.
pub(in super::super) fn settles(budget: &Budget, judged: Option<Servable>, run: ops::Range<u64>, hole: &Hole) -> bool {
	let Some(stale) = hole.stale_budget() else {
		return true;
	};
	// Held to the widest over the run: see [`settled`] for the parts that settle on their own.
	budget.max_in(run) <= stale && judged.is_some_and(|judged| judged.end.is_none() || hole.stale_cap() == judged.end)
}

/// The parts of `run` that `hole` settles, lowest first: `run` whole, or cut where the reader's
/// budget changes, so history beside a live join never has the join ask again for what expired
/// under it. Everything folding, adopting, or asking past a drop cuts it here, so no part one of
/// them takes as settled goes unreported by another; see [`settles`].
pub(super) fn settled(
	budget: &Budget,
	judged: Option<Servable>,
	run: ops::Range<u64>,
	hole: &Hole,
) -> Vec<ops::Range<u64>> {
	if hole.stale_budget().is_none() {
		return vec![run];
	}
	let parts = budget.runs(run).into_iter().map(|(part, _)| part);
	parts
		.filter(|part| settles(budget, judged, part.clone(), hole))
		.collect()
}

/// The first part of `run`, which `hole` settles for a reader asking `asked`, that goes by one
/// name, with that name. A stale verdict past the track's max age `bound` settles a reader wider
/// than the budget it was judged under, perhaps another reader's, so it is named by what this one
/// asked, up to the local cache `ceiling` when that is the bound: see [`Drift::named_for`] and
/// [`TrackState::stale_name`], which name one judged here. Any other keeps its name, since nothing
/// proves the group gone for a wider reader.
pub(in super::super) fn named_settled(
	asked: &Budget,
	bound: Option<Duration>,
	ceiling: Option<Duration>,
	run: ops::Range<u64>,
	hole: &Hole,
) -> (ops::Range<u64>, Hole) {
	let Some(judged) = (hole.stale_budget()).filter(|judged| bound.is_some_and(|bound| *judged >= bound)) else {
		return (run, hole.clone());
	};
	let name = |budget| judged.max(clamp_max_delay(budget, ceiling));
	let (budget, mut cut) = asked.stretch(run.start);
	let named = name(budget);
	while let Some(at) = cut.filter(|at| *at < run.end) {
		let (budget, next) = asked.stretch(at);
		if name(budget) != named {
			return (run.start..at, hole.clone().named(named));
		}
		cut = next;
	}
	(run, hole.clone().named(named))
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

	/// The parts of `run` that `hole` settles for this reader; see [`settled`].
	pub(super) fn settled(&self, run: ops::Range<u64>, hole: &Hole) -> Vec<ops::Range<u64>> {
		settled(&self.budget, self.judged, run, hole)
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
	/// The group moved onto another copy: those below the logical reader's local cap, not the
	/// cursor's, which a route switch capped at the boundary.
	Reader,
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
	) -> Option<Duration> {
		let judge = |state: &TrackState| {
			let judged = clamp_max_delay(budget, state.max_age_bound());
			state
				.poll_drifted(key, servable, judged, Some(superseded), waiter)
				.then(|| state.stale_name(budget))
		};
		match &self.source {
			Some(copy) => judge(&copy.read()),
			// A nested front can hand out finished history after producer upgrades stop.
			None => self.cache.read_track(judge)?,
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
			.is_some()
	}

	fn is_expired(&self, recover: Option<&super::super::resume::Recover>, waiter: &kio::Waiter) -> Option<Duration> {
		// Parked first, so a group landing above while this judges wakes it.
		let copy = self.reading.watch_landing(self.key, waiter)?;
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
			successors: Successors::Reader,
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

	/// As [`Self::is_expired`], under `budget` rather than the subscription's.
	fn aged(&self, budget: Duration, recover: Option<&super::super::resume::Recover>, waiter: &kio::Waiter) -> bool {
		let Some(copy) = self.reading.watch_landing(self.key, waiter) else {
			return false;
		};
		let servable = match &self.successors {
			Successors::Cursor(published) => {
				let mut servable = Servable::ALL;
				let _ = published.poll(waiter, |current| {
					servable = current.servable;
					Poll::<()>::Pending
				});
				servable
			}
			Successors::Reader => Servable {
				end: recover.and_then(|recover| recover.cap(waiter)),
			},
		};
		copy.expired(self.key, &servable, budget, &self.superseded, waiter)
			.is_some()
	}

	/// A group nothing ever landed above has no successor, so neither clock can convict it:
	/// that verdict, the common one at the live edge, takes neither the track's lock, the
	/// subscription's, nor a logical reader's. Nothing it skips parking on can move it until
	/// a group lands above, which wakes the read; a reader's preferences reach its copies
	/// without this poll, since every update mirrors them at once.
	fn is_expired(&self, recover: Option<&super::super::resume::Recover>, waiter: &kio::Waiter) -> Option<Duration> {
		// Parked first, so a group landing above while this judges wakes it.
		let copy = self.reading.watch_landing(self.key, waiter)?;
		let mut budget = recover.and_then(|recover| recover.poll_budget(waiter));
		let mut servable = Servable::ALL;
		match &self.successors {
			Successors::Cursor(published) => {
				let _ = published.poll(waiter, |current| {
					servable = current.servable;
					budget.get_or_insert_with(|| current.budget.clone());
					Poll::<()>::Pending
				});
			}
			// Without a reader, as for a nested front's, every group.
			Successors::Reader => servable.end = recover.and_then(|recover| recover.cap(waiter)),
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

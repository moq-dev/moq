use super::*;
use std::sync::atomic::{AtomicBool, Ordering};

/// The group a poll's drift is measured against, identified well enough to tell it apart
/// from whatever may occupy its key by the time a candidate is judged.
#[derive(Clone)]
pub(super) struct Edge {
	/// This track's own edge, resolved lazily on first use and revalidated before it convicts anything.
	pub(super) presentation: WholeEdge,
	/// The whole track's edge, which the track's max age judges against where `servable`
	/// stops short; see [`TrackState::aged_past`].
	pub(super) whole: WholeEdge,
	/// What the edge was resolved within, so per-candidate reach lookups measure
	/// against the same servable window.
	pub(super) servable: Servable,
}

impl Edge {
	/// Resolve this edge's presentation group on `state`, caching the result for the rest of the poll.
	pub(super) fn presentation(&self, state: &TrackState) -> Option<PresentationEdge> {
		*self.presentation.0.get_or_init(|| state.live_edge(&self.servable))
	}
}

/// The whole track's edge, resolved on the first candidate that needs it, so one scan answers a
/// whole poll as [`TrackState::live_edge`] does, and a poll that never needs it walks no group
/// outside its window. A cache of the track, never what tells two edges apart.
#[derive(Clone, Default)]
pub(super) struct WholeEdge(pub(super) std::sync::OnceLock<Option<PresentationEdge>>);

impl PartialEq for WholeEdge {
	fn eq(&self, _: &Self) -> bool {
		true
	}
}

/// What a cursor's arrival walk reads: its window from the floor, below the cap. Holds a
/// snapshot of the window's cover, so taking it again after the window moves diffs the two
/// snapshots and costs what moved, not every run of the window.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct Admitted {
	/// The window's groups, `None` while a live join waits and every group is in it.
	pub(super) groups: Option<Cover>,
	pub(super) floor: u64,
	pub(super) cap: Option<u64>,
}

impl Admitted {
	pub(super) fn new(window: &Window, floor: u64, cap: Option<u64>) -> Self {
		Self {
			groups: window.groups().cloned(),
			floor,
			cap,
		}
	}

	/// Like [`Self::new`], also counting live joins still waiting on an upstream answer so
	/// pacing holds an arriving group even if it lands ahead of `SUBSCRIBE_START`.
	pub(super) fn pacing(window: &Window, floor: u64, cap: Option<u64>) -> Self {
		Self {
			groups: window.pacing_groups(),
			floor,
			cap,
		}
	}

	/// The last group admitted, `None` for none.
	pub(super) fn last(&self) -> Option<u64> {
		match self.cap {
			Some(cap) => cap.checked_sub(1).filter(|last| *last >= self.floor),
			None => Some(u64::MAX),
		}
	}

	/// The admitted runs reaching into `run`, clipped to it, lowest first.
	pub(super) fn overlapping(&self, run: ops::RangeInclusive<u64>) -> Vec<ops::RangeInclusive<u64>> {
		let Some(last) = self.last() else {
			return Vec::new();
		};
		let (lo, hi) = ((*run.start()).max(self.floor), (*run.end()).min(last));
		if lo > hi {
			return Vec::new();
		}
		match &self.groups {
			None => std::iter::once(lo..=hi).collect(),
			Some(groups) => groups
				.runs(lo)
				.take_while(|run| *run.start() <= hi)
				.map(|run| *run.start()..=(*run.end()).min(hi))
				.collect(),
		}
	}

	/// Every admitted run, lowest first.
	pub(super) fn runs(&self) -> Vec<ops::RangeInclusive<u64>> {
		self.overlapping(0..=u64::MAX)
	}

	/// What this admits and `old` doesn't within `lo..=hi`, when neither waits on a live
	/// join: `None` otherwise. Costs where the window, the floor, or the cap moved between
	/// them, never the runs that stayed.
	pub(super) fn gained(&self, old: &Self, lo: u64, hi: u64) -> Option<Vec<ops::RangeInclusive<u64>>> {
		let (groups, old_groups) = (self.groups.as_ref()?, old.groups.as_ref()?);
		let Some(last) = self.last() else {
			return Some(Vec::new());
		};
		let (lo, hi) = (lo.max(self.floor), hi.min(last));
		if lo > hi {
			return Some(Vec::new());
		}
		let mut moved: RangeInclusiveSet<u64> = groups.moved(old_groups).into_iter().collect();
		if self.floor != old.floor {
			moved.insert(self.floor.min(old.floor)..=self.floor.max(old.floor) - 1);
		}
		let old_last = old.last();
		match old_last {
			Some(old_last) if old_last != last => {
				moved.insert(old_last.min(last) + 1..=old_last.max(last));
			}
			Some(_) => {}
			// The old admitted nothing, so all of this is new.
			None => moved.insert(lo..=hi),
		}
		let mut gained = Vec::new();
		for span in moved.overlapping(lo..=hi) {
			for run in groups.within((*span.start()).max(lo), (*span.end()).min(hi)) {
				let (start, end) = (*run.start(), *run.end());
				// What lies outside the old bounds is new whatever its runs held.
				let inside = old_last.map(|old_last| (start.max(old.floor), end.min(old_last)));
				match inside.filter(|(from, to)| from <= to) {
					None => gained.push(run),
					Some((from, to)) => {
						if start < from {
							gained.push(start..=from - 1);
						}
						gained.extend(super::super::subscription::minus(from..=to, old_groups));
						if to < end {
							gained.push(to + 1..=end);
						}
					}
				}
			}
		}
		Some(gained)
	}
}

/// What a cursor asks its fills with, read only once it asks, since every probe that asks
/// nothing would otherwise take the subscription's lock for it. One read in key order
/// (`ordered`) takes groups oldest first whatever its subscription's order, so its fills serve
/// the oldest first: a fill waits for its reader to take each group before the next.
pub(super) fn asking(subscription: &Preferences, ordered: bool) -> miss::Asking {
	let subscription = subscription.read();
	miss::Asking {
		priority: subscription.policy().priority,
		order: match ordered {
			true => Order::Ascending,
			false => subscription.policy().order,
		},
		max_age: subscription.widest(),
	}
}

/// `runs`, lowest first, below the exclusive `cap`.
pub(super) fn below(runs: impl Iterator<Item = ops::RangeInclusive<u64>>, cap: Option<u64>) -> RangeInclusiveSet<u64> {
	let mut below = RangeInclusiveSet::new();
	let last = match cap {
		Some(end) => match end.checked_sub(1) {
			Some(last) => last,
			None => return below,
		},
		None => u64::MAX,
	};
	for run in runs {
		if *run.start() > last {
			break;
		}
		below.insert(*run.start()..=(*run.end()).min(last));
	}
	below
}

/// A cursor's [`Servable`] as the groups it handed out see it, derived from its two
/// inputs: the window, which a [`Control`] replacing the ranges republishes, and the cap,
/// which only the cursor moves. Each writer replaces its own input and derives the servable
/// under the same write, so neither can publish one cut from the other's stale input.
#[derive(Clone, PartialEq)]
pub(super) struct Published {
	/// The window's groups, resolved for `revision` of the ranges.
	pub(super) runs: Servable,
	/// The [`Preferences::ranges_revision`] `runs` were resolved for.
	pub(super) revision: u64,
	pub(super) cap: Option<u64>,
	/// `runs` below `cap`.
	pub(super) servable: Servable,
	/// How long each group stays worth delivering, as the window's ranges set it.
	pub(super) budget: Budget,
}

impl Published {
	pub(super) fn new(runs: Servable, budget: Budget, revision: u64, cap: Option<u64>) -> Self {
		let servable = runs.below(cap);
		Self {
			runs,
			revision,
			cap,
			servable,
			budget,
		}
	}
}

/// [`TrackState::live`]'s walk, one branch per call rather than a chain checking both on
/// every step: every search for live content goes through it.
pub(super) enum LiveWalk<C, I> {
	/// The cache, which holds only the live feed.
	Cached(C),
	/// The live index, each key looked up in the cache.
	Indexed(I),
}

impl<T, C: Iterator<Item = T>, I: Iterator<Item = T>> Iterator for LiveWalk<C, I> {
	type Item = T;

	fn next(&mut self) -> Option<T> {
		match self {
			Self::Cached(cached) => cached.next(),
			Self::Indexed(indexed) => indexed.next(),
		}
	}
}

impl<T, C: DoubleEndedIterator<Item = T>, I: DoubleEndedIterator<Item = T>> DoubleEndedIterator for LiveWalk<C, I> {
	fn next_back(&mut self) -> Option<T> {
		match self {
			Self::Cached(cached) => cached.next_back(),
			Self::Indexed(indexed) => indexed.next_back(),
		}
	}
}

/// The groups a reader can be served, the only ones its budget's drift is measured against: one
/// it never reads, past its cap or in a gap between its ranges, never stands in for one it does.
/// The track's max age judges past them; see [`TrackState::aged_past`].
#[derive(Clone, PartialEq)]
pub(super) enum Servable {
	/// From `start` up to the exclusive `end`, or onward without one: one run, the common
	/// case, kept as cheap to copy and look up as a cap. Its start still bounds a group
	/// handed out before the run moved above it, which is judged against the run.
	Run { start: u64, end: Option<u64> },
	/// Several runs, as the window holds them.
	Runs(Arc<Several>),
}

/// A servable window of several runs: a snapshot of the window's cover, below the exclusive
/// `cap`, with the reader's index of the live groups inside that cover.
///
/// Built again whenever the window or cap moves, which a time end does on each group. The
/// snapshot is a pointer clone, and the index carries over: a move of only the cap changes
/// nothing in it, and a move of the cover costs the runs that moved.
pub(super) struct Several {
	pub(super) groups: Cover,
	pub(super) cap: Option<u64>,
	pub(super) live: Arc<Live>,
}

impl PartialEq for Several {
	fn eq(&self, other: &Self) -> bool {
		self.groups == other.groups && self.cap == other.cap
	}
}

/// A reader's index of the live feed's cached groups inside its window's cover, so a
/// search costs the live groups it passes, never the runs between them: thousands of runs
/// in the gaps of a sparsely numbered feed would otherwise each cost a lookup.
///
/// Taken in from the arrival order, which every live group enters once, on the reader's own
/// search: each arrival costs it one lookup in the cover. A slot that leaves or is
/// replaced leaves its entry stale, dropped when a search meets it or once stale entries
/// could outnumber the live groups.
///
/// Each track has its own arrival order and stamps. When [`group::Expiry::for_replacement`]
/// moves a group to a new copy, it searches the reader's window on that copy's track.
///
/// Each index is for the cover it last searched: a search under an edited cover moves only
/// the runs the edit moved, so a SUBSCRIBE_UPDATE costs its own ranges, never the cache.
#[derive(Default)]
pub(in super::super) struct Live(pub(super) Mutex<Vec<Indexed>>);

pub(super) struct Indexed {
	/// The track indexed, by its cache account. Held weakly, so a track that went away
	/// leaves an entry another track's can't be mistaken for.
	pub(super) track: Weak<cache::Track>,
	/// The cover the entries were taken in for.
	pub(super) cover: Cover,
	/// How far into the arrival order this has taken in, as an absolute index.
	pub(super) taken: usize,
	/// The stamp of each live group inside the cover, by key, as it arrived.
	pub(super) groups: BTreeMap<u64, u32>,
}

/// How many index entries a search takes per lock: the search answers with the lock
/// released, since the answer reads each group's own state.
pub(super) const LIVE_BATCH: usize = 16;

impl Indexed {
	/// Whether this indexes `state`'s track.
	pub(super) fn indexes(&self, state: &TrackState) -> bool {
		std::ptr::eq(self.track.as_ptr(), Arc::as_ptr(&state.cache))
	}

	/// Take in what arrived since the last call, under `groups`.
	pub(super) fn catch_up(&mut self, state: &TrackState, groups: &Cover) {
		if self.taken == 0 {
			// Nothing taken in yet: every live group has an arrival entry, so the walk below
			// takes in all of them under `groups`.
			self.cover = groups.clone();
		} else if self.cover != *groups {
			self.recover(state, groups);
		}
		for entry in state.arrivals_from(self.taken) {
			if groups.contains(entry.key) {
				self.groups.insert(entry.key, entry.stamp);
			}
		}
		self.taken = state.data.next_arrival;
		// A live entry is a visible slot, so past twice their count most entries are stale,
		// and a prune costs each entry it drops one lookup.
		if self.groups.len() > 2 * state.data.visible.len().max(LIVE_BATCH) {
			self.groups.retain(|key, stamp| current(state, *key, *stamp).is_some());
		}
	}

	/// Move the entries to `groups` from the cover they were taken in for: only where the
	/// two differ, which for an edited copy costs the runs the edit moved and the live groups
	/// in them. A group not yet taken in from the arrival order still is, as an entry again.
	pub(super) fn recover(&mut self, state: &TrackState, groups: &Cover) {
		let old = std::mem::replace(&mut self.cover, groups.clone());
		for span in groups.moved(&old) {
			let (lo, hi) = (*span.start(), *span.end());
			for run in old.within(lo, hi) {
				for lost in minus(run, groups) {
					let keys: Vec<u64> = self.groups.range(lost).map(|(key, _)| *key).collect();
					for key in keys {
						self.groups.remove(&key);
					}
				}
			}
			for run in groups.within(lo, hi) {
				for gained in minus(run, &old) {
					for (key, slot) in state.live(gained) {
						self.groups.insert(*key, slot.stamp);
					}
				}
			}
		}
	}
}

/// The live slot at `key`, if it is still the incarnation stamped `stamp`.
pub(super) fn current(state: &TrackState, key: u64, stamp: u32) -> Option<&Slot> {
	state
		.data
		.lookup
		.get(&key)
		.filter(|slot| slot.stamp == stamp && slot.visible)
}

impl Live {
	/// The index of `state`'s track among `indexes`, made on its first search. Indexes of
	/// tracks that went away are dropped then.
	pub(super) fn index<'a>(indexes: &'a mut Vec<Indexed>, state: &TrackState) -> &'a mut Indexed {
		let position = match indexes.iter().position(|indexed| indexed.indexes(state)) {
			Some(position) => position,
			None => {
				indexes.retain(|indexed| indexed.track.strong_count() > 0);
				indexes.push(Indexed {
					track: Arc::downgrade(&state.cache),
					cover: Cover::default(),
					taken: 0,
					groups: BTreeMap::new(),
				});
				indexes.len() - 1
			}
		};
		&mut indexes[position]
	}

	/// The first live group inside `groups`, within `lo..=hi`, for which `f` answers, lowest
	/// first or, with `rev`, highest first, with its key.
	pub(super) fn find<'a, R>(
		&self,
		state: &'a TrackState,
		groups: &Cover,
		mut lo: u64,
		mut hi: u64,
		rev: bool,
		f: &mut impl FnMut(&'a Slot) -> Option<R>,
	) -> Option<(u64, R)> {
		let mut caught_up = false;
		loop {
			if lo > hi {
				return None;
			}
			let mut batch = [(0, 0); LIVE_BATCH];
			let taken = {
				let mut indexes = self.0.lock().unwrap_or_else(PoisonError::into_inner);
				let indexed = Self::index(&mut indexes, state);
				// Again whenever another search re-indexed it under its own cover meanwhile.
				if !caught_up || indexed.cover != *groups {
					indexed.catch_up(state, groups);
					caught_up = true;
				}
				let entries = indexed.groups.range(lo..=hi).map(|(&key, &stamp)| (key, stamp));
				let mut taken = 0;
				let mut put = |entry| {
					batch[taken] = entry;
					taken += 1;
				};
				match rev {
					true => entries.rev().take(LIVE_BATCH).for_each(&mut put),
					false => entries.take(LIVE_BATCH).for_each(&mut put),
				}
				taken
			};
			let batch = &batch[..taken];
			let mut stale = Vec::new();
			let mut found = None;
			for &(key, stamp) in batch {
				match current(state, key, stamp) {
					Some(slot) => {
						if let Some(answer) = f(slot) {
							found = Some((key, answer));
							break;
						}
					}
					None => stale.push(key),
				}
			}
			if !stale.is_empty() {
				let mut indexes = self.0.lock().unwrap_or_else(PoisonError::into_inner);
				let indexed = Self::index(&mut indexes, state);
				for key in stale {
					indexed.groups.remove(&key);
				}
			}
			if found.is_some() || taken < LIVE_BATCH {
				return found;
			}
			let &(last, _) = batch.last().expect("a full batch");
			match rev {
				true => hi = last.checked_sub(1)?,
				false => lo = last.checked_add(1)?,
			}
		}
	}
}

impl Servable {
	/// Every group, for a reader no window narrows.
	pub(super) const ALL: Self = Self::Run { start: 0, end: None };

	/// No group.
	pub(super) const NONE: Self = Self::Run { start: 0, end: Some(0) };

	/// Whether these stop short of the whole track past group `key`: a run or window that ends,
	/// a cap, or a gap between `key` and the run reaching past every key. A run with no end
	/// gives a group in or just below it the same successor and live edge the whole track
	/// does.
	pub(super) fn short(&self, key: u64) -> bool {
		let gap = |from: u64| key.saturating_add(1) < from;
		match self {
			Self::Run { start, end } => end.is_some() || gap(*start),
			Self::Runs(several) => several.cap.is_some() || several.groups.open_from().is_none_or(gap),
		}
	}

	/// Whether group `key` is among these.
	pub(super) fn contains(&self, key: u64) -> bool {
		match self {
			Self::Run { start, end } => key >= *start && end.is_none_or(|end| key < end),
			Self::Runs(several) => several.cap.is_none_or(|cap| key < cap) && several.groups.contains(key),
		}
	}

	/// The groups `window` reads, searched through `live`, the reader's index of the live
	/// groups, which follows the cover it is searched under.
	pub(super) fn of(window: &Window, live: &Arc<Live>) -> Self {
		match window.groups() {
			None => Self::ALL,
			Some(groups) => Self::covering(groups.clone(), None, live),
		}
	}

	/// A reader's groups below its exclusive cap, as [`super::super::resume::Recover::window`] gives
	/// them: below the cap alone while a live join waits on a first group, and every group
	/// without a reader.
	pub(super) fn within(within: Option<(Option<Cover>, Option<u64>)>, live: &Arc<Live>) -> Self {
		match within {
			Some((Some(groups), cap)) => Self::covering(groups, cap, live),
			Some((None, cap)) => Self::ALL.below(cap),
			None => Self::ALL,
		}
	}

	/// The groups in `groups` below the exclusive `cap`. Only several runs allocate: every
	/// subscriber resolves one, so the common single run stays off the heap.
	pub(super) fn covering(groups: Cover, cap: Option<u64>, live: &Arc<Live>) -> Self {
		let last = match cap {
			Some(cap) => match cap.checked_sub(1) {
				Some(last) => last,
				None => return Self::NONE,
			},
			None => u64::MAX,
		};
		let (first, more) = {
			let mut runs = groups.runs(0).take_while(|run| *run.start() <= last);
			(runs.next(), runs.next().is_some())
		};
		let Some(first) = first else {
			return Self::NONE;
		};
		if !more {
			return Self::Run {
				start: *first.start(),
				end: (*first.end()).min(last).checked_add(1),
			};
		}
		Self::Runs(Arc::new(Several {
			groups,
			cap,
			live: live.clone(),
		}))
	}

	/// These groups below the exclusive `cap`.
	pub(super) fn below(&self, cap: Option<u64>) -> Self {
		let Some(cap) = cap else {
			return self.clone();
		};
		match self {
			Self::Run { start, end } => {
				let end = end.map_or(cap, |end| end.min(cap));
				match end > *start {
					true => Self::Run {
						start: *start,
						end: Some(end),
					},
					false => Self::NONE,
				}
			}
			Self::Runs(several) => {
				let cap = several.cap.map_or(cap, |own| own.min(cap));
				Self::covering(several.groups.clone(), Some(cap), &several.live)
			}
		}
	}
}

/// What a search found above the key it was asked from, which holds for any key from there up
/// to just below the group it found.
pub(super) type Seen<T> = Option<(u64, Option<(u64, T)>)>;

/// Reuse the arrival clock for keys below the same successor.
pub(super) struct Walk<'a> {
	state: &'a TrackState,
	servable: &'a Servable,
	/// The key judged now.
	pub(super) key: u64,
	arrived: Seen<crate::clock::Instant>,
}

impl<'a> Walk<'a> {
	pub(super) fn new(state: &'a TrackState, servable: &'a Servable) -> Self {
		Self {
			state,
			servable,
			key: 0,
			arrived: None,
		}
	}

	/// What [`TrackState::arrived_above`] finds.
	pub(super) fn arrived(&mut self) -> Option<crate::clock::Instant> {
		let (state, key, servable) = (self.state, self.key, self.servable);
		let reused = match self.arrived {
			Some((from, group)) if from <= key && group.is_none_or(|(start, _)| key < start) => group,
			_ => {
				let group = state.arrived_above(key, servable);
				self.arrived = Some((key, group));
				group
			}
		};
		reused.map(|(_, arrived)| arrived)
	}
}

/// The newest servable group that has presented at least one frame.
#[derive(Clone, Copy, PartialEq)]
pub(super) struct PresentationEdge {
	pub(super) key: u64,
	/// The slot incarnation this timestamp was read from, so an eviction or a re-served
	/// key between resolving the edge and using it is detectable.
	pub(super) stamp: u32,
	/// The newest frame this group has presented, not its first. The candidate side of the
	/// comparison is an upper bound on what a group could still reach, so the edge side has
	/// to be the newest content that actually exists, or the two meet and nothing is ever
	/// convicted. Only ever grows as the group fills.
	pub(super) timestamp: Timestamp,
}

impl PresentationEdge {
	/// Whether a group that can present until `reach` is a full `budget` behind this edge.
	pub(super) fn behind(&self, reach: Option<Timestamp>, budget: Duration) -> bool {
		reach
			.and_then(|reach| self.timestamp.checked_sub(reach).ok())
			.and_then(|span| Duration::try_from(span).ok())
			.is_some_and(|age| age >= budget)
	}
}

/// What a fold of a reader's handed-out record judges by: the reader's budget, and the groups
/// its ranges hold, `None` while a range is still being placed. A gap no range holds was never
/// judged, so a range added later owes it again (see [`Delivered::fold_below`]).
pub(in super::super) struct FoldTerms<'a> {
	pub budget: Budget,
	pub ranges: Option<&'a Cover>,
	/// The groups of those the reader can miss, whose folding it is told of.
	pub missable: Option<&'a Cover>,
	/// The lowest group a range names, `None` when each reaches back or follows the live edge.
	pub named: Option<u64>,
}

/// The read cursor behind a [`Subscriber`].
pub(super) struct Cursor {
	pub(super) state: kio::Consumer<TrackState>,
	/// The track's cache account, handed to each group's [`GroupExpiry`] without locking
	/// `state` per delivery.
	pub(super) cache: Arc<cache::Track>,
	/// What this cursor admits, counted in its track's [`Admits`], so ingest stops pacing a
	/// group no cursor will pick up.
	pub(super) counted: admits::Counted,

	pub(super) subscription: Preferences,
	/// How far `recv_group` took in the track's arrivals, which it owes until handed out.
	pub(super) index: usize,
	/// Minimum key to return from any `recv` method. Set by `set_range`.
	pub(super) min_key: u64,
	/// This subscriber's own ranges, resolved. Boxed: every reader embeds a cursor.
	pub(super) filter: Box<Filter>,
	/// One past the highest key returned by `next_group`.
	/// Used only by that method to skip late arrivals; does not affect `recv_group`.
	pub(super) next_key: u64,
	/// The absolute arrival index [`Self::late`] has read up to.
	pub(super) late: usize,
	/// The key the last [`Self::late`] looked below.
	pub(super) late_below: u64,
	/// Exclusive upper key bound for `next_group` and `recv_group`. `None` means no
	/// cap. Set by `set_range`;
	/// can be raised, lowered, or unset at any time. Groups at or past the cap stay in
	/// the producer's cache and become eligible again when the cap rises (or is removed).
	/// `Some(0)` is the empty range.
	pub(super) end_key: Option<u64>,
	/// What this cursor can be served, the only groups its budget's drift is measured within:
	/// its window below its cap, so a range behind the live edge is judged against its own
	/// newest group, and a group in a gap between ranges against nothing. Where it stops short,
	/// the track's max age still judges against the whole track; see [`TrackState::aged_past`].
	pub(super) servable: Servable,
	/// [`Self::servable`], shared with the groups this cursor hands out so their expiry
	/// measures drift against the same groups after the cap or ranges move, and with its
	/// [`Control`]s, which republish it when they replace the ranges.
	pub(super) published: kio::Producer<Published>,
	/// This cursor's index of the live groups its servable window covers, kept across every
	/// move of the window, so an edit to the ranges costs the runs it moved.
	pub(super) live: Arc<Live>,
	/// Groups the drift budget skipped since the count was last drained. Accumulated
	/// here rather than metered in place because the stats scope lives on the owning
	/// [`Subscriber`], which drains this after every read.
	pub(super) stale: stats::Content,
	/// Groups the seek path has convicted but whose keys no caller has committed
	/// past yet, keyed by key, with the budget that convicted each; see
	/// [`Self::commit_seek_stale`].
	pub(super) seek_pending: BTreeMap<u64, (stats::Content, Duration)>,
	/// What this cursor handed out, skipped, gave up, and reported.
	pub(super) record: Record,
	/// The drops a wire publisher forwards, once it first polls for one.
	pub(super) drops: Option<Forwarding>,
	/// What this cursor misses and asks fills for, once a probe needs to judge a gap or a backlog.
	pub(super) misses: Option<Box<miss::Misses>>,
	/// The keys a bounded window owes that the local floor or cap keeps out and the track
	/// cannot prove skipped, asked of fills; see [`Self::ask_kept_out`].
	pub(super) kept_out: Option<Box<KeptOut>>,
	/// The same for the keys a front's resumed reader owes and asks this route copy about
	/// (see [`Subscriber::ask_unproven`]), apart so neither moves what the other asks.
	pub(super) routed_out: Option<Box<KeptOut>>,
	/// Behind an [`Ordered`], whose dropped reports are gaps it has yet to return: the runs a
	/// widening took back from them, for it to forget. `None` for a wire publisher, which
	/// told its peer of every drop it reported, for good.
	pub(super) withdrawn: Option<RangeSet<u64>>,
	/// Read in key order, whatever the subscription's: behind an [`Ordered`], or a front's copy
	/// its key-order reader reads. Its fills then serve the oldest first.
	pub(super) key_order: bool,
	/// Feeds an ordered reader that holds no gap yet, so its first drop scan folds only what it
	/// may miss: such a reader takes a skip only to retract a gap it holds.
	pub(super) fresh_order: bool,
	/// The heads a bounded window asked for, once it first finds a group missing one.
	pub(super) heads: Option<Box<Heads>>,
	/// The group read that last parked, answered again without the walk until something
	/// it parked on fires, once it first parks.
	pub(super) idle: Option<Box<idle::Idle<idle::Walk>>>,
	/// The box the next group found goes in, empty since the last was taken; see [`Reservation`].
	pub(super) spare: Option<Box<Option<Peeked>>>,
	/// Cache count when the ordered scan began, for an outer front's backfill check.
	pub(super) ordered_seen: Option<u64>,
	/// The group the ordered read last reached, handed out or not: it may have parked there, as
	/// while a fill still owes a key below it. Until it is delivered the read still holds it; see
	/// [`Subscriber::owes`] and [`Subscriber::has_unread_group`].
	pub(super) reached: Option<u64>,
	/// [`Self::state`] for [`Self::poll_finished`], which a publisher re-polls on every
	/// wake: one the track has not changed since skips the lock. Made on the first poll.
	pub(super) finished: Option<Box<kio::Watch<TrackState>>>,
	/// The time starts this cursor's window waits on that it counts in the demand's asks.
	pub(super) asked: Asked,
}

/// What a [`Cursor`] asks fills for of the keys its bounded window owes that its local floor
/// or cap keeps out.
#[derive(Default)]
pub(super) struct KeptOut {
	/// The keys asked about, as [`Cursor::unproven`] last found them.
	pub(super) unproven: RangeSet<u64>,
	/// Bumped whenever `unproven` changes, so `misses` judges them again.
	pub(super) revision: u64,
	/// The window revision and local bounds `unproven` was found under: once they move, what it
	/// asked may no longer be owed (see [`Cursor::let_go_kept_out`]).
	pub(super) terms: (u64, u64, Option<u64>),
	pub(super) misses: miss::Misses,
}

/// The time starts a [`Cursor`] on a received lite-07 copy counts in its track's demand as
/// waiting (see [`Subscription::asks`]): the session asks its upstream with a range of its own
/// for each, and they leave as the cursor does.
#[derive(Default)]
pub(super) struct Asked {
	/// The demand counting them, once one is counted.
	pub(super) subscriptions: Option<SubscriptionsLock>,
	pub(super) times: Vec<u64>,
	/// The demand's refusals when each of `times` was first counted, so only a refusal since
	/// fails it.
	pub(super) since: BTreeMap<u64, u64>,
}

impl Asked {
	/// Count `times` instead of those counted now, each once however many of the window's
	/// ranges wait on it: the demand counts readers, so a count added once is taken once.
	pub(super) fn set(&mut self, mut times: Vec<u64>, subscriptions: impl FnOnce() -> SubscriptionsLock) {
		// Sorted, so taking duplicates out and diffing against what is counted stay linear past
		// the sort: a copy's readers can wait on thousands of time starts, re-asked on every sync.
		times.sort_unstable();
		times.dedup();
		if times == self.times {
			return;
		}
		let subscriptions = self.subscriptions.get_or_insert_with(subscriptions);
		let wakes: Vec<kio::WaiterList> = {
			let mut subs = subscriptions.lock();
			/// Each ask `new` adds (`true`) or `old` lost (`false`), both sorted without duplicates.
			fn changes(old: &[u64], new: &[u64]) -> Vec<(u64, bool)> {
				let (mut old, mut new) = (old.iter().peekable(), new.iter().peekable());
				let mut changes = Vec::new();
				loop {
					match (old.peek(), new.peek()) {
						(Some(gone), Some(came)) if gone == came => {
							old.next();
							new.next();
						}
						(Some(gone), Some(came)) if gone < came => {
							changes.push((**gone, false));
							old.next();
						}
						(_, Some(came)) => {
							changes.push((**came, true));
							new.next();
						}
						(Some(gone), None) => {
							changes.push((**gone, false));
							old.next();
						}
						(None, None) => return changes,
					}
				}
			}
			let refusals = subs.refusals();
			let since = &mut self.since;
			let changed = changes(&self.times, &times).into_iter().map(|(time, waits)| {
				let at = match waits {
					true => {
						since.insert(time, refusals);
						refusals
					}
					false => since.remove(&time).expect("a counted time"),
				};
				subs.ask(time, at, waits)
			});
			changed.collect()
		};
		self.times = times;
		for mut wakes in wakes {
			wakes.wake();
		}
	}

	/// Stop counting each time start the upstream refused since it was counted, so counting it
	/// again asks afresh.
	pub(super) fn forget_refused(&mut self) {
		let Some(subscriptions) = self.subscriptions.clone() else {
			return;
		};
		let times: Vec<u64> = {
			let subs = subscriptions.lock();
			if !subs.has_refusals() {
				return;
			}
			let times = self.times.iter().copied();
			times
				.filter(|time| subs.refusal(*time, self.since[time]).is_none())
				.collect()
		};
		if times.len() < self.times.len() {
			self.set(times, || subscriptions);
		}
	}

	/// Why the upstream refused a time start counted here since it was counted, if it did.
	pub(super) fn refused(&self) -> Option<Error> {
		let subs = self.subscriptions.as_ref()?.lock();
		if !subs.has_refusals() {
			return None;
		}
		(self.times.iter()).find_map(|time| subs.refusal(*time, self.since[time]))
	}
}

impl Drop for Asked {
	fn drop(&mut self) {
		self.set(Vec::new(), || unreachable!("nothing counted without a demand"));
	}
}

/// A time start a [`Cursor`]'s window looks up through a fill.
pub(super) struct Lookup {
	pub(super) time: u64,
	/// The oldest key the fill asks from; a lower one is a new look-up.
	pub(super) floor: u64,
	pub(super) stage: Look,
}

/// Where a [`Lookup`] stands. Each way out places the time where the origin would, whatever
/// the cache holds meanwhile: a group whose span decides it is read by the lookup itself (see
/// [`Probe`]).
pub(super) enum Look {
	/// The fill is out, or `None` with no handler to answer. `below` is the group held just
	/// under the floor when it was asked, the one the floor is past: should the fill find no
	/// group from the floor, that group's span places the time.
	Asked {
		join: Option<fill::Join>,
		below: Option<(u64, group::Handle)>,
	},
	/// Answered by a group starting below the time, or by none above `below`: that group's
	/// span places the time, once it holds a frame past it or ends.
	Placing(Probe),
	/// Taken in. A span asking the same time from the same floor finds it unanswered.
	Done,
}

/// A reader of the group whose span places a looked-up time. It takes each frame as it lands,
/// reading none, so a writer pacing on its readers (see [`group::Producer::poll_ready`]) goes
/// on, and holds the group's End once the cache lets it go.
pub(super) struct Probe {
	pub(super) key: u64,
	pub(super) handle: group::Handle,
	// Its thread-safety proven once here, rather than through every task that holds a cursor.
	pub(super) reader: crate::util::SendCell<group::Consumer>,
}

impl Probe {
	pub(super) fn new(key: u64, handle: group::Handle) -> Self {
		let reader = crate::util::SendCell::new(handle.consume());
		Self { key, handle, reader }
	}

	/// Ready with where a range from `time` starts once the group places it, or with the abort
	/// that left where it ends unknown.
	pub(super) fn poll(&mut self, waiter: &kio::Waiter, time: u64) -> Poll<Result<u64>> {
		while let Poll::Ready(Ok(Some(_))) = self.reader.poll_next_frame(waiter) {}
		ready!(self.handle.poll_past(waiter, time))?;
		Poll::Ready(Ok(reached(self.key, time, self.handle.end())))
	}
}

/// A group a cursor found but has not moved past; see [`Cursor::take`].
pub(in super::super) struct Peeked {
	pub(super) group: group::Consumer,
	/// How taking it moves the cursor: an arrival read past where it came from, or a
	/// key read past its key.
	pub(super) arrival: Option<Taken>,
	/// Where it ranks, for a [`Pick::Ranked`] read that found it by rank.
	pub(super) rank: Option<Rank>,
	/// Owed runs passed as stale before this group, committed only when this group is delivered.
	pub(super) owed: Vec<(ops::Range<u64>, Duration)>,
}

/// A [`Peeked`] in the box its cursor lends: a read passes it up through every layer, so it
/// moves as a pointer, and [`Cursor::take`] keeps the box for the next read, so reading a group
/// allocates none.
pub(in super::super) struct Reservation(Box<Option<Peeked>>);

impl ops::Deref for Reservation {
	type Target = Peeked;

	fn deref(&self) -> &Peeked {
		self.0.as_ref().as_ref().expect("filled until taken")
	}
}

/// Where a group ranks among its subscription's: the priority of the policy it goes out at,
/// then its place in that policy's order ([`crate::priority::in_group`]), greater first.
pub(crate) type Rank = (i8, i64);

/// Where group `key` ranks going out at `policy`. Its first frame is no part of it: a cursor
/// holds one group at a key, so no two it ranks differ by that alone.
#[cfg(feature = "async")]
fn rank(policy: Policy, key: u64) -> Rank {
	(policy.priority, crate::priority::in_group(key, 0, policy.order))
}

// How many verdicts ranked reads judged on this thread, for tests bounding what a read costs.
#[cfg(test)]
thread_local! { pub(super) static JUDGED: Cell<usize> = const { Cell::new(0) }; }

/// Which of the groups it holds unread an arrival read hands out.
#[derive(Clone, Copy, Debug)]
pub(in super::super) enum Pick<'a> {
	/// The first in the subscription's order.
	Next,
	/// The one ranked highest by the policy it would go out at now: the top of the ranges still
	/// wanting it, past the budgets of those it aged out of. A front's copies rank by what its
	/// reader does, given here, which its publisher ranks by too.
	Ranked(Option<&'a Ranking<'a>>),
}

/// What a front's copies rank their groups by.
#[derive(Clone, Debug)]
pub(in super::super) struct Ranking<'a> {
	/// The outermost reader's: each copy's own places a live join by what that copy holds, so
	/// two copies would disagree.
	pub window: &'a Window,
	/// The groups a switch left without a successor on their copy, each with the policy it aged
	/// down to by the serving copy's edge: none above that one wants it.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub aged: Vec<(u64, Policy)>,
}

impl Ranking<'_> {
	/// Whether group `key` aged out of `policy` on the serving copy.
	#[cfg(feature = "async")]
	fn is_aged(&self, key: u64, policy: Policy) -> bool {
		self.aged.iter().any(|&(aged, left)| aged == key && policy > left)
	}
}

/// One read across all route copies. A yield must reach the caller before it can
/// take a later copy's group, report a gap, or decide the window ran out.
pub(in super::super) enum Scan<'a> {
	Arrival(Pick<'a>),
	Ordered(kio::coop::Budget),
	Yielded,
}

impl Scan<'_> {
	pub(in super::super) fn next(ordered: bool) -> Self {
		match ordered {
			// Each skip polls both the track and the drift verdict. Leave room
			// for the probe, gap reporting and the caller's own read loop.
			true => Self::Ordered(kio::coop::Budget::new(128)),
			false => Self::Arrival(Pick::Next),
		}
	}

	pub(in super::super) fn ordered(&self) -> bool {
		!matches!(self, Self::Arrival(_))
	}
}

/// What one walk of a cursor's read came to.
pub(super) enum Walked {
	Found(Reservation),
	/// The feed ended with nothing left to hand out.
	Ended,
	/// The feed ended as the window moved, which may reach what the walk passed or ask a lookup
	/// the read has yet to send: the read starts over.
	Again,
}

impl Walked {
	/// What the read returns, or `None` to start it over.
	pub(super) fn settled(self) -> Option<Option<Reservation>> {
		match self {
			Self::Found(peeked) => Some(Some(peeked)),
			Self::Ended => Some(None),
			Self::Again => None,
		}
	}
}

/// Where a recv-order candidate came from, which taking it advances past.
#[derive(Clone, Copy)]
pub(super) enum Taken {
	/// What this cursor owes: an arrival, or what a widening newly covers.
	Owed,
	/// What a fill answered.
	Filled,
	/// A head a bounded window asked for.
	Head,
}

/// The groups a bounded window read missing their head, which it hands out only once a
/// fill answered from their first frame: a whole-group read never starts short.
#[derive(Default)]
pub(super) struct Heads {
	/// Asked, by key.
	pub(super) fetching: BTreeMap<u64, Fetching>,
	/// Answered and not handed out yet.
	pub(super) filled: BTreeMap<u64, group::Consumer>,
}

/// The keys a [`DropCursor`] reports from: a cursor's span, narrowed to its window.
struct Within<'a> {
	span: ops::Range<u64>,
	window: &'a Window,
	revision: u64,
}

/// The span, window revision, and the budget and coverage that settle received stale runs
/// (see [`Drift::settles`]) a [`DropCursor`] last scanned the whole span under; between them
/// it folds in only the runs that changed, and what the window gained.
type ScanKey = (ops::Range<u64>, u64, Option<(Budget, Coverage)>);

/// Forwarding starts before the first drop: a read can queue a stale verdict meanwhile.
#[derive(Default)]
pub(super) struct Forwarding {
	drift: Option<(Budget, Coverage)>,
	cursor: Option<Box<DropCursor>>,
}

/// What a wire publisher's cursor gave up, found as it changes rather than by rescanning
/// the cache on every poll.
pub(super) struct DropCursor {
	track: kio::Watch<TrackState>,
	scan: DropScan,
}

#[derive(Default)]
struct DropScan {
	/// What [`Record::pending`] last folded in; see [`ScanKey`].
	scanned: Option<ScanKey>,
	/// The [`Drops::changes`] revision [`Record::pending`] folded in.
	seen: u64,
	/// The window's missable groups as of [`Self::scanned`]'s revision, so a window that only grew
	/// since folds in what it gained rather than rescanning the span.
	missable: Option<Cover>,
	/// The corresponding full window, whose keys a declared skip can settle.
	groups: Option<Cover>,
	/// The budget and coverage of the last drift judged, which settle received stale runs
	/// until the next: a queue-only poll judges none, and must not unsettle them.
	drift: Option<(Budget, Coverage)>,
}

impl DropCursor {
	fn new(state: &kio::Consumer<TrackState>) -> Self {
		Self {
			track: kio::Watch::new(state.clone()),
			scan: DropScan::default(),
		}
	}

	/// Record a run this cursor's fills gave up on as a miss, as `hole` says; a reason
	/// already pending, such as the track's own drop, is kept, as this reader's own where it is
	/// the same.
	pub(super) fn give_up(record: &mut Record, run: ops::Range<u64>, hole: Hole) {
		let same: Vec<_> = (record.pending.overlapping(&run))
			.filter(|(_, pending)| pending.received && pending.hole == hole)
			.map(|(held, _)| held.start.max(run.start)..held.end.min(run.end))
			.collect();
		for run in same {
			record.pending.insert(run, Pending::own(hole.clone()));
		}
		let gaps: Vec<_> = record.pending.gaps(&run).collect();
		for gap in gaps {
			record.pending.insert(gap, Pending::own(hole.clone()));
		}
	}
}

impl DropScan {
	fn matches(&self, within: &Within<'_>) -> bool {
		self.scanned.as_ref().is_some_and(|(span, revision, drift)| {
			*span == within.span && *revision == within.revision && *drift == self.drift
		})
	}

	/// What a scan of `span` would newly find since the last, when the span is the same and
	/// the window and the reader's coverage only grew: the runs the window gained, and each
	/// received stale run a wider coverage now settles. `None` when anything else moved.
	fn grown(
		&self,
		state: &TrackState,
		window: &Window,
		old_drift: Option<&(Budget, Coverage)>,
		span: &ops::Range<u64>,
	) -> Option<Vec<ops::Range<u64>>> {
		let last = span.end.checked_sub(1).filter(|last| *last >= span.start);
		// A skip proves there is no group below a time anchor, even outside its missable
		// keys, so its scan also depends on the full window.
		let mut grown = Vec::new();
		if let Some(last) = last {
			for (new, old) in [
				(window.groups()?, self.groups.as_ref()?),
				(window.missable_groups()?, self.missable.as_ref()?),
			] {
				if !old.gained(new, span.start, last).is_empty() {
					return None;
				}
				grown.extend(
					new.gained(old, span.start, last)
						.into_iter()
						.map(|run| *run.start()..run.end().saturating_add(1)),
				);
			}
		}
		let settling = match (old_drift, &self.drift) {
			(None, None) => None,
			(Some((old_budget, old)), Some((budget, new))) if old_budget == budget => settling(old, new)?,
			_ => return None,
		};
		// A scan judges a drop at its start within the span, or at a range's start inside it,
		// so each one reaching where a stale run newly settles is folded in whole. One wholly
		// outside the span is never scanned, so only drops reaching into both are candidates.
		if let Some(settling) = settling {
			let within = settling.start.max(span.start)..settling.end.min(span.end);
			if !within.is_empty() {
				for (run, _) in state.data.drops.map.overlapping(&within) {
					grown.push(run.start.max(span.start)..run.end.min(span.end));
				}
			}
		}
		Some(grown)
	}

	/// The lowest unreported run of `within` given up, now marked reported, with why.
	fn next(
		&mut self,
		record: &mut Record,
		state: &TrackState,
		within: &Within<'_>,
		withdrawable: bool,
		fresh_order: bool,
	) -> Option<(ops::Range<u64>, Hole)> {
		let (span, window) = (&within.span, within.window);
		// Rescan the span only after the window moves other than by growing, or what settles a
		// stale run does, since out-of-window and unsettling runs were skipped and may be owed
		// now; otherwise fold in only the runs that changed and what the window gained, so a
		// drop costs each cursor the runs it touches, even one that starts a range.
		let rescan = std::mem::take(&mut record.rescan);
		let revision = state.data.drops.changes.revision();
		let same_scan = !rescan && self.matches(within);
		if same_scan && self.seen == revision && record.pending.is_empty() {
			return None;
		}
		let prev_seen = self.seen;
		self.seen = revision;
		let fold_changed = |record: &mut Record, drift: &Option<(Budget, Coverage)>, changed: ops::Range<u64>| {
			let changed = changed.start.max(span.start)..changed.end.min(span.end);
			if changed.is_empty() {
				return;
			}
			if !record.pending.is_empty() {
				let received: Vec<_> = record
					.pending
					.overlapping(&changed)
					.filter(|(_, pending)| pending.received)
					.map(|(run, _)| run.start.max(changed.start)..run.end.min(changed.end))
					.collect();
				for run in received {
					record.pending.remove(run);
				}
			}
			for (dropped, hole) in state.data.drops.map.overlapping(&changed) {
				let run = dropped.start.max(changed.start)..dropped.end.min(changed.end);
				// A received stale run, or the part below where it settles this reader, is unknown
				// to it.
				let settled = match drift {
					Some((budget, coverage)) => settled_from(budget, coverage, &run, hole),
					None => hole.stale_budget().is_none().then_some(run.start),
				};
				let Some(start) = settled else {
					continue;
				};
				// The same verdict from this reader's own fill stands, however soon the track
				// forgets its copy: borrowed instead, it would be asked for again.
				let own: RangeSet<u64> = record
					.pending
					.overlapping(&(start..run.end))
					.filter(|(_, pending)| !pending.received && pending.hole == *hole)
					.map(|(run, _)| run.clone())
					.collect();
				for run in own.gaps(&(start..run.end)) {
					record.pending.insert(
						run,
						Pending {
							hole: hole.clone(),
							received: true,
						},
					);
				}
			}
		};
		if same_scan {
			for changed in state.data.drops.changes.since(prev_seen) {
				fold_changed(record, &self.drift, changed);
			}
		} else {
			let scan = (span.clone(), within.revision, self.drift.clone());
			let first = self.scanned.is_none();
			let grown = match &self.scanned {
				_ if rescan => None,
				Some((old_span, _, old_drift)) if old_span == span => {
					self.grown(state, window, old_drift.as_ref(), span)
				}
				_ => None,
			};
			self.scanned = Some(scan);
			self.missable = window.missable_groups().cloned();
			self.groups = window.groups().cloned();
			match grown {
				Some(grown) => {
					for changed in state.data.drops.changes.since(prev_seen).chain(grown) {
						fold_changed(record, &self.drift, changed);
					}
				}
				None => {
					if !record.pending.is_empty() {
						let received: Vec<_> = record
							.pending
							.iter()
							.filter(|(_, pending)| pending.received)
							.map(|(run, _)| run.clone())
							.collect();
						for run in received {
							record.pending.remove(run);
						}
					}
					// What a fresh ordered reader may miss is all it is owed on its first scan, not
					// every skip a time start reaching back to the oldest group spans.
					let missable = window.missable_groups().filter(|_| first && fresh_order);
					match (missable, span.end.checked_sub(1)) {
						(Some(missable), Some(last)) => {
							for run in missable.within(span.start, last) {
								fold_changed(record, &self.drift, *run.start()..run.end().saturating_add(1));
							}
						}
						_ => fold_changed(record, &self.drift, span.clone()),
					}
				}
			}
		}
		while let Some((range, pending)) = record
			.pending
			.iter()
			.next()
			.map(|(range, pending)| (range.clone(), pending.clone()))
		{
			record.pending.remove(range.clone());
			// A received run the track has since forgotten, shed or superseded, is unknown
			// again: only the part the track still holds as it was folded in is owed.
			let range = match pending.received {
				true => {
					let Some((held, _)) = state
						.data
						.drops
						.map
						.overlapping(&range)
						.find(|(_, hole)| **hole == pending.hole)
					else {
						continue;
					};
					let held = range.start.max(held.start)..range.end.min(held.end);
					if held.end < range.end {
						record.pending.insert(held.end..range.end, pending.clone());
					}
					held
				}
				false => range,
			};
			// Only what this subscriber asked for is owed: the first run of its ranges in it,
			// the rest of the range waiting its turn.
			let from = range.start.max(span.start);
			let end = range.end.min(span.end);
			let clipped = match pending.hole {
				Hole::Skip => window.clip(from..end),
				_ => window.clip_missable(from..end),
			};
			let Some(clipped) = clipped else {
				continue;
			};
			if clipped.end < range.end {
				record.pending.insert(clipped.end..range.end, pending.clone());
			}
			if let Some(gap) = record.report(clipped, &pending.hole, withdrawable) {
				if gap.end < range.end {
					record.pending.insert(gap.end..range.end, pending.clone());
				}
				return Some((gap, pending.hole));
			}
		}
		None
	}
}

/// What changed in a cursor's ranges since its window resolved them.
pub(super) enum Change {
	/// The ranges keyed so, each as it stands now: `None` for one retired.
	Edit(Vec<(u64, Option<Range>)>),
	/// Every range, in key order, when the changes are no longer known one by one.
	All(Vec<(u64, Range)>),
}

/// The group each range in `prefs` keyed `keys` was already placed at, by key.
pub(super) fn placed_of(prefs: &demand::Prefs, keys: impl IntoIterator<Item = u64>) -> BTreeMap<u64, u64> {
	(keys.into_iter())
		.filter_map(|key| Some((key, prefs.placed(key)?)))
		.collect()
}

/// The capacity, in keys, a reader keeps in [`Filter::arrived`] between arrival walks.
pub(super) const ARRIVED_KEPT: usize = 4;

/// The stale prefix of an ordered seek, still uncommitted. A new window, a fill,
/// a changed successor or a lost edge can make a group in the prefix fresh again.
struct Seek {
	through: u64,
	newest: Option<u64>,
	changed: usize,
	fetched: u64,
	live_floor: Option<u64>,
	edges: [Option<(u64, u32)>; 2],
}

/// Where a cursor's live joins started. A group from there with something to read is never given
/// up for the reader's budget, which bounds only what it waits for; see
/// [`TrackState::gives_up`]. One below was already behind the join.
#[derive(Clone, Copy, Debug)]
pub(in super::super) enum Joined {
	/// It asks for none that gives groups up, or is a [session](Subscription::session), whose
	/// budget sheds groups for the peer.
	Never,
	/// Until the track knows its live edge, with the edge it knew when the reader subscribed.
	Waiting(Option<u64>),
	/// Until an ended copy's upstream names its final group, which is the live edge, with the newest
	/// group it held when the reader subscribed: any above landed since.
	Tail(u64),
	At(u64),
}

impl Joined {
	pub(super) fn at(self) -> Option<u64> {
		match self {
			Self::At(group) => Some(group),
			Self::Never | Self::Waiting(_) | Self::Tail(_) => None,
		}
	}
}

/// A cursor's own ranges, resolved, and what keeps them current.
pub(super) struct Filter {
	/// Only the groups in it are read.
	pub(super) window: Window,
	/// The [`Preferences::ranges_revision`] the window was resolved from.
	pub(super) resolved: u64,
	/// Bumped whenever the window moves, so the drop scan knows to look again.
	pub(super) revision: u64,
	/// Why the ranges can't be served here: a time anchor on an untimed track.
	pub(super) refused: Option<Error>,
	/// The window was left as it was by a refused change, so the next one resolves every range.
	pub(super) stale: bool,
	/// What the arrival walk reads: the window from the floor, below the cap. The walk
	/// passes a group outside it holding nothing, so widening it re-scans the cache.
	pub(super) admitted: Admitted,
	/// The floor, [`Self::revision`], and cap [`Self::admitted`] was taken at.
	pub(super) admitted_at: Option<(u64, u64, Option<u64>)>,
	seek: Option<Box<Seek>>,
	/// What the arrival read holds unread: the arrivals it took in and not handed out yet,
	/// and the spans a widening newly covers, from the ranges, the floor, the cap, or the
	/// budget. Scanned in the cache in the subscription's order, so each cached group in
	/// them is visited once.
	pub(super) owed: RangeInclusiveSet<u64>,
	/// Unread returns still pacing their copies, independent of other readers' deliveries.
	returned: BTreeMap<u64, kio::Consumer<()>>,
	/// What a ranked read ruled out per policy, forgotten as it is owed anew.
	pub(super) proven: Proven,
	/// The keys the arrival walk just took in, until [`Cursor::owe_arrivals`] owes them.
	/// Empty between reads, and kept at up to [`ARRIVED_KEPT`] keys of capacity so a wake
	/// taking in a few groups allocates nothing.
	pub(super) arrived: Vec<u64>,
	/// The time starts [`Self::window`] looks up from the track's history, each asked once.
	pub(super) lookups: Vec<Lookup>,
	/// Whether the window is a fetch, as of [`Self::resolved`]; see [`demand::Prefs::fetches`].
	pub(super) fetch: bool,
	/// Where the live joins started.
	pub(super) joined: Joined,
	/// Whether the ranges still to place were asked for before the upstream said where the live
	/// edge is, so its answer is where their joins start.
	awaits_answer: bool,
	/// Whether a read parked on an ended copy's unknown final group, which [`Cursor::ask`] asks
	/// for from then on; see [`Cursor::park_tail`].
	awaits_tail: AtomicBool,
}

impl Cursor {
	/// A cursor reading `state` by `subscription`, inheriting a pending reader’s admission until its local bounds are applied.
	pub(super) fn new(
		state: kio::Consumer<TrackState>,
		subscription: Preferences,
		counted: Option<admits::Counted>,
	) -> Self {
		// The ranges floor the cursor, and the budget picks where above it to start, timed or
		// not: delivery skips the cached groups it already judges stale, on whichever clock
		// convicts them.
		if subscription.read().joins_live() {
			TrackState::ask(state.read(), Ask::Join);
		}
		let (filter, cache) = {
			let preferences = subscription.read();
			let ranges_revision = preferences.revision;
			let state = state.read();
			// A reader may first read long after it subscribed: its joins start where they were made.
			let latest = match preferences.session {
				true => state.latest_live(),
				false => preferences.edge.or_else(|| state.answered_edge()),
			};
			let window = Window::keyed_placed(
				preferences.ranges(),
				|key| preferences.placed(key),
				preferences.session,
				latest,
				&*state,
			);
			let filter = Filter {
				window,
				fetch: preferences.fetches(),
				joined: Joined::Waiting(preferences.edge),
				awaits_answer: preferences.edge.is_none(),
				resolved: ranges_revision,
				revision: 0,
				stale: false,
				refused: None,
				admitted: Admitted::default(),
				admitted_at: None,
				seek: None,
				owed: RangeInclusiveSet::new(),
				returned: BTreeMap::new(),
				proven: Proven::default(),
				arrived: Vec::new(),
				lookups: Vec::new(),
				awaits_tail: AtomicBool::new(false),
			};
			(filter, state.cache.clone())
		};
		let live = Arc::<Live>::default();
		let published = Published::new(
			Servable::of(&filter.window, &live),
			filter.window.budget(),
			filter.resolved,
			None,
		);
		let counted = counted.unwrap_or_else(|| {
			admits::Counted::new(
				cache.clone(),
				Admitted::pacing(&filter.window, filter.window.floor().unwrap_or(0), None),
				None,
			)
		});
		let mut cursor = Self {
			state,
			cache,
			counted,
			subscription,
			min_key: 0,
			filter: Box::new(filter),
			index: 0,
			next_key: 0,
			late: 0,
			late_below: 0,
			end_key: None,
			// Uncapped, the servable groups are the window's.
			servable: published.servable.clone(),
			published: kio::Producer::new(published),
			live,
			stale: stats::Content::default(),
			seek_pending: BTreeMap::new(),
			record: Record::default(),
			drops: None,
			misses: None,
			kept_out: None,
			routed_out: None,
			withdrawn: None,
			key_order: false,
			fresh_order: false,
			heads: None,
			idle: None,
			spare: None,
			ordered_seen: None,
			reached: None,
			finished: None,
			asked: Asked::default(),
		};
		cursor.join();
		cursor.ask();
		cursor
	}

	/// Note where the live joins started, once the reader asks for one that gives groups up and
	/// the track knows its live edge.
	fn join(&mut self) {
		let window = &self.filter.window;
		let Some(live) = window.live_budget().filter(|_| !self.subscription.read().session) else {
			self.filter.joined = Joined::Never;
			return;
		};
		if matches!(self.filter.joined, Joined::At(_)) {
			return;
		}
		let state = self.state.read();
		// The newest group held as the reader subscribed, and the edge its joins reach back from.
		let (held, edge) = match self.filter.joined {
			Joined::Waiting(edge) => (edge, edge),
			Joined::Tail(held) => (Some(held), state.latest_live()),
			Joined::Never | Joined::At(_) => (state.known_edge(), state.known_edge()),
		};
		self.filter.joined = match held {
			Some(held) if state.tail_asks_of(window).next().is_some() => Joined::Tail(held),
			_ if window.is_pending() || window.is_reaching() => Joined::Waiting(held),
			// Only a live join starts a run back from the edge: a history range's groups may leave
			// gaps below it that a backlog fills later.
			Some(held) => {
				let budget = window.budget().clamped(Some(live));
				let joined = state.joined_at(edge.unwrap_or(held), &self.servable, &budget);
				Joined::At(joined.min(held.saturating_add(1)))
			}
			// Every group arrived since, but a received copy may get a backlog first, whose groups
			// below the edge its upstream named were behind the join.
			None if state.data.upstream.anchors.received() => {
				let named = state.data.upstream.object_edge.map(|(_, edge)| edge.group);
				Joined::At(state.answered_edge().max(named).unwrap_or(0))
			}
			None => Joined::At(0),
		};
	}

	/// Read for live joins that started at `joined` on an earlier route's copy.
	pub(super) fn set_joined(&mut self, joined: u64) {
		if !matches!(self.filter.joined, Joined::Never) {
			self.filter.joined = Joined::At(joined);
		}
	}

	/// The next run given up, judging the live edge first only when `probe`.
	pub(super) fn poll_drop(&mut self, probe: bool, waiter: &kio::Waiter) -> Poll<(ops::Range<u64>, Hole)> {
		// What the group read walks, which this poll may move outside that read.
		let walks = (self.filter.revision, self.fill_view());
		self.sync();
		if self.drops.is_none() {
			self.drops = Some(Forwarding::default());
			if !self.key_order {
				self.record.delivered.keep_passed();
			}
			if let Some(misses) = &self.misses {
				for run in misses.given_up().iter() {
					for skipped in misses.skipped().overlapping(run) {
						let skipped = skipped.start.max(run.start)..skipped.end.min(run.end);
						DropCursor::give_up(&mut self.record, skipped, Hole::Skip);
					}
					for missed in misses.skipped().gaps(run) {
						DropCursor::give_up(&mut self.record, missed, Hole::missed(None));
					}
				}
			}
		}
		// A settled reader with no outstanding work can judge both the drop map and
		// the next arrival under the guard that parks it. A fill, lookup or deadline
		// can wake independently of the track, so keep probing those every time.
		if self.misses.is_none()
			&& self.filter.window.is_settled()
			&& self.filter.lookups.is_empty()
			&& self.filter.refused.is_none()
			&& self.record.pending.is_empty()
			&& self.drops.as_ref().is_some_and(|drops| drops.cursor.is_none())
		{
			let from = self.next_key.max(self.floor());
			if probe {
				let _ = self.subscription.poll_ref(waiter, |_| Poll::<()>::Pending);
				self.let_go_kept_out();
			}
			let budget = probe.then(|| self.filter.window.budget());
			let mut judged = None;
			let mut empty = false;
			let _ = self.state.poll(waiter, |state| {
				empty = if probe {
					state.caught_up(from, self.filter.window.end(), &self.record.delivered)
				} else {
					state.data.drops.map.is_empty()
				};
				if empty && let Some(budget) = budget {
					judged = Some((budget.clamped(state.max_age_bound()), self.coverage()));
				}
				Poll::<()>::Pending
			});
			if empty {
				if let Some(drift) = judged {
					self.drops.get_or_insert_default().drift = Some(drift);
				}
				if (self.filter.revision, self.fill_view()) != walks {
					idle::Idle::reopen(&mut self.idle);
				}
				return Poll::Pending;
			}
		}
		if probe && self.filter.refused.is_none() {
			// From where the reader reads next: an ordered one asks nothing below what it took.
			let from = self.next_key.max(self.floor());
			// A window its last sync moved may miss more: this poll goes again to judge it.
			if self.probe(from, false, waiter).1 {
				waiter.waker().wake_by_ref();
			}
		}
		// The window settled, or a fill was asked or answered, on this poll's waiter rather
		// than the one the group read parked on: that read, and every gate it nests in, reads
		// again.
		if (self.filter.revision, self.fill_view()) != walks {
			idle::Idle::reopen(&mut self.idle);
		}
		// A cap at or below the floor leaves nothing to report, not a reversed span.
		let floor = self.floor();
		let within = Within {
			span: floor..self.end_key.unwrap_or(u64::MAX).max(floor),
			window: &self.filter.window,
			revision: self.filter.revision,
		};
		let forwarding = self.drops.get_or_insert_default();
		let drops = forwarding
			.cursor
			.get_or_insert_with(|| Box::new(DropCursor::new(&self.state)));
		drops.scan.drift = forwarding.drift.clone();
		let record = &mut self.record;
		let withdrawable = self.withdrawn.is_some();
		// Only the final scan is versioned. A probe may still hear a lookup, a fill
		// or a deadline without a track write. A pending scan drained the queue, so
		// changes to the delivery record alone cannot produce a run until a rescan.
		if record.rescan || !record.pending.is_empty() || !drops.scan.matches(&within) {
			drops.track.reset();
		}
		let next = match drops.track.poll(waiter, |state| {
			drops
				.scan
				.next(record, state, &within, withdrawable, self.fresh_order)
				.map_or(Poll::Pending, Poll::Ready)
		}) {
			Poll::Ready(Ok(range)) => Poll::Ready(range),
			Poll::Ready(Err(_)) | Poll::Pending => Poll::Pending,
		};
		if next.is_ready() && !self.state.read().data.upstream.anchors.received() {
			// Reporting a drop shrinks `record.untold`, which `find_unanswered` reads on an
			// authored track: reopen a parked group read so it advances past the refused span.
			idle::Idle::reopen(&mut self.idle);
		}
		if let Poll::Ready((ref gap, Hole::Skip)) = next
			&& let Some(misses) = &mut self.misses
			&& self.record.delivered.covers(gap.clone())
		{
			misses.forget(gap.clone());
		}
		next
	}

	/// The keys that landed in this cursor's window and `below` has passed since it last looked: a
	/// key cursor already read past them, so it never hands them out. One landed at or above
	/// `below` is found in the cache once passed, since a front may hold its reader below it across
	/// a switch: a reader waiting there keeps nothing per group landing above it.
	pub(super) fn late(&mut self, below: u64) -> Vec<u64> {
		let state = self.state.read();
		let from = std::mem::replace(&mut self.late, state.data.next_arrival);
		let passed = std::mem::replace(&mut self.late_below, below).min(below);
		let behind = (state.arrivals_from(from).map(|entry| entry.key)).filter(|key| *key < passed);
		let since = (state.data.lookup.range(passed..below))
			.filter(|(_, slot)| slot.visible)
			.map(|(key, _)| *key);
		behind
			.chain(since)
			.filter(|key| self.filter.window.contains(*key))
			.collect()
	}

	/// Count what this cursor admits in its track's [`Admits`]: its window from its floor,
	/// below its cap, and in key order from where it reads next, since it passes what lies
	/// below that.
	pub(super) fn count_admitted(&mut self) {
		let floor = match self.key_order {
			true => self.floor().max(self.next_key),
			false => self.floor(),
		};
		self.filter.returned.retain(|&key, _| {
			key >= floor
				&& super::super::subscription::before_end(key, self.end_key)
				&& self.filter.window.contains(key)
		});
		self.counted
			.set(Admitted::pacing(&self.filter.window, floor, self.end_key));
	}

	/// Resolve [`Self::servable`] again once the window, floor, or cap moved, and publish it
	/// to the groups already handed out and what it admits to the track. Costs the ranges,
	/// never the cache.
	pub(super) fn update_servable(&mut self) {
		self.filter.seek = None;
		// A moved window or cap notifies nothing this cursor parked on.
		idle::Idle::disarm(&mut self.idle);
		self.count_admitted();
		let runs = Servable::of(&self.filter.window, &self.live);
		let budget = self.filter.window.budget();
		let (revision, cap) = (self.filter.resolved, self.end_key);
		self.servable = runs.below(cap);
		let next = |current: &Published| {
			// Ranges a `Control` republished past this window stay until this cursor syncs
			// to them; the cap is this cursor's own.
			let (runs, budget) = match current.revision > revision {
				true => (current.runs.clone(), current.budget.clone()),
				false => (runs.clone(), budget.clone()),
			};
			let next = Published::new(runs, budget, revision.max(current.revision), cap);
			(next != *current).then_some(next)
		};
		// A no-op write is skipped: every handed-out group's expiry watches the channel.
		if next(&self.published.read()).is_none() {
			return;
		}
		if let Ok(mut current) = self.published.write()
			&& let Some(next) = next(&current)
		{
			*current = next;
		}
	}

	/// Bring [`Self::window`] up to date: the ranges the subscriber changed resolved, placing
	/// live joins by the latest group then, and settled as the groups it waits on arrive,
	/// and count the time starts it still waits on in the demand's asks. Returns whether the
	/// window moved.
	pub(super) fn sync(&mut self) -> bool {
		let moved = self.sync_placements();
		self.ask();
		moved
	}

	/// Settle placements, invalidating old refusals before the new asks are counted.
	pub(super) fn sync_placements(&mut self) -> bool {
		let resolved = self.filter.resolved;
		let moved = self.sync_window();
		// Ranges resolved afresh ask afresh, even before the reads took an earlier refusal.
		if self.filter.resolved != resolved {
			self.asked.forget_refused();
			*self.filter.awaits_tail.get_mut() = false;
		}
		moved
	}

	/// Count the time starts the window waits on in the demand's asks, on a received lite-07
	/// copy, whose session asks its upstream to place each (see [`Asked`]).
	pub(super) fn ask(&mut self) {
		let window = &self.filter.window;
		let mut times = window.asks().peekable();
		if times.peek().is_none()
			&& !window.is_reaching()
			&& !self.filter.awaits_tail.load(Ordering::Relaxed)
			&& self.asked.times.is_empty()
		{
			return;
		}
		let state = self.state.read();
		// A failed read waits on no time start until its ranges change.
		let times = match state.data.upstream.anchors == Anchors::Wire && self.filter.refused.is_none() {
			// A read on to an ended copy's unknown final group asks for that: a live join before it
			// starts, and an open range before it ends.
			true => times.chain(state.tail_asks_of(window)).collect(),
			false => Vec::new(),
		};
		let subscriptions = state.subscriptions.clone();
		// Released first, so the two locks never nest.
		drop(state);
		self.asked.set(times, || subscriptions.clone());
		// The upstream refused to place one: the reads fail with its error, as a refused
		// lookup's do, and a later reader asks again.
		if let Some(err) = self.asked.refused() {
			(self.filter.refused, self.filter.stale) = (Some(err), true);
			self.asked.set(Vec::new(), || subscriptions);
		}
	}

	/// [`Self::sync`] without the asks. Returns whether the window moved.
	pub(super) fn sync_window(&mut self) -> bool {
		let (session, changed) = {
			let preferences = self.subscription.read();
			let changed = (preferences.revision != self.filter.resolved).then(|| {
				let keys = match self.filter.stale {
					true => None,
					false => match preferences.changes(self.filter.resolved) {
						demand::Changes::Keys(keys) => Some(keys),
						demand::Changes::Overflowed => {
							let (ranges, placed) = self.filter.window.ranges();
							Some(preferences.differ(ranges, placed))
						}
						demand::Changes::Restated => None,
					},
				};
				let change = match keys {
					Some(keys) => Change::Edit(keys.into_iter().map(|key| (key, preferences.range(key))).collect()),
					None => Change::All(preferences.ranges().collect()),
				};
				let keys = match &change {
					Change::Edit(changes) => changes.iter().map(|(key, _)| *key).collect::<Vec<_>>(),
					Change::All(ranges) => ranges.iter().map(|(key, _)| *key).collect(),
				};
				self.filter.fetch = preferences.fetches();
				(preferences.revision, change, placed_of(&preferences, keys))
			});
			(preferences.session, changed)
		};
		// A settled window has nothing to read from the track, whose lock every subscriber
		// of it takes.
		if changed.is_none() && self.filter.window.is_settled() {
			return false;
		}
		let state = self.state.read();
		let holdings = &*state;
		let moved = match changed {
			Some((revision, change, placed)) => {
				let placed = |key: u64| placed.get(&key).copied();
				self.filter.resolved = revision;
				match change {
					Change::Edit(changes) => {
						let added: Vec<(u64, Range)> = changes
							.iter()
							.filter_map(|(key, range)| Some((*key, (*range)?)))
							.collect();
						self.filter.awaits_answer &= self.filter.window.is_reaching();
						self.filter.awaits_answer |= state.awaits_latest(None);
						self.filter.window.edit_placed(
							changes.iter().map(|(key, _)| *key),
							&added,
							placed,
							state.latest_live(),
							holdings,
						);
						// A time looked up and answered is asked again for a range that names it anew.
						self.filter.lookups.retain(|lookup| {
							matches!(lookup.stage, Look::Asked { join: Some(_), .. } | Look::Placing(_))
						});
					}
					Change::All(ranges) => {
						self.filter.awaits_answer = state.awaits_latest(None);
						(self.filter.window).replace(Window::keyed_placed(
							ranges,
							placed,
							session,
							state.latest_live(),
							holdings,
						));
						self.filter.lookups.clear();
					}
				}
				// A refused lookup's ranges resolved afresh, so the reads go on.
				(self.filter.refused, self.filter.stale) = (None, false);
				true
			}
			None if self.filter.window.is_settled() => false,
			// The live feed had no group when the ranges resolved, so the newest one then was
			// the first to arrive, or the newest once it went live, however many have arrived
			// or left since.
			None if self.filter.window.is_pending() => self.filter.window.settle(state.first_live(), holdings),
			// A live join waiting on its upstream has not started either. A session answers its peer
			// with where it starts, once it reads.
			None if session => self.filter.window.settle(state.latest_live(), holdings),
			None => {
				// However late this reads. A join made since that answer, which waits for an ended
				// copy's final group, starts there instead.
				let answered = (state.data.upstream.latest)
					.filter(|_| self.filter.awaits_answer)
					.and(state.data.upstream.latest_from);
				self.filter
					.window
					.settle(answered.or_else(|| state.latest_live()), holdings)
			}
		};
		drop(state);
		if moved {
			self.window_moved();
		}
		moved
	}

	/// Take in a window that moved: what a fold counted as handed out before any range held it,
	/// the ranges placed so far now owe, even while another still waits on its anchor, and the
	/// reads resolve against the new ranges.
	pub(super) fn window_moved(&mut self) {
		self.record.delivered.reopen(self.filter.window.held());
		// Range edits can change both coverage and the widest budget at each key.
		self.filter.proven.clear();
		self.filter.revision += 1;
		self.update_servable();
		self.join();
	}

	/// Settle a parked read's window on the groups that arrived since: a window waiting on a
	/// group parks on the track, which every arrival wakes. Returns whether the window
	/// moved, so the read goes again rather than parking.
	pub(super) fn watch_time(&mut self) -> bool {
		if self.filter.refused.is_some() {
			return false;
		}
		if self.filter.window.is_settled() {
			if *self.filter.awaits_tail.get_mut() {
				self.ask();
			}
			return false;
		}
		self.sync()
	}

	/// The lowest group this cursor reads: its own floor, raised to its window's.
	pub(super) fn floor(&self) -> u64 {
		self.min_key.max(self.filter.window.floor().unwrap_or(0))
	}

	/// Whether a bounded window has nothing left to deliver: every group in its ranges was
	/// handed out, dropped, skipped as stale, or given up as unfillable (see [`Self::accounts`]).
	pub(super) fn is_exhausted(&mut self, waiter: &kio::Waiter) -> bool {
		let window = &self.filter.window;
		let Some(end) = window.end() else {
			return false;
		};
		let gaps: Vec<ops::Range<u64>> = window
			.runs(window.floor().unwrap_or(0))
			.take_while(|run| *run.start() < end)
			.flat_map(|run| {
				let run = *run.start()..run.end().checked_add(1).map_or(end, |next| next.min(end));
				self.record.delivered.gaps(run)
			})
			.collect();
		self.accounts(&gaps, waiter)
	}

	/// Whether this cursor accounts for every key of `gaps` it did not hand out itself: each
	/// was dropped, skipped as stale, or given up as unfillable, or lies outside its window,
	/// which it never reads. An open window, or one with a fill still out, accounts for nothing
	/// yet, and a key the local floor or cap keeps out stays owed, since a reader may lower or
	/// raise them again, until the track proves it gone. One it cannot prove is asked of a fill
	/// (see [`Self::ask_kept_out`]), parking `waiter` on the answer.
	pub(super) fn accounts(&mut self, gaps: &[ops::Range<u64>], waiter: &kio::Waiter) -> bool {
		match self.unproven(gaps) {
			Some(unproven) => self.ask_kept_out(unproven, waiter),
			None => false,
		}
	}

	/// The keys of `gaps` the local floor or cap keeps out that nothing accounts for, once
	/// every other key of them is: `None` while one this cursor reads is not. A key its
	/// publisher has yet to produce, skip, or drop is not accounted for, on a copy or on the
	/// track's own publisher alike, since that publisher may still create it.
	pub(super) fn unproven(&self, gaps: &[ops::Range<u64>]) -> Option<RangeSet<u64>> {
		let window = &self.filter.window;
		let end = window.end().filter(|_| !window.is_pending() && !self.awaits_fill())?;
		let given_up = self.misses.as_ref().map(|misses| misses.given_up());
		let coverage = self.coverage();
		let state = self.state.read();
		if state.awaits_time_answer(window) {
			return None;
		}
		let budget = window.budget().clamped(state.max_age_bound());
		let mut unproven = RangeSet::new();
		let mut accounted = |gap: ops::Range<u64>| {
			// Skips and final drops settle every reader, so a gap they cover whole needs no walk
			// of its verdicts one by one.
			if state.gone_cover(gap.clone()) {
				return true;
			}
			let mut left = RangeSet::new();
			left.insert(gap.clone());
			for run in self.record.written_off.overlapping(&gap) {
				left.remove(run.clone());
			}
			if let Some(given_up) = given_up {
				for run in given_up.overlapping(&gap) {
					left.remove(run.clone());
				}
			}
			// A received stale run that does not settle this reader is unknown to it, so it
			// still wants those groups.
			for (run, _) in state
				.data
				.drops
				.map
				.overlapping(&gap)
				.filter(|(run, hole)| settles(&budget, &coverage, run.start.max(gap.start), hole))
			{
				left.remove(run.clone());
			}
			for key in self.seek_pending.range(gap.clone()).map(|(key, _)| *key) {
				left.remove(key..key + 1);
			}
			for open in left.iter().flat_map(|open| state.outside_spans(open.clone())) {
				let read = open.start.max(self.min_key)..open.end.min(self.end_key.unwrap_or(u64::MAX));
				if !read.is_empty() {
					return false;
				}
				unproven.insert(open.clone());
			}
			true
		};
		gaps.iter()
			.flat_map(|gap| {
				let gap_end = gap.end.min(end);
				window
					.runs(gap.start)
					.take_while(move |run| *run.start() < gap_end)
					.map(move |run| (*run.start()).max(gap.start)..run.end().saturating_add(1).min(gap_end))
			})
			.flat_map(|gap| self.record.delivered.gaps(gap))
			.all(&mut accounted)
			.then_some(unproven)
	}

	/// Whether nothing of `unproven`, the kept-out keys [`Self::unproven`] found, is still owed:
	/// each was given up as unfillable or stale, as a read under a lowered floor or raised cap
	/// would give it up. The rest is judged as a miss, as for any key the cache cannot answer:
	/// once the feed is past it, a fill asks upstream, whose skip accounts for it. A track that
	/// forgot a skip it was told, as its expiry window does, so asks again rather than keep it.
	/// A group answered stays owed until the floor or cap admits it.
	pub(super) fn ask_kept_out(&mut self, unproven: RangeSet<u64>, waiter: &kio::Waiter) -> bool {
		if unproven.is_empty() && self.kept_out.is_none() {
			return true;
		}
		let mut kept = self.kept_out.take().unwrap_or_default();
		let settled = self.judge_unproven(&mut kept, unproven, waiter);
		// Nothing left to prove holds nothing to remember.
		if !(settled && kept.unproven.is_empty()) {
			self.kept_out = Some(kept);
		}
		settled
	}

	/// Let go of the kept-out keys asked about under a window or local bounds that have moved
	/// since, withdrawing the fills nobody else waits on: what is still owed is found and asked
	/// again once the read would otherwise end, and a window no longer bounded owes none.
	pub(super) fn let_go_kept_out(&mut self) {
		let terms = self.kept_terms();
		for slot in [&mut self.kept_out, &mut self.routed_out] {
			if slot.as_ref().is_some_and(|kept| kept.terms != terms) {
				*slot = None;
			}
		}
	}

	/// What [`KeptOut::terms`] records.
	pub(super) fn kept_terms(&self) -> (u64, u64, Option<u64>) {
		(self.filter.revision, self.min_key, self.end_key)
	}

	/// Judge `unproven` as misses of `kept`, asking fills for what the feed no longer
	/// delivers, and return whether `kept` gave up every key of it with nothing still asked.
	pub(super) fn judge_unproven(&mut self, kept: &mut KeptOut, unproven: RangeSet<u64>, waiter: &kio::Waiter) -> bool {
		let Poll::Ready(Ok(drift)) = self.poll_drift(&self.servable, waiter) else {
			return false;
		};
		kept.terms = self.kept_terms();
		if kept.unproven != unproven {
			kept.unproven = unproven;
			kept.revision += 1;
		}
		let id = (0, kept.revision, None);
		let owed = &kept.unproven;
		let target = |span: ops::RangeInclusive<u64>| -> RangeInclusiveSet<u64> {
			let span = *span.start()..span.end().saturating_add(1);
			owed.overlapping(&span)
				.map(|run| run.start.max(span.start)..=(run.end.min(span.end) - 1))
				.collect()
		};
		let misses = &mut kept.misses;
		// A wider budget asks again what a narrower one gave up as stale.
		for run in misses.retake(&drift).iter() {
			misses.reopen(run.clone());
		}
		misses.retain(id, None, || target(0..=u64::MAX - 1));
		// What it gives up is never read, so never reported as dropped.
		let mut given_up = Vec::new();
		let window = &self.filter.window;
		let asks = misses.judge(
			&self.state.read(),
			id,
			None,
			window.named(),
			window.end().map(|end| miss::Bound {
				end,
				fetch: self.filter.fetch,
			}),
			target,
			&self.record.delivered,
			&self.record.written_off,
			&drift,
			&mut given_up,
			waiter,
		);
		misses.chase(
			&self.state,
			&asks,
			|| asking(&self.subscription, self.key_order),
			&drift,
			self.record.owes(),
			&mut given_up,
			waiter,
		);
		// A group answered is held by the cache, where it stays owed, not by this reader.
		misses.let_go_filled();
		!misses.is_waiting() && owed.iter().all(|run| misses.given_up().gaps(run).next().is_none())
	}

	/// Whether group `key`, at or above [`Self::floor`], is one this cursor reads now:
	/// in its window and below its cap. One that isn't may be later.
	pub(super) fn admits(&self, key: u64) -> bool {
		super::super::subscription::before_end(key, self.end_key) && self.filter.window.contains(key)
	}

	/// [`Filter::owed`] as of `admitted`: what was owed and what the walk newly reads since
	/// [`Filter::admitted`] was taken, both cut to `admitted`. Costs every run of both.
	pub(super) fn owed(&self, admitted: &Admitted) -> RangeInclusiveSet<u64> {
		// Nothing is owed before the walk first reads: it starts at the oldest arrival.
		if self.filter.admitted_at.is_none() {
			return RangeInclusiveSet::new();
		}
		let mut owed = RangeInclusiveSet::new();
		for run in admitted.runs() {
			let mut from = Some(*run.start());
			for held in self.filter.admitted.overlapping(run.clone()) {
				if let Some(gap) = from.filter(|from| from < held.start()) {
					owed.insert(gap..=*held.start() - 1);
				}
				from = held.end().checked_add(1);
			}
			if let Some(gap) = from.filter(|from| from <= run.end()) {
				owed.insert(gap..=*run.end());
			}
			for span in self.filter.owed.overlapping(&run) {
				owed.insert((*span.start()).max(*run.start())..=(*span.end()).min(*run.end()));
			}
		}
		owed
	}

	/// Take in a move of the floor, the ranges, or the cap: whatever it newly admits is
	/// owed. Costs the ranges, never the cache, and only when one moved: what they gain is
	/// owed only where the cache holds a group now, the only place a scan finds one, and
	/// what they lose is cut only from what is owed.
	pub(super) fn admit(&mut self) {
		let at = (self.floor(), self.filter.revision, self.end_key);
		if self.filter.admitted_at == Some(at) {
			return;
		}
		// The arrival walk reads the window from the floor.
		let admitted = Admitted::new(&self.filter.window, self.floor(), self.end_key);
		let moved = self.filter.admitted_at.and_then(|_| {
			let gained = {
				let state = self.state.read();
				let cache = &state.data.lookup;
				let mut gained = match (cache.first_key_value(), cache.last_key_value()) {
					(Some((&first, _)), Some((&last, _))) => admitted.gained(&self.filter.admitted, first, last)?,
					_ => admitted.gained(&self.filter.admitted, 1, 0)?,
				};
				// Empty gains would cost a cache probe on every ranked pick. Later
				// arrivals are owed independently by owe_arrivals.
				gained.retain(|run| cache.range(run.clone()).next().is_some());
				gained
			};
			let owed = self
				.filter
				.owed
				.first()
				.map(|run| *run.start())
				.zip(self.filter.owed.last().map(|run| *run.end()));
			let lost = match owed {
				Some((first, last)) => self.filter.admitted.gained(&admitted, first, last)?,
				None => Vec::new(),
			};
			Some((gained, lost))
		});
		match moved {
			Some((gained, lost)) => {
				for run in lost {
					self.filter.owed.remove(run);
				}
				for run in gained {
					self.filter.proven.forget(run.clone());
					self.filter.owed.insert(run);
				}
			}
			None => {
				self.filter.proven.clear();
				self.filter.owed = self.owed(&admitted);
			}
		}
		self.filter.admitted = admitted;
		self.filter.admitted_at = Some(at);
	}

	/// Move each group written off as stale that nothing can offer again, once judged at
	/// the bound or retired past the run limit, into `taken`, which compacts what it
	/// accounts for below its floor. Only a group a wider budget may still offer stays
	/// written off, so the write-offs never outnumber the retained stale skips.
	pub(super) fn retire_written_off(&mut self) {
		// Only a released key can settle: every other write-off is still skipped. Taken even
		// with nothing written off, so the released keys never pile up.
		let released = self.record.skipped.take_released();
		// Most cursors never write a group off, and this runs on every hand-out.
		if self.record.written_off.is_empty() || released.is_empty() {
			return;
		}
		// By run, so a long stale run costs one lookup rather than one per group.
		let mut settled: Vec<ops::Range<u64>> = Vec::new();
		for released in released.iter() {
			let span = *released.start()..released.end().saturating_add(1);
			for run in self.record.written_off.overlapping(&span) {
				let (start, end) = (run.start.max(span.start), run.end.min(span.end));
				if start < end {
					let gaps = self.record.skipped.gaps(start..=end - 1);
					settled.extend(gaps.into_iter().map(|gap| *gap.start()..gap.end() + 1));
				}
			}
		}
		for run in settled {
			self.record.written_off.remove(run.clone());
			self.record.delivered.insert_run(run);
		}
	}

	/// The lowest cached group still owed, or with `ascending` false the highest, consuming
	/// the spans scanned on the way: only one the arrivals could have delivered, never
	/// fetched backfill or a withheld group. The group itself stays owed until
	/// [`Self::advance_arrival`] takes it, so a peek keeps it.
	fn first_owed(
		state: &TrackState,
		filter: &mut Filter,
		mut misses: Option<&mut miss::Misses>,
		ascending: bool,
	) -> Option<group::Handle> {
		if filter.owed.is_empty() {
			return None;
		}
		// Nothing is read from the cache now, so leave what is owed until it is.
		if !state.serves_bounded(&filter.window) {
			return None;
		}
		loop {
			let run = match ascending {
				true => filter.owed.first(),
				false => filter.owed.last(),
			}
			.cloned()?;
			let mut slots = state.data.lookup.range(run.clone()).map(|(_, slot)| slot);
			let found = match ascending {
				true => slots.find(|slot| slot.is_walked()),
				false => slots.rev().find(|slot| slot.is_walked()),
			}
			.map(Slot::serving);
			// What it passes over abandoned before it went out is lost to the cache, so a miss
			// to judge again.
			let mut pass = |span: ops::RangeInclusive<u64>| {
				if let Some(misses) = &mut misses {
					for (&key, _) in state
						.data
						.lookup
						.range(span.clone())
						.filter(|(_, slot)| slot.is_abandoned())
					{
						misses.reopen(key..key.saturating_add(1));
					}
				}
				filter.owed.remove(span);
			};
			let Some(group) = found else {
				pass(run);
				continue;
			};
			let scanned = match ascending {
				true => group.start.checked_sub(1).map(|below| *run.start()..=below),
				false => group.start.checked_add(1).map(|above| above..=*run.end()),
			};
			if let Some(scanned) = scanned.filter(|scanned| !scanned.is_empty()) {
				pass(scanned);
			}
			return Some(group.clone());
		}
	}

	/// The group this arrival read holds unread, owed and cached, answered by a fill, or a head
	/// answered, that ranks highest by the policy it would go out at now, with where it came
	/// from and its rank. Ranges sharing a policy agree on order. A group fresh under
	/// any of them is fresh under the widest budget covering it, so the first policy
	/// with a fresh group wins. `None` when no range wants any group held.
	///
	/// Each policy passes over groups it already rejected, including gaps in its coverage (see
	/// [`Proven`]), so a backlog one range finds stale and another still wants costs each group
	/// one look as it drains, not one per read. Ranked by `ranking`, or else its own window: see
	/// [`Pick::Ranked`].
	#[cfg(feature = "async")]
	pub(super) fn best_unread(
		&mut self,
		ranking: Option<&Ranking>,
		drift: &Drift,
	) -> Option<(group::Consumer, Taken, Rank)> {
		if let Some(added) = self.misses.as_mut().and_then(|misses| misses.take_added()) {
			self.filter.proven.forget(added);
		}
		let state = self.state.read();
		let owed = state.serves_bounded(&self.filter.window);
		let mut proven = std::mem::take(&mut self.filter.proven);
		let changes = self.cache.changes();
		proven.rebase(
			&state,
			Basis {
				changed: changes.count,
				bound: drift.bound,
				servable: drift.edge.servable.clone(),
				floor: state.data.upstream.live_floor,
				rankings: ranking.map(|ranking| ranking.window.rankings()),
				owed,
				edge: drift.edge.presentation(&state),
				whole: *drift.edge.whole.0.get_or_init(|| state.live_edge(&Servable::ALL)),
			},
			changes,
		);
		// Judged anew each read: another route's edge can sit further back.
		for &(key, _) in ranking.iter().flat_map(|ranking| &ranking.aged) {
			proven.forget(key..=key);
		}
		let aged = |key, policy| ranking.is_some_and(|ranking| ranking.is_aged(key, policy));
		let window = ranking.map_or(&self.filter.window, |ranking| ranking.window);
		let best = window.ranked().find_map(|(&policy, layer)| {
			let ascending = policy.order == Order::Ascending;
			let (key, taken) = self.first_fresh(&state, owed, ascending, proven.under(policy), |key| {
				layer
					.at(key)
					.is_some_and(|budget| !state.is_stale(key, &drift.edge, budget))
					&& !aged(key, policy)
			})?;
			Some((key, taken, rank(policy, key)))
		});
		// Every verdict passed over must still stand: judged afresh, the pick is the same. Only on
		// the unit tests' frozen or simulated clock: on a live one a group can age, or a writer
		// abort or start one, between the two scans.
		#[cfg(test)]
		{
			let afresh = window
				.reads()
				.filter_map(|(_, (policy, budget), run)| {
					let (key, taken) =
						self.first_unread(&state, owed, run, policy.order == Order::Ascending, |key| {
							!state.is_stale(key, &drift.edge, budget) && !aged(key, policy)
						})?;
					Some((key, taken, rank(policy, key)))
				})
				.max_by_key(|(_, _, rank)| *rank);
			debug_assert_eq!(
				afresh.map(|(key, _, rank)| (key, rank)),
				best.map(|(key, _, rank)| (key, rank)),
				"a ranked read passed over a group it wants"
			);
		}
		self.filter.proven = proven;
		let (key, taken, rank) = best?;
		let consumer = match taken {
			Taken::Owed | Taken::Filled => state.data.lookup.get(&key)?.serving().peek(),
			Taken::Head => self.heads.as_ref()?.filled.get(&key)?.clone(),
		};
		Some((consumer, taken, rank))
	}

	/// Where group `key`, read or not, ranks now, as [`Self::best_unread`] ranks one unread, or
	/// `None` when no range reads it. One aged past every budget keeps the rank of the widest,
	/// so a publisher holding it lets it expire in place rather than give it back. Parks
	/// `waiter` on what may lower it.
	#[cfg(feature = "async")]
	pub(super) fn rank(&self, key: u64, ranking: Option<&Ranking>, waiter: &kio::Waiter) -> Option<Rank> {
		let Poll::Ready(Ok(drift)) = self.poll_drift(&self.servable, waiter) else {
			return None;
		};
		let state = self.state.read();
		let window = ranking.map_or(&self.filter.window, |ranking| ranking.window);
		let policy = window.policy_at(key, |policy, budget| {
			if ranking.is_some_and(|ranking| ranking.is_aged(key, policy)) {
				return true;
			}
			// Parked first, so a group landing above while this judges wakes it.
			let _ = state.cache.wakes().watch_landing(key, waiter);
			state.is_stale(key, &drift.edge, budget)
				|| state.poll_drifted(
					key,
					&drift.edge.servable,
					clamp_max_delay(budget, drift.bound),
					None,
					waiter,
				)
		})?;
		Some(rank(policy, key))
	}

	/// Remember rejected groups per policy until the window moves or the
	/// cursor owes them anew. This includes groups in other policies' gaps.
	#[cfg(feature = "async")]
	fn first_fresh(
		&self,
		state: &TrackState,
		owed: bool,
		ascending: bool,
		stale: &mut RangeInclusiveSet<u64>,
		mut wants: impl FnMut(u64) -> bool,
	) -> Option<(u64, Taken)> {
		let run = 0..=u64::MAX;
		let mut refused = None;
		let mut wants = |key: u64| {
			#[cfg(test)]
			JUDGED.set(JUDGED.get() + 1);
			let wanted = wants(key);
			if !wanted {
				refused = refused.max(Some(key));
			}
			wanted
		};
		let first = |gap: ops::RangeInclusive<u64>| self.first_unread(state, owed, gap, ascending, &mut wants);
		let found = match ascending {
			true => gaps(&run, true, stale.overlapping(&run)).find_map(first),
			false => gaps(&run, false, stale.overlapping(&run).rev()).find_map(first),
		};
		let Some(furthest) = refused.max(stale.last().map(|last| *last.end())) else {
			return found;
		};
		// Everything before what it found, in the run's order, holds nothing the range wants.
		let passed = match found {
			None => Some(run),
			Some((key, _)) => match ascending {
				true => key.checked_sub(1).map(|below| *run.start()..=below),
				false => key.checked_add(1).map(|above| above..=*run.end()),
			},
		};
		if let Some(passed) = passed
			.map(|passed| *passed.start()..=(*passed.end()).min(furthest))
			.filter(|passed| !passed.is_empty())
		{
			stale.insert(passed);
		}
		found
	}

	/// The first group in `run`, ascending or not, this arrival read holds unread that `wants`
	/// takes: owed and cached when `owed` (the cache serves the window), answered by a fill,
	/// or a head answered. Costs the groups it passes, which a backlog `wants` passes over
	/// bounds, as the cache does.
	#[cfg(feature = "async")]
	pub(super) fn first_unread(
		&self,
		state: &TrackState,
		owed: bool,
		run: ops::RangeInclusive<u64>,
		ascending: bool,
		mut wants: impl FnMut(u64) -> bool,
	) -> Option<(u64, Taken)> {
		// Each source boxed once, in the run's order, an absent one as an empty iterator, which
		// allocates nothing.
		type Source<'a> = Box<dyn Iterator<Item = (u64, Taken)> + 'a>;
		let clip = |owed: &ops::RangeInclusive<u64>| (*owed.start()).max(*run.start())..=(*owed.end()).min(*run.end());
		let walked = |(key, slot): (&u64, &Slot)| slot.is_walked().then_some((*key, Taken::Owed));
		let owed_keys: Source<'_> = match (owed, ascending) {
			(false, _) => Box::new(std::iter::empty()),
			(true, true) => Box::new(
				(self.filter.owed.overlapping(&run))
					.flat_map(move |owed| state.data.lookup.range(clip(owed)).filter_map(walked)),
			),
			(true, false) => Box::new(
				(self.filter.owed.overlapping(&run).rev())
					.flat_map(move |owed| state.data.lookup.range(clip(owed)).rev().filter_map(walked)),
			),
		};
		// An answered group evicted or aborted since is passed over.
		let serves = |key: u64| {
			let slot = state.data.lookup.get(&key);
			slot.is_some_and(|slot| slot.serves_end())
				.then_some((key, Taken::Filled))
		};
		let filled: Source<'_> = match (self.misses.as_ref(), ascending) {
			(None, _) => Box::new(std::iter::empty()),
			(Some(misses), true) => Box::new(misses.filled_in(run.clone()).filter_map(serves)),
			(Some(misses), false) => Box::new(misses.filled_in(run.clone()).rev().filter_map(serves)),
		};
		let head = |(key, _): (&u64, _)| (*key, Taken::Head);
		let heads: Source<'_> = match (self.heads.as_ref(), ascending) {
			(None, _) => Box::new(std::iter::empty()),
			(Some(heads), true) => Box::new(heads.filled.range(run.clone()).map(head)),
			(Some(heads), false) => Box::new(heads.filled.range(run.clone()).rev().map(head)),
		};
		// The first of all three in the run's order that `wants` takes, merged so that every key
		// before it, from whichever source, is one `wants` refused. Newest first too, one stale is
		// no proof the older are: groups arriving out of order age by their own successors.
		let mut sources = [owed_keys.peekable(), filled.peekable(), heads.peekable()];
		loop {
			let mut next: Option<(usize, u64)> = None;
			for (at, source) in sources.iter_mut().enumerate() {
				if let Some(&(key, _)) = source.peek()
					&& next.is_none_or(|(_, first)| ascending == (key < first))
				{
					next = Some((at, key));
				}
			}
			let (key, taken) = sources.get_mut(next?.0)?.next()?;
			if wants(key) {
				return Some((key, taken));
			}
		}
	}

	/// The lowest group at or above `from` this arrival read holds unread: owed and cached,
	/// answered by a fill, or a head answered. Costs the owed runs up to it.
	pub(super) fn lowest_unread(&self, from: u64) -> Option<group::Consumer> {
		self.lowest_unread_in(&self.state.read(), from)
	}

	/// [`Self::lowest_unread`] in `state`, already read.
	fn lowest_unread_in(&self, state: &TrackState, from: u64) -> Option<group::Consumer> {
		let owed = (self.filter.owed.overlapping(&(from..=u64::MAX))).find_map(|run| {
			let mut slots = state.data.lookup.range((*run.start()).max(from)..=*run.end());
			slots.find(|(_, slot)| slot.is_walked()).map(|(_, slot)| slot.serving())
		});
		// An answered group evicted or aborted since is passed over, as `next_filled` prunes it.
		let filled = (self.misses.as_ref()).and_then(|misses| {
			misses.filled_from(from).find_map(|key| {
				state
					.data
					.lookup
					.get(&key)
					.filter(|slot| slot.serves_end())
					.map(Slot::serving)
			})
		});
		let lowest = [owed, filled]
			.into_iter()
			.flatten()
			.min_by_key(|group| group.start)
			.map(|group| group.peek());
		let head = self
			.heads
			.as_ref()
			.and_then(|heads| heads.filled.range(from..).next().map(|(_, group)| group.clone()));
		[lowest, head].into_iter().flatten().min_by_key(|group| group.start)
	}

	/// Record `key` as skipped stale under `budget`, so a wider one owes it again.
	pub(super) fn skip(&mut self, key: u64, budget: Duration) {
		self.record.skipped.insert(key, budget);
	}

	/// Owe again the groups this cursor skipped as stale under a budget narrower than
	/// `budget`: only a widening reverses a stale verdict it has not reported. Costs the
	/// skipped runs, never the cache, and nothing when the budget did not widen.
	pub(super) fn reoffer(&mut self, budget: &Budget) {
		for run in self.record.skipped.widened(budget) {
			self.reowe(run);
		}
	}

	/// Owe `run` of skipped groups again, judged anew, withdrawing a stale drop of it not
	/// reported yet; a reported one stands.
	pub(super) fn reowe(&mut self, run: ops::RangeInclusive<u64>) {
		let span = *run.start()..run.end().saturating_add(1);
		// Delivery folds can cross dormant skips. The exception proves these
		// exact keys were never handed out, even after the eviction log expired.
		self.record.delivered.remove(span.clone());
		if let Some(misses) = &mut self.misses {
			misses.reopen(span.clone());
		}
		self.record.written_off.remove(span.clone());
		if self.drops.is_some() {
			let old: Vec<_> = self
				.record
				.pending
				.overlapping(span.clone())
				.filter(|(_, pending)| pending.hole.stale_budget().is_some())
				.map(|(range, _)| range.start.max(span.start)..range.end.min(span.end))
				.collect();
			for range in old {
				self.record.pending.remove(range);
			}
		}
		let state = self.state.read();
		for owed in self.filter.admitted.overlapping(run) {
			// A fill's answer is no live-feed slot, which is all the owed set reads: it goes
			// back to the fills answered.
			if let Some(misses) = &mut self.misses {
				for (key, slot) in state.data.lookup.range(owed.clone()) {
					if !slot.visible && slot.serves_end() {
						misses.refill(*key);
					}
				}
			}
			self.filter.proven.forget(owed.clone());
			self.filter.owed.insert(owed);
		}
	}

	/// Park a read that handed out every group held on an ended copy's unknown final group, for
	/// [`Self::watch_time`] to ask for: a refusal then costs it none of them.
	fn park_tail(&self, state: &TrackState, waiter: &kio::Waiter) {
		if state.tail_asks_of(&self.filter.window).next().is_some() {
			self.filter.awaits_tail.store(true, Ordering::Relaxed);
			state.watch_final_start(waiter);
		}
	}

	// A helper to automatically apply Dropped if the state is closed without an error.
	pub(super) fn poll<F, R>(&self, waiter: &kio::Waiter, f: F) -> Poll<Result<R>>
	where
		F: Fn(&kio::Ref<'_, TrackState>) -> Poll<Result<R>>,
	{
		let polled = self.state.poll(waiter, |state| {
			let res = f(state);
			if res.is_pending() {
				// The end can settle with no write: when the grace for a missing group passes.
				state.watch_tail(waiter);
				state.watch_places(self.filter.window.asks(), waiter);
			}
			res
		});
		Poll::Ready(match ready!(polled) {
			Ok(res) => res,
			// We try to clone abort just in case the function forgot to check for terminal state.
			Err(state) => Err(state.outcome.aborted().cloned().unwrap_or(Error::Dropped)),
		})
	}

	/// Poll for the track's declared end, or the error it was cut short with.
	///
	/// Through a [`kio::Watch`]: the end and the abort are plain fields of the track, so an
	/// unchanged version proves the answer unchanged. [`Self::poll`]'s tail watch is no loss
	/// here: a pending answer means no end, and the tail only waits once one is declared.
	pub(super) fn poll_finished(&mut self, waiter: &kio::Waiter) -> Poll<Result<Position>> {
		let watch = self
			.finished
			.get_or_insert_with(|| Box::new(kio::Watch::new(self.state.clone())));
		Poll::Ready(match ready!(watch.poll(waiter, |state| state.poll_finished())) {
			Ok(res) => res,
			Err(state) => Err(state.outcome.aborted().cloned().unwrap_or(Error::Dropped)),
		})
	}

	/// Whether a group read in `walk` order would park again at once; see [`idle`].
	pub(super) fn parked(&self, walk: idle::Walk, waiter: &kio::Waiter) -> bool {
		idle::Idle::parked(&self.idle, walk, waiter)
	}

	/// Take the groups skipped since the last call, for the owner to meter.
	pub(super) fn take_stale(&mut self) -> stats::Content {
		std::mem::take(&mut self.stale)
	}

	/// The lowest group at or above `from` this read holds unread that `delivered` lacks,
	/// past any one stale even at the
	/// track's max age bound, judged within this read's own window and cap: no budget reads one
	/// stale there.
	///
	/// Takes in what arrived since the read last looked first, which it owes as a poll would:
	/// a widened budget reads the groups that landed on a copy while nothing polled it, as it
	/// does those a poll under its reader's narrower budget skipped. Each arrival is taken in
	/// once, however often this asks.
	pub(super) fn lowest_owed(&mut self, mut from: u64, delivered: &Delivered) -> Option<u64> {
		self.take_arrivals();
		let Poll::Ready(Ok(drift)) = self.poll_drift(&self.servable, &kio::Waiter::noop()) else {
			return None;
		};
		let state = self.state.read();
		loop {
			let key = self.lowest_unread_in(&state, from)?.start;
			// Past the whole run handed out, not each group held in it: a copy replaced
			// mid-run holds many the serving copy delivered.
			if delivered.contains(key) {
				from = delivered.gaps(key..u64::MAX).next()?.start;
				continue;
			}
			if !state.is_stale(key, &drift.edge, Duration::MAX) {
				return Some(key);
			}
			from = key.checked_add(1)?;
		}
	}

	/// Owe what arrived since the last look, or `None` when nothing did; see
	/// [`Self::owe_arrivals`], whose answer this returns.
	pub(super) fn take_arrivals(&mut self) -> Option<bool> {
		let index = Cell::new(self.index);
		let floor = self.floor();
		let filter = &mut *self.filter;
		let took = (self.state.read()).poll_arrivals(&index, floor, &filter.window, &mut filter.arrived);
		self.index = index.get();
		matches!(took, Poll::Ready(Ok(true))).then(|| self.owe_arrivals())
	}

	/// The groups this reader reads, and its cap; see [`Coverage`].
	pub(super) fn coverage(&self) -> Coverage {
		Some((self.filter.window.groups()?.clone(), self.end_key))
	}

	/// This subscriber's clamped drift budget and the live edge to measure against,
	/// resolved once per poll.
	///
	/// `servable` bounds the edge: the caller passes the same window it reads from, so a
	/// group is only ever judged against content that could actually be served in its
	/// place. Read fresh each poll, so a mid-stream [`Control::update`] applies
	/// to the very next group, and shared across every candidate that poll walks off, so
	/// discarding a backlog of N groups costs one scan rather than N. The snapshot
	/// is always ready, even on a closed track with buffered groups to drain.
	pub(super) fn poll_drift(&self, servable: &Servable, waiter: &kio::Waiter) -> Poll<Result<Drift>> {
		// Parked on the preferences, whose change the next sync of the window applies.
		let _ = self.subscription.poll_ref(waiter, |_| Poll::<()>::Pending);
		let budget = self.filter.window.budget();
		Poll::Ready(Ok(self.drift(&self.state.read(), servable, budget)))
	}

	fn drift(&self, state: &TrackState, servable: &Servable, budget: Budget) -> Drift {
		let bound = state.max_age_bound();
		let naming_bound = state.stale_naming_bound();
		Drift {
			naming: (bound != naming_bound).then(|| budget.clone().clamped(naming_bound)),
			budget: budget.clone().clamped(bound),
			asked: budget,
			bound,
			edge: state.drift_edge(servable),
			coverage: self.coverage(),
		}
	}

	/// The first group in `groups` the track still owes (`TrackState::owed`), past what this
	/// reader told as a gap where the track's own publisher owes it: a fill refusing such a key
	/// is a gap for this reader alone, recorded nowhere on the track, and the publisher's debt
	/// has no clock to give it up.
	pub(super) fn unanswered(&self, state: &TrackState, groups: ops::Range<u64>) -> Option<u64> {
		self.find_unanswered(state, groups, |run| Some(run.start))
	}

	/// The first `Some` of `f` over the runs of `groups` [`Self::unanswered`] would find, lowest first.
	fn find_unanswered<R>(
		&self,
		state: &TrackState,
		groups: ops::Range<u64>,
		mut f: impl FnMut(ops::Range<u64>) -> Option<R>,
	) -> Option<R> {
		let window = &self.filter.window;
		match state.data.upstream.anchors.received() {
			true => state.owed(groups, window, f),
			false => (self.record.untold(groups).iter()).find_map(|run| state.owed(run.clone(), window, &mut f)),
		}
	}

	/// Pending while a group in `groups` that the live feed still owes is within the drift
	/// budget, so a read in key order waits for it; see `TrackState::owed`. A budget
	/// with no deadline waits until the hole resolves: the group lands, or the track learns
	/// it won't.
	///
	/// Ready with `true` once the walk would hand out a group in `groups` cached after
	/// `seen`, the [`CacheState::cached`] count it began at: groups land on other threads,
	/// and one landing after the walk passed its key would read as accounted for here, yet
	/// never be handed out. Each `true` takes a new landing, so walking again cannot spin.
	pub(super) fn poll_owed(
		&self,
		groups: ops::Range<u64>,
		seen: u64,
		drift: &Drift,
		waiter: &kio::Waiter,
		stale: &mut Vec<(ops::Range<u64>, Duration)>,
	) -> Poll<Result<bool>> {
		if groups.is_empty() {
			return Poll::Ready(Ok(false));
		}
		let window = &self.filter.window;
		// The runs passed as stale this pass, with the budget each is named for.
		stale.clear();
		let staged = std::cell::RefCell::new(Vec::new());
		let result = self.poll(waiter, |state| {
			// Nothing cached since the walk began leaves nothing to find: no rescan per candidate.
			if state.data.cached > seen
				&& state
					.walk(groups.start, self.end_key, window)
					.take_while(|slot| slot.group.start < groups.end)
					.any(|slot| slot.cached > seen)
			{
				return Poll::Ready(Ok(true));
			}
			// Each owed run is judged by its first group under its own budget: its groups share
			// the arrival above them that their drift is measured from. One pass over the runs,
			// never their keys, which a peer can make arbitrarily many. An unjudgeable old gap
			// cannot stand in for a fresh gap above the floor.
			for (run, budget) in drift.judged(state, groups.clone()) {
				let parked = self.find_unanswered(state, run, |owed| {
					// Parked first, so a successor's first frame, which wakes only landing waiters,
					// judges it again. As a held group: never cached, it may lie below the oldest
					// group cached, where landing waiters are forgotten.
					state.cache.wakes().watch_held(owed.start, waiter);
					if let Some(kind) = state.poll_stale(owed.start, &drift.edge.servable, budget, None, waiter) {
						let named = drift.named_for(owed.start, kind);
						if let Some(naming) = &drift.naming {
							for (run, _) in naming.runs(owed.clone()) {
								staged
									.borrow_mut()
									.push((run.clone(), drift.named_for(run.start, kind)));
							}
						} else {
							staged.borrow_mut().push((owed, named));
						}
						return None;
					}
					// The ledger may stop owing it before the budget gives up on it.
					if let Some(folds) = state
						.data
						.production
						.arrivals
						.folds_at(owed.start, state.arrival_grace())
					{
						state.cache.watch_wall(folds, waiter);
					}
					Some(())
				});
				// Parked on the track too: the group landing, its drop, or a group landing
				// between it and the candidate, which can convict it sooner.
				if parked.is_some() {
					return Poll::Pending;
				}
			}
			Poll::Ready(Ok(false))
		});
		if matches!(result, Poll::Ready(Ok(false))) {
			stale.extend(staged.into_inner());
		}
		result
	}

	/// Pending while a time start in `times` waits to be placed, on the groups held or a lookup
	/// of the track's history, and the group containing it, at or before its time and so below
	/// `times.end`, may still land at or past the read's floor `times.start` within the drift
	/// budget. Its landing, the answer placing the start,
	/// the grace for a gap below it folding, or the budget giving up on it wakes us; a closed
	/// track places it. `Ready(true)` when a change placed one meanwhile, so the caller looks
	/// again.
	pub(super) fn poll_time_start(
		&mut self,
		times: ops::Range<u64>,
		drift: &Drift,
		waiter: &kio::Waiter,
	) -> Poll<bool> {
		if self.filter.window.is_settled() || self.filter.window.unresolved_in(times.clone()).next().is_none() {
			return Poll::Ready(false);
		}
		let waited = std::cell::RefCell::new(Vec::new());
		let closed = self
			.poll(waiter, |state| {
				*waited.borrow_mut() = self.waiting_times(state, times.clone(), drift, waiter);
				Poll::<Result<()>>::Pending
			})
			.is_ready();
		let waited = waited.into_inner();
		if closed || waited.is_empty() {
			return Poll::Ready(false);
		}
		// Registered before syncing again, so a change placing one meanwhile is not missed.
		self.sync();
		let window = &self.filter.window;
		if waited
			.iter()
			.any(|&time| window.unresolved_in(time..=time).next().is_none())
		{
			return Poll::Ready(true);
		}
		Poll::Pending
	}

	/// The time starts in `times` a read from `times.start` waits on, as [`Self::poll_time_start`]
	/// describes. Parks `waiter` on the grace or the budget giving one up.
	fn waiting_times(
		&self,
		state: &TrackState,
		times: ops::Range<u64>,
		drift: &Drift,
		waiter: &kio::Waiter,
	) -> Vec<u64> {
		let window = &self.filter.window;
		let floor = times.start;
		let grace = state.arrival_grace();
		let mut waited = Vec::new();
		for time in window.unresolved_in(floor..times.end) {
			// An unjudgeable old gap cannot hold a finite join, as for an owed group.
			if time < state.cache_floor(drift.asked.at(time)) || state.answered_empty(time) {
				continue;
			}
			// A verdict or drift can rule out later arrivals, but cannot place a time
			// past an unread group we already hold. Only the last start by it can match.
			if let Some((&key, slot)) = state.data.lookup.range(floor..=time).next_back()
				&& slot.serves_end()
			{
				let end = slot.end().or_else(|| state.key_after(key));
				if end.is_none_or(|end| end > time) && window.may_hold(key, end) {
					waited.push(time);
					continue;
				}
			}
			if state.data.upstream.anchors.received() {
				let keys = floor..time.saturating_add(1);
				let Some(folds) = state.unaccounted(keys, drift, grace, self.misses.as_deref()) else {
					continue;
				};
				if let Some(folds) = folds {
					state.cache.watch_wall(folds, waiter);
				}
			}
			if state.poll_drifted(time, &drift.edge.servable, drift.budget.at(time), None, waiter) {
				continue;
			}
			waited.push(time);
		}
		waited
	}

	/// Whether an ordered read here waits on a time start below `end`, which is not placed yet, so
	/// no group it covers is asked of a fill.
	pub(super) fn awaits_time(&self, state: &TrackState, end: u64, waiter: &kio::Waiter) -> bool {
		if self.filter.refused.is_some() || state.outcome.is_released() || self.filter.window.is_settled() {
			return false;
		}
		let from = self.next_key.max(self.floor());
		let drift = self.drift(state, &self.servable, self.filter.window.budget());
		from < end && !self.waiting_times(state, from..end, &drift, waiter).is_empty()
	}

	/// Pending while a time start below `end` holds a gap there as [`Self::poll_time_start`]
	/// holds a group: the group containing it may lie below the gap, and an ordered read never
	/// goes back. `from` is where the ordered read stands.
	pub(super) fn poll_gap_held(&mut self, from: u64, end: u64, waiter: &kio::Waiter) -> Poll<()> {
		self.sync();
		let drift = match ready!(self.poll_drift(&self.servable, waiter)) {
			Ok(drift) => drift,
			// The read reports the error.
			Err(_) => return Poll::Ready(()),
		};
		let from = from.max(self.next_key).max(self.floor());
		// One placed meanwhile changed the runs, which the caller looks at again.
		while ready!(self.poll_time_start(from..end, &drift, waiter)) {}
		Poll::Ready(())
	}

	/// Park `waiter` on what can make the budget skip group `key`: a group landing above it,
	/// or the clock crossing its deadline.
	pub(super) fn watch_stale(&self, key: u64, waiter: &kio::Waiter) {
		let Poll::Ready(Ok(drift)) = self.poll_drift(&self.servable, waiter) else {
			return;
		};
		let state = self.state.read();
		// Parked first, as for an owed group: a successor's first frame wakes only landing waiters.
		let _ = state.cache.wakes().watch_landing(key, waiter);
		state.poll_drifted(key, &drift.edge.servable, drift.budget.at(key), None, waiter);
	}

	/// Whether, and why, the drift budget says to skip group `key`, against a [`Drift`] already
	/// resolved for this poll.
	pub(super) fn poll_stale(&self, key: u64, drift: &Drift, waiter: &kio::Waiter) -> Poll<Result<Option<Stale>>> {
		self.poll(waiter, |state| {
			Poll::Ready(Ok(state.gives_up(
				key,
				&drift.edge,
				drift.asked.at(key),
				self.filter.joined.at(),
			)))
		})
	}

	/// Take back `key`, handed out and never read: it is owed again where it came from, the
	/// arrivals or a fill, so a read hands it out while it is cached and wanted, as one never
	/// handed out. One the cursor no longer reads, its ranges or cap having moved off it
	/// meanwhile, is owed nowhere: ranges widening over it again ask for it afresh.
	pub(super) fn give_back(&mut self, key: u64) {
		self.record.delivered.remove(key..key + 1);
		// Judged by the window last synced: a later move clips what it owes then.
		if key < self.floor() || !self.admits(key) {
			return;
		}
		let state = self.state.read();
		let slot = state.data.lookup.get(&key);
		let arrived = slot.is_none_or(Slot::is_walked);
		let returned = slot.map(|slot| slot.serving().give_back());
		let cached = state.data.lookup.len();
		drop(state);
		// Eviction can remove a group before the walk gets back to it.
		if self.filter.returned.len() > cached.saturating_mul(2) {
			self.filter.returned.retain(|_, count| !count.is_closed());
		}
		if let Some(count) = returned {
			self.filter.returned.insert(key, count);
		}
		match &mut self.misses {
			Some(misses) if !arrived => misses.refill(key),
			misses => {
				// Owed again, so judged again: lost before it goes out again, it is a miss.
				if let Some(misses) = misses {
					misses.reopen(key..key.saturating_add(1));
				}
				self.filter.proven.forget(key..=key);
				self.filter.owed.insert(key..=key);
			}
		}
		idle::Idle::disarm(&mut self.idle);
	}

	/// Take back all this cursor settled in `run`; see [`super::Subscriber::take_back`]. Costs
	/// the groups cached there and the runs written off, never its length.
	pub(super) fn take_back(&mut self, run: ops::Range<u64>) {
		let handed: Vec<u64> = {
			let state = self.state.read();
			let cached = state.data.lookup.range(run.clone()).map(|(key, _)| *key);
			cached.filter(|key| self.record.delivered.contains(*key)).collect()
		};
		self.record.take_back(run.clone());
		// Neither handed out nor a miss, a group written off as stale is judged again.
		let stale: Vec<_> = (self.record.written_off.overlapping(&run))
			.map(|off| off.start.max(run.start)..=off.end.min(run.end) - 1)
			.collect();
		for off in stale {
			self.reowe(off);
		}
		// A group discarded and evicted since is a miss again.
		if let Some(misses) = &mut self.misses {
			misses.reopen(run);
		}
		for key in handed {
			self.give_back(key);
		}
		idle::Idle::disarm(&mut self.idle);
	}

	/// Record `key` as handed out. An ordered read never goes back, and any reader
	/// stops expecting what is past its budget, so only the gaps within it cost memory.
	pub(super) fn hand_out(&mut self, key: u64, ordered: bool) {
		self.hand_out_with(key, ordered, None);
	}

	/// [`Self::hand_out`] for a single-copy resume reader, folding both this cursor's and the
	/// logical reader's `Delivered` under one track lock.
	pub(super) fn hand_out_with_logical(
		&mut self,
		key: u64,
		logical_delivered: &mut Delivered,
		logical_terms: FoldTerms<'_>,
	) {
		self.hand_out_with(key, false, Some((logical_delivered, logical_terms)));
	}

	fn hand_out_with(&mut self, key: u64, ordered: bool, logical: Option<(&mut Delivered, FoldTerms<'_>)>) {
		if ordered {
			self.record.skipped.forget(0..key + 1);
			self.record.delivered.pass_below(key);
		}
		self.record.delivered.insert(key);
		if let Some(misses) = &mut self.misses {
			misses.handed_out(key);
		}
		let mut delivered = std::mem::take(&mut self.record.delivered);
		let terms = FoldTerms {
			budget: self.filter.window.budget(),
			ranges: self.filter.window.groups(),
			missable: self.filter.window.missable_groups(),
			named: self.filter.window.named(),
		};
		match logical {
			Some((logical_delivered, logical_terms)) => {
				logical_delivered.insert(key);
				self.forget_past_budget([(&mut delivered, terms), (logical_delivered, logical_terms)], None);
			}
			None => self.forget_past_budget([(&mut delivered, terms)], None),
		}
		self.record.delivered = delivered;
		self.record.give_up_passed();
		self.retire_written_off();
		// Only prune `misses.given_up` once drops are being polled (so any give-up was already
		// queued into `record.pending` and will not be lost if `poll_drop` is called later).
		// Behind an ordered reader, keep stale verdicts for buffered unreturned gaps intact so
		// a budget widening between reads can still withdraw them.
		if self.drops.is_some()
			&& let Some(misses) = &mut self.misses
		{
			let floor = self.record.delivered.floor();
			let limit = match self.withdrawn {
				Some(_) => {
					let reported = &self.record.reported;
					let unreturned_stale = misses.stale_runs().find_map(|run| {
						if run.start >= floor {
							return None;
						}
						// Any key in `run` not yet settled as `Report::Final` may still be
						// withdrawn on a budget widening.
						let end = run.end.min(floor);
						let mut at = run.start;
						for (rep, kind) in reported.overlapping(at..end) {
							if rep.start > at {
								return Some(at);
							}
							if *kind != Report::Final {
								return Some(at.max(rep.start));
							}
							at = at.max(rep.end);
						}
						(at < end).then_some(at)
					});
					[
						unreturned_stale,
						reported
							.overlapping(0..floor)
							.find(|(_, report)| matches!(report, Report::Stale(_)))
							.map(|(run, _)| run.start),
						self.record
							.pending
							.overlapping(0..floor)
							.find(|(_, pending)| pending.hole.stale_budget().is_some())
							.map(|(run, _)| run.start),
					]
					.into_iter()
					.flatten()
					.min()
					.unwrap_or(u64::MAX)
				}
				None => u64::MAX,
			};
			let after = floor.min(limit);
			if after > 0 {
				misses.forget(0..after);
			}
			if key >= after
				&& let Some(end) = key.checked_add(1)
			{
				misses.forget(key..end);
			}
		}
	}

	/// Forget the gaps in `delivered` below each group past the budget of `terms` now whose
	/// every key is past it too, as its own successor judges it, whether this track holds it or
	/// not: one landing there would be written off. A dormant skip survives the fold in its own
	/// record. Never fold past one a widening still owes, which a
	/// newest-first re-offer has yet to judge, nor any gap at or above `keep`. A gap no range
	/// holds, which the budget never judged, a range added later owes again (see
	/// [`Delivered::fold_below`]).
	///
	/// One edge for every group judged, so forgetting N gaps never resolves it N times.
	pub(super) fn forget_past_budget<const N: usize>(
		&self,
		histories: [(&mut Delivered, FoldTerms<'_>); N],
		keep: Option<u64>,
	) {
		if histories.iter().all(|(delivered, _)| delivered.above_gap().is_none()) {
			return;
		}
		let owed = self.filter.owed.first().map(|run| *run.start());
		// A widening can be waiting for a refill after the cache let the group go.
		let filling = self.misses.as_ref().and_then(|misses| {
			let mut fill = misses.lowest()?;
			loop {
				let skipped = self.record.skipped.next_from(fill)?;
				if skipped == fill {
					return Some(fill);
				}
				fill = misses.next_from(skipped)?;
			}
		});
		let kept = filling.into_iter().chain(owed).chain(keep).min();
		let state = self.state.read();
		let bound = state.max_age_bound();
		// Share the edge and clock across the copy and logical reader. Judge each one's oldest
		// gaps independently: comparing their entire histories would walk every fresh gap too.
		let mut snapshot = None;
		for (delivered, terms) in histories {
			let budgets = terms.budget.clone().clamped(bound);
			if matches!(budgets, Budget::Uniform(Duration::MAX)) {
				continue;
			}
			let (edge, now) =
				snapshot.get_or_insert_with(|| (state.drift_edge(&self.servable), state.cache.pool().now_wall()));
			Self::forget_past_budget_locked(&state, edge, *now, &budgets, kept, delivered, &terms);
		}
	}

	fn forget_past_budget_locked(
		state: &TrackState,
		edge: &Edge,
		now: crate::clock::Instant,
		budgets: &Budget,
		kept: Option<u64>,
		delivered: &mut Delivered,
		terms: &FoldTerms<'_>,
	) {
		while let Some(oldest) = delivered.above_gap() {
			// The gap below takes this verdict only judged under a budget at least as wide as its own.
			let budget = budgets.max_in(delivered.floor()..oldest + 1);
			if budget == Duration::MAX {
				break;
			}
			// Either clock, as `drifted` judges a group: without a successor, neither.
			let Some(arrival) = state.arrival(oldest, &edge.servable) else {
				break;
			};
			let shared = if now.saturating_duration_since(arrival.arrived) >= budget {
				arrival.group.start
			} else if let Some((successor, timestamp)) = state.successor(oldest, &edge.servable, None)
				&& let Some(live) = state.live_above(oldest, edge)
				&& live.behind(Some(timestamp), budget)
			{
				successor.min(live.key)
			} else {
				break;
			};
			// Nor does a group above it under a wider budget, nor any after.
			let shared = budgets.first_wider(oldest..shared, budget).unwrap_or(shared);
			// Every delivered run below this successor shares its verdict. Retire
			// them in one split, including the highest run, rather than once per gap.
			let last = delivered
				.last_before(shared)
				.expect("the oldest run is below its successor");
			let until = kept.map_or(last, |kept| kept.min(last));
			if until <= delivered.floor() {
				break;
			}
			// Unless a key below a group landing in between is fresh by that group: then every
			// key sharing its successor stays owed, whichever runs lie between, so the batch waits.
			if !state.drifted_through(delivered.floor()..until, delivered, edge, budget) {
				break;
			}
			// Named by what the reader asked, as a write-off is, whatever the publisher's bound.
			let asked = state.stale_name(terms.budget.max_in(delivered.floor()..until));
			delivered.keep_folded(until, terms.missable, terms.named, asked);
			delivered.fold_below(until, terms.ranges);
			if until < last {
				break;
			}
		}
	}

	/// Hand `group` out whole from its first frame, expiring against its budget.
	///
	/// A group missing its head reads it as [`Error::Lagged`], which a route copy recovers
	/// from another.
	pub(super) fn deliver(&self, group: group::Consumer) -> group::Consumer {
		// Peeked, so held only now: see [`group::Handle::peek`].
		group.hold();
		let key = group.start;
		group.with_expiry(Arc::new(GroupExpiry {
			reading: Reading::new(self.state.clone(), self.cache.clone()),
			subscription: self.subscription.consume(),
			successors: Successors::Cursor(self.published.consume()),
			key,
			superseded: Superseded::default(),
		}))
	}

	/// Ask a fill for the group containing each time start the window can't resolve from the
	/// cache, once, and take in the answers, parking `waiter` on the fills still out. A
	/// refused one fails the reads until the ranges change, but for a live join, which starts by
	/// the groups held instead, as it does once its budget gives up on the answer.
	///
	/// Indexed by time, so a pass costs O(L log L) in the lookups out rather than O(L²).
	pub(super) fn look_up(&mut self, waiter: &kio::Waiter) {
		if self.filter.refused.is_some() {
			return;
		}
		let mut moved = false;
		// An answer the window takes in may look its time up again from lower down.
		while self.look_up_pass(waiter, &mut moved) {}
		if moved {
			self.window_moved();
		}
	}

	/// One pass of [`Self::look_up`]: returns whether the window looks up a time again.
	pub(super) fn look_up_pass(&mut self, waiter: &kio::Waiter, moved: &mut bool) -> bool {
		// The first span looking a time up sets the floor its fill asks from.
		let mut lookups = BTreeMap::new();
		for (time, floor) in self.filter.window.lookups() {
			lookups.entry(time).or_insert(floor);
		}
		if lookups.is_empty()
			&& self
				.filter
				.lookups
				.iter()
				.all(|lookup| matches!(lookup.stage, Look::Done))
		{
			return false;
		}
		let asking = &asking(&self.subscription, self.key_order);
		let fills = self.state.read().data.fills.clone();
		let asked: BTreeSet<(u64, u64)> = self
			.filter
			.lookups
			.iter()
			.map(|lookup| (lookup.time, lookup.floor))
			.collect();
		for (&time, &floor) in &lookups {
			if asked.contains(&(time, floor)) {
				continue;
			}
			let join = fills.lock().time_start(&fills, time, floor, *asking);
			// The group the floor is past: the one just below it, or a whole one ending there.
			let below = (self.state.read().data.lookup.range(..floor).next_back())
				.filter(|(key, slot)| key.checked_add(1) == Some(floor) || slot.end() == Some(floor))
				.map(|(&key, slot)| (key, slot.serving().clone()));
			self.filter.lookups.push(Lookup {
				time,
				floor,
				stage: Look::Asked { join, below },
			});
		}
		let mut again = false;
		for lookup in &mut self.filter.lookups {
			// The window stops looking once replaced, or looks again from lower down. An answer
			// taken in below stops only the spans looking up that time.
			if lookups.get(&lookup.time) != Some(&lookup.floor) {
				lookup.stage = Look::Done;
				continue;
			}
			let time = lookup.time;
			let found = match &mut lookup.stage {
				Look::Done | Look::Asked { join: None, .. } => Ok(Found::Unanswered),
				Look::Placing(probe) => match probe.poll(waiter, time) {
					Poll::Ready(start) => start.map(Found::Group),
					Poll::Pending => continue,
				},
				Look::Asked {
					join: Some(join),
					below,
				} => {
					// What the reader asks with still reaches the lookups it waits on.
					join.update(asking);
					let outcome = match join.outcome().poll(waiter, |outcome| {
						(outcome.time_start(time))
							.map_or(Poll::Pending, |answer| Poll::Ready((answer, outcome.answer().cloned())))
					}) {
						Poll::Ready(Ok(answer)) => Some(answer),
						// Ended unanswered: no handler is left to answer it.
						Poll::Ready(Err(closed)) => Some((
							closed.time_start(time).unwrap_or(fill::TimeStart::Unanswered),
							closed.answer().cloned(),
						)),
						Poll::Pending => None,
					};
					let Some((answer, held)) = outcome else {
						// The group a live join waits for is stale once the cutoff itself is, answered
						// or not, as one an ordered read waits on is.
						if let Some(budget) = self.filter.window.joining(time) {
							let servable = &self.servable;
							let stale = self.state.poll(waiter, |state| {
								match state.poll_drifted(time, servable, budget, None, waiter) {
									true => Poll::Ready(()),
									false => Poll::Pending,
								}
							});
							if matches!(stale, Poll::Ready(Ok(()))) {
								let state = self.state.read();
								*moved |= self.filter.window.found(time, Found::GaveUp, &*state);
							}
							// A time start may still wait on it.
							if !self.filter.window.looking_up(time) {
								lookup.stage = Look::Done;
								continue;
							}
						}
						// Only a live group can supersede a pending lookup. A fill's group needs
						// its own probe, even when already in the cache.
						if lookup.floor != 0 {
							continue;
						}
						// Register here: an arrival before the read parks must wake this lookup.
						let placed = self.state.poll(waiter, |state| {
							// An end at zero proves no group can answer, even with the publisher held.
							if state.final_key() == Some(0) {
								self.filter.window.found(time, Found::Dropped { floor: 0 }, &**state);
								return Poll::Ready(());
							}
							let Some((&key, slot)) = state.data.lookup.range(..=time).next_back() else {
								return Poll::Pending;
							};
							let start = slot.reached(key, time);
							if !slot.group.is_filled() && self.filter.window.found_live(time, start, &**state) {
								Poll::Ready(())
							} else {
								Poll::Pending
							}
						});
						if matches!(placed, Poll::Ready(Ok(()))) {
							lookup.stage = Look::Done;
							*moved = true;
						}
						continue;
					};
					// A group answered below the time, or the one below a floor no group starts
					// from, may end whole before the time, which then lies in the pause past it:
					// its span places the time, read through a probe of the lookup's own.
					let placing = match answer {
						fill::TimeStart::Group(group) if group < time => held.map(|held| (group, held)),
						fill::TimeStart::Dropped => below.take(),
						_ => None,
					};
					match (placing, answer) {
						(Some((key, handle)), _) => {
							let mut probe = Probe::new(key, handle);
							let polled = probe.poll(waiter, time);
							lookup.stage = Look::Placing(probe);
							match polled {
								Poll::Ready(start) => start.map(Found::Group),
								Poll::Pending => continue,
							}
						}
						(None, fill::TimeStart::Group(group)) => Ok(Found::Group(group)),
						// No group from the floor and none held below it: from 0, before every
						// group; otherwise the group the floor was past is gone, so look again
						// from lower down rather than guess where it ended.
						(None, fill::TimeStart::Dropped) if lookup.floor == 0 => Ok(Found::Dropped { floor: 0 }),
						(None, fill::TimeStart::Dropped | fill::TimeStart::Unanswered) => Ok(Found::Unanswered),
						(None, fill::TimeStart::Refused(err)) => Err(err),
					}
				}
			};
			lookup.stage = Look::Done;
			// Refused, or the group placing it aborted first: where the time falls is unknown, so
			// the reads fail rather than guess from the cache. The ranges resolve afresh once they
			// change, asking again. A live join named no time to serve exactly, so it reads on.
			let found = match found {
				Ok(found) => found,
				Err(err) => {
					let state = self.state.read();
					*moved |= self.filter.window.found(lookup.time, Found::GaveUp, &*state);
					if !self.filter.window.looking_up(lookup.time) {
						continue;
					}
					(self.filter.refused, self.filter.stale) = (Some(err), true);
					*moved = true;
					return false;
				}
			};
			// A live join may have judged this key before the lookup filled it. Backfill
			// never enters the arrival walk, so let the miss probe find the new cache hit.
			if let Found::Group(key) = found
				&& !self.record.delivered.contains(key)
				&& let Some(misses) = &mut self.misses
			{
				misses.reopen(key..key.saturating_add(1));
			}
			let state = self.state.read();
			*moved |= self.filter.window.found(lookup.time, found, &*state);
			again |= self.filter.window.looking_up(lookup.time);
		}
		again
	}

	/// Ask fills for what this cursor misses from `from`, and take in what they answered,
	/// parking `waiter` on the fills still out. Whatever it gives up goes to the drop cursor.
	/// Returns whether its last sync moved the window, which the misses it judged predate: the
	/// read probes again rather than walk a window it never asked fills for.
	///
	/// A live reader that takes each group as it arrives never misses one, so most probes
	/// find nothing to ask and hold no fill: those skip the fills, the subscription, and
	/// the answers entirely, paying only for the judgement that the new groups arrived.
	pub(super) fn probe(&mut self, from: u64, reoffer: bool, waiter: &kio::Waiter) -> (Drift, bool) {
		let _ = self.subscription.poll_ref(waiter, |_| Poll::<()>::Pending);
		self.let_go_kept_out();
		let mut given_up = Vec::new();
		// Re-offering a skip, advancing a lookup or releasing a join can lock the
		// track again. On the live path none is held, so resolve drift and judge
		// the arrivals under the same guard. Chase any new fills after releasing it.
		let shared = self.filter.window.is_settled()
			&& self.filter.lookups.is_empty()
			&& (!reoffer || self.record.skipped.is_empty())
			&& self.misses.as_ref().is_none_or(|misses| misses.lowest().is_none());
		// Building a layered budget can sort the subscriber's ranges.
		let budget = self.filter.window.budget();
		let state = self.state.read();
		let drift = self.drift(&state, &self.servable, budget);
		let state = if shared {
			Some(state)
		} else {
			drop(state);
			if reoffer {
				self.reoffer(&drift.budget);
			}
			self.look_up(waiter);
			None
		};
		if let Some(drops) = &mut self.drops {
			drops.drift = Some((drift.budget.clone(), drift.coverage.clone()));
		}
		let (window, cap, revision) = (&self.filter.window, self.end_key, self.filter.revision);
		if self.misses.is_none()
			&& state
				.as_ref()
				.is_some_and(|state| state.caught_up(from, window.end(), &self.record.delivered))
		{
			return (drift, false);
		}
		let misses = self.misses.get_or_insert_with(Box::default);
		Self::rejudge(misses, &mut self.record, &mut self.withdrawn, &drift);
		misses.retain((from, revision, cap), window.missable_groups(), || {
			below(window.missable(from), cap)
		});
		let asks = {
			let state = state.unwrap_or_else(|| self.state.read());
			if self.drops.is_some() {
				misses.reopen_unreported(&state, &self.record);
			}
			let taken = &self.record.delivered;
			misses.judge(
				&state,
				(from, revision, cap),
				window.missable_groups(),
				window.named(),
				window.end().map(|end| miss::Bound {
					end,
					fetch: self.filter.fetch,
				}),
				|span| {
					let end = cap.map_or(*span.end(), |cap| (*span.end()).min(cap.saturating_sub(1)));
					if cap == Some(0) || *span.start() > end {
						return RangeInclusiveSet::new();
					}
					window
						.missable(*span.start())
						.take_while(|run| *run.start() <= end)
						.map(|run| *run.start()..=(*run.end()).min(end))
						.collect()
				},
				taken,
				&self.record.written_off,
				&drift,
				&mut given_up,
				waiter,
			)
		};
		misses.chase(
			&self.state,
			&asks,
			|| asking(&self.subscription, self.key_order),
			&drift,
			self.record.owes(),
			&mut given_up,
			waiter,
		);
		if self.drops.is_some() {
			for (run, hole) in given_up {
				DropCursor::give_up(&mut self.record, run, hole);
			}
		}
		// A refusal taken in may move a time end walking history past it, or the track's end
		// landing meanwhile place a waiting join, widening what is missed: the read probes again
		// to ask for it.
		let moved = !self.filter.window.is_settled() && self.sync();
		(drift, moved)
	}

	/// Judge again what this cursor's misses gave up as stale that `drift` no longer settles,
	/// as [`Self::reoffer`] does for the cached groups it skipped: a drop judged under a
	/// narrower budget never settles a wider reader, nor one judged within a cap another
	/// reader's does not share. What it already told stands: a
	/// gap an [`Ordered`] returned, or any drop a wire publisher reported. A gap an
	/// [`Ordered`] has yet to return is taken back from it.
	fn rejudge(misses: &mut miss::Misses, record: &mut Record, withdrawn: &mut Option<RangeSet<u64>>, drift: &Drift) {
		let widened = misses.retake(drift);
		let mut untold = false;
		for run in widened.iter() {
			let mut open = record.untold(run.clone());
			if withdrawn.is_some() {
				for (dropped, report) in record.reported.overlapping(run) {
					if matches!(report, Report::Stale(_)) {
						open.insert(dropped.start.max(run.start)..dropped.end.min(run.end));
					}
				}
			}
			for open in open.iter() {
				misses.reopen(open.clone());
				let stale: Vec<_> = record
					.pending
					.overlapping(open)
					.filter(|(_, pending)| !pending.received && pending.hole.stale_budget().is_some())
					.map(|(range, _)| range.start.max(open.start)..range.end.min(open.end))
					.collect();
				for range in stale {
					record.pending.remove(range);
				}
				if let Some(withdrawn) = withdrawn
					&& record.reported.overlapping(open).next().is_some()
				{
					record.untell(open.clone());
					withdrawn.insert(open.clone());
					untold = true;
				}
			}
		}
		// A drop the track holds that the taken-back report stood in for is owed again.
		if untold {
			record.rescan = true;
		}
	}

	/// The next group a fill answered for this cursor in `order`, cached and not handed out
	/// yet. One evicted before it got to it lapses, asked again once it is the front.
	pub(super) fn next_filled(&mut self, order: Order) -> Option<group::Handle> {
		let misses = self.misses.as_mut().filter(|misses| misses.has_filled())?;
		let mut given_up = Vec::new();
		let group = misses.next_filled(&self.state.read(), order, &mut given_up);
		// Asked with the subscription's order now, which picks the front.
		let asking = asking(&self.subscription, self.key_order);
		misses.update(&asking);
		if misses.can_promote() {
			let fills = self.state.read().data.fills.clone();
			misses.ask(&self.state, &fills, &RangeSet::new(), &asking, &mut given_up);
		}
		if self.drops.is_some() {
			for (run, hole) in given_up {
				DropCursor::give_up(&mut self.record, run, hole);
			}
		}
		group
	}

	/// What a group read consults of the fills: the lowest group still owed, whether a filled
	/// one waits to be taken, and whether any is owed at all.
	pub(super) fn fill_view(&self) -> (Option<u64>, bool, bool) {
		let Some(misses) = &self.misses else {
			return (None, false, false);
		};
		(misses.lowest_wanted(), misses.has_filled(), misses.is_waiting())
	}

	/// A settled track end still stands for readers that needed no failed backfill, as does a
	/// cut-off one for a read it leaves whole (see [`TrackState::read_end`]).
	pub(super) fn end_read(&self) -> Result<Walked> {
		// Only what the ranges name now: a reader that moved off a failed backfill is not owed it.
		let end = self.end_key.unwrap_or(u64::MAX);
		let runs = (self.filter.window.runs(0))
			.map(|run| (*run.start()).max(self.min_key)..run.end().saturating_add(1).min(end))
			.filter(|run| !run.is_empty());
		if let Some(err) = self
			.misses
			.as_ref()
			.and_then(|misses| misses.unrecovered().within(runs))
		{
			return Err(err.clone());
		}
		let cap = match (self.end_key, self.filter.window.end()) {
			(Some(cap), Some(end)) => Some(cap.min(end)),
			(cap, end) => cap.or(end),
		};
		self.state.read().read_end(cap)?;
		Ok(Walked::Ended)
	}

	/// Look up what is said here of each of `gaps`; see [`Subscriber::look_up_gaps`].
	pub(super) fn look_up_gaps(&self, gaps: &mut [(ops::Range<u64>, Gap)]) {
		let state = self.state.read();
		let fills = state.data.fills.read().has_handlers();
		for (gap, is) in gaps {
			let gave_up = self.misses.as_deref().is_some_and(|misses| misses.gave_up(gap));
			*is = match state.judge_gap(gap) {
				_ if self.record.pending.overlaps(gap) => Gap::Held,
				Gap::Open | Gap::Given if gave_up => Gap::Given,
				// What the track accounted for and forgot may be a group it evicted, which a fill
				// fetches again. A debt gives up what an upstream leaves unanswered
				// (see `Misses::give_up_unasked`).
				Gap::Given if fills => Gap::Held,
				said => said,
			};
		}
	}

	/// Whether a fill still owes this cursor a group, so the end of the feed is not its end.
	pub(super) fn awaits_fill(&self) -> bool {
		self.misses.as_ref().is_some_and(|misses| misses.is_waiting())
			|| self.filter.window.lookups().next().is_some()
			|| self.heads.as_ref().is_some_and(|heads| !heads.fetching.is_empty())
	}

	/// Box what a read found, in the box the last [`Self::take`] gave back.
	fn reserve(&mut self, peeked: Peeked) -> Reservation {
		let mut spare = self.spare.take().unwrap_or_default();
		*spare = Some(peeked);
		Reservation(spare)
	}

	/// Move past the group `peeked` found and hand it out: the exact group, even if its
	/// producer evicted it since, so eviction cannot advance the reader past a gap.
	pub(super) fn take(&mut self, mut peeked: Reservation) -> group::Consumer {
		let Peeked {
			group, arrival, owed, ..
		} = peeked.0.take().expect("filled until taken");
		self.spare = Some(peeked.0);
		let Some(taken) = arrival else {
			return self.advance_key(group, owed);
		};
		self.advance_arrival(&group, taken);
		self.record.skipped.remove(group.start);
		// Taking is the cache access a peek is not.
		group.cache_refresh();
		self.deliver(group)
	}

	pub(super) fn poll_peek_recv(&mut self, pick: Pick, waiter: &kio::Waiter) -> Poll<Result<Option<Reservation>>> {
		loop {
			self.sync();
			if let Some(err) = &self.filter.refused {
				return Poll::Ready(Err(err.clone()));
			}
			self.admit();

			// One scan for the whole poll, so walking a backlog off stays linear in its size.
			let revision = self.filter.revision;
			let (mut drift, moved) = self.probe(self.floor(), true, waiter);
			// A time start's lookup the probe took in may have been refused.
			if let Some(err) = &self.filter.refused {
				return Poll::Ready(Err(err.clone()));
			}
			if moved {
				continue;
			}
			// Or answered, moving the window over groups the walk passed while it read nothing,
			// which nothing wakes it for once the window settles.
			self.admit();
			// An answer can change the budget even where the live join already admitted a group.
			if self.filter.revision != revision {
				drift = ready!(self.poll_drift(&self.servable, waiter))?;
				self.reoffer(&drift.budget);
			}
			if let Some(misses) = &mut self.misses {
				misses.pick_up();
			}
			if let Some(peeked) = ready!(self.poll_recv_with(&mut drift, pick, waiter))?.settled() {
				return Poll::Ready(Ok(peeked));
			}
		}
	}

	/// [`Self::poll_peek_recv`] once synced, judging against `drift`.
	pub(super) fn poll_recv_with(
		&mut self,
		drift: &mut Drift,
		pick: Pick,
		waiter: &kio::Waiter,
	) -> Poll<Result<Walked>> {
		self.poll_heads(waiter);
		self.expire_heads(drift, waiter);
		// When nothing is waiting, the empty pick drains and parks in one poll.
		// A backlog needs every arrival before picking, including after skipping a key.
		let mut drain = true;
		loop {
			let held = !self.filter.owed.is_empty()
				|| self.misses.as_ref().is_some_and(|misses| misses.has_filled())
				|| self.heads.as_ref().is_some_and(|heads| !heads.filled.is_empty());
			if held && drain && self.take_arrivals() == Some(true) {
				*drift = ready!(self.poll_drift(&self.servable, waiter))?;
			}
			drain = true;
			// Read once, so an update landing mid-pick applies to the next pick whole.
			let order = self.subscription.read().policy().order;
			// A newest-first read settles stale gaps before handing out anything newer.
			if held && order == Order::Descending {
				while let Some((group, taken, Some(stale))) = self.pick_arrival(Order::Ascending, drift, true) {
					self.advance_arrival(&group, taken);
					self.write_off_stale(group.start, group.content(), drift, stale);
				}
			}
			// A ranked read falls back to the subscription's order only for what no range ranks,
			// which the drift budget gives up below.
			let ranked = match pick {
				#[cfg(feature = "async")]
				Pick::Ranked(ranking) if held => self.best_unread(ranking, drift),
				_ => None,
			};
			if let Some((consumer, taken, rank)) = ranked {
				if self.lacks_head(&consumer) {
					self.advance_arrival(&consumer, taken);
					self.ask_head(consumer.start, waiter);
					continue;
				}
				return Poll::Ready(Ok(Walked::Found(self.reserve(Peeked {
					group: consumer,
					arrival: Some(taken),
					rank: Some(rank),
					owed: Vec::new(),
				}))));
			}
			let (consumer, taken, stale) = match self.pick_arrival(order, drift, false) {
				Some(first) => first,
				None => {
					let index = Cell::new(self.index);
					let floor = self.floor();
					let arrived = std::cell::RefCell::new(std::mem::take(&mut self.filter.arrived));
					// A feed that ended while a fill still owes a group parks on the track under the
					// same lock that found it ended: its fill's answer wakes the read, as does a
					// group landing first, which a publisher's writer may still create below the
					// end without answering any fill.
					let awaits_fill = self.awaits_fill();
					let parked = Cell::new(false);
					let polled = self.poll(waiter, |state| {
						match state.poll_arrivals(&index, floor, &self.filter.window, &mut arrived.borrow_mut()) {
							Poll::Ready(Ok(false)) if awaits_fill => {
								parked.set(true);
								Poll::Pending
							}
							Poll::Pending => {
								self.park_tail(state, waiter);
								Poll::Pending
							}
							res => res,
						}
					});
					let polled = match parked.get() {
						true => Poll::Ready(Ok(false)),
						false => polled,
					};
					self.filter.arrived = arrived.into_inner();
					self.index = index.get();
					// A moved window moved the servable edge `drift` was judged against. A feed found
					// ended settles the window first: the end may have landed since the read's sync,
					// and a join waiting on its upstream places only once it has, maybe over a group
					// the walk passed or at a time start whose lookup the read has yet to ask. So
					// the read starts over.
					let ended = matches!(polled, Poll::Ready(Ok(false)));
					if (ended || polled.is_pending()) && self.watch_time() {
						if ended {
							return Poll::Ready(Ok(Walked::Again));
						}
						self.admit();
						*drift = ready!(self.poll_drift(&self.servable, waiter))?;
						self.expire_heads(drift, waiter);
						continue;
					}
					if !ready!(polled)? {
						// The feed ended, but a fill still owes a group; parked above.
						if awaits_fill {
							return Poll::Pending;
						}
						// Nothing reads the kept-out keys now: a read polled again asks anew.
						self.kept_out = None;
						return Poll::Ready(self.end_read());
					}
					if self.owe_arrivals() {
						*drift = ready!(self.poll_drift(&self.servable, waiter))?;
					}
					drain = false;
					continue;
				}
			};

			// An unanswered fill or a stalled header cannot outlive the wall budget.
			let stale = if stale.is_none() && self.recovery_unaccounted(consumer.start, drift, waiter) {
				let state = self.state.read();
				let budget = drift.budget.at(consumer.start);
				let Some(reason) = state.poll_stale(consumer.start, &drift.edge.servable, budget, None, waiter) else {
					return Poll::Pending;
				};
				Some(reason)
			} else {
				stale
			};
			// Drop a group the drift budget has given up on and keep scanning, so one
			// poll walks a whole backlog off rather than handing it out group by group.
			if let Some(stale) = stale {
				self.advance_arrival(&consumer, taken);
				self.write_off_stale(consumer.start, consumer.content(), drift, stale);
				continue;
			}
			if self.lacks_head(&consumer) {
				self.advance_arrival(&consumer, taken);
				self.ask_head(consumer.start, waiter);
				continue;
			}
			return Poll::Ready(Ok(Walked::Found(self.reserve(Peeked {
				group: consumer,
				arrival: Some(taken),
				rank: None,
				owed: Vec::new(),
			}))));
		}
	}

	/// Pick in delivery order across live arrivals, backfill and heads. Judge the
	/// winner while still holding the cache lookup guard. When walking off the stale
	/// prefix, leave the first fresh group unconsumed for the actual pick.
	fn pick_arrival(
		&mut self,
		order: Order,
		drift: &Drift,
		stale_only: bool,
	) -> Option<(group::Consumer, Taken, Option<Stale>)> {
		let filled = self.next_filled(order);
		let head = self.next_head(order);
		if self.filter.owed.is_empty() && filled.is_none() && head.is_none() {
			return None;
		}
		let ascending = order == Order::Ascending;
		let state = self.state.read();
		let owed = Self::first_owed(&state, &mut self.filter, self.misses.as_deref_mut(), ascending);
		// A tie goes to the arrival.
		let keys = [
			owed.as_ref().map(|group| (group.start, Taken::Owed)),
			filled.as_ref().map(|group| (group.start, Taken::Filled)),
			head.as_ref().map(|group| (group.start, Taken::Head)),
		];
		let (key, taken) = keys.into_iter().flatten().reduce(|first, next| {
			let goes_first = if ascending { next.0 < first.0 } else { next.0 > first.0 };
			if goes_first { next } else { first }
		})?;
		let stale = state.gives_up(key, &drift.edge, drift.asked.at(key), self.filter.joined.at());
		drop(state);
		if stale_only && stale.is_none() {
			return None;
		}
		let consumer = match taken {
			Taken::Owed => owed?.peek(),
			Taken::Filled => filled?.peek(),
			Taken::Head => head?,
		};
		Some((consumer, taken, stale))
	}

	/// A recovery can land oldest first. The next cached group bounds this group's reach
	/// only until a closer successor lands. The probe watches the reader's own outstanding
	/// fills, including their refusals, so a shared fill beyond its window never parks it.
	/// Neither holds up a group this reader keeps.
	fn recovery_unaccounted(&self, key: u64, drift: &Drift, waiter: &kio::Waiter) -> bool {
		let Some(misses) = self.misses.as_ref() else {
			return false;
		};
		if self.key_order || self.filter.fetch || drift.named(key) == Duration::MAX {
			return false;
		}
		let state = self.state.read();
		if !state.data.upstream.anchors.received() || state.own_end(key).is_some() {
			return false;
		}
		if state.keeps(key, self.filter.joined.at()) {
			return false;
		}
		let Some(edge) = drift.edge.presentation(&state) else {
			return false;
		};
		if edge.key <= key.saturating_add(1) {
			return false;
		}
		// A header answers the fill before its first frame bounds the preceding group.
		// Look through finished empty groups to the next possible timestamp.
		let next = state.find_servable(&drift.edge.servable, key + 1, false, |slot| {
			if slot.group.start >= edge.key {
				return Some((edge.key, false));
			}
			if !slot.succeeds() {
				return None;
			}
			let pending = slot.group.poll_started(waiter).is_pending();
			(pending || slot.group.timestamp().is_some()).then_some((slot.group.start, pending))
		});
		let (until, pending) = next.unwrap_or((edge.key, false));
		pending || misses.wants(&(key + 1..until))
	}

	/// Owe the [`Filter::arrived`] groups this cursor reads, for [`Self::pick_arrival`] to pick
	/// from, emptying it. A group beyond the cap or outside the ranges is passed holding
	/// nothing: a widening finds it in the cache again. The first group to arrive places a live
	/// join, which may land above it, and a later one may settle where a time end falls. Returns
	/// whether that moved a placed window, and with it the servable edge a drift was judged against.
	pub(super) fn owe_arrivals(&mut self) -> bool {
		let moved = !self.filter.window.is_settled() && {
			self.sync();
			self.admit();
			// The snapshot saw the pending window, which serves everything.
			!self.filter.window.is_pending()
		};
		let floor = self.floor();
		let mut arrived = std::mem::take(&mut self.filter.arrived);
		for key in arrived.drain(..) {
			if key >= floor && self.admits(key) {
				self.filter.proven.forget(key..=key);
				self.filter.owed.insert(key..=key);
			}
		}
		// A catch-up walk can take in a whole cache at once: keep only what a wake that takes
		// in a few groups needs, so an idle reader holds no more than that.
		arrived.shrink_to(ARRIVED_KEPT);
		self.filter.arrived = arrived;
		self.prune_owed();
		moved
	}

	/// Forget every owed run no cached group is left in once the runs outnumber the cache's
	/// groups twice over. [`Self::first_owed`] drops such a run only on reaching it, which a
	/// newest-first read holding an old group may never do, so this keeps a run per cached
	/// group at O(1) per arrival amortized.
	pub(super) fn prune_owed(&mut self) {
		// A single run is already bounded even if the cache just emptied.
		if self.filter.owed.len() <= 1 {
			return;
		}
		let state = self.state.read();
		if self.filter.owed.len() <= state.data.lookup.len().saturating_mul(2)
			|| !state.serves_bounded(&self.filter.window)
		{
			return;
		}
		let gone: Vec<_> = (self.filter.owed.iter())
			.filter(|run| {
				!state
					.data
					.lookup
					.range((*run).clone())
					.any(|(_, slot)| slot.is_walked())
			})
			.cloned()
			.collect();
		drop(state);
		for run in gone {
			self.filter.owed.remove(run);
		}
	}

	/// Write off group `key`, which the drift budget gave up on, as dropped `Old`:
	/// skipped for a wider budget to offer again, unless the budget is at its bound or the
	/// track's max age gave it up.
	pub(super) fn write_off_stale(&mut self, key: u64, content: stats::Content, drift: &Drift, stale: Stale) {
		self.stale.add(content);
		if self.drops.is_some()
			&& let Some(end) = key.checked_add(1)
		{
			self.record
				.pending
				.insert(key..end, Pending::own(Hole::stale(drift.named_for(key, stale))));
		}
		match stale == Stale::MaxAge || drift.bound.is_some_and(|bound| drift.budget.at(key) >= bound) {
			// A re-offered group stale at the bound is final.
			true => self.record.skipped.remove(key),
			false => self.skip(key, drift.budget.at(key)),
		}
		// Whatever the window is now: narrowed to a bounded one later, it accounts for this
		// group by it, even once the group left the cache.
		if let Some(end) = key.checked_add(1) {
			self.record.written_off.insert(key..end);
			// Settled by the next retire unless still skipped.
			self.record.skipped.release(key);
		}
	}

	/// Move the arrival read past a group it read: out of the owed spans, the fills
	/// answered, or the heads asked.
	pub(super) fn advance_arrival(&mut self, group: &group::Consumer, taken: Taken) {
		// Committed past, handed out or not: this read no longer owes it, so pacing waits only
		// on the readers still holding it. See [`group::Handle::peek`].
		group.hold();
		let key = group.start;
		self.filter.returned.remove(&key);
		match taken {
			Taken::Owed => self.filter.owed.remove(key..=key),
			Taken::Filled => {
				if let Some(misses) = &mut self.misses {
					misses.take_filled(key);
				}
			}
			Taken::Head => {
				if let Some(heads) = &mut self.heads {
					heads.filled.remove(&key);
				}
			}
		}
	}

	/// Whether `group` is one this cursor hands out only from its first frame, which it
	/// lacks: the window is bounded, so it reads whole groups as a fetch would.
	pub(super) fn lacks_head(&self, group: &group::Consumer) -> bool {
		self.filter.window.end().is_some() && group.first_frame() > 0
	}

	/// Ask a fill for the head of `key`, as a fetch from frame 0 would, taking in an
	/// answer already at hand.
	pub(super) fn ask_head(&mut self, key: u64, waiter: &kio::Waiter) {
		let priority = self.subscription.read().policy().priority;
		let request = FetchOptions {
			options: group::Fetch {
				priority,
				frame_start: 0,
			},
			end: None,
		};
		// The cursor judges the answer against its window when it hands it out.
		// A group that arrived since this cursor's subscription asked may be its answer.
		let opened = self.subscription.opened();
		let mut fetching =
			Fetching::cached_or_queued(self.state.clone(), key, request, stats::Scope::default(), opened).unjudged();
		let heads = self.heads.get_or_insert_default();
		match kio::Task::poll(&mut fetching, waiter) {
			Poll::Pending => {
				heads.fetching.insert(key, fetching);
			}
			Poll::Ready(Ok(group)) => {
				self.filter.proven.forget(key..=key);
				heads.filled.insert(key, group);
			}
			Poll::Ready(Err(_)) => self.give_up_heads(std::iter::once(key..key.saturating_add(1))),
		}
	}

	/// Take in the heads answered, parking `waiter` on those still out, once per read. A
	/// head the reader's bounds no longer admit is let go: a widening offers its group again.
	pub(super) fn poll_heads(&mut self, waiter: &kio::Waiter) {
		let Some(mut heads) = self.heads.take() else { return };
		let floor = self.floor();
		let admitted = |key: &u64| *key >= floor && self.admits(*key);
		heads.fetching.retain(|key, _| admitted(key));
		heads.filled.retain(|key, _| admitted(key));
		let mut given_up = Vec::new();
		let proven = &mut self.filter.proven;
		heads
			.fetching
			.retain(|key, fetching| match kio::Task::poll(fetching, waiter) {
				Poll::Pending => true,
				Poll::Ready(Ok(group)) => {
					proven.forget(*key..=*key);
					heads.filled.insert(*key, group);
					false
				}
				Poll::Ready(Err(_)) => {
					given_up.push(*key..key.saturating_add(1));
					false
				}
			});
		self.heads = Some(heads);
		self.give_up_heads(given_up);
	}

	/// Whether, and why, the budget gave up group `key`, whose head an ordered read waits on,
	/// parking `waiter` on what may give it up later; see [`TrackState::poll_head_stale`].
	pub(super) fn poll_head_stale(&self, key: u64, drift: &Drift, waiter: &kio::Waiter) -> Option<Stale> {
		let budget = drift.asked.at(key);
		let polled = self.poll(waiter, |state| {
			Poll::Ready(Ok(state.poll_head_stale(key, &self.servable, budget, waiter)))
		});
		match polled {
			Poll::Ready(Ok(stale)) => stale,
			_ => None,
		}
	}

	/// Write off the heads still asked whose group went stale within this cursor's window,
	/// so a bounded read never waits on a fill for a group it would not hand out. The cursor
	/// judges what it hands out, so a head fill does not ([`Fetching::unjudged`]).
	pub(super) fn expire_heads(&mut self, drift: &Drift, waiter: &kio::Waiter) {
		let Some(heads) = &self.heads else { return };
		if heads.fetching.is_empty() {
			return;
		}
		let asked: Vec<u64> = heads.fetching.keys().copied().collect();
		let servable = self.servable.clone();
		let Poll::Ready(Ok(stale)) = self.poll(waiter, |state| {
			let stale: Vec<(u64, stats::Content, Stale)> = asked
				.iter()
				.filter_map(|&key| Some((key, state.poll_head_stale(key, &servable, drift.asked.at(key), waiter)?)))
				.map(|(key, stale)| {
					// An evicted headless copy counts as a group of unknown size.
					let content = match state.data.lookup.get(&key) {
						Some(slot) => slot.group.consume().content(),
						None => stats::Content {
							groups: 1,
							..Default::default()
						},
					};
					(key, content, stale)
				})
				.collect();
			Poll::Ready(Ok(stale))
		}) else {
			return;
		};
		for (key, content, stale) in stale {
			if let Some(heads) = &mut self.heads {
				heads.fetching.remove(&key);
			}
			// Counted here, so an ordered walk's pending conviction of it is not counted again.
			self.seek_pending.remove(&key);
			self.write_off_stale(key, content, drift, stale);
		}
	}

	/// Give up the groups whose head no fill can serve, as a refused miss is.
	pub(super) fn give_up_heads(&mut self, given_up: impl IntoIterator<Item = ops::Range<u64>>) {
		let mut given_up = given_up.into_iter().peekable();
		if given_up.peek().is_none() {
			return;
		}
		let misses = self.misses.get_or_insert_with(Box::default);
		let mut runs = Vec::new();
		for run in given_up {
			// Evicted while its head was out, the group may be asked again as a miss.
			misses.lose(&RangeSet::from_iter([run.clone()]));
			misses.give_up(run, &mut runs);
		}
		// A head the cursor found missing belonged to a group that existed.
		if self.drops.is_some() {
			for (run, _) in runs {
				DropCursor::give_up(&mut self.record, run, Hole::Drop);
			}
		}
	}

	/// The next head answered and not handed out yet, in `order`.
	pub(super) fn next_head(&self, order: Order) -> Option<group::Consumer> {
		let heads = self.heads.as_ref()?;
		let mut filled = heads.filled.values();
		match order {
			Order::Ascending => filled.next(),
			Order::Descending => filled.next_back(),
		}
		.cloned()
	}

	/// Pass groups another copy already handed out, without delivering or metering them. Whether
	/// that moved the cursor.
	pub(super) fn skip_ordered(&mut self, floor: u64) -> bool {
		if floor <= self.next_key {
			return false;
		}
		idle::Idle::disarm(&mut self.idle);
		self.filter.seek = None;
		self.next_key = floor;
		self.record.skipped.forget(0..floor);
		self.count_admitted();
		// A group delivered on another copy is not a stale skip on this one.
		if !self.seek_pending.is_empty() {
			self.seek_pending = self.seek_pending.split_off(&floor);
		}
		self.forget_heads_below(floor);
		true
	}

	/// Pass every key below `end` for good, as an ordered read whose bounded window ran out
	/// at `end`, or at its cap below that: a group created there later is late, so later reads
	/// end at once too. The groups it stepped over as stale are given up for good with them.
	pub(super) fn pass_end(&mut self, end: u64) {
		self.commit_seek_stale(end);
		self.skip_ordered(end);
		self.record.delivered.pass_below(end);
	}

	/// Let go of the heads asked below `next`, which an ordered read never goes back for:
	/// one still out would keep the read waiting on a fill it no longer polls.
	pub(super) fn forget_heads_below(&mut self, next: u64) {
		if let Some(heads) = &mut self.heads {
			heads.fetching = heads.fetching.split_off(&next);
			heads.filled = heads.filled.split_off(&next);
		}
	}

	/// The lowest servable group past the last one returned, walking off everything the
	/// drift budget has convicted on the way.
	pub(super) fn poll_peek_next(
		&mut self,
		scan: &mut Scan,
		waiter: &kio::Waiter,
	) -> Poll<Result<Option<Reservation>>> {
		loop {
			let next = self.next_key;
			self.sync();
			if let Some(err) = &self.filter.refused {
				return Poll::Ready(Err(err.clone()));
			}
			let floor = next.max(self.floor());
			// One scan for the whole poll, so walking a backlog off stays linear in its size.
			let revision = self.filter.revision;
			let (mut drift, moved) = self.probe(floor, false, waiter);
			// A time start's lookup the probe took in may have been refused.
			if let Some(err) = &self.filter.refused {
				return Poll::Ready(Err(err.clone()));
			}
			if moved {
				continue;
			}
			// An answer the probe took in placed a span under its own range's budget, which the
			// walk judges its groups by, not the one the window had before.
			if self.filter.revision != revision {
				drift = ready!(self.poll_drift(&self.servable, waiter))?;
			}
			if let Some(misses) = &mut self.misses {
				misses.pick_up();
			}
			if let Some(peeked) = ready!(self.poll_next_with(floor, &mut drift, scan, waiter))?.settled() {
				return Poll::Ready(Ok(peeked));
			}
		}
	}

	/// [`Self::poll_peek_next`] once synced, from `floor`, judging against `drift`.
	pub(super) fn poll_next_with(
		&mut self,
		mut floor: u64,
		drift: &mut Drift,
		scan: &mut Scan,
		waiter: &kio::Waiter,
	) -> Poll<Result<Walked>> {
		let end = self.end_key;
		self.poll_heads(waiter);
		// Where the gap below the candidate starts: groups stepped over as stale are cached.
		let mut from = floor;
		let mut owed = Vec::new();
		// Snapshot arrivals for poll_owed anew each batch. Appends between polls
		// are still ahead of us, so counting them as late could restart forever.
		let snapshot = |state: &TrackState| {
			let cache = &state.data;
			(
				cache.cached,
				cache.newest_produced,
				cache.fetched,
				cache.upstream.live_floor,
			)
		};
		let changed;
		let mut seen = None;
		if let Some(seek) = &self.filter.seek {
			let state = self.state.read();
			let cache = &state.data;
			changed = self.cache.changes().count;
			// A live arrival at or below the old newest bumps changed. Only a
			// fetch can take the scan past it, where even an append could land
			// below the saved position.
			if seek.changed == changed
				&& seek.fetched == cache.fetched
				&& (seek.newest == cache.newest_produced || seek.newest.is_some_and(|key| key >= seek.through))
				&& seek.live_floor == cache.upstream.live_floor
				&& seek
					.edges
					.into_iter()
					.flatten()
					.all(|(key, stamp)| state.holds(key, stamp))
			{
				floor = floor.max(seek.through.saturating_add(1));
				seen = Some(snapshot(&state));
			} else {
				self.filter.seek = None;
			}
		} else {
			changed = self.cache.changes().count;
		}
		let group = loop {
			self.reached = None;
			let window = &self.filter.window;
			let began = Cell::new(None);
			let polled = self.poll(waiter, |state| {
				began.set(Some(state.data.cached));
				let next = state.poll_next_in_range(floor, end, window);
				if next.is_pending() {
					self.park_tail(state, waiter);
				}
				next.map_ok(|group| (group, snapshot(state)))
			});
			self.ordered_seen = seen.map(|(cached, ..)| cached).or(began.get());
			// A moved window moved the servable edge `drift` was judged against. A feed found ended
			// settles the window first and starts over from the next key, as the arrival read does:
			// the window may now reach below groups this walk stepped over.
			let ended = matches!(polled, Poll::Ready(Ok((None, _))));
			if (ended || polled.is_pending()) && self.watch_time() {
				if ended {
					return Poll::Ready(Ok(Walked::Again));
				}
				*drift = ready!(self.poll_drift(&self.servable, waiter))?;
				continue;
			}
			// A head the walk passed as stale is owed no more, so its fill holds nothing: with no
			// later group to hand out, open feed or ended, it would hold a bounded read's end.
			if !matches!(polled, Poll::Ready(Ok((Some(_), _)))) {
				self.expire_heads(drift, waiter);
			}
			let (producer, cached) = ready!(polled)?;
			let (began, newest, fetched, live_floor) = *seen.get_or_insert(cached);
			let Some(producer) = producer else {
				// The feed ended, but a fill still owes a group. Its answer wakes us.
				if self.awaits_fill() {
					return Poll::Pending;
				}
				// Nothing reads the kept-out keys now: a read polled again asks anew.
				self.kept_out = None;
				// Deliberately no flush of `seek_pending` here: only a delivery commit
				// may count a conviction. This `None` can be an artifact of a floor
				// that will lower again. A conviction never committed is dropped
				// uncounted with the cursor.
				return Poll::Ready(self.end_read());
			};
			self.reached = Some(producer.start);
			// In order means a group a fill still owes below this one comes first. Its
			// answer, or giving it up, wakes us.
			if self
				.misses
				.as_ref()
				.and_then(|misses| misses.lowest_wanted())
				.is_some_and(|wanted| wanted < producer.start)
			{
				return Poll::Pending;
			}
			// Held only once handed out: a check below may park and drop it first.
			let group = producer.peek();

			// The first group to arrive places a live join, which may land above it, and a
			// later one may settle where a time end falls.
			if !self.filter.window.is_settled() {
				self.sync();
				// The snapshot saw the pending window, which serves everything.
				if !self.filter.window.is_pending() {
					*drift = ready!(self.poll_drift(&self.servable, waiter))?;
				}
				from = from.max(self.floor());
				if group.start < self.floor() || !self.filter.window.contains(group.start) {
					floor = floor.max(self.floor()).max(group.start.saturating_add(1));
					continue;
				}
			}

			// Skip stale groups in batches. Only handing out a group or passing the end
			// commits the skip, so the gap still starts at `from` after a yield.
			if let Some(stale) = ready!(self.poll_stale(group.start, drift, waiter))? {
				// Not counted yet: a conviction is not permanent (the budget can widen,
				// the edge can be evicted), so the group may still be delivered.
				// Re-snapshot on every re-examination so the eventual count reflects the
				// group's latest observed content.
				self.seek_pending
					.insert(group.start, (group.content(), drift.named_for(group.start, stale)));
				// Stepped over, a fill's answer is no longer the front: a group lapsed past it
				// is asked again. A wider budget finds it in the cache, or misses it afresh.
				if let Some(misses) = &mut self.misses {
					misses.take_filled(group.start);
				}
				floor = group.start.saturating_add(1);
				// Keep progress even when this copy finds a group: another copy may
				// yield before the reader takes it, and both share the scan budget.
				let seek = self.filter.seek.get_or_insert_with(|| {
					Box::new(Seek {
						through: group.start,
						newest,
						changed,
						fetched,
						live_floor,
						edges: [None; 2],
					})
				});
				seek.through = group.start;
				seek.newest = newest;
				for (saved, edge) in seek.edges.iter_mut().zip([&drift.edge.presentation, &drift.edge.whole]) {
					if let Some(Some(edge)) = edge.0.get() {
						*saved = Some((edge.key, edge.stamp));
					}
				}
				let Scan::Ordered(budget) = scan else { unreachable!() };
				if budget.poll_yield(waiter).is_pending() {
					*scan = Scan::Yielded;
					return Poll::Pending;
				}
				// Probe again before parking: nothing can wake us for an unasked refill.
				if self.misses.as_ref().is_some_and(|misses| misses.can_promote()) {
					return Poll::Ready(Ok(Walked::Again));
				}
				continue;
			}

			// In order means the group a waiting time start resolves to comes first, until the
			// budget gives up on it.
			if ready!(self.poll_time_start(from..group.start, drift, waiter)) {
				continue;
			}

			// In order means a group the live feed still owes below this one comes first,
			// until the budget gives up on it. Its landing, its drop, or that verdict wakes us.
			// One that landed since the walk passed its key goes first: walk again from the
			// gap's start, since it may sit below a group stepped over as stale.
			if ready!(self.poll_owed(from..group.start, began, drift, waiter, &mut owed))? {
				floor = from;
				self.filter.seek = None;
				seen = None;
				continue;
			}

			// A group missing its head comes from the fill asked for it, in its turn.
			let group = match self.lacks_head(&group) {
				false => group,
				true => {
					let key = group.start;
					if self
						.heads
						.as_ref()
						.is_none_or(|heads| !heads.fetching.contains_key(&key) && !heads.filled.contains_key(&key))
						&& self.misses.as_ref().is_none_or(|misses| misses.gone(key).is_none())
					{
						self.ask_head(key, waiter);
					}
					match self.heads.as_ref().and_then(|heads| heads.filled.get(&key)) {
						Some(head) => head.clone(),
						// Given up: past it, as past any group no fill can serve.
						None if self.misses.as_ref().is_some_and(|misses| misses.gone(key).is_some()) => {
							group.hold();
							floor = key.saturating_add(1);
							continue;
						}
						None => {
							// The budget gives it up while the fill is out, as [`Self::poll_stale`] would.
							let Some(stale) = self.poll_head_stale(key, drift, waiter) else {
								return Poll::Pending;
							};
							self.seek_pending
								.insert(key, (group.content(), drift.named_for(key, stale)));
							floor = key.saturating_add(1);
							continue;
						}
					}
				}
			};

			// A conviction the budget walked back: the group is handed over after all,
			// so it must never reach the stale count.
			self.seek_pending.remove(&group.start);
			break group;
		};

		Poll::Ready(Ok(Walked::Found(self.reserve(Peeked {
			group,
			arrival: None,
			rank: None,
			owed,
		}))))
	}

	pub(super) fn advance_key(
		&mut self,
		group: group::Consumer,
		owed: Vec<(ops::Range<u64>, Duration)>,
	) -> group::Consumer {
		self.filter.seek = None;
		self.next_key = group.start + 1;
		self.count_admitted();
		// The reader holds the group itself now, as on the arrival path.
		if let Some(misses) = &mut self.misses {
			misses.take_filled(group.start);
		}
		self.forget_heads_below(self.next_key);
		// The delivery commits everything the seek stepped over to reach this group.
		self.commit_seek_stale(self.next_key);
		if self.drops.is_some() {
			for (run, budget) in owed {
				DropCursor::give_up(&mut self.record, run, Hole::stale(budget));
			}
		}
		group.cache_refresh();
		self.deliver(group)
	}

	/// Count the key path's convictions below `committed` into [`Self::stale`],
	/// exactly once each.
	///
	/// A conviction only becomes a real skip once a delivery commits past it. Until then
	/// the entry waits in [`Self::seek_pending`], where a delivered group removes itself
	/// (see [`Self::poll_next_with`]). `committed` must be the key watermark (one
	/// past the last delivery), which only rises. The seek's floor is NOT that: it
	/// includes the local floor, which can be lowered again, and a conviction it flushed could
	/// then be delivered after all.
	pub(super) fn commit_seek_stale(&mut self, committed: u64) {
		let keep = self.seek_pending.split_off(&committed);
		for (key, (content, budget)) in std::mem::replace(&mut self.seek_pending, keep) {
			self.stale.add(content);
			// Given up for good now, so it is as reported as a write-off is: a key-order
			// reader tells its caller the group will not come.
			if self.drops.is_some()
				&& let Some(end) = key.checked_add(1)
			{
				self.record.pending.insert(key..end, Pending::own(Hole::stale(budget)));
			}
		}
	}
}

/// The spans of `run` outside the runs of a set, given as `covered`, the set's runs overlapping
/// it in the run's order, ascending or not, which is the order they come out in.
#[cfg(feature = "async")]
pub(super) fn gaps<'a>(
	run: &ops::RangeInclusive<u64>,
	ascending: bool,
	mut covered: impl Iterator<Item = &'a ops::RangeInclusive<u64>>,
) -> impl Iterator<Item = ops::RangeInclusive<u64>> {
	let (start, end) = (*run.start(), *run.end());
	// The next key in the run's order to pass, `None` once past its end.
	let mut next = Some(if ascending { start } else { end });
	std::iter::from_fn(move || {
		loop {
			let at = next?;
			let Some(covered) = covered.next() else {
				next = None;
				return Some(if ascending { at..=end } else { start..=at });
			};
			let gap = match ascending {
				true => covered.start().checked_sub(1).map(|below| at..=below),
				false => covered.end().checked_add(1).map(|above| above..=at),
			};
			next = match ascending {
				true => covered.end().checked_add(1).filter(|key| *key <= end),
				false => covered.start().checked_sub(1).filter(|key| *key >= start),
			};
			if let Some(gap) = gap.filter(|gap| !gap.is_empty()) {
				return Some(gap);
			}
		}
	})
}

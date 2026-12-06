//! A reader's misses: the keys it reads that the cache doesn't hold and the live feed
//! will never deliver, asked of the track's fills until each arrives or is given up.
//!
//! Nothing above the newest group the feed produced is a miss, since it arrives live, so a
//! fill is bounded by construction. Below it, a hole is a miss once the feed is past it:
//! under where the feed starts, or accounted for by the arrival ledger without being cached
//! (evicted, or a gap the feed skipped). A hole the ledger still waits for is deferred and
//! judged again as the feed moves, or once its wait ends: the arrival grace, bounded by
//! [`crate::ledger::GRACE`] when nothing else bounds it, so every hole is asked in finite time.
//!
//! Each key is judged once, except a group evicted after the reader judged it cached or a
//! fill answered it, and before it took it: a miss again, asked again however often it is
//! evicted while the pool has room to hold it, since a key a reader is owed is never lost to
//! the cache. Each refill then reaches a reader: the fill holding the reader's next key holds
//! the first group it answered until the reader takes it (see [`super::held`]). In a pool its
//! live edges hold past its capacity, nothing is held, so an answer evicted before the reader
//! took it is given up rather than fetched again forever.
//!
//! A start is no promise, since a group below it may still arrive late. A hole under it is
//! asked at once, but a refusal is final only once the ledger gives up on it too; until
//! then the live feed may still deliver it. Under a received copy's start, only what the
//! reader may still want is a hole: see [`Misses::judge`].

use std::{
	collections::{BTreeMap, BTreeSet, VecDeque},
	ops::{self, RangeInclusive},
	sync::{Arc, Mutex, PoisonError},
	task::{Poll, Wake, Waker},
	time::Duration,
};

use crate::util::Idle;
use rangemap::{RangeInclusiveSet, RangeMap, RangeSet};

use super::super::delivered::Delivered;
use super::super::subscription::{Budget, Cover};
pub(super) use super::fill::Asking;
use super::fill::{Ask, FillState, Join};
use super::{Drift, Hole, Order, Position, TrackState};

/// What a probe judges against: the span read, the feed's newest group, where the feed
/// and readers start, and the drops revision.
type JudgedAt = (u64, u64, Option<u64>, Option<u64>, Option<u64>, super::FeedStart, u64);

/// A window whose ranges all end: where, and whether it is a fetch.
#[derive(Clone, Copy, Debug)]
pub(super) struct Bound {
	/// The exclusive end.
	pub end: u64,
	/// Whether it reads only the groups it names, as a fetch does (see
	/// [`Subscription::history`](super::Subscription::history)).
	pub fetch: bool,
}

/// The misses of one cursor, judged as what it reads or the feed moves.
#[derive(Default)]
pub(super) struct Misses {
	/// What the last probe judged against. A probe that sees the same skips judging.
	at: Option<JudgedAt>,
	ledger_revision: u64,
	drops_revision: u64,
	budget: Option<Budget>,
	grace: Option<Duration>,
	ended: bool,
	/// The keys judged already, within what the reader reads up to the newest group.
	judged: RangeSet<u64>,
	/// Holes the live feed may still deliver, revisited on a ledger change or deadline.
	deferred: Deferred,
	/// Asked under the feed's start and refused, never asked again: given up once the feed
	/// gives up on them, unless they arrive first.
	refused: RangeSet<u64>,
	/// The fills this reader waits on, under the ids `holders` names them by.
	joins: BTreeMap<u64, Join>,
	/// The join holding each key: a reader's joins hold disjoint groups, so a change
	/// touches only the joins holding what it changes, never every fill the reader asked.
	holders: RangeMap<u64, u64>,
	/// The join holding the next key this reader takes in its order, which alone has its fill
	/// hold a group for it: a reader holds one group at most, however many fills it waits on.
	front: Option<u64>,
	/// What each join parks on, under its id: a waiter of its own, which records that its
	/// fill answered before waking the reader, so [`Self::resolve`] looks only at the fills
	/// that answered, never at every fill still out.
	parked: BTreeMap<u64, kio::Waiter>,
	/// The joins whose fills answered since the reader last looked.
	answered: Arc<Answered>,
	/// The id the next join takes.
	next_join: u64,
	/// What the reader asked its fills with last.
	asking: Option<Asking>,
	/// The keys still owed by a fill: those of `joins` unanswered, and `unasked`.
	wanted: RangeSet<u64>,
	/// The last scan of outstanding fills, retained only while some remain.
	expiry: Option<Box<Expiry>>,
	/// The part of `wanted` no fill was asked for yet: past the reader's allowance of asks
	/// (see [`Self::allowance`]).
	unasked: RangeSet<u64>,
	/// The rest of `wanted`, asked and unanswered, as runs: one per ask, fewer where asks
	/// adjoin. Each is a gap the reader's record keeps until its fills answer, so their count
	/// is what [`Self::allowance`] bounds. Answered and not taken yet does not count: that is
	/// a cached group, which the pool bounds.
	asked: RangeSet<u64>,
	/// Answered by a fill and cached, not handed out yet.
	filled: BTreeSet<u64>,
	/// What each join's fill answered that a drop poll took in, told to the fill only once a
	/// read picks it up (see [`Self::pick_up`]).
	picked: BTreeMap<u64, RangeSet<u64>>,
	/// Never asked again: named dropped to the reader.
	given_up: RangeSet<u64>,
	/// The part of `given_up` a fill answered was never produced: reported skipped, not
	/// dropped, whatever the cache still records of it.
	skipped: RangeSet<u64>,
	/// The part of `given_up` judged stale, with the budget each run was judged under: a
	/// wider budget asks it again (see [`Self::widen`]), and so does terms that no longer
	/// settle a verdict adopted from the track (see [`Self::retake`]).
	stale: RangeMap<u64, Stale>,
	/// The budget and coverage the adopted verdicts in `stale` were last found to settle
	/// under, `None` while it holds none.
	adopted_under: Option<(Budget, super::Coverage)>,
	/// No wider than the narrowest budget in `stale`, so [`Self::widen`] looks only when a
	/// budget wider than it could take a run back.
	narrowest: Option<Duration>,
	/// The window revision and cap what this holds was last clipped to, with the window's
	/// missable groups then, `None` while every group was.
	clipped: Option<(u64, Option<u64>, Option<Cover>)>,
	/// The window's missable groups the last probe judged against, `None` while every group
	/// was, so a moved window diffs this snapshot against its own and judges only what moved.
	view: Option<Cover>,
	/// Where the track leaves what it evicts that this reader judged cached, once it judged.
	inbox: Option<Inbox>,
	/// The track's eviction count this reader last emptied its inbox at.
	evictions: u64,
	/// The last key of the highest received stale run above the newest group that this
	/// reader cannot trust, as of [`Self::unknown_at`]; see [`Self::unknown`].
	unknown: Option<u64>,
	/// The drops revision, budget, and coverage [`Self::unknown`] was found under: while the
	/// terms hold, only the runs changed since are looked at.
	unknown_at: Option<(u64, Budget, super::Coverage)>,
	/// The [`Forgotten`] revision this reader judged again up to.
	forgotten: u64,
	/// The groups the last probe's bound reached that a subscription still feeds, above the
	/// newest group: awaited from the feed rather than missed (see
	/// [`TrackState::bounded_misses`]).
	awaited: RangeSet<u64>,
	/// Whether the reader is a fetch, as of the last probe: only a fetch asks for the groups no
	/// subscription feeds, since a subscriber's own ranges feed it once the upstream catches up.
	fetch: bool,
	/// The `TrackState::fed_revision` a fetch last judged under: a group the feed stops covering
	/// is no longer one to wait for.
	fed_revision: u64,
}

/// Reuse the last fill scan until its track, terms, groups, or earliest deadline change.
struct Expiry {
	track: kio::Watch<TrackState>,
	budget: Budget,
	edge: super::Edge,
	wall: Option<crate::clock::Instant>,
	idle: kio::Bridge<Option<Box<Idle>>>,
}

/// A stale verdict a reader holds: the budget it was judged under, and whose judgement it is.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Stale {
	budget: Duration,
	/// The upstream's cap when the track's drop was adopted as this reader's verdict, `None`
	/// inside for a drop with none; `None` for the reader's own judgement. An adopted verdict
	/// rests on what the upstream saw, so it stands only while the reader still settles on it.
	adopted: Option<Option<u64>>,
}

impl Stale {
	fn own(budget: Duration) -> Self {
		Self { budget, adopted: None }
	}

	/// Whether this verdict over a run from `start` still settles a reader judging as `drift`,
	/// which only an adopted one can stop doing: the reader's own judgement stands on its own.
	fn settles(&self, start: u64, drift: &Drift) -> bool {
		match self.adopted {
			None => true,
			Some(cap) => drift.settles(start, &Hole::stale(self.budget).capped(cap)),
		}
	}

	/// The part of `run` this verdict no longer settles `drift` for. A later start needs
	/// fewer groups above it read, so a run settles from some start on: only the part below
	/// it is open again, the way the track's drop is clipped to what settles.
	fn unsettled(&self, run: &ops::Range<u64>, drift: &Drift) -> ops::Range<u64> {
		let (mut low, mut high) = (run.start, run.end);
		while low < high {
			let mid = low + (high - low) / 2;
			match self.settles(mid, drift) {
				true => high = mid,
				false => low = mid + 1,
			}
		}
		run.start..low
	}
}

/// A run of misses the reader gives up, with the verdict the drop cursor names.
pub(super) type GivenUp = Vec<(ops::Range<u64>, Hole)>;

/// The joins whose fills changed their answer, recorded by each join's own waiter before it
/// wakes the reader's tasks.
///
/// Every waiter the reader resolved with since the last answer wakes, as each would had it
/// polled the fills itself: a read parked behind its idle gate and a drop poll each resolve
/// with a waiter of their own, and an answer only one of them saw would leave the other
/// parked on a want already settled.
#[derive(Default)]
struct Answered {
	ids: Mutex<BTreeSet<u64>>,
	tasks: Mutex<kio::WaiterList>,
}

/// Wakes the reader once join `id`'s fill answers, recording which join it was.
struct JoinWake {
	id: u64,
	answered: Arc<Answered>,
}

impl Wake for JoinWake {
	fn wake(self: Arc<Self>) {
		self.wake_by_ref();
	}

	fn wake_by_ref(self: &Arc<Self>) {
		// Recorded before the task wakes, so the resolve it triggers sees the change.
		let answered = &self.answered;
		answered
			.ids
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.insert(self.id);
		// Woken with no lock held: an executor may poll inline.
		let mut tasks = answered.tasks.lock().unwrap_or_else(PoisonError::into_inner).take();
		tasks.wake();
	}
}

/// How many runs [`Forgotten`] keeps apart before it coalesces the oldest.
const FORGOTTEN_KEPT: usize = 4;

/// The runs a track reclaimed from its drop set, by revision, for each reader to judge again
/// what it judged inside them. Past [`FORGOTTEN_KEPT`] runs the oldest two coalesce into the
/// span covering both under the newer revision, so this stays a few entries however much is
/// forgotten, and a reader that fell behind judges a wider span again, never a narrower one.
#[derive(Default)]
pub(super) struct Forgotten {
	runs: std::collections::VecDeque<(u64, ops::Range<u64>)>,
	revision: u64,
}

impl Forgotten {
	/// Record `run` as forgotten.
	pub fn record(&mut self, run: ops::Range<u64>) {
		self.revision += 1;
		self.runs.push_back((self.revision, run));
		if self.runs.len() > FORGOTTEN_KEPT
			&& let Some((_, oldest)) = self.runs.pop_front()
			&& let Some((_, next)) = self.runs.front_mut()
		{
			*next = oldest.start.min(next.start)..oldest.end.max(next.end);
		}
	}

	/// The runs forgotten after `revision`, possibly wider, with the revision they bring a
	/// reader to.
	fn since(&self, revision: u64) -> (impl Iterator<Item = ops::Range<u64>> + '_, u64) {
		let runs = self
			.runs
			.iter()
			.filter(move |(at, _)| *at > revision)
			.map(|(_, run)| run.clone());
		(runs, self.revision)
	}
}

/// The current deferred runs, indexed by key and by their next judgement deadline.
/// Splits remove the old age entry before publishing either piece; no stale timers remain.
#[derive(Default)]
struct Deferred {
	runs: BTreeMap<u64, (u64, Option<crate::clock::Instant>)>,
	ages: BTreeSet<(crate::clock::Instant, u64)>,
}

impl Deferred {
	fn put(&mut self, run: ops::Range<u64>, at: Option<crate::clock::Instant>) {
		if run.is_empty() {
			return;
		}
		if let Some(at) = at {
			self.ages.insert((at, run.start));
		}
		self.runs.insert(run.start, (run.end, at));
	}

	fn take(&mut self, start: u64) -> (u64, Option<crate::clock::Instant>) {
		let (end, at) = self.runs.remove(&start).expect("an indexed deferred run");
		if let Some(at) = at {
			self.ages.remove(&(at, start));
		}
		(end, at)
	}

	fn remove(&mut self, run: ops::Range<u64>) {
		if run.is_empty() {
			return;
		}
		let first = self
			.runs
			.range(..=run.start)
			.next_back()
			.filter(|(_, (end, _))| *end > run.start)
			.map_or(run.start, |(start, _)| *start);
		let starts: Vec<_> = self.runs.range(first..run.end).map(|(start, _)| *start).collect();
		for start in starts {
			let (end, at) = self.take(start);
			self.put(start..end.min(run.start), at);
			self.put(start.max(run.end)..end, at);
		}
	}

	fn insert(&mut self, mut run: ops::Range<u64>, at: Option<crate::clock::Instant>) {
		if run.is_empty() {
			return;
		}
		self.remove(run.clone());
		if let Some((&start, &(end, previous))) = self.runs.range(..run.start).next_back()
			&& end == run.start
			&& previous == at
		{
			self.take(start);
			run.start = start;
		}
		if let Some(&(end, next)) = self.runs.get(&run.end)
			&& next == at
		{
			self.take(run.end);
			run.end = end;
		}
		self.put(run, at);
	}

	fn overlapping(&self, run: ops::Range<u64>) -> impl Iterator<Item = ops::Range<u64>> + '_ {
		let first = self
			.runs
			.range(..=run.start)
			.next_back()
			.filter(|(_, (end, _))| *end > run.start)
			.map_or(run.start, |(start, _)| *start);
		self.runs
			.range(first..run.end)
			.map(move |(&start, &(end, _))| start.max(run.start)..end.min(run.end))
	}

	fn due(&mut self, now: crate::clock::Instant) -> RangeSet<u64> {
		let mut due = RangeSet::new();
		while let Some(&(at, start)) = self.ages.first() {
			if at > now {
				break;
			}
			let (end, _) = self.take(start);
			due.insert(start..end);
		}
		due
	}

	fn deadline(&self) -> Option<crate::clock::Instant> {
		self.ages.first().map(|(at, _)| *at)
	}
	fn clear(&mut self) {
		self.runs.clear();
		self.ages.clear();
	}
}

/// The part of `hole` the track's drops leave open for a reader under `drift`: a received
/// stale run that does not settle it is no verdict for it (see `Drift::settles`), so it asks
/// the group again.
pub(super) fn unsettled(state: &TrackState, hole: ops::Range<u64>, drift: &Drift) -> RangeSet<u64> {
	let mut left = RangeSet::new();
	left.insert(hole.clone());
	// Only what overlaps the hole, so judging every run costs each one the same.
	for (run, gone) in state.drops.overlapping(&hole) {
		if drift.settles(run.start.max(hole.start), gone) {
			left.remove(run.clone());
		}
	}
	left
}

impl Misses {
	/// The lowest key still to come from a fill: asked, or answered and not handed out.
	pub fn lowest(&self) -> Option<u64> {
		let wanted = self.wanted.iter().next().map(|run| run.start);
		let filled = self.filled.first().copied();
		match (wanted, filled) {
			(Some(a), Some(b)) => Some(a.min(b)),
			(a, b) => a.or(b),
		}
	}

	/// The highest key still to come from a fill.
	fn highest(&self) -> Option<u64> {
		let wanted = self.wanted.iter().next_back().map(|run| run.end - 1);
		wanted.max(self.filled.last().copied())
	}

	/// Forget `lost`, which the reader no longer reads: its fills no longer owe it those
	/// groups.
	fn lose(&mut self, lost: &RangeSet<u64>) {
		for run in lost.iter() {
			let filled: Vec<u64> = self.filled.range(run.clone()).copied().collect();
			for key in filled {
				self.filled.remove(&key);
			}
			self.unwant(run.clone());
		}
		self.release(lost);
	}

	/// Whether no fill can answer this reader and no gap is timed: nothing joined, nothing
	/// left to ask, nothing deferred. Its probe then has nothing to resolve.
	pub fn is_idle(&self) -> bool {
		self.joins.is_empty() && self.unasked.is_empty() && self.deferred.runs.is_empty()
	}

	/// Whether a fill still owes this reader a group.
	pub fn is_waiting(&self) -> bool {
		!self.wanted.is_empty()
	}

	/// Whether a fill answered a group not handed out yet.
	pub fn has_filled(&self) -> bool {
		!self.filled.is_empty()
	}

	/// The groups at or above `from` a fill answered and not handed out yet, lowest first,
	/// including any evicted since that [`Self::next_filled`] has yet to prune.
	pub fn filled_from(&self, from: u64) -> impl Iterator<Item = u64> + '_ {
		self.filled.range(from..).copied()
	}

	/// The groups in `keys` a fill answered and not handed out yet, lowest first.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub fn filled_in(&self, keys: std::ops::RangeInclusive<u64>) -> impl DoubleEndedIterator<Item = u64> + '_ {
		self.filled.range(keys).copied()
	}

	/// Whether a fill still owes this reader a group in `groups`.
	pub fn wants(&self, groups: &ops::Range<u64>) -> bool {
		!groups.is_empty() && self.wanted.overlaps(groups)
	}

	/// The lowest key asked and not answered yet.
	pub fn lowest_wanted(&self) -> Option<u64> {
		self.wanted.iter().next().map(|run| run.start)
	}

	/// Everything given up so far, for a drop cursor created after.
	pub fn given_up(&self) -> &RangeSet<u64> {
		&self.given_up
	}

	/// The part of [`Self::given_up`] never produced, reported skipped.
	pub fn skipped(&self) -> &RangeSet<u64> {
		&self.skipped
	}

	/// The stale verdicts still held, in key order.
	pub fn stale_runs(&self) -> impl Iterator<Item = &ops::Range<u64>> {
		self.stale.iter().map(|(run, _)| run)
	}

	/// The exclusive end of the run from `key` this reader's fills refused or it gave
	/// up, `None` when it may still be read.
	pub fn gone(&self, key: u64) -> Option<u64> {
		[&self.refused, &self.given_up]
			.into_iter()
			.find_map(|runs| runs.get(&key))
			.map(|run| run.end)
	}

	/// The next answered group still cached in `order`. One evicted before it was read is
	/// added to `lost`, for the reader to ask again, since a key it is owed is never lost to
	/// the cache while the pool has room to hold it (see [`Self::reask`]); one aborted since
	/// is given up.
	pub fn next_filled(
		&mut self,
		state: &TrackState,
		order: Order,
		lost: &mut RangeSet<u64>,
		given_up: &mut GivenUp,
	) -> Option<crate::group::Handle> {
		loop {
			let key = match order {
				Order::Ascending => self.filled.first(),
				Order::Descending => self.filled.last(),
			}
			.copied()?;
			if let Some(slot) = state.lookup.get(&key).filter(|slot| slot.serves_end()) {
				return Some(slot.serving().clone());
			}
			self.filled.remove(&key);
			let mut gone = RangeSet::new();
			gone.insert(key..key + 1);
			let unfit = self.unfit(&gone);
			self.release(&gone);
			match state.lookup.contains_key(&key) {
				true => self.give_up(key..key + 1, given_up),
				false => lost.extend(self.reask(state, gone, unfit, given_up)),
			}
		}
	}

	/// Let go of every group a fill answered, for a reader that never reads them: the cache
	/// holds them, and their fills may serve the rest.
	pub fn let_go_filled(&mut self) {
		let filled: RangeSet<u64> = std::mem::take(&mut self.filled)
			.into_iter()
			.map(|key| key..key + 1)
			.collect();
		self.release(&filled);
		self.pick_up();
	}

	/// Offer `key`, a fill's answer still cached, again: a widened budget owes it once more, or
	/// a read handed it back unread.
	pub fn refill(&mut self, key: u64) {
		self.filled.insert(key);
	}

	/// Take `key` as handed out, if a fill answered it.
	pub fn take_filled(&mut self, key: u64) {
		if self.filled.remove(&key) {
			let mut lost = RangeSet::new();
			lost.insert(key..key + 1);
			self.release(&lost);
		}
	}

	/// Hold `joins` until each fill answers and the reader takes what it filled.
	fn hold(&mut self, joins: Vec<Join>) {
		for join in joins {
			debug_assert!(
				self.holders.overlapping(&join.groups).next().is_none(),
				"a reader asks only for what no join holds"
			);
			let id = self.next_join;
			self.next_join += 1;
			self.holders.insert(join.groups.clone(), id);
			self.joins.insert(id, join);
			let wake = Arc::new(JoinWake {
				id,
				answered: self.answered.clone(),
			});
			self.parked.insert(id, kio::Waiter::new(Waker::from(wake)));
			// Looked at once, which parks it.
			self.answered
				.ids
				.lock()
				.unwrap_or_else(PoisonError::into_inner)
				.insert(id);
		}
		self.refront();
	}

	/// Stop holding `lost` in the joins holding any of it, so their fills no longer owe it
	/// this reader, and drop each join left holding nothing.
	fn release(&mut self, lost: &RangeSet<u64>) {
		for run in lost.iter() {
			while let Some((held, &id)) = self.holders.overlapping(run).next() {
				// Only this piece: a join split by an earlier release has other pieces in
				// `lost`, and each must still find the join when its turn comes.
				let piece = held.start.max(run.start)..held.end.min(run.end);
				self.holders.remove(piece.clone());
				let join = self.joins.get_mut(&id).expect("a holder names a join");
				join.release(&RangeSet::from_iter([piece]));
				if join.is_empty() {
					self.joins.remove(&id);
					self.parked.remove(&id);
					self.picked.remove(&id);
				}
			}
		}
		self.refront();
	}

	/// Ask every fill this reader waits on with `asking` from now on, queued or taken.
	pub fn update(&mut self, asking: &Asking) {
		if self.asking.as_ref() == Some(asking) {
			return;
		}
		self.asking = Some(*asking);
		for join in self.joins.values_mut() {
			join.update(asking);
		}
		self.refront();
	}

	/// Front the join holding the next key this reader takes in its order, after its joins or
	/// its order changed.
	fn refront(&mut self) {
		let mut holders = self.holders.iter();
		let next = match self.asking.map_or(Order::Ascending, |asking| asking.order) {
			Order::Ascending => holders.next(),
			Order::Descending => holders.next_back(),
		}
		.map(|(_, id)| *id);
		if next == self.front {
			return;
		}
		if let Some(join) = self.front.and_then(|id| self.joins.get_mut(&id)) {
			join.set_front(false);
		}
		if let Some(join) = next.and_then(|id| self.joins.get_mut(&id)) {
			join.set_front(true);
		}
		self.front = next;
	}

	/// Forget what the reader no longer reads: below `from`, or outside `admitted`, its window
	/// at `revision` below the exclusive `cap`, whose missable groups are `view`. Its fills no
	/// longer owe it those groups, and one nobody waits on is withdrawn once its last join goes.
	///
	/// Clips to the window only once it moves, since everything taken in since lies inside it,
	/// so a poll under the same window costs only what falls below a raised floor. A move of
	/// only the window's time ends costs what their runs no longer cover where this holds
	/// anything, never every run of the window.
	pub fn retain(
		&mut self,
		(from, revision, cap): (u64, u64, Option<u64>),
		view: Option<&Cover>,
		admitted: impl FnOnce() -> RangeInclusiveSet<u64>,
	) {
		let clipped = self.clipped.replace((revision, cap, view.cloned()));
		// A join holds only what is still wanted or filled.
		let Some(lowest) = self.lowest() else {
			return;
		};
		let moved = match &clipped {
			Some((clipped, at, _)) if (*clipped, *at) == (revision, cap) => Some(Vec::new()),
			Some((_, at, Some(old))) if *at == cap => {
				let highest = self.highest().unwrap_or(lowest);
				view.map(|view| old.gained(view, from, highest))
			}
			_ => None,
		};
		if let Some(lost) = moved {
			if lowest < from {
				self.filled = self.filled.split_off(&from);
				self.unwant(0..from);
				let mut below = RangeSet::new();
				below.insert(0..from);
				self.release(&below);
			}
			let lost: RangeSet<u64> = lost
				.into_iter()
				.map(|run| *run.start()..run.end().saturating_add(1))
				.collect();
			if !lost.is_empty() {
				self.lose(&lost);
			}
			return;
		}
		let admitted = &admitted();
		let outside = |key: u64| key < from || !admitted.contains(&key);
		self.filled.retain(|key| !outside(*key));
		let mut kept = RangeSet::new();
		for run in self.wanted.iter() {
			for inside in clip(run.clone(), from, admitted) {
				kept.insert(inside);
			}
		}
		self.wanted = kept;
		for owed in [&mut self.unasked, &mut self.asked] {
			*owed = owed.iter().flat_map(|run| clip(run.clone(), from, admitted)).collect();
		}
		// By everything held, not just what is unanswered: a filled group not taken yet is
		// held too.
		let mut lost = RangeSet::new();
		for (held, _) in self.holders.iter() {
			let inside: RangeSet<u64> = clip(held.clone(), from, admitted).into_iter().collect();
			lost.extend(inside.gaps(held));
		}
		self.release(&lost);
	}

	/// Take in what the joined fills answered, waking `waiter` once the rest do. Returns the
	/// runs to ask again: accepted and evicted before this reader took them in, while the pool
	/// has room to hold them (see [`Self::reask`]).
	///
	/// Looks only at the joins whose fills answered since the last call, and the joins new
	/// since, so a reader waiting on thousands of fills costs the ones that answered.
	pub fn resolve(
		&mut self,
		state: &kio::Consumer<TrackState>,
		given_up: &mut GivenUp,
		waiter: &kio::Waiter,
	) -> RangeSet<u64> {
		let mut retry = RangeSet::new();
		let mut unfit = RangeSet::new();
		self.answered
			.tasks
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.register(waiter);
		// Taken after registering: an answer landing since wakes the waiter registered above.
		let ids = std::mem::take(&mut *self.answered.ids.lock().unwrap_or_else(PoisonError::into_inner));
		let mut ids = ids.into_iter().peekable();
		while let Some(&id) = ids.peek() {
			let (Some(join), Some(parked)) = (self.joins.get(&id), self.parked.get(&id)) else {
				ids.next();
				continue;
			};
			let wanted: RangeSet<u64> = join
				.held()
				.iter()
				.flat_map(|held| {
					self.wanted
						.overlapping(held)
						.map(move |run| run.start.max(held.start)..run.end.min(held.end))
				})
				.collect();
			if wanted.is_empty() {
				ids.next();
				continue;
			}
			// Only what is unanswered: a join holding only filled groups until they are taken
			// has nothing to answer.
			// What a fill that ended left unanswered, rather than what it accepted.
			let mut unanswered = RangeSet::new();
			let answers = match join.outcome().poll(parked, |outcome| {
				let answered = outcome.within(&wanted);
				match answered.is_empty() {
					true => Poll::Pending,
					false => Poll::Ready(answered),
				}
			}) {
				Poll::Ready(Ok(answers)) => answers,
				// Ended without answering the rest: its handlers went away. Whatever the cache
				// holds by now is served from it, and the rest is given up, as for an accept.
				Poll::Ready(Err(closed)) => {
					let mut answers = closed.within(&wanted);
					let mut left = wanted.clone();
					for (groups, _) in &answers {
						left.remove(groups.clone());
					}
					answers.extend(left.iter().map(|run| (run.clone(), Ok(()))));
					unanswered = left;
					answers
				}
				Poll::Pending => {
					ids.next();
					continue;
				}
			};
			// Read only after the outcome's lock is released.
			let state = state.read();
			// What is answered is no longer owed this reader, except a filled group: held until
			// taken, so its source keeps writing it while the reader picks it up.
			let mut taken = RangeSet::new();
			let mut seen = RangeSet::new();
			for (groups, answer) in answers {
				self.unwant(groups.clone());
				taken.insert(groups.clone());
				match answer {
					Ok(()) => {
						seen.insert(groups.clone());
						// What the cache holds is filled. The rest of what a fill that ended left
						// unanswered is settled by run, since it may span far more groups than
						// were ever cached; an accepted group evicted before this reader took it
						// in is asked again, since a key it is owed is never lost to the cache.
						// Walked by the groups cached, not by key: a group accepted below the fill's
						// start answers every key up to it.
						let mut evicted = RangeSet::new();
						if !unanswered.overlaps(&groups) {
							let mut from = groups.start;
							for &key in state.lookup.range(groups.clone()).map(|(key, _)| key) {
								if from < key {
									evicted.insert(from..key);
								}
								from = key + 1;
							}
							if from < groups.end {
								evicted.insert(from..groups.end);
							}
						}
						for run in evicted.gaps(&groups) {
							retry.extend(self.settle(&state, run, given_up));
						}
						for (&key, slot) in state.lookup.range(groups) {
							if slot.serves_end() {
								self.filled.insert(key);
								taken.remove(key..key + 1);
							}
						}
						unfit.extend(self.unfit(&evicted));
						retry.extend(evicted);
						// Seen cached, though judging may not run again before it is evicted.
						if let Some(inbox) = &self.inbox {
							inbox.saw(state.cached);
						}
					}
					// Never produced: passed over, not lost, however soon the cache forgets the skip.
					Err((_, Some(Hole::Skip))) => {
						for hole in holes(&state, groups) {
							self.give_up_skipped(hole, given_up);
						}
					}
					// A drop the track recorded is named by the drop cursor already. The source
					// answered, so a group lost to the cache since is its verdict too.
					Err(_) => {
						for run in self.settle(&state, groups, given_up).iter() {
							self.give_up(run.clone(), given_up);
						}
					}
				}
			}
			drop(state);
			if !seen.is_empty() {
				self.picked.entry(id).or_default().extend(seen);
			}
			self.release(&taken);
			// Judged again: the same join may have more to answer, or park the waiter now.
		}
		// A refusal held while the feed may still deliver its groups is judged again once
		// the feed gives up on them, which nothing else wakes this reader for. Registered
		// whether or not the deadline moved here: `ask` settles what no handler can take
		// before this runs, and the judge registered only the deadline it saw. One already
		// passed is the judge's to take up, which runs once the feed's start resolves: armed
		// again, it would wake this reader at once, every poll, while nothing can change.
		if let Some(at) = self.deferred.deadline() {
			let state = state.read();
			if at > state.cache.pool().now_wall() {
				state.cache.watch_wall(at, waiter);
			}
		}
		match retry.is_empty() {
			true => retry,
			false => self.reask(&state.read(), retry, unfit, given_up),
		}
	}

	/// The keys of `lost` that a fill this reader joined held when a debt evicted them, with
	/// no room to hold them again: read from the joins still holding them, so before they let
	/// go.
	fn unfit(&self, lost: &RangeSet<u64>) -> RangeSet<u64> {
		let mut unfit = RangeSet::new();
		for run in lost.iter() {
			for (held, id) in self.holders.overlapping(run) {
				let piece = held.start.max(run.start)..held.end.min(run.end);
				let join = self.joins.get(id).expect("a holder names a join");
				unfit.extend(join.outcome().read().unfit(&piece).iter().cloned());
			}
		}
		unfit
	}

	/// What of `lost`, answered and evicted before this reader took it, to ask again: what a
	/// fill could hold this time, so it reaches the reader. The rest is given up: writing it
	/// puts the pool past its capacity, and the debt that write runs up evicts it again,
	/// forever. That is `unfit`, what its fills held when a debt evicted it with no room to
	/// hold it again (see [`Self::unfit`]), and what [`TrackState::unholdable`] says of the rest.
	fn reask(
		&mut self,
		state: &TrackState,
		mut lost: RangeSet<u64>,
		mut unholdable: RangeSet<u64>,
		given_up: &mut GivenUp,
	) -> RangeSet<u64> {
		for run in lost.iter() {
			unholdable.extend(state.unholdable(run.clone()));
		}
		for run in unholdable.iter() {
			lost.remove(run.clone());
			self.give_up(run.clone(), given_up);
		}
		lost
	}

	/// Tell each fill this reader joined that a read picked up what it answered, so its
	/// handler may serve the next group. Only a read: a drop poll takes in answers too, from
	/// a publisher that may be unable to send the groups, which must not pace the fill.
	pub fn pick_up(&mut self) {
		for (id, groups) in std::mem::take(&mut self.picked) {
			self.joins[&id].saw(&groups);
		}
	}

	/// The last key of the highest received stale run above the newest group that `drift`
	/// does not settle. While the terms hold and the run it found still stands, only the runs
	/// changed since are looked at, so a drop costs each reader the runs it touches.
	fn unknown(&mut self, state: &TrackState, drift: &Drift) -> Option<u64> {
		let above = |run: &ops::Range<u64>| state.newest_produced.is_none_or(|newest| run.end - 1 > newest);
		let unsettled = |run: &ops::Range<u64>, hole| above(run) && !drift.settles(run.start, hole);
		let revision = state.drops_changes.revision();
		let since = self
			.unknown_at
			.as_ref()
			.filter(|(_, budget, coverage)| *budget == drift.budget && *coverage == drift.coverage)
			.map(|(seen, ..)| *seen)
			// The newest group only rises, so the run found stays the highest unless it fell
			// below it or changed.
			.filter(|_| {
				self.unknown.is_none_or(|top| {
					state
						.drops
						.get_key_value(&top)
						.is_some_and(|(run, hole)| unsettled(run, hole))
				})
			});
		self.unknown = match since {
			Some(seen) => {
				let mut unknown = self.unknown;
				for changed in state.drops_changes.since(seen) {
					for (run, hole) in state.drops.overlapping(&changed) {
						if unsettled(run, hole) {
							unknown = unknown.max(Some(run.end - 1));
						}
					}
				}
				unknown
			}
			None => state
				.drops
				.iter()
				.rev()
				.take_while(|(run, _)| above(run))
				.find(|(run, hole)| !drift.settles(run.start, hole))
				.map(|(run, _)| run.end - 1),
		};
		self.unknown_at = Some((revision, drift.budget.clone(), drift.coverage.clone()));
		self.unknown
	}

	/// Judge the holes in `target` the last probe has not, returning the runs to ask a
	/// fill for. Gives up a run already stale under this reader's budget. `named` is the
	/// lowest group the reader's ranges name, which may reach below the feed's start,
	/// `bound` a window whose ranges all end, and `taken` what the reader handed out, which
	/// an eviction never makes a miss again.
	#[expect(
		clippy::too_many_arguments,
		reason = "one probe's inputs, borrowed apart from its cursor"
	)]
	pub fn judge(
		&mut self,
		state: &TrackState,
		id: (u64, u64, Option<u64>),
		view: Option<&Cover>,
		named: Option<u64>,
		bound: Option<Bound>,
		mut target: impl FnMut(RangeInclusive<u64>) -> RangeInclusiveSet<u64>,
		taken: &Delivered,
		drift: &Drift,
		given_up: &mut GivenUp,
		waiter: &kio::Waiter,
	) -> RangeSet<u64> {
		let mut asks = RangeSet::new();
		// A bounded window's holes no feed delivers in the history the copy reached are misses
		// up to its bound, since nothing will produce a group to judge them below; those a
		// subscription still feeds are awaited, kept out of every span this judges.
		self.fetch = bound.is_some_and(|bound| bound.fetch);
		let (bound, awaited) = state.bounded_misses(bound);
		// The feed's start is unknown until the serving session resolves it, and readers
		// take nothing from a cache that does not reflect the feed. A fetch still judges the
		// groups no subscription feeds, which no start the feed resolves to delivers, so an
		// upstream range waiting past the live edge holds back none of them. A group the
		// subscription already dropped can also be filled.
		let unresolved = match (&state.start, &state.fed) {
			(super::FeedStart::Pending(_), super::Fed::Groups(fed)) if self.fetch => Some(fed),
			(super::FeedStart::Pending(_), _) => return asks,
			_ => None,
		};
		if !state.readable() && bound.is_none() {
			return asks;
		}
		// A received stale run this reader cannot trust is still asked for, though nothing above
		// it arrived: the subscription that dropped it never delivers it, and a reader narrower
		// than the upstream's budget changes none. See `TrackState::unfed`. Only runs above the newest
		// group need a look.
		let unknown = self.unknown(state, drift);
		// A subscription can account for a group without delivering it. A reader still
		// owed it asks for history even if no group has arrived on the copy yet.
		let dropped = state.lost.dropped.iter().next_back().map(|(run, _)| run.end - 1);
		let Some(newest) = state.newest_produced.max(bound).max(unknown).max(dropped) else {
			return asks;
		};
		// Recorded only once this probe judges, so a feed change seen while it cannot still
		// forces the next probe to judge whole.
		let refed = self.fetch && self.fed_revision != state.fed_revision;
		self.fed_revision = state.fed_revision;
		let reawait = refed || self.awaited != awaited;
		if reawait {
			self.awaited = awaited.clone();
		}
		let mut target = move |span: RangeInclusive<u64>| {
			let fed = *span.start()..span.end().saturating_add(1);
			let mut set = target(span);
			for run in awaited.iter() {
				set.remove(run.start..=run.end - 1);
			}
			for run in unresolved
				.into_iter()
				.flat_map(|unresolved| unresolved.overlapping(&fed))
			{
				let run = run.start.max(fed.start)..run.end.min(fed.end);
				for covered in state.lost.not_dropped(&run) {
					set.remove(covered.start..=covered.end - 1);
				}
			}
			set
		};
		let at = (
			id.0,
			id.1,
			id.2,
			Some(newest),
			state.live_floor,
			// Whole, not just its key: a start resolving from a budget turns the history
			// below it from unasked into fillable.
			state.start,
			state.drops_revision,
		);
		let ended = state.immediate_misses();
		let ledger = state.arrivals.changes();
		let drops = &state.drops_changes;
		// Every reader probes on every poll, mostly with nothing changed since the last, so
		// that answer costs neither the subscriptions' lock nor a clock read.
		let unchanged = !reawait
			&& self.at == Some(at)
			&& self.budget.as_ref() == Some(&drift.budget)
			&& self.ended == ended
			&& self.ledger_revision == ledger.revision()
			&& self.drops_revision == drops.revision()
			&& self.evictions == state.evictions;
		// The grace only times deferred gaps, so with none a new one has nothing to move.
		// It is judged once something else changes.
		if unchanged && self.deferred.runs.is_empty() {
			return asks;
		}
		let grace = state.arrival_grace();
		// A gap the feed stopped covering may lie above every arrival, where the arrival walk never
		// reaches, so a change in what is awaited is judged whole.
		if !reawait && self.judge_arrivals(state, id, at, view, &mut target, taken, drift, grace, ended) {
			self.ledger_revision = ledger.revision();
			return asks;
		}
		let unchanged = unchanged && self.grace == Some(grace);
		let deadline = self.deferred.deadline();
		if unchanged && deadline.is_none() {
			return asks;
		}
		let now = state.cache.pool().now_wall();
		if unchanged && let Some(at) = deadline.filter(|at| *at > now) {
			state.cache.watch_wall(at, waiter);
			return asks;
		}
		// A window that moved keeps most of its runs, so only what it moved over is judged again
		// below.
		let diffed = match (&self.view, view) {
			(Some(old), Some(view)) => Some((old.clone(), view)),
			_ => None,
		};
		let terms = self.at.is_none_or(|previous| {
			(previous.1 != at.1 && diffed.is_none())
				|| previous.2 != at.2
				|| previous.4 != at.4
				|| previous.5 != at.5
				|| at.0 < previous.0
		}) || reawait
			|| self.budget.as_ref() != Some(&drift.budget)
			|| self.grace != Some(grace)
			|| self.ended != ended;
		let low = id.0;
		let top = newest;
		let mut candidates = RangeSet::new();
		if terms {
			let mut span = RangeSet::new();
			if low <= top {
				for run in target(low..=top).iter() {
					span.insert(*run.start()..*run.end() + 1);
				}
			}
			let clip = |set: &RangeSet<u64>| -> RangeSet<u64> {
				set.iter()
					.flat_map(|run| {
						span.overlapping(run)
							.map(move |s| s.start.max(run.start)..s.end.min(run.end))
					})
					.collect()
			};
			self.judged = clip(&self.judged);
			self.refused = clip(&self.refused);
			self.given_up = clip(&self.given_up);
			self.skipped = clip(&self.skipped);
			if !self.stale.is_empty() {
				let mut stale = RangeMap::new();
				for (run, verdict) in self.stale.iter() {
					for kept in self.given_up.overlapping(run) {
						stale.insert(kept.start.max(run.start)..kept.end.min(run.end), *verdict);
					}
				}
				self.stale = stale;
			}
			for (&start, &(end, _)) in &self.deferred.runs {
				for run in span.overlapping(&(start..end)) {
					candidates.insert(start.max(run.start)..end.min(run.end));
				}
			}
			self.deferred.clear();
			for run in span.iter() {
				for fresh in self.judged.gaps(run) {
					candidates.insert(fresh);
				}
				// A received stale run settles this reader only under the terms it judged, so
				// what it settled is judged again under new ones.
				for (dropped, hole) in state.drops.overlapping(run) {
					if hole.stale_budget().is_some() {
						let dropped = dropped.start.max(run.start)..dropped.end.min(run.end);
						for judged in self.judged.overlapping(&dropped) {
							candidates.insert(judged.start.max(dropped.start)..judged.end.min(dropped.end));
						}
					}
				}
			}
		} else {
			// A moving read floor removes only its retired prefix. New production extends the
			// judged span; neither path visits older deferred gaps.
			if low > 0 {
				for set in [
					&mut self.judged,
					&mut self.refused,
					&mut self.given_up,
					&mut self.skipped,
				] {
					set.remove(0..low);
				}
				self.stale.remove(0..low);
				self.deferred.remove(0..low);
			}
			// What the window no longer covers is forgotten, and what it newly covers
			// judged, within what the probe judges: from the floor up to the newest group,
			// below the cap.
			let last = id.2.map_or(Some(top), |cap| cap.checked_sub(1).map(|cap| cap.min(top)));
			if let Some((old, view)) = &diffed
				&& let Some(last) = last
				&& self.at.is_some_and(|previous| previous.1 != at.1)
			{
				let half = |run: RangeInclusive<u64>| *run.start()..run.end().saturating_add(1);
				for run in old.gained(view, low, last).into_iter().map(half) {
					for set in [
						&mut self.judged,
						&mut self.refused,
						&mut self.given_up,
						&mut self.skipped,
					] {
						set.remove(run.clone());
					}
					self.stale.remove(run.clone());
					self.deferred.remove(run);
				}
				for run in view.gained(old, low, last).into_iter().map(half) {
					for fresh in self.judged.gaps(&run) {
						candidates.insert(fresh);
					}
				}
			}
			let first = self
				.at
				.and_then(|previous| previous.3)
				.map_or(low, |previous| previous.saturating_add(1).max(low));
			if first <= top {
				for run in target(first..=top).iter() {
					let run = *run.start()..*run.end() + 1;
					for fresh in self.judged.gaps(&run) {
						candidates.insert(fresh);
					}
				}
			}
			for run in self.deferred.due(now).iter() {
				candidates.insert(run.clone());
			}
		}
		// A run the track forgot is unknown again, so what this reader judged inside it and has
		// not taken is judged afresh: asked of a fill, or given up by its budget. What it gave up
		// there, its own verdict, stays given up.
		let (forgotten, revision) = state.forgotten.since(self.forgotten);
		for run in forgotten {
			let run = run.start.max(low)..run.end.min(top.saturating_add(1));
			if run.is_empty() {
				continue;
			}
			for judged in self.judged.overlapping(&run) {
				let judged = judged.start.max(run.start)..judged.end.min(run.end);
				for fresh in taken.gaps(judged) {
					candidates.insert(fresh);
				}
			}
		}
		self.forgotten = revision;
		// Current ledger runs are indexed by their last mutation. Coalescing retires the
		// old entries, so a reader that was idle needs no shared mutation history.
		for changed in ledger.since(self.ledger_revision) {
			for run in self.deferred.overlapping(changed.clone()) {
				candidates.insert(run);
			}
			let arrived: Vec<_> = self
				.refused
				.overlapping(&changed)
				.flat_map(|run| {
					state
						.lookup
						.range(run.start.max(changed.start)..run.end.min(changed.end))
						// An aborted or back-cut slot is still a hole, so its refusal stands.
						.filter(|(_, slot)| slot.serves_end())
						.map(|(&key, _)| key)
				})
				.collect();
			for key in arrived {
				self.refused.remove(key..key + 1);
			}
		}
		for changed in drops.since(self.drops_revision) {
			for run in self.deferred.overlapping(changed.clone()) {
				candidates.insert(run);
			}
			// A drop or skip landing on the track settles in-flight fills for the keys it
			// covers under this reader's budget, so the reader withdraws them at once.
			let mut settled = Vec::new();
			for run in self.wanted.overlapping(&changed) {
				let wanted = run.start.max(changed.start)..run.end.min(changed.end);
				for (drop_run, hole) in state.drops.overlapping(&wanted) {
					let part = drop_run.start.max(wanted.start)..drop_run.end.min(wanted.end);
					if !part.is_empty() && drift.settles(part.start, hole) {
						settled.push(part);
					}
				}
			}
			if !settled.is_empty() {
				let mut lost = RangeSet::new();
				for part in settled {
					self.adopt_drops(state, part.clone(), drift);
					self.unwant(part.clone());
					lost.insert(part);
				}
				self.release(&lost);
			}
		}
		// What it judged cached and the track evicted since, before this reader took it, is a
		// miss now.
		let inbox = self.inbox.get_or_insert_with(|| {
			let inbox = Inbox::default();
			state
				.inboxes
				.lock()
				.unwrap_or_else(PoisonError::into_inner)
				.register(inbox.clone());
			inbox
		});
		let evicted = inbox.judge(state.cached, inbox_floor(low, taken), top);
		self.evictions = state.evictions;
		let mut refills = RangeSet::new();
		for run in evicted.iter() {
			let run = run.start.max(low)..run.end.min(top.saturating_add(1));
			if run.is_empty() {
				continue;
			}
			for part in target(run.start..=run.end - 1).iter() {
				for gap in taken.gaps(*part.start()..*part.end() + 1) {
					for judged in self.judged.overlapping(&gap) {
						refills.insert(judged.start.max(gap.start)..judged.end.min(gap.end));
					}
				}
			}
		}
		// Still asked, its fill settles it; given up already, it was named. Only what overlaps
		// it, so a reader still asking thousands of fills pays nothing here.
		let settled: Vec<ops::Range<u64>> = refills
			.iter()
			.flat_map(|run| {
				let wanted = self.wanted.overlapping(run);
				wanted
					.chain(self.given_up.overlapping(run))
					.map(move |settled| settled.start.max(run.start)..settled.end.min(run.end))
			})
			.collect();
		for run in settled {
			refills.remove(run);
		}
		// A fill's answer evicted before it was taken is no longer held for this reader, which
		// asks for it again only while a hold fits, as every path finding the eviction does
		// (see `Self::reask`); a group the live feed delivered keeps its ask.
		let mut answered = RangeSet::new();
		for run in refills.iter() {
			let filled: Vec<u64> = self.filled.range(run.clone()).copied().collect();
			for key in filled {
				self.filled.remove(&key);
				answered.insert(key..key + 1);
			}
		}
		let unfit = self.unfit(&answered);
		self.release(&answered);
		for run in answered.iter() {
			refills.remove(run.clone());
		}
		candidates.extend(refills);
		candidates.extend(self.reask(state, answered, unfit, given_up));
		self.ledger_revision = ledger.revision();
		self.drops_revision = drops.revision();
		self.budget = Some(drift.budget.clone());
		self.grace = Some(grace);
		self.ended = ended;
		self.at = Some(at);
		self.view = view.cloned();
		for run in candidates.iter() {
			self.deferred.remove(run.clone());
		}
		let start = state.start.key().unwrap_or(0);
		// Below a start its publisher resolved from a budget, which an update may have changed
		// in flight, every older group is history a fill may still find. A feed that began at
		// the live edge or the floor the copy asked for leaves older groups as history only a
		// reader naming them asked for.
		let unasked = state.fills_from_start
			|| !matches!(state.start, super::FeedStart::Resolved(_))
				&& state.anchors.received()
				&& named.is_none_or(|named| named >= start);
		if unasked && start > 0 {
			candidates.remove(0..start);
		}
		// History left unasked stays unjudged, so a start that changes judges it again.
		for run in candidates.iter() {
			self.judged.insert(run.clone());
		}
		for run in candidates.iter() {
			// Backfill another reader's fill cached is no hole, yet the arrival walk never
			// reaches it: this reader takes it as filled, as it would its own fill's answer,
			// even while the live feed may still deliver the group, so a warm cache serves
			// what a cold one fills. A live copy landing later is the same group handed out.
			for held in backfill(state, run.clone()).iter() {
				self.filled.extend(held.clone());
			}
			for hole in holes(state, run.clone()).into_iter().flat_map(|hole| taken.gaps(hole)) {
				self.adopt_drops(state, hole.clone(), drift);
				for hole in self.unclaimed(state, hole, drift) {
					let Unfed { never, lost, awaited } = state.unfed(hole, now, self.fetch);
					// Delivered since a fill refused it, so the refusal is no verdict on the feed.
					for run in lost.iter() {
						self.refused.remove(run.clone());
						asks.insert(run.clone());
					}
					for run in never.iter() {
						asks.insert(run.clone());
						// Refused already: given up now the feed gave up too, not asked again.
						for refused in self.refused.overlapping(run).cloned().collect::<Vec<_>>() {
							let gone = refused.start.max(run.start)..refused.end.min(run.end);
							self.refused.remove(gone.clone());
							asks.remove(gone.clone());
							self.give_up(gone, given_up);
						}
					}
					for (run, folds) in awaited {
						// Under the feed's start: asked now rather than after the grace.
						let early = run.start..run.end.min(start);
						if !early.is_empty() {
							asks.insert(early);
						}
						self.deferred.insert(run, folds);
					}
				}
			}
		}
		let refused: Vec<_> = asks
			.iter()
			.flat_map(|ask| self.refused.overlapping(ask).cloned())
			.collect();
		for run in refused {
			asks.remove(run);
		}
		for run in asks.iter() {
			self.deferred.remove(run.clone());
		}
		// A gap the feed still waits for becomes a miss when it folds.
		if let Some(at) = self.deferred.deadline() {
			state.cache.watch_wall(at, waiter);
		}
		// A local track with no fill handler waits on one attaching rather than a timer.
		if !self.deferred.runs.is_empty() && !state.anchors.received() && !state.fills.read().has_handlers() {
			let _ = state.fills.poll(waiter, |fills| match fills.has_handlers() {
				true => std::task::Poll::Ready(()),
				false => std::task::Poll::Pending,
			});
		}

		// An old cache's floor is a boundary inside a missing run, not a drift verdict
		// for that whole run. Discard only its prefix before asking for the fresh suffix.
		let floor = drift.budget.floor(state.live_floor);
		let old: Vec<_> = asks
			.overlapping(&(0..floor))
			.map(|run| run.start..run.end.min(floor))
			.collect();
		for run in old {
			asks.remove(run.clone());
			self.give_up(run, given_up);
		}
		// A stretch under one budget with no group the cache let go of inside it shares one
		// successor, so its newest key judges it. One that lands late restarts the clock of the
		// keys below it, so each piece cut at such a group is judged by its own newest key.
		let stale: Vec<(ops::Range<u64>, Duration)> = (asks.iter())
			.flat_map(|run| drift.budget.runs(run.clone()))
			.flat_map(|(run, budget)| {
				state
					.split_at_departed(run, &drift.edge.servable)
					.map(move |piece| (piece, budget))
			})
			.filter(|(piece, budget)| state.drifted(piece.end - 1, &drift.edge, *budget))
			.collect();
		for (run, budget) in stale {
			asks.remove(run.clone());
			self.give_up_stale(run, budget, drift, given_up);
		}
		asks
	}

	/// Judge what changed when only the feed's newest group moved up, and the reader's floor
	/// with it, returning whether that was all. Each group arriving live changes nothing else,
	/// so a reader that takes them as they come judges every one here.
	///
	/// With nothing deferred or refused, the arrival ledger's changes touch nothing this
	/// reader holds, and with no eviction counted, its inbox holds none. A new group the
	/// arrival walk serves is then neither a hole nor backfill: judged, with nothing to ask.
	/// Anything else, a group not walked included, is left to [`Self::judge`] whole.
	#[expect(
		clippy::too_many_arguments,
		reason = "the judgement's inputs, as Self::judge takes them"
	)]
	fn judge_arrivals(
		&mut self,
		state: &TrackState,
		id: (u64, u64, Option<u64>),
		at: JudgedAt,
		view: Option<&Cover>,
		target: &mut impl FnMut(RangeInclusive<u64>) -> RangeInclusiveSet<u64>,
		taken: &Delivered,
		drift: &Drift,
		grace: Duration,
		ended: bool,
	) -> bool {
		let Some(previous) = self.at else {
			return false;
		};
		let (Some(judged_to), Some(newest)) = (previous.3, at.3) else {
			return false;
		};
		let only_arrivals = previous.0 <= at.0
			&& judged_to <= newest
			&& (previous.1, previous.2, previous.4, previous.5, previous.6) == (at.1, at.2, at.4, at.5, at.6);
		if !only_arrivals
			|| !self.deferred.runs.is_empty()
			|| !self.refused.is_empty()
			|| self.budget.as_ref() != Some(&drift.budget)
			|| self.grace != Some(grace)
			|| self.ended != ended
			|| self.drops_revision != state.drops_changes.revision()
			|| self.evictions != state.evictions
			|| self.view.as_ref() != view
		{
			return false;
		}
		let Some(inbox) = &self.inbox else {
			return false;
		};
		// The reader's floor, as the whole judgement takes it: a resumed copy's live floor
		// can sit above history the reader still reads.
		let low = id.0;
		let top = newest;
		let first = judged_to.saturating_add(1).max(low);
		let mut fresh = RangeSet::new();
		if first <= top {
			for run in target(first..=top).iter() {
				for gap in self.judged.gaps(&(*run.start()..*run.end() + 1)) {
					fresh.insert(gap);
				}
			}
		}
		let walked = fresh.iter().all(|run| {
			let mut next = run.start;
			for (&key, slot) in state.lookup.range(run.clone()) {
				if key != next || !slot.is_walked() {
					return false;
				}
				next = key + 1;
			}
			next == run.end
		});
		if !walked {
			return false;
		}
		if low > 0 {
			for set in [
				&mut self.judged,
				&mut self.refused,
				&mut self.given_up,
				&mut self.skipped,
			] {
				set.remove(0..low);
			}
			self.stale.remove(0..low);
		}
		let evicted = inbox.judge(state.cached, inbox_floor(low, taken), top);
		debug_assert!(evicted.is_empty(), "an eviction landed without counting");
		for run in fresh.iter() {
			self.judged.insert(run.clone());
		}
		self.at = Some(at);
		true
	}

	/// Give up what a fill still owes this reader once it is stale under the reader's budget,
	/// as the reader skips a stale cached group. Park the caller on the shared scan's next wake.
	/// A fill answers on its handler's time, so an ordered reader would otherwise wait out
	/// a stalled one for good.
	///
	/// Each stretch of a wanted run between the groups the live feed cached inside it is
	/// judged whole, from its start. Every stretch starting below the first group the live
	/// feed has after a stretch shares its successors, so one check judges all of them:
	/// thousands of runs a fill still owes below the live edge cost one, not one each, plus one
	/// for each group the cache let go of among them, which a stretch ends below.
	fn expire(
		&mut self,
		state: &kio::Consumer<TrackState>,
		drift: &Drift,
		given_up: &mut GivenUp,
		waiter: &kio::Waiter,
	) {
		let mut expiry = self.expiry.take().unwrap_or_else(|| {
			Box::new(Expiry {
				track: kio::Watch::new(state.clone()),
				budget: drift.budget.clone(),
				edge: drift.edge.clone(),
				wall: None,
				idle: kio::Bridge::default(),
			})
		});
		if expiry.budget != drift.budget || expiry.edge != drift.edge {
			expiry.budget = drift.budget.clone();
			expiry.edge = drift.edge.clone();
			expiry.track.reset();
		}
		// Group and drop reads share the scan. Either can park on it before the
		// other runs, and both must still wake when the same fill expires.
		expiry.idle.poll(waiter, |slot, cx| {
			let task = kio::Waiter::new(cx.waker().clone());
			if !Idle::parked(slot, (), &task)
				|| expiry.wall.is_some_and(|at| state.read().cache.pool().now_wall() >= at)
			{
				expiry.track.reset();
			}
			// The cursor already waits for the track changes it needs. Inspect its revision
			// without waking it for unrelated writes. Groups and clocks notify the nested waiter.
			let _ = expiry.track.poll(&kio::Waiter::noop(), |state| {
				let mut idle = Idle::start(slot, &task);
				expiry.wall = None;
				let parked = idle.waiter();
				let (stale, arrived, reusable) = self.expired(state, drift, parked, &mut expiry.wall);
				if let Some(at) = expiry.wall {
					state.cache.watch_wall(at, parked);
				}
				self.settle_expired(state, drift, given_up, stale, arrived);
				idle.finish(slot, (), reusable);
				Poll::<()>::Pending
			});
		});
		self.expiry = Some(expiry);
	}

	fn settle_expired(
		&mut self,
		state: &TrackState,
		drift: &Drift,
		given_up: &mut GivenUp,
		stale: RangeSet<u64>,
		arrived: RangeSet<u64>,
	) {
		if stale.is_empty() && arrived.is_empty() {
			return;
		}
		for run in stale.iter().chain(arrived.iter()) {
			self.unwant(run.clone());
		}
		let mut released = stale.clone();
		for run in arrived.iter() {
			released.insert(run.clone());
		}
		self.release(&released);
		// Below an old cache's floor is a boundary, not a drift verdict; above it, a stretch
		// went stale under this reader's budget.
		let floor = drift.budget.floor(state.live_floor);
		for run in stale.iter() {
			self.give_up(run.start..run.end.min(floor), given_up);
			for (run, budget) in drift.budget.runs(run.start.max(floor)..run.end) {
				self.give_up_stale(run, budget, drift, given_up);
			}
		}
	}

	/// What [`Self::expire`] gives up as stale, and what arrived live, parking `waiter`.
	fn expired(
		&self,
		state: &TrackState,
		drift: &Drift,
		waiter: &kio::Waiter,
		wall: &mut Option<crate::clock::Instant>,
	) -> (RangeSet<u64>, RangeSet<u64>, bool) {
		let floor = drift.budget.floor(state.live_floor);
		// A floor raised after this fill was asked can cut through its wanted run.
		let mut stale: RangeSet<u64> = self
			.wanted
			.overlapping(&(0..floor))
			.map(|run| run.start..run.end.min(floor))
			.collect();
		let mut arrived = RangeSet::new();
		let servable = &drift.edge.servable;
		let mut reusable = true;
		let mut next = self
			.wanted
			.overlapping(&(floor..u64::MAX))
			.next()
			.map(|run| run.start.max(floor));
		while let Some(from) = next {
			let bound = state.arrival(from, servable).map(|slot| slot.group.start);
			// An unfinished or hidden slot can change its own end or become a nearer
			// presentation successor without a track write. Reuse only gaps with no slot
			// before their already-started arrival, and keys this pass hands back to the feed.
			let first = state.lookup.range(from..).next();
			let own = first.is_some_and(|(&key, _)| key == from);
			// A resumed group can adopt an earlier prefix without a track write.
			let stable = first.is_none_or(|(&key, slot)| {
				Some(key) == bound && slot.group.is_started() && slot.group.live_first_frame() == Some(0)
			});
			// A verdict holds only as far as the budget it was judged under.
			let (budget, edge) = drift.budget.stretch(from);
			let drifted = state.poll_drifted_wall(from, servable, budget, None, waiter, |at| {
				*wall = Some(wall.map_or(at, |old| old.min(at)));
			});
			// A group the cache let go of ends the stretch below it, which its arrival bounds, so
			// the keys above it start a stretch judged by their own successor. The stretch ends
			// at the next live group or the budget's edge too, and the lookup stops there: past
			// it the keys have another successor, found afresh from where the next stretch starts.
			let ceiling = bound.into_iter().chain(edge).min();
			let gone = state.departed_above(from, servable, ceiling).map(|(gone, _)| gone);
			let mut keys = from..gone.into_iter().chain(ceiling).fold(u64::MAX, u64::min);
			// A group the cache holds that no walk hands out, such as one the publisher cut, is judged
			// by its own end, which bounds none of the keys above it: it is a stretch of its own.
			if own {
				keys.end = keys.end.min(from.saturating_add(1));
			}
			next = self.stretches(state, keys, bound, drifted, &mut stale, &mut arrived);
			// An abort before the drift check registered its watch can make it judge
			// a different successor. Only the original one was checked for a fixed start.
			reusable &=
				(stable && first.is_none_or(|(_, slot)| !slot.group.is_aborted())) || (own && arrived.contains(&from));
		}
		(stale, arrived, reusable)
	}

	/// Visit the stretches of the wanted runs in `keys` starting below `bound`, all judged
	/// `drifted`, putting them in `stale` if so, and the groups the live feed cached inside a
	/// run in `arrived`. Returns where the next stretch starts, at or past `bound` or the end
	/// of `keys`.
	///
	/// Groups arrive out of order, so a fresh late group keeps the stretch below it owed while
	/// the ones around it go stale. Only the live feed's arrivals split a run: an aborted
	/// group is a hole, and a backfill is a fill's answer, reaching the reader once that fill
	/// publishes it. A fresh stretch with no such group before the next live one is passed
	/// in one step, however many runs lie between.
	fn stretches(
		&self,
		state: &TrackState,
		keys: ops::Range<u64>,
		bound: Option<u64>,
		drifted: bool,
		stale: &mut RangeSet<u64>,
		arrived: &mut RangeSet<u64>,
	) -> Option<u64> {
		let walked = |lo: u64, hi: u64| {
			state
				.visible
				.range(lo..hi)
				.copied()
				.find(|key| state.lookup.get(key).is_some_and(|slot| slot.serves_end()))
		};
		// Where the visit is, and whether a stretch started below it is still running there.
		let (mut at, mut within) = (keys.start, false);
		loop {
			let run = self.wanted.overlapping(&(at..u64::MAX)).next()?.clone();
			if run.start > at {
				(at, within) = (run.start, false);
			}
			// Past the end of `keys` the budget or the successor differs, so no stretch runs on across it.
			if at >= keys.end || (!within && bound.is_some_and(|bound| at >= bound)) {
				return Some(at);
			}
			let run = run.start..run.end.min(keys.end);
			match walked(at, run.end) {
				// What arrived live is the feed's to serve, as the reader serves any cached group.
				Some(group) => {
					if drifted && at < group {
						stale.insert(at..group);
					}
					arrived.insert(group..group + 1);
					// The keys above it have a successor of their own, so a verdict reached from
					// the stretch below, or from this group alone, does not carry over: the caller
					// judges them afresh from the first one still wanted.
					let above = group.checked_add(1)?;
					return self
						.wanted
						.overlapping(&(above..u64::MAX))
						.next()
						.map(|run| run.start.max(above));
				}
				None if drifted => {
					stale.insert(at..run.end);
					(at, within) = (run.end, false);
				}
				// The stretch began below the bound and ran past it: the next starts past it too.
				None if bound.is_some_and(|bound| bound <= run.end) => (at, within) = (run.end, false),
				None => {
					// Fresh up to the next group the live feed holds, or the bound: every stretch
					// starting below either is fresh too, holding no arrival.
					let next = state.visible.range(run.end..).next().copied();
					let leap = next.into_iter().chain(bound).fold(keys.end, u64::min);
					// A run holding the leap from below it is a stretch already running there.
					within = self.wanted.get(&leap).is_some_and(|held| held.start < leap);
					at = leap;
				}
			}
		}
	}

	/// Ask the fills for `runs` in the reader's order, as far as its allowance of asks goes
	/// (see [`Self::promote`]), settling what no handler can take as refused. Fills queue in the
	/// order asked, so a descending reader's newest run comes first.
	pub fn ask(
		&mut self,
		state: &kio::Consumer<TrackState>,
		fills: &kio::Shared<FillState>,
		runs: &RangeSet<u64>,
		asking: &Asking,
		given_up: &mut GivenUp,
	) {
		self.update(asking);
		// Shrinking the wanted set leaves the remaining verdicts valid. A newly
		// wanted run has never been scanned.
		if !runs.is_empty()
			&& let Some(expiry) = &mut self.expiry
		{
			expiry.track.reset();
		}
		for run in runs.iter() {
			self.wanted.insert(run.clone());
			self.unasked.insert(run.clone());
		}
		self.promote(state, fills, asking, given_up);
	}

	/// How many runs this reader asks its fills for at once at most: one per run of its ranges,
	/// plus its front. What it waits on, and the gaps its record keeps meanwhile, are then
	/// bounded by its ranges, even from an upstream that never answers.
	fn allowance(&self) -> usize {
		let runs = match &self.clipped {
			Some((_, _, Some(view))) => view.runs(0).count().max(1),
			_ => 1,
		};
		runs + 1
	}

	/// Whether an unasked run waits and the allowance has room to ask it.
	fn can_promote(&self) -> bool {
		!self.unasked.is_empty() && self.asked.len() < self.allowance()
	}

	/// Ask the fills for the unasked runs nearest the front in the reader's order, while it
	/// asks fewer runs than its allowance. The rest stay owed, asked as earlier fills
	/// answer, or given up while the reader's record owes a debt (see [`Self::give_up_unasked`]).
	fn promote(
		&mut self,
		state: &kio::Consumer<TrackState>,
		fills: &kio::Shared<FillState>,
		asking: &Asking,
		given_up: &mut GivenUp,
	) {
		while self.can_promote() {
			let run = match asking.order {
				Order::Ascending => self.unasked.iter().next(),
				Order::Descending => self.unasked.iter().next_back(),
			};
			let run = run.expect("an unasked run").clone();
			self.unasked.remove(run.clone());
			self.asked.insert(run.clone());
			let ask = Ask {
				start: Position::group(run.start),
				end: run.end,
				frame_end: None,
				asking: *asking,
			};
			let (joins, unfillable) = fills.lock().join(fills, &ask);
			for groups in unfillable {
				self.unwant(groups.clone());
				// No fill can bring back a group lost to the cache either.
				let lost = self.settle(&state.read(), groups, given_up);
				for run in lost.iter() {
					self.give_up(run.clone(), given_up);
				}
			}
			self.hold(joins);
		}
	}

	/// No longer owed by a fill, asked or not.
	fn unwant(&mut self, run: ops::Range<u64>) {
		self.wanted.remove(run.clone());
		self.unasked.remove(run.clone());
		self.asked.remove(run);
	}

	/// Give up every run still unasked: a record owing a debt pays it by folding what the
	/// reader settled, and a run it holds back is the reader's own to settle.
	fn give_up_unasked(&mut self, given_up: &mut GivenUp) {
		for run in std::mem::take(&mut self.unasked).iter() {
			self.unwant(run.clone());
			self.give_up(run.clone(), given_up);
		}
	}

	/// Ask fills for `asks`, which [`Self::judge`] returned, take in what the fills answered, and
	/// give up what a fill still owes past `drift`'s budget, parking `waiter` on the rest. Costs
	/// nothing with nothing to ask, no fill to hear from, and no gap to time, when no answer can
	/// arrive. While its record `owes` a debt, what its allowance leaves unasked is given up,
	/// with the asked pieces past it.
	#[expect(
		clippy::too_many_arguments,
		reason = "one probe's inputs, borrowed apart from its cursor"
	)]
	pub fn chase(
		&mut self,
		state: &kio::Consumer<TrackState>,
		asks: &RangeSet<u64>,
		asking: impl FnOnce() -> Asking,
		drift: &Drift,
		owes: bool,
		given_up: &mut GivenUp,
		waiter: &kio::Waiter,
	) {
		if !asks.is_empty() || !self.is_idle() {
			let asking = asking();
			match asks.is_empty() {
				false => {
					let fills = state.read().fills.clone();
					self.ask(state, &fills, asks, &asking, given_up);
				}
				// What the reader asks with still reaches the fills it joined.
				true => self.update(&asking),
			}
			loop {
				let retry = self.resolve(state, given_up, waiter);
				// What answered made room for what the allowance left unasked.
				if retry.is_empty() && !self.can_promote() {
					break;
				}
				let fills = state.read().fills.clone();
				self.ask(state, &fills, &retry, &asking, given_up);
			}
		}
		// Only what a fill still owes can expire.
		if self.is_waiting() {
			self.expire(state, drift, given_up, waiter);
		}
		if owes {
			self.give_up_unasked(given_up);
			self.give_up_split(given_up);
		}
		if !self.is_waiting() {
			self.expiry = None;
		}
	}

	/// Give up the asked runs past the allowance, farthest from the front in the reader's order
	/// first: what arrives or expires inside an asked run splits it, and no new ask bounds those
	/// pieces. Only under a debt, as for what waits unasked: with room they are still answered.
	fn give_up_split(&mut self, given_up: &mut GivenUp) {
		// Every reader is allowed two: its ranges hold at least one run.
		if self.asked.len() <= 2 {
			return;
		}
		let over = self.asked.len().saturating_sub(self.allowance());
		let split: RangeSet<u64> = match self.asking.map_or(Order::Ascending, |asking| asking.order) {
			Order::Ascending => self.asked.iter().rev().take(over).cloned().collect(),
			Order::Descending => self.asked.iter().take(over).cloned().collect(),
		};
		if split.is_empty() {
			return;
		}
		for run in split.iter() {
			self.unwant(run.clone());
		}
		self.release(&split);
		for run in split.iter() {
			self.give_up(run.clone(), given_up);
		}
	}

	/// The part of `hole` nobody has a verdict on yet: a received stale run that does not
	/// settle this reader is no verdict for it (see `Drift::settles`).
	fn unclaimed(&self, state: &TrackState, hole: ops::Range<u64>, drift: &Drift) -> Vec<ops::Range<u64>> {
		let mut left = self.unanswered(state, hole.clone(), drift);
		for run in self.wanted.overlapping(&hole) {
			left.remove(run.clone());
		}
		left.iter().cloned().collect()
	}

	/// The part of `hole` with no verdict for this reader and no answer from its fills: still
	/// to ask, or asked and not answered.
	pub(super) fn unanswered(&self, state: &TrackState, hole: ops::Range<u64>, drift: &Drift) -> RangeSet<u64> {
		let mut left = unsettled(state, hole.clone(), drift);
		let mut given: RangeSet<u64> = self.given_up.overlapping(&hole).cloned().collect();
		// A run given up stale under a narrower budget is no verdict for this reader, even
		// before its next probe takes it back (see `Self::retake`).
		for (run, judged) in self.stale.overlapping(&hole) {
			for (part, budget) in drift.budget.runs(run.clone()) {
				if judged.budget < budget {
					given.remove(part);
				}
			}
			let open = judged.unsettled(run, drift);
			if !open.is_empty() {
				given.remove(open);
			}
		}
		for run in given.iter() {
			left.remove(run.clone());
		}
		for key in self.filled.range(hole) {
			left.remove(*key..*key + 1);
		}
		left
	}

	/// Take in a fill's refusal of `groups`: final where the feed gave up on them too,
	/// otherwise held until it does, since the live feed may still deliver them.
	/// Returns what the feed delivered and the pool evicted before this reader took it, for
	/// the caller to ask again.
	#[must_use = "a group lost to the cache is asked again"]
	fn settle(&mut self, state: &TrackState, groups: ops::Range<u64>, given_up: &mut GivenUp) -> RangeSet<u64> {
		let now = state.cache.pool().now_wall();
		let mut lost = RangeSet::new();
		// What arrived meanwhile is the feed's to serve.
		for hole in holes(state, groups) {
			let mut left = RangeSet::new();
			left.insert(hole.clone());
			let unfed = state.unfed(hole, now, self.fetch);
			for run in unfed.never.iter() {
				left.remove(run.clone());
				self.give_up(run.clone(), given_up);
			}
			for run in unfed.lost.iter() {
				left.remove(run.clone());
				lost.insert(run.clone());
			}
			for run in left.iter() {
				self.refused.insert(run.clone());
				self.deferred
					.insert(run.clone(), state.arrivals.folds_at(run.start, state.arrival_grace()));
			}
		}
		lost
	}

	pub(super) fn give_up(&mut self, groups: ops::Range<u64>, given_up: &mut GivenUp) {
		if groups.is_empty() {
			return;
		}
		self.hold_verdict(groups.clone(), None);
		given_up.push((groups, Hole::missed(None)));
	}

	/// Keep the expiry budget for reopening the miss and the reader's budget for naming it.
	fn give_up_stale(&mut self, groups: ops::Range<u64>, budget: Duration, drift: &Drift, given_up: &mut GivenUp) {
		self.hold_verdict(groups.clone(), Some(Stale::own(budget)));
		if let Some(naming) = &drift.naming {
			for (run, named) in naming.runs(groups) {
				given_up.push((run, Hole::missed(Some(named))));
			}
		} else {
			given_up.push((groups, Hole::missed(Some(budget))));
		}
	}

	/// Hold `groups` as given up, judged stale as `stale` if it was, so it is never asked
	/// again unless a budget wider than it, or terms that no longer settle it, take it back.
	fn hold_verdict(&mut self, groups: ops::Range<u64>, stale: Option<Stale>) {
		self.given_up.insert(groups.clone());
		self.skipped.remove(groups.clone());
		match stale {
			Some(stale) => {
				self.narrowest = Some(
					self.narrowest
						.map_or(stale.budget, |narrowest| narrowest.min(stale.budget)),
				);
				self.stale.insert(groups, stale);
			}
			None => self.stale.remove(groups),
		}
	}

	/// Take the track's drops that settle `hole` for this reader as its own verdicts: the
	/// track sheds its drop set under pool pressure, which must not reopen what this reader
	/// already gave up. Only its record's fold forgets them. The drop poll names them, so
	/// nothing is reported here.
	fn adopt_drops(&mut self, state: &TrackState, hole: ops::Range<u64>, drift: &Drift) {
		let mut adopted = false;
		for (run, gone) in state.drops.overlapping(&hole) {
			let run = run.start.max(hole.start)..run.end.min(hole.end);
			if !run.is_empty() && drift.settles(run.start, gone) {
				let stale = gone.stale_budget().map(|budget| Stale {
					budget,
					adopted: Some(gone.stale_cap()),
				});
				self.hold_verdict(run, stale);
				adopted |= stale.is_some();
			}
		}
		if adopted {
			self.adopted_under = Some((drift.budget.clone(), drift.coverage.clone()));
		}
	}

	/// Give up `groups` as never produced, as a fill answered: reported skipped.
	fn give_up_skipped(&mut self, groups: ops::Range<u64>, given_up: &mut GivenUp) {
		if groups.is_empty() {
			return;
		}
		self.given_up.insert(groups.clone());
		self.skipped.insert(groups.clone());
		self.stale.remove(groups.clone());
		given_up.push((groups, Hole::Skip));
	}

	/// Take back the runs given up as stale that `drift` no longer settles, returning them for
	/// the caller to reopen with [`Self::reopen`]: a wider budget reverses a stale verdict, and
	/// so does a budget or coverage that no longer reads what a verdict adopted from the track
	/// rests on, such as the cap the upstream judged it within.
	pub fn retake(&mut self, drift: &Drift) -> RangeSet<u64> {
		let mut taken = self.widen(&drift.budget);
		if self
			.adopted_under
			.as_ref()
			.is_some_and(|(budget, coverage)| *budget != drift.budget || *coverage != drift.coverage)
		{
			let unsettled: Vec<ops::Range<u64>> = (self.stale.iter())
				.map(|(run, verdict)| verdict.unsettled(run, drift))
				.filter(|run| !run.is_empty())
				.collect();
			for run in unsettled {
				self.stale.remove(run.clone());
				taken.insert(run);
			}
			self.narrowest = self.stale.iter().map(|(_, verdict)| verdict.budget).min();
			self.adopted_under = self
				.stale
				.iter()
				.any(|(_, verdict)| verdict.adopted.is_some())
				.then(|| (drift.budget.clone(), drift.coverage.clone()));
		}
		taken
	}

	/// Take back the runs given up as stale under a budget narrower than `budget`. Looks only
	/// when `budget` is wider than the narrowest it holds, whichever budget a verdict was
	/// judged under and whenever it arrived.
	fn widen(&mut self, budget: &Budget) -> RangeSet<u64> {
		if self.narrowest.is_none_or(|narrowest| budget.widest() <= narrowest) {
			return RangeSet::new();
		}
		let widened: RangeSet<u64> = (self.stale.iter())
			.flat_map(|(run, judged)| {
				let judged = judged.budget;
				budget
					.runs(run.clone())
					.into_iter()
					.filter(move |(_, now)| judged < *now)
					.map(|(run, _)| run)
			})
			.collect();
		for run in widened.iter() {
			self.stale.remove(run.clone());
		}
		self.narrowest = self.stale.iter().map(|(_, judged)| judged.budget).min();
		widened
	}

	/// Judge `run` afresh: no longer given up, and judged again by the next probe.
	pub fn reopen(&mut self, run: ops::Range<u64>) {
		self.given_up.remove(run.clone());
		self.judged.remove(run);
		// The next probe judges under new terms, which looks at every key it has not judged.
		self.at = None;
	}
}

/// What the track evicted that one reader judged cached, and what it judged: a slot cached
/// by the count it judged at, within the span it judged. Holds no more than the slots it
/// judged cached, so a stalled reader pins nothing cached after.
#[derive(Clone, Default)]
pub(super) struct Inbox(Arc<Mutex<Judging>>);

#[derive(Default)]
struct Judging {
	cached: u64,
	span: Option<RangeInclusive<u64>>,
	evicted: RangeSet<u64>,
}

impl Inbox {
	/// Take what was evicted since the last call, and judge `low..=top` from here on, with
	/// every slot cached by `cached`.
	fn judge(&self, cached: u64, low: u64, top: u64) -> RangeSet<u64> {
		let mut judging = self.0.lock().unwrap_or_else(PoisonError::into_inner);
		judging.cached = cached;
		judging.span = Some(low..=top);
		std::mem::take(&mut judging.evicted)
	}

	/// Count every slot cached by `cached` as judged cached, within the span judged last.
	fn saw(&self, cached: u64) {
		let mut judging = self.0.lock().unwrap_or_else(PoisonError::into_inner);
		judging.cached = judging.cached.max(cached);
	}
}

/// Every reader's [`Inbox`], pruned of dropped readers on each eviction, or once
/// registrations double it past what the last prune kept.
#[derive(Default)]
pub(super) struct Inboxes {
	inboxes: Vec<Inbox>,
	kept: usize,
}

impl Inboxes {
	fn register(&mut self, inbox: Inbox) {
		self.inboxes.push(inbox);
		if self.inboxes.len() > 2 * self.kept.max(1) {
			self.inboxes.retain(|inbox| Arc::strong_count(&inbox.0) > 1);
			self.kept = self.inboxes.len();
		}
	}

	/// How many inboxes are registered, live or not.
	#[cfg(all(test, feature = "async"))]
	pub(super) fn len(&self) -> usize {
		self.inboxes.len()
	}

	/// What each live reader's inbox holds, in registration order.
	#[cfg(all(test, feature = "async"))]
	pub(super) fn held(&self) -> Vec<Vec<(u64, u64)>> {
		self.inboxes
			.iter()
			.filter(|inbox| Arc::strong_count(&inbox.0) > 1)
			.map(|inbox| {
				let judging = inbox.0.lock().unwrap_or_else(PoisonError::into_inner);
				judging.evicted.iter().map(|run| (run.start, run.end)).collect()
			})
			.collect()
	}

	/// Leave `key`, cached as count `cached`, with each reader that judged it cached.
	/// Returns whether any did.
	pub(super) fn evicted(&mut self, key: u64, cached: u64) -> bool {
		let Some(end) = key.checked_add(1) else {
			return false;
		};
		let mut landed = false;
		// Every inbox is visited anyway, so a dropped reader's goes here too.
		self.inboxes.retain(|inbox| {
			if Arc::strong_count(&inbox.0) == 1 {
				return false;
			}
			let mut judging = inbox.0.lock().unwrap_or_else(PoisonError::into_inner);
			if cached <= judging.cached && judging.span.as_ref().is_some_and(|span| span.contains(&key)) {
				judging.evicted.insert(key..end);
				landed = true;
			}
			true
		});
		self.kept = self.inboxes.len();
		landed
	}
}

impl TrackState {
	/// For a window ending at `bound`, the last key whose hole is a miss at once however far
	/// the feed got, and the groups below it a subscription still feeds above the newest
	/// group, awaited instead. A copy's holes in the history it reached that no subscription
	/// feeds are such misses; a key past that history may yet be produced, which the
	/// subscription the read asks for delivers (see [`TrackState::reached`]). A received copy
	/// no subscription feeds yet that reached nothing, such as a cold relay's, holds no such
	/// history until it ends. While a subscription feeds the copy, only a fetch judges by its ranges: a
	/// subscriber's own ranges feed it once the upstream catches up. A track's own publisher
	/// whose fills serve history answers a fetch's every hole, past its live edge too.
	pub(super) fn bounded_misses(&self, bound: Option<Bound>) -> (Option<u64>, RangeSet<u64>) {
		let mut awaited = RangeSet::new();
		let Some(bound) = bound else {
			return (None, awaited);
		};
		let fed = match &self.fed {
			super::Fed::All if bound.fetch && self.fills_fetches() => return (bound.end.checked_sub(1), awaited),
			super::Fed::All => return (None, awaited),
			super::Fed::Groups(fed) if bound.fetch || fed.is_empty() => fed,
			super::Fed::Groups(_) => return (None, awaited),
		};
		// A copy no subscription feeds yet that reached nothing holds no history: its session
		// subscribes for the read, as `reached` says, unless nothing would arrive on it.
		let reached = match self.reached_end() {
			Some(reached) => reached,
			None if fed.is_empty() && !self.misses_unfed() => 0,
			None => bound.end,
		};
		let end = bound.end.min(reached);
		let from = self.newest_produced.map_or(0, |newest| newest.saturating_add(1));
		if from < end {
			for run in fed.overlapping(&(from..end)) {
				awaited.insert(run.start.max(from)..run.end.min(end));
			}
			// A run the subscription gave up never arrives on it, so a fetch judges it rather
			// than wait: a stale verdict it does not settle on is asked again.
			for (dropped, _) in self.drops.overlapping(&(from..end)) {
				awaited.remove(dropped.clone());
			}
			for (dropped, _) in self.lost.dropped.overlapping(&(from..end)) {
				awaited.remove(dropped.clone());
			}
		}
		(end.checked_sub(1), awaited)
	}

	/// Whether holes are judged misses immediately without waiting for the live feed: when
	/// its session holds no subscription that feeds it, so nothing more reaches the cache
	/// but what fills answer, or [`Self::misses_unfed`].
	pub(super) fn immediate_misses(&self) -> bool {
		self.fed.is_none() || self.misses_unfed()
	}

	/// Whether holes are misses at once whatever a subscription would feed: the track was
	/// aborted or reached its end, or it is a local track with a fill handler attached.
	fn misses_unfed(&self) -> bool {
		self.outcome.aborted().is_some()
			|| self.is_complete()
			|| (!self.anchors.received() && self.fills.read().has_handlers())
	}

	/// The keys of `groups`, evicted before a reader took them, that a fill could not hold
	/// again: all of them while the pool has no room for a hold, and otherwise each live group
	/// whose size at eviction does not fit beside the pins and the holds. One that does not
	/// fit is evicted again as it lands, which frees its hold, so asking for it again loops
	/// forever. A fill's answer keeps that verdict on its fill instead (`Outcome::unfit`),
	/// and a key with neither needs only room for a hold.
	pub(super) fn unholdable(&self, groups: ops::Range<u64>) -> RangeSet<u64> {
		let pool = self.cache.pool();
		let mut out = RangeSet::new();
		if !pool.hold_room(1) {
			out.insert(groups);
			return out;
		}
		for (key, size) in self.lost.sizes(groups) {
			if !pool.hold_room(size) {
				out.insert(key..key + 1);
			}
		}
		out
	}

	/// Split `hole`, which the cache holds nothing for, into what the live feed will never
	/// deliver, what it delivered and the pool evicted since, and the gaps it still waits
	/// for, with when each stops being waited for.
	///
	/// Never: accounted for by its arrivals (a gap it skipped, or a group evicted longer
	/// ago than [`Lost`] keeps), in a gap its grace gave up on, for a `fetch`, outside every range of the
	/// subscription feeding it, or anything once the feed is over. A declared start is no
	/// promise: a group below it may still arrive.
	pub(super) fn unfed(&self, hole: ops::Range<u64>, now: crate::clock::Instant, fetch: bool) -> Unfed {
		let mut out = Unfed::default();
		let grace = self.arrival_grace();
		// Accounted for by the feed, and not lost since: never coming.
		let fed = |arrived: ops::Range<u64>, out: &mut Unfed| {
			out.never.insert(arrived);
		};
		let mut rest = RangeSet::new();
		rest.insert(hole.clone());
		// What the feed's own subscription dropped is asked again, wherever the feed starts, as
		// is a group it delivered whose copies were given up for now, before the cache reclaims it.
		for run in self.lost.within(hole.clone(), now, grace).iter() {
			rest.remove(run.clone());
			out.lost.insert(run.clone());
		}
		for (&key, _) in self.lookup.range(hole.clone()).filter(|(_, slot)| slot.is_abandoned()) {
			rest.remove(key..key + 1);
			out.lost.insert(key..key + 1);
		}
		// Nothing more arrives after an abort, a seal, once the live edge reached a declared
		// end with no tail owed, while no subscription feeds the copy, or on a local track with
		// a fill handler attached: ask fills and settle refusals immediately. A track's own
		// publisher without one may still append a key past its newest group, so a fetch
		// waits on it as a subscription does, until an append or skip passes it or the
		// producer finishes.
		if self.immediate_misses() {
			for run in rest.iter() {
				fed(run.clone(), &mut out);
			}
			return out;
		}
		let judge = |groups: ops::Range<u64>, out: &mut Unfed| match self.arrivals.folds_at(groups.start, grace) {
			Some(at) if at <= now => out.never.insert(groups),
			folds => out.awaited.push((groups, folds)),
		};
		// A gap across what a proven ledger forgot is given up only below it: the feed still owes the rest.
		let gap = |groups: ops::Range<u64>, out: &mut Unfed| match self.arrivals.forgotten() {
			Some(below) if groups.start < below && below < groups.end => {
				judge(groups.start..below, out);
				judge(below..groups.end, out);
			}
			_ => judge(groups, out),
		};
		// The groups no subscription's ranges cover never arrive but by a fill. Only a fetch
		// judges by them: a subscriber's own ranges feed it once the upstream catches up.
		if let super::Fed::Groups(groups) = &self.fed
			&& fetch
		{
			let mut unfed = rest.clone();
			for run in groups.overlapping(&hole) {
				unfed.remove(run.clone());
			}
			for run in unfed.iter() {
				rest.remove(run.clone());
				fed(run.clone(), &mut out);
			}
		}
		// The upstream accounted for a received stale run, so the feed brings none of it unless
		// a new upstream subscription supersedes the run.
		for (run, given) in self.drops.overlapping(&hole) {
			if given.stale_budget().is_some() {
				let run = run.start.max(hole.start)..run.end.min(hole.end);
				rest.remove(run.clone());
				out.never.insert(run);
			}
		}
		for hole in rest.iter() {
			let mut from = hole.start;
			for arrived in self.arrivals.accounted(hole.clone()) {
				if from < arrived.start {
					gap(from..arrived.start, &mut out);
				}
				from = arrived.end;
				fed(arrived, &mut out);
			}
			if from < hole.end {
				gap(from..hole.end, &mut out);
			}
		}
		out
	}
}

/// [`TrackState::unfed`]'s split of a hole.
#[derive(Default)]
pub(super) struct Unfed {
	/// What the live feed will never deliver.
	pub never: RangeSet<u64>,
	/// What it delivered and the pool evicted before a reader took it, asked again.
	pub lost: RangeSet<u64>,
	/// The gaps it still waits for, and when each stops being waited for.
	pub awaited: Vec<(ops::Range<u64>, Option<crate::clock::Instant>)>,
}

/// The live groups the pool evicted after they arrived, by when it did and at what size, and
/// the runs the subscription feeding the copy dropped for itself alone, by when. The feed
/// accounted for them, so a reader that had not taken one yet asks for it again, whatever a
/// fill told it before, instead of giving it up as never sent. An evicted group's size says
/// whether a fill could hold it again (see [`TrackState::unholdable`]): one bigger than the
/// room beside the pins and the holds would be evicted again as it lands, and asked again,
/// forever.
///
/// Kept a miss grace, the window the arrivals hold a gap for: a group's successor arrived
/// before it, so by then every reader's budget has given up on the group anyway. Entries
/// come in time order, so expiring is a pop from the front. Each entry bills the pool
/// [`LOST_OVERHEAD`], and paying eviction debt forgets the oldest first: a group forgotten
/// early is given up as never sent, as one past the grace is.
#[derive(Default)]
pub(super) struct Lost {
	keys: BTreeMap<u64, Eviction>,
	// Dropped runs, by when: a run is as cheap as a key, however wide a peer made it.
	dropped: RangeMap<u64, crate::clock::Instant>,
	// Every entry still within the grace, one re-arrived since included until it expires,
	// which bounds this by the entries in a grace.
	order: VecDeque<(crate::clock::Instant, ops::Range<u64>)>,
}

/// One group [`Lost`] holds.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Eviction {
	at: crate::clock::Instant,
	/// What the group cost the pool when it was evicted.
	size: u64,
}

/// What one [`Lost`] entry bills: its slot in the order, and its key's or run's entry, at
/// the half-packed node a `BTreeMap` averages.
pub(super) const LOST_OVERHEAD: u64 = {
	let (key, run) = (
		size_of::<(u64, Eviction)>(),
		size_of::<(ops::Range<u64>, crate::clock::Instant)>(),
	);
	(size_of::<(crate::clock::Instant, ops::Range<u64>)>() + 2 * if key > run { key } else { run }) as u64
};

impl Lost {
	/// Record `key`, evicted at `now` at `size`.
	pub fn evicted(&mut self, key: u64, now: crate::clock::Instant, size: u64) {
		self.keys.insert(key, Eviction { at: now, size });
		self.order.push_back((now, key..key + 1));
	}

	/// Record `run`, which the subscription feeding the copy dropped for itself alone at `now`.
	/// A run already recorded whole keeps its first record, so a peer repeating a drop costs
	/// no entry per message.
	pub fn dropped(&mut self, run: ops::Range<u64>, now: crate::clock::Instant) {
		if run.is_empty() || self.dropped.gaps(&run).next().is_none() {
			return;
		}
		self.dropped.insert(run.clone(), now);
		self.order.push_back((now, run));
	}

	/// Forget every run the feed dropped for itself: a new subscription replacing it may
	/// deliver them. Their entries in the order expire as usual, forgetting nothing then.
	pub fn forget_dropped(&mut self) {
		self.dropped.clear();
	}

	/// Forget every run the feed dropped from `from` on, past the track's end, where nothing
	/// exists to ask for. Their entries in the order expire as usual, forgetting nothing then.
	pub fn forget_dropped_from(&mut self, from: u64) {
		if from < u64::MAX {
			self.dropped.remove(from..u64::MAX);
		}
	}

	/// The parts of `run` the feed has not itself dropped, even if its floor moved lower.
	pub(super) fn not_dropped<'a>(&'a self, run: &'a ops::Range<u64>) -> impl Iterator<Item = ops::Range<u64>> + 'a {
		self.dropped.gaps(run)
	}

	/// The cache holds `key` again.
	pub fn cached(&mut self, key: u64) {
		self.keys.remove(&key);
		self.dropped.remove(key..key + 1);
	}

	/// Forget what was lost a full `grace` ago.
	pub fn expire(&mut self, now: crate::clock::Instant, grace: Duration) {
		while let Some((at, _)) = self.order.front() {
			if now.duration_since(*at) < grace {
				break;
			}
			let (at, run) = self.order.pop_front().expect("checked");
			self.forget(run, at);
		}
	}

	/// Forget the oldest entry, returning whether there was one.
	pub fn forget_oldest(&mut self) -> bool {
		let Some((at, run)) = self.order.pop_front() else {
			return false;
		};
		self.forget(run, at);
		true
	}

	/// Forget what of `run` was lost at `at`, unless it was lost again since.
	fn forget(&mut self, run: ops::Range<u64>, at: crate::clock::Instant) {
		if run.end == run.start + 1 && self.keys.get(&run.start).is_some_and(|eviction| eviction.at == at) {
			self.keys.remove(&run.start);
		}
		let stale: Vec<ops::Range<u64>> = self
			.dropped
			.overlapping(&run)
			.filter(|(_, when)| **when == at)
			.map(|(dropped, _)| dropped.start.max(run.start)..dropped.end.min(run.end))
			.collect();
		for stale in stale {
			self.dropped.remove(stale);
		}
	}

	/// Whether it holds an entry for any key in `groups`, expired or not.
	pub fn holds(&self, groups: ops::RangeInclusive<u64>) -> bool {
		let run = *groups.start()..groups.end().saturating_add(1);
		self.keys.range(groups).next().is_some() || self.dropped.overlaps(&run)
	}

	/// Whether it holds no entry, expired or not.
	pub fn is_empty(&self) -> bool {
		self.order.is_empty()
	}

	/// How many entries it holds, each billed [`LOST_OVERHEAD`].
	pub fn len(&self) -> usize {
		self.order.len()
	}

	/// The keys in `hole` lost less than `grace` before `now`.
	fn within(&self, hole: ops::Range<u64>, now: crate::clock::Instant, grace: Duration) -> RangeSet<u64> {
		let mut within: RangeSet<u64> = self
			.keys
			.range(hole.clone())
			.filter(|(_, eviction)| now.duration_since(eviction.at) < grace)
			.map(|(key, _)| *key..key + 1)
			.collect();
		for (run, at) in self.dropped.overlapping(&hole) {
			if now.duration_since(*at) < grace {
				within.insert(run.start.max(hole.start)..run.end.min(hole.end));
			}
		}
		within
	}

	/// The evicted keys in `groups` it holds, with the size each was evicted at.
	pub(super) fn sizes(&self, groups: ops::Range<u64>) -> impl Iterator<Item = (u64, u64)> + '_ {
		self.keys.range(groups).map(|(key, eviction)| (*key, eviction.size))
	}
}

/// The runs of `run` the cache holds as backfill: servable, but out of the arrival walk.
/// Where a reader's inbox starts taking evictions: no lower than what it handed out every
/// group below, since an evicted group it took is never a miss again. A live reader that
/// reads by arrival never raises its floor, so without this every old group the cache
/// evicts would land with it and count as an eviction to judge again.
fn inbox_floor(low: u64, taken: &Delivered) -> u64 {
	low.max(taken.floor())
}

fn backfill(state: &TrackState, run: ops::Range<u64>) -> RangeSet<u64> {
	state
		.lookup
		.range(run)
		.filter(|(_, slot)| !slot.is_walked() && slot.serves_end())
		.map(|(&key, _)| key..key + 1)
		.collect()
}

/// The runs of `run` the cache holds nothing servable for and no whole group's span covers.
pub(super) fn holes(state: &TrackState, run: ops::Range<u64>) -> Vec<ops::Range<u64>> {
	let mut holes = Vec::new();
	let mut from = state.span_end(run.start).max(run.start);
	if from >= run.end {
		return holes;
	}
	for (&key, slot) in state.lookup.range(from..run.end) {
		if !slot.serves_end() {
			continue;
		}
		if from < key {
			holes.push(from..key);
		}
		from = slot.end().map_or(key + 1, |end| end.max(key + 1));
		if from >= run.end {
			break;
		}
	}
	if from < run.end {
		holes.push(from..run.end);
	}
	holes
}

/// The parts of `run` at or above `from` inside `admitted`.
fn clip(run: ops::Range<u64>, from: u64, admitted: &RangeInclusiveSet<u64>) -> Vec<ops::Range<u64>> {
	let run = run.start.max(from)..run.end;
	if run.is_empty() {
		return Vec::new();
	}
	let inclusive: RangeInclusive<u64> = run.start..=run.end - 1;
	admitted
		.overlapping(&inclusive)
		.map(|inside| (*inside.start()).max(run.start)..(*inside.end()).min(run.end - 1) + 1)
		.collect()
}

/// The misses a reader gave up, billed with its record and forgotten where it folds: it
/// settled those keys, so never asks a fill for them again.
impl super::super::record::Beside for Misses {
	fn runs(&self) -> u64 {
		(self.given_up.len() + self.skipped.len() + self.stale.len() + self.unasked.len()) as u64
	}

	fn given_up_end(&self, key: u64) -> Option<u64> {
		self.given_up.get(&key).map(|run| run.end)
	}

	fn next_held(&self, key: u64) -> Option<u64> {
		let span = key..u64::MAX;
		let deferred = match self.deferred.runs.range(..=key).next_back() {
			Some((_, (end, _))) if *end > key => Some(key),
			_ => self.deferred.runs.range(key..).next().map(|(start, _)| *start),
		};
		[
			self.given_up.overlapping(&span).next().map(|run| run.start.max(key)),
			self.refused.overlapping(&span).next().map(|run| run.start.max(key)),
			self.holders
				.overlapping(&span)
				.next()
				.map(|(run, _)| run.start.max(key)),
			self.unasked.overlapping(&span).next().map(|run| run.start.max(key)),
			self.filled.range(key..).next().copied(),
			deferred,
		]
		.into_iter()
		.flatten()
		.min()
	}

	fn forget(&mut self, folded: ops::Range<u64>) {
		if !folded.is_empty() {
			self.given_up.remove(folded.clone());
			self.skipped.remove(folded.clone());
			self.stale.remove(folded);
		}
	}
}

#[cfg(test)]
mod tests {
	use super::super::{Servable, Subscription};
	use super::*;
	use crate::Error;
	use crate::frame::Frame;

	/// A refusal starts a deferred grace after the judge returned: either no handler
	/// could take the fill, or one refused it later. Both must arm the gap's own deadline.
	#[test]
	fn a_refused_fill_wakes_at_the_live_gaps_deadline() {
		use std::sync::atomic::{AtomicBool, Ordering};

		#[derive(Default)]
		struct Flag(AtomicBool);
		impl Wake for Flag {
			fn wake(self: Arc<Self>) {
				self.0.store(true, Ordering::Relaxed);
			}
		}

		for handled in [false, true] {
			let broadcast = crate::broadcast::Info::default().produce();
			let track = broadcast.create_track("grace", crate::track::Info::default()).unwrap();
			let pool = &broadcast.info().pool;
			let opened = track.consume().now();
			let noop = kio::Waiter::noop();
			pool.poll(opened, &noop);
			let budget = Duration::from_secs(1);
			let _reader = track.subscribe(Subscription::default().with_max(budget));
			track.received();
			for key in [0, 2] {
				track
					.create_empty(crate::group::Info { start: key })
					.unwrap()
					.finish()
					.unwrap();
			}
			let requests = handled.then(|| track.requests());
			let state = track.state.consume();
			let fills = state.read().fills.clone();
			let mut misses = Misses::default();
			let mut given_up = Vec::new();
			misses.ask(
				&state,
				&fills,
				&RangeSet::from_iter(std::iter::once(1..2)),
				&Asking {
					priority: 0,
					order: Order::Ascending,
				},
				&mut given_up,
			);
			let flag = Arc::new(Flag::default());
			let waiter = kio::Waiter::new(flag.clone().into());
			misses.resolve(&state, &mut given_up, &waiter);
			if let Some(requests) = requests {
				pool.poll(opened.saturating_add(budget / 2), &noop);
				let Poll::Ready(Ok(fill)) = requests.poll_requested_fill_group(&noop) else {
					panic!("the queued fill");
				};
				fill.reject(Error::Stream(crate::StreamError::NotFound));
				misses.resolve(&state, &mut given_up, &waiter);
			}
			assert!(misses.refused.contains(&1));
			assert!(given_up.is_empty(), "the live feed may still deliver the group");
			flag.0.store(false, Ordering::Relaxed);
			let deadline = opened.saturating_add(budget);
			assert_eq!(
				pool.poll(deadline.saturating_sub(Duration::from_micros(1)), &noop),
				Some(deadline)
			);
			assert!(!flag.0.load(Ordering::Relaxed));
			pool.poll(deadline, &noop);
			assert!(
				flag.0.load(Ordering::Relaxed),
				"handled={handled}: the refusal's grace wakes the reader"
			);
		}
	}

	/// A stale drop adopted as the reader's own verdict rests on the groups the upstream saw
	/// under its cap: the reader lowering its cap afterwards no longer reads them, so it asks
	/// the run again instead of keeping a verdict it never saw the grounds of.
	#[kio::test]
	async fn an_adopted_stale_verdict_is_asked_again_once_the_cap_moves() {
		let broadcast = crate::broadcast::Info::default().produce();
		let track = broadcast
			.create_track("adopted", crate::track::Info::default())
			.unwrap();
		let budget = Duration::from_secs(5);
		let _reader = track.subscribe(Subscription::default().with_max(budget));
		for key in [4, 0] {
			track
				.create_empty(crate::group::Info { start: key })
				.unwrap()
				.finish()
				.unwrap();
		}
		track.give_up(1..3, Hole::stale(budget).capped(Some(5)));
		let state = track.state.read();
		let coverage = |cap: u64| Some((Cover::new(std::iter::once(0..=cap - 1)), Some(cap)));
		let drift = |cap: u64| Drift {
			budget: Budget::uniform(budget),
			naming: None,
			bound: None,
			edge: state.drift_edge(&Servable::ALL),
			coverage: coverage(cap),
		};
		let mut misses = Misses::default();
		let mut given_up = Vec::new();
		let waiter = kio::Waiter::noop();
		misses.judge(
			&state,
			(0, 0, Some(5)),
			None,
			None,
			None,
			|span| [span].into_iter().collect(),
			&Delivered::default(),
			&drift(5),
			&mut given_up,
			&waiter,
		);
		assert!(misses.given_up.contains(&1) && misses.given_up.contains(&2), "adopted");
		assert!(
			misses.retake(&drift(5)).is_empty(),
			"the cap it was judged within still holds"
		);
		assert!(misses.unanswered(&state, 1..3, &drift(5)).is_empty());

		// Lowered to 4, the reader never sees what lies at 4, which the upstream's verdict
		// may rest on.
		let run: RangeSet<u64> = std::iter::once(1..3).collect();
		assert_eq!(misses.unanswered(&state, 1..3, &drift(4)), run);
		assert_eq!(misses.retake(&drift(4)), run);
		assert!(misses.stale.is_empty() && misses.adopted_under.is_none());
	}

	/// A run settles a reader from some start on, so a coverage that stops reading only the
	/// groups just above its start asks again that start's prefix, and keeps the rest.
	#[kio::test]
	async fn an_adopted_stale_verdict_is_asked_again_only_where_it_stops_settling() {
		let broadcast = crate::broadcast::Info::default().produce();
		let track = broadcast
			.create_track("clipped", crate::track::Info::default())
			.unwrap();
		let budget = Duration::from_secs(5);
		let _reader = track.subscribe(Subscription::default().with_max(budget));
		for key in [4, 0] {
			track
				.create_empty(crate::group::Info { start: key })
				.unwrap()
				.finish()
				.unwrap();
		}
		track.give_up(1..4, Hole::stale(budget).capped(Some(5)));
		let state = track.state.read();
		let drift = |groups: ops::RangeInclusive<u64>| Drift {
			budget: Budget::uniform(budget),
			naming: None,
			bound: None,
			edge: state.drift_edge(&Servable::ALL),
			coverage: Some((Cover::new(std::iter::once(groups)), Some(5))),
		};
		let mut misses = Misses::default();
		let mut given_up = Vec::new();
		let waiter = kio::Waiter::noop();
		misses.judge(
			&state,
			(0, 0, Some(5)),
			None,
			None,
			None,
			|span| [span].into_iter().collect(),
			&Delivered::default(),
			&drift(0..=4),
			&mut given_up,
			&waiter,
		);
		assert!(misses.given_up.contains(&1) && misses.given_up.contains(&3), "adopted");

		// Reading only 3..=4, it no longer reads what lies above 1, but still all that lies
		// above 2: only group 1 is open again.
		let open: RangeSet<u64> = std::iter::once(1..2).collect();
		assert_eq!(misses.unanswered(&state, 1..4, &drift(3..=4)), open);
		assert_eq!(misses.retake(&drift(3..=4)), open);
		let kept: RangeSet<u64> = misses.stale.iter().map(|(run, _)| run.clone()).collect();
		assert_eq!(kept, std::iter::once(2..4).collect(), "the rest stays adopted");
		assert!(misses.adopted_under.is_some());
		assert!(misses.retake(&drift(3..=4)).is_empty());
	}

	/// A budget that varies by group is held to its widest, so a range that widens it asks an
	/// adopted verdict again though no group's own budget grew.
	#[kio::test]
	async fn an_adopted_stale_verdict_is_asked_again_once_the_budget_varies() {
		use super::super::super::subscription::{Joining, Unheld, Window};
		use crate::track::{Range, Start};

		let broadcast = crate::broadcast::Info::default().produce();
		let track = broadcast.create_track("varied", crate::track::Info::default()).unwrap();
		let budget = Duration::from_secs(5);
		let _reader = track.subscribe(Subscription::default().with_max(budget));
		for key in [4, 0] {
			track
				.create_empty(crate::group::Info { start: key })
				.unwrap()
				.finish()
				.unwrap();
		}
		track.give_up(1..3, Hole::stale(budget).capped(Some(5)));
		let state = track.state.read();
		let groups = Cover::new(std::iter::once(0..=4));
		let drift = |budget: Budget| Drift {
			budget,
			naming: None,
			bound: None,
			edge: state.drift_edge(&Servable::ALL),
			coverage: Some((groups.clone(), Some(5))),
		};
		let mut misses = Misses::default();
		let mut given_up = Vec::new();
		let waiter = kio::Waiter::noop();
		let uniform = drift(Budget::uniform(budget));
		misses.judge(
			&state,
			(0, 0, Some(5)),
			None,
			None,
			None,
			|span| [span].into_iter().collect(),
			&Delivered::default(),
			&uniform,
			&mut given_up,
			&waiter,
		);
		assert!(misses.given_up.contains(&1) && misses.given_up.contains(&2), "adopted");

		// A second join twice as wide raises the widest budget past the verdict's, while the
		// groups the verdict covers still get the budget they were judged under.
		let join = |max| {
			Range::from(Start::Live {
				min: None,
				max: Some(max),
			})
		};
		let ranges = [(0, join(budget)), (1, join(budget * 2))];
		let placed = |key| Joining::At(if key == 0 { 1 } else { 4 });
		let varied = Window::keyed_since(ranges, placed, None, &Unheld).budget();
		assert!(!varied.is_uniform() && varied.at(1) == budget && varied.widest() == budget * 2);
		let varied = drift(varied);
		let run: RangeSet<u64> = std::iter::once(1..3).collect();
		assert_eq!(misses.unanswered(&state, 1..3, &varied), run);
		assert_eq!(misses.retake(&varied), run);
		assert!(misses.stale.is_empty() && misses.adopted_under.is_none());
	}

	#[kio::test]
	async fn a_recreated_accounted_group_clears_its_earlier_fill_refusal() {
		let broadcast = crate::broadcast::Info::default().produce();
		let mut track = broadcast
			.create_track("recreated", crate::track::Info::default())
			.unwrap();
		let budget = Duration::from_secs(5);
		let _reader = track.subscribe(Subscription::default().with_max(budget));
		// Newest first, so the publisher skips nothing below it: group 2 is a live gap a fill
		// may answer.
		for key in [4, 0] {
			track
				.create_empty(crate::group::Info { start: key })
				.unwrap()
				.finish()
				.unwrap();
		}
		track.start_at(3).unwrap();
		let mut misses = Misses::default();
		let mut given_up = Vec::new();
		let waiter = kio::Waiter::noop();
		let state = track.state.read();
		let drift = Drift {
			budget: Budget::uniform(budget),
			naming: None,
			bound: None,
			edge: state.drift_edge(&Servable::ALL),
			coverage: None,
		};
		let asks = misses.judge(
			&state,
			(0, 0, None),
			None,
			None,
			None,
			|span| [span].into_iter().collect(),
			&Delivered::default(),
			&drift,
			&mut given_up,
			&waiter,
		);
		let fills = state.fills.clone();
		drop(state);
		misses.ask(
			&track.state.consume(),
			&fills,
			&asks,
			&Asking {
				priority: 0,
				order: Order::Ascending,
			},
			&mut given_up,
		);
		assert!(
			misses.refused.contains(&2),
			"a missing fill is refused while the live gap stays open"
		);

		// An arrival and cut happen while the cursor is idle. The drop suppresses asking
		// again, and reclaiming the cut removes the cached incarnation before the probe.
		track
			.create_empty(crate::group::Info { start: 2 })
			.unwrap()
			.handle()
			.abort(Error::Stream(crate::StreamError::Cancel))
			.unwrap();
		track.drop_groups(2..3);
		track.modify().unwrap().uncache(2);
		let state = track.state.read();
		assert!(state.drops.contains_key(&2));
		assert!(!state.lookup.contains_key(&2));
		misses.judge(
			&state,
			(0, 0, None),
			None,
			None,
			None,
			|_| panic!("the edge has not moved"),
			&Delivered::default(),
			&drift,
			&mut given_up,
			&waiter,
		);
		assert!(misses.refused.contains(&2));
		let revision = state.arrivals.changes().revision();
		drop(state);
		track
			.create_empty(crate::group::Info { start: 2 })
			.unwrap()
			.finish()
			.unwrap();
		let state = track.state.read();
		assert!(state.drops.is_empty(), "recreation removed the last drop run");
		assert!(state.arrivals.covers(2..3));
		assert!(
			state.arrivals.changes().revision() > revision,
			"the real incarnation invalidates its current run"
		);
		misses.judge(
			&state,
			(0, 0, None),
			None,
			None,
			None,
			|_| panic!("recreation extends no span"),
			&Delivered::default(),
			&drift,
			&mut given_up,
			&waiter,
		);
		assert!(
			!misses.refused.contains(&2),
			"the live cached incarnation is no longer refused"
		);
		assert!(given_up.is_empty(), "a live recreation is never given up");
	}

	#[kio::test]
	async fn releasing_both_pieces_of_a_split_join_drops_it_once() {
		let broadcast = crate::broadcast::Info::default().produce();
		let track = broadcast.create_track("split", crate::track::Info::default()).unwrap();
		let fills = track.state.read().fills.clone();
		fills.lock().add_handler();
		let mut misses = Misses::default();
		let mut given_up = Vec::new();
		misses.ask(
			&track.state.consume(),
			&fills,
			&RangeSet::from_iter(std::iter::once(0..3)),
			&Asking {
				priority: 0,
				order: Order::Ascending,
			},
			&mut given_up,
		);
		assert_eq!(misses.joins.len(), 1, "one fill covers the whole run");

		// Refusing the middle group splits the join's holder in two.
		misses.release(&RangeSet::from_iter(std::iter::once(1..2)));
		assert_eq!(misses.joins.len(), 1);
		misses.release(&RangeSet::from_iter([0..1, 2..3]));
		assert!(misses.joins.is_empty(), "the join goes with its last piece");
		assert!(misses.holders.is_empty());
	}

	#[kio::test]
	async fn an_aborted_live_group_is_asked_again_after_a_fill_refusal() {
		let broadcast = crate::broadcast::Info::default().produce();
		let mut track = broadcast
			.create_track("aborted", crate::track::Info::default())
			.unwrap();
		let budget = Duration::from_secs(5);
		let _reader = track.subscribe(Subscription::default().with_max(budget));
		// Newest first, so the publisher skips nothing below it: group 2 is a live gap a fill
		// may answer.
		for key in [4, 0] {
			track
				.create_empty(crate::group::Info { start: key })
				.unwrap()
				.finish()
				.unwrap();
		}
		track.start_at(3).unwrap();
		let mut misses = Misses::default();
		let mut given_up = Vec::new();
		let waiter = kio::Waiter::noop();
		let state = track.state.read();
		let drift = Drift {
			budget: Budget::uniform(budget),
			naming: None,
			bound: None,
			edge: state.drift_edge(&Servable::ALL),
			coverage: None,
		};
		let asks = misses.judge(
			&state,
			(0, 0, None),
			None,
			None,
			None,
			|span| [span].into_iter().collect(),
			&Delivered::default(),
			&drift,
			&mut given_up,
			&waiter,
		);
		let fills = state.fills.clone();
		drop(state);
		misses.ask(
			&track.state.consume(),
			&fills,
			&asks,
			&Asking {
				priority: 0,
				order: Order::Ascending,
			},
			&mut given_up,
		);
		assert!(misses.refused.contains(&2));

		// The live feed delivers group 2 but aborts it: an abort is retryable, so like an
		// evicted group it is lost rather than refused, and the reader asks for it again.
		track
			.create_empty(crate::group::Info { start: 2 })
			.unwrap()
			.handle()
			.abort(Error::Stream(crate::StreamError::Cancel))
			.unwrap();
		let state = track.state.read();
		assert!(!state.lookup.contains_key(&2), "the track reclaims it at once");
		let asks = misses.judge(
			&state,
			(0, 0, None),
			None,
			None,
			None,
			|_| panic!("the edge has not moved"),
			&Delivered::default(),
			&drift,
			&mut given_up,
			&waiter,
		);
		assert!(asks.contains(&2), "an aborted group is asked again");
		assert!(given_up.is_empty(), "an abort is no verdict");
	}

	/// A group a fill refused that then arrives live and is evicted before the reader takes
	/// it was delivered, not passed over: the reader asks for it again rather than giving it
	/// up as never sent.
	#[kio::test]
	async fn a_refused_group_evicted_after_it_arrived_is_asked_again() {
		let broadcast = crate::broadcast::Info::default().produce();
		let mut track = broadcast
			.create_track("evicted", crate::track::Info::default())
			.unwrap();
		let budget = Duration::from_secs(5);
		let _reader = track.subscribe(Subscription::default().with_max(budget));
		// Newest first, so the publisher skips nothing below it: group 2 is a live gap a fill
		// may answer.
		for key in [4, 0] {
			track
				.create_empty(crate::group::Info { start: key })
				.unwrap()
				.finish()
				.unwrap();
		}
		track.start_at(3).unwrap();
		let mut misses = Misses::default();
		let mut given_up = Vec::new();
		let waiter = kio::Waiter::noop();
		let state = track.state.read();
		let drift = Drift {
			budget: Budget::uniform(budget),
			naming: None,
			bound: None,
			edge: state.drift_edge(&Servable::ALL),
			coverage: None,
		};
		let asks = misses.judge(
			&state,
			(0, 0, None),
			None,
			None,
			None,
			|span| [span].into_iter().collect(),
			&Delivered::default(),
			&drift,
			&mut given_up,
			&waiter,
		);
		let fills = state.fills.clone();
		drop(state);
		let asking = Asking {
			priority: 0,
			order: Order::Ascending,
		};
		misses.ask(&track.state.consume(), &fills, &asks, &asking, &mut given_up);
		assert!(misses.refused.contains(&2));

		// Group 2 arrives whole and the pool evicts it before this reader judges again.
		track
			.create_empty(crate::group::Info { start: 2 })
			.unwrap()
			.finish()
			.unwrap();
		track.modify().unwrap().evict_for_debt(2);
		let state = track.state.read();
		assert!(!state.lookup.contains_key(&2));
		let asks = misses.judge(
			&state,
			(0, 0, None),
			None,
			None,
			None,
			|_| panic!("the edge has not moved"),
			&Delivered::default(),
			&drift,
			&mut given_up,
			&waiter,
		);
		assert!(given_up.is_empty(), "a delivered group is never given up as unsent");
		assert!(asks.contains(&2), "the evicted group is asked again");
		assert!(!misses.refused.contains(&2), "its arrival lifted the refusal");
	}

	/// A peer repeating a drop of the same run costs one entry, not one per message, and a
	/// wider repeat records what it adds.
	#[test]
	fn a_repeated_drop_costs_one_entry() {
		let start = crate::clock::Instant::ZERO;
		let mut lost = Lost::default();
		for _ in 0..100 {
			lost.dropped(0..1, start);
		}
		assert_eq!(lost.len(), 1);
		lost.dropped(0..2, start.saturating_add(Duration::from_millis(1)));
		assert_eq!(lost.len(), 2);
		assert!(lost.holds(0..=1));
	}

	/// What the pool evicted, and what the feed's subscription dropped, is kept a grace, so a
	/// flood of them holds only those of the last grace, and a key cached again is no longer
	/// lost.
	#[test]
	fn lost_groups_are_kept_a_grace() {
		let grace = Duration::from_millis(500);
		let start = crate::clock::Instant::ZERO;
		let mut lost = Lost::default();
		lost.evicted(1, start, 1);
		lost.evicted(2, start.saturating_add(Duration::from_millis(100)), 1);
		lost.dropped(5..8, start.saturating_add(Duration::from_millis(150)));
		lost.evicted(3, start.saturating_add(Duration::from_millis(200)), 1);
		lost.cached(3);
		lost.cached(6);
		let at = start.saturating_add(Duration::from_millis(550));
		assert_eq!(
			lost.within(0..10, at, grace).iter().cloned().collect::<Vec<_>>(),
			vec![2..3, 5..6, 7..8],
			"1 aged out, 3 and 6 cached again"
		);
		assert!(lost.holds(7..=9) && !lost.holds(8..=9));
		lost.expire(at, grace);
		assert_eq!(
			lost.len(),
			3,
			"the entries still within the grace and the re-cached one wait"
		);
		lost.expire(start.saturating_add(Duration::from_millis(700)), grace);
		assert_eq!(lost.len(), 0);
		assert!(lost.keys.is_empty() && lost.dropped.is_empty());
	}
	#[kio::test]
	async fn unchanged_probes_and_late_arrivals_keep_other_gap_deadlines() {
		let broadcast = crate::broadcast::Info::default().produce();
		let track = broadcast.create_track("sparse", crate::track::Info::default()).unwrap();
		// A received copy, whose live gaps are filled or waited for, not skipped.
		track.received();
		let budget = Duration::from_secs(5);
		let _reader = track.subscribe(Subscription::default().with_max(budget));
		for key in [0, 2, 4] {
			track
				.create_empty(crate::group::Info { start: key })
				.unwrap()
				.finish()
				.unwrap();
		}
		let mut misses = Misses::default();
		let mut given_up = Vec::new();
		let waiter = kio::Waiter::noop();
		let state = track.state.read();
		let drift = Drift {
			budget: Budget::uniform(budget),
			naming: None,
			bound: None,
			edge: state.drift_edge(&Servable::ALL),
			coverage: None,
		};
		assert!(
			misses
				.judge(
					&state,
					(0, 0, None),
					None,
					None,
					None,
					|span| [span].into_iter().collect(),
					&Delivered::default(),
					&drift,
					&mut given_up,
					&waiter
				)
				.is_empty()
		);
		assert_eq!(misses.deferred.overlapping(0..5).collect::<Vec<_>>(), vec![1..2, 3..4]);
		let deadline = misses.deferred.deadline();
		assert!(
			misses
				.judge(
					&state,
					(0, 0, None),
					None,
					None,
					None,
					|_| panic!("an unchanged probe rebuilds no span"),
					&Delivered::default(),
					&drift,
					&mut given_up,
					&waiter
				)
				.is_empty()
		);
		drop(state);
		track
			.create_empty(crate::group::Info { start: 1 })
			.unwrap()
			.finish()
			.unwrap();
		let state = track.state.read();
		assert!(
			misses
				.judge(
					&state,
					(0, 0, None),
					None,
					None,
					None,
					|_| panic!("a late arrival extends no span"),
					&Delivered::default(),
					&drift,
					&mut given_up,
					&waiter
				)
				.is_empty()
		);
		assert_eq!(misses.deferred.overlapping(0..5).collect::<Vec<_>>(), vec![3..4]);
		assert_eq!(misses.deferred.deadline(), deadline);
		drop(state);
		broadcast.info().pool.step(budget);
		let state = track.state.read();
		let asks = misses.judge(
			&state,
			(0, 0, None),
			None,
			None,
			None,
			|_| panic!("a due gap extends no span"),
			&Delivered::default(),
			&drift,
			&mut given_up,
			&waiter,
		);
		assert!(asks.is_empty(), "the successor has aged past this reader's budget too");
		assert_eq!(
			given_up,
			vec![(3..4, Hole::stale(drift.budget.widest()))],
			"judged stale under the reader's budget"
		);
		assert!(misses.deferred.runs.is_empty());
	}

	/// A grace change with nothing deferred has no deadline to move, so an unchanged probe
	/// skips it; the next gap is still timed by the new grace.
	#[kio::test]
	async fn a_grace_change_with_nothing_deferred_times_the_next_gap() {
		let broadcast = crate::broadcast::Info::default().produce();
		let track = broadcast
			.create_track("grace", crate::track::Info::default().with_max_age(None))
			.unwrap();
		// A received copy, whose live gaps are filled or waited for, not skipped.
		track.received();
		let budget = Duration::from_secs(5);
		let _reader = track.subscribe(Subscription::default().with_max(budget));
		for key in 0..3 {
			track
				.create_empty(crate::group::Info { start: key })
				.unwrap()
				.finish()
				.unwrap();
		}
		let mut misses = Misses::default();
		let mut given_up = Vec::new();
		let waiter = kio::Waiter::noop();
		let state = track.state.read();
		let drift = Drift {
			budget: Budget::uniform(budget),
			naming: None,
			bound: None,
			edge: state.drift_edge(&Servable::ALL),
			coverage: None,
		};
		let full = |span| [span].into_iter().collect();
		assert!(
			misses
				.judge(
					&state,
					(0, 0, None),
					None,
					None,
					None,
					full,
					&Delivered::default(),
					&drift,
					&mut given_up,
					&waiter
				)
				.is_empty()
		);
		assert!(misses.deferred.runs.is_empty(), "a contiguous feed defers nothing");
		drop(state);

		let wider = Duration::from_secs(20);
		let _wide = track.subscribe(Subscription::default().with_max(wider));
		let state = track.state.read();
		assert_eq!(state.arrival_grace(), wider);
		assert!(
			misses
				.judge(
					&state,
					(0, 0, None),
					None,
					None,
					None,
					|_| panic!("nothing deferred: the new grace waits for a change"),
					&Delivered::default(),
					&drift,
					&mut given_up,
					&waiter
				)
				.is_empty()
		);
		drop(state);

		track
			.create_empty(crate::group::Info { start: 4 })
			.unwrap()
			.finish()
			.unwrap();
		let state = track.state.read();
		let opened = state.cache.pool().now_wall();
		assert!(
			misses
				.judge(
					&state,
					(0, 0, None),
					None,
					None,
					None,
					full,
					&Delivered::default(),
					&drift,
					&mut given_up,
					&waiter
				)
				.is_empty()
		);
		assert_eq!(misses.deferred.overlapping(0..5).collect::<Vec<_>>(), vec![3..4]);
		assert_eq!(
			misses.deferred.deadline(),
			Some(opened.saturating_add(wider)),
			"timed by the new grace"
		);
	}

	#[test]
	fn adopting_a_prefix_rejudges_a_parked_fill() {
		let broadcast = crate::broadcast::Info::default().produce();
		let track = broadcast
			.create_track(
				"expiry",
				crate::track::Info::default().with_timescale(crate::Timescale::MILLI),
			)
			.unwrap();
		let frame = |ms| Frame::new(crate::Timestamp::from_millis(ms).unwrap(), bytes::Bytes::new());
		let mut prefix = crate::group::Info { start: 10 }.produce();
		prefix.write_frame(frame(10)).unwrap();
		let head = prefix.consume().handoff().head().unwrap();
		let mut successor = track.create_empty(crate::group::Info { start: 10 }).unwrap();
		successor.start_at(1).unwrap();
		successor.write_frame(frame(100)).unwrap();
		let mut edge = track.create_empty(crate::group::Info { start: 120 }).unwrap();
		edge.write_frame(frame(120)).unwrap();
		let drift = Drift {
			budget: Budget::uniform(Duration::from_millis(50)),
			naming: None,
			bound: None,
			edge: track.state.read().drift_edge(&Servable::ALL),
			coverage: None,
		};
		let mut misses = Misses::default();
		misses.wanted.insert(1..2);
		let mut given_up = Vec::new();
		let state = track.state.consume();
		let waiter = kio::Waiter::noop();
		misses.expire(&state, &drift, &mut given_up, &waiter);
		assert!(given_up.is_empty());
		successor.handle().adopt_head(&head);
		misses.expire(&state, &drift, &mut given_up, &waiter);
		assert_eq!(given_up.first().map(|(run, _)| run.clone()), Some(1..2));
	}

	/// Judging the stretches a fill still owes by their shared successor gives up exactly
	/// what judging each stretch alone would, as groups arrive, start, abort, or leave the
	/// cache in any order, on either clock, against a window of one run or several, under one
	/// budget or several.
	#[test]
	fn expiring_by_successor_matches_each_stretch_judged_alone() {
		use super::super::super::subscription::{Cover, Joining, Unheld, Window};
		use crate::Timestamp;
		use crate::track::{Range, Start};

		/// The old judgement: each stretch between the live groups cached in a wanted run, cut
		/// where the budget changes, by its own start.
		fn each(misses: &Misses, state: &TrackState, drift: &Drift) -> (RangeSet<u64>, RangeSet<u64>) {
			let waiter = kio::Waiter::noop();
			let (mut stale, mut arrived) = (RangeSet::new(), RangeSet::new());
			for run in misses.wanted.iter() {
				let mut from = run.start;
				let cached = state
					.lookup
					.range(run.clone())
					.filter(|(_, slot)| slot.is_walked())
					.map(|(&key, _)| key);
				for at in cached.chain(std::iter::once(run.end)) {
					for (part, budget) in drift.budget.runs(from..at) {
						if state.poll_drifted_wall(part.start, &drift.edge.servable, budget, None, &waiter, |_| {}) {
							stale.insert(part);
						}
					}
					if at < run.end {
						arrived.insert(at..at + 1);
					}
					from = at.saturating_add(1);
				}
			}
			(stale, arrived)
		}

		let seed = std::cell::Cell::new(0x2545_f491_4f6c_dd1d_u64);
		let next = |bound: u64| {
			let mut x = seed.get();
			x ^= x << 13;
			x ^= x >> 7;
			x ^= x << 17;
			seed.set(x);
			x % bound
		};
		const KEYS: u64 = 32;
		let at = |millis| Timestamp::from_millis(millis).unwrap();
		let mut judged = 0;
		for round in 0..400 {
			let broadcast = crate::broadcast::Info::default().produce();
			let track = broadcast
				.create_track(
					"expire",
					crate::track::Info::default().with_timescale(crate::Timescale::MILLI),
				)
				.unwrap();
			let mut groups = Vec::new();
			let mut parked = Misses::default();
			let waiter = kio::Waiter::noop();
			let millis = || Duration::from_millis(50 + next(200));
			let budget = match next(2) {
				0 => Budget::uniform(millis()),
				// Two live joins placed anywhere, one maybe unlimited, beside history.
				_ => {
					let join = |max| {
						Range::from(Start::Live {
							min: Some(Duration::from_millis(1 + next(100))),
							max,
						})
					};
					let mut ranges = vec![(0, join(Some(millis()))), (1, join((next(2) == 0).then(millis)))];
					if next(2) == 0 {
						let history = Range {
							start: Start::Oldest,
							end: Some(next(KEYS)),
							..Default::default()
						};
						ranges.push((2, history));
					}
					let placed = [next(KEYS), next(KEYS)];
					let joining = |key: u64| Joining::At(placed[key as usize]);
					Window::keyed_since(ranges, joining, None, &Unheld).budget()
				}
			};
			let runs = |count: u64| -> Vec<_> {
				(0..1 + next(count))
					.map(|_| {
						let start = next(KEYS);
						start..=start + next(6)
					})
					.collect()
			};
			let servable = match next(3) {
				0 => Servable::ALL,
				1 => Servable::Run {
					start: next(8),
					end: Some(KEYS - next(8)),
				},
				_ => Servable::covering(
					Cover::new(runs(6).into_iter().chain(runs(2))),
					(next(3) == 0).then(|| next(KEYS + 2)),
					&Default::default(),
				),
			};
			let mut misses = Misses::default();
			for _ in 0..1 + next(6) {
				let start = next(KEYS);
				misses.wanted.insert(start..start + 1 + next(6));
			}
			parked.wanted = misses.wanted.clone();
			for step in 0..12 {
				let key = next(KEYS);
				match next(8) {
					0..=2 => {
						if let Ok(mut group) = track.create_empty(crate::group::Info { start: key }) {
							if next(4) > 0 {
								group
									.write_frame(Frame::new(at(key * 20), bytes::Bytes::from_static(b"x")))
									.unwrap();
							}
							groups.push(group);
						}
					}
					3 => {
						if let Some(index) = groups.iter().position(|group| group.start == key) {
							let _ = groups
								.swap_remove(index)
								.handle()
								.abort(Error::Stream(crate::StreamError::Cancel));
						}
					}
					4 => {
						let _ = track.modify().unwrap().uncache(key);
					}
					5 => broadcast.info().pool.step(Duration::from_millis(next(120))),
					6 => {
						if let Some(group) = groups.iter_mut().find(|group| group.start == key) {
							group
								.write_frame(Frame::new(at(key * 20 + 1), bytes::Bytes::new()))
								.unwrap();
						}
					}
					_ => {}
				}
				let state = track.state.read();
				let drift = Drift {
					budget: budget.clone(),
					naming: None,
					bound: None,
					edge: state.drift_edge(&servable),
					coverage: None,
				};
				let expected = each(&misses, &state, &drift);
				let found = misses.expired(&state, &drift, &kio::Waiter::noop(), &mut None);
				judged += expected.0.iter().count();
				assert_eq!(
					(
						found.0.iter().cloned().collect::<Vec<_>>(),
						found.1.iter().cloned().collect::<Vec<_>>()
					),
					(
						expected.0.iter().cloned().collect::<Vec<_>>(),
						expected.1.iter().cloned().collect::<Vec<_>>()
					),
					"round {round} step {step}: wanted {:?}",
					misses.wanted.iter().collect::<Vec<_>>()
				);
				let (stale, arrived) = each(&parked, &state, &drift);
				drop(state);
				let mut remaining = parked.wanted.clone();
				for run in stale.iter().chain(arrived.iter()) {
					remaining.remove(run.clone());
				}
				let mut given_up = Vec::new();
				parked.expire(&track.state.consume(), &drift, &mut given_up, &waiter);
				assert_eq!(parked.wanted, remaining, "cached scan, round {round} step {step}");
				let reported: RangeSet<u64> = given_up.into_iter().map(|(run, _)| run).collect();
				assert_eq!(reported, stale, "stale verdicts, round {round} step {step}");
			}
		}
		assert!(judged > 100, "only {judged} stale runs judged");
	}

	/// A window edited from the one before is followed by what the edit moved over, and ends
	/// up judging and holding exactly what judging the whole window again would: the second
	/// reader below forgets its last window before each move, so it always judges the window
	/// whole.
	#[kio::test]
	async fn a_moved_window_is_judged_as_the_whole_window_would_be() {
		use super::super::super::subscription::Cover;

		let seed = std::cell::Cell::new(0x2545_f491_4f6c_dd1d_u64);
		let next = |bound: u64| {
			let mut x = seed.get();
			x ^= x << 13;
			x ^= x >> 7;
			x ^= x << 17;
			seed.set(x);
			x % bound
		};
		const KEYS: u64 = 40;
		let runs = |count: u64| -> Vec<_> {
			(0..next(count + 1))
				.map(|_| {
					let start = next(KEYS);
					start..=start + next(5)
				})
				.collect()
		};
		let snapshot = |misses: &Misses| {
			let sets = [&misses.wanted, &misses.judged, &misses.refused, &misses.given_up]
				.map(|set| set.iter().cloned().collect::<Vec<_>>());
			let deferred: Vec<_> = misses.deferred.overlapping(0..u64::MAX).collect();
			let filled: Vec<_> = misses.filled.iter().copied().collect();
			(sets, deferred, filled, misses.joins.len())
		};
		let mut asked = 0;
		for round in 0..150 {
			let broadcast = crate::broadcast::Info::default().produce();
			let mut track = broadcast.create_track("moved", crate::track::Info::default()).unwrap();
			let budget = Duration::from_secs(5);
			let _reader = track.subscribe(Subscription::default().with_max(budget));
			// A feed with holes, some of them under where it starts, created newest first so the
			// publisher skips none of them.
			let keys: Vec<_> = (0..KEYS).filter(|_| next(3) > 0).collect();
			for &key in keys.iter().rev() {
				track
					.create_empty(crate::group::Info { start: key })
					.unwrap()
					.finish()
					.unwrap();
			}
			if next(2) == 0 {
				track.start_at(next(KEYS / 2)).unwrap();
			}
			let fills = track.state.read().fills.clone();
			fills.lock().add_handler();
			let fixed = runs(6);
			let mut shared = Cover::new(fixed.clone());
			let mut moving: Vec<RangeInclusive<u64>> = Vec::new();
			let cap = (next(3) == 0).then(|| next(KEYS + 4));
			let asking = Asking {
				priority: 0,
				order: Order::Ascending,
			};
			let (mut moved, mut whole) = (Misses::default(), Misses::default());
			let (mut given_moved, mut given_whole) = (Vec::new(), Vec::new());
			for revision in 0..8 {
				let layer = runs(3);
				for run in std::mem::replace(&mut moving, layer.clone()) {
					shared.add(run, -1);
				}
				for run in &layer {
					shared.add(run.clone(), 1);
				}
				let unshared = Cover::new(fixed.iter().chain(&layer).cloned());
				(whole.view, whole.clipped) = (None, None);
				let id = (0, revision, cap);
				for (misses, view, given_up) in [
					(&mut moved, &shared, &mut given_moved),
					(&mut whole, &unshared, &mut given_whole),
				] {
					let target = |span: RangeInclusive<u64>| -> RangeInclusiveSet<u64> {
						let end = cap.map_or(*span.end(), |cap| (*span.end()).min(cap.saturating_sub(1)));
						if cap == Some(0) || *span.start() > end {
							return RangeInclusiveSet::new();
						}
						view.runs(*span.start())
							.take_while(|run| *run.start() <= end)
							.map(|run| *run.start()..=(*run.end()).min(end))
							.collect()
					};
					misses.retain(id, Some(view), || target(0..=u64::MAX - 1));
					let state = track.state.read();
					let drift = Drift {
						budget: Budget::uniform(budget),
						naming: None,
						bound: None,
						edge: state.drift_edge(&Servable::ALL),
						coverage: None,
					};
					let asks = misses.judge(
						&state,
						id,
						Some(view),
						None,
						None,
						target,
						&Delivered::default(),
						&drift,
						given_up,
						&kio::Waiter::noop(),
					);
					drop(state);
					asked += asks.iter().count();
					misses.ask(&track.state.consume(), &fills, &asks, &asking, given_up);
				}
				assert_eq!(
					snapshot(&moved),
					snapshot(&whole),
					"round {round} revision {revision}: {fixed:?} under {moving:?}",
				);
				assert_eq!(given_moved, given_whole, "round {round} revision {revision}");
			}
		}
		assert!(asked > 100, "only {asked} runs asked");
	}

	/// A reader waiting on many fills looks only at the ones that answered, yet each still
	/// wakes it, and wakes the task that read it last: a reader read by another task since
	/// parked learns of the answer too. The read resolves through its idle gate, which wakes
	/// only the task that parked it last.
	#[kio::test]
	async fn an_answered_fill_wakes_the_task_that_read_last() {
		use std::sync::atomic::{AtomicUsize, Ordering};

		#[derive(Default)]
		struct Count(AtomicUsize);
		impl Wake for Count {
			fn wake(self: Arc<Self>) {
				self.0.fetch_add(1, Ordering::Relaxed);
			}
		}

		let broadcast = crate::broadcast::Info::default().produce();
		let mut track = broadcast
			.create_track("fills", crate::track::Info::default().with_max_age(None))
			.unwrap();
		let requests = track.requests();
		track.start_at(12).unwrap();
		// Every range starts at a group held, so each knows where it starts without a lookup.
		for key in [0, 3, 6, 9, 12] {
			track
				.create_empty(crate::group::Info { start: key })
				.unwrap()
				.finish()
				.unwrap();
		}
		// Four groups below where the feed starts, 1, 4, 7, and 10, each a fill of its own,
		// and each in a run of the ranges of its own, so the reader asks them all at once.
		let ranges = [0..2, 3..5, 6..8, 9..11].map(crate::track::Range::groups);
		let mut reader = track.subscribe(
			Subscription::default()
				.with_ranges(ranges.into_iter().chain([crate::track::Range::groups(12..)]))
				.with_max(Duration::from_secs(60)),
		);
		let (first, second) = (Arc::new(Count::default()), Arc::new(Count::default()));
		let waiter = |count: &Arc<Count>| kio::Waiter::new(Waker::from(count.clone()));
		let first_waiter = waiter(&first);
		while let Poll::Ready(Ok(Some(_))) = reader.poll_recv_group(&first_waiter) {}
		let second_waiter = waiter(&second);
		assert!(reader.poll_recv_group(&second_waiter).is_pending());
		let super::super::Inner::Plain(cursor) = &reader.inner else {
			unreachable!("a local subscriber reads its own cursor");
		};
		let misses = cursor.misses.as_ref().expect("the reader asked fills");
		assert_eq!(misses.joins.len(), 4, "one join per fill");
		assert!(
			misses.answered.ids.lock().unwrap().is_empty(),
			"every join was looked at once and parked"
		);

		// One fill answers: only its join is looked at again, and the later task wakes.
		let fill = std::future::poll_fn(|cx| requests.poll_requested_fill(&kio::Waiter::new(cx.waker().clone())))
			.await
			.unwrap()
			.expect("a live track");
		let woken = second.0.load(Ordering::Relaxed);
		fill.drop_groups(fill.start().group..fill.end());
		assert!(
			second.0.load(Ordering::Relaxed) > woken,
			"the task that read last wakes"
		);
		let super::super::Inner::Plain(cursor) = &reader.inner else {
			unreachable!("a local subscriber reads its own cursor");
		};
		let answered = cursor.misses.as_ref().unwrap().answered.ids.lock().unwrap().len();
		assert_eq!(answered, 1, "only the join that answered is looked at again");
		let _ = reader.poll_recv_group(&second_waiter);
		let super::super::Inner::Plain(cursor) = &reader.inner else {
			unreachable!("a local subscriber reads its own cursor");
		};
		assert_eq!(
			cursor.misses.as_ref().unwrap().joins.len(),
			3,
			"the answered fill's join is gone"
		);
	}

	/// A read parked on a fill wakes once it answers, though a drop poll resolved with a
	/// waiter of its own after the read parked: the read then sees the fill give up its
	/// group and ends with the track.
	#[kio::test]
	async fn an_answered_fill_wakes_a_read_a_drop_poll_resolved_after() {
		use std::sync::atomic::{AtomicUsize, Ordering};

		#[derive(Default)]
		struct Count(AtomicUsize);
		impl Wake for Count {
			fn wake(self: Arc<Self>) {
				self.0.fetch_add(1, Ordering::Relaxed);
			}
		}

		let broadcast = crate::broadcast::Info::default().produce();
		let mut track = broadcast
			.create_track("fills", crate::track::Info::default().with_max_age(None))
			.unwrap();
		let requests = track.requests();
		track.start_at(8).unwrap();
		track
			.create_empty(crate::group::Info { start: 8 })
			.unwrap()
			.finish()
			.unwrap();
		let track = track.finish().unwrap();
		// Group 0 lies below where the feed starts: only a fill may deliver it.
		let ranges = [crate::track::Range::groups(0..1), crate::track::Range::groups(8..)];
		let mut reader = track.subscribe(
			Subscription::default()
				.with_ranges(ranges)
				.with_max(Duration::from_secs(60)),
		);
		let (read, drops) = (Arc::new(Count::default()), Arc::new(Count::default()));
		let read_waiter = kio::Waiter::new(Waker::from(read.clone()));
		let drops_waiter = kio::Waiter::new(Waker::from(drops.clone()));
		let mut handed = Vec::new();
		while let Poll::Ready(Ok(Some(group))) = reader.poll_recv_group(&read_waiter) {
			handed.push(group.start);
		}
		assert_eq!(handed, [8]);
		assert!(
			reader.poll_recv_group(&read_waiter).is_pending(),
			"the read waits on the fill for group 0"
		);
		assert!(reader.poll_drop(&drops_waiter).is_pending(), "nothing given up yet");
		assert!(
			reader.poll_drop(&kio::Waiter::noop()).is_pending(),
			"a no-op poll leaves the real registrations in place"
		);

		let fill = std::future::poll_fn(|cx| requests.poll_requested_fill(&kio::Waiter::new(cx.waker().clone())))
			.await
			.unwrap()
			.expect("a live track");
		let (read_woken, drops_woken) = (read.0.load(Ordering::Relaxed), drops.0.load(Ordering::Relaxed));
		fill.drop_groups(fill.start().group..fill.end());
		assert!(read.0.load(Ordering::Relaxed) > read_woken, "the parked read wakes");
		assert!(drops.0.load(Ordering::Relaxed) > drops_woken, "the drop poll wakes");

		// The drop poll takes the answer first, as a publisher forwarding drops may.
		assert!(matches!(reader.poll_drop(&drops_waiter), Poll::Ready((groups, _)) if groups == (0..1)));
		assert!(
			matches!(reader.poll_recv_group(&read_waiter), Poll::Ready(Ok(None))),
			"the read ends once the fill gave up the last group it owed"
		);
	}

	/// The forget log stays a few entries, and a reader behind its coalesced entries judges a
	/// span covering every run it missed, while a current one judges only what is new.
	#[test]
	fn the_forget_log_coalesces_into_spans_covering_what_a_reader_missed() {
		let mut forgotten = Forgotten::default();
		for run in 0..10u64 {
			forgotten.record(10 * run..10 * run + 1);
		}
		assert_eq!(forgotten.runs.len(), FORGOTTEN_KEPT);
		let (runs, revision) = forgotten.since(0);
		let mut missed = RangeSet::new();
		for run in runs {
			missed.insert(run);
		}
		for run in 0..10u64 {
			assert!(missed.contains(&(10 * run)), "run {run} is judged again");
		}
		assert_eq!(revision, 10);
		let (runs, _) = forgotten.since(9);
		let runs: Vec<_> = runs.collect();
		assert_eq!(runs.len(), 1);
		assert_eq!(runs[0], 90..91);
		assert_eq!(forgotten.since(10).0.count(), 0);
	}

	#[test]
	fn deferred_splits_and_replacements_retire_the_old_age_entries() {
		let mut deferred = Deferred::default();
		let early = crate::clock::Instant::ZERO.saturating_add(Duration::from_secs(1));
		let late = early.saturating_add(Duration::from_secs(1));
		deferred.insert(0..u64::MAX, Some(early));
		deferred.insert(10..20, Some(late));
		deferred.remove(5..25);
		assert_eq!(deferred.ages.len(), 2);
		assert_eq!(
			deferred.due(early).iter().cloned().collect::<Vec<_>>(),
			vec![0..5, 25..u64::MAX]
		);
		assert!(deferred.due(late).is_empty());
		assert!(deferred.runs.is_empty());
	}
}

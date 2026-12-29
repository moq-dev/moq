//! A reader's misses: the keys it reads that the cache doesn't hold and the live feed
//! will never deliver, asked of the track's fills until each arrives or is given up.
//!
//! While the feed runs, groups above its newest production still arrive live. Once it ends,
//! history reaches through the largest group reported even if the feed never asked for it. A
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
//! took it is not fetched into the cache again, which would never end. The reader is handed a
//! copy that holds nothing instead, which boards a flight of its own once read (see
//! [`TrackState::lost_copy`]). With no handler serving flights, it is given up.
//!
//! A group its source gave up, as a peer resetting its stream does, was never the cache's to
//! keep, and the source may give it up every time. So a reader asks for one a fill answered
//! again only once, then gives it up.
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
use super::super::record::{Beside, Record};
use super::super::subscription::{Budget, Cover};
pub(super) use super::fill::Asking;
use super::fill::{Ask, FillState, Join};
use super::{Drift, Error, Hole, Order, Position, TrackState, Walk};

/// What a probe judges against: the span read, the feed's newest group, where the feed
/// and readers start, and the drops revision.
type JudgedAt = (u64, u64, Option<u64>, Option<u64>, Option<u64>, super::FeedStart, u64);

/// Everything [`TrackState::awaited`] reads: the span it looks over, empty when nothing is
/// awaited, and the revisions of what the subscription feeds, the drops, the runs the feed
/// dropped for itself, and the arrivals that outlive their record. Equal ones build the same
/// set, so a change to any input must move this.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct AwaitedAt {
	span: ops::Range<u64>,
	fed: u64,
	drops: u64,
	lost: u64,
	arrivals: u64,
	forgotten: Option<u64>,
}

/// A window whose ranges all end: where, and whether it is a fetch.
#[derive(Clone, Copy, Debug)]
pub(super) struct Bound {
	/// The exclusive end.
	pub end: u64,
	/// Whether it reads only the groups it names, as a fetch does (see
	/// [`Subscription::session`](super::Subscription::session)).
	pub fetch: bool,
}

/// The misses of one cursor, judged as what it reads or the feed moves.
#[derive(Default)]
pub(super) struct Misses {
	/// What this reader is owed that nothing brings back any more: it drains the groups it holds,
	/// then fails while its ranges still name any of these (see [`Self::unrecovered`]).
	unrecovered: Failed,
	/// What the last probe judged against. A probe that sees the same skips judging.
	at: Option<JudgedAt>,
	ledger_revision: u64,
	drops_revision: u64,
	/// The budget the last probe judged by, asked and clamped: the one asked for decides what
	/// lies below the cache's floor, which a clamp can leave equal.
	budget: Option<(Budget, Budget)>,
	grace: Option<Duration>,
	/// Whether the feed settles nothing more, and whether its end is known.
	ended: (bool, bool),
	/// The keys judged already, within what the reader reads up to the newest group.
	judged: RangeSet<u64>,
	/// Holes the live feed may still deliver, revisited on a ledger change or deadline.
	deferred: Deferred,
	/// Asked under the feed's start and refused, never asked again: given up once the feed
	/// gives up on them, unless they arrive first.
	refused: RangeSet<u64>,
	/// Runs of `refused` whose fill failed to serve them, rather than answered that its source
	/// has none. Read only where `refused` holds the run, which may leave it first.
	failed: Failed,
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
	/// The keys still owed by a fill: those of `joins` unanswered, `unasked`, and `lapsed`.
	wanted: RangeSet<u64>,
	/// The last scan of outstanding fills, retained only while some remain.
	expiry: Option<Box<Expiry>>,
	/// The part of `wanted` no fill was asked for yet: past the reader's allowance of asks
	/// (see [`Self::allowance`]).
	unasked: RangeSet<u64>,
	/// The rest of `wanted`, asked and unanswered. Each run is a gap the reader's record keeps
	/// until its fills answer. Answered and not taken yet does not count: that is a cached
	/// group, which the pool bounds.
	asked: RangeSet<u64>,
	/// The spans asked for at once with any of `asked` left, fewer where they adjoin: their
	/// count is what [`Self::allowance`] bounds. One reaches across the declared skips between
	/// the runs it owes, which cost no answer.
	asks: RangeSet<u64>,
	/// The part of `wanted` a fill answered and the cache lost before the reader took it,
	/// asked again only once nothing owed comes before it in the reader's order: a fill holds
	/// only that group for the reader, so any other asked now is lost again before the reader
	/// gets to it, and a reader that stops taking would ask for it without end.
	lapsed: RangeSet<u64>,
	/// The part of `wanted` and `filled` whose source gave up a copy a fill answered: asked
	/// again once, so the next one given up is final (see [`Self::lapse`]).
	cut: RangeSet<u64>,
	/// Answered by a fill and cached, not handed out yet.
	filled: BTreeSet<u64>,
	/// The part of `filled` the cache let go of with no room to hold it again: handed out as a
	/// copy that holds nothing, which boards a flight once read (see [`TrackState::lost_copy`]).
	unheld: RangeSet<u64>,
	/// The part of `filled` another fill cached while this reader still asked its own, which
	/// the reader holds: its own answer is acknowledged once it lands (see [`Self::pick_up`]),
	/// or that fill would wait on this reader to see it.
	early: RangeSet<u64>,
	/// The span of what `filled` took in since `take_added` last asked, which a ranked
	/// read has yet to judge.
	added: Option<ops::RangeInclusive<u64>>,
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
	/// The budget and groups the adopted verdicts in `stale` were last found to settle
	/// under, `None` while it holds none.
	adopted_under: Option<(Budget, Option<super::Servable>)>,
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
	/// The highest key above the newest group in a received stale run that this
	/// reader cannot trust, as of [`Self::unknown_at`]; see [`Self::unknown`].
	unknown: Option<u64>,
	/// The drops revision, budget, and groups judged against, [`Self::unknown`] was found under: while the
	/// terms hold, only the runs changed since are looked at.
	unknown_at: Option<(u64, Budget, Option<super::Servable>)>,
	/// The [`Forgotten`] revision this reader judged again up to.
	forgotten: u64,
	/// The groups the last probe's bound reached that a subscription still feeds, above the
	/// newest group: awaited from the feed rather than missed (see [`TrackState::awaited`]).
	/// Shared, so a probe reads it without copying its runs.
	awaited: Arc<RangeSet<u64>>,
	/// What [`Self::awaited`] was built from. A probe that sees the same keeps it.
	awaited_at: AwaitedAt,
	/// Whether the reader is a fetch, as of the last probe: only a fetch asks for the groups no
	/// subscription feeds, since a subscriber's own ranges feed it once the upstream catches up.
	fetch: bool,
	/// The `TrackState::fed_revision` a fetch last judged under: a group the feed stops covering
	/// is no longer one to wait for.
	fed_revision: u64,
	/// The runs the chases since the last [`Self::assert_agreement`] paid to look at.
	#[cfg(debug_assertions)]
	unchecked: usize,
}

/// Reuse the last fill scan until its track, terms, groups, or earliest deadline change.
struct Expiry {
	track: kio::Watch<TrackState>,
	asked: Budget,
	budget: Budget,
	servable: super::Servable,
	wall: Option<crate::clock::Instant>,
	idle: kio::Bridge<Option<Box<Idle>>>,
	fresh: Fresh,
}

/// The stretches the last scan found fresh, each judged from its start, by what can make one
/// stale: a recorded change to a key it holds or its verdict read, a group landing above one
/// nothing bounds, its successor's arrival plus its budget passing on the wall clock, or the
/// edge presenting past its media deadline. A scan judges only those again, and the keys newly
/// wanted, so a reader owed thousands of stretches pays for what moved, not for every one.
///
/// A stretch found stale gives up what it holds, so only fresh ones are kept. Each stretch is
/// judged from its start alone (see [`Misses::stretch`]), whatever judged the ones below it: a
/// verdict judges every key up to its successor alike, so it matches judging each key alone
/// however the keys are cut into stretches.
#[derive(Default)]
struct Fresh {
	/// The fresh stretches, by start.
	stretches: BTreeMap<u64, Stretch>,
	/// Fresh stretches by the wall-clock instant that convicts them.
	wall: BTreeSet<(crate::clock::Instant, u64)>,
	/// Fresh stretches by the media deadline, in floored micros, the edge convicts them at.
	media: BTreeSet<(u64, u64)>,
	/// Fresh stretches with nothing above them bounding what their verdict reads.
	open: BTreeSet<u64>,
	/// Keys wanted since the last scan.
	wanted: RangeSet<u64>,
	/// What the stretches were judged under, `None` until the first scan.
	seen: Option<Seen>,
	/// How many stretches the last scan judged.
	#[cfg(test)]
	judged: usize,
}

/// The parts of `runs` below the cache's floor for `drift`'s reader.
fn below_floor(state: &TrackState, drift: &Drift, runs: &RangeSet<u64>) -> Vec<ops::Range<u64>> {
	runs.iter()
		.take_while(|run| state.data.upstream.live_floor.is_some_and(|floor| run.start < floor))
		.flat_map(|run| drift.below_floor(state, run.clone()))
		.collect()
}

/// What [`Fresh`] last caught up with.
#[derive(Clone, Copy)]
struct Seen {
	/// The cache's floor: a new one judges everything again.
	floor: Option<u64>,
	/// The track's change count.
	changes: usize,
	/// The track's cached count, which a group landing above every other one moves.
	cached: u64,
	edge_key: Option<u64>,
}

/// One fresh stretch: what [`Misses::stretch`] judged from its start.
#[derive(Clone, Copy, Debug)]
struct Stretch {
	/// Where the next stretch starts, `None` past the last one wanted.
	next: Option<u64>,
	/// The highest key its verdict read, `None` when a group landing anywhere above can move it.
	read: Option<u64>,
	wall: Option<crate::clock::Instant>,
	media: Option<u64>,
	/// An own end can bypass a successor read by a lower stretch.
	own_end: bool,
}

impl Stretch {
	/// Whether a change to `key`, at or above this stretch's start, can move its verdict.
	fn moved_by(&self, key: u64) -> bool {
		self.next.is_none_or(|next| key < next) || self.read.is_none_or(|read| key <= read)
	}
}

impl Fresh {
	fn insert(&mut self, from: u64, stretch: Stretch) {
		if let Some(at) = stretch.wall {
			self.wall.insert((at, from));
		}
		if let Some(at) = stretch.media {
			self.media.insert((at, from));
		}
		if stretch.read.is_none() {
			self.open.insert(from);
		}
		self.stretches.insert(from, stretch);
	}

	/// Forget the stretches starting in `starts`, judged again.
	fn remove(&mut self, starts: ops::Range<u64>) {
		let removed: Vec<u64> = self.stretches.range(starts).map(|(&from, _)| from).collect();
		for from in removed {
			let stretch = self.stretches.remove(&from).expect("a fresh stretch");
			if let Some(at) = stretch.wall {
				self.wall.remove(&(at, from));
			}
			if let Some(at) = stretch.media {
				self.media.remove(&(at, from));
			}
			self.open.remove(&from);
		}
	}

	/// Where to judge again for a change to `dirty`: each stretch starting inside it, each
	/// below it holding its first key or whose verdict read it, or its first key itself where
	/// no stretch holds it. Successor searches are monotone except where
	/// a key has its own end and skips the search.
	fn moved(&self, dirty: &RangeSet<u64>, starts: &mut BTreeSet<u64>) {
		for run in dirty.iter() {
			starts.extend(self.stretches.range(run.clone()).map(|(&from, _)| from));
			let mut below = self.stretches.range(..run.start).rev().peekable();
			if !below
				.peek()
				.is_some_and(|(_, stretch)| stretch.next.is_none_or(|next| run.start < next))
			{
				starts.insert(run.start);
			}
			for (&from, stretch) in below {
				if stretch.moved_by(run.start) {
					starts.insert(from);
				} else if !stretch.own_end {
					break;
				}
			}
		}
	}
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

	/// The parts of `run` this verdict still settles a reader judging as `drift`,
	/// which only an adopted one can stop doing: the reader's own judgement stands on its own.
	fn settled(&self, run: ops::Range<u64>, drift: &Drift) -> Vec<ops::Range<u64>> {
		match self.adopted {
			None => vec![run],
			Some(cap) => drift.settled(run, &Hole::stale(self.budget).capped(cap)),
		}
	}
}

/// Groups fills failed to bring back, with the error the last one failed with: a read ends with
/// one error, however many groups it lacks.
#[derive(Clone, Default)]
pub(in super::super) struct Failed {
	groups: RangeSet<u64>,
	err: Option<Error>,
}

impl Failed {
	pub fn insert(&mut self, groups: ops::Range<u64>, err: &Error) {
		self.groups.insert(groups);
		self.err = Some(err.clone());
	}

	pub fn remove(&mut self, groups: ops::Range<u64>) {
		if !self.groups.is_empty() {
			self.groups.remove(groups);
		}
	}

	pub fn is_empty(&self) -> bool {
		self.groups.is_empty()
	}

	/// Keep only the parts of each run that `keep` returns of it.
	pub fn retain<I: Iterator<Item = ops::Range<u64>>>(&mut self, keep: impl Fn(ops::Range<u64>) -> I) {
		self.groups = std::mem::take(&mut self.groups).into_iter().flat_map(keep).collect();
	}

	pub fn extend(&mut self, other: Self) {
		self.groups.extend(other.groups);
		self.err = other.err.or(self.err.take());
	}

	/// `groups` cut where they failed, each piece with its error if it did.
	fn split(&self, groups: &ops::Range<u64>) -> Vec<(ops::Range<u64>, Option<Error>)> {
		let failed = (self.groups.overlapping(groups))
			.map(|run| (run.start.max(groups.start)..run.end.min(groups.end), self.err.clone()));
		failed.chain(self.groups.gaps(groups).map(|run| (run, None))).collect()
	}

	/// The error `runs` failed with, if any group in them did.
	pub fn within(&self, mut runs: impl Iterator<Item = ops::Range<u64>>) -> Option<&Error> {
		let err = self.err.as_ref().filter(|_| !self.groups.is_empty())?;
		runs.any(|run| self.groups.overlaps(&run)).then_some(err)
	}
}

/// What a reader knows of the groups no fill brings it, which decides whether missing them is a
/// gap or a failure (see [`Misses::settle_refusal`]).
#[derive(Clone, Copy)]
enum Owed<'a> {
	/// Nothing says they were produced: a publisher may number its groups sparsely.
	Unknown,
	/// They were: a fill answered them, or the feed delivered them, and they are gone since.
	Produced,
	/// The fill asked for them failed with this error, which says nothing of the source.
	Failed(&'a Error),
}

/// Groups a fill answered that were gone before the reader took them, and why.
#[derive(Default)]
struct Gone {
	lost: RangeSet<u64>,
	/// The part a debt evicted with no room to hold it again.
	unfit: RangeSet<u64>,
	/// The part whose source gave the copy up.
	cut: RangeSet<u64>,
}

impl Gone {
	fn extend(&mut self, other: Self) {
		self.lost.extend(other.lost);
		self.unfit.extend(other.unfit);
		self.cut.extend(other.cut);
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
/// stale run that does not settle it is no verdict for it (see `Drift::settled`), so it asks
/// the group again.
pub(super) fn unsettled(state: &TrackState, hole: ops::Range<u64>, drift: &Drift) -> RangeSet<u64> {
	let mut left = RangeSet::new();
	left.insert(hole.clone());
	// Only what overlaps the hole, so judging every run costs each one the same.
	for (run, gone) in state.data.drops.map.overlapping(&hole) {
		for part in drift.settled(run.start.max(hole.start)..run.end.min(hole.end), gone) {
			left.remove(part);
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

	/// The next outstanding or answered fill at or above `key`.
	pub fn next_from(&self, key: u64) -> Option<u64> {
		let wanted = self
			.wanted
			.overlapping(&(key..u64::MAX))
			.next()
			.map(|run| run.start.max(key));
		wanted.into_iter().chain(self.filled_from(key).next()).min()
	}

	/// The highest key still to come from a fill.
	fn highest(&self) -> Option<u64> {
		let wanted = self.wanted.iter().next_back().map(|run| run.end - 1);
		wanted.max(self.filled.last().copied())
	}

	/// Forget `lost`, which the reader no longer reads or has a verdict on: its fills no
	/// longer owe it those groups.
	pub(super) fn lose(&mut self, lost: &RangeSet<u64>) {
		for run in lost.iter() {
			let filled: Vec<u64> = self.filled.range(run.clone()).copied().collect();
			for key in filled {
				self.filled.remove(&key);
			}
			self.unwant(run.clone());
			self.unheld.remove(run.clone());
			self.cut.remove(run.clone());
		}
		self.release(lost);
	}

	/// Whether no fill can answer this reader and no gap is timed: nothing joined, nothing
	/// left to ask, nothing deferred. Its probe then has nothing to resolve.
	pub fn is_idle(&self) -> bool {
		// A lapsed run behind the front waits for the front to move, which only a read does.
		self.joins.is_empty()
			&& self.unasked.is_empty()
			&& self.front_lapsed().is_none()
			&& self.deferred.runs.is_empty()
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
	pub fn filled_in(&self, keys: std::ops::RangeInclusive<u64>) -> impl DoubleEndedIterator<Item = u64> + '_ {
		self.filled.range(keys).copied()
	}

	/// Whether a fill still owes this reader a group in `groups`.
	pub fn wants(&self, groups: &ops::Range<u64>) -> bool {
		!groups.is_empty() && self.wanted.overlaps(groups)
	}

	/// Whether this reader gave up all of `gap` for good.
	pub(super) fn gave_up(&self, gap: &ops::Range<u64>) -> bool {
		!self.stale.overlaps(gap) && self.given_up.get(&gap.start).is_some_and(|run| gap.end <= run.end)
	}

	/// The lowest key asked and not answered yet.
	pub fn lowest_wanted(&self) -> Option<u64> {
		self.wanted.iter().next().map(|run| run.start)
	}

	/// The parts of `groups` no probe judged yet: neither asked of a fill nor given up.
	pub fn unjudged<'a>(&'a self, groups: &'a ops::Range<u64>) -> impl Iterator<Item = ops::Range<u64>> + 'a {
		self.judged.gaps(groups)
	}

	/// The keys a fill refused that the live feed may still deliver, so are not given up yet.
	pub fn refused(&self) -> &RangeSet<u64> {
		&self.refused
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
	/// owed again, since a key it is owed is never lost to the cache (see [`Self::lapse`]); one
	/// aborted since is given up.
	pub fn next_filled(
		&mut self,
		state: &TrackState,
		order: Order,
		given_up: &mut GivenUp,
	) -> Option<crate::group::Handle> {
		loop {
			let key = match order {
				Order::Ascending => self.filled.first(),
				Order::Descending => self.filled.last(),
			}
			.copied()?;
			if let Some(group) = self.answer(state, key) {
				return Some(group);
			}
			self.filled.remove(&key);
			self.unheld.remove(key..key + 1);
			let mut gone = RangeSet::new();
			gone.insert(key..key + 1);
			let gone = self.gone_from_fills(gone);
			self.release(&gone.lost);
			match state.data.lookup.contains_key(&key) {
				true => self.give_up(key..key + 1, given_up),
				false => self.lapse(state, gone, given_up),
			}
		}
	}

	/// The copy to hand out for `key`, which a fill answered: the cached one, or one that boards a
	/// flight once read if the cache can't hold it for this reader. `None` once it was evicted or
	/// aborted since, which [`Self::next_filled`] prunes.
	pub fn answer(&self, state: &TrackState, key: u64) -> Option<crate::group::Handle> {
		match state.data.lookup.get(&key).filter(|slot| slot.serves_end()) {
			Some(slot) => Some(slot.serving().clone()),
			None if self.unheld.contains(&key) => state.lost_copy(key),
			None => None,
		}
	}

	/// Whether [`Self::answer`] has a copy to hand out for `key`.
	pub fn answers(&self, state: &TrackState, key: u64) -> bool {
		(state.data.lookup.get(&key)).is_some_and(|slot| slot.serves_end())
			|| (self.unheld.contains(&key) && state.flies_lost())
	}

	/// Whether `key` is owed this reader with nothing cached to serve it.
	pub fn is_unheld(&self, state: &TrackState, key: u64) -> bool {
		self.unheld.contains(&key) && !(state.data.lookup.get(&key)).is_some_and(|slot| slot.serves_end())
	}

	/// The groups in `keys` the cache let go of that this reader is still owed, lowest first.
	pub fn unheld_in<'a>(&'a self, state: &'a TrackState, keys: &'a ops::Range<u64>) -> impl Iterator<Item = u64> + 'a {
		(self.unheld.overlapping(keys))
			.flat_map(|run| run.start.max(keys.start)..run.end.min(keys.end))
			.filter(|key| self.is_unheld(state, *key) && state.flies_lost())
	}

	/// Let go of every group a fill answered, for a reader that never reads them: the cache
	/// holds them, and their fills may serve the rest.
	pub fn let_go_filled(&mut self) {
		let filled: RangeSet<u64> = std::mem::take(&mut self.filled)
			.into_iter()
			.map(|key| key..key + 1)
			.collect();
		for run in filled.iter() {
			self.cut.remove(run.clone());
		}
		self.unheld.clear();
		self.release(&filled);
		self.pick_up();
	}

	/// Offer `key`, a fill's answer still cached, again: a widened budget owes it once more, or
	/// a read handed it back unread.
	pub fn refill(&mut self, key: u64) {
		self.fill(key..=key);
	}

	/// Take `keys`, held in the cache, as answered, whichever fill cached them: this reader's
	/// own no longer owes them, though it holds them until they are taken.
	fn fill(&mut self, keys: ops::RangeInclusive<u64>) {
		let run = *keys.start()..keys.end().saturating_add(1);
		if self.wanted.overlaps(&run) {
			for asked in self.asked.overlapping(&run) {
				self.early.insert(asked.start.max(run.start)..asked.end.min(run.end));
			}
			self.unwant(run.clone());
		}
		self.refused.remove(run.clone());
		self.unheld.remove(run.clone());
		self.unrecovered.remove(run);
		self.filled.extend(keys.clone());
		self.added = Some(match self.added.take() {
			Some(added) => (*added.start()).min(*keys.start())..=(*added.end()).max(*keys.end()),
			None => keys,
		});
	}

	/// The span of the keys answered since the last call, if any were.
	pub fn take_added(&mut self) -> Option<ops::RangeInclusive<u64>> {
		self.added.take()
	}

	/// Take `key` as handed out, if a fill answered it.
	pub fn take_filled(&mut self, key: u64) {
		if self.filled.remove(&key) {
			let mut lost = RangeSet::new();
			lost.insert(key..key + 1);
			self.release(&lost);
			self.cut.remove(key..key + 1);
			self.unheld.remove(key..key + 1);
		}
	}

	/// Hold `joins` until each fill answers and the reader takes what it filled.
	fn hold(&mut self, joins: Vec<Join>) {
		for join in joins {
			debug_assert!(
				!join.held().iter().any(|held| self.holders.overlaps(held)),
				"a reader asks only for what no join holds"
			);
			let id = self.next_join;
			self.next_join += 1;
			for held in join.held().iter() {
				self.holders.insert(held.clone(), id);
			}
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
			self.early.remove(run.clone());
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
				self.cut.remove(0..from);
				self.unheld.remove(0..from);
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
		self.expiry = None;
		for owed in [
			&mut self.unasked,
			&mut self.asked,
			&mut self.lapsed,
			&mut self.cut,
			&mut self.unheld,
		] {
			*owed = owed.iter().flat_map(|run| clip(run.clone(), from, admitted)).collect();
		}
		self.asks = (self.asks.iter().filter(|ask| self.asked.overlaps(ask)).cloned()).collect();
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
	/// runs to ask again: delivered by the feed and evicted before this reader took them in,
	/// while the pool has room to hold them (see [`Self::holdable`]). What a fill accepted and
	/// the cache evicted before this reader took it in lapses (see [`Self::lapse`]).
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
		let mut gone = Gone::default();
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
			let early: RangeSet<u64> = join
				.held()
				.iter()
				.flat_map(|held| {
					self.early
						.overlapping(held)
						.map(move |run| run.start.max(held.start)..run.end.min(held.end))
				})
				.collect();
			if !early.is_empty() {
				let answered = join.outcome().poll(parked, |outcome| {
					let answered = outcome.within(&early);
					match answered.is_empty() {
						true => Poll::Pending,
						false => Poll::Ready(answered),
					}
				});
				let answered: RangeSet<u64> = match answered {
					Poll::Ready(Ok(answers)) => answers.into_iter().map(|(groups, _)| groups).collect(),
					Poll::Ready(Err(_)) => early,
					Poll::Pending => RangeSet::new(),
				};
				if !answered.is_empty() {
					for run in answered.iter() {
						self.early.remove(run.clone());
					}
					self.picked.entry(id).or_default().extend(answered);
					// Looked at again, which parks on the rest.
					continue;
				}
			}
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
							for &key in state.data.lookup.range(groups.clone()).map(|(key, _)| key) {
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
							retry.extend(self.settle(&state, run, Owed::Unknown, given_up));
						}
						for (&key, slot) in state.data.lookup.range(groups) {
							if slot.serves_end() {
								self.fill(key..=key);
								taken.remove(key..key + 1);
							}
						}
						gone.extend(self.gone_from_fills(evicted));
						// Seen cached, though judging may not run again before it is evicted.
						if let Some(inbox) = &self.inbox {
							inbox.saw(state.data.cached);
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
					Err((err, hole)) => {
						// One naming no hole failed for now, unless its error repeats on every ask.
						let owed = match hole.is_none() && err.retryable() {
							true => Owed::Failed(&err),
							false => Owed::Unknown,
						};
						for run in self.settle(&state, groups, owed, given_up).iter() {
							self.settle_refusal(&state, run.clone(), owed, given_up);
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
		if !gone.lost.is_empty() {
			self.lapse(&state.read(), gone, given_up);
		}
		match retry.is_empty() {
			true => retry,
			false => {
				let state = state.read();
				// The feed dropped the rest for itself, which says nothing of whether it exists.
				let landed = (state.data.eviction.lost)
					.landed(&retry)
					.map(|key| key..key + 1)
					.collect();
				self.holdable(&state, retry, RangeSet::new(), &landed, given_up)
			}
		}
	}

	/// `lost`, with why the fills this reader joined say each key went: read from the joins still
	/// holding them, so before they let go.
	fn gone_from_fills(&self, lost: RangeSet<u64>) -> Gone {
		let mut gone = Gone::default();
		for run in lost.iter() {
			for (held, id) in self.holders.overlapping(run) {
				let piece = held.start.max(run.start)..held.end.min(run.end);
				let join = self.joins.get(id).expect("a holder names a join");
				let outcome = join.outcome().read();
				gone.unfit.extend(outcome.unfit(&piece).iter().cloned());
				gone.cut.extend(outcome.cut(&piece).iter().cloned());
			}
		}
		gone.lost = lost;
		gone
	}

	/// What of `lost`, evicted before this reader took it, to ask again: what a fill could
	/// hold this time, so it reaches the reader. The rest is not: writing it puts the
	/// pool past its capacity, and the debt that write runs up evicts it again, forever. That
	/// is `unfit`, what its fills held when a debt evicted it with no room to hold it again
	/// (see [`Gone::unfit`]), and what [`TrackState::unholdable`] says of the rest.
	///
	/// What `landed` of it, so exists, is handed out all the same, as a copy whose reader boards
	/// a flight, where the track's handlers serve one (see [`TrackState::lost_copy`]): each
	/// flight goes to the reader taking it, so none is asked again without end. Anything else is
	/// given up.
	fn holdable(
		&mut self,
		state: &TrackState,
		mut lost: RangeSet<u64>,
		mut unholdable: RangeSet<u64>,
		landed: &RangeSet<u64>,
		given_up: &mut GivenUp,
	) -> RangeSet<u64> {
		for run in lost.iter() {
			unholdable.extend(state.unholdable(run.clone()));
		}
		let flies = state.flies_lost();
		for run in unholdable.iter() {
			lost.remove(run.clone());
			let mut left = RangeSet::from_iter([run.clone()]);
			if flies {
				for exists in landed.overlapping(run) {
					let exists = exists.start.max(run.start)..exists.end.min(run.end);
					self.fill(exists.start..=exists.end - 1);
					self.unheld.insert(exists.clone());
					left.remove(exists);
				}
			}
			for run in left.iter() {
				self.settle_refusal(state, run.clone(), Owed::Produced, given_up);
			}
		}
		lost
	}

	/// Owe `lost` again, answered by a fill and evicted before this reader took it, as far as
	/// [`Self::holdable`] allows: it is asked again once nothing owed comes before it in the
	/// reader's order (see [`Self::front_lapsed`]), when a fill holds it until the reader takes
	/// it. Asked now, behind other owed groups, nothing holds it, so a reader that stops taking
	/// would have the source serve it again every time the cache lets it go.
	///
	/// What its source gave up rather than the cache is asked again once: the source may give it
	/// up every time, so a copy given up again is the last this reader asks for.
	fn lapse(&mut self, state: &TrackState, gone: Gone, given_up: &mut GivenUp) {
		let Gone {
			mut lost,
			mut unfit,
			cut,
		} = gone;
		let again: RangeSet<u64> = (cut.iter())
			.flat_map(|run| (self.cut.overlapping(run)).map(|again| again.start.max(run.start)..again.end.min(run.end)))
			.collect();
		for run in again.iter() {
			lost.remove(run.clone());
			unfit.remove(run.clone());
			self.settle_refusal(state, run.clone(), Owed::Produced, given_up);
		}
		// Every key a fill answered landed first.
		let mut landed = lost.clone();
		landed.extend(unfit.iter().cloned());
		for run in unfit.iter() {
			lost.remove(run.clone());
		}
		for run in self.holdable(state, lost, unfit, &landed, given_up).iter() {
			self.want(run.clone());
			self.lapsed.insert(run.clone());
			for cut in cut.overlapping(run) {
				self.cut.insert(cut.start.max(run.start)..cut.end.min(run.end));
			}
		}
	}

	/// Owe `run` from a fill. The expiry scan never judged it, and nothing it parked on moves
	/// for it, so the next one judges it; shrinking what is owed leaves every verdict standing.
	fn want(&mut self, run: ops::Range<u64>) {
		if let Some(expiry) = &mut self.expiry {
			expiry.fresh.wanted.insert(run.clone());
			expiry.track.reset();
		}
		// Its next answer decides afresh.
		self.unrecovered.remove(run.clone());
		self.wanted.insert(run);
	}

	/// The run of `lapsed` nearest the reader's front, up to the first group it still owes or
	/// holds filled beyond it in its order: `None` while one comes first.
	fn front_lapsed(&self) -> Option<ops::Range<u64>> {
		match self.asking.map_or(Order::Ascending, |asking| asking.order) {
			Order::Ascending => {
				let run = self.lapsed.iter().next()?;
				let first = [
					self.asked.iter().next().map(|run| run.start),
					self.unasked.iter().next().map(|run| run.start),
					self.filled.first().copied(),
				]
				.into_iter()
				.flatten()
				.min();
				let end = first.map_or(run.end, |first| run.end.min(first));
				(run.start < end).then_some(run.start..end)
			}
			Order::Descending => {
				let run = self.lapsed.iter().next_back()?;
				let past = [
					self.asked.iter().next_back().map(|run| run.end),
					self.unasked.iter().next_back().map(|run| run.end),
					self.filled.last().map(|key| key + 1),
				]
				.into_iter()
				.flatten()
				.max();
				let start = past.map_or(run.start, |past| run.start.max(past));
				(start < run.end).then_some(start..run.end)
			}
		}
	}

	/// Tell each fill this reader joined that a read picked up what it answered, so its
	/// handler may serve the next group. Only a read: a drop poll takes in answers too, from
	/// a publisher that may be unable to send the groups, which must not pace the fill.
	pub fn pick_up(&mut self) {
		for (id, groups) in std::mem::take(&mut self.picked) {
			self.joins[&id].saw(&groups);
		}
	}

	/// The highest key above the newest group in a received stale run that `drift`
	/// does not settle. While the terms hold and the run it found still stands, only the runs
	/// changed since are looked at, so a drop costs each reader the runs it touches.
	fn unknown(&mut self, state: &TrackState, drift: &Drift) -> Option<u64> {
		let above = |run: &ops::Range<u64>| state.data.newest_produced.is_none_or(|newest| run.end - 1 > newest);
		if state
			.data
			.drops
			.map
			.last_range_value()
			.is_none_or(|(run, _)| !above(run))
		{
			self.unknown = None;
			return None;
		}
		let unsettled = |run: &ops::Range<u64>, hole| {
			let mut left = RangeSet::from_iter([run.clone()]);
			for part in drift.settled(run.clone(), hole) {
				left.remove(part);
			}
			left.last().filter(|part| above(part)).map(|part| part.end - 1)
		};
		let revision = state.data.drops.changes.revision();
		if self.unknown.is_none()
			&& self.unknown_at.as_ref().is_some_and(|(seen, budget, judged)| {
				*seen == revision && *budget == drift.budget && *judged == drift.judged
			}) {
			return None;
		}
		let since = self
			.unknown_at
			.as_ref()
			.filter(|(_, budget, judged)| *budget == drift.budget && *judged == drift.judged)
			.map(|(seen, ..)| *seen)
			// The newest group only rises, so the run found stays the highest unless it fell
			// below it or changed.
			.filter(|_| {
				self.unknown.is_none_or(|top| {
					state
						.data
						.drops
						.map
						.get_key_value(&top)
						.is_some_and(|(run, hole)| unsettled(run, hole) == Some(top))
				})
			});
		self.unknown = match since {
			Some(seen) => {
				let mut unknown = self.unknown;
				for changed in state.data.drops.changes.since(seen) {
					for (run, hole) in state.data.drops.map.overlapping(&changed) {
						unknown = unknown.max(unsettled(run, hole));
					}
				}
				unknown
			}
			None => state
				.data
				.drops
				.map
				.iter()
				.rev()
				.take_while(|(run, _)| above(run))
				.find_map(|(run, hole)| unsettled(run, hole)),
		};
		self.unknown_at = Some((revision, drift.budget.clone(), drift.judged));
		self.unknown
	}

	/// Judge the holes in `target` the last probe has not, returning the runs to ask a
	/// fill for. Gives up a run already stale under this reader's budget. `named` is the
	/// lowest group the reader's ranges name, which may reach below the feed's start,
	/// `bound` a window whose ranges all end, and `taken` what the reader handed out and
	/// `written_off` what it passed as stale, which an eviction never makes a miss again: a
	/// group too old for the reader is as old once a fill brings it back, so asking for it
	/// would loop for as long as the pool stays full.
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
		written_off: &RangeSet<u64>,
		drift: &Drift,
		given_up: &mut GivenUp,
		waiter: &kio::Waiter,
	) -> RangeSet<u64> {
		let mut asks = RangeSet::new();
		// A bounded window's holes no feed delivers in the history the copy reached are misses
		// up to its bound, since nothing will produce a group to judge them below; those a
		// subscription still feeds are awaited, kept out of every span this judges.
		self.fetch = bound.is_some_and(|bound| bound.fetch);
		let window_ends = bound.is_some();
		let ends = bound.map(|bound| bound.end);
		let (bound, awaited_at) = state.bounded_misses(bound);
		// The feed's start is unknown until the serving session resolves it, and readers
		// take nothing from a cache that does not reflect the feed. A fetch still judges the
		// groups no subscription feeds, which no start the feed resolves to delivers, so an
		// upstream range waiting past the live edge holds back none of them. A group the
		// subscription already dropped can also be filled.
		let lost = &state.data.eviction.lost;
		let any = (!window_ends && !lost.dropped.is_empty()).then(|| RangeSet::from_iter(std::iter::once(0..u64::MAX)));
		let unresolved = match (&state.data.upstream.start, &state.data.upstream.fed) {
			(super::FeedStart::Pending(_), super::Fed::Groups(fed)) if self.fetch => Some(fed),
			(super::FeedStart::Pending(_), _) if lost.dropped.is_empty() && !window_ends => return asks,
			(super::FeedStart::Pending(_), _) if !window_ends => any.as_ref(),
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
		// owed it asks for history even if no group has arrived on the copy yet, and once a
		// full pool or the grace forgot the drop itself.
		let dropped = lost.reached.and_then(|end| end.checked_sub(1));
		// A bounded feed can settle without delivering the largest group it reported.
		// Until then the group may still arrive live.
		let mut newest = state.data.newest_produced;
		if state.is_complete() {
			newest = newest.max(state.cache.largest().map(|position| position.group));
		}
		// A group its own publisher gave up or stores above its newest bounds the history owed, as
		// a produced one would.
		let abandoned = state.history_end(state.next_key()).map(|end| end - 1);
		// The feed never lands a group below the start its publisher declared, so a read that ends
		// asks for those without waiting for one above them, which a quiet track may never send.
		let below =
			(ends.zip(state.fills_below(named, &drift.asked))).and_then(|(end, start)| end.min(start).checked_sub(1));
		let Some(newest) = newest.max(bound).max(unknown).max(dropped).max(abandoned).max(below) else {
			return asks;
		};
		// Recorded only once this probe judges, so a feed change seen while it cannot still
		// forces the next probe to judge whole.
		let refed = self.fetch && self.fed_revision != state.data.upstream.fed_revision;
		self.fed_revision = state.data.upstream.fed_revision;
		// Built again only once something it reads moved: walking the runs in its span costs
		// every one of them.
		let mut reawait = refed;
		if self.awaited_at != awaited_at {
			let awaited = state.awaited(&awaited_at.span);
			self.awaited_at = awaited_at;
			if *self.awaited != awaited {
				self.awaited = Arc::new(awaited);
				reawait = true;
			}
		}
		debug_assert_eq!(
			*self.awaited,
			state.awaited(&self.awaited_at.span),
			"what is awaited changed under the same revisions"
		);
		let awaited = self.awaited.clone();
		let awaited_empty = awaited.is_empty();
		let has_unresolved = unresolved.is_some();
		let mut target = move |span: RangeInclusive<u64>| {
			let fed = *span.start()..span.end().saturating_add(1);
			let mut set = target(span);
			for run in awaited.overlapping(&fed) {
				set.remove(run.start..=run.end - 1);
			}
			for run in unresolved
				.into_iter()
				.flat_map(|unresolved| unresolved.overlapping(&fed))
			{
				let run = run.start.max(fed.start)..run.end.min(fed.end);
				for covered in state.feed_dropped(&run).gaps(&run) {
					// An eviction is retryable too. The pending feed may never report the
					// group again, so keep it in the ask even though it was not dropped by
					// that feed.
					let evicted: Vec<u64> = lost
						.keys
						.range(covered.clone())
						.map(|(key, _)| *key)
						.filter(|key| set.contains(key))
						.collect();
					set.remove(covered.start..=covered.end - 1);
					for key in evicted {
						set.insert(key..=key);
					}
				}
			}
			set
		};
		let at = (
			id.0,
			id.1,
			id.2,
			Some(newest),
			state.data.upstream.live_floor,
			// Whole, not just its key: a start resolving from a budget turns the history
			// below it from unasked into fillable.
			state.data.upstream.start,
			state.data.drops.revision,
		);
		// A declared end opens the history below the feed's start before the feed settles.
		let ended = (state.immediate_misses(), state.final_key().is_some());
		let ledger = state.data.production.arrivals.changes();
		let drops = &state.data.drops.changes;
		// Every reader probes on every poll, mostly with nothing changed since the last, so
		// that answer costs neither the subscriptions' lock nor a clock read.
		let unchanged = !reawait
			&& self.at == Some(at)
			&& self.judged_by(drift)
			&& self.ended == ended
			&& self.ledger_revision == ledger.revision()
			&& self.drops_revision == drops.revision()
			&& self.evictions == state.data.eviction.evictions;
		// The grace only times deferred gaps, so with none a new one has nothing to move.
		// It is judged once something else changes.
		if unchanged && self.deferred.runs.is_empty() {
			return asks;
		}
		let grace = state.arrival_grace();
		// A gap the feed stopped covering may lie above every arrival, where the arrival walk never
		// reaches, so a change in what is awaited is judged whole.
		if !reawait
			&& self.judge_arrivals(
				state,
				id,
				at,
				view,
				named,
				awaited_empty,
				has_unresolved,
				&mut target,
				taken,
				drift,
				grace,
				ended,
			) {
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
			|| !self.judged_by(drift)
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
			// A pending feed narrows new candidates to dropped and evicted groups, but must
			// not forget verdicts for the groups it still covers.
			let clip_span = has_unresolved.then(|| {
				let mut full = RangeSet::new();
				if low <= top {
					full.insert(low..top.saturating_add(1));
				}
				full
			});
			let clip_span = clip_span.as_ref().unwrap_or(&span);
			let clip = |set: &RangeSet<u64>| -> RangeSet<u64> {
				set.iter()
					.flat_map(|run| {
						clip_span
							.overlapping(run)
							.map(move |s| s.start.max(run.start)..s.end.min(run.end))
					})
					.collect()
			};
			self.judged = clip(&self.judged);
			self.refused = clip(&self.refused);
			self.failed.groups = clip(&self.failed.groups);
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
			// A deferred gap outside the pending filter must become unjudged again. It
			// remains eligible when the feed's start resolves, rather than being lost when
			// the deferred queue is rebuilt below.
			for (&start, &(end, _)) in &self.deferred.runs {
				for outside in span.gaps(&(start..end)) {
					self.judged.remove(outside);
				}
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
				for (dropped, hole) in state.data.drops.map.overlapping(run) {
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
					&mut self.failed.groups,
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
						&mut self.failed.groups,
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
		let (forgotten, revision) = state.data.drops.forgotten.since(self.forgotten);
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
		// Only a run deferred, refused or wanted reacts to a change, so a reader holding none,
		// such as a fresh one, skips the history it would otherwise walk.
		let from = match self.deferred.runs.is_empty() && self.refused.is_empty() {
			true => ledger.revision(),
			false => self.ledger_revision,
		};
		for changed in ledger.since(from) {
			for run in self.deferred.overlapping(changed.clone()) {
				candidates.insert(run);
			}
			let arrived: Vec<_> = self
				.refused
				.overlapping(&changed)
				.flat_map(|run| {
					state
						.data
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
		let from = match self.deferred.runs.is_empty() && self.wanted.is_empty() {
			true => drops.revision(),
			false => self.drops_revision,
		};
		let mut landed = Vec::new();
		for changed in drops.since(from) {
			for run in self.deferred.overlapping(changed.clone()) {
				candidates.insert(run);
			}
			// A drop or skip landing on the track settles in-flight fills for the keys it
			// covers under this reader's budget, so the reader withdraws them at once.
			for run in self.wanted.overlapping(&changed) {
				landed.push(run.start.max(changed.start)..run.end.min(changed.end));
			}
		}
		// A window that moved may settle a drop that landed before it, though neither changed.
		if !state.data.drops.map.is_empty() && self.at.is_some_and(|previous| previous.1 != at.1) {
			landed = self.wanted.iter().cloned().collect();
		}
		for run in landed {
			self.adopt_drops(state, run, drift, given_up);
		}
		// What it judged cached and the track evicted since, before this reader took it, is a
		// miss now.
		let inbox = self.inbox.get_or_insert_with(|| {
			let inbox = Inbox::default();
			state
				.data
				.eviction
				.inboxes
				.lock()
				.unwrap_or_else(PoisonError::into_inner)
				.register(inbox.clone());
			inbox
		});
		let evicted = inbox.judge(state.data.cached, inbox_floor(low, taken), top);
		self.evictions = state.data.eviction.evictions;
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
		// Still asked, its fill settles it; given up or written off already, it was named. Only what overlaps
		// it, so a reader still asking thousands of fills pays nothing here.
		let settled: Vec<ops::Range<u64>> = refills
			.iter()
			.flat_map(|run| {
				let wanted = self.wanted.overlapping(run);
				wanted
					.chain(self.given_up.overlapping(run))
					.chain(written_off.overlapping(run))
					.map(move |settled| settled.start.max(run.start)..settled.end.min(run.end))
			})
			.collect();
		for run in settled {
			refills.remove(run);
		}
		// A fill's answer evicted before it was taken is no longer held for this reader, which
		// asks for it again only while a hold fits, as every path finding the eviction does
		// (see `Self::lapse`); a group the live feed delivered keeps its ask.
		let mut answered = RangeSet::new();
		for run in refills.iter() {
			let filled: Vec<u64> = self.filled.range(run.clone()).copied().collect();
			for key in filled {
				self.filled.remove(&key);
				self.unheld.remove(key..key + 1);
				answered.insert(key..key + 1);
			}
		}
		let answered = self.gone_from_fills(answered);
		self.release(&answered.lost);
		for run in answered.lost.iter() {
			refills.remove(run.clone());
		}
		candidates.extend(refills);
		self.lapse(state, answered, given_up);
		self.ledger_revision = ledger.revision();
		self.drops_revision = drops.revision();
		self.budget = Some((drift.asked.clone(), drift.budget.clone()));
		self.grace = Some(grace);
		self.ended = ended;
		self.at = Some(at);
		self.view = view.cloned();
		for run in candidates.iter() {
			self.deferred.remove(run.clone());
		}
		let start = state.data.upstream.start.key().unwrap_or(0);
		for run in state.unasked(0..start, named, &drift.asked).iter() {
			candidates.remove(run.clone());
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
			// What it gave up stays given up, since it may have been reported already.
			for held in backfill(state, run.clone()).iter().filter(|held| !held.is_empty()) {
				let open: Vec<_> = self.given_up.gaps(held).collect();
				for held in open {
					self.fill(held.start..=held.end - 1);
				}
			}
			for hole in holes(state, run.clone()).into_iter().flat_map(|hole| taken.gaps(hole)) {
				self.adopt_drops(state, hole.clone(), drift, given_up);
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
							for (run, err) in self.failed.split(&gone) {
								let owed = err.as_ref().map_or(Owed::Unknown, Owed::Failed);
								self.settle_refusal(state, run, owed, given_up);
							}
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
		if !self.deferred.runs.is_empty()
			&& !state.data.upstream.anchors.received()
			&& !state.data.fills.read().has_handlers()
		{
			let _ = state.data.fills.poll(waiter, |fills| match fills.has_handlers() {
				true => std::task::Poll::Ready(()),
				false => std::task::Poll::Pending,
			});
		}

		// An old cache's floor is a boundary inside a missing run, not a drift verdict
		// for that whole run. Discard only its prefix before asking for the fresh suffix.
		let old = below_floor(state, drift, &asks);
		for run in old {
			asks.remove(run.clone());
			self.give_up(run, given_up);
		}
		// A stretch under one budget with no group the cache let go of inside it shares one
		// successor, so its newest key judges it. One that lands late restarts the clock of the
		// keys below it, so each piece cut at such a group is judged by its own newest key.
		// Judged lowest first, so one walk finds each group above the pieces once.
		let mut above = Walk::new(state, &drift.edge.servable);
		let stale: Vec<(ops::Range<u64>, Duration)> = (asks.iter())
			.flat_map(|run| drift.budget.runs(run.clone()))
			.flat_map(|(run, budget)| {
				state
					.split_at_departed(run, &drift.edge.servable)
					.map(move |piece| (piece, budget))
			})
			.filter(|(piece, budget)| {
				above.key = piece.end - 1;
				state.drifted_by(piece.end - 1, &drift.edge, *budget, true, &mut above)
			})
			.collect();
		for (run, budget) in stale {
			for old in self.expires(state, &run).iter() {
				asks.remove(old.clone());
				self.give_up_stale(old.clone(), budget, drift, given_up);
			}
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
		named: Option<u64>,
		awaited_empty: bool,
		has_unresolved: bool,
		target: &mut impl FnMut(RangeInclusive<u64>) -> RangeInclusiveSet<u64>,
		taken: &Delivered,
		drift: &Drift,
		grace: Duration,
		ended: (bool, bool),
	) -> bool {
		let Some(previous) = self.at else {
			return false;
		};
		let (Some(judged_to), Some(newest)) = (previous.3, at.3) else {
			return false;
		};
		let only_arrivals = previous.0 <= at.0
			&& judged_to <= newest
			&& (previous.1, previous.2, previous.4, previous.5) == (at.1, at.2, at.4, at.5);
		if !only_arrivals
			|| !self.wanted.is_empty()
			|| !self.deferred.runs.is_empty()
			|| !self.refused.is_empty()
			|| !self.judged_by(drift)
			|| self.grace != Some(grace)
			|| self.ended != ended
			|| self.evictions != state.data.eviction.evictions
			|| self.forgotten != state.data.drops.forgotten.revision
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
		if !state.unasked(first..u64::MAX, named, &drift.asked).is_empty() {
			return false;
		}
		let drops_rev = state.data.drops.changes.revision();
		let drops_changed = previous.6 != at.6 || self.drops_revision != drops_rev;
		if drops_changed
			&& state
				.data
				.drops
				.changes
				.since(self.drops_revision)
				.any(|run| run.start < first)
		{
			return false;
		}

		// Verify every fresh key is either a walked live group or a final skip/drop in `drops.gone`.
		let mut first_gone: Option<ops::Range<u64>> = None;
		let mut more_gone: Vec<ops::Range<u64>> = Vec::new();
		let mut push_gone = |seg: ops::Range<u64>| {
			if first_gone.is_none() {
				first_gone = Some(seg);
			} else {
				more_gone.push(seg);
			}
		};
		let mut check_run = |run: ops::Range<u64>| -> bool {
			let mut next = state.span_end(run.start).max(run.start);
			if next >= run.end {
				return true;
			}
			for (&key, slot) in state.data.lookup.range(next..run.end) {
				if next < key {
					while next < key {
						let Some(gone) = state.data.drops.gone.get(&next) else {
							return false;
						};
						let stop = gone.end.min(key);
						push_gone(next..stop);
						next = stop;
					}
				}
				if !slot.is_walked() || !slot.serves_end() {
					return false;
				}
				next = slot.end().map_or(key + 1, |end| end.max(key + 1));
				if next >= run.end {
					return true;
				}
			}
			while next < run.end {
				let Some(gone) = state.data.drops.gone.get(&next) else {
					return false;
				};
				let stop = gone.end.min(run.end);
				push_gone(next..stop);
				next = stop;
			}
			true
		};

		// Common case: `first..=top` is a single covered span not yet judged, so skip allocating sets.
		// Without a view, `target` alone says what is owed, so the span is judged through it.
		let single = first <= top
			&& top < u64::MAX
			&& awaited_empty
			&& !has_unresolved
			&& id.2.is_none_or(|cap| top < cap)
			&& view.is_some_and(|cover| {
				cover
					.first(first, top)
					.is_some_and(|run| *run.start() <= first && *run.end() >= top)
			}) && self.judged.overlapping(&(first..top + 1)).next().is_none();

		let mut fresh = RangeSet::new();
		if single {
			if !check_run(first..top + 1) {
				return false;
			}
		} else if first <= top {
			for run in target(first..=top).iter() {
				for gap in self.judged.gaps(&(*run.start()..*run.end() + 1)) {
					fresh.insert(gap);
				}
			}
			if !fresh.iter().all(|run| check_run(run.clone())) {
				return false;
			}
		}

		if low > 0 {
			for set in [
				&mut self.judged,
				&mut self.refused,
				&mut self.failed.groups,
				&mut self.given_up,
				&mut self.skipped,
			] {
				set.remove(0..low);
			}
			self.stale.remove(0..low);
		}
		let evicted = inbox.judge(state.data.cached, inbox_floor(low, taken), top);
		debug_assert!(evicted.is_empty(), "an eviction landed without counting");
		for seg in first_gone.into_iter().chain(more_gone) {
			for gap in taken.gaps(seg) {
				self.hold_verdict(gap, None);
			}
		}
		if single {
			self.judged.insert(first..top + 1);
		} else {
			for run in fresh.iter() {
				self.judged.insert(run.clone());
			}
		}
		self.drops_revision = drops_rev;
		self.at = Some(at);
		true
	}

	/// Give up what a fill still owes this reader once it is stale under the reader's budget,
	/// as the reader skips a stale cached group. Park the caller on the shared scan's next wake.
	/// A fill answers on its handler's time, so an ordered reader would otherwise wait out
	/// a stalled one for good.
	///
	/// Each stretch of a wanted run between the groups the live feed cached inside it is
	/// judged whole, from its start (see [`Self::stretch`]), and judged again only once
	/// something its verdict rests on moves (see [`Fresh`]): a hand-out costs the stretches
	/// it touched, however many more a fill still owes.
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
				asked: drift.asked.clone(),
				budget: drift.budget.clone(),
				servable: drift.edge.servable,
				wall: None,
				idle: kio::Bridge::default(),
				fresh: Fresh::default(),
			})
		});
		// Both budgets: the one asked for sets the floor, which a clamp can leave equal.
		if expiry.asked != drift.asked || expiry.budget != drift.budget || expiry.servable != drift.edge.servable {
			expiry.asked = drift.asked.clone();
			expiry.budget = drift.budget.clone();
			expiry.servable = drift.edge.servable;
			expiry.fresh = Fresh::default();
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
			// without waking it for unrelated writes. Recorded changes, edges and clocks notify
			// the nested waiter.
			let _ = expiry.track.poll(&kio::Waiter::noop(), |state| {
				let mut idle = Idle::start(slot, &task);
				idle.with_waiter(|parked| {
					let (stale, arrived) = self.expired(state, drift, parked, &mut expiry.fresh);
					expiry.wall = expiry.fresh.wall.first().map(|(at, _)| *at);
					if let Some(at) = expiry.wall {
						state.cache.watch_wall(at, parked);
					}
					self.settle_expired(state, drift, given_up, stale, arrived);
				});
				idle.finish(slot, (), true);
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
		for run in stale.iter() {
			for run in drift.below_floor(state, run.clone()) {
				self.give_up(run, given_up);
			}
			for (run, budget) in drift.judged(state, run.clone()) {
				self.give_up_stale(run, budget, drift, given_up);
			}
		}
	}

	/// Whether the last probe judged by the budgets of `drift`.
	fn judged_by(&self, drift: &Drift) -> bool {
		(self.budget.as_ref()).is_some_and(|(asked, budget)| *asked == drift.asked && *budget == drift.budget)
	}

	/// What [`Self::expire`] gives up as stale, and what arrived live, judging again only the
	/// stretches that moved since `fresh` last caught up, and parking `waiter` on what can move
	/// the rest.
	fn expired(
		&self,
		state: &TrackState,
		drift: &Drift,
		waiter: &kio::Waiter,
		fresh: &mut Fresh,
	) -> (RangeSet<u64>, RangeSet<u64>) {
		// A floor raised after this fill was asked can cut through its wanted run.
		let mut stale: RangeSet<u64> = below_floor(state, drift, &self.wanted).into_iter().collect();
		let mut arrived = RangeSet::new();
		let servable = &drift.edge.servable;
		let changes = state.cache.watch_changes(waiter);
		let mut edge = state.live_edge(servable);
		let seen = Seen {
			floor: state.data.upstream.live_floor,
			changes: changes.count,
			cached: state.data.cached,
			edge_key: edge.map(|e| e.key),
		};
		let micros = |edge: super::PresentationEdge| super::super::expiry::presented_micros(edge.timestamp);
		let mut starts = BTreeSet::new();
		#[cfg(test)]
		{
			fresh.judged = 0;
		}
		match fresh.seen {
			Some(last)
				if last.floor == seen.floor && changes.count.wrapping_sub(last.changes) <= changes.keys.len() =>
			{
				let mut dirty = std::mem::take(&mut fresh.wanted);
				for n in 0..changes.count.wrapping_sub(last.changes) {
					let key = changes.keys[last.changes.wrapping_add(n) % changes.keys.len()];
					dirty.insert(key..key.saturating_add(1));
				}
				fresh.moved(&dirty, &mut starts);
				if last.cached != seen.cached || last.edge_key != seen.edge_key {
					starts.extend(&fresh.open);
				}
				let now = state.cache.pool().now_wall();
				let walled = fresh.wall.iter().take_while(|(at, _)| *at <= now);
				starts.extend(walled.map(|(_, from)| *from));
				if let Some(edge) = edge.and_then(micros) {
					let crossed = fresh.media.iter().take_while(|(at, _)| *at <= edge);
					starts.extend(crossed.map(|(_, from)| *from));
				}
			}
			// Behind more changes than the track keeps, or judged under another floor.
			_ => {
				*fresh = Fresh::default();
				starts.insert(0);
			}
		}
		fresh.seen = Some(seen);
		loop {
			self.rejudge(state, drift, fresh, &starts, &mut stale, &mut arrived);
			if let Some(&from) = fresh.open.first() {
				state.cache.wakes().watch_held(from, waiter);
			}
			if let Some(&(deadline, _)) = fresh.media.first() {
				state.cache.wakes().watch_micros(deadline, waiter);
			}
			// Recheck after parking. Two distinct presentations can round to the same
			// microsecond, including the bucket containing the earliest deadline.
			let now = state.live_edge(servable);
			starts.clear();
			if now.map(|e| e.key) != edge.map(|e| e.key) {
				starts.extend(&fresh.open);
			}
			if now.map(|e| e.timestamp) > edge.map(|e| e.timestamp)
				&& let Some(at) = now.and_then(micros)
			{
				starts.extend(fresh.media.range(..=(at, u64::MAX)).map(|(_, from)| *from));
			}
			if starts.is_empty() {
				break;
			}
			edge = now;
		}
		(stale, arrived)
	}

	/// Judge the stretches again from each of `starts` on, until one starts where `fresh` holds
	/// a stretch no start moved, replacing what `fresh` held in between.
	fn rejudge(
		&self,
		state: &TrackState,
		drift: &Drift,
		fresh: &mut Fresh,
		starts: &BTreeSet<u64>,
		stale: &mut RangeSet<u64>,
		arrived: &mut RangeSet<u64>,
	) {
		let wanted_from = |key: u64| (self.wanted.overlapping(&(key..u64::MAX)).next()).map(|run| run.start.max(key));
		// The keys below this were judged already.
		let mut judged = 0;
		for &start in starts {
			if start < judged {
				continue;
			}
			let mut at = wanted_from(start);
			let mut found = Vec::new();
			let until = loop {
				let Some(from) = at else {
					break None;
				};
				let (next, stretch) = self.stretch(state, drift, from, stale, arrived);
				#[cfg(test)]
				{
					fresh.judged += 1;
				}
				at = next.and_then(wanted_from);
				found.extend(stretch.map(|stretch| (from, Stretch { next: at, ..stretch })));
				if let Some(next) = at
					&& fresh.stretches.contains_key(&next)
					&& !starts.contains(&next)
				{
					break Some(next);
				}
			};
			fresh.remove(start..until.unwrap_or(u64::MAX));
			for (from, stretch) in found {
				fresh.insert(from, stretch);
			}
			let Some(until) = until else {
				break;
			};
			judged = until;
		}
	}

	/// Judge the stretch of the wanted runs from `from`, putting what it gives up in `stale`
	/// and the groups the live feed cached inside it in `arrived`. Returns where the next
	/// stretch starts, and while this one is fresh, what can move its verdict.
	fn stretch(
		&self,
		state: &TrackState,
		drift: &Drift,
		from: u64,
		stale: &mut RangeSet<u64>,
		arrived: &mut RangeSet<u64>,
	) -> (Option<u64>, Option<Stretch>) {
		let servable = &drift.edge.servable;
		let bound = state.arrival(from, servable).map(|slot| slot.group.start);
		let own = state.data.lookup.contains_key(&from);
		// A verdict holds only as far as the budget it was judged under.
		let (budget, edge) = drift.budget.stretch(from);
		let mut media = None;
		let drifting = state.poll_drift(from, servable, budget, None, &kio::Waiter::noop(), |reach, budget| {
			media = super::super::expiry::deadline(reach, budget);
		});
		// A group the cache let go of ends the stretch below it, which its arrival bounds, so
		// the keys above it start a stretch judged by their own successor. The stretch ends
		// at the next live group or the budget's edge too, and the lookup stops there: past
		// it the keys have another successor, found afresh from where the next stretch starts.
		// A departed timestamp can lie above an empty departure outside the window.
		let ceiling = bound.into_iter().chain(edge).chain(drifting.reach).min();
		let gone = state.departed_above(from, servable, ceiling).map(|(gone, _)| gone);
		let mut keys = from..gone.into_iter().chain(ceiling).fold(u64::MAX, u64::min);
		// A group the cache holds that no walk hands out, such as one the publisher cut, is judged
		// by its own end, which bounds none of the keys above it: it is a stretch of its own.
		if own {
			keys.end = keys.end.min(from.saturating_add(1));
		}
		let next = self.stretches(state, keys, bound, drifting.drifted, stale, arrived);
		let fresh = (!(drifting.drifted || own && arrived.contains(&from))).then_some(Stretch {
			next,
			read: drifting.read,
			wall: drifting.wall,
			media,
			own_end: drifting.own_end,
		});
		(next, fresh)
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
				.data
				.visible
				.range(lo..hi)
				.copied()
				.find(|key| state.data.lookup.get(key).is_some_and(|slot| slot.serves_end()))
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
						stale.extend(self.expires(state, &(at..group)));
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
					stale.extend(self.expires(state, &(at..run.end)));
					(at, within) = (run.end, false);
				}
				// The stretch began below the bound and ran past it: the next starts past it too.
				None if bound.is_some_and(|bound| bound <= run.end) => (at, within) = (run.end, false),
				None => {
					// Fresh up to the next group the live feed holds, or the bound: every stretch
					// starting below either is fresh too, holding no arrival.
					let next = state.data.visible.range(run.end..).next().copied();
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
		for run in runs.iter() {
			self.want(run.clone());
			self.unasked.insert(run.clone());
		}
		self.promote(state, fills, asking, given_up);
	}

	/// How many asks this reader has out at once at most: one per run of its ranges, plus its
	/// front. The requests it waits on are then bounded by its ranges, even from an upstream
	/// that never answers, and the runs they owe are billed with its record.
	fn allowance(&self) -> usize {
		let runs = match &self.clipped {
			Some((_, _, Some(view))) => view.runs(0).count().max(1),
			_ => 1,
		};
		runs + 1
	}

	/// Whether an unasked run, or a lapsed one at the front, waits and the allowance has room
	/// to ask it.
	pub fn can_promote(&self) -> bool {
		(!self.unasked.is_empty() || self.front_lapsed().is_some()) && self.asks.len() < self.allowance()
	}

	/// Ask the fills for the unasked runs nearest the front in the reader's order, and a lapsed
	/// run once it is the front, while it has fewer asks out than its allowance. Runs only
	/// declared skips part go in one ask: history expired here is as many runs as it had groups,
	/// and asking them one round trip each would never catch up to the media past them. The rest stay
	/// owed, asked as earlier fills answer, or given up while the reader's record owes a debt
	/// (see [`Self::give_up_unasked`]).
	fn promote(
		&mut self,
		state: &kio::Consumer<TrackState>,
		fills: &kio::Shared<FillState>,
		asking: &Asking,
		given_up: &mut GivenUp,
	) {
		if self.unasked.is_empty() && self.front_lapsed().is_none() {
			return;
		}
		let allowance = self.allowance();
		while self.asks.len() < allowance {
			let mut skips = RangeSet::new();
			// A lapsed run at the front comes before every unasked one, which lies past it.
			let (span, owed) = match self.front_lapsed() {
				Some(run) => {
					self.lapsed.remove(run.clone());
					self.asked.insert(run.clone());
					(run, Owed::Produced)
				}
				None => {
					let state = state.read();
					let mut unasked = self.unasked.iter();
					let mut runs: Vec<ops::Range<u64>> = Vec::new();
					while let Some(run) = match asking.order {
						Order::Ascending => unasked.next(),
						Order::Descending => unasked.next_back(),
					} {
						if let Some(last) = runs.last() {
							let gap = last.end.min(run.end)..last.start.max(run.start);
							if state.skip_end(gap.start).is_none_or(|end| end < gap.end) {
								break;
							}
							skips.insert(gap);
						}
						runs.push(run.clone());
					}
					drop(state);
					let Some(span) = (runs.iter().cloned()).reduce(|a, b| a.start.min(b.start)..a.end.max(b.end))
					else {
						break;
					};
					for run in runs {
						self.unasked.remove(run.clone());
						self.asked.insert(run);
					}
					(span, Owed::Unknown)
				}
			};
			self.asks.insert(span.clone());
			let ask = Ask {
				start: Position::group(span.start),
				end: span.end,
				frame_end: None,
				skips,
				asking: *asking,
			};
			let (joins, unfillable) = fills.lock().join(fills, &ask);
			for groups in unfillable {
				self.unwant(groups.clone());
				// No fill can bring back a group lost to the cache either.
				let state = state.read();
				let lost = self.settle(&state, groups, owed, given_up);
				for run in lost.iter() {
					self.settle_refusal(&state, run.clone(), Owed::Produced, given_up);
				}
			}
			self.hold(joins);
		}
	}

	/// No longer owed by a fill, asked or not.
	fn unwant(&mut self, run: ops::Range<u64>) {
		self.wanted.remove(run.clone());
		if let Some(expiry) = &mut self.expiry {
			let fresh = &mut expiry.fresh;
			fresh.wanted.remove(run.clone());
			// Only the last removed start can leave a suffix that still needs a verdict.
			if let Some((_, last)) = fresh.stretches.range(run.clone()).next_back() {
				let end = last.next.unwrap_or(u64::MAX);
				if run.end < end
					&& let Some(left) = self.wanted.overlapping(&(run.end..end)).next()
				{
					// Another answer may remove the new start before the next scan.
					let tail = self.wanted.overlapping(&(run.end..end)).next_back().unwrap_or(left);
					fresh.wanted.insert(left.start.max(run.end)..tail.end.min(end));
					expiry.track.reset();
				}
				fresh.remove(run.clone());
				expiry.wall = fresh.wall.first().map(|(at, _)| *at);
			}
		}
		self.unasked.remove(run.clone());
		self.lapsed.remove(run.clone());
		self.asked.remove(run.clone());
		let done: Vec<_> = (self.asks.overlapping(&run))
			.filter(|ask| !self.asked.overlaps(ask))
			.cloned()
			.collect();
		for ask in done {
			self.asks.remove(ask);
		}
	}

	/// Give up every run still unasked or lapsed: a record owing a debt pays it by folding what the
	/// reader settled, and a run it holds back is the reader's own to settle.
	fn give_up_unasked(&mut self, given_up: &mut GivenUp) {
		let mut unasked = std::mem::take(&mut self.unasked);
		unasked.extend(std::mem::take(&mut self.lapsed));
		for run in unasked.iter() {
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
					let fills = state.read().data.fills.clone();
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
				let fills = state.read().data.fills.clone();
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
		#[cfg(debug_assertions)]
		self.check_agreement();
	}

	/// The part of a stale `run` this reader gives up on its own. A fetch on a received copy has
	/// no max age of its own, so neither the track's nor an upstream verdict reached within one
	/// says why a group the cache lacks is missing: only the fill it asks does, such as that the
	/// group was skipped since. A group the cache holds still expires here.
	fn expires(&self, state: &TrackState, run: &ops::Range<u64>) -> RangeSet<u64> {
		if !self.fetch || !state.data.upstream.anchors.received() {
			return RangeSet::from_iter([run.clone()]);
		}
		let held = state.data.lookup.range(run.clone());
		held.filter(|(_, slot)| !slot.is_abandoned())
			.map(|(&key, _)| key..key + 1)
			.collect()
	}

	/// Run [`Self::assert_agreement`], which costs every run held: after each chase while there
	/// are few, and otherwise once the chases since the last one add up to its cost, so a reader
	/// owed thousands of runs is not slowed quadratically.
	#[cfg(debug_assertions)]
	fn check_agreement(&mut self) {
		/// How many runs each chase pays to look at.
		const PAID: usize = 64;
		let runs = self.wanted.len()
			+ self.filled.len()
			+ self.refused.len()
			+ self.given_up.len()
			+ self.stale.len()
			+ self.holders.len();
		self.unchecked = self.unchecked.saturating_add(PAID);
		if self.unchecked >= runs {
			self.unchecked = 0;
			self.assert_agreement();
		}
	}

	/// Panic unless the key sets agree. Each key is in at most one of `asked`, `unasked`,
	/// `lapsed`, `filled`, `refused`, and `given_up`; the first three make up `wanted`, and
	/// `skipped` and `stale` are disjoint parts of `given_up`. A join holds every asked key,
	/// and otherwise only filled ones not taken yet.
	#[cfg(debug_assertions)]
	fn assert_agreement(&self) {
		let filled: RangeSet<u64> = self.filled.iter().map(|&key| key..key + 1).collect();
		let stale: RangeSet<u64> = self.stale.iter().map(|(run, _)| run.clone()).collect();
		let held: RangeSet<u64> = self.holders.iter().map(|(run, _)| run.clone()).collect();

		let disjoint = |sets: &[(&str, &RangeSet<u64>)]| {
			let mut seen = RangeSet::new();
			for (name, set) in sets {
				for run in set.iter() {
					assert!(!seen.overlaps(run), "{name} {run:?} is in another set too: {sets:?}");
				}
				seen.extend(set.iter().cloned());
			}
			seen
		};
		let within = |name: &str, part: &RangeSet<u64>, whole: &RangeSet<u64>| {
			for run in part.iter() {
				assert!(whole.gaps(run).next().is_none(), "{name}: {run:?} is outside {whole:?}");
			}
		};

		let owed = disjoint(&[
			("asked", &self.asked),
			("unasked", &self.unasked),
			("lapsed", &self.lapsed),
		]);
		assert_eq!(owed, self.wanted, "wanted is what is asked, unasked, or lapsed");
		disjoint(&[
			("wanted", &self.wanted),
			("filled", &filled),
			("refused", &self.refused),
			("given_up", &self.given_up),
		]);
		let verdicts = disjoint(&[("skipped", &self.skipped), ("stale", &stale)]);
		within("a verdict is given up", &verdicts, &self.given_up);

		within("what the cache can't hold is answered", &self.unheld, &filled);
		within("a join holds what is asked", &self.asked, &held);
		within("an ask spans what is asked", &self.asked, &self.asks);
		for ask in self.asks.iter() {
			assert!(
				self.asked.overlaps(ask),
				"nothing of the ask {ask:?} is left: {:?}",
				self.asked
			);
		}
		let mut due = filled;
		due.extend(self.asked.iter().cloned());
		within("a join holds only what is asked or filled", &held, &due);
		within("an early answer is held", &self.early, &held);
		let ids: BTreeSet<u64> = self.holders.iter().map(|(_, &id)| id).collect();
		assert!(
			ids.iter().eq(self.joins.keys()),
			"each join holds a key, and each holder names one"
		);
		assert!(ids.iter().eq(self.parked.keys()), "each join is parked on");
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
	/// settle this reader is no verdict for it (see `Drift::settled`).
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
				if judged.budget < budget || judged.settled(part.clone(), drift).is_empty() {
					given.remove(part);
				}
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

	/// Settle `groups`, which neither the feed nor a fill brings this reader any more: given up as
	/// a gap, unless the reader is `owed` them and only their recovery failed. That is so once the
	/// copy was aborted for a reason another could get past, or once the track finished and the
	/// fill asked for them failed. A live track's reader passes over a failed fill's groups instead.
	fn settle_refusal(&mut self, state: &TrackState, groups: ops::Range<u64>, owed: Owed, given_up: &mut GivenUp) {
		let aborted = (state.outcome.aborted())
			.filter(|err| err.retryable() && state.data.upstream.anchors.received())
			// A settled feed may have sparse keys: below its end, only groups known of or asked of a
			// fill as the route failed are owed.
			.filter(|_| {
				!matches!(owed, Owed::Unknown) || state.outcome.cut_off().is_some() || self.holders.overlaps(&groups)
			});
		let failed = match owed {
			Owed::Failed(err) if state.is_complete() => Some(err),
			_ => None,
		};
		match aborted.or(failed) {
			Some(err) => self.unrecovered.insert(groups, err),
			None => self.give_up_answered(state, groups, given_up),
		}
	}

	/// The groups this reader is owed that nothing brings back, and why.
	pub(super) fn unrecovered(&self) -> &Failed {
		&self.unrecovered
	}

	/// Take in that the reader was handed `key`, which it is owed no more.
	pub(super) fn handed_out(&mut self, key: u64) {
		self.unrecovered.remove(key..key.saturating_add(1));
	}

	/// Take in a fill's refusal of `groups`: final where the feed gave up on them too,
	/// otherwise held until it does, since the live feed may still deliver them.
	/// Returns what the feed delivered and the pool evicted before this reader took it, for
	/// the caller to ask again.
	#[must_use = "a group lost to the cache is asked again"]
	fn settle(
		&mut self,
		state: &TrackState,
		groups: ops::Range<u64>,
		owed: Owed,
		given_up: &mut GivenUp,
	) -> RangeSet<u64> {
		let now = state.cache.pool().now_wall();
		let mut lost = RangeSet::new();
		// What arrived meanwhile is the feed's to serve.
		for hole in holes(state, groups) {
			let mut left = RangeSet::new();
			left.insert(hole.clone());
			let unfed = state.unfed(hole, now, self.fetch);
			for run in unfed.never.iter() {
				left.remove(run.clone());
				self.settle_refusal(state, run.clone(), owed, given_up);
			}
			for run in unfed.lost.iter() {
				left.remove(run.clone());
				lost.insert(run.clone());
			}
			for run in left.iter() {
				self.refused.insert(run.clone());
				match owed {
					Owed::Failed(err) => self.failed.insert(run.clone(), err),
					Owed::Unknown | Owed::Produced => self.failed.remove(run.clone()),
				}
				self.deferred.insert(
					run.clone(),
					state
						.data
						.production
						.arrivals
						.folds_at(run.start, state.arrival_grace()),
				);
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

	/// A fetch has no age limit of its own. Only a verdict at least as wide as the
	/// track's bound can name its refusal. An earlier, narrower live verdict can
	/// still be in the drop map when the fetch gets an ordinary refusal.
	fn give_up_answered(&mut self, state: &TrackState, groups: ops::Range<u64>, given_up: &mut GivenUp) {
		let mut unnamed = RangeSet::from_iter([groups.clone()]);
		if self.fetch && state.data.upstream.anchors.received() {
			let bound = state.max_age_bound().unwrap_or(Duration::MAX);
			for (run, hole) in state.data.drops.map.overlapping(&groups) {
				if hole.stale_budget().is_none_or(|age| age < bound) {
					continue;
				}
				let run = run.start.max(groups.start)..run.end.min(groups.end);
				unnamed.remove(run.clone());
				self.hold_verdict(run.clone(), None);
				given_up.push((run, hole.clone()));
			}
		}
		for run in unnamed.iter() {
			self.give_up(run.clone(), given_up);
		}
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

	/// Keep that this reader judged `key` stale under `budget` once it had it in hand, so the
	/// cache letting the group go never has it asked for and judged stale again without end.
	/// The caller reports it; a wider budget takes it back (see [`Self::retake`]).
	pub(super) fn write_off(&mut self, key: u64, budget: Duration) {
		self.hold_verdict(key..key.saturating_add(1), Some(Stale::own(budget)));
	}

	/// Hold `groups` as given up, judged stale as `stale` if it was, so it is never asked
	/// again unless a budget wider than it, or terms that no longer settle it, take it back.
	fn hold_verdict(&mut self, groups: ops::Range<u64>, stale: Option<Stale>) {
		self.given_up.insert(groups.clone());
		self.refused.remove(groups.clone());
		self.cut.remove(groups.clone());
		if !self.skipped.is_empty() {
			self.skipped.remove(groups.clone());
		}
		match stale {
			Some(stale) => {
				self.narrowest = Some(
					self.narrowest
						.map_or(stale.budget, |narrowest| narrowest.min(stale.budget)),
				);
				self.stale.insert(groups, stale);
			}
			None => {
				if !self.stale.is_empty() {
					self.stale.remove(groups);
				}
			}
		}
	}

	/// A reporting reader borrows the track's answer until it reports it. Use the
	/// same forgotten spans as `judge`, even if a queue-only poll or a record fold
	/// already cleared the received pending run. A fill's own answer still stands.
	pub fn reopen_unreported(&mut self, state: &TrackState, record: &Record) {
		let drops = &state.data.drops;
		if self.forgotten == drops.forgotten.revision || self.given_up.is_empty() {
			return;
		}
		for run in drops.forgotten.since(self.forgotten).0 {
			// Older spans coalesce across runs the track still holds.
			for gap in drops.map.gaps(&run) {
				if self.given_up.overlapping(&gap).next().is_none() {
					continue;
				}
				let mut open = record.untold(gap.clone());
				for (range, pending) in record.pending.overlapping(&gap) {
					if !pending.received {
						open.remove(range.clone());
					}
				}
				for range in open.iter() {
					// Keep judged intact: judge revisits just these candidates below.
					self.forget(range.clone());
				}
			}
		}
	}

	/// Adopt the track's verdicts that settle `hole` so reclaiming them cannot reopen
	/// what this reader already gave up. The drop poll reports them from the track,
	/// so a reporting reader cannot count adoption alone as a report when folding. A final one
	/// on what a fill owes this reader is that fill's answer, so it is the reader's own: it stands
	/// once the track forgets it, rather than being asked for again.
	/// The verdict withdraws any fill still asked, whose late answer would otherwise be
	/// handed out after the drop.
	fn adopt_drops(&mut self, state: &TrackState, hole: ops::Range<u64>, drift: &Drift, given_up: &mut GivenUp) {
		let mut adopted = false;
		let mut settled = RangeSet::new();
		for (run, gone) in state.data.drops.map.overlapping(&hole) {
			let run = run.start.max(hole.start)..run.end.min(hole.end);
			if run.is_empty() {
				continue;
			}
			for run in drift.settled(run, gone) {
				let stale = gone.stale_budget().map(|budget| Stale {
					budget,
					adopted: Some(gone.stale_cap()),
				});
				if stale.is_none() {
					for owed in self.wanted.overlapping(&run) {
						given_up.push((owed.start.max(run.start)..owed.end.min(run.end), gone.clone()));
					}
				}
				self.hold_verdict(run.clone(), stale);
				settled.insert(run);
				adopted |= stale.is_some();
			}
		}
		if !settled.is_empty() {
			self.lose(&settled);
		}
		if adopted {
			self.adopted_under = Some((drift.budget.clone(), drift.judged));
		}
	}

	/// Give up `groups` as never produced, as a fill answered: reported skipped.
	fn give_up_skipped(&mut self, groups: ops::Range<u64>, given_up: &mut GivenUp) {
		if groups.is_empty() {
			return;
		}
		self.given_up.insert(groups.clone());
		self.skipped.insert(groups.clone());
		self.cut.remove(groups.clone());
		self.stale.remove(groups.clone());
		given_up.push((groups, Hole::Skip));
	}

	/// Take back the runs given up as stale that `drift` no longer settles, returning them for
	/// the caller to reopen with [`Self::reopen`]: a wider budget reverses a stale verdict, and
	/// so does a cap other than the one the upstream judged an adopted verdict within.
	pub fn retake(&mut self, drift: &Drift) -> RangeSet<u64> {
		let mut taken = self.widen(&drift.budget);
		if self
			.adopted_under
			.as_ref()
			.is_some_and(|(budget, judged)| *budget != drift.budget || *judged != drift.judged)
		{
			let mut unsettled = RangeSet::new();
			for (run, verdict) in self.stale.iter() {
				let mut left = RangeSet::from_iter([run.clone()]);
				for part in verdict.settled(run.clone(), drift) {
					left.remove(part);
				}
				unsettled.extend(left);
			}
			for run in unsettled {
				self.stale.remove(run.clone());
				taken.insert(run);
			}
			self.narrowest = self.stale.iter().map(|(_, verdict)| verdict.budget).min();
			self.adopted_under = self
				.stale
				.iter()
				.any(|(_, verdict)| verdict.adopted.is_some())
				.then(|| (drift.budget.clone(), drift.judged));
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
	#[cfg(test)]
	pub(super) fn len(&self) -> usize {
		self.inboxes.len()
	}

	/// What each live reader's inbox holds, in registration order.
	#[cfg(test)]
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
	/// Prove the reader is caught up or has just one live group left to walk.
	/// With no remembered judgements, an eviction before the next poll is found
	/// by judging from scratch. Backfill still needs the fill machinery.
	pub(super) fn caught_up(&self, from: u64, end: Option<u64>, taken: &Delivered) -> bool {
		if !self.data.drops.map.is_empty() || !self.data.eviction.lost.dropped.is_empty() {
			return false;
		}
		let mut newest =
			(self.data.newest_produced).max(self.data.eviction.lost.reached.and_then(|end| end.checked_sub(1)));
		if self.is_complete() {
			newest = newest.max(self.cache.largest().map(|position| position.group));
		}
		// What the publisher stores above its newest group is history to ask for.
		let newest = newest.max(self.history_end(self.next_key()).map(|end| end - 1));
		let Some(last) = end.map_or(newest, |end| end.checked_sub(1)) else {
			return true;
		};
		last < from
			|| (taken.covers(from..last)
				&& (taken.contains(last) || self.data.lookup.get(&last).is_some_and(|slot| slot.is_walked())))
	}

	/// The runs of `keys` below the feed's start that a reader asks no fill for, when its ranges
	/// name `named` lowest and it asked for the budget `asked`, before any max age clamps it.
	///
	/// Below a start its publisher resolved from a budget, which an update may have changed
	/// in flight, every older group is history a fill may still find. A feed that began at
	/// the live edge or the floor the copy asked for leaves older groups as history only a
	/// reader naming them asked for, and so does a wire whose fills carry no budget.
	///
	/// A feed whose end is known re-offers nothing, so only a fill can bring what an earlier
	/// live join left out. A reader asking for unlimited history there needs no budget to judge
	/// it by, while a finite one stays behind the start. A feed asked for without a max age left
	/// nothing out from the first group it asked for, so there only the groups below that are asked.
	pub(super) fn unasked(&self, keys: ops::Range<u64>, named: Option<u64>, asked: &Budget) -> RangeSet<u64> {
		let mut unasked = RangeSet::new();
		let upstream = &self.data.upstream;
		let start = upstream.start.key().unwrap_or(0);
		let below = keys.start..keys.end.min(start);
		let fillable = !upstream.fills_from_start
			&& (matches!(upstream.start, super::FeedStart::Resolved { .. })
				|| !upstream.anchors.received()
				|| named.is_some_and(|named| named < start));
		if below.is_empty() || fillable {
			return unasked;
		}
		// An unlimited feed brought every group from where it was asked, but says nothing of the
		// ones below.
		let left_out = match upstream.start {
			super::FeedStart::Declared(start)
			| super::FeedStart::Resolved {
				start, limited: true, ..
			} => start,
			super::FeedStart::Resolved { start, asked, .. } => asked.min(start),
			super::FeedStart::Unknown | super::FeedStart::Pending(_) => 0,
		};
		let left_out = left_out.clamp(below.start, below.end);
		// With nothing unlimited asked, no run needs a look of its own.
		if self.final_key().is_none() || left_out == below.start || asked.widest() != Duration::MAX {
			unasked.insert(below);
			return unasked;
		}
		if left_out < below.end {
			unasked.insert(left_out..below.end);
		}
		for (run, budget) in asked.runs(below.start..left_out) {
			if budget != Duration::MAX {
				unasked.insert(run);
			}
		}
		unasked
	}

	/// The start below which only a fill delivers to this received copy, for a reader whose
	/// ranges name `named` lowest and ask for the budget `asked`: the one its publisher declared,
	/// unless the reader asks no fill for anything there; see [`Self::unasked`].
	pub(super) fn fills_below(&self, named: Option<u64>, asked: &Budget) -> Option<u64> {
		let upstream = &self.data.upstream;
		let (super::FeedStart::Resolved { start, .. } | super::FeedStart::Declared(start)) = upstream.start else {
			return None;
		};
		let asks = || self.unasked(0..start, named, asked).gaps(&(0..start)).next().is_some();
		(upstream.anchors.received() && asks()).then_some(start)
	}

	/// For a window ending at `bound`, the last key whose hole is a miss at once however far
	/// the feed got, and what decides the groups below it a subscription still feeds above the
	/// newest group, awaited instead (see [`Self::awaited`]). Costs no run of any of them. A
	/// copy's holes in the history it reached that no subscription feeds are such misses; a
	/// key past that history may yet be produced, which the subscription the read asks for
	/// delivers (see [`TrackState::reached`]). A received copy
	/// no subscription feeds yet that reached nothing, such as a cold relay's, holds no such
	/// history. One that ended reached its end, whatever it was told of the groups below it.
	/// While a subscription feeds the copy, only a fetch judges by its ranges: a
	/// subscriber's own ranges feed it once the upstream catches up. A track's own publisher
	/// whose fills serve history answers a fetch's every hole, past its live edge too.
	fn bounded_misses(&self, bound: Option<Bound>) -> (Option<u64>, AwaitedAt) {
		let none = AwaitedAt::default();
		let Some(bound) = bound else {
			return (None, none);
		};
		// Once a received copy ended, nothing more is produced below its end, so that is how far its
		// history reaches: a feed that asked only past the end says nothing of the groups below it.
		let ended = match self.data.upstream.anchors.received() && self.is_complete() {
			true => self.limit_key(),
			false => None,
		};
		let fed = match &self.data.upstream.fed {
			// No group may exist at or past the edge a drop froze or the declared end, so the
			// history owed stops there however far the read reaches.
			super::Fed::All if bound.fetch && self.fills_fetches() => {
				let end = self.limit_key().map_or(bound.end, |limit| bound.end.min(limit));
				return (end.checked_sub(1), none);
			}
			super::Fed::All => return (None, none),
			super::Fed::Groups(fed) if bound.fetch || fed.is_empty() || ended.is_some() => fed,
			super::Fed::Groups(_) => return (None, none),
		};
		// A copy no subscription feeds yet that reached nothing holds no history: its session
		// subscribes for the read, as `reached` says, unless nothing would arrive on it.
		let reached = match ended.or_else(|| self.reached_end()) {
			Some(reached) => reached,
			None if fed.is_empty() && !self.misses_unfed() => 0,
			None => bound.end,
		};
		let end = bound.end.min(reached);
		let from = self.data.newest_produced.map_or(0, |newest| newest.saturating_add(1));
		if from >= end {
			return (end.checked_sub(1), none);
		}
		let awaited = AwaitedAt {
			span: from..end,
			fed: self.data.upstream.fed_revision,
			drops: self.data.drops.revision,
			lost: self.data.eviction.lost.revision,
			arrivals: self.data.production.arrivals.changes().revision(),
			forgotten: self.data.production.arrivals.forgotten(),
		};
		(end.checked_sub(1), awaited)
	}

	/// The groups in `span` a subscription's ranges still feed, which an [`AwaitedAt`] tells
	/// whether to look up again. Costs every run in `span`.
	fn awaited(&self, span: &ops::Range<u64>) -> RangeSet<u64> {
		let mut awaited = RangeSet::new();
		let super::Fed::Groups(fed) = &self.data.upstream.fed else {
			return awaited;
		};
		if span.is_empty() {
			return awaited;
		}
		for run in fed.overlapping(span) {
			awaited.insert(run.start.max(span.start)..run.end.min(span.end));
		}
		// A run the subscription gave up never arrives on it, so a fetch judges it rather
		// than wait: a stale verdict it does not settle on is asked again.
		for (dropped, _) in self.data.drops.map.overlapping(span) {
			awaited.remove(dropped.clone());
		}
		for dropped in self.feed_dropped(span).iter() {
			awaited.remove(dropped.clone());
		}
		awaited
	}

	/// The groups in `span` the subscription feeding the copy dropped for itself, or accounted
	/// for below one it did. The record of a drop is forgotten to pay debt or past the grace, but
	/// the feed still never sends the groups, which its arrivals keep saying: awaiting one again
	/// would wait forever.
	fn feed_dropped(&self, span: &ops::Range<u64>) -> RangeSet<u64> {
		let lost = &self.data.eviction.lost;
		let mut dropped: RangeSet<u64> = (lost.dropped.overlapping(span))
			.map(|(run, _)| run.start.max(span.start)..run.end.min(span.end))
			.collect();
		let arrivals = &self.data.production.arrivals;
		let told = span.start..span.end.min(lost.reached.unwrap_or(0));
		if !told.is_empty() {
			dropped.extend(arrivals.accounted(told.clone()));
			// What the arrivals forgot too may have been dropped, so it is asked for as well.
			let forgotten = told.start..told.end.min(arrivals.forgotten().unwrap_or(0));
			if !forgotten.is_empty() {
				dropped.insert(forgotten);
			}
		}
		dropped
	}

	/// Whether holes are judged misses immediately without waiting for the live feed: when
	/// its session holds no subscription that feeds it, so nothing more reaches the cache
	/// but what fills answer, or [`Self::misses_unfed`].
	pub(super) fn immediate_misses(&self) -> bool {
		self.data.upstream.fed.is_none() || self.misses_unfed()
	}

	/// Whether holes are misses at once whatever a subscription would feed: the track was
	/// aborted or reached its end, or it is a local track with a fill handler attached.
	fn misses_unfed(&self) -> bool {
		self.outcome.aborted().is_some()
			|| self.is_complete()
			|| (!self.data.upstream.anchors.received() && self.data.fills.read().has_handlers())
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
		for (key, size) in self.data.eviction.lost.sizes(groups) {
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
		for run in self.data.eviction.lost.within(hole.clone(), now, grace).iter() {
			rest.remove(run.clone());
			out.lost.insert(run.clone());
		}
		for (&key, _) in self
			.data
			.lookup
			.range(hole.clone())
			.filter(|(_, slot)| slot.is_abandoned())
		{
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
		let judge = |groups: ops::Range<u64>, out: &mut Unfed| match self
			.data
			.production
			.arrivals
			.folds_at(groups.start, grace)
		{
			Some(at) if at <= now => out.never.insert(groups),
			folds => out.awaited.push((groups, folds)),
		};
		// A gap across what a proven ledger forgot is given up only below it: the feed still owes the rest.
		let gap = |groups: ops::Range<u64>, out: &mut Unfed| match self.data.production.arrivals.forgotten() {
			Some(below) if groups.start < below && below < groups.end => {
				judge(groups.start..below, out);
				judge(below..groups.end, out);
			}
			_ => judge(groups, out),
		};
		// The groups no subscription's ranges cover never arrive but by a fill. Only a fetch
		// judges by them: a subscriber's own ranges feed it once the upstream catches up.
		if let super::Fed::Groups(groups) = &self.data.upstream.fed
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
		// a new upstream subscription supersedes the run. Where only the feed's re-offer reaches
		// what a budget left out, a wider reader's budget has the upstream send it again, until
		// the feed's end is known.
		let reoffered = self.data.upstream.fills_from_start && !fetch && self.final_key().is_none();
		for (run, given) in self.data.drops.map.overlapping(&hole) {
			if given.stale_budget().is_some() && !reoffered {
				let run = run.start.max(hole.start)..run.end.min(hole.end);
				rest.remove(run.clone());
				out.never.insert(run);
			}
		}
		for hole in rest.iter() {
			let mut from = hole.start;
			for arrived in self.data.production.arrivals.accounted(hole.clone()) {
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
	/// One past the highest key this feed dropped for itself, kept once the drop is forgotten: a
	/// reader still owed a group below it asks for history where no group arrived above.
	reached: Option<u64>,
	// Every entry still within the grace, one re-arrived since included until it expires,
	// which bounds this by the entries in a grace.
	order: VecDeque<(crate::clock::Instant, ops::Range<u64>)>,
	/// Bumped whenever the keys in `dropped` change, so a reader awaiting groups from the feed
	/// looks them up again only then.
	revision: u64,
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
		self.reached = self.reached.max(Some(run.end));
		self.dropped.insert(run.clone(), now);
		self.revision += 1;
		self.order.push_back((now, run));
	}

	/// Forget every run the feed dropped for itself: a new subscription replacing it may
	/// deliver them. Their entries in the order expire as usual, forgetting nothing then.
	pub fn forget_dropped(&mut self) {
		self.dropped.clear();
		self.reached = None;
		self.revision += 1;
	}

	/// Forget every run the feed dropped from `from` on, past the track's end, where nothing
	/// exists to ask for. Their entries in the order expire as usual, forgetting nothing then.
	pub fn forget_dropped_from(&mut self, from: u64) {
		if from < u64::MAX {
			self.dropped.remove(from..u64::MAX);
			self.reached = self.reached.map(|end| end.min(from));
			self.revision += 1;
		}
	}

	/// The parts of `run` the feed has not itself dropped, even if its floor moved lower.
	pub(super) fn not_dropped<'a>(&'a self, run: &'a ops::Range<u64>) -> impl Iterator<Item = ops::Range<u64>> + 'a {
		self.dropped.gaps(run)
	}

	/// The cache holds `key` again.
	pub fn cached(&mut self, key: u64) {
		self.keys.remove(&key);
		// Every group arriving lands here, mostly one the feed never dropped.
		if self.dropped.contains_key(&key) {
			self.dropped.remove(key..key + 1);
			self.revision += 1;
		}
	}

	/// Whether [`Self::expire`] has something to forget.
	pub(super) fn is_due(&self, now: crate::clock::Instant, grace: Duration) -> bool {
		(self.order.front()).is_some_and(|(at, _)| now.duration_since(*at) >= grace)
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
			self.revision += 1;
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

	/// The evicted keys of `runs` it holds, each landed first.
	fn landed<'a>(&'a self, runs: &'a RangeSet<u64>) -> impl Iterator<Item = u64> + 'a {
		(runs.iter()).flat_map(|run| self.sizes(run.clone()).map(|(key, _)| key))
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
		.data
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
	for (&key, slot) in state.data.lookup.range(from..run.end) {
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
impl Beside for Misses {
	fn runs(&self) -> u64 {
		(self.given_up.len()
			+ self.skipped.len()
			+ self.stale.len()
			+ self.unasked.len()
			+ self.asked.len()
			+ self.lapsed.len()
			+ self.cut.len()) as u64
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
			self.lapsed.overlapping(&span).next().map(|run| run.start.max(key)),
			self.filled.range(key..).next().copied(),
			deferred,
		]
		.into_iter()
		.flatten()
		.min()
	}

	fn next_open(&self, key: u64) -> Option<u64> {
		let span = key..u64::MAX;
		let deferred = match self.deferred.runs.range(..=key).next_back() {
			Some((_, (end, _))) if *end > key => Some(key),
			_ => self.deferred.runs.range(key..).next().map(|(start, _)| *start),
		};
		[
			self.stale.overlapping(&span).next().map(|(run, _)| run.start.max(key)),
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

	fn open_end(&self, key: u64) -> Option<u64> {
		let deferred = (self.deferred.runs.range(..=key).next_back())
			.map(|(_, (end, _))| *end)
			.filter(|end| *end > key);
		[
			self.stale.get_key_value(&key).map(|(run, _)| run.end),
			self.refused.get(&key).map(|run| run.end),
			self.holders.get_key_value(&key).map(|(run, _)| run.end),
			self.unasked.get(&key).map(|run| run.end),
			self.filled.contains(&key).then(|| key.saturating_add(1)),
			deferred,
		]
		.into_iter()
		.flatten()
		.max()
	}

	fn forget(&mut self, folded: ops::Range<u64>) {
		if !folded.is_empty() {
			self.given_up.remove(folded.clone());
			self.skipped.remove(folded.clone());
			self.stale.remove(folded);
		}
	}
}

/// What fragments the awaited groups of a [`MissBench`].
#[cfg(any(test, feature = "_fuzz"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MissRuns {
	/// Groups the publisher skipped.
	Skipped,
	/// Groups the feeding subscription dropped for itself alone.
	Dropped,
	/// Groups the feeding subscription's ranges leave out.
	Unfed,
}

/// Fetches parked on groups a subscription still feeds, for the `track` bench: `runs` keys the
/// feed settled split what they await into as many pieces, so a probe that walks the pieces
/// shows as a slope over them. Times the miss probe alone, not the read around it.
#[cfg(any(test, feature = "_fuzz"))]
pub(crate) struct MissBench {
	producer: super::Producer,
	readers: Vec<super::Subscriber>,
	/// The pieces, and how many skips have landed since they were built.
	runs: u64,
	landed: u64,
	waiter: kio::Waiter,
}

#[cfg(any(test, feature = "_fuzz"))]
#[expect(
	deprecated,
	reason = "benches end groups without a declared end until 0.23 removes the call"
)]
impl MissBench {
	/// The keys each piece spans: one settled at first, one for [`Self::skip`] to settle.
	const STRIDE: u64 = 4;

	pub(crate) fn new(readers: usize, runs: u64, kind: MissRuns) -> Self {
		use super::{Fed, Range, Start};
		let info = Arc::new(crate::broadcast::Info::default());
		let producer = super::Producer::new(info, "bench", super::Info::timed());
		producer.received();
		let mut first = producer.create_empty(crate::group::Info { start: 0 }).expect("open");
		first
			.write_frame(crate::frame::Frame::new(crate::Timestamp::ZERO, &b"x"[..]))
			.expect("open");
		first.finish().expect("open");
		let end = runs * Self::STRIDE + 1;
		producer.report_largest(Position::group(end), false);
		let settled = (0..runs).map(|run| run * Self::STRIDE + 1).map(|key| key..key + 1);
		let mut fed: RangeSet<u64> = std::iter::once(0..end).collect();
		if kind == MissRuns::Unfed {
			settled.clone().for_each(|run| fed.remove(run));
		}
		producer.set_fed(Fed::Groups(fed));
		for run in settled {
			match kind {
				MissRuns::Skipped => producer.skip_groups(run),
				MissRuns::Dropped => producer.drop_received(run, Vec::new()),
				MissRuns::Unfed => {}
			}
		}
		let fetch = super::Subscription {
			session: true,
			placed: [(0, 0)].into(),
			..super::Subscription::default().with_ranges([Range {
				start: Start::Time(0),
				end: Some(end - 1),
				..Default::default()
			}])
		};
		let mut bench = Self {
			readers: (0..readers).map(|_| producer.subscribe(fetch.clone())).collect(),
			producer,
			runs,
			landed: 0,
			waiter: kio::Waiter::noop(),
		};
		for reader in &mut bench.readers {
			let read = reader.poll_group(false, &bench.waiter);
			assert!(
				matches!(read, Poll::Ready(Ok(Some(group))) if group.start == 0),
				"the first group is cached"
			);
			assert!(
				reader.poll_group(false, &bench.waiter).is_pending(),
				"the feed owes groups"
			);
		}
		bench
	}

	/// Run every reader's miss probe with nothing changed since its last.
	pub(crate) fn probe(&mut self) {
		for reader in &mut self.readers {
			let super::Inner::Plain(cursor) = &mut reader.inner else {
				unreachable!("a track read directly");
			};
			let from = cursor.floor();
			cursor.probe(from, false, &self.waiter);
			assert!(cursor.misses.as_ref().is_some_and(|misses| !misses.awaited.is_empty()));
		}
	}

	/// Skip one more awaited group, and have every reader's miss probe take it in.
	pub(crate) fn skip(&mut self) {
		let key = self.landed * Self::STRIDE + 3;
		self.producer.skip_groups(key..key + 1);
		self.landed += 1;
		self.probe();
	}

	/// Rebuild once the skips landed grow the pieces by a sixteenth.
	pub(crate) fn hold(&mut self) {
		if self.landed >= (self.runs / 16).max(1) {
			*self = Self::new(self.readers.len(), self.runs, MissRuns::Skipped);
		}
	}
}

#[cfg(test)]
mod tests;

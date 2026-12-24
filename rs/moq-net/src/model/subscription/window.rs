//! A subscriber's own ranges, resolved to the group starts it reads.
//!
//! The aggregate a publisher sees is the union of every subscriber's ranges, so it says
//! what arrives, not what one subscriber asked for. A [`Window`] is the per-subscriber
//! side: resolved at the hop serving the subscriber, it filters that subscriber's reads.

use std::{
	collections::{BTreeMap, BTreeSet},
	ops,
	sync::Arc,
	time::Duration,
};

use super::{Cover, Policy, Range, Start, widest};

/// One range resolved to groups: from `start` up to the exclusive `end`, `None` while it
/// stays open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Resolved {
	pub start: u64,
	pub end: Option<u64>,
	/// Whether the start names a group, rather than reaching back to the oldest one (a
	/// time start older than every group held, or no start reaching back).
	pub floored: bool,
}

/// The groups a publisher accounted for, which [`Window::covered_by`] checks against: a
/// set, or a map keyed by them, read in place so a check copies nothing.
pub(crate) trait Accounted {
	/// The first group in `range` not accounted for, `None` when every one is.
	fn first_gap(&self, range: &ops::Range<u64>) -> Option<u64>;
}

impl Accounted for rangemap::RangeSet<u64> {
	fn first_gap(&self, range: &ops::Range<u64>) -> Option<u64> {
		self.gaps(range).next().map(|gap| gap.start)
	}
}

impl<V: Clone + Eq> Accounted for rangemap::RangeMap<u64, V> {
	fn first_gap(&self, range: &ops::Range<u64>) -> Option<u64> {
		self.gaps(range).next().map(|gap| gap.start)
	}
}

/// The groups a serving hop holds, by start, for resolving range starts.
pub(in crate::model) trait Holdings {
	/// Whether this hop resolves ranges against groups of its own, so a live join is placed
	/// here. A hop whose copies resolve them leaves that to them.
	fn resolves(&self) -> bool {
		true
	}

	/// Whether this hop's copies resolve its ranges, so a live join waits on them, reading
	/// everything meanwhile.
	fn defers(&self) -> bool {
		false
	}

	/// Whether a [`Requests`](crate::track::Requests) handler serving the track's history
	/// may look up a time its groups can't resolve: a time start before every group held
	/// then waits on that lookup, even before the first group arrives.
	fn looks_up(&self) -> bool {
		false
	}

	/// Where `time` falls among the groups held, for a range whose groups go stale past
	/// `budget`: a received copy counts a group its upstream gave up as stale only for a range
	/// within the budget it was judged under.
	fn containing(&self, time: u64, budget: Duration) -> Containing;

	/// Runs of times that [`Self::containing`] can't place, so a window skips its time starts
	/// in them rather than try each again whenever the groups held change. `None` when it
	/// can't tell, so each is tried.
	fn unplaced(&self) -> Option<Unplaced> {
		None
	}

	/// The lowest group held starting at or after `from`.
	fn next_start(&self, from: u64) -> Option<u64>;

	/// Whether nothing more can arrive here, so a time start nothing contains reaches back
	/// to the oldest group rather than wait.
	fn complete(&self) -> bool;

	/// Where a live join holding a nonzero `min` behind the live edge, ending at `end`, starts
	/// for a range whose groups go stale past `budget`; see [`Join`]. Only an upstream's answer
	/// recorded after join tick `since`, when the join's range was added, under a budget at
	/// least as wide, counts.
	fn join(&self, min: Option<Duration>, end: Option<u64>, budget: Duration, since: u64) -> Join {
		let _ = (min, end, budget, since);
		Join::Unknown
	}

	/// Whether this hop places a live join only where its upstream's answer to that join
	/// does, never from the groups it holds: a copy holding only part of the track.
	fn answers_joins(&self) -> bool {
		false
	}

	/// Whether this hop's track ended with its final group still unknown here, which an upstream
	/// can name: a live join no answer placed waits for it, whatever groups are held.
	fn awaits_tail(&self) -> bool {
		false
	}

	/// The upstream's answer to the live join `min` through `end`, for a reader within `budget`
	/// whose range was added at join tick `since`: the group it starts at, or `None` for nothing
	/// to deliver. It stands once the end is declared too, when [`Self::answers_joins`] no
	/// longer holds: a copy holds only the groups from where its feed started, so they can't
	/// measure a join behind them.
	fn answered_join(
		&self,
		min: Option<Duration>,
		end: Option<u64>,
		budget: Duration,
		since: u64,
	) -> Option<Option<u64>> {
		let _ = (min, end, budget, since);
		None
	}

	/// Whether the producer declared every key in `keys` skipped, so no group starts there
	/// even in the history a handler serves.
	fn never_produced(&self, keys: ops::Range<u64>) -> bool {
		keys.is_empty()
	}
}

/// Where a live join starts, as [`Holdings::join`] finds it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::model) enum Join {
	/// The group containing this time, the live edge less the lag, resolved as a range
	/// starting there is, history lookup included.
	Time(u64),
	/// The group starting here, which this hop measured by arrival, or its upstream answered.
	Group(u64),
	/// Past every group, so it starts as a range from the oldest group does, naming no group:
	/// a lower one arriving late is still taken, and none below the groups held is owed.
	Oldest,
	/// Nothing to deliver, as the upstream answered a bounded join.
	Empty,
	/// Nothing measures it yet: a copy waits for its upstream to answer, and any hop for a
	/// group to measure the live edge by.
	Unknown,
}

/// Where a time falls among the groups a hop holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::model) enum Containing {
	/// A range from it starts at this key: the newest group starting at or before it, or, once
	/// that group ended whole at or before the time, its End, so the range starts at the next
	/// group: a time past a whole group's span lies in a span no group contains.
	At(u64),
	/// Every group held starts after it.
	Before,
	/// No group is held.
	Unknown,
}

/// What the track's history answered a time start's lookup with; see [`Window::found`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Found {
	/// Where the range starts: the group containing the time, or that group's End once it ended
	/// whole at or before the time.
	Group(u64),
	/// No group starts from `floor`, the oldest key the lookup asked from, through the time.
	Dropped { floor: u64 },
	/// Nothing answered: no handler was left to.
	Unanswered,
}

/// The times a hop's [`Holdings::containing`] can't place, as up to four runs, sorted: every
/// time in them is [`Containing::Unknown`], except the few that `mark` places another way.
/// They may leave out some unknown times too, which a window then tries each time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::model) struct Unplaced {
	pub runs: [ops::RangeInclusive<u64>; 4],
	/// Changes whenever a time inside the runs may have come to be placed by something other
	/// than a group arriving or a drop, so a window that saw another mark tries every start.
	pub mark: u64,
}

impl Unplaced {
	/// An empty run, for a hop that places every time on one side.
	pub const NONE: ops::RangeInclusive<u64> = ops::RangeInclusive::new(1, 0);
}

/// A hop that holds no groups of its own, such as a reader following route copies that
/// resolve its ranges for it.
pub(in crate::model) struct Unheld;

impl Holdings for Unheld {
	fn resolves(&self) -> bool {
		false
	}

	fn defers(&self) -> bool {
		true
	}

	fn containing(&self, _: u64, _: Duration) -> Containing {
		Containing::Unknown
	}

	fn next_start(&self, _: u64) -> Option<u64> {
		None
	}

	fn complete(&self) -> bool {
		true
	}
}

/// How long each group stays worth delivering once superseded, as a reader's ranges set it:
/// the widest budget among the ranges covering it, a live join's being its `max`, and a
/// history range's forever, or for as long as the publisher keeps it. A range not yet placed
/// may cover any group up to its end. A group none covers, such as one handed out before the
/// ranges moved, gets the widest budget any range asks: it was reached through one of them, so
/// a history range keeps it from going stale.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::model) enum Budget {
	/// Every group gets the same budget: the common single-range case, zero heap allocations.
	Uniform(Duration),
	/// Different ranges give different budgets.
	Varied(Arc<VariedBudget>),
}

#[derive(Debug, PartialEq, Eq)]
pub(in crate::model) struct VariedBudget {
	/// The groups the placed ranges cover, by the budget they give, widest first.
	layers: Vec<(Duration, Cover)>,
	/// The ranges not yet placed, each as the last group it may cover and its budget: by last
	/// group ascending, budget descending, leaving out any another covers at least as widely.
	unplaced: Vec<(u64, Duration)>,
	/// The widest budget any range asks, placed or not, which a group no range covers gets.
	widest: Duration,
}

impl Budget {
	/// The same budget for every group.
	pub fn uniform(budget: Duration) -> Self {
		Self::Uniform(budget)
	}

	/// The budget `layers` and `unplaced` give, with `widest` for any group no range covers.
	fn new(widest: Duration, mut layers: Vec<(Duration, Cover)>, mut unplaced: Vec<(u64, Duration)>) -> Self {
		layers.retain(|(_, cover)| !cover.is_empty());
		if layers.iter().all(|(budget, _)| *budget == widest) && unplaced.iter().all(|(_, budget)| *budget == widest) {
			return Self::Uniform(widest);
		}
		layers.sort_by_key(|(budget, _)| std::cmp::Reverse(*budget));
		// A range covering through a later group at least as widely hides one through an earlier.
		unplaced.sort_unstable();
		let mut kept: Vec<(u64, Duration)> = Vec::new();
		for (last, budget) in unplaced.into_iter().rev() {
			if kept.last().is_none_or(|(_, wider)| budget > *wider) {
				kept.push((last, budget));
			}
		}
		kept.reverse();
		Self::Varied(Arc::new(VariedBudget {
			layers,
			unplaced: kept,
			widest,
		}))
	}

	/// This budget, each group's no wider than `bound`.
	pub fn clamped(self, bound: Option<Duration>) -> Self {
		let Some(bound) = bound else {
			return self;
		};
		match self {
			Self::Uniform(budget) => Self::Uniform(budget.min(bound)),
			Self::Varied(varied) => {
				if varied.widest <= bound {
					return Self::Varied(varied);
				}
				let widest = varied.widest.min(bound);
				let all_uniform = varied.layers.iter().all(|(budget, _)| (*budget).min(bound) == widest)
					&& varied.unplaced.iter().all(|(_, budget)| (*budget).min(bound) == widest);
				if all_uniform {
					return Self::Uniform(widest);
				}
				let layers = varied
					.layers
					.iter()
					.map(|(budget, cover)| ((*budget).min(bound), cover.clone()))
					.collect();
				let unplaced = varied
					.unplaced
					.iter()
					.map(|(last, budget)| (*last, (*budget).min(bound)))
					.collect();
				Self::Varied(Arc::new(VariedBudget {
					layers,
					unplaced,
					widest,
				}))
			}
		}
	}

	/// How long group `key` stays worth delivering once superseded.
	pub fn at(&self, key: u64) -> Duration {
		match self {
			Self::Uniform(budget) => *budget,
			Self::Varied(varied) => {
				let placed = (varied.layers.iter())
					.find(|(_, cover)| cover.contains(key))
					.map(|(budget, _)| *budget);
				let unplaced = (varied.unplaced)
					.get(varied.unplaced.partition_point(|(last, _)| *last < key))
					.map(|(_, budget)| *budget);
				placed.max(unplaced).unwrap_or(varied.widest)
			}
		}
	}

	/// The widest budget any group gets, counting a range not yet placed.
	pub fn widest(&self) -> Duration {
		match self {
			Self::Uniform(budget) => *budget,
			Self::Varied(varied) => varied.widest,
		}
	}

	/// Whether every group gets the same budget.
	pub fn is_uniform(&self) -> bool {
		matches!(self, Self::Uniform(_))
	}

	/// The widest budget any key in `keys` gets, or `Duration::ZERO` when empty.
	pub fn max_in(&self, keys: ops::Range<u64>) -> Duration {
		if keys.is_empty() {
			return Duration::ZERO;
		}
		match self {
			Self::Uniform(budget) => *budget,
			Self::Varied(_) => {
				let mut max = Duration::ZERO;
				let mut at = keys.start;
				while at < keys.end {
					let (budget, end) = self.stretch(at);
					max = max.max(budget);
					match end {
						Some(end) => at = end,
						None => break,
					}
				}
				max
			}
		}
	}

	/// The first key in `keys` whose budget is strictly wider than `budget`, if any.
	pub fn first_wider(&self, keys: ops::Range<u64>, budget: Duration) -> Option<u64> {
		if keys.is_empty() {
			return None;
		}
		match self {
			Self::Uniform(uniform) => (*uniform > budget).then_some(keys.start),
			Self::Varied(_) => {
				let mut at = keys.start;
				while at < keys.end {
					let (current, end) = self.stretch(at);
					if current > budget {
						return Some(at);
					}
					match end {
						Some(end) => at = end,
						None => break,
					}
				}
				None
			}
		}
	}

	/// `keys` cut where the budget changes, each stretch with its budget, lowest first.
	pub fn runs(&self, keys: ops::Range<u64>) -> Vec<(ops::Range<u64>, Duration)> {
		let mut runs = Vec::new();
		let mut at = keys.start;
		while at < keys.end {
			let (budget, end) = self.stretch(at);
			let end = end.map_or(keys.end, |end| end.min(keys.end));
			runs.push((at..end, budget));
			at = end;
		}
		runs
	}

	/// The budget of group `key`, and the next key whose budget differs, `None` for none.
	pub fn stretch(&self, key: u64) -> (Duration, Option<u64>) {
		match self {
			Self::Uniform(budget) => (*budget, None),
			Self::Varied(varied) => {
				let budget = self.at(key);
				let mut at = key;
				while let Some(cut) = varied.cut_after(at) {
					if self.at(cut) != budget {
						return (budget, Some(cut));
					}
					at = cut;
				}
				(budget, None)
			}
		}
	}
}

impl VariedBudget {
	/// The next key past `key` where a layer's run or an unplaced range starts or ends, so the
	/// budget may change.
	fn cut_after(&self, key: u64) -> Option<u64> {
		let layers = self.layers.iter().filter_map(|(_, cover)| {
			let run = cover.first(key, u64::MAX)?;
			match *run.start() == key {
				true => run.end().checked_add(1),
				false => Some(*run.start()),
			}
		});
		let unplaced = (self.unplaced)
			.get(self.unplaced.partition_point(|(last, _)| *last < key))
			.and_then(|(last, _)| last.checked_add(1));
		layers.chain(unplaced).min()
	}
}

/// How a received copy places a live join's range.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::model) enum Joining {
	/// From an upstream answer recorded at or after this join tick, the live edge having moved
	/// since any earlier one. See [`Holdings::join`].
	Since(u64),
	/// At this group, where it was already placed: see
	/// [`Subscription::placed`](super::Subscription::placed).
	At(u64),
}

impl Default for Joining {
	fn default() -> Self {
		Self::Since(0)
	}
}

/// Ranges sharing a delivery order and priority. History has no freshness
/// limit. For finite budgets, decompose each interval into aligned power-of-two
/// blocks: at most two per size, and only one of each size can contain a key.
/// Thus finding the widest budget never walks overlapping ranges or max ages.
#[derive(Debug, Default)]
pub(in crate::model) struct Ranked {
	history: Cover,
	blocks: BTreeMap<u32, BTreeMap<u64, BTreeMap<Duration, usize>>>,
}

impl Ranked {
	fn change(&mut self, run: ops::RangeInclusive<u64>, budget: Duration, delta: i64) {
		if budget == Duration::MAX {
			self.history.add(run, delta);
			return;
		}
		// The exclusive end of an open range needs one more bit.
		let mut start = u128::from(*run.start());
		let end = u128::from(*run.end()) + 1;
		while start < end {
			let shift = start.trailing_zeros().min((end - start).ilog2());
			let base = start as u64;
			let level = self.blocks.entry(shift).or_default();
			let budgets = level.entry(base).or_default();
			let count = budgets.entry(budget).or_default();
			if delta > 0 {
				*count += 1;
			} else {
				*count -= 1;
				if *count == 0 {
					budgets.remove(&budget);
				}
				if budgets.is_empty() {
					level.remove(&base);
				}
				if level.is_empty() {
					self.blocks.remove(&shift);
				}
			}
			start += 1u128 << shift;
		}
	}

	/// The widest budget covering this group, if the policy reads it.
	#[cfg(feature = "async")]
	pub fn at(&self, key: u64) -> Option<Duration> {
		if self.history.contains(key) {
			return Some(Duration::MAX);
		}
		self.blocks
			.iter()
			.filter_map(|(&shift, level)| {
				let base = key & u64::MAX.checked_shl(shift).unwrap_or(0);
				Some(*level.get(&base)?.last_key_value()?.0)
			})
			.max()
	}
}

/// A subscriber's [`Range`]s resolved to the group starts it reads, each by the key its
/// caller gave it, so an edit resolves only the ranges it adds and leaves every other where
/// it resolved.
#[derive(Debug)]
pub(in crate::model) struct Window {
	/// What these were resolved from, by key, in the order given.
	ranges: BTreeMap<u64, Range>,
	/// The budgets of the live joins among [`Self::ranges`], counted, for the widest asked.
	budgets: BTreeMap<Duration, usize>,
	/// The non-empty history ranges among [`Self::ranges`], placed or not.
	histories: usize,
	/// The groups the spans read, or may come to read once a lookup answers, by the budget of
	/// their ranges: see [`Span::layer`].
	layers: BTreeMap<Duration, Cover>,
	/// Readable groups by rank and freshness budget. Unlike layers, these include
	/// provisional joins and exclude time starts waiting on a lookup.
	ranked: BTreeMap<Policy, Ranked>,
	/// Moves with [`Self::ranked`]: see [`Self::rankings`].
	rankings: u64,
	/// The budget a range ranks by where it is not its own: see [`Self::rank_as`].
	ranks_as: BTreeMap<u64, Duration>,
	/// Each non-empty range placed, by key.
	spans: crate::util::ById<Span>,
	/// The ranges waiting on a first group, by key: a live join with nothing to reach back
	/// from. Everything is in range meanwhile.
	pending: BTreeSet<u64>,
	/// The spans still looking up their time start (see [`Self::found`]), which read nothing
	/// meanwhile: by the time looked up, then key, so a probe finds them without visiting
	/// every span.
	looking: BTreeSet<(u64, u64)>,
	/// The spans whose time start waits on a group arriving, which read only the groups from
	/// that time meanwhile: by that time, then key, so a change to the groups held tries only
	/// those its [`Holdings::unplaced`] leaves out, found without visiting the rest.
	waiting: BTreeSet<(u64, u64)>,
	/// The [`Unplaced::mark`] every waiting span was last tried under.
	waited: Option<u64>,
	/// The ranges of a live join whose start waits on the groups held to measure the live
	/// edge, or on an upstream's answer, which read nothing meanwhile: a group held is no
	/// reason to start at it.
	reaching: BTreeSet<u64>,
	/// How each live join's range is placed, by key.
	joining: BTreeMap<u64, Joining>,
	/// The groups the spans cover, shared with what reads them.
	groups: Cover,
	/// The part of `groups` a miss may ask for: see [`Self::missable`].
	missable: Cover,
	/// The floor the last [`Self::covered_by`] checked from, and where it stopped finding the
	/// groups accounted for.
	covered: Option<(u64, u64)>,
	/// How many spans start at each group they name, so a probe reads the lowest without a
	/// walk: see [`Self::named`] and [`Self::start`].
	named: BTreeMap<u64, usize>,
	/// How many spans reach back to the oldest group instead of naming one.
	unnamed: usize,
	/// The keys of the time-start ranges among those, so [`Self::unplaced_times`] visits no
	/// other span.
	reached_back: BTreeSet<u64>,
	/// Moves each time a span is placed, so a reader of [`Self::coverage`] knows when to look
	/// again: see [`Self::revision`].
	revision: u64,
	/// Range IDs whose placement may have changed since the publisher last checked.
	/// None until watched or after a full rebuild, when every ID needs checking.
	changed: Option<BTreeSet<u64>>,
}

/// One non-empty range, resolved.
#[derive(Clone, Debug)]
struct Span {
	/// The time it starts from: its range's start, or where a live join's lag reached it back
	/// to. `None` reaches back to the oldest group.
	anchor: Option<u64>,
	/// Whether the start is a time the track's history may be asked to place, rather than a
	/// group this hop already measured.
	asks: bool,
	start: u64,
	/// The exclusive end, `None` past every group.
	end: Option<u64>,
	/// Whether the start names a group, rather than reaching back to the oldest one.
	floored: bool,
	/// Its range's budget, which the groups it reads get.
	budget: Duration,
	resolution: Resolution,
	/// What it counts in [`Window::groups`], [`Window::missable`], and [`Window::layers`], so
	/// taking it out uncounts exactly that.
	groups: Option<ops::RangeInclusive<u64>>,
	missable: Option<ops::RangeInclusive<u64>>,
	layer: Option<ops::RangeInclusive<u64>>,
}

/// How a span resolves its start.
#[derive(Clone, Copy, Debug)]
enum Resolution {
	Placed,
	/// Read from the requested time until a group places it.
	Waiting,
	/// Read nothing until the track's history answers.
	Looking(Looking),
}

/// A time start being looked up: its time, and the oldest key the group containing it may
/// start at, past every group held below it.
#[derive(Clone, Copy, Debug)]
struct Looking {
	time: u64,
	floor: u64,
}

impl Window {
	/// Resolve `ranges`, keyed by position, `latest` being the latest group: a live join
	/// reaches back by its lag from the live edge.
	#[cfg(test)]
	pub fn new(ranges: &[Range], latest: Option<u64>, holdings: &impl Holdings) -> Self {
		Self::keyed((0..).zip(ranges.iter().copied()), latest, holdings)
	}

	/// [`Self::new`] for ranges the caller keys itself, in key order.
	#[cfg(test)]
	pub fn keyed(
		ranges: impl IntoIterator<Item = (u64, Range)>,
		latest: Option<u64>,
		holdings: &impl Holdings,
	) -> Self {
		Self::keyed_since(ranges, |_| Joining::default(), latest, holdings)
	}

	/// [`Self::keyed`], each live join's range placed as `joining` of its key says.
	pub fn keyed_since(
		ranges: impl IntoIterator<Item = (u64, Range)>,
		joining: impl Fn(u64) -> Joining,
		latest: Option<u64>,
		holdings: &impl Holdings,
	) -> Self {
		let ranges: BTreeMap<u64, Range> = ranges.into_iter().collect();
		let joining = (ranges.iter())
			.filter(|(_, range)| range.join().is_some() || matches!(range.start, Start::Time(_)))
			.filter_map(|(&key, range)| {
				let join = joining(key);
				(range.join().is_some() || matches!(join, Joining::At(_))).then_some((key, join))
			})
			.collect();
		let mut window = Self {
			ranges: BTreeMap::new(),
			budgets: BTreeMap::new(),
			histories: 0,
			layers: BTreeMap::new(),
			ranked: BTreeMap::new(),
			rankings: 0,
			ranks_as: BTreeMap::new(),
			spans: Default::default(),
			pending: BTreeSet::new(),
			looking: BTreeSet::new(),
			waiting: BTreeSet::new(),
			waited: None,
			reaching: BTreeSet::new(),
			joining,
			groups: Cover::default(),
			missable: Cover::default(),
			covered: None,
			named: BTreeMap::new(),
			unnamed: 0,
			reached_back: BTreeSet::new(),
			revision: 0,
			changed: None,
		};
		for range in ranges.values() {
			window.count_budget(range);
		}
		window.ranges = ranges;
		window.place(latest, holdings);
		window
	}

	/// Retire the ranges keyed `retired`, then resolve `added`, leaving every other range
	/// where it resolved. A key added again replaces its range, but a live join added again
	/// with only its `max` or policy changed keeps where it started, as does any other range
	/// with only its policy changed. Costs the ranges edited, never the
	/// rest.
	pub fn edit(
		&mut self,
		retired: impl IntoIterator<Item = u64>,
		added: &[(u64, Range)],
		latest: Option<u64>,
		holdings: &impl Holdings,
	) {
		self.edit_since(retired, added, |_| Joining::default(), latest, holdings);
	}

	/// [`Self::edit`], each live join's range placed as `joining` of its key says. One already
	/// held is retuned only when it is placed as it was.
	pub fn edit_since(
		&mut self,
		retired: impl IntoIterator<Item = u64>,
		added: &[(u64, Range)],
		joining: impl Fn(u64) -> Joining,
		latest: Option<u64>,
		holdings: &impl Holdings,
	) {
		let placed = |joining: Joining| match joining {
			Joining::At(group) => Some(group),
			Joining::Since(_) => None,
		};
		// A live join keeps where it started whatever its `max`, and any range whose policy
		// alone moved keeps where it resolved.
		let retuned: BTreeSet<u64> = (added.iter())
			.filter(|(key, range)| {
				let old = self.ranges.get(key);
				let kept = match range.join() {
					Some(join) => old.and_then(Range::join) == Some(join),
					None => old.is_some_and(|old| old != range && old.with_policy(range.policy()) == *range),
				};
				kept && self.joining.get(key).copied().and_then(placed) == placed(joining(*key))
			})
			.map(|(key, _)| *key)
			.collect();
		for key in retired {
			if !retuned.contains(&key) {
				self.retire(key);
			}
		}
		for &(key, range) in added {
			if retuned.contains(&key) {
				let old = self.ranges[&key];
				self.uncount_budget(&old);
				self.count_budget(&range);
				// Its groups take the new budget where it stands.
				let span = self.unplace(key);
				self.ranks_as.remove(&key);
				self.ranges.insert(key, range);
				if let Some(span) = span {
					self.count(
						key,
						Span {
							budget: range.budget(),
							..span
						},
					);
				} else if self.pending.contains(&key) || self.reaching.contains(&key) {
					self.provisional(key, 1);
				}
				continue;
			}
			self.retire(key);
			self.ranges.insert(key, range);
			if let Some(changed) = &mut self.changed {
				changed.insert(key);
			}
			self.count_budget(&range);
			if range.join().is_some() || matches!(range.start, Start::Time(_)) {
				let join = joining(key);
				if range.join().is_some() || matches!(join, Joining::At(_)) {
					self.joining.insert(key, join);
				}
			}
			if !range.is_empty() {
				self.place_range(key, latest, holdings);
			}
		}
		self.covered = None;
	}

	/// Count a live join's budget among [`Self::budgets`], or a history range among
	/// [`Self::histories`].
	fn count_budget(&mut self, range: &Range) {
		if range.join().is_some() {
			*self.budgets.entry(range.budget()).or_default() += 1;
		} else if !range.is_empty() {
			self.histories += 1;
		}
	}

	/// Take back what [`Self::count_budget`] counted.
	fn uncount_budget(&mut self, range: &Range) {
		if range.join().is_none() {
			if !range.is_empty() {
				self.histories -= 1;
			}
			return;
		}
		let count = self.budgets.get_mut(&range.budget()).expect("a counted budget");
		*count -= 1;
		if *count == 0 {
			self.budgets.remove(&range.budget());
		}
	}

	/// How long each group stays worth delivering once superseded, as these ranges set it.
	pub fn budget(&self) -> Budget {
		let widest = match self.histories {
			0 => (self.budgets.last_key_value()).map_or(Duration::ZERO, |(budget, _)| *budget),
			_ => Duration::MAX,
		};
		let unplaced_uniform = (self.pending.iter().chain(&self.reaching))
			.filter_map(|key| self.ranges.get(key))
			.filter(|range| !range.is_empty())
			.all(|range| range.budget() == widest);
		if unplaced_uniform && self.layers.iter().all(|(budget, _)| *budget == widest) {
			return Budget::Uniform(widest);
		}
		let layers = self.layers.iter().map(|(budget, cover)| (*budget, cover.clone()));
		Budget::new(
			widest,
			layers.collect(),
			self.unplaced_budgets(|key| self.ranges.get(&key)),
		)
	}

	/// Each range not yet placed, as `range` of its key says, as the last group it may cover
	/// and its budget: a pending one may cover any up to its end, since every group is in
	/// range meanwhile, and a live join still reaching may start at any.
	fn unplaced_budgets<'a>(&self, range: impl Fn(u64) -> Option<&'a Range>) -> Vec<(u64, Duration)> {
		(self.pending.iter().chain(&self.reaching))
			.filter_map(|key| range(*key))
			.filter(|range| !range.is_empty())
			.map(|range| (range.end.unwrap_or(u64::MAX), range.budget()))
			.collect()
	}

	/// The range keyed `key`, as given.
	pub fn range(&self, key: u64) -> Option<&Range> {
		self.ranges.get(&key)
	}

	/// Highest priority first, newest before oldest on a tie.
	#[cfg(feature = "async")]
	pub fn ranked(&self) -> impl Iterator<Item = (&Policy, &Ranked)> {
		self.ranked.iter().rev()
	}

	/// The policy group `key` goes out at: the first it is not `stale` under, judged by each
	/// one's budget, or the widest one's once past the rest. `None` when no range reads it.
	/// Asks `stale` only of a budget a later policy outlasts, since only that one can take over.
	#[cfg(feature = "async")]
	pub fn policy_at(&self, key: u64, mut stale: impl FnMut(Policy, Duration) -> bool) -> Option<Policy> {
		let mut read = (self.ranked()).filter_map(|(&policy, layer)| Some((policy, layer.at(key)?)));
		let mut top = read.next()?;
		for next in read {
			if next.1 <= top.1 {
				continue;
			}
			if !stale(top.0, top.1) {
				break;
			}
			top = next;
		}
		Some(top.0)
	}

	/// Changes whenever [`Self::ranked`] does.
	#[cfg(feature = "async")]
	pub fn rankings(&self) -> u64 {
		self.rankings
	}

	/// Give the range keyed `key` the policy of `asked`, leaving it placed or waiting as it is,
	/// and rank what it reads by the budget of `asked`: a front's reader places a live join
	/// where a copy resolved it, as a time start, which keeps no `max`.
	pub fn rank_as(&mut self, key: u64, asked: &Range) {
		let Some(&range) = self.ranges.get(&key) else {
			return;
		};
		if self.ranks(key) == (asked.policy(), asked.budget()) {
			return;
		}
		let run = match self.pending.contains(&key) || self.reaching.contains(&key) {
			true => Some(0..=range.end.unwrap_or(u64::MAX)),
			false => self.spans.get(&key).and_then(|span| span.groups.clone()),
		};
		if let Some(run) = &run {
			self.rank(key, run.clone(), -1);
		}
		self.ranges.insert(key, range.with_policy(asked.policy()));
		self.ranks_as.insert(key, asked.budget());
		if let Some(run) = run {
			self.rank(key, run, 1);
		}
	}

	/// The policy and budget the range keyed `key` ranks by.
	fn ranks(&self, key: u64) -> (Policy, Duration) {
		let range = &self.ranges[&key];
		let budget = self.ranks_as.get(&key).copied();
		(range.policy(), budget.unwrap_or_else(|| range.budget()))
	}

	fn provisional(&mut self, key: u64, delta: i64) {
		self.rank(key, 0..=self.ranges[&key].end.unwrap_or(u64::MAX), delta);
	}

	fn rank(&mut self, key: u64, run: ops::RangeInclusive<u64>, delta: i64) {
		self.rankings = self.rankings.wrapping_add(1);
		let (policy, budget) = self.ranks(key);
		let layer = self.ranked.entry(policy).or_default();
		layer.change(run, budget, delta);
		if layer.history.is_empty() && layer.blocks.is_empty() {
			self.ranked.remove(&policy);
		}
	}

	/// Each range, the policy and budget it ranks by, and the groups it reads, as
	/// [`Self::coverage`] counts them: a placed span's run, or every group up to its end for a
	/// range not placed yet.
	#[cfg(all(test, feature = "async"))]
	pub fn reads(&self) -> impl Iterator<Item = (&Range, (Policy, Duration), ops::RangeInclusive<u64>)> + '_ {
		let placed = (self.spans.iter())
			.filter_map(|(id, span)| Some((self.ranges.get(id)?, self.ranks(*id), span.groups.clone()?)));
		let unplaced = (self.pending.iter().chain(&self.reaching)).filter_map(|id| {
			let range = self.ranges.get(id).filter(|range| !range.is_empty())?;
			Some((range, self.ranks(*id), 0..=range.end.unwrap_or(u64::MAX)))
		});
		placed.chain(unplaced)
	}

	/// Whether group `key` is read through ranges that end alone: the window ends, or every placed
	/// span reading it does. A range not placed yet reads nothing until it is, so it neither
	/// counts nor exempts.
	pub fn reads_bounded(&self, key: u64) -> bool {
		if self.end().is_some() {
			return true;
		}
		let mut covered = false;
		for span in self.spans.values() {
			if span.groups.as_ref().is_some_and(|groups| groups.contains(&key)) {
				if span.end.is_none() {
					return false;
				}
				covered = true;
			}
		}
		covered
	}

	/// Look up each requested range once for all streaming groups. A pending join
	/// provisionally covers everything through its end until its placement arrives.
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub fn coverage<'a>(
		&self,
		ids: impl Iterator<Item = u64>,
		range: impl Fn(u64) -> Option<&'a Range>,
		mut visit: impl FnMut(u64, Option<ops::RangeInclusive<u64>>, bool),
	) {
		for id in ids {
			let pending = self.pending.contains(&id) || self.reaching.contains(&id);
			let span = self.spans.get(&id);
			let groups = if pending {
				range(id)
					.filter(|range| !range.is_empty())
					.map(|range| 0..=range.end.unwrap_or(u64::MAX))
			} else {
				span.and_then(|span| span.groups.clone())
			};
			// A join can also resolve through the archive. Keep its actual reads
			// (none during a lookup) until the containing group is known.
			let unresolved = pending || span.is_some_and(|span| !matches!(span.resolution, Resolution::Placed));
			visit(id, groups, unresolved);
		}
	}

	/// Changes whenever a span is placed or placed anew, by an edit or as what it waited on
	/// arrives, so it changes whenever [`Self::coverage`] may report other groups.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub fn revision(&self) -> u64 {
		self.revision
	}

	/// Drain placement changes for this window's subscriber. A fresh window has no baseline.
	/// Only the owner (a publisher or the parent reader of a copy) drains these IDs.
	pub fn take_changes(&mut self) -> Option<BTreeSet<u64>> {
		self.changed.replace(BTreeSet::new())
	}

	/// Take `next`'s ranges and placements in place of these, moving [`Self::revision`] on
	/// from this window's rather than restarting it.
	pub fn replace(&mut self, next: Window) {
		let (revision, rankings) = (self.revision, self.rankings);
		*self = next;
		self.revision = self.revision.wrapping_add(revision).wrapping_add(1);
		self.rankings = self.rankings.wrapping_add(rankings).wrapping_add(1);
	}

	/// [`Self::budget`] with each range's staleness taken from `ranges`, by key, rather than
	/// from the range it was placed as: a front's reader places a live join where a copy
	/// resolved it, as a time start, and the join's groups still go stale past its `max`.
	pub fn budget_of(&self, ranges: &BTreeMap<u64, Range>) -> Budget {
		let widest = widest(ranges.values());
		if ranges.values().all(|range| range.budget() == widest) {
			return Budget::Uniform(widest);
		}
		let mut layers: BTreeMap<Duration, Cover> = BTreeMap::new();
		for (key, span) in self.spans.iter() {
			if let (Some(run), Some(range)) = (&span.layer, ranges.get(key)) {
				layers.entry(range.budget()).or_default().add(run.clone(), 1);
			}
		}
		Budget::new(
			widest,
			layers.into_iter().collect(),
			self.unplaced_budgets(|key| ranges.get(&key)),
		)
	}

	/// Take out the range keyed `key`, if any.
	fn retire(&mut self, key: u64) {
		let Some(&range) = self.ranges.get(&key) else {
			return;
		};
		self.uncount_budget(&range);
		if let Some(changed) = &mut self.changed {
			changed.remove(&key);
		}
		self.unplace(key);
		self.ranks_as.remove(&key);
		self.ranges.remove(&key);
		self.pending.remove(&key);
		self.reaching.remove(&key);
		self.joining.remove(&key);
	}

	/// Remove the old placement before replacing its range or policy.
	fn unplace(&mut self, key: u64) -> Option<Span> {
		let span = self.spans.remove(&key);
		if let Some(span) = &span {
			self.uncount(key, span);
		} else if self.pending.contains(&key) || self.reaching.contains(&key) {
			self.provisional(key, -1);
		}
		span
	}

	/// Whether nothing is left to resolve as groups arrive.
	pub fn is_settled(&self) -> bool {
		self.pending.is_empty() && self.looking.is_empty() && !self.unplaced()
	}

	/// Whether a live join still waits on a first group.
	pub fn is_pending(&self) -> bool {
		!self.pending.is_empty()
	}

	/// The time starts still waiting on the groups held: what a received copy asks its
	/// upstream to place.
	pub fn asks(&self) -> impl Iterator<Item = u64> + '_ {
		let mut last = None;
		self.waiting
			.iter()
			.filter_map(move |&(time, _)| (last.replace(time) != Some(time)).then_some(time))
	}

	/// The live joins still waiting on an answer, with their lag, end, budget, and the join
	/// tick each was added at: what a received copy asks its upstream to place.
	pub fn joins(&self) -> impl Iterator<Item = (Option<Duration>, Option<u64>, Duration, u64)> + '_ {
		self.reaching.iter().filter_map(|key| {
			let range = self.ranges.get(key)?;
			let since = match self.joining.get(key) {
				Some(Joining::Since(since)) => *since,
				_ => 0,
			};
			let (min, end) = range.join()?;
			Some((min, join_end(end), range.budget(), since))
		})
	}

	/// Whether a live join's reach back waits on a group held starting, to measure the live
	/// edge by.
	pub fn is_reaching(&self) -> bool {
		!self.reaching.is_empty()
	}

	/// Whether a range placed so far stays open.
	pub fn is_open(&self) -> bool {
		self.groups.highest() == Some(u64::MAX)
	}

	/// Whether a time start still waits on the groups held to place it, where the group
	/// containing it may start above `floor`. One at or below the floor needs no placing: the
	/// floor already keeps out every group but one starting there, and serves the first group
	/// from it either way.
	pub fn is_waiting_above(&self, floor: u64) -> bool {
		self.waiting.last().is_some_and(|&(time, _)| time > floor)
	}

	/// The times in `times` of the time starts not yet resolved: waiting on the groups held,
	/// or on a lookup of the track's history. The group containing each starts at or before
	/// its time, so one at or past a read's floor and below a group may still land between
	/// them. Unsorted, and a time two spans share comes twice.
	pub fn unresolved_in<R: ops::RangeBounds<u64> + Clone + 'static>(
		&self,
		times: R,
	) -> impl Iterator<Item = u64> + '_ {
		let from = match times.start_bound() {
			ops::Bound::Included(&start) => start,
			ops::Bound::Excluded(&start) => start.saturating_add(1),
			ops::Bound::Unbounded => 0,
		};
		let looked = times.clone();
		let waiting =
			(self.waiting.range((from, 0)..).map(|&(time, _)| time)).take_while(move |time| times.contains(time));
		let looking =
			(self.looking.range((from, 0)..).map(|&(time, _)| time)).take_while(move |time| looked.contains(time));
		waiting.chain(looking)
	}

	/// Resolve what the groups now held settle: live joins once `latest` exists or an
	/// upstream answers, and time starts once a group arrives. Returns whether the groups in
	/// range moved.
	pub fn settle(&mut self, latest: Option<u64>, holdings: &impl Holdings) -> bool {
		if self.is_pending() {
			if latest.is_none() {
				return false;
			}
			// Every range places again, as when first resolved: the first group arrives once per
			// track.
			self.place(latest, holdings);
			self.covered = None;
			return !self.is_pending();
		}
		let mut moved = false;
		if !self.reaching.is_empty() {
			let placed = self.spans.len();
			for key in std::mem::take(&mut self.reaching) {
				self.provisional(key, -1);
				self.place_range(key, latest, holdings);
			}
			moved = self.spans.len() > placed;
		}
		moved |= !self.waiting.is_empty() && self.start_waiting(holdings);
		if moved {
			self.covered = None;
		}
		moved
	}

	/// Start the spans whose time start waits on a group, once one arrived, or once nothing
	/// can arrive any more. Only the times the holdings may now place are tried, so a change
	/// placing one of them costs that one, not every span still waiting. Returns whether any
	/// started.
	fn start_waiting(&mut self, holdings: &impl Holdings) -> bool {
		let complete = holdings.complete();
		let unplaced = holdings.unplaced().filter(|_| !complete);
		let tried: Vec<(u64, u64)> = match unplaced {
			Some(unplaced) if self.waited == Some(unplaced.mark) => outside(&unplaced.runs)
				.flat_map(|gap| self.waiting.range((*gap.start(), 0)..=(*gap.end(), u64::MAX)))
				.copied()
				.collect(),
			_ => {
				self.waited = unplaced.map(|unplaced| unplaced.mark);
				self.waiting.iter().copied().collect()
			}
		};
		let mut started = false;
		for (time, key) in tried {
			let (start, floored) = match holdings.containing(time, self.ranges[&key].budget()) {
				Containing::At(start) => (start, true),
				// The group holding it is older than any held, or nothing can arrive.
				Containing::Before => (0, false),
				Containing::Unknown if complete => (0, false),
				Containing::Unknown => continue,
			};
			started = true;
			self.start_span(key, time, start, floored, holdings);
		}
		started
	}

	/// Start the span keyed `key`, whose time start `time` waited, at `start`: looked up
	/// where the groups held can't place it, as when first resolved, and otherwise reading
	/// its groups.
	fn start_span(&mut self, key: u64, time: u64, start: u64, floored: bool, holdings: &impl Holdings) {
		let mut span = self.spans.remove(&key).expect("a waiting span");
		self.uncount(key, &span);
		(span.start, span.floored) = (start, floored);
		span.resolution = unresolved(time, start, floored, holdings)
			.filter(|_| span.asks)
			.map_or(Resolution::Placed, |floor| Resolution::Looking(Looking { time, floor }));
		self.count(key, span);
	}

	/// The ranges by key, and how each live join among them is placed, as given.
	pub fn ranges(&self) -> (&BTreeMap<u64, Range>, &BTreeMap<u64, Joining>) {
		(&self.ranges, &self.joining)
	}

	/// Whether group `key` is in range. Everything is while a live join waits on a first group.
	pub fn contains(&self, key: u64) -> bool {
		self.is_pending() || self.groups.contains(key)
	}

	/// Whether a range placed so far holds group `key`: unlike [`Self::contains`], not every
	/// group while a live join waits on a first group.
	pub fn holds(&self, key: u64) -> bool {
		self.groups.contains(key)
	}

	/// The lowest group in range, `None` while an anchor waits, a time start's lookup included:
	/// it may resolve to a group below every one in range. Nothing in range floors nowhere:
	/// group 0.
	pub fn floor(&self) -> Option<u64> {
		match self.is_pending() || self.unplaced() || !self.looking.is_empty() {
			true => None,
			false => Some(self.groups.lowest().unwrap_or(0)),
		}
	}

	/// The lowest group the ranges name, `None` while one reaches back to the oldest group
	/// or an anchor waits.
	pub fn start(&self) -> Option<u64> {
		match self.is_pending() || !self.reaching.is_empty() || self.unnamed > 0 {
			true => None,
			false => self.lowest_named(),
		}
	}

	/// The lowest group a range names, `None` when none does or an anchor waits.
	/// Unlike [`Self::start`], a range reaching back to the oldest group names nothing.
	pub fn named(&self) -> Option<u64> {
		match self.is_pending() || self.unplaced() {
			true => None,
			false => self.lowest_named(),
		}
	}

	fn lowest_named(&self) -> Option<u64> {
		self.named.first_key_value().map(|(start, _)| *start)
	}

	/// The range keyed `key` resolved: `None` for one whose start still waits, or still
	/// looking up its start, or that isn't held. One empty as given ends at or below its start.
	pub fn resolved_key(&self, key: u64) -> Option<Resolved> {
		let range = self.ranges.get(&key)?;
		if let (Start::Time(start), Some(_)) = (range.start, range.end)
			&& range.is_empty()
		{
			return Some(Resolved {
				start,
				end: Some(start),
				floored: true,
			});
		}
		let span = self
			.spans
			.get(&key)
			.filter(|span| matches!(span.resolution, Resolution::Placed))?;
		Some(Resolved {
			start: span.start,
			end: span.end,
			floored: span.floored,
		})
	}

	/// The range keyed `key` while its time start waits on the groups held to place it: that
	/// time, and the exclusive end it resolved to, `None` while it stays open.
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub fn waiting_key(&self, key: u64) -> Option<(u64, Option<u64>)> {
		let span = self.spans.get(&key)?;
		span.waits_on().map(|time| (time, span.end))
	}

	/// Each range resolved, in key order, as [`Self::resolved_key`] reads it.
	pub fn resolved(&self) -> Vec<Option<Resolved>> {
		self.ranges.keys().map(|key| self.resolved_key(*key)).collect()
	}

	/// Each range resolved, by key, leaving out those [`Self::resolved_key`] can't place.
	pub fn resolved_by_key(&self) -> BTreeMap<u64, Resolved> {
		self.ranges
			.keys()
			.filter_map(|key| Some((*key, self.resolved_key(*key)?)))
			.collect()
	}

	/// The keys of the ranges not yet settled, which keep [`Self::is_settled`] false: waiting
	/// on a first group, on the groups held to place a start, or on a lookup. Costs those.
	pub fn unsettled(&self) -> BTreeSet<u64> {
		let mut keys = self.pending.clone();
		keys.extend(self.reaching.iter().copied());
		keys.extend(self.waiting.iter().map(|(_, key)| *key));
		keys.extend(self.looking.iter().map(|(_, key)| *key));
		keys
	}

	/// Whether a range not yet placed may still come to hold group `key`: placed, it starts at
	/// or below the group its time or live edge falls in, which may be `key` or one below. A
	/// time at or past `end`, where group `key` is known to end, falls in a later group, however
	/// far the range got placing it.
	pub fn may_hold(&self, key: u64, end: Option<u64>) -> bool {
		let before = |time: u64| end.is_none_or(|end| time < end);
		let reaches = |k: &u64| {
			self.ranges
				.get(k)
				.is_some_and(|range| range.end.is_none_or(|end| end >= key) && range.time().is_none_or(before))
		};
		self.pending.iter().chain(&self.reaching).any(reaches)
			|| (self.waiting.iter().chain(&self.looking)).any(|(time, k)| before(*time) && reaches(k))
	}

	/// Each time start that names no group yet, with its range's end: waiting on a first
	/// group, reaching back past every group held, waiting on one, or looking one up. Costs
	/// those, nothing once every time start names a group.
	pub fn unplaced_times(&self) -> impl Iterator<Item = (u64, Option<u64>)> + '_ {
		// One waiting, or looking up from the oldest group, is unfloored, so reached back.
		let looking = (self.looking.iter())
			.map(|(_, key)| *key)
			.filter(|key| self.spans[key].floored);
		(self.pending.iter().chain(&self.reached_back).copied())
			.chain(looking)
			.filter_map(|key| {
				let range = self.ranges[&key];
				Some((range.time()?, range.end))
			})
	}

	/// The exclusive end past every group in range, `None` when one stays open or an anchor
	/// waits.
	pub fn end(&self) -> Option<u64> {
		if !self.is_settled() {
			return None;
		}
		match self.groups.highest() {
			Some(last) => last.checked_add(1),
			None => Some(0),
		}
	}

	/// Whether `accounted` holds every group in range from `from` up to the exclusive `cap`,
	/// `false` while a range stays open (see [`Self::end`]).
	///
	/// The caller only grows `accounted` between checks, so each resumes at the first group
	/// the last found missing unless `from` fell below its floor: one made on every wake
	/// visits each accounted entry once over the subscription, not once per wake, even
	/// within one range. The last stop never passes its cap, so a wider one is checked past
	/// it anyway.
	pub fn covered_by(&mut self, from: u64, cap: Option<u64>, accounted: &impl Accounted) -> bool {
		let Some(end) = self.end() else {
			return false;
		};
		let end = cap.map_or(end, |cap| cap.min(end));
		let mut through = match self.covered {
			Some((floor, through)) if floor <= from => through.max(from),
			_ => from,
		};
		let covered = self.runs(through).take_while(|run| *run.start() < end).all(|run| {
			let run_end = run.end().checked_add(1).map_or(end, |next| next.min(end));
			match accounted.first_gap(&(*run.start()..run_end)) {
				None => {
					through = run_end;
					true
				}
				Some(gap) => {
					through = gap;
					false
				}
			}
		});
		self.covered = Some((from, through));
		covered
	}

	/// The groups in range from `from` on, lowest first.
	pub fn runs(&self, from: u64) -> impl Iterator<Item = ops::RangeInclusive<u64>> + '_ {
		self.from(&self.groups, from)
	}

	/// The groups the placed ranges name from `from` on, lowest first: unlike [`Self::runs`],
	/// a live join still waiting on a first group names none of them.
	pub fn placed(&self, from: u64) -> impl Iterator<Item = ops::RangeInclusive<u64>> + '_ {
		self.groups.runs(from)
	}

	/// The groups in range from `from` on that a miss may ask for, lowest first: all of
	/// them but those starting before a time start that fell before every group held.
	pub fn missable(&self, from: u64) -> impl Iterator<Item = ops::RangeInclusive<u64>> + '_ {
		self.from(&self.missable, from)
	}

	fn from<'a>(&'a self, groups: &'a Cover, from: u64) -> impl Iterator<Item = ops::RangeInclusive<u64>> + 'a {
		let all = self.is_pending().then_some(from..=u64::MAX);
		let runs = (!self.is_pending()).then(|| groups.runs(from));
		all.into_iter().chain(runs.into_iter().flatten())
	}

	/// The groups the ranges placed so far hold, as [`Self::holds`] judges, even while an anchor
	/// still waits.
	pub fn held(&self) -> &Cover {
		&self.groups
	}

	/// The groups in range, `None` while a live join waits on a first group and every group is.
	pub fn groups(&self) -> Option<&Cover> {
		(!self.is_pending()).then_some(&self.groups)
	}

	/// The groups this window may still read, including live joins waiting on an upstream
	/// answer (`reaching`), `None` when any unbounded join is pending or reaching.
	///
	/// Used by pacing admission so an arriving group is paced even if it lands before its
	/// `SUBSCRIBE_START` places the join.
	pub fn pacing_groups(&self) -> Option<Cover> {
		if self.is_pending() {
			return None;
		}
		if self.reaching.is_empty() {
			return Some(self.groups.clone());
		}
		let mut cover = self.groups.clone();
		for key in &self.reaching {
			let Some(range) = self.ranges.get(key).filter(|range| !range.is_empty()) else {
				continue;
			};
			let last = range.end?;
			cover.add(0..=last, 1);
		}
		Some(cover)
	}

	/// The groups a miss may ask for, as [`Self::groups`].
	pub fn missable_groups(&self) -> Option<&Cover> {
		(!self.is_pending()).then_some(&self.missable)
	}

	/// The first run of `range` that is in range.
	pub fn clip(&self, range: ops::Range<u64>) -> Option<ops::Range<u64>> {
		self.clip_in(range, &self.groups)
	}

	/// The first run of `range` in which a miss may ask for groups.
	pub fn clip_missable(&self, range: ops::Range<u64>) -> Option<ops::Range<u64>> {
		self.clip_in(range, &self.missable)
	}

	fn clip_in(&self, range: ops::Range<u64>, groups: &Cover) -> Option<ops::Range<u64>> {
		let last = range.end.checked_sub(1).filter(|last| *last >= range.start)?;
		if self.is_pending() {
			return Some(range);
		}
		let run = groups.first(range.start, last)?;
		let end = match run.end().checked_add(1) {
			Some(end) => end.min(range.end),
			None => range.end,
		};
		Some((*run.start()).max(range.start)..end)
	}

	/// The time starts still looked up, each with the oldest key the group containing it may
	/// start at: past every group held below the time, which holds it if the track's history
	/// has one.
	pub fn lookups(&self) -> impl Iterator<Item = (u64, u64)> + '_ {
		self.looking.iter().map(|(_, key)| {
			let looking = self.spans[key].lookup();
			(looking.time, looking.floor)
		})
	}

	/// Whether any span is still looking up `time`.
	pub fn looking_up(&self, time: u64) -> bool {
		self.looking.range((time, 0)..=(time, u64::MAX)).next().is_some()
	}

	/// A live group arrived while a lookup was out. Keep asking if an intervening gap
	/// could still hold a closer group.
	pub fn found_live(&mut self, time: u64, start: u64, holdings: &impl Holdings) -> bool {
		unresolved(time, start, true, holdings).is_none() && self.found(time, Found::Group(start), holdings)
	}

	/// The lookup of time start `time` answered: its spans start where the answer says,
	/// never where the groups held happen to. Left unanswered because no handler is left,
	/// they start where the groups held say, as with no handler at all, unless the cache since
	/// evicted the group their floor was past and a handler is back: then the history may
	/// hold the answer below that floor, so they look it up again from lower down. Each
	/// look-up again needs another eviction, so it ends. Returns whether the groups in range
	/// moved.
	pub fn found(&mut self, time: u64, found: Found, holdings: &impl Holdings) -> bool {
		let keys: Vec<u64> = self
			.looking
			.range((time, 0)..=(time, u64::MAX))
			.map(|(_, key)| *key)
			.collect();
		if keys.is_empty() {
			return false;
		}
		for key in keys {
			let mut span = self.spans.remove(&key).expect("a span looking up its start");
			self.uncount(key, &span);
			let asked = span.lookup().floor;
			(span.start, span.floored, span.resolution) = match found {
				Found::Group(group) => (group, true, Resolution::Placed),
				// A floor is one past where the groups held placed it, which then holds it; from 0,
				// no group starts at or before it, so the span reads from the time on.
				Found::Dropped { floor } => (floor.checked_sub(1).unwrap_or(time), true, Resolution::Placed),
				Found::Unanswered => match holdings.containing(time, self.ranges[&key].budget()) {
					Containing::At(start) => (start, true, Resolution::Placed),
					// Still nothing held to place it: wait on a group again, as with no handler.
					Containing::Unknown if !holdings.complete() => (0, false, Resolution::Waiting),
					_ => (0, false, Resolution::Placed),
				},
			};
			if let Found::Unanswered = found {
				let floor = match span.floored {
					true => unresolved(time, span.start, true, holdings),
					// Nothing held at or before the time any more, maybe nothing at all: the group
					// containing it may start anywhere below the floor asked.
					false => holdings.looks_up().then_some(0),
				};
				if let Some(floor) = floor.filter(|floor| *floor < asked) {
					span.resolution = Resolution::Looking(Looking { time, floor });
				}
			}
			self.count(key, span);
		}
		self.covered = None;
		true
	}

	/// Resolve every range again from scratch.
	fn place(&mut self, latest: Option<u64>, holdings: &impl Holdings) {
		// A live join still waiting keeps the answers it may take.
		self.changed = None;
		self.reaching.clear();
		self.spans = Default::default();
		self.pending.clear();
		self.looking.clear();
		self.waiting.clear();
		self.groups = Cover::default();
		self.missable = Cover::default();
		self.layers.clear();
		self.ranked.clear();
		self.rankings = self.rankings.wrapping_add(1);
		self.named.clear();
		self.unnamed = 0;
		self.reached_back.clear();
		let keys: Vec<u64> = self
			.ranges
			.iter()
			.filter(|(_, range)| !range.is_empty())
			.map(|(key, _)| *key)
			.collect();
		for key in keys {
			self.place_range(key, latest, holdings);
		}
		// Each span waiting was just tried against these holdings.
		self.waited = holdings.unplaced().map(|unplaced| unplaced.mark);
	}

	/// Resolve the non-empty range keyed `key` into a span, or note what it waits on.
	fn place_range(&mut self, key: u64, latest: Option<u64>, holdings: &impl Holdings) {
		let range = self.ranges[&key];
		let budget = range.budget();
		// Every end includes its group.
		let end = range.end.and_then(|end| end.checked_add(1));
		let (anchor, asks) = match range.start {
			// Exact group placement (lite-07 Position): never falls back to an earlier group.
			Start::Time(_) if let Some(Joining::At(group)) = self.joining.get(&key) => (Some(*group), false),
			Start::Time(time) => (Some(time), true),
			// The oldest group held.
			Start::Oldest => (None, false),
			// Placed already, where an earlier copy resolved it: its lag places nothing.
			Start::Live { .. } if let Some(Joining::At(group)) = self.joining.get(&key) => (Some(*group), false),
			// A hop whose copies place the join waits on them, as one with no group yet does.
			Start::Live { .. } if holdings.defers() => {
				self.pending.insert(key);
				self.provisional(key, 1);
				return;
			}
			// Placed already, where a copy resolved it: one left with no start reached back.
			Start::Live { .. } if !holdings.resolves() => (None, false),
			// Only its upstream's answer places it, whatever this hop holds: read none of the
			// groups held until it does.
			Start::Live { min, .. } if holdings.answers_joins() => {
				let since = match self.joining.get(&key) {
					Some(Joining::Since(since)) => *since,
					_ => 0,
				};
				// Nothing to deliver: a start past its end holds nothing.
				let past = range.end.and_then(|last| last.checked_add(1));
				match (holdings.join(min, join_end(range.end), budget, since), past) {
					(Join::Group(group) | Join::Time(group), _) | (Join::Empty, Some(group)) => (Some(group), false),
					(Join::Oldest, _) => (None, false),
					(Join::Empty | Join::Unknown, _) => {
						self.reaching.insert(key);
						self.provisional(key, 1);
						return;
					}
				}
			}
			Start::Live { min, max } => {
				let since = match self.joining.get(&key) {
					Some(Joining::Since(since)) => *since,
					_ => 0,
				};
				let until = join_end(range.end);
				// Its upstream's answer places it, whatever the groups held measure: nothing to
				// deliver starts it past its end, while an unbounded one measures.
				let answered = match holdings.answered_join(min, until, budget, since) {
					Some(Some(group)) => Some(group),
					Some(None) => range.end.and_then(|last| last.checked_add(1)),
					None => None,
				};
				match (answered, latest) {
					(Some(group), _) => (Some(group), false),
					// The newest group held is not the track's last: read none of them until its
					// upstream says which is, unless every group is wanted whatever it is.
					(None, _) if (min.is_some() || max.is_some()) && holdings.awaits_tail() => {
						self.reaching.insert(key);
						self.provisional(key, 1);
						return;
					}
					// Nothing to measure the live edge by yet: wait for the first group, reading
					// everything meanwhile.
					(None, None) => {
						self.pending.insert(key);
						self.provisional(key, 1);
						return;
					}
					// The latest group holds the live edge. One made before any group then starts at
					// the first, which was the latest when it was placed.
					(None, Some(latest)) if min == Some(Duration::ZERO) => (Some(latest), false),
					(None, Some(_)) => match holdings.join(min, until, budget, since) {
						Join::Time(time) => (Some(time), true),
						Join::Group(group) => (Some(group), false),
						Join::Oldest => (None, false),
						// Nothing to measure the live edge by yet: read none of the groups held until
						// it resolves.
						Join::Empty | Join::Unknown => {
							self.reaching.insert(key);
							self.provisional(key, 1);
							return;
						}
					},
				}
			}
		};
		// A group a join measured starts there; a time is placed among the groups held.
		let placed = match (anchor, asks) {
			(Some(group), false) => Placed::At(group, true),
			_ => start(anchor, latest, budget, holdings),
		};
		let (start, floored) = match placed {
			Placed::At(start, floored) => (start, floored),
			Placed::Pending => {
				self.pending.insert(key);
				self.provisional(key, 1);
				return;
			}
			// With a history handler the lookup alone places the start, even on an empty track.
			Placed::Waiting => {
				let resolution = anchor
					.filter(|_| asks && holdings.looks_up())
					.map_or(Resolution::Waiting, |time| {
						Resolution::Looking(Looking { time, floor: 0 })
					});
				self.count(key, Span::new(anchor, asks, 0, end, false, budget, resolution));
				return;
			}
		};
		// A time start the groups held can't place reads nothing until its lookup answers. A
		// group a join measured is held, or an upstream reported it, so it looks nothing up.
		let resolution = anchor
			.filter(|_| asks)
			.and_then(|time| unresolved(time, start, floored, holdings).map(|floor| Looking { time, floor }))
			.map_or(Resolution::Placed, Resolution::Looking);
		self.count(key, Span::new(anchor, asks, start, end, floored, budget, resolution));
	}

	/// Whether a time start or a join's reach back waits on the groups held to place it.
	fn unplaced(&self) -> bool {
		!self.waiting.is_empty() || !self.reaching.is_empty()
	}

	/// Hold `span` under `key`, counting the groups it reads and where it starts.
	fn count(&mut self, key: u64, mut span: Span) {
		self.revision = self.revision.wrapping_add(1);
		if let Some(changed) = &mut self.changed {
			changed.insert(key);
		}
		(span.groups, span.missable) = span.reads();
		span.layer = span.budgeted();
		if let Some(run) = &span.groups {
			self.groups.add(run.clone(), 1);
			self.rank(key, run.clone(), 1);
		}
		if let Some(run) = &span.layer {
			self.layers.entry(span.budget).or_default().add(run.clone(), 1);
		}
		if let Some(run) = &span.missable {
			self.missable.add(run.clone(), 1);
		}
		match span.floored {
			true => *self.named.entry(span.start).or_default() += 1,
			false => {
				self.unnamed += 1;
				if self.ranges[&key].time().is_some() {
					self.reached_back.insert(key);
				}
			}
		}
		if let Resolution::Looking(looking) = span.resolution {
			self.looking.insert((looking.time, key));
		}
		if let Some(time) = span.waits_on() {
			self.waiting.insert((time, key));
		}
		self.spans.insert(key, span);
	}

	/// Take back what [`Self::count`] counted for `span`, already out of [`Self::spans`].
	fn uncount(&mut self, key: u64, span: &Span) {
		if let Some(run) = &span.groups {
			self.groups.add(run.clone(), -1);
			self.rank(key, run.clone(), -1);
		}
		if let Some(run) = &span.layer {
			let layer = self.layers.get_mut(&span.budget).expect("a counted layer");
			layer.add(run.clone(), -1);
			if layer.is_empty() {
				self.layers.remove(&span.budget);
			}
		}
		if let Some(run) = &span.missable {
			self.missable.add(run.clone(), -1);
		}
		match span.floored {
			true => {
				let count = self.named.get_mut(&span.start).expect("a counted start");
				*count -= 1;
				if *count == 0 {
					self.named.remove(&span.start);
				}
			}
			false => {
				self.unnamed -= 1;
				self.reached_back.remove(&key);
			}
		}
		if let Resolution::Looking(looking) = span.resolution {
			self.looking.remove(&(looking.time, key));
		}
		if let Some(time) = span.waits_on() {
			self.waiting.remove(&(time, key));
		}
	}
}

impl Span {
	/// Only spans in the lookup index reach this path.
	fn lookup(&self) -> Looking {
		let Resolution::Looking(looking) = self.resolution else {
			unreachable!("a span indexed by lookup")
		};
		looking
	}

	/// The time start it waits on the groups held to place, if any.
	fn waits_on(&self) -> Option<u64> {
		self.anchor.filter(|_| matches!(self.resolution, Resolution::Waiting))
	}

	fn new(
		anchor: Option<u64>,
		asks: bool,
		start: u64,
		end: Option<u64>,
		floored: bool,
		budget: Duration,
		resolution: Resolution,
	) -> Self {
		Self {
			anchor,
			asks,
			start,
			end,
			floored,
			budget,
			resolution,
			groups: None,
			missable: None,
			layer: None,
		}
	}

	/// The groups its budget reaches: those it reads, or while it looks its start up, every
	/// group the answer may start it at through its end: any from the floor asked, or the
	/// group held just below it, which a lookup finding none from the floor places it at.
	/// Judged under a narrower range's budget meanwhile, one of them could be given up as
	/// stale before the answer places it.
	fn budgeted(&self) -> Option<ops::RangeInclusive<u64>> {
		let Resolution::Looking(looking) = self.resolution else {
			return self.groups.clone();
		};
		let last = self.end.map_or(Some(u64::MAX), |end| end.checked_sub(1))?;
		let first = looking.floor.saturating_sub(1);
		(first <= last).then_some(first..=last)
	}

	/// The groups it reads, and those of them a miss may ask for: from its start through its
	/// end once it knows where it starts, from its time while it waits on its time start, and
	/// none while it looks its start up.
	fn reads(&self) -> (Option<ops::RangeInclusive<u64>>, Option<ops::RangeInclusive<u64>>) {
		if matches!(self.resolution, Resolution::Looking(_)) {
			return (None, None);
		}
		let Some(last) = self.end.map_or(Some(u64::MAX), |end| end.checked_sub(1)) else {
			return (None, None);
		};
		// A span waiting on its time start reads from that time meanwhile, and may ask a miss
		// there, as one reaching back past every group held does: whichever group contains
		// it starts at or before it, so every group from there on is in range.
		if matches!(self.resolution, Resolution::Waiting) {
			return match self.anchor {
				Some(time) if time <= last => (Some(time..=last), Some(time..=last)),
				_ => (None, None),
			};
		}
		if last < self.start {
			return (None, None);
		}
		// A time start before every group held reaches back to the group containing it,
		// which is unknown here, so it asks no miss below its time: every key from there
		// on is in range, the key at the time itself being the containing group if it
		// exists.
		let reach = match (self.anchor, self.floored) {
			(Some(time), false) => time,
			_ => self.start,
		};
		(Some(self.start..=last), (reach <= last).then_some(reach..=last))
	}
}

/// The times outside `runs`, lowest first, as runs.
fn outside(runs: &[ops::RangeInclusive<u64>]) -> impl Iterator<Item = ops::RangeInclusive<u64>> + '_ {
	let mut from = Some(0);
	let mut runs = runs.iter().filter(|run| !run.is_empty());
	std::iter::from_fn(move || {
		loop {
			let at = from?;
			let Some(run) = runs.next() else {
				from = None;
				return Some(at..=u64::MAX);
			};
			from = run.end().checked_add(1).map(|next| next.max(at));
			if at < *run.start() {
				return Some(at..=*run.start() - 1);
			}
		}
	})
}

/// Where a range starts.
enum Placed {
	/// At this group, and whether it names that group rather than reaching back to the
	/// oldest one.
	At(u64, bool),
	/// A time start the groups held can't place yet. With a history handler it looks up
	/// from zero and reads nothing meanwhile. Otherwise it reads from its time.
	Waiting,
	/// Waiting on a latest group, reading everything meanwhile.
	Pending,
}

fn start(anchor: Option<u64>, latest: Option<u64>, budget: Duration, holdings: &impl Holdings) -> Placed {
	// No group has the reserved key, so a range from it that no group held reaches holds none.
	let oldest = |time| match time {
		u64::MAX => Placed::At(time, true),
		_ => Placed::At(0, false),
	};
	match anchor {
		// Nothing sits below group 0, so the oldest start needs no latest group.
		None => Placed::At(0, false),
		// No group starts before 0, so time 0 names group 0 whatever is held.
		Some(0) => Placed::At(0, true),
		Some(time) => match holdings.containing(time, budget) {
			Containing::At(start) => Placed::At(start, true),
			// The group holding it is older than any held, so reach back to the oldest.
			Containing::Before => oldest(time),
			// Before any group, which a hop that holds none (such as a reader following route
			// copies) leaves to the copies to resolve.
			Containing::Unknown if latest.is_none() && !holdings.resolves() => Placed::Pending,
			// Nothing can arrive any more, so nothing held reaches past it.
			Containing::Unknown if holdings.complete() => oldest(time),
			// Leave it to a lookup or a group. A copy can see the live edge before the
			// groups its publisher resolved the time to.
			Containing::Unknown => Placed::Waiting,
		},
	}
}

/// The oldest key a fill of the group containing time start `time`, resolved to `start`,
/// asks from, when the groups held can't tell which group contains it and a handler may: it
/// is before every group held, or a group the cache evicted may start after `start`, where the
/// groups held placed it, or at `start` itself when that is a whole group's End, and still at
/// or before `time`. Keys the producer skipped hold none.
fn unresolved(time: u64, start: u64, floored: bool, holdings: &impl Holdings) -> Option<u64> {
	if !holdings.looks_up() {
		return None;
	}
	if !floored {
		return holdings.next_start(0).map(|_| 0);
	}
	// Past a group held at the start, or one starting at the time, which contains it whatever
	// its End. A start below the time no group holds is a whole group's End, where a group the
	// cache let go may start and end before the time, so the search takes it in.
	let next = match holdings.next_start(start) == Some(start) || start >= time {
		true => start.checked_add(1)?,
		false => start,
	};
	let after = holdings.next_start(next)?;
	let gap = next..after.min(time.saturating_add(1));
	(!holdings.never_produced(gap)).then_some(next)
}

/// The end a live join is asked and answered under. One through the reserved group
/// `u64::MAX` reaches every group, so the wire carries it unbounded and its answer comes back so.
fn join_end(end: Option<u64>) -> Option<u64> {
	end.filter(|end| end.checked_add(1).is_some())
}

#[cfg(test)]
mod tests;

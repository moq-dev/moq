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

	/// How far back a live join ending at `end` reaches here, its `max` then giving up the
	/// groups it expires.
	fn reach(&self, end: Option<u64>) -> Reach {
		let _ = end;
		Reach::Held(None)
	}

	/// The time a live join starts at, `latest` being the latest group: `budget` behind the live
	/// edge, where a history handler can look it up. `None` for a join that reaches back as
	/// [`Self::reach`] says.
	fn cutoff(&self, latest: u64, budget: Duration) -> Option<u64> {
		let _ = (latest, budget);
		None
	}

	/// Whether an upstream has yet to say which group is the latest for a live join ending at
	/// `end`: no answer so far follows the live edge that far, or the track ended with its final
	/// group unknown here.
	fn awaits_latest(&self, end: Option<u64>) -> bool {
		let _ = end;
		false
	}

	/// Whether the producer declared every key in `keys` skipped, so no group starts there
	/// even in the history a handler serves.
	fn never_produced(&self, keys: ops::Range<u64>) -> bool {
		keys.is_empty()
	}

	/// Whether every key in `keys` is gone for good, skipped or dropped by whoever serves the
	/// history, so a live join has nothing to wait for there. A time start still asks: only a
	/// skip proves which group contains it.
	fn gone(&self, keys: ops::Range<u64>) -> bool {
		self.never_produced(keys)
	}
}

/// How far back a live join reaches, as [`Holdings::reach`] finds it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::model) enum Reach {
	/// To the oldest group this hop holds: from this key, below which its cache let go of every
	/// group, or as a range from the oldest group does where keys say nothing of that.
	Held(Option<u64>),
	/// To the group starting here, the oldest an upstream said it holds.
	Upstream(u64),
	/// Its upstream has yet to say.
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
	/// The group containing the time.
	Group(u64),
	/// The last group to start by the time ended whole here, at or before it, so the time lies in
	/// the pause past it. A time start starts there, and a live join at the time itself: its
	/// budget already gave that group up.
	Ended(u64),
	/// No group starts from `floor`, the oldest key the lookup asked from, through the time.
	Dropped { floor: u64 },
	/// Nothing answered: no handler was left to.
	Unanswered,
	/// The lookup was refused, or outlived the budget of the live joins waiting on it. Places
	/// those joins alone, by the groups held; a time start still has no answer.
	GaveUp,
}

impl Found {
	/// The answer of the group at `key`, the last to start by the time, a range from which starts
	/// at `start`: there, or at its End.
	pub fn from_start(key: u64, start: u64) -> Self {
		match start > key {
			true => Self::Ended(start),
			false => Self::Group(key),
		}
	}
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

	/// Add budgets for placed runs while retaining the fallback budget for uncovered groups.
	pub fn with_layers(self, additions: impl IntoIterator<Item = (Duration, Cover)>) -> Self {
		let (widest, mut layers, unplaced) = match self {
			Self::Uniform(widest) => (widest, Vec::new(), Vec::new()),
			Self::Varied(varied) => (varied.widest, varied.layers.clone(), varied.unplaced.clone()),
		};
		layers.extend(additions);
		Self::new(widest, layers, unplaced)
	}

	/// This budget, each group's no wider than `bound`.
	pub fn clamped(self, bound: Option<Duration>) -> Self {
		let Some(bound) = bound else {
			return self;
		};
		match self {
			Self::Uniform(budget) => Self::Uniform(budget.min(bound)),
			Self::Varied(varied) => {
				let widest = varied.widest.min(bound);
				if varied.widest <= bound && varied.layers.iter().all(|(budget, _)| *budget <= bound) {
					return Self::Varied(varied);
				}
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
	#[cfg(test)]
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
	/// The live joins waiting on a first group, by key. Everything is in range meanwhile.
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
	/// The live joins waiting on an upstream to say where they start, by key, which read nothing
	/// meanwhile: a group held is no reason to start at it.
	reaching: BTreeSet<u64>,
	/// The group each range already placed was placed at, by key: see
	/// [`Subscription::placed`](super::Subscription::placed).
	placed: BTreeMap<u64, u64>,
	/// Whether the ranges are a session's, whose live joins reach back to the oldest group: its
	/// peer reads their start as that, whatever `max` its later readers ask.
	session: bool,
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
	/// How many live joins look up their cutoff: see [`Looking::live`].
	joining: usize,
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
	/// The time it starts from, `None` when its range names none.
	anchor: Option<u64>,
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
	/// A live join gave up waiting for its history lookup and must not ask it again.
	GaveUp,
	/// Read from the requested time until a group places it.
	Waiting,
	/// Read nothing until the track's history answers, unless a live join looks it up.
	Looking(Looking),
}

/// A time start being looked up: its time, and the oldest key the group containing it may
/// start at, past every group held below it.
#[derive(Clone, Copy, Debug)]
struct Looking {
	time: u64,
	floor: u64,
	/// Whether a live join looks up its cutoff. It reads every group its budget leaves fresh
	/// meanwhile, so a slow lookup holds back no live group, nor one arriving below the cutoff
	/// that covers it.
	live: bool,
}

impl Window {
	/// Resolve `ranges`, keyed by position, `latest` being the latest group.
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
		Self::keyed_placed(ranges, |_| None, false, latest, holdings)
	}

	/// [`Self::keyed`], each range starting at the group `placed` of its key gives, if any, and
	/// whether they are a `session`'s.
	pub fn keyed_placed(
		ranges: impl IntoIterator<Item = (u64, Range)>,
		placed: impl Fn(u64) -> Option<u64>,
		session: bool,
		latest: Option<u64>,
		holdings: &impl Holdings,
	) -> Self {
		let ranges: BTreeMap<u64, Range> = ranges.into_iter().collect();
		let placed = (ranges.iter())
			.filter(|(_, range)| range.start != Start::Oldest)
			.filter_map(|(&key, _)| Some((key, placed(key)?)))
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
			placed,
			session,
			groups: Cover::default(),
			missable: Cover::default(),
			covered: None,
			named: BTreeMap::new(),
			unnamed: 0,
			joining: 0,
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
	/// with only its policy changed. One at the latest group alone that widens is replaced: it
	/// now reaches the groups below. Costs the ranges edited, never the rest.
	pub fn edit(
		&mut self,
		retired: impl IntoIterator<Item = u64>,
		added: &[(u64, Range)],
		latest: Option<u64>,
		holdings: &impl Holdings,
	) {
		self.edit_placed(retired, added, |_| None, latest, holdings);
	}

	/// [`Self::edit`], each range starting at the group `placed` of its key gives, if any. One
	/// already held is retuned only when it is placed as it was.
	pub fn edit_placed(
		&mut self,
		retired: impl IntoIterator<Item = u64>,
		added: &[(u64, Range)],
		placed: impl Fn(u64) -> Option<u64>,
		latest: Option<u64>,
		holdings: &impl Holdings,
	) {
		let retuned: BTreeSet<u64> = (added.iter())
			.filter(|(key, range)| {
				let at = placed(*key);
				let kept = |old: &Range| match range.is_live() {
					// Placed already, or reaching at least as far back as it now does.
					true => at.is_some() || !old.is_latest() || range.is_latest(),
					false => old != range,
				};
				(self.ranges.get(key)).is_some_and(|old| old.retunes(range) && kept(old))
					&& self.placed.get(key).copied() == at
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
			if range.start != Start::Oldest
				&& let Some(group) = placed(key)
			{
				self.placed.insert(key, group);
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
		if range.is_live() {
			*self.budgets.entry(range.budget()).or_default() += 1;
		} else if !range.is_empty() {
			self.histories += 1;
		}
	}

	/// Take back what [`Self::count_budget`] counted.
	fn uncount_budget(&mut self, range: &Range) {
		if !range.is_live() {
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
		self.placed.remove(&key);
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

	/// The widest finite `max` among the live joins, `None` when no range gives a group up.
	pub fn live_budget(&self) -> Option<Duration> {
		(self.budgets.range(..Duration::MAX).next_back()).map(|(budget, _)| *budget)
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

	/// Whether a live join waits on an upstream to say where it starts.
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
		let look_up = !matches!(span.resolution, Resolution::GaveUp);
		(span.start, span.floored, span.resolution) = (start, floored, Resolution::Placed);
		let live = self.ranges[&key].is_live();
		if look_up && let Some(floor) = unresolved(time, start, floored, live, holdings) {
			span.look_up(time, floor, live);
		} else if live {
			span.pass_pause(time, holdings);
		}
		self.count(key, span);
	}

	/// The ranges by key, and the group each already placed was placed at, as given.
	pub fn ranges(&self) -> (&BTreeMap<u64, Range>, &BTreeMap<u64, u64>) {
		(&self.ranges, &self.placed)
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
		match self.is_pending() || self.unplaced() || self.joining > 0 {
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

	/// The widest budget among the live joins looking up `time`, `None` when none is.
	pub fn joining(&self, time: u64) -> Option<Duration> {
		(self.looking.range((time, 0)..=(time, u64::MAX)))
			.map(|(_, key)| &self.ranges[key])
			.filter(|range| range.is_live())
			.map(Range::budget)
			.max()
	}

	/// The last group to start by `time` is the one at `key`, whose span has yet to say whether it
	/// contains the time. Until it does, the live joins looking the time up read only what lands
	/// past it: it may have ended before their cutoff. Returns whether the groups in range moved.
	pub fn hold_back(&mut self, time: u64, key: u64) -> bool {
		let joins: Vec<u64> = (self.looking.range((time, 0)..=(time, u64::MAX)))
			.map(|(_, join)| *join)
			.filter(|join| self.ranges[join].is_live())
			.collect();
		for &join in &joins {
			let mut span = self.spans.remove(&join).expect("a span looking up its start");
			self.uncount(join, &span);
			span.start = key.saturating_add(1);
			self.count(join, span);
		}
		if joins.is_empty() {
			return false;
		}
		self.covered = None;
		true
	}

	/// Whether the groups held, filled ones included, and the keys gone now tell where the live
	/// joins looking up `time` start, so they need no answer.
	pub fn joined(&self, time: u64, holdings: &impl Holdings) -> bool {
		let (start, floored) = match holdings.containing(time, self.budget().widest()) {
			Containing::At(start) => (start, true),
			Containing::Before => (0, false),
			Containing::Unknown => return false,
		};
		unresolved(time, start, floored, true, holdings).is_none()
	}

	/// A live group arrived at `key` while a lookup was out, a range from `time` starting at
	/// `start`. Keep asking if an intervening gap could still hold a closer group.
	pub fn found_live(&mut self, time: u64, key: u64, start: u64, holdings: &impl Holdings) -> bool {
		unresolved(time, start, true, false, holdings).is_none()
			&& self.found(time, Found::from_start(key, start), holdings)
	}

	/// The lookup of time start `time` answered: its spans start where the answer says,
	/// never where the groups held happen to. Left unanswered because no handler is left,
	/// they start where the groups held say, as with no handler at all, unless the cache since
	/// evicted the group their floor was past and a handler is back: then the history may
	/// hold the answer below that floor, so they look it up again from lower down. Each
	/// look-up again needs another eviction, so it ends. Given up, its live joins start where
	/// the groups held say too, and it looks up nothing again. Returns whether the groups in
	/// range moved.
	pub fn found(&mut self, time: u64, found: Found, holdings: &impl Holdings) -> bool {
		let keys: Vec<u64> = self
			.looking
			.range((time, 0)..=(time, u64::MAX))
			.map(|(_, key)| *key)
			.filter(|key| found != Found::GaveUp || self.ranges[key].is_live())
			.collect();
		if keys.is_empty() {
			return false;
		}
		for key in keys {
			let mut span = self.spans.remove(&key).expect("a span looking up its start");
			self.uncount(key, &span);
			let Looking { floor: asked, live, .. } = span.lookup();
			(span.start, span.floored, span.resolution) = match found {
				Found::Group(group) => (group, true, Resolution::Placed),
				Found::Ended(end) if live => {
					// One the feed brought since the answer may contain the time.
					let start = match holdings.containing(time, self.ranges[&key].budget()) {
						Containing::At(start) if start > end && holdings.next_start(start) == Some(start) => start,
						_ => time,
					};
					(start, true, Resolution::Placed)
				}
				Found::Ended(end) => (end, true, Resolution::Placed),
				// A floor is one past where the groups held placed it, which then holds it; from 0,
				// no group starts at or before it, so the span reads from the time on.
				Found::Dropped { floor } => (floor.checked_sub(1).unwrap_or(time), true, Resolution::Placed),
				Found::Unanswered | Found::GaveUp => match holdings.containing(time, self.ranges[&key].budget()) {
					Containing::At(start) => (start, true, Resolution::Placed),
					// Still nothing held to place it: wait on a group again, as with no handler.
					Containing::Unknown if !holdings.complete() => (
						0,
						false,
						matches!(found, Found::GaveUp if live)
							.then_some(Resolution::GaveUp)
							.unwrap_or(Resolution::Waiting),
					),
					_ => (0, false, Resolution::Placed),
				},
			};
			if let Found::Unanswered = found {
				let floor = match span.floored {
					true => unresolved(time, span.start, true, live, holdings),
					// Nothing held at or before the time any more, maybe nothing at all: the group
					// containing it may start anywhere below the floor asked.
					false => holdings.looks_up().then_some(0),
				};
				if let Some(floor) = floor.filter(|floor| *floor < asked) {
					span.look_up(time, floor, live);
				}
			}
			if live && matches!(found, Found::Unanswered | Found::GaveUp) {
				span.pass_pause(time, holdings);
			}
			self.count(key, span);
		}
		self.covered = None;
		true
	}

	/// Resolve every range again from scratch.
	fn place(&mut self, latest: Option<u64>, holdings: &impl Holdings) {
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
		self.joining = 0;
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
		// Placed already where an earlier copy resolved it, or at an exact group (lite-07
		// Position): never an earlier group.
		let group = self.placed.get(&key).copied();
		// A live join past the latest group alone starts from a time too, where a handler can
		// look one up, rather than read the whole history to give most of it up.
		let anchor = match range.start {
			_ if group.is_some() => None,
			Start::Live { .. } if self.session || range.is_latest() => None,
			Start::Live { .. } => latest.and_then(|latest| holdings.cutoff(latest, budget)),
			_ => range.time(),
		};
		let placed = match (group, anchor, range.start) {
			(Some(group), ..) => Placed::At(group, true),
			(None, Some(time), _) => start(time, latest, budget, holdings),
			(None, None, Start::Live { .. }) => live(&range, latest, holdings),
			// Nothing sits below group 0, so the oldest start needs no latest group.
			(None, None, _) => Placed::At(0, false),
		};
		let (start, floored) = match placed {
			Placed::At(start, floored) => (start, floored),
			Placed::Pending => {
				self.pending.insert(key);
				self.provisional(key, 1);
				return;
			}
			Placed::Reaching => {
				self.reaching.insert(key);
				self.provisional(key, 1);
				return;
			}
			// With a history handler the lookup alone places the start, even on an empty track.
			Placed::Waiting => {
				let mut span = Span::new(anchor, 0, end, false, budget, Resolution::Waiting);
				if let Some(time) = anchor.filter(|_| holdings.looks_up()) {
					span.look_up(time, 0, range.is_live());
				}
				self.count(key, span);
				return;
			}
		};
		let mut span = Span::new(anchor, start, end, floored, budget, Resolution::Placed);
		// A time start the groups held can't place reads nothing until its lookup answers.
		if let Some(time) = anchor {
			let live = range.is_live();
			if let Some(floor) = unresolved(time, start, floored, live, holdings) {
				span.look_up(time, floor, live);
			} else if live {
				span.pass_pause(time, holdings);
			}
		}
		self.count(key, span);
	}

	/// Whether a time start waits on the groups held, or a live join on an upstream, to place it.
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
			self.joining += usize::from(looking.live);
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
			self.joining -= usize::from(looking.live);
		}
		if let Some(time) = span.waits_on() {
			self.waiting.remove(&(time, key));
		}
	}
}

impl Span {
	/// Look up its start `time` from `floor`. A live join names no group meanwhile, as one
	/// waiting on a group doesn't.
	fn look_up(&mut self, time: u64, floor: u64, live: bool) {
		if live {
			(self.start, self.floored) = (0, false);
		}
		self.resolution = Resolution::Looking(Looking { time, floor, live });
	}

	/// Placed by the groups held in the pause past a whole group, a live join looking up `time`
	/// starts there once nothing can start in between: its budget already gave that group up.
	/// Until then it reads what lands in between, naming no group and asking no miss there.
	fn pass_pause(&mut self, time: u64, holdings: &impl Holdings) {
		// No group held starts at a whole one's End, or it would hold the time itself.
		if !self.floored
			|| !matches!(self.resolution, Resolution::Placed)
			|| self.start >= time
			|| holdings.next_start(self.start) == Some(self.start)
		{
			return;
		}
		match holdings.gone(self.start..time.saturating_add(1)) {
			true => self.start = time,
			false => self.floored = false,
		}
	}

	/// Only spans in the lookup index reach this path.
	fn lookup(&self) -> Looking {
		let Resolution::Looking(looking) = self.resolution else {
			unreachable!("a span indexed by lookup")
		};
		looking
	}

	/// The time start it waits on the groups held to place, if any.
	fn waits_on(&self) -> Option<u64> {
		self.anchor
			.filter(|_| matches!(self.resolution, Resolution::Waiting | Resolution::GaveUp))
	}

	fn new(
		anchor: Option<u64>,
		start: u64,
		end: Option<u64>,
		floored: bool,
		budget: Duration,
		resolution: Resolution,
	) -> Self {
		Self {
			anchor,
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
	/// stale before the answer places it. A live join reads down to 0 meanwhile, under no wider
	/// budget than its own.
	fn budgeted(&self) -> Option<ops::RangeInclusive<u64>> {
		let looking = match self.resolution {
			Resolution::Looking(looking) if !looking.live => looking,
			_ => return self.groups.clone(),
		};
		let last = self.end.map_or(Some(u64::MAX), |end| end.checked_sub(1))?;
		let first = looking.floor.saturating_sub(1);
		(first <= last).then_some(first..=last)
	}

	/// The groups it reads, and those of them a miss may ask for: from its start through its
	/// end once it knows where it starts, from its time while it waits on its time start, and
	/// none while it looks its start up, but for a live join, which reads any group its budget
	/// leaves fresh meanwhile, past one it [holds back](Window::hold_back), and asks a miss from
	/// its cutoff on.
	fn reads(&self) -> (Option<ops::RangeInclusive<u64>>, Option<ops::RangeInclusive<u64>>) {
		if matches!(self.resolution, Resolution::Looking(Looking { live: false, .. })) {
			return (None, None);
		}
		let Some(last) = self.end.map_or(Some(u64::MAX), |end| end.checked_sub(1)) else {
			return (None, None);
		};
		// A span waiting on its time start reads from that time meanwhile, and may ask a miss
		// there, as one reaching back past every group held does: whichever group contains
		// it starts at or before it, so every group from there on is in range.
		if matches!(self.resolution, Resolution::Waiting | Resolution::GaveUp) {
			return match self.anchor {
				Some(time) if time <= last => (Some(time..=last), Some(time..=last)),
				_ => (None, None),
			};
		}
		if last < self.start {
			return (None, None);
		}
		// A time start before every group held, or a live join looking its cutoff up, reaches back
		// to the group containing it, which is unknown here, so it asks no miss below its time:
		// every key from there on is in range, the key at the time itself being the containing
		// group if it exists.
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
	/// A live join waiting on an upstream, reading nothing meanwhile.
	Reaching,
}

/// Where the live join `range` starts: at the latest group when that alone is within its `max`,
/// and otherwise as far back as the track reaches, `max` giving up the groups it expires.
fn live(range: &Range, latest: Option<u64>, holdings: &impl Holdings) -> Placed {
	// A hop whose copies place the join waits on them, as one with no group yet does.
	if holdings.defers() {
		return Placed::Pending;
	}
	// Placed already, where a copy resolved it: one left with no start reached back.
	if !holdings.resolves() {
		return Placed::At(0, false);
	}
	// The latest group holds the live edge. A join made before any group starts at the first,
	// which was the latest when it was placed.
	let reach = match range.is_latest() {
		true => Reach::Held(latest),
		false => holdings.reach(range.end),
	};
	match reach {
		Reach::Upstream(oldest) => Placed::At(oldest, true),
		// Nothing says yet which group the rest are judged against, unless every one is wanted.
		_ if range.budget() < Duration::MAX && holdings.awaits_latest(range.end) => Placed::Reaching,
		Reach::Unknown => Placed::Reaching,
		// An ended copy without a group asks its upstream for the final one: none is coming.
		Reach::Held(_) if latest.is_none() && holdings.awaits_latest(range.end) => Placed::Reaching,
		Reach::Held(_) if latest.is_none() => Placed::Pending,
		Reach::Held(oldest) => Placed::At(oldest.unwrap_or(0), oldest.is_some()),
	}
}

/// Where a range starting at `time` starts.
fn start(time: u64, latest: Option<u64>, budget: Duration, holdings: &impl Holdings) -> Placed {
	// No group has the reserved key, so a range from it that no group held reaches holds none.
	let oldest = |time| match time {
		u64::MAX => Placed::At(time, true),
		_ => Placed::At(0, false),
	};
	match time {
		// No group starts before 0, so time 0 names group 0 whatever is held.
		0 => Placed::At(0, true),
		time => match holdings.containing(time, budget) {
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
/// or before `time`. Keys the producer skipped hold none, nor any gone for a `live` join.
fn unresolved(time: u64, start: u64, floored: bool, live: bool, holdings: &impl Holdings) -> Option<u64> {
	if !holdings.looks_up() {
		return None;
	}
	if !floored {
		if live && holdings.gone(0..time.saturating_add(1)) {
			return None;
		}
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
	let empty = match live {
		true => holdings.gone(gap),
		false => holdings.never_produced(gap),
	};
	(!empty).then_some(next)
}

#[cfg(test)]
mod tests;

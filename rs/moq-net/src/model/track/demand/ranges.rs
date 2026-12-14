//! The union of every subscriber's ranges, kept current per change rather than refolded.
//!
//! Ranges are counted apart by [`Policy`], since folding one into a range at another policy
//! would lose its priority or order. Within one policy, time ranges become signed boundaries
//! over group starts, +1 where one starts and -1 past where it ends, so a start is covered
//! while the running sum stays above zero. A start between groups stands for the group
//! containing it, which a range starting at or before it covers too, so spans merge as they
//! do over starts. A treap keeps each subtree's sum and lowest running sum, so a change
//! touches two boundaries and asks one range-minimum question, whatever else the audience
//! holds. Ranges with no time start can't be placed on that line and are counted by value
//! instead: live joins by lag and end under the largest `max` among them, since where a join
//! lands doesn't depend on it, and ranges from the oldest group under the furthest end, which
//! takes in the rest.
//!
//! Across policies a range is dropped only once ranges at policies
//! [covering](Policy::covers) its own cover its span. Check only the larger of
//! the old and new spans against higher policies. The same check handles a merge
//! on insertion and its inverse, a split on removal. Only a reader pays to fold.

use std::cell::OnceCell;
use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::hash::{BuildHasher, RandomState};

use std::time::Duration;

use super::super::{Order, Range, Start};
use super::{add, remove};
use crate::model::subscription::{Policy, max_of};

type Rank = (Reverse<i8>, Reverse<Order>);

/// Every subscriber's ranges, with the folded union materialized only on demand.
#[derive(Default)]
pub(super) struct Ranges {
	classes: BTreeMap<Rank, (Policy, Class)>,
	/// Build from the first edit: the retune that adds the third policy
	/// must not have to replay every range already held.
	times: Times,
	union: OnceCell<Vec<Range>>,
}

impl Ranges {
	/// Count `range`, returning whether the union changed.
	pub(super) fn add(&mut self, range: Range) -> bool {
		if range.is_empty() {
			return false;
		}
		let policy = range.policy();
		let rank = policy.rank();
		let top = self.classes.keys().next().is_none_or(|&first| first >= rank);
		let (_, class) = self.classes.entry(rank).or_insert_with(|| (policy, Class::default()));
		let moved = class.add(range);
		let shape = (moved && !top).then(|| class.extent(range));
		self.times.edit(range, Edit::Add);
		moved && self.visible(rank, shape)
	}

	/// Uncount `range`, returning whether the union changed.
	pub(super) fn remove(&mut self, range: Range) -> bool {
		if range.is_empty() {
			return false;
		}
		let rank = range.policy().rank();
		let top = self.classes.keys().next() == Some(&rank);
		let (_, class) = self.classes.get_mut(&rank).expect("a counted policy");
		// The old run can split into many pieces. Save its extent before the edit.
		let shape = (!top).then(|| class.extent(range));
		let moved = class.remove(range);
		if class.held == 0 {
			self.classes.remove(&rank);
		}
		self.times.edit(range, Edit::Remove);
		moved && self.visible(rank, shape)
	}

	/// The union in [`Range`] order.
	pub(super) fn union(&self) -> Vec<Range> {
		self.union.get_or_init(|| self.fold()).clone()
	}

	/// The highest-ranked policy across every counted range without materializing the union.
	pub(super) fn top_policy(&self) -> Option<Policy> {
		self.classes.first_key_value().map(|(_, (policy, _))| *policy)
	}

	/// A fold drops whole runs. If higher policies hide the larger run, they also
	/// hide every piece and nothing below can notice. Otherwise this policy's
	/// own output changes, whatever happens below it.
	fn visible(&mut self, rank: Rank, shape: Option<Shape>) -> bool {
		let mut above = self.classes.range(..rank);
		let covered = match shape {
			None => false,
			Some(Shape::Empty) => unreachable!(),
			Some(Shape::Open) => above.any(|(_, (_, class))| class.open > 0),
			Some(Shape::Oldest(end)) => {
				above.any(|(_, (_, class))| class.open > 0 || class.oldest.range(end..).next().is_some())
			}
			Some(Shape::Join(join, budget)) => above.any(|(_, (_, class))| {
				class.open > 0
					|| class
						.joins
						.get(&join)
						.is_some_and(|budgets| budgets.range(budget..).next().is_some())
			}),
			Some(Shape::Time(start, end)) => {
				above.any(|(_, (_, class))| class.open > 0)
					|| self.times.covered(rank, start, end.map_or(u64::MAX, |e| e - 1))
			}
		};
		if !covered {
			self.union.take();
		}
		!covered
	}

	/// Fold every policy's union, dropping a range that ranges at covering policies cover.
	fn fold(&self) -> Vec<Range> {
		let mut above = Above::default();
		let mut union = Vec::new();
		for (policy, class) in self.classes.values() {
			let spans = class.union();
			union.extend(
				(spans.iter())
					.filter(|range| !above.covers(range))
					.map(|range| range.with_policy(*policy)),
			);
			above.extend(spans);
		}
		union.sort_unstable();
		union
	}
}

/// What ranges at covering policies already ask, as a range of one policy is checked against
/// them: the same spans [`Class`] merges ranges into.
#[derive(Default)]
struct Above {
	/// Whether a range from the oldest group follows the live edge, covering everything.
	all: bool,
	/// The time spans, merged where they overlap or touch, as exclusive spans of starts by start.
	runs: BTreeMap<u64, Option<u64>>,
	/// The furthest end of a range from the oldest group.
	oldest: Option<u64>,
	/// Live joins by lag and end, under the widest budget.
	joins: BTreeMap<(Option<Duration>, Option<u64>), Duration>,
}

impl Above {
	fn covers(&self, range: &Range) -> bool {
		if self.all {
			return true;
		}
		match Shape::of(range) {
			Shape::Empty => true,
			Shape::Open => false,
			Shape::Time(start, end) => self.runs.range(..=start).next_back().is_some_and(|(_, run)| match run {
				None => true,
				Some(run) => end.is_some_and(|end| end <= *run),
			}),
			Shape::Join(join, budget) => self.joins.get(&join).is_some_and(|widest| *widest >= budget),
			Shape::Oldest(end) => self.oldest.is_some_and(|furthest| furthest >= end),
		}
	}

	/// Take in one policy's union.
	fn extend(&mut self, ranges: &[Range]) {
		for range in ranges {
			match Shape::of(range) {
				Shape::Empty => {}
				Shape::Open => self.all = true,
				Shape::Time(start, end) => self.span(start, end),
				Shape::Join(join, budget) => {
					let widest = self.joins.entry(join).or_default();
					*widest = (*widest).max(budget);
				}
				Shape::Oldest(end) => self.oldest = self.oldest.max(Some(end)),
			}
		}
	}

	/// Merge the exclusive span of starts `start..end` into [`Self::runs`].
	fn span(&mut self, mut start: u64, mut end: Option<u64>) {
		// One before it that reaches it takes it in.
		if let Some((&before, &reach)) = self.runs.range(..=start).next_back()
			&& reach.is_none_or(|reach| reach >= start)
		{
			start = before;
			end = end.zip(reach).map(|(end, reach)| end.max(reach));
		}
		// As does it each one starting inside it.
		while let Some((&next, &reach)) = self.runs.range(start..).next() {
			if end.is_some_and(|end| next > end) {
				break;
			}
			self.runs.remove(&next);
			end = end.zip(reach).map(|(end, reach)| end.max(reach));
		}
		self.runs.insert(start, end);
	}
}

/// The ranges of one policy, counted so that one change costs O(log n).
#[derive(Default)]
struct Class {
	/// How many non-empty ranges are counted.
	held: usize,
	/// Holders of a range from the oldest group following the live edge, which covers every
	/// other range.
	open: usize,
	/// Ranges with a time start, as spans of starts.
	time: Coverage,
	/// Ranges from the oldest group with an end, by end: the furthest takes in the rest.
	oldest: BTreeMap<u64, usize>,
	/// Live joins by lag and end, each with the budgets its holders ask under.
	joins: BTreeMap<(Option<Duration>, Option<u64>), BTreeMap<Duration, usize>>,
	/// The last union read, until a change moves it.
	union: OnceCell<Vec<Range>>,
}

/// How [`Ranges`] counts one range.
enum Shape {
	Empty,
	Open,
	/// A range with a time start, as the exclusive span of starts it covers.
	Time(u64, Option<u64>),
	/// A live join, by lag and end, and its budget.
	Join((Option<Duration>, Option<u64>), Duration),
	/// A range from the oldest group, by its end.
	Oldest(u64),
}

impl Shape {
	fn of(range: &Range) -> Self {
		match (range.start, range.end) {
			_ if range.is_empty() => Self::Empty,
			(Start::Oldest, None) => Self::Open,
			(Start::Time(start), None) => Self::Time(start, None),
			// An end at the last start covers every group, as an open one does.
			(Start::Time(start), Some(end)) => Self::Time(start, end.checked_add(1)),
			(Start::Live { min, .. }, end) => Self::Join((min, end), range.budget()),
			(Start::Oldest, Some(end)) => Self::Oldest(end),
		}
	}
}

impl Class {
	fn extent(&mut self, range: Range) -> Shape {
		if let Start::Time(start) = range.start {
			let (start, end) = self.time.run(start);
			Shape::Time(start, end)
		} else {
			Shape::of(&range)
		}
	}

	/// Count `range`, returning whether the union changed.
	fn add(&mut self, range: Range) -> bool {
		let hidden = self.open > 0;
		let changed = match Shape::of(&range) {
			Shape::Empty => return false,
			Shape::Open => {
				self.open += 1;
				self.open == 1
			}
			Shape::Time(start, end) => {
				let uncovered = self.time.min(start, end) == 0;
				self.time.add(start, end, 1);
				uncovered && !hidden
			}
			Shape::Join(join, budget) => {
				let budgets = self.joins.entry(join).or_default();
				let widest = budgets.last_key_value().map(|(widest, _)| *widest);
				add(budgets, budget);
				widest.is_none_or(|widest| budget > widest) && !hidden
			}
			Shape::Oldest(end) => {
				let furthest = self.oldest.last_key_value().map(|(furthest, _)| *furthest);
				add(&mut self.oldest, end);
				furthest.is_none_or(|furthest| end > furthest) && !hidden
			}
		};
		self.held += 1;
		if changed {
			self.union.take();
		}
		changed
	}

	/// Uncount `range`, returning whether the union changed.
	fn remove(&mut self, range: Range) -> bool {
		let hidden = |ranges: &Self| ranges.open > 0;
		let changed = match Shape::of(&range) {
			Shape::Empty => return false,
			Shape::Open => {
				self.open -= 1;
				self.open == 0
			}
			Shape::Time(start, end) => {
				self.time.add(start, end, -1);
				!hidden(self) && self.time.min(start, end) == 0
			}
			Shape::Join(join, budget) => {
				let budgets = self.joins.get_mut(&join).expect("registered join");
				let widest = budgets.last_key_value().map(|(widest, _)| *widest);
				remove(budgets, budget);
				let moved = budgets.last_key_value().map(|(widest, _)| *widest) != widest;
				if budgets.is_empty() {
					self.joins.remove(&join);
				}
				moved && !hidden(self)
			}
			Shape::Oldest(end) => {
				let furthest = self.oldest.last_key_value().map(|(furthest, _)| *furthest);
				remove(&mut self.oldest, end);
				self.oldest.last_key_value().map(|(furthest, _)| *furthest) != furthest && !hidden(self)
			}
		};
		self.held -= 1;
		if changed {
			self.union.take();
		}
		changed
	}

	/// The union at the default policy, in [`Range`] order, costing its own length rather
	/// than the audience's.
	fn union(&self) -> &[Range] {
		self.union.get_or_init(|| self.fold())
	}

	fn fold(&self) -> Vec<Range> {
		if self.open > 0 {
			return vec![Range::ALL];
		}
		let mut union: Vec<Range> = self
			.time
			.runs()
			.into_iter()
			.map(|(start, end)| Range {
				start: Start::Time(start),
				// A run past its start ends at or past one more.
				end: end.map(|end| end - 1),
				..Range::ALL
			})
			.collect();
		union.extend(self.oldest.last_key_value().map(|(&end, _)| Range {
			start: Start::Oldest,
			end: Some(end),
			..Range::ALL
		}));
		union.extend(self.joins.iter().filter_map(|(&(min, end), budgets)| {
			let budget = *budgets.last_key_value()?.0;
			Some(Range {
				start: Start::Live {
					min,
					max: max_of(budget),
				},
				end,
				..Range::ALL
			})
		}));
		union.sort_unstable();
		union
	}
}

/// A compressed radix tree. Each span is counted at the maximal aligned
/// intervals it contains. Only those intervals and branch points need nodes:
/// n isolated timestamps take 2n-1 nodes whatever their spacing.
#[derive(Default)]
struct Times(Option<Box<Interval>>);

struct Interval {
	first: u64,
	last: u64,
	here: BTreeMap<Rank, usize>,
	left: Times,
	right: Times,
	/// Worst winning rank across the entire interval, None if it has a gap.
	worst: Option<Rank>,
}

#[derive(Clone, Copy)]
enum Edit {
	Add,
	Remove,
}

impl Times {
	fn edit(&mut self, range: Range, edit: Edit) {
		if let Start::Time(start) = range.start {
			self.shift(range.policy().rank(), start, range.end.unwrap_or(u64::MAX), edit);
		}
	}

	fn shift(&mut self, rank: Rank, start: u64, end: u64, edit: Edit) {
		#[cfg(test)]
		tests::visit();
		if self.0.as_ref().is_none_or(|node| start < node.first || end > node.last) {
			// Insert the smallest aligned ancestor containing both spans.
			// A removed range already has every node at which it was counted.
			debug_assert!(matches!(edit, Edit::Add));
			let first = self.0.as_ref().map_or(start, |node| start.min(node.first));
			let last = self.0.as_ref().map_or(end, |node| end.max(node.last));
			let mask = u64::MAX.checked_shr((first ^ last).leading_zeros()).unwrap_or(0);
			let mut parent = Box::new(Interval {
				first: first & !mask,
				last: last | mask,
				here: BTreeMap::new(),
				left: Times::default(),
				right: Times::default(),
				worst: None,
			});
			if let Some(child) = self.0.take() {
				if child.first <= parent.first.midpoint(parent.last) {
					parent.left.0 = Some(child);
				} else {
					parent.right.0 = Some(child);
				}
			}
			self.0 = Some(parent);
		}
		let node = self.0.as_mut().expect("interval contains edit");
		let mid = node.first.midpoint(node.last);
		if start == node.first && end == node.last {
			match edit {
				Edit::Add => add(&mut node.here, rank),
				Edit::Remove => remove(&mut node.here, rank),
			};
		} else {
			if start <= mid {
				node.left.shift(rank, start, end.min(mid), edit);
			}
			if end > mid {
				node.right.shift(rank, start.max(mid + 1), end, edit);
			}
		}
		if node.here.is_empty() && (node.left.0.is_none() || node.right.0.is_none()) {
			self.0 = node.left.0.take().or_else(|| node.right.0.take());
			return;
		}
		// A compressed child may leave a gap before or after its own span.
		let across = node
			.left
			.whole(node.first, mid)
			.zip(node.right.whole(mid.saturating_add(1), node.last))
			.map(|(left, right)| left.max(right));
		node.worst = node.here.keys().next().copied().into_iter().chain(across).min();
	}

	fn whole(&self, first: u64, last: u64) -> Option<Rank> {
		let node = self.0.as_ref()?;
		(node.first == first && node.last == last)
			.then_some(node.worst)
			.flatten()
	}

	fn covered(&self, rank: Rank, start: u64, end: u64) -> bool {
		#[cfg(test)]
		tests::visit();
		let Some(node) = &self.0 else { return false };
		if start < node.first || end > node.last {
			return false;
		}
		if node.worst.is_some_and(|worst| worst < rank) {
			return true;
		}
		if start == node.first && end == node.last {
			return false;
		}
		let mid = node.first.midpoint(node.last);
		(start > mid || node.left.covered(rank, start, end.min(mid)))
			&& (end <= mid || node.right.covered(rank, start.max(mid + 1), end))
	}
}

/// Signed boundary counts over group starts: the coverage of the time ranges.
#[derive(Default)]
struct Coverage {
	root: Link,
	priorities: RandomState,
}

type Link = Option<Box<Node>>;

struct Node {
	key: u64,
	/// Ranges starting here, minus ranges ending here. Never zero.
	delta: i64,
	priority: u64,
	/// The sum of every delta in this subtree.
	sum: i64,
	/// The lowest running sum at any key of this subtree, counted from its first key.
	low: i64,
	left: Link,
	right: Link,
}

impl Coverage {
	/// Maximal run containing a covered start. Find the last transition out
	/// of zero on the left and the first return to zero on the right.
	fn run(&mut self, start: u64) -> (u64, Option<u64>) {
		let (through, rest) = split(self.root.take(), &start, true);
		let mut offset = 0;
		let mut cursor = &through;
		let mut first = None;
		while let Some(node) = cursor {
			#[cfg(test)]
			tests::visit();
			let before = offset + sum(&node.left);
			let at = before + node.delta;
			if at == 0 || at.saturating_add(low(&node.right)) == 0 {
				cursor = &node.right;
				offset = at;
			} else if before == 0 {
				first = Some(node.key);
				break;
			} else {
				cursor = &node.left;
			}
		}
		let mut offset = sum(&through);
		let mut cursor = &rest;
		let mut end = None;
		while let Some(node) = cursor {
			#[cfg(test)]
			tests::visit();
			if offset.saturating_add(low(&node.left)) == 0 {
				cursor = &node.left;
			} else {
				offset += sum(&node.left) + node.delta;
				if offset == 0 {
					end = Some(node.key);
					break;
				}
				cursor = &node.right;
			}
		}
		self.root = merge(through, rest);
		(first.expect("a covered start"), end)
	}

	/// Count `delta` more ranges over `start..end`, open when `end` is `None`.
	fn add(&mut self, start: u64, end: Option<u64>, delta: i64) {
		self.shift(start, delta);
		if let Some(end) = end {
			self.shift(end, -delta);
		}
	}

	fn shift(&mut self, key: u64, delta: i64) {
		let (below, rest) = split(self.root.take(), &key, false);
		let (at, above) = split(rest, &key, true);
		let delta = at.map_or(0, |node| node.delta) + delta;
		let at = (delta != 0).then(|| Node::new(key, delta, self.priorities.hash_one(key)));
		self.root = merge(merge(below, at), above);
	}

	/// The fewest ranges covering any group in `start..end`.
	fn min(&mut self, start: u64, end: Option<u64>) -> i64 {
		let (through, rest) = split(self.root.take(), &start, true);
		let (inside, above) = match end {
			Some(end) => split(rest, &end, false),
			None => (rest, None),
		};
		let at = sum(&through);
		let min = at.min(at.saturating_add(low(&inside)));
		self.root = merge(through, merge(inside, above));
		min
	}

	/// The covered spans in order, the last one open while an open range remains.
	fn runs(&self) -> Vec<(u64, Option<u64>)> {
		let mut runs = Vec::new();
		walk(&self.root, 0, &mut runs);
		runs
	}
}

impl Node {
	fn new(key: u64, delta: i64, priority: u64) -> Box<Self> {
		Box::new(Self {
			key,
			delta,
			priority,
			sum: delta,
			low: delta,
			left: None,
			right: None,
		})
	}

	fn update(&mut self) {
		let at = sum(&self.left) + self.delta;
		self.sum = at + sum(&self.right);
		self.low = low(&self.left).min(at).min(at.saturating_add(low(&self.right)));
	}
}

fn sum(link: &Link) -> i64 {
	link.as_ref().map_or(0, |node| node.sum)
}

fn low(link: &Link) -> i64 {
	link.as_ref().map_or(i64::MAX, |node| node.low)
}

/// Split into the keys below `key` (through it when `inclusive`) and the rest.
fn split(link: Link, key: &u64, inclusive: bool) -> (Link, Link) {
	#[cfg(test)]
	tests::visit();
	let Some(mut node) = link else {
		return (None, None);
	};
	if node.key < *key || (inclusive && node.key == *key) {
		let (inner, rest) = split(node.right.take(), key, inclusive);
		node.right = inner;
		node.update();
		(Some(node), rest)
	} else {
		let (rest, inner) = split(node.left.take(), key, inclusive);
		node.left = inner;
		node.update();
		(rest, Some(node))
	}
}

/// Join two treaps, every key of `left` below every key of `right`.
fn merge(left: Link, right: Link) -> Link {
	#[cfg(test)]
	tests::visit();
	match (left, right) {
		(None, link) | (link, None) => link,
		(Some(mut left), Some(mut right)) => {
			if left.priority > right.priority {
				left.right = merge(left.right.take(), Some(right));
				left.update();
				Some(left)
			} else {
				right.left = merge(Some(left), right.left.take());
				right.update();
				Some(right)
			}
		}
	}
}

/// Append the covered spans under `link`, entered with `offset` ranges open.
///
/// A subtree entered covered whose running sum never reaches zero holds no boundary of the
/// union, so it is skipped whole: the walk visits O(log n) nodes per span it returns.
fn walk(link: &Link, offset: i64, runs: &mut Vec<(u64, Option<u64>)>) {
	#[cfg(test)]
	tests::visit();
	let Some(node) = link else {
		return;
	};
	if offset > 0 && offset.saturating_add(node.low) > 0 {
		return;
	}
	walk(&node.left, offset, runs);
	let before = offset + sum(&node.left);
	let at = before + node.delta;
	if before == 0 {
		runs.push((node.key, None));
	} else if at == 0 {
		runs.last_mut().expect("an open run").1 = Some(node.key);
	}
	walk(&node.right, at, runs);
}

#[cfg(test)]
mod tests;

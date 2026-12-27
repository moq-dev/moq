//! Widening a lite-07 subscription's ranges until they fit the message that carries them.
//!
//! A relay asks its upstream for the union of every viewer's ranges, and each viewer's
//! request fits one message while the union need not. Rather than give back the copy every
//! viewer reads through, the relay asks for a covering superset: the narrowest gaps close
//! first, so the fewest unwanted groups are asked for. Each viewer still reads only its own
//! ranges from the copy.

use rangemap::RangeSet;

use super::FillAsk;
use std::time::Duration;

use crate::{
	EncodeError,
	coding::{Form, varint},
	lite::{self, Anchor, Policy, Range, message::MAX_MESSAGE_SIZE},
	track::Position,
};

/// The most a SUBSCRIBE_UPDATE's fields besides its ranges take, size prefix included: nine
/// varints of at most nine bytes, and the priority byte.
const UPDATE_FIELDS: usize = 9 * 9 + 1;

/// The most one range takes besides its Range ID: its priority and order, each end's type,
/// then at most three varints of nine bytes for a start and two for an end.
const RANGE_FIELDS: usize = 2 + 2 + 5 * 9;

/// What ranges may take on the wire.
#[derive(Clone, Copy, Debug)]
pub(super) struct Budget {
	/// The bytes every range and its Range ID may take together.
	bytes: usize,
	form: Form,
	/// The bytes the largest Range ID any of the ranges may take.
	id: usize,
}

impl Budget {
	/// The budget for ranges a subscription takes Range IDs below `next` for, whose SUBSCRIBE
	/// carries `fields` bytes besides its ranges, `count` the most ranges it asks for.
	///
	/// Half a message, so that the ranges sent last, retired by Range ID, and the ranges
	/// replacing them fit one SUBSCRIBE_UPDATE however little the two share: a relay never
	/// narrows its ask in between, which would reset group streams still arriving. A range
	/// retuned in place costs no more than it does as it now reads, so retunes fit the same
	/// half as the ranges replacing the old ones. Never more
	/// than leaves room in a SUBSCRIBE for one range past it, which [`Self::fit_after`] takes.
	pub fn new(version: lite::Version, fields: usize, next: u64, count: usize) -> Self {
		let form = version.into();
		let half = (MAX_MESSAGE_SIZE - UPDATE_FIELDS) / 2;
		let id = varint::size(next.saturating_add(count as u64), form).unwrap_or(9);
		let room = MAX_MESSAGE_SIZE
			.saturating_sub(fields)
			.saturating_sub(RANGE_FIELDS + id);
		Self {
			bytes: half.min(room),
			form,
			id,
		}
	}

	/// What `range` costs, or `None` when it can't go out.
	fn cost(&self, range: &Range) -> Option<usize> {
		Some(lite::range_size(range, self.form)? + self.id)
	}

	/// As many of `ranges`, in order, as fit beside the `spent` ones, at least the first: one
	/// range past them still fits the message, which the budget leaves room for.
	pub fn fit_after<'a>(&self, spent: impl IntoIterator<Item = &'a Range>, ranges: Vec<Range>) -> Vec<Range> {
		let mut used = (spent.into_iter())
			.map(|range| self.cost(range).unwrap_or(usize::MAX))
			.fold(0, usize::saturating_add);
		let mut taken = Vec::with_capacity(ranges.len());
		for range in ranges {
			used = used.saturating_add(self.cost(&range).unwrap_or(usize::MAX));
			if used > self.bytes && !taken.is_empty() {
				break;
			}
			taken.push(range);
		}
		taken
	}

	fn span(&self, start: Position, end: Option<Position>, kind: Kind) -> usize {
		self.cost(&kind.range(start, end)).unwrap_or(usize::MAX)
	}
}

fn span(start: Position, end: Option<Position>) -> Range {
	Range {
		start: Some(Anchor::Absolute(start)),
		end: end.map(Anchor::Absolute),
		..Range::OPEN
	}
}

#[derive(Clone, Copy)]
enum Kind {
	Time,
	Position,
	Fill(Option<Duration>),
}

impl Kind {
	fn range(self, start: Position, end: Option<Position>) -> Range {
		match self {
			Self::Time => Range {
				start: Some(Anchor::Time(start.group)),
				end: end.map(|end| Anchor::Time(end.group)),
				..Range::OPEN
			},
			Self::Position => span(start, end),
			Self::Fill(max) => FillAsk::range(start, end, max),
		}
	}
}

/// `demand`'s ranges and the `fills` groups, each widened only as far as both must be to fit
/// `budget`. A gap between fills closes across `avoid`, groups the fills leave out on
/// purpose, only once every other gap has.
///
/// Fails when even one range per kind of start would not fit, which only a broadcast path
/// or track name filling the message leaves.
pub(super) fn fit(
	demand: Vec<Range>,
	fills: &RangeSet<u64>,
	fill_max: Option<Duration>,
	avoid: &RangeSet<u64>,
	budget: Budget,
) -> Result<(Vec<Range>, RangeSet<u64>), EncodeError> {
	// Fills take their policy where they go out, so the one here only keeps the spans' shape.
	let fill = |groups: &std::ops::Range<u64>| {
		(
			Position::group(groups.start),
			Some(Position::group(groups.end)),
			Policy::default(),
		)
	};
	let costs: Option<Vec<usize>> = demand
		.iter()
		.copied()
		.chain(fills.iter().map(|groups| {
			let (start, end, _) = fill(groups);
			FillAsk::range(start, end, fill_max)
		}))
		.map(|range| budget.cost(&range))
		.collect();
	// One that can't go out fails when it is encoded, as it would unfitted.
	let Some(costs) = costs else {
		return Ok((demand, fills.clone()));
	};
	if costs.into_iter().fold(0, usize::saturating_add) <= budget.bytes {
		return Ok((demand, fills.clone()));
	}

	let mut time_spans = Vec::new();
	let mut pos_spans = Vec::new();
	let mut others = Vec::new();
	for range in demand {
		let policy = range.policy();
		match (range.start, range.end) {
			(Some(Anchor::Time(start)), Some(Anchor::Time(end))) => {
				time_spans.push((Position::group(start), Some(Position::group(end)), policy));
			}
			(Some(Anchor::Time(start)), None) => {
				time_spans.push((Position::group(start), None, policy));
			}
			(Some(Anchor::Absolute(start)), Some(Anchor::Absolute(end))) => {
				pos_spans.push((start, Some(end), policy));
			}
			(Some(Anchor::Absolute(start)), None) => {
				pos_spans.push((start, None, policy));
			}
			_ => others.push(range),
		}
	}
	let time_spans = Spans::new(time_spans, Kind::Time, budget, |_| false);
	let pos_spans = Spans::new(pos_spans, Kind::Position, budget, |_| false);
	let fills = Spans::new(fills.iter().map(fill).collect(), Kind::Fill(fill_max), budget, |gap| {
		avoid.overlaps(&gap)
	});

	// The other ranges start where a live join's lag or the max age places them (or mix
	// anchor kinds), so no gap between them is measured: when even one span per list leaves
	// them no room, each kind collapses to the one range covering it.
	let cost = |ranges: &[Range]| -> usize {
		ranges
			.iter()
			.map(|range| budget.cost(range).unwrap_or(usize::MAX))
			.fold(0, usize::saturating_add)
	};
	if cost(&others)
		.saturating_add(time_spans.least())
		.saturating_add(pos_spans.least())
		.saturating_add(fills.least())
		> budget.bytes
	{
		others = collapse(others);
	}
	let mut total = cost(&others)
		.saturating_add(time_spans.total)
		.saturating_add(pos_spans.total)
		.saturating_add(fills.total);

	// Close the narrowest gaps first, across all lists, until everything fits.
	let mut gaps: Vec<_> = time_spans
		.gaps(0)
		.chain(pos_spans.gaps(1))
		.chain(fills.gaps(2))
		.collect();
	gaps.sort_unstable();
	let mut lists = [time_spans, pos_spans, fills];
	for (_, kind, index) in gaps {
		if total <= budget.bytes {
			break;
		}
		let list = &mut lists[usize::from(kind)];
		total -= list.total;
		list.join(index);
		total += list.total;
	}
	if total > budget.bytes {
		return Err(EncodeError::TooLarge);
	}

	let [time_spans, pos_spans, fills] = lists;
	let mut ranges: Vec<Range> = time_spans
		.ranges()
		.map(|(start, end, policy)| Kind::Time.range(start, end).with_policy(policy))
		.chain((pos_spans.ranges()).map(|(start, end, policy)| span(start, end).with_policy(policy)))
		.collect();
	ranges.extend(others);
	let groups = fills
		.ranges()
		.map(|(start, end, _)| start.group..end.expect("fills are bounded").group);
	Ok((ranges, groups.collect()))
}

/// Disjoint spans in order, each the run of the input spans from one start to its chain's end.
///
/// A span merged from several goes out at the most urgent policy among them, so each still
/// gets its groups at least as soon as it asked: a policy costs the same bytes whatever it is.
struct Spans {
	spans: Vec<(Position, Option<Position>)>,
	/// The policy each span goes out at.
	policies: Vec<Policy>,
	kind: Kind,
	/// The last span of the chain starting at each chain's first, and the first of the chain
	/// ending at each chain's last.
	end: Vec<usize>,
	start: Vec<usize>,
	/// Whether the gap after each span closes only once every other gap has.
	last: Vec<bool>,
	total: usize,
	budget: Budget,
}

impl Spans {
	fn new(
		mut input: Vec<(Position, Option<Position>, Policy)>,
		kind: Kind,
		budget: Budget,
		last: impl Fn(std::ops::Range<u64>) -> bool,
	) -> Self {
		let time = matches!(kind, Kind::Time);
		input.sort_unstable();
		// Spans that overlap or touch cost less as one, and ask for nothing more.
		let mut spans: Vec<(Position, Option<Position>)> = Vec::with_capacity(input.len());
		let mut policies: Vec<Policy> = Vec::with_capacity(input.len());
		for (start, end, policy) in input {
			let touches = |last: Option<Position>| match (last, time) {
				(None, _) => true,
				(Some(last), true) => last.group.saturating_add(1) >= start.group,
				(Some(last), false) => last >= start,
			};
			match (spans.last_mut(), policies.last_mut()) {
				(Some((_, last)), Some(top)) if touches(*last) => {
					*last = match (*last, end) {
						(Some(last), Some(end)) => Some(last.max(end)),
						_ => None,
					};
					*top = Policy::top([*top, policy]);
				}
				_ => {
					spans.push((start, end));
					policies.push(policy);
				}
			}
		}
		let last = spans
			.windows(2)
			.map(|pair| {
				let end = pair[0].1.expect("only the last is open").group;
				let gap_start = if time { end.saturating_add(1) } else { end };
				last(gap_start..pair[1].0.group)
			})
			.collect();
		let total = spans.iter().map(|(start, end)| budget.span(*start, *end, kind)).sum();
		Self {
			kind,
			end: (0..spans.len()).collect(),
			start: (0..spans.len()).collect(),
			spans,
			policies,
			last,
			total,
			budget,
		}
	}

	/// What the one span covering every span costs, or nothing when there are none.
	fn least(&self) -> usize {
		match (self.spans.first(), self.spans.last()) {
			(Some((start, _)), Some((_, end))) => self.budget.span(*start, *end, self.kind),
			_ => 0,
		}
	}

	/// Every gap: how late it closes, `tag`, and the span before it.
	fn gaps(&self, tag: u8) -> impl Iterator<Item = ((bool, u64), u8, usize)> + '_ {
		self.spans.windows(2).enumerate().map(move |(index, pair)| {
			let end = pair[0].1.expect("only the last is open");
			let gap_start = if matches!(self.kind, Kind::Time) {
				end.group.saturating_add(1)
			} else {
				end.group
			};
			(
				(self.last[index], pair[1].0.group.saturating_sub(gap_start)),
				tag,
				index,
			)
		})
	}

	/// Close the gap after span `index`, joining the chains on either side.
	fn join(&mut self, index: usize) {
		let first = self.start[index];
		let last = self.end[index + 1];
		self.total -= self.budget.span(self.spans[first].0, self.spans[index].1, self.kind);
		self.total -= self.budget.span(self.spans[index + 1].0, self.spans[last].1, self.kind);
		self.total += self.budget.span(self.spans[first].0, self.spans[last].1, self.kind);
		self.end[first] = last;
		self.start[last] = first;
	}

	/// Each chain as the one span covering it, at the most urgent policy along it.
	fn ranges(&self) -> impl Iterator<Item = (Position, Option<Position>, Policy)> + '_ {
		let mut index = 0;
		std::iter::from_fn(move || {
			let first = index;
			let last = *self.end.get(first)?;
			index = last + 1;
			let policy = Policy::top(self.policies[first..=last].iter().copied());
			Some((self.spans[first].0, self.spans[last].1, policy))
		})
	}
}

/// One range per kind of start covering every range of that kind: from the earliest start
/// to the latest end, at the most urgent policy among them.
fn collapse(ranges: Vec<Range>) -> Vec<Range> {
	let kind = |range: &Range| match range.start {
		None => 0,
		Some(Anchor::Time(_)) => 1,
		Some(Anchor::Absolute(_)) => 2,
		Some(Anchor::Live { .. }) => 3,
		Some(Anchor::Joined { .. }) => 4,
	};
	let mut kinds: Vec<Range> = Vec::new();
	for range in ranges {
		let Some(cover) = kinds.iter_mut().find(|cover| kind(cover) == kind(&range)) else {
			kinds.push(range);
			continue;
		};
		cover.start = match (cover.start, range.start) {
			(Some(Anchor::Time(a)), Some(Anchor::Time(b))) => Some(Anchor::Time(a.min(b))),
			(Some(Anchor::Absolute(a)), Some(Anchor::Absolute(b))) => Some(Anchor::Absolute(a.min(b))),
			// The widest max age delivers what each of the others does.
			(Some(Anchor::Live { max: x, .. }), Some(Anchor::Live { max: y, .. })) => {
				Some(Anchor::live(x.zip(y).map(|(x, y)| x.max(y))))
			}
			// The join placed earliest, under the widest max age.
			(Some(Anchor::Joined { at: a, max: x }), Some(Anchor::Joined { at: b, max: y })) => Some(Anchor::Joined {
				at: a.min(b),
				max: x.zip(y).map(|(x, y)| x.max(y)),
			}),
			(start, _) => start,
		};
		cover.end = match (cover.end, range.end) {
			(Some(Anchor::Absolute(a)), Some(Anchor::Absolute(b))) => Some(Anchor::Absolute(a.max(b))),
			(Some(Anchor::Time(a)), Some(Anchor::Time(b))) => Some(Anchor::Time(a.max(b))),
			// Ends of different kinds can't be ordered without the latest group: follow the edge.
			_ => None,
		};
		*cover = cover.with_policy(Policy::top([cover.policy(), range.policy()]));
	}
	kinds
}

#[cfg(test)]
mod tests;

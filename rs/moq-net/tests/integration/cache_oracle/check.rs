//! The obligations each answer is held to.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use moq_net::track::Start;
use moq_net::{Error, StreamError};
use serde::{Deserialize, Serialize};

use super::script::{Case, End, Pace, Tune};
use super::wire::{Anchor, AnchorKind, Ask, Range, Timed, Verdict};
use super::world::{Asked, Closed, Delivered, Published, Report, Request, Sample, TOPOLOGIES, Topology, Truth};

/// What an answer owes its reader and its publisher.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Rule {
	/// A group came that its publisher never wrote, or not as it wrote it.
	Published,
	/// A group came twice.
	Repeated,
	/// A track ended that its publisher did not end, or elsewhere.
	Finished,
	/// A start was skipped that its publisher did not skip.
	Skipped,
	/// A start was named twice on one subscription.
	Named,
	/// A start was given up as old that was not, or to a reader that asked no max age.
	Old,
	/// A cold relay answered unlike the publisher.
	Relayed,
	/// A warm relay answered unlike a cold one, with no deadline to tell them apart.
	Cached,
	/// A warm relay served a group past its max age.
	Expired,
	/// A warm relay lost a group a cold one serves.
	Lost,
	/// A warm relay ended a read unlike a cold one.
	Ended,
	/// A read never got a group that nothing gave up.
	Owed,
	/// A read of a finished track never ended.
	Waiting,
	/// A task that could go on was never woken. Only a run under `KIO_SIM_PROBE` looks.
	Woken,
	/// A reader's own record of its groups contradicted itself.
	Agreed,
}

/// A rule an answer broke, and how.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Breach {
	pub rule: Rule,
	pub how: String,
}

/// Every rule a case broke, as breaking one says nothing of the others.
#[derive(Default)]
struct Breaches(Vec<Breach>);

impl Breaches {
	/// Record that `rule` broke unless it was `kept`.
	fn hold(&mut self, kept: bool, rule: Rule, how: impl FnOnce() -> String) {
		if !kept {
			self.0.push(Breach { rule, how: how() });
		}
	}
}

/// Judge a case by every rule its pace and max age hold it to.
pub fn judge(case: &Case, report: &Report) -> Vec<Breach> {
	let cached = report.reads.iter().any(|read| report.cached(read));
	kio::sim_sometimes!(cached, "a relay answers from its cache");
	let mut breaches = Breaches::default();
	lawful(case, report, &mut breaches);
	if let Some(max_age) = case.max_age {
		unexpired(max_age, report, &mut breaches);
	}
	match (case.pace, case.max_age) {
		(Pace::Racing(_), _) => {}
		(Pace::Quiet, None) => same(case, report, &mut breaches),
		(Pace::Quiet, Some(max_age)) => fresh(case, max_age, report, &mut breaches),
	}
	breaches.0
}

/// The most a quiet step's exchanges take, well under the second that parts one from a deadline.
const SETTLE: Duration = Duration::from_millis(500);

/// What an answer says, apart from when and in what order its groups came.
#[derive(Debug, PartialEq, Eq)]
struct Said<'a> {
	groups: BTreeMap<u64, (u64, &'a [Sample], &'a Option<Closed>)>,
	end: &'a Option<Result<(), String>>,
}

impl<'a> Said<'a> {
	/// What each topology answered `read`.
	fn all(report: &Report, read: &'a Asked) -> [Self; 3] {
		// Whether it was skipped, dropped or never heard of, no group is no group.
		const ABSENT: &Option<Result<(), String>> = &None;
		// Not settled yet: a warm relay may call a track that ended with no group not found, where a
		// cold one ends it: see <https://github.com/moq-dev/moq/issues/13236>.
		const OVER: &Option<Result<(), String>> = &Some(Ok(()));
		let empty = report.truth.finished.is_some() && report.truth.groups.is_empty();
		let absent = matches!(read.read, Request::Fetch(start, _) if !report.truth.groups.contains_key(&start));
		read.answers.each_ref().map(|answer| Self {
			groups: (answer.groups.iter())
				.map(|group| (group.start, (group.from, group.frames.as_slice(), &group.end)))
				.collect(),
			end: match &answer.end {
				Some(Err(_)) if absent => ABSENT,
				Some(Err(_)) if empty => OVER,
				end => end,
			},
		})
	}
}

/// The relays change nothing: cold or warm, each answers as the publisher does.
fn same(case: &Case, report: &Report, breaches: &mut Breaches) {
	for (index, read) in report.reads.iter().enumerate() {
		// Left while it still waited, on where a time falls say, a read was owed no more: the
		// groups in range either way may have gone out or not.
		if read.cancelled.is_some() && read.answers.iter().any(|answer| answer.end.is_none()) {
			continue;
		}
		// Whichever hop knew what the read asked for before its lookup failed answers from that.
		if report.lost(case, read) {
			continue;
		}
		let [mut direct, mut cold, mut warm] = Said::all(report, read);
		// A hole dropped is final to whoever was told, but not to a fetch it sent on for the hole:
		// one still out as a group lands in it late carries the group.
		for (start, group) in &report.truth.groups {
			if report.late(*start) && group.at >= read.at {
				for said in [&mut direct, &mut cold, &mut warm] {
					said.groups.remove(start);
				}
			}
		}
		// A group still open may yet reach the time a read starts at, until its own hop hears that
		// something else rules the time out.
		if let Request::Subscribe(subscription) = &read.read
			&& let Start::Time(time) = subscription.ranges[0].start
			&& let Some((start, group)) = report.truth.groups.range(..=time).next_back()
			&& group.end.as_ref().is_none_or(|end| end.at >= read.at)
			&& group.reach() <= time
		{
			for said in [&mut direct, &mut cold, &mut warm] {
				said.groups.remove(start);
			}
		}
		// A publisher that gave up its newest group holds nothing to place a time in it by until
		// more comes, but a relay it told before then still knows.
		if cold.end.is_none() && matches!(warm.end, Some(Ok(()))) && report.forgotten(read) {
			warm.end = cold.end;
		}
		// Each hop judges a live join's own max age by when groups reached it, so a warm one may
		// serve what a cold one, further along, gives up or cuts short.
		if let Some(max_age) = read.widest() {
			for group in &read.answers[2].groups {
				let start = group.start;
				let more = match cold.groups.get(&start) {
					None => true,
					Some((from, frames, end)) => {
						let longer = group.frames.len() > frames.len() || matches!(group.end, Some(Closed::Clean(_)));
						matches!(end, Some(Closed::Failed(_)))
							&& longer && *from == group.from
							&& group.frames.starts_with(frames)
					}
				};
				if !more {
					continue;
				}
				let unspent =
					max_age.is_none_or(|max_age| report.unspent(read.hops, start, group.at, max_age).next().is_some());
				breaches.hold(unspent, Rule::Expired, || {
					format!("read {index} {read}: a warm relay served group {start} past the reader's max age")
				});
				match cold.groups.get(&start) {
					Some(said) => warm.groups.insert(start, *said),
					None => warm.groups.remove(&start),
				};
			}
			// One the reader's narrowest max age cut short here is over, though a wider one since
			// may still take it whole from a hop that had not sent it.
			let narrowest = read.narrowest().unwrap_or(Duration::MAX);
			let cut: Vec<u64> = (warm.groups.iter())
				.filter(|(start, said)| {
					matches!(said.2, Some(Closed::Failed(_))) && cold.groups.get(start) != Some(said)
				})
				.filter(|(start, _)| report.outlived(**start, report.ended, narrowest))
				.map(|(start, _)| *start)
				// Or one whose end, by saying how short it was, made it that old already.
				.chain(report.ended_old(read.at, narrowest))
				.collect();
			for start in cut {
				for said in [&mut direct, &mut cold, &mut warm] {
					said.groups.remove(&start);
				}
			}
			if let Some(max_age) = max_age {
				let warm = &warm.groups;
				(cold.groups).retain(|start, _| warm.contains_key(start) || !report.outlived(*start, read.at, max_age));
				(direct.groups)
					.retain(|start, _| warm.contains_key(start) || !report.outlived(*start, read.at, max_age));
			}
		}
		// A join its first route went away before placing is placed anew by the next, whose
		// newest group may leave it later than where it was asked.
		if case.twin && read.live().is_some() && report.unplaced() {
			for said in [&mut direct, &mut cold] {
				said.groups.retain(|start, _| warm.groups.contains_key(start));
			}
		}
		// Two readers asking a relay the same join share its ask upstream while it is unanswered, so
		// the later one starts where the earlier one did, further back than it asked.
		if report.shared(index)
			&& let Some(&start) = cold.groups.keys().next()
		{
			warm.groups.retain(|key, _| *key >= start);
			// Its own max age may run out meanwhile on a group the earlier one still waited for.
			let narrowest = read.narrowest().unwrap_or(Duration::MAX);
			for said in [&mut direct, &mut cold] {
				said.groups.retain(|start, _| {
					warm.groups.contains_key(start) || !report.outlived(*start, report.ended, narrowest)
				});
			}
		}
		// A relay places a live join by the oldest group it holds, which one that came late, in a hole
		// it was told of, never reached.
		if read.live().is_some() {
			let first = warm.groups.keys().next().copied();
			for said in [&mut direct, &mut cold] {
				said.groups
					.retain(|start, _| first.is_none_or(|first| *start >= first) || !report.late(*start));
			}
		}
		breaches.hold(cold == direct, Rule::Relayed, || {
			format!("read {index} {read}: a cold relay answered {cold:?}, but the publisher {direct:?}")
		});
		breaches.hold(warm == cold, Rule::Cached, || {
			let told = report.told(index);
			format!("read {index} {read}: a warm relay answered {warm:?}, but a cold one {cold:?}; told {told:?}")
		});
	}
}

/// A warm relay serves nothing past its max age that a cold one refuses. What both serve may come
/// from its cache still: the relay heard, from any read's answer, that nothing superseded it.
fn unexpired(max_age: Duration, report: &Report, breaches: &mut Breaches) {
	for (index, read) in report.reads.iter().enumerate() {
		let [_, cold, warm] = &read.answers;
		for group in &warm.groups {
			let (start, at) = (group.start, group.at);
			let kept =
				cold.groups.iter().any(|cold| cold.start == start) || report.fresh(read.hops, start, at, max_age);
			breaches.hold(kept, Rule::Expired, || {
				format!(
					"read {index} {read}: a warm relay served group {start} past its max age, which a cold one refuses"
				)
			});
		}
	}
}

/// A warm relay answers as a cold one does, but for the groups the max age still lets it serve.
fn fresh(case: &Case, max_age: Duration, report: &Report, breaches: &mut Breaches) {
	for (index, read) in report.reads.iter().enumerate() {
		let [_, cold, warm] = Said::all(report, read);
		let mut differs = warm.groups.keys().any(|start| !cold.groups.contains_key(start));
		for (start, said) in &cold.groups {
			let got = warm.groups.get(start);
			// How far it got as its publisher expired it, whichever route said so and how.
			let failed = |(_, _, end): &(u64, &[Sample], &Option<Closed>)| matches!(end, Some(Closed::Failed(_)));
			let expired = failed(said) && got.is_some_and(|got| failed(got) && (got.0, got.1) == (said.0, said.1));
			// The reader's own live join gives up a group too, by when it reached each hop.
			let budget = read.widest().flatten().map_or(max_age, |own| own.min(max_age));
			let until = read.cancelled.unwrap_or(report.ended);
			// A relay that had it coming already may get further than one that asked later before
			// it is cut short.
			let further = got.is_some_and(|got| failed(said) && got.0 == said.0 && got.1.starts_with(said.1));
			let outlived = match got {
				None => report.outlived(*start, read.at, budget),
				Some(got) => failed(got) && said.1.starts_with(got.1) && report.outlived(*start, until, budget),
			};
			differs |= outlived || further;
			breaches.hold(expired || got == Some(said) || outlived || further, Rule::Lost, || {
				format!("read {index} {read}: a warm relay lost group {start} a cold one serves: {got:?} for {said:?}")
			});
		}
		// A read served from cache ends as the publisher would have ended it back then, unless a
		// relay that knew what it asked for was over spared it a lookup that failed since.
		if !differs && !(matches!(warm.end, Some(Ok(()))) && report.lost(case, read)) {
			breaches.hold(warm.end == cold.end, Rule::Ended, || {
				let (warm, cold, told) = (warm.end, cold.end, report.told(index));
				format!("read {index} {read}: a warm relay ended {warm:?}, but a cold one {cold:?}; told {told:?}")
			});
		}
	}
}

impl Asked {
	/// The max age of its live join, if it has one: `None` within for no bound.
	fn live(&self) -> Option<Option<Duration>> {
		let Request::Subscribe(subscription) = &self.read else {
			return None;
		};
		subscription.ranges.iter().find_map(|range| match range.start {
			Start::Live { max, .. } => Some(max),
			_ => None,
		})
	}

	/// The widest max age its live join ever had, if any bounded it: `None` within once one didn't.
	fn widest(&self) -> Option<Option<Duration>> {
		let tuned = self.tunes.iter().map(|(_, tune, _)| tune.max_age);
		let ages: Vec<_> = std::iter::once(self.live()?).chain(tuned).collect();
		let bounded = ages.iter().any(Option::is_some);
		bounded.then(|| {
			ages.into_iter()
				.collect::<Option<Vec<_>>>()
				.and_then(|ages| ages.into_iter().max())
		})
	}

	/// The narrowest max age its live join ever had, if any bounded it.
	fn narrowest(&self) -> Option<Duration> {
		let live = self.live()?;
		let tuned = self.tunes.iter().map(|(_, tune, _)| tune.max_age);
		std::iter::once(live).chain(tuned).flatten().min()
	}

	/// Whether it asked for something that ends by itself, which a later update may come too late
	/// to widen.
	fn bounded(&self) -> bool {
		match &self.read {
			Request::Fetch(..) => true,
			Request::Subscribe(subscription) => subscription.ranges.iter().all(|range| range.end.is_some()),
		}
	}

	/// An update only reaches views whose subscription was running when it was sent.
	fn applied(&self, topology: Topology) -> impl Iterator<Item = (Duration, Tune)> + '_ {
		self.tunes
			.iter()
			.filter_map(move |(at, tune, by)| by.contains(&topology).then_some((*at, *tune)))
	}

	/// Whether this view follows the live edge at `at`.
	fn follows(&self, topology: Topology, at: Duration) -> bool {
		let Request::Subscribe(subscription) = &self.read else {
			return false;
		};
		let widened = self.applied(topology).any(|(tuned, tune)| tune.widen && tuned <= at);
		let open = widened || subscription.ranges.iter().any(|range| range.end.is_none());
		open && self.at <= at && self.cancelled.is_none_or(|cancelled| cancelled > at)
	}
}

/// Every answer obeys the publisher and the read, whatever the network and the caches did.
fn lawful(case: &Case, report: &Report, breaches: &mut Breaches) {
	for (index, read) in report.reads.iter().enumerate() {
		for (answer, topology) in read.answers.iter().zip(TOPOLOGIES) {
			let name = format!("read {index} {read} {topology:?}");
			for (at, group) in answer.groups.iter().enumerate() {
				let start = group.start;
				let twice = answer.groups[..at].iter().any(|other| other.start == start);
				breaches.hold(!twice, Rule::Repeated, || format!("{name}: group {start} came twice"));
				let forged = forged(report, group);
				breaches.hold(forged.is_none(), Rule::Published, || {
					format!("{name}: group {start} {}", forged.unwrap())
				});
			}
			let finished = read.bounded() || report.truth.finished.is_some();
			breaches.hold(finished || !matches!(answer.end, Some(Ok(()))), Rule::Finished, || {
				format!("{name}: the track ended before its publisher ended it")
			});
			let over = report.truth.finished.is_some() && report.truth.vanished.is_none() && read.cancelled.is_none();
			breaches.hold(!over || answer.end.is_some(), Rule::Waiting, || {
				let told = report.told(index);
				format!("{name}: still waits on a finished track; got {answer:?}, told {told:?}")
			});
			complete(case, report, &name, index, topology, breaches);
		}
	}
	verdicts(case, report, breaches);
}

/// How a delivered group is not what the publisher wrote: its frames in order, and only its own
/// end.
fn forged(report: &Report, group: &Delivered) -> Option<String> {
	let Some(published) = report.truth.groups.get(&group.start) else {
		return Some("was never published".to_string());
	};
	let (from, frames) = (group.from, &group.frames);
	let wrote = published.frames.get(from as usize..).unwrap_or_default();
	if !wrote.starts_with(frames) {
		return Some(format!(
			"has frames {frames:?} from {from}, but the publisher wrote {wrote:?}"
		));
	}
	let Some(Closed::Clean(reach)) = group.end else {
		return None;
	};
	let Some(ended) = &published.end else {
		return Some("ended, but the publisher left it open".to_string());
	};
	match reach {
		Some(_) if ended.reach != reach => Some(format!("reaches {reach:?}, but its publisher said {:?}", ended.reach)),
		Some(_) if wrote.len() != frames.len() => Some("is whole without all its frames".to_string()),
		// Ended without saying where: a relay ends a copy it could not complete this way too.
		None if !matches!(ended.end, End::Closed) && wrote.len() == frames.len() => {
			Some("lost the end the publisher declared".to_string())
		}
		_ => None,
	}
}

/// The inclusive starts one range covers, and its own limit on waiting for them.
struct Requested {
	at: Duration,
	floor: u64,
	end: Option<u64>,
	max_age: Option<Duration>,
}

impl Requested {
	fn covers(&self, start: u64) -> bool {
		start >= self.floor && self.end.is_none_or(|end| start <= end)
	}

	/// Only a superseded group can age out. The publisher bounds even history and fetches.
	fn owes(&self, report: &Report, start: u64) -> bool {
		let limit = self.max_age.into_iter().chain(report.max_age).min();
		!limit.is_some_and(|limit| report.superseded(start).is_some_and(|age| age >= limit))
	}
}

impl Report {
	fn requested(&self, index: usize, topology: Topology) -> Vec<Requested> {
		let read = &self.reads[index];
		let answer = &read.answers[topology as usize];
		let subscription = match &read.read {
			Request::Fetch(start, _) => {
				return vec![Requested {
					at: read.at,
					floor: *start,
					end: Some(*start),
					max_age: None,
				}];
			}
			Request::Subscribe(subscription) => subscription,
		};
		let ranges = subscription.ranges.iter().map(|range| {
			let floor = match range.start {
				// From where it resolved to, no later than the newest group.
				Start::Live { .. } => {
					let newest = self.truth.groups.keys().next_back().copied();
					let first = answer.groups.iter().map(|group| group.start).min();
					let placed = self.placed(index, topology);
					first.into_iter().chain(newest).chain(placed).min().unwrap_or(0)
				}
				// The group at that time, unless it is whole and over by then.
				Start::Time(time) => match self.truth.groups.range(..=time).next_back() {
					Some((&start, group))
						if group
							.end
							.as_ref()
							.and_then(|end| end.reach)
							.is_none_or(|reach| reach > time) =>
					{
						start
					}
					_ => time,
				},
				_ => 0,
			};
			// A live range may already have given up the group under a narrower budget.
			let max_age = match range.start {
				Start::Live { max, .. } => read
					.applied(topology)
					.filter_map(|(_, tune)| tune.max_age)
					.chain(max)
					.min(),
				_ => None,
			};
			Requested {
				at: read.at,
				floor,
				end: range.end,
				max_age,
			}
		});
		// Each widen adds an unbounded Oldest range alongside the original ones.
		let widened = read
			.applied(topology)
			.filter(|(_, tune)| tune.widen)
			.map(|(at, _)| Requested {
				at,
				floor: 0,
				end: None,
				max_age: None,
			});
		ranges.chain(widened).collect()
	}

	/// When read `index` lost the copy of group `start` it was handed to its own max age, if the group
	/// had truly aged past the one in force then. That is final, as a group is handed out once: a
	/// reader that widens since asks for it on a new subscription.
	fn cut_old(&self, case: &Case, index: usize, topology: Topology, start: u64) -> Option<Duration> {
		let read = &self.reads[index];
		let mut groups = read.answers[topology as usize].groups.iter();
		let group = groups.find(|group| group.start == start)?;
		let old = format!("{:?}", Error::Stream(StreamError::Old));
		if !matches!(&group.end, Some(Closed::Failed(err)) if *err == old) {
			return None;
		}
		let at = group.ended_at?;
		let tuned = read.applied(topology).filter(|(tuned, _)| *tuned <= at);
		let max_age = tuned.last().map_or(read.live()?, |(_, tune)| tune.max_age)?;
		// The viewer judges by what its own link told it too.
		let link = self.link(index, topology);
		let feeds: Vec<_> = std::iter::once(link.clone()).chain(self.feeds(&link)).collect();
		let reported = self.reported(&feeds, at, case.latency);
		self.old_at(start, at, max_age, reported).then_some(at)
	}
}

/// A read gets every group it asked for that nothing gave up.
fn complete(case: &Case, report: &Report, name: &str, index: usize, topology: Topology, breaches: &mut Breaches) {
	let read = &report.reads[index];
	let answer = &read.answers[topology as usize];
	if read.cancelled.is_some() || report.truth.vanished.is_some() {
		return;
	}
	if matches!(answer.end, Some(Err(_))) && report.lost(case, read) {
		return;
	}
	let ranges = report.requested(index, topology);
	for (&start, group) in &report.truth.groups {
		let Some(ended) = &group.end else { continue };
		if matches!(ended.end, End::Aborted | End::Skipped) {
			continue;
		}
		// A DROP in a hole stays final across updates. Only a widen that newly
		// covers the start can ask for a group inserted there in the meantime.
		let mut covering = ranges.iter().filter(|range| range.covers(start));
		let Some(first) = covering.next() else { continue };
		if group.at > first.at && report.late(start) {
			continue;
		}
		// A bounded subscription may have ended before publication. An exact
		// fetch waits for its requested group, including a future append.
		if matches!(read.read, Request::Subscribe(_))
			&& first.end.is_some()
			&& group.at > first.at
			&& !covering.clone().any(|range| range.end.is_none())
		{
			continue;
		}
		// An age limit on one range never releases another that still wants the group, but for one
		// asked only after that limit cut the copy the reader was handed.
		let cut = report.cut_old(case, index, topology, start);
		let owes = |range: &Requested| range.owes(report, start) && cut.is_none_or(|cut| range.at <= cut);
		if !owes(first) && !covering.any(owes) {
			continue;
		}
		// A relay may evict a group before it sends it, but has to say so.
		if case.capacity.is_some() && report.gave_up(index, topology, start) {
			continue;
		}
		let got = answer.groups.iter().find(|got| got.start == start);
		let whole = got.is_some_and(|got| {
			matches!(got.end, Some(Closed::Clean(_))) && got.from as usize + got.frames.len() == group.frames.len()
		});
		breaches.hold(whole, Rule::Owed, || {
			let told = report.told(index);
			format!("{name}: owed group {start}, which nothing gave up, but got {answer:?}; told {told:?}")
		});
	}
}

/// What a relay was told, and what it told its readers.
fn verdicts(case: &Case, report: &Report, breaches: &mut Breaches) {
	let truth = &report.truth;
	for exchange in &report.exchanges {
		let link = &exchange.link;
		let mut ranges = BTreeMap::<u64, TrackedRange>::new();
		let mut generations = BTreeMap::<u64, u64>::new();
		let mut history = Vec::<RangeState>::new();
		let mut given = Vec::<GivenUp>::new();
		let mut retirements = BTreeSet::<(Duration, usize)>::new();
		let mut starts = BTreeMap::<u64, usize>::new();
		let mut events = Vec::<WireEvent<'_>>::new();
		for ask in &exchange.asks {
			events.push(WireEvent::Ask(ask));
		}
		for verdict in &exchange.verdicts {
			events.push(WireEvent::Verdict(verdict));
		}
		events.sort_by_key(WireEvent::order);
		for event in events {
			let at = match event {
				WireEvent::Ask(ask) => ask.at,
				WireEvent::Verdict(verdict) => verdict.at,
			};
			// Apply every retirement that has landed before judging this event. This
			// also catches verdicts that crossed an in-flight update before the next ask.
			let landed: Vec<_> = retirements.range(..=(at, event.order())).copied().collect();
			for retired in landed {
				retirements.remove(&retired);
				let covered = coverage_at(&history, retired.0);
				reconcile_given(&mut given, &covered, retired);
			}
			let covered = coverage_at(&history, at);
			reconcile_given(&mut given, &covered, (at, event.order()));
			match event {
				WireEvent::Ask(ask) => {
					let available_at = ask.at.saturating_add(case.latency);
					for id in &ask.retire {
						if ranges.remove(id).is_some()
							&& let Some(state) = history
								.iter_mut()
								.rev()
								.find(|state| state.range.id == *id && state.retired_at.is_none())
						{
							state.retired_at = Some((ask.order, available_at));
							retirements.insert((available_at, ask.order));
						}
					}
					for range in &ask.ranges {
						let generation = generations
							.entry(range.id)
							.and_modify(|generation| *generation += 1)
							.or_insert(0);
						let tracked = TrackedRange::new(range, *generation);
						history.push(RangeState {
							range: tracked.clone(),
							started_at: ask.order,
							available_at,
							retired_at: None,
							ages: vec![(ask.order, available_at, range.start.live.flatten())],
						});
						ranges.insert(range.id, tracked);
					}
					for (id, age) in &ask.ages {
						if let Some(range) = ranges.get(id)
							&& let Some(state) = history.iter_mut().rev().find(|state| {
								state.range.id == *id
									&& state.range.generation == range.generation
									&& state.retired_at.is_none()
							}) {
							state.ages.push((ask.order, available_at, *age));
						}
					}
				}
				WireEvent::Verdict(timed) => match &timed.value {
					Verdict::Start(id, start, _) => {
						let count = starts.entry(*id).or_default();
						breaches.hold(*count == 0, Rule::Named, || {
							format!("{link}: SUBSCRIBE_START named range {id} more than once")
						});
						*count += 1;
						if let Some(start) = start
							&& let Some(range) = ranges.get_mut(id)
						{
							range.floor = Some(*start);
							if let Some(state) = history.iter_mut().rev().find(|state| {
								state.range.id == *id
									&& state.range.generation == range.generation
									&& state.retired_at.is_none()
							}) {
								state.range.floor = Some(*start);
							}
						}
					}
					Verdict::End(at) => {
						let last = truth.groups.last_key_value().map_or(0, |(&start, _)| start + 1);
						breaches.hold(truth.finished.is_some() && *at == last, Rule::Finished, || {
							format!("{link}: ended the track at {at}, but its last group is below {last}")
						});
					}
					Verdict::Skip(span) => breaches.hold(skipped(report, span), Rule::Skipped, || {
						format!("{link}: skipped {span:?}, which no publisher did")
					}),
					Verdict::Drop(span) => {
						let covered = coverage_at(&history, timed.at);
						record_given(link, span, &covered, timed.at, timed.order, &mut given, breaches)
					}
					Verdict::Old(span, max_age) => {
						let covered = coverage_at(&history, timed.at);
						record_given(link, span, &covered, timed.at, timed.order, &mut given, breaches);
						let asked = reader_age(&history, truth, span, timed.at, timed.order);
						breaches.hold(asked.is_some(), Rule::Old, || {
							format!("{link}: gave up {span:?} as old to a reader with no max age")
						});
						// A relay forwards what its upstream judged for a wider reader, but only of
						// groups that old, or past the publisher's own max age, which no reader's outlasts.
						let least = asked.map(|_| case.max_age.map_or(*max_age, |own| own.min(*max_age)));
						if let Some(asked) = asked {
							breaches.hold(*max_age >= asked, Rule::Old, || {
								format!(
									"{link}: gave up {span:?} with max age {max_age:?}, narrower than the reader's {asked:?}"
								)
							});
						}
						if let Some(least) = least {
							let reported = report.reported(&report.feeds(link), timed.at, case.latency);
							for &start in truth.groups.range(span.clone()).map(|(start, _)| start) {
								let old = report.late(start) || report.old_at(start, timed.at, least, reported);
								breaches.hold(old, Rule::Old, || {
									format!("{link}: gave up {start} past {max_age:?}, which it never was")
								});
							}
						}
					}
				},
			}
		}
	}
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct TrackedRange {
	id: u64,
	generation: u64,
	start: Anchor,
	end: Anchor,
	floor: Option<u64>,
}

impl TrackedRange {
	fn new(range: &Range, generation: u64) -> Self {
		Self {
			id: range.id,
			generation,
			start: range.start,
			end: range.end,
			floor: None,
		}
	}
}

#[derive(Clone, Debug)]
struct RangeState {
	range: TrackedRange,
	started_at: usize,
	available_at: Duration,
	retired_at: Option<(usize, Duration)>,
	ages: Vec<(usize, Duration, Option<Duration>)>,
}

#[derive(Clone, Debug)]
struct GivenUp {
	spans: Vec<std::ops::Range<u64>>,
	created_at: Duration,
	created_order: usize,
}

fn record_given(
	link: &str,
	span: &std::ops::Range<u64>,
	ranges: &[TrackedRange],
	at: Duration,
	order: usize,
	given: &mut Vec<GivenUp>,
	breaches: &mut Breaches,
) {
	let pieces = normalize(intersections(span, ranges));
	let duplicate = given.iter().flat_map(|old| &old.spans).any(|old| {
		pieces
			.iter()
			.any(|piece| old.start < piece.end && piece.start < old.end)
	});
	breaches.hold(!duplicate, Rule::Named, || {
		format!("{link}: gave up {span:?} while it was still covered by a live range")
	});
	given.push(GivenUp {
		spans: pieces,
		created_at: at,
		created_order: order,
	});
}

fn intersections(span: &std::ops::Range<u64>, ranges: &[TrackedRange]) -> Vec<std::ops::Range<u64>> {
	ranges
		.iter()
		.filter_map(|range| {
			let start = span.start.max(range.floor.or(range.start.point).unwrap_or(span.start));
			let end = match (range.end.kind, range.end.point) {
				(AnchorKind::Time, Some(end)) => span.end.min(end.saturating_add(1)),
				(_, Some(end)) => span.end.min(end),
				(_, None) => span.end,
			};
			(start < end).then_some(start..end)
		})
		.collect()
}

fn reconcile_given(given: &mut [GivenUp], ranges: &[TrackedRange], at: (Duration, usize)) {
	for old in given {
		if (old.created_at, old.created_order) <= at {
			old.spans = normalize(old.spans.iter().flat_map(|span| intersections(span, ranges)).collect());
		}
	}
}

fn normalize(mut spans: Vec<std::ops::Range<u64>>) -> Vec<std::ops::Range<u64>> {
	spans.sort_unstable_by_key(|span| (span.start, span.end));
	let mut merged: Vec<std::ops::Range<u64>> = Vec::with_capacity(spans.len());
	for span in spans {
		if let Some(last) = merged.last_mut()
			&& span.start < last.end
		{
			last.end = last.end.max(span.end);
		} else {
			merged.push(span);
		}
	}
	merged
}

fn reader_age(
	history: &[RangeState],
	truth: &Truth,
	span: &std::ops::Range<u64>,
	at: Duration,
	order: usize,
) -> Option<Duration> {
	let windows: Vec<_> = truth
		.groups
		.range(span.clone())
		.filter_map(|(&start, _)| {
			let successor = truth.groups.range(start + 1..).map(|(_, group)| group.at).min()?;
			(successor <= at).then_some((successor, at))
		})
		.collect();
	let mut asked = None;
	for state in history {
		if state.started_at > order || state.available_at > at {
			continue;
		}
		if windows.is_empty() {
			if state.retired_at.is_some_and(|(_, retired)| retired <= at) {
				continue;
			}
			if let Some(age) = state
				.ages
				.iter()
				.rev()
				.find(|(age_order, available, _)| *age_order <= order && *available <= at)
				.and_then(|(_, _, age)| *age)
			{
				asked = Some(asked.map_or(age, |old: Duration| old.min(age)));
			}
			continue;
		}
		for (index, &(age_order, available, age)) in state.ages.iter().enumerate() {
			let Some(age) = age else { continue };
			if age_order > order || available > at {
				continue;
			}
			let next_age = state.ages[index + 1..]
				.iter()
				.find_map(|(next_order, next_at, _)| (*next_order <= order && *next_at <= at).then_some(*next_at));
			let end = next_age
				.or_else(|| state.retired_at.map(|(_, retired)| retired))
				.unwrap_or(Duration::MAX);
			if windows
				.iter()
				.any(|(start, finish)| available <= *finish && end >= *start)
			{
				asked = Some(asked.map_or(age, |old: Duration| old.min(age)));
			}
		}
	}
	asked
}

fn coverage_at(history: &[RangeState], at: Duration) -> Vec<TrackedRange> {
	history
		.iter()
		.filter(|state| state.available_at <= at && state.retired_at.is_none_or(|(_, retired)| at < retired))
		.map(|state| state.range.clone())
		.collect()
}

enum WireEvent<'a> {
	Ask(&'a Ask),
	Verdict(&'a Timed<Verdict>),
}

impl WireEvent<'_> {
	fn order(&self) -> usize {
		match self {
			Self::Ask(ask) => ask.order,
			Self::Verdict(verdict) => verdict.order,
		}
	}
}

/// Whether the publisher ruled out every start of `span`, by skipping it or by a group that
/// covers it, and published none of them for good.
fn skipped(report: &Report, span: &std::ops::Range<u64>) -> bool {
	let truth = &report.truth;
	let retracted = |group: &Published| group.end.as_ref().is_some_and(|end| end.end == End::Skipped);
	if !truth.groups.range(span.clone()).all(|(_, group)| retracted(group)) {
		return false;
	}
	let groups = truth.groups.iter().map(|(&start, group)| match &group.end {
		Some(end) if end.end == End::Skipped => start..start + 1,
		_ => start..group.reach().max(start + 1),
	});
	let mut ruled: Vec<_> = truth.skipped.iter().cloned().chain(groups).collect();
	ruled.sort_by_key(|span| span.start);
	let mut at = span.start;
	for ruled in ruled {
		if ruled.start <= at {
			at = at.max(ruled.end);
		}
	}
	at >= span.end
}

impl Report {
	/// Where the viewer behind read `index` was first told its live join starts.
	fn placed(&self, index: usize, topology: Topology) -> Option<u64> {
		let link = self.link(index, topology);
		let mut told = self.exchanges.iter().filter(|exchange| exchange.link == link);
		told.find_map(|exchange| {
			(exchange.verdicts.iter()).find_map(|verdict| match &verdict.value {
				Verdict::Start(0, start, _) => *start,
				_ => None,
			})
		})
	}

	/// The last link to the viewer behind read `index`.
	fn link(&self, index: usize, topology: Topology) -> String {
		let last = match topology {
			Topology::Cold => self.reads[index].hops,
			Topology::Direct | Topology::Warm => 0,
		};
		format!("read {index} {topology:?} hop {last}")
	}

	/// Whether the viewer behind read `index` was itself told it won't get group `start`: a relay
	/// that heard so has yet to pass it on.
	fn gave_up(&self, index: usize, topology: Topology, start: u64) -> bool {
		let link = self.link(index, topology);
		(self.exchanges.iter())
			.filter(|exchange| exchange.link == link)
			.flat_map(|exchange| &exchange.verdicts)
			.any(|verdict| match &verdict.value {
				Verdict::Drop(span) | Verdict::Old(span, _) => span.contains(&start),
				_ => false,
			})
	}

	/// Whether a warm relay's live join was never told where it starts on some subscription.
	fn unplaced(&self) -> bool {
		(self.exchanges.iter()).any(|exchange| {
			let started = |verdict: &Timed<Verdict>| matches!(verdict.value, Verdict::Start(..));
			exchange.link.starts_with("warm") && !exchange.live.is_empty() && !exchange.verdicts.iter().any(started)
		})
	}

	/// Whether an earlier read of the same join, under whatever max age, was still waiting on its
	/// first group when read `index` began.
	fn shared(&self, index: usize) -> bool {
		let read = &self.reads[index];
		let join = |read: &Asked| match &read.read {
			Request::Subscribe(subscription) => (subscription.ranges.iter()).find_map(|range| match range.start {
				Start::Live { min, .. } => Some((min, range.end)),
				_ => None,
			}),
			Request::Fetch(..) => None,
		};
		join(read).is_some_and(|asked| {
			self.reads[..index].iter().any(|other| {
				let first = other.answers[0].groups.iter().map(|group| group.at).min();
				join(other) == Some(asked) && first.is_none_or(|first| first >= read.at)
			})
		})
	}

	/// Whether `read` got a group its warm relay held before it asked and never got again.
	fn cached(&self, read: &Asked) -> bool {
		(read.answers[Topology::Warm as usize].groups.iter()).any(|group| {
			let arrived = self.arrivals[read.hops - 1].iter();
			let mut arrived = arrived.filter(|(_, start)| *start == group.start).map(|(at, _)| *at);
			arrived.next().is_some_and(|at| at < read.at) && arrived.next().is_none()
		})
	}

	/// Whether group `start` was made in a hole its publisher had dropped.
	fn late(&self, start: u64) -> bool {
		self.truth.holes.iter().any(|hole| hole.contains(&start))
	}

	/// Whether `read` starts from a time in the newest group, given up before it asked, with
	/// nothing published since.
	fn forgotten(&self, read: &Asked) -> bool {
		let Request::Subscribe(subscription) = &read.read else {
			return false;
		};
		let Some((newest, group)) = self.truth.groups.last_key_value() else {
			return false;
		};
		let given_up = group
			.end
			.as_ref()
			.is_some_and(|end| end.end == End::Aborted && end.at < read.at);
		given_up
			&& self.truth.finished.is_none()
			&& (subscription.ranges.iter()).any(|range| matches!(range.start, Start::Time(time) if time >= *newest))
	}

	/// What crossed the links of read `index` and of the warm relays.
	fn told(&self, index: usize) -> Vec<&super::wire::Exchange> {
		let read = format!("read {index} ");
		let exchanges = self.exchanges.iter();
		exchanges
			.filter(|exchange| exchange.link.starts_with(&read) || exchange.link.starts_with("warm"))
			.collect()
	}

	/// How old group `start` could be by the end: since the next one came, or behind the newest frame.
	fn superseded(&self, start: u64) -> Option<Duration> {
		let group = &self.truth.groups[&start];
		let above = self.truth.groups.range(start + 1..);
		let arrived = above.clone().map(|(_, group)| group.at).min()?;
		let newest = self
			.truth
			.groups
			.values()
			.map(|group| group.frames.last().unwrap().0)
			.max()?;
		let media = Duration::from_millis(newest.saturating_sub(group.reach().min(newest)));
		Some((self.ended.saturating_sub(arrived)).max(media))
	}

	/// The links that fed the sender of `link`, nearest first: none for the publisher itself.
	fn feeds(&self, link: &str) -> Vec<String> {
		let (name, hop) = link.rsplit_once(' ').expect("a link ends in its hop");
		let below = |name: &str, hop: usize| -> Vec<_> { (0..hop).rev().map(|hop| format!("{name} {hop}")).collect() };
		let mut feeds = below(name, hop.parse().expect("a hop"));
		if let ["read", index, "Warm", "hop"] = name.split(' ').collect::<Vec<_>>()[..] {
			let read = &self.reads[index.parse::<usize>().expect("a read")];
			feeds.extend(below("warm relay", read.hops));
		}
		feeds
	}

	/// The largest group `feeds` had reported to the hop they lead to by `at`, unless it heard that
	/// group was skipped. A verdict passed on may rest on what only a hop further up was told.
	fn reported(&self, feeds: &[String], at: Duration, latency: Duration) -> Option<u64> {
		let told = feeds.iter().zip(1..).flat_map(|(feed, hops)| {
			let exchanges = self.exchanges.iter().filter(move |exchange| exchange.link == *feed);
			exchanges
				.flat_map(|exchange| &exchange.verdicts)
				.filter(move |told| told.at + latency * hops <= at)
				.filter_map(|told| match told.value {
					Verdict::Start(_, _, largest) => largest,
					_ => None,
				})
		});
		let largest = told.max()?;
		let end = self.truth.groups.get(&largest)?.end.as_ref();
		let skipped = end.is_some_and(|end| end.end == End::Skipped && end.at + latency * feeds.len() as u32 <= at);
		(!skipped).then_some(largest)
	}

	/// Whether `start` had become old by `at` on a hop whose upstream had `reported` its largest
	/// group: by when its successor arrived, or by how far the newest frame or that group's start is
	/// past its reach. A reported group dates nothing by arrival, even one that aborted.
	fn old_at(&self, start: u64, at: Duration, max_age: Duration, reported: Option<u64>) -> bool {
		let Some(group) = self.truth.groups.get(&start) else {
			return true;
		};
		if group.at > at {
			return false;
		}
		let live = || self.truth.groups.iter().filter(|(_, group)| group.live(at));
		let above = || live().filter(|(key, _)| **key > start);
		let reported = reported.filter(|largest| *largest > start);
		let arrived = above().map(|(_, group)| group.at).min();
		if arrived.is_none() && reported.is_none() {
			return false;
		}
		let newest = live().filter_map(|(_, group)| group.newest_frame_at(at)).max();
		let ended = group.end.as_ref().filter(|end| end.at <= at);
		let reach = ended
			.and_then(|end| end.reach)
			.or_else(|| above().map(|(&key, _)| key).next());
		let wall = arrived.map(|arrived| at - arrived);
		let media = reach.map(|reach| Duration::from_millis(newest.max(reported).unwrap_or(0).saturating_sub(reach)));
		wall.max(media).is_some_and(|age| age >= max_age)
	}

	/// Whether the group a history lookup placed the read's time in, a live join's reach back
	/// included, was lost before saying where it ended, so where the read starts is unknown.
	fn lost(&self, case: &Case, read: &Asked) -> bool {
		let time = match &read.read {
			Request::Subscribe(subscription) => match &subscription.ranges[0].start {
				Start::Time(time) => Some(*time),
				Start::Live { min: Some(back), .. } => {
					let made = self.truth.groups.values().filter(|group| group.at <= read.at);
					let frames = made.flat_map(|group| &group.frames);
					let edge = frames.map(|(time, _)| *time).max();
					edge.map(|edge| edge.saturating_sub(back.as_millis() as u64))
				}
				_ => None,
			},
			Request::Fetch(..) => None,
		};
		if let Some(time) = time
			&& case.history
			&& let Some((_, group)) = (self.truth.groups.range(..=time)).rfind(|(_, group)| group.live(read.at))
		{
			let end = group.end.as_ref();
			return end.is_some_and(|end| end.at >= read.at && matches!(end.end, End::Aborted | End::Skipped));
		}
		false
	}

	/// Whether a live feed reaches past the relay `hops` past the publisher at `at`.
	fn fed(&self, hops: usize, at: Duration) -> bool {
		let over = |end: Option<Duration>| end.is_some_and(|end| end <= at);
		!over(self.truth.finished)
			&& !over(self.truth.vanished)
			&& self
				.reads
				.iter()
				.any(|read| read.hops >= hops && read.follows(Topology::Warm, at))
	}

	/// Whether the relay `hops` past the publisher had no live feed at some point of `span`, so it may
	/// have dropped its copy of the track and all it knew.
	fn unfed(&self, hops: usize, span: std::ops::Range<Duration>) -> bool {
		// Only these end a feed.
		let left = self.reads.iter().filter_map(|read| read.cancelled);
		let ends = left.chain(self.truth.finished).chain(self.truth.vanished);
		ends.chain([span.start])
			.any(|at| span.contains(&at) && !self.fed(hops, at))
	}

	/// Whether something past group `start` was a whole `max_age` old by `at`, which gives it up on
	/// a hop that never heard of a group inserted between them since.
	fn outlived(&self, start: u64, at: Duration, max_age: Duration) -> bool {
		(self.truth.groups.range(start + 1..)).any(|(_, group)| group.at.saturating_add(max_age) <= at)
	}

	/// The groups that ended after `at` a whole `max_age` behind the newest frame.
	fn ended_old(&self, at: Duration, max_age: Duration) -> impl Iterator<Item = u64> + '_ {
		(self.truth.groups.iter()).filter_map(move |(&start, group)| {
			let ended = group.end.as_ref().filter(|end| end.at >= at)?;
			let made = self.truth.groups.values().filter(|other| other.at <= ended.at);
			let newest = made.filter_map(|other| Some(other.frames.last()?.0)).max()?;
			let behind = Duration::from_millis(newest.saturating_sub(group.reach()));
			(behind + SETTLE >= max_age).then_some(start)
		})
	}

	/// Whether the relay `hops` past the publisher may still serve group `start` at `at`: it came
	/// from a hop that could, and is within `max_age` here.
	fn fresh(&self, hops: usize, start: u64, at: Duration, max_age: Duration) -> bool {
		let Some(relay) = hops.checked_sub(1) else {
			// The publisher itself, which judges it by the group after it.
			let above = self.truth.groups.range(start + 1..).find(|(_, group)| group.live(at));
			return above.is_none_or(|(_, group)| at < group.at + max_age + SETTLE);
		};
		self.unspent(hops, start, at, max_age)
			.any(|arrived| self.fresh(relay, start, arrived, max_age))
	}

	/// Whether group `start` still judges the ones below it at `at`: it was neither given up nor cut
	/// short before it finished, by its own max age or that of a reader it was fed for.
	fn stands(&self, start: u64, at: Duration, max_age: Duration) -> bool {
		let group = &self.truth.groups[&start];
		let until = group.end.as_ref().map_or(at, |end| end.at.min(at));
		let fed = self.reads.iter().filter(|read| read.at <= until);
		let narrowest = fed
			.filter_map(Asked::narrowest)
			.chain([max_age])
			.min()
			.unwrap_or(max_age);
		group.live(at) && !self.outlived(start, until, narrowest)
	}

	/// When each copy of group `start` the relay `hops` past the publisher may serve at `at` under
	/// `max_age` arrived there: it has neither sat a whole max age nor been superseded for one, or
	/// a live feed says nothing came after it.
	fn unspent(&self, hops: usize, start: u64, at: Duration, max_age: Duration) -> impl Iterator<Item = Duration> + '_ {
		let arrivals = move || {
			self.arrivals[hops - 1]
				.iter()
				.filter(move |(arrived, _)| *arrived <= at)
		};
		// One still open when the hop let its feed go is reset there, and arrives anew after. So does a
		// whole one, once the hop dropped the copy it came in.
		let reset = move |arrived: Duration, start: u64| {
			let open = self.truth.groups[&start]
				.end
				.as_ref()
				.is_none_or(|end| end.at > arrived);
			arrivals()
				.any(|(again, key)| *key == start && *again > arrived && (open || self.unfed(hops, arrived..*again)))
		};
		// One that came less than a max age ago is not cut short here yet, whatever it was above.
		let stands = move |arrived: Duration, key: u64| {
			self.stands(key, at, max_age) || (at < arrived + max_age && self.truth.groups[&key].live(at))
		};
		let above = arrivals()
			.filter(move |(arrived, key)| *key > start && stands(*arrived, *key) && !reset(*arrived, *key))
			.min_by_key(|(above, key)| (*key, *above))
			.map(|(above, _)| *above);
		let unspent = move |arrived: Duration| at < arrived + max_age + SETTLE;
		// A successor starts the clock over, as this hop now knows when it came.
		let superseded = above.map_or_else(|| self.fed(hops, at), unspent);
		arrivals()
			.filter(move |(arrived, key)| *key == start && (superseded || unspent(*arrived)))
			.filter(move |(arrived, _)| !self.lapsed(hops, start, *arrived, at))
			.map(|(arrived, _)| *arrived)
	}

	/// Whether the copy of group `start` that `arrived` at the relay `hops` past the publisher sat
	/// there whole for the track's max age before `at` with nothing to judge it by, neither a live
	/// feed nor a later group: neither brings it back since.
	fn lapsed(&self, hops: usize, start: u64, arrived: Duration, at: Duration) -> bool {
		let (Some(ended), Some(max_age)) = (&self.truth.groups[&start].end, self.max_age) else {
			return false;
		};
		let from = ended.at.max(arrived + max_age) + SETTLE;
		// Nothing but a reader leaving lets a feed go.
		let left = self
			.reads
			.iter()
			.filter_map(|read| read.cancelled)
			.map(|left| left + SETTLE);
		(left.filter(|left| *left > from).chain([from])).any(|looked| {
			let later = |(came, key): &(Duration, u64)| *key > start && *came <= looked;
			looked < at && !self.fed(hops, looked) && !self.arrivals[hops - 1].iter().any(later)
		})
	}
}

impl Published {
	/// Whether the group exists at `at` and is neither given up nor retracted.
	fn live(&self, at: Duration) -> bool {
		let given_up = |end: &super::world::Ended| end.at <= at && matches!(end.end, End::Aborted | End::Skipped);
		self.at <= at && !self.end.as_ref().is_some_and(given_up)
	}
}

impl std::fmt::Display for Asked {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		write!(f, "at {:?} through {} relays", self.at, self.hops)?;
		match &self.read {
			Request::Fetch(start, _) => write!(f, " (Fetch {start})"),
			Request::Subscribe(subscription) => {
				write!(f, " ({:?})", subscription.ranges)
			}
		}
	}
}

#[cfg(test)]
mod test {
	use moq_net::track::{Range, Subscription};

	use super::super::wire::{Anchor, Ask, Exchange, Range as WireRange};
	use super::super::world::{Answer, Ended, Truth};
	use super::*;

	const WIDEN: Tune = Tune {
		priority: 0,
		ascending: false,
		max_age: Some(Duration::ZERO),
		widen: true,
	};

	fn answer(starts: &[u64]) -> Answer {
		let groups = starts.iter().map(|&start| Delivered {
			start,
			at: Duration::from_secs(1),
			from: 0,
			frames: vec![(start, start.to_string())],
			end: Some(Closed::Clean(Some(start + 1))),
			ended_at: Some(Duration::from_secs(1)),
		});
		Answer {
			groups: groups.collect(),
			end: None,
		}
	}

	/// Two whole groups, the first already superseded when the read starts.
	fn racing(request: Request, answers: [Answer; 3]) -> (Case, Report) {
		let case = Case {
			pace: Pace::Racing(Duration::from_millis(1)),
			relays: 1,
			latency: Duration::ZERO,
			max_age: None,
			capacity: None,
			twin: false,
			history: false,
			steps: Vec::new(),
		};
		let mut truth = Truth::default();
		for start in [0, 1] {
			let at = Duration::from_millis(start);
			truth.groups.insert(
				start,
				Published {
					at,
					frames: vec![(start, start.to_string())],
					frame_at: vec![at],
					end: Some(Ended {
						at,
						end: End::Whole,
						reach: Some(start + 1),
					}),
				},
			);
		}
		let read = Asked {
			at: Duration::from_secs(1),
			hops: 1,
			read: request,
			tunes: Vec::new(),
			cancelled: None,
			answers,
		};
		let report = Report {
			max_age: case.max_age,
			truth,
			reads: vec![read],
			arrivals: vec![Vec::new()],
			exchanges: Vec::new(),
			ended: Duration::from_secs(5),
		};
		(case, report)
	}

	fn rules(breaches: Vec<Breach>) -> Vec<Rule> {
		breaches.into_iter().map(|breach| breach.rule).collect()
	}

	fn timed(value: Verdict) -> Timed<Verdict> {
		Timed {
			at: Duration::from_secs(2),
			order: 0,
			value,
		}
	}

	#[test]
	fn other_views_cannot_feed_a_warm_copy() {
		let bounded = Subscription::default().with_ranges([Range::ALL.with_end(0)]);
		let (mut case, mut report) = racing(Request::Subscribe(bounded), [answer(&[1]), answer(&[1]), answer(&[0])]);
		case.max_age = Some(Duration::from_secs(1));
		report.max_age = case.max_age;
		report.arrivals[0].push((Duration::from_secs(1), 0));
		let read = &mut report.reads[0];
		read.answers[2].groups[0].at = Duration::from_secs(4);
		read.tunes
			.push((Duration::from_secs(2), WIDEN, vec![Topology::Direct, Topology::Cold]));
		assert_eq!(rules(judge(&case, &report)), [Rule::Expired]);

		let read = &mut report.reads[0];
		read.tunes[0].2.push(Topology::Warm);
		read.answers[2].groups.extend(answer(&[1]).groups);
		assert!(judge(&case, &report).is_empty());
	}

	/// With nothing after it and its publisher gone, a group's own arrival is all that dates it.
	#[test]
	fn a_vanished_group_expires_by_its_own_arrival() {
		let late = Duration::from_secs(3);
		for max_age in [Duration::ZERO, Duration::from_secs(1)] {
			for (past, broke) in [
				(SETTLE - Duration::from_millis(1), vec![]),
				(SETTLE, vec![Rule::Expired]),
			] {
				let bounded = Subscription::default().with_ranges([Range::ALL.with_end(0)]);
				let (mut case, mut report) =
					racing(Request::Subscribe(bounded), [answer(&[]), answer(&[]), answer(&[0])]);
				case.max_age = Some(max_age);
				report.max_age = case.max_age;
				report.truth.groups.remove(&1);
				report.truth.vanished = Some(Duration::from_millis(4));
				report.arrivals[0].push((late, 0));
				report.reads[0].answers[2].groups[0].at = late + max_age + past;
				let found = rules(judge(&case, &report));
				assert_eq!(found, broke, "{past:?} past a max age of {max_age:?}");
			}
		}
	}

	/// A relay dates a successor by the copy it holds: a copy dropped between readers takes the
	/// first arrival with it, and one a reader kept fed does not.
	#[test]
	fn a_dropped_copy_forgets_when_a_successor_arrived() {
		let sub = Subscription::default();
		let (_, mut report) = racing(Request::Subscribe(sub), [answer(&[1]), answer(&[1]), answer(&[1])]);
		let secs = Duration::from_secs;
		report.reads[0].at = Duration::ZERO;
		report.arrivals[0] = vec![(secs(1), 1), (secs(6), 0), (secs(10), 1)];
		let held = |report: &Report| report.unspent(1, 0, secs(10), secs(1)).next().is_some();
		assert!(!held(&report), "the feed never stopped, so the first arrival stands");

		report.reads[0].cancelled = Some(secs(2));
		assert!(held(&report), "the reader left, and the copy with it");
		assert!(
			!report.unfed(1, secs(1)..secs(2)),
			"the feed ends as the reader leaves, not before"
		);

		report.reads[0].cancelled = None;
		report.truth.finished = Some(secs(3));
		assert!(held(&report), "a finished track has no feed to hold its copy");

		// Without a second arrival the first is all there is, however long ago the copy went.
		report.arrivals[0].pop();
		assert!(!held(&report));
	}

	#[test]
	fn racing_fetch_owes_its_exact_group() {
		let (mut case, mut report) = racing(Request::Fetch(0, 0), [answer(&[0]), answer(&[0]), answer(&[])]);
		assert_eq!(rules(judge(&case, &report)), [Rule::Owed]);
		case.max_age = Some(report.ended - report.truth.groups[&1].at);
		report.max_age = case.max_age;
		assert!(judge(&case, &report).is_empty());
	}

	#[test]
	fn fetch_verdict_needs_cache_pressure() {
		let (mut case, mut report) = racing(Request::Fetch(0, 0), [answer(&[0]), answer(&[0]), answer(&[])]);
		report.exchanges.push(Exchange {
			link: "read 0 Warm hop 0".into(),
			live: Vec::new(),
			asks: Vec::new(),
			verdicts: vec![timed(Verdict::Drop(0..1))],
		});
		assert_eq!(rules(judge(&case, &report)), [Rule::Owed]);
		case.capacity = Some(0);
		assert!(judge(&case, &report).is_empty());

		case.capacity = None;
		report.exchanges[0].verdicts = vec![timed(Verdict::Old(0..1, Duration::ZERO))];
		// A fetch has no live max age, so OLD itself is also unlawful.
		assert_eq!(rules(judge(&case, &report)), [Rule::Owed, Rule::Old]);
	}

	#[test]
	fn history_beside_a_latest_join_still_owes_the_older_group() {
		let history = Range::from(Start::Time(0));
		let sub = Subscription::default().with_ranges([Range::default(), history]);
		let (case, mut report) = racing(
			Request::Subscribe(sub),
			[answer(&[0, 1]), answer(&[0, 1]), answer(&[1])],
		);
		assert_eq!(rules(judge(&case, &report)), [Rule::Owed]);
		// Even when both ranges cover the group, only the live one can give it up.
		report.exchanges.push(Exchange {
			link: "read 0 Warm hop 0".into(),
			live: vec![Some(Duration::ZERO)],
			asks: Vec::new(),
			verdicts: vec![timed(Verdict::Start(0, Some(0), None))],
		});
		assert_eq!(rules(judge(&case, &report)), [Rule::Owed]);
	}

	#[test]
	fn oldest_widen_only_binds_views_that_accepted_it() {
		let (case, mut report) = racing(
			Request::Subscribe(Subscription::default()),
			[answer(&[0, 1]), answer(&[1]), answer(&[1])],
		);
		report.reads[0]
			.tunes
			.push((Duration::from_secs(2), WIDEN, vec![Topology::Direct]));
		assert!(judge(&case, &report).is_empty());
		report.reads[0]
			.tunes
			.push((Duration::from_secs(3), WIDEN, vec![Topology::Warm]));
		assert_eq!(rules(judge(&case, &report)), [Rule::Owed]);
	}

	#[test]
	fn a_widen_only_owes_an_insert_in_a_newly_covered_hole() {
		let sub = Subscription::default().with_ranges([Range::from(Start::Time(1)).with_end(1)]);
		let (case, mut report) = racing(Request::Subscribe(sub), [answer(&[1]), answer(&[1]), answer(&[1])]);
		report.truth.holes.push(0..1);
		let group = report.truth.groups.get_mut(&0).unwrap();
		group.at = Duration::from_secs(2);
		group.end.as_mut().unwrap().at = group.at;
		report.reads[0]
			.tunes
			.push((Duration::from_secs(3), WIDEN, vec![Topology::Warm]));
		assert_eq!(rules(judge(&case, &report)), [Rule::Owed]);

		// A second widen cannot reopen a hole the first one already covered.
		report.reads[0]
			.tunes
			.insert(0, (Duration::from_millis(1500), WIDEN, vec![Topology::Warm]));
		report.exchanges.push(Exchange {
			link: "read 0 Warm hop 0".into(),
			live: Vec::new(),
			asks: Vec::new(),
			verdicts: vec![timed(Verdict::Drop(0..1))],
		});
		assert!(judge(&case, &report).is_empty());
	}

	#[test]
	fn a_fetch_waits_for_a_future_append() {
		let (case, mut report) = racing(Request::Fetch(1, 0), [answer(&[1]), answer(&[1]), answer(&[])]);
		report.reads[0].at = Duration::ZERO;
		assert_eq!(rules(judge(&case, &report)), [Rule::Owed]);
	}

	/// The rules a warm reader breaks that joined live with a 2s max age, one second in, and was
	/// handed group 0, whose successor came at 1ms, until `end` at 3s, then widened at 4s, once `edit`
	/// changed any of that.
	fn cut_then_widened(end: Closed, edit: impl FnOnce(&mut Asked)) -> Vec<Rule> {
		let (case, mut report) = cut_and_widened(end);
		edit(&mut report.reads[0]);
		rules(judge(&case, &report))
	}

	fn cut_and_widened(end: Closed) -> (Case, Report) {
		let live = Range::from(Start::Live {
			min: Some(Duration::ZERO),
			max: Some(Duration::from_secs(2)),
		});
		let mut warm = answer(&[0, 1]);
		warm.groups[0].end = Some(end);
		warm.groups[0].ended_at = Some(Duration::from_secs(3));
		let read = Request::Subscribe(Subscription::default().with_ranges([live]));
		let (case, mut report) = racing(read, [answer(&[0, 1]), answer(&[0, 1]), warm]);
		report.reads[0]
			.tunes
			.push((Duration::from_secs(4), LIFT, vec![Topology::Warm]));
		(case, report)
	}

	const LIFT: Tune = Tune { max_age: None, ..WIDEN };

	fn old() -> Closed {
		Closed::Failed("Stream(Old)".into())
	}

	fn ranges(read: &mut Asked) -> &mut Vec<Range> {
		match &mut read.read {
			Request::Subscribe(subscription) => &mut subscription.ranges,
			Request::Fetch(..) => unreachable!("a live join"),
		}
	}

	#[test]
	fn a_widen_owes_no_group_its_reader_was_handed_and_outlived() {
		assert!(cut_then_widened(old(), |_| {}).is_empty());
	}

	#[test]
	fn a_widen_owes_a_group_cut_before_its_max_age() {
		// Past the max age by the end of the case, but not yet when it was cut.
		let premature = cut_then_widened(old(), |read| {
			ranges(read)[0].start = Start::Live {
				min: Some(Duration::ZERO),
				max: Some(Duration::from_secs(4)),
			};
		});
		assert_eq!(premature, [Rule::Owed]);
	}

	/// The viewer cuts a group by the largest its own link told it of, as a relay does.
	#[test]
	fn a_widen_owes_no_group_cut_behind_a_reported_largest() {
		let (case, mut report) = cut_and_widened(old());
		ranges(&mut report.reads[0])[0].start = Start::Live {
			min: Some(Duration::ZERO),
			max: Some(Duration::from_secs(4)),
		};
		let at = Duration::from_secs(1);
		report.truth.groups.insert(
			5000,
			Published {
				at,
				frames: vec![(5000, "5000".to_string())],
				frame_at: vec![at],
				end: Some(Ended {
					at,
					end: End::Aborted,
					reach: None,
				}),
			},
		);
		assert_eq!(rules(judge(&case, &report)), [Rule::Owed]);
		report.exchanges.push(Exchange {
			link: "read 0 Warm hop 0".into(),
			live: Vec::new(),
			asks: Vec::new(),
			verdicts: vec![timed(Verdict::Start(0, Some(0), Some(5000)))],
		});
		assert!(judge(&case, &report).is_empty());
	}

	#[test]
	fn a_widen_owes_a_group_cut_under_no_max_age() {
		let lift = |read: &mut Asked| {
			let lift = Tune { widen: false, ..LIFT };
			read.tunes
				.insert(0, (Duration::from_secs(2), lift, vec![Topology::Warm]));
		};
		assert_eq!(cut_then_widened(old(), lift), [Rule::Owed]);
	}

	#[test]
	fn a_group_cut_after_the_widen_is_still_owed() {
		let early = |read: &mut Asked| read.tunes[0].0 = Duration::from_secs(2);
		assert_eq!(cut_then_widened(old(), early), [Rule::Owed]);
		// Even one that keeps the live join's own max age, as the history range has none.
		let narrow = |read: &mut Asked| {
			let widen = Tune {
				max_age: Some(Duration::from_secs(2)),
				..WIDEN
			};
			read.tunes[0] = (Duration::from_secs(2), widen, vec![Topology::Warm]);
		};
		assert_eq!(cut_then_widened(old(), narrow), [Rule::Owed]);
	}

	#[test]
	fn a_cut_group_a_history_range_covered_is_still_owed() {
		let history = |read: &mut Asked| ranges(read).push(Range::from(Start::Oldest));
		assert_eq!(cut_then_widened(old(), history), [Rule::Owed]);
	}

	#[test]
	fn a_widen_owes_a_group_lost_to_anything_but_age() {
		let cancelled = Closed::Failed("Stream(Cancel)".into());
		assert_eq!(cut_then_widened(cancelled, |_| {}), [Rule::Owed]);
		let stuck = |read: &mut Asked| {
			let group = &mut read.answers[Topology::Warm as usize].groups[0];
			(group.end, group.ended_at) = (None, None);
		};
		assert_eq!(cut_then_widened(old(), stuck), [Rule::Owed]);
		let absent = |read: &mut Asked| drop(read.answers[Topology::Warm as usize].groups.remove(0));
		assert_eq!(cut_then_widened(old(), absent), [Rule::Owed]);
	}

	#[test]
	fn an_upstream_old_never_excuses_a_widen() {
		let (case, mut report) = racing(
			Request::Subscribe(Subscription::default()),
			[answer(&[1]), answer(&[1]), answer(&[1])],
		);
		report.reads[0]
			.tunes
			.push((Duration::from_secs(2), WIDEN, vec![Topology::Warm]));
		report.exchanges.push(Exchange {
			link: "read 0 Warm hop 0".into(),
			live: vec![Some(Duration::ZERO)],
			asks: vec![Ask {
				at: Duration::ZERO,
				order: 0,
				retire: Vec::new(),
				ranges: vec![open_range(0)],
				ages: Vec::new(),
			}],
			verdicts: vec![
				timed(Verdict::Start(0, Some(0), None)),
				Timed {
					at: Duration::from_secs(20),
					order: 1,
					value: Verdict::Old(0..1, Duration::from_secs(10)),
				},
			],
		});
		assert_eq!(rules(judge(&case, &report)), [Rule::Owed]);
	}

	fn open_range(id: u64) -> WireRange {
		WireRange {
			id,
			start: Anchor {
				point: None,
				live: Some(Some(Duration::from_secs(10))),
				kind: AnchorKind::Live,
			},
			end: Anchor {
				point: None,
				live: None,
				kind: AnchorKind::None,
			},
		}
	}

	fn bounded_range(id: u64, start: u64, end: u64) -> WireRange {
		WireRange {
			id,
			start: Anchor {
				point: Some(start),
				live: None,
				kind: AnchorKind::Absolute,
			},
			end: Anchor {
				point: Some(end),
				live: None,
				kind: AnchorKind::Absolute,
			},
		}
	}

	fn live_range(id: u64, age: Duration) -> WireRange {
		WireRange {
			id,
			start: Anchor {
				point: None,
				live: Some(Some(age)),
				kind: AnchorKind::Live,
			},
			end: Anchor {
				point: None,
				live: None,
				kind: AnchorKind::None,
			},
		}
	}

	fn direct_verdicts(case: &Case, report: &Report) -> Vec<Rule> {
		let mut breaches = Breaches::default();
		verdicts(case, report, &mut breaches);
		breaches.0.into_iter().map(|breach| breach.rule).collect()
	}

	#[test]
	fn duplicate_given_up_span_before_retirement_is_named() {
		let (case, mut report) = racing(Request::Fetch(0, 0), [answer(&[]), answer(&[]), answer(&[])]);
		report.exchanges.push(Exchange {
			link: "read 0 Direct hop 0".into(),
			live: vec![Some(Duration::from_secs(10))],
			asks: vec![
				Ask {
					at: Duration::ZERO,
					order: 0,
					retire: Vec::new(),
					ranges: vec![open_range(0)],
					ages: Vec::new(),
				},
				Ask {
					at: Duration::from_secs(3),
					order: 3,
					retire: vec![0],
					ranges: Vec::new(),
					ages: Vec::new(),
				},
			],
			verdicts: vec![
				timed(Verdict::Drop(0..1)),
				Timed {
					at: Duration::from_secs(2),
					order: 2,
					value: Verdict::Drop(0..1),
				},
			],
		});
		assert!(direct_verdicts(&case, &report).contains(&Rule::Named));
	}

	#[test]
	fn duplicate_given_up_span_after_retune_is_named() {
		let (case, mut report) = racing(Request::Fetch(0, 0), [answer(&[]), answer(&[]), answer(&[])]);
		report.exchanges.push(Exchange {
			link: "read 0 Direct hop 0".into(),
			live: vec![Some(Duration::from_secs(10))],
			asks: vec![],
			verdicts: vec![],
		});
		let exchange = report.exchanges.last_mut().unwrap();
		exchange.asks = vec![
			Ask {
				at: Duration::ZERO,
				order: 0,
				retire: Vec::new(),
				ranges: vec![open_range(0)],
				ages: Vec::new(),
			},
			Ask {
				at: Duration::from_secs(1),
				order: 1,
				retire: Vec::new(),
				ranges: Vec::new(),
				ages: vec![(0, Some(Duration::from_secs(5)))],
			},
		];
		exchange.verdicts = vec![
			timed(Verdict::Drop(0..1)),
			Timed {
				at: Duration::from_secs(2),
				order: 3,
				value: Verdict::Drop(0..1),
			},
		];
		assert!(direct_verdicts(&case, &report).contains(&Rule::Named));
	}

	#[test]
	fn duplicate_given_up_span_across_overlapping_ranges_is_named() {
		let (case, mut report) = racing(Request::Fetch(0, 0), [answer(&[]), answer(&[]), answer(&[])]);
		report.exchanges.push(Exchange {
			link: "read 0 Direct hop 0".into(),
			live: vec![Some(Duration::from_secs(10))],
			asks: vec![],
			verdicts: vec![],
		});
		let exchange = report.exchanges.last_mut().unwrap();
		exchange.asks = vec![
			Ask {
				at: Duration::ZERO,
				order: 0,
				retire: Vec::new(),
				ranges: vec![open_range(0)],
				ages: Vec::new(),
			},
			Ask {
				at: Duration::from_secs(1),
				order: 1,
				retire: vec![0],
				ranges: vec![open_range(1)],
				ages: Vec::new(),
			},
		];
		exchange.verdicts = vec![
			timed(Verdict::Drop(0..1)),
			Timed {
				at: Duration::from_secs(2),
				order: 3,
				value: Verdict::Drop(0..1),
			},
		];
		assert!(direct_verdicts(&case, &report).contains(&Rule::Named));
	}

	#[test]
	fn given_up_span_reopens_after_a_crossing_retirement() {
		let (mut case, mut report) = racing(Request::Fetch(0, 0), [answer(&[]), answer(&[]), answer(&[])]);
		case.latency = Duration::from_millis(10);
		report.exchanges.push(Exchange {
			link: "read 0 Direct hop 0".into(),
			live: vec![Some(Duration::from_secs(10))],
			asks: vec![],
			verdicts: vec![],
		});
		let exchange = report.exchanges.last_mut().unwrap();
		exchange.asks = vec![
			Ask {
				at: Duration::ZERO,
				order: 0,
				retire: Vec::new(),
				ranges: vec![open_range(0)],
				ages: Vec::new(),
			},
			Ask {
				at: Duration::from_secs(1),
				order: 1,
				retire: vec![0],
				ranges: Vec::new(),
				ages: Vec::new(),
			},
			Ask {
				at: Duration::from_millis(1005),
				order: 3,
				retire: Vec::new(),
				ranges: vec![open_range(1)],
				ages: Vec::new(),
			},
		];
		exchange.verdicts = vec![
			Timed {
				at: Duration::from_millis(1005),
				order: 2,
				value: Verdict::Drop(0..1),
			},
			Timed {
				at: Duration::from_millis(1020),
				order: 4,
				value: Verdict::Drop(0..1),
			},
		];
		assert!(!direct_verdicts(&case, &report).contains(&Rule::Named));
	}

	#[test]
	fn given_up_partial_coverage_reopens_only_the_uncovered_piece() {
		let (case, mut report) = racing(Request::Fetch(0, 0), [answer(&[]), answer(&[]), answer(&[])]);
		report.exchanges.push(Exchange {
			link: "read 0 Direct hop 0".into(),
			live: vec![Some(Duration::from_secs(10))],
			asks: vec![
				Ask {
					at: Duration::ZERO,
					order: 0,
					retire: Vec::new(),
					ranges: vec![bounded_range(0, 0, 100)],
					ages: Vec::new(),
				},
				Ask {
					at: Duration::from_secs(1),
					order: 2,
					retire: Vec::new(),
					ranges: vec![bounded_range(1, 50, 100)],
					ages: Vec::new(),
				},
				Ask {
					at: Duration::from_secs(2),
					order: 4,
					retire: vec![0],
					ranges: Vec::new(),
					ages: Vec::new(),
				},
			],
			verdicts: vec![
				Timed {
					at: Duration::from_millis(500),
					order: 1,
					value: Verdict::Drop(0..100),
				},
				Timed {
					at: Duration::from_secs(3),
					order: 5,
					value: Verdict::Drop(0..50),
				},
			],
		});
		assert!(!direct_verdicts(&case, &report).contains(&Rule::Named));
	}

	#[test]
	fn duplicate_given_up_span_at_inclusive_time_end_is_named() {
		let (case, mut report) = racing(Request::Fetch(0, 0), [answer(&[]), answer(&[]), answer(&[])]);
		report.exchanges.push(Exchange {
			link: "read 0 Direct hop 0".into(),
			live: vec![Some(Duration::from_secs(10))],
			asks: vec![],
			verdicts: vec![],
		});
		let exchange = report.exchanges.last_mut().unwrap();
		exchange.asks = vec![Ask {
			at: Duration::ZERO,
			order: 0,
			retire: Vec::new(),
			ranges: vec![WireRange {
				id: 0,
				start: Anchor {
					point: None,
					live: None,
					kind: AnchorKind::None,
				},
				end: Anchor {
					point: Some(0),
					live: None,
					kind: AnchorKind::Time,
				},
			}],
			ages: Vec::new(),
		}];
		exchange.verdicts = vec![
			timed(Verdict::Drop(0..1)),
			Timed {
				at: Duration::from_secs(2),
				order: 1,
				value: Verdict::Drop(0..1),
			},
		];
		assert!(direct_verdicts(&case, &report).contains(&Rule::Named));
	}

	#[test]
	fn given_up_span_may_reopen_after_retirement() {
		let (case, mut report) = racing(Request::Fetch(0, 0), [answer(&[]), answer(&[]), answer(&[])]);
		report.exchanges.push(Exchange {
			link: "read 0 Direct hop 0".into(),
			live: vec![Some(Duration::from_secs(10))],
			asks: vec![
				Ask {
					at: Duration::ZERO,
					order: 0,
					retire: Vec::new(),
					ranges: vec![open_range(0)],
					ages: Vec::new(),
				},
				Ask {
					at: Duration::from_secs(1),
					order: 1,
					retire: vec![0],
					ranges: Vec::new(),
					ages: Vec::new(),
				},
				Ask {
					at: Duration::from_secs(2),
					order: 2,
					retire: Vec::new(),
					ranges: vec![open_range(1)],
					ages: Vec::new(),
				},
			],
			verdicts: vec![
				timed(Verdict::Drop(0..1)),
				Timed {
					at: Duration::from_secs(2),
					order: 3,
					value: Verdict::Drop(0..1),
				},
			],
		});
		assert!(!direct_verdicts(&case, &report).contains(&Rule::Named));
	}

	#[test]
	fn duplicate_start_is_named_on_an_empty_read() {
		let (case, mut report) = racing(Request::Fetch(0, 0), [answer(&[]), answer(&[]), answer(&[])]);
		report.exchanges.push(Exchange {
			link: "read 0 Direct hop 0".into(),
			live: Vec::new(),
			asks: Vec::new(),
			verdicts: vec![
				timed(Verdict::Start(7, None, None)),
				Timed {
					at: Duration::from_secs(1),
					order: 1,
					value: Verdict::Start(7, None, None),
				},
			],
		});
		assert_eq!(direct_verdicts(&case, &report), [Rule::Named]);
	}

	#[test]
	fn old_sent_before_max_age_is_old() {
		let (mut case, mut report) = racing(
			Request::Subscribe(Subscription::default()),
			[answer(&[]), answer(&[]), answer(&[])],
		);
		case.max_age = Some(Duration::from_secs(10));
		report.max_age = case.max_age;
		report.ended = Duration::from_secs(20);
		report.exchanges.push(Exchange {
			link: "read 0 Direct hop 0".into(),
			live: vec![Some(Duration::from_secs(10))],
			asks: vec![Ask {
				at: Duration::ZERO,
				order: 0,
				retire: Vec::new(),
				ranges: vec![open_range(0)],
				ages: Vec::new(),
			}],
			verdicts: vec![Timed {
				at: Duration::from_millis(2),
				order: 1,
				value: Verdict::Old(0..1, Duration::from_secs(10)),
			}],
		});
		assert_eq!(direct_verdicts(&case, &report), [Rule::Old]);
	}

	#[test]
	fn old_does_not_use_a_range_before_it_reaches_the_publisher() {
		let (mut case, mut report) = racing(
			Request::Subscribe(Subscription::default()),
			[answer(&[]), answer(&[]), answer(&[])],
		);
		case.max_age = Some(Duration::from_secs(10));
		case.latency = Duration::from_secs(1);
		report.max_age = case.max_age;
		report.exchanges.push(Exchange {
			link: "read 0 Direct hop 0".into(),
			live: vec![Some(Duration::from_secs(10))],
			asks: vec![],
			verdicts: vec![],
		});
		let exchange = report.exchanges.last_mut().unwrap();
		exchange.asks = vec![Ask {
			at: Duration::ZERO,
			order: 0,
			retire: Vec::new(),
			ranges: vec![open_range(0)],
			ages: Vec::new(),
		}];
		exchange.verdicts = vec![Timed {
			at: Duration::from_millis(500),
			order: 1,
			value: Verdict::Old(0..1, Duration::from_secs(10)),
		}];
		assert_eq!(direct_verdicts(&case, &report), [Rule::Old]);
	}

	#[test]
	fn old_uses_the_named_budget_for_group_age() {
		let (mut case, mut report) = racing(
			Request::Subscribe(Subscription::default()),
			[answer(&[]), answer(&[]), answer(&[])],
		);
		case.max_age = None;
		report.max_age = None;
		report.exchanges.push(Exchange {
			link: "read 0 Direct hop 0".into(),
			live: vec![Some(Duration::from_millis(40))],
			asks: vec![Ask {
				at: Duration::ZERO,
				order: 0,
				retire: Vec::new(),
				ranges: vec![open_range(0)],
				ages: Vec::new(),
			}],
			verdicts: vec![Timed {
				at: Duration::from_secs(2),
				order: 1,
				value: Verdict::Old(0..1, Duration::from_secs(10)),
			}],
		});
		assert_eq!(direct_verdicts(&case, &report), [Rule::Old]);
	}

	#[test]
	fn old_keeps_a_narrow_budget_through_a_retune() {
		let (mut case, mut report) = racing(
			Request::Subscribe(Subscription::default()),
			[answer(&[]), answer(&[]), answer(&[])],
		);
		case.max_age = None;
		report.max_age = None;
		report.exchanges.push(Exchange {
			link: "read 0 Direct hop 0".into(),
			live: vec![Some(Duration::from_millis(40))],
			asks: vec![
				Ask {
					at: Duration::ZERO,
					order: 0,
					retire: Vec::new(),
					ranges: vec![live_range(0, Duration::from_millis(40))],
					ages: vec![(0, Some(Duration::from_millis(40)))],
				},
				Ask {
					at: Duration::from_secs(1),
					order: 2,
					retire: Vec::new(),
					ranges: Vec::new(),
					ages: vec![(0, Some(Duration::from_millis(200)))],
				},
			],
			verdicts: vec![Timed {
				at: Duration::from_secs(2),
				order: 3,
				value: Verdict::Old(0..1, Duration::from_millis(40)),
			}],
		});
		assert!(direct_verdicts(&case, &report).is_empty());
	}

	#[test]
	fn open_group_uses_the_successor_start_as_its_visible_reach() {
		let (case, mut report) = racing(Request::Fetch(0, 0), [answer(&[]), answer(&[]), answer(&[])]);
		report.truth.groups.get_mut(&0).unwrap().end = None;
		report.truth.groups.get_mut(&1).unwrap().at = Duration::from_secs(10);
		assert!(!report.old_at(0, Duration::from_secs(10), Duration::from_secs(9), None));
		assert_eq!(case.max_age, None);
	}

	#[test]
	fn old_uses_the_earliest_successor_arrival_for_a_late_insert() {
		let (case, mut report) = racing(Request::Fetch(0, 0), [answer(&[]), answer(&[]), answer(&[])]);
		report.truth.groups.get_mut(&0).unwrap().end = None;
		for (start, at) in [(11, 50), (20, 20)] {
			report.truth.groups.insert(
				start,
				Published {
					at: Duration::from_millis(at),
					frames: vec![(start, start.to_string())],
					frame_at: vec![Duration::from_millis(at)],
					end: Some(Ended {
						at: Duration::from_millis(at),
						end: End::Whole,
						reach: Some(start + 1),
					}),
				},
			);
		}
		assert!(report.old_at(0, Duration::from_millis(61), Duration::from_millis(40), None));
		assert_eq!(case.max_age, None);
	}

	/// The rules broken by a warm relay that gives up group 0, whose reach is 1ms, past `max_age` at
	/// 20s, 10s after its publisher aborted group 2000, the only one above it. The relay was told
	/// that group is the largest at 11s, once `edit` changed any of that.
	fn old_behind_a_reported_largest(max_age: Duration, edit: impl FnOnce(&mut Case, &mut Report)) -> Vec<Rule> {
		let (mut case, mut report) = racing(
			Request::Subscribe(Subscription::default()),
			[answer(&[]), answer(&[]), answer(&[])],
		);
		report.truth.groups.remove(&1);
		report.truth.groups.insert(
			2000,
			Published {
				at: Duration::from_secs(2),
				frames: vec![(2000, "2000".to_string())],
				frame_at: vec![Duration::from_secs(2)],
				end: Some(Ended {
					at: Duration::from_secs(10),
					end: End::Aborted,
					reach: None,
				}),
			},
		);
		let exchange = |link: &str, at, order, value| Exchange {
			link: link.into(),
			live: vec![Some(max_age)],
			asks: vec![Ask {
				at: Duration::ZERO,
				order: 0,
				retire: Vec::new(),
				ranges: vec![live_range(0, max_age)],
				ages: Vec::new(),
			}],
			verdicts: vec![Timed {
				at: Duration::from_secs(at),
				order,
				value,
			}],
		};
		report.exchanges = vec![
			exchange("warm relay 0", 11, 1, Verdict::Start(0, Some(0), Some(2000))),
			exchange("read 0 Warm hop 0", 20, 1, Verdict::Old(0..1, max_age)),
		];
		edit(&mut case, &mut report);
		direct_verdicts(&case, &report)
	}

	const GAP: Duration = Duration::from_millis(1999);

	#[test]
	fn a_reported_largest_ages_a_group_by_time_even_aborted() {
		assert!(old_behind_a_reported_largest(GAP, |_, _| {}).is_empty());
		// It never arrived, so however long ago it was made says nothing.
		let past = GAP + Duration::from_millis(1);
		assert_eq!(old_behind_a_reported_largest(past, |_, _| {}), [Rule::Old]);
	}

	#[test]
	fn a_reported_largest_ages_nothing_once_skipped() {
		let skip = |report: &mut Report| {
			let group = report.truth.groups.get_mut(&2000).unwrap();
			group.end.as_mut().unwrap().end = End::Skipped;
		};
		assert_eq!(
			old_behind_a_reported_largest(GAP, |_, report| skip(report)),
			[Rule::Old]
		);
		// Until the relay hears of it.
		let unheard = old_behind_a_reported_largest(GAP, |case, report| {
			skip(report);
			case.latency = Duration::from_secs(9);
			report.truth.groups.get_mut(&2000).unwrap().end.as_mut().unwrap().at = Duration::from_secs(12);
		});
		assert!(unheard.is_empty());
	}

	#[test]
	fn a_largest_the_relay_was_not_told_ages_nothing() {
		let late = |_: &mut Case, report: &mut Report| report.exchanges[0].verdicts[0].at = Duration::from_secs(21);
		assert_eq!(old_behind_a_reported_largest(GAP, late), [Rule::Old]);
		let in_flight = |case: &mut Case, _: &mut Report| case.latency = Duration::from_secs(10);
		assert_eq!(old_behind_a_reported_largest(GAP, in_flight), [Rule::Old]);
		// Nor does what it told its own reader, or what a link that never fed it said.
		for link in ["read 0 Warm hop 0", "read 0 Cold hop 0", "warm relay 1"] {
			let elsewhere = |_: &mut Case, report: &mut Report| report.exchanges[0].link = link.into();
			assert_eq!(old_behind_a_reported_largest(GAP, elsewhere), [Rule::Old], "{link}");
		}
	}

	#[test]
	fn a_reported_largest_ages_no_group_that_never_said_where_it_ends() {
		let open = |_: &mut Case, report: &mut Report| report.truth.groups.get_mut(&0).unwrap().end = None;
		assert_eq!(old_behind_a_reported_largest(Duration::ZERO, open), [Rule::Old]);
	}
}

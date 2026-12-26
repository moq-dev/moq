//! The obligations each answer is held to.

use std::collections::BTreeMap;
use std::time::Duration;

use moq_net::track::Start;
use serde::{Deserialize, Serialize};

use super::script::{Case, End, Pace, Tune};
use super::wire::Verdict;
use super::world::{Asked, Closed, Delivered, Published, Report, Request, Sample, TOPOLOGIES, Topology};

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
		// Not settled yet: a reader's fold counts a group its upstream gave up as old as handed out,
		// which a max age widened since does not reopen: see
		// <https://github.com/moq-dev/moq/issues/13129>.
		if let Some(own) = read.live().flatten()
			&& (read.tunes.iter()).any(|(_, tune, _)| tune.max_age.is_none_or(|wide| own < wide))
		{
			for said in [&mut direct, &mut cold] {
				said.groups
					.retain(|start, _| warm.groups.contains_key(start) || !report.folded(*start));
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

	/// Whether it follows the live edge at `at`.
	fn follows(&self, at: Duration) -> bool {
		let Request::Subscribe(subscription) = &self.read else {
			return false;
		};
		let widened = self.tunes.iter().any(|(tuned, tune, _)| tune.widen && *tuned <= at);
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

/// A read gets every group it asked for that nothing gave up.
fn complete(case: &Case, report: &Report, name: &str, index: usize, topology: Topology, breaches: &mut Breaches) {
	let read = &report.reads[index];
	let answer = &read.answers[topology as usize];
	let tunes = read.tunes.iter().filter(|(_, _, by)| by.contains(&topology));
	let tunes: Vec<&Tune> = tunes.map(|(_, tune, _)| tune).collect();
	if read.cancelled.is_some() || report.truth.vanished.is_some() {
		return;
	}
	let Request::Subscribe(subscription) = &read.read else {
		return;
	};
	// Its narrowest budget over its life, as any of them may have given a group up.
	let live = read.live();
	let tuned = tunes.iter().filter(|_| live.is_some()).map(|tune| tune.max_age);
	let budget = tuned.chain(live).flatten().chain(case.max_age).min();
	// Where each range starts and the last start it may name.
	let ranges = subscription.ranges.iter().map(|range| {
		let floor = match range.start {
			// From where it resolved to, no later than the newest group.
			Start::Live { .. } => {
				let newest = report.truth.groups.keys().next_back().copied();
				let first = answer.groups.iter().map(|group| group.start).min();
				let placed = report.placed(index, topology);
				first.into_iter().chain(newest).chain(placed).min().unwrap_or(0)
			}
			// The group at that time, unless it is whole and over by then.
			Start::Time(time) => match report.truth.groups.range(..=time).next_back() {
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
		(floor, range.end)
	});
	let widened = tunes.iter().any(|tune| tune.widen).then_some((0, None));
	let ranges: Vec<(u64, Option<u64>)> = ranges.chain(widened).collect();
	if matches!(answer.end, Some(Err(_))) && report.lost(case, read) {
		return;
	}
	for (&start, group) in &report.truth.groups {
		let asked = |&(floor, end): &(u64, Option<u64>)| start >= floor && end.is_none_or(|end| start <= end);
		if !ranges.iter().any(asked) {
			continue;
		}
		let Some(ended) = &group.end else { continue };
		if matches!(ended.end, End::Aborted | End::Skipped) {
			continue;
		}
		// A range may be over before a late group is made, and a hole's drop is final to its reader.
		let late = live.is_none() || report.late(start);
		if group.at >= read.at && late {
			continue;
		}
		let next = report.truth.groups.range(start + 1..).next();
		if next.is_some() && budget.is_some_and(|budget| report.superseded(start).is_some_and(|age| age >= budget)) {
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
		// A publisher forgets giving up the starts no range holds any more, and answers afresh a
		// range asking for them again.
		let mut named = (!exchange.retired).then(Vec::new);
		for verdict in &exchange.verdicts {
			match verdict {
				Verdict::Start(..) => {}
				Verdict::End(at) => {
					let last = truth.groups.last_key_value().map_or(0, |(&start, _)| start + 1);
					breaches.hold(truth.finished.is_some() && *at == last, Rule::Finished, || {
						format!("{link}: ended the track at {at}, but its last group is below {last}")
					});
				}
				Verdict::Skip(span) => breaches.hold(skipped(report, span), Rule::Skipped, || {
					format!("{link}: skipped {span:?}, which no publisher did")
				}),
				Verdict::Drop(span) => once(link, named.as_mut(), span, breaches),
				Verdict::Old(span, max_age) => {
					once(link, named.as_mut(), span, breaches);
					breaches.hold(exchange.live.iter().flatten().next().is_some(), Rule::Old, || {
						format!("{link}: gave up {span:?} as old to a reader with no max age")
					});
					// A relay forwards what its upstream judged for a wider reader, but only of
					// groups that old, or past the publisher's own max age, which no reader's outlasts.
					let least = case.max_age.map_or(*max_age, |own| own.min(*max_age));
					for &start in truth.groups.range(span.clone()).map(|(start, _)| start) {
						let old = report.superseded(start).is_some_and(|age| age >= least);
						breaches.hold(old, Rule::Old, || {
							format!("{link}: gave up {start} past {max_age:?}, which it never was")
						});
					}
				}
			}
		}
	}
}

/// The ranges of a subscription are told of each start once, where `named` counts them.
fn once(
	link: &str,
	named: Option<&mut Vec<std::ops::Range<u64>>>,
	span: &std::ops::Range<u64>,
	breaches: &mut Breaches,
) {
	let Some(named) = named else {
		return;
	};
	let twice = named
		.iter()
		.find(|named| named.start < span.end && span.start < named.end);
	breaches.hold(twice.is_none(), Rule::Named, || {
		format!("{link}: gave up {span:?} after {twice:?}")
	});
	named.push(span.clone());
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
			(exchange.verdicts.iter()).find_map(|verdict| match verdict {
				Verdict::Start(0, start) => *start,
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
			.any(|verdict| match verdict {
				Verdict::Drop(span) | Verdict::Old(span, _) => span.contains(&start),
				_ => false,
			})
	}

	/// Whether a warm relay's live join was never told where it starts on some subscription.
	fn unplaced(&self) -> bool {
		(self.exchanges.iter()).any(|exchange| {
			let started = |verdict: &Verdict| matches!(verdict, Verdict::Start(..));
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

	/// Whether some hop on a warm path was told group `start` was too old for it.
	fn folded(&self, start: u64) -> bool {
		(self.exchanges.iter())
			.filter(|exchange| exchange.link.to_lowercase().contains("warm"))
			.flat_map(|exchange| &exchange.verdicts)
			.any(|verdict| matches!(verdict, Verdict::Old(span, _) if span.contains(&start)))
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
			&& self.reads.iter().any(|read| read.hops >= hops && read.follows(at))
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
		// One still open when the hop let its feed go is reset there, and arrives anew after.
		let reset = move |arrived: Duration, start: u64| {
			let open = self.truth.groups[&start]
				.end
				.as_ref()
				.is_none_or(|end| end.at > arrived);
			open && arrivals().any(|(again, key)| *key == start && *again > arrived)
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

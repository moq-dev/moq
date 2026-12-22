//! The obligations each answer is held to.

use std::collections::BTreeMap;
use std::time::Duration;

use moq_net::track::Start;

use super::script::{Case, End, Tune};
use super::wire::Verdict;
use super::world::{Answer, Asked, Closed, Delivered, Published, Report, Request, Sample, TOPOLOGIES, Topology};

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
pub fn same(case: &Case, report: &Report) {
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
			let dropped = report.truth.holes.iter().any(|hole| hole.contains(start));
			if dropped && group.at >= read.at {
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
				assert!(
					max_age
						.is_none_or(|max_age| (report.unspent(read.hops, start, group.at, max_age)).next().is_some()),
					"read {index} {read}: a warm relay served group {start} past the reader's max age"
				);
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
		// Not settled yet: a copy whose track ended on a route asked only for history places a live
		// join by the groups it holds, not the final one: see
		// <https://github.com/moq-dev/moq/issues/13128>.
		if case.twin && read.live().is_some() && report.short(read) {
			continue;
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
		assert_eq!(
			direct, cold,
			"read {index} {read}: a cold relay (right) answers unlike the publisher (left)"
		);
		assert_eq!(
			cold,
			warm,
			"read {index} {read}: a warm relay (right) answers unlike a cold one (left); it was told {:#?}",
			report.told(&format!("read {index}"))
		);
	}
}

/// A warm relay answers as a cold one does, but for the groups the max age still lets it serve.
pub fn fresh(case: &Case, report: &Report) {
	let max_age = case.max_age.expect("a finite max age");
	for (index, read) in report.reads.iter().enumerate() {
		let [_, cold, warm] = Said::all(report, read);
		let mut differs = false;
		for group in &read.answers[2].groups {
			if cold.groups.contains_key(&group.start) {
				continue;
			}
			differs = true;
			assert!(
				report.fresh(read.hops, group.start, group.at, max_age),
				"read {index} {read}: a warm relay served group {} past its max age, which a cold one refuses",
				group.start
			);
		}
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
			assert!(
				expired || got == Some(said) || outlived || further,
				"read {index} {read}: a warm relay lost group {start} a cold one serves: {got:?} for {said:?}"
			);
		}
		// Not settled yet: a relay that got a group again over a new route may never answer a bounded
		// range from a time: see <https://github.com/moq-dev/moq/issues/13164>.
		if warm.end.is_none() && report.regained(read) {
			continue;
		}
		// A read served from cache ends as the publisher would have ended it back then, unless a
		// relay that knew what it asked for was over spared it a lookup that failed since.
		if !differs && !(matches!(warm.end, Some(Ok(()))) && report.lost(case, read)) {
			assert_eq!(
				cold.end,
				warm.end,
				"read {index} {read}: a warm relay (right) ends unlike a cold one (left); it was told {:#?}",
				report.told(&format!("read {index}"))
			);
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
pub fn lawful(case: &Case, report: &Report) {
	for (index, read) in report.reads.iter().enumerate() {
		for (answer, topology) in read.answers.iter().zip(TOPOLOGIES) {
			let name = format!("read {index} {read} {topology:?}");
			for (at, group) in answer.groups.iter().enumerate() {
				let twice = answer.groups[..at].iter().any(|other| other.start == group.start);
				assert!(!twice, "{name}: group {} came twice", group.start);
				content(report, &name, group);
			}
			ending(report, &name, answer);
			complete(case, report, &name, read, topology);
		}
	}
	verdicts(case, report);
}

/// A delivered group is what the publisher wrote: its frames in order, and only its own end.
fn content(report: &Report, name: &str, group: &Delivered) {
	let start = group.start;
	let published = report.truth.groups.get(&start);
	let published = published.unwrap_or_else(|| panic!("{name}: group {start} was never published"));
	let wrote = published.frames.get(group.from as usize..).unwrap_or_default();
	assert!(
		wrote.starts_with(&group.frames),
		"{name}: group {start} has frames {:?} from {}, but the publisher wrote {wrote:?}",
		group.frames,
		group.from
	);
	let Some(Closed::Clean(reach)) = group.end else { return };
	let Some(ended) = &published.end else {
		panic!("{name}: group {start} ended, but the publisher left it open")
	};
	match reach {
		Some(reach) => {
			assert_eq!(ended.reach, Some(reach), "{name}: group {start} reaches elsewhere");
			assert_eq!(
				wrote.len(),
				group.frames.len(),
				"{name}: group {start} is whole without all its frames"
			);
		}
		// Ended without saying where: a relay ends a copy it could not complete this way too.
		None => assert!(
			matches!(ended.end, End::Closed) || wrote.len() > group.frames.len(),
			"{name}: group {start} lost the end the publisher declared"
		),
	}
}

fn ending(report: &Report, name: &str, answer: &Answer) {
	let truth = &report.truth;
	if let Some(Ok(())) = answer.end {
		let bounded = name.contains("Fetch") || name.contains("bounded");
		assert!(
			bounded || truth.finished.is_some(),
			"{name}: the track ended before its publisher ended it"
		);
	}
}

/// A read gets every group it asked for that nothing gave up.
fn complete(case: &Case, report: &Report, name: &str, read: &Asked, topology: Topology) {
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
	let floor = match live {
		// From where it resolved to.
		Some(_) => answer.groups.iter().map(|group| group.start).min().unwrap_or(u64::MAX),
		None => match subscription.ranges[0].start {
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
		},
	};
	let ceiling = match tunes.iter().any(|tune| tune.widen) {
		true => None,
		false => subscription.ranges[0].end,
	};
	if matches!(answer.end, Some(Err(_))) && report.lost(case, read) {
		return;
	}
	for (&start, group) in report.truth.groups.range(floor..) {
		if ceiling.is_some_and(|end| start > end) {
			break;
		}
		let Some(ended) = &group.end else { continue };
		if matches!(ended.end, End::Aborted | End::Skipped) {
			continue;
		}
		// A range may be over before a late group is made, and a hole's drop is final to its reader.
		let late = live.is_none() || report.truth.holes.iter().any(|hole| hole.contains(&start));
		if group.at >= read.at && late {
			continue;
		}
		let next = report.truth.groups.range(start + 1..).next();
		if next.is_some() && budget.is_some_and(|budget| report.superseded(start).is_some_and(|age| age >= budget)) {
			continue;
		}
		// A relay may evict a group before it sends it, but has to say so.
		if case.capacity.is_some() && report.gave_up(name, start) {
			continue;
		}
		let got = answer.groups.iter().find(|got| got.start == start);
		let whole = got.is_some_and(|got| {
			matches!(got.end, Some(Closed::Clean(_))) && got.from as usize + got.frames.len() == group.frames.len()
		});
		assert!(
			whole,
			"{name}: owed group {start}, which nothing gave up, but got {answer:?} at {:?}; it was told {:#?}",
			report.ended,
			report.told(name),
		);
	}
}

/// What a relay was told, and what it told its readers.
fn verdicts(case: &Case, report: &Report) {
	let truth = &report.truth;
	for exchange in &report.exchanges {
		let link = &exchange.link;
		// A publisher forgets giving up the starts no range holds any more, and answers afresh a
		// range asking for them again.
		let mut named = (!exchange.retired).then(Vec::new);
		let mut end = None;
		for verdict in &exchange.verdicts {
			match verdict {
				Verdict::Start(..) => {}
				Verdict::End(at) => {
					assert!(truth.finished.is_some(), "{link}: ended a track its publisher did not");
					let last = truth.groups.last_key_value().map_or(0, |(&start, _)| start + 1);
					assert!(
						*at >= last,
						"{link}: ended the track at {at}, below its last group {last}"
					);
					assert_eq!(*end.get_or_insert(*at), *at, "{link}: ended the track twice");
				}
				Verdict::Skip(span) => {
					for (start, group) in truth.groups.range(span.clone()) {
						let retracted = group.end.as_ref().is_some_and(|end| end.end == End::Skipped);
						assert!(retracted, "{link}: skipped group {start}, which was published");
					}
					assert!(
						skipped(report, span.clone()),
						"{link}: skipped {span:?}, which no publisher did"
					);
				}
				Verdict::Drop(span) => once(link, named.as_mut(), span),
				Verdict::Old(span, max_age) => {
					once(link, named.as_mut(), span);
					assert!(
						exchange.live.iter().flatten().next().is_some(),
						"{link}: gave up {span:?} as old to a reader with no max age"
					);
					// A relay forwards what its upstream judged for a wider reader, but only of
					// groups that old, or past the publisher's own max age, which no reader's outlasts.
					let least = case.max_age.map_or(*max_age, |own| own.min(*max_age));
					for (&start, _) in truth.groups.range(span.clone()) {
						assert!(
							report.superseded(start).is_some_and(|age| age >= least),
							"{link}: gave up {start} past {max_age:?}, which it never was"
						);
					}
					if let Some((&start, _)) = truth.groups.last_key_value() {
						let newest = span.contains(&start) && truth.groups[&start].end.is_some();
						assert!(!newest, "{link}: gave up the newest group {start} as old");
					}
				}
			}
		}
	}
}

/// The ranges of a subscription are told of each start once, where `named` counts them.
fn once(link: &str, named: Option<&mut Vec<std::ops::Range<u64>>>, span: &std::ops::Range<u64>) {
	let Some(named) = named else {
		return;
	};
	let twice = named
		.iter()
		.find(|named| named.start < span.end && span.start < named.end);
	assert!(twice.is_none(), "{link}: gave up {span:?} after {twice:?}");
	named.push(span.clone());
}

/// Whether the publisher ruled out every start of `span`, by skipping it or by a group that
/// covers it.
fn skipped(report: &Report, span: std::ops::Range<u64>) -> bool {
	let truth = &report.truth;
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
	/// Whether the last hop of the read `name` names was told it won't get group `start`.
	fn gave_up(&self, name: &str, start: u64) -> bool {
		self.told(name)
			.iter()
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
			Request::Subscribe(subscription) => (subscription.ranges.iter())
				.find_map(|range| match range.start {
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

	/// Whether some hop on a warm path was told group `start` was too old for it.
	fn folded(&self, start: u64) -> bool {
		(self.exchanges.iter())
			.filter(|exchange| exchange.link.to_lowercase().contains("warm"))
			.flat_map(|exchange| &exchange.verdicts)
			.any(|verdict| matches!(verdict, Verdict::Old(span, _) if span.contains(&start)))
	}

	/// Whether the track ended before `read`, with a warm relay on its way holding some of its
	/// groups but not the last.
	fn short(&self, read: &Asked) -> bool {
		let last = self.truth.groups.keys().next_back();
		self.truth.finished.is_some_and(|at| at <= read.at)
			&& self.arrivals[..read.hops].iter().any(|arrivals| {
				let held = arrivals.iter().filter(|(at, _)| *at < read.at);
				held.clone().next().is_some() && held.clone().all(|(_, group)| Some(group) != last)
			})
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

	/// Whether `read` ends and starts from a time, with a warm relay on its way having got some
	/// group twice before it.
	fn regained(&self, read: &Asked) -> bool {
		let Request::Subscribe(subscription) = &read.read else {
			return false;
		};
		(subscription.ranges.iter()).any(|range| matches!(range.start, Start::Time(_)) && range.end.is_some())
			&& self.arrivals[..read.hops].iter().any(|arrivals| {
				let mut seen = std::collections::BTreeSet::new();
				(arrivals.iter().filter(|(at, _)| *at < read.at)).any(|(_, group)| !seen.insert(group))
			})
	}

	/// What crossed the links of the read `name` names.
	fn told(&self, name: &str) -> Vec<&super::wire::Exchange> {
		let read: Vec<&str> = name.split(' ').take(2).collect();
		let read = format!("{} ", read.join(" "));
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
		(self.truth.groups.range(start + 1..)).any(|(_, group)| group.at + max_age <= at)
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
				if subscription.ranges.iter().all(|range| range.end.is_some()) {
					write!(f, " bounded")?;
				}
				write!(f, " ({:?})", subscription.ranges)
			}
		}
	}
}

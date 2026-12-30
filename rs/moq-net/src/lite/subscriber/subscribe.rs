use super::*;

/// The ranges a SUBSCRIBE carries for `subscription`, each at its own priority and order,
/// without the empty ones.
///
/// A group ID is the group's start, so a time anchor goes out as the group ID it names,
/// on every version: a time start as the start, from the frame it resumes at (see
/// [`Subscription::resume`]), and a time end as the exclusive group past it, which lite-07
/// carries as the inclusive time again (see [`lite::Anchor::Absolute`]), or before the frame
/// it is capped at (see [`Subscription::cap`]). A placed live join goes out as
/// [`lite::Anchor::Joined`] from the frame it resumes at too, which only lite-07 carries: the
/// narrowing below makes it a time start first on an older wire.
/// `None` when nothing is left to ask for, which no wire can say. The caller narrows a
/// subscription for a wire without ranges to the one span it carries first (see
/// [`wire_span`]).
///
/// A wire without ranges reads a start as the first group at or after it, so a time start
/// between two groups misses the one containing it there.
pub(super) fn wire_ranges(subscription: &Subscription, ranged: bool) -> Option<Vec<lite::Range>> {
	let mut ranges = Vec::with_capacity(subscription.ranges.len());
	// A switch resumes the group it starts at past the frames the readers hold.
	let resumed = |group| match subscription.resume {
		Some(resume) if resume.group == group => resume,
		_ => Position::group(group),
	};
	for (index, range) in (0..).zip(&subscription.ranges) {
		if range.is_empty() {
			continue;
		}
		// One from the oldest group goes upstream with no start, for the max age to place there,
		// and a live join as itself, for the upstream to place, or where it was already placed.
		let start = match (range.start, subscription.placed.get(&index)) {
			(track::Start::Live { max, .. }, Some(group)) => Some(lite::Anchor::Joined {
				at: resumed(*group),
				max,
			}),
			(track::Start::Oldest, _) => None,
			(track::Start::Live { max, .. }, None) => Some(lite::Anchor::live(max)),
			// Exact group placement (Position) or pre-lite-07 wire (which has no Time anchor).
			(track::Start::Time(_), Some(group)) => Some(lite::Anchor::Absolute(resumed(*group))),
			(track::Start::Time(time), None) if !ranged => Some(lite::Anchor::Absolute(resumed(time))),
			// Lite-07 Time anchor: containment lookup, unless resuming mid-group at that exact start.
			(track::Start::Time(time), None) => match subscription.resume {
				Some(resume) if resume.group == time && resume.frame != 0 => Some(lite::Anchor::Absolute(resume)),
				_ => Some(lite::Anchor::Time(time)),
			},
		};
		// A switch caps the copy it replaces where the new one resumes, before a frame of the
		// group it ends at.
		let end = range.end.and_then(|time| match subscription.cap {
			Some(cap) if cap.group == time && cap.frame != 0 => Some(lite::Anchor::Absolute(cap)),
			_ if ranged => (time < u64::MAX).then_some(lite::Anchor::Time(time)),
			_ => Some(lite::Anchor::Absolute(Position::group(time.checked_add(1)?))),
		});
		ranges.push(lite::Range {
			start,
			end,
			priority: range.priority,
			order: range.order,
		});
	}
	(!ranges.is_empty()).then_some(ranges)
}

/// `subscription` narrowed to the one span a wire without ranges carries, which the
/// subscribers' own reads narrow again.
///
/// It starts at the lowest start. A subscription with only ranges without a start asks with
/// none, which a pre-06 publisher reads as the latest group and a lite-06 one as no floor,
/// under the widest max age among them, the one `Subscriber Max Age` the wire carries: a
/// live join (see [`track::Start::live`]), or none while a range from the oldest group asks for
/// history. One mixing the two asks from group 0,
/// history, since no single start covers both: the latest group may sit below the start.
///
/// It ends at a group's end, never at a Position: a publisher without ranges caps its cursor
/// there and FINs the group, which would read as the group finishing short. A copy a switch
/// replaces sends its boundary group whole there instead (see [`Subscription::cap`]).
pub(super) fn wire_span(mut subscription: Subscription) -> Subscription {
	subscription.cap = None;
	let start = match subscription.start() {
		Some(start) => Some(start),
		None if subscription.times().any(|(_, time)| time.is_some()) => Some(0),
		None => None,
	};
	let max = subscription.max_age();
	let mut span = subscription.with_start(start);
	for range in &mut span.ranges {
		if let (track::Start::Oldest, Some(max)) = (range.start, max) {
			range.start = track::Start::live(Some(max));
		}
	}
	span
}

/// A Subscribe Stream, whose send half ends first when a subscriber wants nothing more.
pub(super) struct SubscribeStream {
	/// `None` once our FIN went out: no update follows it.
	pub(super) writer: Option<Writer<crate::transport::boxed::SendStream, Version>>,
	pub(super) reader: Reader<crate::transport::boxed::RecvStream, Version>,
}

impl From<Stream<Transport, Version>> for SubscribeStream {
	fn from(stream: Stream<Transport, Version>) -> Self {
		Self {
			writer: Some(stream.writer),
			reader: stream.reader,
		}
	}
}

impl SubscribeStream {
	/// Poll until every buffered update hit the stream, at once when none can follow our FIN.
	pub(super) fn poll_flush(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		match &mut self.writer {
			Some(writer) => writer.poll_flush(waiter),
			None => Poll::Ready(Ok(())),
		}
	}

	/// Whether an update may still be buffered: none waits, and our FIN has not gone out.
	pub(super) fn is_ready(&self) -> bool {
		self.writer.as_ref().is_some_and(Writer::is_flushed)
	}

	/// Queue our FIN, which arrives whether or not the stream is kept.
	pub(super) fn finish(&mut self) -> Result<(), Error> {
		match self.writer.take() {
			Some(writer) => writer.closing().map(drop),
			None => Ok(()),
		}
	}

	/// Reset an unfinished send half with `err`.
	pub(super) fn abort_writer(&mut self, err: &Error) {
		if let Some(writer) = self.writer.take() {
			writer.abort(err);
		}
	}
}

/// The at-most-one live upstream subscription: its control stream plus the params
/// echoed in every SUBSCRIBE_UPDATE.
pub(super) struct SubStream {
	pub(super) stream: SubscribeStream,
	pub(super) answers: super::super::Answers,
	pub(super) id: u64,
	/// The `Subscriber Max Age` a wire before lite-07 carries, echoed in every
	/// SUBSCRIBE_UPDATE; refreshed as the downstream aggregate changes.
	pub(super) max_delay: Option<Duration>,
	/// A legacy DROP can cross an update, so only the narrowest finite max ever asked is safe.
	pub(super) drop_budget: Option<Duration>,
	/// Before lite-07, the exclusive group end the SUBSCRIBE and each SUBSCRIBE_UPDATE asked,
	/// `None` once one followed the live edge or two ended apart: the cap a stale drop is
	/// recorded within, so a reader capped alike settles on it. The wire does not say which
	/// update a drop crossed, so a cap that ever varied settles no capped reader. A lite-07
	/// publisher judges against every group it holds, so its drops have none.
	pub(super) stale_cap: Option<u64>,
	/// The lowest absolute start among the ranges, or `None` when one counts back from
	/// the latest group: the floor below which nothing is asked for.
	pub(super) start: Option<u64>,
	/// The ranges on the wire by Range ID, never empty: the demand's, its probes, then the
	/// fills'.
	pub(super) live: lite::LiveRanges,
	/// The demand the ranges ask for, `None` when they ask only for fills.
	pub(super) demand: Option<Subscription>,
	/// Whether the original demand contained a live join, even when a pre-lite-07 wire
	/// collapsed it into an absolute span beside history.
	pub(super) has_live_join: bool,
	/// The Range IDs of the fills' ranges; the rest are the demand's, which alone set where
	/// the live feed is. Held by ID, since a fill may ask for exactly what a demand range does,
	/// and until SUBSCRIBE_START even once retired, since it answers every range the
	/// SUBSCRIBE carried.
	pub(super) fill_ids: std::collections::BTreeSet<u64>,
	/// The Range IDs of the probes: a range of its own from each time start the copy's readers
	/// wait on (see [`Subscription::asks`]), asking only where the publisher starts it. Like a
	/// fill's, it says nothing of where the live feed is. Held until SUBSCRIBE_START even once
	/// retired, as [`Self::fill_ids`] is.
	pub(super) probe_ids: std::collections::BTreeSet<u64>,
	/// The groups the ranges ask for fills.
	pub(super) fill_groups: rangemap::RangeSet<u64>,
	pub(super) priority: i8,
	pub(super) order: crate::track::Order,
	/// The start the SUBSCRIBE itself carried, fixed for the stream's life. A
	/// SUBSCRIBE_START describes this demand and no fresh one follows an update,
	/// so a buffered START only applies while `start` still equals it: while the
	/// start sits elsewhere the request-tracked floor stands instead, and demand
	/// returning here makes the declaration valid again.
	pub(super) requested: Option<u64>,
	/// Before lite-07, the exclusive group end the SUBSCRIBE itself carried, as [`cap_of`]
	/// reads it.
	pub(super) requested_cap: Option<u64>,
	/// See [`Request::reopened`].
	pub(super) reopened: bool,
	/// The groups received for this subscription, shared with its [`TrackEntry`].
	pub(super) tail: kio::Producer<Tail>,
	/// The first group the publisher serves, once SUBSCRIBE_START says: `Some(None)` when it
	/// starts no range.
	pub(super) started: Option<Option<u64>>,
	/// Whether a lite-07 SUBSCRIBE_START took the copy live: later ones only move its edge.
	pub(super) went_live: bool,
	/// The tail of a lite-07 subscription whose publisher sent SUBSCRIBE_END: once it
	/// settles the copy finishes and FINs, while demand and responses keep flowing meanwhile.
	pub(super) finishing: Option<Settle>,
	/// A pipelined subscription's group streams stay parked until the responses that beat the
	/// accept are read, as they would have been without the wait: a SUBSCRIBE_START says where
	/// the feed starts before its first group does.
	pub(super) parked: bool,
	/// Where each live range's SUBSCRIBE_START says its delivery starts, by
	/// Range ID, `None` for one with nothing to deliver.
	pub(super) starts: std::collections::BTreeMap<u64, Option<u64>>,
	/// The narrowest max age each live join range was asked under before the one it asks now, by
	/// Range ID: an update never reopens a group the publisher dropped under it.
	pub(super) join_budgets: std::collections::BTreeMap<u64, Duration>,
	/// The [`track::Producer::drops_revision`] each live range was asked at, by Range ID: the
	/// SUBSCRIBE's ranges, then each update's.
	pub(super) asked: std::collections::BTreeMap<u64, u64>,
	/// The Range IDs whose SUBSCRIBE_START named a group the publisher skipped since they were
	/// asked, so it places no time (see [`Self::withdraw`]).
	pub(super) withdrawn: std::collections::BTreeSet<u64>,
	pub(super) doubts: Doubts,
	/// What [`Self::declare`] last declared on the copy, so an unchanged one is not declared
	/// again: each declaration restarts the grace of the gaps above it.
	pub(super) declared: Option<(Option<u64>, bool)>,
	/// The track's exclusive end (SUBSCRIBE_END), once declared.
	pub(super) end: Option<lite::SubscribeEnd>,
	/// The refresh join's wanted group, restated in every SUBSCRIBE_UPDATE.
	pub(super) wanted: Option<u64>,
	/// A newer wanted group held until the live joins out when it was first seen are answered.
	pub(super) held: Option<HeldRefresh>,
	/// Whether [`Self::fed`] may have changed since the last [`track::Producer::set_fed_beside`].
	pub(super) fed_dirty: bool,
	/// Until the publisher's first response, what the source must still hold: a SUBSCRIBE
	/// without an identity resolves whichever one wins the path when it arrives, so one
	/// still unanswered once another identity takes the path may be answered by it.
	pub(super) unanswered: Option<crate::model::broadcast::RequestValidity>,
	/// Holds the session busy for as long as the subscription is open.
	pub(super) _working: crate::session::Working,
}

/// A refresh request a relay holds back: the wanted group it asks for, and the Range ID next
/// assigned once the update that saw it was edited, below which every live join answers first.
#[derive(Clone, Copy)]
pub(super) struct HeldRefresh {
	pub(super) wanted: u64,
	pub(super) before: u64,
}

/// The answers a copy withdrew, as the publisher skipped the group each names since its range was
/// asked. The copy [watches](track::Producer::watch_skips) that group from the answer on, so the same
/// answer from a range asked later stands until the group itself is skipped, whatever else is. That
/// happens once, so a time is asked again at most twice for each group it is placed at: once in doubt,
/// as a skip the copy had no room to remember may have named the group, and once for certain.
#[derive(Default)]
pub(super) struct Doubts {
	/// The start last withdrawn by time, watched while the time is asked again.
	times: std::collections::BTreeMap<u64, u64>,
	/// The [`track::Producer::retractions`] last seen.
	retractions: u64,
}

/// The group an answer names as the one containing `time`: none when it starts past it.
fn containing(time: u64, start: Option<u64>) -> Option<u64> {
	start.filter(|start| *start <= time)
}

impl Doubts {
	/// Watch the groups `answers` name for their times, and those withdrawn: call it before each pass
	/// over them, so a withdrawn one is watched before its time is asked again.
	pub(super) fn watch(&self, serving: &track::Producer, answers: impl Iterator<Item = (u64, Option<u64>)>) {
		let named = answers.filter_map(|(time, start)| containing(time, start));
		serving.watch_skips(named.chain(self.times.values().copied()));
	}

	/// Whether the answer placing `time` at `start`, from a range asked at drops `asked`, names as
	/// the group containing it one [skipped since](track::Producer::skipped_since).
	pub(super) fn withdraw(&mut self, serving: &track::Producer, time: u64, start: Option<u64>, asked: u64) -> bool {
		let Some(start) = containing(time, start).filter(|start| serving.skipped_since(*start, asked)) else {
			return false;
		};
		self.times.insert(time, start);
		true
	}

	/// Whether the copy withdrew a report since the last call, which the answers that stand repeat.
	pub(super) fn retracted(&mut self, serving: &track::Producer) -> bool {
		let retractions = serving.retractions();
		std::mem::replace(&mut self.retractions, retractions) != retractions
	}

	/// Forget the times `keep` refuses.
	pub(super) fn retain(&mut self, keep: impl Fn(u64) -> bool) {
		self.times.retain(|time, _| keep(*time));
	}
}

impl SubStream {
	/// Before lite-07, the end of the range the SUBSCRIBE asked, once its publisher ended the track
	/// past it with nothing from there on sent: all the subscription accounts for. An update
	/// raising the end may have crossed the FIN, which only a group past it disproves.
	pub(super) fn short(&self) -> Option<u64> {
		let cap = self.requested_cap.filter(|_| self.demand.is_some())?;
		let ended = self.end.as_ref().is_some_and(|end| cap < end.group);
		let beyond = self.tail.read().accounted(cap..u64::MAX).next().is_some();
		(ended && !beyond).then_some(cap)
	}

	/// The feed accounted for every group the SUBSCRIBE asked, up to `cap`.
	pub(super) fn settle(&self, serving: &track::Producer, cap: u64) {
		let asked = track::Settled {
			// One reopened from the newest group held was asked without a start.
			start: self.requested.filter(|_| !self.reopened),
			end: cap,
			budget: track::budget(self.drop_budget),
			ended: self.end.is_some(),
		};
		serving.settle_range(asked, self.stale_cap);
	}

	/// Settle a feed whose SUBSCRIBE_START sits past the range the SUBSCRIBE asked: it brings
	/// nothing until an update widens it, so the copy waits idle, or the grace of a declared end
	/// would pass and read it as whole. Returns whether it is settled with the track ended.
	pub(super) fn settle_unserved(&self, serving: &mut track::Producer) -> bool {
		if self.demand.is_some()
			&& let Some(cap) = self.requested_cap
			// An update already widened it: the feed serves the groups past the range.
			&& cap_of(&self.live) == Some(cap)
			&& self.started.flatten().is_some_and(|started| started >= cap)
		{
			self.settle(serving, cap);
			serving.set_idle();
			return self.end.is_some();
		}
		false
	}

	/// Whether a lite-07 publisher still owes SUBSCRIBE_START once it ended the track: it
	/// answers even when no group resolved the start, unless nothing was asked below the end.
	pub(super) fn awaits_start(&self) -> bool {
		self.started.is_none() && self.end.as_ref().is_some_and(|end| end.group > self.start.unwrap_or(0))
	}

	/// Lite-07's declaration of where the live feed starts: the lowest start the demand's live
	/// ranges report, or the requested floor, pending, while SUBSCRIBE_START or a range's
	/// SUBSCRIBE_START has yet to say where one starts. A range added once the feed started
	/// leaves it standing while it can't start below it (see [`starts_past`]). `None` before
	/// lite-07, whose one start describes only the SUBSCRIBE's demand, and while the ranges ask
	/// only for fills.
	pub(super) fn feed_start(&self) -> Option<(Option<u64>, bool)> {
		if !self.live.reports_starts() || self.demand.is_none() {
			return None;
		}
		let feeding = || self.live.iter().filter(|(id, _)| self.feeds(*id));
		let mut start: Option<u64> = None;
		let mut unanswered = false;
		for (id, _) in feeding() {
			match self.starts.get(&id) {
				// A range with no group there serves nothing to start from.
				Some(Some(at)) => start = Some(start.map_or(*at, |start| start.min(*at))),
				Some(None) => {}
				None => unanswered = true,
			}
		}
		let lower = |range: &lite::Range| match (self.started, start) {
			(Some(_), Some(start)) => !starts_past(range, start),
			_ => true,
		};
		if unanswered && feeding().any(|(id, range)| !self.starts.contains_key(&id) && lower(range)) {
			return Some((self.start, true));
		}
		Some((start, self.started.is_none()))
	}

	/// The lowest start the publisher reported so far for a range feeding the copy with no end: the
	/// feed serves every group from there on, wherever the ranges still unanswered start.
	pub(super) fn fed_from(&self) -> Option<u64> {
		(self.live.iter())
			.filter(|(id, range)| range.end.is_none() && self.feeds(*id))
			.filter_map(|(id, _)| *self.starts.get(&id)?)
			.min()
	}

	/// Tell the copy where the publisher started each live range: one asked from a time, or
	/// from the oldest group as time 0, which a reader's time start there resolves to when the
	/// copy can't place it among its groups; and [`Self::oldest`]. Lite-07 only, where each
	/// range's start is reported.
	pub(super) fn report_starts(&mut self, serving: &track::Producer) {
		if !self.live.reports_starts() {
			return;
		}
		let revision = serving.drops_revision();
		let withdrawn = self.withdraw(serving);
		let mut times = Vec::new();
		for (id, range) in self.live.iter().filter(|(id, _)| !self.withdrawn.contains(id)) {
			let (Some(&start), Some(asked)) = (self.starts.get(&id), asked_from(range)) else {
				continue;
			};
			// Whether a range with no group to deliver says its publisher held none at or before
			// its reach: only one whose end takes in the group containing its time, which a
			// range that ends before its time may not, and an open one always does.
			let reaches = match range.end {
				Some(lite::Anchor::Absolute(end)) if end.frame == 0 => end.group > asked,
				Some(lite::Anchor::Absolute(end)) => end.group >= asked,
				Some(lite::Anchor::Time(end)) => end >= asked,
				Some(lite::Anchor::Live { .. } | lite::Anchor::Joined { .. }) => false,
				None => true,
			};
			// One with no group to deliver says nothing of its time unless it reaches it.
			if start.is_some() || reaches {
				times.push((asked, start));
			}
		}
		serving.time_starts(times);
		serving.report_oldest(self.oldest());
		// A skip recorded meanwhile found none of these to withdraw.
		if withdrawn || serving.drops_revision() != revision {
			serving.ask_again();
		}
	}

	/// Note `revision` as when the ranges just added were asked.
	fn asked_at(&mut self, revision: u64) {
		let live = &self.live;
		self.asked.retain(|id, _| live.get(*id).is_some());
		for (id, _) in live.iter() {
			self.asked.entry(id).or_insert(revision);
		}
		let times: std::collections::BTreeSet<u64> = live.iter().filter_map(|(_, range)| asked_from(range)).collect();
		self.doubts.retain(|time| times.contains(&time));
	}

	/// Withdraw each answer naming, as the group containing its time, one the publisher
	/// [skipped](track::Producer::skipped_since) since the range was asked, whichever the copy
	/// heard first, so no [report](Self::report_starts) repeats it. Returns whether any was.
	pub(super) fn withdraw(&mut self, serving: &track::Producer) -> bool {
		let answers = (self.live.iter()).filter_map(|(id, range)| Some((asked_from(range)?, *self.starts.get(&id)?)));
		self.doubts.watch(serving, answers);
		let before = self.withdrawn.len();
		for (id, range) in self.live.iter() {
			let asked = self.asked.get(&id).copied().unwrap_or(0);
			if let Some(time) = asked_from(range)
				&& let Some(&start) = self.starts.get(&id)
				&& !self.withdrawn.contains(&id)
				&& self.doubts.withdraw(serving, time, start, asked)
			{
				self.withdrawn.insert(id);
			}
		}
		self.withdrawn.len() != before
	}

	/// The oldest group the publisher said it holds, answering the live ranges that reach back
	/// to it, whatever max age each asks: where every live join of the copy's readers starts.
	/// `None` while no live range reaches back, or none is answered. Lite-07 only.
	///
	/// One [reopened](Request::reopened) from its newest group names none below it, so its
	/// readers fill from group 0 on, whose publisher says which it holds.
	pub(super) fn oldest(&self) -> Option<track::Oldest> {
		let every = |(id, range): (u64, &lite::Range)| {
			range.end.is_none() && matches!(range.start, Some(lite::Anchor::Time(_))) && self.starts.contains_key(&id)
		};
		if self.reopened && self.live.iter().any(every) {
			return Some(track::Oldest {
				group: 0,
				through: None,
			});
		}
		(self.live.iter())
			.filter(|(_, range)| matches!(range.start, None | Some(lite::Anchor::Live { latest: false, .. })))
			.filter_map(|(id, range)| {
				let through = through(range.end);
				// Holding nothing through its end, the publisher's oldest group is past it.
				let group = (*self.starts.get(&id)?).or_else(|| through?.checked_add(1))?;
				Some(track::Oldest { group, through })
			})
			.reduce(|a, b| track::Oldest {
				group: a.group.min(b.group),
				through: a.through.zip(b.through).map(|(a, b)| a.max(b)),
			})
	}

	/// How far the demand's live ranges the publisher answered follow the live edge. `None` while none
	/// does: bounded history alone says nothing of the groups published since. Lite-07 only.
	pub(super) fn latest(&self) -> Option<track::Latest> {
		(self.live.iter())
			.filter(|(id, range)| range.follows_live() && self.feeds(*id) && self.starts.contains_key(id))
			.map(|(_, range)| track::Latest {
				through: through(range.end),
			})
			.reduce(|a, b| track::Latest {
				through: a.through.zip(b.through).map(|(a, b)| a.max(b)),
			})
	}

	/// Declare on the copy where the live feed starts, by [`Self::feed_start`], so a reader
	/// waiting on each group in key starts there rather than at whatever arrives first.
	pub(super) fn declare(&mut self, serving: &mut track::Producer) {
		let Some(next) = self.feed_start() else {
			return;
		};
		if self.declared.replace(next) == Some(next) {
			return;
		}
		let _ = match next {
			(start, true) => serving.request_start(start),
			(Some(start), false) => serving.start_resolved(start),
			(None, false) => serving.start_at(None),
		};
	}

	/// `largest`, when this bounded subscription's ranges, as SUBSCRIBE_START resolved them,
	/// stop short of it, so the feed never delivers it. The range and arrival ledger then wait
	/// for the groups it owes instead of an edge outside the requested history. A feed that
	/// serves Largest waits for it, so an old cache is judged against that edge. A range still
	/// unanswered is not waited on: going live is decided once, and it may yet answer with no
	/// group, which would leave the wait unreleased, while the recorded Largest still bounds reads.
	pub(super) fn never_serves(&self, largest: Option<Position>) -> Option<Position> {
		largest.filter(|largest| {
			self.live.iter().all(|(_, range)| range.end.is_some())
				&& self
					.spans()
					.is_none_or(|spans| !spans.iter().any(|span| span.contains(&largest.group)))
		})
	}

	/// Where the live range `id` delivers from, `None` while nothing says yet, and `Some(None)`
	/// for a range with no group to deliver.
	///
	/// Lite-07 reports every range's start: SUBSCRIBE_START the SUBSCRIBE's, and
	/// SUBSCRIBE_START each one an update added. Before it, the one start describes the
	/// SUBSCRIBE's range, so a range an update replaced it with delivers from its absolute
	/// start, or else from where delivery started.
	fn range_start(&self, id: u64, range: &lite::Range) -> Option<Option<u64>> {
		if let Some(start) = self.starts.get(&id) {
			return Some(*start);
		}
		if self.live.reports_starts() {
			return None;
		}
		match range.start {
			Some(lite::Anchor::Absolute(start)) => Some(Some(start.group)),
			Some(lite::Anchor::Time(time)) => Some(Some(time)),
			_ => self.started.flatten().or(self.start).map(Some),
		}
	}

	/// Whether the publisher has yet to say where the live join or time start of `range` falls, while
	/// it `placed` another of the demand's ranges or answered one asked after it, even one retired
	/// since. It may wait on an open group below, or a group yet to come, for as long as that takes,
	/// which no other read may wait out. Otherwise the range is all that feeds the copy, so a read of
	/// history waits for its answer.
	fn withheld(&self, id: u64, range: &lite::Range, placed: bool) -> bool {
		matches!(range.start, Some(lite::Anchor::Live { .. } | lite::Anchor::Time(_)))
			&& !self.starts.contains_key(&id)
			&& (placed || self.last_answered().is_some_and(|answered| answered > id))
	}

	/// The newest of the demand's ranges the publisher answered, even one retired since.
	fn last_answered(&self) -> Option<u64> {
		self.starts.keys().rev().copied().find(|id| self.feeds(*id))
	}

	/// Where each bounded range delivers, as its reported start resolved it, up to its end.
	/// `None` when a range is open, or nothing says yet where one starts.
	fn spans(&self) -> Option<Vec<std::ops::Range<u64>>> {
		self.live
			.iter()
			.map(|(id, range)| {
				range.end?;
				let end = through(range.end).map_or(0, |last| last.saturating_add(1));
				// Each range's own start accounts for its skipped prefix.
				let start = self.range_start(id, range)?.unwrap_or(end);
				Some(start..end)
			})
			.collect()
	}

	/// The groups the publisher still owes once it has ended the subscription, one run per
	/// range: the publisher accounts for nothing between disjoint ranges.
	///
	/// `None` when nothing says which: drafts before SUBSCRIBE_END only have the FIN, and a
	/// lite-07 range an update added owes nothing known until SUBSCRIBE_START says where it
	/// starts. Without a SUBSCRIBE_START the publisher served no group at all. Each range is
	/// owed from its reported start (see [`Self::range_start`]), which accounts for a skipped
	/// prefix and resolves a relative or time start. A prefix can still be owed by another range.
	///
	/// Before lite-07 nothing answers an update, and the publisher applies none once it has
	/// sent its FIN, so a floor an update lowered may never have reached it: nothing below where
	/// SUBSCRIBE_START served from is owed. One that arrives before the tail settles is still
	/// delivered.
	pub(super) fn owed(&self, requested_end: Option<u64>) -> Option<Vec<std::ops::Range<u64>>> {
		let end = self.end.as_ref()?.group;
		let end = requested_end.map_or(end, |requested| requested.min(end));
		if self.started.is_none() {
			return Some(Vec::new());
		}
		let answered = match self.live.reports_starts() {
			true => None,
			false => self.started.flatten(),
		};
		let mut owed = Vec::new();
		for (id, range) in self.live.iter() {
			let Some(start) = self.range_start(id, range)? else {
				continue;
			};
			let start = answered.map_or(start, |answered| start.max(answered));
			let stop = match range.end {
				Some(_) => through(range.end).map_or(0, |last| last.saturating_add(1)).min(end),
				None => end,
			};
			if start < stop {
				owed.push(start..stop);
			}
		}
		Some(owed)
	}

	/// The groups the demand's ranges feed the copy, each from where it delivers, or from the
	/// oldest while nothing says yet, so a read of history waits for the feed rather than ask
	/// a fill for a group it may still deliver. An absolute floor feeds from itself: a group
	/// created below the first served one still arrives. So does a time not placed yet: its
	/// publisher may answer only once a later group lands, which a read below it can't wait for.
	/// One the publisher [withholds](Self::withheld) feeds nothing; see [`Self::unplaced`].
	pub(super) fn fed(&self) -> track::Fed {
		track::Fed::Groups(self.delivers(false))
	}

	/// The groups the demand's [withheld](Self::withheld) ranges may still deliver, each from
	/// the lowest it could start at: no read waits for them, but the publisher owes them.
	pub(super) fn unplaced(&self) -> rangemap::RangeSet<u64> {
		self.delivers(true)
	}

	/// The groups the demand's ranges deliver, only those the publisher [withholds](Self::withheld)
	/// or only the rest.
	fn delivers(&self, withheld: bool) -> rangemap::RangeSet<u64> {
		let mut groups = rangemap::RangeSet::new();
		let feeding = || self.live.iter().filter(|(id, _)| self.feeds(*id));
		let placed = feeding().any(|(id, _)| self.starts.contains_key(&id));
		for (id, range) in feeding() {
			if self.withheld(id, range, placed) != withheld {
				continue;
			}
			let start = match range.start {
				Some(lite::Anchor::Absolute(start)) => start.group,
				_ => match self.range_start(id, range) {
					Some(Some(start)) => start,
					Some(None) => continue,
					None => match range.start {
						Some(lite::Anchor::Time(time)) => time,
						Some(lite::Anchor::Joined { at, .. }) => at.group,
						_ => 0,
					},
				},
			};
			let end = match range.end {
				None => u64::MAX,
				Some(_) => through(range.end).map_or(0, |last| last.saturating_add(1)),
			};
			if start < end {
				groups.insert(start..end);
			}
		}
		groups
	}

	/// The groups the live range `id` asks for a fill, `None` for one of the demand's.
	pub(super) fn fill_range(&self, id: u64) -> Option<std::ops::Range<u64>> {
		if !self.fill_ids.contains(&id) {
			return None;
		}
		let range = self.live.get(id)?;
		match (range.start, range.end) {
			(
				Some(lite::Anchor::Absolute(start) | lite::Anchor::Joined { at: start, .. }),
				Some(lite::Anchor::Absolute(end)),
			) => {
				let stop = match end.frame {
					0 => end.group,
					_ => end.group.saturating_add(1),
				};
				Some(start.group..stop)
			}
			_ => None,
		}
	}

	/// Whether a live join with a Range ID below `before` still awaits its SUBSCRIBE_START. A
	/// refresh asked meanwhile can land its fresh group here ahead of that answer, superseding
	/// the cached group the joiner is owed first. A join already placed needs no answer.
	pub(super) fn joining(&self, before: u64) -> bool {
		self.live.reports_starts()
			&& self.live.iter().any(|(id, range)| {
				id < before && matches!(range.start, Some(lite::Anchor::Live { .. })) && !self.starts.contains_key(&id)
			})
	}

	/// Whether the live range `id` is the demand's, which alone says where the live feed is:
	/// neither a fill's nor a probe.
	pub(super) fn feeds(&self, id: u64) -> bool {
		!self.fill_ids.contains(&id) && !self.probe_ids.contains(&id)
	}

	/// Whether the demand feed contains a live join, including one capped at a finite group. Such
	/// a feed follows the live edge to its declared end and is not bounded history.
	pub(super) fn has_live_join(&self) -> bool {
		self.demand.as_ref().is_some_and(|demand| {
			demand
				.ranges
				.iter()
				.any(|range| matches!(range.start, track::Start::Live { .. }))
		})
	}

	/// Readers switch routes independently. A reader draining the old route places its
	/// join and caps it, but until the last reader switches the same live range can
	/// still cover it. Only an upstream answer proves where that live range starts.
	fn coalesce_joins(&self, ranges: &mut Vec<lite::Range>) {
		if ranges.len() < 2
			|| !ranges
				.iter()
				.any(|range| matches!(range.start, Some(lite::Anchor::Joined { .. })))
		{
			return;
		}
		let wanted: std::collections::HashSet<_> = ranges.iter().copied().collect();
		// Where each range still wanted starts, as it goes out afresh.
		let mut covered = std::collections::HashMap::new();
		for (id, range) in self.live.iter() {
			let Some(lite::Anchor::Live { max, .. }) = range.start else {
				continue;
			};
			let asked = lite::Range {
				start: Some(lite::Anchor::live(max)),
				..*range
			};
			if range.end.is_none()
				&& self.feeds(id)
				&& wanted.contains(&asked)
				&& let Some(&Some(group)) = self.starts.get(&id)
				&& (self.join_budgets.get(&id)).is_none_or(|narrowest| *narrowest >= track::budget(max))
			{
				covered.insert(asked, group);
			}
		}
		ranges.retain(|range| {
			let Some(lite::Anchor::Joined { at, max }) = range.start else {
				return true;
			};
			let live = lite::Range {
				start: Some(lite::Anchor::live(max)),
				end: None,
				..*range
			};
			at.frame != 0 || covered.get(&live).is_none_or(|start| *start > at.group)
		});
	}

	/// Edit the live ranges into `ranges`, the demand's then `probes` probes, then the last
	/// `fills` of which are the held fills', forgetting the starts of those retired. A fill or
	/// probe asking for what a demand range does still takes a range of its own, so each Range
	/// ID stays the demand's, a probe, or a fill's. A live join asked under another max age
	/// alone is retuned in place, keeping its answer, unless it asked only the latest group and
	/// now reaches further back. A [withdrawn](Self::withdraw) probe is asked afresh. Returns the
	/// edit, and whether it changed the demand's or the fills' ranges.
	pub(super) fn edit(
		&mut self,
		ranges: &[lite::Range],
		(probes, fills): (usize, usize),
	) -> Result<(lite::RangeEdit, bool), Error> {
		let before: Vec<_> = self
			.live
			.iter()
			.map(|(id, _)| id)
			.filter(|id| !self.probe_ids.contains(id))
			.collect();
		let demand = ranges.len().saturating_sub(fills).saturating_sub(probes);
		let kind = |index: usize| match index {
			index if index < demand => Kind::Demand,
			index if index < demand + probes => Kind::Probe,
			_ => Kind::Fill,
		};
		let keyed: Vec<_> = (ranges.iter().enumerate())
			.map(|(index, range)| (kind(index), *range))
			.collect();
		let (fill_ids, probe_ids, withdrawn) = (&self.fill_ids, &self.probe_ids, &self.withdrawn);
		let kind_of = |id: u64| match (fill_ids.contains(&id), probe_ids.contains(&id)) {
			(true, _) => Kind::Fill,
			(_, true) if withdrawn.contains(&id) => Kind::Withdrawn,
			(_, true) => Kind::Probe,
			_ => Kind::Demand,
		};
		// Before a retune moves it: the publisher may drop a group under the max age asked until then.
		for (id, range) in self.live.iter() {
			if let Some(lite::Anchor::Live { max, .. }) = range.start {
				let asked = self.join_budgets.entry(id).or_insert(Duration::MAX);
				*asked = (*asked).min(crate::track::budget(max));
			}
		}
		let (edit, added) = self.live.edit_keyed(&keyed, kind_of)?;
		let live = &self.live;
		// The newest answer stays once its range retires, for what it says of those asked before it.
		let last = self.last_answered();
		self.starts.retain(|id, _| Some(*id) == last || live.get(*id).is_some());
		self.join_budgets.retain(|id, _| live.get(*id).is_some());
		self.withdrawn.retain(|id| live.get(*id).is_some());
		if self.started.is_some() {
			self.fill_ids.retain(|id| live.get(*id).is_some());
			self.probe_ids.retain(|id| live.get(*id).is_some());
		}
		if cap_of(&self.live) != self.stale_cap {
			self.stale_cap = None;
		}
		for (id, kind) in added {
			match kind {
				Kind::Fill => _ = self.fill_ids.insert(id),
				Kind::Probe => _ = self.probe_ids.insert(id),
				Kind::Demand | Kind::Withdrawn => {}
			}
		}
		let changed = !(self.live.iter().map(|(id, _)| id))
			.filter(|id| !self.probe_ids.contains(id))
			.eq(before);
		self.fed_dirty = true;
		Ok((edit, changed))
	}
}

/// Whether the live range `range`, once answered, starts at or past group `start`, which the
/// live feed already serves: from a time at or past it, as the group containing that time is,
/// from a join placed there, or at the latest group, which no group the feed serves is past.
pub(super) fn starts_past(range: &lite::Range, start: u64) -> bool {
	match range.start {
		Some(lite::Anchor::Absolute(at) | lite::Anchor::Joined { at, .. }) => at.group >= start,
		Some(lite::Anchor::Time(time)) => time >= start,
		Some(lite::Anchor::Live { latest, .. }) => latest,
		None => false,
	}
}

/// The time the live range `range` asks from, which its answer places: 0 for the oldest group.
/// `None` for one whose answer says nothing of the group containing a time.
fn asked_from(range: &lite::Range) -> Option<u64> {
	match range.start {
		Some(lite::Anchor::Time(time)) => Some(time),
		None => Some(0),
		// It says which groups the publisher holds behind the live edge, not where a time is.
		Some(lite::Anchor::Live { .. }) => None,
		// A position, or a join placed at one, starts no lower than itself, so its answer says
		// nothing of the group before it, which may still contain that time.
		Some(lite::Anchor::Absolute(_) | lite::Anchor::Joined { .. }) => None,
	}
}

/// The probes to ask for `asks`, each a time start the copy's readers wait on, beside the
/// demand's `ranges`: a demand range from the same time answers it already, unless `active`
/// withdrew that answer.
pub(super) fn probes(asks: &[u64], ranges: &[lite::Range], active: Option<&SubStream>) -> Vec<lite::Range> {
	if asks.is_empty() {
		return Vec::new();
	}
	let withdrawn: std::collections::HashSet<u64> = (active.into_iter())
		.flat_map(|active| {
			active
				.withdrawn
				.iter()
				.filter_map(|id| asked_from(active.live.get(*id)?))
		})
		.collect();
	let answered: std::collections::HashSet<u64> = (ranges.iter())
		.filter_map(|range| match range.start {
			Some(lite::Anchor::Time(time)) => Some(time),
			_ => None,
		})
		.collect();
	(asks.iter())
		.filter(|time| !answered.contains(time) || withdrawn.contains(time))
		.map(|&time| probe(time))
		.collect()
}

/// Why a lite-07 subscription whose tail lost the proof for what it owes gives its track back:
/// only this subscription forgot, so the same route may still serve the rest on a fresh one, and
/// the session stays up. Not `Unroutable`, which would leave the readers waiting for a route
/// change that a relay with one route never sees.
pub(super) fn lost_proof(serve: &TrackServe) -> Error {
	tracing::warn!(broadcast = %serve.subscriber.log_path(&serve.path), track = %serve.name, "subscription tail forgot runs it still owes");
	Error::Stream(crate::StreamError::Cancel)
}

/// The narrowest max age among the live joins of `live`, `Duration::MAX` for none: the budget
/// an upstream may judge a group too old under, which a stream reset as too old names nowhere.
pub(super) fn narrowest(live: &lite::LiveRanges) -> Duration {
	(live.iter())
		.filter_map(|(_, range)| match range.start {
			Some(lite::Anchor::Live { max, .. } | lite::Anchor::Joined { max, .. }) => {
				Some(max.unwrap_or(Duration::MAX))
			}
			_ => None,
		})
		.min()
		.unwrap_or(Duration::MAX)
}

/// The exclusive group end past every range among `live`, `None` when one follows the live
/// edge: the cap a stale drop is judged within. Always `None` on lite-07, whose publisher judges
/// a group against newer ones past the ranges' end too.
pub(super) fn cap_of(live: &lite::LiveRanges) -> Option<u64> {
	if live.version().has_ranges() {
		return None;
	}
	let mut cap = None;
	for (_, range) in live.iter() {
		range.end?;
		// A range ending before the first group reaches none.
		let reach = through(range.end).map_or(0, |last| last.saturating_add(1));
		cap = Some(cap.unwrap_or(0).max(reach));
	}
	cap
}

/// The last time a live range reaches, as its own inclusive time: an exclusive group end stops
/// at the time before it. `None` for one following the live edge.
pub(super) fn through(end: Option<lite::Anchor>) -> Option<u64> {
	match end? {
		lite::Anchor::Absolute(end) if end.frame == 0 => end.group.checked_sub(1),
		lite::Anchor::Absolute(end) => Some(end.group),
		lite::Anchor::Time(end) => Some(end),
		lite::Anchor::Live { .. } | lite::Anchor::Joined { .. } => None,
	}
}

/// The newer of two answers' edges: a Largest over none, the later of two. Two naming the same
/// position say it ended if either does: one from a copy that has yet to see the end says nothing.
pub(super) fn newer(a: lite::Edge, b: lite::Edge) -> lite::Edge {
	match (a, b) {
		(lite::Edge::Largest(x), lite::Edge::Largest(y)) if x.position > y.position => a,
		(lite::Edge::Largest(x), lite::Edge::Largest(y)) if x.position == y.position => {
			lite::Edge::Largest(lite::Largest {
				position: x.position,
				ended: x.ended || y.ended,
			})
		}
		(lite::Edge::Largest(_), lite::Edge::Empty | lite::Edge::Unknown) => a,
		(_, lite::Edge::Largest(_) | lite::Edge::Empty) => b,
		_ => a,
	}
}

/// The range a copy asks its upstream to place time start `time` with: the group containing
/// it alone, so it delivers nothing another range does not, and readers starting there share
/// it.
pub(super) fn probe(time: u64) -> lite::Range {
	lite::Range {
		start: Some(lite::Anchor::Time(time)),
		end: Some(lite::Anchor::Time(time)),
		..lite::Range::OPEN
	}
}

/// What a live range of a lite-07 subscription asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum Kind {
	/// The demand's, which sets where the live feed is.
	Demand,
	/// Where the publisher starts a time start the copy's readers wait on.
	Probe,
	/// A probe whose answer the publisher retracted, which no range asked for keeps.
	Withdrawn,
	/// A fill's groups.
	Fill,
}

#[expect(
	clippy::large_enum_variant,
	reason = "one per track copy, which holds a live stream while anyone reads it, so boxing it would add an allocation per upstream subscription without saving memory"
)]
pub(super) enum Sub {
	None,
	Active(SubStream),
}

/// How a [`TrackServe`] run ends.
pub(super) enum ServeEnd {
	/// The upstream FIN'd: the track is over for good.
	Finished,
	/// The route or session failed: abort the track so the origin serves it from
	/// another source.
	GiveBack(Error),
	/// No consumers or in-flight fetches remain; the owner must commit the idle abort.
	Idle,
}

/// Serves one requested track for a relay: owns this session's copy of the
/// track (pumped into the origin's logical track), driving the single upstream
/// subscription (opened lazily on the first downstream subscriber, canceled when
/// the last one leaves) concurrently with any number of one-shot fetches.
#[derive(Clone)]
pub(super) struct TrackServe {
	pub(super) validity: crate::model::broadcast::RequestValidity,
	/// The advertisement that minted this source, absent for standalone test sources.
	pub(super) route: Option<kio::Consumer<()>>,
	/// The source broadcast, which a lite-05/06 track adds its name's datagram track to.
	/// Absent for standalone test sources.
	pub(super) source: Option<crate::broadcast::Producer>,
	pub(super) subscriber: Subscriber,
	pub(super) path: Path,
	/// The identity to ask for; the peer refuses a request for another.
	pub(super) identity: Option<crate::Identity>,
	/// The node to ask for (lite-07), or none to let the peer select.
	pub(super) node: Option<crate::route::NodeName>,
	pub(super) name: String,
	/// Whether this serves the track's metadata copy, asking with a metadata subscription
	/// (lite-07 `Meta`) for each frame's header alone.
	pub(super) meta: bool,
	/// Lite-07: what the tails of the copy's subscriptions, its recoveries included, hold of the
	/// session's budget. A recovery cut alone would leave its readers passing groups the route
	/// still holds, so the copy ends as one.
	pub(super) share: Option<tail::Share>,
	/// Over a link: what the peer says of the relays the copy comes through.
	pub(super) told: Option<Told>,
}

impl TrackServe {
	/// A standalone source of track `name` at `path`, pinned to no identity or node, for tests
	/// to override.
	#[cfg(test)]
	pub(super) fn test(subscriber: Subscriber, path: &'static str, name: &str) -> Self {
		Self {
			validity: Default::default(),
			route: None,
			source: None,
			subscriber,
			path: Path::from_static(path),
			identity: None,
			node: None,
			name: name.to_string(),
			meta: false,
			share: None,
			told: None,
		}
	}

	/// Reads the answers of one more Subscribe Stream asking for the copy.
	pub(super) fn answers(&self) -> super::super::Answers {
		super::super::Answers::new((self.told.as_ref()).and_then(|told| self.subscriber.hear(told)))
	}

	/// Close the source before failing a copy or a request with the session's end. The front
	/// reads whether a source is closing from its broadcast, and takes a failure from a source
	/// still open as the track's verdict: a session that failed its copies before closing their
	/// sources would end tracks its relay could resume on the next route.
	pub(super) fn close_if_ending(&self) {
		if let Some(source) = &self.source
			&& self.subscriber.session.poll_ending(&kio::Waiter::noop()).is_ready()
		{
			source.close();
		}
	}

	/// Watches whether the session still lets us receive this broadcast from the peer:
	/// our grant, and the ceiling on what the peer may publish.
	pub(super) fn gate(&self) -> crate::auth::Gate {
		if self.route.is_none() {
			return crate::auth::Gate::direct(self.subscriber.auth.clone(), self.path.clone());
		}
		crate::auth::Gate::new(
			self.subscriber.auth.clone(),
			self.path.clone(),
			crate::auth::Direction::Subscribe,
		)
	}

	/// Apply a subscription-demand change: hand back an [`Establish`] to open the
	/// upstream SUBSCRIBE on the first subscriber, buffer a SUBSCRIBE_UPDATE while
	/// live (the caller flushes), or cancel outright when the last one leaves.
	pub(super) fn begin_subscription(
		&self,
		producer: &mut track::Producer,
		sub: &mut Sub,
		pref: Option<Subscription>,
		range_fills: &mut RangeFills,
		supports_update: bool,
	) -> Result<Begin, Error> {
		let opening = matches!(sub, Sub::None);
		// Lite-07 asks the held fills' groups through the same subscription. Demand leaving
		// while they are out keeps what it asked until they are answered, rather than retire
		// the live feed's ranges under a subscription that still runs.
		let none = FillAsk::default();
		let ranged = self.subscriber.version.has_ranges();
		let fills = match ranged {
			true => &range_fills.ask,
			false => &none,
		};
		let pref = match (pref, &*sub) {
			(None, Sub::Active(active)) if !fills.is_empty() => active.demand.clone(),
			(pref, _) => pref,
		};
		let pref = pref.map(|pref| match &*sub {
			Sub::Active(active) => self.keep_resumed(active.id, pref),
			Sub::None => self.borrow_head(pref, &producer.consume()),
		});
		let idle = producer.idle_newest().filter(|_| opening);
		let request = self.wire_request(pref, idle);
		// The demand's ranges and the fills' groups, widened together until they fit.
		let (request, groups) = match ranged {
			true => {
				let next = match &*sub {
					Sub::Active(active) => active.live.next(),
					Sub::None => 0,
				};
				let reopened = request.as_ref().is_some_and(|request| request.reopened);
				let (demand, demand_ranges, max_age, has_live_join) = match request {
					Some(request) => (
						Some(request.subscription),
						request.ranges,
						request.max_age,
						request.has_live_join,
					),
					None => (None, Vec::new(), None, false),
				};
				let asks = demand.as_ref().map_or(&[][..], |demand| &demand.asks[..]);
				let count = demand_ranges.len() + asks.len() + fills.groups.iter().count();
				let fields = self.subscribe_fields(demand.as_ref().unwrap_or(&FillAsk::subscription()));
				let budget = fit::Budget::new(self.subscriber.version, fields, next, count);
				let (mut demand_ranges, groups) = fit::fit(
					demand_ranges,
					&fills.groups,
					fills.max_delay(),
					&range_fills.avoid(),
					budget,
				)?;
				// A fill's range starting past its run speaks only while that run is asked whole.
				range_fills.retire_skipped(&groups);
				// The probes the readers' asks need, as many as fit beside the rest: those left out
				// go once an answer lets the readers waiting on others go.
				let active = match sub {
					Sub::Active(active) => {
						if active.withdraw(producer) | active.doubts.retracted(producer) {
							active.report_starts(producer);
						}
						active.coalesce_joins(&mut demand_ranges);
						Some(&*active)
					}
					Sub::None => None,
				};
				let probes = probes(asks, &demand_ranges, active);
				// A probe asks on behalf of the demand's readers, at what the demand asks as a whole.
				let policy = demand.as_ref().map(Subscription::policy).unwrap_or_default();
				let probes = probes.into_iter().map(|probe| probe.with_policy(policy)).collect();
				let fill_ranges: Vec<_> = range_fills.ask.wire(&groups).collect();
				let probes = budget.fit_after(demand_ranges.iter().chain(&fill_ranges), probes);
				(
					demand.map(|demand| (demand, demand_ranges, probes, max_age, reopened, has_live_join)),
					groups,
				)
			}
			false => (
				request.map(|request| {
					let Request {
						subscription,
						ranges,
						max_age,
						reopened,
						has_live_join,
					} = request;
					(subscription, ranges, Vec::new(), max_age, reopened, has_live_join)
				}),
				Default::default(),
			),
		};
		let fills = match ranged {
			true => &range_fills.ask,
			false => &none,
		};
		// What goes on the wire: the demand's ranges, then the fills', each at its own priority
		// and order, under the demand's other parameters. The demand alone sets the floor.
		let request = match request {
			Some((demand, demand_ranges, probes, max_age, reopened, has_live_join)) => {
				let mut ranges = demand_ranges.clone();
				ranges.extend(probes.iter().copied());
				ranges.extend(fills.wire(&groups));
				Some(Wire {
					ranges,
					subscription: demand.clone(),
					demand: Some(demand),
					demand_ranges,
					probes: probes.len(),
					max_age,
					reopened,
					has_live_join,
				})
			}
			None if fills.is_empty() => None,
			None => Some(Wire {
				subscription: FillAsk::subscription(),
				demand: None,
				demand_ranges: Vec::new(),
				probes: 0,
				ranges: fills.wire(&groups).collect(),
				max_age: None,
				reopened: false,
				has_live_join: false,
			}),
		};

		match request {
			Some(wire) => {
				match sub {
					// Open an upstream SUBSCRIBE for the first subscriber. Its terms are new, so a
					// stale run an earlier subscription reported is no verdict on them.
					Sub::None => {
						producer.supersede_stale();
						Ok(Begin::Establish(self.prepare_establish(producer, wire, &groups)))
					}
					Sub::Active(active) => {
						let Wire {
							subscription,
							demand,
							demand_ranges,
							probes,
							ranges,
							max_age,
							reopened: _,
							has_live_join,
						} = wire;
						// Downstream preferences changed: forward them upstream as a
						// SUBSCRIBE_UPDATE (Lite03+ only; older peers can't carry one).
						let start_moved = demand.is_some() && active.start != subscription.start();
						let terms = (active.priority, active.order, active.max_delay);
						let live = active.live.unchanged();
						let policy = lite::Policy::top(ranges.iter().map(lite::Range::policy));
						(active.priority, active.order) = (policy.priority, policy.order);
						active.max_delay = max_age;
						if let Some(age) = max_age {
							active.drop_budget = Some(active.drop_budget.map_or(age, |old| old.min(age)));
						}
						// A lowered floor owes groups nobody asked for until now, in the session's
						// tail as well as in the track's arrivals, which its start declaration
						// restarts.
						let lowered = subscription.start().map(|start| {
							let floor = active.start.or(active.started.flatten());
							start..floor.unwrap_or(u64::MAX)
						});
						// So do changed ranges that keep the floor, such as a widening that joins
						// two: each gap they reach waits a fresh grace, which only delays giving up
						// on one still owed.
						let fills = ranges.len() - demand_ranges.len() - probes;
						let (edit, changed) = active.edit(&ranges, (probes, fills))?;
						active.asked_at(producer.drops_revision());
						// Before the update reaches the wire, as the SUBSCRIBE did.
						producer.judge_under(narrowest(&active.live));
						producer.report_oldest(active.oldest());
						producer.report_latest(active.latest());
						let widened = (changed && demand.is_some())
							.then(|| subscription.start().or(active.started.flatten()).unwrap_or(0)..u64::MAX);
						if let Ok(mut tail) = active.tail.write() {
							tail.follow(producer, track::budget(max_age));
							let now = self.subscriber.runtime.now();
							for groups in lowered.into_iter().chain(widened) {
								tail.demand(groups, now);
							}
							// So do the groups a fill newly asks for.
							for groups in groups.iter() {
								let asked = active.fill_groups.gaps(groups).collect::<Vec<_>>();
								for groups in asked {
									tail.demand(groups, now);
								}
							}
						}
						active.fill_groups = groups;
						active.demand = demand;
						active.has_live_join = has_live_join;
						active.start = subscription.start();
						active.fed_dirty = true;
						if supports_update {
							// The floor follows the requested start, in both directions:
							// moving below a declared SUBSCRIBE_START reopens those groups
							// (the peer may serve them now), moving forward retires the
							// skipped range (the peer stops serving it, and no fresh START
							// will say so), and dropping to the live edge clears it until
							// the next declaration. A buffered START re-applies only if the
							// start returns to the demand that produced it (see
							// `SubStream::requested`).
							// Lite-07 declares from each live range's reported start instead, pending
							// while a range the update adds that may start lower awaits SUBSCRIBE_START.
							if active.live.reports_starts() {
								active.declare(producer);
							} else if start_moved {
								let _ = producer.start_at(active.start);
							}
							// One restating what is live tells the publisher nothing.
							if start_moved || edit != live || terms != (active.priority, active.order, active.max_delay)
							{
								if let Some(cap) = subscription.cap.filter(|cap| cap.frame != 0) {
									self.subscriber.cap_group(active.id, cap.group);
								}
								buffer_update(active, edit)?;
							}
						}
						Ok(Begin::None)
					}
				}
			}
			None => {
				// Last subscriber left: cancel the upstream subscription outright. An
				// idle subscription still streams every group into a cache nobody
				// reads, and the upstream counts it as a live viewer of the broadcast.
				// A returning subscriber re-establishes from the current demand.
				if let Sub::Active(mut active) = std::mem::replace(sub, Sub::None) {
					// The copy is still held: what it cached goes stale from here, unless the
					// subscription only filled it and never fed it live. The entry leaves first, so
					// no stream opens a group into the idle copy, but drops only after, since it
					// cancels the groups its accept opened for streams still parked: the copy lets
					// go of those as of every group this feed left unfinished.
					self.subscriber.handovers.leave(active.id);
					let entry = self.subscriber.subscribes.lock().remove(&active.id);
					if active.demand.is_some() {
						producer.set_idle();
					}
					drop(entry);
					if self.subscriber.version.keeps_subscribe_open() {
						// On lite-07, a clean FIN means "no further updates; deliver what was
						// requested", so cancelling an active subscription must reset it instead.
						active.stream.abort_writer(&Error::Stream(crate::StreamError::Cancel));
						active.stream.reader.abort(&Error::Stream(crate::StreamError::Cancel));
					} else if active.stream.is_ready() {
						// A FIN would cut short an update still waiting on credit: dropping the
						// stream resets it instead.
						let _ = active.stream.finish();
					}
					tracing::debug!(track = %self.name, "subscribe canceled (idle)");
				}
				Ok(Begin::None)
			}
		}
	}

	/// The bytes a SUBSCRIBE for `subscription` takes besides its ranges, at the widest id,
	/// measured with the smallest range, since it carries at least one.
	fn subscribe_fields(&self, subscription: &Subscription) -> usize {
		let msg = lite::Subscribe {
			identity: self.identity.clone(),
			node: self.node,
			id: u64::MAX,
			broadcast: self.path.clone(),
			track: self.name.as_str().into(),
			priority: subscription.policy().priority,
			max_delay: subscription.max_age(),
			ranges: vec![lite::Range::OPEN],
			order: subscription.policy().order,
			meta: self.meta,
			continues: self.subscriber.peer_setup.handover().then_some(lite::Continues {
				id: u64::MAX,
				from: u64::MAX,
			}),
		};
		// One that can't go out leaves no room, and fails as it would have.
		let version = self.subscriber.version;
		// Reserve the variable-length strings and room for the ID, lengths and open range.
		// Only the size is needed, so keep the scratch buffer out of Bytes.
		let strings =
			self.path.as_str().len() + self.name.len() + self.identity.as_ref().map_or(0, |id| id.as_str().len());
		let mut buf = Vec::with_capacity(strings + 4 * crate::coding::varint::MAX_LEN);
		msg.encode(&mut crate::coding::Encoder::new(&mut buf, version.into()), version)
			.map_or(usize::MAX, |()| buf.len())
	}

	/// What a SUBSCRIBE carries for the demand `pref`: the subscription and its ranges, or
	/// `None` when it asks for nothing.
	///
	/// `idle` when this opens a subscription for a copy whose newest cached group, while
	/// idle, is its first.
	fn wire_request(&self, pref: Option<Subscription>, idle: Option<u64>) -> Option<Request> {
		// A reader covering no group may still need the live edge, which only an answer to a range
		// following it says: ask as the narrowest such range does.
		let pref = pref.map(|sub| match sub.feed && sub.ranges.iter().all(track::Range::is_empty) {
			true => sub.with_ranges([track::Range::from(track::Start::LATEST)]),
			false => sub,
		});
		// An empty half-open range asks for nothing, and the wire cannot say that: its
		// bounds are inclusive, so the nearest encoding either hands back the position
		// the caller excluded or inverts the range outright once the two bounds meet. No
		// demand at all is the faithful translation. An absent start is the live edge, wherever that lands, so the only end that is
		// certainly empty is the very first position, which is what `Position::default()`
		// stands in for.
		let subscription = pref.filter(|sub| sub.end().is_none_or(|end| end > sub.start().unwrap_or_default()))?;
		let has_live_join = subscription.feed;
		// Read before the span narrows: a span from a start is history, which drops the max of
		// every live join it covers.
		let max_age = subscription.max_age();
		let ranged = self.subscriber.version.has_ranges();
		// Lite-07 carries every range asked for; an older wire one span covering them.
		let mut subscription = match ranged {
			true => subscription,
			false => wire_span(subscription),
		};
		// An idle copy is asked from the head of the newest group it cached when
		// the subscriber has no start of its own: a quiet track (a catalog) sends
		// that group again, which says the cache is current. A lite-07 list keeps
		// any range of its own, so only one asking just for the oldest group onward
		// counts: a live join keeps its range, which the publisher places behind its own
		// live edge, so the join reaches back past what the copy holds. A copy that cached
		// nothing keeps the subscriber's ranges: no start would widen a live viewer's ask to
		// every group from the oldest.
		let newest = idle.filter(|_| {
			subscription.start().is_none() && (!ranged || subscription.ranges.iter().all(track::Range::is_all))
		});
		if let Some(newest) = newest {
			subscription = subscription.with_start(newest);
		}
		// A wire without frame bounds asks the group whole.
		if !self.subscriber.version.has_frame_bounds() {
			subscription.resume = None;
		}
		let ranges = wire_ranges(&subscription, ranged)?;
		Some(Request {
			subscription,
			ranges,
			max_age,
			reopened: newest.is_some(),
			has_live_join,
		})
	}

	/// Open the SUBSCRIBE for `pref` alongside the TRACK still waiting on its TRACK_INFO,
	/// registered with `copy` pending. `None` when it asks for nothing.
	pub(super) fn pipeline(&self, pref: Subscription, copy: &track::Consumer) -> Result<Option<Pipelined>, Error> {
		// A copy not accepted yet caches nothing.
		let Some(mut request) = self.wire_request(Some(self.borrow_head(pref.clone(), copy)), None) else {
			return Ok(None);
		};
		if self.subscriber.version.has_ranges() {
			let fields = self.subscribe_fields(&request.subscription);
			let budget = fit::Budget::new(self.subscriber.version, fields, 0, request.ranges.len());
			request.ranges = fit::fit(request.ranges, &Default::default(), None, &Default::default(), budget)?.0;
		}
		let establish = self.register(request, copy, None);
		Ok(Some(Pipelined {
			pref,
			state: PipelinedState::Opening(establish),
		}))
	}

	/// Allocate the id, set the demand floor, and register the subscription, so the
	/// returned [`Establish`] can put the SUBSCRIBE on the wire.
	///
	/// The subscription's bounds come straight from the demand aggregate.
	pub(super) fn prepare_establish(
		&self,
		producer: &mut track::Producer,
		wire: Wire,
		fills: &rangemap::RangeSet<u64>,
	) -> Establish {
		let Wire {
			subscription,
			demand,
			demand_ranges,
			probes,
			ranges,
			max_age,
			reopened,
			has_live_join,
		} = wire;
		// One asking only for fills is no live feed, so it leaves the floor alone.
		if demand.is_some() {
			self.request_floor(producer, subscription.start());
		}
		// Before the SUBSCRIBE reaches the wire, whose publisher may judge a group too old under
		// any live join it asks from then on.
		producer.judge_under(narrowest(&lite::LiveRanges::new(self.subscriber.version, &ranges)));
		let framing = lite::Framing::new(producer.info(), self.subscriber.version);
		let request = Request {
			subscription,
			ranges,
			max_age,
			reopened,
			has_live_join,
		};
		let mut establish = self.register(
			request,
			&producer.consume(),
			Some(Accepted {
				recovery: None,
				producer: producer.clone(),
				framing,
			}),
		);
		establish.demand = demand;
		establish.demand_ranges = demand_ranges;
		establish.has_live_join = has_live_join;
		establish.probes = probes;
		establish.fill_groups = fills.clone();
		establish.asked = producer.drops_revision();
		establish
	}

	/// The floor tracks the requested start until this subscription's own
	/// SUBSCRIBE_START refines it: the peer never serves below the request, a
	/// previous subscription's declaration must not outlive its demand, and
	/// live-edge demand (None) starts with no floor at all. Lite-06+ only resolves
	/// the start with its SUBSCRIBE_START, so until then the floor is just a request.
	pub(super) fn request_floor(&self, producer: &mut track::Producer, floor: Option<u64>) {
		let _ = match self.subscriber.version.resolves_start() {
			true => producer.request_start(floor),
			false => producer.start_at(floor),
		};
	}

	/// Give a pipelined subscription its accepted copy, the target its parked group streams
	/// resume into, before which none of them reached a reader: its publisher may have judged
	/// one too old under `judging`, the narrowest live join the subscription asked.
	pub(super) fn accept_pipelined(&self, id: u64, producer: &track::Producer, judging: Duration) {
		producer.judge_under(judging);
		let framing = lite::Framing::new(producer.info(), self.subscriber.version);
		let mut subscribes = self.subscriber.subscribes.lock();
		let Some(entry) = subscribes.get_mut(&id) else {
			return;
		};
		let copy = Accepted {
			recovery: None,
			producer: producer.clone(),
			framing,
		};
		entry.accept(copy, self.subscriber.version, self.subscriber.runtime.now());
	}

	/// Allocate the id and register the subscription, so the returned [`Establish`] can
	/// put the SUBSCRIBE on the wire.
	///
	/// Registration happens here, before any of it reaches the transport: `id` is
	/// live the moment the peer reads it, and a publisher may serve its first group
	/// immediately, so a late insert races the group stream (a group whose id isn't
	/// in the map yet is dropped, stalling the track forever). The caller
	/// deregisters `id` if the establish fails.
	///
	/// It feeds `track`, accepted already as `copy` says or still pending.
	pub(super) fn register(&self, request: Request, track: &track::Consumer, copy: Option<Accepted>) -> Establish {
		let Request {
			subscription,
			ranges,
			max_age,
			reopened,
			has_live_join,
		} = request;
		let id = self.subscriber.next_id.fetch_add(1, atomic::Ordering::Relaxed);

		tracing::debug!(id, broadcast = %self.subscriber.log_path(&self.path), track = %self.name, "subscribe started");

		// A pipelined SUBSCRIBE has no copy, so no max age, until it is adopted. Lite-07 names
		// every start, so its tail waits out no grace.
		let tail = match self.subscriber.version.has_skip() {
			true => self.share.as_ref().map_or_else(Tail::proven, Tail::shared),
			false => Tail::new(tail::grace(track::budget(max_age))),
		};
		let tail = kio::Producer::new(tail);
		if let Some(copy) = &copy
			&& let Ok(mut tail) = tail.write()
		{
			tail.follow(&copy.producer, track::budget(max_age));
		}
		let recovery = copy.as_ref().is_some_and(|copy| copy.recovery.is_some());
		let mut entry = TrackEntry::new(copy, tail.clone());
		if let Some(cap) = subscription.cap.filter(|cap| cap.frame != 0) {
			entry.mark_capped(cap.group, None);
		}
		let version = self.subscriber.version;
		if version.has_datagrams() && !version.has_datagram_tracks() {
			entry.legacy = Some(self.subscriber.legacy_target(&self.name));
		}
		self.subscriber.subscribes.lock().insert(id, entry);
		let continues = match recovery {
			true => None,
			false => self
				.subscriber
				.hand_over(self, id, subscription.start().unwrap_or(0), &ranges, track),
		};

		let session = self.subscriber.session.clone();
		Establish {
			open: Default::default(),
			stall: Default::default(),
			validity: self.validity.start(),
			serve: self.clone(),
			_working: session.work().start(),
			closed: session.clone(),
			session,
			id,
			demand: Some(subscription.clone()),
			demand_ranges: ranges.clone(),
			probes: 0,
			fill_groups: Default::default(),
			asked: 0,
			fills_changed: false,
			subscription,
			ranges,
			max_age,
			reopened,
			has_live_join,
			continues,
			tail,
			parked: false,
			fin: false,
			state: EstablishState::Start,
		}
	}

	/// Test shim: apply one demand change,
	/// driving the establish (or the update flush) to completion inline.
	#[cfg(test)]
	pub(super) async fn handle_subscription(
		&self,
		producer: &mut track::Producer,
		sub: &mut Sub,
		pref: Option<Subscription>,
		supports_update: bool,
	) -> Result<(), Error> {
		match self.begin_subscription(producer, sub, pref, &mut RangeFills::default(), supports_update)? {
			Begin::Establish(est) => {
				let mut est = Box::new(est);
				let id = est.id;
				match kio::wait(move |waiter| est.poll(waiter)).await {
					Ok(active) => *sub = Sub::Active(active),
					Err(err) => {
						self.subscriber.remove_subscribe(id);
						return Err(err);
					}
				}
			}
			Begin::None => {
				if let Sub::Active(active) = sub {
					kio::wait(|waiter| active.stream.poll_flush(waiter)).await?;
				}
			}
		}
		Ok(())
	}
}

/// What a demand change asks the serve loop to do next.
pub(super) enum Begin {
	/// Nothing further: the update (if any) sits in the active stream's write
	/// buffer, flushed by the loop.
	None,
	/// Open an upstream SUBSCRIBE for the first subscriber.
	Establish(Establish),
}

/// Buffer the current SUBSCRIBE parameters as the next update, with `ranges` the change to
/// the live ranges. The caller flushes. It reopens nothing: every drop the publisher sent,
/// a stale one included, stays final on the subscription.
pub(super) fn buffer_update(active: &mut SubStream, ranges: lite::RangeEdit) -> Result<(), Error> {
	let writer = active.stream.writer.as_mut().expect("no update follows our FIN");
	writer.buffer(&lite::SubscribeUpdate {
		wanted_group: active.wanted,
		priority: active.priority,
		max_delay: active.max_delay,
		ranges,
		order: active.order,
	})
}

/// What a subscription puts on the wire: its parameters, the demand it asks for, and the
/// ranges, the demand's first, then its probes, then the held fills'.
pub(super) struct Wire {
	pub(super) subscription: Subscription,
	pub(super) demand: Option<Subscription>,
	pub(super) demand_ranges: Vec<lite::Range>,
	/// How many probes follow the demand's ranges.
	pub(super) probes: usize,
	pub(super) ranges: Vec<lite::Range>,
	/// See [`Request::max_age`].
	pub(super) max_age: Option<Duration>,
	/// See [`Request::reopened`].
	pub(super) reopened: bool,
	pub(super) has_live_join: bool,
}

/// A demand as a SUBSCRIBE carries it.
pub(super) struct Request {
	/// The demand, narrowed to one span on a wire without ranges.
	pub(super) subscription: Subscription,
	pub(super) ranges: Vec<lite::Range>,
	/// The `Subscriber Max Age` a wire before lite-07 carries: the demand's widest live
	/// join's max, read before its span narrows.
	pub(super) max_age: Option<Duration>,
	/// Whether it asks for every group from the newest an idle copy cached alone, as its
	/// readers fill what the copy lacks below.
	pub(super) reopened: bool,
	pub(super) has_live_join: bool,
}

/// Opens the upstream SUBSCRIBE control stream: send the request, then (pre
/// lite-05) wait for the SUBSCRIBE_OK. Resolves with the live [`SubStream`];
/// the caller deregisters the id on failure.
pub(super) struct Establish {
	/// Its place in line for the peer's stream credit while its stream opens.
	open: crate::transport::open::Open,
	/// Lite-07 with live demand, not one-shot: whether that credit stopped returning.
	stall: crate::transport::open::Stall,
	validity: crate::model::broadcast::RequestValidity,
	serve: TrackServe,
	session: Transport,
	// A dedicated close-watch handle for the SUBSCRIBE_OK wait.
	closed: Transport,
	pub(super) id: u64,
	/// The parameters the SUBSCRIBE carries.
	pub(super) subscription: Subscription,
	/// The demand it asks for, `None` when it asks only for fills.
	pub(super) demand: Option<Subscription>,
	/// The demand's ranges, which come first on the wire.
	demand_ranges: Vec<lite::Range>,
	/// How many probes follow them.
	probes: usize,
	/// Fill preferences changed while opening and need an update once active.
	pub(super) fills_changed: bool,
	/// The groups it asks for fills.
	fill_groups: rangemap::RangeSet<u64>,
	/// See [`SubStream::asked`]: 0 for one sent before its copy, which holds nothing yet.
	asked: u64,
	/// The ranges the SUBSCRIBE carries: the demand's, its probes, then the fills'.
	ranges: Vec<lite::Range>,
	/// See [`Request::max_age`].
	max_age: Option<Duration>,
	/// See [`Request::reopened`].
	reopened: bool,
	/// Whether the original demand had a live join before a legacy wire collapsed its ranges.
	has_live_join: bool,
	/// Lite-07: the subscription it takes over from.
	continues: Option<lite::Continues>,
	pub(super) tail: kio::Producer<Tail>,
	/// Its group streams stay parked once it is active; see [`SubStream::parked`].
	pub(super) parked: bool,
	/// Lite-07: send clean FIN right after flushing SUBSCRIBE (one-shot, 1 RTT total).
	pub(super) fin: bool,
	/// Holds the session busy while the SUBSCRIBE opens.
	_working: crate::session::Working,
	state: EstablishState,
}

#[kio::machine(self.state: EstablishState)]
impl Establish {
	pub(super) fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Result<SubStream, Error>> {
		#[every_poll]
		self.validity.check(waiter)?;

		let mut stream: Stream<Transport, Version> = wait!(Open => {
			let version = self.serve.subscriber.version;
			let opened = Stream::poll_open(&self.session, &mut self.open, version, waiter);
			// A lite-07 live subscription's TRACK stays open until this answers, so credit held
			// by subscriptions that never end could leave both waiting for good. A one-shot
			// recovery holds no TRACK, so it waits like a fill.
			if opened.is_pending()
				&& version.keeps_subscribe_open()
				&& self.demand.is_some()
				&& !self.fin
				&& self.stall.poll(&self.open, &self.serve.subscriber.runtime, waiter).is_ready()
			{
				return Poll::Ready(Err(Error::StreamCredit));
			}
			opened
		})?;
		let policy = self.policy();
		let msg = lite::Subscribe {
			identity: self.serve.identity.clone(),
			node: self.serve.node,
			id: self.id,
			broadcast: self.serve.path.clone(),
			track: self.serve.name.as_str().into(),
			priority: policy.priority,
			max_delay: self.max_age,
			ranges: self.ranges.clone(),
			order: policy.order,
			meta: self.serve.meta,
			continues: self.continues,
		};
		stream = stream.with_stats(self.serve.subscriber.origin.stats());
		stream.writer.buffer(&lite::ControlType::Subscribe)?;
		stream.writer.buffer(&msg)?;
		wait!(Send => stream.writer.poll_flush(waiter))?;
		if self.serve.subscriber.version.has_track_stream() {
			let mut stream = SubscribeStream::from(stream);
			if self.fin {
				stream.finish()?;
			}
			return Poll::Ready(Ok(self.activate(stream, false)));
		}

		// Older drafts: the first SUBSCRIBE_OK confirms it. Bail if the session dies
		// meanwhile; a dying route hands the assignment back through the serve loop's
		// teardown instead.
		let resp = wait!(WaitOk => {
			if let Poll::Ready(err) = self.closed.poll_closed(waiter) {
				return Poll::Ready(Err(Error::from_transport(err)));
			}
			stream.reader.poll_recv::<lite::SubscribeResponse>(waiter).map(|received| received.required(&self.serve.subscriber.session))
		})?;
		if !matches!(resp, lite::SubscribeResponse::Ok(_)) {
			return Poll::Ready(Err(protocol_violation(
				&self.serve.subscriber.session,
				"expected SUBSCRIBE_OK",
			)));
		}
		Poll::Ready(Ok(self.activate(stream.into(), true)))
	}

	/// Give up on the SUBSCRIBE, resetting it with `err` if it reached the wire.
	pub(super) fn abort(self, err: &Error) {
		self.serve.subscriber.remove_subscribe(self.id);
		if let EstablishState::Send(EstablishStateSend { stream })
		| EstablishState::WaitOk(EstablishStateWaitOk { stream }) = self.state
		{
			stream.writer.abort(err);
		}
	}

	/// What the ranges ask as a whole: the one priority and order a wire before lite-07
	/// carries, whose one range carries them too.
	fn policy(&self) -> lite::Policy {
		lite::Policy::top(self.ranges.iter().map(lite::Range::policy))
	}

	/// The live subscription, `answered` once the publisher's first response arrived.
	fn activate(&self, stream: SubscribeStream, answered: bool) -> SubStream {
		let policy = self.policy();
		let demand = self.demand_ranges.len();
		let probes = demand + self.probes;
		let live = lite::LiveRanges::new(self.serve.subscriber.version, &self.ranges);
		SubStream {
			unanswered: (!answered).then(|| self.validity.clone()),
			stream,
			answers: self.serve.answers(),
			id: self.id,
			max_delay: self.max_age,
			drop_budget: self.max_age,
			stale_cap: cap_of(&live),
			start: self.subscription.start(),
			demand: self.demand.clone(),
			has_live_join: self.has_live_join,
			// The ranges take Range IDs in order: the demand's, its probes, then the fills'.
			probe_ids: (demand as u64..probes as u64).collect(),
			fill_ids: (probes as u64..self.ranges.len() as u64).collect(),
			fill_groups: self.fill_groups.clone(),
			priority: policy.priority,
			order: policy.order,
			requested: self.subscription.start(),
			requested_cap: cap_of(&live),
			live,
			reopened: self.reopened,
			tail: self.tail.clone(),
			started: None,
			went_live: false,
			finishing: None,
			parked: self.parked,
			starts: Default::default(),
			join_budgets: Default::default(),
			asked: (0..self.ranges.len() as u64).map(|id| (id, self.asked)).collect(),
			withdrawn: Default::default(),
			doubts: Default::default(),
			declared: None,
			end: None,
			wanted: None,
			held: None,
			fed_dirty: true,
			_working: self.session.work().start(),
		}
	}
}

/// A SUBSCRIBE sent alongside its TRACK, before the TRACK_INFO its copy is accepted with.
pub(super) struct Pipelined {
	/// The demand it asked for, which later demand changes are measured against.
	pub(super) pref: Subscription,
	pub(super) state: PipelinedState,
}

pub(super) enum PipelinedState {
	Opening(Establish),
	Open(SubStream),
}

impl Pipelined {
	/// Drive the SUBSCRIBE onto the wire; its responses wait for the accept. Only a failure
	/// to send it is ready, or a looped copy, whose TRACK_INFO may never come.
	pub(super) fn poll(pipelined: &mut Option<Self>, serve: &TrackServe, waiter: &kio::Waiter) -> Poll<Error> {
		loop {
			let Some(this) = pipelined else {
				return Poll::Pending;
			};
			match &mut this.state {
				PipelinedState::Opening(establish) => match ready!(establish.poll(waiter)) {
					Ok(active) => this.state = PipelinedState::Open(active),
					Err(err) => return Poll::Ready(err),
				},
				PipelinedState::Open(active) => {
					let looped = ready!(active.answers.poll_looped(&mut active.stream.reader, waiter));
					let this = pipelined.take().expect("matched above");
					this.abort(serve, &Error::Stream(crate::StreamError::Cancel));
					return Poll::Ready(looped.into());
				}
			}
		}
	}

	/// Give up on the subscription with its track, resetting it with `err`.
	pub(super) fn abort(self, serve: &TrackServe, err: &Error) {
		match self.state {
			PipelinedState::Opening(establish) => establish.abort(err),
			PipelinedState::Open(mut active) => {
				serve.subscriber.remove_subscribe(active.id);
				active.stream.abort_writer(err);
			}
		}
	}
}

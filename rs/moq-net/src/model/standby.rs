//! A track's standby: the evidence that the route a track reads lags another route to the
//! same broadcast.
//!
//! A front with standbys on keeps, for each read payload track, a metadata subscription on an
//! alternate route of its identity ([`super::front`]). Every frame that subscription reports
//! and the copy the track reads lacks is owed from the moment it was reported. Once the oldest
//! still owed is older than the readers' budget, the track lags: the front moves it to the
//! alternate. Comparison is the only evidence, never silence, so a quiet track is never a dead
//! one, and a frame the copy gave up as stale (dropped, superseded, or cut) is owed no more:
//! only a frame its readers still wait on ages.
//!
//! When neither the standby nor the copy shows progress for its patience, the standby reports
//! quiet, so the front can move it to another alternate, and doubles its patience.

use std::collections::VecDeque;
use std::task::Poll;
use std::time::Duration;

use crate::clock::{Deadline, Deadlines, Instant};
use crate::{Result, meta, track};

/// The budget a reader asking no max age, or a zero one, gets.
pub(super) const DEFAULT_BUDGET: Duration = Duration::from_secs(2);

/// The owed frames reported within this fraction of the budget of each other share an entry,
/// so a standby reporting frames fast costs a bounded number of entries per budget.
const GRANULARITY: u32 = 64;

/// At most this many owed entries are held. Past it, a newer report is not recorded: an older
/// owed entry already ages toward the same verdict.
const MAX_OWED: usize = 256;

/// At most this many of the standby's groups are read at once, the oldest let go first.
const MAX_GROUPS: usize = 8;

/// The staleness budget a lag is judged against, from the readers' aggregated subscription:
/// the widest max age they ask, or [`DEFAULT_BUDGET`] for readers asking none or zero.
pub(super) fn budget(demand: Option<&track::Subscription>) -> Duration {
	demand
		.and_then(track::Subscription::max_age)
		.filter(|max| !max.is_zero())
		.unwrap_or(DEFAULT_BUDGET)
}

/// What a standby concluded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Verdict {
	/// A frame the standby reported is still owed past the budget.
	Lagged,
	/// Neither route showed progress for the patience.
	Quiet,
}

/// Frames `first..=last` of `group` the standby reported and the copy lacked, the first of them
/// reported at `at`, each within the granularity of it.
#[derive(Clone, Copy, Debug)]
struct Owed {
	group: u64,
	first: u64,
	last: u64,
	at: Instant,
}

/// The metadata subscription a standby reads.
enum Feed {
	Subscribing(meta::Subscribing),
	Reading {
		subscriber: Box<meta::Subscriber>,
		groups: VecDeque<meta::Group>,
	},
	/// It ended or failed: it reports nothing more, which only the patience notices.
	Over,
}

/// One track's standby; see the module docs.
pub(super) struct Standby {
	feed: Feed,
	owed: VecDeque<Owed>,
	budget: Duration,
	patience: Duration,
	/// When either route last showed progress, the copy's progress then, and the reports seen.
	progress: (Instant, Option<(u64, usize)>, u64),
	reports: u64,
	deadline: Deadline,
	timers: Deadlines,
	/// It reported a lag, which it reports once: the front opens a fresh standby if one is
	/// still wanted.
	fired: bool,
}

impl Standby {
	/// A standby reading `meta`, an alternate's metadata copy of the track (or why there is
	/// none, which leaves it nothing to report), against the readers' `budget`, reporting quiet
	/// after `patience` doublings of it without progress.
	pub(super) fn new(meta: Result<track::Consumer>, budget: Duration, patience: u32, timers: &Deadlines) -> Self {
		// The live edge only, as far back as the budget: an older frame says nothing of lag.
		let live = track::Subscription::default().with_ranges([track::Range::from(track::Start::Live {
			min: None,
			max: Some(budget),
		})]);
		let feed = match meta {
			Ok(meta) => Feed::Subscribing(meta::Consumer::new(meta).subscribe(live).into_inner()),
			Err(_) => Feed::Over,
		};
		let now = timers.now();
		Self {
			feed,
			owed: VecDeque::new(),
			budget,
			patience: budget.saturating_mul(1 << patience.min(16)),
			progress: (now, None, 0),
			reports: 0,
			deadline: Deadline::new(timers),
			timers: timers.clone(),
			fired: false,
		}
	}

	/// Read what the standby reported, compare it with `copy`, the copy the track reads now, and
	/// resolve to a verdict, or register `waiter` for the next report or deadline.
	pub(super) fn poll(&mut self, copy: Option<&track::Consumer>, waiter: &kio::Waiter) -> Poll<Verdict> {
		if self.fired {
			return Poll::Pending;
		}
		loop {
			let now = self.timers.now();
			self.read(copy, now, waiter);
			if let Some(copy) = copy {
				self.settle(copy);
			}
			if self.owed.front().is_some_and(|owed| self.due(owed.at) <= now) {
				self.fired = true;
				return Poll::Ready(Verdict::Lagged);
			}
			let seen = (copy.and_then(track::Consumer::progress), self.reports);
			if (self.progress.1, self.progress.2) != seen {
				self.progress = (now, seen.0, seen.1);
			} else if self.progress.0.saturating_add(self.patience) <= now {
				self.progress.0 = now;
				self.patience = self.patience.saturating_mul(2);
				return Poll::Ready(Verdict::Quiet);
			}
			let lag = self.owed.front().map(|owed| self.due(owed.at));
			let quiet = self.progress.0.saturating_add(self.patience);
			self.deadline.set(Some(lag.map_or(quiet, |lag| lag.min(quiet))));
			if self.deadline.poll(waiter).is_pending() {
				return Poll::Pending;
			}
		}
	}

	/// When a frame reported at `at` lags.
	fn due(&self, at: Instant) -> Instant {
		at.saturating_add(self.budget)
	}

	/// Take every header the standby reported, recording each `copy` lacks.
	fn read(&mut self, copy: Option<&track::Consumer>, now: Instant, waiter: &kio::Waiter) {
		if let Feed::Subscribing(subscribing) = &self.feed {
			self.feed = match subscribing.poll_ok(waiter) {
				Poll::Ready(Ok(subscriber)) => Feed::Reading {
					subscriber: Box::new(subscriber),
					groups: VecDeque::new(),
				},
				Poll::Ready(Err(_)) => Feed::Over,
				Poll::Pending => return,
			};
		}
		let Feed::Reading { subscriber, groups } = &mut self.feed else {
			return;
		};
		let mut over = false;
		loop {
			match subscriber.poll_recv_group(waiter) {
				Poll::Ready(Ok(Some(group))) => {
					if groups.len() == MAX_GROUPS {
						groups.pop_front();
					}
					groups.push_back(group);
				}
				Poll::Ready(Ok(None) | Err(_)) => {
					over = true;
					break;
				}
				Poll::Pending => break,
			}
		}
		let mut reported = Vec::new();
		groups.retain_mut(|group| {
			loop {
				match group.poll_next_header(waiter) {
					Poll::Ready(Ok(Some(_))) => reported.push((group.start, group.index().saturating_sub(1))),
					Poll::Ready(Ok(None) | Err(_)) => return false,
					Poll::Pending => return true,
				}
			}
		});
		if over && groups.is_empty() {
			self.feed = Feed::Over;
		}
		for (group, frame) in reported {
			self.report(copy, group, frame, now);
		}
	}

	/// The standby reported `frame` of `group` at `now`: owed if `copy` lacks it.
	fn report(&mut self, copy: Option<&track::Consumer>, group: u64, frame: u64, now: Instant) {
		self.reports += 1;
		// Nothing to compare with until a copy serves: a copy spliced later is compared from then.
		let Some(copy) = copy else {
			return;
		};
		if copy.owed_from(group, frame).is_none_or(|lacking| lacking > frame) {
			return;
		}
		let window = self.budget / GRANULARITY;
		if let Some(last) = self.owed.back_mut()
			&& last.group == group
			&& last.last.checked_add(1) == Some(frame)
			&& now.saturating_duration_since(last.at) <= window
		{
			last.last = frame;
			return;
		}
		if self.owed.len() < MAX_OWED {
			self.owed.push_back(Owed {
				group,
				first: frame,
				last: frame,
				at: now,
			});
		}
	}

	/// Drop what `copy` no longer owes from the oldest entries. An entry it holds the start of
	/// keeps the rest as if reported at the end of its window, so a lag is never judged early.
	fn settle(&mut self, copy: &track::Consumer) {
		let window = self.budget / GRANULARITY;
		while let Some(owed) = self.owed.front_mut() {
			match copy.owed_from(owed.group, owed.first) {
				Some(lacking) if lacking <= owed.first => return,
				Some(lacking) if lacking <= owed.last => {
					owed.first = lacking;
					owed.at = owed.at.saturating_add(window);
					return;
				}
				_ => {
					self.owed.pop_front();
				}
			}
		}
	}
}

impl std::fmt::Debug for Standby {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Standby")
			.field("owed", &self.owed)
			.field("budget", &self.budget)
			.field("patience", &self.patience)
			.field("fired", &self.fired)
			.finish()
	}
}

#[cfg(test)]
mod tests {
	use std::collections::BTreeMap;
	use std::sync::Arc;

	use super::*;
	use crate::frame::Frame;
	use crate::model::track::Hole;
	use crate::{Timestamp, broadcast, group};

	const BUDGET: Duration = Duration::from_secs(2);

	/// A standby on `alternate`, judging `copy`, with time under the test's hand.
	struct Fixture {
		timers: Deadlines,
		alternate: Route,
		copy: Route,
		standby: Standby,
	}

	/// One route's copy of the track and the groups it is writing.
	struct Route {
		track: track::Producer,
		groups: BTreeMap<u64, group::Producer>,
	}

	impl Route {
		fn new() -> Self {
			Self {
				track: track::Producer::new(Arc::new(broadcast::Info::default()), "video", track::Info::timed()),
				groups: BTreeMap::new(),
			}
		}

		/// Write the next frame of the group starting at `start`.
		fn write(&mut self, start: u64) {
			let group =
				(self.groups.entry(start)).or_insert_with(|| self.track.create_empty(group::Info { start }).unwrap());
			let at = Timestamp::from_millis(start).unwrap();
			group.write_frame(Frame::new(at, b"x".as_slice())).unwrap();
		}

		fn finish(&mut self, start: u64) {
			self.groups.remove(&start).unwrap().finish().unwrap();
		}
	}

	impl Fixture {
		fn new(patience: u32) -> Self {
			let timers = Deadlines::new(Instant::ZERO);
			let alternate = Route::new();
			let standby = Standby::new(Ok(alternate.track.consume()), BUDGET, patience, &timers);
			Self {
				timers,
				alternate,
				copy: Route::new(),
				standby,
			}
		}

		/// Move time to `millis` and poll.
		fn at(&mut self, millis: u64) -> Poll<Verdict> {
			self.timers
				.advance(Instant::ZERO.saturating_add(Duration::from_millis(millis)));
			self.standby
				.poll(Some(&self.copy.track.consume()), &kio::Waiter::noop())
		}
	}

	/// A frame the alternate reported and the copy lacks lags a budget after it was reported,
	/// however quiet the track goes after it, and only once.
	#[test]
	fn an_owed_frame_lags_after_the_budget() {
		let mut fixture = Fixture::new(4);
		fixture.alternate.write(0);
		assert_eq!(fixture.at(0), Poll::Pending);
		assert_eq!(fixture.at(1_999), Poll::Pending);
		assert_eq!(fixture.at(2_000), Poll::Ready(Verdict::Lagged));
		assert_eq!(fixture.at(10_000), Poll::Pending, "a lag is reported once");
	}

	/// A copy that delivers what the alternate reports, before or after it, never lags.
	#[test]
	fn a_copy_keeping_up_never_lags() {
		let mut fixture = Fixture::new(4);
		for tick in 0..100u64 {
			let start = tick / 10 * 1_000;
			if tick % 2 == 0 {
				fixture.alternate.write(start);
				assert_eq!(fixture.at(tick * 100), Poll::Pending);
				fixture.copy.write(start);
			} else {
				fixture.copy.write(start);
				fixture.alternate.write(start);
			}
			assert_eq!(fixture.at(tick * 100 + 50), Poll::Pending, "tick {tick}");
		}
	}

	/// The active route dropping a group as stale while it delivers the newer groups on time
	/// clears what the copy owed of it: only a frame the reader still waits on ages.
	#[test]
	fn a_stale_drop_with_timely_delivery_never_lags() {
		let mut fixture = Fixture::new(4);
		fixture.alternate.write(0);
		assert_eq!(fixture.at(0), Poll::Pending);
		for tick in 10..60u64 {
			let start = tick / 10 * 1_000;
			fixture.alternate.write(start);
			fixture.copy.write(start);
			if tick == 15 {
				fixture.copy.track.give_up(0..1, Hole::stale(BUDGET));
			}
			assert_eq!(fixture.at(tick * 100), Poll::Pending, "tick {tick}");
		}
	}

	/// A group the copy holds part of lags from the first frame it lacks, and a group it gives
	/// up is owed no more.
	#[test]
	fn a_partial_group_lags_from_its_first_missing_frame() {
		let mut fixture = Fixture::new(4);
		for tick in 0..10u64 {
			fixture.alternate.write(0);
			if tick < 5 {
				fixture.copy.write(0);
			}
			assert_eq!(fixture.at(tick * 100), Poll::Pending, "tick {tick}");
		}
		assert_eq!(fixture.at(2_499), Poll::Pending, "frame 5 was reported at 500 ms");
		assert_eq!(fixture.at(2_500), Poll::Ready(Verdict::Lagged));

		let mut fixture = Fixture::new(4);
		fixture.alternate.write(0);
		fixture.copy.write(0);
		fixture.alternate.write(0);
		assert_eq!(fixture.at(0), Poll::Pending);
		fixture.copy.finish(0);
		assert_eq!(fixture.at(5_000), Poll::Pending, "a finished group owes nothing");
	}

	/// A copy whose track ended still owes the rest of a group it holds part of: an end declared
	/// over a stalled route's control stream ends nothing still in flight.
	#[test]
	fn an_ended_copy_still_owes_its_unfinished_group() {
		let mut fixture = Fixture::new(4);
		fixture.alternate.write(0);
		fixture.alternate.write(0);
		fixture.copy.write(0);
		let copy = std::mem::replace(&mut fixture.copy.track, Route::new().track);
		let consumer = copy.consume();
		let _finished = copy.finish().unwrap();
		assert_eq!(consumer.owed_from(0, 0), Some(1), "the group's second frame is owed");
		assert_eq!(
			fixture.standby.poll(Some(&consumer), &kio::Waiter::noop()),
			Poll::Pending
		);
		fixture.timers.advance(Instant::ZERO.saturating_add(BUDGET));
		assert_eq!(
			fixture.standby.poll(Some(&consumer), &kio::Waiter::noop()),
			Poll::Ready(Verdict::Lagged)
		);
	}

	/// Silence on both routes is never a lag: it reports quiet after the patience, then after
	/// twice that.
	#[test]
	fn a_quiet_track_reports_quiet_with_doubling_patience() {
		let mut fixture = Fixture::new(1);
		assert_eq!(fixture.at(3_999), Poll::Pending);
		assert_eq!(fixture.at(4_000), Poll::Ready(Verdict::Quiet));
		assert_eq!(fixture.at(11_999), Poll::Pending);
		assert_eq!(fixture.at(12_000), Poll::Ready(Verdict::Quiet));

		// Progress on either route restarts the patience.
		fixture.alternate.write(0);
		fixture.copy.write(0);
		assert_eq!(fixture.at(13_000), Poll::Pending);
		assert_eq!(fixture.at(28_999), Poll::Pending);
		assert_eq!(fixture.at(29_000), Poll::Ready(Verdict::Quiet));
	}

	/// A reader asking no max age, or a zero one, gets the default budget.
	#[test]
	fn the_budget_is_the_widest_max_age_or_the_default() {
		let live = |max| {
			track::Subscription::default().with_ranges([track::Range::from(track::Start::Live { min: None, max })])
		};
		assert_eq!(budget(None), DEFAULT_BUDGET);
		assert_eq!(budget(Some(&live(None))), DEFAULT_BUDGET);
		assert_eq!(budget(Some(&live(Some(Duration::ZERO)))), DEFAULT_BUDGET);
		assert_eq!(
			budget(Some(&live(Some(Duration::from_secs(5))))),
			Duration::from_secs(5)
		);
	}
}

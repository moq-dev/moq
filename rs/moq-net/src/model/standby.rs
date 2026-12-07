//! A track's standby: the evidence that the route a track reads lags another route to the
//! same broadcast.
//!
//! A front with standbys on keeps, for each read payload track, a metadata subscription on an
//! alternate route of its identity ([`super::front`]). Every frame that subscription reports
//! and the copy the track reads lacks is owed from the moment it was reported; while the track
//! has no copy yet, its route still asked, every reported frame is. Once the oldest still owed
//! is older than the readers' budget, the track lags: the front moves it to the alternate.
//! Comparison is the only evidence, never silence, so a quiet track is never a dead one, and a
//! frame the copy gave up as stale (dropped, superseded, or cut) is owed no more: only a frame
//! its readers still wait on ages.
//!
//! When neither the standby nor the copy shows progress for its patience, or the standby's
//! feed ended or never opened, the standby reports quiet, so the front can open a fresh one,
//! on another alternate if there is one, and doubles its patience.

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

/// At most this many owed entries are held. Past it, a newer report replaces the newest: the
/// oldest still age toward the verdict, and the newest still holds what a copy catching up
/// owes last.
const MAX_OWED: usize = 256;

/// At most this many of the standby's open groups are held, the lowest let go first, each once
/// every header it had ready was read.
const MAX_GROUPS: usize = 8;

/// The staleness budget a lag is judged against, from the widest the readers ask
/// (`Duration::MAX` for no limit): [`DEFAULT_BUDGET`] for readers asking none or zero.
pub(super) fn budget(widest: Duration) -> Duration {
	match widest {
		Duration::ZERO | Duration::MAX => DEFAULT_BUDGET,
		widest => widest,
	}
}

/// The live edge only, as far back as `budget`: an older frame says nothing of lag.
fn live(budget: Duration) -> track::Subscription {
	track::Subscription::default().with_ranges([track::Range::from(track::Start::Live {
		min: None,
		max: Some(budget),
	})])
}

/// What a standby concluded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Verdict {
	/// A frame the standby reported is still owed past the budget.
	Lagged,
	/// Neither route showed progress for the patience, or the standby has no feed.
	Quiet,
}

/// Frames `first..=last` of `group` the standby reported and the copy lacked, the first of them
/// reported at `at` and the last at `latest`, within the granularity of `at`.
#[derive(Clone, Copy, Debug)]
struct Owed {
	group: u64,
	first: u64,
	last: u64,
	at: Instant,
	latest: Instant,
}

/// The metadata subscription a standby reads.
enum Feed {
	Subscribing(meta::Subscribing),
	Reading {
		subscriber: Box<meta::Subscriber>,
		groups: VecDeque<meta::Group>,
	},
	/// It ended, failed, or never opened: it reports nothing more.
	Over,
}

impl Feed {
	/// Ask the feed for the live edge as far back as `budget`.
	fn update(&mut self, budget: Duration) {
		let updated = match self {
			Self::Subscribing(subscribing) => subscribing.update(live(budget)),
			Self::Reading { subscriber, .. } => subscriber.update(live(budget)),
			Self::Over => Ok(()),
		};
		if updated.is_err() {
			*self = Self::Over;
		}
	}
}

/// What the standby reported that the copy lacks, against the readers' budget.
#[derive(Debug)]
struct Evidence {
	owed: VecDeque<Owed>,
	budget: Duration,
	/// How many frames the standby reported.
	reports: u64,
}

impl Evidence {
	/// When a frame reported at `at` lags.
	fn due(&self, at: Instant) -> Instant {
		at.saturating_add(self.budget)
	}

	/// The standby reported `frame` of `group` at `now`: owed if `copy` lacks it, or if the
	/// track has no copy yet.
	fn report(&mut self, copy: Option<&track::Consumer>, group: u64, frame: u64, now: Instant) {
		self.reports += 1;
		if copy.is_some_and(|copy| copy.owed_from(group, frame).is_none_or(|lacking| lacking > frame)) {
			return;
		}
		let window = self.budget / GRANULARITY;
		if let Some(last) = self.owed.back_mut()
			&& last.group == group
			&& last.last.checked_add(1) == Some(frame)
			&& now.saturating_duration_since(last.at) <= window
		{
			last.last = frame;
			last.latest = now;
			return;
		}
		if self.owed.len() >= MAX_OWED {
			self.owed.pop_back();
		}
		self.owed.push_back(Owed {
			group,
			first: frame,
			last: frame,
			at: now,
			latest: now,
		});
	}

	/// Drop what `copy` no longer owes from the oldest entries. An entry it holds the start of
	/// keeps the rest as if all reported at its latest report, so a lag is never judged early.
	fn settle(&mut self, copy: &track::Consumer) {
		while let Some(owed) = self.owed.front_mut() {
			match copy.owed_from(owed.group, owed.first) {
				Some(lacking) if lacking <= owed.first => return,
				Some(lacking) if lacking <= owed.last => {
					owed.first = lacking;
					owed.at = owed.latest;
					return;
				}
				_ => {
					self.owed.pop_front();
				}
			}
		}
	}
}

/// One track's standby; see the module docs.
pub(super) struct Standby {
	feed: Feed,
	evidence: Evidence,
	/// How many times the patience, starting at the budget, doubled.
	doublings: u32,
	/// When either route last showed progress, the copy's progress then, and the reports seen.
	progress: (Instant, Option<(u64, usize)>, u64),
	deadline: Deadline,
	timers: Deadlines,
	/// It reported a lag, which it reports once: the front opens a fresh standby if one is
	/// still wanted.
	fired: bool,
}

impl Standby {
	/// A standby reading `meta`, an alternate's metadata copy of the track (`None` while its
	/// route is still asked, or why there is none, either leaving it nothing to report), against
	/// the readers' `budget`, reporting quiet after `patience` doublings of it without progress.
	pub(super) fn new(
		meta: Result<Option<track::Consumer>>,
		budget: Duration,
		patience: u32,
		timers: &Deadlines,
	) -> Self {
		let feed = match meta {
			Ok(Some(meta)) => Feed::Subscribing(meta::Consumer::new(meta).subscribe(live(budget)).into_inner()),
			Ok(None) | Err(_) => Feed::Over,
		};
		let now = timers.now();
		Self {
			feed,
			evidence: Evidence {
				owed: VecDeque::new(),
				budget,
				reports: 0,
			},
			doublings: patience,
			progress: (now, None, 0),
			deadline: Deadline::new(timers),
			timers: timers.clone(),
			fired: false,
		}
	}

	/// How long it waits for progress before reporting quiet.
	fn patience(&self) -> Duration {
		self.evidence.budget.saturating_mul(1 << self.doublings.min(16))
	}

	/// Read what the standby reported, compare it with `copy`, the copy the track reads now, under
	/// the readers' `budget` as it stands, and resolve to a verdict, or register `waiter` for the
	/// next report or deadline. A frame keeps the time it was first reported when the budget
	/// moves.
	pub(super) fn poll(
		&mut self,
		copy: Option<&track::Consumer>,
		budget: Duration,
		waiter: &kio::Waiter,
	) -> Poll<Verdict> {
		if self.fired {
			return Poll::Pending;
		}
		if budget != self.evidence.budget {
			self.evidence.budget = budget;
			self.feed.update(budget);
		}
		loop {
			let now = self.timers.now();
			self.read(copy, now, waiter);
			if let Some(copy) = copy {
				self.evidence.settle(copy);
			}
			let lag = self.evidence.owed.front().map(|owed| self.evidence.due(owed.at));
			if lag.is_some_and(|lag| lag <= now) {
				self.fired = true;
				return Poll::Ready(Verdict::Lagged);
			}
			// A standby with no feed sees no progress: it reports quiet, and the front opens a
			// fresh one, no sooner than the patience it doubles each time.
			let seen = (copy.and_then(track::Consumer::progress), self.evidence.reports);
			let over = matches!(self.feed, Feed::Over);
			if !over && (self.progress.1, self.progress.2) != seen {
				self.progress = (now, seen.0, seen.1);
			} else if self.progress.0.saturating_add(self.patience()) <= now {
				self.progress.0 = now;
				self.doublings = self.doublings.saturating_add(1);
				return Poll::Ready(Verdict::Quiet);
			}
			let quiet = self.progress.0.saturating_add(self.patience());
			self.deadline.set(Some(lag.map_or(quiet, |lag| lag.min(quiet))));
			if self.deadline.poll(waiter).is_pending() {
				return Poll::Pending;
			}
		}
	}

	/// Take every header the standby reported, recording each `copy` lacks. Each group's ready
	/// headers are read as it arrives, before any group is let go.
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
		let evidence = &mut self.evidence;
		// Whether `group` may still report more, having reported every header it had ready.
		let mut drain = |group: &mut meta::Group| loop {
			match group.poll_next_header(waiter) {
				Poll::Ready(Ok(Some(_))) => evidence.report(copy, group.start, group.index().saturating_sub(1), now),
				Poll::Ready(Ok(None) | Err(_)) => return false,
				Poll::Pending => return true,
			}
		};
		groups.retain_mut(&mut drain);
		let over = loop {
			match subscriber.poll_recv_group(waiter) {
				Poll::Ready(Ok(Some(mut group))) => {
					if !drain(&mut group) {
						continue;
					}
					groups.push_back(group);
					if groups.len() > MAX_GROUPS
						&& let Some(lowest) = (groups.iter().enumerate())
							.min_by_key(|(_, group)| group.start)
							.map(|(index, _)| index)
					{
						groups.remove(lowest);
					}
				}
				Poll::Ready(Ok(None) | Err(_)) => break true,
				Poll::Pending => break false,
			}
		};
		if over && groups.is_empty() {
			self.feed = Feed::Over;
		}
	}
}

impl std::fmt::Debug for Standby {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Standby")
			.field("evidence", &self.evidence)
			.field("doublings", &self.doublings)
			.field("fired", &self.fired)
			.finish()
	}
}

#[cfg(test)]
mod tests;

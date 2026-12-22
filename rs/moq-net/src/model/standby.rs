//! A track's standby: the evidence that the route a track reads lags another route to the
//! same broadcast.
//!
//! A front with standbys on keeps, for each read payload track, a metadata subscription on an
//! alternate route of its identity ([`super::front`]). Every frame that subscription reports
//! and the copy the track reads lacks is owed from the moment it was reported; while the track
//! has no copy yet, its route still asked, every reported frame is. A stall lasts from the first missing
//! report across stale group replacements, even if the next report arrives just after the drop,
//! until the copy delivers a frame or owes nothing for a full budget.
//! Only a currently owed frame can trigger a move, so silence alone never proves lag.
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

/// The most a patience doubles, so it never overflows.
pub(super) const MAX_DOUBLINGS: u32 = 16;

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

/// A metadata subscription on another copy of a track, reporting each frame header it delivers:
/// what a standby, and a front's rival ([`super::rival`]), read.
pub(super) enum Feed {
	Subscribing(meta::Subscribing),
	Reading {
		subscriber: crate::util::SendBox<meta::Subscriber>,
		groups: VecDeque<meta::Group>,
	},
	/// It ended, failed, or never opened: it reports nothing more.
	Over,
}

impl Feed {
	/// A feed on `meta`, a metadata copy of the track (`None`, or why there is none, leaving
	/// it nothing to report), asking for the live edge as far back as `budget`.
	pub(super) fn open(meta: Result<Option<track::Consumer>>, budget: Duration) -> Self {
		match meta {
			Ok(Some(meta)) => Self::Subscribing(
				meta::Consumer::new(meta, meta::Format::Times)
					.subscribe(live(budget))
					.into_inner(),
			),
			Ok(None) | Err(_) => Self::Over,
		}
	}

	/// Whether it reports nothing more.
	pub(super) fn is_over(&self) -> bool {
		matches!(self, Self::Over)
	}

	/// Whether its subscription was accepted, so it reports what arrives from here on.
	pub(super) fn is_reading(&self) -> bool {
		matches!(self, Self::Reading { .. })
	}

	/// Ask the feed for the live edge as far back as `budget`.
	pub(super) fn update(&mut self, budget: Duration) {
		let updated = match self {
			Self::Subscribing(subscribing) => subscribing.update(live(budget)),
			Self::Reading { subscriber, .. } => subscriber.update(live(budget)),
			Self::Over => Ok(()),
		};
		if updated.is_err() {
			*self = Self::Over;
		}
	}

	/// Take every header the feed reported, handing `report` each one's group and frame index.
	/// Each group's ready headers are read as it arrives, before any group is let go.
	pub(super) fn read(&mut self, waiter: &kio::Waiter, mut report: impl FnMut(u64, u64)) {
		if let Self::Subscribing(subscribing) = self {
			*self = match subscribing.poll_ok(waiter) {
				Poll::Ready(Ok(subscriber)) => Self::Reading {
					subscriber: crate::util::SendBox::new(subscriber),
					groups: VecDeque::new(),
				},
				Poll::Ready(Err(_)) => Self::Over,
				Poll::Pending => return,
			};
		}
		let Self::Reading { subscriber, groups } = self else {
			return;
		};
		// Whether `group` may still report more, having reported every header it had ready.
		let mut drain = |group: &mut meta::Group| loop {
			match group.poll_next_frame(waiter) {
				Poll::Ready(Ok(Some(_))) => report(group.start, group.index().saturating_sub(1)),
				Poll::Ready(Ok(None)) => {
					// A timing publisher may list no frames, but every finished group has a first.
					if group.index() == 0 {
						report(group.start, 0);
					}
					return false;
				}
				Poll::Ready(Err(_)) => return false,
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
	/// Whether the copy delivered a reported frame since the verdict was last judged.
	delivered: bool,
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
		if let Some(copy) = copy {
			let mut owes = false;
			copy.debts(&kio::Waiter::noop(), &mut |debt_of| {
				let debt = debt_of(group, frame..=frame);
				self.delivered |= debt.delivered;
				owes = debt.lacking.is_some_and(|lacking| lacking <= frame);
			});
			if !owes {
				return;
			}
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

	/// Drop what `copy` no longer owes, noting whether it delivered any of it rather than gave it
	/// up, and register `waiter` for what it still owes. An entry it holds the start of keeps the
	/// rest as if all reported at its latest report, so a lag is never judged early.
	fn settle(&mut self, copy: &track::Consumer, waiter: &kio::Waiter) {
		if self.owed.is_empty() {
			return;
		}
		copy.debts(waiter, &mut |debt_of| {
			// Frames land in order, so a group lacking one entry's lacks every later entry's.
			let mut lacks = None;
			self.owed.retain_mut(|owed| {
				if lacks == Some(owed.group) {
					return true;
				}
				let debt = debt_of(owed.group, owed.first..=owed.last);
				self.delivered |= debt.delivered;
				let Some(lacking) = debt.lacking.filter(|lacking| *lacking <= owed.last) else {
					return false;
				};
				if lacking > owed.first {
					owed.first = lacking;
					owed.at = owed.latest;
				}
				lacks = Some(owed.group);
				true
			});
		});
	}
}

/// A stale drop can precede the replacement report by the routes' latency difference.
enum Stall {
	Clear,
	Owed(Instant),
	Gap { since: Instant, cleared: Instant },
}

/// One track's standby; see the module docs.
pub(super) struct Standby {
	feed: Feed,
	evidence: Evidence,
	/// How many times the patience, starting at the budget, doubled.
	doublings: u32,
	/// When either route last showed progress, the copy's progress then, and the reports seen.
	progress: (Instant, Option<(u64, usize)>, u64),
	stall: Stall,
	deadline: Deadline,
	timers: Deadlines,
	/// It reported a lag, which it reports once: the front opens a fresh standby if one is
	/// still wanted.
	fired: bool,
	/// When its feed's subscription was accepted, from which it watches its route.
	accepted: Option<Instant>,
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
		let now = timers.now();
		Self {
			feed: Feed::open(meta, budget),
			evidence: Evidence {
				owed: VecDeque::new(),
				budget,
				reports: 0,
				delivered: false,
			},
			doublings: patience,
			progress: (now, None, 0),
			stall: Stall::Clear,
			deadline: Deadline::new(timers),
			timers: timers.clone(),
			fired: false,
			accepted: None,
		}
	}

	/// How long it waits for progress before reporting quiet.
	fn patience(&self) -> Duration {
		self.evidence
			.budget
			.saturating_mul(1 << self.doublings.min(MAX_DOUBLINGS))
	}

	/// Read what the standby reported, compare it with `copy`, the copy the track reads now, under
	/// the readers' `budget` as it stands, and resolve to a verdict, or register `waiter` for the
	/// next report or deadline. A frame keeps the time it was first reported when the budget
	/// moves. It reports quiet no sooner than `settle`, while a sweep waits for its route to answer.
	pub(super) fn poll(
		&mut self,
		copy: Option<&track::Consumer>,
		budget: Duration,
		settle: Option<Instant>,
		waiter: &kio::Waiter,
	) -> Poll<Verdict> {
		if self.fired {
			return Poll::Pending;
		}
		loop {
			let now = self.observe(copy, budget, waiter);
			let seen = (copy.and_then(|copy| copy.progress(waiter)), self.evidence.reports);
			// A delivery, of a reported frame or in the newest group, or a full budget without debt
			// ends the carried stall.
			let delivered = std::mem::take(&mut self.evidence.delivered);
			if delivered
				|| seen.0.is_some() && seen.0 != self.progress.1
				|| matches!(self.stall, Stall::Gap { cleared, .. } if self.evidence.due(cleared) <= now)
			{
				self.stall = Stall::Clear;
			}
			let lag = if let Some(owed) = self.evidence.owed.front() {
				let since = match self.stall {
					Stall::Clear => owed.at,
					Stall::Owed(since) | Stall::Gap { since, .. } => since,
				};
				self.stall = Stall::Owed(since);
				Some(self.evidence.due(since))
			} else {
				if let Stall::Owed(since) = self.stall {
					self.stall = Stall::Gap { since, cleared: now };
				}
				None
			};
			if lag.is_some_and(|lag| lag <= now) {
				self.fired = true;
				return Poll::Ready(Verdict::Lagged);
			}
			// A standby with no feed sees no progress: it reports quiet, and the front opens a
			// fresh one, no sooner than the patience it doubles each time.
			let over = self.feed.is_over();
			if !over && (self.progress.1, self.progress.2) != seen {
				self.progress = (now, seen.0, seen.1);
			} else if self.progress.0.saturating_add(self.patience()) <= now && settle.is_none_or(|at| at <= now) {
				self.progress.0 = now;
				self.doublings = self.doublings.saturating_add(1);
				return Poll::Ready(Verdict::Quiet);
			}
			let quiet = (self.progress.0.saturating_add(self.patience())).max(settle.unwrap_or(Instant::ZERO));
			self.deadline.set(Some(lag.map_or(quiet, |lag| lag.min(quiet))));
			if self.deadline.poll(waiter).is_pending() {
				return Poll::Pending;
			}
		}
	}

	/// Take every header the standby reported, under the readers' `budget` as it stands, and
	/// settle what `copy` no longer owes, registering `waiter` for the next report or change to it: what
	/// [`Self::owes`] and [`Self::accepted`] tell, as of the returned now.
	pub(super) fn observe(
		&mut self,
		copy: Option<&track::Consumer>,
		budget: Duration,
		waiter: &kio::Waiter,
	) -> Instant {
		if budget != self.evidence.budget {
			self.evidence.budget = budget;
			self.feed.update(budget);
		}
		let now = self.timers.now();
		let evidence = &mut self.evidence;
		self.feed
			.read(waiter, |group, frame| evidence.report(copy, group, frame, now));
		// Its patience runs from the acceptance, so an accepted route gets it in full.
		if self.accepted.is_none() && self.feed.is_reading() {
			self.accepted = Some(now);
			self.progress.0 = now;
		}
		if let Some(copy) = copy {
			self.evidence.settle(copy, waiter);
		}
		now
	}

	/// When its feed's subscription was accepted, if it was: a route that never answered, or
	/// refused, was never watched.
	pub(super) fn accepted(&self) -> Option<Instant> {
		self.accepted
	}

	/// Whether a frame the standby reported is still owed: the track's identity still delivers
	/// on another route, however quiet the copy it reads.
	pub(super) fn owes(&self) -> bool {
		!self.evidence.owed.is_empty()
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

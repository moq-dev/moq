use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::Wake;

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

	/// Open the group starting at `start`, if it is not yet, leaving it only a header.
	fn open(&mut self, start: u64) -> &mut group::Producer {
		(self.groups.entry(start)).or_insert_with(|| self.track.create_empty(group::Info { start }).unwrap())
	}

	/// Write the next frame of the group starting at `start`.
	fn write(&mut self, start: u64) {
		let at = Timestamp::from_millis(start).unwrap();
		self.open(start).write_frame(Frame::new(at, b"x".as_slice())).unwrap();
	}

	fn finish(&mut self, start: u64) {
		self.groups.remove(&start).unwrap().finish().unwrap();
	}
}

impl Fixture {
	fn new(patience: u32) -> Self {
		let timers = Deadlines::new(Instant::ZERO);
		let alternate = Route::new();
		let standby = Standby::new(Ok(Some(alternate.track.consume())), BUDGET, patience, &timers);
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
			.poll(Some(&self.copy.track.consume()), BUDGET, None, &kio::Waiter::noop())
	}
}

struct Flag(AtomicBool);

impl Wake for Flag {
	fn wake(self: Arc<Self>) {
		self.0.store(true, Ordering::Relaxed);
	}
}

/// A [`Fixture`] polled as a driver polls it: only once woken, by a report, its deadline, or a
/// change to the copy.
struct Driven {
	fixture: Fixture,
	flag: Arc<Flag>,
	waiter: kio::Waiter,
}

impl Driven {
	fn new() -> Self {
		let flag = Arc::new(Flag(AtomicBool::new(true)));
		let mut driven = Self {
			fixture: Fixture::new(4),
			waiter: kio::Waiter::new(flag.clone().into()),
			flag,
		};
		assert_eq!(driven.at(0, |_, _| {}), Poll::Pending);
		driven
	}

	/// Move time to `millis`, run `change` on the alternate and the copy, and poll if either woke
	/// the standby.
	fn at(&mut self, millis: u64, change: impl FnOnce(&mut Route, &mut Route)) -> Poll<Verdict> {
		(self.fixture.timers).advance(Instant::ZERO.saturating_add(Duration::from_millis(millis)));
		if let Poll::Ready(verdict) = self.poll() {
			return Poll::Ready(verdict);
		}
		change(&mut self.fixture.alternate, &mut self.fixture.copy);
		self.poll()
	}

	fn poll(&mut self) -> Poll<Verdict> {
		if !self.flag.0.swap(false, Ordering::Relaxed) {
			return Poll::Pending;
		}
		let copy = self.fixture.copy.track.consume();
		(self.fixture.standby).poll(Some(&copy), BUDGET, None, &self.waiter)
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

/// The last metadata report can arrive after the faster route dropped the group.
#[test]
fn a_gap_between_stale_and_new_reports_keeps_the_stall() {
	let mut fixture = Fixture::new(4);
	fixture.alternate.write(0);
	assert_eq!(fixture.at(0), Poll::Pending);
	fixture.copy.track.give_up(0..1, Hole::stale(Duration::ZERO));
	fixture.alternate.write(0);
	assert_eq!(fixture.at(1_000), Poll::Pending);
	fixture.alternate.finish(0);
	fixture.alternate.write(1);
	assert_eq!(fixture.at(1_040), Poll::Pending);
	assert_eq!(fixture.at(1_999), Poll::Pending);
	assert_eq!(fixture.at(2_000), Poll::Ready(Verdict::Lagged));
}

/// Silence after a stale drop cannot cause a move or age an unrelated later report.
#[test]
fn a_full_budget_without_debt_ends_the_stall() {
	let mut fixture = Fixture::new(4);
	fixture.alternate.write(0);
	assert_eq!(fixture.at(0), Poll::Pending);
	fixture.copy.track.give_up(0..1, Hole::stale(Duration::ZERO));
	assert_eq!(fixture.at(1_000), Poll::Pending);
	assert_eq!(fixture.at(2_000), Poll::Pending);
	fixture.alternate.write(1);
	assert_eq!(fixture.at(3_000), Poll::Pending);
	assert_eq!(fixture.at(4_999), Poll::Pending);
	assert_eq!(fixture.at(5_000), Poll::Ready(Verdict::Lagged));
}

/// A copy delivering an owed frame ends the stall, though its newest group holds only a header.
#[test]
fn an_older_groups_frame_ends_the_stall() {
	let mut driven = Driven::new();
	let opened = driven.at(0, |alternate, copy| {
		alternate.write(1);
		copy.open(1);
		copy.open(2);
	});
	assert_eq!(opened, Poll::Pending);
	assert_eq!(driven.at(1_950, |_, copy| copy.write(1)), Poll::Pending);
	assert_eq!(driven.at(1_950, |alternate, _| alternate.write(2)), Poll::Pending);
	assert_eq!(driven.at(3_949, |_, _| {}), Poll::Pending);
	assert_eq!(driven.at(3_950, |_, _| {}), Poll::Ready(Verdict::Lagged));
}

/// The same when the copy lets the group go, and the next report lands, before the standby looks.
#[test]
fn a_frame_given_up_after_it_was_delivered_ends_the_stall() {
	let mut driven = Driven::new();
	assert_eq!(driven.at(0, |alternate, _| alternate.write(1)), Poll::Pending);
	let delivered = driven.at(1_950, |alternate, copy| {
		copy.write(1);
		copy.open(2);
		copy.track.give_up(1..2, Hole::stale(Duration::ZERO));
		alternate.write(2);
	});
	assert_eq!(delivered, Poll::Pending);
	assert_eq!(driven.at(3_949, |_, _| {}), Poll::Pending);
	assert_eq!(driven.at(3_950, |_, _| {}), Poll::Ready(Verdict::Lagged));
}

/// A frame delivered before the alternate reported it ends a carried stall as well.
#[test]
fn a_frame_delivered_before_its_report_ends_the_stall() {
	let mut driven = Driven::new();
	assert_eq!(driven.at(0, |alternate, _| alternate.write(0)), Poll::Pending);
	let dropped = driven.at(1_000, |_, copy| {
		copy.track.give_up(0..1, Hole::stale(Duration::ZERO));
		copy.write(1);
		copy.open(2);
	});
	assert_eq!(dropped, Poll::Pending);
	let reported = driven.at(1_500, |alternate, _| {
		alternate.write(1);
		alternate.write(2);
	});
	assert_eq!(reported, Poll::Pending);
	assert_eq!(driven.at(3_499, |_, _| {}), Poll::Pending);
	assert_eq!(driven.at(3_500, |_, _| {}), Poll::Ready(Verdict::Lagged));
}

/// A delivery past a group still owed ends the stall carried from a dropped one, leaving the
/// owed group to age from its own report.
#[test]
fn a_delivery_past_an_owed_group_ends_the_carried_stall() {
	let mut driven = Driven::new();
	assert_eq!(driven.at(0, |alternate, _| alternate.write(0)), Poll::Pending);
	let dropped = driven.at(500, |alternate, copy| {
		copy.track.give_up(0..1, Hole::stale(Duration::ZERO));
		alternate.write(1);
		alternate.write(2);
		copy.open(2);
		copy.open(3);
	});
	assert_eq!(dropped, Poll::Pending);
	assert_eq!(driven.at(1_000, |_, copy| copy.write(2)), Poll::Pending);
	assert_eq!(driven.at(2_499, |_, _| {}), Poll::Pending);
	assert_eq!(driven.at(2_500, |_, _| {}), Poll::Ready(Verdict::Lagged));
}

/// The debt-free budget runs from when the copy owed nothing more, not from the next report,
/// whether the track gave the group up or an older group ended empty.
#[test]
fn a_debt_free_budget_runs_from_when_the_debt_cleared() {
	for ended in [false, true] {
		let mut driven = Driven::new();
		let opened = driven.at(0, |alternate, copy| {
			alternate.write(0);
			if ended {
				copy.open(0);
				copy.open(1);
			}
		});
		assert_eq!(opened, Poll::Pending);
		let cleared = driven.at(500, |_, copy| match ended {
			true => copy.finish(0),
			false => {
				copy.track.give_up(0..1, Hole::stale(Duration::ZERO));
			}
		});
		assert_eq!(cleared, Poll::Pending);
		assert_eq!(driven.at(3_000, |alternate, _| alternate.write(1)), Poll::Pending);
		assert_eq!(driven.at(4_999, |_, _| {}), Poll::Pending, "ended {ended}");
		assert_eq!(
			driven.at(5_000, |_, _| {}),
			Poll::Ready(Verdict::Lagged),
			"ended {ended}"
		);
	}
}

/// A copy milliseconds behind never lags, though each report lands between a group's header and
/// its only frame.
#[test]
fn single_frame_groups_reported_after_their_header_never_lag() {
	let mut driven = Driven::new();
	for group in 0..250u64 {
		let at = group * 20;
		assert_eq!(driven.at(at, |_, copy| _ = copy.open(group)), Poll::Pending);
		let reported = driven.at(at + 1, |alternate, _| {
			alternate.write(group);
			alternate.finish(group);
		});
		assert_eq!(reported, Poll::Pending, "group {group}");
		let delivered = driven.at(at + 3, |_, copy| {
			copy.write(group);
			copy.finish(group);
		});
		assert_eq!(delivered, Poll::Pending, "group {group}");
	}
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

#[test]
fn a_reset_clears_the_debt_for_the_rest_of_the_group() {
	let mut fixture = Fixture::new(4);
	fixture.alternate.write(0);
	fixture.alternate.write(0);
	fixture.copy.write(0);
	assert_eq!(fixture.at(0), Poll::Pending);
	let group = fixture.copy.groups.remove(&0).unwrap();
	crate::recv::Group::new(group)
		.reset(crate::Error::Stream(crate::StreamError::Cancel))
		.unwrap();
	assert_eq!(fixture.at(2_000), Poll::Pending);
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
	consumer.debts(&kio::Waiter::noop(), &mut |debt_of| {
		let debt = debt_of(0, 0..=1);
		assert_eq!(debt.lacking, Some(1), "the group's second frame is owed");
		assert!(debt.delivered, "its first was delivered");
	});
	assert_eq!(
		fixture
			.standby
			.poll(Some(&consumer), BUDGET, None, &kio::Waiter::noop()),
		Poll::Pending
	);
	fixture.timers.advance(Instant::ZERO.saturating_add(BUDGET));
	assert_eq!(
		fixture
			.standby
			.poll(Some(&consumer), BUDGET, None, &kio::Waiter::noop()),
		Poll::Ready(Verdict::Lagged)
	);
}

/// A copy whose publisher answered a history range before the live join asked ahead of it owes
/// the groups that join may start at, so a route stalled there lags once another reports one.
/// Neither the resolved start nor what the history range feeds says so.
#[test]
fn an_unplaced_join_beside_answered_history_owes_the_live_edge() {
	let mut fixture = Fixture::new(4);
	let history = || track::Fed::Groups(std::iter::once(0..3).collect());
	fixture.copy.track.start_at(0).unwrap();
	fixture.copy.track.set_fed(history());
	fixture.alternate.write(100);
	assert_eq!(fixture.at(0), Poll::Pending);
	assert_eq!(fixture.at(2_000), Poll::Pending, "no live range owes group 100");

	(fixture.copy.track).set_fed_beside(history(), std::iter::once(0..u64::MAX).collect());
	fixture.alternate.write(101);
	assert_eq!(fixture.at(3_000), Poll::Pending);
	assert_eq!(fixture.at(4_999), Poll::Pending);
	assert_eq!(fixture.at(5_000), Poll::Ready(Verdict::Lagged));
}

/// Silence on both routes is never a lag: it reports quiet after the patience from its feed's
/// acceptance, then after twice that.
#[test]
fn a_quiet_track_reports_quiet_with_doubling_patience() {
	let mut fixture = Fixture::new(1);
	assert_eq!(fixture.at(0), Poll::Pending, "accepted");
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

/// A standby a sweep waits on, whose route has not answered, reports quiet no sooner than the
/// setup the sweep allows, past its own patience.
#[test]
fn a_standby_a_sweep_waits_on_reports_quiet_no_sooner_than_its_setup() {
	let timers = Deadlines::new(Instant::ZERO);
	let mut standby = Standby::new(Ok(None), BUDGET, 0, &timers);
	let settle = Some(Instant::ZERO.saturating_add(Duration::from_secs(3)));
	let mut at = |millis: u64| {
		timers.advance(Instant::ZERO.saturating_add(Duration::from_millis(millis)));
		standby.poll(None, BUDGET, settle, &kio::Waiter::noop())
	};
	assert_eq!(at(2_000), Poll::Pending, "its patience ran out");
	assert_eq!(at(2_999), Poll::Pending);
	assert_eq!(at(3_000), Poll::Ready(Verdict::Quiet));
}

/// A burst of more groups than the standby holds open still reports each group's frames:
/// the lowest group is let go only after its ready headers were read.
#[test]
fn a_burst_past_the_open_groups_still_reports_each() {
	let mut fixture = Fixture::new(4);
	for start in 0..=MAX_GROUPS as u64 {
		fixture.alternate.write(start);
		if start > 0 {
			fixture.copy.write(start);
		}
	}
	assert_eq!(fixture.at(0), Poll::Pending);
	assert_eq!(fixture.at(2_000), Poll::Ready(Verdict::Lagged), "group 0 is owed");
}

/// Past the owed entries it holds, the newest report still counts: a copy catching up on
/// all but the last lags on it.
#[test]
fn a_full_backlog_keeps_the_newest_owed_frame() {
	let mut fixture = Fixture::new(4);
	let last = MAX_OWED as u64 + 10;
	for start in 0..=last {
		fixture.alternate.write(start);
		assert_eq!(fixture.at(0), Poll::Pending);
	}
	for start in 0..last {
		fixture.copy.write(start);
	}
	assert_eq!(fixture.at(1_999), Poll::Pending);
	assert_eq!(fixture.at(2_000), Poll::Ready(Verdict::Lagged), "group {last} is owed");
}

/// A run of frames reported together lags from when it was reported, however the copy
/// catches up on its first frames.
#[test]
fn a_run_caught_up_frame_by_frame_keeps_its_report_time() {
	let mut fixture = Fixture::new(4);
	for _ in 0..5 {
		fixture.alternate.write(0);
	}
	assert_eq!(fixture.at(0), Poll::Pending);
	for tick in 1..5u64 {
		fixture.copy.write(0);
		assert_eq!(fixture.at(tick * 100), Poll::Pending, "tick {tick}");
	}
	assert_eq!(fixture.at(1_999), Poll::Pending);
	assert_eq!(
		fixture.at(2_000),
		Poll::Ready(Verdict::Lagged),
		"frame 4 was reported at 0"
	);
}

/// The readers narrowing their budget judges what is already owed by the new one, from when
/// it was reported.
#[test]
fn a_narrowed_budget_judges_what_is_owed() {
	let mut fixture = Fixture::new(4);
	fixture.alternate.write(0);
	assert_eq!(fixture.at(0), Poll::Pending);
	let narrow = Duration::from_secs(1);
	let mut at = |millis| {
		fixture
			.timers
			.advance(Instant::ZERO.saturating_add(Duration::from_millis(millis)));
		fixture
			.standby
			.poll(Some(&fixture.copy.track.consume()), narrow, None, &kio::Waiter::noop())
	};
	assert_eq!(at(999), Poll::Pending);
	assert_eq!(at(1_000), Poll::Ready(Verdict::Lagged));
}

/// A standby with no feed, its route unanswered, reports quiet after its patience however
/// the copy progresses, so the front opens another.
#[test]
fn a_standby_without_a_feed_reports_quiet() {
	let timers = Deadlines::new(Instant::ZERO);
	let mut copy = Route::new();
	let mut standby = Standby::new(Ok(None), BUDGET, 0, &timers);
	for tick in 0..20u64 {
		copy.write(tick / 10 * 1_000);
		timers.advance(Instant::ZERO.saturating_add(Duration::from_millis(tick * 100)));
		assert_eq!(
			standby.poll(Some(&copy.track.consume()), BUDGET, None, &kio::Waiter::noop()),
			Poll::Pending,
			"tick {tick}"
		);
	}
	timers.advance(Instant::ZERO.saturating_add(BUDGET));
	assert_eq!(
		standby.poll(Some(&copy.track.consume()), BUDGET, None, &kio::Waiter::noop()),
		Poll::Ready(Verdict::Quiet)
	);
}

/// Before the track has a copy, every frame its standby reports is owed.
#[test]
fn a_track_without_a_copy_owes_every_report() {
	let mut fixture = Fixture::new(4);
	fixture.alternate.write(0);
	let mut at = |millis| {
		fixture
			.timers
			.advance(Instant::ZERO.saturating_add(Duration::from_millis(millis)));
		fixture.standby.poll(None, BUDGET, None, &kio::Waiter::noop())
	};
	assert_eq!(at(0), Poll::Pending);
	assert_eq!(at(1_999), Poll::Pending);
	assert_eq!(at(2_000), Poll::Ready(Verdict::Lagged));
}

/// A reader asking no max age, or a zero one, gets the default budget.
#[test]
fn the_budget_is_the_widest_max_age_or_the_default() {
	assert_eq!(budget(Duration::MAX), DEFAULT_BUDGET);
	assert_eq!(budget(Duration::ZERO), DEFAULT_BUDGET);
	assert_eq!(budget(Duration::from_secs(5)), Duration::from_secs(5));
}

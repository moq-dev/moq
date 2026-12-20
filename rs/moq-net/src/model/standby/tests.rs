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

use std::collections::BTreeMap;
use std::sync::Arc;

use super::*;
use crate::frame::Frame;
use crate::{Timestamp, broadcast, group};

const BUDGET: Duration = Duration::from_secs(2);

/// One identity's copy of the track and the groups it is writing.
struct Copy {
	track: track::Producer,
	groups: BTreeMap<u64, group::Producer>,
}

impl Copy {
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
}

/// One probe: the serving identity's copy, the rival's, and the watch comparing them.
struct Track {
	copy: Copy,
	rival: Copy,
	seen: Seen,
	watch: Watch,
	budget: Duration,
	/// Whether the serving identity's own standby owes a frame.
	owes: bool,
}

impl Track {
	fn new(budget: Duration) -> Self {
		let copy = Copy::new();
		let rival = Copy::new();
		let seen = Seen::new(Some(&copy.track.consume()), &kio::Waiter::noop());
		let watch = Watch::new(Ok(rival.track.consume()), budget);
		Self {
			copy,
			rival,
			seen,
			watch,
			budget,
			owes: false,
		}
	}
}

/// Read tracks watching one rival, with time under the test's hand.
struct Fixture {
	silence: Silence,
	tracks: Vec<Track>,
	now: Instant,
}

impl Fixture {
	fn new(budgets: &[Duration]) -> Self {
		Self {
			silence: Silence::new(Instant::ZERO),
			tracks: budgets.iter().map(|budget| Track::new(*budget)).collect(),
			now: Instant::ZERO,
		}
	}

	/// Move time to `millis` and poll each track's watch, then judge every track if one
	/// resolved, as the front does: whether the serving identity was found silent.
	fn at(&mut self, millis: u64) -> bool {
		let all: Vec<usize> = (0..self.tracks.len()).collect();
		self.polling(millis, &all)
	}

	/// [`Self::at`], reading only the rival's reports on the tracks at `woken`: the judge looks at
	/// the serving identity's progress on every probe each time it wakes.
	fn polling(&mut self, millis: u64, woken: &[usize]) -> bool {
		self.now = Instant::ZERO.saturating_add(Duration::from_millis(millis));
		self.hear();
		let mut rivaled = false;
		for index in woken {
			let track = &mut self.tracks[*index];
			let report = (track.watch).poll(&mut self.silence, track.budget, self.now, &kio::Waiter::noop());
			rivaled |= report == Report::Ready;
		}
		let widest = (self.tracks.iter()).map(|track| track.budget).max().unwrap_or_default();
		rivaled && self.silence.silent(self.now, widest)
	}

	/// Look at the serving identity's progress on every track, restarting the window on any.
	fn hear(&mut self) {
		let mut heard = false;
		for track in &mut self.tracks {
			let seen = Seen::new(Some(&track.copy.track.consume()), &kio::Waiter::noop());
			heard |= seen.heard(Some(track.seen), track.owes);
			track.seen = seen;
		}
		if heard {
			self.silence.hear(self.now);
		}
	}
}

/// A serving copy that stopped while the rival keeps reporting is silent once a full budget
/// passed with nothing from it, and not before.
#[test]
fn a_silent_copy_against_an_advancing_rival_is_silent() {
	let mut fixture = Fixture::new(&[BUDGET]);
	fixture.tracks[0].copy.write(0);
	assert!(!fixture.at(0));
	for tick in 1..20u64 {
		fixture.tracks[0].rival.write(tick / 10 * 1_000);
		assert!(!fixture.at(tick * 100), "tick {tick}");
	}
	fixture.tracks[0].rival.write(2_000);
	assert!(fixture.at(2_000), "silent a budget after the rival began reporting");
}

/// A serving copy that keeps delivering is never silent, however fast the rival reports.
#[test]
fn an_advancing_copy_is_never_silent() {
	let mut fixture = Fixture::new(&[BUDGET]);
	for tick in 0..100u64 {
		let start = tick / 10 * 1_000;
		fixture.tracks[0].rival.write(start);
		if tick % 5 == 0 {
			fixture.tracks[0].copy.write(start);
		}
		assert!(!fixture.at(tick * 100), "tick {tick}");
	}
}

/// Both quiet is no evidence: nothing is silent however long neither reports.
#[test]
fn both_quiet_is_no_evidence() {
	let mut fixture = Fixture::new(&[BUDGET]);
	fixture.tracks[0].copy.write(0);
	fixture.tracks[0].rival.write(0);
	for tick in 0..100u64 {
		assert!(!fixture.at(tick * 1_000), "tick {tick}");
	}
}

/// The serving identity's own standby owing a frame is progress: its publisher still delivers
/// on another route, which the standby moves the track to first.
#[test]
fn a_standby_owing_a_frame_is_progress() {
	let mut fixture = Fixture::new(&[BUDGET]);
	fixture.tracks[0].owes = true;
	for tick in 0..100u64 {
		fixture.tracks[0].rival.write(tick / 10 * 1_000);
		assert!(!fixture.at(tick * 100), "tick {tick}");
	}
	// Once it owes nothing, a full budget from the last it did is owed again.
	fixture.tracks[0].owes = false;
	fixture.tracks[0].rival.write(10_000);
	assert!(!fixture.at(10_000));
	fixture.tracks[0].rival.write(11_000);
	assert!(!fixture.at(11_000));
	fixture.tracks[0].rival.write(12_000);
	assert!(fixture.at(12_000));
}

/// What the rival holds when its feed opens arrives at once and proves nothing: a window opens
/// only once its feed reports, however long the serving copy was quiet before.
#[test]
fn the_rivals_first_frames_prove_nothing() {
	let mut fixture = Fixture::new(&[BUDGET]);
	let track = &mut fixture.tracks[0];
	track.copy.write(0);
	track.rival.write(9_000);
	// Watched since 0, with the copy quiet since, but the rival's feed opens only at 9 s.
	track.watch = Watch::new(Ok(track.rival.track.consume()), BUDGET);
	assert!(!fixture.at(9_000));
	fixture.tracks[0].rival.write(10_000);
	assert!(!fixture.at(10_000));
	fixture.tracks[0].rival.write(11_000);
	assert!(fixture.at(11_000));
}

/// Silence is judged across every read track, under the widest of their budgets: a narrow
/// track's rival reporting past its own budget waits out the widest.
#[test]
fn silence_waits_out_the_widest_budget() {
	let mut fixture = Fixture::new(&[BUDGET, Duration::from_secs(5)]);
	fixture.tracks[0].rival.write(0);
	assert!(!fixture.at(0));
	fixture.tracks[0].rival.write(2_000);
	assert!(!fixture.at(2_000), "past the narrow budget, short of the widest");
	fixture.tracks[0].rival.write(4_999);
	assert!(!fixture.at(4_999));
	fixture.tracks[0].rival.write(5_000);
	assert!(fixture.at(5_000));
}

/// Progress on any probe restarts the window, even one whose rival reported nothing since: the
/// judge reads every probe's copy afresh.
#[test]
fn progress_on_any_track_restarts_the_window() {
	let mut fixture = Fixture::new(&[BUDGET, BUDGET]);
	fixture.tracks[0].rival.write(0);
	assert!(!fixture.at(0));
	// Only the first track wakes, for its rival's report: the second's copy delivered unseen.
	fixture.tracks[1].copy.write(1_000);
	fixture.tracks[0].rival.write(2_000);
	assert!(!fixture.polling(2_000, &[0]), "the other track delivered");
	fixture.tracks[0].rival.write(3_999);
	assert!(!fixture.polling(3_999, &[0]));
	fixture.tracks[0].rival.write(4_000);
	assert!(fixture.polling(4_000, &[0]));
}

/// A rival with no feed, such as one that refused the track, reports nothing, so the serving
/// identity is never found silent through it.
#[test]
fn a_rival_with_no_feed_proves_nothing() {
	let mut watch = Watch::new(Err(crate::Error::Stream(crate::StreamError::NotFound)), BUDGET);
	let mut silence = Silence::new(Instant::ZERO);
	for tick in 0..100u64 {
		let now = Instant::ZERO.saturating_add(Duration::from_secs(tick));
		let report = watch.poll(&mut silence, BUDGET, now, &kio::Waiter::noop());
		assert_eq!(report, Report::Pending, "tick {tick}");
	}
}

/// A watch distinguishes idle polls, early rival reports, and reports past a full budget.
#[test]
fn a_watch_reports_only_new_rival_progress() {
	let mut rival = Copy::new();
	let mut watch = Watch::new(Ok(rival.track.consume()), BUDGET);
	let mut silence = Silence::new(Instant::ZERO);
	assert_eq!(
		watch.poll(&mut silence, BUDGET, Instant::ZERO, &kio::Waiter::noop()),
		Report::Pending
	);

	rival.write(0);
	assert_eq!(
		watch.poll(&mut silence, BUDGET, Instant::ZERO, &kio::Waiter::noop()),
		Report::Reported
	);
	assert_eq!(
		watch.poll(&mut silence, BUDGET, Instant::ZERO, &kio::Waiter::noop()),
		Report::Pending
	);

	let before = Instant::ZERO.saturating_add(Duration::from_secs(1));
	rival.write(1_000);
	assert_eq!(
		watch.poll(&mut silence, BUDGET, before, &kio::Waiter::noop()),
		Report::Reported
	);

	let after = Instant::ZERO.saturating_add(BUDGET);
	rival.write(2_000);
	assert_eq!(
		watch.poll(&mut silence, BUDGET, after, &kio::Waiter::noop()),
		Report::Ready
	);
	assert_eq!(
		watch.poll(&mut silence, BUDGET, after, &kio::Waiter::noop()),
		Report::Pending
	);
}

impl Fixture {
	/// Move time to `millis`, poll every track's watch, and ask whether neither identity showed
	/// progress for `patience`, as the judge does each time it wakes.
	fn quiet(&mut self, millis: u64, patience: Duration) -> bool {
		self.at(millis);
		self.silence.quiet(self.now, patience)
	}
}

/// Neither identity showing progress for the patience makes the rival quiet, and either one
/// showing progress puts it off: the serving identity's, or a report from the rival.
#[test]
fn quiet_once_neither_shows_progress_for_the_patience() {
	let mut fixture = Fixture::new(&[BUDGET]);
	assert!(!fixture.quiet(1_900, BUDGET), "before the patience");
	assert_eq!(fixture.silence.deadline(BUDGET), Instant::ZERO.saturating_add(BUDGET));
	assert!(fixture.quiet(2_000, BUDGET), "nothing from either for the patience");

	let mut fixture = Fixture::new(&[BUDGET]);
	fixture.tracks[0].copy.write(0);
	assert!(!fixture.quiet(1_500, BUDGET), "the serving identity's progress");
	assert!(!fixture.quiet(3_000, BUDGET), "within the patience of that progress");
	assert!(fixture.quiet(3_500, BUDGET));

	let mut fixture = Fixture::new(&[BUDGET]);
	fixture.tracks[0].rival.write(0);
	assert!(!fixture.quiet(1_500, BUDGET), "a report from the rival");
	assert!(!fixture.quiet(3_000, BUDGET));
	assert!(fixture.quiet(3_500, Duration::from_secs(2)));
	assert!(
		!fixture.quiet(3_500, Duration::from_secs(4)),
		"a doubled patience waits longer"
	);
}

/// A patience doubles with each turn the rival moved on, and stops doubling past the cap.
#[test]
fn patience_doubles_per_turn() {
	assert_eq!(patience(BUDGET, 0), BUDGET);
	assert_eq!(patience(BUDGET, 2), BUDGET * 4);
	assert_eq!(patience(BUDGET, 99), patience(BUDGET, MAX_DOUBLINGS));
}

/// A sweep waits for the probes it asked, as they stood, each to finish its generation: a probe
/// that came since is not waited for, and one that left is waited for no more.
#[test]
fn a_sweep_waits_for_the_probes_it_asked() {
	let mut sweep = Sweep::new(3, ["video", "audio"]);
	assert!(sweep.asks(&"video"));
	assert!(!sweep.asks(&"late"));
	assert!(
		!sweep.done([("video", 3), ("audio", 2), ("late", 0)]),
		"audio has not finished"
	);
	assert!(
		sweep.done([("video", 3), ("late", 0)]),
		"audio left, and the late probe is not asked"
	);
	assert!(
		sweep.done([("video", 3), ("audio", 0)]),
		"a probe that left is not asked again when it returns"
	);
}

/// A standby's sweep counts each route it watched a full budget from its feed's acceptance without
/// a frame the copy owes, whichever moved it there, so time already watched counts, and moves on
/// until it examined every route it takes turns on.
#[test]
fn a_standby_examines_each_route_for_a_budget() {
	let at = |millis: u64| Instant::ZERO.saturating_add(Duration::from_millis(millis));
	let watched = |route, sent, accepted| Watched { route, sent, accepted };
	let mut examined = Examined::new(1);
	assert_eq!(
		examined.step(&[], None, false, BUDGET, at(0)),
		Examine::Done,
		"no other route"
	);

	let mut examined = Examined::new(1);
	let routes = [2, 3];
	// Watching route 2 since 1 s: it has its budget at 3 s.
	assert_eq!(
		examined.step(
			&routes,
			Some(watched(2, at(1_000), Some(at(1_000)))),
			false,
			BUDGET,
			at(1_500)
		),
		Examine::Until(at(3_000))
	);
	assert_eq!(
		examined.step(
			&routes,
			Some(watched(2, at(1_000), Some(at(1_000)))),
			true,
			BUDGET,
			at(3_000)
		),
		Examine::Wait,
		"a route reporting a frame the copy owes is no route examined"
	);
	assert_eq!(
		examined.step(
			&routes,
			Some(watched(2, at(1_000), Some(at(1_000)))),
			false,
			BUDGET,
			at(3_000)
		),
		Examine::Move
	);
	// The standby's own patience moved it on to route 3 at 4 s, before the sweep did.
	assert_eq!(
		examined.step(
			&routes,
			Some(watched(3, at(4_000), Some(at(4_000)))),
			false,
			BUDGET,
			at(4_000)
		),
		Examine::Until(at(6_000)),
		"a route moved to gets its full budget"
	);
	assert_eq!(
		examined.step(
			&routes,
			Some(watched(3, at(4_000), Some(at(4_000)))),
			false,
			BUDGET,
			at(6_000)
		),
		Examine::Done
	);
	assert!(examined.is_done());
	assert_eq!(examined.generation(), 1);

	// A route watched a full budget before the sweep began counts at once.
	let mut examined = Examined::new(2);
	assert_eq!(
		examined.step(&[2], Some(watched(2, at(0), Some(at(0)))), false, BUDGET, at(5_000)),
		Examine::Done
	);

	// The sweep examines the routes there when it began: one that left is waited for no more, and
	// one that arrived waits for the next sweep, so churn never holds it up.
	let mut examined = Examined::new(3);
	assert_eq!(
		examined.step(&[2, 3], Some(watched(2, at(0), Some(at(0)))), false, BUDGET, at(1_000)),
		Examine::Until(at(2_000))
	);
	assert_eq!(
		examined.step(
			&[2, 4],
			Some(watched(4, at(1_500), Some(at(1_500)))),
			false,
			BUDGET,
			at(1_500)
		),
		Examine::Move,
		"an arrival is no member"
	);
	assert_eq!(
		examined.step(
			&[2, 4],
			Some(watched(2, at(1_600), Some(at(1_600)))),
			false,
			BUDGET,
			at(3_600)
		),
		Examine::Done,
		"route 3 left, and route 4 arrived since"
	);

	// A route still setting up is not examined until twice the budget after the standby was sent
	// there, whatever the standby's own patience; once accepted, it gets a full budget from acceptance.
	let mut examined = Examined::new(4);
	let (pending, accepted) = (watched(2, at(9_000), None), watched(3, at(13_000), Some(at(16_000))));
	assert_eq!(
		examined.step(&[2, 3], Some(pending), false, BUDGET, at(11_000)),
		Examine::Until(at(13_000)),
		"a feed not yet accepted"
	);
	assert_eq!(
		examined.step(&[2, 3], Some(pending), false, BUDGET, at(13_000)),
		Examine::Move,
		"unanswered twice the budget after it was sent"
	);
	assert_eq!(
		examined.step(&[2, 3], Some(accepted), false, BUDGET, at(17_000)),
		Examine::Until(at(18_000)),
		"a full budget from acceptance, past the setup"
	);
	assert_eq!(
		examined.step(&[2, 3], Some(accepted), false, BUDGET, at(18_000)),
		Examine::Done
	);
	// The setup is never shorter than the default budget, however narrow the readers' budget.
	assert_eq!(setup(Duration::from_millis(300)), super::super::standby::DEFAULT_BUDGET);
}

use std::time::Duration;

use super::*;

/// An account on a pool that any bill puts over its capacity, so a debt it is owed stands.
fn account() -> (cache::Pool, Arc<cache::Track>) {
	let pool = cache::Pool::new(cache::Config::default().with_capacity(1));
	let track = cache::Track::new(pool.clone(), Default::default(), Default::default(), kio::Weak::new());
	(pool, track)
}

/// Leave the track's readers `debt` to pay.
fn owe(track: &cache::Track, mut debt: u64) {
	track.owe_readers(&mut debt);
}

/// Each run past the handed-out prefix bills a fixed cost, released when the record goes.
#[test]
fn a_record_bills_each_run() {
	let (pool, track) = account();
	let mut record = Record::default();
	for key in 0..4 {
		record.delivered.insert(key);
	}
	record.settle(|| track.clone(), &mut (), Standing::default());
	assert_eq!(pool.used(), 0, "a lone prefix bills nothing");
	for key in (10..1_000).step_by(2) {
		record.reported.insert(key..key + 1, Report::Final);
	}
	record.settle(|| track.clone(), &mut (), Standing::default());
	assert_eq!(pool.used(), 495 * RUN_OVERHEAD);
	drop(record);
	assert_eq!(pool.used(), 0);
}

/// Under a debt its track could not pay, a record folds what is final into its floor:
/// handed-out groups and reports, however many keys a run spans.
/// Folded keys count as handed out and reported.
#[test]
fn a_debt_folds_the_final_prefix() {
	let (pool, track) = account();
	let mut record = Record::default();
	record.delivered.insert(0);
	record.reported.insert(1..u64::MAX / 2, Report::Final);
	record.delivered.insert(u64::MAX / 2);
	record
		.reported
		.insert(u64::MAX / 2 + 1..u64::MAX / 2 + 2, Report::Final);
	record.settle(|| track.clone(), &mut (), Standing::default());
	assert_eq!(pool.used(), 3 * RUN_OVERHEAD);
	owe(&track, pool.used());
	record.settle(|| track.clone(), &mut (), Standing::default());
	assert_eq!(pool.used(), 0, "all of it folded");
	assert!(
		record.told(7) && record.delivered.contains(7),
		"a folded drop stays dropped"
	);
	assert_eq!(record.report(0..u64::MAX / 2 + 2, &Hole::Skip, false), None);
	let mut untold = RangeSet::new();
	untold.insert(u64::MAX / 2 + 2..u64::MAX / 2 + 3);
	assert_eq!(record.untold(0..u64::MAX / 2 + 3), untold);
}

/// A reader that joined above key 0, as at a sparse-key track's live edge or its oldest
/// group, folds the final stretch from the lowest key it settled, though nothing settled
/// the keys below it, which stay owed should a group arrive there.
#[test]
fn a_debt_folds_from_the_lowest_key_settled() {
	let (pool, track) = account();
	let mut record = Record::default();
	for key in [1_000, 2_000, 3_000] {
		record.delivered.insert(key);
		record.reported.insert(key + 1..key + 1_000, Report::Final);
	}
	record.pending.insert(4_000..4_001, Pending::own(Hole::Drop));
	record.settle(|| track.clone(), &mut (), Standing::default());
	owe(&track, pool.used());
	record.settle(|| track.clone(), &mut (), Standing::default());
	assert_eq!(
		pool.used(),
		2 * RUN_OVERHEAD,
		"the stretch, and the run still to report"
	);
	assert!(record.delivered.contains(2_500) && record.told(2_500));
	assert!(
		!record.delivered.contains(999) && !record.told(999),
		"below it stays owed"
	);
	assert!(!record.told(4_000), "the run still to report stays");
}

/// A reader whose ranges start above a key nothing settled, which it no longer asks for,
/// folds the final stretches from where they start, and leaves those below as they are.
#[test]
fn a_debt_folds_from_where_the_reader_starts() {
	let (pool, track) = account();
	let mut record = Record::default();
	for key in [1_000, 1_100, 2_000, 3_000] {
		record.delivered.insert(key);
		let end = if key < 2_000 { key + 100 } else { key + 1_000 };
		record.reported.insert(key + 1..end, Report::Final);
	}
	record.settle(|| track.clone(), &mut (), Standing::default());
	assert_eq!(pool.used(), 7 * RUN_OVERHEAD);
	owe(&track, pool.used());
	let started = Standing {
		from: 1_500,
		..Standing::default()
	};
	// What the reader gave up inside the stretch is settled with it, so it bills nothing.
	let mut forgotten = Forgotten(Vec::new());
	record.settle(|| track.clone(), &mut forgotten, started);
	assert_eq!(pool.used(), 5 * RUN_OVERHEAD, "the stretch from its start folds");
	assert!(record.delivered.contains(3_500) && record.told(3_500));
	assert!(!record.delivered.contains(1_050), "below its start stays as it was");
	assert!(!record.told(1_500), "below its start stays owed");
	assert_eq!(
		forgotten.0,
		std::slice::from_ref(&(2_000..4_000)),
		"the stretch, beside the record too"
	);
}

/// Under a debt, every final stretch folds, also those above a key still owed, such as a
/// miss its fills have yet to answer: what stays is bounded by the keys owed.
#[test]
fn a_debt_folds_every_stretch_past_an_owed_key() {
	let (pool, track) = account();
	let mut record = Record::default();
	record.delivered.insert(1_000);
	for key in [2_000, 3_000, 5_000, 6_000] {
		record.delivered.insert(key);
		record.reported.insert(key + 1..key + 1_000, Report::Final);
	}
	record.settle(|| track.clone(), &mut (), Standing::default());
	assert_eq!(pool.used(), 8 * RUN_OVERHEAD);
	owe(&track, pool.used());
	record.settle(|| track.clone(), &mut (), Standing::default());
	assert_eq!(pool.used(), 4 * RUN_OVERHEAD, "both stretches fold");
	assert!(record.told(2_500) && record.told(6_500));
	assert!(!record.told(1_500) && !record.told(4_500), "the keys owed stay owed");
}

/// What a reader holds beside its record, here only what it was told to forget.
struct Forgotten(Vec<std::ops::Range<u64>>);

impl Beside for Forgotten {
	fn runs(&self) -> u64 {
		0
	}

	fn given_up_end(&self, _key: u64) -> Option<u64> {
		None
	}

	fn next_held(&self, _key: u64) -> Option<u64> {
		None
	}

	fn forget(&mut self, folded: std::ops::Range<u64>) {
		self.0.push(folded);
	}
}

/// The group a read hands out stays above the fold: its publisher has yet to tell its wire
/// of it, and takes a key below the floor as told already.
#[test]
fn a_debt_folds_short_of_the_handed_group() {
	let (pool, track) = account();
	let mut record = Record::default();
	record.delivered.insert(0);
	record.reported.insert(1..3, Report::Final);
	record.delivered.insert(3);
	record.reported.insert(5..6, Report::Final);
	record.settle(|| track.clone(), &mut (), Standing::default());
	owe(&track, pool.used());
	record.settle(
		|| track.clone(),
		&mut (),
		Standing {
			handed: Some(3),
			..Standing::default()
		},
	);
	assert!(record.told(2), "the drops below it fold");
	assert!(!record.told(3), "the handed group stays to be told");
}

/// A run the reader gave up beside its record, such as a drop it took from the track's drop
/// set, is its own final verdict: a debt folds the floor over it rather than stopping at
/// the gap, and forgets it below the floor.
#[test]
fn a_debt_folds_over_what_the_reader_gave_up_beside_it() {
	struct GivenUp(Option<Range<u64>>);
	impl Beside for GivenUp {
		fn runs(&self) -> u64 {
			u64::from(self.0.is_some())
		}
		fn given_up_end(&self, key: u64) -> Option<u64> {
			self.0.as_ref().filter(|run| run.contains(&key)).map(|run| run.end)
		}
		fn next_held(&self, key: u64) -> Option<u64> {
			self.0
				.as_ref()
				.filter(|run| run.end > key)
				.map(|run| run.start.max(key))
		}
		fn forget(&mut self, folded: Range<u64>) {
			self.0 = self
				.0
				.take()
				.filter(|run| run.start >= folded.end || run.end <= folded.start);
		}
	}
	let (pool, track) = account();
	let mut record = Record::default();
	let mut beside = GivenUp(Some(1..2));
	record.delivered.insert(0);
	record.delivered.insert(2);
	record.reported.insert(4..5, Report::Final);
	record.settle(|| track.clone(), &mut beside, Standing::default());
	owe(&track, pool.used());
	record.settle(|| track.clone(), &mut beside, Standing::default());
	assert!(record.told(1) && record.told(2), "folded over the gap it gave up");
	assert_eq!(beside.0, None, "and forgot it below the floor");
	assert!(!record.told(3), "a key nothing settled stops the fold");
}

/// A reader that reports what it gave up, as a drop poll does, settles such a run only once
/// it reported it: a debt folding over it first would leave its wire never told.
#[test]
fn a_debt_stops_at_what_a_reporting_reader_gave_up_unreported() {
	struct GivenUp(Range<u64>);
	impl Beside for GivenUp {
		fn runs(&self) -> u64 {
			1
		}
		fn given_up_end(&self, key: u64) -> Option<u64> {
			self.0.contains(&key).then_some(self.0.end)
		}
		fn next_held(&self, key: u64) -> Option<u64> {
			(self.0.end > key).then_some(self.0.start.max(key))
		}
		fn forget(&mut self, _folded: Range<u64>) {}
	}
	let reporting = || Standing {
		reports: true,
		..Standing::default()
	};
	let (pool, track) = account();
	let mut record = Record::default();
	let mut beside = GivenUp(1..2);
	record.delivered.insert(0);
	record.delivered.insert(2);
	record.reported.insert(3..4, Report::Final);
	record.delivered.insert(4);
	record.settle(|| track.clone(), &mut beside, reporting());
	owe(&track, pool.used());
	record.settle(|| track.clone(), &mut beside, reporting());
	assert!(record.told(0), "what it handed out below folds");
	assert!(!record.told(1), "the run it has yet to report stops the fold");
	assert!(
		record.told(2) && record.told(4),
		"the settled stretch above still compacts"
	);
	assert_eq!(
		record.report(1..2, &Hole::Skip, false),
		Some(1..2),
		"and is reported after"
	);
}

/// A front learns a copy's stale skip before it takes the matching drop from the copy.
#[test]
fn a_debt_leaves_a_forwarded_skip_for_the_drop_poll() {
	let (pool, track) = account();
	let mut record = Record::default();
	let reader = Standing {
		reports: true,
		..Default::default()
	};
	let age = Duration::from_millis(40);
	record.skipped.insert(0, age);
	record.tell(1..3, Report::Final);
	record.delivered.insert(3);
	record.settle(|| track.clone(), &mut (), reader.clone());
	owe(&track, pool.used());
	record.settle(|| track.clone(), &mut (), reader);
	assert_eq!(record.report(0..1, &Hole::stale(age), false), Some(0..1));
}

/// A debt that needs a run this reader was promised, one given up and not reported yet or
/// a run above one, never ends it, at any capacity: the run is owed for a moment, and
/// what is final below it still folds.
#[test]
fn a_debt_on_a_promise_leaves_the_reader() {
	for capacity in [0, 1] {
		let pool = cache::Pool::new(cache::Config::default().with_capacity(capacity));
		let track = cache::Track::new(pool.clone(), Default::default(), Default::default(), kio::Weak::new());
		let mut record = record_with_promise();
		record.settle(|| track.clone(), &mut (), Standing::default());
		owe(&track, pool.used());
		record.settle(|| track.clone(), &mut (), Standing::default());
		assert!(record.told(1), "capacity {capacity}: the drop below it folded");
		assert!(!record.told(2), "capacity {capacity}: the promise stays owed");
		assert_eq!(
			pool.used(),
			499 * RUN_OVERHEAD,
			"capacity {capacity}: the promise and the reports above it"
		);
	}
}

/// A run given up and not reported yet, or a key nothing settled, is no fold's to
/// forget either; a debt the fold pays leaves the reader running.
#[test]
fn a_debt_the_fold_pays_leaves_the_reader() {
	let (pool, track) = account();
	let mut record = Record::default();
	record.delivered.insert(0);
	record.reported.insert(1..2, Report::Final);
	record.pending.insert(2..3, Pending::own(Hole::Drop));
	record.skipped.insert(4, Duration::from_secs(1));
	record.settle(|| track.clone(), &mut (), Standing::default());
	owe(&track, RUN_OVERHEAD);
	record.settle(|| track.clone(), &mut (), Standing::default());
	assert_eq!(pool.used(), 2 * RUN_OVERHEAD, "the drop folded");
	assert!(!record.told(2), "the run given up is still owed");
}

/// A pool over its capacity by cached groups its tracks could not evict yet owes its
/// readers only what their records are over: none, when they fit.
#[test]
fn cached_groups_past_the_capacity_owe_no_reader() {
	let pool = cache::Pool::new(cache::Config::default().with_capacity(1 << 20));
	let track = cache::Track::new(pool.clone(), Default::default(), Default::default(), kio::Weak::new());
	let mut cached = track.charge();
	cached.add(4 << 20);
	let mut record = record_with_promise();
	record.settle(|| track.clone(), &mut (), Standing::default());
	let excess = pool.excess().expect("the cached group is over");
	owe(&track, excess);
	assert_eq!(
		record.bill.as_ref().map(cache::Reader::debt),
		Some(0),
		"the record fits the capacity"
	);
}

/// A record holding a promise it cannot fold, and enough reports above it that ending it
/// frees more than evicting a group would.
fn record_with_promise() -> Record {
	let mut record = Record::default();
	record.delivered.insert(0);
	record.reported.insert(1..2, Report::Final);
	record.pending.insert(2..3, Pending::own(Hole::Drop));
	for key in (5..1_000).step_by(2) {
		record.reported.insert(key..key + 1, Report::Final);
	}
	record
}

/// A record on a pool with room, so it owes no debt.
fn roomy() -> (cache::Pool, Arc<cache::Track>) {
	let pool = cache::Pool::new(cache::Config::default().with_capacity(1 << 30));
	let track = cache::Track::new(pool.clone(), Default::default(), Default::default(), kio::Weak::new());
	(pool, track)
}

/// Standing for a reader whose ranges hold each first to last key in `runs`.
fn ranged(runs: &[(u64, u64)]) -> Standing<'static> {
	Standing {
		ranges: Some(std::borrow::Cow::Owned(Cover::new(
			runs.iter().map(|(first, last)| *first..=*last),
		))),
		..Standing::default()
	}
}

/// A wire publisher keeps delivered and reported keys when ranges move, so widening them
/// never reopens a group or names it again. Open gaps still count toward the reader limit.
#[test]
fn wire_history_counts_held_gaps_outside_ranges() {
	let mut record = Record::default();
	record.retain_wire_history();
	record.limit_gaps(0);
	let inside = Cover::new(std::iter::once(10..=20));
	record.judge_gaps(vec![(11..20, Gap::Held)], false, Some(&inside));
	assert!(record.exceeded().is_none(), "held gaps inside the range are exempt");
	record.judge_gaps(vec![(21..30, Gap::Held)], false, Some(&inside));
	assert!(record.exceeded().is_some(), "held gaps outside the range are bounded");
}

#[test]
fn moved_ranges_keep_wire_history_and_bound_open_gaps() {
	let (_pool, track) = roomy();
	let mut record = Record::default();
	record.retain_wire_history();
	record.limit_gaps(1);
	for key in [10, 20, 30] {
		record.delivered.insert(key);
		record.tell(key..key + 1, Report::Final);
	}
	record.settle(|| track.clone(), &mut (), ranged(&[(10, 30)]));
	assert!(record.delivered.contains(10));
	assert!(record.told(10));

	// Moving away leaves the gaps open, but the delivered and reported history remains.
	for key in [40, 50, 60, 70] {
		record.delivered.insert(key);
		record.tell(key..key + 1, Report::Final);
	}
	record.settle(|| track.clone(), &mut (), ranged(&[(70, 70)]));
	assert!(record.delivered.contains(10));
	assert!(record.told(10));
	let gaps = record.gaps();
	let settled_empty = Cover::default();
	record.judge_gaps(gaps, false, Some(&settled_empty));
	assert!(record.exceeded().is_some(), "open gaps must trip the record bound");
}

/// An unsettled live window has no range cover yet. Its historical held gaps are not outside a
/// settled empty range and must not exhaust the wire record before the join is placed.
#[test]
fn wire_history_does_not_count_gaps_before_window_placement() {
	let mut record = Record::default();
	record.retain_wire_history();
	record.limit_gaps(0);
	record.judge_gaps(vec![(1..2, Gap::Held)], false, None);
	assert!(record.exceeded().is_none(), "unplaced gaps are deferred");
}

#[test]
fn moved_ranges_retire_the_gaps_they_left() {
	let (_pool, track) = roomy();
	let mut record = Record::default();
	for key in (10..=50).step_by(10) {
		record.delivered.insert(key);
		record.tell(key..key + 1, Report::Final);
	}
	record.settle(|| track.clone(), &mut (), ranged(&[(50, 50)]));
	assert_eq!(record.delivered.runs(), 1, "50 alone");
	assert_eq!(record.reported.len(), 1, "and its report");
	for key in [10, 25, 40] {
		assert!(!record.delivered.contains(key) && !record.told(key), "{key} forgotten");
	}

	// Its ranges move above it: the gap the move left retires.
	for key in [60, 70] {
		record.delivered.insert(key);
		record.tell(key..key + 1, Report::Final);
	}
	record.settle(|| track.clone(), &mut (), ranged(&[(70, 70)]));
	assert_eq!(record.delivered.runs(), 1, "70 alone");
	assert!(!record.told(55) && !record.told(60));
	assert!(record.told(70));
}

/// A key the ranges still hold stays as it was, as does a run owed for a moment: one given
/// up and not reported yet, or a miss still asked. So does a stale skip, which a wider
/// budget offers again while no debt folds it. Each stops the stretch that would retire
/// past it, and the highest gap stays.
#[test]
fn moved_ranges_keep_what_is_still_owed() {
	struct Asked(Range<u64>);
	impl Beside for Asked {
		fn runs(&self) -> u64 {
			0
		}
		fn given_up_end(&self, _key: u64) -> Option<u64> {
			None
		}
		fn next_held(&self, key: u64) -> Option<u64> {
			(self.0.end > key).then(|| self.0.start.max(key))
		}
		fn forget(&mut self, _folded: Range<u64>) {}
	}
	let (_pool, track) = roomy();
	let mut record = Record::default();
	for key in (10..=80).step_by(10) {
		record.delivered.insert(key);
	}
	record.pending.insert(25..26, Pending::own(Hole::Drop));
	record.skipped.insert(65, Duration::from_secs(1));
	let mut asked = Asked(15..16);
	record.settle(|| track.clone(), &mut asked, ranged(&[(36, 40)]));
	for owed in [25, 65] {
		assert_eq!(record.next_held(owed), Some(owed), "{owed} stays owed");
	}
	for kept in [40, 70, 80] {
		assert!(record.delivered.contains(kept), "{kept} kept");
	}
	for retired in [10, 20, 30, 50, 60] {
		assert!(!record.delivered.contains(retired), "{retired} forgotten");
	}
}

/// A gap retires only once the ranges move: the same ranges again judge nothing anew.
#[test]
fn unmoved_ranges_retire_nothing_anew() {
	let (_pool, track) = roomy();
	let mut record = Record::default();
	let reader = ranged(&[(0, 0)]);
	record.delivered.insert(0);
	record.settle(|| track.clone(), &mut (), reader.clone());
	for key in [10, 20, 30] {
		record.delivered.insert(key);
	}
	record.settle(|| track.clone(), &mut (), reader);
	assert_eq!(record.delivered.runs(), 4, "no move, no retirement");
}

/// A debt never exceeds what the records are over the capacity, whatever paid it, and is
/// forgiven once they are back within it: nothing needs the room any more.
#[test]
fn a_debt_is_paid_by_any_shrink_and_forgiven_without_pressure() {
	let pool = cache::Pool::new(cache::Config::default().with_capacity(2 * RUN_OVERHEAD));
	let track = cache::Track::new(pool.clone(), Default::default(), Default::default(), kio::Weak::new());
	let mut bill = track.reader();
	bill.set(4 * RUN_OVERHEAD);
	owe(&track, 3 * RUN_OVERHEAD);
	assert_eq!(bill.debt(), 2 * RUN_OVERHEAD, "only what the record is over");
	bill.set(3 * RUN_OVERHEAD);
	assert_eq!(bill.debt(), RUN_OVERHEAD, "the shrink paid what it freed");
	bill.set(2 * RUN_OVERHEAD);
	assert_eq!(bill.debt(), 0, "within its capacity, the pool forgives the rest");
	bill.set(5 * RUN_OVERHEAD);
	assert_eq!(bill.debt(), 0, "a later pressure owes nothing of it");
}

/// Served groups, declared skips, and wire-final stale drops all coalesce into one final run
/// in `reported` without touching `delivered`.
#[test]
fn final_reports_coalesce_without_fragmenting_reported() {
	let mut record = Record::default();
	// Lagging viewer: stale OLD drops alternating with skips, nothing handed out.
	for i in 0..500u64 {
		let key = 1_000 + i * 17;
		assert_eq!(
			record.report(key..key + 1, &Hole::stale(Duration::from_secs(1)), false),
			Some(key..key + 1)
		);
		assert_eq!(
			record.report(key + 1..key + 17, &Hole::Skip, false),
			Some(key + 1..key + 17)
		);
	}
	assert_eq!(record.reported.len(), 1, "stale wire drops and skips coalesce");
	assert_eq!(record.delivered.runs(), 0, "skips alone never create runs in delivered");

	// Healthy sparse live reader: served keys and declared skips coalesce in `reported`.
	let mut healthy = Record::default();
	for i in 0..500u64 {
		let key = 1_000 + i * 17;
		healthy.delivered.insert(key);
		healthy.tell(key..key + 1, Report::Final);
		if i > 0 {
			assert_eq!(healthy.report(key - 16..key, &Hole::Skip, false), Some(key - 16..key));
		}
	}
	assert_eq!(healthy.reported.len(), 1);
}

/// A key-order reader's unreturned stale gap stays withdrawable until finalized or untold,
/// and `untell` never punches a hole in `delivered`.
#[test]
fn withdrawable_report_stays_distinct_and_untell_preserves_delivered() {
	let mut record = Record::default();
	record.delivered.insert(10);
	record.tell(10..11, Report::Final);
	assert_eq!(
		record.report(11..12, &Hole::stale(Duration::from_secs(1)), true),
		Some(11..12)
	);
	assert_eq!(record.reported.get(&11), Some(&Report::Stale(Duration::from_secs(1))));
	assert!(!record.delivered.contains(11), "a stale drop is never delivered");

	// Passing 11 in `delivered` and then withdrawing its report keeps `delivered` intact.
	record.delivered.forget_below(12);
	record.untell(11..12);
	assert!(!record.told(11));
	assert!(
		record.delivered.contains(11),
		"untell never punches a hole in delivered"
	);

	// Finalizing a withdrawable report coalesces it with neighbouring final runs.
	assert_eq!(
		record.report(11..12, &Hole::stale(Duration::from_secs(1)), true),
		Some(11..12)
	);
	record.tell(12..13, Report::Final);
	assert_eq!(record.reported.len(), 3);
	record.tell(11..12, Report::Final);
	assert_eq!(record.reported.len(), 1);
}

/// Differential property test: across random sparse deliveries, out-of-order skips, final and
/// stale drops, `tell`, and `untell`, `Record` matches a ground-truth key-by-key model:
/// dropped-only keys never appear in `delivered`, `told` and `Accounted::first_gap` stay
/// exact, and steady sparse patterns stay O(1) runs.
#[test]
fn structural_coalescing_matches_reference_model() {
	use std::collections::{BTreeMap, BTreeSet};

	struct Rng(u64);
	impl Rng {
		fn next(&mut self) -> u64 {
			self.0 ^= self.0 << 13;
			self.0 ^= self.0 >> 7;
			self.0 ^= self.0 << 17;
			self.0
		}
		fn below(&mut self, n: u64) -> u64 {
			self.next() % n
		}
	}

	for seed in 1..=64u64 {
		let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15));
		let mut record = Record::default();
		let mut handed = BTreeSet::<u64>::new();
		let mut skipped = BTreeSet::<u64>::new();
		let mut reported = BTreeMap::<u64, Report>::new();

		const MAX_KEY: u64 = 128;
		for _ in 0..250 {
			match rng.below(5) {
				// Hand out a non-skipped key.
				0 => {
					let key = rng.below(MAX_KEY);
					if !skipped.contains(&key) {
						record.delivered.insert(key);
						handed.insert(key);
					}
				}
				// Report a skip on a range containing no handed-out key.
				1 => {
					let start = rng.below(MAX_KEY);
					let end = (start + 1 + rng.below(12)).min(MAX_KEY);
					if (start..end).all(|k| !handed.contains(&k)) {
						let withdrawable = rng.below(2) == 0;
						let expected: Vec<u64> = (start..end).filter(|k| !reported.contains_key(k)).collect();
						let mut got = Vec::new();
						while let Some(gap) = record.report(start..end, &Hole::Skip, withdrawable) {
							got.extend(gap);
						}
						assert_eq!(got, expected, "seed {seed}: skip {start}..{end}");
						for k in got {
							reported.insert(k, Report::Final);
						}
						for k in start..end {
							skipped.insert(k);
						}
					}
				}
				// Report a final or stale drop.
				2 => {
					let start = rng.below(MAX_KEY);
					let end = (start + 1 + rng.below(8)).min(MAX_KEY);
					let stale = rng.below(2) == 0;
					let withdrawable = rng.below(2) == 0;
					let hole = match stale {
						true => Hole::stale(Duration::from_secs(1)),
						false => Hole::Drop,
					};
					let expected_report = match stale && withdrawable {
						true => Report::Stale(Duration::from_secs(1)),
						false => Report::Final,
					};
					let expected: Vec<u64> = (start..end).filter(|k| !reported.contains_key(k)).collect();
					let mut got = Vec::new();
					while let Some(gap) = record.report(start..end, &hole, withdrawable) {
						got.extend(gap);
					}
					assert_eq!(got, expected, "seed {seed}: drop {start}..{end}");
					for k in got {
						reported.insert(k, expected_report);
					}
				}
				// Tell a range final.
				3 => {
					let start = rng.below(MAX_KEY);
					let end = (start + 1 + rng.below(6)).min(MAX_KEY);
					record.tell(start..end, Report::Final);
					for k in start..end {
						reported.insert(k, Report::Final);
					}
				}
				// Untell a range.
				_ => {
					let start = rng.below(MAX_KEY);
					let end = (start + 1 + rng.below(6)).min(MAX_KEY);
					record.untell(start..end);
					for k in start..end {
						reported.remove(&k);
					}
				}
			}

			// Every handed-out key is in `delivered`; no key that is neither handed-out nor
			// skipped (i.e. dropped-only or untouched) ever appears in `delivered`.
			for k in 0..MAX_KEY {
				if handed.contains(&k) {
					assert!(record.delivered.contains(k), "seed {seed}: missing handed key {k}");
				} else if !skipped.contains(&k) {
					assert!(
						!record.delivered.contains(k),
						"seed {seed}: non-skipped dropped/unhanded key {k} leaked into delivered"
					);
				}
				assert_eq!(record.told(k), reported.contains_key(&k), "seed {seed}: told({k})");
				assert_eq!(
					record.reported.get(&k).copied(),
					reported.get(&k).copied(),
					"seed {seed}: report variant at {k}"
				);
			}

			// Accounted::first_gap matches the reference map.
			let q_start = rng.below(MAX_KEY);
			let q_end = (q_start + rng.below(MAX_KEY - q_start + 1)).min(MAX_KEY);
			let expected_gap = (q_start..q_end).find(|k| !reported.contains_key(k));
			assert_eq!(
				record.first_gap(&(q_start..q_end)),
				expected_gap,
				"seed {seed}: first_gap({q_start}..{q_end})"
			);
		}
	}
}

/// Alternating served groups and real drops above key 0 coalesce into one `Report::Final` run
/// in `reported` while leaving one run per served group in `delivered`. Under cache debt,
/// `Record::fold` counts those fragmented `delivered` runs and compacts the stretch to 2 runs.
#[test]
fn a_debt_folds_fragmented_delivered_runs_under_one_final_report() {
	let (pool, track) = account();
	let mut record = Record::default();
	const BASE: u64 = 1_000;
	// Below `FOLD_RUNS`, so nothing folds until the debt.
	for n in 0..30u64 {
		let key = BASE + 2 * n;
		record.delivered.insert(key);
		record.tell(key..key + 1, Report::Final);
		assert_eq!(
			record.report(key + 1..key + 2, &Hole::Drop, false),
			Some(key + 1..key + 2)
		);
	}
	assert_eq!(record.reported.len(), 1, "reported coalesced into one Final run");
	assert_eq!(record.delivered.runs(), 30, "delivered fragmented by real drops");
	record.settle(
		|| track.clone(),
		&mut (),
		Standing {
			from: BASE,
			..Default::default()
		},
	);
	assert!(pool.used() >= 30 * RUN_OVERHEAD);

	owe(&track, pool.used());
	record.settle(
		|| track.clone(),
		&mut (),
		Standing {
			from: BASE,
			..Default::default()
		},
	);
	assert_eq!(record.delivered.runs(), 1, "delivered compacted to one run");
	assert_eq!(record.reported.len(), 1, "reported stays one run");
	assert_eq!(
		pool.used(),
		RUN_OVERHEAD,
		"only the reported run bills above one delivered run"
	);
	assert!(!record.told(BASE - 1), "keys below the reader's start stay untold");
}

/// Keys retired solely by the freshness budget (`Delivered::fold_below`) stay out of the
/// report floor under cache debt, so widening back over them still reports skips there.
#[test]
fn a_debt_does_not_promote_budget_retired_delivery_prefix_into_report_floor() {
	let (pool, track) = account();
	let mut record = Record::default();
	record.delivered.insert(2);
	record.delivered.insert(4);
	record.delivered.fold_below(5, None);
	assert!(record.delivered.contains(1), "delivery prefix covers key 1");
	// Bill a run so pool debt actually triggers `Record::fold`.
	record.tell(10..11, Report::Final);
	record.settle(
		|| track.clone(),
		&mut (),
		Standing {
			from: 2,
			..Default::default()
		},
	);
	owe(&track, pool.used());
	record.settle(
		|| track.clone(),
		&mut (),
		Standing {
			from: 2,
			..Default::default()
		},
	);
	assert!(!record.told(1), "budget-retired prefix must not raise the report floor");
	assert!(!record.untold(1..2).is_empty());

	// Once 0..5 is actually reported, debt folding raises the floor over it normally.
	record.tell(0..5, Report::Final);
	record.settle(|| track.clone(), &mut (), Standing::default());
	owe(&track, pool.used());
	record.settle(|| track.clone(), &mut (), Standing::default());
	assert!(record.told(1) && record.untold(0..5).is_empty());
}

/// A non-reporting reader under pool debt compacts sparse `delivered` runs across declared
/// skips without touching `reported` or raising the report floor over unreported keys, and
/// even a later debt fold after pending received drops arrive never promotes those compacted
/// skips into `Report::Final`.
#[test]
fn a_debt_compacts_non_reporting_delivered_across_declared_skips() {
	struct FnSkips<F>(F);
	impl<F: Fn(u64) -> Option<u64>> SkipLookup for FnSkips<F> {
		fn with_skips(&self, f: &mut dyn FnMut(SkipEnd<'_>)) {
			f(&self.0);
		}
	}

	let (pool, track) = account();
	let mut record = Record::default();
	const SPACING: u64 = 17;
	// Include key 0 so the `0..1` prefix stays separate from the compacted stretch above it.
	record.delivered.insert(0);
	for n in 1..=200u64 {
		record.delivered.insert(n * SPACING);
	}
	let skips = FnSkips(|key: u64| {
		let rem = key % SPACING;
		(rem != 0).then(|| key + (SPACING - rem))
	});
	record.settle_with(|| track.clone(), &mut (), Standing::default(), Some(&skips));
	assert!(record.delivered.runs() <= 2, "compacted runs above 0 into one run");
	assert!(record.reported.is_empty(), "reported stays empty");
	assert!(!record.told(1), "skip 1..17 stays unreported");
	assert!(!record.told(SPACING + 1), "compacted skips stay unreported");
	assert!(record.delivered.contains(SPACING * 100));

	// If this reader later starts reporting drops and hits pool debt again after received
	// pending skips are cleared, compacted skip keys still must not become `Report::Final`.
	record.tell(SPACING..SPACING + 1, Report::Final);
	record.pending.insert(
		SPACING + 1..2 * SPACING,
		Pending {
			hole: Hole::Skip,
			received: true,
		},
	);
	record.settle(|| track.clone(), &mut (), Standing::default());
	owe(&track, pool.used());
	record.settle(|| track.clone(), &mut (), Standing::default());
	assert!(
		!record.told(SPACING + 1),
		"compacted skips stay unreported across later debt folds until reported"
	);
}

/// Under debt, given-up `Beside` runs below a budget-retired prefix are forgotten without
/// raising the report floor, and keys reopened by `Delivered::reopen` then handed out again
/// become eligible for debt folding while remaining budget-retired keys stay protected.
#[test]
fn debt_forgets_beside_under_budget_and_folds_reopened_keys() {
	struct GivenUp(RangeSet<u64>);
	impl Beside for GivenUp {
		fn runs(&self) -> u64 {
			self.0.len() as u64
		}
		fn given_up_end(&self, key: u64) -> Option<u64> {
			self.0.get(&key).map(|run| run.end)
		}
		fn next_held(&self, key: u64) -> Option<u64> {
			self.0
				.overlapping(&(key..u64::MAX))
				.next()
				.map(|run| run.start.max(key))
		}
		fn forget(&mut self, folded: Range<u64>) {
			self.0.remove(folded);
		}
	}

	let (pool, track) = account();
	let mut record = Record::default();
	record.delivered.insert(10);
	record.delivered.fold_below(10, None);
	let mut beside = GivenUp(RangeSet::new());
	beside.0.insert(3..4);
	beside.0.insert(6..7);
	record.settle(|| track.clone(), &mut beside, Standing::default());
	owe(&track, pool.used());
	record.settle(|| track.clone(), &mut beside, Standing::default());
	assert!(beside.0.is_empty(), "given-up runs under budget prefix are forgotten");
	assert!(!record.told(3), "report floor stays below unreported budget keys");

	// Reopen 0..3, re-hand-out 0..3, and bill a run above: debt folds 0..3 into `floor`
	// while keeping budget-retired 3..10 out of the report floor.
	record.delivered.reopen(&Cover::new(std::iter::once(0..=2)));
	for k in 0..3 {
		assert!(!record.delivered.contains(k));
		record.delivered.insert(k);
	}
	record.tell(20..21, Report::Final);
	record.settle(|| track.clone(), &mut beside, Standing::default());
	owe(&track, pool.used());
	record.settle(|| track.clone(), &mut beside, Standing::default());
	assert!(record.told(0) && record.told(2), "reopened and re-handed-out keys fold");
	assert!(
		!record.told(3),
		"remaining budget-retired keys stay out of report floor"
	);
}

/// A reader that started at a sparse live edge and handed nothing out, whose reports
/// coalesced into one final run, pays a debt with what it holds inside that run: the
/// verdicts `beside` kept, or the cached groups it skipped as stale, one per group.
#[test]
fn debt_folds_what_a_coalesced_report_holds_inside() {
	struct GivenUp(RangeSet<u64>);
	impl Beside for GivenUp {
		fn runs(&self) -> u64 {
			self.0.len() as u64
		}
		fn given_up_end(&self, key: u64) -> Option<u64> {
			self.0.get(&key).map(|run| run.end)
		}
		fn next_held(&self, key: u64) -> Option<u64> {
			self.0
				.overlapping(&(key..u64::MAX))
				.next()
				.map(|run| run.start.max(key))
		}
		fn forget(&mut self, folded: Range<u64>) {
			self.0.remove(folded);
		}
	}
	const BASE: u64 = 1_000_003;
	const GROUPS: u64 = 100;
	const SPACING: u64 = 17;
	for skipped in [false, true] {
		let (pool, track) = account();
		let mut record = Record::default();
		let mut beside = GivenUp(RangeSet::new());
		record.tell(BASE..BASE + GROUPS * SPACING, Report::Final);
		for n in 0..GROUPS {
			let key = BASE + n * SPACING;
			match skipped {
				true => record.skipped.insert(key, Duration::from_secs(1)),
				false => beside.0.insert(key..key + 1),
			}
		}
		let reader = || Standing {
			from: BASE,
			..Standing::default()
		};
		record.settle(|| track.clone(), &mut beside, reader());
		owe(&track, pool.used());
		record.settle(|| track.clone(), &mut beside, reader());
		assert!(
			beside.0.is_empty(),
			"skipped={skipped}: beside kept {} runs",
			beside.0.len()
		);
		assert_eq!(record.skipped.runs(), 0, "skipped={skipped}");
		assert!(record.runs() <= 2, "skipped={skipped}: {} runs", record.runs());
	}
}

/// Under pool debt, a withdrawable stale report stops `final_end` (never advancing `floor`
/// or turning into `Report::Final`) and protects its stale verdict in `Beside`.
#[test]
fn debt_fold_preserves_withdrawable_reports_and_beside_verdicts() {
	struct GivenUp(RangeSet<u64>);
	impl Beside for GivenUp {
		fn runs(&self) -> u64 {
			self.0.len() as u64
		}
		fn given_up_end(&self, key: u64) -> Option<u64> {
			self.0.get(&key).map(|run| run.end)
		}
		fn next_held(&self, key: u64) -> Option<u64> {
			self.0
				.overlapping(&(key..u64::MAX))
				.next()
				.map(|run| run.start.max(key))
		}
		fn forget(&mut self, folded: Range<u64>) {
			self.0.remove(folded);
		}
	}

	let (pool, track) = account();
	let mut record = Record::default();
	record.delivered.insert(100);
	record.delivered.fold_below(100, None);
	record.tell(0..20, Report::Final);
	record.tell(20..30, Report::Stale(Duration::from_secs(1)));
	record.tell(30..100, Report::Final);
	let mut beside = GivenUp(RangeSet::new());
	beside.0.insert(5..10);
	beside.0.insert(20..30);
	beside.0.insert(40..50);
	record.settle(|| track.clone(), &mut beside, Standing::default());
	owe(&track, pool.used());
	record.settle(|| track.clone(), &mut beside, Standing::default());

	assert_eq!(
		record.floor, 20,
		"floor must stop before Report::Stale(Duration::from_secs(1))"
	);
	assert_eq!(
		record.reported.get(&25),
		Some(&Report::Stale(Duration::from_secs(1))),
		"withdrawable report must stay Report::Stale(Duration::from_secs(1)) after debt fold"
	);
	assert!(
		beside.0.contains(&25),
		"beside stale verdict under Report::Stale(Duration::from_secs(1)) must survive debt fold"
	);
	assert!(!beside.0.contains(&5) && !beside.0.contains(&45));
}

/// Skip compaction preserves `unjudged` keys in surrounding runs so a subsequent range edit
/// still reopens groups that were provisionally closed outside the reader's ranges.
#[test]
fn skip_compaction_preserves_unjudged_keys_for_reopen() {
	struct FnSkips<F: Fn(u64) -> Option<u64>>(F);
	impl<F: Fn(u64) -> Option<u64>> SkipLookup for FnSkips<F> {
		fn with_skips(&self, f: &mut dyn FnMut(SkipEnd<'_>)) {
			f(&self.0);
		}
	}

	let (pool, track) = account();
	let mut record = Record::default();
	// Provisionally close 0..20 outside ranges (only 0..=4 was judged), then reopen 5..10 so
	// 10..20 remains an unjudged provisional run above the floor.
	record
		.delivered
		.fold_below(20, Some(&Cover::new(std::iter::once(0..=4))));
	record.delivered.reopen(&Cover::new(std::iter::once(5..=9)));
	assert!(record.delivered.is_unjudged(12));
	// Hand out group 30 and declare 20..30 skipped.
	record.delivered.insert(30);
	let skips = FnSkips(|key: u64| (20..30).contains(&key).then_some(30));
	record.settle_with(|| track.clone(), &mut (), Standing::default(), Some(&skips));
	owe(&track, pool.used());
	record.settle_with(|| track.clone(), &mut (), Standing::default(), Some(&skips));

	assert!(
		record.delivered.is_unjudged(12),
		"unjudged key in adjacent run must survive skip compaction"
	);
	assert!(
		!record.delivered.is_unjudged(25),
		"bridged skip gap must not become unjudged"
	);
	// A later range edit covering 12 must reopen it so it can still be delivered.
	record.delivered.reopen(&Cover::new(std::iter::once(12..=12)));
	assert!(!record.delivered.contains(12), "reopened key must be owed again");
	assert!(record.delivered.contains(25), "declared skip stays compacted");
}

/// Under sustained pool debt on a sparse track with no declared skips, fruitless skip scans
/// back off exponentially via `compact_at` instead of scanning quadratically on every read.
#[test]
fn fruitless_skip_scans_back_off_under_sustained_debt() {
	use std::cell::Cell;

	struct CountingNoSkips(Cell<usize>);
	impl SkipLookup for CountingNoSkips {
		fn with_skips(&self, f: &mut dyn FnMut(SkipEnd<'_>)) {
			self.0.set(self.0.get() + 1);
			f(&|_| None);
		}
	}

	let (pool, track) = account();
	let mut record = Record::default();
	let lookup = CountingNoSkips(Cell::new(0));
	for n in 1..=500u64 {
		record.delivered.insert(n * 17);
		owe(&track, pool.used().max(RUN_OVERHEAD));
		record.settle_with(|| track.clone(), &mut (), Standing::default(), Some(&lookup));
	}
	assert!(
		lookup.0.get() <= 10,
		"expected logarithmic backoff under sustained debt, got {} scans over 500 reads",
		lookup.0.get()
	);
}

/// Moving ranges past a wide `Report::Stale(Duration::from_secs(1))` stale gap must jump straight to the
/// report's end during retirement rather than stepping one key at a time across the gap.
#[test]
fn retire_skips_wide_withdrawable_report_in_one_step() {
	let (_pool, track) = account();
	let mut record = Record::default();
	let wide_end = 1_000_000_000u64;
	record.tell(10..wide_end, Report::Stale(Duration::from_secs(1)));
	record.delivered.insert(wide_end + 10);
	record.delivered.insert(wide_end + 20);
	record.settle(
		|| track.clone(),
		&mut (),
		Standing {
			from: wide_end + 20,
			handed: None,
			held: None,
			ranges: Some(std::borrow::Cow::Owned(Cover::new(std::iter::once(
				wide_end + 20..=wide_end + 20,
			)))),
			reports: false,
		},
	);
	assert_eq!(
		record.reported.get(&10),
		Some(&Report::Stale(Duration::from_secs(1))),
		"wide withdrawable report must stay intact after range retirement"
	);
}

/// Debt folding with many arrival-order delivery runs followed by many buffered withdrawable
/// stale reports visits each withdrawable run once in key order rather than rescanning them
/// quadratically.
#[test]
fn debt_fold_visits_many_withdrawable_reports_linearly() {
	let (pool, track) = account();
	let mut record = Record::default();
	for i in 1..=1_000u64 {
		record.delivered.insert(i * 2);
	}
	for i in 0..1_000u64 {
		let start = 10_000 + i * 2;
		record.tell(start..start + 1, Report::Stale(Duration::from_secs(1)));
	}
	record.settle(|| track.clone(), &mut (), Standing::default());
	owe(&track, pool.used());
	record.settle(|| track.clone(), &mut (), Standing::default());
	assert_eq!(
		record.reported.get(&10_000),
		Some(&Report::Stale(Duration::from_secs(1)))
	);
	assert_eq!(
		record.reported.get(&(10_000 + 999 * 2)),
		Some(&Report::Stale(Duration::from_secs(1)))
	);
}

/// When a serving cache only retains the last few declared skips, checking newly formed tail
/// gaps on hand-out compacts each bridge before its skip proof expires.
#[test]
fn fresh_tail_skip_proofs_compact_before_expiring() {
	use std::cell::RefCell;

	struct RecentSkips(RefCell<std::collections::VecDeque<Range<u64>>>);
	impl SkipLookup for RecentSkips {
		fn with_skips(&self, f: &mut dyn FnMut(SkipEnd<'_>)) {
			let skips = self.0.borrow();
			f(&|key| skips.iter().find(|r| r.contains(&key)).map(|r| r.end));
		}
	}

	const BASE: u64 = 1_000;
	const SPACING: u64 = 17;
	let (_pool, track) = account();
	let mut record = Record::default();
	let skips = RecentSkips(RefCell::new(std::collections::VecDeque::new()));
	let mut most_runs = 0;
	for n in 0..200u64 {
		let key = BASE + n * SPACING;
		record.delivered.insert(key);
		record.settle_with(
			|| track.clone(),
			&mut (),
			Standing {
				from: BASE,
				handed: Some(key),
				held: None,
				ranges: None,
				reports: false,
			},
			Some(&skips),
		);
		most_runs = most_runs.max(record.delivered.runs());
		let mut q = skips.0.borrow_mut();
		q.push_back(key + 1..key + SPACING);
		// Retain only the 2 most recent skip proofs (far smaller than the 16-run watermark).
		while q.len() > 2 {
			q.pop_front();
		}
	}
	assert!(
		most_runs <= 2,
		"expected tail-gap compaction to keep delivered bounded despite 2-skip retention, peaked at {most_runs}"
	);
	assert!(record.reported.is_empty());
	assert!(!record.told(BASE + 1));
}

/// A received copy learns a group's skip from its GROUP_END, which can land after the next
/// group is handed out, so the hand-out's tail check never sees it. The full scan's
/// watermark still compacts each such gap while its proof is held, which the drop set keeps
/// for the pool's expiry window, far more than the 16 groups kept here.
#[test]
fn late_skip_proofs_compact_on_the_full_scan() {
	use std::cell::RefCell;

	struct RecentSkips(RefCell<std::collections::VecDeque<Range<u64>>>);
	impl SkipLookup for RecentSkips {
		fn with_skips(&self, f: &mut dyn FnMut(SkipEnd<'_>)) {
			let skips = self.0.borrow();
			f(&|key| skips.iter().find(|r| r.contains(&key)).map(|r| r.end));
		}
	}

	const BASE: u64 = 1_000;
	const SPACING: u64 = 17;
	let (_pool, track) = account();
	let mut record = Record::default();
	let skips = RecentSkips(RefCell::new(std::collections::VecDeque::new()));
	let mut most_runs = 0;
	for n in 0..1_000u64 {
		let key = BASE + n * SPACING;
		record.delivered.insert(key);
		record.settle_with(
			|| track.clone(),
			&mut (),
			Standing {
				from: BASE,
				handed: Some(key),
				held: None,
				ranges: None,
				reports: false,
			},
			Some(&skips),
		);
		most_runs = most_runs.max(record.delivered.runs());
		// The gap below this group is proved only now, after it was handed out.
		if n > 0 {
			let mut q = skips.0.borrow_mut();
			q.push_back(key - SPACING + 1..key);
			while q.len() > 16 {
				q.pop_front();
			}
		}
	}
	assert!(most_runs <= 16, "late proofs left {most_runs} delivered runs");
	assert!(record.reported.is_empty());
}

/// When a `Report::Stale(Duration::from_secs(1))` run sits directly at `self.floor` over a delivered prefix,
/// debt folding must still jump past it and fold fragmented final stretches above it.
#[test]
fn debt_fold_continues_past_withdrawable_report_at_floor() {
	let (pool, track) = account();
	let mut record = Record::default();
	record.delivered.insert_run(0..100);
	record.tell(0..10, Report::Final);
	record.tell(10..20, Report::Stale(Duration::from_secs(1)));
	// Fragmented final reports above the withdrawable report sitting at floor 10.
	record.tell(30..40, Report::Final);
	record.tell(50..60, Report::Final);
	record.settle(|| track.clone(), &mut (), Standing::default());
	owe(&track, pool.used());
	record.settle(|| track.clone(), &mut (), Standing::default());

	assert_eq!(
		record.floor, 10,
		"floor must stop at Report::Stale(Duration::from_secs(1))"
	);
	assert_eq!(
		record.reported.get(&15),
		Some(&Report::Stale(Duration::from_secs(1))),
		"withdrawable report at floor stays withdrawable"
	);
	assert_eq!(
		record.reported.get_key_value(&20),
		Some((&(20..100), &Report::Final)),
		"20..100 above floor-level withdrawable report must fold into one final stretch"
	);
}

/// A wide local `pending` drop lying inside the delivered prefix must be skipped in one step
/// during debt folding (stopping only at any report inside it), leaving the pending keys
/// unfinalized while still folding final stretches past it.
#[test]
fn debt_fold_skips_wide_pending_gap_in_delivered_prefix() {
	let (pool, track) = account();
	let mut record = Record::default();
	let wide_end = 1_000_000_000u64;
	record.delivered.insert_run(0..wide_end + 100);
	record.tell(0..10, Report::Final);
	record.pending.insert(10..wide_end, Pending::own(Hole::Drop));
	record.tell(wide_end + 10..wide_end + 20, Report::Final);
	record.tell(wide_end + 30..wide_end + 40, Report::Final);
	record.settle(|| track.clone(), &mut (), Standing::default());
	owe(&track, pool.used());
	record.settle(|| track.clone(), &mut (), Standing::default());

	assert_eq!(record.floor, 10, "floor must stop before pending drop");
	assert!(
		!record.told(10) && !record.told(wide_end - 1),
		"pending keys stay unfinalized"
	);
	assert!(record.pending.contains_key(&10), "local pending drop stays queued");
	assert_eq!(
		record.reported.get_key_value(&wide_end),
		Some((&(wide_end..wide_end + 100), &Report::Final)),
		"final stretch above wide pending gap must fold under debt"
	);
}

/// A track on a pool that never presses its readers, as `Pool::unbounded()` is by default.
fn unbounded() -> (cache::Pool, Arc<cache::Track>) {
	let pool = cache::Pool::unbounded();
	let track = cache::Track::new(pool.clone(), Default::default(), Default::default(), kio::Weak::new());
	(pool, track)
}

/// Misses beside a record, as a reader's fills keep them: given up for good, judged stale, or
/// still asked.
#[derive(Default)]
struct Verdicts {
	given_up: RangeSet<u64>,
	stale: RangeSet<u64>,
	asked: RangeSet<u64>,
}

impl Beside for Verdicts {
	fn runs(&self) -> u64 {
		(self.given_up.len() + self.stale.len() + self.asked.len()) as u64
	}
	fn given_up_end(&self, key: u64) -> Option<u64> {
		self.given_up.get(&key).map(|run| run.end)
	}
	fn next_held(&self, key: u64) -> Option<u64> {
		[&self.given_up, &self.asked]
			.into_iter()
			.filter_map(|set| set.overlapping(&(key..u64::MAX)).next().map(|run| run.start.max(key)))
			.min()
	}
	fn next_open(&self, key: u64) -> Option<u64> {
		[&self.stale, &self.asked]
			.into_iter()
			.filter_map(|set| set.overlapping(&(key..u64::MAX)).next().map(|run| run.start.max(key)))
			.min()
	}
	fn open_end(&self, key: u64) -> Option<u64> {
		[&self.stale, &self.asked]
			.into_iter()
			.filter_map(|set| set.get(&key).map(|run| run.end))
			.max()
	}
	fn forget(&mut self, folded: Range<u64>) {
		self.given_up.remove(folded.clone());
		assert!(
			!self.stale.overlaps(&folded) && !self.asked.overlaps(&folded),
			"forgot open {folded:?}"
		);
	}
}

/// A reporting reader joined at a live edge on an unpressed pool, serving every other group
/// and reporting the rest dropped, each a miss given up for good, keeps its record bounded: past `FOLD_RUNS` it folds what can
/// never change without a debt. Every key it settled stays told, and none below its start is.
#[test]
fn an_unpressed_reporting_reader_stays_bounded() {
	let (pool, track) = unbounded();
	let mut record = Record::default();
	const BASE: u64 = 1_000;
	let mut misses = Verdicts::default();
	let mut most = 0;
	for n in 0..10_000u64 {
		let key = BASE + 2 * n;
		record.delivered.insert(key);
		record.tell(key..key + 1, Report::Final);
		record.report(key + 1..key + 2, &Hole::Drop, false);
		misses.given_up.insert(key + 1..key + 2);
		let reader = Standing {
			from: BASE,
			handed: Some(key + 2),
			..Default::default()
		};
		record.settle(|| track.clone(), &mut misses, reader);
		assert!(!record.owes(), "an unbounded pool never presses");
		most = most.max(record.runs() + misses.runs());
	}
	assert!(most <= 2 * FOLD_RUNS, "{most} runs at most");
	assert_eq!(pool.used(), (record.runs() + misses.runs()) * RUN_OVERHEAD);
	assert_eq!(
		record.untold(BASE..BASE + 20_000),
		RangeSet::new(),
		"every key settled stays told"
	);
	assert!(
		(BASE..BASE + 20_000)
			.step_by(2)
			.all(|key| record.delivered.contains(key)),
		"every served key stays handed out"
	);
	assert!(!record.told(BASE - 1), "nothing below the start is told");
}

/// Without a debt, the fold stops at each key a wider budget or range could still offer again:
/// a stale skip (reported final or not), a stale write-off, and what `beside` gave up stay as
/// they were, while the final stretches between them fold.
#[test]
fn an_unpressed_fold_keeps_stale_skips_reofferable() {
	struct GivenUp(Range<u64>);
	impl Beside for GivenUp {
		fn runs(&self) -> u64 {
			1
		}
		fn given_up_end(&self, key: u64) -> Option<u64> {
			self.0.contains(&key).then_some(self.0.end)
		}
		fn next_held(&self, key: u64) -> Option<u64> {
			(self.0.end > key).then(|| self.0.start.max(key))
		}
		fn forget(&mut self, folded: Range<u64>) {
			assert!(
				folded.end <= self.0.start || self.0.end <= folded.start,
				"forgot {folded:?}"
			);
		}
	}
	let (_pool, track) = roomy();
	let mut record = Record::default();
	// Alternating served and dropped groups, one final report over them all.
	for key in (0..400).step_by(2) {
		record.delivered.insert(key);
		record.tell(key..key + 2, Report::Final);
	}
	// A stale skip reported on the wire, one not yet, a write-off, and a miss given up.
	record.delivered.remove(100..101);
	record.skipped.insert(100, Duration::from_secs(1));
	record.delivered.remove(200..201);
	record.reported.remove(200..201);
	record.skipped.insert(200, Duration::from_secs(1));
	record.delivered.remove(250..251);
	record.written_off.insert(250..251);
	let mut beside = GivenUp(301..302);
	record.settle(|| track.clone(), &mut beside, Standing::default());

	assert!(!record.owes());
	assert!(record.runs() < 64, "folded to {} runs", record.runs());
	assert_eq!(record.floor, 100, "the floor stops at the first stale skip");
	for key in [100, 200] {
		assert!(
			record.skipped.widens(key, Duration::from_secs(2), None, 0),
			"{key} offered again"
		);
		assert!(!record.folded(key));
	}
	assert!(record.written_off.contains(&250));
	assert!(!record.told(200), "an unreported skip stays untold");
	assert!(record.told(100), "a reported one stays reported");
	for key in [101..200, 201..250, 251..301, 302..400] {
		assert!(record.delivered.covers(key.clone()), "{key:?} folded as handed out");
	}
	let widened = record.skipped.widened(
		&super::super::subscription::Budget::Uniform(Duration::from_secs(2)),
		None,
		0,
	);
	assert_eq!(widened, vec![100..=100, 200..=200]);
}

/// Without a debt, the runs copied from the track's drop set stay queued to be reported, and
/// no rescan is asked: only a debt forgets them.
#[test]
fn an_unpressed_fold_keeps_received_pending_runs() {
	let (_pool, track) = roomy();
	let mut record = Record::default();
	for key in (0..400).step_by(2) {
		record.delivered.insert(key);
		record.tell(key..key + 2, Report::Final);
	}
	let received = Pending {
		hole: Hole::Drop,
		received: true,
	};
	record.pending.insert(500..510, received.clone());
	record.reported.remove(200..202);
	record.delivered.remove(200..202);
	record.pending.insert(200..202, received.clone());
	record.settle(|| track.clone(), &mut (), Standing::default());

	assert!(record.runs() < 64, "folded to {} runs", record.runs());
	assert!(!record.rescan, "no rescan without a debt");
	assert_eq!(record.floor, 200, "the floor stops at the pending run");
	assert_eq!(record.pending.get(&200), Some(&received));
	assert_eq!(record.pending.get(&505), Some(&received));
	assert!(record.delivered.covers(202..400), "folded above it");
	assert_eq!(record.next_pending(false), Some((200..202, Hole::Drop)));
}

/// A record that cannot fold, as one holding a stale skip between every report, pays O(1)
/// amortized: the threshold doubles past what the last fold left.
#[test]
fn an_unfoldable_record_backs_off() {
	let (_pool, track) = roomy();
	let mut record = Record::default();
	for key in (0..1_000).step_by(2) {
		record.tell(key..key + 1, Report::Final);
		record.skipped.insert(key + 1, Duration::from_secs(1));
		record.settle(|| track.clone(), &mut (), Standing::default());
	}
	assert!(
		record.fold_at >= record.runs(),
		"{} for {} runs",
		record.fold_at,
		record.runs()
	);
	assert!(record.fold_at <= 4 * record.runs());
}

/// Without a debt, a miss still asked or judged stale stops the fold, which steps over its whole
/// run at once: settling scales with the runs held, never with how many keys a run spans.
#[test]
fn an_unpressed_fold_steps_over_open_misses_whole() {
	let (_pool, track) = roomy();
	let mut record = Record::default();
	const WIDE: u64 = 1 << 50;
	record.tell(0..WIDE + 400, Report::Final);
	for key in (0..100).chain((WIDE..WIDE + 400).step_by(2)) {
		record.delivered.insert(key);
	}
	let mut misses = Verdicts::default();
	misses.asked.insert(150..WIDE / 2);
	misses.stale.insert(WIDE / 2..WIDE);
	record.settle(|| track.clone(), &mut misses, Standing::default());

	assert!(record.runs() < 64, "folded to {} runs", record.runs());
	assert_eq!(record.floor, 150, "the floor stops at the asked miss");
	assert!(record.delivered.covers(WIDE..WIDE + 400), "folded above them");
	assert!(!record.delivered.contains(WIDE - 1), "the stale miss is kept");
}

/// Rejudging evaluates piecewise multi-range budgets, splits partially widened stale runs, keeps
/// final reports settled, and leaves reported stale runs untouched when not withdrawable.
#[test]
fn rejudge_splits_multi_range_budgets_and_respects_withdrawable() {
	use crate::model::subscription::{Range, Start, Unheld, Window};
	use std::collections::BTreeMap;

	let narrow = Duration::from_secs(1);
	let wide = Duration::from_secs(10);
	let ranges: BTreeMap<u64, Range> = [
		(
			0,
			Range {
				start: Start::Live {
					min: None,
					max: Some(narrow),
				},
				end: Some(5),
				..Default::default()
			},
		),
		(
			1,
			Range {
				start: Start::Live {
					min: None,
					max: Some(wide),
				},
				end: Some(10),
				..Default::default()
			},
		),
	]
	.into();
	let placed = |key| match key {
		0 => Some(0),
		_ => Some(5),
	};
	let budget = Window::keyed_placed(ranges, placed, false, Some(9), &Unheld).budget();

	let mut record = Record::default();
	record.tell(0..1, Report::Final);
	record.tell(1..10, Report::Stale(narrow));
	// Overlapping final (0..1) and stale (1..10) plus untold (10..20).
	record.pending.insert(0..20, Pending::own(Hole::stale(narrow)));

	// Wire / non-withdrawable rejudge only reopens untold pending stale stretches, never reported ones.
	let non_withdrawable = record.rejudge(&budget, false);
	assert_eq!(non_withdrawable.iter().cloned().collect::<Vec<_>>(), vec![10..20]);
	assert_eq!(record.reported.get(&7), Some(&Report::Stale(narrow)));
	assert!(record.pending.get(&3).is_some());
	assert!(record.pending.get(&7).is_none());
	assert!(record.pending.get(&15).is_none());

	// Withdrawable rejudge splits the reported stale run, keeping 1..5 stale and 0..1 final,
	// and never reopens a final report even when a widened pending stale run overlaps it.
	record.pending.insert(0..8, Pending::own(Hole::stale(narrow)));
	let withdrawable = record.rejudge(&budget, true);
	assert_eq!(withdrawable.iter().cloned().collect::<Vec<_>>(), vec![5..10]);
	assert_eq!(record.reported.get(&0), Some(&Report::Final));
	assert_eq!(record.reported.get(&3), Some(&Report::Stale(narrow)));
	assert_eq!(record.reported.get(&7), None);
}

/// Taking a run back reopens what a debt folded for good there, and nothing around it.
#[test]
fn taking_back_reaches_below_the_folded_floor() {
	let (pool, track) = account();
	let mut record = Record::default();
	record.delivered.insert(0);
	record.tell(0..10, Report::Final);
	record.settle(|| track.clone(), &mut (), Standing::default());
	owe(&track, pool.used());
	record.settle(|| track.clone(), &mut (), Standing::default());
	assert!(record.folded(9), "the debt folds the whole prefix");

	record.take_back(2..5);
	assert_eq!(record.untold(0..10), RangeSet::from_iter(std::iter::once(2..5)));
	assert!((2..5).all(|key| !record.delivered.contains(key)));
	assert!([0, 1, 5, 9].into_iter().all(|key| record.delivered.contains(key)));
	assert_eq!(record.report(0..10, &Hole::Skip, false), Some(2..5));
}

/// A debt no fold can pay, on a record whose stretches never merge, costs each settle a bounded
/// walk however long the record grows; once the record can pay it, a fold follows.
#[test]
fn an_unpayable_debt_walks_a_bounded_record_per_settle() {
	use std::cell::Cell;

	/// Holds nothing, and counts the keys a walk looks up in it.
	#[derive(Default)]
	struct Walked(Cell<u64>);
	impl Beside for Walked {
		fn runs(&self) -> u64 {
			0
		}
		fn given_up_end(&self, _key: u64) -> Option<u64> {
			self.0.set(self.0.get() + 1);
			None
		}
		fn next_held(&self, _key: u64) -> Option<u64> {
			None
		}
		fn forget(&mut self, _folded: Range<u64>) {}
	}

	const GROUPS: u64 = 4_000;
	let (pool, track) = account();
	let mut record = Record::default();
	let mut walked = Walked::default();
	let mut settle = |record: &mut Record| {
		owe(&track, pool.used().max(RUN_OVERHEAD));
		record.settle(|| track.clone(), &mut walked, Standing::default());
		walked.0.get()
	};
	let mut total = 0;
	for n in 1..=GROUPS {
		record.delivered.insert(2 * n);
		total = settle(&mut record);
	}
	assert!(
		total <= GROUPS * 4 * FOLD_RUNS,
		"{total} lookups over {GROUPS} settles of {} runs",
		record.runs()
	);

	record.tell(0..2 * GROUPS + 1, Report::Final);
	for _ in 0..=GROUPS / FOLD_RUNS {
		settle(&mut record);
	}
	assert_eq!(record.runs(), 0, "all of it folded once it could");
}

/// The gaps of a record are the keys between those it settled that nothing in it names,
/// whichever way the rest were settled.
#[test]
fn gaps_are_what_no_run_names() {
	let mut record = Record::default();
	assert_eq!(record.gaps(), []);
	record.delivered.insert(100);
	assert_eq!(record.gaps(), [], "nothing lies between one run");
	record.tell(110..112, Report::Final);
	record.pending.insert(101..103, Pending::own(Hole::Drop));
	record.skipped.insert(105, Duration::from_secs(1));
	record.written_off.insert(107..108);
	assert_eq!(
		record.gaps(),
		[(103..105, Gap::Open), (106..107, Gap::Open), (108..110, Gap::Open)]
	);
}

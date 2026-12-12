use super::*;

#[test]
fn changes_keep_only_current_runs_across_coalescing_and_expiry() {
	let now = Instant::ZERO;
	let mut ledger = Ledger::new(GRACE);
	ledger.account(0..1, now);
	ledger.account(4..5, now);
	ledger.account(8..9, now);
	let revision = ledger.changes().revision();
	ledger.account(2..3, now);
	assert_eq!(ledger.changes().since(revision).collect::<Vec<_>>(), vec![2..3]);
	let revision = ledger.changes().revision();
	ledger.account(1..4, now);
	assert_eq!(ledger.changes().since(revision).collect::<Vec<_>>(), vec![0..5]);
	ledger.expire(now.saturating_add(GRACE));
	assert_eq!(ledger.changes().since(0).collect::<Vec<_>>(), vec![0..9]);
	assert_eq!(ledger.changes.changed.len(), ledger.runs.len());
	let revision = ledger.changes().revision();
	ledger.account(2..7, now.saturating_add(GRACE));
	assert_eq!(ledger.changes().revision(), revision, "already accounted is unchanged");
}

/// Account `groups` and fold what aged out, as each arrival does.
fn arrive(ledger: &mut Ledger, groups: Range<u64>, now: Instant) {
	ledger.account(groups, now);
	ledger.expire(now);
}

fn groups(ledger: &Ledger) -> Vec<Range<u64>> {
	assert_eq!(
		ledger.ages,
		ledger.runs.iter().map(|(&start, run)| (run.since, start)).collect()
	);
	ledger.runs.iter().map(|(&start, run)| start..run.end).collect()
}

#[test]
fn runs_merge_across_gaps() {
	let now = Instant::now();
	let mut ledger = Ledger::default();
	arrive(&mut ledger, 0..1, now);
	arrive(&mut ledger, 2..3, now);
	assert!(!ledger.covers(0..3), "group 1 is missing");
	assert_eq!(groups(&ledger), vec![0..1, 2..3]);

	arrive(&mut ledger, 1..2, now);
	assert!(ledger.covers(0..3) && ledger.runs.len() == 1, "adjacent runs merge");

	arrive(&mut ledger, 5..7, now);
	arrive(&mut ledger, 9..10, now);
	arrive(&mut ledger, 4..9, now);
	assert_eq!(groups(&ledger), vec![0..3, 4..10], "one insert swallows several runs");
	assert!(ledger.covers(4..10));
	assert!(!ledger.covers(2..5));
	assert!(ledger.covers(7..7), "an empty range is always covered");
}

/// The gaps within a span, each with the age of the run that opened it, and the one past
/// every run with none.
#[test]
fn gaps_within_a_span() {
	let now = Instant::now();
	let later = now.saturating_add(GRACE);
	let mut ledger = Ledger::default();
	assert_eq!(ledger.gaps(2..5).collect::<Vec<_>>(), vec![(2..5, None)]);
	arrive(&mut ledger, 2..3, now);
	arrive(&mut ledger, 5..6, later);
	assert_eq!(
		ledger.gaps(0..8).collect::<Vec<_>>(),
		vec![(0..2, Some(now)), (3..5, Some(later)), (6..8, None)]
	);
	assert_eq!(ledger.gaps(4..6).collect::<Vec<_>>(), vec![(4..5, Some(later))]);
	assert_eq!(ledger.gaps(5..6).count(), 0, "covered");
}

/// A gap older than the grace folds away, so a lossy track keeps only the gaps it can
/// still wait for.
#[test]
fn a_gap_past_the_grace_folds_away() {
	let start = Instant::now();
	let mut ledger = Ledger::new(GRACE);
	arrive(&mut ledger, 0..1, start);
	arrive(&mut ledger, 2..3, start);
	arrive(&mut ledger, 4..5, start.saturating_add(GRACE / 2));
	assert_eq!(groups(&ledger), vec![0..1, 2..3, 4..5]);

	// Splitting the younger gap keeps it as late as it was.
	arrive(&mut ledger, 6..7, start.saturating_add(GRACE / 2));
	arrive(&mut ledger, 8..9, start.saturating_add(GRACE));
	assert_eq!(
		groups(&ledger),
		vec![0..3, 4..5, 6..7, 8..9],
		"only the oldest gap expired"
	);

	ledger.expire(start.saturating_add(GRACE * 2));
	assert_eq!(groups(&ledger), vec![0..9]);
	assert!(ledger.covers(0..9));
}

/// A reclaim folds the oldest gap first however young, never the leading one, which
/// has no run below to fold into.
#[test]
fn fold_oldest_gives_up_the_oldest_gap_first() {
	let start = Instant::ZERO;
	let mut ledger = Ledger::new(Duration::MAX);
	ledger.account(2..3, start);
	ledger.account(4..5, start.saturating_add(GRACE));
	ledger.account(6..7, start.saturating_add(GRACE * 2));
	// Demand restarts the gap below 4, so the one above it is now the older.
	ledger.demand(3..4, start.saturating_add(GRACE * 3));
	assert_eq!(groups(&ledger), vec![2..3, 4..5, 6..7]);
	assert_eq!(ledger.len(), 3);
	assert_eq!(ledger.fold_oldest(), Some(5..6));
	assert_eq!(ledger.fold_oldest(), Some(3..4));
	assert_eq!(groups(&ledger), vec![2..7]);
	assert_eq!(ledger.fold_oldest(), None, "the leading gap stays");
	assert_eq!(ledger.changes().since(0).collect::<Vec<_>>(), vec![2..7]);
}

/// A missing group is given up on a grace after a later one opened its gap, and not
/// before anything later has arrived.
#[test]
fn a_missing_group_folds_a_grace_after_its_gap_opened() {
	let start = Instant::now();
	let mut ledger = Ledger::new(GRACE);
	arrive(&mut ledger, 0..1, start);
	assert_eq!(ledger.folds_at(0, GRACE), None, "accounted for");
	assert_eq!(ledger.folds_at(1, GRACE), None, "nothing later arrived");

	arrive(&mut ledger, 2..3, start.saturating_add(GRACE / 2));
	assert_eq!(
		ledger.folds_at(1, GRACE),
		Some(start.saturating_add(GRACE / 2).saturating_add(GRACE))
	);
	assert_eq!(ledger.folds_at(3, GRACE), None);
}

/// A forgotten key reopens as a gap as late as when it was forgotten, splitting its run, and
/// one that joins an older gap brings that gap's age up to it, so neither folds early; a key
/// never accounted for changes nothing, and where the feed began stays put.
#[test]
fn a_forgotten_key_is_a_fresh_gap() {
	let now = Instant::ZERO;
	let later = now.saturating_add(GRACE);
	let mut ledger = Ledger::default();
	arrive(&mut ledger, 0..5, now);
	arrive(&mut ledger, 7..8, now);
	assert!(ledger.forget(2, later));
	assert_eq!(groups(&ledger), vec![0..2, 3..5, 7..8]);
	assert_eq!(ledger.folds_at(2, GRACE), Some(later.saturating_add(GRACE)));
	assert_eq!(ledger.folds_at(5, GRACE), Some(now.saturating_add(GRACE)), "untouched");
	// The last key of a run joins the gap above it, which now ages from the forget.
	assert!(ledger.forget(4, later));
	assert_eq!(groups(&ledger), vec![0..2, 3..4, 7..8]);
	assert_eq!(ledger.folds_at(4, GRACE), Some(later.saturating_add(GRACE)));
	// A whole run joins the gaps on both sides.
	assert!(ledger.forget(3, later));
	assert_eq!(groups(&ledger), vec![0..2, 7..8]);
	assert_eq!(ledger.folds_at(3, GRACE), Some(later.saturating_add(GRACE)));
	ledger.expire(now.saturating_add(GRACE));
	assert_eq!(groups(&ledger), vec![0..2, 7..8], "nothing folds before its new age");
	assert!(ledger.forget(0, later));
	assert_eq!(ledger.first(), Some(1));
	assert_eq!(ledger.lowest(), Some(0));
	assert!(!ledger.forget(9, later));
	assert!(!ledger.forget(2, later));
	assert_eq!(groups(&ledger), vec![1..2, 7..8]);
}

/// Splitting a gap leaves both halves with its age.
#[test]
fn a_split_gap_keeps_its_age() {
	let start = Instant::now();
	let mut ledger = Ledger::new(GRACE);
	arrive(&mut ledger, 0..1, start);
	arrive(&mut ledger, 9..10, start);
	arrive(&mut ledger, 5..6, start.saturating_add(GRACE / 2));
	assert_eq!(groups(&ledger), vec![0..1, 5..6, 9..10]);

	ledger.expire(start.saturating_add(GRACE));
	assert_eq!(groups(&ledger), vec![0..10], "both halves opened at the start");
}

/// A gap the demand newly asks for is late only from then, however old the run above it.
#[test]
fn a_lowered_floor_restarts_the_gap_age() {
	let start = Instant::now();
	let mut ledger = Ledger::new(GRACE);
	arrive(&mut ledger, 3..4, start);
	arrive(&mut ledger, 9..10, start);

	let lowered = start.saturating_add(GRACE * 2);
	ledger.demand(1..3, lowered);
	arrive(&mut ledger, 1..2, lowered);
	assert_eq!(
		groups(&ledger),
		vec![1..2, 3..10],
		"only the gap the floor reached restarts"
	);
	assert!(!ledger.covers(1..4));

	ledger.expire(lowered.saturating_add(GRACE));
	assert!(ledger.covers(1..10));
}
#[test]
fn demand_can_move_an_older_gap_after_a_newer_one() {
	let start = Instant::now();
	let mut ledger = Ledger::new(GRACE);
	arrive(&mut ledger, 0..1, start);
	arrive(&mut ledger, 4..5, start);
	arrive(&mut ledger, 8..9, start.saturating_add(GRACE / 4));
	ledger.demand(1..4, start.saturating_add(GRACE / 2));

	ledger.expire(start.saturating_add(GRACE).saturating_add(GRACE / 4));
	assert_eq!(groups(&ledger), vec![0..1, 4..9]);
	assert_eq!(
		ledger.folds_at(1, GRACE),
		Some(start.saturating_add(GRACE).saturating_add(GRACE / 2))
	);
	ledger.expire(start.saturating_add(GRACE).saturating_add(GRACE / 2));
	assert_eq!(groups(&ledger), vec![0..9]);
}

#[test]
fn changing_grace_uses_current_gap_ages_without_reopening_folds() {
	let start = Instant::now();
	let mut ledger = Ledger::new(GRACE);
	arrive(&mut ledger, 0..1, start);
	arrive(&mut ledger, 2..3, start);
	ledger.set_grace(GRACE * 2);
	ledger.expire(start.saturating_add(GRACE));
	assert_eq!(groups(&ledger), vec![0..1, 2..3]);

	ledger.set_grace(GRACE / 2);
	ledger.expire(start.saturating_add(GRACE));
	assert_eq!(groups(&ledger), vec![0..3]);
	ledger.set_grace(GRACE * 2);
	arrive(&mut ledger, 4..5, start.saturating_add(GRACE));
	ledger.expire(start.saturating_add(GRACE * 2));
	assert_eq!(groups(&ledger), vec![0..3, 4..5]);
}

#[test]
fn a_former_first_run_keeps_its_age_when_a_lower_run_arrives() {
	let start = Instant::now();
	let mut ledger = Ledger::new(GRACE);
	arrive(&mut ledger, 10..11, start);
	ledger.expire(start.saturating_add(GRACE * 2));
	assert_eq!(groups(&ledger), vec![10..11]);
	arrive(&mut ledger, 0..1, start.saturating_add(GRACE * 2));
	assert_eq!(groups(&ledger), vec![0..11]);
}
#[test]
fn one_gap_expires_per_arrival_without_retaining_older_gaps() {
	let start = Instant::now();
	for retained in [0u64, 1, 4, 16] {
		let mut ledger = Ledger::new(Duration::from_millis(retained));
		for arrival in 0..retained * 4 + 8 {
			arrive(
				&mut ledger,
				arrival * 2..arrival * 2 + 1,
				start.saturating_add(Duration::from_millis(arrival)),
			);
			let runs = groups(&ledger);
			assert_eq!(runs.len() as u64, (arrival + 1).min(retained + 1));
			assert_eq!(runs[0], 0..arrival.saturating_sub(retained) * 2 + 1);
		}
	}
}

#[test]
fn ledger_caps_run_count_at_max_runs_even_with_unbounded_grace() {
	let start = Instant::now();
	let mut ledger = Ledger::new(Duration::MAX);
	let total = (MAX_RUNS + 128) as u64;
	for i in 0..total {
		ledger.account(i * 2..i * 2 + 1, start.saturating_add(Duration::from_millis(i)));
		assert!(ledger.len() <= MAX_RUNS, "ledger grew past MAX_RUNS at i={i}");
	}
	assert_eq!(ledger.len(), MAX_RUNS);
	// The newest gaps remain tracked individually while the oldest folded.
	let newest = (total - 1) * 2;
	assert!(ledger.covers(newest..newest + 1));
	assert!(!ledger.covers(newest - 1..newest));
}

/// A proven ledger never folds a gap to stay within MAX_RUNS: it forgets its lowest run,
/// claiming less than it was told, and says how far it forgot.
#[test]
fn a_proven_ledger_forgets_its_lowest_run_past_max_runs_without_folding() {
	let now = Instant::ZERO;
	let mut ledger = Ledger::proven();
	let cap = MAX_RUNS as u64;
	for i in 0..cap {
		ledger.account(i * 2..i * 2 + 1, now);
	}
	assert_eq!(ledger.len(), MAX_RUNS);
	assert_eq!(ledger.forgotten(), None);

	// One more run forgets the lowest, folding no gap.
	ledger.account(cap * 2..cap * 2 + 1, now);
	assert_eq!(ledger.len(), MAX_RUNS);
	assert_eq!(ledger.forgotten(), Some(1));
	assert!(!ledger.covers(0..1), "forgotten, not claimed");
	for i in 1..cap {
		assert!(!ledger.covers(i * 2 + 1..i * 2 + 2), "gap {} folded", i * 2 + 1);
		assert!(ledger.covers(i * 2..i * 2 + 1));
	}

	// Neither grace nor pool pressure folds a gap: shedding forgets the lowest run too.
	ledger.set_grace(Duration::ZERO);
	ledger.expire(now.saturating_add(Duration::from_secs(3600)));
	assert_eq!(ledger.fold_oldest(), None);
	assert_eq!(ledger.len(), MAX_RUNS);
	assert!(ledger.give_up_oldest());
	assert_eq!(ledger.forgotten(), Some(3));
	assert!(!ledger.covers(3..4) && !ledger.covers(2..3));
	assert!(ledger.covers(4..5));
	// Below what it forgot, a key it does not cover is asked again, never waited for.
	assert_eq!(ledger.folds_at(1, Duration::MAX), Some(Instant::ZERO));
	assert_eq!(ledger.folds_at(5, Duration::MAX), None);
	assert_eq!(ledger.lowest(), Some(0), "forgetting never raises where the feed began");
}

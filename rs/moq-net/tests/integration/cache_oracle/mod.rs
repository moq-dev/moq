//! Relay caching is transparent: random scripts read through the publisher itself, through
//! relays that never held anything, and through relays every earlier read warmed, and each
//! answer is held to what the publisher did.
//!
//! [`check::same`] compares runs no deadline cuts short, where a cache may change nothing.
//! [`check::fresh`] adds the publisher's max age, under which a warm relay may still serve what a
//! cold one would be refused, for as long as the max age says. [`check::lawful`] judges any run
//! on its own, however its steps race.
//!
//! `MOQ_CACHE_SEED` and `MOQ_CACHE_CASES` size a sweep; `just test cache-oracle` runs one. Keep a
//! case it finds and you fix in `cases/`, named for the bug.

mod check;
mod script;
mod wire;
mod world;

use kio::clock::sim::{Assertions, Replay};
use proptest::strategy::Strategy;
use proptest::test_runner::{Config, RngAlgorithm, TestCaseError, TestError, TestRng, TestRunner};
use script::{Case, Pace};

/// The seed and cases of a run no sweep sizes.
const SEED: u64 = 7;
const CASES: u32 = 24;

/// How many racing cases reach every branch of [`RECOVERY`], whatever the seed: the rarest comes
/// up about once in ten.
const SWEEP: u32 = 200;

/// The recovery branches a cache takes that must stay reachable.
const RECOVERY: [&str; 10] = [
	"a backfill asks a new route for what lies under its resume point",
	"a fetch asks upstream",
	FROM_CACHE,
	"a group is evicted under pressure",
	"a group outlives its max age with no feed",
	"a group read moves to another route partway",
	"a route is replaced while it serves",
	"a subscription is told SUBSCRIBE_DROP",
	"a subscription is told SUBSCRIBE_OLD",
	"a subscription is told SUBSCRIBE_SKIP",
];

/// The one no fixed case needs.
const FROM_CACHE: &str = "a fetch is answered from the cache";

fn env<T: std::str::FromStr>(name: &str, default: T) -> T {
	std::env::var(name).map_or(default, |value| {
		value.parse().ok().unwrap_or_else(|| panic!("{name}={value}"))
	})
}

/// Run `cases` of `strategy` through `replay`, shrinking the first that fails.
fn sweep(replay: &Replay<Case, ()>, strategy: impl Strategy<Value = Case>) {
	let (seed, cases) = (env("MOQ_CACHE_SEED", SEED), env("MOQ_CACHE_CASES", CASES));
	let mut bytes = [0; 32];
	bytes[..8].copy_from_slice(&seed.to_le_bytes());
	let config = Config {
		cases,
		failure_persistence: None,
		max_shrink_iters: 400,
		..Config::default()
	};
	let mut runner = TestRunner::new_with_rng(config, TestRng::from_seed(RngAlgorithm::ChaCha, &bytes));
	let result = runner.run(&strategy, |case| {
		let run = std::panic::AssertUnwindSafe(|| replay.run(seed, &case));
		std::panic::catch_unwind(run).map_err(|panic| {
			let message = panic.downcast_ref::<String>().cloned();
			TestCaseError::fail(message.unwrap_or_else(|| "the case panicked".to_string()))
		})
	});
	match result {
		Ok(()) => {}
		Err(TestError::Fail(reason, case)) => {
			panic!("{case:#?}\n{reason}\nfound with MOQ_CACHE_SEED={seed} MOQ_CACHE_CASES={cases}, and shrunk")
		}
		Err(TestError::Abort(reason)) => panic!("{reason}"),
	}
}

/// Judge one case by every rule its pace and max age hold it to.
async fn judge(case: Case) {
	let report = world::run(case.clone()).await;
	check::lawful(&case, &report);
	match (case.pace, case.max_age) {
		(Pace::Racing(_), _) => {}
		(Pace::Quiet, None) => check::same(&case, &report),
		(Pace::Quiet, Some(_)) => check::fresh(&case, &report),
	}
}

/// With no max age and room for everything, neither a relay nor what it holds shows.
#[test]
fn a_cache_changes_no_answer() {
	let replay = Replay::new(judge);
	sweep(&replay, script::quiet(proptest::strategy::Just(None)));
}

/// A max age lets a warm relay serve a group its publisher moved past, but never beyond it.
#[test]
fn a_cache_serves_nothing_past_its_max_age() {
	let replay = Replay::new(judge);
	sweep(&replay, script::quiet(script::finite()));
}

/// Whatever races, every answer is the publisher's own content, ends, and verdicts.
#[test]
fn a_racing_cache_stays_lawful() {
	let replay = Replay::new(judge);
	let mut coverage = Assertions::new(RECOVERY);
	coverage.observe(|| sweep(&replay, script::racing()));
	if env("MOQ_CACHE_CASES", CASES) >= SWEEP {
		coverage.verify();
	}
}

macro_rules! cases {
	($($name:literal,)*) => {
		[$(($name, include_str!(concat!("cases/", $name, ".json")))),*]
	};
}

/// One shrunk case per relay bug the sweeps found, named for it.
#[test]
fn a_fixed_bug_stays_fixed() {
	let replay = Replay::new(judge);
	let mut coverage = Assertions::new(RECOVERY.into_iter().filter(|site| *site != FROM_CACHE));
	let cases: &[(&str, &str)] = &cases![
		"aborted_copy_unfed",
		"aborted_group_under_a_join",
		"answered_edge_given_up",
		"backfill_places_time",
		"backfill_verdicts_after_handover",
		"bounded_beside_waiting_feed",
		"copy_ends_bounded_read",
		"copy_past_its_max_age",
		"drop_behind_folded_gap",
		"drop_past_publisher_max_age",
		"dropped_range_placed_past_its_end",
		"edge_below_gap",
		"ended_copy_edge",
		"ended_group_no_longer_placed",
		"expired_group_after_a_drain",
		"fetch_under_pending_start",
		"fill_starts_above_a_held_group",
		"fill_starts_above_a_served_group",
		"finished_feed_start",
		"folded_drop_untold",
		"folded_stale_untold",
		"front_untells_copy",
		"gap_closed_by_feed",
		"group_taken_before_handover",
		"history_below_cache_floor",
		"history_reader_handover",
		"join_folded_into_an_answered_one",
		"join_on_ended_empty_copy",
		"join_reach_across_front",
		"joined_answer_places_no_time",
		"landed_ahead_of_answer",
		"lapsed_copy_read_from_a_time",
		"lapsed_copy_served",
		"learned_end_below_groups",
		"miss_under_pending_start",
		"oldest_start_from_upstream",
		"parked_stream_failed",
		"partly_received_drop",
		"passed_run_owed_to_waiting_range",
		"pending_start_arrival_evicted",
		"raised_start_asked_once",
		"raised_start_over_skips",
		"raised_start_past_end",
		"reached_group_evicted",
		"recovery_behind_its_reader",
		"refused_below_the_feed",
		"retune_waiting_range",
		"settled_beside_unplaced_join",
		"shared_join_narrowed_by_the_other_reader",
		"stale_group_a_fill_asked",
		"stale_group_in_an_oldest_range",
		"start_before_every_group",
		"supersession_across_refetch",
		"time_answered_by_nothing",
		"time_in_retracted_group",
		"told_drop_widened",
		"unasked_verdict",
		"unplaced_time_feeds_from_itself",
		"untold_below_start",
		"verdict_behind_open_group",
		"withheld_join",
		"withheld_join_largest",
		"withheld_time",
		"written_off_group_evicted",
	];
	for (name, case) in cases {
		let case = serde_json::from_str(case).unwrap_or_else(|err| panic!("{name}: {err}"));
		let run = std::panic::AssertUnwindSafe(|| coverage.observe(|| replay.run(SEED, &case)));
		if let Err(panic) = std::panic::catch_unwind(run) {
			eprintln!("cases/{name}.json failed");
			std::panic::resume_unwind(panic);
		}
	}
	coverage.verify();
}

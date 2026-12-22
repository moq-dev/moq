//! Relay caching is transparent: random scripts read through the publisher itself, through
//! relays that never held anything, and through relays every earlier read warmed, and each
//! answer is held to what the publisher did.
//!
//! [`check::same`] compares runs no deadline cuts short, where a cache may change nothing.
//! [`check::fresh`] adds the publisher's max age, under which a warm relay may still serve what a
//! cold one would be refused, for as long as the max age says. [`check::lawful`] judges any run
//! on its own, however its steps race.
//!
//! `MOQ_CACHE_SEED` and `MOQ_CACHE_CASES` size a sweep; `just test cache-oracle` runs one.

mod check;
mod script;
mod wire;
mod world;

use kio::clock::sim::Replay;
use proptest::strategy::Strategy;
use proptest::test_runner::{Config, RngAlgorithm, TestCaseError, TestError, TestRng, TestRunner};
use script::Case;

/// The seed and cases of a run no sweep sizes.
const SEED: u64 = 7;
const CASES: u32 = 12;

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

/// With no max age and room for everything, neither a relay nor what it holds shows.
#[test]
fn a_cache_changes_no_answer() {
	let replay = Replay::new(|case: Case| async move {
		let report = world::run(case.clone()).await;
		check::lawful(&case, &report);
		check::same(&case, &report);
	});
	sweep(&replay, script::quiet(proptest::strategy::Just(None)));
}

/// A max age lets a warm relay serve a group its publisher moved past, but never beyond it.
#[test]
fn a_cache_serves_nothing_past_its_max_age() {
	let replay = Replay::new(|case: Case| async move {
		let report = world::run(case.clone()).await;
		check::lawful(&case, &report);
		check::fresh(&case, &report);
	});
	sweep(&replay, script::quiet(script::finite()));
}

/// Whatever races, every answer is the publisher's own content, ends, and verdicts.
#[test]
fn a_racing_cache_stays_lawful() {
	let replay = Replay::new(|case: Case| async move {
		let report = world::run(case.clone()).await;
		check::lawful(&case, &report);
	});
	sweep(&replay, script::racing());
}

//! Relay caching is transparent: random scripts read through the publisher itself, through
//! relays that never held anything, and through relays every earlier read warmed, and each
//! answer is held to what the publisher did.
//!
//! With no deadline to cut a run short, a cache may change nothing. Under the publisher's max age
//! a warm relay may still serve what a cold one would be refused, for as long as the max age says.
//! Any run, however its steps race, is also judged on its own. See [`check::Rule`].
//!
//! A failure prints its shrunk script and the command that replays it. `MOQ_CACHE_SEED` and
//! `MOQ_CACHE_CASES` size a sweep; `just test cache-oracle` runs one. Keep each script that finds
//! a bug in [`CASES`], named for the bug, and in [`KNOWN`] until it is fixed.

mod check;
mod script;
mod wire;
mod world;

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::panic::AssertUnwindSafe;
use std::path::PathBuf;
use std::time::Duration;

use check::Rule;
use kio::clock::sim::{Assertions, Replay};
use proptest::strategy::Strategy;
use proptest::test_runner::{Config, RngAlgorithm, TestCaseError, TestError, TestRng, TestRunner};
use script::{Case, End, Hole, Pace, Point, Read, Step};

/// The seed and cases of a run no sweep sizes, as the merge gate's.
const SEED: u64 = 6;
const GATE: u32 = 24;

/// Cases past which a sweep must have reached every branch it is meant to, the rarest of which comes
/// up about once in ten, and may break the rules [`KNOWN`] does.
const SWEEP: u32 = 200;

/// The recovery branches a cache takes that must stay reachable.
const RECOVERY: [&str; 10] = [
	"a backfill asks a new route for what lies under its resume point",
	"a fetch asks upstream",
	"a group is evicted under pressure",
	"a group outlives its max age with no feed",
	"a group read moves to another route partway",
	"a relay answers from its cache",
	"a route is replaced while it serves",
	"a subscription is told SUBSCRIBE_DROP",
	"a subscription is told SUBSCRIBE_OLD",
	"a subscription is told SUBSCRIBE_SKIP",
];

/// What the scripts that race nothing must reach: a warm relay to compare, and one that lost some of
/// what it held.
const WARMED: [&str; 2] = ["a group is evicted under pressure", "a relay answers from its cache"];

/// One script per bug a sweep found, shared with the other implementations' replays.
const CASES: &str = "../../vectors/cache-oracle/cases";

/// A bug of the product's, still open, and the scripts of [`CASES`] that hit it with the rules
/// each breaks. Delete a script here with its fix: one that breaks anything else, or nothing any
/// more, fails.
struct Known {
	issue: &'static str,
	cases: &'static [(&'static str, &'static [Rule])],
}

const KNOWN: &[Known] = &[];

/// How rarely a sweep's scripts may break `rule` for [`KNOWN`]: one in this many, over twice as many
/// as did in any of a dozen sweeps of 3,000.
fn tolerated(rule: Rule) -> u32 {
	match rule {
		Rule::Agreed | Rule::Relayed | Rule::Repeated | Rule::Woken => 256,
		_ => 32,
	}
}

/// The rule each panic of an open bug's breaks, by how it reads. Any other panic is new.
const PANICS: [(&str, Rule); 2] = [
	("lost wakeup: ", Rule::Woken),
	("a verdict is given up: ", Rule::Agreed),
];

fn env<T: std::str::FromStr>(name: &str, default: T) -> T {
	std::env::var(name).map_or(default, |value| {
		value.parse().ok().unwrap_or_else(|| panic!("{name}={value}"))
	})
}

/// How [`Replay`] says its two runs of one case disagreed, whose logs may hold a known panic.
const DIVERGED: &str = "two fresh-process runs of one case diverged";

/// A case, and the rules an open bug may make it break.
type Input = (Case, BTreeSet<Rule>);

/// This test's cases, each returning the excused rules it broke and failing on any other.
#[track_caller]
fn replay() -> Replay<Input, BTreeSet<Rule>> {
	Replay::new(async |(case, excused): Input| {
		let report = world::run(case.clone()).await;
		let breaches = check::judge(&case, &report);
		let (known, new): (Vec<_>, Vec<_>) = breaches.into_iter().partition(|broke| excused.contains(&broke.rule));
		assert!(new.is_empty(), "{new:#?}");
		known.into_iter().map(|broke| broke.rule).collect()
	})
}

/// Run `case` through `replay`, returning the `excused` rules it broke, or how it broke another.
fn attempt(
	replay: &Replay<Input, BTreeSet<Rule>>,
	seed: u64,
	case: Case,
	excused: &BTreeSet<Rule>,
) -> Result<BTreeSet<Rule>, String> {
	let run = AssertUnwindSafe(|| replay.run(seed, &(case, excused.clone())));
	std::panic::catch_unwind(run).or_else(|panic| {
		let how = panic.downcast_ref::<String>().cloned();
		let how = how.unwrap_or_else(|| "the case panicked".to_string());
		let known = (PANICS.iter()).find(|(text, rule)| how.contains(text) && excused.contains(rule));
		let known = known.filter(|_| !how.contains(DIVERGED));
		known.map(|(_, rule)| BTreeSet::from([*rule])).ok_or(how)
	})
}

/// Compare a fixed replay's observed rules with the rules recorded for its open issue.
fn fixed_expectation(
	name: &str,
	issue: &str,
	excused: &BTreeSet<Rule>,
	observed: &BTreeSet<Rule>,
	check_fixed: bool,
) -> Option<String> {
	let fixed: Vec<_> = excused.difference(observed).copied().collect();
	(check_fixed && !fixed.is_empty()).then(|| format!("{name} no longer breaks {fixed:?}: is {issue} fixed?"))
}

/// Run `cases` of `strategy` through `replay`, shrinking the first that fails. Past [`SWEEP`] of
/// them, together they must reach every one of `sites`.
fn sweep(replay: &Replay<Input, BTreeSet<Rule>>, strategy: impl Strategy<Value = Case>, sites: &[&str]) {
	let (seed, cases) = (env("MOQ_CACHE_SEED", SEED), env("MOQ_CACHE_CASES", GATE));
	let known = KNOWN.iter().flat_map(|known| known.cases);
	let excused: BTreeSet<Rule> = match cases >= SWEEP {
		true => known.flat_map(|(_, rules)| *rules).copied().collect(),
		false => BTreeSet::new(),
	};
	let mut bytes = [0; 32];
	bytes[..8].copy_from_slice(&seed.to_le_bytes());
	let config = Config {
		cases,
		failure_persistence: None,
		max_shrink_iters: 400,
		..Config::default()
	};
	let mut runner = TestRunner::new_with_rng(config, TestRng::from_seed(RngAlgorithm::ChaCha, &bytes));
	let broke = RefCell::new(BTreeMap::<Rule, u32>::new());
	let found = format!("MOQ_CACHE_SEED={seed} MOQ_CACHE_CASES={cases}");
	let mut coverage = Assertions::new(sites.iter().copied());
	coverage.observe(|| {
		let result = runner.run(&strategy, |case| {
			for rule in attempt(replay, seed, case, &excused).map_err(TestCaseError::fail)? {
				*broke.borrow_mut().entry(rule).or_default() += 1;
			}
			Ok(())
		});
		match result {
			Ok(()) => {}
			Err(TestError::Fail(reason, case)) => panic!("{case:#?}\n{reason}\nfound with {found}, and shrunk"),
			Err(TestError::Abort(reason)) => panic!("{reason}"),
		}
	});
	let broke = broke.into_inner();
	eprintln!("{found}: known bugs broke {broke:?}");
	let common: Vec<_> = (broke.iter())
		.filter(|(rule, broke)| **broke > cases.div_ceil(tolerated(**rule)))
		.collect();
	assert!(
		common.is_empty(),
		"{common:?} of {cases} scripts broke rules more often than the known bugs do, with {found}"
	);
	if cases >= SWEEP {
		coverage.verify();
	}
}

/// With no max age and room for everything, neither a relay nor what it holds shows.
#[test]
fn a_cache_changes_no_answer() {
	let replay = replay();
	sweep(&replay, script::quiet(proptest::strategy::Just(None)), &WARMED);
}

/// A max age lets a warm relay serve a group its publisher moved past, but never beyond it.
#[test]
fn a_cache_serves_nothing_past_its_max_age() {
	let replay = replay();
	sweep(&replay, script::quiet(script::finite()), &WARMED);
}

/// Whatever races, every answer is the publisher's own content, ends, and verdicts.
#[test]
fn a_racing_cache_stays_lawful() {
	let replay = replay();
	sweep(&replay, script::racing(), &RECOVERY);
}

/// Every script in [`CASES`] breaks what [`KNOWN`] says it does and nothing else. Only the default
/// schedule must break it all, as some of the bugs need their tasks in order.
#[test]
fn found_bugs_stay_fixed() {
	let replay = replay();
	let mut known = BTreeMap::new();
	for Known { issue, cases } in KNOWN {
		known.extend(cases.iter().map(|(case, rules)| (*case, (*issue, *rules))));
	}
	let root = std::env::var_os("CARGO_MANIFEST_DIR").expect("cargo sets CARGO_MANIFEST_DIR");
	let cases = std::fs::read_dir(PathBuf::from(root).join(CASES)).expect("the shared cases");
	let mut cases: Vec<PathBuf> = cases.map(|case| case.unwrap().path()).collect();
	cases.sort();
	let seed = env("KIO_SIM_SEED", SEED);
	let scheduled = ["KIO_SIM_SEED", "KIO_SIM_SCHEDULE", "KIO_SIM_PROBE"].map(std::env::var_os);
	let default = scheduled.iter().all(Option::is_none);
	let mut coverage = Assertions::new(RECOVERY);
	let mut wrong = Vec::new();
	for path in cases {
		let name = path.file_stem().unwrap().to_str().unwrap();
		let case = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap_or_else(|err| panic!("{name}: {err}"));
		let (issue, rules) = known.remove(name).unwrap_or_default();
		let excused: BTreeSet<Rule> = rules.iter().copied().collect();
		match coverage.observe(|| attempt(&replay, seed, case, &excused)) {
			Ok(broke) => {
				if let Some(fixed) = fixed_expectation(name, issue, &excused, &broke, default) {
					wrong.push(fixed);
				}
			}
			// Its panic is already printed, with the command that replays it.
			Err(_) => wrong.push(format!("{name} breaks more than {excused:?}")),
		}
	}
	wrong.extend(
		known
			.into_keys()
			.map(|name| format!("{name} is known but has no script")),
	);
	assert!(wrong.is_empty(), "{wrong:#?}");
	coverage.verify();
}

#[test]
fn probe_only_fixed_case_keeps_woken_expectation() {
	let expected = BTreeSet::from([Rule::Woken]);
	let observed = BTreeSet::new();
	let result = fixed_expectation(
		"probe",
		"https://github.com/moq-dev/moq/issues/0",
		&expected,
		&observed,
		true,
	);
	assert!(
		result.is_some(),
		"an empty probe observation must expose a missing Woken breach"
	);
}

/// An evicted group already passed as stale must not reopen an unbounded refill loop.
#[test]
fn written_off_group_evicted_does_not_livelock() {
	let replay = replay();
	let root = std::env::var_os("CARGO_MANIFEST_DIR").expect("cargo sets CARGO_MANIFEST_DIR");
	let path = PathBuf::from(root).join(CASES).join("written_off_group_evicted.json");
	let case = serde_json::from_slice(&std::fs::read(path).expect("the written-off case"))
		.expect("the written-off case is valid");
	let result = attempt(&replay, SEED, case, &BTreeSet::from([Rule::Named]));
	assert!(result.is_ok(), "written-off eviction replay regressed: {result:?}");
}

/// A group is as old as the wire says, not as the step it came in: the last step alone outlasts
/// what [`check::judge`] allows a delivery.
#[test]
fn a_group_arrives_when_the_wire_carries_it() {
	let root = std::env::var_os("CARGO_MANIFEST_DIR").expect("cargo sets CARGO_MANIFEST_DIR");
	let path = PathBuf::from(root)
		.join(CASES)
		.join("warm_relay_chain_expired_after_vanish.json");
	let case: Case = serde_json::from_slice(&std::fs::read(path).expect("the vanished case")).expect("a valid case");
	let latency = case.latency;
	let report = kio::clock::sim::run_seeded(SEED, world::run(case));
	for (hop, arrivals) in report.arrivals.iter().enumerate() {
		let link = format!("warm relay {hop}");
		let asked = report.exchanges.iter().filter(|exchange| exchange.link == link);
		let asked = asked
			.map(|exchange| exchange.asks[0].at)
			.min()
			.expect("a read asked every hop");
		assert!(!arrivals.is_empty(), "group 0 never reached {link}");
		for (at, start) in arrivals {
			assert!(
				*at >= asked + latency * 2,
				"{link} was sent group {start} at {at:?}, but asked at {asked:?}"
			);
		}
	}
}

/// Relays whose publisher vanished answer a new read from the group they hold within its max age,
/// and ask upstream for it again past that, however short.
#[test]
fn a_vanished_track_is_cached_within_its_max_age() {
	const GAP: Duration = Duration::from_secs(1);
	// By its start, as a relay may ask upstream where any other bound falls, whatever it holds.
	let read = Step::Read {
		hop: 2,
		read: Read::Fetch {
			at: Point { group: 0, past: 0 },
			priority: 0,
		},
	};
	let append = Step::Append {
		frames: 1,
		size: 16,
		end: End::Whole,
		hole: Hole::Skipped,
	};
	// The second read asks two steps after the first, less what group 0 took to reach each relay.
	for (max_age, asks) in [(Duration::ZERO, true), (GAP * 3 / 2, true), (GAP * 2, false)] {
		let case = Case {
			pace: Pace::Racing(GAP),
			relays: 3,
			latency: Duration::from_millis(21),
			max_age: Some(max_age),
			capacity: None,
			twin: false,
			history: false,
			steps: vec![append.clone(), read.clone(), Step::Vanish, read.clone()],
		};
		let report = kio::clock::sim::run_seeded(SEED, world::run(case));
		for read in &report.reads {
			let warm = &read.answers[world::Topology::Warm as usize].groups;
			assert_eq!(warm.len(), 1, "{read} under a max age of {max_age:?}");
		}
		let since = report.reads[1].at;
		for (hop, arrivals) in report.arrivals.iter().enumerate() {
			let again = arrivals.iter().any(|(at, _)| *at > since);
			assert_eq!(
				again, asks,
				"warm relay {hop} under a max age of {max_age:?}: {arrivals:?}"
			);
		}
	}
}

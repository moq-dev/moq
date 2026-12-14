use proptest::prelude::*;
use proptest::test_runner::{Config as RunnerConfig, RngSeed, TestCaseResult, TestError, TestRunner};

// Only the final shrunk input belongs in the shared regression corpus.
pub(crate) fn run<S: Strategy>(sequence: S, check: impl Fn(S::Value) -> TestCaseResult)
where
	S::Value: serde::Serialize,
{
	let setting = |name: &str, fallback: u32, min: u32| {
		let value = std::env::var(name).map_or(fallback, |value| {
			value.parse::<u32>().expect("integer property setting")
		});
		assert!(
			(min..=i32::MAX as u32).contains(&value),
			"{name} outside supported range"
		);
		value
	};
	let seed = setting("MOQ_JSON_SEED", 0x6d6f71, 0);
	let cases = setting("MOQ_JSON_CASES", 256, 1);
	eprintln!("MOQ_JSON_SEED={seed} MOQ_JSON_CASES={cases}");
	let mut runner = TestRunner::new(RunnerConfig {
		cases,
		rng_seed: RngSeed::Fixed(u64::from(seed)),
		rng_algorithm: proptest::test_runner::RngAlgorithm::XorShift,
		failure_persistence: None,
		..Default::default()
	});
	let result = runner.run(&sequence, check);
	if let Err(TestError::Fail(_, case)) = &result {
		eprintln!("{}", serde_json::to_string(case).unwrap());
	}
	result.unwrap();
}

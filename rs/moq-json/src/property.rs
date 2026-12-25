use proptest::prelude::*;
use proptest::test_runner::{Config as RunnerConfig, RngSeed, TestCaseResult, TestError, TestRunner};
use serde_json::Value;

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

/// An object key, mirroring the JS generator: keys that are special to JS objects included.
pub(crate) fn key() -> impl Strategy<Value = String> + Clone {
	prop_oneof![
		proptest::sample::select(vec![
			"a",
			"b",
			"c",
			"",
			"__proto__",
			"constructor",
			"prototype",
			"\0",
			"雪"
		])
		.prop_map(str::to_owned),
		"[ -~]{0,8}",
	]
}

/// A bounded JSON tree, nulls included.
pub(crate) fn value() -> BoxedStrategy<Value> {
	let leaf = prop_oneof![
		Just(Value::Null),
		any::<bool>().prop_map(Value::Bool),
		(-1_000_000i32..=1_000_000).prop_map(|n| Value::from(f64::from(n) / 4.0)),
		prop_oneof!["[ -~]{0,16}", Just("雪\0".to_owned())].prop_map(Value::String),
	];
	leaf.prop_recursive(4, 64, 4, |inner| {
		prop_oneof![
			proptest::collection::vec(inner.clone(), 0..5).prop_map(Value::Array),
			proptest::collection::btree_map(key(), inner, 0..5)
				.prop_map(|map| Value::Object(map.into_iter().collect())),
		]
	})
	.boxed()
}

use super::*;

use std::collections::BTreeSet;

/// The bump lands on the publisher side and survives a second drain while
/// an announce guard still holds the entry.
#[kio::test]
async fn bump_publisher_bytes_stays_while_announced() {
	use futures_util::FutureExt;

	let registry = crate::stats::Registry::new(crate::stats::Config::new());
	let (origin, driver) = crate::origin::Producer::new(crate::origin::Config::default());
	let _driver = driver;
	let tier = crate::stats::Tier::new(crate::Path::from_static("t"));
	let session = registry
		.tier(tier.clone())
		.session(crate::stats::SessionInfo::new(crate::Path::from_static("root")));
	let _broadcast = origin.route("room/1", crate::origin::RouteOptions::default()).unwrap();
	let mut cursor = origin.consume().with_stats(session).routes();
	while cursor.next().now_or_never().flatten().is_some() {}

	bump_publisher_bytes(&registry, crate::Path::from_static("room/1"), &tier, 5);
	let mut report = crate::stats::Report::default();
	registry.report(&mut report, crate::clock::Instant::now());
	registry.report(&mut report, crate::clock::Instant::now());
	let entry = report
		.traffic
		.iter()
		.find(|entry| entry.path.as_str() == "room/1")
		.expect("announced path");
	assert_eq!(entry.publisher.bytes, 5);
	assert_eq!(entry.tier, tier);
}

fn target(name: &str) -> Target {
	TARGETS
		.iter()
		.find(|(target, _)| *target == name)
		.unwrap_or_else(|| panic!("no such target: {name}"))
		.1
}

/// Every seed runs, and every dispatch arm decodes at least one of them.
///
/// The second half is the point: a corpus that decodes nothing leaves the fuzzer
/// mutating noise against an early `return`, and an arm nothing reaches is a
/// dispatch that silently covers less than it lists.
#[test]
fn seeds_reach_every_arm() {
	let mut expected = BTreeSet::new();
	let mut decoded = BTreeSet::new();
	let mut draft23_setup = false;

	for seed in seeds() {
		expected.insert((seed.target, seed.kind));
		if target(seed.target)(&seed.data) {
			decoded.insert((seed.target, seed.kind));
			draft23_setup |= seed.target == "ietf" && seed.data.starts_with(&[23, IETF_SETUP_KIND]);
		}
	}

	let missing: Vec<_> = expected.difference(&decoded).collect();
	assert!(missing.is_empty(), "no seed decodes for {missing:?}");
	assert!(draft23_setup, "no draft-23 SETUP seed decodes");
}

/// Each typed seed exists to reach one message, so each must decode whole.
#[test]
fn typed_lite_seeds_decode() {
	for (kind, body) in TYPED_LITE_SEEDS {
		let mut data = vec![(LITE_VERSIONS.len() - 1) as u8, *kind];
		data.extend_from_slice(body);
		assert!(lite_wire(&data), "kind {kind} body {body:?} does not decode");
	}
}

/// The stream seeds are built from our own framing, one per version and protocol, so
/// each must decode whole: one that does not leaves its version's path unseeded. Those
/// at a cap must not, or they sit beside no rejection path.
#[test]
fn stream_seeds_decode() {
	for seed in ingest::seeds().into_iter().chain(request::seeds()) {
		assert!(
			target(seed.target)(&seed.data),
			"{} seed {:x?} does not decode",
			seed.target,
			seed.data
		);
	}
	for seed in ingest::limit_seeds() {
		assert!(!ingest(&seed.data), "ingest seed {:x?} decodes past its cap", seed.data);
	}
}

/// Replay the crash inputs committed under `fuzz/regressions/`, so a bug the fuzzer
/// found stays fixed on the stable toolchain, in the suite CI already runs.
#[test]
fn regressions() {
	let root = std::path::PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("cargo sets CARGO_MANIFEST_DIR"))
		.join("fuzz/regressions");

	for (name, target) in TARGETS {
		let dir = root.join(name);
		// Nothing has crashed yet for this target; `fuzz/README.md` says what to
		// drop in here when something does.
		// Skip only a missing directory, so an unreadable one fails instead of passing empty.
		if !dir.try_exists().expect("could not check the regression directory") {
			continue;
		}
		let entries = std::fs::read_dir(&dir).expect("could not read the regression directory");

		for entry in entries {
			let path = entry.expect("could not read the regression directory").path();
			if path.extension().is_some_and(|ext| ext == "md") {
				continue;
			}
			let data = std::fs::read(&path).expect("could not read a regression input");
			target(&data);
		}
	}
}

/// Pin the complete JSON observation, including any projection the JS endpoint needs.
#[test]
fn shared_corpus() {
	#[derive(serde::Deserialize)]
	#[serde(deny_unknown_fields)]
	struct Case {
		target: String,
		selector: Vec<u8>,
		observation: serde_json::Value,
	}
	let cases: Vec<Case> = serde_json::from_str(include_str!("../../fixtures/fuzz.json")).unwrap();
	assert!(!cases.is_empty());
	for case in cases {
		let mut data = case.selector;
		let hex = case.observation["hex"].as_str().unwrap();
		assert!(hex.len().is_multiple_of(2));
		data.extend(
			(0..hex.len())
				.step_by(2)
				.map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap()),
		);
		let actual = serde_json::to_value(record(&case.target, &data)).unwrap();
		assert_eq!(actual, case.observation, "{} {data:02x?}", case.target);
	}
}

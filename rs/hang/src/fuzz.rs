//! Test support, enabled by the `_fuzz` feature: the fuzz target body for a hang catalog a
//! subscriber reads from any publisher, plus its seeds.
//!
//! The body lives here rather than in the root `fuzz/` package's shim so the tests below replay it on
//! stable, which is what turns a crash the fuzzer found into a regression `just check` runs.
//!
//! It tracks the crate's internals, so it can change in any release. See `fuzz/README.md` for the workflow.

use crate::Catalog;

/// One fuzz target body: it returns whether the input was accepted, which is what [`seeds`] is
/// checked against.
pub type Target = fn(&[u8]) -> bool;

/// Every target, keyed by the name of its `fuzz/fuzz_targets/hang/<name>.rs` shim.
pub const TARGETS: &[(&str, Target)] = &[("hang", hang)];

/// A catalog as a subscriber decodes it.
///
/// A catalog that decodes encodes to text that decodes to the same catalog, less the entries it
/// skipped for a newer draft, which are never written, and encodes to the same text again: a relay
/// or player that rewrites a catalog never changes what it says.
pub fn hang(data: &[u8]) -> bool {
	let Ok(catalog) = Catalog::<()>::from_slice(data) else {
		return false;
	};
	let json = catalog
		.to_json()
		.unwrap_or_else(|err| panic!("{catalog:?} does not encode: {err}"));
	let again =
		Catalog::<()>::from_slice(json.as_bytes()).unwrap_or_else(|err| panic!("{json} does not decode: {err}"));
	let mut written = catalog;
	written.skipped = Default::default();
	assert_eq!(again, written, "{json}");
	assert_eq!(again.to_json().expect("it encoded once"), json);
	true
}

/// One input to start a target from.
pub struct Seed {
	/// The target it feeds, a key of [`TARGETS`].
	pub target: &'static str,
	/// The input.
	pub data: Vec<u8>,
}

/// The starting corpus: the catalog fixtures `js/hang` shares, every parity case it decodes included.
///
/// Every seed is accepted, so the fuzzer starts from inputs that reach past the first section.
pub fn seeds() -> Vec<Seed> {
	#[derive(serde::Deserialize)]
	struct Case {
		catalog: serde_json::Value,
		#[serde(default)]
		refused: Option<serde_json::Value>,
	}

	let mut catalogs: Vec<Vec<u8>> = vec![
		include_bytes!("../fixtures/catalog-clock.json").to_vec(),
		include_bytes!("../fixtures/catalog-stats-echo.json").to_vec(),
	];
	let cases: Vec<Case> =
		serde_json::from_str(include_str!("../fixtures/catalog-parity.json")).expect("the fixture parses");
	catalogs.extend(
		cases
			.into_iter()
			.filter(|case| case.refused.is_none())
			.map(|case| serde_json::to_vec(&case.catalog).expect("a value serializes")),
	);
	catalogs.into_iter().map(|data| Seed { target: "hang", data }).collect()
}

#[cfg(test)]
mod tests {
	use super::*;

	fn target(name: &str) -> Target {
		TARGETS
			.iter()
			.find(|(target, _)| *target == name)
			.unwrap_or_else(|| panic!("no such target: {name}"))
			.1
	}

	/// Every seed is accepted, and every target has one.
	///
	/// A corpus the parser refuses leaves the fuzzer mutating noise against an early `return`.
	#[test]
	fn seeds_are_accepted() {
		let seeds = seeds();
		for (name, _) in TARGETS {
			assert!(seeds.iter().any(|seed| seed.target == *name), "no seed for {name}");
		}
		for (index, seed) in seeds.iter().enumerate() {
			assert!(target(seed.target)(&seed.data), "{} seed {index} refused", seed.target);
		}
	}

	/// Replay the inputs committed under `fuzz/regressions/`, so a bug the fuzzer found stays
	/// fixed on the stable toolchain, in the suite CI already runs.
	#[test]
	fn regressions() {
		let root =
			std::path::PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("cargo sets CARGO_MANIFEST_DIR"))
				.join("fuzz/regressions");

		for (name, target) in TARGETS {
			let dir = root.join(name);
			// Skip only a missing directory, so an unreadable one fails instead of passing empty.
			if !dir.try_exists().expect("could not check the regression directory") {
				continue;
			}
			for entry in std::fs::read_dir(&dir).expect("could not read the regression directory") {
				let path = entry.expect("could not read the regression directory").path();
				let data = std::fs::read(&path).expect("could not read a regression input");
				target(&data);
			}
		}
	}
}

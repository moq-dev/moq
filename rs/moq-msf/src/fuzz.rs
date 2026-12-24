//! Test support, enabled by the `_fuzz` feature: the fuzz target body for an MSF catalog a
//! subscriber reads from any publisher, plus its seeds.
//!
//! The body lives here rather than in the root `fuzz/` package's shim so the tests below replay it on
//! stable, which is what turns a crash the fuzzer found into a regression `just check` runs.
//!
//! It tracks the crate's internals, so it can change in any release. See `fuzz/README.md` for the workflow.

use std::str::FromStr;
use std::time::Duration;

use crate::Catalog;

/// One fuzz target body: it returns whether the input was accepted, which is what [`seeds`] is
/// checked against.
pub type Target = fn(&[u8]) -> bool;

/// Every target, keyed by the name of its `fuzz/fuzz_targets/moq-msf/<name>.rs` shim.
pub const TARGETS: &[(&str, Target)] = &[("msf", msf)];

/// A catalog as a subscriber reads it, in either draft.
///
/// A catalog that parses serializes to the newest draft, which parses back to the same catalog and
/// serializes to the same text: a relay or player that rewrites a catalog never changes what it says,
/// except that `maxGroupDuration` rounds up to a whole millisecond.
pub fn msf(data: &[u8]) -> bool {
	let Ok(text) = std::str::from_utf8(data) else {
		return false;
	};
	let Ok(mut catalog) = Catalog::<()>::from_str(text) else {
		return false;
	};
	// Upgrading draft-00 can grow a catalog past the wire limit, which `to_json` refuses.
	let json = serde_json::to_string(&catalog).unwrap_or_else(|err| panic!("{catalog:?} does not serialize: {err}"));
	let again: Catalog<()> = serde_json::from_str(&json).expect("the serialized catalog parses");
	for duration in catalog.tracks.iter_mut().filter_map(|t| t.max_group_duration.as_mut()) {
		*duration = Duration::from_millis(duration.as_nanos().div_ceil(1_000_000) as u64);
	}
	assert_eq!(again, catalog, "{json}");
	assert_eq!(serde_json::to_string(&again).expect("it serialized once"), json);
	true
}

/// One input to start a target from.
pub struct Seed {
	/// The target it feeds, a key of [`TARGETS`].
	pub target: &'static str,
	/// The input.
	pub data: Vec<u8>,
}

/// The starting corpus: catalogs in both drafts, with every track field and the init data indirection.
///
/// Every seed is accepted, so the fuzzer starts from inputs that reach past the first member.
pub fn seeds() -> Vec<Seed> {
	let catalogs: &[&str] = &[
		// draft-00: a numeric version and inline init data.
		r#"{"version":1,"generatedAt":1700000000000,"isComplete":false,"tracks":[
			{"name":"video0","packaging":"cmaf","isLive":true,"role":"video","codec":"avc1.640028",
			 "width":1920,"height":1080,"framerate":29.97,"bitrate":5000000,"renderGroup":1,"altGroup":1,
			 "initData":"AAAAGGZ0eXA="},
			{"name":"audio0","packaging":"cmaf","isLive":true,"role":"audio","codec":"opus",
			 "samplerate":48000,"channelConfig":"2","lang":"en","label":"English","renderGroup":1}]}"#,
		// draft-01: init data shared through the root list, and the non-standard timing members.
		r#"{"version":"draft-01","initDataList":[{"id":"i0","type":"inline","data":"AAAAGGZ0eXA="}],"tracks":[
			{"name":"v","namespace":"room/left","packaging":"cmaf","isLive":true,"role":"video",
			 "initRef":"i0","maxGrpSapStartingType":1,"maxObjSapStartingType":2,"jitter":15.5,"delay":200,
			 "maxGroupDuration":2000.5},
			{"name":"w","packaging":"cmaf","isLive":true,"role":"video","initRef":"i0"}]}"#,
		// MPEG-2 TS carriage and the timeline tracks.
		r#"{"version":"draft-01","tracks":[
			{"name":"ts","packaging":"mpeg2ts","isLive":true,"mpeg2tsMode":"unmodified-multiplex",
			 "mpeg2tsPacketSize":188,"mpeg2tsProgramNumber":1,"mpeg2tsPcrPid":256,
			 "mpeg2tsRandomAccess":true,"mpeg2tsMuxRate":6000000},
			{"name":"timeline","packaging":"mediatimeline"},
			{"name":"events","packaging":"eventtimeline","isLive":true}]}"#,
		include_str!("../fixtures/catalog-names.json"),
	];
	catalogs
		.iter()
		.map(|catalog| Seed {
			target: "msf",
			data: catalog.as_bytes().to_vec(),
		})
		.collect()
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn upgrading_at_the_wire_limit_can_grow_the_catalog() {
		let prefix = r#"{"version":1,"tracks":[{"name":"v","packaging":"loc","label":""#;
		let suffix = r#""}]}"#;
		let label = "x".repeat(crate::MAX_BYTES - prefix.len() - suffix.len());
		assert!(msf(format!("{prefix}{label}{suffix}").as_bytes()));
	}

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

//! Test support, enabled by the `fuzz` feature: the `loc` fuzz target body, plus its seeds.
//!
//! [`decode`](crate::decode) runs on every frame a LOC subscriber receives. The body lives here
//! rather than in `fuzz/fuzz_targets/` so the tests below replay it on stable.
//!
//! It tracks the crate's internals, so it can change in any release. See `fuzz/README.md` for
//! the workflow.

use bytes::Bytes;
use moq_net::Timescale;

use crate::Frame;

/// One fuzz target body: it returns whether the input decoded.
pub type Target = fn(&[u8]) -> bool;

/// Every target, keyed by the name of its `fuzz_targets/<name>.rs` shim.
pub const TARGETS: &[(&str, Target)] = &[("loc", loc)];

/// A LOC frame, as a subscriber receives it.
///
/// A frame that decodes encodes to one that decodes to the same timestamp, timescale, and
/// payload.
pub fn loc(data: &[u8]) -> bool {
	let Ok(frame) = crate::decode(Bytes::copy_from_slice(data)) else {
		return false;
	};
	let encoded = crate::encode(&frame).unwrap_or_else(|err| panic!("{frame:?} does not encode: {err}"));
	let again = crate::decode(encoded.clone()).unwrap_or_else(|err| panic!("{encoded:?} does not decode: {err}"));
	assert_eq!(again.timestamp, frame.timestamp, "{data:?}");
	assert_eq!(again.timescale, frame.timescale, "{data:?}");
	assert_eq!(again.payload, frame.payload, "{data:?}");
	true
}

/// One input to start a target from.
pub struct Seed {
	/// The target it feeds, a key of [`TARGETS`].
	pub target: &'static str,
	/// The input.
	pub data: Vec<u8>,
}

/// The starting corpus: frames the encoder writes, with and without a timescale, a draft-03
/// timestamp, and a skipped Video Config property.
pub fn seeds() -> Vec<Seed> {
	let mut seeds = Vec::new();
	for (timestamp, timescale) in [(0, None), (12_345, Some(90_000)), ((1 << 62) - 1, Some(1))] {
		let frame = Frame {
			timestamp,
			timescale: timescale.map(|scale| Timescale::new(scale).expect("a nonzero timescale")),
			payload: Bytes::from_static(b"payload"),
		};
		let data = crate::encode(&frame).expect("a seed encodes").to_vec();
		seeds.push(Seed { target: "loc", data });
	}
	// Properties [0x06 = 7] and [0x0d = 0xaa 0xbb, then a delta of 3 to 0x10 = 1].
	seeds.push(Seed {
		target: "loc",
		data: vec![2, 0x06, 7, b'x'],
	});
	seeds.push(Seed {
		target: "loc",
		data: vec![6, 0x0d, 2, 0xaa, 0xbb, 3, 1, b'x'],
	});
	seeds
}

#[cfg(test)]
mod tests {
	use super::*;

	/// Every seed decodes, so the fuzzer starts past the property block.
	#[test]
	fn seeds_are_accepted() {
		for (index, seed) in seeds().iter().enumerate() {
			let (_, target) = TARGETS.iter().find(|(name, _)| *name == seed.target).unwrap();
			assert!(target(&seed.data), "{} seed {index} refused", seed.target);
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
			let entries = std::fs::read_dir(&dir).expect("could not read the regression directory");
			for entry in entries {
				let path = entry.expect("could not read the regression directory").path();
				let data = std::fs::read(&path).expect("could not read a regression input");
				target(&data);
			}
		}
	}
}

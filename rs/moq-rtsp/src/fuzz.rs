//! Test support, enabled by the `_fuzz` feature: the fuzz target bodies for what an RTSP camera
//! sends the ingest, plus their seeds.
//!
//! The body lives here rather than in the root `fuzz/` package's shim so the tests below replay it on
//! stable, which is what turns a crash the fuzzer found into a regression `just check` runs.
//!
//! It tracks the crate's internals, so it can change in any release. See `fuzz/README.md` for the workflow.

/// One fuzz target body: it returns whether the input was accepted, which is what [`seeds`] is
/// checked against.
pub type Target = fn(&[u8]) -> bool;

/// Every target, keyed by the name of its `fuzz/fuzz_targets/moq-rtsp/<name>.rs` shim.
pub const TARGETS: &[(&str, Target)] = &[("rtsp", rtsp), ("rtsp_describe", rtsp_describe)];

/// A camera on loopback, answering DESCRIBE, SETUP, and PLAY with the presentation the leading
/// byte picks (H.264 and AAC, H.264 without parameter sets, H.265 and AAC, or AAC and G.711),
/// then sending the RTP and RTCP the rest of the input scripts before hanging up.
///
/// The pull ends once the camera hangs up, and every rendition the catalog lists is a track the
/// broadcast publishes.
pub fn rtsp(data: &[u8]) -> bool {
	crate::client::fuzz::rtsp(data)
}

/// [`rtsp`] with the camera's DESCRIBE body and its SETUP and PLAY response headers taken from
/// the input too, as a camera nobody vouches for writes them.
///
/// After the leading byte that picks the presentation come four sections split on the first
/// three zero bytes: the SDP, the header lines each SETUP response carries (one per `\n`, with
/// `{interleaved}` replaced by the channels the request asked for), the header lines PLAY's
/// response carries (with `{rtp-info}` replaced by the set-up tracks' `RTP-Info`), and the RTP
/// and RTCP steps [`rtsp`] reads. The camera answers every request whatever its SDP named, and
/// sends media only on the tracks it describes by default that the client set up.
///
/// The pull ends once the camera hangs up or stops answering, and every rendition the catalog
/// lists is a track the broadcast publishes.
pub fn rtsp_describe(data: &[u8]) -> bool {
	crate::client::fuzz::rtsp_describe(data)
}

/// One input to start a target from.
pub struct Seed {
	/// The target it feeds, a key of [`TARGETS`].
	pub target: &'static str,
	/// The input.
	pub data: Vec<u8>,
}

/// The starting corpus: a session per presentation that starts on a keyframe, with sender
/// reports, a loss, a fragmented NAL, and a step back in time, and for [`rtsp_describe`] the
/// camera's default DESCRIBE, SETUP, and PLAY responses ahead of each.
///
/// Every seed is accepted, so the fuzzer starts from inputs that publish.
pub fn seeds() -> Vec<Seed> {
	crate::client::fuzz::seeds()
		.into_iter()
		.map(|(target, data)| Seed { target, data })
		.collect()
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

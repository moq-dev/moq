//! Test support, enabled by the `_fuzz` feature: the fuzz target body for an HLS source the
//! importer reads from outside the relay, plus its seeds.
//!
//! The body lives here rather than in the root `fuzz/` package's shim so the tests below replay it on
//! stable, which is what turns a crash the fuzzer found into a regression `just check` runs.
//!
//! It tracks the crate's internals, so it can change in any release. See `fuzz/README.md` for the workflow.

/// One fuzz target body: it returns whether the input was accepted, which is what [`seeds`] is
/// checked against.
pub type Target = fn(&[u8]) -> bool;

/// Every target, keyed by the name of its `fuzz/fuzz_targets/moq-hls/<name>.rs` shim.
pub const TARGETS: &[(&str, Target)] = &[("playlist", playlist)];

/// An HLS source, master or media playlist first, read from files the input writes, over two
/// passes of a live import.
///
/// The leading byte's low bit republishes fragments whole as CMAF. Then each file: a tag byte whose
/// low three bits name it (`index.m3u8`, the entry, then `video.m3u8`, `audio.m3u8`, `media.mp4`,
/// `init.mp4`, and `0.m4s` to `2.m4s`) and whose top bit holds it back until the second pass, a
/// little-endian `u16` length, and that many bytes. The import starts on the first pass's files,
/// then refreshes once on the second's, finishing if every playlist ended.
///
/// Every rendition the catalog lists is a track the broadcast publishes after each pass, and an
/// import whose playlists all ended finishes. The heap it allocates on its thread stays within
/// `moq_mux::fuzz::run`'s bound, which counts once the binary registers `moq_mux::fuzz::Counting`, as
/// the shim and these tests do.
pub fn playlist(data: &[u8]) -> bool {
	moq_mux::fuzz::run(crate::import::fuzz::playlist, data)
}

/// One input to start a target from.
pub struct Seed {
	/// The target it feeds, a key of [`TARGETS`].
	pub target: &'static str,
	/// The input.
	pub data: Vec<u8>,
}

/// The starting corpus: live playlists over the fMP4 fixture that grow and end on the second pass,
/// by byte range, by file, and with a separate audio rendition.
///
/// Every seed is accepted, so the fuzzer starts from inputs that import media.
pub fn seeds() -> Vec<Seed> {
	crate::import::fuzz::seeds()
		.into_iter()
		.map(|data| Seed {
			target: "playlist",
			data,
		})
		.collect()
}

#[cfg(test)]
#[global_allocator]
static ALLOCATOR: moq_mux::fuzz::Counting = moq_mux::fuzz::Counting;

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

//! The fuzz targets, over their seeds, random inputs, and those that failed before.

use rand::{RngExt as _, SeedableRng as _, rngs::SmallRng};

use super::*;

/// Every committed input that once failed `target`.
fn regressions(target: &str) -> Vec<Vec<u8>> {
	let root = std::env::var_os("CARGO_MANIFEST_DIR").expect("cargo runs the tests");
	let dir = std::path::Path::new(&root).join("fuzz/regressions").join(target);
	let Ok(entries) = std::fs::read_dir(dir) else {
		return Vec::new();
	};
	entries
		.map(|entry| std::fs::read(entry.unwrap().path()).unwrap())
		.collect()
}

/// Run `target` over its regressions, its seeds, and `runs` random inputs of at most `len` bytes, naming the
/// one that fails.
fn run(target: &str, runs: u64, len: usize) {
	struct Failing(Vec<u8>);
	impl Drop for Failing {
		fn drop(&mut self) {
			if std::thread::panicking() {
				eprintln!("failing input: {:?}", self.0);
			}
		}
	}
	let (_, body) = TARGETS.into_iter().find(|(name, _)| *name == target).unwrap();
	let seeds = seeds()
		.into_iter()
		.filter(|seed| seed.target == target)
		.map(|seed| seed.data);
	let random = (0..runs).map(|seed| {
		let mut rng = SmallRng::seed_from_u64(seed);
		let len = rng.random_range(1..=len);
		(0..len).map(|_| rng.random()).collect()
	});
	for input in regressions(target).into_iter().chain(seeds).chain(random) {
		let input = Failing(input);
		body(&input.0);
	}
}

#[test]
fn wire() {
	run("kixel_wire", 20_000, 64);
}

#[test]
fn link() {
	run("kixel_link", 500, 400);
}

#[test]
fn claims() {
	run("kixel_claims", 300, 200);
}

#[test]
fn tunnels() {
	run("kixel_tunnels", 500, 300);
}

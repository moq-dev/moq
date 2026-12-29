//! The fuzz targets, over their seeds, random inputs, and those that failed before.

use std::ops::Range;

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

/// Run `target` over each of `inputs`, naming the one that fails.
fn run(target: &str, inputs: impl IntoIterator<Item = Vec<u8>>) {
	struct Failing(Vec<u8>);
	impl Drop for Failing {
		fn drop(&mut self) {
			if std::thread::panicking() {
				eprintln!("failing input: {:?}", self.0);
			}
		}
	}
	let (_, body) = TARGETS.into_iter().find(|(name, _)| *name == target).unwrap();
	for input in inputs {
		let input = Failing(input);
		body(&input.0);
	}
}

/// Every regression and seed of `target`.
fn committed(target: &str) -> impl Iterator<Item = Vec<u8>> {
	let seeds = seeds().into_iter().filter(move |seed| seed.target == target);
	regressions(target).into_iter().chain(seeds.map(|seed| seed.data))
}

/// A random input of at most `len` bytes from each of `seeds`.
fn random(seeds: Range<u64>, len: usize) -> impl Iterator<Item = Vec<u8>> {
	seeds.map(move |seed| {
		let mut rng = SmallRng::seed_from_u64(seed);
		let len = rng.random_range(1..=len);
		(0..len).map(|_| rng.random()).collect()
	})
}

#[test]
fn wire() {
	run("kixel_wire", committed("kixel_wire").chain(random(0..20_000, 64)));
}

#[test]
fn link() {
	run("kixel_link", committed("kixel_link").chain(random(0..500, 400)));
}

#[test]
fn claims() {
	run("kixel_claims", committed("kixel_claims").chain(random(0..300, 200)));
}

/// The slowest target, so its random inputs are split across tests that run at once.
mod tunnels {
	use super::*;

	#[test]
	fn committed() {
		run("kixel_tunnels", super::committed("kixel_tunnels"));
	}

	#[test]
	fn random_0() {
		run("kixel_tunnels", random(0..125, 300));
	}

	#[test]
	fn random_1() {
		run("kixel_tunnels", random(125..250, 300));
	}

	#[test]
	fn random_2() {
		run("kixel_tunnels", random(250..375, 300));
	}

	#[test]
	fn random_3() {
		run("kixel_tunnels", random(375..500, 300));
	}
}

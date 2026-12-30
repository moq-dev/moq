//! Random scripts, after which all that has to hold does. The proofs don't cover this: they say that nothing panics or runs
//! forever, and what single functions do, but not that relays agree with each other.
//!
//! `ROUTE_CASES=1000000` runs more than a check does.

// `translated.rs` has cases that are short enough for Miri.
#![cfg(not(miri))]

/// SplitMix64.
struct Random(u64);

impl Random {
	fn next(&mut self) -> u64 {
		self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
		let mut it = self.0;
		it = (it ^ (it >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
		it = (it ^ (it >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
		it ^ (it >> 31)
	}
}

/// The shortest script that is found to break the same way, by leaving steps out.
fn shortest(mut script: Vec<u8>, step: usize, faults: fn(&[u8]) -> u64) -> Vec<u8> {
	let wanted = faults(&script);
	let mut at = 0;
	while at < script.len() {
		let mut less = script.clone();
		less.drain(at..(at + step).min(script.len()));
		if faults(&less) & wanted != 0 {
			script = less;
			at = 0;
		} else {
			at += step;
		}
	}
	script
}

/// Runs `count` scripts, or a tenth of them in a debug build, which is much slower.
fn hold(name: &str, count: u64, longest: usize, step: usize, faults: fn(&[u8]) -> u64) {
	let default = if cfg!(debug_assertions) { count / 10 } else { count };
	let count = std::env::var("ROUTE_CASES").map_or(default, |it| it.parse().expect("a number"));
	for seed in 0..count {
		let mut random = Random(seed);
		let length = random.next() as usize % longest;
		let script: Vec<u8> = (0..length * step).map(|_| random.next() as u8).collect();
		if faults(&script) != 0 {
			let script = shortest(script, step, faults);
			let hex: String = script.iter().map(|it| format!("{it:02x}")).collect();
			panic!("{name} {hex}, of seed {seed}: faults {}", faults(&script));
		}
	}
}

#[test]
fn routes_hold() {
	hold("route_cases", 3000, 64, 2, route_cases::route_faults);
}

#[test]
fn health_holds() {
	hold("health_cases", 600, 24, 1, route_cases::health_faults);
}

#[test]
fn near_holds() {
	hold("near_faults", 20000, 60, 3, route_cases::near_faults);
}

#[test]
fn mesh_holds() {
	hold("mesh_faults", 20000, 60, 2, route_cases::mesh_faults);
}

#[test]
fn own_holds() {
	hold("own_faults", 20000, 40, 2, route_cases::own_faults);
}

#[test]
fn exclusions_hold() {
	hold("exclusion_faults", 5000, 32, 2, route_cases::exclusion_faults);
}

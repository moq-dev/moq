//! The Rattle port of these encodings, error codes and times (`rattle/moq_coding`) against the Rust that ships.
//!
//! `rattle/parity` has a script of steps, and what the port answers to each case, as Rattle's interpreter ran it. This test
//! compiles the same script as Rust over this crate, which has to answer the same.

/// What the scripts of the route layer need too.
mod api {
	pub use kixel_net::{Identity, Path};
}
mod codec;
#[path = "../../../../rattle/parity/src/coding.rt"]
#[rustfmt::skip]
mod coding;
#[path = "../../../../rattle/parity/src/script.rt"]
#[rustfmt::skip]
#[expect(dead_code, reason = "other scripts use the rest")]
mod script;

#[test]
fn codecs_agree() {
	let mut count = 0;
	for line in include_str!("../../../../rattle/parity/mir/cases.txt").lines() {
		let mut fields = line.split(' ');
		if fields.next() != Some("coding_cases") {
			continue;
		}
		let (Some(input), Some(answer)) = (fields.next(), fields.next()) else {
			panic!("not a case: {line}");
		};
		let bytes: Vec<u8> = (0..input.len())
			.step_by(2)
			.map(|at| u8::from_str_radix(&input[at..at + 2], 16).unwrap())
			.collect();
		let hash = coding::run(&bytes)
			.iter()
			.fold(1u64, |hash, it| hash.wrapping_mul(31).wrapping_add(u64::from(*it)));
		assert_eq!(hash.to_string(), answer, "{input}");
		count += 1;
	}
	assert!(count > 20, "only {count} cases");
}

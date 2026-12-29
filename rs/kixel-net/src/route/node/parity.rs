//! The Rattle port of this route layer (`rattle/kixel_{route,relay,node}`) against the Rust that ships.
//!
//! `rattle/parity` has scripts of steps, and what the port answers to each case, as Rattle's interpreter ran it. These tests
//! compile the same scripts as Rust over this crate, which has to answer the same.

/// Rattle derives `Drop` here.
macro_rules! dropped {
	($it:item) => {
		$it
	};
}

mod api;
#[path = "../../../../../rattle/parity/src/drain.rt"]
#[rustfmt::skip]
mod drain;
#[path = "../../../../../rattle/parity/src/hub.rt"]
#[rustfmt::skip]
mod hub;
#[path = "../../../../../rattle/parity/src/mesh.rt"]
#[rustfmt::skip]
mod mesh;
#[path = "../../../../../rattle/parity/src/script.rt"]
#[rustfmt::skip]
mod script;
#[path = "../../../../../rattle/parity/src/show.rt"]
#[rustfmt::skip]
mod show;
#[path = "../../../../../rattle/parity/src/tree.rt"]
#[rustfmt::skip]
mod tree;

/// Runs every case of `function`, and compares what `run` gives with the interpreter's answer.
fn agrees(function: &str, run: fn(&[u8]) -> Vec<u8>) {
	let mut count = 0;
	for line in include_str!("../../../../../rattle/parity/mir/cases.txt").lines() {
		let mut fields = line.split(' ');
		if fields.next() != Some(function) {
			continue;
		}
		let (Some(input), Some(answer)) = (fields.next(), fields.next()) else {
			panic!("not a case: {line}");
		};
		let bytes: Vec<u8> = (0..input.len())
			.step_by(2)
			.map(|at| u8::from_str_radix(&input[at..at + 2], 16).unwrap())
			.collect();
		let hash = run(&bytes)
			.iter()
			.fold(1u64, |hash, it| hash.wrapping_mul(31).wrapping_add(u64::from(*it)));
		assert_eq!(hash.to_string(), answer, "{function} {input}");
		count += 1;
	}
	assert!(count > 20, "only {count} cases of {function}");
}

#[test]
fn routers_agree() {
	agrees("mesh_cases", mesh::run);
}

#[test]
fn nodes_agree() {
	agrees("hub_cases", hub::run);
}

#[test]
fn requests_agree() {
	agrees("request_cases", hub::requests);
}

#[test]
fn goaways_agree() {
	agrees("drain_cases", drain::run);
}

#[test]
fn prefixes_agree() {
	agrees("tree_cases", tree::run);
}

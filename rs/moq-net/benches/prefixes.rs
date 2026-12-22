//! What a peer's grant costs to read: collecting the prefixes an `AUTH_OK` carries, and
//! comparing them with the previous grant, swept over encoded size up to a whole message.
//! Then what placing one beneath a root costs, swept over the root's length and the number of
//! prefixes: neither should multiply the other until the members are read out.
//!
//! Run with `cargo bench -p moq-net --bench prefixes`.

use std::fmt;

use moq_net::{Prefix, Prefixes};
use swole::bench;

// Prefixes reduce in one sort and one sweep, so every row should grow as n log n.
const BYTES: [usize; 3] = [4096, 16384, MAX_MESSAGE];

/// A grant filling `bytes` encoded, reduced, and the previous grant it is compared with.
struct Grant {
	message: Vec<Prefix>,
	reduced: Prefixes,
	previous: Prefixes,
}

fn setup(bytes: usize) -> Grant {
	let (message, previous) = grant(bytes);
	let size = wire(&message);
	assert!(
		size <= bytes && size * 16 > bytes * 15,
		"prefixes fill {size} of {bytes} bytes"
	);
	let message: Vec<Prefix> = message.iter().map(|text| text.parse().unwrap()).collect();
	let reduced: Prefixes = message.iter().cloned().collect();
	assert_eq!(reduced.len(), message.len(), "members are disjoint");
	assert!(previous.covers(&reduced));
	Grant {
		message,
		reduced,
		previous,
	}
}

/// The encoded size of the grant filling `bytes`.
fn size(bytes: usize) -> usize {
	wire(&grant(bytes).0)
}

#[bench(args = BYTES, setup = setup, bytes = size)]
fn collect(grant: &Grant) -> usize {
	grant.message.iter().cloned().collect::<Prefixes>().len()
}

#[bench(args = BYTES, setup = setup, bytes = size)]
fn covers(grant: &Grant) -> bool {
	grant.previous.covers(&grant.reduced)
}

#[bench(args = BYTES, setup = setup, bytes = size)]
fn intersect(grant: &Grant) -> usize {
	grant.previous.intersect(&grant.reduced).len()
}

/// A root's length in bytes and how many prefixes go beneath it.
#[derive(Clone, Copy)]
struct Shape {
	root: usize,
	prefixes: usize,
}

impl fmt::Display for Shape {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(f, "root{}x{}", self.root, self.prefixes)
	}
}

const SHAPES: [Shape; 9] = {
	let (roots, counts) = ([16, 256, 4000], [1, 64, 4096]);
	let mut shapes = [Shape { root: 0, prefixes: 0 }; 9];
	let mut i = 0;
	while i < shapes.len() {
		shapes[i] = Shape {
			root: roots[i / 3],
			prefixes: counts[i % 3],
		};
		i += 1;
	}
	shapes
};

/// A grant and the root it goes beneath, with the set it is checked against once there.
struct Rooting {
	root: String,
	members: Prefixes,
	/// What the root's parent grants: everything beneath it.
	parent: Prefixes,
}

fn rooting(shape: Shape) -> Rooting {
	// Eight segments, whatever the length, so only the bytes vary.
	let segment = "r".repeat(shape.root / 8 - 1);
	let root = [segment.as_str(); 8].join("/");
	let members: Prefixes = (0..shape.prefixes)
		.map(|index| format!("{index:05}/cam").parse::<Prefix>().unwrap())
		.collect();
	assert_eq!(members.len(), shape.prefixes);
	let parent: Prefix = root.rsplit_once('/').unwrap().0.parse().unwrap();
	Rooting {
		root,
		members,
		parent: parent.into(),
	}
}

/// Place a grant beneath its root.
#[bench(args = SHAPES, setup = rooting)]
fn rooted(grant: &Rooting) -> usize {
	grant.members.rooted(&grant.root).unwrap().len()
}

/// Whether a key's scope allows a token's grant: both beneath their roots, then compared.
#[bench(args = SHAPES, setup = rooting)]
fn rooted_covers(grant: &Rooting) -> bool {
	let scope = grant.members.rooted(&grant.root).unwrap();
	scope.covers(&grant.members.rooted(&grant.root).unwrap())
}

/// Narrow an origin's scope to a grant, then name what is left from the root, as a session does.
#[bench(args = SHAPES, setup = rooting)]
fn rooted_scope(grant: &Rooting) -> usize {
	let scope = grant.parent.intersect(&grant.members.rooted(&grant.root).unwrap());
	scope.rebase(&grant.root).len()
}

/// Place a grant beneath its root and read every member out in full.
#[bench(args = SHAPES, setup = rooting)]
fn rooted_read(grant: &Rooting) -> usize {
	let rooted = grant.members.rooted(&grant.root).unwrap();
	rooted.iter().map(|member| member.as_str().len()).sum()
}

/// Distinct members two segments beneath a shared parent, filling at most `bytes` encoded
/// and given in reverse order so collecting sorts them, with a previous grant of their
/// parents.
fn grant(bytes: usize) -> (Vec<String>, Prefixes) {
	let (mut texts, mut parents) = (Vec::new(), Vec::new());
	let mut size = 0;
	for index in 0.. {
		let parent = format!("room/{index:05}");
		let text = format!("{parent}/cam");
		size += varint(text.len()) + text.len();
		if varint(texts.len() + 1) + size > bytes {
			break;
		}
		texts.push(text);
		parents.push(parent.parse::<Prefix>().unwrap());
	}
	texts.reverse();
	(texts, parents.into_iter().collect())
}

/// The largest moq-lite control message, and so the largest `AUTH_OK`.
const MAX_MESSAGE: usize = u16::MAX as usize;

/// A QUIC varint's size, as `AUTH_OK` writes counts and lengths.
fn varint(value: usize) -> usize {
	match value {
		0..64 => 1,
		64..16384 => 2,
		_ => 4,
	}
}

/// The encoded size of a list of prefixes: a count, then each length and its bytes.
fn wire(texts: &[String]) -> usize {
	varint(texts.len()) + texts.iter().map(|text| varint(text.len()) + text.len()).sum::<usize>()
}

fn main() {
	swole::main();
}

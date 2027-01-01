//! Relays that are linked in a circle, so that each broadcast has two ways to all of them.

mod net;

use std::collections::BTreeMap;

use moq_host::{Got, Out, Since};
use net::{KIXEL, Net, few, moqt};

/// What is between each relay and the next one.
const RINGS: &[&[u64]] = if cfg!(miri) {
	&[&[KIXEL, 8, 7]]
} else {
	&[
		&[7, 7, 7],
		&[8, 8, 8],
		&[KIXEL, KIXEL, KIXEL],
		&[KIXEL, 8, 7],
		&[7, KIXEL, KIXEL, 8],
		&[8, KIXEL, 8, KIXEL, 7],
	]
};

/// The version of the publisher and of the viewers.
const ENDS: &[u64] = if cfg!(miri) { &[moqt(18)] } else { &[7, 8, KIXEL, moqt(18), moqt(23)] };

/// Each payload is of its group alone, and nothing else that is on the wire.
fn payload(key: u64) -> Vec<u8> {
	vec![0xa0 + key as u8; 16]
}

struct Ring {
	net: Net,
	size: usize,
	/// The sessions between the relays.
	links: Vec<u64>,
	/// Whoever views is at this node.
	viewers: Vec<(usize, (u32, usize))>,
	had: Vec<Vec<u64>>,
}

impl Ring {
	/// The relays come first, and then the publisher and one viewer for each relay.
	fn new(between: &[u64], end: u64) -> Self {
		let size = between.len();
		let mut net = Net::new(size * 2 + 1);
		let links = between.iter().enumerate();
		let links: Vec<_> = links.map(|(at, version)| net.link(at, (at + 1) % size, *version, true)).collect();
		for conn in &links {
			net.tapped.insert(*conn, Vec::new());
		}
		net.link(size, 0, end, false);
		for at in 0..size {
			net.link(size + 1 + at, at, end, false);
		}
		Self { net, size, links, viewers: Vec::new(), had: vec![Vec::new(); size] }
	}

	fn view(&mut self) {
		for at in 0..self.size {
			let node = self.size + 1 + at;
			let reader = self.net.nodes[node].subscribe_from("room", "video", Since::Latest, moq_host::End::None);
			self.viewers.push((node, reader));
		}
		self.net.run();
	}

	fn read(&mut self) {
		for ((node, reader), had) in self.viewers.iter().zip(&mut self.had) {
			loop {
				match self.net.nodes[*node].poll(*reader) {
					Got::Group { key, .. } => {
						let frames = self.net.nodes[*node].frames(*reader, key);
						assert_eq!(frames, (vec![payload(key)], true));
						had.push(key);
					}
					Got::Pending => break,
					Got::Dropped { .. } | Got::Again => {}
					got => panic!("{got:?}"),
				}
			}
		}
		self.net.run();
	}

	/// How often each link carried each of these groups, both ways.
	fn carried(&self, keys: std::ops::Range<u64>) -> Vec<Vec<usize>> {
		let count = |conn: &u64| {
			let mut came: BTreeMap<_, Vec<u8>> = BTreeMap::new();
			for (node, out) in &self.net.tapped[conn] {
				if let Out::Write { stream, bytes } = out {
					came.entry((*node, *stream)).or_default().extend(bytes);
				}
			}
			let count = |what: &[u8]| came.values().map(|it| it.windows(what.len()).filter(|it| *it == what).count()).sum();
			keys.clone().map(|key| count(&payload(key))).collect()
		};
		self.links.iter().map(count).collect()
	}
}

/// It comes to rest, everybody has all of it, and no link carries a group more than once.
#[test]
#[cfg_attr(miri, ignore = "the other one goes the same way")]
fn a_ring_carries_each_group_once() {
	for between in RINGS {
		for end in ENDS {
			let mut ring = Ring::new(between, *end);
			let track = ring.net.nodes[ring.size].publish("room", "cam", "video");
			ring.net.run();
			ring.view();
			for key in 0..4 {
				ring.net.nodes[ring.size].write(track, key, &[&payload(key)]);
				ring.net.run();
				ring.read();
			}
			for had in &ring.had {
				assert_eq!(*had, [0, 1, 2, 3], "{between:?} for {end}");
			}
			let carried = ring.carried(0..4);
			assert!(carried.iter().flatten().all(|count| *count <= 1), "{between:?} for {end}: {carried:?}");
			// All but one of them have to carry it, and one more is of no use.
			for key in 0..4 {
				let count: usize = carried.iter().map(|it| it[key]).sum();
				assert_eq!(count, between.len() - 1, "{between:?} for {end}: {carried:?}");
			}
			// Nobody has a way any more, and nobody is left to ask in a circle.
			ring.net.nodes[ring.size].finish(track, Some(3));
			for _ in 0..8 {
				ring.net.wait(1_000_000_000);
			}
			for (at, node) in ring.net.nodes.iter_mut().enumerate() {
				assert!(node.close(), "node {at} leaks");
			}
		}
	}
}

/// Everybody goes on when a link goes, though the others have to turn round.
#[test]
fn a_ring_goes_on_without_a_link() {
	for between in RINGS {
		for cut in few(0..between.len()) {
			let mut ring = Ring::new(between, 7);
			let track = ring.net.nodes[ring.size].publish("room", "cam", "video");
			ring.net.run();
			ring.view();
			for key in 0..6 {
				if key == 3 {
					let conn = ring.links[cut];
					ring.net.cut(conn);
				}
				ring.net.nodes[ring.size].write(track, key, &[&payload(key)]);
				ring.net.run();
				ring.read();
			}
			for had in &ring.had {
				assert_eq!(*had, [0, 1, 2, 3, 4, 5], "{between:?} without {cut}");
			}
			// A relay whose peer turned first asks for that one apart from itself, and never for more than that.
			let carried = ring.carried(3..6);
			assert!(carried.iter().flatten().all(|count| *count <= 2), "{between:?} without {cut}: {carried:?}");
			assert_eq!(carried[cut], [0; 3]);
			ring.net.nodes[ring.size].finish(track, Some(5));
			for _ in 0..8 {
				ring.net.wait(1_000_000_000);
			}
			for (at, node) in ring.net.nodes.iter_mut().enumerate() {
				assert!(node.close(), "node {at} leaks");
			}
		}
	}
}

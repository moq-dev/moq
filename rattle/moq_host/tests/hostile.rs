//! Peers that send anything at all. A session closes for that at most, and whoever else is there never notices.

mod net;

use moq_host::{End, Got, Since};
use net::raw::leb;
use net::{KIXEL, Net, Random, few, moqt};

/// A publisher and a viewer of moq-lite-07 with a relay between them, and a session of that with whoever is hostile.
struct Scene {
	net: Net,
	track: u32,
	reader: (u32, usize),
	key: u64,
	hostile: u64,
}

impl Scene {
	fn new(version: u64, is_relay: bool) -> Self {
		let mut net = Net::new(4);
		net.link(0, 1, 7, false);
		net.link(2, 1, 7, false);
		let hostile = net.link(3, 1, version, is_relay);
		let track = net.nodes[0].publish("room", "cam", "video");
		net.run();
		let reader = net.nodes[2].subscribe("room", "video");
		net.run();
		Self { net, track, reader, key: 0, hostile }
	}

	/// The others go on as ever.
	fn check(&mut self) {
		self.net.nodes[0].write(self.track, self.key, &[b"one", b"two"]);
		self.net.run();
		loop {
			match self.net.nodes[2].poll(self.reader) {
				Got::Group { key, .. } if key == self.key => break,
				Got::Dropped { .. } | Got::Again => {}
				got => panic!("{got:?}, not group {}", self.key),
			}
		}
		assert_eq!(self.net.nodes[2].frames(self.reader, self.key), (vec![b"one".to_vec(), b"two".to_vec()], true));
		self.net.run();
		self.key += 10;
	}

	/// Whatever it did leaves nothing behind.
	fn close(mut self) {
		self.check();
		self.net.cut(self.hostile);
		self.check();
		for (at, node) in self.net.nodes.iter_mut().enumerate() {
			assert!(node.close(), "node {at} leaks");
		}
	}
}

fn seeds(count: u64) -> std::ops::Range<u64> {
	0..if cfg!(miri) { count / 50 } else { count }
}

fn bytes(random: &mut Random) -> Vec<u8> {
	let len = 1 + random.below(24);
	// Small numbers are types, lengths and names of what is there.
	(0..len).map(|_| if random.below(4) == 0 { random.below(256) } else { random.below(48) } as u8).collect()
}

/// Bytes that are no protocol, on any stream.
fn any_talk(versions: &[u64]) {
	for version in few(versions) {
		for seed in seeds(60) {
			let mut random = Random::new(seed);
			let mut scene = Scene::new(*version, false);
			for _ in 0..40 {
				let stream = random.below(6) * 4 + if random.below(2) == 0 { 100 } else { 102 };
				match random.below(12) {
					0 => scene.net.inject_end(1, scene.hostile, stream),
					1 => {
						let code = random.below(64);
						scene.net.inject_code(1, scene.hostile, stream, code);
					}
					_ => {
						let bytes = bytes(&mut random);
						scene.net.inject(1, scene.hostile, stream, &bytes);
					}
				}
				if random.below(4) == 0 {
					scene.net.run();
				}
			}
			scene.net.run();
			scene.net.wait(1_000_000_000);
			scene.close();
		}
	}
}

/// A peer that means well, whose bytes come bent, both as a publisher and as a viewer.
fn any_bend(versions: &[u64]) {
	for version in few(versions) {
		for seed in seeds(60) {
			let mut scene = Scene::new(*version, seed % 3 == 0 && *version != moqt(18));
			// So that it gets somewhere first.
			let mut random = Random::new(seed);
			let one_of = 1 + random.below(40);
			scene.net.bent = Some((scene.hostile, 1, one_of, random));
			let own = scene.net.nodes[3].publish("hall", "own", "video");
			scene.net.run();
			// Even what there is may have come bent.
			let mut readers = Vec::new();
			for (at, path) in [(2, "hall"), (3, "room")] {
				if scene.net.nodes[at].origin.latest_number(path, "video").is_some() {
					readers.push((at, scene.net.nodes[at].subscribe_from(path, "video", Since::Oldest, End::None)));
				}
			}
			for key in 0..if cfg!(miri) { 2 } else { 4 } {
				scene.net.nodes[3].write(own, key * 10, &[b"one", b"two"]);
				scene.net.run();
				scene.check();
				scene.net.wait(500_000_000);
				for (at, reader) in readers.iter().copied() {
					for _ in 0..64 {
						match scene.net.nodes[at].poll(reader) {
							Got::Group { key, .. } => {
								scene.net.nodes[at].frames(reader, key);
							}
							Got::Pending | Got::Finished | Got::Failed => break,
							Got::Dropped { .. } | Got::Again => {}
						}
					}
				}
				scene.net.run();
			}
			scene.net.nodes[3].finish(own, None);
			scene.net.run();
			scene.net.bent = None;
			scene.close();
		}
	}
}

/// Each has a test of its own, so that they run at once.
macro_rules! versions {
	($($(#[$attr:meta])? $name:ident: $versions:expr,)*) => {
		$($(#[$attr])? mod $name {
			use super::*;

			#[test]
			fn anything_at_all() {
				any_talk(&$versions);
			}

			#[test]
			fn bent_talk() {
				any_bend(&$versions);
			}
		})*
	};
}

versions! {
	#[cfg(not(miri))] lite_oldest: [1, 2, 3],
	lite_older: [4, 5, 6],
	#[cfg(not(miri))] lite_07: [7],
	lite_08: [8],
	#[cfg(not(miri))] kixel: [KIXEL],
	draft_18: [moqt(18)],
	#[cfg(not(miri))] draft_20: [moqt(20)],
	#[cfg(not(miri))] draft_22: [moqt(22)],
	#[cfg(not(miri))] draft_23: [moqt(23)],
}

/// Someone who asks again and again, and wants none of it once it has begun, or asks for all of it at once.
#[test]
#[cfg_attr(miri, ignore = "others reach its code")]
fn a_flood_of_requests() {
	for version in few([8, KIXEL]) {
		for is_cancelled in [false, true] {
			let mut scene = Scene::new(version, false);
			let kind = if version == KIXEL { 34 } else { 2 };
			for id in 0..if cfg!(miri) { 8 } else { 500 } {
				let mut body = leb(id);
				body.extend(b"\x04room\x03cam\x00\x05video\x00\x00\x00\x04\x00\x00");
				let stream = 100 + id * 4;
				scene.net.inject(1, scene.hostile, stream, &[&[kind, body.len() as u8][..], &body].concat());
				if is_cancelled {
					scene.net.run();
					scene.net.inject_reset(1, scene.hostile, stream);
				}
			}
			scene.net.run();
			// One subscription does for all of them.
			assert!(scene.net.nodes[0].requests(scene.track) <= 1);
			scene.check();
			scene.close();
		}
	}
}

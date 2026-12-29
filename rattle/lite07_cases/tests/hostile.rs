//! Peers that send anything at all: the relay never panics, closes no session but theirs, and holds nothing in the end.

use std::collections::BTreeMap;

use lite07_cases::{Op, Out, Reply, World};

struct Random(u64);

impl Random {
	fn next(&mut self) -> u64 {
		self.0 ^= self.0 << 13;
		self.0 ^= self.0 >> 7;
		self.0 ^= self.0 << 17;
		self.0
	}

	fn below(&mut self, end: u64) -> u64 {
		self.next() % end
	}
}

/// What two relays say to each other, some of it bent on the way.
struct Pair {
	worlds: [World; 2],
	/// For each side, what the other one calls the streams that it knows.
	numbers: [BTreeMap<u64, u64>; 2],
	opened: [[u64; 2]; 2],
	open: [bool; 2],
	random: Random,
	/// One of so many writes is bent.
	bend: u64,
}

impl Pair {
	fn new(seed: u64, bend: u64, version: u64) -> Self {
		let mut worlds = [World::new(1, 1 << 20, 7), World::new(2, 1 << 20, 8)];
		let mut random = Random(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
		for (at, world) in worlds.iter_mut().enumerate() {
			world.take(Op::Allow { token: vec![1], publish: String::new(), subscribe: String::new() });
			let is_relay = version == 7 && random.below(2) == 0;
			let op = Op::Connect { versions: vec![version], is_relay, is_client: at == 0, cost: 1 };
			assert_eq!(world.take(op), Reply::Conn(0));
		}
		Self { worlds, numbers: Default::default(), opened: Default::default(), open: [true; 2], random, bend }
	}

	fn bent(&mut self, mut bytes: Vec<u8>) -> Vec<u8> {
		if self.random.below(self.bend) != 0 || bytes.is_empty() {
			return bytes;
		}
		let at = self.random.below(bytes.len() as u64) as usize;
		match self.random.below(4) {
			0 => bytes[at] = self.random.next() as u8,
			1 => bytes[at] ^= 1 << self.random.below(8),
			2 => bytes.truncate(at),
			_ => bytes.insert(at, self.random.next() as u8),
		}
		bytes
	}

	/// Carries what one side has to say to the other.
	fn carry(&mut self, from: usize) -> bool {
		let to = 1 - from;
		let mut busy = false;
		while let Reply::Out(Some(out)) = self.worlds[from].take(Op::Next { conn: 0 }) {
			busy = true;
			match out {
				Out::Open { stream } => {
					let is_uni = stream & 2 != 0;
					let count = &mut self.opened[from][is_uni as usize];
					let theirs = *count * 4 + 1 + if is_uni { 2 } else { 0 };
					*count += 1;
					self.numbers[from].insert(stream, theirs);
					self.numbers[to].insert(theirs, stream);
				}
				Out::Write { stream, bytes } => {
					self.worlds[from].take(Op::Wrote { conn: 0, stream, len: bytes.len() as u64 });
					let bytes = self.bent(bytes);
					if let Some(&stream) = self.numbers[from].get(&stream) {
						self.worlds[to].take(Op::Recv { conn: 0, stream, bytes, is_end: false });
					}
				}
				Out::Inflate { .. } => panic!("nothing here is compressed"),
				Out::Fin { stream } => {
					if let Some(&stream) = self.numbers[from].get(&stream) {
						self.worlds[to].take(Op::Recv { conn: 0, stream, bytes: Vec::new(), is_end: true });
					}
				}
				Out::Reset { stream, .. } => {
					if let Some(&stream) = self.numbers[from].get(&stream) {
						self.worlds[to].take(Op::Reset { conn: 0, stream });
					}
				}
				Out::Stop { stream, .. } => {
					if let Some(&stream) = self.numbers[from].get(&stream) {
						self.worlds[to].take(Op::Stopped { conn: 0, stream });
					}
				}
				Out::Datagram { bytes, .. } => {
					let bytes = self.bent(bytes);
					self.worlds[to].take(Op::Datagram { conn: 0, bytes });
				}
				Out::Tune { .. } => {}
				Out::Close { .. } => {
					for (world, open) in self.worlds.iter_mut().zip(&mut self.open) {
						world.take(Op::Leave { conn: 0 });
						*open = false;
					}
				}
			}
		}
		busy
	}

	fn settle(&mut self) {
		for _ in 0..200 {
			let near = self.carry(0);
			if !self.carry(1) && !near {
				return;
			}
		}
	}

	fn close(mut self) {
		for world in &mut self.worlds {
			assert!(world.close());
			assert!(!world.close());
		}
	}
}

/// Streams that open with what a real one would, and go on with anything.
fn garbage(random: &mut Random) -> Vec<u8> {
	let mut bytes = Vec::new();
	bytes.push(random.below(10) as u8);
	for _ in 0..random.below(12) {
		match random.below(4) {
			0 => bytes.push(random.next() as u8),
			1 => {
				// A message of some size, which mostly has as much.
				let size = random.below(24);
				bytes.push(random.below(8) as u8);
				bytes.push(size as u8);
				for _ in 0..size.saturating_sub(random.below(9) / 8) {
					let any = random.below(6);
					bytes.push(if any == 0 { random.next() as u8 } else { any as u8 });
				}
			}
			2 => bytes.extend_from_slice(b"\x03cam"),
			_ => bytes.push(random.below(3) as u8),
		}
	}
	bytes
}

/// The offer of a client of moq-lite-01 or -02, or the answer to one.
fn hello(version: u64, is_answer: bool) -> Vec<u8> {
	let name = [0xc0, 0, 0, 0, 0xff, 0x0d, 0xad, version as u8];
	let mut bytes = if is_answer { vec![0x21, 0, 9] } else { vec![0x20, 0, 10, 1] };
	bytes.extend(name);
	bytes.push(0);
	bytes
}

const SEEDS: u64 = if cfg!(miri) { 3 } else { 2000 };

fn flood(version: u64) {
	for seed in 1..=SEEDS {
		let mut random = Random(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
		let mut world = World::new(1, 1 << 16, seed);
		let is_relay = version == 7 && seed % 2 == 0;
		let conn = |reply| match reply {
			Reply::Conn(conn) => conn,
			other => panic!("{other:?}"),
		};
		let bystander = conn(world.take(Op::Connect { versions: vec![version], is_relay: false, is_client: false, cost: 1 }));
		let hostile = conn(world.take(Op::Connect { versions: vec![version], is_relay, is_client: seed % 3 == 0, cost: 1 }));
		for turn in 0..40 {
			let is_uni = random.below(2) == 1;
			let mut stream = random.below(12) * 4 + 1 + if is_uni { 2 } else { 0 };
			if turn == 0 {
				stream = match version {
					5.. => 3,
					_ => (seed % 3 != 0) as u64,
				};
			}
			// Some begin with a good handshake.
			let bytes = match turn {
				0 if version >= 5 && seed % 4 < 3 => vec![1, 1, 0],
				0 if version <= 2 && seed % 4 < 3 => hello(version, seed % 3 == 0),
				_ => garbage(&mut random),
			};
			let op = match random.below(13) {
				0 => Op::Reset { conn: hostile, stream },
				1 => Op::Stopped { conn: hostile, stream: random.below(24) },
				2 => Op::Wrote { conn: hostile, stream: random.below(24), len: random.next() },
				3 => Op::Advance(random.below(20_000)),
				4 => Op::Recv { conn: hostile, stream, bytes, is_end: true },
				5 => Op::Datagram { conn: hostile, bytes },
				_ => Op::Recv { conn: hostile, stream, bytes, is_end: false },
			};
			world.take(op);
			for conn in [bystander, hostile] {
				while let Reply::Out(Some(out)) = world.take(Op::Next { conn }) {
					if let Out::Close { .. } = out {
						assert_eq!(conn, hostile, "seed {seed}");
					}
				}
			}
		}
		let Reply::Usage { cached, .. } = world.take(Op::Usage) else { panic!() };
		assert!(cached <= 1 << 16);
		assert!(world.close(), "seed {seed}");
	}
}

#[test]
fn anything_at_all_seven() {
	flood(7);
}

#[test]
fn anything_at_all_six() {
	flood(6);
}

#[test]
fn anything_at_all_five() {
	flood(5);
}

#[test]
fn anything_at_all_older() {
	for version in 1..=4 {
		flood(version);
	}
}

fn bent_talk(version: u64) {
	for seed in 1..=SEEDS / 2 {
		let mut pair = Pair::new(seed, 6, version);
		for turn in 0..20 {
			pair.settle();
			let at = pair.random.below(2) as usize;
			pair.worlds[at].take(match turn % 4 {
				0 => Op::Present { conn: 0, token: vec![pair.random.below(3) as u8] },
				1 => Op::Advance(pair.random.below(3000)),
				2 if turn > 15 => Op::Goaway { conn: 0, uri: "https://b.example".into() },
				_ => Op::Usage,
			});
		}
		pair.settle();
		pair.close();
	}
}

#[test]
fn bent_talk_seven() {
	bent_talk(7);
}

#[test]
fn bent_talk_older() {
	for version in 1..=6 {
		bent_talk(version);
	}
}

/// Takes what the relay has to say, which is whether it closed the session.
fn is_closed(world: &mut World, conn: u64) -> bool {
	let mut is_closed = false;
	while let Reply::Out(Some(out)) = world.take(Op::Next { conn }) {
		if let Out::Write { stream, bytes } = &out {
			world.take(Op::Wrote { conn, stream: *stream, len: bytes.len() as u64 });
		}
		is_closed |= matches!(out, Out::Close { .. });
	}
	is_closed
}

/// A relay's world with one session of moq-lite-07, whose peer said what it is.
fn seven() -> (World, u64) {
	let mut world = World::new(1, 1 << 16, 7);
	let op = Op::Connect { versions: vec![7], is_relay: false, is_client: false, cost: 1 };
	let Reply::Conn(conn) = world.take(op) else { panic!() };
	world.take(Op::Recv { conn, stream: 3, bytes: vec![1, 1, 0], is_end: true });
	assert!(!is_closed(&mut world, conn));
	(world, conn)
}

/// An ANNOUNCE_REQUEST that adds a prefix of 100 bytes, and removes another one by its number.
fn request(number: u64, remove: Option<u64>) -> Vec<u8> {
	let varint = |value: u64| if value < 0x80 { vec![value as u8] } else { vec![0x80 | (value >> 8) as u8, value as u8] };
	let mut body = vec![0];
	match remove {
		Some(remove) => {
			body.push(1);
			body.extend(varint(remove));
		}
		None => body.push(0),
	}
	body.extend([1, 100]);
	body.extend(format!("{number:0100}").bytes());
	body.push(0);
	[vec![5], varint(body.len() as u64), body].concat()
}

/// All prefixes that a peer asks for at once have to fit in one message, however many it takes to ask.
#[test]
#[cfg_attr(miri, ignore = "over 1000 messages, each longer than the one before")]
fn prefixes_are_bounded() {
	for is_replaced in [false, true] {
		let (mut world, conn) = seven();
		world.take(Op::Recv { conn, stream: 7, bytes: vec![3], is_end: false });
		let closed = (0..2000u64).find(|&number| {
			let remove = number.checked_sub(1).filter(|_| is_replaced);
			world.take(Op::Recv { conn, stream: 7, bytes: request(number, remove), is_end: false });
			is_closed(&mut world, conn)
		});
		match closed {
			Some(number) => assert!(!is_replaced && (600..=655).contains(&number), "{number}"),
			None => assert!(is_replaced),
		}
		assert!(world.close());
	}
}

/// A busy relay has many streams open, and none of them costs it the session.
#[test]
fn many_streams_are_fine() {
	let (mut world, conn) = seven();
	for number in 0..if cfg!(miri) { 100 } else { 20_000 } {
		// A TRACK whose rest is yet to come.
		world.take(Op::Recv { conn, stream: number * 4 + 1, bytes: vec![6, 20, 3], is_end: false });
		assert!(!is_closed(&mut world, conn), "{number}");
	}
	assert!(world.close());
}

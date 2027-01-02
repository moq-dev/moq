//! Peers that send anything at all: the relay never panics, closes no session but theirs, and holds nothing in the end.

use std::collections::BTreeMap;

use lite07_cases::{
	Op, Out, Reply, World, feed_bounded_below_live_key_check, feed_position_end_check,
	serve_ended_missing_last_group_check,
};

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
				Out::Inflate { .. } | Out::Prime { .. } => panic!("nothing here is compressed"),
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

/// Disjoint drops strictly below `live_key` keep `Feed::told` bounded at `MAX_TOLD` (1024) without harming live delivery.
#[test]
fn feed_told_is_bounded_below_live_key() {
	assert!(feed_bounded_below_live_key_check());
}

/// Failover onto a finished peer with `Start::Position { group: floor, .. }` completes cleanly on `Response::Start(None)` + `Response::End`
/// when `floor >= end`, does not prematurely finish when `floor < end` without coverage, completes on explicit `Drop` or
/// live-edge-only `start: Some(group)`, and rejects `(Edge::Unknown, None)` as a protocol violation.
#[test]
fn feed_position_floor_completes_finished_track() {
	assert!(feed_position_end_check());
}

/// `Serving::settle` emits `Response::Start { start: Some(100) }` + `Response::Drop(100..101)` + `Response::End(101)`
/// rather than an uncovered `start: None` when an ended track's final group is absent from `LiveTrack`.
#[test]
fn serve_ended_missing_last_group_covers_with_drop() {
	assert!(serve_ended_missing_last_group_check());
}

/// Hostile TRACKS (0x8) requests and answers close only the hostile session and leak nothing.
#[test]
fn hostile_tracks_stream_is_bounded_and_isolated() {
	// Helper: authenticate a moq-lite-07 peer on `world` with a token.
	fn ready_peer(world: &mut World, setup: &[u8], token: &[u8]) -> (u64, u64) {
		let Reply::Conn(conn) =
			world.take(Op::Connect { versions: vec![7], is_relay: false, is_client: false, cost: 1 })
		else {
			panic!()
		};
		// Peer SETUP on uni stream 3.
		world.take(Op::Recv { conn, stream: 3, bytes: setup.to_vec(), is_end: true });
		// Drain relay outputs and answer the relay's AUTH stream (stream 0) with AUTH_OK for all prefixes.
		let mut relay_auth = None;
		while let Reply::Out(Some(out)) = world.take(Op::Next { conn }) {
			if let Out::Open { stream } = out {
				if stream % 4 == 0 && relay_auth.is_none() {
					relay_auth = Some(stream);
				}
			}
			if let Out::Write { stream, bytes } = out {
				world.take(Op::Wrote { conn, stream, len: bytes.len() as u64 });
			}
		}
		if let Some(stream) = relay_auth {
			world.take(Op::Recv { conn, stream, bytes: vec![0, 5, 1, 0, 1, 0, 0], is_end: false });
		}
		// Peer presents `token` on bidi stream 1 (type 7 = Auth).
		let mut auth = vec![7, (token.len() + 1) as u8, token.len() as u8];
		auth.extend_from_slice(token);
		world.take(Op::Recv { conn, stream: 1, bytes: auth, is_end: false });
		assert!(!is_closed(world, conn));
		(conn, 1)
	}

	// 1) Extra bytes after a TRACKS request close only the hostile session.
	{
		let mut world = World::new(1, 1 << 16, 7);
		let (bystander, _) = ready_peer(&mut world, &[1, 1, 0], &[]);
		let (hostile, _) = ready_peer(&mut world, &[1, 1, 0], &[]);
		// TRACKS (0x8) for path "cam" followed by an extra trailing byte (0x00).
		let bytes = vec![8, 7, 3, b'c', b'a', b'm', 0, 0, 0, 0];
		world.take(Op::Recv { conn: hostile, stream: 5, bytes, is_end: false });
		assert!(is_closed(&mut world, hostile), "extra bytes on TRACKS must close hostile session");
		assert!(!is_closed(&mut world, bystander), "bystander must remain open");
		assert!(world.close());
	}

	// 2) Hostile upstream TRACKS answers (duplicate ADD, unknown REMOVE, double SYNCED, unexpected INCOMPLETE)
	//    each close only the hostile upstream session.
	for (label, setup, answer) in [
		(
			"duplicate ADD",
			&[1, 1, 0][..],
			&[
				0, 10, 0, 1, b'a', 6, 0x80, 0, 0, 0, 0, 0, // ADD "a"
				0, 10, 0, 1, b'a', 6, 0x80, 0, 0, 0, 0, 0, // duplicate ADD "a"
			][..],
		),
		(
			"unknown REMOVE",
			&[1, 1, 0][..],
			&[1, 3, 0, 1, b'z'][..],
		),
		(
			"double SYNCED",
			&[1, 1, 0][..],
			&[4, 0, 4, 0][..],
		),
		(
			"unexpected INCOMPLETE without TRACK_RESYNC",
			&[1, 1, 0][..],
			&[4, 0, 5, 0][..],
		),
	] {
		let mut world = World::new(1, 1 << 16, 7);
		let (bystander, _) = ready_peer(&mut world, &[1, 1, 0], &[]);
		let (upstream, _) = ready_peer(&mut world, setup, &[]);
		// Upstream announces "cam" on its Announce uni stream (stream 7, type 3):
		// ANNOUNCE_OK (6, len 0), ANNOUNCE_START (0, len 16: base=0, keep=0, rest="cam", id="id", minted=0, epoch=0, cost=0, above=0, flags=0, prio=0x80, chain=0), SYNCED (4, len 1, "").
		let announce = vec![
			3, // Uni::Announce
			6, 0, // ANNOUNCE_OK
			0, 16, 0, 0, 3, b'c', b'a', b'm', 2, b'i', b'd', 0, 0, 0, 0, 0, 0x80, 0,
			4, 1, 0, // SYNCED("")
		];
		world.take(Op::Recv { conn: upstream, stream: 7, bytes: announce, is_end: false });
		assert!(!is_closed(&mut world, upstream), "{label}: announce failed");

		// Bystander asks for TRACKS("cam") on stream 5.
		world.take(Op::Recv { conn: bystander, stream: 5, bytes: vec![8, 7, 3, b'c', b'a', b'm', 0, 0, 0], is_end: false });
		// Find the upstream TRACKS bidi stream opened by the relay.
		let mut up_tracks = None;
		while let Reply::Out(Some(out)) = world.take(Op::Next { conn: upstream }) {
			if let Out::Write { stream, bytes } = &out {
				world.take(Op::Wrote { conn: upstream, stream: *stream, len: bytes.len() as u64 });
				if *stream % 4 == 0 && bytes.first() == Some(&8) {
					up_tracks = Some(*stream);
				}
			}
		}
		let up_stream = up_tracks.unwrap_or_else(|| panic!("{label}: relay did not open upstream TRACKS"));
		world.take(Op::Recv { conn: upstream, stream: up_stream, bytes: answer.to_vec(), is_end: false });
		assert!(is_closed(&mut world, upstream), "{label}: hostile upstream must close");
		assert!(!is_closed(&mut world, bystander), "{label}: bystander must stay open");
		assert!(world.close(), "{label}: world leaked");
	}
}

/// Revoking a peer's subscribe token while TRACK is pending refuses the TRACK stream with Unauthorized and emits no TRACK_INFO.
#[test]
fn mid_pending_track_revocation_emits_no_info() {
	let mut world = World::new(1, 1 << 16, 7);
	world.take(Op::Allow { token: b"cam".to_vec(), publish: "cam".into(), subscribe: "cam".into() });

	let connect = |world: &mut World, token: &[u8]| {
		let Reply::Conn(conn) =
			world.take(Op::Connect { versions: vec![7], is_relay: false, is_client: false, cost: 1 })
		else {
			panic!()
		};
		world.take(Op::Recv { conn, stream: 3, bytes: vec![1, 1, 0], is_end: true });
		let mut relay_auth = None;
		while let Reply::Out(Some(out)) = world.take(Op::Next { conn }) {
			if let Out::Open { stream } = out {
				if stream % 4 == 0 && relay_auth.is_none() {
					relay_auth = Some(stream);
				}
			}
			if let Out::Write { stream, bytes } = out {
				world.take(Op::Wrote { conn, stream, len: bytes.len() as u64 });
			}
		}
		if let Some(stream) = relay_auth {
			world.take(Op::Recv { conn, stream, bytes: vec![0, 5, 1, 0, 1, 0, 0], is_end: false });
		}
		let mut auth = vec![7, (token.len() + 1) as u8, token.len() as u8];
		auth.extend_from_slice(token);
		world.take(Op::Recv { conn, stream: 1, bytes: auth, is_end: false });
		assert!(!is_closed(world, conn));
		conn
	};

	let upstream = connect(&mut world, b"cam");
	let downstream = connect(&mut world, b"cam");
	// Upstream announces "cam".
	let announce = vec![
		3, 6, 0,
		0, 16, 0, 0, 3, b'c', b'a', b'm', 2, b'i', b'd', 0, 0, 0, 0, 0, 0x80, 0,
		4, 1, 0,
	];
	world.take(Op::Recv { conn: upstream, stream: 7, bytes: announce, is_end: false });
	assert!(!is_closed(&mut world, upstream));

	// Downstream sends TRACK("cam", "video") on stream 5.
	let track_req = vec![6, 13, 3, b'c', b'a', b'm', 0, 0, 0, 5, b'v', b'i', b'd', b'e', b'o'];
	world.take(Op::Recv { conn: downstream, stream: 5, bytes: track_req, is_end: true });

	// Capture the relay's upstream TRACK request stream and withhold its answer until after revocation.
	let mut up_track = None;
	while let Reply::Out(Some(out)) = world.take(Op::Next { conn: upstream }) {
		if let Out::Write { stream, bytes } = &out {
			world.take(Op::Wrote { conn: upstream, stream: *stream, len: bytes.len() as u64 });
			if *stream % 4 == 0 && bytes.first() == Some(&6) {
				up_track = Some(*stream);
			}
		}
	}
	let up_track = up_track.expect("relay did not send upstream TRACK");

	// Drain any prior outputs on downstream before revoking.
	assert!(!is_closed(&mut world, downstream));

	// Withdraw downstream's auth token (stream 1), then let upstream answer TRACK_INFO.
	world.take(Op::Reset { conn: downstream, stream: 1 });
	world.take(Op::Recv { conn: upstream, stream: up_track, bytes: vec![6, 0x80, 0, 0, 0, 0, 0], is_end: true });

	let mut saw_unauthorized_reset = false;
	let mut wrote_on_track = false;
	while let Reply::Out(Some(out)) = world.take(Op::Next { conn: downstream }) {
		match out {
			Out::Write { stream: 5, .. } => wrote_on_track = true,
			Out::Reset { stream: 5, code } if code == 0x3b => saw_unauthorized_reset = true,
			_ => {}
		}
	}
	assert!(!wrote_on_track, "revoked TRACK stream must never receive TRACK_INFO bytes");
	assert!(saw_unauthorized_reset, "revoked TRACK stream must be reset with Unauthorized (0x3b)");
	assert!(world.close(), "world leaked permits or slabs");
}

/// Connects an authenticated moq-lite-07 peer on `world` (returning its conn id).
fn connect_seven(world: &mut World, setup: &[u8], cost: u64) -> u64 {
	let Reply::Conn(conn) = world.take(Op::Connect { versions: vec![7], is_relay: false, is_client: false, cost }) else {
		panic!()
	};
	world.take(Op::Recv { conn, stream: 3, bytes: setup.to_vec(), is_end: true });
	let mut relay_auth = None;
	while let Reply::Out(Some(out)) = world.take(Op::Next { conn }) {
		if let Out::Open { stream } = out {
			if stream % 4 == 0 && relay_auth.is_none() {
				relay_auth = Some(stream);
			}
		}
		if let Out::Write { stream, bytes } = out {
			world.take(Op::Wrote { conn, stream, len: bytes.len() as u64 });
		}
	}
	if let Some(stream) = relay_auth {
		world.take(Op::Recv { conn, stream, bytes: vec![0, 5, 1, 0, 1, 0, 0], is_end: false });
	}
	world.take(Op::Recv { conn, stream: 1, bytes: vec![7, 1, 0], is_end: false });
	assert!(!is_closed(world, conn));
	conn
}

/// Announces `path` with identity `id` from a moq-lite-07 peer on uni stream 7.
fn announce_seven(world: &mut World, conn: u64, path: &str, id: &str) {
	let mut start_body = vec![0, 0, path.len() as u8];
	start_body.extend_from_slice(path.as_bytes());
	start_body.push(id.len() as u8);
	start_body.extend_from_slice(id.as_bytes());
	start_body.extend_from_slice(&[0, 0, 0, 0, 0, 0x80, 0]);
	let mut announce = vec![3, 6, 0, 0, start_body.len() as u8];
	announce.extend_from_slice(&start_body);
	announce.extend_from_slice(&[4, 1, 0]);
	world.take(Op::Recv { conn, stream: 7, bytes: announce, is_end: false });
	assert!(!is_closed(world, conn));
}

/// Connects a moq-lite-06 upstream that announces `"cam"` (returning conn id).
fn connect_six_upstream(world: &mut World) -> u64 {
	let Reply::Conn(conn) = world.take(Op::Connect { versions: vec![6], is_relay: false, is_client: false, cost: 1 }) else {
		panic!()
	};
	world.take(Op::Recv { conn, stream: 3, bytes: vec![1, 1, 0], is_end: true });
	let mut announce_stream = None;
	while let Reply::Out(Some(out)) = world.take(Op::Next { conn }) {
		if let Out::Write { stream, bytes } = &out {
			world.take(Op::Wrote { conn, stream: *stream, len: bytes.len() as u64 });
			if *stream % 4 == 0 && bytes.first() == Some(&1) {
				announce_stream = Some(*stream);
			}
		}
	}
	let stream = announce_stream.expect("relay did not open lite-06 ANNOUNCE_REQUEST");
	// ANNOUNCE_OK (len=2, node=0, count=1) + Active("cam", hops=0, cost=0, idle_cost=0)
	let mut msg = vec![2, 0, 1];
	msg.extend_from_slice(&[0, 7, 3, b'c', b'a', b'm', 0, 0, 0]);
	world.take(Op::Recv { conn, stream, bytes: msg, is_end: false });
	assert!(!is_closed(world, conn));
	conn
}

/// A priority-only retune on moq-lite-06 before SUBSCRIBE_START must keep a deferred `max_age` pending (sending the last
/// transmitted `max_age` instead of the deferred one), then transmit the deferred `max_age` once SUBSCRIBE_START arrives.
#[test]
fn lite06_priority_retune_keeps_deferred_max_age_pending() {
	let mut world = World::new(1, 1 << 16, 7);
	let upstream = connect_six_upstream(&mut world);
	let sub1 = connect_seven(&mut world, &[1, 1, 0], 1);
	let sub2 = connect_seven(&mut world, &[1, 1, 0], 1);

	let make_sub = |priority: u8| {
		// SUBSCRIBE: id=0, target=("cam", None, None), track="video", 1 range(prio, Descending, Live(latest=1, max_age=50ms), None), is_meta=false.
		let body = vec![
			0, 3, b'c', b'a', b'm', 0, 0, 0, 5, b'v', b'i', b'd', b'e', b'o', 1, priority, 0, 3, 1, 51, 0, 0,
		];
		let mut wire = vec![2, body.len() as u8];
		wire.extend_from_slice(&body);
		wire
	};

	// First subscriber asks for Start::Latest with 50ms max_age: relay sends SUBSCRIBE with max_age=0 (wire 1) and queues
	// a deferred retune to 50ms (wire 51) waiting for SUBSCRIBE_START.
	world.take(Op::Recv { conn: sub1, stream: 5, bytes: make_sub(0x80), is_end: false });
	let mut up_sub = None;
	let mut sub_writes: Vec<Vec<u8>> = Vec::new();
	while let Reply::Out(Some(out)) = world.take(Op::Next { conn: upstream }) {
		if let Out::Write { stream, bytes } = out {
			world.take(Op::Wrote { conn: upstream, stream, len: bytes.len() as u64 });
			if stream % 4 == 0 && bytes.first() == Some(&2) && up_sub.is_none() {
				up_sub = Some(stream);
				sub_writes.push(bytes);
			} else if Some(stream) == up_sub {
				sub_writes.push(bytes);
			}
		}
	}
	let up_sub = up_sub.expect("relay did not open lite-06 SUBSCRIBE");
	let initial: Vec<u8> = sub_writes.concat();
	// Last 6 bytes of lite-06 SUBSCRIBE are Bounds: [priority=0x80, max_age=0(0ms), start=0, end=0, first=0, last=0].
	assert_eq!(&initial[initial.len() - 6..], &[0x80, 0, 0, 0, 0, 0], "initial SUBSCRIBE bounds: {initial:?}");

	// Second subscriber raises priority to +10 (0x8a) BEFORE SUBSCRIBE_START arrives.
	world.take(Op::Recv { conn: sub2, stream: 5, bytes: make_sub(0x8a), is_end: false });
	let mut pre_start_update = Vec::new();
	while let Reply::Out(Some(out)) = world.take(Op::Next { conn: upstream }) {
		if let Out::Write { stream, bytes } = out {
			world.take(Op::Wrote { conn: upstream, stream, len: bytes.len() as u64 });
			if stream == up_sub {
				pre_start_update.extend_from_slice(&bytes);
			}
		}
	}
	// Must send priority=0x8a with last-sent max_age=0 (0ms), NOT the deferred 50 (50ms)!
	assert_eq!(pre_start_update, vec![6, 0x8a, 0, 0, 0, 0, 0], "pre-start update leaked deferred max_age");

	// Now upstream sends SUBSCRIBE_START(group=42). The deferred 50ms max_age must flush anchored at group 42!
	world.take(Op::Recv { conn: upstream, stream: up_sub, bytes: vec![0, 1, 42], is_end: false });
	let mut post_start_update = Vec::new();
	while let Reply::Out(Some(out)) = world.take(Op::Next { conn: upstream }) {
		if let Out::Write { stream, bytes } = out {
			world.take(Op::Wrote { conn: upstream, stream, len: bytes.len() as u64 });
			if stream == up_sub {
				post_start_update.extend_from_slice(&bytes);
			}
		}
	}
	assert_eq!(post_start_update, vec![6, 0x8a, 50, 42, 0, 0, 0], "post-start update did not flush deferred max_age");
	assert!(world.close());
}

/// Datagrams that arrive before their subscription's TRACK_INFO / DATAGRAMS_INFO (or before SUBSCRIBE_END + FIN on lite-06)
/// are held in a bounded queue and delivered once info/end arrives.
#[test]
fn pending_datagram_before_info_is_preserved() {
	for (label, upstream_v, finish_without_info) in [
		("lite-06 with TRACK_INFO", 6u64, false),
		("lite-06 with SUBSCRIBE_END+FIN before TRACK_INFO", 6u64, true),
		("lite-07 with DATAGRAMS_INFO", 7u64, false),
	] {
		let mut world = World::new(1, 1 << 16, 7);
		let upstream = if upstream_v == 6 {
			connect_six_upstream(&mut world)
		} else {
			let c = connect_seven(&mut world, &[1, 1, 0], 1);
			announce_seven(&mut world, c, "cam", "id");
			c
		};
		let downstream = connect_seven(&mut world, &[1, 1, 0], 1);

		// Downstream sends DATAGRAMS(id=0, path="cam", track="dg", priority=0).
		let dg_req = vec![9, 12, 0, 3, b'c', b'a', b'm', 0, 0, 0, 2, b'd', b'g', 0x80];
		world.take(Op::Recv { conn: downstream, stream: 5, bytes: dg_req, is_end: false });

		let mut up_streams: BTreeMap<u64, Vec<u8>> = BTreeMap::new();
		while let Reply::Out(Some(out)) = world.take(Op::Next { conn: upstream }) {
			if let Out::Write { stream, bytes } = out {
				world.take(Op::Wrote { conn: upstream, stream, len: bytes.len() as u64 });
				up_streams.entry(stream).or_default().extend_from_slice(&bytes);
			}
		}
		let (up_main, up_track, sub_id) = if upstream_v == 6 {
			let sub_stream = up_streams.iter().find(|(_, b)| b.first() == Some(&2)).map(|(&s, _)| s).expect(label);
			let track_stream = up_streams.iter().find(|(_, b)| b.first() == Some(&6)).map(|(&s, _)| s).expect(label);
			let sub_id = up_streams[&sub_stream][2];
			(sub_stream, Some(track_stream), sub_id)
		} else {
			let dg_stream = up_streams.iter().find(|(_, b)| b.first() == Some(&9)).map(|(&s, _)| s).expect(label);
			let sub_id = up_streams[&dg_stream][2];
			(dg_stream, None, sub_id)
		};

		// Deliver the datagram BEFORE TRACK_INFO / DATAGRAMS_INFO!
		let dg_wire = if upstream_v == 6 {
			vec![sub_id, 7, 0, b'h', b'i']
		} else {
			vec![0, sub_id, 7, b'h', b'i']
		};
		world.take(Op::Datagram { conn: upstream, bytes: dg_wire });
		// Drain downstream: no datagram should have leaked out before info.
		while let Reply::Out(Some(out)) = world.take(Op::Next { conn: downstream }) {
			assert!(!matches!(out, Out::Datagram { .. }), "{label}: datagram sent before info");
		}

		// Now deliver TRACK_INFO / DATAGRAMS_INFO (or SUBSCRIBE_END + FIN on lite-06).
		if upstream_v == 6 {
			if finish_without_info {
				world.take(Op::Recv { conn: upstream, stream: up_main, bytes: vec![1, 1, 8], is_end: true });
			} else {
				// lite-06 TRACK_INFO (no order byte): len=3, prio=0x80, max_age=0, timescale=1
				world.take(Op::Recv { conn: upstream, stream: up_track.unwrap(), bytes: vec![3, 0x80, 0, 1], is_end: true });
			}
		} else {
			// DATAGRAMS_INFO: len=2, prio=0x80, timescale=0
			world.take(Op::Recv { conn: upstream, stream: up_main, bytes: vec![2, 0x80, 0], is_end: false });
		}

		let mut saw_info = false;
		let mut saw_dg = false;
		let mut saw_fin = false;
		while let Reply::Out(Some(out)) = world.take(Op::Next { conn: downstream }) {
			match out {
				Out::Write { stream: 5, bytes } if !bytes.is_empty() => saw_info = true,
				Out::Datagram { bytes, .. } if bytes == vec![0, 0, 7, b'h', b'i'] => saw_dg = true,
				Out::Fin { stream: 5 } => saw_fin = true,
				_ => {}
			}
		}
		assert!(saw_info, "{label}: missing DATAGRAMS_INFO");
		assert!(saw_dg, "{label}: buffered datagram was lost");
		if finish_without_info {
			assert!(saw_fin, "{label}: missing clean FIN after SUBSCRIBE_END");
		}
		assert!(world.close(), "{label}: world leaked");
	}
}

/// Requesting priority -128 (i8::MIN) on a datagram track preserves -128 upstream instead of falling back to 0.
#[test]
fn minimum_datagram_priority_is_preserved() {
	let mut world = World::new(1, 1 << 16, 7);
	let upstream = connect_seven(&mut world, &[1, 1, 0], 1);
	announce_seven(&mut world, upstream, "cam", "id");
	let downstream = connect_seven(&mut world, &[1, 1, 0], 1);

	// Downstream requests DATAGRAMS("cam", "dg", priority = -128 -> wire byte 0x00).
	let dg_req = vec![9, 12, 0, 3, b'c', b'a', b'm', 0, 0, 0, 2, b'd', b'g', 0x00];
	world.take(Op::Recv { conn: downstream, stream: 5, bytes: dg_req, is_end: false });

	let mut dg_bytes = Vec::new();
	while let Reply::Out(Some(out)) = world.take(Op::Next { conn: upstream }) {
		if let Out::Write { stream, bytes } = out {
			world.take(Op::Wrote { conn: upstream, stream, len: bytes.len() as u64 });
			if stream % 4 == 0 && (dg_bytes.is_empty() && bytes.first() == Some(&9) || !dg_bytes.is_empty()) {
				dg_bytes.extend_from_slice(&bytes);
			}
		}
	}
	assert_eq!(dg_bytes.last().copied(), Some(0x00), "priority -128 was clobbered: {dg_bytes:?}");
	assert!(world.close());
}

/// Exceeding MAX_SESSION_TRACKS (100,000) on one TRACKS stream cancels only that stream without closing the session.
#[test]
#[cfg_attr(miri, ignore = "sends 100,001 TRACKS_ADD messages")]
fn oversized_tracks_listing_cancels_only_that_stream() {
	let mut world = World::new(1, 1 << 16, 7);
	let upstream = connect_seven(&mut world, &[1, 1, 0], 1);
	announce_seven(&mut world, upstream, "cam", "id");
	let downstream = connect_seven(&mut world, &[1, 1, 0], 1);

	// Downstream asks for TRACKS("cam") on stream 5.
	world.take(Op::Recv { conn: downstream, stream: 5, bytes: vec![8, 7, 3, b'c', b'a', b'm', 0, 0, 0], is_end: false });
	let mut up_tracks = None;
	while let Reply::Out(Some(out)) = world.take(Op::Next { conn: upstream }) {
		if let Out::Write { stream, bytes } = &out {
			world.take(Op::Wrote { conn: upstream, stream: *stream, len: bytes.len() as u64 });
			if *stream % 4 == 0 && bytes.first() == Some(&8) {
				up_tracks = Some(*stream);
			}
		}
	}
	let up_stream = up_tracks.expect("relay did not open upstream TRACKS");

	// Stream 100,001 unique TRACKS_ADD messages in batches.
	let mut saw_stop_or_reset = false;
	for chunk in 0..101usize {
		let start = chunk * 1000;
		let end = (start + 1000).min(100_001);
		let mut batch = Vec::with_capacity((end - start) * 18);
		for i in start..end {
			let name = format!("t{i}");
			// typ=0 (ADD), body_len = 1(kind) + 1(name_len) + name + 1(info_len) + 6(info)
			let body_len = 1 + 1 + name.len() + 7;
			batch.push(0);
			batch.push(body_len as u8);
			batch.push(0);
			batch.push(name.len() as u8);
			batch.extend_from_slice(name.as_bytes());
			batch.extend_from_slice(&[6, 0x80, 0, 0, 0, 0, 0]);
		}
		world.take(Op::Recv { conn: upstream, stream: up_stream, bytes: batch, is_end: false });
		while let Reply::Out(Some(out)) = world.take(Op::Next { conn: upstream }) {
			match out {
				Out::Close { .. } => panic!("oversized TRACKS listing closed the whole session at chunk {chunk}"),
				Out::Stop { stream, .. } | Out::Reset { stream, .. } if stream == up_stream => saw_stop_or_reset = true,
				Out::Write { stream, bytes } => {
					world.take(Op::Wrote { conn: upstream, stream, len: bytes.len() as u64 });
				}
				_ => {}
			}
		}
		// Keep downstream drained so outbox backpressure doesn't stall.
		assert!(!is_closed(&mut world, downstream));
	}
	assert!(saw_stop_or_reset, "relay did not cancel the oversized TRACKS stream");
	assert!(!is_closed(&mut world, upstream), "upstream session must remain open");
	assert!(!is_closed(&mut world, downstream), "downstream session must remain open");
	assert!(world.close());
}

/// Serving a large catalog and failing over to a disjoint replacement inventory stays O(N log N) and drops zero tracks.
#[test]
fn listing_failover_and_large_inventory_scale() {
	let n: usize = if cfg!(miri) { 8 } else { 2000 };
	// Setup with TRACK_RESYNC (param key=0x08, len=0 -> 1 param: [1, 3, 1, 8, 0]).
	let setup_resync = [1u8, 3, 1, 8, 0];
	let mut world = World::new(1, 1 << 16, 7);
	let up1 = connect_seven(&mut world, &setup_resync, 1);
	let up2 = connect_seven(&mut world, &setup_resync, 2);
	announce_seven(&mut world, up1, "cam", "id");
	announce_seven(&mut world, up2, "cam", "id");
	let down1 = connect_seven(&mut world, &setup_resync, 1);

	let encode_add = |name: &str| {
		let mut out = Vec::with_capacity(10 + name.len());
		let body_len = 1 + 1 + name.len() + 7;
		out.push(0);
		out.push(body_len as u8);
		out.push(0);
		out.push(name.len() as u8);
		out.extend_from_slice(name.as_bytes());
		out.extend_from_slice(&[6, 0x80, 0, 0, 0, 0, 0]);
		out
	};

	let find_tracks_stream = |world: &mut World, conn: u64| -> u64 {
		let mut found = None;
		while let Reply::Out(Some(out)) = world.take(Op::Next { conn }) {
			if let Out::Write { stream, bytes } = &out {
				world.take(Op::Wrote { conn, stream: *stream, len: bytes.len() as u64 });
				if *stream % 4 == 0 && bytes.first() == Some(&8) {
					found = Some(*stream);
				}
			}
		}
		found.expect("relay did not open upstream TRACKS")
	};

	// Downstream 1 requests TRACKS("cam") -> relay opens on up1.
	world.take(Op::Recv { conn: down1, stream: 5, bytes: vec![8, 7, 3, b'c', b'a', b'm', 0, 0, 0], is_end: false });
	let up1_tracks = find_tracks_stream(&mut world, up1);

	let mut batch = Vec::new();
	for i in 0..n {
		batch.extend(encode_add(&format!("a{i:04}")));
	}
	batch.extend_from_slice(&[4, 0]); // SYNCED
	world.take(Op::Recv { conn: up1, stream: up1_tracks, bytes: batch, is_end: false });

	let drain_tracks = |world: &mut World, conn: u64| -> Vec<u8> {
		let mut buf = Vec::new();
		while let Reply::Out(Some(out)) = world.take(Op::Next { conn }) {
			if let Out::Write { stream, bytes } = out {
				world.take(Op::Wrote { conn, stream, len: bytes.len() as u64 });
				if stream == 5 {
					buf.extend_from_slice(&bytes);
				}
			}
		}
		buf
	};

	let parse_counts = |mut buf: &[u8]| -> (usize, usize, usize, usize) {
		let (mut adds, mut removes, mut synced, mut incomplete) = (0, 0, 0, 0);
		while !buf.is_empty() {
			let typ = buf[0];
			let len = buf[1] as usize;
			buf = &buf[2 + len..];
			match typ {
				0 => adds += 1,
				1 => removes += 1,
				4 => synced += 1,
				5 => incomplete += 1,
				other => panic!("unexpected TRACKS answer type {other}"),
			}
		}
		(adds, removes, synced, incomplete)
	};

	let got1 = drain_tracks(&mut world, down1);
	assert_eq!(parse_counts(&got1), (n, 0, 1, 0), "down1 initial sync");

	// Late downstream 2 joins the already-populated N-track catalog.
	let down2 = connect_seven(&mut world, &setup_resync, 1);
	world.take(Op::Recv { conn: down2, stream: 5, bytes: vec![8, 7, 3, b'c', b'a', b'm', 0, 0, 0], is_end: false });
	let got2 = drain_tracks(&mut world, down2);
	assert_eq!(parse_counts(&got2), (n, 0, 1, 0), "down2 late initial sync");

	// Fail over from up1 to up2 with N completely disjoint replacement tracks!
	world.take(Op::Leave { conn: up1 });
	let up2_tracks = find_tracks_stream(&mut world, up2);
	let mut replacement = Vec::new();
	for i in 0..n {
		replacement.extend(encode_add(&format!("b{i:04}")));
	}
	replacement.extend_from_slice(&[4, 0]); // SYNCED
	world.take(Op::Recv { conn: up2, stream: up2_tracks, bytes: replacement, is_end: false });

	for (label, conn) in [("down1", down1), ("down2", down2)] {
		let diff = drain_tracks(&mut world, conn);
		assert_eq!(parse_counts(&diff), (n, n, 1, 1), "{label} failover diff");
	}
	assert!(world.close());
}

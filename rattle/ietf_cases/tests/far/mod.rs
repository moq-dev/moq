//! A peer that says whatever the test has it say, and inflates what its transport would.
#![allow(dead_code)]

#[path = "../../../lite07_cases/tests/relay/inflate.rs"]
mod inflate;

use std::collections::BTreeMap;

use super::air::{Act, Air, Op, Reply};
use inflate::Inflater;

pub const REQUEST_UPDATE: u8 = 0x02;
pub const SUBSCRIBE: u8 = 0x03;
pub const SUBSCRIBE_OK: u8 = 0x04;
pub const REQUEST_ERROR: u8 = 0x05;
pub const PUBLISH_NAMESPACE: u8 = 0x06;
pub const REQUEST_OK: u8 = 0x07;
pub const PUBLISH_DONE: u8 = 0x0b;
pub const TRACK_STATUS: u8 = 0x0d;
pub const FETCH: u8 = 0x16;
pub const FETCH_OK: u8 = 0x18;

/// A message with a type of one byte. Since draft 23 its length is an integer of any size.
pub fn message(draft: u64, kind: u8, body: &[u8]) -> Vec<u8> {
	let len = if draft >= 23 {
		assert!(body.len() < 0x80);
		vec![body.len() as u8]
	} else {
		(body.len() as u16).to_be_bytes().to_vec()
	};
	[&[kind], &len[..], body].concat()
}

/// The parameter that holds back all objects, and the one that lets them go. Draft 23 turned it round.
pub fn paused(draft: u64, is_paused: bool) -> [u8; 2] {
	if draft >= 23 {
		[0x11, is_paused as u8]
	} else {
		[0x10, !is_paused as u8]
	}
}

/// `cam` and `video`.
pub const TRACK: &[u8] = b"\x01\x03cam\x05video";

pub fn ask(draft: u64, kind: u8, id: u8, rest: &[u8]) -> Vec<u8> {
	message(draft, kind, &[&[id], TRACK, rest].concat())
}

pub struct Peer {
	pub wire: u64,
	pub draft: u64,
	pub control: u64,
	/// What came on each stream.
	pub came: BTreeMap<u64, Vec<u8>>,
	/// The streams that are over, and whether they were given up.
	pub over: BTreeMap<u64, bool>,
	pub datagrams: Vec<Vec<u8>>,
	inflaters: BTreeMap<u64, Inflater>,
}

impl Peer {
	/// Dials a node, or is dialed by it, and has the SETUPs over with.
	pub fn new(air: &mut Air, node: u64, draft: u64, is_client: bool, is_limited: bool) -> Self {
		let mut peer = Self::dial(air, node, draft, is_client, is_limited);
		peer.write(air, peer.control, &ietf_cases::setup(draft));
		peer.look(air);
		peer
	}

	pub fn dial(air: &mut Air, node: u64, draft: u64, is_client: bool, is_limited: bool) -> Self {
		let op = Op::Dial {
			node,
			draft,
			is_client: !is_client,
			is_limited,
		};
		let Reply::Number(wire) = air.op(op) else { panic!() };
		let mut peer = Self {
			wire,
			draft,
			control: 0,
			came: BTreeMap::new(),
			over: BTreeMap::new(),
			datagrams: Vec::new(),
			inflaters: BTreeMap::new(),
		};
		peer.control = peer.open(air, false);
		peer
	}

	pub fn open(&self, air: &mut Air, is_bidi: bool) -> u64 {
		match air.op(Op::PeerOpens {
			wire: self.wire,
			is_bidi,
		}) {
			Reply::Number(stream) => stream,
			other => panic!("{other:?}"),
		}
	}

	pub fn send(&self, air: &mut Air, stream: u64, bytes: &[u8], is_fin: bool) {
		air.op(Op::PeerWrites {
			wire: self.wire,
			stream,
			bytes: bytes.to_vec(),
			is_fin,
		});
	}

	pub fn write(&self, air: &mut Air, stream: u64, bytes: &[u8]) {
		self.send(air, stream, bytes, false);
	}

	pub fn reset(&self, air: &mut Air, stream: u64) {
		air.op(Op::PeerResets {
			wire: self.wire,
			stream,
		});
	}

	/// How many FETCH or TRACK_STATUS streams the node opened to this peer.
	pub fn fetches(&self) -> usize {
		self.came
			.values()
			.filter(|bytes| matches!(bytes.first(), Some(&FETCH) | Some(&TRACK_STATUS)))
			.count()
	}

	/// Opens a stream for a request.
	pub fn ask(&self, air: &mut Air, bytes: &[u8]) -> u64 {
		let stream = self.open(air, true);
		self.write(air, stream, bytes);
		stream
	}

	/// A whole stream with objects.
	pub fn data(&self, air: &mut Air, bytes: &[u8]) -> u64 {
		let stream = self.open(air, false);
		self.send(air, stream, bytes, true);
		stream
	}

	/// Goes on until nothing moves, and takes what came.
	pub fn look(&mut self, air: &mut Air) {
		air.run();
		for _ in 0..100_000 {
			let Reply::Peer { streams, datagrams } = air.op(Op::PeerGot { wire: self.wire }) else {
				panic!()
			};
			if streams.is_empty() && datagrams.is_empty() {
				return;
			}
			self.datagrams.extend(datagrams);
			for (stream, act) in streams {
				match act {
					Act::Open { .. } => {
						self.came.entry(stream).or_default();
					}
					Act::Write(bytes) => self.came.entry(stream).or_default().extend(bytes),
					Act::Finish => {
						self.over.entry(stream).or_insert(false);
					}
					Act::Reset(_) => {
						self.over.insert(stream, true);
					}
					Act::Stop(_) => {}
					Act::Inflate { bytes, size, is_last } => {
						let inflated = self.inflate(stream, &bytes, size, is_last);
						self.came.entry(stream).or_default().extend(inflated);
					}
					Act::Prime { bytes, size, is_last } => {
						self.inflate(stream, &bytes, size, is_last);
					}
				}
			}
			// There is room in the windows again.
			air.run();
		}
		panic!("it never ends");
	}

	fn inflate(&mut self, stream: u64, bytes: &[u8], size: u32, is_last: bool) -> Vec<u8> {
		let inflater = self.inflaters.entry(stream).or_insert_with(Inflater::new);
		inflater.next(bytes, size, is_last).expect("it doesn't inflate")
	}

	/// All messages on a stream, each with its type.
	pub fn messages(&self, stream: u64) -> Vec<(u8, Vec<u8>)> {
		let mut rest = self.came.get(&stream).map_or(&[][..], Vec::as_slice);
		let mut all = Vec::new();
		while let [kind, body @ ..] = rest {
			let (len, body) = match body {
				[len, body @ ..] if self.draft >= 23 => (*len as usize, body),
				[a, b, body @ ..] => (u16::from_be_bytes([*a, *b]) as usize, body),
				_ => panic!("half a message"),
			};
			let (body, after) = body.split_at(len);
			all.push((*kind, body.to_vec()));
			rest = after;
		}
		assert!(rest.is_empty());
		all
	}

	pub fn kinds(&self, stream: u64) -> Vec<u8> {
		self.messages(stream).into_iter().map(|it| it.0).collect()
	}

	/// The code of the error that a request got.
	pub fn refused(&self, stream: u64) -> Option<u8> {
		self.messages(stream)
			.iter()
			.find(|it| it.0 == REQUEST_ERROR)
			.map(|it| it.1[0])
	}

	/// The last stream that the node opened for this message.
	pub fn asked(&self, kind: u8) -> Option<u64> {
		let mut streams = self.came.iter().rev();
		Some(*streams.find(|it| it.1.first() == Some(&kind))?.0)
	}

	/// The streams with objects of the node, without its control stream.
	pub fn objects(&self) -> Vec<(u64, Vec<u8>)> {
		let kinds = |bytes: &&Vec<u8>| bytes.first().is_some_and(|it| *it == 5 || (0x10..0x80).contains(it));
		self.came
			.iter()
			.filter(|(stream, bytes)| *stream % 2 == 0 && kinds(bytes) && !matches!(bytes[0], 0x16 | 0x50 | 0x51))
			.map(|(stream, bytes)| (*stream, bytes.clone()))
			.collect()
	}
}

/// A SUBSCRIBE for what comes next, with nothing else.
pub fn subscribe(draft: u64, id: u8) -> Vec<u8> {
	ask(draft, SUBSCRIBE, id, &[&[1, 0x21][..], next_object(draft)].concat())
}

/// The value of the filter that has what comes next.
pub fn next_object(draft: u64) -> &'static [u8] {
	match draft {
		18 => &[1, 2],
		20 => &[2, 0, 0],
		_ => &[5],
	}
}

/// Whether some of the bytes are these.
pub fn has(bytes: &[u8], part: &[u8]) -> bool {
	bytes.windows(part.len()).any(|it| it == part)
}

/// Decodes a subgroup stream with small (< 128) header/object varints into `(has_end, group, payloads, has_end_of_group)`.
pub fn decode_subgroup(bytes: &[u8]) -> (bool, u64, Vec<Vec<u8>>, bool) {
	assert!(bytes.len() >= 3, "short subgroup header: {bytes:x?}");
	let kind = bytes[0];
	let has_properties = (kind & 0x01) != 0;
	let has_subgroup = (kind & 0x04) != 0;
	let has_end = (kind & 0x08) != 0;
	let no_priority = (kind & 0x20) != 0;
	let mut at = 1;
	// alias
	assert!(bytes[at] < 0x80);
	at += 1;
	// group
	assert!(bytes[at] < 0x80);
	let group = bytes[at] as u64;
	at += 1;
	if has_subgroup {
		assert!(bytes[at] < 0x80);
		at += 1;
	}
	if !no_priority {
		at += 1;
	}
	let mut payloads = Vec::new();
	let mut has_end_of_group = false;
	while at < bytes.len() {
		// delta
		assert!(bytes[at] < 0x80);
		at += 1;
		if has_properties {
			let prop_len = bytes[at] as usize;
			assert!(prop_len < 0x80);
			at += 1 + prop_len;
		}
		let len = bytes[at] as usize;
		assert!(len < 0x80);
		at += 1;
		if len == 0 {
			let status = bytes[at];
			at += 1;
			match status {
				0 => payloads.push(Vec::new()),
				3 | 4 => has_end_of_group = true,
				other => panic!("unexpected object status {other} in {bytes:x?}"),
			}
		} else {
			payloads.push(bytes[at..at + len].to_vec());
			at += len;
		}
	}
	(has_end, group, payloads, has_end_of_group)
}

/// Finds the subgroup stream for `group` delivered to `peer`.
pub fn subgroup_of(peer: &Peer, group: u64) -> (u64, bool, Vec<Vec<u8>>, bool) {
	for (stream, bytes) in peer.objects() {
		if bytes.first().is_some_and(|kind| (0x10..0x80).contains(kind)) {
			let (has_end, key, payloads, has_eog) = decode_subgroup(&bytes);
			if key == group {
				return (stream, has_end, payloads, has_eog);
			}
		}
	}
	panic!("no subgroup stream for group {group} in {:x?}", peer.objects());
}

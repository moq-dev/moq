//! A network with one publisher, and what readers anywhere in it got, group by group.
#![allow(dead_code)]

use std::collections::BTreeMap;

#[allow(unused_imports)]
pub use ietf_cases::{Act, Crossed, Cut, Finish, Got, How, Join, Net, Op, Piece, Prev, Reply, Shape, State};

pub const DRAFTS: [u64; 4] = [18, 20, 22, 23];
pub const PATH: &str = "cam";
pub const VIDEO: &str = "video";
pub const CHAT: &str = "chat";

/// Miri takes thousands of times as long.
pub fn few<T, const N: usize>(all: [T; N]) -> impl Iterator<Item = T> {
	all.into_iter().take(if cfg!(miri) { 1 } else { N })
}

pub fn untimed() -> Shape {
	Shape {
		priority: 128,
		timescale: 0,
		max_age: None,
		is_dynamic: false,
		is_deflated: false,
		ext: None,
	}
}

pub fn timed() -> Shape {
	Shape {
		timescale: 1000,
		..untimed()
	}
}

pub fn piece(ts: u64, payload: &[u8], ext: Option<&[u8]>) -> Piece {
	Piece {
		ts,
		payload: payload.to_vec(),
		inflated_size: None,
		ext: ext.map(<[u8]>::to_vec),
	}
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Group {
	pub prev: Prev,
	pub first: u64,
	pub frames: Vec<Piece>,
	pub state: Option<State>,
}

/// All that a reader got.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Body {
	pub groups: BTreeMap<u64, Group>,
	pub datagrams: Vec<Piece>,
	pub dropped: Vec<(u64, u64)>,
	pub skipped: Vec<u64>,
	pub lost: Vec<u64>,
	pub is_finished: bool,
	pub has_failed: bool,
}

impl Body {
	pub fn keys(&self) -> Vec<u64> {
		self.groups.keys().copied().collect()
	}

	fn add(&mut self, got: Got) {
		match got {
			Got::Open { key, prev, first } => {
				let group = Group {
					prev,
					first,
					frames: Vec::new(),
					state: None,
				};
				// One that was cut in the past may go on live.
				if let Some(before) = self.groups.get(&key) {
					assert!(matches!(before.state, Some(State::Incomplete(_))), "{key} came twice");
					assert_eq!(first, before.first + before.frames.len() as u64);
					self.groups.get_mut(&key).unwrap().state = None;
				} else {
					self.groups.insert(key, group);
				}
			}
			Got::Frame { key, index, frame } => {
				let group = self.groups.get_mut(&key).unwrap();
				assert_eq!(index, group.first + group.frames.len() as u64, "of {key}");
				group.frames.push(frame);
			}
			Got::End { key, state } => self.groups.get_mut(&key).unwrap().state = Some(state),
			Got::Lost { key } => self.lost.push(key),
			Got::Skipped { key } => self.skipped.push(key),
			Got::Dropped { start, end } => self.dropped.push((start, end)),
			Got::Datagram(piece) => self.datagrams.push(piece),
			Got::Finished => self.is_finished = true,
			Got::Failed => self.has_failed = true,
		}
	}
}

/// Nodes in a row. The publisher is the first, and each is a client of the next one, up to the middle, from where on each is the
/// server of the next.
pub struct Air {
	net: Net,
	readers: BTreeMap<(u64, u64), Body>,
	next: u64,
	pub wires: Vec<u64>,
	/// The key and the frames of the group that is open.
	open: Option<u64>,
	last: Option<u64>,
	is_closed: bool,
}

impl Air {
	pub fn empty(dice: u64) -> Self {
		Self {
			net: Net::new(dice),
			readers: BTreeMap::new(),
			next: 0,
			wires: Vec::new(),
			open: None,
			last: None,
			is_closed: false,
		}
	}

	/// The first and the last are no relays.
	pub fn row(dice: u64, hops: &[How]) -> Self {
		let mut air = Self::empty(dice);
		for node in 0..=hops.len() {
			air.node(node > 0 && node < hops.len());
		}
		for (at, how) in hops.iter().enumerate() {
			let (a, b) = (at as u64, at as u64 + 1);
			// Whoever publishes dials, and so does whoever reads.
			let (client, server) = if at == 0 { (a, b) } else { (b, a) };
			air.connect(client, server, *how);
		}
		air
	}

	pub fn op(&mut self, op: Op) -> Reply {
		self.net.take(op)
	}

	pub fn does(&mut self, op: Op) {
		let said = format!("{op:?}");
		let reply = self.net.take(op);
		assert!(matches!(reply, Reply::Done | Reply::Is(true)), "{said}: {reply:?}");
	}

	pub fn node(&mut self, is_relay: bool) -> u64 {
		match self.op(Op::Node { is_relay }) {
			Reply::Number(node) => node,
			other => panic!("{other:?}"),
		}
	}

	pub fn connect(&mut self, client: u64, server: u64, how: How) -> u64 {
		self.connect_with(client, server, how, false, None)
	}

	pub fn connect_with(&mut self, client: u64, server: u64, how: How, is_limited: bool, token: Option<&[u8]>) -> u64 {
		let token = token.map(<[u8]>::to_vec);
		let op = Op::Connect {
			client,
			server,
			how,
			is_limited,
			token,
		};
		match self.op(op) {
			Reply::Number(wire) => {
				self.wires.push(wire);
				wire
			}
			other => panic!("{other:?}"),
		}
	}

	pub fn make(&mut self, name: &str, shape: Shape) {
		self.does(Op::Make {
			node: 0,
			path: PATH.into(),
			name: name.into(),
			shape,
			has_groups: name != CHAT,
			has_datagrams: name == CHAT,
		});
	}

	pub fn publish(&mut self) {
		self.does(Op::Publish {
			node: 0,
			path: PATH.into(),
		});
	}

	pub fn unpublish(&mut self) {
		self.does(Op::Unpublish {
			node: 0,
			path: PATH.into(),
		});
	}

	/// The next group begins. It names the one before it.
	pub fn open(&mut self, key: u64) {
		let prev = self.last.map_or(Prev::First, Prev::Group);
		self.last = Some(key);
		self.does(Op::Open {
			node: 0,
			path: PATH.into(),
			name: VIDEO.into(),
			key,
			prev,
		});
	}

	pub fn write(&mut self, key: u64, frame: Piece) {
		self.does(Op::Write {
			node: 0,
			path: PATH.into(),
			name: VIDEO.into(),
			key,
			frame,
		});
	}

	pub fn end(&mut self, key: u64, finish: Finish) {
		self.does(Op::Close {
			node: 0,
			path: PATH.into(),
			name: VIDEO.into(),
			key,
			finish,
		});
	}

	/// A whole group.
	pub fn group(&mut self, key: u64, frames: &[Piece]) {
		self.open(key);
		for frame in frames {
			self.write(key, frame.clone());
		}
		self.end(key, Finish::Whole { end_ts: None });
	}

	pub fn finish(&mut self) {
		self.does(Op::Finish {
			node: 0,
			path: PATH.into(),
			name: VIDEO.into(),
		});
	}

	pub fn send(&mut self, datagram: Piece) {
		self.does(Op::Send {
			node: 0,
			path: PATH.into(),
			name: CHAT.into(),
			datagram,
		});
	}

	pub fn read(&mut self, node: u64, start: Join, end: Option<u64>) -> (u64, u64) {
		let reader = self.next;
		self.next += 1;
		self.does(Op::Read {
			node,
			reader,
			path: PATH.into(),
			name: VIDEO.into(),
			start,
			end,
			priority: 0,
			max_delay_ms: None,
		});
		self.readers.insert((node, reader), Body::default());
		(node, reader)
	}

	pub fn listen(&mut self, node: u64) -> (u64, u64) {
		let reader = self.next;
		self.next += 1;
		self.does(Op::Listen {
			node,
			reader,
			path: PATH.into(),
			name: CHAT.into(),
		});
		self.readers.insert((node, reader), Body::default());
		(node, reader)
	}

	pub fn stop(&mut self, (node, reader): (u64, u64)) {
		self.does(Op::Stop { node, reader });
	}

	pub fn run(&mut self) {
		assert_eq!(self.op(Op::Run), Reply::Is(true), "it never comes to rest");
	}

	pub fn got(&mut self, (node, reader): (u64, u64)) -> Body {
		let Reply::Got(all) = self.op(Op::Got { node, reader }) else {
			panic!()
		};
		let body = self.readers.get_mut(&(node, reader)).unwrap();
		for got in all {
			body.add(got);
		}
		body.clone()
	}

	pub fn shape(&mut self, node: u64, name: &str) -> Option<Shape> {
		match self.op(Op::Shape {
			node,
			path: PATH.into(),
			name: name.into(),
		}) {
			Reply::Shape(shape) => shape,
			other => panic!("{other:?}"),
		}
	}

	pub fn cached(&mut self, node: u64, key: u64) -> Option<State> {
		match self.op(Op::Cached {
			node,
			path: PATH.into(),
			name: VIDEO.into(),
			key,
		}) {
			Reply::Cached(state) => state,
			other => panic!("{other:?}"),
		}
	}

	pub fn has(&mut self, node: u64) -> bool {
		self.op(Op::Has {
			node,
			path: PATH.into(),
		}) == Reply::Is(true)
	}

	pub fn code(&mut self, wire: u64) -> Option<u64> {
		match self.op(Op::Code { wire }) {
			Reply::Code(code) => code,
			other => panic!("{other:?}"),
		}
	}

	pub fn crossed(&mut self, wire: u64) -> Vec<Crossed> {
		match self.op(Op::Crossed { wire }) {
			Reply::Crossed(all) => all,
			other => panic!("{other:?}"),
		}
	}

	/// Prints what crossed each connection, to look into a case.
	pub fn dump(&mut self, wires: u64) {
		for wire in 0..wires {
			for Crossed { is_client, stream, act } in self.crossed(wire) {
				let who = if is_client { "client" } else { "server" };
				match act {
					Act::Open { .. } => {}
					Act::Write(bytes) => {
						let shown: String = bytes.iter().take(80).map(|byte| format!("{byte:02x}")).collect();
						eprintln!("{wire} {who} {stream}: {shown}");
					}
					other => eprintln!("{wire} {who} {stream}: {other:?}"),
				}
			}
		}
	}

	/// Every session is as it should be.
	pub fn is_fine(&mut self) {
		for wire in self.wires.clone() {
			assert_eq!(self.code(wire), None, "session {wire} closed");
		}
	}

	pub fn close(mut self) {
		self.shut();
	}

	fn shut(&mut self) {
		self.is_closed = true;
		assert!(self.net.close(), "something leaked");
	}
}

impl Drop for Air {
	fn drop(&mut self) {
		if !self.is_closed && !std::thread::panicking() {
			self.shut();
		}
	}
}

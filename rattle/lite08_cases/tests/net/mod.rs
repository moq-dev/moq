//! Nodes and taps joined by connections whose every packet waits for the test to deliver it. Each stream keeps its order, but
//! streams pass each other.
//!
//! What a tap got is compared with what the publisher made, which [`Truth`] has.
#![allow(dead_code)]

use std::collections::{BTreeMap, VecDeque};

use lite08_cases::{
	Cut, Did, Do, End, Finish, In, Mode, Msg, Node, Note, Op, Order, Out, Piece, Prev, Reply, Side, Start, State, Tap,
	Track, Verdict,
};

/// How long the frames of [`Net::frames`] are, which is longer than any message here.
const LEN: usize = 40;
pub const DONE: State = State::Complete { end_ts: None };
pub const CANCELLED: u32 = 0x1;
pub const PROTOCOL_VIOLATION: u32 = 0x3;
pub const NOT_SUPPORTED: u32 = 0x30;
pub const UNROUTABLE: u32 = 0x36;
pub const TOO_FAR_BEHIND: u32 = 0x5;
pub const SKIP: u32 = 0x3a;
pub const UNAUTHORIZED: u32 = 0x3b;

/// What the publisher made: each group's frames, and its end.
pub type Truth = BTreeMap<u64, (Vec<Piece>, Option<State>)>;

pub enum Peer {
	Node(Box<Node>),
	Tap(Box<Tap>, Vec<Note>),
}

enum Item {
	Open(bool),
	Bytes(Vec<u8>),
	Fin,
	Reset(u32),
	Stop(u32),
	Datagram(Vec<u8>),
	Msg(Msg),
}

/// What is on its way to one end.
#[derive(Default)]
struct Pipe {
	/// By stream, as whoever gets it calls it. `None` is for what is on no stream.
	queues: BTreeMap<Option<u64>, VecDeque<Item>>,
	/// What came and wasn't taken, and whether that is all.
	left: BTreeMap<u64, (Vec<u8>, bool)>,
}

pub struct Link {
	pub ends: [usize; 2],
	/// What each end calls it.
	pub names: [u64; 2],
	/// To each of the ends.
	pipes: [Pipe; 2],
	pub is_alive: bool,
	/// Nothing arrives at this end for now.
	pub is_held: [bool; 2],
	/// Streams whose items are held at this end (for selective congestion / delayed-accept schedules).
	pub held_streams: [std::collections::BTreeSet<u64>; 2],
	/// With what code each end closed the session.
	pub closed: [Option<u32>; 2],
	/// The second end may have nothing for now.
	is_revoked: bool,
}

pub struct Net {
	pub ends: Vec<Peer>,
	pub links: Vec<Link>,
	pub truth: Truth,
	/// The most bytes that arrive at a time.
	pub chunk: usize,
	/// What a mesh says of its routes is still on its way.
	pub are_routes_held: bool,
	/// How many bytes each end got.
	pub bytes: Vec<usize>,
	/// What arrived, for whoever looks into a failure.
	pub log: Vec<String>,
}

impl Net {
	pub fn new() -> Net {
		Net {
			ends: Vec::new(),
			links: Vec::new(),
			truth: Truth::new(),
			chunk: usize::MAX,
			are_routes_held: false,
			bytes: Vec::new(),
			log: Vec::new(),
		}
	}

	/// A relay of this name. A tap that has a part in a mesh has one too.
	pub fn node(&mut self, name: u64, capacity: u64) -> usize {
		self.end(Peer::Node(Box::new(Node::new(name, capacity, true))))
	}

	fn end(&mut self, end: Peer) -> usize {
		self.ends.push(end);
		self.bytes.push(0);
		self.ends.len() - 1
	}

	/// The publisher, which is end 0.
	pub fn publisher(track: Track) -> Net {
		let mut net = Net::new();
		let node = net.node(1, 1 << 20);
		net.op(node, Op::Publish(track));
		net
	}

	pub fn op(&mut self, end: usize, op: Op) -> Reply {
		let Peer::Node(node) = &mut self.ends[end] else { panic!("{end} is a tap") };
		let reply = node.take(op);
		self.collect(end);
		reply
	}

	pub fn tap(&mut self, end: usize, what: Do) -> Did {
		let Peer::Tap(tap, notes) = &mut self.ends[end] else { panic!("{end} is a node") };
		let did = tap.take(what);
		notes.extend(tap.notes());
		self.collect(end);
		did
	}

	/// The stream of a request.
	pub fn ask(&mut self, end: usize, what: Do) -> u64 {
		match self.tap(end, what) {
			Did::Done(stream) => stream,
			Did::Refused => panic!("refused"),
		}
	}

	pub fn notes(&self, end: usize) -> &[Note] {
		let Peer::Tap(_, notes) = &self.ends[end] else { panic!("{end} is a node") };
		notes
	}

	fn link(&mut self, ends: [usize; 2], names: [u64; 2]) -> usize {
		self.links.push(Link {
			ends,
			names,
			pipes: Default::default(),
			is_alive: true,
			is_held: [false; 2],
			held_streams: Default::default(),
			closed: [None; 2],
			is_revoked: false,
		});
		self.links.len() - 1
	}

	/// Two relays. Each calls the session by the name of the other.
	pub fn mesh(&mut self, a: (usize, u64), b: (usize, u64)) -> usize {
		let link = self.link([a.0, b.0], [b.1, a.1]);
		for (at, (end, me), peer) in [(0, a, b.1), (1, b, a.1)] {
			let name = self.links[link].names[at];
			self.op(end, Op::Connect { link: name, side: Side::Mesh { me, peer: Some(peer) } });
			self.op(end, Op::Allow { link: name, is_allowed: true });
		}
		link
	}

	/// This end of a mesh's connection leaves. The other one is told by the link, which isn't here.
	pub fn leave(&mut self, at: usize, side: usize) {
		let (ends, names) = (self.links[at].ends, self.links[at].names);
		self.op(ends[side], Op::Leave { link: names[side] });
		self.op(ends[1 - side], Op::Left { link: names[1 - side] });
	}

	/// Two relays, or a relay and its publisher, over moq-lite-08. The first is the server.
	pub fn edge(&mut self, a: (usize, u64), b: (usize, u64)) -> usize {
		let link = self.link([a.0, b.0], [b.1, a.1]);
		for (end, name, side) in [(a.0, b.1, Side::Server), (b.0, a.1, Side::Client)] {
			self.op(end, Op::Connect { link: name, side });
			self.op(end, Op::Allow { link: name, is_allowed: true });
		}
		link
	}

	/// A client of this node, which said its first words. The node has yet to [allow](Net::allow) it anything.
	pub fn client(&mut self, node: usize) -> usize {
		let name = 100 + self.links.len() as u64;
		let tap = self.end(Peer::Tap(Box::new(Tap::new(Side::Client)), Vec::new()));
		self.link([node, tap], [name, 0]);
		self.op(node, Op::Connect { link: name, side: Side::Server });
		self.tap(tap, Do::Start);
		self.tap(tap, Do::Decide { verdict: everything(), is_decided: true });
		tap
	}

	pub fn allow(&mut self, tap: usize, is_allowed: bool) {
		let link = self.link_of(tap);
		let (node, name) = (self.links[link].ends[0], self.links[link].names[0]);
		self.links[link].is_revoked = !is_allowed;
		self.op(node, Op::Allow { link: name, is_allowed });
	}

	pub fn link_of(&self, tap: usize) -> usize {
		self.links.iter().position(|it| it.ends[1] == tap).unwrap()
	}

	/// The end of a mesh that is a tap.
	pub fn relay_tap(&mut self, node: (usize, u64), me: u64) -> usize {
		let side = Side::Mesh { me, peer: Some(node.1) };
		let tap = self.end(Peer::Tap(Box::new(Tap::new(side)), Vec::new()));
		self.link([node.0, tap], [me, 0]);
		self.op(node.0, Op::Connect { link: me, side: Side::Mesh { me: node.1, peer: Some(me) } });
		self.op(node.0, Op::Allow { link: me, is_allowed: true });
		tap
	}

	// ---- The publisher

	pub fn group(&mut self, key: u64) {
		self.truth.insert(key, (Vec::new(), None));
		self.op(0, Op::Group { key });
	}

	pub fn frame(&mut self, key: u64, piece: Piece) {
		self.truth.get_mut(&key).unwrap().0.push(piece.clone());
		self.op(0, Op::Frame { key, piece });
	}

	/// So many frames that nobody else has.
	pub fn frames(&mut self, key: u64, count: u64) {
		for _ in 0..count {
			let index = self.truth[&key].0.len() as u64;
			self.frame(key, piece(key, index, LEN));
		}
	}

	pub fn finish_group(&mut self, key: u64) {
		self.truth.get_mut(&key).unwrap().1 = Some(DONE);
		self.op(0, Op::End { key, state: DONE });
	}

	pub fn finish_group_at(&mut self, key: u64, end_ts: u64) {
		let state = State::Complete { end_ts: Some(end_ts) };
		self.truth.get_mut(&key).unwrap().1 = Some(state);
		self.op(0, Op::End { key, state });
	}

	pub fn whole(&mut self, key: u64, frames: u64) {
		self.group(key);
		self.frames(key, frames);
		self.finish_group(key);
	}

	// ---- What is on its way

	/// Puts what an end has to say on its way, which makes room for more.
	fn collect(&mut self, end: usize) {
		while self.gather(end) {
			if let Peer::Node(node) = &mut self.ends[end] {
				node.take(Op::Advance(0));
			}
		}
	}

	/// False if there was nothing.
	fn gather(&mut self, end: usize) -> bool {
		let mut is_any = false;
		for at in 0..self.links.len() {
			let Some(side) = self.links[at].ends.iter().position(|it| *it == end) else { continue };
			let (outs, msgs) = match &mut self.ends[end] {
				Peer::Node(node) => node.out(self.links[at].names[side]),
				Peer::Tap(tap, _) => (tap.out(), Vec::new()),
			};
			is_any |= !outs.is_empty() || !msgs.is_empty();
			let mut resumed = Vec::new();
			for out in outs {
				let link = &mut self.links[at];
				if side == 0 && link.is_revoked {
					let is_content = match &out {
						Out::Write { bytes, .. } => bytes.len() >= LEN,
						Out::Datagram(_) => true,
						_ => false,
					};
					assert!(!is_content, "{out:?} after the grant was gone");
				}
				let to = &mut link.pipes[1 - side].queues;
				let mut put = |stream: Option<u64>, item| to.entry(stream.map(|it| it ^ 1)).or_default().push_back(item);
				match out {
					Out::Open { stream, is_bidi, .. } => put(Some(stream), Item::Open(is_bidi)),
					Out::Rank { stream, rank } => self.log.push(format!("{end} ranks {stream}: {rank:?}")),
					Out::Write { stream, bytes } => {
						for some in bytes.chunks(self.chunk) {
							put(Some(stream), Item::Bytes(some.to_vec()));
						}
					}
					Out::End { stream, code: None } => put(Some(stream), Item::Fin),
					Out::End { stream, code: Some(code) } => {
						let queue = to.entry(Some(stream ^ 1)).or_default();
						queue.retain(|it| matches!(it, Item::Open(_)));
						queue.push_back(Item::Reset(code));
					}
					Out::Stop { stream, code } => put(Some(stream), Item::Stop(code)),
					Out::Datagram(bytes) => put(None, Item::Datagram(bytes)),
					Out::Close { code } => {
						link.closed[side].get_or_insert(code);
					}
					Out::Resume { stream } => resumed.push(stream),
				}
			}
			for msg in msgs {
				self.links[at].pipes[1 - side].queues.entry(None).or_default().push_back(Item::Msg(msg));
			}
			if self.links[at].is_alive && self.links[at].closed[side].is_some() {
				self.cut(at);
				return true;
			}
			for stream in resumed {
				if self.links[at].is_alive {
					self.offer(at, side, stream);
				}
			}
		}
		is_any
	}

	/// Lists queued unidirectional streams currently waiting in `link`'s pipe to `side`.
	pub fn pending_uni_streams(&self, at: usize, side: usize) -> Vec<u64> {
		let mut streams = Vec::new();
		for (stream, queue) in &self.links[at].pipes[side].queues {
			if let (Some(stream), Some(Item::Open(false))) = (*stream, queue.front()) {
				streams.push(stream);
			}
		}
		streams
	}

	/// Which streams have something for someone.
	pub fn ready(&self) -> Vec<(usize, usize, Option<u64>)> {
		let mut ready = Vec::new();
		for (at, link) in self.links.iter().enumerate() {
			for side in 0..2 {
				if !link.is_alive || link.is_held[side] {
					continue;
				}
				for (stream, queue) in &link.pipes[side].queues {
					if let Some(id) = stream {
						if link.held_streams[side].contains(id) {
							continue;
						}
					}
					let is_held = self.are_routes_held && matches!(queue.front(), Some(Item::Msg(_)));
					if !queue.is_empty() && !is_held {
						ready.push((at, side, *stream));
					}
				}
			}
		}
		ready
	}

	fn hear(&mut self, at: usize, side: usize, what: In) -> usize {
		let (end, name) = (self.links[at].ends[side], self.links[at].names[side]);
		self.log.push(format!("{end} from {name}: {what:?}"));
		match &mut self.ends[end] {
			Peer::Node(node) => match node.take(Op::Hear { link: name, what }) {
				Reply::Took(took) => took as usize,
				other => panic!("{other:?}"),
			},
			Peer::Tap(tap, notes) => {
				let did = tap.take(Do::Hear(what));
				notes.extend(tap.notes());
				match did {
					Did::Done(took) => took as usize,
					Did::Refused => 0,
				}
			}
		}
	}

	/// What came of a stream and wasn't taken yet.
	fn offer(&mut self, at: usize, side: usize, stream: u64) {
		let Some((bytes, is_last)) = self.links[at].pipes[side].left.get(&stream).cloned() else { return };
		let took = self.hear(at, side, In::Bytes { stream, bytes, is_last });
		if let Some((left, _)) = self.links[at].pipes[side].left.get_mut(&stream) {
			left.drain(..took);
		}
		let end = self.links[at].ends[side];
		self.collect(end);
	}

	pub fn deliver(&mut self, (at, side, stream): (usize, usize, Option<u64>)) {
		let link = &mut self.links[at];
		let (end, from, name) = (link.ends[side], link.ends[1 - side], link.names[side]);
		let item = link.pipes[side].queues.get_mut(&stream).and_then(VecDeque::pop_front).expect("nothing to deliver");
		let what = match (item, stream) {
			(Item::Msg(msg), _) => {
				if let Peer::Node(_) = self.ends[end] {
					self.op(end, Op::Route { link: name, msg });
				}
				return;
			}
			(Item::Datagram(bytes), _) => In::Datagram(bytes),
			(Item::Open(is_bidi), Some(stream)) => In::Open { stream, is_bidi },
			(Item::Bytes(bytes), Some(stream)) => {
				self.bytes[end] += bytes.len();
				link.pipes[side].left.entry(stream).or_default().0.extend(bytes);
				return self.offer(at, side, stream);
			}
			(Item::Fin, Some(stream)) => {
				link.pipes[side].left.entry(stream).or_default().1 = true;
				let back = link.names[1 - side];
				self.offer(at, side, stream);
				if self.links[at].is_alive && matches!(self.ends[from], Peer::Node(_)) {
					self.op(from, Op::Acked { link: back, stream: stream ^ 1 });
				}
				return;
			}
			(Item::Reset(code), Some(stream)) => In::Reset { stream, code },
			(Item::Stop(code), Some(stream)) => In::Stopped { stream, code },
			(_, None) => panic!("not on a stream"),
		};
		self.hear(at, side, what);
		self.collect(end);
	}

	pub fn is_quiet(&self) -> bool {
		self.ready().is_empty()
	}

	/// All that is on its way arrives, and all that comes of that.
	pub fn run(&mut self) {
		for _ in 0..200_000 {
			let Some(first) = self.ready().first().copied() else { return };
			self.deliver(first);
		}
		panic!("it never ends");
	}

	/// The same in an order that `seed` says.
	pub fn shuffle(&mut self, seed: u64) {
		let mut state = seed | 1;
		for _ in 0..200_000 {
			let ready = self.ready();
			if ready.is_empty() {
				return;
			}
			state ^= state << 13;
			state ^= state >> 7;
			state ^= state << 17;
			self.deliver(ready[state as usize % ready.len()]);
		}
		panic!("it never ends");
	}

	/// All that is on its way now to one end of a connection arrives, which is half a round trip.
	pub fn flight(&mut self, at: usize, side: usize) {
		let mut counts: Vec<_> =
			self.links[at].pipes[side].queues.iter().map(|(stream, queue)| (*stream, queue.len())).collect();
		counts.retain(|it| it.1 > 0);
		for (stream, count) in counts {
			for _ in 0..count {
				if self.links[at].pipes[side].queues.get(&stream).is_some_and(|it| !it.is_empty()) {
					self.deliver((at, side, stream));
				}
			}
		}
	}

	/// The connection is gone, with all that was on its way.
	pub fn cut(&mut self, at: usize) {
		let link = &mut self.links[at];
		link.is_alive = false;
		link.pipes = Default::default();
		let (ends, names) = (link.ends, link.names);
		for side in 0..2 {
			if let Peer::Node(node) = &mut self.ends[ends[side]] {
				node.take(Op::Cut { link: names[side] });
				self.collect(ends[side]);
			}
		}
	}

	/// No session ended.
	pub fn assert_open(&self) {
		for (at, link) in self.links.iter().enumerate() {
			assert!(link.is_alive, "connection {at}: {:?} after {:#?}", link.closed, self.log);
		}
	}

	/// Each gives back all that it held.
	pub fn close(&mut self) {
		for (at, end) in self.ends.iter_mut().enumerate() {
			let is_clean = match end {
				Peer::Node(node) => node.close(),
				Peer::Tap(tap, _) => tap.close(),
			};
			assert!(is_clean, "end {at} leaked");
		}
	}

	/// What a tap has of a subscription (live or bounded), by group. Checks each frame against `self.truth` and that none came
	/// twice or out of turn.
	pub fn live(&self, tap: usize, source: u64) -> BTreeMap<u64, Seen> {
		let mut groups: BTreeMap<u64, Seen> = BTreeMap::new();
		for note in self.notes(tap) {
			match note {
				Note::Open { source: it, key, first, .. } if *it == source => {
					let seen = Seen { first: *first, next: *first, end: None };
					assert!(groups.insert(*key, seen).is_none(), "group {key} came twice");
				}
				Note::Frame { source: it, key, piece } if *it == source => {
					let seen = groups.get_mut(key).unwrap_or_else(|| panic!("a frame of group {key} before that"));
					let made = self.truth[key].0.get(seen.next as usize);
					assert!(made.is_some_and(|made| is_same(made, piece)), "frame {} of {key}: {piece:?}", seen.next);
					assert_eq!(seen.end, None, "a frame of group {key} after its end");
					seen.next += 1;
				}
				Note::End { source: it, key, finish } if *it == source => {
					groups.get_mut(key).unwrap().end = Some(*finish);
				}
				_ => {}
			}
		}
		for (key, seen) in &groups {
			if let Some(Finish::Whole { .. }) = seen.end {
				assert_eq!(seen.next, self.truth[key].0.len() as u64, "group {key} lacks frames");
			}
		}
		groups
	}

	/// Order in which groups completed (`Note::End`) for `source`.
	pub fn completion_order(&self, tap: usize, source: u64) -> Vec<u64> {
		self.notes(tap)
			.iter()
			.filter_map(|it| match it {
				Note::End { source: s, key, .. } if *s == source => Some(*key),
				_ => None,
			})
			.collect()
	}

	/// Whether a tap was told that this group doesn't come.
	pub fn is_dropped(&self, tap: usize, id: u64, key: u64) -> bool {
		self.notes(tap).iter().any(|it| match it {
			Note::Drop { source, start, end, .. } => *source == id && (*start..*end).contains(&key),
			_ => false,
		})
	}

	/// All `SUBSCRIBE_DROP` spans received for `id`: `(start, end, permanent)`.
	pub fn drops(&self, tap: usize, id: u64) -> Vec<(u64, u64, bool)> {
		let mut all: Vec<_> = self
			.notes(tap)
			.iter()
			.filter_map(|it| match it {
				Note::Drop { source, start, end, permanent } if *source == id => Some((*start, *end, *permanent)),
				_ => None,
			})
			.collect();
		all.sort();
		all
	}

	/// Metadata from `SUBSCRIBE_OK`: `(start, end, track_end, largest)`.
	pub fn opened(&self, tap: usize, id: u64) -> Option<(Option<u64>, Option<u64>, Option<u64>, Option<u64>)> {
		self.notes(tap).iter().find_map(|it| match it {
			Note::Opened { source, start, end, track_end, largest, .. } if *source == id => {
				Some((*start, *end, *track_end, *largest))
			}
			_ => None,
		})
	}

	/// Whether `source` finished cleanly (`Note::Finish`), returning `(is_track_end, last_key, end_ts)`.
	pub fn finished(&self, tap: usize, id: u64) -> Option<(bool, Option<u64>, Option<u64>)> {
		self.notes(tap).iter().find_map(|it| match it {
			Note::Finish { source, is_track_end, last_key, end_ts } if *source == id => {
				Some((*is_track_end, *last_key, *end_ts))
			}
			_ => None,
		})
	}

	/// For a bounded subscription, returns the keys of all groups received once `Note::Finish` arrived.
	/// Verifies every group against `self.truth` via `self.live`.
	pub fn pulled(&self, tap: usize, source: u64) -> Option<Vec<u64>> {
		self.finished(tap, source)?;
		let live = self.live(tap, source);
		Some(live.into_keys().collect())
	}

	/// Why a subscription, or one to datagrams, was reset.
	pub fn ended(&self, tap: usize, id: u64) -> Option<u32> {
		self.notes(tap).iter().find_map(|it| match it {
			Note::Failed { source, code } | Note::DatagramsOver { source, code: Some(code) } if *source == id => Some(*code),
			_ => None,
		})
	}

	/// The peer that this end last got a stream of groups from.
	pub fn through(&self, end: usize) -> usize {
		let from = format!("{end} from ");
		let last = self.log.iter().rev().find_map(|it| {
			let (name, what) = it.strip_prefix(&from)?.split_once(": ")?;
			(what.starts_with("Open") && what.contains("is_bidi: false")).then(|| name.parse::<usize>().unwrap())
		});
		last.expect("no groups") - 1
	}

	/// The last path that came on this stream.
	pub fn path(&self, tap: usize, stream: u64) -> Option<&[u64]> {
		self.notes(tap).iter().rev().find_map(|it| match it {
			Note::Path { stream: at, relays } if *at == stream => Some(&relays[..]),
			_ => None,
		})
	}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Seen {
	pub first: u64,
	pub next: u64,
	pub end: Option<Finish>,
}

pub fn everything() -> Verdict {
	Verdict::Grant { publish: vec![String::new()], subscribe: vec![String::new()] }
}

pub fn plain() -> Track {
	Track { max_age: None, deflate: false, ext: None }
}

/// Whether a frame came as it was made. In a group where others have an `ext`, an empty one stands for none.
pub fn is_same(made: &Piece, came: &Piece) -> bool {
	let of = |it: &Piece| Piece { ext: Some(it.ext.clone().unwrap_or_default()), ..it.clone() };
	of(made) == of(came)
}

/// A frame whose bytes no other one has.
pub fn piece(key: u64, index: u64, len: usize) -> Piece {
	let bytes = (0..len as u64).map(|at| (key * 31 + index * 7 + at) as u8).collect();
	Piece { ts: key + index, bytes, inflated: None, ext: None }
}

pub fn subscribe_full(
	source: u64,
	start: Start,
	end: End,
	mode: Mode,
	order: Order,
	priority: i8,
	max_delay: Option<u64>,
) -> Do {
	Do::Subscribe { source, path: "cam".into(), track: "video".into(), start, end, mode, order, priority, max_delay }
}

pub fn subscribe(source: u64) -> Do {
	subscribe_full(source, Start::Latest, End::None, Mode::Payload, Order::Ascending, 0, None)
}

pub fn from(source: u64, start: Option<(u64, u64)>) -> Do {
	let start = match start {
		Some((group, frame)) => Start::Position { group, frame },
		None => Start::Latest,
	};
	subscribe_full(source, start, End::None, Mode::Payload, Order::Ascending, 0, None)
}

pub fn pull(source: u64, start: Start, end: End) -> Do {
	subscribe_full(source, start, end, Mode::Payload, Order::Ascending, 0, None)
}

pub fn info_probe(source: u64, start: Start, end: End, order: Order) -> Do {
	subscribe_full(source, start, end, Mode::Info, order, 0, None)
}

pub fn before(key: u64) -> Prev {
	if key == 0 { Prev::First } else { Prev::Group(key - 1) }
}

pub const CUT: State = State::Incomplete(Cut::Truncated);

/// A publisher and so many relays in a row, each a hop further. The name of each is its number and one.
pub fn chain(track: Track, relays: usize) -> Net {
	let mut net = Net::publisher(track);
	for at in 0..relays {
		let node = net.node(at as u64 + 2, 1 << 20);
		net.mesh((node - 1, node as u64), (node, node as u64 + 1));
	}
	net.run();
	net
}

/// The publisher, two relays beside each other, and one behind both. The connections to that are 2 and 3.
pub fn diamond(track: Track) -> Net {
	let mut net = Net::publisher(track);
	for name in 2..=4 {
		net.node(name, 1 << 20);
	}
	for (a, b) in [(0, 1), (0, 2), (1, 3), (2, 3)] {
		net.mesh((a, a as u64 + 1), (b, b as u64 + 1));
	}
	net.run();
	net
}

/// A client that may do anything.
pub fn viewer(net: &mut Net, node: usize) -> usize {
	let tap = net.client(node);
	net.allow(tap, true);
	net.run();
	tap
}

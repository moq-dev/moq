//! Nodes that are linked by pipes, each driven as rs/moq-net drives one: a session is locked before a track, and that before
//! the origin.

#![allow(dead_code)]

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use moq_host::{
	End, Finish, Freed, Got, Need, Order, Origin, Out, Prev, Read, Served, Session, Since, Stir, Track, Wake, Want,
	Wrote,
};

/// More than anything here does before it waits.
const ROUNDS: usize = 10_000;

struct Link {
	session: Session,
	/// The node and the session at the other end.
	peer: (usize, u64),
	out: VecDeque<Out>,
	ready: BTreeSet<(u32, usize)>,
	is_over: bool,
}

pub struct Node {
	pub origin: Origin,
	tracks: BTreeMap<u32, Track>,
	links: BTreeMap<u64, Link>,
	/// The last group of each track that is published here.
	wrote: BTreeMap<u32, u64>,
	pub now: u64,
	/// What a peer without tokens may publish and subscribe to.
	pub admits: Option<(Vec<String>, Vec<String>)>,
	/// The tokens that peers presented.
	pub tokens: Vec<Vec<u8>>,
	/// The path that each of them came with.
	pub paths: Vec<Option<String>>,
}

impl Node {
	fn new(name: u64) -> Self {
		Node {
			origin: Origin::new(name, 1).expect("a node"),
			tracks: BTreeMap::new(),
			links: BTreeMap::new(),
			wrote: BTreeMap::new(),
			now: 1,
			admits: Some((vec![String::new()], vec![String::new()])),
			tokens: Vec::new(),
			paths: Vec::new(),
		}
	}

	fn track(&mut self, number: u32) -> &mut Track {
		let origin = &mut self.origin;
		self.tracks
			.entry(number)
			.or_insert_with(|| Track::new(origin, number, 1 << 20, 4096, 1024).expect("a track"))
	}

	/// Does all that a track wants of others, after any call of it.
	fn settle(&mut self, number: u32) {
		for round in 0.. {
			assert!(round < ROUNDS, "track {number} is never quiet");
			let Some(track) = self.tracks.get_mut(&number) else {
				return;
			};
			if track.step(self.now) {
				track.carry(&mut self.origin, self.now);
			}
			let mut is_busy = false;
			while let Some(conn) = track.errand() {
				is_busy = true;
				match self.links.get_mut(&conn) {
					Some(link) if !link.is_over => track.run(&mut link.session, &mut self.origin, self.now),
					_ => track.left(conn, &mut self.origin, self.now),
				}
			}
			while let Some(wake) = track.woken() {
				if let Wake::Session { conn, reader } = wake {
					if let Some(link) = self.links.get_mut(&conn) {
						link.ready.insert((number, reader));
					}
				}
			}
			if track.is_unread() {
				// Here it isn't kept for whoever may come back.
				track.rest(&mut self.origin, self.now);
				is_busy = true;
			}
			if !is_busy && round > 0 {
				return;
			}
		}
	}

	fn stir(&mut self) -> bool {
		let mut is_busy = false;
		while let Some(stir) = self.origin.stir() {
			is_busy = true;
			match stir {
				Stir::Track { number, ticket } => {
					if let Some(track) = self.tracks.get_mut(&number) {
						track.routed(ticket, &mut self.origin, self.now);
						self.settle(number);
					}
				}
				Stir::Vet { number } => {
					if let Some(track) = self.tracks.get_mut(&number) {
						track.vet();
						self.settle(number);
					}
				}
				Stir::Session { conn } => {
					if let Some(link) = self.links.get_mut(&conn) {
						link.session.close();
					}
				}
			}
		}
		is_busy
	}

	fn hear(&mut self, conn: u64) -> bool {
		let mut is_busy = false;
		for _ in 0..ROUNDS {
			let Some(link) = self.links.get_mut(&conn) else {
				return is_busy;
			};
			if link.is_over {
				return is_busy;
			}
			match link.session.hear(&mut self.origin, self.now) {
				Need::Nothing => return is_busy,
				Need::Again | Need::Leave { .. } => {}
				Need::Act(number) => {
					// Nobody has it yet, so it may be let go of just now.
					if self.is_idle(number) {
						let mut track = self.tracks.remove(&number).unwrap();
						assert!(track.close(&mut self.origin, self.now));
					}
					self.track(number);
					let (link, track) = (
						self.links.get_mut(&conn).unwrap(),
						self.tracks.get_mut(&number).unwrap(),
					);
					link.session.act(track, &mut self.origin, self.now);
					// Its groups may have waited for that.
					link.session.resume(track, &mut self.origin, self.now);
					self.settle(number);
				}
				Need::Verdict { stream, token, path } => {
					self.paths.push(path);
					self.tokens.push(token.clone());
					let all = token.is_empty().then(|| (vec![String::new()], vec![String::new()]));
					link.session.verdict(&mut self.origin, stream, all);
				}
				Need::Admit { .. } => link.session.admit(&mut self.origin, self.admits.clone()),
				Need::Closed => self.leave(conn),
				Need::Read(_) => unreachable!("only what came needs that"),
			}
			is_busy = true;
		}
		panic!("session {conn} is never quiet");
	}

	/// Reads on what is due.
	fn resume(&mut self, conn: u64) -> bool {
		let now = self.now;
		let Some(link) = self.links.get_mut(&conn).filter(|link| !link.is_over) else {
			return false;
		};
		let due = link.session.due(now);
		for number in &due {
			let link = self.links.get_mut(&conn).unwrap();
			if let Some(track) = self.tracks.get_mut(number) {
				link.session.resume(track, &mut self.origin, now);
				self.settle(*number);
			}
		}
		!due.is_empty()
	}

	fn leave(&mut self, conn: u64) {
		let Some(link) = self.links.get_mut(&conn) else { return };
		link.is_over = true;
		link.session.leave(&mut self.origin);
		while let Some(number) = self.links.get(&conn).and_then(|link| link.session.tied()) {
			let link = self.links.get_mut(&conn).unwrap();
			let track = self.tracks.get_mut(&number);
			link.session.untie(number, track, &mut self.origin, self.now);
			self.settle(number);
		}
	}

	fn serve(&mut self, conn: u64) -> bool {
		let mut is_busy = false;
		for _ in 0..ROUNDS {
			let Some(link) = self.links.get_mut(&conn) else {
				return is_busy;
			};
			if link.is_over {
				return is_busy;
			}
			let Some((number, reader)) = link.ready.pop_first() else {
				return is_busy;
			};
			is_busy = true;
			let Some(track) = self.tracks.get_mut(&number) else {
				continue;
			};
			match track.serve(reader, &mut link.session, &self.origin, self.now) {
				Served::Again => {
					link.ready.insert((number, reader));
				}
				Served::Pending | Served::Gone => {}
				Served::Over => track.unserve(reader, &mut link.session, &mut self.origin, self.now),
				Served::Routes => {
					track.attach(reader, &mut self.origin, self.now);
					link.ready.insert((number, reader));
				}
			}
			self.settle(number);
		}
		panic!("session {conn} serves for ever");
	}

	/// Does all there is to do here. Whether that was anything.
	fn turn(&mut self) -> bool {
		let mut is_busy = self.stir();
		let conns: Vec<_> = self.links.keys().copied().collect();
		for conn in conns {
			is_busy |= self.resume(conn);
			is_busy |= self.hear(conn);
			is_busy |= self.serve(conn);
			let link = self.links.get_mut(&conn).unwrap();
			while !link.is_over && link.session.announce(&mut self.origin) {}
			while let Some(out) = link.session.next() {
				is_busy = true;
				if let Out::Write { stream, bytes } | Out::Inflate { stream, bytes, .. } = &out {
					match link.session.wrote(*stream, bytes.len()) {
						Some(Freed::Reader { number, reader }) => {
							link.ready.insert((number, reader));
						}
						// It is asked for that in the next round.
						Some(Freed::Announce) | None => {}
					}
				}
				link.out.push_back(out);
			}
		}
		is_busy
	}

	fn recv(&mut self, conn: u64, stream: u64, bytes: &[u8], is_end: bool) {
		let now = self.now;
		let Some(link) = self.links.get_mut(&conn) else { return };
		if link.is_over {
			return;
		}
		let known = link.session.track_of(stream);
		let need = match known.and_then(|number| self.tracks.get_mut(&number)) {
			Some(track) => link.session.read(track, stream, bytes, is_end, now),
			None => link.session.recv(stream, bytes, is_end, now),
		};
		if let Need::Read(number) = need {
			if let Some(track) = self.tracks.get_mut(&number) {
				link.session.resume(track, &mut self.origin, now);
			}
			self.settle(number);
		}
		if let Some(number) = known {
			self.settle(number);
		}
	}

	fn take(&mut self, conn: u64, out: Out) {
		match out {
			Out::Write { stream, bytes } => self.recv(conn, stream ^ 1, &bytes, false),
			Out::Fin { stream } => self.recv(conn, stream ^ 1, &[], true),
			Out::Reset { stream, .. } => {
				let now = self.now;
				let Some(link) = self.links.get_mut(&conn) else { return };
				if link.is_over {
					return;
				}
				let number = link.session.track_of(stream ^ 1);
				let track = number.and_then(|number| self.tracks.get_mut(&number));
				link.session.reset(track, stream ^ 1, now);
				if let Some(number) = number {
					self.settle(number);
				}
			}
			Out::Stop { stream, .. } => {
				if let Some(link) = self.links.get_mut(&conn) {
					link.session.stopped(stream ^ 1);
				}
			}
			Out::Close { .. } => self.leave(conn),
			Out::Inflate { .. } => panic!("nothing here is compressed"),
			Out::Open { .. } | Out::Tune { .. } | Out::Datagram { .. } => {}
		}
	}

	// ---- What an application does

	pub fn publish(&mut self, path: &str, identity: &str, track: &str) -> u32 {
		self.origin.publish(path, identity).expect("a broadcast");
		let number = self.origin.number(path, identity, track).expect("a track");
		let now = self.now;
		self.track(number);
		let track = self.tracks.get_mut(&number).unwrap();
		assert!(track.publish(&mut self.origin, 0, 1000, None, false, now));
		self.settle(number);
		number
	}

	pub fn write(&mut self, number: u32, key: u64, frames: &[&[u8]]) {
		let now = self.now;
		let prev = self.wrote.insert(number, key).map_or(Prev::First, Prev::Group);
		let track = self.tracks.get_mut(&number).unwrap();
		assert!(track.open(key, prev, now));
		for (index, bytes) in frames.iter().enumerate() {
			assert_eq!(track.append(key, key + index as u64, bytes, now), Wrote::Kept);
		}
		track.end(key, Finish::Whole { end_ts: None }, now);
		self.settle(number);
	}

	pub fn finish(&mut self, number: u32, last: Option<u64>) {
		let now = self.now;
		self.tracks.get_mut(&number).unwrap().finish(last, None, now);
		self.settle(number);
	}

	/// Reads what is live of whichever broadcast is there.
	pub fn subscribe(&mut self, path: &str, track: &str) -> (u32, usize) {
		self.subscribe_from(path, track, Since::Live { max_delay: None }, End::None)
	}

	pub fn subscribe_from(&mut self, path: &str, track: &str, start: Since, end: End) -> (u32, usize) {
		let number = self.origin.latest_number(path, track).expect("a broadcast");
		let now = self.now;
		self.track(number);
		let reader = self
			.tracks
			.get_mut(&number)
			.unwrap()
			.subscribe(&mut self.origin, want(start, end), now)
			.expect("a reader");
		self.settle(number);
		(number, reader)
	}

	/// A reader comes and goes before any session hears of it.
	pub fn change_mind(&mut self, path: &str, track: &str) -> u32 {
		let number = self.origin.latest_number(path, track).expect("a broadcast");
		let now = self.now;
		self.track(number);
		let track = self.tracks.get_mut(&number).unwrap();
		let reader = track
			.subscribe(&mut self.origin, want(Since::Oldest, End::None), now)
			.expect("a reader");
		while track.step(now) {
			track.carry(&mut self.origin, now);
		}
		assert!(track.errand().is_some(), "it asks nobody");
		track.leave_here(&mut self.origin, reader, now);
		// The session is still busy.
		track.rest(&mut self.origin, now);
		self.settle(number);
		number
	}

	/// Someone else takes a session away while a track still has something to tell it, and then the track, before the session's own
	/// end. Whether the session then has nothing of it.
	pub fn lose_track(&mut self, conn: u64, (number, reader): (u32, usize)) -> bool {
		let now = self.now;
		let mut track = self.tracks.remove(&number).unwrap();
		track.leave_here(&mut self.origin, reader, now);
		track.rest(&mut self.origin, now);
		while track.step(now) {
			track.carry(&mut self.origin, now);
		}
		while let Some(conn) = track.errand() {
			track.left(conn, &mut self.origin, now);
		}
		assert!(track.is_idle() && track.close(&mut self.origin, now));
		let session = &mut self.links.get_mut(&conn).unwrap().session;
		session.leave(&mut self.origin);
		assert_eq!(session.tied(), Some(number));
		session.untie(number, None, &mut self.origin, now);
		session.tied().is_none()
	}

	/// Hears what a session has until it wants a track, which it doesn't get as the session is over. Whether nothing is left of it.
	pub fn end_before_act(&mut self, conn: u64) -> bool {
		let session = &mut self.links.get_mut(&conn).unwrap().session;
		let number = loop {
			match session.hear(&mut self.origin, self.now) {
				Need::Act(number) => break number,
				Need::Again => {}
				need => panic!("{need:?}"),
			}
		};
		session.leave(&mut self.origin);
		assert_eq!(session.tied(), Some(number));
		assert!(
			Track::new(&mut self.origin, number, 1 << 20, 4096, 1024).is_none(),
			"it is there"
		);
		session.untie(number, None, &mut self.origin, self.now);
		session.tied().is_none()
	}

	/// Whether nobody has or wants anything of a track.
	pub fn is_idle(&self, number: u32) -> bool {
		self.tracks.get(&number).is_some_and(|track| track.is_idle())
	}

	/// How many subscriptions of peers a track has.
	pub fn requests(&self, number: u32) -> usize {
		self.tracks[&number].requests()
	}

	pub fn unsubscribe(&mut self, (number, reader): (u32, usize)) {
		let now = self.now;
		self.tracks
			.get_mut(&number)
			.unwrap()
			.leave_here(&mut self.origin, reader, now);
		self.settle(number);
	}

	pub fn poll(&mut self, (number, reader): (u32, usize)) -> Got {
		let now = self.now;
		let got = loop {
			match self.tracks.get_mut(&number).unwrap().poll(reader, now) {
				Got::Again => {}
				got => break got,
			}
		};
		self.settle(number);
		got
	}

	/// The frames of a group that the reader got, as far as they are here, and whether it is whole.
	pub fn frames(&mut self, (number, reader): (u32, usize), key: u64) -> (Vec<Vec<u8>>, bool) {
		let mut frames = Vec::new();
		let is_whole = loop {
			let mut bytes = Vec::new();
			match self
				.tracks
				.get_mut(&number)
				.unwrap()
				.read(reader, key, self.now, &mut bytes)
			{
				Read::Frame { .. } => frames.push(bytes),
				Read::End { is_complete, .. } => break is_complete,
				Read::Lost | Read::Pending => break false,
			}
		};
		self.settle(number);
		(frames, is_whole)
	}

	/// Gives everything back. Whether that was all.
	pub fn close(&mut self) -> bool {
		let conns: Vec<_> = self.links.keys().copied().collect();
		for conn in conns {
			self.leave(conn);
		}
		let mut is_clean = true;
		for (_, mut track) in std::mem::take(&mut self.tracks) {
			is_clean &= track.close(&mut self.origin, self.now);
		}
		is_clean && self.origin.waiting() == 0 && self.origin.permits() == 0
	}
}

pub struct Net {
	pub nodes: Vec<Node>,
	/// The streams that both sides write on come first, as they may.
	pub is_reordered: bool,
	/// The nodes that nothing gets to any more.
	pub deaf: BTreeSet<usize>,
	/// What they didn't get.
	pub unheard: Vec<(usize, Out)>,
	next: u64,
}

impl Net {
	pub fn new(count: usize) -> Self {
		Net {
			nodes: (0..count).map(|at| Node::new(at as u64 + 1)).collect(),
			is_reordered: false,
			deaf: BTreeSet::new(),
			unheard: Vec::new(),
			next: 0,
		}
	}

	/// The first one dials.
	pub fn link(&mut self, client: usize, server: usize, version: u64, is_relay: bool) -> u64 {
		self.dial(client, server, &[version], is_relay, 1, None)
	}

	/// The same, for the first of these versions, over a way that costs so much. The client presents a token at once.
	pub fn dial(
		&mut self,
		client: usize,
		server: usize,
		versions: &[u64],
		is_relay: bool,
		cost: u64,
		token: Option<&[u8]>,
	) -> u64 {
		let conn = self.next;
		self.next += 1;
		for (at, other, is_client) in [(client, server, true), (server, client, false)] {
			let node = &mut self.nodes[at];
			let mut session = Session::new(
				&mut node.origin,
				conn,
				versions.to_vec(),
				is_relay,
				is_client,
				cost,
				conn * 2 + 1,
			)
			.expect("a version");
			if let (Some(token), true) = (token, is_client) {
				session.present(token);
			}
			let link = Link {
				session,
				peer: (other, conn),
				out: VecDeque::new(),
				ready: BTreeSet::new(),
				is_over: false,
			};
			node.links.insert(conn, link);
		}
		self.run();
		conn
	}

	/// Bytes that no session here would send by themselves get to a node.
	pub fn inject(&mut self, node: usize, conn: u64, stream: u64, bytes: &[u8]) {
		let bytes = bytes.to_vec();
		self.nodes[node].take(conn, Out::Write { stream, bytes });
	}

	/// The same for the end of a stream.
	pub fn inject_reset(&mut self, node: usize, conn: u64, stream: u64) {
		self.nodes[node].take(conn, Out::Reset { stream, code: 0 });
	}

	pub fn cut(&mut self, conn: u64) {
		for node in &mut self.nodes {
			node.leave(conn);
			node.links.remove(&conn);
		}
		self.run();
	}

	/// Some time goes by.
	pub fn wait(&mut self, nanos: u64) {
		for node in &mut self.nodes {
			node.now += nanos;
			node.origin.clock(node.now);
			for track in node.tracks.values_mut() {
				track.clock(node.now);
			}
			let numbers: Vec<_> = node.tracks.keys().copied().collect();
			for number in numbers {
				node.settle(number);
			}
		}
		self.run();
	}

	/// Until nobody has anything to do.
	pub fn run(&mut self) {
		for _ in 0..ROUNDS {
			let mut is_busy = false;
			for at in 0..self.nodes.len() {
				is_busy |= self.nodes[at].turn();
				let mut sent = Vec::new();
				for link in self.nodes[at].links.values_mut() {
					let (peer, conn) = link.peer;
					sent.extend(link.out.drain(..).map(|out| (peer, conn, out)));
				}
				if self.is_reordered {
					sent.sort_by_key(|(_, _, out)| match out {
						Out::Write { stream, .. } | Out::Fin { stream } | Out::Reset { stream, .. } => stream / 2 % 2,
						_ => 0,
					});
				}
				for (peer, conn, out) in sent {
					is_busy = true;
					if tracing() {
						eprintln!("{at} -> {peer} {out:?}");
					}
					if self.deaf.contains(&peer) {
						self.unheard.push((peer, out));
					} else {
						self.nodes[peer].take(conn, out);
					}
				}
			}
			if !is_busy {
				return;
			}
		}
		panic!("the net is never quiet");
	}
}

/// Whether to print what goes through the pipes.
fn tracing() -> bool {
	static TRACE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
	*TRACE.get_or_init(|| std::env::var_os("TRACE").is_some())
}

pub fn want(start: Since, end: End) -> Want {
	Want {
		start,
		end,
		priority: 0,
		order: Order::Ascending,
		max_delay: None,
	}
}

//! Nodes that are linked by pipes, each driven as rs/moq-net drives one: a session is locked before a track, and that before
//! the origin.

#![allow(dead_code)]

pub mod raw;

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use moq_host::{
	Cast, Caught, End, Finish, Freed, Got, Governor, List, Listed, Msg, Need, Order, Origin, Out, Prev, Read, Request,
	Served, Session, Since, Stir, Told, Totals, Track, TrackKind, TracksAnswer, Wake, Want, Wrote,
};
use rattle_test_support::Inflater;

/// Miri takes the first alone, for a node of its own takes it seconds.
pub fn few<T>(all: impl IntoIterator<Item = T>) -> impl Iterator<Item = T> {
	all.into_iter().take(if cfg!(miri) { 1 } else { usize::MAX })
}

/// What a peer of moq-lite-07 resets a stream with if it has no way to the broadcast.
pub const UNROUTABLE: u64 = 0x36;

/// More than anything here does before it waits.
const ROUNDS: usize = 10_000;

struct Link {
	session: Session,
	/// The node and the session at the other end.
	peer: (usize, u64),
	out: VecDeque<Out>,
	ready: BTreeSet<(u32, usize)>,
	/// The same for datagram tracks.
	castable: BTreeSet<(u32, usize)>,
	/// The same for lists.
	listable: BTreeSet<(u32, usize)>,
	is_over: bool,
	/// It is the service of a link, which has the routes.
	is_linked: bool,
	/// Of each stream whose peer takes nothing deflated.
	inflaters: BTreeMap<u64, Inflater>,
	/// What came on each stream and wasn't taken yet, and whether it ended.
	came: BTreeMap<u64, (Vec<u8>, bool)>,
	/// The streams that ended here, which the peer has to hear.
	acked: Vec<u64>,
	/// What the link of a service tells its peer of routes.
	routes: Vec<Msg>,
}

impl Link {
	/// The transport has so much more of a stream.
	fn wrote(&mut self, stream: u64, len: usize) -> Option<Freed> {
		let freed = self.session.wrote(stream, len);
		match freed {
			Some(Freed::Reader { number, reader }) => {
				self.ready.insert((number, reader));
			}
			Some(Freed::Lister { number, reader }) => {
				self.listable.insert((number, reader));
			}
			// It is asked for that in the next round.
			Some(Freed::Announce | Freed::Viewer { .. }) | None => {}
		}
		freed
	}
}

/// A draft of moq-transport.
pub const fn moqt(draft: u64) -> u64 {
	0xff00_0000 + draft
}

/// Instead of a version, for the service of a Kixel link.
pub const KIXEL: u64 = 100;

/// All that a session can be of. Miri is slow, so it has one that can't fetch, one that can, and one of each adapter besides.
pub const VERSIONS: &[u64] = if cfg!(miri) {
	&[6, 8, moqt(18)]
} else {
	&[1, 2, 3, 4, 5, 6, 7, 8, KIXEL, moqt(18), moqt(20), moqt(22), moqt(23)]
};

/// What a publisher and a viewer speak: any two of them. Under Miri each kind is there once.
pub fn pairs() -> Vec<(u64, u64)> {
	if cfg!(miri) {
		return vec![(moqt(18), 8), (KIXEL, 6)];
	}
	VERSIONS.iter().flat_map(|up| VERSIONS.iter().map(|down| (*up, *down))).collect()
}

pub struct Node {
	pub origin: Origin,
	tracks: BTreeMap<u32, Track>,
	pub casts: BTreeMap<u32, Cast>,
	pub lists: BTreeMap<u32, List>,
	/// What all tracks here may cache together, if anything says so.
	pub governor: Option<Governor>,
	links: BTreeMap<u64, Link>,
	/// The last group of each track that is published here.
	wrote: BTreeMap<u32, u64>,
	pub now: u64,
	/// What a peer without tokens may publish and subscribe to.
	pub admits: Option<(Vec<String>, Vec<String>)>,
	/// The tokens that peers presented.
	pub tokens: Vec<Vec<u8>>,
	/// What the holder of a token may publish and subscribe to. Without this, only whoever has none may do anything.
	pub grants: fn(&[u8]) -> Option<(Vec<String>, Vec<String>)>,
	/// The tokens that someone is yet to judge, if that takes a while.
	pub unjudged: Option<Vec<(u64, u64, Vec<u8>)>>,
	/// The path that each of them came with.
	pub paths: Vec<Option<String>>,
	/// Datagrams get to their tracks only once all else was heard that came with them.
	pub is_late: bool,
	/// What the publisher here was asked for, by track, and by datagram track.
	pub requests: Vec<(u32, Request)>,
	pub cast_requests: Vec<(u32, Request)>,
	/// What the cache of a track that is made from now on has, and how many slabs of 4 KiB there are for all of its bytes.
	pub cache: u64,
	pub slabs: u32,
	/// Whoever does what a track wants of a session has to lock that first, and others may come before it.
	pub lazy: Option<Random>,
	/// The tracks that wait for that.
	pub late: BTreeSet<u32>,
	/// All that was done here that takes the lock of the origin. Reading its routes doesn't.
	pub locked: Vec<&'static str>,
	/// Whoever gets a stream with these bytes reads no more of it, and how much of which streams the transport has since.
	pub clogs: Option<Vec<u8>>,
	pub clogged: Vec<(u64, u64, usize)>,
}

impl Node {
	fn new(name: u64) -> Self {
		Node {
			origin: Origin::new(name, 1).expect("a node"),
			tracks: BTreeMap::new(),
			casts: BTreeMap::new(),
			lists: BTreeMap::new(),
			governor: None,
			links: BTreeMap::new(),
			wrote: BTreeMap::new(),
			now: 1,
			admits: Some((vec![String::new()], vec![String::new()])),
			tokens: Vec::new(),
			grants: |token| token.is_empty().then(|| (vec![String::new()], vec![String::new()])),
			unjudged: None,
			paths: Vec::new(),
			is_late: false,
			requests: Vec::new(),
			cast_requests: Vec::new(),
			cache: 1 << 20,
			slabs: if cfg!(miri) { 64 } else { 1024 },
			lazy: None,
			late: BTreeSet::new(),
			locked: Vec::new(),
			clogs: None,
			clogged: Vec::new(),
		}
	}

	fn track(&mut self, number: u32) -> &mut Track {
		if !self.tracks.contains_key(&number) {
			let cache = if self.governor.is_some() { 0 } else { self.cache };
			let track = Track::new(&mut self.origin, number, cache, 4096, self.slabs).expect("a track");
			self.tracks.insert(number, track);
			self.govern(number);
		}
		self.tracks.get_mut(&number).unwrap()
	}

	/// Has the governor hear of a track, and visits all that this makes give back or get.
	fn govern(&mut self, number: u32) {
		let Some(governor) = &mut self.governor else { return };
		let mut next = Some(number);
		while let Some(number) = next {
			match self.tracks.get_mut(&number) {
				Some(track) => track.govern(governor),
				None => governor.leave(number),
			}
			assert!(governor.granted() <= governor.totals().capacity);
			next = governor.next();
		}
	}

	fn cast(&mut self, number: u32) -> &mut Cast {
		let origin = &mut self.origin;
		self.casts
			.entry(number)
			.or_insert_with(|| Cast::new(origin, number).expect("a datagram track"))
	}

	/// Does all that a track wants of others, after any call of it, or of the datagram track of its number.
	fn settle(&mut self, number: u32) {
		self.settle_track(number);
		for round in 0.. {
			assert!(round < ROUNDS, "datagram track {number} is never quiet");
			let Some(cast) = self.casts.get_mut(&number) else {
				return;
			};
			let mut is_busy = false;
			if cast.step() {
				is_busy = true;
				self.locked.push("cast.carry");
				cast.carry(&mut self.origin);
			}
			while let Some(conn) = cast.errand() {
				is_busy = true;
				self.locked.push("cast.run");
				match self.links.get_mut(&conn) {
					Some(link) if !link.is_over => cast.run(&mut link.session, &mut self.origin),
					_ => cast.left(conn),
				}
			}
			while let Some(wake) = cast.woken() {
				if let Wake::Session { conn, reader } = wake {
					if let Some(link) = self.links.get_mut(&conn) {
						link.castable.insert((number, reader));
					}
				}
			}
			while let Some(request) = cast.request() {
				self.cast_requests.push((number, request));
			}
			if cast.is_unpaired() {
				is_busy = true;
				self.pair(number);
				self.settle_track(number);
			}
			if !is_busy {
				return;
			}
		}
	}

	fn pair(&mut self, number: u32) {
		self.track(number);
		let track = self.tracks.get_mut(&number).unwrap();
		if let Some(cast) = self.casts.get_mut(&number) {
			track.pair(cast, &mut self.origin, self.now);
		}
	}

	fn settle_track(&mut self, number: u32) {
		for round in 0.. {
			assert!(round < ROUNDS, "track {number} is never quiet");
			let Some(track) = self.tracks.get_mut(&number) else {
				return;
			};
			if track.step(self.now) {
				self.locked.push("track.carry");
				track.carry(&mut self.origin, self.now);
			}
			let mut is_busy = false;
			while let Some(conn) = track.errand() {
				if self.lazy.as_mut().is_some_and(|random| random.below(3) == 0) {
					self.late.insert(number);
					break;
				}
				is_busy = true;
				self.locked.push("track.run");
				match self.links.get_mut(&conn) {
					Some(link) if !link.is_over => track.run(&mut link.session, &mut self.origin, self.now),
					_ => track.left(conn, &mut self.origin, self.now),
				}
			}
			while let Some(wake) = track.woken() {
				match wake {
					Wake::Session { conn, reader } => {
						if let Some(link) = self.links.get_mut(&conn) {
							link.ready.insert((number, reader));
						}
					}
					Wake::Cast => {
						if let Some(cast) = self.casts.get_mut(&number) {
							is_busy = true;
							track.pair(cast, &mut self.origin, self.now);
						}
					}
					Wake::Governor => {
						self.govern(number);
						is_busy = true;
						break;
					}
					Wake::Reader(_) => {}
				}
			}
			let track = self.tracks.get_mut(&number).unwrap();
			while let Some(request) = track.request() {
				self.requests.push((number, request));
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

	fn list(&mut self, number: u32) -> &mut List {
		let origin = &mut self.origin;
		self.lists
			.entry(number)
			.or_insert_with(|| List::new(origin, number).expect("a list"))
	}

	/// Does all that a list wants of others, after any call of it.
	fn settle_list(&mut self, number: u32) {
		for round in 0.. {
			assert!(round < ROUNDS, "list {number} is never quiet");
			let Some(list) = self.lists.get_mut(&number) else {
				return;
			};
			let mut is_busy = false;
			if list.step() {
				is_busy = true;
				list.carry(&mut self.origin);
			}
			while let Some(conn) = list.errand() {
				is_busy = true;
				match self.links.get_mut(&conn) {
					Some(link) if !link.is_over => list.run(&mut link.session, &self.origin),
					_ => list.left(conn),
				}
			}
			while let Some(wake) = list.woken() {
				if let Wake::Session { conn, reader } = wake {
					if let Some(link) = self.links.get_mut(&conn) {
						link.listable.insert((number, reader));
					}
				}
			}
			if !is_busy {
				return;
			}
		}
	}

	/// Does what was left for later. Whether that was anything.
	fn catch_up(&mut self) -> bool {
		let late = std::mem::take(&mut self.late);
		let lazy = self.lazy.take();
		late.iter().for_each(|number| self.settle(*number));
		self.lazy = lazy;
		!late.is_empty()
	}

	fn stir(&mut self) -> bool {
		let mut is_busy = false;
		while let Some(stir) = self.origin.stir() {
			is_busy = true;
			self.locked.push("stir");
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
				Stir::Cast { number, ticket } => {
					if let Some(cast) = self.casts.get_mut(&number) {
						cast.routed(ticket);
						self.settle(number);
					}
				}
				Stir::VetCast { number } => {
					if let Some(cast) = self.casts.get_mut(&number) {
						cast.vet();
						self.settle(number);
					}
				}
				Stir::List { number, ticket } => {
					if let Some(list) = self.lists.get_mut(&number) {
						list.routed(ticket);
						self.settle_list(number);
					}
				}
				Stir::VetList { number } => {
					if let Some(list) = self.lists.get_mut(&number) {
						list.vet();
						self.settle_list(number);
					}
				}
				Stir::Listed { number } => {
					if let Some(list) = self.lists.get_mut(&number) {
						list.changed(&mut self.origin);
						self.settle_list(number);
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
						if let Some(governor) = &mut self.governor {
							track.ungovern(governor);
						}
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
				Need::Cast(number) => {
					if self.casts.get(&number).is_some_and(|cast| cast.is_idle()) {
						let mut cast = self.casts.remove(&number).unwrap();
						assert!(cast.close(&mut self.origin));
					}
					self.cast(number);
					let (link, cast) = (self.links.get_mut(&conn).unwrap(), self.casts.get_mut(&number).unwrap());
					link.session.cast(cast, &mut self.origin, self.now);
					self.settle(number);
				}
				Need::List(number) => {
					if self.lists.get(&number).is_some_and(|list| list.is_idle()) {
						let mut list = self.lists.remove(&number).unwrap();
						list.close(&mut self.origin);
					}
					self.list(number);
					let (link, list) = (self.links.get_mut(&conn).unwrap(), self.lists.get_mut(&number).unwrap());
					link.session.list(list, &mut self.origin);
					self.settle_list(number);
				}
				Need::Verdict { stream, token, path } => {
					self.paths.push(path);
					self.tokens.push(token.clone());
					match &mut self.unjudged {
						Some(unjudged) => unjudged.push((conn, stream, token)),
						None => link.session.verdict(&mut self.origin, stream, (self.grants)(&token)),
					}
				}
				Need::Admit { .. } => link.session.admit(&mut self.origin, self.admits.clone()),
				Need::Closed => self.leave(conn),
				Need::Read(_) | Need::Offer(_) => unreachable!("only what came needs that"),
			}
			is_busy = true;
			self.locked.push("hear");
		}
		panic!("session {conn} is never quiet");
	}

	/// How many bytes of a stream the session has yet to take.
	pub fn left(&self, conn: u64, stream: u64) -> usize {
		self.links[&conn].came.get(&stream).map_or(0, |it| it.0.len())
	}

	/// Judges the tokens that waited for it, and all others right away.
	pub fn judge(&mut self) {
		for (conn, stream, token) in self.unjudged.take().into_iter().flatten() {
			if let Some(link) = self.links.get_mut(&conn) {
				link.session.verdict(&mut self.origin, stream, (self.grants)(&token));
			}
		}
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
				self.locked.push("resume");
				link.session.resume(track, &mut self.origin, now);
				self.settle(*number);
			}
		}
		!due.is_empty()
	}

	pub fn leave(&mut self, conn: u64) {
		let Some(link) = self.links.get_mut(&conn) else { return };
		link.is_over = true;
		link.session.leave(&mut self.origin);
		if self.lazy.is_some() {
			// Others know before the tracks of this session do.
			self.catch_up();
			self.stir();
		}
		while let Some(number) = self.links.get(&conn).and_then(|link| link.session.tied()) {
			let link = self.links.get_mut(&conn).unwrap();
			let track = self.tracks.get_mut(&number);
			link.session.untie(number, track, &mut self.origin, self.now);
			self.settle(number);
		}
		while let Some(number) = self.links.get(&conn).and_then(|link| link.session.tied_cast()) {
			let link = self.links.get_mut(&conn).unwrap();
			let cast = self.casts.get_mut(&number);
			link.session.untie_cast(number, cast, &mut self.origin);
			self.settle(number);
		}
		while let Some(number) = self.links.get(&conn).and_then(|link| link.session.tied_list()) {
			let link = self.links.get_mut(&conn).unwrap();
			link.session
				.untie_list(number, self.lists.get_mut(&number), &mut self.origin);
			self.settle_list(number);
		}
		if let Some(link) = self.links.get_mut(&conn) {
			link.session.end();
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

	/// Sends all that may go of the datagram tracks.
	fn send(&mut self, conn: u64) -> bool {
		let mut is_busy = false;
		for _ in 0..ROUNDS {
			let Some(link) = self.links.get_mut(&conn).filter(|link| !link.is_over) else {
				return is_busy;
			};
			while let Some(freed) = link.session.freed() {
				match freed {
					Freed::Viewer { number, reader } => link.castable.insert((number, reader)),
					Freed::Reader { number, reader } => link.ready.insert((number, reader)),
					Freed::Lister { number, reader } => link.listable.insert((number, reader)),
					Freed::Announce => true,
				};
				is_busy = true;
			}
			let Some((number, reader)) = link.castable.pop_first() else {
				return is_busy;
			};
			is_busy = true;
			let Some(cast) = self.casts.get_mut(&number) else {
				continue;
			};
			match cast.serve(reader, &mut link.session, &self.origin, self.now) {
				Served::Again => {
					link.castable.insert((number, reader));
				}
				Served::Pending | Served::Gone => {}
				Served::Over => cast.unserve(reader, &mut link.session, &mut self.origin),
				Served::Routes => unreachable!("only a track needs them"),
			}
			self.settle(number);
		}
		panic!("session {conn} sends for ever");
	}

	/// Tells all that may be told of the lists.
	fn tell(&mut self, conn: u64) -> bool {
		let mut is_busy = false;
		for _ in 0..usize::MAX {
			let Some(link) = self.links.get_mut(&conn).filter(|link| !link.is_over) else {
				return is_busy;
			};
			let Some((number, reader)) = link.listable.pop_first() else {
				return is_busy;
			};
			is_busy = true;
			let Some(list) = self.lists.get_mut(&number) else {
				continue;
			};
			match list.serve(reader, &mut link.session, &self.origin) {
				Served::Again => {
					link.listable.insert((number, reader));
				}
				Served::Pending | Served::Gone => {}
				Served::Over => list.unserve(reader, &mut link.session, &mut self.origin),
				Served::Routes => unreachable!("only a track needs them"),
			}
			self.settle_list(number);
		}
		is_busy
	}

	/// Gives the datagram tracks what came for them.
	fn deliver(&mut self, conn: u64) {
		while let Some(link) = self.links.get_mut(&conn) {
			let Some(number) = link.session.arrived() else { return };
			link.session.deliver(self.casts.get_mut(&number), self.now);
			self.settle(number);
		}
	}

	/// Some time goes by.
	pub fn tick(&mut self, nanos: u64) {
		self.now += nanos;
		self.origin.clock(self.now);
		let numbers: Vec<_> = self.tracks.keys().copied().collect();
		for number in numbers {
			self.tracks.get_mut(&number).unwrap().clock(self.now);
			self.settle(number);
		}
	}

	/// Does all there is to do here. Whether that was anything.
	pub fn turn(&mut self) -> bool {
		// Or only after others had their turn.
		let is_later = self.lazy.as_mut().is_some_and(|random| random.below(2) == 0);
		let mut is_busy = !is_later && self.catch_up();
		is_busy |= self.stir();
		let conns: Vec<_> = self.links.keys().copied().collect();
		for conn in conns {
			is_busy |= self.resume(conn);
			is_busy |= self.offer_again(conn);
			is_busy |= self.hear(conn);
			self.deliver(conn);
			// A subscription for both ends with the groups, so the datagrams go first.
			is_busy |= self.send(conn);
			is_busy |= self.serve(conn);
			is_busy |= self.tell(conn);
			let link = self.links.get_mut(&conn).unwrap();
			while !link.is_over && link.session.announce(&mut self.origin) {
				self.locked.push("announce");
			}
			if link.is_linked && !link.is_over {
				while let Some(msg) = link.session.route_next(&mut self.origin) {
					is_busy = true;
					self.locked.push("route");
					link.routes.push(msg);
				}
			}
			while let Some(out) = link.session.next() {
				is_busy = true;
				if let Out::Write { stream, bytes } | Out::Inflate { stream, bytes, .. } | Out::Prime { stream, bytes, .. } = &out {
					let has = |clog: &Vec<u8>| bytes.windows(clog.len()).any(|it| it == clog);
					let is_clogged = self.clogged.iter().any(|it| (it.0, it.1) == (conn, *stream));
					if is_clogged || self.clogs.as_ref().is_some_and(has) {
						self.clogged.push((conn, *stream, bytes.len()));
					} else {
						link.wrote(*stream, bytes.len());
					}
				}
				let out = match out {
					Out::Inflate {
						stream,
						bytes,
						size,
						is_last,
					} => {
						let inflater = link.inflaters.entry(stream).or_insert_with(Inflater::new);
						let bytes = inflater.next_or_empty(&bytes, size, is_last).expect("a frame of that size");
						Out::Write { stream, bytes }
					}
					Out::Prime {
						stream,
						bytes,
						size,
						is_last,
					} => {
						let inflater = link.inflaters.entry(stream).or_insert_with(Inflater::new);
						inflater.next_or_empty(&bytes, size, is_last).expect("a frame of that size");
						continue;
					}
					out => out,
				};
				link.out.push_back(out);
			}
		}
		is_busy | self.catch_up()
	}

	/// The peer opened a stream, unless this side did.
	fn accept(&mut self, conn: u64, stream: u64) {
		let Some(link) = self.links.get_mut(&conn).filter(|link| !link.is_over) else { return };
		if stream % 2 == 1 && !link.came.contains_key(&stream) {
			link.session.accept(stream);
			link.came.insert(stream, (Vec::new(), false));
		}
	}

	pub fn recv(&mut self, conn: u64, stream: u64, bytes: &[u8], is_end: bool) {
		self.accept(conn, stream);
		let Some(link) = self.links.get_mut(&conn).filter(|link| !link.is_over) else { return };
		let came = link.came.entry(stream).or_default();
		came.0.extend_from_slice(bytes);
		came.1 = is_end;
		if is_end {
			link.acked.push(stream);
		}
		self.offer(conn, stream);
	}

	/// Has a session take what it can of a stream now.
	fn offer(&mut self, conn: u64, stream: u64) {
		let now = self.now;
		// The track that it needs, and whether it needs the origin besides.
		let mut wanted = None;
		loop {
			let Some(link) = self.links.get_mut(&conn).filter(|link| !link.is_over) else { return };
			let Some((bytes, is_end)) = link.came.get_mut(&stream) else { return };
			let (bytes, is_end) = (std::mem::take(bytes), *is_end);
			let number = wanted.map(|it: (u32, bool)| it.0).or_else(|| link.session.track_of(stream));
			let (taken, need) = match number.and_then(|number| self.tracks.get_mut(&number)) {
				Some(track) => {
					let origin = wanted.filter(|it| it.1).map(|_| &mut self.origin);
					if origin.is_some() {
						self.locked.push("read");
					}
					link.session.read(track, origin, stream, &bytes, is_end, now)
				}
				None => link.session.recv(stream, &bytes, is_end, now),
			};
			if let Some((left, _)) = link.came.get_mut(&stream) {
				*left = bytes[taken..].to_vec();
			}
			if let Some(number) = number {
				self.settle(number);
			}
			if tracing() {
				eprintln!("{conn}/{stream}: {taken} of {} with {number:?} {wanted:?}: {need:?}", bytes.len());
			}
			let next = match need {
				Need::Read(number) => (number, false),
				Need::Offer(number) => (number, true),
				_ => return,
			};
			if wanted == Some(next) {
				return;
			}
			wanted = Some(next);
		}
	}

	/// When a session gives up what its peer still owes.
	pub fn deadline(&self, conn: u64) -> Option<u64> {
		self.links[&conn].session.deadline()
	}

	pub fn retained(&self, conn: u64, stream: u64) -> &(Vec<u8>, bool) {
		&self.links[&conn].came[&stream]
	}

	fn offer_again(&mut self, conn: u64) -> bool {
		let mut is_busy = false;
		while let Some(link) = self.links.get_mut(&conn).filter(|link| !link.is_over) {
			let Some(stream) = link.session.resumed() else { break };
			is_busy = true;
			self.offer(conn, stream);
		}
		is_busy
	}

	pub fn acked(&mut self, conn: u64, stream: u64) {
		if let Some(link) = self.links.get_mut(&conn).filter(|link| !link.is_over) {
			link.session.acked(stream);
		}
	}

	fn route(&mut self, conn: u64, msg: Msg) {
		if let Some(link) = self.links.get_mut(&conn).filter(|link| !link.is_over) {
			link.session.route(&mut self.origin, msg);
		}
	}

	/// Something that the peer sent gets there.
	pub fn take(&mut self, conn: u64, out: Out) {
		self.take_in(conn, out);
		if !self.is_late {
			self.deliver(conn);
		}
	}

	fn take_in(&mut self, conn: u64, out: Out) {
		match out {
			Out::Datagram { bytes, .. } => {
				let now = self.now;
				if let Some(link) = self.links.get_mut(&conn).filter(|link| !link.is_over) {
					link.session.recv_datagram(&bytes, now);
				}
			}
			Out::Write { stream, bytes } => self.recv(conn, stream ^ 1, &bytes, false),
			Out::Fin { stream } => self.recv(conn, stream ^ 1, &[], true),
			Out::Reset { stream, code } => {
				let now = self.now;
				self.accept(conn, stream ^ 1);
				let Some(link) = self.links.get_mut(&conn) else { return };
				if link.is_over {
					return;
				}
				let number = link.session.track_of(stream ^ 1);
				let track = number.and_then(|number| self.tracks.get_mut(&number));
				link.came.remove(&(stream ^ 1));
				link.acked.push(stream ^ 1);
				link.session.reset(track, stream ^ 1, code, now);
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
			Out::Inflate { .. } | Out::Prime { .. } => unreachable!("it goes out inflated"),
			Out::Open { stream } => self.accept(conn, stream ^ 1),
			Out::Tune { .. } => {}
		}
	}

	// ---- What a transport does, for a session whose other end isn't at a node

	pub fn tied_cast(&self, conn: u64) -> Option<u32> {
		self.links[&conn].session.tied_cast()
	}

	pub fn wants(&self, conn: u64, stream: u64) -> bool {
		self.links.get(&conn).is_some_and(|link| !link.is_over && link.session.wants(stream))
	}

	/// All that is to be done for it now.
	pub fn outs(&mut self, conn: u64) -> Vec<Out> {
		self.links.get_mut(&conn).map_or(Vec::new(), |link| link.out.drain(..).collect())
	}

	/// Whoever read no more of a stream does again.
	pub fn unclog(&mut self) -> Vec<Freed> {
		self.clogs = None;
		std::mem::take(&mut self.clogged)
			.into_iter()
			.filter_map(|(conn, stream, len)| self.links.get_mut(&conn)?.wrote(stream, len))
			.collect()
	}

	// ---- What an application does

	pub fn publish(&mut self, path: &str, identity: &str, track: &str) -> u32 {
		self.origin.publish(path, identity).expect("a broadcast");
		self.create(path, identity, track, false)
	}

	/// Another track of a broadcast that is there.
	pub fn create(&mut self, path: &str, identity: &str, track: &str, is_deflated: bool) -> u32 {
		let number = self.origin.number(path, identity, track).expect("a track");
		self.track(number);
		let made = self.with(number, |track, origin, now| {
			track.publish(origin, 0, 1000, None, is_deflated, now)
		});
		assert!(made);
		number
	}

	/// Makes a call of a track, and does what that wants then.
	pub fn with<T>(&mut self, number: u32, call: impl FnOnce(&mut Track, &mut Origin, u64) -> T) -> T {
		let track = self.tracks.get_mut(&number).expect("a track");
		let result = call(track, &mut self.origin, self.now);
		self.settle(number);
		result
	}

	/// Closes and removes a single track from this node.
	pub fn close_track(&mut self, number: u32) -> bool {
		let Some(mut track) = self.tracks.remove(&number) else { return false };
		if let Some(governor) = &mut self.governor {
			track.ungovern(governor);
		}
		track.close(&mut self.origin, self.now)
	}

	/// As if a peer that reads a track had asked for a group at `key` or later.
	pub fn want_group(&mut self, path: &str, identity: &str, track: &str, key: u64) {
		let number = self.origin.number(path, identity, track).expect("a track");
		self.with(number, |track, _, _| track.refresh(key));
	}

	/// The same for the datagram track of this name, or whichever broadcast is there without an identity.
	pub fn cast_number(&mut self, path: &str, identity: Option<&str>, track: &str) -> u32 {
		let number = match identity {
			Some(identity) => self.origin.number(path, identity, track),
			None => self.origin.latest_number(path, track),
		};
		let number = number.expect("a broadcast");
		self.cast(number);
		number
	}

	pub fn with_cast<T>(&mut self, number: u32, call: impl FnOnce(&mut Cast, &mut Origin, u64) -> T) -> T {
		let cast = self.casts.get_mut(&number).expect("a datagram track");
		let result = call(cast, &mut self.origin, self.now);
		self.settle(number);
		result
	}

	/// Another datagram track of a broadcast that is there.
	pub fn create_cast(&mut self, path: &str, identity: &str, track: &str, timescale: u64) -> u32 {
		let number = self.cast_number(path, Some(identity), track);
		assert!(self.with_cast(number, |cast, origin, _| cast.publish(origin, 0, timescale)));
		number
	}

	pub fn send_datagram(&mut self, number: u32, ts: u64, bytes: &[u8]) -> Wrote {
		self.with_cast(number, |cast, _, now| cast.send(ts, bytes, now))
	}

	pub fn listen(&mut self, path: &str, track: &str, priority: i8) -> (u32, usize) {
		let number = self.cast_number(path, None, track);
		let reader = self.with_cast(number, |cast, origin, _| cast.subscribe(origin, priority, None));
		(number, reader.expect("a reader"))
	}

	pub fn unlisten(&mut self, (number, reader): (u32, usize)) {
		self.with_cast(number, |cast, origin, _| cast.leave_here(origin, reader));
	}

	/// The datagrams that a reader has now, and what it gets then.
	pub fn catch(&mut self, (number, reader): (u32, usize)) -> (Vec<(u64, Vec<u8>)>, Caught) {
		let mut caught = Vec::new();
		let last = loop {
			let mut bytes = Vec::new();
			let got = self.with_cast(number, |cast, _, now| cast.poll(reader, now, &mut bytes));
			match got {
				Caught::Datagram { ts } => caught.push((ts, bytes)),
				got => break got,
			}
		};
		(caught, last)
	}

	/// What the cache of a track has and did.
	pub fn cached(&mut self, path: &str, track: &str) -> Totals {
		let number = self.origin.latest_number(path, track).expect("a broadcast");
		self.tracks[&number].cached()
	}

	/// This side of a session goes, and says so.
	/// The transport leaves room for so many unidirectional streams at once.
	pub fn limit(&mut self, conn: u64, streams: usize) {
		self.links.get_mut(&conn).unwrap().session.set_uni_limit(Some(streams));
	}

	pub fn goaway(&mut self, conn: u64) {
		let link = self.links.get_mut(&conn).unwrap();
		link.session.goaway(&mut self.origin, "https://elsewhere.example");
	}

	/// Lists the tracks of whichever broadcast is there.
	pub fn enumerate(&mut self, path: &str) -> (u32, usize) {
		let number = self.origin.latest_list_number(path).expect("a broadcast");
		let origin = &mut self.origin;
		let list = self
			.lists
			.entry(number)
			.or_insert_with(|| List::new(origin, number).expect("a list"));
		let reader = list.subscribe(&mut self.origin).unwrap();
		self.settle_list(number);
		(number, reader)
	}

	pub fn forget(&mut self, (number, reader): (u32, usize)) {
		self.lists
			.get_mut(&number)
			.unwrap()
			.leave_here(&mut self.origin, reader);
		self.settle_list(number);
	}

	/// All that is new to a reader of a list, and how it goes on: `+` for a track that is there, `-` for one that isn't any more and
	/// `.` for one that ended, each with its kind and its name, `=` once that is all, and `~` if it isn't any more.
	pub fn news(&mut self, (number, reader): (u32, usize)) -> (Vec<String>, Told) {
		let mut news = Vec::new();
		let list = self.lists.get_mut(&number).unwrap();
		loop {
			let kind = |kind| {
				if kind == TrackKind::Groups {
					"groups"
				} else {
					"datagrams"
				}
			};
			news.push(match list.poll(reader) {
				Told::Change(TracksAnswer::Add { name, info }) => format!(
					"+{} {name}",
					kind(match info {
						Listed::Groups(_) => TrackKind::Groups,
						Listed::Datagrams(_) => TrackKind::Datagrams,
					})
				),
				Told::Change(TracksAnswer::Remove { kind: of, name }) => format!("-{} {name}", kind(of)),
				Told::Change(TracksAnswer::Finish { kind: of, name }) => format!(".{} {name}", kind(of)),
				Told::Change(TracksAnswer::Synced) => "=".to_string(),
				Told::Change(TracksAnswer::Incomplete) => "~".to_string(),
				last => return (news, last),
			});
		}
	}

	/// What the publisher was asked for since the last time.
	pub fn asked(&mut self) -> Vec<(u32, Request)> {
		std::mem::take(&mut self.requests)
	}

	/// The publisher makes nothing that it is asked for, of either kind. A session that has both on one subscription asks for the
	/// datagrams once there are no groups.
	pub fn refuse_all(&mut self) {
		for (number, request) in std::mem::take(&mut self.requests) {
			if request == Request::Make {
				self.with(number, |track, origin, now| track.refuse(origin, now));
			}
		}
		for (number, request) in std::mem::take(&mut self.cast_requests) {
			if request == Request::Make {
				self.with_cast(number, |cast, _, _| cast.refuse());
			}
		}
	}

	pub fn write(&mut self, number: u32, key: u64, frames: &[&[u8]]) {
		let now = self.now;
		let prev = self.wrote.insert(number, key).map_or(Prev::First, Prev::Group);
		let track = self.tracks.get_mut(&number).unwrap();
		assert!(track.open(key, prev, now));
		for (index, bytes) in frames.iter().enumerate() {
			assert_eq!(track.append(key, key + index as u64, bytes, None, now), Wrote::Kept);
		}
		track.end(key, Finish::Whole { end_ts: None }, now);
		self.settle(number);
	}

	/// One more frame of a group, which begins with the first.
	pub fn append(&mut self, number: u32, key: u64, index: u64, bytes: &[u8], inflated_size: Option<u32>) {
		self.append_at(number, key, index, key + index, bytes, inflated_size);
	}

	/// The same, for a frame of this time.
	pub fn append_at(&mut self, number: u32, key: u64, index: u64, ts: u64, bytes: &[u8], inflated_size: Option<u32>) {
		let prev = self.wrote.get(&number).copied().map_or(Prev::First, Prev::Group);
		if index == 0 {
			self.wrote.insert(number, key);
		}
		self.with(number, |track, _, now| {
			assert!(index > 0 || track.open(key, prev, now));
			assert_eq!(track.append(key, ts, bytes, inflated_size, now), Wrote::Kept);
		});
	}

	pub fn end(&mut self, number: u32, key: u64) {
		self.with(number, |track, _, now| {
			track.end(key, Finish::Whole { end_ts: None }, now)
		});
	}

	/// Whether the first frame of a live group isn't here any more.
	pub fn is_gone(&mut self, number: u32, key: u64) -> bool {
		let start = Since::Position { group: key, frame: 0 };
		let track = self.tracks.get_mut(&number).unwrap();
		let reader = track
			.subscribe(&mut self.origin, want(start, End::None), self.now)
			.expect("a reader");
		let got = self.poll((number, reader));
		self.unsubscribe((number, reader));
		!matches!(got, Got::Group { frame: 0, .. })
	}

	/// The publisher here has nothing any more up to this group, so what it writes next comes after that one.
	pub fn passed(&mut self, number: u32, key: u64) {
		self.wrote.insert(number, key);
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

	/// Has a peer ask for a track that it may not have until that is refused, all before the session is heard any further.
	pub fn refuse_before_cast(&mut self, conn: u64, stream: u64, bytes: &[u8]) {
		let bytes = bytes.to_vec();
		self.take(conn, Out::Write { stream, bytes });
		let link = self.links.get_mut(&conn).unwrap();
		let number = loop {
			match link.session.hear(&mut self.origin, self.now) {
				Need::Act(number) => break number,
				Need::Again => {}
				need => panic!("{need:?}"),
			}
		};
		let track = self.tracks.get_mut(&number).unwrap();
		link.session.act(track, &mut self.origin, self.now);
		let other = vec!["other".to_string()];
		link.session.admit(&mut self.origin, Some((other.clone(), other)));
		self.settle(number);
		while self.serve(conn) {}
		let link = self.links.get_mut(&conn).unwrap();
		link.session.admit(&mut self.origin, self.admits.clone());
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

	/// Resets a peer stream, delivers its event to `number`, and runs `step`/`carry` without dispatching session errands yet.
	pub fn reset_pending(&mut self, conn: u64, stream: u64, number: u32) {
		let now = self.now;
		let Some(link) = self.links.get_mut(&conn) else { return };
		let track = self.tracks.get_mut(&number);
		link.session.reset(track, stream ^ 1, 0, now);
		for _ in 0..ROUNDS {
			let link = self.links.get_mut(&conn).unwrap();
			match link.session.hear(&mut self.origin, now) {
				Need::Act(n) if n == number => {
					let track = self.tracks.get_mut(&number).unwrap();
					link.session.act(track, &mut self.origin, now);
				}
				Need::Again => {}
				_ => break,
			}
		}
		let track = self.tracks.get_mut(&number).unwrap();
		while track.step(now) {
			track.carry(&mut self.origin, now);
		}
	}

	/// Drops queued errands for `conn` on `number` without untying the session yet.
	pub fn track_left(&mut self, number: u32, conn: u64) {
		let now = self.now;
		let track = self.tracks.get_mut(&number).unwrap();
		track.left(conn, &mut self.origin, now);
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

	/// The next frame of a group, whose bytes go to the end of `bytes`.
	pub fn read(&mut self, (number, reader): (u32, usize), key: u64, bytes: &mut Vec<u8>) -> Read {
		let read = self.tracks.get_mut(&number).unwrap().read(reader, key, self.now, bytes);
		self.settle(number);
		read
	}

	/// The frames of a group that the reader got, as far as they are here, and whether it is whole.
	pub fn frames(&mut self, reader: (u32, usize), key: u64) -> (Vec<Vec<u8>>, bool) {
		let (frames, _, is_whole) = self.frames_and_sizes(reader, key);
		(frames, is_whole)
	}

	/// The same, and how long each deflated one is once inflated.
	pub fn frames_and_sizes(
		&mut self,
		(number, reader): (u32, usize),
		key: u64,
	) -> (Vec<Vec<u8>>, Vec<Option<u32>>, bool) {
		let (mut frames, mut sizes) = (Vec::new(), Vec::new());
		let is_whole = loop {
			let mut bytes = Vec::new();
			match self
				.tracks
				.get_mut(&number)
				.unwrap()
				.read(reader, key, self.now, &mut bytes)
			{
				Read::Frame { inflated_size, .. } => {
					frames.push(bytes);
					sizes.push(inflated_size);
				}
				Read::End { is_complete, .. } => break is_complete,
				Read::Lost | Read::Pending => break false,
			}
		};
		self.settle(number);
		(frames, sizes, is_whole)
	}

	/// Gives everything back. Whether that was all.
	pub fn close(&mut self) -> bool {
		let conns: Vec<_> = self.links.keys().copied().collect();
		for conn in conns {
			self.leave(conn);
		}
		let mut is_clean = true;
		for (_, mut track) in std::mem::take(&mut self.tracks) {
			if let Some(governor) = &mut self.governor {
				track.ungovern(governor);
			}
			is_clean &= track.close(&mut self.origin, self.now);
		}
		for (_, mut cast) in std::mem::take(&mut self.casts) {
			is_clean &= cast.close(&mut self.origin);
		}
		for (_, mut list) in std::mem::take(&mut self.lists) {
			list.close(&mut self.origin);
		}
		if let Some(governor) = &mut self.governor {
			is_clean &= governor.granted() == 0 && governor.totals().used == 0;
			governor.close();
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
	/// The sessions that bring nothing, though they aren't over.
	pub stalled: BTreeSet<u64>,
	/// The streams of sessions of which nothing gets there.
	pub held: BTreeSet<(u64, u64)>,
	/// Nor of any stream of these sessions that begins with these bytes.
	pub holds: Vec<(u64, Vec<u8>)>,
	/// What gets there first, if that isn't what was sent first.
	pub random: Option<Random>,
	/// One of so many writes over a session is bent on its way to a node.
	pub bent: Option<(u64, usize, u64, Random)>,
	/// How many bytes each session carried on its streams, both ways.
	pub carried: BTreeMap<u64, usize>,
	/// All that these sessions carried, if they are asked for: to which node.
	pub tapped: BTreeMap<u64, Vec<(usize, Out)>>,
	/// Whether both ends of the links that come next list the service as one whose routes say whether they reach.
	pub lists_reach: bool,
	/// The kinds of all that these links say of routes, if they are asked for.
	pub told: BTreeMap<u64, Vec<&'static str>>,
	/// All that was sent, once anybody asks for that.
	pub sent: Option<Vec<Out>>,
	/// What is on its way: to which node, over which session.
	coming: Vec<(usize, u64, Out)>,
	next: u64,
}

impl Net {
	pub fn new(count: usize) -> Self {
		Net {
			nodes: (0..count).map(|at| Node::new(at as u64 + 1)).collect(),
			is_reordered: false,
			deaf: BTreeSet::new(),
			unheard: Vec::new(),
			stalled: BTreeSet::new(),
			held: BTreeSet::new(),
			holds: Vec::new(),
			random: None,
			bent: None,
			carried: BTreeMap::new(),
			tapped: BTreeMap::new(),
			lists_reach: true,
			told: BTreeMap::new(),
			sent: None,
			coming: Vec::new(),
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
			self.join(conn, at, other, versions, is_relay, is_client, cost);
			if let (Some(token), true) = (token, is_client) {
				self.nodes[at].links.get_mut(&conn).unwrap().session.present(token);
			}
		}
		self.run();
		conn
	}

	/// One end of a session, at a node, whose other end may be somewhere else entirely.
	pub fn join(&mut self, conn: u64, at: usize, other: usize, versions: &[u64], is_relay: bool, is_client: bool, cost: u64) {
		let node = &mut self.nodes[at];
		let is_linked = versions == [KIXEL];
		let session = if is_linked {
			let relay = is_relay.then_some(other as u64 + 1);
			let mut session = Session::link(&mut node.origin, conn, relay, cost, 0, self.lists_reach).expect("a link");
			session.admit(&mut node.origin, node.admits.clone());
			session
		} else {
			let versions = versions.to_vec();
			Session::new(&mut node.origin, conn, versions, is_relay, is_client, cost, (conn as u128) * 2 + 1).expect("a version")
		};
		let link = Link {
			session,
			peer: (other, conn),
			out: VecDeque::new(),
			ready: BTreeSet::new(),
			castable: BTreeSet::new(),
			listable: BTreeSet::new(),
			is_over: false,
			is_linked,
			inflaters: BTreeMap::new(),
			came: BTreeMap::new(),
			acked: Vec::new(),
			routes: Vec::new(),
		};
		node.links.insert(conn, link);
	}

	/// Bytes that no session here would send by themselves get to a node.
	pub fn inject(&mut self, node: usize, conn: u64, stream: u64, bytes: &[u8]) {
		let bytes = bytes.to_vec();
		self.nodes[node].take(conn, Out::Write { stream, bytes });
	}

	pub fn inject_end(&mut self, node: usize, conn: u64, stream: u64) {
		self.nodes[node].take(conn, Out::Fin { stream });
	}

	/// The same for the end of a stream.
	pub fn inject_reset(&mut self, node: usize, conn: u64, stream: u64) {
		self.inject_code(node, conn, stream, 0);
	}

	/// The same for one that says why.
	pub fn inject_code(&mut self, node: usize, conn: u64, stream: u64, code: u64) {
		self.nodes[node].take(conn, Out::Reset { stream, code });
	}

	pub fn cut(&mut self, conn: u64) {
		self.sever(conn);
		self.run();
	}

	/// The same, and nobody did anything about it yet.
	pub fn sever(&mut self, conn: u64) {
		for node in &mut self.nodes {
			node.leave(conn);
			node.links.remove(&conn);
		}
		self.coming.retain(|it| it.1 != conn);
	}

	/// Some time goes by.
	pub fn wait(&mut self, nanos: u64) {
		if tracing() {
			eprintln!("{nanos} ns go by");
		}
		self.nodes.iter_mut().for_each(|node| node.tick(nanos));
		self.run();
	}

	/// Until nobody has anything to do.
	pub fn run(&mut self) {
		for _ in 0..ROUNDS {
			if !self.round() {
				return;
			}
		}
		panic!("the net is never quiet");
	}

	/// Whatever is there for each node to do now, and some of what is on its way. Whether that was anything.
	pub fn round(&mut self) -> bool {
		let mut is_busy = false;
		for at in 0..self.nodes.len() {
			is_busy |= self.nodes[at].turn();
			let (mut sent, mut acked, mut routes) = (Vec::new(), Vec::new(), Vec::new());
			for link in self.nodes[at].links.values_mut() {
				let (peer, conn) = link.peer;
				sent.extend(link.out.drain(..).map(|out| (peer, conn, out)));
				acked.extend(link.acked.drain(..).map(|stream| (peer, conn, stream ^ 1)));
				routes.extend(link.routes.drain(..).map(|msg| (peer, conn, msg)));
			}
			is_busy |= !acked.is_empty() || !routes.is_empty();
			for (peer, conn, stream) in acked {
				// Nobody is there for a stranger.
				if let Some(node) = self.nodes.get_mut(peer) {
					node.acked(conn, stream);
				}
			}
			for (peer, conn, msg) in routes {
				let what = match msg {
					Msg::Route { .. } => "Route",
					Msg::Claims { .. } => "Claims",
					Msg::Reach { .. } => "Reach",
					Msg::Dead { .. } => "Dead",
					_ => "more",
				};
				if tracing() {
					eprintln!("{at} -> {peer} by {conn} {what}");
				}
				if let Some(told) = self.told.get_mut(&conn) {
					told.push(what);
				}
				self.nodes[peer].route(conn, msg);
			}
			if self.is_reordered {
				sent.sort_by_key(|(_, _, out)| match out {
					Out::Write { stream, .. } | Out::Fin { stream } | Out::Reset { stream, .. } => stream / 2 % 2,
					_ => 0,
				});
			}
			for (peer, conn, out) in &sent {
				if tracing() {
					eprintln!("{at} -> {peer} by {conn} {out:?}");
				}
				*self.carried.entry(*conn).or_default() += match out {
					Out::Write { bytes, .. } => bytes.len(),
					_ => 0,
				};
				if let Some(all) = self.tapped.get_mut(conn) {
					all.push((*peer, out.clone()));
				}
				if let Out::Write { stream, bytes } = out {
					if self.holds.iter().any(|(of, start)| of == conn && start == bytes) {
						self.held.insert((*conn, *stream));
					}
				}
			}
			if let Some(all) = &mut self.sent {
				all.extend(sent.iter().map(|(_, _, out)| out.clone()));
			}
			self.coming.extend(sent);
			is_busy |= self.arrive();
		}
		is_busy
	}

	fn is_stuck(&self, conn: u64, out: &Out) -> bool {
		self.stalled.contains(&conn) || lane(out).is_some_and(|stream| self.held.contains(&(conn, stream)))
	}

	/// What is on its way gets there, unless its session is stalled. With `random`, it is only some of that, and only the order of
	/// what is on one stream stays. Whether anything did, or may in the next round.
	fn arrive(&mut self) -> bool {
		let mut count = self.coming.len();
		if let Some(random) = &mut self.random {
			count = random.below(count as u64 + 1) as usize;
		}
		let mut stuck = Vec::new();
		let mut is_busy = false;
		for _ in 0..count {
			let mut at = 0;
			if let Some(random) = &mut self.random {
				let picked = &self.coming[random.below(self.coming.len() as u64) as usize];
				let lane = (picked.0, picked.1, lane(&picked.2));
				at = self
					.coming
					.iter()
					.position(|it| (it.0, it.1, self::lane(&it.2)) == lane)
					.unwrap();
			}
			let (peer, conn, mut out) = self.coming.remove(at);
			if let Some((of, at, one_of, random)) = &mut self.bent {
				if let (Out::Write { bytes, .. } | Out::Datagram { bytes, .. }, true) = (&mut out, (*of, *at) == (conn, peer)) {
					if random.below(*one_of) == 0 {
						random.bend(bytes);
					}
				}
			}
			if self.is_stuck(conn, &out) {
				stuck.push((peer, conn, out));
				continue;
			}
			is_busy = true;
			if self.deaf.contains(&peer) {
				self.unheard.push((peer, out));
			} else {
				self.nodes[peer].take(conn, out);
			}
		}
		is_busy |= !self.coming.is_empty() && self.coming.iter().any(|it| !self.is_stuck(it.1, &it.2));
		stuck.append(&mut self.coming);
		self.coming = stuck;
		is_busy
	}
}

/// What of a session has an order.
fn lane(out: &Out) -> Option<u64> {
	match out {
		Out::Open { stream }
		| Out::Write { stream, .. }
		| Out::Inflate { stream, .. }
		| Out::Tune { stream, .. }
		| Out::Fin { stream }
		| Out::Reset { stream, .. }
		| Out::Stop { stream, .. } => Some(*stream),
		_ => None,
	}
}

/// The same numbers for the same seed.
pub struct Random(u64);

impl Random {
	pub fn new(seed: u64) -> Self {
		Random(seed.wrapping_add(1).wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1)
	}

	/// Always zero.
	pub fn none() -> Self {
		Random(0)
	}

	/// Changes a byte, or leaves some out, or has one more.
	pub fn bend(&mut self, bytes: &mut Vec<u8>) {
		if bytes.is_empty() {
			return;
		}
		let at = self.below(bytes.len() as u64) as usize;
		match self.below(4) {
			0 => bytes[at] = self.below(256) as u8,
			1 => bytes[at] ^= 1 << self.below(8),
			2 => bytes.truncate(at),
			_ => bytes.insert(at, self.below(256) as u8),
		}
	}

	pub fn below(&mut self, count: u64) -> u64 {
		self.0 ^= self.0 << 13;
		self.0 ^= self.0 >> 7;
		self.0 ^= self.0 << 17;
		(self.0 >> 8) % count
	}
}

/// Deflates the frames of one group, as they go over the wire.
pub struct Deflater(flate2::Compress);

impl Deflater {
	pub fn new() -> Self {
		Deflater(flate2::Compress::new(flate2::Compression::default(), false))
	}

	pub fn next(&mut self, frame: &[u8]) -> Vec<u8> {
		if frame.is_empty() {
			return Vec::new();
		}
		let mut out = Vec::with_capacity(frame.len() + 1024);
		self.0
			.compress_vec(frame, &mut out, flate2::FlushCompress::Sync)
			.expect("deflate");
		// Every sync flush ends with the same four bytes, which nobody sends.
		out.truncate(out.len() - 4);
		out
	}
}

/// What the frames of one group inflate to.
pub fn inflate(frames: &[Vec<u8>], sizes: &[u32]) -> Vec<Vec<u8>> {
	let mut inflater = Inflater::new();
	let frames = frames.iter().zip(sizes);
	frames
		.map(|(frame, size)| inflater.next_or_empty(frame, *size, true).expect("a frame of that size"))
		.collect()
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

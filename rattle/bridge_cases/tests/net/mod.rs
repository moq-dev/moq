//! Several relays and clients, joined by sessions, with a publisher in one of them that is the oracle: what each viewer gets is
//! compared with what it made.
//!
//! Nothing is polled unless it was woken, so a lost wake shows as a viewer that never got its groups. Each stream keeps its order,
//! but streams pass each other: which one goes next is up to the test.
#![allow(dead_code)]

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use bridge_cases::{
	Action as Fetch, Call, Cut, End, Finish, Got, Join, Op, Order, Prev, Reply, Sent, Span, Start, State, Stop, To, Want,
	World,
};

/// What one frame has.
pub const FRAME: u32 = 40;
/// More than anything here does before it waits.
const STEPS: usize = 2_000;

pub const COMPLETE: Finish = Finish::Whole { end_ts: None };

#[derive(Clone, Debug)]
pub struct Made {
	pub frames: u64,
	/// `None` while it goes on.
	pub state: Option<State>,
}

/// The publisher, which knows what there is. A frame's timestamp is its group's key and its index.
#[derive(Clone, Debug, Default)]
pub struct Truth {
	pub groups: BTreeMap<u64, Made>,
	pub skipped: BTreeSet<u64>,
	/// It no longer has the groups before this one.
	pub expired: u64,
	pub end: Option<Option<u64>>,
	/// Reading these fails, each time.
	pub broken: Option<(u64, u64)>,
	/// It doesn't say which group came before.
	pub is_unlinked: bool,
}

impl Truth {
	pub fn latest(&self) -> Option<u64> {
		self.groups.last_key_value().map(|(key, _)| *key)
	}

	fn prev(&self, key: u64) -> Prev {
		if self.is_unlinked {
			return Prev::Unknown;
		}
		let group = self.groups.range(..key).next_back().map(|it| *it.0);
		match group.max(self.skipped.range(..key).next_back().copied()) {
			Some(before) => Prev::Group(before),
			None => Prev::First,
		}
	}

	fn resolve(&self, start: Start) -> Option<u64> {
		let time = match start {
			Start::Key(key) | Start::Position { key, .. } => return Some(key),
			Start::Time(t) => t,
			Start::LiveBack(back) => (self.latest()? + self.groups[&self.latest()?].frames.saturating_sub(1)).saturating_sub(back),
		};
		let before = self.groups.range(..=time).next_back().map(|it| *it.0);
		before.or_else(|| self.groups.keys().next().copied())
	}

	/// All that a fetch is answered.
	fn fetch(&self, span: Span) -> Vec<Sent> {
		let (Some(latest), Some(start)) = (self.latest(), self.resolve(span.from)) else {
			return vec![
				Sent::Resolved {
					start: None,
					end: None,
					largest: None,
				},
				Sent::Done,
			];
		};
		let end = match span.end {
			End::Before(key) => key.min(latest + 1),
			End::Latest => latest + 1,
			End::BeforeLatest => latest,
		};
		let mut out = vec![Sent::Resolved {
			start: Some(start),
			end: Some(end.max(start)),
			largest: Some(latest),
		}];
		let mut parts = Vec::new();
		let mut at = start;
		for (&key, made) in self.groups.range(start..end.max(start)) {
			// What a group says of the one before it need not be said again.
			let floor = match self.prev(key) {
				Prev::First => 0,
				Prev::Group(before) => before + 1,
				Prev::Unknown => key,
			};
			if at < floor {
				parts.push(self.missing(at, floor));
			}
			at = key + 1;
			parts.push(if self.broken.is_some_and(|(from, to)| (from..to).contains(&key)) {
				Sent::Failed
			} else if key < self.expired || made.frames == 0 {
				Sent::Gone {
					start: key,
					end: key + 1,
				}
			} else {
				Sent::Group {
					key,
					prev: self.prev(key),
					// More of it may come, which isn't for the publisher to rule out.
					state: made.state.unwrap_or(State::Incomplete(Cut::Truncated)),
					frames: made.frames,
					len: FRAME,
				}
			});
		}
		if at < end {
			parts.push(self.missing(at, end));
		}
		if span.order == Order::Descending {
			parts.reverse();
		}
		for part in parts {
			out.push(part);
			if part == Sent::Failed {
				return out;
			}
		}
		out.push(Sent::Done);
		out
	}

	/// Whoever doesn't say which group came before may still make one there.
	fn missing(&self, start: u64, end: u64) -> Sent {
		if self.is_unlinked { Sent::Gone { start, end } } else { Sent::Skipped { start, end } }
	}
}

/// How far a subscription in the publisher's own process got.
#[derive(Default)]
struct Feed {
	start: Option<(u64, u64)>,
	from: Option<u64>,
	sent: BTreeMap<u64, u64>,
	done: BTreeSet<u64>,
	skips: BTreeSet<u64>,
	is_over: bool,
}

impl Feed {
	fn next(&mut self, truth: &Truth) -> Vec<Sent> {
		let mut out = Vec::new();
		if self.is_over {
			return out;
		}
		let from = match self.from {
			Some(from) => from,
			None => {
				let from = match self.start {
					Some((group, _)) => match truth.groups.range(group..).next() {
						Some((&key, _)) => key,
						None => group,
					},
					None => truth.latest().unwrap_or(0),
				};
				self.from = Some(from);
				self.skips = truth.skipped.clone();
				let live_key = truth.latest().map(|_| from);
				out.push(Sent::Ok {
					live_key,
					max_age: None,
					has_ended: truth.end.is_some(),
				});
				from
			}
		};
		for &key in truth.skipped.range(from..) {
			if self.skips.insert(key) {
				out.push(Sent::Skip {
					key,
					prev: truth.prev(key),
				});
			}
		}
		for (&key, made) in truth.groups.range(from..) {
			if self.done.contains(&key) {
				continue;
			}
			let first = match self.start {
				Some((group, frame)) if group == key => frame,
				_ => 0,
			};
			let sent = self.sent.entry(key).or_insert_with(|| {
				out.push(Sent::Open {
					key,
					prev: truth.prev(key),
					first,
				});
				first
			});
			for index in *sent..made.frames {
				out.push(Sent::Frame { key, index, len: FRAME });
			}
			*sent = made.frames.max(*sent);
			if let Some(state) = made.state {
				self.done.insert(key);
				let finish = match state {
					State::Complete { end_ts } => Finish::Whole { end_ts },
					State::Incomplete(_) => Finish::Cut,
				};
				out.push(Sent::End { key, finish });
			}
		}
		if let Some(last_key) = truth.end {
			self.is_over = true;
			out.push(Sent::Finish { last_key });
		}
		out
	}
}

#[derive(Clone, Debug)]
pub enum Body {
	// To who serves.
	Subscribe {
		sub: u64,
		start: Option<(u64, u64)>,
		priority: i8,
		max_delay: Option<u64>,
	},
	Update {
		sub: u64,
		priority: i8,
		max_delay: Option<u64>,
	},
	Fetch {
		sub: u64,
		span: Span,
		priority: i8,
	},
	FetchUpdate {
		sub: u64,
		priority: i8,
	},
	Cancel {
		sub: u64,
	},
	// To who asked.
	Live {
		source: u64,
		sent: Sent,
	},
	/// The route is gone, though the session isn't.
	Closed {
		source: u64,
	},
	Fetched {
		fetch: u64,
		sent: Sent,
	},
}

/// What is on its way over a session, or within the publisher's process.
#[derive(Clone, Debug)]
pub struct Packet {
	pub link: Option<usize>,
	pub to: usize,
	pub body: Body,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Stream {
	Ask(u64),
	Live(u64),
	Group(u64, u64),
	Fetch(u64),
}

impl Packet {
	fn stream(&self) -> (usize, Stream) {
		let stream = match &self.body {
			Body::Subscribe { sub, .. }
			| Body::Update { sub, .. }
			| Body::Fetch { sub, .. }
			| Body::FetchUpdate { sub, .. }
			| Body::Cancel { sub } => Stream::Ask(*sub),
			Body::Live { source, sent } => match sent {
				Sent::Open { key, .. } | Sent::Frame { key, .. } | Sent::End { key, .. } => Stream::Group(*source, *key),
				_ => Stream::Live(*source),
			},
			Body::Closed { source } => Stream::Live(*source),
			Body::Fetched { fetch, .. } => Stream::Fetch(*fetch),
		};
		(self.to, stream)
	}

	pub fn is_live(&self) -> bool {
		matches!(self.body, Body::Live { .. })
	}

	pub fn is_fetched(&self) -> bool {
		matches!(self.body, Body::Fetched { .. })
	}
}

#[derive(Clone, Copy, Debug)]
pub struct Link {
	pub ends: [usize; 2],
	/// What each end calls the other.
	peers: [u64; 2],
	pub is_alive: bool,
	/// Whether what goes to each end has to wait.
	is_held: [bool; 2],
}

/// A subscription or a fetch over a session.
#[derive(Clone, Copy, Debug)]
struct Sub {
	link: usize,
	client: usize,
	server: usize,
	/// The client's name for it.
	id: u64,
	is_fetch: bool,
	/// The server is done with it, but the client doesn't know that yet.
	is_over: bool,
}

/// A fetch that a node has open.
#[derive(Clone, Debug)]
struct Asked {
	span: Span,
	is_probe: bool,
	priority: i8,
	sub: Option<u64>,
	/// Upstream said where it ends, and what comes next of it.
	left: Option<(u64, u64)>,
	/// Disjoint covered intervals inside `left`, so out-of-order completion advances `left` only across contiguous edges.
	covered: Vec<(u64, u64)>,
}

/// One group, as a viewer got it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Seen {
	pub first: u64,
	pub frames: u64,
	pub state: Option<State>,
	pub is_lost: bool,
	pub is_live: bool,
}

pub struct Viewer {
	pub node: usize,
	pub want: Want,
	pub groups: BTreeMap<u64, Seen>,
	/// The groups as they began.
	pub order: Vec<u64>,
	pub skipped: BTreeSet<u64>,
	pub dropped: Vec<(u64, u64)>,
	/// It ended, or failed.
	pub over: Option<Got>,
}

impl Viewer {
	fn got(&mut self, got: Got) {
		match got {
			Got::Group { key, frames, state } => {
				let seen = Seen {
					first: 0,
					frames,
					state: Some(state),
					is_lost: false,
					is_live: false,
				};
				assert_eq!(self.groups.insert(key, seen), None, "group {key} came twice");
				self.order.push(key);
			}
			Got::PullOpen { key, frame } => {
				let seen = Seen {
					first: frame,
					frames: frame,
					state: None,
					is_lost: false,
					is_live: false,
				};
				assert_eq!(self.groups.insert(key, seen), None, "pulled group {key} came twice");
				self.order.push(key);
			}
			Got::Open { key, frame } => {
				if let Some(seen) = self.groups.get_mut(&key) {
					// What a fetch had of it so far goes on live, exactly there.
					let is_cut = seen.state == Some(State::Incomplete(Cut::Truncated));
					assert!(is_cut && !seen.is_live && seen.frames == frame, "group {key} came twice: {seen:?}");
					(seen.state, seen.is_live) = (None, true);
					return;
				}
				let seen = Seen {
					first: frame,
					frames: frame,
					state: None,
					is_lost: false,
					is_live: true,
				};
				self.groups.insert(key, seen);
				self.order.push(key);
			}
			Got::Frame { key, index } => {
				let seen = self.groups.get_mut(&key).expect("a frame of no group");
				assert_eq!(seen.frames, index, "group {key} isn't contiguous");
				seen.frames += 1;
			}
			Got::End { key, frames, state } => {
				let seen = self.groups.get_mut(&key).expect("the end of no group");
				assert_eq!(seen.frames, frames, "group {key} ended elsewhere");
				seen.state = Some(state);
			}
			Got::Lost { key } => self.groups.get_mut(&key).expect("no such group").is_lost = true,
			Got::Skipped { key } => {
				self.skipped.insert(key);
			}
			Got::PermanentDrop { start, end } => {
				for key in start..end.min(start.saturating_add(1024)) {
					self.skipped.insert(key);
				}
				self.dropped.push((start, end));
			}
			Got::Dropped { start, end } => self.dropped.push((start, end)),
			Got::Finished | Got::Failed => self.over = Some(got),
			Got::Garbled { key, index } => panic!("frame {index} of group {key} has other bytes"),
			Got::Pending | Got::Again => unreachable!(),
		}
	}

	pub fn keys(&self) -> Vec<u64> {
		self.groups.keys().copied().collect()
	}

	pub fn is_dropped(&self, key: u64) -> bool {
		self.dropped.iter().any(|&(start, end)| (start..end).contains(&key))
	}
}

/// All of these, or only the first under Miri, which takes a thousand times as long and looks for something else.
pub fn few<T>(all: impl IntoIterator<Item = T>) -> impl Iterator<Item = T> {
	all.into_iter().take(if cfg!(miri) { 1 } else { usize::MAX })
}

pub fn want(start: Join) -> Want {
	Want {
		start,
		end: Stop::Never,
		priority: 0,
		order: Order::Ascending,
		max_delay: None,
	}
}

pub fn ending(start: Join, end: Stop) -> Want {
	Want { end, ..want(start) }
}

pub fn live(max_delay: u64) -> Join {
	Join::Live {
		max_delay: Some(max_delay),
	}
}

pub struct Net {
	pub worlds: Vec<World>,
	pub links: Vec<Link>,
	pub truth: Truth,
	pub viewers: BTreeMap<u64, Viewer>,
	pub packets: VecDeque<Packet>,
	/// All that was delivered so far.
	pub log: Vec<Packet>,
	/// Which packets have to wait.
	pub hold: Option<fn(&Packet) -> bool>,
	max_age: Option<u64>,
	feeds: BTreeMap<(usize, u64), Feed>,
	subs: BTreeMap<u64, Sub>,
	asked: BTreeMap<(usize, u64), Asked>,
	/// The live subscriptions that were answered, whose groups may come.
	opened: BTreeSet<(usize, u64)>,
	/// Bits that pick the next stream, or first come, first served.
	random: Option<u64>,
	/// One in so many group streams is lost over a session, and then its server only says that the group doesn't come.
	pub losses: Option<usize>,
	/// Those that were: the client, its subscription, and the group.
	lost: BTreeSet<(usize, u64, u64)>,
	ids: u64,
}

impl Net {
	/// Nodes 0, 1, and so on, whose caches hold so many bytes. The first one publishes.
	pub fn new(capacities: &[u64]) -> Net {
		Net::aging(capacities, None)
	}

	/// The same, with the publisher's word for how many milliseconds a group may be kept.
	pub fn aging(capacities: &[u64], max_age: Option<u64>) -> Net {
		let mut net = Net {
			worlds: (0..)
				.zip(capacities)
				.map(|(node, &capacity)| World::new(node + 1, capacity, Some(5000), max_age))
				.collect(),
			links: Vec::new(),
			truth: Truth::default(),
			viewers: BTreeMap::new(),
			packets: VecDeque::new(),
			log: Vec::new(),
			hold: None,
			max_age: None,
			feeds: BTreeMap::new(),
			subs: BTreeMap::new(),
			asked: BTreeMap::new(),
			opened: BTreeSet::new(),
			random: None,
			losses: None,
			lost: BTreeSet::new(),
			ids: 1000,
		};
		net.take(0, Op::Publish);
		net
	}

	/// The publisher, and so many relays or clients behind each other.
	pub fn chain(capacities: &[u64]) -> Net {
		let mut net = Net::new(capacities);
		for node in 1..capacities.len() {
			net.connect(node - 1, node, 1);
		}
		net
	}

	/// Has the streams pass each other from now on.
	pub fn shuffle(&mut self, seed: u64) {
		self.random = Some(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
	}

	pub fn random(&mut self, below: usize) -> usize {
		let bits = self.random.get_or_insert(1);
		*bits ^= *bits << 13;
		*bits ^= *bits >> 7;
		*bits ^= *bits << 17;
		(*bits >> 20) as usize % below.max(1)
	}

	/// Takes a step in one node, which has to be possible.
	pub fn take(&mut self, node: usize, op: Op) -> Reply {
		let reply = self.worlds[node].take(op);
		if std::env::var_os("TRACE").is_some() && !matches!(reply, Reply::Ready(None) | Reply::Action(None) | Reply::Fetch(None)) {
			eprintln!("{node}: {op:?} -> {reply:?}");
		}
		assert_ne!(reply, Reply::Closed);
		assert_ne!(reply, Reply::Refused, "{node}: {op:?}");
		reply
	}

	// ---- Sessions

	/// A session, over which the first node announces the broadcast to the second one.
	pub fn connect(&mut self, server: usize, client: usize, cost: u64) -> usize {
		let link = self.join(server, client);
		self.announce(link, server, cost);
		link
	}

	/// One without anything announced yet.
	pub fn join(&mut self, one: usize, other: usize) -> usize {
		let mut peers = [0, 0];
		// What the first end calls the other one.
		for (at, node) in [one, other].into_iter().enumerate() {
			let Reply::Peer(peer) = self.take(node, Op::Connect) else {
				unreachable!()
			};
			peers[at] = peer;
		}
		self.links.push(Link {
			ends: [one, other],
			peers,
			is_alive: true,
			is_held: [false, false],
		});
		self.links.len() - 1
	}

	fn end(&self, link: usize, node: usize) -> usize {
		if self.links[link].ends[0] == node { 0 } else { 1 }
	}

	pub fn announce(&mut self, link: usize, from: usize, cost: u64) {
		let at = 1 - self.end(link, from);
		let Link { ends, peers, .. } = self.links[link];
		self.take(
			ends[at],
			Op::Announce {
				peer: peers[at],
				node: from as u64 + 1,
				cost,
			},
		);
		self.settle(ends[at]);
	}

	pub fn retract(&mut self, link: usize, from: usize, is_ended: bool) {
		let at = 1 - self.end(link, from);
		let Link { ends, peers, .. } = self.links[link];
		self.take(
			ends[at],
			Op::Retract {
				peer: peers[at],
				is_ended,
			},
		);
		self.settle(ends[at]);
	}

	/// This end says that it goes away soon.
	pub fn goaway(&mut self, link: usize, from: usize) {
		let at = 1 - self.end(link, from);
		let Link { ends, peers, .. } = self.links[link];
		self.take(ends[at], Op::Goaway { peer: peers[at] });
		self.settle(ends[at]);
	}

	/// Holds what goes to this node over the session, or lets it go on.
	pub fn hold_link(&mut self, link: usize, to: usize, is_held: bool) {
		let at = self.end(link, to);
		self.links[link].is_held[at] = is_held;
	}

	/// The session dies, with all that is on its way.
	pub fn cut(&mut self, link: usize) {
		self.links[link].is_alive = false;
		self.packets.retain(|it| it.link != Some(link));
		let Link { ends, peers, .. } = self.links[link];
		let gone: Vec<(u64, Sub)> = self
			.subs
			.iter()
			.filter(|(_, it)| it.link == link)
			.map(|(id, it)| (*id, *it))
			.collect();
		for (node, peer) in ends.into_iter().zip(peers) {
			self.take(node, Op::Leave { peer });
		}
		for (sub, Sub { client, server, id, is_fetch, .. }) in gone {
			self.subs.remove(&sub);
			// It has none if that was still on its way.
			self.worlds[server].take(Op::Unserve { sub });
			if !is_fetch {
				self.take(client, Op::Closed { source: id });
			} else if self.asked.contains_key(&(client, id)) {
				self.refetch(client, id);
			}
		}
		for node in ends {
			self.settle(node);
		}
	}

	// ---- Publishing

	/// Has the readers of the publisher's process get what is new.
	pub fn publish(&mut self) {
		let mut fresh = Vec::new();
		for (&(node, source), feed) in &mut self.feeds {
			fresh.extend(feed.next(&self.truth).into_iter().map(|sent| (node, source, sent)));
		}
		for (node, source, sent) in fresh {
			self.packets.push_back(Packet {
				link: None,
				to: node,
				body: Body::Live { source, sent },
			});
		}
	}

	pub fn open(&mut self, key: u64) {
		self.truth.groups.insert(key, Made { frames: 0, state: None });
		self.publish();
	}

	pub fn frames(&mut self, key: u64, count: u64) {
		self.truth.groups.get_mut(&key).unwrap().frames += count;
		self.publish();
	}

	pub fn finish_group(&mut self, key: u64) {
		self.truth.groups.get_mut(&key).unwrap().state = Some(State::Complete { end_ts: None });
		self.publish();
	}

	pub fn abort_group(&mut self, key: u64) {
		self.truth.groups.get_mut(&key).unwrap().state = Some(State::Incomplete(Cut::Declared));
		self.publish();
	}

	/// A whole group.
	pub fn group(&mut self, key: u64, frames: u64) {
		self.open(key);
		self.frames(key, frames);
		self.finish_group(key);
	}

	pub fn skip(&mut self, key: u64) {
		self.truth.skipped.insert(key);
		self.publish();
	}

	pub fn end_track(&mut self) {
		self.truth.end = Some(self.truth.latest());
		self.publish();
	}

	pub fn advance(&mut self, millis: u64) {
		for node in 0..self.worlds.len() {
			self.take(node, Op::Advance(millis));
			self.settle(node);
		}
	}

	// ---- Reading

	pub fn view(&mut self, node: usize, want: Want) -> u64 {
		self.ids += 1;
		let id = self.ids;
		self.viewers.insert(
			id,
			Viewer {
				node,
				want,
				groups: BTreeMap::new(),
				order: Vec::new(),
				skipped: BTreeSet::new(),
				dropped: Vec::new(),
				over: None,
			},
		);
		self.take(node, Op::Read { reader: id, want });
		self.settle(node);
		id
	}

	pub fn update(&mut self, viewer: u64, priority: i8, order: Order, max_delay: Option<u64>) {
		let node = self.viewers[&viewer].node;
		self.take(
			node,
			Op::Update {
				reader: viewer,
				priority,
				order,
				max_delay,
			},
		);
		self.settle(node);
	}

	pub fn stop(&mut self, viewer: u64) -> Viewer {
		let it = self.viewers.remove(&viewer).unwrap();
		self.take(it.node, Op::Stop { reader: viewer });
		self.settle(it.node);
		it
	}

	pub fn got(&self, viewer: u64) -> &Viewer {
		&self.viewers[&viewer]
	}

	/// The viewer has these groups, whole and as they were made, and no other ones from there on.
	#[track_caller]
	pub fn expect(&self, viewer: u64, keys: impl IntoIterator<Item = u64>) {
		let it = &self.viewers[&viewer];
		let keys: Vec<u64> = keys.into_iter().collect();
		assert_eq!(it.keys(), keys, "{viewer} of {}: {:?}", it.node, it.over);
		for key in keys {
			let (seen, made) = (it.groups[&key], &self.truth.groups[&key]);
			assert_eq!((seen.first, seen.frames), (0, made.frames), "group {key} of {viewer}");
			let is_whole = matches!(seen.state, Some(State::Complete { .. }));
			assert_eq!(is_whole, matches!(made.state, Some(State::Complete { .. })), "group {key} of {viewer}");
			assert!(!seen.is_lost, "group {key} of {viewer}");
		}
	}

	/// Whether a viewer of a track that ended had all groups that it wanted, each once and whole. `at` is the latest group when it
	/// came. A group that a broken session cut may end early, if `may_cut`, and then it has to say so. One that comes later than
	/// the viewer waits may be left out, which it has to say too. Counts both kinds.
	pub fn is_whole(&self, viewer: u64, at: u64, may_cut: bool) -> Result<(usize, usize), String> {
		let it = &self.viewers[&viewer];
		let had = it.keys();
		// All that it knows of.
		let mut keys = had.clone();
		if it.want.max_delay.is_some() {
			keys.extend(it.dropped.iter().flat_map(|&(start, end)| self.truth.groups.range(start..end).map(|it| *it.0)));
			keys.sort();
		}
		if it.over != Some(Got::Finished) {
			return Err("it never learns that the track is over".into());
		}
		let first = match it.want.start {
			Join::Oldest => 0,
			Join::Time(t) => *self.truth.groups.range(..=t).next_back().unwrap().0,
			_ => keys.first().copied().unwrap_or(at),
		};
		// The key of the first group that it doesn't want. What the latest one is only its node knows, which may be behind.
		let last = keys.last().map_or(0, |key| key + 1);
		let stop = match it.want.end {
			Stop::Never => u64::MAX,
			Stop::Key(key) | Stop::Time(key) => key + 1,
			Stop::BeforeKey(key) => key,
			Stop::Latest | Stop::BeforeLatest => last,
		};
		if had.last().is_some_and(|&key| key >= stop) {
			return Err("it goes on past its end".into());
		}
		if had.is_empty() && matches!(it.want.start, Join::Latest | Join::Live { .. }) && stop < u64::MAX {
			// By the time that anyone knew what is live, that was past the end.
			return Ok((0, 0));
		}
		if first.max(at) < stop && keys.first().is_none_or(|&key| key > at.max(first)) {
			return Err("it begins too late".into());
		}
		let is_late = it.want.max_delay.is_some();
		let is_any_late = self.viewers.values().any(|it| it.want.max_delay.is_some());
		let (mut groups, mut cuts) = (0, 0);
		for (key, made) in self.truth.groups.range(first..stop.max(first)) {
			let Some(seen) = it.groups.get(key) else {
				if is_late && it.is_dropped(*key) {
					continue;
				}
				if self.losses.is_some() && it.is_dropped(*key) {
					// The other relay was asked, and hadn't heard of it yet.
					cuts += 1;
					continue;
				}
				let what = if it.is_dropped(*key) { "a group was dropped" } else { "a group is missing, and nobody says so" };
				return Err(format!("group {key}: {what}"));
			};
			// Or its source gave up on it for that, as it does if nobody who reads there then waits longer.
			let is_given_up = seen.is_live && seen.state == Some(State::Incomplete(Cut::Truncated));
			if is_late && seen.is_lost || is_any_late && is_given_up {
				continue;
			}
			// Its live stream may be lost while it is open, and then a fetch only has what there was of it.
			let is_fetched = seen.first == 0 && !seen.is_live && seen.frames <= made.frames;
			if self.losses.is_some() && is_fetched && seen.state == Some(State::Incomplete(Cut::Truncated)) {
				continue;
			}
			if may_cut && seen.state == Some(State::Incomplete(Cut::Truncated)) {
				if seen.first > 0 || !seen.is_live || seen.frames > made.frames {
					return Err("a group was cut that isn't live".into());
				}
				cuts += 1;
				continue;
			}
			groups += 1;
			if (seen.first, seen.frames) != (0, made.frames) || !matches!(seen.state, Some(State::Complete { .. })) {
				return Err(format!("group {key} isn't whole: {seen:?} of {made:?}"));
			}
		}
		Ok((groups, cuts))
	}

	/// How many subscriptions or fetches of this node were answered or are on their way.
	pub fn asks(&self, node: usize, is_fetch: bool) -> usize {
		self.subs.values().filter(|it| it.client == node && it.is_fetch == is_fetch).count()
	}

	pub fn in_flight(&self) -> usize {
		self.packets.len()
	}

	// ---- What the nodes do

	/// Does all that the node can do for now.
	pub fn settle(&mut self, node: usize) {
		for _ in 0..STEPS {
			let mut is_busy = false;
			// Taking the last one also hands out the answers, which wakes those who wait for them.
			while let Reply::Fetch(Some((fetch, to))) = self.take(node, Op::Fetch) {
				is_busy = true;
				self.fetch(node, fetch, to);
			}
			while let Reply::Action(Some(call)) = self.take(node, Op::Action) {
				is_busy = true;
				self.call(node, call);
			}
			while let Reply::Ready(Some(id)) = self.take(node, Op::Ready) {
				is_busy = true;
				if self.viewers.contains_key(&id) {
					self.poll(id);
				} else if self.subs.contains_key(&id) {
					self.serve(id);
				}
			}
			if !is_busy {
				return;
			}
		}
		panic!("node {node} never settles");
	}

	fn poll(&mut self, id: u64) {
		let node = self.viewers[&id].node;
		for _ in 0..STEPS {
			if self.viewers[&id].over.is_some() {
				return;
			}
			let Reply::Got(got) = self.take(node, Op::Poll { reader: id }) else {
				unreachable!()
			};
			match got {
				Got::Pending => return,
				Got::Again => {}
				_ => self.viewers.get_mut(&id).unwrap().got(got),
			}
		}
		panic!("{id} never waits");
	}

	/// Sends what a peer's subscription or fetch has.
	fn serve(&mut self, sub: u64) {
		let Sub {
			link,
			client,
			server,
			id,
			is_fetch,
			is_over,
		} = self.subs[&sub];
		if is_over {
			return;
		}
		for _ in 0..STEPS {
			let Reply::Sent(sent) = self.take(server, Op::Next { sub }) else {
				unreachable!()
			};
			assert!(!matches!(sent, Sent::Garbled { .. }), "{sent:?} of {server}");
			if sent == Sent::Pending {
				return;
			}
			if sent == Sent::Again {
				continue;
			}
			let is_over = matches!(sent, Sent::Done | Sent::Failed | Sent::Finish { .. });
			let body = if is_fetch {
				Body::Fetched {
					fetch: id,
					sent,
				}
			} else if sent == Sent::Failed && self.route(server) == To::Nobody {
				Body::Closed { source: id }
			} else {
				Body::Live { source: id, sent }
			};
			self.packets.push_back(Packet {
				link: Some(link),
				to: client,
				body,
			});
			if is_over {
				self.subs.get_mut(&sub).unwrap().is_over = true;
				self.take(server, Op::Unserve { sub });
				return;
			}
		}
		panic!("{sub} never waits");
	}

	pub fn route(&mut self, node: usize) -> To {
		let Reply::Route(to) = self.take(node, Op::Route) else {
			unreachable!()
		};
		to
	}

	/// The session, and the node at its other end.
	fn peer(&self, node: usize, peer: u64) -> (usize, usize) {
		for (at, link) in self.links.iter().enumerate() {
			for end in 0..2 {
				if link.ends[end] == node && link.peers[end] == peer {
					return (at, link.ends[1 - end]);
				}
			}
		}
		panic!("node {node} has no peer {peer}");
	}

	fn sub_of(&self, client: usize, id: u64, is_fetch: bool) -> Option<u64> {
		let mut subs = self.subs.iter();
		let found = subs.find(|(_, it)| it.client == client && it.id == id && it.is_fetch == is_fetch)?;
		Some(*found.0)
	}

	fn ask(&mut self, node: usize, peer: u64, id: u64, is_fetch: bool, body: impl FnOnce(u64) -> Body) {
		let (link, server) = self.peer(node, peer);
		if !self.links[link].is_alive {
			return;
		}
		self.ids += 1;
		let sub = self.ids;
		self.subs.insert(
			sub,
			Sub {
				link,
				client: node,
				server,
				id,
				is_fetch,
				is_over: false,
			},
		);
		if is_fetch {
			self.asked.get_mut(&(node, id)).unwrap().sub = Some(sub);
		}
		self.packets.push_back(Packet {
			link: Some(link),
			to: server,
			body: body(sub),
		});
	}

	fn tell(&mut self, sub: Option<u64>, body: impl FnOnce(u64) -> Body) {
		let Some(sub) = sub else { return };
		let Some(Sub { link, server, .. }) = self.subs.get(&sub) else {
			return;
		};
		self.packets.push_back(Packet {
			link: Some(*link),
			to: *server,
			body: body(sub),
		});
	}

	fn call(&mut self, node: usize, call: Call) {
		match call {
			Call::Subscribe {
				source,
				peer: Some(peer),
				start,
				priority,
				max_delay,
			} => self.ask(node, peer, source, false, |sub| Body::Subscribe {
				sub,
				start,
				priority,
				max_delay,
			}),
			Call::Subscribe { source, start, .. } => {
				assert_eq!(node, 0, "only the first node publishes");
				let feed = Feed {
					start,
					..Feed::default()
				};
				self.feeds.insert((node, source), feed);
				self.publish();
			}
			Call::Update {
				source,
				priority,
				max_delay,
			} => {
				let sub = self.sub_of(node, source, false);
				self.tell(sub, |sub| Body::Update {
					sub,
					priority,
					max_delay,
				});
			}
			Call::Unsubscribe { source } => {
				self.feeds.remove(&(node, source));
				let sub = self.sub_of(node, source, false);
				self.tell(sub, |sub| Body::Cancel { sub });
			}
			Call::Detach { peer } => {
				let (link, _) = self.peer(node, peer);
				let gone: Vec<(u64, Sub)> = self
					.subs
					.iter()
					.filter(|(_, it)| it.link == link && it.server == node && !it.is_fetch && !it.is_over)
					.map(|(id, it)| (*id, *it))
					.collect();
				for (sub, it) in gone {
					self.subs.remove(&sub);
					self.packets.retain(|it| it.stream() != (node, Stream::Ask(sub)));
					// It isn't there yet if the request is still on its way.
					self.worlds[node].take(Op::Unserve { sub });
					self.packets.push_back(Packet {
						link: Some(link),
						to: it.client,
						body: Body::Closed { source: it.id },
					});
				}
			}
		}
	}

	fn fetch(&mut self, node: usize, fetch: Fetch, to: To) {
		match fetch {
			Fetch::Open {
				fetch,
				span,
				is_probe,
				priority,
			} => {
				let asked = Asked {
					span,
					is_probe,
					priority,
					sub: None,
					left: None,
					covered: Vec::new(),
				};
				self.asked.insert((node, fetch), asked);
				self.fetch_from(node, fetch, to);
			}
			Fetch::Update { fetch, priority } => {
				if let Some(asked) = self.asked.get_mut(&(node, fetch)) {
					asked.priority = priority;
					let sub = asked.sub;
					self.tell(sub, |sub| Body::FetchUpdate { sub, priority });
				}
			}
			Fetch::Cancel { fetch } => {
				if let Some(asked) = self.asked.remove(&(node, fetch)) {
					self.tell(asked.sub, |sub| Body::Cancel { sub });
				}
				self.packets.retain(|it| it.stream() != (node, Stream::Fetch(fetch)));
			}
			Fetch::Pause { .. } => {}
		}
	}

	fn fetch_from(&mut self, node: usize, fetch: u64, to: To) {
		let Asked {
			span,
			is_probe,
			priority,
			..
		} = self.asked[&(node, fetch)].clone();
		match to {
			To::Peer(peer) => self.ask(node, peer, fetch, true, |sub| Body::Fetch { sub, span, priority }),
			To::Here => {
				let mut answers = self.truth.fetch(span);
				if is_probe {
					answers.truncate(1);
					answers.push(Sent::Done);
				}
				for sent in answers {
					self.packets.push_back(Packet {
						link: None,
						to: node,
						body: Body::Fetched { fetch, sent },
					});
				}
			}
			To::Nobody => self.packets.push_back(Packet {
				link: None,
				to: node,
				body: Body::Fetched {
					fetch,
					sent: Sent::Failed,
				},
			}),
		}
	}

	/// The session that a fetch went over is gone, so it asks another one for what is left.
	fn refetch(&mut self, node: usize, fetch: u64) {
		let asked = self.asked.get_mut(&(node, fetch)).unwrap();
		asked.sub = None;
		if let Some((start, end)) = asked.left {
			asked.span.from = Start::Key(start);
			asked.span.end = End::Before(end);
		}
		let to = self.route(node);
		self.fetch_from(node, fetch, to);
	}

	// ---- What is on its way

	fn is_ready(&self, packet: &Packet, passed: &[(usize, Stream)]) -> bool {
		if self.hold.is_some_and(|hold| hold(packet)) || passed.contains(&packet.stream()) {
			return false;
		}
		if let Some(link) = packet.link {
			if self.links[link].is_held[self.end(link, packet.to)] {
				return false;
			}
		}
		if let Body::Live {
			source,
			sent: Sent::Finish { .. },
		} = packet.body
		{
			// The track ends once all that its groups' streams had was read.
			let is_open = |it: &(usize, Stream)| it.0 == packet.to && matches!(it.1, Stream::Group(at, _) if at == source);
			if passed.iter().any(is_open) {
				return false;
			}
		}
		// An adapter keeps a group until its subscription was answered.
		match packet.stream() {
			(to, Stream::Group(source, _)) => self.opened.contains(&(to, source)),
			_ => true,
		}
	}

	/// Delivers one packet. False if all have to wait.
	pub fn step(&mut self) -> bool {
		let mut passed = Vec::new();
		let mut ready = Vec::new();
		for (at, packet) in self.packets.iter().enumerate() {
			if self.is_ready(packet, &passed) {
				ready.push(at);
				if self.random.is_none() {
					break;
				}
			}
			passed.push(packet.stream());
		}
		if ready.is_empty() {
			return false;
		}
		let at = if self.random.is_some() { ready[self.random(ready.len())] } else { ready[0] };
		let packet = self.packets.remove(at).unwrap();
		self.log.push(packet.clone());
		let over = match packet.body {
			Body::Live {
				source,
				sent: Sent::Finish { .. } | Sent::Failed,
			}
			| Body::Closed { source } => Some((source, false)),
			Body::Fetched {
				fetch,
				sent: Sent::Done | Sent::Failed,
			} => Some((fetch, true)),
			_ => None,
		};
		if let Some(sub) = over.and_then(|(id, is_fetch)| self.sub_of(packet.to, id, is_fetch)) {
			self.subs.remove(&sub);
		}
		self.deliver(packet);
		true
	}

	/// Delivers all that doesn't have to wait.
	pub fn run(&mut self) {
		for _ in 0..STEPS {
			if !self.step() {
				return;
			}
		}
		panic!("it never ends");
	}

	fn deliver(&mut self, packet: Packet) {
		let Packet { link, to, body } = packet;
		match body {
			Body::Subscribe {
				sub,
				start,
				priority,
				max_delay,
			} => {
				let link = link.unwrap();
				let peer = self.links[link].peers[self.end(link, to)];
				let op = Op::Serve {
					sub,
					peer,
					start,
					priority,
					max_delay,
				};
				if self.worlds[to].take(op) == Reply::Refused {
					// It has no other route than the one through who asks.
					let it = self.subs.remove(&sub).unwrap();
					self.packets.push_back(Packet {
						link: Some(link),
						to: it.client,
						body: Body::Closed { source: it.id },
					});
				}
			}
			Body::Update {
				sub,
				priority,
				max_delay,
			} => {
				self.worlds[to].take(Op::UpdateServed {
					sub,
					priority,
					max_delay,
				});
			}
			Body::Fetch { sub, span, priority } => {
				let link = link.unwrap();
				let peer = self.links[link].peers[self.end(link, to)];
				let op = Op::ServeFetch {
					sub,
					peer,
					span,
					priority,
				};
				if self.worlds[to].take(op) == Reply::Refused {
					let it = self.subs.remove(&sub).unwrap();
					self.packets.push_back(Packet {
						link: Some(link),
						to: it.client,
						body: Body::Fetched {
							fetch: it.id,
							sent: Sent::Failed,
						},
					});
				}
			}
			Body::FetchUpdate { sub, priority } => {
				self.worlds[to].take(Op::UpdateFetch { sub, priority });
			}
			Body::Cancel { sub } => {
				if self.subs.remove(&sub).is_some_and(|it| !it.is_over) {
					self.take(to, Op::Unserve { sub });
				}
			}
			Body::Closed { source } => {
				self.take(to, Op::Closed { source });
			}
			Body::Live { source, sent } => {
				let sent = if link.is_some() { self.lose(to, source, sent) } else { Some(sent) };
				if let Some(sent) = sent {
					self.live(to, source, sent);
				}
			}
			Body::Fetched { fetch, sent } => self.fetched(link, to, fetch, sent),
		}
		self.settle(to);
	}

	/// What comes instead over a session that loses streams. `None` for the rest of one that is lost.
	fn lose(&mut self, node: usize, source: u64, sent: Sent) -> Option<Sent> {
		match (sent, self.losses) {
			(Sent::Open { key, .. }, Some(losses)) if self.random(losses) == 0 => {
				self.lost.insert((node, source, key));
				Some(Sent::Drop { start: key, end: key + 1 })
			}
			(Sent::Frame { key, .. } | Sent::End { key, .. }, _) if self.lost.contains(&(node, source, key)) => None,
			_ => Some(sent),
		}
	}

	fn live(&mut self, node: usize, source: u64, sent: Sent) {
		let op = match sent {
			Sent::Ok {
				live_key,
				max_age,
				has_ended,
			} => {
				self.opened.insert((node, source));
				Op::Opened {
					source,
					live_key,
					max_age: max_age.or(self.max_age),
					has_ended,
				}
			}
			Sent::Open { key, prev, first } => Op::Open {
				source,
				key,
				prev,
				first,
			},
			Sent::Frame { key, index, len } => Op::Frame {
				source,
				key,
				index,
				len,
			},
			Sent::End { key, finish } => Op::EndGroup { source, key, finish },
			Sent::Skip { key, prev } => Op::Skip { source, key, prev },
			Sent::Skipped { start, end } => Op::DropPermanent { source, start, end },
			Sent::Drop { start, end } => Op::Drop { source, start, end },
			Sent::Finish { last_key } => Op::Finish { source, last_key },
			Sent::Failed => Op::Failed { source },
			_ => panic!("{sent:?} isn't live"),
		};
		self.take(node, op);
	}

	fn fetched(&mut self, link: Option<usize>, node: usize, fetch: u64, sent: Sent) {
		let Some(asked) = self.asked.get_mut(&(node, fetch)) else {
			return;
		};
		// Groups may complete out of order on `ServeFetch`, so track covered ranges and advance `left` only across contiguous edges.
		let mut pass = |start: u64, end: u64| {
			if start >= end {
				return;
			}
			let Some(left) = &mut asked.left else {
				return;
			};
			let lo = start.max(left.0);
			let hi = end.min(left.1);
			if lo >= hi {
				return;
			}
			asked.covered.push((lo, hi));
			asked.covered.sort_unstable();
			let mut merged: Vec<(u64, u64)> = Vec::with_capacity(asked.covered.len());
			for (s, e) in asked.covered.drain(..) {
				if let Some(last) = merged.last_mut() {
					if s <= last.1 {
						last.1 = last.1.max(e);
						continue;
					}
				}
				merged.push((s, e));
			}
			if let Some(&(s, e)) = merged.first() {
				if s <= left.0 {
					left.0 = left.0.max(e);
					merged.remove(0);
				}
			}
			if let Some(&(s, e)) = merged.last() {
				if e >= left.1 {
					left.1 = left.1.min(s);
					merged.pop();
				}
			}
			if left.0 >= left.1 {
				left.0 = left.1;
				merged.clear();
			}
			asked.covered = merged;
		};
		let op = match sent {
			Sent::Resolved { start, end, largest } => {
				if asked.left.is_none() {
					asked.left = start.zip(end);
				}
				Op::Resolve { fetch, start, end, largest }
			}
			Sent::Group {
				key,
				prev,
				state,
				frames,
				len,
			} => {
				pass(key, key + 1);
				// A session only says that it has no more.
				let state = match state {
					State::Incomplete(_) if link.is_some() => State::Incomplete(Cut::Truncated),
					_ => state,
				};
				Op::Bring {
					fetch,
					key,
					prev,
					state,
					frames,
					len,
				}
			}
			Sent::PullOpen { key, prev, first } => Op::PullOpen {
				fetch,
				key,
				prev,
				frame_start: first,
			},
			Sent::PullFrame { key, index, len } => Op::PullFrame { fetch, key, index, len },
			Sent::PullEnd { key, state } => {
				pass(key, key + 1);
				let state = match state {
					State::Incomplete(_) if link.is_some() => State::Incomplete(Cut::Truncated),
					_ => state,
				};
				Op::PullEnd { fetch, key, state }
			}
			Sent::Skipped { start, end } => {
				pass(start, end);
				Op::Skipped { fetch, start, end }
			}
			Sent::Gone { start, end } => {
				pass(start, end);
				Op::Gone { fetch, start, end }
			}
			Sent::Done | Sent::Failed => {
				self.asked.remove(&(node, fetch));
				Op::FinishFetch {
					fetch,
					is_failed: sent == Sent::Failed,
				}
			}
			_ => panic!("{sent:?} isn't of a fetch"),
		};
		self.take(node, op);
	}

	// ---- What it took

	/// The live subscriptions that went over a session, and where each began.
	pub fn subscribed(&self, link: usize) -> Vec<Option<(u64, u64)>> {
		self.of(link)
			.filter_map(|body| match body {
				Body::Subscribe { start, .. } => Some(*start),
				_ => None,
			})
			.collect()
	}

	pub fn fetched_over(&self, link: usize) -> Vec<Span> {
		self.of(link)
			.filter_map(|body| match body {
				Body::Fetch { span, .. } => Some(*span),
				_ => None,
			})
			.collect()
	}

	/// The frames of a group that were sent live over a session.
	pub fn sent_live(&self, link: usize, group: u64) -> Vec<u64> {
		self.of(link)
			.filter_map(|body| match body {
				Body::Live {
					sent: Sent::Frame { key, index, .. },
					..
				} if *key == group => Some(*index),
				_ => None,
			})
			.collect()
	}

	/// The whole groups that a session's fetches brought.
	pub fn sent_past(&self, link: usize) -> Vec<u64> {
		self.of(link)
			.filter_map(|body| match body {
				Body::Fetched {
					sent: Sent::Group { key, .. },
					..
				} => Some(*key),
				_ => None,
			})
			.collect()
	}

	/// The groups that a node answers a fetch with all by itself: their keys, frames, and how long each frame is.
	pub fn sent_from_cache(&mut self, node: usize, span: Span) -> Vec<(u64, u64, u32)> {
		self.ids += 1;
		let sub = self.ids;
		let Reply::Peer(peer) = self.take(node, Op::Connect) else {
			unreachable!()
		};
		let op = Op::ServeFetch {
			sub,
			peer,
			span,
			priority: 0,
		};
		self.take(node, op);
		let mut out = Vec::new();
		for _ in 0..STEPS {
			match self.take(node, Op::Next { sub }) {
				Reply::Sent(Sent::Group { key, frames, len, .. }) => out.push((key, frames, len)),
				Reply::Sent(Sent::Done | Sent::Pending | Sent::Failed) => break,
				Reply::Sent(Sent::Garbled { key, index }) => panic!("frame {index} of group {key} has other bytes"),
				_ => {}
			}
		}
		self.take(node, Op::Unserve { sub });
		out
	}

	/// The groups that a node's cache has: their keys, how many frames, and how they ended.
	pub fn cached(&mut self, node: usize) -> Vec<(u64, u64, State)> {
		let mut held = Vec::new();
		let mut from = 0;
		while let Reply::Cached(Some(it)) = self.take(node, Op::Cached { from }) {
			held.push(it);
			from = it.0 + 1;
		}
		held
	}

	pub fn of(&self, link: usize) -> impl Iterator<Item = &Body> {
		self.log.iter().filter(move |it| it.link == Some(link)).map(|it| &it.body)
	}

	/// Whether every node gave back all that it held.
	pub fn close(mut self) {
		for (node, world) in self.worlds.iter_mut().enumerate() {
			assert!(world.close(), "node {node} leaks");
		}
	}
}

// ---- One node, whose sources are the test's to play

/// All that a reader has for now, but for the frames.
pub fn drain(net: &mut Net, viewer: u64) -> Vec<Got> {
	let mut got = Vec::new();
	loop {
		match net.take(0, Op::Poll { reader: viewer }) {
			Reply::Got(Got::Pending) => return got,
			Reply::Got(Got::Again | Got::Frame { .. }) => {}
			Reply::Got(it @ (Got::Finished | Got::Failed)) => {
				got.push(it);
				return got;
			}
			Reply::Got(it) => got.push(it),
			_ => unreachable!(),
		}
	}
}

/// The subscriptions that a node starts by itself.
pub fn calls(net: &mut Net) -> Vec<(u64, Option<u64>, Option<(u64, u64)>)> {
	let mut calls = Vec::new();
	while let Reply::Action(Some(call)) = net.take(0, Op::Action) {
		if let Call::Subscribe { source, peer, start, .. } = call {
			calls.push((source, peer, start));
		}
	}
	calls
}

pub fn opened(net: &mut Net, source: u64, live_key: Option<u64>) {
	net.take(0, Op::Opened { source, live_key, max_age: None, has_ended: false });
}

/// A session of that node, over which the broadcast is announced to it.
pub fn neighbour(net: &mut Net, cost: u64) -> u64 {
	let Reply::Peer(peer) = net.take(0, Op::Connect) else {
		unreachable!()
	};
	net.take(0, Op::Announce { peer, node: 40 + peer, cost });
	peer
}

/// The spans that it asks for.
pub fn fetches(net: &mut Net) -> Vec<(u64, Span)> {
	let mut spans = Vec::new();
	while let Reply::Fetch(Some((it, _))) = net.take(0, Op::Fetch) {
		if let Fetch::Open { fetch, span, .. } = it {
			spans.push((fetch, span));
		}
	}
	spans
}

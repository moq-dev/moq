//! One track's viewers and its upstream, which answers as the publisher would.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use cache_cases::{Action, End, Live, Lookup, Made, Op, Order, Outcome, Prev, Reply, Span, Start, State, World};

/// What a fetch will still bring.
#[derive(Debug)]
pub struct Fetch {
	pub span: Span,
	pub is_probe: bool,
	pub priority: i8,
	pub is_resolved: bool,
	pub keys: VecDeque<u64>,
}

impl Fetch {
	fn next(&mut self) -> Option<u64> {
		if self.is_probe {
			return None;
		}
		match self.span.order {
			Order::Ascending => self.keys.pop_front(),
			Order::Descending => self.keys.pop_back(),
		}
	}
}

#[derive(Debug)]
struct Viewer {
	span: Span,
	priority: i8,
	/// What the publisher would answer. The viewer doesn't know, so this only judges it in the end.
	wanted: BTreeSet<u64>,
	/// Where its span starts, once it was told.
	start: Option<u64>,
	got: BTreeSet<u64>,
	asked: u32,
}

/// The track that upstream has. A tick is a millisecond.
#[derive(Clone, Debug)]
pub struct Publisher {
	pub groups: Vec<u64>,
	/// The group that ends one after its key. Any other stands until the next one.
	pub pause: Option<u64>,
	/// Whether no group says which one came before it.
	pub is_unlinked: bool,
}

pub struct Net {
	world: World,
	publisher: Publisher,
	pub fetches: BTreeMap<u64, Fetch>,
	viewers: BTreeMap<u64, Viewer>,
	canceled: BTreeSet<u64>,
	pub sent: Vec<Action>,
	/// How often upstream brought each group.
	pub brought: BTreeMap<u64, u32>,
	/// The first rule that was broken.
	pub broken: Option<&'static str>,
	pub has_failed: bool,
}

impl Net {
	pub fn new(capacity: u64, publisher: Publisher, is_warm: bool) -> Self {
		let mut world = World::new(1, capacity);
		world.take(Op::Open {
			track: 0,
			max_age: None,
		});
		if let (true, Some(&key)) = (is_warm, publisher.groups.last()) {
			let live = Live {
				key,
				ts: key,
				timescale: 1000,
			};
			world.take(Op::SetLive(Some(live)));
		}
		Self {
			world,
			publisher,
			fetches: BTreeMap::new(),
			viewers: BTreeMap::new(),
			canceled: BTreeSet::new(),
			sent: Vec::new(),
			brought: BTreeMap::new(),
			broken: None,
			has_failed: false,
		}
	}

	pub fn take(&mut self, op: Op) -> Reply {
		self.world.take(op)
	}

	fn break_rule(&mut self, rule: &'static str) {
		self.broken.get_or_insert(rule);
	}

	pub fn group(&self, key: u64) -> Made {
		let below = self.publisher.groups.iter().rev().find(|&&it| it < key);
		let end_ts = (self.publisher.pause == Some(key)).then_some(key + 1);
		Made {
			key,
			prev: match below {
				_ if self.publisher.is_unlinked => Prev::Unknown,
				Some(&below) => Prev::Group(below),
				None => Prev::First,
			},
			state: State::Complete { end_ts },
			first_frame: 0,
			frames: 1,
		}
	}

	/// The group that holds a time, or else the next.
	fn at(&self, t: u64) -> u64 {
		let holds = self.publisher.groups.iter().rev().find(|&&key| key <= t);
		holds
			.copied()
			.filter(|&key| key == t || self.publisher.pause != Some(key))
			.unwrap_or(t)
	}

	/// The groups that a span leads to.
	pub fn answer(&self, span: Span) -> Vec<u64> {
		let last = self.publisher.groups.last().copied();
		let from = match span.from {
			Start::Key(key) | Start::Position { key, .. } => key,
			Start::Time(t) => self.at(t),
			Start::LiveBack(millis) => self.at(last.unwrap_or(0).saturating_sub(millis)),
		};
		let is_in = |key: u64| match span.end {
			End::Before(end) => key < end,
			End::Latest => true,
			End::BeforeLatest => Some(key) != last,
		};
		self.publisher
			.groups
			.iter()
			.copied()
			.filter(|&key| key >= from && is_in(key))
			.collect()
	}

	/// A viewer asks for a span.
	pub fn ask(&mut self, viewer: u64, span: Span, priority: i8) {
		let wanted: BTreeSet<u64> = self.answer(span).into_iter().collect();
		self.viewers.insert(
			viewer,
			Viewer {
				span,
				priority,
				wanted,
				start: match span.from {
					Start::Key(key) => Some(key),
					_ => None,
				},
				got: BTreeSet::new(),
				asked: 0,
			},
		);
		self.request(viewer);
	}

	/// Asks for all that the viewer can't tell that it has, and reads what the cache has of that.
	fn request(&mut self, id: u64) {
		let Some(viewer) = self.viewers.get(&id) else {
			return;
		};
		let mut span = viewer.span;
		if let Some(start) = viewer.start {
			let links = viewer.got.iter().map(|&key| (key, self.group(key).prev));
			let next = links.fold(start, |next, (key, prev)| {
				let is_next = key == next || key > next && matches!(prev, Prev::Group(prev) if prev < next);
				if is_next { key + 1 } else { next }
			});
			span.from = Start::Key(next);
		}
		let priority = viewer.priority;
		for key in viewer.wanted.clone() {
			if self.world.take(Op::Key { track: 0, key }) == Reply::Found(Lookup::Hit(key)) {
				self.viewers.get_mut(&id).unwrap().got.insert(key);
			}
		}
		let asked = &mut self.viewers.get_mut(&id).unwrap().asked;
		*asked += 1;
		if *asked > 8 {
			self.break_rule("AsksForever");
			return;
		}
		let op = Op::Request {
			waiter: id,
			span,
			priority,
		};
		let reply = self.world.take(op);
		assert_eq!(reply, Reply::At(None), "the spans are short");
		self.finish(id);
	}

	fn is_waiting(&mut self, waiter: u64) -> bool {
		self.world.take(Op::IsWaiting { waiter }) == Reply::Was(true)
	}

	/// Lets a viewer go that nothing more comes for. It takes that for all there is, so it has to be.
	fn finish(&mut self, id: u64) {
		if !self.is_viewing(id) || self.is_waiting(id) {
			return;
		}
		if !self.viewers[&id].wanted.is_subset(&self.viewers[&id].got) {
			self.break_rule("Missed");
		}
		self.leave(id);
	}

	pub fn leave(&mut self, waiter: u64) {
		self.viewers.remove(&waiter);
		self.world.take(Op::Leave { waiter });
	}

	pub fn update(&mut self, waiter: u64, priority: i8) {
		if let Some(viewer) = self.viewers.get_mut(&waiter) {
			viewer.priority = priority;
		}
		self.world.take(Op::Update { waiter, priority });
	}

	pub fn is_viewing(&self, viewer: u64) -> bool {
		self.viewers.contains_key(&viewer)
	}

	/// Sends what upstream has to know, takes what it said, and tells the viewers.
	pub fn pump(&mut self) {
		loop {
			match self.world.take(Op::Pump) {
				Reply::Told(action) => self.send(action),
				Reply::Got {
					key, readers, waiters, ..
				} => {
					if readers != u64::from(waiters.count_ones()) {
						self.break_rule("NamedTwice");
					}
					if let Some(key) = key {
						for (id, viewer) in &mut self.viewers {
							if waiters & (1 << id) != 0 && viewer.wanted.contains(&key) {
								viewer.got.insert(key);
							}
						}
					}
				}
				Reply::Idle => {
					if !self.settle() {
						break;
					}
				}
				other => panic!("{other:?}"),
			}
		}
		self.check();
	}

	fn settle(&mut self) -> bool {
		let mut asks = BTreeSet::new();
		let mut is_any = false;
		while let Reply::Settled(Some((id, outcome))) = self.world.take(Op::Settled) {
			is_any = true;
			let Some(viewer) = self.viewers.get_mut(&id) else {
				continue;
			};
			match outcome {
				Outcome::Start(start) => {
					viewer.start = Some(start);
					asks.insert(id);
				}
				Outcome::Again => {
					asks.insert(id);
				}
				Outcome::Answered => {}
				Outcome::Failed => self.leave(id),
			}
		}
		for id in asks {
			self.request(id);
		}
		for id in self.viewers.keys().copied().collect::<Vec<_>>() {
			self.finish(id);
		}
		is_any
	}

	fn send(&mut self, action: Action) {
		self.sent.push(action);
		match action {
			Action::Open {
				fetch,
				span,
				is_probe,
				priority,
			} => {
				let keys = self.answer(span).into();
				let open = Fetch {
					span,
					is_probe,
					priority,
					is_resolved: false,
					keys,
				};
				if self.fetches.insert(fetch, open).is_some() {
					self.break_rule("OpenedTwice");
				}
			}
			Action::Update { fetch, priority } => match self.fetches.get_mut(&fetch) {
				Some(open) if open.priority == priority => self.break_rule("NeedlessUpdate"),
				Some(open) => open.priority = priority,
				// It may cross with that end too.
				None => {}
			},
			Action::Cancel { fetch } => {
				// It may cross with the end that upstream sent already.
				self.fetches.remove(&fetch);
				if !self.canceled.insert(fetch) {
					self.break_rule("CanceledTwice");
				}
			}
			Action::Pause { .. } => {}
		}
	}

	/// Whatever is asked of it, upstream is asked for each group by one fetch at a time.
	fn check(&mut self) {
		let mut coming = BTreeSet::new();
		let mut is_twice = false;
		for fetch in self.fetches.values().filter(|it| !it.is_probe) {
			for &key in &fetch.keys {
				is_twice |= !coming.insert(key);
			}
		}
		if is_twice {
			self.break_rule("FetchedTwice");
		}
		if self.fetches.len() > 16 {
			self.break_rule("TooManyFetches");
		}
	}

	/// Upstream says the next thing of a fetch.
	pub fn reply(&mut self, id: u64) {
		let Some(fetch) = self.fetches.get_mut(&id) else {
			return;
		};
		let op = if !fetch.is_resolved {
			fetch.is_resolved = true;
			let limit = match fetch.span.end {
				End::Before(end) => end,
				End::Latest => u64::MAX,
				End::BeforeLatest => self.publisher.groups.last().copied().unwrap_or(0),
			};
			Op::Resolve {
				fetch: id,
				start: fetch.keys.front().copied(),
				end: self.publisher.groups.last().map(|last| limit.min(last + 1)),
				largest: self.publisher.groups.last().copied(),
			}
		} else if let Some(key) = fetch.next() {
			*self.brought.entry(key).or_default() += 1;
			Op::Bring {
				fetch: id,
				group: self.group(key),
			}
		} else {
			self.fetches.remove(&id);
			Op::Finish {
				fetch: id,
				is_failed: false,
			}
		};
		self.world.take(op);
		self.pump();
	}

	pub fn fail(&mut self, id: u64) {
		if self.fetches.remove(&id).is_some() {
			self.has_failed = true;
			self.world.take(Op::Finish {
				fetch: id,
				is_failed: true,
			});
			self.pump();
		}
	}

	/// Upstream says all that it has to say, a thing of each fetch in turn, and then nobody may still wait.
	pub fn drain(&mut self) {
		self.pump();
		for _ in 0..200 {
			for id in self.fetches.keys().copied().collect::<Vec<_>>() {
				self.reply(id);
			}
		}
		if !self.viewers.is_empty() || !self.fetches.is_empty() {
			self.break_rule("Stranded");
		}
	}

	/// Whether it gave everything back.
	pub fn close(mut self) -> Option<&'static str> {
		if !self.world.close() {
			self.break_rule("Leaked");
		}
		self.broken
	}
}

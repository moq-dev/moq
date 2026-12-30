//! Every order in which a few viewers can ask, leave, and change their priority while upstream answers or fails, on the
//! translated coalescer and cache themselves.
//!
//! After each history upstream answers all that is left, as the publisher would. Then nobody may still wait, each viewer must
//! have had every group that it wanted, and at no time may two fetches have asked for the same group.
#![cfg(not(miri))]

mod net;

use cache_cases::{End, Op, Order, Span, Start};
use klaw::{Disabled, History, ReplayCx};
use net::{Net, Publisher};

#[derive(Clone, Debug, PartialEq, Eq)]
enum Event {
	/// A viewer asks for one of the spans.
	Ask(u64, usize),
	Leave(u64),
	Prioritize(u64),
	/// Upstream is told of what was asked so far.
	Send,
	Reply(u64),
	Fail(u64),
	Resize(u64),
}

struct Model {
	capacity: u64,
	publisher: Publisher,
	is_warm: bool,
	spans: Vec<Span>,
	viewers: u64,
	can_fail: bool,
	can_resize: bool,
}

struct Seen {
	/// Which of the viewers wait, and the open fetches.
	viewing: Vec<bool>,
	fetches: Vec<u64>,
	is_shared: bool,
	is_split: bool,
	is_probed: bool,
}

fn publisher(pause: Option<u64>, is_unlinked: bool) -> Publisher {
	Publisher {
		groups: vec![1, 2, 4, 5, 7],
		pause,
		is_unlinked,
	}
}

impl History for Model {
	type Event = Event;
	type Observation = Seen;

	fn events(&self, _: &[Event], seen: &Seen, out: &mut Vec<Event>) {
		// They are alike, so the next one to come is always the first that is free.
		let free = seen.viewing.iter().position(|it| !it);
		if let Some(free) = free {
			out.extend((0..self.spans.len()).map(|span| Event::Ask(free as u64, span)));
		}
		for viewer in (0..self.viewers).filter(|&it| seen.viewing[it as usize]) {
			out.extend([Event::Leave(viewer), Event::Prioritize(viewer)]);
		}
		out.push(Event::Send);
		for &fetch in &seen.fetches {
			out.push(Event::Reply(fetch));
			if self.can_fail {
				out.push(Event::Fail(fetch));
			}
		}
		if self.can_resize {
			out.extend([Event::Resize(0), Event::Resize(700)]);
		}
	}

	fn replay(&self, history: &[Event], cx: &mut ReplayCx) -> Result<Seen, Disabled> {
		let mut net = Net::new(self.capacity, self.publisher.clone(), self.is_warm);
		for (at, event) in history.iter().enumerate() {
			match *event {
				Event::Ask(viewer, span) => net.ask(viewer, self.spans[span], 0),
				Event::Leave(viewer) => net.leave(viewer),
				Event::Prioritize(viewer) => net.update(viewer, 1),
				Event::Send => {
					let sent = net.sent.len();
					net.pump();
					if net.sent.len() == sent && at + 1 == history.len() {
						net.close();
						return Err(Disabled);
					}
				}
				Event::Reply(fetch) => net.reply(fetch),
				Event::Fail(fetch) => net.fail(fetch),
				Event::Resize(capacity) => {
					net.take(Op::Resize(capacity));
				}
			}
		}
		let seen = Seen {
			viewing: (0..self.viewers).map(|it| net.is_viewing(it)).collect(),
			fetches: net.fetches.keys().copied().collect(),
			is_shared: net.fetches.len() == 1 && (0..self.viewers).all(|it| net.is_viewing(it)),
			is_split: net.fetches.values().filter(|it| !it.is_probe).count() > 1,
			is_probed: net.fetches.values().any(|it| it.is_probe),
		};
		net.drain();
		if let Some(rule) = net.close() {
			cx.require(false, rule);
		}
		Ok(seen)
	}
}

fn span(from: Start, end: End) -> Span {
	Span {
		from,
		end,
		order: Order::Ascending,
	}
}

fn check(model: Model, depth: usize, goals: &[(&'static str, fn(&Seen) -> bool)]) {
	let mut search = klaw::history(model).up_to(depth);
	for &(name, goal) in goals {
		search = search.cover(name, move |_, seen| goal(seen));
	}
	match search.check() {
		Ok(report) => eprintln!("{} histories", report.stats.distinct),
		Err(error) => panic!("{error}"),
	}
}

const SHARED: (&str, fn(&Seen) -> bool) = ("shared", |seen| seen.is_shared);
const SPLIT: (&str, fn(&Seen) -> bool) = ("split", |seen| seen.is_split);
const PROBED: (&str, fn(&Seen) -> bool) = ("probed", |seen| seen.is_probed);

/// The viewers that join a live track that this relay has no subscription for yet.
#[test]
fn cold() {
	for capacity in [0, 1 << 20] {
		let model = Model {
			capacity,
			publisher: publisher(None, false),
			is_warm: false,
			spans: vec![
				span(Start::LiveBack(3), End::BeforeLatest),
				span(Start::LiveBack(5), End::BeforeLatest),
				span(Start::Time(3), End::Latest),
				span(Start::Key(1), End::Before(5)),
			],
			viewers: 2,
			can_fail: false,
			can_resize: false,
		};
		check(model, 6, &[SHARED, PROBED]);
	}
}

/// Whether the latest group belongs to it is up to upstream, and differs between the viewers.
#[test]
fn cold_ends() {
	for capacity in [0, 1 << 20] {
		let model = Model {
			capacity,
			publisher: publisher(None, false),
			is_warm: false,
			spans: vec![
				span(Start::LiveBack(3), End::BeforeLatest),
				span(Start::LiveBack(3), End::Latest),
				span(Start::Key(4), End::BeforeLatest),
				span(Start::Key(4), End::Latest),
			],
			viewers: 2,
			can_fail: false,
			can_resize: false,
		};
		check(model, 6, &[SHARED, PROBED]);
	}
}

/// Nothing says what lies between the groups, and some come backwards.
#[test]
fn unlinked() {
	let backwards = |from, end| Span {
		order: Order::Descending,
		..span(from, end)
	};
	for pause in [None, Some(2)] {
		let model = Model {
			capacity: 0,
			publisher: publisher(pause, true),
			is_warm: true,
			spans: vec![
				backwards(Start::Key(1), End::Before(6)),
				span(Start::Key(2), End::Latest),
				span(Start::Time(3), End::Before(4)),
				backwards(Start::Time(3), End::Latest),
			],
			viewers: 2,
			can_fail: false,
			can_resize: false,
		};
		check(model, 6, &[SHARED, SPLIT, PROBED]);
	}
}

#[test]
fn overlapping() {
	for capacity in [0, 1 << 20] {
		let model = Model {
			capacity,
			publisher: publisher(None, false),
			is_warm: true,
			spans: vec![
				span(Start::Key(2), End::Before(5)),
				span(Start::Key(0), End::Latest),
				span(Start::Time(3), End::Before(7)),
				span(Start::LiveBack(6), End::BeforeLatest),
			],
			viewers: 2,
			can_fail: false,
			can_resize: false,
		};
		check(model, 6, &[SHARED, SPLIT, PROBED]);
	}
}

#[test]
fn failing_and_shrinking() {
	let model = Model {
		capacity: 1 << 20,
		publisher: publisher(None, false),
		is_warm: true,
		spans: vec![span(Start::Key(1), End::Before(5)), span(Start::Time(3), End::Latest)],
		viewers: 3,
		can_fail: true,
		can_resize: true,
	};
	check(model, 6, &[SPLIT]);
}

/// Exhaustive schedule check over out-of-order streaming arrivals, mid-group late joiners, frame drains,
/// and mid-group upstream disconnects with `Position(key, k)` resumptions.
#[test]
fn streaming_ooo_and_failover() {
	use cache_cases::{Action, Lookup, Prev, PullReply, Reply, State, World};
	use std::collections::{BTreeMap, BTreeSet};

	#[derive(Clone, Copy, Debug, PartialEq, Eq)]
	enum StreamEvent {
		JoinLate,
		StepGroup(u64),
		Drain(u64),
		Disconnect,
	}

	struct StreamModel;

	struct StreamSeen {
		late_joined: bool,
		disconnected: bool,
		open_groups: Vec<u64>,
		completed: Vec<u64>,
	}

	const KEYS: [u64; 3] = [5, 7, 8];
	const FRAMES: u64 = 2;
	const WHOLE: State = State::Complete { end_ts: None };

	impl History for StreamModel {
		type Event = StreamEvent;
		type Observation = StreamSeen;

		fn events(&self, _history: &[StreamEvent], seen: &StreamSeen, out: &mut Vec<StreamEvent>) {
			if !seen.late_joined {
				out.push(StreamEvent::JoinLate);
			}
			for &key in &KEYS {
				if !seen.completed.contains(&key) {
					out.push(StreamEvent::StepGroup(key));
				}
			}
			if !seen.open_groups.is_empty() {
				out.push(StreamEvent::Drain(0));
				if seen.late_joined {
					out.push(StreamEvent::Drain(1));
				}
				if !seen.disconnected {
					out.push(StreamEvent::Disconnect);
				}
			}
		}

		fn replay(&self, history: &[StreamEvent], cx: &mut ReplayCx) -> Result<StreamSeen, Disabled> {
			let mut world = World::with_window(1, 1 << 20, 65_536, 32, 256);
			world.take(Op::Open { track: 0, max_age: None });
			world.take(Op::Request { waiter: 0, span: span(Start::Key(5), End::Before(9)), priority: 0 });
			let mut active_fetch = match world.take(Op::Pump) {
				Reply::Told(Action::Open { fetch, .. }) => fetch,
				other => panic!("{other:?}"),
			};
			world.take(Op::Resolve { fetch: active_fetch, start: Some(5), end: Some(9), largest: Some(8) });
			while !matches!(world.take(Op::Pump), Reply::Idle) {}

			// Upstream progress per key: None = unopened, Some(n) = opened and n frames sent, completed in `done`.
			let mut sent: BTreeMap<u64, u64> = BTreeMap::new();
			let mut done: BTreeSet<u64> = BTreeSet::new();
			let mut late_joined = false;
			let mut disconnected = false;
			let mut reader_frames: [BTreeMap<u64, u64>; 2] = [BTreeMap::new(), BTreeMap::new()];
			let mut reader_done: [BTreeSet<u64>; 2] = [BTreeSet::new(), BTreeSet::new()];

			let prev_of = |key: u64| match key {
				5 => Prev::Group(4),
				7 => Prev::Group(5),
				8 => Prev::Group(7),
				_ => Prev::Unknown,
			};

			let pump_all = |world: &mut World, dup: &mut bool| {
				loop {
					match world.take(Op::Pump) {
						Reply::Idle => break,
						Reply::Told(Action::Open { .. }) => {
							// Expected initial open and disconnect reopens are handled explicitly; any other open is a bug.
							*dup = true;
						}
						Reply::Got { .. } | Reply::Told(_) => {}
						other => panic!("{other:?}"),
					}
				}
			};

			let mut dup_open = false;

			let drain_one = |world: &mut World,
			                 waiter: usize,
			                 key: u64,
			                 reader_frames: &mut [BTreeMap<u64, u64>; 2],
			                 reader_done: &mut [BTreeSet<u64>; 2],
			                 cx: &mut ReplayCx| {
				match world.take(Op::ReadPull { waiter: waiter as u64, key }) {
					Reply::Pull(PullReply::Frame { index, len }) => {
						let next = reader_frames[waiter].entry(key).or_insert(0);
						cx.require(index == *next && len == 32, "contiguous frames without duplicates");
						*next += 1;
					}
					Reply::Pull(PullReply::End(state)) => {
						cx.require(state == WHOLE, "complete end");
						reader_done[waiter].insert(key);
					}
					Reply::Pull(PullReply::Pending) => {}
					_ => cx.require(false, "unexpected pull reply"),
				}
			};

			for &ev in history {
				match ev {
					StreamEvent::JoinLate => {
						late_joined = true;
						world.take(Op::Request { waiter: 1, span: span(Start::Key(5), End::Before(9)), priority: 0 });
						for &k in &KEYS {
							if world.take(Op::Key { track: 0, key: k }) == Reply::Found(Lookup::Hit(k)) {
								reader_frames[1].insert(k, FRAMES);
								reader_done[1].insert(k);
							}
						}
						// Must NOT open a duplicate fetch while fetch 0 covers uncovered keys.
						let before = active_fetch;
						loop {
							match world.take(Op::Pump) {
								Reply::Idle => break,
								Reply::Told(Action::Open { .. }) => dup_open = true,
								_ => {}
							}
						}
						cx.require(active_fetch == before && !dup_open, "no duplicate upstream fetch on late join");
					}
					StreamEvent::StepGroup(key) => {
						if done.contains(&key) {
							continue;
						}
						match sent.get(&key).copied() {
							None => {
								world.take(Op::GroupOpen { fetch: active_fetch, key, prev: prev_of(key), frame_start: 0 });
								world.take(Op::GroupFrame { fetch: active_fetch, key, index: 0, len: 32 });
								sent.insert(key, 1);
							}
							Some(n) if n < FRAMES => {
								world.take(Op::GroupFrame { fetch: active_fetch, key, index: n, len: 32 });
								sent.insert(key, n + 1);
							}
							Some(_) => {
								world.take(Op::GroupEnd { fetch: active_fetch, key, state: WHOLE });
								done.insert(key);
							}
						}
						pump_all(&mut world, &mut dup_open);
					}
					StreamEvent::Drain(waiter) => {
						for &key in &KEYS {
							if sent.contains_key(&key) && !reader_done[waiter as usize].contains(&key) {
								drain_one(&mut world, waiter as usize, key, &mut reader_frames, &mut reader_done, cx);
							}
						}
					}
					StreamEvent::Disconnect => {
						disconnected = true;
						world.take(Op::Disconnected { fetch: active_fetch });
						// Pump emits re-open with Start::Position if group 5 is in-flight.
						let mut reopened = false;
						loop {
							match world.take(Op::Pump) {
								Reply::Idle => break,
								Reply::Told(Action::Open { fetch, span, .. }) => {
									reopened = true;
									active_fetch = fetch;
									if let Some(&n) = sent.get(&5) {
										if !done.contains(&5) && n > 0 {
											cx.require(
												span.from == Start::Position { key: 5, frame: n },
												"resumes in-flight group 5 at exact next frame",
											);
										}
									}
									world.take(Op::Resolve { fetch, start: Some(5), end: Some(9), largest: Some(8) });
									// Re-open all still-unfinished groups on the new session at their resume frame.
									for (&k, &n) in &sent {
										if !done.contains(&k) {
											world.take(Op::GroupOpen {
												fetch,
												key: k,
												prev: prev_of(k),
												frame_start: n,
											});
										}
									}
								}
								Reply::Got { .. } | Reply::Told(_) => {}
								other => panic!("{other:?}"),
							}
						}
						if done.len() < KEYS.len() {
							cx.require(reopened, "disconnect re-opens lane");
						}
					}
				}
			}

			let seen = StreamSeen {
				late_joined,
				disconnected,
				open_groups: sent.keys().copied().filter(|k| !done.contains(k)).collect(),
				completed: done.iter().copied().collect(),
			};

			// Finish all remaining groups and verify both readers receive every frame intact with zero leaks.
			for &key in &KEYS {
				if done.contains(&key) {
					continue;
				}
				let start_n = match sent.get(&key).copied() {
					None => {
						world.take(Op::GroupOpen { fetch: active_fetch, key, prev: prev_of(key), frame_start: 0 });
						0
					}
					Some(n) => n,
				};
				for index in start_n..FRAMES {
					world.take(Op::GroupFrame { fetch: active_fetch, key, index, len: 32 });
				}
				world.take(Op::GroupEnd { fetch: active_fetch, key, state: WHOLE });
				done.insert(key);
			}
			world.take(Op::Finish { fetch: active_fetch, is_failed: false });
			pump_all(&mut world, &mut dup_open);

			let active_readers = if late_joined { 2 } else { 1 };
			for w in 0..active_readers {
				for &key in &KEYS {
					for _ in 0..8 {
						if reader_done[w].contains(&key) {
							break;
						}
						drain_one(&mut world, w, key, &mut reader_frames, &mut reader_done, cx);
					}
					cx.require(
						reader_frames[w].get(&key).copied() == Some(FRAMES) && reader_done[w].contains(&key),
						"every reader gets every frame intact",
					);
				}
			}
			cx.require(!dup_open, "zero duplicate upstream requests");
			cx.require(world.close(), "zero slab leaks");
			Ok(seen)
		}
	}

	let report = klaw::history(StreamModel)
		.up_to(5)
		.cover("late join while group 5 open and 8 done", |_, s| {
			s.late_joined && s.open_groups.contains(&5) && s.completed.contains(&8)
		})
		.cover("disconnect mid-group", |_, s| s.disconnected)
		.check()
		.unwrap_or_else(|e| panic!("{e}"));
	eprintln!("streaming_ooo_and_failover: {} histories", report.stats.distinct);
}

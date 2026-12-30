//! Every order in which readers can come and go, and routes can end and come back, while what was sent is on its way, on the
//! translated crates themselves.
//!
//! After each history the routes are there again, the publisher ends the track, and all that is on its way arrives. Then every
//! reader must have had each group that it wanted, once and whole, and has to know that the track is over. So no wake was lost,
//! and nobody waits for what never comes. At last each node must have given back all that it held.
#![cfg(not(miri))]

mod net;

use bridge_cases::{Join, To};
use klaw::{Disabled, History, ReplayCx};
use net::{Net, live, want};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Event {
	/// A reader of the last node comes.
	Join(usize),
	Leave(usize),
	/// A `Live` reader looks further back.
	Widen(usize),
	Frame,
	/// The open group ends, and the next one begins.
	Group,
	/// The next packet arrives.
	Step,
	/// All that is on its way does.
	Run,
	/// The packets to the last node over this session wait, or don't any more.
	Hold(usize),
	Goaway(usize),
	Cut(usize),
	Retract(usize),
	Announce(usize),
}

struct Model {
	/// Whether there are two ways to the publisher, or a chain.
	is_diamond: bool,
	capacity: u64,
	/// Whether a reader is there already.
	is_warm: bool,
	joins: Vec<Join>,
	/// What else can happen.
	more: Vec<Event>,
}

/// Before all that was on its way arrives.
struct Seen {
	readers: usize,
	/// How many the last node has with its two sessions.
	subscriptions: usize,
	fetches: usize,
	packets: usize,
	is_routed: bool,
}

const LAST: usize = 3;
/// The sessions of the last node in the diamond.
const BY_A: usize = 2;
const BY_B: usize = 3;
const COSTS: [u64; 4] = [1, 1, 2, 5];

/// The end of a session that has the track.
fn server(link: usize) -> usize {
	link - 1
}

impl Model {
	fn net(&self) -> Net {
		if !self.is_diamond {
			return Net::chain(&[self.capacity; LAST + 1]);
		}
		let mut net = Net::new(&[self.capacity; LAST + 1]);
		for (link, (from, to)) in [(0, 1), (0, 2), (1, 3), (2, 3)].into_iter().enumerate() {
			net.connect(from, to, COSTS[link]);
		}
		net
	}
}

impl History for Model {
	type Event = Event;
	type Observation = Seen;

	fn events(&self, history: &[Event], seen: &Seen, out: &mut Vec<Event>) {
		out.extend([Event::Frame, Event::Group]);
		if seen.packets > 0 {
			out.extend([Event::Step, Event::Run]);
		}
		if seen.readers < 3 {
			out.extend((0..self.joins.len()).map(Event::Join));
		}
		if seen.readers > 0 {
			out.push(Event::Leave(0));
		}
		// What ended doesn't end again, unless it came back.
		let last = |link: usize| {
			history.iter().rev().find(|it| match it {
				Event::Goaway(at) | Event::Cut(at) | Event::Retract(at) | Event::Announce(at) => *at == link,
				_ => false,
			})
		};
		out.extend(self.more.iter().filter(|it| match it {
			Event::Goaway(link) | Event::Cut(link) | Event::Retract(link) => {
				matches!(last(*link), None | Some(Event::Announce(_)))
			}
			Event::Announce(link) => matches!(last(*link), Some(Event::Retract(_))),
			Event::Widen(at) => *at < seen.readers,
			_ => true,
		}));
	}

	fn replay(&self, history: &[Event], cx: &mut ReplayCx) -> Result<Seen, Disabled> {
		let mut net = self.net();
		let mut readers = Vec::new();
		net.group(0, 1);
		net.group(2, 2);
		let mut key = 3;
		net.open(key);
		net.frames(key, 1);
		if self.is_warm {
			readers.push((net.view(LAST, want(Join::Latest)), key));
			net.run();
		}
		let mut held = [false; 4];
		let mut gone = [None; 4];
		for event in history {
			match *event {
				Event::Join(at) => readers.push((net.view(LAST, want(self.joins[at])), key)),
				Event::Leave(at) => {
					net.stop(readers.remove(at).0);
				}
				Event::Widen(at) => {
					let order = net.got(readers[at].0).want.order;
					net.update(readers[at].0, 1, order, None);
				}
				Event::Frame => net.frames(key, 1),
				Event::Group => {
					net.finish_group(key);
					key += 2;
					net.open(key);
					net.frames(key, 1);
				}
				Event::Step => {
					net.step();
				}
				Event::Run => net.run(),
				Event::Hold(link) => {
					held[link] = !held[link];
					net.hold_link(link, LAST, held[link]);
				}
				Event::Goaway(link) => net.goaway(link, server(link)),
				Event::Cut(link) => net.cut(link),
				Event::Retract(link) => net.retract(link, server(link), false),
				Event::Announce(link) => net.announce(link, server(link), COSTS[link]),
			}
			if let Event::Retract(link) | Event::Announce(link) = *event {
				gone[link] = Some(*event);
			}
		}
		let seen = Seen {
			readers: readers.len(),
			subscriptions: net.asks(LAST, false),
			fetches: net.asks(LAST, true),
			packets: net.in_flight(),
			is_routed: net.route(LAST) != To::Nobody,
		};

		for link in 0..4 {
			if held[link] {
				net.hold_link(link, LAST, false);
			}
			if gone[link] == Some(Event::Retract(link)) {
				net.announce(link, server(link), COSTS[link]);
			}
		}
		net.finish_group(key);
		net.end_track();
		net.run();
		let may_cut = history.iter().any(|it| matches!(it, Event::Cut(_)));
		for (viewer, at) in readers {
			if let Err(what) = net.is_whole(viewer, at, may_cut) {
				let it = net.got(viewer);
				eprintln!("{history:?}: {viewer} {:?} has {:?}, {:?}", it.want.start, it.groups, it.dropped);
				eprintln!("{what}");
				cx.require(false, "each viewer has all that it wanted, or hears that it hasn't");
			}
		}
		net.close();
		Ok(seen)
	}
}

fn check(model: Model, goals: &[(&'static str, fn(&Seen) -> bool)]) {
	// A debug build is much slower.
	let depth = if cfg!(debug_assertions) { 4 } else { 5 };
	let mut search = klaw::history(model).up_to(depth).parallel();
	for &(name, goal) in goals {
		search = search.cover(name, move |_, seen| goal(seen));
	}
	match search.check() {
		Ok(report) => eprintln!("{} histories", report.stats.distinct),
		Err(error) => panic!("{error}"),
	}
}

const MOVING: (&str, fn(&Seen) -> bool) = ("two sources at once", |seen| seen.subscriptions == 2);
const FETCHING: (&str, fn(&Seen) -> bool) = ("a fetch is open", |seen| seen.fetches > 0);
const CROWDED: (&str, fn(&Seen) -> bool) = ("three readers", |seen| seen.readers == 3);
const LOST: (&str, fn(&Seen) -> bool) = ("no route", |seen| !seen.is_routed);

/// The first readers of a track, none of which any relay on the way has yet.
#[test]
fn cold_joins() {
	for capacity in [0, 1 << 20] {
		let model = Model {
			is_diamond: false,
			capacity,
			is_warm: false,
			joins: vec![Join::Latest, live(2), Join::Oldest, Join::Time(1)],
			more: vec![Event::Widen(0)],
		};
		check(model, &[FETCHING, CROWDED]);
	}
}

/// The route ends in each way while both relays send, and the new one may be slow.
#[test]
fn a_route_ends() {
	for capacity in [0, 1 << 20] {
		let model = Model {
			is_diamond: true,
			capacity,
			is_warm: true,
			joins: vec![Join::Oldest],
			more: vec![Event::Goaway(BY_A), Event::Cut(BY_A), Event::Retract(BY_A), Event::Hold(BY_B)],
		};
		check(model, &[MOVING, FETCHING]);
	}
}

/// All routes end, and come back.
#[test]
fn routes_come_and_go() {
	let retract = [BY_A, BY_B].map(Event::Retract);
	let announce = [BY_A, BY_B].map(Event::Announce);
	let model = Model {
		is_diamond: true,
		capacity: 1 << 20,
		is_warm: true,
		joins: vec![live(2)],
		more: [retract, announce].concat(),
	};
	check(model, &[MOVING, LOST]);
}

/// Exhaustive `klaw` schedule over out-of-order streaming pulls, mid-group late joiners, and mid-group failover
/// through `TrackReader` + `Coalescer` + `GroupCache`.
#[test]
fn streaming_pull_ooo_and_failover() {
	use bridge_cases::{Action as Fetch, Got, Op, Prev, Reply, Start, State, Stop, World};
	use net::ending;
	use std::collections::{BTreeMap, BTreeSet};

	#[derive(Clone, Copy, Debug, PartialEq, Eq)]
	enum PullEv {
		JoinLate,
		StepGroup(u64),
		Poll(u64),
		Disconnect,
	}

	struct PullModel;

	struct PullSeen {
		late_joined: bool,
		disconnected: bool,
		open_groups: Vec<u64>,
		done_groups: Vec<u64>,
	}

	const KEYS: [u64; 3] = [5, 7, 8];
	const FRAMES: u64 = 2;
	const WHOLE: State = State::Complete { end_ts: None };

	impl History for PullModel {
		type Event = PullEv;
		type Observation = PullSeen;

		fn events(&self, _history: &[PullEv], seen: &PullSeen, out: &mut Vec<PullEv>) {
			if !seen.late_joined {
				out.push(PullEv::JoinLate);
			}
			for &k in &KEYS {
				if !seen.done_groups.contains(&k) {
					out.push(PullEv::StepGroup(k));
				}
			}
			if !seen.open_groups.is_empty() {
				out.push(PullEv::Poll(2));
				if seen.late_joined {
					out.push(PullEv::Poll(3));
				}
				if !seen.disconnected {
					out.push(PullEv::Disconnect);
				}
			}
		}

		fn replay(&self, history: &[PullEv], cx: &mut ReplayCx) -> Result<PullSeen, Disabled> {
			let mut world = World::with_window(1, 1 << 20, Some(5000), None, 65_536, 64, 256);
			let Reply::Peer(p1) = world.take(Op::Connect) else { unreachable!() };
			let Reply::Peer(p2) = world.take(Op::Connect) else { unreachable!() };
			world.take(Op::Announce { peer: p1, node: 10, cost: 1 });
			world.take(Op::Announce { peer: p2, node: 20, cost: 5 });
			world.take(Op::Read { reader: 1, want: want(Join::Latest) });
			let _ = world.take(Op::Action);
			world.take(Op::Opened { source: 0, live_key: Some(9), max_age: None, has_ended: false });
			while matches!(world.take(Op::Poll { reader: 1 }), Reply::Got(Got::Again)) {}

			world.take(Op::Read { reader: 2, want: ending(Join::Key(5), Stop::BeforeKey(9)) });
			while !matches!(world.take(Op::Poll { reader: 2 }), Reply::Got(Got::Pending)) {}
			let mut active_fetch = match world.take(Op::Fetch) {
				Reply::Fetch(Some((Fetch::Open { fetch, .. }, _))) => fetch,
				other => panic!("expected fetch open: {other:?}"),
			};
			world.take(Op::Resolve { fetch: active_fetch, start: Some(5), end: Some(9), largest: Some(9) });
			while !matches!(world.take(Op::Fetch), Reply::Fetch(None)) {}

			let prev_of = |key: u64| match key {
				5 => Prev::Group(4),
				7 => Prev::Group(5),
				8 => Prev::Group(7),
				_ => Prev::Unknown,
			};

			let mut sent: BTreeMap<u64, u64> = BTreeMap::new();
			let mut done: BTreeSet<u64> = BTreeSet::new();
			let mut late_joined = false;
			let mut disconnected = false;
			let mut dup_open = false;
			let mut got_frames: [BTreeMap<u64, u64>; 2] = [BTreeMap::new(), BTreeMap::new()];
			let mut got_done: [BTreeSet<u64>; 2] = [BTreeSet::new(), BTreeSet::new()];
			let mut finished = [false; 2];

			let drain_reader = |world: &mut World,
			                    reader: u64,
			                    got_frames: &mut [BTreeMap<u64, u64>; 2],
			                    got_done: &mut [BTreeSet<u64>; 2],
			                    finished: &mut [bool; 2],
			                    cx: &mut ReplayCx| {
				let idx = (reader - 2) as usize;
				for _ in 0..100 {
					match world.take(Op::Poll { reader }) {
						Reply::Got(Got::Pending) => break,
						Reply::Got(Got::Again) => {}
						Reply::Got(Got::Group { key, frames, state }) => {
							cx.require(frames == FRAMES && state == WHOLE, "cached group complete");
							cx.require(got_done[idx].insert(key), "group delivered once");
							cx.require(got_frames[idx].insert(key, frames).is_none(), "whole group not after streamed prefix");
						}
						Reply::Got(Got::PullOpen { key, frame }) => {
							cx.require(frame == 0, "pull starts at frame 0");
							cx.require(got_frames[idx].insert(key, 0).is_none(), "pull opened once");
						}
						Reply::Got(Got::Frame { key, index }) => {
							let next = got_frames[idx].entry(key).or_insert(0);
							cx.require(index == *next, "contiguous pull frames");
							*next += 1;
						}
						Reply::Got(Got::End { key, frames, state }) => {
							cx.require(frames == FRAMES && state == WHOLE, "pull ended complete");
							cx.require(got_done[idx].insert(key), "pull ended once");
						}
						Reply::Got(Got::Finished) => {
							finished[idx] = true;
							break;
						}
						_ => cx.require(false, "unexpected got"),
					}
				}
			};

			for &ev in history {
				match ev {
					PullEv::JoinLate => {
						late_joined = true;
						world.take(Op::Read { reader: 3, want: ending(Join::Key(5), Stop::BeforeKey(9)) });
						drain_reader(&mut world, 3, &mut got_frames, &mut got_done, &mut finished, cx);
						while let Reply::Fetch(Some((act, _))) = world.take(Op::Fetch) {
							if matches!(act, Fetch::Open { .. }) {
								dup_open = true;
							}
						}
						cx.require(!dup_open, "no duplicate upstream fetch on late join");
					}
					PullEv::StepGroup(key) => {
						if done.contains(&key) {
							continue;
						}
						match sent.get(&key).copied() {
							None => {
								world.take(Op::PullOpen { fetch: active_fetch, key, prev: prev_of(key), frame_start: 0 });
								world.take(Op::PullFrame { fetch: active_fetch, key, index: 0, len: 40 });
								sent.insert(key, 1);
							}
							Some(n) if n < FRAMES => {
								world.take(Op::PullFrame { fetch: active_fetch, key, index: n, len: 40 });
								sent.insert(key, n + 1);
							}
							Some(_) => {
								world.take(Op::PullEnd { fetch: active_fetch, key, state: WHOLE });
								done.insert(key);
							}
						}
						while let Reply::Fetch(Some((act, _))) = world.take(Op::Fetch) {
							if matches!(act, Fetch::Open { .. }) {
								dup_open = true;
							}
						}
					}
					PullEv::Poll(reader) => {
						drain_reader(&mut world, reader, &mut got_frames, &mut got_done, &mut finished, cx);
					}
					PullEv::Disconnect => {
						disconnected = true;
						world.take(Op::Leave { peer: p1 });
						world.take(Op::PullDisconnected { fetch: active_fetch });
						let mut reopened = false;
						while let Reply::Fetch(Some((act, _))) = world.take(Op::Fetch) {
							if let Fetch::Open { fetch, span, .. } = act {
								reopened = true;
								active_fetch = fetch;
								if let Some(&n) = sent.get(&5) {
									if !done.contains(&5) && n > 0 {
										cx.require(
											span.from == Start::Position { key: 5, frame: n },
											"resumes at exact Position(5, n)",
										);
									}
								}
								world.take(Op::Resolve { fetch, start: Some(5), end: Some(9), largest: Some(9) });
								for (&k, &n) in &sent {
									if !done.contains(&k) {
										world.take(Op::PullOpen {
											fetch,
											key: k,
											prev: prev_of(k),
											frame_start: n,
										});
									}
								}
							}
						}
						if done.len() < KEYS.len() {
							cx.require(reopened, "disconnect re-opens on alternate route");
						}
					}
				}
			}

			let seen = PullSeen {
				late_joined,
				disconnected,
				open_groups: sent.keys().copied().filter(|k| !done.contains(k)).collect(),
				done_groups: done.iter().copied().collect(),
			};

			// Finish all remaining groups and verify every reader completes cleanly with zero leaks.
			for &key in &KEYS {
				if done.contains(&key) {
					continue;
				}
				let start_n = match sent.get(&key).copied() {
					None => {
						world.take(Op::PullOpen { fetch: active_fetch, key, prev: prev_of(key), frame_start: 0 });
						0
					}
					Some(n) => n,
				};
				for index in start_n..FRAMES {
					world.take(Op::PullFrame { fetch: active_fetch, key, index, len: 40 });
				}
				world.take(Op::PullEnd { fetch: active_fetch, key, state: WHOLE });
				done.insert(key);
			}
			world.take(Op::FinishFetch { fetch: active_fetch, is_failed: false });
			while !matches!(world.take(Op::Fetch), Reply::Fetch(None)) {}

			let readers: &[u64] = if late_joined { &[2, 3] } else { &[2] };
			for &r in readers {
				drain_reader(&mut world, r, &mut got_frames, &mut got_done, &mut finished, cx);
				let idx = (r - 2) as usize;
				for &key in &KEYS {
					cx.require(
						got_frames[idx].get(&key).copied() == Some(FRAMES) && got_done[idx].contains(&key),
						"reader got every group and frame",
					);
				}
				cx.require(finished[idx], "reader finished");
			}
			cx.require(!dup_open, "zero duplicate upstream opens");
			cx.require(world.close(), "zero slab leaks");
			Ok(seen)
		}
	}

	let report = klaw::history(PullModel)
		.up_to(5)
		.cover("ooo complete ahead of 5 + late join", |_, s| {
			s.late_joined && s.open_groups.contains(&5) && s.done_groups.contains(&8)
		})
		.cover("mid-group disconnect", |_, s| s.disconnected)
		.check()
		.unwrap_or_else(|e| panic!("{e}"));
	eprintln!("streaming_pull_ooo_and_failover: {} histories", report.stats.distinct);
}

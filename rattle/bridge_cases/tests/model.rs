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

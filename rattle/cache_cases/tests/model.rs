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

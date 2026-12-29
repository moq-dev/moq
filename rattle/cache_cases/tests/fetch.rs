//! What `fetch_coalesce` asks of upstream.

mod net;

use cache_cases::{Action, Cut, End, Live, Made, Op, Order, Outcome, Prev, Reply, Span, Start, State, World};
use net::{Net, Publisher};

fn span(from: Start, end: End) -> Span {
	Span {
		from,
		end,
		order: Order::Ascending,
	}
}

fn keys(from: u64, to: u64) -> Span {
	span(Start::Key(from), End::Before(to))
}

/// A track whose groups each stand until the next one, and say which one that follows.
fn linked(capacity: u64, groups: &[u64], is_warm: bool) -> Net {
	let publisher = Publisher {
		groups: groups.to_vec(),
		pause: None,
		is_unlinked: false,
	};
	Net::new(capacity, publisher, is_warm)
}

/// The spans that upstream was asked for, without probes.
fn opened(net: &Net) -> Vec<Span> {
	let spans = net.sent.iter().filter_map(|action| match action {
		Action::Open {
			span, is_probe: false, ..
		} => Some(*span),
		_ => None,
	});
	spans.collect()
}

/// Whoever still waits gets all it wants, and each group came from upstream once.
fn finish(mut net: Net) {
	net.drain();
	assert!(net.brought.values().all(|&count| count == 1), "{:?}", net.brought);
	assert_eq!(net.close(), None);
}

fn group(key: u64, state: State) -> Made {
	Made {
		key,
		prev: Prev::Group(key - 1),
		state,
		first_frame: 0,
		frames: 1,
	}
}

fn hold(net: &mut Net, key: u64, state: State) {
	let op = Op::Insert {
		track: 0,
		group: group(key, state),
		is_live: false,
		superseded: None,
	};
	assert_eq!(net.take(op), Reply::Was(true));
}

const WHOLE: State = State::Complete { end_ts: None };

/// Miri takes thousands of times as long.
const HERD: u64 = if cfg!(miri) { 50 } else { 500 };

/// They all join at once, before a live subscription says where the live edge is, and nothing is cached.
#[test]
fn a_cold_herd_takes_one_fetch() {
	let mut world = World::new(1, 0);
	world.take(Op::Open {
		track: 0,
		max_age: None,
	});
	for waiter in 0..HERD {
		let op = Op::Request {
			waiter,
			span: span(Start::LiveBack(1000 + waiter * 10), End::BeforeLatest),
			priority: 0,
		};
		assert_eq!(world.take(op), Reply::At(None));
	}
	let all = Action::Open {
		fetch: 0,
		span: span(Start::LiveBack(1000 + (HERD - 1) * 10), End::BeforeLatest),
		is_probe: false,
		priority: 0,
	};
	assert_eq!(world.take(Op::Pump), Reply::Told(all));
	assert_eq!(world.take(Op::Pump), Reply::Idle);

	world.take(Op::Resolve {
		fetch: 0,
		start: Some(3),
		end: Some(5),
	});
	for key in [3, 4] {
		world.take(Op::Bring {
			fetch: 0,
			group: group(key, WHOLE),
		});
	}
	world.take(Op::Finish {
		fetch: 0,
		is_failed: false,
	});
	let mut got = Vec::new();
	loop {
		match world.take(Op::Pump) {
			Reply::Got { key, waiters, .. } => got.extend(key.map(|key| (key, waiters))),
			Reply::Idle => break,
			other => panic!("{other:?}"),
		}
	}
	let everyone = if HERD < 64 { (1 << HERD) - 1 } else { u64::MAX };
	assert_eq!(
		got,
		[(3, everyone), (4, everyone)],
		"each is for all, though none is held"
	);
	let mut settled = Vec::new();
	while let Reply::Settled(Some((waiter, outcome))) = world.take(Op::Settled) {
		assert_eq!(outcome, Outcome::Answered);
		settled.push(waiter);
	}
	settled.sort_unstable();
	assert_eq!(settled, (0..HERD).collect::<Vec<_>>());
	assert!(world.close());
}

#[test]
fn a_cold_viewer_that_wants_more_tops_up() {
	let mut net = linked(1 << 20, &[1, 2, 3, 4, 5, 6, 7], false);
	net.ask(0, span(Start::LiveBack(2), End::BeforeLatest), 0);
	net.pump();
	// It was sent already, so it can't grow.
	net.ask(1, span(Start::LiveBack(5), End::BeforeLatest), 0);
	net.ask(2, span(Start::LiveBack(1), End::BeforeLatest), 0);
	net.pump();
	assert_eq!(opened(&net).len(), 1);
	assert_eq!(net.sent.len(), 2, "the second asks where it starts");
	finish(net);
}

/// A relay with a live subscription turns `LiveBack` into the `Time` that others ask for.
#[test]
fn relative_and_absolute_viewers_share() {
	let hour = 3600 * 90_000;
	let mut world = World::new(1, 0);
	world.take(Op::Open {
		track: 0,
		max_age: None,
	});
	world.take(Op::SetLive(Some(Live {
		key: hour - 100,
		ts: hour,
		timescale: 90_000,
	})));
	for (waiter, from) in [Start::LiveBack(8000), Start::Time(hour - 720_000)]
		.into_iter()
		.enumerate()
	{
		world.take(Op::Request {
			waiter: waiter as u64,
			span: span(from, End::BeforeLatest),
			priority: 0,
		});
	}
	let one = Action::Open {
		fetch: 0,
		span: span(Start::Time(hour - 720_000), End::Before(hour - 100)),
		is_probe: false,
		priority: 0,
	};
	assert_eq!(world.take(Op::Pump), Reply::Told(one));
	assert_eq!(world.take(Op::Pump), Reply::Idle);
	assert!(world.close());
}

/// What a `LiveBack` becomes: its start, for a live edge at `ts`.
fn normalized(millis: u64, ts: u64, timescale: u64) -> Start {
	let mut world = World::new(1, 0);
	world.take(Op::Open {
		track: 0,
		max_age: None,
	});
	world.take(Op::SetLive(Some(Live { key: ts, ts, timescale })));
	world.take(Op::Request {
		waiter: 0,
		span: span(Start::LiveBack(millis), End::Before(u64::MAX)),
		priority: 0,
	});
	let start = match world.take(Op::Pump) {
		Reply::Told(Action::Open { span, .. }) => span.from,
		other => panic!("{other:?}"),
	};
	assert!(world.close());
	start
}

#[test]
fn milliseconds_become_ticks() {
	assert_eq!(normalized(8000, 1 << 40, 90_000), Start::Time((1 << 40) - 720_000));
	assert_eq!(normalized(1, 1000, 1001), Start::Time(998), "it rounds up");
	assert_eq!(normalized(5000, 10, 1000), Start::Time(0), "it stops at 0");
	assert_eq!(
		normalized(u64::MAX, u64::MAX, u64::MAX),
		Start::Time(0),
		"nothing overflows"
	);
	assert_eq!(normalized(5, 100, 0), Start::LiveBack(5), "there is no scale");
	assert_eq!(
		normalized(0, 100, 1000),
		Start::Key(100),
		"that is the latest group itself"
	);
}

#[test]
fn only_what_nobody_fetches_is_fetched() {
	let mut net = linked(1 << 20, &[1, 2, 3, 4, 5, 6, 7, 8, 9], true);
	net.ask(0, keys(4, 6), 0);
	net.pump();
	net.ask(1, keys(2, 9), 0);
	net.pump();
	assert_eq!(opened(&net), [keys(4, 6), keys(2, 4), keys(6, 9)]);
	finish(net);
}

#[test]
fn what_is_held_is_not_fetched() {
	let mut net = linked(1 << 20, &[1, 2, 3, 4, 5, 6, 7, 8, 9], true);
	for key in [3, 4, 7] {
		hold(&mut net, key, WHOLE);
	}
	net.ask(0, keys(3, 5), 0);
	net.pump();
	assert_eq!(opened(&net), [], "all of it is held");
	assert!(!net.is_viewing(0));
	net.ask(0, keys(2, 9), 0);
	net.pump();
	assert_eq!(opened(&net), [keys(2, 3), keys(5, 7), keys(8, 9)]);
	finish(net);
}

#[test]
fn a_truncated_copy_is_fetched_again() {
	let mut net = linked(1 << 20, &[1, 2, 3, 4, 5], true);
	hold(&mut net, 2, WHOLE);
	hold(&mut net, 3, State::Incomplete(Cut::Truncated));
	hold(&mut net, 4, State::Incomplete(Cut::Declared));
	net.ask(0, keys(2, 5), 0);
	net.pump();
	assert_eq!(opened(&net), [keys(3, 4)], "only upstream knows if there is more");
	net.drain();
	let op = Op::Insert {
		track: 0,
		group: group(3, State::Incomplete(Cut::Declared)),
		is_live: false,
		superseded: None,
	};
	assert_eq!(net.take(op), Reply::Was(false), "it is complete now");
	assert_eq!(net.close(), None);
}

/// Without room in the cache, whoever comes while a group still arrives gets it too.
#[test]
fn late_viewers_share_without_a_cache() {
	let mut net = linked(0, &[1, 2, 3, 4], true);
	net.ask(0, keys(1, 4), 0);
	net.pump();
	net.reply(0);
	net.reply(0);
	// 1 is over, and 2 is on its way.
	net.ask(1, keys(2, 4), 0);
	net.pump();
	assert_eq!(opened(&net), [keys(1, 4)]);
	net.ask(2, keys(1, 4), 0);
	net.pump();
	assert_eq!(opened(&net), [keys(1, 4), keys(1, 2)]);
	net.drain();
	assert_eq!(net.brought.values().copied().collect::<Vec<_>>(), [2, 1, 1]);
	assert_eq!(net.close(), None);
}

#[test]
fn a_fetch_has_the_highest_priority_of_its_viewers() {
	let mut net = linked(0, &[1, 2, 3, 4], true);
	let mut told = 0;
	let mut updates = |net: &mut Net| {
		net.pump();
		let new = net.sent[told..].to_vec();
		told = net.sent.len();
		new
	};
	let update = |priority| [Action::Update { fetch: 0, priority }];
	net.ask(0, keys(1, 4), -3);
	net.ask(1, keys(1, 4), 5);
	let open = Action::Open {
		fetch: 0,
		span: keys(1, 4),
		is_probe: false,
		priority: 5,
	};
	assert_eq!(updates(&mut net), [open]);
	net.update(0, 2);
	assert_eq!(updates(&mut net), [], "another still wants it more");
	net.ask(2, keys(2, 4), 9);
	assert_eq!(updates(&mut net), update(9));
	net.update(2, -9);
	assert_eq!(updates(&mut net), update(5));
	net.leave(1);
	assert_eq!(updates(&mut net), update(2));
	net.leave(0);
	assert_eq!(updates(&mut net), update(-9));
	net.leave(2);
	assert_eq!(updates(&mut net), [Action::Cancel { fetch: 0 }]);
	assert_eq!(net.close(), None);
}

#[test]
fn what_was_never_sent_is_not_canceled() {
	let mut net = linked(0, &[1, 2, 3], true);
	net.ask(0, keys(1, 3), 0);
	net.leave(0);
	net.pump();
	assert_eq!(net.sent, []);
	assert_eq!(net.close(), None);
}

#[test]
fn a_viewer_waits_for_room() {
	let groups: Vec<u64> = (1..40).collect();
	let mut net = linked(1 << 20, &groups, true);
	for viewer in 0..20 {
		net.ask(viewer, keys(viewer * 2 + 1, viewer * 2 + 2), 0);
	}
	net.pump();
	assert_eq!(net.fetches.len(), 16);
	finish(net);
}

#[test]
fn a_failure_reaches_every_viewer() {
	let mut net = linked(0, &[1, 2, 3], true);
	net.ask(0, keys(1, 3), 0);
	net.ask(1, keys(2, 3), 0);
	net.pump();
	net.fail(0);
	assert!(!net.is_viewing(0) && !net.is_viewing(1));
	assert_eq!(net.close(), None);
}

/// A peer chooses the span, so a request looks at so many pieces of it and no more.
#[test]
fn a_long_span_takes_several_requests() {
	let groups: Vec<u64> = (1..=1000).collect();
	let mut net = linked(1 << 20, &groups, true);
	for &key in &groups {
		hold(&mut net, key, WHOLE);
	}
	let request = |from| Op::Request {
		waiter: 0,
		span: keys(from, 1001),
		priority: 0,
	};
	assert_eq!(net.take(request(1)), Reply::At(Some(257)));
	assert_eq!(net.take(request(900)), Reply::At(None));
	assert_eq!(net.close(), None);
}

/// The fetch has yet to bring the group at 100, but the one that holds 80 is gone from it.
#[test]
fn a_time_in_a_group_that_passed_is_fetched() {
	let mut net = linked(0, &[50, 100, 150], true);
	net.ask(0, span(Start::Time(80), End::Latest), 0);
	net.pump();
	net.reply(0);
	net.reply(0);
	net.ask(1, span(Start::Time(80), End::Latest), 0);
	net.drain();
	assert_eq!(net.brought[&50], 2);
	assert_eq!(net.brought[&150], 1);
	assert_eq!(net.close(), None);
}

/// The first one doesn't want the latest group. Only upstream knows which one that is.
#[test]
fn a_viewer_of_the_latest_group_gets_it() {
	for is_sent in [false, true] {
		for from in [Start::LiveBack(5), Start::Key(0)] {
			let mut net = linked(0, &[7], false);
			net.ask(0, span(from, End::BeforeLatest), 0);
			if is_sent {
				net.pump();
			}
			net.ask(1, span(from, End::Latest), 0);
			net.drain();
			assert_eq!(net.brought[&7], 1);
			assert_eq!(net.close(), None);
		}
	}
}

/// Nothing is between 45 and 70, which ends the first viewer's span but not the other's.
#[test]
fn viewers_with_other_ends_share_a_probe() {
	let publisher = Publisher {
		groups: vec![10, 44, 70],
		pause: Some(44),
		is_unlinked: false,
	};
	let mut net = Net::new(0, publisher, true);
	net.ask(0, keys(10, 71), 0);
	net.pump();
	net.ask(1, span(Start::Time(50), End::Before(60)), 0);
	net.ask(2, span(Start::Time(50), End::Before(71)), 0);
	net.pump();
	assert_eq!(net.fetches.values().filter(|it| it.is_probe).count(), 1);
	finish(net);
}

#[test]
fn a_backward_fetch_gives_up_what_it_brought() {
	let backward = Span {
		order: Order::Descending,
		..keys(1, 9)
	};
	let publisher = Publisher {
		groups: vec![2, 4, 6],
		pause: None,
		is_unlinked: true,
	};
	let mut net = Net::new(0, publisher, true);
	net.ask(0, backward, 0);
	net.pump();
	net.reply(0);
	net.reply(0);
	net.ask(1, keys(5, 9), 0);
	net.pump();
	assert_eq!(opened(&net).len(), 2, "6 is gone from the first");
	net.drain();
	assert_eq!(net.brought.values().copied().collect::<Vec<_>>(), [1, 1, 2]);
	assert_eq!(net.close(), None);
}

/// Each waits a round trip for where it starts, and not for the others.
#[test]
fn viewers_seek_side_by_side() {
	let groups: Vec<u64> = (0..40).map(|it| it * 10).collect();
	let mut net = linked(0, &groups, true);
	net.ask(0, keys(0, 391), 0);
	net.pump();
	net.reply(0);
	for viewer in 1..11 {
		net.ask(viewer, span(Start::Time(viewer * 30 + 5), End::Latest), 0);
	}
	net.pump();
	assert_eq!(net.fetches.values().filter(|it| it.is_probe).count(), 10);
	finish(net);
}

fn live_world() -> World {
	let mut world = World::new(1, 1 << 20);
	world.take(Op::Open {
		track: 0,
		max_age: None,
	});
	for (key, prev) in [(980, Prev::Unknown), (990, Prev::Group(980)), (1000, Prev::Group(990))] {
		world.take(Op::Arrive { track: 0, key, prev });
		if key < 1000 {
			let group = Made {
				prev,
				..group(key, State::Complete { end_ts: None })
			};
			world.take(Op::Insert {
				track: 0,
				group,
				is_live: true,
				superseded: None,
			});
		}
	}
	world
}

/// The live group says that nothing is between it and the last one held.
#[test]
fn a_warm_join_asks_for_nothing() {
	let mut world = live_world();
	world.take(Op::SetLive(Some(Live {
		key: 1000,
		ts: 1000,
		timescale: 1000,
	})));
	for from in [Start::LiveBack(15), Start::Time(985), Start::Key(981)] {
		let op = Op::Request {
			waiter: 0,
			span: span(from, End::BeforeLatest),
			priority: 0,
		};
		assert_eq!(world.take(op), Reply::At(None));
		assert_eq!(world.take(Op::Pump), Reply::Idle, "{from:?}");
	}
	assert!(world.close());
}

/// An hour after the last viewer left, what was live here then isn't the live edge.
#[test]
fn an_old_live_edge_is_none() {
	let mut world = live_world();
	world.take(Op::Advance(3_600_000));
	let asked = span(Start::LiveBack(8000), End::BeforeLatest);
	world.take(Op::Request {
		waiter: 0,
		span: asked,
		priority: 0,
	});
	let open = Action::Open {
		fetch: 0,
		span: asked,
		is_probe: false,
		priority: 0,
	};
	assert_eq!(world.take(Op::Pump), Reply::Told(open));
	assert!(world.close());
}

/// A viewer whose span has many holes waits for a fetch once, and once for room.
#[test]
fn a_span_with_many_holes_parks_once() {
	let groups: Vec<u64> = (1..=40).collect();
	let mut net = linked(1 << 20, &groups, true);
	for key in (1..=40).step_by(2) {
		hold(&mut net, key, WHOLE);
	}
	net.ask(0, keys(1, 41), 0);
	net.pump();
	assert_eq!(net.fetches.len(), 16);
	net.reply(0);
	assert!(net.is_viewing(0));
	finish(net);
}

#[test]
fn a_viewer_waits_for_a_fetch_once() {
	let mut net = linked(1 << 20, &[1, 2, 3, 4, 5, 6, 7], true);
	net.ask(0, keys(1, 8), 0);
	net.pump();
	hold(&mut net, 4, WHOLE);
	net.ask(1, keys(1, 8), 0);
	net.pump();
	assert_eq!(opened(&net), [keys(1, 8)]);
	finish(net);
}

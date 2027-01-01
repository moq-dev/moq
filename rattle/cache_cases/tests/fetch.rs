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
		largest: Some(4),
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

/// Out-of-order completion: groups 8 and 7 arrive and finish while group 5 is still open.
/// The lane shrinks only across contiguous covered edges (still covering 5 and 6), so a late joiner
/// shares group 5 and 6 with zero duplicate upstream requests and immediately reads frame 0 of group 5.
#[test]
fn out_of_order_completion_keeps_uncovered_lower_keys() {
	use cache_cases::{Lookup, PullReply};

	let mut world = World::new(1, 1 << 20);
	world.take(Op::Open { track: 0, max_age: None });
	world.take(Op::SetLive(Some(Live { key: 9, ts: 9, timescale: 1000 })));

	assert_eq!(world.take(Op::Request { waiter: 0, span: keys(5, 9), priority: 0 }), Reply::At(None));
	let open = Action::Open { fetch: 0, span: keys(5, 9), is_probe: false, priority: 0 };
	assert_eq!(world.take(Op::Pump), Reply::Told(open));
	assert_eq!(world.take(Op::Pump), Reply::Idle);

	// Resolve [5, 9), open group 5 with frame 0, and complete groups 8 and 7 out of order.
	world.take(Op::Resolve { fetch: 0, start: Some(5), end: Some(9), largest: Some(8) });
	world.take(Op::GroupOpen { fetch: 0, key: 5, prev: Prev::Group(4), frame_start: 0 });
	world.take(Op::GroupFrame { fetch: 0, key: 5, index: 0, len: 64 });
	world.take(Op::GroupOpen { fetch: 0, key: 8, prev: Prev::Group(7), frame_start: 0 });
	world.take(Op::GroupFrame { fetch: 0, key: 8, index: 0, len: 64 });
	world.take(Op::GroupEnd { fetch: 0, key: 8, state: WHOLE });
	world.take(Op::GroupOpen { fetch: 0, key: 7, prev: Prev::Group(6), frame_start: 0 });
	world.take(Op::GroupFrame { fetch: 0, key: 7, index: 0, len: 64 });
	world.take(Op::GroupEnd { fetch: 0, key: 7, state: WHOLE });
	while !matches!(world.take(Op::Pump), Reply::Idle) {}

	// Waiter 0 streams frame 0 of group 5 immediately while groups 7 and 8 are already complete & cached.
	assert_eq!(world.take(Op::ReadPull { waiter: 0, key: 5 }), Reply::Pull(PullReply::Frame { index: 0, len: 64 }));
	assert_eq!(world.take(Op::ReadPull { waiter: 0, key: 5 }), Reply::Pull(PullReply::Pending));
	assert_eq!(world.take(Op::ReadPull { waiter: 0, key: 8 }), Reply::Pull(PullReply::Frame { index: 0, len: 64 }));
	assert_eq!(world.take(Op::ReadPull { waiter: 0, key: 8 }), Reply::Pull(PullReply::End(WHOLE)));
	assert_eq!(world.take(Op::ReadPull { waiter: 0, key: 7 }), Reply::Pull(PullReply::Frame { index: 0, len: 64 }));
	assert_eq!(world.take(Op::ReadPull { waiter: 0, key: 7 }), Reply::Pull(PullReply::End(WHOLE)));
	assert_eq!(world.take(Op::Key { track: 0, key: 8 }), Reply::Found(Lookup::Hit(8)));
	assert_eq!(world.take(Op::Key { track: 0, key: 7 }), Reply::Found(Lookup::Hit(7)));

	// Late joiner asks for [5, 9): 7 and 8 are cached, 5 and 6 are still covered by fetch 0 -> ZERO new upstream fetches!
	assert_eq!(world.take(Op::Request { waiter: 1, span: keys(5, 9), priority: 0 }), Reply::At(None));
	assert_eq!(world.take(Op::Pump), Reply::Idle);
	assert_eq!(world.take(Op::Attached { waiter: 1 }), Reply::At(Some(5)));
	assert_eq!(world.take(Op::ReadPull { waiter: 1, key: 5 }), Reply::Pull(PullReply::Frame { index: 0, len: 64 }));
	assert_eq!(world.take(Op::ReadPull { waiter: 1, key: 5 }), Reply::Pull(PullReply::Pending));

	// Now group 6 arrives and group 5 finishes; both waiters drain cleanly and all groups seal intact.
	world.take(Op::GroupOpen { fetch: 0, key: 6, prev: Prev::Group(5), frame_start: 0 });
	world.take(Op::GroupFrame { fetch: 0, key: 6, index: 0, len: 64 });
	world.take(Op::GroupEnd { fetch: 0, key: 6, state: WHOLE });
	world.take(Op::GroupFrame { fetch: 0, key: 5, index: 1, len: 64 });
	world.take(Op::GroupEnd { fetch: 0, key: 5, state: WHOLE });
	world.take(Op::Finish { fetch: 0, is_failed: false });
	while !matches!(world.take(Op::Pump), Reply::Idle) {}

	for waiter in [0, 1] {
		assert_eq!(world.take(Op::ReadPull { waiter, key: 5 }), Reply::Pull(PullReply::Frame { index: 1, len: 64 }));
		assert_eq!(world.take(Op::ReadPull { waiter, key: 5 }), Reply::Pull(PullReply::End(WHOLE)));
		assert_eq!(world.take(Op::ReadPull { waiter, key: 6 }), Reply::Pull(PullReply::Frame { index: 0, len: 64 }));
		assert_eq!(world.take(Op::ReadPull { waiter, key: 6 }), Reply::Pull(PullReply::End(WHOLE)));
	}
	for key in 5..9 {
		assert_eq!(world.take(Op::Key { track: 0, key }), Reply::Found(Lookup::Hit(key)));
	}
	assert!(world.close());
}

/// A second reader joining mid-group shares the in-flight pulled group (reading buffered 0..k then streaming k..N)
/// with zero duplicate upstream requests, and intact groups seal into `GroupCache` on finish.
#[test]
fn late_joiner_shares_mid_group_and_seals_intact() {
	use cache_cases::{Lookup, PullReply};

	let mut world = World::new(1, 1 << 20);
	world.take(Op::Open { track: 0, max_age: None });
	world.take(Op::Request { waiter: 0, span: keys(5, 6), priority: 0 });
	assert!(matches!(world.take(Op::Pump), Reply::Told(Action::Open { fetch: 0, .. })));

	world.take(Op::Resolve { fetch: 0, start: Some(5), end: Some(6), largest: Some(5) });
	world.take(Op::GroupOpen { fetch: 0, key: 5, prev: Prev::Group(4), frame_start: 0 });
	for index in 0..3 {
		world.take(Op::GroupFrame { fetch: 0, key: 5, index, len: 48 });
	}
	while !matches!(world.take(Op::Pump), Reply::Idle) {}

	// Waiter 0 drains frames 0..3 while group 5 is still open.
	for index in 0..3 {
		assert_eq!(world.take(Op::ReadPull { waiter: 0, key: 5 }), Reply::Pull(PullReply::Frame { index, len: 48 }));
	}
	assert_eq!(world.take(Op::ReadPull { waiter: 0, key: 5 }), Reply::Pull(PullReply::Pending));

	// Waiter 1 joins mid-group: zero duplicate requests, reads 0..3 from buffer immediately!
	world.take(Op::Request { waiter: 1, span: keys(5, 6), priority: 0 });
	assert_eq!(world.take(Op::Pump), Reply::Idle);
	for index in 0..3 {
		assert_eq!(world.take(Op::ReadPull { waiter: 1, key: 5 }), Reply::Pull(PullReply::Frame { index, len: 48 }));
	}
	assert_eq!(world.take(Op::ReadPull { waiter: 1, key: 5 }), Reply::Pull(PullReply::Pending));

	// Remaining frames arrive live and finish -> both readers complete and group 5 seals intact into cache.
	for index in 3..5 {
		world.take(Op::GroupFrame { fetch: 0, key: 5, index, len: 48 });
	}
	world.take(Op::GroupEnd { fetch: 0, key: 5, state: WHOLE });
	world.take(Op::Finish { fetch: 0, is_failed: false });
	while !matches!(world.take(Op::Pump), Reply::Idle) {}

	for waiter in [0, 1] {
		for index in 3..5 {
			assert_eq!(world.take(Op::ReadPull { waiter, key: 5 }), Reply::Pull(PullReply::Frame { index, len: 48 }));
		}
		assert_eq!(world.take(Op::ReadPull { waiter, key: 5 }), Reply::Pull(PullReply::End(WHOLE)));
	}
	assert_eq!(world.take(Op::Key { track: 0, key: 5 }), Reply::Found(Lookup::Hit(5)));
	assert!(world.close());
}

/// Slow single reader replaying a pulled group larger than the in-flight window (including > 32 MiB default window
/// outside Miri) completes end-to-end with zero `Evicted` via upstream backpressure, without polluting `GroupCache`.
#[test]
fn slow_single_reader_exceeds_window_via_backpressure_without_eviction() {
	use cache_cases::{Lookup, Pause, PullReply};

	let cases: &[(u64, u32, u32, u64, u32)] = if cfg!(miri) {
		&[(1024, 256, 1024, 16, 256)]
	} else {
		&[
			(1024, 256, 1024, 16, 256),
			// Exceeds the default 32 MiB window (10 x 4 MiB = 40 MiB).
			(32 * 1024 * 1024, 1024, 65_536, 10, 4 * 1024 * 1024),
		]
	};

	for &(window, slab_blocks, slab_block_bytes, total_frames, frame_len) in cases {
		let mut world = World::with_window(1, 1 << 20, window, slab_blocks, slab_block_bytes);
		world.take(Op::Open { track: 0, max_age: None });
		world.take(Op::Request { waiter: 0, span: keys(5, 6), priority: 0 });
		assert!(matches!(world.take(Op::Pump), Reply::Told(Action::Open { fetch: 0, .. })));

		world.take(Op::Resolve { fetch: 0, start: Some(5), end: Some(6), largest: Some(5) });
		world.take(Op::GroupOpen { fetch: 0, key: 5, prev: Prev::Group(4), frame_start: 0 });
		while !matches!(world.take(Op::Pump), Reply::Idle) {}

		let mut sent: u64 = 0;
		let mut read: u64 = 0;
		let mut saw_pause = false;
		let mut saw_resume = false;
		while sent < total_frames {
			if world.take(Op::IsPaused { fetch: 0 }) == Reply::Pause(Pause::None) {
				assert_eq!(world.take(Op::GroupFrame { fetch: 0, key: 5, index: sent, len: frame_len }), Reply::Done);
				sent += 1;
				loop {
					match world.take(Op::Pump) {
						Reply::Told(Action::Pause { fetch: 0, pause: Pause::All }) => saw_pause = true,
						Reply::Told(Action::Pause { fetch: 0, pause: Pause::None }) => saw_resume = true,
						Reply::Idle => break,
						Reply::Got { .. } => {}
						other => panic!("unexpected pump: {other:?}"),
					}
				}
			} else {
				// Drain buffered frames until backpressure releases!
				let mut drained = false;
				while let Reply::Pull(PullReply::Frame { index, len }) = world.take(Op::ReadPull { waiter: 0, key: 5 }) {
					assert_eq!(index, read);
					assert_eq!(len, frame_len as u64);
					read += 1;
					drained = true;
				}
				assert!(drained, "paused without readable frames");
				loop {
					match world.take(Op::Pump) {
						Reply::Told(Action::Pause { fetch: 0, pause: Pause::None }) => saw_resume = true,
						Reply::Idle => break,
						other => panic!("unexpected pump on resume: {other:?}"),
					}
				}
			}
		}

		world.take(Op::GroupEnd { fetch: 0, key: 5, state: WHOLE });
		world.take(Op::Finish { fetch: 0, is_failed: false });
		while !matches!(world.take(Op::Pump), Reply::Idle) {}

		loop {
			match world.take(Op::ReadPull { waiter: 0, key: 5 }) {
				Reply::Pull(PullReply::Frame { index, len }) => {
					assert_eq!(index, read);
					assert_eq!(len, frame_len as u64);
					read += 1;
				}
				Reply::Pull(PullReply::End(state)) => {
					assert_eq!(state, WHOLE);
					break;
				}
				other => panic!("unexpected pull reply: {other:?}"),
			}
		}
		assert_eq!(read, total_frames);
		assert!(saw_pause, "expected upstream backpressure pause for window {window}");
		assert!(saw_resume, "expected upstream backpressure resume for window {window}");
		// Front frames were freed after draining (`first_frame > 0`), so the group stays out of `GroupCache`.
		assert_eq!(world.take(Op::Key { track: 0, key: 5 }), Reply::Found(Lookup::Miss));
		assert!(world.close());
	}
}

/// On a shared lane, a stalled reader that lags a full window behind a caught-up healthy reader gets shed
/// (`Evicted`) so the healthy reader completes every frame without starving.
#[test]
fn stalled_reader_sheds_on_shared_lane_without_starving_healthy_reader() {
	use cache_cases::{Lookup, Pause, PullReply};

	let mut world = World::with_window(1, 1 << 20, 1024, 512, 1024);
	world.take(Op::Open { track: 0, max_age: None });
	world.take(Op::Request { waiter: 0, span: keys(5, 6), priority: 0 });
	world.take(Op::Request { waiter: 1, span: keys(5, 6), priority: 0 });
	assert!(matches!(world.take(Op::Pump), Reply::Told(Action::Open { fetch: 0, .. })));

	world.take(Op::Resolve { fetch: 0, start: Some(5), end: Some(6), largest: Some(5) });
	world.take(Op::GroupOpen { fetch: 0, key: 5, prev: Prev::Group(4), frame_start: 0 });
	while !matches!(world.take(Op::Pump), Reply::Idle) {}

	let total_frames: u64 = 12;
	let mut healthy_read: u64 = 0;
	for index in 0..total_frames {
		assert_eq!(world.take(Op::GroupFrame { fetch: 0, key: 5, index, len: 256 }), Reply::Done);
		while !matches!(world.take(Op::Pump), Reply::Idle) {}
		// Healthy reader drains immediately while stalled reader 1 never reads.
		assert_eq!(
			world.take(Op::ReadPull { waiter: 0, key: 5 }),
			Reply::Pull(PullReply::Frame { index: healthy_read, len: 256 })
		);
		healthy_read += 1;
		while !matches!(world.take(Op::Pump), Reply::Idle) {}
		assert_eq!(
			world.take(Op::IsPaused { fetch: 0 }),
			Reply::Pause(Pause::None),
			"healthy reader must not starve behind stalled peer at frame {index}"
		);
	}

	world.take(Op::GroupEnd { fetch: 0, key: 5, state: WHOLE });
	world.take(Op::Finish { fetch: 0, is_failed: false });
	while !matches!(world.take(Op::Pump), Reply::Idle) {}

	assert_eq!(world.take(Op::ReadPull { waiter: 0, key: 5 }), Reply::Pull(PullReply::End(WHOLE)));
	assert_eq!(healthy_read, total_frames);
	// Stalled reader 1 was front-shed and observes Evicted.
	assert!(matches!(world.take(Op::ReadPull { waiter: 1, key: 5 }), Reply::Pull(PullReply::Evicted { first: Some(f) }) if f > 0));
	// Front-shed group is never inserted into `GroupCache`.
	assert_eq!(world.take(Op::Key { track: 0, key: 5 }), Reply::Found(Lookup::Miss));
	assert!(world.close());
}

/// Mid-group upstream session loss after frame `k` resumes at `Start::Position { key, frame: k }`,
/// deduplicates any overlap, finishes without truncation or duplicates, and seals intact iff `first_frame == 0`.
#[test]
fn mid_group_disconnect_resumes_at_position_without_dups_or_truncation() {
	use cache_cases::{Lookup, PullReply};

	for front_shed in [false, true] {
		let window = if front_shed { 512 } else { 1 << 20 };
		let mut world = World::with_window(1, 1 << 20, window, 512, 1024);
		world.take(Op::Open { track: 0, max_age: None });
		world.take(Op::Request { waiter: 0, span: keys(5, 7), priority: 0 });
		assert_eq!(
			world.take(Op::Pump),
			Reply::Told(Action::Open { fetch: 0, span: keys(5, 7), is_probe: false, priority: 0 })
		);

		world.take(Op::Resolve { fetch: 0, start: Some(5), end: Some(7), largest: Some(6) });
		world.take(Op::GroupOpen { fetch: 0, key: 5, prev: Prev::Group(4), frame_start: 0 });
		while !matches!(world.take(Op::Pump), Reply::Idle) {}

		// Push frames 0..3 and drain them (when window=512, draining after frame 2 frees front frames so first_frame > 0).
		let frame_len = 256;
		for index in 0..3 {
			world.take(Op::GroupFrame { fetch: 0, key: 5, index, len: frame_len });
			while !matches!(world.take(Op::Pump), Reply::Idle) {}
			assert_eq!(
				world.take(Op::ReadPull { waiter: 0, key: 5 }),
				Reply::Pull(PullReply::Frame { index, len: frame_len as u64 })
			);
			while !matches!(world.take(Op::Pump), Reply::Idle) {}
		}

		// Upstream session drops mid-group!
		world.take(Op::Disconnected { fetch: 0 });
		let expected_resume = Span {
			from: Start::Position { key: 5, frame: 3 },
			end: End::Before(7),
			order: Order::Ascending,
		};
		assert_eq!(
			world.take(Op::Pump),
			Reply::Told(Action::Open { fetch: 0, span: expected_resume, is_probe: false, priority: 0 })
		);

		// Next route reconnects; test overlapping replay starting at frame 2 to prove deduplication.
		world.take(Op::Resolve { fetch: 0, start: Some(5), end: Some(7), largest: Some(6) });
		world.take(Op::GroupOpen { fetch: 0, key: 5, prev: Prev::Group(4), frame_start: 2 });
		for index in 2..5 {
			world.take(Op::GroupFrame { fetch: 0, key: 5, index, len: frame_len });
		}
		world.take(Op::GroupEnd { fetch: 0, key: 5, state: WHOLE });
		world.take(Op::GroupOpen { fetch: 0, key: 6, prev: Prev::Group(5), frame_start: 0 });
		world.take(Op::GroupFrame { fetch: 0, key: 6, index: 0, len: frame_len });
		world.take(Op::GroupEnd { fetch: 0, key: 6, state: WHOLE });
		world.take(Op::Finish { fetch: 0, is_failed: false });
		while !matches!(world.take(Op::Pump), Reply::Idle) {}

		// Waiter 0 gets exact contiguous frames 3 and 4 with zero duplicates and Complete state!
		for index in 3..5 {
			assert_eq!(
				world.take(Op::ReadPull { waiter: 0, key: 5 }),
				Reply::Pull(PullReply::Frame { index, len: frame_len as u64 })
			);
		}
		assert_eq!(world.take(Op::ReadPull { waiter: 0, key: 5 }), Reply::Pull(PullReply::End(WHOLE)));
		assert_eq!(
			world.take(Op::ReadPull { waiter: 0, key: 6 }),
			Reply::Pull(PullReply::Frame { index: 0, len: frame_len as u64 })
		);
		assert_eq!(world.take(Op::ReadPull { waiter: 0, key: 6 }), Reply::Pull(PullReply::End(WHOLE)));

		let expected_cache = if front_shed { Lookup::Miss } else { Lookup::Hit(5) };
		assert_eq!(world.take(Op::Key { track: 0, key: 5 }), Reply::Found(expected_cache));
		assert_eq!(world.take(Op::Key { track: 0, key: 6 }), Reply::Found(Lookup::Hit(6)));
		assert!(world.close());
	}
}

/// `Permanent` drops mark empty gaps and cache as skipped, while `Retryable` drops never poison cache as empty.
#[test]
fn permanent_vs_retryable_drop_cache_semantics() {
	use cache_cases::Lookup;

	let mut world = World::new(1, 1 << 20);
	world.take(Op::Open { track: 0, max_age: None });
	world.take(Op::Request { waiter: 0, span: keys(2, 7), priority: 0 });
	assert!(matches!(world.take(Op::Pump), Reply::Told(Action::Open { fetch: 0, .. })));

	world.take(Op::Resolve { fetch: 0, start: Some(2), end: Some(7), largest: Some(7) });
	world.take(Op::Drop { fetch: 0, from: 2, to: 4, permanent: true });
	world.take(Op::Drop { fetch: 0, from: 4, to: 7, permanent: false });
	world.take(Op::Finish { fetch: 0, is_failed: false });
	while !matches!(world.take(Op::Pump), Reply::Idle) {}

	// Permanent drop [2, 4) cached as Skipped; Retryable drop [4, 7) left as Miss.
	assert_eq!(world.take(Op::Key { track: 0, key: 2 }), Reply::Found(Lookup::Skipped));
	assert_eq!(world.take(Op::Key { track: 0, key: 3 }), Reply::Found(Lookup::Skipped));
	assert_eq!(world.take(Op::Key { track: 0, key: 4 }), Reply::Found(Lookup::Miss));
	assert_eq!(world.take(Op::Key { track: 0, key: 6 }), Reply::Found(Lookup::Miss));

	// Second viewer asking [2, 7) skips [2, 4) from cache and only fetches [4, 7) upstream!
	world.take(Op::Request { waiter: 1, span: keys(2, 7), priority: 0 });
	assert_eq!(
		world.take(Op::Pump),
		Reply::Told(Action::Open { fetch: 1, span: keys(4, 7), is_probe: false, priority: 0 })
	);
	assert!(world.close());
}

/// Oversized frames terminate the open in-flight group as `Incomplete(Truncated)` and never seal into `GroupCache`.
#[test]
fn oversized_frame_truncates_group_and_never_caches_complete() {
	use cache_cases::{Lookup, PullReply};

	let mut world = World::new(1, 1 << 20);
	world.take(Op::Open { track: 0, max_age: None });
	world.take(Op::Request { waiter: 0, span: keys(5, 6), priority: 0 });
	assert!(matches!(world.take(Op::Pump), Reply::Told(Action::Open { fetch: 0, .. })));

	world.take(Op::Resolve { fetch: 0, start: Some(5), end: Some(6), largest: Some(5) });
	world.take(Op::GroupOpen { fetch: 0, key: 5, prev: Prev::Group(4), frame_start: 0 });
	world.take(Op::GroupFrame { fetch: 0, key: 5, index: 0, len: 32 });
	world.take(Op::GroupFrameOversized { fetch: 0, key: 5, index: 1 });
	world.take(Op::GroupFrame { fetch: 0, key: 5, index: 2, len: 32 });
	world.take(Op::GroupEnd { fetch: 0, key: 5, state: WHOLE });
	world.take(Op::Finish { fetch: 0, is_failed: false });
	while !matches!(world.take(Op::Pump), Reply::Idle) {}

	assert_eq!(world.take(Op::ReadPull { waiter: 0, key: 5 }), Reply::Pull(PullReply::Frame { index: 0, len: 32 }));
	assert_eq!(
		world.take(Op::ReadPull { waiter: 0, key: 5 }),
		Reply::Pull(PullReply::End(State::Incomplete(Cut::Truncated)))
	);
	assert_eq!(world.take(Op::Key { track: 0, key: 5 }), Reply::Found(Lookup::Miss));
	assert!(world.close());
}

/// Count caps (`MAX_PER_LANE`, `MAX_INFLIGHT`) emit `Pause::Opens` (holding new opens while open streams finish),
/// cursorless open groups exceeding `window` reclaim instead of deadlocking, and stalled readers pinning ended groups
/// on a shared lane never starve healthy readers.
#[test]
fn count_caps_cursorless_window_and_stalled_ended_groups_never_deadlock() {
	use cache_cases::{Pause, PullReply};

	// A. Opening 40 concurrent groups hits `Pause::Opens` at 32 (`MAX_PER_LANE`) so open streams keep finishing
	// and all 40 groups complete cleanly with zero drops.
	{
		let mut world = World::with_window(1, 1 << 20, 65_536, 256, 1024);
		world.take(Op::Open { track: 0, max_age: None });
		world.take(Op::Request { waiter: 0, span: keys(0, 40), priority: 0 });
		assert!(matches!(world.take(Op::Pump), Reply::Told(Action::Open { fetch: 0, .. })));
		world.take(Op::Resolve { fetch: 0, start: Some(0), end: Some(40), largest: Some(39) });

		let mut next_open = 0u64;
		let mut next_finish = 0u64;
		let mut saw_pause_opens = false;
		let mut saw_resume = false;
		while next_finish < 40 {
			while next_open < 40 && world.take(Op::IsPaused { fetch: 0 }) == Reply::Pause(Pause::None) {
				let prev = next_open.checked_sub(1).map_or(Prev::First, Prev::Group);
				world.take(Op::GroupOpen { fetch: 0, key: next_open, prev, frame_start: 0 });
				world.take(Op::GroupFrame { fetch: 0, key: next_open, index: 0, len: 16 });
				next_open += 1;
				loop {
					match world.take(Op::Pump) {
						Reply::Told(Action::Pause { fetch: 0, pause: Pause::Opens }) => saw_pause_opens = true,
						Reply::Told(Action::Pause { fetch: 0, pause: Pause::None }) => saw_resume = true,
						Reply::Told(Action::Pause { fetch: 0, pause: Pause::All }) => {
							panic!("MAX_PER_LANE must emit Pause::Opens, not Pause::All");
						}
						Reply::Idle => break,
						Reply::Got { .. } => {}
						other => panic!("unexpected pump: {other:?}"),
					}
				}
			}
			// Already-open group receives its end even while `Pause::Opens` is active!
			world.take(Op::GroupEnd { fetch: 0, key: next_finish, state: WHOLE });
			loop {
				match world.take(Op::Pump) {
					Reply::Told(Action::Pause { fetch: 0, pause: Pause::None }) => saw_resume = true,
					Reply::Idle => break,
					Reply::Got { .. } => {}
					other => panic!("unexpected pump after GroupEnd: {other:?}"),
				}
			}
			assert_eq!(
				world.take(Op::ReadPull { waiter: 0, key: next_finish }),
				Reply::Pull(PullReply::Frame { index: 0, len: 16 })
			);
			assert_eq!(
				world.take(Op::ReadPull { waiter: 0, key: next_finish }),
				Reply::Pull(PullReply::End(WHOLE))
			);
			next_finish += 1;
			loop {
				match world.take(Op::Pump) {
					Reply::Told(Action::Pause { fetch: 0, pause: Pause::None }) => saw_resume = true,
					Reply::Idle => break,
					other => panic!("unexpected resume pump: {other:?}"),
				}
			}
		}
		assert!(saw_pause_opens, "reaching MAX_PER_LANE must emit Pause::Opens");
		assert!(saw_resume, "draining below MAX_PER_LANE must resume Pause::None");
		world.take(Op::Finish { fetch: 0, is_failed: false });
		while !matches!(world.take(Op::Pump), Reply::Idle) {}
		assert!(world.close());
	}

	// B. Open group with zero attached cursors exceeding `window` reclaims front frames and stays unpaused.
	{
		let mut world = World::with_window(1, 1 << 20, 1024, 256, 1024);
		world.take(Op::Open { track: 0, max_age: None });
		world.take(Op::Request { waiter: 0, span: keys(5, 6), priority: 0 });
		assert!(matches!(world.take(Op::Pump), Reply::Told(Action::Open { fetch: 0, .. })));
		world.take(Op::Resolve { fetch: 0, start: Some(5), end: Some(6), largest: Some(5) });
		world.take(Op::GroupOpen { fetch: 0, key: 5, prev: Prev::Group(4), frame_start: 0 });
		while !matches!(world.take(Op::Pump), Reply::Idle) {}

		// Reader detaches its cursor on group 5 while staying on the lane.
		world.take(Op::DetachPull { waiter: 0, key: 5 });
		for index in 0..10u64 {
			world.take(Op::GroupFrame { fetch: 0, key: 5, index, len: 256 });
			while !matches!(world.take(Op::Pump), Reply::Idle) {}
			assert_eq!(
				world.take(Op::IsPaused { fetch: 0 }),
				Reply::Pause(Pause::None),
				"cursorless group must reclaim instead of pausing at frame {index}"
			);
		}
		world.take(Op::GroupEnd { fetch: 0, key: 5, state: WHOLE });
		world.take(Op::Finish { fetch: 0, is_failed: false });
		while !matches!(world.take(Op::Pump), Reply::Idle) {}
		assert!(world.close());
	}

	// C. Stalled reader B leaving 70 ended groups (> MAX_INFLIGHT = 64) un-drained never starves healthy reader A.
	{
		let mut world = World::with_window(1, 1 << 20, 65_536, 512, 1024);
		world.take(Op::Open { track: 0, max_age: None });
		world.take(Op::Request { waiter: 0, span: keys(0, 70), priority: 0 });
		world.take(Op::Request { waiter: 1, span: keys(0, 70), priority: 0 });
		assert!(matches!(world.take(Op::Pump), Reply::Told(Action::Open { fetch: 0, .. })));
		world.take(Op::Resolve { fetch: 0, start: Some(0), end: Some(70), largest: Some(69) });

		for key in 0..70u64 {
			let prev = key.checked_sub(1).map_or(Prev::First, Prev::Group);
			world.take(Op::GroupOpen { fetch: 0, key, prev, frame_start: 0 });
			world.take(Op::GroupFrame { fetch: 0, key, index: 0, len: 16 });
			world.take(Op::GroupEnd { fetch: 0, key, state: WHOLE });
			while !matches!(world.take(Op::Pump), Reply::Idle) {}
			assert_eq!(world.take(Op::IsPaused { fetch: 0 }), Reply::Pause(Pause::None));
			assert_eq!(world.take(Op::ReadPull { waiter: 0, key }), Reply::Pull(PullReply::Frame { index: 0, len: 16 }));
			assert_eq!(world.take(Op::ReadPull { waiter: 0, key }), Reply::Pull(PullReply::End(WHOLE)));
		}
		world.take(Op::Finish { fetch: 0, is_failed: false });
		while !matches!(world.take(Op::Pump), Reply::Idle) {}
		// Stalled reader 1 had its oldest ended group 0 evicted to keep healthy reader 0 moving.
		assert_eq!(world.take(Op::ReadPull { waiter: 1, key: 0 }), Reply::Pull(PullReply::Evicted { first: None }));
		assert!(world.close());
	}
}

/// Lone slow readers (by bytes `>= 2 * window` or ended count `>= MAX_DRAINING`) apply `Pause::Opens` backpressure
/// without evicting unread groups, even when another healthy reader uses a separate lane on the same track.
/// Only ended groups that another active reader of the SAME lane moved past are evicted past `2 * window`.
#[test]
fn lone_slow_reader_backpressure_never_evicts_ended_groups() {
	use cache_cases::{Pause, PullReply};

	// A. Lone slow reader exceeding `2 * window` draining bytes (`window = 1024`, 20 groups x 256B = 5120B).
	{
		let mut world = World::with_window(1, 1 << 20, 1024, 512, 1024);
		world.take(Op::Open { track: 0, max_age: None });
		world.take(Op::Request { waiter: 0, span: keys(0, 20), priority: 0 });
		assert!(matches!(world.take(Op::Pump), Reply::Told(Action::Open { fetch: 0, .. })));
		world.take(Op::Resolve { fetch: 0, start: Some(0), end: Some(20), largest: Some(19) });

		let mut sent = 0u64;
		let mut drained = 0u64;
		let mut saw_pause = false;
		while sent < 20 {
			if world.take(Op::IsPaused { fetch: 0 }) == Reply::Pause(Pause::None) {
				let prev = sent.checked_sub(1).map_or(Prev::First, Prev::Group);
				world.take(Op::GroupOpen { fetch: 0, key: sent, prev, frame_start: 0 });
				world.take(Op::GroupFrame { fetch: 0, key: sent, index: 0, len: 256 });
				world.take(Op::GroupEnd { fetch: 0, key: sent, state: WHOLE });
				sent += 1;
				loop {
					match world.take(Op::Pump) {
						Reply::Told(Action::Pause { fetch: 0, pause: Pause::Opens }) => saw_pause = true,
						Reply::Idle => break,
						Reply::Got { .. } | Reply::Told(Action::Pause { fetch: 0, pause: Pause::None }) => {}
						other => panic!("unexpected pump: {other:?}"),
					}
				}
			} else {
				// Draining oldest ended group must NEVER return Evicted!
				assert_eq!(
					world.take(Op::ReadPull { waiter: 0, key: drained }),
					Reply::Pull(PullReply::Frame { index: 0, len: 256 }),
					"lone slow reader group {drained} must not be evicted"
				);
				assert_eq!(world.take(Op::ReadPull { waiter: 0, key: drained }), Reply::Pull(PullReply::End(WHOLE)));
				drained += 1;
				while !matches!(world.take(Op::Pump), Reply::Idle) {}
			}
		}
		world.take(Op::Finish { fetch: 0, is_failed: false });
		while !matches!(world.take(Op::Pump), Reply::Idle) {}
		while drained < 20 {
			assert_eq!(
				world.take(Op::ReadPull { waiter: 0, key: drained }),
				Reply::Pull(PullReply::Frame { index: 0, len: 256 })
			);
			assert_eq!(world.take(Op::ReadPull { waiter: 0, key: drained }), Reply::Pull(PullReply::End(WHOLE)));
			drained += 1;
		}
		assert!(saw_pause, "lone slow reader must trigger Pause::Opens at 2 * window draining bytes");
		assert!(world.close());
	}

	// B. Lone slow reader exceeding `MAX_DRAINING` (32) tiny 1-frame groups pauses with `Pause::Opens` and loses 0 groups.
	{
		let mut world = World::with_window(1, 1 << 20, 65_536, 512, 1024);
		world.take(Op::Open { track: 0, max_age: None });
		world.take(Op::Request { waiter: 0, span: keys(0, 50), priority: 0 });
		assert!(matches!(world.take(Op::Pump), Reply::Told(Action::Open { fetch: 0, .. })));
		world.take(Op::Resolve { fetch: 0, start: Some(0), end: Some(50), largest: Some(49) });

		let mut sent = 0u64;
		let mut drained = 0u64;
		let mut saw_pause = false;
		while sent < 50 {
			if world.take(Op::IsPaused { fetch: 0 }) == Reply::Pause(Pause::None) {
				let prev = sent.checked_sub(1).map_or(Prev::First, Prev::Group);
				world.take(Op::GroupOpen { fetch: 0, key: sent, prev, frame_start: 0 });
				world.take(Op::GroupFrame { fetch: 0, key: sent, index: 0, len: 16 });
				world.take(Op::GroupEnd { fetch: 0, key: sent, state: WHOLE });
				sent += 1;
				loop {
					match world.take(Op::Pump) {
						Reply::Told(Action::Pause { fetch: 0, pause: Pause::Opens }) => saw_pause = true,
						Reply::Idle => break,
						Reply::Got { .. } | Reply::Told(Action::Pause { fetch: 0, pause: Pause::None }) => {}
						other => panic!("unexpected pump: {other:?}"),
					}
				}
			} else {
				assert_eq!(
					world.take(Op::ReadPull { waiter: 0, key: drained }),
					Reply::Pull(PullReply::Frame { index: 0, len: 16 }),
					"lone slow reader group {drained} must not be evicted"
				);
				assert_eq!(world.take(Op::ReadPull { waiter: 0, key: drained }), Reply::Pull(PullReply::End(WHOLE)));
				drained += 1;
				while !matches!(world.take(Op::Pump), Reply::Idle) {}
			}
		}
		world.take(Op::Finish { fetch: 0, is_failed: false });
		while !matches!(world.take(Op::Pump), Reply::Idle) {}
		while drained < 50 {
			assert_eq!(
				world.take(Op::ReadPull { waiter: 0, key: drained }),
				Reply::Pull(PullReply::Frame { index: 0, len: 16 })
			);
			assert_eq!(world.take(Op::ReadPull { waiter: 0, key: drained }), Reply::Pull(PullReply::End(WHOLE)));
			drained += 1;
		}
		assert!(saw_pause, "lone slow reader must trigger Pause::Opens at MAX_DRAINING");
		assert!(world.close());
	}

	// C. Slow reader B on lane 1 (at draining limit -> Pause::Opens) + healthy reader A on separate lane 0:
	// lane 0 stays unpaused and B's unread groups on lane 1 are NOT evicted!
	{
		let mut world = World::with_window(1, 1 << 20, 1024, 512, 1024);
		world.take(Op::Open { track: 0, max_age: None });
		world.take(Op::Request { waiter: 0, span: keys(0, 5), priority: 0 });
		world.take(Op::Request { waiter: 1, span: keys(100, 120), priority: 0 });
		assert!(matches!(world.take(Op::Pump), Reply::Told(Action::Open { fetch: 0, .. })));
		assert!(matches!(world.take(Op::Pump), Reply::Told(Action::Open { fetch: 1, .. })));
		world.take(Op::Resolve { fetch: 0, start: Some(0), end: Some(5), largest: Some(120) });
		world.take(Op::Resolve { fetch: 1, start: Some(100), end: Some(120), largest: Some(120) });
		while !matches!(world.take(Op::Pump), Reply::Idle) {}

		// Push ended groups on lane 1 until lane 1 hits `Pause::Opens` (> 2 * window).
		let mut sent1 = 100u64;
		while world.take(Op::IsPaused { fetch: 1 }) == Reply::Pause(Pause::None) {
			world.take(Op::GroupOpen { fetch: 1, key: sent1, prev: Prev::Group(sent1 - 1), frame_start: 0 });
			world.take(Op::GroupFrame { fetch: 1, key: sent1, index: 0, len: 256 });
			world.take(Op::GroupEnd { fetch: 1, key: sent1, state: WHOLE });
			sent1 += 1;
			while !matches!(world.take(Op::Pump), Reply::Idle) {}
		}
		assert_eq!(world.take(Op::IsPaused { fetch: 1 }), Reply::Pause(Pause::Opens));
		assert_eq!(world.take(Op::IsPaused { fetch: 0 }), Reply::Pause(Pause::None), "healthy lane 0 must stay unpaused");

		// Drive healthy lane 0 completely; verify B's unread group 100 on lane 1 was NOT evicted!
		for key in 0..5u64 {
			let prev = key.checked_sub(1).map_or(Prev::First, Prev::Group);
			world.take(Op::GroupOpen { fetch: 0, key, prev, frame_start: 0 });
			world.take(Op::GroupFrame { fetch: 0, key, index: 0, len: 256 });
			world.take(Op::GroupEnd { fetch: 0, key, state: WHOLE });
			while !matches!(world.take(Op::Pump), Reply::Idle) {}
			assert_eq!(world.take(Op::ReadPull { waiter: 0, key }), Reply::Pull(PullReply::Frame { index: 0, len: 256 }));
			assert_eq!(world.take(Op::ReadPull { waiter: 0, key }), Reply::Pull(PullReply::End(WHOLE)));
		}
		assert_eq!(
			world.take(Op::ReadPull { waiter: 1, key: 100 }),
			Reply::Pull(PullReply::Frame { index: 0, len: 256 }),
			"unrelated lane 0 must not evict slow reader 1's unread group on lane 1"
		);
		assert!(world.close());
	}
}

/// Whole-group readers do not share a mid-group `Position` lane before frame 0 is held, and failover onto a
/// whole-group route (`Answer::Group`) seamlessly completes an open in-flight pulled group.
#[test]
fn position_lane_isolation_and_whole_group_failover_completion() {
	use cache_cases::{Lookup, Made, PullReply};

	// A. Reader A opens `Position(5, 3)`; Reader B asking `Key(5)` does NOT share mid-group lane.
	{
		let mut world = World::new(1, 1 << 20);
		world.take(Op::Open { track: 0, max_age: None });
		let pos = Span { from: Start::Position { key: 5, frame: 3 }, end: End::Before(6), order: Order::Ascending };
		world.take(Op::Request { waiter: 0, span: pos, priority: 0 });
		assert_eq!(world.take(Op::Pump), Reply::Told(Action::Open { fetch: 0, span: pos, is_probe: false, priority: 0 }));

		// Reader B asks for full `Key(5)` before group 5 opens -> must NOT attach to fetch 0 (`Position(5, 3)`).
		world.take(Op::Request { waiter: 1, span: keys(5, 6), priority: 0 });
		assert_eq!(world.take(Op::Pump), Reply::Idle);
		world.take(Op::Resolve { fetch: 0, start: Some(5), end: Some(6), largest: Some(5) });
		world.take(Op::GroupOpen { fetch: 0, key: 5, prev: Prev::Group(4), frame_start: 3 });
		world.take(Op::GroupFrame { fetch: 0, key: 5, index: 3, len: 32 });
		world.take(Op::GroupEnd { fetch: 0, key: 5, state: WHOLE });
		world.take(Op::Finish { fetch: 0, is_failed: false });
		while !matches!(world.take(Op::Pump), Reply::Idle) {}

		// Reader A gets frame 3; Reader B was parked on Turn (not attached to partial group 5) and settles with Again!
		assert_eq!(world.take(Op::ReadPull { waiter: 0, key: 5 }), Reply::Pull(PullReply::Frame { index: 3, len: 32 }));
		assert_eq!(world.take(Op::ReadPull { waiter: 0, key: 5 }), Reply::Pull(PullReply::End(WHOLE)));
		assert_eq!(world.take(Op::Attached { waiter: 1 }), Reply::At(None));
		let mut outcomes = Vec::new();
		while let Reply::Settled(Some(it)) = world.take(Op::Settled) {
			outcomes.push(it);
		}
		assert!(outcomes.contains(&(1, Outcome::Again)), "whole-group reader must retry after Position lane: {outcomes:?}");
		assert!(world.close());
	}

	// B. Failover from streaming upstream to whole-group `Answer::Group` finishes the open in-flight group cleanly.
	{
		let mut world = World::new(1, 1 << 20);
		world.take(Op::Open { track: 0, max_age: None });
		world.take(Op::Request { waiter: 0, span: keys(5, 6), priority: 0 });
		assert!(matches!(world.take(Op::Pump), Reply::Told(Action::Open { fetch: 0, .. })));
		world.take(Op::Resolve { fetch: 0, start: Some(5), end: Some(6), largest: Some(5) });
		world.take(Op::GroupOpen { fetch: 0, key: 5, prev: Prev::Group(4), frame_start: 0 });
		for index in 0..3 {
			world.take(Op::GroupFrame { fetch: 0, key: 5, index, len: 32 });
		}
		while !matches!(world.take(Op::Pump), Reply::Idle) {}
		for index in 0..3 {
			assert_eq!(world.take(Op::ReadPull { waiter: 0, key: 5 }), Reply::Pull(PullReply::Frame { index, len: 32 }));
		}

		// Disconnect and reopen on a whole-group route that returns `Answer::Group` with all 5 frames!
		world.take(Op::Disconnected { fetch: 0 });
		assert!(matches!(world.take(Op::Pump), Reply::Told(Action::Open { fetch: 0, .. })));
		world.take(Op::Resolve { fetch: 0, start: Some(5), end: Some(6), largest: Some(5) });
		world.take(Op::BringPull {
			fetch: 0,
			group: Made { key: 5, prev: Prev::Group(4), state: WHOLE, first_frame: 0, frames: 5 },
			len: 32,
		});
		world.take(Op::Finish { fetch: 0, is_failed: false });
		while !matches!(world.take(Op::Pump), Reply::Idle) {}

		// Reader 0 receives frames 3, 4 with exact pull_byte payloads and Complete (NOT Truncated!) and group 5 is cached.
		assert_eq!(world.take(Op::ReadPull { waiter: 0, key: 5 }), Reply::Pull(PullReply::Frame { index: 3, len: 32 }));
		assert_eq!(world.take(Op::ReadPull { waiter: 0, key: 5 }), Reply::Pull(PullReply::Frame { index: 4, len: 32 }));
		assert_eq!(world.take(Op::ReadPull { waiter: 0, key: 5 }), Reply::Pull(PullReply::End(WHOLE)));
		assert_eq!(world.take(Op::Key { track: 0, key: 5 }), Reply::Found(Lookup::Hit(5)));
		assert!(world.close());
	}
}

/// Regression for Round 3 review finding: stalled readers on separate active lanes filling `MAX_INFLIGHT = 64`
/// (whether two 32-group lanes, one reader split across two lanes with open groups, or three sub-limit lanes)
/// must never starve a healthy lane with `Pause::Opens` or `OpenResult::Capacity`.
#[test]
fn two_stalled_active_lanes_never_starve_third_healthy_lane() {
	use cache_cases::{Pause, PullReply};

	// A. Two stalled readers on separate active lanes fill `MAX_INFLIGHT = 64` (32 + 32 ended groups).
	// A third healthy lane must stay `Pause::None`, open & stream all its groups cleanly, evict only what it needs
	// from an over-share stalled lane, and never flap the stalled lanes back to `Pause::None`.
	{
		let mut world = World::with_window(1, 1 << 20, 65_536, 512, 1024);
		world.take(Op::Open { track: 0, max_age: None });
		world.take(Op::Request { waiter: 0, span: keys(0, 40), priority: 0 });
		world.take(Op::Request { waiter: 1, span: keys(100, 140), priority: 0 });
		assert!(matches!(world.take(Op::Pump), Reply::Told(Action::Open { fetch: 0, .. })));
		assert!(matches!(world.take(Op::Pump), Reply::Told(Action::Open { fetch: 1, .. })));
		world.take(Op::Resolve { fetch: 0, start: Some(0), end: Some(40), largest: Some(300) });
		world.take(Op::Resolve { fetch: 1, start: Some(100), end: Some(140), largest: Some(300) });
		while !matches!(world.take(Op::Pump), Reply::Idle) {}

		// Stall waiter 0 on lane 0 with 32 ended groups (`MAX_DRAINING = 32`).
		for key in 0..32u64 {
			let prev = key.checked_sub(1).map_or(Prev::First, Prev::Group);
			world.take(Op::GroupOpen { fetch: 0, key, prev, frame_start: 0 });
			world.take(Op::GroupFrame { fetch: 0, key, index: 0, len: 16 });
			world.take(Op::GroupEnd { fetch: 0, key, state: WHOLE });
			while !matches!(world.take(Op::Pump), Reply::Idle) {}
		}
		assert_eq!(world.take(Op::IsPaused { fetch: 0 }), Reply::Pause(Pause::Opens));

		// Stall waiter 1 on lane 1 with 32 ended groups (`32 + 32 = 64 = MAX_INFLIGHT`).
		for key in 100..132u64 {
			world.take(Op::GroupOpen { fetch: 1, key, prev: Prev::Group(key - 1), frame_start: 0 });
			world.take(Op::GroupFrame { fetch: 1, key, index: 0, len: 16 });
			world.take(Op::GroupEnd { fetch: 1, key, state: WHOLE });
			while !matches!(world.take(Op::Pump), Reply::Idle) {}
		}
		assert_eq!(world.take(Op::IsPaused { fetch: 1 }), Reply::Pause(Pause::Opens));

		// Healthy waiter 2 opens lane 2 on a third uncached range [200, 220).
		world.take(Op::Request { waiter: 2, span: keys(200, 220), priority: 0 });
		assert_eq!(
			world.take(Op::Pump),
			Reply::Told(Action::Open { fetch: 2, span: keys(200, 220), is_probe: false, priority: 0 })
		);
		world.take(Op::Resolve { fetch: 2, start: Some(200), end: Some(220), largest: Some(300) });
		while !matches!(world.take(Op::Pump), Reply::Idle) {}

		assert_eq!(
			world.take(Op::IsPaused { fetch: 2 }),
			Reply::Pause(Pause::None),
			"healthy third lane must not be paused by two stalled active lanes"
		);

		// Stream groups on lane 2 cleanly; stalled lanes 0 and 1 stay `Pause::Opens` without flapping.
		let healthy_count = if cfg!(miri) { 3u64 } else { 20u64 };
		for key in 200..200 + healthy_count {
			assert_eq!(world.take(Op::IsPaused { fetch: 2 }), Reply::Pause(Pause::None));
			world.take(Op::GroupOpen { fetch: 2, key, prev: Prev::Group(key - 1), frame_start: 0 });
			world.take(Op::GroupFrame { fetch: 2, key, index: 0, len: 16 });
			world.take(Op::GroupEnd { fetch: 2, key, state: WHOLE });
			while !matches!(world.take(Op::Pump), Reply::Idle) {}
			assert_eq!(
				world.take(Op::ReadPull { waiter: 2, key }),
				Reply::Pull(PullReply::Frame { index: 0, len: 16 }),
				"healthy lane 2 group {key} must open and stream cleanly"
			);
			assert_eq!(world.take(Op::ReadPull { waiter: 2, key }), Reply::Pull(PullReply::End(WHOLE)));
			while !matches!(world.take(Op::Pump), Reply::Idle) {}
			assert_eq!(world.take(Op::IsPaused { fetch: 0 }), Reply::Pause(Pause::Opens));
			assert_eq!(world.take(Op::IsPaused { fetch: 1 }), Reply::Pause(Pause::Opens));
		}
		world.take(Op::Finish { fetch: 2, is_failed: false });
		while !matches!(world.take(Op::Pump), Reply::Idle) {}

		// Only 1 oldest ended group (lane 0 key 0) was needed to unblock lane 2; lane 0 keys 1..32 and all of lane 1 stay intact!
		assert_eq!(world.take(Op::ReadPull { waiter: 0, key: 0 }), Reply::Pull(PullReply::Evicted { first: None }));
		assert_eq!(world.take(Op::ReadPull { waiter: 0, key: 1 }), Reply::Pull(PullReply::Frame { index: 0, len: 16 }));
		assert_eq!(world.take(Op::ReadPull { waiter: 1, key: 100 }), Reply::Pull(PullReply::Frame { index: 0, len: 16 }));
		assert!(world.close());
	}

	// B. One stalled reader split across two lanes by a cached hole opening many concurrent OPEN groups
	// cannot exhaust `MAX_INFLIGHT` with un-evictable open groups and block a healthy lane.
	{
		let mut world = World::with_window(1, 1 << 20, 65_536, 512, 1024);
		world.take(Op::Open { track: 0, max_age: None });
		world.take(Op::Insert {
			track: 0,
			group: group(40, WHOLE),
			is_live: false,
			superseded: None,
		});
		// Stalled waiter 0's span [0, 90) splits across two active lanes: [0, 40) and [41, 90).
		world.take(Op::Request { waiter: 0, span: keys(0, 90), priority: 0 });
		assert_eq!(
			world.take(Op::Pump),
			Reply::Told(Action::Open { fetch: 0, span: keys(0, 40), is_probe: false, priority: 0 })
		);
		assert_eq!(
			world.take(Op::Pump),
			Reply::Told(Action::Open { fetch: 1, span: keys(41, 90), is_probe: false, priority: 0 })
		);
		world.take(Op::Resolve { fetch: 0, start: Some(0), end: Some(40), largest: Some(300) });
		world.take(Op::Resolve { fetch: 1, start: Some(41), end: Some(90), largest: Some(300) });
		while !matches!(world.take(Op::Pump), Reply::Idle) {}

		// Open 32 concurrent OPEN groups on lane 0, then attempt to open 32 more OPEN groups on lane 1.
		for key in 0..32u64 {
			let prev = key.checked_sub(1).map_or(Prev::First, Prev::Group);
			world.take(Op::GroupOpen { fetch: 0, key, prev, frame_start: 0 });
			world.take(Op::GroupFrame { fetch: 0, key, index: 0, len: 16 });
			while !matches!(world.take(Op::Pump), Reply::Idle) {}
		}
		assert_eq!(world.take(Op::IsPaused { fetch: 0 }), Reply::Pause(Pause::Opens));
		for key in 41..73u64 {
			world.take(Op::GroupOpen { fetch: 1, key, prev: Prev::Group(key - 1), frame_start: 0 });
			world.take(Op::GroupFrame { fetch: 1, key, index: 0, len: 16 });
			while !matches!(world.take(Op::Pump), Reply::Idle) {}
		}
		// Reserve invariant caps total open groups across the two lanes so slots stay reserved for other lanes!
		assert_eq!(world.take(Op::IsPaused { fetch: 1 }), Reply::Pause(Pause::Opens));

		// Healthy waiter 1 opens lane 2 while all groups on lanes 0 and 1 are STILL OPEN -> must stay unpaused!
		world.take(Op::Request { waiter: 1, span: keys(200, 205), priority: 0 });
		assert_eq!(
			world.take(Op::Pump),
			Reply::Told(Action::Open { fetch: 2, span: keys(200, 205), is_probe: false, priority: 0 })
		);
		world.take(Op::Resolve { fetch: 2, start: Some(200), end: Some(205), largest: Some(300) });
		while !matches!(world.take(Op::Pump), Reply::Idle) {}
		assert_eq!(
			world.take(Op::IsPaused { fetch: 2 }),
			Reply::Pause(Pause::None),
			"healthy lane 2 must stay unpaused even while stalled peer holds maximum open groups on 2 lanes"
		);

		for key in 200..205u64 {
			world.take(Op::GroupOpen { fetch: 2, key, prev: Prev::Group(key - 1), frame_start: 0 });
			world.take(Op::GroupFrame { fetch: 2, key, index: 0, len: 16 });
			world.take(Op::GroupEnd { fetch: 2, key, state: WHOLE });
			while !matches!(world.take(Op::Pump), Reply::Idle) {}
			assert_eq!(world.take(Op::ReadPull { waiter: 1, key }), Reply::Pull(PullReply::Frame { index: 0, len: 16 }));
			assert_eq!(world.take(Op::ReadPull { waiter: 1, key }), Reply::Pull(PullReply::End(WHOLE)));
			while !matches!(world.take(Op::Pump), Reply::Idle) {}
		}
		assert!(world.close());
	}

	// C. Three stalled active lanes each individually BELOW `MAX_DRAINING = 32` (22 + 22 + 20 = 64 ended groups
	// pushed by an upstream ignoring `Pause::Opens`) still cannot starve a fourth healthy lane!
	{
		let mut world = World::with_window(1, 1 << 20, 65_536, 512, 1024);
		world.take(Op::Open { track: 0, max_age: None });
		world.take(Op::Request { waiter: 0, span: keys(0, 30), priority: 0 });
		world.take(Op::Request { waiter: 1, span: keys(100, 130), priority: 0 });
		world.take(Op::Request { waiter: 2, span: keys(200, 230), priority: 0 });
		assert!(matches!(world.take(Op::Pump), Reply::Told(Action::Open { fetch: 0, .. })));
		assert!(matches!(world.take(Op::Pump), Reply::Told(Action::Open { fetch: 1, .. })));
		assert!(matches!(world.take(Op::Pump), Reply::Told(Action::Open { fetch: 2, .. })));
		world.take(Op::Resolve { fetch: 0, start: Some(0), end: Some(30), largest: Some(400) });
		world.take(Op::Resolve { fetch: 1, start: Some(100), end: Some(130), largest: Some(400) });
		world.take(Op::Resolve { fetch: 2, start: Some(200), end: Some(230), largest: Some(400) });
		while !matches!(world.take(Op::Pump), Reply::Idle) {}

		for (fetch, start, count) in [(0u64, 0u64, 22u64), (1, 100, 22), (2, 200, 20)] {
			for key in start..start + count {
				let prev = key.checked_sub(1).map_or(Prev::First, Prev::Group);
				world.take(Op::GroupOpen { fetch, key, prev, frame_start: 0 });
				world.take(Op::GroupFrame { fetch, key, index: 0, len: 16 });
				world.take(Op::GroupEnd { fetch, key, state: WHOLE });
				while !matches!(world.take(Op::Pump), Reply::Idle) {}
			}
		}

		// Healthy waiter 3 opens lane 3: none of waiters 0/1/2 hit `MAX_DRAINING = 32`, yet lane 3 MUST open & stream!
		world.take(Op::Request { waiter: 3, span: keys(300, 305), priority: 0 });
		assert_eq!(
			world.take(Op::Pump),
			Reply::Told(Action::Open { fetch: 3, span: keys(300, 305), is_probe: false, priority: 0 })
		);
		world.take(Op::Resolve { fetch: 3, start: Some(300), end: Some(305), largest: Some(400) });
		while !matches!(world.take(Op::Pump), Reply::Idle) {}
		assert_eq!(
			world.take(Op::IsPaused { fetch: 3 }),
			Reply::Pause(Pause::None),
			"healthy fourth lane must not be paused by three sub-MAX_DRAINING stalled lanes"
		);

		for key in 300..305u64 {
			world.take(Op::GroupOpen { fetch: 3, key, prev: Prev::Group(key - 1), frame_start: 0 });
			world.take(Op::GroupFrame { fetch: 3, key, index: 0, len: 16 });
			world.take(Op::GroupEnd { fetch: 3, key, state: WHOLE });
			while !matches!(world.take(Op::Pump), Reply::Idle) {}
			assert_eq!(world.take(Op::ReadPull { waiter: 3, key }), Reply::Pull(PullReply::Frame { index: 0, len: 16 }));
			assert_eq!(world.take(Op::ReadPull { waiter: 3, key }), Reply::Pull(PullReply::End(WHOLE)));
			while !matches!(world.take(Op::Pump), Reply::Idle) {}
		}
		assert!(world.close());
	}
}

/// Regression for review finding: disconnecting an upstream route while a lane is paused with `Pause::Opens`
/// (e.g. at its per-lane share `64 / active_lanes` or at `MAX_PER_LANE`) must NOT immediately pause the new route
/// with `Pause::Opens` before its reopening groups can resume, and must re-apply `Pause::Opens` once resumed.
#[test]
fn disconnect_while_paused_with_opens_resumes_on_next_route() {
	use cache_cases::{Pause, PullReply};

	// A. Four active lanes (lane_share = 64 / 4 = 16): lane 0 opens 16 groups -> hits `Pause::Opens`,
	// then disconnects. The reopened route must see `Pause::None` (no `Action::Pause(Opens)`) so a handler
	// honoring `Pause::Opens` can resume all 16 groups; once all 16 resume, `Pause::Opens` re-engages.
	{
		let mut world = World::with_window(1, 1 << 20, 65_536, 512, 1024);
		world.take(Op::Open { track: 0, max_age: None });
		for (waiter, start) in [(0u64, 0u64), (1, 100), (2, 200), (3, 300)] {
			world.take(Op::Request { waiter, span: keys(start, start + 30), priority: 0 });
			assert!(matches!(world.take(Op::Pump), Reply::Told(Action::Open { fetch, .. }) if fetch == waiter));
			world.take(Op::Resolve { fetch: waiter, start: Some(start), end: Some(start + 30), largest: Some(400) });
		}
		while !matches!(world.take(Op::Pump), Reply::Idle) {}

		// Open 16 concurrent groups on lane 0 -> reaches fair share (64 / 4 = 16) -> `Pause::Opens`.
		for key in 0..16u64 {
			let prev = key.checked_sub(1).map_or(Prev::First, Prev::Group);
			world.take(Op::GroupOpen { fetch: 0, key, prev, frame_start: 0 });
			world.take(Op::GroupFrame { fetch: 0, key, index: 0, len: 16 });
			while !matches!(world.take(Op::Pump), Reply::Idle) {}
		}
		assert_eq!(world.take(Op::IsPaused { fetch: 0 }), Reply::Pause(Pause::Opens));

		// Disconnect lane 0 while paused at its open-group share.
		world.take(Op::Disconnected { fetch: 0 });
		let mut saw_reopen = false;
		let mut saw_pause_opens = false;
		loop {
			match world.take(Op::Pump) {
				Reply::Told(Action::Open { fetch: 0, span, .. }) => {
					assert_eq!(span.from, Start::Position { key: 0, frame: 1 });
					saw_reopen = true;
				}
				Reply::Told(Action::Pause { fetch: 0, pause: Pause::Opens }) => saw_pause_opens = true,
				Reply::Idle => break,
				Reply::Told(_) | Reply::Got { .. } => {}
				other => panic!("unexpected pump after disconnect: {other:?}"),
			}
		}
		assert!(saw_reopen, "disconnected lane 0 must emit Action::Open on next route");
		assert!(!saw_pause_opens, "reopened lane 0 must NOT receive Action::Pause(Opens) while reopening groups");
		assert_eq!(
			world.take(Op::IsPaused { fetch: 0 }),
			Reply::Pause(Pause::None),
			"reopened lane 0 must stay Pause::None while groups are reopening"
		);

		// A conforming handler honoring `Pause::Opens` resumes all 16 groups from frame 1.
		world.take(Op::Resolve { fetch: 0, start: Some(0), end: Some(30), largest: Some(400) });
		while !matches!(world.take(Op::Pump), Reply::Idle) {}
		for key in 0..16u64 {
			assert_eq!(
				world.take(Op::IsPaused { fetch: 0 }),
				Reply::Pause(Pause::None),
				"lane 0 must remain unpaused until reopening group {key} resumes"
			);
			let prev = key.checked_sub(1).map_or(Prev::First, Prev::Group);
			world.take(Op::GroupOpen { fetch: 0, key, prev, frame_start: 1 });
			while !matches!(world.take(Op::Pump), Reply::Idle) {}
		}

		// Once all 16 reopening groups have resumed, lane 0 is back at its 16-group share -> `Pause::Opens`!
		assert_eq!(
			world.take(Op::IsPaused { fetch: 0 }),
			Reply::Pause(Pause::Opens),
			"lane 0 must re-engage Pause::Opens once all reopening groups resumed"
		);

		// Finish all 16 groups with frame 1 and verify reader 0 gets frames 0 & 1 intact with zero duplicates.
		for key in 0..16u64 {
			world.take(Op::GroupFrame { fetch: 0, key, index: 1, len: 16 });
			world.take(Op::GroupEnd { fetch: 0, key, state: WHOLE });
			while !matches!(world.take(Op::Pump), Reply::Idle) {}
			assert_eq!(world.take(Op::ReadPull { waiter: 0, key }), Reply::Pull(PullReply::Frame { index: 0, len: 16 }));
			assert_eq!(world.take(Op::ReadPull { waiter: 0, key }), Reply::Pull(PullReply::Frame { index: 1, len: 16 }));
			assert_eq!(world.take(Op::ReadPull { waiter: 0, key }), Reply::Pull(PullReply::End(WHOLE)));
		}
		assert!(world.close());
	}

	// B. Open group at `bytes >= window` STILL enforces `Pause::All` even after disconnect (`Pause::All` outranks `reopening`).
	{
		let mut world = World::with_window(1, 1 << 20, 1024, 512, 1024);
		world.take(Op::Open { track: 0, max_age: None });
		world.take(Op::Request { waiter: 0, span: keys(0, 5), priority: 0 });
		assert!(matches!(world.take(Op::Pump), Reply::Told(Action::Open { fetch: 0, .. })));
		world.take(Op::Resolve { fetch: 0, start: Some(0), end: Some(5), largest: Some(10) });
		world.take(Op::GroupOpen { fetch: 0, key: 0, prev: Prev::First, frame_start: 0 });
		for index in 0..4u64 {
			world.take(Op::GroupFrame { fetch: 0, key: 0, index, len: 256 });
		}
		while !matches!(world.take(Op::Pump), Reply::Idle) {}
		assert_eq!(world.take(Op::IsPaused { fetch: 0 }), Reply::Pause(Pause::All));

		world.take(Op::Disconnected { fetch: 0 });
		while !matches!(world.take(Op::Pump), Reply::Idle) {}
		assert_eq!(
			world.take(Op::IsPaused { fetch: 0 }),
			Reply::Pause(Pause::All),
			"Pause::All must still apply when an open group is at the byte window"
		);

		// Draining frames frees the window and lifts Pause::All -> Pause::None so group 0 can resume!
		for index in 0..4u64 {
			assert_eq!(world.take(Op::ReadPull { waiter: 0, key: 0 }), Reply::Pull(PullReply::Frame { index, len: 256 }));
		}
		while !matches!(world.take(Op::Pump), Reply::Idle) {}
		assert_eq!(world.take(Op::IsPaused { fetch: 0 }), Reply::Pause(Pause::None));
		assert!(world.close());
	}
}

/// A fetch for the time 20 says where another time starts only if that is between the two: at 30 nothing proves what is before 20.
#[test]
fn a_fetch_for_a_time_says_little_of_others() {
	let resolved = |asked: u64, start: u64| {
		let mut world = World::new(1, 0);
		world.take(Op::Open { track: 0, max_age: None });
		let asking = span(Start::Time(asked), End::Before(40));
		world.take(Op::Request { waiter: 0, span: asking, priority: 0 });
		assert!(matches!(world.take(Op::Pump), Reply::Told(Action::Open { fetch: 0, .. })));
		world.take(Op::Resolve { fetch: 0, start: Some(start), end: Some(40), largest: Some(50) });
		while world.take(Op::Pump) != Reply::Idle {}
		world
	};
	let check = |mut world: World, times: &[(u64, Option<u64>)]| {
		for &(t, start) in times {
			assert_eq!(world.take(Op::TimeStart { waiter: 0, t }), Reply::At(start), "time {t}");
		}
		world.take(Op::Leave { waiter: 0 });
		assert!(world.close());
	};
	// The time is in a gap, and a group at 10 may hold 12.
	check(resolved(20, 30), &[(12, None), (19, None), (20, Some(30)), (25, Some(30)), (30, Some(30)), (31, None)]);
	// The group at 10 holds the time, and so all before that too.
	check(resolved(20, 10), &[(9, None), (10, Some(10)), (15, Some(10)), (20, Some(10)), (21, None)]);
}

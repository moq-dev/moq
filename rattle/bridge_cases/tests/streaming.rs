//! Deterministic end-to-end tests covering out-of-order streaming pulls, mid-group late joiners,
//! backpressure vs shared-lane front shedding, mid-group upstream loss recovery, bounded open live groups,
//! `Max Delay` live-threshold & snapshot exemptions, ordered IETF `FETCH` mode, and `Permanent` vs `Retryable` drops.

mod net;

use bridge_cases::{Action as Fetch, Cut, End, Got, Join, Op, Order, Prev, Reply, Sent, Span, Start, State, Stop, To, World};
use net::{Net, calls, drain, ending, fetches, neighbour, opened, want};

const BIG: u64 = 1 << 24;
const WHOLE: State = State::Complete { end_ts: None };

/// Polls all ready events for `reader`, recording every `Got` (including frames) until `Pending` / terminal.
fn poll_all(world: &mut World, reader: u64) -> Vec<Got> {
	let mut out = Vec::new();
	for _ in 0..2000 {
		match world.take(Op::Poll { reader }) {
			Reply::Got(Got::Pending) => return out,
			Reply::Got(Got::Again) => {}
			Reply::Got(it @ (Got::Finished | Got::Failed)) => {
				out.push(it);
				return out;
			}
			Reply::Got(it) => out.push(it),
			other => panic!("unexpected Poll reply: {other:?}"),
		}
	}
	panic!("reader {reader} never settled");
}

/// Polls all ready events for served fetch `sub` until `Pending` / `Done` / `Failed`.
fn next_all(world: &mut World, sub: u64) -> Vec<Sent> {
	let mut out = Vec::new();
	for _ in 0..2000 {
		match world.take(Op::Next { sub }) {
			Reply::Sent(Sent::Pending) => return out,
			Reply::Sent(Sent::Again) => {}
			Reply::Sent(it @ (Sent::Done | Sent::Failed)) => {
				out.push(it);
				return out;
			}
			Reply::Sent(it) => out.push(it),
			other => panic!("unexpected Next reply: {other:?}"),
		}
	}
	panic!("sub {sub} never settled");
}

fn take_fetches(world: &mut World) -> Vec<(Fetch, To)> {
	let mut out = Vec::new();
	while let Reply::Fetch(Some(it)) = world.take(Op::Fetch) {
		out.push(it);
	}
	out
}

/// Helper: single relay node with one announced upstream peer and live track opened at `live_key`.
fn warm_relay(live_key: u64) -> (Net, u64) {
	let mut net = Net::new(&[BIG]);
	net.take(0, Op::Unpublish);
	let peer = neighbour(&mut net, 1);
	net.take(0, Op::Read { reader: 1, want: want(Join::Latest) });
	let cs = calls(&mut net);
	assert_eq!(cs.len(), 1);
	opened(&mut net, cs[0].0, Some(live_key));
	let _ = drain(&mut net, 1);
	(net, peer)
}

/// Requirement 1: Cached group 5 streams immediately while missing group 4 is pulled upstream,
/// for both `TrackReader` and unordered `Past::serve`.
#[test]
fn cached_group_5_streams_while_missing_group_4_pulls() {
	let (mut net, _up) = warm_relay(5);
	// Populate cache with group 5 and move live edge to group 6.
	net.take(0, Op::Open { source: 0, key: 5, prev: Prev::Unknown, first: 0 });
	net.take(0, Op::Frame { source: 0, key: 5, index: 0, len: 40 });
	net.take(0, Op::EndGroup { source: 0, key: 5, finish: net::COMPLETE });
	net.take(0, Op::Open { source: 0, key: 6, prev: Prev::Group(5), first: 0 });
	net.take(0, Op::Frame { source: 0, key: 6, index: 0, len: 40 });
	let _ = drain(&mut net, 1);
	assert_eq!(net.cached(0), [(5, 1, WHOLE)]);

	// A. TrackReader asking [4, 6) receives cached group 5 IMMEDIATELY while group 4 is still pending upstream!
	net.take(0, Op::Read { reader: 2, want: ending(Join::Key(4), Stop::Key(5)) });
	let got_early = drain(&mut net, 2);
	assert_eq!(got_early, [Got::Group { key: 5, frames: 1, state: WHOLE }]);
	let asked = fetches(&mut net);
	assert_eq!(asked.len(), 1);
	assert_eq!(asked[0].1, Span { from: Start::Key(4), end: End::Before(5), order: Order::Ascending });

	// B. Unordered Past::serve asking [4, 6) ALSO emits cached group 5 immediately while sharing fetch 0 for group 4!
	let Reply::Peer(down) = net.take(0, Op::Connect) else { unreachable!() };
	let span = Span { from: Start::Key(4), end: End::Before(6), order: Order::Ascending };
	net.take(0, Op::ServeFetch { sub: 10, peer: down, span, priority: 0 });
	let sent_early = next_all(&mut net.worlds[0], 10);
	assert!(
		sent_early.iter().any(|s| matches!(s, Sent::Group { key: 5, frames: 1, .. })),
		"unordered Past::serve must deliver cached group 5 without blocking on missing group 4: {sent_early:?}"
	);
	assert!(fetches(&mut net).is_empty(), "must share existing upstream fetch for group 4");

	// Now upstream delivers group 4 -> both TrackReader and Past::serve complete!
	let fetch = asked[0].0;
	net.take(0, Op::Resolve { fetch, start: Some(4), end: Some(5), largest: Some(6) });
	net.take(0, Op::Bring { fetch, key: 4, prev: Prev::Group(3), state: WHOLE, frames: 1, len: 40 });
	net.take(0, Op::FinishFetch { fetch, is_failed: false });
	assert!(fetches(&mut net).is_empty());

	let got_rest = drain(&mut net, 2);
	assert_eq!(got_rest, [Got::Group { key: 4, frames: 1, state: WHOLE }, Got::Finished]);
	let sent_rest = next_all(&mut net.worlds[0], 10);
	assert!(sent_rest.iter().any(|s| matches!(s, Sent::Group { key: 4, frames: 1, .. })), "{sent_rest:?}");
	assert_eq!(sent_rest.last(), Some(&Sent::Done));

	net.take(0, Op::Unserve { sub: 10 });
	net.close();
}

/// Requirement 2: Partial group 5 streams frame 0 immediately while groups 8 and 7 arrive out of order
/// and complete ahead of group 5 (both `TrackReader` and unordered `Past::serve`), and late joiners
/// share uncovered keys 5 and 6 with zero duplicate upstream requests.
#[test]
fn partial_group_5_streams_frame_0_while_ooo_8_and_7_complete() {
	let (mut net, _up) = warm_relay(9);
	net.take(0, Op::Read { reader: 2, want: ending(Join::Key(5), Stop::BeforeKey(9)) });
	assert_eq!(poll_all(&mut net.worlds[0], 2), []);

	let asked = fetches(&mut net);
	assert_eq!(asked.len(), 1);
	let fetch = asked[0].0;
	assert_eq!(asked[0].1, Span { from: Start::Key(5), end: End::Before(9), order: Order::Ascending });

	// Upstream opens group 5 and sends only frame 0.
	net.take(0, Op::Resolve { fetch, start: Some(5), end: Some(9), largest: Some(9) });
	net.take(0, Op::PullOpen { fetch, key: 5, prev: Prev::Group(4), frame_start: 0 });
	net.take(0, Op::PullFrame { fetch, key: 5, index: 0, len: 40 });
	assert!(fetches(&mut net).is_empty());

	// Reader 2 immediately receives group 5 open + frame 0 BEFORE group 5 completes!
	let step1 = poll_all(&mut net.worlds[0], 2);
	assert_eq!(step1, [Got::PullOpen { key: 5, frame: 0 }, Got::Frame { key: 5, index: 0 }]);

	// While group 5 is still open, groups 8 and 7 arrive out of order and complete ahead of 5!
	net.take(0, Op::PullOpen { fetch, key: 8, prev: Prev::Group(7), frame_start: 0 });
	net.take(0, Op::PullFrame { fetch, key: 8, index: 0, len: 40 });
	net.take(0, Op::PullFrame { fetch, key: 8, index: 1, len: 40 });
	net.take(0, Op::PullEnd { fetch, key: 8, state: WHOLE });
	net.take(0, Op::PullOpen { fetch, key: 7, prev: Prev::Group(6), frame_start: 0 });
	net.take(0, Op::PullFrame { fetch, key: 7, index: 0, len: 40 });
	net.take(0, Op::PullEnd { fetch, key: 7, state: WHOLE });
	assert!(fetches(&mut net).is_empty());

	let step2 = poll_all(&mut net.worlds[0], 2);
	assert!(step2.contains(&Got::End { key: 8, frames: 2, state: WHOLE }), "{step2:?}");
	assert!(step2.contains(&Got::End { key: 7, frames: 1, state: WHOLE }), "{step2:?}");
	assert!(!step2.iter().any(|g| matches!(g, Got::End { key: 5, .. })), "group 5 still open: {step2:?}");

	// Late reader 3 joins [5, 9) while group 5 is still open and group 6 hasn't arrived:
	// gets cached 7 and 8, shares in-flight 5 (receiving frame 0 immediately), and triggers ZERO duplicate upstream fetches!
	net.take(0, Op::Read { reader: 3, want: ending(Join::Key(5), Stop::BeforeKey(9)) });
	let late1 = poll_all(&mut net.worlds[0], 3);
	assert!(fetches(&mut net).is_empty(), "late joiner must not duplicate upstream fetch for 5 or 6");
	assert!(late1.contains(&Got::PullOpen { key: 5, frame: 0 }), "{late1:?}");
	assert!(late1.contains(&Got::Frame { key: 5, index: 0 }), "{late1:?}");
	assert!(late1.contains(&Got::Group { key: 7, frames: 1, state: WHOLE }), "{late1:?}");
	assert!(late1.contains(&Got::Group { key: 8, frames: 2, state: WHOLE }), "{late1:?}");

	// Group 6 arrives and group 5 finishes -> both readers finish all 4 groups cleanly!
	net.take(0, Op::PullOpen { fetch, key: 6, prev: Prev::Group(5), frame_start: 0 });
	net.take(0, Op::PullFrame { fetch, key: 6, index: 0, len: 40 });
	net.take(0, Op::PullEnd { fetch, key: 6, state: WHOLE });
	net.take(0, Op::PullFrame { fetch, key: 5, index: 1, len: 40 });
	net.take(0, Op::PullEnd { fetch, key: 5, state: WHOLE });
	net.take(0, Op::FinishFetch { fetch, is_failed: false });
	assert!(fetches(&mut net).is_empty());

	for reader in [2, 3] {
		let rest = poll_all(&mut net.worlds[0], reader);
		assert!(rest.contains(&Got::Frame { key: 5, index: 1 }), "reader {reader}: {rest:?}");
		assert!(rest.contains(&Got::End { key: 5, frames: 2, state: WHOLE }), "reader {reader}: {rest:?}");
		assert!(rest.contains(&Got::End { key: 6, frames: 1, state: WHOLE }), "reader {reader}: {rest:?}");
		assert_eq!(rest.last(), Some(&Got::Finished), "reader {reader}: {rest:?}");
	}
	assert_eq!(net.cached(0), [(5, 2, WHOLE), (6, 1, WHOLE), (7, 1, WHOLE), (8, 2, WHOLE)]);
	net.close();
}

/// Requirement 3: Second reader joining mid-group shares the in-flight pulled group (reading buffered 0..k
/// then streaming k..N live) with zero duplicate upstream requests, including across unordered `Past::serve`.
#[test]
fn mid_group_late_joiner_shares_inflight_pulled_group() {
	let (mut net, _up) = warm_relay(6);
	net.take(0, Op::Read { reader: 2, want: ending(Join::Key(5), Stop::Key(5)) });
	assert_eq!(poll_all(&mut net.worlds[0], 2), []);
	let asked = fetches(&mut net);
	assert_eq!(asked.len(), 1);
	let fetch = asked[0].0;

	net.take(0, Op::Resolve { fetch, start: Some(5), end: Some(6), largest: Some(6) });
	net.take(0, Op::PullOpen { fetch, key: 5, prev: Prev::Group(4), frame_start: 0 });
	for index in 0..3 {
		net.take(0, Op::PullFrame { fetch, key: 5, index, len: 40 });
	}
	assert!(fetches(&mut net).is_empty());

	// Reader 2 drains 0..3.
	let r2_first = poll_all(&mut net.worlds[0], 2);
	assert_eq!(
		r2_first,
		[
			Got::PullOpen { key: 5, frame: 0 },
			Got::Frame { key: 5, index: 0 },
			Got::Frame { key: 5, index: 1 },
			Got::Frame { key: 5, index: 2 },
		]
	);

	// Reader 3 and an unordered served peer both join mid-group -> ZERO duplicate upstream fetches!
	net.take(0, Op::Read { reader: 3, want: ending(Join::Key(5), Stop::Key(5)) });
	let r3_first = poll_all(&mut net.worlds[0], 3);
	assert_eq!(r3_first, r2_first);

	let Reply::Peer(down) = net.take(0, Op::Connect) else { unreachable!() };
	let span = Span { from: Start::Key(5), end: End::Before(6), order: Order::Ascending };
	net.take(0, Op::ServeFetch { sub: 10, peer: down, span, priority: 0 });
	let s_first = next_all(&mut net.worlds[0], 10);
	assert!(s_first.contains(&Sent::PullOpen { key: 5, prev: Prev::Group(4), first: 0 }), "{s_first:?}");
	for index in 0..3 {
		assert!(s_first.contains(&Sent::PullFrame { key: 5, index, len: 40 }), "{s_first:?}");
	}
	assert!(fetches(&mut net).is_empty(), "zero duplicate upstream requests");

	// Upstream streams frames 3, 4 and completes -> all three consumers finish seamlessly and cache seals intact.
	for index in 3..5 {
		net.take(0, Op::PullFrame { fetch, key: 5, index, len: 40 });
	}
	net.take(0, Op::PullEnd { fetch, key: 5, state: WHOLE });
	net.take(0, Op::FinishFetch { fetch, is_failed: false });
	assert!(fetches(&mut net).is_empty());

	for reader in [2, 3] {
		let rest = poll_all(&mut net.worlds[0], reader);
		assert_eq!(
			rest,
			[
				Got::Frame { key: 5, index: 3 },
				Got::Frame { key: 5, index: 4 },
				Got::End { key: 5, frames: 5, state: WHOLE },
				Got::Finished,
			]
		);
	}
	let s_rest = next_all(&mut net.worlds[0], 10);
	assert_eq!(
		s_rest,
		[
			Sent::PullFrame { key: 5, index: 3, len: 40 },
			Sent::PullFrame { key: 5, index: 4, len: 40 },
			Sent::PullEnd { key: 5, state: WHOLE },
			Sent::Done,
		]
	);
	assert_eq!(net.cached(0), [(5, 5, WHOLE)]);
	net.take(0, Op::Unserve { sub: 10 });
	net.close();
}

/// Requirement 4: A slow single reader replaying a pulled group exceeding the in-flight window (including > 32 MiB
/// default window outside Miri) completes without `Lost`/`Evicted` via upstream backpressure, while a stalled reader
/// on a shared lane sheds without starving healthy readers.
#[test]
fn backpressure_slow_reader_and_shared_lane_front_shedding() {
	// Part A: single slow reader > pull window.
	let cases: &[(u64, u32, u32, u64, u32)] = if cfg!(miri) {
		&[(2048, 256, 1024, 16, 256)]
	} else {
		&[
			(2048, 256, 1024, 16, 256),
			// Real default 32 MiB window exceeded by 40 MiB (10 x 4 MiB frames).
			(32 * 1024 * 1024, 1024, 65_536, 10, 4 * 1024 * 1024),
		]
	};

	for &(window, slab_blocks, slab_block_bytes, total_frames, frame_len) in cases {
		let mut world = World::with_window(1, BIG, Some(5000), None, window, slab_blocks, slab_block_bytes);
		let Reply::Peer(peer) = world.take(Op::Connect) else { unreachable!() };
		world.take(Op::Announce { peer, node: 40, cost: 1 });
		world.take(Op::Read { reader: 1, want: want(Join::Latest) });
		assert!(matches!(world.take(Op::Action), Reply::Action(Some(_))));
		world.take(Op::Opened { source: 0, live_key: Some(6), max_age: None, has_ended: false });
		let _ = poll_all(&mut world, 1);

		world.take(Op::Read { reader: 2, want: ending(Join::Key(5), Stop::Key(5)) });
		let _ = poll_all(&mut world, 2);
		let told = take_fetches(&mut world);
		let fetch = match told.as_slice() {
			[(Fetch::Open { fetch, .. }, _)] => *fetch,
			other => panic!("expected Open fetch: {other:?}"),
		};

		world.take(Op::Resolve { fetch, start: Some(5), end: Some(6), largest: Some(6) });
		world.take(Op::PullOpen { fetch, key: 5, prev: Prev::Group(4), frame_start: 0 });
		let _ = take_fetches(&mut world);
		assert_eq!(poll_all(&mut world, 2), [Got::PullOpen { key: 5, frame: 0 }]);

		let mut sent = 0u64;
		let mut read = 0u64;
		let mut saw_pause = false;
		let mut saw_resume = false;
		while sent < total_frames {
			if world.take(Op::IsPullPaused { fetch }) == Reply::Pause(bridge_cases::Pause::None) {
				assert_eq!(world.take(Op::PullFrame { fetch, key: 5, index: sent, len: frame_len }), Reply::Done);
				sent += 1;
				for (act, _) in take_fetches(&mut world) {
					if act == (Fetch::Pause { fetch, pause: bridge_cases::Pause::All }) {
						saw_pause = true;
					} else if act == (Fetch::Pause { fetch, pause: bridge_cases::Pause::None }) {
						saw_resume = true;
					}
				}
			} else {
				let got = poll_all(&mut world, 2);
				assert!(!got.is_empty(), "paused without readable frames");
				for ev in got {
					match ev {
						Got::Frame { key: 5, index } => {
							assert_eq!(index, read);
							read += 1;
						}
						other => panic!("slow single reader must not be evicted: {other:?}"),
					}
				}
				for (act, _) in take_fetches(&mut world) {
					if act == (Fetch::Pause { fetch, pause: bridge_cases::Pause::None }) {
						saw_resume = true;
					}
				}
			}
		}

		world.take(Op::PullEnd { fetch, key: 5, state: WHOLE });
		world.take(Op::FinishFetch { fetch, is_failed: false });
		let _ = take_fetches(&mut world);
		let rest = poll_all(&mut world, 2);
		for ev in &rest {
			if let Got::Frame { key: 5, index } = *ev {
				assert_eq!(index, read);
				read += 1;
			}
		}
		assert_eq!(read, total_frames);
		assert!(rest.contains(&Got::End { key: 5, frames: total_frames, state: WHOLE }), "{rest:?}");
		assert_eq!(rest.last(), Some(&Got::Finished));
		assert!(saw_pause, "expected backpressure pause");
		assert!(saw_resume, "expected backpressure resume");
		assert_eq!(world.take(Op::Cached { from: 0 }), Reply::Cached(None), "drained front frames must not pollute cache");
		assert!(world.close());
	}

	// Part B: shared lane where reader 3 stalls while healthy reader 2 keeps draining -> sheds without starving 2.
	let mut world = World::with_window(1, BIG, Some(5000), None, 1024, 512, 1024);
	let Reply::Peer(peer) = world.take(Op::Connect) else { unreachable!() };
	world.take(Op::Announce { peer, node: 40, cost: 1 });
	world.take(Op::Read { reader: 1, want: want(Join::Latest) });
	assert!(matches!(world.take(Op::Action), Reply::Action(Some(_))));
	world.take(Op::Opened { source: 0, live_key: Some(6), max_age: None, has_ended: false });
	let _ = poll_all(&mut world, 1);

	world.take(Op::Read { reader: 2, want: ending(Join::Key(5), Stop::Key(5)) });
	world.take(Op::Read { reader: 3, want: ending(Join::Key(5), Stop::Key(5)) });
	let _ = poll_all(&mut world, 2);
	let _ = poll_all(&mut world, 3);
	let told = take_fetches(&mut world);
	assert_eq!(told.len(), 1);
	let Fetch::Open { fetch, .. } = told[0].0 else { panic!("{told:?}") };

	world.take(Op::Resolve { fetch, start: Some(5), end: Some(6), largest: Some(6) });
	world.take(Op::PullOpen { fetch, key: 5, prev: Prev::Group(4), frame_start: 0 });
	let _ = take_fetches(&mut world);
	assert_eq!(poll_all(&mut world, 2), [Got::PullOpen { key: 5, frame: 0 }]);
	assert_eq!(poll_all(&mut world, 3), [Got::PullOpen { key: 5, frame: 0 }]);

	let mut healthy_frames = 0u64;
	for index in 0..12u64 {
		assert_eq!(world.take(Op::PullFrame { fetch, key: 5, index, len: 256 }), Reply::Done);
		let _ = take_fetches(&mut world);
		let got = poll_all(&mut world, 2);
		assert_eq!(got, [Got::Frame { key: 5, index: healthy_frames }]);
		healthy_frames += 1;
		let _ = take_fetches(&mut world);
		assert_eq!(
			world.take(Op::IsPullPaused { fetch }),
			Reply::Pause(bridge_cases::Pause::None),
			"stalled peer must not starve healthy peer"
		);
	}
	world.take(Op::PullEnd { fetch, key: 5, state: WHOLE });
	world.take(Op::FinishFetch { fetch, is_failed: false });
	let _ = take_fetches(&mut world);

	let r2_end = poll_all(&mut world, 2);
	assert_eq!(r2_end, [Got::End { key: 5, frames: 12, state: WHOLE }, Got::Finished]);
	let r3_end = poll_all(&mut world, 3);
	assert!(r3_end.contains(&Got::Lost { key: 5 }), "stalled reader must observe Lost/Evicted: {r3_end:?}");
	assert_eq!(world.take(Op::Cached { from: 0 }), Reply::Cached(None));
	assert!(world.close());
}

/// Requirement 5: Mid-group upstream session loss after frame `k` resumes on the next route at
/// `Position(key, k)` and finishes without truncation or duplicate frames.
#[test]
fn mid_group_upstream_loss_resumes_at_position() {
	let mut net = Net::new(&[BIG]);
	net.take(0, Op::Unpublish);
	let p1 = neighbour(&mut net, 1);
	let p2 = neighbour(&mut net, 5);
	net.take(0, Op::Read { reader: 1, want: want(Join::Latest) });
	let cs = calls(&mut net);
	assert_eq!(cs[0].1, Some(p1));
	opened(&mut net, cs[0].0, Some(7));
	let _ = drain(&mut net, 1);

	net.take(0, Op::Read { reader: 2, want: ending(Join::Key(5), Stop::Key(6)) });
	assert_eq!(poll_all(&mut net.worlds[0], 2), []);
	let told1 = take_fetches(&mut net.worlds[0]);
	assert_eq!(
		told1,
		[(
			Fetch::Open {
				fetch: 0,
				span: Span { from: Start::Key(5), end: End::Before(7), order: Order::Ascending },
				is_probe: false,
				priority: 0,
			},
			To::Peer(p1),
		)]
	);

	// Peer 1 sends frames 0, 1, 2 of group 5, and reader 2 consumes them.
	net.take(0, Op::Resolve { fetch: 0, start: Some(5), end: Some(7), largest: Some(7) });
	net.take(0, Op::PullOpen { fetch: 0, key: 5, prev: Prev::Group(4), frame_start: 0 });
	for index in 0..3 {
		net.take(0, Op::PullFrame { fetch: 0, key: 5, index, len: 40 });
	}
	let _ = take_fetches(&mut net.worlds[0]);
	assert_eq!(
		poll_all(&mut net.worlds[0], 2),
		[
			Got::PullOpen { key: 5, frame: 0 },
			Got::Frame { key: 5, index: 0 },
			Got::Frame { key: 5, index: 1 },
			Got::Frame { key: 5, index: 2 },
		]
	);

	// Peer 1 session drops mid-group!
	net.take(0, Op::Leave { peer: p1 });
	net.take(0, Op::PullDisconnected { fetch: 0 });
	let told2 = take_fetches(&mut net.worlds[0]);
	assert_eq!(
		told2,
		[(
			Fetch::Open {
				fetch: 0,
				span: Span {
					from: Start::Position { key: 5, frame: 3 },
					end: End::Before(7),
					order: Order::Ascending,
				},
				is_probe: false,
				priority: 0,
			},
			To::Peer(p2),
		)]
	);

	// Peer 2 resumes at Position(5, 3) (even testing overlap from frame 2) and delivers 3, 4 + group 6.
	net.take(0, Op::Resolve { fetch: 0, start: Some(5), end: Some(7), largest: Some(7) });
	net.take(0, Op::PullOpen { fetch: 0, key: 5, prev: Prev::Group(4), frame_start: 2 });
	for index in 2..5 {
		net.take(0, Op::PullFrame { fetch: 0, key: 5, index, len: 40 });
	}
	net.take(0, Op::PullEnd { fetch: 0, key: 5, state: WHOLE });
	net.take(0, Op::PullOpen { fetch: 0, key: 6, prev: Prev::Group(5), frame_start: 0 });
	net.take(0, Op::PullFrame { fetch: 0, key: 6, index: 0, len: 40 });
	net.take(0, Op::PullEnd { fetch: 0, key: 6, state: WHOLE });
	net.take(0, Op::FinishFetch { fetch: 0, is_failed: false });
	let _ = take_fetches(&mut net.worlds[0]);

	let rest = poll_all(&mut net.worlds[0], 2);
	assert_eq!(
		rest,
		[
			Got::Frame { key: 5, index: 3 },
			Got::Frame { key: 5, index: 4 },
			Got::End { key: 5, frames: 5, state: WHOLE },
			Got::PullOpen { key: 6, frame: 0 },
			Got::Frame { key: 6, index: 0 },
			Got::End { key: 6, frames: 1, state: WHOLE },
			Got::Finished,
		]
	);
	assert_eq!(net.cached(0), [(5, 5, WHOLE), (6, 1, WHOLE)]);
	net.close();
}

/// Requirement 6:
/// - Bounded `End = Latest` and `End = Key(K)` stream an open live group directly to `GROUP_END` (not `Incomplete`).
/// - Future `End = Time(T)` waits live until `T`.
/// - Cold-relay bounded backfills clamp to `End::Before(min(cap, live_key))` via `SUBSCRIBE_OK` / `Mode::Info` probe.
/// - `Max Delay` never expires historical groups strictly below the live threshold (`G` for open-ended `Position(G, k)`
///   failover, otherwise live edge at join) or snapshot-bounded (`End = Latest | BeforeLatest`) pulls, while expiring
///   stale live/reconnect backlog at or above the threshold.
#[test]
fn bounded_open_live_group_future_time_cold_backfill_and_max_delay() {
	// A. Bounded End = Latest streams open live group directly to Complete (never truncated snapshot).
	{
		let (mut net, _up) = warm_relay(5);
		net.take(0, Op::Open { source: 0, key: 5, prev: Prev::Group(4), first: 0 });
		net.take(0, Op::Frame { source: 0, key: 5, index: 0, len: 40 });
		let _ = drain(&mut net, 1);

		let mut w = ending(Join::Key(5), Stop::Latest);
		w.max_delay = Some(50); // snapshot-bounded: max_delay must NOT expire open live group 5!
		net.take(0, Op::Read { reader: 2, want: w });
		assert_eq!(poll_all(&mut net.worlds[0], 2), [Got::Open { key: 5, frame: 0 }, Got::Frame { key: 5, index: 0 }]);

		// Advance past 50ms and open group 6 (superseding 5) -> snapshot reader STILL must NOT expire group 5!
		net.take(0, Op::Open { source: 0, key: 6, prev: Prev::Group(5), first: 0 });
		net.take(0, Op::Frame { source: 0, key: 6, index: 0, len: 40 });
		net.take(0, Op::Advance(500));
		net.take(0, Op::Frame { source: 0, key: 5, index: 1, len: 40 });
		net.take(0, Op::EndGroup { source: 0, key: 5, finish: net::COMPLETE });

		let rest = poll_all(&mut net.worlds[0], 2);
		assert_eq!(
			rest,
			[
				Got::Frame { key: 5, index: 1 },
				Got::End { key: 5, frames: 2, state: WHOLE },
				Got::Finished,
			]
		);
		net.close();
	}

	// B. Bounded End = Key(7) streams a still-open group 5 below boundary (live edge = 6) directly from LiveTrack,
	//    and future End = Time(20) waits live until group 20 arrives!
	{
		let (mut net, _up) = warm_relay(5);
		net.take(0, Op::Open { source: 0, key: 5, prev: Prev::First, first: 0 });
		net.take(0, Op::Frame { source: 0, key: 5, index: 0, len: 40 });
		// Move live edge to 6 while group 5 is STILL OPEN!
		net.take(0, Op::Open { source: 0, key: 6, prev: Prev::Group(5), first: 0 });
		net.take(0, Op::Frame { source: 0, key: 6, index: 0, len: 40 });
		net.take(0, Op::EndGroup { source: 0, key: 6, finish: net::COMPLETE });
		let _ = drain(&mut net, 1);

		net.take(0, Op::Read { reader: 2, want: ending(Join::Key(5), Stop::Key(7)) });
		net.take(0, Op::Read { reader: 3, want: ending(Join::Key(5), Stop::Time(20)) });
		let g2 = poll_all(&mut net.worlds[0], 2);
		assert!(g2.contains(&Got::Open { key: 5, frame: 0 }), "group 5 below boundary must stream live: {g2:?}");
		assert!(g2.contains(&Got::Open { key: 6, frame: 0 }), "{g2:?}");
		let g3_early = poll_all(&mut net.worlds[0], 3);
		assert!(g3_early.contains(&Got::Open { key: 5, frame: 0 }), "{g3_early:?}");
		assert!(!g3_early.contains(&Got::Finished), "future Time(20) must wait live: {g3_early:?}");
		assert!(fetches(&mut net).is_empty(), "open group 5 must not trigger upstream fetch");

		// Finish group 5 live, then publish 7, 15, 20, 25.
		net.take(0, Op::Frame { source: 0, key: 5, index: 1, len: 40 });
		net.take(0, Op::EndGroup { source: 0, key: 5, finish: net::COMPLETE });
		for (key, prev) in [(7, 6), (15, 7), (20, 15), (25, 20)] {
			net.take(0, Op::Open { source: 0, key, prev: Prev::Group(prev), first: 0 });
			net.take(0, Op::Frame { source: 0, key, index: 0, len: 40 });
			net.take(0, Op::EndGroup { source: 0, key, finish: net::COMPLETE });
		}

		let g2_rest = poll_all(&mut net.worlds[0], 2);
		assert!(g2_rest.contains(&Got::End { key: 5, frames: 2, state: WHOLE }), "{g2_rest:?}");
		assert!(g2_rest.contains(&Got::End { key: 7, frames: 1, state: WHOLE }), "{g2_rest:?}");
		assert_eq!(g2_rest.last(), Some(&Got::Finished));

		let g3_rest = poll_all(&mut net.worlds[0], 3);
		assert!(g3_rest.contains(&Got::End { key: 20, frames: 1, state: WHOLE }), "future Time(20) waits live: {g3_rest:?}");
		assert!(!g3_rest.iter().any(|it| matches!(it, Got::Open { key: 25, .. } | Got::Group { key: 25, .. })), "must stop after Time(20): {g3_rest:?}");
		assert_eq!(g3_rest.last(), Some(&Got::Finished));
		net.close();
	}

	// C. Cold-relay bounded backfills clamp upstream bound to End::Before(min(cap, live_key)).
	{
		let mut net = Net::new(&[BIG]);
		net.take(0, Op::Unpublish);
		let _up = neighbour(&mut net, 1);

		// TrackReader on cold relay with End::Key(100) waits for live SUBSCRIBE_OK before sending backfill.
		net.take(0, Op::Read { reader: 2, want: ending(Join::Oldest, Stop::Key(100)) });
		let cs = calls(&mut net);
		assert_eq!(cs.len(), 1);
		assert_eq!(poll_all(&mut net.worlds[0], 2), []);
		assert!(fetches(&mut net).is_empty(), "cold bounded TrackReader must wait for live_key");

		opened(&mut net, cs[0].0, Some(5));
		assert_eq!(poll_all(&mut net.worlds[0], 2), []);
		let asked = fetches(&mut net);
		assert_eq!(
			asked,
			[(0, Span { from: Start::Key(0), end: End::Before(5), order: Order::Ascending })],
			"must clamp cold backfill to min(cap=101, live_key=5)"
		);
		net.close();

		// Cold TrackReader with NO key bound (End::None) sends End::BeforeLatest early without waiting!
		let mut net = Net::new(&[BIG]);
		net.take(0, Op::Unpublish);
		let _up = neighbour(&mut net, 1);
		net.take(0, Op::Read { reader: 2, want: want(Join::Oldest) });
		let _ = calls(&mut net);
		assert_eq!(poll_all(&mut net.worlds[0], 2), []);
		assert_eq!(
			fetches(&mut net),
			[(0, Span { from: Start::Key(0), end: End::BeforeLatest, order: Order::Ascending })],
			"unbounded cold backfill uses End::BeforeLatest"
		);
		net.close();

		// Wire-internal Mode::Info (`Past::locate`) sends `is_probe: true`, resolves span from `Largest Key`, and finishes with zero groups!
		let mut net = Net::new(&[BIG]);
		net.take(0, Op::Unpublish);
		let _up = neighbour(&mut net, 1);
		let Reply::Peer(down) = net.take(0, Op::Connect) else { unreachable!() };
		let span = Span { from: Start::Time(2), end: End::Before(100), order: Order::Ascending };
		net.take(0, Op::Locate { sub: 10, peer: down, span, priority: 0 });
		assert_eq!(next_all(&mut net.worlds[0], 10), []);
		let told = take_fetches(&mut net.worlds[0]);
		assert!(
			matches!(told.as_slice(), [(Fetch::Open { fetch: 0, is_probe: true, .. }, _)]),
			"Mode::Info probe must set is_probe = true: {told:?}"
		);
		net.take(0, Op::Resolve { fetch: 0, start: Some(2), end: Some(6), largest: Some(5) });
		net.take(0, Op::FinishFetch { fetch: 0, is_failed: false });
		let _ = take_fetches(&mut net.worlds[0]);
		let sent = next_all(&mut net.worlds[0], 10);
		assert!(
			matches!(sent.as_slice(), [Sent::Resolved { start: Some(2), end: Some(6), .. }, Sent::Done]),
			"Mode::Info emits Resolved + Done with zero groups: {sent:?}"
		);
		net.take(0, Op::Unserve { sub: 10 });
		net.close();
	}

	// D. Max Delay threshold distinction:
	//    - Historical `Join::Key(3), Stop::Never, max_delay: 50` at live edge 5 -> threshold is 5:
	//      open historical group 3 (< 5) NEVER expires, while live group 5 (>= 5) DOES expire!
	//    - Open-ended failover `Join::Position { group: 3, frame: 0 }, Stop::Never, max_delay: 50` at live edge 5 ->
	//      threshold is G = 3: stale reconnect backlog group 3 (>= 3) DOES expire!
	{
		let (mut net, _up) = warm_relay(3);
		// Open group 3 and keep it open while live edge advances to 5.
		net.take(0, Op::Open { source: 0, key: 3, prev: Prev::Group(2), first: 0 });
		net.take(0, Op::Frame { source: 0, key: 3, index: 0, len: 40 });
		net.take(0, Op::Open { source: 0, key: 4, prev: Prev::Group(3), first: 0 });
		net.take(0, Op::Frame { source: 0, key: 4, index: 0, len: 40 });
		net.take(0, Op::EndGroup { source: 0, key: 4, finish: net::COMPLETE });
		net.take(0, Op::Open { source: 0, key: 5, prev: Prev::Group(4), first: 0 });
		net.take(0, Op::Frame { source: 0, key: 5, index: 0, len: 40 });
		let _ = drain(&mut net, 1);

		let mut hist = want(Join::Key(3));
		hist.max_delay = Some(50);
		let mut failover = want(Join::Position { group: 3, frame: 0 });
		failover.max_delay = Some(50);

		net.take(0, Op::Read { reader: 2, want: hist });
		net.take(0, Op::Read { reader: 3, want: failover });
		// Drain initial opens + frame 0 (group 3 & 5 open live).
		let h1 = poll_all(&mut net.worlds[0], 2);
		let f1 = poll_all(&mut net.worlds[0], 3);
		assert!(h1.contains(&Got::Open { key: 3, frame: 0 }), "{h1:?}");
		assert!(h1.contains(&Got::Open { key: 5, frame: 0 }), "{h1:?}");
		assert!(f1.contains(&Got::Open { key: 3, frame: 0 }), "{f1:?}");

		// Supersede group 5 by opening group 6 and advance clock 500ms (> max_delay 50ms)!
		net.take(0, Op::Open { source: 0, key: 6, prev: Prev::Group(5), first: 0 });
		net.take(0, Op::Frame { source: 0, key: 6, index: 0, len: 40 });
		net.take(0, Op::Advance(500));
		net.take(0, Op::Frame { source: 0, key: 3, index: 1, len: 40 });
		net.take(0, Op::EndGroup { source: 0, key: 3, finish: net::COMPLETE });
		net.take(0, Op::Frame { source: 0, key: 5, index: 1, len: 40 });
		net.take(0, Op::EndGroup { source: 0, key: 5, finish: net::COMPLETE });

		let h2 = poll_all(&mut net.worlds[0], 2);
		let f2 = poll_all(&mut net.worlds[0], 3);
		// Historical reader (threshold = 5): group 3 MUST complete intact, while live group 5 expires!
		assert!(
			h2.contains(&Got::End { key: 3, frames: 2, state: WHOLE }),
			"historical group 3 below live threshold 5 must NOT expire: {h2:?}"
		);
		assert!(h2.contains(&Got::Lost { key: 5 }), "live group 5 at threshold 5 must expire: {h2:?}");
		// Failover reader (threshold = G = 3): reconnect backlog group 3 MUST expire!
		assert!(
			f2.contains(&Got::Lost { key: 3 }),
			"open-ended Position(3, 0) failover backlog at threshold 3 must expire: {f2:?}"
		);
		net.close();
	}
}

/// Requirement 7: Ordered `Past::serve_ordered` mode (for single-stream IETF `FETCH` replies) emits groups
/// strictly in requested order even when upstream delivers them out of order.
#[test]
fn ordered_past_emits_strictly_in_order_under_ooo_arrival() {
	for order in [Order::Ascending, Order::Descending] {
		let (mut net, _up) = warm_relay(10);
		let Reply::Peer(down) = net.take(0, Op::Connect) else { unreachable!() };
		let span = Span { from: Start::Key(1), end: End::Before(6), order };
		net.take(0, Op::ServeFetchOrdered { sub: 10, peer: down, span, priority: 0 });
		let _ = next_all(&mut net.worlds[0], 10);

		let asked = fetches(&mut net);
		assert_eq!(asked.len(), 1);
		let fetch = asked[0].0;

		net.take(0, Op::Resolve { fetch, start: Some(1), end: Some(6), largest: Some(10) });
		// Upstream arrives scrambled: 5, 3, 1, 4, 2!
		for key in [5, 3, 1, 4, 2] {
			let prev = if key == 1 { Prev::Group(0) } else { Prev::Group(key - 1) };
			net.take(0, Op::Bring { fetch, key, prev, state: WHOLE, frames: 1, len: 40 });
			let _ = take_fetches(&mut net.worlds[0]);
		}
		net.take(0, Op::FinishFetch { fetch, is_failed: false });
		let _ = take_fetches(&mut net.worlds[0]);

		let sent = next_all(&mut net.worlds[0], 10);
		let keys: Vec<u64> = sent
			.iter()
			.filter_map(|s| match s {
				Sent::Group { key, .. } => Some(*key),
				_ => None,
			})
			.collect();
		let expected = match order {
			Order::Ascending => vec![1, 2, 3, 4, 5],
			Order::Descending => vec![5, 4, 3, 2, 1],
		};
		assert_eq!(keys, expected, "ordered Past must strictly enforce {order:?}");
		assert_eq!(sent.last(), Some(&Sent::Done));
		net.take(0, Op::Unserve { sub: 10 });
		net.close();
	}
}

/// Requirement 8: `Permanent` drops mark empty gaps, retract open incomplete live groups, and cache as skipped,
/// while `Retryable` drops leave open streams alone and never poison cache or ledger as empty.
#[test]
fn permanent_vs_retryable_drop_semantics() {
	// A. Live Permanent vs Retryable drops.
	{
		let (mut net, _up) = warm_relay(2);
		net.take(0, Op::Open { source: 0, key: 2, prev: Prev::Group(1), first: 0 });
		net.take(0, Op::Frame { source: 0, key: 2, index: 0, len: 40 });
		assert_eq!(poll_all(&mut net.worlds[0], 1), [Got::Open { key: 2, frame: 0 }, Got::Frame { key: 2, index: 0 }]);

		// Retryable drop leaves open live group 2 intact!
		net.take(0, Op::Drop { source: 0, start: 2, end: 3 });
		net.take(0, Op::Frame { source: 0, key: 2, index: 1, len: 40 });
		assert_eq!(poll_all(&mut net.worlds[0], 1), [Got::Frame { key: 2, index: 1 }]);

		// Permanent drop [2, 4) retracts open incomplete group 2 and caches [2, 4) as skipped!
		net.take(0, Op::DropPermanent { source: 0, start: 2, end: 4 });
		let g1 = poll_all(&mut net.worlds[0], 1);
		assert!(g1.contains(&Got::Lost { key: 2 }), "open incomplete group 2 must be retracted: {g1:?}");

		// Subsequent reader asking [2, 4) gets answered from cache with ZERO upstream fetches!
		net.take(0, Op::Open { source: 0, key: 4, prev: Prev::Group(3), first: 0 });
		net.take(0, Op::Frame { source: 0, key: 4, index: 0, len: 40 });
		net.take(0, Op::EndGroup { source: 0, key: 4, finish: net::COMPLETE });
		let _ = drain(&mut net, 1);

		net.take(0, Op::Read { reader: 2, want: ending(Join::Key(2), Stop::Key(4)) });
		let g2 = poll_all(&mut net.worlds[0], 2);
		assert!(fetches(&mut net).is_empty(), "permanent drop [2, 4) must be cached as skipped");
		assert!(g2.contains(&Got::Open { key: 4, frame: 0 }) || g2.contains(&Got::Group { key: 4, frames: 1, state: WHOLE }));
		assert_eq!(g2.last(), Some(&Got::Finished));
		net.close();
	}

	// B. Pull Permanent (`Skipped`) vs Retryable (`Gone`) drops.
	{
		let (mut net, _up) = warm_relay(8);
		net.take(0, Op::Read { reader: 2, want: ending(Join::Key(2), Stop::BeforeKey(7)) });
		let _ = poll_all(&mut net.worlds[0], 2);
		let asked = fetches(&mut net);
		assert_eq!(asked.len(), 1);
		let fetch = asked[0].0;

		net.take(0, Op::Resolve { fetch, start: Some(2), end: Some(7), largest: Some(8) });
		net.take(0, Op::Skipped { fetch, start: 2, end: 4 }); // Permanent
		net.take(0, Op::Gone { fetch, start: 4, end: 7 }); // Retryable
		net.take(0, Op::FinishFetch { fetch, is_failed: false });
		let _ = take_fetches(&mut net.worlds[0]);

		let g2 = poll_all(&mut net.worlds[0], 2);
		assert!(g2.contains(&Got::Dropped { start: 4, end: 7 }), "{g2:?}");
		assert_eq!(g2.last(), Some(&Got::Finished));

		// Next reader asking [2, 7): [2, 4) is cached as empty (no fetch), ONLY [4, 7) is fetched again!
		net.take(0, Op::Read { reader: 3, want: ending(Join::Key(2), Stop::BeforeKey(7)) });
		let _ = poll_all(&mut net.worlds[0], 3);
		let asked2 = fetches(&mut net);
		assert_eq!(
			asked2,
			[(1, Span { from: Start::Key(4), end: End::Before(7), order: Order::Ascending })],
			"Permanent [2, 4) cached as empty, Retryable [4, 7) never poisons cache"
		);
		// Upstream now delivers groups 4..7 -> reader 3 gets them all!
		net.take(0, Op::Resolve { fetch: 1, start: Some(4), end: Some(7), largest: Some(8) });
		for key in 4..7 {
			net.take(0, Op::Bring { fetch: 1, key, prev: Prev::Group(key - 1), state: WHOLE, frames: 1, len: 40 });
		}
		net.take(0, Op::FinishFetch { fetch: 1, is_failed: false });
		let _ = take_fetches(&mut net.worlds[0]);

		let g3 = poll_all(&mut net.worlds[0], 3);
		for key in 4..7 {
			assert!(g3.contains(&Got::Group { key, frames: 1, state: WHOLE }), "key {key} in {g3:?}");
		}
		assert_eq!(g3.last(), Some(&Got::Finished));
		net.close();
	}
}

/// Regression tests covering review findings:
/// - `Past` stays active until all attached pull streams drain (#5/#16).
/// - Ordered `Past::serve_ordered` emits `Drop` for unsealed (`sealed: None`) pulled groups (#6/#17).
/// - `Start::Time(t)` inside a large group streams immediately from `Resolved.start` without deadlocking (#7).
/// - Later joiners do not inherit a stale `Largest Key` from an old key-bounded lane (#8).
/// - Truncated pulled streams continue seamlessly from `LiveTrack` (#10).
/// - Historical live cursors below `live_threshold` stay protected from `Line::open` `track.trim` (#11).
#[test]
fn review_regressions_streaming_edge_cases() {
	use bridge_cases::Cut;

	// A (#6/#17): Ordered `Past::serve_ordered` shares a lane where group 5 exceeds window (`sealed: None`) -> emits Drop!
	{
		let mut world = World::with_window(1, BIG, Some(5000), None, 1024, 256, 1024);
		let Reply::Peer(up) = world.take(Op::Connect) else { unreachable!() };
		let Reply::Peer(down) = world.take(Op::Connect) else { unreachable!() };
		world.take(Op::Announce { peer: up, node: 40, cost: 1 });
		world.take(Op::Read { reader: 1, want: want(Join::Latest) });
		let _ = world.take(Op::Action);
		world.take(Op::Opened { source: 0, live_key: Some(7), max_age: None, has_ended: false });
		let _ = poll_all(&mut world, 1);

		// Reader 2 streams [4, 7), ordered peer 10 pulls [4, 7) on the same lane.
		world.take(Op::Read { reader: 2, want: ending(Join::Key(4), Stop::BeforeKey(7)) });
		let _ = poll_all(&mut world, 2);
		let span = Span { from: Start::Key(4), end: End::Before(7), order: Order::Ascending };
		world.take(Op::ServeFetchOrdered { sub: 10, peer: down, span, priority: 0 });
		let _ = next_all(&mut world, 10);
		let told = take_fetches(&mut world);
		assert_eq!(told.len(), 1);
		let Fetch::Open { fetch, .. } = told[0].0 else { panic!("{told:?}") };

		world.take(Op::Resolve { fetch, start: Some(4), end: Some(7), largest: Some(7) });
		world.take(Op::PullOpen { fetch, key: 4, prev: Prev::Group(3), frame_start: 0 });
		world.take(Op::PullFrame { fetch, key: 4, index: 0, len: 32 });
		world.take(Op::PullEnd { fetch, key: 4, state: WHOLE });
		world.take(Op::PullOpen { fetch, key: 5, prev: Prev::Group(4), frame_start: 0 });
		let _ = take_fetches(&mut world);
		// Stream 10 x 256B frames on group 5 (> 1024B window) while reader 2 drains -> front-reclaimed, so sealed == None!
		for index in 0..10u64 {
			world.take(Op::PullFrame { fetch, key: 5, index, len: 256 });
			let _ = take_fetches(&mut world);
			let _ = poll_all(&mut world, 2);
			let _ = take_fetches(&mut world);
		}
		world.take(Op::PullEnd { fetch, key: 5, state: WHOLE });
		world.take(Op::PullOpen { fetch, key: 6, prev: Prev::Group(5), frame_start: 0 });
		world.take(Op::PullFrame { fetch, key: 6, index: 0, len: 32 });
		world.take(Op::PullEnd { fetch, key: 6, state: WHOLE });
		world.take(Op::FinishFetch { fetch, is_failed: false });
		let _ = take_fetches(&mut world);

		let r2 = poll_all(&mut world, 2);
		assert_eq!(r2.last(), Some(&Got::Finished));

		let s10 = next_all(&mut world, 10);
		assert!(s10.iter().any(|s| matches!(s, Sent::Group { key: 4, .. })), "{s10:?}");
		assert!(s10.contains(&Sent::Gone { start: 5, end: 6 }), "unsealed group 5 must emit Gone/Drop to ordered peer: {s10:?}");
		assert!(s10.iter().any(|s| matches!(s, Sent::Group { key: 6, .. })), "{s10:?}");
		assert_eq!(s10.last(), Some(&Sent::Done));
		world.take(Op::Unserve { sub: 10 });
		assert!(world.close());
	}

	// B (#7): `Start::Time(550)` inside a large group 500 (> window) streams frame 0 immediately without deadlocking!
	{
		let mut world = World::with_window(1, BIG, Some(5000), None, 1024, 256, 1024);
		let Reply::Peer(up) = world.take(Op::Connect) else { unreachable!() };
		world.take(Op::Announce { peer: up, node: 40, cost: 1 });
		world.take(Op::Read { reader: 1, want: want(Join::Latest) });
		let _ = world.take(Op::Action);
		world.take(Op::Opened { source: 0, live_key: Some(1000), max_age: None, has_ended: false });
		let _ = poll_all(&mut world, 1);

		world.take(Op::Read { reader: 2, want: ending(Join::Time(550), Stop::BeforeKey(600)) });
		let _ = poll_all(&mut world, 2);
		let told = take_fetches(&mut world);
		let Fetch::Open { fetch, .. } = told[0].0 else { panic!("{told:?}") };

		world.take(Op::Resolve { fetch, start: Some(500), end: Some(600), largest: Some(1000) });
		world.take(Op::PullOpen { fetch, key: 500, prev: Prev::Group(400), frame_start: 0 });
		let _ = take_fetches(&mut world);

		let mut frames_got = 0u64;
		for index in 0..10u64 {
			world.take(Op::PullFrame { fetch, key: 500, index, len: 256 });
			let _ = take_fetches(&mut world);
			for ev in poll_all(&mut world, 2) {
				if let Got::Frame { key: 500, index: got } = ev {
					assert_eq!(got, frames_got);
					frames_got += 1;
				}
			}
			let _ = take_fetches(&mut world);
			assert_eq!(world.take(Op::IsPullPaused { fetch }), Reply::Pause(bridge_cases::Pause::None));
		}
		assert_eq!(frames_got, 10, "Start::Time(550) must stream group 500 immediately before completion");
		world.take(Op::PullEnd { fetch, key: 500, state: WHOLE });
		world.take(Op::FinishFetch { fetch, is_failed: false });
		let _ = take_fetches(&mut world);
		let rest = poll_all(&mut world, 2);
		assert!(rest.contains(&Got::End { key: 500, frames: 10, state: WHOLE }), "{rest:?}");
		assert_eq!(rest.last(), Some(&Got::Finished));
		assert!(world.close());
	}

	// C (#8): Later joiner sharing an old key-bounded lane [0, 8) (resolved with largest=10) does NOT freeze at 11!
	{
		let mut net = Net::new(&[BIG]);
		net.take(0, Op::Unpublish);
		let _up = neighbour(&mut net, 1);
		let Reply::Peer(p1) = net.take(0, Op::Connect) else { unreachable!() };
		let Reply::Peer(p2) = net.take(0, Op::Connect) else { unreachable!() };

		net.take(0, Op::ServeFetch { sub: 10, peer: p1, span: Span { from: Start::Key(0), end: End::Before(8), order: Order::Ascending }, priority: 0 });
		let _ = next_all(&mut net.worlds[0], 10);
		let f0 = fetches(&mut net)[0].0;
		net.take(0, Op::Resolve { fetch: f0, start: Some(0), end: Some(8), largest: Some(10) });
		let _ = take_fetches(&mut net.worlds[0]);

		// Later, track has grown to 60; peer 2 asks [0, 100) while lane 0 is still open!
		net.take(0, Op::ServeFetch { sub: 11, peer: p2, span: Span { from: Start::Key(0), end: End::Before(100), order: Order::Ascending }, priority: 0 });
		let early = next_all(&mut net.worlds[0], 11);
		assert!(
			!early.iter().any(|s| matches!(s, Sent::Resolved { end: Some(11), .. })),
			"must not inherit stale largest=10 from key-bounded lane [0, 8): {early:?}"
		);
		let asked = fetches(&mut net);
		assert_eq!(asked.len(), 1);
		let f1 = asked[0].0;
		assert_eq!(asked[0].1, Span { from: Start::Key(8), end: End::Before(100), order: Order::Ascending });
		net.take(0, Op::Resolve { fetch: f1, start: Some(8), end: Some(61), largest: Some(60) });
		let _ = take_fetches(&mut net.worlds[0]);
		let resolved = next_all(&mut net.worlds[0], 11);
		assert!(
			resolved.iter().any(|s| matches!(s, Sent::Resolved { start: Some(0), end: Some(61), .. })),
			"must learn fresh live edge 61 from [8, 100): {resolved:?}"
		);
		net.take(0, Op::Unserve { sub: 10 });
		net.take(0, Op::Unserve { sub: 11 });
		net.close();
	}

	// D (#10): Truncated pulled stream for headless live group 9 seamlessly continues from LiveTrack at frame 6!
	{
		let (mut net, _up) = warm_relay(9);
		// Live track joins mid-group 9 at frame 4 with frames 4..8.
		net.take(0, Op::Open { source: 0, key: 9, prev: Prev::Group(8), first: 4 });
		for idx in 4..8 {
			net.take(0, Op::Frame { source: 0, key: 9, index: idx, len: 40 });
		}
		net.take(0, Op::EndGroup { source: 0, key: 9, finish: net::COMPLETE });

		net.take(0, Op::Read { reader: 2, want: ending(Join::Key(9), Stop::Key(9)) });
		let _ = poll_all(&mut net.worlds[0], 2);
		let asked = fetches(&mut net);
		assert_eq!(asked.len(), 1);
		let fetch = asked[0].0;

		// Upstream pull streams frames 0..6 and ends truncated.
		net.take(0, Op::Resolve { fetch, start: Some(9), end: Some(10), largest: Some(9) });
		net.take(0, Op::PullOpen { fetch, key: 9, prev: Prev::Group(8), frame_start: 0 });
		for idx in 0..6 {
			net.take(0, Op::PullFrame { fetch, key: 9, index: idx, len: 40 });
		}
		net.take(0, Op::PullEnd { fetch, key: 9, state: State::Incomplete(Cut::Truncated) });
		net.take(0, Op::FinishFetch { fetch, is_failed: false });
		let _ = take_fetches(&mut net.worlds[0]);

		let got = poll_all(&mut net.worlds[0], 2);
		assert!(got.contains(&Got::Open { key: 9, frame: 6 }), "must continue truncated pull on LiveTrack at frame 6: {got:?}");
		assert!(got.contains(&Got::Frame { key: 9, index: 6 }), "{got:?}");
		assert!(got.contains(&Got::Frame { key: 9, index: 7 }), "{got:?}");
		assert!(got.contains(&Got::End { key: 9, frames: 8, state: WHOLE }), "{got:?}");
		assert_eq!(got.last(), Some(&Got::Finished));
		net.close();
	}

	// E (#11): Historical open live group 3 read by `Join::Key(3), max_delay: 50ms` is NOT trimmed by `Line::open`!
	{
		let mut net = Net::new(&[BIG]);
		net.take(0, Op::Unpublish);
		let _up = neighbour(&mut net, 1);

		// Only reader 2 joins `Key(3), max_delay: 50ms` after live edge is at 5 with group 3 still open!
		let mut w = want(Join::Key(3));
		w.max_delay = Some(50);
		net.take(0, Op::Read { reader: 2, want: w });
		let cs = calls(&mut net);
		assert_eq!(cs.len(), 1);
		opened(&mut net, cs[0].0, Some(3));
		net.take(0, Op::Open { source: 0, key: 3, prev: Prev::Group(2), first: 0 });
		net.take(0, Op::Frame { source: 0, key: 3, index: 0, len: 40 });
		net.take(0, Op::Open { source: 0, key: 5, prev: Prev::Group(4), first: 0 });
		net.take(0, Op::Frame { source: 0, key: 5, index: 0, len: 40 });
		net.take(0, Op::EndGroup { source: 0, key: 5, finish: net::COMPLETE });

		// Reader 2 polls and attaches to open historical group 3 (below live edge 5) -> ask().max_delay becomes None!
		let g1 = poll_all(&mut net.worlds[0], 2);
		assert!(g1.contains(&Got::Open { key: 3, frame: 0 }), "{g1:?}");
		let _ = calls(&mut net);

		// Group 3 gets frame 1 and ends; clock advances 500ms (> 50ms max_delay) and group 6 opens as the sole open group!
		net.take(0, Op::Frame { source: 0, key: 3, index: 1, len: 40 });
		net.take(0, Op::EndGroup { source: 0, key: 3, finish: net::COMPLETE });
		net.take(0, Op::Advance(500));
		net.take(0, Op::Open { source: 0, key: 6, prev: Prev::Group(5), first: 0 });
		net.take(0, Op::Frame { source: 0, key: 6, index: 0, len: 40 });

		// Group 3 MUST NOT have been trimmed by `Line::open`; reader 2 gets frame 1 and Complete!
		let g2 = poll_all(&mut net.worlds[0], 2);
		assert!(g2.contains(&Got::Frame { key: 3, index: 1 }), "historical group 3 must not be trimmed: {g2:?}");
		assert!(g2.contains(&Got::End { key: 3, frames: 2, state: WHOLE }), "{g2:?}");
		net.close();
	}

	// F (#5/#16 & #14):
	// - `Past::poll` stays active (`Waiting`, not `Done`) after `FinishFetch` while pulled frames remain unread;
	// - A second fetch opening group 5 while reader 2 is still draining ended uncached group 5 never cuts reader 2's stream!
	{
		let mut world = World::with_window(1, BIG, Some(5000), None, 1024, 256, 1024);
		let Reply::Peer(up) = world.take(Op::Connect) else { unreachable!() };
		world.take(Op::Announce { peer: up, node: 40, cost: 1 });
		world.take(Op::Read { reader: 1, want: want(Join::Latest) });
		let _ = world.take(Op::Action);
		world.take(Op::Opened { source: 0, live_key: Some(8), max_age: None, has_ended: false });
		let _ = poll_all(&mut world, 1);

		// Reader 2 pulls [5, 7); group 5 exceeds window (front-reclaimed -> uncached) and ends with frame 9 unread.
		world.take(Op::Read { reader: 2, want: ending(Join::Key(5), Stop::BeforeKey(7)) });
		let _ = poll_all(&mut world, 2);
		let told = take_fetches(&mut world);
		let Fetch::Open { fetch: f0, .. } = told[0].0 else { panic!("{told:?}") };

		world.take(Op::Resolve { fetch: f0, start: Some(5), end: Some(7), largest: Some(8) });
		world.take(Op::PullOpen { fetch: f0, key: 5, prev: Prev::Group(4), frame_start: 0 });
		let _ = take_fetches(&mut world);
		assert_eq!(poll_all(&mut world, 2), [Got::PullOpen { key: 5, frame: 0 }]);

		// Stream 6 x 256B frames (> 1024B window) while reader 2 drains 0..5, leaving frame 5 buffered when group 5 & fetch 0 end!
		for index in 0..5u64 {
			world.take(Op::PullFrame { fetch: f0, key: 5, index, len: 256 });
			let _ = take_fetches(&mut world);
			assert_eq!(poll_all(&mut world, 2), [Got::Frame { key: 5, index }]);
			let _ = take_fetches(&mut world);
		}
		world.take(Op::PullFrame { fetch: f0, key: 5, index: 5, len: 256 });
		world.take(Op::PullEnd { fetch: f0, key: 5, state: WHOLE });
		world.take(Op::PullOpen { fetch: f0, key: 6, prev: Prev::Group(5), frame_start: 0 });
		world.take(Op::PullFrame { fetch: f0, key: 6, index: 0, len: 32 });
		world.take(Op::PullEnd { fetch: f0, key: 6, state: WHOLE });
		world.take(Op::FinishFetch { fetch: f0, is_failed: false });
		let _ = take_fetches(&mut world);

		// Group 5 is now ended & uncached, with frame 5 still unread by reader 2!
		// Now reader 3 opens a second fetch for [5, 6), and upstream opens group 5 on fetch 1.
		world.take(Op::Read { reader: 3, want: ending(Join::Key(5), Stop::BeforeKey(6)) });
		let _ = poll_all(&mut world, 3);
		let told2 = take_fetches(&mut world);
		assert_eq!(told2.len(), 1);
		let Fetch::Open { fetch: f1, .. } = told2[0].0 else { panic!("{told2:?}") };
		world.take(Op::Resolve { fetch: f1, start: Some(5), end: Some(6), largest: Some(8) });
		world.take(Op::PullOpen { fetch: f1, key: 5, prev: Prev::Group(4), frame_start: 0 });
		world.take(Op::PullFrame { fetch: f1, key: 5, index: 0, len: 32 });
		world.take(Op::PullEnd { fetch: f1, key: 5, state: WHOLE });
		world.take(Op::FinishFetch { fetch: f1, is_failed: false });
		let _ = take_fetches(&mut world);

		// Reader 2 MUST still drain frame 5 and Complete on group 5 (NOT Evicted/Lost!), plus group 6 and Finished!
		let r2_rest = poll_all(&mut world, 2);
		assert!(r2_rest.contains(&Got::Frame { key: 5, index: 5 }), "draining stream 5 must not be cut: {r2_rest:?}");
		assert!(r2_rest.contains(&Got::End { key: 5, frames: 6, state: WHOLE }), "{r2_rest:?}");
		assert!(r2_rest.contains(&Got::End { key: 6, frames: 1, state: WHOLE }), "{r2_rest:?}");
		assert_eq!(r2_rest.last(), Some(&Got::Finished));

		let r3 = poll_all(&mut world, 3);
		assert!(r3.contains(&Got::End { key: 5, frames: 1, state: WHOLE }), "{r3:?}");
		assert_eq!(r3.last(), Some(&Got::Finished));
		assert!(world.close());
	}

	// G (#9): Mid-group failover onto a whole-group (`Op::Bring`) route completes reader 2 with verified bytes & Complete!
	{
		let mut net = Net::new(&[BIG]);
		net.take(0, Op::Unpublish);
		let p1 = neighbour(&mut net, 1);
		let _p2 = neighbour(&mut net, 5);
		net.take(0, Op::Read { reader: 1, want: want(Join::Latest) });
		let cs = calls(&mut net);
		opened(&mut net, cs[0].0, Some(7));
		let _ = drain(&mut net, 1);

		net.take(0, Op::Read { reader: 2, want: ending(Join::Key(5), Stop::Key(5)) });
		let _ = poll_all(&mut net.worlds[0], 2);
		let _ = take_fetches(&mut net.worlds[0]);
		net.take(0, Op::Resolve { fetch: 0, start: Some(5), end: Some(6), largest: Some(7) });
		net.take(0, Op::PullOpen { fetch: 0, key: 5, prev: Prev::Group(4), frame_start: 0 });
		for index in 0..3 {
			net.take(0, Op::PullFrame { fetch: 0, key: 5, index, len: 40 });
		}
		let _ = take_fetches(&mut net.worlds[0]);
		assert_eq!(
			poll_all(&mut net.worlds[0], 2),
			[
				Got::PullOpen { key: 5, frame: 0 },
				Got::Frame { key: 5, index: 0 },
				Got::Frame { key: 5, index: 1 },
				Got::Frame { key: 5, index: 2 },
			]
		);

		// Peer 1 drops mid-group; peer 2 answers with whole-group `Bring` (5 frames, Complete)!
		net.take(0, Op::Leave { peer: p1 });
		net.take(0, Op::PullDisconnected { fetch: 0 });
		let _ = take_fetches(&mut net.worlds[0]);
		net.take(0, Op::Resolve { fetch: 0, start: Some(5), end: Some(6), largest: Some(7) });
		net.take(0, Op::Bring { fetch: 0, key: 5, prev: Prev::Group(4), state: WHOLE, frames: 5, len: 40 });
		net.take(0, Op::FinishFetch { fetch: 0, is_failed: false });
		let _ = take_fetches(&mut net.worlds[0]);

		let rest = poll_all(&mut net.worlds[0], 2);
		assert_eq!(
			rest,
			[
				Got::Frame { key: 5, index: 3 },
				Got::Frame { key: 5, index: 4 },
				Got::End { key: 5, frames: 5, state: WHOLE },
				Got::Finished,
			]
		);
		assert_eq!(net.cached(0), [(5, 5, WHOLE)]);
		net.close();
	}
}

/// Regression tests for Review Round 2 findings:
/// - A (#2 fallback): handler ignoring `Pause::Opens` at `MAX_PER_LANE` defers key 32 without dropping it; both
///   existing and late-joining readers re-ask and receive key 32 cleanly.
/// - B (#3): `Partial` reader sharing `[4, 8)` around front-shed group 5 does NOT emit a drop on `GroupEnd { sealed: None }`,
///   and instead re-fetches group 5 intact after the lane ends.
/// - C (#4): second reader seeking `Start::Time(550)` AFTER `Resolved` shares the anchored lane, immediately learns
///   `time_start = 500`, and streams a `> window` group 500 even after the first reader leaves.
/// - D (#4 soundness): reader seeking `Start::Time(600)` (> lane's `asked = 550`) does NOT falsely start at 500 when 580 exists.
#[test]
fn review_round2_regressions() {
	// A (#2 fallback): 33rd concurrent `PullOpen` (ignoring `Pause::Opens`) is deferred, never dropped, and re-asked.
	{
		let mut world = World::with_window(1, BIG, Some(5000), None, 65_536, 512, 1024);
		let Reply::Peer(up) = world.take(Op::Connect) else { unreachable!() };
		world.take(Op::Announce { peer: up, node: 40, cost: 1 });
		world.take(Op::Read { reader: 1, want: want(Join::Latest) });
		let _ = world.take(Op::Action);
		world.take(Op::Opened { source: 0, live_key: Some(40), max_age: None, has_ended: false });
		let _ = poll_all(&mut world, 1);

		world.take(Op::Read { reader: 2, want: ending(Join::Key(0), Stop::BeforeKey(35)) });
		let _ = poll_all(&mut world, 2);
		let told = take_fetches(&mut world);
		let Fetch::Open { fetch: f0, .. } = told[0].0 else { panic!("{told:?}") };
		world.take(Op::Resolve { fetch: f0, start: Some(0), end: Some(35), largest: Some(40) });

		// Open 32 concurrent groups (0..32) -> hits `Pause::Opens`.
		for key in 0..32u64 {
			let prev = key.checked_sub(1).map_or(Prev::First, Prev::Group);
			world.take(Op::PullOpen { fetch: f0, key, prev, frame_start: 0 });
			world.take(Op::PullFrame { fetch: f0, key, index: 0, len: 32 });
		}
		let _ = take_fetches(&mut world);
		assert_eq!(world.take(Op::IsPullPaused { fetch: f0 }), Reply::Pause(bridge_cases::Pause::Opens));

		// Misbehaving handler ignores `Pause::Opens` and sends group 32 anyway!
		world.take(Op::PullOpen { fetch: f0, key: 32, prev: Prev::Group(31), frame_start: 0 });
		world.take(Op::PullFrame { fetch: f0, key: 32, index: 0, len: 32 });
		world.take(Op::PullEnd { fetch: f0, key: 32, state: WHOLE });
		let _ = take_fetches(&mut world);

		// Late joiner reader 3 asks [30, 35) AFTER group 32 was capacity-deferred!
		world.take(Op::Read { reader: 3, want: ending(Join::Key(30), Stop::BeforeKey(35)) });
		let _ = poll_all(&mut world, 3);
		let _ = take_fetches(&mut world);

		// Finish 0..32, then open & finish 33..35, then end fetch 0.
		for key in 0..32u64 {
			world.take(Op::PullEnd { fetch: f0, key, state: WHOLE });
		}
		let _ = take_fetches(&mut world);
		let mut r2_seen = Vec::new();
		let mut r3_seen = Vec::new();
		for ev in poll_all(&mut world, 2) {
			assert!(!matches!(ev, Got::Dropped { .. } | Got::PermanentDrop { .. }), "key 32 must not be dropped: {ev:?}");
			if let Got::End { key, .. } = ev {
				r2_seen.push(key);
			}
		}
		for ev in poll_all(&mut world, 3) {
			assert!(!matches!(ev, Got::Dropped { .. } | Got::PermanentDrop { .. }), "key 32 must not be dropped for r3: {ev:?}");
			if let Got::End { key, .. } = ev {
				r3_seen.push(key);
			}
		}
		for key in 33..35u64 {
			world.take(Op::PullOpen { fetch: f0, key, prev: Prev::Group(key - 1), frame_start: 0 });
			world.take(Op::PullFrame { fetch: f0, key, index: 0, len: 32 });
			world.take(Op::PullEnd { fetch: f0, key, state: WHOLE });
		}
		world.take(Op::FinishFetch { fetch: f0, is_failed: false });
		let _ = take_fetches(&mut world);

		// Both reader 2 and reader 3 re-ask key 32 cleanly without dropping it!
		for ev in poll_all(&mut world, 2) {
			assert!(!matches!(ev, Got::Dropped { .. } | Got::PermanentDrop { .. }), "r2 must re-ask 32, not drop: {ev:?}");
			if let Got::End { key, .. } | Got::Group { key, .. } = ev {
				r2_seen.push(key);
			}
		}
		for ev in poll_all(&mut world, 3) {
			assert!(!matches!(ev, Got::Dropped { .. } | Got::PermanentDrop { .. }), "r3 must re-ask 32, not drop: {ev:?}");
			if let Got::End { key, .. } | Got::Group { key, .. } = ev {
				r3_seen.push(key);
			}
		}
		let asked = take_fetches(&mut world);
		let f1 = asked
			.iter()
			.find_map(|(act, _)| match *act {
				Fetch::Open { fetch, .. } => Some(fetch),
				_ => None,
			})
			.expect("must re-ask deferred key 32");
		world.take(Op::Resolve { fetch: f1, start: Some(32), end: Some(33), largest: Some(40) });
		world.take(Op::PullOpen { fetch: f1, key: 32, prev: Prev::Group(31), frame_start: 0 });
		world.take(Op::PullFrame { fetch: f1, key: 32, index: 0, len: 32 });
		world.take(Op::PullEnd { fetch: f1, key: 32, state: WHOLE });
		world.take(Op::FinishFetch { fetch: f1, is_failed: false });
		let _ = take_fetches(&mut world);

		let r2_final = poll_all(&mut world, 2);
		for ev in &r2_final {
			if let Got::End { key, .. } | Got::Group { key, .. } = *ev {
				r2_seen.push(key);
			}
		}
		let r3_final = poll_all(&mut world, 3);
		for ev in &r3_final {
			if let Got::End { key, .. } | Got::Group { key, .. } = *ev {
				r3_seen.push(key);
			}
		}
		r2_seen.sort();
		r3_seen.sort();
		assert_eq!(r2_seen, (0..35u64).collect::<Vec<_>>());
		assert_eq!(r3_seen, (30..35u64).collect::<Vec<_>>());
		assert_eq!(r2_final.last(), Some(&Got::Finished));
		assert_eq!(r3_final.last(), Some(&Got::Finished));
		assert!(world.close());
	}

	// B (#3): `Partial` waiter skipping front-shed group 5 does NOT lose key 5 on `GroupEnd { sealed: None }`.
	{
		let mut world = World::with_window(1, BIG, Some(5000), None, 1024, 256, 1024);
		let Reply::Peer(up) = world.take(Op::Connect) else { unreachable!() };
		world.take(Op::Announce { peer: up, node: 40, cost: 1 });
		world.take(Op::Read { reader: 1, want: want(Join::Latest) });
		let _ = world.take(Op::Action);
		world.take(Op::Opened { source: 0, live_key: Some(8), max_age: None, has_ended: false });
		let _ = poll_all(&mut world, 1);

		// Reader 2 starts [4, 8); group 4 is open, group 5 front-sheds (> 1024B window) while open.
		world.take(Op::Read { reader: 2, want: ending(Join::Key(4), Stop::BeforeKey(8)) });
		let _ = poll_all(&mut world, 2);
		let Fetch::Open { fetch: f0, .. } = take_fetches(&mut world)[0].0 else { panic!() };
		world.take(Op::Resolve { fetch: f0, start: Some(4), end: Some(8), largest: Some(8) });
		world.take(Op::PullOpen { fetch: f0, key: 4, prev: Prev::Group(3), frame_start: 0 });
		world.take(Op::PullOpen { fetch: f0, key: 5, prev: Prev::Group(4), frame_start: 0 });
		let _ = take_fetches(&mut world);
		let _ = poll_all(&mut world, 2);
		for index in 0..8u64 {
			world.take(Op::PullFrame { fetch: f0, key: 5, index, len: 256 });
			let _ = take_fetches(&mut world);
			let _ = poll_all(&mut world, 2);
			let _ = take_fetches(&mut world);
		}

		// Reader 3 joins [4, 8) -> `uncovered_end` stops at front-shed 5 -> shares [4, 5) as `Partial`!
		world.take(Op::Read { reader: 3, want: ending(Join::Key(4), Stop::BeforeKey(8)) });
		let _ = poll_all(&mut world, 3);
		let _ = take_fetches(&mut world);

		// Group 5 finishes unsealed (`sealed: None`), then 4, 6, 7 finish and lane 0 ends.
		world.take(Op::PullEnd { fetch: f0, key: 5, state: WHOLE });
		world.take(Op::PullFrame { fetch: f0, key: 4, index: 0, len: 32 });
		world.take(Op::PullEnd { fetch: f0, key: 4, state: WHOLE });
		for key in 6..8u64 {
			world.take(Op::PullOpen { fetch: f0, key, prev: Prev::Group(key - 1), frame_start: 0 });
			world.take(Op::PullFrame { fetch: f0, key, index: 0, len: 32 });
			world.take(Op::PullEnd { fetch: f0, key, state: WHOLE });
		}
		world.take(Op::FinishFetch { fetch: f0, is_failed: false });
		let _ = take_fetches(&mut world);

		let r3_mid = poll_all(&mut world, 3);
		assert!(
			!r3_mid.iter().any(|ev| matches!(ev, Got::Dropped { .. } | Got::PermanentDrop { .. })),
			"Partial reader must NOT drop front-shed key 5: {r3_mid:?}"
		);
		let asked = take_fetches(&mut world);
		let f1 = asked
			.iter()
			.find_map(|(act, _)| match *act {
				Fetch::Open { fetch, .. } => Some(fetch),
				_ => None,
			})
			.expect("Partial reader must re-fetch key 5");
		world.take(Op::Resolve { fetch: f1, start: Some(5), end: Some(6), largest: Some(8) });
		world.take(Op::PullOpen { fetch: f1, key: 5, prev: Prev::Group(4), frame_start: 0 });
		world.take(Op::PullFrame { fetch: f1, key: 5, index: 0, len: 32 });
		world.take(Op::PullEnd { fetch: f1, key: 5, state: WHOLE });
		world.take(Op::FinishFetch { fetch: f1, is_failed: false });
		let _ = take_fetches(&mut world);

		let r3_end = poll_all(&mut world, 3);
		assert!(r3_end.contains(&Got::End { key: 5, frames: 1, state: WHOLE }), "r3 must get group 5: {r3_end:?}");
		assert_eq!(r3_end.last(), Some(&Got::Finished));
		assert!(world.close());
	}

	// C (#4): Second reader asking `Start::Time(550)` AFTER `Resolved` immediately learns `time_start = 500`
	// and streams a `> window` group 500 cleanly even after the first reader leaves!
	{
		let mut world = World::with_window(1, BIG, Some(5000), None, 1024, 256, 1024);
		let Reply::Peer(up) = world.take(Op::Connect) else { unreachable!() };
		world.take(Op::Announce { peer: up, node: 40, cost: 1 });
		world.take(Op::Read { reader: 1, want: want(Join::Latest) });
		let _ = world.take(Op::Action);
		world.take(Op::Opened { source: 0, live_key: Some(1000), max_age: None, has_ended: false });
		let _ = poll_all(&mut world, 1);

		// Reader 2 opens `Time(550)`, upstream resolves `start: 500` and streams 2 frames of open group 500.
		world.take(Op::Read { reader: 2, want: ending(Join::Time(550), Stop::BeforeKey(600)) });
		let _ = poll_all(&mut world, 2);
		let Fetch::Open { fetch, .. } = take_fetches(&mut world)[0].0 else { panic!() };
		world.take(Op::Resolve { fetch, start: Some(500), end: Some(600), largest: Some(1000) });
		world.take(Op::PullOpen { fetch, key: 500, prev: Prev::Group(400), frame_start: 0 });
		world.take(Op::PullFrame { fetch, key: 500, index: 0, len: 256 });
		world.take(Op::PullFrame { fetch, key: 500, index: 1, len: 256 });
		let _ = take_fetches(&mut world);
		let _ = poll_all(&mut world, 2);

		// Reader 3 joins `Time(550)` LATE (after `Resolved`!), then Reader 2 leaves immediately!
		world.take(Op::Read { reader: 3, want: ending(Join::Time(550), Stop::BeforeKey(600)) });
		let r3_early = poll_all(&mut world, 3);
		assert!(
			r3_early.contains(&Got::PullOpen { key: 500, frame: 0 })
				&& r3_early.contains(&Got::Frame { key: 500, index: 0 })
				&& r3_early.contains(&Got::Frame { key: 500, index: 1 }),
			"late Time(550) joiner must stream group 500 immediately: {r3_early:?}"
		);
		world.take(Op::Stop { reader: 2 });
		let _ = take_fetches(&mut world);

		// Stream 8 more 256B frames (> 1024B window) to Reader 3 alone -> zero eviction, zero deadlock!
		let mut frames_got = 2u64;
		for index in 2..10u64 {
			world.take(Op::PullFrame { fetch, key: 500, index, len: 256 });
			let _ = take_fetches(&mut world);
			for ev in poll_all(&mut world, 3) {
				if let Got::Frame { key: 500, index: got } = ev {
					assert_eq!(got, frames_got);
					frames_got += 1;
				}
			}
			let _ = take_fetches(&mut world);
			assert_eq!(world.take(Op::IsPullPaused { fetch }), Reply::Pause(bridge_cases::Pause::None));
		}
		assert_eq!(frames_got, 10);
		world.take(Op::PullEnd { fetch, key: 500, state: WHOLE });
		world.take(Op::FinishFetch { fetch, is_failed: false });
		let _ = take_fetches(&mut world);
		let r3_end = poll_all(&mut world, 3);
		assert!(r3_end.contains(&Got::End { key: 500, frames: 10, state: WHOLE }), "{r3_end:?}");
		assert_eq!(r3_end.last(), Some(&Got::Finished));
		assert!(world.close());
	}

	// D (#4 soundness): Reader 3 seeking `Start::Time(600)` (> lane's `asked = 550`) does NOT falsely start at 500!
	{
		let mut world = World::with_window(1, BIG, Some(5000), None, 65_536, 256, 1024);
		let Reply::Peer(up) = world.take(Op::Connect) else { unreachable!() };
		world.take(Op::Announce { peer: up, node: 40, cost: 1 });
		world.take(Op::Read { reader: 1, want: want(Join::Latest) });
		let _ = world.take(Op::Action);
		world.take(Op::Opened { source: 0, live_key: Some(1000), max_age: None, has_ended: false });
		let _ = poll_all(&mut world, 1);

		world.take(Op::Read { reader: 2, want: ending(Join::Time(550), Stop::BeforeKey(700)) });
		let _ = poll_all(&mut world, 2);
		let Fetch::Open { fetch, .. } = take_fetches(&mut world)[0].0 else { panic!() };
		world.take(Op::Resolve { fetch, start: Some(500), end: Some(700), largest: Some(1000) });
		world.take(Op::PullOpen { fetch, key: 500, prev: Prev::Group(400), frame_start: 0 });
		world.take(Op::PullFrame { fetch, key: 500, index: 0, len: 32 });
		let _ = take_fetches(&mut world);

		// Reader 3 asks `Time(600)` (> 550) while group 500 is open; group 580 actually holds 600!
		world.take(Op::Read { reader: 3, want: ending(Join::Time(600), Stop::BeforeKey(700)) });
		let r3_early = poll_all(&mut world, 3);
		assert!(
			!r3_early.iter().any(|ev| matches!(ev, Got::PullOpen { key: 500, .. } | Got::Group { key: 500, .. })),
			"Time(600) must NOT falsely start at 500 from a Time(550) lane: {r3_early:?}"
		);

		world.take(Op::PullEnd { fetch, key: 500, state: WHOLE });
		world.take(Op::PullOpen { fetch, key: 580, prev: Prev::Group(500), frame_start: 0 });
		world.take(Op::PullFrame { fetch, key: 580, index: 0, len: 32 });
		world.take(Op::PullEnd { fetch, key: 580, state: WHOLE });
		world.take(Op::FinishFetch { fetch, is_failed: false });
		let _ = take_fetches(&mut world);

		let mut r3_end = poll_all(&mut world, 3);
		for (act, _) in take_fetches(&mut world) {
			if let Fetch::Open { fetch: f2, span, .. } = act {
				assert_eq!(span.from, Start::Key(581), "only the unproved gap (580, 600) may be queried: {span:?}");
				world.take(Op::Resolve { fetch: f2, start: None, end: Some(600), largest: Some(1000) });
				world.take(Op::FinishFetch { fetch: f2, is_failed: false });
				let _ = take_fetches(&mut world);
				r3_end.extend(poll_all(&mut world, 3));
			}
		}
		assert!(!r3_end.iter().any(|ev| matches!(ev, Got::PullOpen { key: 500, .. } | Got::Group { key: 500, .. })), "{r3_end:?}");
		assert!(r3_end.iter().any(|ev| matches!(ev, Got::End { key: 580, .. } | Got::Group { key: 580, .. })), "{r3_end:?}");
		assert_eq!(r3_end.last(), Some(&Got::Finished));
		assert!(world.close());
	}
}

/// Regressions for edge cases found in review:
/// A. `Coalescer::disconnected` resets `asked`/`said`/`largest`/`is_empty` so trailing shrink + reopen never
///    misclassifies a full response as cut-short `Below(end)` or leaks the pre-disconnect live edge.
/// B. Early local truncation (`PullOpen` discontinuous reopen) delivers terminal `GroupEnd` so an ordered
///    `Past::serve_ordered` reader receives a retryable drop instead of silently finishing without data or drop.
/// C. Multiple pulled groups truncating before the next `TrackReader::poll` retain all live continuations.
/// D. Permanent drop `[4, 7)` over retained complete live group 5 preserves group 5 while dropping `[4, 5)` and `[6, 7)`.
#[test]
fn review_edge_case_regressions() {
	use bridge_cases::Cut;

	// A. Disconnected lane resets asked/said/largest/is_empty after trailing shrink.
	{
		let mut world = World::new(1, BIG, Some(5000), None);
		let Reply::Peer(up) = world.take(Op::Connect) else { unreachable!() };
		let Reply::Peer(down) = world.take(Op::Connect) else { unreachable!() };
		world.take(Op::Announce { peer: up, node: 40, cost: 1 });

		// Served fetch 1 opens [0, 10); upstream resolves [0, 10) with largest = 12 and retryably drops trailing [8, 10)
		// (not cached in GroupCache, shrinking lane.end to 8 while lane.asked was 10).
		world.take(Op::ServeFetch {
			sub: 1,
			peer: down,
			span: Span { from: Start::Key(0), end: End::Before(10), order: Order::Ascending },
			priority: 0,
		});
		let _ = next_all(&mut world, 1);
		let Fetch::Open { fetch, .. } = take_fetches(&mut world)[0].0 else { panic!() };
		world.take(Op::Resolve { fetch, start: Some(0), end: Some(10), largest: Some(12) });
		world.take(Op::Gone { fetch, start: 8, end: 10 });
		let _ = take_fetches(&mut world);

		// Upstream disconnects: lane shrinks to [0, 8) and reopens asking Before(8).
		world.take(Op::PullDisconnected { fetch });
		let reopened = take_fetches(&mut world);
		assert!(
			matches!(reopened.as_slice(), [(Fetch::Open { fetch: f, span: Span { from: Start::Key(0), end: End::Before(8), .. }, .. }, _)] if *f == fetch),
			"expected reopened [0, 8): {reopened:?}"
		);

		// Before the reopened lane resolves, served fetch 2 asking [0, 10) must NOT inherit stale pre-disconnect edge.
		world.take(Op::ServeFetch {
			sub: 2,
			peer: down,
			span: Span { from: Start::Key(0), end: End::Before(10), order: Order::Ascending },
			priority: 0,
		});
		let early_s2 = next_all(&mut world, 2);
		assert!(
			!early_s2.iter().any(|ev| matches!(ev, Sent::Resolved { .. })),
			"joiner must wait for reopened response instead of stale pre-disconnect edge: {early_s2:?}"
		);
		let extra_fetches = take_fetches(&mut world);

		// Reopened lane reaches its requested cap 8 (`end = 8, largest = None`): must report Beyond(8), NOT Below(8).
		world.take(Op::Resolve { fetch, start: Some(0), end: Some(8), largest: None });
		let _ = take_fetches(&mut world);
		let mid_s2 = next_all(&mut world, 2);
		assert!(
			!mid_s2.iter().any(|ev| matches!(ev, Sent::Resolved { end: Some(8), .. })),
			"reopened [0, 8) hitting its cap must report Beyond(8), not Below(8): {mid_s2:?}"
		);
		world.take(Op::Gone { fetch, start: 0, end: 8 });
		world.take(Op::FinishFetch { fetch, is_failed: false });
		for (act, _) in extra_fetches {
			if let Fetch::Open { fetch: f2, .. } = act {
				world.take(Op::Resolve { fetch: f2, start: Some(8), end: Some(10), largest: None });
				world.take(Op::Gone { fetch: f2, start: 8, end: 10 });
				world.take(Op::FinishFetch { fetch: f2, is_failed: false });
			}
		}
		let _ = take_fetches(&mut world);
		let _ = next_all(&mut world, 1);
		let _ = next_all(&mut world, 2);
		assert!(world.close());
	}

	// B. Early local truncation on discontinuous reopen delivers retryable drop to ordered reader.
	{
		let mut world = World::new(1, BIG, Some(5000), None);
		let Reply::Peer(up) = world.take(Op::Connect) else { unreachable!() };
		let Reply::Peer(down) = world.take(Op::Connect) else { unreachable!() };
		world.take(Op::Announce { peer: up, node: 40, cost: 1 });

		world.take(Op::ServeFetchOrdered {
			sub: 1,
			peer: down,
			span: Span { from: Start::Key(5), end: End::Before(6), order: Order::Ascending },
			priority: 0,
		});
		let _ = next_all(&mut world, 1);
		let Fetch::Open { fetch, .. } = take_fetches(&mut world)[0].0 else { panic!() };
		world.take(Op::Resolve { fetch, start: Some(5), end: Some(6), largest: Some(10) });
		world.take(Op::PullOpen { fetch, key: 5, prev: Prev::Group(4), frame_start: 0 });
		world.take(Op::PullFrame { fetch, key: 5, index: 0, len: 32 });
		let _ = take_fetches(&mut world);

		// Disconnect and reopen with a discontinuous frame_start (3 > next=1) -> local truncation!
		world.take(Op::PullDisconnected { fetch });
		let _ = take_fetches(&mut world);
		world.take(Op::Resolve { fetch, start: Some(5), end: Some(6), largest: Some(10) });
		world.take(Op::PullOpen { fetch, key: 5, prev: Prev::Group(4), frame_start: 3 });
		world.take(Op::PullEnd { fetch, key: 5, state: WHOLE });
		world.take(Op::FinishFetch { fetch, is_failed: false });
		let _ = take_fetches(&mut world);

		let sent = next_all(&mut world, 1);
		assert!(
			sent.contains(&Sent::Gone { start: 5, end: 6 }),
			"ordered reader must receive retryable drop for locally truncated group 5: {sent:?}"
		);
		assert_eq!(sent.last(), Some(&Sent::Done));
		assert!(world.close());
	}

	// C. Multiple truncated pulls before next `TrackReader::poll` preserve ALL live continuations.
	{
		let mut world = World::new(1, BIG, Some(5000), None);
		let Reply::Peer(up) = world.take(Op::Connect) else { unreachable!() };
		world.take(Op::Announce { peer: up, node: 40, cost: 1 });
		world.take(Op::Read { reader: 1, want: want(Join::Latest) });
		let _ = world.take(Op::Action);
		world.take(Op::Opened { source: 0, live_key: Some(7), max_age: None, has_ended: false });
		world.take(Op::Open { source: 0, key: 7, prev: Prev::Group(6), first: 0 });
		world.take(Op::Frame { source: 0, key: 7, index: 0, len: 32 });
		// Late live groups 5 and 6 are present in LiveTrack from frame 1 onward (headless, so not cached).
		world.take(Op::Open { source: 0, key: 5, prev: Prev::Group(4), first: 1 });
		world.take(Op::Frame { source: 0, key: 5, index: 1, len: 32 });
		world.take(Op::Frame { source: 0, key: 5, index: 2, len: 32 });
		world.take(Op::EndGroup { source: 0, key: 5, finish: net::COMPLETE });
		world.take(Op::Open { source: 0, key: 6, prev: Prev::Group(5), first: 1 });
		world.take(Op::Frame { source: 0, key: 6, index: 1, len: 32 });
		world.take(Op::Frame { source: 0, key: 6, index: 2, len: 32 });
		world.take(Op::EndGroup { source: 0, key: 6, finish: net::COMPLETE });
		let _ = poll_all(&mut world, 1);

		// Reader 2 asks [5, 7); boundary is 7 so Past pulls [5, 7) in one fetch!
		world.take(Op::Read { reader: 2, want: ending(Join::Key(5), Stop::BeforeKey(7)) });
		let _ = poll_all(&mut world, 2);
		let Fetch::Open { fetch, span, .. } = take_fetches(&mut world)[0].0 else { panic!() };
		assert_eq!(span, Span { from: Start::Key(5), end: End::Before(7), order: Order::Ascending });

		// Upstream opens BOTH groups 5 and 6 and streams frame 0 for each.
		world.take(Op::Resolve { fetch, start: Some(5), end: Some(7), largest: Some(7) });
		world.take(Op::PullOpen { fetch, key: 5, prev: Prev::Group(4), frame_start: 0 });
		world.take(Op::PullFrame { fetch, key: 5, index: 0, len: 32 });
		world.take(Op::PullOpen { fetch, key: 6, prev: Prev::Group(5), frame_start: 0 });
		world.take(Op::PullFrame { fetch, key: 6, index: 0, len: 32 });
		let _ = take_fetches(&mut world);

		// Drain initial PullOpen + frame 0 for both 5 and 6 so both pull cursors are active simultaneously.
		let mut got = poll_all(&mut world, 2);
		assert!(
			got.contains(&Got::PullOpen { key: 5, frame: 0 }) && got.contains(&Got::PullOpen { key: 6, frame: 0 }),
			"both pull streams must be active simultaneously: {got:?}"
		);

		// Now truncate BOTH 5 and 6 before the next `poll`!
		world.take(Op::PullEnd { fetch, key: 5, state: State::Incomplete(Cut::Truncated) });
		world.take(Op::PullEnd { fetch, key: 6, state: State::Incomplete(Cut::Truncated) });
		world.take(Op::FinishFetch { fetch, is_failed: false });
		let _ = take_fetches(&mut world);

		got.extend(poll_all(&mut world, 2));
		// BOTH group 5 and group 6 must continue from LiveTrack at frame 1 and finish Complete with 3 frames!
		assert!(
			got.contains(&Got::Open { key: 5, frame: 1 }) && got.contains(&Got::End { key: 5, frames: 3, state: WHOLE }),
			"group 5 continuation must survive second pull_truncated: {got:?}"
		);
		assert!(
			got.contains(&Got::Open { key: 6, frame: 1 }) && got.contains(&Got::End { key: 6, frames: 3, state: WHOLE }),
			"group 6 continuation must survive: {got:?}"
		);
		assert_eq!(got.last(), Some(&Got::Finished));
		assert!(world.close());
	}

	// D. Permanent drop `[3, 7)` over retained complete live group 5 preserves group 5 while dropping `[3, 5)` and `[6, 7)`.
	{
		let mut world = World::new(1, BIG, Some(5000), None);
		let Reply::Peer(up) = world.take(Op::Connect) else { unreachable!() };
		world.take(Op::Announce { peer: up, node: 40, cost: 1 });
		world.take(Op::Read { reader: 1, want: want(Join::Latest) });
		let _ = world.take(Op::Action);
		world.take(Op::Opened { source: 0, live_key: Some(3), max_age: None, has_ended: false });

		// Reader 2 joins live before group 5 arrives, then group 5 completes and group 6 opens incomplete.
		world.take(Op::Read { reader: 2, want: want(Join::Latest) });
		let _ = poll_all(&mut world, 2);
		world.take(Op::Open { source: 0, key: 5, prev: Prev::Unknown, first: 0 });
		world.take(Op::Frame { source: 0, key: 5, index: 0, len: 32 });
		world.take(Op::EndGroup { source: 0, key: 5, finish: net::COMPLETE });
		world.take(Op::Open { source: 0, key: 6, prev: Prev::Group(5), first: 0 });
		world.take(Op::Frame { source: 0, key: 6, index: 0, len: 32 });

		// Contradicting source declares permanent drop over [3, 7) before reader 2 reads group 5.
		world.take(Op::DropPermanent { source: 0, start: 3, end: 7 });
		let got = poll_all(&mut world, 2);
		assert!(
			got.contains(&Got::Open { key: 5, frame: 0 }) && got.contains(&Got::End { key: 5, frames: 1, state: WHOLE }),
			"complete group 5 must stay readable despite contradicting permanent drop [3, 7): {got:?}"
		);
		assert!(
			got.contains(&Got::PermanentDrop { start: 3, end: 5 }) && got.contains(&Got::Skipped { key: 6 }),
			"only non-complete sub-ranges [3, 5) and [6, 7) may be permanently dropped: {got:?}"
		);
		assert!(
			!got.iter().any(|ev| match ev {
				Got::Skipped { key: 5 } => true,
				Got::PermanentDrop { start, end } => *start <= 5 && 5 < *end,
				_ => false,
			}),
			"group 5 must not appear in permanent drop or skip: {got:?}"
		);
		assert!(world.close());
	}
}

/// A world with a live track whose latest group is at `live_key`, and so many ticks a second.
fn live_world(live_key: u64, timescale: u64) -> World {
	let mut world = World::new(1, BIG, Some(5000), None);
	let Reply::Peer(up) = world.take(Op::Connect) else { unreachable!() };
	world.take(Op::Announce { peer: up, node: 40, cost: 1 });
	world.take(Op::Timescale(timescale));
	world.take(Op::Read { reader: 1, want: want(Join::Latest) });
	let _ = world.take(Op::Action);
	world.take(Op::Opened { source: 0, live_key: Some(live_key), max_age: None, has_ended: false });
	let _ = poll_all(&mut world, 1);
	world
}

/// The only fetch that upstream is newly asked for.
fn one_fetch(world: &mut World) -> (u64, Span) {
	match take_fetches(world).as_slice() {
		[(Fetch::Open { fetch, span, is_probe: false, .. }, _)] => (*fetch, *span),
		other => panic!("{other:?}"),
	}
}

/// The groups that a reader got any of, once it has nothing more to read for now.
fn keys_of(got: &[Got]) -> Vec<u64> {
	got.iter()
		.filter_map(|it| match *it {
			Got::Group { key, .. } | Got::PullOpen { key, .. } | Got::Open { key, .. } => Some(key),
			_ => None,
		})
		.collect()
}

/// Upstream brings a whole group of one frame as a stream.
fn pull(world: &mut World, fetch: u64, key: u64, prev: u64, state: State) {
	world.take(Op::PullOpen { fetch, key, prev: Prev::Group(prev), frame_start: 0 });
	world.take(Op::PullFrame { fetch, key, index: 0, len: 32 });
	world.take(Op::PullEnd { fetch, key, state });
	assert_eq!(take_fetches(world), []);
}

/// Streams overtake `SUBSCRIBE_OK`, and until that says where a look back starts, no group is known to be before it. Without a
/// scale the live edge doesn't say so either.
#[test]
fn groups_before_a_look_back_resolves_are_kept() {
	for is_streamed in [true, false] {
		let mut world = live_world(90, 0);
		world.take(Op::Read { reader: 2, want: want(net::live(5000)) });
		assert_eq!(poll_all(&mut world, 2), []);
		let (fetch, span) = one_fetch(&mut world);
		assert_eq!(span.from, Start::LiveBack(5000));

		if is_streamed {
			pull(&mut world, fetch, 80, 70, WHOLE);
		} else {
			world.take(Op::Bring { fetch, key: 80, prev: Prev::Group(70), state: WHOLE, frames: 1, len: 32 });
			assert_eq!(take_fetches(&mut world), []);
		}
		assert_eq!(poll_all(&mut world, 2), [], "nobody knows yet where it starts");

		world.take(Op::Resolve { fetch, start: Some(80), end: Some(90), largest: Some(90) });
		world.take(Op::FinishFetch { fetch, is_failed: false });
		assert_eq!(take_fetches(&mut world), []);
		assert_eq!(keys_of(&poll_all(&mut world, 2)), [80], "is_streamed: {is_streamed}");
		assert_eq!(take_fetches(&mut world), []);
		assert!(world.close());
	}
}

/// Readers 2 and 3 share a fetch for the time 10, of which the group at 10 is open and the one after it is at 25. Reader 3 wants
/// the time 20, which nobody knows yet whether the open group holds. Returns what it got so far too.
fn time_shared(stop: u64) -> (World, u64, Vec<Got>) {
	let mut world = live_world(100, 1000);
	world.take(Op::Read { reader: 2, want: ending(Join::Time(10), Stop::BeforeKey(stop)) });
	world.take(Op::Read { reader: 3, want: ending(Join::Time(20), Stop::BeforeKey(stop)) });
	assert_eq!(poll_all(&mut world, 2), []);
	assert_eq!(poll_all(&mut world, 3), []);
	let (fetch, span) = one_fetch(&mut world);
	assert_eq!(span.from, Start::Time(10));
	world.take(Op::Resolve { fetch, start: Some(10), end: Some(stop), largest: Some(100) });
	world.take(Op::PullOpen { fetch, key: 10, prev: Prev::Group(0), frame_start: 0 });
	world.take(Op::PullFrame { fetch, key: 10, index: 0, len: 32 });
	if stop > 25 {
		pull(&mut world, fetch, 25, 10, WHOLE);
	}
	assert_eq!(take_fetches(&mut world), []);
	assert!(keys_of(&poll_all(&mut world, 2)).contains(&10));
	let early = poll_all(&mut world, 3);
	assert!(!keys_of(&early).contains(&10), "an open group doesn't say that it holds the time: {early:?}");
	(world, fetch, early)
}

/// An open group proves nothing of a later time, and once it ends only its own end does.
#[test]
fn an_open_group_holds_no_later_time_yet() {
	for (end_ts, keys) in [(Some(15), vec![25]), (Some(21), vec![10, 25]), (None, vec![10, 25])] {
		let (mut world, fetch, mut got) = time_shared(28);
		world.take(Op::PullEnd { fetch, key: 10, state: State::Complete { end_ts } });
		world.take(Op::FinishFetch { fetch, is_failed: false });
		assert_eq!(take_fetches(&mut world), []);
		// It may ask for what is still unproven before the group at 25.
		for _ in 0..4 {
			if got.last() == Some(&Got::Finished) {
				break;
			}
			got.extend(poll_all(&mut world, 3));
			for (told, _) in take_fetches(&mut world) {
				let Fetch::Open { fetch, .. } = told else { continue };
				world.take(Op::Resolve { fetch, start: None, end: Some(28), largest: Some(100) });
				world.take(Op::FinishFetch { fetch, is_failed: false });
				assert_eq!(take_fetches(&mut world), []);
			}
		}
		let mut seen = keys_of(&got);
		seen.sort();
		assert_eq!(seen, keys, "end_ts: {end_ts:?}, {got:?}");
		assert_eq!(got.last(), Some(&Got::Finished), "end_ts: {end_ts:?}");
		assert!(world.close());
	}
}

/// How the group at 10 is cut: by its publisher, on its way, or since the whole fetch fails.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Short {
	Declared,
	Truncated,
	Failed,
}

/// A group that was cut never says which times it holds, and nor does another's fetch that failed, so upstream is asked for the
/// time itself, and once is enough.
#[test]
fn a_cut_group_has_upstream_asked_for_the_time() {
	// Where upstream says that the time 20 starts, or that it can't say.
	for answer in [Ok(Some(25)), Ok(Some(10)), Ok(None), Err(())] {
		for short in [Short::Declared, Short::Truncated, Short::Failed] {
			let case = format!("{answer:?}, {short:?}");
			let stop = if answer == Ok(None) { 24 } else { 28 };
			let (mut world, fetch, mut got) = time_shared(stop);
			match short {
				Short::Declared => world.take(Op::PullEnd { fetch, key: 10, state: State::Incomplete(Cut::Declared) }),
				Short::Truncated => world.take(Op::PullEnd { fetch, key: 10, state: State::Incomplete(Cut::Truncated) }),
				Short::Failed => Reply::Done,
			};
			world.take(Op::FinishFetch { fetch, is_failed: short == Short::Failed });
			assert_eq!(take_fetches(&mut world), []);
			got.extend(poll_all(&mut world, 3));
			assert!(!keys_of(&got).contains(&10), "{case}: {got:?}");
			let (fetch, span) = one_fetch(&mut world);
			assert_eq!(span.from, Start::Time(20), "{case}");
			if let Ok(start) = answer {
				world.take(Op::Resolve { fetch, start, end: Some(stop), largest: Some(100) });
			}
			if answer == Ok(Some(10)) {
				world.take(Op::PullOpen { fetch, key: 10, prev: Prev::Group(0), frame_start: 0 });
				world.take(Op::PullFrame { fetch, key: 10, index: 0, len: 32 });
				world.take(Op::PullFrame { fetch, key: 10, index: 1, len: 32 });
				world.take(Op::PullEnd { fetch, key: 10, state: WHOLE });
			}
			world.take(Op::FinishFetch { fetch, is_failed: answer.is_err() });
			assert_eq!(take_fetches(&mut world), []);
			got.extend(poll_all(&mut world, 3));
			if short == Short::Failed && got.last() != Some(&Got::Finished) {
				// Nor did the one that failed say what is after the group at 25.
				let (fetch, span) = one_fetch(&mut world);
				assert_eq!(span.from, Start::Key(26), "{case}");
				if answer.is_ok() {
					world.take(Op::Resolve { fetch, start: None, end: Some(stop), largest: Some(100) });
				}
				world.take(Op::FinishFetch { fetch, is_failed: answer.is_err() });
				assert_eq!(take_fetches(&mut world), []);
				got.extend(poll_all(&mut world, 3));
			}
			let seen = keys_of(&got);
			assert_eq!(seen.contains(&10), answer == Ok(Some(10)), "{case}: {got:?}");
			assert_eq!(seen.contains(&25), stop > 25, "{case}: {got:?}");
			if seen.contains(&10) && short != Short::Declared {
				assert!(got.contains(&Got::End { key: 10, frames: 2, state: WHOLE }), "{case}: {got:?}");
			}
			assert!(!got.iter().any(|it| matches!(it, Got::PermanentDrop { .. })), "{case}: {got:?}");
			// A shared fetch that came to its end did say all that there is from the time 20 on.
			let is_gap = answer.is_err() && short == Short::Failed;
			assert_eq!(got.iter().any(|it| matches!(it, Got::Dropped { .. })), is_gap, "{case}: {got:?}");
			assert_eq!(got.last(), Some(&Got::Finished), "{case}: {got:?}");
			assert_eq!(take_fetches(&mut world), [], "{case}");
			assert!(world.close());
		}
	}
}

/// Another's fetch may have the first group, so a reader asks where its time starts. If upstream can't say, asking again while that
/// fetch goes on wouldn't help either.
#[test]
fn a_refused_start_is_asked_for_once() {
	let mut world = live_world(100, 1000);
	world.take(Op::Read { reader: 2, want: ending(Join::Key(0), Stop::BeforeKey(50)) });
	assert_eq!(poll_all(&mut world, 2), []);
	let (other, _) = one_fetch(&mut world);
	world.take(Op::Resolve { fetch: other, start: Some(0), end: Some(50), largest: Some(100) });
	assert_eq!(take_fetches(&mut world), []);

	world.take(Op::Read { reader: 3, want: ending(Join::Time(40), Stop::BeforeKey(50)) });
	assert_eq!(poll_all(&mut world, 3), []);
	let told = take_fetches(&mut world);
	let [(Fetch::Open { fetch, span, is_probe: true, .. }, _)] = told.as_slice() else { panic!("{told:?}") };
	assert_eq!(span.from, Start::Time(40));
	world.take(Op::FinishFetch { fetch: *fetch, is_failed: true });
	assert_eq!(take_fetches(&mut world), []);
	assert_eq!(poll_all(&mut world, 3), [Got::Dropped { start: 40, end: 50 }, Got::Finished]);
	assert_eq!(take_fetches(&mut world), []);
	assert!(world.close());
}

/// Upstream says where the time starts before anyone knows the live edge. The group there fills the window, and still comes.
#[test]
fn a_proven_start_waits_for_the_live_edge() {
	let mut world = World::with_window(1, BIG, Some(5000), None, 1024, 256, 1024);
	let Reply::Peer(up) = world.take(Op::Connect) else { unreachable!() };
	world.take(Op::Announce { peer: up, node: 40, cost: 1 });
	world.take(Op::Read { reader: 2, want: want(Join::Time(20)) });
	let _ = world.take(Op::Action);
	assert_eq!(poll_all(&mut world, 2), []);
	let (fetch, span) = one_fetch(&mut world);
	assert_eq!(span.from, Start::Time(20));
	world.take(Op::Resolve { fetch, start: Some(10), end: Some(30), largest: Some(30) });
	world.take(Op::PullOpen { fetch, key: 10, prev: Prev::Group(0), frame_start: 0 });
	for index in 0..4 {
		world.take(Op::PullFrame { fetch, key: 10, index, len: 256 });
		let _ = take_fetches(&mut world);
		assert_eq!(poll_all(&mut world, 2), []);
	}
	world.take(Op::Opened { source: 0, live_key: Some(30), max_age: None, has_ended: false });
	let mut got = poll_all(&mut world, 2);
	for index in 4..12 {
		let _ = take_fetches(&mut world);
		assert_eq!(world.take(Op::IsPullPaused { fetch }), Reply::Pause(bridge_cases::Pause::None));
		world.take(Op::PullFrame { fetch, key: 10, index, len: 256 });
		let _ = take_fetches(&mut world);
		got.extend(poll_all(&mut world, 2));
	}
	world.take(Op::PullEnd { fetch, key: 10, state: WHOLE });
	world.take(Op::FinishFetch { fetch, is_failed: false });
	let _ = take_fetches(&mut world);
	got.extend(poll_all(&mut world, 2));
	assert!(got.contains(&Got::End { key: 10, frames: 12, state: WHOLE }), "{got:?}");
	assert!(!got.iter().any(|it| matches!(it, Got::Dropped { .. } | Got::Lost { .. })), "{got:?}");
	assert!(world.close());
}

/// Whoever can't tell yet whether a group holds its time doesn't read it, so it may not keep that from getting on either: not one
/// open group that is longer than the window, nor more groups before the time than upstream may have waiting.
#[test]
fn a_reader_that_seeks_a_time_holds_nothing_up() {
	// The first one shares its fetch, and then leaves.
	let start = |t: u64, stop: u64| {
		let mut world = World::with_window(1, BIG, Some(5000), None, 1024, 256, 1024);
		let Reply::Peer(up) = world.take(Op::Connect) else { unreachable!() };
		world.take(Op::Announce { peer: up, node: 40, cost: 1 });
		world.take(Op::Read { reader: 1, want: want(Join::Latest) });
		let _ = world.take(Op::Action);
		world.take(Op::Opened { source: 0, live_key: Some(1000), max_age: None, has_ended: false });
		let _ = poll_all(&mut world, 1);
		for (reader, t) in [(2, 10), (3, t)] {
			world.take(Op::Read { reader, want: ending(Join::Time(t), Stop::BeforeKey(stop)) });
			assert_eq!(poll_all(&mut world, reader), []);
		}
		let (fetch, _) = one_fetch(&mut world);
		world.take(Op::Resolve { fetch, start: Some(10), end: Some(stop), largest: Some(1000) });
		assert_eq!(take_fetches(&mut world), []);
		world.take(Op::Stop { reader: 2 });
		(world, fetch)
	};

	for has_next in [false, true] {
		let (mut world, fetch) = start(20, 28);
		let mut got = Vec::new();
		world.take(Op::PullOpen { fetch, key: 10, prev: Prev::Group(0), frame_start: 0 });
		if has_next {
			pull(&mut world, fetch, 25, 10, WHOLE);
		}
		for index in 0..12 {
			world.take(Op::PullFrame { fetch, key: 10, index, len: 256 });
			let _ = take_fetches(&mut world);
			got.extend(poll_all(&mut world, 3));
			let _ = take_fetches(&mut world);
			assert_eq!(world.take(Op::IsPullPaused { fetch }), Reply::Pause(bridge_cases::Pause::None), "{has_next}");
		}
		world.take(Op::PullEnd { fetch, key: 10, state: WHOLE });
		if !has_next {
			pull(&mut world, fetch, 25, 10, WHOLE);
		}
		world.take(Op::FinishFetch { fetch, is_failed: false });
		let _ = take_fetches(&mut world);
		got.extend(poll_all(&mut world, 3));
		assert!(!keys_of(&got).contains(&10), "{got:?}");

		// The group did hold the time, and comes whole from a fetch that says so.
		let (fetch, span) = one_fetch(&mut world);
		assert_eq!(span.from, Start::Time(20));
		let End::Before(end) = span.end else { panic!("{span:?}") };
		world.take(Op::Resolve { fetch, start: Some(10), end: Some(end), largest: Some(1000) });
		world.take(Op::PullOpen { fetch, key: 10, prev: Prev::Group(0), frame_start: 0 });
		for index in 0..12 {
			world.take(Op::PullFrame { fetch, key: 10, index, len: 256 });
			let _ = take_fetches(&mut world);
			got.extend(poll_all(&mut world, 3));
			let _ = take_fetches(&mut world);
		}
		world.take(Op::PullEnd { fetch, key: 10, state: WHOLE });
		world.take(Op::FinishFetch { fetch, is_failed: false });
		let _ = take_fetches(&mut world);
		got.extend(poll_all(&mut world, 3));
		assert!(got.contains(&Got::End { key: 10, frames: 12, state: WHOLE }), "{has_next}: {got:?}");
		assert_eq!(keys_of(&got).iter().filter(|&&key| key == 25).count(), 1, "{got:?}");
		assert_eq!(got.last(), Some(&Got::Finished), "{has_next}: {got:?}");
		assert!(world.close());
	}

	// Only the last of many that are before the time may hold it.
	let (mut world, fetch) = start(500, 600);
	let mut got = Vec::new();
	for key in 10..50 {
		let prev = if key == 10 { 0 } else { key - 1 };
		world.take(Op::PullOpen { fetch, key, prev: Prev::Group(prev), frame_start: 0 });
		world.take(Op::PullFrame { fetch, key, index: 0, len: 32 });
		world.take(Op::PullEnd { fetch, key, state: WHOLE });
		let _ = take_fetches(&mut world);
		got.extend(poll_all(&mut world, 3));
		let _ = take_fetches(&mut world);
		assert_eq!(world.take(Op::IsPullPaused { fetch }), Reply::Pause(bridge_cases::Pause::None), "{key}");
	}
	world.take(Op::FinishFetch { fetch, is_failed: false });
	let _ = take_fetches(&mut world);
	got.extend(poll_all(&mut world, 3));
	// What is between that and the time is still to be proven empty.
	let (fetch, span) = one_fetch(&mut world);
	assert_eq!((span.from, span.end), (Start::Key(50), End::Before(500)));
	world.take(Op::Resolve { fetch, start: None, end: Some(500), largest: Some(1000) });
	world.take(Op::FinishFetch { fetch, is_failed: false });
	let _ = take_fetches(&mut world);
	got.extend(poll_all(&mut world, 3));
	assert_eq!(keys_of(&got), [49]);
	assert_eq!(got.last(), Some(&Got::Finished));
	assert!(world.close());
}

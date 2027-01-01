//! A track that goes on over another route, on the translated crates themselves.

mod net;

use bridge_cases::{Cut, Finish, Got, Join, Op, Order, Prev, Reply, Sent, State, Stop, To};
use net::{Body, Net, calls, drain, ending, few, live, opened, want};

const BIG: u64 = 1 << 20;

/// Node 0 publishes, 1 and 2 are relays, and 3 reads by way of 1 as long as that works. The sessions, but for the one to 1:
const TO_B: usize = 1;
const BY_A: usize = 2;
const BY_B: usize = 3;

fn diamond(capacities: [u64; 4]) -> Net {
	let mut net = Net::new(&capacities);
	net.connect(0, 1, 1);
	net.connect(0, 2, 1);
	net.connect(1, 3, 2);
	net.connect(2, 3, 5);
	net
}

/// How the route by way of A ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum End {
	Goaway,
	Cut,
	Retracted,
	Stalled,
	Better,
}

const ENDS: [End; 5] = [End::Goaway, End::Cut, End::Retracted, End::Stalled, End::Better];

fn end(net: &mut Net, end: End) {
	match end {
		End::Goaway => net.goaway(BY_A, 1),
		End::Cut => net.cut(BY_A),
		End::Retracted => net.retract(BY_A, 1, false),
		// It sends nothing for longer than the monitor waits.
		End::Stalled => (0..12).for_each(|_| net.advance(1000)),
		End::Better => net.announce(BY_B, 2, 1),
	}
}

/// A catalog's group 0 stays open for as long as the broadcast lasts, and a video group is cut in its middle. Either way no frame
/// is sent twice, least of all the first one.
#[test]
fn an_open_group_goes_on() {
	for (group, had) in few([(7, 12), (7, 1), (7, 0), (0, 100)]) {
		for how in few(ENDS) {
			for warm in few([false, true]) {
				let mut net = diamond([BIG; 4]);
				for key in 0..group {
					net.group(key, 3);
				}
				net.open(group);
				net.frames(group, had);
				let viewer = net.view(3, want(Join::Latest));
				if warm {
					net.view(2, want(Join::Latest));
				}
				net.run();
				assert_eq!(net.route(3), To::Peer(1));
				end(&mut net, how);
				net.run();
				net.frames(group, 5);
				net.run();
				assert_eq!(net.subscribed(BY_B), [Some((group, had))], "{how:?}");
				assert_eq!(net.sent_live(BY_B, group), Vec::from_iter(had..had + 5), "{how:?}");
				net.finish_group(group);
				net.group(group + 1, 3);
				net.run();
				net.expect(viewer, group..group + 2);
				assert_eq!(net.sent_live(BY_A, group + 1), [0; 0]);
				net.close();
			}
		}
	}
}

/// The old route brings two more frames while the new one is asked, so both bring them.
#[test]
fn frames_that_both_bring_count_once() {
	let mut net = diamond([BIG; 4]);
	net.open(0);
	net.frames(0, 4);
	let viewer = net.view(3, want(Join::Latest));
	net.run();
	net.hold_link(BY_B, 3, true);
	net.goaway(BY_A, 1);
	net.run();
	net.frames(0, 2);
	net.run();
	assert_eq!(net.got(viewer).groups[&0].frames, 6);
	net.hold_link(BY_B, 3, false);
	net.run();
	assert_eq!(net.sent_live(BY_B, 0), [4, 5]);
	net.frames(0, 2);
	net.finish_group(0);
	net.run();
	assert_eq!(net.sent_live(BY_B, 0), [4, 5, 6, 7]);
	assert_eq!(net.sent_live(BY_A, 0), Vec::from_iter(0..6));
	net.expect(viewer, [0]);
	net.close();
}

/// The new route is behind the old one, so it waits for the frame that it was asked for.
#[test]
fn a_route_that_is_behind_catches_up() {
	let mut net = diamond([BIG; 4]);
	net.open(5);
	net.frames(5, 2);
	let viewer = net.view(3, want(Join::Latest));
	net.view(2, want(Join::Latest));
	net.run();
	net.hold_link(TO_B, 2, true);
	net.frames(5, 6);
	net.run();
	net.goaway(BY_A, 1);
	net.run();
	assert_eq!(net.subscribed(BY_B), [Some((5, 8))]);
	assert_eq!(net.sent_live(BY_B, 5), [0; 0]);
	// The old one goes on until then.
	net.frames(5, 1);
	net.run();
	assert_eq!(net.got(viewer).groups[&5].frames, 9);
	net.hold_link(TO_B, 2, false);
	net.run();
	net.frames(5, 1);
	net.finish_group(5);
	net.run();
	net.expect(viewer, [5]);
	assert_eq!(net.sent_live(BY_B, 5), [8, 9]);
	net.close();
}

/// Relay B never had the track, and asks for the same position itself. Its live group lacks a start, so its cache never has it, and
/// whoever wants all of that group gets it with a fetch.
#[test]
fn a_cold_relay_never_caches_half_a_group() {
	for how in few(ENDS) {
		let mut net = diamond([BIG; 4]);
		net.open(3);
		net.frames(3, 6);
		let viewer = net.view(3, want(Join::Latest));
		net.run();
		end(&mut net, how);
		net.run();
		net.frames(3, 1);
		net.run();
		assert_eq!(net.subscribed(TO_B), [Some((3, 6))], "{how:?}");
		let late = net.view(2, want(Join::Latest));
		net.run();
		net.frames(3, 1);
		net.finish_group(3);
		net.run();
		net.expect(viewer, [3]);
		assert_eq!(net.sent_live(TO_B, 3), [6, 7]);
		let past = net.view(2, ending(Join::Oldest, Stop::Key(3)));
		net.group(4, 1);
		net.run();
		net.expect(past, [3]);
		let it = net.got(late).groups[&3];
		assert_eq!(it.frames, 8, "{how:?} {it:?}");
		net.close();
	}
}

/// The route breaks, and no other one has the group: what came of it stays, cut, and the track goes on with the next.
#[test]
fn a_group_that_no_route_has_is_cut() {
	for passes_over in [false, true] {
		let mut net = Net::new(&[BIG]);
		net.take(0, Op::Unpublish);
		let peers = [1, 5].map(|cost| {
			let Reply::Peer(peer) = net.take(0, Op::Connect) else {
				unreachable!()
			};
			net.take(0, Op::Announce { peer, node: 40 + peer, cost });
			peer
		});
		let viewer = 7;
		net.take(0, Op::Read { reader: viewer, want: want(Join::Latest) });
		let mut calls = calls(&mut net);
		assert_eq!(calls.pop(), Some((0, Some(peers[0]), None)));
		opened(&mut net, 0, Some(3));
		assert_eq!(net.take(0, Op::Poll { reader: viewer }), Reply::Got(Got::Pending));
		net.take(0, Op::Open { source: 0, key: 3, prev: Prev::Group(2), first: 0 });
		for index in 0..5 {
			net.take(0, Op::Frame { source: 0, key: 3, index, len: 40 });
		}
		let mut got = drain(&mut net, viewer);
		net.take(0, Op::Leave { peer: peers[0] });
		net.take(0, Op::Closed { source: 0 });
		assert_eq!(self::calls(&mut net), [(2, Some(peers[1]), Some((3, 5)))]);
		if passes_over {
			opened(&mut net, 2, Some(4));
		} else {
			opened(&mut net, 2, Some(3));
			net.take(0, Op::Drop { source: 2, start: 3, end: 4 });
		}
		net.take(0, Op::Open { source: 2, key: 4, prev: Prev::Group(3), first: 0 });
		net.take(0, Op::Frame { source: 2, key: 4, index: 0, len: 40 });
		net.take(0, Op::EndGroup { source: 2, key: 4, finish: net::COMPLETE });
		got.extend(drain(&mut net, viewer));
		let cut = State::Incomplete(Cut::Truncated);
		assert!(got.contains(&Got::End { key: 3, frames: 5, state: cut }), "{got:?}");
		assert!(got.contains(&Got::Open { key: 4, frame: 0 }), "{got:?}");
		// The cache has it for whoever can't get it whole.
		assert_eq!(net.cached(0), [(3, 5, cut), (4, 1, State::Complete { end_ts: None })]);
		net.close();
	}
}

/// moq-dev/moq#9627: a source that goes away isn't the end of the track. Its readers wait until there is a route again.
#[test]
fn a_source_that_closes_is_no_end() {
	for hops in few(2..4) {
		for how in few([End::Cut, End::Retracted]) {
			let mut net = Net::chain(&vec![BIG; hops]);
			net.open(0);
			net.frames(0, 3);
			let viewer = net.view(hops - 1, want(Join::Latest));
			net.run();
			// The first session, so that relays behind it lose their route too.
			match how {
				End::Cut => net.cut(0),
				_ => net.retract(0, 0, false),
			}
			for link in 1..hops - 1 {
				net.retract(link, link, false);
			}
			net.run();
			net.frames(0, 2);
			net.run();
			let it = net.got(viewer);
			// A session that still works brings what it can.
			let had = if how == End::Cut { 3 } else { 5 };
			assert_eq!((it.over, it.groups[&0].frames, it.groups[&0].state), (None, had, None), "{how:?}");
			match how {
				End::Cut => {
					net.connect(0, 1, 1);
				}
				_ => net.announce(0, 0, 1),
			}
			for link in 1..hops - 1 {
				net.announce(link, link, 1);
			}
			net.run();
			net.finish_group(0);
			net.group(1, 1);
			net.run();
			net.expect(viewer, 0..2);
			net.close();
		}
	}
}

/// The other half of it: a relay that refuses the track on a session that is fine ends it for its readers, and whoever comes later
/// asks again.
#[test]
fn a_refusal_is_the_end() {
	for had in [0, 3] {
		let mut net = Net::chain(&[BIG, BIG]);
		net.open(0);
		net.frames(0, had);
		let viewer = net.view(1, want(Join::Latest));
		net.run();
		net.take(1, Op::Failed { source: 0 });
		net.settle(1);
		net.run();
		assert_eq!(net.got(viewer).over, Some(Got::Failed));
		let it = net.got(viewer).groups[&0];
		assert_eq!(it.state, Some(State::Incomplete(Cut::Truncated)));
		let next = net.view(1, want(Join::Latest));
		net.run();
		net.frames(0, 1);
		net.finish_group(0);
		net.group(1, 1);
		net.run();
		assert_eq!(net.subscribed(0).len(), 2);
		assert!(net.got(next).groups.contains_key(&1), "{:?}", net.got(next).over);
		net.close();
	}
}

/// A route of this process that is withdrawn has its readers wait, and one that ended has them end.
#[test]
fn a_withdrawn_route_is_waited_for() {
	let mut net = Net::chain(&[BIG, BIG]);
	net.group(0, 2);
	net.take(0, Op::Unpublish);
	net.settle(0);
	net.retract(0, 0, false);
	let early = net.view(0, want(Join::Oldest));
	let behind = net.view(1, want(Join::Oldest));
	net.run();
	for viewer in [early, behind] {
		assert_eq!((net.got(viewer).over, net.got(viewer).keys().len()), (None, 0));
	}
	net.take(0, Op::Publish);
	net.settle(0);
	net.announce(0, 0, 1);
	net.run();
	net.group(1, 1);
	net.run();
	for viewer in [early, behind] {
		net.expect(viewer, 0..2);
	}
	net.close();

	let mut net = Net::chain(&[BIG]);
	net.take(0, Op::Unpublish);
	net.settle(0);
	let viewer = net.view(0, want(Join::Latest));
	net.run();
	assert_eq!(net.got(viewer).over, None);
	net.take(0, Op::EndBroadcast);
	net.settle(0);
	net.run();
	assert_eq!(net.got(viewer).over, Some(Got::Failed));
	net.close();
}

/// Only the publisher's own process knows that no more of a group exists. A cache there has it, and one behind asks for it again,
/// since for all that it knows the stream was cut on the way.
#[test]
fn what_the_publisher_cut_is_final_only_there() {
	for hops in few(2..4) {
		let mut net = Net::chain(&vec![BIG; hops]);
		net.open(0);
		net.frames(0, 3);
		for node in 0..hops {
			net.view(node, want(Join::Latest));
		}
		net.run();
		net.abort_group(0);
		net.group(1, 1);
		net.run();
		let declared = State::Incomplete(Cut::Declared);
		let truncated = State::Incomplete(Cut::Truncated);
		assert_eq!(net.cached(0)[0], (0, 3, declared));
		for node in 1..hops {
			assert_eq!(net.cached(node)[0], (0, 3, truncated));
		}
		let past = net.view(hops - 1, ending(Join::Oldest, Stop::Key(0)));
		net.run();
		assert_eq!(net.got(past).groups[&0].frames, 3);
		assert_eq!(net.got(past).over, Some(Got::Finished));
		// It went all the way to the publisher's process, and no further.
		// The group may have been open when that was answered, so the reader asks once more, and not again.
		for link in 0..hops - 1 {
			assert_eq!(net.fetched_over(link).len(), 2);
		}
		net.close();
	}
}

/// Origin -> R1 -> R2. R1 loses its upstream in the middle of a group, and R2 only sees the stream end. Both can still get all of it,
/// and what they had serves whoever asks while they can't.
#[test]
fn a_cut_group_is_made_whole() {
	for hops in few(2..4) {
		for heals in [false, true] {
			let mut capacities = vec![BIG; hops];
			capacities[0] = 0;
			let mut net = Net::chain(&capacities);
			let last = hops - 1;
			net.open(0);
			net.frames(0, 3);
			let viewer = net.view(last, want(Join::Latest));
			net.run();
			// Nobody else brings it, and the relay gives up on it.
			net.take(1, Op::Failed { source: 0 });
			net.settle(1);
			net.run();
			assert_eq!(net.got(viewer).groups[&0].state, Some(State::Incomplete(Cut::Truncated)));
			let cut = (0, 3, State::Incomplete(Cut::Truncated));
			for node in 1..hops {
				assert_eq!(net.cached(node), [cut], "{node}");
			}
			net.frames(0, 4);
			net.finish_group(0);
			if !heals {
				net.truth.broken = Some((0, 1));
			}
			let past = net.view(last, ending(Join::Oldest, Stop::Key(0)));
			net.run();
			let it = net.got(past);
			if heals {
				net.expect(past, [0]);
				for node in 1..hops {
					assert_eq!(net.cached(node), [(0, 7, State::Complete { end_ts: None })], "{node}");
				}
			} else {
				assert_eq!((it.groups[&0].frames, it.groups[&0].state), (3, Some(cut.2)), "{:?}", it.over);
			}
			net.close();
		}
	}
}

/// Two relays that each have the other for a neighbour. The one that asks its neighbour has to answer it from elsewhere, or not at
/// all, and never from what it asks it for.
#[test]
fn relays_never_ask_in_a_circle() {
	for dies in few([true, false]) {
		// 1 and 2 have a session with each other, and each one with the publisher.
		let mut net = Net::new(&[BIG; 4]);
		let first = net.connect(0, 1, 9);
		net.connect(0, 2, 1);
		let between = net.join(1, 2);
		net.announce(between, 2, 1);
		net.announce(between, 1, 20);
		net.connect(1, 3, 1);
		net.group(0, 2);
		net.open(1);
		net.frames(1, 2);
		let viewers = [1, 2, 3].map(|node| net.view(node, want(Join::Oldest)));
		net.run();
		assert_eq!(net.subscribed(first).len(), 0);
		// Now 2 has no other way than by 1, which comes by 2.
		net.retract(1, 0, false);
		net.run();
		// For 2, and for itself, which now has no other way either.
		assert_eq!(net.subscribed(first).len(), 2);
		net.frames(1, 1);
		if dies {
			net.retract(between, 2, false);
		}
		net.run();
		net.frames(1, 1);
		net.finish_group(1);
		net.group(2, 1);
		net.run();
		for viewer in viewers {
			net.expect(viewer, 0..3);
		}
		net.close();
	}
}

/// A server that has nothing for a peer says which groups it passes over.
#[test]
fn a_position_that_is_gone_is_dropped() {
	let mut net = Net::chain(&[BIG, BIG]);
	for key in 0..4 {
		net.group(key, 2);
	}
	net.view(1, want(live(0)));
	net.run();
	let Reply::Peer(peer) = net.take(1, Op::Connect) else {
		unreachable!()
	};
	let op = Op::Serve {
		sub: 90,
		peer,
		start: Some((1, 1)),
		priority: 0,
		max_delay: None,
	};
	net.take(1, op);
	let mut sent = Vec::new();
	while let Reply::Sent(it) = net.take(1, Op::Next { sub: 90 }) {
		if it == Sent::Pending {
			break;
		}
		sent.push(it);
	}
	assert!(matches!(sent[0], Sent::Ok { live_key: Some(3), .. }), "{sent:?}");
	assert_eq!(sent[1], Sent::Drop { start: 1, end: 3 });
	assert_eq!(sent.last(), Some(&Sent::End { key: 3, finish: Finish::Whole { end_ts: None } }));
	net.take(1, Op::Unserve { sub: 90 });
	net.close();
}

/// Whichever stream goes first, and whenever a route ends, a reader gets each group once and whole. Only where a session broke may
/// a group that was open end early, and then it says so: the other relay may have joined too late to have it.
#[test]
fn any_order_of_streams() {
	let seeds: u64 = std::env::var("SEEDS").map_or(if cfg!(miri) { 2 } else { 3000 }, |it| it.parse().unwrap());
	// SEED=8 repeats one alone, and SEEDS=100000 runs more.
	if let Ok(seed) = std::env::var("SEED") {
		any_order(seed.parse().unwrap());
		return;
	}
	let workers = if cfg!(miri) { 1 } else { std::env::var("WORKERS").map_or(8, |it| it.parse().unwrap()) };
	let (mut groups, mut cuts, mut failed) = (0, 0, Vec::new());
	std::thread::scope(|scope| {
		let run = |worker: u64| {
			let one = |seed: u64| (seed, std::panic::catch_unwind(|| any_order(seed)));
			(worker..seeds).step_by(workers).map(one).collect::<Vec<_>>()
		};
		let threads: Vec<_> = (0..workers as u64).map(|worker| scope.spawn(move || run(worker))).collect();
		for (seed, outcome) in threads.into_iter().flat_map(|it| it.join().unwrap()) {
			match outcome {
				Ok(it) => (groups, cuts) = (groups + it.0, cuts + it.1),
				Err(_) => failed.push(seed),
			}
		}
	});
	failed.sort();
	assert!(failed.is_empty(), "failed for the seeds {failed:?}");
	println!("{groups} groups, and {cuts} cut");
	assert!(cuts * 100 < groups, "{cuts} of {groups}");
}

/// The groups that were whole, and those that were cut.
fn any_order(seed: u64) -> (usize, usize) {
	let (mut groups, mut cuts) = (0, 0);
	let mut net = diamond([BIG, [0, BIG][seed as usize % 2], BIG, [BIG, 0][seed as usize / 2 % 2]]);
	net.shuffle(seed + 1);
	if seed % 4 == 3 {
		net.losses = Some(6);
	}
	let mut viewers = Vec::new();
	let mut key = 0;
	net.open(0);
	net.frames(0, 1);
	let mut ends: Vec<End> = Vec::new();
	for _ in 0..60 {
		match net.random(12) {
			0 => {
				net.finish_group(key);
				key += 1 + net.random(2) as u64;
				net.open(key);
				net.frames(key, 1);
			}
			1..=3 => net.frames(key, 1),
			4 if viewers.len() < 6 => {
				let start = [Join::Latest, live(2), Join::Oldest, Join::Time(key / 2)][net.random(4)];
				let node = 1 + net.random(3);
				let from = net.truth.latest().unwrap();
				let mut want = want(start);
				if seed % 3 > 0 {
					let to = (from + net.random(4) as u64).saturating_sub(1);
					let ends = [
						Stop::Never,
						Stop::Latest,
						Stop::BeforeLatest,
						Stop::Key(to),
						Stop::BeforeKey(to),
						Stop::Time(to),
					];
					want.end = ends[net.random(ends.len())];
					want.order = [Order::Ascending, Order::Descending][net.random(2)];
					want.max_delay = [None, None, Some(2)][net.random(3)];
				}
				viewers.push((net.view(node, want), from));
			}
			10 if seed % 3 > 0 => {
				let millis = 1 + net.random(3) as u64;
				net.advance(millis);
			},
			11 if !viewers.is_empty() => {
				// One that starts live looks further back then.
				let (viewer, _) = viewers[net.random(viewers.len())];
				let order = net.got(viewer).want.order;
				net.update(viewer, 1, order, None);
			}
			5 if ends.len() < 2 && net.random(4) == 0 => {
				let how = ENDS[net.random(ENDS.len())];
				let is_over = |it: &End| matches!(it, End::Cut);
				if !ends.iter().any(is_over) {
					end(&mut net, how);
					ends.push(how);
				}
			}
			_ => {
				for _ in 0..net.random(30) {
					net.step();
				}
			}
		}
	}
	net.finish_group(key);
	net.end_track();
	net.run();
	for (viewer, from) in viewers {
		match net.is_whole(viewer, from, ends.contains(&End::Cut)) {
			Ok(it) => (groups, cuts) = (groups + it.0, cuts + it.1),
			Err(what) => {
				let it = net.got(viewer);
				panic!(
					"{what}: {seed} {ends:?} {viewer} of {} {:?} at {from}: {:?} {:?} {:?}",
					it.node,
					it.want,
					it.keys(),
					it.dropped,
					it.over
				);
			}
		}
	}
	// Nor did anything come twice over one session.
	for link in [BY_A, BY_B] {
		let mut subs = 0;
		subs += net.of(link).filter(|it| matches!(it, Body::Subscribe { .. })).count();
		assert!(subs <= 3, "{subs} subscriptions over {link}: {ends:?} {seed}");
	}
	net.close();
	(groups, cuts)
}

/// Handover after a peer source ends a group with `Finish::Closed`:
/// - the group stays open for the second source to bring more frames and finish with `Finish::Whole`;
/// - if the second source brings more frames and is cut (`Finish::Cut`), the group ends with `Cause::Truncated` (`Finish::Cut`);
/// - if the second source brings no further frames (drops the group), the most-progressed source's `Finish::Closed` wins
///   (`Sent::End { finish: Finish::Closed }`), the cache stores `Cut::Truncated`, and a late reader still asks upstream.
#[test]
fn handover_after_peer_closed_still_completes() {
	#[derive(Clone, Copy)]
	enum Second {
		Whole,
		MoreThenCut,
		Drops,
	}
	for second in [Second::Whole, Second::MoreThenCut, Second::Drops] {
		let mut net = Net::new(&[BIG]);
		net.take(0, Op::Unpublish);
		let peers = [1, 5].map(|cost| {
			let Reply::Peer(peer) = net.take(0, Op::Connect) else { unreachable!() };
			net.take(0, Op::Announce { peer, node: 40 + peer, cost });
			peer
		});
		let viewer = 7;
		let sub = 90;
		let Reply::Peer(down_peer) = net.take(0, Op::Connect) else { unreachable!() };
		net.take(0, Op::Read { reader: viewer, want: want(Join::Latest) });
		net.take(0, Op::Serve { sub, peer: down_peer, start: None, priority: 0, max_delay: None });
		let first_call = calls(&mut net);
		assert_eq!(first_call, [(0, Some(peers[0]), None)]);
		opened(&mut net, 0, Some(3));
		net.take(0, Op::Open { source: 0, key: 3, prev: Prev::Group(2), first: 0 });
		for index in 0..3 {
			net.take(0, Op::Frame { source: 0, key: 3, index, len: 40 });
		}
		let mut got = drain(&mut net, viewer);

		// Start handover to peer 1 (lower cost route) while group 3 is still open.
		net.take(0, Op::Announce { peer: peers[1], node: 40 + peers[1], cost: 0 });
		assert_eq!(calls(&mut net), [(2, Some(peers[1]), Some((3, 3)))]);

		// Drain downstream server so it opens group 3 before it ends.
		let mut sent = Vec::new();
		while let Reply::Sent(it) = net.take(0, Op::Next { sub }) {
			if it == Sent::Pending {
				break;
			}
			sent.push(it);
		}

		// Peer 0 ends group 3 cleanly without claiming completion (`Finish::Closed`).
		net.take(0, Op::EndGroup { source: 0, key: 3, finish: Finish::Closed });
		got.extend(drain(&mut net, viewer));
		// Handover source (peer 1) may still finish group 3, so it MUST NOT have ended yet!
		assert!(
			!got.iter().any(|it| matches!(it, Got::End { key: 3, .. })),
			"Finish::Closed must not prematurely end group during handover: {got:?}"
		);

		opened(&mut net, 2, Some(3));
		match second {
			Second::Whole => {
				net.take(0, Op::Open { source: 2, key: 3, prev: Prev::Group(2), first: 3 });
				for index in 3..6 {
					net.take(0, Op::Frame { source: 2, key: 3, index, len: 40 });
				}
				net.take(0, Op::EndGroup { source: 2, key: 3, finish: net::COMPLETE });
			}
			Second::MoreThenCut => {
				net.take(0, Op::Open { source: 2, key: 3, prev: Prev::Group(2), first: 3 });
				for index in 3..5 {
					net.take(0, Op::Frame { source: 2, key: 3, index, len: 40 });
				}
				net.take(0, Op::EndGroup { source: 2, key: 3, finish: Finish::Cut });
			}
			Second::Drops => {
				net.take(0, Op::Drop { source: 2, start: 3, end: 4 });
			}
		}
		got.extend(drain(&mut net, viewer));
		while let Reply::Sent(it) = net.take(0, Op::Next { sub }) {
			if it == Sent::Pending {
				break;
			}
			sent.push(it);
		}

		match second {
			Second::Whole => {
				let whole = State::Complete { end_ts: None };
				assert!(got.contains(&Got::End { key: 3, frames: 6, state: whole }), "{got:?}");
				assert_eq!(net.cached(0), [(3, 6, whole)]);
				assert!(sent.contains(&Sent::End { key: 3, finish: net::COMPLETE }), "{sent:?}");
			}
			Second::MoreThenCut => {
				let cut = State::Incomplete(Cut::Truncated);
				assert!(got.contains(&Got::End { key: 3, frames: 5, state: cut }), "{got:?}");
				assert_eq!(net.cached(0), [(3, 5, cut)]);
				assert!(
					sent.contains(&Sent::End { key: 3, finish: Finish::Cut }),
					"cut after further progress must emit Finish::Cut: {sent:?}"
				);
			}
			Second::Drops => {
				let cut = State::Incomplete(Cut::Truncated);
				assert!(got.contains(&Got::End { key: 3, frames: 3, state: cut }), "{got:?}");
				assert_eq!(net.cached(0), [(3, 3, cut)]);
				assert!(
					sent.contains(&Sent::End { key: 3, finish: Finish::Closed }),
					"most-progressed source closed cleanly, so downstream must observe Finish::Closed: {sent:?}"
				);
				// Late reader joining after `Cause::Closed` must still ask upstream (`is_cut` returns true).
				let late = 8;
				net.take(0, Op::Read { reader: late, want: ending(Join::Latest, Stop::Key(3)) });
				let _ = drain(&mut net, late);
				assert!(
					matches!(net.take(0, Op::Fetch), Reply::Fetch(Some(_))),
					"late reader must fetch upstream for Cause::Closed group"
				);
			}
		}
		net.take(0, Op::Unserve { sub });
		net.close();
	}
}

/// Once `Line::is_over()` becomes true via `end`, `skip`, or `drop_groups`, `TrackBridge` unfollows the health monitor
/// so elapsed time after track end never triggers false stall probes or penalizes the finished source's route.
/// Conversely, while `ending` is set but `!is_over()`, the active source must remain monitored and reroute on stall.
#[test]
fn monitor_unfollows_on_track_end_via_end_skip_drop_and_keeps_watching_before_over() {
	#[derive(Clone, Copy, Debug)]
	enum FinishBy {
		EndGroup,
		Skip,
		Drop,
		StallBeforeOver,
	}
	for how in [FinishBy::EndGroup, FinishBy::Skip, FinishBy::Drop, FinishBy::StallBeforeOver] {
		let mut net = Net::new(&[BIG]);
		net.take(0, Op::Unpublish);
		let peers = [1, 5].map(|cost| {
			let Reply::Peer(peer) = net.take(0, Op::Connect) else { unreachable!() };
			net.take(0, Op::Announce { peer, node: 40 + peer, cost });
			peer
		});
		let viewer = 7;
		net.take(0, Op::Read { reader: viewer, want: want(Join::Latest) });
		assert_eq!(calls(&mut net), [(0, Some(peers[0]), None)], "{how:?}");
		opened(&mut net, 0, Some(0));
		net.take(0, Op::Open { source: 0, key: 0, prev: Prev::First, first: 0 });
		net.take(0, Op::Frame { source: 0, key: 0, index: 0, len: 40 });
		let _ = drain(&mut net, viewer);
		assert_eq!(net.route(0), To::Peer(peers[0]), "{how:?}");

		// Bring up a second source (`peers[1]`, source 2) via a temporary better-cost route so we can have
		// `ending.is_some()` from source 2 while source 0 (`peers[0]`) is still active and owes group 0 (`!is_over()`).
		net.take(0, Op::Announce { peer: peers[1], node: 40 + peers[1], cost: 0 });
		assert_eq!(calls(&mut net), [(2, Some(peers[1]), Some((0, 1)))], "{how:?}");
		// Source 2 opens past group 0 and finishes: `ending.is_some()` is now set while `!is_over()`.
		match how {
			FinishBy::EndGroup | FinishBy::StallBeforeOver => {
				opened(&mut net, 2, Some(1));
				net.take(0, Op::Finish { source: 2, last_key: Some(0) });
			}
			FinishBy::Skip | FinishBy::Drop => {
				opened(&mut net, 2, Some(2));
				net.take(0, Op::Finish { source: 2, last_key: Some(1) });
			}
		}
		// Restore peer 0 as preferred cost; `source 2` is left, `ending` stays set, and `peers[0]` remains active.
		net.take(0, Op::Announce { peer: peers[1], node: 40 + peers[1], cost: 5 });
		assert_eq!(net.route(0), To::Peer(peers[0]), "{how:?}");
		let _ = calls(&mut net);

		match how {
			FinishBy::EndGroup => {
				net.take(0, Op::EndGroup { source: 0, key: 0, finish: net::COMPLETE });
			}
			FinishBy::Skip => {
				net.take(0, Op::EndGroup { source: 0, key: 0, finish: net::COMPLETE });
				net.take(0, Op::Skip { source: 0, key: 1, prev: Prev::Group(0) });
			}
			FinishBy::Drop => {
				net.take(0, Op::EndGroup { source: 0, key: 0, finish: net::COMPLETE });
				net.take(0, Op::Drop { source: 0, start: 1, end: 2 });
			}
			FinishBy::StallBeforeOver => {}
		}
		let _ = drain(&mut net, viewer);

		// Advance past the monitor's stall timeout.
		(0..12).for_each(|_| {
			net.take(0, Op::Advance(1000));
		});

		match how {
			FinishBy::EndGroup | FinishBy::Skip | FinishBy::Drop => {
				assert_eq!(
					net.route(0),
					To::Peer(peers[0]),
					"monitor must not penalize finished source after track ended via {how:?}"
				);
				assert_eq!(calls(&mut net), [], "no reroute expected after track ended via {how:?}");
			}
			FinishBy::StallBeforeOver => {
				assert_eq!(
					net.route(0),
					To::Peer(peers[1]),
					"monitor must still detect stall and penalize peer 0 while !is_over()"
				);
				assert_eq!(
					calls(&mut net),
					[(4, Some(peers[1]), Some((0, 1)))],
					"bridge must reroute to peer 1 while !is_over()"
				);
			}
		}
		net.close();
	}
}

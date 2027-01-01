//! What random traffic seldom comes by, on the translated crates themselves.

mod net;

use bridge_cases::{Action as Fetch, Cut, End, Got, Join, Op, Order, Prev, Reply, Sent, Span, Start, State};
use net::{Net, calls, drain, fetches, neighbour, opened, want};

const BIG: u64 = 1 << 24;

/// A relay with one neighbour, and a viewer that has yet to get anything. Its source is number 0.
fn relay(want: bridge_cases::Want) -> Net {
	let mut net = Net::new(&[BIG]);
	net.take(0, Op::Unpublish);
	neighbour(&mut net, 1);
	net.take(0, Op::Read { reader: 7, want });
	assert_eq!(calls(&mut net).len(), 1);
	net
}

fn group(net: &mut Net, source: u64, key: u64, prev: Prev) {
	net.take(0, Op::Open { source, key, prev, first: 0 });
	net.take(0, Op::Frame { source, key, index: 0, len: 40 });
	net.take(0, Op::EndGroup { source, key, finish: net::COMPLETE });
}

/// The last group is lost, and no later one proves it. The track is over all the same, and the viewer hears what it lacks.
#[test]
fn a_track_ends_without_its_last_group() {
	for is_told in [true, false] {
		let mut it = want(Join::Latest);
		it.max_delay = Some(100);
		let mut net = relay(it);
		opened(&mut net, 0, Some(3));
		group(&mut net, 0, 3, Prev::Group(2));
		let mut got = drain(&mut net, 7);
		if is_told {
			net.take(0, Op::Drop { source: 0, start: 4, end: 5 });
		}
		net.take(0, Op::Finish { source: 0, last_key: Some(4) });
		got.extend(drain(&mut net, 7));
		assert!(got.contains(&Got::Dropped { start: 4, end: 5 }), "{got:?}");
		assert_eq!(got.last(), Some(&Got::Finished), "{got:?}");
		net.close();
	}
}

/// A drop names a group whose stream is open. What came of it stands, and the rest still comes.
#[test]
fn a_drop_leaves_open_streams_alone() {
	let mut net = relay(want(Join::Latest));
	opened(&mut net, 0, Some(3));
	net.take(0, Op::Open { source: 0, key: 3, prev: Prev::Group(2), first: 0 });
	net.take(0, Op::Frame { source: 0, key: 3, index: 0, len: 40 });
	net.take(0, Op::Drop { source: 0, start: 2, end: 4 });
	net.take(0, Op::Frame { source: 0, key: 3, index: 1, len: 40 });
	net.take(0, Op::EndGroup { source: 0, key: 3, finish: net::COMPLETE });
	let got = drain(&mut net, 7);
	let state = State::Complete { end_ts: None };
	assert_eq!(got, [Got::Open { key: 3, frame: 0 }, Got::End { key: 3, frames: 2, state }]);
	net.close();
}

/// Each group says that one before it is missing. The relay remembers so many of those at most, and gives up the oldest, which
/// the viewer hears.
#[test]
fn a_broadcast_full_of_holes_is_bounded() {
	let count = if cfg!(miri) { 20 } else { 400 };
	let mut it = want(Join::Latest);
	it.max_delay = Some(100);
	let mut net = relay(it);
	opened(&mut net, 0, Some(0));
	let mut got = Vec::new();
	for at in 0..count {
		let prev = if at == 0 { Prev::First } else { Prev::Group(at * 2 - 1) };
		group(&mut net, 0, at * 2, prev);
		got.extend(drain(&mut net, 7));
	}
	net.take(0, Op::Finish { source: 0, last_key: Some((count - 1) * 2) });
	got.extend(drain(&mut net, 7));
	assert_eq!(got.last(), Some(&Got::Finished));
	for at in 1..count {
		let key = at * 2 - 1;
		assert!(got.iter().any(|it| matches!(it, Got::Dropped { start, end } if (*start..*end).contains(&key))), "{key}");
	}
	net.close();
}

/// Two hundred spans that won't come, and a viewer that looks only then. It hears of each group that it lacks.
#[test]
fn many_drops_become_few() {
	let mut it = want(Join::Latest);
	it.max_delay = Some(100);
	let mut net = relay(it);
	opened(&mut net, 0, Some(0));
	group(&mut net, 0, 0, Prev::First);
	let mut got = drain(&mut net, 7);
	for at in 0..200 {
		net.take(0, Op::Drop { source: 0, start: 1 + at * 2, end: 2 + at * 2 });
	}
	group(&mut net, 0, 400, Prev::Unknown);
	got.extend(drain(&mut net, 7));
	for at in 0..200 {
		let key = 1 + at * 2;
		assert!(got.iter().any(|it| matches!(it, Got::Dropped { start, end } if (*start..*end).contains(&key))), "{key}");
	}
	assert!(got.contains(&Got::Open { key: 400, frame: 0 }));
	net.close();
}

/// The second line comes and goes with its peer. What a late packet of the old one says must not reach the new one.
#[test]
fn sources_are_never_numbered_twice() {
	let mut net = Net::new(&[BIG]);
	net.take(0, Op::Unpublish);
	// The best route is by way of the first one, so that one itself has to be served by way of the other.
	let first = neighbour(&mut net, 1);
	neighbour(&mut net, 5);
	net.take(0, Op::Read { reader: 7, want: want(Join::Latest) });
	let mut seen = Vec::from_iter(calls(&mut net).into_iter().map(|it| it.0));
	for sub in 0..3 {
		net.take(0, Op::Serve { sub, peer: first, start: None, priority: 0, max_delay: None });
		let fresh = calls(&mut net);
		assert_eq!(fresh.len(), 1);
		assert!(!seen.contains(&fresh[0].0), "{seen:?} {fresh:?}");
		seen.push(fresh[0].0);
		net.take(0, Op::Unserve { sub });
		calls(&mut net);
	}
	net.close();
}

/// Upstream says twice that it has nothing from a group on that there is. It is asked no third time, and the viewer hears it.
#[test]
fn a_short_answer_is_no_proof() {
	let mut net = relay(want(Join::Oldest));
	opened(&mut net, 0, Some(5));
	drain(&mut net, 7);
	let mut dropped = Vec::new();
	let mut asked = Vec::new();
	for _ in 0..4 {
		for (fetch, span) in fetches(&mut net) {
			asked.push(span.from);
			net.take(0, Op::Resolve { fetch, start: Some(0), end: Some(3), largest: None });
			net.take(0, Op::Skipped { fetch, start: 0, end: 3 });
			net.take(0, Op::FinishFetch { fetch, is_failed: false });
		}
		dropped.extend(drain(&mut net, 7).into_iter().filter(|it| matches!(it, Got::Dropped { .. })));
	}
	assert_eq!(asked, [Start::Key(0), Start::Key(3)]);
	assert_eq!(dropped, [Got::Dropped { start: 3, end: 5 }]);
	net.close();
}

/// Upstream says at once that the track ended, though its last group has yet to come. A past that can't be read is no gap then, so
/// the viewer gets the last group, and then hears that this wasn't all.
#[test]
fn a_refusal_before_the_end_comes_fails_too() {
	for has_ended in [true, false] {
		let mut net = relay(want(Join::Oldest));
		net.take(0, Op::Opened { source: 0, live_key: Some(5), max_age: None, has_ended });
		drain(&mut net, 7);
		for (fetch, _) in fetches(&mut net) {
			net.take(0, Op::FinishFetch { fetch, is_failed: true });
		}
		// Handing that out wakes the viewer.
		assert_eq!(fetches(&mut net), []);
		assert_eq!(drain(&mut net, 7), [Got::Dropped { start: 0, end: 5 }]);
		group(&mut net, 0, 5, Prev::Unknown);
		net.take(0, Op::Finish { source: 0, last_key: Some(5) });
		let got = drain(&mut net, 7);
		assert!(got.contains(&Got::End { key: 5, frames: 1, state: State::Complete { end_ts: None } }), "{got:?}");
		assert_eq!(got.last(), Some(if has_ended { &Got::Failed } else { &Got::Finished }));
		net.close();
	}
}

/// The latest group was dropped before anyone came. Whoever comes then has to ask for it, for nothing else would tell.
#[test]
fn a_new_viewer_hears_that_the_latest_group_is_gone() {
	let mut net = relay(want(Join::Latest));
	opened(&mut net, 0, Some(3));
	net.take(0, Op::Drop { source: 0, start: 3, end: 4 });
	drain(&mut net, 7);
	let asked = fetches(&mut net);
	assert_eq!(asked.len(), 1);
	net.take(0, Op::Read { reader: 8, want: want(Join::Latest) });
	drain(&mut net, 8);
	// They share it.
	assert_eq!(fetches(&mut net), []);
	let fetch = asked[0].0;
	net.take(0, Op::Resolve { fetch, start: Some(3), end: Some(4), largest: Some(3) });
	let state = State::Incomplete(Cut::Truncated);
	net.take(0, Op::Bring { fetch, key: 3, prev: Prev::Group(2), state, frames: 2, len: 40 });
	net.take(0, Op::FinishFetch { fetch, is_failed: false });
	assert_eq!(fetches(&mut net), []);
	for viewer in [7, 8] {
		assert_eq!(drain(&mut net, viewer), [Got::Group { key: 3, frames: 2, state }]);
	}
	net.close();
}

/// A relay follows the track for a peer that goes on from a later group. Whoever else comes gets what is live now, not then.
#[test]
fn a_hint_is_for_one_reader() {
	let mut net = Net::new(&[BIG]);
	net.take(0, Op::Unpublish);
	neighbour(&mut net, 1);
	let Reply::Peer(peer) = net.take(0, Op::Connect) else {
		unreachable!()
	};
	net.take(0, Op::Serve { sub: 9, peer, start: Some((1, 0)), priority: 0, max_delay: None });
	assert_eq!(calls(&mut net)[0].2, Some((1, 0)));
	opened(&mut net, 0, Some(1));
	net.take(0, Op::Read { reader: 7, want: want(Join::Latest) });
	let next = calls(&mut net);
	assert_eq!(next[0].2, None);
	opened(&mut net, next[0].0, Some(0));
	group(&mut net, next[0].0, 0, Prev::First);
	let state = State::Complete { end_ts: None };
	assert_eq!(drain(&mut net, 7), [Got::Open { key: 0, frame: 0 }, Got::End { key: 0, frames: 1, state }]);
	assert!(matches!(net.take(0, Op::Next { sub: 9 }), Reply::Sent(Sent::Ok { live_key: Some(1), .. })));
	net.close();
}

/// More groups than one step looks at, all of them cached, and the latest one first.
#[test]
fn a_long_past_is_served_from_its_end() {
	let count = if cfg!(miri) { 12 } else { 700 };
	for order in [Order::Descending, Order::Ascending] {
		let mut net = Net::new(&[BIG]);
		net.view(0, want(Join::Latest));
		for key in 0..count {
			// One of them, which is known to be missing.
			if key != 5 {
				net.group(key, 1);
			}
			net.run();
		}
		let span = Span { from: Start::Key(0), end: End::Before(count), order };
		let mut keys = Vec::from_iter((0..count).filter(|key| *key != 5));
		if order == Order::Descending {
			keys.reverse();
		}
		let sent = Vec::from_iter(net.sent_from_cache(0, span).into_iter().map(|it| it.0));
		assert_eq!(sent, keys);
		net.close();
	}
}

/// Answers what a relay asks for of a track that has this many groups by now, each with one frame. Those with an even key may be gone.
fn answer(net: &mut Net, count: u64, has_even: bool) -> usize {
	let mut asked = Vec::new();
	while let Reply::Fetch(Some((it, _))) = net.take(0, Op::Fetch) {
		if let Fetch::Open { fetch, span, is_probe, .. } = it {
			asked.push((fetch, span, is_probe));
		}
	}
	let largest = count.checked_sub(1);
	for &(fetch, span, is_probe) in &asked {
		let Start::Key(from) = span.from else { unreachable!() };
		let to = if let End::Before(to) = span.end { to.min(count) } else { count };
		net.take(0, Op::Resolve { fetch, start: Some(from), end: Some(to), largest });
		if !is_probe {
			let mut keys = Vec::from_iter(from..to);
			if span.order == Order::Descending {
				keys.reverse();
			}
			for key in keys {
				if key % 2 == 0 && !has_even {
					net.take(0, Op::Gone { fetch, start: key, end: key + 1 });
					continue;
				}
				let prev = key.checked_sub(1).map_or(Prev::First, Prev::Group);
				let state = State::Complete { end_ts: None };
				net.take(0, Op::Bring { fetch, key, prev, state, frames: 1, len: 40 });
			}
		}
		net.take(0, Op::FinishFetch { fetch, is_failed: false });
	}
	asked.len()
}

/// What a peer's fetch gets.
#[derive(Debug, Default)]
struct Answered {
	keys: Vec<u64>,
	gone: Vec<(u64, u64)>,
	end: Option<u64>,
}

/// One relay, whose only neighbour has the track, and a peer that fetches. Nobody reads it live.
fn fetched_from() -> (Net, u64) {
	let mut net = Net::new(&[BIG]);
	net.take(0, Op::Unpublish);
	neighbour(&mut net, 1);
	let Reply::Peer(peer) = net.take(0, Op::Connect) else {
		unreachable!()
	};
	(net, peer)
}

/// Has a peer fetch this, from a track that has so many groups by now, and answers each fetch of the relay's until it is done.
fn ask(net: &mut Net, peer: u64, span: Span, count: u64, has_even: bool, is_ordered: bool) -> Answered {
	let sub = 100;
	let op = if is_ordered {
		Op::ServeFetchOrdered { sub, peer, span, priority: 0 }
	} else {
		Op::ServeFetch { sub, peer, span, priority: 0 }
	};
	net.take(0, op);
	let mut got = Answered::default();
	for _ in 0..count + 4 {
		loop {
			match net.take(0, Op::Next { sub }) {
				Reply::Sent(Sent::Group { key, .. }) => got.keys.push(key),
				Reply::Sent(Sent::Gone { start, end }) => got.gone.push((start, end)),
				Reply::Sent(Sent::Resolved { end, .. }) => got.end = end,
				Reply::Sent(Sent::Again | Sent::Skipped { .. }) => {}
				Reply::Sent(Sent::Pending) => break,
				Reply::Sent(Sent::Done) => {
					net.take(0, Op::Unserve { sub });
					return got;
				}
				it => panic!("{it:?}"),
			}
		}
		assert!(answer(net, count, has_even) > 0, "it waits for nothing after {:?}", got.keys);
		// Taking the last one hands out the answers.
		fetches(net);
	}
	panic!("it never ends: {:?}", got.keys);
}

/// The cache has every other group, and nothing says where the track is by now. There are more holes than fetches that may be open
/// at once, so a peer's fetch can't ask for all at first. It goes on all the same, even if nobody has what is missing.
#[test]
fn a_past_full_of_holes_is_served() {
	for is_ordered in [true, false] {
		for (order, has_even) in [
			(Order::Ascending, true),
			(Order::Descending, true),
			(Order::Ascending, false),
			(Order::Descending, false),
		] {
			let count = 40;
			let (mut net, peer) = fetched_from();
			for key in (1..count).step_by(2) {
				let span = Span { from: Start::Key(key), end: End::Before(key + 1), order };
				assert_eq!(ask(&mut net, peer, span, count, has_even, is_ordered).keys, [key]);
			}
			assert_eq!(net.cached(0).len() as u64, count / 2);
			let mut keys = Vec::from_iter((0..count).filter(|key| has_even || key % 2 == 1));
			if order == Order::Descending {
				keys.reverse();
			}
			let span = Span { from: Start::Key(0), end: End::Before(1000), order };
			let mut got = ask(&mut net, peer, span, count, has_even, is_ordered);
			if is_ordered {
				assert_eq!(got.keys, keys);
			} else {
				got.keys.sort();
				keys.sort();
				assert_eq!(got.keys, keys);
			}
			assert_eq!(got.end, Some(count));
			if !has_even {
				for key in (0..count).step_by(2) {
					assert!(got.gone.iter().any(|it| it.0 <= key && key < it.1), "{key} of {:?}", got.gone);
				}
			}
			net.close();
		}
	}
}

/// The cache has more groups than one step looks at, and nothing says where the track is by now. A peer's fetch goes past the last
/// one, and still ends where the track does.
#[test]
fn a_long_past_ends_where_the_track_does() {
	let count = if cfg!(miri) { 12 } else { 300 };
	for is_ordered in [true, false] {
		for order in [Order::Ascending, Order::Descending] {
			for end in [End::Before(1000), End::Latest] {
				let (mut net, peer) = fetched_from();
				let mut keys = Vec::from_iter(0..count);
				if order == Order::Descending {
					keys.reverse();
				}
				let span = Span { from: Start::Key(0), end: End::Before(count), order };
				let mut warm = ask(&mut net, peer, span, count, true, is_ordered);
				if !is_ordered {
					warm.keys.sort();
					let mut sorted = keys.clone();
					sorted.sort();
					assert_eq!(warm.keys, sorted);
				} else {
					assert_eq!(warm.keys, keys);
				}
				assert_eq!(net.cached(0).len() as u64, count);
				let mut got = ask(&mut net, peer, Span { end, ..span }, count, true, is_ordered);
				if !is_ordered {
					got.keys.sort();
					keys.sort();
				}
				assert_eq!((got.keys, got.gone, got.end), (keys, vec![], Some(count)), "{end:?}");
				net.close();
			}
		}
	}
}

/// What upstream has of a track: each group's key and state, and which of them it lost since.
struct Upstream {
	groups: Vec<(u64, State)>,
	gone: Vec<u64>,
}

impl Upstream {
	/// Where this end is by now, exclusive. The latest group's own end has no say in that.
	fn end(&self, end: End) -> u64 {
		let last = self.groups.last().unwrap().0;
		match end {
			End::Before(cap) => cap.min(last + 1),
			End::Latest => last + 1,
			End::BeforeLatest => last,
		}
	}

	fn answer(&self, net: &mut Net, fetch: u64, span: Span, is_probe: bool) {
		let Start::Key(from) = span.from else { unreachable!() };
		let to = self.end(span.end);
		let largest = self.groups.last().map(|it| it.0);
		net.take(0, Op::Resolve { fetch, start: Some(from), end: Some(to), largest });
		if !is_probe {
			let mut found = Vec::new();
			for (at, (key, state)) in self.groups.iter().enumerate() {
				if (from..to).contains(key) {
					let prev = at.checked_sub(1).map_or(Prev::First, |at| Prev::Group(self.groups[at].0));
					found.push(match self.gone.contains(key) {
						true => Op::Gone { fetch, start: *key, end: key + 1 },
						false => Op::Bring { fetch, key: *key, prev, state: *state, frames: 1, len: 40 },
					});
				}
			}
			if span.order == Order::Descending {
				found.reverse();
			}
			for op in found {
				net.take(0, op);
			}
		}
		net.take(0, Op::FinishFetch { fetch, is_failed: false });
	}
}

/// Serves all of these at once. Upstream answers in any order.
fn ask_all(
	net: &mut Net,
	peer: u64,
	spans: &[Span],
	upstream: &Upstream,
	is_ordered: bool,
	random: &mut impl FnMut(u64) -> u64,
) -> Vec<Answered> {
	for (sub, span) in spans.iter().enumerate() {
		let op = if is_ordered {
			Op::ServeFetchOrdered { sub: sub as u64, peer, span: *span, priority: 0 }
		} else {
			Op::ServeFetch { sub: sub as u64, peer, span: *span, priority: 0 }
		};
		net.take(0, op);
	}
	let mut got = Vec::from_iter(spans.iter().map(|_| Answered::default()));
	let mut left = Vec::from_iter(0..spans.len());
	let mut open = Vec::new();
	// Taking what it asks for hands out the answers, too.
	let asked = |net: &mut Net, open: &mut Vec<(u64, Span, bool)>| {
		while let Reply::Fetch(Some((it, _))) = net.take(0, Op::Fetch) {
			match it {
				Fetch::Open { fetch, span, is_probe, .. } => open.push((fetch, span, is_probe)),
				Fetch::Cancel { fetch } => open.retain(|it| it.0 != fetch),
				Fetch::Update { .. } | Fetch::Pause { .. } => {}
			}
		}
	};
	for _ in 0..2000 {
		asked(net, &mut open);
		left.retain(|sub| {
			let got = &mut got[*sub];
			for _ in 0..5000 {
				match net.take(0, Op::Next { sub: *sub as u64 }) {
					Reply::Sent(Sent::Group { key, .. }) => got.keys.push(key),
					Reply::Sent(Sent::Gone { start, end }) => got.gone.push((start, end)),
					Reply::Sent(Sent::Resolved { end, .. }) => got.end = end,
					Reply::Sent(Sent::Again | Sent::Skipped { .. }) => {}
					Reply::Sent(Sent::Pending) => return true,
					Reply::Sent(Sent::Done) => return false,
					it => panic!("{it:?}"),
				}
			}
			panic!("it never rests");
		});
		asked(net, &mut open);
		if left.is_empty() {
			for sub in 0..spans.len() {
				net.take(0, Op::Unserve { sub: sub as u64 });
			}
			return got;
		}
		assert!(!open.is_empty(), "{left:?} wait for nothing");
		let (fetch, span, is_probe) = open.swap_remove(random(open.len() as u64) as usize);
		upstream.answer(net, fetch, span, is_probe);
	}
	panic!("{left:?} never end");
}

/// Whatever the cache has of a track that nobody reads live, and whatever upstream lost since, each fetch of a peer ends, where it
/// should, with each group once (and strictly in order for `ServeFetchOrdered`), or with word that it is gone.
#[test]
fn any_past_is_served() {
	let seeds: u64 = std::env::var("SEEDS").map_or(if cfg!(miri) { 2 } else { 3000 }, |it| it.parse().unwrap());
	let one = std::env::var("SEED").ok().map(|it| it.parse().unwrap());
	for seed in one.map_or(0..seeds, |it| it..it + 1) {
		let is_ordered = seed % 2 == 0;
		let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
		let mut random = move |below: u64| {
			state ^= state << 13;
			state ^= state >> 7;
			state ^= state << 17;
			(state >> 11) % below
		};
		let count = [3, 12, 50][random(3) as usize];
		let mut upstream = Upstream { groups: Vec::new(), gone: Vec::new() };
		let mut key = random(3);
		for _ in 0..count {
			let next = key + 1 + random(4);
			let state = match random(5) {
				0 => State::Incomplete(Cut::Truncated),
				1 => State::Incomplete(Cut::Declared),
				2 | 3 => State::Complete { end_ts: Some(key + 1 + random(next - key)) },
				_ => State::Complete { end_ts: None },
			};
			upstream.groups.push((key, state));
			key = next;
		}
		let (mut net, peer) = fetched_from();
		let order = |random: &mut dyn FnMut(u64) -> u64| [Order::Ascending, Order::Descending][random(2) as usize];
		let share = random(4);
		for at in 0..count {
			if random(4) < share {
				let key = upstream.groups[at as usize].0;
				let span = Span { from: Start::Key(key), end: End::Before(key + 1), order: order(&mut random) };
				ask_all(&mut net, peer, &[span], &upstream, is_ordered, &mut random);
			}
		}
		let lost = random(4);
		upstream.gone = upstream.groups.iter().map(|it| it.0).filter(|_| random(4) < lost).collect();
		// What the cache has all of stays there.
		let cached = net.cached(0);
		let is_held = |key: u64| {
			cached.iter().any(|it| it.0 == key && it.2 != State::Incomplete(Cut::Truncated))
		};
		let spans = Vec::from_iter((0..1 + random(3)).map(|_| Span {
			from: Start::Key(random(key + 3)),
			end: match random(4) {
				0 => End::Latest,
				1 => End::BeforeLatest,
				_ => End::Before(1 + random(key + 20)),
			},
			order: order(&mut random),
		}));
		let what = || format!("SEED={seed} ordered={is_ordered} {spans:?} of {:?} without {:?}, cached {cached:?}", upstream.groups, upstream.gone);
		let run = std::panic::AssertUnwindSafe(|| ask_all(&mut net, peer, &spans, &upstream, is_ordered, &mut random));
		let Ok(got) = std::panic::catch_unwind(run) else { panic!("{}", what()) };
		for (span, mut got) in spans.iter().zip(got) {
			let Start::Key(from) = span.from else { unreachable!() };
			let to = upstream.end(span.end);
			let mut wanted = Vec::from_iter(upstream.groups.iter().map(|it| it.0).filter(|key| (from..to).contains(key)));
			if span.order == Order::Descending {
				wanted.reverse();
			}
			let is_gone = |key: &u64| got.gone.iter().any(|it| it.0 <= *key && *key < it.1);
			for key in &wanted {
				assert!(got.keys.contains(key) != is_gone(key), "{key} of {got:?}: {}", what());
				assert!(got.keys.contains(key) || !is_held(*key), "{key} of {got:?}: {}", what());
			}
			wanted.retain(|key| got.keys.contains(key));
			if is_ordered {
				assert_eq!(got.keys, wanted, "{}", what());
			} else {
				got.keys.sort();
				wanted.sort();
				assert_eq!(got.keys, wanted, "{}", what());
			}
		}
		net.close();
	}
}

/// While the track has no route, a peer that goes on from an old group waits for one, and maybe leaves. Whoever comes then gets what
/// is live, or goes on from where that one was.
#[test]
fn a_hint_goes_with_its_reader() {
	for (is_gone, other) in [(false, None), (true, None), (true, Some((5, 2)))] {
		let mut net = Net::new(&[BIG]);
		net.take(0, Op::Unpublish);
		let source = neighbour(&mut net, 1);
		net.take(0, Op::Retract { peer: source, is_ended: false });
		let Reply::Peer(peer) = net.take(0, Op::Connect) else {
			unreachable!()
		};
		net.take(0, Op::Serve { sub: 9, peer, start: Some((1, 0)), priority: 0, max_delay: None });
		if is_gone {
			net.take(0, Op::Unserve { sub: 9 });
		}
		net.take(0, Op::Serve { sub: 10, peer, start: other, priority: 0, max_delay: None });
		assert_eq!(calls(&mut net), []);
		net.take(0, Op::Announce { peer: source, node: 40 + source, cost: 1 });
		assert_eq!(calls(&mut net).iter().map(|it| it.2).collect::<Vec<_>>(), [other]);
		net.close();
	}
}

/// The second line is there for one peer, another one comes to share it, and the first one leaves. When its route ends too, the
/// line goes on over the last one, for the peer that is left.
#[test]
fn the_second_line_outlives_the_peer_that_it_was_for() {
	let mut net = Net::new(&[BIG]);
	net.take(0, Op::Unpublish);
	let [one, two, three, four] = [1, 2, 5, 9].map(|cost| neighbour(&mut net, cost));
	let serve = |net: &mut Net, sub, peer| {
		net.take(0, Op::Serve { sub, peer, start: None, priority: 0, max_delay: None });
	};
	let retract = |net: &mut Net, peer| {
		net.take(0, Op::Retract { peer, is_ended: false });
		calls(net).into_iter().map(|it| (it.0, it.1.unwrap())).collect::<Vec<_>>()
	};
	net.take(0, Op::Read { reader: 7, want: want(Join::Latest) });
	serve(&mut net, 1, one);
	assert_eq!(calls(&mut net).iter().map(|it| (it.0, it.1.unwrap())).collect::<Vec<_>>(), [(0, one), (1, two)]);
	opened(&mut net, 0, Some(0));
	opened(&mut net, 1, Some(0));
	assert_eq!(retract(&mut net, one), [(2, two)]);
	opened(&mut net, 2, Some(0));
	// The first line still asks the second peer when that one comes, and the second line doesn't any more.
	let mut next = retract(&mut net, two);
	next.sort();
	assert_eq!(next, [(3, three), (4, three)]);
	opened(&mut net, 3, Some(0));
	serve(&mut net, 2, two);
	assert_eq!(calls(&mut net), []);
	net.take(0, Op::Unserve { sub: 1 });
	net.take(0, Op::Leave { peer: one });
	let mut next = retract(&mut net, three);
	net.take(0, Op::Closed { source: 3 });
	next.extend(calls(&mut net).into_iter().map(|it| (it.0, it.1.unwrap())));
	assert!(next.contains(&(5, four)), "{next:?}");
	opened(&mut net, 5, Some(0));
	assert!(matches!(net.take(0, Op::Next { sub: 2 }), Reply::Sent(Sent::Ok { .. })));
	net.close();
}

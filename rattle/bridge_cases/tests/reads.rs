//! What readers get of the past and the live track together, on the translated crates themselves.

mod net;

use bridge_cases::{Got, Join, Op, Order, Reply, Span, Start, State, Stop};
use net::{Body, FRAME, Net, ending, few, live, want};

const BIG: u64 = 1 << 20;

/// Groups 0 to `count`, the last of which is still open.
fn airing(capacities: &[u64], count: u64) -> Net {
	let mut net = Net::chain(capacities);
	for key in 0..count {
		net.group(key, 3);
	}
	net.open(count);
	net.frames(count, 1);
	net
}

#[test]
fn every_start_at_every_hop() {
	for hops in few([2, 1, 3]) {
		for warm in few([false, true]) {
			let mut net = airing(&vec![BIG; hops], 10);
			let node = hops - 1;
			if warm {
				net.view(node, want(Join::Latest));
				net.run();
			}
			let starts = [
				(Join::Latest, 10),
				(live(0), 10),
				(live(3), 7),
				(Join::Live { max_delay: None }, 0),
				(Join::Time(4), 4),
				(Join::Time(400), 10),
				(Join::Oldest, 0),
			];
			let viewers = starts.map(|(start, first)| (net.view(node, want(start)), first));
			net.run();
			net.frames(10, 1);
			net.finish_group(10);
			net.group(11, 2);
			net.end_track();
			net.run();
			for (viewer, first) in viewers {
				net.expect(viewer, first..12);
				assert_eq!(net.got(viewer).over, Some(Got::Finished), "{first}");
			}
			net.close();
		}
	}
}

#[test]
fn every_end() {
	for hops in few([2, 1, 3]) {
		for order in few([Order::Descending, Order::Ascending]) {
			let mut net = airing(&vec![BIG; hops], 10);
			let ends = [
				(Stop::Latest, 11),
				(Stop::BeforeLatest, 10),
				(Stop::Key(5), 6),
				(Stop::Key(12), 13),
				(Stop::BeforeKey(5), 5),
				(Stop::BeforeKey(12), 12),
				(Stop::Time(6), 7),
			];
			let viewers = ends.map(|(end, last)| {
				let mut want = ending(Join::Time(2), end);
				want.order = order;
				(net.view(hops - 1, want), last)
			});
			net.run();
			net.finish_group(10);
			for key in 11..15 {
				net.group(key, 2);
			}
			net.run();
			for (viewer, last) in viewers {
				net.expect(viewer, 2..last);
				assert_eq!(net.got(viewer).over, Some(Got::Finished), "{last}");
			}
			net.close();
		}
	}
}

/// The fetch is answered while group 10 is the latest, and the subscription once group 11 is. Nobody brings group 10, unless the
/// reader asks again.
#[test]
fn a_cold_join_has_no_gap() {
	for hops in few(2..4) {
		for order in few([Order::Descending, Order::Ascending]) {
			for start in few([live(4), Join::Live { max_delay: None }, Join::Time(6), Join::Oldest]) {
				let mut net = airing(&vec![BIG; hops], 10);
				net.hold = Some(|it| matches!(it.body, Body::Subscribe { .. }) || it.is_live());
				let mut it = want(start);
				it.order = order;
				let viewer = net.view(hops - 1, it);
				net.run();
				net.finish_group(10);
				net.open(11);
				net.frames(11, 1);
				net.hold = None;
				net.run();
				let first = net.got(viewer).keys()[0];
				net.expect(viewer, first..12);
				assert!(first <= 7, "{first}");
				net.close();
			}
		}
	}
}

/// The other way around: the subscription is answered first.
#[test]
fn a_late_fetch_brings_nothing_twice() {
	for hops in few(2..4) {
		let mut net = airing(&vec![BIG; hops], 10);
		net.hold = Some(|it| matches!(it.body, Body::Fetch { .. }) || it.is_fetched());
		let viewer = net.view(hops - 1, want(live(4)));
		net.run();
		net.finish_group(10);
		net.group(11, 3);
		net.group(12, 3);
		net.run();
		net.hold = None;
		net.run();
		let first = net.got(viewer).keys()[0];
		net.expect(viewer, first..13);
		assert!((6..=8).contains(&first), "{first}");
		net.close();
	}
}

/// With no time to look back, there is no gap to fill, however the join goes.
#[test]
fn no_lookback_asks_for_no_past() {
	for start in [live(0), Join::Latest] {
		let mut net = airing(&[BIG, BIG], 10);
		net.hold = Some(|it| it.is_live());
		let viewer = net.view(1, want(start));
		net.run();
		net.finish_group(10);
		net.open(11);
		net.hold = None;
		net.run();
		net.group(12, 1);
		net.finish_group(11);
		net.run();
		let first = net.got(viewer).keys()[0];
		net.expect(viewer, first..13);
		assert!(first >= 10);
		assert!(net.fetched_over(0).is_empty());
		// Only the one that said that it looks back can do that later.
		net.update(viewer, 0, Order::Ascending, Some(5));
		net.run();
		assert_eq!(net.fetched_over(0).len(), usize::from(start != Join::Latest));
		net.close();
	}
}

/// It asks for what is new to it alone, and leaves the live subscription where it is.
#[test]
fn a_wider_reader_looks_further_back() {
	let mut net = airing(&[BIG, BIG], 20);
	let mut it = want(live(3));
	it.max_delay = Some(3);
	let viewer = net.view(1, it);
	net.run();
	net.expect(viewer, 17..21);
	let before = net.log.len();
	net.update(viewer, 0, Order::Ascending, Some(9));
	net.run();
	net.expect(viewer, 11..21);
	let brought: Vec<u64> = net.sent_past(0);
	assert_eq!(brought.len(), 9, "{brought:?}");
	assert_eq!(net.subscribed(0).len(), 1);
	let fetches = net.log[before..].iter().filter(|it| matches!(it.body, Body::Fetch { .. })).count();
	assert_eq!(fetches, 1);
	net.close();
}

/// Its fetches have the highest priority of all who wait for them, and follow when that changes.
#[test]
fn priorities_follow() {
	let mut net = airing(&[BIG, 0], 10);
	let at = |priority| {
		let mut it = want(Join::Oldest);
		it.priority = priority;
		it
	};
	net.hold = Some(|it| it.is_fetched());
	let first = net.view(1, at(1));
	let second = net.view(1, at(3));
	net.run();
	net.update(first, 7, Order::Ascending, None);
	net.update(second, -1, Order::Ascending, None);
	net.run();
	net.update(first, -5, Order::Ascending, None);
	net.run();
	let told: Vec<i8> = net
		.of(0)
		.filter_map(|body| match body {
			Body::Fetch { priority, .. } | Body::FetchUpdate { priority, .. } => Some(*priority),
			_ => None,
		})
		.collect();
	assert_eq!(told, [1, 3, 7, -1]);
	net.hold = None;
	net.run();
	net.expect(first, 0..11);
	net.expect(second, 0..11);
	// Both had it from one fetch.
	assert_eq!(net.sent_past(0), Vec::from_iter(0..10));
	net.close();
}

/// 500 viewers join at once, and half of them name the time instead.
#[test]
fn a_crowd_costs_one_viewer() {
	let count = if cfg!(miri) { 20 } else { 500 };
	for capacity in few([BIG, 0]) {
		let mut net = airing(&[BIG, capacity, capacity], 20);
		net.hold = Some(|it| it.is_fetched());
		// The relay is warm, so it knows where the live edge is.
		net.view(2, want(Join::Latest));
		net.run();
		let viewers: Vec<u64> = (0..count)
			.map(|at| net.view(2, want(if at % 2 == 0 { live(8) } else { Join::Time(12) })))
			.collect();
		net.run();
		net.hold = None;
		net.run();
		net.finish_group(20);
		net.run();
		for viewer in viewers {
			net.expect(viewer, 12..21);
		}
		for link in 0..2 {
			assert_eq!(net.subscribed(link).len(), 1);
			assert_eq!(net.sent_past(link), Vec::from_iter(12..20), "over {link} with {capacity}");
		}
		net.close();
	}
}

/// A cold crowd names no time, since nobody knows the live edge yet.
#[test]
fn a_cold_crowd_costs_one_viewer() {
	let count = if cfg!(miri) { 10 } else { 500 };
	for capacity in few([BIG, 0]) {
		let mut net = airing(&[BIG, capacity, capacity], 20);
		let viewers: Vec<u64> = (0..count).map(|_| net.view(2, want(live(8)))).collect();
		net.run();
		for viewer in viewers {
			net.expect(viewer, 12..21);
		}
		for link in 0..2 {
			assert_eq!(net.subscribed(link).len(), 1);
			assert_eq!(net.sent_past(link), Vec::from_iter(12..20), "over {link} with {capacity}");
		}
		net.close();
	}
}

/// moq-dev/moq#14710: a warm relay without a cache is told that group 0 won't come live, and then it is written after all.
#[test]
fn a_late_group_is_fetched_without_a_cache() {
	for capacity in few([0, BIG]) {
		for order in few([Order::Descending, Order::Ascending]) {
			let mut net = Net::chain(&[BIG, capacity]);
			net.truth.is_unlinked = true;
			let viewer = net.view(1, want(live(0)));
			net.run();
			net.group(1, 1);
			net.run();
			net.take(1, Op::Drop { source: 0, start: 0, end: 1 });
			net.settle(1);
			net.update(viewer, 0, order, None);
			net.run();
			// It is inserted late, and so never live.
			net.truth.groups.insert(0, net.truth.groups[&1].clone());
			let past = net.view(1, ending(Join::Oldest, Stop::Key(0)));
			net.run();
			net.expect(past, [0]);
			assert_eq!(net.got(past).over, Some(Got::Finished));
			net.close();
		}
	}
}

/// moq-dev/moq#12885: a snapshot stands until the next one, however long that takes. Its reader names a time in between.
#[test]
fn a_snapshot_stands_until_the_next() {
	for capacity in few([BIG, 0]) {
		for hops in few([2, 1, 3]) {
			let mut net = Net::chain(&vec![capacity; hops]);
			for key in [100, 5000, 90_000] {
				net.group(key, 1);
			}
			let first = net.view(hops - 1, ending(Join::Time(4000), Stop::Time(4000)));
			let all = net.view(hops - 1, want(Join::Time(4999)));
			let last = net.view(hops - 1, want(Join::Time(1 << 40)));
			let early = net.view(hops - 1, ending(Join::Time(3), Stop::Key(5000)));
			net.run();
			net.expect(first, [100]);
			net.expect(all, [100, 5000, 90_000]);
			net.expect(last, [90_000]);
			net.expect(early, [100, 5000]);
			net.close();
		}
	}
}

/// Keys with gaps, and one group that was taken back. What the groups say of the one before them is all that the cache has to
/// know, so that the second reader asks for nothing.
#[test]
fn gaps_are_proven_once() {
	let mut net = Net::chain(&[BIG, BIG]);
	for key in [2, 3, 7, 11, 40] {
		net.group(key, 2);
	}
	net.skip(9);
	let first = net.view(1, want(Join::Oldest));
	net.run();
	net.expect(first, [2, 3, 7, 11, 40]);
	let fetches = net.fetched_over(0).len();
	let second = net.view(1, want(Join::Oldest));
	let third = net.view(1, ending(Join::Time(8), Stop::Time(12)));
	net.run();
	net.expect(second, [2, 3, 7, 11, 40]);
	net.expect(third, [7, 11]);
	assert_eq!(net.fetched_over(0).len(), fetches);
	net.close();
}

/// Where the publisher doesn't say what came before, nothing is invented: it costs a fetch, and all of them come.
#[test]
fn unlinked_groups_all_come() {
	for capacity in few([BIG, 0]) {
		let mut net = Net::chain(&[BIG, capacity]);
		net.truth.is_unlinked = true;
		for key in [2, 3, 7, 11] {
			net.group(key, 2);
		}
		let first = net.view(1, want(Join::Oldest));
		net.run();
		net.group(15, 2);
		net.run();
		let second = net.view(1, ending(Join::Time(4), Stop::Key(12)));
		net.run();
		net.expect(first, [2, 3, 7, 11, 15]);
		net.expect(second, [3, 7, 11]);
		assert_eq!(net.got(second).over, Some(Got::Finished));
		net.close();
	}
}

/// A group that is taken back while it is live reaches every reader, and is gone from the cache.
#[test]
fn a_group_is_taken_back() {
	let mut net = airing(&[BIG, BIG, BIG], 3);
	let viewer = net.view(2, want(Join::Latest));
	net.run();
	net.truth.groups.remove(&3);
	net.group(4, 2);
	net.skip(3);
	net.run();
	assert!(net.got(viewer).skipped.contains(&3), "{:?}", net.got(viewer).groups);
	let past = net.view(2, want(Join::Oldest));
	net.run();
	net.expect(past, [0, 1, 2, 4]);
	net.close();
}

/// What the publisher no longer has is said to be gone, and nothing waits for it.
#[test]
fn expired_groups_are_dropped() {
	for capacity in few([BIG, 0]) {
		let mut net = airing(&[capacity, capacity, capacity], 10);
		net.truth.expired = 4;
		let viewer = net.view(2, want(Join::Oldest));
		net.run();
		net.finish_group(10);
		net.run();
		net.expect(viewer, 4..11);
		for key in 0..4 {
			assert!(net.got(viewer).is_dropped(key), "{key}");
		}
		net.close();
	}
}

/// A cache keeps no group for longer than its publisher allows, but what upstream still has comes all the same.
#[test]
fn a_cache_keeps_a_group_so_long() {
	for max_age in [None, Some(1000)] {
		let mut net = Net::aging(&[BIG, BIG], max_age);
		net.connect(0, 1, 1);
		net.view(1, want(Join::Latest));
		net.run();
		for key in 0..4 {
			net.group(key, 2);
		}
		net.run();
		net.advance(5000);
		net.group(4, 2);
		net.run();
		let past = net.view(1, want(Join::Oldest));
		net.run();
		net.expect(past, 0..5);
		assert_eq!(net.sent_past(0).is_empty(), max_age.is_none());
		net.close();
	}
}

/// moq-dev/moq#14738: a finished track whose archive can't be read. The reader fails, whether it had any group before that or not:
/// a gap would look as if the track had no more.
#[test]
fn a_refused_archive_fails_its_reader() {
	for hops in few([2, 1, 3]) {
		for (broken, had) in few([((4, 9), 4), ((0, 9), 0), ((8, 9), 8)]) {
			for capacity in few([0, BIG]) {
				let mut net = Net::chain(&vec![capacity; hops]);
				for key in 0..10 {
					net.group(key, 2);
				}
				net.end_track();
				net.truth.broken = Some(broken);
				let viewer = net.view(hops - 1, want(Join::Oldest));
				net.run();
				let it = net.got(viewer);
				assert_eq!(it.over, Some(Got::Failed), "{broken:?} over {hops}: {:?}", it.dropped);
				// All that came before it, and maybe the last one, which is live.
				let keys: Vec<u64> = it.keys().into_iter().filter(|key| *key < 9).collect();
				assert_eq!(keys, Vec::from_iter(0..had));
				net.close();
			}
		}
	}
}

/// On a track that goes on, the same is a gap.
#[test]
fn a_refused_archive_is_a_gap_while_live() {
	let mut net = airing(&[BIG, BIG], 10);
	net.truth.broken = Some((4, 5));
	let viewer = net.view(1, want(Join::Oldest));
	net.run();
	net.finish_group(10);
	net.group(11, 1);
	net.run();
	let it = net.got(viewer);
	assert_eq!(it.over, None);
	assert!(it.is_dropped(4));
	assert!(!it.groups.contains_key(&4));
	assert!(it.groups.contains_key(&11));
	net.close();
}

/// A slow reader is told which groups it lost, and keeps the others.
#[test]
fn a_late_reader_loses_groups() {
	let mut net = airing(&[BIG, BIG], 1);
	let mut it = want(Join::Latest);
	it.max_delay = Some(100);
	let viewer = net.view(1, it);
	net.run();
	net.hold = Some(|it| it.is_live());
	net.group(2, 2);
	net.advance(50);
	net.group(3, 2);
	net.advance(500);
	net.hold = None;
	net.group(4, 2);
	net.run();
	let it = net.got(viewer);
	let last = it.groups[&4];
	assert_eq!((last.frames, last.is_lost), (2, false));
	for key in 1..5 {
		assert!(it.groups.contains_key(&key) || it.is_dropped(key), "{key}");
	}
	net.close();
}

/// 20 ms groups for a reader that waits up to 20 s: a ring of a fixed size would cut that short.
#[test]
fn short_groups_last_as_long_as_the_delay() {
	let mut net = Net::chain(&[BIG, BIG]);
	let mut it = want(Join::Latest);
	it.max_delay = Some(20_000);
	net.open(0);
	net.frames(0, 1);
	let viewer = net.view(1, it);
	net.run();
	// The first one never ends, so nothing after it may push it out.
	let count = if cfg!(miri) { 40 } else { 500 };
	for key in 1..count {
		net.group(key, 1);
		net.advance(20);
		net.run();
	}
	net.frames(0, 1);
	net.finish_group(0);
	net.run();
	net.expect(viewer, 0..count);
	net.close();
}

/// A payload that takes several slabs is handed to the cache whole.
#[test]
fn long_payloads_are_cached() {
	let mut net = Net::new(&[BIG]);
	net.truth.groups.insert(
		0,
		net::Made {
			frames: 0,
			state: None,
		},
	);
	net.view(0, want(Join::Latest));
	net.run();
	// Longer than a block of the slab store, so that it has to be split.
	let len = if cfg!(miri) { 70_000 } else { 200_000 };
	assert_ne!(net.take(0, Op::Frame { source: 0, key: 0, index: 0, len }), Reply::Refused);
	net.take(
		0,
		Op::EndGroup {
			source: 0,
			key: 0,
			finish: net::COMPLETE,
		},
	);
	net.settle(0);
	let span = Span {
		from: Start::Key(0),
		end: bridge_cases::End::Before(1),
		order: Order::Ascending,
	};
	let held = net.sent_from_cache(0, span);
	assert_eq!(held, [(0, 1, len)]);
	net.close();
}

/// Whatever the frames weigh, all of them are what the publisher made.
#[test]
fn a_group_is_whole_or_says_so() {
	let mut net = airing(&[BIG, BIG], 2);
	let viewer = net.view(1, want(Join::Oldest));
	net.abort_group(2);
	net.run();
	assert_eq!(FRAME, 40);
	let seen = net.got(viewer).groups[&2];
	assert!(matches!(seen.state, Some(State::Incomplete(_))));
	net.close();
}

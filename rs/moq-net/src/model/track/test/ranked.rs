//! What a ranked read costs and picks over a backlog stale for one range and owed to another.

use super::*;

/// A live join newest first, stale after a second, over the whole history oldest first.
fn live_over_history(producer: &Producer) -> Subscriber {
	let live = Range::from(Start::live(Some(Duration::from_secs(1)))).with_priority(9);
	let history = Range::ALL.with_priority(1).with_order(Order::Ascending);
	producer.subscribe(Subscription::default().with_ranges([live, history]))
}

/// The group a ranked read hands out now, if any.
fn ranked(subscriber: &mut Subscriber) -> Option<u64> {
	match subscriber.poll_recv_group_above(None, &kio::Waiter::noop()) {
		Poll::Ready(Ok(Some(group))) => Some(group.start),
		Poll::Ready(Ok(None)) | Poll::Pending => None,
		Poll::Ready(Err(err)) => panic!("the read failed: {err:?}"),
	}
}

/// `backlog` groups the live join holds, then a newer one landing two seconds later, both
/// newest read by the live join, so the rest is stale for it and owed to the history.
async fn stale_backlog(producer: &Producer, subscriber: &mut Subscriber, backlog: u64) {
	for key in 0..backlog {
		write_group(producer, key);
	}
	assert_eq!(
		ranked(subscriber),
		Some(backlog - 1),
		"the live join reads the newest first"
	);
	kio::clock::sim::advance(Duration::from_secs(2)).await;
	write_group(producer, backlog);
	assert_eq!(
		ranked(subscriber),
		Some(backlog),
		"the newest group goes out by the live join"
	);
}

/// Draining a backlog stale for the live join by ranked reads judges each group a constant
/// number of times, not once per read, even as the live edge moves on meanwhile and each new
/// group goes out by the live join as it lands.
#[kio::test]
async fn a_ranked_drain_judges_a_stale_backlog_once() {
	const BACKLOG: u64 = 512;
	let producer = track_producer("test", Info::timed());
	let mut subscriber = live_over_history(&producer);
	stale_backlog(&producer, &mut subscriber, BACKLOG).await;
	cursor::JUDGED.set(0);
	let mut next = BACKLOG + 1;
	for oldest in 0..BACKLOG - 1 {
		assert_eq!(ranked(&mut subscriber), Some(oldest), "the history drains oldest first");
		if oldest % 64 == 0 {
			write_group(&producer, next);
			assert_eq!(
				ranked(&mut subscriber),
				Some(next),
				"a new group goes out by the live join"
			);
			next += 1;
		}
	}
	assert_eq!(ranked(&mut subscriber), None);
	let judged = cursor::JUDGED.get();
	assert!(
		judged <= 4 * BACKLOG as usize,
		"judged {judged} verdicts draining {BACKLOG} groups"
	);
}

/// A relay receiving older history and resets while draining a stale backlog must not
/// rescan the backlog for each stream.
#[kio::test]
async fn a_ranked_drain_skips_stale_groups_above_late_history() {
	const BACKLOG: u64 = 128;
	let producer = track_producer("test", Info::timed());
	let mut subscriber = live_over_history(&producer);
	for key in BACKLOG..2 * BACKLOG {
		write_group(&producer, key);
	}
	assert_eq!(ranked(&mut subscriber), Some(2 * BACKLOG - 1));
	kio::clock::sim::advance(Duration::from_secs(2)).await;
	write_group(&producer, 2 * BACKLOG);
	assert_eq!(ranked(&mut subscriber), Some(2 * BACKLOG));
	cursor::JUDGED.set(0);
	for key in 0..BACKLOG {
		let group = producer.create_empty(group::Info { start: key }).unwrap();
		assert_eq!(ranked(&mut subscriber), Some(key));
		group.abort();
	}
	let judged = cursor::JUDGED.get();
	assert!(judged <= 4 * BACKLOG as usize, "judged {judged} verdicts");
}

/// A group landing late inside a stretch the live join found stale restarts the clock of the
/// group below it, which the live join wants again.
#[kio::test]
async fn a_late_group_freshens_the_stale_group_below_it() {
	let producer = track_producer("test", Info::timed());
	let mut subscriber = live_over_history(&producer);
	for key in (0..20).step_by(2) {
		write_group(&producer, key);
	}
	assert_eq!(ranked(&mut subscriber), Some(18));
	kio::clock::sim::advance(Duration::from_secs(2)).await;
	write_group(&producer, 20);
	assert_eq!(ranked(&mut subscriber), Some(20));
	assert_eq!(ranked(&mut subscriber), Some(0), "the rest is stale for the live join");

	// Group 9 is stale behind group 10, but group 8 was superseded by group 10 two seconds ago
	// and by group 9 only now.
	write_group(&producer, 9);
	assert_eq!(ranked(&mut subscriber), Some(8), "its new successor restarts its clock");
	assert_eq!(ranked(&mut subscriber), Some(2));
}

/// A group failing inside a stretch the live join found stale hands the clock of the group
/// below it to a newer successor, which the live join then wants again.
#[kio::test]
async fn a_failed_successor_freshens_the_stale_group_below_it() {
	let producer = track_producer("test", Info::timed());
	let mut subscriber = live_over_history(&producer);
	for key in 0..8 {
		write_group(&producer, key);
	}
	let mut open = producer.create_empty(group::Info { start: 8 }).unwrap();
	open.write_frame(Frame::new(Timestamp::from_millis(8).unwrap(), &b"x"[..]))
		.unwrap();
	assert_eq!(ranked(&mut subscriber), Some(8));
	kio::clock::sim::advance(Duration::from_secs(2)).await;
	write_group(&producer, 9);
	assert_eq!(ranked(&mut subscriber), Some(9));
	assert_eq!(ranked(&mut subscriber), Some(0), "the rest is stale for the live join");

	// Group 7 was superseded by group 8 two seconds ago, and by group 9 only now.
	open.abort();
	assert_eq!(
		ranked(&mut subscriber),
		Some(7),
		"its successor failed, so it is live again"
	);
	assert_eq!(ranked(&mut subscriber), Some(1));
}

/// Evicting an unstarted successor leaves no departure to keep its arrival clock.
#[kio::test]
async fn evicting_an_unstarted_successor_restores_live_rank() {
	let producer = track_producer("test", Info::timed());
	let mut subscriber = live_over_history(&producer);
	for key in 0..3 {
		write_group(&producer, key);
	}
	let _open = producer.create_empty(group::Info { start: 3 }).unwrap();
	kio::clock::sim::advance(Duration::from_secs(2)).await;
	write_group(&producer, 4);
	assert_eq!(ranked(&mut subscriber), Some(4));
	assert_eq!(ranked(&mut subscriber), Some(3));
	assert_eq!(ranked(&mut subscriber), Some(0));

	producer.evict(3);
	assert_eq!(ranked(&mut subscriber), Some(2));
	assert_eq!(ranked(&mut subscriber), Some(1));
}

/// Write group `key` with one frame at `ms`.
fn write_at(producer: &Producer, key: u64, ms: u64) {
	let mut group = producer.create_empty(group::Info { start: key }).unwrap();
	group
		.write_frame(Frame::new(Timestamp::from_millis(ms).unwrap(), &b"x"[..]))
		.unwrap();
	group.finish().unwrap();
}

/// An empty finish leaves the next stamped group bounding the groups below it.
#[kio::test]
async fn an_empty_successor_keeps_the_group_below_it_stale() {
	let producer = track_producer("test", Info::timed());
	let mut subscriber = live_over_history(&producer);
	for key in 0..3 {
		write_at(&producer, key, key);
	}
	let open = producer.create_empty(group::Info { start: 3 }).unwrap();
	write_at(&producer, 4, 1000);
	write_at(&producer, 5, 2000);
	assert_eq!(ranked(&mut subscriber), Some(5));
	assert_eq!(ranked(&mut subscriber), Some(4));
	assert_eq!(
		ranked(&mut subscriber),
		Some(0),
		"group 2 reaches only to group 4, a second behind the edge"
	);

	open.finish().unwrap();
	assert_eq!(
		ranked(&mut subscriber),
		Some(1),
		"group 4 still bounds group 2, so history drains oldest first"
	);
	assert_eq!(ranked(&mut subscriber), Some(2));
}

/// The spans a ranked read scans past what it proved stale are exactly the keys outside it, in
/// the run's order, for every stale set and run over a few keys.
#[test]
fn gaps_are_the_keys_outside_the_stale_runs_in_order() {
	const KEYS: u64 = 7;
	for mask in 0u32..1 << KEYS {
		let mut stale = rangemap::RangeInclusiveSet::new();
		for key in (0..KEYS).filter(|key| mask & (1 << key) != 0) {
			stale.insert(key..=key);
		}
		for start in 0..KEYS {
			for end in start..KEYS {
				let run = start..=end;
				let outside: Vec<u64> = run.clone().filter(|key| !stale.contains(key)).collect();
				let up: Vec<_> = cursor::gaps(&run, true, stale.overlapping(&run)).collect();
				let down: Vec<_> = cursor::gaps(&run, false, stale.overlapping(&run).rev()).collect();
				assert!(up.iter().all(|gap| !gap.is_empty()) && down.iter().all(|gap| !gap.is_empty()));
				assert_eq!(
					up.iter().cloned().flatten().collect::<Vec<_>>(),
					outside,
					"{mask:b} {run:?}"
				);
				let mut newest: Vec<u64> = outside.clone();
				newest.reverse();
				assert_eq!(
					down.iter().flat_map(|gap| gap.clone().rev()).collect::<Vec<_>>(),
					newest,
					"{mask:b} {run:?}"
				);
				assert_eq!(up.len(), down.len(), "each gap is one span either way");
			}
		}
	}
}

/// A layer may have gaps full of another policy's groups. Retuning one range
/// moves its unread group without changing the placement of its neighbors.
#[test]
fn ranked_picks_cross_gaps_and_follow_retunes() {
	for order in [Order::Ascending, Order::Descending] {
		let producer = track_producer("test", Info::timed());
		producer.starts_at_keys();
		let single = |key| Range::from(Start::Time(key)).with_end(key).with_order(order);
		let ranges = (0..8).map(|key| single(key).with_priority((key % 2) as i8));
		let mut subscriber = producer.subscribe(Subscription::default().with_ranges(ranges));
		for key in [0, 2, 3, 4, 5, 6] {
			write_group(&producer, key);
		}
		let ascending = order == Order::Ascending;
		assert_eq!(ranked(&mut subscriber), Some(if ascending { 3 } else { 5 }));
		subscriber
			.edit(Edit {
				retire: vec![4],
				add: vec![(4, single(4).with_priority(2))],
				..Default::default()
			})
			.unwrap();
		assert_eq!(ranked(&mut subscriber), Some(4));
		assert_eq!(ranked(&mut subscriber), Some(if ascending { 5 } else { 3 }));
		for key in if ascending { [0, 2, 6] } else { [6, 2, 0] } {
			assert_eq!(ranked(&mut subscriber), Some(key));
		}
		assert_eq!(ranked(&mut subscriber), None);
	}
}

#[test]
fn ranked_drain_remembers_gaps_in_a_higher_priority() {
	let producer = track_producer("test", Info::timed());
	producer.starts_at_keys();
	let ranges = (0..128).map(|key| {
		Range::from(Start::Time(key))
			.with_end(key)
			.with_priority((key % 2) as i8)
	});
	let mut subscriber = producer.subscribe(Subscription::default().with_ranges(ranges));
	for key in (0..128).step_by(2) {
		write_group(&producer, key);
	}
	cursor::JUDGED.set(0);
	for key in (0..=126).rev().step_by(2) {
		assert_eq!(ranked(&mut subscriber), Some(key));
	}
	// Each group is rejected once at the higher priority and taken once at the lower.
	assert_eq!(cursor::JUDGED.get(), 128);
}

/// A read that refused every group behind the one waiting for a stream wakes for a better one
/// landing, though the one waiting already had newer groups above it.
#[test]
fn a_refused_read_wakes_for_a_group_that_outranks_the_waiting_one() {
	let producer = track_producer("test", Info::timed());
	let mut subscriber = producer.subscribe(Subscription::default().with_max(Duration::from_secs(1)));
	for key in 0..4 {
		write_group(&producer, key);
	}
	assert_eq!(ranked(&mut subscriber), Some(3));
	assert_eq!(ranked(&mut subscriber), Some(2));
	let (wakes, waiter) = counted();
	assert!(
		subscriber.poll_recv_group_above(Some(2), &waiter).is_pending(),
		"group 1 ranks lower"
	);
	let parked = wakes.load(Ordering::SeqCst);
	write_group(&producer, 4);
	assert!(wakes.load(Ordering::SeqCst) > parked, "nothing woke the read");
	let Poll::Ready(Ok(Some(group))) = subscriber.poll_recv_group_above(Some(2), &waiter) else {
		panic!("the newest outranks the waiting one");
	};
	assert_eq!(group.start, 4);
}

/// A group that lands after a read refused the rest is reported as arrived, so the read looks again
/// rather than parking past it.
#[test]
fn an_arrival_taken_in_is_reported() {
	let producer = track_producer("test", Info::timed());
	let mut subscriber = producer.subscribe(Subscription::default().with_max(Duration::from_secs(1)));
	write_group(&producer, 0);
	assert_eq!(ranked(&mut subscriber), Some(0));
	assert!(!subscriber.take_arrivals(&kio::Waiter::noop()));
	write_group(&producer, 1);
	assert!(subscriber.take_arrivals(&kio::Waiter::noop()));
	assert_eq!(ranked(&mut subscriber), Some(1));
}

//! Tracks and readers that keep a bounded record of gaps, drops, and skips.

use super::*;

/// A key the publisher aborts and re-creates is handed out once.
#[test]
fn a_recreated_group_is_handed_out_once() {
	let producer = track_producer("test", Info::timed());
	let mut subscriber = producer.subscribe(replay());
	write_group(&producer, 0);
	let open = producer.create_empty(group::Info { start: 1 }).unwrap();
	assert_eq!(drain_groups(&mut subscriber), [1, 0]);

	open.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
	write_group(&producer, 1);
	write_group(&producer, 2);
	assert_eq!(drain_groups(&mut subscriber), [2]);
}

/// A gap is remembered until a group above it is past the budget, max delay or max
/// age alike. Then every group below that one counts as handed out.
#[test]
fn a_gap_is_forgotten_once_a_group_above_it_is_past_the_budget() {
	let budget = Duration::from_millis(10);
	let readers = [
		(Info::timed(), Subscription::default().with_max(budget)),
		(
			Info::timed().with_max_age(budget),
			Subscription::default().with_max(Duration::from_secs(3600)),
		),
	];
	for (info, subscription) in readers {
		let producer = track_producer("test", info);
		let mut subscriber = producer.subscribe(subscription);
		// Group 3 never arrives.
		for key in [0, 1, 2, 4, 5, 6] {
			write_group(&producer, key);
		}
		assert_eq!(drain_groups(&mut subscriber), [6, 5, 4, 2, 1, 0]);
		// Group 4 reaches until group 5 presents at 5ms, so it is past a 10ms budget once
		// the edge presents at 15ms.
		for key in 7..=14 {
			write_group(&producer, key);
			assert_eq!(drain_groups(&mut subscriber), [key]);
			assert_eq!(subscriber.delivered_runs(), 2, "the gap at 3 is kept at {key}");
		}
		write_group(&producer, 15);
		assert_eq!(drain_groups(&mut subscriber), [15]);
		assert_eq!(subscriber.delivered_runs(), 1, "the gap at 3 is forgotten");
		write_group(&producer, 3);
		assert_eq!(drain_groups(&mut subscriber), Vec::<u64>::new());
	}
}

/// An endless track with groups missing remembers only the gaps within the budget, and
/// still delivers an unseen group that arrives late within it.
#[test]
fn an_endless_track_with_gaps_stays_bounded() {
	let producer = track_producer("test", Info::timed());
	// Groups present 1ms apart, so the budget spans ten of them.
	let mut subscriber = producer.subscribe(Subscription::default().with_max(Duration::from_millis(10)));
	let mut most = 0;
	for key in 0..3000u64 {
		// Every third group never arrives.
		if key % 3 == 1 {
			continue;
		}
		write_group(&producer, key);
		assert_eq!(drain_groups(&mut subscriber), [key]);
		most = most.max(subscriber.delivered_runs());
	}
	assert_eq!(most, 5, "the floor and the gaps within the budget");

	// 2998 is within the budget, 2500 far past it.
	write_group(&producer, 2998);
	write_group(&producer, 2500);
	assert_eq!(drain_groups(&mut subscriber), [2998]);
}

/// A newest-first reader that never drains down to the groups the cache evicted under it
/// owes no more runs than the cache holds groups, however long the track runs.
#[test]
fn a_reader_forgets_the_owed_groups_the_cache_evicted() {
	let producer = track_producer("test", Info::timed());
	// Cached throughout, and never stale without a budget, so the oldest-end scan stops here.
	write_group(&producer, 0);
	let mut subscriber = producer.subscribe(Subscription::default().with_ranges([Range::ALL]).with_max(None));
	let waiter = kio::Waiter::noop();
	let (mut most, mut peak) = (0, 0);
	for batch in 1..200u64 {
		// Sparse keys, so no two owed groups merge into one run.
		let (older, newer) = (batch * 10, batch * 10 + 5);
		write_group(&producer, older);
		write_group(&producer, newer);
		peak = peak.max(producer.state.read().data.lookup.len());
		let Poll::Ready(Ok(Some(group))) = subscriber.poll_recv_group(&waiter) else {
			panic!("batch {batch} hands out a group");
		};
		assert_eq!(group.start, newer, "newest first");
		// The cache lets the older one go before the reader gets down to it, and the
		// last batch's newer one, handed out.
		evict(&producer, older);
		if batch > 1 {
			evict(&producer, newer - 10);
		}
		most = most.max(subscriber.owed_runs());
	}
	assert!(most <= 2 * peak, "{most} owed runs for at most {peak} cached groups");
	// Draining down still reads the group the cache kept.
	assert_eq!(drain_groups(&mut subscriber), [0]);
}

/// A group of one untimed frame at `key`.
fn write_untimed_group(producer: &Producer, key: u64) {
	let mut group = producer.create_empty(group::Info { start: key }).unwrap();
	group
		.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), &b"x"[..]))
		.unwrap();
	group.finish().unwrap();
}

/// The wall clock forgets the gaps on an untimed track, which has no media time to
/// measure them by.
#[test]
fn an_endless_untimed_track_with_gaps_stays_bounded() {
	let producer = track_producer("test", None);
	// Groups arrive 1ms apart, so the budget spans ten of them.
	let mut subscriber = producer.subscribe(Subscription::default().with_max(Duration::from_millis(10)));
	let mut most = 0;
	for key in 0..3000u64 {
		elapse(&producer, Duration::from_millis(1));
		// Every third group never arrives.
		if key % 3 == 1 {
			continue;
		}
		write_untimed_group(&producer, key);
		assert_eq!(drain_groups(&mut subscriber), [key]);
		most = most.max(subscriber.delivered_runs());
	}
	assert_eq!(most, 5, "the floor and the gaps within the budget");

	// 2998 is within the budget, 2500 far past it.
	write_untimed_group(&producer, 2998);
	write_untimed_group(&producer, 2500);
	assert_eq!(drain_groups(&mut subscriber), [2998]);
}

/// A scale-less track's starts are bare numbers, never milliseconds, so groups whose
/// starts jump age by arrival alone, anywhere in the key range.
#[test]
fn a_scale_less_track_ages_by_arrival_alone() {
	let budget = Duration::from_millis(5);
	for base in [0, 1u64 << 61, u64::MAX - 30_000] {
		let producer = track_producer("test", None);
		for offset in [0, 10_000, 20_000] {
			write_untimed_group(&producer, base + offset);
		}
		let subscribe = || producer.subscribe(Subscription::default().with_max(budget));
		// All three arrived at once, so however far apart their starts, none is stale yet.
		assert_eq!(
			drain_groups(&mut subscribe()),
			[base + 20_000, base + 10_000, base],
			"from {base}"
		);
		// Their successors arrived a full budget ago, so only the newest is left.
		elapse(&producer, budget);
		assert_eq!(drain_groups(&mut subscribe()), [base + 20_000], "from {base}");
	}
}

/// Retiring a group written off at the bound keeps a lower group still owed: it arrived
/// after a newer one, so its own successor may be fresh.
#[test]
fn a_group_written_off_at_the_bound_keeps_a_fresh_lower_one_owed() {
	let budget = Duration::from_millis(100);
	let producer = track_producer("test", Info::default().with_max_age(budget));
	let mut reader = producer.subscribe(Subscription::default().with_max(budget));
	write_untimed_group(&producer, 3);
	elapse(&producer, Duration::from_millis(140));
	write_untimed_group(&producer, 2);
	write_untimed_group(&producer, 1);
	// 2 went stale when 3 arrived a full budget ago, but 1's successor 2 arrived 10 ms ago.
	elapse(&producer, Duration::from_millis(10));
	assert_eq!(drain_groups(&mut reader), [3, 1]);
}

/// A scale-less group's end is a bare number, no time, so a group finished whole ages only
/// once a successor arrives, as any other group does.
#[kio::test]
#[cfg(feature = "async")]
async fn a_scale_less_whole_group_ages_only_once_superseded() {
	let producer = track_producer("test", Info::default().with_max_age(Duration::ZERO));
	elapse(&producer, Duration::ZERO);
	let mut group = producer.append_empty(Timestamp::unscaled(0)).unwrap();
	group
		.write_frame(Frame::new(Timestamp::unscaled(0), bytes::Bytes::from_static(b"x")))
		.unwrap();
	group.finish_at(1).unwrap();

	let consumer = producer.consume();
	elapse(&producer, Duration::from_secs(1));
	let fetched = consumer.fetch_group(0, None).now_or_never().unwrap();
	assert!(fetched.is_ok(), "before a successor: {:?}", fetched.err());
	write_untimed_group(&producer, 1);
	let fetched = consumer.fetch_group(0, None).now_or_never().unwrap();
	assert!(
		matches!(fetched, Err(Error::Stream(StreamError::Old))),
		"{:?}",
		fetched.err()
	);
}

/// An empty successor still starts the wall clock for the gap below it.
#[test]
fn an_empty_successor_still_lets_the_gaps_go() {
	let producer = track_producer("test", Info::timed());
	let mut subscriber = producer.subscribe(Subscription::default().with_max(Duration::from_millis(10)));
	let mut most = 0;
	for key in 0..3000u64 {
		elapse(&producer, Duration::from_millis(1));
		if key % 3 == 1 {
			continue;
		}
		// Group 2 sits above the first gap, and its successor never presents a frame.
		match key {
			3 => {
				producer
					.create_empty(group::Info { start: key })
					.unwrap()
					.finish()
					.unwrap();
			}
			_ => write_group(&producer, key),
		}
		assert_eq!(drain_groups(&mut subscriber), [key]);
		most = most.max(subscriber.delivered_runs());
	}
	assert_eq!(most, 5, "the floor and the gaps within the budget");
}

/// A gap within the budget below a run of frameless groups is forgotten once the group
/// above it is superseded for a full budget, so the run stops being rescanned.
#[test]
fn a_gap_below_a_frameless_run_lets_the_floor_advance() {
	const RUN: u64 = 100;
	let producer = track_producer("test", Info::timed());
	let mut subscriber = producer.subscribe(Subscription::default().with_max(Duration::from_secs(1)));
	write_group(&producer, 0);
	// Group 1 never arrives.
	let open: Vec<_> = (2..2 + RUN)
		.map(|key| producer.create_empty(group::Info { start: key }).unwrap())
		.collect();
	assert_eq!(
		drain_groups(&mut subscriber),
		(2..2 + RUN).rev().chain([0]).collect::<Vec<_>>()
	);
	assert_eq!(subscriber.delivered_runs(), 2, "the floor and the run above the gap");

	elapse(&producer, Duration::from_secs(1));
	write_group(&producer, 2 + RUN);
	assert_eq!(drain_groups(&mut subscriber), [2 + RUN]);
	assert_eq!(subscriber.delivered_runs(), 1, "the gap is forgotten");
	drop(open);
}

/// Gaps below groups aborted since, but still cached, share the successor past them, so
/// one hand-out that puts them all past the budget forgets every one. The gap below a
/// group still within it is kept. `track_gap_flush` measures the cost.
#[test]
fn gaps_below_aborted_groups_are_forgotten_together() {
	let producer = track_producer("test", Info::timed());
	let mut subscriber = producer.subscribe(Subscription::default().with_max(Duration::from_secs(1)));
	let mut handed = Vec::new();
	for key in (0..20).step_by(2) {
		let mut group = producer.create_empty(group::Info { start: key }).unwrap();
		group
			.write_frame(Frame::new(Timestamp::from_millis(key).unwrap(), &b"x"[..]))
			.unwrap();
		handed.push(group);
	}
	assert_eq!(drain_groups(&mut subscriber).len(), 10);
	for group in handed.drain(..5) {
		group.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
	}
	// Groups 0 to 8 reach until group 10 at 10ms, which a group at 1.01s puts past the
	// budget. Group 10 reaches until 12ms, so the gap at 9 is kept.
	write_group(&producer, 1010);
	assert_eq!(drain_groups(&mut subscriber), [1010]);
	assert_eq!(
		subscriber.delivered_runs(),
		7,
		"the floor at 8, then 10 to 18 and 1010 apart"
	);
}

/// A common wall-clock successor retires the gaps below an aborted prefix, but a
/// later arrival keeps the next gap within its budget.
#[test]
fn wall_time_batches_aborted_gaps_without_forgetting_a_fresh_successor() {
	let budget = Duration::from_secs(1);
	let producer = track_producer("test", None);
	let mut subscriber = producer.subscribe(Subscription::default().with_max(budget));
	let mut open = Vec::new();
	for key in (0..=10).step_by(2) {
		let mut group = producer.create_empty(group::Info { start: key }).unwrap();
		group
			.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), &b"x"[..]))
			.unwrap();
		open.push(group);
	}
	assert_eq!(drain_groups(&mut subscriber), [10, 8, 6, 4, 2, 0]);
	for group in open.drain(..5) {
		group.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
	}
	elapse(&producer, budget / 2);
	write_untimed_group(&producer, 12);
	assert_eq!(drain_groups(&mut subscriber), [12]);
	elapse(&producer, budget / 2);
	write_untimed_group(&producer, 14);
	assert_eq!(drain_groups(&mut subscriber), [14]);
	assert_eq!(subscriber.delivered_runs(), 4, "floor through 8, then 10, 12 and 14");
	assert!(
		!subscriber.record().delivered.contains(9),
		"the next gap is still remembered"
	);
	write_untimed_group(&producer, 11);
	assert_eq!(
		drain_groups(&mut subscriber),
		[11],
		"the gap below fresh group 12 remains"
	);
}

/// A fetched group at a gap's top, ended by its own end and written off for good, judges no
/// key below it: their wall clock starts at 40 and their media bound is 60.
#[kio::test]
#[cfg(feature = "async")]
async fn a_reader_keeps_the_keys_below_a_fetched_group_ended_in_a_gap() {
	let budget = Duration::from_millis(200);
	let producer = track_producer("test", Info::timed().with_max_age(budget));
	producer.received();
	let dynamic = producer.requests();
	let consumer = producer.consume();
	let mut subscriber = producer.subscribe(Subscription::default().with_max(budget));
	write_group(&producer, 0);
	write_group(&producer, 60);
	assert_eq!(drain_groups(&mut subscriber), [60, 0]);
	elapse(&producer, budget / 2);
	producer
		.create_empty(group::Info { start: 40 })
		.unwrap()
		.finish()
		.unwrap();
	assert_eq!(drain_groups(&mut subscriber), [40]);
	let pending = consumer.fetch_group(39, None);
	let request = dynamic.requested_fill_group().await.unwrap();
	let mut fetched = request.accept(Info::timed()).unwrap().expect("a fresh group");
	fetched
		.write_frame(Frame::new(Timestamp::from_millis(39).unwrap(), &b"x"[..]))
		.unwrap();
	fetched.finish_at(40).unwrap();
	pending.await.unwrap();
	// 60 arrived a full budget ago, 40 only half of one.
	elapse(&producer, budget / 2);
	write_group(&producer, 250);
	assert_eq!(drain_groups(&mut subscriber), [250]);
	assert!(!subscriber.record().delivered.contains(38), "38 is still owed");
}

/// A fetched group ended by its own end judges itself by it, not by the group above, whose
/// leading frames may start before that end: copies received from past their first frame,
/// never checked against their neighbors.
#[kio::test]
#[cfg(feature = "async")]
async fn a_reader_keeps_a_fetched_group_its_own_end_keeps_fresh() {
	let budget = Duration::from_millis(100);
	let producer = track_producer("test", Info::timed().with_max_age(budget));
	producer.received();
	let dynamic = producer.requests();
	let consumer = producer.consume();
	let mut subscriber = producer.subscribe(Subscription::default().with_max(budget));
	write_group(&producer, 0);
	for (key, first) in [(200, 150), (230, 160)] {
		let mut group = producer.create_empty(group::Info { start: key }).unwrap();
		group.start_at(1).unwrap();
		group
			.write_frame(Frame::new(Timestamp::from_millis(first).unwrap(), &b"x"[..]))
			.unwrap();
		group.finish().unwrap();
	}
	assert_eq!(drain_groups(&mut subscriber), [230, 200, 0]);
	let pending = consumer.fetch_group(199, None);
	let request = dynamic.requested_fill_group().await.unwrap();
	let mut fetched = request.accept(Info::timed()).unwrap().expect("a fresh group");
	fetched
		.write_frame(Frame::new(Timestamp::from_millis(140).unwrap(), &b"x"[..]))
		.unwrap();
	fetched.finish_at(200).unwrap();
	pending.await.unwrap();
	elapse(&producer, budget / 2);
	let mut edge = producer.create_empty(group::Info { start: 300 }).unwrap();
	edge.write_frame(Frame::new(Timestamp::from_millis(260).unwrap(), &b"x"[..]))
		.unwrap();
	edge.finish().unwrap();
	assert_eq!(drain_groups(&mut subscriber), [300]);
	// 199 ends 60 ms behind the edge, though 200 starts presenting 110 ms behind it.
	assert!(!subscriber.record().delivered.contains(199), "199 is still owed");
}

/// What a reader's budget fold writes off, over random groups landing in any order (stamped,
/// empty, or yet to start), groups starting, the clock moving, budgets moving, and the cache
/// evicting, is only what each key's own successor puts past the budget then: a reader that
/// folded asks for no fewer keys than one that judges each key alone.
#[test]
fn a_fold_writes_off_only_keys_stale_by_their_own_successor() {
	use rand::{RngExt, SeedableRng};
	const KEYS: u64 = 120;
	let mut rng = rand::rngs::StdRng::seed_from_u64(0x666f6c64);
	for _ in 0..200 {
		// A max age at or under the budget writes a group off for good, and a cache shorter
		// than the budget lets go of groups still bounding the keys below them.
		let max_age = [None, Some(50), Some(100)][rng.random_range(0..3)].map(Duration::from_millis);
		let expiry = Duration::from_millis([150, 400][rng.random_range(0..2)]);
		let producer = Producer::new(
			Arc::new(broadcast::Info {
				pool: cache::Pool::new(cache::Config::default().with_expiry(expiry)),
				..Default::default()
			}),
			"test",
			Info::timed().with_max_age(max_age),
		);
		producer.received();
		let budgets = [20, 50, 100, 250].map(Duration::from_millis);
		let mut subscriber = producer.subscribe(Subscription::default().with_max(budgets[1]));
		// Each key that has drifted past the reader's budget now, as it judges that key alone.
		let stale = |subscriber: &Subscriber, key: u64| {
			let Inner::Plain(cursor) = &subscriber.inner else {
				unreachable!("a plain reader");
			};
			let Poll::Ready(Ok(drift)) = cursor.poll_drift(&cursor.servable(), &kio::Waiter::noop()) else {
				return false;
			};
			let (state, budget) = (cursor.state.read(), drift.budget.at(key));
			key < state.cache_floor(budget) || state.drifted(key, &drift.edge, budget)
		};
		// A key the reader wrote off as stale itself stays so until a wider budget offers it
		// again: only what a fold writes off unseen is judged here.
		let written_off = |subscriber: &Subscriber, seen: &mut BTreeSet<u64>| {
			for run in subscriber.record().written_off.iter() {
				seen.extend(run.start..run.end.min(KEYS));
			}
		};
		let mut seen = BTreeSet::new();
		let mut handed = BTreeSet::new();
		let mut landed = BTreeSet::new();
		let mut open = Vec::new();
		let mut log: Vec<String> = Vec::new();
		for _ in 0..80 {
			written_off(&subscriber, &mut seen);
			let before: Vec<bool> = (0..KEYS)
				.map(|key| subscriber.record().delivered.contains(key))
				.collect();
			match rng.random_range(0..10) {
				0..6 => {
					let key = rng.random_range(0..KEYS);
					// One the cache already let go of below its window is refused.
					if landed.insert(key)
						&& let Ok(mut group) = producer.create_empty(group::Info { start: key })
					{
						let form = rng.random_range(0..4);
						log.push(format!("land {key} form {form}"));
						match form {
							0 => {
								group.finish().unwrap();
							}
							1 => open.push(group),
							_ => {
								group
									.write_frame(Frame::new(Timestamp::from_millis(key).unwrap(), &b"x"[..]))
									.unwrap();
								group.finish().unwrap();
							}
						}
					}
				}
				6 if !open.is_empty() => {
					let mut group: group::Producer = open.swap_remove(rng.random_range(0..open.len()));
					log.push(format!("start {}", group.start));
					// The cache may have let it go meanwhile.
					if rng.random_bool(0.5) {
						let _ = group.write_frame(Frame::new(Timestamp::from_millis(group.start).unwrap(), &b"x"[..]));
					}
					let _ = group.finish();
				}
				6..9 => {
					let ms = rng.random_range(1..300);
					log.push(format!("elapse {ms}"));
					elapse(&producer, Duration::from_millis(ms));
				}
				_ => {
					let budget = budgets[rng.random_range(0..budgets.len())];
					log.push(format!("budget {budget:?}"));
					subscriber.update(Subscription::default().with_max(budget)).unwrap();
				}
			}
			let drained = drain_groups(&mut subscriber);
			log.push(format!("  drained={drained:?}"));
			handed.extend(drained);
			written_off(&subscriber, &mut seen);
			for key in 0..KEYS {
				if !before[key as usize]
					&& subscriber.record().delivered.contains(key)
					&& !handed.contains(&key)
					&& !seen.contains(&key)
				{
					assert!(stale(&subscriber, key), "the fold wrote off fresh key {key}: {log:#?}");
				}
			}
		}
	}
}

/// A cached group a fill's stretch ends at judges only itself: a finished one whose own end is
/// past the budget does not stand for the keys above it, whose successor keeps them fresh.
#[test]
#[cfg(feature = "async")]
fn a_stalled_fill_judges_the_gap_after_a_finished_group_by_its_own_successor() {
	let mut producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	// A session's join misses everything below the edge, where a local one looks its cutoff up.
	let mut subscriber = producer.subscribe(as_session(within(Duration::from_millis(30), None)));
	producer.start_at(100).unwrap();
	write_group(&producer, 100);
	let waiter = kio::Waiter::noop();
	assert!(subscriber.poll_next_group(&waiter).is_pending());
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("below the start is a miss");
	};
	// Both land before the reader polls again; 5 ends at 6, 94 ms behind the edge.
	let mut ended = producer.create_empty(group::Info { start: 5 }).unwrap();
	ended
		.write_frame(Frame::new(Timestamp::from_millis(5).unwrap(), &b"x"[..]))
		.unwrap();
	ended.finish_at(6).unwrap();
	write_group(&producer, 90);
	elapse(&producer, Duration::from_millis(1));
	let _ = subscriber.poll_next_group(&waiter);
	for key in [6, 7, 50, 89] {
		assert!(fill.is_wanted(key), "{key} is fresh by group 90");
	}
	for key in [0, 1, 4] {
		assert!(!fill.is_wanted(key), "{key} is stale by group 5");
	}
}

/// What a reader gives up of a stalled fill, over random groups landing in any order, the
/// clock moving, budgets moving, and the cache expiring groups, is only keys stale by their own
/// successor then: a key a fill still owes is never given up fresh.
#[test]
#[cfg(feature = "async")]
fn a_stalled_fill_is_given_up_only_for_keys_stale_by_their_own_successor() {
	use rand::{RngExt, SeedableRng};
	const KEYS: u64 = 60;
	let mut rng = rand::rngs::StdRng::seed_from_u64(0x66696c6c);
	for _ in 0..300 {
		let expiry = Duration::from_millis([150, 400][rng.random_range(0..2)]);
		let mut producer = Producer::new(
			Arc::new(broadcast::Info {
				pool: cache::Pool::new(cache::Config::default().with_expiry(expiry)),
				..Default::default()
			}),
			"test",
			Info::timed(),
		);
		let dynamic = producer.requests();
		let budgets = [20, 50, 100, 250].map(Duration::from_millis);
		let mut subscriber = producer.subscribe(Subscription::default().with_max(budgets[1]));
		producer.start_at(KEYS).unwrap();
		write_group(&producer, KEYS);
		let waiter = kio::Waiter::noop();
		let stale = |subscriber: &Subscriber, key: u64| {
			let Inner::Plain(cursor) = &subscriber.inner else {
				unreachable!("a plain reader");
			};
			let Poll::Ready(Ok(drift)) = cursor.poll_drift(&cursor.servable(), &waiter) else {
				return false;
			};
			let (state, budget) = (cursor.state.read(), drift.budget.at(key));
			key < state.cache_floor(budget) || state.drifted(key, &drift.edge, budget)
		};
		// The handlers take every fill and never answer one.
		let mut fills = Vec::new();
		let mut landed = BTreeSet::new();
		let mut log: Vec<String> = Vec::new();
		for _ in 0..60 {
			let owed = |fills: &[FillGroups]| -> Vec<u64> {
				(0..KEYS)
					.filter(|key| fills.iter().any(|fill| fill.is_wanted(*key)))
					.collect()
			};
			let before = owed(&fills);
			match rng.random_range(0..10) {
				0..5 => {
					let key = rng.random_range(0..KEYS);
					if landed.insert(key) {
						log.push(format!("land {key}"));
						write_group(&producer, key);
					}
				}
				5..9 => {
					let ms = rng.random_range(1..120);
					log.push(format!("elapse {ms}"));
					elapse(&producer, Duration::from_millis(ms));
				}
				_ => {
					let budget = budgets[rng.random_range(0..budgets.len())];
					log.push(format!("budget {budget:?}"));
					subscriber.update(Subscription::default().with_max(budget)).unwrap();
				}
			}
			drain_groups(&mut subscriber);
			while let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) {
				fills.push(fill);
			}
			let after = owed(&fills);
			for key in before {
				if !after.contains(&key) && !landed.contains(&key) {
					assert!(stale(&subscriber, key), "gave up fresh key {key}: {log:#?}");
				}
			}
		}
	}
}

/// An untimed sparse feed whose groups all arrive within the budget keeps every gap
/// and still hands out every group. The hand-out cost stays flat over the retained
/// gaps; `track_sparse_read` measures it.
#[test]
fn an_untimed_sparse_feed_keeps_its_gaps() {
	let producer = untimed_producer();
	let mut subscriber = producer.subscribe(replay());
	for key in (0..2000u64).step_by(2) {
		let mut group = producer.create_empty(group::Info { start: key }).unwrap();
		group
			.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), &b"x"[..]))
			.unwrap();
		group.finish().unwrap();
		assert_eq!(drain_groups(&mut subscriber), [key]);
	}
	assert_eq!(subscriber.delivered_runs(), 1000);
}

/// A live reader of a track whose groups start at sparse keys, each ending whole where the
/// next starts, keeps a bounded record however long the track runs, whether the keys between
/// groups are skipped by the publisher's append or by the upstream's group end:
/// - Under a finite freshness budget (even with a huge pool), `reported` coalesces to O(1)
///   and budget retirement keeps `delivered` + `misses` bounded to the budget window.
/// - Under an unlimited budget and finite cache capacity, pool debt folds both reporting and
///   non-reporting readers to O(1) runs.
///
/// A healthy record peaks at 15 runs (the budget's window of groups), and one left unbounded
/// grows by a run or two per group: without budget retirement (`forget_past_budget`) the
/// budgeted readers reach about `GROUPS` runs, and without debt folding (`Record::fold`) the
/// pooled ones about twice that. `LIMIT` sits just above the healthy peak, so a leak of one
/// run every eight groups still fails.
#[test]
#[cfg(feature = "async")]
fn a_sparse_live_track_keeps_a_bounded_record() {
	#[derive(Clone, Copy, Debug)]
	enum Reader {
		Told,
		Dropped,
		Untold,
		Receive,
		Ordered,
	}
	const GROUPS: u64 = 200;
	const LIMIT: u64 = 24;
	const SPACING: u64 = 17;
	// Live groups start well above key 0, as a timestamp does.
	const BASE: u64 = 1_000_003;
	for reader in [
		Reader::Told,
		Reader::Dropped,
		Reader::Untold,
		Reader::Receive,
		Reader::Ordered,
	] {
		for received in [false, true] {
			// (pool_capacity, max_delay)
			let configs: &[(u64, Option<Duration>)] = &[
				// Finite freshness budget on a roomy pool (no debt folding needed).
				(1 << 40, Some(Duration::from_millis(200))),
				// Unlimited budget under finite pool capacity (debt folding keeps it O(1)).
				(1 << 11, None),
			];
			for &(capacity, max_delay) in configs {
				let (producer, pool) = pooled_producer(capacity);
				if received {
					producer.received();
				}
				let mut subscriber = Some(producer.subscribe(Subscription::default().with_max(max_delay)));
				let mut ordered = match reader {
					Reader::Ordered => subscriber.take().map(Subscriber::ordered),
					_ => None,
				};
				let mut most = 0;
				for n in 0..GROUPS {
					let key = BASE + n * SPACING;
					let span = key..key + SPACING;
					let frame = Frame::new(Timestamp::from_millis(key).unwrap(), &b"x"[..]);
					let group = match received {
						false => producer.append_group(frame).unwrap(),
						true => producer.create_group(frame).unwrap(),
					};
					group.finish_at(span.end).unwrap();
					// A GROUP_END accounts for the starts inside its span.
					if received {
						producer.skip_groups(key + 1..span.end);
					}
					if max_delay.is_some() {
						elapse(&producer, Duration::from_millis(SPACING));
					}
					match (&mut subscriber, &mut ordered) {
						(Some(subscriber), _) => {
							assert_eq!(
								drain_groups(subscriber),
								[key],
								"{reader:?} received={received} max_delay={max_delay:?}"
							);
							match reader {
								Reader::Told => {
									subscriber.record_mut().tell(span, Report::Final);
								}
								Reader::Dropped => {
									drained_drops(subscriber);
									subscriber.record_mut().tell(span, Report::Final);
								}
								Reader::Untold => {
									drained_drops(subscriber);
									subscriber.settle_if_dropping(key);
								}
								_ => {}
							}
							// A reader that tells only its own keys holds a run for each key the pool
							// forgot the skip above before the reader read it, until the pool's debt
							// folds its record: a few, however long the track runs.
							assert!(
								subscriber.record().reported.len() <= 3,
								"{reader:?} received={received} max_delay={max_delay:?}: reported grew to {}",
								subscriber.record().reported.len()
							);
						}
						(None, Some(ordered)) => {
							let mut items = Vec::new();
							while let Poll::Ready(Ok(Some(item))) = ordered.poll_next_item(&kio::Waiter::noop()) {
								items.push(match item {
									Item::Group(group) => group.start,
									Item::Gap { range, .. } => {
										panic!("{reader:?} received={received}: gap {range:?}")
									}
								});
							}
							assert_eq!(items, [key], "{reader:?} received={received}");
						}
						(None, None) => unreachable!(),
					}
					most = most.max(pool.recorded() / super::super::super::record::RUN_OVERHEAD);
				}
				assert!(
					most <= LIMIT,
					"{reader:?} received={received} max_delay={max_delay:?}: the record grew to {most} runs (limit {LIMIT})"
				);
			}
		}
	}
}

/// A group whose key was reported dropped and then arrives whole later is never silently
/// marked delivered: both an arrival-order subscriber and a key-order reader that has not
/// passed it still deliver the group.
#[test]
#[cfg(feature = "async")]
fn a_late_whole_group_after_a_reported_drop_is_still_delivered() {
	let oldest = || {
		Subscription::default().with_ranges([Range {
			start: Start::Oldest,
			end: None,
			..Default::default()
		}])
	};
	for ordered_mode in [false, true] {
		let (producer, _pool) = pooled_producer(1 << 30);
		producer.received();
		let mut sub = producer.subscribe(oldest());
		let mut group0 = producer.create_empty(group::Info { start: 100 }).unwrap();
		group0
			.write_frame(Frame::new(Timestamp::from_millis(100).unwrap(), &b"a"[..]))
			.unwrap();
		group0.finish_at(110).unwrap();
		producer.skip_groups(101..110);

		if ordered_mode {
			let mut ord = sub.ordered();
			assert!(matches!(
				ord.poll_next_item(&kio::Waiter::noop()),
				Poll::Ready(Ok(Some(Item::Group(g)))) if g.start == 100
			));
			// Drop 120 (coalesced with skip 121..130) while 110 is still open/owed.
			producer.give_up(120..121, Hole::Drop);
			producer.skip_groups(121..130);
			// Polling registers drop 120 in `reported` + `gaps`, blocked behind owed 110.
			assert!(ord.poll_next_item(&kio::Waiter::noop()).is_pending());
			// Now 110 and 120 both arrive whole!
			let mut g1 = producer.create_empty(group::Info { start: 110 }).unwrap();
			g1.write_frame(Frame::new(Timestamp::from_millis(110).unwrap(), &b"b"[..]))
				.unwrap();
			g1.finish_at(120).unwrap();
			producer.skip_groups(111..120);
			let mut g2 = producer.create_empty(group::Info { start: 120 }).unwrap();
			g2.write_frame(Frame::new(Timestamp::from_millis(120).unwrap(), &b"c"[..]))
				.unwrap();
			g2.finish_at(130).unwrap();
			let mut got = Vec::new();
			while let Poll::Ready(Ok(Some(item))) = ord.poll_next_item(&kio::Waiter::noop()) {
				if let Item::Group(g) = item {
					got.push(g.start);
				}
			}
			assert_eq!(got, [110, 120], "ordered reader must deliver late whole group 120");
		} else {
			assert_eq!(drain_groups(&mut sub), [100]);
			producer.give_up(110..111, Hole::Drop);
			producer.skip_groups(111..120);
			let drops = drained_drops(&mut sub);
			assert!(drops.iter().any(|(s, e)| (*s..*e).contains(&110)));
			// Late whole group 110 arrives after its drop was reported.
			let mut group1 = producer.create_empty(group::Info { start: 110 }).unwrap();
			group1
				.write_frame(Frame::new(Timestamp::from_millis(110).unwrap(), &b"b"[..]))
				.unwrap();
			group1.finish_at(120).unwrap();
			assert_eq!(
				drain_groups(&mut sub),
				[110],
				"arrival reader must still deliver late whole group 110"
			);
		}
	}
}

/// A lagging lite-07 viewer whose publisher reports stale `OLD` drops alternating with skips
/// keeps a bounded record, and a `Receive`-only reader with an unbounded budget keeps a
/// bounded record even when `GROUP_END` skips land after the next group opens.
#[test]
#[cfg(feature = "async")]
fn lagging_stale_drops_and_late_group_end_keep_a_bounded_record() {
	const GROUPS: u64 = 2000;
	const SPACING: u64 = 17;
	const BASE: u64 = 1_000_003;

	// Case 1: lagging wire viewer receiving stale OLD drops + skips.
	let (producer, pool) = pooled_producer(1 << 40);
	producer.received();
	let mut sub = producer.subscribe(Subscription::default().with_start(0).with_max(Duration::from_secs(1)));
	let mut most = 0;
	for n in 0..GROUPS {
		let key = BASE + n * SPACING;
		producer.give_up(key..key + 1, Hole::stale(Duration::from_secs(1)));
		producer.skip_groups(key + 1..key + SPACING);
		drained_drops(&mut sub);
		most = most.max(pool.recorded() / super::super::super::record::RUN_OVERHEAD);
	}
	assert!(most <= 8, "lagging stale drops grew record to {most} runs");

	// Case 2: Receive-only reader with unbounded budget (`Start::Oldest`) and out-of-order
	// `GROUP_END` skips arriving after the next group opens, bounded under finite pool capacity.
	let (producer, pool) = pooled_producer(64 * 1024);
	producer.received();
	let mut sub = producer.subscribe(Subscription::default().with_ranges([Range {
		start: Start::Oldest,
		end: None,
		..Default::default()
	}]));
	let mut open: Option<(u64, group::Producer)> = None;
	let mut most = 0;
	for n in 0..GROUPS {
		let key = BASE + n * SPACING;
		let mut group = producer.create_empty(group::Info { start: key }).unwrap();
		group
			.write_frame(Frame::new(Timestamp::from_millis(key).unwrap(), &b"x"[..]))
			.unwrap();
		assert_eq!(drain_groups(&mut sub), [key]);
		if let Some((prev, prev_group)) = open.take() {
			let _ = prev_group.finish_at(key);
			producer.skip_groups(prev + 1..key);
		}
		open = Some((key, group));
		most = most.max(pool.recorded() / super::super::super::record::RUN_OVERHEAD);
	}
	if let Some((_, prev_group)) = open.take() {
		let _ = prev_group.finish();
	}
	assert!(most <= 600, "out-of-order GROUP_END grew record to {most} runs");
}

/// A drop-reporting reader (plain or behind a front) under cache pool debt never absorbs
/// unreported skips on hand-out, so `Record::fold` cannot mark them `Final` before
/// `poll_drop` emits `SUBSCRIBE_SKIP`.
#[test]
#[cfg(feature = "async")]
fn a_reporting_reader_under_pool_debt_never_loses_an_unreported_skip() {
	let from_zero = || {
		Subscription::default().with_ranges([Range {
			start: Start::Time(0),
			end: None,
			..Default::default()
		}])
	};
	// Tracks opened in an inert pool, so the shrink below is paid on hand-out: a shrink
	// evicts at once from a track opened under a capacity, before the hand-out this
	// exercises.
	// Plain subscriber under pool debt.
	{
		let pool = cache::Pool::unbounded();
		let producer = track_producer_pooled("test", pool.clone());
		pool.resize(1 << 20);
		producer.received();
		let mut sub = producer.subscribe(from_zero());
		// Mark as drop-reporting (as TrackRun does before receiving groups).
		assert!(sub.poll_drop(&kio::Waiter::noop()).is_pending());

		let mut g0 = producer.create_empty(group::Info { start: 0 }).unwrap();
		g0.write_frame(Frame::new(Timestamp::from_millis(0).unwrap(), &b"a"[..]))
			.unwrap();
		g0.finish_at(10).unwrap();
		producer.skip_groups(1..10);
		assert_eq!(drain_groups(&mut sub), [0]);

		let mut g1 = producer.create_empty(group::Info { start: 10 }).unwrap();
		g1.write_frame(Frame::new(Timestamp::from_millis(10).unwrap(), &b"b"[..]))
			.unwrap();
		g1.finish_at(20).unwrap();
		producer.skip_groups(11..20);

		// Shrink the pool below what the track holds so handing out group 10 triggers
		// debt folding in `settle_record`.
		pool.resize(1);
		assert_eq!(drain_groups(&mut sub), [10]);
		let drops = drained_drops(&mut sub);
		assert!(
			drops.contains(&(1, 10)) && drops.contains(&(11, 20)),
			"unreported skips must survive pool debt: {drops:?}"
		);
	}
	// Front (resume) subscriber under pool debt.
	{
		let pool = crate::cache::Pool::unbounded();
		let broadcast = Arc::new(broadcast::Info {
			pool: pool.clone(),
			..Default::default()
		});
		let routes = super::super::super::resume::Producer::new();
		let logical =
			RouteRequest::new(broadcast.clone(), "sparse", routes.consume()).accept(crate::track::Info::timed());
		let source = Producer::new(broadcast, "sparse", crate::track::Info::timed());
		source.received();
		routes.serve(source.consume());
		pool.resize(1 << 20);

		let mut sub = match logical.consume().subscribe(from_zero()).poll_ok(&kio::Waiter::noop()) {
			Poll::Ready(Ok(sub)) => sub,
			_ => panic!("logical subscription should resolve"),
		};
		assert!(sub.poll_drop(&kio::Waiter::noop()).is_pending());

		let mut g0 = source.create_empty(group::Info { start: 0 }).unwrap();
		g0.write_frame(Frame::new(Timestamp::from_millis(0).unwrap(), &b"a"[..]))
			.unwrap();
		g0.finish_at(10).unwrap();
		source.skip_groups(1..10);
		assert_eq!(drain_groups(&mut sub), [0]);

		let mut g1 = source.create_empty(group::Info { start: 10 }).unwrap();
		g1.write_frame(Frame::new(Timestamp::from_millis(10).unwrap(), &b"b"[..]))
			.unwrap();
		g1.finish_at(20).unwrap();
		source.skip_groups(11..20);

		pool.resize(1);
		assert_eq!(drain_groups(&mut sub), [10]);
		let drops = drained_drops(&mut sub);
		assert!(
			drops.contains(&(1, 10)) && drops.contains(&(11, 20)),
			"front reader unreported skips must survive pool debt: {drops:?}"
		);
	}
}

/// Evicting a delivered group must preserve a skip or final drop its reader has yet
/// to report, whatever the pin budget. The reader never asks for those keys again.
#[test]
#[cfg(feature = "async")]
fn a_pool_shrink_keeps_an_unreported_final_run_after_an_evicted_group() {
	for pins in [None, Some(0)] {
		for skip in [true, false] {
			for received in [true, false] {
				let case = format!("pins={pins:?} skip={skip} received={received}");
				// Opened under a capacity, so the shrink below evicts at once rather than on hand-out.
				let pool = cache::Pool::new(cache::Config::default().with_pins(pins));
				pool.resize(1 << 20);
				let producer = track_producer_pooled("test", pool.clone());
				if received {
					producer.received();
				}
				let give_up = |groups| match skip {
					true => producer.skip_groups(groups),
					false => producer.drop_groups(groups),
				};
				let mut sub = producer.subscribe(Subscription::default().with_ranges([Range {
					start: Start::Time(0),
					end: None,
					..Default::default()
				}]));
				// Mark as drop-reporting (as TrackRun does before receiving groups).
				assert!(sub.poll_drop(&kio::Waiter::noop()).is_pending());

				let mut g0 = producer.create_empty(group::Info { start: 0 }).unwrap();
				g0.write_frame(Frame::new(Timestamp::from_millis(0).unwrap(), &b"a"[..]))
					.unwrap();
				g0.finish_at(10).unwrap();
				give_up(1..10);
				assert_eq!(drain_groups(&mut sub), [0], "{case}");

				let mut g1 = producer.create_empty(group::Info { start: 10 }).unwrap();
				g1.write_frame(Frame::new(Timestamp::from_millis(10).unwrap(), &b"b"[..]))
					.unwrap();
				g1.finish_at(20).unwrap();
				give_up(11..20);

				pool.resize(1);
				assert_eq!(drain_groups(&mut sub), [10], "{case}");
				let drops = drained_drops(&mut sub);
				assert!(
					drops.contains(&(1, 10)) && drops.contains(&(11, 20)),
					"{case}: an unreported final run must survive the shrink: {drops:?}"
				);
			}
		}
	}
}

/// The publisher reads every group but falls behind reporting the skips between them.
/// Evicting the groups leaves every skip owed, then the reports let its debt fold again.
#[test]
#[cfg(feature = "async")]
fn a_pool_shrink_keeps_a_backlog_of_unreported_skips() {
	let (producer, pool) = pooled_producer(1 << 20);
	producer.received();
	let mut reader = producer.subscribe(replay().with_range(0..));
	let waiter = kio::Waiter::noop();
	assert!(reader.poll_drop(&waiter).is_pending());
	for key in (0..512).step_by(2) {
		write_group(&producer, key);
		producer.skip_groups(key + 1..key + 2);
		assert_eq!(drain_groups(&mut reader), [key]);
	}
	pool.resize(1);
	assert!(producer.consume().peek_group(0).is_none());
	write_group(&producer, 512);
	assert_eq!(drain_groups(&mut reader), [512]);
	for key in (1..512).step_by(2) {
		assert_eq!(reader.poll_drop(&waiter), Poll::Ready((key..key + 1, Hole::Skip)));
	}
	assert!(reader.poll_drop(&waiter).is_pending());
	assert!(reader.record().folded(511));
}

/// Even a full window of disjoint final runs leaves a tight pool's media budget intact.
#[test]
fn final_runs_never_displace_cached_groups() {
	let (producer, pool) = pooled_producer(5000);
	producer.received();
	write_group(&producer, 0);
	write_group(&producer, 1);
	let used = pool.used();
	assert!(used <= 5000);
	for key in (2..2 + 2 * MAX_FINAL_RUNS as u64).step_by(2) {
		producer.skip_groups(key..key + 1);
	}
	assert_eq!(pool.used(), used);
	assert!(producer.consume().peek_group(0).is_some());
	assert!(producer.consume().peek_group(1).is_some());
}

/// A copy keeps the highest final runs. A low replay cannot push them out, and a
/// cursor that had queued the old runs reports only the ones the track still holds.
#[test]
fn a_skip_flood_stays_bounded_without_a_capacity() {
	let producer = track_producer_pooled("test", cache::Pool::unbounded());
	producer.received();
	let mut subscriber = producer.subscribe(replay().with_range(0..));
	let waiter = kio::Waiter::noop();
	let cap = MAX_FINAL_RUNS as u64;
	for key in (1..2 * cap).step_by(2) {
		producer.skip_groups(key..key + 1);
	}
	assert_eq!(subscriber.poll_drop(&waiter), Poll::Ready((1..2, Hole::Skip)));
	for key in (2 * cap + 1..4 * cap).step_by(2) {
		producer.skip_groups(key..key + 1);
	}
	producer.skip_groups(1..2);
	assert_eq!(producer.state.read().data.drops.finals, MAX_FINAL_RUNS);
	for key in (2 * cap + 1..4 * cap).step_by(2) {
		assert_eq!(subscriber.poll_drop(&waiter), Poll::Ready((key..key + 1, Hole::Skip)));
	}
	assert!(subscriber.poll_drop(&waiter).is_pending());
}

/// Refreshing alternating keys fragments the expiry index of a single drop. Trim
/// only the excess prefix, leaving the higher keys available to report.
#[test]
fn a_fragmented_expiry_keeps_the_rest_of_a_final_run() {
	let producer = track_producer("test", Info::timed());
	producer.received();
	let cap = MAX_FINAL_RUNS as u64;
	producer.drop_groups(0..cap + 1);
	elapse(&producer, cache::DEFAULT_EXPIRY / 2);
	for key in (1..cap).step_by(2) {
		producer.drop_groups(key..key + 1);
	}
	let state = producer.state.read();
	let drops = &state.data.drops;
	assert_eq!(drops.born.len(), MAX_FINAL_RUNS);
	assert_eq!(drops.map.get_key_value(&cap), Some((&(1..cap + 1), &Hole::Drop)));
	assert_eq!(drops.bill.size(), 0);
}

/// Without byte pressure a stale flood has its own limit and cannot displace a skip.
#[test]
fn a_stale_flood_leaves_the_final_window_alone() {
	let producer = track_producer_pooled("test", cache::Pool::unbounded());
	producer.received();
	producer.skip_groups(0..1);
	for run in 1..=ledger::MAX_RUNS as u64 + 1 {
		producer.give_up(2 * run..2 * run + 1, Hole::stale(Duration::from_secs(1)));
	}
	let state = producer.state.read();
	assert!(state.skipped(0));
	assert_eq!(state.data.drops.old.len(), ledger::MAX_RUNS);
	assert!(state.given_up(2).is_none());
}

/// The skip history retires in key order, independent of payload cache hits.
#[test]
fn publisher_skip_boundary_is_independent_of_pinned_groups() {
	let producer = track_producer_pooled("test", cache::Pool::unbounded());
	let runs = 2 * MAX_FINAL_RUNS as u64;
	let _requests = producer.requests();
	for key in (0..=2 * runs + 2).step_by(2) {
		producer
			.clone()
			.write_frame(Frame::new(Timestamp::from_millis(key).unwrap(), &b"x"[..]))
			.unwrap();
	}
	let mut state = producer.modify().unwrap();
	assert_eq!(state.data.production.retired_skips.len(), MAX_FINAL_RUNS);
	assert_eq!(state.data.drops.finals, MAX_FINAL_RUNS);
	assert!(!state.skipped(runs + 1));
	assert!(state.skipped(runs + 3));
	for key in (0..runs).rev().map(|i| 2 * i) {
		state.evict_group(key, group::Abort::Evicted);
	}
	assert!(!state.skipped(runs + 1));
	assert!(state.skipped(runs + 3));
}

#[test]
#[cfg(feature = "async")]
fn publisher_skip_boundary_respects_finite_max_age() {
	let producer = track_producer_aged(Duration::from_secs(3600));
	for key in (0..=2 * (MAX_FINAL_RUNS as u64 + 1)).step_by(2) {
		producer.append_key(key).unwrap().finish().unwrap();
	}
	elapse(&producer, cache::DEFAULT_EXPIRY * 2);
	producer.broadcast.pool.sweep();
	assert!(producer.subscribe(replay()).is_skipped(1..2));
}

#[test]
#[cfg(feature = "async")]
fn publisher_skip_boundary_preserves_fresh_writes_after_idle_expiry() {
	let producer = track_producer_aged(Duration::from_secs(3600));
	let requests = producer.requests();
	let frame = |key| Frame::new(Timestamp::from_millis(key).unwrap(), &b"x"[..]);
	for key in (0..=2 * (MAX_FINAL_RUNS as u64 + 1)).step_by(2) {
		producer.append_group(frame(key)).unwrap().finish().unwrap();
	}
	for _ in 0..2 {
		elapse(&producer, cache::DEFAULT_EXPIRY * 2);
		producer.broadcast.pool.sweep();
	}
	assert!(!producer.subscribe(replay()).is_skipped(1..2));
	requests.create_group(frame(0)).unwrap().finish().unwrap();
	assert!(matches!(requests.create_group(frame(1)), Err(Error::Skipped)));
	elapse(&producer, Duration::from_secs(3600));
	producer.append_group(frame(2052)).unwrap().finish().unwrap();
	assert!(producer.state.read().data.production.retired_skips.len() <= MAX_FINAL_RUNS);
}

#[test]
#[cfg(feature = "async")]
fn publisher_skip_boundary_keeps_drops_writable_and_refuses_skipped_fills() {
	let producer = track_producer("test", Info::timed());
	let requests = producer.requests();
	requests.drop_groups(0..1).unwrap();
	producer.append_key(3).unwrap().finish().unwrap();
	elapse(&producer, cache::DEFAULT_EXPIRY * 2);
	producer.broadcast.pool.sweep();
	requests
		.create_group(Frame::new(Timestamp::from_millis(0).unwrap(), &b"x"[..]))
		.unwrap()
		.finish()
		.unwrap();
	let mut reader = producer.subscribe(replay().with_range(1..2)).ordered();
	assert!(reader.next_item().now_or_never().is_none());
	let fill = requests.requested_fill().now_or_never().unwrap().unwrap().unwrap();
	assert!(matches!(fill.accept(1, None), Err(Error::Skipped)));
}

#[test]
#[cfg(feature = "async")]
fn publisher_skip_boundary_bounds_archive_replay_above_zero() {
	let producer = track_producer("test", Info::timed());
	let requests = producer.requests();
	let frame = |key| Frame::new(Timestamp::from_millis(key).unwrap(), &b"x"[..]);
	for key in (101..=4201).step_by(2) {
		requests.skip_groups(key - 1..key);
		requests.create_group(frame(key)).unwrap().finish().unwrap();
	}
	elapse(&producer, cache::DEFAULT_EXPIRY * 2);
	producer.broadcast.pool.sweep();
	assert_eq!(
		producer.state.read().data.production.retired_skips.len(),
		MAX_FINAL_RUNS
	);
	requests.create_group(frame(10)).unwrap().finish().unwrap();
	requests.create_group(frame(101)).unwrap().finish().unwrap();
	assert!(matches!(requests.create_group(frame(4200)), Err(Error::Skipped)));
}

/// A handler must be able to answer the oldest miss even at the run limit.
#[test]
#[cfg(feature = "async")]
fn publisher_skip_boundary_refills_a_full_window() {
	let producer = track_producer_pooled("test", cache::Pool::unbounded());
	for key in (0..=2 * (MAX_FINAL_RUNS as u64 + 1)).step_by(2) {
		producer.append_key(key).unwrap().finish().unwrap();
	}
	producer.append_key(2051).unwrap().finish().unwrap();
	producer.modify().unwrap().evict_group(0, group::Abort::Evicted);
	let requests = producer.requests();
	requests
		.create_group(Frame::new(Timestamp::from_millis(0).unwrap(), &b"x"[..]))
		.unwrap()
		.finish()
		.unwrap();
	let frame = Frame::new(Timestamp::from_millis(1).unwrap(), &b"x"[..]);
	assert!(matches!(requests.create_group(frame), Err(Error::Skipped)));
	let mut reader = producer.subscribe(replay().with_range(1..2)).ordered();
	assert!(reader.next_item().now_or_never().is_none());
	let fill = requests.requested_fill().now_or_never().unwrap().unwrap().unwrap();
	assert_eq!(fill.start().group..fill.end(), 1..2);
	requests.skip_groups(1..2);
	drop(fill);
	assert_eq!(reader.next_skip().now_or_never(), Some(Some(1..2)));
}

#[test]
#[cfg(feature = "async")]
fn publisher_skip_boundary_restores_ancient_groups_and_answers() {
	let producer = track_producer_pooled("test", cache::Pool::unbounded());
	let requests = producer.requests();
	let frame = |key| Frame::new(Timestamp::from_millis(key).unwrap(), &b"x"[..]);
	for key in (0..=6 * MAX_FINAL_RUNS as u64 + 2).step_by(2) {
		producer.append_group(frame(key)).unwrap().finish().unwrap();
	}
	for key in [0, 2] {
		producer.modify().unwrap().evict_group(key, group::Abort::Evicted);
	}
	let mut reader = producer.subscribe(replay().with_range(0..1)).ordered();
	assert!(reader.next_item().now_or_never().is_none());
	let fill = requests.requested_fill().now_or_never().unwrap().unwrap().unwrap();
	let mut restored = fill.accept(0, None).unwrap().unwrap();
	restored.write_frame(frame(0)).unwrap();
	restored.finish().unwrap();
	drop(fill);
	requests.create_group(frame(2)).unwrap().finish().unwrap();

	let mut reader = producer.subscribe(replay().with_range(1..2)).ordered();
	assert!(reader.next_item().now_or_never().is_none());
	let fill = requests.requested_fill().now_or_never().unwrap().unwrap().unwrap();
	requests.skip_groups(1..2);
	drop(fill);
	assert_eq!(reader.next_skip().now_or_never(), Some(Some(1..2)));
	assert_eq!(producer.state.read().data.drops.finals, MAX_FINAL_RUNS);
}

#[test]
#[cfg(feature = "async")]
fn publisher_skip_boundary_keeps_every_answer_of_one_fill() {
	let producer = track_producer_pooled("test", cache::Pool::unbounded());
	let requests = producer.requests();
	producer
		.create_empty(group::Info { start: 5000 })
		.unwrap()
		.finish()
		.unwrap();
	for key in (5..=2051).step_by(2) {
		requests.skip_groups(key..key + 1);
	}
	producer
		.create_empty(group::Info { start: 4 })
		.unwrap()
		.finish()
		.unwrap();
	let mut reader = producer.subscribe(replay().with_range(0..5)).ordered();
	assert!(reader.next_item().now_or_never().is_none());
	let fill = requests.requested_fill().now_or_never().unwrap().unwrap().unwrap();
	assert_eq!(fill.start().group..fill.end(), 0..4);
	requests.skip_groups(0..2);
	fill.accept(2, None).unwrap().unwrap().finish().unwrap();
	requests.skip_groups(3..4);
	drop(fill);
	assert_eq!(reader.next_skip().now_or_never(), Some(Some(0..2)));
	assert_eq!(reader.next_skip().now_or_never(), Some(Some(3..4)));
	for _ in 0..2 {
		assert!(matches!(
			reader.next_item().now_or_never(),
			Some(Ok(Some(Item::Group(_))))
		));
	}
	assert!(matches!(reader.next_item().now_or_never(), Some(Ok(None))));
	assert_eq!(producer.state.read().data.drops.finals, MAX_FINAL_RUNS);
}

/// A fill's drop at capacity spares the skips it answered earlier until its reader takes them.
#[test]
#[cfg(feature = "async")]
fn publisher_skip_boundary_keeps_a_fill_drop_and_its_earlier_skips() {
	let producer = track_producer_pooled("test", cache::Pool::unbounded());
	let requests = producer.requests();
	producer
		.create_empty(group::Info { start: 5000 })
		.unwrap()
		.finish()
		.unwrap();
	for key in (5..=2051).step_by(2) {
		requests.skip_groups(key..key + 1);
	}
	producer
		.create_empty(group::Info { start: 4 })
		.unwrap()
		.finish()
		.unwrap();
	let mut reader = producer.subscribe(replay().with_range(0..5)).ordered();
	assert!(reader.next_item().now_or_never().is_none());
	let fill = requests.requested_fill().now_or_never().unwrap().unwrap().unwrap();
	assert_eq!(fill.start().group..fill.end(), 0..4);
	requests.skip_groups(0..2);
	fill.accept(2, None).unwrap().unwrap().finish().unwrap();
	fill.drop_groups(3..4);
	drop(fill);
	assert_eq!(reader.next_skip().now_or_never(), Some(Some(0..2)));
	assert!(matches!(
		reader.next_item().now_or_never(),
		Some(Ok(Some(Item::Group(group)))) if group.start == 2
	));
	assert!(matches!(
		reader.next_item().now_or_never(),
		Some(Ok(Some(Item::Gap { range, .. }))) if range == (3..4)
	));
	assert!(matches!(
		reader.next_item().now_or_never(),
		Some(Ok(Some(Item::Group(group)))) if group.start == 4
	));
}

/// A drop the publisher later calls a skip is a fresh skip, even below its last append.
#[test]
#[cfg(feature = "async")]
fn publisher_skip_boundary_protects_a_drop_corrected_to_a_skip() {
	let producer = track_producer_aged(Duration::from_secs(3600));
	let requests = producer.requests();
	let frame = |key| Frame::new(Timestamp::from_millis(key).unwrap(), &b"x"[..]);
	requests.drop_groups(0..1).unwrap();
	producer.append_key(1).unwrap().finish().unwrap();
	requests.skip_groups(0..1);
	for key in (3..=2 * MAX_FINAL_RUNS as u64 + 3).step_by(2) {
		producer.append_key(key).unwrap().finish().unwrap();
	}
	elapse(&producer, cache::DEFAULT_EXPIRY * 2);
	producer.broadcast.pool.sweep();
	assert!(matches!(requests.create_group(frame(0)), Err(Error::Skipped)));
}

/// Once the last handler leaves, the skips the read window retired for it go back to readers,
/// whether they retired before or after it left.
#[test]
#[cfg(feature = "async")]
fn publisher_skip_boundary_restores_retired_skips_when_the_handler_leaves() {
	for release_first in [false, true] {
		let producer = track_producer("test", Info::timed());
		let requests = producer.requests();
		producer.append_key(4).unwrap().finish().unwrap();
		let requests = (!release_first).then_some(requests);
		elapse(&producer, cache::DEFAULT_EXPIRY * 2);
		producer.broadcast.pool.sweep();
		if let Some(requests) = requests {
			assert!(!producer.subscribe(replay()).is_skipped(0..4), "the handler answers it");
			drop(requests);
		}
		assert!(
			producer.subscribe(replay()).is_skipped(0..4),
			"release first: {release_first}"
		);
	}
}

#[test]
#[cfg(feature = "async")]
fn publisher_skip_boundary_protects_a_retraction_at_capacity() {
	let producer = track_producer_aged(Duration::from_secs(3600));
	for key in (0..=2048).step_by(2) {
		producer.append_key(key).unwrap().finish().unwrap();
	}
	producer.append_key(2049).unwrap().skip();
	assert!(producer.subscribe(replay()).is_skipped(2049..2050));
}

#[test]
fn publisher_skip_boundary_prunes_coalesced_deadlines() {
	let age = Duration::from_millis(640);
	let producer = track_producer_aged(age);
	let requests = producer.requests();
	for key in 0..2048 {
		requests.skip_groups(key..key + 1);
		elapse(&producer, Duration::from_millis(1));
	}
	{
		let state = producer.state.read();
		let drops = &state.data.drops;
		assert_eq!(drops.finals, 1);
		assert!(drops.fresh.runs.len() <= 65);
	}
	elapse(&producer, age * 2);
	producer.broadcast.pool.sweep();
	assert_eq!(producer.state.read().data.drops.fresh.runs.len(), 0);
}

#[test]
fn publisher_skip_boundary_trims_around_fresh_spans() {
	let age = Duration::from_secs(1);
	let producer = track_producer_aged(age);
	let requests = producer.requests();
	producer
		.create_empty(group::Info { start: 5000 })
		.unwrap()
		.finish()
		.unwrap();
	for key in (10..=2070).step_by(2) {
		requests.skip_groups(key..key + 1);
	}
	elapse(&producer, age / 2);
	requests.skip_groups(1..2);
	requests.skip_groups(11..12);
	elapse(&producer, age / 2);
	producer.broadcast.pool.sweep();
	let state = producer.state.read();
	assert!(state.skipped(1));
	assert!(!state.skipped(10));
	assert!(state.skipped(11));
	assert!(!state.skipped(12));
	assert_eq!(state.data.drops.finals, MAX_FINAL_RUNS);
}

#[test]
fn publisher_skip_boundary_transfers_the_original_deadline() {
	let age = cache::DEFAULT_EXPIRY * 8;
	let producer = track_producer_aged(age);
	let requests = producer.requests();
	producer
		.append_group(Frame::new(Timestamp::from_millis(4).unwrap(), &b"x"[..]))
		.unwrap()
		.finish()
		.unwrap();
	elapse(&producer, age / 2);
	producer.broadcast.pool.sweep();
	{
		let state = producer.state.read();
		assert!(!state.skipped(1));
		assert!(state.data.production.retired_fresh.runs.contains_key(&1));
	}
	requests.skip_groups(1..2);
	{
		let state = producer.state.read();
		assert!(state.skipped(1));
		assert!(state.data.drops.fresh.runs.contains_key(&1));
		assert!(!state.data.production.retired_skips.contains(&1));
	}
	elapse(&producer, age / 2);
	producer.broadcast.pool.sweep();
	let state = producer.state.read();
	assert!(state.data.drops.fresh.runs.is_empty());
	assert!(state.data.production.retired_fresh.runs.is_empty());
	assert!(state.refuse_skipped(1));
}

#[test]
fn publisher_skip_boundary_eviction_does_not_revive_retired_spans() {
	let age = Duration::from_secs(1);
	let producer = track_producer_aged(age);
	let requests = producer.requests();
	producer
		.create_empty(group::Info { start: 0 })
		.unwrap()
		.finish_at(4)
		.unwrap();
	producer
		.create_empty(group::Info { start: 10 })
		.unwrap()
		.finish()
		.unwrap();
	requests.skip_groups(1..2);
	producer.modify().unwrap().forget_drops(1..2);
	elapse(&producer, age * 2);
	let mut state = producer.modify().unwrap();
	state.evict_group(0, group::Abort::Evicted);
	assert!(!state.skipped(1));
	assert!(state.refuse_skipped(1));
	assert!(state.skipped(2));
	assert!(state.data.drops.fresh.runs.is_empty());
}

#[test]
fn publisher_skip_boundary_settles_retired_skips_inside_a_lost_span() {
	let producer = track_producer("test", Info::timed());
	let requests = producer.requests();
	requests.skip_groups(5..6);
	producer.modify().unwrap().forget_drops(5..6);
	let mut state = producer.modify().unwrap();
	state.record_lost(3..4);
	state.record_lost(7..8);
	state.settle_run(3..8);
	assert!(state.skipped(5));
	assert!(state.skipped(4));
	assert!(state.skipped(6));
}

/// A debt can shed every withdrawable run and none of the final ones.
#[test]
fn paying_debt_sheds_only_stale_runs() {
	let producer = track_producer_pooled("test", cache::Pool::unbounded());
	producer.received();
	for key in (0..512).step_by(2) {
		producer.skip_groups(key..key + 1);
		producer.give_up(key + 1..key + 2, Hole::stale(Duration::from_millis(500)));
	}
	let mut state = producer.modify().unwrap();
	state.data.eviction.debt = u64::MAX;
	assert_eq!(state.shed_drops(u64::MAX), 256 * RUN_OVERHEAD);
	let drops = &state.data.drops;
	assert!(drops.old.is_empty());
	assert_eq!(drops.bill.size(), 0);
	assert_eq!(drops.finals, 256);
}

/// A peer that keeps moving its ranges to a disjoint single group, up or down the track,
/// grows no record however long it hops, at any capacity: each gap its ranges leave
/// behind is retired once they no longer cover it.
#[test]
fn a_reader_hopping_between_single_groups_keeps_a_bounded_record() {
	const HOPS: u64 = 200;
	for capacity in [0, 1 << 30] {
		for descending in [false, true] {
			let (producer, _pool) = pooled_producer(capacity);
			let mut keys: Vec<u64> = (0..HOPS).map(|hop| 2 * hop).collect();
			if descending {
				keys.reverse();
			}
			let mut subscriber = producer.subscribe(Subscription::default().with_range(keys[0]..keys[0] + 1));
			let mut most = 0;
			for key in keys {
				subscriber
					.update(Subscription::default().with_range(key..key + 1))
					.unwrap();
				write_group(&producer, key);
				assert_eq!(
					drain_groups(&mut subscriber),
					[key],
					"capacity {capacity}, descending {descending}"
				);
				most = most.max(subscriber.delivered_runs() + subscriber.record().reported.len());
			}
			assert!(most <= 4, "capacity {capacity}, descending {descending}: {most} runs");
		}
	}
}

/// A gap a hopping reader's ranges left behind was never handed out, so ranges that cover
/// it again still get its group. The record forgot the stretch around it, so a group
/// handed out there before may come again.
#[test]
fn a_reader_hopping_back_gets_the_gaps_it_left() {
	let (producer, _pool) = pooled_producer(1 << 30);
	for key in 0..8 {
		write_group(&producer, key);
	}
	let mut subscriber = producer.subscribe(Subscription::default().with_range(0..1));
	for key in [0, 2, 4, 6] {
		subscriber
			.update(Subscription::default().with_range(key..key + 1))
			.unwrap();
		assert_eq!(drain_groups(&mut subscriber), [key]);
	}
	subscriber.update(Subscription::default().with_range(0..8)).unwrap();
	let served = drain_groups(&mut subscriber);
	for gap in [1, 3, 5, 7] {
		assert!(served.contains(&gap), "{gap} missing from {served:?}");
	}
}

/// A reader whose ranges never move, with no delay budget, at capacity 0, whose upstream
/// takes every fill and never answers one: the cache evicts every other group before the
/// reader takes it, each a gap of its own. Its unanswered asks stay within its allowance,
/// so neither they nor its record grow however long the feed runs.
#[test]
#[cfg(feature = "async")]
fn an_upstream_that_never_answers_keeps_a_bounded_record() {
	const GROUPS: u64 = 400;
	for order in [Order::Ascending, Order::Descending] {
		let (producer, _pool) = pooled_producer(0);
		let dynamic = producer.requests();
		let mut subscriber = producer.subscribe(Subscription::default().with_range(0..).ordered(order));
		let waiter = kio::Waiter::noop();
		let mut fills = Vec::new();
		let (mut most_runs, mut most_asks) = (0, 0);
		for key in 0..GROUPS {
			write_group(&producer, key);
			if key % 2 == 0 {
				if key > 0 {
					evict(&producer, key - 1);
				}
				drain_groups(&mut subscriber);
				drained_drops(&mut subscriber);
			}
			while let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) {
				fills.push(fill);
			}
			fills.retain(|fill| fill.wanted().is_some());
			let record = subscriber.record();
			most_runs = most_runs.max(subscriber.delivered_runs() + record.reported.len() + record.pending.len());
			most_asks = most_asks.max(fills.len());
		}
		assert!(most_asks <= 2, "{order:?}: {most_asks} fills unanswered at once");
		assert!(most_runs <= 4, "{order:?}: the record grew to {most_runs} runs");
	}
}

/// A relay's copy of a track whose starts are sparse, as when each is a timestamp: a group at every
/// `STEP`th key, the starts between them declared skipped, and all but the newest expired here.
#[cfg(feature = "async")]
const STEP: u64 = 3;

/// Read `subscriber` until it owes nothing, answering each request its fills make as an upstream
/// holding only `upstream` would. Returns what it handed out, what it named dropped, and how many
/// requests that took.
#[cfg(feature = "async")]
fn recover(
	subscriber: &mut Subscriber,
	dynamic: &Requests,
	newest: u64,
	upstream: &BTreeSet<u64>,
) -> (Vec<u64>, RangeSet<u64>, usize) {
	let waiter = kio::Waiter::noop();
	let (mut served, mut dropped, mut requests) = (Vec::new(), RangeSet::new(), 0);
	let mut fills = Vec::new();
	loop {
		served.extend(drain_groups(subscriber));
		while let Poll::Ready((run, hole)) = subscriber.poll_drop(&waiter) {
			if !matches!(hole, Hole::Skip) {
				dropped.insert(run);
			}
		}
		while let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) {
			fills.push(fill);
		}
		fills.retain(|fill: &FillGroups| fill.wanted().is_some());
		let Some((fill, run)) = fills.iter().find_map(|fill| Some((fill, fill.next_run()?))) else {
			return (served, dropped, requests);
		};
		requests += 1;
		assert!(requests as u64 <= 4 * newest, "the reader never settles");
		for key in run {
			match key % STEP {
				0 if upstream.contains(&key) => {
					if let Some(mut group) = fill.accept(key, None).unwrap() {
						group
							.write_frame(Frame::new(Timestamp::from_millis(key).unwrap(), &b"x"[..]))
							.unwrap();
						group.finish().unwrap();
					}
				}
				0 => fill.drop_groups(key..key + 1),
				_ => fill.skip_groups(key..key + 1),
			}
			served.extend(drain_groups(subscriber));
		}
	}
}

/// A viewer reading history across groups that expired here asks upstream for all of them at once,
/// however many there are: the declared skips between them need no answer. Asked one by one, each
/// a round trip, a viewer of a long broadcast never reaches the media still held.
#[test]
#[cfg(feature = "async")]
fn expired_groups_between_skips_are_asked_together() {
	// The last more than the track remembers skips and drops for.
	for groups in [4, MAX_FINAL_RUNS as u64 / 2 + 100] {
		for order in [Order::Ascending, Order::Descending] {
			let (producer, _pool) = pooled_producer(1 << 30);
			producer.received();
			let dynamic = producer.requests();
			let newest = groups * STEP;
			for key in (0..=newest).step_by(STEP as usize) {
				write_group(&producer, key);
				producer.skip_groups(key + 1..key + STEP);
			}
			for key in (0..newest).step_by(STEP as usize) {
				evict(&producer, key);
			}
			let mut subscriber = producer.subscribe(replay().with_range(0..=newest).ordered(order));
			let (served, dropped, requests) = recover(&mut subscriber, &dynamic, newest, &BTreeSet::new());
			assert_eq!(served, [newest], "{groups} groups, {order:?}");
			for key in (0..newest).step_by(STEP as usize) {
				assert!(dropped.contains(&key), "{key} is named");
				assert!(!dropped.contains(&(key + 1)), "a skip is no drop");
			}
			assert_eq!(requests, 1, "{groups} groups, {order:?}");
		}
	}
}

/// A fill stays one run however many of its groups are answered: the skips it was asked across
/// outlive the track's record of them, which the answers overflow.
#[test]
#[cfg(feature = "async")]
fn a_fill_across_skips_stays_one_run_as_it_is_answered() {
	let (producer, _pool) = pooled_producer(1 << 30);
	producer.received();
	let dynamic = producer.requests();
	let groups = MAX_FINAL_RUNS as u64 / 2 + 100;
	let newest = groups * STEP;
	for key in (0..=newest).step_by(STEP as usize) {
		write_group(&producer, key);
		producer.skip_groups(key + 1..key + STEP);
	}
	for key in (0..newest).step_by(STEP as usize) {
		evict(&producer, key);
	}
	let mut subscriber = producer.subscribe(replay().with_range(0..=newest));
	let waiter = kio::Waiter::noop();
	assert_eq!(drain_groups(&mut subscriber), [newest]);
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("the expired groups are a miss");
	};
	// Newest first, so the record forgets the skips between those still owed.
	let left = 10 * STEP;
	for key in (10..groups).rev().map(|group| group * STEP) {
		fill.drop_groups(key..key + 1);
	}
	assert!(
		producer.skipped(1..STEP).is_empty(),
		"the record forgot the oldest skips"
	);
	assert_eq!(fill.next_run(), Some(0..left - STEP + 1));
}

#[cfg(feature = "async")]
proptest::proptest! {
	/// Whatever a relay holds, lost, or can still get upstream, a viewer of its history gets every
	/// group either has and hears of each one neither does, in no more requests than there are
	/// held groups to part them.
	#[test]
	fn history_across_skips_is_served_or_named(
		groups in proptest::collection::vec((proptest::bool::ANY, proptest::bool::ANY), 1..24),
		descending in proptest::bool::ANY,
	) {
		let (producer, _pool) = pooled_producer(1 << 30);
		producer.received();
		let dynamic = producer.requests();
		let newest = groups.len() as u64 * STEP;
		for key in (0..=newest).step_by(STEP as usize) {
			write_group(&producer, key);
			producer.skip_groups(key + 1..key + STEP);
		}
		let (mut upstream, mut kept, mut gone) = (BTreeSet::new(), BTreeSet::from([newest]), BTreeSet::new());
		for (key, &(held, recoverable)) in (0..).step_by(STEP as usize).zip(&groups) {
			if held {
				kept.insert(key);
				continue;
			}
			evict(&producer, key);
			match recoverable {
				true => upstream.insert(key),
				false => gone.insert(key),
			};
		}
		let order = if descending { Order::Descending } else { Order::Ascending };
		let mut subscriber = producer.subscribe(replay().with_range(0..=newest).ordered(order));
		let (mut served, dropped, requests) = recover(&mut subscriber, &dynamic, newest, &upstream);
		served.sort_unstable();
		proptest::prop_assert_eq!(served, kept.union(&upstream).copied().collect::<Vec<_>>());
		for key in 0..=newest {
			proptest::prop_assert_eq!(dropped.contains(&key), gone.contains(&key), "{}", key);
		}
		proptest::prop_assert!(requests <= kept.len(), "{} requests across {} held groups", requests, kept.len());
	}
}

/// One ask for a long run below where the feed starts, which upstream never answers, split
/// by groups arriving late at every other key inside it: the fragments past the reader's
/// allowance go back to waiting unasked, so the record stays bounded as the arrivals split it.
#[test]
#[cfg(feature = "async")]
fn an_ask_split_by_late_arrivals_keeps_a_bounded_record() {
	const GROUPS: u64 = 400;
	let (mut producer, _pool) = pooled_producer(0);
	let dynamic = producer.requests();
	let mut subscriber = producer.subscribe(Subscription::default().with_range(0..).ordered(Order::Ascending));
	producer.start_at(GROUPS).unwrap();
	write_group(&producer, GROUPS);
	let waiter = kio::Waiter::noop();
	drain_groups(&mut subscriber);
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("everything below the start is a miss");
	};
	assert_eq!((fill.start().group, fill.end()), (0, GROUPS));
	let mut most = 0;
	for key in (0..GROUPS).step_by(2) {
		write_group(&producer, key);
		drain_groups(&mut subscriber);
		drained_drops(&mut subscriber);
		let record = subscriber.record();
		most = most.max(subscriber.delivered_runs() + record.reported.len() + record.pending.len());
	}
	assert!(most <= 6, "the record grew to {most} runs");
}

/// The gap limit these tests give a reader in place of [`MAX_GAPS`](super::super::super::record::MAX_GAPS),
/// which takes thousands of groups to pass. `resume`'s
/// `unnamed_gaps_past_the_limit_end_a_front_reader` passes the real one.
#[cfg(feature = "async")]
const FEW_GAPS: u64 = 256;

/// Read and report every group of a received feed whose groups sit two starts apart, naming the
/// start between each two when `named`, until the reader fails. Returns how many it read, the most
/// runs its record billed, and why it ended.
#[cfg(feature = "async")]
fn read_every_other_start(groups: u64, named: bool) -> (u64, u64, Option<Error>) {
	let (producer, pool) = pooled_producer(1 << 14);
	producer.received();
	producer.proven();
	let mut subscriber = producer.subscribe(Subscription::default().with_max(None));
	subscriber.record_mut().limit_gaps(FEW_GAPS as usize);
	let mut most = 0;
	for n in 0..groups {
		let key = 2 * n;
		let frame = Frame::new(Timestamp::from_millis(key).unwrap(), &b"x"[..]);
		producer.create_group(frame).unwrap().finish_at(key + 1).unwrap();
		if named {
			producer.skip_groups(key + 1..key + 2);
		}
		match subscriber.poll_recv_group(&kio::Waiter::noop()) {
			Poll::Ready(Ok(Some(group))) => assert_eq!(group.start, key),
			Poll::Ready(Err(err)) => return (n, most, Some(err)),
			_ => panic!("group {key} is unread"),
		}
		subscriber.record_mut().tell(key..key + 1, Report::Final);
		drained_drops(&mut subscriber);
		most = most.max(pool.recorded() / super::super::super::record::RUN_OVERHEAD);
	}
	(groups, most, None)
}

/// A reader whose publisher never accounts for the starts between its groups ends with a
/// retryable error once it remembers more such gaps than its limit, so its record stays
/// bounded; one whose publisher names them reads on.
#[test]
#[cfg(feature = "async")]
fn unnamed_gaps_past_the_limit_end_a_reader() {
	let limit = FEW_GAPS;
	let (read, most, err) = read_every_other_start(2 * limit, false);
	let err = err.expect("the reader ends");
	assert!(err.transient(), "{err} is worth asking the same source again");
	assert!((limit..=limit + limit / 4).contains(&read), "ended after {read} groups");
	assert!(most <= 3 * limit, "the record grew to {most} runs");

	let (read, most, err) = read_every_other_start(2 * limit, true);
	assert_eq!((read, err.is_none()), (2 * limit, true));
	assert!(most <= 200, "the record grew to {most} runs");
}

/// A backlog longer than both the reader's limit and the skips its track retains is read whole, in
/// either order, whether or not the reader reports drops or an upstream has yet to answer its fills: the cache accounts for each group still
/// unread, and the track for each skip it forgot.
#[test]
#[cfg(feature = "async")]
fn a_long_backlog_leaves_no_open_gap() {
	// Past the skips the track retains, by more than the limit and what a count may lag it.
	let groups = MAX_FINAL_RUNS as u64 + 2 * FEW_GAPS;
	let (producer, _pool) = pooled_producer(1 << 40);
	producer.received();
	producer.proven();
	for n in 0..groups {
		let frame = Frame::new(Timestamp::from_millis(2 * n).unwrap(), &b"x"[..]);
		producer.create_group(frame).unwrap().finish_at(2 * n + 1).unwrap();
		producer.skip_groups(2 * n + 1..2 * n + 2);
	}
	for (order, fills, reports) in [
		(Order::Descending, false, true),
		(Order::Ascending, false, false),
		(Order::Descending, true, false),
	] {
		let _unanswered = fills.then(|| producer.requests());
		let mut subscriber =
			producer.subscribe(Subscription::default().with_ranges([Range::from(Start::Oldest).with_order(order)]));
		subscriber.record_mut().limit_gaps(FEW_GAPS as usize);
		let mut read = 0;
		loop {
			// One drop a group, as a publisher forwards them.
			if reports {
				let _ = subscriber.poll_drop(&kio::Waiter::noop());
			}
			match subscriber.poll_recv_group(&kio::Waiter::noop()) {
				Poll::Ready(Ok(Some(group))) => {
					if reports {
						(subscriber.record_mut()).tell(group.start..group.start + 1, Report::Final);
					}
					read += 1;
				}
				Poll::Pending => break,
				Poll::Ready(res) => panic!(
					"{order:?} fills={fills} reports={reports}: ended after {read} groups: {:?}",
					res.err()
				),
			}
		}
		assert_eq!(read, groups, "{order:?} fills={fills} reports={reports}");
	}
}

/// A backlog of groups with nothing named between them ends its reader too, whether or not its
/// upstream ever answers a fill for them.
#[test]
#[cfg(feature = "async")]
fn unnamed_gaps_in_a_backlog_end_its_reader() {
	let groups = 3 * FEW_GAPS;
	let (mut producer, _pool) = pooled_producer(1 << 40);
	producer.received();
	producer.proven();
	let _unanswered = producer.requests();
	let mut subscriber = producer.subscribe(Subscription::default().with_ranges([Range::from(Start::Oldest)]));
	subscriber.record_mut().limit_gaps(FEW_GAPS as usize);
	producer.start_at(2 * groups).unwrap();
	for n in 0..groups {
		let frame = Frame::new(Timestamp::from_millis(2 * n).unwrap(), &b"x"[..]);
		producer.create_group(frame).unwrap().finish_at(2 * n + 1).unwrap();
	}
	let mut read = 0;
	let err = loop {
		let _ = subscriber.poll_drop(&kio::Waiter::noop());
		match subscriber.poll_recv_group(&kio::Waiter::noop()) {
			Poll::Ready(Ok(Some(_))) => read += 1,
			Poll::Ready(Err(err)) => break err,
			_ => panic!(
				"the reader never ended: {read} groups, {} runs",
				subscriber.record().runs()
			),
		}
	};
	assert!(err.transient(), "{err}");
	assert!(read < groups, "ended after {read} groups");
}

/// The track accounts for a gap only once nothing there is still owed: a group evicted unread, or
/// one its subscription alone dropped, is asked for again, and a verdict it holds is reported.
#[test]
#[cfg(feature = "async")]
fn a_gap_is_given_only_once_nothing_there_is_owed() {
	let (producer, _pool) = pooled_producer(1 << 40);
	producer.received();
	producer.proven();
	for key in [0, 10] {
		let frame = Frame::new(Timestamp::from_millis(key).unwrap(), &b"x"[..]);
		producer.create_group(frame).unwrap().finish_at(key + 1).unwrap();
	}
	producer.skip_groups(1..3);
	let mut state = producer.state.write().ok().unwrap();
	let now = state.cache.pool().now_wall();
	state.data.production.arrivals.account(3..9, now);
	state.data.eviction.lost.evicted(5, now, 1);
	state.data.eviction.lost.dropped(7..8, now);
	for (gap, is) in [
		(1..3, Gap::Held),
		(3..5, Gap::Given),
		(5..6, Gap::Held),
		(7..8, Gap::Held),
		(9..10, Gap::Open),
		(10..11, Gap::Held),
	] {
		assert_eq!(state.judge_gap(&gap), is, "{gap:?}");
	}
}

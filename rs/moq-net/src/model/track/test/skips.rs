//! Skipped, dropped, and expired runs of groups, and what they settle.

use super::*;

#[test]
fn drop_changes_follow_split_coalesced_and_recreated_runs() {
	let producer = track_producer("test", Info::default());
	let indexed = || {
		let state = producer.state.read();
		let mut changed: Vec<_> = state.data.drops.changes.since(0).collect();
		changed.sort_by_key(|run| run.start);
		let current: Vec<_> = state.data.drops.map.iter().map(|(run, _)| run.clone()).collect();
		assert_eq!(changed, current, "one change entry per current drop run");
	};
	producer.drop_groups(10..20);
	producer.drop_groups(20..30);
	indexed();
	producer.drop_groups(15..25);
	indexed();
	// Still arriving, so the next drop ends it and covers it again.
	let _recreated = producer.create_empty(group::Info { start: 17 }).unwrap();
	indexed();
	producer.drop_groups(14..26);
	indexed();
	assert_eq!(
		producer.state.read().data.drops.changes.since(0).collect::<Vec<_>>(),
		vec![10..30]
	);
}

/// Creating a group past the next key says nothing about the gap: groups may be
/// created out of order, so a late one in it still reaches readers, and nothing is skipped.
#[test]
#[cfg(feature = "async")]
fn creating_a_group_past_a_gap_skips_nothing() {
	let producer = track_producer("test", Info::timed());
	let mut subscriber = producer.subscribe(replay().with_range(0..));
	let waiter = kio::Waiter::noop();
	write_group(&producer, 2);
	write_group(&producer, 5);
	assert!(producer.state.read().data.drops.map.is_empty());
	assert!(subscriber.poll_drop(&waiter).is_pending());
	assert_eq!(drain_groups(&mut subscriber), [5, 2]);

	write_group(&producer, 4);
	assert_eq!(drain_groups(&mut subscriber), [4]);
	assert!(producer.state.read().data.drops.map.is_empty());
}

/// Appending says the producer will not go back: every key below the new group it
/// never produced is skipped, down to 0, and readers are told at once.
#[test]
#[cfg(feature = "async")]
fn appending_skips_the_holes_below_it() {
	let producer = track_producer("test", Info::timed());
	let mut subscriber = producer.subscribe(replay().with_range(0..));
	let waiter = kio::Waiter::noop();
	write_group(&producer, 2);
	write_group(&producer, 5);
	write_group(&producer, 7);
	producer.append_next().unwrap().finish().unwrap();
	assert_eq!(subscriber.poll_drop(&waiter), Poll::Ready((0..2, Hole::Skip)));
	assert_eq!(subscriber.poll_drop(&waiter), Poll::Ready((3..5, Hole::Skip)));
	assert_eq!(subscriber.poll_drop(&waiter), Poll::Ready((6..7, Hole::Skip)));
	assert_eq!(drain_groups(&mut subscriber), [8, 7, 5, 2]);

	// The next append only names what was left since this one.
	write_group(&producer, 10);
	producer.append_next().unwrap().finish().unwrap();
	assert_eq!(subscriber.poll_drop(&waiter), Poll::Ready((9..10, Hole::Skip)));
	let skipped: Vec<_> = producer
		.state
		.read()
		.data
		.drops
		.map
		.iter()
		.map(|(run, hole)| (run.clone(), hole.clone()))
		.collect();
	assert_eq!(
		skipped,
		[
			(0..2, Hole::Skip),
			(3..5, Hole::Skip),
			(6..7, Hole::Skip),
			(9..10, Hole::Skip)
		]
	);
}

/// An append's skip leaves a drop below it alone, whatever its error: the publisher already
/// named that key, and the skip covers only what it left unsaid.
#[test]
#[cfg(feature = "async")]
fn appending_keeps_a_drop_below_it() {
	let producer = track_producer("test", Info::timed());
	write_group(&producer, 0);
	write_group(&producer, 4);
	producer.give_up(1..2, Hole::Drop);
	producer.append_next().unwrap().finish().unwrap();
	let drops: Vec<_> = producer
		.state
		.read()
		.data
		.drops
		.map
		.iter()
		.map(|(run, hole)| (run.clone(), hole.clone()))
		.collect();
	assert_eq!(drops, [(1..2, Hole::Drop), (2..4, Hole::Skip)]);
}

/// A drop a `Requests` handle gave stays settled once the cache forgets it: an append past
/// it does not skip it.
#[test]
#[cfg(feature = "async")]
fn an_append_keeps_a_drop_the_cache_forgot() {
	let producer = track_producer("test", Info::timed());
	let requests = producer.requests();
	requests.drop_groups(2..4).unwrap();
	producer.forget_drops(2..4);
	producer.append_key(6).unwrap().finish().unwrap();
	let drops: Vec<_> = producer
		.state
		.read()
		.data
		.drops
		.map
		.iter()
		.map(|(run, hole)| (run.clone(), hole.clone()))
		.collect();
	assert_eq!(drops, [(0..2, Hole::Skip), (4..6, Hole::Skip)]);
	// An empty range records nothing.
	requests.drop_groups(9..9).unwrap();
	#[expect(clippy::reversed_empty_ranges, reason = "a reversed range drops nothing")]
	requests.drop_groups(9..7).unwrap();
	assert_eq!(producer.state.read().data.drops.map.get(&9), None);
}

/// A drop the publisher's own fill gave is never later called a skip, even once the cache
/// forgets it: what it spanned is reported not found.
#[test]
#[cfg(feature = "async")]
fn an_append_keeps_a_fill_drop_the_cache_forgot() {
	let producer = fill_dropped_below_five();
	producer.append_key(8).unwrap().finish().unwrap();
	assert_eq!(drops_of(&producer), [(0..5, Hole::Drop), (6..8, Hole::Skip)]);
}

/// Keys between two separate fill drops were never asked for, so an append past both skips them.
#[test]
#[cfg(feature = "async")]
fn an_append_skips_between_fill_drops_the_cache_forgot() {
	let producer = track_producer("test", Info::timed());
	producer.append_key(0).unwrap().finish().unwrap();
	{
		let mut state = producer.modify().unwrap();
		for run in [2..3, 8..9] {
			state.record_lost(run.clone());
			state.drop_groups(run, Hole::Drop);
		}
	}
	producer.forget_drops(2..3);
	producer.forget_drops(8..9);
	producer.append_key(10).unwrap().finish().unwrap();
	assert_eq!(
		drops_of(&producer),
		[
			(1..2, Hole::Skip),
			(2..3, Hole::Drop),
			(3..8, Hole::Skip),
			(8..9, Hole::Drop),
			(9..10, Hole::Skip)
		]
	);
}

/// Fill drops stay exact up to the cap, then become the one span holding them all.
#[test]
fn fill_drop_records_collapse_past_the_cap() {
	let producer = track_producer("test", Info::timed());
	let mut state = producer.modify().unwrap();
	let cap = production::MAX_FILL_DROPS as u64;
	let record = |key: u64| 2 * key..2 * key + 1;
	for key in 0..cap {
		state.record_lost(record(key));
	}
	assert!(
		state
			.data
			.production
			.fill_drops
			.iter()
			.cloned()
			.eq((0..cap).map(record))
	);
	state.record_lost(record(cap));
	assert!(
		state
			.data
			.production
			.fill_drops
			.iter()
			.cloned()
			.eq(std::iter::once(0..2 * cap + 1))
	);
}

/// A fill split off for a group's later frames keeps that group owed after the last
/// `Requests` handle leaves, though the whole-group fill sharing its route has gone.
#[test]
#[cfg(feature = "async")]
fn a_frame_start_fill_keeps_its_group_past_the_last_handle() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	dynamic
		.create_group(Frame::new(Timestamp::from_millis(10).unwrap(), &b"x"[..]))
		.unwrap()
		.finish()
		.unwrap();
	let consumer = producer.consume();
	let waiter = kio::Waiter::noop();
	let whole = consumer.fetch_group(5, None);
	let mut suffix = consumer.fetch_group(
		5,
		group::Fetch {
			frame_start: 2,
			..Default::default()
		},
	);
	let mut fills = Vec::new();
	while let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) {
		fills.push(fill);
	}
	let (own, rest): (Vec<_>, Vec<_>) = fills
		.into_iter()
		.partition(|fill| fill.start() == Position { group: 5, frame: 2 });
	let [own] = <[_; 1]>::try_from(own).ok().expect("the suffix asks once");
	drop(whole);
	drop(rest);
	drop(dynamic);
	let mut group = own.accept(5, None).unwrap().expect("a fresh group");
	group.start_at(2).unwrap();
	group
		.write_frame(Frame::new(group.key_time(), bytes::Bytes::from_static(b"from2")))
		.unwrap();
	group.finish().unwrap();
	let Poll::Ready(Ok(group)) = kio::Task::poll(&mut *suffix, &waiter) else {
		panic!("the suffix fetch reads its group");
	};
	assert_eq!(group.index(), 2);
}

/// A track whose fill dropped keys 0..5 below a created group 5, with the cache having
/// forgotten that drop.
#[cfg(feature = "async")]
fn fill_dropped_below_five() -> Producer {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	dynamic
		.create_group(Frame::new(Timestamp::from_millis(5).unwrap(), &b"x"[..]))
		.unwrap()
		.finish()
		.unwrap();
	let mut subscriber = producer.subscribe(replay().with_range(0..));
	let waiter = kio::Waiter::noop();
	while let Poll::Ready(Ok(Some(_))) = subscriber.poll_recv_group(&waiter) {}
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("below the created group is a miss");
	};
	let groups = fill.start().group..fill.end();
	assert_eq!(groups, 0..5);
	fill.drop_groups(groups);
	producer.forget_drops(0..5);
	producer
}

#[cfg(feature = "async")]
fn drops_of(producer: &Producer) -> Vec<(ops::Range<u64>, Hole)> {
	let state = producer.state.read();
	state
		.data
		.drops
		.map
		.iter()
		.map(|(run, hole)| (run.clone(), hole.clone()))
		.collect()
}

/// A skip can leave the read cache while its writer still owes lower starts.
#[kio::test]
#[cfg(feature = "async")]
async fn publisher_skip_boundary_survives_expiry() {
	let producer = track_producer("test", Info::timed());
	let requests = producer.requests();
	let frame = |key| Frame::new(Timestamp::from_millis(key).unwrap(), &b"x"[..]);
	requests.create_group(frame(30)).unwrap().finish().unwrap();
	requests.skip_groups(20..21);
	elapse(&producer, cache::DEFAULT_EXPIRY * 2);
	producer.broadcast.pool.sweep();

	let mut reader = producer.subscribe(replay().with_range(20..21)).ordered();
	assert!(reader.next_item().now_or_never().is_none());
	let fill = requests.requested_fill().now_or_never().unwrap().unwrap().unwrap();
	assert_eq!(fill.start().group..fill.end(), 20..21);
	assert!(matches!(requests.create_group(frame(20)), Err(Error::Skipped)));
	requests.create_group(frame(10)).unwrap().finish().unwrap();
	requests.skip_groups(20..21);
	drop(fill);
	assert_eq!(reader.next_skip().await, Some(20..21));
	assert!(reader.next_item().await.unwrap().is_none());
}

/// A skip is final: creating or filling a group at a key an append or `skip_groups`
/// skipped is refused, while a dropped one may be created again.
#[test]
#[cfg(feature = "async")]
fn creating_a_skipped_key_is_refused() {
	let producer = track_producer("test", Info::timed());
	write_group(&producer, 0);
	write_group(&producer, 3);
	producer.append_next().unwrap().finish().unwrap();
	assert!(matches!(
		producer.create_empty(group::Info { start: 1 }),
		Err(Error::Skipped)
	));

	producer.skip_groups(5..7);
	assert!(matches!(
		producer.create_empty(group::Info { start: 6 }),
		Err(Error::Skipped)
	));
	// The next key, 5, was skipped too.
	assert!(matches!(producer.append_next(), Err(Error::Skipped)));
	// A later drop leaves a skipped key skipped.
	producer.give_up(1..2, Hole::Drop);
	assert!(matches!(
		producer.create_empty(group::Info { start: 1 }),
		Err(Error::Skipped)
	));
	// No fill holds a skipped key either.
	assert!(matches!(
		producer
			.state
			.write()
			.ok()
			.unwrap()
			.insert_group_request(6, group::Bounds::default(), None),
		Err(Error::Skipped)
	));
	// A dropped key may be created again.
	producer.give_up(9..10, Hole::Drop);
	write_group(&producer, 9);
}

/// A run given up longer than the pool's expiry window ago is forgotten by the sweep, even
/// on a track that caches nothing, so a pool with no byte target still bounds the drop set;
/// a run given up since stays.
#[test]
fn the_sweep_forgets_runs_past_the_expiry_window() {
	let producer = track_producer("test", Info::timed());
	producer.received();
	let pool = producer.broadcast.pool.clone();
	// A local track keeps what it skipped above its newest group, which its end relies on.
	let local = track_producer_pooled("local", pool.clone());
	local.skip_groups(5..10);
	let used = pool.used();
	producer.drop_groups(0..1);
	producer.drop_groups(2..3);
	elapse(&producer, cache::DEFAULT_EXPIRY / 2);
	producer.drop_groups(4..5);
	assert_eq!(pool.used(), used, "final runs and their expiry entries are unbilled");

	elapse(&producer, cache::DEFAULT_EXPIRY);
	pool.sweep();
	let held: Vec<_> = producer
		.state
		.read()
		.data
		.drops
		.map
		.iter()
		.map(|(run, _)| run.start)
		.collect();
	assert_eq!(held, [4], "only the run given up within the window stays");
	assert_eq!(pool.used(), used);
	assert!(
		producer.state.read().given_up(0).is_none(),
		"a forgotten run is unknown again"
	);

	elapse(&producer, cache::DEFAULT_EXPIRY);
	pool.sweep();
	assert!(producer.state.read().data.drops.map.is_empty());
	assert_eq!(pool.used(), used);
	assert!(local.state.read().skipped(5), "a local skip above the edge stays");
}

/// A live-only track keeps its skips across idle expiry, including the history
/// below its first group, even when the payloads on either side are gone.
#[test]
#[cfg(feature = "async")]
fn a_local_skip_between_held_groups_outlives_its_expiry() {
	let pool = cache::Pool::new(cache::Config::default().with_expiry(Duration::from_secs(10)));
	let producer = track_producer_pooled("test", pool.clone());
	let read = || {
		let mut ordered = producer
			.subscribe(Subscription::default().with_range(0..).with_max(None))
			.ordered();
		let mut items = Vec::new();
		while let Some(Ok(Some(item))) = ordered.next_item().now_or_never() {
			items.push(match item {
				Item::Group(group) => format!("g{}", group.start),
				Item::Gap { range, .. } => format!("gap{range:?}"),
			});
		}
		items
	};
	for millis in [1000, 3000, 4000] {
		producer
			.clone()
			.write_frame(Frame::new(Timestamp::from_millis(millis).unwrap(), &b"x"[..]))
			.unwrap();
	}
	let held = read();
	// Reading them again keeps the groups past their runs' expiry.
	elapse(&producer, Duration::from_secs(6));
	assert_eq!(read(), held);
	elapse(&producer, Duration::from_secs(7));
	pool.sweep();
	assert_eq!(held, ["g1000", "g3000", "g4000"]);
	assert_eq!(read(), held);

	elapse(&producer, Duration::from_secs(11));
	pool.sweep();
	assert_eq!(read(), ["gap1000..1001", "gap3000..3001", "g4000"]);
}

/// A received copy keeps the skip above each group it caches, so a reader of cached groups asks
/// its upstream for none of the gaps between them. The skip goes with the group below it, and a
/// stale drop, which a wider reader may overturn, never stays.
/// Mirrored in js/net/src/track.test.ts.
#[test]
#[cfg(feature = "async")]
fn a_received_skip_between_held_groups_outlives_its_expiry() {
	let expiry = Duration::from_secs(10);
	let pool = cache::Pool::new(cache::Config::default().with_expiry(expiry));
	let mut producer = track_producer_pooled("test", pool.clone());
	producer.received();
	producer.proven();
	producer.start_resolved(0).unwrap();
	let dynamic = producer.requests();
	let waiter = kio::Waiter::noop();
	let read = || {
		let mut reader = producer.subscribe(patient().with_range(0..40)).ordered();
		let keys: Vec<_> = std::iter::from_fn(|| match reader.next_item().now_or_never() {
			Some(Ok(Some(Item::Group(group)))) => Some(group.start),
			_ => None,
		})
		.collect();
		assert!(dynamic.poll_requested_fill(&waiter).is_pending(), "nothing is asked");
		keys
	};
	for key in [0, 10, 20, 30] {
		write_group(&producer, key);
		producer.skip_groups(key + 1..key + 10);
	}
	producer.give_up(40..41, Hole::stale(Duration::ZERO));
	// Reading them again keeps the groups past their skips' expiry.
	elapse(&producer, expiry * 6 / 10);
	assert_eq!(read(), [0, 10, 20, 30]);
	elapse(&producer, expiry * 7 / 10);
	pool.sweep();
	assert_eq!(read(), [0, 10, 20, 30]);
	{
		let state = producer.state.read();
		assert!([5, 15, 25].into_iter().all(|key| state.skipped(key)));
		assert!(!state.data.drops.map.contains_key(&40), "a stale drop expires");
	}

	// Nobody reads the groups any more, so their skips go with them.
	elapse(&producer, expiry * 2);
	pool.sweep();
	pool.sweep();
	let state = producer.state.read();
	assert!(!state.data.lookup.contains_key(&0));
	assert!([5, 15, 25].into_iter().all(|key| !state.skipped(key)));
}

/// A forgotten run reaching a local track's first arrival extends it down, so a group
/// landing below it later opens no gap over the run for a reader to wait on.
#[test]
#[cfg(feature = "async")]
fn a_forgotten_run_under_the_first_arrival_stays_accounted() {
	let producer = track_producer("test", Info::timed());
	producer.give_up(1..2, Hole::Drop);
	write_group(&producer, 2);
	producer.forget_drops(1..2);
	write_group(&producer, 0);
	assert!(
		producer.state.read().data.production.arrivals.covers(0..3),
		"group 1 is not waited for"
	);
}

/// A received copy whose end a dropped gap let it reach stays ended once that run expires,
/// even for a reader whose budget outlasts the run, which would otherwise wait on the gap.
#[test]
#[cfg(feature = "async")]
fn a_reached_end_outlives_its_expired_drops() {
	let pool = cache::Pool::new(cache::Config::default().with_expiry(Duration::from_secs(10)));
	let mut producer = track_producer_pooled("test", pool.clone());
	producer.received();
	let mut subscriber = producer.subscribe(patient());
	write_group(&producer, 0);
	producer.drop_groups(1..2);
	write_group(&producer, 2);
	producer.finish_at(Position::group(3)).unwrap();
	drain_groups(&mut subscriber);
	let waiter = kio::Waiter::noop();
	assert!(matches!(subscriber.poll_recv_group(&waiter), Poll::Ready(Ok(None))));

	elapse(&producer, Duration::from_secs(40));
	pool.sweep();
	assert!(producer.state.read().data.drops.map.is_empty(), "the run expired");
	assert!(matches!(subscriber.poll_recv_group(&waiter), Poll::Ready(Ok(None))));
	let mut late = producer.subscribe(patient());
	drain_groups(&mut late);
	assert!(matches!(late.poll_recv_group(&waiter), Poll::Ready(Ok(None))));
}

/// A received copy that reached its end through a dropped gap, after that run expires.
#[cfg(feature = "async")]
fn reached_then_expired() -> (Producer, Subscriber, cache::Pool) {
	let pool = cache::Pool::new(cache::Config::default().with_expiry(Duration::from_secs(10)));
	let mut producer = track_producer_pooled("test", pool.clone());
	producer.received();
	let mut subscriber = producer.subscribe(patient());
	write_group(&producer, 0);
	producer.drop_groups(1..2);
	write_group(&producer, 2);
	producer.finish_at(Position::group(3)).unwrap();
	drain_groups(&mut subscriber);
	let waiter = kio::Waiter::noop();
	assert!(matches!(subscriber.poll_recv_group(&waiter), Poll::Ready(Ok(None))));
	elapse(&producer, Duration::from_secs(40));
	pool.sweep();
	assert!(producer.state.read().data.drops.map.is_empty(), "the run expired");
	(producer, subscriber, pool)
}

/// A reached end refined mid-group by a peer that named the boundary first stays reached
/// after its dropped gap is forgotten, since the forgotten run stays accounted for.
#[test]
#[cfg(feature = "async")]
fn a_refined_end_stays_reached_after_its_drops_expire() {
	let (mut producer, _subscriber, _pool) = reached_then_expired();
	producer.finish_at(Position { group: 2, frame: 1 }).unwrap();
	let mut late = producer.subscribe(patient());
	drain_groups(&mut late);
	assert!(matches!(
		late.poll_recv_group(&kio::Waiter::noop()),
		Poll::Ready(Ok(None))
	));
}

/// A reached end settles an abort after its dropped gap is forgotten: readers end cleanly.
#[test]
#[cfg(feature = "async")]
fn an_abort_after_a_reached_end_drops_expire_ends_readers_cleanly() {
	let (producer, mut subscriber, _pool) = reached_then_expired();
	producer.abort(Error::Stream(StreamError::Cancel)).unwrap();
	assert!(matches!(
		subscriber.poll_recv_group(&kio::Waiter::noop()),
		Poll::Ready(Ok(None))
	));
}

/// A reader that judged a dropped run before the pool forgot it keeps that verdict as its
/// own, so it asks no fill for the run once the track forgets it; only a reader that never
/// judged it finds it unknown and asks.
#[test]
#[cfg(feature = "async")]
fn a_forgotten_run_is_asked_only_by_a_reader_that_never_judged_it() {
	let pool = cache::Pool::new(cache::Config::default().with_expiry(Duration::from_secs(10)));
	let producer = track_producer_pooled("test", pool.clone());
	producer.received();
	let dynamic = producer.requests();
	let mut subscriber = producer.subscribe(patient().ordered(Order::Ascending));
	write_group(&producer, 0);
	producer.drop_groups(1..2);
	write_group(&producer, 2);
	let waiter = kio::Waiter::noop();
	let Poll::Ready(Ok(Some(first))) = subscriber.poll_recv_group(&waiter) else {
		panic!("group 0 is handed out");
	};
	assert_eq!(first.start, 0);
	assert!(
		dynamic.poll_requested_fill(&waiter).is_pending(),
		"a dropped run asks no fill"
	);

	elapse(&producer, Duration::from_secs(40));
	pool.sweep();
	assert!(producer.state.read().data.drops.map.is_empty(), "the run expired");
	let _ = subscriber.poll_recv_group(&waiter);
	assert!(
		dynamic.poll_requested_fill(&waiter).is_pending(),
		"the reader keeps its verdict on the forgotten run"
	);

	let mut later = producer.subscribe(patient());
	let _ = later.poll_recv_group(&waiter);
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("a reader that never judged the run asks a fill for it");
	};
	// With group 0, which expired too.
	assert_eq!(fill.start().group..fill.end(), 0..2);
}

/// A forgotten stale drop under the start stays unknown, since a newer upstream subscription
/// judges it afresh: only a skip there, which is final, is accounted.
#[test]
#[cfg(feature = "async")]
fn a_forgotten_stale_drop_under_the_start_stays_unknown() {
	let mut producer = track_producer_pooled("test", cache::Pool::new(cache::Config::default()));
	producer.received();
	producer.proven();
	producer.start_resolved(10).unwrap();
	producer.give_up(0..4, Hole::stale(Duration::from_secs(1)));
	producer.skip_received(4..8);
	producer.forget_drops(0..8);
	let state = producer.state.read();
	assert_eq!(
		state.data.production.arrivals.accounted(0..4).count(),
		0,
		"the stale drop stays unknown"
	);
	assert!(state.data.production.arrivals.covers(4..8), "the skip is accounted");
	assert_eq!(state.data.production.arrivals.lowest(), None, "nothing arrived");
}

/// A copy whose wire names every start forgets the skip below where its feed starts once
/// the pool's expiry window passes. A reader from the oldest group then asks a fill for the
/// keys under the start, and the upstream's answer settles them: the live feed never
/// delivers there, so the copy waits on nothing more for them.
#[test]
#[cfg(feature = "async")]
fn a_forgotten_skip_below_the_start_settles_on_the_fill_answer() {
	let pool = cache::Pool::new(cache::Config::default().with_expiry(Duration::from_secs(10)));
	let mut producer = track_producer_pooled("test", pool.clone());
	producer.received();
	producer.proven();
	producer.start_resolved(2).unwrap();
	let dynamic = producer.requests();
	producer.skip_received(0..2);
	write_group(&producer, 2);
	elapse(&producer, Duration::from_secs(40));
	write_group(&producer, 3);
	pool.sweep();
	assert!(producer.state.read().data.drops.map.is_empty(), "the skip expired");

	let mut later = producer.subscribe(patient()).ordered();
	assert!(later.next_item().now_or_never().is_none(), "the keys under 3 are owed");
	let waiter = kio::Waiter::noop();
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("the reader asks a fill for the keys under the start");
	};
	assert_eq!(fill.start().group..fill.end(), 0..3);
	fill.drop_groups(0..3);
	let items: Vec<_> = std::iter::from_fn(|| match later.next_item().now_or_never() {
		Some(Ok(Some(Item::Group(group)))) => Some(format!("g{}", group.start)),
		Some(Ok(Some(Item::Gap { range, .. }))) => Some(format!("gap{range:?}")),
		_ => None,
	})
	.collect();
	assert_eq!(
		items,
		["gap0..3", "g3"],
		"the fill's answer settles the keys under the start"
	);
	// Accounting them left the floor alone, so a start cleared later opens no gap under it.
	producer.start_at(None).unwrap();
	assert_eq!(producer.state.read().tail_floor(), 2);
}

/// A bounded read owes the keys its local floor keeps out until a skip accounts for them.
/// One its track forgot once the pool's expiry window passed is unknown again, so the read
/// asks a fill for it rather than wait for good, and ends on the upstream's answer.
#[test]
#[cfg(feature = "async")]
fn a_bounded_read_asks_again_for_a_kept_out_skip_its_track_forgot() {
	let pool = cache::Pool::new(cache::Config::default().with_expiry(Duration::from_secs(10)));
	let producer = track_producer_pooled("test", pool.clone());
	producer.received();
	let dynamic = producer.requests();
	write_group(&producer, 0);
	write_group(&producer, 6);
	let mut subscriber = producer.subscribe(Subscription::default().with_range(0..7));
	assert_eq!(drain_groups(&mut subscriber), [6, 0]);
	let mut subscriber = subscriber.with_range(6..7);
	let waiter = kio::Waiter::noop();
	producer.skip_groups(3..6);
	assert!(subscriber.poll_recv_group(&waiter).is_pending(), "1 and 2 are owed");
	assert!(
		dynamic.poll_requested_fill(&waiter).is_pending(),
		"the feed still owes them"
	);

	elapse(&producer, Duration::from_secs(60));
	pool.sweep();
	producer.skip_groups(1..3);
	assert!(
		subscriber.poll_recv_group(&waiter).is_pending(),
		"3 to 5 were forgotten"
	);
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("the forgotten skip is asked of a fill");
	};
	assert_eq!(fill.start().group..fill.end(), 3..6);
	// The upstream's answer, which a session records as the subscription's own skip.
	producer.skip_groups(3..6);
	assert!(matches!(subscriber.poll_recv_group(&waiter), Poll::Ready(Ok(None))));
}

/// A forgotten kept-out run spanning a history range and a live join is judged per budget:
/// the live part gone stale is given up, while the history part, which never goes stale,
/// stays asked.
#[test]
#[cfg(feature = "async")]
fn a_forgotten_kept_out_run_is_judged_by_each_ranges_budget() {
	let pool = cache::Pool::new(cache::Config::default().with_expiry(Duration::from_secs(10)));
	let producer = track_producer_pooled("test", pool.clone());
	producer.received();
	let dynamic = producer.requests();
	write_group(&producer, 0);
	write_group(&producer, 6);
	let live = Start::Live {
		min: None,
		max: Some(Duration::from_secs(1)),
	};
	let mut subscriber = producer.subscribe(Subscription::default().with_ranges([
		Range {
			start: Start::Time(0),
			end: Some(2),
			..Default::default()
		},
		Range {
			start: live,
			end: Some(7),
			..Default::default()
		},
	]));
	assert_eq!(drain_groups(&mut subscriber), [6, 0]);
	let mut subscriber = subscriber.with_range(6..8);
	let waiter = kio::Waiter::noop();
	producer.skip_groups(1..6);
	assert!(subscriber.poll_recv_group(&waiter).is_pending(), "7 is owed");

	// Past the pool's expiry window the track forgot the skip, so the read asks for it all
	// once 7 would otherwise end it.
	elapse(&producer, Duration::from_secs(60));
	pool.sweep();
	write_group(&producer, 7);
	assert_eq!(drain_groups(&mut subscriber), [7]);
	assert!(subscriber.poll_recv_group(&waiter).is_pending());
	let mut fills = Vec::new();
	while let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) {
		fills.push(fill);
	}
	let asked: Vec<_> = fills.iter().map(|fill| fill.start().group..fill.end()).collect();
	assert!(asked.iter().any(|run| run.contains(&1)), "{asked:?}");

	// 3 to 5 go stale behind 7, but 1 and 2 never do.
	elapse(&producer, Duration::from_secs(2));
	assert!(subscriber.poll_recv_group(&waiter).is_pending(), "1 and 2 are owed");
	assert!(fills.iter().any(|fill| fill.is_wanted(1)));
	assert!(!fills.iter().any(|fill| fill.is_wanted(3)));
	producer.skip_groups(1..3);
	assert!(matches!(subscriber.poll_recv_group(&waiter), Poll::Ready(Ok(None))));
}

/// A fill asked for a kept-out key is withdrawn once the feed ends the read: nothing reads
/// it, and a read polled again asks anew.
#[test]
#[cfg(feature = "async")]
fn a_kept_out_fill_is_withdrawn_when_the_feed_ends() {
	let pool = cache::Pool::new(cache::Config::default().with_expiry(Duration::from_secs(10)));
	let mut producer = track_producer_pooled("test", pool.clone());
	producer.received();
	let dynamic = producer.requests();
	write_group(&producer, 0);
	write_group(&producer, 6);
	let mut subscriber = producer.subscribe(Subscription::default().with_range(0..7));
	assert_eq!(drain_groups(&mut subscriber), [6, 0]);
	let mut subscriber = subscriber.with_range(6..7);
	let waiter = kio::Waiter::noop();
	producer.skip_groups(3..6);
	elapse(&producer, Duration::from_secs(60));
	pool.sweep();
	producer.skip_groups(1..3);
	assert!(subscriber.poll_recv_group(&waiter).is_pending());
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("the forgotten skip is asked of a fill");
	};
	assert!(fill.is_wanted(3));

	producer.finish_at(Position::group(7)).unwrap();
	assert!(matches!(subscriber.poll_recv_group(&waiter), Poll::Ready(Ok(None))));
	assert!(!fill.is_wanted(3), "nobody waits on the kept-out fill");
}

/// A source refusing a fill in disjoint groups leaves a bounded history of final drops.
#[test]
#[cfg(feature = "async")]
fn a_fragmented_fill_refusal_stays_within_the_pool() {
	const RUNS: u64 = 2 * MAX_FINAL_RUNS as u64;
	const START: u64 = 2 * RUNS;
	let capacity = 64 * (RUN_OVERHEAD + BORN_OVERHEAD);
	let (mut producer, pool) = pooled_producer(capacity);
	let dynamic = producer.requests();
	let mut subscriber = producer.subscribe(replay().with_range(0..));
	producer.start_at(START).unwrap();
	write_group(&producer, START);
	assert_eq!(drain_groups(&mut subscriber), [START]);
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&kio::Waiter::noop()) else {
		panic!("the miss below the start is asked");
	};
	// Nothing arrives once the feed ends, so a refusal is a verdict on the track.
	producer.finish_shared().unwrap();
	for run in 0..RUNS {
		fill.drop_groups(2 * run..2 * run + 1);
	}
	let held = producer.state.read().data.drops.map.len() as u64;
	assert_eq!(held, MAX_FINAL_RUNS as u64);
	assert!(
		pool.used() <= capacity + 2 * (RUN_OVERHEAD + BORN_OVERHEAD) + 1024,
		"{}",
		pool.used()
	);
}

/// A group its publisher holds waiting for stream credit stays above the record's fold, so
/// giving way still takes back what its publisher told its wire of it: a fold over it would
/// leave it told, never offered again nor reported.
#[test]
#[cfg(feature = "async")]
fn a_held_group_stays_above_the_fold() {
	const RUNS: u64 = 1000;
	let (producer, pool) = pooled_producer(1 << 30);
	producer.received();
	let waiter = kio::Waiter::noop();
	let mut subscriber = producer.subscribe(
		Subscription::default()
			.with_max(Duration::from_secs(60))
			.with_range(0..),
	);
	let write = |key: u64| {
		producer
			.append_group(Frame::new(Timestamp::from_millis(key).unwrap(), vec![0u8; 16 * 1024]))
			.unwrap()
	};
	// A flood of drops, each between two groups handed out: final runs, but none adjacent to
	// coalesce with another, so the record bills each until a debt folds them.
	for run in 0..RUNS {
		producer.give_up(2 * run + 1..2 * run + 2, Hole::Drop);
		subscriber.record_mut().delivered.insert(2 * run);
	}
	while subscriber.poll_drop(&waiter).is_ready() {}

	// Handed out and told as served, it waits for credit.
	let held = 2 * RUNS;
	let _first = write(held);
	let Poll::Ready(Ok(Some(group))) = subscriber.poll_recv_group(&waiter) else {
		panic!("the group is read");
	};
	assert_eq!(group.start, held);
	subscriber.record_mut().tell(held..held + 1, Report::Final);
	subscriber.hold(Some(held));

	// The pool shrinks, and the reads of the groups that land after it accrue the debt they
	// pay, as one taking its place would.
	pool.resize(64 * (RUN_OVERHEAD + BORN_OVERHEAD));
	let mut writing = Vec::new();
	for key in held + 1..held + 64 {
		writing.push(write(key));
		let Poll::Ready(Ok(Some(group))) = subscriber.poll_recv_group(&waiter) else {
			panic!("group {key} is read");
		};
		assert_eq!(group.start, key);
		if subscriber.record().folded(held - 1) {
			break;
		}
	}
	assert!(subscriber.record().folded(held - 1), "the flood folded");

	subscriber.record_mut().untell(held..held + 1);
	assert!(!subscriber.record().told(held), "its served mark is taken back");
}

/// A flood a reader reported, fragmented into runs alternating with handed-out groups,
/// bills its record too. Final stretches may fold as the reader reports them. Once the
/// pool shrinks, even the remaining stale runs fold and none is reported again.
#[test]
fn a_reported_flood_folds_into_the_floor() {
	const RUNS: u64 = 1000;
	let budget = Duration::from_secs(1);
	for stale in [false, true] {
		let (producer, pool) = pooled_producer(1 << 30);
		producer.received();
		let waiter = kio::Waiter::noop();
		let mut subscriber = producer.subscribe(Subscription::default().with_max(budget).with_range(0..));
		let hole = match stale {
			true => Hole::stale(budget),
			false => Hole::Drop,
		};
		let mut reported = RangeSet::new();
		for run in 0..RUNS {
			producer.give_up(2 * run..2 * run + 1, hole.clone());
			subscriber.record_mut().delivered.insert(2 * run + 1);
		}
		while let Poll::Ready((run, _)) = subscriber.poll_drop(&waiter) {
			if reported.is_empty() {
				// The first poll bills the fragmented handouts before any report can fold.
				assert_eq!(pool.recorded(), (RUNS - 1) * super::super::super::record::RUN_OVERHEAD);
			}
			assert!(!reported.overlaps(&run), "stale={stale}: {run:?} reported twice");
			reported.insert(run);
		}
		assert_eq!(
			reported.iter().map(|run| run.end - run.start).sum::<u64>(),
			RUNS,
			"stale={stale}"
		);
		assert!(subscriber.poll_recv_group(&waiter).is_pending(), "stale={stale}");

		// The pool shrinks, and groups the reader reads above the flood accrue its debt: the
		// track sheds stale verdicts first, then the reader pays.
		let capacity = 64 * (RUN_OVERHEAD + BORN_OVERHEAD);
		pool.resize(capacity);
		let mut read = None;
		for key in 2 * RUNS..2 * RUNS + 64 {
			let mut group = producer.create_empty(group::Info { start: key }).unwrap();
			group
				.write_frame(Frame::new(Timestamp::from_millis(key).unwrap(), vec![0u8; 16 * 1024]))
				.unwrap();
			group.finish().unwrap();
			match subscriber.poll_recv_group(&waiter) {
				Poll::Ready(Ok(Some(group))) => assert_eq!(group.start, key, "stale={stale}"),
				res => {
					read = Some(res.map(|res| res.map(|_| ())));
					break;
				}
			}
		}
		assert!(read.is_none(), "stale={stale}: the reader runs on");
		assert!(
			subscriber.record().folded(2 * RUNS - 1),
			"stale={stale}: the flood folded"
		);
		while let Poll::Ready((run, _)) = subscriber.poll_drop(&waiter) {
			assert!(
				!reported.overlaps(&run),
				"stale={stale}: {run:?}, folded, was reported again"
			);
		}
		assert!(
			pool.used() <= capacity + 2 * (16 * 1024 + cache::ENTRY_OVERHEAD),
			"stale={stale}: the pool holds {} past {capacity}",
			pool.used()
		);
	}
}

/// A stale flood of disjoint runs bills the pool and sheds its lowest runs to stay
/// within it, with no cached group to evict; a shed run is unknown again.
#[test]
fn a_stale_flood_stays_within_the_pool() {
	const RUNS: u64 = 1000;
	let capacity = 64 * (RUN_OVERHEAD + BORN_OVERHEAD);
	let (producer, pool) = pooled_producer(capacity);
	// A peer's drops, which a received copy holds.
	producer.received();
	for run in 0..RUNS {
		producer.give_up(2 * run..2 * run + 1, Hole::stale(Duration::from_secs(30)));
		assert!(
			pool.used() <= capacity + 2 * (RUN_OVERHEAD + BORN_OVERHEAD),
			"run {run} took the pool to {}",
			pool.used()
		);
	}
	let held: Vec<_> = producer
		.state
		.read()
		.data
		.drops
		.map
		.iter()
		.map(|(run, _)| run.clone())
		.collect();
	// Each disjoint run is an entry in the drop set and one in its expiry index.
	assert_eq!(pool.used(), held.len() as u64 * (RUN_OVERHEAD + BORN_OVERHEAD));
	let lowest = held.first().expect("the newest runs stay").start;
	assert!(lowest > 0, "the lowest runs were shed first");
	assert!(
		held.windows(2).all(|pair| pair[1].start == pair[0].start + 2),
		"only a prefix was shed"
	);
	assert_eq!(held.last().map(|run| run.start), Some(2 * (RUNS - 1)));
	assert!(
		!producer.state.read().data.production.arrivals.has_gaps(),
		"the shed runs are accounted for without fragmenting the arrivals"
	);
	assert!(
		producer.state.read().given_up(0).is_none(),
		"a shed run is unknown again"
	);
}

/// A peer fragmenting its arrivals under a grace that never folds a gap bills each run to
/// the pool, which folds the oldest gaps early to stay within it.
#[test]
fn an_arrival_flood_stays_within_the_pool() {
	const GROUPS: u64 = 1000;
	let capacity = 64 * ledger::RUN_OVERHEAD;
	let (producer, pool) = pooled_producer(capacity);
	producer.received();
	// A reader that waits an hour for a late group, so no gap folds by its grace.
	let _subscriber = producer.subscribe(Subscription::default().with_max(Duration::from_secs(3600)));
	for group in 0..GROUPS {
		write_group(&producer, 2 * group);
	}
	let state = producer.state.read();
	let runs = state.data.production.arrivals.len() as u64;
	assert!(runs > 1, "the youngest gaps are still waited for");
	assert!(runs < GROUPS, "the oldest gaps were folded");
	assert_eq!(
		state.data.production.arrivals_bill.size(),
		(runs - 1) * ledger::RUN_OVERHEAD
	);
	assert!(
		pool.used() <= capacity + 2 * cache::ENTRY_OVERHEAD,
		"the arrivals took the pool to {}",
		pool.used()
	);
	assert!(
		state.data.production.arrivals.covers(0..3),
		"a folded gap is no longer waited for"
	);
}

/// A history-backed skip kept above the track's edge is dated once the edge passes it, so the next
/// expiry scan past its window forgets it with no other drop to rearm it.
#[test]
fn a_kept_local_skip_expires_once_the_edge_passes_it() {
	let producer = track_producer("test", Info::timed());
	let _history = producer.requests();
	let pool = producer.broadcast.pool.clone();
	producer.skip_groups(0..10);
	elapse(&producer, cache::DEFAULT_EXPIRY * 2);
	pool.sweep();
	assert!(producer.state.read().skipped(0), "a skip above the edge stays");

	// The write's own expiry scan finds the skip, with nothing else to rearm it.
	let _group = producer.create_empty(group::Info { start: 10 }).unwrap();
	let state = producer.state.read();
	assert!(!state.skipped(0), "the edge passed the skip");
	assert!(state.data.drops.born.is_empty(), "its expiry went with it");
}

/// Skips are kept and reported as runs: a huge `skip_groups` or append gap costs one
/// entry and one report, whatever its length.
#[test]
#[cfg(feature = "async")]
fn a_huge_skip_costs_one_run() {
	const FAR: u64 = 1 << 61;
	let waiter = kio::Waiter::noop();
	// Presented just after group 0, since its key in milliseconds overflows.
	let write_far = |producer: &Producer| {
		let mut group = producer.create_empty(group::Info { start: FAR }).unwrap();
		group
			.write_frame(Frame::new(Timestamp::from_millis(1).unwrap(), &b"x"[..]))
			.unwrap();
		group.finish().unwrap();
	};
	let producer = track_producer("test", Info::timed());
	let mut subscriber = producer.subscribe(replay().with_range(0..));
	write_group(&producer, 0);
	producer.skip_groups(1..FAR);
	assert_eq!(producer.state.read().data.drops.map.iter().count(), 1);
	assert_eq!(subscriber.poll_drop(&waiter), Poll::Ready((1..FAR, Hole::Skip)));
	write_far(&producer);
	assert_eq!(drain_groups(&mut subscriber), [FAR, 0]);
	assert!(subscriber.poll_drop(&waiter).is_pending());

	let producer = track_producer("test", Info::timed());
	let mut subscriber = producer.subscribe(replay().with_range(0..));
	write_group(&producer, 0);
	write_far(&producer);
	producer.append_next().unwrap().finish().unwrap();
	assert_eq!(producer.state.read().data.drops.map.iter().count(), 1);
	assert_eq!(subscriber.poll_drop(&waiter), Poll::Ready((1..FAR, Hole::Skip)));
	assert_eq!(drain_groups(&mut subscriber), [FAR + 1, FAR, 0]);
}

/// A dropped key may be created again, as a group stream wins over its drop, such as
/// one whose group was aborted: only a skip is final.
#[test]
#[cfg(feature = "async")]
fn an_aborted_key_is_created_again() {
	let producer = track_producer("test", Info::timed());
	let mut subscriber = producer.subscribe(replay().with_range(0..));
	let group = producer.create_empty(group::Info { start: 0 }).unwrap();
	group.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
	write_group(&producer, 0);
	producer.append_next().unwrap().finish().unwrap();
	assert!(producer.state.read().data.drops.map.is_empty());
	let mut read = drain_groups(&mut subscriber);
	read.dedup();
	assert_eq!(read, [1, 0]);
}

/// `skip_groups` leaves a cached group alone, and replaces every drop, final or stale: the
/// skip is final, so a new upstream subscription never supersedes it.
#[test]
#[cfg(feature = "async")]
fn skipping_replaces_every_drop_but_leaves_a_cached_group() {
	let producer = track_producer("test", Info::timed());
	write_group(&producer, 1);
	producer.give_up(3..4, Hole::Drop);
	producer.give_up(4..5, Hole::stale(Duration::from_secs(1)));
	producer.skip_groups(0..5);
	producer.supersede_stale();
	let drops: Vec<_> = producer
		.state
		.read()
		.data
		.drops
		.map
		.iter()
		.map(|(run, hole)| (run.clone(), hole.clone()))
		.collect();
	assert_eq!(drops, [(0..1, Hole::Skip), (2..5, Hole::Skip)]);
}

/// An appended first group skips every key below it, down to 0: a time-keyed track's first
/// group starts at its wall-clock time, and a reader asking from the oldest group must not
/// wait on the keys below it. A received copy's append skips nothing below its first group.
#[test]
#[cfg(feature = "async")]
fn appending_the_first_group_skips_everything_below() {
	let producer = track_producer("test", Info::timed());
	let mut subscriber = producer.subscribe(replay().with_range(0..));
	let waiter = kio::Waiter::noop();
	producer.append_key(5).unwrap().finish().unwrap();
	assert_eq!(subscriber.poll_drop(&waiter), Poll::Ready((0..5, Hole::Skip)));
	assert_eq!(drain_groups(&mut subscriber), [5]);

	let copy = track_producer("test", Info::timed());
	copy.received();
	copy.append_key(5).unwrap().finish().unwrap();
	assert!(copy.state.read().data.drops.map.is_empty());
}

/// An append after a created first group skips from 0, not from the created group: the
/// producer said it will not go back, and nothing below the created group was produced.
#[test]
#[cfg(feature = "async")]
fn appending_after_a_created_group_skips_from_zero() {
	let producer = track_producer("test", Info::timed());
	let mut subscriber = producer.subscribe(replay().with_range(0..));
	write_group(&producer, 3);
	producer.append_next().unwrap().finish().unwrap();
	let drops: Vec<_> = producer
		.state
		.read()
		.data
		.drops
		.map
		.iter()
		.map(|(run, hole)| (run.clone(), hole.clone()))
		.collect();
	assert_eq!(drops, [(0..3, Hole::Skip)]);
	assert_eq!(drained_drops(&mut subscriber), [(0, 3)]);
}

/// A received copy's groups land in any order, so a gap above its newest is still owed.
#[test]
#[cfg(feature = "async")]
fn a_received_gap_is_not_skipped() {
	let producer = track_producer("test", Info::timed());
	producer.received();
	let mut subscriber = producer.subscribe(replay().with_range(0..));
	write_group(&producer, 2);
	write_group(&producer, 5);
	assert!(producer.state.read().data.drops.map.is_empty());
	assert!(drained_drops(&mut subscriber).is_empty());
	write_group(&producer, 3);
	assert_eq!(drain_groups(&mut subscriber), [5, 3, 2]);
}

/// A received stale run a new upstream subscription supersedes is unknown again, and a group
/// that subscription delivers wins over its drop.
#[test]
#[cfg(feature = "async")]
fn superseded_stale_runs_are_unknown_again() {
	let producer = track_producer("test", Info::timed());
	let budget = Duration::from_millis(500);
	let mut subscriber = producer.subscribe(
		Subscription::default()
			.with_ranges([Range::groups(0..)])
			.with_max(budget),
	);
	let waiter = kio::Waiter::noop();
	producer.give_up(1..2, Hole::stale(budget));
	producer.supersede_stale();
	assert!(
		subscriber.poll_drop(&waiter).is_pending(),
		"no verdict under the new subscription"
	);
	assert!(producer.state.read().data.drops.map.is_empty());
	write_group(&producer, 1);
	assert_eq!(drain_groups(&mut subscriber), [1]);
}

/// A superseded stale run leaves nothing a cursor still holds to report, even the part
/// of it queued behind an earlier report.
#[test]
#[cfg(feature = "async")]
fn superseding_withdraws_a_partly_reported_stale_run() {
	let producer = track_producer("test", Info::timed());
	let budget = Duration::from_millis(500);
	// Held above the runs, so the join reaching back past it reads every group above them.
	write_group(&producer, 7);
	let mut subscriber = producer.subscribe(within(budget, None));
	let waiter = kio::Waiter::noop();
	producer.drop_groups(4..5);
	assert_eq!(subscriber.poll_drop(&waiter), Poll::Ready((4..5, Hole::Drop)));
	producer.give_up(3..7, Hole::stale(budget));
	assert_eq!(subscriber.poll_drop(&waiter), Poll::Ready((3..4, Hole::stale(budget))));
	producer.supersede_stale();
	assert!(subscriber.poll_drop(&waiter).is_pending(), "5 and 6 are unknown again");
}

/// A report describes a miss, not a delivery: a late group is still handed out once.
#[test]
#[cfg(feature = "async")]
fn a_reported_drop_still_allows_a_late_group() {
	let producer = track_producer("test", Info::timed());
	let mut subscriber = producer.subscribe(replay());
	let waiter = kio::Waiter::noop();
	producer.drop_groups(2..4);
	assert_eq!(subscriber.poll_drop(&waiter), Poll::Ready((2..4, Hole::Drop)));
	assert!(subscriber.poll_drop(&waiter).is_pending());
	write_group(&producer, 3);
	assert_eq!(drain_groups(&mut subscriber), [3]);
	assert!(subscriber.poll_drop(&waiter).is_pending());
	assert!(drain_groups(&mut subscriber).is_empty());
}

/// A drop ends a group still arriving at once, for the reader already holding it, before
/// any stream reset or track end. A group that finished here stays whole.
#[test]
#[cfg(feature = "async")]
fn a_drop_ends_a_held_group() {
	let producer = track_producer("test", Info::timed());
	let mut subscriber = producer.subscribe(replay().ordered(Order::Ascending));
	let mut open = producer.create_empty(group::Info { start: 0 }).unwrap();
	open.write_frame(Frame::new(open.key_time(), &b"a"[..])).unwrap();
	let mut finished = producer.create_empty(group::Info { start: 1 }).unwrap();
	finished
		.write_frame(Frame::new(finished.key_time(), &b"b"[..]))
		.unwrap();
	finished.finish().unwrap();

	let mut held = subscriber.assert_group();
	assert_eq!(
		&held.read_frame().now_or_never().unwrap().unwrap().unwrap().payload[..],
		b"a"
	);
	assert!(
		held.read_frame().now_or_never().is_none(),
		"the group is still arriving"
	);

	producer.drop_groups(0..2);
	assert!(matches!(
		held.read_frame().now_or_never(),
		Some(Err(Error::Stream(StreamError::NotFound)))
	));
	let mut whole = subscriber.assert_group();
	assert_eq!(whole.start, 1);
	assert_eq!(
		&whole.read_frame().now_or_never().unwrap().unwrap().unwrap().payload[..],
		b"b"
	);
	assert!(matches!(whole.read_frame().now_or_never(), Some(Ok(None))));
}

/// A drop judges the subscription, not a fetch: a fetched head still arriving keeps
/// serving the group to its end after the drop ends the live copy.
#[kio::test]
#[cfg(feature = "async")]
async fn a_drop_spares_a_fetched_head_still_arriving() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let consumer = producer.consume();

	let mut live = producer.create_empty(group::Info { start: 0 }).unwrap();
	live.start_at(1).unwrap();
	live.write_frame(Frame::new(live.key_time(), &b"delta"[..])).unwrap();
	let _fetch = consumer.fetch_group(0, None);
	let fill = dynamic.requested_fill().await.unwrap().expect("a live track");
	let mut head = fill.accept(0, Info::timed()).unwrap().expect("a fresh group");
	head.write_frame(Frame::new(head.key_time(), &b"snapshot"[..])).unwrap();

	producer.drop_groups(0..1);
	head.write_frame(Frame::new(head.key_time(), &b"delta"[..])).unwrap();
	head.finish().unwrap();

	let mut group = consumer.peek_group(0).expect("the head still serves group 0");
	for payload in [&b"snapshot"[..], b"delta"] {
		assert_eq!(&group.read_frame().await.unwrap().unwrap().payload[..], payload);
	}
	assert!(matches!(group.read_frame().await, Ok(None)));
}

/// Cache policy and a cancel are deliberate holes, not cuts: an expired, evicted, or
/// cancelled group, and a reset carrying such a code, stay out of the readers' way.
#[test]
#[cfg(feature = "async")]
fn a_policy_abort_is_a_hole() {
	for err in [
		Error::Stream(StreamError::Old),
		Error::Stream(StreamError::Evicted),
		Error::Timeout,
		Error::Stream(StreamError::Cancel),
		Error::Stream(StreamError::Old),
		Error::Stream(StreamError::DeliveryTimeout),
		Error::Stream(StreamError::Cancel),
	] {
		let producer = track_producer("test", Info::timed());
		let mut subscriber = producer.subscribe(replay());
		let mut group = producer.create_empty(group::Info { start: 0 }).unwrap();
		group.write_frame(Frame::new(group.key_time(), &b"a"[..])).unwrap();
		group.handle().abort(err.clone()).unwrap();
		producer
			.create_empty(group::Info { start: 1 })
			.unwrap()
			.finish()
			.unwrap();
		assert_eq!(subscriber.assert_group().start, 1, "{err:?}");
	}
}

/// Lite-07 closes a FINed bounded subscription on told coverage while the track stays live.
#[test]
#[cfg(feature = "async")]
fn a_skip_forgotten_before_reporting_is_filled() {
	for expiry in [false, true] {
		let pool = cache::Pool::new(cache::Config::default().with_expiry(cache::DEFAULT_EXPIRY));
		let mut producer = track_producer_pooled("test", pool.clone());
		producer.received();
		let dynamic = producer.requests();
		producer.start_at(3).unwrap();
		producer.set_fed(Fed::none());
		write_group(&producer, 3);
		producer.drop_groups(0..1);
		// The pending run coalesces, but its two halves expire separately.
		producer.skip_groups(1..2);
		elapse(&producer, cache::DEFAULT_EXPIRY / 2);
		producer.skip_groups(2..3);
		let mut reader = producer.subscribe(patient().with_range(0..3));
		let waiter = kio::Waiter::noop();
		assert_eq!(reader.poll_drop(&waiter), Poll::Ready((0..1, Hole::Drop)));
		assert!(dynamic.poll_requested_fill(&waiter).is_pending());
		let missing = if expiry {
			elapse(&producer, cache::DEFAULT_EXPIRY);
			pool.sweep();
			assert_eq!(reader.poll_queued_drop(&waiter), Poll::Ready((2..3, Hole::Skip)));
			1..2
		} else {
			for key in (4..4 + 2 * MAX_FINAL_RUNS as u64).step_by(2) {
				producer.skip_groups(key..key + 1);
			}
			1..3
		};
		assert!(reader.poll_queued_drop(&waiter).is_pending());
		assert!(reader.poll_drop(&waiter).is_pending());
		assert!(!reader.told_covered(0));
		let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) else {
			panic!("the forgotten answer must be asked again, expiry={expiry}");
		};
		assert_eq!(fill.start().group..fill.end(), missing);
		fill.skip_groups(missing.clone());
		drop(fill);
		assert_eq!(reader.poll_drop(&waiter), Poll::Ready((missing, Hole::Skip)));
		assert!(reader.told_covered(0));
		assert!(reader.poll_drop(&waiter).is_pending());
		assert!(dynamic.poll_requested_fill(&waiter).is_pending());
	}
}

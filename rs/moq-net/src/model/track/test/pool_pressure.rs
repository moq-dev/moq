//! Groups evicted under a shared pool's debt, and who pays for them.

use super::*;

/// While the pool is over capacity, every append accrues debt and pays it by
/// evicting this track's own oldest groups, so the newest content survives.
#[test]
fn debt_evicts_oldest_group() {
	// Fits one 10k group; each additional group pushes the pool over budget.
	let (mut producer, pool) = pooled_producer(10_000);

	finished_group(&mut producer, 10_000); // seq 0
	finished_group(&mut producer, 10_000); // seq 1: over budget, debt starts accruing
	finished_group(&mut producer, 10_000); // seq 2: pays by evicting seq 0

	let consumer = producer.consume();
	assert!(consumer.peek_group(0).is_none(), "oldest group is evicted");
	assert!(consumer.peek_group(2).is_some(), "latest group survives");
	// Steady state carries the protected live edge plus the just-demoted group
	// (debt is charged before the demotion, so eviction lags one append).
	assert!(
		pool.used() <= 2 * (10_000 + cache::ENTRY_OVERHEAD),
		"usage hovers near capacity: {}",
		pool.used()
	);

	// A fresh subscriber skips the evicted groups entirely.
	let mut subscriber = producer.subscribe(replay());
	assert!(subscriber.assert_group().start > 0, "evicted group is not delivered");
}

/// A track with nothing stale in a shrink's first round still pays in a later one: the
/// stale groups another track evicted no longer hold the pool's mean access time down.
#[test]
fn a_shrink_retries_tracks_the_rising_mean_makes_stale() {
	let config = cache::Config::default()
		.with_capacity(u64::MAX / 2)
		.with_expiry(cache::DEFAULT_EXPIRY);
	let pool = cache::Pool::new(config);
	let broadcast = Arc::new(broadcast::Info {
		pool: pool.clone(),
		..Default::default()
	});
	let mut a = Producer::new(broadcast.clone(), "a", Info::timed());
	let mut b = Producer::new(broadcast, "b", Info::timed());
	for _ in 0..3 {
		finished_group(&mut b, 10_000);
	}
	pool.step(Duration::from_secs(1));
	for _ in 0..4 {
		finished_group(&mut a, 10_000);
	}
	finished_group(&mut b, 10_000);

	// Room for the two live edges alone: b's old groups go first, then a's.
	let group = 10_000 + cache::ENTRY_OVERHEAD;
	pool.resize(2 * group + cache::ENTRY_OVERHEAD);
	assert!(
		pool.used() <= 2 * group + 2 * cache::ENTRY_OVERHEAD,
		"the shrink evicted down to the live edges: {}",
		pool.used()
	);
}

/// A shrink below what idle tracks cache evicts their stalest groups at once, across
/// tracks and with no write behind it, keeping every live edge.
#[test]
fn a_shrink_evicts_idle_groups_without_a_write() {
	let config = cache::Config::default()
		.with_capacity(u64::MAX / 2)
		.with_expiry(cache::DEFAULT_EXPIRY);
	let pool = cache::Pool::new(config);
	let broadcast = Arc::new(broadcast::Info {
		pool: pool.clone(),
		..Default::default()
	});
	let mut a = Producer::new(broadcast.clone(), "a", Info::timed());
	let mut b = Producer::new(broadcast, "b", Info::timed());
	for _ in 0..8 {
		finished_group(&mut a, 10_000);
		finished_group(&mut b, 10_000);
	}
	let group = 10_000 + cache::ENTRY_OVERHEAD;
	assert!(pool.used() >= 16 * group, "everything cached: {}", pool.used());

	// Room for the two live edges and two more groups: neither track writes again.
	pool.resize(4 * group);
	assert!(
		pool.used() <= 4 * group + 2 * cache::ENTRY_OVERHEAD,
		"the shrink evicted down to the target: {}",
		pool.used()
	);
	for producer in [&a, &b] {
		let consumer = producer.consume();
		assert!(consumer.peek_group(7).is_some(), "the live edge survives");
		assert!(consumer.peek_group(0).is_none(), "the stalest group went first");
	}

	// A target below the live edges evicts everything else and keeps them.
	pool.resize(0);
	for producer in [&a, &b] {
		let consumer = producer.consume();
		assert!(consumer.peek_group(7).is_some(), "the live edge survives a zero target");
		assert!(
			(0..7).all(|key| consumer.peek_group(key).is_none()),
			"nothing else stays"
		);
	}
}

/// A shrink evicts the stalest groups first: one written since outlives them.
#[test]
fn a_shrink_evicts_the_stalest_groups_first() {
	let (mut producer, pool) = pooled_producer(u64::MAX / 2);
	finished_group(&mut producer, 10_000);
	finished_group(&mut producer, 10_000);
	pool.step(Duration::from_secs(1));
	finished_group(&mut producer, 10_000);
	finished_group(&mut producer, 10_000);

	// Room for the live edge and one more group: the stale two go, the fresh one stays.
	pool.resize(2 * (10_000 + cache::ENTRY_OVERHEAD) + cache::ENTRY_OVERHEAD);
	let consumer = producer.consume();
	assert!(consumer.peek_group(0).is_none(), "the stale group went");
	assert!(consumer.peek_group(1).is_none(), "the stale group went");
	assert!(consumer.peek_group(2).is_some(), "the group written since stays");
	assert!(consumer.peek_group(3).is_some(), "the live edge stays");
}

/// A shrink reaches stale groups queued behind more fresh ones than a write samples: a
/// replay fetching the oldest groups leaves them at the front of the eviction order.
#[test]
fn a_shrink_evicts_stale_groups_behind_fresh_ones() {
	let (mut producer, pool) = pooled_producer(u64::MAX / 2);
	let replayed = EVICT_SCAN as u64 + 2;
	for _ in 0..2 * replayed {
		finished_group(&mut producer, 10_000);
	}
	pool.step(Duration::from_secs(1));
	let consumer = producer.consume();
	for key in 0..replayed {
		consumer
			.fetch_group(key, None)
			.now_or_never()
			.expect("cached")
			.expect("fetched");
	}
	finished_group(&mut producer, 10_000);

	// Room for the live edge and the replayed groups: everything behind them goes.
	pool.resize((replayed + 1) * (10_000 + cache::ENTRY_OVERHEAD) + cache::ENTRY_OVERHEAD);
	for key in 0..replayed {
		assert!(consumer.peek_group(key).is_some(), "replayed group {key} stays");
	}
	for key in replayed..2 * replayed {
		assert!(consumer.peek_group(key).is_none(), "stale group {key} went");
	}
	assert!(consumer.peek_group(2 * replayed).is_some(), "the live edge stays");
}

/// A plain reader inflating a finished compressed track pays the debt its inflated copies
/// add, though no writer is left to: the pool returns to its capacity.
#[test]
#[cfg(feature = "async")]
fn inflating_settles_the_pool_debt() {
	let capacity = 1 << 20;
	let pool = cache::Pool::new(cache::Config::default().with_capacity(capacity));
	let broadcast = Arc::new(broadcast::Info {
		pool: pool.clone(),
		..Default::default()
	});
	let producer = Producer::new(broadcast, "test", Info::timed().with_compression(Compression::Deflate));
	let frame = bytes::Bytes::from(vec![0u8; 256 * 1024]);
	let groups = 16;
	for _ in 0..groups {
		let mut group = producer.append_next().unwrap();
		group.put(frame.clone());
		group.finish().unwrap();
	}
	assert!(pool.used() < capacity, "the slices fit: {}", pool.used());

	let consumer = producer.consume();
	for key in 0..groups {
		let Some(mut group) = consumer.peek_group(key) else {
			continue;
		};
		match group.read_frame().now_or_never().expect("cached") {
			Ok(Some(read)) => assert_eq!(read.payload.len(), frame.len()),
			Ok(None) => panic!("group {key} ended without its frame"),
			Err(err) => assert!(matches!(err, Error::Stream(StreamError::Evicted)), "group {key}: {err}"),
		}
	}
	// The live edge and the group being read stay, whatever the budget.
	let slack = 2 * (frame.len() as u64 + cache::ENTRY_OVERHEAD);
	assert!(
		pool.used() <= capacity + slack,
		"inflated copies left the pool over capacity: {}",
		pool.used()
	);
}

/// The latest group is never in the eviction order, so it survives any budget.
#[kio::test]
#[cfg(feature = "async")]
async fn latest_group_never_evicted() {
	// Far too small for even one group: the latest survives anyway.
	let (mut producer, pool) = pooled_producer(100);
	finished_group(&mut producer, 1000); // seq 0
	assert!(pool.used() > 100, "the latest may exceed the budget");

	// Later writes evict the demoted seq 0; each new latest is untouchable in turn.
	finished_group(&mut producer, 1000); // seq 1: demotes seq 0
	finished_group(&mut producer, 1000); // seq 2: pays by evicting seq 0

	let consumer = producer.consume();
	assert!(consumer.peek_group(0).is_none());
	let mut group = consumer.peek_group(2).expect("latest survives");
	assert_eq!(group.read_frame().await.unwrap().unwrap().payload.len(), 1000);
}

/// Many quiet tracks, each holding one finished group of one frame, hold no more than
/// their session's live-edge budget, however small the pool: the session pays with its
/// oldest live edges, and another session's are untouched.
#[test]
#[cfg(feature = "async")]
fn a_session_pays_for_its_live_edges() {
	const FRAME: usize = 10_000;
	const TRACKS: usize = 200;
	// Ten frames: a shed edge's bookkeeping is left out.
	const LIMIT: u64 = 10 * FRAME as u64 + 1024;
	let pool = cache::Pool::new(
		cache::Config::default()
			.with_capacity(1_000)
			.with_expiry(cache::DEFAULT_EXPIRY),
	);

	// Another session's quiet track, written first so it is the oldest edge in the pool.
	let other = session_broadcast(&pool, Some(LIMIT));
	let mut bystander = Producer::new(other.clone(), "bystander", Info::timed());
	finished_group(&mut bystander, FRAME);

	let flood = session_broadcast(&pool, Some(LIMIT));
	let mut tracks: Vec<_> = (0..TRACKS)
		.map(|i| Producer::new(flood.clone(), format!("t{i}"), Info::timed()))
		.collect();
	for track in &mut tracks {
		finished_group(track, FRAME);
		let held = flood.edges.used();
		assert!(held <= LIMIT, "the session's live edges hold {held}");
	}
	assert!(
		pool.used() <= 2 * LIMIT + 2 * FRAME as u64 + 2 * (TRACKS as u64 + 1) * cache::ENTRY_OVERHEAD,
		"the pool holds every quiet edge: {}",
		pool.used()
	);

	// The newest edges survive, the oldest went, and nobody else paid.
	let newest = tracks.last().unwrap().consume();
	let read = |consumer: Consumer| {
		let mut group = consumer.peek_group(0).expect("the edge stays cached");
		group.read_frame().now_or_never().expect("cached")
	};
	assert!(matches!(read(newest), Ok(Some(_))), "the newest edge was shed");
	assert!(
		matches!(read(tracks[0].consume()), Err(Error::Stream(StreamError::Evicted))),
		"the oldest edge kept its frame"
	);
	assert!(matches!(read(bystander.consume()), Ok(Some(_))), "another session paid");
	assert!(other.edges.used() > 0);

	// A track whose edge went carries on: its next group is the new edge.
	finished_group(&mut tracks[0], FRAME);
	let mut subscriber = tracks[0].subscribe(live_join());
	assert_eq!(subscriber.assert_group().start, 1);

	// Every edge's bill leaves with its track.
	drop((subscriber, tracks, bystander));
	assert_eq!(flood.edges.used(), 0);
	assert_eq!(other.edges.used(), 0);
}

/// A live join on a copy whose live edge its session shed is placed as before: the shed
/// group still marks where the edge is, so the history below it never reads as newest.
#[test]
#[cfg(feature = "async")]
fn a_shed_live_edge_never_rewinds_a_live_join() {
	let pool = cache::Pool::unbounded();
	let broadcast = session_broadcast(&pool, Some(1 << 20));
	let producer = Producer::new(broadcast, "test", Info::timed());
	producer.received();
	for key in [18_000, 19_000, 20_000] {
		write_group(&producer, key);
	}
	let placed = |subscriber: &mut Subscriber| subscriber.resolved_range(0).map(|resolved| resolved.start);
	assert_eq!(placed(&mut producer.subscribe(live_join())), Some(20_000));

	let moves = producer.state.read().cache.moves();
	producer.state.write().ok().expect("open").shed_edge_all(moves);
	assert_eq!(
		placed(&mut producer.subscribe(live_join())),
		Some(20_000),
		"the join moved once the edge's frames went"
	);
}

/// An edge the session shed that receives more frames is offered again: a later write
/// past the budget sheds it a second time, rather than leaving it to grow unchecked.
#[test]
#[cfg(feature = "async")]
fn a_shed_live_edge_that_grows_is_shed_again() {
	const FRAME: usize = 10_000;
	let pool = cache::Pool::unbounded();
	let broadcast = session_broadcast(&pool, Some(25_000));
	let a = Producer::new(broadcast.clone(), "a", Info::timed());
	let mut b = Producer::new(broadcast.clone(), "b", Info::timed());
	let mut c = Producer::new(broadcast.clone(), "c", Info::timed());
	let frame = || bytes::Bytes::from(vec![0u8; FRAME]);

	let mut open = a.append_next().unwrap();
	open.put(frame());
	// Past the budget: a's edge moved longest ago, so it is shed.
	finished_group(&mut b, 2 * FRAME);
	assert!(broadcast.edges.used() <= 25_000);
	// a's edge grows; b's is now the oldest queued, and goes.
	open.put(frame());
	assert!(broadcast.edges.used() <= 25_000);
	// A third track's write finds a's edge queued again, and sheds it.
	finished_group(&mut c, 2 * FRAME);
	assert!(broadcast.edges.used() <= 25_000, "{:?}", broadcast.edges);
	let mut group = a.consume().peek_group(0).expect("the edge stays cached");
	assert!(matches!(
		group.read_frame().now_or_never(),
		Some(Err(Error::Stream(StreamError::Evicted)))
	));
	drop(open);
}

/// A session past its live-edge budget sheds in delivery's order: the lowest-priority
/// edge first even when it is newer, a subscriber's priority over the publisher's, and
/// the older of two equal edges.
#[test]
#[cfg(feature = "async")]
fn a_session_sheds_its_lowest_priority_edge_first() {
	const FRAME: usize = 10_000;
	let pool = cache::Pool::unbounded();
	let broadcast = session_broadcast(&pool, Some(25_000));
	let track = |name: &str, priority| Producer::new(broadcast.clone(), name, Info::timed().with_priority(priority));
	let (mut old, mut low, mut mid, mut new) = (track("old", 0), track("low", -5), track("mid", 0), track("new", 0));
	let kept = |producer: &Producer| {
		let mut group = producer.consume().peek_group(0).expect("the edge stays cached");
		matches!(group.read_frame().now_or_never(), Some(Ok(Some(_))))
	};

	finished_group(&mut old, FRAME);
	finished_group(&mut low, FRAME);
	// Past the budget: `low` moved after `old`, but the publisher ranks it lower.
	finished_group(&mut mid, FRAME);
	assert!(broadcast.edges.used() <= 25_000, "{:?}", broadcast.edges);
	assert!(!kept(&low), "the lowest-priority edge kept its frame");
	assert!(kept(&old), "the older equal edge paid");
	assert!(kept(&mid), "the writer paid");

	// A subscriber's priority outranks any publisher's: `old` now pays after `mid`, the
	// older of the two equals left.
	let _urgent = old.subscribe(Subscription::default().prioritized(1));
	finished_group(&mut new, FRAME);
	assert!(broadcast.edges.used() <= 25_000, "{:?}", broadcast.edges);
	assert!(!kept(&mid), "the older of two equal edges kept its frame");
	assert!(kept(&old) && kept(&new), "a subscribed or newer edge paid");
}

/// Edges that move while a reclaim runs wait for the next one: a publisher opening empty
/// groups on its lowest-ranked tracks mid-pass never uses up the pass before it reaches
/// a lower-ranked edge than the writer's that covers the excess.
#[test]
#[cfg(feature = "async")]
fn edges_moved_during_a_reclaim_wait_for_the_next() {
	const FRAME: usize = 8_000;
	let pool = cache::Pool::unbounded();
	let broadcast = session_broadcast(&pool, Some(25_000));
	let track = |name: &str, priority| Producer::new(broadcast.clone(), name, Info::timed().with_priority(priority));
	let (mut low, mut mid, writer) = (track("low", -10), track("mid", -5), track("writer", 0));
	let empty = [track("e1", -10), track("e2", -10)];
	let opened = Arc::new(std::sync::Mutex::new(Vec::new()));

	// The lowest edge frees too little to cover the excess.
	finished_group(&mut low, 1_000);
	finished_group(&mut mid, 2 * FRAME);
	// Once the pass starts, empty edges open at the lowest rank, after `low`'s.
	broadcast.edges.on_pass({
		let opened = opened.clone();
		let empty = empty.clone();
		move || {
			let groups = empty.iter().map(|track| track.append_next().unwrap());
			opened.lock().unwrap().extend(groups);
		}
	});
	// The writer's two frames pass the budget.
	let mut open = writer.append_next().unwrap();
	for _ in 0..2 {
		open.put(bytes::Bytes::from(vec![0u8; FRAME]));
	}
	assert_eq!(opened.lock().unwrap().len(), 2, "no pass started");
	assert!(broadcast.edges.used() <= 25_000, "{:?}", broadcast.edges);
	let mut first = writer.consume().peek_group(0).expect("the edge stays cached");
	assert!(
		matches!(first.read_frame().now_or_never(), Some(Ok(Some(_)))),
		"the writer paid while a lower edge still held its frame"
	);
	let mut shed = mid.consume().peek_group(0).expect("the edge stays cached");
	assert!(matches!(
		shed.read_frame().now_or_never(),
		Some(Err(Error::Stream(StreamError::Evicted)))
	));
	drop(open);
}

/// Frames a reader took pay before any frame a reader is owed, whatever their priority:
/// a higher-priority edge whose reader caught up sheds what it read, and a lower one
/// whose reader lags keeps its frame.
#[test]
#[cfg(feature = "async")]
fn taken_frames_pay_before_owed_ones() {
	const FRAME: usize = 10_000;
	let pool = cache::Pool::unbounded();
	let broadcast = session_broadcast(&pool, Some(25_000));
	let track = |name: &str, priority| Producer::new(broadcast.clone(), name, Info::timed().with_priority(priority));
	let (mut low, mut high, mut new) = (track("low", -5), track("high", 5), track("new", 0));
	let write = |producer: &mut Producer| {
		let mut group = producer.append_next().unwrap();
		let reader = producer.consume().peek_group(group.start).expect("cached");
		group.put(bytes::Bytes::from(vec![0u8; FRAME]));
		(group, reader)
	};

	let (_low_group, mut lagging) = write(&mut low);
	let (_high_group, mut caught_up) = write(&mut high);
	assert!(matches!(caught_up.read_frame().now_or_never(), Some(Ok(Some(_)))));
	let _new = write(&mut new);
	assert!(broadcast.edges.used() <= 25_000, "{:?}", broadcast.edges);
	assert!(
		matches!(lagging.read_frame().now_or_never(), Some(Ok(Some(_)))),
		"an owed frame paid while a taken one was left"
	);
	let mut late = high.consume().peek_group(0).expect("the edge stays cached");
	assert!(
		matches!(
			late.read_frame().now_or_never(),
			Some(Err(Error::Stream(StreamError::Evicted)))
		),
		"the taken frame was kept"
	);
}

/// A high-priority catalog a viewer read, then more unread media than a 25 kB session holds,
/// returning whether a late viewer still reads the catalog and how many media frames are left.
/// `refill` serves every track's fills, and `stays` keeps the first viewer subscribed.
#[cfg(feature = "async")]
fn catalog_then_media(refill: bool, stays: bool) -> (bool, usize) {
	const FRAME: usize = 10_000;
	let pool = cache::Pool::unbounded();
	let broadcast = session_broadcast(&pool, Some(25_000));
	let track = |name: &str, priority| {
		let producer = Producer::new(broadcast.clone(), name, Info::timed().with_priority(priority));
		let requests = refill.then(|| producer.requests());
		(producer, requests)
	};
	let kept = |producer: &Producer| {
		let mut group = producer.consume().peek_group(0).expect("the edge stays cached");
		match group.read_frame().now_or_never() {
			Some(Ok(Some(_))) => true,
			Some(Err(Error::Stream(StreamError::Evicted))) => false,
			// Shed too: the read waits on a handler to bring the frame back.
			None if refill => false,
			read => panic!("{read:?}"),
		}
	};

	let (mut catalog, _requests) = track("catalog", 100);
	finished_group(&mut catalog, FRAME);
	let mut viewer = catalog.subscribe(live_join());
	let mut group = viewer.assert_group();
	assert!(matches!(group.read_frame().now_or_never(), Some(Ok(Some(_)))));
	drop(group);
	let _viewer = stays.then_some(viewer);

	let mut media = [track("a", 0), track("b", 0), track("c", 0), track("d", 0)];
	// Two media frames past the catalog's exceed the budget once, before any late reader.
	for (producer, _) in &mut media[..2] {
		finished_group(producer, FRAME);
	}
	assert!(broadcast.edges.used() <= 25_000, "{:?}", broadcast.edges);
	if !refill {
		// Every further track pays with the oldest unread one, never the catalog.
		for (producer, _) in &mut media[2..] {
			finished_group(producer, FRAME);
			assert!(broadcast.edges.used() <= 25_000, "{:?}", broadcast.edges);
		}
	}
	let left = media
		.iter()
		.filter(|(producer, _)| producer.consume().peek_group(0).is_some() && kept(producer))
		.count();
	(kept(&catalog), left)
}

/// A local publisher past its live-edge budget gives up media nobody reads before the catalog
/// its viewer took, which nothing upstream could bring back for a later viewer, whether or not
/// that viewer is still there.
#[test]
#[cfg(feature = "async")]
fn a_local_publisher_keeps_its_catalog_last() {
	for stays in [true, false] {
		assert_eq!(catalog_then_media(false, stays), (true, 1), "stays: {stays}");
	}
}

/// A copy a handler refills, as a relay's of its client's track is, keeps shedding what its
/// readers took first: a late viewer has the catalog fetched again.
#[test]
#[cfg(feature = "async")]
fn a_refilled_copy_sheds_its_taken_catalog_first() {
	assert_eq!(catalog_then_media(true, true), (false, 2));
}

/// Shedding a received compressed edge leaves only its fixed bookkeeping billed to the session,
/// and inflates nothing just to drop it. A plain copy lagging the slices goes with them, decoder
/// included, so a plain read of them is evicted; one that had caught up keeps its decoder, whose
/// fixed cost never bills the session, for the frames still to come.
#[test]
#[cfg(feature = "async")]
fn a_shed_compressed_edge_inflates_nothing() {
	for caught_up in [false, true] {
		let info = Info::timed().with_compression(Compression::Deflate);
		let stored = stored_slices(&info);
		let broadcast = session_broadcast(&cache::Pool::unbounded(), Some(1 << 30));
		let producer = Producer::new(broadcast.clone(), "test", info);
		let mut group = producer.create_empty(group::Info { start: 0 }).unwrap();
		// The plain copy reads what is there on its first read.
		for object in &stored[..if caught_up { 3 } else { 2 }] {
			group = ingest_slice(group, object);
		}
		let mut reader = producer.consume().peek_group(0).expect("cached");
		for _ in 0..if caught_up { 3 } else { 1 } {
			assert!(reader.read_frame().now_or_never().unwrap().unwrap().is_some());
		}
		if !caught_up {
			for object in &stored[2..] {
				group = ingest_slice(group, object);
			}
		}
		assert!(broadcast.edges.used() > 0);

		let moves = producer.state.read().cache.moves();
		producer.state.write().ok().expect("open").shed_edge_all(moves);
		// Only fixed bookkeeping is left: no slice, inflated frame, or billed decoder.
		assert!(broadcast.edges.used() < 1024, "{:?}", broadcast.edges);
		if caught_up {
			group = ingest_slice(group, &stored[3]);
			let frame = reader.read_frame().now_or_never().unwrap().unwrap().expect("a frame");
			assert_eq!(frame.payload, "frame 3; ".repeat(1000).as_bytes());
			group.finish().unwrap();
			continue;
		}
		// What a reader already took it keeps; a plain read of what was shed is evicted.
		drop(reader);
		let mut late = producer.consume().peek_group(0).expect("the edge stays cached");
		let read = late.read_frame().now_or_never();
		assert!(
			matches!(read, Some(Err(Error::Stream(StreamError::Evicted)))),
			"{read:?}"
		);
	}
}

/// Only reads of the live edge list its track for a reclaim, and the listing goes when the
/// edge moves: a reclaim never visits a track for frames taken from an older group.
#[test]
#[cfg(feature = "async")]
fn only_live_edge_reads_list_a_track() {
	let pool = cache::Pool::unbounded();
	let broadcast = session_broadcast(&pool, Some(1 << 30));
	let producer = Producer::new(broadcast, "test", Info::timed());
	let listed = || producer.state.read().cache.listed();
	let mut group = producer.append_next().unwrap();
	let mut reader = producer.consume().peek_group(group.start).expect("cached");
	let frame = || bytes::Bytes::from(vec![0u8; 100]);
	group.put(frame());
	assert!(!listed(), "listed before any read");
	assert!(matches!(reader.read_frame().now_or_never(), Some(Ok(Some(_)))));
	assert!(listed(), "a live-edge read went unreported");

	// Written after the first read, so the read after the move takes it from the group,
	// moving the reader's progress past a group that is no longer the edge.
	group.put(frame());
	let next = producer.append_next().unwrap();
	assert!(!listed(), "the listing outlived the edge");
	assert!(matches!(reader.read_frame().now_or_never(), Some(Ok(Some(_)))));
	assert!(!listed(), "a read behind the edge listed the track");
	drop((group, next));
}

/// A fetched copy of the live edge that another copy displaced from its slot lists nothing
/// when read: a reclaim visits only the slot's copies, so it would find nothing to shed.
#[test]
#[cfg(feature = "async")]
fn a_displaced_copys_reads_list_nothing() {
	let pool = cache::Pool::unbounded();
	let broadcast = session_broadcast(&pool, Some(1 << 30));
	let producer = Producer::new(broadcast, "test", Info::timed());
	producer.received();
	elapse(&producer, Duration::ZERO);
	let listed = || producer.state.read().cache.listed();
	let at = |millis| Timestamp::from_millis(millis).unwrap();
	let payload = || bytes::Bytes::from(vec![0u8; 100]);
	let fetched = |end| {
		producer
			.state
			.write()
			.ok()
			.unwrap()
			.insert_group_request(3, group::Bounds { start: 0, end }, None)
			.unwrap()
			.expect("a fresh group")
	};

	// The live copy, received from frame 1, beside a fetch of the head cut short at frame 1.
	let Ok(Received::Group(mut live)) = producer.create_group_at(group::Info { start: 3 }, 1, 0..0) else {
		panic!("the live copy opens");
	};
	live.write_frame(Frame::new(at(301), payload())).unwrap();
	let mut cut = fetched(Some(1));
	let mut reader = cut.consume();
	// A whole fetch of the group displaces the cut one from the slot.
	let whole = fetched(None);
	cut.write_frame(Frame::new(at(300), payload())).unwrap();
	assert!(matches!(reader.read_frame().now_or_never(), Some(Ok(Some(_)))));
	assert!(!listed(), "a displaced copy's read listed the track");
	drop((live, whole));
}

/// A reclaim wakes nothing while it holds its session's reclaim lock: a waker may poll its
/// task inline, and a task that settles a write on the same session would reclaim again
/// and wait on that lock forever. Here a reclaim's taken-frame shed wakes a parked writer.
#[test]
#[cfg(feature = "async")]
fn a_reclaim_wakes_nothing_under_its_lock() {
	struct Probe {
		edges: cache::Edges,
		woken: AtomicBool,
		locked: AtomicBool,
	}
	impl std::task::Wake for Probe {
		fn wake(self: Arc<Self>) {
			self.locked.fetch_or(self.edges.reclaiming(), Ordering::SeqCst);
			self.woken.store(true, Ordering::SeqCst);
		}
	}
	const FRAME: usize = 10_000;
	let pool = cache::Pool::unbounded();
	let broadcast = session_broadcast(&pool, Some(25_000));
	let a = Producer::new(broadcast.clone(), "a", Info::timed());
	let mut b = Producer::new(broadcast.clone(), "b", Info::timed());
	let frame = || bytes::Bytes::from(vec![0u8; FRAME]);

	// a's reader takes its first frame, and its writer parks a frame ahead of that reader.
	let mut group = a.append_next().unwrap();
	let mut reader = a.consume().peek_group(group.start).expect("cached");
	group.put(frame());
	assert!(matches!(reader.read_frame().now_or_never(), Some(Ok(Some(_)))));
	group.put(frame());
	let probe = Arc::new(Probe {
		edges: broadcast.edges.clone(),
		woken: AtomicBool::new(false),
		locked: AtomicBool::new(false),
	});
	let waiter = kio::Waiter::new(std::task::Waker::from(probe.clone()));
	assert!(group.poll_paced(&waiter, 0, 1).is_pending());

	// b's write passes the budget, and the reclaim sheds a's taken frame.
	finished_group(&mut b, FRAME);
	assert!(probe.woken.load(Ordering::SeqCst), "the shed left the writer parked");
	assert!(
		!probe.locked.load(Ordering::SeqCst),
		"a waker ran under the reclaim lock"
	);
	drop(group);
}

/// The stored slices a publisher of a compressed group would send.
#[cfg(feature = "async")]
fn stored_slices(info: &Info) -> arrayvec::ArrayVec<frame::Object, 4> {
	let source = track_producer("source", info.clone());
	let mut written = source.create_empty(group::Info { start: 0 }).unwrap();
	for index in 0..4 {
		let payload = bytes::Bytes::from(format!("frame {index}; ").repeat(1000));
		written.put(payload);
	}
	let written = written.finish().unwrap();
	let mut stored = arrayvec::ArrayVec::<frame::Object, 4>::new();
	assert!(matches!(
		written
			.consume()
			.compressed()
			.poll_read_objects(&kio::Waiter::noop(), &mut stored),
		Poll::Ready(Ok(4))
	));
	stored
}

/// Receive one stored slice into `group`, as a subscriber does.
#[cfg(feature = "async")]
fn ingest_slice(group: group::Producer, object: &frame::Object) -> group::Producer {
	let mut frame = group
		.create_object(frame::Header {
			info: frame::Info {
				size: object.payload.len() as u64,
				timestamp: object.timestamp,
			},
			fields: object.fields.clone(),
			inflated: object.inflated,
		})
		.unwrap();
	frame.write(object.payload.contiguous(0)).unwrap();
	frame.finish().unwrap()
}

/// A frame still arriving on a shed edge cannot be shed, so its copy is aborted: a
/// publisher leaving frames unfinished cannot hold their bytes past the budget.
#[test]
#[cfg(feature = "async")]
fn a_shed_live_edge_still_receiving_a_frame_is_aborted() {
	let pool = cache::Pool::unbounded();
	let broadcast = session_broadcast(&pool, Some(15_000));
	let a = Producer::new(broadcast.clone(), "a", Info::timed());
	let b = Producer::new(broadcast.clone(), "b", Info::timed());

	let group = a.append_next().unwrap();
	let mut partial = group
		.create_frame(frame::Info {
			size: 20_000,
			timestamp: Timestamp::ZERO,
		})
		.unwrap();
	partial.write(bytes::Bytes::from(vec![0u8; 10_000])).unwrap();
	// b's reader is owed its frame, so no frame a reader took can pay instead.
	let mut written = b.append_next().unwrap();
	let _reader = b.consume().peek_group(written.start).expect("cached");
	written.put(bytes::Bytes::from(vec![0u8; 10_000]));
	assert!(broadcast.edges.used() <= 15_000, "{:?}", broadcast.edges);
	// The rest of the frame lands in an aborted copy, which finishing reports.
	let _ = partial.write(bytes::Bytes::from(vec![0u8; 10_000]));
	assert!(partial.finish().is_err(), "the copy holding the frame survived");
	assert!(broadcast.edges.used() <= 15_000, "{:?}", broadcast.edges);
}

/// A live edge leaving the cache stops billing its session, though a writer still holds it.
#[test]
#[cfg(feature = "async")]
fn an_uncached_live_edge_stops_billing_the_session() {
	let pool = cache::Pool::unbounded();
	let broadcast = session_broadcast(&pool, Some(1 << 30));
	let producer = Producer::new(broadcast.clone(), "test", Info::timed());
	let mut group = producer.append_next().unwrap();
	group.put(bytes::Bytes::from(vec![0u8; 10_000]));
	assert!(broadcast.edges.used() >= 10_000);

	let key = 0;
	producer.state.write().ok().expect("open").uncache(key).expect("cached");
	assert_eq!(broadcast.edges.used(), 0, "{:?}", broadcast.edges);
	drop(group);
}

/// Two copies of a live edge's group sharing frame 1, the one received from frame 1
/// having written it first, with frames of `frame` bytes.
#[cfg(feature = "async")]
fn shared_live_edge(frame: usize) -> (Arc<broadcast::Info>, Producer, group::Producer, group::Producer) {
	let pool = cache::Pool::unbounded();
	let broadcast = session_broadcast(&pool, Some(1 << 30));
	let producer = Producer::new(broadcast.clone(), "test", Info::timed());
	producer.received();
	elapse(&producer, Duration::ZERO);
	let at = |millis| Timestamp::from_millis(millis).unwrap();
	let payload = |byte: u8| bytes::Bytes::from(vec![byte; frame]);

	// Received from frame 1, so a fetch of the group's head can sit beside it.
	let Ok(Received::Group(mut first)) = producer.create_group_at(group::Info { start: 3 }, 1, 0..0) else {
		panic!("the first copy opens");
	};
	first.write_frame(Frame::new(at(301), payload(b'b'))).unwrap();
	let mut head = producer
		.state
		.write()
		.ok()
		.unwrap()
		.insert_group_request(3, group::Bounds::default(), None)
		.unwrap()
		.expect("a fresh group");
	for (millis, byte) in [(300, b'a'), (301, b'b'), (302, b'c')] {
		head.write_frame(Frame::new(at(millis), payload(byte))).unwrap();
	}
	(broadcast, producer, first, head)
}

/// Copies of one group share its frames, each billed to whichever copy wrote it first:
/// that copy aborting leaves the frames billed while the live edge still holds them, even
/// frames smaller than the fixed overhead the aborted copy releases.
#[kio::test]
#[cfg(feature = "async")]
async fn a_live_edge_keeps_billing_frames_an_aborted_sibling_wrote() {
	const FRAME: usize = 100;
	let (broadcast, _producer, first, head) = shared_live_edge(FRAME);
	let before = broadcast.edges.used();
	assert!(
		before >= 3 * FRAME as u64,
		"the live edge holds 3 frames, billing {before}"
	);
	// Everything the aborted copy held, the live edge holds too.
	first.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
	assert_eq!(broadcast.edges.used(), before);
	head.finish().unwrap();
}

/// A live edge's sibling copies leaving the cache together stop billing the session,
/// though writers still hold both.
#[kio::test]
#[cfg(feature = "async")]
async fn uncached_sibling_live_edges_stop_billing_the_session() {
	let (broadcast, producer, first, head) = shared_live_edge(10_000);
	assert!(broadcast.edges.used() >= 30_000);
	producer.state.write().ok().expect("open").uncache(3).expect("cached");
	assert_eq!(broadcast.edges.used(), 0, "{:?}", broadcast.edges);
	drop((first, head));
}

/// A session with one live edge past its budget sheds that edge's older frames, keeping
/// the newest of the open group being written.
#[kio::test]
#[cfg(feature = "async")]
async fn a_lone_live_edge_sheds_down_to_its_newest_frame() {
	let pool = cache::Pool::unbounded();
	let broadcast = session_broadcast(&pool, Some(25_000));
	let producer = Producer::new(broadcast.clone(), "test", Info::timed());
	let mut group = producer.append_next().unwrap();
	// No reader holds the group yet, so none took a frame: each shed still keeps the newest.
	for _ in 0..5 {
		group.put(bytes::Bytes::from(vec![0u8; 10_000]));
		let held = broadcast.edges.used();
		assert!(held <= 25_000, "the open edge holds {held}");
		assert!(held >= 10_000, "the newest frame went too: {held}");
	}

	// Demoting the edge stops billing the session.
	let mut next = producer.append_next().unwrap();
	assert!(broadcast.edges.used() < 10_000);
	next.put(bytes::Bytes::from(vec![0u8; 100]));
	drop((group, next, producer));
}

#[cfg(feature = "async")]
const FETCH_REFRESH_PAYLOAD: usize = 3_000;
// Hold three complete groups so pressure starts on the append after the fetch.
#[cfg(feature = "async")]
const FETCH_REFRESH_CAPACITY: u64 = 3 * (cache::ENTRY_OVERHEAD + FETCH_REFRESH_PAYLOAD as u64);

/// A FETCH cache hit refreshes the group's access time: anything accessed more
/// recently than the pool-wide average is protected, so the eviction walk skips
/// it and evicts a never-read group instead, even one that arrived later.
#[kio::test]
#[cfg(feature = "async")]
async fn fetch_refresh_survives_eviction() {
	let (mut producer, _pool) = pooled_producer(FETCH_REFRESH_CAPACITY);
	let consumer = producer.consume();

	finished_group(&mut producer, FETCH_REFRESH_PAYLOAD); // seq 0
	elapse(&producer, Duration::from_secs(1));
	finished_group(&mut producer, FETCH_REFRESH_PAYLOAD); // seq 1
	elapse(&producer, Duration::from_secs(1));
	finished_group(&mut producer, FETCH_REFRESH_PAYLOAD); // seq 2
	elapse(&producer, Duration::from_millis(500));

	// FETCH seq 0: the cache hit lifts its access time above the average.
	let mut fetched = consumer.fetch_group(0, None).await.unwrap();
	elapse(&producer, Duration::from_millis(500));

	// Pressure: seq 0 is first in eviction order but freshly accessed, so it
	// rotates to the back and the never-read seq 1 dies instead.
	finished_group(&mut producer, FETCH_REFRESH_PAYLOAD); // seq 3
	elapse(&producer, Duration::from_secs(1));
	finished_group(&mut producer, FETCH_REFRESH_PAYLOAD); // seq 4

	assert!(consumer.peek_group(0).is_some(), "refreshed group survives");
	assert!(consumer.peek_group(1).is_none(), "unread group is evicted instead");
	assert_eq!(
		fetched.read_frame().await.unwrap().unwrap().payload.len(),
		FETCH_REFRESH_PAYLOAD
	);
}

/// A consumer holding an evicted group surfaces the eviction, not a hang or a
/// truncated clean end.
#[kio::test]
#[cfg(feature = "async")]
async fn eviction_aborts_readers() {
	let (mut producer, _pool) = pooled_producer(10_000);
	let mut subscriber = producer.subscribe(None);

	finished_group(&mut producer, 10_000); // seq 0
	let mut group0 = subscriber.assert_group();

	finished_group(&mut producer, 10_000); // seq 1: demotes seq 0
	finished_group(&mut producer, 10_000); // seq 2: pays by evicting seq 0

	let read = group0.read_frame().await;
	assert!(
		matches!(read, Err(Error::Stream(StreamError::Evicted))),
		"expected Evicted, got {read:?}"
	);
}

/// Waiting for enough debt to evict an old group must not shed the live group's
/// frames instead: its reader has not had a chance to take them yet.
#[kio::test]
#[cfg(feature = "async")]
async fn carried_debt_keeps_the_live_group() {
	let unit = 100 * cache::ENTRY_OVERHEAD;
	let (mut producer, _) = pooled_producer(22 * unit);
	finished_group(&mut producer, 20 * unit as usize);

	let mut group = producer.append_next().unwrap();
	let mut reader = group.consume();
	for _ in 0..3 {
		group.put(vec![0u8; unit as usize]);
	}
	group.finish().unwrap();
	for _ in 0..3 {
		assert_eq!(reader.read_frame().await.unwrap().unwrap().payload.len(), unit as usize);
	}
	assert!(reader.read_frame().await.unwrap().is_none());
}

/// A write smaller than the next victim carries debt instead of evicting: a
/// large group dies only once enough debt accumulates, never to pay off a
/// far smaller write.
#[test]
fn small_writes_carry_debt() {
	// Payloads dwarf the fixed per-group charge, so the budget arithmetic below is
	// about bytes written rather than bookkeeping.
	let unit = 100 * cache::ENTRY_OVERHEAD;
	let (mut producer, pool) = pooled_producer(22 * unit);
	let consumer = producer.consume();

	finished_group(&mut producer, 20 * unit as usize); // seq 0, the large victim-to-be

	// The first few small writes owe far less than seq 0's size: the debt
	// carries over instead of evicting it.
	for _ in 0..3 {
		finished_group(&mut producer, unit as usize);
	}
	assert!(consumer.peek_group(0).is_some(), "debt smaller than the victim carries");

	// Enough small writes accumulate the debt to finally evict it.
	for _ in 0..20 {
		finished_group(&mut producer, unit as usize);
	}
	assert!(
		consumer.peek_group(0).is_none(),
		"accumulated debt evicts the large group"
	);
	// Steady state hovers within about one group of capacity: a victim smaller
	// than the outstanding debt is never evicted, so the excess stays bounded.
	assert!(pool.used() <= 24 * unit, "usage hovers near capacity: {}", pool.used());
}

/// A `lite-07` publisher flooding disjoint `SUBSCRIBE_DROP` runs pays for the records they
/// leave out of its own track's arrivals and lost groups: the pool holds its capacity at
/// once, with or without an expiry sweep, and no other broadcast loses a cached group or a
/// failed copy's held head to it.
#[test]
fn a_flood_of_drops_pays_its_own_debt() {
	for expiry in [Some(cache::DEFAULT_EXPIRY), None] {
		let capacity = 64 * 1024;
		let mut config = cache::Config::default().with_capacity(capacity);
		if let Some(expiry) = expiry {
			config = config.with_expiry(expiry);
		}
		let pool = cache::Pool::new(config);
		let broadcast = Arc::new(broadcast::Info {
			pool: pool.clone(),
			..Default::default()
		});

		// Another broadcast's cached group and a failed copy's held head, both under capacity.
		let mut other = Producer::new(broadcast.clone(), "other", Info::timed());
		// Two groups, so the first is an evictable one and not the live edge.
		finished_group(&mut other, 1_000);
		finished_group(&mut other, 1_000);
		let failed = Producer::new(broadcast.clone(), "failed", Info::timed());
		let mut group = failed.append_next().unwrap();
		group.put(bytes::Bytes::from(vec![0u8; 1_000]));
		let handoff = group.consume().handoff();
		group
			.handle()
			.abort(crate::Error::Stream(crate::StreamError::Cancel))
			.unwrap();
		drop(failed);
		assert!(handoff.head().is_some());
		assert!(pool.used() < capacity);

		let victim = Producer::new(broadcast, "victim", Info::timed());
		for key in 0..20_000u64 {
			victim.drop_received(2 * key..2 * key + 1, Vec::new());
			assert!(
				pool.used() <= capacity,
				"{expiry:?}: drop {key} left the pool at {} of {capacity}",
				pool.used()
			);
		}

		assert!(
			other.consume().peek_group(0).is_some(),
			"{expiry:?}: a cached group went"
		);
		assert!(handoff.head().is_some(), "{expiry:?}: a held head went");
	}
}

/// A capacity shrink reclaims a failed group's held head before any cached group, even
/// in a pool with no idle window and once the failed copy's track is gone.
#[test]
fn a_shrink_reclaims_held_heads_first() {
	let pool = cache::Pool::new(cache::Config::default().with_capacity(1 << 40));
	let broadcast = Arc::new(broadcast::Info {
		pool: pool.clone(),
		..Default::default()
	});
	let failed = Producer::new(broadcast.clone(), "failed", Info::timed());
	let mut group = failed.append_next().unwrap();
	group.put(bytes::Bytes::from(vec![0u8; 1_000]));
	let handoff = group.consume().handoff();
	group
		.handle()
		.abort(crate::Error::Stream(crate::StreamError::Cancel))
		.unwrap();
	drop(failed);
	assert!(handoff.head().is_some(), "held for a successor route");

	let mut producer = Producer::new(broadcast, "live", Info::timed());
	finished_group(&mut producer, 1_000);
	// Room for the cached group, not the held head beside it.
	pool.resize(pool.used() - 1);
	finished_group(&mut producer, 1_000);

	assert!(
		handoff.head().is_none(),
		"the shrink left a stalled resumer's head held"
	);
	assert!(producer.consume().peek_group(0).is_some(), "a cached group went first");
}

/// One write pays at most twice what it produced, so a capacity shrink (or one
/// track's burst) drains gradually instead of one writer dumping its whole
/// backlog in a single call.
#[test]
fn payment_capped_per_write() {
	// Opened in an inert pool, so no shrink reaches the track: only its writes pay.
	let pool = cache::Pool::unbounded();
	let mut producer = track_producer_pooled("test", pool.clone());
	pool.resize(1 << 40);
	for _ in 0..10 {
		finished_group(&mut producer, 1_000);
	}

	pool.resize(100);
	let before = pool.used();

	// One 1k write may evict at most ~2k of backlog, not all ten groups.
	finished_group(&mut producer, 1_000);

	let consumer = producer.consume();
	assert!(consumer.peek_group(0).is_none(), "the oldest groups are evicted");
	assert!(consumer.peek_group(1).is_none());
	assert!(consumer.peek_group(2).is_some(), "the backlog drains gradually");
	assert!(pool.used() > before - 4_000, "one write must not dump the backlog");
}

/// A pool whose target sits below what its live edges hold still serves every live edge: a
/// new reader of a sparse-key track, a catalog's, receives its latest group whole.
#[test]
#[cfg(feature = "async")]
fn a_pool_below_its_live_edges_still_serves_them() {
	let pool = cache::Pool::new(cache::Config::default().with_capacity(1 << 40));
	let catalog = track_producer_pooled("catalog.json", pool.clone());
	for start in [0, 1_000, 2_000] {
		let mut group = catalog.create_empty(group::Info { start }).unwrap();
		group.put(bytes::Bytes::from(vec![start as u8; 2_000]));
		group.finish().unwrap();
	}
	let mut video = track_producer_pooled("video", pool.clone());
	for _ in 0..8 {
		finished_group(&mut video, 10_000);
	}

	// What a headroom governor targets on a host with less memory available than its headroom.
	pool.resize(0);
	for _ in 0..64 {
		finished_group(&mut video, 10_000);
	}

	for _ in 0..2 {
		let mut subscriber = catalog.subscribe(None);
		let mut group = subscriber.assert_group();
		assert_eq!(group.start, 2_000, "the live edge");
		let frame = group.read_frame().now_or_never().unwrap().unwrap().unwrap();
		assert_eq!(frame.payload, bytes::Bytes::from(vec![2_000u16 as u8; 2_000]));
		subscriber.assert_no_group();
	}
}

/// A backfill served before the track was accepted keeps settling its own debt: the write
/// account exists from the moment the state does, so accepting the track, which replaces the
/// `Info`, neither strands the bytes it already wrote nor lets it write on for free.
#[test]
#[cfg(feature = "async")]
fn pre_accept_backfill_settles_late_writes() {
	for late in [false, true] {
		let pool = cache::Pool::new(
			cache::Config::default()
				.with_capacity(2_000)
				.with_expiry(cache::DEFAULT_EXPIRY),
		);
		let broadcast = broadcast::Info {
			pool: pool.clone(),
			..Default::default()
		};
		let request = Request::new(Arc::new(broadcast), "test");
		let dynamic = request.requests();
		let consumer = request.consume();
		let pending = consumer.fetch_group(0, None);
		let req = dynamic.expect_fill_group("a fill is asked");
		let mut backfill = req.accept(Info::timed()).unwrap().expect("a fresh group");
		pending.now_or_never().unwrap().unwrap();

		let payload = bytes::Bytes::from(vec![0u8; 300_000]);
		if !late {
			backfill.put(payload.clone());
		}
		// Accept, then demote the backfill with a live group.
		let producer = request.accept(Info::timed());
		producer.append_next().unwrap().finish().unwrap();
		if late {
			// No further insert: the late write into the demoted backfill is the only
			// thing that can pay the debt it just took on.
			backfill.put(payload);
		} else {
			producer.append_next().unwrap().finish().unwrap();
			assert!(producer.consume().peek_group(0).is_none(), "its growth is reclaimed");
		}
		assert!(pool.used() <= 5_000, "late {late}: usage converges: {}", pool.used());
	}
}

/// Re-serving a key many times must not accumulate eviction hints: stale
/// hints die on stamp mismatch and compaction reclaims them.
#[test]
fn recreated_key_bounds_eviction_hints() {
	let (producer, _pool) = pooled_producer(1 << 40);
	producer.create_empty(5u64.into()).unwrap().finish().unwrap();

	for _ in 0..200 {
		let group = producer.create_empty(1u64.into()).unwrap();
		group.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
	}

	let state = producer.state.read();
	assert!(
		state.data.eviction.order.len() <= 2 * state.data.lookup.len() + EVICT_SLACK,
		"stale hints are compacted: {} entries for {} slots",
		state.data.eviction.order.len(),
		state.data.lookup.len()
	);
}

/// A frame write within the same coarse tick still outranks merely-inserted
/// content, so the freshly-written group survives and the empty one pays.
#[test]
fn same_tick_write_outranks_inserted() {
	// Payloads dwarf the fixed per-group charge, so the budget arithmetic below is
	// about bytes written rather than bookkeeping.
	let unit = 100 * cache::ENTRY_OVERHEAD;
	// No time advances: every stamp lands in the same tick.
	let (mut producer, _pool) = pooled_producer(10 * unit);

	producer.append_next().unwrap().finish().unwrap(); // seq 0: empty
	finished_group(&mut producer, 3 * unit as usize); // seq 1: written
	finished_group(&mut producer, 3 * unit as usize); // seq 2
	finished_group(&mut producer, 3 * unit as usize); // seq 3
	finished_group(&mut producer, 3 * unit as usize); // seq 4: over budget, pays

	let consumer = producer.consume();
	assert!(consumer.peek_group(0).is_none(), "insert-only content pays first");
	assert!(consumer.peek_group(1).is_some(), "same-tick written content survives");
}

/// A track that only appends frames to an open group, never inserting another
/// group, still settles its eviction debt once enough bytes accumulate.
#[test]
fn frame_only_writer_pays() {
	let (producer, pool) = pooled_producer(2_000);
	let mut demoted = producer.append_next().unwrap(); // seq 0
	producer.append_next().unwrap().finish().unwrap(); // seq 1 demotes seq 0

	// One large frame crosses the charge threshold: the write itself pays,
	// with no further group insert on this track.
	demoted.put(bytes::Bytes::from(vec![0u8; 300_000]));

	assert!(
		pool.used() <= 5_000,
		"the frame write settled the debt: {}",
		pool.used()
	);
	assert!(matches!(demoted.finish(), Err(Error::Stream(StreamError::Evicted))));
}

/// One `Info` describing several tracks must not join their eviction accounting:
/// each track opens its own account against the pool.
#[test]
fn each_track_owns_its_account() {
	let broadcast = Arc::new(broadcast::Info::default());
	let info = Info::timed();
	let a = Producer::new(broadcast.clone(), "a", info.clone());
	let b = Producer::new(broadcast, "b", info);

	let a = a.state.read().cache.clone();
	let b = b.state.read().cache.clone();
	assert!(!Arc::ptr_eq(&a, &b), "each track owns its account");
}

/// A `Requests` handle doesn't keep a track outside any broadcast open: its loop ends once the
/// publisher lets go, though the cached groups it holds the track state for stay until it drops.
#[test]
fn a_dynamic_holds_the_cache_but_not_the_track() {
	let (mut producer, pool) = pooled_producer(1 << 40);
	let dynamic = producer.requests();
	finished_group(&mut producer, 100);

	drop(producer);
	assert!(matches!(
		dynamic.poll_requested_fill(&kio::Waiter::noop()),
		Poll::Ready(Ok(None))
	));
	assert!(pool.used() > 0, "the state still holds the cache");

	drop(dynamic);
	assert_eq!(pool.used(), 0, "the last handle tears it down");
}

/// A finished track releases everything once every handle is gone.
///
/// Its groups hold the cache account, and the account links back here, so that link
/// has to be weak: anything stronger makes the state (and every cached frame in it)
/// immortal, even with no producer or consumer left.
#[test]
fn finished_track_frees_its_cache() {
	let (mut producer, pool) = pooled_producer(1 << 40);
	finished_group(&mut producer, 100);
	let state = producer.state.downgrade();
	let producer = producer.finish().unwrap();
	drop(producer);

	assert!(state.upgrade().is_none(), "the track state is freed");
	assert_eq!(pool.used(), 0, "so are its cached bytes");
}

/// A group settling its eviction debt upgrades the account's weak handle, which
/// counts as a producer on the track state. Teardown must not mistake that for a
/// surviving publisher, or an abrupt drop silently behaves like a clean finish.
#[test]
fn teardown_ignores_a_settling_group() {
	let (producer, pool) = pooled_producer(1 << 40);
	// Open, so only the abrupt teardown releases it.
	let mut group = producer.append_next().unwrap();
	group.put(bytes::Bytes::from(vec![0u8; 100]));
	drop(group);

	// Stand in for a concurrent `cache::Track::settle`, mid-upgrade.
	let settling = producer.state.downgrade().upgrade().expect("open");
	drop(producer);

	// What remains is the open group's lost record, held by the state so a reader asks
	// for it again.
	assert_eq!(
		pool.used(),
		miss::LOST_OVERHEAD,
		"the abrupt teardown still released the cache"
	);
	drop(settling);
}

/// A subscriber holding one cached group must not pin the whole track: a group
/// carries the track's properties by value, not a handle back to its state.
#[test]
fn cached_group_outlives_its_track() {
	let (mut producer, pool) = pooled_producer(1 << 40);
	let key = finished_group(&mut producer, 100);
	let group = producer.consume().peek_group(key).expect("cached");
	let state = producer.state.downgrade();
	let producer = producer.finish().unwrap();
	drop(producer);
	assert!(state.upgrade().is_none(), "the track state is freed");
	assert!(pool.used() > 0, "the retained group keeps its own bytes");

	drop(group);
	assert_eq!(pool.used(), 0, "which it releases when dropped");
}

/// A late frame write restarts the LRU clock (the window measures time since
/// last written or fetched), so an actively-growing group is not expired as
/// idle mid-write.
#[test]
fn write_restarts_retention_clock() {
	let (producer, _pool) = pooled_producer(1 << 40);
	let mut straggler = producer.append_next().unwrap(); // seq 0
	producer.append_next().unwrap().finish().unwrap(); // seq 1 demotes seq 0

	// Idle past the window, then the straggler receives a late frame.
	elapse(&producer, cache::DEFAULT_EXPIRY + Duration::from_secs(1));
	straggler.put(bytes::Bytes::from(vec![0u8; 100]));
	producer.append_next().unwrap().finish().unwrap(); // seq 2 runs expiry

	let consumer = producer.consume();
	assert!(consumer.peek_group(0).is_some(), "the write restarted the clock");

	// Once the writes stop, the group ages out normally.
	elapse(&producer, cache::DEFAULT_EXPIRY + Duration::from_secs(1));
	producer.append_next().unwrap().finish().unwrap(); // seq 3 runs expiry
	assert!(consumer.peek_group(0).is_none(), "idle content still expires");
}

/// Fetched backfill isn't in arrival order, so it ages out through the eviction order
/// instead of lingering until the track closes. One a reader refreshes survives, and any number
/// of those fresh at the front cannot hide an expired one behind them: the expiry scan covers a
/// bounded prefix per write, and its cursor rotates.
#[test]
#[cfg(feature = "async")]
fn expired_backfill_reclaimed() {
	// (backfills, how many are refreshed, writes to reach the expired one)
	for (backfills, refreshed, writes) in [(1u64, 0u64, 1), (2, 1, 1), (5, 4, 3)] {
		let (producer, pool) = pooled_producer(1 << 40);
		let dynamic = producer.requests();
		let consumer = producer.consume();
		producer.put_empty(10);
		for key in 1..=backfills {
			let pending = consumer.fetch_group(key, None);
			let req = dynamic.expect_fill_group("a fill is asked");
			let mut group = req.accept(Info::timed()).unwrap().expect("a fresh group");
			group.put(bytes::Bytes::from(vec![0u8; 10_000]));
			group.finish().unwrap();
			pending.now_or_never().unwrap().unwrap();
		}
		let used = pool.used();

		// Keep the first ones fresh while the last, behind them, expires.
		elapse(&producer, cache::DEFAULT_EXPIRY / 2 + Duration::from_secs(1));
		for key in 1..=refreshed {
			consumer.fetch_group(key, None).now_or_never().unwrap().unwrap();
		}
		elapse(&producer, cache::DEFAULT_EXPIRY / 2 + Duration::from_secs(1));
		for _ in 0..writes {
			producer.append_next().unwrap().finish().unwrap();
		}
		for key in 1..=backfills {
			let kept = consumer.peek_group(key).is_some();
			assert_eq!(kept, key <= refreshed, "backfill {key} of {backfills}");
		}
		assert!(pool.used() < used, "its bytes are released");
	}
}

/// A publisher re-creating an aborted key is delivered exactly once: the historical
/// arrival entry is dead.
#[test]
fn recreated_key_delivered_once() {
	let (producer, _pool) = pooled_producer(1 << 40);

	producer.create_empty(0u64.into()).unwrap().finish().unwrap();
	let aborted = producer.create_empty(1u64.into()).unwrap();
	aborted.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
	producer.create_empty(2u64.into()).unwrap().finish().unwrap();
	producer.create_empty(1u64.into()).unwrap().finish().unwrap();

	let mut subscriber = producer.subscribe(replay());
	assert_eq!(subscriber.assert_group().start, 2);
	assert_eq!(subscriber.assert_group().start, 1, "the replacement, once");
	assert_eq!(subscriber.assert_group().start, 0);
	subscriber.assert_no_group();
}

/// An aborted group releases its access sample along with its bytes, from any
/// handle: ghost samples must not linger in the pool mean where they'd hold it
/// in the past and over-protect every live group.
#[test]
fn aborted_group_leaves_no_ghost_sample() {
	let (producer, pool) = pooled_producer(1 << 40);
	let group0 = producer.append_next().unwrap();
	let _open = producer.append_next().unwrap(); // demotes seq 0 into the mean

	assert!(pool.average().is_some(), "demoted group is sampled");
	group0.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
	assert_eq!(pool.average(), None, "the abort must remove the sample");
}

/// Empty groups still carry fixed overhead; they must repay the budget when
/// evicted rather than being unevictable freeloaders.
#[test]
fn empty_groups_repay_overhead() {
	let (producer, pool) = pooled_producer(1_000);
	for _ in 0..100 {
		let group = producer.append_next().unwrap();
		group.finish().unwrap();
	}

	// A budget below one entry keeps the live group and the one it just demoted.
	assert!(
		pool.used() <= 2 * cache::ENTRY_OVERHEAD,
		"empty-group overhead must stay near the budget: {}",
		pool.used()
	);
}

/// Late growth on an already-demoted group is billed: the gross-write counter
/// feeds debt on the next append, so a straggler can't grow unbounded.
#[test]
fn growth_on_demoted_group_is_billed() {
	let (producer, pool) = pooled_producer(2_000);
	let mut straggler = producer.append_next().unwrap(); // seq 0
	producer.append_next().unwrap().finish().unwrap(); // seq 1 demotes seq 0

	// The demoted group balloons: no eviction yet (nothing ran), but billed.
	straggler.put(bytes::Bytes::from(vec![0u8; 10_000]));

	// The next append observes the growth and evicts the straggler.
	producer.append_next().unwrap().finish().unwrap(); // seq 2

	let consumer = producer.consume();
	assert!(consumer.peek_group(0).is_none(), "the ballooned group is evicted");
	assert!(
		pool.used() <= 2 * cache::ENTRY_OVERHEAD,
		"growth is reclaimed, leaving the two empty groups: {}",
		pool.used()
	);
}

/// A stale arrival entry whose key was later re-served by fetched backfill must
/// not put the replacement in the arrival walk, which a subscriber reads as backfill.
#[kio::test]
#[cfg(feature = "async")]
async fn a_refilled_key_stays_out_of_the_arrival_walk() {
	let (producer, _pool) = pooled_producer(1 << 40);
	let dynamic = producer.requests();
	let consumer = producer.consume();

	producer.create_empty(0u64.into()).unwrap().finish().unwrap();
	let aborted = producer.create_empty(1u64.into()).unwrap();
	aborted.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
	producer.create_empty(2u64.into()).unwrap().finish().unwrap();

	// Re-serve seq 1 as backfill; its slot replaces the aborted one, and the
	// old arrival entry for seq 1 now resolves to it.
	let pending = consumer.fetch_group(1, None);
	let req = dynamic.expect_fill_group("should not block");
	let mut group = req.accept(Info::timed()).unwrap().expect("a fresh group");
	group.put("backfill");
	group.finish().unwrap();
	pending.await.unwrap();

	// The backfill serves by key, but never in arrival order.
	assert!(consumer.peek_group(1).is_some());
	let index = Cell::new(0);
	let window = {
		let state = producer.state.read();
		Window::new(&replay().ranges, None, &*state)
	};
	let mut keys = Vec::new();
	let walked = producer.state.read().poll_arrivals(&index, 0, &window, &mut keys);
	assert!(matches!(walked, Poll::Ready(Ok(true))), "{walked:?}");
	assert_eq!(keys, [0, 2]);
	// A reader takes it as the fill answer for the group the feed gave up, as it would
	// have asked a fill for it, and the stale arrival entry adds nothing.
	let mut subscriber = producer.subscribe(replay());
	let mut read: Vec<_> = (0..3).map(|_| subscriber.assert_group().start).collect();
	read.sort();
	assert_eq!(read, [0, 1, 2]);
	subscriber.assert_no_group();
}

/// A FETCH hit within the same coarse clock tick still protects the group: the
/// read outranks the writes at that tick, so it reads strictly newer than the mean.
#[kio::test]
#[cfg(feature = "async")]
async fn same_tick_fetch_protects() {
	// No time advances at all: every timestamp lands in the same tick.
	let (mut producer, _pool) = pooled_producer(FETCH_REFRESH_CAPACITY);
	let consumer = producer.consume();

	finished_group(&mut producer, FETCH_REFRESH_PAYLOAD); // seq 0
	finished_group(&mut producer, FETCH_REFRESH_PAYLOAD); // seq 1
	finished_group(&mut producer, FETCH_REFRESH_PAYLOAD); // seq 2

	consumer.fetch_group(0, None).await.unwrap();

	finished_group(&mut producer, FETCH_REFRESH_PAYLOAD); // seq 3
	finished_group(&mut producer, FETCH_REFRESH_PAYLOAD); // seq 4

	assert!(consumer.peek_group(0).is_some(), "same-tick refresh protects");
	assert!(consumer.peek_group(1).is_none(), "the unread group dies instead");
}

/// A refetched group that reclaims max_key is the live edge again: it must
/// not re-enter the eviction order, or memory pressure could evict the newest
/// content.
#[kio::test]
#[cfg(feature = "async")]
async fn refetched_latest_stays_protected() {
	let (producer, _pool) = pooled_producer(10_000);
	let dynamic = producer.requests();
	let consumer = producer.consume();

	let straggler = producer.append_next().unwrap(); // seq 0

	// The publisher aborts its own latest group; the key stays at the live edge.
	let latest = producer.append_next().unwrap(); // seq 1
	latest.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();

	// Re-fetch it: the replacement takes over max_key.
	let pending = consumer.fetch_group(1, None);
	let req = dynamic.expect_fill_group("should not block");
	let mut group = req.accept(Info::timed()).unwrap().expect("a fresh group");
	group.put(bytes::Bytes::from(vec![0u8; 1000]));
	group.finish().unwrap();
	pending.await.unwrap();

	// The refetched latest is protected by omission: it has no entry in the
	// eviction order, so no amount of debt can select it.
	{
		let state = producer.state.read();
		assert!(state.data.lookup.contains_key(&1), "refetched group is cached");
		assert!(
			state.data.eviction.order.iter().all(|(key, _)| *key != 1),
			"the live edge must not be an eviction candidate"
		);
	}
	drop(straggler);
}

#[test]
fn eviction_ignores_missing_groups_and_closed_tracks() {
	let producer = track_producer("test", None);
	producer.append_next().unwrap().finish().unwrap();
	producer.evict(1);
	assert!(producer.consume().peek_group(0).is_some());
	producer.evict(0);
	producer.evict(0);
	assert!(producer.consume().peek_group(0).is_none());
	producer.clone().abort(Error::Dropped).unwrap();
	producer.evict(0);
}

/// Forced eviction removes the cached group and lets a reader ride a fill just as the pool does.
#[kio::test]
#[cfg(feature = "async")]
async fn group_eviction_and_refill() {
	use EvictBy::*;
	#[derive(Clone, Copy, Debug)]
	enum EvictBy {
		Open,
		Finished,
		Idle,
	}
	for (eviction, handler) in [Open, Finished, Idle]
		.into_iter()
		.flat_map(|kind| [(kind, false), (kind, true)])
	{
		let pool = cache::Pool::new(cache::Config::default().with_expiry(Duration::from_secs(1)));
		let producer = track_producer_pooled("test", pool.clone());
		let dynamic = handler.then(|| producer.requests());
		let mut subscriber = producer.subscribe(Subscription::default().with_ranges([Range::ALL]));

		let mut group = producer.create_empty(group::Info { start: 0 }).unwrap();
		for payload in [&b"a"[..], b"b"] {
			group.put(payload);
		}
		let mut reader = subscriber.assert_group();

		match eviction {
			Open => producer.evict(0),
			Finished => {
				group.finish().unwrap();
				producer.evict(0);
			}
			Idle => {
				group.finish().unwrap();
				producer.append_next().unwrap().finish().unwrap();
				elapse(&producer, Duration::from_secs(2));
				pool.sweep();
			}
		}
		assert!(
			producer.consume().peek_group(0).is_none(),
			"{eviction:?}, handler={handler}: still cached"
		);

		let Some(dynamic) = dynamic else {
			let read = reader.read_frame().now_or_never().unwrap();
			assert!(matches!(read, Err(Error::Stream(StreamError::Evicted))), "{read:?}");
			continue;
		};
		let mut read = Box::pin(reader.read_frame());
		let initial = (&mut read).now_or_never();
		assert!(initial.is_none(), "expected a flight, got {initial:?}");
		let request = dynamic.expect_fill_group("a fill is asked");
		assert_eq!(request.key(), 0);
		let mut refill = request.accept(Info::timed()).unwrap().expect("a fresh group");
		for payload in [&b"a"[..], b"b"] {
			refill.put(payload);
		}
		refill.finish().unwrap();
		assert_eq!(&read.await.unwrap().unwrap().payload[..], b"a");
	}
}

/// An evicted group is a cache miss, so a fetch re-fetches it and the accepted
/// replacement serves the key again (not `Error::Duplicate`).
#[kio::test]
#[cfg(feature = "async")]
async fn eviction_allows_refetch() {
	let (mut producer, _pool) = pooled_producer(10_000);
	let dynamic = producer.requests();

	finished_group(&mut producer, 10_000); // seq 0
	finished_group(&mut producer, 10_000); // seq 1: demotes seq 0
	finished_group(&mut producer, 10_000); // seq 2: pays by evicting seq 0

	let consumer = producer.consume();
	assert!(consumer.peek_group(0).is_none());
	let pending = consumer.fetch_group(0, None);

	let req = dynamic.expect_fill_group("should not block");
	assert_eq!(req.key(), 0);

	let mut group = req.accept(Info::timed()).unwrap().expect("a fresh group");
	group.put("refetched");
	group.finish().unwrap();

	let mut group = pending.await.unwrap();
	assert_eq!(&group.read_frame().await.unwrap().unwrap().payload[..], b"refetched");
}

/// An aborted group is dead whatever frame it starts at: the key is claimable
/// again, and a cache lookup misses rather than handing back a slot that can no
/// longer serve it.
///
/// The abort and the group's first frame decide this together, so they are read
/// under one guard. Read separately, the abort can land between them and the slot
/// answers as a live duplicate on the strength of an offset it only still has
/// because it died. That interleaving is what the single guard rules out; this
/// pins the committed semantics it has to preserve.
#[test]
fn an_aborted_group_releases_its_key() {
	let producer = track_producer("test", Info::timed());
	let consumer = producer.consume();

	let mut group = producer.create_empty(group::Info { start: 3 }).unwrap();
	group.put("head");

	// While it lives the slot answers, so a claim of the key is left out.
	assert!(producer.claim_empty(group::Info { start: 3 }).unwrap().is_none());
	assert!(consumer.peek_group(3).is_some());

	group.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();

	assert!(consumer.peek_group(3).is_none(), "an aborted slot is a cache miss");
	producer
		.claim_empty(group::Info { start: 3 })
		.unwrap()
		.expect("an aborted slot releases its key")
		.finish()
		.unwrap();
}

/// A plain create replaces a live group holding its start: readers take the new one,
/// and a reader already draining the old one keeps it.
#[test]
#[cfg(feature = "async")]
fn create_group_replaces_a_held_start() {
	let producer = track_producer("test", Info::timed());
	let consumer = producer.consume();

	let mut old = producer.create_empty(group::Info { start: 3 }).unwrap();
	old.put("old");
	let mut draining = consumer.peek_group(3).expect("the old group answers");

	let mut new = producer.create_empty(group::Info { start: 3 }).unwrap();
	new.put("new");
	new.finish().unwrap();
	old.finish().unwrap();

	let mut group = consumer.peek_group(3).expect("the new group answers");
	let frame = group.read_frame().now_or_never().unwrap().unwrap().unwrap();
	assert_eq!(&frame.payload[..], b"new");
	let frame = draining.read_frame().now_or_never().unwrap().unwrap().unwrap();
	assert_eq!(&frame.payload[..], b"old");
}

/// Lowering the floor re-offers what the arrival walk could have read, a live group
/// before its first frame, and owes a fetched one as cached backfill. Only the walked
/// groups count as unread for a copy handing over.
#[kio::test]
#[cfg(feature = "async")]
async fn a_lowered_floor_reoffers_live_groups_and_owes_fetched_ones() {
	let (producer, _pool) = pooled_producer(1 << 40);
	let dynamic = producer.requests();
	let consumer = producer.consume();
	producer.create_empty(5u64.into()).unwrap().finish().unwrap();
	let mut subscriber = producer.subscribe(replay().with_range(5..));
	assert_eq!(subscriber.assert_group().start, 5);

	let pending = consumer.fetch_group(2, None);
	let req = dynamic.expect_fill_group("should not block");
	let mut fetched = req.accept(Info::timed()).unwrap().expect("a fresh group");
	fetched.put("backfill");
	fetched.finish().unwrap();
	pending.await.unwrap();
	let _frameless = producer.create_empty(group::Info { start: 3 }).unwrap();

	subscriber.update(replay().with_range(0..)).unwrap();
	assert_eq!(subscriber.assert_group().start, 3, "offered before its first frame");
	assert_eq!(subscriber.assert_group().start, 2, "cached backfill is owed");
	subscriber.assert_no_group();

	// A cursor floor lowered before the next read counts only walked groups as unread.
	let mut lowered = producer.subscribe(replay());
	lowered.set_range(5..);
	assert_eq!(lowered.assert_group().start, 5);
	lowered.set_range(0..);
	let delivered = super::super::super::delivered::Delivered::default();
	let unread = Unread {
		after_expiry: None,
		start: 0,
		end: Some(3),
		delivered: &delivered,
	};
	assert!(!lowered.has_unread_group(&unread), "the fetched group 2 is not unread");
}

/// A group another reader's fill cached is owed to a subscriber whose window holds it,
/// as its own fill's answer would be, though the arrival walk never reaches it: a warm
/// cache serves what a cold one fills.
#[kio::test]
#[cfg(feature = "async")]
async fn cached_backfill_is_owed_to_a_subscriber() {
	let (producer, _pool) = pooled_producer(1 << 40);
	producer.received();
	let dynamic = producer.requests();
	let consumer = producer.consume();

	// The publisher starts at seq 5; earlier groups exist only upstream.
	producer.create_empty(5u64.into()).unwrap().finish().unwrap();
	producer.create_empty(6u64.into()).unwrap().finish().unwrap();

	// Fetch the gap: it lands in the cache and resolves the fetch...
	let pending = consumer.fetch_group(2, None);
	let req = dynamic.expect_fill_group("should not block");
	let mut group = req.accept(Info::timed()).unwrap().expect("a fresh group");
	group.put("backfill");
	group.finish().unwrap();
	let mut fetched = pending.await.unwrap();
	assert_eq!(&fetched.read_frame().await.unwrap().unwrap().payload[..], b"backfill");
	assert!(consumer.peek_group(2).is_some(), "backfill is cached for later fetches");

	// ...and a subscriber reads it beside the live groups, asking no fill of its own.
	let mut subscriber = producer.subscribe(replay());
	let mut read: Vec<_> = (0..3).map(|_| subscriber.assert_group().start).collect();
	read.sort_unstable();
	assert_eq!(read, [2, 5, 6]);
	subscriber.assert_no_group();

	// A bounded read of it alone ends once it took it.
	let mut bounded = producer.subscribe(replay().with_range(2..3));
	assert_eq!(read_now(&mut bounded, false), Some(Some(2)));
	assert_eq!(read_now(&mut bounded, false), Some(None));
	assert!(
		dynamic.requested_fill_group().now_or_never().is_none(),
		"the cache answered both reads"
	);
}

/// The feed's copy of a group a fetch cached first takes the slot, so a subscriber reads
/// it, while the fetch's reader keeps its own copy, abandoned or not.
#[kio::test]
#[cfg(feature = "async")]
async fn the_feed_takes_a_group_a_fetch_cached_first() {
	let (producer, _pool) = pooled_producer(1 << 40);
	producer.received();
	let dynamic = producer.requests();
	let consumer = producer.consume();
	let mut subscriber = producer.subscribe(Subscription::default().with_ranges([Range::ALL]));

	let pending = consumer.fetch_group(0, None);
	let req = dynamic.expect_fill_group("should not block");
	let mut fetching = req.accept(Info::timed()).unwrap().expect("a fresh group");
	fetching.put("snapshot");
	let mut fetched = pending.await.unwrap();
	subscriber.assert_no_group();

	let Ok(Received::Group(mut live)) = producer.create_group_at(0u64.into(), 0, 0..0) else {
		panic!("the feed takes the slot");
	};
	live.put("snapshot");
	let mut group = subscriber.assert_group();
	assert_eq!(group.start, 0);
	assert_eq!(&group.read_frame().await.unwrap().unwrap().payload[..], b"snapshot");
	assert_eq!(&fetched.read_frame().await.unwrap().unwrap().payload[..], b"snapshot");

	// The fetch giving up never cuts the group short for the subscriber.
	drop(fetched);
	fetching.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
	live.finish().unwrap();
	assert!(group.read_frame().await.unwrap().is_none());
	assert!(matches!(
		producer.create_group_at(0u64.into(), 0, 0..0),
		Err(Error::Duplicate)
	));
}

//! What pressure passes over beside the live edge: consumer pins and history floors.

use super::*;

/// One finished group's cached footprint in [`finished_group`]'s tracks: its frame, and the
/// overhead it bills.
const GROUP: u64 = 10_000 + cache::ENTRY_OVERHEAD;

/// A pool every shrink reaches, with the default idle window and `pins` for consumer pins.
fn kept_pool(pins: Option<u64>) -> cache::Pool {
	cache::Pool::new(
		cache::Config::default()
			.with_capacity(u64::MAX / 2)
			.with_expiry(cache::DEFAULT_EXPIRY)
			.with_pins(pins),
	)
}

/// A broadcast ingested by a session keeping `history` of each track as a floor, its live
/// edges and floors within `limit` bytes.
fn history_broadcast(pool: &cache::Pool, limit: Option<u64>, history: Duration) -> Arc<broadcast::Info> {
	Arc::new(broadcast::Info {
		pool: pool.clone(),
		edges: cache::Edges::new(limit).with_history(history),
		..Default::default()
	})
}

/// Which of `keys` the track still caches.
fn cached(producer: &Producer, keys: ops::Range<u64>) -> Vec<u64> {
	let consumer = producer.consume();
	keys.filter(|key| consumer.peek_group(*key).is_some()).collect()
}

/// Write `count` finished groups, one a second on the pool's clock.
fn paced(producer: &mut Producer, pool: &cache::Pool, count: usize) {
	for _ in 0..count {
		finished_group(producer, 10_000);
		pool.step(Duration::from_secs(1));
	}
}

/// A pinned group outlasts any shrink while the pin lives, and goes once its retention passes,
/// with no drop and no write: a stalled consumer cannot hold memory indefinitely.
#[test]
fn a_pin_survives_pressure_until_it_lapses() {
	let pool = kept_pool(None);
	let mut producer = track_producer_pooled("video", pool.clone());
	for _ in 0..8 {
		finished_group(&mut producer, 10_000);
	}
	let pin = producer.consume().pin(2..4).expect("an unbounded budget fits it");
	assert!(pool.pins() >= 2 * GROUP, "the pin counts its groups: {}", pool.pins());
	assert!(pool.pinned() >= 3 * GROUP, "the metric counts pins: {}", pool.pinned());

	pool.resize(0);
	assert_eq!(cached(&producer, 0..8), vec![2, 3, 7], "the shrink took all else");

	pool.step(cache::DEFAULT_EXPIRY - Duration::from_secs(1));
	pool.resize(0);
	assert_eq!(
		cached(&producer, 0..8),
		vec![2, 3, 7],
		"the pin holds within its retention"
	);

	pool.step(Duration::from_secs(1));
	pool.resize(0);
	assert_eq!(cached(&producer, 0..8), vec![7], "the pin lapsed with its retention");
	assert_eq!(pool.pins(), 0);
	drop(pin);
	assert_eq!(pool.pins(), 0, "a lapsed pin's drop releases nothing more");
}

/// A track's max age shortens what its pins may hold, and dropping a pin releases it at once.
#[test]
fn a_pin_lapses_at_the_tracks_max_age_and_releases_on_drop() {
	let pool = kept_pool(None);
	let broadcast = Arc::new(broadcast::Info {
		pool: pool.clone(),
		..Default::default()
	});
	let mut producer = Producer::new(broadcast, "video", Info::timed().with_max_age(Duration::from_secs(2)));
	for _ in 0..4 {
		finished_group(&mut producer, 10_000);
	}
	let lapsing = producer.consume().pin(0..1).expect("fits");
	let dropped = producer.consume().pin(1..2).expect("fits");
	pool.resize(0);
	assert_eq!(cached(&producer, 0..4), vec![0, 1, 3]);

	drop(dropped);
	pool.resize(0);
	assert_eq!(cached(&producer, 0..4), vec![0, 3], "a dropped pin holds nothing");

	pool.step(Duration::from_secs(2));
	pool.resize(0);
	assert_eq!(cached(&producer, 0..4), vec![3], "the max age bounds the pin");
	drop(lapsing);
}

/// A pin that would take consumer pins past the pool's budget is refused, pinning nothing,
/// while one over groups already pinned costs nothing.
#[test]
fn a_pin_past_the_budget_is_refused() {
	let pool = kept_pool(Some(2 * GROUP + GROUP / 2));
	let mut producer = track_producer_pooled("video", pool.clone());
	for _ in 0..4 {
		finished_group(&mut producer, 10_000);
	}
	let consumer = producer.consume();
	let first = consumer.pin(0..2).expect("two groups fit");
	let pinned = pool.pins();
	assert!(consumer.pin(2..3).is_none(), "a third group is past the budget");
	assert_eq!(pool.pins(), pinned, "a refused pin holds nothing");
	let again = consumer.pin(1..2).expect("an already pinned group costs nothing");
	assert_eq!(pool.pins(), pinned);

	drop(first);
	let third = consumer.pin(2..3).expect("room once the first pin dropped");
	pool.resize(0);
	assert_eq!(cached(&producer, 0..4), vec![1, 2, 3]);
	drop((again, third));
	assert_eq!(pool.pins(), 0);
}

/// A shrink below what pins hold evicts everything else and keeps the pins and live edges,
/// leaving the target best-effort until the pins go.
#[test]
fn a_shrink_below_the_pins_evicts_all_else() {
	let pool = kept_pool(None);
	let mut a = track_producer_pooled("a", pool.clone());
	let mut b = track_producer_pooled("b", pool.clone());
	for _ in 0..6 {
		finished_group(&mut a, 10_000);
		finished_group(&mut b, 10_000);
	}
	let pin = a.consume().pin(..5).expect("fits");
	pool.resize(GROUP);
	assert_eq!(cached(&a, 0..6), vec![0, 1, 2, 3, 4, 5], "pins and the live edge stay");
	assert_eq!(cached(&b, 0..6), vec![5], "everything evictable went");
	assert!(
		pool.used() <= pool.pinned() + 2 * cache::ENTRY_OVERHEAD,
		"only what pressure cannot take is left: {} of {}",
		pool.used(),
		pool.pinned()
	);

	drop(pin);
	pool.resize(GROUP);
	assert_eq!(cached(&a, 0..6), vec![5], "released pins go at the next shrink");
}

/// A session with a history keeps a floor of each track's newest groups behind its live
/// edge, spanning that history, which pressure never evicts and the metric counts as pinned.
#[test]
fn the_floor_survives_pressure() {
	let pool = kept_pool(None);
	let broadcast = history_broadcast(&pool, Some(1 << 30), Duration::from_secs(5));
	let mut producer = Producer::new(broadcast.clone(), "video", Info::timed());
	paced(&mut producer, &pool, 10);
	// Groups arrived a second apart: 4 through 8 span the five seconds behind the edge at 9.
	assert_eq!(producer.state.read().floor_len(), 5);
	assert!(
		pool.pinned() >= 6 * GROUP,
		"the metric counts the floor: {}",
		pool.pinned()
	);
	assert!(
		broadcast.edges.used() >= 5 * GROUP,
		"the session's budget bills the floor"
	);

	pool.resize(0);
	assert_eq!(cached(&producer, 0..10), (4..10).collect::<Vec<_>>());

	// The floor moves with the edge, giving up its oldest group.
	paced(&mut producer, &pool, 1);
	pool.resize(0);
	assert_eq!(cached(&producer, 0..11), (5..11).collect::<Vec<_>>());
}

/// A track received from a peer, whose session keeps no history, holds no floor, and a
/// floor never spans more than the track's retention.
#[test]
fn the_floor_needs_a_history_and_stays_within_retention() {
	let pool = kept_pool(None);
	let peer = history_broadcast(&pool, None, Duration::ZERO);
	let mut copy = Producer::new(peer, "video", Info::timed());
	paced(&mut copy, &pool, 4);
	assert_eq!(copy.state.read().floor_len(), 0);
	pool.resize(0);
	assert_eq!(cached(&copy, 0..4), vec![3]);

	let publisher = history_broadcast(&pool, Some(1 << 30), Duration::from_secs(5));
	let mut short = Producer::new(publisher, "video", Info::timed().with_max_age(Duration::from_secs(2)));
	paced(&mut short, &pool, 6);
	assert_eq!(short.state.read().floor_len(), 2, "the max age clamps the history");
}

/// A full pin budget refuses consumer pins, never a new track's floor: the two bound
/// different things.
#[test]
fn a_new_tracks_floor_is_admitted_while_pins_fill_the_budget() {
	let pool = kept_pool(Some(2 * GROUP));
	let mut pinned = track_producer_pooled("pinned", pool.clone());
	for _ in 0..3 {
		finished_group(&mut pinned, 10_000);
	}
	let pin = pinned.consume().pin(0..2).expect("fits");
	assert!(pinned.consume().pin(..).is_none(), "the budget is full");

	let broadcast = history_broadcast(&pool, Some(1 << 30), Duration::from_secs(5));
	let mut fresh = Producer::new(broadcast, "fresh", Info::timed());
	paced(&mut fresh, &pool, 4);
	assert_eq!(fresh.state.read().floor_len(), 3);
	pool.resize(0);
	assert_eq!(cached(&fresh, 0..4), vec![0, 1, 2, 3], "the floor stays past pressure");
	assert_eq!(cached(&pinned, 0..3), vec![0, 1, 2]);
	drop(pin);
}

/// A session with no live-edge budget keeps its floors only while everything pressure
/// always spares fits the target beside them: past that its floors are evicted like any
/// other group, and its live edges stay.
#[test]
fn an_unbudgeted_sessions_floors_go_once_they_no_longer_fit() {
	let pool = kept_pool(None);
	let broadcast = history_broadcast(&pool, None, Duration::from_secs(5));
	let mut a = Producer::new(broadcast.clone(), "a", Info::timed());
	let mut b = Producer::new(broadcast, "b", Info::timed());
	for _ in 0..8 {
		finished_group(&mut a, 10_000);
		finished_group(&mut b, 10_000);
		pool.step(Duration::from_secs(1));
	}
	let floors = pool.pinned();
	pool.resize(floors + 1_000);
	assert_eq!(
		cached(&a, 0..8),
		(2..8).collect::<Vec<_>>(),
		"the floor fits, so it stays"
	);
	assert_eq!(cached(&b, 0..8), (2..8).collect::<Vec<_>>());

	// Below the floors, they are evicted like any other group, as far as the target needs.
	pool.resize(floors - 1);
	assert!(
		pool.pinned() < floors,
		"the metric no longer counts a floor it would not keep"
	);
	assert!(
		cached(&a, 0..8).len() + cached(&b, 0..8).len() < 12,
		"a floor group went"
	);
	pool.resize(0);
	assert_eq!(
		cached(&a, 0..8),
		vec![7],
		"past the target the floor goes, the live edge stays"
	);
	assert_eq!(cached(&b, 0..8), vec![7]);
}

/// A session whose live edge grows past its budget first gives up its floors' protection,
/// evicting nothing, and sheds no live edge, a lower-priority track's included.
#[test]
#[cfg(feature = "async")]
fn a_session_past_its_budget_releases_floors_before_any_live_edge() {
	const LIMIT: u64 = 20 * GROUP;
	let pool = kept_pool(None);
	let broadcast = history_broadcast(&pool, Some(LIMIT), Duration::from_secs(5));
	let mut low = Producer::new(broadcast.clone(), "low", Info::timed().with_priority(-1));
	let mut high = Producer::new(broadcast.clone(), "high", Info::timed().with_priority(1));
	for _ in 0..8 {
		finished_group(&mut low, 10_000);
		finished_group(&mut high, 10_000);
		pool.step(Duration::from_secs(1));
	}
	assert_eq!(low.state.read().floor_len(), 5);
	assert_eq!(high.state.read().floor_len(), 5);
	assert!(broadcast.edges.used() <= LIMIT);

	// The high-priority track's open live edge grows past what the floors leave room for.
	let mut group = high.append_next().unwrap();
	for _ in 0..12 {
		group
			.write_frame(Frame::new(group.key_time(), bytes::Bytes::from(vec![0u8; 10_000])))
			.unwrap();
	}
	let used = broadcast.edges.used();
	assert!(used <= LIMIT, "the session is back within its budget: {used}");
	let floors = low.state.read().floor_len() + high.state.read().floor_len();
	assert!(floors < 10, "floors gave up their protection: {floors} left");
	assert_eq!(cached(&low, 0..8), (0..8).collect::<Vec<_>>(), "released, not evicted");

	let mut edge = low.consume().peek_group(7).expect("the low edge stays");
	assert!(
		matches!(edge.read_frame().now_or_never(), Some(Ok(Some(_)))),
		"the low-priority live edge kept its frame"
	);
	let mut edge = high.consume().peek_group(8).expect("the high edge stays");
	for _ in 0..12 {
		assert!(
			matches!(edge.read_frame().now_or_never(), Some(Ok(Some(_)))),
			"the growing live edge kept every frame"
		);
	}

	// What the floors left is evictable now.
	pool.resize(0);
	assert!(cached(&low, 0..8).len() < 6);
}

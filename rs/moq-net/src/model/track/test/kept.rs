//! What pressure passes over beside the live edge: consumer pins and floors.

use super::*;
use crate::origin;

/// One finished group's cached footprint in [`finished_group`]'s tracks: its frame, and the
/// overhead it bills.
const GROUP: u64 = 10_000 + cache::ENTRY_OVERHEAD;

/// How much recent history the floor tests' pools keep behind each local live edge.
const FLOOR: Duration = Duration::from_secs(5);

/// A pool every shrink reaches, with the default idle window, `pins` for consumer pins, and a
/// `floor` behind each local track's live edge.
fn kept_pool(pins: Option<u64>, floor: Duration) -> cache::Pool {
	cache::Pool::new(
		cache::Config::default()
			.with_capacity(u64::MAX / 2)
			.with_expiry(cache::DEFAULT_EXPIRY)
			.with_pins(pins)
			.with_floor(floor),
	)
}

/// A broadcast a session ingested on `link`, its live edges and floors within `limit` bytes.
fn session_broadcast(pool: &cache::Pool, limit: Option<u64>, link: origin::Link) -> Arc<broadcast::Info> {
	Arc::new(broadcast::Info {
		pool: pool.clone(),
		edges: cache::Edges::new(limit).with_link(link),
		..Default::default()
	})
}

/// An origin handle on `link` whose tracks charge `pool`, as a session's or an in-process
/// publisher's.
fn origin_on(pool: &cache::Pool, link: origin::Link) -> origin::Producer {
	use crate::model::origin_impl::ProduceTest;
	origin::Config {
		pool: pool.clone(),
		..origin::Config::new(std::num::NonZeroU64::new(1).unwrap())
	}
	.produce()
	.with_link(link)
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

/// A pinned group outlasts every shrink for as long as its pin lives, however long that is,
/// and dropping the pin releases it at once.
#[test]
fn a_pin_survives_pressure_until_it_drops() {
	let pool = kept_pool(None, Duration::ZERO);
	let mut producer = track_producer_pooled("video", pool.clone());
	for _ in 0..8 {
		finished_group(&mut producer, 10_000);
	}
	let pin = producer.consume().pin(2..4).expect("an unbounded budget fits it");
	let other = producer.consume().pin(4..5).expect("an unbounded budget fits it");
	assert!(pool.pins() >= 3 * GROUP, "the pins count their groups: {}", pool.pins());
	assert!(pool.pinned() >= 4 * GROUP, "the metric counts pins: {}", pool.pinned());

	pool.resize(0);
	assert_eq!(cached(&producer, 0..8), vec![2, 3, 4, 7], "the shrink took all else");

	drop(other);
	pool.resize(0);
	assert_eq!(cached(&producer, 0..8), vec![2, 3, 7], "a dropped pin holds nothing");

	pool.step(2 * cache::DEFAULT_EXPIRY);
	pool.resize(0);
	assert_eq!(
		cached(&producer, 0..8),
		vec![2, 3, 7],
		"a pin has no deadline of its own"
	);

	drop(pin);
	pool.resize(0);
	assert_eq!(cached(&producer, 0..8), vec![7]);
	assert_eq!(pool.pins(), 0);
}

/// A pin never stops idle expiry: a consumer that stalls holding one loses its groups once
/// nothing touches them for the pool's idle window, and with them the budget they spent.
#[test]
fn a_pin_never_stops_idle_expiry() {
	let pool = kept_pool(Some(2 * GROUP + GROUP / 2), Duration::ZERO);
	let mut stalled = track_producer_pooled("stalled", pool.clone());
	let mut other = track_producer_pooled("other", pool.clone());
	for _ in 0..3 {
		finished_group(&mut stalled, 10_000);
	}
	let pin = stalled.consume().pin(0..2).expect("two groups fit");

	pool.step(2 * cache::DEFAULT_EXPIRY);
	pool.sweep();
	assert_eq!(cached(&stalled, 0..3), vec![2], "idle expiry took the pinned groups");
	assert_eq!(pool.pins(), 0, "the expired groups spend no budget");

	for _ in 0..3 {
		finished_group(&mut other, 10_000);
	}
	let fresh = other.consume().pin(0..2).expect("the stalled pin spends nothing");
	drop(pin);
	assert!(
		pool.pins() >= 2 * GROUP,
		"dropping the stalled pin released nothing more"
	);
	drop(fresh);
	assert_eq!(pool.pins(), 0);
}

/// A pin that would take consumer pins past the pool's budget is refused, pinning nothing,
/// while one over groups already pinned costs nothing.
#[test]
fn a_pin_past_the_budget_is_refused() {
	let pool = kept_pool(Some(2 * GROUP + GROUP / 2), Duration::ZERO);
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
	let pool = kept_pool(None, Duration::ZERO);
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

/// A pool with a floor keeps each local track's newest groups behind its live edge, spanning
/// the floor, which pressure never evicts, the metric counts as pinned, and the session bills.
#[test]
fn the_floor_survives_pressure() {
	let pool = kept_pool(None, FLOOR);
	let broadcast = session_broadcast(&pool, Some(1 << 30), origin::Link::Local);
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

/// A pool with no floor keeps none, and a floor never spans more than the track's retention.
#[test]
fn the_floor_needs_a_duration_and_stays_within_retention() {
	let bare = kept_pool(None, Duration::ZERO);
	let local = session_broadcast(&bare, Some(1 << 30), origin::Link::Local);
	let mut none = Producer::new(local, "video", Info::timed());
	paced(&mut none, &bare, 4);
	assert_eq!(none.state.read().floor_len(), 0);
	bare.resize(0);
	assert_eq!(cached(&none, 0..4), vec![3]);

	let pool = kept_pool(None, FLOOR);
	let publisher = session_broadcast(&pool, Some(1 << 30), origin::Link::Local);
	let mut short = Producer::new(publisher, "video", Info::timed().with_max_age(Duration::from_secs(2)));
	paced(&mut short, &pool, 6);
	assert_eq!(short.state.read().floor_len(), 2, "the max age clamps the floor");
}

/// An in-process publisher with no session, routed through a local origin handle, keeps the
/// pool's floor while it fits the capacity beside what pressure always spares, and gives it up
/// to pressure once it does not.
#[test]
fn a_sessionless_local_track_keeps_a_floor_while_it_fits() {
	let pool = kept_pool(None, FLOOR);
	let origin = origin_on(&pool, origin::Link::Local);
	let route = origin.route("live", origin::RouteOptions::default()).unwrap();
	let mut producer = route.broadcast().create_track("video", Info::timed()).unwrap();
	paced(&mut producer, &pool, 8);
	assert_eq!(producer.state.read().floor_len(), 5);

	let kept = pool.pinned();
	pool.resize(kept + 1_000);
	assert_eq!(cached(&producer, 0..8), (2..8).collect::<Vec<_>>(), "the floor fits");

	pool.resize(0);
	assert_eq!(
		cached(&producer, 0..8),
		vec![7],
		"past the capacity, only the live edge stays"
	);
}

/// A track that entered on a peer or upstream handle is a copy a cache can fetch again, so it
/// keeps no floor, even with a live-edge budget that has room for one.
#[test]
fn a_peer_or_upstream_track_keeps_no_floor() {
	for link in [origin::Link::Peer, origin::Link::Upstream] {
		let pool = kept_pool(None, FLOOR);
		let origin = origin_on(&pool, link).with_own_budgets(Some(1 << 30));
		let route = origin.route("live", origin::RouteOptions::default()).unwrap();
		let mut copy = route.broadcast().create_track("video", Info::timed()).unwrap();
		paced(&mut copy, &pool, 8);
		assert_eq!(copy.state.read().floor_len(), 0, "{link:?}");
		pool.resize(0);
		assert_eq!(cached(&copy, 0..8), vec![7], "{link:?}: only the live edge stays");
	}
}

/// A full pin budget refuses consumer pins, never a new track's floor: the two bound
/// different things.
#[test]
fn a_new_tracks_floor_is_admitted_while_pins_fill_the_budget() {
	let pool = kept_pool(Some(2 * GROUP), FLOOR);
	let mut pinned = track_producer_pooled("pinned", pool.clone());
	for _ in 0..3 {
		finished_group(&mut pinned, 10_000);
	}
	let pin = pinned.consume().pin(0..2).expect("fits");
	assert!(pinned.consume().pin(..).is_none(), "the budget is full");

	let broadcast = session_broadcast(&pool, Some(1 << 30), origin::Link::Local);
	let mut fresh = Producer::new(broadcast, "fresh", Info::timed());
	paced(&mut fresh, &pool, 4);
	assert_eq!(fresh.state.read().floor_len(), 3);
	pool.resize(0);
	assert_eq!(cached(&fresh, 0..4), vec![0, 1, 2, 3], "the floor stays past pressure");
	assert_eq!(cached(&pinned, 0..3), vec![0, 1, 2]);
	drop(pin);
}

/// Floors with no live-edge budget over them are kept only while everything pressure
/// always spares fits the target beside them: past that its floors are evicted like any
/// other group, and its live edges stay.
#[test]
fn an_unbudgeted_sessions_floors_go_once_they_no_longer_fit() {
	let pool = kept_pool(None, FLOOR);
	let broadcast = session_broadcast(&pool, None, origin::Link::Local);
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
	let pool = kept_pool(None, FLOOR);
	let broadcast = session_broadcast(&pool, Some(LIMIT), origin::Link::Local);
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
	// Read one at a time: a temporary guard lives to the end of its statement.
	let low_floors = low.state.read().floor_len();
	let floors = low_floors + high.state.read().floor_len();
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

/// A track that ends gives up its floor, so it stops billing its session's budget even while
/// readers keep its groups.
#[test]
fn an_ended_track_gives_up_its_floor() {
	let pool = kept_pool(None, FLOOR);
	let broadcast = session_broadcast(&pool, Some(1 << 30), origin::Link::Local);
	let mut producer = Producer::new(broadcast.clone(), "video", Info::timed());
	paced(&mut producer, &pool, 4);
	let consumer = producer.consume();
	assert_eq!(producer.state.read().floor_len(), 3);
	assert!(broadcast.edges.used() >= 3 * GROUP);

	drop(producer);
	assert_eq!(broadcast.edges.used(), 0, "the floor went with the track");
	drop(consumer);
}

/// Old pinned groups stay out of the pool's access mean, so they never drag it below every
/// group pressure may take: a shrink still evicts the fresher unpinned groups around them.
#[test]
fn old_pins_never_stall_a_shrink() {
	let pool = kept_pool(None, Duration::ZERO);
	let mut old = track_producer_pooled("old", pool.clone());
	for _ in 0..5 {
		finished_group(&mut old, 10_000);
	}
	let pin = old.consume().pin(..4).expect("an unbounded budget fits it");
	pool.step(Duration::from_secs(10));

	let mut fresh = track_producer_pooled("fresh", pool.clone());
	paced(&mut fresh, &pool, 4);
	pool.resize(0);
	assert_eq!(
		cached(&fresh, 0..4),
		vec![3],
		"the old pins left the fresh groups evictable"
	);
	assert_eq!(cached(&old, 0..5), (0..5).collect::<Vec<_>>(), "the pins and edge stay");
	drop(pin);
}

/// A pin spends the pin budget whatever else keeps its groups: one over the live edge or a
/// floor counts like any other, so the budget cannot be bypassed and later exceeded once
/// those groups leave the edge or the floor.
#[test]
fn a_pin_over_a_live_edge_or_floor_spends_the_budget() {
	let pool = kept_pool(Some(GROUP + GROUP / 2), FLOOR);
	let broadcast = session_broadcast(&pool, Some(1 << 30), origin::Link::Local);
	let mut producer = Producer::new(broadcast, "video", Info::timed());
	paced(&mut producer, &pool, 4);
	assert_eq!(producer.state.read().floor_len(), 3);
	let consumer = producer.consume();

	let edge = consumer.pin(3..4).expect("one group fits");
	assert!(pool.pins() >= GROUP, "the live edge's pin counts: {}", pool.pins());
	assert!(consumer.pin(2..3).is_none(), "a second group is past the budget");
	drop(edge);
	assert_eq!(pool.pins(), 0);

	let floored = consumer.pin(2..3).expect("room once the edge's pin dropped");
	assert!(pool.pins() >= GROUP, "the floored group's pin counts: {}", pool.pins());
	assert!(consumer.pin(3..4).is_none(), "the live edge is past the budget now");
	drop(floored);
	assert_eq!(pool.pins(), 0);
}

/// A track that ends gives up its pins as it does its floor: their drop finds the track
/// closed, so nothing else would release them.
#[test]
fn an_ended_track_gives_up_its_pins() {
	let pool = kept_pool(None, Duration::ZERO);
	let mut producer = track_producer_pooled("video", pool.clone());
	for _ in 0..4 {
		finished_group(&mut producer, 10_000);
	}
	let consumer = producer.consume();
	let pin = consumer.pin(0..2).expect("an unbounded budget fits it");
	assert!(pool.pins() >= 2 * GROUP);

	drop(producer);
	assert_eq!(pool.pins(), 0, "the pins went with the track");
	assert!(consumer.pin(0..2).is_none(), "an ended track takes no pin");
	drop(pin);
	assert_eq!(pool.pins(), 0);
}

/// A consumer's pin keeps a growing live edge whole under write pressure, as it does any
/// group: the debt its frames take on, paid as the next group arrives, sheds none of them.
#[test]
#[cfg(feature = "async")]
fn a_pinned_growing_live_edge_keeps_its_frames() {
	let pool = cache::Pool::new(cache::Config::default().with_capacity(10 * GROUP));
	let mut other = track_producer_pooled("other", pool.clone());
	for _ in 0..12 {
		finished_group(&mut other, 10_000);
	}
	assert!(pool.used() >= 9 * GROUP, "the other track fills the pool");

	let producer = track_producer_pooled("video", pool.clone());
	let mut group = producer.append_next().unwrap();
	let frame = || Frame::new(Timestamp::ZERO, bytes::Bytes::from(vec![0u8; 10_000]));
	group.write_frame(frame()).unwrap();
	let pin = producer.consume().pin(..).expect("an unbounded budget fits it");
	for _ in 0..3 {
		group.write_frame(frame()).unwrap();
	}
	// The next group pays the debt those frames took on before the edge moves past them.
	let next = producer.append_next().unwrap();

	let mut edge = producer.consume().peek_group(0).expect("the live edge stays");
	for _ in 0..4 {
		assert!(
			matches!(edge.read_frame().now_or_never(), Some(Ok(Some(_)))),
			"the pinned live edge kept every frame"
		);
	}
	drop((pin, group, next));
}

/// The first slot is already pinned. Its payload must count on commit, before any
/// further write or reader movement gives the window another chance to sample it.
#[test]
fn unread_window_first_frame() {
	for payload in [b"".as_slice(), b"payload"] {
		for mode in 0..3 {
			let (producer, pool) = pooled_producer(1 << 20);
			let _requests = producer.requests().partial_groups();
			let mut live = producer.append_next().unwrap();
			let _reader = live.consume();
			let fixed = pool.pinned();
			let timestamp = live.key_time();
			match mode {
				0 => live.write_frame(Frame::new(timestamp, payload)).unwrap(),
				1 => live.write_batch(&[Frame::new(timestamp, payload)]).unwrap(),
				_ => {
					let mut frame = live
						.create_frame(frame::Info {
							timestamp,
							size: payload.len() as u64,
						})
						.unwrap();
					frame.write_deferred(payload).unwrap();
					live = frame.finish().unwrap();
				}
			}
			assert_eq!(pool.pinned(), fixed + payload.len() as u64, "mode {mode}");
			drop(live);
		}
	}
}

/// A conservative slot cost must not crowd out a fill beside a live edge of tiny frames.
#[test]
fn unread_window_leaves_room_for_a_fitting_fill() {
	let (mut producer, pool) = pooled_producer(4 << 20);
	let requests = producer.requests().partial_groups();
	let mut subscriber = producer.subscribe(replay().ordered(Order::Descending));
	producer.start_at(10).unwrap();
	let mut live = producer.create_empty(group::Info { start: 10 }).unwrap();
	for _ in 0..4_096 {
		live.write_frame(Frame::new(live.key_time(), b"x".as_slice())).unwrap();
	}
	// Joining samples even the last partial batch.
	let _reader = live.consume();
	assert!(pool.pinned() <= pool.used());
	drain_groups(&mut subscriber);
	let Poll::Ready(Ok(Some(fill))) = requests.poll_requested_fill(&kio::Waiter::noop()) else {
		panic!("below the start is a miss");
	};
	assert!(fill.next_run().is_some_and(|run| run.contains(&9)));
	write_group(&producer, 9);
	assert!(producer.state.read().cache_state().fill_holds.holds(9));
	let size = pool.held();
	assert!(size > 0);
	pool.resize(pool.used());
	producer.modify().unwrap().evict_for_debt(9);
	assert!(pool.hold_room(size));
	assert!(fill.unfit().is_empty());
}

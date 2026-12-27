//! Ageing cached groups out by wall clock and media time.

use super::*;

#[test]
fn evict_expired_groups() {
	let producer = track_producer("test", Info::timed());

	// Create 3 groups at time 0.
	producer.append_next().unwrap().finish().unwrap(); // seq 0
	producer.append_next().unwrap().finish().unwrap(); // seq 1
	producer.append_next().unwrap().finish().unwrap(); // seq 2

	{
		let state = producer.state.read();
		assert_eq!(live_groups(&state), 3);
		assert_eq!(first_arrival(&state), 0);
	}

	// Advance time past the pool's LRU window.
	elapse(&producer, cache::DEFAULT_EXPIRY + Duration::from_secs(1));

	// Append a new group to trigger eviction.
	producer.append_next().unwrap().finish().unwrap(); // seq 3

	// Groups 0, 1, 2 are expired but seq 3 (the live edge) is kept. Their arrival
	// entries no longer resolve, so the leading ones are trimmed and the queue now
	// starts at seq 3's position.
	{
		let state = producer.state.read();
		assert_eq!(live_groups(&state), 1);
		assert_eq!(first_live_key(&state), 3);
		assert_eq!(first_arrival(&state), 3);
		assert!(!state.data.lookup.contains_key(&0));
		assert!(!state.data.lookup.contains_key(&1));
		assert!(!state.data.lookup.contains_key(&2));
		assert!(state.data.lookup.contains_key(&3));
	}
}

/// A group whose frames outlive the pool's LRU window is aged out when the next group starts, but
/// a subscriber that already drained it must still see the clean end of group. Otherwise a
/// track with long groups (a per-minute rollup, say) fails its readers at every boundary.
#[kio::test]
#[cfg(feature = "async")]
async fn aging_out_a_finished_group_keeps_the_clean_end() {
	let producer = track_producer("test", Info::timed());
	let mut group = producer.create_empty(group::Info { start: 0 }).unwrap();
	let mut consumer = group.consume();

	group
		.write_frame(Frame::new(Timestamp::from_millis(0).unwrap(), b"hello".as_slice()))
		.unwrap();
	assert_eq!(consumer.next_frame().await.unwrap().unwrap().size, 5);

	// The group stays open well past the LRU window, then the next period starts.
	elapse(&producer, cache::DEFAULT_EXPIRY * 2);
	group.finish().unwrap();
	let _next = producer.create_empty(group::Info { start: 1 }).unwrap();

	assert!(consumer.next_frame().await.unwrap().is_none());
}

/// An actively-read group is not expired out from under its reader: every frame
/// read restarts the retention clock. A group nobody reads still ages out on
/// schedule, so reclamation stays intact.
#[kio::test]
#[cfg(feature = "async")]
async fn active_reader_survives_expiry() {
	let producer = track_producer("test", Info::timed());
	let mut subscriber = producer.subscribe(None);

	// A finished group with one frame per step of the read loop below.
	let mut group = producer.create_empty(0u64.into()).unwrap();
	for _ in 0..10 {
		group
			.write_frame(Frame::new(group.key_time(), b"x".as_slice()))
			.unwrap();
	}
	group.finish().unwrap();
	let mut reading = subscriber.assert_group();

	// A sibling written at the same time that nobody ever reads.
	producer.create_empty(1u64.into()).unwrap().finish().unwrap();

	// Each step stays well inside the retention window, but the whole read
	// spans several windows. New groups keep the expiry scan running.
	for seq in 2..12u64 {
		elapse(&producer, cache::DEFAULT_EXPIRY / 2);
		let frame = reading.next_frame().await;
		assert!(
			matches!(frame, Ok(Some(_))),
			"an actively-read group must not expire mid-read (step {seq})"
		);
		producer.create_empty(seq.into()).unwrap().finish().unwrap();
	}

	let state = producer.state.read();
	assert!(state.data.lookup.contains_key(&0), "the read group survived");
	assert!(!state.data.lookup.contains_key(&1), "the unread group still expired");
}

/// Whole-frame reads served from the prefetch batch must also keep the group
/// alive: the batch is filled (and stamped) once per `Prefetch::CAP` frames,
/// which bounds frames, not elapsed time, so a slow `read_frame` reader has to
/// re-stamp on a time bound between refills.
#[kio::test]
#[cfg(feature = "async")]
async fn slow_prefetch_reader_survives_expiry() {
	let producer = track_producer("test", Info::timed());
	let mut subscriber = producer.subscribe(None);

	let mut group = producer.create_empty(0u64.into()).unwrap();
	for _ in 0..20 {
		group
			.write_frame(Frame::new(group.key_time(), b"x".as_slice()))
			.unwrap();
	}
	group.finish().unwrap();
	let mut reading = subscriber.assert_group();

	// One whole-frame read per half-window: most are served straight from the
	// prefetch without locking. New groups keep the expiry scan running.
	for seq in 1..20u64 {
		elapse(&producer, cache::DEFAULT_EXPIRY / 2);
		let frame = reading.read_frame().await;
		assert!(
			matches!(frame, Ok(Some(_))),
			"a slow prefetch reader must not expire mid-read (step {seq})"
		);
		producer.create_empty(seq.into()).unwrap().finish().unwrap();
	}
}

/// Receiving a group is itself a cache access: a subscriber that takes
/// delivery just before the group would age out still gets to read it a full
/// window later.
#[kio::test]
#[cfg(feature = "async")]
async fn delivery_restarts_the_expiry_clock() {
	let producer = track_producer("test", Info::timed());
	let mut subscriber = producer.subscribe(replay().ordered(Order::Ascending));

	let mut group = producer.create_empty(0u64.into()).unwrap();
	group
		.write_frame(Frame::new(group.key_time(), b"x".as_slice()))
		.unwrap();
	group.finish().unwrap();
	// A second group so seq 0 leaves the protected live edge.
	producer.create_empty(1u64.into()).unwrap().finish().unwrap();

	// Deliver just inside the window: the delivery stamps the group.
	elapse(&producer, cache::DEFAULT_EXPIRY - Duration::from_secs(1));
	let mut reading = subscriber.assert_group();

	// Almost another full window passes: far beyond the write, inside the
	// delivery stamp. The new group runs the expiry scan.
	elapse(&producer, cache::DEFAULT_EXPIRY - Duration::from_secs(1));
	producer.create_empty(2u64.into()).unwrap().finish().unwrap();

	let frame = reading.read_frame().await.unwrap();
	assert!(frame.is_some(), "a just-delivered group must not expire unread");
}

/// Streaming chunks into an in-flight frame is a write access: a straggler
/// group (behind the live edge) trickling a large frame across several
/// retention windows must not be expired mid-write.
#[test]
fn streaming_frame_writes_keep_the_group_alive() {
	let producer = track_producer("test", Info::timed());
	let straggler = producer.create_empty(0u64.into()).unwrap();
	// The live edge moves on, so the straggler is demoted and expirable.
	producer.create_empty(1u64.into()).unwrap().finish().unwrap();

	let mut frame = straggler
		.create_frame(frame::Info {
			size: 10,
			timestamp: Timestamp::ZERO,
		})
		.unwrap();
	// One chunk per half-window; the whole frame spans several windows. New
	// groups keep the expiry scan running.
	for seq in 2..12u64 {
		elapse(&producer, cache::DEFAULT_EXPIRY / 2);
		frame.write(bytes::Bytes::from_static(b"x")).unwrap();
		producer.create_empty(seq.into()).unwrap().finish().unwrap();
	}
	let straggler = frame.finish().unwrap();
	straggler.finish().unwrap();

	let state = producer.state.read();
	assert!(
		state.data.lookup.contains_key(&0),
		"a group streaming a frame survives expiry"
	);
}

/// The wire ingest coalesces its chunk wakes to the poll boundary, so a payload
/// whose tail arrives all at once completes without a single `frame_notify`.
/// Committing is itself a write access: a group that just finished a frame must
/// not be expired by the next track write on its stale frame-open stamp.
#[test]
fn coalesced_frame_completion_keeps_the_group_alive() {
	let producer = track_producer("test", Info::timed());
	let straggler = producer.create_empty(0u64.into()).unwrap();
	// The live edge moves on, so the straggler is demoted and expirable.
	producer.create_empty(1u64.into()).unwrap().finish().unwrap();

	let mut frame = straggler
		.create_frame(frame::Info {
			size: 3,
			timestamp: Timestamp::ZERO,
		})
		.unwrap();

	// The sender stalls past the retention window, then the whole payload lands in
	// one poll turn: the loop never returns `Pending`, so `notify` is never reached
	// and `finish` is the only write the charge sees.
	elapse(&producer, cache::DEFAULT_EXPIRY + Duration::from_secs(1));
	frame.write_deferred(bytes::Bytes::from_static(b"abc")).unwrap();
	let straggler = frame.finish().unwrap();
	straggler.finish().unwrap();

	// A new group runs the expiry scan.
	producer.create_empty(2u64.into()).unwrap().finish().unwrap();

	let state = producer.state.read();
	assert!(
		state.data.lookup.contains_key(&0),
		"a group whose frame just completed must not expire"
	);
}

/// Re-offering a parked group (once the cap rises) is a delivery: it restarts
/// the expiry clock so the subscriber gets to read what it was just handed.
#[kio::test]
#[cfg(feature = "async")]
async fn parked_reoffer_restarts_the_expiry_clock() {
	let producer = track_producer("test", Info::timed());
	let mut subscriber = producer.subscribe(None);
	subscriber.set_range(..1);

	for seq in 0..2u64 {
		let mut group = producer.create_empty(seq.into()).unwrap();
		group
			.write_frame(Frame::new(group.key_time(), b"x".as_slice()))
			.unwrap();
		group.finish().unwrap();
	}

	// Group 0 is in range; group 1 is beyond the cap and parks.
	assert_eq!(subscriber.assert_group().start, 0);
	subscriber.assert_no_group();

	// Just inside the window, the cap rises and the re-offer stamps group 1.
	elapse(&producer, cache::DEFAULT_EXPIRY - Duration::from_secs(1));
	subscriber.set_range(..2);
	let mut reading = subscriber.assert_group();
	assert_eq!(reading.start, 1);

	// Almost another full window passes: far beyond the write, inside the
	// re-offer stamp. The new group runs the expiry scan.
	elapse(&producer, cache::DEFAULT_EXPIRY - Duration::from_secs(1));
	producer.create_empty(2u64.into()).unwrap().finish().unwrap();

	let frame = reading.read_frame().await.unwrap();
	assert!(frame.is_some(), "a just-re-offered group must not expire unread");
}

#[test]
fn evict_keeps_max_key() {
	let producer = track_producer("test", Info::timed());
	let _open = producer.append_next().unwrap(); // seq 0

	// Advance time past the LRU window.
	elapse(&producer, cache::DEFAULT_EXPIRY + Duration::from_secs(1));

	// Append another group; seq 0 is expired and evicted.
	let _open = producer.append_next().unwrap(); // seq 1

	{
		let state = producer.state.read();
		assert_eq!(live_groups(&state), 1);
		assert_eq!(first_live_key(&state), 1);
		assert_eq!(first_arrival(&state), 1);
	}
}

/// A publisher that jumps far ahead and then keeps publishing below it holds the
/// relay to what it caches: the protected high key never pins the dead entries
/// behind it, and a live reader past them never walks them again.
#[test]
fn a_far_ahead_key_pins_nothing_behind_it() {
	let producer = track_producer("test", Info::timed());
	let high = 1 << 40;
	// Read from the high key on: everything after lands below this reader's floor.
	let mut subscriber = producer.subscribe(Subscription::default()).with_range(high..);
	let waiter = kio::Waiter::noop();
	producer
		.create_empty(group::Info { start: high })
		.unwrap()
		.finish()
		.unwrap();
	let Poll::Ready(Ok(Some(group))) = subscriber.poll_recv_group(&waiter) else {
		panic!("the high group is handed out");
	};
	assert_eq!(group.start, high);

	let n = 4 * EVICT_SLACK as u64;
	for key in 0..n {
		elapse(&producer, cache::DEFAULT_EXPIRY + Duration::from_secs(1));
		producer
			.create_empty(group::Info { start: key })
			.unwrap()
			.finish()
			.unwrap();
		// Below the reader's floor: never handed out.
		assert!(subscriber.poll_recv_group(&waiter).is_pending());
	}

	let state = producer.state.read();
	assert!(state.data.lookup.contains_key(&high), "the live edge stays");
	assert!(
		state.data.arrival.len() <= 2 * state.data.lookup.len() + EVICT_SLACK,
		"{} arrival entries for {} cached groups",
		state.data.arrival.len(),
		state.data.lookup.len()
	);
	let Inner::Plain(cursor) = &subscriber.inner else {
		unreachable!()
	};
	assert_eq!(
		cursor.index, state.data.next_arrival,
		"the reader passed what it is never handed"
	);
}

#[test]
fn no_eviction_when_fresh() {
	let producer = track_producer("test", Info::timed());
	producer.append_next().unwrap().finish().unwrap(); // seq 0
	producer.append_next().unwrap().finish().unwrap(); // seq 1
	producer.append_next().unwrap().finish().unwrap(); // seq 2

	{
		let state = producer.state.read();
		assert_eq!(live_groups(&state), 3);
		assert_eq!(first_arrival(&state), 0);
	}
}

#[test]
fn consumer_skips_evicted_groups() {
	let producer = track_producer("test", Info::timed());
	producer.append_next().unwrap().finish().unwrap(); // seq 0

	let mut consumer = producer.subscribe(None);

	elapse(&producer, cache::DEFAULT_EXPIRY + Duration::from_secs(1));
	producer.append_next().unwrap().finish().unwrap(); // seq 1

	// Group 0 was evicted. Consumer should get group 1.
	let group = consumer.assert_group();
	assert_eq!(group.start, 1);
}

/// Mint a track under an origin whose pool has the given wall-clock LRU window.
fn track_producer_expiring(name: impl Into<Arc<str>>, expiry: impl Into<Option<Duration>>) -> Producer {
	track_producer_pooled(name, cache::Pool::new(cache::Config::default().with_expiry(expiry)))
}

/// The write path is not the only thing that runs expiry: a pool sweep reclaims a
/// track's idle groups even when the track never writes again, which is the only
/// bound on a publisher that stalls with a group still open.
#[test]
fn pool_sweep_expires_without_a_write() {
	let pool = cache::Pool::new(cache::Config::default().with_expiry(Duration::from_secs(1)));
	let producer = track_producer_pooled("test", pool.clone());
	let mut stalled = producer.append_next().unwrap(); // seq 0, left open
	stalled
		.write_frame(Frame::new(stalled.key_time(), b"x".as_slice()))
		.unwrap();
	let _open = producer.append_next().unwrap(); // seq 1, the live edge

	elapse(&producer, Duration::from_secs(2));
	pool.sweep();

	assert!(
		!producer.state.read().data.lookup.contains_key(&0),
		"the sweep reclaimed an idle open group with no write behind it"
	);
}

#[test]
fn cache_gc_dates_activity_before_expiring_it() {
	let pool = cache::Pool::new(cache::Config::default().with_expiry(Duration::from_secs(1)));
	let now = crate::model::clock::now();
	assert_eq!(
		pool.poll(now, &kio::Waiter::noop()),
		Some(now.saturating_add(Duration::from_millis(500)))
	);
	let producer = track_producer_pooled("test", pool.clone());
	let mut group = producer.append_next().unwrap();
	group
		.write_frame(Frame::new(group.key_time(), b"first".as_slice()))
		.unwrap();
	let _open = producer.append_next().unwrap();
	// Activity written while cleanup was idle gets the new supplied time.
	let later = now.saturating_add(Duration::from_secs(60));
	pool.poll(later, &kio::Waiter::noop());
	assert!(producer.state.read().data.lookup.contains_key(&0));
	pool.poll(later.saturating_add(Duration::from_secs(2)), &kio::Waiter::noop());
	assert!(!producer.state.read().data.lookup.contains_key(&0));
}

#[test]
fn cache_gc_reaches_old_entries_behind_a_fresh_front() {
	let expiry = Duration::from_secs(1);
	let pool = cache::Pool::new(cache::Config::default().with_expiry(expiry));
	let producer = track_producer_pooled("test", pool.clone());
	let now = crate::model::clock::now();
	let groups: Vec<_> = (0..EVICT_SCAN * 3).map(|_| producer.append_next().unwrap()).collect();
	let _open = producer.append_next().unwrap();
	pool.poll(now, &kio::Waiter::noop());
	// Keep more than a write scan's worth of leading entries fresh.
	for group in &groups[..EVICT_SCAN * 2] {
		group.handle().cache_refresh();
	}
	pool.poll(now.saturating_add(expiry * 2), &kio::Waiter::noop());
	let state = producer.state.read();
	for key in 0..EVICT_SCAN * 2 {
		assert!(state.data.lookup.contains_key(&(key as u64)), "fresh front survives");
	}
	for key in EVICT_SCAN * 2..EVICT_SCAN * 3 {
		assert!(!state.data.lookup.contains_key(&(key as u64)), "old tail is reclaimed");
	}
}

/// One sweep drains a whole idle backlog, not a rotating window of it: a quiet
/// track has no writes left to revisit the rest of the queue with, so a bounded
/// pass would leave the oldest groups parked for a backlog's length in windows.
#[test]
fn pool_sweep_drains_a_deep_backlog() {
	let pool = cache::Pool::new(cache::Config::default().with_expiry(Duration::from_secs(1)));
	let producer = track_producer_pooled("test", pool.clone());

	// Comfortably more than one write-driven scan window (EVICT_SCAN).
	let backlog = 4 * EVICT_SCAN;
	let mut _open = Vec::new();
	for _ in 0..backlog {
		let mut group = producer.append_next().unwrap();
		group
			.write_frame(Frame::new(group.key_time(), b"x".as_slice()))
			.unwrap();
		_open.push(group);
	}
	let _open = producer.append_next().unwrap(); // the live edge, always protected

	elapse(&producer, Duration::from_secs(2));
	pool.sweep();

	let state = producer.state.read();
	let stale = (0..backlog as u64)
		.filter(|seq| state.data.lookup.contains_key(seq))
		.count();
	assert_eq!(stale, 0, "one sweep reclaimed the whole idle backlog");
}

#[test]
fn pool_expiry_controls_eviction() {
	// A shorter LRU window on the pool evicts sooner than the default.
	let producer = track_producer_expiring("test", Duration::from_secs(1));
	let _open = producer.append_next().unwrap(); // seq 0

	// Past the pool's window but well within cache::DEFAULT_EXPIRY.
	elapse(&producer, Duration::from_secs(2));
	let _open = producer.append_next().unwrap(); // seq 1

	// Seq 0 is gone because the pool only keeps idle groups for 1s.
	let state = producer.state.read();
	assert_eq!(live_groups(&state), 1);
	assert_eq!(first_live_key(&state), 1);
}

#[test]
fn small_frame_write_expires_idle_siblings() {
	let producer = track_producer_expiring("test", Duration::from_secs(1));
	producer.append_next().unwrap().finish().unwrap(); // seq 0
	let mut live = producer.append_next().unwrap(); // seq 1

	elapse(&producer, Duration::from_secs(2));
	live.write_frame(Frame::new(live.key_time(), b"x".as_slice())).unwrap();

	let expired = !producer.state.read().data.lookup.contains_key(&0);
	assert!(expired, "a small frame write runs expiry");
}

#[test]
fn fresh_expiry_scan_does_not_wake_track_consumers() {
	use std::sync::atomic::{AtomicBool, Ordering};

	let producer = track_producer_expiring("test", cache::DEFAULT_EXPIRY);
	producer.append_next().unwrap().finish().unwrap();
	let mut live = producer.append_next().unwrap();
	let mut consumer = producer.subscribe(replay());
	assert_eq!(consumer.assert_group().start, 1);
	assert_eq!(consumer.assert_group().start, 0);

	let woken = Arc::new(AtomicBool::new(false));
	let waiter = kio::Waiter::new(futures_util::task::waker(Arc::new(FlagWake(woken.clone()))));
	assert!(consumer.poll_recv_group(&waiter).is_pending());

	// A frame write wakes the readers following the largest, and only them. The live group's
	// first frame is the head it already raised the largest to, so the second one advances it.
	let mut follower = producer.subscribe(replay());
	let noop = kio::Waiter::noop();
	assert_eq!(follower.poll_largest(&noop), Poll::Ready(Some(Position::group(1))));
	live.write_frame(Frame::new(live.key_time(), b"x".as_slice())).unwrap();
	let advanced = Arc::new(AtomicBool::new(false));
	let largest = kio::Waiter::new(futures_util::task::waker(Arc::new(FlagWake(advanced.clone()))));
	assert!(follower.poll_largest(&largest).is_pending());

	live.write_frame(Frame::new(live.key_time(), b"y".as_slice())).unwrap();
	assert!(
		!woken.load(Ordering::SeqCst),
		"a no-op expiry scan must not wake track consumers"
	);
	assert!(advanced.load(Ordering::SeqCst), "the frame advanced the largest");
}

#[test]
fn streaming_frame_write_expires_idle_siblings() {
	let producer = track_producer_expiring("test", Duration::from_secs(1));
	producer.append_next().unwrap().finish().unwrap(); // seq 0
	let live = producer.append_next().unwrap(); // seq 1
	let mut frame = live
		.create_frame(frame::Info {
			size: 1,
			timestamp: Timestamp::ZERO,
		})
		.unwrap();

	elapse(&producer, Duration::from_secs(2));
	frame.write(b"x".as_slice()).unwrap();

	let expired = !producer.state.read().data.lookup.contains_key(&0);
	assert!(expired, "a streamed chunk runs expiry");
}

/// A stalled track keeps its newest group and gives up the ones before it by the wall
/// clock: `max_age` measures how long ago each group's successor arrived as well as
/// media time, so a publisher that stops writing cannot pin its superseded groups.
#[test]
#[cfg(feature = "async")]
fn a_stalled_track_keeps_only_its_newest_group() {
	let mut producer = track_producer("test", Info::timed().with_max_age(Duration::from_secs(1)));
	for millis in [0, 10, 20] {
		append_at(&mut producer, millis);
	}
	assert_eq!(drain(&mut producer.subscribe(replay())), vec![2, 1, 0]);

	// Nothing is written again: media time stands still.
	elapse(&producer, Duration::from_secs(2));
	assert_eq!(
		drain(&mut producer.subscribe(replay())),
		vec![2],
		"the newest group is kept"
	);
	assert_eq!(
		live_groups(&producer.state.read()),
		3,
		"reclaiming the bytes is the pool's job"
	);
}

/// A peer whose timestamps barely advance never ages a group out on media time. The wall
/// clock still does.
#[test]
#[cfg(feature = "async")]
fn frozen_timestamps_still_age_out_by_wall_clock() {
	let mut producer = track_producer("test", Info::timed());
	let budget = Subscription::default().with_max(Duration::from_secs(1));
	append_frozen(&mut producer);
	elapse(&producer, Duration::from_millis(500));
	append_frozen(&mut producer);
	elapse(&producer, Duration::from_millis(800));
	append_frozen(&mut producer);

	// Group 0's successor arrived 800ms ago, group 1's just now.
	assert_eq!(drain(&mut producer.subscribe(budget.clone())), vec![2, 1, 0]);
	elapse(&producer, Duration::from_millis(200));
	assert_eq!(drain(&mut producer.subscribe(budget.clone())), vec![2, 1]);
	elapse(&producer, Duration::from_secs(1));
	assert_eq!(drain(&mut producer.subscribe(budget)), vec![2]);
}

/// Groups that arrive at once are judged by media time, which convicts them before the
/// wall clock can.
#[test]
#[cfg(feature = "async")]
fn a_startup_burst_ages_out_by_media_time() {
	let mut producer = track_producer("test", Info::timed());
	for second in 0..5 {
		append_at(&mut producer, second * 1000);
	}

	// Group N reaches N + 1 seconds against the 4s edge: groups 0 and 1 are 3s and 2s
	// behind, past 1.5s. Their successors arrived just now.
	let mut subscriber = producer.subscribe(Subscription::default().with_max(Duration::from_millis(1500)));
	assert_eq!(drain(&mut subscriber), vec![4, 3, 2]);
}

/// A read parked on a superseded group is released by the wall clock alone: nothing is
/// written after its successor arrives, so no write could wake it. That holds whether a
/// driver collected the pool before the read parked or only after.
#[kio::test]
#[cfg(feature = "async")]
async fn a_parked_read_wakes_at_its_wall_deadline() {
	for (info, primed) in [Info::default().with_max_age(None), Info::timed()]
		.into_iter()
		.flat_map(|info| [(info.clone(), true), (info, false)])
	{
		let producer = track_producer("test", info.clone());
		// The first group, at key 0.
		let at = info.timescale.map_or(Timestamp::unscaled(0), |_| Timestamp::ZERO);
		if primed {
			elapse(&producer, Duration::ZERO);
		}
		let mut subscriber = producer.subscribe(Subscription::default().with_max(Duration::from_secs(1)));
		let mut held = producer.append_next().unwrap();
		held.write_frame(Frame::new(at, bytes::Bytes::from_static(b"x")))
			.unwrap();
		let mut reading = subscriber.assert_group();
		assert!(reading.read_frame().now_or_never().unwrap().unwrap().is_some());

		// The successor never presents a frame, so media time never bounds the held group.
		let _successor = producer.append_next().unwrap();
		let woken = Arc::new(std::sync::atomic::AtomicBool::new(false));
		let waiter = kio::Waiter::new(futures_util::task::waker(Arc::new(FlagWake(woken.clone()))));
		assert!(reading.poll_read_frame(&waiter).is_pending());
		if !primed {
			elapse(&producer, Duration::ZERO);
			assert!(
				woken.swap(false, Ordering::SeqCst),
				"{info:?}: the first collection never woke the read"
			);
			assert!(reading.poll_read_frame(&waiter).is_pending());
		}

		elapse(&producer, Duration::from_millis(900));
		assert!(
			!woken.load(Ordering::SeqCst),
			"{info:?} primed={primed}: woken before the deadline"
		);
		elapse(&producer, Duration::from_millis(100));
		assert!(
			woken.load(Ordering::SeqCst),
			"{info:?} primed={primed}: the wall deadline never fired"
		);
		let result = reading.poll_read_frame(&waiter);
		assert!(
			matches!(result, Poll::Ready(Err(Error::Stream(StreamError::Old)))),
			"{info:?}: {result:?}"
		);
	}
}

/// The next group in range passes over the starts the publisher declared skipped,
/// whether by appending past them or outright, and those given up for good, so a reader
/// waiting on each group in key need not wait for them.
#[test]
fn the_next_group_in_range_passes_over_skips() {
	let producer = track_producer("test", Info::default().with_max_age(None));
	let subscriber = producer.subscribe(Subscription::default());
	producer.append_empty(Timestamp::unscaled(0)).unwrap().finish().unwrap();
	assert_eq!(subscriber.next_in_range(1), Some(1), "nothing skipped yet");
	assert!(!subscriber.is_skipped(1..2));
	producer
		.append_empty(Timestamp::unscaled(10))
		.unwrap()
		.finish()
		.unwrap();
	assert_eq!(subscriber.next_in_range(1), Some(10));
	assert_eq!(subscriber.next_in_range(11), Some(11));
	assert!(subscriber.is_skipped(1..10));
	assert!(!subscriber.is_skipped(0..10), "group 0 is held");
	assert!(!subscriber.is_skipped(1..11), "group 10 is held");
	assert!(subscriber.is_skipped(5..5), "an empty range");
	producer.skip_groups(11..20);
	assert_eq!(subscriber.next_in_range(11), Some(20));
	assert!(subscriber.is_skipped(11..20));
	assert!(!subscriber.is_skipped(11..21));

	// A drop for good is passed over too, as a wire before lite-07 forwards a skip, but
	// it was produced, so it is no skip.
	producer.drop_groups(20..30);
	assert_eq!(subscriber.next_in_range(20), Some(30));
	assert!(!subscriber.is_skipped(20..30));
}

#[kio::test]
#[cfg(feature = "async")]
async fn the_latest_whole_group_never_ages() {
	let producer = track_producer("test", Info::timed().with_max_age(Duration::ZERO));
	elapse(&producer, Duration::ZERO);
	let mut group = producer.append_empty(Timestamp::ZERO).unwrap();
	group
		.write_frame(Frame::new(Timestamp::ZERO, bytes::Bytes::from_static(b"x")))
		.unwrap();
	group.finish_at(40).unwrap();

	elapse(&producer, Duration::from_secs(1));
	let consumer = producer.consume();
	consumer.fetch_group(0, None).await.unwrap();
	let _next = producer.append_empty(Timestamp::from_millis(50).unwrap()).unwrap();
	assert!(matches!(
		consumer.fetch_group(0, None).await,
		Err(Error::Stream(StreamError::Old))
	));
}

#[test]
#[cfg(feature = "async")]
fn media_expiry_reaches_past_an_empty_group() {
	let mut producer = track_producer("test", Info::timed());
	let _open = producer.append_next().unwrap();
	producer.append_next().unwrap().finish().unwrap();
	append_at(&mut producer, 1000);
	append_at(&mut producer, 2000);
	let mut reader = producer.subscribe(Subscription::default().with_max(Duration::from_secs(1)));
	assert_eq!(drain(&mut reader), [3, 2]);
}

/// A successor whose header landed but whose first frame never does still starts the
/// wall clock, so a relay ages the group before it as the origin does.
#[kio::test]
#[cfg(feature = "async")]
async fn a_frameless_successor_ages_its_predecessor() {
	for info in [Info::default().with_max_age(None), Info::timed()] {
		let producer = track_producer("test", info.clone());
		// The first group, at key 0.
		let at = info.timescale.map_or(Timestamp::unscaled(0), |_| Timestamp::ZERO);
		elapse(&producer, Duration::ZERO);
		let mut subscriber = producer.subscribe(Subscription::default().with_max(Duration::from_secs(1)));
		let mut held = producer.append_next().unwrap();
		held.write_frame(Frame::new(at, bytes::Bytes::from_static(b"x")))
			.unwrap();
		let mut reading = subscriber.assert_group();
		assert!(reading.read_frame().now_or_never().unwrap().unwrap().is_some());

		let woken = Arc::new(std::sync::atomic::AtomicBool::new(false));
		let waiter = kio::Waiter::new(futures_util::task::waker(Arc::new(FlagWake(woken.clone()))));
		assert!(reading.poll_read_frame(&waiter).is_pending());
		let _successor = producer.create_empty(group::Info { start: 1 }).unwrap();
		assert!(
			woken.swap(false, Ordering::SeqCst),
			"{info:?}: the header never woke the read"
		);
		assert!(reading.poll_read_frame(&waiter).is_pending());

		elapse(&producer, Duration::from_millis(900));
		assert!(!woken.load(Ordering::SeqCst), "{info:?}: woken before the deadline");
		elapse(&producer, Duration::from_millis(100));
		assert!(woken.load(Ordering::SeqCst), "{info:?}: the wall deadline never fired");
		let result = reading.poll_read_frame(&waiter);
		assert!(
			matches!(result, Poll::Ready(Err(Error::Stream(StreamError::Old)))),
			"{info:?}: {result:?}"
		);
	}
}

/// A publisher waiting for FIN acknowledgement still needs to arm its wall deadline
/// when the first successor arrives, even if the cache already shed the sent group.
#[test]
fn a_successor_wakes_an_evicted_group() {
	let budget = Duration::from_secs(1);
	let mut producer = track_producer_aged(budget);
	elapse(&producer, budget);
	let mut subscriber = producer.subscribe(Subscription::default().with_max(budget));
	let key = append_frozen(&mut producer);
	let mut held = subscriber.assert_group();
	let (woken, waiter) = Flag::waiter();
	assert!(matches!(held.poll_read_frame(&waiter), Poll::Ready(Ok(Some(_)))));
	assert!(matches!(held.poll_read_frame(&waiter), Poll::Ready(Ok(None))));
	evict(&producer, key);
	assert!(!held.poll_expired(&waiter));
	assert!(!woken.take());

	append_frozen(&mut producer);
	assert!(woken.take(), "the successor starts the expiry clock");
	assert!(!held.poll_expired(&waiter));
	elapse(&producer, budget);
	assert!(woken.take(), "the deadline wakes the publisher");
	assert!(held.poll_expired(&waiter));
}

/// A handed-out group stays judgeable after the cache evicts it, and its successor too:
/// under a budget past the cache window, a stream still waiting on it (a FIN never
/// acknowledged) is convicted once its successor's arrival plus the budget passes, not
/// by whichever newer group the cache still holds. The newest group never is. A
/// subscribed group and a fetched one are judged alike.
#[test]
fn an_evicted_group_is_judged_by_its_evicted_successor() {
	let budget = cache::DEFAULT_EXPIRY * 2;
	// The publisher keeps a group as long, which is all that bounds the fetch.
	let mut producer = track_producer_aged(budget);
	let mut subscriber = producer.subscribe(Subscription::default().with_max(budget));
	let waiter = kio::Waiter::noop();
	let expired = |held: &mut [group::Consumer; 2]| held.each_mut().map(|group| group.poll_expired(&waiter));

	// Frozen timestamps, so the wall clock alone convicts.
	append_frozen(&mut producer);
	let fetch = group::Fetch::default();
	let mut held = [
		subscriber.assert_group(),
		producer
			.consume()
			.fetch_group(0, fetch)
			.now_or_never()
			.unwrap()
			.unwrap(),
	];
	for group in &mut held {
		assert!(matches!(group.poll_read_frame(&waiter), Poll::Ready(Ok(Some(_)))));
		assert!(matches!(group.poll_read_frame(&waiter), Poll::Ready(Ok(None))));
	}
	assert_eq!(expired(&mut held), [false; 2], "the newest group");

	elapse(&producer, Duration::from_secs(1));
	let mut last = append_frozen(&mut producer); // the successor
	assert_eq!(expired(&mut held), [false; 2]);

	// The track runs on, a group a second, until a second short of the deadline.
	for _ in 0..budget.as_secs() - 1 {
		elapse(&producer, Duration::from_secs(1));
		last = append_frozen(&mut producer);
	}
	producer.broadcast.pool.sweep();
	let state = producer.state.read();
	assert!(
		!state.data.lookup.contains_key(&0) && !state.data.lookup.contains_key(&1),
		"both evicted"
	);
	drop(state);
	assert_eq!(expired(&mut held), [false; 2], "early");

	elapse(&producer, Duration::from_secs(1));
	assert_eq!(expired(&mut held), [true; 2], "the successor arrived a budget ago");

	// The newest group outlives any budget.
	let mut newest = subscriber.assert_group();
	while newest.start < last {
		newest = subscriber.assert_group();
	}
	elapse(&producer, budget * 2);
	assert!(!newest.poll_expired(&waiter), "the newest group");
}

/// A recorded successor that failed hands the clock on to the next live group even once
/// the cache reclaimed it before the reader looked again, rather than convicting by the
/// failed one's arrival. A subscribed group and a fetched one are judged alike.
#[test]
fn a_reclaimed_failed_successor_hands_the_clock_on() {
	let budget = cache::DEFAULT_EXPIRY * 2;
	// The publisher keeps a group as long, which is all that bounds the fetch.
	let mut producer = track_producer_aged(budget);
	let mut subscriber = producer.subscribe(Subscription::default().with_max(budget));
	let waiter = kio::Waiter::noop();
	let expired = |held: &mut [group::Consumer; 2]| held.each_mut().map(|group| group.poll_expired(&waiter));

	append_frozen(&mut producer);
	let fetch = group::Fetch::default();
	let mut held = [
		subscriber.assert_group(),
		producer
			.consume()
			.fetch_group(0, fetch)
			.now_or_never()
			.unwrap()
			.unwrap(),
	];
	for group in &mut held {
		assert!(matches!(group.poll_read_frame(&waiter), Poll::Ready(Ok(Some(_)))));
		assert!(matches!(group.poll_read_frame(&waiter), Poll::Ready(Ok(None))));
	}

	let failed = producer.append_next().unwrap();
	assert_eq!(expired(&mut held), [false; 2], "the successor is recorded");
	failed.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
	let replacement = Duration::from_secs(10);
	elapse(&producer, replacement);
	append_frozen(&mut producer);
	producer.broadcast.pool.sweep();
	assert!(!producer.state.read().data.lookup.contains_key(&1), "reclaimed");

	elapse(&producer, budget - replacement);
	assert_eq!(
		expired(&mut held),
		[false; 2],
		"the failed successor arrived a budget ago"
	);

	elapse(&producer, replacement);
	assert_eq!(expired(&mut held), [true; 2], "the next live one arrived a budget ago");
}

/// On an ended track the cache expires idle groups in place rather than reclaiming them,
/// so the reads skip them like any aborted group. A recorded successor that aged out that
/// way still convicts the group before it once it arrived a budget ago.
#[test]
fn an_ended_track_judges_by_its_expired_successor() {
	let pool = cache::Pool::new(cache::Config::default().with_expiry(cache::DEFAULT_EXPIRY));
	let mut producer = track_producer_pooled("test", pool.clone());
	let budget = cache::DEFAULT_EXPIRY * 2;
	let mut subscriber = producer.subscribe(Subscription::default().with_max(budget));
	let waiter = kio::Waiter::noop();

	append_frozen(&mut producer);
	let mut held = subscriber.assert_group();
	assert!(matches!(held.poll_read_frame(&waiter), Poll::Ready(Ok(Some(_)))));
	assert!(matches!(held.poll_read_frame(&waiter), Poll::Ready(Ok(None))));

	pool.step(Duration::from_secs(1));
	append_frozen(&mut producer); // the successor
	assert!(!held.poll_expired(&waiter), "the successor is recorded");
	let mut unread = subscriber.assert_group();
	let state = producer.state.downgrade();
	let producer = producer.finish().unwrap();
	drop(producer);

	// The first sweep dates the groups idle, the second expires them.
	let idle = cache::DEFAULT_EXPIRY + Duration::from_secs(1);
	pool.sweep();
	pool.step(idle);
	pool.sweep();
	assert_eq!(
		state.read(|state| state.data.lookup.get(&1).is_some_and(Slot::is_aborted)),
		Some(true),
		"expired in place"
	);
	assert!(matches!(
		unread.poll_read_frame(&waiter),
		Poll::Ready(Err(Error::Stream(StreamError::Evicted)))
	));
	assert!(!held.poll_expired(&waiter), "early");

	pool.step(budget - idle);
	assert!(held.poll_expired(&waiter), "the successor arrived a budget ago");
}

/// A successor an ended track's sweep expired in place before any reader judged the group
/// below it still bounds that group, as an evicted one does: the cache letting it go does
/// not keep the group before it fresh.
#[test]
fn an_ended_track_judges_by_a_successor_it_expired_in_place() {
	let pool = cache::Pool::new(cache::Config::default().with_expiry(cache::DEFAULT_EXPIRY));
	let mut producer = track_producer_pooled("test", pool.clone());
	let budget = cache::DEFAULT_EXPIRY * 2;
	let waiter = kio::Waiter::noop();

	append_frozen(&mut producer);
	pool.step(Duration::from_secs(1));
	append_frozen(&mut producer); // the successor
	let state = producer.state.downgrade();
	let mut subscriber = producer.subscribe(Subscription::default().with_max(budget).ordered(Order::Ascending));
	let producer = producer.finish().unwrap();
	drop(producer);

	// Reading group 0 keeps it cached past the successor's idle window.
	pool.sweep();
	pool.step(cache::DEFAULT_EXPIRY / 2);
	let mut held = subscriber.assert_group();
	assert_eq!(held.start, 0);
	assert!(matches!(held.poll_read_frame(&waiter), Poll::Ready(Ok(Some(_)))));
	pool.sweep();
	pool.step(cache::DEFAULT_EXPIRY / 2 + Duration::from_secs(2));
	pool.sweep();
	assert_eq!(
		state.read(|state| [0, 1].map(|key| state.data.lookup.get(&key).is_some_and(Slot::is_aborted))),
		Some([false, true]),
		"only the successor expired in place"
	);
	assert!(!held.poll_expired(&waiter), "early");

	pool.step(budget - cache::DEFAULT_EXPIRY);
	assert!(held.poll_expired(&waiter), "the successor arrived a budget ago");
}

/// Empty groups are handed out like any other and retired by the wall clock like an
/// untimed one, whether they finished without a frame or are still open with none. A
/// publisher flooding a run of them cannot pin the group before the run either.
#[test]
#[cfg(feature = "async")]
fn a_run_of_empty_groups_ages_out_by_wall_clock() {
	const RUN: u64 = 1000;
	let mut producer = track_producer("test", Info::timed());
	let budget = session().with_max(Duration::from_secs(1));
	let mut subscriber = producer.subscribe(budget.clone());
	append_at(&mut producer, 0);
	let mut open = Vec::new();
	for key in 1..=RUN {
		let group = producer.append_next().unwrap();
		match key % 2 {
			0 => {
				group.finish().unwrap();
			}
			_ => open.push(group),
		}
	}
	append_at(&mut producer, 10);
	assert_eq!(drain(&mut producer.subscribe(budget.clone())).len() as u64, RUN + 2);

	elapse(&producer, Duration::from_secs(1));
	assert_eq!(drain(&mut subscriber), vec![RUN + 1], "the whole run is retired");
	assert_eq!(drain(&mut producer.subscribe(budget)), vec![RUN + 1]);
}

/// Disabling the pool's expiry keeps idle groups until byte pressure reclaims them.
#[test]
fn disabled_pool_expiry_never_reclaims() {
	let producer = track_producer_expiring("test", None);
	producer.append_next().unwrap().finish().unwrap(); // seq 0

	elapse(&producer, Duration::from_secs(3600));
	producer.append_next().unwrap().finish().unwrap(); // seq 1

	let state = producer.state.read();
	assert_eq!(live_groups(&state), 2);
}

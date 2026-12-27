use super::*;

fn charge(pool: &Pool) -> Charge {
	// No track behind the account: nothing here settles debt, it just accounts.
	Track::new(pool.clone(), Default::default(), Default::default(), kio::Weak::new()).charge()
}

fn bounded(capacity: u64) -> Pool {
	let config = Config::default().with_capacity(capacity).with_expiry(DEFAULT_EXPIRY);
	Pool::new(config)
}

/// Only evictable bytes still owned by the group can fund a flight, even when
/// other pins already exceed the pool capacity.
#[test]
fn flight_room_follows_cold_ownership() {
	let pool = bounded(1);
	let mut group = charge(&pool);
	let track = group.account().unwrap().clone();
	let mut pin = track.charge();
	pin.mark(Mark::Pinned, true);
	assert!(pool.pinned() > 1);
	let batch = WRITE_CHARGE_THRESHOLD;
	group.demote();
	group.add(4 * batch);
	assert_eq!(track.flight_window(batch), batch);
	group.mark(Mark::Pinned, true);
	assert_eq!(track.flight_window(batch), 0);
	group.mark(Mark::Pinned, false);
	let _shared = group.transfer(2 * batch);
	group.sub(batch);
	assert_eq!(track.flight_window(batch), 0);
	group.add(4 * batch);
	assert_eq!(track.flight_window(batch), batch);
	group.clear();
	assert_eq!(track.flight_window(batch), 0);
}

/// Reuse transfers existing heap, concurrent users allocate separately, and a finished
/// encoder parks in the pool, not its track, so another track's group reuses it.
#[test]
fn encoder_spare_transfers_its_charge_without_write_debt() {
	let pool = Pool::unbounded();
	let track = charge(&pool);
	let first = track.extra();
	let second = track.extra();
	let account = track.track.as_ref().unwrap();
	account.take_written();
	let encoder = first.take_encoder();
	let concurrent = second.take_encoder();
	assert_eq!(pool.used(), ENTRY_OVERHEAD + 2 * flate::ENCODER_HEAP);
	assert_eq!(account.take_written(), 2 * flate::ENCODER_HEAP);

	first.park_encoder(encoder);
	assert_eq!(first.size(), 0);
	assert_eq!(pool.used(), ENTRY_OVERHEAD + 2 * flate::ENCODER_HEAP);
	assert_eq!(pool.pinned(), flate::ENCODER_HEAP);

	// Another track's group takes the spare its sibling track parked.
	let other = charge(&pool);
	let third = other.extra();
	other.track.as_ref().unwrap().take_written();
	let encoder = third.take_encoder();
	assert_eq!(third.size(), flate::ENCODER_HEAP);
	assert_eq!(pool.pinned(), 0);
	assert_eq!(
		other.track.as_ref().unwrap().take_written(),
		0,
		"reuse must not inflate write debt"
	);
	third.park_encoder(encoder);
	second.park_encoder(concurrent);
	assert_eq!(second.size(), 0);
	assert_eq!(pool.used(), 2 * ENTRY_OVERHEAD + 2 * flate::ENCODER_HEAP);

	// The spares belong to the pool: tracks ending free nothing, and the next one reuses them.
	drop((track, first, second, other, third));
	assert_eq!(pool.used(), 2 * flate::ENCODER_HEAP);
	let next = charge(&pool);
	let extra = next.extra();
	let encoder = extra.take_encoder();
	assert_eq!(pool.used(), ENTRY_OVERHEAD + 2 * flate::ENCODER_HEAP);
	extra.park_encoder(encoder);
	assert_eq!(pool.used(), ENTRY_OVERHEAD + 2 * flate::ENCODER_HEAP);
}

/// The pool keeps at most [`SPARE_ENCODERS`] finished encoders however many groups finish at
/// once, freeing the rest, and an idle track holds none.
#[test]
fn encoder_spares_are_capped() {
	let pool = Pool::unbounded();
	let charges: Vec<_> = (0..SPARE_ENCODERS + 2).map(|_| charge(&pool)).collect();
	let extras: Vec<_> = charges.iter().map(Charge::extra).collect();
	let encoders: Vec<_> = extras.iter().map(Extra::take_encoder).collect();
	let entries = ENTRY_OVERHEAD * charges.len() as u64;
	assert_eq!(pool.used(), entries + charges.len() as u64 * flate::ENCODER_HEAP);

	for (extra, encoder) in extras.iter().zip(encoders) {
		extra.park_encoder(encoder);
		assert_eq!(extra.size(), 0);
	}
	assert_eq!(pool.used(), entries + SPARE_ENCODERS as u64 * flate::ENCODER_HEAP);
	assert_eq!(pool.pinned(), SPARE_ENCODERS as u64 * flate::ENCODER_HEAP);
}

struct Flag(std::sync::atomic::AtomicBool);

impl std::task::Wake for Flag {
	fn wake(self: Arc<Self>) {
		self.0.store(true, Ordering::SeqCst);
	}
}

fn flag() -> (Arc<Flag>, kio::Waiter) {
	let flag = Arc::new(Flag(Default::default()));
	let waiter = kio::Waiter::new(std::task::Waker::from(flag.clone()));
	(flag, waiter)
}

/// A wall-clock deadline armed after the driver collected wakes it to collect again by
/// then, and that collection releases the read parked on it. Before any collection,
/// nothing would release it, so the read waits for the first one to arm it then.
#[test]
fn wall_deadlines_wake_the_driver_and_then_the_read() {
	let pool = Pool::unbounded();
	let track = Track::new(pool.clone(), Default::default(), Default::default(), kio::Weak::new());
	let now = super::super::clock::wall();
	let at = now.saturating_add(Duration::from_secs(1));
	let (read, reading) = flag();
	track.watch_wall(at, &reading);

	let (driver, driving) = flag();
	assert_eq!(pool.poll(now, &driving), None, "an undriven pool indexes nothing");
	assert!(
		read.0.load(Ordering::SeqCst),
		"the first collection never woke the read"
	);
	read.0.store(false, Ordering::SeqCst);
	track.watch_wall(at, &reading);
	assert!(
		driver.0.load(Ordering::SeqCst),
		"the driver slept through an earlier deadline"
	);
	assert_eq!(pool.poll(now, &driving), Some(at));

	pool.poll(at.saturating_sub(Duration::from_millis(1)), &driving);
	assert!(!read.0.load(Ordering::SeqCst), "released early");
	assert_eq!(pool.poll(at, &driving), None);
	assert!(read.0.load(Ordering::SeqCst), "the read was never released");
}

/// A fresh driver must hear deadlines armed after an empty collection, including
/// after the previous driver was dropped or a prior deadline drained its wake list.
#[test]
fn replacement_drivers_hear_new_deadlines() {
	let pool = Pool::unbounded();
	let now = super::super::clock::wall();
	pool.poll(now, &kio::Waiter::noop());
	let track = Track::new(pool.clone(), Default::default(), Default::default(), kio::Weak::new());
	let (read, reading) = flag();
	let (driver, driving) = flag();
	assert_eq!(pool.poll(now, &driving), None);
	let at = now.saturating_add(Duration::from_secs(1));
	track.watch_wall(at, &reading);
	assert!(driver.0.swap(false, Ordering::SeqCst));
	assert_eq!(pool.poll(at, &driving), None);
	assert!(read.0.swap(false, Ordering::SeqCst));
	track.watch_wall(at.saturating_add(Duration::from_secs(1)), &reading);
	assert!(driver.0.load(Ordering::SeqCst), "the drained list was never rearmed");
}

/// Wall time can lead a lagging driver's sample, while another driver can supply
/// future time. Neither a new driver nor a backward sample may rewind expiration.
#[kio::test]
async fn wall_deadlines_use_the_later_of_ambient_and_driven_time() {
	let pool = Pool::unbounded();
	let now = kio::clock::now();
	let waiter = kio::Waiter::noop();
	pool.poll(now, &waiter);
	let track = Track::new(pool.clone(), Default::default(), Default::default(), kio::Weak::new());
	let (read, reading) = flag();
	let at = now.saturating_add(Duration::from_secs(1));
	track.watch_wall(at, &reading);
	kio::clock::sleep(Duration::from_secs(1)).await;
	assert_eq!(pool.poll(now, &waiter), None);
	assert!(read.0.swap(false, Ordering::SeqCst), "ambient time was ignored");

	let future = at.saturating_add(Duration::from_secs(1));
	track.watch_wall(future, &reading);
	assert_eq!(pool.poll(future, &waiter), None);
	assert!(read.0.swap(false, Ordering::SeqCst), "driven time was ignored");
	let tick = pool.now();
	pool.poll(now, &waiter);
	assert_eq!(pool.now_wall(), future);
	assert_eq!(pool.now(), tick);
}

/// A track indexes one wall-clock deadline, its earliest, and takes it along when dropped.
#[test]
fn a_dropped_track_leaves_the_wall_index() {
	let pool = Pool::unbounded();
	let now = super::super::clock::wall();
	pool.poll(now, &kio::Waiter::noop());
	let track = Track::new(pool.clone(), Default::default(), Default::default(), kio::Weak::new());
	let (_read, reading) = flag();
	track.watch_wall(now.saturating_add(Duration::from_secs(2)), &reading);
	track.watch_wall(now.saturating_add(Duration::from_secs(1)), &reading);
	assert_eq!(pool.inner.wall.lock().due.len(), 1, "the later deadline lingers");

	drop(track);
	assert!(pool.inner.wall.lock().due.is_empty(), "the dropped track lingers");
}

#[test]
fn unbounded_never_accrues() {
	let pool = Pool::unbounded();
	let mut charge = charge(&pool);
	charge.add(1 << 40);
	assert_eq!(pool.accrue(1 << 30), None);
	assert_eq!(pool.used(), (1 << 40) + ENTRY_OVERHEAD);
	drop(charge);
	assert_eq!(pool.used(), 0);
}

#[test]
fn weak_follows_the_last_strong_handle() {
	let pool = bounded(1000);
	let clone = pool.clone();
	let weak = pool.downgrade();

	drop(pool);
	let upgraded = weak.upgrade().expect("a strong handle remains");
	assert!(upgraded.same_pool(&clone));

	drop(upgraded);
	drop(clone);
	assert!(weak.upgrade().is_none());
}

#[test]
fn accrue_none_under_capacity() {
	let pool = bounded(ENTRY_OVERHEAD + 1000);
	let mut charge = charge(&pool);
	charge.add(500);
	assert_eq!(pool.accrue(100), None);
}

#[test]
fn accrue_proportional_over_capacity() {
	let capacity = ENTRY_OVERHEAD + 1000;
	let pool = bounded(capacity);
	let mut charge = charge(&pool);
	charge.add(2 * capacity - ENTRY_OVERHEAD); // used = twice the capacity

	// Debt exceeds what was written by the overshoot ratio, so the pool drains.
	assert_eq!(pool.accrue(100), Some(200));
	// Zero written accrues zero: an idle track takes on no debt.
	assert_eq!(pool.accrue(0), Some(0));
}

#[test]
fn average_tracks_evictable_population() {
	let pool = bounded(1000);
	assert_eq!(pool.average(), None);

	pool.access_insert(10);
	pool.access_insert(20);
	assert_eq!(pool.average(), Some(15));

	// A refresh moves one member's contribution, exactly.
	pool.access_refresh(10, 40);
	assert_eq!(pool.average(), Some(30));

	pool.access_remove(40);
	assert_eq!(pool.average(), Some(20));
	pool.access_remove(20);
	assert_eq!(pool.average(), None);
}

#[test]
fn charge_raii() {
	let pool = bounded(1000);
	let mut charge = charge(&pool);
	assert_eq!(pool.used(), ENTRY_OVERHEAD);

	charge.add(100);
	assert_eq!(pool.used(), ENTRY_OVERHEAD + 100);

	charge.clear();
	assert_eq!(pool.used(), 0);
	// Idempotent: a second clear (and the eventual drop) releases nothing more.
	charge.clear();
	drop(charge);
	assert_eq!(pool.used(), 0);
}

#[test]
fn detached_charge_is_noop() {
	let mut charge = Charge::default();
	charge.add(123);
	charge.clear();
}

#[test]
fn accrue_saturates() {
	// A huge overshoot against a tiny capacity must saturate, not wrap.
	let pool = bounded(1);
	let mut c = charge(&pool);
	c.add(1 << 40);
	assert_eq!(pool.accrue(1 << 40), Some(u64::MAX));
}

/// A live edge pins its fixed costs at once and its content once it finished, moving the
/// pins with every byte it or its extras gain or shed, until it is demoted. A pool held past
/// its capacity by pins alone has no excess, and no room to give.
#[test]
fn a_live_edge_pins_what_no_eviction_reclaims() {
	let pool = bounded(0);
	let track = Track::new(pool.clone(), Default::default(), Default::default(), kio::Weak::new());

	let mut charge = track.charge();
	charge.add(1_000);
	assert_eq!(pool.pinned(), 0, "not the live edge yet");
	charge.promote();
	assert_eq!(
		pool.pinned(),
		ENTRY_OVERHEAD,
		"a growing edge may still shed its content"
	);
	let extra = charge.extra();
	extra.add(500);
	extra.add_state(100);
	assert_eq!(pool.pinned(), ENTRY_OVERHEAD + 100);
	charge.finish(true);
	assert_eq!(pool.pinned(), ENTRY_OVERHEAD + 1_600);
	assert_eq!(pool.pinned(), pool.used());
	assert_eq!(pool.excess(), None, "held past its capacity by pins alone");
	assert!(!pool.hold_room(1), "no room for a hold");
	assert_eq!(pool.accrue(1_000), None);

	charge.sub(400);
	extra.sub_state(100);
	assert_eq!(pool.pinned(), ENTRY_OVERHEAD + 1_100);
	let mut cold = track.charge();
	cold.add(200);
	cold.demote();
	assert_eq!(
		pool.excess(),
		Some(ENTRY_OVERHEAD + 200),
		"only what eviction can reclaim"
	);

	charge.demote();
	assert_eq!(pool.pinned(), 0);
	drop(extra);
	drop(charge);
	drop(cold);
	assert_eq!(pool.used(), 0);
	assert_eq!(pool.pinned(), 0);
}

/// A copy's content pins once any sibling sharing it finished the whole group, since its
/// frames may be what the finished copy holds; a copy a transport bound cut does not.
#[test]
fn a_finished_sibling_pins_the_shared_content() {
	let pool = bounded(0);
	let track = Track::new(pool.clone(), Default::default(), Default::default(), kio::Weak::new());
	let siblings = Siblings::default();
	let mut live = track.charge();
	live.add(1_000);
	live.promote();
	siblings.update(&live);
	let mut head = track.charge();
	siblings.update(&head);
	assert_eq!(pool.pinned(), 2 * ENTRY_OVERHEAD, "the shared frames still grow");
	head.finish(false);
	siblings.update(&head);
	assert_eq!(
		pool.pinned(),
		2 * ENTRY_OVERHEAD,
		"a copy a transport bound cut finished only its range"
	);
	head.finish(true);
	siblings.update(&head);
	assert_eq!(pool.pinned(), 2 * ENTRY_OVERHEAD + 1_000);
	assert_eq!(pool.excess(), None);
}

/// A held copy holds the frames it shares with a sibling that wrote them first, which still
/// bills them after leaving the cache, and stops once the hold ends. Holds never raise the
/// pool's target: past the capacity, they are what is over.
#[test]
fn a_held_sibling_holds_the_shared_content() {
	let pool = bounded(0);
	let track = Track::new(pool.clone(), Default::default(), Default::default(), kio::Weak::new());
	let siblings = Siblings::default();
	let mut evicted = track.charge();
	evicted.add(1_000);
	let shared = evicted.transfer(1_000);
	siblings.update(&evicted);
	evicted.clear();
	siblings.update(&evicted);
	let held = track.charge();
	siblings.update(&held);
	held.hold(true);
	siblings.update(&held);
	assert_eq!(
		pool.held(),
		ENTRY_OVERHEAD + 1_000,
		"the shared frames are what it holds"
	);
	assert_eq!(pool.pinned(), 0, "a hold pins nothing");
	assert!(!pool.holds_fit(), "nor fits a capacity of nothing");
	assert_eq!(pool.excess(), Some(pool.used()));

	held.hold(false);
	siblings.update(&held);
	assert_eq!(pool.held(), 0);
	drop((shared, evicted, held));
	assert_eq!(pool.used(), 0);
}

/// A live edge bills its session for every byte it holds, its extras included (shared
/// content a transfer moved out, inflated copies, codec state), whichever order they and
/// the promotion come in, and stops on demotion or abort, its extras outliving it or not.
#[test]
fn a_live_edge_bills_its_extras_to_the_session() {
	let edges = Edges::new(Some(1 << 30));
	let track = Track::new(Pool::unbounded(), Default::default(), edges.clone(), kio::Weak::new());

	let mut charge = track.charge();
	charge.add(100);
	let early = charge.extra();
	early.add(10);
	assert_eq!(edges.used(), 0, "not the live edge yet");
	charge.promote();
	assert_eq!(edges.used(), 110, "the overhead is left out");
	let shared = charge.transfer(60);
	let late = charge.extra();
	late.add(5);
	assert_eq!(edges.used(), 115, "a transfer keeps its bytes billed");
	shared.sub(20);
	assert_eq!(edges.used(), 95);
	charge.demote();
	assert_eq!(edges.used(), 0);
	drop((shared, late));
	assert_eq!(edges.used(), 0);

	// Aborted while its extras live on: they stop billing with it.
	let mut charge = track.charge();
	let extra = charge.extra();
	extra.add(10);
	charge.promote();
	charge.clear();
	assert_eq!(edges.used(), 0);
	drop(extra);
	assert_eq!(edges.used(), 0);
}

#[test]
fn charge_counts_gross_writes() {
	let track = Track::new(bounded(1000), Default::default(), Default::default(), kio::Weak::new());
	let mut c = track.charge();
	c.add(100);
	assert_eq!(track.take_written(), ENTRY_OVERHEAD + 100);
	assert_eq!(track.take_written(), 0, "taking it drains the counter");
}

#[test]
fn charge_owns_access_sample() {
	let pool = bounded(1000);
	let mut c = charge(&pool);
	assert_eq!(pool.average(), None, "not evictable until demoted");

	c.demote();
	c.demote(); // idempotent
	assert!(pool.average().is_some());

	// Clearing (an abort, from anyone) removes the sample with the bytes.
	c.clear();
	assert_eq!(pool.average(), None, "aborted groups leave no ghost sample");
	drop(c);
	assert_eq!(pool.average(), None);
}

#[test]
fn refresh_updates_a_counted_sample() {
	let pool = bounded(1000);
	let mut c = charge(&pool);
	c.demote();
	c.refresh();
	// The sample in the pool mean moved with the stamp, so releasing the charge
	// removes exactly what was inserted and leaves no residue.
	assert_eq!(pool.average(), Some(c.accessed()));
	c.clear();
	assert_eq!(pool.average(), None);
}

/// Readers stamp the group without its lock while its owner samples it in and out.
#[test]
fn lock_free_refreshes_race_sampling_without_drift() {
	const READERS: usize = 3;
	const ROUNDS: usize = if cfg!(miri) { 8 } else { 500 };
	const TICK: Duration = Duration::from_millis(TICK_MS);

	let pool = bounded(1_000_000);
	// Another sample, which any drift in the raced one would show beside.
	let mut other = charge(&pool);
	other.demote();
	let mut raced = charge(&pool);
	let access = raced.access();
	let barrier = std::sync::Barrier::new(READERS + 1);
	std::thread::scope(|scope| {
		for _ in 0..READERS {
			scope.spawn(|| {
				for _ in 0..ROUNDS {
					barrier.wait();
					access.refresh(&pool);
					access.refresh(&pool);
					barrier.wait();
				}
			});
		}
		for round in 0..ROUNDS {
			pool.step(TICK);
			barrier.wait();
			match round % 4 {
				0 => raced.demote(),
				1 => raced.mark(Mark::Pinned, true),
				2 => raced.mark(Mark::Pinned, false),
				_ => raced.clear(),
			}
			barrier.wait();

			// Every thread is parked, so the pool must hold exactly the sampled stamps.
			let raced_in = matches!(round % 4, 0 | 2);
			let sum = other.accessed() + if raced_in { raced.accessed() } else { 0 };
			assert_eq!(raced.accessed(), pool.stamp(READ_BOOST), "round {round}");
			assert_eq!(pool.inner.access_sum.load(Ordering::Relaxed), sum, "round {round}");
			assert_eq!(
				pool.inner.access_count.load(Ordering::Relaxed),
				1 + u64::from(raced_in),
				"round {round}"
			);
		}
	});
	drop((other, raced));
	assert_eq!(pool.inner.access_sum.load(Ordering::Relaxed), 0);
	assert_eq!(pool.average(), None);
}

/// A removal can overtake the sum update of the access it saw.
#[test]
fn average_survives_a_removal_overtaking_a_refresh() {
	let pool = bounded(1000);
	pool.access_insert(10);
	pool.access_insert(10);
	pool.access_remove(100);
	assert_eq!(pool.average(), Some(0), "a wrapped sum protects groups");
	pool.access_refresh(10, 100);
	assert_eq!(pool.average(), Some(10));
}

#[test]
fn refresh_protects_within_a_tick() {
	let pool = bounded(1000);
	let mut c = charge(&pool);
	c.demote();
	let average = pool.average().unwrap();
	// A refresh in the same coarse tick still lifts the group above the mean.
	c.refresh();
	assert!(c.accessed() > average);
	assert_eq!(c.access().tick(None), None, "undated access is protected until cleanup");
	assert_eq!(
		c.access().tick(Some(pool.now())),
		Some(pool.now()),
		"cleanup dates the access"
	);
	// Repeated same-tick refreshes are idempotent, not runaway.
	let stamped = c.accessed();
	c.refresh();
	assert_eq!(c.accessed(), stamped);
}

#[test]
fn expiry_config() {
	// A bare pool preserves the unbounded contract in both dimensions.
	let pool = Pool::unbounded();
	assert_eq!(pool.expiry(), None);

	let pool = Pool::new(Config::default().with_expiry(Duration::from_secs(1)));
	assert_eq!(pool.expiry(), Some(Duration::from_secs(1)));
	assert_eq!(pool.expiry_ticks(), 10);

	let pool = Pool::new(Config::default().with_expiry(Duration::from_millis(1)));
	assert_eq!(pool.expiry(), Some(Duration::from_millis(TICK_MS)));
	assert_eq!(pool.expiry_ticks(), 1);

	// Disabled: never reclaimed by idleness, but readers still re-stamp on a
	// bounded cadence for byte-eviction protection.
	let pool = Pool::new(Config::default());
	assert_eq!(pool.expiry(), None);
	assert_eq!(pool.expiry_ticks(), u64::MAX);
}

#[test]
fn expiry_gate_reuses_a_supplied_tick() {
	let pool = Pool::new(Config::default().with_expiry(Duration::from_secs(1)));
	let track = Track::new(pool, Default::default(), Default::default(), kio::Weak::new());
	// A supplied tick drives the gate on its own: claimed immediately, closed
	// until the interval elapses, claimable again on the tick it reopens.
	assert!(track.expiry_due(Some(0)));
	assert!(!track.expiry_due(Some(9)));
	assert!(track.expiry_due(Some(10)));
	// Without one the gate samples the pool clock, frozen here at tick 0, so it
	// stays closed rather than inheriting the caller's tick 10.
	assert!(!track.expiry_due(None));
}

#[test]
fn sweep_interval_is_half_the_window() {
	assert_eq!(Pool::unbounded().sweep_interval(), None);
	let pool = Pool::new(Config::default().with_expiry(Duration::from_secs(4)));
	assert_eq!(pool.sweep_interval(), Some(Duration::from_secs(2)));
}

#[test]
fn cache_gc_idle_bound_at_the_scheduled_cadence() {
	// A read just after a sweep waits nearly an extra half-window to be dated.
	// At the 100 ms minimum, 50 ms sweeps share a tick, which can delay expiry
	// by one more sweep.
	for (window_ms, read_ms, expires_ms) in [(30_000, 14_999, 60_000), (30_000, 15_001, 75_000), (100, 51, 300)] {
		let pool = Pool::new(Config::default().with_expiry(Duration::from_millis(window_ms)));
		let broadcast = Arc::new(crate::broadcast::Info {
			pool: pool.clone(),
			..Default::default()
		});
		let producer = track::Producer::new(broadcast, "test", track::Info::timed());
		let mut group = producer.append_next().unwrap();
		group
			.write_frame(crate::frame::Frame::new(group.key_time(), b"x".as_slice()))
			.unwrap();
		let _live = producer.append_next().unwrap();
		let mut reader = group.consume();
		let waiter = kio::Waiter::noop();
		let at = |ms| crate::clock::Instant::ZERO.saturating_add(Duration::from_millis(ms));
		let interval_ms = window_ms / 2;
		assert_eq!(pool.poll(at(0), &waiter), Some(at(interval_ms)));

		for sweep_ms in (interval_ms..=expires_ms).step_by(interval_ms as usize) {
			if (sweep_ms - interval_ms..sweep_ms).contains(&read_ms) {
				pool.poll(at(read_ms), &waiter);
				assert!(matches!(reader.poll_read_frame(&waiter), Poll::Ready(Ok(Some(_)))));
			}
			assert_eq!(pool.poll(at(sweep_ms), &waiter), Some(at(sweep_ms + interval_ms)));
			assert_eq!(
				group.handle().is_released(),
				sweep_ms == expires_ms,
				"window {window_ms} ms, last read {read_ms} ms, sweep {sweep_ms} ms"
			);
		}
	}
}

#[test]
fn the_sweep_registry_follows_account_lifetime() {
	let pool = bounded(1000);
	assert!(pool.inner.tracks.lock().is_empty());

	let track = Track::new(pool.clone(), Default::default(), Default::default(), kio::Weak::new());
	assert_eq!(pool.inner.tracks.lock().len(), 1);

	// A registered account whose track is already gone is swept harmlessly.
	pool.sweep();

	drop(track);
	assert!(pool.inner.tracks.lock().is_empty(), "a dropped account leaves no entry");
}

#[test]
fn an_inert_pool_registers_nothing() {
	// No window means no sweep, so a bare pool pays no registry cost.
	let pool = Pool::unbounded();
	let track = Track::new(pool.clone(), Default::default(), Default::default(), kio::Weak::new());
	assert!(pool.inner.tracks.lock().is_empty());
	pool.sweep();
	drop(track);
}

#[test]
fn expiry_gate_stays_closed_without_a_window() {
	// No window means no time gate, and no clock read to reach it.
	let track = Track::new(
		Pool::unbounded(),
		Default::default(),
		Default::default(),
		kio::Weak::new(),
	);
	assert!(!track.expiry_due(None));
	assert!(!track.expiry_due(Some(u64::MAX)));
}

#[test]
fn collecting_before_the_deadline_does_not_postpone_it() {
	let pool = Pool::new(Config::default().with_expiry(Duration::from_secs(2)));
	let now = crate::clock::Instant::now();
	let deadline = pool.poll(now, &kio::Waiter::noop());
	assert_eq!(
		pool.poll(now.saturating_add(Duration::from_millis(500)), &kio::Waiter::noop()),
		deadline
	);
}

#[test]
fn bounded_pools_sample_recency_without_expiration() {
	let pool = Pool::unbounded();
	let now = crate::clock::Instant::now();
	let (flag, waiter) = flag();
	assert_eq!(pool.poll(now, &waiter), None);
	pool.resize(None);
	assert!(!flag.0.load(Ordering::SeqCst), "staying unbounded wakes nothing");
	pool.resize(1024);
	assert!(flag.0.load(Ordering::SeqCst), "bounding wakes the driver to sample");
	assert_eq!(
		pool.poll(now, &kio::Waiter::noop()),
		Some(now.saturating_add(DEFAULT_EXPIRY / 2))
	);
	pool.poll(now.saturating_add(DEFAULT_EXPIRY), &kio::Waiter::noop());
	assert!(pool.now() > 0);
	pool.resize(None);
	assert_eq!(
		pool.poll(now.saturating_add(DEFAULT_EXPIRY), &kio::Waiter::noop()),
		None
	);
}

/// A charge waiter wakes once the pool's gross charges reach its mark, and a waiter on a
/// dropped pool hears it is gone.
#[test]
fn charged_wakes_at_the_mark_and_on_drop() {
	let pool = Pool::unbounded();
	let weak = pool.downgrade();
	let (flag, waiter) = flag();

	let mut charge = charge(&pool);
	let start = pool.charged();
	assert!(weak.poll_charged(&waiter, start + 1000).is_pending());
	charge.add(500);
	charge.sub(500);
	assert!(!flag.0.load(Ordering::SeqCst), "half the step wakes nothing");
	assert!(weak.poll_charged(&waiter, start + 1000).is_pending());
	charge.add(500);
	assert!(flag.0.load(Ordering::SeqCst), "the mark wakes the waiter");
	assert_eq!(
		weak.poll_charged(&waiter, start + 1000),
		Poll::Ready(Some(start + 1000))
	);

	let (flag, waiter) = self::flag();
	assert!(weak.poll_charged(&waiter, u64::MAX).is_pending());
	drop(charge);
	drop(pool);
	assert!(flag.0.load(Ordering::SeqCst), "the drop wakes the waiter");
	assert_eq!(weak.poll_charged(&waiter, u64::MAX), Poll::Ready(None));
}

#[test]
fn resize() {
	let pool = Pool::unbounded();
	assert_eq!(pool.capacity(), None);

	let mut charge = charge(&pool);
	charge.add(1000);

	// A bare charge has no track for a shrink to reach; writers accrue debt instead.
	pool.resize(100);
	assert_eq!(pool.capacity(), Some(100));
	assert!(pool.used() > 100);
	assert!(pool.accrue(50).unwrap() > 50);

	pool.resize(None);
	assert_eq!(pool.capacity(), None);
	assert_eq!(pool.accrue(50), None);
}

/// Whatever order bytes, edges, finishes, and marks come in, each byte counts in exactly the
/// counter its group's flags name (computed here from scratch), the pin budget counts exactly
/// the pinned bytes whatever their class, its session bills exactly a floor's every byte and a
/// live edge's content, the access mean samples exactly the demoted groups no pin or budgeted
/// floor keeps, and everything returns to zero once the groups go: checked against both a budgeted
/// session and one without a budget.
#[test]
fn marks_count_every_byte_in_one_class() {
	use rand::{RngExt, SeedableRng};

	for bounded in [false, true] {
		for seed in 0..64u64 {
			let mut rng = rand::rngs::StdRng::seed_from_u64(seed);
			let pool = Pool::new(
				Config::default()
					.with_capacity(1 << 20)
					.with_pins(None)
					.with_floor(Duration::from_secs(5)),
			);
			let edges = Edges::new(bounded.then_some(u64::MAX / 4));
			let track = Track::new(pool.clone(), Default::default(), edges.clone(), kio::Weak::new());
			// Each group: its charge, and the flags the model expects, as (edge, whole, marks).
			let mut groups: Vec<(Charge, bool, bool, u8)> = Vec::new();
			for _ in 0..200 {
				if groups.is_empty() || rng.random_range(0..8) == 0 {
					groups.push((track.charge(), false, false, 0));
				}
				let at = rng.random_range(0..groups.len());
				let (charge, edge, whole, marks) = &mut groups[at];
				match rng.random_range(0..7) {
					0 => {
						charge.add(rng.random_range(1..5_000));
					}
					1 => charge.sub(rng.random_range(1..5_000)),
					2 => {
						charge.promote();
						// Promoting a demoted group is a no-op.
						*edge |= !charge.demoted;
					}
					3 => {
						charge.demote();
						*edge = false;
					}
					4 => {
						charge.finish(true);
						*whole = true;
					}
					5 | 6 => {
						let mark = Mark::ALL[rng.random_range(0..Mark::ALL.len())];
						let on = rng.random_bool(0.5);
						charge.mark(mark, on);
						match on {
							true => *marks |= mark.bit(),
							false => *marks &= !mark.bit(),
						}
					}
					_ => unreachable!(),
				}
				if rng.random_range(0..32) == 0 {
					groups.swap_remove(at);
				}

				// The model: each group's bytes in the class its flags name.
				let (mut kept, mut pins, mut floating, mut held, mut billed) = (0, 0, 0, 0, 0);
				let mut sampled = 0;
				for (charge, edge, whole, marks) in &groups {
					let mut flags = 0;
					if *edge {
						flags |= EDGE;
					}
					if *whole {
						flags |= FINAL;
					}
					for mark in Mark::ALL {
						if marks & mark.bit() != 0 {
							flags |= mark.flag();
						}
					}
					if charge.demoted && flags & PIN == 0 && !(bounded && flags & FLOOR != 0) {
						sampled += 1;
					}
					let content = charge.content;
					let fixed = charge.bytes - content;
					for (part, bytes) in [(Part::Content, content), (Part::Fixed, fixed)] {
						if flags & PIN != 0 {
							pins += bytes;
						}
						match part.class(flags, bounded) {
							Class::Pinned => kept += bytes,
							Class::Floor => floating += bytes,
							Class::Held => held += bytes,
							Class::Free => {}
						}
						if part.billed(flags) {
							billed += bytes;
						}
					}
				}
				assert_eq!(pool.kept(), kept, "seed {seed}");
				assert_eq!(pool.pins(), pins, "seed {seed}");
				assert_eq!(pool.floating(), floating, "seed {seed}");
				assert_eq!(pool.held(), held, "seed {seed}");
				assert_eq!(pool.inner.access_count.load(Ordering::Relaxed), sampled, "seed {seed}");
				assert_eq!(edges.used(), if bounded { billed } else { 0 }, "seed {seed}");
			}
			drop(groups);
			assert_eq!(pool.used(), 0);
			assert_eq!((pool.kept(), pool.pins(), pool.floating(), pool.held()), (0, 0, 0, 0));
			assert_eq!(edges.used(), 0);
		}
	}
}

/// After a sampled read, the next read can leave the pin behind until the next
/// sample. Shedding those frames must return their pins to the hold or floor now.
#[test]
fn unread_window_shrinks_with_retained_content() {
	for mark in [Mark::Held, Mark::Floor] {
		let pool = bounded(4 << 20);
		let track = Track::new(pool.clone(), Default::default(), Default::default(), kio::Weak::new());
		track.refill().set(true, true);
		let mut live = group::Producer::new(group::Info { start: 0 }, track::Info::timed(), track);
		let handle = live.handle();
		handle.cache_promote();
		handle.cache_mark(mark, true);
		for size in [group::WARM as usize, 32 * 1024, 1] {
			live.write_frame(crate::frame::Frame::new(
				live.key_time(),
				bytes::Bytes::from(vec![0; size]),
			))
			.unwrap();
		}
		let mut reader = live.consume();
		for _ in 0..2 {
			assert!(matches!(
				reader.poll_next_frame(&kio::Waiter::noop()),
				Poll::Ready(Ok(Some(_)))
			));
		}
		let check = || {
			let kept = pool.inner.pinned.load(Ordering::Relaxed);
			let held = pool.inner.fill_held.load(Ordering::Relaxed);
			let floating = pool.inner.floating.load(Ordering::Relaxed);
			assert!(
				kept >= 0 && held >= 0 && floating >= 0,
				"kept {kept}, held {held}, floating {floating}"
			);
			assert_eq!(kept + held + floating, pool.used() as i64);
			assert!(pool.pinned() <= pool.used());
		};
		assert!(handle.shed_read(group::WARM, group::WARM) > 0);
		check();
		assert!(handle.drop_warm(2 * group::WARM) > 0);
		check();
		drop((reader, handle, live));
		check();
		assert_eq!(pool.used(), 0);
	}
}

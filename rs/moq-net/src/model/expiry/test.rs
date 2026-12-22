use super::*;

/// A reader's waiter that stays registered while it lives: `kio::Waiter::noop` registers nothing.
fn parked() -> kio::Waiter {
	kio::Waiter::new(std::task::Waker::noop().clone())
}

#[test]
fn landing_hint_keeps_both_indices_armed() {
	let wakes = Wakes::default();
	let waiter = parked();
	assert!(!wakes.landing_waiters.load(Ordering::Relaxed));
	wakes.watch_landing(0, &waiter);
	wakes.watch_held(10, &waiter);
	wakes.landed(None, 1, 0);
	assert!(
		wakes.landing_waiters.load(Ordering::Relaxed),
		"the held group still waits"
	);
	wakes.landed(Some(1), 10, 1);
	assert!(!wakes.landing_waiters.load(Ordering::Relaxed));
	wakes.watch_held(11, &waiter);
	assert!(wakes.land(13));
	assert!(wakes.watch_landing(12, &waiter), "a group landed above it");
	assert!(!wakes.watch_landing(13, &waiter), "nothing landed above it");
	assert!(wakes.land(u64::MAX));
	assert!(wakes.watch_landing(u64::MAX - 1, &waiter), "the last key is above it");
	wakes.wake_all();
	assert!(!wakes.landing_waiters.load(Ordering::Relaxed));
}

/// A read outlives its group's eviction, so the first group to land above it, now the oldest
/// cached, is the successor that expires it.
#[test]
fn landing_wakes_a_read_of_an_evicted_group() {
	struct Woken(std::sync::atomic::AtomicBool);
	impl std::task::Wake for Woken {
		fn wake(self: std::sync::Arc<Self>) {
			self.0.store(true, Ordering::Relaxed);
		}
	}
	let wakes = Wakes::default();
	let woken = std::sync::Arc::new(Woken(Default::default()));
	let waiter = kio::Waiter::new(woken.clone().into());
	wakes.watch_landing(5, &waiter);
	wakes.landed(None, 8, 8);
	assert!(woken.0.load(Ordering::Relaxed));
}

/// Each route switch parks the groups then in flight; once their readers drop, the
/// next switch's park must not find them still indexed.
#[test]
fn held_groups_do_not_accumulate_across_route_switches() {
	let wakes = Wakes::default();
	let mut reader = None;
	for key in 0..100 {
		// The last switch's reader gave its group up.
		drop(reader.take());
		let waiter = parked();
		wakes.watch_held(key, &waiter);
		reader = Some(waiter);
	}
	assert!(
		wakes.parked.lock().held.lists.len() <= HELD_SWEEP_MIN,
		"the readers that left are swept"
	);
}

/// Writes that cross one deadline at a time between bursts of departed reads must not
/// keep the next sweep out of reach. Each burst stops just short of the threshold a drain
/// that raised it would set, which then doubles the index every round.
#[test]
fn partial_drains_still_sweep() {
	let wakes = Wakes::default();
	let mut next = 0u64;
	let mut park = |count: usize| {
		for _ in 0..count {
			let waiter = parked();
			wakes.watch_deadline(Timestamp::from_micros(next).unwrap(), Duration::ZERO, &waiter);
			next += 1;
		}
	};
	park(HELD_SWEEP_MIN - 1);
	for round in 0..12u64 {
		// Crosses only the earliest deadline still indexed.
		wakes.presented(Timestamp::from_micros(round).unwrap());
		let (len, _) = wakes.deadlines_indexed();
		park(len.saturating_sub(2).max(1));
	}
	let (media, _) = wakes.deadlines_indexed();
	assert!(media <= 4 * HELD_SWEEP_MIN, "{media} media deadlines indexed");
}

/// Live reads parked on distinct deadlines sweep only as often as the index doubles, so
/// parking N of them costs O(N), not a sweep over every one per park.
#[test]
fn live_deadlines_sweep_amortized() {
	let wakes = Wakes::default();
	let now = crate::clock::Instant::ZERO;
	let mut live = Vec::new();
	let (mut media_sweeps, mut wall_sweeps) = (0, 0);
	for i in 0..1_024u64 {
		{
			let parked = wakes.parked.lock();
			media_sweeps += usize::from(parked.deadlines.lists.len() >= parked.deadlines.sweep);
			wall_sweeps += usize::from(parked.wall.lists.len() >= parked.wall.sweep);
		}
		let waiter = parked();
		let budget = Duration::from_secs(1) + Duration::from_micros(i);
		wakes.watch_deadline(Timestamp::from_secs(10).unwrap(), budget, &waiter);
		wakes.watch_wall(now.saturating_add(budget), &waiter);
		live.push(waiter);
	}
	assert!(
		media_sweeps <= 8 && wall_sweeps <= 8,
		"{media_sweeps} media and {wall_sweeps} wall sweeps"
	);
}

/// Reads parked on distinct deadlines that leave before either clock reaches them do
/// not stay indexed until it does.
#[test]
fn departed_deadlines_are_swept() {
	let wakes = Wakes::default();
	let now = crate::clock::Instant::ZERO;
	for i in 0..1_000u64 {
		let waiter = parked();
		let budget = Duration::from_secs(1) + Duration::from_micros(i);
		wakes.watch_deadline(Timestamp::from_secs(10).unwrap(), budget, &waiter);
		wakes.watch_wall(now.saturating_add(budget), &waiter);
	}
	let (media, wall) = wakes.deadlines_indexed();
	assert!(
		media <= HELD_SWEEP_MIN && wall <= HELD_SWEEP_MIN,
		"{media} media and {wall} wall"
	);
}

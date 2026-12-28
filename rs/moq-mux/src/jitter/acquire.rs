//! Compare each prefix of a hold with the original scans.

use super::*;

fn at(nanos: u64) -> Instant {
	Instant::ZERO.saturating_add(Duration::from_nanos(nanos))
}

fn frame(read: u64, decode: i128) -> Arrival<()> {
	Arrival {
		arrived: at(read),
		read: at(read),
		deadline_floor: None,
		decode: Decode::from_nanos(decode),
		restart: 0,
		sync: true,
		leading: false,
		bytes: 0,
		delivered: Delivered::default(),
		item: (),
	}
}

#[track_caller]
fn check(engine: &Engine<u8, ()>) {
	let hold = engine.acquire.as_ref().unwrap();
	let behind = |frame: &Arrival<()>| since(hold.since, frame.read) - frame.decode.as_nanos();
	let mut freshest = BTreeMap::new();
	for (key, frame) in &hold.frames {
		let best = freshest.entry(key).or_insert(frame);
		if behind(frame) < behind(best) {
			*best = frame;
		}
	}
	for (key, frame) in hold.freshest() {
		assert!(std::ptr::eq(frame, freshest[key]));
	}
	let (track, anchor) = freshest.into_iter().max_by_key(|(_, frame)| behind(frame)).unwrap();
	let (key, fresh) = hold.fresh();
	assert_eq!(key, track);
	assert!(std::ptr::eq(fresh, anchor));

	let expected = hold
		.frames
		.iter()
		.filter_map(|(_, frame)| {
			if let (Opened::Lag(_), Some(clock)) = (&hold.opened, engine.clock) {
				engine
					.deadline(&clock, frame.decode)
					.max(frame.deadline_floor)
					.filter(|due| *due >= frame.arrived)
			} else {
				let delta = frame.decode.as_nanos() - anchor.decode.as_nanos();
				offset(anchor.read.saturating_add(engine.delay), delta).filter(|due| *due >= frame.read)
			}
		})
		.fold(hold.since.saturating_add(engine.delay), Instant::min);
	assert_eq!(engine.acquired_by(), Some(expected));
}

#[test]
fn anchors_and_deadlines_match_a_scan() {
	let mut random = opened::Random(14642);
	for start in [0, 10_000, u64::MAX - 100] {
		for opened in [Opened::<u8>::Start, Opened::Move, Opened::Lag(BTreeMap::new())] {
			let mut engine = Engine::new(Duration::from_nanos(100));
			if !matches!(opened, Opened::Start) {
				engine.clock = Some(Clock {
					generation: 0,
					anchor: at(start),
					base: Decode::from_nanos(0),
					drift: MAX_DRIFT,
					resynced: false,
				});
			}
			let moved = matches!(opened, Opened::Move);
			// Equal slack keeps the first frame on a track and the last track in key order.
			for (key, delta) in [(3, 0), (1, 1), (3, 2)] {
				engine.hold(key, frame(start + delta, i128::from(delta)), moved);
				check(&engine);
			}
			for _ in 0..256 {
				let read = start.saturating_add(random.below(200));
				let decode = match random.below(16) {
					0 => -i128::from(u64::MAX) - 1,
					1 => i128::from(u64::MAX) + 1,
					_ => i128::from(random.below(400)) - 200,
				};
				let mut arrival = frame(read, decode);
				arrival.arrived = at(read.saturating_sub(random.below(100)));
				if random.below(3) == 0 {
					arrival.deadline_floor = Some(at(read.saturating_add(random.below(50))));
				}
				engine.hold(random.below(4) as u8, arrival, moved);
				check(&engine);
			}
		}
	}
}

const SECOND: u64 = 1_000_000_000;

#[test]
fn an_on_time_sibling_steers_while_a_lag_is_held() {
	let time = kio::clock::Deadlines::new(Instant::ZERO);
	let _entered = time.enter();
	let mut engine = Engine::new(Duration::from_secs(1));
	let waiter = kio::Waiter::noop();
	for track in [0, 1] {
		engine.push(track, frame(0, 0)).unwrap();
	}
	time.advance(at(SECOND));
	for _ in 0..2 {
		assert!(matches!(engine.poll_next(&waiter), Poll::Ready(Ok(_))));
	}
	// Two steering windows with different phase. The last sample closes the second
	// while track 0 is held. The first frame missed, the next has just caught up.
	for second in [1, 3, 4] {
		let read = second * SECOND;
		time.advance(at(read));
		engine.push(1, frame(read, i128::from(read))).unwrap();
	}
	let now = 6 * SECOND;
	time.advance(at(now));
	engine.push(0, frame(now, i128::from(4 * SECOND))).unwrap();
	engine.push(0, frame(now, i128::from(5 * SECOND))).unwrap();
	assert!(engine.provisional());
	check(&engine);
	let before = engine.acquired_by();
	engine.push(1, frame(now, i128::from(now) + 100_000)).unwrap();
	assert!(engine.provisional());
	assert_ne!(engine.clock.unwrap().drift, 0.0);
	assert_ne!(engine.acquired_by(), before);
	check(&engine);
}

thread_local! {
	pub(super) static DECODES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Count decode-time reads during real push/poll pairs. A scan touches every held
/// decode, so quadrupling a burst would take close to sixteen times the work.
fn burst(count: usize, lag: bool) -> u64 {
	let time = kio::clock::Deadlines::new(Instant::ZERO);
	let _entered = time.enter();
	let waiter = kio::Waiter::noop();
	let mut engine = Engine::<u8, ()>::new(Duration::from_secs(1));
	if lag {
		engine.push(0, frame(0, 0)).unwrap();
		time.advance(at(2 * SECOND));
		assert!(matches!(engine.poll_next(&waiter), Poll::Ready(Ok(_))));
	}
	let read = if lag { 2 * SECOND } else { 0 };
	let cost = frame(read, 0).cost();
	DECODES.set(0);
	for index in 0..count {
		assert!(!engine.full(&0, &waiter));
		let arrival = frame(read, index as i128 * 1_000);
		assert_eq!(engine.push(0, arrival).unwrap(), Push::Queued);
		assert!(engine.poll_next(&waiter).is_pending());
	}
	let work = DECODES.get();
	let hold = engine.acquire.as_ref().unwrap();
	assert_eq!(engine.provisional(), lag);
	assert_eq!(hold.frames.len(), count);
	assert_eq!(hold.ends.len(), if lag { 0 } else { count });
	assert_eq!(hold.tracks[&0].bytes, count * cost);
	assert!(count * cost <= MAX_BYTES);
	check(&engine);
	work
}

#[test]
fn polling_each_frame_in_a_burst_scales() {
	for lag in [false, true] {
		let small = burst(5_000, lag);
		let large = burst(20_000, lag);
		// Allow logarithmic index growth while excluding a scan on every poll.
		assert!(large < 8 * small, "lag {lag}, decode reads {small} -> {large}");
	}
}

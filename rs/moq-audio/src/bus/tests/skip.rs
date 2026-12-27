use super::*;

#[test]
fn a_jump_wakes_playout_but_publishes_no_blocks() {
	struct Flag(AtomicBool);
	impl std::task::Wake for Flag {
		fn wake(self: Arc<Self>) {
			self.0.store(true, Ordering::Release);
		}
	}

	let (bus, mut driver) = Bus::new(Config::default()).unwrap();
	let (mut channel, strip) = positioned(&bus, Layout::Stereo);
	let mix = bus.mix();
	mix.route(&strip);
	let minus = mix.minus([&strip]);
	let tap = bus.tap(&strip);
	let mut readers = [mix.reader(), minus.reader(), tap.reader()];
	channel.write(0, &tone(0, BLOCK)).unwrap();
	let flag = Arc::new(Flag(AtomicBool::new(false)));
	let waker = std::task::Waker::from(flag.clone());
	let mut cx = std::task::Context::from_waker(&waker);
	let mut played = std::pin::pin!(channel.played());
	assert!(played.as_mut().poll(&mut cx).is_pending());

	driver.skip(0);
	assert_eq!(driver.position(), 0);
	assert!(!flag.0.load(Ordering::Acquire));
	driver.skip(BLOCK as u64 - 1);
	assert!(flag.0.swap(false, Ordering::Acquire));
	assert!(played.as_mut().poll(&mut cx).is_pending());
	driver.skip(1);
	assert!(flag.0.load(Ordering::Acquire));
	assert!(played.as_mut().poll(&mut cx).is_ready());

	for reader in &mut readers {
		assert!(reader.poll_read(&kio::Waiter::noop()).is_pending());
	}
	driver.advance(1);
	for reader in &mut readers {
		assert_eq!(ready(reader).unwrap().position, BLOCK as u64);
	}
}

#[test]
fn a_jump_across_ring_clock_wraps_allocates_nothing() {
	let (bus, mut driver) = Bus::new(Config::default()).unwrap();
	let (mut live, strip) = source(&bus);
	let (mut exact, delayed) = positioned(&bus, Layout::Stereo);
	delayed.set_delay(MAX_DELAY);
	let mut stretched = bus
		.positioned(input(48_000, Layout::Stereo), strip.clone(), MAX_STRETCH)
		.unwrap();
	let mix = bus.mix();
	mix.route(&strip);
	mix.route(&delayed);
	let _minus = mix.minus([&strip]);
	let tap = bus.tap(&strip);
	let mut reader = tap.reader();
	exact.write(0, &tone(0, 2 * BLOCK)).unwrap();
	stretched.write(0, &tone(0, 2 * BLOCK)).unwrap();
	step(&mut driver, &mut reader);
	live.write(&tone(0, BLOCK)).unwrap();

	// The low 32 bits alone would leave most of the block queued.
	let gap = (1_u64 << 33) + 1;
	let (_, stats) = crate::allocation::measure(|| driver.skip(gap));
	assert_eq!(stats.bytes, 0);
	let next = gap + BLOCK as u64;
	assert_eq!(driver.position(), next);
	stretched.write(next + 7, &tone(0, BLOCK)).unwrap();
	let block = step(&mut driver, &mut reader);
	assert_eq!(block.position, next);
	assert_eq!(block.data.iter().position(|&s| s != 0.0), Some(14));

	driver.skip(u64::MAX);
	assert_eq!(driver.position(), u64::MAX);
	assert!(exact.write(u64::MAX, &tone(0, 1)).is_err());
	assert!(stretched.write(u64::MAX, &tone(0, 1)).is_err());
	assert_eq!(step(&mut driver, &mut reader).position, u64::MAX);
	assert_eq!(driver.position(), u64::MAX);
}

#[test]
fn skipping_to_empty_waits_for_the_next_write_without_an_underrun() {
	for stretch in [Duration::ZERO, MAX_STRETCH] {
		let (bus, mut driver) = Bus::new(Config::default()).unwrap();
		let mut channel = bus
			.positioned(input(48_000, Layout::Stereo), Strip::default(), stretch)
			.unwrap();
		for previous in 0..2 {
			channel.write(driver.position(), &tone(0, BLOCK)).unwrap();
			driver.skip(BLOCK as u64);
			driver.advance(BLOCK);
			driver.advance(BLOCK);
			assert_eq!(channel.counts().underruns, previous);
			channel.write(driver.position(), &tone(0, 1)).unwrap();
			driver.advance(BLOCK);
			driver.advance(BLOCK);
			assert_eq!(channel.counts().underruns, previous + 1);
		}
	}
}

#[test]
fn a_jump_snaps_late_stretched_audio_to_its_due_position() {
	let (bus, mut driver) = Bus::new(Config::default()).unwrap();
	let strip = Strip::default();
	let mut channel = bus
		.positioned(input(48_000, Layout::Stereo), strip.clone(), MAX_STRETCH)
		.unwrap();
	let mix = bus.mix();
	mix.route(&strip);
	let mut reader = mix.reader();
	driver.skip(100);
	channel.write(0, &constant(0.25, 150, 2)).unwrap();
	channel.write(150, &constant(0.5, 2 * BLOCK, 2)).unwrap();
	driver.skip(49);
	assert_eq!(mixed(&mut driver, &mut reader, &[2], 2), [0.25, 0.5]);
}

#[test]
fn skipping_preserves_a_glide_onto_later_positions() {
	fn run(joined: bool, step: u64, gap: usize, skip: bool) -> Vec<f32> {
		let (bus, mut driver) = Bus::new(Config::default()).unwrap();
		let strip = Strip::default();
		let mut channel = bus
			.positioned(input(48_000, Layout::Stereo), strip.clone(), MAX_STRETCH)
			.unwrap();
		let tap = bus.tap(&strip);
		channel.write(0, &tone(0, 1_920)).unwrap();
		if joined {
			driver.advance(BLOCK);
		}
		channel.write(1_920 + step, &tone(1_920, 3_840)).unwrap();
		if skip {
			driver.skip(gap as u64);
		} else {
			mixed(&mut driver, &mut tap.reader(), &[137], gap);
		}
		mixed(&mut driver, &mut tap.reader(), &[BLOCK], 1_920)
	}

	// Before joining the clock, the ring pads a lead over a hop. During
	// playback it glides through the same step without inserting silence.
	for (joined, step) in [(false, 200), (false, 520), (true, 520)] {
		for gap in [1, 500, 1_000] {
			let actual = run(joined, step, gap, true);
			let expected = run(joined, step, gap, false);
			for (i, (a, b)) in actual.iter().zip(expected).enumerate() {
				assert_eq!(*a, b, "joined {joined}, step {step}, gap {gap}, frame {i}");
			}
		}
	}
}

#[test]
fn a_jump_across_a_wait_leaves_later_writes_to_glide() {
	const STRETCH: Duration = Duration::from_millis(20);
	fn run(skip: bool) -> Vec<f32> {
		let (bus, mut driver) = Bus::new(Config::default()).unwrap();
		let strip = Strip::default();
		let mut channel = bus
			.positioned(input(48_000, Layout::Stereo), strip.clone(), STRETCH)
			.unwrap();
		let tap = bus.tap(&strip);
		channel.write(0, &constant(0.5, 1_920, 2)).unwrap();
		driver.advance(BLOCK);
		// Past the stretch bound, so the ring waits out all 1,500 frames.
		channel.write(3_420, &constant(0.5, 3_840, 2)).unwrap();
		if skip {
			driver.skip(2_000);
		} else {
			mixed(&mut driver, &mut tap.reader(), &[100], 2_000);
		}
		// Only 200 more frames early, which the stretch glides onto.
		channel.write(7_460, &constant(0.5, 1_920, 2)).unwrap();
		mixed(&mut driver, &mut tap.reader(), &[BLOCK], 1_920)
	}

	let skipped = run(true);
	assert!(skipped.iter().all(|&sample| sample != 0.), "waited again");
	assert_eq!(skipped, run(false));
}

#[test]
fn a_jump_that_empties_a_waiting_queue_ends_the_wait() {
	let (bus, mut driver) = Bus::new(Config::default()).unwrap();
	let strip = Strip::default();
	let mut channel = bus
		.positioned(input(48_000, Layout::Stereo), strip.clone(), Duration::from_millis(20))
		.unwrap();
	let tap = bus.tap(&strip);
	channel.write(0, &constant(0.5, 960, 2)).unwrap();
	driver.advance(BLOCK);
	channel.write(2_460, &constant(0.5, 480, 2)).unwrap();
	driver.advance(10);
	driver.skip(2_940 - driver.position());
	assert_eq!(stretched(&bus, &channel, |ring| ring.available()), 0);
	channel.write(2_940, &constant(0.5, 960, 2)).unwrap();
	channel.write(4_100, &constant(0.5, 960, 2)).unwrap();
	let samples = mixed(&mut driver, &mut tap.reader(), &[BLOCK], BLOCK);
	assert!(samples.iter().all(|&sample| sample != 0.), "waited again");
}

#[test]
fn a_jump_past_the_last_write_cuts_a_stretch_in_progress() {
	let (bus, mut driver) = Bus::new(Config::default()).unwrap();
	let strip = Strip::default();
	let mut channel = bus
		.positioned(input(48_000, Layout::Stereo), strip.clone(), MAX_STRETCH)
		.unwrap();
	let tap = bus.tap(&strip);
	let mut reader = tap.reader();
	channel.write(0, &tone(0, 2 * BLOCK)).unwrap();
	// The stretch slows down to bridge to the next write.
	driver.advance(BLOCK + 100);
	ready(&mut reader);
	assert!(stretched(&bus, &channel, |ring| ring.available()) > BLOCK - 100);
	driver.skip((BLOCK - 100) as u64);
	assert_eq!(stretched(&bus, &channel, |ring| ring.available()), 0);
	channel.write(driver.position(), &constant(0.125, BLOCK, 2)).unwrap();
	assert!(all_near(&step(&mut driver, &mut reader), 0.125));
}

#[test]
fn skipping_the_last_delayed_sample_releases_the_source() {
	let (bus, mut driver) = Bus::new(Config::default()).unwrap();
	let (mut channel, strip) = positioned(&bus, Layout::Stereo);
	strip.set_delay(Duration::from_millis(10));
	channel.write(0, &constant(0.5, 1, 2)).unwrap();
	driver.advance(BLOCK);
	drop(channel);
	assert!(!bus.inner.mixer.lock().unwrap().sources.is_empty());
	driver.skip(1);
	assert!(bus.inner.mixer.lock().unwrap().sources.is_empty());
}

#[test]
fn skipping_matches_mixing_and_dropping_the_gap() {
	// Compare the mix and each individual feed, including a stretched write
	// that starts inside the gap and a closed source still playing out.
	fn run(gap: usize, skip: bool) -> Vec<Vec<[f32; 2]>> {
		let (bus, mut driver) = Bus::new(Config::default()).unwrap();
		let (mut live, mic) = source(&bus);
		let (mut exact, strip) = positioned(&bus, Layout::Stereo);
		let late = Strip::default();
		let mut stretched = bus
			.positioned(input(48_000, Layout::Stereo), late.clone(), MAX_STRETCH)
			.unwrap();
		let (mut closed, delayed) = positioned(&bus, Layout::Mono);
		delayed.set_delay(Duration::from_millis(60));
		let mix = bus.mix();
		for source in [&mic, &strip, &late, &delayed] {
			mix.route(source);
		}
		closed.write(0, &constant(0.25, BLOCK, 1)).unwrap();
		driver.advance(BLOCK);
		drop(closed);
		live.write(&tone(0, 4_800)).unwrap();
		exact.write(driver.position(), &tone(0, 6_000)).unwrap();
		// Leave at least two hops and a read past the comparison, so the
		// stretch has no reason to bridge at a block-dependent boundary.
		stretched.write(driver.position() + 123, &tone(0, 8_000)).unwrap();

		if skip {
			driver.skip(gap as u64);
		} else {
			let mut left = gap;
			while left > 0 {
				let chunk = left.min(137);
				driver.advance(chunk);
				left -= chunk;
			}
		}
		assert_eq!(driver.position(), (BLOCK + gap) as u64);
		assert_eq!(
			bus.inner.mixer.lock().unwrap().sources.contains_key(&key(&delayed)),
			gap < 2_880
		);
		let taps = [bus.tap(&mic), bus.tap(&strip), bus.tap(&late)];
		let [mut a, mut b, mut c] = taps.each_ref().map(Tap::reader);
		read_all(
			&mut driver,
			&mut [&mut mix.reader(), &mut a, &mut b, &mut c],
			&[127, BLOCK],
			3_000,
		)
	}

	for gap in [0, 61, 123, 333, 2_401, 2_879, 2_880, 12_000] {
		let skipped = run(gap, true);
		let mixed = run(gap, false);
		for (i, (actual, expected)) in skipped.iter().zip(&mixed).enumerate().rev() {
			for (frame, (a, b)) in actual.iter().zip(expected).enumerate() {
				assert_eq!(a, b, "gap {gap}, output {i}, frame {frame}");
			}
		}
	}
}

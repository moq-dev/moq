use super::*;

const STEREO: usize = 2;

/// A read whose device callback is `out` alone.
fn pull(cons: &mut Consumer, out: &mut [f32], now: Instant) -> Read {
	let frames = out.len() / STEREO;
	cons.read_at(out, now, frames, frames)
}

fn queue(input_rate: u32, output_rate: u32, capacity: Duration) -> (Producer, Consumer) {
	let (prod, cons) = channel(
		STEREO,
		input_rate,
		output_rate,
		Config {
			latency: Duration::from_millis(50),
			capacity,
			correction: Correction::Fixed {
				pad: false,
				trim: false,
			},
			comfort: true,
		},
	);
	cons.start();
	(prod, cons)
}

/// Race clock and utterance changes against a device callback. Rendezvous
/// every four packets so neither side can run the whole stream on its own.
#[test]
fn concurrent_callbacks_preserve_frames_through_writer_teardown() {
	let (mut prod, mut cons, _) = tone(48_000, Duration::from_millis(50));
	let base = prod.base;
	let packet = |n: u8| [f32::from(n) / 128.0; 480 * STEREO];
	let at = |n: u8| base + Duration::from_millis(u64::from(n) * 10);
	// Prime two batches so even a reader running first leaves 40 ms queued.
	for n in 1..=8 {
		assert_eq!(prod.push(&packet(n)), Push::Ok);
	}
	assert_eq!(cons.read(&mut [0.0; LATENCY * STEREO]), Read::Ok);
	prod.due(at(8), Duration::ZERO);

	std::thread::scope(|scope| {
		let (sent, batches) = std::sync::mpsc::sync_channel(0);
		scope.spawn(move || {
			for n in 9..=80 {
				if n % 4 == 1 {
					sent.send(()).unwrap();
				}
				let latency = Duration::from_millis(if n % 2 == 0 { 20 } else { 40 });
				assert!(prod.set_latency(latency));
				prod.silence();
				prod.resume();
				assert_eq!(prod.push(&packet(n)), Push::Ok);
				// Follow the clock without stretching the samples being compared.
				prod.due(at(n), Duration::ZERO);
			}
			assert!(prod.flush());
		});

		for n in 1..=72 {
			if n % 4 == 1 {
				batches.recv().unwrap();
			}
			let mut out = [f32::NAN; 240 * STEREO];
			assert_eq!(pull(&mut cons, &mut out, at(n - 1)), Read::Ok);
			assert_eq!(out, packet(n)[..out.len()]);
			assert_eq!(cons.discard(240), 240);
		}
	});

	// Dropping the writer leaves the last two batches available in order.
	for n in 73..=80 {
		let mut out = [f32::NAN; 480 * STEREO];
		assert_eq!(pull(&mut cons, &mut out, at(n - 1)), Read::Ok);
		assert_eq!(out, packet(n));
	}
	assert_eq!(cons.available(), 0);
}

/// Output frames the next chunk needs, or one frame when nothing converts.
fn next_chunk(prod: &Producer) -> usize {
	prod.convert
		.as_ref()
		.map_or(1, |convert| convert.resampler.output_frames_next())
}

/// A write far larger than the queue fills it as far as whole chunks fit and
/// drops the rest, whichever way the rate converts. Counting free output as
/// input frames gets this wrong one way or the other.
#[test]
fn a_large_write_fills_the_queue_in_either_direction() {
	for (input_rate, output_rate) in [(44_100, 48_000), (48_000, 44_100), (8_000, 48_000), (96_000, 48_000)] {
		let (mut prod, _cons) = queue(input_rate, output_rate, Duration::from_secs(1));
		let frames = input_rate as usize * 4;
		let push = prod.push(&vec![0.25; frames * STEREO]);
		let Push::Overflow { accepted } = push else {
			panic!("{input_rate}->{output_rate}: {push:?}");
		};

		let room = prod.ring.vacant_len() / STEREO;
		assert!(
			room < next_chunk(&prod),
			"{input_rate}->{output_rate}: {room} frames left free"
		);
		// The queue holds a second of output, so it admits about a second of
		// input, whatever the input's rate.
		let admitted = accepted as f64 / input_rate as f64;
		assert!(
			(0.9..=1.0).contains(&admitted),
			"{input_rate}->{output_rate}: {admitted} s"
		);
	}
}

/// Rates a catalog can declare, far from the reader's, still convert:
/// one input frame can be a second of output, and a second of output can
/// take millions of input frames.
#[test]
fn extreme_ratios_convert_in_either_direction() {
	for (input_rate, frames) in [(1, 8), (49, 200), (4_000_000_000, 4_000_000)] {
		let (mut prod, mut cons) = queue(input_rate, 48_000, Duration::from_secs(20));
		assert_eq!(prod.push(&vec![0.25; frames * STEREO]), Push::Ok, "{input_rate} Hz");
		assert!(prod.flush(), "{input_rate} Hz");

		// Count frames past half amplitude, where the resampled edges cross,
		// so the count is the input's duration at the output rate.
		let want = frames as u64 * 48_000 / input_rate as u64;
		let mut out = vec![0.0; cons.available() * STEREO];
		assert_eq!(cons.read(&mut out), Read::Ok);
		let heard = out
			.as_chunks::<STEREO>()
			.0
			.iter()
			.filter(|frame| frame[0] > 0.125)
			.count() as u64;
		assert!(
			heard.abs_diff(want) <= 1,
			"{input_rate} Hz: heard {heard} of {want} frames"
		);
	}
}

/// A queue shorter than one chunk's output grows to admit it, rather than
/// dropping every chunk of an input too slow to fill one in 20 ms.
#[test]
fn a_chunk_longer_than_the_capacity_is_heard() {
	let (mut prod, mut cons) = channel(
		STEREO,
		1,
		48_000,
		Config {
			latency: Duration::from_millis(50),
			capacity: Duration::from_millis(200),
			correction: Correction::Fixed { pad: false, trim: true },
			comfort: true,
		},
	);
	cons.start();
	// The sub-audio interpolation filter lags its input by a few frames, which at 1 Hz is
	// seconds, so only the last second is past it.
	let mut out = vec![0.0; 48_000 * STEREO];
	for second in 0..6 {
		assert_eq!(prod.push(&[0.25; STEREO]), Push::Ok, "second {second}");
		let read = cons.read(&mut out);
		assert!(!matches!(read, Read::Trimmed { .. }), "second {second}: {read:?}");
	}
	assert!(out.iter().all(|&sample| sample > 0.125), "the last second is silent");
}

/// Writes before the reader starts are dropped rather than played late, and
/// a reader sees silence until the writer starts.
#[test]
fn neither_end_queues_for_an_absent_other() {
	let (mut prod, mut cons) = channel(
		STEREO,
		48_000,
		48_000,
		Config {
			latency: Duration::from_millis(10),
			capacity: Duration::from_millis(100),
			correction: Correction::Fixed {
				pad: false,
				trim: false,
			},
			comfort: true,
		},
	);
	assert_eq!(prod.push(&[0.5; 2 * STEREO]), Push::NotReady);
	let mut out = [1.0; 4 * STEREO];
	assert_eq!(cons.read(&mut out), Read::NotReady);
	assert_eq!(out, [0.0; 4 * STEREO], "primed with silence");

	let (mut prod, mut cons) = queue(48_000, 48_000, Duration::from_millis(100));
	assert_eq!(cons.available(), 0);
	assert_eq!(cons.read(&mut out), Read::NotReady);
	assert_eq!(prod.push(&[0.5; 2 * STEREO]), Push::Ok);
	assert_eq!(cons.available(), 2400 + 2);
}

/// Padding refills a queue that ran low to its latency, and trimming drains
/// one that ran high back down to it.
#[test]
fn corrections_return_to_the_latency() {
	let (mut prod, mut cons) = channel(
		STEREO,
		48_000,
		48_000,
		Config {
			latency: Duration::from_millis(10),
			capacity: Duration::from_millis(100),
			correction: Correction::Fixed { pad: true, trim: true },
			comfort: true,
		},
	);
	cons.start();
	assert_eq!(prod.push(&[]), Push::Ok);
	let mut out = vec![0.0; 400 * STEREO];
	assert_eq!(cons.read(&mut out), Read::Ok);
	assert_eq!(prod.push(&[0.5; STEREO]), Push::Padded { frames: 480 - 81 });
	assert_eq!(cons.available(), 480);

	assert_eq!(prod.push(&vec![0.5; 3800 * STEREO]), Push::Ok);
	assert_eq!(cons.read(&mut out), Read::Trimmed { frames: 3880 - 480 });
	assert_eq!(cons.trimmed(), 3880 - 480);
	assert_eq!(cons.skips(), 1);
	assert_eq!(cons.available(), 480);
}

/// A trim that reaches into the startup silence counts only what was pushed.
#[test]
fn a_trim_counts_no_startup_silence() {
	let (mut prod, mut cons) = channel(
		STEREO,
		48_000,
		48_000,
		Config {
			latency: Duration::from_millis(10),
			capacity: Duration::from_millis(100),
			correction: Correction::Fixed { pad: false, trim: true },
			comfort: true,
		},
	);
	cons.start();
	assert_eq!(prod.push(&vec![0.5; 4000 * STEREO]), Push::Ok);
	let mut out = vec![0.0; 128 * STEREO];
	// 352 of the 480 startup frames are left behind the 128 read.
	assert_eq!(cons.read(&mut out), Read::Trimmed { frames: 4352 - 480 });
	assert_eq!(cons.trimmed(), 4352 - 480 - 352);
}

/// Construction allocates for the reader's rate and the queue's channels,
/// never for a declared input rate.
#[test]
fn allocation_follows_the_output_rate() {
	let second = 48_000 * STEREO * size_of::<f32>();
	let mut baseline = None;
	for input_rate in [44_100, 1, 49, 8_000, 96_000, 4_000_000_000] {
		let (_, stats) = crate::allocation::measure(|| queue(input_rate, 48_000, Duration::from_secs(1)));
		let baseline = *baseline.get_or_insert(stats.bytes);
		// One chunk is at most 20 ms of input, or one frame below 50 Hz, which
		// is at most a second of output: held once to convert into, and twice
		// in the room the queue keeps for it.
		assert!(
			stats.bytes <= baseline + 3 * second,
			"{input_rate} Hz allocated {} bytes, baseline {baseline}",
			stats.bytes
		);
	}
}

/// A stretching queue fed 20 ms of a 200 Hz tone every `interval`
/// microseconds against a 10 ms device period.
fn tone(rate: u32, latency: Duration) -> (Producer, Consumer, Vec<f32>) {
	let (prod, cons) = channel(
		2,
		rate,
		rate,
		Config {
			latency,
			capacity: Duration::from_secs(3),
			correction: Correction::Stretch,
			comfort: true,
		},
	);
	cons.start();
	let mut pcm = vec![0.0; rate as usize / 50 * 2];
	for (i, frame) in pcm.as_chunks_mut::<2>().0.iter_mut().enumerate() {
		frame.fill((i as f32 * std::f32::consts::TAU * 200.0 / rate as f32).sin() * 0.25);
	}
	(prod, cons, pcm)
}

/// Packets on a clock that drifts from the device's, each due one target
/// after it arrives. The queue plays onto that clock, in either direction
/// of drift, and onto it again after the target rises (slowing down rather
/// than parking) or falls (speeding up rather than skipping). Without a
/// clock, the target alone is where it settles.
#[test]
fn stretch_plays_onto_the_clock_through_drift_and_target_changes() {
	for clocked in [true, false] {
		for rate in [8_000, 44_100, 48_000, 96_000] {
			for interval in [19_960u64, 20_040] {
				let (mut prod, mut cons, pcm) = tone(rate, Duration::from_millis(80));
				let base = prod.base;
				let mut out = vec![0.0; rate as usize / 100 * 2];
				let mut arrival = 0;
				let mut target = Duration::from_millis(80);
				for tick in 0..9000u64 {
					if tick == 3000 || tick == 6000 {
						target = Duration::from_millis(if tick == 3000 { 120 } else { 60 });
						assert!(prod.set_latency(target));
					}
					while arrival <= tick * 10_000 {
						assert_eq!(prod.push(&pcm), Push::Ok);
						if clocked {
							prod.due(base + Duration::from_micros(arrival) + target, Duration::from_secs(2));
						}
						arrival += interval;
					}
					let now = base + Duration::from_millis(tick * 10);
					let (status, allocations) = crate::allocation::measure(|| pull(&mut cons, &mut out, now));
					assert_eq!(allocations.operations, 0, "callback allocated");
					assert_eq!(status, Read::Ok, "{rate} Hz, {interval} us, tick {tick}");
					if tick % 3000 > 500 {
						let target = target.as_secs_f64() * 1000.0;
						let buffered = prod.buffered().as_secs_f64() * 1000.0;
						assert!(
							(target - 40.0..=target + 40.0).contains(&buffered),
							"{rate} Hz tick {tick}: {buffered} ms, target {target}"
						);
						if clocked {
							let lag = cons.lag(0).0 as f64 * 1000.0 / rate as f64;
							assert!(
								lag.abs() <= 20.0,
								"{rate} Hz {interval} us tick {tick}: {lag} ms behind"
							);
						}
					}
				}
				assert_eq!(cons.skips(), 0);
			}
		}
	}
}

/// A 300 ms stall runs the queue dry. It resumes on one window and a device
/// period rather than its target, then slows down to rebuild the target,
/// falling behind the clock without running dry again. Media that keeps
/// arriving that late leaves it there; media that arrives in a burst once
/// the stall clears lets it speed back onto the clock.
#[test]
fn a_stall_resumes_early_and_catches_up_once_the_buffer_returns() {
	for burst in [false, true] {
		let rate = 48_000;
		let (mut prod, mut cons, pcm) = tone(rate, Duration::from_millis(80));
		let base = prod.base;
		let target = Duration::from_millis(80);
		let mut out = vec![0.0; 480 * 2];
		let mut underruns = Vec::new();
		let mut lag = 0.0;
		let mut sent = 0;
		for tick in 0..1500u64 {
			let now = tick * 10;
			// Packets sent every 20 ms, each due one target after it is sent.
			// From 1000 ms they arrive 300 ms late, or all at 1300 ms and
			// on time after.
			let arrival = |sent: u64| match sent {
				..1000 => sent,
				_ if burst => sent.max(1300),
				_ => sent + 300,
			};
			while arrival(sent) <= now {
				assert_eq!(prod.push(&pcm), Push::Ok);
				prod.due(base + Duration::from_millis(sent) + target, Duration::from_secs(2));
				sent += 20;
			}
			let read = pull(&mut cons, &mut out, base + Duration::from_millis(now));
			if matches!(read, Read::Underflow { .. }) {
				underruns.push(now);
			}
			lag = cons.lag(0).0 as f64 * 1000.0 / rate as f64;
		}
		// Running dry once the buffer drains, until a cushion arrives: two
		// packets rather than the four of the target.
		assert!(
			underruns.iter().all(|&at| (1040..1330).contains(&at)),
			"{burst}: {underruns:?}"
		);
		if burst {
			assert!(lag.abs() <= 20.0, "back on the clock, {lag} ms behind");
		} else {
			assert!(
				(250.0..1000.0).contains(&lag),
				"settled behind the clock, {lag} ms behind"
			);
		}
		assert_eq!(cons.skips(), 0);
	}
}

/// Audio trailing the clock by more than its bound skips onto it; less than
/// that is the stretch's to catch up.
#[test]
fn only_audio_past_the_bound_skips() {
	let rate = 48_000;
	let (mut prod, mut cons, pcm) = tone(rate, Duration::from_millis(10));
	let base = prod.base;
	let mut out = vec![0.0; 480 * 2];
	// Two seconds queued behind the 10 ms prime, played on time through the
	// prime and the first 10 ms of audio, which joins the clock.
	for _ in 0..100 {
		assert_eq!(prod.push(&pcm), Push::Ok);
	}
	let bound = Duration::from_millis(300);
	prod.due(base + Duration::from_millis(2010), bound);
	assert_eq!(pull(&mut cons, &mut out, base), Read::Ok);
	assert_eq!(pull(&mut cons, &mut out, base + Duration::from_millis(10)), Read::Ok);
	// Now due 500 ms earlier: the reader trails by 500 ms.
	let due = base + Duration::from_millis(1510);
	prod.due(due, Duration::from_millis(510));
	assert_eq!(pull(&mut cons, &mut out, base + Duration::from_millis(20)), Read::Ok);
	assert_eq!(cons.skips(), 0, "within the bound is the stretch's");
	prod.due(due, Duration::from_millis(490));
	let read = pull(&mut cons, &mut out, base + Duration::from_millis(30));
	let Read::Trimmed { frames } = read else {
		panic!("{read:?}");
	};
	// Onto the clock, not back to the bound.
	assert!((23_520..=24_480).contains(&frames), "{frames} frames trimmed");
	assert!(cons.lag(0).0.abs() <= 480, "lag {}", cons.lag(0).0);
	// A zero stretch has no bound: whatever trails the clock goes, here
	// what is due before the second the end is due at.
	prod.due(base + Duration::from_secs(1), Duration::ZERO);
	let read = pull(&mut cons, &mut out, base + Duration::from_millis(40));
	assert!(matches!(read, Read::Trimmed { .. }), "{read:?}");
	assert!(cons.lag(0).0 <= 0);
	assert_eq!(cons.skips(), 2);
	let left = cons.available() as f64 * 1000.0 / rate as f64;
	assert!((940.0..960.0).contains(&left), "{left} ms left");
}

/// Right after a splice repeats audio, the stretch holds more than a window
/// past the playhead, and the crossfade may still be playing, so a snap past
/// a short bound can start inside it: it still lands on the clock.
#[test]
fn a_snap_lands_on_the_clock_from_inside_a_crossfade() {
	let rate = 48_000;
	let read = 128;
	for jump in 0..150 {
		let (mut prod, mut cons, _) = tone(rate, Duration::from_millis(10));
		// A 50 Hz tone, whose 20 ms period is one packet and where a
		// slowdown splices.
		let pcm: Vec<f32> = (0..960)
			.flat_map(|i| [(i as f32 * std::f32::consts::TAU * 50.0 / rate as f32).sin() * 0.25; 2])
			.collect();
		for _ in 0..100 {
			assert_eq!(prod.push(&pcm), Push::Ok);
		}
		let base = prod.base;
		let bound = Duration::from_millis(30);
		let mut out = vec![0.0; read * 2];
		let mut due = base + Duration::from_millis(2010);
		prod.due(due, bound);
		let mut now = base;
		let step = Duration::from_secs_f64(read as f64 / rate as f64);
		// Through the prime, which joins the clock.
		while now < base + Duration::from_millis(20) {
			assert_eq!(pull(&mut cons, &mut out, now), Read::Ok);
			now += step;
		}
		// 25 ms ahead of the clock: slowing down, under the snap.
		due += Duration::from_millis(25);
		prod.due(due, bound);
		for _ in 0..jump {
			assert_eq!(pull(&mut cons, &mut out, now), Read::Ok);
			now += step;
		}
		// Then 35 ms behind it: past the 30 ms bound and window.
		let lag = cons.lag(0).0;
		due -= Duration::from_secs_f64((35 * rate as i64 / 1000 - lag) as f64 / rate as f64);
		prod.due(due, bound);
		let read = pull(&mut cons, &mut out, now);
		assert!(matches!(read, Read::Trimmed { .. }), "jump {jump}: {read:?}");
		let lag = cons.lag(0).0 + 128;
		assert!(lag.abs() <= 2, "jump {jump}: {lag} frames off the clock");
	}
}

/// Without a clock, a level up to a window past the bound is the stretch's
/// to play down; past that it skips back to the bound, so a writer hovering
/// at the bound never skips a few frames every callback.
#[test]
fn without_a_clock_only_a_window_past_the_bound_skips() {
	let rate = 48_000;
	let (mut prod, mut cons, pcm) = tone(rate, Duration::from_millis(10));
	let base = prod.base;
	let window = cons.stretch.as_ref().unwrap().window;
	let mut out = vec![0.0; 480 * 2];
	// Fill to `lag` frames past the target, in slices of the tone.
	let fill = |prod: &mut Producer, cons: &Consumer, lag: i64| {
		let mut left = (lag - cons.lag(0).0) as usize;
		while left > 0 {
			let frames = left.min(pcm.len() / 2);
			assert_eq!(prod.push(&pcm[..frames * 2]), Push::Ok);
			left -= frames;
		}
	};
	let bound = cons.lag(0).1;
	fill(&mut prod, &cons, bound + window as i64 / 2);
	assert_eq!(pull(&mut cons, &mut out, base), Read::Ok);
	assert_eq!(cons.skips(), 0, "within a window past the bound is the stretch's");

	fill(&mut prod, &cons, bound + 2 * window as i64);
	let read = pull(&mut cons, &mut out, base + Duration::from_millis(10));
	assert!(matches!(read, Read::Trimmed { .. }), "{read:?}");
	assert_eq!(cons.skips(), 1);
	let lag = cons.lag(0).0;
	assert!(
		(bound - 480..=bound).contains(&lag),
		"back to the bound {bound}, at {lag}"
	);
}

/// A reader ahead of the clock within its bound is the stretch's to slow
/// down onto; past it, as a target rise leaves it, it pads silence until the
/// clock reaches it, dropping nothing.
#[test]
fn audio_ahead_past_the_bound_pads_onto_the_clock() {
	let rate = 48_000;
	let (mut prod, mut cons, pcm) = tone(rate, Duration::from_millis(10));
	let base = prod.base;
	let mut out = vec![0.0; 480 * 2];
	for _ in 0..100 {
		assert_eq!(prod.push(&pcm), Push::Ok);
	}
	let bound = Duration::from_millis(200);
	prod.due(base + Duration::from_millis(2010), bound);
	assert_eq!(pull(&mut cons, &mut out, base), Read::Ok);
	assert_eq!(pull(&mut cons, &mut out, base + Duration::from_millis(10)), Read::Ok);
	let mut now = base + Duration::from_millis(20);

	// 100 ms ahead: within the bound, so audio keeps playing.
	prod.due(base + Duration::from_millis(2110), bound);
	assert_eq!(pull(&mut cons, &mut out, now), Read::Ok);
	assert!(out.iter().any(|sample| *sample != 0.0));
	now += Duration::from_millis(10);

	// 300 ms ahead: silence until the clock reaches the reader.
	prod.due(base + Duration::from_millis(2310), bound);
	let available = cons.available();
	let lead = -cons.lag(0).0;
	// The 10 ms it played since add to the 300.
	assert!((14_400..=15_360).contains(&lead), "{lead} frames ahead");
	let mut padded = 0;
	loop {
		assert_eq!(pull(&mut cons, &mut out, now), Read::Ok);
		now += Duration::from_millis(10);
		if out.iter().any(|sample| *sample != 0.0) {
			break;
		}
		padded += 1;
		assert!(padded <= 32, "never caught up");
	}
	assert!(padded >= 30, "padded {padded} reads");
	assert!(cons.available() <= available, "padding plays nothing written");
	assert_eq!(cons.skips(), 0);
	assert!(cons.lag(0).0.abs() <= 480, "lag {}", cons.lag(0).0);
}

/// A finished queue plays out its whole tail, but a tail ahead of the clock
/// still waits for it in silence rather than playing early.
#[test]
fn a_finished_tail_ahead_of_the_clock_pads_onto_it() {
	let rate = 48_000;
	let (mut prod, mut cons, pcm) = tone(rate, Duration::from_millis(10));
	let base = prod.base;
	let mut out = vec![0.0; 480 * 2];
	for _ in 0..100 {
		assert_eq!(prod.push(&pcm), Push::Ok);
	}
	prod.flush();
	let bound = Duration::from_millis(200);
	prod.due(base + Duration::from_millis(2010), bound);
	assert_eq!(pull(&mut cons, &mut out, base), Read::Ok);
	let mut now = base + Duration::from_millis(10);

	prod.due(base + Duration::from_millis(2310), bound);
	let mut padded = 0;
	loop {
		assert_eq!(pull(&mut cons, &mut out, now), Read::Ok);
		now += Duration::from_millis(10);
		if out.iter().any(|sample| *sample != 0.0) {
			break;
		}
		padded += 1;
		assert!(padded <= 32, "never caught up");
	}
	assert!(padded >= 29, "padded {padded} reads");
	assert_eq!(cons.skips(), 0);
}

/// An underrun leaves a refill pending that a finished queue never runs, so
/// its final burst must still wait for the clock.
#[test]
fn a_finished_tail_after_an_underrun_pads_onto_the_clock() {
	let rate = 48_000;
	let (mut prod, mut cons, pcm) = tone(rate, Duration::from_millis(10));
	let base = prod.base;
	let mut out = vec![0.0; 480 * 2];
	// 20 ms pushes: 600 ms due from 10 ms on.
	for _ in 0..30 {
		assert_eq!(prod.push(&pcm), Push::Ok);
	}
	let bound = Duration::from_millis(200);
	prod.due(base + Duration::from_millis(610), bound);
	let mut now = base;
	let mut underran = false;
	for _ in 0..90 {
		let read = pull(&mut cons, &mut out, now);
		now += Duration::from_millis(10);
		if matches!(read, Read::Underflow { .. }) {
			underran = true;
			break;
		}
	}
	assert!(underran, "never ran dry");

	// The final 600 ms burst starts 300 ms past the reader.
	for _ in 0..30 {
		assert_eq!(prod.push(&pcm), Push::Ok);
	}
	prod.flush();
	prod.due(now + Duration::from_millis(900), bound);
	let mut padded = 0;
	loop {
		pull(&mut cons, &mut out, now);
		now += Duration::from_millis(10);
		if out.iter().any(|sample| *sample != 0.0) {
			break;
		}
		padded += 1;
		assert!(padded <= 40, "never caught up");
	}
	assert!(padded >= 25, "padded {padded} reads");
	assert_eq!(cons.skips(), 0);
}

/// A zero stretch plays what was written unaltered: a lag under a window
/// that the stretch would speed through stays, more skips onto the clock,
/// and a reader more than a window ahead of it pads silence until the clock
/// reaches it.
#[test]
fn a_zero_stretch_skips_or_pads_onto_the_clock() {
	let rate = 48_000;
	let (mut prod, mut cons, pcm) = tone(rate, Duration::from_millis(10));
	let base = prod.base;
	let mut out = vec![0.0; 480 * 2];
	for _ in 0..100 {
		assert_eq!(prod.push(&pcm), Push::Ok);
	}
	// Two seconds queued on the clock, which the reader joins through the
	// prime, then trailing it by 20 ms: deep enough for the stretch to speed
	// through, short of a window.
	prod.due(base + Duration::from_millis(2010), Duration::ZERO);
	let mut heard = Vec::new();
	let mut now = base;
	for tick in 0..50 {
		if tick == 2 {
			prod.due(base + Duration::from_millis(1990), Duration::ZERO);
		}
		assert_eq!(pull(&mut cons, &mut out, now), Read::Ok);
		heard.extend_from_slice(&out);
		now += Duration::from_millis(10);
	}
	assert_eq!(cons.accelerated(), 0);
	assert_eq!(cons.skips(), 0);
	// The 10 ms prime, then the tone exactly as written.
	assert!(heard[..480 * 2].iter().all(|sample| *sample == 0.0));
	let written = pcm.iter().cycle();
	assert!(
		heard[480 * 2..]
			.iter()
			.zip(written)
			.all(|(heard, written)| heard == written)
	);

	// 100 ms more behind the clock skips onto it, the 20 ms included.
	prod.due(base + Duration::from_millis(1890), Duration::ZERO);
	assert_eq!(pull(&mut cons, &mut out, now), Read::Trimmed { frames: 5760 });
	now += Duration::from_millis(10);

	// 50 ms ahead of it pads silence until the clock reaches the reader.
	prod.due(base + Duration::from_millis(1940), Duration::ZERO);
	let available = cons.available();
	for _ in 0..5 {
		assert_eq!(pull(&mut cons, &mut out, now), Read::Ok);
		assert!(out.iter().all(|sample| *sample == 0.0));
		now += Duration::from_millis(10);
	}
	assert_eq!(cons.available(), available, "padding plays nothing written");
	assert_eq!(pull(&mut cons, &mut out, now), Read::Ok);
	assert!(out.iter().any(|sample| *sample != 0.0));
	assert_eq!((cons.accelerated(), cons.skips()), (0, 1));
}

/// A clock moved ahead within the bound, however it moved, is caught up by
/// speeding up.
#[test]
fn a_fallen_target_is_caught_up_by_speeding_up() {
	let rate = 48_000;
	let (mut prod, mut cons, pcm) = tone(rate, Duration::from_millis(200));
	let base = prod.base;
	let mut out = vec![0.0; 480 * 2];
	for _ in 0..100 {
		assert_eq!(prod.push(&pcm), Push::Ok);
	}
	// On time, through the 200 ms prime, which joins the clock.
	let late = Duration::from_secs(2);
	prod.due(base + Duration::from_millis(2200), late);
	let mut now = base;
	for _ in 0..25 {
		assert_eq!(pull(&mut cons, &mut out, now), Read::Ok);
		now += Duration::from_millis(10);
	}
	// The clock moves 100 ms ahead as the target falls.
	assert!(prod.set_latency(Duration::from_millis(100)));
	prod.due(base + Duration::from_millis(2100), late);
	assert_eq!(pull(&mut cons, &mut out, now), Read::Ok);
	let lag = cons.lag(0).0 as f64 * 1000.0 / rate as f64;
	assert!(lag >= 90.0, "{lag} ms behind");
	for _ in 0..50 {
		now += Duration::from_millis(10);
		assert_eq!(pull(&mut cons, &mut out, now), Read::Ok);
	}
	assert_eq!(cons.skips(), 0);
	assert!(cons.accelerated() > 0);
}

/// A refill after an underrun waits for the whole device callback, not
/// the slice of it one read fills.
#[test]
fn a_refill_waits_for_the_whole_callback() {
	let rate = 48_000;
	let (mut prod, mut cons, pcm) = tone(rate, Duration::from_millis(100));
	let mut out = vec![0.0; 1024 * 2];
	let callback = 4096;
	assert_eq!(prod.push(&pcm), Push::Ok);
	let now = host();
	while !matches!(cons.read_at(&mut out, now, callback, callback), Read::Underflow { .. }) {}
	// 60 ms covers one window and a slice, but not the 85 ms callback.
	for _ in 0..3 {
		assert_eq!(prod.push(&pcm), Push::Ok);
	}
	assert_eq!(
		cons.read_at(&mut out, now, callback, callback),
		Read::Underflow { frames: 0 }
	);
	for _ in 0..2 {
		assert_eq!(prod.push(&pcm), Push::Ok);
	}
	assert_eq!(cons.read_at(&mut out, now, callback, callback), Read::Ok);
}

/// Nothing trailing the clock was heard before the first audio plays on
/// it, so a join lands on the clock past a backlog the bound would keep.
#[test]
fn a_join_lands_on_the_clock() {
	let rate = 48_000;
	let (mut prod, mut cons, pcm) = tone(rate, Duration::from_millis(10));
	let base = prod.base;
	let mut out = vec![0.0; 480 * 2];
	for _ in 0..100 {
		assert_eq!(prod.push(&pcm), Push::Ok);
	}
	// All due at 10 ms, inside a 1970 ms bound.
	prod.due(base + Duration::from_millis(10), Duration::from_millis(1970));
	let read = pull(&mut cons, &mut out, base);
	assert!(matches!(read, Read::Trimmed { .. }), "{read:?}");
	assert_eq!(cons.skips(), 1);
	assert!(cons.lag(0).0 <= 0);
}

/// A join that snaps through the prime plays received audio in that same
/// read, so a lag the next read finds is the stretch's: snapping again would
/// jump over audio just heard, a click right after onset.
#[test]
fn a_join_snaps_once() {
	let rate = 48_000;
	let (mut prod, mut cons, pcm) = tone(rate, Duration::from_millis(10));
	let base = prod.base;
	let mut out = vec![0.0; 480 * 2];
	for _ in 0..100 {
		assert_eq!(prod.push(&pcm), Push::Ok);
	}
	let bound = Duration::from_millis(1970);
	// Two seconds queued, the last due in one: a join a second behind.
	prod.due(base + Duration::from_secs(1), bound);
	let read = pull(&mut cons, &mut out, base);
	assert!(matches!(read, Read::Trimmed { .. }), "{read:?}");
	assert!(out.iter().any(|&sample| sample != 0.0), "the join played no audio");
	// The writer's next anchor has the reader trailing by 16 ms, past a hop
	// but well inside the bound.
	prod.due(base + Duration::from_millis(984), bound);
	assert!(cons.lag(480).0 > crate::stretch::hop(rate) as i64);
	assert_eq!(pull(&mut cons, &mut out, base + Duration::from_millis(10)), Read::Ok);
	assert_eq!(cons.skips(), 1, "snapped again over audio already heard");
}

/// A join that snaps through every received frame leaves nothing to play,
/// yet still lands on the clock: audio that keeps arriving a little late is
/// the stretch's to catch up, not snapped away packet after packet.
#[test]
fn a_join_that_drains_the_queue_still_joins() {
	let rate = 48_000;
	let (mut prod, mut cons, pcm) = tone(rate, Duration::from_millis(10));
	let base = prod.base;
	let bound = Duration::from_millis(100);
	let mut out = vec![0.0; 480 * 2];
	// A 20 ms packet that ended 20 ms ago: the join discards all of it.
	assert_eq!(prod.push(&pcm), Push::Ok);
	prod.due(base - Duration::from_millis(20), bound);
	pull(&mut cons, &mut out, base);
	assert_eq!(cons.skips(), 1);
	// The next packet trails by 30 ms when read: past a window, inside the bound.
	assert_eq!(prod.push(&pcm), Push::Ok);
	prod.due(base, bound);
	pull(&mut cons, &mut out, base + Duration::from_millis(10));
	assert_eq!(cons.skips(), 1, "snapped away a packet inside the bound");
	assert!(
		out.iter().any(|&sample| sample != 0.0),
		"the late packet played nothing"
	);
}

/// Reads are placed where they sound, so the queue holds the target less
/// the device's delay, though never less than the callback being read.
#[test]
fn the_device_delay_comes_off_the_target_the_queue_holds() {
	let rate = 48_000;
	let (mut prod, mut cons, pcm) = tone(rate, Duration::from_millis(100));
	let base = prod.base;
	assert_eq!(prod.push(&pcm), Push::Ok);
	let mut out = vec![0.0; 480 * 2];
	// The unclocked bound is three quarters of the headroom above the target.
	let capacity = cons.ring.capacity().get() / 2;
	cons.heard(1_440);
	pull(&mut cons, &mut out, base);
	assert_eq!(cons.lag(0).1, ((capacity - (4_800 - 1_440)) * 3 / 4) as i64);
	// A resume tops the queue up to as much, so the next utterance sounds one target out.
	assert_eq!(prod.shared.queue(), 4_800 - 1_440);
	cons.heard(48_000);
	pull(&mut cons, &mut out, base);
	assert_eq!(cons.lag(0).1, ((capacity - 480) * 3 / 4) as i64);
}

#[test]
fn staged_audio_is_buffered_and_finish_drains_it() {
	let (mut prod, mut cons) = channel(
		2,
		48_000,
		48_000,
		Config {
			latency: Duration::from_millis(50),
			capacity: Duration::from_secs(1),
			correction: Correction::Stretch,
			comfort: true,
		},
	);
	cons.start();
	assert_eq!(prod.push(&vec![0.25; 4800 * 2]), Push::Ok);
	let mut out = [0.0; 128 * 2];
	assert_eq!(cons.read(&mut out), Read::Ok);
	assert_eq!(
		prod.buffered(),
		Duration::from_secs_f64(cons.available() as f64 / 48_000.0)
	);
	assert!(prod.flush());
	let mut frames = 0;
	while cons.available() > 0 {
		let before = cons.available();
		cons.read(&mut out);
		frames += before - cons.available();
	}
	assert_eq!(frames, 7200 - 128, "finish never extends the tail");
	assert_eq!(cons.read(&mut out), Read::Underflow { frames: 0 });
}

#[test]
fn a_declared_end_drains_its_tail_unstretched() {
	let (mut prod, mut cons) = channel(
		2,
		48_000,
		48_000,
		Config {
			latency: Duration::from_millis(50),
			capacity: Duration::from_secs(1),
			correction: Correction::Stretch,
			comfort: true,
		},
	);
	cons.start();
	// Twice the target, so the tail drains through it: without the end it
	// would expand there, toward a target nothing will refill.
	assert_eq!(prod.push(&vec![0.25; 4800 * 2]), Push::Ok);
	prod.silence();
	let mut out = [0.0; 128 * 2];
	let mut reads = 0;
	while cons.available() > 0 {
		cons.read(&mut out);
		reads += 1;
	}
	assert_eq!(reads, 7200usize.div_ceil(128), "a declared end never extends the tail");
}

#[test]
fn recovery_waits_for_received_pcm_without_stretching_padding() {
	let (mut prod, mut cons) = channel(
		2,
		48_000,
		48_000,
		Config {
			latency: Duration::from_millis(50),
			capacity: Duration::from_secs(1),
			correction: Correction::Stretch,
			comfort: true,
		},
	);
	cons.start();
	assert_eq!(prod.push(&[]), Push::Ok);
	let mut out = vec![1.0; 4800 * 2];
	assert_eq!(cons.read(&mut out), Read::Underflow { frames: 2400 });
	// One 30 ms window and the 128-frame read, not the 50 ms target: 1568 frames.
	assert_eq!(
		prod.push(&[0.25; 1567 * 2]),
		Push::Ok,
		"no padding inserted in the ring"
	);
	assert_eq!(cons.read(&mut out[..128 * 2]), Read::Underflow { frames: 0 });
	assert!(out[..128 * 2].iter().all(|&sample| sample == 0.0));
	assert_eq!(prod.push(&[0.25; 2]), Push::Ok);
	assert_eq!(cons.read(&mut out[..128 * 2]), Read::Ok);
	assert!(out[..128 * 2].iter().all(|&sample| sample == 0.25));
	// A final short input must not wait forever to reach the cushion.
	assert!(prod.flush());
	while cons.available() > 0 {
		cons.read(&mut out);
	}
	assert_eq!(cons.read(&mut out), Read::Underflow { frames: 0 });
}

#[test]
fn a_target_near_capacity_still_has_emergency_headroom() {
	let (mut prod, mut cons) = channel(
		2,
		48_000,
		48_000,
		Config {
			latency: Duration::from_millis(50),
			capacity: Duration::from_millis(3050),
			correction: Correction::Stretch,
			comfort: true,
		},
	);
	cons.start();
	assert!(prod.set_latency(Duration::from_secs(3)));
	// A 200 Hz tone, so a splice has a period to remove.
	let mut pcm = vec![0.0; 146_600 * 2];
	for (i, frame) in pcm.as_chunks_mut::<2>().0.iter_mut().enumerate() {
		frame.fill((i as f32 * std::f32::consts::TAU * 200.0 / 48_000.0).sin() * 0.25);
	}
	let (first, rest) = pcm.split_at(143_000 * 2);
	let (cushion, second) = rest.split_at(1_000 * 2);
	// Play out the 50 ms prime below the trim watermark, then top the queue
	// up to the target.
	assert_eq!(prod.push(first), Push::Ok);
	let mut out = [0.0; 480 * 2];
	for _ in 0..5 {
		assert_eq!(cons.read(&mut out), Read::Ok);
	}
	assert_eq!(prod.push(cushion), Push::Ok);
	for _ in 0..3 {
		assert_eq!(cons.read(&mut out), Read::Ok);
	}
	// Past the target by more than half a hop but under the trim watermark
	// (three quarters of the 50 ms headroom).
	assert_eq!(prod.push(second), Push::Ok);
	let target = 144_000;
	let queued = cons.available();
	assert!((target + 960..target + 1800).contains(&queued), "{queued}");
	for _ in 0..100 {
		assert_eq!(
			cons.read(&mut out),
			Read::Ok,
			"ordinary target overshoot must stretch, not trim"
		);
	}
	let removed = queued - cons.available() - 100 * 480;
	assert!(removed > 0, "speeds up onto the target");
	assert_eq!(cons.accelerated(), removed as u64, "the shed is counted");
	assert_eq!(cons.trimmed(), 0, "and is no trim");
	assert_eq!(
		prod.buffered(),
		Duration::from_secs_f64(cons.available() as f64 / 48_000.0)
	);
}

/// The plain queue's 50 ms, in frames.
const LATENCY: usize = 2400;

/// A queue that has played its primed silence and all but `tail` frames of a
/// quiet background, then declared an end.
fn ended(tail: usize) -> (Producer, Consumer) {
	let (mut prod, mut cons) = queue(48_000, 48_000, Duration::from_secs(1));
	assert_eq!(prod.push(&[0.0002; 4800 * STEREO]), Push::Ok);
	let mut out = vec![0.0; (LATENCY + 4800 - tail) * STEREO];
	assert_eq!(cons.read(&mut out), Read::Ok);
	prod.silence();
	(prod, cons)
}

fn noise(samples: &[f32]) -> bool {
	samples
		.iter()
		.all(|&sample| sample != 0.0 && sample.abs() <= 0.0002 * 3f32.sqrt() * 1.0001)
}

/// A declared end plays comfort noise once the queue runs dry, and the next
/// utterance plays one latency after its first push.
#[test]
fn a_declared_silence_is_comfort_noise_until_the_next_utterance() {
	let (mut prod, mut cons) = ended(0);
	let mut out = vec![0.0; 1000 * STEREO];
	assert_eq!(cons.read(&mut out), Read::Comfort { frames: 0 });
	assert!(noise(&out));

	prod.resume();
	assert_eq!(prod.push(&[0.5; 960 * STEREO]), Push::Ok);
	let mut out = vec![0.0; (LATENCY + 960) * STEREO];
	assert_eq!(cons.read(&mut out), Read::Ok);
	assert!(noise(&out[..LATENCY * STEREO]));
	assert!(out[LATENCY * STEREO..].iter().all(|&sample| sample == 0.5));
	// Running dry after the next utterance is an underflow again.
	assert_eq!(cons.read(&mut out), Read::Underflow { frames: 0 });
}

/// A queue that measures nothing fills a declared silence with plain silence.
#[test]
fn an_unmeasured_declared_silence_is_silent() {
	let (mut prod, mut cons) = channel(
		STEREO,
		48_000,
		48_000,
		Config {
			latency: Duration::from_millis(50),
			capacity: Duration::from_secs(1),
			correction: Correction::Fixed {
				pad: false,
				trim: false,
			},
			comfort: false,
		},
	);
	cons.start();
	assert_eq!(prod.push(&[0.0002; 4800 * STEREO]), Push::Ok);
	let mut out = vec![0.0; (LATENCY + 4800) * STEREO];
	assert_eq!(cons.read(&mut out), Read::Ok);
	prod.silence();
	let mut out = vec![1.0; 1000 * STEREO];
	assert_eq!(cons.read(&mut out), Read::Comfort { frames: 0 });
	assert!(out.iter().all(|&sample| sample == 0.0));
}

/// The last frame written is heard after what is queued and the part of
/// the last read still sounding, which shrinks until the next read.
#[test]
fn the_last_write_is_heard_behind_the_read_still_sounding() {
	let (mut prod, mut cons) = queue(48_000, 48_000, Duration::from_secs(1));
	let base = prod.base;
	let millis = |at: Duration| (at.as_secs_f64() * 1000.0).round() as u64;
	assert_eq!(prod.push(&[0.1; 4800 * STEREO]), Push::Ok);
	// The 50 ms opening cushion and 100 ms written, before any read.
	assert_eq!(millis(prod.heard_in(base)), 150);

	// A 10 ms read the device sounds 20 ms after `base`.
	let mut out = vec![0.0; 480 * STEREO];
	pull(&mut cons, &mut out, base + Duration::from_millis(20));
	assert_eq!(millis(prod.heard_in(base)), 170);
	assert_eq!(millis(prod.heard_in(base + Duration::from_millis(25))), 145);
	assert_eq!(millis(prod.heard_in(base + Duration::from_millis(30))), 140);
	// Past the read's end, only the queue is left.
	assert_eq!(millis(prod.heard_in(base + Duration::from_millis(40))), 140);
}

/// A next utterance pushed while the end's tail still plays waits behind it,
/// with comfort noise topping the wait up to one latency.
#[test]
fn a_resume_behind_a_queued_tail_starts_one_latency_out() {
	let (mut prod, mut cons) = ended(1200);
	prod.resume();
	assert_eq!(prod.push(&[0.5; 960 * STEREO]), Push::Ok);
	assert_eq!(prod.buffered(), Duration::from_millis(70));
	let mut out = vec![0.0; (LATENCY + 960) * STEREO];
	assert_eq!(cons.read(&mut out), Read::Ok);
	assert!(out[..1200 * STEREO].iter().all(|&sample| sample == 0.0002));
	assert!(noise(&out[1200 * STEREO..LATENCY * STEREO]));
	assert!(out[LATENCY * STEREO..].iter().all(|&sample| sample == 0.5));
}

/// A second silence declared before the reader reaches the first resume is
/// cleared by it: the first already topped the queue up to the latency.
#[test]
fn a_second_silence_within_one_latency_clears_with_the_first() {
	let (mut prod, mut cons) = ended(600);
	prod.resume();
	assert_eq!(prod.push(&[0.5; 240 * STEREO]), Push::Ok);
	prod.silence();
	prod.resume();
	assert_eq!(prod.push(&[0.25; 240 * STEREO]), Push::Ok);
	let mut out = vec![0.0; (LATENCY + 480) * STEREO];
	assert_eq!(cons.read(&mut out), Read::Ok);
	assert!(out[(LATENCY + 240) * STEREO..].iter().all(|&sample| sample == 0.25));
	assert_eq!(cons.read(&mut out), Read::Underflow { frames: 0 });
}

/// An end before any audio, such as a listener joining a muted talker, is a
/// declared silence already, with nothing measured to fill it with.
#[test]
fn an_end_before_any_audio_is_a_silence() {
	let (mut prod, mut cons) = queue(48_000, 48_000, Duration::from_secs(1));
	prod.silence();
	let mut out = vec![1.0; 128 * STEREO];
	assert_eq!(cons.read(&mut out), Read::Comfort { frames: 0 });
	assert!(out.iter().all(|&sample| sample == 0.0));
	prod.resume();
	assert_eq!(prod.push(&[0.5; 960 * STEREO]), Push::Ok);
	let mut out = vec![0.0; (LATENCY + 960) * STEREO];
	assert_eq!(cons.read(&mut out), Read::Ok);
	assert!(out[LATENCY * STEREO..].iter().all(|&sample| sample == 0.5));
	assert_eq!(cons.read(&mut out), Read::Underflow { frames: 0 });
}

/// A trim across a resume skips its comfort noise like any other queued audio.
#[test]
fn a_discard_crosses_a_resume() {
	let (mut prod, mut cons) = ended(1200);
	prod.resume();
	assert_eq!(prod.push(&[0.5; 960 * STEREO]), Push::Ok);
	cons.discard(1800);
	assert_eq!(cons.available(), 600 + 960);
	let mut out = vec![0.0; (600 + 960) * STEREO];
	assert_eq!(cons.read(&mut out), Read::Ok);
	assert!(noise(&out[..600 * STEREO]));
	assert!(out[600 * STEREO..].iter().all(|&sample| sample == 0.5));
	assert_eq!(cons.read(&mut out), Read::Underflow { frames: 0 });
}

/// Each resume flushes the resampler, and a later flush still owes the next
/// utterance's whole tail rather than counting the earlier padding against it.
#[test]
fn every_utterance_through_the_resampler_is_heard() {
	let (mut prod, mut cons) = queue(44_100, 48_000, Duration::from_secs(1));
	let mut out = vec![0.0; 48_000 * STEREO];
	// The first flush pads nearly a whole chunk, more than the second leaves pending.
	for (sample, frames) in [(0.25f32, CHUNK + 1), (0.5, CHUNK + 100)] {
		prod.silence();
		prod.resume();
		assert_eq!(prod.push(&vec![sample; frames * STEREO]), Push::Ok);
	}
	assert!(prod.flush());
	let _ = cons.read(&mut out);
	// Past half amplitude, where the resampled edges cross.
	let heard = out.iter().step_by(STEREO).filter(|&&sample| sample > 0.375).count();
	let want = (CHUNK + 100) * 48_000 / 44_100;
	assert!(heard.abs_diff(want) <= 1, "heard {heard}, want {want}");
}

/// A tail stuck short of an emergency refill when its end is declared plays
/// out, rather than waiting through the silence for audio that is not coming.
#[test]
fn a_declared_end_releases_an_emergency_refill() {
	let (mut prod, mut cons) = channel(
		STEREO,
		48_000,
		48_000,
		Config {
			latency: Duration::from_millis(50),
			capacity: Duration::from_secs(1),
			correction: Correction::Stretch,
			comfort: true,
		},
	);
	cons.start();
	assert_eq!(prod.push(&[]), Push::Ok);
	let mut out = vec![0.0; LATENCY * STEREO];
	assert_eq!(cons.read(&mut out), Read::Ok);
	assert_eq!(cons.read(&mut out[..128 * STEREO]), Read::Underflow { frames: 0 });
	assert_eq!(prod.push(&[0.25; 960 * STEREO]), Push::Ok);
	assert_eq!(cons.read(&mut out[..128 * STEREO]), Read::Underflow { frames: 0 });
	prod.silence();
	let mut out = vec![0.0; 1000 * STEREO];
	assert_eq!(cons.read(&mut out), Read::Comfort { frames: 960 });
	assert!(out[..960 * STEREO].iter().all(|&sample| sample == 0.25));
}

/// A fixed delay that asks for less depth than a bridge's cushion once the
/// arrival sawtooth is counted, as `moq play --delay 50ms` does on a device
/// that sounds 21 ms after a 512-frame read. Speeding up on each packet's
/// peak would leave the next trough below the cushion, which an urgent bridge
/// repeats, so the two cycle forever. Speeding up only on the depth that
/// persists instead settles, trailing the clock by what the cushion needs,
/// and stops splicing.
#[test]
fn a_delay_below_the_cushion_settles_rather_than_cycling() {
	let rate = 48_000;
	let read = 512;
	// Opus's 20 ms on time, and AAC's 1024 frames arriving up to 4 ms late.
	for (packet, jitter) in [(960, 0), (1024, 192)] {
		let (mut prod, mut cons, _) = tone(rate, Duration::from_millis(50));
		cons.heard(1_008);
		let mut pcm = vec![0.0; packet * 2];
		let mut out = vec![0.0; read * 2];
		let mut sent = 0;
		let mut phase = 0.0f32;
		let mut at = 0;
		let mut mark = None;
		for now in (0..rate as usize * 15).step_by(read) {
			// Packet `k` ends `packet * (k + 1)` frames in, arrives up to `jitter`
			// after that, and is due 50 ms after it ends.
			loop {
				let end = sent + packet;
				let late = (sent / packet * 7_919) % (jitter + 1);
				if end + late > now {
					break;
				}
				for frame in pcm.as_chunks_mut::<2>().0 {
					frame.fill(phase.sin() * 0.25);
					phase += std::f32::consts::TAU * 440.0 / rate as f32;
				}
				assert_eq!(prod.push(&pcm), Push::Ok);
				prod.due_frame(end + 2_400, 9_600);
				sent = end;
			}
			let read = cons.read_at_frame(&mut out, now + 1_008, read, read);
			if now >= rate as usize {
				assert_eq!(read, Read::Ok, "{packet}: frame {now}");
			}
			at = now + out.len() / 2;
			if now >= rate as usize * 10 && mark.is_none() {
				mark = Some((at, cons.playhead(), cons.accelerated()));
			}
		}
		let (start, playhead, accelerated) = mark.expect("marked");
		assert_eq!(cons.accelerated(), accelerated, "{packet}: still speeding up");
		assert_eq!(cons.playhead() - playhead, at - start, "{packet}: still splicing");
		assert_eq!(cons.skips(), 0);
		let lag = cons.lag(0).0 as f64 * 1000.0 / rate as f64;
		assert!((0.0..=40.0).contains(&lag), "{packet}: {lag} ms behind");
	}
}

#[test]
fn a_clock_reanchored_after_a_long_mute_still_plays() {
	let (mut prod, mut cons, pcm) = tone(192_000, Duration::ZERO);
	let now = prod.base + Duration::from_secs(30_000);
	prod.push(&pcm);
	prod.due(now + Duration::from_millis(20), Duration::ZERO);
	let mut out = vec![0.0; pcm.len()];
	assert_eq!(pull(&mut cons, &mut out, now), Read::Ok);
	assert_eq!(out, pcm);
}

#[test]
fn pending_conversion_is_part_of_the_audible_queue() {
	let (mut prod, _) = queue(96_000, 48_000, Duration::from_secs(1));
	prod.push(&[1.0; 192 * STEREO]);
	assert_eq!(prod.heard_in(prod.base), Duration::from_millis(52));
}

#[test]
fn downsampling_rejects_a_tone_above_nyquist() {
	let (mut prod, mut cons) = queue(96_000, 48_000, Duration::from_secs(1));
	let input: Vec<_> = (0..9600)
		.flat_map(|i| [(std::f32::consts::TAU * i as f32 / 3.0).sin(); STEREO])
		.collect();
	prod.push(&input);
	let mut out = vec![0.0; 6000 * STEREO];
	assert_eq!(cons.read(&mut out), Read::Ok);
	assert!(out[3000 * STEREO..].iter().all(|s| s.abs() < 0.01));
}

#[test]
fn a_late_resume_skips_only_the_cushion_after_the_tail() {
	let (mut prod, mut cons, _) = tone(48_000, Duration::from_millis(50));
	prod.push(&[0.25; 960 * STEREO]);
	prod.silence();
	prod.resume();
	prod.push(&[0.5; 960 * STEREO]);
	// The next utterance should already have begun. Keep the 20 ms
	// tail but skip all 30 ms of its remaining comfort cushion.
	prod.due_frame(LATENCY + 960, 0);
	let mut out = vec![0.; (LATENCY + 1920) * STEREO];
	cons.read_at_frame(&mut out, 0, LATENCY + 1920, LATENCY + 1920);
	assert_eq!(&out[LATENCY * STEREO..(LATENCY + 960) * STEREO], &[0.25; 960 * STEREO]);
	assert_eq!(&out[(LATENCY + 960) * STEREO..], &[0.5; 960 * STEREO]);
	assert_eq!(cons.comfort(), 0);
}

#[test]
fn a_device_rebuild_keeps_the_background_and_excludes_holes() {
	let (mut prod, mut cons, _) = tone(48_000, Duration::from_millis(50));
	prod.tag_device(&mut cons);
	prod.push(&[0.0002; 960 * STEREO]);
	prod.push_pcm(&[0.; 1920 * STEREO], true);
	prod.silence();
	let mut out = vec![0.; (LATENCY + 3840) * STEREO];
	cons.read(&mut out);
	assert!(noise(&out[(LATENCY + 2880) * STEREO..]));
	let (mut new, mut reader, _) = tone(44_100, Duration::from_millis(50));
	new.carry(&prod, &mut reader);
	reader.read(&mut out);
	assert!(noise(&out));
}

#[test]
#[ignore = "uses the audio-quality detector via Bun, run by just test audio-properties"]
fn audio_properties_native_clicks() {
	use std::io::Write;
	use std::process::{Command, Stdio};
	let mut child = Command::new("bun")
		.current_dir(std::env::var_os("CARGO_MANIFEST_DIR").unwrap())
		.args(["../../test/audio-properties.ts", "clicks"])
		.stdin(Stdio::piped())
		.spawn()
		.unwrap();
	let (mut prod, mut cons, _) = tone(48_000, Duration::from_millis(50));
	prod.tag_device(&mut cons);
	cons.smooth();
	let mut samples = Vec::new();
	let mut now = 0;
	let mut render = |frames: usize| {
		let mut out = vec![0.; frames * STEREO];
		cons.read_at_frame(&mut out, now, frames, frames);
		now += frames;
		samples.extend(out.into_iter().step_by(STEREO));
	};
	let wave: Vec<_> = (0..1920)
		.flat_map(|n| [0.4 * (n as f32 * std::f32::consts::TAU * 200. / 48000.).sin(); STEREO])
		.collect();
	prod.push(&wave);
	prod.due_frame(LATENCY + 1920, 0);
	render(LATENCY + 2400);
	prod.push(&[-0.4; 2880 * STEREO]);
	prod.push_pcm(&[0.; 960 * STEREO], true);
	prod.push(&[0.3; 960 * STEREO]);
	prod.silence();
	prod.due_frame(4800 + 4800, 0);
	render(5760);
	prod.resume();
	prod.push(&[-0.3; 4800 * STEREO]);
	prod.due_frame(10560 + LATENCY + 4800, 0);
	render(LATENCY + 960);
	// Lead the clock by a window, wait, then snap across a polarity change.
	prod.due_frame(10560 + LATENCY + 4800 + 2400, 0);
	render(2880);
	prod.push(&[0.3; 4800 * STEREO]);
	prod.due_frame(16800 + 4800, 0);
	render(960);
	let mut tail = vec![0.; fade::length(48_000) * STEREO];
	cons.fade.as_ref().unwrap().remove(&mut tail, 1.);
	samples.extend(tail.into_iter().step_by(STEREO));
	samples.extend([0.; 480]);
	assert!(
		samples.iter().any(|&x| x > 0.39)
			&& samples.contains(&-0.4)
			&& samples.contains(&0.3)
			&& samples.contains(&-0.3)
	);
	// A late resume goes directly from the old tail into a new utterance.
	let (mut prod, mut cons, _) = tone(48_000, Duration::from_millis(50));
	cons.smooth();
	prod.push(&[0.25; 960 * STEREO]);
	prod.silence();
	prod.resume();
	prod.push(&[-0.25; 960 * STEREO]);
	prod.due_frame(LATENCY + 960, 0);
	let mut out = vec![0.; (LATENCY + 2400) * STEREO];
	cons.read_at_frame(&mut out, 0, LATENCY + 2400, LATENCY + 2400);
	assert!(out.contains(&-0.25));
	samples.extend(out.into_iter().step_by(STEREO));
	let bytes: Vec<_> = samples.into_iter().flat_map(f32::to_ne_bytes).collect();
	child.stdin.take().unwrap().write_all(&bytes).unwrap();
	assert!(child.wait().unwrap().success());
}

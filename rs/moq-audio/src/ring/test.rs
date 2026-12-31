use super::*;

mod model;
pub(crate) use model::Random;
mod stretch;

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

/// A backlog that arrives in several packets during one outage is one catch-up jump. A later
/// outage after the reader reaches the clock starts a new jump.
#[test]
fn a_clocked_catch_up_counts_one_skip_episode() {
	let rate = 48_000;
	let (mut prod, mut cons, pcm) = tone(rate, Duration::from_millis(50));
	let mut out = vec![0.0; 480 * STEREO];
	let mut now = 0usize;

	for _ in 0..8 {
		assert_eq!(prod.push(&pcm), Push::Ok);
	}
	prod.due_frame(prod.head(), 9_600);
	assert_eq!(cons.read_at_frame(&mut out, now, 480, 480), Read::Ok);
	now += 48_000;

	for _ in 0..3 {
		assert_eq!(prod.push(&pcm), Push::Ok);
		let late = 24_000;
		let at = prod
			.head()
			.wrapping_add(now)
			.wrapping_sub(cons.playhead())
			.saturating_sub(late);
		prod.due_frame(at, 9_600);
		let _ = cons.read_at_frame(&mut out, now, 480, 480);
		now += 480;
	}
	assert_eq!(cons.skips(), 1, "one outage must count one skip episode");

	// Bring the clock back to the reader. The next late packet is a new episode.
	for _ in 0..8 {
		assert_eq!(prod.push(&pcm), Push::Ok);
	}
	let at = prod.head().wrapping_add(now).wrapping_sub(cons.playhead());
	prod.due_frame(at, 9_600);
	let _ = cons.read_at_frame(&mut out, now, 480, 480);
	assert_eq!(cons.skips(), 1, "reaching the clock clears the episode");

	assert_eq!(prod.push(&pcm), Push::Ok);
	let at = prod
		.head()
		.wrapping_add(now)
		.wrapping_sub(cons.playhead())
		.saturating_sub(24_000);
	prod.due_frame(at, 9_600);
	let _ = cons.read_at_frame(&mut out, now, 480, 480);
	assert_eq!(cons.skips(), 2, "a later outage must count separately");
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

	// A later burst is a separate depth trim, even though no clocked episode
	// ever cleared `skipping` between the two reads.
	fill(&mut prod, &cons, bound + 2 * window as i64);
	let read = pull(&mut cons, &mut out, base + Duration::from_millis(20));
	assert!(matches!(read, Read::Trimmed { .. }), "{read:?}");
	assert_eq!(cons.skips(), 2, "each unclocked depth trim is counted");
}

/// Put the clock `lag` frames ahead of a reader at `now`, with the stretch off.
fn trail(prod: &mut Producer, cons: &Consumer, now: usize, lag: usize) {
	let on_time = prod.head().wrapping_add(now).wrapping_sub(cons.playhead());
	prod.due_frame(on_time.wrapping_sub(lag), 0);
}

/// Two recovered clocked outages are separate episodes even when no on-time
/// read runs between them: the read that catches up ends its own episode.
#[test]
fn recovered_clocked_outages_each_count_a_skip_episode() {
	let (mut prod, mut cons, pcm) = tone(48_000, Duration::ZERO);
	let mut out = vec![0.0; 480 * STEREO];
	for _ in 0..100 {
		assert_eq!(prod.push(&pcm), Push::Ok);
	}

	for outage in 1..=2 {
		let now = outage * 480;
		trail(&mut prod, &cons, now, 24_000);
		let read = cons.read_at_frame(&mut out, now, 480, 480);
		assert_eq!(read, Read::Trimmed { frames: 24_000 });
		assert!(cons.available() > 0, "outage {outage} must leave audio to recover on");
		assert_eq!(
			cons.skips(),
			outage as u64,
			"each recovered outage is a separate episode"
		);
	}
}

/// Callbacks that find nothing queued while the reader still trails the clock
/// do not end the episode: the next late packet is the same outage.
#[test]
fn dry_callbacks_keep_an_unfinished_catch_up_in_one_episode() {
	let (mut prod, mut cons, pcm) = tone(48_000, Duration::ZERO);
	let mut out = vec![0.0; 480 * STEREO];
	let mut now = 0;
	assert_eq!(prod.push(&pcm), Push::Ok);
	trail(&mut prod, &cons, now, 24_000);

	// Each packet is far behind the clock, so catching up discards it whole.
	for packet in 0..3 {
		if packet > 0 {
			assert_eq!(prod.push(&pcm), Push::Ok);
		}
		for _ in 0..2 {
			let read = cons.read_at_frame(&mut out, now, 480, 480);
			assert_eq!(read, Read::Underflow { frames: 0 });
			assert_eq!(cons.available(), 0);
			now += 480;
		}
		assert_eq!(cons.skips(), 1, "packet {packet} is still the first outage");
	}
	assert_eq!(cons.trimmed(), 3 * 960, "every packet was discarded");
}

/// A push can land between a callback's skip and its fill, which then plays
/// audio still past the bound. The frames it played count towards how late it
/// is, so it does not end the episode and the next skip is the same outage.
#[test]
fn a_push_racing_a_late_callback_keeps_its_skip_episode() {
	let (mut prod, mut cons, pcm) = tone(48_000, Duration::ZERO);
	let window = cons.stretch.as_ref().unwrap().window;
	let mut out = vec![0.0; 480 * STEREO];
	assert_eq!(prod.push(&pcm), Push::Ok);
	trail(&mut prod, &cons, 0, 24_000);
	assert_eq!(cons.read_at_frame(&mut out, 0, 480, 480), Read::Underflow { frames: 0 });
	assert_eq!(cons.skips(), 1);

	// Late by less than a callback past the window, so forgetting the frames
	// this callback plays would read as caught up.
	let now = 480;
	trail(&mut prod, &cons, now, window + 240);
	cons.now = now;
	assert_eq!(cons.skip(cons.joined), 0, "nothing is queued to skip yet");
	for _ in 0..5 {
		assert_eq!(prod.push(&pcm), Push::Ok);
	}
	assert_eq!(cons.fill(&mut out, 0), out.len());

	let read = cons.read_at_frame(&mut out, now + 480, 480, 480);
	assert_eq!(read, Read::Trimmed { frames: window + 240 });
	assert_eq!(cons.skips(), 1, "the outage never ended");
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

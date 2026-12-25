//! A stretching ring settles onto its clock, or onto its target without one, whatever drift,
//! jitter, stall, or change of target disturbed it, without dropping or repeating a window.
use super::model::Random;
use super::*;

/// How long after a disturbance the queue has to settle: the 10% stretch makes up the largest,
/// 300 ms, in about three seconds.
const SETTLE: u64 = 400;

#[test]
fn a_stretching_ring_settles_after_every_disturbance() {
	for seed in 0..12 {
		let mut random = Random::new(seed);
		let rate = [8_000, 44_100, 48_000, 96_000][seed as usize % 4];
		let clocked = seed % 3 != 0;
		// 20 ms packets sent up to 0.2% fast or slow, each up to 8 ms late.
		let interval = 19_960 + random.below(81) as u64;
		let mut late: Vec<u64> = (0..16).map(|_| random.below(8_000) as u64).collect();
		late[0] = 0;
		let mut target = Duration::from_millis(80);
		let (mut prod, mut cons, pcm) = tone(rate, target);
		let base = prod.base;
		let mut out = vec![0.0; rate as usize / 100 * STEREO];
		let mut sent = 0;
		// Every packet of a stall lands at once when it clears.
		let (mut disturbed, mut stall) = (0, 0..0);
		for tick in 0..3_000u64 {
			let context = || format!("seed {seed} {rate} Hz tick {tick}");
			if tick % 700 == 699 {
				disturbed = tick;
				if random.below(2) == 0 {
					stall = tick * 10_000..tick * 10_000 + 100_000 + random.below(200_000) as u64;
				} else {
					// Never less than a packet, its lateness, a window, and a read take.
					target = Duration::from_millis(random.pick(&[70, 100, 120, 200]));
					assert!(prod.set_latency(target));
				}
			}
			loop {
				let at = sent * interval;
				let lands = at + late[sent as usize % late.len()];
				if stall.contains(&(tick * 10_000)) || lands > tick * 10_000 {
					break;
				}
				assert_eq!(prod.push(&pcm), Push::Ok, "{}", context());
				if clocked {
					prod.due(base + Duration::from_micros(at) + target, Duration::from_secs(2));
				}
				sent += 1;
			}
			let now = base + Duration::from_millis(tick * 10);
			let (read, allocations) = crate::allocation::measure(|| pull(&mut cons, &mut out, now));
			assert_eq!(allocations.operations, 0, "{}: the callback allocated", context());
			// Within its bound the queue stretches, so nothing but the opening prime is silent.
			assert!(
				tick < 10 || read != Read::Ok || out.iter().any(|sample| *sample != 0.0),
				"{}: padded",
				context()
			);
			if tick < disturbed + SETTLE {
				assert!(
					matches!(read, Read::Ok | Read::Underflow { .. }),
					"{}: {read:?}",
					context()
				);
				continue;
			}
			assert_eq!(read, Read::Ok, "{}", context());
			let millis = |frames: f64| frames * 1000.0 / f64::from(rate);
			let (error, bound) = if clocked {
				(millis(cons.lag(0).0 as f64), 20.0)
			} else {
				let depth = prod.buffered().as_secs_f64() - target.as_secs_f64();
				(depth * 1000.0, 40.0)
			};
			assert!(error.abs() <= bound, "{}: {error} ms off", context());
		}
		assert_eq!(cons.skips(), 0, "seed {seed}: the bound never let audio skip");

		// Declared or finished, the tail plays out exactly, never stretched toward a target
		// nothing will refill.
		if seed % 2 == 0 {
			prod.silence();
		} else {
			assert!(prod.flush());
		}
		let tail = cons.available() * STEREO;
		let mut out = vec![0.0; tail + 2 * STEREO];
		let frames = tail / STEREO;
		let read = cons.read_at(&mut out, base + Duration::from_secs(30), frames, frames);
		let expected = if seed % 2 == 0 {
			Read::Comfort { frames }
		} else {
			Read::Underflow { frames }
		};
		assert_eq!(read, expected, "seed {seed}: the tail");
	}
}

/// Off the clock by less than the bound is the stretch's to make up. Past it, audio behind skips
/// onto the clock rather than back to the bound, and audio ahead waits in silence for it.
#[test]
fn a_clock_past_the_bound_is_jumped_to() {
	let bound = Duration::from_millis(300);
	for (off, jumps) in [(-400i64, true), (-250, false), (250, false), (400, true)] {
		let (mut prod, mut cons, pcm) = tone(48_000, Duration::from_millis(10));
		for _ in 0..100 {
			assert_eq!(prod.push(&pcm), Push::Ok);
		}
		let base = prod.base;
		let mut out = vec![0.0; 480 * STEREO];
		// On time through the 10 ms prime and the first audio, which joins the clock.
		prod.due(base + Duration::from_millis(2_010), bound);
		for tick in 0..2 {
			assert_eq!(
				pull(&mut cons, &mut out, base + Duration::from_millis(tick * 10)),
				Read::Ok
			);
		}
		prod.due(base + Duration::from_millis(2_010u64.strict_add_signed(off)), bound);
		let available = cons.available();
		let mut silent = 0;
		let first = pull(&mut cons, &mut out, base + Duration::from_millis(20));
		for tick in 3..60 {
			if out.iter().any(|sample| *sample != 0.0) {
				break;
			}
			silent += 1;
			assert!(cons.available() == available, "{off}: waiting plays nothing written");
			assert_eq!(
				pull(&mut cons, &mut out, base + Duration::from_millis(tick * 10)),
				Read::Ok
			);
		}
		assert_eq!(
			matches!(first, Read::Trimmed { .. }),
			jumps && off < 0,
			"{off}: {first:?}"
		);
		assert_eq!(cons.skips(), u64::from(jumps && off < 0), "{off}");
		assert_eq!(
			(39..=41).contains(&silent),
			jumps && off > 0,
			"{off}: silent for {silent} reads"
		);
		assert_eq!(cons.lag(480).0.abs() <= 960, jumps, "{off}: {} off", cons.lag(480).0);
	}
}

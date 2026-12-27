use super::*;

const PRIME: usize = 5 * BLOCK; // 50 ms at 48 kHz
const STEP: f64 = std::f64::consts::TAU * 440. / 48_000.;

fn sine(start: usize, frames: usize) -> Vec<u8> {
	(start..start + frames)
		.flat_map(|i| [(i as f64 * STEP).sin() as f32; 2])
		.flat_map(f32::to_le_bytes)
		.collect()
}

fn check_steps(samples: &[f32]) {
	// A unit sine moves at most one radian increment per frame. Allow a
	// second such step for the fading edge superimposed on the new tone.
	for (i, pair) in samples.windows(2).enumerate() {
		assert!((pair[0] - pair[1]).abs() <= 2. * STEP as f32, "frame {i}: {pair:?}");
	}
	assert!(samples[..BLOCK].iter().any(|s| s.abs() > 0.99));
	assert!(samples[samples.len() - BLOCK..].iter().any(|s| s.abs() > 0.99));
}

// The first 960 frames end near a negative peak. Keep the actual mixed
// samples on both sides of each edge, including across read boundaries.
fn playing() -> (Driver, Live, Mix, Reader, Vec<f32>) {
	let (bus, mut driver) = Bus::new(Config::default()).unwrap();
	let (mut live, strip) = source(&bus);
	let mix = bus.mix();
	mix.route(&strip);
	driver.advance(BLOCK);
	let mut reader = mix.reader();
	live.write(&sine(0, 960)).unwrap();
	mixed(&mut driver, &mut reader, &[BLOCK], PRIME);
	let samples = mixed(&mut driver, &mut reader, &[BLOCK], 960);
	assert_eq!(live.stats(), Stats::default());
	(driver, live, mix, reader, samples)
}

#[test]
fn fades_across_an_underrun_and_recovery() {
	let (mut driver, mut live, _mix, mut reader, mut samples) = playing();
	samples.extend(mixed(&mut driver, &mut reader, &[37, 128], BLOCK));
	assert_eq!(live.stats().underruns, 1);
	assert_eq!(samples.last(), Some(&0.));
	live.write(&sine(960, 960)).unwrap();
	samples.extend(mixed(&mut driver, &mut reader, &[128], 960));
	check_steps(&samples);
	driver.advance(1);
	assert_eq!(
		live.stats(),
		Stats {
			underruns: 2,
			..Stats::default()
		}
	);
}

#[test]
fn fades_both_edges_of_padding_inside_one_read() {
	let (mut driver, mut live, _mix, mut reader, mut samples) = playing();
	// End near another trough, below the 600-frame pad threshold.
	live.write(&sine(960, 322)).unwrap();
	live.write(&sine(1282, 960)).unwrap();
	let frames = PRIME + 960;
	let padded = mixed(&mut driver, &mut reader, &[frames], frames);
	assert!(padded[322 + ring::fade::length(48_000)..PRIME].iter().all(|s| *s == 0.));
	samples.extend(padded);
	check_steps(&samples);
	assert_eq!(
		live.stats(),
		Stats {
			padded_frames: (PRIME - 322) as u64,
			..Stats::default()
		}
	);
}

#[test]
fn fades_a_trim_between_opposite_peaks() {
	let (mut driver, mut live, _mix, mut reader, mut samples) = playing();
	// 3/4 of 150 ms is 5,400 frames, or 49.5 cycles. The first read
	// leaves exactly that much above target and ends near a positive peak.
	live.write(&sine(960, BLOCK + 5400 + PRIME)).unwrap();
	samples.extend(mixed(&mut driver, &mut reader, &[BLOCK], 2 * BLOCK));
	check_steps(&samples);
	assert_eq!(
		live.stats(),
		Stats {
			trimmed_frames: 5400,
			..Stats::default()
		}
	);
}

#[test]
fn counts_only_this_channel_even_when_sharing_a_strip() {
	let (bus, mut driver) = Bus::new(Config::default()).unwrap();
	let (other, strip) = source(&bus);
	let mut live = bus.live(input(48_000, Layout::Mono), strip).unwrap();
	live.write(&constant(0.5, BLOCK, 1)).unwrap();
	driver.advance(BLOCK);
	assert_eq!(live.stats(), Stats::default());
	// The initial cushion leaves room for 150 ms of input. Count frames
	// before remixing, and exclude the remaining cushion from the trim.
	live.write(&constant(0.5, 7200 + 17, 1)).unwrap();
	live.write(&constant(0.5, 19, 1)).unwrap();
	driver.advance(BLOCK);
	driver.skip(PRIME as u64);
	driver.advance(BLOCK);
	assert_eq!(
		live.stats(),
		Stats {
			dropped_frames: 36,
			trimmed_frames: 4800,
			..Stats::default()
		}
	);
	assert_eq!(other.stats(), Stats::default());
}

#[test]
fn padding_precedes_a_partial_resampler_chunk() {
	let (bus, mut driver) = Bus::new(Config::default()).unwrap();
	let strip = Strip::default();
	let mut live = bus.live(input(96_000, Layout::Stereo), strip.clone()).unwrap();
	let mix = bus.mix();
	mix.route(&strip);
	driver.advance(BLOCK);
	live.write(&constant(0.5, 4 * ring::CHUNK, 2)).unwrap();
	driver.advance(PRIME + 4 * BLOCK);
	assert_eq!(live.stats().underruns, 1);

	// Half a chunk emits no PCM. The pad plays before that input, even
	// though the input arrived first and is still held by the resampler.
	live.write(&constant(0.5, ring::CHUNK / 2, 2)).unwrap();
	let pad = live.stats().padded_frames as usize;
	assert!(pad > 0);
	live.write(&constant(0.5, 4 * ring::CHUNK, 2)).unwrap();
	let samples = mixed(&mut driver, &mut mix.reader(), &[137], pad + BLOCK);
	assert!(samples[..pad].iter().all(|&s| s == 0.));
	let fade = ring::fade::length(48_000);
	assert!(samples[pad] > 0. && samples[pad] < samples[pad + fade / 2]);
	assert!((samples[pad + fade / 2] - 0.25).abs() < 1. / fade as f32);
	assert!((samples[pad + fade] - 0.5).abs() < 1e-4);
}

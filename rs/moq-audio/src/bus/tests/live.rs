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

fn queue<R>(driver: &Driver, live: &Live, f: impl FnOnce(&ring::Consumer) -> R) -> R {
	let mixer = driver.inner.mixer.lock().unwrap();
	let mut feeds = mixer.sources[&key(&live.port.strip)].channels.iter();
	let feed = feeds.find(|feed| feed.id == live.port.id).unwrap();
	let Queue::Live(ring) = &feed.queue else {
		panic!("not live")
	};
	f(ring)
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
	(driver, live, mix, reader, samples)
}

#[test]
fn fades_across_an_underrun_and_recovery() {
	let (mut driver, mut live, _mix, mut reader, mut samples) = playing();
	samples.extend(mixed(&mut driver, &mut reader, &[37, 128], BLOCK));
	assert_eq!(samples.last(), Some(&0.));
	live.write(&sine(960, 960)).unwrap();
	samples.extend(mixed(&mut driver, &mut reader, &[128], 960));
	check_steps(&samples);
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
}

#[test]
fn fades_a_trim_between_opposite_peaks() {
	let (mut driver, mut live, _mix, mut reader, mut samples) = playing();
	// 3/4 of 150 ms is 5,400 frames, or 49.5 cycles. The first read
	// leaves exactly that much above target and ends near a positive peak.
	live.write(&sine(960, BLOCK + 5400 + PRIME)).unwrap();
	samples.extend(mixed(&mut driver, &mut reader, &[BLOCK], 2 * BLOCK));
	check_steps(&samples);
	assert_eq!(queue(&driver, &live, |ring| ring.trimmed()), 5400);
}

#[test]
fn skipping_matches_mixing_across_every_edge() {
	// 500 frames of padding, two of media, padding up to the target depth, then
	// media: the second fade interrupts the first, and the third stands alone.
	fn run(gap: usize, skip: bool) -> Vec<f32> {
		let (mut driver, mut live, _mix, mut reader, _) = playing();
		live.write(&sine(960, 322)).unwrap();
		live.write(&sine(1282, 1)).unwrap();
		mixed(&mut driver, &mut reader, &[BLOCK], 1_901);
		live.write(&sine(1283, 1)).unwrap();
		live.write(&sine(1284, 960)).unwrap();
		if skip {
			driver.skip(gap as u64);
		} else if gap > 0 {
			mixed(&mut driver, &mut reader, &[137], gap);
		}
		mixed(&mut driver, &mut reader, &[BLOCK], 600)
	}

	let fade = ring::fade::length(48_000);
	let end = PRIME + 960;
	// A fine sweep near each edge, and a coarse one between them.
	let near = [0, 500, PRIME, end].map(|edge| edge.saturating_sub(4)..edge + 3 * fade);
	for gap in
		(0..end + BLOCK).filter(|gap| gap % 97 == 0 || gap % 7 == 0 && near.iter().any(|near| near.contains(gap)))
	{
		assert_eq!(run(gap, true), run(gap, false), "gap {gap}");
	}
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
	assert_eq!(queue(&driver, &live, |ring| ring.available()), 0);

	// Half a chunk emits no PCM. The pad plays before that input, even
	// though the input arrived first and is still held by the resampler.
	live.write(&constant(0.5, ring::CHUNK / 2, 2)).unwrap();
	let pad = queue(&driver, &live, |ring| ring.available());
	assert!(pad > 0);
	live.write(&constant(0.5, 4 * ring::CHUNK, 2)).unwrap();
	let samples = mixed(&mut driver, &mut mix.reader(), &[137], pad + BLOCK);
	assert!(samples[..pad].iter().all(|&s| s == 0.));
	let fade = ring::fade::length(48_000);
	assert!(samples[pad] > 0. && samples[pad] < samples[pad + fade / 2]);
	assert!((samples[pad + fade / 2] - 0.25).abs() < 1. / fade as f32);
	assert!((samples[pad + fade] - 0.5).abs() < 1e-4);
}

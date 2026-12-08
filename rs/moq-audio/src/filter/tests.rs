use super::*;
use crate::Layout;

const RATE: u32 = 48_000;
/// 10 ms, the common capture callback size.
const BLOCK: usize = 480;

fn input(channels: u32) -> Input {
	Input::new(RATE, Layout::from_channels(channels).unwrap())
}

/// Run `samples` through `chain` in 10 ms blocks and return what came out.
fn run(runner: &mut Runner, samples: &[f32], channels: usize) -> Vec<f32> {
	let mut out = Vec::with_capacity(samples.len());
	for block in samples.chunks(BLOCK * channels) {
		out.extend_from_slice(runner.process(block, Instant::now()).data);
	}
	out
}

fn chain(filters: Vec<Filter>) -> Chain {
	let chain = Chain::default();
	chain.set(filters).unwrap();
	chain
}

/// xorshift32, uniform in `-1.0..1.0`.
struct Noise(u32);

impl Noise {
	fn next(&mut self) -> f32 {
		self.0 ^= self.0 << 13;
		self.0 ^= self.0 >> 17;
		self.0 ^= self.0 << 5;
		(self.0 as f32 / u32::MAX as f32) * 2.0 - 1.0
	}
}

fn rms(samples: &[f32]) -> f32 {
	(samples.iter().map(|s| f64::from(*s).powi(2)).sum::<f64>() / samples.len().max(1) as f64).sqrt() as f32
}

fn db(amplitude: f32) -> f32 {
	20.0 * amplitude.max(1e-9).log10()
}

/// A square wave, whose every frame peaks at `amplitude`, so peak detectors settle exactly.
fn square(amplitude: f32, frames: usize, channels: usize) -> Vec<f32> {
	(0..frames)
		.flat_map(|frame| {
			let value = if (frame / 24) % 2 == 0 { amplitude } else { -amplitude };
			std::iter::repeat_n(value, channels)
		})
		.collect()
}

#[test]
fn status_follows_the_source_lifecycle() {
	let chain = chain(vec![Filter::Gate(Gate::default()), Filter::Limiter(Limiter::default())]);
	assert_eq!(chain.status(), vec![Status::Idle, Status::Idle]);
	let runner = chain.attach(&input(1)).unwrap();
	assert_eq!(chain.status(), vec![Status::Running, Status::Running]);
	assert!(matches!(chain.attach(&input(1)), Err(Error::Busy(_))));
	drop(runner);
	assert_eq!(chain.status(), vec![Status::Idle, Status::Idle]);
	// The attachment was released.
	drop(chain.attach(&input(1)).unwrap());
}

#[tokio::test(start_paused = true)]
async fn observers_wake_on_status_changes() {
	let mut observer = chain(vec![Filter::Gate(Gate::default())]);
	assert_eq!(observer.changed().await, vec![Status::Idle]);
	let mut runner = observer.attach(&input(1)).unwrap();
	assert_eq!(observer.changed().await, vec![Status::Running]);
	observer
		.set(vec![
			Filter::Gate(Gate::default()),
			Filter::Suppress(Suppress::default()),
		])
		.unwrap();
	assert_eq!(observer.changed().await, vec![Status::Loading, Status::Loading]);
	run(&mut runner, &[0.0; BLOCK], 1);
	assert_eq!(observer.changed().await, vec![Status::Running, Status::Running]);
}

#[test]
fn invalid_settings_are_refused_and_keep_the_chain() {
	let chain = chain(vec![Filter::Limiter(Limiter::default())]);
	let mut gate = Gate::default();
	gate.close_db = gate.open_db + 1.0;
	let compressor = Compressor {
		ratio: 0.5,
		..Default::default()
	};
	let limiter = Limiter {
		threshold_db: f32::NAN,
		..Default::default()
	};
	let mut duck = Duck::new(Chain::default().key());
	duck.release = MAX_TIME + Duration::from_millis(1);
	for filter in [
		Filter::Gate(gate),
		Filter::Compressor(compressor),
		Filter::Limiter(limiter),
		Filter::Duck(duck),
		Filter::Duck(Duck::new(chain.key())),
	] {
		assert!(matches!(chain.set(vec![filter]), Err(Error::Unsupported(_))));
	}
	assert_eq!(chain.filters(), vec![Filter::Limiter(Limiter::default())]);
}

#[test]
fn new_settings_keep_state_and_a_rebuild_is_a_gap() {
	let chain = chain(vec![Filter::Gate(Gate::default())]);
	let mut runner = chain.attach(&input(1)).unwrap();
	let block = [0.5; BLOCK];
	for _ in 0..10 {
		assert!(!runner.process(&block, Instant::now()).restarted);
	}

	// Moving a threshold keeps the open gate open: no fade back in.
	let gate = Gate {
		open_db: -20.0,
		..Default::default()
	};
	chain.set(vec![Filter::Gate(gate.clone())]).unwrap();
	let processed = runner.process(&block, Instant::now());
	assert!(!processed.restarted);
	assert!(processed.data.iter().all(|sample| *sample == 0.5));

	// A filter that holds audio arriving or leaving loses continuity.
	chain
		.set(vec![Filter::Gate(gate.clone()), Filter::Limiter(Limiter::default())])
		.unwrap();
	assert!(runner.process(&block, Instant::now()).restarted);
	chain.set(vec![Filter::Gate(gate)]).unwrap();
	assert!(runner.process(&block, Instant::now()).restarted);
}

#[test]
fn timestamps_move_back_by_the_chain_delay() {
	let chain = chain(vec![
		Filter::Limiter(Limiter::default()),
		Filter::Suppress(Suppress::default()),
	]);
	let mut runner = chain.attach(&input(1)).unwrap();
	let captured = Instant::now();
	let processed = runner.process(&[0.0; BLOCK], captured);
	let latency = Duration::from_secs_f64((239 + 963) as f64 / f64::from(RATE));
	assert_eq!(processed.captured, captured.saturating_sub(latency));
}

#[test]
fn limiter_never_passes_its_ceiling() {
	let limiter = Limiter::default();
	let ceiling = amplitude(limiter.threshold_db);
	for seed in 1..20u32 {
		let chain = chain(vec![Filter::Limiter(limiter.clone())]);
		let mut runner = chain.attach(&input(2)).unwrap();
		let mut noise = Noise(seed * 7919);
		// Bursts of every size and loudness, up to 12 dB over full scale.
		let mut samples = Vec::new();
		while samples.len() < RATE as usize * 2 {
			let gain = (noise.next() + 1.0) * 2.0;
			let frames = ((noise.next() + 1.0) * 2000.0) as usize + 1;
			samples.extend((0..frames * 2).map(|_| noise.next() * gain));
		}
		let out = run(&mut runner, &samples, 2);
		let loudest = out.iter().fold(0.0f32, |max, sample| max.max(sample.abs()));
		assert!(loudest <= ceiling, "seed {seed}: {loudest} over {ceiling}");
	}
}

#[test]
fn limiter_is_transparent_below_its_ceiling() {
	let chain = chain(vec![Filter::Limiter(Limiter::default())]);
	let mut runner = chain.attach(&input(1)).unwrap();
	let mut noise = Noise(42);
	let samples: Vec<f32> = (0..RATE as usize).map(|_| noise.next() * 0.5).collect();
	let out = run(&mut runner, &samples, 1);
	let delay = 239;
	assert!(out[..delay].iter().all(|sample| *sample == 0.0));
	for (index, (out, input)) in out[delay..].iter().zip(&samples).enumerate() {
		assert!((out - input).abs() < 1e-6, "sample {index}: {out} != {input}");
	}
}

/// Audio a stage held from before a capture gap is dropped, not stamped as
/// captured after it, and the stamps pick up the delay again from there.
#[test]
fn a_gap_drops_what_the_stages_held() {
	let chain = chain(vec![Filter::Limiter(Limiter::default())]);
	let mut runner = chain.attach(&input(1)).unwrap();
	let delay = 239;
	runner.process(&[0.1; BLOCK], Instant::now());

	runner.gap();
	let captured = Instant::now();
	let processed = runner.process(&[0.2; BLOCK], captured);
	assert_eq!(processed.data.len(), BLOCK - delay);
	assert!(processed.data.iter().all(|sample| (sample - 0.2).abs() < 1e-6));
	assert_eq!(processed.captured, captured);

	let captured = Instant::now();
	let processed = runner.process(&[0.3; BLOCK], captured);
	assert_eq!(processed.data.len(), BLOCK);
	assert!(processed.data[..delay].iter().all(|sample| (sample - 0.2).abs() < 1e-6));
	assert!(processed.data[delay..].iter().all(|sample| (sample - 0.3).abs() < 1e-6));
	let held = Duration::from_secs_f64(delay as f64 / f64::from(RATE));
	assert_eq!(processed.captured, captured.saturating_sub(held));
}

#[test]
fn compressor_settles_at_its_ratio() {
	// 12 dB over a -18 dB threshold at 4:1 comes out 3 dB over, plus 2 dB makeup.
	let compressor = Compressor {
		makeup_db: 2.0,
		..Default::default()
	};
	let chain = chain(vec![Filter::Compressor(compressor)]);
	let mut runner = chain.attach(&input(2)).unwrap();
	let out = run(&mut runner, &square(amplitude(-6.0), RATE as usize, 2), 2);
	let settled = db(out[out.len() - 1].abs());
	assert!((settled - -13.0).abs() < 0.05, "settled at {settled} dB");

	// Below the threshold only the makeup applies.
	let out = run(&mut runner, &square(amplitude(-30.0), RATE as usize, 2), 2);
	let settled = db(out[out.len() - 1].abs());
	assert!((settled - -28.0).abs() < 0.05, "settled at {settled} dB");
}

#[test]
fn gate_opens_for_speech_and_closes_after_its_hold() {
	let gate = Gate::default();
	let chain = chain(vec![Filter::Gate(gate.clone())]);
	let mut runner = chain.attach(&input(1)).unwrap();
	let rate = RATE as usize;

	// Quiet before anything opens it: silenced.
	let out = run(&mut runner, &square(amplitude(-40.0), rate / 2, 1), 1);
	assert!(out.iter().all(|sample| *sample == 0.0));

	// Loud: fully open once the attack has passed.
	let out = run(&mut runner, &square(amplitude(-10.0), rate / 2, 1), 1);
	let attack = (gate.attack.as_secs_f64() * RATE as f64) as usize;
	assert!(out[attack + 1..].iter().all(|sample| sample.abs() == amplitude(-10.0)));

	// Between the thresholds: stays open.
	let between = amplitude(-29.0);
	let out = run(&mut runner, &square(between, rate / 2, 1), 1);
	assert!(out.iter().all(|sample| sample.abs() == between));

	// Dips below the close level, each shorter than the hold, never add up to closing it.
	let quiet = amplitude(-40.0);
	let hold = (gate.hold.as_secs_f64() * RATE as f64) as usize;
	for _ in 0..3 {
		let out = run(&mut runner, &square(quiet, hold * 3 / 4, 1), 1);
		assert!(out.iter().all(|sample| sample.abs() == quiet));
		run(&mut runner, &square(between, BLOCK, 1), 1);
	}

	// Below the close level: open through the hold, then silent after the release.
	let out = run(&mut runner, &square(quiet, rate, 1), 1);
	let release = (gate.release.as_secs_f64() * RATE as f64) as usize;
	assert!(out[..hold].iter().all(|sample| sample.abs() == quiet));
	// The detector takes about eight time constants to fall 70 dB.
	let decay = (dynamics::GATE_DECAY.as_secs_f64() * RATE as f64) as usize * 8;
	assert!(out[hold + decay + release + 1..].iter().all(|sample| *sample == 0.0));
}

#[test]
fn duck_follows_its_key() {
	let mic = chain(Vec::new());
	let duck = Duck::new(mic.key());
	let music = chain(vec![Filter::Duck(duck.clone())]);
	let mut mic_runner = mic.attach(&input(1)).unwrap();
	let mut music_runner = music.attach(&input(2)).unwrap();
	let level = 0.5;
	let music_block = [level; BLOCK * 2];

	let mut step = |speaking: bool, seconds: f32| -> f32 {
		let mut last = 0.0;
		for _ in 0..(seconds * 100.0) as usize {
			let voice = if speaking { 0.3 } else { 0.0 };
			mic_runner.process(&[voice; BLOCK], Instant::now());
			let out = music_runner.process(&music_block, Instant::now());
			last = out.data[out.data.len() - 1];
		}
		last
	};

	assert_eq!(step(false, 0.5), level);
	let ducked = step(true, 1.0);
	assert!((db(ducked / level) - -duck.depth_db).abs() < 0.1, "ducked to {ducked}");
	let recovered = step(false, 5.0);
	assert!((recovered - level).abs() < 1e-3, "recovered to {recovered}");

	// A detached key reads silent, so a stopped microphone cannot hold the music down.
	step(true, 1.0);
	drop(mic_runner);
	assert_eq!(mic.key().level(), 0.0);
}

/// Low-frequency noise with a 1/f² spectrum, like a fan's or a road's rumble,
/// scaled to `level` dBFS RMS.
fn rumble(seed: u32, frames: usize, level: f32) -> Vec<f32> {
	let mut noise = Noise(seed);
	let mut state = 0.0f32;
	let mut samples: Vec<f32> = (0..frames)
		.map(|_| {
			state = 0.995 * state + noise.next() * 0.05;
			state
		})
		.collect();
	let gain = amplitude(level) / rms(&samples);
	samples.iter_mut().for_each(|sample| *sample *= gain);
	samples
}

/// Noise removed from the second of two seconds at `rate`, once both suppressors settle.
fn suppressed(noise: &[f32], rate: u32) -> f32 {
	let chain = chain(vec![Filter::Suppress(Suppress::default())]);
	let mut runner = chain.attach(&Input::new(rate, Layout::Mono)).unwrap();
	assert_eq!(chain.status(), vec![Status::Running]);
	let block = rate as usize / 100;
	let mut out = Vec::with_capacity(noise.len());
	for samples in noise.chunks(block) {
		out.extend_from_slice(runner.process(samples, Instant::now()).data);
	}
	let second = rate as usize;
	db(rms(&noise[second..])) - db(rms(&out[second..]))
}

#[test]
fn suppression_removes_rumble() {
	// Measured at 40 to 56 dB removed, nearly all by RNNoise, which was trained
	// on the rumble of fans and roads. The repository's only speech vector, a
	// 1969 radio transmission, reads to RNNoise as noise, so it cannot judge how
	// much speech survives.
	for seed in 1..5 {
		let removed = suppressed(&rumble(seed * 7919, RATE as usize * 2, -30.0), RATE);
		assert!(removed > 30.0, "seed {seed}: removed only {removed} dB of rumble");
	}
}

#[test]
fn suppression_removes_hiss_at_any_rate() {
	// Steady white hiss is RNNoise's blind spot, so WebRTC's suppressor removes
	// nearly all of the 21 to 26 dB measured here. 44.1 and 16 kHz sources
	// resample around both.
	for rate in [RATE, 44_100, 16_000] {
		let mut noise = Noise(rate);
		let hiss: Vec<f32> = (0..rate as usize * 2).map(|_| noise.next() * 0.05).collect();
		let removed = suppressed(&hiss, rate);
		assert!(removed > 18.0, "{rate} Hz: removed only {removed} dB of hiss");
	}
}

/// Measurement-only: a chain's cost per source, swept over the source count so
/// the per-source slope shows, for each filter alone and a full voice chain.
#[test]
#[ignore = "release benchmark, run by nightly"]
fn benchmark_chain_per_source() {
	let mic = Chain::default();
	let chains: [(&str, Vec<Filter>); 7] = [
		("empty", Vec::new()),
		("suppress", vec![Filter::Suppress(Suppress::default())]),
		("gate", vec![Filter::Gate(Gate::default())]),
		("compressor", vec![Filter::Compressor(Compressor::default())]),
		("limiter", vec![Filter::Limiter(Limiter::default())]),
		("duck", vec![Filter::Duck(Duck::new(mic.key()))]),
		(
			"voice",
			vec![
				Filter::Suppress(Suppress::default()),
				Filter::Gate(Gate::default()),
				Filter::Compressor(Compressor::default()),
				Filter::Limiter(Limiter::default()),
			],
		),
	];
	let seconds = 2;
	let mut noise = Noise(3);
	let block: Vec<f32> = (0..BLOCK * 2).map(|_| noise.next() * 0.5).collect();
	println!("chain,sources,ns_per_block,ns_per_source_frame");
	for (name, filters) in &chains {
		for sources in [1usize, 4, 16, 64] {
			let chains: Vec<Chain> = (0..sources).map(|_| self::chain(filters.clone())).collect();
			let mut runners: Vec<Runner> = chains.iter().map(|chain| chain.attach(&input(2)).unwrap()).collect();
			let blocks = seconds * 100;
			let start = kio::clock::now();
			for _ in 0..blocks {
				for runner in &mut runners {
					std::hint::black_box(runner.process(std::hint::black_box(&block), Instant::now()).data.len());
				}
			}
			let elapsed = start.elapsed().as_nanos() as f64;
			println!(
				"{name},{sources},{:.0},{:.2}",
				elapsed / blocks as f64,
				elapsed / (blocks * sources * BLOCK) as f64
			);
		}
	}
}

//! A filter chain on a real capture device.
//!
//! Ignored by default, like the playback round trips: nightly runs it with
//! `just rs audio-devices`, whose private PulseAudio server has one null sink
//! and makes its monitor the default input. Whatever the playback engine plays
//! comes back through the microphone path, so a test can play noise and hear
//! what the chain left of it. Real time, since both devices run on their own
//! clocks.

#![cfg(all(feature = "capture", feature = "playback"))]

use std::time::Duration;

use moq_audio::{Layout, capture, filter};

/// A fan's rumble: xorshift32 white noise through a leaky integrator, a 1/f²
/// spectrum that RNNoise was trained to remove (steady white hiss it mostly
/// leaves, so that would test the model rather than the chain).
struct Noise {
	seed: u32,
	state: f32,
}

impl Noise {
	fn new(seed: u32) -> Self {
		Self { seed, state: 0.0 }
	}

	/// About -20 dBFS RMS.
	fn next(&mut self) -> f32 {
		self.seed ^= self.seed << 13;
		self.seed ^= self.seed >> 17;
		self.seed ^= self.seed << 5;
		let white = (self.seed as f32 / u32::MAX as f32) * 2.0 - 1.0;
		self.state = 0.995 * self.state + white * 0.01;
		self.state
	}
}

/// Mean square of every sample captured over `period`, while noise keeps playing.
async fn listen(
	sink: &mut moq_audio::playback::Sink,
	reader: &mut capture::Consumer,
	noise: &mut Noise,
	period: Duration,
) -> f64 {
	let deadline = kio::clock::Instant::now().saturating_add(period);
	let mut squares = 0.0f64;
	let mut count = 0usize;
	while kio::clock::Instant::now() < deadline {
		// 20 ms of the same noise on both channels, as little-endian f32 bytes.
		let bytes: Vec<u8> = (0..960)
			.flat_map(|_| {
				let sample = noise.next().to_le_bytes();
				[sample, sample].into_iter().flatten()
			})
			.collect();
		let _ = sink.write(&bytes).expect("write");
		let buffer = reader.read().await.expect("capture");
		squares += buffer.data.iter().map(|sample| f64::from(*sample).powi(2)).sum::<f64>();
		count += buffer.data.len();
	}
	squares / count.max(1) as f64
}

/// Noise played into the null sink comes back through capture, and switching
/// noise suppression on while capture runs takes it out of what every reader gets.
#[tokio::test]
#[ignore = "needs an output device; run by just rs audio-devices"]
async fn suppression_cleans_a_live_capture() {
	let engine = crate::playback::open().await;
	let mut input = moq_audio::playback::Input::default();
	input.sample_rate = 48_000;
	input.layout = Layout::Stereo;
	let mut sink = engine.sink(input).expect("a sink");

	let chain = filter::Chain::default();
	let mut config = capture::Config::default();
	config.sample_rate = Some(48_000);
	config.filters = chain.clone();
	let producer = capture::Producer::open(config).await.expect("the default input");
	let mut reader = producer.consume();
	let run = tokio::spawn(producer.run());
	let mut noise = Noise::new(11);

	// Unfiltered first, which proves the noise reaches capture at all.
	listen(&mut sink, &mut reader, &mut noise, Duration::from_secs(1)).await;
	let dry = listen(&mut sink, &mut reader, &mut noise, Duration::from_secs(1)).await;
	let dry_db = 10.0 * dry.log10();
	assert!(
		dry_db > -30.0,
		"the played noise never reached capture: {dry_db:.1} dBFS"
	);

	chain
		.set(vec![filter::Filter::Suppress(filter::Suppress::default())])
		.unwrap();
	// Let the network settle on the noise before judging it.
	listen(&mut sink, &mut reader, &mut noise, Duration::from_secs(1)).await;
	let wet = listen(&mut sink, &mut reader, &mut noise, Duration::from_secs(1)).await;
	let wet_db = 10.0 * wet.max(1e-12).log10();
	assert_eq!(chain.status(), vec![filter::Status::Running]);
	eprintln!("noise captured at {dry_db:.1} dBFS, {wet_db:.1} dBFS with suppression");
	assert!(
		dry_db - wet_db > 20.0,
		"suppression removed only {:.1} dB",
		dry_db - wet_db
	);

	run.abort();
}

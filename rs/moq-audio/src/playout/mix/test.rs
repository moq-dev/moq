use super::*;

const RATE: u32 = 48_000;
/// One mixed block, and one write.
const BLOCK: Duration = Duration::from_millis(10);
const FRAMES: usize = 480;
const STRETCH: Duration = Duration::from_millis(100);

/// A mono channel on a bus advanced by hand from `start`.
struct Fixture {
	channel: Channel,
	driver: bus::Driver,
	start: Instant,
}

impl Fixture {
	fn new(stretch: Duration) -> Self {
		let (bus, driver) = bus::Bus::new(bus::Config::default()).unwrap();
		let start = Instant::ZERO.saturating_add(Duration::from_secs(1));
		let mut stream = Stream::new(RATE, crate::Layout::Mono);
		stream.stretch = stretch;
		let channel = Mix::new(bus, bus::Strip::default(), start).sink(stream).unwrap();
		Self { channel, driver, start }
	}

	/// Mix `blocks`.
	fn advance(&mut self, blocks: usize) {
		for _ in 0..blocks {
			self.driver.advance(FRAMES);
		}
	}

	/// Write `blocks` of tone, the first due `ahead` blocks past the next one mixed.
	fn write(&mut self, blocks: usize, ahead: i32) {
		self.write_frames(blocks * FRAMES, ahead);
	}

	/// Write `frames` of tone, the first due `ahead` blocks past the next one mixed.
	fn write_frames(&mut self, frames: usize, ahead: i32) {
		let samples: Vec<u8> = (0..frames)
			.map(|n| 0.25 * (std::f32::consts::TAU * 200.0 * n as f32 / RATE as f32).sin())
			.flat_map(f32::to_le_bytes)
			.collect();
		let end = self.driver.position() as i64 + frames as i64 + i64::from(ahead) * FRAMES as i64;
		let end = Duration::from_secs_f64(end as f64 / f64::from(RATE));
		self.channel.write(&samples).unwrap();
		self.channel.due(self.start.saturating_add(end)).unwrap();
	}
}

/// A channel that runs out while written is one underrun however long it lasts, whether or not it
/// stretches, and running out before its first write or into a declared silence is none.
#[test]
fn running_dry_is_counted_once_a_spell() {
	for stretch in [Duration::ZERO, STRETCH] {
		let mut mix = Fixture::new(stretch);
		mix.advance(3);
		assert_eq!(mix.channel.underruns(), 0, "{stretch:?}: nothing written yet");

		mix.write(2, 0);
		mix.advance(10);
		assert_eq!(mix.channel.underruns(), 1, "{stretch:?}");
		mix.write(2, 0);
		mix.advance(10);
		assert_eq!(mix.channel.underruns(), 2, "{stretch:?}");

		mix.write(2, 0);
		mix.channel.silence();
		// The stopped encoder's last frames still precede the silence.
		mix.write(1, 2);
		mix.advance(10);
		assert_eq!(mix.channel.underruns(), 2, "{stretch:?}: a declared silence");
		mix.channel.resume();
		mix.advance(2);
		mix.write(2, 0);
		mix.advance(1);
		assert_eq!(mix.channel.underruns(), 2, "{stretch:?}: resumed");
		mix.advance(10);
		assert_eq!(mix.channel.underruns(), 3, "{stretch:?}: dry again");

		// Dry on both sides of a silence, with less than a block between them.
		mix.channel.silence();
		mix.channel.resume();
		mix.write_frames(FRAMES / 2, 0);
		mix.advance(10);
		assert_eq!(mix.channel.underruns(), 4, "{stretch:?}: dry across a silence");
		assert_eq!(mix.channel.trimmed(), Duration::ZERO, "{stretch:?}");
	}
}

/// Declared silence carries the quiet background through the wait for the next utterance.
#[kio::test]
async fn declared_silence_is_comfort_noise() {
	for stretch in [crate::playout::DEFAULT_STRETCH, Duration::ZERO] {
		let (bus, mut driver) = bus::Bus::new(bus::Config::default()).unwrap();
		let strip = bus::Strip::default();
		let program = bus.mix();
		program.route(&strip);
		let mut reader = program.reader();
		let start = Instant::now();
		let mut stream = Stream::new(RATE, crate::Layout::Stereo);
		stream.stretch = stretch;
		let mut channel = Mix::new(bus, strip, start).sink(stream).unwrap();
		let quiet = 0.0002f32;
		let pcm = |level: f32| level.to_ne_bytes().repeat(10 * FRAMES * 2);
		assert_eq!(channel.write(&pcm(quiet)).unwrap(), 10 * FRAMES);
		channel.due(start.saturating_add(BLOCK * 10)).unwrap();
		channel.silence();

		for tick in 0..116 {
			if tick == 110 {
				channel.resume();
				channel.write(&pcm(0.5)).unwrap();
				// Five more blocks of noise before the first resumed sample.
				channel.due(Instant::now().saturating_add(BLOCK * 15)).unwrap();
			}
			kio::clock::sleep(BLOCK).await;
			driver.advance(FRAMES);
			let block = reader.read().await.unwrap();
			match tick {
				0..10 => assert!(block.data.iter().all(|&sample| sample == quiet)),
				10..115 => {
					let samples = &block.data;
					let rms =
						(samples.iter().map(|&s| f64::from(s).powi(2)).sum::<f64>() / samples.len() as f64).sqrt();
					assert!(
						(rms - f64::from(quiet)).abs() < 0.00001,
						"{stretch:?} block {tick}: {rms}"
					);
					assert!(samples.iter().any(|&sample| sample < 0.0));
				}
				_ => assert!(block.data.iter().all(|&sample| sample == 0.5)),
			}
			assert_eq!(channel.underruns(), 0);
		}
	}
}

/// A resume can be queued before the previous utterance drains. A clock
/// jump into the pause still leaves the new utterance at its own position.
#[kio::test]
async fn a_queued_resume_keeps_the_pause_after_the_tail() {
	for stretch in [crate::playout::DEFAULT_STRETCH, Duration::ZERO] {
		let (bus, mut driver) = bus::Bus::new(bus::Config::default()).unwrap();
		let strip = bus::Strip::default();
		let tap = bus.tap(&strip);
		let mut reader = tap.reader();
		let start = Instant::now();
		let mut stream = Stream::new(RATE, crate::Layout::Stereo);
		stream.stretch = stretch;
		let mut channel = Mix::new(bus, strip, start).sink(stream).unwrap();
		let pcm = |level: f32| level.to_ne_bytes().repeat(4 * FRAMES * 2);
		channel.write(&pcm(0.0002)).unwrap();
		channel.due(start.saturating_add(BLOCK * 4)).unwrap();
		channel.silence();
		channel.resume();
		channel.write(&pcm(0.5)).unwrap();
		channel.due(start.saturating_add(BLOCK * 12)).unwrap();
		channel.silence();

		driver.advance(4 * FRAMES);
		assert!(reader.read().await.unwrap().data.iter().all(|&s| s == 0.0002));
		driver.skip(FRAMES as u64);
		driver.advance(4 * FRAMES);
		let block = reader.read().await.unwrap();
		let (noise, resumed) = block.data.split_at(3 * FRAMES * 2);
		assert!(noise.iter().any(|&s| s < 0.0));
		assert!(noise.iter().all(|s| s.abs() <= 0.0002 * 3f32.sqrt()));
		assert!(resumed.iter().all(|&s| s == 0.5));
		assert_eq!(channel.underruns(), 0);
	}
}

/// An exact channel's late writes lose what the bus already mixed, consecutive ones in one spell.
#[test]
fn late_writes_are_trimmed_a_spell_at_a_time() {
	let mut mix = Fixture::new(Duration::ZERO);
	mix.advance(5);
	mix.write(2, -1);
	mix.advance(1);
	mix.write(2, -1);
	assert_eq!((mix.channel.skips(), mix.channel.trimmed()), (1, BLOCK * 2));
	mix.advance(1);
	mix.write(2, 0);
	mix.advance(2);
	mix.write(2, -1);
	assert_eq!((mix.channel.skips(), mix.channel.trimmed()), (2, BLOCK * 3));
	assert_eq!(mix.channel.accelerated(), Duration::ZERO);
}

/// A stretched channel speeds up onto its clock within the bound, and skips onto it past that.
#[test]
fn a_stretched_channel_reports_what_it_sped_up_and_skipped() {
	let lagging = |lag: i32| {
		let mut mix = Fixture::new(STRETCH);
		mix.advance(5);
		mix.write(10, 0);
		mix.advance(2);
		// It follows what is queued, but is due `lag` blocks before that ends.
		mix.write(10, 8 - lag);
		mix.advance(30);
		(mix.channel.skips(), mix.channel.trimmed(), mix.channel.accelerated())
	};
	let (skips, trimmed, accelerated) = lagging(5);
	assert_eq!((skips, trimmed), (0, Duration::ZERO));
	assert!(
		accelerated > Duration::ZERO && accelerated <= BLOCK * 5,
		"{accelerated:?}"
	);

	let (skips, trimmed, _) = lagging(15);
	assert_eq!((skips, trimmed), (1, BLOCK * 15));
}

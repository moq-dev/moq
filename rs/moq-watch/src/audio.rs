//! Where a [`Player`](crate::Player)'s audio goes: PCM the caller pulls, or a speaker.

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::task::Poll;
use std::time::Duration;

use kio::clock::Instant;
use moq_audio::{Error, bus, playout};

/// How far each advance of a pulled mix moves it: short enough that a reader
/// waits no longer than a device period would, long enough to cost little.
const BLOCK: Duration = Duration::from_millis(10);

/// Where the player's audio goes.
#[derive(Clone)]
#[non_exhaustive]
pub enum Output {
	/// Mixed into PCM of this format, which [`Player::pcm`](crate::Player::pcm) reads as
	/// the player's clock advances it in real time.
	Pcm(Format),
	/// Played through a speaker, opened once audio first plays and kept for the
	/// player's life. Requires the `speaker` feature.
	#[cfg(feature = "speaker")]
	Speaker(Speaker),
}

impl std::fmt::Debug for Output {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		match self {
			Self::Pcm(format) => f.debug_tuple("Pcm").field(format).finish(),
			#[cfg(feature = "speaker")]
			Self::Speaker(_) => f.write_str("Speaker"),
		}
	}
}

/// The shape of pulled PCM: interleaved native-endian `f32`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Format {
	/// Samples per second per channel.
	pub sample_rate: u32,
	/// Speaker positions, which every rendition is remixed to.
	pub layout: moq_audio::Layout,
}

/// 48 kHz stereo, what Opus decodes to.
impl Default for Format {
	fn default() -> Self {
		Self {
			sample_rate: 48_000,
			layout: moq_audio::Layout::Stereo,
		}
	}
}

/// The player's audio as PCM, in blocks the player's clock mixes in real time.
///
/// A block is silence while nothing plays, so the blocks run on without gaps and
/// each one's [`position`](moq_audio::bus::Block::position), in sample frames from the
/// player's start, is where it sounds on the wall clock. A reader that falls more than
/// 200 ms behind skips ahead, losing its oldest audio, and the position shows the jump.
pub struct Pcm {
	reader: bus::Reader,
	start: Instant,
}

impl Pcm {
	/// The next block, or `None` once the player is gone and every block was read.
	#[kio::wrapper]
	pub fn poll_read(&mut self, waiter: &kio::Waiter) -> Poll<Option<bus::Block>> {
		self.reader.poll_read(waiter)
	}

	/// When position 0 sounds: each block sounds at this plus its position over the rate.
	pub fn start(&self) -> Instant {
		self.start
	}
}

/// A speaker the player opens once audio first plays and keeps for its life.
///
/// Clone it before handing it to [`Output::Speaker`] to reach the engine, such as to
/// [`observe`](moq_audio::playback::Engine::observe) what it plays.
#[cfg(feature = "speaker")]
#[derive(Clone)]
pub struct Speaker(Arc<Device>);

#[cfg(feature = "speaker")]
struct Device {
	config: moq_audio::playback::Config,
	/// Serializes the open, so two renditions starting at once share one engine.
	opening: kio::Shared<bool>,
	engine: kio::Producer<Option<moq_audio::playback::Engine>>,
}

#[cfg(feature = "speaker")]
impl Speaker {
	/// A speaker that opens `config`'s device.
	pub fn new(config: moq_audio::playback::Config) -> Self {
		Self(Arc::new(Device {
			config,
			opening: Default::default(),
			engine: kio::Producer::new(None),
		}))
	}

	/// The engine once the player opened it.
	pub fn engine(&self) -> Option<moq_audio::playback::Engine> {
		self.0.engine.read().clone()
	}

	/// Resolves with the engine once the player opened it.
	#[kio::wrapper]
	pub fn poll_opened(&self, waiter: &kio::Waiter) -> Poll<moq_audio::playback::Engine> {
		match self.0.engine.poll_ref(waiter, |engine| match engine.as_ref() {
			Some(engine) => Poll::Ready(engine.clone()),
			None => Poll::Pending,
		}) {
			Poll::Ready(Ok(engine)) => Poll::Ready(engine),
			// The player holds the producer for as long as it can open the engine.
			Poll::Ready(Err(_)) | Poll::Pending => Poll::Pending,
		}
	}

	/// Open the engine, or the one already open.
	async fn open(&self) -> Result<moq_audio::playback::Engine, Error> {
		let _opening = crate::media::Lease::acquire(&self.0.opening).await;
		if let Some(engine) = self.engine() {
			return Ok(engine);
		}
		let engine = moq_audio::playback::Engine::open(self.0.config.clone()).await?;
		if let Ok(mut slot) = self.0.engine.write() {
			*slot = Some(engine.clone());
		}
		Ok(engine)
	}
}

/// The volume every sink plays at, set while they play.
#[derive(Clone, Default)]
pub(crate) struct Volume(Arc<AtomicU32>);

impl Volume {
	pub(crate) fn new(volume: f32) -> Self {
		let held = Self::default();
		held.set(volume);
		held
	}

	/// Set the volume from `0.0` (silent) to `1.0` (unchanged), clamped. A non-finite one is ignored.
	pub(crate) fn set(&self, volume: f32) {
		if volume.is_finite() {
			self.0.store(volume.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
		}
	}

	pub(crate) fn get(&self) -> f32 {
		f32::from_bits(self.0.load(Ordering::Relaxed))
	}
}

/// The pulled mix: the bus the player's audio plays into, and the clock driving it.
pub(crate) struct Mixed {
	bus: bus::Bus,
	strip: bus::Strip,
	/// Held so the mix stays routed for its readers.
	mix: bus::Mix,
	start: Instant,
}

impl Mixed {
	/// A bus mixing to `format`, and the task that advances it in real time from now.
	pub(crate) fn new(format: Format) -> Result<(Self, impl Future<Output = ()> + Send + 'static), Error> {
		let mut config = bus::Config::default();
		config.sample_rate = format.sample_rate;
		config.layout = format.layout;
		let (bus, driver) = bus::Bus::new(config)?;
		let strip = bus::Strip::default();
		let mix = bus.mix();
		mix.route(&strip);
		let start = kio::clock::now();
		let mixed = Self { bus, strip, mix, start };
		Ok((mixed, drive(driver, start, format.sample_rate)))
	}

	pub(crate) fn reader(&self) -> Pcm {
		Pcm {
			reader: self.mix.reader(),
			start: self.start,
		}
	}

	pub(crate) fn set_volume(&self, volume: f32) {
		self.strip.set_gain(volume);
	}

	fn output(&self) -> playout::Mix {
		playout::Mix::new(self.bus.clone(), self.strip.clone(), self.start)
	}
}

/// Advance `driver` as the clock moves from `start`, sample-exact, a block at a time.
async fn drive(mut driver: bus::Driver, start: Instant, rate: u32) {
	// A wake late by a stall mixes what it missed a second at a time, as the bus allocates
	// what one advance mixes.
	let most = u64::from(rate);
	let mut advanced = 0u64;
	loop {
		let elapsed = kio::clock::now().saturating_duration_since(start);
		let due = (elapsed.as_nanos() * u128::from(rate) / 1_000_000_000) as u64;
		while advanced < due {
			let frames = (due - advanced).min(most);
			driver.advance(frames as usize);
			advanced += frames;
		}
		// The next block boundary, on the same clock the frames were counted on.
		let blocks = elapsed.as_nanos() / BLOCK.as_nanos() + 1;
		let next = Duration::from_nanos((blocks * BLOCK.as_nanos()) as u64);
		kio::clock::sleep_until(start.saturating_add(next)).await;
	}
}

/// Where the media task opens sinks: the pulled mix or the speaker.
#[derive(Clone)]
pub(crate) enum Mixer {
	Pcm(playout::Mix),
	#[cfg(feature = "speaker")]
	Device {
		engine: moq_audio::playback::Engine,
		volume: Volume,
	},
}

impl Mixer {
	/// Open where `output` sends audio: the pulled mix already made, or the speaker.
	pub(crate) async fn open(output: &Output, mixed: Option<&Mixed>, volume: &Volume) -> anyhow::Result<Self> {
		let _ = volume;
		match output {
			Output::Pcm(_) => {
				let mixed = mixed.ok_or_else(|| anyhow::anyhow!("pulled PCM without its mix"))?;
				Ok(Self::Pcm(mixed.output()))
			}
			#[cfg(feature = "speaker")]
			Output::Speaker(speaker) => Ok(Self::Device {
				engine: speaker.open().await?,
				volume: volume.clone(),
			}),
		}
	}
}

impl playout::Output for Mixer {
	type Sink = Sink;

	fn sink(&mut self, stream: playout::Stream) -> Result<Sink, Error> {
		match self {
			Self::Pcm(mix) => Ok(Sink::Pcm(Box::new(mix.sink(stream)?))),
			#[cfg(feature = "speaker")]
			Self::Device { engine, volume } => {
				let sink = playout::Output::sink(engine, stream)?;
				let applied = volume.get();
				sink.control().set_volume(applied);
				Ok(Sink::Device {
					sink,
					volume: volume.clone(),
					applied,
				})
			}
		}
	}
}

/// One stream of a [`Mixer`].
pub(crate) enum Sink {
	Pcm(Box<playout::Channel>),
	#[cfg(feature = "speaker")]
	Device {
		sink: moq_audio::playback::Sink,
		volume: Volume,
		/// The volume last handed to the sink, so a change reaches it on the next write.
		applied: f32,
	},
}

impl playout::Sink for Sink {
	fn write(&mut self, samples: &[u8]) -> Result<usize, Error> {
		match self {
			Self::Pcm(sink) => sink.write(samples),
			#[cfg(feature = "speaker")]
			Self::Device { sink, volume, applied } => {
				let wanted = volume.get();
				if wanted != *applied {
					sink.control().set_volume(wanted);
					*applied = wanted;
				}
				playout::Sink::write(sink, samples)
			}
		}
	}

	fn due(&mut self, at: Instant) -> Result<(), Error> {
		match self {
			Self::Pcm(sink) => sink.due(at),
			#[cfg(feature = "speaker")]
			Self::Device { sink, .. } => playout::Sink::due(sink, at),
		}
	}

	fn buffered(&self) -> Duration {
		match self {
			Self::Pcm(sink) => sink.buffered(),
			#[cfg(feature = "speaker")]
			Self::Device { sink, .. } => playout::Sink::buffered(sink),
		}
	}

	fn room(&self) -> Duration {
		match self {
			Self::Pcm(sink) => sink.room(),
			#[cfg(feature = "speaker")]
			Self::Device { sink, .. } => playout::Sink::room(sink),
		}
	}

	async fn finish(self) {
		match self {
			Self::Pcm(sink) => sink.finish().await,
			#[cfg(feature = "speaker")]
			Self::Device { sink, .. } => playout::Sink::finish(sink).await,
		}
	}

	fn set_latency(&mut self, latency: Duration) -> Result<(), Error> {
		match self {
			Self::Pcm(sink) => sink.set_latency(latency),
			#[cfg(feature = "speaker")]
			Self::Device { sink, .. } => playout::Sink::set_latency(sink, latency),
		}
	}

	fn output_latency(&self) -> Option<Duration> {
		match self {
			Self::Pcm(sink) => sink.output_latency(),
			#[cfg(feature = "speaker")]
			Self::Device { sink, .. } => playout::Sink::output_latency(sink),
		}
	}

	fn underruns(&self) -> u64 {
		match self {
			Self::Pcm(sink) => sink.underruns(),
			#[cfg(feature = "speaker")]
			Self::Device { sink, .. } => playout::Sink::underruns(sink),
		}
	}

	fn skips(&self) -> u64 {
		match self {
			Self::Pcm(sink) => sink.skips(),
			#[cfg(feature = "speaker")]
			Self::Device { sink, .. } => playout::Sink::skips(sink),
		}
	}

	fn trimmed(&self) -> Duration {
		match self {
			Self::Pcm(sink) => sink.trimmed(),
			#[cfg(feature = "speaker")]
			Self::Device { sink, .. } => playout::Sink::trimmed(sink),
		}
	}

	fn accelerated(&self) -> Duration {
		match self {
			Self::Pcm(sink) => sink.accelerated(),
			#[cfg(feature = "speaker")]
			Self::Device { sink, .. } => playout::Sink::accelerated(sink),
		}
	}

	fn silence(&mut self) {
		match self {
			Self::Pcm(sink) => sink.silence(),
			#[cfg(feature = "speaker")]
			Self::Device { sink, .. } => playout::Sink::silence(sink),
		}
	}

	fn resume(&mut self) {
		match self {
			Self::Pcm(sink) => sink.resume(),
			#[cfg(feature = "speaker")]
			Self::Device { sink, .. } => playout::Sink::resume(sink),
		}
	}
}

/// Where a [`Player`](crate::Player)'s audio is sounding, read from any thread.
#[derive(Clone)]
pub struct Playhead(pub(crate) crate::timeline::Playhead);

impl Playhead {
	/// The media time sounding at `now`, or `None` while no audio plays.
	pub fn at(&self, now: Instant) -> Option<Duration> {
		self.0.at(now)
	}
}

/// Audio resuming after a declared silence, as the player plays it.
pub type Utterance = playout::Utterance;

/// Each [`Utterance`] the player plays, in order.
///
/// Holds the first 256 while nobody reads, dropping newer ones past that.
pub struct Utterances(pub(crate) kio::Queue<Utterance>);

impl Utterances {
	/// The next utterance, or `None` once the player is gone and every one was read.
	#[kio::wrapper]
	pub fn poll_next(&mut self, waiter: &kio::Waiter) -> Poll<Option<Utterance>> {
		self.0.poll_pop(waiter).map(Result::ok)
	}
}

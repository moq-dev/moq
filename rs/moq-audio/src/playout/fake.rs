//! A deviceless [`Output`] for tests: it records what the speaker would have
//! played and when, on the ambient clock, so a paused runtime measures playback
//! without waiting on it.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use kio::clock::Instant;

use super::output::{Output, Sink, Stream};
use crate::{Error, ring};

/// What [`playback::Sink`](crate::playback::Sink) reports as its room past the latency it opened on.
const SINK_ROOM: Duration = Duration::from_secs(2);

/// One write, as the speaker plays it.
#[derive(Clone, Copy, Debug)]
pub(super) struct Played {
	/// Which sink it went through, in the order they were opened.
	pub sink: usize,
	/// Which utterance on that sink: each [`Sink::resume`] starts another.
	pub utterance: usize,
	/// Its first sample, which tells a test's renditions apart.
	pub sample: f32,
	/// When this packet entered the playback ring.
	pub written: Instant,
	/// When it starts sounding.
	pub from: Instant,
	/// When it stops sounding, which is earlier than its length if the sink was
	/// dropped first.
	pub to: Instant,
}

/// The window and speaker in one, recording instead of presenting.
#[derive(Clone, Default)]
pub(super) struct Recorder {
	pub output: Option<Duration>,
	state: Arc<Mutex<State>>,
}

#[derive(Default)]
struct State {
	played: Vec<Played>,
	latencies: Vec<Duration>,
	sinks: usize,
}

impl Recorder {
	/// Everything the speaker played, in write order.
	pub fn played(&self) -> Vec<Played> {
		self.state.lock().unwrap().played.clone()
	}

	pub fn latencies(&self) -> Vec<Duration> {
		self.state.lock().unwrap().latencies.clone()
	}
}

impl Output for Recorder {
	type Sink = FakeSink;

	fn sink(&mut self, input: Stream) -> Result<FakeSink, Error> {
		let id = {
			let mut state = self.state.lock().unwrap();
			state.sinks += 1;
			state.latencies.push(input.latency);
			state.sinks - 1
		};
		Ok(FakeSink {
			output: self.output,
			state: self.state.clone(),
			id,
			stride: input.layout.channels() as usize * size_of::<f32>(),
			sample_rate: input.sample_rate,
			latency: input.latency,
			opened: input.latency,
			capacity: input.latency + RING_HEADROOM,
			refill: false,
			declared: false,
			resuming: false,
			utterance: 0,
			prime: Some(input.latency),
			pending: Vec::new(),
			queued: Duration::ZERO,
			// A real sink's ring starts out holding its latency in silence, which is
			// why the first sample written sounds that much later.
			end: Instant::now().saturating_add(input.latency),
			underruns: 0,
		})
	}
}

/// The real ring's room past the latency it opens on, and the processing window
/// a latency must leave free of it (`moq_audio::playback::Sink::set_latency`).
const RING_HEADROOM: Duration = Duration::from_secs(3);
const RING_WINDOW: Duration = Duration::from_millis(30);

/// What an underrun waits for before playing again: the real ring's 30 ms
/// stretch window and a 10 ms device period.
const CUSHION: Duration = Duration::from_millis(40);

/// A speaker draining in real time from the moment the sink opens.
pub(super) struct FakeSink {
	output: Option<Duration>,
	state: Arc<Mutex<State>>,
	id: usize,
	stride: usize,
	sample_rate: u32,
	latency: Duration,
	/// The latency it opened on.
	opened: Duration,
	/// How much the real ring holds, past which a latency fails and a write drops as there.
	capacity: Duration,
	refill: bool,
	/// Running dry is a declared silence rather than an underrun.
	declared: bool,
	/// The next write starts the next utterance one latency out.
	resuming: bool,
	utterance: usize,
	prime: Option<Duration>,
	pending: Vec<(f32, Duration)>,
	queued: Duration,
	/// When everything written so far has played.
	end: Instant,
	/// What [`Sink::underruns`] reports, which a test sets.
	pub(super) underruns: u64,
}

impl Sink for FakeSink {
	fn set_latency(&mut self, latency: Duration) -> Result<(), Error> {
		if latency + RING_WINDOW >= self.capacity {
			return Err(Error::Unsupported("past the ring's capacity".into()));
		}
		self.latency = latency;
		Ok(())
	}

	/// Playing onto the clock is the real ring's stretch, which this fake leaves out.
	fn due(&mut self, _at: Instant) -> Result<(), Error> {
		Ok(())
	}

	async fn finish(mut self) {
		// A finite short tail drains even when it cannot refill the target.
		if self.prime.take().is_some() {
			self.end = Instant::now();
		}
		if self.refill {
			self.release();
		}
		kio::clock::sleep_until(self.end).await;
	}

	fn write(&mut self, samples: &[u8]) -> Result<usize, Error> {
		assert!(samples.len().is_multiple_of(self.stride), "misaligned write");
		let now = Instant::now();
		// DSP and clock drift are tested in moq-audio's real ring. This fake
		// models its emergency recovery: no synthetic padding, and no PCM
		// heard until fresh writes refill one stretch window and a device
		// period after a genuine gap.
		if let Some(prime) = self.prime.take() {
			self.end = now.saturating_add(prime);
			// The opening silence already holds the first utterance one latency out.
			if std::mem::take(&mut self.resuming) {
				self.declared = false;
				self.utterance += 1;
			}
		} else if std::mem::take(&mut self.resuming) {
			self.utterance += 1;
			// Comfort noise tops the queue up to the latency ahead of the utterance.
			if self.refill {
				self.release();
			}
			self.declared = false;
			let ahead = self.end.saturating_duration_since(now);
			self.end = self.end.max(now).saturating_add(self.latency.saturating_sub(ahead));
		} else if self.end < now {
			// Comfort noise filled a declared silence, so this plays as it lands.
			if self.declared {
				self.end = now;
			} else {
				self.refill = true;
			}
		}

		let frames = (samples.len() / self.stride) as u64;
		let duration = Duration::from_nanos(frames * 1_000_000_000 / self.sample_rate as u64);
		let sample = samples
			.first_chunk::<4>()
			.map(|bytes| f32::from_le_bytes(*bytes))
			.unwrap_or_default();
		// A write past the ring's capacity is dropped, as the real ring drops it.
		if self.buffered() + duration > self.capacity {
			return Ok(0);
		}
		if self.refill {
			self.pending.push((sample, duration));
			self.queued += duration;
			if self.queued >= CUSHION {
				self.release();
			}
		} else {
			self.play(sample, duration);
		}
		Ok(frames as usize)
	}

	fn silence(&mut self) {
		self.declared = true;
	}

	fn resume(&mut self) {
		self.resuming = true;
	}

	fn output_latency(&self) -> Option<Duration> {
		self.output
	}

	fn room(&self) -> Duration {
		self.opened + SINK_ROOM
	}

	fn underruns(&self) -> u64 {
		self.underruns
	}

	fn buffered(&self) -> Duration {
		if let Some(prime) = self.prime {
			prime
		} else if self.refill {
			self.queued
		} else {
			self.end.saturating_duration_since(Instant::now())
		}
	}
}

impl FakeSink {
	fn play(&mut self, sample: f32, duration: Duration) {
		self.state.lock().unwrap().played.push(Played {
			sink: self.id,
			utterance: self.utterance,
			sample,
			written: Instant::now(),
			from: self.end,
			to: self.end.saturating_add(duration),
		});
		self.end = self.end.saturating_add(duration);
	}

	/// Play the refill held back, starting now.
	fn release(&mut self) {
		self.end = Instant::now();
		let pending = std::mem::take(&mut self.pending);
		for (sample, duration) in pending {
			self.play(sample, duration);
		}
		self.queued = Duration::ZERO;
		self.refill = false;
	}
}

impl Drop for FakeSink {
	/// A dropped sink leaves the mix, cutting off whatever it still held.
	fn drop(&mut self) {
		let now = Instant::now();
		let mut state = self.state.lock().unwrap();
		state.played.retain_mut(|played| {
			if played.sink == self.id {
				played.to = played.to.min(now);
			}
			played.from < played.to
		});
	}
}

/// How often a [`Device`] reads, one period at a time.
pub(super) const PERIOD: Duration = Duration::from_millis(10);

/// A device reading the real playback ring on the ambient clock, whose output latency a test
/// moves as a headset connecting does. It records what each instant sounds.
#[derive(Clone)]
pub(super) struct Device {
	state: Arc<Mutex<DeviceState>>,
}

/// The ambient and the host clock at one instant, which carries one onto the other.
#[derive(Clone, Copy)]
pub(super) struct Anchor {
	ambient: Instant,
	host: ring::Instant,
}

impl Anchor {
	fn now() -> Self {
		Self {
			ambient: Instant::now(),
			host: ring::host(),
		}
	}

	/// The host's instant at the ambient `at`, which may precede the anchor.
	pub fn host(&self, at: Instant) -> ring::Instant {
		match at.checked_duration_since(self.ambient) {
			Some(since) => self.host + since,
			None => self.host - self.ambient.duration_since(at),
		}
	}
}

struct DeviceState {
	/// How long after a read its first frame sounds.
	delay: Duration,
	/// The open ring's reader, on the anchor its [`DeviceSink`] writes by.
	ring: Option<(Anchor, ring::Consumer)>,
	/// When each period started sounding, and its first sample.
	heard: Vec<(Instant, f32)>,
}

impl Device {
	pub fn new(delay: Duration) -> Self {
		Self {
			state: Arc::new(Mutex::new(DeviceState {
				delay,
				ring: None,
				heard: Vec::new(),
			})),
		}
	}

	pub fn set_delay(&self, delay: Duration) {
		self.state.lock().unwrap().delay = delay;
	}

	pub fn heard(&self) -> Vec<(Instant, f32)> {
		self.state.lock().unwrap().heard.clone()
	}

	/// Take one period, as the device's callback does.
	pub fn read(&self) {
		let state = &mut *self.state.lock().unwrap();
		let Some((anchor, cons)) = &mut state.ring else { return };
		let frames = (PERIOD.as_secs_f64() * f64::from(DEVICE_RATE)) as usize;
		let mut out = vec![0.0; frames];
		let at = Instant::now().saturating_add(state.delay);
		cons.heard((state.delay.as_secs_f64() * f64::from(DEVICE_RATE)) as usize);
		cons.read_at(&mut out, anchor.host(at), frames, frames);
		// A device whose latency fell sounds this over what it had yet to play.
		state.heard.retain(|(sounded, _)| *sounded < at);
		state.heard.push((at, out[0]));
	}
}

/// The rate a [`Device`] runs at, which its stream must match.
const DEVICE_RATE: u32 = 48_000;

impl Output for Device {
	type Sink = DeviceSink;

	fn sink(&mut self, input: Stream) -> Result<DeviceSink, Error> {
		assert_eq!((input.sample_rate, input.layout.channels()), (DEVICE_RATE, 1));
		let (prod, cons) = ring::channel(
			1,
			DEVICE_RATE,
			DEVICE_RATE,
			ring::Config {
				latency: input.latency,
				capacity: input.latency + RING_HEADROOM,
				correction: ring::Correction::Stretch,
				comfort: true,
			},
		);
		cons.start();
		// Taken once the ring counts time: host time passes while a paused ambient clock stands
		// still, so an earlier anchor reads as before the ring began, which it takes for zero.
		let anchor = Anchor::now();
		self.state.lock().unwrap().ring = Some((anchor, cons));
		Ok(DeviceSink {
			device: self.clone(),
			anchor,
			prod,
			stretch: input.stretch,
			room: input.latency + SINK_ROOM,
		})
	}
}

/// A stream into a [`Device`].
pub(super) struct DeviceSink {
	device: Device,
	pub(super) anchor: Anchor,
	prod: ring::Producer,
	stretch: Duration,
	room: Duration,
}

impl Sink for DeviceSink {
	fn write(&mut self, samples: &[u8]) -> Result<usize, Error> {
		let pcm: Vec<f32> = samples
			.as_chunks::<4>()
			.0
			.iter()
			.map(|bytes| f32::from_le_bytes(*bytes))
			.collect();
		assert!(
			matches!(self.prod.push(&pcm), ring::Push::Ok),
			"the ring took every frame"
		);
		Ok(pcm.len())
	}

	fn due(&mut self, at: Instant) -> Result<(), Error> {
		self.prod.due(self.anchor.host(at), self.stretch);
		Ok(())
	}

	fn buffered(&self) -> Duration {
		self.prod.heard_in(self.anchor.host(Instant::now()))
	}

	fn room(&self) -> Duration {
		self.room
	}

	async fn finish(self) {
		kio::clock::sleep(self.buffered()).await;
	}

	fn set_latency(&mut self, latency: Duration) -> Result<(), Error> {
		assert!(self.prod.set_latency(latency), "the ring holds {latency:?}");
		Ok(())
	}

	/// As `playback::Sink` reports it: the delay after a read, plus one period.
	fn output_latency(&self) -> Option<Duration> {
		Some(self.device.state.lock().unwrap().delay + PERIOD)
	}
}

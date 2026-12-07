//! A deviceless [`Output`] for tests: it records what the speaker would have
//! played and when, on the ambient clock, so a paused runtime measures playback
//! without waiting on it.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use kio::clock::Instant;

use super::output::{Output, Sink};
use crate::Error;
use crate::playback::{Input, Write};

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
	/// When it starts sounding.
	pub from: Instant,
	/// When it stops sounding, which is earlier than its length if the sink was
	/// dropped first.
	pub to: Instant,
}

/// The window and speaker in one, recording instead of presenting.
#[derive(Clone, Default)]
pub(super) struct Recorder {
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

	fn sink(&self, input: Input, _stretch: Duration) -> Result<FakeSink, Error> {
		assert_eq!(input.format, crate::Format::F32, "the fake sink only reads f32");
		let id = {
			let mut state = self.state.lock().unwrap();
			state.sinks += 1;
			state.latencies.push(input.latency);
			state.sinks - 1
		};
		Ok(FakeSink {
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
	fn due(&mut self, _at: Instant, _stretch: Duration) -> Result<(), Error> {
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

	fn write(&mut self, samples: &[u8]) -> Result<Write, Error> {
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
		let mut written = Write::default();
		// A write past the ring's capacity is dropped, as the real ring drops it.
		if self.buffered() + duration > self.capacity {
			written.dropped_sample_frames = frames as usize;
			return Ok(written);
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
		written.accepted_sample_frames = frames as usize;
		Ok(written)
	}

	fn silence(&mut self) {
		self.declared = true;
	}

	fn resume(&mut self) {
		self.resuming = true;
	}

	/// A device that has not reported its latency, as before its first callback.
	fn output_latency(&self) -> Option<Duration> {
		None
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


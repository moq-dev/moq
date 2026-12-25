//! Where a [`Playout`](super::Playout) writes: the speaker's sinks, or a bus.

use std::time::Duration;

use kio::clock::Instant;

use crate::{Error, Layout};

/// One stream a [`Playout`](super::Playout) opens: interleaved native-endian
/// `f32` PCM in this shape.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Stream {
	/// Samples per second per channel.
	pub sample_rate: u32,
	/// Speaker meaning and channel order.
	pub layout: Layout,
	/// How much audio to hold ahead of where it is heard, which also sizes what
	/// the stream holds. Never below [`MIN_LATENCY`](super::MIN_LATENCY).
	pub latency: Duration,
	/// How far audio may trail its clock before it skips onto it; zero turns the
	/// time stretch off, placing each write exactly.
	pub stretch: Duration,
	/// Extra tolerance for early media, independent of the mixer's glide.
	pub lookahead: Duration,
}

impl Stream {
	/// A stream of `layout` at `sample_rate`, held [`MIN_LATENCY`](super::MIN_LATENCY)
	/// deep with the time stretch off.
	pub fn new(sample_rate: u32, layout: Layout) -> Self {
		Self {
			sample_rate,
			layout,
			latency: super::MIN_LATENCY,
			stretch: Duration::ZERO,
			lookahead: Duration::ZERO,
		}
	}
}

/// Opens the streams a [`Playout`](super::Playout) writes to: one per stretch of
/// continuous media, since a break the player skips starts a fresh one.
pub trait Output: Send + 'static {
	/// One stream of PCM.
	type Sink: Sink;

	/// Open a stream of PCM shaped as `stream` says.
	fn sink(&mut self, stream: Stream) -> Result<Self::Sink, Error>;
}

/// One stream of PCM on its way to be heard, cut off when dropped.
///
/// What a [`Playout`](super::Playout) needs of a stream. The defaults suit an
/// output with no device of its own, such as a [`bus`](crate::bus) through
/// [`Mix`](super::Mix), which overrides only [`output_latency`](Self::output_latency).
pub trait Sink: Send + 'static {
	/// Queue interleaved `f32` samples behind what is already written, returning
	/// how many sample frames it accepted. The rest were dropped to keep it live.
	fn write(&mut self, samples: &[u8]) -> Result<usize, Error>;

	/// The audio written so far is due to finish sounding at `at`.
	fn due(&mut self, at: Instant) -> Result<(), Error>;

	/// How much audio is queued ahead of where it is heard.
	fn buffered(&self) -> Duration;

	/// How far ahead of its due time audio may be written: what the stream can hold.
	fn room(&self) -> Duration;

	/// Play every queued sample before releasing the stream.
	fn finish(self) -> impl Future<Output = ()> + Send;

	/// Hold `latency` against jitter, without replacing the stream. By default the
	/// positions [`due`](Self::due) gives carry the delay, so there is none to hold.
	fn set_latency(&mut self, latency: Duration) -> Result<(), Error> {
		let _ = latency;
		Ok(())
	}

	/// How long the device takes to sound what it reads, once it has reported it.
	/// Until then, and by default, a fixed delay is floored at
	/// [`MIN_LATENCY`](super::MIN_LATENCY). Report zero for an output with no device,
	/// as [`Mix`](super::Mix) does.
	fn output_latency(&self) -> Option<Duration> {
		None
	}

	/// How many times the stream ran dry while still being written. Zero by
	/// default: a stream that does not count them.
	fn underruns(&self) -> u64 {
		0
	}

	/// Spells of discarding audio [`write`](Self::write) accepted, each one jump
	/// however much it spans. Zero by default, and for a
	/// `playback::Engine`'s sinks, whose jumps its
	/// `playback::Observer` counts.
	fn skips(&self) -> u64 {
		0
	}

	/// The accepted audio those [`skips`](Self::skips) discarded.
	fn trimmed(&self) -> Duration {
		Duration::ZERO
	}

	/// Audio the time stretch removed by playing faster. Zero by default: a stream
	/// that never stretches.
	fn accelerated(&self) -> Duration {
		Duration::ZERO
	}

	/// The audio written so far is followed by a declared silence. Nothing by
	/// default: a stream that runs out plays silence.
	fn silence(&mut self) {}

	/// The next write starts the next utterance after a declared silence.
	/// Nothing by default: each write is placed by [`due`](Self::due).
	fn resume(&mut self) {}
}

#[cfg(feature = "playback")]
mod device {
	use std::time::Duration;

	use kio::clock::Instant;

	use super::{Output, Sink, Stream};
	use crate::{Error, Format, playback};

	/// How far past the latency it opened on a [`playback::Sink`] may be asked to hold.
	/// Its ring reaches three seconds past that latency, less a 30 ms processing window
	/// ([`playback::Sink::set_latency`]), so this leaves margin, and it covers audio's
	/// reach past the delay.
	const SINK_ROOM: Duration = Duration::from_secs(2);

	impl Output for playback::Engine {
		type Sink = playback::Sink;

		fn sink(&mut self, stream: Stream) -> Result<playback::Sink, Error> {
			let mut sink = playback::Engine::sink(
				self,
				playback::Input {
					format: Format::F32,
					sample_rate: stream.sample_rate,
					layout: stream.layout,
					latency: stream.latency,
				},
			)?;
			sink.stretch = if stream.stretch.is_zero() {
				Duration::ZERO
			} else {
				stream.stretch.max(stream.lookahead)
			};
			Ok(sink)
		}
	}

	impl Sink for playback::Sink {
		fn write(&mut self, samples: &[u8]) -> Result<usize, Error> {
			Ok(playback::Sink::write(self, samples)?.accepted_sample_frames)
		}

		fn due(&mut self, at: Instant) -> Result<(), Error> {
			playback::Sink::due(self, at, self.stretch);
			Ok(())
		}

		fn buffered(&self) -> Duration {
			playback::Sink::buffered(self)
		}

		fn room(&self) -> Duration {
			self.opening_latency + SINK_ROOM
		}

		fn finish(self) -> impl Future<Output = ()> + Send {
			playback::Sink::finish(self)
		}

		fn set_latency(&mut self, latency: Duration) -> Result<(), Error> {
			playback::Sink::set_latency(self, latency)
		}

		fn output_latency(&self) -> Option<Duration> {
			playback::Sink::output_latency(self)
		}

		fn underruns(&self) -> u64 {
			self.stats().underruns
		}

		fn accelerated(&self) -> Duration {
			self.stats().accelerated
		}

		fn silence(&mut self) {
			playback::Sink::silence(self);
		}

		fn resume(&mut self) {
			playback::Sink::resume(self);
		}
	}
}

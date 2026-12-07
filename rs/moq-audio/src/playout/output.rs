//! Where a [`Playout`](super::Playout) writes: the speaker's sinks, or a bus.

use std::time::Duration;

use kio::clock::Instant;

use crate::Error;
use crate::playback::{self, Input, Write};

/// How far past the latency it opened on a [`playback::Sink`] may be asked to hold.
/// Its ring reaches three seconds past that latency, less a 30 ms processing window
/// ([`playback::Sink::set_latency`]), so this leaves margin, and it covers audio's
/// reach past the delay.
const SINK_ROOM: Duration = Duration::from_secs(2);

/// Opens the streams a [`Playout`](super::Playout) writes to: one per stretch of
/// continuous media, since a break the player skips starts a fresh one.
pub trait Output: Send + Sync + 'static {
	/// One stream of PCM.
	type Sink: Sink;

	/// Open a stream of PCM in `input`'s format, holding `input.latency` ahead of
	/// where it is heard, and trailing its clock by at most `stretch` before it
	/// skips onto it.
	fn sink(&self, input: Input, stretch: Duration) -> Result<Self::Sink, Error>;
}

/// One stream of PCM on its way to be heard, cut off when dropped.
///
/// The operations a [`Playout`](super::Playout) needs of a [`playback::Sink`], which
/// implements it, so the same placement can write to a [`bus`](crate::bus) instead
/// through [`Mix`](super::Mix).
pub trait Sink: Send + 'static {
	/// Queue samples behind what is already written.
	fn write(&mut self, samples: &[u8]) -> Result<Write, Error>;

	/// Hold `latency` against jitter, without replacing the stream.
	fn set_latency(&mut self, latency: Duration) -> Result<(), Error>;

	/// The audio written so far is due to finish sounding at `at`; trailing that
	/// by more than `stretch` is skipped. A zero `stretch` turns the time stretch off.
	fn due(&mut self, at: Instant, stretch: Duration) -> Result<(), Error>;

	/// How much audio is queued ahead of where it is heard.
	fn buffered(&self) -> Duration;

	/// How long the device takes to sound what it reads, once it has reported it.
	fn output_latency(&self) -> Option<Duration>;

	/// How far ahead of its due time audio may be written: what the stream can hold.
	fn room(&self) -> Duration;

	/// How many times the stream ran dry while still being written.
	fn underruns(&self) -> u64;

	/// The audio written so far is followed by a declared silence.
	fn silence(&mut self);

	/// The next write starts the next utterance after a declared silence.
	fn resume(&mut self);

	/// Play every queued sample before releasing the stream.
	fn finish(self) -> impl Future<Output = ()> + Send;
}

impl Output for playback::Engine {
	type Sink = playback::Sink;

	fn sink(&self, input: Input, _stretch: Duration) -> Result<playback::Sink, Error> {
		playback::Engine::sink(self, input)
	}
}

impl Sink for playback::Sink {
	fn write(&mut self, samples: &[u8]) -> Result<Write, Error> {
		playback::Sink::write(self, samples)
	}

	fn set_latency(&mut self, latency: Duration) -> Result<(), Error> {
		playback::Sink::set_latency(self, latency)
	}

	fn due(&mut self, at: Instant, stretch: Duration) -> Result<(), Error> {
		playback::Sink::due(self, at, stretch);
		Ok(())
	}

	fn buffered(&self) -> Duration {
		playback::Sink::buffered(self)
	}

	fn output_latency(&self) -> Option<Duration> {
		playback::Sink::output_latency(self)
	}

	fn room(&self) -> Duration {
		self.input().latency + SINK_ROOM
	}

	fn underruns(&self) -> u64 {
		self.stats().underruns
	}

	fn silence(&mut self) {
		playback::Sink::silence(self);
	}

	fn resume(&mut self) {
		playback::Sink::resume(self);
	}

	fn finish(self) -> impl Future<Output = ()> + Send {
		playback::Sink::finish(self)
	}
}

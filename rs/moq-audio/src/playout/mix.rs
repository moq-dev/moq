//! A [`bus`](crate::bus) as a [`Playout`](super::Playout)'s output.

use std::time::Duration;

use kio::clock::Instant;

use super::output::{Output, Sink};
use crate::playback::{Input, Write};
use crate::{Error, Format, bus};

/// How far ahead of the bus a [`Channel`] is written at most, short of
/// [`bus::REACH`]: a bus mixes a block at a time, on a clock thread that may
/// wake late, so a write this early still lands within what it holds.
const LEAD: Duration = Duration::from_millis(50);

/// How far apart two writes may be and still meet: a millisecond-stamped
/// ingest rounds each one.
const CONTIGUOUS: Duration = Duration::from_millis(1);

/// Plays into a [`bus::Bus`], each stream a [`bus::Positioned`] channel of one
/// [`bus::Strip`]'s source, for a mixer that runs on a program clock.
///
/// The bus must be advanced sample-exact from `start`: bus position `p` sounds
/// at `start + p / rate`. The audio a playout hands it is then placed where its
/// clock says it is due, as a playback sink plays onto it.
#[derive(Clone)]
pub struct Mix {
	bus: bus::Bus,
	strip: bus::Strip,
	start: Instant,
}

impl Mix {
	/// Play into `bus` through `strip`'s source, where bus position 0 sounds at `start`.
	pub fn new(bus: bus::Bus, strip: bus::Strip, start: Instant) -> Self {
		Self { bus, strip, start }
	}
}

impl Output for Mix {
	type Sink = Channel;

	/// Open a positioned channel on the bus, trailing its positions by at most
	/// `stretch`. Takes interleaved `f32` at the bus's rate; `input.latency` is
	/// the playout's concern, since positions place each write.
	fn sink(&self, input: Input, stretch: Duration) -> Result<Channel, Error> {
		if input.format != Format::F32 {
			return Err(Error::Unsupported(format!(
				"a mix takes interleaved f32 (got {:?})",
				input.format
			)));
		}
		let mut channel = crate::encode::Input::new(input.sample_rate, input.layout);
		channel.format = input.format;
		let positioned = self.bus.positioned(channel, self.strip.clone(), stretch)?;
		Ok(Channel {
			channel: positioned,
			rate: self.bus.config().sample_rate,
			stride: input.layout.channels() as usize * size_of::<f32>(),
			start: self.start,
			exact: stretch.is_zero(),
			pending: Vec::new(),
			end: None,
		})
	}
}

/// One stream of a [`Mix`]: a [`bus::Positioned`] channel, taken out of the bus
/// when dropped.
///
/// Writes are placed once [`due`](Sink::due) says where the audio written so far
/// ends: whatever of them the bus already mixed, or lies past what it holds, is
/// cut, as a playback sink drops what overflows it.
pub struct Channel {
	channel: bus::Positioned,
	rate: u32,
	/// Bytes per sample frame of the input.
	stride: usize,
	start: Instant,
	/// Each write is placed exactly, rather than glided onto.
	exact: bool,
	/// What was written since the last [`due`](Sink::due).
	pending: Vec<u8>,
	/// The bus position the last placed write ends at, at least.
	end: Option<i128>,
}

impl Channel {
	/// The bus position sounding at `at`, to the nearest frame.
	fn position(&self, at: Instant) -> i128 {
		let nanos = match at.checked_duration_since(self.start) {
			Some(after) => after.as_nanos() as i128,
			None => -(self.start.duration_since(at).as_nanos() as i128),
		};
		(nanos * i128::from(self.rate) + 500_000_000).div_euclid(1_000_000_000)
	}

	/// The whole frames `duration` spans.
	fn frames(&self, duration: Duration) -> i128 {
		(duration.as_nanos() * u128::from(self.rate) / 1_000_000_000) as i128
	}

	/// The duration `frames` spans.
	fn duration(&self, frames: i128) -> Duration {
		Duration::from_nanos((frames.max(0) as u128 * 1_000_000_000 / u128::from(self.rate)) as u64)
	}
}

impl Sink for Channel {
	/// Queue samples, placed by the next [`due`](Sink::due). Counted as accepted:
	/// what the bus cuts once they are placed is gone without a trace, as audio
	/// a playback sink skips onto its clock is.
	fn write(&mut self, samples: &[u8]) -> Result<Write, Error> {
		if !samples.len().is_multiple_of(self.stride) {
			return Err(Error::Misaligned {
				got: samples.len(),
				expected: samples.len().next_multiple_of(self.stride),
			});
		}
		self.pending.extend_from_slice(samples);
		let mut written = Write::default();
		written.accepted_sample_frames = samples.len() / self.stride;
		Ok(written)
	}

	/// The positions carry the playout delay, so the channel holds no target of its own.
	fn set_latency(&mut self, _latency: Duration) -> Result<(), Error> {
		Ok(())
	}

	/// Place what was written since the last call to end at bus position `at`.
	/// A stretched channel glides onto it, by the stretch it was opened with.
	fn due(&mut self, at: Instant, _stretch: Duration) -> Result<(), Error> {
		let length = (self.pending.len() / self.stride) as i128;
		if length == 0 {
			return Ok(());
		}
		let pending = std::mem::take(&mut self.pending);
		let mut position = self.position(at) - length;
		if self.exact
			&& let Some(end) = self.end
			&& (position - end).abs() <= self.frames(CONTIGUOUS)
		{
			position = end;
		}
		// Nothing sounds before the bus's start.
		let skip = (-position).clamp(0, length);
		let Some(next) = self.channel.mixed() else {
			return Ok(());
		};
		let from = position + skip;
		let written = self
			.channel
			.write_within(from as u64, &pending[skip as usize * self.stride..])? as i128;
		self.end = Some(match self.exact {
			// Its head may have been cut instead, but never its tail.
			true if written > 0 => from + length - skip,
			true => self.end.unwrap_or(from),
			// The channel runs on from its end at speed, unless it sped up, and settles onto
			// the end handed over, unless it slows down: at least to the earlier of the two.
			false => (self.end.unwrap_or(0).max(next as i128) + written).min(from + written),
		});
		Ok(())
	}

	fn buffered(&self) -> Duration {
		let next = self.channel.mixed().unwrap_or_default() as i128;
		self.duration(self.end.unwrap_or(next) - next)
	}

	/// A bus has no device of its own.
	fn output_latency(&self) -> Option<Duration> {
		None
	}

	fn room(&self) -> Duration {
		bus::REACH - LEAD
	}

	/// A bus never runs dry: an empty channel mixes silence on the bus's clock.
	fn underruns(&self) -> u64 {
		0
	}

	/// A channel mixes silence once its audio runs out, and has no comfort noise.
	fn silence(&mut self) {}

	/// Each write is placed on the clock, so an utterance needs no cushion of its own.
	fn resume(&mut self) {}

	fn finish(self) -> impl Future<Output = ()> + Send {
		let until = self.end.map(|end| self.start.saturating_add(self.duration(end)));
		async move {
			if let Some(until) = until {
				kio::clock::sleep_until(until).await;
			}
			drop(self);
		}
	}
}

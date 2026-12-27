//! A [`bus`](crate::bus) as a [`Playout`](super::Playout)'s output.

use std::time::Duration;

use kio::clock::Instant;

use super::output::{Output, Sink, Stream};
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
/// at `start + p / rate`. A channel takes the bus's rate, so the playout's
/// consumer must decode to it (`decode::Output::sample_rate`). The audio a playout hands it is then placed where its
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
	/// `stream.stretch`. Its latency is the playout's concern, since positions
	/// place each write.
	fn sink(&mut self, stream: Stream) -> Result<Channel, Error> {
		let mut channel = crate::encode::Input::new(stream.sample_rate, stream.layout);
		channel.format = Format::F32;
		let positioned = self.bus.positioned(channel, self.strip.clone(), stream.stretch)?;
		Ok(Channel {
			channel: positioned,
			rate: self.bus.config().sample_rate,
			stride: stream.layout.channels() as usize * size_of::<f32>(),
			start: self.start,
			exact: stream.stretch.is_zero(),
			pending: Vec::new(),
			pending_padding: 0,
			end: None,
			cut: Cut::default(),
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
	/// Leading frames in `pending` that are startup or hole padding.
	pending_padding: usize,
	/// The bus position the last placed write ends at, at least.
	end: Option<i128>,
	cut: Cut,
}

/// What a [`Channel`] cut off its writes, ever.
#[derive(Default)]
struct Cut {
	frames: u64,
	/// Spells of cutting: consecutive writes that lost something count once.
	spells: u64,
	/// The last write lost something.
	cutting: bool,
}

impl Cut {
	/// Note a write placed, `frames` short of whole.
	fn wrote(&mut self, frames: u64) {
		self.spells += (frames > 0 && !self.cutting) as u64;
		self.frames += frames;
		self.cutting = frames > 0;
	}
}

impl Channel {
	pub(super) fn write_padding(&mut self, samples: &[u8]) -> Result<usize, Error> {
		let frames = self.write(samples)?;
		self.pending_padding += frames;
		Ok(frames)
	}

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
	/// what the bus cuts once they are placed counts as [`trimmed`](Sink::trimmed).
	fn write(&mut self, samples: &[u8]) -> Result<usize, Error> {
		if !samples.len().is_multiple_of(self.stride) {
			return Err(Error::Misaligned {
				got: samples.len(),
				expected: samples.len().next_multiple_of(self.stride),
			});
		}
		self.pending.extend_from_slice(samples);
		Ok(samples.len() / self.stride)
	}

	/// Place what was written since the last call to end at bus position `at`.
	/// A stretched channel glides onto it, by the stretch it was opened with.
	fn due(&mut self, at: Instant) -> Result<(), Error> {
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
		let pending = &pending[skip as usize * self.stride..];
		let padding = std::mem::take(&mut self.pending_padding).saturating_sub(skip as usize);
		let written = self.channel.write_within(from as u64, pending, padding)? as i128;
		self.cut.wrote((length - written) as u64);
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

	fn room(&self) -> Duration {
		bus::REACH - LEAD
	}

	/// Spells the bus ran out of this channel's audio in, unless a silence was declared.
	fn underruns(&self) -> u64 {
		self.channel.counts().underruns
	}

	/// Jumps onto the clock past the stretch, and spells of writes the bus cut.
	fn skips(&self) -> u64 {
		self.channel.counts().skips + self.cut.spells
	}

	fn trimmed(&self) -> Duration {
		self.duration(i128::from(self.channel.counts().trimmed) + i128::from(self.cut.frames))
	}

	fn accelerated(&self) -> Duration {
		self.duration(self.channel.counts().accelerated.into())
	}

	fn silence(&mut self) {
		self.channel.silence();
	}

	fn resume(&mut self) {
		self.channel.resume();
	}

	/// Zero: a bus sounds each sample at its position, so no device floors the delay.
	fn output_latency(&self) -> Option<Duration> {
		Some(Duration::ZERO)
	}

	/// Wait for the bus to mix everything placed, since a channel taken out of
	/// the bus takes what it still queues with it.
	fn finish(self) -> impl Future<Output = ()> + Send {
		let played = self.channel.played();
		async move {
			played.await;
			drop(self);
		}
	}
}

#[cfg(test)]
mod test;

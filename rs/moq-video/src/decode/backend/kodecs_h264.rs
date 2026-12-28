//! Pure-Rust H.264 software decoder backend.

use std::collections::VecDeque;
use std::fmt::Display;

use bytes::Bytes;
use kodecs_h264::{Decoder, Error as Refusal, decode};
use moq_net::Timestamp;

use super::submitted::Submitted;
use super::{Backend, Codec, Config, Picture, Stream};
use crate::frame::{I420, Surface};
use crate::{Error, Frame, Size};

pub(crate) const NAME: &str = "kodecs-h264";

/// The most pictures an H.264 decoder holds for output: MaxDpbFrames (A.3.1).
const MAX_HELD: usize = 16;

pub(crate) struct KodecsH264 {
	decoder: Decoder,
	ready: VecDeque<Frame>,
	submitted: Submitted,
	/// The keys of the last [`MAX_HELD`] access units whose picture came out, oldest first. Any
	/// more pictures the decoder still holds from one of them are dropped.
	emitted: VecDeque<u64>,
	/// Access units lost since the last picture came out, so a run of them logs
	/// once. Kept across a flush, so the picture after it still logs the recovery.
	missing: u64,
	/// Every picture lost since open, which no recovery or flush resets.
	lost: u64,
	/// The key of the last picture the decoder started, the only one it may still hold
	/// unfinished. Whether that one is counted lost already is `submitted`'s to say.
	held: Option<u64>,
	/// The first access unit since open or a flush, the keyframe decoding started at.
	start: Option<Timestamp>,
	/// The last keyframe was lost. The decoder may still hold the references before
	/// it, which the deltas behind it must not predict from.
	keyframe_lost: bool,
}

/// Whether `error` costs a picture rather than the stream: damage or a missing
/// reference, which the next keyframe restores. The rest describe a stream this
/// decoder does not support.
// TODO(https://github.com/moq-dev/kodecs/issues/451): replace this variant match with
// a typed picture-loss vs stream-fatal outcome from kodecs-h264.
fn is_picture_lost(error: Refusal) -> bool {
	matches!(
		error,
		Refusal::Eof
			| Refusal::NoStopBit
			| Refusal::Golomb
			| Refusal::Range
			| Refusal::Budget
			| Refusal::Missing
			| Refusal::Reference
			| Refusal::Incomplete
			| Refusal::Order
	)
}

impl KodecsH264 {
	pub(crate) fn configuration(stream: &Stream) -> Result<(), Error> {
		if stream.codec != Codec::H264 || stream.interlaced {
			return Err(Error::UnsupportedCodec(format!("{NAME} requires progressive H.264")));
		}
		if let Some(profile) = stream.h264_profile
			&& !matches!(profile, 66 | 77 | 88 | 100)
		{
			return Err(Error::UnsupportedCodec(format!(
				"{NAME} supports 8-bit 4:2:0 H.264 through High profile"
			)));
		}
		Ok(())
	}
	pub(crate) fn open(stream: &Stream, _config: &Config) -> Result<Box<dyn Backend>, Error> {
		Self::configuration(stream)?;
		// Without a depth, a picture waits for the buffer to fill. Baseline (66) rarely reorders, having
		// no B slices, so it skips that delay. One that reorders P pictures must declare its depth.
		let baseline = (stream.h264_profile == Some(66)).then_some(0);
		Ok(Box::new(Self::new(stream.reorder.or(baseline))))
	}

	/// `reorder` is the catalog's depth, for a stream whose SPS declares none.
	fn new(reorder: Option<u8>) -> Self {
		let mut config = decode::Config::default();
		config.reorder = reorder;
		Self {
			decoder: Decoder::with_config(config),
			ready: VecDeque::new(),
			submitted: Submitted::new(Codec::H264),
			emitted: VecDeque::with_capacity(MAX_HELD),
			missing: 0,
			lost: 0,
			held: None,
			start: None,
			keyframe_lost: false,
		}
	}

	/// Records a lost picture. Playback carries on and recovers at the next keyframe.
	fn picture_lost(&mut self, reason: impl Display) {
		self.missing += 1;
		self.lost += 1;
		if self.missing == 1 {
			tracing::warn!(decoder = NAME, %reason, "picture lost, waiting for the next keyframe");
		} else {
			tracing::trace!(decoder = NAME, %reason, "picture lost");
		}
	}

	/// Records the picture the decoder held unfinished as lost, unless its own access unit's damage
	/// already was.
	fn lose_held(&mut self, reason: impl Display) {
		if self.held.is_some_and(|held| self.submitted.settle(held)) {
			self.picture_lost(reason);
		}
	}

	/// Queues the pictures the decoder has ready, only the first from each access unit, returning
	/// how many came from `current`, dropped ones included.
	fn collect(&mut self, current: Option<u64>) -> Result<usize, Error> {
		let mut from_current = 0;
		while let Some(picture) = self.decoder.next_picture() {
			let tag = picture.tag();
			from_current += usize::from(Some(tag) == current);
			if self.emitted.contains(&tag) {
				self.picture_lost("its access unit holds another picture");
				continue;
			}
			if self.emitted.len() == MAX_HELD {
				self.emitted.pop_front();
			}
			self.emitted.push_back(tag);
			let timestamp = self.submitted.restore(tag)?;
			let [y, u, v] = [picture.plane(0), picture.plane(1), picture.plane(2)];
			let size = Size::new(y.width as u32, y.height as u32);
			// Both chroma planes are allocated alike, so they share a stride.
			let image = I420::from_planes(y.data, u.data, v.data, y.stride, u.stride, size)?;
			self.ready.push_back(Frame::new(timestamp, Surface::I420(image)));
			if self.missing > 0 {
				tracing::info!(decoder = NAME, lost = self.missing, "picture recovered");
				self.missing = 0;
			}
		}
		Ok(from_current)
	}
}

impl Backend for KodecsH264 {
	fn decode(&mut self, access_unit: Bytes, timestamp: Timestamp, keyframe: bool) -> Result<(), Error> {
		let tag = self.submitted.key(timestamp)?;
		let start = *self.start.get_or_insert(timestamp);
		if self.keyframe_lost && !keyframe {
			self.picture_lost("its keyframe was lost");
			return Ok(());
		}

		let mut input = access_unit.as_ref();
		let mut parsed = false;
		let mut slices = false;
		let mut opened = false;
		let mut refusal = None;
		let mut unsupported = None;
		let mut pictures = 0;
		loop {
			// An access unit codes one picture, so a second ends it before a few bytes each can
			// queue any number of them. Counted as they come out, since a slice that opens a
			// picture may be a redundant one the decoder skips.
			pictures += self.collect(Some(tag))?;
			if pictures > 1 {
				break;
			}
			let nal = match kodecs_h264::split_annex_b(&mut input, usize::MAX) {
				Ok(Some(nal)) => nal,
				Ok(None) => break,
				Err(error) => {
					refusal.get_or_insert(error);
					break;
				}
			};
			parsed = true;
			let slice = nal.first().is_some_and(|header| matches!(header & 0x1f, 1 | 5));
			// The last macroblock can complete a picture before finish_with checks
			// trailing bits. Even on error its tag may come back only at flush.
			if slice && !slices {
				self.submitted.remember(tag, timestamp, &access_unit, keyframe);
				// The key is free again once its picture is out, so it may name a new access unit.
				self.emitted.retain(|emitted| *emitted != tag);
			}
			slices |= slice;
			// A slice starts with its first macroblock's address, where 0 codes as a
			// single 1 bit.
			let opens = slice && nal.get(1).is_some_and(|byte| byte & 0x80 != 0);
			let Err(error) = self.decoder.unit(tag).finish_with(nal) else {
				if opens {
					opened = true;
					self.held = Some(tag);
				}
				continue;
			};
			if !is_picture_lost(error) {
				unsupported = Some(error);
				break;
			}
			if slice {
				// One that opens a picture is Incomplete when the picture before it never
				// got its last slices, but still decodes.
				if opens && error == Refusal::Incomplete {
					opened = true;
					self.lose_held(error);
					self.held = Some(tag);
				} else {
					refusal.get_or_insert(error);
				}
			} else if !slices {
				// Slices must not decode against the parameter sets this one replaced.
				refusal = Some(error);
				break;
			}
			// Damage after the slices costs no picture.
		}

		pictures += self.collect(Some(tag))?;
		// A delta of whole NAL units without a slice, such as SEI alone, never held a picture.
		let lost = pictures == 0 && (refusal.is_some() || (!slices && (keyframe || !parsed)));
		if keyframe {
			self.keyframe_lost = lost || unsupported.is_some();
		}
		if lost || unsupported.is_some() || !opened {
			// Reported below, or the rest of a picture an earlier access unit opened.
			self.submitted.settle(tag);
		}
		if let Some(error) = unsupported {
			return Err(Error::codec(anyhow::anyhow!("kodecs-h264 decode: {error}")));
		}
		if lost {
			match refusal {
				// It leads the keyframe decoding started at, referencing a GOP the decoder never
				// held whole, so starting here never has it.
				Some(Refusal::Reference) if !keyframe && timestamp < start => {
					tracing::trace!(decoder = NAME, "skipping a leading picture");
				}
				Some(error) => self.picture_lost(error),
				None => self.picture_lost("no picture slices"),
			}
		}
		Ok(())
	}

	fn receive(&mut self) -> Result<Option<Picture>, Error> {
		Ok(self.ready.pop_front().map(Into::into))
	}
	fn flush(&mut self) -> Result<(), Error> {
		// Even an incomplete final picture releases the complete pictures before it.
		let flushed = self.decoder.flush();
		let collected = self.collect(None);
		if let Err(error) = flushed {
			self.lose_held(error);
		}
		self.held = None;
		self.start = None;
		self.submitted.clear();
		self.emitted.clear();
		// Pictures the decoder dropped while reporting only the damage in a later one.
		for _ in 0..self.submitted.undecoded() {
			self.picture_lost("it never finished");
		}
		collected?;
		match flushed {
			Err(error) if !is_picture_lost(error) => Err(Error::codec(anyhow::anyhow!("kodecs-h264 flush: {error}"))),
			_ => Ok(()),
		}
	}

	fn lost(&self) -> u64 {
		self.lost
	}

	fn name(&self) -> &str {
		NAME
	}
}

#[cfg(test)]
mod test;

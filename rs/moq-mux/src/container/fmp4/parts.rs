//! One segment cut into parts: CMAF fragments of a step of decode time, back to back.

use std::collections::VecDeque;
use std::time::Duration;

use bytes::Bytes;
use moq_net::Timestamp;

use super::export::{Clock, fallback_duration, time_frame, timestamp_gap};
use crate::container::Frame;

/// How many parts of one segment the `mfhd` sequence numbers apart before they run into the next
/// segment's numbers. The sequence is informative only.
const SEQUENCE_PARTS: u32 = 1 << 10;

/// One part of a segment: a single `moof`+`mdat` whose bytes are the next run of the segment's.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Part {
	/// The fragment.
	pub bytes: Bytes,
	/// Its decode duration: the sum of its samples' durations.
	pub duration: Duration,
	/// Whether a player can start decoding at it: it opens on a keyframe, or it is audio.
	pub independent: bool,
}

/// Cuts one segment's frames, fed in decode order, into [`Part`]s; see
/// [`Muxer::parts`](super::Muxer::parts).
///
/// Each sample is timed once, as soon as the frames that time it arrive, and never revised. A part
/// closes after the first sample that brings its decode time to a step or more, once another frame
/// follows to start the next part, so a part runs past the step by less than its last sample. A
/// part is final once cut: nothing fed later changes its bytes, so the same frames cut the same
/// bytes however they arrive. The parts back to back decode as
/// [`Muxer::fragment`](super::Muxer::fragment) encodes the segment whole, except where only frames
/// still to come could show how to time a sample:
///
/// - A sample without a duration of its own lasts until the next frame of its group presents,
///   unless its group has shown reordering by then, after which its group's samples take the catalog
///   cadence. Video that may reorder without declaring how deep looks one frame further, since a
///   reference picture decoded ahead of the B-frames presenting before it shows nothing out of
///   order until the first of them. A whole segment takes the cadence throughout once any of its
///   frames reorders.
/// - The segment's end caps the durations stated by the samples still to be cut when it ends, and
///   times its final sample when that presents last. A declared clock keeps only the final part's
///   pictures within it.
/// - A GROUP_END times only a group's last decoded frame (see
///   [`Muxer::poll_read_parts`](super::Muxer::poll_read_parts)).
pub struct Parts {
	info: super::FragmentInfo,
	/// The segment's `mfhd` sequence, before each part's index is added.
	sequence: u32,
	/// The decode ticks a part reaches before it closes.
	step: u64,
	default_frame: Duration,
	opus: bool,
	timing: Timing,
	/// Whether a frame was fed, so the next keyframe ends a group.
	fed: bool,
	/// The group fed last, counted from the segment's first.
	group: usize,
	/// Frames fed and not yet timed, in decode order, each with its group.
	queue: VecDeque<(Frame, usize)>,
	/// The open part's samples, timed, in decode order.
	open: Vec<Sample>,
	/// The group of the samples in `open`, so audio parts also close at group boundaries.
	open_group: Option<usize>,
	/// The decode ticks the open part's samples span.
	elapsed: u64,
	/// Where the next part's decode timeline starts, once the first part set it.
	base: Option<u64>,
	/// How many parts were cut.
	cut: u32,
	/// The group [`Muxer::poll_read_parts`](super::Muxer::poll_read_parts) reads, until it ends.
	pub(super) reading: Option<Reading>,
}

/// How far [`Muxer::poll_read_parts`](super::Muxer::poll_read_parts) read a group, across every
/// copy of it read.
#[derive(Default)]
pub(super) struct Reading {
	/// The frames decoded from the group so far.
	pub(super) decoded: u64,
	/// The latest presentation time decoded, which the group's last picture holds.
	pub(super) presented: Option<Timestamp>,
	/// Whether the newest frame decoded presents last so far.
	pub(super) newest_last: bool,
}

/// A timed sample of the open part.
struct Sample {
	frame: Frame,
	/// Its duration is its own, which the segment's end caps.
	stated: bool,
}

/// How a segment's samples get their decode durations.
#[allow(clippy::large_enum_variant, reason = "one per segment cut")]
enum Timing {
	/// From the frames' own presentation times.
	Inferred {
		/// Video that may reorder without declaring how deep, so timing a sample waits for the
		/// frame after the next.
		reorder: bool,
		/// The presentation time of the frame fed last.
		previous: Option<Timestamp>,
		/// The first frame of the group fed last that presents before the frame decoded ahead of
		/// it, by its group and its index in the segment: from there on, the group's samples take
		/// the cadence.
		reordered: Option<(usize, usize)>,
		/// How many frames were fed, and how many timed.
		fed: usize,
		timed: usize,
		/// The latest presentation time timed.
		latest: Option<Timestamp>,
	},
	/// From the decode times its declared reorder depth clocks.
	Declared(Declared),
}

/// A declared clock across a segment's groups.
struct Declared {
	depth: usize,
	clock: Clock,
	/// Each ended group's cadence, by index.
	cadences: Vec<Option<u64>>,
	/// The decode cursor of the group last timed, after the samples timed.
	cursor: Option<(usize, u64)>,
	/// The latest presentation tick of the group last timed.
	latest: Option<(usize, u64)>,
}

/// How much of the segment was fed.
#[derive(Clone, Copy)]
enum Fed {
	/// More frames may follow.
	More,
	/// The segment ended, its content stopping at `end` when known.
	All { end: Option<Timestamp> },
}

impl Parts {
	#[allow(clippy::too_many_arguments, reason = "built only by Muxer::parts")]
	pub(super) fn new(
		info: super::FragmentInfo,
		segment: u64,
		step: Duration,
		default_frame: Duration,
		opus: bool,
		depth: Option<usize>,
		reorder: bool,
	) -> crate::Result<Self> {
		// A step shorter than a tick cuts a part per sample.
		let step = super::timestamp_ticks(Timestamp::try_from(step)?, info.timescale)?.max(1);
		Ok(Self {
			info,
			sequence: (segment as u32).wrapping_mul(SEQUENCE_PARTS),
			step,
			default_frame,
			opus,
			timing: match depth {
				Some(depth) => Timing::Declared(Declared {
					depth,
					clock: Clock::segment(depth),
					cadences: Vec::new(),
					cursor: None,
					latest: None,
				}),
				None => Timing::Inferred {
					reorder,
					previous: None,
					reordered: None,
					fed: 0,
					timed: 0,
					latest: None,
				},
			},
			fed: false,
			group: 0,
			queue: VecDeque::new(),
			open: Vec::new(),
			open_group: None,
			elapsed: 0,
			base: None,
			cut: 0,
			reading: None,
		})
	}

	/// The newest frame fed, while nothing has timed it: held by a declared clock, else the last
	/// queued. A duration marker or GROUP_END read after it times it.
	pub(super) fn newest(&mut self) -> Option<&mut Frame> {
		if let Timing::Declared(declared) = &mut self.timing
			&& declared.clock.holds()
		{
			return declared.clock.last_mut();
		}
		self.queue.back_mut().map(|(frame, _)| frame)
	}

	/// Feed the segment's next frame, in decode order, returning the parts it closes. A group's
	/// first frame is a keyframe, as [`Muxer::poll_read_parts`](super::Muxer::poll_read_parts)
	/// marks it.
	pub fn push(&mut self, frame: Frame) -> crate::Result<Vec<Part>> {
		let scale = self.info.timescale.as_u64();
		if frame.keyframe && self.fed {
			if let Timing::Declared(declared) = &mut self.timing {
				let mut out = VecDeque::new();
				declared.clock.release(true, scale, &mut out)?;
				self.queue.extend(out.into_iter().map(|frame| (frame, self.group)));
				declared.cadences.push(declared.clock.finish_cadence());
				declared.clock.start(Some(declared.depth));
			}
			self.group += 1;
		}
		self.fed = true;
		match &mut self.timing {
			Timing::Declared(declared) => {
				let mut out = VecDeque::new();
				declared.clock.push(frame, scale, &mut out)?;
				self.queue.extend(out.into_iter().map(|frame| (frame, self.group)));
			}
			Timing::Inferred {
				previous,
				reordered,
				fed,
				..
			} => {
				// Seen as frames are fed, but consulted only through the frames that time a sample,
				// so the same frames time the same samples however they arrive.
				if !frame.keyframe
					&& reordered.is_none_or(|(group, _)| group != self.group)
					&& previous.is_some_and(|previous| frame.timestamp < previous)
				{
					*reordered = Some((self.group, *fed));
				}
				*previous = Some(frame.timestamp);
				*fed += 1;
				self.queue.push_back((frame, self.group));
			}
		}
		self.advance(Fed::More)
	}

	/// End the segment, its content stopping at `end` when known, returning the parts left: the
	/// final one, unless the segment had no frames.
	pub fn finish(mut self, end: Option<Timestamp>) -> crate::Result<Vec<Part>> {
		if let Timing::Declared(declared) = &mut self.timing {
			let mut out = VecDeque::new();
			declared.clock.release(true, self.info.timescale.as_u64(), &mut out)?;
			self.queue.extend(out.into_iter().map(|frame| (frame, self.group)));
			declared.cadences.push(declared.clock.finish_cadence());
		}
		if let Some(end) = end {
			// The end caps the durations samples state, as it caps a whole segment's, but only
			// those still to be cut.
			let scale = self.info.timescale;
			for (frame, _) in &mut self.queue {
				cap(frame, end, scale)?;
			}
			for sample in self.open.iter_mut().filter(|sample| sample.stated) {
				cap(&mut sample.frame, end, scale)?;
			}
			self.elapsed = self.open.iter().try_fold(0u64, |sum, sample| {
				crate::Result::Ok(sum.saturating_add(ticks(&sample.frame, scale)?))
			})?;
		}
		let mut parts = self.advance(Fed::All { end })?;
		if !self.open.is_empty() {
			parts.push(self.close(end)?);
		}
		Ok(parts)
	}

	/// Time each frame that can be, closing the open part once it spans a step (or reaches a new
	/// audio group) and a frame follows it.
	fn advance(&mut self, fed: Fed) -> crate::Result<Vec<Part>> {
		let mut parts = Vec::new();
		loop {
			let group_break = self.info.kind == super::Kind::Audio
				&& self
					.open_group
					.is_some_and(|open| self.queue.front().is_some_and(|(_, next)| *next != open));
			if (self.elapsed >= self.step || group_break) && !self.open.is_empty() && !self.queue.is_empty() {
				parts.push(self.close(None)?);
			}
			if !self.ready(fed) {
				return Ok(parts);
			}
			let (frame, group) = self.queue.pop_front().expect("ready");
			let sample = self.time(frame, group, fed)?;
			self.elapsed = self.elapsed.saturating_add(ticks(&sample.frame, self.info.timescale)?);
			self.open.push(sample);
			self.open_group = Some(group);
		}
	}

	/// Whether the next frame can be timed: once the segment ended, when its duration is its own,
	/// or once the frames that time it arrived.
	fn ready(&self, fed: Fed) -> bool {
		let Some((frame, _)) = self.queue.front() else {
			return false;
		};
		if matches!(fed, Fed::All { .. }) || self.own_duration(frame).is_some() {
			return true;
		}
		let Some((next, _)) = self.queue.get(1) else {
			return false;
		};
		match self.timing {
			Timing::Inferred { reorder: true, .. } => next.keyframe || self.queue.len() > 2,
			_ => true,
		}
	}

	/// The duration `frame` states, else the one its codec does.
	fn own_duration(&self, frame: &Frame) -> Option<Timestamp> {
		match frame.duration {
			Some(duration) if !duration.is_zero() => Some(duration),
			Some(_) => None,
			None if self.opus => crate::codec::opus::packet_samples(&frame.payload)
				.and_then(|samples| Timestamp::from_scale(samples as u64, 48_000).ok()),
			None => None,
		}
	}

	/// Time the frame just taken from the queue, the frames still queued following it.
	fn time(&mut self, mut frame: Frame, group: usize, fed: Fed) -> crate::Result<Sample> {
		let scale = self.info.timescale;
		let stated = frame.duration.is_some_and(|duration| !duration.is_zero());
		let own = self.own_duration(&frame);
		let next = self.queue.front().map(|(next, _)| next);
		let end = match fed {
			Fed::All { end } if next.is_none() => end,
			_ => None,
		};
		match &mut self.timing {
			Timing::Inferred {
				reorder,
				reordered,
				timed,
				latest,
				..
			} => {
				let index = *timed;
				*timed += 1;
				let presents_last = latest.is_none_or(|latest| frame.timestamp >= latest);
				*latest = Some(latest.map_or(frame.timestamp, |latest| {
					crate::container::later(latest, frame.timestamp)
				}));
				frame.duration = match own {
					Some(duration) => Some(duration),
					None => {
						let lookahead = if *reorder { 2 } else { 1 };
						let reordered = reordered.is_some_and(|(at, first)| at == group && first <= index + lookahead);
						let gap = match (next.filter(|next| !next.keyframe), end) {
							(Some(next), _) if !reordered => timestamp_gap(frame.timestamp, next.timestamp, scale)?,
							(None, Some(end)) if presents_last => timestamp_gap(frame.timestamp, end, scale)?,
							_ => None,
						};
						gap.or_else(|| fallback_duration(self.default_frame, scale))
							.filter(|duration| !duration.is_zero())
					}
				};
			}
			Timing::Declared(declared) => {
				let pts = frame.timestamp.value();
				let latest = match declared.latest {
					Some((index, latest)) if index == group => latest.max(pts),
					_ => pts,
				};
				declared.latest = Some((group, latest));
				// With nothing after it, the final group's last picture runs to the segment's end.
				let tail = end
					.map(|end| super::timestamp_ticks(end, scale))
					.transpose()?
					.and_then(|end| end.checked_sub(latest))
					.filter(|gap| *gap > 0);
				let cursor = match declared.cursor {
					Some((index, cursor)) if index == group => cursor,
					_ => frame.decode.ok_or(super::Error::PtsOverflow)?.value(),
				};
				let cadence = declared.cadences.get(group).copied().flatten();
				let duration = time_frame(&frame, next, cursor, tail, cadence, scale, self.default_frame)?;
				frame.duration = Some(duration);
				let cursor = cursor
					.checked_add(u64::from(super::trun_duration(duration, scale)?))
					.ok_or(super::Error::PtsOverflow)?;
				declared.cursor = Some((group, cursor));
			}
		}
		Ok(Sample { frame, stated })
	}

	/// Cut the open part, keeping a declared clock's pictures within the segment's `end`.
	fn close(&mut self, end: Option<Timestamp>) -> crate::Result<Part> {
		let scale = self.info.timescale;
		let mut frames: Vec<Frame> = self.open.drain(..).map(|sample| sample.frame).collect();
		self.open_group = None;
		self.elapsed = 0;
		let base = match self.base {
			Some(base) => base,
			// DASH and the preceding segment use the opening keyframe, even when leading pictures
			// present before it. Signed offsets keep their PTS.
			None => super::timestamp_ticks(frames[0].timestamp, scale)?,
		};
		if let (Timing::Declared(_), Some(end)) = (&self.timing, end) {
			super::muxer::cap_segment_end(&mut frames, base, super::timestamp_ticks(end, scale)?, scale)?;
		}
		let info = super::FragmentInfo {
			sequence_number: self.sequence.wrapping_add(self.cut),
			..self.info
		};
		let (bytes, end) = super::encode_at(info, base, &frames)?;
		self.cut += 1;
		self.base = Some(end);
		let duration = Timestamp::new(end - base, scale)?.try_into()?;
		Ok(Part {
			bytes,
			duration,
			// Every audio sample is a sync sample.
			independent: self.info.kind == super::Kind::Audio || frames[0].keyframe,
		})
	}
}

/// The decode ticks `frame`'s duration spans.
fn ticks(frame: &Frame, scale: moq_net::Timescale) -> crate::Result<u64> {
	Ok(match frame.duration {
		Some(duration) => u64::from(super::trun_duration(duration, scale)?),
		None => 0,
	})
}

/// Cap a duration `frame` states at `end`, as a segment's end caps every sample crossing it.
fn cap(frame: &mut Frame, end: Timestamp, scale: moq_net::Timescale) -> crate::Result<()> {
	if let Some(duration) = frame.duration
		&& let Some(gap) = timestamp_gap(frame.timestamp, end, scale)?
	{
		frame.duration = Some(crate::container::earlier(duration, gap));
	}
	Ok(())
}

#[cfg(test)]
mod test;

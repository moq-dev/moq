//! Map a backend's times, which count the audio sent to it, back onto the source clock.
//!
//! A backend reports times from the start of the audio it was sent, which runs on without the
//! source's gaps. Each run of contiguous source audio sent is one span, so a time maps through the
//! span holding its sample.
//!
//! Spans group into stretches, split only at an explicit break: audio a read skipped, or a pause
//! in delivery where the backend was asked to finalize. No caption group crosses a break, so every
//! mapped time carries its stretch. A source whose timestamps round coarsely starts a new span per
//! packet, but stays one stretch.

use std::collections::VecDeque;
use std::time::Duration;

/// The most spans kept. A contiguous source merges into one span, so only a source with this
/// many discontinuities in the backend's reach evicts a span a late result still needed.
const MAX_SPANS: usize = 4096;

/// One run of contiguous source audio sent.
#[derive(Clone, Copy, Debug)]
struct Span {
	/// Samples sent before this span.
	offset: u64,
	/// Samples in it.
	len: u64,
	/// Where its first sample sits on the source clock, in microseconds.
	source: u64,
	/// The stretch it belongs to.
	stretch: u64,
}

impl Span {
	/// The source time `samples` into the span, in microseconds.
	fn at(&self, samples: u64, rate: u32) -> u64 {
		self.source + samples.saturating_mul(1_000_000) / u64::from(rate)
	}

	fn end(&self, rate: u32) -> u64 {
		self.at(self.len, rate)
	}
}

/// A time on the source clock, in microseconds, and the stretch of audio it falls in.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Point {
	pub at: u64,
	pub stretch: u64,
}

/// The source time of every sample sent to one backend session.
#[derive(Debug)]
pub(crate) struct Timeline {
	rate: u32,
	spans: VecDeque<Span>,
	/// Samples sent so far.
	sent: u64,
	/// The stretch audio pushed now joins.
	stretch: u64,
	/// Whether the current stretch holds any audio.
	filled: bool,
}

impl Timeline {
	/// A timeline for mono audio at `rate` samples per second.
	pub fn new(rate: u32) -> Self {
		Self {
			rate,
			spans: VecDeque::new(),
			sent: 0,
			stretch: 0,
			filled: false,
		}
	}

	/// Record `samples` sent, the first of them at `source` microseconds.
	pub fn push(&mut self, source: u64, samples: u64) {
		if samples == 0 {
			return;
		}
		// A source continuing the last span extends it. Its timestamps round to the microsecond,
		// so a continuation lands within one of where the span ends, and extending never drifts.
		if let Some(last) = self.spans.back_mut()
			&& last.stretch == self.stretch
			&& last.end(self.rate).abs_diff(source) <= 1
		{
			last.len += samples;
		} else {
			if self.spans.len() == MAX_SPANS {
				self.spans.pop_front();
			}
			self.spans.push_back(Span {
				offset: self.sent,
				len: samples,
				source,
				stretch: self.stretch,
			});
		}
		self.sent += samples;
		self.filled = true;
	}

	/// Break the audio here: what is pushed next starts a new stretch. Returns that stretch. A
	/// break with nothing pushed since the last one is the same break.
	pub fn split(&mut self) -> u64 {
		if self.filled {
			self.stretch += 1;
			self.filled = false;
		}
		self.stretch
	}

	/// The time of the sample sent `at` into the session, or `None` before the oldest span kept. A
	/// time past the audio sent clamps to its end.
	pub fn source(&self, at: Duration) -> Option<Point> {
		let sample = self.sample(at);
		let index = self.spans.partition_point(|span| span.offset <= sample);
		self.point(index.checked_sub(1)?, sample)
	}

	/// Where the audio sent up to `at` ends: as [`Self::source`], but a time on the boundary
	/// between two spans ends the earlier one, so an end never reaches across a gap.
	pub fn source_end(&self, at: Duration) -> Option<Point> {
		let sample = self.sample(at);
		let index = self.spans.partition_point(|span| span.offset < sample);
		match index.checked_sub(1) {
			Some(index) => self.point(index, sample),
			None => self.source(at),
		}
	}

	/// Where the audio of `stretch` ends on the source clock, in microseconds, or `None` when none
	/// of it is kept.
	pub fn stretch_end(&self, stretch: u64) -> Option<u64> {
		let index = self.spans.partition_point(|span| span.stretch <= stretch);
		let span = self.spans.get(index.checked_sub(1)?)?;
		(span.stretch == stretch).then(|| span.end(self.rate))
	}

	/// Where the audio sent so far ends on the source clock, in microseconds.
	pub fn end(&self) -> Option<u64> {
		self.spans.back().map(|span| span.end(self.rate))
	}

	fn sample(&self, at: Duration) -> u64 {
		(at.as_secs_f64() * f64::from(self.rate)).round() as u64
	}

	/// The time `sample` maps to through the span at `index`, clamped to its end.
	fn point(&self, index: usize, sample: u64) -> Option<Point> {
		let span = self.spans.get(index)?;
		Some(Point {
			at: span.at(sample.saturating_sub(span.offset).min(span.len), self.rate),
			stretch: span.stretch,
		})
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn at(point: Option<Point>) -> Option<u64> {
		point.map(|point| point.at)
	}

	#[test]
	fn a_contiguous_source_is_one_span() {
		let mut timeline = Timeline::new(48_000);
		for packet in 0..100u64 {
			timeline.push(5_000_000 + packet * 20_000, 960);
		}
		assert_eq!(timeline.spans.len(), 1);
		assert_eq!(at(timeline.source(Duration::from_millis(1_000))), Some(6_000_000));
		assert_eq!(timeline.end(), Some(7_000_000));
	}

	#[test]
	fn a_gap_maps_each_side_through_its_own_span() {
		let mut timeline = Timeline::new(16_000);
		timeline.push(1_000_000, 16_000);
		// The source skips ahead ten seconds; the backend hears it as continuous.
		timeline.push(12_000_000, 16_000);
		assert_eq!(at(timeline.source(Duration::from_millis(500))), Some(1_500_000));
		assert_eq!(at(timeline.source(Duration::from_millis(1_500))), Some(12_500_000));
		// Past the audio sent clamps to its end.
		assert_eq!(at(timeline.source(Duration::from_secs(5))), Some(13_000_000));
		// The boundary starts the later span, but ends the earlier one.
		assert_eq!(at(timeline.source(Duration::from_secs(1))), Some(12_000_000));
		assert_eq!(at(timeline.source_end(Duration::from_secs(1))), Some(2_000_000));
		assert_eq!(at(timeline.source_end(Duration::from_millis(1_500))), Some(12_500_000));
		assert_eq!(at(timeline.source_end(Duration::ZERO)), Some(1_000_000));
		// No break was marked: both spans are one stretch.
		assert_eq!(timeline.source(Duration::from_millis(1_500)).unwrap().stretch, 0);
	}

	#[test]
	fn rounded_timestamps_still_merge() {
		// AAC at 44.1 kHz: 1024 samples is 23219.95 microseconds, which a source rounds.
		let mut timeline = Timeline::new(44_100);
		for packet in 0..1_000u64 {
			let exact = packet as f64 * 1024.0 * 1_000_000.0 / 44_100.0;
			timeline.push(exact.round() as u64, 1024);
		}
		assert_eq!(timeline.spans.len(), 1);
	}

	#[test]
	fn millisecond_rounded_aac_is_one_stretch() {
		// Rounded to the millisecond, each packet lands up to half a millisecond off where the last
		// ended, so each starts a span. None is a break: every time maps into the one stretch.
		let mut timeline = Timeline::new(44_100);
		for packet in 0..200u64 {
			let exact = packet as f64 * 1024.0 * 1_000.0 / 44_100.0;
			timeline.push(exact.round() as u64 * 1_000, 1024);
		}
		assert!(timeline.spans.len() > 1, "the rounding splits spans");
		for millis in (0..4_700).step_by(7) {
			let time = Duration::from_millis(millis);
			assert_eq!(timeline.source(time).unwrap().stretch, 0);
			assert_eq!(timeline.source_end(time).unwrap().stretch, 0);
		}
		assert_eq!(timeline.stretch_end(0), timeline.end());
	}

	#[test]
	fn a_split_starts_a_stretch_once_audio_follows() {
		let mut timeline = Timeline::new(1_000);
		// Nothing sent yet: no break to mark.
		assert_eq!(timeline.split(), 0);
		timeline.push(0, 1_000);
		assert_eq!(timeline.split(), 1);
		// Nothing pushed since: the same break.
		assert_eq!(timeline.split(), 1);
		// Contiguous audio after a break still starts a span of its own.
		timeline.push(1_000_000, 1_000);
		assert_eq!(timeline.spans.len(), 2);
		assert_eq!(timeline.split(), 2);
		timeline.push(5_000_000, 1_000);

		assert_eq!(
			timeline.source(Duration::from_millis(500)),
			Some(Point {
				at: 500_000,
				stretch: 0
			})
		);
		// The boundary starts the later stretch, but ends the earlier one.
		assert_eq!(
			timeline.source(Duration::from_secs(1)),
			Some(Point {
				at: 1_000_000,
				stretch: 1
			})
		);
		assert_eq!(
			timeline.source_end(Duration::from_secs(1)),
			Some(Point {
				at: 1_000_000,
				stretch: 0
			})
		);
		assert_eq!(
			timeline.source(Duration::from_millis(2_500)),
			Some(Point {
				at: 5_500_000,
				stretch: 2
			})
		);
		assert_eq!(timeline.stretch_end(0), Some(1_000_000));
		assert_eq!(timeline.stretch_end(1), Some(2_000_000));
		assert_eq!(timeline.stretch_end(2), Some(6_000_000));
		assert_eq!(timeline.stretch_end(3), None);
	}

	#[test]
	fn evicted_spans_map_to_nothing() {
		let mut timeline = Timeline::new(1_000);
		for index in 0..(MAX_SPANS as u64 + 1) {
			// Every push is discontinuous.
			timeline.push(index * 10_000, 1);
		}
		assert_eq!(timeline.source(Duration::ZERO), None);
		assert_eq!(at(timeline.source(Duration::from_millis(1))), Some(10_000));
	}
}

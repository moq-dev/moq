//! Map a backend's times, which count the audio sent to it, back onto the source clock.
//!
//! A backend reports times from the start of the audio it was sent, which runs on without the
//! source's gaps. Each run of contiguous source audio sent is one span, so a time maps through the
//! span holding its sample.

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

/// The source time of every sample sent to one backend session.
#[derive(Debug)]
pub(crate) struct Timeline {
	rate: u32,
	spans: VecDeque<Span>,
	/// Samples sent so far.
	sent: u64,
}

impl Timeline {
	/// A timeline for mono audio at `rate` samples per second.
	pub fn new(rate: u32) -> Self {
		Self {
			rate,
			spans: VecDeque::new(),
			sent: 0,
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
			});
		}
		self.sent += samples;
	}

	/// The source time, in microseconds, of the sample sent `at` into the session, or `None`
	/// before the oldest span kept. A time past the audio sent clamps to its end.
	pub fn source(&self, at: Duration) -> Option<u64> {
		let sample = (at.as_secs_f64() * f64::from(self.rate)).round() as u64;
		let index = self.spans.partition_point(|span| span.offset <= sample);
		let span = self.spans.get(index.checked_sub(1)?)?;
		Some(span.at((sample - span.offset).min(span.len), self.rate))
	}

	/// The source time where the audio sent up to `at` ends: as [`Self::source`], but a time on the
	/// boundary between two spans ends the earlier one, so an end never reaches across a gap.
	pub fn source_end(&self, at: Duration) -> Option<u64> {
		let sample = (at.as_secs_f64() * f64::from(self.rate)).round() as u64;
		let index = self.spans.partition_point(|span| span.offset < sample);
		match index.checked_sub(1).and_then(|index| self.spans.get(index)) {
			Some(span) => Some(span.at((sample - span.offset).min(span.len), self.rate)),
			None => self.source(at),
		}
	}

	/// Where the audio sent so far ends on the source clock, in microseconds.
	pub fn end(&self) -> Option<u64> {
		self.spans.back().map(|span| span.end(self.rate))
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_contiguous_source_is_one_span() {
		let mut timeline = Timeline::new(48_000);
		for packet in 0..100u64 {
			timeline.push(5_000_000 + packet * 20_000, 960);
		}
		assert_eq!(timeline.spans.len(), 1);
		assert_eq!(timeline.source(Duration::from_millis(1_000)), Some(6_000_000));
		assert_eq!(timeline.end(), Some(7_000_000));
	}

	#[test]
	fn a_gap_maps_each_side_through_its_own_span() {
		let mut timeline = Timeline::new(16_000);
		timeline.push(1_000_000, 16_000);
		// The source skips ahead ten seconds; the backend hears it as continuous.
		timeline.push(12_000_000, 16_000);
		assert_eq!(timeline.source(Duration::from_millis(500)), Some(1_500_000));
		assert_eq!(timeline.source(Duration::from_millis(1_500)), Some(12_500_000));
		// Past the audio sent clamps to its end.
		assert_eq!(timeline.source(Duration::from_secs(5)), Some(13_000_000));
		// The boundary starts the later span, but ends the earlier one.
		assert_eq!(timeline.source(Duration::from_secs(1)), Some(12_000_000));
		assert_eq!(timeline.source_end(Duration::from_secs(1)), Some(2_000_000));
		assert_eq!(timeline.source_end(Duration::from_millis(1_500)), Some(12_500_000));
		assert_eq!(timeline.source_end(Duration::ZERO), Some(1_000_000));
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
	fn evicted_spans_map_to_nothing() {
		let mut timeline = Timeline::new(1_000);
		for index in 0..(MAX_SPANS as u64 + 1) {
			// Every push is discontinuous.
			timeline.push(index * 10_000, 1);
		}
		assert_eq!(timeline.source(Duration::ZERO), None);
		assert_eq!(timeline.source(Duration::from_millis(1)), Some(10_000));
	}
}

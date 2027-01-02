use crate::{Duration, Instant};

/// Minimum observed round trip over six ten-second buckets, as of the latest sample.
///
/// Each path starts empty. The first measurement anchors the buckets, so a measurement
/// contributes for between 50 and 60 seconds, independent of the sampling rate.
#[derive(Debug, Default)]
pub struct RttWindow {
	start: Option<Instant>,
	buckets: [Option<Duration>; 6],
}

impl RttWindow {
	/// Record a measured round trip on the path's monotonic clock.
	pub fn observe(&mut self, now: Instant, sample: Duration) {
		let start = self.start.get_or_insert(now);
		let steps = (now - *start).as_secs() / 10;
		if steps != 0 {
			let count = steps.min(self.buckets.len() as u64) as usize;
			self.buckets.rotate_right(count);
			self.buckets[..count].fill(None);
			*start = start.saturating_add(Duration::from_secs(steps * 10));
		}
		let current = &mut self.buckets[0];
		*current = Some(current.map_or(sample, |prev| prev.min(sample)));
	}

	/// The baseline, or none before the first measurement.
	pub fn min_rtt(&self) -> Option<Duration> {
		self.buckets.iter().flatten().copied().min()
	}
}

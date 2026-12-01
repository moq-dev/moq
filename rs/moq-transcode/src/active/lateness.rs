use std::time::Duration;

// Millisecond buckets through 16 ms, then eight buckets per doubling.
const BUCKETS: usize = 128;

/// A rendition's cumulative distribution of frame completion times.
///
/// Take two snapshots of the same rendition and call [`Self::since`] to
/// measure a window. The histogram uses fixed space regardless of frame rate
/// and saturates its last bucket for durations greater than about four minutes.
#[derive(Clone, Debug)]
pub struct Lateness([u64; BUCKETS]);

impl Default for Lateness {
	fn default() -> Self {
		Self([0; BUCKETS])
	}
}

impl Lateness {
	/// The frames recorded since an earlier snapshot of the same rendition.
	pub fn since(&self, earlier: &Self) -> Self {
		Self(std::array::from_fn(|i| self.0[i].saturating_sub(earlier.0[i])))
	}

	/// The upper edge of the bucket containing p99, or None for no samples.
	pub fn p99(&self) -> Option<Duration> {
		let total: u64 = self.0.iter().sum();
		if total == 0 {
			return None;
		}
		let rank = total - total / 100;
		let mut seen = 0;
		let bucket = self.0.iter().position(|count| {
			seen += count;
			seen >= rank
		})?;
		let shift = (bucket / 8).saturating_sub(1);
		let upper_ms = (bucket - 8 * shift + 1) << shift;
		Some(Duration::from_millis(upper_ms as u64))
	}

	pub(super) fn record(&mut self, time: Duration, frames: u64) {
		let ms = time.as_millis().min(u64::MAX as u128) as u64;
		let shift = (ms | 1).ilog2().saturating_sub(3);
		let bucket = ((ms >> shift) as usize + 8 * shift as usize).min(BUCKETS - 1);
		self.0[bucket] += frames;
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_window_excludes_earlier_frames_and_uses_the_nearest_rank() {
		let mut total = Lateness::default();
		total.record(Duration::from_secs(1), 1000);
		let previous = total.clone();
		assert_eq!(total.since(&previous).p99(), None);

		total.record(Duration::from_millis(6), 99);
		total.record(Duration::from_millis(39), 1);
		assert_eq!(total.since(&previous).p99(), Some(Duration::from_millis(7)));
		total.record(Duration::from_millis(39), 1);
		assert_eq!(total.since(&previous).p99(), Some(Duration::from_millis(40)));
	}
}

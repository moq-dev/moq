//! Where the player's speaker is sounding.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use kio::clock::Instant;

/// The media time the speaker is sounding, which `--metrics` reports.
///
/// The speaker converges on the shared clock rather than owning it, so where it
/// actually is stays its own: it runs dry in a stall and skips ahead to catch up.
///
/// Clones write one broadcast's speaker; [`reset`](Self::reset) starts the next
/// broadcast's, which readers follow while the old one's late writes go nowhere.
#[derive(Clone)]
pub(super) struct Playhead {
	own: Arc<Mutex<Written>>,
	current: Arc<Mutex<Arc<Mutex<Written>>>>,
}

impl Default for Playhead {
	fn default() -> Self {
		let own = Arc::new(Mutex::new(Written::default()));
		Self {
			current: Arc::new(Mutex::new(own.clone())),
			own,
		}
	}
}

#[derive(Default)]
struct Written {
	/// The last write: the media time it ends at, when that sounds, and the
	/// playhead it may not fall back behind on the same timeline.
	last: Option<(Duration, Instant, Option<Duration>)>,
	/// The next write starts a new timeline.
	restart: bool,
}

impl Playhead {
	/// Start the next broadcast's playhead and switch readers to it.
	#[must_use = "use the returned playhead for the replacement broadcast"]
	pub(super) fn reset(self) -> Self {
		let own = Arc::new(Mutex::new(Written::default()));
		*self.current.lock().unwrap() = own.clone();
		Self {
			own,
			current: self.current,
		}
	}

	/// Record a write ending at media `end`, of which `buffered` is still queued at `now`.
	pub(super) fn wrote(&self, end: Duration, buffered: Duration, now: Instant) {
		let mut written = self.own.lock().unwrap();
		// Silence padded ahead of the frame to refill the speaker is not media: the
		// playhead holds where it was until the padding has played, rather than
		// projecting back over media already heard. A new timeline starts afresh.
		let floor = if std::mem::take(&mut written.restart) {
			None
		} else {
			written.playhead(now)
		};
		written.last = now.checked_add(buffered).map(|sounds| (end, sounds, floor));
	}

	/// The speaker moved onto an unrelated timeline: a fresh sink or rendition.
	pub(super) fn restart(&self) {
		self.own.lock().unwrap().restart = true;
	}

	/// The speaker went quiet.
	pub(super) fn clear(&self) {
		*self.own.lock().unwrap() = Written::default();
	}

	/// The media time sounding at `now`, or `None` with no speaker.
	pub(super) fn at(&self, now: Instant) -> Option<Duration> {
		self.current.lock().unwrap().lock().unwrap().playhead(now)
	}
}

impl Written {
	/// Projected from the last write at the wall rate, held at its end (a speaker
	/// with nothing left plays nothing further), and never behind where it stood
	/// at that write (refill padding plays no media).
	fn playhead(&self, now: Instant) -> Option<Duration> {
		let (end, sounds, floor) = self.last?;
		let projected = end.saturating_sub(sounds.saturating_duration_since(now));
		Some(floor.map_or(projected, |floor| projected.max(floor)).min(end))
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	const DELAY: Duration = Duration::from_millis(100);

	/// The playhead runs at the wall rate from the last write and stops at its
	/// end, which is what a speaker that ran dry is still sounding.
	#[test]
	fn the_playhead_projects_the_last_write_and_holds_at_its_end() {
		let now = Instant::ZERO.saturating_add(Duration::from_secs(1));
		let playhead = Playhead::default();
		assert_eq!(playhead.at(now), None);

		playhead.wrote(Duration::from_secs(10), Duration::from_millis(200), now);
		assert_eq!(playhead.at(now), Some(Duration::from_millis(9_800)));
		let later = now.saturating_add(Duration::from_millis(150));
		assert_eq!(playhead.at(later), Some(Duration::from_millis(9_950)));
		let dry = now.saturating_add(Duration::from_secs(1));
		assert_eq!(playhead.at(dry), Some(Duration::from_secs(10)));

		playhead.clear();
		assert_eq!(playhead.at(dry), None);
	}

	/// A replaced broadcast's late writes never reach the reader.
	#[test]
	fn a_reset_playhead_isolates_the_old_broadcast() {
		let now = Instant::ZERO.saturating_add(Duration::from_secs(1));
		let reader = Playhead::default();
		let old = reader.clone();
		let new = reader.clone().reset();
		old.wrote(Duration::from_secs(10), DELAY, now);
		assert_eq!(reader.at(now), None);
		new.wrote(Duration::from_secs(2), DELAY, now);
		assert_eq!(reader.at(now), Some(Duration::from_millis(1_900)));
	}

	/// Silence padded ahead of a frame after the speaker ran dry plays no media,
	/// so the playhead holds instead of replaying media already heard.
	#[test]
	fn the_playhead_holds_through_refill_padding() {
		let now = Instant::ZERO.saturating_add(Duration::from_secs(1));
		let playhead = Playhead::default();
		playhead.wrote(Duration::from_secs(10), Duration::from_millis(200), now);
		let dry = now.saturating_add(Duration::from_secs(1));
		assert_eq!(playhead.at(dry), Some(Duration::from_secs(10)));

		// 100 ms of padding, then a 20 ms frame continuing from 10 s.
		playhead.wrote(Duration::from_millis(10_020), Duration::from_millis(120), dry);
		assert_eq!(playhead.at(dry), Some(Duration::from_secs(10)));
		let padded = dry.saturating_add(Duration::from_millis(100));
		assert_eq!(playhead.at(padded), Some(Duration::from_secs(10)));
		let played = dry.saturating_add(Duration::from_millis(110));
		assert_eq!(playhead.at(played), Some(Duration::from_millis(10_010)));

		// A new timeline may start anywhere.
		playhead.restart();
		playhead.wrote(Duration::from_secs(2), DELAY, played);
		assert_eq!(playhead.at(played), Some(Duration::from_millis(1_900)));
	}
}

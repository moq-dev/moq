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
	own: Arc<Mutex<Option<moq_audio::playout::Playhead>>>,
	current: Arc<Mutex<Arc<Mutex<Option<moq_audio::playout::Playhead>>>>>,
}

impl Default for Playhead {
	fn default() -> Self {
		let own = Arc::new(Mutex::new(None));
		Self {
			current: Arc::new(Mutex::new(own.clone())),
			own,
		}
	}
}

impl Playhead {
	/// Start the next broadcast's playhead and switch readers to it.
	#[must_use = "use the returned playhead for the replacement broadcast"]
	pub(super) fn reset(self) -> Self {
		let own = Arc::new(Mutex::new(None));
		*self.current.lock().unwrap() = own.clone();
		Self {
			own,
			current: self.current,
		}
	}

	/// Follow the playing rendition's playhead as of its latest write.
	pub(super) fn set(&self, playhead: moq_audio::playout::Playhead) {
		*self.own.lock().unwrap() = Some(playhead);
	}

	/// The speaker went quiet.
	pub(super) fn clear(&self) {
		*self.own.lock().unwrap() = None;
	}

	/// The media time sounding at `now`, or `None` with no speaker.
	pub(super) fn at(&self, now: Instant) -> Option<Duration> {
		let current = self.current.lock().unwrap().clone();
		let playhead = *current.lock().unwrap();
		playhead.map(|playhead| playhead.at(now))
	}
}

//! The opt-in wait for measured estimates before the initial catalog publish (see
//! [`Config::with_estimate_wait`](super::Config::with_estimate_wait)).
//!
//! Each video or audio rendition listed while the wait is on holds the initial publish until its
//! [`Estimator`](super::Estimator) closed a window or the track ended. The wait is over for every
//! rendition once the timeout passes, on the clock or in the media of any one track: a file imported
//! faster than it plays is bounded by its own timeline, and a stalled source by the clock.

use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll, Waker};
use std::time::Duration;

/// How many renditions the initial publish waits for, and until when.
pub(super) struct Wait {
	timeout: Duration,
	/// Renditions listed but not yet measured.
	tracks: usize,
	clock: kio::clock::Clock,
	sleep: kio::clock::Sleep,
	/// Whether a rendition was ever listed, which starts the clock.
	armed: bool,
	/// Reaches back to the catalog, which nothing else polls.
	waker: Waker,
}

impl Wait {
	/// Takes its timer from the ambient clock now, so a host without one fails here rather than on
	/// the first track.
	pub(super) fn new(timeout: Duration, waker: Waker) -> Self {
		Self {
			timeout,
			tracks: 0,
			clock: kio::clock::Clock::current(),
			sleep: kio::clock::sleep(timeout),
			armed: false,
			waker,
		}
	}

	/// Whether every listed rendition was measured.
	pub(super) fn settled(&self) -> bool {
		self.tracks == 0
	}

	/// Wait for one more rendition. The first starts the clock.
	pub(super) fn add(&mut self) {
		self.tracks += 1;
		if !std::mem::replace(&mut self.armed, true)
			// A timeout past the clock's range never fires, as the sleep was created.
			&& let Some(at) = self.clock.now().checked_add(self.timeout)
		{
			self.sleep.reset(at);
		}
	}

	/// A rendition was measured, or is gone.
	pub(super) fn remove(&mut self) {
		self.tracks = self.tracks.saturating_sub(1);
	}

	/// Whether the clock passed the timeout, else wake the catalog when it does.
	pub(super) fn poll_expired(&mut self) -> Poll<()> {
		if !self.armed {
			return Poll::Pending;
		}
		Pin::new(&mut self.sleep).poll(&mut Context::from_waker(&self.waker))
	}

	/// Whether a rendition was ever waited for, which starts the timeout.
	pub(super) fn armed(&self) -> bool {
		self.armed
	}

	/// Whether `media` of one track, written since the timeout started, is as long as the wait allows.
	pub(super) fn outlasted(&self, media: Duration) -> bool {
		self.armed && media >= self.timeout
	}
}

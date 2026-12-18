use std::task::{Poll, ready};

use moq_net::Path;

use super::Compose;
use crate::Result;

/// Reads typed composition states from a broadcast's [`TRACK`](super::TRACK), subscribing at catalog priority.
pub struct Consumer {
	// Decoded in two steps, so a state needing a newer reader fails with a typed error.
	inner: moq_json::snapshot::Consumer<serde_json::Value>,
	base: Path,
	// Whether the track's info proved it timed, which is checked before any frame is read.
	timed: bool,
}

impl Consumer {
	/// Read `broadcast`'s [`TRACK`](super::TRACK) for a viewer playing `delay` behind the live edge.
	///
	/// Each state takes effect at its timestamp, so the consumer reads every state in order that the
	/// viewer may still need: one stays deliverable until it falls `delay` behind the live edge. See
	/// [`moq_json::snapshot::Consumer::new`]. Fails as
	/// [`broadcast::Consumer::track`](moq_net::broadcast::Consumer::track) does.
	pub fn new(broadcast: &moq_net::broadcast::Consumer, delay: std::time::Duration) -> Result<Self> {
		let track = broadcast.track(super::TRACK)?;
		let mut config = moq_json::snapshot::consumer::Config::default();
		config.priority = crate::catalog::PRIORITY.catalog;
		config.delay = delay;
		Ok(Self {
			base: track.broadcast().path.clone(),
			inner: moq_json::snapshot::Consumer::new(track, config),
			timed: false,
		})
	}

	/// Wait for the subscription to resolve, returning the track's info.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_info(&mut self, waiter: &kio::Waiter) -> Poll<Result<moq_net::track::Info>> {
		Poll::Ready(ready!(self.inner.poll_info(waiter)).map_err(super::json_error))
	}

	/// Get the next composition state and the time it takes effect, or `None` when the track ends.
	///
	/// The state applies once the composition clock reaches `at`; one read late applies at once.
	///
	/// Fails with [`Error::UntimedCompose`](crate::Error::UntimedCompose) on a track without a
	/// timescale, before reading any frame, [`Error::UnsupportedCompose`](crate::Error::UnsupportedCompose) for another
	/// version, [`Error::Json`](crate::Error::Json) for a malformed state, and
	/// [`Error::EscapingBroadcast`](crate::Error::EscapingBroadcast) if a source's `broadcast` walks
	/// above the root, which is the consumer's authorized subtree.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_next(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<moq_json::Timed<Compose>>>> {
		if !self.timed {
			if ready!(self.poll_info(waiter))?.timescale.is_none() {
				return Poll::Ready(Err(crate::Error::UntimedCompose));
			}
			self.timed = true;
		}
		let Some(moq_json::Timed { value, at }) = ready!(self.inner.poll_next(waiter)).map_err(super::json_error)?
		else {
			return Poll::Ready(Ok(None));
		};
		let compose = Compose::from_value(value)?;
		check_resolvable(&self.base, &compose)?;
		Poll::Ready(Ok(Some(moq_json::Timed::new(compose, at))))
	}
}

/// Refuse a state whose source `broadcast` walks above the root from `base`.
pub(super) fn check_resolvable(base: &Path, compose: &Compose) -> Result<()> {
	for source in compose.sources.values() {
		if base.try_resolve(&source.broadcast).is_none() {
			return Err(crate::Error::EscapingBroadcast(source.broadcast.to_string()));
		}
	}
	Ok(())
}

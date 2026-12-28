//! Following media only while someone asks for it.

use std::sync::Arc;
#[cfg(feature = "server")]
use std::sync::Weak;
#[cfg(feature = "server")]
use std::task::Poll;
use std::time::Duration;

use super::super::driver::Owner;
use super::super::segments;
use super::Rendition;
#[cfg(feature = "server")]
use super::lineage::Lineage;
#[cfg(feature = "server")]
use super::media::Capture;
use super::media::FEED_MAX_DELAY;
#[cfg(feature = "server")]
use super::parts;
use super::watch::WatchMedia;

#[derive(Default)]
pub(super) struct Watcher {
	pub(super) media: Option<Owner>,
	pub(super) parts: Option<Owner>,
	pub(super) idle: Option<Owner>,
	#[cfg(feature = "server")]
	requests: usize,

	pub(super) stopped: bool,
}

/// Keeps the part index and lazy media demanded for the whole response, including its first encode.
#[cfg(feature = "server")]
pub(crate) struct Demand(Option<Arc<Rendition>>);

#[cfg(feature = "server")]
impl Drop for Demand {
	fn drop(&mut self) {
		let Some(rendition) = self.0.take() else { return };
		let mut watcher = rendition.watcher.lock().expect("watcher lock poisoned");
		watcher.requests -= 1;
		if watcher.requests != 0 || watcher.stopped {
			return;
		}
		// RFC 8216 6.3.4 permits a reload after one target duration (half when unchanged).
		// Three target durations allow that reload and two more intervals of request latency.
		// Release also forgets the listed rows, so never before a live window would have evicted
		// every row the last response listed: the playlist window plus one target duration, since
		// eviction happens only as a later segment is listed. Start at completion, so an encode or
		// slow fetch never expires mid-request.
		let target = Duration::from_secs(rendition.target_duration());
		let duration = target
			.saturating_mul(3)
			.max(rendition.fanout.window.saturating_add(target));
		watcher.idle = Some(rendition.fanout.spawn(Idle {
			rendition: Arc::downgrade(&rendition),
			duration,
			sleep: None,
		}));
	}
}

/// Releases the index and any lazy media once the rendition went `duration` without a request.
#[cfg(feature = "server")]
pub(super) struct Idle {
	rendition: Weak<Rendition>,
	duration: Duration,
	/// Started on the first poll.
	sleep: Option<kio::clock::Sleep>,
}

#[cfg(feature = "server")]
impl kio::Task for Idle {
	type Output = ();

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		let duration = self.duration;
		let sleep = self.sleep.get_or_insert_with(|| kio::clock::sleep(duration));
		std::task::ready!(waiter.poll_future(std::pin::Pin::new(sleep)));
		let Some(rendition) = self.rendition.upgrade() else {
			return Poll::Ready(());
		};
		// Released below, but dropped after the claim: closing a predecessor's would nest the two.
		let _lineage = rendition.lineage();
		let mut claim = rendition.claim();
		let mut watcher = rendition.watcher.lock().expect("watcher lock poisoned");
		// A finished window keeps listing what it listed, inherited predecessor rows included,
		// and keeps its track pin: reads of its retained groups go through it, since a closed
		// sibling refuses any later lookup. Its finished watcher stays too, so no request follows
		// the ended track again.
		if watcher.requests != 0 {
			return Poll::Ready(());
		}
		watcher.parts.take();
		if rendition.live.finished() {
			return Poll::Ready(());
		}
		*rendition.parts.write_any() = Arc::default();
		if !rendition.media.lazy {
			return Poll::Ready(());
		}
		rendition.media.handle.lock().expect("media lock poisoned").capture = Capture::Idle;
		watcher.media.take();
		// A resumed watcher never rewrites already-addressed segments or lists a partial segment
		// it had open when the last player left.
		claim.start = claim.next;
		claim.broken = false;
		claim.pending = false;
		claim.unplaced = None;
		claim.seen = None;
		claim.size = None;
		claim.resized = None;
		if claim.retired {
			// A replacement waits for this window to close before reading its own track.
			// Stopping the watcher must finish that handover too.
			rendition.live.cut();
		} else {
			rendition.live.clear();
			claim.covered = None;
			*rendition.lineage_mut() = Lineage::default();
		}
		Poll::Ready(())
	}
}

impl Rendition {
	/// Start following this rendition's media track onto the grid.
	pub(crate) fn watch(self: &Arc<Self>) {
		let mut watcher = self.watcher.lock().expect("watcher lock poisoned");
		if watcher.stopped || watcher.media.is_some() {
			return;
		}
		watcher.media = Some(self.fanout.spawn(WatchMedia::new(self)));
	}

	/// How far behind the live edge the media watcher joins, so a track already holding the
	/// playlist window lists all of it.
	pub(super) fn reach(&self) -> Duration {
		// No playlist lists more, however long its window.
		let listed = (self.fanout.window).min(self.segment.saturating_mul(segments::MAX_SEGMENTS as u32));
		// The join can land inside a segment, which is not listed, and the newest is still open.
		let target = Duration::from_secs(self.target_duration());
		listed.saturating_add(target.saturating_mul(2)).max(FEED_MAX_DELAY)
	}

	pub(super) fn mark_caught_up(&self, resets: u64) {
		*self.caught_up.lock().expect("caught-up lock poisoned") = Some(resets);
	}

	#[cfg(feature = "server")]
	pub(super) fn caught_up(&self, resets: u64) -> bool {
		*self.caught_up.lock().expect("caught-up lock poisoned") == Some(resets)
	}

	#[cfg(feature = "server")]
	pub(crate) fn is_lazy(&self) -> bool {
		self.media.lazy
	}

	#[cfg(test)]
	pub(crate) fn is_watching(&self) -> bool {
		self.watcher.lock().expect("watcher lock poisoned").media.is_some()
	}

	#[cfg(feature = "server")]
	pub(crate) fn demand(self: &Arc<Self>) -> Demand {
		self.request(false)
	}

	/// Playlist demand owns one part cursor per recent segment across all viewers.
	#[cfg(feature = "server")]
	pub(crate) fn request(self: &Arc<Self>, playlist: bool) -> Demand {
		if !self.media.lazy && !playlist && self.autoselect() {
			return Demand(None);
		}
		let mut watcher = self.watcher.lock().expect("watcher lock poisoned");
		watcher.idle.take();
		watcher.requests += 1;
		if !watcher.stopped {
			if watcher.media.is_none() {
				watcher.media = Some(self.fanout.spawn(WatchMedia::new(self)));
			}
			if playlist && watcher.parts.is_none() && !self.live.finished() {
				watcher.parts = Some(self.fanout.spawn(parts::Watch::new(self)));
			}
		}
		Demand(Some(self.clone()))
	}
}

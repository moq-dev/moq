//! What an export merging its tracks ([`crate::jitter::Engine::merging`]) waits on.

use std::pin::Pin;
use std::time::Duration;

use kio::clock::{Instant, Sleep};

use super::decode::MAX_REORDER_SPAN;
use crate::jitter::Buffer;

/// `jitter` for an export at `delay`: one merging its tracks when it reads from the start unpaced,
/// else one releasing frames the min delay after they decode.
#[expect(deprecated, reason = "the release delay until `Delivery` replaces `Delay` in 0.23.0")]
pub(crate) fn buffer<K: Ord + Clone, T>(jitter: &Buffer<K, T>, delay: super::Delay) -> Buffer<K, T> {
	let resized = jitter.resized(delay.min.unwrap_or_default());
	match delay.min.is_none() && delay.max.is_none() {
		true => resized.merging(),
		false => resized,
	}
}

/// How long past its reorder bound a decode clock feeding `jitter` holds a frame. A merge reads as
/// fast as its media arrives, which can be slower than it plays, so it waits as long as any clock
/// may.
pub(crate) fn patience<K: Ord + Clone, T>(jitter: &Buffer<K, T>) -> Duration {
	match jitter.merges() {
		true => MAX_REORDER_SPAN,
		false => jitter.delay(),
	}
}

/// How long a merge waits on the frames a track's decode clock holds at its live edge, which may
/// never send again: [`MAX_REORDER_SPAN`], the longest a decode clock holds a frame. An inferred
/// clock then gives them up in order. A declared one holds only a group's first frames, and fixing
/// their decode times early could refuse the rest of it, so the other tracks pass those.
#[derive(Default)]
pub(crate) struct Grace(Option<Pin<Box<Sleep>>>);

impl Grace {
	/// Whether the grace that began at `from` still runs, waking `waiter` once it ends.
	pub(crate) fn runs(&mut self, from: Instant, waiter: &kio::Waiter) -> bool {
		let end = from.saturating_add(MAX_REORDER_SPAN);
		let timer = self.0.get_or_insert_with(|| Box::pin(kio::clock::sleep_until(end)));
		if timer.deadline() != end {
			timer.as_mut().reset(end);
		}
		waiter.poll_future(timer.as_mut()).is_pending()
	}
}

//! A bounded handoff from a realtime capture callback to the async capture loop.
//!
//! [`Sender::push`] never blocks: when the reader falls behind, the newest
//! buffer is dropped and counted, and the next buffer that fits carries the
//! [`gap`](Receiver::gap) with the number of samples lost. The reader re-anchors its timeline there, since the
//! encoder's PTS advances by sample count and would otherwise compress the
//! missing audio out and drift behind wall clock forever.

use std::sync::{
	Arc,
	atomic::{AtomicBool, AtomicU64, Ordering},
};
use std::time::Duration;

use kio::clock::Instant;

use tokio::sync::mpsc;

/// Roughly 80 ms at the common 10 ms callback cadence. The camera path bounds
/// its queue at 4 frames for the same reason: a deeper queue is latency the
/// reader can never claw back, and audio only needs enough slack to ride out a
/// scheduling hiccup.
const DEPTH: usize = 8;

/// Drops are logged at most this often, so a sustained stall doesn't spam.
const REPORT_INTERVAL: Duration = Duration::from_secs(1);

/// Create the queue. Dropping the [`Sender`] closes it, so a parked
/// [`recv`](Receiver::recv) drains and then returns `None`.
pub(super) fn bounded<T>() -> (Sender<T>, Receiver<T>) {
	let (tx, rx) = mpsc::channel(DEPTH);
	let dropped = Arc::new(AtomicU64::new(0));

	let sender = Sender {
		tx,
		dropped: dropped.clone(),
		pending: AtomicBool::new(false),
		lost: AtomicU64::new(0),
	};
	let receiver = Receiver {
		rx,
		dropped,
		gap: None,
		unreported: 0,
		last_report: None,
	};

	(sender, receiver)
}

/// One queued item and, when items were dropped just before it, how many
/// samples they held.
struct Item<T> {
	value: T,
	gap: Option<u64>,
}

/// The realtime end of the queue.
pub(super) struct Sender<T> {
	tx: mpsc::Sender<Item<T>>,
	dropped: Arc<AtomicU64>,
	/// An item was dropped and no later one has been queued to carry the gap.
	pending: AtomicBool,
	/// Samples in the items dropped since the last queued one.
	lost: AtomicU64,
}

impl<T> Sender<T> {
	/// Enqueue without ever blocking, dropping the newest item when the queue is
	/// full. Drop-newest keeps the buffers already queued for the in-order
	/// encoder; either choice leaves the same gap. `samples` is the item's length,
	/// counted as lost if it is dropped.
	pub(super) fn push(&self, value: T, samples: u64) {
		let gap = self
			.pending
			.load(Ordering::Relaxed)
			.then(|| self.lost.load(Ordering::Relaxed));
		// scan:allow(error-branch, api): a full or closed channel
		match self.tx.try_send(Item { value, gap }) {
			Ok(()) => {
				if gap.is_some() {
					self.pending.store(false, Ordering::Relaxed);
					self.lost.store(0, Ordering::Relaxed);
				}
			}
			// A closed queue means the reader is gone, i.e. we're shutting down.
			Err(mpsc::error::TrySendError::Closed(_)) => {}
			Err(mpsc::error::TrySendError::Full(_)) => {
				self.pending.store(true, Ordering::Relaxed);
				self.lost.fetch_add(samples, Ordering::Relaxed);
				self.dropped.fetch_add(1, Ordering::Relaxed);
			}
		}
	}
}

/// The async end of the queue.
pub(super) struct Receiver<T> {
	rx: mpsc::Receiver<Item<T>>,
	dropped: Arc<AtomicU64>,
	gap: Option<u64>,
	unreported: u64,
	last_report: Option<Instant>,
}

impl<T> Receiver<T> {
	/// Await the next item, or `None` once the [`Sender`] is gone and the queue is
	/// drained. Cancel-safe: drop the future to stop reading.
	pub(super) async fn recv(&mut self) -> Option<T> {
		let item = self.rx.recv().await?;
		self.gap = item.gap;
		self.report();
		Some(item.value)
	}

	/// The samples dropped just before the item just returned, or `None` if it is
	/// contiguous with the previous one. Clears the gap.
	pub(super) fn gap(&mut self) -> Option<u64> {
		std::mem::take(&mut self.gap)
	}

	/// Fold any drops into the throttled log.
	fn report(&mut self) {
		self.unreported += self.dropped.swap(0, Ordering::Relaxed);

		if self.unreported == 0 {
			return;
		}

		let now = Instant::now();
		if self
			.last_report
			.is_some_and(|last| now.duration_since(last) < REPORT_INTERVAL)
		{
			return;
		}

		tracing::warn!(
			dropped = self.unreported,
			capacity = DEPTH,
			"dropped audio capture buffers"
		);
		self.last_report = Some(now);
		self.unreported = 0;
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[tokio::test]
	async fn drops_newest_when_full() {
		let (tx, mut rx) = bounded();
		for id in 0..DEPTH + 2 {
			tx.push(id, 1);
		}
		drop(tx);

		let mut received = Vec::new();
		while let Some(id) = rx.recv().await {
			received.push(id);
		}

		// The queue keeps what was already lined up for the encoder.
		assert_eq!(received, (0..DEPTH).collect::<Vec<_>>());
	}

	#[tokio::test]
	async fn drop_marks_a_gap() {
		let (tx, mut rx) = bounded();
		for id in 0..DEPTH + 2 {
			tx.push(id, 10 + id as u64);
		}

		// The dropped items were newer than everything queued, so the gap and
		// their samples belong to the next item that fits, not to those already
		// waiting.
		assert_eq!(rx.recv().await, Some(0));
		assert_eq!(rx.gap(), None);
		tx.push(DEPTH + 2, 1);
		for id in 1..DEPTH {
			assert_eq!(rx.recv().await, Some(id));
			assert_eq!(rx.gap(), None, "{id}");
		}
		assert_eq!(rx.recv().await, Some(DEPTH + 2));
		assert_eq!(rx.gap(), Some(2 * 10 + DEPTH as u64 + DEPTH as u64 + 1));
		tx.push(DEPTH + 3, 1);
		assert_eq!(rx.recv().await, Some(DEPTH + 3));
		assert_eq!(rx.gap(), None);
	}

	#[tokio::test]
	async fn no_gap_without_drops() {
		let (tx, mut rx) = bounded();
		tx.push(1, 1);

		assert_eq!(rx.recv().await, Some(1));
		assert_eq!(rx.gap(), None);
	}

	#[tokio::test]
	async fn close_returns_none_after_draining() {
		let (tx, mut rx) = bounded();
		tx.push(1, 1);
		drop(tx);

		// Buffered items drain first, then `None` signals the source ended.
		assert_eq!(rx.recv().await, Some(1));
		assert_eq!(rx.recv().await, None);
	}
}

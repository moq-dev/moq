//! What a track's frames hold and count while the schedule carries them.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// What a frame counts once the unit carrying it goes out, and holds until then.
#[derive(Clone)]
pub(super) struct Charge {
	pub bill: moq_net::stats::Bill,
	/// Its payload bytes, counted against the bill.
	pub bytes: u64,
	/// What it holds of its track's budget.
	#[expect(dead_code, reason = "held only to give the bytes back once it drops")]
	pub held: Held,
}

/// The bytes a track's frames hold from leaving the jitter buffer until they have gone out.
#[derive(Clone, Default)]
pub(super) struct Budget(Arc<AtomicUsize>);

impl Budget {
	/// Hold `bytes` until the guard drops, as the frame goes out or is discarded.
	pub fn hold(&self, bytes: usize) -> Held {
		self.0.fetch_add(bytes, Ordering::Relaxed);
		Held {
			budget: self.clone(),
			bytes,
		}
	}

	pub fn held(&self) -> usize {
		self.0.load(Ordering::Relaxed)
	}
}

/// Bytes held of a [`Budget`].
pub(super) struct Held {
	budget: Budget,
	bytes: usize,
}

impl Held {
	/// Hold its bytes of `budget` instead.
	pub fn join(self, budget: &Budget) -> Held {
		budget.hold(self.bytes)
	}
}

/// A clone holds as many bytes again.
impl Clone for Held {
	fn clone(&self) -> Self {
		self.budget.hold(self.bytes)
	}
}

impl Drop for Held {
	fn drop(&mut self) {
		self.budget.0.fetch_sub(self.bytes, Ordering::Relaxed);
	}
}

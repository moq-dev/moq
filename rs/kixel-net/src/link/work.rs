//! What closing a link would cut.

use std::task::Poll;

/// Counts what is under way over a connection, whichever of its services carries it.
///
/// Clones share the count.
#[derive(Clone, Default)]
pub struct Work(pub(crate) kio::Shared<usize>);

impl std::fmt::Debug for Work {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_tuple("Work").field(&*self.0.read()).finish()
	}
}

impl Work {
	/// Count one more thing until the returned guard drops.
	pub fn start(&self) -> Working {
		*self.0.lock() += 1;
		Working(self.clone())
	}

	/// Ready while nothing is under way.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_idle(&self, waiter: &kio::Waiter) -> Poll<()> {
		self.poll_idle_changed(waiter, false).map(drop)
	}

	/// Ready with whether nothing is under way, once that differs from `idle`.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_idle_changed(&self, waiter: &kio::Waiter, idle: bool) -> Poll<bool> {
		let changed = self.0.poll(waiter, |count| match (**count == 0) != idle {
			true => Poll::Ready(()),
			false => Poll::Pending,
		});
		changed.map(|count| *count == 0)
	}
}

/// One thing counted in [`Work`] until it drops.
#[derive(Debug)]
#[must_use = "it counts until it drops"]
pub struct Working(Work);

impl Drop for Working {
	fn drop(&mut self) {
		*self.0.0.lock() -= 1;
	}
}

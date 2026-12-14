//! Single-threaded probe for the HLS export benchmark.

use std::{cell::Cell, task::Poll};

thread_local! {
	/// Hold range reads until every request has joined the in-flight fetch.
	pub static HOLD: kio::Shared<bool> = kio::Shared::new(false);
	/// Group ranges opened and total groups requested on this thread.
	pub static RANGES: Cell<(usize, usize)> = const { Cell::new((0, 0)) };
	/// Fragments muxed on this thread.
	pub static FRAGMENTS: Cell<usize> = const { Cell::new(0) };
}

pub(crate) fn poll_range(waiter: &kio::Waiter) -> Poll<()> {
	HOLD.with(|hold| {
		hold.poll(waiter, |held| if **held { Poll::Pending } else { Poll::Ready(()) })
			.map(drop)
	})
}

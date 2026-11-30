use std::collections::BTreeSet;

use crate::limits::DATAGRAM_WINDOW;

/// Datagram duplicate suppression: the timestamp values of the last [`DATAGRAM_WINDOW`] datagrams
/// opened, by count rather than by tick, since a track's timestamps are sparse at any scale.
///
/// Only successful opens are marked, so a forged datagram never burns a real one.
/// A value older than every one held is unknown, not a duplicate: an operational gap.
#[derive(Default)]
pub(crate) struct DatagramWindow {
	opened: BTreeSet<u64>,
}

impl DatagramWindow {
	pub fn is_duplicate(&self, timestamp: u64) -> bool {
		self.opened.contains(&timestamp)
	}

	pub fn mark(&mut self, timestamp: u64) {
		self.opened.insert(timestamp);
		if self.opened.len() as u64 > DATAGRAM_WINDOW {
			self.opened.pop_first();
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn forgets_the_oldest_past_the_window() {
		let mut window = DatagramWindow::default();
		assert!(!window.is_duplicate(0));
		window.mark(0);
		assert!(window.is_duplicate(0));
		for timestamp in 1..DATAGRAM_WINDOW {
			window.mark(timestamp);
		}
		assert!(window.is_duplicate(0));
		window.mark(DATAGRAM_WINDOW);
		assert!(!window.is_duplicate(0));
		assert!(window.is_duplicate(1));
		assert!(window.is_duplicate(DATAGRAM_WINDOW));
	}

	/// Microsecond timestamps are far apart, but the window still holds the last 1024 datagrams.
	#[test]
	fn counts_datagrams_not_ticks() {
		let mut window = DatagramWindow::default();
		let tick = |index: u64| 1_000_000 + index * 20_000;
		for index in 0..DATAGRAM_WINDOW {
			window.mark(tick(index));
		}
		assert!((0..DATAGRAM_WINDOW).all(|index| window.is_duplicate(tick(index))));
		window.mark(tick(DATAGRAM_WINDOW));
		assert!(!window.is_duplicate(tick(0)));
		assert!(window.is_duplicate(tick(1)));
	}

	#[test]
	fn a_late_datagram_within_the_window_marks() {
		let mut window = DatagramWindow::default();
		window.mark(100);
		assert!(!window.is_duplicate(90));
		window.mark(90);
		assert!(window.is_duplicate(90));
	}

	#[test]
	fn a_datagram_older_than_the_window_is_not_held() {
		let mut window = DatagramWindow::default();
		for timestamp in 1000..1000 + DATAGRAM_WINDOW {
			window.mark(timestamp);
		}
		window.mark(5);
		assert!(!window.is_duplicate(5));
		assert!(window.is_duplicate(1000));
	}
}

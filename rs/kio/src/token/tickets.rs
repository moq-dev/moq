//! Which of a queue's waiting pops were woken, so an item wakes one of them. Generic over
//! the waker so a model checks the code the queue runs.

use std::collections::VecDeque;

/// Keeps one rule: while anyone waits, as many are woken and yet to answer as there are
/// items. So an item is never left with only sleeping pops.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Tickets<W> {
	next: u64,
	waiting: VecDeque<(u64, W)>,
	/// Woken, and yet to poll or leave.
	woken: Vec<u64>,
}

impl<W> Default for Tickets<W> {
	fn default() -> Self {
		Self {
			next: 0,
			waiting: VecDeque::new(),
			woken: Vec::new(),
		}
	}
}

impl<W> Tickets<W> {
	/// Wait for an item, behind everyone already waiting.
	pub fn wait(&mut self, waker: W) -> u64 {
		let id = self.next;
		self.next += 1;
		self.waiting.push_back((id, waker));
		id
	}

	/// `id` answers its wake, or gives up. Follow with [`settle`](Self::settle).
	pub fn leave(&mut self, id: u64) {
		if let Some(at) = self.woken.iter().position(|woken| *woken == id) {
			self.woken.swap_remove(at);
		} else {
			self.waiting.retain(|(waiting, _)| *waiting != id);
		}
	}

	/// Wake waiters until there is one for each of `items`. Call it after every change.
	pub fn settle(&mut self, items: usize, mut wake: impl FnMut(W)) {
		while self.woken.len() < items
			&& let Some((id, waker)) = self.waiting.pop_front()
		{
			self.woken.push(id);
			wake(waker);
		}
	}

	#[cfg(test)]
	pub fn waiting(&self) -> usize {
		self.waiting.len()
	}
}

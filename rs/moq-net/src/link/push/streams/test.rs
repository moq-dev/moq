use std::{cell::RefCell, rc::Rc};

use super::*;

/// A stream that ends once told to, and says how it went.
struct Fake {
	name: u32,
	rank: Rank,
	done: Rc<RefCell<Vec<u32>>>,
	shed: Rc<RefCell<Vec<u32>>>,
}

impl kio::Task for Fake {
	type Output = ();

	fn poll(&mut self, _: &kio::Waiter) -> Poll<()> {
		match self.done.borrow().contains(&self.name) {
			true => Poll::Ready(()),
			false => Poll::Pending,
		}
	}
}

impl Ranked for Fake {
	fn rank(&self) -> Rank {
		self.rank
	}

	fn shed(self) {
		self.shed.borrow_mut().push(self.name);
	}
}

#[derive(Default)]
struct Log {
	done: Rc<RefCell<Vec<u32>>>,
	shed: Rc<RefCell<Vec<u32>>>,
}

impl Log {
	fn stream(&self, name: u32, rank: Rank) -> Fake {
		Fake {
			name,
			rank,
			done: self.done.clone(),
			shed: self.shed.clone(),
		}
	}
}

/// Past the limit the lowest ranked goes, a group within a track after the track itself, be it the
/// newcomer or not.
#[test]
fn the_lowest_ranked_is_shed() {
	let log = Log::default();
	let mut streams = Streams::new(3);
	for (name, rank) in [
		(1, (5, 1)),
		(2, (5, 0)),
		(3, (7, -9)),
		(4, (5, 2)),
		(5, (1, 99)),
		(6, (9, 0)),
	] {
		streams.insert(log.stream(name, rank));
	}
	assert_eq!(*log.shed.borrow(), [2, 5, 1]);
	assert_eq!(streams.len(), 3);
}

/// One that ended leaves its place.
#[test]
fn an_ended_stream_makes_room() {
	let log = Log::default();
	let mut streams = Streams::new(2);
	streams.insert(log.stream(1, (0, 0)));
	streams.insert(log.stream(2, (0, 1)));
	log.done.borrow_mut().push(1);
	streams.poll(&kio::Waiter::noop());
	assert_eq!(streams.len(), 1);
	streams.insert(log.stream(3, (0, 2)));
	assert!(log.shed.borrow().is_empty());
	streams.clear();
	assert_eq!(streams.len(), 0);
}

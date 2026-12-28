//! Every order in which one writer and some readers can take turns on a worker, to find a reader that nobody wakes.
//!
//! Rattle proves that each change wakes all that wait. What it can't see is a reader that looks, lets others run, and only then
//! waits, as an async one may. The epoch is for that, so here each reader does so.
#![cfg(not(miri))]

use std::{
	cell::RefCell,
	future::poll_fn,
	rc::Rc,
	task::{Poll, Waker},
};

use klaw::{Disabled, History, ReplayCx, TaskStep, Tasks};
use live_cases::{Cursor, End, Epoch, Feed, Heard, Id, Next, Prev, Read, Seat, Tail, Time, Times, TrackEnd};

/// What a reader finds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Look {
	Got(u64),
	Done,
	Nothing,
}

/// One of the rings, with what its writer does in this model.
trait Source: 'static {
	type Place: 'static;
	fn new() -> Self;
	fn place(&self) -> Self::Place;
	fn look(&self, place: &mut Self::Place) -> Look;
	fn sit(&mut self) -> Seat;
	fn epoch(&mut self) -> Epoch;
	fn park(&mut self, seat: &Seat, epoch: Epoch, task: u64) -> bool;
	fn leave(&mut self, seat: Seat);
	fn woken(&mut self) -> Option<u64>;
	/// The writer's step of this number.
	fn write(&mut self, step: usize);
}

fn id(key: u64) -> Id {
	Id::new(key, Prev::Unknown).unwrap()
}

const END: TrackEnd = TrackEnd {
	last_key: None,
	end_ts: None,
};

macro_rules! waits {
	() => {
		fn sit(&mut self) -> Seat {
			self.0.sit()
		}

		fn epoch(&mut self) -> Epoch {
			self.0.epoch()
		}

		fn park(&mut self, seat: &Seat, epoch: Epoch, task: u64) -> bool {
			self.0.park(seat, epoch, task)
		}

		fn woken(&mut self) -> Option<u64> {
			self.0.woken()
		}
	};
}

/// A track with room for one group, whose second one evicts the first.
struct Groups(Tail);

impl Source for Groups {
	type Place = (live_cases::Reader, Cursor);

	fn new() -> Self {
		Self(Tail::new(false, 1, 1000, 64, 8).unwrap())
	}

	fn place(&self) -> Self::Place {
		(Tail::reader(0, None), Cursor::new(1, 0))
	}

	fn look(&self, (reader, cursor): &mut Self::Place) -> Look {
		if let Read::Frame { index, .. } = self.0.next_frame(cursor, 0, None).0 {
			return Look::Got(100 * cursor.key() + index);
		}
		match self.0.next_group(reader, 0) {
			Next::Group(id) => {
				*cursor = Cursor::new(id.key(), 0);
				Look::Got(id.key())
			}
			Next::Skipped(id) => Look::Got(id.key()),
			Next::Dropped { start, .. } => Look::Got(1000 + start),
			Next::End(_) | Next::Closed => Look::Done,
			Next::Pending => Look::Nothing,
		}
	}

	waits!();

	fn leave(&mut self, seat: Seat) {
		self.0.unpark(seat);
	}

	fn write(&mut self, step: usize) {
		match step {
			0 => self.0.open(id(1), 0, 0).unwrap(),
			1 => self.0.append(1, 0, b"x", None, None).unwrap(),
			2 => self.0.open(id(2), 0, 0).unwrap(),
			_ => self.0.finish(END).unwrap(),
		}
	}
}

/// Only the times of one, which ends by a skip and a close.
struct Stamps(Times);

impl Source for Stamps {
	type Place = (live_cases::Reader, Cursor);

	fn new() -> Self {
		Self(Times::new(2, 1))
	}

	fn place(&self) -> Self::Place {
		(Times::reader(0, None), Cursor::new(1, 0))
	}

	fn look(&self, (reader, cursor): &mut Self::Place) -> Look {
		if let Time::Frame { index, .. } = self.0.next_frame(cursor, 0, None) {
			return Look::Got(100 + index);
		}
		match self.0.next_group(reader, 0) {
			Next::Group(id) | Next::Skipped(id) => Look::Got(id.key()),
			Next::Dropped { start, .. } => Look::Got(1000 + start),
			Next::End(_) | Next::Closed => Look::Done,
			Next::Pending => Look::Nothing,
		}
	}

	waits!();

	fn leave(&mut self, _: Seat) {}

	fn write(&mut self, step: usize) {
		match step {
			0 => self.0.open(id(1), 0, 0).unwrap(),
			1 => {
				self.0.append(1, 0).unwrap();
				self.0.end(1, End::Complete { end_ts: None }).unwrap();
			}
			2 => self.0.skip(id(2), 0).unwrap(),
			_ => self.0.close(),
		}
	}
}

/// A ring of one datagram, which wraps each time.
struct Datagrams(Feed);

impl Source for Datagrams {
	type Place = live_cases::Listener;

	fn new() -> Self {
		Self(Feed::new(1, 64, 4).unwrap())
	}

	fn place(&self) -> Self::Place {
		self.0.listen(None)
	}

	fn look(&self, listener: &mut Self::Place) -> Look {
		match self.0.poll(listener, 0).0 {
			Heard::Datagram { seq, .. } => Look::Got(seq),
			Heard::Lost(count) => Look::Got(1000 + count),
			Heard::End | Heard::Closed => Look::Done,
			Heard::Pending => Look::Nothing,
		}
	}

	waits!();

	fn leave(&mut self, _: Seat) {}

	fn write(&mut self, step: usize) {
		if step < 3 {
			self.0.publish(0, b"x", 0).unwrap();
		} else {
			self.0.finish();
		}
	}
}

struct Worker<S: Source> {
	source: S,
	wakers: Vec<Option<Waker>>,
	/// Where each reader is, until it leaves.
	places: Vec<Option<S::Place>>,
	/// How often a reader had to look again, as something changed before it waited.
	refused: usize,
	/// How many saw the end.
	done: usize,
}

/// A reader's seat, which it gives back also if it is canceled.
struct Sitting<S: Source> {
	worker: Rc<RefCell<Worker<S>>>,
	seat: Option<Seat>,
	index: usize,
}

impl<S: Source> Drop for Sitting<S> {
	fn drop(&mut self) {
		let mut worker = self.worker.borrow_mut();
		worker.source.leave(self.seat.take().unwrap());
		worker.places[self.index] = None;
	}
}

async fn let_others_run() {
	let mut is_back = false;
	poll_fn(|cx| {
		if is_back {
			return Poll::Ready(());
		}
		is_back = true;
		cx.waker().wake_by_ref();
		Poll::Pending
	})
	.await;
}

async fn read<S: Source>(sitting: Sitting<S>, is_careless: bool) {
	let (worker, index) = (&sitting.worker, sitting.index);
	loop {
		let mut epoch = worker.borrow_mut().source.epoch();
		loop {
			let mut worker = worker.borrow_mut();
			let mut place = worker.places[index].take().unwrap();
			let look = worker.source.look(&mut place);
			worker.places[index] = Some(place);
			match look {
				Look::Got(_) => {}
				Look::Done => {
					worker.done += 1;
					return;
				}
				Look::Nothing => break,
			}
		}
		let_others_run().await;
		if is_careless {
			epoch = worker.borrow_mut().source.epoch();
		}
		let mut is_parked = false;
		poll_fn(|cx| {
			if is_parked {
				return Poll::Ready(());
			}
			let mut worker = worker.borrow_mut();
			is_parked = worker.source.park(sitting.seat.as_ref().unwrap(), epoch, index as u64);
			if !is_parked {
				worker.refused += 1;
				return Poll::Ready(());
			}
			worker.wakers[index] = Some(cx.waker().clone());
			Poll::Pending
		})
		.await;
	}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Event {
	Task(TaskStep),
	Write,
}

/// A writer that stops after so many steps, and 2 readers, one of which may go away.
struct Turns<S> {
	/// How many steps of the source's writer are over before the readers come.
	before: usize,
	steps: usize,
	cancels: usize,
	is_careless: bool,
	source: std::marker::PhantomData<S>,
}

struct Seen<S: Source> {
	tasks: Tasks<'static>,
	worker: Rc<RefCell<Worker<S>>>,
}

impl<S: Source> History for Turns<S> {
	type Event = Event;
	type Observation = Seen<S>;

	fn events(&self, history: &[Event], seen: &Seen<S>, out: &mut Vec<Event>) {
		let taken: Vec<TaskStep> = history
			.iter()
			.filter_map(|event| match event {
				Event::Task(step) => Some(*step),
				Event::Write => None,
			})
			.collect();
		let mut steps = Vec::new();
		seen.tasks.offer_with_cancels(&taken, self.cancels, &mut steps);
		out.extend(steps.into_iter().map(Event::Task));
		if history.len() - taken.len() < self.steps {
			out.push(Event::Write);
		}
	}

	fn replay(&self, history: &[Event], _: &mut ReplayCx) -> Result<Seen<S>, Disabled> {
		let mut source = S::new();
		(0..self.before).for_each(|step| source.write(step));
		let seats = [source.sit(), source.sit()];
		let places = seats.iter().map(|_| Some(source.place())).collect();
		let worker = Rc::new(RefCell::new(Worker {
			source,
			wakers: vec![None; 2],
			places,
			refused: 0,
			done: 0,
		}));
		let mut tasks = Tasks::new();
		for (index, seat) in seats.into_iter().enumerate() {
			let sitting = Sitting {
				worker: worker.clone(),
				seat: Some(seat),
				index,
			};
			tasks.spawn(read(sitting, self.is_careless));
		}
		let mut written = self.before;
		for event in history {
			match event {
				Event::Task(step) => tasks.apply(*step)?,
				Event::Write => {
					let mut worker = worker.borrow_mut();
					worker.source.write(written);
					written += 1;
					while let Some(task) = worker.source.woken() {
						// One that left is owed nothing any more.
						if let Some(waker) = worker.wakers[task as usize].take() {
							waker.wake();
						}
					}
				}
			}
		}
		Ok(Seen { tasks, worker })
	}

	fn invariant(&self, _: &Seen<S>) -> Result<(), &'static str> {
		Ok(())
	}

	/// Once nobody has anything to do, no reader waits for something that is there.
	fn quiet(&self, seen: &Seen<S>) -> Result<(), &'static str> {
		let mut worker = seen.worker.borrow_mut();
		for index in 0..2 {
			// One that is done or canceled has none.
			let Some(mut place) = worker.places[index].take() else { continue };
			let look = worker.source.look(&mut place);
			worker.places[index] = Some(place);
			if look != Look::Nothing {
				return Err("Stranded");
			}
		}
		Ok(())
	}
}

fn turns<S: Source>(before: usize, steps: usize, cancels: usize, is_careless: bool) -> Turns<S> {
	Turns {
		before,
		steps,
		cancels,
		is_careless,
		source: std::marker::PhantomData,
	}
}

/// The step of each source's writer that ends it.
const LAST: usize = 3;

/// For up to `most` steps of a writer, whichever come first. It also stops after each of them, as a later one would wake
/// whoever was forgotten.
fn nobody_is_stranded<S: Source>(most: usize, cancels: usize) {
	for before in 0..=LAST {
		for steps in 0..=most.min(LAST + 1 - before) {
			let report = klaw::history(turns::<S>(before, steps, cancels, false))
				.max_depth(40)
				.audit()
				.check()
				.unwrap();
			assert_eq!(report.stats.refused, 0);
		}
	}
	let done = klaw::history(turns::<S>(LAST, 1, 0, false))
		.max_depth(40)
		.find(|_, seen| seen.worker.borrow().done == 2)
		.unwrap();
	assert!(done.is_some(), "no two readers ever saw the end");
	for before in 0..=LAST {
		let found = klaw::history(turns::<S>(before, 1, 0, false))
			.max_depth(40)
			.find(|_, seen| seen.worker.borrow().refused > 0)
			.unwrap();
		assert!(found.is_some(), "no reader ever had to look again, so this shows nothing");
		// And without the epoch that is a reader that waits forever.
		let error = klaw::history(turns::<S>(before, 1, 0, true)).max_depth(40).check().unwrap_err();
		assert_eq!(error.rule(), Some("Stranded"));
	}
}

#[test]
fn a_tracks_readers_are_woken() {
	nobody_is_stranded::<Groups>(3, 0);
}

#[test]
fn a_reader_that_leaves_takes_no_wake_along() {
	nobody_is_stranded::<Groups>(2, 1);
}

#[test]
fn the_readers_of_times_are_woken() {
	nobody_is_stranded::<Stamps>(3, 0);
}

#[test]
fn listeners_are_woken() {
	nobody_is_stranded::<Datagrams>(3, 0);
}

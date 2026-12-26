//! Linearize the real word operations separately from the two syscalls.
//! An unrelated completion can leave a wait armed across arbitrarily many turns.
use super::*;
use klaw::{Disabled, Explore, Fair, Machine, Property};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
enum Worker {
	Poll,
	Commit,
	Enter,
	Sleep,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
enum Futex {
	Idle,
	Queued,
	Complete,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
struct Park {
	worker: Worker,
	wait: Futex,
	word: u32,
	kick: bool,
	owed: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
enum Step {
	Run,
	Notify,
	Kick,
	Interrupt,
}

impl Machine for Park {
	type Event = Step;
	type Output = ();

	fn step(&mut self, event: Step, _: &mut Vec<()>) -> Result<(), Disabled> {
		use Worker::*;
		let unpark = Unpark::new(Arc::default());
		unpark.word.store(self.word, Ordering::Relaxed);
		match event {
			Step::Notify => {
				self.kick |= unpark.notify();
				self.owed = true;
			}
			Step::Kick => {
				self.kick = false;
				if self.wait == Futex::Queued {
					self.wait = Futex::Complete;
				}
			}
			Step::Interrupt => {
				unpark.word.store(RUNNING, Ordering::Release);
				self.worker = Poll;
			}
			Step::Run => {
				self.worker = match self.worker {
					Poll => {
						unpark.word.swap(RUNNING, Ordering::AcqRel);
						self.owed = false;
						if self.wait == Futex::Complete {
							self.wait = Futex::Idle;
						}
						Commit
					}
					Commit if unpark.try_park() => Enter,
					Commit => Poll,
					Enter => {
						// FUTEX_WAIT atomically compares and enqueues. A mismatch posts EAGAIN.
						if self.wait == Futex::Idle {
							self.wait = if self.word == PARKED {
								Futex::Queued
							} else {
								Futex::Complete
							};
						}
						Sleep
					}
					Sleep => {
						assert_eq!(self.wait, Futex::Complete);
						unpark.word.store(RUNNING, Ordering::Release);
						Poll
					}
				}
			}
		}
		self.word = unpark.word.load(Ordering::Acquire);
		Ok(())
	}
}

impl Explore for Park {
	fn events(&self, out: &mut Vec<Step>) {
		out.push(Step::Notify);
		if self.kick {
			out.push(Step::Kick);
		}
		if self.worker == Worker::Sleep {
			out.push(Step::Interrupt);
			if self.wait != Futex::Complete {
				return;
			}
		}
		out.push(Step::Run);
	}
}

impl Fair for Park {
	type Class = Step;
	fn fairness(&self, event: &Step) -> Option<Step> {
		match event {
			Step::Run | Step::Kick => Some(*event),
			_ => None,
		}
	}
	fn strong(_: &Step) -> bool {
		false
	}
}

#[test]
fn every_remote_wake_reaches_a_poll() {
	let initial = Park {
		worker: Worker::Poll,
		wait: Futex::Idle,
		word: RUNNING,
		kick: false,
		owed: false,
	};
	klaw::checker(initial)
		.exact()
		.live(&[Property::leads_to("Repoll", |s: &Park| s.owed, |s| !s.owed)])
		.unwrap();
	for (worker, wait, kick) in [
		(Worker::Commit, Futex::Idle, false),
		(Worker::Enter, Futex::Idle, true),
		(Worker::Sleep, Futex::Complete, false),
		(Worker::Sleep, Futex::Queued, true),
		(Worker::Enter, Futex::Queued, true),
	] {
		assert!(
			klaw::checker(initial)
				.exact()
				.find(|s, _| s.owed && (s.worker, s.wait, s.kick) == (worker, wait, kick))
				.unwrap()
				.is_some()
		);
	}
}

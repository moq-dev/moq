//! Linearize the real word operations separately from the two syscalls.
//! An unrelated completion can leave a wait armed across arbitrarily many turns.
use super::*;
use klaw::{Disabled, Fair, Fairness, Machine, Property};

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

	fn step(&self, event: Step, cx: &mut klaw::Step<'_, Self>) -> Result<(), Disabled> {
		let next = cx.mutate();
		use Worker::*;
		let unpark = Unpark::new(Arc::default());
		unpark.word.store(next.word, Ordering::Relaxed);
		match event {
			Step::Notify => {
				next.kick |= unpark.notify();
				next.owed = true;
			}
			Step::Kick => {
				next.kick = false;
				if next.wait == Futex::Queued {
					next.wait = Futex::Complete;
				}
			}
			Step::Interrupt => {
				unpark.word.store(RUNNING, Ordering::Release);
				next.worker = Poll;
			}
			Step::Run => {
				next.worker = match next.worker {
					Poll => {
						unpark.word.swap(RUNNING, Ordering::AcqRel);
						next.owed = false;
						if next.wait == Futex::Complete {
							next.wait = Futex::Idle;
						}
						Commit
					}
					Commit if unpark.try_park() => Enter,
					Commit => Poll,
					Enter => {
						// FUTEX_WAIT atomically compares and enqueues. A mismatch posts EAGAIN.
						if next.wait == Futex::Idle {
							next.wait = if next.word == PARKED {
								Futex::Queued
							} else {
								Futex::Complete
							};
						}
						Sleep
					}
					Sleep => {
						assert_eq!(next.wait, Futex::Complete);
						unpark.word.store(RUNNING, Ordering::Release);
						Poll
					}
				}
			}
		}
		next.word = unpark.word.load(Ordering::Acquire);
		Ok(())
	}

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
	fn fairness(&self, event: &Step, _: &Self, out: &mut Vec<Fairness<Step>>) {
		match event {
			Step::Run | Step::Kick => out.push(Fairness::Weak(*event)),
			_ => {}
		}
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
	let mut checker = klaw::checker(initial);
	for (name, worker, wait, kick) in [
		("woken before parking", Worker::Commit, Futex::Idle, false),
		("kicked before waiting", Worker::Enter, Futex::Idle, true),
		("woken asleep", Worker::Sleep, Futex::Complete, false),
		("kicked asleep", Worker::Sleep, Futex::Queued, true),
		("kicked entering an armed wait", Worker::Enter, Futex::Queued, true),
	] {
		checker = checker.cover(name, move |s| {
			s.owed && (s.worker, s.wait, s.kick) == (worker, wait, kick)
		});
	}
	checker
		.live(&[Property::leads_to("Repoll", |s: &Park| s.owed, |s| !s.owed)])
		.unwrap();
}

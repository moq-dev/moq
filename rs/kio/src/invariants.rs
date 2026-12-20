//! Poll real tasks only on a notification. Giving every task a poll after
//! every step would hide exactly the missing wake we want klaw to find.

use std::{cell::Cell, task::Poll};

use test_env::schedule::{Scenario, Signal};

use crate::{Queue, Tasks, Waiter};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
enum Fifo {
	Push,
	Pop,
	Close,
	Cancel,
}

impl Scenario for Fifo {
	fn replay(trace: &[Self], enabled: &mut Vec<Self>) -> bool {
		use Fifo::*;
		let q = Queue::bounded(1);
		let (writer, w) = Signal::new();
		let (reader, r) = Signal::new();
		let w = Waiter::new(w);
		let r = Waiter::new(r);
		let (cancelled, old) = Signal::new();
		let mut old = Some(Waiter::new(old));
		assert!(q.poll_pop(old.as_ref().unwrap()).is_pending());
		let mut pushed = 0;
		let mut popped = 0;
		let mut push = true;
		let mut pop = true;
		let mut drained = false;
		let mut writer_done = false;
		for event in trace {
			match event {
				Cancel => {
					drop(old.take());
					cancelled.take();
				}
				Close => q.close(),
				Push => {
					writer.take();
					push = match q.poll_push_with(&w, || pushed) {
						Poll::Ready(Ok(())) => {
							pushed += 1;
							writer_done = pushed == 2;
							pushed < 2
						}
						Poll::Ready(Err(_)) => {
							assert!(q.is_closed());
							writer_done = true;
							false
						}
						Poll::Pending => false,
					};
				}
				Pop => {
					reader.take();
					pop = match q.poll_pop(&r) {
						Poll::Ready(Ok(item)) => {
							assert_eq!(item, popped);
							popped += 1;
							true
						}
						Poll::Ready(Err(_)) => {
							assert!(q.is_closed());
							drained = true;
							false
						}
						Poll::Pending => false,
					};
				}
			}
			assert_eq!(pushed - popped, q.len());
			assert!(q.len() <= 1);
		}
		if old.is_none() {
			assert!(!cancelled.take());
		} else {
			enabled.push(Cancel);
		}
		if !q.is_closed() {
			enabled.push(Close);
		}
		if !writer_done && (push || writer.take()) {
			enabled.push(Push);
		}
		if !drained && (pop || reader.take()) {
			enabled.push(Pop);
		}
		drained && popped == pushed && writer_done
	}
}

#[test]
fn capacity_one_drains_and_releases_both_sides() {
	use Fifo::*;
	Fifo::check(
		&[Push, Push, Pop, Push, Close, Pop, Pop],
		&[&[Pop, Cancel, Close, Pop], &[Push, Push, Close, Push]],
	);
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
enum Task {
	Wake,
	Stale,
	Pass,
}

impl Scenario for Task {
	fn replay(trace: &[Self], enabled: &mut Vec<Self>) -> bool {
		use Task::*;
		let (parent, waker) = Signal::new();
		let waiter = Waiter::new(waker);
		let child = Cell::new(None);
		let mut tasks = Tasks::new();
		let insert = || {
			|waiter: &Waiter| {
				child.set(Some(waiter.waker().clone()));
				Poll::<()>::Pending
			}
		};
		let old = tasks.insert(insert());
		assert!(tasks.poll(&waiter).is_pending());
		let stale = child.take().unwrap();
		assert!(tasks.remove(old).is_some());
		let new = tasks.insert(insert());
		assert!(tasks.remove(old).is_none());
		assert!(tasks.poll(&waiter).is_pending());
		let live = child.take().unwrap();
		parent.take();
		let mut owed = false;
		for step in trace {
			match step {
				Wake => {
					live.wake_by_ref();
					owed = true;
				}
				Stale => stale.wake_by_ref(),
				Pass => {
					assert!(parent.take());
					assert!(tasks.poll(&waiter).is_pending());
					assert!(child.take().is_some());
					owed = false;
				}
			}
		}
		if !trace.contains(&Wake) {
			enabled.push(Wake);
		}
		if !trace.contains(&Stale) {
			enabled.push(Stale);
		}
		if parent.take() {
			enabled.push(Pass);
		}
		assert!(tasks.remove(new).is_some());
		assert!(tasks.is_empty());
		trace.contains(&Wake) && !owed
	}
}

#[test]
fn stale_wake_cannot_cancel_a_reused_slot() {
	use Task::*;
	Task::check(&[Stale, Wake, Pass], &[&[Wake, Pass, Stale, Pass]]);
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
enum Deferred {
	Drain,
	Replace,
	Release,
	Wake,
}

impl Scenario for Deferred {
	fn replay(trace: &[Self], enabled: &mut Vec<Self>) -> bool {
		use Deferred::*;
		let (old, first) = Signal::new();
		let (current, second) = Signal::new();
		let mut park = crate::Park::default();
		let mut list = crate::WaiterList::new();
		assert!(
			park.poll(&std::task::Context::from_waker(&first), |waiter| {
				waiter.register(&mut list);
				Poll::<()>::Pending
			})
			.is_pending()
		);
		let mut hold = Some(crate::hold());
		let mut replaced = false;
		let mut delivered = false;
		for step in trace {
			match step {
				Drain => {
					let _inner = crate::hold();
					list.wake();
				}
				Replace => {
					replaced = true;
					assert!(
						park.poll(&std::task::Context::from_waker(&second), |waiter| {
							waiter.register(&mut list);
							waiter.register(&mut list);
							Poll::<()>::Pending
						})
						.is_pending()
					);
				}
				Release => {
					drop(hold.take());
					// A weak wake taken by an earlier drain dies with the old park.
					assert_eq!(old.take(), !replaced);
				}
				Wake => {
					assert!(current.take());
					delivered = true;
				}
			}
			if hold.is_some() {
				assert!(!old.take() && !current.take());
			}
		}
		if !replaced {
			enabled.push(Replace);
		}
		if !list.is_empty() {
			enabled.push(Drain);
		}
		if hold.is_some() && trace.contains(&Drain) {
			enabled.push(Release);
		}
		if current.take() {
			enabled.push(Wake);
		}
		delivered
	}
}

#[test]
fn replacing_a_park_during_a_held_drain_wakes_the_new_task() {
	use Deferred::*;
	Deferred::check(
		&[Drain, Replace, Drain, Release, Wake],
		&[
			&[Replace, Drain, Release, Wake],
			&[Drain, Release, Replace, Drain, Wake],
		],
	);
}

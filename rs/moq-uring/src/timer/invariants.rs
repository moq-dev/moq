use super::*;
use test_env::schedule::{Scenario, Signal};

#[derive(Clone, Copy, Debug, Hash, Eq, PartialEq)]
enum Step {
	Park,
	Arm,
	Cancel,
	Expire,
	Poll,
}

impl Scenario for Step {
	fn replay(trace: &[Self], enabled: &mut Vec<Self>) -> bool {
		use Step::*;
		let queue = Deadlines::new(Instant::ZERO);
		let metrics = crate::metrics::Metrics::default();
		let mut timer = Timer::from_queue(&queue, metrics.counters().clone());
		let (worker, waker) = Signal::new();
		let owner = kio::Waiter::new(waker);
		let (task, waker) = Signal::new();
		let waiter = kio::Waiter::new(waker);
		let earlier = Instant::ZERO.saturating_add(std::time::Duration::from_nanos(1));
		timer.set(Some(Instant::ZERO.saturating_add(std::time::Duration::from_nanos(2))));
		assert!(timer.poll(&waiter).is_pending());
		let mut timeout = None;
		for step in trace {
			match step {
				Park => {
					worker.take();
					timeout = queue.park(&owner);
				}
				Arm => timer.set(Some(earlier)),
				Cancel => timer.set(None),
				Expire => {
					assert_eq!(timeout, Some(earlier));
					queue.advance(earlier);
				}
				Poll => {
					assert!(task.take());
					assert!(timer.poll(&waiter).is_ready());
				}
			}
		}
		let done = trace.contains(&Poll) || trace.contains(&Cancel);
		if !done {
			if !trace.contains(&Arm) {
				enabled.push(Arm);
			} else if !trace.contains(&Expire) {
				enabled.push(Cancel);
				if timeout == Some(earlier) {
					enabled.push(Expire);
				}
			}
			if !trace.contains(&Park) || worker.take() {
				enabled.push(Park);
			}
			if task.take() {
				enabled.push(Poll);
			}
		}
		drop(timer);
		assert!(queue.next().is_none());
		let snap = metrics.snapshot();
		assert_eq!(snap.timers_armed, snap.timers_fired + snap.timers_cancelled);
		assert_eq!(snap.timers_fired, u64::from(trace.contains(&Expire)));
		done
	}
}

#[test]
fn earlier_arm_cannot_sleep_until_the_old_timeout() {
	use Step::*;
	Step::check(
		&[Park, Arm, Park, Expire, Poll],
		&[&[Arm, Park, Expire, Poll], &[Park, Arm, Cancel]],
	);
}

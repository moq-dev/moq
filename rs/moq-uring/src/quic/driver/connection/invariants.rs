use super::*;
use test_env::schedule::{Scenario, Signal};

#[derive(Clone, Copy, Debug, Hash, Eq, PartialEq)]
enum Step {
	Publish,
	Kill,
	Observe,
}

impl Scenario for Step {
	fn replay(trace: &[Self], enabled: &mut Vec<Self>) -> bool {
		use Step::*;
		let mut state = State::new();
		let (driver, w) = Signal::new();
		let driver_wait = kio::Waiter::new(w);
		let (closed, w) = Signal::new();
		let closed_wait = kio::Waiter::new(w);
		driver_wait.register(&mut state.driver);
		closed_wait.register(&mut state.closed_waiters);
		for step in trace {
			match step {
				Publish => state.publish(Error::TimedOut),
				Kill => state.kill(Error::Io("gone".into())),
				Observe => {
					assert!(closed.take());
					assert!(driver.take());
				}
			}
			assert_eq!(matches!(state.published(), Some(Error::TimedOut)), trace[0] == Publish);
		}
		for event in [Publish, Kill] {
			if !trace.contains(&event) {
				enabled.push(event);
			}
		}
		if !trace.contains(&Observe) && closed.take() && driver.take() {
			enabled.push(Observe);
		}
		assert_eq!(matches!(state.end, End::Dead(_)), trace.contains(&Kill));
		trace.contains(&Observe)
	}
}

#[test]
fn first_end_wakes_driver_and_handles() {
	use Step::*;
	Step::check(&[Kill, Publish, Observe], &[&[Publish, Observe, Kill]]);
}

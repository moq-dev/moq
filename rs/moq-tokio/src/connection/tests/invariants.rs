use super::*;
use test_env::schedule::{Scenario, Signal};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
enum Step {
	Retry,
	Abort,
	Finish,
	DropLoop,
	Read,
}

impl Scenario for Step {
	fn replay(trace: &[Self], enabled: &mut Vec<Self>) -> bool {
		use Step::*;
		let shared = shared();
		let monitor = Monitor {
			state: shared.state.consume(),
			last_presence: Default::default(),
		};
		let (signal, waker) = Signal::new();
		let waiter = kio::Waiter::new(waker);
		let mut revision = monitor.state().revision;
		assert!(monitor.poll_state(&waiter, revision).is_pending());
		let mut loop_state = Some(shared);
		let mut ended = false;
		let error = Error::MoqNet(moq_net::Error::Closed);
		for step in trace {
			match step {
				Retry => loop_state.as_ref().unwrap().retrying(&error),
				Abort => {
					*loop_state.as_ref().unwrap().closed.lock().unwrap() = CloseState::Closed(moq_net::Error::Closed)
				}
				Finish => loop_state.as_ref().unwrap().end(Some(error.clone())),
				DropLoop => drop(loop_state.take()),
				Read => {
					assert!(signal.take());
					let Poll::Ready(Ok(next)) = monitor.poll_state(&waiter, revision) else {
						panic!("lost revision")
					};
					assert!(next.revision > revision);
					revision = next.revision;
					ended = matches!(next.phase, Phase::Closed { .. });
					assert_eq!(monitor.poll_state(&waiter, revision).is_ready(), ended);
				}
			}
		}
		if let Some(shared) = &loop_state {
			enabled.push(DropLoop);
			if !trace.contains(&Finish) {
				for event in [Retry, Abort, Finish] {
					if !trace.contains(&event) {
						enabled.push(event);
					}
				}
			} else if let Lifecycle::Closed(failure) = &shared.state.read().lifecycle {
				assert_eq!(failure.is_none(), trace.contains(&Abort));
			}
		}
		if !ended && signal.take() {
			enabled.push(Read);
		}
		ended && loop_state.is_none() && monitor.state().revision == revision
	}
}

#[test]
fn an_outliving_monitor_observes_one_terminal_revision() {
	use Step::*;
	Step::check(
		&[Retry, Read, Abort, Finish, Read, DropLoop],
		&[&[Retry, DropLoop, Read], &[Finish, DropLoop, Read]],
	);
}

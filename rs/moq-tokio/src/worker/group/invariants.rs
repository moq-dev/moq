use super::*;
use std::task::Context;
use test_env::schedule::{Scenario, Signal};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
enum Step {
	Subscribe(usize),
	Check(usize),
	Poll(usize),
	Cancel,
	Exit,
}

impl Scenario for Step {
	fn replay(trace: &[Self], enabled: &mut Vec<Self>) -> bool {
		use Step::*;
		let group = Arc::new(Shared {
			split_polls: true,
			..Default::default()
		});
		let mut guard = Some(CancelOnDrop(group.clone()));
		let mut waiting = [(); 2].map(|_| Box::pin(group.stopped()));
		let wakes = [(); 2].map(|_| Signal::new());
		let mut done = [false; 2];
		let mut stopped = false;
		for step in trace {
			match *step {
				Subscribe(i) | Check(i) | Poll(i) => {
					let (signal, waker) = &wakes[i];
					assert!(matches!(step, Subscribe(_)) || signal.take());
					done[i] = waiting[i].as_mut().poll(&mut Context::from_waker(waker)).is_ready();
					if done[i] {
						assert!(stopped && !matches!(step, Subscribe(_)));
					}
				}
				Cancel => {
					group.cancel();
					stopped = true;
				}
				Exit => {
					drop(guard.take());
					stopped = true;
				}
			}
		}
		for event in [Cancel, Exit] {
			if !trace.contains(&event) {
				enabled.push(event);
			}
		}
		for i in 0..2 {
			if !trace.contains(&Subscribe(i)) {
				enabled.push(Subscribe(i));
			} else if !done[i] && wakes[i].0.take() {
				enabled.push(if trace.contains(&Check(i)) { Poll(i) } else { Check(i) });
			}
		}
		done == [true; 2]
	}
}

#[test]
fn member_exit_and_explicit_stop_release_every_sibling() {
	use Step::*;
	Step::check(
		&[Subscribe(0), Cancel, Check(0)],
		&[
			&[Subscribe(0), Check(0), Exit, Poll(0)],
			&[
				Subscribe(0),
				Check(0),
				Poll(0),
				Subscribe(1),
				Check(1),
				Poll(1),
				Exit,
				Poll(0),
				Cancel,
				Poll(1),
			],
			&[Cancel, Exit, Subscribe(1), Check(1), Subscribe(0), Check(0)],
		],
	);
}

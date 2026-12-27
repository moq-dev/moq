use super::*;
use klaw::Tasks;
use test_env::schedule::Scenario;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
enum Step {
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
		let mut tasks = Tasks::new();
		let members = [(); 2].map(|_| tasks.spawn(group.stopped()));
		let mut stopped = false;
		for step in trace {
			match *step {
				Poll(i) => {
					let done = tasks.poll(members[i]).unwrap().is_ready();
					assert!(!done || stopped);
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
		enabled.extend((0..2).filter(|&i| tasks.is_ready(members[i])).map(Poll));
		tasks.all_done()
	}
}

#[test]
fn member_exit_and_explicit_stop_release_every_sibling() {
	use Step::*;
	Step::check(
		&[Poll(0), Cancel, Poll(0)],
		&[
			&[Poll(0), Poll(0), Exit, Poll(0)],
			&[
				Poll(0),
				Poll(0),
				Poll(0),
				Poll(1),
				Poll(1),
				Poll(1),
				Exit,
				Poll(0),
				Cancel,
				Poll(1),
			],
			&[Cancel, Exit, Poll(1), Poll(1), Poll(0), Poll(0)],
		],
	);
}

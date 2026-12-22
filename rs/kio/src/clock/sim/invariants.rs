use super::*;
use test_env::schedule::{Scenario, Signal};

#[test]
fn completion_can_wake_an_inline_joiner() {
	thread_local! {
		static JOIN: RefCell<Option<JoinHandle<()>>> = const { RefCell::new(None) };
	}
	struct Inline;
	impl Wake for Inline {
		fn wake(self: Arc<Self>) {
			let handle = JOIN.take().unwrap();
			assert!(handle.is_finished());
		}
	}
	run_seeded(0, async {
		let mut handle = spawn(async {});
		let waker = Waker::from(Arc::new(Inline));
		assert!(
			Pin::new(&mut handle)
				.poll(&mut Context::from_waker(&waker))
				.is_pending()
		);
		JOIN.set(Some(handle));
		idle().await;
		assert!(JOIN.take().is_none());
	});
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
enum Step {
	Abort,
	Stop,
	Finish,
	Drive,
	Join,
}

impl Scenario for Step {
	fn replay(trace: &[Self], enabled: &mut Vec<Self>) -> bool {
		use Step::*;
		run_seeded(0, async {
			let (ready, result) = futures::channel::oneshot::channel();
			let mut ready = Some(ready);
			let mut join = spawn(async { result.await.unwrap() });
			// Take the runnable task from the simulator before yielding. klaw now
			// chooses when its executor services it or drops it at end of run.
			let mut task = Some(expect_current().spawned.borrow_mut().pop().unwrap().1);
			let (driver, waker) = Signal::new();
			let (joined, waiter) = Signal::new();
			let mut cx = Context::from_waker(&waiter);
			assert!(Pin::new(&mut join).poll(&mut cx).is_pending());
			let mut cancelled = false;
			for step in trace {
				match step {
					Abort => {
						join.abort();
						cancelled = true;
					}
					Stop => {
						drop(task.take());
						cancelled = true;
					}
					Finish => ready.take().unwrap().send(()).unwrap(),
					Drive => {
						driver.take();
						if task
							.as_mut()
							.unwrap()
							.task
							.as_mut()
							.poll(&mut Context::from_waker(&waker))
							.is_ready()
						{
							drop(task.take());
						}
					}
					Join => {
						assert!(joined.take());
						let Poll::Ready(output) = Pin::new(&mut join).poll(&mut cx) else {
							panic!("premature wake")
						};
						assert_eq!(output.is_err(), cancelled);
					}
				}
				assert_eq!(join.is_finished(), task.is_none());
			}
			if task.is_some() {
				if !trace.contains(&Abort) {
					enabled.extend([Abort, Stop]);
					if ready.is_some() {
						enabled.push(Finish);
					}
				}
				if !trace.contains(&Drive) || driver.take() {
					enabled.push(Drive);
				}
			} else if !trace.contains(&Join) && joined.take() {
				enabled.push(Join);
			}
			trace.contains(&Join)
		})
	}
}

#[test]
fn abort_and_runtime_exit_resolve_a_parked_join() {
	use Step::*;
	Step::check(
		&[Drive, Abort, Drive, Join],
		&[&[Abort, Drive, Join], &[Drive, Stop, Join], &[Finish, Drive, Join]],
	);
}

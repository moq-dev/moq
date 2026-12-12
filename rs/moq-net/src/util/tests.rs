use std::sync::{
	Arc,
	atomic::{AtomicUsize, Ordering},
};

use super::*;

#[test]
fn task_set_runs_nested_work_without_a_runtime() {
	let (tasks, task_set) = TaskSet::new();
	let completed = Arc::new(AtomicUsize::new(0));

	let nested_tasks = tasks.clone();
	let outer_completed = completed.clone();
	tasks.push(move |_: &kio::Waiter| {
		outer_completed.fetch_add(1, Ordering::SeqCst);

		let inner_completed = outer_completed.clone();
		nested_tasks.push(move |_: &kio::Waiter| {
			inner_completed.fetch_add(1, Ordering::SeqCst);
			Poll::Ready(())
		});
		Poll::Ready(())
	});
	drop(tasks);

	futures::executor::block_on(task_set.run());
	assert_eq!(completed.load(Ordering::SeqCst), 2);
}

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

proptest::proptest! {
	/// Range IDs can arrive in any order, be retuned, or disappear before another is added.
	#[test]
	fn range_edits_match_an_ordered_map(edits in proptest::collection::vec((0u64..8, proptest::option::of(0u8..10)), 0..64)) {
		let mut ids = ById::default();
		let mut tree = std::collections::BTreeMap::new();
		for (key, value) in edits {
			if let Some(value) = value {
				ids.insert(key, value);
				tree.insert(key, value);
			} else {
				assert_eq!(ids.remove(&key), tree.remove(&key));
			}
			assert_eq!(ids.len(), tree.len());
			assert_eq!(ids.get(&key), tree.get(&key));
			assert!(ids.iter().eq(&tree));
		}
	}
}

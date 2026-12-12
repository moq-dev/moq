use super::*;

#[test]
fn weak_indexes_remove_final_owners_without_losing_replacements() {
	let pool = cache::Pool::unbounded();
	let account = cache::Track::new(pool.clone(), Default::default(), Default::default(), kio::Weak::new());
	let charge = account.charge();
	let baseline = pool.used();
	let contents = Contents::default();
	let old = Content::new(&charge, None);
	contents.insert(7, &old, &charge);
	let current = Content::new(&charge, None);
	contents.insert(7, &current, &charge);
	drop(old);
	assert!(Arc::ptr_eq(&contents.get(7).unwrap(), &current));
	let mut frames = Vec::new();
	for index in 0..1024 {
		frames.push(
			current
				.row(
					Spec {
						key: Key::Frame(index),
						size: 0,
						inflated: None,
					},
					Input::Whole(Bytes::new().into()),
					&charge,
					None,
				)
				.unwrap(),
		);
	}
	assert_eq!(current.cost().0, 1024);
	// Unordered final releases exercise removal while other weak rows remain.
	for index in (0..512).rev() {
		frames.swap_remove(index);
	}
	assert_eq!(current.cost().0, 512);
	drop(frames);
	assert_eq!(current.cost().0, 0);
	assert_eq!(current.state.lock().unwrap().allocation_size(), 0);
	drop(current);
	assert!(contents.get(7).is_none());
	assert_eq!(
		pool.used(),
		baseline,
		"frame and group weak indexes own no dead history"
	);
}

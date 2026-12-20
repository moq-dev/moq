use super::*;

#[test]
fn stuck_futex_keeps_its_word_alive() {
	let worker = match Worker::new(Config::default()) {
		Ok(worker) => worker,
		Err(Error::Unsupported(_)) if std::env::var_os("CI_STRICT").is_none() => return,
		Err(err) => panic!("{err}"),
	};
	let word = std::sync::Arc::downgrade(&worker.shared.unpark);
	let key = worker.shared.insert(Op::FutexWait {
		word: worker.shared.unpark.clone(),
	});
	// Simulate the residual slab on teardown without leaking it or giving a pointer to the kernel.
	let residual = worker.shared.ops.borrow_mut().remove(key as usize);
	drop(worker);
	assert!(word.upgrade().is_some());
	drop(residual);
	assert!(word.upgrade().is_none());
}

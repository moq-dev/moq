// Fields drop in order. Release the connection before waking tasks that can lock it inline.
pub(crate) struct MutexGuard<'a, T> {
	guard: std::sync::MutexGuard<'a, T>,
	_hold: kio::Hold,
}

impl<'a, T> MutexGuard<'a, T> {
	fn new(guard: std::sync::MutexGuard<'a, T>) -> Self {
		Self {
			guard,
			_hold: kio::hold(),
		}
	}
}

impl<T> std::ops::Deref for MutexGuard<'_, T> {
	type Target = T;
	fn deref(&self) -> &T {
		&self.guard
	}
}

impl<T> std::ops::DerefMut for MutexGuard<'_, T> {
	fn deref_mut(&mut self) -> &mut T {
		&mut self.guard
	}
}

/// A connection mutex that fails immediately if a holder poisoned it.
#[derive(Debug)]
pub(crate) struct Mutex<T>(std::sync::Mutex<T>);

impl<T> Mutex<T> {
	pub(crate) fn new(value: T) -> Self {
		Self(std::sync::Mutex::new(value))
	}

	pub(crate) fn lock(&self) -> MutexGuard<'_, T> {
		MutexGuard::new(self.0.lock().unwrap())
	}

	/// The lock if no one holds it and no holder panicked, for a report that must never wait.
	pub(crate) fn try_lock(&self) -> Option<MutexGuard<'_, T>> {
		self.0.try_lock().ok().map(MutexGuard::new)
	}

	/// The lock for a drop's cleanup, or `None` once a holder panicked.
	///
	/// A drop can run while that panic's victims unwind, where a second panic aborts the process,
	/// and a poisoned connection has no driver left to act on the cleanup anyway.
	pub(crate) fn lock_for_drop(&self) -> Option<MutexGuard<'_, T>> {
		self.0.lock().ok().map(MutexGuard::new)
	}

	/// The guard a panicked holder left behind, or `None` while the value is intact.
	///
	/// Only for waking waiters, so they reach the poisoned [`lock`](Self::lock) instead of hanging.
	pub(crate) fn poisoned(&self) -> Option<MutexGuard<'_, T>> {
		self.0
			.lock()
			.err()
			.map(std::sync::PoisonError::into_inner)
			.map(MutexGuard::new)
	}
}

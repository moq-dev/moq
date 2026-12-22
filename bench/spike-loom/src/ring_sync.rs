//! `loom`'s primitives, plus the three `moq-net` builds on: std's `OnceLock` (a release store
//! and an acquire load over a cell, as std's is) and kio's `Waiter` and `WaiterList`.

pub(super) use loom::{
	sync::{
		Arc, Mutex,
		atomic::{AtomicBool, AtomicUsize, Ordering},
	},
	thread::ThreadId,
};
pub(super) use std::task::Waker;

pub(super) fn thread_id() -> ThreadId {
	loom::thread::current().id()
}

pub(super) fn wake(waker: Waker) {
	waker.wake();
}

pub(super) struct OnceLock<T> {
	set: AtomicBool,
	value: loom::cell::UnsafeCell<Option<T>>,
}

// SAFETY: one writer sets `value` once, before the release store readers acquire.
unsafe impl<T: Send + Sync> Sync for OnceLock<T> {}
// SAFETY: it owns its `T`.
unsafe impl<T: Send> Send for OnceLock<T> {}

impl<T> OnceLock<T> {
	pub(super) fn new() -> Self {
		Self {
			set: AtomicBool::new(false),
			value: loom::cell::UnsafeCell::new(None),
		}
	}

	pub(super) fn set(&self, value: T) -> Result<(), T> {
		// SAFETY: only the writer calls this, and only on an empty slot, which nobody reads.
		self.value.with_mut(|slot| unsafe { *slot = Some(value) });
		self.set.store(true, Ordering::Release);
		Ok(())
	}

	pub(super) fn get(&self) -> Option<&T> {
		if !self.set.load(Ordering::Acquire) {
			return None;
		}
		// SAFETY: set, so nobody writes it again while it is shared.
		self.value.with(|slot| unsafe { (*slot).as_ref() })
	}

	pub(super) fn take(&mut self) -> Option<T> {
		// SAFETY: exclusive.
		self.value.with_mut(|slot| unsafe { (*slot).take() })
	}
}

pub(super) struct Waiter(pub(super) Waker);

impl Waiter {
	pub(super) fn waker(&self) -> &Waker {
		&self.0
	}

	pub(super) fn register(&self, list: &mut WaiterList) {
		if !list.0.iter().any(|waker| waker.will_wake(&self.0)) {
			list.0.push(self.0.clone());
		}
	}
}

pub(super) struct WaiterList(Vec<Waker>);

impl WaiterList {
	pub(super) fn new() -> Self {
		Self(Vec::new())
	}

	pub(super) fn take(&mut self) -> Self {
		Self(std::mem::take(&mut self.0))
	}

	pub(super) fn wake(&mut self) {
		for waker in self.0.drain(..) {
			waker.wake();
		}
	}
}

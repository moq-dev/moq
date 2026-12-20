use std::{
	fmt,
	ops::{Deref, DerefMut},
	sync::Arc,
};

use crate::order;
use parking_lot::{Mutex as ParkingMutex, MutexGuard as ParkingMutexGuard};

/// A cloneable, non-poisoning mutex wrapper.
///
/// Poisoning is ignored so a panic while the lock is held does not poison shared state.
///
/// The handle is `Send + Sync` exactly when `T: Send`.
///
/// ```compile_fail,E0277
/// fn require_send<T: Send>() {}
/// require_send::<kio::Lock<std::rc::Rc<()>>>();
/// ```
///
/// ```compile_fail,E0277
/// fn require_sync<T: Sync>() {}
/// require_sync::<kio::Lock<std::rc::Rc<()>>>();
/// ```
pub struct Lock<T> {
	inner: Arc<ParkingMutex<T>>,
	/// Part of the lock's class for the debug lock-order checker.
	site: order::Site,
}

crate::channel::handle_traits!(Lock { inner, site });

impl<T> Lock<T> {
	/// Wrap a value.
	#[cfg_attr(debug_assertions, track_caller)]
	pub fn new(value: T) -> Self {
		Self {
			inner: Arc::new(ParkingMutex::new(value)),
			site: order::Site::caller(std::any::type_name::<T>()),
		}
	}

	/// Lock the state, blocking until it is free.
	#[cfg_attr(debug_assertions, track_caller)]
	pub fn lock(&self) -> LockGuard<'_, T> {
		let held = order::acquire(&self.site);
		LockGuard {
			inner: self.inner.lock(),
			_held: held,
		}
	}

	/// Whether both handles point at the same state.
	pub fn is_clone(&self, other: &Self) -> bool {
		Arc::ptr_eq(&self.inner, &other.inner)
	}
}

impl<T> Clone for Lock<T> {
	fn clone(&self) -> Self {
		Self {
			inner: self.inner.clone(),
			site: self.site.clone(),
		}
	}
}

impl<T: Default> Default for Lock<T> {
	#[cfg_attr(debug_assertions, track_caller)]
	fn default() -> Self {
		Self::new(T::default())
	}
}

impl<T: fmt::Debug> fmt::Debug for Lock<T> {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self.inner.try_lock() {
			Some(guard) => f.debug_tuple("Lock").field(&*guard).finish(),
			None => f.debug_tuple("Lock").field(&"<locked>").finish(),
		}
	}
}

/// A guard providing access to a locked value.
pub struct LockGuard<'a, T> {
	inner: ParkingMutexGuard<'a, T>,
	_held: order::Held,
}

/// An inline, non-poisoning mutex with lock-order checking.
///
/// The mutex is `Send + Sync` exactly when `T: Send`.
///
/// ```compile_fail,E0277
/// fn require_send<T: Send>() {}
/// require_send::<kio::Mutex<std::rc::Rc<()>>>();
/// ```
///
/// ```compile_fail,E0277
/// fn require_sync<T: Sync>() {}
/// require_sync::<kio::Mutex<std::rc::Rc<()>>>();
/// ```
pub struct Mutex<T> {
	inner: ParkingMutex<T>,
	/// Part of the lock's class for the debug lock-order checker.
	site: order::Site,
}

impl<T> Mutex<T> {
	/// Wrap a value.
	#[cfg_attr(debug_assertions, track_caller)]
	pub fn new(value: T) -> Self {
		Self {
			inner: ParkingMutex::new(value),
			site: order::Site::caller(std::any::type_name::<T>()),
		}
	}

	/// Lock the state, blocking until it is free.
	#[cfg_attr(debug_assertions, track_caller)]
	pub fn lock(&self) -> MutexGuard<'_, T> {
		let held = order::acquire(&self.site);
		MutexGuard {
			inner: self.inner.lock(),
			_held: held,
		}
	}

	/// Get mutable access without locking.
	pub fn get_mut(&mut self) -> &mut T {
		self.inner.get_mut()
	}
}

impl<T: Default> Default for Mutex<T> {
	#[cfg_attr(debug_assertions, track_caller)]
	fn default() -> Self {
		Self::new(T::default())
	}
}

impl<T: fmt::Debug> fmt::Debug for Mutex<T> {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self.inner.try_lock() {
			Some(guard) => f.debug_tuple("Mutex").field(&*guard).finish(),
			None => f.debug_tuple("Mutex").field(&"<locked>").finish(),
		}
	}
}

/// A guard providing access to an inline [`Mutex`]'s value.
pub struct MutexGuard<'a, T> {
	inner: ParkingMutexGuard<'a, T>,
	_held: order::Held,
}

crate::channel::handle_traits!(Mutex { inner, site });

impl<T: fmt::Debug> fmt::Debug for MutexGuard<'_, T> {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_tuple("MutexGuard").field(&*self.inner).finish()
	}
}
impl<T> Deref for MutexGuard<'_, T> {
	type Target = T;
	fn deref(&self) -> &T {
		&self.inner
	}
}
impl<T> DerefMut for MutexGuard<'_, T> {
	fn deref_mut(&mut self) -> &mut T {
		&mut self.inner
	}
}

impl<T> std::panic::UnwindSafe for MutexGuard<'_, T> {}
impl<T> std::panic::RefUnwindSafe for MutexGuard<'_, T> {}

impl<T> std::panic::UnwindSafe for Mutex<T> {}
impl<T> std::panic::RefUnwindSafe for Mutex<T> {}

impl<T> std::panic::UnwindSafe for Lock<T> {}
impl<T> std::panic::RefUnwindSafe for Lock<T> {}
impl<T> std::panic::UnwindSafe for LockGuard<'_, T> {}
impl<T> std::panic::RefUnwindSafe for LockGuard<'_, T> {}
impl<T: fmt::Debug> fmt::Debug for LockGuard<'_, T> {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_tuple("LockGuard").field(&*self.inner).finish()
	}
}
impl<T> Deref for LockGuard<'_, T> {
	type Target = T;
	fn deref(&self) -> &T {
		&self.inner
	}
}
impl<T> DerefMut for LockGuard<'_, T> {
	fn deref_mut(&mut self) -> &mut T {
		&mut self.inner
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	#[test]
	fn send_state_does_not_have_to_be_sync() {
		fn require_send_sync(_: impl Send + Sync) {}
		require_send_sync(Lock::new(std::cell::Cell::new(1)));
	}
	#[test]
	fn a_panic_under_the_lock_leaves_it_usable() {
		let lock = Lock::new(1);
		let held = lock.clone();
		let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
			let mut guard = held.lock();
			*guard = 2;
			panic!("panic while holding the lock");
		}));
		assert!(panicked.is_err());
		assert_eq!(*lock.lock(), 2);
	}
	#[test]
	fn inline_mutex_is_send_sync_and_unwind_safe() {
		fn require<T: Send + Sync + std::panic::UnwindSafe + std::panic::RefUnwindSafe>(_: T) {}
		require(Mutex::new(std::cell::Cell::new(1)));
	}
	#[test]
	fn lock_guards_are_unwind_safe() {
		fn require<T: std::panic::UnwindSafe + std::panic::RefUnwindSafe>() {}
		require::<LockGuard<'static, i32>>();
		require::<MutexGuard<'static, i32>>();
	}
	#[test]
	fn a_panic_under_inline_mutex_leaves_it_usable() {
		let lock = Mutex::new(1);
		let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
			let mut guard = lock.lock();
			*guard = 2;
			panic!("panic while holding the lock");
		}));
		assert!(panicked.is_err());
		assert_eq!(*lock.lock(), 2);
	}
}

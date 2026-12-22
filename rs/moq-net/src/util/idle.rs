//! An early exit for a read that parked and was not woken since.
//!
//! A read that parks registers on everything that can change its answer, and each of those
//! notifies on every change. [`Idle`] parks the read through a waiter of its own, which
//! records any wake before passing it on to the task, so until one fires a repeated read
//! can answer `Pending` again without walking, and locking, everything it read before.
//!
//! Only what notifies can be trusted this way. A change the owner makes itself, which
//! notifies nothing, has to [`Idle::disarm`] the gate, or [`Idle::reopen`] it when made
//! outside the read, so the gates it nests in and the task read again.
//!
//! An owner with more than one read keys each by `K`, since one parking says nothing
//! about another.

use std::{
	sync::{
		Arc,
		atomic::{AtomicBool, Ordering},
	},
	task::{Context, Poll, Wake, Waker},
};

/// A read's parked state, and the waiter it parked on.
pub(crate) struct Idle<K = ()> {
	/// The read that last parked, while nothing has disarmed it since.
	parked: Option<K>,
	woken: Arc<Woken>,
	/// Wakes [`Self::woken`].
	wake: Waker,
	/// Holds the waiter reads park on with [`Self::wake`]. Kept across reads, so parking
	/// again on a list that still holds it is free, as it would be for the task's own
	/// waiter, and retired as a task's own park retires one that parked on more lists
	/// than it can record.
	park: kio::Park,
}

/// Records a wake, then wakes the task.
struct Woken {
	woken: AtomicBool,
	task: Waker,
}

impl Wake for Woken {
	fn wake(self: Arc<Self>) {
		self.wake_by_ref();
	}

	fn wake_by_ref(self: &Arc<Self>) {
		// Before the task's wake, so the read it triggers sees the change.
		self.woken.store(true, Ordering::Release);
		self.task.wake_by_ref();
	}
}

impl<K: Copy + Eq> Idle<K> {
	fn new(task: &Waker) -> Box<Self> {
		let woken = Arc::new(Woken {
			woken: AtomicBool::new(false),
			task: task.clone(),
		});
		Box::new(Self {
			parked: None,
			wake: Waker::from(woken.clone()),
			woken,
			park: kio::Park::default(),
		})
	}

	/// Whether `read`, again for `task`, would park exactly as it last did: it parked,
	/// nothing it parked on has fired since, nothing disarmed it, and it still wakes the
	/// same task.
	pub(crate) fn parked(this: &Option<Box<Self>>, read: K, task: &kio::Waiter) -> bool {
		this.as_ref().is_some_and(|idle| {
			idle.parked == Some(read)
				&& !idle.woken.woken.load(Ordering::Acquire)
				&& idle.woken.task.will_wake(task.waker())
		})
	}

	/// Start a full read for `task`, returning the gate holding the waiter it must park on.
	/// A wake from here on counts against the read about to happen.
	pub(crate) fn start(this: &mut Option<Box<Self>>, task: &kio::Waiter) -> Box<Self> {
		match this.take() {
			Some(mut idle) if idle.woken.task.will_wake(task.waker()) => {
				idle.parked = None;
				// Cleared before the read looks at anything, so a change it misses wakes the
				// waiter after this store and leaves the next read a full one.
				idle.woken.woken.store(false, Ordering::Release);
				idle
			}
			// Another task: parking anew drops the old waiter, whose registrations go dead.
			_ => Self::new(task.waker()),
		}
	}

	/// The gate watches across reads. Even a ready read can register for a change,
	/// such as a range widening past the end it just returned. Only retire an
	/// overflowed waiter between reads, never halfway through one.
	pub(crate) fn with_waiter<T>(&mut self, read: impl FnOnce(&kio::Waiter) -> T) -> T {
		let mut result = None;
		let _ = self.park.poll(&Context::from_waker(&self.wake), |waiter| {
			result = Some(read(waiter));
			Poll::<()>::Pending
		});
		result.expect("Park::poll runs the read once")
	}

	/// Put the gate back after a full `read`, armed if it parked.
	pub(crate) fn finish(mut self: Box<Self>, this: &mut Option<Box<Self>>, read: K, pending: bool) {
		self.parked = pending.then_some(read);
		*this = Some(self);
	}

	/// Forget the parked read: something it depends on changed without notifying.
	pub(crate) fn disarm(this: &mut Option<Box<Self>>) {
		if let Some(idle) = this {
			idle.parked = None;
		}
	}

	/// [`Self::disarm`] for a change made outside the read, which a gate the read nests in
	/// never hears: it parked on this one and answers `Pending` again until woken. So this
	/// wakes through the gate's own waiter, and every gate it nests in reads again, as does
	/// the task.
	pub(crate) fn reopen(this: &mut Option<Box<Self>>) {
		if let Some(idle) = this {
			idle.parked = None;
			idle.wake.wake_by_ref();
		}
	}
}

// Only sessions, which need `async`, gate whole halves of a driver.
#[cfg(feature = "async")]
impl Idle {
	/// Run `read` for `task`, or answer `Pending` at once while it is parked with nothing woken.
	///
	/// The read is a [batch](kio::Waiter::batch) of the gate's own waiter: a set it pushes to
	/// and then polls would otherwise wake the task running it.
	pub(crate) fn poll<T>(
		this: &mut Option<Box<Self>>,
		task: &kio::Waiter,
		read: impl FnOnce(&kio::Waiter) -> Poll<T>,
	) -> Poll<T> {
		if Self::parked(this, (), task) {
			return Poll::Pending;
		}
		let mut idle = Self::start(this, task);
		let polled = idle.with_waiter(|waiter| waiter.batch(|| read(waiter)));
		idle.finish(this, (), polled.is_pending());
		polled
	}
}

#[cfg(test)]
mod test;

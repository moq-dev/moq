/// Lock a producer's shared publishing state, recovering if a panic poisoned it.
///
/// Every producer serializes the caller's value before it changes any state, so a panic under the
/// lock (a `Serialize` impl, or an unwinding [`snapshot::Guard`](crate::snapshot::Guard) edit,
/// which is discarded) leaves the state as the last call that returned left it. Poisoning would
/// only turn the next call into a panic.
pub(crate) fn lock<T>(inner: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
	inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Whether a producer still publishes, or how it ended its track.
///
/// Another handle may end the track first, so the track alone can't say what this producer did:
/// its later calls report its own outcome.
#[derive(Default)]
pub(crate) enum State {
	#[default]
	Open,
	Finished,
	/// The first cause wins.
	Aborted(crate::Error),
}

impl State {
	/// Refuse the call once this producer ended the track.
	pub(crate) fn check(&self) -> crate::Result<()> {
		match self {
			Self::Open => Ok(()),
			Self::Finished => Err(moq_net::Error::Closed.into()),
			Self::Aborted(err) => Err(err.clone()),
		}
	}

	/// Record an abort, unless an earlier one already gave the cause.
	pub(crate) fn abort(&mut self, err: crate::Error) {
		if !matches!(self, Self::Aborted(_)) {
			*self = Self::Aborted(err);
		}
	}
}

/// The track a producer writes to: held while the producer may publish, and released once a
/// failure ends it.
///
/// A failure no caller can be handed (a guard's publish on drop, a log's first record) would
/// otherwise leave the track open, and its readers waiting on a publisher that never writes
/// again, until every clone of the producer drops. Releasing it ends them as dropping it does: a
/// track a broadcast's request handler served, while still read, is asked of that handler again,
/// so a log or window serving it must continue past its predecessor rather than start over.
pub(crate) enum Raw {
	Held(moq_net::track::Producer),
	Released(Released),
}

/// What a released track still answers: a passive reader of it, and its demand.
///
/// The reader neither keeps the track open nor counts as demand, so releasing still ends the
/// track once no other clone of its producer lives, while a caller's own clone keeps serving later
/// subscribers.
pub(crate) struct Released {
	track: moq_net::track::Consumer,
	info: moq_net::track::Info,
	demand: moq_net::track::Demand,
}

impl Raw {
	/// The held track, or [`moq_net::Error::Closed`] once released.
	pub(crate) fn held(&self) -> std::result::Result<&moq_net::track::Producer, moq_net::Error> {
		match self {
			Self::Held(track) => Ok(track),
			Self::Released(_) => Err(moq_net::Error::Closed),
		}
	}

	/// Drop this handle's track, ending its readers unless another clone of it lives on.
	///
	/// A reader woken by that may call back into the producer, so call this under a
	/// [`kio::hold`] opened before the producer's lock, which delivers the wakes once unlocked.
	pub(crate) fn release(&mut self) {
		if let Self::Held(track) = self {
			let released = Released {
				track: track.consume(),
				info: track.info().clone(),
				demand: track.demand(),
			};
			*self = Self::Released(released);
		}
	}

	/// Subscribe to the track. Once released, the subscriber reads the same track, which ends as the
	/// released track's readers did unless the caller still holds a clone of its producer.
	pub(crate) fn subscribe(&self) -> moq_net::track::Subscriber {
		match self {
			Self::Held(track) => track.subscribe(None),
			Self::Released(released) => {
				// An in-process track's info is known, so its subscription resolves at once, even
				// once the track has ended. One sealed cleanly ended unread when this handle failed,
				// so it would pass the failure off as a complete track.
				let waiter = kio::Waiter::noop();
				if let std::task::Poll::Ready(Ok(mut subscriber)) = released.track.subscribe(None).poll_ok(&waiter)
					&& !matches!(subscriber.poll_finished(&waiter), std::task::Poll::Ready(Ok(_)))
				{
					return subscriber;
				}
				// A track still staged, or ended before it was, has no info to resolve with, and
				// one sealed reports no failure. Nothing will serve it from this handle, so a
				// stand-in under the same identity, dropped unfinished, ends the subscriber as
				// dropping a read track does.
				let broadcast = released.track.broadcast().clone().produce();
				let track = broadcast
					.create_track(released.track.name(), released.info.clone())
					.expect("a new broadcast holds no track");
				track.subscribe(None)
			}
		}
	}

	/// A watch-only handle to the track's demand, which reports the closure once released.
	pub(crate) fn demand(&self) -> moq_net::track::Demand {
		match self {
			Self::Held(track) => track.demand(),
			Self::Released(released) => released.demand.clone(),
		}
	}
}

/// A waiter whose wake checks whether `lock` is free, as a reader polled inline by its wake
/// and calling back into a producer clone would need it to be.
///
/// It tries the lock rather than taking it, so a wake under the lock fails the test instead of
/// deadlocking it.
#[cfg(test)]
pub(crate) fn reentrant<T: Send + 'static>(
	lock: std::sync::Arc<std::sync::Mutex<T>>,
) -> (kio::Waiter, std::sync::Arc<Reentry<T>>) {
	let reentry = std::sync::Arc::new(Reentry {
		lock,
		woken: Default::default(),
		blocked: Default::default(),
	});
	(kio::Waiter::new(reentry.clone().into()), reentry)
}

#[cfg(test)]
pub(crate) struct Reentry<T> {
	lock: std::sync::Arc<std::sync::Mutex<T>>,
	woken: std::sync::atomic::AtomicBool,
	blocked: std::sync::atomic::AtomicBool,
}

#[cfg(test)]
impl<T> Reentry<T> {
	/// Whether a wake arrived, and every one found the lock free.
	pub fn reentered(&self) -> bool {
		use std::sync::atomic::Ordering::SeqCst;
		self.woken.load(SeqCst) && !self.blocked.load(SeqCst)
	}
}

#[cfg(test)]
impl<T: Send> std::task::Wake for Reentry<T> {
	fn wake(self: std::sync::Arc<Self>) {
		self.wake_by_ref();
	}

	fn wake_by_ref(self: &std::sync::Arc<Self>) {
		use std::sync::atomic::Ordering::SeqCst;
		self.woken.store(true, SeqCst);
		if self.lock.try_lock().is_err() {
			self.blocked.store(true, SeqCst);
		}
	}
}

//! Grouped-failure signal shared by one subscriber and the groups it handed out.
//!
//! A parked read has registered on the net object, which stays silent after a bad
//! frame. The failure is what wakes it. Dropping the subscription there is what ends
//! publisher demand while those handles are still held.

use std::sync::{Arc, Mutex};
use std::task::Poll;

use crate::error::{Error, Result};

pub(crate) struct Terminal {
	failure: kio::Producer<Option<Error>>,
	watch: kio::Consumer<Option<Error>>,
	subscription: Mutex<Slot>,
}

struct Slot {
	inner: Option<moq_net::track::Subscriber>,
	/// Set before the subscriber is dropped. A poll that took it out must discard
	/// it instead of putting demand back.
	released: bool,
}

impl Terminal {
	pub(crate) fn new(subscription: Option<moq_net::track::Subscriber>) -> Arc<Self> {
		let failure = kio::Producer::new(None);
		let watch = failure.consume();
		Arc::new(Self {
			failure,
			watch,
			subscription: Mutex::new(Slot {
				inner: subscription,
				released: false,
			}),
		})
	}

	pub(crate) fn failure(&self) -> Option<Error> {
		self.watch.read().clone()
	}

	/// The error a grouped open failure ended this subscriber with, if one has.
	///
	/// Registers `waiter` until one has, so a later [`Self::fail`] wakes the park.
	pub(crate) fn poll_failed(&self, waiter: &kio::Waiter) -> Option<Error> {
		match self.watch.poll(waiter, |failure| match &**failure {
			Some(err) => Poll::Ready(err.clone()),
			None => Poll::Pending,
		}) {
			Poll::Ready(Ok(err)) => Some(err),
			Poll::Ready(Err(failure)) => failure.clone(),
			Poll::Pending => None,
		}
	}

	/// End the subscriber with `err`, keeping the first failure: wake every parked read and
	/// release publisher demand. Returns the failure kept, so every reader reports the same one.
	pub(crate) fn fail(&self, err: Error) -> Error {
		// Write the failure before taking the subscription. A reader woken inline must
		// observe it without waiting on this lock.
		let kept = match self.failure.write() {
			Ok(mut failure) => match &*failure {
				Some(first) => first.clone(),
				None => {
					*failure = Some(err.clone());
					err
				}
			},
			Err(_) => self.failure().unwrap_or(err),
		};
		let mut slot = self.subscription.lock().expect("terminal");
		slot.released = true;
		slot.inner.take();
		kept
	}

	/// Drop the subscription without failing, so held groups keep reading.
	pub(crate) fn unsubscribe(&self) {
		self.subscription.lock().expect("terminal").inner.take();
	}

	/// Poll `body` against the live subscription.
	///
	/// The subscriber is taken out for the poll so [`Self::fail`] does not nest
	/// this lock under a net read. Once a grouped failure has released it, the poll
	/// is that failure.
	pub(crate) fn poll_subscription<T>(
		&self,
		waiter: &kio::Waiter,
		body: impl FnOnce(&mut moq_net::track::Subscriber, &kio::Waiter) -> Poll<Result<T>>,
	) -> Poll<Result<T>> {
		if let Some(err) = self.poll_failed(waiter) {
			return Poll::Ready(Err(err));
		}

		let mut taken = {
			let mut slot = self.subscription.lock().expect("terminal");
			if slot.released {
				return Poll::Ready(Err(self.released()));
			}
			slot.inner.take()
		};
		let Some(inner) = taken.as_mut() else {
			return Poll::Ready(Err(self.released()));
		};
		let result = body(inner, waiter);

		let mut slot = self.subscription.lock().expect("terminal");
		if slot.released {
			return Poll::Ready(Err(self.released()));
		}
		slot.inner = taken;
		result
	}

	/// The failure that released the subscription. Only a failure releases it, so one is set.
	fn released(&self) -> Error {
		self.failure().expect("released by a failure")
	}
}

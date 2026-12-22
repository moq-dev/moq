//! Drive a session on the caller's executor.

use std::task::Poll;

use crate::Error;
use crate::clock::{Deadlines, Instant};
use crate::util::Idle;

/// Drives a session with caller-supplied time.
///
/// Returned by [`crate::Client::connect`] and [`crate::Server::accept`]. Call
/// [`poll`](Self::poll) when external activity wakes the waiter or when the
/// returned deadline is reached, supplying nondecreasing instants; see
/// [`crate::clock::Driver`] for the contract. Completion is cached, so
/// subsequent polls return the same error.
///
/// It holds no session handle: dropping the last [`crate::Session`] requests
/// closure on the next poll. Dropping the driver cancels the session, and
/// [`crate::Session::closed`] resolves with `Error::Session(SessionError::Cancel)`. It is `Send` on
/// native, like the [`Boxable`](crate::transport::poll::Boxable) transport it drives, and never `Sync`.
/// A panic during polling is published as a transport failure before unwinding to the caller.
#[must_use = "the session makes no progress unless its driver is polled"]
pub struct Driver {
	// Polled only through `&mut`, so sharing gains nothing, and moq-transport's task set holds
	// non-`Sync` children anyway. The definite no keeps a `Sync` check, such as an exporter's,
	// from overflowing the default recursion limit on the session model's depth.
	not_sync: std::marker::PhantomData<std::cell::Cell<()>>,
	// Boxed: the state is hundreds of bytes, and every future that carries the driver, such as
	// a runtime's task, holds it several times over.
	//
	// In a `Cell`, which is never `Sync` whatever it holds, so the `Sync` check stops there
	// instead of walking into the box (which overflows the recursion limit).
	#[cfg(feature = "unsafe")]
	state: std::cell::Cell<Box<State>>,
	// Reuse the existing allocation to stop downstream Send checks at the driver.
	#[cfg(not(feature = "unsafe"))]
	state: std::cell::Cell<Box<dyn std::borrow::BorrowMut<State> + Send>>,
	clock: Deadlines,
	/// The direct broadcasts' cache pool, when no origin driver collects it.
	pool: Option<crate::cache::Pool>,
}

// An executor may catch the panic and only drop the future after unwinding ended. Publish at
// the actual poll boundary, while the failure is still distinguishable from cancellation.
struct Polling<'a>(&'a mut State);

impl Drop for Polling<'_> {
	fn drop(&mut self) {
		if !std::thread::panicking() {
			return;
		}
		let error = Error::Transport("session driver panicked".into());
		self.0.result = Some(Err(error.clone()));
		if let Some(mut supervisor) = self.0.supervisor.take() {
			supervisor.panicked(error);
		}
	}
}

/// The protocol half of a machine, one variant per negotiated wire protocol.
pub(crate) enum Protocol {
	/// Boxed for size only.
	Lite(Box<crate::lite::Driver>),
	/// Boxed for size only.
	Ietf(Box<crate::ietf::Driver>),
}

/// The transport every session runs on, boxed once by `Client` or `Server`.
pub(crate) type Transport = crate::transport::boxed::Session;

/// Protocol and lifecycle work owned by the driver.
pub(crate) struct State {
	pub(crate) protocol: Protocol,
	// The session supervisor, polled alongside the protocol: it executes the
	// handles' close requests, publishes the transport's terminal error, and
	// samples stats. It finishes once the transport reports closed (or a close
	// this side sent outlives its grace unconfirmed), and the
	// machine is not done until it has: the protocol's terminal transport close
	// is what `Session::closed` observes, so resolving before it is published
	// would leave waiters parked on a machine nobody polls again. `None` once
	// finished, since a completed machine must not be polled again.
	pub(crate) supervisor: Option<crate::session::Supervisor>,
	/// Skips the supervisor while nothing it waits on changed: most polls only move the
	/// protocol's streams.
	pub(crate) supervising: Option<Box<Idle>>,
	// Cached so a poll after completion doesn't re-poll a finished protocol.
	pub(crate) result: Option<Result<(), Error>>,
}

impl Driver {
	pub(crate) fn new(clock: Deadlines, state: State, pool: Option<crate::cache::Pool>) -> Self {
		Self {
			not_sync: std::marker::PhantomData,
			state: std::cell::Cell::new(Box::new(state)),
			clock,
			pool,
		}
	}

	/// The state behind the driver, for a model of its gates.
	#[cfg(test)]
	pub(crate) fn state(&mut self) -> &mut State {
		let state = self.state.get_mut().as_mut();
		#[cfg(not(feature = "unsafe"))]
		let state = state.borrow_mut();
		state
	}

	/// Process ready work at `now`, registering for external activity.
	///
	/// Panics if `now` is earlier than the previous poll or construction time.
	pub fn poll(&mut self, now: Instant, waiter: &kio::Waiter) -> Result<Option<Instant>, Error> {
		let state = self.state.get_mut().as_mut();
		#[cfg(not(feature = "unsafe"))]
		let state = state.borrow_mut();
		let state = Polling(state);
		waiter.batch(|| {
			self.clock.advance(now);
			match state.0.poll(waiter) {
				Poll::Ready(Ok(())) => Err(Error::Closed),
				Poll::Ready(Err(err)) => Err(err),
				Poll::Pending => {
					// Only this driver receives groups into the private pool. Even an empty
					// group charges its header, so an idle session needs no sweep timer.
					let gc = self
						.pool
						.as_ref()
						.filter(|pool| pool.used() != 0)
						.and_then(|pool| pool.poll(now, waiter));
					Ok(self.clock.park(waiter).into_iter().chain(gc).min())
				}
			}
		})
	}
}

impl Protocol {
	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		match self {
			Self::Lite(driver) => driver.poll(waiter),
			Self::Ietf(driver) => driver.poll(waiter),
		}
	}

	fn close(&self) {
		match self {
			Self::Lite(driver) => driver.close(),
			Self::Ietf(driver) => driver.withdrawal.begin(),
		}
	}

	/// Whether the protocol owes the peer no queued data, so a draining close can
	/// proceed.
	fn drained(&self) -> bool {
		match self {
			Self::Lite(driver) => driver.drained(),
			Self::Ietf(driver) => driver.drained(),
		}
	}
}

impl State {
	/// Run the supervisor if anything gave it work, dropping it once it finishes.
	fn poll_supervisor(&mut self, waiter: &kio::Waiter) {
		let Some(supervisor) = &mut self.supervisor else {
			return;
		};
		if supervisor.due() {
			Idle::disarm(&mut self.supervising);
		}
		if Idle::poll(&mut self.supervising, waiter, |parked| supervisor.poll(waiter, parked)).is_ready() {
			self.supervisor = None;
			self.supervising = None;
		}
	}

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		self.poll_supervisor(waiter);

		if self.supervisor.as_ref().is_some_and(|supervisor| supervisor.draining()) {
			self.protocol.close();
		}

		if self.result.is_none() {
			// The protocol's last act is closing the transport, and so is a drain
			// once the protocol that just ran owes the peer nothing. Either wakes
			// the supervisor's close watch; poll it now instead of waiting a turn.
			let closed = match self.protocol.poll(waiter) {
				Poll::Ready(result) => {
					self.result = Some(result);
					true
				}
				Poll::Pending => self
					.supervisor
					.as_mut()
					.is_some_and(|supervisor| supervisor.poll_drain(self.protocol.drained(), waiter)),
			};
			if closed {
				self.poll_supervisor(waiter);
			}
		}

		match (&self.result, &self.supervisor) {
			(Some(result), None) => Poll::Ready(result.clone()),
			_ => Poll::Pending,
		}
	}
}

impl crate::clock::Driver for Driver {
	fn poll(&mut self, now: Instant, waiter: &kio::Waiter) -> Result<Option<Instant>, Error> {
		self.poll(now, waiter)
	}
}

impl std::fmt::Debug for Driver {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Driver").finish_non_exhaustive()
	}
}

// The relay and the bindings spawn drivers on multi-threaded runtimes. The fields prove `Send`
// here, once, so a future holding the driver doesn't walk the whole session model again.
// The exhaustive pattern fails to compile when a field is added without being checked.
const _: () = {
	fn assert_send<T: Send>(_: &T) {}
	#[expect(dead_code, reason = "only type-checked, never called")]
	fn fields(driver: &Driver) {
		let Driver {
			not_sync,
			state,
			clock,
			pool,
		} = driver;
		assert_send(not_sync);
		assert_send(state);
		assert_send(clock);
		assert_send(pool);
	}
};

// SAFETY: the assertion above proves every field `Send`.
#[cfg(feature = "unsafe")]
unsafe impl Send for Driver {}

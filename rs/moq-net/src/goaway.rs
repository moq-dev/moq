//! GOAWAY, the graceful drain signal.
//!
//! Backed by [`kixel_net::goaway`], adapting errors to [`crate::Error`].

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::Poll;

#[doc(inline)]
pub use kixel_net::goaway::Goaway;
#[cfg_attr(not(feature = "async"), expect(unused_imports, reason = "async-only"))]
pub(crate) use kixel_net::goaway::{Deadline, Draining, GoingAway};

use crate::{Error, Result};

fn map_error(err: kixel_net::goaway::Error) -> Error {
	match err {
		kixel_net::goaway::Error::Closed => Error::Closed,
		kixel_net::goaway::Error::Duplicate => Error::Duplicate,
		kixel_net::goaway::Error::ProtocolViolation => Error::ProtocolViolation,
	}
}

/// Observes the peer's GOAWAY.
///
/// Obtained from `Session::draining`. Cheap to clone; every clone reports the same GOAWAY.
#[derive(Clone)]
pub struct Consumer(kixel_net::goaway::Consumer);

impl Consumer {
	/// Poll for the peer's GOAWAY.
	///
	/// `Ready(Err)` once the session closes without one, so a caller can stop
	/// watching rather than parking forever.
	pub fn poll(&self, waiter: &kio::Waiter) -> Poll<Result<Goaway>> {
		self.0.poll(waiter).map_err(map_error)
	}
}

/// The halves handed to a protocol driver's `start()`.
#[derive(Clone)]
pub(crate) struct Protocol {
	inner: kixel_net::goaway::Protocol,
}

impl Protocol {
	/// Read-only view of this session's GOAWAY signal, from either side.
	pub fn going_away(&self) -> &GoingAway {
		self.inner.going_away()
	}

	/// Record a decoded GOAWAY.
	pub fn record(&self, goaway: Goaway) -> Result<()> {
		self.inner.record(goaway).map_err(map_error)
	}

	/// Poll for the send trigger firing, returning the GOAWAY to encode.
	pub fn poll_triggered(&self, waiter: &kio::Waiter) -> Poll<Option<Goaway>> {
		self.inner.poll_triggered(waiter)
	}
}

/// The halves held by the public [`crate::Session`].
pub(crate) struct Handle {
	inner: kixel_net::goaway::Handle,
	/// Whether the peer may be a relay on a session this side forwards routes over. A flag, since
	/// holding the peer's SETUP would nest the session's auth state in itself.
	relay: Arc<AtomicBool>,
}

impl Handle {
	/// Create the session-side handle and its protocol-side counterpart.
	pub fn new(redirect: bool) -> (Self, Protocol) {
		let (handle, protocol) = kixel_net::goaway::Handle::new(redirect);
		let handle = Self {
			inner: handle,
			relay: Default::default(),
		};
		(handle, Protocol { inner: protocol })
	}

	/// This side declared a Node ID, so the session links two relays while `relay` holds.
	pub fn with_relay(mut self, relay: Arc<AtomicBool>) -> Self {
		self.relay = relay;
		self
	}

	/// Send this session's GOAWAY; see `crate::Session::goaway`.
	pub fn send(&self, goaway: Goaway) -> Result<()> {
		self.inner.send(goaway).map_err(map_error)
	}

	/// Leave the session for another to the same peer; see `crate::Session::leave`.
	pub fn leave(&self) -> Result<()> {
		if self.relay.load(Ordering::Acquire) {
			self.inner.leave();
			return Ok(());
		}
		self.send(Goaway::new())
	}

	/// Watch the local deadline on the driver's `runtime` without holding up the protocol's writes.
	pub fn deadline(&self, runtime: &crate::clock::Deadlines) -> Deadline {
		self.inner.deadline(runtime)
	}

	/// A fresh handle on the receive half.
	pub fn consumer(&self) -> Consumer {
		Consumer(self.inner.consumer())
	}

	/// Whether either side sent a GOAWAY or this side leaves, so the session is draining.
	pub fn draining(&self) -> bool {
		self.inner.draining()
	}
}

//! GOAWAY, the graceful drain signal.
//!
//! Backed by [`kixel_net::goaway`], adapting errors to [`crate::Error`].

use std::task::Poll;

#[doc(inline)]
pub use kixel_net::goaway::Goaway;
#[cfg_attr(not(feature = "async"), allow(unused_imports, reason = "async-only"))]
pub(crate) use kixel_net::goaway::{Deadline, Draining, GoingAway};

use crate::{Error, Result};

fn map_error(err: kixel_net::goaway::Error) -> Error {
	match err {
		kixel_net::goaway::Error::Closed => Error::Closed,
		kixel_net::goaway::Error::Duplicate => Error::Duplicate,
		kixel_net::goaway::Error::ProtocolViolation => Error::ProtocolViolation,
		// `kixel_net::goaway::Error` is `#[non_exhaustive]`; map any new variants explicitly above.
		_ => Error::ProtocolViolation,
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
	/// Read-only view of the received GOAWAY signal for this session.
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
pub(crate) struct Handle(kixel_net::goaway::Handle);

impl Handle {
	/// Create the session-side handle and its protocol-side counterpart.
	pub fn new(redirect: bool) -> (Self, Protocol) {
		let (handle, protocol) = kixel_net::goaway::Handle::new(redirect);
		(Self(handle), Protocol { inner: protocol })
	}

	/// Send this session's GOAWAY; see `crate::Session::goaway`.
	pub fn send(&self, goaway: Goaway) -> Result<()> {
		self.0.send(goaway).map_err(map_error)
	}

	/// Watch the local deadline on the driver's `runtime` without holding up the protocol's writes.
	pub fn deadline(&self, runtime: &crate::clock::Deadlines) -> Deadline {
		self.0.deadline(runtime)
	}

	/// A fresh handle on the receive half.
	pub fn consumer(&self) -> Consumer {
		Consumer(self.0.consumer())
	}

	/// Whether either side sent a GOAWAY, so the session is draining.
	pub fn draining(&self) -> bool {
		self.0.draining()
	}
}

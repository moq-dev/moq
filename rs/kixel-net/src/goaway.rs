//! GOAWAY, the graceful drain signal.
//!
//! A session sends its own [Goaway] with `Session::goaway`, at most once, and
//! observes the peer's on the [Consumer] from `Session::draining`.
//!
//! Draining works the same on a version with no GOAWAY message: the deadline is
//! the sender's own timer, so it force-closes on schedule whether or not the peer
//! could be told why. Callers do not branch on the negotiated version.
//!
//! Following the redirect is the caller's job. `moq_tokio::Connection` implements
//! it for native clients.

use std::{
	sync::{
		Arc,
		atomic::{AtomicBool, Ordering},
	},
	task::Poll,
	time::Duration,
};

/// Errors produced by GOAWAY state transitions.
#[derive(thiserror::Error, Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
	/// The session closed before a GOAWAY arrived.
	#[error("closed")]
	Closed,
	/// A GOAWAY was already sent on this session.
	#[error("duplicate")]
	Duplicate,
	/// The GOAWAY violated a protocol constraint (client redirect, oversized URI, or duplicate peer GOAWAY).
	#[error("protocol violation")]
	ProtocolViolation,
}

/// Maximum New Session URI length, in bytes. Wire codecs cap it here, and a
/// receiver treats anything longer as a protocol violation.
pub const MAX_URI: usize = 8192;
const MAX_TIMEOUT_MS: u64 = (1 << 62) - 1;

/// A GOAWAY: the sender intends to close the session soon and the peer should
/// migrate its subscriptions elsewhere.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Goaway {
	/// Where the peer should reconnect, including any credentials it needs.
	/// Empty means reconnect to the same endpoint.
	uri: String,

	/// How long the sender waits before force-closing. `None` means no deadline.
	timeout: Option<Duration>,
}

impl std::fmt::Debug for Goaway {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Goaway")
			.field("uri_len", &self.uri.len())
			.field("timeout", &self.timeout)
			.finish()
	}
}

impl Goaway {
	/// Tell the peer to reconnect to the same endpoint.
	pub fn new() -> Self {
		Self::default()
	}

	/// Tell the peer to reconnect to `uri`.
	///
	/// The URI must carry whatever credentials the peer needs: it is dialed as
	/// given, and nothing from the current session is copied onto it.
	pub fn redirect(uri: impl Into<String>) -> Self {
		Self {
			uri: uri.into(),
			timeout: None,
		}
	}

	/// Force-close the session if the peer is still around after `timeout`, or never with
	/// `None` (the default).
	///
	/// Zero closes the session at once, without waiting for the GOAWAY to be written, so
	/// the peer may never receive it or its redirect URI; a redirect needs a nonzero
	/// timeout to arrive. Other values round up to the next millisecond and saturate at
	/// the wire's 62-bit millisecond limit, so the local deadline agrees with what a
	/// peer receives.
	///
	/// Not every wire carries the timeout: moq-lite sends none, so the sender still
	/// enforces the deadline locally where the peer cannot see it.
	pub fn with_timeout(mut self, timeout: Option<Duration>) -> Self {
		self.timeout = timeout.map(|timeout| {
			Duration::from_millis(timeout.as_nanos().div_ceil(1_000_000).min(u128::from(MAX_TIMEOUT_MS)) as u64)
		});
		self
	}

	/// The URI to reconnect to, or empty to reuse the current endpoint.
	pub fn uri(&self) -> &str {
		&self.uri
	}

	/// The drain deadline, if any, enforced locally and sent to the peer only on wires that
	/// carry one (not moq-lite). On a GOAWAY received over moq-lite this is always `None`,
	/// which means the peer sent no deadline, not that it enforces none.
	pub fn timeout(&self) -> Option<Duration> {
		self.timeout
	}
}

/// Observes the peer's GOAWAY.
///
/// Obtained from `Session::draining`. Cheap to
/// clone; every clone reports the same GOAWAY.
#[derive(Clone)]
pub struct Consumer {
	state: kio::Consumer<Option<Goaway>>,
}

impl Consumer {
	/// Poll for the peer's GOAWAY.
	///
	/// `Ready(Err(Error::Closed))` once the session closes without one, so a caller can stop
	/// watching rather than parking forever.
	pub fn poll(&self, waiter: &kio::Waiter) -> Poll<Result<Goaway, Error>> {
		match self.state.poll(waiter, |state| match &**state {
			Some(goaway) => Poll::Ready(goaway.clone()),
			None => Poll::Pending,
		}) {
			Poll::Ready(Ok(goaway)) => Poll::Ready(Ok(goaway)),
			Poll::Ready(Err(_)) => Poll::Ready(Err(Error::Closed)),
			Poll::Pending => Poll::Pending,
		}
	}
}

/// What this side said of leaving the session.
#[derive(Default)]
struct Sending {
	/// It moves to another session, which the peer is told of some other way.
	leaving: bool,
	/// The GOAWAY to send.
	goaway: Option<Goaway>,
}

/// The GOAWAY signal handed to a subscriber: set once either side sends one, or this side leaves.
///
/// Carries the flags and the channels together because a subscriber needs both: an
/// atomic load when pricing each received announcement (the hot path, which is
/// why the flags are not merely a read of the channels), and a wakeup for the
/// per-source tasks, which have to react to a peer that drains and then goes quiet.
///
/// Either side's GOAWAY ranks the session's routes as draining here, so readers move to a
/// replacement's routes as they land. The two stay apart because only the peer's says
/// anything about the peer: a route layer names the peer draining to the mesh on the peer's
/// alone, and our own demotes the session's routes locally.
#[derive(Clone)]
pub struct GoingAway {
	/// Set once the peer's GOAWAY is recorded.
	peer: Arc<AtomicBool>,
	/// Set once this side sends its own, or leaves.
	sent: Arc<AtomicBool>,
	received: Consumer,
	trigger: kio::Consumer<Sending>,
}

impl GoingAway {
	/// Mark the session as going away by the peer's GOAWAY, returning whether this was the
	/// first time it sent one.
	pub(crate) fn set(&self) -> bool {
		!self.peer.swap(true, Ordering::AcqRel)
	}

	/// Whether the peer's GOAWAY was recorded.
	pub fn is_set(&self) -> bool {
		self.peer.load(Ordering::Acquire)
	}

	/// Whether this side sent its own GOAWAY, or [leaves](Handle::leave).
	pub fn is_sent(&self) -> bool {
		self.sent.load(Ordering::Acquire)
	}

	/// Poll for the peer's GOAWAY, so a loop already polling other sources can
	/// react to a draining peer instead of waiting on a message it may never send.
	///
	/// Stays `Ready` once set.
	pub fn poll(&self, waiter: &kio::Waiter) -> Poll<()> {
		poll_present(&self.received.state, waiter, Option::is_some)
	}

	/// Poll for this side's own GOAWAY, or its [leaving](Handle::leave). Stays `Ready` once set.
	pub fn poll_sent(&self, waiter: &kio::Waiter) -> Poll<()> {
		poll_present(&self.trigger, waiter, |sending| {
			sending.leaving || sending.goaway.is_some()
		})
	}
}

/// Presence only, rather than [`Consumer::poll`]: this stays ready for the rest of the
/// session, and every wakeup of every per-source task would otherwise clone the URI just to
/// throw it away.
fn poll_present<T>(state: &kio::Consumer<T>, waiter: &kio::Waiter, present: impl Fn(&T) -> bool) -> Poll<()> {
	match state.poll(waiter, |state| match present(state) {
		true => Poll::Ready(()),
		false => Poll::Pending,
	}) {
		Poll::Ready(Ok(())) => Poll::Ready(()),
		// The session closed without one: nothing is draining, and the caller's own loop is
		// about to end on the same close.
		Poll::Ready(Err(_)) | Poll::Pending => Poll::Pending,
	}
}

/// Whether a session's routes rank as draining: either side sent a GOAWAY, which lasts, or
/// the transport reports the peer stale ([`crate::transport::Liveness`]), which clears once it
/// is live again.
///
/// A stale peer is demoted the way a draining one is, never closed: it still serves when
/// nothing else does, and recovers its rank the moment it is live again.
#[derive(Clone)]
pub struct Draining {
	/// Either side's GOAWAY, as flags and wakeup channels.
	pub going_away: GoingAway,
	/// The peer's liveness, on a transport that probes it.
	liveness: Option<kio::Consumer<crate::transport::Liveness>>,
}

impl Draining {
	/// Create a draining signal from a `going_away` flag and optional transport `liveness`.
	pub fn new(going_away: GoingAway, liveness: Option<kio::Consumer<crate::transport::Liveness>>) -> Self {
		Self { going_away, liveness }
	}

	/// Whether the session's routes rank as draining now.
	pub fn is_set(&self) -> bool {
		self.going_away.is_set() || self.going_away.is_sent() || self.stale()
	}

	fn stale(&self) -> bool {
		(self.liveness.as_ref()).is_some_and(|liveness| *liveness.read() == crate::transport::Liveness::Stale)
	}

	/// Ready with whether the session's routes rank as draining once that differs from `last`.
	pub fn poll_changed(&self, waiter: &kio::Waiter, last: bool) -> Poll<bool> {
		loop {
			let stale = self.stale();
			// Both polled, so each registers its wakeup.
			let peer = self.going_away.poll(waiter).is_ready();
			let sent = self.going_away.poll_sent(waiter).is_ready();
			let now = peer || sent || stale;
			if now != last {
				return Poll::Ready(now);
			}
			std::task::ready!(self.poll_stale(waiter, stale));
		}
	}

	/// Ready with whether the peer is stale once that differs from `last`. Pending forever
	/// on a transport that doesn't probe, or once the session ends.
	pub fn poll_stale(&self, waiter: &kio::Waiter, last: bool) -> Poll<bool> {
		let Some(liveness) = &self.liveness else {
			return Poll::Pending;
		};
		let changed = liveness.poll(waiter, |now| {
			let stale = **now == crate::transport::Liveness::Stale;
			match stale != last {
				true => Poll::Ready(stale),
				false => Poll::Pending,
			}
		});
		match changed {
			Poll::Ready(Ok(stale)) => Poll::Ready(stale),
			// The session ended, and the caller's own loop with it.
			Poll::Ready(Err(_)) | Poll::Pending => Poll::Pending,
		}
	}
}

/// A detached signal for tests that build a subscriber without a session.
#[cfg(any(test, feature = "test-support"))]
impl Default for Draining {
	fn default() -> Self {
		Self::new(GoingAway::default(), None)
	}
}

/// A detached signal for tests that build a subscriber without a session. Its
/// channels are already closed, so it never reports a GOAWAY.
#[cfg(any(test, feature = "test-support", feature = "_fuzz"))]
impl Default for GoingAway {
	fn default() -> Self {
		let received = kio::Producer::new(None);
		let trigger = kio::Producer::new(Sending::default());
		Self {
			peer: Default::default(),
			sent: Default::default(),
			received: Consumer {
				state: received.consume(),
			},
			trigger: trigger.consume(),
		}
	}
}

/// The halves handed to a protocol driver's `start()`.
#[derive(Clone)]
pub struct Protocol {
	/// Awaited by the driver's send path; firing means "encode and send GOAWAY now".
	trigger: kio::Consumer<Sending>,
	/// Written by the driver's receive path when a GOAWAY is decoded.
	received: kio::Producer<Option<Goaway>>,
	/// Set alongside `received` or `trigger`; ranks this session's routes last.
	going_away: GoingAway,
}

impl Protocol {
	/// Read-only view of this session's GOAWAY signal, from either side.
	pub fn going_away(&self) -> &GoingAway {
		&self.going_away
	}

	/// Record a decoded GOAWAY.
	///
	/// # Errors
	///
	/// Returns [`Error::ProtocolViolation`] on a second GOAWAY.
	pub fn record(&self, goaway: Goaway) -> Result<(), Error> {
		if !self.going_away.set() {
			return Err(Error::ProtocolViolation);
		}
		if let Ok(mut state) = self.received.write() {
			*state = Some(goaway);
		}
		Ok(())
	}

	/// Poll for the send trigger firing, returning the GOAWAY to encode.
	///
	/// `None` if the trigger was dropped without firing (the session is closing
	/// without a drain), so nothing should be sent.
	pub fn poll_triggered(&self, waiter: &kio::Waiter) -> Poll<Option<Goaway>> {
		match self.trigger.poll(waiter, |state| match &state.goaway {
			Some(goaway) => Poll::Ready(goaway.clone()),
			None => Poll::Pending,
		}) {
			Poll::Ready(Ok(goaway)) => Poll::Ready(Some(goaway)),
			Poll::Ready(Err(_)) => Poll::Ready(None),
			Poll::Pending => Poll::Pending,
		}
	}
}

/// The drain deadline, watched independently of the wire's send progress.
///
/// Armed from the instant of the driver poll that observes the send, which the
/// send wakes. The queue's instant at the send itself is the driver's last poll,
/// as stale as the session has been idle, so arming from it would cut the peer's
/// window short.
pub struct Deadline {
	runtime: crate::clock::Deadlines,
	trigger: Option<kio::Consumer<Sending>>,
	armed: Option<(crate::clock::Deadline, Duration)>,
}

impl Deadline {
	/// Ready with the timeout once it expires, or without one if nothing is to enforce.
	pub fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Option<Duration>> {
		if let Some(trigger) = &self.trigger {
			let timeout = match std::task::ready!(trigger.poll(waiter, |state| match &state.goaway {
				Some(goaway) => Poll::Ready(goaway.timeout),
				None => Poll::Pending,
			})) {
				Ok(timeout) => timeout,
				Err(_) => return Poll::Ready(None),
			};
			self.trigger = None;
			self.armed = timeout.map(|timeout| (crate::clock::Deadline::after(&self.runtime, timeout), timeout));
		}
		let Some((deadline, timeout)) = &mut self.armed else {
			return Poll::Ready(None);
		};
		std::task::ready!(deadline.poll(waiter));
		Poll::Ready(Some(*timeout))
	}
}

/// The halves held by a session.
pub struct Handle {
	/// Fired once by [`Self::send`].
	trigger: kio::Producer<Sending>,
	/// [`GoingAway`]'s flag for this side, set by [`Self::send`] and [`Self::leave`].
	sent: Arc<AtomicBool>,
	/// Whether this side may name a redirect URI in its own GOAWAY.
	redirect: bool,
	/// Handed out by `draining`.
	consumer: Consumer,
}

impl Handle {
	/// Create the session-side handle and its protocol-side counterpart.
	///
	/// `redirect` is whether this side may name a URI in its own GOAWAY.
	pub fn new(redirect: bool) -> (Self, Protocol) {
		let trigger = kio::Producer::new(Sending::default());
		let received = kio::Producer::new(None);
		let consumer = Consumer {
			state: received.consume(),
		};
		let sent = Arc::new(AtomicBool::new(false));
		let going_away = GoingAway {
			peer: Default::default(),
			sent: sent.clone(),
			received: consumer.clone(),
			trigger: trigger.consume(),
		};

		let handle = Self {
			trigger: trigger.clone(),
			sent,
			redirect,
			consumer,
		};
		let protocol = Protocol {
			trigger: trigger.consume(),
			received,
			going_away,
		};

		(handle, protocol)
	}

	/// Send this session's GOAWAY.
	pub fn send(&self, goaway: Goaway) -> Result<(), Error> {
		if !self.redirect && !goaway.uri.is_empty() {
			return Err(Error::ProtocolViolation);
		}
		// Both wires cap the URI, so sending a longer one would just get the session
		// closed by the peer. Refuse it here, the one chokepoint both wires funnel
		// through, rather than at each encoder.
		if goaway.uri.len() > MAX_URI {
			return Err(Error::ProtocolViolation);
		}
		// The session closing first is not an error: there is nothing left to drain.
		if let Ok(mut state) = self.trigger.write() {
			if state.goaway.is_some() {
				return Err(Error::Duplicate);
			}
			// Before the write wakes the subscriber, so the routes it prices then read as draining.
			self.sent.store(true, Ordering::Release);
			state.goaway = Some(goaway);
		}
		Ok(())
	}

	/// Leave the session for another to the same peer without sending a GOAWAY, which would name
	/// this whole node as draining. The session drains here as after [`send`](Self::send), which
	/// may still follow.
	pub fn leave(&self) {
		if let Ok(mut state) = self.trigger.write() {
			self.sent.store(true, Ordering::Release);
			state.leaving = true;
		}
	}

	/// Watch the local deadline on the driver's `runtime` without holding up the protocol's writes.
	pub fn deadline(&self, runtime: &crate::clock::Deadlines) -> Deadline {
		Deadline {
			runtime: runtime.clone(),
			trigger: Some(self.trigger.consume()),
			armed: None,
		}
	}

	/// A fresh handle on the receive half.
	pub fn consumer(&self) -> Consumer {
		self.consumer.clone()
	}

	/// Whether either side sent a GOAWAY or this side leaves, so the session is draining.
	pub fn draining(&self) -> bool {
		self.sent.load(Ordering::Acquire) || self.consumer.state.read().is_some()
	}
}

#[cfg(test)]
mod tests;

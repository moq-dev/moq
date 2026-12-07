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

use crate::{Error, Result};

/// Maximum New Session URI length, in bytes. Both wires cap it here, and a
/// receiver treats anything longer as a protocol violation.
pub(crate) const MAX_URI: usize = 8192;
const MAX_TIMEOUT_MS: u64 = (1 << 62) - 1;

/// A GOAWAY: the sender intends to close the session soon and the peer should
/// migrate its subscriptions elsewhere.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Goaway {
	/// Where the peer should reconnect, including any credentials it needs.
	/// Empty means reconnect to the same endpoint.
	pub(crate) uri: String,

	/// How long the sender waits before force-closing with
	/// [`SessionError::GoawayTimeout`]. `None` means no deadline.
	///
	/// Only moq-transport carries this on the wire. Elsewhere it still
	/// applies locally, so the sender enforces a deadline the peer cannot see.
	pub(crate) timeout: Option<Duration>,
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

	/// Force-close the session with [`SessionError::GoawayTimeout`](crate::SessionError::GoawayTimeout) if the peer is still
	/// around after `timeout`, or never with `None` (the default).
	///
	/// Zero closes the session at once, without waiting for the GOAWAY to be written, so
	/// the peer may never receive it or its redirect URI; a redirect needs a nonzero
	/// timeout to arrive. Other values round up to the next millisecond and saturate at
	/// the wire's 62-bit millisecond limit, so the local deadline agrees with what a
	/// moq-transport peer receives.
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

	/// The drain deadline sent to the peer, if any.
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
	/// `Ready(Err)` once the session closes without one, so a caller can stop
	/// watching rather than parking forever.
	pub fn poll(&self, waiter: &kio::Waiter) -> Poll<Result<Goaway>> {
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

/// The GOAWAY signal handed to a subscriber: set once either side sends one.
///
/// Carries the flags and the channels together because a subscriber needs both: an
/// atomic load when pricing each received announcement (the hot path, which is
/// why the flags are not merely a read of the channels), and a wakeup for the
/// per-source tasks, which have to react to a peer that drains and then goes quiet.
///
/// Either side's GOAWAY ranks the session's routes as draining here, so readers move to a
/// replacement's routes as they land. The two stay apart because only the peer's says
/// anything about the peer: a route layer names the peer draining to the mesh on the peer's
/// alone, and our own demotes the session's routes locally. The peer's flag also catches a
/// duplicate GOAWAY from the peer.
#[derive(Clone)]
pub(crate) struct GoingAway {
	/// Set once the peer's GOAWAY is recorded.
	peer: Arc<AtomicBool>,
	/// Set once this side sends its own.
	sent: Arc<AtomicBool>,
	received: Consumer,
	trigger: kio::Consumer<Option<Goaway>>,
}

impl GoingAway {
	/// Mark the session as going away by the peer's GOAWAY, returning whether this was the
	/// first time it sent one.
	pub fn set(&self) -> bool {
		!self.peer.swap(true, Ordering::AcqRel)
	}

	/// Whether the peer's GOAWAY was recorded.
	pub fn is_peer(&self) -> bool {
		self.peer.load(Ordering::Acquire)
	}

	/// Whether either side sent a GOAWAY.
	pub fn is_set(&self) -> bool {
		self.peer.load(Ordering::Acquire) || self.sent.load(Ordering::Acquire)
	}

	/// Poll for the peer's GOAWAY, so a loop already polling other sources can react to a
	/// draining peer instead of waiting on a message it may never send.
	///
	/// Stays `Ready` once set.
	pub fn poll_peer(&self, waiter: &kio::Waiter) -> Poll<()> {
		Self::poll_present(&self.received.state, waiter)
	}

	/// Poll for this side's own GOAWAY. Stays `Ready` once sent.
	pub fn poll_sent(&self, waiter: &kio::Waiter) -> Poll<()> {
		Self::poll_present(&self.trigger, waiter)
	}

	/// Presence only, rather than [`Consumer::poll`]: this stays ready for the rest of the
	/// session, and every wakeup of every per-source task would otherwise clone the URI just
	/// to throw it away.
	fn poll_present(state: &kio::Consumer<Option<Goaway>>, waiter: &kio::Waiter) -> Poll<()> {
		match state.poll(waiter, |state| match &**state {
			Some(_) => Poll::Ready(()),
			None => Poll::Pending,
		}) {
			Poll::Ready(Ok(())) => Poll::Ready(()),
			// The session closed without one: nothing is draining, and the caller's own loop
			// is about to end on the same close.
			Poll::Ready(Err(_)) | Poll::Pending => Poll::Pending,
		}
	}
}

/// Whether a session's routes rank as draining: either side sent a GOAWAY, which lasts, or
/// the peer went unheard for twice its PING interval, which clears once it is heard again.
///
/// A stale peer is demoted the way a draining one is, never closed: it still serves when
/// nothing else does, and recovers its rank the moment it is heard.
#[derive(Clone)]
pub(crate) struct Draining {
	pub going_away: GoingAway,
	/// The peer's liveness, on a transport that probes it.
	liveness: Option<kio::Consumer<crate::transport::Liveness>>,
}

impl Draining {
	pub fn new(going_away: GoingAway, liveness: Option<kio::Consumer<crate::transport::Liveness>>) -> Self {
		Self { going_away, liveness }
	}

	/// Whether the session's routes rank as draining now.
	pub fn is_set(&self) -> bool {
		self.going_away.is_set() || self.stale()
	}

	fn stale(&self) -> bool {
		(self.liveness.as_ref()).is_some_and(|liveness| *liveness.read() == crate::transport::Liveness::Stale)
	}

	/// Ready with whether the session's routes rank as draining once that differs from `last`.
	pub fn poll_changed(&self, waiter: &kio::Waiter, last: bool) -> Poll<bool> {
		loop {
			let stale = self.stale();
			// Both polled, so each registers its wakeup.
			let peer = self.going_away.poll_peer(waiter).is_ready();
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
#[cfg(test)]
impl Default for Draining {
	fn default() -> Self {
		Self::new(GoingAway::default(), None)
	}
}

/// A detached signal for tests that build a subscriber without a session. Its
/// channels are already closed, so it never reports a GOAWAY.
#[cfg(test)]
impl Default for GoingAway {
	fn default() -> Self {
		let received = kio::Producer::new(None);
		let trigger = kio::Producer::new(None);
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
pub(crate) struct Protocol {
	/// Awaited by the driver's send path; firing means "encode and send GOAWAY now".
	trigger: kio::Consumer<Option<Goaway>>,
	/// Written by the driver's receive path when a GOAWAY is decoded.
	received: kio::Producer<Option<Goaway>>,
	/// Set alongside `received` or `trigger`; ranks this session's routes last.
	pub going_away: GoingAway,
}

impl Protocol {
	/// Record a decoded GOAWAY.
	///
	/// # Errors
	///
	/// Returns [`Error::ProtocolViolation`] on a second GOAWAY, which moq-lite closes the
	/// session over. The moq-transport reader records only the first and ignores the rest.
	pub fn record(&self, goaway: Goaway) -> Result<()> {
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
		match self.trigger.poll(waiter, |state| match &**state {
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
pub(crate) struct Deadline {
	runtime: crate::clock::Deadlines,
	trigger: Option<kio::Consumer<Option<Goaway>>>,
	armed: Option<(crate::clock::Deadline, Duration)>,
}

impl Deadline {
	/// Ready with the timeout once it expires, or without one if nothing is to enforce.
	pub fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Option<Duration>> {
		if let Some(trigger) = &self.trigger {
			let timeout = match std::task::ready!(trigger.poll(waiter, |state| match &**state {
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

/// The halves held by the public [`crate::Session`].
pub(crate) struct Handle {
	/// Fired once by [`Self::send`].
	trigger: kio::Producer<Option<Goaway>>,
	/// [`GoingAway`]'s flag for our own GOAWAY, set by [`Self::send`].
	sent: Arc<AtomicBool>,
	/// Whether this side may name a redirect URI in its own GOAWAY.
	redirect: bool,
	/// Handed out by `crate::Session::draining`.
	consumer: Consumer,
}

impl Handle {
	/// Create the session-side handle and its protocol-side counterpart.
	///
	/// `redirect` is whether this side may name a URI in its own GOAWAY.
	pub fn new(redirect: bool) -> (Self, Protocol) {
		let trigger = kio::Producer::new(None);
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

	/// Send this session's GOAWAY; see `crate::Session::goaway`.
	pub fn send(&self, goaway: Goaway) -> Result<()> {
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
			if state.is_some() {
				return Err(Error::Duplicate);
			}
			// Before the write wakes the subscriber, so the routes it prices then read as draining.
			self.sent.store(true, Ordering::Release);
			*state = Some(goaway);
		}
		Ok(())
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

	/// Whether either side sent a GOAWAY, so the session is draining.
	pub fn draining(&self) -> bool {
		self.trigger.read().is_some() || self.consumer.state.read().is_some()
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// A session idle since its last poll still gives the peer the full timeout:
	/// the window opens at the poll that observes the send, not the stale last one.
	#[test]
	fn an_idle_session_gives_the_peer_the_whole_timeout() {
		let runtime = crate::clock::Deadlines::new(crate::clock::Instant::ZERO);
		let (handle, _protocol) = Handle::new(true);
		let mut deadline = handle.deadline(&runtime);
		let waiter = kio::Waiter::noop();
		assert!(deadline.poll(&waiter).is_pending());

		handle
			.send(Goaway::new().with_timeout(Some(Duration::from_secs(1))))
			.unwrap();
		let sent = crate::clock::Instant::ZERO.saturating_add(Duration::from_secs(5));
		runtime.advance(sent);
		assert!(deadline.poll(&waiter).is_pending());
		runtime.advance(
			sent.saturating_add(Duration::from_secs(1))
				.saturating_sub(Duration::from_nanos(1)),
		);
		assert!(deadline.poll(&waiter).is_pending());
		runtime.advance(sent.saturating_add(Duration::from_secs(1)));
		assert_eq!(deadline.poll(&waiter), Poll::Ready(Some(Duration::from_secs(1))));
	}

	/// A session sends at most one GOAWAY. Handing out the handle is always
	/// allowed, so a caller never has to ask whether the slot is free; sending
	/// twice is what gets refused, and the first payload is the one kept.
	#[test]
	fn only_the_first_send_wins() {
		let (handle, protocol) = Handle::new(true);

		handle.send(Goaway::redirect("https://first.example/")).unwrap();

		let err = handle.send(Goaway::redirect("https://second.example/")).unwrap_err();
		assert!(matches!(err, Error::Duplicate));

		assert_eq!(
			protocol.trigger.read().as_ref().map(|g| g.uri.as_str()),
			Some("https://first.example/"),
			"the peer must not see a URI replaced out from under it"
		);
	}

	/// A moq-transport client cannot tell a server where to reconnect, so naming a
	/// URI is refused locally rather than getting the session closed by the peer.
	#[test]
	fn client_redirect_is_refused() {
		let (handle, _protocol) = Handle::new(false);
		let err = handle
			.send(Goaway {
				uri: "https://elsewhere.example/".to_string(),
				..Default::default()
			})
			.unwrap_err();
		assert!(matches!(err, Error::ProtocolViolation));

		// An empty URI ("I am going away") is still allowed.
		let (handle, _protocol) = Handle::new(false);
		handle.send(Goaway::default()).unwrap();
	}

	#[test]
	fn timeout_matches_wire_milliseconds() {
		assert_eq!(Goaway::new().with_timeout(None).timeout(), None);
		assert_eq!(
			Goaway::new().with_timeout(Some(Duration::ZERO)).timeout(),
			Some(Duration::ZERO)
		);
		assert_eq!(
			Goaway::new().with_timeout(Some(Duration::from_micros(1))).timeout(),
			Some(Duration::from_millis(1))
		);
		assert_eq!(
			Goaway::new().with_timeout(Some(Duration::MAX)).timeout(),
			Some(Duration::from_millis(MAX_TIMEOUT_MS))
		);
	}

	/// A zero timeout closes the session at once, not never.
	#[test]
	fn a_zero_timeout_closes_at_once() {
		let runtime = crate::clock::Deadlines::new(crate::clock::Instant::ZERO);
		let (handle, _protocol) = Handle::new(true);
		let mut deadline = handle.deadline(&runtime);
		let waiter = kio::Waiter::noop();
		handle.send(Goaway::new().with_timeout(Some(Duration::ZERO))).unwrap();
		assert_eq!(deadline.poll(&waiter), Poll::Ready(Some(Duration::ZERO)));
	}

	/// A URI past the wire cap is refused at the send chokepoint rather than
	/// reaching an encoder that would frame it wrong.
	#[test]
	fn oversized_uri_is_refused() {
		let (handle, _protocol) = Handle::new(true);
		let err = handle.send(Goaway::redirect("x".repeat(MAX_URI + 1))).unwrap_err();
		assert!(matches!(err, Error::ProtocolViolation));

		let (handle, _protocol) = Handle::new(true);
		handle
			.send(Goaway::redirect("x".repeat(MAX_URI)))
			.expect("exactly at the cap is fine");
	}

	/// `record` refuses a second GOAWAY, which moq-lite closes the session over.
	#[test]
	fn duplicate_is_a_protocol_violation() {
		let (_handle, protocol) = Handle::new(true);
		protocol.record(Goaway::default()).unwrap();
		let err = protocol.record(Goaway::default()).unwrap_err();
		assert!(matches!(err, Error::ProtocolViolation));
	}

	/// The consumer reports the recorded GOAWAY once it arrives.
	#[test]
	fn consumer_observes_the_recorded_goaway() {
		let (handle, protocol) = Handle::new(true);
		let consumer = handle.consumer();
		assert!(consumer.poll(&kio::Waiter::noop()).is_pending());

		let goaway = Goaway {
			uri: "https://elsewhere.example/".to_string(),
			timeout: Some(Duration::from_secs(5)),
		};
		protocol.record(goaway.clone()).unwrap();

		let Poll::Ready(Ok(received)) = consumer.poll(&kio::Waiter::noop()) else {
			panic!("the recorded GOAWAY");
		};
		assert_eq!(received, goaway);
	}

	/// A session that closes without a GOAWAY resolves the poll rather than parking
	/// forever, so a caller watching for one can stop.
	#[test]
	fn poll_resolves_when_the_session_closes() {
		let (handle, protocol) = Handle::new(true);
		let consumer = handle.consumer();
		drop(protocol);
		assert!(matches!(
			consumer.poll(&kio::Waiter::noop()),
			Poll::Ready(Err(Error::Closed))
		));
	}
}

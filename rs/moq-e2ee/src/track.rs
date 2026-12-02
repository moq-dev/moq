//! Grouped-frame writers and readers for one protected stream track.

use std::fmt;
use std::sync::Arc;
use std::task::{Poll, ready};

use crate::error::Result;
use crate::generation;
use crate::group;
use crate::key::{Claim, Keys};
use crate::limits::MAX_GROUPED_PAYLOAD;
use crate::terminal::Terminal;

/// Exclusive producer for one protected stream track.
///
/// Each group is sealed under a key of its own, derived from its start. Starts only rise across
/// every producer of the semantic name under the generation, so a re-created or re-served name
/// resumes above every start allocated before; a start already allocated is refused before
/// encryption.
pub struct Producer {
	inner: moq_net::track::Producer,
	keys: Arc<Keys>,
	claim: Claim,
}

impl Producer {
	pub(crate) fn new(inner: moq_net::track::Producer, keys: Keys, claim: Claim) -> Self {
		Self {
			inner,
			keys: Arc::new(keys),
			claim,
		}
	}

	/// The semantic track name.
	pub fn name(&self) -> &str {
		self.keys.semantic()
	}

	/// The track's name on the wire.
	pub fn physical(&self) -> &str {
		self.inner.name()
	}

	/// Start the next group with `frame` as its first frame, whose timestamp is where the group
	/// starts, as [`moq_net::track::Producer::append_group`] does: converted into the track's
	/// timescale, or [`moq_net::Timestamp::unscaled`] at the group's key on a scale-less track.
	/// The start must be above every start this name allocated under the generation.
	///
	/// # Errors
	///
	/// [`Error::Reuse`](crate::Error::Reuse) if the start was already allocated,
	/// [`Error::Identity`](crate::Error::Identity) if it exceeds `2^53-1`,
	/// [`Error::Oversize`](crate::Error::Oversize), or a net error.
	pub fn append_group(&self, frame: group::Frame) -> Result<group::Producer> {
		let timestamp = self.inner.info().rescale(frame.timestamp)?;
		let start = timestamp.value();
		// Refusals before encryption allocate nothing. Once frame 0 is encrypted its identity is
		// spent, so the start stays allocated even when the net group is refused: a retry never
		// repeats a nonce with different bytes.
		let (key, created) = self.claim.allocate(start, || {
			let key = self.keys.key(start)?;
			let payload = key.seal(start, 0, &frame.payload, MAX_GROUPED_PAYLOAD)?;
			Ok((
				key,
				self.inner.append_group(moq_net::frame::Frame::new(timestamp, payload)),
			))
		})?;
		Ok(group::Producer::new(created?, self.inner.info().clone(), key))
	}

	/// Finish the track after the last allocated start.
	///
	/// # Errors
	///
	/// A net error if the track is already closed.
	pub fn finish(self) -> Result<()> {
		drop(self.inner.finish()?);
		Ok(())
	}

	/// Abort the track with `err`, consuming the handle.
	///
	/// # Errors
	///
	/// A net error if the track is already closed.
	pub fn abort(self, err: moq_net::Error) -> Result<()> {
		self.inner.abort(err)?;
		Ok(())
	}
}

impl fmt::Debug for Producer {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("track::Producer")
			.field("name", &self.name())
			.field("physical", &self.physical())
			.field("next", &self.claim.next())
			.finish()
	}
}

/// A requested or reserved track its subscribers wait on until it is accepted.
///
/// Yielded by [`broadcast::Requests::poll_requested_track`](crate::broadcast::Requests::poll_requested_track)
/// or made by [`broadcast::Producer::reserve_track`](crate::broadcast::Producer::reserve_track),
/// which claims its name up front. A requested name is claimed only once accepted, so a
/// subscriber cannot make the publisher hold names it never serves. Accept it once its
/// [`demand`](Self::demand) shows a subscriber, or up front. Dropping it without
/// [`accept`](Self::accept) rejects the waiting subscribers.
pub struct Request {
	inner: moq_net::track::Request,
	generation: generation::Producer,
	keys: Keys,
}

impl Request {
	pub(crate) fn new(inner: moq_net::track::Request, generation: generation::Producer, keys: Keys) -> Self {
		Self {
			inner,
			generation,
			keys,
		}
	}

	/// The semantic track name.
	pub fn name(&self) -> &str {
		self.keys.semantic()
	}

	/// Watch subscriber demand without keeping the track alive.
	pub fn demand(&self) -> moq_net::track::Demand {
		self.inner.demand()
	}

	/// Serve the track, claiming its name and resolving every waiting subscriber.
	pub fn accept(self, info: impl Into<Option<moq_net::track::Info>>) -> Producer {
		let claim = self.generation.mark(&self.keys);
		Producer::new(self.inner.accept(info), self.keys, claim)
	}

	/// Fail every waiting subscriber with `err`. This claims nothing, and releases no earlier claim.
	pub fn reject(self, err: moq_net::Error) {
		self.inner.reject(err);
	}
}

impl fmt::Debug for Request {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("track::Request").field("name", &self.name()).finish()
	}
}

/// A lazy handle to one protected track of a broadcast, as [`moq_net::track::Consumer`] is.
///
/// Obtained from [`broadcast::Consumer::track`](crate::broadcast::Consumer::track). Holding it
/// sends nothing; [`subscribe`](Self::subscribe) opens a decrypting subscription.
#[derive(Clone)]
pub struct Consumer {
	inner: moq_net::track::Consumer,
	generation: generation::Consumer,
	semantic: String,
}

impl Consumer {
	pub(crate) fn new(inner: moq_net::track::Consumer, generation: generation::Consumer, semantic: String) -> Self {
		Self {
			inner,
			generation,
			semantic,
		}
	}

	/// The semantic track name.
	pub fn name(&self) -> &str {
		&self.semantic
	}

	/// The track's name on the wire.
	pub fn physical(&self) -> &str {
		self.inner.name()
	}

	/// Open a live subscription, resolving to a decrypting [`Subscriber`] once the track is
	/// found; see [`moq_net::track::Consumer::subscribe`].
	pub fn subscribe(
		&self,
		subscription: impl Into<Option<moq_net::track::Subscription>>,
	) -> kio::Pending<Subscribing> {
		kio::Pending::new(Subscribing {
			inner: self.inner.subscribe(subscription),
			generation: self.generation.clone(),
			semantic: self.semantic.clone(),
		})
	}
}

impl fmt::Debug for Consumer {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("track::Consumer")
			.field("name", &self.name())
			.field("physical", &self.physical())
			.finish()
	}
}

/// The pollable state of a [`Consumer::subscribe`]; awaited via the [`kio::Pending`] wrapper,
/// whose `DerefMut` exposes [`Self::update`].
pub struct Subscribing {
	inner: kio::Pending<moq_net::track::Subscribing>,
	generation: generation::Consumer,
	// Keys derive from the name subscribed to, never from the name a relay hands back.
	semantic: String,
}

impl Subscribing {
	/// Poll until the track is found, yielding a decrypting [`Subscriber`].
	///
	/// # Errors
	///
	/// A net error if the track is aborted or not found.
	pub fn poll_ok(&self, waiter: &kio::Waiter) -> Poll<Result<Subscriber>> {
		let subscriber = ready!(self.inner.poll_ok(waiter))?;
		Poll::Ready(self.generation.consume(subscriber, &self.semantic))
	}

	/// Change the subscription preferences before (or after) it resolves.
	///
	/// # Errors
	///
	/// [`moq_net::Error::Closed`] if the track already ended.
	pub fn update(&mut self, subscription: moq_net::track::Subscription) -> Result<()> {
		Ok(self.inner.update(subscription)?)
	}
}

impl kio::Task for Subscribing {
	type Output = Result<Subscriber>;

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Self::Output> {
		self.poll_ok(waiter)
	}
}

/// A decrypting subscription to one protected stream track.
///
/// A grouped frame that fails to open ends the track: pending reads wake with its error.
pub struct Subscriber {
	physical: String,
	keys: Arc<Keys>,
	terminal: Arc<Terminal>,
}

impl Subscriber {
	pub(crate) fn new(inner: moq_net::track::Subscriber, keys: Keys) -> Self {
		Self {
			physical: inner.name().to_string(),
			keys: Arc::new(keys),
			terminal: Terminal::new(Some(inner)),
		}
	}

	/// The semantic track name.
	pub fn name(&self) -> &str {
		self.keys.semantic()
	}

	/// The track's name on the wire.
	pub fn physical(&self) -> &str {
		&self.physical
	}

	/// The next protected group in arrival order, or `None` once the track finished. Groups
	/// already held come in the subscription's Group Order, newest first unless it asks
	/// ascending.
	///
	/// # Errors
	///
	/// The open failure that ended the track once a grouped frame failed to open, or a net error.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_recv_group(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<group::Consumer>>> {
		let terminal = Arc::clone(&self.terminal);
		let keys = Arc::clone(&self.keys);
		terminal.poll_subscription(waiter, |inner, waiter| {
			let Some(inner) = ready!(inner.poll_recv_group(waiter)?) else {
				return Poll::Ready(Ok(None));
			};
			Poll::Ready(Ok(Some(group::Consumer::new(inner, &keys, Arc::clone(&terminal)))))
		})
	}
}

// Groups share the terminal, so without this a held group would keep the
// subscription, and publisher demand, alive after the track is dropped.
impl Drop for Subscriber {
	fn drop(&mut self) {
		self.terminal.unsubscribe();
	}
}

impl fmt::Debug for Subscriber {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("track::Subscriber")
			.field("name", &self.name())
			.field("physical", &self.physical())
			.field("failure", &self.terminal.failure())
			.finish()
	}
}

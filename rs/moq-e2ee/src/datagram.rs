//! Protected datagram tracks: writers and readers.
//!
//! A datagram track is a `moq-net` [datagram track](moq_net::datagram) protected under a semantic
//! name, independent of any stream track of that name. Each datagram is sealed at its timestamp
//! with frame 0, under the key of the run of timestamps that share its high bits.

use std::fmt;
use std::task::{Poll, ready};

use bytes::Bytes;

use crate::error::Result;
use crate::generation;
use crate::key::{Claim, Key, Keys};
use crate::limits::MAX_DATAGRAM_PAYLOAD;
use crate::window::DatagramWindow;

/// A plaintext datagram: what a producer writes and a consumer reads back.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Datagram {
	/// The datagram's key: its presentation timestamp, or a bare
	/// [`moq_net::Timestamp::unscaled`] key when the track is scale-less.
	pub timestamp: moq_net::Timestamp,
	/// Application bytes.
	pub payload: Bytes,
}

impl Datagram {
	/// A datagram of `payload` at `timestamp`.
	pub fn new(timestamp: moq_net::Timestamp, payload: impl Into<Bytes>) -> Self {
		Self {
			timestamp,
			payload: payload.into(),
		}
	}
}

/// Exclusive producer for one protected datagram track.
///
/// Its timestamps must rise across every datagram producer of the semantic name under the
/// generation, independent of its stream track, so a re-created or re-served name resumes above
/// every timestamp written before; a timestamp already written is refused before encryption.
pub struct Producer {
	inner: moq_net::datagram::Producer,
	keys: Keys,
	claim: Claim,
	// The key of the run the last datagram fell in.
	key: Option<Key>,
}

impl Producer {
	pub(crate) fn new(inner: moq_net::datagram::Producer, keys: Keys, claim: Claim) -> Self {
		Self {
			inner,
			keys,
			claim,
			key: None,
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

	/// Encrypt `datagram` at its timestamp, which must be above every timestamp this name's
	/// datagram tracks wrote under the generation, and send it.
	///
	/// The timestamp's value is the datagram's key, as a group's start is, and its nonce.
	/// The payload is capped at [`MAX_DATAGRAM_PLAINTEXT`](crate::MAX_DATAGRAM_PLAINTEXT).
	/// A predictable failure is refused before encryption; once encrypted, the identity is
	/// spent even if the net write fails.
	///
	/// # Errors
	///
	/// [`Error::Reuse`](crate::Error::Reuse) if the timestamp was not above every earlier one,
	/// [`Error::Identity`](crate::Error::Identity) if its value is above `2^53-1`,
	/// [`Error::Oversize`](crate::Error::Oversize), or a net write error.
	pub fn write(&mut self, datagram: Datagram) -> Result<()> {
		// Checked before the identity is spent.
		let timestamp = self.inner.info().rescale(datagram.timestamp)?;
		let id = timestamp.value();
		let (keys, cached) = (&self.keys, &mut self.key);
		let payload = self.claim.allocate(id, || {
			keys.key_in(cached, id)?
				.seal(id, 0, &datagram.payload, MAX_DATAGRAM_PAYLOAD)
		})?;
		self.inner.write(moq_net::datagram::Datagram::new(timestamp, payload))?;
		Ok(())
	}

	/// The highest priority among the track's subscribers, or `None` when it has none, so a
	/// publisher can skip encrypting datagrams nobody reads.
	pub fn priority(&self) -> Option<i8> {
		self.inner.priority()
	}

	/// [`priority`](Self::priority) once it differs from what this handle last returned:
	/// immediately on the first call, then on each change.
	pub fn poll_priority_changed(&mut self, waiter: &kio::Waiter) -> Poll<Option<i8>> {
		self.inner.poll_priority_changed(waiter)
	}

	/// Finish the track.
	pub fn finish(self) {
		self.inner.finish();
	}

	/// Abort the track with `err`, consuming the handle.
	pub fn abort(self, err: moq_net::Error) {
		self.inner.abort(err);
	}
}

impl fmt::Debug for Producer {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("datagram::Producer")
			.field("name", &self.name())
			.field("physical", &self.physical())
			.field("next", &self.claim.next())
			.finish()
	}
}

/// A datagram track a subscriber asked for that the handler has yet to serve.
///
/// Yielded by [`broadcast::DatagramRequests::poll_requested`](crate::broadcast::DatagramRequests::poll_requested)
/// under its semantic name. The name is claimed only once accepted. Dropping it without
/// [`accept`](Self::accept) rejects the waiting subscribers.
pub struct Request {
	inner: moq_net::datagram::Request,
	generation: generation::Producer,
	keys: Keys,
}

impl Request {
	pub(crate) fn new(inner: moq_net::datagram::Request, generation: generation::Producer, keys: Keys) -> Self {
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

	/// Serve the track, claiming its name and resolving every waiting subscriber.
	pub fn accept(self, info: moq_net::datagram::Info) -> Producer {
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
		f.debug_struct("datagram::Request").field("name", &self.name()).finish()
	}
}

/// A decrypting reader of one protected datagram track, live from when it was created.
///
/// A datagram that fails to open, or repeats a timestamp already opened, is dropped and
/// counted in [`rejected`](Self::rejected); the track continues.
pub struct Consumer {
	inner: moq_net::datagram::Consumer,
	keys: Keys,
	// The key of the run the last datagram fell in.
	key: Option<Key>,
	window: DatagramWindow,
	rejected: u64,
}

impl Consumer {
	pub(crate) fn new(inner: moq_net::datagram::Consumer, keys: Keys) -> Self {
		Self {
			inner,
			keys,
			key: None,
			window: DatagramWindow::default(),
			rejected: 0,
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

	/// Set this subscriber's priority, higher first.
	pub fn set_priority(&mut self, priority: i8) {
		self.inner.set_priority(priority);
	}

	/// How many datagrams this reader dropped: ones that failed to open (identity, oversize, or
	/// authentication) and duplicates of a timestamp already opened.
	pub fn rejected(&self) -> u64 {
		self.rejected
	}

	/// The next authentic datagram, or `None` once the track finished.
	///
	/// # Errors
	///
	/// A net error.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_recv(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<Datagram>>> {
		// A peer keeping rejects ready must not hold the task: yield every few passes.
		let mut budget = kio::coop::Budget::new(32);
		loop {
			ready!(budget.poll_yield(waiter));
			let Some(datagram) = ready!(self.inner.poll_recv(waiter)?) else {
				return Poll::Ready(Ok(None));
			};
			let id = datagram.timestamp.value();
			if self.window.is_duplicate(id) {
				self.rejected += 1;
				continue;
			}
			let opened = self
				.keys
				.open_in(&mut self.key, id, &datagram.payload, MAX_DATAGRAM_PAYLOAD);
			let Ok(payload) = opened else {
				self.rejected += 1;
				continue;
			};
			self.window.mark(id);
			return Poll::Ready(Ok(Some(Datagram {
				timestamp: datagram.timestamp,
				payload,
			})));
		}
	}
}

impl fmt::Debug for Consumer {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("datagram::Consumer")
			.field("name", &self.name())
			.field("physical", &self.physical())
			.field("rejected", &self.rejected)
			.finish()
	}
}

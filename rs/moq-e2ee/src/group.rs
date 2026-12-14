//! Grouped-frame producer and consumer for one protected group.

use std::fmt;
use std::sync::Arc;
use std::task::{Poll, ready};

use bytes::Bytes;

use crate::error::{Error, Result};
use crate::key::{Claim, Key, Keys};
use crate::limits::MAX_GROUPED_PAYLOAD;
use crate::terminal::Terminal;

/// A plaintext grouped frame: what a producer writes and a consumer reads back.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Frame {
	/// Presentation timestamp, or [`moq_net::Timestamp::unscaled`] at the group's key on a
	/// scale-less track. Not authenticated.
	pub timestamp: moq_net::Timestamp,
	/// Application bytes.
	pub payload: Bytes,
}

impl Frame {
	/// A frame of `payload` at `timestamp`.
	pub fn new(timestamp: moq_net::Timestamp, payload: impl Into<Bytes>) -> Self {
		Self {
			timestamp,
			payload: payload.into(),
		}
	}
}

/// Exclusive writer for one group, sealed under the group's own key; frames are numbered in
/// write order after frame 0, which opened the group.
///
/// Dropping without [`Self::finish`] or [`Self::abort`] lets the net group close uncleanly.
pub struct Producer {
	// The error that aborted the group once a write failed after encryption.
	inner: std::result::Result<moq_net::group::Producer, Error>,
	// The parent track's info, which rescales each timestamp before it is encrypted.
	track: moq_net::track::Info,
	start: u64,
	key: Key,
	// `None` once frame `u32::MAX` is sealed, so the counter never needs more than 32 bits.
	next_frame: Option<u32>,
	// Keeps its scope's claims while the group can still encrypt under its start.
	_claim: Claim,
}

impl Producer {
	pub(crate) fn new(inner: moq_net::group::Producer, track: moq_net::track::Info, key: Key, claim: Claim) -> Self {
		Self {
			start: inner.start,
			inner: Ok(inner),
			track,
			key,
			next_frame: Some(1),
			_claim: claim,
		}
	}

	/// Where the group starts, in the track's timescale: its key on the track.
	pub fn start(&self) -> u64 {
		self.start
	}

	/// Next frame index that will be written.
	///
	/// Saturates at `u32::MAX` once frame `u32::MAX` is sealed, after which
	/// [`Self::write_frame`] returns [`Error::Identity`].
	pub fn next_frame(&self) -> u32 {
		self.next_frame.unwrap_or(u32::MAX)
	}

	/// Encrypt `frame` at the next frame index and write the ciphertext.
	///
	/// The identity is spent before the net write, so a failed write never repeats a
	/// nonce with different bytes. Predictable failures, an oversize payload or a
	/// timestamp the track cannot represent, are refused before encryption. Once encrypted,
	/// a failed net write aborts the group, since its transport index could no longer match
	/// the nonce; every later call returns that error.
	///
	/// # Errors
	///
	/// [`Error::Identity`] if frame `u32::MAX` was already sealed, [`Error::Oversize`], or a net
	/// write error.
	pub fn write_frame(&mut self, frame: Frame) -> Result<()> {
		let inner = self.inner.as_mut().map_err(|err| err.clone())?;
		let index = self.next_frame.ok_or(Error::Identity)?;
		// Checked before the frame identity is spent.
		let timestamp = self.track.rescale_in(frame.timestamp, self.start)?;
		let payload = self
			.key
			.seal(self.start, u64::from(index), &frame.payload, MAX_GROUPED_PAYLOAD)?;
		self.next_frame = index.checked_add(1);
		if let Err(err) = inner.write_frame(moq_net::frame::Frame::new(timestamp, payload)) {
			if let Ok(inner) = std::mem::replace(&mut self.inner, Err(Error::Net(err.clone()))) {
				// The net group may already have ended itself, as it does when it grows too large.
				inner.abort();
			}
			return Err(Error::Net(err));
		}
		Ok(())
	}

	/// Jump the next frame index, so a test reaches the end of the index space without writing it.
	#[cfg(test)]
	pub(crate) fn skip_to(&mut self, next_frame: u32) {
		self.next_frame = Some(next_frame);
	}

	/// Finish the group without a known end. No more frames will be written.
	///
	/// # Errors
	///
	/// A net error if the group is already closed, or the error a failed write aborted it with.
	pub fn finish(self) -> Result<()> {
		self.inner?.finish()?;
		Ok(())
	}

	/// Give up this copy of the group for now, consuming the handle; see
	/// [`moq_net::group::Producer::abort`].
	///
	/// # Errors
	///
	/// The error a failed write aborted it with.
	pub fn abort(self) -> Result<()> {
		self.inner?.abort();
		Ok(())
	}
}

impl fmt::Debug for Producer {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("group::Producer")
			.field("start", &self.start())
			.field("next_frame", &self.next_frame)
			.finish()
	}
}

/// Reader for one protected group.
///
/// A frame that fails to open ends the track: pending reads wake with its error and the
/// underlying subscription is released.
pub struct Consumer {
	inner: Option<moq_net::group::Consumer>,
	start: u64,
	// Derived from the start; a start past the profile bounds fails the first read.
	key: Result<Key>,
	terminal: Arc<Terminal>,
}

impl Consumer {
	pub(crate) fn new(inner: moq_net::group::Consumer, keys: &Keys, terminal: Arc<Terminal>) -> Self {
		let start = inner.start;
		Self {
			inner: Some(inner),
			start,
			key: keys.key(start),
			terminal,
		}
	}

	/// Drop the net reader so this group no longer counts as demanded.
	fn release(&mut self) {
		self.inner.take();
	}

	/// Where the group starts, in the track's timescale: its key on the track.
	pub fn start(&self) -> u64 {
		self.start
	}

	/// The next decrypted frame, or `None` once the group finished.
	///
	/// # Errors
	///
	/// [`Error::Identity`], [`Error::Oversize`], or [`Error::Authentication`] when a frame fails
	/// to open, which ends the track; or a net error from the underlying group.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_read_frame(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<Frame>>> {
		if let Some(err) = self.terminal.poll_failed(waiter) {
			self.release();
			return Poll::Ready(Err(err));
		}
		let Some(inner) = self.inner.as_mut() else {
			return Poll::Ready(Err(self.terminal.failure().expect("released by a failure")));
		};
		let Some(frame) = ready!(inner.poll_read_frame(waiter)?) else {
			return Poll::Ready(Ok(None));
		};
		// The transport cursor already advanced past the frame just read; its index is the nonce
		// half, so a group resumed above frame 0 still authenticates.
		let opened = self.key.as_ref().map_err(Clone::clone).and_then(|key| {
			let index = inner.index().checked_sub(1).ok_or(Error::Identity)?;
			key.open(self.start, index, &frame.payload, MAX_GROUPED_PAYLOAD)
		});
		match opened {
			Ok(payload) => Poll::Ready(Ok(Some(Frame {
				timestamp: frame.timestamp,
				payload,
			}))),
			Err(err) => {
				let err = self.terminal.fail(err);
				self.release();
				Poll::Ready(Err(err))
			}
		}
	}
}

impl fmt::Debug for Consumer {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("group::Consumer")
			.field("start", &self.start())
			.field("index", &self.inner.as_ref().map(|inner| inner.index()))
			.finish()
	}
}

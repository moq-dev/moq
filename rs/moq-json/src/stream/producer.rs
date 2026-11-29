//! Publishing an ordered log over a track: an [`Encoder`] plus the track it writes to.

use std::marker::PhantomData;
use std::sync::{Arc, Mutex};

use serde::Serialize;

use super::Encoder;

use crate::Result;

pub use super::Config;

/// Publishes an ordered log of JSON records over a track, one record per frame in a single group.
///
/// An [`Encoder`] that owns its track. When something else already owns the track, use the
/// [`Encoder`] directly.
///
/// Cheaply clonable: clones share one underlying track and publishing state, so multiple owners
/// (e.g. several producers feeding one log) append into a single ordered stream.
///
/// [`finish`](Self::finish) or [`abort`](Self::abort) a complete or failed log. Dropping the last
/// clone unfinished closes the track cleanly while nobody reads it, so an on-demand publisher drops
/// it once its [`demand`](Self::demand) goes idle. Once it published, a
/// reader still reading reads [`moq_net::Error::Dropped`] instead of being handed to the track's
/// next producer, which could not continue the log (see
/// [`moq_net::track::Producer::abandon`]).
pub struct Producer<T> {
	inner: Arc<Mutex<Inner<T>>>,
	_marker: PhantomData<fn(T)>,
}

impl<T> Clone for Producer<T> {
	fn clone(&self) -> Self {
		Self {
			inner: self.inner.clone(),
			_marker: PhantomData,
		}
	}
}

impl<T> Producer<T> {
	/// Create a subscriber for the underlying track.
	///
	/// Still hands one back once a failed write has ended the log: the subscriber surfaces the abort
	/// on its first read, which is what tells a late reader the log is truncated.
	pub fn consume(&self) -> moq_net::track::Subscriber {
		self.inner.lock().unwrap().track.inner.subscribe(None)
	}

	/// A watch-only handle to the underlying track's subscriber demand.
	///
	/// Weak, so holding it neither keeps the track open nor contends with publishing.
	pub fn demand(&self) -> moq_net::track::Demand {
		self.inner.lock().unwrap().track.inner.demand()
	}
}

impl<T: Serialize> Producer<T> {
	/// Create a producer that publishes to the given track.
	pub fn new(track: moq_net::track::Producer, config: Config) -> Self {
		Self {
			inner: Arc::new(Mutex::new(Inner {
				track: Track {
					inner: track,
					group: None,
				},
				encoder: Encoder::new(config),
			})),
			_marker: PhantomData,
		}
	}

	/// Append one record to the log at `at` (see [`Timed::at`](crate::Timed::at)).
	///
	/// The log accepts appends for its track's life. A record larger than a frame may be is refused
	/// with [`moq_net::Error::FrameTooLarge`] before anything is written, leaving the log intact. A
	/// timestamp that doesn't match the track's timescale (unscaled on a timed track, scaled on a
	/// scale-less one, or beyond what its scale can hold) is refused with
	/// [`moq_net::Error::TimestampMismatch`] the same way, so a corrected append carries on.
	///
	/// Any other failure ends the track. A log missing a record is not the lossless log a stream
	/// promises, and that holds whether the group rejected the record or it never encoded at all, so
	/// the failure is surfaced rather than papered over with a second group. The track is aborted
	/// rather than closed cleanly, so a consumer sees the failure instead of a log that merely looks
	/// complete. Every later append fails on the ended track.
	///
	/// Returns the encoded size of the frame written.
	pub fn append(&mut self, value: &T, at: moq_net::Timestamp) -> Result<usize> {
		self.inner.lock().unwrap().append(value, at)
	}

	/// Finish the track, closing the group, and return the [`Finished`] log.
	///
	/// Clones sharing the track see it ended: their next [`append`](Self::append) fails.
	pub fn finish(self) -> Result<Finished<T>> {
		self.inner.lock().unwrap().finish()?;
		Ok(Finished {
			inner: self.inner,
			_marker: PhantomData,
		})
	}

	/// Abort the track with the given error, which consumers see in place of a clean end.
	///
	/// Consumes the handle, since nothing can be appended afterwards. Clones sharing the track see
	/// it closed: their next [`append`](Self::append) fails.
	pub fn abort(self, err: moq_net::Error) -> Result<()> {
		self.inner.lock().unwrap().track.abort(err);
		Ok(())
	}
}

/// A log whose producer [finished](Producer::finish) it: it can still be read or aborted, but
/// not appended to.
///
/// Dropping the last handle sharing the track releases it, so new readers can no longer find it.
///
/// ```compile_fail,E0599
/// # fn cannot_append(log: moq_json::stream::Finished<u32>) {
/// log.append(&1, moq_net::Timestamp::unscaled(0)).unwrap();
/// # }
/// ```
#[must_use = "dropping the last handle releases the track, which new readers can then no longer find"]
pub struct Finished<T> {
	inner: Arc<Mutex<Inner<T>>>,
	_marker: PhantomData<fn(T)>,
}

impl<T> Finished<T> {
	/// Create a subscriber for the underlying track.
	pub fn consume(&self) -> moq_net::track::Subscriber {
		self.inner.lock().unwrap().track.inner.subscribe(None)
	}

	/// A watch-only handle to the underlying track's subscriber demand.
	pub fn demand(&self) -> moq_net::track::Demand {
		self.inner.lock().unwrap().track.inner.demand()
	}

	/// Abort the track with `err`; see [`moq_net::track::Finished::abort`]. Readers still draining
	/// get the clean end instead once every group below the end finished.
	pub fn abort(self, err: moq_net::Error) -> Result<()> {
		self.inner.lock().unwrap().track.abort(err);
		Ok(())
	}
}

#[cfg(test)]
impl<T> Producer<T> {
	/// Shrink the frame limit to a size a test can reach.
	pub(super) fn set_max_frame_bytes(&self, bytes: u64) {
		self.inner.lock().unwrap().encoder.max_frame_bytes = bytes;
	}
}

/// Shared publishing state behind [`Producer`]'s `Arc<Mutex>`.
///
/// The track and the encoder are separate fields so a [`Pending`](super::Pending) record (which
/// borrows the encoder) and the write that consumes it (which borrows the track) don't contend for
/// one `&mut self`.
struct Inner<T> {
	track: Track,
	encoder: Encoder<T>,
}

impl<T: Serialize> Inner<T> {
	fn append(&mut self, value: &T, at: moq_net::Timestamp) -> Result<usize> {
		// Split the borrow so `record` can hold the encoder while `track` is written through.
		let Inner { track, encoder } = self;

		// A timestamp that doesn't match the track, or that its scale can't hold, is refused before
		// anything changes: found by `write`, it would be a hole that ends the whole log.
		let at = track.inner.info().rescale(at)?;

		// Encode first, so a value that can't be serialized doesn't publish an empty group that
		// subscribers would advance into and wait on. Opening the group afterwards is safe because
		// `record` guards the window: any failure below drops it uncommitted.
		let record = match encoder.encode(value) {
			Ok(record) => record,
			// Refused before encoding, so nothing is missing from the log and nothing desynced.
			Err(err @ crate::Error::Net(moq_net::Error::FrameTooLarge)) => return Err(err),
			Err(err) => {
				// A record that can't be encoded is as lost as one the group rejects: the log is
				// missing it either way, and carrying on would present that gap as a complete log.
				// Nothing was published, so this only has to end the track.
				track.abort(moq_net::Error::Cancel);
				return Err(err);
			}
		};

		let opened = track.open(at);
		let published = opened.is_ok();
		let result = match opened {
			Ok(()) => track.write(at, record.payload()),
			Err(err) => Err(err),
		};

		if let Err(err) = result {
			// The record never reached the wire either way.
			drop(record);

			// What differs is whether a consumer could have seen the group. A write failure means the
			// group is already live, so the record is a hole in the log, and a second group would hand
			// consumers that gap dressed up as a complete log. End the track, which is what keeps "a
			// stream is one group" a real invariant rather than the usual case.
			//
			// An `open` failure published nothing (it only runs when there is no group), so a later
			// append opens a fresh group. That path also catches an append
			// onto a track already ended this way, which keeps reporting the error it was aborted with.
			if published {
				track.abort(err.clone());
			}

			return Err(err.into());
		}

		let size = record.payload().len();
		record.commit();
		Ok(size)
	}

	fn finish(&mut self) -> Result<()> {
		Ok(self.track.finish()?)
	}
}

/// The track half of [`Inner`]: the single group carrying the whole log.
struct Track {
	inner: moq_net::track::Producer,

	/// Opened on the first append and never rolled.
	group: Option<moq_net::group::Producer>,
}

impl Track {
	/// Open the log's group if it isn't already, starting at its first record's `timestamp`.
	fn open(&mut self, timestamp: moq_net::Timestamp) -> std::result::Result<(), moq_net::Error> {
		if self.group.is_none() {
			self.group = Some(self.inner.append_group(timestamp)?);
		}
		Ok(())
	}

	/// Append one encoded record to the log's group at `timestamp`.
	fn write(
		&mut self,
		timestamp: moq_net::Timestamp,
		payload: &bytes::Bytes,
	) -> std::result::Result<(), moq_net::Error> {
		let group = self.group.as_mut().expect("a group is open");
		group.write_frame(crate::frame_time(group, timestamp), payload.clone())
	}

	/// End the track with an error, so a consumer sees the failure rather than a clean end.
	///
	/// Aborting the *track* is what a subscriber observes. Aborting only the group drops it from the
	/// cache and the consumer still reads a clean end, which is exactly what a completed log looks
	/// like, so a truncated log would be indistinguishable from a whole one.
	fn abort(&mut self, err: moq_net::Error) {
		// Abort the group with the same error first. `track::Producer::abort` deliberately leaves an
		// already-pulled `group::Consumer` independent, so dropping our handle would hand a reader
		// sitting in the group a generic `Dropped` instead of the failure that ended the log.
		if let Some(group) = self.group.take() {
			let _ = group.abort(err.clone());
		}

		// Abort through a clone, since aborting consumes a handle and the state is shared. Keeping
		// ours means `consume` still hands back a subscriber, which is how a reader learns the log
		// ended badly rather than cleanly.
		let _ = self.inner.clone().abort(err);
	}

	fn finish(&mut self) -> std::result::Result<(), moq_net::Error> {
		// Finalize both independently rather than short-circuiting on the group. Returning early
		// would leave the track open with `group` already taken, so a later append would open a
		// second group. That is exactly the split log ending the track exists to prevent.
		let group = match self.group.take() {
			Some(group) => group.finish().map(drop),
			None => Ok(()),
		};
		// This shared state keeps its own clone, whose appends the end refuses.
		let track = self.inner.clone().finish().map(drop);

		group?;
		track?;
		Ok(())
	}
}

// A log is one group, so the next producer of this track could not continue it for a reader
// handed over: an unfinished log is abandoned instead of being requested again, closing cleanly
// while nobody reads it and ending with `Dropped` for a reader that still does.
impl Drop for Track {
	fn drop(&mut self) {
		if self.group.is_some() && self.inner.finished().is_none() {
			self.inner.clone().abandon();
		}
	}
}

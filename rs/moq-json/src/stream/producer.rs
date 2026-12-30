//! Publishing an ordered log over a track: an [`Encoder`] plus the track it writes to.

use moq_net::frame::Frame;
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
/// [`finish`](Self::finish) a complete log. Dropping the last clone unfinished closes the track,
/// so an on-demand publisher may drop it once its [`demand`](Self::demand) goes idle. A reader
/// still reading then reads [`moq_net::Error::Dropped`] from a track the publisher created, but a
/// track a request served is renewed: the broadcast's handler is asked for it again.
///
/// A log is one group, so it has a single incarnation: a later producer of the same track name
/// could not continue it. Don't drop and recreate one a reader may still want under the same
/// name; keep it while idle, or publish a fresh log under a new name or broadcast.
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
	pub fn consume(&self) -> moq_net::track::Subscriber {
		let _hold = kio::hold();
		crate::state::lock(&self.inner).state.subscribe()
	}

	/// A watch-only handle to the underlying track's subscriber demand.
	///
	/// Weak, so holding it neither keeps the track open nor contends with publishing.
	pub fn demand(&self) -> moq_net::track::Demand {
		crate::state::lock(&self.inner).state.demand()
	}
}

impl<T: Serialize> Producer<T> {
	/// Create a producer that publishes to the given track.
	pub fn new(track: moq_net::track::Producer, config: Config) -> Self {
		Self {
			inner: Arc::new(Mutex::new(Inner {
				state: crate::state::Lifecycle::open(Track { track, group: None }),
				encoder: Encoder::new(config),
			})),
			_marker: PhantomData,
		}
	}

	/// Append one record to the log at `at` (see [`Timed::at`](crate::Timed::at)).
	///
	/// The log accepts appends for its track's life. A record larger than a frame may be is refused
	/// with [`moq_net::StreamError::FrameTooLarge`] before anything is written, leaving the log intact. One
	/// that repeats a key within an object is refused with
	/// [`Error::DuplicateKey`](crate::Error::DuplicateKey) the same way. A timestamp that doesn't match the track's timescale (unscaled on a timed track, scaled on a
	/// scale-less one, or beyond what its scale can hold) is refused with
	/// [`moq_net::Error::Timestamp`] the same way, so a corrected append carries on.
	///
	/// Any other failure ends the log. A log missing a record is not the lossless log a stream
	/// promises, and that holds whether the group rejected the record or it never encoded at all, so
	/// the failure is surfaced rather than papered over with a second group. The log ends short
	/// as dropping it unfinished does, so a reader still reading sees it end short rather than a
	/// log that merely looks complete, and every later append or finish fails with the cause.
	///
	/// Returns the encoded size of the frame written.
	pub fn append(&mut self, value: &T, at: moq_net::Timestamp) -> Result<usize> {
		let _hold = kio::hold();
		crate::state::lock(&self.inner).append(value, at)
	}

	/// Finish the track, closing the group, and return the [`Finished`] log.
	///
	/// Clones sharing the track see it ended: their next [`append`](Self::append) fails. A log a
	/// failed append already ended can't finish, so it fails with that append's cause.
	pub fn finish(self) -> Result<Finished<T>> {
		let _hold = kio::hold();
		crate::state::lock(&self.inner).finish()?;
		Ok(Finished {
			inner: self.inner,
			_marker: PhantomData,
		})
	}
}

/// A log whose producer [finished](Producer::finish) it: it can still be read, but not appended
/// to.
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
		let _hold = kio::hold();
		crate::state::lock(&self.inner).state.subscribe()
	}

	/// A watch-only handle to the underlying track's subscriber demand.
	pub fn demand(&self) -> moq_net::track::Demand {
		crate::state::lock(&self.inner).state.demand()
	}

	/// The finished track, which takes no more writes and stays readable while it is held.
	pub fn into_track(self) -> moq_net::track::Producer {
		crate::state::lock(&self.inner)
			.state
			.finished()
			.expect("only a clean finish makes this handle")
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
/// A call that may wake a reader (a write, a subscribe, a track ending) opens a [`kio::hold`]
/// before locking: a reader polled inline by its wake may call back into a clone of the producer,
/// so its wake goes out only once the lock is released.
struct Inner<T> {
	state: crate::state::Lifecycle<Track>,
	encoder: Encoder<T>,
}

impl<T: Serialize> Inner<T> {
	fn append(&mut self, value: &T, at: moq_net::Timestamp) -> Result<usize> {
		let Inner { state, encoder } = self;

		// A timestamp that doesn't match the track, or that its scale can't hold, is refused before
		// anything changes: found by `write`, it would be a hole that ends the whole log.
		let at = state.active()?.track.info().rescale(at)?;

		// Encode first, so a value that can't be serialized doesn't publish an empty group that
		// subscribers would advance into and wait on. A `Serialize` that panics loses the record
		// too, so the log ends before the panic goes on: a clone recovering the lock must not
		// carry on appending to a log with a hole in it.
		let encoded = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| encoder.encode(value)));
		let encoded = encoded.unwrap_or_else(|panic| {
			state.abort(crate::Error::Json("serializing a record panicked".into()));
			std::panic::resume_unwind(panic)
		});
		let record = match encoded {
			Ok(record) => record,
			// Refused before writing, so nothing is missing from the log and nothing desynced.
			Err(
				err @ (crate::Error::Net(moq_net::Error::Stream(moq_net::StreamError::FrameTooLarge))
				| crate::Error::DuplicateKey),
			) => return Err(err),
			Err(err) => {
				// A record that can't be encoded is as lost as one the group rejects: the log is
				// missing it either way, and carrying on would present that gap as a complete log.
				state.abort(err.clone());
				return Err(err);
			}
		};

		let track = state.active_mut()?;
		let published = track.group.is_some();
		if let Err(err) = track.write(at, &record) {
			// The record never reached the wire either way. What differs is whether a consumer could have seen the group. A write failure means the
			// group is already live, so the record is a hole in the log, and a second group would hand
			// consumers that gap dressed up as a complete log. End the track, which is what keeps "a
			// stream is one group" a real invariant rather than the usual case.
			//
			// The first record's failure published nothing, since a refused frame 0 leaves no group,
			// so a later append opens a fresh group.
			let err = crate::Error::from(err);
			if published {
				state.abort(err.clone());
			}

			return Err(err);
		}

		Ok(record.len())
	}

	fn finish(&mut self) -> Result<()> {
		self.state.active_mut()?.finish()?;
		self.state.mark_finished();
		Ok(())
	}
}

/// The track half of [`Inner`]: the single group carrying the whole log.
struct Track {
	track: moq_net::track::Producer,

	/// Opened on the first append and never rolled.
	group: Option<moq_net::group::Producer>,
}

impl crate::state::OpenTrack for Track {
	fn track(&self) -> &moq_net::track::Producer {
		&self.track
	}

	fn abort(&mut self) -> crate::state::Released {
		self.group = None;
		crate::state::Released::from_track(&self.track)
	}
}

impl Track {
	/// Append one encoded record to the log's group at `timestamp`, opening the group with it
	/// when it is the first.
	fn write(
		&mut self,
		timestamp: moq_net::Timestamp,
		payload: &bytes::Bytes,
	) -> std::result::Result<(), moq_net::Error> {
		match self.group.as_mut() {
			Some(group) => group.write_frame(Frame::new(crate::frame_time(group, timestamp), payload.clone())),
			None => {
				self.group = Some(self.track.append_group(Frame::new(timestamp, payload.clone()))?);
				Ok(())
			}
		}
	}

	fn finish(&mut self) -> std::result::Result<(), moq_net::Error> {
		// Finalize both independently rather than short-circuiting on the group. Returning early
		// would leave the track open with `group` already taken, so a later append would open a
		// second group. That is exactly the split log ending the track exists to prevent.
		let group = match self.group.take() {
			Some(group) => crate::finish_last(group).map(drop),
			None => Ok(()),
		};
		// This shared state keeps its own clone, whose appends the end refuses.
		let track = self.track.clone().finish().map(drop);

		group?;
		track?;
		Ok(())
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// A first record that fails with nobody reading still fails a later subscriber, though the
	/// released track, unread, ended cleanly.
	#[test]
	fn a_late_subscriber_sees_an_unread_failure() {
		let track = moq_net::broadcast::Info::new()
			.produce()
			.create_track("test", moq_net::track::Info::default())
			.unwrap();
		let mut producer = Producer::<std::collections::BTreeMap<(u8, u8), u8>>::new(track, Config::default());
		let bad = std::collections::BTreeMap::from([((1, 2), 3)]);
		assert!(producer.append(&bad, moq_net::Timestamp::unscaled(0)).is_err());

		let mut late = producer.consume();
		assert!(matches!(
			late.poll_recv_group(&kio::Waiter::noop()),
			std::task::Poll::Ready(Err(_))
		));
	}

	/// A `Serialize` impl that panics under the lock loses its record as an encode error does, so it
	/// ends the log: a later append from another clone fails rather than panicking on a poisoned
	/// lock or carrying on past the hole.
	#[test]
	fn a_panicking_record_ends_the_log() {
		struct Record(bool);
		impl Serialize for Record {
			fn serialize<S: serde::Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
				assert!(self.0, "a record that panics while serializing");
				serializer.serialize_bool(true)
			}
		}

		let track = moq_net::broadcast::Info::new()
			.produce()
			.create_track("test", moq_net::track::Info::default())
			.unwrap();
		let mut producer = Producer::<Record>::new(track, Config::default());
		producer.append(&Record(true), moq_net::Timestamp::unscaled(0)).unwrap();
		let mut clone = producer.clone();
		let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
			let _ = producer.append(&Record(false), moq_net::Timestamp::unscaled(1));
		}));
		assert!(panicked.is_err());
		assert!(producer.inner.is_poisoned());
		assert!(clone.append(&Record(true), moq_net::Timestamp::unscaled(2)).is_err());
		assert!(clone.finish().is_err(), "a log missing a record never finishes cleanly");
	}

	/// A first record that fails to encode releases the track while the producer is locked, and the
	/// reader waiting for that record, polled inline by its wake, must find the lock free.
	#[test]
	fn a_failed_first_record_wakes_its_reader_unlocked() {
		let track = moq_net::broadcast::Info::new()
			.produce()
			.create_track("test", moq_net::track::Info::default())
			.unwrap();
		let mut reader = track.subscribe(None);
		// A map with non-string keys can't be represented as JSON, so serialization fails.
		let mut producer = Producer::<std::collections::BTreeMap<(u8, u8), u8>>::new(track, Config::default());
		let (waiter, reentry) = crate::state::reentrant(producer.inner.clone());
		assert!(reader.poll_recv_group(&waiter).is_pending());

		let bad = std::collections::BTreeMap::from([((1, 2), 3)]);
		assert!(producer.append(&bad, moq_net::Timestamp::unscaled(0)).is_err());
		assert!(
			reentry.reentered(),
			"the reader was not woken, or was woken under the lock"
		);
	}
}

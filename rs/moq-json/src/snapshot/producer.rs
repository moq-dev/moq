//! Publishing a JSON value over a track: an [`Encoder`] plus the track it writes to.

use moq_net::frame::Frame;
use std::marker::PhantomData;
use std::ops::{Deref, DerefMut};
use std::sync::{Arc, Mutex, MutexGuard};

use serde::Serialize;
use serde::de::DeserializeOwned;

use super::{Encoded, Encoder};
use crate::refresh::Refresh;

use crate::{Error, Result};

pub use super::Config;

/// Take the shared publishing state, recovering if a prior guard panicked while holding it.
///
/// A panic under this lock is an in-flight edit being unwound. That edit is discarded (see
/// [`Guard`]'s `Drop`) and the last value that reached the wire is still consistent, so poisoning
/// would only turn the next `modify`/`update` into a panic during cleanup.
fn take<T>(inner: &Mutex<Inner<T>>) -> MutexGuard<'_, Inner<T>> {
	inner.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Publishes a JSON value over a track, choosing snapshots and deltas automatically.
///
/// An [`Encoder`] that owns its track: it writes each encoded frame and rolls a group whenever the
/// encoder emits a snapshot. When something else already owns the track, use the [`Encoder`]
/// directly.
///
/// A group runs until a joiner wants a fresh one, which [`poll_refresh`](Self::poll_refresh) answers, or until
/// it reaches the encoder's caps. Set the track's [`refresh`](moq_net::track::Info::refresh) ratio
/// when creating it, or joins never ask.
///
/// Set [`compression`](moq_net::track::Info::compression) on that track's info too: JSON is small and
/// repetitive, and moq-net compresses each delta against the snapshot earlier in its group.
///
/// Cheaply clonable: clones share one underlying track and publishing state, like other MoQ
/// producers.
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
		take(&self.inner).track.inner.subscribe()
	}

	/// A watch-only handle to the underlying track's subscriber demand.
	///
	/// Weak, so holding it neither keeps the track open nor contends with publishing.
	pub fn demand(&self) -> moq_net::track::Demand {
		take(&self.inner).track.inner.demand()
	}
}

impl<T: Serialize> Producer<T> {
	/// Create a producer that publishes to the given track.
	pub fn new(track: moq_net::track::Producer, config: Config) -> Self {
		Self {
			inner: Arc::new(Mutex::new(Inner {
				refresh: Refresh::new(&track),
				track: Track {
					inner: crate::state::Raw::Held(track),
					group: None,
					largest: None,
					deltas: config.deltas,
				},
				encoder: Encoder::new(config),
				at: None,
				state: crate::state::State::Open,
			})),
			_marker: PhantomData,
		}
	}

	/// Wait for a joiner to want a fresh group, then restate the current value as a snapshot in one.
	///
	/// A join wants one once the open group's deltas outweigh the track's
	/// [`refresh`](moq_net::track::Info::refresh) ratio times its snapshot (see
	/// [`Demand::wanted`](moq_net::track::Demand::wanted)). It is a soft trigger: that joiner still
	/// reads the cached group, then the new one. The snapshot carries the newest timestamp written,
	/// where its group starts; while that is the newest group's own start, the refresh waits for a
	/// later update, since two groups never share a start. Nothing happens before the first update,
	/// or on a track without a ratio.
	///
	/// The producer has no runtime of its own, so the owner drives this: loop on it, or select on it
	/// beside the updates. Errors once the track is closed.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_refresh(&self, waiter: &kio::Waiter) -> std::task::Poll<Result<()>> {
		let _hold = kio::hold();
		take(&self.inner).poll_refresh(waiter)
	}

	/// Publish a new value at `at` (see [`Timed::at`](crate::Timed::at)), emitting a snapshot or a delta automatically.
	///
	/// Returns the encoded size of the frame written, or `None` if the value is unchanged from the
	/// previous publish and nothing was written.
	pub fn update(&mut self, value: &T, at: moq_net::Timestamp) -> Result<Option<usize>> {
		let _hold = kio::hold();
		take(&self.inner).update(value, at)
	}

	/// Edit the current value in place and publish it at `at` (see [`Timed::at`](crate::Timed::at)).
	///
	/// The closure receives the current value: everything published through this producer so far,
	/// composed, or `T::default()` if nothing has been. Edit it in place; on return the result is
	/// published, a no-op if unchanged.
	///
	/// ```no_run
	/// # fn example(producer: &mut moq_json::snapshot::Producer<serde_json::Value>) -> moq_json::Result<()> {
	/// producer.mutate(|catalog| {
	///     catalog["scte35"] = serde_json::json!({ "id": 1 });
	/// }, moq_net::Timestamp::from_millis(100).unwrap())
	/// # }
	/// ```
	///
	/// Independent owners can share one producer and each edit only their own keys: every call starts
	/// from the latest value, so their sections compose instead of clobbering one another. This is
	/// [`modify`](Self::modify) opened and committed for you; take the guard to hold the lock across
	/// several edits, and [`update`](Self::update) to replace the whole value.
	pub fn mutate(&mut self, f: impl FnOnce(&mut T), at: moq_net::Timestamp) -> Result<()>
	where
		T: Default + DeserializeOwned,
	{
		let mut guard = self.modify(at)?;
		f(&mut guard);
		guard.commit()
	}

	/// Edit the current value, publishing on drop at `at` (see [`Timed::at`](crate::Timed::at)).
	///
	/// The returned [`Guard`] derefs to the current value: everything published through this producer
	/// so far, composed, or `T::default()` if nothing has been. Editing it through [`DerefMut`] marks
	/// the guard dirty; when a dirty guard drops it publishes the result, a no-op if unchanged.
	///
	/// A rejected edit never reached the wire, so the current value stays the last one that did. The
	/// owner whose write failed sees the error and can retry; carrying the rejected edit forward would
	/// instead fail every later owner's publish the same way, or publish a value its owner was told
	/// failed.
	///
	/// Reach for this over [`mutate`](Self::mutate) when several edits belong to one publish. The
	/// guard holds the producer's lock for its lifetime, so independent owners are serialized: each
	/// one starts from the latest value and their changes compose instead of clobbering. Don't hold a
	/// guard across an `.await`, since that keeps the lock held while suspended.
	///
	/// Fails if the track is closed. That is the one publication failure that happens in normal
	/// operation, and the guard holds the lock that [`finish`](Self::finish) needs, so nothing is
	/// left to check after the guard drops. Anything else that stops the drop from publishing (a
	/// value that won't serialize, or one too large for a frame) stops the producer with that error:
	/// its open group is given up and its track released, so readers end rather than wait past the
	/// last value, and the next `modify` returns the error here. Call
	/// [`Guard::commit`] to get the error back immediately instead. A panic while the guard is held
	/// discards the in-flight edit rather than publishing a torn value.
	pub fn modify(&mut self, at: moq_net::Timestamp) -> Result<Guard<'_, T>>
	where
		T: Default + DeserializeOwned,
	{
		let inner = take(&self.inner);
		inner.open()?;

		// A published value that does not deserialize as `T` is a bug in the caller, not a reason
		// to start over: seeding `T::default()` here would publish a value with every other field
		// dropped, the clobber this guard exists to prevent.
		let value = match inner.encoder.value() {
			Some(last) => serde_json::from_value(last.clone())?,
			None => T::default(),
		};

		Ok(Guard {
			inner: Some(inner),
			value,
			dirty: false,
			at,
		})
	}

	/// Close the open group, so the deltas already written stop being provisional.
	///
	/// No replacement group opens until the next [`update`](Self::update) or [`poll_refresh`](Self::poll_refresh), which emits a full
	/// snapshot as its first frame even when the value is unchanged. A consumer joining at that group
	/// therefore reads the whole value without the deltas that preceded it.
	///
	/// Idempotent: cutting when no group is open does nothing, so a caller can cut on its own
	/// schedule without tracking what has been published since the last one. Inert when deltas are
	/// disabled, where every frame already gets its own group.
	pub fn cut(&mut self) -> Result<()> {
		let _hold = kio::hold();
		take(&self.inner).cut()
	}

	/// Finish the track, closing any open group, and return the [`Finished`] value.
	///
	/// Clones sharing the track see it ended: their next [`modify`](Self::modify) or
	/// [`update`](Self::update) fails. A finish that fails stops the producer with the cause, which
	/// those clones then report.
	pub fn finish(self) -> Result<Finished<T>> {
		let _hold = kio::hold();
		take(&self.inner).finish()?;
		Ok(Finished {
			inner: self.inner,
			_marker: PhantomData,
		})
	}
}

/// A value whose producer [finished](Producer::finish) it: it can still be read, but not
/// published to.
///
/// Dropping the last handle sharing the track releases it, so new readers can no longer find it.
///
/// ```compile_fail,E0599
/// # fn cannot_update(value: moq_json::snapshot::Finished<u32>) {
/// value.update(&1, moq_net::Timestamp::unscaled(0)).unwrap();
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
		take(&self.inner).track.inner.subscribe()
	}

	/// A watch-only handle to the underlying track's subscriber demand.
	pub fn demand(&self) -> moq_net::track::Demand {
		take(&self.inner).track.inner.demand()
	}
}

/// An RAII editing guard returned by [`Producer::modify`].
///
/// Holds the producer's lock for its lifetime and derefs to the current value. Mutating it through
/// [`DerefMut`] marks it dirty, and dropping a dirty guard publishes the edited value.
///
/// Publishing on drop cannot return an error, so a failure stops the producer instead: its open
/// group is given up, its track released, and the next [`Producer::modify`] returns the error. Call [`commit`](Self::commit) when the
/// caller can act on the failure itself. A panic while the guard is held skips publication, so a
/// torn edit is discarded instead of reaching the wire.
pub struct Guard<'a, T: Serialize> {
	/// Taken only as the guard drops, to unlock before the wakes held while publishing go out.
	inner: Option<MutexGuard<'a, Inner<T>>>,
	value: T,
	dirty: bool,
	at: moq_net::Timestamp,
}

impl<T: Serialize> Guard<'_, T> {
	/// Publish the edited value, returning any error.
	///
	/// Consumes the guard, so the subsequent drop publishes nothing. A no-op if the value was never
	/// mutated. Unlike a drop, a failure here leaves the track open: the caller has the error and
	/// decides what to do with it.
	pub fn commit(mut self) -> Result<()> {
		let _hold = kio::hold();
		let result = self.publish();
		// Unlock while the publish's wakes are still held.
		drop(self);
		result
	}

	/// Publish a dirty value once, clearing the dirty flag so it isn't published again.
	fn publish(&mut self) -> Result<()> {
		if !self.dirty {
			return Ok(());
		}
		self.dirty = false;

		// We already hold the lock, so publish through the held guard rather than re-locking.
		let inner = self.inner.as_mut().expect("locked until the guard drops");
		inner.update(&self.value, self.at)?;
		Ok(())
	}
}

impl<T: Serialize> Deref for Guard<'_, T> {
	type Target = T;

	fn deref(&self) -> &T {
		&self.value
	}
}

impl<T: Serialize> DerefMut for Guard<'_, T> {
	fn deref_mut(&mut self) -> &mut T {
		self.dirty = true;
		&mut self.value
	}
}

impl<T: Serialize> Drop for Guard<'_, T> {
	fn drop(&mut self) {
		let _hold = kio::hold();
		// The in-flight copy may be torn by a panic; keep the last value that reached the wire.
		if !std::thread::panicking()
			&& let Err(err) = self.publish()
		{
			tracing::error!(%err, "failed to publish JSON value on guard drop, stopping the producer");
			if let Some(inner) = self.inner.as_mut() {
				inner.fail(err);
			}
		}
		// Unlock while the publish's wakes, and the released track's, are still held.
		self.inner = None;
	}
}

/// Shared publishing state behind [`Producer`]'s `Arc<Mutex>`.
///
/// A call that may wake a reader (a write, a subscribe, a track ending) opens a [`kio::hold`]
/// before locking: a reader polled inline by its wake may call back into a clone of the producer,
/// so its wake goes out only once the lock is released.
///
/// The track and the encoder are separate fields so a [`Pending`](super::Pending) frame (which
/// borrows the encoder) and the write that consumes it (which borrows the track) don't contend for
/// one `&mut self`.
struct Inner<T> {
	track: Track,
	encoder: Encoder<T>,

	/// Watches for a joiner wanting a group past the largest written.
	refresh: Refresh,

	/// The newest timestamp written, which a refresh restates the value at. A group's timestamps
	/// never decrease, so a later write may not go below it, nor a new group start before it.
	/// `None` before the first write.
	at: Option<moq_net::Timestamp>,

	/// Whether this producer still publishes, or how it ended the track.
	state: crate::state::State,
}

impl<T> Inner<T> {
	/// Refuse further edits once the track can't take another group.
	fn open(&self) -> Result<()> {
		self.state.check()?;

		// The same test `append_group` applies: a boundary declared ahead of the live edge still
		// admits the groups below it. The largest counts every group, even an empty one, so the
		// next group is the one after it.
		let track = self.track.inner.held()?;
		let next = track.largest().map_or(0, |largest| largest.group.saturating_add(1));
		if track.is_closed()
			|| track
				.finished()
				.is_some_and(|end| moq_net::track::Position::group(next) >= end)
		{
			return Err(moq_net::Error::Closed.into());
		}
		Ok(())
	}

	/// Stop publishing with a failure nobody could return, which every later call reports.
	///
	/// The open group is given up and the track released, so a reader waiting past the last value
	/// ends rather than waiting on a producer that will never publish again.
	fn fail(&mut self, err: Error) {
		self.encoder.reset();
		if let Some(group) = self.track.group.take() {
			group.abort();
		}
		self.track.inner.release();
		self.state.abort(err);
		self.refresh.ended();
	}

	/// Close the open group, leaving the next update to open a replacement with a full snapshot.
	fn cut(&mut self) -> Result<()> {
		if self.track.group.is_none() {
			return Ok(());
		}

		// The group closes either way below, so reset first: a `close` error must not leave the
		// encoder emitting deltas against a snapshot whose group is gone.
		self.encoder.reset();
		self.track.cut()
	}
}

impl<T: Serialize> Inner<T> {
	fn update(&mut self, value: &T, at: moq_net::Timestamp) -> Result<Option<usize>> {
		self.open()?;
		let timestamp = self.track.rescale(at)?;
		// Split the borrow so `frame` can hold the encoder while `track` is written through.
		let Inner { track, encoder, .. } = self;

		let Some(frame) = encoder.update(value)? else {
			return Ok(None);
		};

		// A failed write drops `frame` uncommitted, which resets the encoder so the next update
		// resynchronizes with a fresh snapshot. Most failures kill the track outright, but a rejected
		// frame (too large) doesn't, and a delta against a snapshot no consumer ever saw is unreadable.
		// The value stays the last one written, so a refresh restates that rather than the rejection.
		track.write(timestamp, &frame)?;
		let size = frame.payload.len();
		frame.commit();
		if self.at.is_none_or(|newest| timestamp > newest) {
			self.at = Some(timestamp);
			self.refresh.advanced();
		}

		Ok(Some(size))
	}

	fn poll_refresh(&mut self, waiter: &kio::Waiter) -> std::task::Poll<Result<()>> {
		// A finished track still has subscribers draining it, so its demand alone never says stop.
		self.open()?;
		std::task::ready!(self.refresh.poll(self.track.largest, waiter))?;

		let Inner {
			track,
			encoder,
			at,
			refresh,
			..
		} = self;
		// Two groups never share a start, so a refresh at the newest group's own start waits for a
		// later write. Checked before encoding, since a snapshot dropped unwritten resets the encoder.
		let Some(at) = *at else {
			return refresh.park(waiter);
		};
		if !crate::starts_past(track.inner.held()?, at) {
			return refresh.park(waiter);
		}
		// A group was written, so a value was encoded and there is one to restate.
		let Some(frame) = encoder.snapshot()? else {
			return std::task::Poll::Pending;
		};
		track.write(at, &frame)?;
		frame.commit();
		std::task::Poll::Ready(Ok(()))
	}

	fn finish(&mut self) -> Result<()> {
		match &self.state {
			crate::state::State::Open => {}
			crate::state::State::Finished => return Ok(()),
			crate::state::State::Aborted(err) => return Err(err.clone()),
		}
		// The open group goes with the track, so the encoder must not keep emitting deltas into it.
		// Any further update fails on the closed track, but it has to fail as an error rather than by
		// writing a delta with no group to hold it.
		self.encoder.reset();
		if let Err(err) = self.track.finish() {
			// Half-finished, the track could still take groups, so it is released unfinished instead.
			self.fail(err.clone());
			return Err(err);
		}
		self.state = crate::state::State::Finished;
		self.refresh.ended();
		Ok(())
	}
}

/// The track half of [`Inner`]: where an encoded frame goes and how groups are rolled.
struct Track {
	inner: crate::state::Raw,

	/// The group a delta would be appended to, open only while deltas are enabled.
	group: Option<moq_net::group::Producer>,

	/// The start of the newest group written, which a refresh has to pass.
	largest: Option<u64>,

	/// Whether the encoder can emit deltas at all. With them off every frame is a snapshot, so a
	/// group is closed the moment it's written and never held open.
	deltas: bool,
}

impl Track {
	/// Close the open group without opening a replacement.
	fn cut(&mut self) -> Result<()> {
		if let Some(group) = self.group.take() {
			group.finish()?;
		}
		Ok(())
	}

	/// `timestamp` at the track's timescale, or [`moq_net::StreamError::TimestampMismatch`] when it is
	/// unscaled on a timed track, scaled on a scale-less one, or beyond what the scale can hold.
	///
	/// An update checks this before encoding. Found by `write_frame` instead, the mismatch would
	/// come after a snapshot published its group, leaving an empty newest group in place of the
	/// last value, and the dropped frame would reset the encoder, rolling a group for nothing.
	fn rescale(&self, timestamp: moq_net::Timestamp) -> Result<moq_net::Timestamp> {
		Ok(self.inner.held()?.info().rescale(timestamp)?)
	}

	/// Write one encoded frame at a timestamp already [rescaled](Self::rescale) to the track, rolling a
	/// group when it's a snapshot.
	fn write(&mut self, timestamp: moq_net::Timestamp, encoded: &Encoded) -> Result<()> {
		// Check before touching a group. `write_snapshot` closes the previous group and publishes a
		// new one before the frame is written, so discovering the limit inside `write_frame` would
		// leave an empty newest group behind: a snapshot consumer jumps to the newest, so the previous
		// value would be lost even though this update reported an error.
		if encoded.payload.len() as u64 > crate::MAX_GROUP_BYTES {
			return Err(moq_net::Error::Stream(moq_net::StreamError::FrameTooLarge).into());
		}

		match encoded.keyframe {
			true => self.write_snapshot(timestamp, encoded.payload.clone()),
			false => self.write_delta(timestamp, encoded.payload.clone()),
		}
	}

	/// Write a snapshot as the first frame of a new group starting at `timestamp`, then close the
	/// previous group.
	///
	/// A start at or before the newest group's is [`moq_net::StreamError::TimestampMismatch`], and a
	/// frame too large [`moq_net::StreamError::FrameTooLarge`]: both are refused before the previous
	/// group closes, leaving no group behind.
	fn write_snapshot(&mut self, timestamp: moq_net::Timestamp, payload: bytes::Bytes) -> Result<()> {
		let group = self.inner.held()?.append_group(Frame::new(timestamp, payload))?;
		self.largest = Some(group.start);

		// The previous group is complete; no more frames will be appended to it. One that can't
		// close (already aborted) fails the write, taking the group just published with it rather
		// than leaving it to drop as `Dropped`.
		if let Some(previous) = self.group.take()
			&& let Err(err) = previous.finish()
		{
			group.abort();
			return Err(err.into());
		}

		match self.deltas {
			// Keep the group open so future deltas can be appended to it.
			true => self.group = Some(group),
			// One frame per group, identical to a plain JSON track.
			false => drop(group.finish()?),
		}

		Ok(())
	}

	/// Append a delta to the group the last snapshot opened.
	fn write_delta(&mut self, timestamp: moq_net::Timestamp, payload: bytes::Bytes) -> Result<()> {
		let group = self
			.group
			.as_mut()
			.expect("the encoder only emits a delta after a snapshot opened a group");
		group.write_frame(Frame::new(crate::frame_time(group, timestamp), payload))?;
		Ok(())
	}

	fn finish(&mut self) -> Result<()> {
		if let Some(group) = self.group.take() {
			group.finish()?;
		}
		// Another handle may have declared the end already, which stands. This shared state
		// keeps its own clone, whose appends the end refuses.
		let track = self.inner.held()?;
		if track.finished().is_none() {
			drop(track.clone().finish()?);
		}
		Ok(())
	}
}

#[cfg(test)]
mod tests {
	use std::task::Poll;

	use serde_json::{Value, json};

	use super::*;

	/// A publish wakes a reader waiting for the next group, which, polled inline by its wake, must
	/// find the producer unlocked: after a commit, and after a guard's failed publish on drop releases
	/// the track.
	#[test]
	fn a_guard_wakes_its_reader_unlocked() {
		let track = moq_net::broadcast::Info::new()
			.produce()
			.create_track("test", moq_net::track::Info::default())
			.unwrap();
		let mut reader = track.subscribe(None);
		let mut producer = Producer::<Value>::new(track, Config::default());
		let (waiter, reentry) = crate::state::reentrant(producer.inner.clone());
		assert!(reader.poll_recv_group(&waiter).is_pending());

		let mut guard = producer.modify(moq_net::Timestamp::unscaled(0)).unwrap();
		*guard = json!({ "n": 1 });
		guard.commit().unwrap();
		assert!(reentry.reentered(), "the commit's wake was not delivered once unlocked");

		let (waiter, reentry) = crate::state::reentrant(producer.inner.clone());
		assert!(matches!(reader.poll_recv_group(&waiter), Poll::Ready(Ok(Some(_)))));
		assert!(reader.poll_recv_group(&waiter).is_pending());
		*producer.modify(moq_net::Timestamp::unscaled(1)).unwrap() =
			json!({ "big": "x".repeat(crate::MAX_GROUP_BYTES as usize + 1) });
		assert!(
			reentry.reentered(),
			"the release's wake was not delivered once unlocked"
		);
	}

	/// A released track is still the track a caller's own producer clone serves, so a later
	/// subscriber reads what that clone writes rather than a track that already ended.
	#[test]
	fn a_released_track_still_serves_a_retained_clone() {
		let track = moq_net::broadcast::Info::new()
			.produce()
			.create_track("test", moq_net::track::Info::default())
			.unwrap();
		let raw = track.clone();
		let mut producer = Producer::<Value>::new(track, Config::default());
		producer
			.update(&json!({ "n": 1 }), moq_net::Timestamp::unscaled(0))
			.unwrap();
		*producer.modify(moq_net::Timestamp::unscaled(1)).unwrap() =
			json!({ "big": "x".repeat(crate::MAX_GROUP_BYTES as usize + 1) });
		assert!(producer.modify(moq_net::Timestamp::unscaled(1)).is_err());

		// The failure gave up the open group, so a late subscriber finds nothing yet, but the track
		// is still open: it reads what the retained clone writes next.
		let waiter = kio::Waiter::noop();
		let mut late = producer.consume();
		assert!(late.poll_recv_group(&waiter).is_pending());
		let _group = raw
			.append_group(Frame::new(moq_net::Timestamp::unscaled(1), b"{}".as_slice()))
			.unwrap();
		assert!(matches!(late.poll_recv_group(&waiter), Poll::Ready(Ok(Some(_)))));
	}

	/// A previous group already ended short fails the next snapshot, which gives up the group it just
	/// published rather than leaving it to drop.
	#[test]
	fn a_previous_group_that_cannot_close_aborts_the_next() {
		let track = moq_net::broadcast::Info::new()
			.produce()
			.create_track("test", moq_net::track::Info::default())
			.unwrap();
		// Oldest first, as published.
		let mut groups = track.subscribe(
			moq_net::track::Subscription::default()
				.with_ranges([moq_net::track::Range::default().with_order(moq_net::track::Order::Ascending)]),
		);
		let mut producer = Producer::<Value>::new(track, Config::default().with_deltas(true));
		producer
			.update(&json!({ "n": 1 }), moq_net::Timestamp::unscaled(1))
			.unwrap();

		let mut inner = producer.inner.lock().unwrap();
		// Swap in a group whose track already dropped, keeping the handle.
		let other = moq_net::broadcast::Info::new()
			.produce()
			.create_track("other", moq_net::track::Info::default())
			.unwrap();
		let aborted = other
			.append_group(Frame::new(moq_net::Timestamp::unscaled(1), b"{}".as_slice()))
			.unwrap();
		drop(other);
		let open = inner.track.group.replace(aborted).expect("an open group");
		let _finished = open.finish().unwrap();
		let err = inner
			.track
			.write_snapshot(moq_net::Timestamp::unscaled(2), bytes::Bytes::from_static(b"{}"))
			.unwrap_err();
		assert!(matches!(err, crate::Error::Net(_)), "{err}");
		assert!(inner.track.group.is_none());
		drop(inner);

		let waiter = kio::Waiter::noop();
		let mut read = 0;
		while let Poll::Ready(Ok(Some(mut group))) = groups.poll_recv_group(&waiter) {
			let ended = loop {
				match group.poll_read_frame(&waiter) {
					Poll::Ready(Ok(Some(_))) => continue,
					other => break other,
				}
			};
			read += 1;
			assert!(matches!(ended, Poll::Ready(Ok(None))), "{ended:?}");
		}
		// The first group finished; the one the failed write published was given up before the
		// reader took it, so it is never handed out.
		assert_eq!(read, 1);
	}
}

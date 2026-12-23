//! Publishing a window over a track: an [`Encoder`] plus the track it writes to.

use std::marker::PhantomData;
use std::sync::{Arc, Mutex};

use serde::Serialize;
use serde_json::Value;

use super::Encoder;

pub use super::Config;
use crate::Result;
use crate::state::{Lifecycle, Rolling};

/// Publishes a sliding window of JSON records over a track.
///
/// An [`Encoder`] that owns its track: it writes each encoded frame and rolls a group whenever the
/// encoder emits a header. When something else already owns the track, use the [`Encoder`] directly.
///
/// A group runs until a joiner wants a fresh one, which [`poll_refresh`](Self::poll_refresh) answers, or until
/// it reaches the encoder's caps. Set the track's [`refresh`](moq_net::track::Info::refresh) ratio
/// when creating it, or joins never ask.
///
/// Cheaply clonable: clones share one underlying track and window, like other MoQ producers.
///
/// [`finish`](Self::finish) a complete window. Dropping the last clone unfinished closes the track,
/// so an on-demand publisher may drop it once its [`demand`](Self::demand) goes idle. A reader
/// still reading then reads [`moq_net::Error::Dropped`] from a track the publisher created, but a
/// track a request served is renewed: the broadcast's handler is asked for it again.
///
/// Records are numbered across the window's groups, so it has a single incarnation: a later
/// producer of the same track name would number its records afresh. Don't drop and recreate one
/// a reader may still want under the same name; keep it while idle, or publish a fresh window
/// under a new name or broadcast.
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
	/// Create a producer that publishes to the given track.
	pub fn new(track: moq_net::track::Producer, config: Config) -> Self {
		Self {
			inner: Arc::new(Mutex::new(Inner {
				state: Lifecycle::open(Rolling::new(track, true)),
				encoder: Encoder::new(config),
			})),
			_marker: PhantomData,
		}
	}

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

	/// `timestamp`, or the first tick after everything the track holds when a new group could not
	/// start there: see [`moq_net::track::Producer::at_or_after`].
	///
	/// Any edit may open a group, so one stamped from a clock asks this first. Errors once this
	/// producer finished or failed.
	pub fn at_or_after(&self, timestamp: moq_net::Timestamp) -> Result<moq_net::Timestamp> {
		crate::state::lock(&self.inner).state.active()?.at_or_after(timestamp)
	}

	/// The retained checkpoint suffix, oldest first.
	///
	/// This is the complete window unless [`Config::checkpoint_records`] is set.
	pub fn window(&self) -> Vec<Value> {
		crate::state::lock(&self.inner).encoder.window()
	}

	/// Absolute index of the oldest retained record, and of the next to be pushed.
	pub fn range(&self) -> std::ops::Range<u64> {
		crate::state::lock(&self.inner).encoder.range()
	}

	/// Drop `count` records from the front at `at` (see [`Timed::at`](crate::Timed::at)).
	///
	/// A no-op when the window is already empty, and clamped to what it holds, so a caller can trim
	/// unconditionally.
	pub fn pop(&mut self, count: u64, at: moq_net::Timestamp) -> Result<()> {
		let _hold = kio::hold();
		crate::state::lock(&self.inner).pop(count, at)
	}

	/// Close the open group, leaving the next edit to open a replacement with a header.
	///
	/// Idempotent: cutting when no group is open does nothing. A caller that stores complete groups
	/// cuts after its edits, so every edit so far sits in a group no later frame can extend.
	pub fn cut(&mut self) -> Result<()> {
		let _hold = kio::hold();
		crate::state::lock(&self.inner).cut()
	}

	/// Wait for a joiner to want a fresh group, then restate the window in a header opening one.
	///
	/// A join wants one once the open group's ops outweigh the track's
	/// [`refresh`](moq_net::track::Info::refresh) ratio times its header (see
	/// [`Demand::wanted`](moq_net::track::Demand::wanted)). It is a soft trigger: that joiner still
	/// reads the cached group, then the new one. The header starts one tick after the newest
	/// timed edit, or at the newest scale-less key. While the edit is at the group's own start,
	/// the refresh waits for a later one. Nothing happens before the first edit, or on a
	/// track without a ratio.
	///
	/// The producer has no runtime of its own, so the owner drives this: loop on it, or select on it
	/// beside the edits. Errors once the track is finished or closed.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_refresh(&self, waiter: &kio::Waiter) -> std::task::Poll<Result<()>> {
		let _hold = kio::hold();
		crate::state::lock(&self.inner).poll_refresh(waiter)
	}

	/// Finish the track, closing any open group, and return the [`Finished`] window.
	///
	/// Clones sharing the track see it ended: their edits fail with [`moq_net::Error::Closed`]. A
	/// finish that fails gives up the open group instead, and those clones then report its cause.
	pub fn finish(self) -> Result<Finished<T>> {
		let _hold = kio::hold();
		crate::state::lock(&self.inner).finish()?;
		Ok(Finished {
			inner: self.inner,
			_marker: PhantomData,
		})
	}
}

impl<T: Serialize> Producer<T> {
	/// Append a record at `at` (see [`Timed::at`](crate::Timed::at)).
	pub fn push(&mut self, value: &T, at: moq_net::Timestamp) -> Result<()> {
		let _hold = kio::hold();
		crate::state::lock(&self.inner).push(value, at)
	}
}

/// A window whose producer [finished](Producer::finish) it: it can still be read, but not edited.
///
/// Dropping the last handle sharing the track releases it, so new readers can no longer find it.
///
/// ```compile_fail,E0599
/// # fn cannot_push(window: moq_json::window::Finished<u32>) {
/// window.push(&1, moq_net::Timestamp::unscaled(0)).unwrap();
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

	/// The retained checkpoint suffix, oldest first; see [`Producer::window`].
	pub fn window(&self) -> Vec<Value> {
		crate::state::lock(&self.inner).encoder.window()
	}

	/// Absolute index of the oldest retained record, and of the next one; see [`Producer::range`].
	pub fn range(&self) -> std::ops::Range<u64> {
		crate::state::lock(&self.inner).encoder.range()
	}

	/// A watch-only handle to the underlying track's subscriber demand.
	pub fn demand(&self) -> moq_net::track::Demand {
		crate::state::lock(&self.inner).state.demand()
	}
}

/// Shared publishing state behind [`Producer`]'s `Arc<Mutex>`.
///
/// A call that may wake a reader (a write, a subscribe, a track ending) opens a [`kio::hold`]
/// before locking: a reader polled inline by its wake may call back into a clone of the producer,
/// so its wake goes out only once the lock is released.
///
/// The lifecycle state and the encoder are separate fields so a [`Pending`](super::Pending) frame
/// (which borrows the encoder) and the write that consumes it (which borrows the open track) don't
/// contend for one `&mut self`.
struct Inner<T> {
	state: Lifecycle<Rolling>,
	encoder: Encoder<T>,
}

impl<T> Inner<T> {
	fn pop(&mut self, count: u64, at: moq_net::Timestamp) -> Result<()> {
		let Inner { state, encoder } = self;
		let track = state.active_mut()?;
		track.ensure_open()?;
		let at = track.rescale(at)?;

		let Some(frame) = encoder.pop(count)? else {
			return Ok(());
		};

		// A failed write drops the frame uncommitted. The pop is discarded, and the next edit opens a
		// new group, since a consumer may hold the group the frame was meant for.
		track.write(at, frame.keyframe, frame.payload.clone())?;
		frame.commit();
		track.note_timestamp(at);

		Ok(())
	}

	fn poll_refresh(&mut self, waiter: &kio::Waiter) -> std::task::Poll<Result<()>> {
		let Inner { state, encoder } = self;
		let track = state.active_mut()?;
		let at = std::task::ready!(track.poll_refresh(waiter))?;
		let frame = encoder.snapshot()?;
		track.write(at, frame.keyframe, frame.payload.clone())?;
		frame.commit();
		std::task::Poll::Ready(Ok(()))
	}

	fn cut(&mut self) -> Result<()> {
		let Lifecycle::Open(track) = &mut self.state else {
			return Ok(());
		};
		let Some(group) = track.group.take() else {
			return Ok(());
		};
		// The group closes either way, so reset first: a `close` error must not leave the encoder
		// appending ops to a group that is gone.
		self.encoder.reset();
		group.finish()?;
		Ok(())
	}

	fn finish(&mut self) -> Result<()> {
		let Inner { state, encoder } = self;
		state.finish_rolling(|| encoder.reset())
	}
}

impl<T: Serialize> Inner<T> {
	fn push(&mut self, value: &T, at: moq_net::Timestamp) -> Result<()> {
		let Inner { state, encoder } = self;
		let track = state.active_mut()?;
		track.ensure_open()?;
		let at = track.rescale(at)?;

		let frame = encoder.push(value)?;
		track.write(at, frame.keyframe, frame.payload.clone())?;
		frame.commit();
		track.note_timestamp(at);

		Ok(())
	}
}

#[cfg(test)]
mod tests {
	use std::task::Poll;

	use futures::FutureExt;
	use moq_net::frame::Frame;
	use serde_json::{Value, json};

	use super::*;
	use crate::on_demand::OnDemand;

	/// Serve a reader's lookup of the on-demand window with a producer holding one record,
	/// returning it and the reader.
	fn serve(broadcast: &mut OnDemand) -> (Producer<Value>, moq_net::track::Subscriber) {
		let (track, reader) = broadcast.serve();
		let mut producer = Producer::<Value>::new(track, Config::default());
		producer
			.push(&json!({ "n": 1 }), moq_net::Timestamp::unscaled(1))
			.unwrap();
		(producer, reader)
	}

	/// How a reader's track ends once it has read everything available.
	fn ending(groups: &mut moq_net::track::Subscriber) -> Poll<moq_net::Result<()>> {
		let waiter = kio::Waiter::noop();
		loop {
			let mut group = match groups.poll_recv_group(&waiter) {
				Poll::Ready(Ok(Some(group))) => group,
				Poll::Ready(Ok(None)) => return Poll::Ready(Ok(())),
				Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
				Poll::Pending => return Poll::Pending,
			};
			loop {
				match group.poll_read_frame(&waiter) {
					Poll::Ready(Ok(Some(_))) => continue,
					Poll::Ready(Ok(None)) => break,
					Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
					Poll::Pending => return Poll::Pending,
				}
			}
		}
	}

	/// A window nobody reads any more ends cleanly when its producer drops unfinished, and a later
	/// reader's lookup asks for a fresh window.
	#[test]
	fn an_unwanted_window_drops_cleanly() {
		let mut broadcast = OnDemand::new("window");
		let (producer, reader) = serve(&mut broadcast);
		drop(reader);
		let demand = producer.demand();
		assert!(!demand.wanted());

		drop(producer);
		let closed = demand.closed().now_or_never();
		assert!(matches!(closed, Some(Ok(()))), "{closed:?}");
		assert!(!broadcast.asked_again());

		let (producer, mut reader) = serve(&mut broadcast);
		let _finished = producer.finish().unwrap();
		assert!(matches!(ending(&mut reader), Poll::Ready(Ok(()))));
	}

	/// A previous group already ended short fails the next header, which gives up the group it
	/// just published rather than leaving it to drop.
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
		let mut producer = Producer::<Value>::new(track, Config::default());
		producer
			.push(&json!({ "n": 1 }), moq_net::Timestamp::unscaled(1))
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
		let open = inner
			.state
			.active_mut()
			.unwrap()
			.group
			.replace(aborted)
			.expect("an open group");
		let _finished = open.finish().unwrap();
		let err = inner
			.state
			.active_mut()
			.unwrap()
			.write_keyframe(moq_net::Timestamp::unscaled(2), bytes::Bytes::from_static(b"{}"))
			.unwrap_err();
		assert!(matches!(err, crate::Error::Net(_)), "{err}");
		assert!(inner.state.active().unwrap().group.is_none());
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

	/// A failed finish releases the track while the producer is locked, and the reader waiting for
	/// the next group, polled inline by its wake, must find the lock free.
	#[test]
	fn a_failed_finish_wakes_its_reader_unlocked() {
		let track = moq_net::broadcast::Info::new()
			.produce()
			.create_track("test", moq_net::track::Info::default())
			.unwrap();
		let mut reader = track.subscribe(None);
		let mut producer = Producer::<Value>::new(track, Config::default());
		producer
			.push(&json!({ "n": 1 }), moq_net::Timestamp::unscaled(1))
			.unwrap();

		// Swap in a group whose track already dropped, which can't finish.
		let other = moq_net::broadcast::Info::new()
			.produce()
			.create_track("other", moq_net::track::Info::default())
			.unwrap();
		let aborted = other
			.append_group(Frame::new(moq_net::Timestamp::unscaled(1), b"{}".as_slice()))
			.unwrap();
		drop(other);
		let open = producer
			.inner
			.lock()
			.unwrap()
			.state
			.active_mut()
			.unwrap()
			.group
			.replace(aborted);
		let _finished = open.expect("an open group").finish().unwrap();

		let (waiter, reentry) = crate::state::reentrant(producer.inner.clone());
		assert!(matches!(reader.poll_recv_group(&waiter), Poll::Ready(Ok(Some(_)))));
		assert!(reader.poll_recv_group(&waiter).is_pending());
		assert!(producer.clone().finish().is_err());
		assert!(
			reentry.reentered(),
			"the reader was not woken, or was woken under the lock"
		);
	}

	/// A finish that fails releases the track, so a reader waiting past the last group ends while
	/// clones of the producer are still held, and those clones report the cause.
	#[test]
	fn a_failed_finish_releases_the_track() {
		let track = moq_net::broadcast::Info::new()
			.produce()
			.create_track("test", moq_net::track::Info::default())
			.unwrap();
		let mut reader = track.subscribe(None);
		let mut producer = Producer::<Value>::new(track, Config::default());
		producer
			.push(&json!({ "n": 1 }), moq_net::Timestamp::unscaled(1))
			.unwrap();

		// Swap in a group whose track already dropped, which can't finish.
		let other = moq_net::broadcast::Info::new()
			.produce()
			.create_track("other", moq_net::track::Info::default())
			.unwrap();
		let aborted = other
			.append_group(Frame::new(moq_net::Timestamp::unscaled(1), b"{}".as_slice()))
			.unwrap();
		drop(other);
		let open = producer
			.inner
			.lock()
			.unwrap()
			.state
			.active_mut()
			.unwrap()
			.group
			.replace(aborted);
		let _finished = open.expect("an open group").finish().unwrap();

		assert!(producer.clone().finish().is_err());
		assert!(matches!(ending(&mut reader), Poll::Ready(Err(_))));
		assert!(
			producer
				.push(&json!({ "n": 2 }), moq_net::Timestamp::unscaled(2))
				.is_err()
		);
		assert!(producer.demand().closed().now_or_never().is_some());
		assert!(matches!(ending(&mut producer.consume()), Poll::Ready(Err(_))));
	}
}

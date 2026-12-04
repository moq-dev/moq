//! Fastest-reader pacing: how far a group's writer reads ahead of its furthest reader.
//!
//! Readers report the frames they take; a paced writer (a session's ingest) stops reading
//! its upstream stream while it is more than its window past the end of the last frame the
//! fastest reader took, so stream flow control pushes back to the publisher. Only the
//! fastest reader counts: a slower one is never waited on, and falls off the group's
//! front as the live tail sheds.
//!
//! Ingest's window is the stream receive credit its transport grants, capped at [`AHEAD`]
//! (see [`window`]), so a hop holds about what its upstream peer can have in flight on
//! that stream; twice that on a transport that shapes a paced stream's credit to the room
//! left, which then buffers in the group what the transport no longer does. A local
//! writer, which has no transport, uses [`AHEAD`] itself.
//!
//! Progress is in bytes on one scale per group copy: each frame entering the copy's log
//! ends where the frames before it, payload and slot, add up to. A frame larger than the
//! window never stalls its writer, since a reader that took every committed frame is
//! waiting on the writer.

use std::sync::{
	Mutex, OnceLock, PoisonError,
	atomic::{AtomicBool, AtomicU64, Ordering},
};
use std::task::Waker;

use super::cache;
use super::group::MAX_CACHE_BYTES;
#[cfg(any(test, feature = "async"))]
use crate::transport::ReceiveWindow;

/// The furthest a paced writer runs ahead of its group's fastest reader: half the live
/// tail, so the other half stays behind the fastest reader for slower ones.
pub(crate) const AHEAD: u64 = MAX_CACHE_BYTES / 2;

/// How far ingest reading a stream runs ahead of its group's fastest reader: the credit one
/// stream may hold under `receive`, the windows its transport grants, capped at [`AHEAD`].
///
/// A transport that reports no window never pauses a stream, so its window is moot.
#[cfg(any(test, feature = "async"))]
pub(crate) fn window(receive: Option<ReceiveWindow>) -> u64 {
	receive.map_or(AHEAD, |receive| {
		let stream = receive.stream.min(AHEAD);
		receive
			.connection
			.map_or(stream, |connection| stream.min(connection.get()))
	})
}

/// One group copy's reader progress, shared by its writer and every cursor.
#[derive(Default)]
pub(super) struct Pace {
	// Where the last frame the fastest reader took ends.
	read: AtomicU64,
	// Where the last committed frame ends.
	written: AtomicU64,
	// Where the last frame shed from the copy's front ends: a reader short of it fell off.
	front: AtomicU64,
	// Set while the writer waits on `read`, so a read wakes it without locking otherwise.
	parked: AtomicBool,
	// The writer's waker: a group has one writer, so one slot, far smaller than a list.
	writer: Mutex<Option<Waker>>,
	// Told when the fastest reader takes a frame the copy still holds, set only while its
	// session has a live-edge budget to shed those frames toward.
	report: OnceLock<cache::Report>,
}

impl Pace {
	/// A reader took the frame ending at `end`, and every frame before it.
	pub fn took(&self, end: u64) {
		// The common case, a reader trailing the fastest one, writes nothing.
		if self.read.load(Ordering::Relaxed) >= end {
			return;
		}
		// SeqCst pairs with `park`: either this sees the writer parked, or it sees the read.
		self.read.fetch_max(end, Ordering::SeqCst);
		self.wake();
		if let Some(report) = self.report.get()
			&& end > self.front.load(Ordering::SeqCst)
		{
			report.took();
		}
	}

	/// Report reader progress through `report`, so the copy's session, past its live-edge
	/// budget, visits only the edges with taken frames to shed.
	pub fn report(&self, report: cache::Report) {
		let _ = self.report.set(report);
	}

	/// Report the taken frames the copy still holds again, as a frame read does: a shed that
	/// had to leave some now may take them.
	pub fn retake(&self) {
		// SeqCst pairs with the fence a reclaim's shed takes: either that shed sees what made
		// the frames sheddable, or this sees the track unlisted.
		std::sync::atomic::fence(Ordering::SeqCst);
		if let Some(report) = self.report.get()
			&& self.read() > self.front.load(Ordering::SeqCst)
		{
			report.took();
		}
	}

	/// Report the taken frames the copy holds again, even when every slice they came from is shed:
	/// a shed that had to leave inflated ones now may take them.
	pub fn retake_inflated(&self) {
		// SeqCst pairs with the fence a reclaim's shed takes, as [`Self::retake`] does.
		std::sync::atomic::fence(Ordering::SeqCst);
		if let Some(report) = self.report.get() {
			report.took();
		}
	}

	/// The inflated copy this group shares with its other copies decoded further, which may let
	/// the live edge shed more of its slices, even when this copy is not the edge: the edge's
	/// own reads cannot tell.
	pub fn decoded(&self) {
		// SeqCst pairs with the fence a reclaim's shed takes, as [`Self::retake`] does.
		std::sync::atomic::fence(Ordering::SeqCst);
		if let Some(report) = self.report.get() {
			report.decoded();
		}
	}

	/// Wake the writer, if parked, since what it waits on changed.
	fn wake(&self) {
		// A load first, so a writer not parked costs a read rather than a locked swap; still
		// SeqCst, to stay in the order `park` pairs with.
		if self.parked.load(Ordering::SeqCst) && self.parked.swap(false, Ordering::SeqCst) {
			let writer = self.writer.lock().unwrap_or_else(PoisonError::into_inner).take();
			// Through kio, so a wake made under a hold (a reclaim's) waits for it.
			if let Some(writer) = writer {
				kio::wake(writer);
			}
		}
	}

	/// A reader took every frame committed so far, such as by taking the open one.
	pub fn took_committed(&self) {
		self.took(self.written());
	}

	/// Count a committed frame costing `cost`, returning where it ends.
	///
	/// Called under the group's lock, so commits never race.
	pub fn commit(&self, cost: u64) -> u64 {
		let end = self.written() + cost;
		self.written.store(end, Ordering::Release);
		end
	}

	/// The copy shed every frame up to the one ending at `end`, which may leave the
	/// fastest reader fallen off, so the writer no longer waits on it.
	pub fn shed(&self, end: u64) {
		// SeqCst pairs with `park`, as a read does.
		self.front.fetch_max(end, Ordering::SeqCst);
		self.wake();
	}

	/// Where the last committed frame ends.
	pub fn written(&self) -> u64 {
		self.written.load(Ordering::Acquire)
	}

	/// Where the last frame the fastest reader took ends.
	pub fn read(&self) -> u64 {
		self.read.load(Ordering::Acquire)
	}

	/// Whether a writer `partial` bytes into an uncommitted frame is more than `window`
	/// bytes past the fastest reader, given it read up to `read`.
	///
	/// Never while that reader took every committed frame, since it is waiting on the
	/// writer, nor once the frames it has yet to take were shed, since it fell off.
	pub fn paced(&self, read: u64, partial: u64, window: u64) -> bool {
		let written = self.written();
		read < written && read >= self.front.load(Ordering::SeqCst) && written.saturating_add(partial) - read > window
	}

	/// Whether the writer is paced, as [`Self::paced`] judges it now.
	pub fn ahead(&self, partial: u64, window: u64) -> bool {
		self.paced(self.read.load(Ordering::SeqCst), partial, window)
	}

	/// How many more bytes a writer `partial` bytes into an uncommitted frame may take
	/// before it is more than `window` past the fastest reader, or `None` once nothing holds
	/// it back: that reader fell off, or the writer is past the window with no reader owed
	/// the group (`owed` false, asked only then), so it reads on and sheds.
	///
	/// Measured from where readers got even before one holds the group, since the first to
	/// arrive starts there.
	pub fn room(&self, partial: u64, window: u64, owed: impl FnOnce() -> bool) -> Option<u64> {
		let read = self.read.load(Ordering::SeqCst);
		if read < self.front.load(Ordering::SeqCst) {
			return None;
		}
		let lead = self.written().saturating_add(partial).saturating_sub(read);
		match window.checked_sub(lead) {
			Some(room) => Some(room),
			None => owed().then_some(0),
		}
	}

	/// Register `waiter` for the next read or shed, returning how far readers got, read
	/// after registering so a read in between is never missed; [`Self::paced`] reads the
	/// front after it too.
	pub fn park(&self, waiter: &kio::Waiter) -> u64 {
		let mut writer = self.writer.lock().unwrap_or_else(PoisonError::into_inner);
		match &mut *writer {
			Some(waker) => waker.clone_from(waiter.waker()),
			None => *writer = Some(waiter.waker().clone()),
		}
		drop(writer);
		self.parked.store(true, Ordering::SeqCst);
		self.read.load(Ordering::SeqCst)
	}
}

#[cfg(test)]
mod tests {
	use crate::frame::Frame;
	use std::sync::Arc;
	use std::task::Poll;

	use bytes::Bytes;

	use super::*;
	use crate::{Error, frame, group};

	const MB: usize = 1 << 20;

	struct Flag(AtomicBool);

	impl std::task::Wake for Flag {
		fn wake(self: Arc<Self>) {
			self.0.store(true, Ordering::SeqCst);
		}
	}

	impl Flag {
		fn woken(&self) -> bool {
			self.0.swap(false, Ordering::SeqCst)
		}
	}

	fn flag() -> (Arc<Flag>, kio::Waiter) {
		let flag = Arc::new(Flag(AtomicBool::new(false)));
		let waiter = kio::Waiter::new(std::task::Waker::from(flag.clone()));
		(flag, waiter)
	}

	/// An untimed group with `frames` frames of a megabyte each.
	fn written(frames: usize) -> group::Producer {
		let mut group = group::Info { start: 0 }.produce_untimed();
		let payload = Bytes::from(vec![0u8; MB]);
		for _ in 0..frames {
			group
				.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), payload.clone()))
				.unwrap();
		}
		group
	}

	fn info(size: usize) -> frame::Info {
		frame::Info {
			size: size as u64,
			timestamp: crate::Timestamp::unscaled(0),
		}
	}

	fn read(reader: &mut group::Consumer) {
		let Poll::Ready(Ok(Some(_))) = reader.poll_read_frame(&kio::Waiter::noop()) else {
			panic!("a committed frame is ready");
		};
	}

	/// A writer more than the window ahead of its fastest reader waits, and that reader
	/// taking frames lets it on; a slower reader is never waited on.
	#[test]
	fn the_fastest_reader_paces_the_writer() {
		let (flag, waiter) = flag();
		let mut group = written(15);
		let mut fast = group.consume();
		let _slow = group.consume();
		assert_eq!(
			group.poll_paced(&waiter, 0, AHEAD),
			Poll::Ready(()),
			"within the window"
		);

		group
			.write_frame(Frame::new(
				crate::Timestamp::unscaled(group.start),
				Bytes::from(vec![0u8; MB]),
			))
			.unwrap();
		assert_eq!(group.poll_paced(&waiter, 0, AHEAD), Poll::Pending, "past the window");
		assert!(!flag.woken());

		// A batch read takes several frames at once, which the writer counts as read.
		read(&mut fast);
		assert!(flag.woken(), "the fastest reader's read wakes the writer");
		assert_eq!(group.poll_paced(&waiter, 0, AHEAD), Poll::Ready(()));
	}

	/// Ingest paces at its stream's receive credit, so a writer stops once that much is
	/// past its fastest reader rather than half the live tail.
	#[test]
	fn a_smaller_window_paces_sooner() {
		let (_flag, waiter) = flag();
		let group = written(3);
		let _reader = group.consume();
		let credit = window(Some(ReceiveWindow::new(
			std::num::NonZeroU64::new(4 * MB as u64),
			MB as u64,
		)));
		assert_eq!(credit, MB as u64);
		assert_eq!(group.poll_paced(&waiter, 0, AHEAD), Poll::Ready(()), "within the cap");
		assert_eq!(group.poll_paced(&waiter, 0, credit), Poll::Pending, "past the credit");
	}

	/// The window is a stream's credit, no more than the connection's and never past the
	/// ahead half of the live tail, which keeps the behind half for slower readers.
	#[test]
	fn the_window_is_the_stream_credit_capped() {
		let mb = MB as u64;
		assert_eq!(window(None), AHEAD, "a transport without windows never pauses");
		assert_eq!(
			window(Some(ReceiveWindow::new(std::num::NonZeroU64::new(4 * mb), mb))),
			mb
		);
		assert_eq!(
			window(Some(ReceiveWindow::new(std::num::NonZeroU64::new(mb / 2), mb))),
			mb / 2
		);
		assert_eq!(window(Some(ReceiveWindow::new(None, 64 * mb))), AHEAD);
	}

	/// A one-byte frame whose properties hold `metadata` bytes.
	#[cfg(feature = "async")]
	fn fielded(id: u64, metadata: usize) -> frame::Header {
		use crate::model::object::{Block, Fields, Properties};
		let block = Block {
			bytes: Bytes::from(vec![0u8; metadata]),
			immutable: false,
		};
		frame::Header {
			info: frame::Info {
				size: 1,
				timestamp: crate::Timestamp::unscaled(0),
			},
			fields: Some(Arc::new(Fields {
				id,
				properties: Properties { block: Some(block) },
			})),
			inflated: None,
		}
	}

	/// Metadata counts toward the window as it does toward the live tail, both committed
	/// and to admit a frame, so frames whose properties outweigh their payloads are paced.
	#[test]
	#[cfg(feature = "async")]
	fn metadata_counts_toward_the_window() {
		let (_flag, waiter) = flag();
		let mut group = group::Info { start: 0 }.produce_untimed();
		let _reader = group.consume();
		for id in 0..15 {
			let mut frame = group.create_object(fielded(id, MB)).unwrap();
			frame.write(Bytes::from_static(b"f")).unwrap();
			group = frame.finish().unwrap();
		}
		let group = crate::recv::Group::new(group);
		assert_eq!(group.poll_admit(&waiter, &fielded(15, 0), AHEAD), Poll::Ready(()));
		assert_eq!(
			group.poll_admit(&waiter, &fielded(15, 2 * MB), AHEAD),
			Poll::Pending,
			"its metadata would pass the window"
		);
	}

	/// Bytes measure the window, not frames, so an open frame counts as it fills.
	#[test]
	fn an_open_frame_counts_toward_the_window() {
		let (_flag, waiter) = flag();
		let group = written(15);
		let _reader = group.consume();
		let mut frame = group
			.create_frame(frame::Info {
				size: 2 * MB as u64,
				timestamp: crate::Timestamp::unscaled(0),
			})
			.unwrap();
		assert_eq!(frame.poll_ready(&waiter, AHEAD), Poll::Ready(()));
		frame.write(Bytes::from(vec![0u8; MB])).unwrap();
		assert_eq!(frame.poll_ready(&waiter, AHEAD), Poll::Pending);
	}

	/// A frame is admitted only once its declared size fits the window, since admitting
	/// it trims the tail to fit, which would otherwise shed what the reader still wants.
	#[test]
	fn a_large_frame_waits_to_be_admitted() {
		let (flag, waiter) = flag();
		let group = written(15);
		let mut reader = group.consume();
		assert_eq!(group.poll_paced(&waiter, 20 * MB as u64, AHEAD), Poll::Pending);
		while reader.poll_read_frame(&kio::Waiter::noop()).is_ready() {}
		assert!(flag.woken());
		assert_eq!(
			group.poll_paced(&waiter, 20 * MB as u64, AHEAD),
			Poll::Ready(()),
			"the reader took everything, so the frame sheds nothing it wants"
		);
	}

	/// A group nobody reads keeps writing, and a parked writer moves on once its last
	/// reader leaves.
	#[test]
	fn a_group_without_readers_never_waits() {
		let (flag, waiter) = flag();
		let group = written(16);
		assert_eq!(group.poll_paced(&waiter, 0, AHEAD), Poll::Ready(()));

		let reader = group.consume();
		assert_eq!(
			group.poll_paced(&waiter, 0, AHEAD),
			Poll::Pending,
			"a reader that took nothing"
		);
		drop(reader);
		assert!(flag.woken(), "the last reader leaving wakes the writer");
		assert_eq!(group.poll_paced(&waiter, 0, AHEAD), Poll::Ready(()));
	}

	/// A group its track has not handed out yet is owed to the subscribers whose ranges admit
	/// it, so its writer keeps to the window until one picks it up, however late. Once that
	/// reader leaves, or the last subscriber admitting it does first, nobody is owed the rest.
	#[test]
	fn a_group_not_yet_handed_out_waits_for_its_subscribers() {
		let (flag, waiter) = flag();
		let window = MB as u64;
		let track = crate::track::Producer::new(
			Arc::new(crate::broadcast::Info::default()),
			"test",
			crate::track::Info::default(),
		);
		let subscriber = track.subscribe(None);
		let fill = |start| {
			let mut group = track.create_empty(group::Info { start }).unwrap();
			for _ in 0..2 {
				group
					.write_frame(Frame::new(
						crate::Timestamp::unscaled(start),
						Bytes::from(vec![0u8; MB]),
					))
					.unwrap();
			}
			group
		};

		let group = fill(0);
		assert_eq!(
			group.poll_paced(&waiter, 0, window),
			Poll::Pending,
			"owed, not yet picked up"
		);
		assert_eq!(group.room(0, window), Some(0), "owed, so shaped to no room");
		let reader = group.consume();
		assert_eq!(
			group.poll_paced(&waiter, 0, window),
			Poll::Pending,
			"a reader that took nothing"
		);
		drop(reader);
		assert!(flag.woken(), "the reader leaving wakes the writer");
		assert_eq!(group.poll_paced(&waiter, 0, window), Poll::Ready(()), "the reader left");
		assert_eq!(group.room(0, window), None);

		let group = fill(1);
		assert_eq!(group.poll_paced(&waiter, 0, window), Poll::Pending);
		drop(subscriber);
		assert!(flag.woken(), "the last subscriber leaving wakes the writer");
		assert_eq!(
			group.poll_paced(&waiter, 0, window),
			Poll::Ready(()),
			"nobody to hand it to"
		);
	}

	/// A group no subscriber's ranges or cap admit is owed to nobody, however many stay
	/// attached: one narrowing away from a late group mid-ingest, while the other's ranges
	/// never held it, lets its writer read on rather than wait for it to expire.
	#[test]
	fn a_group_every_subscriber_passes_over_reads_on() {
		use crate::model::subscription::Subscription;

		let (flag, waiter) = flag();
		let window = MB as u64;
		let track = crate::track::Producer::new(
			Arc::new(crate::broadcast::Info::default()),
			"test",
			crate::track::Info::default(),
		);
		let fill = |start| {
			let mut group = track.create_empty(group::Info { start }).unwrap();
			for _ in 0..2 {
				group
					.write_frame(Frame::new(
						crate::Timestamp::unscaled(start),
						Bytes::from(vec![0u8; MB]),
					))
					.unwrap();
			}
			group
		};
		let _newest = fill(5);
		let mut narrowing = track.subscribe(Subscription::default().with_range(3..));
		let _elsewhere = track.subscribe(Subscription::default().with_range(5..=5));

		let late = fill(3);
		assert_eq!(
			late.poll_paced(&waiter, 0, window),
			Poll::Pending,
			"owed to the subscriber whose ranges hold it"
		);
		narrowing.update(Subscription::default().with_range(5..)).unwrap();
		assert!(flag.woken(), "narrowing away wakes the writer");
		assert_eq!(
			late.poll_paced(&waiter, 0, window),
			Poll::Ready(()),
			"no subscriber's ranges hold it"
		);
		assert_eq!(late.room(0, window), None);

		// A local cap passes a group over the same way.
		let next = fill(6);
		assert_eq!(next.poll_paced(&waiter, 0, window), Poll::Pending);
		let _narrowing = narrowing.with_range(..6);
		assert!(flag.woken(), "capping below it wakes the writer");
		assert_eq!(next.poll_paced(&waiter, 0, window), Poll::Ready(()), "past the cap");
	}

	/// A key-order reader passes every group below where it reads next, so one landing there
	/// late is owed to nobody else and reads on.
	#[test]
	fn a_group_below_an_ordered_reader_reads_on() {
		use crate::model::subscription::Subscription;

		let (_flag, waiter) = flag();
		let window = MB as u64;
		let track = crate::track::Producer::new(
			Arc::new(crate::broadcast::Info::default()),
			"test",
			crate::track::Info::default(),
		);
		let fill = |start| {
			let mut group = track.create_empty(group::Info { start }).unwrap();
			for _ in 0..2 {
				group
					.write_frame(Frame::new(
						crate::Timestamp::unscaled(start),
						Bytes::from(vec![0u8; MB]),
					))
					.unwrap();
			}
			group
		};
		let _newest = fill(5);
		let mut ordered = track.subscribe(Subscription::default().with_range(3..)).ordered();
		let read = ordered.poll_next_group(&waiter);
		assert!(
			matches!(&read, Poll::Ready(Ok(Some(group))) if group.start == 5),
			"reads the newest first"
		);

		let late = fill(3);
		assert_eq!(
			late.poll_paced(&waiter, 0, window),
			Poll::Ready(()),
			"below where it reads next"
		);
	}

	/// A local writer waits for a reader before it writes, then for room in the window, and
	/// a reader arriving or reading wakes it.
	#[test]
	fn a_local_writer_waits_for_a_reader_and_room() {
		let (flag, waiter) = flag();
		let small = info(0);
		let mut group = group::Info { start: 0 }.produce_untimed();
		assert_eq!(group.poll_ready(&waiter, &small), Poll::Pending, "nobody reads yet");
		let mut reader = group.consume();
		assert!(flag.woken(), "a reader arriving wakes the writer");
		assert_eq!(group.poll_ready(&waiter, &small), Poll::Ready(()));

		for _ in 0..17 {
			group
				.write_frame(Frame::new(
					crate::Timestamp::unscaled(group.start),
					Bytes::from(vec![0u8; MB]),
				))
				.unwrap();
		}
		assert_eq!(group.poll_ready(&waiter, &small), Poll::Pending, "past the window");
		read(&mut reader);
		assert!(flag.woken(), "the reader's read wakes the writer");
		assert_eq!(group.poll_ready(&waiter, &small), Poll::Ready(()));

		drop(reader);
		assert_eq!(group.poll_ready(&waiter, &small), Poll::Pending, "the reader left");
		group.handle().abort(Error::Stream(crate::StreamError::Cancel)).unwrap();
		assert_eq!(
			group.poll_ready(&waiter, &small),
			Poll::Ready(()),
			"a closed group never waits"
		);
	}

	/// A local writer waits until its next frame fits in the room left, not just until some
	/// room is left, so a large frame never sheds what the fastest reader has yet to take.
	/// A reader at the edge is waiting on the writer, so a frame larger than the whole window
	/// still goes ahead.
	#[test]
	fn a_local_writer_waits_for_room_for_its_frame() {
		let (_flag, waiter) = flag();
		let mut group = group::Info { start: 0 }.produce_untimed();
		let mut reader = group.consume();
		group
			.write_frame(Frame::new(
				crate::Timestamp::unscaled(group.start),
				Bytes::from(vec![0u8; MB]),
			))
			.unwrap();
		read(&mut reader);
		for _ in 0..8 {
			group
				.write_frame(Frame::new(
					crate::Timestamp::unscaled(group.start),
					Bytes::from(vec![0u8; MB]),
				))
				.unwrap();
		}
		assert_eq!(
			group.poll_ready(&waiter, &info(MB)),
			Poll::Ready(()),
			"a small frame fits"
		);
		assert_eq!(
			group.poll_ready(&waiter, &info(8 * MB)),
			Poll::Pending,
			"a frame larger than the room left waits"
		);
		for _ in 0..8 {
			read(&mut reader);
		}
		assert_eq!(
			group.poll_ready(&waiter, &info(20 * MB)),
			Poll::Ready(()),
			"a reader that took every frame never stalls a frame larger than the window"
		);
	}

	/// A reader that took every committed frame is waiting on the writer, so a frame
	/// larger than the window never stalls against it.
	#[test]
	fn a_reader_at_the_edge_never_stalls_a_large_frame() {
		let (_flag, waiter) = flag();
		let group = written(1);
		let mut reader = group.consume();
		read(&mut reader);
		assert!(reader.poll_read_frame(&kio::Waiter::noop()).is_pending());

		let mut frame = group
			.create_frame(frame::Info {
				size: 20 * MB as u64,
				timestamp: crate::Timestamp::unscaled(0),
			})
			.unwrap();
		frame.write(Bytes::from(vec![0u8; 18 * MB])).unwrap();
		assert_eq!(frame.poll_ready(&waiter, AHEAD), Poll::Ready(()));
	}

	/// A reader whose next frame the tail shed fell off the group, so the writer stops
	/// waiting on it.
	#[test]
	fn a_reader_that_fell_off_is_not_waited_on() {
		let (_flag, waiter) = flag();
		let mut group = written(1);
		let _reader = group.consume();
		// A local writer never waits, so it sheds the front past the 32 MB tail.
		for _ in 0..40 {
			group
				.write_frame(Frame::new(
					crate::Timestamp::unscaled(group.start),
					Bytes::from(vec![0u8; MB]),
				))
				.unwrap();
		}
		assert_eq!(group.poll_paced(&waiter, 0, AHEAD), Poll::Ready(()));
	}

	/// A reader that skipped past what the writer has written is waiting on it, so it
	/// never holds the writer back from the frame it wants.
	#[test]
	fn a_reader_ahead_of_the_writer_never_stalls_it() {
		let (_flag, waiter) = flag();
		let mut group = group::Info { start: 0 }.produce_untimed();
		let mut reader = group.consume().with_range(20..);
		assert!(reader.poll_read_frame(&kio::Waiter::noop()).is_pending());
		for _ in 0..17 {
			group
				.write_frame(Frame::new(
					crate::Timestamp::unscaled(group.start),
					Bytes::from(vec![0u8; MB]),
				))
				.unwrap();
		}
		// Each commit wakes the parked reader, which polls again and reports the edge.
		assert!(reader.poll_read_frame(&kio::Waiter::noop()).is_pending());
		assert_eq!(group.poll_paced(&waiter, 0, AHEAD), Poll::Ready(()));
	}

	/// Shedding past the fastest reader under cache pressure wakes a parked writer: that
	/// reader fell off.
	#[test]
	fn shedding_past_the_reader_wakes_the_writer() {
		let (flag, waiter) = flag();
		let group = written(17);
		let _reader = group.consume();
		assert_eq!(group.poll_paced(&waiter, 0, AHEAD), Poll::Pending);
		group.handle().shed(u64::MAX, u64::MAX);
		assert!(flag.woken());
		assert_eq!(group.poll_paced(&waiter, 0, AHEAD), Poll::Ready(()));
	}

	/// An abort wakes a parked writer, so its next write surfaces why.
	#[test]
	fn an_abort_wakes_a_parked_writer() {
		let (flag, waiter) = flag();
		let group = written(17);
		let _reader = group.consume();
		assert_eq!(group.poll_paced(&waiter, 0, AHEAD), Poll::Pending);
		group.handle().abort(Error::Stream(crate::StreamError::Cancel)).unwrap();
		assert!(flag.woken());
		assert_eq!(group.poll_paced(&waiter, 0, AHEAD), Poll::Ready(()));
	}

	/// The room a writer has left runs from where its fastest reader got, even before one
	/// holds the group; it is unbounded once that reader fell off, or past the window with
	/// nobody reading, since the writer then reads on.
	#[test]
	fn room_runs_from_the_fastest_reader() {
		let window = 4 * MB as u64;
		let group = written(2);
		let room = group.room(0, window).expect("within the window");
		assert!(room < window - 2 * MB as u64, "frames cost more than their payload");
		assert_eq!(
			group.room(MB as u64, window),
			Some(room - MB as u64),
			"less what is partly in"
		);
		assert_eq!(group.room(0, MB as u64), None, "past the window with nobody reading");

		let mut reader = group.consume();
		assert_eq!(group.room(0, MB as u64), Some(0), "a reader holds it back");
		read(&mut reader);
		read(&mut reader);
		assert_eq!(group.room(0, MB as u64), Some(MB as u64), "the reader caught up");

		let group = written(17);
		let _reader = group.consume();
		group.handle().shed(u64::MAX, u64::MAX);
		assert_eq!(group.room(0, AHEAD), None, "the reader fell off");
	}
}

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

	// Three frames run past a local writer's 2 MiB window, and two read leave it room.
	for _ in 0..3 {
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
	read(&mut reader);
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
	group
		.write_frame(Frame::new(
			crate::Timestamp::unscaled(group.start),
			Bytes::from(vec![0u8; MB / 2]),
		))
		.unwrap();
	assert_eq!(
		group.poll_ready(&waiter, &info(MB / 4)),
		Poll::Ready(()),
		"a small frame fits"
	);
	assert_eq!(
		group.poll_ready(&waiter, &info(2 * MB)),
		Poll::Pending,
		"a frame larger than the room left waits"
	);
	read(&mut reader);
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

/// A writer paces at the window it last asked, ingest's [`AHEAD`] until it does, and how far
/// behind a copy's fastest reader a rider may board follows it: a local writer, running only
/// [`LOCAL`] ahead, leaves nearly the whole tail behind that reader.
#[test]
fn a_writer_paces_at_the_window_it_last_asked() {
	let pace = Pace::default();
	assert_eq!(pace.window(), AHEAD);
	assert!(!pace.ahead(0, LOCAL));
	assert_eq!(pace.window(), LOCAL);
	assert!(group::admit(AHEAD) < AHEAD);
	assert!(group::admit(LOCAL) > MAX_CACHE_BYTES - 2 * LOCAL);
}

/// A cursor leaving stops counting as the slowest at once, even while its registration lives
/// on through the rest of its drop, and a move or a join makes the next look find the new one.
#[test]
fn the_slowest_forgets_a_leaving_cursor_at_once() {
	let pace = Pace::default();
	assert_eq!(pace.slowest(), None);
	let slow = pace.join(3, 0);
	let fast = pace.join(9, 0);
	assert_eq!(pace.slowest(), Some(3));
	pace.at(&slow, 5);
	assert_eq!(pace.slowest(), Some(5));
	pace.leave(&slow);
	assert_eq!(pace.slowest(), Some(9), "gone before its registration drops");
	drop(slow);
	let late = pace.join(1, 0);
	assert_eq!(pace.slowest(), Some(1));
	pace.leave(&late);
	pace.leave(&fast);
	assert_eq!(pace.slowest(), None);
}

#[test]
#[cfg(feature = "async")]
fn lease_model_pace() {
	// The largest shape carries eight units and admits four at a time.
	for committed in 0..=8u8 {
		let pace = Pace::default();
		pace.commit(committed.into());
		for read in 0..=committed {
			pace.took(read.into());
			for partial in 0..=4u8 {
				for ahead in 1..=4u8 {
					assert_eq!(
						pace.ahead(partial.into(), ahead.into()),
						budget::paced(ahead, committed, partial, read),
					);
					for owed in [false, true] {
						assert_eq!(
							pace.room(partial.into(), ahead.into(), || owed),
							budget::room(ahead, committed + partial, read, owed).map(u64::from),
						);
					}
				}
			}
		}
	}
}

/// A reader boarding at the admission boundary keeps its next frame even if the
/// writer immediately fills the entire window ahead of the fastest reader.
#[test]
fn an_admitted_reader_survives_a_full_window() {
	let mut group = group::Info { start: 0 }.produce_untimed();
	let handle = group.handle();
	let mut fast = group.consume();
	let first = group.consume();
	let payload = Bytes::from_static(&[0; 1024]);
	let frame = || Frame::new(crate::Timestamp::unscaled(0), payload.clone());
	while handle.admits(&first) {
		group.write_frame(frame()).unwrap();
		read(&mut fast);
	}
	let mut rider = group.consume();
	rider.skip_to(1);
	assert!(handle.admits(&rider));
	while group.poll_paced(&kio::Waiter::noop(), 0, AHEAD).is_ready() {
		group.write_frame(frame()).unwrap();
	}
	read(&mut rider);
}

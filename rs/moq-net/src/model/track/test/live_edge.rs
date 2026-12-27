//! The largest frame a track reports, and when it is known.

use super::*;

/// An empty group raises the largest at its head, so its first frame names nothing newer.
#[cfg(feature = "async")]
#[kio::test]
async fn largest_streams_groups_and_frames_and_coalesces() {
	let producer = track_producer("test", Info::default());
	let mut subscriber = producer.subscribe(replay());

	assert_eq!(producer.largest(), None);
	let mut group = producer.append_next().unwrap();
	assert_eq!(
		subscriber.largest().await,
		Some(Position::group(0)),
		"an empty group is the largest at its head"
	);

	group
		.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), &b"a"[..]))
		.unwrap();
	assert_eq!(producer.largest(), Some(Position { group: 0, frame: 0 }));
	assert!(
		subscriber.largest().now_or_never().is_none(),
		"the first frame is the head already named"
	);

	group
		.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), &b"b"[..]))
		.unwrap();
	group
		.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), &b"c"[..]))
		.unwrap();
	assert_eq!(subscriber.largest().await, Some(Position { group: 0, frame: 2 }));

	let group = group.finish().unwrap();
	let producer = producer.finish().unwrap();
	drop(group);
	drop(producer);
	assert_eq!(subscriber.largest().await, None);
}

/// Every key below a reached end already raised the largest, so a late group below
/// it changes nothing, and the ended stream stays ended.
#[test]
fn a_late_group_below_the_largest_changes_nothing() {
	let mut producer = track_producer("test", Info::default());
	let noop = kio::Waiter::noop();
	let mut framed = producer.create_empty(group::Info { start: 2 }).unwrap();
	framed
		.write_frame(Frame::new(crate::Timestamp::unscaled(framed.start), &b"a"[..]))
		.unwrap();
	framed.finish().unwrap();
	producer
		.create_empty(group::Info { start: 5 })
		.unwrap()
		.finish()
		.unwrap();
	producer.finish_at(Position::group(6)).unwrap();

	let mut reader = producer.consume();
	assert_eq!(reader.poll_largest(&noop), Poll::Ready(Some(Position::group(5))));
	assert_eq!(reader.poll_largest(&noop), Poll::Ready(None));

	// Late content below the end is still admitted; it just isn't the largest.
	let mut late = producer.create_empty(group::Info { start: 4 }).unwrap();
	late.write_frame(Frame::new(crate::Timestamp::unscaled(late.start), &b"b"[..]))
		.unwrap();
	assert_eq!(reader.poll_largest(&noop), Poll::Ready(None));
	let mut fresh = producer.consume();
	assert_eq!(fresh.poll_largest(&noop), Poll::Ready(Some(Position::group(5))));
}

/// An aborted largest group can still be recreated, so the stream stays open past the
/// end until a copy of it finishes, and the recreated frames are reported before it ends.
#[test]
fn a_recreated_largest_group_is_reported_before_the_end() {
	let mut producer = track_producer("test", Info::default());
	let noop = kio::Waiter::noop();
	let mut first = producer.create_empty(group::Info { start: 0 }).unwrap();
	first
		.write_frame(Frame::new(crate::Timestamp::unscaled(first.start), &b"a"[..]))
		.unwrap();
	first.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
	producer.finish_at(Position::group(1)).unwrap();

	let mut reader = producer.consume();
	assert_eq!(reader.poll_largest(&noop), Poll::Ready(Some(Position::group(0))));
	assert!(
		reader.poll_largest(&noop).is_pending(),
		"the aborted group can be recreated"
	);

	let mut again = producer.create_empty(group::Info { start: 0 }).unwrap();
	for payload in [&b"a"[..], b"b"] {
		again
			.write_frame(Frame::new(crate::Timestamp::unscaled(again.start), payload))
			.unwrap();
	}
	assert_eq!(
		reader.poll_largest(&noop),
		Poll::Ready(Some(Position { group: 0, frame: 1 }))
	);
	again.finish().unwrap();
	assert_eq!(reader.poll_largest(&noop), Poll::Ready(None));
}

#[test]
fn skipping_the_largest_settles_the_reader_at_the_end() {
	let mut producer = track_producer("test", Info::default());
	let group = framed(&producer, 0, 1);
	producer.finish_at(Position::group(1)).unwrap();

	let mut reader = producer.consume();
	let noop = kio::Waiter::noop();
	assert_eq!(reader.poll_largest(&noop), Poll::Ready(Some(Position::group(0))));
	let (flag, waiter) = Flag::waiter();
	assert!(reader.poll_largest(&waiter).is_pending());

	group.skip();
	assert!(flag.take(), "the skip woke the reader");
	assert_eq!(reader.poll_largest(&noop), Poll::Ready(None));
}

/// A copy a transport bound cut short finishes only its own range, so the largest group
/// may still grow and the stream stays open past the end.
#[kio::test]
#[cfg(feature = "async")]
async fn a_finished_bounded_copy_keeps_the_largest_open() {
	let mut producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let noop = kio::Waiter::noop();
	let mut first = producer.create_empty(group::Info { start: 0 }).unwrap();
	first.write_frame(Frame::new(first.key_time(), &b"a"[..])).unwrap();
	first.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
	producer.finish_at(Position::group(1)).unwrap();

	let mut reader = producer.consume();
	assert_eq!(reader.poll_largest(&noop), Poll::Ready(Some(Position::group(0))));
	let fetch = reader.fetch_range(
		0,
		FetchOptions {
			options: group::Fetch::default(),
			end: Some(1),
		},
	);
	let mut bounded = dynamic
		.requested_fill_group()
		.await
		.unwrap()
		.accept(Info::timed())
		.unwrap()
		.expect("a fresh group");
	bounded.write_frame(Frame::new(bounded.key_time(), &b"a"[..])).unwrap();
	bounded.finish().unwrap();
	fetch.await.unwrap();
	assert!(
		reader.poll_largest(&noop).is_pending(),
		"the bounded copy does not hold the whole group"
	);
}

/// A reader that starts at the largest group while it is still empty is at the live edge:
/// it gets that group, which ends with nothing, and the next one.
#[test]
fn a_live_edge_reader_starts_on_an_empty_largest_group() {
	let producer = track_producer("test", None);
	let noop = kio::Waiter::noop();
	let mut first = producer.append_next().unwrap();
	first
		.write_frame(Frame::new(crate::Timestamp::unscaled(first.start), &b"a"[..]))
		.unwrap();
	first.finish().unwrap();
	let empty = producer.append_next().unwrap();

	let mut reader = producer.subscribe(replay());
	let Poll::Ready(Some(edge)) = reader.poll_largest(&noop) else {
		panic!("the empty group is the largest");
	};
	assert_eq!(edge, Position::group(1));
	reader.set_range(edge.group..);

	empty.finish().unwrap();
	let mut next = producer.append_next().unwrap();
	next.write_frame(Frame::new(crate::Timestamp::unscaled(next.start), &b"b"[..]))
		.unwrap();

	// It holds both, so the newer goes first.
	let mut group = reader.assert_group();
	assert_eq!(group.start, 2);
	assert!(matches!(group.poll_read_frame(&noop), Poll::Ready(Ok(Some(_)))));
	let mut group = reader.assert_group();
	assert_eq!(group.start, 1);
	assert!(
		matches!(group.poll_read_frame(&noop), Poll::Ready(Ok(None))),
		"it ends with nothing"
	);
}

/// A finished track ends the stream while its producer is still held, once the last
/// group finishes, and finishing it wakes a parked reader.
#[test]
fn largest_ends_at_the_declared_end() {
	use std::sync::atomic::{AtomicBool, Ordering};

	struct Flag(AtomicBool);
	impl futures_util::task::ArcWake for Flag {
		fn wake_by_ref(flag: &Arc<Self>) {
			flag.0.store(true, Ordering::SeqCst);
		}
	}

	let producer = track_producer("test", Info::default());
	let mut subscriber = producer.subscribe(replay());
	let mut group = producer.append_next().unwrap();
	group
		.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), &b"a"[..]))
		.unwrap();
	let noop = kio::Waiter::noop();
	assert_eq!(
		subscriber.poll_largest(&noop),
		Poll::Ready(Some(Position { group: 0, frame: 0 }))
	);

	let producer = producer.finish().unwrap();
	assert!(
		subscriber.poll_largest(&noop).is_pending(),
		"the open group can still grow"
	);
	group
		.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), &b"b"[..]))
		.unwrap();
	assert_eq!(
		subscriber.poll_largest(&noop),
		Poll::Ready(Some(Position { group: 0, frame: 1 }))
	);

	let flag = Arc::new(Flag(AtomicBool::new(false)));
	let waiter = kio::Waiter::new(futures_util::task::waker(flag.clone()));
	assert!(subscriber.poll_largest(&waiter).is_pending());
	group.finish().unwrap();
	assert!(
		flag.0.load(Ordering::SeqCst),
		"finishing the last group woke the reader"
	);
	assert_eq!(subscriber.poll_largest(&noop), Poll::Ready(None));
	drop(producer);
}

#[cfg(feature = "async")]
#[kio::test]
async fn largest_starts_with_the_sources_report() {
	let producer = track_producer("test", Info::default());
	let mut subscriber = producer.subscribe(replay());
	producer.report_largest(Position { group: 7, frame: 3 }, false);
	assert_eq!(subscriber.largest().await, Some(Position { group: 7, frame: 3 }));

	// A report is a hint about the edge, not a cached group.
	assert!(subscriber.recv_group().now_or_never().is_none());

	// An older report or frame does not move it back.
	producer.report_largest(Position { group: 7, frame: 1 }, false);
	let mut _open = producer.create_empty(group::Info { start: 2 }).unwrap();
	_open
		.write_frame(Frame::new(crate::Timestamp::unscaled(_open.start), &b"a"[..]))
		.unwrap();
	assert!(subscriber.largest().now_or_never().is_none());

	producer.report_largest(Position { group: 8, frame: 0 }, false);
	assert_eq!(subscriber.largest().await, Some(Position { group: 8, frame: 0 }));
}

/// The largest reports only while it is within the bounds: a cap below it or a floor
/// above it reports nothing, rather than a cached group standing in for it.
#[test]
fn largest_reports_only_within_the_bounds() {
	let producer = track_producer("test", Info::default());
	let noop = kio::Waiter::noop();
	let _groups: Vec<_> = (0..6).map(|key| framed(&producer, key, 2)).collect();

	let mut capped = producer.subscribe(replay());
	capped.set_range(..3);
	assert!(capped.poll_largest(&noop).is_pending(), "the largest is past the cap");

	// An inclusive cap reports the group it names.
	let mut ordered = producer.subscribe(replay()).ordered();
	ordered.set_range(..=5);
	assert_eq!(
		ordered.poll_largest(&noop),
		Poll::Ready(Some(Position { group: 5, frame: 1 }))
	);

	let mut floored = producer.subscribe(replay());
	floored.set_range(8..);
	assert!(
		floored.poll_largest(&noop).is_pending(),
		"the largest is below the floor"
	);
	let _late = framed(&producer, 8, 0);
	assert_eq!(floored.poll_largest(&noop), Poll::Ready(Some(Position::group(8))));
}

/// Moving the bounds wakes a parked reader, which reports the largest once it is within
/// them; bounds that leave it where it was report nothing new.
#[test]
fn largest_follows_the_bounds_as_they_move() {
	let producer = track_producer("test", Info::default());
	let noop = kio::Waiter::noop();
	let _groups: Vec<_> = (0..6).map(|key| framed(&producer, key, 1)).collect();

	let mut reader = producer.subscribe(replay()).ordered();
	reader.set_range(..3);
	let (flag, waiter) = Flag::waiter();
	assert!(reader.poll_largest(&waiter).is_pending());
	reader.set_range(..);
	assert!(flag.take(), "lifting the cap woke the reader");
	assert_eq!(reader.poll_largest(&noop), Poll::Ready(Some(Position::group(5))));

	assert!(reader.poll_largest(&waiter).is_pending());
	reader.set_range(..2);
	assert!(flag.take(), "lowering the cap woke the reader");
	assert!(
		reader.poll_largest(&noop).is_pending(),
		"the largest is past the new cap"
	);

	reader.set_range(..);
	assert!(
		reader.poll_largest(&noop).is_pending(),
		"lifting it again leaves the last report standing"
	);
	reader.set_range(3..);
	assert!(
		reader.poll_largest(&noop).is_pending(),
		"a floor below the largest leaves it where it was"
	);
}

/// Once the stream ended, widening the bounds over a largest it never reported does not
/// bring it back.
#[test]
fn largest_stays_ended_when_the_bounds_widen() {
	let producer = track_producer("test", Info::default());
	framed(&producer, 5, 1).finish().unwrap();
	let producer = producer.finish().unwrap();
	let noop = kio::Waiter::noop();

	let mut reader = producer.subscribe(replay());
	reader.set_range(..3);
	assert_eq!(reader.poll_largest(&noop), Poll::Ready(None));
	reader.set_range(..);
	assert_eq!(
		reader.poll_largest(&noop),
		Poll::Ready(None),
		"the stream already ended"
	);
}

/// Bounds that move while the copy is idle keep the last report, so going live again
/// does not repeat it.
#[test]
fn largest_keeps_its_last_report_across_an_idle_move() {
	let mut producer = track_producer("test", Info::default());
	let noop = kio::Waiter::noop();
	let _groups: Vec<_> = (0..3).map(|key| framed(&producer, key, 1)).collect();

	let mut reader = producer.subscribe(replay());
	assert_eq!(reader.poll_largest(&noop), Poll::Ready(Some(Position::group(2))));
	producer.set_idle();
	reader.set_range(..);
	assert!(reader.poll_largest(&noop).is_pending(), "the copy is idle");

	producer.set_live(Some(Position::group(2)), Some(false), None).unwrap();
	assert!(
		reader.poll_largest(&noop).is_pending(),
		"the same largest is not reported again"
	);
	let _next = framed(&producer, 3, 1);
	assert_eq!(reader.poll_largest(&noop), Poll::Ready(Some(Position::group(3))));
}

/// A lite-07 copy knows the live edge only from its current feed's answer: one whose feed
/// went idle and came back answered Unknown, as a bounded feed is, knows nothing of it.
#[test]
fn an_idle_copy_forgets_its_answered_edge() {
	let mut producer = track_producer("test", Info::default());
	let noop = kio::Waiter::noop();
	producer.await_edge();
	producer.set_live(Some(Position::group(2)), Some(false), None).unwrap();
	producer.answer_edge();
	let mut reader = producer.subscribe(replay());
	assert!(reader.knows_edge(&noop));

	producer.set_idle();
	producer.set_live_ahead(None, None, None).unwrap();
	assert!(!reader.knows_edge(&noop), "the new feed has not said");
	producer.answer_edge();
	assert!(reader.knows_edge(&noop));
}

/// A subscriber hears the publisher's answer: at once on a local track, else once the upstream says
/// where the live edge is, though the track holds no group for [`Subscriber::poll_largest`] to report.
#[test]
fn answered_reports_an_empty_track() {
	let noop = kio::Waiter::noop();
	let local = track_producer("test", Info::default());
	let mut reader = local.subscribe(replay());
	assert!(matches!(reader.poll_answered(&noop), Poll::Ready(Ok(None))));

	let mut copy = track_producer("test", Info::default());
	copy.await_edge();
	let mut reader = copy.subscribe(replay()).ordered();
	let (flag, waiter) = Flag::waiter();
	assert!(reader.poll_answered(&waiter).is_pending());
	copy.set_live(None, None, Some(0)).unwrap();
	copy.answer_edge();
	assert!(flag.take(), "the answer wakes it");
	assert!(matches!(reader.poll_answered(&noop), Poll::Ready(Ok(None))));
	assert!(reader.poll_largest(&noop).is_pending(), "no group to report");

	// Asked again, it names the largest by then, whatever `poll_largest` reported.
	copy.report_largest(Position { group: 4, frame: 2 }, false);
	assert!(reader.poll_largest(&noop).is_ready());
	let answer = reader.poll_answered(&noop);
	assert!(
		matches!(answer, Poll::Ready(Ok(Some(Position { group: 4, frame: 2 })))),
		"{answer:?}"
	);
}

/// A track that ends unanswered counts as answered, and one that fails says why.
#[test]
fn an_unanswered_track_ends_or_fails() {
	let noop = kio::Waiter::noop();
	let unanswered = || {
		let copy = track_producer("test", Info::default());
		copy.await_edge();
		let reader = copy.subscribe(replay());
		(copy, reader)
	};
	let (copy, mut reader) = unanswered();
	let _finished = copy.finish().unwrap();
	assert!(matches!(reader.poll_answered(&noop), Poll::Ready(Ok(None))));

	let (copy, mut reader) = unanswered();
	let (flag, waiter) = Flag::waiter();
	assert!(reader.poll_answered(&waiter).is_pending());
	copy.abort(Error::Stream(StreamError::NotSupported)).unwrap();
	assert!(flag.take(), "the abort wakes it");
	let failed = reader.poll_answered(&noop);
	assert!(
		matches!(failed, Poll::Ready(Err(Error::Stream(StreamError::NotSupported)))),
		"{failed:?}"
	);

	let (copy, mut reader) = unanswered();
	drop(copy);
	assert!(matches!(reader.poll_answered(&noop), Poll::Ready(Err(Error::Dropped))));
}

/// A copy from before lite-07 learns the edge from its first group's first frame, which
/// wakes a reader parked on the edge while the group was a frameless header. The reader
/// polls again inside each wake, so a wake that fires before the group counts as started
/// leaves it parked on nothing.
#[test]
fn a_first_frame_wakes_a_reader_waiting_on_the_edge() {
	struct Repoll {
		// The reader and the one waiter it parks with, as a task keeps across polls.
		reader: std::sync::Mutex<(Subscriber, Option<kio::Waiter>)>,
		again: AtomicBool,
		known: AtomicBool,
	}
	impl std::task::Wake for Repoll {
		fn wake(self: Arc<Self>) {
			self.wake_by_ref();
		}
		fn wake_by_ref(self: &Arc<Self>) {
			self.again.store(true, Ordering::SeqCst);
			// A wake while this polls is taken by the loop below.
			let Ok(mut reader) = self.reader.try_lock() else {
				return;
			};
			let (reader, waiter) = &mut *reader;
			let waiter = waiter.get_or_insert_with(|| kio::Waiter::new(std::task::Waker::from(self.clone())));
			while self.again.swap(false, Ordering::SeqCst) {
				self.known.store(reader.knows_edge(waiter), Ordering::SeqCst);
			}
		}
	}

	let producer = track_producer("test", Info::default());
	producer.edge_from_groups();
	let repoll = Arc::new(Repoll {
		reader: std::sync::Mutex::new((producer.subscribe(replay()), None)),
		again: AtomicBool::new(false),
		known: AtomicBool::new(false),
	});
	let mut group = producer.create_empty(group::Info { start: 5 }).unwrap();
	std::task::Wake::wake_by_ref(&repoll);
	assert!(!repoll.known.load(Ordering::SeqCst), "a frameless header shows no edge");

	group
		.write_frame(Frame::new(crate::Timestamp::unscaled(5), &b"x"[..]))
		.unwrap();
	assert!(repoll.known.load(Ordering::SeqCst), "the first frame wakes the reader");
	// The waiter's waker holds the reader: drop it to free both.
	repoll.reader.lock().unwrap().1 = None;
}

/// An idle copy that declared an end it has not reached yet still waits for the live
/// feed, while one that finished reports its settled largest.
#[test]
fn largest_waits_for_an_idle_copy_with_a_future_end() {
	let mut producer = track_producer("test", Info::default());
	let noop = kio::Waiter::noop();
	let _groups: Vec<_> = (0..3).map(|key| framed(&producer, key, 1)).collect();
	producer.finish_at(Position::group(10)).unwrap();
	producer.set_idle();

	let mut reader = producer.subscribe(replay());
	assert!(reader.poll_largest(&noop).is_pending(), "the copy is idle");
	producer.set_live(Some(Position::group(5)), Some(false), None).unwrap();
	let _answer = framed(&producer, 5, 1);
	assert_eq!(reader.poll_largest(&noop), Poll::Ready(Some(Position::group(5))));

	let mut finished = track_producer("test", Info::default());
	framed(&finished, 0, 1).finish().unwrap();
	finished.set_idle();
	let finished = finished.finish().unwrap();
	let mut reader = finished.subscribe(replay());
	assert_eq!(reader.poll_largest(&noop), Poll::Ready(Some(Position::group(0))));
}

/// An idle copy's largest is what an ended feed left, so nothing reports until the
/// route's answer shows, though the cache still holds groups.
#[test]
fn largest_waits_for_an_idle_copy_to_go_live() {
	let mut producer = track_producer("test", Info::default());
	let noop = kio::Waiter::noop();
	let _groups: Vec<_> = (0..3).map(|key| framed(&producer, key, 1)).collect();
	producer.set_idle();

	let mut reader = producer.subscribe(replay());
	let (flag, waiter) = Flag::waiter();
	assert!(reader.poll_largest(&waiter).is_pending(), "the copy is idle");

	producer.set_live(Some(Position::group(5)), Some(false), None).unwrap();
	producer.report_largest(Position::group(5), false);
	assert!(
		reader.poll_largest(&waiter).is_pending(),
		"the answer has not shown yet"
	);
	flag.take();

	let _answer = framed(&producer, 5, 1);
	assert!(flag.take(), "the answer showing woke the reader");
	assert_eq!(reader.poll_largest(&noop), Poll::Ready(Some(Position::group(5))));
}

/// A copy whose answered group already shows goes live at the answer, and its first
/// largest is the answer's, not the frames that arrived ahead of it: a reader taking
/// it as where history ends would otherwise read the rest of that group as live.
#[test]
fn largest_goes_live_at_the_answer_not_the_frames_ahead_of_it() {
	let mut producer = track_producer("test", Info::default());
	let noop = kio::Waiter::noop();
	producer.set_idle();
	let mut reader = producer.subscribe(replay());
	let (flag, waiter) = Flag::waiter();
	assert!(reader.poll_largest(&waiter).is_pending(), "the copy is idle");

	// Seven frames of group 5 land before the answer, which says it reached frame 15.
	let _arriving = framed(&producer, 5, 7);
	let answer = Position { group: 5, frame: 15 };
	producer.set_live(Some(answer), Some(false), None).unwrap();
	assert!(flag.take(), "going live woke the reader");
	assert_eq!(reader.poll_largest(&noop), Poll::Ready(Some(answer)));

	// The same holds for a bounded feed the answer alone makes current.
	let mut producer = track_producer("test", Info::default());
	producer.set_idle();
	let mut reader = producer.subscribe(replay());
	let _arriving = framed(&producer, 5, 7);
	producer.set_live_ahead(Some(answer), Some(false), None).unwrap();
	assert_eq!(reader.poll_largest(&noop), Poll::Ready(Some(answer)));
}

/// A scoped drop of an aborted successor releases a complete group held by an idle copy.
#[test]
#[cfg(feature = "async")]
fn a_dropped_aborted_successor_releases_a_held_history_group() {
	let mut producer = track_producer("test", Info::timed().with_max_age(None));
	producer.received();
	producer.anchored();
	write_group(&producer, 0);
	let successor = producer.create_empty(group::Info { start: 2_000 }).unwrap();
	successor.abort();
	producer.set_idle();

	let range = Range::from(Start::live(Some(Duration::from_secs(1))));
	let history = Range::from(Start::Time(0));
	let mut reader = producer.subscribe(session().with_ranges([range, history]));
	producer.judge_under(Duration::from_secs(1));

	producer
		.set_live(Some(Position::group(2_000)), Some(false), Some(0))
		.unwrap();
	producer.skip_groups(1..2_000);
	producer.drop_received(2_000..2_001, Vec::new());

	assert_eq!(drain_groups(&mut reader), [0]);
}

/// A whole history group arriving after the successor's drop releases an answered feed.
#[test]
#[cfg(feature = "async")]
fn a_late_whole_history_group_releases_an_answered_feed() {
	let mut producer = track_producer("test", Info::timed().with_max_age(None));
	producer.received();
	producer.anchored();
	let successor = producer.create_empty(group::Info { start: 2_000 }).unwrap();
	successor.abort();
	producer.set_idle();

	let range = Range::from(Start::live(Some(Duration::from_secs(1))));
	let history = Range::from(Start::Time(0));
	let mut reader = producer.subscribe(session().with_ranges([range, history]));
	producer.judge_under(Duration::from_secs(1));

	producer
		.set_live(Some(Position::group(2_000)), Some(false), Some(0))
		.unwrap();
	producer.skip_groups(1..2_000);
	producer.drop_received(2_000..2_001, Vec::new());
	write_group(&producer, 0);

	assert_eq!(drain_groups(&mut reader), [0]);
}

/// An answered feed with no complete group below its aborted successor remains unresolved.
#[test]
#[cfg(feature = "async")]
fn a_dropped_aborted_successor_does_not_fabricate_history() {
	let mut producer = track_producer("test", Info::timed().with_max_age(None));
	producer.received();
	producer.anchored();
	let successor = producer.create_empty(group::Info { start: 2_000 }).unwrap();
	successor.abort();
	producer.set_idle();

	let range = Range::from(Start::live(Some(Duration::from_secs(1))));
	let history = Range::from(Start::Time(0));
	let mut reader = producer.subscribe(session().with_ranges([range, history]));
	producer.judge_under(Duration::from_secs(1));
	let noop = kio::Waiter::noop();

	producer
		.set_live(Some(Position::group(2_000)), Some(false), Some(0))
		.unwrap();
	producer.skip_groups(1..2_000);
	producer.drop_received(2_000..2_001, Vec::new());

	assert_eq!(reader.poll_start(&noop), Poll::Ready(None));
	assert!(drain_groups(&mut reader).is_empty());
}

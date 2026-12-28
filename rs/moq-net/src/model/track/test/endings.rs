//! Finishing, aborting, and dropping a track, and how its readers end.

use super::*;

/// The live edge is kept past the pool's window, so its arrival entry at the front keeps the
/// queue from trimming, and a reader still reads through the hole an expired later arrival left.
#[test]
fn max_key_at_front_blocks_trim() {
	let producer = track_producer("test", Info::timed());
	for (key, held) in [(5, vec![5]), (3, vec![3, 5]), (2, vec![2, 5])] {
		producer.put_empty(key);
		{
			let state = producer.state.read();
			let mut live: Vec<_> = state.data.lookup.keys().copied().collect();
			live.sort();
			assert_eq!((live, first_arrival(&state)), (held, 0));
		}
		elapse(&producer, cache::DEFAULT_EXPIRY + Duration::from_secs(1));
	}
	assert_eq!(producer.subscribe(None).assert_group().start, 5);
}

/// Aborting a track, or dropping its last producer unfinished, aborts its open groups. One
/// nobody will finish leaves the cache rather than park a reader, a reader that already pulled
/// one ends with the error, and the group's writer fails.
#[test]
#[cfg(feature = "async")]
fn an_unfinished_end_cuts_its_open_groups() {
	for aborted in [true, false] {
		let cut = |err: Option<&Error>| match err {
			Some(Error::Stream(StreamError::Cancel)) => aborted,
			Some(Error::Dropped) => !aborted,
			_ => false,
		};
		let producer = track_producer("test", Info::timed());
		let mut consumer = producer.subscribe(None);
		let mut writer = producer.append_next().unwrap();
		writer.put("x");
		let mut group = consumer.assert_group();
		assert!(group.read_frame().now_or_never().unwrap().unwrap().is_some());
		let _unread = producer.append_next().unwrap();
		let handle = producer.consume();
		if aborted {
			producer.clone().abort(Error::Stream(StreamError::Cancel)).unwrap();
			assert!(producer.state.read().data.lookup.is_empty());
		}
		drop(producer);

		assert!(handle.peek_group(1).is_none(), "aborted={aborted}");
		let read = group.read_frame().now_or_never().expect("should not block");
		assert!(cut(read.as_ref().err()), "aborted={aborted}: {read:?}");
		let write = writer.write_frame(Frame::new(writer.key_time(), "y"));
		assert!(cut(write.as_ref().err()), "aborted={aborted}: {write:?}");
		let next = consumer.recv_group().now_or_never().expect("should not block");
		assert!(cut(next.as_ref().err()), "aborted={aborted}");
	}
}

/// A reader still in an open group keeps the track used after its subscription leaves,
/// so only its leaving lets an unused abort end the group's writer.
#[test]
#[cfg(feature = "async")]
fn abort_unwanted_waits_for_a_pulled_open_group() {
	let producer = track_producer("test", Info::timed());
	let mut consumer = producer.subscribe(None);
	let mut writer = producer.append_next().unwrap();
	writer.put("x");
	let mut group = consumer.assert_group();
	assert!(group.read_frame().now_or_never().unwrap().unwrap().is_some());
	drop(consumer);

	let producer = producer
		.abort_unwanted(Error::Stream(StreamError::Cancel))
		.expect_err("the group's reader keeps the track");
	drop(group);
	assert!(producer.abort_unwanted(Error::Stream(StreamError::Cancel)).is_ok());
	let write = writer.write_frame(Frame::new(writer.key_time(), bytes::Bytes::from_static(b"y")));
	assert!(matches!(write, Err(Error::Stream(StreamError::Cancel))), "{write:?}");
}

/// Aborting a track also aborts a fetched head still being written, so its reader ends
/// with the track's error rather than waiting on a fetch that can no longer land.
#[kio::test]
#[cfg(feature = "async")]
async fn abort_ends_an_open_fetched_head() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let consumer = producer.consume();
	let mut live = producer.create_empty(group::Info { start: 0 }).unwrap();
	live.start_at(1).unwrap();
	live.put("delta");

	let _fetch = consumer.fetch_group(0, None);
	let request = dynamic.requested_fill_group().await.unwrap();
	let mut head = request.accept(Info::timed()).unwrap().expect("a fresh group");
	head.put("snapshot");
	let mut reading = consumer.peek_group(0).expect("the head serves group 0");
	assert!(reading.read_frame().now_or_never().unwrap().unwrap().is_some());

	producer.abort(Error::Stream(StreamError::App(7))).unwrap();
	let read = reading.read_frame().now_or_never().expect("the abort settles the head");
	assert!(matches!(read, Err(Error::Stream(StreamError::App(7)))), "{read:?}");
	let write = head.write_frame(Frame::new(head.key_time(), bytes::Bytes::from_static(b"delta")));
	assert!(matches!(write, Err(Error::Stream(StreamError::App(7)))), "{write:?}");
}

#[test]
fn drop_after_abort_does_not_warn() {
	// abort() closes the channel after recording the abort. Drop must treat the
	// read-only guard returned by write() as clean or it emits a false WARN.
	let warns = count_drop_warnings("track::Producer dropped without finish", || {
		let producer = track_producer("test", Info::timed());
		let keep = producer.clone();
		let writer = producer.clone();
		let group = writer.append_next().unwrap();
		group.finish().unwrap();
		let _consumer = producer.subscribe(None);
		writer.abort(Error::Stream(StreamError::Cancel)).unwrap();
		drop(keep);
	});
	assert_eq!(warns, 0, "abort-then-drop must not emit unfinished-producer WARN");
}

#[test]
fn drop_unfinished_warns() {
	let warns = count_drop_warnings("track::Producer dropped without finish", || {
		let producer = track_producer("test", Info::timed());
		let writer = producer.clone();
		let _open = writer.append_next().unwrap();
		let _consumer = producer.subscribe(None);
		drop(writer);
		drop(producer);
	});
	assert_eq!(warns, 1, "unfinished drop must emit one unfinished-producer WARN");
}

/// A finished track keeps its cache once its producer goes, so a reader drains it and ends
/// cleanly without waiting for the gaps it left.
#[test]
#[cfg(feature = "async")]
fn drop_finished_keeps_cached_groups() {
	for dropped in [false, true] {
		let producer = track_producer("test", Info::timed());
		producer.put_empty(1);
		let producer = producer.finish().unwrap();
		let mut consumer = producer.subscribe(None);
		let _producer = (!dropped).then_some(producer);
		assert_eq!(consumer.assert_group().start, 1);
		assert_eq!(read_now(&mut consumer, false), Some(None), "dropped={dropped}");
	}
}

/// A boundary declared ahead of the live edge, then the last producer dropping, means
/// the missing groups will never come: the reader ends cleanly rather than with
/// `Dropped`, as it would for a track that never declared its end.
#[test]
#[cfg(feature = "async")]
fn drop_short_of_the_boundary_ends_cleanly() {
	let mut producer = track_producer("test", Info::timed());
	producer.append_next().unwrap().finish().unwrap();
	producer.finish_at(Position::group(3)).unwrap();

	let mut consumer = producer.subscribe(None);
	assert_eq!(consumer.assert_group().start, 0);
	assert!(
		consumer.recv_group().now_or_never().is_none(),
		"groups 1 and 2 are owed"
	);

	drop(producer);
	let done = consumer.recv_group().now_or_never().expect("should not block").unwrap();
	assert!(
		done.is_none(),
		"the track ends at its boundary without the missing groups"
	);
}

/// The key cursor ends the same way. A gap below the boundary is skipped,
/// a later cached group is still delivered, and the read finishes cleanly.
#[test]
#[cfg(feature = "async")]
fn ordered_ends_cleanly_when_sealed_short_of_the_boundary() {
	let mut producer = track_producer("test", Info::timed());
	producer.put_empty(0);
	producer.put_empty(2);
	producer.finish_at(Position::group(4)).unwrap();

	let mut ordered = producer.subscribe(replay()).ordered();
	drop(producer);

	// A group never produced below a later one is given up, and the end is clean.
	assert_eq!(items(&mut ordered), ["group 0", "gap 1..2 (not found)", "group 2"]);
}

/// A finished track ends both readers with nothing left in range, whether the range
/// ends at the cursor or the rest was given up.
#[test]
fn readers_end_once_a_finished_track_leaves_nothing_in_range() {
	for given_up in [false, true] {
		let producer = track_producer("test", Info::timed());
		let end = if given_up { 4 } else { 3 };
		let mut arrival = producer.subscribe(replay().with_range(0..end));
		let mut ordered = producer.subscribe(replay().with_range(0..end)).ordered();
		if given_up {
			producer.drop_groups(3..4);
		}
		for key in [0, 1, 2, 4, 5] {
			write_group(&producer, key);
		}
		let _producer = producer.finish().unwrap();
		// The arrival read holds them all, so it takes them newest first.
		for (key, newest_first) in [(0, 2), (1, 1), (2, 0)] {
			let Poll::Ready(Ok(Some(Item::Group(group)))) = ordered.poll_next_item(&kio::Waiter::noop()) else {
				panic!("group {key}, given_up={given_up}")
			};
			assert_eq!(group.start, key);
			let Poll::Ready(Ok(Some(group))) = arrival.poll_recv_group(&kio::Waiter::noop()) else {
				panic!("arrival group {newest_first}, given_up={given_up}")
			};
			assert_eq!(group.start, newest_first);
		}
		// The group given up is reported, then the read ends.
		if given_up {
			let Poll::Ready(Ok(Some(Item::Gap { range, error, .. }))) = ordered.poll_next_item(&kio::Waiter::noop())
			else {
				panic!("the given up group is reported")
			};
			assert_eq!(range, 3..4);
			assert!(matches!(error, Error::Stream(StreamError::NotFound)), "{error:?}");
		}
		assert!(
			matches!(ordered.poll_next_group(&kio::Waiter::noop()), Poll::Ready(Ok(None))),
			"given_up={given_up}"
		);
		assert!(
			matches!(arrival.poll_recv_group(&kio::Waiter::noop()), Poll::Ready(Ok(None))),
			"arrival, given_up={given_up}"
		);
	}
}

/// Finishing is final, on an empty track or past a group: another clone can neither finish
/// again nor append.
#[test]
fn append_finish_cannot_be_rewritten() {
	for empty in [true, false] {
		let producer = track_producer("test", Info::timed());
		let _open = (!empty).then(|| producer.append_next().unwrap());
		assert!(producer.clone().finish().is_ok());
		assert!(producer.clone().finish().is_err());
		assert!(producer.append_next().is_err());
	}
}

/// The handle `finish` returns still fills an older group below the end, refuses one at or
/// past it, and ends its readers cleanly once the late group finishes.
#[test]
#[cfg(feature = "async")]
fn finished_track_fills_a_late_group_below_its_end() {
	let producer = track_producer("test", Info::timed());
	let mut ordered = producer.subscribe(replay()).ordered();
	producer.put_empty(1);
	let finished = producer.finish().unwrap();
	assert!(matches!(
		finished.create_empty(group::Info { start: 2 }),
		Err(Error::Closed)
	));

	let mut late = finished.create_empty(group::Info { start: 0 }).unwrap();
	late.put("late");
	let late = late.finish().unwrap();
	assert_eq!(late.frame_count(), 1);
	let first = ordered.next_group().now_or_never().expect("group 0").unwrap().unwrap();
	assert_eq!(first.start, 0);
	let second = ordered.next_group().now_or_never().expect("group 1").unwrap().unwrap();
	assert_eq!(second.start, 1);
	let done = ordered.next_group().now_or_never().expect("end").unwrap();
	assert!(done.is_none(), "the finished track ends after its late group");
	assert!(finished.closed().now_or_never().expect("settled").is_ok());
}

#[test]
fn finish_at_rejects_a_boundary_at_or_below_the_live_edge() {
	let mut producer = track_producer("test", Info::timed());
	let _open = producer.create_empty(group::Info { start: 5 }).unwrap();

	// The boundary is exclusive, so it must be strictly above the highest produced
	// group. 5 or below would orphan groups that already exist.
	assert!(producer.finish_at(Position::group(4)).is_err());
	assert!(producer.finish_at(Position::group(5)).is_err());
	assert!(producer.finish_at(Position::group(6)).is_ok());

	assert_eq!(producer.finished(), Some(Position::group(6)));

	// Repeating the end is a no-op, moving it is rejected, and no group at or above the
	// boundary can be created.
	assert!(producer.finish_at(Position::group(6)).is_ok());
	assert!(producer.finish_at(Position::group(7)).is_err());
	assert!(producer.create_empty(group::Info { start: 4 }).is_ok());
	assert!(producer.create_empty(group::Info { start: 6 }).is_err());
}

#[test]
fn a_mid_group_end_survives_eviction_and_filtered_readers() {
	let pool = cache::Pool::new(cache::Config::default().with_expiry(Duration::from_secs(1)));
	let mut producer = track_producer_pooled("test", pool.clone());
	let end = Position { group: 5, frame: 5 };
	producer.finish_at(end).unwrap();
	let mut group = producer.create_empty(group::Info { start: 5 }).unwrap();
	for _ in 0..5 {
		group.put("x");
	}
	group.finish().unwrap();
	let consumer = producer.consume();
	drop(producer);
	// Date the last activity before advancing the cache clock past expiry.
	pool.sweep();
	pool.step(Duration::from_secs(2));
	pool.sweep();
	assert!(consumer.peek_group(5).is_none(), "payload cache expired");
	let mut sub = consumer.subscribe_now(replay());
	sub.set_range(..5);
	assert_eq!(
		sub.poll_finished(&kio::Waiter::noop()).map(|result| result.unwrap()),
		Poll::Ready(end)
	);
}

#[test]
fn a_wire_end_repeats_or_refines_but_never_moves() {
	let mut producer = track_producer("test", Info::timed());
	// A FETCH_OK names only the boundary; END_OF_TRACK may then name the frame before it.
	producer.finish_at(Position::group(6)).unwrap();
	producer.finish_at(Position { group: 5, frame: 5 }).unwrap();
	producer.finish_at(Position { group: 5, frame: 5 }).unwrap();
	assert_eq!(producer.finished(), Some(Position { group: 5, frame: 5 }));
	for moved in [Position { group: 5, frame: 4 }, Position::group(6), Position::group(5)] {
		assert!(matches!(producer.finish_at(moved), Err(Error::ProtocolViolation)));
	}
}

/// An end inside a group that already holds a frame at or past it would leave content
/// the end says does not exist.
#[test]
fn a_mid_group_end_refuses_to_cut_existing_frames() {
	let mut producer = track_producer("test", Info::timed());
	let mut group = producer.create_empty(group::Info { start: 5 }).unwrap();
	for _ in 0..6 {
		group.put("x");
	}
	assert!(matches!(
		producer.finish_at(Position { group: 5, frame: 5 }),
		Err(Error::ProtocolViolation)
	));
	assert_eq!(producer.finished(), None, "a refused end declares nothing");
	producer.finish_at(Position { group: 5, frame: 6 }).unwrap();
}

/// A mid-group end caps its group, whether the group exists yet or not.
#[test]
fn a_mid_group_end_caps_later_writes() {
	for early in [true, false] {
		let mut producer = track_producer("test", Info::timed());
		let end = Position { group: 5, frame: 2 };
		if early {
			producer.finish_at(end).unwrap();
		}
		let mut group = producer.create_empty(group::Info { start: 5 }).unwrap();
		group.put("x");
		if !early {
			producer.finish_at(end).unwrap();
		}
		group.put("x");
		assert!(matches!(
			group.write_frame(Frame::new(group.key_time(), b"x".as_slice())),
			Err(Error::Closed)
		));
		let mut frames = frame::Buffer::<1>::new();
		assert!(
			frames
				.push(frame::Frame::new(Timestamp::ZERO, bytes::Bytes::from_static(b"x")))
				.is_ok()
		);
		assert!(matches!(group.write_frames(&mut frames), Err(Error::Closed)));
		assert_eq!(group.frame_count(), 2);
		// A refused frame aborts its group, since a write past the end is a bug.
		assert!(matches!(
			group.create_frame(frame::Info {
				size: 1,
				timestamp: Timestamp::ZERO,
			}),
			Err(Error::Closed)
		));
		assert!(producer.create_empty(group::Info { start: 6 }).is_err());
	}
}

#[test]
fn end_reports_the_declared_end() {
	let mut producer = track_producer("test", Info::timed());
	assert_eq!(producer.finished(), None);

	let _open = producer.create_empty(group::Info { start: 5 }).unwrap();
	assert_eq!(producer.finished(), None, "a group does not declare an end");

	producer.finish_at(Position::group(9)).unwrap();
	assert_eq!(producer.finished(), Some(Position::group(9)));

	// finish() would try to declare a second boundary, so callers check first.
	assert!(producer.finish().is_err());
}

#[test]
fn end_reports_the_live_edge_after_finish() {
	let producer = track_producer("test", Info::timed());
	let _open = producer.create_empty(group::Info { start: 5 }).unwrap();
	producer.finish_shared().unwrap();
	assert_eq!(producer.finished(), Some(Position::group(6)));
}

#[test]
#[cfg(feature = "async")]
fn finish_at_declares_a_future_boundary() {
	let mut producer = track_producer("test", Info::timed());
	producer.put_empty(5);

	// Learn the track ends at group 6 (exclusive 7) while the live edge is still 5.
	producer.finish_at(Position::group(7)).unwrap();

	let mut consumer = producer.subscribe(None);
	assert_eq!(consumer.assert_group().start, 5);

	// The boundary is known immediately, but the track isn't done: group 6 is still
	// outstanding, so the consumer parks rather than seeing end-of-stream.
	let boundary = consumer
		.finished()
		.now_or_never()
		.expect("boundary is known immediately")
		.expect("would have errored");
	assert_eq!(boundary, Position::group(7));
	assert!(
		consumer.recv_group().now_or_never().is_none(),
		"should wait for the outstanding group"
	);

	// The trailing group arrives (below the boundary), then the track completes.
	producer.put_empty(6);
	assert_eq!(consumer.assert_group().start, 6);
	let done = consumer
		.recv_group()
		.now_or_never()
		.expect("should not block")
		.expect("would have errored");
	assert!(done.is_none(), "track completes once the boundary is reached");
}

#[test]
fn an_empty_group_bounds_its_neighbors() {
	let track = track_producer("test", Info::timed());
	let at = |ms| Timestamp::from_millis(ms).unwrap();
	track.append_empty(at(10)).unwrap().finish_at(30).unwrap();
	assert!(track.append_group(Frame::new(at(20), b"x".as_slice())).is_err());
	track
		.append_group(Frame::new(at(30), b"x".as_slice()))
		.unwrap()
		.finish()
		.unwrap();
}

/// A start is a timestamp: a timed track converts it into its timescale, an untimed track
/// takes the key as an unscaled one, and a start that doesn't match its track is refused
/// before any group exists.
#[test]
fn an_append_starts_at_a_timestamp_matching_its_track() {
	let timed = track_producer("timed", Info::timed());
	assert_eq!(
		timed.append_empty(Timestamp::from_secs(1).unwrap()).unwrap().start,
		1_000
	);
	assert!(matches!(
		timed.append_empty(Timestamp::unscaled(2_000)),
		Err(Error::Stream(StreamError::TimestampMismatch))
	));
	assert_eq!(timed.largest().map(|largest| largest.group), Some(1_000));

	let untimed = track_producer("untimed", Info::default());
	assert_eq!(untimed.append_empty(Timestamp::unscaled(5)).unwrap().start, 5);
	assert!(matches!(
		untimed.append_empty(Timestamp::from_millis(6).unwrap()),
		Err(Error::Stream(StreamError::TimestampMismatch))
	));
	assert_eq!(untimed.largest().map(|largest| largest.group), Some(5));
	untimed
		.append_empty(Timestamp::unscaled(u64::MAX - 1))
		.unwrap()
		.finish()
		.unwrap();
	assert!(matches!(
		untimed.append_empty(Timestamp::unscaled(u64::MAX)),
		Err(Error::BoundsExceeded(_))
	));
}

/// A group ended by `finish` reads whole but says nothing about where it ends; `finish_at`
/// declares the end a media reader checks against the next group.
#[kio::test]
#[cfg(feature = "async")]
async fn a_finished_group_declares_no_end() {
	let producer = track_producer("test", Info::timed());
	let mut open = producer.append_next().unwrap();
	open.put_at(0, "a");
	open.put_at(10, "b");
	open.finish().unwrap();
	let mut ended = producer.append_empty(Timestamp::from_millis(20).unwrap()).unwrap();
	ended.put_at(20, "c");
	ended.finish_at(30).unwrap();

	let mut reader = producer.subscribe(replay().with_range(0..).ordered(Order::Ascending));
	let mut first = reader.assert_group();
	assert_eq!(first.read_frame().await.unwrap().unwrap().payload, &b"a"[..]);
	assert_eq!(first.read_frame().await.unwrap().unwrap().payload, &b"b"[..]);
	assert!(first.read_frame().await.unwrap().is_none(), "every frame is read");
	assert_eq!(first.end(), None);
	assert_eq!(reader.assert_group().end(), Some(30));
}

#[kio::test]
#[cfg(feature = "async")]
async fn readers_end_at_the_boundary_with_missing_lower_groups() {
	let mut producer = track_producer("test", Info::timed());
	let mut arrival = producer.subscribe(superseding(None));
	let mut ordered = producer.subscribe(superseding(None)).ordered();
	producer.finish_at(Position::group(3)).unwrap();
	let _open = producer.create_empty(group::Info { start: 2 }).unwrap();

	// Missing lower groups do not hold either reader for the wire's grace.
	// The last group's own stream remains open independently of the track end.
	assert_eq!(arrival.assert_group().start, 2);
	// They are reported as one gap, since nothing was produced below the group.
	let Some(Item::Gap { range, .. }) = ordered.next_item().await.unwrap() else {
		panic!("the missing groups are reported")
	};
	assert_eq!(range, 0..2);
	assert_eq!(ordered.next_group().await.unwrap().unwrap().start, 2);
	assert!(arrival.recv_group().now_or_never().unwrap().unwrap().is_none());
	assert!(ordered.next_group().now_or_never().unwrap().unwrap().is_none());

	// Reaching the boundary did not settle the open group: an abort still wins.
	producer.abort(Error::Timeout).unwrap();
	assert!(matches!(
		arrival.recv_group().now_or_never().unwrap(),
		Err(Error::Timeout)
	));
	let next = ordered.next_item().now_or_never().unwrap();
	assert!(
		matches!(next, Err(Error::Timeout)),
		"{:?}",
		next.map(|i| i.map(|i| match i {
			Item::Gap { range, error, .. } => format!("{range:?} {error}"),
			_ => "group".into(),
		}))
	);
}

/// A received copy whose feed starts at group 0 and whose end is declared at group `end`, with
/// a reader of it all.
#[cfg(feature = "async")]
fn received_tail(end: u64) -> (Producer, Subscriber) {
	let mut producer = track_producer("test", None);
	producer.received();
	let arrival = producer.subscribe(replay());
	producer.start_at(0).unwrap();
	producer.finish_at(Position::group(end)).unwrap();
	(producer, arrival)
}

/// A received copy's end holds readers at a hole below it, since a lower group's stream
/// may arrive after a higher one, until the hole fills or its grace passes. The last
/// producer going ends them regardless.
#[test]
#[cfg(feature = "async")]
fn a_pending_tail_holds_readers_at_a_hole() {
	let (producer, mut arrival) = received_tail(3);
	let mut open = Vec::new();
	for key in [2, 0, 1] {
		assert_eq!(read_now(&mut arrival, false), None, "held at the hole");
		open.push(producer.create_empty(group::Info { start: key }).unwrap());
		assert_eq!(arrival.assert_group().start, key);
	}
	assert_eq!(read_now(&mut arrival, false), Some(None), "the tail is full");

	for dropped in [false, true] {
		let (producer, mut arrival) = received_tail(2);
		let _high = producer.create_empty(group::Info { start: 1 }).unwrap();
		assert_eq!(arrival.assert_group().start, 1);
		assert_eq!(read_now(&mut arrival, false), None);
		// The subscription's max delay is the grace.
		match dropped {
			false => elapse(&producer, replay().widest()),
			true => drop(producer),
		}
		assert_eq!(read_now(&mut arrival, false), Some(None), "dropped={dropped}");
	}
}

/// Only a received copy waits for its tail: a local publisher's end below a hole ends
/// readers once the edge reaches it, as the publisher skipped the group.
#[test]
#[cfg(feature = "async")]
fn a_local_end_does_not_wait_for_a_tail() {
	let mut producer = track_producer("test", None);
	let mut arrival = producer.subscribe(replay());
	producer.start_at(0).unwrap();
	producer.finish_at(Position::group(2)).unwrap();
	producer.put_empty(1);
	assert_eq!(arrival.assert_group().start, 1);
	assert_eq!(read_now(&mut arrival, false), Some(None));
}

/// Neither a group the publisher dropped nor one that arrived and was evicted is in flight, so
/// it holds no reader at the end.
#[test]
#[cfg(feature = "async")]
fn a_dropped_or_evicted_group_fills_the_tail() {
	let (producer, mut arrival) = received_tail(3);
	producer.put_empty(2);
	assert_eq!(arrival.assert_group().start, 2);
	assert_eq!(read_now(&mut arrival, false), None, "held at the hole");
	producer.drop_groups(0..2);
	assert_eq!(read_now(&mut arrival, false), Some(None));

	let (producer, mut arrival) = received_tail(3);
	for key in [0, 1] {
		producer.put_empty(key);
		assert_eq!(arrival.assert_group().start, key);
	}
	elapse(&producer, cache::DEFAULT_EXPIRY + Duration::from_secs(1));
	producer.put_empty(2);
	assert!(
		!producer.state.read().data.lookup.contains_key(&0),
		"group 0 was evicted"
	);
	assert_eq!(arrival.assert_group().start, 2);
	assert_eq!(read_now(&mut arrival, false), Some(None));
}

/// The grace alone ends a reader parked at a hole, with no write to wake it: below an
/// arrival it runs from that arrival, and above the last one from the declared end.
#[kio::test]
#[cfg(feature = "async")]
async fn a_parked_reader_wakes_when_the_tail_grace_passes() {
	// The subscription's max delay is the grace.
	let grace = replay().widest();
	// Hole 0 sits below arrival 1; holes 2..4 sit above the last arrival.
	for (end, arrived_late) in [(2, false), (4, true)] {
		let mut producer = track_producer("test", None);
		producer.received();
		elapse(&producer, Duration::ZERO);
		let mut arrival = producer.subscribe(replay());
		producer.start_at(0).unwrap();
		producer.put_empty(1);
		assert_eq!(arrival.assert_group().start, 1);
		if arrived_late {
			// The end comes later than the arrival, so its gap runs from the end.
			elapse(&producer, grace / 2);
		}
		producer.finish_at(Position::group(end)).unwrap();

		let (woken, waiter) = Flag::waiter();
		assert!(
			arrival.poll_recv_group(&waiter).is_pending(),
			"end {end}: held at the hole"
		);
		if arrived_late {
			// Hole 0 folds a grace after the arrival: the reader wakes to judge it a miss,
			// which nothing fills, and stays held for the holes above.
			elapse(&producer, grace / 2);
			assert!(woken.take(), "end {end}: the fold went unjudged");
			assert!(arrival.poll_recv_group(&waiter).is_pending());
			elapse(&producer, grace / 2 - Duration::from_millis(1));
		} else {
			elapse(&producer, grace - Duration::from_millis(1));
		}
		assert!(!woken.take(), "end {end}: woken before the grace");
		assert!(arrival.poll_recv_group(&waiter).is_pending());
		elapse(&producer, Duration::from_millis(1));
		assert!(woken.take(), "end {end}: the grace never woke the reader");
		assert!(matches!(arrival.poll_recv_group(&waiter), Poll::Ready(Ok(None))));
	}
}

/// A copy whose wire names every start never gives up on a hole, below an arrival or above
/// the last one, until it fills; one whose wire does not gives it up [`ledger::GRACE`] after
/// it is late under an unbounded max delay, as under none, since nothing may ever name it.
#[test]
#[cfg(feature = "async")]
fn an_unbounded_tail_holds_readers_at_a_hole_only_on_a_proven_copy() {
	// Hole 0 sits below arrival 1; hole 1 sits above arrival 0.
	for proven in [true, false] {
		for (arrived, missing) in [(1, 0), (0, 1)] {
			let mut producer = track_producer("test", None);
			producer.received();
			if proven {
				producer.proven();
			}
			elapse(&producer, Duration::ZERO);
			let mut arrival = producer.subscribe(replay().with_max(None));
			producer.start_at(0).unwrap();
			producer.finish_at(Position::group(2)).unwrap();
			producer.put_empty(arrived);
			assert_eq!(arrival.assert_group().start, arrived);

			elapse(&producer, ledger::GRACE - Duration::from_millis(1));
			assert!(
				arrival.recv_group().now_or_never().is_none(),
				"proven={proven} hole {missing}: given up on within the grace"
			);
			elapse(&producer, Duration::from_secs(3600));
			if !proven {
				assert!(
					arrival.recv_group().now_or_never().unwrap().unwrap().is_none(),
					"hole {missing}: given up a grace after it was late"
				);
				continue;
			}
			assert!(
				arrival.recv_group().now_or_never().is_none(),
				"hole {missing}: given up on"
			);
			producer.put_empty(missing);
			assert_eq!(arrival.assert_group().start, missing);
			// Its session settles the tail once it has every group stream.
			assert!(arrival.recv_group().now_or_never().is_none(), "the session settles it");
			producer.finish_shared().unwrap();
			assert!(arrival.recv_group().now_or_never().unwrap().unwrap().is_none());
		}
	}
}

/// An end declared ahead of a feed still delivering does not cut it off: each arrival
/// restarts the grace for the groups above it. A feed that stalls past it ends readers.
#[test]
#[cfg(feature = "async")]
fn a_delivering_feed_holds_an_end_declared_ahead() {
	let mut producer = track_producer("test", None);
	producer.received();
	let grace = replay().widest();
	let mut arrival = producer.subscribe(replay());
	producer.start_at(0).unwrap();
	producer.finish_at(Position::group(5)).unwrap();
	for key in 0..3 {
		elapse(&producer, grace / 2);
		producer.put_empty(key);
		assert_eq!(arrival.assert_group().start, key);
	}
	elapse(&producer, grace - Duration::from_millis(1));
	assert!(arrival.recv_group().now_or_never().is_none(), "still within the grace");
	elapse(&producer, Duration::from_millis(1));
	assert!(arrival.recv_group().now_or_never().unwrap().unwrap().is_none());
}

/// A start declared after the end asks the feed for groups it may only now send, so the
/// tail above the last arrival waits a fresh grace from it, not what is left of the end's.
#[test]
#[cfg(feature = "async")]
fn a_late_start_restarts_the_tail_grace() {
	let mut producer = track_producer("test", None);
	producer.received();
	let grace = replay().widest();
	let mut arrival = producer.subscribe(replay());
	producer.finish_at(Position::group(2)).unwrap();
	elapse(&producer, grace - Duration::from_millis(1));
	producer.start_at(0).unwrap();
	elapse(&producer, Duration::from_millis(1));
	assert!(arrival.recv_group().now_or_never().is_none(), "a fresh grace");
	elapse(&producer, grace - Duration::from_millis(1));
	assert!(arrival.recv_group().now_or_never().unwrap().unwrap().is_none());
}

/// While the start is pending, everything below the end is owed, but only what has
/// not arrived or been dropped: an end with nothing missing below it ends readers at once, and
/// a hole is owed until the grace passes.
#[test]
#[cfg(feature = "async")]
fn a_pending_start_owes_nothing_already_accounted_for() {
	for (arrived, dropped, end, owed) in [
		(None, 0..0, 0, false),
		(Some(0), 1..2, 2, false),
		(Some(1), 0..0, 2, true),
	] {
		let mut producer = track_producer("test", None);
		producer.received();
		producer.request_start(None).unwrap();
		let mut arrival = producer.subscribe(replay());
		if let Some(key) = arrived {
			producer.put_empty(key);
			assert_eq!(arrival.assert_group().start, key);
		}
		producer.drop_groups(dropped);
		producer.finish_at(Position::group(end)).unwrap();
		if owed {
			assert_eq!(read_now(&mut arrival, false), None, "group 0 is owed");
			elapse(&producer, replay().widest());
		}
		assert_eq!(read_now(&mut arrival, false), Some(None), "end {end}");
	}
}

/// An ordered read of a copy whose start is pending at no floor waits on the start rather
/// than hand out the first group to arrive: groups arrive newest first, so the feed may
/// start below it.
#[test]
#[cfg(feature = "async")]
fn an_ordered_read_waits_on_a_pending_start() {
	let every = || Subscription::default().with_max(None);
	let mut producer = received_producer(None);
	producer.request_start(None).unwrap();
	let mut ordered = producer.subscribe(every()).ordered();
	put(&producer, 1, None);
	assert_eq!(items(&mut ordered), ["pending"]);
	producer.start_at(0).unwrap();
	assert_eq!(items(&mut ordered), ["pending"], "group 0 is owed");
	put(&producer, 0, None);
	assert_eq!(items(&mut ordered), ["group 0", "group 1", "pending"]);

	// A start at the first arrival owes nothing below it.
	let mut producer = received_producer(None);
	producer.request_start(None).unwrap();
	let mut ordered = producer.subscribe(every()).ordered();
	put(&producer, 1, None);
	producer.start_at(1).unwrap();
	assert_eq!(items(&mut ordered), ["group 1", "pending"]);
}

/// A fetched copy of a group the live feed still owes never reaches an arrival-order
/// reader, so it does not fill the hole: the reader waits for the live group.
#[kio::test]
#[cfg(feature = "async")]
async fn a_fetched_group_does_not_fill_a_pending_tail() {
	let mut producer = track_producer("test", None);
	producer.received();
	let dynamic = producer.requests();
	let consumer = producer.consume();
	let mut arrival = producer.subscribe(None);
	producer.start_at(0).unwrap();
	producer.finish_at(Position::group(2)).unwrap();
	let _high = producer.create_empty(group::Info { start: 1 }).unwrap();
	assert_eq!(arrival.assert_group().start, 1);

	let _pending = consumer.fetch_group(0, None);
	let req = dynamic.expect_fill_group("a fill is asked");
	req.accept(None).unwrap().expect("a fresh group").finish().unwrap();
	assert!(
		arrival.recv_group().now_or_never().is_none(),
		"the live group 0 is still owed"
	);
}

/// An abort ends the wait for a pending tail. A group the tail still owed was cut off, so
/// readers get the abort; one the grace already gave up on was lost before it, so they end
/// cleanly.
#[test]
#[cfg(feature = "async")]
fn an_abort_past_the_grace_ends_a_pending_tail_cleanly() {
	for (waited, ended) in [
		(Duration::ZERO, false),
		(ledger::GRACE / 2, false),
		(ledger::GRACE, true),
	] {
		let mut producer = track_producer("test", None);
		producer.received();
		let mut arrival = producer.subscribe(None);
		producer.start_at(0).unwrap();
		producer.finish_at(Position::group(3)).unwrap();
		for key in [0, 2] {
			producer.put_empty(key);
			assert_eq!(arrival.assert_group().start, key);
		}
		assert_eq!(read_now(&mut arrival, false), None, "held at the hole");

		elapse(&producer, waited);
		producer.abort(Error::Dropped).unwrap();
		match arrival.recv_group().now_or_never().unwrap() {
			Ok(None) => assert!(ended, "waited {waited:?}"),
			Err(Error::Dropped) => assert!(!ended, "waited {waited:?}"),
			res => panic!("waited {waited:?}: {:?}", res.map(|_| ())),
		}
	}
}

/// The wire's end can land after the highest group, with lower groups still owed. A
/// reader already past that group stays held at the hole: the end never shows without
/// its pending tail.
#[kio::test]
#[cfg(feature = "async")]
async fn an_end_after_the_highest_group_holds_the_reader() {
	let mut producer = track_producer("test", None);
	producer.received();
	let mut arrival = producer.subscribe(replay());
	producer.start_at(0).unwrap();
	let _high = producer.create_empty(group::Info { start: 2 }).unwrap();
	assert_eq!(arrival.assert_group().start, 2);
	assert!(arrival.recv_group().now_or_never().is_none());

	producer.finish_at(Position::group(3)).unwrap();
	assert!(arrival.recv_group().now_or_never().is_none(), "held at the hole");
	assert!(
		matches!(producer.finish_at(Position::group(2)), Err(Error::ProtocolViolation)),
		"a second end is refused"
	);
	assert_eq!(producer.finished(), Some(Position::group(3)), "the first end stands");

	let mut _low = Vec::new();
	for key in [0, 1] {
		_low.push(producer.create_empty(group::Info { start: key }).unwrap());
		assert_eq!(arrival.assert_group().start, key);
	}
	assert!(arrival.recv_group().now_or_never().unwrap().unwrap().is_none());
}

/// An abort before the declared end settled wins over it: the boundary was reached,
/// but a group below it was still open, so the track was cut off rather than ended.
#[test]
#[cfg(feature = "async")]
fn abort_before_the_end_settles_wins() {
	let mut producer = track_producer("test", Info::timed());
	let mut consumer = producer.subscribe(replay().ordered(Order::Ascending));

	let head = producer.create_empty(group::Info { start: 0 }).unwrap();
	head.finish().unwrap();
	let _tail = producer.create_empty(group::Info { start: 1 }).unwrap();
	producer.finish_at(Position::group(2)).unwrap();
	assert_eq!(consumer.assert_group().start, 0);

	producer.abort(Error::Timeout).unwrap();
	let res = consumer.recv_group().now_or_never().expect("should not block");
	assert!(matches!(res, Err(Error::Timeout)));
}

/// A group given up unfinished holds the end open once the track reclaims its slot,
/// whether the end was declared before or after, so a track abort cuts the track off.
#[test]
#[cfg(feature = "async")]
fn a_reclaimed_aborted_group_still_holds_the_end() {
	let noop = kio::Waiter::noop();
	for declared_first in [false, true] {
		let mut producer = track_producer("test", Info::timed());
		let consumer = producer.consume();

		let head = producer.create_empty(group::Info { start: 0 }).unwrap();
		producer.put_empty(1);
		if declared_first {
			producer.finish_at(Position::group(2)).unwrap();
		}
		head.abort();
		assert!(!producer.state.read().data.lookup.contains_key(&0), "reclaimed at once");
		if !declared_first {
			producer.finish_at(Position::group(2)).unwrap();
		}
		assert!(producer.poll_closed(&noop).is_pending(), "{declared_first}");

		producer.clone().abort(Error::Timeout).unwrap();
		let closed = producer.poll_closed(&noop);
		assert!(
			matches!(closed, Poll::Ready(Err(Error::Timeout))),
			"{declared_first}: {closed:?}"
		);
		let complete = consumer.poll_complete(&noop);
		assert!(
			matches!(complete, Poll::Ready(Err(Error::Timeout))),
			"{declared_first}: {complete:?}"
		);
	}
}

/// The wire accounted for every group but one reset before the live join. Only
/// readers starting past the reset drained, and a cut during a new fill wins even there.
#[test]
#[cfg(feature = "async")]
fn a_received_end_settles_only_past_an_unfinished_group() {
	let noop = kio::Waiter::noop();
	for ordered in [false, true] {
		for cut in [false, true] {
			let mut producer = received_producer(None);
			producer.anchored();
			producer.proven();
			producer.start_at(0).unwrap();
			let track = producer.consume();
			let mut early = producer.subscribe(replay().with_range(0..));
			let first = framed(&producer, 0, 1);
			assert!(matches!(early.poll_group(ordered, &noop), Poll::Ready(Ok(Some(g))) if g.start == 0));
			first.abort();
			let joined = framed(&producer, 1, 1);
			let mut late = producer.subscribe(live_join());
			for reader in [&mut early, &mut late] {
				assert!(matches!(reader.poll_group(ordered, &noop), Poll::Ready(Ok(Some(g))) if g.start == 1));
			}
			joined.finish().unwrap();
			// Watching on past the cache lifetime must not lose the clean end.
			elapse(&producer, cache::DEFAULT_EXPIRY + Duration::from_secs(1));
			framed(&producer, 2, 1).finish().unwrap();
			assert!(track.peek_group(1).is_none());
			for reader in [&mut early, &mut late] {
				assert!(matches!(reader.poll_group(ordered, &noop), Poll::Ready(Ok(Some(g))) if g.start == 2));
			}
			producer.finish_at(Position::group(3)).unwrap();
			producer.finish_shared().unwrap();
			if cut {
				producer.cut(Error::Timeout).unwrap();
			} else {
				producer.abort(Error::Timeout).unwrap();
			}
			assert!(matches!(track.poll_complete(&noop), Poll::Ready(Err(_))));
			assert!(matches!(early.poll_group(ordered, &noop), Poll::Ready(Err(_))));
			let end = late.poll_group(ordered, &noop);
			if cut {
				assert!(matches!(end, Poll::Ready(Err(_))));
			} else {
				assert!(matches!(end, Poll::Ready(Ok(None))));
			}
		}
	}
}

/// A later reset resolved before the first. A viewer joining on the restored
/// group drains whether the cache still holds the recovery at close or not.
#[test]
#[cfg(feature = "async")]
fn a_live_join_at_a_recovered_group_drains() {
	for expire in [false, true] {
		let mut producer = received_producer(None);
		producer.anchored();
		producer.proven();
		producer.start_at(0).unwrap();
		let track = producer.consume();
		framed(&producer, 0, 1).abort();
		framed(&producer, 1, 1).abort();
		framed(&producer, 1, 1).finish().unwrap();
		let mut reader = producer.subscribe(live_join());
		assert_eq!(reader.assert_group().start, 1);
		if expire {
			elapse(&producer, cache::DEFAULT_EXPIRY + Duration::from_secs(1));
			framed(&producer, 2, 1).finish().unwrap();
			assert!(track.peek_group(1).is_none());
			assert_eq!(reader.assert_group().start, 2);
		}
		producer.finish_at(Position::group(if expire { 3 } else { 2 })).unwrap();
		producer.finish_shared().unwrap();
		producer.abort(Error::Timeout).unwrap();
		let noop = kio::Waiter::noop();
		assert!(matches!(track.poll_complete(&noop), Poll::Ready(Err(_))));
		assert!(
			matches!(reader.poll_recv_group(&noop), Poll::Ready(Ok(None))),
			"expire={expire}"
		);
	}
}

/// A group header accounts for an arrival. The group still has to finish, even
/// when the same copy lost a group before the join and delivered a newer one whole.
#[test]
#[cfg(feature = "async")]
fn a_live_join_still_fails_on_an_open_group_in_its_range() {
	let mut producer = received_producer(None);
	producer.anchored();
	producer.proven();
	producer.start_at(0).unwrap();
	framed(&producer, 0, 1).abort();
	let _open = framed(&producer, 1, 1);
	let mut reader = producer.subscribe(live_join());
	assert_eq!(reader.assert_group().start, 1);
	framed(&producer, 2, 1).finish().unwrap();
	assert_eq!(reader.assert_group().start, 2);
	producer.finish_at(Position::group(3)).unwrap();
	producer.finish_shared().unwrap();
	producer.abort(Error::Timeout).unwrap();
	assert!(matches!(
		reader.poll_recv_group(&kio::Waiter::noop()),
		Poll::Ready(Err(_))
	));
}

/// A reclaimed cut stops holding the end once its key resolves: a copy of it created again
/// finishes, or it is skipped or dropped for good, as a group dropped while still open is. The
/// wait parked on the end wakes, the end settles clean, and a later track abort keeps it.
#[test]
#[cfg(feature = "async")]
fn a_resolved_cut_releases_the_end() {
	for (resolve, open) in [("refill", false), ("skip", false), ("drop", false), ("drop", true)] {
		let mut producer = track_producer("test", Info::timed());
		let requests = producer.requests();
		let consumer = producer.consume();
		let noop = kio::Waiter::noop();

		let mut head = Some(producer.create_empty(group::Info { start: 0 }).unwrap());
		producer.put_empty(1);
		if !open {
			head.take().unwrap().abort();
		}
		producer.finish_at(Position::group(2)).unwrap();
		let (flag, waiter) = Flag::waiter();
		assert!(producer.poll_closed(&waiter).is_pending(), "{resolve}");

		match resolve {
			"refill" => {
				let refill = producer.create_empty(group::Info { start: 0 }).unwrap();
				assert!(producer.poll_closed(&waiter).is_pending(), "{resolve}: still written");
				flag.take();
				refill.finish().unwrap();
			}
			"skip" => requests.skip_groups(0..1),
			_ => requests.drop_groups(0..1).unwrap(),
		}
		assert!(flag.take(), "{resolve}: resolving wakes the wait");
		assert!(matches!(producer.poll_closed(&noop), Poll::Ready(Ok(()))), "{resolve}");

		producer.clone().abort(Error::Timeout).unwrap();
		let closed = producer.poll_closed(&noop);
		assert!(matches!(closed, Poll::Ready(Ok(()))), "{resolve}: {closed:?}");
		let complete = consumer.poll_complete(&noop);
		assert!(matches!(complete, Poll::Ready(Ok(()))), "{resolve}: {complete:?}");
	}
}

/// A cut resolved by a whole copy stays resolved once the cache lets that copy go, and a
/// group that finished between two cuts holds nothing once the lower one resolves.
#[test]
#[cfg(feature = "async")]
fn a_resolved_cut_outlives_its_copy() {
	let noop = kio::Waiter::noop();
	let mut producer = track_producer("test", Info::timed());
	let head = producer.create_empty(group::Info { start: 0 }).unwrap();
	producer.put_empty(1);
	head.abort();
	let refill = producer.create_empty(group::Info { start: 0 }).unwrap();
	refill.finish().unwrap();
	producer.state.write().ok().expect("open").uncache(0).expect("cached");
	producer.state.write().ok().expect("open").uncache(1).expect("cached");
	producer.finish_at(Position::group(2)).unwrap();
	let closed = producer.poll_closed(&noop);
	assert!(matches!(closed, Poll::Ready(Ok(()))), "{closed:?}");
}

/// A refill that starts past frame 0 restores less than the track promised, so the cut it
/// answers still holds the end, and a later track abort cuts the track off.
#[kio::test]
#[cfg(feature = "async")]
async fn a_refill_short_of_frame_zero_leaves_the_cut() {
	let noop = kio::Waiter::noop();
	let mut producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let consumer = producer.consume();
	let head = producer.create_empty(group::Info { start: 0 }).unwrap();
	producer.put_empty(1);
	head.abort();
	producer.finish_at(Position::group(2)).unwrap();

	let _fetch = consumer.fetch_group(
		0,
		group::Fetch {
			frame_start: 1,
			..Default::default()
		},
	);
	let mut fetched = dynamic
		.requested_fill_group()
		.await
		.unwrap()
		.accept(Info::timed())
		.unwrap()
		.expect("a fresh group");
	fetched.put("tail");
	fetched.finish().unwrap();
	assert!(producer.poll_closed(&noop).is_pending());

	producer.clone().abort(Error::Timeout).unwrap();
	let closed = producer.poll_closed(&noop);
	assert!(matches!(closed, Poll::Ready(Err(Error::Timeout))), "{closed:?}");
}

/// A refill of the group the end cuts inside restores it once it writes up to that end,
/// whether or not its transport caps it there; one finished short of it still holds the
/// end, so a track abort cuts the track off.
#[kio::test]
#[cfg(feature = "async")]
async fn a_refill_reaching_a_mid_group_end_resolves_the_cut() {
	let noop = kio::Waiter::noop();
	for (bounded, written) in [(false, 2), (false, 1), (true, 2), (true, 1)] {
		let mut producer = track_producer("test", Info::timed());
		let dynamic = producer.requests();
		let consumer = producer.consume();
		let mut head = producer.create_empty(group::Info { start: 0 }).unwrap();
		head.put("a");
		producer.finish_at(Position { group: 0, frame: 2 }).unwrap();
		head.abort();
		assert!(producer.poll_closed(&noop).is_pending());

		let _fetch = consumer.fetch_group(0, None);
		let mut fetched = match bounded {
			true => (producer.state.write().ok().unwrap())
				.insert_group_request(0, group::Bounds { start: 0, end: Some(2) }, None)
				.unwrap(),
			false => dynamic
				.requested_fill_group()
				.await
				.unwrap()
				.accept(Info::timed())
				.unwrap(),
		}
		.expect("a fresh group");
		for payload in [&b"a"[..], &b"b"[..]].into_iter().take(written) {
			fetched.put(bytes::Bytes::from_static(payload));
		}
		fetched.finish().unwrap();
		if written == 2 {
			let closed = producer.poll_closed(&noop);
			assert!(matches!(closed, Poll::Ready(Ok(()))), "{bounded}: {closed:?}");
			continue;
		}
		assert!(
			producer.poll_closed(&noop).is_pending(),
			"{bounded}: finished short of the end"
		);
		producer.clone().abort(Error::Timeout).unwrap();
		let closed = producer.poll_closed(&noop);
		assert!(
			matches!(closed, Poll::Ready(Err(Error::Timeout))),
			"{bounded}: {closed:?}"
		);
	}
}

/// A local session closing is a dead route to the origin, not finished content, so a
/// replacement route can take over where it left off. The frames a copy committed to the group
/// it left open still count as how far it was written, so a front weighs a later copy that got
/// further into the same group as progress.
#[test]
fn session_close_is_not_completion_and_keeps_the_resume_position() {
	let producer = track_producer("local", Info::timed());
	let consumer = producer.consume();
	producer.append_next().unwrap().finish().unwrap();
	let mut group = producer.append_next().unwrap();
	group.put("a");
	group.put("b");
	let at = Some(Position { group: 1, frame: 2 });
	assert_eq!(consumer.written(), at);
	producer
		.abort(Error::Stream(StreamError::Session(crate::SessionError::Cancel)))
		.unwrap();
	assert!(matches!(
		consumer.poll_complete(&kio::Waiter::noop()),
		Poll::Ready(Err(_))
	));
	assert_eq!(consumer.resume_position(), at);
	assert_eq!(consumer.written(), at);
}

/// `closed` settles once the declared end is reached, not when it is declared, and that is
/// final: neither a late group below it nor an abort changes the outcome.
#[test]
#[cfg(feature = "async")]
fn closed_settles_on_a_reached_end() {
	let waiter = kio::Waiter::noop();
	let mut producer = track_producer("test", Info::timed());
	let demand = producer.demand();
	let settled = |producer: &Producer| {
		matches!(producer.poll_closed(&waiter), Poll::Ready(Ok(())))
			&& matches!(demand.closed().now_or_never(), Some(Ok(())))
	};
	producer.put_empty(4);
	producer.finish_at(Position::group(6)).unwrap();
	assert!(producer.poll_closed(&waiter).is_pending(), "group 5 is still to come");
	assert!(demand.closed().now_or_never().is_none());

	producer.put_empty(5);
	assert!(settled(&producer));
	assert!(
		producer.poll_aborted(&waiter).is_pending(),
		"lower groups may still arrive"
	);
	let _late = producer.create_empty(group::Info { start: 3 }).unwrap();
	assert!(settled(&producer));
	producer.clone().abort(Error::Stream(StreamError::Cancel)).unwrap();
	assert!(settled(&producer));
}

/// A group still open below a reached end keeps the outcome pending: it finishing settles
/// the end and wakes the wait, while an abort before then cuts the track off.
#[test]
#[cfg(feature = "async")]
fn closed_waits_for_open_groups_below_the_end() {
	let mut producer = track_producer("test", Info::timed());
	let open = producer.append_next().unwrap();
	producer.finish_at(Position::group(1)).unwrap();
	let (flag, waiter) = Flag::waiter();
	assert!(producer.poll_closed(&waiter).is_pending(), "group 0 may still abort");
	open.finish().unwrap();
	assert!(flag.take(), "the group finishing wakes the wait");
	assert!(matches!(producer.poll_closed(&waiter), Poll::Ready(Ok(()))));

	let mut cut = track_producer("cut", Info::timed());
	let _open = cut.append_next().unwrap();
	cut.finish_at(Position::group(1)).unwrap();
	assert!(cut.poll_closed(&kio::Waiter::noop()).is_pending());
	cut.clone().abort(Error::Stream(StreamError::Cancel)).unwrap();
	assert!(matches!(
		cut.poll_closed(&kio::Waiter::noop()),
		Poll::Ready(Err(Error::Stream(StreamError::Cancel)))
	));
}

/// A received end whose tail grace passed is final once `closed()` reports it: a later
/// subscription with a longer grace, and an abort within it, leave the clean outcome.
#[test]
fn a_reported_end_survives_a_longer_grace() {
	let waiter = kio::Waiter::noop();
	let mut producer = track_producer("test", None);
	producer.received();
	let _short = producer.subscribe(None);
	producer.start_at(0).unwrap();
	producer.finish_at(Position::group(3)).unwrap();
	for key in [0, 2] {
		producer.put_empty(key);
	}
	assert!(producer.poll_closed(&waiter).is_pending(), "held at the hole");
	elapse(&producer, ledger::GRACE);
	assert!(matches!(producer.poll_closed(&waiter), Poll::Ready(Ok(()))));

	let _long = producer.subscribe(Subscription::default().with_max(ledger::GRACE * 10));
	assert!(matches!(producer.poll_closed(&waiter), Poll::Ready(Ok(()))));
	producer.clone().abort(Error::Stream(StreamError::Cancel)).unwrap();
	assert!(matches!(producer.poll_closed(&waiter), Poll::Ready(Ok(()))));
}

/// An abort short of the end is the outcome, and so is the last producer leaving a reader
/// nothing can ask for the track again; leaving nobody, the track ends cleanly.
#[test]
#[cfg(feature = "async")]
fn closed_reports_an_unfinished_end() {
	let waiter = kio::Waiter::noop();
	let aborted = track_producer("aborted", Info::timed());
	aborted.clone().abort(Error::Timeout).unwrap();
	assert!(matches!(aborted.poll_closed(&waiter), Poll::Ready(Err(Error::Timeout))));

	let read = track_producer("read", Info::timed());
	let demand = read.demand();
	let reader = read.subscribe(None);
	drop(read);
	assert!(matches!(demand.closed().now_or_never(), Some(Err(Error::Dropped))));
	drop(reader);

	let unwanted = track_producer("unwanted", Info::timed());
	unwanted.append_next().unwrap().finish().unwrap();
	let _open = unwanted.append_next().unwrap();
	let demand = unwanted.demand();
	drop(unwanted);
	assert!(matches!(demand.closed().now_or_never(), Some(Ok(()))));
}

/// An abort short of the end, or the last producer dropping, keeps the groups that finished for
/// a reader that has not pulled them yet: it gets them, then the error. The open group nobody
/// will finish is gone, on both cursors.
#[test]
#[cfg(feature = "async")]
fn abort_keeps_finished_groups_for_a_slow_reader() {
	for aborted in [true, false] {
		let producer = track_producer("test", Info::timed());
		let mut arrival = producer.subscribe(replay());
		let mut ordered = producer.subscribe(replay()).ordered();
		for key in 0..2 {
			producer.put_empty(key);
		}
		let _open = producer.create_empty(group::Info { start: 2 }).unwrap();
		match aborted {
			true => producer.abort(Error::Timeout).unwrap(),
			false => drop(producer),
		}

		assert_eq!(drain(&mut arrival), [1, 0]);
		assert_eq!(drain_ordered(&mut ordered), [0, 1]);
		for res in [arrival.recv_group().now_or_never(), ordered.next_group().now_or_never()] {
			match res.expect("should not block") {
				Err(Error::Timeout) => assert!(aborted),
				Err(Error::Dropped) => assert!(!aborted),
				res => panic!("aborted={aborted}: {:?}", res.map(|_| ())),
			}
		}
	}
}

/// A closed track's groups, its latest included, expire once idle, so a stale
/// consumer cannot pin them. A live track's latest stays protected.
#[test]
fn closed_track_expires_its_latest_group() {
	let pool = cache::Pool::new(cache::Config::default().with_expiry(Duration::from_secs(1)));

	let live = track_producer_pooled("live", pool.clone());
	live.append_next().unwrap().finish().unwrap();

	let aborted = track_producer_pooled("aborted", pool.clone());
	aborted.append_next().unwrap().finish().unwrap();
	let stale_aborted = aborted.consume();
	aborted.abort(Error::Timeout).unwrap();

	let finished = track_producer_pooled("finished", pool.clone());
	finished.append_next().unwrap().finish().unwrap();
	let finished = finished.finish().unwrap();
	let stale_finished = finished.consume();
	drop(finished);

	// The first pass dates the activity it has not seen yet; the next one expires it.
	for _ in 0..2 {
		pool.step(Duration::from_secs(2));
		pool.sweep();
	}

	assert!(live.consume().peek_group(0).is_some(), "a live track keeps its latest");
	assert!(
		stale_aborted.peek_group(0).is_none(),
		"an aborted track's latest expired"
	);
	assert!(
		stale_finished.peek_group(0).is_none(),
		"a sealed track's latest expired"
	);
}

/// An abort after every group below the declared end finished leaves the end standing, whether
/// or not the reader took them first.
#[test]
#[cfg(feature = "async")]
fn abort_after_the_end_settles_ends_clean() {
	for received in [false, true] {
		for read_first in [false, true] {
			let mut producer = track_producer("test", None);
			if received {
				producer.received();
				producer.start_at(0).unwrap();
			}
			let mut consumer = producer.subscribe(replay());
			for key in [1, 0] {
				producer.put_empty(key);
			}
			producer.finish_at(Position::group(2)).unwrap();
			let (producer, mut read) = (Some(producer), Vec::new());
			if read_first {
				read = vec![consumer.assert_group().start, consumer.assert_group().start];
			}
			producer.unwrap().abort(Error::Timeout).unwrap();
			read.extend(drain(&mut consumer));
			assert_eq!(read, [1, 0], "received={received} read_first={read_first}");
			assert_eq!(read_now(&mut consumer, false), Some(None));
		}
	}
}

/// The settled end stands on the ordered cursor even where it has nothing to read:
/// capped below the end, and with a gap below the cap. Parking is not an option on a
/// closed track (the channel would turn it into the abort), so these end clean.
#[test]
#[cfg(feature = "async")]
fn abort_after_the_end_settles_ends_clean_below_the_cap() {
	for (keys, end, cap) in [([0, 1], 2, 1), ([0, 2], 3, 2)] {
		let mut producer = track_producer("test", Info::timed());
		let mut consumer = producer.subscribe(None).ordered();
		for key in keys {
			producer.put_empty(key);
		}
		producer.finish_at(Position::group(end)).unwrap();
		producer.abort(Error::Timeout).unwrap();

		consumer.set_range(..cap);
		assert_eq!(drain_ordered(&mut consumer), [0]);
		let ended = consumer.next_group().now_or_never().expect("should not block");
		assert!(matches!(ended, Ok(None)), "capped at {cap}: expected the clean end");
	}
}

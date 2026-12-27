//! Frames read across groups in order, within the ranges asked for.

use super::*;

/// A read that found nothing parks again at once until something it parked on fires,
/// but parks anew for another task, which the next group then wakes instead.
#[test]
fn an_idle_read_parks_for_the_task_polling_it() {
	for ordered in [false, true] {
		let producer = track_producer("test", Info::default());
		let first = framed(&producer, 0, 1);
		first.finish().unwrap();
		let mut reader = producer.subscribe(replay());
		let mut read = |waiter: &kio::Waiter| match ordered {
			true => reader.poll_group(true, waiter),
			false => reader.poll_group(false, waiter),
		};
		let (flag, waiter) = Flag::waiter();
		assert!(matches!(read(&waiter), Poll::Ready(Ok(Some(_)))));
		assert!(read(&waiter).is_pending());
		assert!(read(&waiter).is_pending(), "nothing fired, so it parks again");
		assert!(!flag.take());

		let (other, moved) = Flag::waiter();
		assert!(read(&moved).is_pending());
		let next = framed(&producer, 1, 1);
		next.finish().unwrap();
		assert!(other.take(), "the next group wakes the task that polled last");
		assert!(matches!(read(&moved), Poll::Ready(Ok(Some(_)))));
	}
}

/// An ordered frame read returns every frame of every group in order, passes empty groups, and
/// ends with the track.
#[test]
fn ordered_frames_read_across_groups() {
	let producer = track_producer("test", None);
	let mut ordered = producer.subscribe(replay()).ordered();
	framed(&producer, 0, 3).finish().unwrap();
	framed(&producer, 1, 0).finish().unwrap();
	framed(&producer, 2, 1).finish().unwrap();
	framed(&producer, 5, 2).finish().unwrap();
	assert_eq!(
		frames(&mut ordered),
		["0.0", "0.1", "0.2", "2.0", "5.0", "5.1", "pending"]
	);
	let _finished = producer.finish().unwrap();
	assert_eq!(frames(&mut ordered), ["end"]);
	assert_eq!(frames(&mut ordered), ["end"]);
}

/// A group ending early mid-read, whatever ended it, is read up to there and passed over for the
/// next one, where a read of the group itself fails.
#[test]
fn ordered_frames_pass_a_group_that_ends_early() {
	#[derive(Clone, Copy, Debug)]
	enum End {
		Superseded,
		Evicted,
		Aborted,
	}
	for end in [End::Superseded, End::Evicted, End::Aborted] {
		let producer = track_producer("test", None);
		// Only the budget of a default subscription gives up on a group as soon as it is superseded.
		let subscription = match end {
			End::Superseded => Subscription::default(),
			End::Evicted | End::Aborted => replay(),
		};
		let mut ordered = producer.subscribe(subscription.clone()).ordered();
		let mut strict = producer.subscribe(subscription).ordered();
		let noop = kio::Waiter::noop();

		let mut open = framed(&producer, 0, 1);
		let Poll::Ready(Ok(Some(mut group))) = strict.poll_next_group(&noop) else {
			panic!("{end:?}: no group");
		};
		assert!(matches!(group.poll_read_frame(&noop), Poll::Ready(Ok(Some(_)))));
		assert_eq!(frames(&mut ordered), ["0.0", "pending"], "{end:?}");

		let (flag, waiter) = Flag::waiter();
		assert!(ordered.poll_read_frame(&waiter).is_pending());
		match end {
			End::Superseded => {}
			// Unread, so the eviction loses it.
			End::Evicted => {
				open.write_frame(Frame::new(crate::Timestamp::unscaled(0), &b"x"[..]))
					.unwrap();
				producer.evict(0);
			}
			End::Aborted => open.abort(),
		}
		framed(&producer, 1, 2).finish().unwrap();
		assert!(flag.take(), "{end:?}: the parked read never woke");

		let error = match group.poll_read_frame(&noop) {
			Poll::Ready(Err(Error::Stream(error))) => error,
			read => panic!("{end:?}: {read:?}"),
		};
		let expected = match end {
			End::Superseded => StreamError::Old,
			End::Evicted => StreamError::Evicted,
			End::Aborted => StreamError::Cancel,
		};
		assert_eq!(error, expected, "{end:?}");
		assert_eq!(frames(&mut ordered), ["1.0", "1.1", "pending"], "{end:?}");
	}
}

/// An aborted track fails the open group being read, but the groups it finished above that one
/// still go out before its error.
#[test]
fn ordered_frames_drain_finished_groups_before_an_abort() {
	let producer = track_producer("test", None);
	let mut ordered = producer.subscribe(replay()).ordered();
	let _open = framed(&producer, 0, 1);
	assert_eq!(frames(&mut ordered), ["0.0", "pending"]);
	framed(&producer, 1, 2).finish().unwrap();
	assert_eq!(frames(&mut ordered), ["pending"], "group 0 is still within the budget");
	let error = Error::Stream(StreamError::Internal);
	let expected = format!("error ({error})");
	producer.abort(error).unwrap();
	assert_eq!(frames(&mut ordered), ["1.0", "1.1", expected.as_str()]);
	assert_eq!(frames(&mut ordered), [expected]);
}

/// A dropped read keeps its place in the group, and taking a group abandons what is left of the
/// one being read, so frames never run backwards.
#[test]
fn ordered_frames_share_the_group_cursor() {
	let producer = track_producer("test", None);
	let mut ordered = producer.subscribe(replay()).ordered();
	let mut open = framed(&producer, 0, 1);
	assert_eq!(frames(&mut ordered), ["0.0", "pending"]);
	open.write_frame(Frame::new(crate::Timestamp::unscaled(0), &b"x"[..]))
		.unwrap();
	assert_eq!(
		frames(&mut ordered),
		["0.1", "pending"],
		"the group is kept across polls"
	);

	framed(&producer, 1, 1).finish().unwrap();
	framed(&producer, 2, 1).finish().unwrap();
	let taken = ordered.poll_next_group(&kio::Waiter::noop());
	assert!(matches!(taken, Poll::Ready(Ok(Some(group))) if group.start == 1));
	open.write_frame(Frame::new(crate::Timestamp::unscaled(0), &b"x"[..]))
		.unwrap();
	assert_eq!(frames(&mut ordered), ["2.0", "pending"]);
}

/// A range starting and ending inside cached groups reads only the frames it covers,
/// in arrival and key order alike, however wide another subscriber made the
/// aggregate.
#[test]
fn a_range_reads_only_its_groups() {
	let producer = track_producer("test", None);
	let _groups: Vec<_> = (3..8).map(|key| framed(&producer, key, 8).finish().unwrap()).collect();
	let _wide = producer.subscribe(replay());
	let range = Range {
		start: crate::track::Start::Time(4),
		end: Some(5),
		..Default::default()
	};
	let bounded = || producer.subscribe(replay().with_ranges([range]));

	let want = vec![(4, (0..8).collect()), (5, (0..8).collect())];
	let mut arrival = bounded();
	let newest_first: Vec<_> = want.iter().rev().cloned().collect();
	assert_eq!(read_groups(|waiter| arrival.poll_recv_group(waiter)), newest_first);
	let mut ordered = bounded().ordered();
	assert_eq!(read_groups(|waiter| ordered.poll_next_group(waiter)), want);
}

/// An ended ordered read answers its end again until a [`Control`], which leaves the read
/// itself alone, widens its ranges.
#[test]
fn an_ended_ordered_read_reopens_when_a_control_widens_it() {
	let producer = track_producer("test", Info::timed());
	for key in 0..3 {
		write_group(&producer, key);
	}
	let mut ordered = producer.subscribe(replay().with_range(0..1)).ordered();
	let control = ordered.control();
	let noop = kio::Waiter::noop();
	assert!(matches!(ordered.poll_next_group(&noop), Poll::Ready(Ok(Some(group))) if group.start == 0));
	for _ in 0..2 {
		assert!(matches!(ordered.poll_next_group(&noop), Poll::Ready(Ok(None))));
	}
	control.update(replay().with_range(0..3)).unwrap();
	for key in 1..3 {
		assert!(matches!(ordered.poll_next_group(&noop), Poll::Ready(Ok(Some(group))) if group.start == key));
	}
	assert!(matches!(ordered.poll_next_group(&noop), Poll::Ready(Ok(None))));
}

/// An ordered read of a received copy never passes a key below a group landing past its
/// range: the feed may still land it, so the read waits and hands it out once it does.
#[cfg(feature = "async")]
#[test]
fn an_ordered_read_of_a_received_copy_waits_below_a_later_group() {
	let producer = received_producer(None);
	let mut ordered = producer.subscribe(replay().with_range(0..1)).ordered();
	let _past = framed(&producer, 1, 1).finish().unwrap();
	let noop = kio::Waiter::noop();
	assert!(ordered.poll_next_group(&noop).is_pending(), "the feed may still land 0");
	let _below = framed(&producer, 0, 1).finish().unwrap();
	assert!(matches!(ordered.poll_next_group(&noop), Poll::Ready(Ok(Some(group))) if group.start == 0));
	assert!(matches!(ordered.poll_next_group(&noop), Poll::Ready(Ok(None))));
}

/// A drop outside a reader's ranges is reported once a group arriving places a time start
/// below it, widening its range over the drop, as a scan of the whole window would.
#[test]
fn a_range_widened_by_a_group_reports_an_earlier_drop() {
	let producer = track_producer("test", Info::default());
	// The range at 0 keeps the floor where it is, so only the window moves.
	let at = |time| Range {
		start: crate::track::Start::Time(time),
		end: Some(time),
		..Default::default()
	};
	let mut reader = producer.subscribe(replay().with_ranges([at(0), at(8)]));
	let waiter = kio::Waiter::noop();
	assert!(reader.poll_drop(&waiter).is_pending());
	producer.drop_groups(5..6);
	assert!(reader.poll_drop(&waiter).is_pending(), "outside the range");
	let _group = producer.create_empty(group::Info { start: 3 }).unwrap();
	assert_eq!(
		reader.poll_drop(&waiter),
		Poll::Ready((5..6, Hole::Drop)),
		"the group containing time 8 starts at 3"
	);
}

/// A group missing its head is never served short: with no [`Requests`] handler to
/// fetch the head, reading it is [`Error::Lagged`], which a route copy recovers.
#[test]
fn a_group_missing_its_head_lags() {
	let producer = track_producer("test", Info::default());
	let mut headless = producer.create_empty(group::Info { start: 4 }).unwrap();
	headless.start_at(2).unwrap();
	for _ in 0..3 {
		headless
			.write_frame(Frame::new(crate::Timestamp::unscaled(headless.start), &b"x"[..]))
			.unwrap();
	}
	headless.finish().unwrap();

	let noop = kio::Waiter::noop();
	let mut sub = producer.subscribe(replay().with_ranges([Range::from(Start::Time(4))]));
	let Poll::Ready(Ok(Some(mut group))) = sub.poll_recv_group(&noop) else {
		panic!("no group");
	};
	assert_eq!(group.index(), 0);
	assert!(matches!(group.poll_read_frame(&noop), Poll::Ready(Err(Error::Lagged))));
}

/// Any reader of a group missing its head, not only a wire publisher, fetches the head
/// through the track's [`Requests`] handlers and reads the group whole.
#[test]
fn a_group_missing_its_head_fetches_it() {
	let producer = track_producer("test", Info::default());
	let requests = producer.requests();
	let mut headless = producer.create_empty(group::Info { start: 4 }).unwrap();
	headless.start_at(2).unwrap();
	headless
		.write_frame(Frame::new(crate::Timestamp::unscaled(headless.start), &b"tail"[..]))
		.unwrap();
	headless.finish().unwrap();

	let noop = kio::Waiter::noop();
	let mut sub = producer.subscribe(replay().with_ranges([Range::from(Start::Time(4))]));
	let Poll::Ready(Ok(Some(mut group))) = sub.poll_recv_group(&noop) else {
		panic!("no group");
	};
	assert!(group.poll_read_frame(&noop).is_pending(), "waits on the fetch");

	let Poll::Ready(Ok(fill)) = requests.poll_requested_fill_group(&noop) else {
		panic!("no fill asked");
	};
	assert_eq!((fill.key(), fill.frame_start()), (4, 0), "asks for the head");
	let mut whole = fill.accept(Info::default()).unwrap().unwrap();
	for payload in [&b"head0"[..], b"head1", b"tail"] {
		whole
			.write_frame(Frame::new(crate::Timestamp::unscaled(4), payload))
			.unwrap();
	}
	whole.finish().unwrap();

	for want in [&b"head0"[..], b"head1", b"tail"] {
		let Poll::Ready(Ok(Some(frame))) = group.poll_read_frame(&noop) else {
			panic!("no frame {want:?}");
		};
		assert_eq!(frame.payload.as_ref(), want);
	}
}

/// The floor a reader waiting on each group starts at is the higher of its ranges' and
/// its local one, so it never waits on a group the local floor withholds.
#[test]
fn floor_honors_with_range() {
	let producer = track_producer("test", Info::default());
	let _groups: Vec<_> = (0..6).map(|key| framed(&producer, key, 2)).collect();

	let reader = producer.subscribe(replay().with_range(2..));
	assert_eq!((reader.floor(), reader.next_in_range(0)), (Some(2), Some(2)));
	let reader = reader.with_range(4..);
	assert_eq!((reader.floor(), reader.next_in_range(0)), (Some(4), Some(4)));
	assert_eq!(reader.next_in_range(5), Some(5));

	// Below the ranges' floor, the ranges still decide.
	let reader = producer.subscribe(replay().with_range(3..)).with_range(1..);
	assert_eq!((reader.floor(), reader.next_in_range(0)), (Some(3), Some(3)));

	// A floor reaching back to the oldest group stays unknown.
	let reader = producer
		.subscribe(Subscription::default().with_ranges([Range::ALL]))
		.with_range(4..);
	assert_eq!(reader.floor(), None);
}

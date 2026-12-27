//! Heads fetched below a live copy, and which copy settles a group's end.

use super::*;

/// A final drop ends a group still arriving, but leaves one that finished here to every
/// reader, as a group arriving after its drop replaces it.
#[test]
fn a_final_drop_leaves_a_finished_group() {
	let producer = track_producer("test", Info::default());
	producer
		.create_empty(group::Info { start: 0 })
		.unwrap()
		.finish()
		.unwrap();
	let open = producer.create_empty(group::Info { start: 1 }).unwrap();
	producer.drop_groups(0..2);

	let drops: Vec<_> = producer
		.state
		.read()
		.data
		.drops
		.map
		.iter()
		.map(|(run, _)| run.clone())
		.collect();
	assert_eq!(drops, vec![1..2]);
	assert!(open.handle().is_aborted(), "the group still arriving ends");
	let mut consumer = producer.subscribe(Subscription::default().with_ranges([Range::ALL]));
	assert_eq!(consumer.assert_group().start, 0);
}

/// A drop leaves a group a fetched head serves whole, whatever its live copy is doing: a
/// final drop still ends a live copy still arriving, and the head serves in its place.
#[kio::test]
#[cfg(feature = "async")]
async fn a_drop_leaves_a_group_a_fetched_head_serves() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let consumer = producer.consume();
	let mut lives = Vec::new();
	for key in 0..2 {
		let mut live = producer.create_empty(group::Info { start: key }).unwrap();
		live.start_at(1).unwrap();
		live.write_frame(Frame::new(live.key_time(), bytes::Bytes::from_static(b"delta")))
			.unwrap();
		let fetch = consumer.fetch_group(key, None);
		let request = dynamic.requested_fill_group().await.unwrap();
		let mut head = request.accept(Info::timed()).unwrap().expect("a fresh group");
		for payload in [&b"snapshot"[..], b"delta"] {
			head.write_frame(Frame::new(head.key_time(), bytes::Bytes::from_static(payload)))
				.unwrap();
		}
		head.finish().unwrap();
		fetch.await.unwrap();
		lives.push(live);
	}
	lives
		.pop()
		.unwrap()
		.handle()
		.abort(Error::Stream(StreamError::Cancel))
		.unwrap();

	producer.drop_groups(0..1);
	producer.give_up(1..2, Hole::stale(Duration::from_millis(500)));

	assert!(producer.state.read().data.drops.map.iter().next().is_none());
	assert!(lives[0].handle().is_aborted(), "the live copy still arriving ends");
	let mut sub = producer.subscribe(Subscription::default().with_ranges([Range::ALL]));
	assert!(sub.poll_drop(&kio::Waiter::noop()).is_pending());
	for key in [1, 0] {
		assert_eq!(sub.assert_group().start, key);
	}
}

/// A group given up for now leaves no verdict, however it was: its writer aborted or
/// dropped, or the upstream subscription feeding the copy dropped it for itself alone, as
/// a reset that lost the GROUP header (`TOO_FAR_BEHIND`, `EVICTED`, `CANCEL`) is named. A
/// reader still owed it asks the track's requests again, and is served what they answer.
#[kio::test]
#[cfg(feature = "async")]
async fn a_group_given_up_for_now_is_asked_again() {
	for how in ["abort", "drop", "received"] {
		let producer = track_producer("test", Info::timed());
		let dynamic = producer.requests();
		let mut live = producer.create_empty(group::Info { start: 0 }).unwrap();
		live.write_frame(Frame::new(live.key_time(), bytes::Bytes::from_static(b"a")))
			.unwrap();
		let held = match how {
			"abort" => {
				live.abort();
				None
			}
			"drop" => {
				drop(live);
				None
			}
			_ => {
				producer.drop_received(0..1, vec![live.handle()]);
				Some(live)
			}
		};
		assert!(held.is_none_or(|live| live.handle().is_aborted()), "{how}");
		assert!(
			producer.state.read().data.drops.map.iter().next().is_none(),
			"{how}: no tombstone"
		);

		let mut sub = producer.subscribe(Subscription::default().with_ranges([Range::ALL]));
		assert!(
			kio::wait(|waiter| sub.poll_recv_group(waiter)).now_or_never().is_none(),
			"{how}: the reader waits on its ask"
		);
		let request = dynamic
			.requested_fill_group()
			.now_or_never()
			.unwrap_or_else(|| panic!("{how}: asked again"))
			.unwrap();
		write_filled(request.accept(Info::timed()), 0);
		assert_eq!(sub.assert_group().start, 0, "{how}");
	}
}

/// A live group 0 fed from frame 1, plus a fetched head still arriving that serves it
/// whole.
#[cfg(feature = "async")]
async fn arriving_head(producer: &Producer) -> (group::Producer, group::Producer) {
	let dynamic = producer.requests();
	let consumer = producer.consume();
	let mut live = producer.create_empty(group::Info { start: 0 }).unwrap();
	live.start_at(1).unwrap();
	live.write_frame(Frame::new(live.key_time(), bytes::Bytes::from_static(b"delta")))
		.unwrap();
	let _fetch = consumer.fetch_group(0, None);
	let request = dynamic.requested_fill_group().await.unwrap();
	let mut head = request.accept(Info::timed()).unwrap().expect("a fresh group");
	head.write_frame(Frame::new(head.key_time(), bytes::Bytes::from_static(b"snapshot")))
		.unwrap();
	(live, head)
}

#[kio::test]
#[cfg(feature = "async")]
async fn a_received_drop_ends_its_live_writer_while_a_fetched_head_serves() {
	let producer = track_producer("test", Info::timed());
	let (live, head) = arriving_head(&producer).await;

	producer.drop_received(0..1, vec![live.handle()]);
	assert!(live.handle().is_aborted());
	assert!(!head.handle().is_aborted());
	head.finish().unwrap();
	assert_eq!(producer.subscribe(None).assert_group().start, 0);
}

/// A live copy that finished wins over a final drop for good, even while a fetched head
/// still fills, and even once both copies are gone.
#[kio::test]
#[cfg(feature = "async")]
async fn a_finished_live_copy_wins_over_a_final_drop_a_head_waits_on() {
	let producer = track_producer("test", Info::timed());
	let (live, head) = arriving_head(&producer).await;
	let live = live.finish().unwrap();

	producer.drop_groups(0..1);
	head.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
	live.handle().abort(Error::Stream(StreamError::Evicted)).unwrap();
	let state = producer.state.read();
	assert!(state.data.drops.map.iter().next().is_none());
	assert!(state.given_up(0).is_none());
}

/// A fetched head that finishes after a final drop of its group wins over the drop, even
/// once it is later freed: no drop is ever recorded beside it.
#[kio::test]
#[cfg(feature = "async")]
async fn a_head_that_finishes_wins_over_a_final_drop() {
	let producer = track_producer("test", Info::timed());
	let (_live, mut head) = arriving_head(&producer).await;

	producer.drop_groups(0..1);
	head.write_frame(Frame::new(head.key_time(), bytes::Bytes::from_static(b"delta")))
		.unwrap();
	let head = head.finish().unwrap();
	{
		let state = producer.state.read();
		assert!(state.data.drops.map.iter().next().is_none());
		assert!(state.given_up(0).is_none());
	}
	let mut sub = producer.subscribe(None);
	assert!(sub.poll_drop(&kio::Waiter::noop()).is_pending());
	assert_eq!(sub.assert_group().start, 0);

	head.handle().abort(Error::Stream(StreamError::Evicted)).unwrap();
	assert!(
		producer.state.read().given_up(0).is_none(),
		"a freed head was still whole"
	);
}

/// A fetch for the head of a live group the feed started partway into keeps that group
/// in arrival order: subscribers get the fetched copy while it lasts, and the live
/// group again once the fetch is gone.
#[kio::test]
#[cfg(feature = "async")]
async fn fetch_fills_the_head_of_a_live_group() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let consumer = producer.consume();

	let mut live = producer.create_empty(group::Info { start: 0 }).unwrap();
	live.start_at(1).unwrap();
	live.write_frame(Frame::new(live.key_time(), bytes::Bytes::from_static(b"delta")))
		.unwrap();

	let fetch = consumer.fetch_group(0, None);
	let request = dynamic.requested_fill_group().await.unwrap();
	let mut head = request.accept(Info::timed()).unwrap().expect("a fresh group");
	for payload in [&b"snapshot"[..], b"delta"] {
		head.write_frame(Frame::new(head.key_time(), bytes::Bytes::from_static(payload)))
			.unwrap();
	}
	assert_eq!(fetch.await.unwrap().index(), 0);

	// Arrival order hands out the fetched copy, from its first frame.
	let mut sub = producer.subscribe(None);
	let mut group = sub.recv_group().now_or_never().unwrap().unwrap().unwrap();
	assert_eq!(
		group.read_frame().await.unwrap().unwrap().payload,
		bytes::Bytes::from_static(b"snapshot")
	);

	// An abandoned fetch leaves the live group in its slot, still written by the feed.
	head.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
	live.write_frame(Frame::new(live.key_time(), bytes::Bytes::from_static(b"delta2")))
		.unwrap();
	let mut sub = producer.subscribe(None);
	let group = sub.recv_group().now_or_never().unwrap().unwrap().unwrap();
	// Positioning at the start clamps up to the live group's first frame.
	let mut group = group.with_range(0..);
	assert_eq!(group.index(), 1);
	assert_eq!(
		group.read_frame().await.unwrap().unwrap().payload,
		bytes::Bytes::from_static(b"delta")
	);
}

/// A bounded read of a live group the feed started partway into asks its head as a fill,
/// and reads the filled copy from its first frame rather than lagging.
#[kio::test]
#[cfg(feature = "async")]
async fn a_bounded_read_fills_the_head_of_a_live_group() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();

	let mut live = producer.create_empty(group::Info { start: 0 }).unwrap();
	live.start_at(1).unwrap();
	live.write_frame(Frame::new(live.key_time(), bytes::Bytes::from_static(b"delta")))
		.unwrap();
	live.finish().unwrap();

	let mut sub = producer.subscribe(replay().with_range(0..1));
	let reading = kio::clock::sim::spawn(async move {
		let mut group = sub.recv_group().await.unwrap().expect("the group");
		let mut frames = Vec::new();
		while let Some(frame) = group.read_frame().await.unwrap() {
			frames.push(frame.payload);
		}
		(frames, sub.recv_group().await.unwrap().is_none())
	});
	let request = kio::clock::timeout(std::time::Duration::from_secs(1), dynamic.requested_fill_group())
		.await
		.expect("the head is asked")
		.unwrap();
	assert_eq!(request.frame_start(), 0);
	let mut head = request.accept(Info::timed()).unwrap().expect("a fresh group");
	for payload in [&b"snapshot"[..], b"delta"] {
		head.write_frame(Frame::new(head.key_time(), bytes::Bytes::from_static(payload)))
			.unwrap();
	}
	head.finish().unwrap();
	let (frames, ended) = reading.await.unwrap();
	assert_eq!(frames, [&b"snapshot"[..], b"delta"]);
	assert!(ended, "the read ends with its range");
}

/// A head fill is judged against the reader's window, as the cursor judges a cached
/// group: a newer group outside the window leaves it fresh, even with no max delay.
#[kio::test]
#[cfg(feature = "async")]
async fn a_head_fill_is_judged_against_the_reader_window() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();

	let mut live = producer.create_empty(group::Info { start: 0 }).unwrap();
	live.start_at(1).unwrap();
	live.write_frame(Frame::new(live.key_time(), bytes::Bytes::from_static(b"delta")))
		.unwrap();
	live.finish().unwrap();
	let mut newer = producer.create_empty(group::Info { start: 1 }).unwrap();
	newer
		.write_frame(Frame::new(
			Timestamp::from_secs(1).unwrap(),
			bytes::Bytes::from_static(b"x"),
		))
		.unwrap();
	newer.finish().unwrap();

	let mut sub = producer.subscribe(Subscription::default().with_range(0..1));
	let reading = kio::clock::sim::spawn(async move {
		let group = sub.recv_group().await.unwrap().map(|group| group.start);
		(group, sub.recv_group().await.unwrap().is_none())
	});
	let request = kio::clock::timeout(std::time::Duration::from_secs(1), dynamic.requested_fill_group())
		.await
		.expect("the head is asked")
		.unwrap();
	let mut head = request.accept(Info::timed()).unwrap().expect("a fresh group");
	for payload in [&b"snapshot"[..], b"delta"] {
		head.write_frame(Frame::new(head.key_time(), bytes::Bytes::from_static(payload)))
			.unwrap();
	}
	head.finish().unwrap();
	assert_eq!(reading.await.unwrap(), (Some(0), true));
}

/// A head an ordered read still asks goes stale once the budget passes it, as on an arrival
/// read: only the clock gives it up, so the read wakes for that rather than waiting on a fill
/// that may never answer.
#[test]
#[cfg(feature = "async")]
fn an_ordered_read_gives_up_a_head_still_asked_past_its_budget() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();

	let mut live = producer.create_empty(group::Info { start: 0 }).unwrap();
	live.start_at(1).unwrap();
	live.write_frame(Frame::new(live.key_time(), bytes::Bytes::from_static(b"delta")))
		.unwrap();
	live.finish().unwrap();
	let mut newer = producer.create_empty(group::Info { start: 1 }).unwrap();
	newer
		.write_frame(Frame::new(
			Timestamp::from_millis(1).unwrap(),
			bytes::Bytes::from_static(b"x"),
		))
		.unwrap();
	newer.finish().unwrap();

	let mut ordered = producer.subscribe(within(Duration::from_millis(100), 1)).ordered();
	let (flag, waiter) = Flag::waiter();
	assert!(ordered.poll_next_group(&waiter).is_pending(), "the head is still asked");
	let request = dynamic.requested_fill_group().now_or_never().unwrap().unwrap();
	assert_eq!(request.key(), 0);
	flag.take();

	elapse(&producer, Duration::from_millis(200));
	assert!(flag.take(), "the budget giving up the head wakes the read");
	assert!(matches!(ordered.poll_next_group(&waiter), Poll::Ready(Ok(Some(group))) if group.start == 1));
	drop(request);
}

/// A bounded ordered read whose last group lacks its head ends once the budget gives that
/// head up, as an arrival read does, rather than wait on a fill that may never answer. Only a
/// group above the head ages it, here past the reader's end, where the track's max age alone
/// sees it.
#[test]
#[cfg(feature = "async")]
fn a_bounded_ordered_read_ends_past_its_last_head_gone_stale() {
	for finished in [false, true] {
		let producer = track_producer("test", Info::timed().with_max_age(Duration::from_millis(100)));
		let dynamic = producer.requests();

		let mut first = producer.create_empty(group::Info { start: 0 }).unwrap();
		first
			.write_frame(Frame::new(first.key_time(), bytes::Bytes::from_static(b"x")))
			.unwrap();
		first.finish().unwrap();
		let mut live = producer.create_empty(group::Info { start: 1 }).unwrap();
		live.start_at(1).unwrap();
		live.write_frame(Frame::new(
			Timestamp::from_millis(1).unwrap(),
			bytes::Bytes::from_static(b"delta"),
		))
		.unwrap();
		live.finish_at(2).unwrap();
		// Only the publisher max age sees the successor beyond the reader's end.
		write_group(&producer, 2);
		if finished {
			producer.finish_shared().unwrap();
		}

		let mut ordered = producer.subscribe(within(Duration::from_millis(100), 1)).ordered();
		let (flag, waiter) = Flag::waiter();
		assert!(matches!(ordered.poll_next_group(&waiter), Poll::Ready(Ok(Some(group))) if group.start == 0));
		assert!(ordered.poll_next_group(&waiter).is_pending(), "the head is still asked");
		let request = dynamic.requested_fill_group().now_or_never().unwrap().unwrap();
		assert_eq!(request.key(), 1);
		flag.take();

		elapse(&producer, Duration::from_millis(200));
		assert!(
			flag.take(),
			"the budget giving up the head wakes the read, finished {finished}"
		);
		assert!(
			matches!(ordered.poll_next_group(&waiter), Poll::Ready(Ok(None))),
			"finished {finished}"
		);
		drop(request);
	}
}

/// The newest group has no successor, so neither clock gives up its missing head: a bounded
/// ordered read whose last group is the newest and lacks its head waits for the fill, or for
/// the track to close, however long either takes.
#[test]
#[cfg(feature = "async")]
fn a_bounded_ordered_read_waits_on_the_newest_head() {
	for filled in [true, false] {
		let producer = track_producer("test", Info::timed().with_max_age(Duration::from_millis(100)));
		let dynamic = producer.requests();

		let mut first = producer.create_empty(group::Info { start: 0 }).unwrap();
		first
			.write_frame(Frame::new(first.key_time(), bytes::Bytes::from_static(b"x")))
			.unwrap();
		first.finish().unwrap();
		let mut live = producer.create_empty(group::Info { start: 1 }).unwrap();
		live.start_at(1).unwrap();
		live.write_frame(Frame::new(
			Timestamp::from_millis(1).unwrap(),
			bytes::Bytes::from_static(b"delta"),
		))
		.unwrap();
		live.finish_at(2).unwrap();
		producer.finish_shared().unwrap();

		let mut ordered = producer.subscribe(within(Duration::from_millis(100), 1)).ordered();
		let (flag, waiter) = Flag::waiter();
		assert!(matches!(ordered.poll_next_group(&waiter), Poll::Ready(Ok(Some(group))) if group.start == 0));
		assert!(ordered.poll_next_group(&waiter).is_pending(), "the head is still asked");
		let request = dynamic.requested_fill_group().now_or_never().unwrap().unwrap();
		assert_eq!(request.key(), 1);

		elapse(&producer, Duration::from_millis(200));
		assert!(
			ordered.poll_next_group(&waiter).is_pending(),
			"nothing ages the newest head, filled {filled}"
		);
		flag.take();
		if filled {
			let mut head = request.accept(Info::timed()).unwrap().expect("a fresh group");
			for payload in [&b"snapshot"[..], b"delta"] {
				head.write_frame(Frame::new(head.key_time(), bytes::Bytes::from_static(payload)))
					.unwrap();
			}
			head.finish().unwrap();
			assert!(flag.take(), "the fill wakes the read");
			assert!(matches!(ordered.poll_next_group(&waiter), Poll::Ready(Ok(Some(group))) if group.start == 1));
		} else {
			drop(producer);
			assert!(flag.take(), "the close wakes the read");
			let next = ordered.poll_next_group(&waiter);
			assert!(
				matches!(next, Poll::Ready(Ok(None))),
				"{:?}",
				next.map(|next| next.map(|group| group.map(|group| group.start)))
			);
			drop(request);
		}
	}
}

/// A head still asked when a newer group in the reader's window supersedes it is
/// written off, so the bounded read ends without waiting on the fill, whether or not the
/// cache still holds the headless copy.
#[kio::test]
#[cfg(feature = "async")]
async fn a_head_still_asked_goes_stale_within_the_window() {
	for evict in [false, true] {
		let producer = track_producer("test", Info::timed());
		let dynamic = producer.requests();

		let mut live = producer.create_empty(group::Info { start: 0 }).unwrap();
		live.start_at(1).unwrap();
		live.write_frame(Frame::new(live.key_time(), bytes::Bytes::from_static(b"delta")))
			.unwrap();
		live.finish().unwrap();

		let mut sub = producer.subscribe(superseding(1));
		assert!(sub.recv_group().now_or_never().is_none(), "the head is still asked");
		let request = dynamic.requested_fill_group().now_or_never().unwrap().unwrap();
		assert_eq!(request.key(), 0);

		let mut newer = producer.create_empty(group::Info { start: 1 }).unwrap();
		newer
			.write_frame(Frame::new(
				Timestamp::from_millis(1).unwrap(),
				bytes::Bytes::from_static(b"x"),
			))
			.unwrap();
		newer.finish().unwrap();
		if evict {
			producer.modify().unwrap().evict_group(0, group::Abort::Evicted);
		}
		let group = kio::clock::timeout(std::time::Duration::from_secs(1), sub.recv_group())
			.await
			.expect("group 1 timed out")
			.unwrap()
			.expect("group 1");
		assert_eq!(group.start, 1, "evict={evict}");
		let end = kio::clock::timeout(std::time::Duration::from_secs(1), sub.recv_group())
			.await
			.unwrap_or_else(|_| panic!("evict={evict}: the read never ended"))
			.unwrap();
		assert!(end.is_none(), "evict={evict}: the read ends with group 0 written off");
		drop(request);
	}
}

/// Answered heads go out in the subscription's order, as owed and filled groups do.
#[kio::test]
#[cfg(feature = "async")]
async fn answered_heads_go_out_in_the_subscription_order() {
	for (order, expected) in [(Order::Ascending, [0, 1]), (Order::Descending, [1, 0])] {
		let producer = track_producer("test", None);
		let dynamic = producer.requests();
		for key in 0..2 {
			let mut live = producer.create_empty(group::Info { start: key }).unwrap();
			live.start_at(1).unwrap();
			live.write_frame(Frame::new(
				crate::Timestamp::unscaled(live.start),
				bytes::Bytes::from_static(b"delta"),
			))
			.unwrap();
			live.finish().unwrap();
		}

		let mut sub = producer.subscribe(replay().ordered(order).with_range(0..2));
		assert!(
			sub.recv_group().now_or_never().is_none(),
			"{order:?}: the heads are asked"
		);
		let mut requests = Vec::new();
		while let Some(request) = dynamic.requested_fill_group().now_or_never() {
			requests.push(request.unwrap());
		}
		assert_eq!(requests.len(), 2, "{order:?}: both heads are asked");
		for request in requests {
			let mut head = request.accept(Info::default()).unwrap().expect("a fresh group");
			head.write_frame(Frame::new(
				crate::Timestamp::unscaled(head.start),
				bytes::Bytes::from_static(b"snapshot"),
			))
			.unwrap();
			head.finish().unwrap();
		}

		let mut got = Vec::new();
		for _ in 0..2 {
			let group = sub.recv_group().now_or_never().unwrap().unwrap().expect("a head");
			got.push(group.start);
		}
		assert_eq!(got, expected, "{order:?}");
		assert!(
			matches!(sub.recv_group().now_or_never(), Some(Ok(None))),
			"{order:?}: the read ends"
		);
	}
}

/// A head answered after the reader's ranges moved off its group is not handed out.
#[kio::test]
#[cfg(feature = "async")]
async fn a_head_answered_outside_the_ranges_is_not_handed_out() {
	let producer = track_producer("test", None);
	let dynamic = producer.requests();

	let mut live = producer.create_empty(group::Info { start: 0 }).unwrap();
	live.start_at(1).unwrap();
	live.write_frame(Frame::new(
		crate::Timestamp::unscaled(live.start),
		bytes::Bytes::from_static(b"delta"),
	))
	.unwrap();
	live.finish().unwrap();
	framed(&producer, 1, 1).finish().unwrap();

	let mut sub = producer.subscribe(replay().with_range(0..2));
	let group = sub.recv_group().now_or_never().unwrap().unwrap().unwrap();
	assert_eq!(group.start, 1);
	assert!(sub.recv_group().now_or_never().is_none(), "group 0 waits on its head");
	let request = dynamic.requested_fill_group().now_or_never().unwrap().unwrap();
	assert_eq!(request.key(), 0);

	sub.update(replay().with_range(1..2)).unwrap();
	let mut head = request.accept(Info::default()).unwrap().expect("a fresh group");
	head.write_frame(Frame::new(
		crate::Timestamp::unscaled(head.start),
		bytes::Bytes::from_static(b"snapshot"),
	))
	.unwrap();
	head.finish().unwrap();
	assert!(
		matches!(sub.recv_group().now_or_never(), Some(Ok(None))),
		"the narrowed read ends without group 0"
	);
}

/// An ordered bounded read whose head no fill serves gives that group up and reads on,
/// rather than handing it out to lag.
#[kio::test]
#[cfg(feature = "async")]
async fn a_bounded_read_gives_up_a_group_whose_head_is_refused() {
	let producer = track_producer("test", None);
	let dynamic = producer.requests();

	let mut live = producer.create_empty(group::Info { start: 0 }).unwrap();
	live.start_at(1).unwrap();
	live.write_frame(Frame::new(
		crate::Timestamp::unscaled(live.start),
		bytes::Bytes::from_static(b"delta"),
	))
	.unwrap();
	live.finish().unwrap();
	framed(&producer, 1, 1).finish().unwrap();

	let mut sub = producer.subscribe(replay().with_range(0..2)).ordered();
	let reading = kio::clock::sim::spawn(async move {
		let mut read = Vec::new();
		while let Some(item) = sub.next_item().await.unwrap() {
			read.push(match item {
				Item::Group(group) => format!("group {}", group.start),
				Item::Gap { range, .. } => format!("gap {range:?}"),
			});
		}
		read
	});
	let request = kio::clock::timeout(std::time::Duration::from_secs(1), dynamic.requested_fill_group())
		.await
		.expect("the head is asked")
		.unwrap();
	request.reject(Error::Stream(StreamError::NotFound));
	assert_eq!(reading.await.unwrap(), ["gap 0..1", "group 1"]);
}

/// A refused mid-group end caps none of its group's copies, even one that fit under it.
#[kio::test]
#[cfg(feature = "async")]
async fn a_refused_end_leaves_every_copy_uncapped() {
	let mut producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let consumer = producer.consume();

	// The live copy holds frames 0 and 1, the fetched head frames 0 to 2.
	let mut live = producer.create_empty(group::Info { start: 0 }).unwrap();
	live.start_at(1).unwrap();
	live.write_frame(Frame::new(live.key_time(), b"delta".as_slice()))
		.unwrap();
	let fetch = consumer.fetch_group(0, None);
	let mut head = dynamic
		.requested_fill_group()
		.await
		.unwrap()
		.accept(Info::timed())
		.unwrap()
		.expect("a fresh group");
	for index in 0..3 {
		let payload = if index == 0 {
			b"x".as_slice()
		} else {
			b"delta".as_slice()
		};
		head.write_frame(Frame::new(head.key_time(), payload)).unwrap();
	}
	fetch.await.unwrap();

	assert!(matches!(
		producer.finish_at(Position { group: 0, frame: 2 }),
		Err(Error::ProtocolViolation)
	));
	assert_eq!(producer.finished(), None);
	live.write_frame(Frame::new(live.key_time(), b"delta".as_slice()))
		.unwrap();
}

/// A live group with a fetched head: group 0, fed from frame 1, plus a two-frame head.
#[cfg(feature = "async")]
async fn live_group_with_head(producer: &Producer) -> (group::Producer, group::Finished) {
	let dynamic = producer.requests();
	let consumer = producer.consume();

	let mut live = producer.create_empty(group::Info { start: 0 }).unwrap();
	live.start_at(1).unwrap();
	live.write_frame(Frame::new(live.key_time(), bytes::Bytes::from_static(b"delta")))
		.unwrap();

	let fetch = consumer.fetch_group(0, None);
	let request = dynamic.requested_fill_group().await.unwrap();
	let mut head = request.accept(Info::timed()).unwrap().expect("a fresh group");
	for payload in [&b"snapshot"[..], b"delta"] {
		head.write_frame(Frame::new(head.key_time(), bytes::Bytes::from_static(payload)))
			.unwrap();
	}
	let head = head.finish().unwrap();
	assert_eq!(fetch.await.unwrap().index(), 0);
	(live, head)
}

/// A fetched head that finished its group whole bounds the group's span while the live
/// copy beside it is still open: no other group starts inside it.
#[kio::test]
#[cfg(feature = "async")]
async fn a_fetched_heads_end_bounds_the_span() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let consumer = producer.consume();

	let mut live = producer.create_empty(group::Info { start: 0 }).unwrap();
	live.start_at(1).unwrap();
	live.write_frame(Frame::new(live.key_time(), bytes::Bytes::from_static(b"delta")))
		.unwrap();
	let fetch = consumer.fetch_group(0, None);
	let request = dynamic.requested_fill_group().await.unwrap();
	let mut head = request.accept(Info::timed()).unwrap().expect("a fresh group");
	head.write_frame(Frame::new(head.key_time(), bytes::Bytes::from_static(b"snapshot")))
		.unwrap();
	let _head = head.finish_at(20).unwrap();
	assert_eq!(fetch.await.unwrap().index(), 0);

	let state = producer.state.read();
	assert_eq!(state.span_end(5), 20, "the head's end, though the live copy is open");
	assert_eq!(state.outside_spans(0..25), vec![0..1, 20..25]);
	// Before the group, whose drop tells the track.
	drop(state);
	drop(live);
}

/// A live group with a fetched head of group 0 still writing, and the track's end
/// declared past it. The live copy ended as `live` says: aborted with it, else finished.
#[cfg(feature = "async")]
async fn live_group_under_a_writing_head(live: Option<Error>) -> (Producer, group::Producer) {
	let mut producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let consumer = producer.consume();

	let mut group = producer.create_empty(group::Info { start: 0 }).unwrap();
	group.start_at(1).unwrap();
	group
		.write_frame(Frame::new(group.key_time(), bytes::Bytes::from_static(b"delta")))
		.unwrap();
	let _fetch = consumer.fetch_group(0, None);
	let mut head = dynamic
		.requested_fill_group()
		.await
		.unwrap()
		.accept(Info::timed())
		.unwrap()
		.expect("a fresh group");
	for payload in [&b"snapshot"[..], b"delta"] {
		head.write_frame(Frame::new(head.key_time(), bytes::Bytes::from_static(payload)))
			.unwrap();
	}

	match live {
		Some(err) => group.handle().abort(err).unwrap(),
		None => {
			group.finish().unwrap();
		}
	}
	producer.finish_at(Position::group(1)).unwrap();
	(producer, head)
}

/// The fetched head serving a group to its end settles the declared end once it finishes,
/// whether the live copy beside it was cut, evicted, or finished, and a later abort keeps
/// that clean end, whether `closed()` saw it first or only the abort did.
#[kio::test]
#[cfg(feature = "async")]
async fn a_fetched_head_settles_the_end_once_it_finishes() {
	use std::sync::atomic::{AtomicBool, Ordering};

	for live in [
		Some(Error::Stream(StreamError::Cancel)),
		Some(Error::Stream(StreamError::Evicted)),
		None,
	] {
		for polled in [false, true] {
			let (producer, head) = live_group_under_a_writing_head(live.clone()).await;
			let woken = Arc::new(AtomicBool::new(false));
			let waiter = kio::Waiter::new(futures_util::task::waker(Arc::new(FlagWake(woken.clone()))));
			if polled {
				assert!(
					producer.poll_closed(&waiter).is_pending(),
					"{live:?}: the head still writes"
				);
			}
			head.finish().unwrap();
			if polled {
				assert!(
					woken.load(Ordering::SeqCst),
					"{live:?}: the head finishing wakes the wait"
				);
				assert!(matches!(producer.poll_closed(&waiter), Poll::Ready(Ok(()))), "{live:?}");
			}

			producer.clone().abort(Error::Timeout).unwrap();
			let noop = kio::Waiter::noop();
			assert!(
				matches!(producer.poll_closed(&noop), Poll::Ready(Ok(()))),
				"{live:?} polled={polled}"
			);
			assert!(
				matches!(producer.consume().poll_complete(&noop), Poll::Ready(Ok(()))),
				"{live:?} polled={polled}"
			);
		}
	}
}

/// A fetched head aborting hands its group back to the live copy: a finished one settles
/// the end, while a cut one leaves nothing that delivered the group, so an abort still
/// cuts the track off.
#[kio::test]
#[cfg(feature = "async")]
async fn an_aborted_head_hands_the_end_back_to_the_live_copy() {
	use std::sync::atomic::{AtomicBool, Ordering};

	for (live, settles) in [(None, true), (Some(Error::Stream(StreamError::App(5))), false)] {
		let (producer, head) = live_group_under_a_writing_head(live.clone()).await;
		let woken = Arc::new(AtomicBool::new(false));
		let waiter = kio::Waiter::new(futures_util::task::waker(Arc::new(FlagWake(woken.clone()))));
		assert!(producer.poll_closed(&waiter).is_pending(), "{live:?}");

		head.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
		assert!(
			woken.load(Ordering::SeqCst),
			"{live:?}: the head aborting wakes the wait"
		);
		assert_eq!(producer.poll_closed(&waiter).is_ready(), settles, "{live:?}");
		producer.clone().abort(Error::Timeout).unwrap();
		let outcome = producer.poll_closed(&kio::Waiter::noop());
		match settles {
			true => assert!(matches!(outcome, Poll::Ready(Ok(()))), "{live:?}: {outcome:?}"),
			false => assert!(
				matches!(outcome, Poll::Ready(Err(Error::Timeout))),
				"{live:?}: {outcome:?}"
			),
		}
	}
}

/// A finished fetched head serves its group to the end, so the declared end settles while
/// the live copy beside it is still written, and that copy aborting later keeps it clean.
#[kio::test]
#[cfg(feature = "async")]
async fn a_finished_head_settles_the_end_over_an_open_live_copy() {
	let mut producer = track_producer("test", Info::timed());
	let consumer = producer.consume();
	let noop = kio::Waiter::noop();
	let (live, _head) = live_group_with_head(&producer).await;

	producer.finish_at(Position::group(1)).unwrap();
	assert!(matches!(producer.poll_closed(&noop), Poll::Ready(Ok(()))));

	live.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
	producer.clone().abort(Error::Timeout).unwrap();
	assert!(matches!(producer.poll_closed(&noop), Poll::Ready(Ok(()))));
	assert!(matches!(consumer.poll_complete(&noop), Poll::Ready(Ok(()))));
}

/// A fetch below the end that was cancelled, or failed, before the live feed delivered its
/// group holds nothing the feed promised, so the end settles at once rather than once the
/// expiry scan reclaims its slot, and a later abort keeps that clean end.
#[kio::test]
#[cfg(feature = "async")]
async fn an_aborted_fetch_below_the_end_does_not_hold_it() {
	use std::sync::atomic::{AtomicBool, Ordering};

	for (err, parked) in [
		(Error::Stream(StreamError::Cancel), false),
		(Error::Stream(StreamError::Cancel), true),
		(Error::Stream(StreamError::App(5)), true),
	] {
		let mut producer = track_producer("test", Info::timed());
		let dynamic = producer.requests();
		let consumer = producer.consume();
		let noop = kio::Waiter::noop();
		// The feed delivered group 1 and never group 0, which a fetch asks of the source.
		producer
			.create_empty(group::Info { start: 1 })
			.unwrap()
			.finish()
			.unwrap();

		let fetch = consumer.fetch_group(0, None);
		let mut fetched = dynamic
			.requested_fill_group()
			.await
			.unwrap()
			.accept(Info::timed())
			.unwrap()
			.expect("a fresh group");
		fetched
			.write_frame(Frame::new(fetched.key_time(), bytes::Bytes::from_static(b"backfill")))
			.unwrap();
		let woken = Arc::new(AtomicBool::new(false));
		let waiter = kio::Waiter::new(futures_util::task::waker(Arc::new(FlagWake(woken.clone()))));
		if parked {
			producer.finish_at(Position::group(2)).unwrap();
			assert!(
				producer.poll_closed(&waiter).is_pending(),
				"{err:?}: the fetch still writes"
			);
		}
		fetched.handle().abort(err.clone()).unwrap();
		drop(fetch);
		if parked {
			assert!(
				woken.load(Ordering::SeqCst),
				"{err:?}: the fetch failing wakes the wait"
			);
		} else {
			producer.finish_at(Position::group(2)).unwrap();
		}
		assert!(
			matches!(producer.poll_closed(&noop), Poll::Ready(Ok(()))),
			"{err:?} parked={parked}: the end settles"
		);
		producer.clone().abort(Error::Timeout).unwrap();
		assert!(matches!(producer.poll_closed(&noop), Poll::Ready(Ok(()))), "{err:?}");
		assert!(matches!(consumer.poll_complete(&noop), Poll::Ready(Ok(()))), "{err:?}");
	}
}

/// A fetched head still writing holds the largest stream open after the live copy
/// aborted and the track ended, so a later head frame is reported rather than lost.
#[kio::test]
#[cfg(feature = "async")]
async fn a_fetched_head_holds_the_largest_open() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let consumer = producer.consume();
	let mut reader = consumer.clone();
	let noop = kio::Waiter::noop();

	let mut live = producer.create_empty(group::Info { start: 0 }).unwrap();
	live.start_at(1).unwrap();
	live.write_frame(Frame::new(live.key_time(), bytes::Bytes::from_static(b"delta")))
		.unwrap();
	assert_eq!(
		reader.poll_largest(&noop),
		Poll::Ready(Some(Position { group: 0, frame: 1 }))
	);

	let _fetch = consumer.fetch_group(0, None);
	let request = dynamic.requested_fill_group().await.unwrap();
	let mut head = request.accept(Info::timed()).unwrap().expect("a fresh group");
	for payload in [&b"snapshot"[..], b"delta"] {
		head.write_frame(Frame::new(head.key_time(), bytes::Bytes::from_static(payload)))
			.unwrap();
	}

	live.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
	let _producer = producer.finish().unwrap();
	assert!(reader.poll_largest(&noop).is_pending(), "the head still writes");

	head.write_frame(Frame::new(head.key_time(), bytes::Bytes::from_static(b"more")))
		.unwrap();
	assert_eq!(
		reader.poll_largest(&noop),
		Poll::Ready(Some(Position { group: 0, frame: 2 }))
	);

	head.finish().unwrap();
	assert_eq!(reader.poll_largest(&noop), Poll::Ready(None));
}

#[kio::test]
#[cfg(feature = "async")]
async fn a_live_abort_does_not_remove_a_parked_fetched_head() {
	let producer = track_producer("test", Info::timed());
	let (live, _head) = live_group_with_head(&producer).await;
	let mut subscriber = producer.subscribe(replay());
	subscriber.set_range(..0);
	assert!(subscriber.poll_recv_group(&kio::Waiter::noop()).is_pending());
	live.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
	assert!(subscriber.poll_recv_group(&kio::Waiter::noop()).is_pending());
	subscriber.set_range(..);
	let mut group = subscriber.recv_group().await.unwrap().unwrap();
	assert_eq!(
		group.read_frame().await.unwrap().unwrap().payload,
		bytes::Bytes::from_static(b"snapshot")
	);
}

/// The live copy ending early (its subscription went away) leaves a fetched head
/// that still holds the whole group servable, instead of reclaiming the slot.
#[kio::test]
#[cfg(feature = "async")]
async fn aborted_live_group_keeps_its_fetched_head() {
	let producer = track_producer("test", Info::timed());
	let (live, _head) = live_group_with_head(&producer).await;

	live.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
	// The next group demotes 0 into the eviction order and runs an expiry scan.
	let _open = producer.create_empty(group::Info { start: 1 }).unwrap();

	let mut group = producer.consume().peek_group(0).expect("the head still serves group 0");
	assert_eq!(
		group.read_frame().await.unwrap().unwrap().payload,
		bytes::Bytes::from_static(b"snapshot")
	);
}

/// A group the publisher cut while a fetched copy still serves its end is delivered,
/// and never also reported dropped.
#[kio::test]
#[cfg(feature = "async")]
async fn a_cut_a_fetched_copy_covers_is_not_reported() {
	let producer = track_producer("test", Info::timed());
	let mut subscriber = producer.subscribe(replay());
	let (live, _head) = live_group_with_head(&producer).await;
	live.handle().abort(Error::Stream(StreamError::App(5))).unwrap();
	let waiter = kio::Waiter::noop();
	assert!(subscriber.poll_drop(&waiter).is_pending(), "the copy covers the cut");
	assert_eq!(drain_groups(&mut subscriber), [0]);
}

/// Reads land on the fetched head, so they keep the slot from expiring even though
/// the live copy beside it sits idle.
#[kio::test]
#[cfg(feature = "async")]
async fn reading_the_head_keeps_the_slot_from_expiring() {
	let producer = track_producer("test", Info::timed());
	let (live, _head) = live_group_with_head(&producer).await;
	live.finish().unwrap();
	let _open = producer.create_empty(group::Info { start: 1 }).unwrap();

	elapse(&producer, cache::DEFAULT_EXPIRY + Duration::from_secs(1));
	// A fetch hit on the head, past the window the live copy was last written in.
	producer.consume().fetch_group(0, None).await.unwrap();
	let _open = producer.create_empty(group::Info { start: 2 }).unwrap();

	assert!(producer.consume().peek_group(0).is_some(), "a read head keeps its slot");
}

/// Fill group 0 as a live copy plus a fetched head written after it, optionally
/// abort the live copy, then write past capacity into a protected latest group, so
/// slot 0 is the only evictable content. Returns whether pressure evicted it.
#[cfg(feature = "async")]
async fn pressure_evicts_a_headed_slot(abort_live: bool) -> bool {
	let (producer, _pool) = pooled_producer(10_000);
	let dynamic = producer.requests();
	let consumer = producer.consume();

	let mut live = producer.create_empty(group::Info { start: 0 }).unwrap();
	live.start_at(1).unwrap();
	live.write_frame(Frame::new(live.key_time(), bytes::Bytes::from_static(b"delta")))
		.unwrap();
	let live = live.finish().unwrap();
	let fetch = consumer.fetch_group(0, None);
	let mut head = dynamic
		.requested_fill_group()
		.await
		.unwrap()
		.accept(Info::timed())
		.unwrap()
		.expect("a fresh group");
	head.write_frame(Frame::new(head.key_time(), bytes::Bytes::from(vec![0u8; 10_000])))
		.unwrap();
	head.finish().unwrap();
	drop(fetch.await.unwrap());
	if abort_live {
		live.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
	}

	let mut next = producer.create_empty(group::Info { start: 1 }).unwrap();
	for _ in 0..30 {
		next.write_frame(Frame::new(next.key_time(), bytes::Bytes::from(vec![0u8; 10_000])))
			.unwrap();
	}
	consumer.peek_group(0).is_none()
}

/// A slot yields to memory pressure whether its head is live or has two copies.
#[kio::test]
#[cfg(feature = "async")]
async fn a_slot_yields_to_memory_pressure() {
	for abort_live in [true, false] {
		assert!(
			pressure_evicts_a_headed_slot(abort_live).await,
			"abort_live={abort_live}"
		);
	}
}

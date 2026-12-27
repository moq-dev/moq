//! History filled below a feed's start, and how long its readers want it.

use super::*;

/// A fill accepting a group resolves the fetch from the cache.
#[test]
fn accepted_fill_resolves_its_fetch() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let consumer = producer.consume();
	let mut fetch = consumer.fetch_group(3, None);
	let waiter = kio::Waiter::noop();
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("the fill is ready");
	};
	let group = fill.accept(3, Info::timed()).unwrap().expect("a fresh group");
	assert!(matches!(fill.accept(3, None), Ok(None)));
	assert!(matches!(fill.accept(4, None), Err(Error::InvalidRange)));
	assert!(
		matches!(kio::Task::poll(&mut *fetch, &waiter), Poll::Ready(Ok(_))),
		"the fetch gets the accepted group"
	);
	group.finish().unwrap();
}

/// What a reader asks for under the feed's start is a miss, asked at once: the reader
/// reads what the handler accepts, and what it refuses is named dropped only once the
/// feed gives up on it too, since it may still arrive late.
#[test]
#[cfg(feature = "async")]
fn a_miss_below_the_start_is_filled() {
	let (producer, dynamic, mut subscriber) = started_late();
	let waiter = kio::Waiter::noop();
	assert!(drained_drops(&mut subscriber).is_empty());
	let mut read = Vec::new();
	while let Poll::Ready(Ok(Some(group))) = subscriber.poll_recv_group(&waiter) {
		read.push(group.start);
	}
	assert_eq!(read, [3, 2]);
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("below the start is a miss");
	};
	assert_eq!((fill.start().group, fill.end()), (0, 2));
	write_filled(fill.accept(0, None), 0);
	fill.drop_groups(1..2);
	let Poll::Ready(Ok(Some(group))) = subscriber.poll_recv_group(&waiter) else {
		panic!("the filled group is read");
	};
	assert_eq!(group.start, 0);
	assert!(subscriber.poll_recv_group(&waiter).is_pending());
	assert!(drained_drops(&mut subscriber).is_empty(), "group 1 may still arrive");

	elapse(&producer, Duration::from_secs(31));
	assert_eq!(drained_drops(&mut subscriber), [(1, 2)]);
	assert!(
		dynamic.poll_requested_fill(&waiter).is_pending(),
		"a refusal is not asked again"
	);
}

/// A copy whose fills cannot carry a reader's budget asks none below the start its
/// publisher resolved from that budget, and names nothing there dropped: what a wider
/// budget reaches comes through the feed's re-offer, which a reader takes as it arrives.
#[test]
#[cfg(feature = "async")]
fn no_fill_below_a_start_resolved_from_the_budget() {
	let write = |producer: &Producer, key| {
		let mut group = producer.create_empty(group::Info { start: key }).unwrap();
		group
			.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), &b"x"[..]))
			.unwrap();
		group.finish().unwrap();
	};
	let mut producer = track_producer("test", None);
	producer.fills_from_start();
	let dynamic = producer.requests();
	let mut subscriber = producer.subscribe(replay().with_range(0..));
	producer.request_start(None).unwrap();
	producer.start_at(2).unwrap();
	write(&producer, 2);
	write(&producer, 3);
	let waiter = kio::Waiter::noop();
	assert_eq!(drain_groups(&mut subscriber), [3, 2]);
	assert!(
		dynamic.poll_requested_fill(&waiter).is_pending(),
		"below the start is no miss"
	);
	assert!(drained_drops(&mut subscriber).is_empty());

	// The re-offer of a widened budget.
	write(&producer, 1);
	assert_eq!(drain_groups(&mut subscriber), [1]);
	assert!(dynamic.poll_requested_fill(&waiter).is_pending());
}

/// Below a start its publisher resolved, a reader asks for the history its budget
/// reaches: an update may have crossed the start, so the copy cannot tell which budget
/// skipped those groups, and a fill that finds none ends empty.
#[test]
#[cfg(feature = "async")]
fn below_a_resolved_start_a_reader_asks() {
	let mut producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let mut reader = producer.subscribe(replay());
	producer.start_resolved(2).unwrap();
	write_group(&producer, 2);
	write_group(&producer, 3);
	let waiter = kio::Waiter::noop();
	assert_eq!(drain_groups(&mut reader), [3, 2]);
	assert!(
		drained_drops(&mut reader).is_empty(),
		"nothing below the start is given up unasked"
	);
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("the reader asks below the start");
	};
	assert_eq!((fill.start().group, fill.end()), (0, 2));
}

/// A received copy's start the publisher later resolves from a budget, at the same group,
/// turns the history below it from unasked into fillable: a history reader asks for it then.
#[test]
#[cfg(feature = "async")]
fn a_start_resolved_in_place_asks_the_history_below_it() {
	let mut producer = track_producer("test", Info::timed());
	producer.received();
	let dynamic = producer.requests();
	let mut reader = producer.subscribe(Subscription::default().with_ranges([Range::ALL]));
	producer.start_at(2).unwrap();
	write_group(&producer, 2);
	write_group(&producer, 3);
	let waiter = kio::Waiter::noop();
	assert_eq!(drain_groups(&mut reader), [3, 2]);
	assert!(
		dynamic.poll_requested_fill(&waiter).is_pending(),
		"below a declared start is no miss"
	);

	producer.start_resolved(2).unwrap();
	assert!(reader.poll_recv_group(&waiter).is_pending());
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("the reader asks below the resolved start");
	};
	assert_eq!((fill.start().group, fill.end()), (0, 2));
}

/// A copy serving groups 3.. of a track, none landed yet, as a session feeds one whose fills
/// cannot carry a reader's budget: a pre-lite-07 wire resolves its start from the budget
/// (`fills`), a bare-keyed IETF one declares it.
#[cfg(feature = "async")]
fn joined_at_the_live_edge(fills: bool) -> (Producer, Requests) {
	let mut producer = received_producer(fills.then(Info::timed));
	if fills {
		producer.fills_from_start();
	}
	let requests = producer.requests();
	if fills {
		producer.start_limited(3, 0..3, &Hole::stale(Duration::ZERO)).unwrap();
	} else {
		producer.start_at(3).unwrap();
	}
	(producer, requests)
}

/// [`joined_at_the_live_edge`] with its final group landed, still open.
#[cfg(feature = "async")]
fn fed_from_the_live_edge(fills: bool) -> (Producer, Requests, group::Producer) {
	let (producer, requests) = joined_at_the_live_edge(fills);
	let mut last = producer.create_empty(group::Info { start: 3 }).unwrap();
	last.write_frame(Frame::new(fed_time(fills, 3), &b"x"[..])).unwrap();
	(producer, requests, last)
}

/// The time of the group starting at `key` on [`fed_from_the_live_edge`]'s track.
#[cfg(feature = "async")]
fn fed_time(fills: bool, key: u64) -> Timestamp {
	match fills {
		true => Timestamp::from_millis(key).unwrap(),
		false => Timestamp::unscaled(key),
	}
}

/// The groups the one fill asked for now spans, or `None`.
#[cfg(feature = "async")]
fn asked_fill(requests: &Requests) -> Option<(u64, u64)> {
	match requests.poll_requested_fill(&kio::Waiter::noop()) {
		Poll::Ready(Ok(Some(fill))) => Some((fill.start().group, fill.end())),
		_ => None,
	}
}

/// The feed re-offers what a widened budget reaches only while it lives: once it declares the
/// track's end, even with a final group still in flight, an unlimited reader asks a fill for the
/// history below its start, whether it arrived before the end or after.
#[test]
#[cfg(feature = "async")]
fn an_unlimited_reader_fills_below_an_ended_feeds_start() {
	for fills in [false, true] {
		for early in [false, true] {
			for end in [4, 5] {
				let case = format!("fills {fills}, early {early}, end {end}");
				let (mut producer, requests, _open) = fed_from_the_live_edge(fills);
				let unlimited = || Subscription::default().with_ranges([Range::ALL]);
				let mut reader = early.then(|| producer.subscribe(unlimited()));
				if let Some(reader) = &mut reader {
					assert_eq!(drain_groups(reader), [3], "{case}");
					assert_eq!(asked_fill(&requests), None, "{case}: the feed still owes it");
				}
				producer.finish_at(Position::group(end)).unwrap();
				let mut reader = reader.unwrap_or_else(|| producer.subscribe(unlimited()));
				assert_eq!(
					drain_groups(&mut reader),
					if early { vec![] } else { vec![3] },
					"{case}"
				);
				assert_eq!(asked_fill(&requests), Some((0, 3)), "{case}");
			}
		}
	}
}

/// A finite reader's budget still cannot be judged below an ended feed's start on a wire whose
/// fills cannot carry it, so it asks nothing there, alone or beside an unlimited range that asks
/// its own groups.
#[test]
#[cfg(feature = "async")]
fn a_finite_reader_fills_nothing_below_an_ended_feeds_start() {
	let live = Range::from(Start::live(Some(Duration::from_secs(30))));
	for (ranges, asked) in [(vec![live], None), (vec![Range::ALL.with_end(1), live], Some((0, 2)))] {
		let case = format!("{ranges:?}");
		let (mut producer, requests, _open) = fed_from_the_live_edge(true);
		producer.finish_at(Position::group(4)).unwrap();
		let mut reader = producer.subscribe(Subscription::default().with_ranges(ranges));
		assert_eq!(drain_groups(&mut reader), [3], "{case}");
		assert_eq!(asked_fill(&requests), asked, "{case}");
		assert_eq!(asked_fill(&requests), None, "{case}: nothing else");
	}
}

/// An ordered reader waits for the history it asks below an ended feed's start before anything
/// else lands, rather than passing it for the group it holds.
#[test]
#[cfg(feature = "async")]
fn an_ordered_reader_waits_for_history_below_an_ended_feeds_start() {
	for fills in [false, true] {
		let (mut producer, requests, _open) = fed_from_the_live_edge(fills);
		producer.finish_at(Position::group(4)).unwrap();
		let all = Subscription::default().with_ranges([Range::ALL.with_order(Order::Ascending)]);
		let mut reader = producer.subscribe(all).ordered();
		let waiter = kio::Waiter::noop();
		assert!(reader.poll_next_group(&waiter).is_pending(), "fills {fills}");
		let Poll::Ready(Ok(Some(fill))) = requests.poll_requested_fill(&waiter) else {
			panic!("fills {fills}: the history is asked");
		};
		assert_eq!((fill.start().group, fill.end()), (0, 3), "fills {fills}");
		for key in 0..3 {
			let mut group = fill.accept(key, None).unwrap().expect("a fresh group");
			group.write_frame(Frame::new(fed_time(fills, key), &b"x"[..])).unwrap();
			group.finish().unwrap();
		}
		for key in 0..4 {
			let Poll::Ready(Ok(Some(group))) = reader.poll_next_group(&waiter) else {
				panic!("fills {fills}: group {key} is next");
			};
			assert_eq!(group.start, key, "fills {fills}");
		}
	}
}

/// A bounded unlimited read below an ended feed's start asks for its groups with nothing landed on
/// the copy yet, and a front is told so before the ask. While the feed runs it asks nothing.
#[test]
#[cfg(feature = "async")]
fn a_bounded_read_below_an_ended_feeds_start_asks_before_anything_lands() {
	for fills in [false, true] {
		for ended in [false, true] {
			let case = format!("fills {fills}, ended {ended}");
			let (mut producer, requests) = joined_at_the_live_edge(fills);
			if ended {
				producer.finish_at(Position::group(4)).unwrap();
			}
			let bounded = Subscription::default().with_ranges([Range::ALL.with_end(2)]);
			let mut reader = producer.subscribe(bounded);
			assert_eq!(reader.owes(0..3, &kio::Waiter::noop()), ended, "{case}");
			assert!(drain_groups(&mut reader).is_empty(), "{case}");
			assert_eq!(asked_fill(&requests), ended.then_some((0, 3)), "{case}");
		}
	}
}

/// History a fill refuses below an ended feed's start is given up at once, though a final group
/// is still in flight: the feed re-offers nothing, so no grace is waited out.
#[test]
#[cfg(feature = "async")]
fn refused_history_below_an_ended_feeds_start_settles_at_once() {
	let (mut producer, requests, _open) = fed_from_the_live_edge(true);
	producer.finish_at(Position::group(5)).unwrap();
	let all = Subscription::default().with_ranges([Range::ALL.with_order(Order::Ascending)]);
	let mut reader = producer.subscribe(all).ordered();
	let waiter = kio::Waiter::noop();
	assert!(reader.poll_next_item(&waiter).is_pending());
	let Poll::Ready(Ok(Some(fill))) = requests.poll_requested_fill(&waiter) else {
		panic!("the history is asked");
	};
	fill.drop_groups(0..3);
	assert!(matches!(
		reader.poll_next_item(&waiter),
		Poll::Ready(Ok(Some(Item::Gap { range, .. }))) if range == (0..3)
	));
	assert!(matches!(
		reader.poll_next_item(&waiter),
		Poll::Ready(Ok(Some(Item::Group(group)))) if group.start == 3
	));
}

/// A reader arriving after another's fill cached the groups under the start reads them
/// from the cache: the arrival walk never reaches a backfill, and no fill is asked again.
#[test]
#[cfg(feature = "async")]
fn a_newcomer_reads_the_backfill_another_fill_cached() {
	let (producer, dynamic, mut first) = started_late();
	let waiter = kio::Waiter::noop();
	while let Poll::Ready(Ok(Some(_))) = first.poll_recv_group(&waiter) {}
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("below the start is a miss");
	};
	while let Some(key) = fill.wanted() {
		write_filled(fill.accept(key, None), key);
	}
	let mut newcomer = producer.subscribe(replay().with_range(0..));
	let mut read = Vec::new();
	while let Poll::Ready(Ok(Some(group))) = newcomer.poll_recv_group(&waiter) {
		read.push(group.start);
	}
	read.sort();
	assert_eq!(read, [0, 1, 2, 3]);
	assert!(
		dynamic.poll_requested_fill(&waiter).is_pending(),
		"the cache answers it"
	);
}

/// Groups a fill answered before the reader came back are handed out in the reader's
/// order, so a warm cache keeps a descending reader newest first.
#[test]
#[cfg(feature = "async")]
fn filled_groups_are_read_in_the_readers_order() {
	for order in [Order::Descending, Order::Ascending] {
		let mut producer = track_producer("test", Info::timed());
		let dynamic = producer.requests();
		let mut subscriber = producer.subscribe(replay().with_range(0..).ordered(order));
		producer.start_at(2).unwrap();
		write_group(&producer, 2);
		let waiter = kio::Waiter::noop();
		while let Poll::Ready(Ok(Some(_))) = subscriber.poll_recv_group(&waiter) {}
		let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) else {
			panic!("below the start is a miss");
		};
		while let Some(key) = fill.wanted() {
			write_filled(fill.accept(key, None), key);
		}
		let mut read = Vec::new();
		while let Poll::Ready(Ok(Some(group))) = subscriber.poll_recv_group(&waiter) {
			read.push(group.start);
		}
		let expected = match order {
			Order::Descending => [1, 0],
			Order::Ascending => [0, 1],
		};
		assert_eq!(read, expected, "{order:?}");
	}
}

/// An ordered reader waiting on a stalled fill gives up the groups it owes once they are
/// stale under its budget, as it skips a stale cached group, and reads on.
#[test]
#[cfg(feature = "async")]
fn a_stalled_fill_goes_stale_under_the_readers_budget() {
	for shed in [true, false] {
		stalled_fill_goes_stale(shed);
	}
}

#[cfg(feature = "async")]
fn stalled_fill_goes_stale(shed: bool) {
	let mut producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let mut subscriber = producer.subscribe(Subscription {
		session: shed,
		..within(Duration::from_secs(30), None)
	});
	producer.start_at(2).unwrap();
	write_group(&producer, 2);
	write_group(&producer, 3);
	let waiter = kio::Waiter::noop();
	let next = |subscriber: &mut Subscriber| match subscriber.poll_next_group(&waiter) {
		Poll::Ready(Ok(Some(group))) => Some(group.start),
		Poll::Pending => None,
		_ => panic!("the read ended"),
	};
	assert_eq!(next(&mut subscriber), None, "groups 0 and 1 are being filled");
	// The handler takes the fill and never answers it.
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("below the start is a miss");
	};
	elapse(&producer, Duration::from_secs(29));
	assert_eq!(next(&mut subscriber), None, "still within the budget");
	elapse(&producer, Duration::from_secs(2));
	// Group 2 is as stale as the groups below it, superseded by group 3 as long ago, but it
	// takes no waiting, so only a session sheds it.
	if !shed {
		assert_eq!(next(&mut subscriber), Some(2));
	}
	assert_eq!(next(&mut subscriber), Some(3));
	if shed {
		assert_eq!(drained_drops(&mut subscriber), [(0, 2)]);
	}
	assert_eq!(fill.wanted(), None, "nobody waits on the stale fill");
}

#[test]
#[cfg(feature = "async")]
fn lite07_publisher_max_age_drops_unfilled_history() {
	use crate::lite::{SubscribeResponse, Version};

	let max_age = Duration::from_secs(1);
	for in_flight in [false, true] {
		let mut producer = track_producer("test", Info::timed().with_max_age(max_age));
		let requests = producer.requests();
		let mut reader = producer.subscribe(Subscription::default().with_range(0..));
		producer.start_at(2).unwrap();
		write_group(&producer, 2);
		let waiter = kio::Waiter::noop();
		let fill = in_flight.then(|| {
			assert!(reader.poll_drop(&waiter).is_pending());
			let Poll::Ready(Ok(Some(fill))) = requests.poll_requested_fill(&waiter) else {
				panic!("the missing history was never requested");
			};
			fill
		});
		elapse(&producer, max_age + Duration::from_millis(1));
		let Poll::Ready((groups, hole)) = reader.poll_drop(&waiter) else {
			panic!("the publisher's Max Age expired the missing history");
		};
		assert_eq!(groups, 0..2);
		let verdict = SubscribeResponse::given_up(groups, &hole, None, Version::Lite07);
		assert!(
			matches!(verdict, SubscribeResponse::Drop(_)),
			"{in_flight}: {verdict:?}"
		);
		if let Some(fill) = fill {
			assert_eq!(fill.wanted(), None);
		}
	}
}

/// Groups arriving out of order inside a stalled fill judge each stretch between them by
/// its own successor: a fresh late group keeps the groups below it owed while the stretches
/// around it go stale.
#[test]
#[cfg(feature = "async")]
fn a_late_fresh_group_keeps_its_stretch_of_a_stalled_fill() {
	let mut producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let mut subscriber = producer.subscribe(within(Duration::from_secs(30), None));
	producer.start_at(10).unwrap();
	write_group(&producer, 10);
	let waiter = kio::Waiter::noop();
	assert!(
		subscriber.poll_next_group(&waiter).is_pending(),
		"group 0 is being filled"
	);
	// The handler takes the fill and never answers it.
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("below the start is a miss");
	};
	assert_eq!((fill.start().group, fill.end()), (0, 10));
	write_group(&producer, 2);
	write_group(&producer, 8);
	elapse(&producer, Duration::from_secs(20));
	write_group(&producer, 5);
	elapse(&producer, Duration::from_secs(11));

	let Poll::Ready(Ok(Some(group))) = subscriber.poll_next_group(&waiter) else {
		panic!("groups 0 and 1 went stale behind group 2");
	};
	assert_eq!(group.start, 2, "superseded by group 5 only 11s ago");
	assert!(
		subscriber.poll_next_group(&waiter).is_pending(),
		"group 3 is still owed"
	);
	for key in [3, 4] {
		assert!(fill.is_wanted(key), "group {key} is superseded by group 5");
	}
	for key in [0, 1, 6, 7, 9] {
		assert!(!fill.is_wanted(key), "group {key} went stale");
	}
}

/// A fetched group aborted once its readers left is a hole, not an arrival: the fill asked
/// to replace it keeps it wanted.
#[test]
#[cfg(feature = "async")]
fn an_aborted_fetched_group_stays_wanted_by_its_replacement_fill() {
	let mut producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	producer.start_at(10).unwrap();
	write_group(&producer, 10);
	let waiter = kio::Waiter::noop();
	let fetch = producer.consume().fetch_group(3, None);
	let Poll::Ready(Ok(Some(first))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("below the start is a miss");
	};
	let group = first.accept(3, None).unwrap().expect("a fresh group");
	drop(fetch);
	group.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
	drop(first);

	let mut subscriber = producer.subscribe(replay().with_range(0..));
	assert!(
		subscriber.poll_next_group(&waiter).is_pending(),
		"group 0 is being filled"
	);
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("the aborted group is a miss again");
	};
	assert_eq!((fill.start().group, fill.end()), (0, 10));
	assert!(fill.is_wanted(3), "the aborted group never arrived");
}

/// Refusing an evicted group the feed already passed fails the readers waiting on it
/// without naming it dropped, so a later reader of the whole group still gets a fill.
#[test]
#[cfg(feature = "async")]
fn a_refused_group_is_asked_again_by_a_later_reader() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	for key in 0..5 {
		write_group(&producer, key);
	}
	evict(&producer, 3);
	let waiter = kio::Waiter::noop();
	let tail = producer.consume().fetch_group(
		3,
		group::Fetch {
			frame_start: 2,
			..Default::default()
		},
	);
	let Poll::Ready(Ok(Some(first))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("an evicted group is a miss");
	};
	first.refuse_groups(3..4, Error::Stream(StreamError::NotSupported));
	assert!(matches!(
		tail.now_or_never(),
		Some(Err(Error::Stream(StreamError::NotSupported)))
	));
	drop(first);

	// From group 2, which names the start, so group 3 is owed rather than looked up.
	let mut subscriber = producer.subscribe(replay().with_range(2..4));
	assert!(matches!(subscriber.poll_next_group(&waiter), Poll::Ready(Ok(Some(_)))));
	assert!(
		subscriber.poll_next_group(&waiter).is_pending(),
		"group 3 is being filled"
	);
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("the source may still have group 3");
	};
	assert!(fill.is_wanted(3));
}

/// A source refusing a fetch as not found answers only that request, such as a head that
/// expired while the tail is kept, so a later reader still gets a fill for the group.
#[test]
#[cfg(feature = "async")]
fn a_source_miss_is_asked_again_by_a_later_reader() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	for key in 0..5 {
		write_group(&producer, key);
	}
	evict(&producer, 3);
	let waiter = kio::Waiter::noop();
	let fetch = producer.consume().fetch_group(3, None);
	let Poll::Ready(Ok(Some(first))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("an evicted group is a miss");
	};
	first.group(3).reject(Error::Stream(StreamError::NotFound));
	assert!(matches!(
		fetch.now_or_never(),
		Some(Err(Error::Stream(StreamError::NotFound)))
	));
	drop(first);

	// From group 2, which names the start, so group 3 is owed rather than looked up.
	let mut subscriber = producer.subscribe(replay().with_range(2..4));
	assert!(matches!(subscriber.poll_next_group(&waiter), Poll::Ready(Ok(Some(_)))));
	assert!(
		subscriber.poll_next_group(&waiter).is_pending(),
		"group 3 is being filled"
	);
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("the source may still have part of group 3");
	};
	assert!(fill.is_wanted(3));
}

/// A backfill cached before its fill publishes the answer is not a live arrival: the reader
/// keeps it owed, so the answer still reaches it.
#[test]
#[cfg(feature = "async")]
fn a_backfill_cached_before_its_answer_stays_owed() {
	let mut producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let ascending = |groups| replay().with_range(groups).ordered(Order::Ascending);
	let mut subscriber = producer.subscribe(ascending(0..));
	producer.start_at(10).unwrap();
	write_group(&producer, 10);
	let waiter = kio::Waiter::noop();
	while let Poll::Ready(Ok(Some(_))) = subscriber.poll_recv_group(&waiter) {}
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("below the start is a miss");
	};
	// The window inside `FillGroups::accept` between caching the group and publishing the answer.
	let _writing = producer
		.state
		.write()
		.ok()
		.unwrap()
		.insert_group_request(3, group::Bounds::default(), None)
		.unwrap()
		.expect("a fresh group");
	assert!(subscriber.poll_recv_group(&waiter).is_pending());
	assert!(fill.is_wanted(3), "the answer has not reached the reader yet");
}

/// An ordered reader taking a filled group leaves the fill at once, so a reader that drops
/// the group without reading on stops holding the fill's source.
#[test]
#[cfg(feature = "async")]
fn an_ordered_reader_leaves_a_filled_group_it_takes() {
	let mut producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let mut subscriber = producer.subscribe(replay().with_range(0..1));
	producer.start_at(10).unwrap();
	write_group(&producer, 10);
	let waiter = kio::Waiter::noop();
	assert!(
		subscriber.poll_next_group(&waiter).is_pending(),
		"group 0 is being filled"
	);
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("below the start is a miss");
	};
	let _writing = fill.accept(0, None).unwrap().expect("a fresh group");
	let Poll::Ready(Ok(Some(group))) = subscriber.poll_next_group(&waiter) else {
		panic!("the filled group is read");
	};
	assert_eq!(group.start, 0);
	drop(group);
	assert!(fill.poll_withdrawn(&waiter).is_ready(), "nobody waits on the fill now");
}

/// A parked [`FillGroups::poll_wanted_changed`] wakes on every move of the group owed: a
/// reader narrowing past it, a reader picking up an answer, and the last reader leaving,
/// which ends at `None`.
#[test]
fn fill_wanted_changed_follows_the_group_owed() {
	let mut producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	// Descending, so the reader narrows with its end, which settles at once.
	let descending = |groups: Range| replay().with_ranges([groups]).ordered(Order::Descending);
	let mut subscriber = producer.subscribe(descending(Range::groups(0..)));
	producer.start_at(10).unwrap();
	write_group(&producer, 10);
	let noop = kio::Waiter::noop();
	while let Poll::Ready(Ok(Some(_))) = subscriber.poll_recv_group(&noop) {}
	let Poll::Ready(Ok(Some(mut fill))) = dynamic.poll_requested_fill(&noop) else {
		panic!("below the start is a miss");
	};
	let (flag, waiter) = Flag::waiter();
	assert_eq!(
		fill.poll_wanted_changed(&waiter),
		Poll::Ready(Some(9)),
		"the first poll reports"
	);
	assert!(fill.poll_wanted_changed(&waiter).is_pending());

	subscriber.update(descending(Range::groups(0..9))).unwrap();
	assert!(subscriber.poll_recv_group(&noop).is_pending());
	assert!(flag.take(), "narrowing woke the parked poll");
	assert_eq!(fill.poll_wanted_changed(&waiter), Poll::Ready(Some(8)));
	assert!(fill.poll_wanted_changed(&waiter).is_pending());

	write_filled(fill.accept(8, None), 8);
	flag.take();
	assert!(
		fill.poll_wanted_changed(&waiter).is_pending(),
		"group 7 waits for the reader to pick up 8"
	);
	assert!(matches!(subscriber.poll_recv_group(&noop), Poll::Ready(Ok(Some(_)))));
	assert!(flag.take(), "the reader picking it up woke the parked poll");
	assert_eq!(fill.poll_wanted_changed(&waiter), Poll::Ready(Some(7)));
	assert!(fill.poll_wanted_changed(&waiter).is_pending());

	drop(subscriber);
	assert!(flag.take(), "the last reader leaving woke the parked poll");
	assert_eq!(fill.poll_wanted_changed(&waiter), Poll::Ready(None));
	assert_eq!(fill.wanted(), None);
}

/// The owed group arriving through the live feed wakes a parked
/// [`FillGroups::poll_wanted_changed`]: the cache answers it, so the fill no longer owes it.
#[test]
#[cfg(feature = "async")]
fn fill_wanted_changed_follows_a_live_arrival() {
	let mut producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let ascending = |groups| replay().with_range(groups).ordered(Order::Ascending);
	let mut subscriber = producer.subscribe(ascending(0..));
	producer.start_at(1).unwrap();
	write_group(&producer, 1);
	let noop = kio::Waiter::noop();
	while let Poll::Ready(Ok(Some(_))) = subscriber.poll_recv_group(&noop) {}
	let Poll::Ready(Ok(Some(mut fill))) = dynamic.poll_requested_fill(&noop) else {
		panic!("below the start is a miss");
	};
	let (flag, waiter) = Flag::waiter();
	assert_eq!(fill.poll_wanted_changed(&waiter), Poll::Ready(Some(0)));
	assert!(fill.poll_wanted_changed(&waiter).is_pending());

	write_group(&producer, 0);
	assert!(flag.take(), "the owed group arriving live woke the parked poll");
	assert_eq!(fill.wanted(), None, "the cache answered it");
	assert!(
		fill.poll_wanted_changed(&waiter).is_pending(),
		"held until its reader takes it"
	);
	while let Poll::Ready(Ok(Some(_))) = subscriber.poll_recv_group(&noop) {}
	assert!(flag.take(), "the reader taking it woke the parked poll");
	assert_eq!(fill.poll_wanted_changed(&waiter), Poll::Ready(None));
}

/// A reader narrowing its ranges leaves the part of its fill it no longer reads: the
/// handler is not asked for it, a fetch of it in flight is cancelled, and neither a bulk
/// refusal nor dropping the fill names it dropped.
#[test]
#[cfg(feature = "async")]
fn a_narrowed_reader_leaves_the_rest_of_its_fill() {
	let mut producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	// Descending, so the reader narrows with its end, which settles at once.
	let descending = |groups: Range| replay().with_ranges([groups]).ordered(Order::Descending);
	let mut subscriber = producer.subscribe(descending(Range::groups(0..)));
	producer.start_at(10).unwrap();
	write_group(&producer, 10);
	let waiter = kio::Waiter::noop();
	while let Poll::Ready(Ok(Some(_))) = subscriber.poll_recv_group(&waiter) {}
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("below the start is a miss");
	};
	assert_eq!(fill.wanted(), Some(9));
	assert!(fill.is_wanted(9));
	assert!(fill.poll_unwanted(9, &waiter).is_pending());

	subscriber.update(descending(Range::groups(0..8))).unwrap();
	assert!(subscriber.poll_recv_group(&waiter).is_pending());
	assert!(fill.poll_unwanted(9, &waiter).is_ready(), "nobody reads group 9 now");
	assert!(!fill.is_wanted(9));
	assert!(fill.is_wanted(7));
	assert!(fill.poll_unwanted(7, &waiter).is_pending());
	assert_eq!(fill.wanted(), Some(7), "nobody reads above 7 any more");
	write_filled(fill.accept(7, None), 7);
	assert_eq!(fill.wanted(), Some(6));
	// Over, so what the fill refuses is a drop rather than a group still to come.
	producer.finish_shared().unwrap();
	fill.drop_groups(7..10);
	drop(fill);

	let Poll::Ready(Ok(Some(group))) = subscriber.poll_recv_group(&waiter) else {
		panic!("the filled group is read");
	};
	assert_eq!(group.start, 7);
	assert_eq!(drained_drops(&mut subscriber), [(0, 7)], "only what it still read");
	assert!(
		producer
			.state
			.read()
			.data
			.drops
			.map
			.overlapping(&(8..10))
			.next()
			.is_none()
	);
}

/// A filled group given back once the ranges moved off it is owed nowhere: the read never
/// hands it out again.
#[test]
#[cfg(feature = "async")]
fn a_group_given_back_outside_the_ranges_is_not_offered_again() {
	let mut producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let descending = |groups: Range| replay().with_ranges([groups]).ordered(Order::Descending);
	let mut subscriber = producer.subscribe(descending(Range::groups(0..)));
	producer.start_at(10).unwrap();
	write_group(&producer, 10);
	let waiter = kio::Waiter::noop();
	while let Poll::Ready(Ok(Some(_))) = subscriber.poll_recv_group(&waiter) {}
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("below the start is a miss");
	};
	write_filled(fill.accept(9, None), 9);
	let Poll::Ready(Ok(Some(group))) = subscriber.poll_recv_group(&waiter) else {
		panic!("the filled group is read");
	};
	assert_eq!(group.start, 9);

	// Read since, so the cursor took the narrowing in before the group comes back.
	subscriber.update(descending(Range::groups(0..8))).unwrap();
	assert!(subscriber.poll_recv_group(&waiter).is_pending());
	subscriber.give_back(9);
	assert!(
		subscriber.poll_recv_group(&waiter).is_pending(),
		"no range reads group 9 now"
	);
}

/// A group the fill accepted stays wanted until its reader takes it, even once the rest of
/// the fill is answered, so its source keeps writing it meanwhile; narrowing past it
/// before then leaves it.
#[test]
#[cfg(feature = "async")]
fn a_filled_group_is_wanted_until_taken() {
	let mut producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let ascending = |groups| replay().with_range(groups).ordered(Order::Ascending);
	let mut subscriber = producer.subscribe(ascending(0..));
	producer.start_at(10).unwrap();
	write_group(&producer, 10);
	let waiter = kio::Waiter::noop();
	while let Poll::Ready(Ok(Some(_))) = subscriber.poll_recv_group(&waiter) {}
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("below the start is a miss");
	};
	let _writing = [
		fill.accept(0, None).unwrap().expect("a fresh group"),
		fill.accept(1, None).unwrap().expect("a fresh group"),
	];
	for key in 2..10 {
		fill.group(key).reject(Error::Stream(StreamError::NotFound));
	}
	let Poll::Ready(Ok(Some(group))) = subscriber.poll_recv_group(&waiter) else {
		panic!("the first filled group is read");
	};
	assert_eq!(group.start, 0);
	assert!(!fill.is_wanted(0), "taken: its reader holds the group itself");
	assert!(fill.is_wanted(1), "filled, not taken yet");

	subscriber.update(ascending(8..)).unwrap();
	assert!(subscriber.poll_recv_group(&waiter).is_pending());
	assert!(!fill.is_wanted(1), "nobody reads group 1 now");
	assert!(fill.poll_unwanted(1, &waiter).is_ready());
}

/// A session still writing an accepted group stops once every reader narrowed past it,
/// though the fill still owes them later groups.
#[test]
#[cfg(feature = "async")]
fn an_accepted_groups_readers_leave_before_its_fill() {
	let mut producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	// Descending, so the reader narrows with its end, which settles at once.
	let descending = |groups: Range| replay().with_ranges([groups]).ordered(Order::Descending);
	let mut subscriber = producer.subscribe(descending(Range::groups(0..)));
	producer.start_at(10).unwrap();
	write_group(&producer, 10);
	let waiter = kio::Waiter::noop();
	while let Poll::Ready(Ok(Some(_))) = subscriber.poll_recv_group(&waiter) {}
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("below the start is a miss");
	};
	let group = fill.group(9);
	let readers = group.readers();
	let _writing = group.accept(None).unwrap().expect("a fresh group");
	assert!(readers.poll_unwanted(&waiter).is_pending());

	subscriber.update(descending(Range::groups(0..9))).unwrap();
	assert!(subscriber.poll_recv_group(&waiter).is_pending());
	assert!(readers.poll_unwanted(&waiter).is_ready(), "nobody reads group 9 now");
	assert!(
		fill.poll_withdrawn(&waiter).is_pending(),
		"the fill still owes 8 and down"
	);
}

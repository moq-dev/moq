//! The gaps an ordered read waits on, gives up, and reports.

use super::*;

#[test]
fn an_explicit_drop_does_not_wait_for_an_arrival_gap() {
	let producer = track_producer("test", Info::default());
	let feed = producer.consume();
	let waiter = kio::Waiter::noop();
	assert!(feed.poll_group(1, &waiter).is_pending());
	producer.drop_groups(1..2);
	// The wait ends: the group is not found.
	assert!(matches!(
		feed.poll_group(1, &waiter),
		Poll::Ready(Err(Error::Stream(StreamError::NotFound)))
	));
}

/// A received group reordered behind its successor is still delivered in order: the
/// subscription owes it, so the reader waits for it within its budget.
#[test]
#[cfg(feature = "async")]
fn next_group_waits_for_an_owed_group() {
	let producer = received_producer(None);
	let mut consumer = producer
		.subscribe(Subscription::default().with_max(Duration::from_secs(1)))
		.ordered();
	put(&producer, 0, None);
	put(&producer, 2, None);
	assert_eq!(drain_ordered(&mut consumer), [0], "group 1 is still owed");
	put(&producer, 1, None);
	assert_eq!(drain_ordered(&mut consumer), [1, 2]);
}

/// A gap's first owed group speaks for the rest only under its own budget: one a finite
/// live join alone covers going stale leaves one an unlimited join covers still owed.
#[test]
#[cfg(feature = "async")]
fn an_ordered_read_judges_each_budget_of_a_gap_on_its_own() {
	let budget = Duration::from_millis(50);
	let mut both =
		Subscription::default().with_ranges([Range::from(Start::live(Some(budget))), Range::from(Start::live(None))]);
	both.placed = [(0, 0), (1, 2)].into();
	let producer = received_producer(None);
	let mut consumer = producer.subscribe(both).ordered();
	put(&producer, 0, None);
	put(&producer, 3, None);
	assert_eq!(drain_ordered(&mut consumer), [0]);
	elapse(&producer, budget);
	assert_eq!(
		drain_ordered(&mut consumer),
		[0u64; 0],
		"group 2 is owed without a limit"
	);
	// Group 1 is judged again against group 2, its successor now.
	put(&producer, 2, None);
	elapse(&producer, budget);
	assert_eq!(drain_ordered(&mut consumer), [2, 3]);
}

/// A group handed out going stale under its budget says nothing of a gap below it under a
/// wider one: the gap stays owed, so the group landing late is still handed out.
#[test]
#[cfg(feature = "async")]
fn a_stale_group_forgets_no_gap_a_wider_budget_owes() {
	let budget = Duration::from_millis(50);
	let mut both = Subscription::default().with_ranges([
		Range::from(Start::live(Some(budget))),
		Range::from(Start::live(None)).with_end(2),
	]);
	both.placed = [(0, 0), (1, 2)].into();
	let producer = received_producer(None);
	let mut subscriber = producer.subscribe(both);
	put(&producer, 0, None);
	put(&producer, 3, None);
	put(&producer, 4, None);
	assert_eq!(drain(&mut subscriber), [4, 3, 0]);
	elapse(&producer, budget);
	put(&producer, 5, None);
	assert_eq!(drain(&mut subscriber), [5]);
	put(&producer, 2, None);
	assert_eq!(drain(&mut subscriber), [2], "group 2 is owed without a limit");
}

/// A track's own publisher may still create a key it never produced, so an ordered read
/// waits on it, as a relayed one does, until the producer skips it.
#[test]
#[cfg(feature = "async")]
fn next_group_waits_on_a_local_gap_until_skipped() {
	let producer = track_producer("test", None);
	// Held, so the publisher may still create a key below its newest group.
	let _requests = producer.requests();
	let mut consumer = producer
		.subscribe(Subscription::default().with_max(Duration::from_secs(1)))
		.ordered();
	put(&producer, 0, None);
	put(&producer, 2, None);
	assert_eq!(items(&mut consumer), ["group 0", "pending"]);
	producer.skip_groups(1..2);
	// A live waiter, since the skip settles the fill the reader asked for key 1 as it polls.
	let (_flag, waiter) = Flag::waiter();
	assert!(matches!(consumer.poll_next_group(&waiter), Poll::Ready(Ok(Some(group))) if group.start == 2));
}

/// A handler answering an ordered local reader's miss of the keys below a created group
/// ends the wait: a refusal is a gap for this reader alone, and a fill dropped unanswered
/// is a recorded miss. A handler leaving before its fill leaves no one to create those keys,
/// so the fill ending skips them, and a late create of one is refused.
#[test]
#[cfg(feature = "async")]
fn a_local_ordered_reader_ends_its_wait_however_a_handler_answers() {
	for answer in ["refuse", "drop fill", "drop handler"] {
		let producer = track_producer("test", None);
		let dynamic = producer.requests();
		put(&producer, 3, None);
		let mut ordered = producer.subscribe(replay().with_range(0..4)).ordered();
		assert_eq!(items(&mut ordered), ["pending"], "{answer}");
		let fill = dynamic
			.requested_fill()
			.now_or_never()
			.unwrap()
			.unwrap()
			.expect("a live track");
		assert_eq!(fill.start().group..fill.end(), 0..3, "{answer}");
		let want: &[&str] = match answer {
			"refuse" => {
				fill.refuse_groups(0..3, Error::Stream(StreamError::NotSupported));
				&["gap 0..3 (not found)", "group 3"]
			}
			"drop fill" => {
				drop(fill);
				&["gap 0..3 (not found)", "group 3"]
			}
			_ => {
				drop(dynamic);
				drop(fill);
				assert!(matches!(
					producer.create_empty(group::Info { start: 1 }),
					Err(Error::Skipped)
				));
				&["group 3"]
			}
		};
		assert_eq!(items(&mut ordered), want, "{answer}");
	}
}

/// An untimed track with groups 0 and 2..10 keeps delivering: the wall clock gives up
/// on group 1 a budget after its successor arrived, waking the parked reader exactly then,
/// and nothing after waits on it again.
#[test]
#[cfg(feature = "async")]
fn next_group_passes_an_owed_group_at_the_budget() {
	let budget = Duration::from_millis(50);
	let producer = received_producer(None);
	let mut consumer = producer.subscribe(Subscription::default().with_max(budget)).ordered();
	put(&producer, 0, None);
	put(&producer, 2, None);
	assert_eq!(drain_ordered(&mut consumer), [0]);

	let (woken, waiter) = Flag::waiter();
	assert!(consumer.poll_next_group(&waiter).is_pending());
	elapse(&producer, budget - Duration::from_millis(1));
	assert!(!woken.take(), "woken before the budget");
	assert!(consumer.poll_next_group(&waiter).is_pending());
	elapse(&producer, Duration::from_millis(1));
	assert!(woken.take(), "the budget never woke the reader");
	assert_eq!(drain_ordered(&mut consumer), [2]);
	for key in 3..10 {
		put(&producer, key, None);
		assert_eq!(drain_ordered(&mut consumer), [key]);
	}
}

/// On a timed track, media time gives up on an owed group too: once the edge is a full
/// budget past where its successor starts, and not a frame before.
#[test]
#[cfg(feature = "async")]
fn next_group_passes_an_owed_group_past_the_media_deadline() {
	let producer = received_producer(Info::timed());
	let mut consumer = producer
		.subscribe(Subscription::default().with_max(Duration::from_secs(2)))
		.ordered();
	put(&producer, 5, Some(5000));
	assert_eq!(drain_ordered(&mut consumer), [5]);

	let mut later = producer.create_empty(group::Info { start: 7 }).unwrap();
	later.put_at(7000, "start");
	let (woken, waiter) = Flag::waiter();
	assert!(consumer.poll_next_group(&waiter).is_pending(), "group 6 is still owed");
	woken.take();
	later.put_at(8999, "within");
	assert!(consumer.poll_next_group(&waiter).is_pending());
	woken.take();
	later.put_at(9000, "deadline");
	assert!(woken.take(), "the deadline never woke the reader");
	assert_eq!(drain_ordered(&mut consumer), [7]);
}

/// A group landing between the owed one and the candidate wakes the reader: it can
/// convict the owed group sooner, and is then read without waiting.
#[test]
#[cfg(feature = "async")]
fn next_group_rejudges_an_owed_group_when_a_lower_successor_lands() {
	let producer = received_producer(Info::timed());
	let mut consumer = producer
		.subscribe(Subscription::default().with_max(Duration::from_secs(1)))
		.ordered();
	put(&producer, 0, Some(0));
	assert_eq!(drain_ordered(&mut consumer), [0]);
	let mut edge = producer.create_empty(group::Info { start: 4 }).unwrap();
	edge.put_at(4000, "edge");

	let (woken, waiter) = Flag::waiter();
	assert!(consumer.poll_next_group(&waiter).is_pending(), "group 1 is still owed");
	// Group 1 reaches only to group 2's start, a full budget behind the edge.
	put(&producer, 2, Some(2000));
	assert!(woken.take(), "the lower successor went unjudged");
	assert_eq!(drain_ordered(&mut consumer), [2], "group 3 is still owed");
}

/// Once a renewal's producer goes past where its predecessor stopped, the resume follows it,
/// even after the group it left at the live edge is reclaimed.
#[kio::test]
#[cfg(feature = "async")]
async fn a_renewal_past_the_handoff_resumes_past_it() {
	let at = |millis| Timestamp::from_millis(millis).unwrap();
	let producer = broadcast::Info::new().produce();
	let mut dynamic = producer.requests();
	let consumer = producer.consume();
	let reader = consumer.track("video").unwrap().subscribe(None);
	let track = dynamic.assert_request().accept(Info::timed());
	let handle = track.consume();
	let _reader = reader.await.unwrap();
	let mut open = track.append_next().unwrap();
	open.write_frame(Frame::new(at(0), b"a".as_slice())).unwrap();
	open.write_frame(Frame::new(at(1), b"b".as_slice())).unwrap();
	drop((track, open));

	let next = dynamic.assert_request().accept(Info::timed());
	next.append_next().unwrap().finish().unwrap();
	let mut open = next.append_next().unwrap();
	open.write_frame(Frame::new(at(2), b"c".as_slice())).unwrap();
	open.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
	next.modify().unwrap().reclaim_aborted(2);
	assert_eq!(handle.resume_position(), Some(Position::group(3)));
}

/// A renewal its handler drops unanswered ends the track as its producer's drop would have,
/// so the live edge it held for the next producer joins the eviction order.
#[kio::test]
#[cfg(feature = "async")]
async fn an_unanswered_renewal_releases_the_live_edge() {
	let producer = broadcast::Info::new().produce();
	let mut dynamic = producer.requests();
	let consumer = producer.consume();
	let reader = consumer.track("video").unwrap().subscribe(None);
	let track = dynamic.assert_request().accept(Info::timed());
	let handle = track.consume();
	let _reader = reader.await.unwrap();
	let mut group = track.append_next().unwrap();
	group.put_at(0, "a");
	group.finish().unwrap();
	drop(track);
	assert_eq!(
		handle.with_state(|state| state.map(|state| state.read().protects(0))),
		Some(true)
	);

	drop(dynamic.assert_request());
	assert_eq!(
		handle.with_state(|state| state.map(|state| state.read().protects(0))),
		Some(false)
	);
}

/// The arrival ledger giving up on a gap wakes the reader, even when the owed group's
/// successor now is a later arrival whose own budget runs longer.
#[test]
#[cfg(feature = "async")]
fn next_group_passes_an_owed_group_when_its_gap_folds() {
	let budget = Duration::from_millis(50);
	let producer = received_producer(None);
	let mut consumer = producer.subscribe(Subscription::default().with_max(budget)).ordered();
	put(&producer, 0, None);
	assert_eq!(drain_ordered(&mut consumer), [0]);
	let opener = producer.create_empty(group::Info { start: 2 }).unwrap();
	elapse(&producer, Duration::from_millis(40));
	put(&producer, 3, None);
	opener.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
	producer.modify().unwrap().reclaim_aborted(2);

	let (woken, waiter) = Flag::waiter();
	assert!(consumer.poll_next_group(&waiter).is_pending(), "group 1 is still owed");
	elapse(&producer, Duration::from_millis(9));
	assert!(!woken.take(), "woken before the gap folds");
	elapse(&producer, Duration::from_millis(1));
	assert!(woken.take(), "the fold never woke the reader");
	assert_eq!(drain_ordered(&mut consumer), [3]);
}

/// What the track knows will never land is passed at once: a drop, an aborted group
/// whose slot was reclaimed, or a group from below where the feed starts.
#[test]
#[cfg(feature = "async")]
fn next_group_passes_what_is_not_owed() {
	let subscription = Subscription::default().with_max(Duration::from_secs(30));
	let producer = received_producer(None);
	let mut consumer = producer.subscribe(subscription.clone()).ordered();
	put(&producer, 0, None);
	assert_eq!(drain_ordered(&mut consumer), [0]);

	producer.drop_groups(1..4);
	put(&producer, 4, None);
	assert_eq!(drain_ordered(&mut consumer), [4], "groups 1 to 3 were dropped");

	let aborted = producer.create_empty(group::Info { start: 5 }).unwrap();
	aborted.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
	producer.modify().unwrap().reclaim_aborted(5);
	assert!(
		!producer.state.read().data.lookup.contains_key(&5),
		"the slot was reclaimed"
	);
	put(&producer, 6, None);
	assert_eq!(drain_ordered(&mut consumer), [6], "group 5 was aborted and reclaimed");

	// Below the first arrival, a feed with no declared start owes nothing.
	let producer = received_producer(None);
	let mut consumer = producer.subscribe(subscription.clone()).ordered();
	put(&producer, 1, None);
	assert_eq!(drain_ordered(&mut consumer), [1]);

	// A declared start owes everything from it.
	let mut producer = received_producer(None);
	let mut consumer = producer.subscribe(subscription).ordered();
	producer.start_at(0).unwrap();
	put(&producer, 1, None);
	assert!(
		drain_ordered(&mut consumer).is_empty(),
		"group 0 is owed from the start"
	);
	put(&producer, 0, None);
	assert_eq!(drain_ordered(&mut consumer), [0, 1]);
}

/// A group the track gives up on comes back as a gap, in key order among the groups, with
/// why; a group already returned is no gap, nor is a key the publisher skipped.
#[test]
#[cfg(feature = "async")]
fn an_ordered_read_reports_what_it_gives_up() {
	let producer = track_producer("test", None);
	let mut ordered = producer.subscribe(replay()).ordered();
	put(&producer, 0, None);
	put(&producer, 3, None);
	producer.drop_groups(1..3);
	producer.skip_groups(4..6);
	put(&producer, 6, None);
	assert_eq!(
		items(&mut ordered),
		["group 0", "gap 1..3 (not found)", "group 3", "group 6", "pending"],
		"a skip is no gap"
	);

	// A group handed out and then cut is read as the failure it is, never reported twice.
	let cut = producer.create_empty(group::Info { start: 7 }).unwrap();
	let Poll::Ready(Ok(Some(Item::Group(read)))) = ordered.poll_next_item(&kio::Waiter::noop()) else {
		panic!("group 7 is ready")
	};
	assert_eq!(read.start, 7);
	cut.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
	assert_eq!(items(&mut ordered), ["pending"]);
}

/// A gap waits behind a group the read still owes below it, and goes out once nothing is
/// owed, or the end comes: every gap below the end is returned before the track ends.
#[test]
#[cfg(feature = "async")]
fn a_gap_waits_behind_what_is_owed_below_it() {
	let producer = received_producer(None);
	let mut ordered = producer.subscribe(Subscription::default().with_max(None)).ordered();
	put(&producer, 0, None);
	put(&producer, 2, None);
	producer.drop_groups(4..5);
	assert_eq!(
		items(&mut ordered),
		["group 0", "pending"],
		"group 1 is owed below the gap"
	);
	put(&producer, 1, None);
	assert_eq!(
		items(&mut ordered),
		["group 1", "group 2", "pending"],
		"group 3 is owed below the gap"
	);
	put(&producer, 3, None);
	assert_eq!(items(&mut ordered), ["group 3", "gap 4..5 (not found)", "pending"]);

	// A copy's drop past the end names nothing: no group exists there, as a relay's reader,
	// which never hears of it past SUBSCRIBE_END, agrees.
	let producer = received_producer(None);
	let mut ordered = producer.subscribe(replay()).ordered();
	put(&producer, 0, None);
	producer.drop_groups(1..2);
	let _producer = producer.finish().unwrap();
	assert_eq!(
		items(&mut ordered),
		["group 0"],
		"the end is clean, with no gap past it"
	);
}

/// A publisher's own drop and end never cross: an end at or below a group it dropped is
/// refused, as is a drop naming a group at or past its end, and neither records anything.
#[test]
#[cfg(feature = "async")]
fn a_local_drop_and_end_never_cross() {
	let producer = track_producer("test", None);
	let requests = producer.requests();
	let mut ordered = producer.subscribe(replay()).ordered();
	put(&producer, 0, None);
	requests.drop_groups(2..3).unwrap();
	for end in [1, 2] {
		assert!(
			matches!(
				producer.clone().finish_at(Position::group(end)),
				Err(Error::ProtocolViolation)
			),
			"an end at {end} sits at or below the drop"
		);
	}
	assert_eq!(producer.state.read().declared(), None, "nothing declared");

	// An end past the drop is the publisher's: the drop is a gap before it.
	producer.clone().finish_at(Position::group(4)).unwrap();
	for groups in [4..5, 6..7, 0..5] {
		assert!(
			matches!(requests.drop_groups(groups.clone()), Err(Error::Closed)),
			"{groups:?} reaches past the end"
		);
	}
	requests.drop_groups(4..4).unwrap();
	requests.drop_groups(1..2).unwrap();
	put(&producer, 3, None);
	assert_eq!(
		items(&mut ordered),
		["group 0", "gap 1..3 (not found)", "group 3"],
		"a refused drop records nothing"
	);

	// A mid-group end's final key is the next group, so its own group may be dropped either
	// way (as archive replay does for a last group that lost frame 0), the next group may not,
	// and a closed track still refuses the drop.
	let mid = Position { group: 2, frame: 3 };
	let producer = track_producer("test", None);
	let requests = producer.requests();
	put(&producer, 0, None);
	requests.drop_groups(2..3).unwrap();
	producer.clone().finish_at(mid).unwrap();
	let producer = track_producer("test", None);
	let requests = producer.requests();
	put(&producer, 0, None);
	producer.clone().finish_at(mid).unwrap();
	requests.drop_groups(2..3).unwrap();
	assert!(matches!(requests.drop_groups(3..4), Err(Error::Closed)));
	producer.clone().abort(Error::Stream(StreamError::Cancel)).unwrap();
	assert!(matches!(requests.drop_groups(3..4), Err(Error::Closed)), "closed");
	requests.drop_groups(1..2).unwrap();
}

/// A publisher whose only group so far is one it gave up, as a replay whose newest stored group
/// was pruned, still reaches the end it declared just past it: the keys below are history a
/// fill answers, which may still raise the largest, and an arrival reader and the largest end
/// once it has.
#[test]
#[cfg(feature = "async")]
fn an_end_past_a_dropped_newest_group_settles_after_its_history() {
	let producer = track_producer("test", None);
	let dynamic = producer.requests();
	let mut subscriber = producer.subscribe(replay().with_range(0..));
	dynamic.drop_groups(2..3).unwrap();
	producer.clone().finish_at(Position::group(3)).unwrap();
	let waiter = kio::Waiter::noop();
	assert_eq!(read_now(&mut subscriber, false), None, "the history is owed");
	let mut largest = producer.consume();
	assert!(
		largest.poll_largest(&waiter).is_pending(),
		"a fill may still raise the largest"
	);
	let fill = dynamic.expect_fill("the history below the drop is asked of a fill");
	assert_eq!((fill.start().group, fill.end()), (0, 2));
	let mut group = fill.accept(1, None).unwrap().expect("a fresh group");
	group.put_unscaled("x");
	group.finish().unwrap();
	fill.drop_groups(0..1);
	assert_eq!(largest.poll_largest(&waiter), Poll::Ready(Some(Position::group(1))));
	assert_eq!(largest.poll_largest(&waiter), Poll::Ready(None));
	assert_eq!(read_now(&mut subscriber, false), Some(Some(1)));
	assert_eq!(read_now(&mut subscriber, false), Some(None), "the reader ends");
	assert!(
		matches!(producer.poll_closed(&waiter), Poll::Ready(Ok(()))),
		"the track settles"
	);
}

/// [`Producer::finish`] ends past the publisher's own highest drop above its newest group,
/// skipping the keys up to it the publisher never produced, so readers end while its
/// `Requests` handle is still held. A fill's miss there moves nothing.
#[test]
#[cfg(feature = "async")]
fn finish_ends_past_its_own_drops() {
	let every = || Subscription::default().with_max(None);
	type Case = (
		&'static str,
		&'static [u64],
		Option<ops::Range<u64>>,
		u64,
		&'static [&'static str],
	);
	let cases: &[Case] = &[
		("no drops", &[0, 1], None, 2, &["group 0", "group 1"]),
		(
			"drops past the newest",
			&[0, 1],
			Some(2..4),
			4,
			&["group 0", "group 1", "gap 2..4 (not found)"],
		),
		(
			"a hole below the drop",
			&[0, 1],
			Some(3..4),
			4,
			&["group 0", "group 1", "gap 3..4 (not found)"],
		),
		("drops only", &[], Some(1..3), 3, &["gap 1..3 (not found)"]),
		("a drop of key 0", &[], Some(0..1), 1, &["gap 0..1 (not found)"]),
		(
			"a drop below the newest",
			&[0, 2],
			Some(1..2),
			3,
			&["group 0", "gap 1..2 (not found)", "group 2"],
		),
	];
	for (name, groups, drops, end, read) in cases.iter().cloned() {
		let producer = track_producer("test", None);
		let requests = producer.requests();
		let mut ordered = producer.subscribe(every()).ordered();
		for key in groups {
			put(&producer, *key, None);
		}
		if let Some(run) = drops {
			requests.drop_groups(run.clone()).unwrap();
		}
		let _finished = producer.clone().finish().unwrap();
		assert_eq!(producer.state.read().declared(), Some(Position::group(end)), "{name}");
		assert_eq!(items(&mut ordered), read, "{name}: ends with the handle held");
	}

	// Fill misses above the newest group retain exact records, but the keys between them the
	// finish skips are skipped, not reported lost.
	let producer = track_producer("test", None);
	let requests = producer.requests();
	let mut ordered = producer.subscribe(every()).ordered();
	put(&producer, 0, None);
	{
		let mut state = producer.modify().unwrap();
		for run in [2..3, 6..7] {
			state.record_lost(run.clone());
			state.drop_groups(run, Hole::Drop);
		}
	}
	requests.drop_groups(8..9).unwrap();
	let _finished = producer.clone().finish().unwrap();
	assert_eq!(
		items(&mut ordered),
		[
			"group 0",
			"gap 2..3 (not found)",
			"gap 6..7 (not found)",
			"gap 8..9 (not found)"
		],
		"only the drops are gaps"
	);

	// A key the finish skipped is never produced: appending there is refused.
	let producer = track_producer("test", None);
	let requests = producer.requests();
	put(&producer, 0, None);
	requests.drop_groups(3..4).unwrap();
	let _finished = producer.clone().finish().unwrap();
	assert!(matches!(producer.append_key(1), Err(Error::Skipped)));

	// A fill's miss past the newest group answers a reader that asked past what the source
	// had, not the publisher: the end stays after the newest group and forgets it.
	let producer = track_producer("test", None);
	let _requests = producer.requests();
	let mut ordered = producer.subscribe(every()).ordered();
	put(&producer, 0, None);
	producer.give_up(3..4, Hole::Drop);
	let _finished = producer.clone().finish().unwrap();
	assert_eq!(producer.state.read().declared(), Some(Position::group(1)));
	assert_eq!(items(&mut ordered), ["group 0"], "the miss is no gap past the end");
}

/// A gap returned is final: a group the publisher creates there afterwards, whether the
/// gap went out alone or below a group the read holds, is never returned after it.
#[test]
#[cfg(feature = "async")]
fn no_group_follows_its_gap() {
	let producer = track_producer("test", None);
	let mut ordered = producer.subscribe(replay()).ordered();
	put(&producer, 0, None);
	producer.drop_groups(1..2);
	assert_eq!(items(&mut ordered), ["group 0", "gap 1..2 (not found)", "pending"]);
	put(&producer, 1, None);
	put(&producer, 2, None);
	assert_eq!(items(&mut ordered), ["group 2", "pending"], "alone");

	let producer = track_producer("test", None);
	let mut ordered = producer.subscribe(replay()).ordered();
	put(&producer, 0, None);
	producer.drop_groups(1..2);
	put(&producer, 3, None);
	let group = |item: Option<Result<Option<Item>>>| match item {
		Some(Ok(Some(Item::Group(group)))) => group.start,
		_ => panic!("a group"),
	};
	assert_eq!(group(ordered.next_item().now_or_never()), 0);
	assert!(
		matches!(ordered.next_item().now_or_never(), Some(Ok(Some(Item::Gap { range, .. }))) if range == (1..2)),
		"the gap goes first, holding group 3"
	);
	put(&producer, 1, None);
	assert_eq!(items(&mut ordered), ["group 3", "pending"], "below a held group");
}

/// A gap returned is told once: a later drop of the same keys, even a final one that would
/// replace a stale report on the wire, is no second gap.
#[test]
#[cfg(feature = "async")]
fn a_gap_is_returned_once() {
	let producer = received_producer(None);
	let budget = Duration::from_millis(50);
	let mut ordered = producer.subscribe(Subscription::default().with_max(budget)).ordered();
	put(&producer, 0, None);
	put(&producer, 2, None);
	assert_eq!(items(&mut ordered), ["group 0", "pending"]);
	// The budget gives up on the group still owed, as stale.
	elapse(&producer, budget);
	assert_eq!(items(&mut ordered), ["gap 1..2 (old)", "group 2", "pending"]);
	producer.drop_groups(1..2);
	put(&producer, 3, None);
	assert_eq!(items(&mut ordered), ["group 3", "pending"]);
}

/// Media-time expiry of an owed group is reported as an old gap before its successor.
#[test]
#[cfg(feature = "async")]
fn a_media_time_gap_is_returned_before_its_successor() {
	let producer = received_producer(Info::timed().with_max_age(Duration::from_millis(500)));
	let mut ordered = producer
		.subscribe(Subscription::default().with_max(Duration::from_millis(500)))
		.ordered();
	put(&producer, 0, Some(0));
	assert_eq!(items(&mut ordered), ["group 0", "pending"]);
	put(&producer, 2, Some(100));
	put(&producer, 3, Some(2_000));
	assert_eq!(items(&mut ordered), ["gap 1..2 (old)", "group 2", "group 3", "pending"]);
}

/// Media-time expiry reports every owed run it passes, however many keys each spans: here a
/// run of 2^40 keys, a group convicted above it, and a second run past that group.
#[test]
#[cfg(feature = "async")]
fn every_owed_run_passed_on_media_time_is_one_gap() {
	let producer = received_producer(Info::timed());
	let mut ordered = producer
		.subscribe(session().with_max(Duration::from_millis(500)))
		.ordered();
	put(&producer, 0, Some(0));
	assert_eq!(items(&mut ordered), ["group 0", "pending"]);
	let far = 1 << 40;
	put(&producer, far, Some(100));
	put(&producer, far + 2, Some(150));
	put(&producer, far + 3, Some(2_000));
	assert_eq!(
		items(&mut ordered),
		[
			format!("gap 1..{} (old)", far + 2),
			format!("group {}", far + 2),
			format!("group {}", far + 3),
			"pending".to_string(),
		]
	);
	assert_eq!(
		ordered.inner.take_stale().groups,
		1,
		"only cached groups count as stale"
	);
}

/// A media-time conviction an ordered read has yet to commit past is judged again: once a
/// widened budget owes the groups again, the read waits for them rather than report them old,
/// and one landing in the convicted run is no part of the gap the conviction would report.
#[test]
#[cfg(feature = "async")]
fn a_widened_budget_takes_back_an_uncommitted_owed_conviction() {
	let budget = Duration::from_millis(50);
	let ranges = |max| {
		let mut both =
			Subscription::default().with_ranges([Range::from(Start::live(max)), Range::from(Start::live(None))]);
		both.placed = [(0, 0), (1, 3)].into();
		both
	};
	let producer = received_producer(None);
	let mut ordered = producer.subscribe(ranges(Some(budget))).ordered();
	put(&producer, 0, None);
	put(&producer, 4, None);
	assert_eq!(items(&mut ordered), ["group 0", "pending"]);
	// Groups 1 and 2 go stale under their budget, but the read still waits on group 3.
	elapse(&producer, budget);
	assert_eq!(items(&mut ordered), ["pending"], "group 3 is owed without a limit");
	ordered.update(ranges(None)).unwrap();
	put(&producer, 3, None);
	assert_eq!(
		items(&mut ordered),
		["pending"],
		"the widened budget owes 1 and 2 again"
	);
	put(&producer, 1, None);
	assert_eq!(items(&mut ordered), ["group 1", "pending"]);
	assert_eq!(ordered.inner.take_stale().groups, 0, "group 1 is no stale skip");
	put(&producer, 2, None);
	assert_eq!(items(&mut ordered), ["group 2", "group 3", "group 4", "pending"]);
}

/// A drop found while a higher gap waits for the groups below it goes out first, in key order,
/// and a skip leaves the waiting one: every drop is final, and the wire carries no skip over
/// one.
#[test]
#[cfg(feature = "async")]
fn a_lower_drop_found_late_goes_before_a_buffered_gap() {
	for skipped in [false, true] {
		let producer = received_producer(None);
		let mut ordered = producer.subscribe(Subscription::default().with_max(None)).ordered();
		put(&producer, 0, None);
		put(&producer, 2, None);
		producer.drop_groups(4..8);
		assert_eq!(items(&mut ordered), ["group 0", "pending"]);
		if skipped {
			producer.skip_groups(5..7);
		}
		producer.drop_groups(1..2);
		assert_eq!(items(&mut ordered), ["gap 1..2 (not found)", "group 2", "pending"]);
		put(&producer, 3, None);
		assert_eq!(items(&mut ordered), ["group 3", "gap 4..8 (not found)", "pending"]);
	}
}

/// A group landing after the read passed its key is given up as old, since the read never
/// goes back; the group it was passed for is no gap.
#[test]
#[cfg(feature = "async")]
fn a_cached_group_the_seek_passes_as_stale_is_a_gap() {
	let producer = received_producer(None);
	put(&producer, 0, None);
	put(&producer, 1, None);
	elapse(&producer, Duration::from_millis(100));
	put(&producer, 2, None);
	let budget = Duration::from_millis(50);
	let mut ordered = producer.subscribe(Subscription::default().with_max(budget)).ordered();
	assert_eq!(items(&mut ordered), ["gap 0..1 (old)", "group 1", "group 2", "pending"]);
}

/// An ordered read whose bounded window runs out past a group it stepped over as stale
/// reports that gap before its end, and counts it: passing the end gives the group up.
#[test]
#[cfg(feature = "async")]
fn an_ordered_read_ended_past_a_stale_group_reports_it_first() {
	let producer = track_producer("test", Info::timed().with_max_age(Duration::from_millis(50)));
	elapse(&producer, Duration::ZERO);
	let mut group = producer.create_empty(group::Info { start: 0 }).unwrap();
	group.put_at(0, "x");
	group.finish_at(10).unwrap();
	// The publisher judges against the edge beyond the bounded reader.

	put(&producer, 100, Some(100));
	producer.skip_groups(1..100);
	let mut ordered = producer.subscribe(within(Duration::from_millis(50), 49)).ordered();
	assert_eq!(items(&mut ordered), ["gap 0..1 (old)"]);
	assert!(matches!(ordered.next_item().now_or_never(), Some(Ok(None))));
}

/// A gap says when the latest group it gives up landed: one the read passed as stale, and
/// none for keys that never came.
#[test]
#[cfg(feature = "async")]
fn a_gap_reports_when_what_it_gives_up_landed() {
	fn landed(ordered: &mut Ordered) -> Vec<(String, Option<crate::clock::Instant>)> {
		let mut items = Vec::new();
		while let Some(next) = ordered.next_item().now_or_never() {
			match next.unwrap() {
				Some(Item::Group(group)) => items.push((format!("group {}", group.start), None)),
				Some(Item::Gap { range, landed, .. }) => items.push((format!("gap {range:?}"), landed)),
				None => break,
			}
		}
		items
	}

	let producer = received_producer(None);
	let first = producer.broadcast.pool.now_wall();
	put(&producer, 0, None);
	put(&producer, 1, None);
	elapse(&producer, Duration::from_millis(100));
	put(&producer, 2, None);
	let mut ordered = producer
		.subscribe(Subscription::default().with_max(Duration::from_millis(50)))
		.ordered();
	producer.drop_groups(3..4);
	put(&producer, 4, None);
	assert_eq!(
		landed(&mut ordered),
		[
			("gap 0..1".to_string(), Some(first)),
			("group 1".to_string(), None),
			("group 2".to_string(), None),
			("gap 3..4".to_string(), None),
			("group 4".to_string(), None),
		],
		"group 0 landed before it went stale, and group 3 never did"
	);
}

/// A final drop replaces the part of a stale gap it covers while that gap still waits, so
/// the buffered gaps never overlap: the stale run keeps what lies either side of it.
#[test]
#[cfg(feature = "async")]
fn a_buffered_gap_gives_way_to_what_replaces_it() {
	let producer = received_producer(None);
	let mut ordered = producer.subscribe(replay()).ordered();
	ordered.gaps.insert(4, (8, Hole::superseded()));
	ordered.forget_gaps(5..7);
	ordered.gaps.insert(5, (7, Hole::Drop));
	let held: Vec<_> = ordered.gaps.iter().map(|(start, (end, _))| (*start, *end)).collect();
	assert_eq!(held, [(4, 5), (5, 7), (7, 8)]);
	ordered.forget_gaps(0..100);
	assert!(ordered.gaps.is_empty());
}

/// A range moved after a gap went out ahead of a group read applies to what is buffered: a
/// held group it excludes comes back once it widens, or is passed by a raised floor, and a
/// waiting gap returns the part it covers, the rest staying for it to widen over.
#[test]
#[cfg(feature = "async")]
fn a_range_moved_after_a_gap_applies_to_what_is_buffered() {
	use std::ops::Bound::{Excluded, Included, Unbounded};
	type Bounds = (std::ops::Bound<u64>, std::ops::Bound<u64>);
	type Moves<'a> = &'a [(Bounds, &'a [&'a str])];
	let all: Bounds = (Unbounded, Unbounded);
	let to = |end| (Unbounded, Excluded(end));
	// Groups held, then each range and what it returns. Groups 0..2 and 3..6 are dropped
	// where not held.
	let cases: &[(&[u64], Moves)] = &[
		(
			&[2],
			&[
				(to(2), &["pending"]),
				(to(4), &["group 2", "gap 3..4 (not found)", "pending"]),
				(all, &["gap 4..6 (not found)", "pending"]),
			],
		),
		(
			&[2],
			&[
				((Included(4), Excluded(5)), &["gap 4..5 (not found)", "pending"]),
				(all, &["gap 3..4 (not found)", "gap 5..6 (not found)", "pending"]),
			],
		),
		(&[2, 3], &[((Included(3), Unbounded), &["group 3", "pending"])]),
	];
	for (held, moves) in cases {
		let producer = track_producer("test", None);
		let mut ordered = producer.subscribe(replay()).ordered();
		for key in *held {
			put(&producer, *key, None);
		}
		producer.drop_groups(0..2);
		if held.len() == 1 {
			producer.drop_groups(3..6);
		}
		let first = ordered.next_item().now_or_never().expect("ready").unwrap().unwrap();
		assert!(matches!(first, Item::Gap { range, .. } if range == (0..2)));
		for (range, returned) in *moves {
			ordered.set_range(*range);
			assert_eq!(items(&mut ordered), *returned, "{held:?} moved to {range:?}");
		}
	}
}

/// A gap is clipped to what the reader asked for.
#[test]
#[cfg(feature = "async")]
fn a_gap_is_clipped_to_the_reader_range() {
	let producer = track_producer("test", None);
	let mut ordered = producer.subscribe(replay()).ordered().with_range(2..4);
	producer.drop_groups(0..6);
	put(&producer, 5, None);
	assert_eq!(items(&mut ordered), ["gap 2..4 (not found)", "pending"]);
}

/// `next_group` passes over every gap `next_item` reports, trailing ones included, and ends
/// where it does.
#[test]
#[cfg(feature = "async")]
fn next_group_passes_the_gaps_next_item_reports() {
	let mut producer = track_producer("test", None);
	let mut every = producer.subscribe(replay()).ordered();
	let mut groups = producer.subscribe(replay()).ordered();
	put(&producer, 2, None);
	put(&producer, 4, None);
	producer.drop_groups(0..2);
	producer.drop_groups(3..4);
	producer.drop_groups(5..7);
	producer.finish_at(Position::group(7)).unwrap();
	assert_eq!(
		items(&mut every),
		[
			"gap 0..2 (not found)",
			"group 2",
			"gap 3..4 (not found)",
			"group 4",
			"gap 5..7 (not found)",
		]
	);
	let mut read = Vec::new();
	while let Some(group) = groups.next_group().now_or_never().expect("ready").unwrap() {
		read.push(group.start);
	}
	assert_eq!(read, [2, 4]);
}

/// The wait follows the reader's budget: a zero budget waits for nothing, a budget
/// narrowed mid-wait ends it, and an unbounded one waits until the hole resolves.
#[test]
#[cfg(feature = "async")]
fn next_group_waits_on_an_owed_group_within_the_budget() {
	let producer = received_producer(None);
	let mut consumer = producer.subscribe(Subscription::default()).ordered();
	put(&producer, 0, None);
	assert_eq!(drain_ordered(&mut consumer), [0]);
	put(&producer, 2, None);
	assert_eq!(drain_ordered(&mut consumer), [2], "a zero budget waits for nothing");

	let producer = received_producer(None);
	let mut consumer = producer.subscribe(replay()).ordered();
	put(&producer, 0, None);
	put(&producer, 2, None);
	assert_eq!(drain_ordered(&mut consumer), [0]);
	consumer.control().update(Subscription::default()).unwrap();
	assert_eq!(drain_ordered(&mut consumer), [2], "the narrowed budget gave up");

	let producer = received_producer(None);
	producer.proven();
	let mut consumer = producer.subscribe(Subscription::default().with_max(None)).ordered();
	put(&producer, 0, None);
	put(&producer, 2, None);
	assert_eq!(drain_ordered(&mut consumer), [0]);
	elapse(&producer, Duration::from_secs(3600));
	assert!(
		drain_ordered(&mut consumer).is_empty(),
		"no deadline on a proven copy, however long"
	);
	put(&producer, 1, None);
	assert_eq!(drain_ordered(&mut consumer), [1, 2]);

	// A wire that never names a start gives a hole up a grace after it is late, however
	// unbounded the budget.
	let producer = received_producer(None);
	let mut consumer = producer.subscribe(Subscription::default().with_max(None)).ordered();
	put(&producer, 0, None);
	put(&producer, 2, None);
	assert_eq!(drain_ordered(&mut consumer), [0]);
	elapse(&producer, ledger::GRACE - Duration::from_millis(1));
	assert!(drain_ordered(&mut consumer).is_empty(), "within the grace");
	elapse(&producer, Duration::from_millis(1));
	assert_eq!(drain_ordered(&mut consumer), [2], "the grace gave up");
}

#[test]
fn ordered_next_skip_reports_in_order_interrupted_late_and_trailing_skips() {
	let mut producer = track_producer("test", Info::timed());
	let requests = producer.requests();
	let mut ordered = producer.subscribe(replay().ordered(Order::Ascending)).ordered();
	let waiter = kio::Waiter::noop();

	let drain_skips = |ordered: &mut Ordered| {
		let mut skips = Vec::new();
		while let Poll::Ready(Some(run)) = ordered.poll_next_skip(&waiter) {
			skips.push(run);
		}
		skips
	};

	// Group 0, then a hole with skip 1..3, drop 3..5, skip 5..7, then group 7.
	write_group(&producer, 0);
	requests.skip_groups(1..3);
	requests.drop_groups(3..5).unwrap();
	requests.skip_groups(5..7);
	write_group(&producer, 7);

	assert_eq!(drain_skips(&mut ordered), [1..3, 5..7]);
	assert!(ordered.poll_next_skip(&waiter).is_pending());

	// The key-ordered stream keeps its items: groups and the drop gap only, never skips.
	assert!(matches!(ordered.poll_next_item(&waiter), Poll::Ready(Ok(Some(Item::Group(g)))) if g.start == 0));
	assert!(matches!(
		ordered.poll_next_item(&waiter),
		Poll::Ready(Ok(Some(Item::Gap {
			range,
			error: Error::Stream(StreamError::NotFound),
			..
		}))) if range == (3..5)
	));
	assert!(matches!(ordered.poll_next_item(&waiter), Poll::Ready(Ok(Some(Item::Group(g)))) if g.start == 7));
	assert!(ordered.poll_next_item(&waiter).is_pending());

	// Late skip replaces the already-reported drop 3..5 below cursor 8: never re-enters
	// poll_next_item, and arrives on poll_next_skip without repeating 1..3 or 5..7.
	requests.skip_groups(3..5);
	assert!(ordered.poll_next_item(&waiter).is_pending());
	assert_eq!(drain_skips(&mut ordered), std::slice::from_ref(&(3..5)));
	assert!(ordered.poll_next_skip(&waiter).is_pending());

	// Adjacent skips yield only the newly skipped part.
	requests.skip_groups(8..10);
	assert_eq!(drain_skips(&mut ordered), std::slice::from_ref(&(8..10)));
	requests.skip_groups(10..12);
	assert_eq!(drain_skips(&mut ordered), std::slice::from_ref(&(10..12)));

	// Trailing skip before a declared end is drained before poll_next_skip ends with None.
	requests.skip_groups(12..15);
	// A skip past the declared end is clipped out once the end is known.
	requests.skip_groups(20..25);
	producer.finish_at(Position::group(15)).unwrap();
	assert_eq!(drain_skips(&mut ordered), std::slice::from_ref(&(12..15)));
	assert!(
		ordered.poll_next_skip(&waiter).is_pending(),
		"Producer keeps track open"
	);
	drop(requests);
	drop(producer);
	assert_eq!(ordered.poll_next_skip(&waiter), Poll::Ready(None));
}

#[test]
fn ordered_next_skip_clips_to_ranges_and_wakes_on_widening() {
	let producer = track_producer("test", Info::timed());
	let requests = producer.requests();
	write_group(&producer, 0);
	requests.skip_groups(1..5);
	write_group(&producer, 10);
	requests.skip_groups(11..15);
	write_group(&producer, 20);

	let narrow = Subscription::default().with_ranges([Range {
		start: Start::Time(10),
		end: Some(15),
		order: Order::Ascending,
		..Default::default()
	}]);
	let mut ordered = producer.subscribe(narrow).ordered();
	let waiter = kio::Waiter::noop();

	assert_eq!(ordered.poll_next_skip(&waiter), Poll::Ready(Some(11..15)));
	assert!(ordered.poll_next_skip(&waiter).is_pending());

	// Widening the ranges exposes 1..5 without repeating 11..15.
	ordered.update(replay().ordered(Order::Ascending)).unwrap();
	assert_eq!(ordered.poll_next_skip(&waiter), Poll::Ready(Some(1..5)));
	assert!(ordered.poll_next_skip(&waiter).is_pending());
}

#[test]
#[cfg(feature = "async")]
fn ordered_next_skip_alone_resolves_time_start_via_fill() {
	let producer = track_producer("test", Info::timed());
	let requests = producer.requests();
	write_group(&producer, 20);
	requests.skip_groups(11..15);

	let from = Subscription::default()
		.with_ranges([Range {
			start: Start::Time(15),
			end: None,
			order: Order::Ascending,
			..Default::default()
		}])
		.with_max(None);
	let mut ordered = producer.subscribe(from).ordered();
	let (flag, waiter) = Flag::waiter();

	// Polling only `poll_next_skip` (never reading media) must still drive `look_up` and request
	// the time-start fill instead of stalling forever on skips below `15`.
	assert!(ordered.poll_next_skip(&waiter).is_pending());
	flag.take();
	let fill = requests.expect_fill("poll_next_skip must request the time-start fill");
	assert!(fill.is_time_start());
	assert_eq!(fill.start().group, 15);

	// Answering with an open group below `15` moves the lookup to its probe stage; finishing the
	// group places the anchor at `10` and wakes the parked `poll_next_skip` waiter.
	let mut group = fill.accept(10, None).unwrap().expect("fresh group");
	group.put_at(10, "x");
	drop(fill);
	assert!(flag.take(), "fill answer wakes poll_next_skip");
	assert!(ordered.poll_next_skip(&waiter).is_pending());
	flag.take();

	group.finish().unwrap();
	assert!(flag.take(), "placing the probed group wakes poll_next_skip");
	assert_eq!(ordered.poll_next_skip(&waiter), Poll::Ready(Some(11..15)));
	assert!(ordered.poll_next_skip(&waiter).is_pending());
}

#[test]
#[cfg(feature = "async")]
fn ordered_next_skip_alone_resolves_received_open_group_anchor() {
	enum Place {
		Frame,
		Finish,
		FinishAt,
	}
	for place in [Place::Frame, Place::Finish, Place::FinishAt] {
		let producer = track_producer("test", Info::timed());
		producer.received();
		producer.anchored();
		let mut group = producer.create_empty(group::Info { start: 1000 }).unwrap();
		group.put_at(1000, "x");
		// Only observe skips below the time, which become readable once the group places it.
		producer.skip_groups(1001..1501);

		let from = Subscription::default()
			.with_ranges([Range {
				start: Start::Time(1500),
				end: None,
				order: Order::Ascending,
				..Default::default()
			}])
			.with_max(None);
		let mut ordered = producer.subscribe(from).with_range(..1500).ordered();
		let (flag, waiter) = Flag::waiter();

		// Calling only `poll_next_skip` must register placement wakeups on the already-open group.
		assert!(ordered.poll_next_skip(&waiter).is_pending());
		flag.take();

		let _finished = match place {
			Place::Frame => {
				group.put_at(1600, "x");
				None
			}
			Place::Finish => Some(group.finish().unwrap()),
			Place::FinishAt => Some(group.finish_at(1001).unwrap()),
		};
		assert!(flag.take(), "placing the time anchor wakes poll_next_skip");
		assert_eq!(ordered.poll_next_skip(&waiter), Poll::Ready(Some(1001..1500)));
		assert!(ordered.poll_next_skip(&waiter).is_pending());
	}
}

#[test]
#[cfg(feature = "async")]
fn ordered_next_skip_alone_resolves_received_open_group_anchor_through_nested_fronts() {
	let inner_routes = super::super::super::resume::Producer::new();
	let inner =
		RouteRequest::new(Arc::new(broadcast::Info::default()), "video", inner_routes.consume()).accept(Info::timed());

	let outer_routes = super::super::super::resume::Producer::new();
	let outer =
		RouteRequest::new(Arc::new(broadcast::Info::default()), "video", outer_routes.consume()).accept(Info::timed());

	let track = track_producer("video", Info::timed());
	track.received();
	track.anchored();
	let mut group = track.create_empty(group::Info { start: 1000 }).unwrap();
	group.put_at(1000, "x");
	track.skip_groups(1001..1501);

	inner_routes.serve(track.consume());
	outer_routes.serve(inner.consume());

	let from = Subscription::default()
		.with_ranges([Range {
			start: Start::Time(1500),
			end: None,
			order: Order::Ascending,
			..Default::default()
		}])
		.with_max(None);
	let mut ordered = outer.consume().subscribe_now(from).with_range(..1500).ordered();
	let (flag, waiter) = Flag::waiter();

	// Polling only `poll_next_skip` through nested fronts must still recurse into the inner front's
	// ready copy and register placement wakeups on the already-open group.
	assert!(ordered.poll_next_skip(&waiter).is_pending());
	flag.take();

	group.put_at(1600, "x");
	assert!(
		flag.take(),
		"placing the time anchor through nested fronts wakes poll_next_skip"
	);
	assert_eq!(ordered.poll_next_skip(&waiter), Poll::Ready(Some(1001..1500)));
	assert!(ordered.poll_next_skip(&waiter).is_pending());
}

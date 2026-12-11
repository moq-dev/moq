use super::*;
use crate::frame;
use crate::frame::Frame;
use crate::test_tracing::count_drop_warnings;
use std::time::Duration;

mod kept;

/// Mint a track for tests with a default parent broadcast, since tracks are
/// normally born from a [`broadcast::Producer`]. `None` is an untimed track with no
/// publisher max age.
fn track_producer(name: impl Into<Arc<str>>, info: impl Into<Option<Info>>) -> Producer {
	let info = info.into().unwrap_or_else(|| Info::default().with_max_age(None));
	Producer::new(Arc::new(broadcast::Info::default()), name, info)
}

/// A group a cursor admits is owed to it before the cursor picks it up, and to nobody once
/// the cursor took it and let it go.
#[test]
fn a_group_a_cursor_waits_for_is_owed_until_taken_and_left() {
	let producer = track_producer("test", Info::timed());
	let mut subscriber = producer.subscribe(Subscription::default().with_ranges([Range::groups(1..2)]));
	let mut group = producer.create_empty(group::Info { start: 1 }).unwrap();
	group
		.write_frame(Frame::new(Timestamp::from_millis(1).unwrap(), b"x".as_slice()))
		.unwrap();
	assert_eq!(
		producer.owed_groups(0..3).len(),
		1,
		"the cursor has not picked it up yet"
	);

	let Poll::Ready(Ok(Some(taken))) = subscriber.poll_recv_group(&kio::Waiter::noop()) else {
		panic!("the cursor never took the group");
	};
	assert_eq!(producer.owed_groups(0..3).len(), 1, "its reader holds it");
	drop(taken);
	assert!(producer.owed_groups(0..3).is_empty(), "its reader left");
}

/// A finished group is owed to nobody, though a reader still holds it: nothing more
/// arrives for it.
#[test]
fn a_finished_group_is_owed_to_nobody() {
	let producer = track_producer("test", Info::timed());
	let mut group = producer.create_empty(group::Info { start: 1 }).unwrap();
	group
		.write_frame(Frame::new(Timestamp::from_millis(1).unwrap(), b"x".as_slice()))
		.unwrap();
	let _reader = group.consume();
	assert_eq!(producer.owed_groups(0..3).len(), 1, "its reader holds it");
	group.finish().unwrap();
	assert!(producer.owed_groups(0..3).is_empty(), "it finished");
}

/// The runs of a range outside every whole group's span: a span that reaches past the
/// range's end leaves nothing of it, rather than a range read backwards.
#[test]
fn outside_spans_stops_at_a_span_past_the_range() {
	let producer = Producer::new(Arc::new(broadcast::Info::default()), "test", Info::timed());
	let mut group = producer.create_empty(group::Info { start: 10 }).unwrap();
	group
		.write_frame(Frame::new(Timestamp::from_millis(10).unwrap(), b"x".as_slice()))
		.unwrap();
	group.finish_at(20).unwrap();
	let state = producer.state.read();
	assert_eq!(state.outside_spans(15..16), Vec::<ops::Range<u64>>::new());
	assert_eq!(state.outside_spans(0..25), vec![0..11, 20..25]);
}

#[test]
fn drop_changes_follow_split_coalesced_and_recreated_runs() {
	let producer = track_producer("test", Info::default());
	let indexed = || {
		let state = producer.state.read();
		let mut changed: Vec<_> = state.drops.changes.since(0).collect();
		changed.sort_by_key(|run| run.start);
		let current: Vec<_> = state.drops.map.iter().map(|(run, _)| run.clone()).collect();
		assert_eq!(changed, current, "one change entry per current drop run");
	};
	producer.drop_groups(10..20);
	producer.drop_groups(20..30);
	indexed();
	producer.drop_groups(15..25);
	indexed();
	// Still arriving, so the next drop ends it and covers it again.
	let _recreated = producer.create_empty(group::Info { start: 17 }).unwrap();
	indexed();
	producer.drop_groups(14..26);
	indexed();
	assert_eq!(
		producer.state.read().drops.changes.since(0).collect::<Vec<_>>(),
		vec![10..30]
	);
}

proptest::proptest! {
	/// The times a track reports unplaced are only those its `containing` can't place, but
	/// for the ones a copy's reported time starts place, after each step: through groups
	/// arriving and leaving, and every way keys are given up. A time it leaves out lies
	/// between two held groups, which the window tries each time.
	#[test]
	fn unplaced_holds_only_what_containing_cant_place(
		ops in proptest::collection::vec((0u8..6, 0u64..40, 1u64..8), 0..24),
		wire: bool,
		starts in proptest::collection::vec((0u64..48, proptest::option::of(0u64..48)), 0..3),
	) {
		let producer = track_producer("test", Info::default());
		if wire {
			producer.received();
			producer.anchored();
			producer.time_starts(starts.iter().copied());
		}
		// Answered under the widest budget, every reported start places its time.
		let reported: BTreeSet<u64> = starts.iter().map(|(time, _)| *time).collect();
		let check = |producer: &Producer| -> std::result::Result<(), proptest::test_runner::TestCaseError> {
			let state = producer.state.read();
			let unplaced = state.unplaced().expect("a track always tells");
			let held = |range: ops::Range<u64>| state.lookup.range(range).next().is_some();
			for time in (0..64).chain([u64::MAX - 1, u64::MAX]) {
				let inside = unplaced.runs.iter().any(|run| run.contains(&time));
				let unknown = state.containing(time, Duration::MAX) == Containing::Unknown;
				if wire && reported.contains(&time) {
					proptest::prop_assert!(!unknown, "a reported start places {}", time);
				} else if inside {
					proptest::prop_assert!(unknown, "{} is unplaced but placed", time);
				} else if unknown {
					let between = held(0..time) && time.checked_add(1).is_some_and(|next| held(next..u64::MAX));
					proptest::prop_assert!(wire && between, "{} is left out", time);
				}
			}
			Ok(())
		};
		check(&producer)?;
		for (op, start, len) in ops {
			let groups = start..start + len;
			match op {
				0 => producer.drop_groups(groups),
				1 => producer.skip_groups(groups),
				2 => drop(producer.create_empty(group::Info { start })),
				3 => producer.modify().unwrap().forget_drops(groups),
				// Evict the first group held from `start`, as expiry does.
				4 => {
					let held = producer.state.read().lookup.range(start..).next().map(|(&key, _)| key);
					if let Some(key) = held {
						producer.modify().unwrap().evict_group(key, group::Abort::Evicted);
					}
				}
				// A group at the last key that can start one, past every time but the last.
				_ => drop(producer.create_empty(group::Info { start: u64::MAX - 1 })),
			}
			check(&producer)?;
		}
	}

	/// The coalesced drop set answers coverage as a walk of the drop runs would, through
	/// every way a run is given up, split, replaced, or forgotten.
	#[test]
	fn dropped_cover_matches_a_walk_of_the_drops(
		ops in proptest::collection::vec((0u8..5, 0u64..40, 1u64..8), 1..40),
		probes in proptest::collection::vec((0u64..48, 0u64..48), 16),
	) {
		let producer = track_producer("test", Info::default());
		for (op, start, len) in ops {
			let groups = start..start + len;
			match op {
				0 => producer.drop_groups(groups),
				1 => producer.drop_groups(groups),
				4 => {
					producer.give_up(groups, Hole::stale(Duration::from_millis(500)));
				}
				2 => producer.skip_groups(groups),
				_ => producer.modify().unwrap().forget_drops(groups),
			}
			let state = producer.state.read();
			let mut union = RangeSet::new();
			for (run, _) in state.drops.map.iter() {
				union.insert(run.clone());
			}
			proptest::prop_assert_eq!(&union, &state.drops.keys);
			let mut gone = RangeSet::new();
			for (run, hole) in state.drops.map.iter() {
				if hole.stale_budget().is_none() {
					gone.insert(run.clone());
				}
			}
			proptest::prop_assert_eq!(&gone, &state.drops.gone);
			for &(start, len) in &probes {
				let keys = start..start + len;
				let walk = |kind: &dyn Fn(&Hole) -> bool| {
					if keys.is_empty() {
						return true;
					}
					let mut at = keys.start;
					for (run, hole) in state.drops.map.overlapping(&keys) {
						if !kind(hole) || run.start > at {
							return false;
						}
						at = run.end;
					}
					at >= keys.end
				};
				proptest::prop_assert_eq!(state.dropped_cover(keys.clone()), walk(&|_| true));
				proptest::prop_assert_eq!(
					state.gone_cover(keys.clone()),
					walk(&|hole| hole.stale_budget().is_none())
				);
				for budget in [Duration::from_millis(50), Duration::from_secs(5)] {
					proptest::prop_assert_eq!(
						state.given_up_for(keys.clone(), budget),
						walk(&|hole| hole.stale_budget().is_none_or(|stale| budget <= stale))
					);
				}
				proptest::prop_assert_eq!(state.never_produced(keys.clone()), walk(&|hole| *hole == Hole::Skip));
			}
		}
	}
}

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

	assert!(producer.state.read().drops.map.iter().next().is_none());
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
			producer.state.read().drops.map.iter().next().is_none(),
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
	assert!(state.drops.map.iter().next().is_none());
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
		assert!(state.drops.map.iter().next().is_none());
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

/// Let `duration` pass on the cache pool `producer`'s groups charge into.
fn elapse(producer: &Producer, duration: Duration) {
	producer.broadcast.pool.step(duration);
}

#[test]
fn a_missing_group_uses_the_subscription_grace() {
	let producer = track_producer("test", None);
	producer.received();
	let budget = Duration::from_millis(50);
	let _sub = producer.subscribe(Subscription::default().with_max(budget));
	let feed = producer.consume();
	let waiter = kio::Waiter::noop();
	producer
		.create_empty(group::Info { start: 1 })
		.unwrap()
		.finish()
		.unwrap();
	assert!(feed.poll_group(0, &waiter).is_pending());
	assert!(feed.poll_group(u64::MAX, &waiter).is_pending());
	elapse(&producer, budget / 2);
	assert!(feed.poll_group(0, &waiter).is_pending());
	elapse(&producer, budget / 2);
	assert!(matches!(feed.poll_group(0, &waiter), Poll::Ready(Ok(None))));
}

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

/// A bounded replay window for tests whose subject requires every buffered group.
fn replay() -> Subscription {
	Subscription::default().with_max(Duration::from_secs(30))
}

/// Every group still within `max` of the live edge, through the one starting at `last` or
/// onward for `None`: a live join reaching back past every group.
fn within(max: Duration, last: impl Into<Option<u64>>) -> Subscription {
	Subscription::default().with_ranges([Range {
		start: Start::within(max),
		end: last.into(),
		..Default::default()
	}])
}

/// Helper: [`replay`]'s budget, joining live at the latest group.
fn live_join() -> Subscription {
	replay().with_ranges([Range::from(Start::Live {
		min: Some(Duration::ZERO),
		max: Some(Duration::from_secs(30)),
	})])
}

/// Helper: count live cached groups in state.
fn live_groups(state: &TrackState) -> usize {
	state.lookup.len()
}

/// Helper: the position of the first arrival entry still held, or the next one's.
fn first_arrival(state: &TrackState) -> usize {
	state.arrival.front().map_or(state.next_arrival, |entry| entry.at)
}

/// Helper: get the key of the first live group in arrival order.
fn first_live_key(state: &TrackState) -> u64 {
	state
		.arrival
		.iter()
		.find(|entry| state.is_current(entry.key, entry.stamp))
		.map(|entry| entry.key)
		.unwrap()
}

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
	impl futures::task::ArcWake for Flag {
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
	let waiter = kio::Waiter::new(futures::task::waker(flag.clone()));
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

/// Wakes record that a parked poll was woken.
struct Flag(std::sync::atomic::AtomicBool);

impl futures::task::ArcWake for Flag {
	fn wake_by_ref(flag: &Arc<Self>) {
		flag.0.store(true, std::sync::atomic::Ordering::SeqCst);
	}
}

impl Flag {
	fn waiter() -> (Arc<Self>, kio::Waiter) {
		let flag = Arc::new(Self(Default::default()));
		let waiter = kio::Waiter::new(futures::task::waker(flag.clone()));
		(flag, waiter)
	}

	fn take(&self) -> bool {
		self.0.swap(false, std::sync::atomic::Ordering::SeqCst)
	}
}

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

/// Write group `key` with `frames` frames, left open.
fn framed(producer: &Producer, key: u64, frames: usize) -> group::Producer {
	let mut group = producer.create_empty(group::Info { start: key }).unwrap();
	for _ in 0..frames {
		group
			.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), &b"x"[..]))
			.unwrap();
	}
	group
}

/// Every group a reader hands out with the frame indices it reads, until one would block.
/// What an ordered read returns until it ends, as `group 2` or `gap 1..2 (error)`.
#[cfg(feature = "async")]
fn items(ordered: &mut Ordered) -> Vec<String> {
	let mut items = Vec::new();
	while let Some(next) = ordered.next_item().now_or_never() {
		match next {
			Ok(Some(Item::Group(group))) => items.push(format!("group {}", group.start)),
			Ok(Some(Item::Gap { range, error, .. })) => items.push(format!("gap {range:?} ({error})")),
			Ok(None) => return items,
			Err(err) => {
				items.push(format!("error ({err})"));
				return items;
			}
		}
	}
	items.push("pending".to_string());
	items
}

/// An ordered read that expects no gap, as the groups it returns.
fn read_groups(mut next: impl FnMut(&kio::Waiter) -> Poll<Result<Option<group::Consumer>>>) -> Vec<(u64, Vec<u64>)> {
	let noop = kio::Waiter::noop();
	let mut groups = Vec::new();
	while let Poll::Ready(group) = next(&noop) {
		let Some(mut group) = group.unwrap() else { break };
		let mut frames = Vec::new();
		loop {
			let index = group.index();
			match group.poll_read_frame(&noop) {
				Poll::Ready(Ok(Some(_))) => frames.push(index),
				Poll::Ready(Ok(None)) => break,
				res => panic!("group {} read {res:?}", group.start),
			}
		}
		groups.push((group.start, frames));
	}
	groups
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

/// A time end between two created groups ends neither read while the track's own
/// publisher may still create a key below it, even once it created a group past it: a
/// relayed read waits the same. Once it skips the keys left, both end (see the next test for
/// an appending publisher, which skips them as it goes).
#[test]
fn a_time_end_between_created_groups_waits_for_the_keys_below_it() {
	let producer = track_producer("test", None);
	// Held, so the publisher may still create a key below its newest group.
	let _requests = producer.requests();
	let range = Range {
		start: crate::track::Start::Time(1_500),
		end: Some(1_999),
		..Default::default()
	};
	let bounded = || producer.subscribe(replay().with_ranges([range]));
	let mut ordered = bounded().ordered();
	let mut arrival = bounded();
	let _first = framed(&producer, 1_000, 1).finish().unwrap();
	let noop = kio::Waiter::noop();
	assert!(matches!(ordered.poll_next_group(&noop), Poll::Ready(Ok(Some(group))) if group.start == 1_000));
	assert!(matches!(arrival.poll_recv_group(&noop), Poll::Ready(Ok(Some(group))) if group.start == 1_000));

	let _past = framed(&producer, 2_000, 1).finish().unwrap();
	assert!(ordered.poll_next_group(&noop).is_pending(), "1001 may still be created");
	assert!(arrival.poll_recv_group(&noop).is_pending(), "1500 may still be created");
	let _between = framed(&producer, 1_500, 1).finish().unwrap();
	assert!(matches!(arrival.poll_recv_group(&noop), Poll::Ready(Ok(Some(group))) if group.start == 1_500));
	assert!(ordered.poll_next_group(&noop).is_pending(), "1001 may still be created");

	producer.skip_groups(1_001..1_500);
	producer.skip_groups(1_501..2_000);
	// A live waiter, since the skip settles the fill the reader asked as it polls.
	let woken = Arc::new(std::sync::atomic::AtomicBool::new(false));
	let waiter = kio::Waiter::new(futures::task::waker(Arc::new(FlagWake(woken))));
	assert!(matches!(ordered.poll_next_group(&waiter), Poll::Ready(Ok(Some(group))) if group.start == 1_500));
	assert!(matches!(ordered.poll_next_group(&noop), Poll::Ready(Ok(None))));
	assert!(matches!(arrival.poll_recv_group(&noop), Poll::Ready(Ok(None))));
}

/// An appending publisher says it will not go back, so the starts between its groups are
/// skipped and a time end between two of them ends a read in either order at once.
#[test]
fn a_time_end_between_appended_groups_ends_either_read() {
	let producer = track_producer("test", None);
	for key in [1_000, 2_000] {
		let mut group = producer.append_empty(crate::Timestamp::unscaled(key)).unwrap();
		group
			.write_frame(Frame::new(crate::Timestamp::unscaled(key), &b"x"[..]))
			.unwrap();
		group.finish().unwrap();
	}
	let range = Range {
		start: crate::track::Start::Time(1_500),
		end: Some(1_999),
		..Default::default()
	};
	let bounded = || producer.subscribe(replay().with_ranges([range]));
	let want = vec![(1_000, vec![0])];
	let mut arrival = bounded();
	assert_eq!(read_groups(|waiter| arrival.poll_recv_group(waiter)), want);
	assert!(matches!(
		arrival.poll_recv_group(&kio::Waiter::noop()),
		Poll::Ready(Ok(None))
	));
	let mut ordered = bounded().ordered();
	assert_eq!(read_groups(|waiter| ordered.poll_next_group(waiter)), want);
	assert!(matches!(
		ordered.poll_next_group(&kio::Waiter::noop()),
		Poll::Ready(Ok(None))
	));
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

/// A received copy places and ends an ordered read between two groups only on what its feed
/// proves: a hole it may still land waits, and the starts between skipped, as a
/// SUBSCRIBE_SKIP says, place its start at the lower group and end it.
#[cfg(feature = "async")]
#[test]
fn a_time_end_between_received_groups_ends_only_once_proven() {
	let producer = received_producer(None);
	producer.anchored();
	let _groups: Vec<_> = [1_000, 2_000]
		.into_iter()
		.map(|key| framed(&producer, key, 1).finish().unwrap())
		.collect();
	let range = Range {
		start: crate::track::Start::Time(1_500),
		end: Some(1_999),
		..Default::default()
	};
	let mut ordered = producer.subscribe(replay().with_ranges([range])).ordered();
	let noop = kio::Waiter::noop();
	assert!(
		ordered.poll_next_group(&noop).is_pending(),
		"the feed may still land 1500"
	);
	producer.skip_groups(1_001..2_000);
	assert!(matches!(ordered.poll_next_group(&noop), Poll::Ready(Ok(Some(group))) if group.start == 1_000));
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

/// A relay copy holding groups 0 to 3 from an ended feed, idle until its route answers.
fn idle_copy() -> Producer {
	let mut producer = track_producer("test", None);
	for key in 0..4 {
		framed(&producer, key, 1).finish().unwrap();
	}
	producer.set_idle();
	producer
}

/// Every group `reader` can take right now, in delivery order.
fn ready_groups(reader: &mut Subscriber) -> Vec<u64> {
	let noop = kio::Waiter::noop();
	let mut keys = Vec::new();
	while let Poll::Ready(Ok(Some(group))) = reader.poll_recv_group(&noop) {
		keys.push(group.start);
	}
	keys
}

/// A timed track of 500 ms groups starting at 0 through 5 s, each presenting at its start.
fn half_second_groups() -> Producer {
	let mut producer = track_producer("test", Info::timed());
	for _ in (0..=5000).step_by(500) {
		append_half_second(&mut producer);
	}
	producer
}

/// Append the next 500 ms group, presenting at its start.
fn append_half_second(producer: &mut Producer) -> u64 {
	let start = producer.state.read().latest_group.map_or(0, |latest| latest + 500);
	let mut group = producer.create_empty(group::Info { start }).unwrap();
	group
		.write_frame(Frame::new(Timestamp::from_millis(start).unwrap(), &b"x"[..]))
		.unwrap();
	group.finish().unwrap();
	start
}

/// A join over `range` holding `min` behind the live edge in place of reaching back to
/// the oldest group, with a budget that keeps the cache.
fn joining(range: Range, min: impl Into<Option<Duration>>) -> Subscription {
	let range = match (range.start, min.into()) {
		(Start::Oldest, Some(min)) => Range {
			start: Start::Live {
				min: Some(min),
				max: Some(Duration::from_secs(30)),
			},
			..range
		},
		_ => range,
	};
	Subscription::default().with_ranges([range])
}

/// A live join with a lag starts at the newest group that began that far behind the newest
/// frame, and plays through to live.
#[test]
fn a_live_join_reaches_back_by_its_lag() {
	let mut producer = half_second_groups();
	let mut reader = producer.subscribe(joining(Range::ALL, Duration::from_secs(2)));
	assert_eq!(
		ready_groups(&mut reader),
		vec![5000, 4500, 4000, 3500, 3000],
		"four groups back"
	);
	assert_eq!(append_half_second(&mut producer), 5500);
	assert_eq!(ready_groups(&mut reader), vec![5500], "no gap to live");

	// Measured from the newest frame, not the latest group's start.
	let producer = half_second_groups();
	let mut group = producer.create_empty(group::Info { start: 5500 }).unwrap();
	group
		.write_frame(Frame::new(Timestamp::from_millis(5900).unwrap(), &b"x"[..]))
		.unwrap();
	let mut reader = producer.subscribe(joining(Range::ALL, Duration::from_secs(2)));
	assert_eq!(ready_groups(&mut reader), vec![5500, 5000, 4500, 4000, 3500]);
}

/// A live join with no lag joins at the latest group, and a range with no start reaches as
/// far back as its budget keeps, as one from time 0 does.
#[test]
fn a_range_with_no_start_reaches_back_as_its_budget_keeps() {
	let producer = half_second_groups();
	let all: Vec<u64> = (0..=10).rev().map(|half| half * 500).collect();
	let mut live = producer.subscribe(joining(Range::ALL, Duration::ZERO));
	assert_eq!(ready_groups(&mut live), vec![5000]);
	let mut oldest = producer.subscribe(joining(Range::ALL, None));
	assert_eq!(ready_groups(&mut oldest), all);
	let from_zero = Range {
		start: crate::track::Start::Time(0),
		end: None,
		..Default::default()
	};
	let mut reader = producer.subscribe(joining(from_zero, None));
	assert_eq!(ready_groups(&mut reader), all);
}

/// A lag past everything held starts at the oldest group held, and never past what the
/// budget keeps: a shorter budget starts at the oldest group still fresh.
#[test]
fn a_live_join_reaches_back_no_further_than_the_cache_or_the_budget() {
	let producer = half_second_groups();
	let all: Vec<u64> = (0..=10).rev().map(|half| half * 500).collect();
	let mut far = producer.subscribe(joining(Range::ALL, Duration::from_secs(60)));
	assert_eq!(ready_groups(&mut far), all);

	let budget = Subscription::default()
		.with_ranges([Range::from(Start::Live {
			min: Some(Duration::from_secs(2)),
			max: Some(std::time::Duration::ZERO),
		})])
		.with_max(Duration::from_secs(1));
	let mut budget = producer.subscribe(budget);
	assert_eq!(ready_groups(&mut budget), vec![5000, 4500, 4000]);
}

/// A join's end bounds it, beside ranges starting at a time.
#[test]
fn a_live_join_ends_where_its_range_says() {
	let producer = half_second_groups();
	let min = Duration::from_secs(2);
	let cases = [
		(
			Range {
				start: crate::track::Start::Time(1000),
				end: Some(2000),
				..Default::default()
			},
			vec![2000, 1500, 1000],
		),
		(
			Range {
				start: crate::track::Start::Time(4500),
				end: None,
				..Default::default()
			},
			vec![5000, 4500],
		),
		(
			Range {
				start: crate::track::Start::Oldest,
				end: Some(4000),
				..Default::default()
			},
			vec![4000, 3500, 3000],
		),
		(
			Range {
				start: crate::track::Start::Oldest,
				end: Some(1000),
				..Default::default()
			},
			vec![],
		),
	];
	for (range, expected) in cases {
		let mut reader = producer.subscribe(joining(range, min));
		assert_eq!(ready_groups(&mut reader), expected, "{range:?}");
	}
}

/// A scale-less track has no media time, so a join reaches back by arrival on this hop's
/// clock, as expiry measures it.
#[test]
fn a_scale_less_join_reaches_back_by_arrival() {
	let producer = track_producer("test", None);
	// Group N arrives N seconds in, and the join comes at 5 s.
	for key in 0..5 {
		framed(&producer, key, 1).finish().unwrap();
		elapse(&producer, Duration::from_secs(1));
	}
	let mut reader = producer.subscribe(joining(Range::ALL, Duration::from_millis(2500)));
	assert_eq!(ready_groups(&mut reader), vec![4, 3, 2]);
	let mut far = producer.subscribe(joining(Range::ALL, Duration::from_secs(10)));
	assert_eq!(ready_groups(&mut far), vec![4, 3, 2, 1, 0]);
	framed(&producer, 5, 1).finish().unwrap();
	assert_eq!(ready_groups(&mut reader), vec![5]);
}

/// A copy whose wire keys groups by sequence measures the reach back by where each group's
/// first frame presented, not by its key.
#[test]
fn a_sequence_keyed_copy_reaches_back_by_first_frames() {
	let producer = track_producer("test", Info::timed());
	producer.received();
	producer.starts_at_keys();
	for key in 0..10 {
		let mut group = producer.create_empty(group::Info { start: key }).unwrap();
		group
			.write_frame(Frame::new(Timestamp::from_millis(key * 500).unwrap(), &b"x"[..]))
			.unwrap();
		group.finish().unwrap();
	}
	let mut reader = producer.subscribe(joining(Range::ALL, Duration::from_secs(2)));
	assert_eq!(ready_groups(&mut reader), vec![9, 8, 7, 6, 5]);
	let mut far = producer.subscribe(joining(Range::ALL, Duration::from_secs(60)));
	assert_eq!(ready_groups(&mut far), (0..10).rev().collect::<Vec<_>>());
}

/// A live join reads none of the groups held until one measures the live edge: a copy
/// holding only group headers gives nothing to reach back by, so no group is handed out
/// before a first frame says where the join starts.
#[test]
fn a_live_join_reads_nothing_until_a_frame_measures_the_live_edge() {
	let producer = track_producer("test", Info::timed());
	producer.received();
	producer.starts_at_keys();
	let groups: Vec<_> = (0..10)
		.map(|key| producer.create_empty(group::Info { start: key }).unwrap())
		.collect();
	let mut reader = producer.subscribe(joining(Range::ALL, Duration::from_secs(2)));
	assert_eq!(ready_groups(&mut reader), Vec::<u64>::new(), "nothing to measure by");
	for (key, mut group) in (0..).zip(groups) {
		group
			.write_frame(Frame::new(Timestamp::from_millis(key * 500).unwrap(), &b"x"[..]))
			.unwrap();
		group.finish().unwrap();
	}
	let mut got = ready_groups(&mut reader);
	got.sort_unstable();
	assert_eq!(got, vec![5, 6, 7, 8, 9]);
}

/// A join skips a group the publisher gave up: it starts at the newest group still served
/// that began by the target, never at an aborted one that would floor it past that group.
#[test]
fn a_live_join_reaches_back_past_an_aborted_group() {
	let mut producer = track_producer("test", Info::timed());
	for _ in (0..=2500).step_by(500) {
		append_half_second(&mut producer);
	}
	let aborted = producer.create_empty(group::Info { start: 3000 }).unwrap();
	aborted.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
	let mut group = producer.create_empty(group::Info { start: 3500 }).unwrap();
	group
		.write_frame(Frame::new(Timestamp::from_millis(3500).unwrap(), &b"x"[..]))
		.unwrap();
	group.finish().unwrap();
	for _ in (4000..=5000).step_by(500) {
		append_half_second(&mut producer);
	}
	let mut reader = producer.subscribe(joining(Range::ALL, Duration::from_secs(2)));
	assert_eq!(ready_groups(&mut reader).last(), Some(&2500));
}

/// A Min Age that is not a whole number of ticks rounds up, so the join never starts newer
/// than it allows.
#[test]
fn a_live_join_rounds_its_min_age_up_to_whole_ticks() {
	let producer = track_producer("test", Info::timed());
	for start in 0..=2 {
		let mut group = producer.create_empty(group::Info { start }).unwrap();
		group
			.write_frame(Frame::new(Timestamp::from_millis(start).unwrap(), &b"x"[..]))
			.unwrap();
		group.finish().unwrap();
	}
	let mut reader = producer.subscribe(joining(Range::ALL, Duration::from_micros(1500)));
	assert_eq!(ready_groups(&mut reader), vec![2, 1, 0]);
}

/// A newest group given up does not move the live edge: the join measures from the content
/// still held, so it keeps the buffering prefix.
#[test]
fn a_live_join_measures_from_groups_still_held() {
	let producer = half_second_groups();
	let aborted = producer.create_empty(group::Info { start: 10_000 }).unwrap();
	aborted.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
	let mut reader = producer.subscribe(joining(Range::ALL, Duration::from_secs(2)));
	assert_eq!(ready_groups(&mut reader).last(), Some(&3000));
}

/// A live join that has not started yet reaches back by the lag an update replaced it
/// with.
#[test]
fn an_update_reaches_a_join_not_yet_started() {
	let mut producer = track_producer("test", Info::timed());
	let mut reader = producer.subscribe(joining(Range::ALL, Duration::from_secs(1)));
	assert_eq!(ready_groups(&mut reader), Vec::<u64>::new());
	reader.update(joining(Range::ALL, Duration::from_secs(2))).unwrap();
	for _ in (0..=5000).step_by(500) {
		append_half_second(&mut producer);
	}
	assert_eq!(ready_groups(&mut reader), vec![5000, 4500, 4000, 3500, 3000]);
}

/// A live join taken while the copy is idle starts at the live feed's latest group once
/// the route answers, not at the newest one an ended feed left.
#[test]
fn a_live_join_on_an_idle_copy_starts_at_the_live_feed() {
	let mut producer = idle_copy();
	let mut reader = producer.subscribe(live_join());
	assert_eq!(ready_groups(&mut reader), Vec::<u64>::new(), "the copy is idle");
	assert_eq!(reader.floor(), None, "the start waits for the live feed");

	producer.set_live(Some(Position::group(4)), Some(false), None).unwrap();
	framed(&producer, 4, 1).finish().unwrap();
	assert_eq!(ready_groups(&mut reader), vec![4]);
}

/// A live join waits past groups the route resends below its answer: the feed goes live,
/// and the start resolves, only once the answer shows.
#[test]
fn a_live_join_on_an_idle_copy_waits_for_the_answer_to_show() {
	let mut producer = idle_copy();
	let mut reader = producer.subscribe(live_join());
	producer.set_live(Some(Position::group(5)), Some(false), None).unwrap();
	framed(&producer, 4, 1).finish().unwrap();
	assert_eq!(ready_groups(&mut reader), Vec::<u64>::new(), "the answer has not shown");

	framed(&producer, 5, 1).finish().unwrap();
	assert_eq!(ready_groups(&mut reader), vec![5]);
}

/// A route answer behind what an idle copy cached, with no Largest or one before the
/// newest position the copy holds, is malformed, and the copy's cache is dropped.
#[test]
fn an_answer_behind_an_idle_copys_cache_is_malformed() {
	let behind = [None, Some(Position::group(2)), Some(Position { group: 3, frame: 0 })];
	let current = [Some(Position { group: 3, frame: 1 }), Some(Position::group(4))];
	for (largest, ok) in behind
		.map(|largest| (largest, false))
		.into_iter()
		.chain(current.map(|largest| (largest, true)))
	{
		let mut producer = track_producer("test", None);
		framed(&producer, 2, 1).finish().unwrap();
		framed(&producer, 3, 2).finish().unwrap();
		producer.set_idle();
		let mut reader = producer.subscribe(replay());

		let answered = producer.set_live(largest, Some(false), None);
		assert_eq!(answered.is_ok(), ok, "{largest:?}");
		if let Err(err) = answered {
			assert!(matches!(err, Error::MalformedTrack), "{largest:?}");
			// The session fails the copy, and its readers get the error, not the cache.
			producer.abort(err).unwrap();
			let noop = kio::Waiter::noop();
			assert!(
				matches!(reader.poll_recv_group(&noop), Poll::Ready(Err(Error::MalformedTrack))),
				"{largest:?}"
			);
		}
	}

	let mut producer = idle_copy();
	assert!(matches!(
		producer.set_live_ahead(Some(Position::group(2)), Some(false), None),
		Err(Error::MalformedTrack)
	));

	// Largest names the newest object, which an empty newest group does not hold.
	for (largest, ok) in [(Some(Position::group(2)), true), (None, false)] {
		let mut producer = track_producer("test", None);
		framed(&producer, 2, 1).finish().unwrap();
		framed(&producer, 3, 0).finish().unwrap();
		producer.set_idle();
		assert_eq!(producer.set_live(largest, Some(false), None).is_ok(), ok, "{largest:?}");
	}
}

/// The answer is judged against what the ended feed left, not the next feed's groups
/// that land before it: a group in flight at idle is sent again, past the answer.
#[test]
fn an_idle_copy_judges_its_answer_against_the_ended_feed() {
	let mut producer = track_producer("test", None);
	framed(&producer, 2, 1).finish().unwrap();
	let _open = framed(&producer, 3, 1);
	producer.set_idle();

	let resent = framed(&producer, 3, 3);
	producer
		.set_live(Some(Position { group: 3, frame: 0 }), Some(false), None)
		.unwrap();
	drop(resent);
}

/// Largest names a moq-transport object by its ID, which a sparse group's frame count
/// does not give.
#[cfg(feature = "async")]
#[test]
fn an_idle_copy_judges_a_sparse_group_by_object_id() {
	let wire = group::Wire {
		sparse: true,
		first_object: true,
		first_id: 0,
		extensions: false,
		has_end: false,
		hole: None,
		last: None,
	};
	for (object, ok) in [(50, false), (100, true)] {
		let mut producer = track_producer("test", None);
		let mut group = producer.create_empty(group::Info { start: 2 }).unwrap();
		group.set_wire(wire.clone()).unwrap();
		for id in [0, 100] {
			let mut frame = group
				.create_object(frame::Header {
					info: frame::Info {
						size: 1,
						timestamp: Timestamp::unscaled(2),
					},
					fields: Some(Arc::new(super::super::object::Fields {
						id,
						properties: Default::default(),
					})),
					inflated: None,
				})
				.unwrap();
			frame.write(&b"x"[..]).unwrap();
			group = frame.finish().unwrap();
		}
		group.finish().unwrap();
		producer.set_idle();
		let answered = producer.set_live(
			Some(Position {
				group: 2,
				frame: object,
			}),
			// An Object ID, which the cache does not record.
			None,
			None,
		);
		// Judged in Object IDs, but the largest stays at what the cache holds.
		if ok {
			let held = Position { group: 2, frame: 1 };
			assert_eq!(producer.subscribe(replay()).largest().now_or_never(), Some(Some(held)));
		}
		assert_eq!(answered.is_ok(), ok, "object {object}");
	}
}

/// A timed copy held from mid-group whose timestamp Object IDs skip the ticks between frames
/// is not sparse on any draft: its IDs are the ones its timestamps derive.
#[cfg(feature = "async")]
#[test]
fn a_mid_group_timed_copy_is_not_sparse_when_its_ids_skip() {
	for version in [
		crate::ietf::Version::Draft18,
		crate::ietf::Version::Draft20,
		crate::ietf::Version::Draft22,
		crate::ietf::Version::Draft23,
	] {
		let mut info = Info::timed().with_max_age(None);
		info.properties = Some(Arc::new(crate::model::object::TrackProperties {
			version,
			values: Vec::new(),
		}));
		let producer = track_producer("test", info);
		let mut group = producer.create_empty(group::Info { start: 0 }).unwrap();
		group.start_at(3).unwrap();
		group
			.set_wire(group::Wire {
				sparse: false,
				first_object: false,
				first_id: 3,
				extensions: true,
				has_end: false,
				hole: None,
				last: None,
			})
			.unwrap();
		for id in [3, 9] {
			let mut frame = group
				.create_object(frame::Header {
					info: frame::Info {
						size: 1,
						timestamp: Timestamp::from_millis(id).unwrap(),
					},
					fields: Some(Arc::new(super::super::object::Fields {
						id,
						properties: Default::default(),
					})),
					inflated: None,
				})
				.unwrap();
			frame.write(&b"x"[..]).unwrap();
			group = frame.finish().unwrap();
		}
		assert!(!group.wire().unwrap().sparse, "{version:?}");
	}
}

/// Largest never counts the END_OF_GROUP a publisher sends past a group's last object, so
/// the answer to a group the copy holds with its terminal object is the object before it.
#[cfg(feature = "async")]
#[test]
fn an_idle_copy_judges_its_answer_below_a_terminal_object() {
	let wire = group::Wire {
		sparse: false,
		first_object: true,
		first_id: 0,
		extensions: false,
		has_end: true,
		hole: None,
		last: None,
	};
	// A group of `objects` objects 0.., then its END_OF_GROUP, offered each answer.
	for (objects, object, ok) in [(1, 0, true), (1, 1, true), (2, 0, false), (2, 1, true)] {
		let mut producer = track_producer("test", None);
		let mut group = producer.create_empty(group::Info { start: 2 }).unwrap();
		group.set_wire(wire.clone()).unwrap();
		for id in 0..objects {
			let mut frame = group
				.create_object(frame::Header {
					info: frame::Info {
						size: 1,
						timestamp: Timestamp::unscaled(2),
					},
					fields: Some(Arc::new(super::super::object::Fields {
						id,
						properties: Default::default(),
					})),
					inflated: None,
				})
				.unwrap();
			frame.write(&b"x"[..]).unwrap();
			group = frame.finish().unwrap();
		}
		group
			.set_end_object(super::super::object::Fields {
				id: objects,
				properties: Default::default(),
			})
			.unwrap();
		group.finish().unwrap();
		producer.set_idle();
		let answered = producer.set_live(
			Some(Position {
				group: 2,
				frame: object,
			}),
			None,
			None,
		);
		assert_eq!(answered.is_ok(), ok, "{objects} objects, answer {object}");
	}
}

/// A group standing in for a missing Largest says nothing of how far the route's feed
/// reaches, so one below the cache does not judge it.
#[test]
fn a_first_group_below_an_idle_copys_cache_is_not_judged() {
	let mut producer = idle_copy();
	let mut reader = producer.subscribe(replay());
	producer.set_live_from(Position::group(0), None);
	assert_eq!(ready_groups(&mut reader), vec![3, 2, 1, 0]);
}

/// An end the idle copy has not reached does not make its cache the whole track: until
/// the route answers, it serves nothing and places no live join.
#[test]
fn an_idle_copy_with_a_future_end_waits_for_the_live_feed() {
	let mut producer = idle_copy();
	producer.finish_at(Position::group(10)).unwrap();
	let mut live = producer.subscribe(live_join());
	let mut oldest = producer.subscribe(replay());
	assert_eq!(ready_groups(&mut live), Vec::<u64>::new(), "the copy is idle");
	assert_eq!(live.floor(), None, "the start waits for the live feed");
	assert_eq!(ready_groups(&mut oldest), Vec::<u64>::new(), "the copy is idle");

	producer.set_live(Some(Position::group(4)), Some(false), None).unwrap();
	framed(&producer, 4, 1).finish().unwrap();
	assert_eq!(ready_groups(&mut live), vec![4]);
	assert_eq!(ready_groups(&mut oldest), vec![4, 3, 2, 1, 0]);
}

/// An idle copy that ends without going live makes its cache the whole track, so a live
/// join that waited starts at its newest group, not where the earlier feed began.
#[test]
fn a_live_join_on_an_idle_copy_that_ends_starts_at_its_newest_group() {
	let producer = idle_copy();
	let mut reader = producer.subscribe(live_join());
	assert_eq!(ready_groups(&mut reader), Vec::<u64>::new(), "the copy is idle");

	let _producer = producer.finish().unwrap();
	assert_eq!(ready_groups(&mut reader), vec![3]);
}

/// A live join's answer places a reader's live join where it says the feed is, even once
/// a newer group lands before the one it named.
#[test]
fn a_live_join_starts_at_the_answered_edge() {
	let producer = track_producer("test", Info::default());
	for key in [2, 3] {
		framed(&producer, key, 1).finish().unwrap();
	}
	producer.report_edge(4);
	let mut reader = producer.subscribe(live_join());
	framed(&producer, 5, 1).finish().unwrap();
	assert_eq!(ready_groups(&mut reader), vec![5]);
	assert_eq!(reader.floor(), Some(4), "the answer places the start");
}

/// A cached observer must not keep an unfinished writer alive or serve its dead copy.
#[kio::test]
async fn dropped_group_writer_aborts_and_releases_its_cached_copy() {
	let pool = cache::Pool::unbounded();
	let producer = track_producer_pooled("test", pool.clone());
	let mut group = producer.create_empty(group::Info { start: 3 }).unwrap();
	group
		.write_frame(Frame::new(group.key_time(), bytes::Bytes::from_static(b"head")))
		.unwrap();
	let mut reader = group.consume();
	assert!(pool.used() > 0);
	drop(group);

	assert!(matches!(
		reader.poll_read_frame(&kio::Waiter::noop()),
		Poll::Ready(Err(Error::Stream(StreamError::Cancel)))
	));
	let state = producer.state.read();
	assert!(state.lookup.get(&3).unwrap().is_aborted());
	assert_eq!(state.lookup.get(&3).unwrap().cache_size(), 0);
	drop(state);
	assert_eq!(pool.used(), 0);
}

#[kio::test]
async fn dropped_group_writer_is_absent_and_its_key_can_be_recreated() {
	let producer = track_producer("test", Info::timed());
	let mut group = producer.create_empty(group::Info { start: 3 }).unwrap();
	group
		.write_frame(Frame::new(group.key_time(), bytes::Bytes::from_static(b"head")))
		.unwrap();
	drop(group);

	// The writer gave the group up for now: like an evicted group, nobody is handed it.
	let mut reader = producer.subscribe(Subscription::default().with_range(0..));
	assert!(reader.poll_recv_group(&kio::Waiter::noop()).is_pending());
	let mut replacement = producer
		.create_empty(group::Info { start: 3 })
		.expect("the dead copy is replaceable");
	replacement
		.write_frame(Frame::new(replacement.key_time(), bytes::Bytes::from_static(b"head")))
		.unwrap();
	replacement.finish().unwrap();
	let mut later = producer.subscribe(Subscription::default().with_range(0..));
	assert!(matches!(
		later.poll_recv_group(&kio::Waiter::noop()),
		Poll::Ready(Ok(Some(_)))
	));
}

#[kio::test]
async fn dropped_group_writer_preserves_the_committed_resume_position() {
	let producer = track_producer("test", Info::timed());
	let consumer = producer.consume();
	let mut group = producer.create_empty(group::Info { start: 3 }).unwrap();
	group
		.write_frame(Frame::new(group.key_time(), bytes::Bytes::from_static(b"head")))
		.unwrap();
	let handle = group.handle();
	let _partial = group
		.create_frame(frame::Info {
			size: 2,
			timestamp: Timestamp::from_millis(3).unwrap(),
		})
		.unwrap();
	assert_eq!(handle.frame_count(), 2);
	drop(_partial);
	assert_eq!(handle.resume_frame(), Some(1));
	assert_eq!(consumer.resume_position(), Some(Position { group: 3, frame: 1 }));
}

/// No group holds the reserved key, so its fetch fails at once rather than parking
/// until every handler goes.
#[test]
#[cfg(feature = "async")]
fn the_reserved_key_misses_with_a_handler() {
	let producer = track_producer("test", None);
	let dynamic = producer.requests();
	let consumer = producer.consume();
	let fetch = consumer.fetch_group(u64::MAX, None).now_or_never();
	assert!(matches!(fetch, Some(Err(Error::Stream(StreamError::NotFound)))));
	assert!(dynamic.requested_fill().now_or_never().is_none(), "nothing to fill");
}

#[test]
fn evict_expired_groups() {
	let producer = track_producer("test", Info::timed());

	// Create 3 groups at time 0.
	producer.append_next().unwrap().finish().unwrap(); // seq 0
	producer.append_next().unwrap().finish().unwrap(); // seq 1
	producer.append_next().unwrap().finish().unwrap(); // seq 2

	{
		let state = producer.state.read();
		assert_eq!(live_groups(&state), 3);
		assert_eq!(first_arrival(&state), 0);
	}

	// Advance time past the pool's LRU window.
	elapse(&producer, cache::DEFAULT_EXPIRY + Duration::from_secs(1));

	// Append a new group to trigger eviction.
	producer.append_next().unwrap().finish().unwrap(); // seq 3

	// Groups 0, 1, 2 are expired but seq 3 (the live edge) is kept. Their arrival
	// entries no longer resolve, so the leading ones are trimmed and the queue now
	// starts at seq 3's position.
	{
		let state = producer.state.read();
		assert_eq!(live_groups(&state), 1);
		assert_eq!(first_live_key(&state), 3);
		assert_eq!(first_arrival(&state), 3);
		assert!(!state.lookup.contains_key(&0));
		assert!(!state.lookup.contains_key(&1));
		assert!(!state.lookup.contains_key(&2));
		assert!(state.lookup.contains_key(&3));
	}
}

/// A group whose frames outlive the pool's LRU window is aged out when the next group starts, but
/// a subscriber that already drained it must still see the clean end of group. Otherwise a
/// track with long groups (a per-minute rollup, say) fails its readers at every boundary.
#[kio::test]
#[cfg(feature = "async")]
async fn aging_out_a_finished_group_keeps_the_clean_end() {
	let producer = track_producer("test", Info::timed());
	let mut group = producer.create_empty(group::Info { start: 0 }).unwrap();
	let mut consumer = group.consume();

	group
		.write_frame(Frame::new(Timestamp::from_millis(0).unwrap(), b"hello".as_slice()))
		.unwrap();
	assert_eq!(consumer.next_frame().await.unwrap().unwrap().size, 5);

	// The group stays open well past the LRU window, then the next period starts.
	elapse(&producer, cache::DEFAULT_EXPIRY * 2);
	group.finish().unwrap();
	let _next = producer.create_empty(group::Info { start: 1 }).unwrap();

	assert!(consumer.next_frame().await.unwrap().is_none());
}

/// An actively-read group is not expired out from under its reader: every frame
/// read restarts the retention clock. A group nobody reads still ages out on
/// schedule, so reclamation stays intact.
#[kio::test]
#[cfg(feature = "async")]
async fn active_reader_survives_expiry() {
	let producer = track_producer("test", Info::timed());
	let mut subscriber = producer.subscribe(None);

	// A finished group with one frame per step of the read loop below.
	let mut group = producer.create_empty(0u64.into()).unwrap();
	for _ in 0..10 {
		group
			.write_frame(Frame::new(group.key_time(), b"x".as_slice()))
			.unwrap();
	}
	group.finish().unwrap();
	let mut reading = subscriber.assert_group();

	// A sibling written at the same time that nobody ever reads.
	producer.create_empty(1u64.into()).unwrap().finish().unwrap();

	// Each step stays well inside the retention window, but the whole read
	// spans several windows. New groups keep the expiry scan running.
	for seq in 2..12u64 {
		elapse(&producer, cache::DEFAULT_EXPIRY / 2);
		let frame = reading.next_frame().await;
		assert!(
			matches!(frame, Ok(Some(_))),
			"an actively-read group must not expire mid-read (step {seq})"
		);
		producer.create_empty(seq.into()).unwrap().finish().unwrap();
	}

	let state = producer.state.read();
	assert!(state.lookup.contains_key(&0), "the read group survived");
	assert!(!state.lookup.contains_key(&1), "the unread group still expired");
}

/// Whole-frame reads served from the prefetch batch must also keep the group
/// alive: the batch is filled (and stamped) once per `Prefetch::CAP` frames,
/// which bounds frames, not elapsed time, so a slow `read_frame` reader has to
/// re-stamp on a time bound between refills.
#[kio::test]
#[cfg(feature = "async")]
async fn slow_prefetch_reader_survives_expiry() {
	let producer = track_producer("test", Info::timed());
	let mut subscriber = producer.subscribe(None);

	let mut group = producer.create_empty(0u64.into()).unwrap();
	for _ in 0..20 {
		group
			.write_frame(Frame::new(group.key_time(), b"x".as_slice()))
			.unwrap();
	}
	group.finish().unwrap();
	let mut reading = subscriber.assert_group();

	// One whole-frame read per half-window: most are served straight from the
	// prefetch without locking. New groups keep the expiry scan running.
	for seq in 1..20u64 {
		elapse(&producer, cache::DEFAULT_EXPIRY / 2);
		let frame = reading.read_frame().await;
		assert!(
			matches!(frame, Ok(Some(_))),
			"a slow prefetch reader must not expire mid-read (step {seq})"
		);
		producer.create_empty(seq.into()).unwrap().finish().unwrap();
	}
}

/// Receiving a group is itself a cache access: a subscriber that takes
/// delivery just before the group would age out still gets to read it a full
/// window later.
#[kio::test]
#[cfg(feature = "async")]
async fn delivery_restarts_the_expiry_clock() {
	let producer = track_producer("test", Info::timed());
	let mut subscriber = producer.subscribe(replay().ordered(Order::Ascending));

	let mut group = producer.create_empty(0u64.into()).unwrap();
	group
		.write_frame(Frame::new(group.key_time(), b"x".as_slice()))
		.unwrap();
	group.finish().unwrap();
	// A second group so seq 0 leaves the protected live edge.
	producer.create_empty(1u64.into()).unwrap().finish().unwrap();

	// Deliver just inside the window: the delivery stamps the group.
	elapse(&producer, cache::DEFAULT_EXPIRY - Duration::from_secs(1));
	let mut reading = subscriber.assert_group();

	// Almost another full window passes: far beyond the write, inside the
	// delivery stamp. The new group runs the expiry scan.
	elapse(&producer, cache::DEFAULT_EXPIRY - Duration::from_secs(1));
	producer.create_empty(2u64.into()).unwrap().finish().unwrap();

	let frame = reading.read_frame().await.unwrap();
	assert!(frame.is_some(), "a just-delivered group must not expire unread");
}

/// Streaming chunks into an in-flight frame is a write access: a straggler
/// group (behind the live edge) trickling a large frame across several
/// retention windows must not be expired mid-write.
#[test]
fn streaming_frame_writes_keep_the_group_alive() {
	let producer = track_producer("test", Info::timed());
	let straggler = producer.create_empty(0u64.into()).unwrap();
	// The live edge moves on, so the straggler is demoted and expirable.
	producer.create_empty(1u64.into()).unwrap().finish().unwrap();

	let mut frame = straggler
		.create_frame(frame::Info {
			size: 10,
			timestamp: Timestamp::ZERO,
		})
		.unwrap();
	// One chunk per half-window; the whole frame spans several windows. New
	// groups keep the expiry scan running.
	for seq in 2..12u64 {
		elapse(&producer, cache::DEFAULT_EXPIRY / 2);
		frame.write(bytes::Bytes::from_static(b"x")).unwrap();
		producer.create_empty(seq.into()).unwrap().finish().unwrap();
	}
	let straggler = frame.finish().unwrap();
	straggler.finish().unwrap();

	let state = producer.state.read();
	assert!(
		state.lookup.contains_key(&0),
		"a group streaming a frame survives expiry"
	);
}

/// The wire ingest coalesces its chunk wakes to the poll boundary, so a payload
/// whose tail arrives all at once completes without a single `frame_notify`.
/// Committing is itself a write access: a group that just finished a frame must
/// not be expired by the next track write on its stale frame-open stamp.
#[test]
fn coalesced_frame_completion_keeps_the_group_alive() {
	let producer = track_producer("test", Info::timed());
	let straggler = producer.create_empty(0u64.into()).unwrap();
	// The live edge moves on, so the straggler is demoted and expirable.
	producer.create_empty(1u64.into()).unwrap().finish().unwrap();

	let mut frame = straggler
		.create_frame(frame::Info {
			size: 3,
			timestamp: Timestamp::ZERO,
		})
		.unwrap();

	// The sender stalls past the retention window, then the whole payload lands in
	// one poll turn: the loop never returns `Pending`, so `notify` is never reached
	// and `finish` is the only write the charge sees.
	elapse(&producer, cache::DEFAULT_EXPIRY + Duration::from_secs(1));
	frame.write_deferred(bytes::Bytes::from_static(b"abc")).unwrap();
	let straggler = frame.finish().unwrap();
	straggler.finish().unwrap();

	// A new group runs the expiry scan.
	producer.create_empty(2u64.into()).unwrap().finish().unwrap();

	let state = producer.state.read();
	assert!(
		state.lookup.contains_key(&0),
		"a group whose frame just completed must not expire"
	);
}

/// Re-offering a parked group (once the cap rises) is a delivery: it restarts
/// the expiry clock so the subscriber gets to read what it was just handed.
#[kio::test]
#[cfg(feature = "async")]
async fn parked_reoffer_restarts_the_expiry_clock() {
	let producer = track_producer("test", Info::timed());
	let mut subscriber = producer.subscribe(None);
	subscriber.set_range(..1);

	for seq in 0..2u64 {
		let mut group = producer.create_empty(seq.into()).unwrap();
		group
			.write_frame(Frame::new(group.key_time(), b"x".as_slice()))
			.unwrap();
		group.finish().unwrap();
	}

	// Group 0 is in range; group 1 is beyond the cap and parks.
	assert_eq!(subscriber.assert_group().start, 0);
	subscriber.assert_no_group();

	// Just inside the window, the cap rises and the re-offer stamps group 1.
	elapse(&producer, cache::DEFAULT_EXPIRY - Duration::from_secs(1));
	subscriber.set_range(..2);
	let mut reading = subscriber.assert_group();
	assert_eq!(reading.start, 1);

	// Almost another full window passes: far beyond the write, inside the
	// re-offer stamp. The new group runs the expiry scan.
	elapse(&producer, cache::DEFAULT_EXPIRY - Duration::from_secs(1));
	producer.create_empty(2u64.into()).unwrap().finish().unwrap();

	let frame = reading.read_frame().await.unwrap();
	assert!(frame.is_some(), "a just-re-offered group must not expire unread");
}

#[test]
fn evict_keeps_max_key() {
	let producer = track_producer("test", Info::timed());
	let _open = producer.append_next().unwrap(); // seq 0

	// Advance time past the LRU window.
	elapse(&producer, cache::DEFAULT_EXPIRY + Duration::from_secs(1));

	// Append another group; seq 0 is expired and evicted.
	let _open = producer.append_next().unwrap(); // seq 1

	{
		let state = producer.state.read();
		assert_eq!(live_groups(&state), 1);
		assert_eq!(first_live_key(&state), 1);
		assert_eq!(first_arrival(&state), 1);
	}
}

/// A publisher that jumps far ahead and then keeps publishing below it holds the
/// relay to what it caches: the protected high key never pins the dead entries
/// behind it, and a live reader past them never walks them again.
#[test]
fn a_far_ahead_key_pins_nothing_behind_it() {
	let producer = track_producer("test", Info::timed());
	let high = 1 << 40;
	// Read from the high key on: everything after lands below this reader's floor.
	let mut subscriber = producer.subscribe(Subscription::default()).with_range(high..);
	let waiter = kio::Waiter::noop();
	producer
		.create_empty(group::Info { start: high })
		.unwrap()
		.finish()
		.unwrap();
	let Poll::Ready(Ok(Some(group))) = subscriber.poll_recv_group(&waiter) else {
		panic!("the high group is handed out");
	};
	assert_eq!(group.start, high);

	let n = 4 * EVICT_SLACK as u64;
	for key in 0..n {
		elapse(&producer, cache::DEFAULT_EXPIRY + Duration::from_secs(1));
		producer
			.create_empty(group::Info { start: key })
			.unwrap()
			.finish()
			.unwrap();
		// Below the reader's floor: never handed out.
		assert!(subscriber.poll_recv_group(&waiter).is_pending());
	}

	let state = producer.state.read();
	assert!(state.lookup.contains_key(&high), "the live edge stays");
	assert!(
		state.arrival.len() <= 2 * state.lookup.len() + EVICT_SLACK,
		"{} arrival entries for {} cached groups",
		state.arrival.len(),
		state.lookup.len()
	);
	let Inner::Plain(cursor) = &subscriber.inner else {
		unreachable!()
	};
	assert_eq!(
		cursor.index, state.next_arrival,
		"the reader passed what it is never handed"
	);
}

#[test]
fn no_eviction_when_fresh() {
	let producer = track_producer("test", Info::timed());
	producer.append_next().unwrap().finish().unwrap(); // seq 0
	producer.append_next().unwrap().finish().unwrap(); // seq 1
	producer.append_next().unwrap().finish().unwrap(); // seq 2

	{
		let state = producer.state.read();
		assert_eq!(live_groups(&state), 3);
		assert_eq!(first_arrival(&state), 0);
	}
}

#[test]
fn consumer_skips_evicted_groups() {
	let producer = track_producer("test", Info::timed());
	producer.append_next().unwrap().finish().unwrap(); // seq 0

	let mut consumer = producer.subscribe(None);

	elapse(&producer, cache::DEFAULT_EXPIRY + Duration::from_secs(1));
	producer.append_next().unwrap().finish().unwrap(); // seq 1

	// Group 0 was evicted. Consumer should get group 1.
	let group = consumer.assert_group();
	assert_eq!(group.start, 1);
}

/// Mint a track under an origin whose pool has the given wall-clock LRU window.
fn track_producer_expiring(name: impl Into<Arc<str>>, expiry: impl Into<Option<Duration>>) -> Producer {
	track_producer_pooled(name, cache::Pool::new(cache::Config::default().with_expiry(expiry)))
}

/// Mint a timed track caching for [`cache::DEFAULT_EXPIRY`] whose publisher keeps a group
/// `max_age`.
fn track_producer_aged(max_age: Duration) -> Producer {
	let pool = cache::Pool::new(cache::Config::default().with_expiry(cache::DEFAULT_EXPIRY));
	Producer::new(
		Arc::new(broadcast::Info {
			pool,
			..Default::default()
		}),
		"test",
		Info::timed().with_max_age(max_age),
	)
}

/// Mint a track under an origin caching into `pool`.
fn track_producer_pooled(name: impl Into<Arc<str>>, pool: cache::Pool) -> Producer {
	Producer::new(
		Arc::new(broadcast::Info {
			pool,
			..Default::default()
		}),
		name,
		Info::timed(),
	)
}

/// The write path is not the only thing that runs expiry: a pool sweep reclaims a
/// track's idle groups even when the track never writes again, which is the only
/// bound on a publisher that stalls with a group still open.
#[test]
fn pool_sweep_expires_without_a_write() {
	let pool = cache::Pool::new(cache::Config::default().with_expiry(Duration::from_secs(1)));
	let producer = track_producer_pooled("test", pool.clone());
	let mut stalled = producer.append_next().unwrap(); // seq 0, left open
	stalled
		.write_frame(Frame::new(stalled.key_time(), b"x".as_slice()))
		.unwrap();
	let _open = producer.append_next().unwrap(); // seq 1, the live edge

	elapse(&producer, Duration::from_secs(2));
	pool.sweep();

	assert!(
		!producer.state.read().lookup.contains_key(&0),
		"the sweep reclaimed an idle open group with no write behind it"
	);
}

#[test]
fn cache_gc_dates_activity_before_expiring_it() {
	let pool = cache::Pool::new(cache::Config::default().with_expiry(Duration::from_secs(1)));
	let now = crate::model::clock::now();
	assert_eq!(
		pool.poll(now, &kio::Waiter::noop()),
		Some(now.saturating_add(Duration::from_millis(500)))
	);
	let producer = track_producer_pooled("test", pool.clone());
	let mut group = producer.append_next().unwrap();
	group
		.write_frame(Frame::new(group.key_time(), b"first".as_slice()))
		.unwrap();
	let _open = producer.append_next().unwrap();
	// Activity written while cleanup was idle gets the new supplied time.
	let later = now.saturating_add(Duration::from_secs(60));
	pool.poll(later, &kio::Waiter::noop());
	assert!(producer.state.read().lookup.contains_key(&0));
	pool.poll(later.saturating_add(Duration::from_secs(2)), &kio::Waiter::noop());
	assert!(!producer.state.read().lookup.contains_key(&0));
}

#[test]
fn cache_gc_reaches_old_entries_behind_a_fresh_front() {
	let expiry = Duration::from_secs(1);
	let pool = cache::Pool::new(cache::Config::default().with_expiry(expiry));
	let producer = track_producer_pooled("test", pool.clone());
	let now = crate::model::clock::now();
	let groups: Vec<_> = (0..EVICT_SCAN * 3).map(|_| producer.append_next().unwrap()).collect();
	let _open = producer.append_next().unwrap();
	pool.poll(now, &kio::Waiter::noop());
	// Keep more than a write scan's worth of leading entries fresh.
	for group in &groups[..EVICT_SCAN * 2] {
		group.handle().cache_refresh();
	}
	pool.poll(now.saturating_add(expiry * 2), &kio::Waiter::noop());
	let state = producer.state.read();
	for key in 0..EVICT_SCAN * 2 {
		assert!(state.lookup.contains_key(&(key as u64)), "fresh front survives");
	}
	for key in EVICT_SCAN * 2..EVICT_SCAN * 3 {
		assert!(!state.lookup.contains_key(&(key as u64)), "old tail is reclaimed");
	}
}

/// One sweep drains a whole idle backlog, not a rotating window of it: a quiet
/// track has no writes left to revisit the rest of the queue with, so a bounded
/// pass would leave the oldest groups parked for a backlog's length in windows.
#[test]
fn pool_sweep_drains_a_deep_backlog() {
	let pool = cache::Pool::new(cache::Config::default().with_expiry(Duration::from_secs(1)));
	let producer = track_producer_pooled("test", pool.clone());

	// Comfortably more than one write-driven scan window (EVICT_SCAN).
	let backlog = 4 * EVICT_SCAN;
	let mut _open = Vec::new();
	for _ in 0..backlog {
		let mut group = producer.append_next().unwrap();
		group
			.write_frame(Frame::new(group.key_time(), b"x".as_slice()))
			.unwrap();
		_open.push(group);
	}
	let _open = producer.append_next().unwrap(); // the live edge, always protected

	elapse(&producer, Duration::from_secs(2));
	pool.sweep();

	let state = producer.state.read();
	let stale = (0..backlog as u64).filter(|seq| state.lookup.contains_key(seq)).count();
	assert_eq!(stale, 0, "one sweep reclaimed the whole idle backlog");
}

#[test]
fn pool_expiry_controls_eviction() {
	// A shorter LRU window on the pool evicts sooner than the default.
	let producer = track_producer_expiring("test", Duration::from_secs(1));
	let _open = producer.append_next().unwrap(); // seq 0

	// Past the pool's window but well within cache::DEFAULT_EXPIRY.
	elapse(&producer, Duration::from_secs(2));
	let _open = producer.append_next().unwrap(); // seq 1

	// Seq 0 is gone because the pool only keeps idle groups for 1s.
	let state = producer.state.read();
	assert_eq!(live_groups(&state), 1);
	assert_eq!(first_live_key(&state), 1);
}

#[test]
fn small_frame_write_expires_idle_siblings() {
	let producer = track_producer_expiring("test", Duration::from_secs(1));
	producer.append_next().unwrap().finish().unwrap(); // seq 0
	let mut live = producer.append_next().unwrap(); // seq 1

	elapse(&producer, Duration::from_secs(2));
	live.write_frame(Frame::new(live.key_time(), b"x".as_slice())).unwrap();

	let expired = !producer.state.read().lookup.contains_key(&0);
	assert!(expired, "a small frame write runs expiry");
}

#[test]
fn fresh_expiry_scan_does_not_wake_track_consumers() {
	use std::sync::atomic::{AtomicBool, Ordering};

	let producer = track_producer_expiring("test", cache::DEFAULT_EXPIRY);
	producer.append_next().unwrap().finish().unwrap();
	let mut live = producer.append_next().unwrap();
	let mut consumer = producer.subscribe(replay());
	assert_eq!(consumer.assert_group().start, 1);
	assert_eq!(consumer.assert_group().start, 0);

	let woken = Arc::new(AtomicBool::new(false));
	let waiter = kio::Waiter::new(futures::task::waker(Arc::new(FlagWake(woken.clone()))));
	assert!(consumer.poll_recv_group(&waiter).is_pending());

	// A frame write wakes the readers following the largest, and only them. The live group's
	// first frame is the head it already raised the largest to, so the second one advances it.
	let mut follower = producer.subscribe(replay());
	let noop = kio::Waiter::noop();
	assert_eq!(follower.poll_largest(&noop), Poll::Ready(Some(Position::group(1))));
	live.write_frame(Frame::new(live.key_time(), b"x".as_slice())).unwrap();
	let advanced = Arc::new(AtomicBool::new(false));
	let largest = kio::Waiter::new(futures::task::waker(Arc::new(FlagWake(advanced.clone()))));
	assert!(follower.poll_largest(&largest).is_pending());

	live.write_frame(Frame::new(live.key_time(), b"y".as_slice())).unwrap();
	assert!(
		!woken.load(Ordering::SeqCst),
		"a no-op expiry scan must not wake track consumers"
	);
	assert!(advanced.load(Ordering::SeqCst), "the frame advanced the largest");
}

#[test]
fn streaming_frame_write_expires_idle_siblings() {
	let producer = track_producer_expiring("test", Duration::from_secs(1));
	producer.append_next().unwrap().finish().unwrap(); // seq 0
	let live = producer.append_next().unwrap(); // seq 1
	let mut frame = live
		.create_frame(frame::Info {
			size: 1,
			timestamp: Timestamp::ZERO,
		})
		.unwrap();

	elapse(&producer, Duration::from_secs(2));
	frame.write(b"x".as_slice()).unwrap();

	let expired = !producer.state.read().lookup.contains_key(&0);
	assert!(expired, "a streamed chunk runs expiry");
}

/// A stalled track keeps its newest group and gives up the ones before it by the wall
/// clock: `max_age` measures how long ago each group's successor arrived as well as
/// media time, so a publisher that stops writing cannot pin its superseded groups.
#[test]
#[cfg(feature = "async")]
fn a_stalled_track_keeps_only_its_newest_group() {
	let mut producer = track_producer("test", Info::timed().with_max_age(Duration::from_secs(1)));
	for millis in [0, 10, 20] {
		append_at(&mut producer, millis);
	}
	assert_eq!(drain(&mut producer.subscribe(replay())), vec![2, 1, 0]);

	// Nothing is written again: media time stands still.
	elapse(&producer, Duration::from_secs(2));
	assert_eq!(
		drain(&mut producer.subscribe(replay())),
		vec![2],
		"the newest group is kept"
	);
	assert_eq!(
		live_groups(&producer.state.read()),
		3,
		"reclaiming the bytes is the pool's job"
	);
}

/// A peer whose timestamps barely advance never ages a group out on media time. The wall
/// clock still does.
#[test]
#[cfg(feature = "async")]
fn frozen_timestamps_still_age_out_by_wall_clock() {
	let mut producer = track_producer("test", Info::timed());
	let budget = Subscription::default().with_max(Duration::from_secs(1));
	append_frozen(&mut producer);
	elapse(&producer, Duration::from_millis(500));
	append_frozen(&mut producer);
	elapse(&producer, Duration::from_millis(800));
	append_frozen(&mut producer);

	// Group 0's successor arrived 800ms ago, group 1's just now.
	assert_eq!(drain(&mut producer.subscribe(budget.clone())), vec![2, 1, 0]);
	elapse(&producer, Duration::from_millis(200));
	assert_eq!(drain(&mut producer.subscribe(budget.clone())), vec![2, 1]);
	elapse(&producer, Duration::from_secs(1));
	assert_eq!(drain(&mut producer.subscribe(budget)), vec![2]);
}

/// Groups that arrive at once are judged by media time, which convicts them before the
/// wall clock can.
#[test]
#[cfg(feature = "async")]
fn a_startup_burst_ages_out_by_media_time() {
	let mut producer = track_producer("test", Info::timed());
	for second in 0..5 {
		append_at(&mut producer, second * 1000);
	}

	// Group N reaches N + 1 seconds against the 4s edge: groups 0 and 1 are 3s and 2s
	// behind, past 1.5s. Their successors arrived just now.
	let mut subscriber = producer.subscribe(Subscription::default().with_max(Duration::from_millis(1500)));
	assert_eq!(drain(&mut subscriber), vec![4, 3, 2]);
}

/// A read parked on a superseded group is released by the wall clock alone: nothing is
/// written after its successor arrives, so no write could wake it. That holds whether a
/// driver collected the pool before the read parked or only after.
#[kio::test]
#[cfg(feature = "async")]
async fn a_parked_read_wakes_at_its_wall_deadline() {
	for (info, primed) in [Info::default().with_max_age(None), Info::timed()]
		.into_iter()
		.flat_map(|info| [(info.clone(), true), (info, false)])
	{
		let producer = track_producer("test", info.clone());
		// The first group, at key 0.
		let at = info.timescale.map_or(Timestamp::unscaled(0), |_| Timestamp::ZERO);
		if primed {
			elapse(&producer, Duration::ZERO);
		}
		let mut subscriber = producer.subscribe(Subscription::default().with_max(Duration::from_secs(1)));
		let mut held = producer.append_next().unwrap();
		held.write_frame(Frame::new(at, bytes::Bytes::from_static(b"x")))
			.unwrap();
		let mut reading = subscriber.assert_group();
		assert!(reading.read_frame().now_or_never().unwrap().unwrap().is_some());

		// The successor never presents a frame, so media time never bounds the held group.
		let _successor = producer.append_next().unwrap();
		let woken = Arc::new(std::sync::atomic::AtomicBool::new(false));
		let waiter = kio::Waiter::new(futures::task::waker(Arc::new(FlagWake(woken.clone()))));
		assert!(reading.poll_read_frame(&waiter).is_pending());
		if !primed {
			elapse(&producer, Duration::ZERO);
			assert!(
				woken.swap(false, Ordering::SeqCst),
				"{info:?}: the first collection never woke the read"
			);
			assert!(reading.poll_read_frame(&waiter).is_pending());
		}

		elapse(&producer, Duration::from_millis(900));
		assert!(
			!woken.load(Ordering::SeqCst),
			"{info:?} primed={primed}: woken before the deadline"
		);
		elapse(&producer, Duration::from_millis(100));
		assert!(
			woken.load(Ordering::SeqCst),
			"{info:?} primed={primed}: the wall deadline never fired"
		);
		let result = reading.poll_read_frame(&waiter);
		assert!(
			matches!(result, Poll::Ready(Err(Error::Stream(StreamError::Old)))),
			"{info:?}: {result:?}"
		);
	}
}

/// The next group in range passes over the starts the publisher declared skipped,
/// whether by appending past them or outright, and those given up for good, so a reader
/// waiting on each group in key need not wait for them.
#[test]
fn the_next_group_in_range_passes_over_skips() {
	let producer = track_producer("test", Info::default().with_max_age(None));
	let subscriber = producer.subscribe(Subscription::default());
	producer.append_empty(Timestamp::unscaled(0)).unwrap().finish().unwrap();
	assert_eq!(subscriber.next_in_range(1), Some(1), "nothing skipped yet");
	assert!(!subscriber.is_skipped(1..2));
	producer
		.append_empty(Timestamp::unscaled(10))
		.unwrap()
		.finish()
		.unwrap();
	assert_eq!(subscriber.next_in_range(1), Some(10));
	assert_eq!(subscriber.next_in_range(11), Some(11));
	assert!(subscriber.is_skipped(1..10));
	assert!(!subscriber.is_skipped(0..10), "group 0 is held");
	assert!(!subscriber.is_skipped(1..11), "group 10 is held");
	assert!(subscriber.is_skipped(5..5), "an empty range");
	producer.skip_groups(11..20);
	assert_eq!(subscriber.next_in_range(11), Some(20));
	assert!(subscriber.is_skipped(11..20));
	assert!(!subscriber.is_skipped(11..21));

	// A drop for good is passed over too, as a wire before lite-07 forwards a skip, but
	// it was produced, so it is no skip.
	producer.drop_groups(20..30);
	assert_eq!(subscriber.next_in_range(20), Some(30));
	assert!(!subscriber.is_skipped(20..30));
}

/// A group finished whole ages from its own end, which a zero budget waits for too: a
/// fetch before the end still gets it, and one after is told it is old.
#[kio::test]
#[cfg(feature = "async")]
async fn a_whole_group_ages_only_once_it_ends() {
	let producer = track_producer("test", Info::timed().with_max_age(Duration::ZERO));
	elapse(&producer, Duration::ZERO);
	let mut group = producer.append_empty(Timestamp::from_millis(0).unwrap()).unwrap();
	group
		.write_frame(Frame::new(Timestamp::ZERO, bytes::Bytes::from_static(b"x")))
		.unwrap();
	group.finish_at(40).unwrap();

	let consumer = producer.consume();
	elapse(&producer, Duration::from_millis(39));
	let fetched = consumer.fetch_group(0, None).now_or_never().unwrap();
	assert!(fetched.is_ok(), "before its end: {:?}", fetched.err());
	elapse(&producer, Duration::from_millis(1));
	let fetched = consumer.fetch_group(0, None).now_or_never().unwrap();
	assert!(
		matches!(fetched, Err(Error::Stream(StreamError::Old))),
		"{:?}",
		fetched.err()
	);
}

/// A successor whose header landed but whose first frame never does still starts the
/// wall clock, so a relay ages the group before it as the origin does.
#[kio::test]
#[cfg(feature = "async")]
async fn a_frameless_successor_ages_its_predecessor() {
	for info in [Info::default().with_max_age(None), Info::timed()] {
		let producer = track_producer("test", info.clone());
		// The first group, at key 0.
		let at = info.timescale.map_or(Timestamp::unscaled(0), |_| Timestamp::ZERO);
		elapse(&producer, Duration::ZERO);
		let mut subscriber = producer.subscribe(Subscription::default().with_max(Duration::from_secs(1)));
		let mut held = producer.append_next().unwrap();
		held.write_frame(Frame::new(at, bytes::Bytes::from_static(b"x")))
			.unwrap();
		let mut reading = subscriber.assert_group();
		assert!(reading.read_frame().now_or_never().unwrap().unwrap().is_some());

		let woken = Arc::new(std::sync::atomic::AtomicBool::new(false));
		let waiter = kio::Waiter::new(futures::task::waker(Arc::new(FlagWake(woken.clone()))));
		assert!(reading.poll_read_frame(&waiter).is_pending());
		let _successor = producer.create_empty(group::Info { start: 1 }).unwrap();
		assert!(
			woken.swap(false, Ordering::SeqCst),
			"{info:?}: the header never woke the read"
		);
		assert!(reading.poll_read_frame(&waiter).is_pending());

		elapse(&producer, Duration::from_millis(900));
		assert!(!woken.load(Ordering::SeqCst), "{info:?}: woken before the deadline");
		elapse(&producer, Duration::from_millis(100));
		assert!(woken.load(Ordering::SeqCst), "{info:?}: the wall deadline never fired");
		let result = reading.poll_read_frame(&waiter);
		assert!(
			matches!(result, Poll::Ready(Err(Error::Stream(StreamError::Old)))),
			"{info:?}: {result:?}"
		);
	}
}

/// A handed-out group stays judgeable after the cache evicts it, and its successor too:
/// under a budget past the cache window, a stream still waiting on it (a FIN never
/// acknowledged) is convicted once its successor's arrival plus the budget passes, not
/// by whichever newer group the cache still holds. The newest group never is. A
/// subscribed group and a fetched one are judged alike.
#[test]
fn an_evicted_group_is_judged_by_its_evicted_successor() {
	let budget = cache::DEFAULT_EXPIRY * 2;
	// The publisher keeps a group as long, which is all that bounds the fetch.
	let mut producer = track_producer_aged(budget);
	let mut subscriber = producer.subscribe(Subscription::default().with_max(budget));
	let waiter = kio::Waiter::noop();
	let expired = |held: &mut [group::Consumer; 2]| held.each_mut().map(|group| group.poll_expired(&waiter));

	// Frozen timestamps, so the wall clock alone convicts.
	append_frozen(&mut producer);
	let fetch = group::Fetch::default();
	let mut held = [
		subscriber.assert_group(),
		producer
			.consume()
			.fetch_group(0, fetch)
			.now_or_never()
			.unwrap()
			.unwrap(),
	];
	for group in &mut held {
		assert!(matches!(group.poll_read_frame(&waiter), Poll::Ready(Ok(Some(_)))));
		assert!(matches!(group.poll_read_frame(&waiter), Poll::Ready(Ok(None))));
	}
	assert_eq!(expired(&mut held), [false; 2], "the newest group");

	elapse(&producer, Duration::from_secs(1));
	let mut last = append_frozen(&mut producer); // the successor
	assert_eq!(expired(&mut held), [false; 2]);

	// The track runs on, a group a second, until a second short of the deadline.
	for _ in 0..budget.as_secs() - 1 {
		elapse(&producer, Duration::from_secs(1));
		last = append_frozen(&mut producer);
	}
	producer.broadcast.pool.sweep();
	let state = producer.state.read();
	assert!(
		!state.lookup.contains_key(&0) && !state.lookup.contains_key(&1),
		"both evicted"
	);
	drop(state);
	assert_eq!(expired(&mut held), [false; 2], "early");

	elapse(&producer, Duration::from_secs(1));
	assert_eq!(expired(&mut held), [true; 2], "the successor arrived a budget ago");

	// The newest group outlives any budget.
	let mut newest = subscriber.assert_group();
	while newest.start < last {
		newest = subscriber.assert_group();
	}
	elapse(&producer, budget * 2);
	assert!(!newest.poll_expired(&waiter), "the newest group");
}

/// A recorded successor that failed hands the clock on to the next live group even once
/// the cache reclaimed it before the reader looked again, rather than convicting by the
/// failed one's arrival. A subscribed group and a fetched one are judged alike.
#[test]
fn a_reclaimed_failed_successor_hands_the_clock_on() {
	let budget = cache::DEFAULT_EXPIRY * 2;
	// The publisher keeps a group as long, which is all that bounds the fetch.
	let mut producer = track_producer_aged(budget);
	let mut subscriber = producer.subscribe(Subscription::default().with_max(budget));
	let waiter = kio::Waiter::noop();
	let expired = |held: &mut [group::Consumer; 2]| held.each_mut().map(|group| group.poll_expired(&waiter));

	append_frozen(&mut producer);
	let fetch = group::Fetch::default();
	let mut held = [
		subscriber.assert_group(),
		producer
			.consume()
			.fetch_group(0, fetch)
			.now_or_never()
			.unwrap()
			.unwrap(),
	];
	for group in &mut held {
		assert!(matches!(group.poll_read_frame(&waiter), Poll::Ready(Ok(Some(_)))));
		assert!(matches!(group.poll_read_frame(&waiter), Poll::Ready(Ok(None))));
	}

	let failed = producer.append_next().unwrap();
	assert_eq!(expired(&mut held), [false; 2], "the successor is recorded");
	failed.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
	let replacement = Duration::from_secs(10);
	elapse(&producer, replacement);
	append_frozen(&mut producer);
	producer.broadcast.pool.sweep();
	assert!(!producer.state.read().lookup.contains_key(&1), "reclaimed");

	elapse(&producer, budget - replacement);
	assert_eq!(
		expired(&mut held),
		[false; 2],
		"the failed successor arrived a budget ago"
	);

	elapse(&producer, replacement);
	assert_eq!(expired(&mut held), [true; 2], "the next live one arrived a budget ago");
}

/// On an ended track the cache expires idle groups in place rather than reclaiming them,
/// so the reads skip them like any aborted group. A recorded successor that aged out that
/// way still convicts the group before it once it arrived a budget ago.
#[test]
fn an_ended_track_judges_by_its_expired_successor() {
	let pool = cache::Pool::new(cache::Config::default().with_expiry(cache::DEFAULT_EXPIRY));
	let mut producer = track_producer_pooled("test", pool.clone());
	let budget = cache::DEFAULT_EXPIRY * 2;
	let mut subscriber = producer.subscribe(Subscription::default().with_max(budget));
	let waiter = kio::Waiter::noop();

	append_frozen(&mut producer);
	let mut held = subscriber.assert_group();
	assert!(matches!(held.poll_read_frame(&waiter), Poll::Ready(Ok(Some(_)))));
	assert!(matches!(held.poll_read_frame(&waiter), Poll::Ready(Ok(None))));

	pool.step(Duration::from_secs(1));
	append_frozen(&mut producer); // the successor
	assert!(!held.poll_expired(&waiter), "the successor is recorded");
	let state = producer.state.downgrade();
	let producer = producer.finish().unwrap();
	drop(producer);

	// The first sweep dates the groups idle, the second expires them.
	let idle = cache::DEFAULT_EXPIRY + Duration::from_secs(1);
	pool.sweep();
	pool.step(idle);
	pool.sweep();
	assert_eq!(
		state.read(|state| state.lookup.get(&1).is_some_and(Slot::is_aborted)),
		Some(true),
		"expired in place"
	);
	assert!(!held.poll_expired(&waiter), "early");

	pool.step(budget - idle);
	assert!(held.poll_expired(&waiter), "the successor arrived a budget ago");
}

/// A successor an ended track's sweep expired in place before any reader judged the group
/// below it still bounds that group, as an evicted one does: the cache letting it go does
/// not keep the group before it fresh.
#[test]
fn an_ended_track_judges_by_a_successor_it_expired_in_place() {
	let pool = cache::Pool::new(cache::Config::default().with_expiry(cache::DEFAULT_EXPIRY));
	let mut producer = track_producer_pooled("test", pool.clone());
	let budget = cache::DEFAULT_EXPIRY * 2;
	let waiter = kio::Waiter::noop();

	append_frozen(&mut producer);
	pool.step(Duration::from_secs(1));
	append_frozen(&mut producer); // the successor
	let state = producer.state.downgrade();
	let mut subscriber = producer.subscribe(Subscription::default().with_max(budget).ordered(Order::Ascending));
	let producer = producer.finish().unwrap();
	drop(producer);

	// Reading group 0 keeps it cached past the successor's idle window.
	pool.sweep();
	pool.step(cache::DEFAULT_EXPIRY / 2);
	let mut held = subscriber.assert_group();
	assert_eq!(held.start, 0);
	assert!(matches!(held.poll_read_frame(&waiter), Poll::Ready(Ok(Some(_)))));
	pool.sweep();
	pool.step(cache::DEFAULT_EXPIRY / 2 + Duration::from_secs(2));
	pool.sweep();
	assert_eq!(
		state.read(|state| [0, 1].map(|key| state.lookup.get(&key).is_some_and(Slot::is_aborted))),
		Some([false, true]),
		"only the successor expired in place"
	);
	assert!(!held.poll_expired(&waiter), "early");

	pool.step(budget - cache::DEFAULT_EXPIRY);
	assert!(held.poll_expired(&waiter), "the successor arrived a budget ago");
}

/// A live join on an ended track measures the edge by the newest group with a frame even
/// once its sweep expired that group, and an empty one after it, in place while an older
/// one stays cached.
#[kio::test]
#[cfg(feature = "async")]
async fn a_join_measures_an_edge_expired_in_place() {
	let pool = cache::Pool::new(cache::Config::default().with_expiry(cache::DEFAULT_EXPIRY));
	let mut producer = track_producer_pooled("test", pool.clone());
	for millis in [1000, 2000, 3000] {
		producer
			.write_frame(Frame::new(Timestamp::from_millis(millis).unwrap(), &b"x"[..]))
			.unwrap();
	}
	producer
		.create_empty(group::Info { start: 4000 })
		.unwrap()
		.finish()
		.unwrap();
	let state = producer.state.downgrade();
	let consumer = producer.consume();
	let mut subscriber = producer.subscribe(
		Subscription::default()
			.with_start(0)
			.with_max(None)
			.ordered(Order::Ascending),
	);
	drop(producer.finish().unwrap());

	// Reading 1000 and 2000 keeps them cached past 3000's idle window.
	let waiter = kio::Waiter::noop();
	pool.sweep();
	pool.step(cache::DEFAULT_EXPIRY / 2);
	let mut held = Vec::new();
	for key in [1000, 2000] {
		let mut group = subscriber.assert_group();
		assert_eq!(group.start, key);
		assert!(matches!(group.poll_read_frame(&waiter), Poll::Ready(Ok(Some(_)))));
		held.push(group);
	}
	pool.sweep();
	pool.step(cache::DEFAULT_EXPIRY / 2 + Duration::from_secs(2));
	pool.sweep();
	assert_eq!(
		state.read(|state| [1000, 2000, 3000, 4000].map(|key| state.lookup.get(&key).is_some_and(Slot::is_aborted))),
		Some([false, false, true, true]),
		"only 3000 and 4000 expired in place"
	);

	let mut ordered = consumer
		.subscribe(Subscription::default().with_ranges([Range {
			start: crate::track::Start::Live {
				min: Some(Duration::from_millis(1000)),
				max: None,
			},
			end: None,
			..Default::default()
		}]))
		.await
		.unwrap()
		.ordered();
	let mut groups = Vec::new();
	while let Some(Ok(Some(item))) = ordered.next_item().now_or_never() {
		if let Item::Group(group) = item {
			groups.push(group.start);
		}
	}
	assert!(!groups.contains(&1000), "3000 measures the edge: {groups:?}");
}

/// A live join on an ended sequence-keyed track measures the edge by the newest group with
/// a frame, expired in place, past an empty final group still cached.
#[kio::test]
#[cfg(feature = "async")]
async fn a_sequence_keyed_join_measures_past_a_cached_empty_group() {
	let pool = cache::Pool::new(cache::Config::default().with_expiry(cache::DEFAULT_EXPIRY));
	let producer = track_producer_pooled("test", pool.clone());
	producer.received();
	producer.starts_at_keys();
	for key in 1..=3 {
		let mut group = producer.create_empty(group::Info { start: key }).unwrap();
		group
			.write_frame(Frame::new(Timestamp::from_millis(key * 1000).unwrap(), &b"x"[..]))
			.unwrap();
		group.finish().unwrap();
	}
	let state = producer.state.downgrade();
	let consumer = producer.consume();
	let mut subscriber = producer.subscribe(
		Subscription::default()
			.with_start(0)
			.with_max(None)
			.ordered(Order::Ascending),
	);

	// Reading 1 and 2 keeps them cached past 3's idle window, as an empty 4 created then is.
	let waiter = kio::Waiter::noop();
	pool.sweep();
	pool.step(cache::DEFAULT_EXPIRY / 2);
	producer
		.create_empty(group::Info { start: 4 })
		.unwrap()
		.finish()
		.unwrap();
	drop(producer.finish().unwrap());
	let mut held = Vec::new();
	for key in [1, 2] {
		let mut group = subscriber.assert_group();
		assert_eq!(group.start, key);
		assert!(matches!(group.poll_read_frame(&waiter), Poll::Ready(Ok(Some(_)))));
		held.push(group);
	}
	pool.sweep();
	pool.step(cache::DEFAULT_EXPIRY / 2 + Duration::from_secs(2));
	pool.sweep();
	assert_eq!(
		state.read(|state| [1, 2, 3, 4].map(|key| state.lookup.get(&key).is_some_and(Slot::is_aborted))),
		Some([false, false, true, false]),
		"only 3 expired in place"
	);

	let mut ordered = consumer
		.subscribe(Subscription::default().with_ranges([Range {
			start: crate::track::Start::Live {
				min: Some(Duration::from_millis(1000)),
				max: None,
			},
			end: None,
			..Default::default()
		}]))
		.await
		.unwrap()
		.ordered();
	let mut groups = Vec::new();
	while let Some(Ok(Some(item))) = ordered.next_item().now_or_never() {
		if let Item::Group(group) = item {
			groups.push(group.start);
		}
	}
	assert_eq!(groups.first(), Some(&2), "3 measures the edge: {groups:?}");
}

/// Empty groups are handed out like any other and retired by the wall clock like an
/// untimed one, whether they finished without a frame or are still open with none. A
/// publisher flooding a run of them cannot pin the group before the run either.
#[test]
#[cfg(feature = "async")]
fn a_run_of_empty_groups_ages_out_by_wall_clock() {
	const RUN: u64 = 1000;
	let mut producer = track_producer("test", Info::timed());
	let budget = Subscription::default().with_max(Duration::from_secs(1));
	let mut subscriber = producer.subscribe(budget.clone());
	append_at(&mut producer, 0);
	let mut open = Vec::new();
	for key in 1..=RUN {
		let group = producer.append_next().unwrap();
		match key % 2 {
			0 => {
				group.finish().unwrap();
			}
			_ => open.push(group),
		}
	}
	append_at(&mut producer, 10);
	assert_eq!(drain(&mut producer.subscribe(budget.clone())).len() as u64, RUN + 2);

	elapse(&producer, Duration::from_secs(1));
	assert_eq!(drain(&mut subscriber), vec![RUN + 1], "the whole run is retired");
	assert_eq!(drain(&mut producer.subscribe(budget)), vec![RUN + 1]);
}

/// Disabling the pool's expiry keeps idle groups until byte pressure reclaims them.
#[test]
fn disabled_pool_expiry_never_reclaims() {
	let producer = track_producer_expiring("test", None);
	producer.append_next().unwrap().finish().unwrap(); // seq 0

	elapse(&producer, Duration::from_secs(3600));
	producer.append_next().unwrap().finish().unwrap(); // seq 1

	let state = producer.state.read();
	assert_eq!(live_groups(&state), 2);
}

#[test]
fn max_delay_clamped_to_cache() {
	let producer = track_producer_capped("test", Info::timed(), Duration::from_secs(2));

	// A max delay budget beyond the cache is capped in the aggregate; a group can't be
	// waited for longer than the cache keeps it. The subscriber's own preference
	// is stored verbatim, so what it asked for stays readable.
	let mut subscriber = producer.subscribe(Subscription::default().with_max(Duration::from_secs(10)));
	assert_eq!(subscriber.subscription().max_age(), Some(Duration::from_secs(10)));
	assert_eq!(producer.subscription().unwrap().max_age(), Some(Duration::from_secs(2)));

	// A budget within the cache is left alone, and ZERO (skip immediately) stays ZERO.
	subscriber
		.update(Subscription::default().with_max(Duration::from_millis(500)))
		.unwrap();
	assert_eq!(
		producer.subscription().unwrap().max_age(),
		Some(Duration::from_millis(500))
	);

	subscriber
		.update(Subscription::default().with_max(Duration::ZERO))
		.unwrap();
	assert_eq!(producer.subscription().unwrap().max_age(), Some(Duration::ZERO));
}

/// Mint a track under an origin whose max age ceiling is `cap`, so the
/// local delivery budget is capped without rewriting the publisher's max age.
fn track_producer_capped(name: impl Into<Arc<str>>, info: Info, cap: Duration) -> Producer {
	Producer::new(
		Arc::new(broadcast::Info {
			cache_duration: Some(cap),
			..Default::default()
		}),
		name,
		info,
	)
}

/// A fill that lands before the track's metadata installs provisional info with no
/// publisher max age: the real bound is unknown, and an authored track's zero would
/// refuse history an unlimited publisher still serves.
#[test]
fn a_fill_before_metadata_claims_no_max_age() {
	let state = TrackState::spawn(Arc::new(broadcast::Info::default()), false);
	let _group = state
		.write()
		.ok()
		.unwrap()
		.insert_group_request(0, group::Bounds::default(), None)
		.unwrap()
		.expect("a fresh group");
	let state = state.read();
	assert_eq!(state.info.as_ref().unwrap().max_age, None);
	assert_eq!(state.max_age_bound(), None);
}

/// A refused request stops protecting the live edge a fill cached before the refusal: it
/// joins the eviction order, so pool pressure and idle expiry can still reclaim it.
#[test]
fn a_refusal_releases_the_live_edge_a_fill_cached() {
	let state = TrackState::spawn(Arc::new(broadcast::Info::default()), false);
	let mut guard = state.write().ok().unwrap();
	let _group = guard
		.insert_group_request(0, group::Bounds::default(), None)
		.unwrap()
		.expect("a fresh group");
	assert!(guard.protects(0));
	guard.reject(Error::Stream(StreamError::NotFound), None);
	assert!(!guard.protects(0));
	assert!(
		guard.eviction.order.iter().any(|(key, _)| *key == 0),
		"the released live edge is reclaimable"
	);
}

#[test]
fn optional_age_keeps_publisher_metadata_and_local_policy_separate() {
	assert_eq!(Info::default().max_age, Some(Duration::ZERO));
	assert_eq!(Info::timed().max_age, None);
	for age in [None, Some(Duration::ZERO), Some(Duration::from_secs(30))] {
		let producer = track_producer_capped("optional", Info::timed().with_max_age(age), Duration::from_secs(1));
		assert_eq!(producer.info.max_age, age);
		assert_eq!(producer.subscribe(None).info().max_age, age);
		assert_eq!(
			producer.state.read().max_age_bound(),
			Some(age.unwrap_or(Duration::MAX).min(Duration::from_secs(1)))
		);
	}
}

#[test]
fn origin_cache_duration_clamps_max_age() {
	// A publisher asking to keep groups for a minute is capped to the origin's 1s
	// ceiling; a publisher already below the ceiling is left alone (it's a min).
	let capped = track_producer_capped(
		"test",
		Info::timed().with_max_age(Duration::from_secs(60)),
		Duration::from_secs(1),
	);
	assert_eq!(capped.state.read().max_age_bound(), Some(Duration::from_secs(1)));
	assert_eq!(capped.subscribe(None).info().max_age, Some(Duration::from_secs(60)));

	let under = track_producer_capped(
		"test",
		Info::timed().with_max_age(Duration::from_millis(500)),
		Duration::from_secs(1),
	);
	assert_eq!(under.state.read().max_age_bound(), Some(Duration::from_millis(500)));
}

/// The origin ceiling clamps the media-timestamp budget only; wall-clock
/// reclamation belongs to the pool's LRU window, not the ceiling.
#[test]
fn origin_cache_duration_does_not_wall_evict() {
	let producer = track_producer_capped(
		"test",
		Info::timed().with_max_age(Duration::from_secs(60)),
		Duration::from_secs(1),
	);
	producer.append_next().unwrap().finish().unwrap(); // seq 0

	// Far past the ceiling in wall time, but inside the pool's LRU window.
	elapse(&producer, Duration::from_secs(2));
	producer.append_next().unwrap().finish().unwrap(); // seq 1

	let state = producer.state.read();
	assert_eq!(live_groups(&state), 2);
}

#[test]
fn max_delay_clamped_via_every_update_path() {
	let producer = track_producer_capped("test", Info::timed(), Duration::from_secs(2));
	let over = Subscription::default().with_max(Duration::from_secs(10));

	// The clamp lives in the aggregation, so it applies no matter which entry point
	// wrote the raw preference. Previously only `Subscriber::update` clamped.
	let mut subscriber = producer.subscribe(over.clone());
	assert_eq!(producer.subscription().unwrap().max_age(), Some(Duration::from_secs(2)));

	subscriber.control().update(over.clone()).unwrap();
	assert_eq!(producer.subscription().unwrap().max_age(), Some(Duration::from_secs(2)));

	subscriber.update(over).unwrap();
	assert_eq!(producer.subscription().unwrap().max_age(), Some(Duration::from_secs(2)));
}

#[test]
fn max_delay_aggregate_clamps_across_subscribers() {
	let producer = track_producer_capped("test", Info::timed(), Duration::from_secs(2));

	// The aggregate takes the max, then clamps once. Equivalent to clamping each
	// subscriber first, since `min` distributes over `max`.
	let _a = producer.subscribe(Subscription::default().with_max(Duration::from_millis(500)));
	let _b = producer.subscribe(Subscription::default().with_max(Duration::from_secs(10)));

	assert_eq!(producer.subscription().unwrap().max_age(), Some(Duration::from_secs(2)));
}

/// The publisher enforces its own max age, so the demand asked of it is the subscribers'
/// own, and a request asks for the same before and after its info lands.
#[kio::test]
#[cfg(feature = "async")]
async fn the_aggregate_is_not_clamped_to_the_publisher_max_age() {
	let broadcast = broadcast::Info {
		cache_duration: Some(Duration::from_secs(30)),
		..Default::default()
	}
	.produce();
	let mut dynamic = broadcast.requests();
	let consumer = broadcast.consume();
	let mut waiting = std::pin::pin!(
		consumer
			.track("test")
			.unwrap()
			.subscribe(Subscription::default().with_max(Duration::from_secs(60)))
	);
	assert!(futures::poll!(waiting.as_mut()).is_pending());
	let request = dynamic.requested_track().await.unwrap();
	// Capped by the local ceiling alone.
	let before = request.subscription().unwrap().max_age();
	assert_eq!(before, Some(Duration::from_secs(30)));

	let producer = request.accept(Info::timed().with_max_age(Duration::from_secs(2)));
	assert_eq!(producer.subscription().unwrap().max_age(), before);
	assert_eq!(producer.state.read().max_age_bound(), Some(Duration::from_secs(2)));
	// A session's tail still waits for a late group no longer than the publisher keeps it,
	// even for a subscriber that defers to the max age alone.
	assert_eq!(producer.tail_grace(Duration::from_secs(60)), Duration::from_secs(2));
	assert_eq!(producer.tail_grace(Duration::MAX), Duration::from_secs(2));
	waiting.await.unwrap();
}

/// A ceiling that doesn't lower an unbounded demand leaves it unbounded: a huge one
/// (`Some(Duration::MAX)`) must not reach the wire as a value no version can carry.
#[kio::test]
#[cfg(feature = "async")]
async fn a_huge_ceiling_keeps_an_unbounded_demand_unbounded() {
	let broadcast = broadcast::Info {
		cache_duration: Some(Duration::MAX),
		..Default::default()
	}
	.produce();
	let mut dynamic = broadcast.requests();
	let consumer = broadcast.consume();
	let unbounded = Subscription::default().with_max(None);
	let mut waiting = std::pin::pin!(consumer.track("test").unwrap().subscribe(unbounded));
	assert!(futures::poll!(waiting.as_mut()).is_pending());
	let request = dynamic.requested_track().await.unwrap();
	assert_eq!(request.subscription().unwrap().max_age(), None);
	request.accept(Info::timed());
	waiting.await.unwrap();
}

#[test]
fn churned_subscribers_do_not_accumulate() {
	let producer = track_producer("test", Info::timed());
	let consumer = producer.consume();
	let _steady = producer.subscribe(None);

	// Departures remove their contribution even when nobody polls the aggregate.
	for _ in 0..100 {
		drop(producer.subscribe(None));
		drop(consumer.subscribe(None));
	}

	// Only the steady reader remains registered.
	let subs = producer.state.read().subscriptions.clone();
	let len = subs.lock().len();
	assert_eq!(len, 1, "departed subscribers accumulated");
}

#[test]
fn departures_release_demand_after_a_peak() {
	let mut producer = track_producer("test", Info::timed());
	let waiter = kio::Waiter::noop();
	let _steady = producer.subscribe(None);
	assert!(producer.poll_subscription_changed(&waiter).is_ready());

	// A departed burst leaves no demand, even when its preferences matched the steady reader.
	drop((0..1000).map(|_| producer.subscribe(None)).collect::<Vec<_>>());
	for _ in 0..100 {
		drop(producer.subscribe(None));
		assert!(producer.poll_subscription_changed(&waiter).is_pending());

		let subs = producer.state.read().subscriptions.clone();
		assert_eq!(subs.lock().len(), 1, "departed demand survived");
	}
}

/// Append a finished group presenting at `millis`, so the track carries a media
/// timeline for the drift budget to measure against.
fn append_at(producer: &mut Producer, millis: u64) -> u64 {
	let mut group = producer.append_next().unwrap();
	group
		.write_frame(Frame::new(
			Timestamp::from_millis(millis).unwrap(),
			bytes::Bytes::from_static(b"x"),
		))
		.unwrap();
	let group = group.finish().unwrap();
	group.start
}

/// Append a finished group presenting at its key in milliseconds: a timeline that barely
/// advances, since starts strictly increase and can't stop.
fn append_frozen(producer: &mut Producer) -> u64 {
	let mut group = producer.append_next().unwrap();
	group
		.write_frame(Frame::new(group.key_time(), bytes::Bytes::from_static(b"x")))
		.unwrap();
	let group = group.finish().unwrap();
	group.start
}

/// Every group the subscriber can read right now, in delivery order.
#[cfg(feature = "async")]
fn drain(subscriber: &mut Subscriber) -> Vec<u64> {
	let mut keys = Vec::new();
	while let Some(Ok(Some(group))) = subscriber.recv_group().now_or_never() {
		keys.push(group.start);
	}
	keys
}

/// A rejoined copy judges the route's answer by the groups that survived the leave.
///
/// The cancel that idles a copy resets the group in flight. The route then answers past
/// it, so the newest group still cached is two behind: a gap, which the cached group
/// cannot be measured across. Judged by the group the copy held when it went idle, the
/// answer would read as contiguous, and the cached group would reach all the way to the
/// answer, fresh to any positive budget.
#[test]
#[cfg(feature = "async")]
fn an_answer_past_a_reset_group_skips_the_cache() {
	let mut producer = track_producer("test", Info::timed().with_max_age(Duration::from_millis(400)));
	append_at(&mut producer, 0);
	let mut open = producer.append_next().unwrap();
	open.write_frame(Frame::new(
		Timestamp::from_millis(500).unwrap(),
		bytes::Bytes::from_static(b"x"),
	))
	.unwrap();

	producer.set_idle();
	open.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();

	let mut answer = producer.create_empty(group::Info { start: 2 }).unwrap();
	producer.set_live(Some(Position::group(2)), Some(false), None).unwrap();
	answer
		.write_frame(Frame::new(
			Timestamp::from_millis(533).unwrap(),
			bytes::Bytes::from_static(b""),
		))
		.unwrap();

	let mut subscriber = producer.subscribe(Subscription::default().with_max(Duration::from_millis(400)));
	assert_eq!(drain(&mut subscriber), vec![2]);
	// A one-shot fetch still serves that cache: an unknown reach is no proof
	// that the requested group exceeded the publisher's max age.
	let mut fetched = producer
		.consume()
		.fetch_group(0, group::Fetch::default())
		.now_or_never()
		.expect("the cache answers")
		.expect("cached fetch");
	assert!(fetched.read_frame().now_or_never().unwrap().unwrap().is_some());
}

/// An old gap below a resumed cache's floor never hides a fresh group still owed
/// above it: an ordered finite-budget reader must wait for that fresh group.
#[test]
#[cfg(feature = "async")]
fn an_unjudgeable_gap_does_not_hide_a_fresh_ordered_gap() {
	let mut producer = track_producer("test", None);
	producer.received();
	for key in [0, 4] {
		framed(&producer, key, 1).finish().unwrap();
	}
	producer.set_idle();
	let mut reader = producer.subscribe(within(Duration::from_millis(400), None));
	producer.set_live(Some(Position::group(8)), Some(false), None).unwrap();
	for key in [6, 8] {
		framed(&producer, key, 1).finish().unwrap();
	}
	assert_eq!(read_now(&mut reader, true), None, "group 5 is still owed");
	framed(&producer, 5, 1).finish().unwrap();
	assert_eq!(read_now(&mut reader, true), Some(Some(5)));
	assert_eq!(read_now(&mut reader, true), Some(Some(6)));
}

/// Cache pressure can make one missing run span the old cache floor. A finite
/// reader gives up only the unjudgeable prefix, keeping the fresh suffix's fill.
#[test]
#[cfg(feature = "async")]
fn a_fill_crossing_the_cache_floor_keeps_its_fresh_suffix() {
	let budget = Duration::from_millis(400);
	for cached in [false, true] {
		// A max age as long as the budget: the default zero one refuses the history as old,
		// as a fetch of it does, once the live group past the reader's cap arrived.
		let mut producer = track_producer("test", Info::default().with_max_age(budget));
		let requests = producer.requests();
		producer.received();
		for key in 0..3 {
			framed(&producer, key, 1).finish().unwrap();
		}
		producer.set_idle();
		producer.start_at(6).unwrap();
		producer.set_live(Some(Position::group(6)), Some(false), None).unwrap();
		framed(&producer, 6, 1).finish().unwrap();
		if !cached {
			for key in 0..3 {
				evict(&producer, key);
			}
		}
		let mut reader = producer.subscribe(Subscription::default().with_max(budget).with_range(0..6));
		let waiter = kio::Waiter::noop();
		assert_eq!(read_now(&mut reader, false), None);
		let Poll::Ready(Ok(Some(fill))) = requests.poll_requested_fill(&waiter) else {
			panic!("cached: {cached}: missing history must be requested");
		};
		assert_eq!(
			(fill.start().group, fill.end()),
			(3, 6),
			"only fresh history is fetched"
		);
		assert_eq!(read_now(&mut reader, false), None, "the fill is still owed");
		assert_eq!(fill.wanted(), Some(5), "the fresh suffix stays wanted");
		for key in 3..6 {
			let mut group = fill.accept(key, None).unwrap().expect("a fresh group");
			group
				.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), &b"x"[..]))
				.unwrap();
			group.finish().unwrap();
		}
		let mut got = Vec::new();
		loop {
			match read_now(&mut reader, false) {
				Some(Some(key)) => got.push(key),
				Some(None) => break,
				None => panic!("cached: {cached}: the bounded read still owes history"),
			}
		}
		got.sort_unstable();
		assert_eq!(got, [3, 4, 5], "cached: {cached}");
	}
}

/// A live join's budget narrowed in place while a fill is outstanding raises the cache floor
/// through the fill's wanted run. Only the unjudgeable prefix is given up; the fresh suffix
/// stays wanted and is delivered once the fill answers.
#[test]
#[cfg(feature = "async")]
fn a_floor_raised_under_an_asked_fill_keeps_its_fresh_suffix() {
	let mut producer = track_producer("test", Info::default().with_max_age(None));
	let requests = producer.requests();
	producer.received();
	for key in 0..3 {
		framed(&producer, key, 1).finish().unwrap();
	}
	producer.set_idle();
	producer.start_at(6).unwrap();
	producer.set_live(Some(Position::group(6)), Some(false), None).unwrap();
	framed(&producer, 6, 1).finish().unwrap();
	for key in 1..3 {
		evict(&producer, key);
	}
	// A join reaching back past every group lands at the oldest held, group 0.
	let narrow = within(Duration::from_millis(400), 5);
	let mut reader = producer.subscribe(narrow.clone().with_max(None));
	let waiter = kio::Waiter::noop();
	assert_eq!(read_now(&mut reader, true), Some(Some(0)));
	assert_eq!(read_now(&mut reader, true), None);
	let Poll::Ready(Ok(Some(fill))) = requests.poll_requested_fill(&waiter) else {
		panic!("missing history must be requested");
	};
	assert_eq!(
		(fill.start().group, fill.end()),
		(1, 6),
		"an unlimited join fetches the rest whole"
	);
	assert!(reader.poll_drop(&waiter).is_pending());

	reader.update(narrow).unwrap();
	assert_eq!(read_now(&mut reader, true), None, "the fresh suffix is still owed");
	assert_eq!(
		reader.poll_drop(&waiter),
		Poll::Ready((1..3, Hole::Drop)),
		"the unjudgeable prefix is given up"
	);
	assert!(fill.wanted().is_some(), "the fresh suffix stays wanted");
	for key in 3..6 {
		let mut group = fill.accept(key, None).unwrap().expect("a fresh group");
		group
			.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), &b"x"[..]))
			.unwrap();
		group.finish().unwrap();
	}
	for key in 3..6 {
		assert_eq!(read_now(&mut reader, true), Some(Some(key)));
	}
	assert_eq!(read_now(&mut reader, true), Some(None));
}

/// A finite budget skips the cache below the floor at once, so a copy handing over
/// waits on none of it; a history read still owes it.
#[test]
#[cfg(feature = "async")]
fn the_cache_below_the_floor_is_unread_only_to_unlimited_reads() {
	let mut producer = track_producer("test", Info::default().with_max_age(None));
	producer.received();
	for key in 0..3 {
		framed(&producer, key, 1).finish().unwrap();
	}
	producer.set_idle();
	producer.set_live(Some(Position::group(6)), Some(false), None).unwrap();
	framed(&producer, 6, 1).finish().unwrap();
	let delivered = Delivered::default();
	let unread = Unread {
		start: 0,
		end: Some(6),
		delivered: &delivered,
	};
	for (max, owed) in [(Some(Duration::from_millis(400)), false), (None, true)] {
		let reader = producer.subscribe(Subscription::default().with_max(max));
		assert_eq!(reader.has_unread_group(&unread), owed, "max {max:?}");
	}
}

/// A finite reader selects a group below the floor, then judges it with the lock
/// released in between. An eviction in that window must not turn the skip into a delivery.
#[test]
#[cfg(feature = "async")]
fn an_evicted_group_below_the_floor_stays_stale() {
	let mut producer = track_producer("test", Info::default());
	producer.received();
	framed(&producer, 0, 1).finish().unwrap();
	producer.set_idle();
	producer.set_live(Some(Position::group(6)), Some(false), None).unwrap();
	framed(&producer, 6, 1).finish().unwrap();
	evict(&producer, 0);
	let state = producer.state.read();
	let edge = state.drift_edge(&Servable::ALL);
	assert!(state.is_stale(0, &edge, Duration::from_millis(400)));
	assert!(
		!state.is_stale(0, &edge, Duration::MAX),
		"unlimited history still owes it"
	);
}

/// An idle cache's old groups and the holes after them stay owed by unlimited reads.
/// A refused run reports every missing key and releases a bounded reader, while
/// an open reader keeps receiving the live feed. Both cursor orders use the same rule.
#[test]
#[cfg(feature = "async")]
fn a_resumed_history_read_accounts_for_cached_and_refused_groups() {
	for ordered in [false, true] {
		for bounded in [false, true] {
			let mut producer = track_producer("test", Info::default().with_max_age(None));
			let requests = producer.requests();
			producer.received();
			framed(&producer, 0, 1).finish().unwrap();
			producer.set_idle();
			let subscription = Subscription::default().with_max(None).with_range((
				Bound::Included(0),
				if bounded { Bound::Excluded(3) } else { Bound::Unbounded },
			));
			let mut reader = producer.subscribe(subscription);
			let waiter = kio::Waiter::noop();
			assert!(reader.poll_drop(&waiter).is_pending());
			assert_eq!(read_now(&mut reader, ordered), None, "the copy is idle");

			producer.start_at(3).unwrap();
			producer.set_live(Some(Position::group(3)), Some(false), None).unwrap();
			framed(&producer, 3, 1).finish().unwrap();
			// An arrival read holding the live group too takes it before the history.
			let newest_first = !bounded && !ordered;
			let first = if newest_first { 3 } else { 0 };
			assert_eq!(read_now(&mut reader, ordered), Some(Some(first)), "cached history");
			if newest_first {
				assert_eq!(read_now(&mut reader, ordered), Some(Some(0)));
			}
			assert_eq!(read_now(&mut reader, ordered), None, "the missing run is owed");
			let Poll::Ready(Ok(Some(fill))) = requests.poll_requested_fill(&waiter) else {
				panic!("the missing history was never requested");
			};
			assert_eq!((fill.start(), fill.end()), (Position::group(1), 3));
			fill.refuse_groups(1..3, Error::Stream(StreamError::NotSupported));
			assert!(
				reader.poll_drop(&waiter).is_pending(),
				"a late live arrival may still answer"
			);
			elapse(&producer, ledger::GRACE);
			assert_eq!(reader.poll_drop(&waiter), Poll::Ready((1..3, Hole::Drop)));
			assert!(reader.poll_drop(&waiter).is_pending(), "each drop is reported once");
			if bounded {
				assert_eq!(read_now(&mut reader, ordered), Some(None), "nothing remains owed");
			} else {
				if ordered {
					assert_eq!(read_now(&mut reader, ordered), Some(Some(3)));
				}
				framed(&producer, 4, 1).finish().unwrap();
				assert_eq!(read_now(&mut reader, ordered), Some(Some(4)), "the feed survives");
			}
		}
	}
}

/// The cancel that idles a copy resets the group in flight, which the publisher never
/// gave up: no reader hears it dropped, and the next feed sends it again.
#[test]
#[cfg(feature = "async")]
fn a_reset_group_is_not_dropped_and_comes_again() {
	let mut producer = track_producer("test", Info::timed());
	append_at(&mut producer, 0);
	let mut open = producer.append_next().unwrap();
	open.write_frame(Frame::new(
		Timestamp::from_millis(1000).unwrap(),
		bytes::Bytes::from_static(b"x"),
	))
	.unwrap();

	producer.set_idle();
	open.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();

	let mut subscriber = producer.subscribe(replay());
	let waiter = kio::Waiter::noop();
	assert!(subscriber.poll_drop(&waiter).is_pending(), "nothing was given up");

	let mut again = producer.create_empty(group::Info { start: 1 }).unwrap();
	producer.set_live(Some(Position::group(1)), Some(false), None).unwrap();
	again
		.write_frame(Frame::new(
			Timestamp::from_millis(1000).unwrap(),
			bytes::Bytes::from_static(b"x"),
		))
		.unwrap();
	assert_eq!(drain(&mut subscriber), vec![1, 0]);
	assert!(subscriber.poll_drop(&waiter).is_pending(), "nothing was given up");
}

#[test]
#[cfg(feature = "async")]
fn real_time_skips_a_backlog_to_the_live_edge() {
	let mut producer = track_producer("test", Info::timed());
	for second in 0..5 {
		append_at(&mut producer, second * 1000);
	}

	// The default budget is REAL_TIME: a subscriber joining a track that already
	// holds five seconds of history takes the live edge, not the history. This is
	// the ceiling a takeover backlog runs into.
	let mut subscriber = producer.subscribe(None);
	assert_eq!(drain(&mut subscriber), vec![4]);

	// And it stays caught up: the next group is live when it lands.
	append_at(&mut producer, 5000);
	assert_eq!(drain(&mut subscriber), vec![5]);
}

#[test]
#[cfg(feature = "async")]
fn real_time_skips_a_backlog_after_catching_up() {
	let mut producer = track_producer("test", Info::timed());
	append_at(&mut producer, 0);
	let mut subscriber = producer.subscribe(None);
	assert_eq!(drain(&mut subscriber), vec![0]);

	// Catch-up is a subscriber state, not a startup-only choice. A reader can pause
	// between groups and still needs to shed the backlog that accumulated meanwhile.
	for second in 1..6 {
		append_at(&mut producer, second * 1000);
	}
	assert_eq!(drain(&mut subscriber), vec![5]);
}

#[test]
#[cfg(feature = "async")]
fn a_newer_edge_changes_an_active_catch_up() {
	let mut producer = track_producer("test", Info::timed());
	for second in 0..5 {
		append_at(&mut producer, second * 1000);
	}
	// Oldest first, so the catch-up starts behind the edge.
	let mut subscriber = producer.subscribe(
		Subscription::default()
			.with_max(Duration::from_secs(1))
			.ordered(Order::Ascending),
	);
	assert_eq!(
		subscriber.recv_group().now_or_never().unwrap().unwrap().unwrap().start,
		3
	);

	// Group 4 was the edge at the first delivery. Advancing twice puts it outside
	// the budget before the subscriber asks for another group.
	append_at(&mut producer, 5000);
	append_at(&mut producer, 10000);
	assert_eq!(drain(&mut subscriber), vec![5, 6]);
}

#[test]
#[cfg(feature = "async")]
fn a_growing_edge_changes_an_active_catch_up() {
	let mut producer = track_producer("test", Info::timed());
	append_at(&mut producer, 0);
	append_at(&mut producer, 1000);
	let mut edge = producer.append_next().unwrap();
	edge.write_frame(Frame::new(
		Timestamp::from_millis(2000).unwrap(),
		bytes::Bytes::from_static(b"a"),
	))
	.unwrap();

	// Oldest first, so the catch-up starts behind the edge.
	let mut subscriber = producer.subscribe(
		Subscription::default()
			.with_max(Duration::from_secs(2))
			.ordered(Order::Ascending),
	);
	assert_eq!(
		subscriber.recv_group().now_or_never().unwrap().unwrap().unwrap().start,
		0
	);

	// The edge is still the same group, but its newest presentation moved far
	// enough that group 1 has fallen out of range.
	edge.write_frame(Frame::new(
		Timestamp::from_millis(5000).unwrap(),
		bytes::Bytes::from_static(b"b"),
	))
	.unwrap();
	assert_eq!(drain(&mut subscriber), vec![2]);
}

#[test]
#[cfg(feature = "async")]
fn a_budget_admits_groups_within_it() {
	let mut producer = track_producer("test", Info::timed());
	for second in 0..5 {
		append_at(&mut producer, second * 1000);
	}

	// Two seconds of tolerance keeps the groups presenting within 2s of the live
	// edge (2s, 3s, 4s) and drops the two below it. Group 1 reaches exactly 2s behind
	// the edge, and the reach bound is exclusive, so every frame it could hold is
	// already past the budget.
	let mut subscriber = producer.subscribe(Subscription::default().with_max(Duration::from_secs(2)));
	assert_eq!(drain(&mut subscriber), vec![4, 3, 2]);
}

/// A fetch under the publisher's max age parks on its deadlines even when it returns a
/// cached group at once. Fetches that finish must not leave their deadlines indexed for as
/// long as the track lives.
#[test]
#[cfg(feature = "async")]
fn departed_budgets_leave_no_deadlines_behind() {
	let mut producer = track_producer("test", Info::timed().with_max_age(Duration::from_millis(1_500)));
	for second in 0..5 {
		append_at(&mut producer, second * 1000);
	}
	let consumer = producer.consume();
	for _ in 0..1_000 {
		let group = consumer.fetch_group(2, None).now_or_never().unwrap().unwrap();
		assert_eq!(group.start, 2);
	}
	let cache = producer.state.read().cache.clone();
	let (media, wall) = cache.wakes().deadlines_indexed();
	assert!(
		media <= 32 && wall <= 32,
		"{media} media and {wall} wall deadlines indexed"
	);
}

#[test]
#[cfg(feature = "async")]
fn a_budget_reaches_back_over_the_cache() {
	let mut producer = track_producer("test", Info::timed());
	for second in 0..5 {
		append_at(&mut producer, second * 1000);
	}

	// The default zero budget calls every non-latest group stale, so a subscription
	// that says nothing joins at the live edge.
	let mut live = producer.subscribe(None);
	assert_eq!(drain(&mut live), vec![4]);

	// Two seconds of tolerance covers the groups presenting within 2s of the live
	// edge, so the same join is handed the head of what it can still use. One bound
	// decides both what is sent and what is expired, so a subscriber is never sent
	// history it would discard on arrival.
	let budget = Subscription::default().with_max(Duration::from_secs(2));
	let mut subscriber = producer.subscribe(budget);
	assert_eq!(drain(&mut subscriber), vec![4, 3, 2]);
}

#[test]
#[cfg(feature = "async")]
fn a_named_start_delivers_its_history_in_full() {
	let mut producer = track_producer("test", Info::timed());
	for second in 0..5 {
		append_at(&mut producer, second * 1000);
	}

	// A named start is a floor for history: every group from it, however far behind the
	// live edge.
	let mut subscriber = producer.subscribe(Subscription::default().with_start(1));
	assert_eq!(drain(&mut subscriber), vec![4, 3, 2, 1]);
	let mut subscriber = producer.subscribe(Subscription::default().with_start(3));
	assert_eq!(drain(&mut subscriber), vec![4, 3]);

	// Only a live join's budget decides how far back it reaches.
	let mut subscriber = producer.subscribe(within(Duration::from_secs(2), None));
	assert_eq!(drain(&mut subscriber), vec![4, 3, 2]);
}

/// A start past the live edge is a time, which the newest group contains until a later
/// one starts: the cursor reads that group, then each one after it.
#[test]
#[cfg(feature = "async")]
fn a_start_past_the_live_edge_reads_the_group_containing_it() {
	let producer = track_producer("test", Info::timed());
	for key in [0, 1000, 2000] {
		write_group(&producer, key);
	}

	let resumed = Subscription::default()
		.with_start(7000)
		.with_max(Duration::from_secs(10));
	let mut subscriber = producer.subscribe(resumed);
	assert_eq!(drain(&mut subscriber), vec![2000]);
	for key in [3000, 4000] {
		write_group(&producer, key);
	}
	assert_eq!(drain(&mut subscriber), vec![4000, 3000]);
}

/// A lite-07 copy holds only part of the track, so it places a time start only once it
/// knows which group contains it: one starting there, one before it once the keys between
/// are skipped, or where its publisher reported starting the range asked from that time. A
/// later group arriving says nothing of one between. Meanwhile the reader reads the groups
/// from the time, and the demand asks its upstream to place each time still waiting.
#[test]
#[cfg(feature = "async")]
fn a_received_copy_places_a_time_start_once_it_knows() {
	let from = |time| {
		Subscription::default()
			.with_ranges([Range {
				start: crate::track::Start::Time(time),
				end: None,
				..Default::default()
			}])
			.with_max(None)
	};
	let placed = |subscriber: &mut Subscriber| {
		subscriber
			.resolved_range(0)
			.map(|resolved| (resolved.start, resolved.floored))
	};
	let producer = track_producer("test", Info::timed());
	producer.received();
	producer.anchored();
	write_group(&producer, 1000);

	// A group between 1000 and the time may still arrive.
	let mut later = producer.subscribe(from(1500));
	let mut answered = producer.subscribe(from(1700));
	let mut skipped = producer.subscribe(from(1800));
	let mut before = producer.subscribe(from(500));
	let mut at = producer.subscribe(from(1000));
	assert_eq!(placed(&mut at), Some((1000, true)), "a group starts there");
	for subscriber in [&mut later, &mut answered, &mut skipped, &mut before] {
		assert_eq!(placed(subscriber), None);
	}
	assert_eq!(drain(&mut before), vec![1000], "reads from the time meanwhile");
	assert_eq!(drain(&mut later), Vec::<u64>::new());
	let asks = |producer: &Producer| -> Vec<u64> {
		let asks = producer.subscription().map(|aggregate| aggregate.asks);
		asks.unwrap_or_default()
	};
	assert_eq!(asks(&producer), [500, 1500, 1700, 1800]);

	// The publisher started the range asked from 1700 at 1000, and the one from 500 at 1000
	// too, past it: nothing at or before 500 is served.
	producer.time_starts([(1700, Some(1000)), (500, Some(1000))]);
	assert_eq!(placed(&mut answered), Some((1000, true)));
	assert_eq!(placed(&mut before), Some((1000, true)), "where its range started");
	assert_eq!(placed(&mut later), None);
	assert_eq!(asks(&producer), [1500, 1800]);

	// Skipped keys between say nothing arrives there.
	producer.skip_groups(1001..1801);
	assert_eq!(placed(&mut skipped), Some((1000, true)));
	assert_eq!(placed(&mut later), Some((1000, true)));
	assert_eq!(asks(&producer), Vec::<u64>::new());

	// A group past the time says nothing of one between.
	let mut past = producer.subscribe(from(2500));
	write_group(&producer, 3000);
	assert_eq!(placed(&mut past), None);
	assert_eq!(asks(&producer), [2500]);
	producer.time_starts([(2500, Some(2000))]);
	assert_eq!(placed(&mut past), Some((2000, true)));
	drop(past);
	assert_eq!(asks(&producer), Vec::<u64>::new());
}

/// Upstream refusing to place a time start fails only the readers waiting on it then, with
/// its error, and they stop asking for it; a reader waiting on it later asks again.
#[test]
#[cfg(feature = "async")]
fn a_refused_time_start_fails_only_the_readers_waiting_then() {
	let from = |time| {
		Subscription::default()
			.with_ranges([Range {
				start: crate::track::Start::Time(time),
				end: None,
				..Default::default()
			}])
			.with_max(None)
	};
	let asks = |producer: &Producer| -> Vec<u64> {
		let asks = producer.subscription().map(|aggregate| aggregate.asks);
		asks.unwrap_or_default()
	};
	let producer = track_producer("test", Info::timed());
	producer.received();
	producer.anchored();
	write_group(&producer, 1000);
	let mut waiting = [producer.subscribe(from(1500)), producer.subscribe(from(1500))];
	let mut other = producer.subscribe(from(1700));
	for subscriber in waiting.iter_mut().chain([&mut other]) {
		assert!(subscriber.refused().is_none());
	}
	assert_eq!(asks(&producer), [1500, 1700]);

	producer.refuse_time(1500, Error::Stream(StreamError::NotFound));
	assert_eq!(asks(&producer), [1700], "its readers stop asking at once");
	for subscriber in &mut waiting {
		assert!(
			matches!(subscriber.refused(), Some(Error::Stream(StreamError::NotFound))),
			"fails with its error"
		);
	}
	assert!(other.refused().is_none(), "another time still waits");

	let mut later = producer.subscribe(from(1500));
	assert!(later.refused().is_none(), "a later reader waits");
	assert_eq!(asks(&producer), [1500, 1700], "and asks again");
	drop(waiting);
	assert_eq!(
		asks(&producer),
		[1500, 1700],
		"the failed readers leaving takes no other ask"
	);
	producer.refuse_time(1500, Error::Stream(StreamError::Cancel));
	assert!(matches!(later.refused(), Some(Error::Stream(StreamError::Cancel))));
	assert_eq!(asks(&producer), [1700]);
	drop(later);
	assert_eq!(asks(&producer), [1700]);
}

/// Each refusal of a time start fails its own readers with its own error: a reader the
/// first failed reads that error even after a later refusal of the same time fails another
/// reader, and each leaving takes only its own count.
#[test]
#[cfg(feature = "async")]
fn a_second_refusal_of_a_time_start_keeps_the_first_ones_error() {
	let from = |time| {
		Subscription::default()
			.with_ranges([Range {
				start: crate::track::Start::Time(time),
				end: None,
				..Default::default()
			}])
			.with_max(None)
	};
	let asks = |producer: &Producer| -> Vec<u64> {
		let asks = producer.subscription().map(|aggregate| aggregate.asks);
		asks.unwrap_or_default()
	};
	let producer = track_producer("test", Info::timed());
	producer.received();
	producer.anchored();
	write_group(&producer, 1000);
	let mut first = producer.subscribe(from(1500));
	assert!(first.refused().is_none());
	producer.refuse_time(1500, Error::Stream(StreamError::NotFound));
	// `first` reads its refusal only after the second.
	let mut second = producer.subscribe(from(1500));
	assert!(second.refused().is_none());
	producer.refuse_time(1500, Error::Stream(StreamError::Cancel));
	assert!(
		matches!(first.refused(), Some(Error::Stream(StreamError::NotFound))),
		"keeps its own error"
	);
	assert!(matches!(second.refused(), Some(Error::Stream(StreamError::Cancel))));

	let mut third = producer.subscribe(from(1500));
	assert_eq!(asks(&producer), [1500]);
	drop(second);
	drop(first);
	assert_eq!(asks(&producer), [1500], "the failed readers leaving takes no other ask");
	assert!(third.refused().is_none());
	drop(third);
	assert_eq!(asks(&producer), Vec::<u64>::new());
}

/// A copy whose keys past a group are given up places a time start inside that group once a
/// later frame passes the time or the group ends, which changes only the group: the start,
/// an arrival read, and an ordered read parked on it all wake then and take the group.
#[test]
#[cfg(feature = "async")]
fn a_frame_or_end_placing_a_time_start_wakes_its_reads() {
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
		group
			.write_frame(Frame::new(Timestamp::from_millis(1000).unwrap(), &b"x"[..]))
			.unwrap();
		producer.skip_groups(1001..2000);
		let from = || {
			Subscription::default()
				.with_ranges([Range {
					start: crate::track::Start::Time(1500),
					end: None,
					..Default::default()
				}])
				.with_max(None)
		};
		let mut start = producer.subscribe(from());
		let mut arrival = producer.subscribe(from());
		let mut ordered = producer.subscribe(from()).ordered();
		let flags = [Flag::waiter(), Flag::waiter(), Flag::waiter()];
		assert!(start.poll_start(&flags[0].1).is_pending());
		assert!(arrival.poll_recv_group(&flags[1].1).is_pending());
		assert!(ordered.poll_next_group(&flags[2].1).is_pending());
		for (flag, _) in &flags {
			flag.take();
		}
		// Ending before the time leaves it in the skipped keys past the group, which reads none.
		let (_finished, taken) = match place {
			Place::Frame => {
				group
					.write_frame(Frame::new(Timestamp::from_millis(1600).unwrap(), &b"x"[..]))
					.unwrap();
				(None, Some(1000))
			}
			Place::Finish => (Some(group.finish().unwrap()), Some(1000)),
			Place::FinishAt => (Some(group.finish_at(1001).unwrap()), None),
		};
		for (flag, _) in &flags {
			assert!(flag.take(), "placing the start wakes each read");
		}
		let start_of = |polled: Poll<Result<Option<group::Consumer>>>| match polled {
			Poll::Ready(Ok(Some(group))) => Some(group.start),
			Poll::Pending => None,
			Poll::Ready(other) => panic!("unexpected read: {:?}", other.map(|_| ())),
		};
		assert!(start.poll_start(&flags[0].1).is_ready());
		assert_eq!(start_of(arrival.poll_recv_group(&flags[1].1)), taken);
		assert_eq!(start_of(ordered.poll_next_group(&flags[2].1)), taken);
	}
}

/// A refused time start places its reader's start, so a publisher waiting on that start
/// goes on to the read, which fails with the refusal, finished copy or not.
#[test]
#[cfg(feature = "async")]
fn a_refused_time_start_places_its_readers_start() {
	for finish in [false, true] {
		let producer = track_producer("test", Info::timed());
		producer.received();
		producer.anchored();
		write_group(&producer, 1000);
		let _finished = finish.then(|| producer.clone().finish().unwrap());
		let mut waiting = producer.subscribe(
			Subscription::default()
				.with_ranges([Range {
					start: crate::track::Start::Time(1500),
					end: None,
					..Default::default()
				}])
				.with_max(None),
		);
		let waiter = kio::Waiter::noop();
		assert!(waiting.poll_start(&waiter).is_pending(), "finish={finish}");
		producer.refuse_time(1500, Error::Stream(StreamError::NotFound));
		assert!(waiting.poll_start(&waiter).is_ready(), "finish={finish}");
		assert!(
			matches!(
				waiting.poll_recv_group(&waiter),
				Poll::Ready(Err(Error::Stream(StreamError::NotFound)))
			),
			"finish={finish}"
		);
	}
}

/// A reader replacing its ranges asks again for a time start upstream refused, even one it
/// names again before its reads took the refusal.
#[test]
#[cfg(feature = "async")]
fn new_ranges_ask_again_for_a_refused_time_start() {
	let from = |time, end| {
		Subscription::default()
			.with_ranges([Range {
				start: crate::track::Start::Time(time),
				end,
				..Default::default()
			}])
			.with_max(None)
	};
	let producer = track_producer("test", Info::timed());
	producer.received();
	producer.anchored();
	write_group(&producer, 1000);
	let mut reader = producer.subscribe(from(1500, None));
	assert!(reader.refused().is_none());
	producer.refuse_time(1500, Error::Stream(StreamError::NotFound));
	reader.update(from(1500, Some(5000))).unwrap();
	assert!(reader.refused().is_none(), "the new ranges ask afresh");
	let asks = producer.subscription().map(|aggregate| aggregate.asks);
	assert_eq!(asks.unwrap_or_default(), [1500]);
	producer.refuse_time(1500, Error::Stream(StreamError::Cancel));
	assert!(
		matches!(reader.refused(), Some(Error::Stream(StreamError::Cancel))),
		"only a refusal since fails them"
	);
	drop(reader);
	let asks = producer.subscription().map(|aggregate| aggregate.asks);
	assert_eq!(asks.unwrap_or_default(), Vec::<u64>::new());
}

/// A time start's refusal wakes the demand's watchers with its lock released, since a
/// watcher may read the demand inline from its wake.
#[test]
#[cfg(feature = "async")]
fn a_refused_time_start_wakes_its_watchers_unlocked() {
	struct Reenter {
		subscriptions: SubscriptionsLock,
		unlocked: std::sync::atomic::AtomicBool,
	}
	impl std::task::Wake for Reenter {
		fn wake(self: Arc<Self>) {
			self.wake_by_ref();
		}
		fn wake_by_ref(self: &Arc<Self>) {
			// Re-entering the lock this thread holds would deadlock the test instead of failing it.
			let unlocked = !self.subscriptions.is_held();
			self.unlocked.store(unlocked, std::sync::atomic::Ordering::SeqCst);
		}
	}

	let producer = track_producer("test", Info::timed());
	producer.received();
	producer.anchored();
	write_group(&producer, 1000);
	let mut waiting = producer.subscribe(
		Subscription::default()
			.with_ranges([Range {
				start: crate::track::Start::Time(1500),
				end: None,
				..Default::default()
			}])
			.with_max(None),
	);
	assert!(waiting.refused().is_none());
	let reenter = Arc::new(Reenter {
		subscriptions: producer.state.read().subscriptions.clone(),
		unlocked: Default::default(),
	});
	let waiter = kio::Waiter::new(std::task::Waker::from(reenter.clone()));
	producer.watch_subscription(&waiter);
	producer.refuse_time(1500, Error::Stream(StreamError::NotFound));
	assert!(
		reenter.unlocked.load(std::sync::atomic::Ordering::SeqCst),
		"woke under the demand's lock"
	);
}

/// A lite-07 copy holding a whole group places a time inside its span from that group
/// alone, with no successor, since its GROUP_END gave up the starts there. A time past its
/// End waits until the publisher skips the pause up to it, then starts at that End, so at
/// the next group: the whole group never contains it. The End proves the span even once
/// expiry forgets the skip its GROUP_END recorded.
#[test]
#[cfg(feature = "async")]
fn a_received_copy_places_a_time_from_a_whole_groups_span() {
	let from = |time| {
		Subscription::default().with_ranges([Range {
			start: crate::track::Start::Time(time),
			end: None,
			..Default::default()
		}])
	};
	let start = |subscriber: &mut Subscriber| subscriber.resolved_range(0).map(|resolved| resolved.start);
	let producer = track_producer("test", Info::timed());
	producer.received();
	producer.anchored();
	// As a GROUP_END arrives: the group ends whole at 1400 and the starts inside it are given up.
	let mut group = producer.create_empty(group::Info { start: 1000 }).unwrap();
	group
		.write_frame(Frame::new(Timestamp::from_millis(1000).unwrap(), &b"x"[..]))
		.unwrap();
	group.finish_at(1400).unwrap();
	producer.skip_groups(1001..1400);

	let mut inside = producer.subscribe(from(1300));
	let mut paused = producer.subscribe(from(1700));
	assert_eq!(start(&mut inside), Some(1000), "the span proves it");
	assert_eq!(start(&mut paused), None, "a group may still start in 1400..=1700");
	assert_eq!(drain(&mut paused), Vec::<u64>::new(), "reads from the time meanwhile");

	// The publisher's skip proves the pause empty.
	producer.skip_groups(1400..2000);
	assert_eq!(start(&mut paused), Some(1400));
	write_group(&producer, 2000);
	assert_eq!(drain(&mut paused), vec![2000]);
	assert_eq!(drain(&mut inside), vec![2000, 1000]);

	// Expiry forgets the skips while the group stays held: its End alone still proves a time
	// inside the span, with nothing to ask upstream.
	producer.forget_drops(1001..2000);
	let mut later = producer.subscribe(from(1300));
	assert_eq!(start(&mut later), Some(1000), "the End proves it");
	assert_eq!(drain(&mut later), vec![2000, 1000]);
	assert_eq!(
		start(&mut producer.subscribe(from(1700))),
		None,
		"the pause is unproven again"
	);
}

/// A lite-07 copy holding an open group whose successor already arrived places a time past
/// the group's frames only once a frame passes the time or the group ends: its End may yet
/// leave the time in a pause, where its upstream starts at the successor instead.
#[test]
#[cfg(feature = "async")]
fn a_received_copy_waits_for_an_open_group_to_reach_a_time() {
	let start = |producer: &Producer, time| {
		let from = Subscription::default().with_ranges([Range {
			start: crate::track::Start::Time(time),
			end: None,
			..Default::default()
		}]);
		producer
			.subscribe(from)
			.resolved_range(0)
			.map(|resolved| resolved.start)
	};
	let producer = track_producer("test", Info::timed());
	producer.received();
	producer.anchored();
	let mut group = producer.create_empty(group::Info { start: 1000 }).unwrap();
	group
		.write_frame(Frame::new(Timestamp::from_millis(1000).unwrap(), &b"x"[..]))
		.unwrap();
	// As the successor's Previous Start links it to 1000, while 1000 is still open.
	producer.skip_groups(1001..3000);
	write_group(&producer, 3000);
	assert_eq!(start(&producer, 1000), Some(1000), "its own start");
	assert_eq!(start(&producer, 1700), None, "its End may leave 1700 in a pause");
	group
		.write_frame(Frame::new(Timestamp::from_millis(1800).unwrap(), &b"x"[..]))
		.unwrap();
	assert_eq!(start(&producer, 1700), Some(1000), "a frame past it");
	assert_eq!(start(&producer, 1900), None);
	group.finish_at(1900).unwrap();
	assert_eq!(start(&producer, 1950), Some(1900), "past its End");
}

/// A time start an answer places at once, whatever bounds the copy's cache: a time start is
/// history, which no budget judges. An answer past the time starts it there: the time lies in
/// a pause past a whole group, or no group at or before it was left.
#[test]
fn an_answered_time_start_places_whatever_the_budget() {
	let from = Subscription::default().with_ranges([Range {
		start: crate::track::Start::Time(1500),
		end: None,
		..Default::default()
	}]);
	let placed = |subscriber: &mut Subscriber| {
		subscriber
			.resolved_range(0)
			.map(|resolved| (resolved.start, resolved.floored))
	};
	for bound in [None, Some(Duration::from_millis(100))] {
		let producer = match bound {
			Some(bound) => track_producer_capped("test", Info::timed(), bound),
			None => track_producer("test", Info::timed()),
		};
		producer.received();
		producer.anchored();
		write_group(&producer, 2000);
		let mut reader = producer.subscribe(from.clone());
		// The publisher started the range asked from 1500 past it.
		producer.time_starts([(1500, Some(2000))]);
		assert_eq!(placed(&mut reader), Some((2000, true)), "{bound:?}");
	}
}

/// A stale drop between a held group and the time a live join lands at proves nothing of a
/// join wider than the budget it was judged under, nor of a history read from that time, so
/// those wait for it, where a join within that budget, or any read once skips cover the
/// same keys, places it at the held group.
#[test]
fn a_stale_drop_places_no_time_start_past_a_held_group() {
	let from = Subscription::default().with_ranges([Range {
		start: crate::track::Start::Time(1500),
		end: None,
		..Default::default()
	}]);
	// Half a second behind the live edge at 2000 is time 1500.
	let join = |max: Option<Duration>| {
		Subscription::default().with_ranges([Range::from(Start::Live {
			min: Some(Duration::from_millis(500)),
			max,
		})])
	};
	let placed = |subscriber: &mut Subscriber| subscriber.resolved_range(0).map(|resolved| resolved.start);
	let producer = track_producer("test", Info::timed());
	producer.received();
	producer.anchored();
	write_group(&producer, 1000);
	write_group(&producer, 2000);
	producer.skip_groups(1001..1400);
	producer.give_up(1400..1401, Hole::stale(Duration::from_millis(100)));
	producer.skip_groups(1401..2000);
	let mut reader = producer.subscribe(from.clone());
	assert_eq!(placed(&mut reader), None, "a history read may still get 1400");
	assert_eq!(placed(&mut producer.subscribe(join(None))), None, "so may a wider join");
	let narrow = join(Some(Duration::from_millis(100)));
	assert_eq!(placed(&mut producer.subscribe(narrow)), Some(1000));
	producer.skip_groups(1400..1401);
	assert_eq!(placed(&mut producer.subscribe(from)), Some(1000));
	assert_eq!(placed(&mut producer.subscribe(join(None))), Some(1000));
}

/// An ordered read of a lite-07 copy hands out no group past a time start still waiting to
/// be placed, since the group containing the time may still land below it: it reads that
/// group first, with no gap, once the publisher's answer and the group arrive.
#[test]
#[cfg(feature = "async")]
fn an_ordered_read_waits_for_its_time_start_to_be_placed() {
	let producer = track_producer("test", Info::timed());
	producer.received();
	producer.anchored();
	write_group(&producer, 2000);
	let mut ordered = producer
		.subscribe(
			Subscription::default()
				.with_ranges([Range {
					start: crate::track::Start::Time(1500),
					end: None,
					..Default::default()
				}])
				.with_max(None),
		)
		.ordered();
	let mut next = || match ordered.next_item().now_or_never() {
		None => None,
		Some(Ok(Some(Item::Group(group)))) => Some(Ok(group.start)),
		Some(Ok(Some(Item::Gap { range, .. }))) => Some(Err(range)),
		Some(res) => panic!("ended: {:?}", res.map(|_| ())),
	};
	assert_eq!(next(), None, "2000 waits on the start");
	// A session's tail holds the read at the answered start's group until it lands, and
	// says nothing lies between it and 2000.
	producer.time_starts([(1500, Some(1000))]);
	write_group(&producer, 1000);
	producer.skip_groups(1001..2000);
	assert_eq!(next(), Some(Ok(1000)));
	assert_eq!(next(), Some(Ok(2000)));
}

/// A group held behind a gap whose end is unknown waits while an update's time start may
/// still place at it: neither it nor a gap past it goes out until the start places, then
/// it is handed out if the start lands at it, else passed.
#[test]
#[cfg(feature = "async")]
fn a_held_group_waits_for_a_time_start_that_may_place_at_it() {
	for (placed, gap) in [(2, false), (4, true)] {
		let producer = track_producer("test", Info::timed());
		producer.received();
		producer.anchored();
		let mut ordered = producer.subscribe(Subscription::default().with_max(None)).ordered();
		write_group(&producer, 0);
		producer.drop_groups(1..2);
		write_group(&producer, 2);
		assert_eq!(held_next(&mut ordered), Some(Ok(0)));
		assert_eq!(held_next(&mut ordered), Some(Err(1..2)));
		if gap {
			producer.drop_groups(3..4);
		}
		ordered
			.update(
				Subscription::default()
					.with_ranges([Range {
						start: crate::track::Start::Time(5),
						end: None,
						..Default::default()
					}])
					.with_max(None),
			)
			.unwrap();
		let woken = Arc::new(AtomicBool::new(false));
		let waiter = kio::Waiter::new(futures::task::waker(Arc::new(FlagWake(woken.clone()))));
		assert!(
			ordered.poll_next_item(&waiter).is_pending(),
			"placed at {placed}: group 2 may contain time 5"
		);
		producer.time_starts([(5, Some(placed))]);
		assert!(
			woken.load(Ordering::SeqCst),
			"placed at {placed}: the answer wakes the read"
		);
		if placed == 2 {
			assert_eq!(held_next(&mut ordered), Some(Ok(2)), "the start landed at it");
		} else {
			assert_eq!(held_next(&mut ordered), None, "the start placed past it");
			producer.skip_groups(3..4);
			write_group(&producer, 4);
			assert_eq!(held_next(&mut ordered), Some(Ok(4)));
		}
	}
}

/// A group held behind a gap fails with a refusal of an update's time start, as every
/// read does until the ranges change, rather than being handed out, and stays held for them.
#[test]
#[cfg(feature = "async")]
fn a_held_group_fails_with_a_time_starts_refusal() {
	let producer = track_producer("test", Info::timed());
	producer.received();
	producer.anchored();
	let mut ordered = producer.subscribe(Subscription::default().with_max(None)).ordered();
	write_group(&producer, 0);
	producer.drop_groups(1..2);
	write_group(&producer, 2);
	assert_eq!(held_next(&mut ordered), Some(Ok(0)));
	assert_eq!(held_next(&mut ordered), Some(Err(1..2)));
	ordered
		.update(
			Subscription::default()
				.with_ranges([Range {
					start: crate::track::Start::Time(5),
					end: None,
					..Default::default()
				}])
				.with_max(None),
		)
		.unwrap();
	assert!(ordered.inner.refused().is_none(), "counted as an ask");
	producer.refuse_time(5, Error::Stream(StreamError::NotFound));
	assert!(matches!(
		ordered.next_item().now_or_never(),
		Some(Err(Error::Stream(StreamError::NotFound)))
	));
	// Ranges that no longer refuse take it up again.
	ordered.update(Subscription::default().with_max(None)).unwrap();
	assert_eq!(
		held_next(&mut ordered),
		Some(Ok(2)),
		"the held group survives the refusal"
	);
}

/// A held group whose live join never places ends the read once the track closes: no
/// answer can place it any more, so the read neither hands it out nor waits forever.
#[test]
#[cfg(feature = "async")]
fn a_held_group_ends_the_read_once_the_track_closes_unplaced() {
	let producer = untimed_producer();
	producer.received();
	producer.anchored();
	let mut ordered = producer.subscribe(Subscription::default().with_max(None)).ordered();
	framed(&producer, 0, 1).finish().unwrap();
	producer.drop_groups(1..2);
	framed(&producer, 2, 1).finish().unwrap();
	assert_eq!(held_next(&mut ordered), Some(Ok(0)));
	assert_eq!(held_next(&mut ordered), Some(Err(1..2)));
	// Lagging further than any group here has aged, so only upstream may place it.
	let join = Range::from(Start::Live {
		min: Some(Duration::from_secs(60)),
		max: None,
	});
	ordered
		.update(Subscription::default().with_ranges([join]).with_max(None))
		.unwrap();
	assert_eq!(held_next(&mut ordered), None, "the join may start at group 2");
	drop(producer.finish().unwrap());
	assert!(matches!(ordered.next_item().now_or_never(), Some(Ok(None))));
}

/// A publisher's skip records its group skipped for good, while one given after the copy
/// already ended, such as by eviction, is a no-op, as in JS.
#[test]
fn a_skip_records_its_group_unless_the_copy_already_ended() {
	let producer = untimed_producer();
	framed(&producer, 0, 1).skip();
	assert_eq!(producer.skipped(0..1).iter().cloned().collect::<Vec<_>>(), vec![0..1]);
	assert!(matches!(
		producer.create_empty(group::Info { start: 0 }),
		Err(Error::Skipped)
	));

	let evicted = framed(&producer, 1, 1);
	evicted.handle().abort(Error::Stream(StreamError::Evicted)).unwrap();
	evicted.skip();
	assert!(producer.skipped(1..2).is_empty());
}

/// Once the track closes, a held group's unplaced live join holds back none of the groups
/// another range covers past it: nothing places the join any more.
#[test]
#[cfg(feature = "async")]
fn a_closed_track_releases_groups_past_a_held_group_its_join_never_placed() {
	let producer = untimed_producer();
	producer.received();
	producer.anchored();
	let mut ordered = producer.subscribe(Subscription::default().with_max(None)).ordered();
	framed(&producer, 0, 1).finish().unwrap();
	producer.drop_groups(1..2);
	framed(&producer, 2, 1).finish().unwrap();
	producer.skip_groups(3..4);
	framed(&producer, 4, 1).finish().unwrap();
	assert_eq!(held_next(&mut ordered), Some(Ok(0)));
	assert_eq!(held_next(&mut ordered), Some(Err(1..2)));
	let join = Range::from(Start::Live {
		min: Some(Duration::from_secs(60)),
		max: None,
	});
	let four = Range {
		start: Start::Time(4),
		end: None,
		..Default::default()
	};
	ordered
		.update(Subscription::default().with_ranges([join, four]).with_max(None))
		.unwrap();
	// The read registers before it judges, so the close wakes it whenever it lands.
	let woken = Arc::new(AtomicBool::new(false));
	let waiter = kio::Waiter::new(futures::task::waker(Arc::new(FlagWake(woken.clone()))));
	assert!(
		ordered.poll_next_item(&waiter).is_pending(),
		"the join may start at group 2"
	);
	drop(producer.finish().unwrap());
	assert!(woken.load(Ordering::SeqCst), "the close wakes the read");
	assert_eq!(held_next(&mut ordered), Some(Ok(4)));
}

/// A later group's start rules out a time start past it for a held group with no end of
/// its own, so the held group is passed rather than holding back a group another range
/// covers.
#[test]
#[cfg(feature = "async")]
fn a_held_groups_successor_rules_out_a_time_start_past_it() {
	let producer = track_producer("test", Info::timed());
	producer.received();
	producer.anchored();
	let mut ordered = producer.subscribe(Subscription::default().with_max(None)).ordered();
	write_group(&producer, 0);
	producer.drop_groups(1..2);
	write_group(&producer, 2);
	producer.skip_groups(3..4);
	write_group(&producer, 4);
	assert_eq!(held_next(&mut ordered), Some(Ok(0)));
	assert_eq!(held_next(&mut ordered), Some(Err(1..2)));
	let both = Subscription::default()
		.with_ranges([4, 5].map(|time| Range {
			start: crate::track::Start::Time(time),
			end: None,
			..Default::default()
		}))
		.with_max(None);
	ordered.update(both).unwrap();
	// Group 4 starts at time 4, so time 5 lies in it or later, never in group 2.
	assert_eq!(held_next(&mut ordered), Some(Ok(4)));
}

/// A group held behind a gap is passed once an update's time start, still waiting, lies
/// at or past where the group is known to end: it falls in a later group.
#[test]
#[cfg(feature = "async")]
fn a_held_group_a_waiting_time_start_lies_past_is_passed() {
	let producer = track_producer("test", Info::timed());
	producer.received();
	producer.anchored();
	let mut ordered = producer.subscribe(Subscription::default().with_max(None)).ordered();
	write_group(&producer, 0);
	producer.drop_groups(1..2);
	let mut group = producer.create_empty(group::Info { start: 2 }).unwrap();
	group
		.write_frame(Frame::new(Timestamp::from_millis(2).unwrap(), &b"x"[..]))
		.unwrap();
	group.finish_at(3).unwrap();
	assert_eq!(held_next(&mut ordered), Some(Ok(0)));
	assert_eq!(held_next(&mut ordered), Some(Err(1..2)));
	ordered
		.update(
			Subscription::default()
				.with_ranges([Range {
					start: crate::track::Start::Time(5),
					end: None,
					..Default::default()
				}])
				.with_max(None),
		)
		.unwrap();
	assert_eq!(held_next(&mut ordered), None, "group 2 ends at 3, below time 5");
	producer.skip_groups(3..10);
	write_group(&producer, 10);
	assert_eq!(held_next(&mut ordered), Some(Ok(10)));
}

/// A subscription of one range starting at `time`, held without a max delay.
#[cfg(feature = "async")]
fn from_time(time: u64) -> Subscription {
	Subscription::default()
		.with_ranges([Range {
			start: crate::track::Start::Time(time),
			end: None,
			..Default::default()
		}])
		.with_max(None)
}

/// The ordered read's next item now: a group's start, a gap's range, or `None` while it waits.
#[cfg(feature = "async")]
fn held_next(ordered: &mut Ordered) -> Option<std::result::Result<u64, ops::Range<u64>>> {
	match ordered.next_item().now_or_never() {
		None => None,
		Some(Ok(Some(Item::Group(group)))) => Some(Ok(group.start)),
		Some(Ok(Some(Item::Gap { range, .. }))) => Some(Err(range)),
		Some(res) => panic!("ended: {:?}", res.map(|_| ())),
	}
}

/// A range its publisher answered with no group to deliver places its time before every
/// group, so an ordered read from it holds no later group back. A time folded into the
/// range keeps waiting, since the range says nothing of it.
#[test]
#[cfg(feature = "async")]
fn an_empty_range_holds_back_no_later_group() {
	let producer = track_producer("test", Info::timed());
	producer.received();
	producer.anchored();
	write_group(&producer, 2000);
	producer.time_starts([(1000, None)]);
	{
		let state = producer.state.read();
		assert_eq!(state.containing(1000, Duration::MAX), Containing::Before);
		assert_eq!(
			state.containing(1500, Duration::MAX),
			Containing::Unknown,
			"folded into it"
		);
	}
	let read = |time: u64| {
		let mut ordered = producer
			.subscribe(Subscription::default().with_ranges([Range {
				start: crate::track::Start::Time(time),
				end: None,
				..Default::default()
			}]))
			.ordered();
		match ordered.next_item().now_or_never() {
			Some(Ok(Some(Item::Group(group)))) => Some(group.start),
			None => None,
			Some(res) => panic!("not a group: {:?}", res.map(|item| item.is_some())),
		}
	};
	assert_eq!(read(1000), Some(2000));
	assert_eq!(read(1500), None, "folded into it");
}

/// A local track places a time start at the group containing it even once the cache
/// evicted that group: an older group the cache happens to keep never stands in for it.
#[test]
#[cfg(feature = "async")]
fn a_local_time_start_ignores_an_older_group_kept_past_an_evicted_one() {
	let read = |evicted: &[u64]| -> Vec<u64> {
		let mut producer = track_producer("test", Info::timed());
		for millis in [1000, 2000, 3000] {
			producer
				.write_frame(Frame::new(Timestamp::from_millis(millis).unwrap(), &b"x"[..]))
				.unwrap();
		}
		for &key in evicted {
			evict(&producer, key);
		}
		let mut ordered = producer
			.subscribe(
				Subscription::default()
					.with_ranges([Range {
						start: crate::track::Start::Time(2500),
						end: None,
						..Default::default()
					}])
					.with_max(None),
			)
			.ordered();
		let mut groups = Vec::new();
		while let Some(Ok(Some(item))) = ordered.next_item().now_or_never() {
			if let Item::Group(group) = item {
				groups.push(group.start);
			}
		}
		groups
	};
	assert_eq!(read(&[]), [2000, 3000]);
	assert_eq!(read(&[2000]), [3000], "1000 holds no time past 2000");
	assert_eq!(read(&[1000, 2000]), [3000]);
}

/// A group stays stale once the cache evicts its successor: the evicted one still bounds
/// its reach, rather than the next group the cache happens to keep.
#[test]
#[cfg(feature = "async")]
fn an_evicted_successor_still_bounds_the_reach() {
	let read = |evicted: bool| {
		let producer = track_producer("test", Info::timed());
		for key in [0, 1000, 5000, 6000] {
			write_group(&producer, key);
		}
		if evicted {
			evict(&producer, 1000);
		}
		let mut subscriber = producer.subscribe(
			Subscription::default()
				.with_ranges([Range {
					start: crate::track::Start::Oldest,
					end: None,
					..Default::default()
				}])
				.with_max(Duration::from_secs(2)),
		);
		drain_groups(&mut subscriber)
	};
	assert!(!read(false).contains(&0), "1000 bounds it: {:?}", read(false));
	assert!(!read(true).contains(&0), "the evicted 1000 bounds it: {:?}", read(true));
}

/// A reader whose runs skip a cached group is bounded by its own successor once the cache
/// evicts it, past an evicted group it does not serve.
#[test]
#[cfg(feature = "async")]
fn an_evicted_successor_past_an_unserved_one_still_bounds_the_reach() {
	let read = |evicted: bool| {
		let producer = track_producer("test", Info::timed());
		for key in [0, 1000, 2000, 3000, 4000] {
			write_group(&producer, key);
		}
		if evicted {
			evict(&producer, 1000);
			evict(&producer, 3000);
		}
		let mut subscriber = producer.subscribe(
			Subscription::default()
				.with_ranges([
					Range {
						start: crate::track::Start::Oldest,
						end: Some(0),
						..Default::default()
					},
					Range {
						start: crate::track::Start::Time(3000),
						end: None,
						..Default::default()
					},
				])
				.with_max(Duration::from_millis(500)),
		);
		drain_groups(&mut subscriber)
	};
	assert!(!read(false).contains(&0), "3000 bounds it: {:?}", read(false));
	assert!(!read(true).contains(&0), "the evicted 3000 bounds it: {:?}", read(true));
}

/// A finished track's live join measures the edge its publisher produced, not the newest
/// group its cache still holds.
#[test]
#[cfg(feature = "async")]
fn a_join_after_the_end_measures_an_evicted_edge() {
	let read = |evicted: bool| {
		let mut producer = track_producer("test", Info::timed());
		for millis in [1000, 2000, 3000, 4000, 5000] {
			producer
				.write_frame(Frame::new(Timestamp::from_millis(millis).unwrap(), &b"x"[..]))
				.unwrap();
		}
		let finished = producer.finish().unwrap();
		if evicted {
			evict(&finished.producer, 5000);
		}
		let mut ordered = finished
			.producer
			.subscribe(Subscription::default().with_ranges([Range {
				start: crate::track::Start::Live {
					min: Some(Duration::from_millis(1500)),
					max: None,
				},
				end: None,
				..Default::default()
			}]))
			.ordered();
		let mut groups = Vec::new();
		while let Some(Ok(Some(item))) = ordered.next_item().now_or_never() {
			if let Item::Group(group) = item {
				groups.push(group.start);
			}
		}
		groups
	};
	let held = read(false);
	assert_eq!(held, [3000, 4000, 5000]);
	assert_eq!(read(true), [3000, 4000], "the same start");
}

/// A live join measures the edge by the newest group, so evicting an older group whose
/// later frames run past it moves the start nowhere.
#[test]
#[cfg(feature = "async")]
fn a_join_ignores_an_evicted_older_group_running_past_the_edge() {
	let read = |evicted: bool| {
		let producer = track_producer("test", Info::timed());
		let mut old = producer.create_empty(group::Info { start: 1000 }).unwrap();
		old.write_frame(Frame::new(Timestamp::from_millis(1000).unwrap(), &b"x"[..]))
			.unwrap();
		for millis in [2000, 3000] {
			let mut group = producer.create_empty(group::Info { start: millis }).unwrap();
			group
				.write_frame(Frame::new(Timestamp::from_millis(millis).unwrap(), &b"x"[..]))
				.unwrap();
			group.finish().unwrap();
		}
		// Created, not appended: the producer says the keys between were never produced.
		producer.skip_groups(1001..2000);
		producer.skip_groups(2001..3000);
		old.write_frame(Frame::new(Timestamp::from_millis(10_000).unwrap(), &b"x"[..]))
			.unwrap();
		old.finish().unwrap();
		if evicted {
			evict(&producer, 1000);
		}
		let mut ordered = producer
			.subscribe(Subscription::default().with_ranges([Range {
				start: crate::track::Start::Live {
					min: Some(Duration::from_millis(500)),
					max: None,
				},
				end: None,
				..Default::default()
			}]))
			.ordered();
		let mut groups = Vec::new();
		while let Some(Ok(Some(item))) = ordered.next_item().now_or_never() {
			if let Item::Group(group) = item {
				groups.push(group.start);
			}
		}
		groups
	};
	assert_eq!(read(false), [2000, 3000]);
	assert_eq!(read(true), [2000, 3000], "the same start");
}

/// A fetched copy of a departed group keeps its departure, so letting that copy go leaves
/// only the lowest departure in the merged gap.
#[kio::test]
#[cfg(feature = "async")]
async fn evicting_a_refetched_departure_compacts_its_gap() {
	let producer = track_producer("test", Info::timed());
	producer.received();
	let dynamic = producer.requests();
	let consumer = producer.consume();
	for key in [0, 1000, 2000, 3000] {
		write_group(&producer, key);
	}
	evict(&producer, 1000);
	let pending = consumer.fetch_group(1000, None);
	let req = dynamic
		.requested_fill_group()
		.now_or_never()
		.expect("fetch request is ready")
		.unwrap();
	write_filled(req.accept(Info::timed()), 1000);
	pending.await.unwrap();
	evict(&producer, 2000);
	evict(&producer, 1000);
	let departed: Vec<u64> = producer.state.read().eviction.departed.keys().copied().collect();
	assert_eq!(departed, [1000]);
}

/// A range answered empty releases a reader within its budget whatever that reader's own
/// bounds: the range's wire end, or none past it, leaves it no group to wait for. Here the
/// publisher holds only 66, so a reader asking `Time(10)..Time(20)` and `Time(66)..` reads it.
#[test]
#[cfg(feature = "async")]
fn an_empty_bounded_range_holds_back_no_later_range() {
	let producer = track_producer("test", Info::timed());
	producer.received();
	producer.anchored();
	write_group(&producer, 66);
	producer.time_starts([(10, None), (66, Some(66))]);
	let mut ordered = producer
		.subscribe(
			Subscription::default()
				.with_ranges([
					Range {
						start: crate::track::Start::Time(10),
						end: Some(20),
						..Default::default()
					},
					Range {
						start: crate::track::Start::Time(66),
						end: None,
						..Default::default()
					},
				])
				.with_max(None),
		)
		.ordered();
	match ordered.next_item().now_or_never() {
		Some(Ok(Some(Item::Group(group)))) => assert_eq!(group.start, 66),
		None => panic!("the empty range holds back 66"),
		Some(res) => panic!("not a group: {:?}", res.map(|item| item.is_some())),
	}
}

/// A disjoint drop before an unknown feed's first arrival does not lower its tail floor.
#[test]
#[cfg(feature = "async")]
fn a_drop_does_not_lower_an_unknown_feed_floor() {
	let producer = received_producer(Info::timed());
	write_group(&producer, 4000);
	producer.drop_received(0..3000, Vec::new());
	assert_eq!(producer.state.read().tail_floor(), 4000);
}

/// A new upstream subscription forgets the drops its predecessor made for itself alone:
/// the new one may deliver those groups.
#[test]
#[cfg(feature = "async")]
fn a_new_subscription_forgets_its_predecessors_drops() {
	let producer = received_producer(Info::timed());
	write_group(&producer, 0);
	producer.drop_received(1..3, Vec::new());
	assert!(producer.state.read().eviction.lost.holds(1..=2));
	producer.supersede_stale();
	assert!(!producer.state.read().eviction.lost.holds(1..=2));
}

/// An answer below the requested time may name a key the subscription then drops.
#[test]
#[cfg(feature = "async")]
fn an_ordered_read_passes_its_dropped_time_start() {
	let mut producer = received_producer(Info::timed());
	producer.anchored();
	producer.proven();
	producer.start_resolved(4000).unwrap();
	write_group(&producer, 4000);
	let mut ordered = producer.subscribe(from_time(2500)).ordered();
	assert_eq!(held_next(&mut ordered), None, "waits for the time answer");
	// The publisher can give up keys before the pending time range's START
	// reaches the relay and lowers the feed's requested floor.
	producer.request_start(Some(2500)).unwrap();
	producer.drop_received(0..3000, Vec::new());
	producer.start_resolved(0).unwrap();
	producer.time_starts([(2500, Some(0))]);
	producer.skip_received(3000..4000);
	assert_eq!(held_next(&mut ordered), Some(Err(0..3000)));
	assert_eq!(held_next(&mut ordered), Some(Ok(4000)));
}

/// A lite-07 copy that evicted the group containing a time start places it where its
/// upstream answers the range asked from that time: an ordered read goes on rather than
/// wait for a group that came and went.
#[test]
#[cfg(feature = "async")]
fn an_evicted_start_group_still_places_a_time_start() {
	let (mut producer, _pool) = pooled_producer(2_000);
	producer.received();
	producer.anchored();
	producer.start_resolved(1000).unwrap();
	let mut big = producer.create_empty(group::Info { start: 1000 }).unwrap();
	big.write_frame(Frame::new(
		Timestamp::from_millis(1000).unwrap(),
		bytes::Bytes::from(vec![0u8; 10_000]),
	))
	.unwrap();
	big.finish().unwrap();
	for (key, below) in [(2000, 1001), (3000, 2001)] {
		producer.skip_groups(below..key);
		write_group(&producer, key);
	}
	assert!(producer.consume().peek_group(1000).is_none(), "1000 is evicted");
	producer.time_starts([(1500, Some(1000))]);

	let mut ordered = producer
		.subscribe(
			Subscription::default()
				.with_ranges([Range {
					start: crate::track::Start::Time(1500),
					end: None,
					..Default::default()
				}])
				.with_max(None),
		)
		.ordered();
	let mut groups = Vec::new();
	while let Some(item) = ordered.next_item().now_or_never() {
		if let Item::Group(group) = item.unwrap().expect("an item") {
			groups.push(group.start);
		}
	}
	assert_eq!(groups.last(), Some(&3000), "the read goes on past the evicted group");
}

/// A time start is history, so no clock gives up on the group a waiting one resolves to: an
/// ordered read holds until the copy places the time, however old the later group it holds.
#[kio::test]
#[cfg(feature = "async")]
async fn a_waiting_time_start_holds_a_read_whatever_its_age() {
	let producer = track_producer("test", Info::timed());
	producer.received();
	producer.anchored();
	producer.proven();
	elapse(&producer, Duration::ZERO);
	write_group(&producer, 2000);
	let mut ordered = producer
		.subscribe(Subscription::default().with_ranges([Range {
			start: crate::track::Start::Time(1500),
			end: None,
			..Default::default()
		}]))
		.ordered();

	let waiter = kio::Waiter::noop();
	assert!(
		ordered.poll_next_item(&waiter).is_pending(),
		"the group at 1500 may land"
	);
	elapse(&producer, Duration::from_secs(60));
	assert!(ordered.poll_next_item(&waiter).is_pending(), "no budget gives up on it");
	producer.time_starts([(1500, None)]);
	let mut read = Vec::new();
	while let Poll::Ready(item) = ordered.poll_next_item(&waiter) {
		if let Item::Group(group) = item.unwrap().expect("an item") {
			read.push(group.start);
			break;
		}
	}
	assert_eq!(read, [2000]);
}

/// A waiting time start below an ordered read's own floor holds nothing: the group
/// containing its time starts at or before it, which the read never hands out.
#[test]
#[cfg(feature = "async")]
fn a_waiting_time_start_below_the_read_floor_holds_nothing() {
	let producer = track_producer("test", Info::timed());
	producer.received();
	producer.anchored();
	write_group(&producer, 2000);
	let mut ordered = producer
		.subscribe(
			Subscription::default()
				.with_ranges([Range {
					start: crate::track::Start::Time(1500),
					end: None,
					..Default::default()
				}])
				.with_max(None),
		)
		.with_range(2000..)
		.ordered();
	match ordered.next_item().now_or_never() {
		Some(Ok(Some(Item::Group(group)))) => assert_eq!(group.start, 2000),
		other => panic!("2000 waited: {:?}", other.map(|res| res.map(|item| item.is_some()))),
	}
}

/// A waiting time start whose time the read's floor reaches holds no gap once every key from
/// the floor through the time is accounted for: the group containing it lies below the floor,
/// which the read never hands out.
#[test]
#[cfg(feature = "async")]
fn a_waiting_time_start_holds_no_gap_once_nothing_past_the_floor_may_contain_it() {
	let producer = track_producer("test", Info::timed());
	producer.received();
	producer.anchored();
	write_group(&producer, 2000);
	let ordered = |producer: &Producer| {
		producer
			.subscribe(
				Subscription::default()
					.with_ranges([Range {
						start: crate::track::Start::Time(1500),
						end: None,
						..Default::default()
					}])
					.with_max(None),
			)
			.with_range(1500..1600)
			.ordered()
	};
	let next = |ordered: &mut Ordered| match ordered.next_item().now_or_never() {
		None => None,
		Some(Ok(Some(Item::Gap { range, .. }))) => Some(range),
		Some(res) => panic!("not a gap: {:?}", res.map(|item| item.is_some())),
	};
	producer.drop_groups(1501..1600);
	let mut waiting = ordered(&producer);
	assert_eq!(next(&mut waiting), None, "1500 may still land");
	producer.drop_groups(1500..1501);
	assert_eq!(next(&mut waiting).map(|gap| gap.start), Some(1500));
	assert_eq!(next(&mut ordered(&producer)).map(|gap| gap.start), Some(1500));
}

/// A stale verdict under a narrower budget than an ordered read's settles none of its keys for
/// it, so the group containing a waiting time start may still land there, and a gap above
/// the time waits for it. A group landing among those keys places nothing either: the rest of
/// them may still hold a later one, so the time waits for its upstream's answer.
#[test]
#[cfg(feature = "async")]
fn a_narrower_stale_verdict_leaves_a_time_start_waiting() {
	let producer = track_producer("test", Info::timed());
	producer.received();
	producer.anchored();
	write_group(&producer, 2000);
	producer.give_up(1000..1500, Hole::stale(Duration::from_millis(100)));
	producer.drop_groups(1500..1600);
	let mut ordered = producer
		.subscribe(
			Subscription::default()
				.with_ranges([Range {
					start: crate::track::Start::Time(1500),
					end: None,
					..Default::default()
				}])
				.with_max(None),
		)
		.with_range(1000..1600)
		.ordered();
	let mut next = || match ordered.next_item().now_or_never() {
		None => None,
		Some(Ok(Some(Item::Group(group)))) => Some(Ok(group.start)),
		Some(Ok(Some(Item::Gap { range, .. }))) => Some(Err(range)),
		Some(res) => panic!("ended: {:?}", res.map(|_| ())),
	};
	assert_eq!(next(), None, "the group containing 1500 may still land");
	write_group(&producer, 1200);
	assert_eq!(next(), None, "a group between 1200 and 1500 may still land");
	producer.time_starts([(1500, Some(1200))]);
	assert_eq!(next(), Some(Ok(1200)));
	// Passed as a gap, so nothing the read may still take can contain 1500.
	assert_eq!(next(), Some(Err(1201..1500)));
	assert_eq!(next(), Some(Err(1500..1600)));
}

/// A stale verdict within a capped live join's budget settles none of its keys either: the
/// cap keeps it from the newer groups the verdict rests on. The read asks the run again, and
/// a gap above the time the join lands at holds until that answer comes.
#[test]
#[cfg(feature = "async")]
fn a_capped_read_asks_a_stale_run_again_before_passing_a_time_start() {
	let producer = track_producer("test", Info::timed());
	producer.received();
	producer.anchored();
	let dynamic = producer.requests();
	write_group(&producer, 900);
	write_group(&producer, 2000);
	producer.skip_groups(901..1000);
	producer.give_up(1000..1500, Hole::stale(Duration::from_secs(10)));
	producer.drop_groups(1500..1600);
	// Half a second behind the live edge at 2000 is time 1500.
	let mut ordered = producer
		.subscribe(Subscription::default().with_ranges([Range::from(Start::Live {
			min: Some(Duration::from_millis(500)),
			max: Some(Duration::from_secs(1)),
		})]))
		.with_range(900..1600)
		.ordered();
	let mut read = || {
		let mut items = Vec::new();
		loop {
			match ordered.next_item().now_or_never() {
				None => return items,
				Some(Ok(Some(Item::Group(group)))) => items.push(Ok(group.start)),
				Some(Ok(Some(Item::Gap { range, .. }))) => items.push(Err(range)),
				Some(res) => panic!("ended: {:?}", res.map(|_| ())),
			}
		}
	};
	assert_eq!(read(), [Ok(900)], "the read asks the stale run again");
	let fill = dynamic
		.requested_fill()
		.now_or_never()
		.expect("asked")
		.unwrap()
		.expect("a live track");
	assert_eq!(fill.start().group..fill.end(), 1000..1500);
	fill.accept(1200, None)
		.unwrap()
		.expect("a fresh group")
		.finish()
		.unwrap();
	fill.refuse_groups(1000..1200, Error::Stream(StreamError::Old));
	fill.refuse_groups(1201..1500, Error::Stream(StreamError::Old));
	assert_eq!(read(), [Err(1000..1200), Ok(1200), Err(1201..1500), Err(1500..1600)]);
}

/// A fill asks under no subscriber budget, so a run it refused as stale stays given up for
/// the read waiting on it once that read widens its budget, even while the gap is still
/// queued behind an owed group: nothing is asked again.
#[test]
#[cfg(feature = "async")]
fn a_widened_read_keeps_its_fills_stale_refusal() {
	let producer = track_producer("test", Info::timed());
	producer.received();
	producer.anchored();
	let dynamic = producer.requests();
	write_group(&producer, 900);
	write_group(&producer, 2000);
	producer.give_up(1000..1500, Hole::stale(Duration::from_secs(10)));
	let mut ordered = producer
		.subscribe(Subscription::default().with_max(Some(Duration::from_secs(1))))
		.with_range(900..1600)
		.ordered();
	let read = |ordered: &mut Ordered| {
		let mut items = Vec::new();
		loop {
			match ordered.next_item().now_or_never() {
				None => return items,
				Some(Ok(Some(Item::Group(group)))) => items.push(Ok(group.start)),
				Some(Ok(Some(Item::Gap { range, .. }))) => items.push(Err(range)),
				Some(res) => panic!("ended: {:?}", res.map(|_| ())),
			}
		}
	};
	assert_eq!(read(&mut ordered), [Ok(900)], "901..1000 is still owed");
	let fill = dynamic
		.requested_fill()
		.now_or_never()
		.expect("asked")
		.unwrap()
		.expect("a live track");
	assert_eq!(fill.start().group..fill.end(), 1000..1500);
	fill.refuse_groups(1000..1500, Error::Stream(StreamError::Old));
	assert_eq!(read(&mut ordered), [], "the gap waits behind 901..1000");

	ordered.update(ordered.subscription().with_max(None)).unwrap();
	producer.skip_groups(901..1000);
	assert_eq!(read(&mut ordered), [Err(1000..1500)]);
	assert!(
		dynamic.requested_fill().now_or_never().is_none(),
		"nothing is asked again"
	);
}

/// A skip forgotten into the feed's accounting no longer links the groups on either side,
/// so a time start between them waits for its upstream's answer even once both are held.
#[test]
#[cfg(feature = "async")]
fn a_forgotten_skip_is_no_group_to_place_a_time_start_from() {
	let mut producer = track_producer("test", Info::timed());
	producer.received();
	producer.anchored();
	// Asked from the live edge, so the feed's accounting starts wherever it lands.
	producer.request_start(None).unwrap();
	// GROUP 2000 says the group before it is 1000, which is still on its way.
	producer.skip_groups(1001..2000);
	write_group(&producer, 2000);
	producer.forget_drops(1001..2000);
	assert_eq!(
		producer.state.read().production.arrivals.first(),
		Some(1001),
		"the skip is accounted"
	);
	assert_eq!(
		producer.state.read().containing(1500, Duration::MAX),
		Containing::Unknown
	);
	let mut ordered = producer
		.subscribe(
			Subscription::default()
				.with_ranges([Range {
					start: crate::track::Start::Time(1500),
					end: None,
					..Default::default()
				}])
				.with_max(None),
		)
		.ordered();
	let mut next = || match ordered.next_item().now_or_never() {
		None => None,
		Some(Ok(Some(Item::Group(group)))) => Some(group.start),
		Some(res) => panic!("not a group: {:?}", res.map(|item| item.is_some())),
	};
	assert_eq!(next(), None, "1000 may still land");
	write_group(&producer, 1000);
	assert_eq!(next(), None, "a group between may have come and gone");
	producer.time_starts([(1500, Some(1000))]);
	assert_eq!(next(), Some(1000));
	assert_eq!(next(), Some(2000));
}

/// A range asked from another time says nothing of a reader's time start, even the oldest
/// group's starting past it: the publisher may have expired a group at or before the time
/// under that range's budget, or the copy may have evicted it. The reader keeps asking for
/// a range of its own until its answer places it.
#[test]
#[cfg(feature = "async")]
fn a_received_copy_places_no_time_start_by_another_range() {
	let producer = track_producer("test", Info::timed());
	producer.received();
	producer.anchored();
	write_group(&producer, 1000);

	let mut before = producer.subscribe(
		Subscription::default()
			.with_ranges([Range {
				start: crate::track::Start::Time(500),
				end: None,
				..Default::default()
			}])
			.with_max(None),
	);
	let placed = |subscriber: &mut Subscriber| {
		subscriber.resolved_keys([0])[0].map(|resolved| (resolved.start, resolved.floored))
	};
	producer.time_starts([(0, Some(1000)), (300, Some(1000))]);
	assert_eq!(placed(&mut before), None);
	assert!(before.poll_start(&kio::Waiter::noop()).is_pending());
	let asks = producer.subscription().map(|aggregate| aggregate.asks);
	assert_eq!(asks, Some(vec![500]));

	producer.time_starts([(500, Some(1000))]);
	assert_eq!(placed(&mut before), Some((1000, true)));
	assert!(before.poll_start(&kio::Waiter::noop()).is_ready());
	assert_eq!(drain(&mut before), vec![1000]);
	assert_eq!(
		producer.subscription().map(|aggregate| aggregate.asks),
		Some(Vec::new())
	);
}

/// A floor at or past a time start, as a pre-lite-07 wire's start sets, keeps out the group
/// containing that time unless it starts there, so where the range starts waits on nothing
/// a lite-07 copy has yet to place. Without the floor, it waits.
#[test]
#[cfg(feature = "async")]
fn a_floor_at_a_time_start_waits_on_no_placing() {
	let from = |time| {
		Subscription::default()
			.with_ranges([Range {
				start: crate::track::Start::Time(time),
				end: None,
				..Default::default()
			}])
			.with_max(None)
	};
	let producer = track_producer("test", Info::timed());
	producer.received();
	producer.anchored();
	write_group(&producer, 1000);

	let mut open = producer.subscribe(from(500));
	assert!(open.poll_start(&kio::Waiter::noop()).is_pending());
	let mut floored = producer.subscribe(from(500)).with_range(500..);
	assert!(floored.poll_start(&kio::Waiter::noop()).is_ready());
	let mut below = producer.subscribe(from(500)).with_range(499..);
	assert!(below.poll_start(&kio::Waiter::noop()).is_pending());
	assert_eq!(drain(&mut floored), vec![1000]);
}

/// An upstream answer that lands after a lite-07 copy's end was declared still places the
/// join: the end stops further answers, not one already given. A group below the end is
/// still missing, so the groups held measure nothing, and without it the join would wait.
#[test]
#[cfg(feature = "async")]
fn a_received_copy_takes_an_answer_landing_after_its_end() {
	let past = Subscription::default().with_ranges([Range::from(Start::within(Duration::ZERO))]);
	let mut producer = track_producer("test", Info::default());
	producer.received();
	producer.anchored();
	producer.answers_joins();
	let mut reader = producer.subscribe(past);
	let start = Timestamp::unscaled(0);
	let mut group = producer.create_empty(group::Info { start: 0 }).unwrap();
	group.write_frame(Frame::new(start, &b"x"[..])).unwrap();
	group.finish().unwrap();
	producer.finish_at(Position::group(2)).unwrap();
	assert_eq!(drain_groups(&mut reader), Vec::<u64>::new(), "waits on its upstream");

	producer.answer_join(None, None, Some(0), Duration::ZERO);
	assert_eq!(drain_groups(&mut reader), vec![0]);
}

/// A join already placed, as a route switch asks a new copy for one, settles nothing for
/// a live join beside it still waiting on its upstream's answer: where delivery starts
/// waits on that answer, since a publisher starting before it names no start for the
/// join, for good.
#[test]
#[cfg(feature = "async")]
fn a_placed_join_waits_on_an_unanswered_one_to_start() {
	let mut both = Subscription::default().with_ranges([Range::from(Start::LATEST), Range::from(Start::LATEST)]);
	both.placed = [(1, 0)].into();
	let producer = track_producer("test", Info::default());
	producer.received();
	producer.anchored();
	producer.answers_joins();
	let mut group = producer.create_empty(group::Info { start: 0 }).unwrap();
	group
		.write_frame(Frame::new(Timestamp::unscaled(0), &b"x"[..]))
		.unwrap();
	group.finish().unwrap();
	let mut reader = producer.subscribe(both);
	let starts = |reader: &mut Subscriber| -> Vec<Option<u64>> {
		reader
			.resolved_keys([0, 1])
			.into_iter()
			.map(|resolved| resolved.map(|resolved| resolved.start))
			.collect()
	};
	assert_eq!(starts(&mut reader), vec![None, Some(0)]);
	assert!(
		reader.poll_start(&kio::Waiter::noop()).is_pending(),
		"waits on the answer"
	);

	producer.answer_join(Some(Duration::ZERO), None, Some(0), Duration::ZERO);
	assert!(reader.poll_start(&kio::Waiter::noop()).is_ready());
	assert_eq!(starts(&mut reader), vec![Some(0), Some(0)]);
}

/// A lite-07 copy whose end was declared before any answer, once every group below it
/// arrived, places a join past every group as a time start from 0, even while the last
/// group still fills: no answer comes, and its read ends with the feed.
#[test]
#[cfg(feature = "async")]
fn a_complete_received_copy_places_a_join_past_every_group() {
	let past = Subscription::default().with_ranges([Range::from(Start::within(Duration::ZERO))]);
	let mut producer = track_producer("test", Info::default());
	producer.received();
	producer.anchored();
	producer.answers_joins();
	let mut reader = producer.subscribe(past);
	let start = Timestamp::unscaled(0);
	let mut group = producer.create_empty(group::Info { start: 0 }).unwrap();
	group.write_frame(Frame::new(start, &b"x"[..])).unwrap();
	producer.finish_at(Position::group(1)).unwrap();
	assert_eq!(drain_groups(&mut reader), vec![0]);
	group.finish().unwrap();
}

/// A lite-07 copy's end alone leaves a waiting join to its upstream's answer, which may come
/// as late as the end: the read neither ends nor places it from the cache. Its settled end
/// can land on another thread between a read settling its window and walking the track: the
/// join then places at the group the walk passed, rather than the read ending without it.
#[test]
#[cfg(feature = "async")]
fn a_read_finding_the_end_places_its_waiting_join_first() {
	for ordered in [false, true] {
		let mut producer = track_producer("test", Info::default());
		producer.received();
		producer.anchored();
		producer.proven();
		producer.answers_joins();
		let mut reader = producer.subscribe(Subscription::default().with_ranges([Range::from(Start::LATEST)]));
		let mut group = producer.create_empty(group::Info { start: 0 }).unwrap();
		group
			.write_frame(Frame::new(Timestamp::unscaled(0), &b"x"[..]))
			.unwrap();
		group.finish().unwrap();
		assert_eq!(drain_groups(&mut reader), Vec::<u64>::new(), "waits on its upstream");
		producer.finish_at(Position::group(1)).unwrap();
		assert_eq!(
			drain_groups(&mut reader),
			Vec::<u64>::new(),
			"the end alone waits on it"
		);

		let Inner::Plain(cursor) = &mut reader.inner else {
			unreachable!("a plain track");
		};
		let noop = kio::Waiter::noop();
		cursor.sync();
		producer.finish_shared().unwrap();
		let Poll::Ready(Ok(drift)) = cursor.poll_drift(&cursor.servable, &noop) else {
			panic!("a drift");
		};
		let walked = match ordered {
			true => cursor.poll_next_with(cursor.next_key.max(cursor.floor()), drift, &noop),
			false => cursor.poll_recv_with(drift, Pick::Next, &noop),
		};
		let Poll::Ready(Ok(Walked::Again)) = walked else {
			panic!("ordered={ordered}: the read ended without the group");
		};
		let peeked = match ordered {
			true => cursor.poll_peek_next(&noop),
			false => cursor.poll_peek_recv(Pick::Next, &noop),
		};
		let Poll::Ready(Ok(Some(peeked))) = peeked else {
			panic!("ordered={ordered}: the read started over without the group");
		};
		assert_eq!(peeked.group.start, 0, "ordered={ordered}");
	}
}

/// An untimed copy whose upstream answers no join, such as a moq-transport one, places a
/// join past every group as a time start from 0 while its feed runs: no group it holds
/// ever arrived that long ago, and no answer comes to wait for.
#[test]
#[cfg(feature = "async")]
fn an_unanswered_copy_places_a_join_past_every_group_at_once() {
	let past = Subscription::default().with_ranges([Range::from(Start::within(Duration::from_secs(1)))]);
	let producer = track_producer("test", Info::default());
	producer.received();
	producer.anchored();
	let mut reader = producer.subscribe(past);
	let mut group = producer.create_empty(group::Info { start: 0 }).unwrap();
	group
		.write_frame(Frame::new(Timestamp::unscaled(0), &b"x"[..]))
		.unwrap();
	group.finish().unwrap();
	assert_eq!(drain_groups(&mut reader), vec![0]);
}

/// The same on a timed copy, for a join whose target no group held proves: once every
/// group below the end arrived, it starts as a time start, even while the last group fills.
#[test]
#[cfg(feature = "async")]
fn a_complete_received_copy_places_a_timed_join_it_cannot_prove() {
	let at = 1_000_000;
	let join = Subscription::default().with_ranges([Range::from(Start::Live {
		min: Some(Duration::from_millis(10)),
		max: None,
	})]);
	let mut producer = track_producer(
		"test",
		Info::default().with_timescale(Timescale::MICRO).with_max_age(None),
	);
	producer.received();
	producer.anchored();
	producer.answers_joins();
	let mut reader = producer.subscribe(join);
	let mut group = producer.create_empty(group::Info { start: at }).unwrap();
	group
		.write_frame(Frame::new(Timestamp::from_micros(at).unwrap(), &b"x"[..]))
		.unwrap();
	producer.finish_at(Position::group(at + 1)).unwrap();
	assert_eq!(drain_groups(&mut reader), vec![at]);
	group.finish().unwrap();
}

/// A copy whose wire reports no starts, once every group below its end arrived, places a
/// join no frame measures yet at the oldest group held: the read ends with the feed, before
/// the last group's first frame need arrive.
#[test]
#[cfg(feature = "async")]
fn a_complete_received_copy_places_a_join_no_frame_measures() {
	let join = Subscription::default().with_ranges([Range::from(Start::Live {
		min: Some(Duration::from_secs(40)),
		max: Some(Duration::from_secs(40)),
	})]);
	let mut producer = track_producer(
		"test",
		Info::default().with_timescale(Timescale::MICRO).with_max_age(None),
	);
	producer.received();
	let mut reader = producer.subscribe(join);
	let mut group = producer.create_empty(group::Info { start: 2 }).unwrap();
	producer.finish_at(Position::group(3)).unwrap();
	assert_eq!(drain_groups(&mut reader), vec![2]);
	group
		.write_frame(Frame::new(Timestamp::from_micros(2).unwrap(), &b"x"[..]))
		.unwrap();
	group.finish().unwrap();
}

/// A lite-07 copy holds only part of the track, so it places a live join only where its
/// upstream answered a range asking the same join after the reader began waiting, never
/// from the groups it holds, which measure no live edge. Meanwhile the join reads nothing
/// and the copy's demand asks it upstream.
#[test]
#[cfg(feature = "async")]
fn a_received_copy_places_a_live_join_only_from_its_upstreams_answer() {
	let join = |millis| {
		Subscription::default().with_ranges([Range::from(Start::Live {
			min: Some(Duration::from_millis(millis)),
			max: None,
		})])
	};
	let placed = |subscriber: &mut Subscriber| subscriber.resolved_range(0).map(|resolved| resolved.start);
	let asked = |producer: &Producer| {
		let demand = producer.subscription().unwrap_or_default();
		demand.joins.iter().map(|join| (join.min, join.end)).collect::<Vec<_>>()
	};
	let producer = track_producer("test", Info::timed());
	producer.received();
	producer.anchored();
	producer.answers_joins();
	write_group(&producer, 9);

	// The groups held would place both, but only upstream knows its live edge.
	let mut live = producer.subscribe(join(0));
	let mut behind = producer.subscribe(join(2));
	assert_eq!((placed(&mut live), placed(&mut behind)), (None, None));
	assert_eq!(drain_groups(&mut live), Vec::<u64>::new(), "reads nothing meanwhile");
	assert_eq!(
		asked(&producer),
		[(Some(Duration::ZERO), None), (Some(Duration::from_millis(2)), None)]
	);

	// Upstream answers each join where its live edge was.
	producer.answer_join(Some(Duration::ZERO), None, Some(9), Duration::MAX);
	producer.answer_join(Some(Duration::from_millis(2)), None, Some(7), Duration::MAX);
	write_group(&producer, 7);
	assert_eq!((placed(&mut live), placed(&mut behind)), (Some(9), Some(7)));
	let mut groups = drain_groups(&mut behind);
	groups.sort_unstable();
	assert_eq!(groups, [7, 9]);
	assert_eq!(asked(&producer), []);

	// A later reader of the same join takes no answer from before it began waiting: the
	// live edge has moved since. It asks again.
	let mut later = producer.subscribe(join(2));
	assert_eq!(placed(&mut later), None);
	assert_eq!(asked(&producer), [(Some(Duration::from_millis(2)), None)]);
	producer.answer_join(Some(Duration::from_millis(2)), None, Some(9), Duration::MAX);
	assert_eq!(placed(&mut later), Some(9));
	assert_eq!(placed(&mut behind), Some(7), "an earlier reader stays where it started");
}

/// A relay's cache ceiling caps the live join its copy asks upstream, so the answer comes
/// back under that cap. It still places a reader asking no limit, whose join is the one
/// asked: the copy asks nothing wider, so waiting for a wider answer would wait forever.
/// Under no ceiling, a narrower answer places only the readers within it.
#[test]
#[cfg(feature = "async")]
fn a_live_join_takes_the_answer_its_cache_ceiling_capped() {
	let ceiling = Duration::from_secs(30);
	for (cache_duration, max, placed) in [
		(Some(ceiling), None, true),
		(Some(ceiling), Some(ceiling * 2), true),
		(Some(ceiling), Some(ceiling), true),
		(None, None, false),
		(None, Some(ceiling * 2), false),
		(None, Some(ceiling), true),
	] {
		let case = format!("ceiling={cache_duration:?} max={max:?}");
		let producer = Producer::new(
			Arc::new(broadcast::Info {
				cache_duration,
				..Default::default()
			}),
			"test",
			Info::timed(),
		);
		producer.received();
		producer.await_edge();
		producer.anchored();
		producer.answers_joins();
		let mut reader = producer.subscribe(Subscription::default().with_ranges([Range::from(Start::Live {
			min: Some(Duration::ZERO),
			max,
		})]));
		// What the copy asks upstream: the reader's join, capped by the ceiling.
		let asked = producer.subscription().unwrap().widest();
		let wanted = subscription::budget(max);
		assert_eq!(asked, cache_duration.map_or(wanted, |cap| cap.min(wanted)), "{case}");

		// The group's stream lands before the answer that places the join there, which
		// comes back under the ceiling.
		let mut group = producer.create_empty(group::Info { start: 3513 }).unwrap();
		let mut live = producer.clone();
		live.answer_join(Some(Duration::ZERO), None, Some(3513), ceiling);
		live.report_edge(3513);
		live.set_live(Some(Position { group: 3513, frame: 0 }), Some(true), Some(3513))
			.unwrap();
		live.answer_edge();
		group
			.write_frame(Frame::new(Timestamp::from_millis(3513).unwrap(), &b"x"[..]))
			.unwrap();
		group.finish().unwrap();
		let expected: &[u64] = if placed { &[3513] } else { &[] };
		assert_eq!(drain_groups(&mut reader), expected, "{case}");
	}
}

/// A front's copy, edited to add a live join its reader added before the copy's upstream
/// answered it, places the join from that answer: the reader's tick is noted before the
/// copy's window places the range.
#[test]
fn a_copy_edited_with_a_readers_tick_places_from_an_earlier_answer() {
	let lag = Some(Duration::from_millis(2));
	let producer = track_producer("test", Info::timed());
	producer.received();
	producer.anchored();
	producer.answers_joins();
	write_group(&producer, 9);
	let mut copy = producer.subscribe(Subscription::default().with_ranges([Range::groups(9..)]).with_max(None));
	assert_eq!(drain_groups(&mut copy), [9]);

	// The reader added its join, then the copy's upstream answered it.
	let added = demand::join_tick();
	producer.answer_join(lag, None, Some(9), Duration::MAX);
	let edit = Edit {
		placed: Default::default(),
		retire: Vec::new(),
		add: vec![(1, Range::from(Start::Live { min: lag, max: None }))],
	};
	copy.edit_stamped(edit, [(1, added)]).unwrap();
	assert_eq!(copy.resolved_range(1).map(|resolved| resolved.start), Some(9));
	assert_eq!(producer.subscription().unwrap_or_default().joins, []);
}

/// A reader asking the same live join with two ranges waits on it once: retiring them one
/// at a time leaves nothing asked.
#[test]
fn a_reader_asking_one_join_twice_withdraws_it_once() {
	let lag = Range::from(Start::Live {
		min: Some(Duration::from_millis(2)),
		max: Some(std::time::Duration::ZERO),
	});
	let asked = |producer: &Producer| producer.subscription().unwrap_or_default().joins.len();
	let producer = track_producer("test", Info::timed());
	producer.received();
	producer.anchored();
	producer.answers_joins();
	write_group(&producer, 9);

	let subscription = Subscription::default().with_max(None);
	let mut reader = producer.subscribe(subscription.clone().with_ranges([lag, lag]));
	assert_eq!(drain_groups(&mut reader), Vec::<u64>::new());
	assert_eq!(asked(&producer), 1);
	reader.update(subscription.clone().with_ranges([lag])).unwrap();
	assert_eq!(drain_groups(&mut reader), Vec::<u64>::new());
	assert_eq!(asked(&producer), 1, "the other range still waits");
	reader.update(subscription.with_ranges([Range::groups(9..)])).unwrap();
	assert_eq!(drain_groups(&mut reader), [9]);
	assert_eq!(asked(&producer), 0, "no reader waits on it");
}

/// Readers waiting on the same join share its answer within the `max` it was asked under,
/// since that `max` may have bounded the answering relay's copy. A wider reader asks
/// again. The copy asks upstream once, under the widest.
#[test]
#[cfg(feature = "async")]
fn a_received_copy_shares_a_join_answer_within_its_budget() {
	let join = |max| {
		Subscription::default().with_ranges([Range::from(Start::Live {
			min: Some(Duration::from_millis(2)),
			max,
		})])
	};
	let placed = |subscriber: &mut Subscriber| subscriber.resolved_range(0).map(|resolved| resolved.start);
	let second_budget = Duration::from_secs(1);
	let producer = track_producer("test", Info::timed());
	producer.received();
	producer.anchored();
	producer.answers_joins();
	write_group(&producer, 7);

	let mut first = producer.subscribe(join(Some(Duration::from_millis(500))));
	let mut second = producer.subscribe(join(Some(second_budget)));
	let mut wider = producer.subscribe(join(None));
	assert_eq!(placed(&mut first), None);
	let budgets = producer.subscription().unwrap_or_default().joins;
	assert_eq!(
		budgets.iter().map(|join| join.budget).collect::<Vec<_>>(),
		[Duration::MAX],
		"asked under the widest waiting"
	);

	// An answer judged under a narrower max places only the readers within it.
	producer.answer_join(Some(Duration::from_millis(2)), None, Some(7), second_budget);
	assert_eq!(
		[placed(&mut first), placed(&mut second), placed(&mut wider)],
		[Some(7), Some(7), None]
	);
	let budgets = producer.subscription().unwrap_or_default().joins;
	assert_eq!(
		budgets.iter().map(|join| join.budget).collect::<Vec<_>>(),
		[Duration::MAX]
	);
	producer.answer_join(Some(Duration::from_millis(2)), None, Some(7), Duration::MAX);
	assert_eq!(placed(&mut wider), Some(7));
}

/// A declared end may arrive before the groups below it, so a live join the held groups
/// can't prove waits for the final edge. Once the end settles, with the producer still held,
/// it resolves from that edge as a time start rather than waiting forever on an answer that
/// won't come. Mirrors JS
/// `track: a declared end resolves an unproven live join`.
#[test]
#[cfg(feature = "async")]
fn a_settled_end_resolves_an_unproven_live_join_from_the_final_edge() {
	let mut producer = track_producer("test", Info::timed());
	producer.received();
	elapse(&producer, Duration::ZERO);
	producer.anchored();
	producer.answers_joins();
	write_group(&producer, 1000);
	write_group(&producer, 3000);
	producer.finish_at(Position::group(6001)).unwrap();
	let join = Subscription::default()
		.with_ranges([Range::from(Start::Live {
			min: Some(Duration::from_millis(1000)),
			max: Some(std::time::Duration::ZERO),
		})])
		.with_max(Duration::from_secs(10));
	let mut reader = producer.subscribe(join);
	assert_eq!(drain_groups(&mut reader), Vec::<u64>::new(), "the edge isn't final yet");
	write_group(&producer, 4000);
	write_group(&producer, 6000);
	assert_eq!(drain_groups(&mut reader), Vec::<u64>::new(), "the gaps are still owed");
	// The gaps are given up a grace later, with the producer still held: the end settles.
	elapse(&producer, Duration::from_secs(3600));
	// A time start at 5000, a second behind the final edge, never the stale edge's 2000: it
	// reads from there while its lookup asks upstream for the group containing it.
	assert_eq!(drain_groups(&mut reader), vec![6000]);
}

/// A received lite-07 copy's join answered with a group stays placed there once the end is
/// declared, at any lag: the copy holds only the groups from where its feed started, so the
/// edge it measures may fall behind all of them, and its newest group is past the answer.
/// One joining after the answer can't take it. Mirrors JS
/// `track: a received copy keeps a join answer past its declared end`.
#[test]
#[cfg(feature = "async")]
fn a_received_copy_keeps_a_join_answer_past_its_declared_end() {
	for min in [Some(Duration::ZERO), Some(Duration::from_millis(1000))] {
		let mut producer = track_producer("test", Info::timed());
		producer.received();
		producer.anchored();
		producer.answers_joins();
		let join = Subscription::default().with_ranges([Range::from(Start::Live {
			min,
			max: Some(Duration::from_secs(1)),
		})]);
		let mut reader = producer.subscribe(join.clone());
		producer.answer_join(min, None, Some(4000), Duration::from_secs(1));
		// An end past the groups held, still owed the ones between.
		producer.finish_at(Position::group(7001)).unwrap();
		write_group(&producer, 4000);
		write_group(&producer, 6000);
		let start = reader.resolved_range(0).map(|resolved| resolved.start);
		assert_eq!(start, Some(4000), "{min:?}");
		assert_eq!(drain_groups(&mut reader), [6000, 4000], "{min:?}");
		let mut later = producer.subscribe(join);
		let start = later.resolved_range(0).map(|resolved| resolved.start);
		assert_ne!(start, Some(4000), "{min:?}");
	}
}

/// A bounded live join answered with nothing to deliver still delivers nothing once the end
/// is declared, rather than wait on groups that can't measure it. Mirrors JS
/// `track: a bounded join answered empty delivers nothing past a declared end`.
#[test]
#[cfg(feature = "async")]
fn a_received_copy_keeps_an_empty_join_answer_past_its_declared_end() {
	let min = Some(Duration::from_millis(200));
	let mut producer = track_producer("test", Info::timed());
	producer.received();
	producer.anchored();
	producer.answers_joins();
	let join = Subscription::default().with_ranges([Range {
		start: Start::Live { min, max: None },
		end: Some(500),
		..Default::default()
	}]);
	let mut reader = producer.subscribe(join);
	producer.answer_join(min, Some(500), None, Duration::MAX);
	// An end past the groups held, still owed the ones between.
	producer.finish_at(Position::group(7001)).unwrap();
	write_group(&producer, 1000);
	assert!(reader.resolved_range(0).is_some());
	assert!(reader.poll_start(&kio::Waiter::noop()).is_ready());
	assert_eq!(drain_groups(&mut reader), Vec::<u64>::new());
}

/// A bounded live join that upstream answers with nothing to deliver, its start past its
/// end, delivers nothing.
#[test]
#[cfg(feature = "async")]
fn a_received_copy_delivers_nothing_for_a_join_answered_empty() {
	let producer = track_producer("test", Info::timed());
	producer.received();
	producer.anchored();
	producer.answers_joins();
	write_group(&producer, 1000);
	let min = Some(Duration::from_millis(200));
	let join = Subscription::default()
		.with_ranges([Range {
			start: Start::Live {
				min,
				max: Some(std::time::Duration::ZERO),
			},
			end: Some(500),
			..Default::default()
		}])
		.with_max(None);
	let mut reader = producer.subscribe(join);
	assert!(reader.resolved_range(0).is_none());
	producer.answer_join(min, Some(500), None, Duration::MAX);
	assert!(reader.resolved_range(0).is_some());
	assert!(reader.poll_start(&kio::Waiter::noop()).is_ready());
	assert_eq!(drain_groups(&mut reader), Vec::<u64>::new());
}

/// A producer places a live join inside a group it holds whose frames reach past the
/// join's time, with no newer group yet: groups never overlap, so no later one starts
/// before those frames. Mirrors JS `#join`.
#[test]
#[cfg(feature = "async")]
fn a_live_join_starts_inside_a_held_group() {
	let producer = track_producer("test", Info::timed());
	let mut group = producer.create_empty(group::Info { start: 1000 }).unwrap();
	for millis in (1000..=1900).step_by(100) {
		group
			.write_frame(Frame::new(
				Timestamp::from_millis(millis).unwrap(),
				bytes::Bytes::from_static(b"x"),
			))
			.unwrap();
	}
	let join = Subscription::default()
		.with_ranges([Range::from(Start::Live {
			min: Some(Duration::from_millis(200)),
			max: Some(std::time::Duration::ZERO),
		})])
		.with_max(None);
	let mut reader = producer.subscribe(join);
	assert_eq!(reader.resolved_range(0).map(|resolved| resolved.start), Some(1000));
}

#[test]
#[cfg(feature = "async")]
fn a_late_lower_group_within_the_budget_is_delivered() {
	let producer = track_producer("test", Info::timed());
	for (key, millis) in [(5, 1000), (6, 2000), (7, 3000)] {
		let mut group = producer.create_empty(group::Info { start: key }).unwrap();
		group
			.write_frame(Frame::new(
				Timestamp::from_millis(millis).unwrap(),
				bytes::Bytes::from_static(b"x"),
			))
			.unwrap();
		group.finish().unwrap();
	}

	let mut subscriber = producer.subscribe(Subscription::default().with_max(Duration::from_secs(5)));
	assert_eq!(drain(&mut subscriber), vec![7, 6, 5]);

	// Arriving below everything already delivered is not what makes content stale:
	// the budget is the only gate, and this straggler's timestamp is within it. A
	// consumer that needs key order reorders (or drops) it itself.
	let mut late = producer.create_empty(group::Info { start: 4 }).unwrap();
	late.write_frame(Frame::new(
		Timestamp::from_millis(500).unwrap(),
		bytes::Bytes::from_static(b"late"),
	))
	.unwrap();
	late.finish().unwrap();
	assert_eq!(drain(&mut subscriber), vec![4]);
}

#[test]
#[cfg(feature = "async")]
fn drift_is_measured_in_presentation_time_not_arrival_time() {
	let mut producer = track_producer("test", Info::timed());
	// A relay ingesting a backlog creates every group at once, so arrival time says
	// they are all equally fresh. Their timestamps say otherwise, which is the whole
	// point of measuring in presentation time.
	for second in 0..4 {
		append_at(&mut producer, second * 1000);
	}

	let mut subscriber = producer.subscribe(Subscription::default().with_max(Duration::from_millis(1500)));
	assert_eq!(drain(&mut subscriber), vec![3, 2, 1]);
}

#[test]
#[cfg(feature = "async")]
fn a_stamped_successor_expires_an_unstamped_group() {
	let mut producer = track_producer("test", Info::timed());
	let mut subscriber = producer.subscribe(None);
	let _open = producer.append_next().unwrap(); // seq 0 stalls before its first frame

	append_at(&mut producer, 1000); // seq 1 proves the live feed moved on

	// The candidate needs no timestamp of its own: its reach is where its stamped
	// successor begins, which the zero budget already puts out of range.
	assert_eq!(drain(&mut subscriber), vec![1]);
}

#[kio::test]
#[cfg(feature = "async")]
async fn a_handed_out_group_expires_while_its_first_frame_is_stalled() {
	let mut producer = track_producer("test", Info::timed());
	let mut subscriber = producer.subscribe(None);
	let _writer_1 = producer.append_next().unwrap();

	let mut stalled = subscriber.recv_group().await.unwrap().expect("stalled group");
	let pending = kio::clock::sim::spawn(async move { stalled.read_frame().await });
	kio::clock::sim::yield_now().await;
	assert!(
		!pending.is_finished(),
		"the empty live edge still waits for its first frame"
	);

	elapse(&producer, Duration::from_secs(1));
	append_at(&mut producer, 1000);

	// The producer never finished it, so even an empty prefix is not the group.
	let result = pending.await.unwrap();
	assert!(
		matches!(result, Err(Error::Stream(StreamError::Old))),
		"the held group fails: {result:?}"
	);
}

/// A first timestamp on a *newer* group can convict a held one, so the held reader has
/// to be woken by it. The conviction needs a group beyond the held one's successor:
/// a group is bounded by where its successor begins, so the successor itself never
/// proves it stale.
#[kio::test]
#[cfg(feature = "async")]
async fn a_handed_out_group_wakes_when_a_newer_group_gets_its_first_timestamp() {
	let mut producer = track_producer("test", Info::timed());
	let mut subscriber = producer.subscribe(
		Subscription::default()
			.with_max(Duration::from_millis(500))
			.ordered(Order::Ascending),
	);
	let mut old = producer.append_next().unwrap();
	old.write_frame(Frame::new(old.key_time(), bytes::Bytes::from_static(b"old")))
		.unwrap();

	// Group 1 bounds group 0's reach at 1s.
	append_at(&mut producer, 1000);

	let mut held = subscriber.recv_group().await.unwrap().expect("old group");
	assert!(held.read_frame().await.unwrap().is_some());

	let mut live = producer.append_next().unwrap();
	let pending = kio::clock::sim::spawn(async move { held.read_frame().await });
	kio::clock::sim::yield_now().await;
	assert!(!pending.is_finished(), "the newer group has no timestamp yet");

	// 2s edge against group 0's 1s reach: a full second past the budget.
	live.write_frame(Frame::new(
		Timestamp::from_millis(2000).unwrap(),
		bytes::Bytes::from_static(b"live"),
	))
	.unwrap();
	kio::clock::sim::yield_now().await;

	assert!(pending.is_finished(), "the new presentation edge wakes the held reader");
	// Drained but never finished, so the budget fails the group.
	let result = pending.await.unwrap();
	assert!(
		matches!(result, Err(Error::Stream(StreamError::Old))),
		"the held group fails: {result:?}"
	);
}

/// An appended group wakes only the parked reads whose expiry it crosses, plus the
/// newest, whose successor it is. A 2s audio backlog at 400 groups/s parks ~800 reads,
/// and waking every one per append pins a publisher's runtime.
#[test]
fn an_append_wakes_only_the_parked_reads_it_expires() {
	struct Count(std::sync::atomic::AtomicUsize);
	impl std::task::Wake for Count {
		fn wake(self: Arc<Self>) {
			self.wake_by_ref();
		}
		fn wake_by_ref(self: &Arc<Self>) {
			self.0.fetch_add(1, Ordering::SeqCst);
		}
	}

	const FRAME: u64 = 2500; // micros, one Opus frame per group
	const PARKED: u64 = 64;
	let producer = track_producer("test", Info::timed());
	let mut subscriber = producer.subscribe(
		Subscription::default()
			.with_max(Duration::from_millis(200))
			.ordered(Order::Ascending),
	);
	// Left open, so every read parks instead of ending.
	let _open: Vec<_> = (0..PARKED)
		.map(|i| {
			let mut group = producer.append_next().unwrap();
			group
				.write_frame(Frame::new(
					Timestamp::from_micros(i * FRAME).unwrap(),
					bytes::Bytes::from_static(b"x"),
				))
				.unwrap();
			group
		})
		.collect();

	let counts: Vec<_> = (0..PARKED)
		.map(|_| Arc::new(Count(std::sync::atomic::AtomicUsize::new(0))))
		.collect();
	let waiters: Vec<_> = counts
		.iter()
		.map(|count| kio::Waiter::new(std::task::Waker::from(count.clone())))
		.collect();
	let mut held: Vec<_> = waiters
		.iter()
		.map(|waiter| {
			let Poll::Ready(Ok(Some(mut group))) = subscriber.poll_recv_group(waiter) else {
				panic!("every group is cached");
			};
			assert!(matches!(group.poll_read_frame(waiter), Poll::Ready(Ok(Some(_)))));
			group
		})
		.collect();
	for (group, waiter) in held.iter_mut().zip(&waiters) {
		assert!(group.poll_read_frame(waiter).is_pending(), "nothing is stale yet");
	}
	for count in &counts {
		count.0.store(0, Ordering::SeqCst);
	}

	// Read `i` can reach its successor's start, `(i + 1) * FRAME`, so an edge at 210ms
	// puts reads 0..=3 a full 200ms behind and leaves every later one in budget.
	let mut next = producer.append_next().unwrap();
	next.write_frame(Frame::new(
		Timestamp::from_micros(210_000).unwrap(),
		bytes::Bytes::from_static(b"x"),
	))
	.unwrap();

	let woken: Vec<_> = (0..PARKED)
		.filter(|&i| counts[i as usize].0.load(Ordering::SeqCst) > 0)
		.collect();
	assert_eq!(
		woken,
		vec![0, 1, 2, 3, PARKED - 1],
		"only the expired reads and the newest wake"
	);

	for (i, (group, waiter)) in held.iter_mut().zip(&waiters).enumerate() {
		let result = group.poll_read_frame(waiter);
		if i < 4 {
			assert!(
				matches!(result, Poll::Ready(Err(Error::Stream(StreamError::Old)))),
				"read {i} expired: {result:?}"
			);
		} else {
			assert!(result.is_pending(), "read {i} is in budget: {result:?}");
		}
	}
}

/// A parked read wakes only once the edge reaches its deadline: its successor's start
/// plus its budget. A first frame below the edge moves nothing, and a new edge short of
/// the deadline cannot convict it, so neither wakes it.
#[test]
#[cfg(feature = "async")]
fn a_parked_read_wakes_only_once_the_edge_reaches_its_deadline() {
	let mut producer = track_producer("test", Info::timed());
	let mut subscriber = producer.subscribe(
		Subscription::default()
			.with_max(Duration::from_secs(10))
			.ordered(Order::Ascending),
	);
	let mut head = producer.append_next().unwrap();
	head.write_frame(Frame::new(head.key_time(), bytes::Bytes::from_static(b"head")))
		.unwrap();
	append_at(&mut producer, 1000); // the successor bounds the head's reach
	let mut between = producer.append_next().unwrap();
	append_at(&mut producer, 3000); // the edge

	let mut held = subscriber
		.recv_group()
		.now_or_never()
		.unwrap()
		.unwrap()
		.expect("head group");
	assert_eq!(held.start, 0);
	assert!(held.read_frame().now_or_never().unwrap().unwrap().is_some());

	let woken = Arc::new(std::sync::atomic::AtomicBool::new(false));
	let waker = futures::task::waker(Arc::new(FlagWake(woken.clone())));
	let mut cx = std::task::Context::from_waker(&waker);
	let mut next = std::pin::pin!(held.read_frame());
	assert!(next.as_mut().poll(&mut cx).is_pending());

	between
		.write_frame(Frame::new(
			Timestamp::from_millis(2000).unwrap(),
			bytes::Bytes::from_static(b"x"),
		))
		.unwrap();
	assert!(
		!woken.load(Ordering::SeqCst),
		"a first frame below the edge moves neither the reach nor the edge"
	);

	let mut beyond = producer.append_next().unwrap();
	beyond
		.write_frame(Frame::new(
			Timestamp::from_millis(4000).unwrap(),
			bytes::Bytes::from_static(b"x"),
		))
		.unwrap();
	assert!(!woken.load(Ordering::SeqCst), "a new edge short of the deadline");

	// The edge's own later frame reaches the deadline.
	beyond
		.write_frame(Frame::new(
			Timestamp::from_millis(11_000).unwrap(),
			bytes::Bytes::from_static(b"x"),
		))
		.unwrap();
	assert!(
		woken.load(Ordering::SeqCst),
		"the edge reaching the deadline wakes the read"
	);
	let result = next.as_mut().poll(&mut cx);
	assert!(
		matches!(result, Poll::Ready(Err(Error::Stream(StreamError::Old)))),
		"the head is stale: {result:?}"
	);
}

/// A copy whose readers keep resuming it at groups that never arrive keeps no more than
/// twice the loans its pool bills: those the pool reclaimed are forgotten as loans grow.
#[test]
#[cfg(feature = "async")]
fn reclaimed_loans_leave_the_copy() {
	let pool = cache::Pool::new(cache::Config::default().with_expiry(Duration::from_secs(1)));
	let producer = track_producer_pooled("test", pool.clone());
	let consumer = producer.consume();
	let head = |start: u64| {
		let mut prefix = group::Info { start }.produce();
		prefix
			.write_frame(Frame::new(Timestamp::from_millis(start).unwrap(), bytes::Bytes::new()))
			.unwrap();
		prefix.consume().handoff().head().unwrap()
	};
	let lent = |producer: &Producer| {
		producer
			.state
			.read()
			.copies
			.lent
			.lock()
			.unwrap()
			.loans
			.keys()
			.copied()
			.collect::<Vec<_>>()
	};
	consumer.lend_head(1, head(1));
	consumer.lend_head(2, head(2));
	assert_eq!(lent(&producer), [1, 2]);
	pool.step(Duration::from_secs(2));
	pool.sweep();
	assert_eq!(pool.used(), 0, "the sweep reclaimed both");
	// Forgotten once the loans double since the last pass, so a pass costs what was added.
	consumer.lend_head(3, head(3));
	consumer.lend_head(4, head(4));
	assert_eq!(lent(&producer), [3, 4]);
}

/// A reader the received group wakes already sees the skip its header passed over: a relay
/// names the skip below a group (a moq-transport Prior Group ID Gap) only as it serves it.
#[test]
#[cfg(feature = "async")]
fn a_received_group_lands_with_its_skip() {
	struct Gap {
		consumer: Consumer,
		seen: std::sync::Mutex<Option<u64>>,
	}
	impl futures::task::ArcWake for Gap {
		fn wake_by_ref(gap: &Arc<Self>) {
			*gap.seen.lock().unwrap() = Some(gap.consumer.skipped_below(9));
		}
	}

	let producer = track_producer("test", Info::default());
	let mut subscriber = producer.subscribe(replay());
	let gap = Arc::new(Gap {
		consumer: producer.consume(),
		seen: Default::default(),
	});
	let waiter = kio::Waiter::new(futures::task::waker(gap.clone()));
	assert!(subscriber.poll_recv_group(&waiter).is_pending());
	let Ok(Received::Group(_group)) = producer.create_group_at(group::Info { start: 9 }, 0, 5..9) else {
		panic!("nothing holds group 9");
	};
	assert_eq!(*gap.seen.lock().unwrap(), Some(4), "woken with the skip below");
}

/// A loan for a group the copy already caches still stands for a copy of it that lands
/// later and displaces the cached one, which adopts it as it lands.
#[test]
#[cfg(feature = "async")]
fn a_displacing_arrival_takes_the_loan() {
	let producer = track_producer("test", Info::timed());
	let consumer = producer.consume();
	let Received::Group(late) = producer.create_group_at(group::Info { start: 5 }, 2, 0..0).unwrap() else {
		panic!("nothing else holds group 5");
	};
	let mut prefix = group::Info { start: 5 }.produce();
	prefix
		.write_frame(Frame::new(Timestamp::from_millis(5).unwrap(), bytes::Bytes::new()))
		.unwrap();
	// One frame does not reach the cached copy's first, so that copy cannot adopt it.
	consumer.lend_head(5, prefix.consume().handoff().head().unwrap());
	assert_eq!(consumer.peek_group(5).expect("cached").first_frame(), 2);

	let Received::Group(wider) = producer.create_group_at(group::Info { start: 5 }, 1, 0..0).unwrap() else {
		panic!("a copy from frame 1 displaces one from frame 2");
	};
	assert_eq!(
		consumer.peek_group(5).expect("cached").first_frame(),
		0,
		"whole once visible"
	);
	drop((late, wider));
}

/// An arrival the head does not reach leaves the loan for a later, wider one.
#[test]
#[cfg(feature = "async")]
fn an_arrival_that_cannot_adopt_leaves_the_loan() {
	let producer = track_producer("test", Info::timed());
	let consumer = producer.consume();
	let mut prefix = group::Info { start: 5 }.produce();
	prefix
		.write_frame(Frame::new(Timestamp::from_millis(5).unwrap(), bytes::Bytes::new()))
		.unwrap();
	consumer.lend_head(5, prefix.consume().handoff().head().unwrap());
	let Received::Group(late) = producer.create_group_at(group::Info { start: 5 }, 2, 0..0).unwrap() else {
		panic!("nothing else holds group 5");
	};
	assert_eq!(
		consumer.peek_group(5).expect("cached").first_frame(),
		2,
		"one frame does not reach frame 2"
	);
	let Received::Group(wider) = producer.create_group_at(group::Info { start: 5 }, 1, 0..0).unwrap() else {
		panic!("a copy from frame 1 displaces one from frame 2");
	};
	assert_eq!(
		consumer.peek_group(5).expect("cached").first_frame(),
		0,
		"whole once visible"
	);
	drop((late, wider));
}

/// A drop is not final: a group arriving after one still takes the head lent for it.
#[test]
#[cfg(feature = "async")]
fn a_stale_drop_keeps_the_loan() {
	let producer = track_producer("test", Info::timed());
	let consumer = producer.consume();
	let mut prefix = group::Info { start: 7 }.produce();
	for _ in 0..2 {
		prefix
			.write_frame(Frame::new(Timestamp::from_millis(7).unwrap(), bytes::Bytes::new()))
			.unwrap();
	}
	consumer.lend_head(7, prefix.consume().handoff().head().unwrap());
	producer.give_up(7..8, Hole::stale(Duration::from_millis(1)));
	let Received::Group(late) = producer.create_group_at(group::Info { start: 7 }, 2, 0..0).unwrap() else {
		panic!("a stale drop does not refuse the group");
	};
	assert_eq!(
		consumer.peek_group(7).expect("cached").first_frame(),
		0,
		"whole once visible"
	);
	drop(late);
}

/// A copy lent the heads of two groups its readers resumed it at holds each whole as it
/// arrives partway through, from the moment a reader can see it.
#[test]
#[cfg(feature = "async")]
fn lent_heads_complete_each_group_as_it_arrives() {
	let producer = track_producer("test", Info::timed());
	let consumer = producer.consume();
	let head = |start: u64, frames: u64| {
		let mut prefix = group::Info { start }.produce();
		for _ in 0..frames {
			prefix
				.write_frame(Frame::new(Timestamp::from_millis(start).unwrap(), bytes::Bytes::new()))
				.unwrap();
		}
		prefix.consume().handoff().head().unwrap()
	};
	consumer.lend_head(7, head(7, 2));
	consumer.lend_head(9, head(9, 1));
	// A shorter loan for the same group leaves the longer one standing.
	consumer.lend_head(7, head(7, 1));
	// A group given up drops its loan.
	consumer.lend_head(8, head(8, 1));
	producer.skip_groups(8..9);
	assert!(
		!producer
			.modify()
			.unwrap()
			.copies
			.lent
			.get_mut()
			.unwrap()
			.loans
			.contains_key(&8)
	);
	// So does every one still waiting once the copy tears down.
	let aborted = track_producer("aborted", Info::timed());
	let reader = aborted.consume();
	reader.lend_head(3, head(3, 1));
	aborted.abort(Error::Stream(StreamError::Cancel)).unwrap();
	assert!(reader.with_state(|state| state.unwrap().read().copies.lent.lock().unwrap().loans.is_empty()));
	for (key, at) in [(7, 2), (9, 1)] {
		let Received::Group(group) = producer.create_group_at(group::Info { start: key }, at, 0..0).unwrap() else {
			panic!("nothing else holds group {key}");
		};
		let seen = consumer.peek_group(key).expect("cached");
		assert_eq!(seen.first_frame(), 0, "group {key} is whole once visible");
		drop(group);
	}
}

#[test]
#[cfg(feature = "async")]
fn an_adopted_high_pts_wakes_the_group_drift_deadline() {
	let mut producer = track_producer("test", Info::timed());
	let mut subscriber = producer.subscribe(
		Subscription::default()
			.with_max(Duration::from_secs(10))
			.ordered(Order::Ascending),
	);
	let mut old = producer.append_next().unwrap();
	old.write_frame(Frame::new(Timestamp::from_millis(0).unwrap(), bytes::Bytes::new()))
		.unwrap();
	append_at(&mut producer, 1000);
	let mut edge = producer.append_next().unwrap();
	edge.start_at(2).unwrap();
	edge.write_frame(Frame::new(Timestamp::from_millis(2000).unwrap(), bytes::Bytes::new()))
		.unwrap();
	let mut held = subscriber.recv_group().now_or_never().unwrap().unwrap().unwrap();
	assert!(held.read_frame().now_or_never().unwrap().unwrap().is_some());
	let woken = Arc::new(std::sync::atomic::AtomicBool::new(false));
	let waker = futures::task::waker(Arc::new(FlagWake(woken.clone())));
	let mut cx = std::task::Context::from_waker(&waker);
	let mut next = std::pin::pin!(held.read_frame());
	assert!(next.as_mut().poll(&mut cx).is_pending());
	let mut prefix = group::Info { start: 2 }.produce();
	for ms in [1500, 11_000] {
		prefix
			.write_frame(Frame::new(Timestamp::from_millis(ms).unwrap(), bytes::Bytes::new()))
			.unwrap();
	}
	let head = prefix.consume().handoff().head().unwrap();
	edge.handle().adopt_head(&head);
	assert_eq!(edge.handle().latest(), Some(Timestamp::from_millis(11_000).unwrap()));
	assert!(
		woken.load(Ordering::SeqCst),
		"the adopted prefix reaches the drift deadline"
	);
	assert!(matches!(
		next.as_mut().poll(&mut cx),
		Poll::Ready(Err(Error::Stream(StreamError::Old)))
	));
	old.finish().unwrap();
	edge.finish().unwrap();
	prefix.finish().unwrap();
}

/// An aborted edge hands the edge to a group between it and the successor, and neither
/// the abort nor that group's frames touch the track, so the read must still wake.
#[test]
#[cfg(feature = "async")]
fn a_parked_read_watches_its_edge_abort() {
	let mut producer = track_producer("test", crate::track::Info::timed());
	let mut subscriber = producer.subscribe(
		Subscription::default()
			.with_max(Duration::from_secs(5))
			.ordered(Order::Ascending),
	);
	let mut head = producer.append_next().unwrap();
	head.write_frame(Frame::new(head.key_time(), bytes::Bytes::from_static(b"head")))
		.unwrap();
	append_at(&mut producer, 1000); // the successor bounds the head's reach
	let mut between = producer.append_next().unwrap();
	let mut edge = producer.append_next().unwrap();
	edge.write_frame(Frame::new(
		Timestamp::from_millis(2000).unwrap(),
		bytes::Bytes::from_static(b"x"),
	))
	.unwrap();
	let edge = edge.finish().unwrap();

	let mut held = subscriber
		.recv_group()
		.now_or_never()
		.unwrap()
		.unwrap()
		.expect("head group");
	assert_eq!(held.start, 0);
	assert!(held.read_frame().now_or_never().unwrap().unwrap().is_some());

	let woken = Arc::new(std::sync::atomic::AtomicBool::new(false));
	let waker = futures::task::waker(Arc::new(FlagWake(woken.clone())));
	let mut cx = std::task::Context::from_waker(&waker);
	let mut next = std::pin::pin!(held.read_frame());
	assert!(next.as_mut().poll(&mut cx).is_pending());

	edge.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
	// Starts between its neighbors, then runs past the deadline.
	for millis in [1500, 10_000] {
		between
			.write_frame(Frame::new(
				Timestamp::from_millis(millis).unwrap(),
				bytes::Bytes::from_static(b"x"),
			))
			.unwrap();
	}
	assert!(
		woken.load(Ordering::SeqCst),
		"the edge's abort, then a new edge below it, lost the wakeup"
	);
	let result = next.as_mut().poll(&mut cx);
	assert!(
		matches!(result, Poll::Ready(Err(Error::Stream(StreamError::Old)))),
		"the head is stale: {result:?}"
	);
}

/// An aborted successor hands the reach to the next group, which sits below the edge
/// and so is watched only because the read re-selects its successor.
#[test]
#[cfg(feature = "async")]
fn a_parked_read_watches_the_replacement_for_an_aborted_successor() {
	let mut producer = track_producer("test", Info::timed());
	let mut subscriber = producer.subscribe(
		Subscription::default()
			.with_max(Duration::from_millis(500))
			.ordered(Order::Ascending),
	);
	let mut head = producer.append_next().unwrap();
	head.write_frame(Frame::new(head.key_time(), bytes::Bytes::from_static(b"head")))
		.unwrap();
	let successor = producer.append_next().unwrap();
	let mut replacement = producer.append_next().unwrap();
	append_at(&mut producer, 20_000); // the edge

	let mut held = subscriber
		.recv_group()
		.now_or_never()
		.unwrap()
		.unwrap()
		.expect("head group");
	assert_eq!(held.start, 0, "an unstamped successor leaves the reach unbounded");
	assert!(held.read_frame().now_or_never().unwrap().unwrap().is_some());

	let woken = Arc::new(std::sync::atomic::AtomicBool::new(false));
	let waker = futures::task::waker(Arc::new(FlagWake(woken.clone())));
	let mut cx = std::task::Context::from_waker(&waker);
	let mut next = std::pin::pin!(held.read_frame());
	assert!(next.as_mut().poll(&mut cx).is_pending());

	successor.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
	assert!(
		woken.load(Ordering::SeqCst),
		"the successor's abort wakes the parked read"
	);
	woken.store(false, Ordering::SeqCst);
	assert!(
		next.as_mut().poll(&mut cx).is_pending(),
		"the unstamped replacement leaves the reach unbounded"
	);

	replacement
		.write_frame(Frame::new(
			Timestamp::from_millis(1000).unwrap(),
			bytes::Bytes::from_static(b"x"),
		))
		.unwrap();
	assert!(
		woken.load(Ordering::SeqCst),
		"the replacement's first frame bounds the reach"
	);
	let result = next.as_mut().poll(&mut cx);
	assert!(
		matches!(result, Poll::Ready(Err(Error::Stream(StreamError::Old)))),
		"the head is stale: {result:?}"
	);
}

/// An edge's abort hands the edge back to a lower group whose frames already ran past
/// the deadline. No frame write crosses it afterwards, and the abort never touches the
/// track, so only the read watching the edge's abort sees the head go stale.
#[test]
#[cfg(feature = "async")]
fn a_parked_read_watches_its_overtaken_edge_abort() {
	let mut producer = track_producer("test", crate::track::Info::timed());
	let mut subscriber = producer.subscribe(
		Subscription::default()
			.with_max(Duration::from_secs(5))
			.ordered(Order::Ascending),
	);
	let mut head = producer.append_next().unwrap();
	head.write_frame(Frame::new(head.key_time(), bytes::Bytes::from_static(b"head")))
		.unwrap();
	append_at(&mut producer, 1000); // the successor bounds the head's reach
	// Starts below the edge but presents past the deadline.
	let mut long = producer.append_next().unwrap();
	for millis in [1500, 10_000] {
		long.write_frame(Frame::new(
			Timestamp::from_millis(millis).unwrap(),
			bytes::Bytes::from_static(b"x"),
		))
		.unwrap();
	}
	long.finish().unwrap();
	let mut edge = producer.append_next().unwrap();
	edge.write_frame(Frame::new(
		Timestamp::from_millis(2000).unwrap(),
		bytes::Bytes::from_static(b"x"),
	))
	.unwrap();
	let edge = edge.finish().unwrap();

	let mut held = subscriber
		.recv_group()
		.now_or_never()
		.unwrap()
		.unwrap()
		.expect("head group");
	assert_eq!(held.start, 0, "the edge keeps the head within budget");
	assert!(held.read_frame().now_or_never().unwrap().unwrap().is_some());

	let woken = Arc::new(std::sync::atomic::AtomicBool::new(false));
	let waker = futures::task::waker(Arc::new(FlagWake(woken.clone())));
	let mut cx = std::task::Context::from_waker(&waker);
	let mut next = std::pin::pin!(held.read_frame());
	assert!(next.as_mut().poll(&mut cx).is_pending());

	edge.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
	assert!(woken.load(Ordering::SeqCst), "the edge's abort lost its wakeup");
	let result = next.as_mut().poll(&mut cx);
	assert!(
		matches!(result, Poll::Ready(Err(Error::Stream(StreamError::Old)))),
		"the head is stale: {result:?}"
	);
}

/// A group's header lands before its first frame, which moves no edge. The first frame
/// has to wake a parked read it expires, though the read sits below the group's nearest
/// started predecessor.
#[test]
#[cfg(feature = "async")]
fn revealing_a_presented_group_wakes_a_read_it_expires() {
	let mut producer = track_producer("test", Info::timed());
	let mut subscriber = producer.subscribe(
		Subscription::default()
			.with_max(Duration::from_millis(500))
			.ordered(Order::Ascending),
	);
	let mut head = producer.append_next().unwrap();
	head.write_frame(Frame::new(head.key_time(), bytes::Bytes::from_static(b"head")))
		.unwrap();
	append_at(&mut producer, 1000); // the successor bounds the head's reach

	let mut held = subscriber
		.recv_group()
		.now_or_never()
		.unwrap()
		.unwrap()
		.expect("head group");
	assert_eq!(held.start, 0);
	assert!(held.read_frame().now_or_never().unwrap().unwrap().is_some());

	let woken = Arc::new(std::sync::atomic::AtomicBool::new(false));
	let waker = futures::task::waker(Arc::new(FlagWake(woken.clone())));
	let mut cx = std::task::Context::from_waker(&waker);
	let mut next = std::pin::pin!(held.read_frame());
	assert!(next.as_mut().poll(&mut cx).is_pending());

	let mut received = producer.create_empty(group::Info { start: 2 }).unwrap();
	woken.store(false, Ordering::SeqCst);
	assert!(
		next.as_mut().poll(&mut cx).is_pending(),
		"the frameless group moves no edge"
	);

	received
		.write_frame(Frame::new(
			Timestamp::from_millis(2000).unwrap(),
			bytes::Bytes::from_static(b"x"),
		))
		.unwrap();
	assert!(woken.load(Ordering::SeqCst), "the first frame wakes the expired read");
	let result = next.as_mut().poll(&mut cx);
	assert!(
		matches!(result, Poll::Ready(Err(Error::Stream(StreamError::Old)))),
		"the head is stale: {result:?}"
	);
}

/// A route can declare the end, then land every group's header before its first frame.
/// Readers reach those groups at once, and the end with them, but nothing counts a
/// frameless group as content: the track shows nothing past the first until it starts.
#[test]
#[cfg(feature = "async")]
fn a_frameless_group_does_not_count_as_content() {
	let mut producer = track_producer("test", crate::track::Info::timed());
	let mut subscriber = producer.subscribe(Subscription::default().with_max(Duration::from_secs(60)));
	producer.finish_at(Position::group(2)).unwrap();
	let mut received: Vec<_> = (0..2)
		.map(|key| producer.create_empty(group::Info { start: key }).unwrap())
		.collect();
	let mut first = subscriber.assert_group();
	let mut second = subscriber.assert_group();
	assert_eq!((first.start, second.start), (1, 0));
	assert!(subscriber.recv_group().now_or_never().unwrap().unwrap().is_none());

	let waiter = kio::Waiter::noop();
	assert!(
		producer.poll_past(0, &waiter).is_pending(),
		"a frameless group is not content"
	);
	for group in &mut received {
		group
			.write_frame(Frame::new(group.key_time(), bytes::Bytes::from_static(b"x")))
			.unwrap();
	}
	assert!(
		producer.poll_past(0, &waiter).is_ready(),
		"its first frame makes it content"
	);
	assert!(first.read_frame().now_or_never().unwrap().unwrap().is_some());
	assert!(second.read_frame().now_or_never().unwrap().unwrap().is_some());
}

/// A parked `poll_past` wakes when a later group starts, not when its header lands.
#[test]
fn poll_past_wakes_when_a_later_group_starts() {
	use std::sync::atomic::{AtomicBool, Ordering};

	let producer = track_producer("test", Info::timed());
	let woken = Arc::new(AtomicBool::new(false));
	let waiter = kio::Waiter::new(futures::task::waker(Arc::new(FlagWake(woken.clone()))));
	assert!(producer.poll_past(0, &waiter).is_pending());

	let mut group = producer.create_empty(group::Info { start: 1 }).unwrap();
	woken.store(false, Ordering::SeqCst);
	assert!(
		producer.poll_past(0, &waiter).is_pending(),
		"a frameless header is not content"
	);
	group
		.write_frame(Frame::new(group.key_time(), bytes::Bytes::from_static(b"x")))
		.unwrap();
	assert!(woken.load(Ordering::SeqCst), "its first frame wakes the parked poll");
	assert!(producer.poll_past(0, &waiter).is_ready());
}

/// A frameless group whose stream ends with no frame, cleanly or reset, ends its readers
/// with it, and the track's end follows.
#[kio::test]
#[cfg(feature = "async")]
async fn a_frameless_group_that_ends_empty_ends_its_readers() {
	for abort in [false, true] {
		let mut producer = track_producer("test", None);
		let mut subscriber = producer.subscribe(Subscription::default().with_max(Duration::from_secs(60)));
		producer.finish_at(Position::group(1)).unwrap();
		let group = producer.create_empty(group::Info { start: 0 }).unwrap();
		let mut reading = subscriber.assert_group();
		assert_eq!(reading.start, 0);

		let ended = {
			let mut next = std::pin::pin!(reading.read_frame());
			assert!(futures::poll!(next.as_mut()).is_pending(), "the group is still open");
			match abort {
				true => group.handle().abort(Error::Stream(StreamError::Cancel)).unwrap(),
				false => {
					group.finish().unwrap();
				}
			}
			kio::clock::timeout(Duration::from_secs(1), next)
				.await
				.expect("the end wakes the reader")
		};
		match abort {
			true => assert!(matches!(ended, Err(Error::Stream(StreamError::Cancel))), "{ended:?}"),
			false => assert!(matches!(ended, Ok(None)), "{ended:?}"),
		}
		assert!(subscriber.recv_group().now_or_never().unwrap().unwrap().is_none());
	}
}

/// The ordinary live case, at the default real-time budget: 2s GOPs produced one at
/// a time and read as they arrive. The budget must take the live edge without
/// shortening the group the reader is already on, so every frame of every group is
/// delivered.
///
/// The reader is parked at its group's end when the successor opens, because the FIN
/// and the next group's first frame are separate events and the wire does not order
/// them. A zero budget gives up there, and the group fails with `Error::Stream(StreamError::Old)` since
/// its producer never finished it, but only after the reader took every frame.
#[kio::test]
#[cfg(feature = "async")]
async fn real_time_reads_a_live_stream_without_truncating_it() {
	let producer = track_producer("test", Info::timed());
	let mut subscriber = producer.subscribe(None);

	let gop = |n: u64| {
		[
			Timestamp::from_millis(n * 2000).unwrap(),
			Timestamp::from_millis(n * 2000 + 1900).unwrap(),
		]
	};
	let write = |group: &mut group::Producer, timestamp| {
		group
			.write_frame(Frame::new(timestamp, bytes::Bytes::from_static(b"x")))
			.unwrap();
	};

	let mut open = producer.append_next().unwrap();
	write(&mut open, gop(0)[0]);
	write(&mut open, gop(0)[1]);
	let mut reading = subscriber.recv_group().await.unwrap().expect("the live group");

	let mut read = Vec::new();
	for n in 1..5u64 {
		let key = reading.start;
		let mut frames = 0;
		while let Some(res) = reading.read_frame().now_or_never() {
			match res.expect("no truncation while draining") {
				Some(_) => frames += 1,
				None => panic!("group {key} ended early"),
			}
		}
		read.push((key, frames));

		let next = {
			// Parked at the end of the current group: every frame is read and no FIN
			// has landed.
			let mut end = std::pin::pin!(reading.read_frame());
			assert!(futures::poll!(end.as_mut()).is_pending(), "parked on the FIN");

			// The next keyframe opens its group. The verdict is taken here, in the
			// window before the previous group's FIN arrives.
			let mut opened = producer.append_next().unwrap();
			write(&mut opened, gop(n)[0]);
			let verdict = futures::poll!(end.as_mut());

			open.finish().unwrap();
			let res = match verdict {
				Poll::Ready(res) => res,
				Poll::Pending => end.await,
			};
			assert!(
				matches!(res, Err(Error::Stream(StreamError::Old))),
				"group {key} gives up at the boundary, after its last frame: {res:?}"
			);
			opened
		};
		let mut next = next;
		write(&mut next, gop(n)[1]);

		reading = subscriber.recv_group().await.unwrap().expect("the next live group");
		open = next;
	}

	assert_eq!(read, vec![(0, 2), (1, 2), (2, 2), (3, 2)], "every frame of every group");
}

/// A budget is spent from where the reader stands, not from where its group opened.
///
/// A 2s GOP with a 1s budget: the reader has drained to 1900ms when the next group
/// opens at 2000ms, so it is 100ms behind the live edge and well inside what it
/// asked for. A straggling frame of the old group arriving after the new one opened
/// (which is ordinary, the two are separate streams) must still reach it.
///
/// Measuring from the group's first frame instead makes the drift 2000ms, so a
/// budget shorter than one GOP would drop the tail of every GOP.
#[kio::test]
#[cfg(feature = "async")]
async fn a_budget_is_measured_from_the_readers_position() {
	let producer = track_producer("test", Info::timed());
	let mut subscriber = producer.subscribe(Subscription::default().with_max(Duration::from_secs(1)));

	let mut open = producer.append_next().unwrap();
	open.write_frame(Frame::new(open.key_time(), bytes::Bytes::from_static(b"key")))
		.unwrap();
	open.write_frame(Frame::new(
		Timestamp::from_millis(1900).unwrap(),
		bytes::Bytes::from_static(b"tail"),
	))
	.unwrap();

	let mut reading = subscriber.recv_group().await.unwrap().expect("the live group");
	assert!(reading.read_frame().await.unwrap().is_some());
	assert!(reading.read_frame().await.unwrap().is_some());

	let mut end = std::pin::pin!(reading.read_frame());
	assert!(futures::poll!(end.as_mut()).is_pending(), "parked at 1900ms");

	// The next GOP opens. The reader is 100ms behind it, inside its 1s budget.
	let mut next = producer.append_next().unwrap();
	next.write_frame(Frame::new(
		Timestamp::from_millis(2000).unwrap(),
		bytes::Bytes::from_static(b"key"),
	))
	.unwrap();
	assert!(
		futures::poll!(end.as_mut()).is_pending(),
		"a reader inside its budget is not expired by the next group opening"
	);

	// A straggler from the old group, still within the budget.
	open.write_frame(Frame::new(
		Timestamp::from_millis(1950).unwrap(),
		bytes::Bytes::from_static(b"late"),
	))
	.unwrap();
	let late = end.await.expect("the straggler is not truncated");
	assert_eq!(
		late.map(|frame| frame.timestamp),
		Some(Timestamp::from_millis(1950).unwrap())
	);
}

/// A history reader's group stale past the publisher's max age is named by the reader's
/// budget, not the bound it was judged under, so its drop says the publisher's max age and
/// no wider reader asks for it again. One a local cache ceiling below that max age decided is
/// named by the ceiling, since upstream may still hold it.
#[kio::test]
#[cfg(feature = "async")]
async fn a_group_stale_past_the_max_age_is_named_by_the_readers_budget() {
	let short = Duration::from_millis(500);
	let published = track_producer("test", Info::timed().with_max_age(short));
	let capped = track_producer_capped("test", Info::timed().with_max_age(Duration::from_secs(60)), short);
	for (mut producer, named) in [(published, Duration::MAX), (capped, short)] {
		assert_eq!(stalled_under(&mut producer).await, Some(named));
	}
}

/// What a history reader's group, left open, is judged stale under once two seconds of groups
/// land above it.
#[cfg(feature = "async")]
async fn stalled_under(producer: &mut Producer) -> Option<Duration> {
	let mut subscriber = producer.subscribe(Subscription::default().with_max(None));
	let mut open = producer.append_next().unwrap();
	open.write_frame(Frame::new(open.key_time(), bytes::Bytes::from_static(b"a")))
		.unwrap();

	let mut group = subscriber.recv_group().await.unwrap().expect("group");
	assert!(group.read_frame().await.unwrap().is_some());
	let stalled = kio::clock::sim::spawn(async move {
		let read = group.read_frame().await;
		(read, group.expired_under())
	});
	kio::clock::sim::yield_now().await;

	// Its successor at 1s bounds where it reaches, a second behind the 2s edge.
	append_at(producer, 1000);
	append_at(producer, 2000);

	let (read, under) = stalled.await.unwrap();
	assert!(
		matches!(read, Err(Error::Stream(StreamError::Old))),
		"the group fails: {read:?}"
	);
	under
}

/// A drained group the budget gives up on fails with `Error::Stream(StreamError::Old)` on every probe,
/// including [`group::Consumer::finished`]: the producer never finished it.
#[kio::test]
#[cfg(feature = "async")]
async fn an_expired_group_stays_old_when_probed_again() {
	let mut producer = track_producer("test", Info::timed());
	let mut subscriber = producer.subscribe(None);
	let mut open = producer.append_next().unwrap();
	open.write_frame(Frame::new(open.key_time(), bytes::Bytes::from_static(b"a")))
		.unwrap();

	let mut group = subscriber.recv_group().await.unwrap().expect("group");
	assert!(group.read_frame().await.unwrap().is_some());

	let probes = kio::clock::sim::spawn(async move {
		let first = group.read_frame().await;
		let second = group.read_frame().await;
		let finished = group.finished().await;
		(first, second, finished)
	});
	kio::clock::sim::yield_now().await;

	append_at(&mut producer, 1000);

	let (first, second, finished) = probes.await.unwrap();
	assert!(
		matches!(first, Err(Error::Stream(StreamError::Old))),
		"the group fails: {first:?}"
	);
	assert!(
		matches!(second, Err(Error::Stream(StreamError::Old))),
		"and stays failed: {second:?}"
	);
	assert!(
		matches!(finished, Err(Error::Stream(StreamError::Old))),
		"never finished: {finished:?}"
	);
}

#[kio::test]
#[cfg(feature = "async")]
async fn a_drained_group_finishes_cleanly_after_the_live_edge_advances() {
	let mut producer = track_producer("test", Info::timed());
	let mut subscriber = producer.subscribe(None);
	append_at(&mut producer, 0);

	let mut group = subscriber.recv_group().await.unwrap().expect("first group");
	assert!(group.read_frame().await.unwrap().is_some());

	append_at(&mut producer, 1000);

	assert!(group.read_frame().await.unwrap().is_none());
}

#[kio::test]
#[cfg(feature = "async")]
async fn a_handed_out_partial_frame_expires_while_its_payload_is_stalled() {
	let mut producer = track_producer("test", Info::timed());
	let mut subscriber = producer.subscribe(None);
	let source = producer.append_next().unwrap();
	let mut writing = source
		.create_frame(frame::Info {
			size: 6,
			timestamp: Timestamp::ZERO,
		})
		.unwrap();
	writing.write(bytes::Bytes::from_static(b"old")).unwrap();

	let mut group = subscriber.recv_group().await.unwrap().expect("partial group");
	let mut frame = group.next_frame().await.unwrap().expect("partial frame");
	assert_eq!(
		frame.read_chunk().await.unwrap(),
		Some(bytes::Bytes::from_static(b"old"))
	);
	let pending = kio::clock::sim::spawn(async move { frame.read_chunk().await });
	kio::clock::sim::yield_now().await;
	assert!(!pending.is_finished(), "the partial payload is still stalled");

	elapse(&producer, Duration::from_secs(1));
	append_at(&mut producer, 1000);

	let result = pending.await.unwrap();
	assert!(
		matches!(result, Err(Error::Stream(StreamError::Old))),
		"the in-flight frame expires: {result:?}"
	);
	writing.abort_with(Error::Stream(StreamError::Cancel));
}

#[test]
#[cfg(feature = "async")]
fn max_age_bounds_the_budget() {
	// The publisher only keeps a group around for 500ms, so a subscriber asking to
	// wait ten seconds for one still gives up at 500ms: the window the publisher
	// applies to the aggregate, on the subscriber's own side of it.
	let mut producer = track_producer("test", Info::timed().with_max_age(Duration::from_millis(500)));
	append_at(&mut producer, 0);
	append_at(&mut producer, 1000);
	append_at(&mut producer, 2000);

	// Group 0 reaches 1s, a full second behind the 2s edge, so the clamped 500ms
	// budget drops it. An unclamped ten seconds would have kept it.
	let mut subscriber = producer.subscribe(Subscription::default().with_max(Duration::from_secs(10)));
	assert_eq!(drain(&mut subscriber), vec![2, 1]);
}

/// An authored track's default zero max age serves only the live edge: a superseded group is
/// stale at once, even to a reader with no budget of its own, while the newest group, a
/// snapshot a late joiner bootstraps from, never goes stale. A longer history is the
/// publisher's explicit choice.
#[test]
#[cfg(feature = "async")]
fn the_default_max_age_serves_only_the_live_edge() {
	let history = || Subscription::default().with_max(None);

	// Timed: a successor at the same instant already supersedes.
	let mut timed = track_producer("timed", Info::default().with_timescale(Timescale::MILLI));
	append_frozen(&mut timed);
	append_frozen(&mut timed);
	assert_eq!(drain(&mut timed.subscribe(history())), vec![1]);

	// Untimed: the wall clock agrees, and an hour on the unchanged newest group still
	// bootstraps a late joiner.
	let mut untimed = track_producer("untimed", Info::default());
	append_untimed(&mut untimed);
	append_untimed(&mut untimed);
	assert_eq!(drain(&mut untimed.subscribe(history())), vec![1]);
	elapse(&untimed, Duration::from_secs(3600));
	assert_eq!(drain(&mut untimed.subscribe(None)), vec![1]);
	assert_eq!(drain(&mut untimed.subscribe(history())), vec![1]);

	// An explicit age keeps superseded groups fresh that long; explicit `None` keeps them all.
	let mut explicit = track_producer(
		"explicit",
		Info::default()
			.with_timescale(Timescale::MILLI)
			.with_max_age(Duration::from_secs(30)),
	);
	let mut unlimited = track_producer("unlimited", Info::timed());
	for millis in [0, 1_000, 31_000] {
		append_at(&mut explicit, millis);
		append_at(&mut unlimited, millis);
	}
	assert_eq!(drain(&mut explicit.subscribe(history())), vec![2, 1]);
	assert_eq!(drain(&mut unlimited.subscribe(history())), vec![2, 1, 0]);
}

/// A group's age is where its content *ends*, not where it began. A long group whose
/// tail is level with the live edge still owes the reader every frame in it, so
/// judging it by its first timestamp would discard exactly the group being filled.
#[test]
#[cfg(feature = "async")]
fn a_long_group_is_not_stale_while_its_tail_reaches_the_edge() {
	let mut producer = track_producer("test", Info::timed());

	// Group 0 spans 0..2000ms; group 1 starts at 2000ms, where group 0 ends.
	let mut long = producer.append_next().unwrap();
	for ms in [0u64, 500, 1000, 1500, 2000] {
		long.write_frame(Frame::new(
			Timestamp::from_millis(ms).unwrap(),
			bytes::Bytes::from_static(b"x"),
		))
		.unwrap();
	}
	long.finish().unwrap();
	append_at(&mut producer, 2000);

	// A budget far shorter than the group's own span still keeps it.
	let mut sub = producer.subscribe(Subscription::default().with_max(Duration::from_millis(500)));
	assert_eq!(drain(&mut sub), vec![1, 0]);
}

/// The same group, once its tail has fallen behind, is stale like any other.
/// The same long group, once its *successor* has itself fallen behind. A frame's
/// duration is not on the wire, so group 0's own last timestamp proves nothing about
/// where it ends; only group 1's start bounds it. Group 0 is convicted once that bound
/// is further behind the edge than the budget allows.
#[test]
#[cfg(feature = "async")]
fn a_long_group_is_stale_once_its_successor_falls_behind() {
	let mut producer = track_producer("test", Info::timed());

	let mut long = producer.append_next().unwrap();
	for ms in [0u64, 500, 1000] {
		long.write_frame(Frame::new(
			Timestamp::from_millis(ms).unwrap(),
			bytes::Bytes::from_static(b"x"),
		))
		.unwrap();
	}
	long.finish().unwrap();
	// Group 0 reaches at most 3s (where group 1 starts), a full second behind the 4s
	// edge and so past the budget. Group 1 reaches the edge itself and is kept.
	append_at(&mut producer, 3000);
	append_at(&mut producer, 4000);

	let mut sub = producer.subscribe(Subscription::default().with_max(Duration::from_millis(500)));
	assert_eq!(drain(&mut sub), vec![2, 1]);
}

/// A frameless successor is not content, so the next started group bounds the group
/// before it. That bound is sound: the frameless group's first frame is checked to start
/// at or below the next group's, so the true reach can only be earlier.
#[test]
#[cfg(feature = "async")]
fn a_frameless_successor_leaves_the_next_started_group_as_the_bound() {
	let mut producer = track_producer("test", Info::timed());
	// Any budget, so only media time judges: the wall clock stands still here.
	let mut subscriber = producer.subscribe(Subscription::default().with_max(Duration::from_millis(500)));

	append_at(&mut producer, 0); // seq 0
	let _writer_1 = producer.append_next().unwrap(); // seq 1 stalls before its first frame
	append_at(&mut producer, 10_000); // seq 2
	append_at(&mut producer, 11_000); // seq 3

	// Groups 0 and 1 both reach at most group 2's start, a second behind the edge: stale.
	assert_eq!(drain(&mut subscriber), vec![3, 2]);
}

fn untimed_producer() -> Producer {
	track_producer("test", None)
}

/// A track that declares no timescale is untimed, whether created or accepted, so a
/// timestamped write is refused rather than given an implicit scale.
#[test]
fn an_undeclared_timescale_is_untimed() {
	let broadcast = broadcast::Info::new().produce();
	let mut created = broadcast.create_track("created", None).unwrap();
	let mut accepted = broadcast.reserve_track("accepted").unwrap().accept(None);

	assert_eq!(Info::default().timescale, None);
	for track in [&mut created, &mut accepted] {
		assert!(matches!(
			track.write_frame(Frame::new(Timestamp::ZERO, bytes::Bytes::from_static(b"x"))),
			Err(Error::Stream(StreamError::TimestampMismatch))
		));
		let mut group = track.append_empty(Timestamp::unscaled(0)).unwrap();
		group
			.write_frame(Frame::new(
				crate::Timestamp::unscaled(group.start),
				bytes::Bytes::from_static(b"x"),
			))
			.unwrap();
	}
}

/// A group of untimed frames.
#[cfg(feature = "async")]
fn append_untimed(producer: &mut Producer) -> u64 {
	let mut group = producer.append_next().unwrap();
	group
		.write_frame(Frame::new(
			crate::Timestamp::unscaled(group.start),
			bytes::Bytes::from_static(b"x"),
		))
		.unwrap();
	let group = group.finish().unwrap();
	group.start
}

/// The wall clock judges an untimed track, so a new subscriber starts at the oldest
/// cached group it doesn't find stale, the way a timed one does: a group is stale once
/// its successor arrived a full budget ago.
#[test]
#[cfg(feature = "async")]
fn an_untimed_subscriber_starts_at_the_oldest_fresh_group() {
	let mut producer = untimed_producer();
	// Group N's successor arrives N + 1 seconds in.
	for _ in 0..5 {
		append_untimed(&mut producer);
		elapse(&producer, Duration::from_secs(1));
	}

	// Four seconds after group 4 arrived, groups 0 to 2 were superseded 4, 3, and 2
	// seconds ago: past a 1.5s budget. Group 3 was superseded 1s ago.
	let mut patient = producer.subscribe(Subscription::default().with_max(Duration::from_millis(1500)));
	assert_eq!(drain(&mut patient), vec![4, 3]);
	// No budget takes the newest group alone, which is never stale.
	let mut live = producer.subscribe(None);
	assert_eq!(drain(&mut live), vec![4]);
	let mut replaying = producer.subscribe(replay());
	assert_eq!(drain(&mut replaying), vec![4, 3, 2, 1, 0]);

	append_untimed(&mut producer);
	assert_eq!(drain(&mut live), vec![5], "every later group is delivered");
}

/// An explicit start on an untimed track is history too: every group from it, where a live
/// join takes only the latest.
#[test]
#[cfg(feature = "async")]
fn an_explicit_start_on_an_untimed_track_is_history() {
	let mut producer = untimed_producer();
	for _ in 0..5 {
		append_untimed(&mut producer);
	}

	let mut subscriber = producer.subscribe(Subscription::default().with_start(2));
	assert_eq!(drain(&mut subscriber), vec![4, 3, 2]);
	let mut live = producer.subscribe(Subscription::default());
	assert_eq!(drain(&mut live), vec![4]);
}

/// An untimed join reaching back past every group under a zero budget, with an end, takes
/// only the latest group below it, as the lite publisher serves a SUBSCRIBE with an end, no
/// start, and a zero max age.
#[test]
#[cfg(feature = "async")]
fn an_untimed_start_stays_under_the_end() {
	let mut producer = untimed_producer();
	for _ in 0..5 {
		append_untimed(&mut producer);
	}

	let mut subscriber = producer.subscribe(within(Duration::ZERO, 2));
	subscriber.set_range(..3);
	assert_eq!(drain(&mut subscriber), vec![2]);
}

/// A refused single-frame write leaves no group behind: an empty open group would hold a
/// subscriber waiting for a frame that never comes.
#[test]
fn a_mismatched_frame_appends_no_group() {
	let mut producer = untimed_producer();
	assert!(matches!(
		producer.write_frame(Frame::new(Timestamp::ZERO, bytes::Bytes::from_static(b"x"))),
		Err(Error::Stream(StreamError::TimestampMismatch))
	));
	assert_eq!(producer.append_next().unwrap().start, 0);
}

/// Every group the ordered cursor can read right now, in key order.
#[cfg(feature = "async")]
fn drain_ordered(subscriber: &mut Ordered) -> Vec<u64> {
	let mut keys = Vec::new();
	while let Some(Ok(Some(group))) = subscriber.next_group().now_or_never() {
		keys.push(group.start);
	}
	keys
}

/// A cached backlog is not free to deliver: a consumer that stalls and resumes would
/// otherwise replay it at 1x and stay behind forever, since nothing it reads ever
/// blocks. The budget applies as the cursor reads, exactly as on the arrival cursor.
#[test]
#[cfg(feature = "async")]
fn next_group_sheds_a_stale_backlog() {
	let mut producer = track_producer("test", Info::timed());
	for second in 0..4 {
		append_at(&mut producer, second * 1000);
	}

	let mut subscriber = producer.subscribe(None).ordered();
	assert_eq!(drain_ordered(&mut subscriber), vec![3]);

	// The arrival cursor, which the relay forwarders use, sheds the same backlog.
	let mut arrival = producer.subscribe(None);
	assert_eq!(drain(&mut arrival), vec![3]);
}

/// Only what is provably too old goes. A group is convicted by its *reach* (where its
/// successor begins), so a budget spanning part of the backlog keeps every group that
/// could still present something inside it, and the burst is delivered gap-free.
#[test]
#[cfg(feature = "async")]
fn next_group_keeps_a_backlog_inside_the_budget() {
	let mut producer = track_producer("test", Info::timed());
	for second in 0..4 {
		append_at(&mut producer, second * 1000);
	}

	// Group 0 reaches 1s, a full 2s behind the 3s edge, so it is gone. Group 1
	// reaches 2s and could still present up to it: inside a 1.5s budget.
	let mut subscriber = producer
		.subscribe(Subscription::default().with_max(Duration::from_millis(1500)))
		.ordered();
	assert_eq!(drain_ordered(&mut subscriber), vec![1, 2, 3]);

	// A budget covering the whole history still bursts it in full.
	let mut replay = producer.subscribe(replay()).ordered();
	assert_eq!(drain_ordered(&mut replay), vec![0, 1, 2, 3]);
}

/// The ordered cursor judges a group past a frameless successor by the next started one.
#[test]
#[cfg(feature = "async")]
fn next_group_judges_past_a_frameless_successor() {
	let mut producer = track_producer("test", Info::timed());
	append_at(&mut producer, 0); // seq 0
	let _writer_1 = producer.append_next().unwrap(); // seq 1 stalls before its first frame
	append_at(&mut producer, 10_000); // seq 2
	append_at(&mut producer, 11_000); // seq 3

	// Groups 0 and 1 reach at most 10s, a second behind the edge: convicted.
	let mut subscriber = producer
		.subscribe(Subscription::default().with_max(Duration::from_millis(500)))
		.ordered();
	assert_eq!(drain_ordered(&mut subscriber), vec![2, 3]);
}

#[test]
#[cfg(feature = "async")]
fn real_time_skips_older_keys_with_equal_ages() {
	let mut producer = track_producer("test", Info::timed());
	append_frozen(&mut producer);
	append_frozen(&mut producer);

	let mut subscriber = producer.subscribe(None);
	assert_eq!(drain(&mut subscriber), vec![1]);
}

#[test]
fn fetch_omission_keeps_unbounded_history() {
	let mut producer = track_producer("test", Info::timed());
	for second in 0..4 {
		append_at(&mut producer, second * 1000);
	}

	// Omission adds no reader bound when the publisher declared none.
	let consumer = producer.consume();
	let group = consumer.fetch_group(0, None).now_or_never().unwrap().unwrap();
	assert_eq!(group.start, 0);
}

/// A fetch names its group as history, so only the publisher's max age bounds it.
#[test]
fn fetch_applies_the_publisher_budget() {
	let mut producer = track_producer("test", Info::timed().with_max_age(Duration::from_millis(1500)));
	for second in 0..4 {
		append_at(&mut producer, second * 1000);
	}

	let consumer = producer.consume();
	assert!(matches!(
		consumer.fetch_group(0, None).now_or_never().unwrap(),
		Err(Error::Stream(StreamError::Old))
	));
	assert_eq!(consumer.fetch_group(1, None).now_or_never().unwrap().unwrap().start, 1);
}

#[test]
fn cold_fetch_expires_without_waiting_for_the_upstream_group() {
	let mut producer = track_producer("test", Info::timed().with_max_age(Duration::ZERO));
	let _dynamic = producer.requests();
	let mut successor = producer.create_empty(group::Info { start: 1 }).unwrap();
	successor
		.write_frame(Frame::new(
			Timestamp::from_millis(1000).unwrap(),
			bytes::Bytes::from_static(b"x"),
		))
		.unwrap();
	successor.finish().unwrap();
	append_at(&mut producer, 2000);

	assert!(matches!(
		producer.consume().fetch_group(0, None).now_or_never().unwrap(),
		Err(Error::Stream(StreamError::Old))
	));
}

/// A publisher's drop naming OLD or EVICTED is its word on the group, not this node's cache
/// policy: a copy still arriving lends its frames on rather than freeing them.
#[kio::test]
#[cfg(feature = "async")]
async fn a_dropped_arriving_copy_lends_its_frames_on() {
	for code in [StreamError::Old, StreamError::Evicted] {
		let producer = track_producer("test", Info::timed());
		let mut arriving = producer.append_next().unwrap();
		arriving
			.write_frame(Frame::new(arriving.key_time(), bytes::Bytes::from_static(b"first")))
			.unwrap();
		let fetched = producer.consume().fetch_group(0, None).await.unwrap();
		let lends = fetched.lends();
		producer.drop_groups(0..1);
		assert!(lends(), "{code:?}");
	}
}

#[kio::test]
#[cfg(feature = "async")]
async fn fetched_group_keeps_its_budget_while_reading() {
	let mut producer = track_producer("test", Info::timed().with_max_age(Duration::from_millis(500)));
	let mut old = producer.append_next().unwrap();
	old.write_frame(Frame::new(old.key_time(), bytes::Bytes::from_static(b"first")))
		.unwrap();

	let consumer = producer.consume();
	let mut fetched = consumer.fetch_group(0, None).await.unwrap();
	assert!(fetched.read_frame().await.unwrap().is_some());

	let pending = kio::clock::sim::spawn(async move { fetched.read_frame().await });
	kio::clock::sim::yield_now().await;
	elapse(&producer, Duration::from_secs(1));
	append_at(&mut producer, 1000);
	append_at(&mut producer, 2000);

	let result = pending.await.unwrap();
	assert!(
		matches!(result, Err(Error::Stream(StreamError::Old))),
		"a drained but unfinished group fails: {result:?}"
	);
}

/// A start requested before the accept holds a reader of the start from the moment the
/// track is visible, while its groups are read as they arrive, until the source
/// resolves it.
#[test]
#[cfg(feature = "async")]
fn a_requested_start_waits_for_the_source() {
	let waiter = kio::Waiter::noop();
	let request = Request::new(Arc::new(broadcast::Info::default()), "test");
	let consumer = request.consume();
	let mut producer = request.request_start(2).accept(None);
	let mut subscriber = consumer.subscribe(None).now_or_never().unwrap().unwrap();
	assert!(
		subscriber.poll_start(&waiter).is_pending(),
		"the floor is not the start"
	);

	// Nothing below the floor is waited for, and a group above it reads at once.
	producer
		.create_empty(group::Info { start: 3 })
		.unwrap()
		.finish()
		.unwrap();
	assert_eq!(subscriber.assert_group().start, 3);
	assert!(subscriber.poll_start(&waiter).is_pending());

	producer.start_at(3).unwrap();
	assert_eq!(subscriber.poll_start(&waiter), Poll::Ready(Some(3)));
}

/// A copy accepted idle is never readable as live in between.
#[test]
fn an_idle_accept_is_not_live() {
	let request = Request::new(Arc::new(broadcast::Info::default()), "test");
	let consumer = request.consume();
	let mut producer = request.idle().accept(None);
	assert!(!consumer.is_live(), "idle from the accept");
	producer.set_live(None, Some(false), None).unwrap();
	assert!(consumer.is_live());
}

/// A fetched group installs metadata but never accepts the track's live feed.
#[test]
fn a_fetch_only_cache_is_not_live() {
	let waiter = kio::Waiter::noop();
	let request = Request::new(Arc::new(broadcast::Info::default()), "test");
	let dynamic = request.requests();
	let consumer = request.consume();
	let mut pending = consumer.fetch_group(2, None);
	let Poll::Ready(Ok(req)) = dynamic.poll_requested_fill_group(&waiter) else {
		panic!("fetch request should be ready");
	};
	let mut fetched = req.accept(None).unwrap().expect("a fresh group");
	fetched
		.write_frame(Frame::new(crate::Timestamp::unscaled(fetched.start), b"2-0".as_ref()))
		.unwrap();
	fetched.finish().unwrap();
	let Poll::Ready(Ok(mut group)) = kio::Task::poll(&mut *pending, &waiter) else {
		panic!("fetched group should be cached");
	};
	assert_eq!(group.start, 2);
	let Poll::Ready(Ok(Some(frame))) = group.poll_read_frame(&waiter) else {
		panic!("fetched frame should be cached");
	};
	assert_eq!(frame.payload.as_ref(), b"2-0");
	assert!(!consumer.is_live(), "a fetch-only cache is not live");

	let mut producer = request.accept(None);
	assert!(consumer.is_live(), "accepting the track starts its live feed");
	producer.set_idle();
	assert!(!consumer.is_live(), "an idle accepted copy is not live");
	producer.set_live(None, Some(false), None).unwrap();
	assert!(consumer.is_live(), "the answered copy is live again");

	// The fetch handler holds the same producer lifetime, so both leave.
	drop(dynamic);
	drop(producer);
	assert!(!consumer.is_live(), "a track whose producer left is not live");
}

/// A received copy's one-shot fetch populates the shared cache but never the live arrival
/// cursor, which only its upstream's subscription feeds, so it cannot make content available
/// to a subscription look stale.
#[kio::test]
#[cfg(feature = "async")]
async fn fetched_group_is_not_a_live_drift_edge() {
	let mut producer = track_producer("test", Info::timed());
	producer.received();
	let dynamic = producer.requests();
	let consumer = producer.consume();
	append_at(&mut producer, 0);

	let pending = consumer.fetch_group(100, None);
	let req = dynamic
		.requested_fill_group()
		.now_or_never()
		.expect("fetch request is ready")
		.unwrap();
	let mut fetched = req.accept(Info::timed()).unwrap().expect("a fresh group");
	fetched
		.write_frame(Frame::new(
			Timestamp::from_millis(100_000).unwrap(),
			bytes::Bytes::from_static(b"fetched"),
		))
		.unwrap();
	fetched.finish().unwrap();
	pending.await.unwrap();

	let mut groups = producer.subscribe(None);
	assert_eq!(groups.assert_group().start, 0);
	groups.assert_no_group();
}

/// A publisher's fill answer past every group it produced is its live feed: a subscription
/// delivers it in arrival order, as a group the publisher produces. One below the live edge
/// stays history, served by key to whoever misses it.
#[kio::test]
#[cfg(feature = "async")]
async fn a_fill_past_the_live_edge_is_the_live_feed() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let consumer = producer.consume();
	let mut subscriber = producer.subscribe(replay());
	for key in [0, 1] {
		producer
			.create_empty(group::Info { start: key })
			.unwrap()
			.finish()
			.unwrap();
	}
	assert_eq!(drain(&mut subscriber), vec![1, 0]);

	let fill = |key: u64| {
		let pending = consumer.fetch_group(key, None);
		let fill = dynamic
			.requested_fill_group()
			.now_or_never()
			.expect("the fetch asks at once")
			.unwrap();
		let mut group = fill.accept(None).unwrap().expect("a fresh group");
		group
			.write_frame(Frame::new(Timestamp::from_millis(key).unwrap(), b"x".as_slice()))
			.unwrap();
		group.finish().unwrap();
		pending
	};
	fill(3).await.unwrap();
	assert_eq!(drain(&mut subscriber), vec![3], "past the edge, live");
	let mut live = producer.subscribe(live_join());
	assert_eq!(drain(&mut live), vec![3], "the live edge");
	// 3 moved the live edge, so 2 lands below it: a replay subscriber with a fill handler asks
	// for hole 2 on demand, while the live-edge subscription ignores history below 3.
	assert_eq!(fill(2).await.unwrap().start, 2);
	assert_eq!(drain(&mut subscriber), vec![2], "filled on demand for replay");
	assert!(drain(&mut live).is_empty(), "below the edge, history");
}

/// A failed fill answer is no verdict on a gap the feed owes: an ordered reader neither takes
/// the failed copy nor moves past it, and gets the feed's group once it lands. Mirrors JS
/// `fill: a failed answer to a gap the feed owes holds the end and the ordered reader`.
#[test]
#[cfg(feature = "async")]
fn a_failed_fill_answer_holds_an_ordered_reader() {
	for error in [Error::Stream(StreamError::Cancel), Error::Stream(StreamError::App(1))] {
		let producer = received_producer(None);
		let dynamic = producer.requests();
		let consumer = producer.consume();
		let mut ordered = producer.subscribe(replay()).ordered();
		put(&producer, 0, None);
		put(&producer, 2, None);
		assert_eq!(drain_ordered(&mut ordered), [0]);

		let pending = consumer.fetch_group(1, None);
		let req = dynamic
			.requested_fill_group()
			.now_or_never()
			.expect("fill request is ready")
			.unwrap();
		req.accept(None)
			.unwrap()
			.expect("a fresh group")
			.handle()
			.abort(error.clone())
			.unwrap();
		drop(pending);
		let waiter = kio::Waiter::noop();
		assert!(
			ordered.poll_next_group(&waiter).is_pending(),
			"{error}: group 1 is still owed"
		);

		put(&producer, 1, None);
		assert_eq!(
			drain_ordered(&mut ordered),
			[1, 2],
			"{error}: the feed's group lands in order"
		);
	}
}

/// The live edge is resolved once per poll and applied to every group that poll
/// walks off, so it has to be revalidated before it convicts anything: an eviction
/// in between would otherwise discard a group on the strength of content that is no
/// longer there to jump to.
#[test]
fn an_evicted_live_edge_convicts_nothing() {
	let mut producer = track_producer("test", Info::timed());
	append_at(&mut producer, 0);
	let edge = append_at(&mut producer, 30_000);

	let state = producer.state.read();
	let drift = Drift {
		budget: Budget::uniform(Duration::ZERO),
		naming: None,
		bound: None,
		edge: state.drift_edge(&Servable::ALL),
		coverage: None,
	};
	assert!(
		state.is_stale(0, &drift.edge, drift.budget.at(0)),
		"stale against a live edge"
	);
	drop(state);

	// The edge dies between resolving it and judging the candidate.
	let slot = producer.modify().unwrap().remove_slot(edge).unwrap();
	let _ = slot.group.abort(Error::Stream(StreamError::Evicted));

	let state = producer.state.read();
	assert!(
		!state.is_stale(0, &drift.edge, drift.budget.at(0)),
		"a vanished edge is no reason to drop what is left"
	);
}

#[test]
#[cfg(feature = "async")]
fn a_lower_key_is_never_the_live_edge() {
	let producer = track_producer("test", Info::timed());
	// A high timestamp on a lower key is not a live edge: a group whose frames run
	// past where its successor starts sits there. Only groups above the candidate
	// anchor the measure, so it cannot convict the group that follows it.
	let mut straggler = producer.create_empty(0u64.into()).unwrap();
	for millis in [0, 60_000] {
		straggler
			.write_frame(Frame::new(
				Timestamp::from_millis(millis).unwrap(),
				bytes::Bytes::from_static(b"x"),
			))
			.unwrap();
	}
	straggler.finish().unwrap();

	let mut next = producer.create_empty(1u64.into()).unwrap();
	next.write_frame(Frame::new(next.key_time(), bytes::Bytes::from_static(b"x")))
		.unwrap();
	next.finish().unwrap();

	let mut subscriber = producer.subscribe(replay());
	assert_eq!(drain(&mut subscriber), vec![1, 0]);
}

#[test]
#[cfg(feature = "async")]
fn a_range_behind_the_live_edge_keeps_its_newest_group() {
	let mut producer = track_producer("test", Info::timed());
	for second in 0..=10 {
		append_at(&mut producer, second * 1000);
	}

	// Drift is measured under where the range ends, so with a zero budget its own newest
	// group is still fresh: the groups past it are not ones it reads.
	let mut subscriber = producer.subscribe(within(Duration::ZERO, 1));
	assert_eq!(drain(&mut subscriber), vec![1]);
	let mut subscriber = producer.subscribe(within(Duration::ZERO, 1)).ordered();
	// Group 0 is stale against it, which the read reports before the group.
	assert_eq!(items(&mut subscriber), ["gap 0..1 (old)", "group 1"]);

	// A budget that covers it delivers the range, and nothing above it.
	let mut subscriber = producer.subscribe(within(Duration::from_secs(30), 1));
	assert_eq!(drain(&mut subscriber), vec![1, 0]);
}

/// A bounded range judges its last group against the track's max age past its end, as a
/// fetch of it does: one with no end of its own whose successor puts it past the max age is
/// old, though nothing in the range follows it, even with a later range open past a gap.
/// One within the max age is served.
#[test]
#[cfg(feature = "async")]
fn a_bounded_range_refuses_its_last_group_past_max_age() {
	for (edge, want) in [(2_500, "gap 0..1 (old)"), (1_500, "group 0")] {
		let mut producer = track_producer("test", Info::timed().with_max_age(Duration::from_secs(1)));
		for millis in [0, 1_000, edge] {
			append_at(&mut producer, millis);
		}
		let mut subscriber = producer
			.subscribe(replay().with_ranges([Range::groups(0..1)]))
			.ordered();
		assert_eq!(items(&mut subscriber), [want], "edge at {edge}ms");
		// A range open past a gap leaves the bounded one before it short: group 1 sits in
		// the gap, so only the whole track puts group 0 past the max age.
		let mut subscriber = producer
			.subscribe(replay().with_ranges([Range::groups(0..1), Range::groups(2..)]))
			.ordered();
		assert_eq!(
			items(&mut subscriber),
			[want, "group 2", "pending"],
			"edge at {edge}ms, an open tail"
		);
		// The reader's own budget still judges only within its range.
		let mut subscriber = producer.subscribe(within(Duration::ZERO, 0)).ordered();
		assert_eq!(items(&mut subscriber), [want], "edge at {edge}ms, a zero budget");
	}
}

/// A group the track's max age gave up stays given up when the reader widens its budget,
/// even once the edge that aged it is gone: the publisher's bound, not the reader's budget,
/// judged it. Group 0 is 1.6s behind the edge past the range, and within the range only
/// 0.9s behind group 1.
#[test]
#[cfg(feature = "async")]
fn a_bounded_range_keeps_a_group_past_max_age_given_up_on_widening() {
	let mut producer = track_producer("test", Info::timed().with_max_age(Duration::from_secs(1)));
	append_at(&mut producer, 0);
	append_at(&mut producer, 900);
	let mut edge = producer.append_next().unwrap();
	edge.write_frame(Frame::new(
		Timestamp::from_millis(2_500).unwrap(),
		bytes::Bytes::from_static(b"x"),
	))
	.unwrap();
	let mut subscriber = producer.subscribe(within(Duration::from_millis(100), 1));
	let waiter = kio::Waiter::noop();
	assert!(subscriber.poll_drop(&waiter).is_pending());
	assert_eq!(drain(&mut subscriber), vec![1]);
	// Named at the max age, so a peer reading it is settled however wide its budget.
	assert_eq!(
		subscriber.poll_drop(&waiter),
		Poll::Ready((0..1, Hole::stale(Duration::from_secs(1))))
	);

	edge.abort();
	subscriber.update(within(Duration::from_secs(10), 1)).unwrap();
	assert_eq!(
		drain(&mut subscriber),
		Vec::<u64>::new(),
		"the max age gave it up for good"
	);
}

/// Drift is measured only against groups the ranges cover: a group in the gap between
/// two spans is never read, so it neither sets the edge nor replaces the newest group
/// below it. A group in the later span is read, so it does: here group 9, where the live
/// join lands, while group 8 below it is in the gap.
#[test]
#[cfg(feature = "async")]
fn a_gap_between_ranges_is_not_a_drift_edge() {
	let ranges = || {
		within(Duration::ZERO, 1).with_ranges([
			Range {
				start: Start::within(Duration::ZERO),
				end: Some(1),
				..Default::default()
			},
			Range {
				start: Start::LATEST,
				end: Some(11),
				..Default::default()
			},
		])
	};
	let producer = track_producer("test", Info::timed());
	for (key, millis) in [(0, 0), (1, 1000), (8, 8000), (9, 9000)] {
		let mut group = producer.create_empty(group::Info { start: key }).unwrap();
		group
			.write_frame(Frame::new(
				Timestamp::from_millis(millis).unwrap(),
				bytes::Bytes::from_static(b"x"),
			))
			.unwrap();
		group.finish().unwrap();
	}
	// Under a zero budget, the newest group the ranges cover is the edge.
	assert_eq!(drain(&mut producer.subscribe(ranges())), vec![9]);

	let mut ten = producer.create_empty(group::Info { start: 10 }).unwrap();
	ten.write_frame(Frame::new(
		Timestamp::from_millis(10_000).unwrap(),
		bytes::Bytes::from_static(b"x"),
	))
	.unwrap();
	ten.finish().unwrap();
	assert_eq!(drain(&mut producer.subscribe(ranges())), vec![10]);
}

/// A group handed out before the ranges moved above it is judged against the new run,
/// not a cached group below its start: here group 1 would put group 0 18s behind the
/// edge, past the budget, where the run's own group 10, the latest when it joined, puts
/// it 9s behind.
#[kio::test]
#[cfg(feature = "async")]
async fn a_held_group_is_judged_against_the_moved_run() {
	let at = |millis| Timestamp::from_millis(millis).unwrap();
	let budget = Subscription::default().with_max(Duration::from_secs(15));
	let producer = track_producer("test", Info::timed());
	let mut subscriber = producer.subscribe(budget.clone());
	let mut zero = producer.create_empty(group::Info { start: 0 }).unwrap();
	zero.write_frame(Frame::new(at(0), bytes::Bytes::from_static(b"x")))
		.unwrap();
	let mut held = subscriber.recv_group().await.unwrap().expect("group 0");
	assert!(held.read_frame().await.unwrap().is_some());

	let mut ten = producer.create_empty(group::Info { start: 10 }).unwrap();
	ten.write_frame(Frame::new(at(10_000), bytes::Bytes::from_static(b"x")))
		.unwrap();
	ten.finish().unwrap();
	let run = Range {
		start: Start::Live {
			min: Some(Duration::ZERO),
			max: Some(Duration::from_secs(15)),
		},
		end: Some(19),
		..Default::default()
	};
	subscriber.update(budget.with_ranges([run])).unwrap();
	for (key, millis) in [(1, 1000), (19, 19_000)] {
		let mut group = producer.create_empty(group::Info { start: key }).unwrap();
		group
			.write_frame(Frame::new(at(millis), bytes::Bytes::from_static(b"x")))
			.unwrap();
		group.finish().unwrap();
	}

	let pending = kio::clock::sim::spawn(async move { held.read_frame().await });
	kio::clock::sim::yield_now().await;
	assert!(!pending.is_finished(), "group 0 is within the budget of its run");
}

/// A history read whose ranges passed over a group outside every range offers it once a
/// range covers it again, as any lowered start does. What it holds unread goes in the
/// subscription's order: the buffered groups first read, and the two a widening owes.
#[kio::test]
#[cfg(feature = "async")]
async fn a_widened_history_read_offers_a_group_it_passed_over() {
	for (order, want) in [
		(Order::Descending, [2, 1, 3, 4, 0]),
		(Order::Ascending, [1, 2, 3, 0, 4]),
	] {
		let producer = track_producer("test", Info::timed());
		let _everything = producer.subscribe(Subscription::default().with_ranges([Range::ALL]));
		let subscription = |range| Subscription::default().with_ranges([range]).ordered(order);
		let mut sub = producer.subscribe(subscription(Range::groups(1..3)));
		for key in 0..5 {
			let mut group = producer.create_empty(group::Info { start: key }).unwrap();
			group
				.write_frame(Frame::new(
					Timestamp::from_millis(key).unwrap(),
					bytes::Bytes::from_static(b"x"),
				))
				.unwrap();
			group.finish().unwrap();
		}
		let mut read = Vec::new();
		let oldest = Range {
			start: Start::Oldest,
			end: Some(4),
			..Default::default()
		};
		for (range, count) in [(None, 2), (Some(Range::groups(3..4)), 1), (Some(oldest), 2)] {
			if let Some(range) = range {
				sub.update(subscription(range)).unwrap();
			}
			for _ in 0..count {
				read.push(sub.recv_group().await.unwrap().expect("a group").start);
			}
			// Each window ends once read.
			assert!(sub.recv_group().await.unwrap().is_none(), "{order:?}: {read:?}");
		}
		assert_eq!(read, want, "{order:?}");
	}
}

/// A drift snapshot taken while the window waits on its first group is taken again once
/// that group settles it. Groups 0 and 1 land between the snapshot and the arrival: the
/// settled `0..=0` judges group 0 against itself, not group 1, which it never reads.
#[test]
fn the_first_arrival_retakes_a_pending_drift_snapshot() {
	for ordered in [false, true] {
		let mut producer = track_producer("test", Info::timed());
		// A live join at the first group to arrive, ending at time 0.
		let subscription = Subscription::default()
			.with_ranges([Range {
				start: Start::Live {
					min: Some(Duration::ZERO),
					max: None,
				},
				end: Some(0),
				..Default::default()
			}])
			.with_max(Duration::ZERO);
		let mut subscriber = producer.subscribe(subscription);
		let Inner::Plain(cursor) = &mut subscriber.inner else {
			unreachable!("a local subscriber reads its own cursor");
		};
		let waiter = kio::Waiter::noop();
		cursor.sync();
		assert!(cursor.filter.window.is_pending());
		let Poll::Ready(Ok(drift)) = cursor.poll_drift(&cursor.servable, &waiter) else {
			unreachable!("a drift snapshot is always ready");
		};

		append_at(&mut producer, 0);
		append_at(&mut producer, 1000);
		let res = match ordered {
			true => cursor.poll_next_with(0, drift, &waiter),
			false => cursor.poll_recv_with(drift, Pick::Next, &waiter),
		};
		let Poll::Ready(Ok(Walked::Found(peeked))) = res else {
			panic!("group 0 is the newest group its range reads (ordered: {ordered})");
		};
		assert_eq!(peeked.group.start, 0);
	}
}

/// A [`Control`] replacing the ranges and the cursor moving its cap each change only
/// their own part of what handed-out groups are judged against, whichever goes first,
/// and with the cap moving between the ranges being written and republished.
#[test]
fn a_control_update_and_a_cap_never_publish_a_mismatched_pair() {
	let published = |subscriber: &Subscriber| {
		let Inner::Plain(cursor) = &subscriber.inner else {
			unreachable!("a local subscriber reads its own cursor");
		};
		let current = cursor.published.read();
		(current.servable.clone(), current.cap)
	};
	let ranges = Subscription::default().with_range(10..20);
	// Nothing in 10..20 sits below a cap at 5.
	let expected = (Servable::NONE, Some(5));
	for order in ["ranges first", "cap first", "cap between"] {
		let producer = track_producer("test", Info::timed());
		// Group 10 is held, so the time start names it.
		producer
			.append_empty(Timestamp::from_millis(10).unwrap())
			.unwrap()
			.finish()
			.unwrap();
		let mut subscriber = producer.subscribe(Subscription::default());
		let control = subscriber.control();
		match order {
			"ranges first" => {
				control.update(ranges.clone()).unwrap();
				subscriber.set_range(..5);
			}
			"cap first" => {
				subscriber.set_range(..5);
				control.update(ranges.clone()).unwrap();
			}
			_ => {
				control.subscription.update(ranges.clone()).unwrap();
				subscriber.set_range(..5);
				control.republish.as_ref().unwrap().publish(&control.subscription);
			}
		}
		assert!(published(&subscriber) == expected, "{order}");
		let _ = subscriber.poll_recv_group(&kio::Waiter::noop());
		assert!(published(&subscriber) == expected, "{order}, once the cursor syncs");
	}
}

/// A search over a servable window of several runs, through the reader's index of the
/// live groups, finds what a scan of every live group would, in either direction, as
/// groups arrive, start, abort, leave the cache, or arrive again between searches that
/// keep the same index, and as the window is edited or replaced. Each window is searched on two tracks, as a
/// group's expiry that moved to a replacement copy searches its reader's.
#[test]
fn live_index_searches_match_a_scan_of_every_live_group() {
	// A small deterministic generator, so a failure replays.
	let seed = std::cell::Cell::new(0x2545_f491_4f6c_dd1d_u64);
	let next = |bound: u64| {
		let mut x = seed.get();
		x ^= x << 13;
		x ^= x >> 7;
		x ^= x << 17;
		seed.set(x);
		x % bound
	};
	const KEYS: u64 = 40;
	let at = |millis| Timestamp::from_millis(millis).unwrap();
	for round in 0..300 {
		let producers = [
			track_producer("test", Info::timed()),
			track_producer("copy", Info::timed()),
		];
		let runs = |count: u64| -> Vec<_> {
			(0..next(count + 1))
				.map(|_| {
					let start = next(KEYS);
					start..=start + next(5)
				})
				.collect()
		};
		let mut cover = Cover::new(runs(8));
		let mut layer = Vec::new();
		let mut groups = [Vec::new(), Vec::new()];
		let mut servable = Servable::NONE;
		let live = Arc::<Live>::default();
		for step in 0..30 {
			let key = next(KEYS);
			let track = next(2) as usize;
			let (producer, groups) = (&producers[track], &mut groups[track]);
			match next(6) {
				0 | 1 => {
					if let Ok(mut group) = producer.create_empty(group::Info { start: key }) {
						if next(3) > 0 {
							group
								.write_frame(Frame::new(at(key * 10), bytes::Bytes::from_static(b"x")))
								.unwrap();
						}
						groups.push(group);
					}
				}
				2 => {
					if let Some(index) = groups.iter().position(|group| group.start == key) {
						let _ = groups
							.swap_remove(index)
							.handle()
							.abort(Error::Stream(StreamError::Cancel));
					}
				}
				3 => {
					let _ = producer.modify().unwrap().uncache(key);
				}
				_ => {}
			}
			// Now and then the cap moves, keeping the runs and their index, or the runs are
			// edited.
			if step == 0 || next(4) == 0 {
				let cap = (next(4) == 0).then(|| next(KEYS + 2));
				if next(2) == 0 {
					for run in std::mem::replace(&mut layer, runs(2)) {
						cover.add(run, -1);
					}
					for run in &layer {
						cover.add(run.clone(), 1);
					}
				} else if next(8) == 0 {
					// Ranges replaced whole: a cover of another lineage.
					layer.clear();
					cover = Cover::new(runs(8));
				}
				servable = Servable::covering(cover.clone(), cap, &live);
			}
			for (track, producer) in producers.iter().enumerate() {
				let state = producer.state.read();
				let shown = |slot: &Slot| slot.is_shown().then_some(slot.group.start);
				for from in [0, next(KEYS), next(KEYS)] {
					for rev in [false, true] {
						let scan = state.live(from..).filter(|(key, _)| servable.contains(**key));
						let expected = match rev {
							true => scan.map(|(_, slot)| slot).rev().find_map(shown),
							false => scan.map(|(_, slot)| slot).find_map(shown),
						};
						let found = state.find_servable(&servable, from, rev, shown);
						let shape = match &servable {
							Servable::Run { start, end } => format!("run {start}..{end:?}"),
							Servable::Runs(several) => format!("{:?} below {:?}", several.groups, several.cap),
						};
						let cached: Vec<_> = state.live(..).map(|(key, slot)| (*key, slot.is_shown())).collect();
						assert_eq!(
							found, expected,
							"round {round} step {step} track {track} from {from}, rev {rev}: {shape}, cached {cached:?}"
						);
					}
				}
			}
		}
	}
}

/// A search that another search under another cover re-indexes between batches still
/// meets only its own groups: the index follows whichever cover searched it last.
#[test]
fn a_search_keeps_its_cover_across_batches() {
	let producer = track_producer("test", Info::timed());
	let _groups: Vec<_> = (0..40)
		.map(|key| producer.create_empty(group::Info { start: key }).unwrap())
		.collect();
	let live = Arc::default();
	let mine = Cover::new([0..=9, 11..=19]);
	let theirs = Cover::new([20..=29, 31..=39]);
	let (ours, other) = (
		Servable::covering(mine.clone(), None, &live),
		Servable::covering(theirs, None, &live),
	);
	let state = producer.state.read();
	let mut met = Vec::new();
	let found = state.find_servable(&ours, 0, false, |slot: &Slot| {
		if met.is_empty() {
			let theirs = state.find_servable(&other, 0, false, |slot: &Slot| Some(slot.group.start));
			assert_eq!(theirs, Some(20));
		}
		met.push(slot.group.start);
		None::<()>
	});
	assert_eq!(found, None);
	let expected: Vec<u64> = (0..40).filter(|key| mine.contains(*key)).collect();
	assert_eq!(met, expected);
}

/// Once churn leaves the index holding more entries than the cache, a cache that then
/// shrinks to its newest group still lets the index shrink, though every search answers
/// at the newest entry and never meets the stale ones.
#[test]
fn the_live_index_shrinks_with_the_cache() {
	let producer = track_producer("test", Info::timed());
	let groups: Vec<_> = (0..100)
		.map(|key| producer.create_empty(group::Info { start: key }).unwrap())
		.collect();
	let runs = Cover::new([0..=999, 1001..=u64::MAX]);
	let servable = Servable::covering(runs, None, &Arc::default());
	let Servable::Runs(several) = &servable else {
		panic!("several runs");
	};
	let entries = || -> usize {
		let indexes = several.live.0.lock().unwrap();
		indexes.iter().map(|indexed| indexed.groups.len()).sum()
	};
	let newest = |slot: &Slot| Some(slot.group.start);
	assert_eq!(
		producer.state.read().find_servable(&servable, 0, true, newest),
		Some(99)
	);
	assert_eq!(entries(), 100);

	// Most of the cache leaves, so a prune keeps only the groups still cached.
	for key in 0..60 {
		producer.modify().unwrap().uncache(key).unwrap();
	}
	assert_eq!(
		producer.state.read().find_servable(&servable, 0, true, newest),
		Some(99)
	);
	assert_eq!(entries(), 40);

	// Then all but the newest leaves.
	for key in 60..99 {
		producer.modify().unwrap().uncache(key).unwrap();
	}
	assert_eq!(
		producer.state.read().find_servable(&servable, 0, true, newest),
		Some(99)
	);
	assert_eq!(entries(), 1, "the stale entries are pruned");
	drop(groups);
}

/// A reader whose groups still wait on a live join keeps its cap: a group past it is
/// no newer group of the reader's.
#[test]
fn servable_within_keeps_the_cap_while_the_groups_wait() {
	let live = Arc::default();
	let pending = Servable::within(Some((None, Some(3))), &live);
	assert!(pending.contains(2));
	assert!(!pending.contains(3));
	let resolved = Servable::within(Some((Some(Cover::new(std::iter::once(1..=5))), Some(3))), &live);
	assert!(!resolved.contains(0) && resolved.contains(2) && !resolved.contains(3));
	assert!(Servable::within(Some((None, None)), &live).contains(u64::MAX));
	assert!(Servable::within(None, &live).contains(u64::MAX));
}

/// Capping a servable window in place keeps exactly the groups the set of its runs
/// keeps below the cap, so the single run stays off the heap without moving a bound.
#[test]
fn servable_below_matches_its_runs_below_the_cap() {
	// Inclusive (first, last) bounds, lowest first.
	let windows: [&[(u64, u64)]; 5] = [
		&[],
		&[(0, u64::MAX)],
		&[(5, 9)],
		&[(5, u64::MAX)],
		&[(2, 3), (6, 8), (12, u64::MAX)],
	];
	let caps = [
		None,
		Some(0),
		Some(2),
		Some(3),
		Some(5),
		Some(7),
		Some(9),
		Some(10),
		Some(13),
		Some(u64::MAX),
	];
	let points = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, u64::MAX - 1, u64::MAX];
	for bounds in windows {
		let runs = || bounds.iter().map(|&(first, last)| first..=last);
		// The runs counted once, and again with the first counted twice.
		let covers = [Cover::new(runs()), Cover::new(runs().chain(runs().take(1)))];
		for groups in covers {
			let servable = Servable::covering(groups, None, &Arc::default());
			if let [(first, last)] = bounds {
				assert!(
					servable
						== Servable::Run {
							start: *first,
							end: last.checked_add(1)
						},
					"{bounds:?}"
				);
			}
			for cap in caps {
				let expected = below(runs(), cap);
				let capped = servable.below(cap);
				for point in points {
					assert_eq!(
						capped.contains(point),
						expected.contains(&point),
						"{bounds:?} below {cap:?} at {point}"
					);
				}
				// One run below the cap stays off the heap.
				if let Some(run) = expected.iter().next()
					&& expected.len() == 1
				{
					assert!(
						capped
							== Servable::Run {
								start: *run.start(),
								end: run.end().checked_add(1)
							},
						"{bounds:?} below {cap:?}"
					);
				}
			}
		}
	}
}

/// Ranges replaced through a [`Control`] republish what a held group is judged against
/// at once, before the cursor next reads: group 0 is judged against the run's own
/// group 10, where its live join lands, not group 1, which the new ranges never read.
#[kio::test]
#[cfg(feature = "async")]
async fn a_control_update_moves_the_run_a_held_group_is_judged_against() {
	let at = |millis| Timestamp::from_millis(millis).unwrap();
	let budget = Subscription::default().with_max(Duration::from_secs(15));
	let producer = track_producer("test", Info::timed());
	let mut subscriber = producer.subscribe(budget.clone());
	let mut zero = producer.create_empty(group::Info { start: 0 }).unwrap();
	zero.write_frame(Frame::new(at(0), bytes::Bytes::from_static(b"x")))
		.unwrap();
	let mut held = subscriber.recv_group().await.unwrap().expect("group 0");
	assert!(held.read_frame().await.unwrap().is_some());

	let mut ten = producer.create_empty(group::Info { start: 10 }).unwrap();
	ten.write_frame(Frame::new(at(10_000), bytes::Bytes::from_static(b"x")))
		.unwrap();
	ten.finish().unwrap();
	let run = Range {
		start: Start::Live {
			min: Some(Duration::ZERO),
			max: Some(Duration::from_secs(15)),
		},
		end: Some(19),
		..Default::default()
	};
	subscriber.control().update(budget.with_ranges([run])).unwrap();
	for (key, millis) in [(1, 1000), (19, 19_000)] {
		let mut group = producer.create_empty(group::Info { start: key }).unwrap();
		group
			.write_frame(Frame::new(at(millis), bytes::Bytes::from_static(b"x")))
			.unwrap();
		group.finish().unwrap();
	}

	let pending = kio::clock::sim::spawn(async move { held.read_frame().await });
	kio::clock::sim::yield_now().await;
	assert!(!pending.is_finished(), "group 0 is within the budget of its run");
	drop(subscriber);
}

#[test]
#[cfg(feature = "async")]
fn a_capped_subscriber_measures_drift_against_its_cap() {
	let mut producer = track_producer("test", Info::timed());
	append_at(&mut producer, 0);
	append_at(&mut producer, 1000);

	// Capped at group 0: the route running on past the cap is data this subscriber
	// can never be served, so it isn't a live edge to be late against.
	let mut subscriber = producer.subscribe(within(Duration::ZERO, None));
	subscriber.set_range(..1);
	assert_eq!(drain(&mut subscriber), vec![0]);

	// Raising the cap re-offers the parked group, now measured against the wider
	// edge it just admitted.
	subscriber.set_range(..);
	assert_eq!(drain(&mut subscriber), vec![1]);
}

#[test]
#[cfg(feature = "async")]
fn subscriber_control_updates_while_read_future_is_pending() {
	let producer = track_producer("test", Info::timed());
	let mut subscriber = producer.subscribe(None);
	let control = subscriber.control();

	let mut recv = Box::pin(subscriber.recv_group());
	assert!(recv.as_mut().now_or_never().is_none());

	control.update(Subscription::default().prioritized(7)).unwrap();

	let aggregate = producer.subscription().expect("expected an active subscription");
	assert_eq!(aggregate.policy().priority, 7);
}

#[test]
fn dropped_subscriber_leaves_no_ghost_in_aggregate() {
	// Regression (#2351): a departed subscriber must not keep contributing its
	// last subscription to the aggregate. When it did, a relay's linger loop
	// never observed the track going idle, and an identical viewer reconnecting
	// within the linger window was reset when the stale timer fired.
	let mut producer = track_producer("test", Info::timed());
	let a = producer.subscribe(Subscription::default().prioritized(5));

	// Prime the change cursor: the aggregate currently has one subscriber.
	let waiter = kio::Waiter::noop();
	assert!(
		matches!(producer.poll_subscription_changed(&waiter), Poll::Ready(Ok(Some(_)))),
		"one live subscriber should aggregate to Some",
	);

	// The only subscriber leaves.
	drop(a);

	// The aggregate must report the drop to None, not the ghost's last value.
	assert!(
		matches!(producer.poll_subscription_changed(&waiter), Poll::Ready(Ok(None))),
		"a dropped subscriber must not linger in the aggregate",
	);

	// And the snapshot used by the linger loop must agree.
	assert!(
		producer.subscription().is_none(),
		"snapshot must exclude a dropped subscriber",
	);
}

#[test]
fn dropped_subscriber_wakes_the_aggregate() {
	// The value being right isn't enough: nothing re-polls the aggregate on its
	// own, so the drop has to wake the waiter. A subscriber contributing demand
	// takes `kio::Consumer::poll`'s Ready path, which registers no waiter, so
	// the departure needs the closed waiter armed explicitly. Without it a relay
	// never learns the last viewer left and holds the upstream subscription (and
	// the upstream's viewer count) open forever.
	use std::sync::atomic::{AtomicBool, Ordering};

	let mut producer = track_producer("test", Info::timed());
	let a = producer.subscribe(Subscription::default().prioritized(5));

	let woken = Arc::new(AtomicBool::new(false));
	let waiter = kio::Waiter::new(futures::task::waker(Arc::new(FlagWake(woken.clone()))));

	// Prime the cursor, then confirm the next poll parks.
	assert!(matches!(
		producer.poll_subscription_changed(&waiter),
		Poll::Ready(Ok(Some(_)))
	));
	assert!(
		producer.poll_subscription_changed(&waiter).is_pending(),
		"the aggregate is unchanged, so this poll must park",
	);
	assert!(!woken.load(Ordering::SeqCst), "nothing happened yet");

	drop(a);
	assert!(
		woken.load(Ordering::SeqCst),
		"the last subscriber leaving must wake the aggregate watcher",
	);
}

#[test]
fn widest_subscriber_update_wakes_the_aggregate() {
	// The value counterpart of the drop above. A subscriber that widens the
	// fold takes the Ready path too, so its next update registered no waiter.
	// A relay whose upstream cap came from a downstream reader then never
	// learned that the reader lifted it, and the groups parked upstream never
	// resumed: every session stayed up and nothing flowed.
	use std::sync::atomic::{AtomicBool, Ordering};

	let mut producer = track_producer("test", Info::timed());
	let _narrow = producer.subscribe(Subscription::default().with_end(4));
	let mut wide = producer.subscribe(Subscription::default());

	let woken = Arc::new(AtomicBool::new(false));
	let waiter = kio::Waiter::new(futures::task::waker(Arc::new(FlagWake(woken.clone()))));

	assert!(matches!(
		producer.poll_subscription_changed(&waiter),
		Poll::Ready(Ok(Some(_)))
	));
	assert!(producer.poll_subscription_changed(&waiter).is_pending());
	assert!(!woken.load(Ordering::SeqCst), "nothing happened yet");

	wide.update(Subscription::default().with_end(6)).unwrap();
	assert!(
		woken.load(Ordering::SeqCst),
		"the widest subscriber changing must wake the aggregate watcher",
	);
	match producer.poll_subscription_changed(&waiter) {
		Poll::Ready(Ok(Some(sub))) => assert_eq!(sub.end(), Some(6)),
		other => panic!("expected the narrowed aggregate, got {other:?}"),
	}
}

/// An [`ArcWake`] that just records that it was woken.
struct FlagWake(Arc<std::sync::atomic::AtomicBool>);

impl futures::task::ArcWake for FlagWake {
	fn wake_by_ref(arc_self: &Arc<Self>) {
		arc_self.0.store(true, std::sync::atomic::Ordering::SeqCst);
	}
}

#[test]
fn out_of_order_max_key_at_front() {
	let producer = track_producer("test", Info::timed());

	// Arrive out of order: seq 5 first, then 3, then 4.
	let _open = producer.create_empty(group::Info { start: 5 }).unwrap();
	let _open = producer.create_empty(group::Info { start: 3 }).unwrap();
	let _open = producer.create_empty(group::Info { start: 4 }).unwrap();

	// max_key = 5, which is at the front of the VecDeque.
	{
		let state = producer.state.read();
		assert_eq!(state.max_key, Some(5));
	}

	// Expire all three groups.
	elapse(&producer, cache::DEFAULT_EXPIRY + Duration::from_secs(1));

	// Append seq 6 (becomes new max_key).
	let _open = producer.append_next().unwrap(); // seq 6

	// Seq 3, 4, 5 are all expired. Seq 5 was the old max_key but now 6 is.
	// All old groups are evicted.
	{
		let state = producer.state.read();
		assert_eq!(live_groups(&state), 1);
		assert_eq!(first_live_key(&state), 6);
		assert!(!state.lookup.contains_key(&3));
		assert!(!state.lookup.contains_key(&4));
		assert!(!state.lookup.contains_key(&5));
		assert!(state.lookup.contains_key(&6));
	}
}

#[test]
fn max_key_at_front_blocks_trim() {
	let producer = track_producer("test", Info::timed());

	// Arrive: seq 5, then seq 3.
	producer
		.create_empty(group::Info { start: 5 })
		.unwrap()
		.finish()
		.unwrap();

	elapse(&producer, cache::DEFAULT_EXPIRY + Duration::from_secs(1));

	// Seq 3 arrives late; max_key is still 5 (at front).
	producer
		.create_empty(group::Info { start: 3 })
		.unwrap()
		.finish()
		.unwrap();

	// Seq 5 is max_key (protected). Seq 3 is not expired (just created).
	// Nothing should be evicted.
	{
		let state = producer.state.read();
		assert_eq!(live_groups(&state), 2);
		assert_eq!(first_arrival(&state), 0);
	}

	// Expire seq 3 as well.
	elapse(&producer, cache::DEFAULT_EXPIRY + Duration::from_secs(1));

	// Seq 2 arrives late, triggering eviction.
	producer
		.create_empty(group::Info { start: 2 })
		.unwrap()
		.finish()
		.unwrap();

	// Seq 5 is the live edge (protected) and still resolves at the front of
	// `arrival`, so nothing is trimmed and the queue still starts at position 0.
	// Seq 3 expired out of `lookup`, leaving a hole its arrival entry no longer
	// resolves; seq 2 is fresh and kept.
	{
		let state = producer.state.read();
		assert_eq!(live_groups(&state), 2);
		assert_eq!(first_arrival(&state), 0);
		assert!(state.lookup.contains_key(&5));
		assert!(!state.lookup.contains_key(&3));
		assert!(state.lookup.contains_key(&2));
	}

	// Consumer should still be able to read through the hole.
	let mut consumer = producer.subscribe(None);
	let group = consumer.assert_group();
	// consume() starts at index 0; the first arrival entry that still resolves is seq 5.
	assert_eq!(group.start, 5);
}

#[test]
#[cfg(feature = "async")]
fn abort_drops_open_groups() {
	let producer = track_producer("test", Info::timed());
	let _writer_1 = producer.append_next().unwrap();
	let _writer_2 = producer.append_next().unwrap();

	let mut consumer = producer.subscribe(None);
	assert_eq!(live_groups(&producer.state.read()), 2);

	producer.clone().abort(Error::Stream(StreamError::Cancel)).unwrap();

	// Nobody will finish them, so they leave the cache rather than park a reader.
	assert!(
		producer.state.read().lookup.is_empty(),
		"open groups are dropped on abort"
	);
	let result = consumer.recv_group().now_or_never().expect("should not block");
	assert!(matches!(result, Err(Error::Stream(StreamError::Cancel))));
}

#[test]
#[cfg(feature = "async")]
fn drop_unfinished_clears_cached_groups() {
	let producer = track_producer("test", Info::timed());
	let writer = producer.clone();
	let _open = writer.append_next().unwrap();

	// A stale consumer keeps the channel (and thus the cache) alive.
	let mut consumer = producer.subscribe(None);
	assert_eq!(live_groups(&producer.state.read()), 1);

	// Drop every producer without finishing: the cache is released.
	drop(writer);
	drop(producer);

	let result = consumer.recv_group().now_or_never().expect("should not block");
	assert!(matches!(result, Err(Error::Dropped)));
}

/// Aborting a track aborts its open groups: a reader that already pulled one ends with
/// the error, and the group's writer fails.
#[test]
#[cfg(feature = "async")]
fn abort_ends_a_pulled_open_group() {
	let producer = track_producer("test", Info::timed());
	let mut consumer = producer.subscribe(None);
	let mut writer = producer.append_next().unwrap();
	writer
		.write_frame(Frame::new(writer.key_time(), bytes::Bytes::from_static(b"x")))
		.unwrap();
	let mut group = consumer.assert_group();
	assert!(group.read_frame().now_or_never().unwrap().unwrap().is_some());

	producer.clone().abort(Error::Stream(StreamError::Cancel)).unwrap();
	let read = group.read_frame().now_or_never().expect("should not block");
	assert!(matches!(read, Err(Error::Stream(StreamError::Cancel))), "{read:?}");
	let write = writer.write_frame(Frame::new(writer.key_time(), bytes::Bytes::from_static(b"y")));
	assert!(matches!(write, Err(Error::Stream(StreamError::Cancel))), "{write:?}");
}

/// A reader still in an open group keeps the track used after its subscription leaves,
/// so only its leaving lets an unused abort end the group's writer.
#[test]
#[cfg(feature = "async")]
fn abort_unwanted_waits_for_a_pulled_open_group() {
	let producer = track_producer("test", Info::timed());
	let mut consumer = producer.subscribe(None);
	let mut writer = producer.append_next().unwrap();
	writer
		.write_frame(Frame::new(writer.key_time(), bytes::Bytes::from_static(b"x")))
		.unwrap();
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

/// Dropping the last producer without a finish aborts its open groups with
/// [`Error::Dropped`].
#[test]
#[cfg(feature = "async")]
fn drop_unfinished_ends_a_pulled_open_group() {
	let producer = track_producer("test", Info::timed());
	let mut consumer = producer.subscribe(None);
	let mut writer = producer.append_next().unwrap();
	writer
		.write_frame(Frame::new(writer.key_time(), bytes::Bytes::from_static(b"x")))
		.unwrap();
	let mut group = consumer.assert_group();
	assert!(group.read_frame().now_or_never().unwrap().unwrap().is_some());

	drop(producer);
	let read = group.read_frame().now_or_never().expect("should not block");
	assert!(matches!(read, Err(Error::Dropped)), "{read:?}");
	let write = writer.write_frame(Frame::new(writer.key_time(), bytes::Bytes::from_static(b"y")));
	assert!(matches!(write, Err(Error::Dropped)), "{write:?}");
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
	live.write_frame(Frame::new(live.key_time(), bytes::Bytes::from_static(b"delta")))
		.unwrap();

	let _fetch = consumer.fetch_group(0, None);
	let request = dynamic.requested_fill_group().await.unwrap();
	let mut head = request.accept(Info::timed()).unwrap().expect("a fresh group");
	head.write_frame(Frame::new(head.key_time(), bytes::Bytes::from_static(b"snapshot")))
		.unwrap();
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

#[test]
#[cfg(feature = "async")]
fn drop_finished_keeps_cached_groups() {
	let producer = track_producer("test", Info::timed());
	producer.append_next().unwrap().finish().unwrap();
	let producer = producer.finish().unwrap();

	let mut consumer = producer.subscribe(None);
	drop(producer);

	// A cleanly finished track keeps its cache so the consumer can still drain.
	assert_eq!(consumer.assert_group().start, 0);
	let done = consumer.recv_group().now_or_never().expect("should not block").unwrap();
	assert!(done.is_none(), "consumer should drain then see clean finish");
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
	producer
		.create_empty(group::Info { start: 0 })
		.unwrap()
		.finish()
		.unwrap();
	producer
		.create_empty(group::Info { start: 2 })
		.unwrap()
		.finish()
		.unwrap();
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

#[test]
fn append_finish_cannot_be_rewritten() {
	let producer = track_producer("test", Info::timed());

	// Finishing an empty track is valid (fin = 0, total groups = 0). Another clone can
	// neither finish again nor append.
	assert!(producer.clone().finish().is_ok());
	assert!(producer.clone().finish().is_err());
	assert!(producer.append_next().is_err());
}

#[test]
fn finish_after_groups() {
	let producer = track_producer("test", Info::timed());

	let _open = producer.append_next().unwrap();
	assert!(producer.clone().finish().is_ok());
	assert!(producer.clone().finish().is_err());
	assert!(producer.append_next().is_err());
}

/// The handle `finish` returns still fills an older group below the end, refuses one at or
/// past it, and ends its readers cleanly once the late group finishes.
#[test]
#[cfg(feature = "async")]
fn finished_track_fills_a_late_group_below_its_end() {
	let producer = track_producer("test", Info::timed());
	let mut ordered = producer.subscribe(replay()).ordered();
	producer
		.create_empty(group::Info { start: 1 })
		.unwrap()
		.finish()
		.unwrap();
	let finished = producer.finish().unwrap();
	assert!(matches!(
		finished.create_empty(group::Info { start: 2 }),
		Err(Error::Closed)
	));

	let mut late = finished.create_empty(group::Info { start: 0 }).unwrap();
	late.write_frame(Frame::new(late.key_time(), &b"late"[..])).unwrap();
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
		group
			.write_frame(Frame::new(group.key_time(), b"x".as_slice()))
			.unwrap();
	}
	group.finish().unwrap();
	let consumer = producer.consume();
	drop(producer);
	// Date the last activity before advancing the cache clock past expiry.
	pool.sweep();
	pool.step(Duration::from_secs(2));
	pool.sweep();
	assert!(consumer.peek_group(5).is_none(), "payload cache expired");
	let mut sub = consumer.subscribe(replay()).now_or_never().unwrap().unwrap();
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
		group
			.write_frame(Frame::new(group.key_time(), b"x".as_slice()))
			.unwrap();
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
		group
			.write_frame(Frame::new(group.key_time(), b"x".as_slice()))
			.unwrap();
		if !early {
			producer.finish_at(end).unwrap();
		}
		group
			.write_frame(Frame::new(group.key_time(), b"x".as_slice()))
			.unwrap();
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
	producer
		.create_empty(group::Info { start: 5 })
		.unwrap()
		.finish()
		.unwrap();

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
	producer
		.create_empty(group::Info { start: 6 })
		.unwrap()
		.finish()
		.unwrap();
	assert_eq!(consumer.assert_group().start, 6);
	let done = consumer
		.recv_group()
		.now_or_never()
		.expect("should not block")
		.expect("would have errored");
	assert!(done.is_none(), "track completes once the boundary is reached");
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
	open.write_frame(Frame::new(Timestamp::from_millis(0).unwrap(), &b"a"[..]))
		.unwrap();
	open.write_frame(Frame::new(Timestamp::from_millis(10).unwrap(), &b"b"[..]))
		.unwrap();
	open.finish().unwrap();
	let mut ended = producer.append_empty(Timestamp::from_millis(20).unwrap()).unwrap();
	ended
		.write_frame(Frame::new(Timestamp::from_millis(20).unwrap(), &b"c"[..]))
		.unwrap();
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
	let mut arrival = producer.subscribe(within(Duration::ZERO, None));
	let mut ordered = producer.subscribe(within(Duration::ZERO, None)).ordered();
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

/// A received copy's end holds readers at a hole below it, since a lower group's stream
/// may arrive after a higher one, until the hole fills or its grace passes. The last
/// producer going ends them regardless.
#[kio::test]
#[cfg(feature = "async")]
async fn a_pending_tail_holds_readers_at_a_hole() {
	let mut producer = track_producer("test", None);
	producer.received();
	let mut arrival = producer.subscribe(replay());
	// The wire declares where the feed starts.
	producer.start_at(0).unwrap();
	producer.finish_at(Position::group(3)).unwrap();
	let _high = producer.create_empty(group::Info { start: 2 }).unwrap();
	assert_eq!(arrival.assert_group().start, 2);
	assert!(arrival.recv_group().now_or_never().is_none(), "held at the hole");

	// The late lower groups are delivered, then the full tail ends the reader.
	let _low = producer.create_empty(group::Info { start: 0 }).unwrap();
	assert_eq!(arrival.assert_group().start, 0);
	assert!(arrival.recv_group().now_or_never().is_none(), "group 1 is still owed");
	let _mid = producer.create_empty(group::Info { start: 1 }).unwrap();
	assert_eq!(arrival.assert_group().start, 1);
	assert!(arrival.recv_group().now_or_never().unwrap().unwrap().is_none());

	// The grace passing ends readers at the boundary, hole and all.
	let mut producer = track_producer("test", None);
	producer.received();
	let mut arrival = producer.subscribe(replay());
	producer.start_at(0).unwrap();
	producer.finish_at(Position::group(2)).unwrap();
	let _high = producer.create_empty(group::Info { start: 1 }).unwrap();
	assert_eq!(arrival.assert_group().start, 1);
	assert!(arrival.recv_group().now_or_never().is_none());
	// The subscription's max delay is the grace.
	elapse(&producer, replay().widest());
	assert!(arrival.recv_group().now_or_never().unwrap().unwrap().is_none());

	// So does the last producer going.
	let mut producer = track_producer("test", None);
	producer.received();
	let mut arrival = producer.subscribe(replay());
	producer.start_at(0).unwrap();
	producer.finish_at(Position::group(2)).unwrap();
	let _high = producer.create_empty(group::Info { start: 1 }).unwrap();
	assert_eq!(arrival.assert_group().start, 1);
	drop(producer);
	assert!(arrival.recv_group().now_or_never().unwrap().unwrap().is_none());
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
		producer
			.create_empty(group::Info { start: 1 })
			.unwrap()
			.finish()
			.unwrap();
		assert_eq!(arrival.assert_group().start, 1);
		if arrived_late {
			// The end comes later than the arrival, so its gap runs from the end.
			elapse(&producer, grace / 2);
		}
		producer.finish_at(Position::group(end)).unwrap();

		let woken = Arc::new(std::sync::atomic::AtomicBool::new(false));
		let waiter = kio::Waiter::new(futures::task::waker(Arc::new(FlagWake(woken.clone()))));
		assert!(
			arrival.poll_recv_group(&waiter).is_pending(),
			"end {end}: held at the hole"
		);
		if arrived_late {
			// Hole 0 folds a grace after the arrival: the reader wakes to judge it a miss,
			// which nothing fills, and stays held for the holes above.
			elapse(&producer, grace / 2);
			assert!(woken.swap(false, Ordering::SeqCst), "end {end}: the fold went unjudged");
			assert!(arrival.poll_recv_group(&waiter).is_pending());
			elapse(&producer, grace / 2 - Duration::from_millis(1));
		} else {
			elapse(&producer, grace - Duration::from_millis(1));
		}
		assert!(!woken.load(Ordering::SeqCst), "end {end}: woken before the grace");
		assert!(arrival.poll_recv_group(&waiter).is_pending());
		elapse(&producer, Duration::from_millis(1));
		assert!(
			woken.load(Ordering::SeqCst),
			"end {end}: the grace never woke the reader"
		);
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
			producer
				.create_empty(group::Info { start: arrived })
				.unwrap()
				.finish()
				.unwrap();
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
			producer
				.create_empty(group::Info { start: missing })
				.unwrap()
				.finish()
				.unwrap();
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
		producer
			.create_empty(group::Info { start: key })
			.unwrap()
			.finish()
			.unwrap();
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

/// Only a received copy waits for its tail: a local publisher's end below a hole ends
/// readers once the edge reaches it, as the publisher skipped the group.
#[test]
#[cfg(feature = "async")]
fn a_local_end_does_not_wait_for_a_tail() {
	let mut producer = track_producer("test", None);
	let mut arrival = producer.subscribe(replay());
	producer.start_at(0).unwrap();
	producer.finish_at(Position::group(2)).unwrap();
	producer
		.create_empty(group::Info { start: 1 })
		.unwrap()
		.finish()
		.unwrap();
	assert_eq!(arrival.assert_group().start, 1);
	assert!(arrival.recv_group().now_or_never().unwrap().unwrap().is_none());
}

/// A group the publisher dropped is not in flight, so it holds no reader at the end.
#[test]
#[cfg(feature = "async")]
fn a_dropped_group_fills_the_tail() {
	let mut producer = track_producer("test", None);
	producer.received();
	let mut arrival = producer.subscribe(replay());
	producer.start_at(0).unwrap();
	producer.finish_at(Position::group(3)).unwrap();
	producer
		.create_empty(group::Info { start: 2 })
		.unwrap()
		.finish()
		.unwrap();
	assert_eq!(arrival.assert_group().start, 2);
	assert!(arrival.recv_group().now_or_never().is_none(), "held at the hole");
	producer.drop_groups(0..2);
	assert!(arrival.recv_group().now_or_never().unwrap().unwrap().is_none());
}

/// While the start is pending, everything below the end is owed, but only what has
/// not arrived or been dropped: an end with nothing missing below it ends readers at once.
#[test]
#[cfg(feature = "async")]
fn a_pending_start_owes_nothing_already_accounted_for() {
	// An end before the first group owes nothing.
	let mut producer = track_producer("test", None);
	producer.received();
	producer.request_start(None).unwrap();
	let mut arrival = producer.subscribe(replay());
	producer.finish_at(Position::group(0)).unwrap();
	assert!(arrival.recv_group().now_or_never().unwrap().unwrap().is_none());

	// Nor does one whose groups below it all arrived or were dropped.
	let mut producer = track_producer("test", None);
	producer.received();
	producer.request_start(None).unwrap();
	let mut arrival = producer.subscribe(replay());
	producer
		.create_empty(group::Info { start: 0 })
		.unwrap()
		.finish()
		.unwrap();
	assert_eq!(arrival.assert_group().start, 0);
	producer.drop_groups(1..2);
	producer.finish_at(Position::group(2)).unwrap();
	assert!(arrival.recv_group().now_or_never().unwrap().unwrap().is_none());

	// A hole is still owed until the grace passes.
	let mut producer = track_producer("test", None);
	producer.received();
	producer.request_start(None).unwrap();
	let mut arrival = producer.subscribe(replay());
	producer
		.create_empty(group::Info { start: 1 })
		.unwrap()
		.finish()
		.unwrap();
	assert_eq!(arrival.assert_group().start, 1);
	producer.finish_at(Position::group(2)).unwrap();
	assert!(arrival.recv_group().now_or_never().is_none(), "group 0 is owed");
	elapse(&producer, replay().widest());
	assert!(arrival.recv_group().now_or_never().unwrap().unwrap().is_none());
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
	let req = dynamic.requested_fill_group().now_or_never().unwrap().unwrap();
	req.accept(None).unwrap().expect("a fresh group").finish().unwrap();
	assert!(
		arrival.recv_group().now_or_never().is_none(),
		"the live group 0 is still owed"
	);
}

/// An abort ends the wait for a pending tail. A group the tail still owed was cut off,
/// so readers get the abort rather than a clean end without it.
#[kio::test]
#[cfg(feature = "async")]
async fn an_abort_errors_a_pending_tail_short_of_a_group() {
	let mut producer = track_producer("test", None);
	producer.received();
	let mut arrival = producer.subscribe(None);
	producer.start_at(0).unwrap();
	producer.finish_at(Position::group(2)).unwrap();
	let high = producer.create_empty(group::Info { start: 1 }).unwrap();
	high.finish().unwrap();
	assert_eq!(arrival.assert_group().start, 1);
	assert!(arrival.recv_group().now_or_never().is_none(), "held at the hole");

	producer.abort(Error::Dropped).unwrap();
	assert!(matches!(
		arrival.recv_group().now_or_never().unwrap(),
		Err(Error::Dropped)
	));
}

/// A reader that got every group ends cleanly, even when the track aborts before the
/// reader polls past the last one.
#[kio::test]
#[cfg(feature = "async")]
async fn an_abort_after_a_full_tail_ends_cleanly() {
	let mut producer = track_producer("test", None);
	producer.received();
	let mut arrival = producer.subscribe(replay());
	producer.start_at(0).unwrap();
	producer.finish_at(Position::group(2)).unwrap();
	for key in [1, 0] {
		producer
			.create_empty(group::Info { start: key })
			.unwrap()
			.finish()
			.unwrap();
	}
	producer.clone().abort(Error::Dropped).unwrap();
	assert_eq!(arrival.assert_group().start, 1);
	assert_eq!(arrival.assert_group().start, 0);
	assert!(arrival.recv_group().now_or_never().unwrap().unwrap().is_none());
}

/// A gap the grace already gave up on was lost before the abort, not cut off by it, so
/// readers end cleanly. Within the grace, the same abort errors them.
#[kio::test]
#[cfg(feature = "async")]
async fn an_abort_past_the_grace_ends_a_pending_tail_cleanly() {
	for (waited, ended) in [(ledger::GRACE / 2, false), (ledger::GRACE, true)] {
		let mut producer = track_producer("test", None);
		producer.received();
		let mut arrival = producer.subscribe(None);
		producer.start_at(0).unwrap();
		producer.finish_at(Position::group(3)).unwrap();
		for key in [0, 2] {
			producer
				.create_empty(group::Info { start: key })
				.unwrap()
				.finish()
				.unwrap();
			assert_eq!(arrival.assert_group().start, key);
		}
		assert!(arrival.recv_group().now_or_never().is_none(), "held at the hole");

		elapse(&producer, waited);
		producer.abort(Error::Dropped).unwrap();
		let res = arrival.recv_group().now_or_never().unwrap();
		assert_eq!(matches!(res, Ok(None)), ended, "waited {waited:?}");
	}
}

/// An evicted group still arrived, so the pending tail counts it: readers end at the
/// declared end rather than wait for the session to settle the tail.
#[test]
#[cfg(feature = "async")]
fn an_evicted_group_still_fills_a_pending_tail() {
	let mut producer = track_producer("test", None);
	producer.received();
	let mut arrival = producer.subscribe(replay());
	producer.start_at(0).unwrap();
	producer.finish_at(Position::group(3)).unwrap();
	for key in [0, 1] {
		producer
			.create_empty(group::Info { start: key })
			.unwrap()
			.finish()
			.unwrap();
		assert_eq!(arrival.assert_group().start, key);
	}
	elapse(&producer, cache::DEFAULT_EXPIRY + Duration::from_secs(1));
	producer
		.create_empty(group::Info { start: 2 })
		.unwrap()
		.finish()
		.unwrap();
	assert!(!producer.state.read().lookup.contains_key(&0), "group 0 was evicted");
	assert_eq!(arrival.assert_group().start, 2);
	assert!(arrival.recv_group().now_or_never().unwrap().unwrap().is_none());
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
		producer
			.create_empty(group::Info { start: 1 })
			.unwrap()
			.finish()
			.unwrap();
		if declared_first {
			producer.finish_at(Position::group(2)).unwrap();
		}
		head.abort();
		assert!(!producer.state.read().lookup.contains_key(&0), "reclaimed at once");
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

/// A reclaimed cut stops holding the end once its key resolves: a copy of it created again
/// finishes, or it is skipped or dropped for good. The wait parked on the end wakes, the end
/// settles clean, and a later track abort keeps it.
#[test]
#[cfg(feature = "async")]
fn a_resolved_cut_releases_the_end() {
	use std::sync::atomic::{AtomicBool, Ordering};

	for resolve in ["refill", "skip", "drop"] {
		let mut producer = track_producer("test", Info::timed());
		let requests = producer.requests();
		let consumer = producer.consume();
		let noop = kio::Waiter::noop();

		let head = producer.create_empty(group::Info { start: 0 }).unwrap();
		producer
			.create_empty(group::Info { start: 1 })
			.unwrap()
			.finish()
			.unwrap();
		head.abort();
		producer.finish_at(Position::group(2)).unwrap();
		let woken = Arc::new(AtomicBool::new(false));
		let waiter = kio::Waiter::new(futures::task::waker(Arc::new(FlagWake(woken.clone()))));
		assert!(producer.poll_closed(&waiter).is_pending(), "{resolve}");

		match resolve {
			"refill" => {
				let refill = producer.create_empty(group::Info { start: 0 }).unwrap();
				assert!(producer.poll_closed(&waiter).is_pending(), "{resolve}: still written");
				woken.store(false, Ordering::SeqCst);
				refill.finish().unwrap();
			}
			"skip" => requests.skip_groups(0..1),
			_ => requests.drop_groups(0..1).unwrap(),
		}
		assert!(woken.load(Ordering::SeqCst), "{resolve}: resolving wakes the wait");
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
	producer
		.create_empty(group::Info { start: 1 })
		.unwrap()
		.finish()
		.unwrap();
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
	producer
		.create_empty(group::Info { start: 1 })
		.unwrap()
		.finish()
		.unwrap();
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
	fetched
		.write_frame(Frame::new(fetched.key_time(), bytes::Bytes::from_static(b"tail")))
		.unwrap();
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
		head.write_frame(Frame::new(head.key_time(), bytes::Bytes::from_static(b"a")))
			.unwrap();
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
			fetched
				.write_frame(Frame::new(fetched.key_time(), bytes::Bytes::from_static(payload)))
				.unwrap();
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

/// A group dropped for good while still open below the end no longer holds it: the end
/// settles clean at once rather than once a scan reclaims the dropped copy.
#[test]
#[cfg(feature = "async")]
fn a_group_dropped_below_the_end_does_not_hold_it() {
	let noop = kio::Waiter::noop();
	let mut producer = track_producer("test", Info::timed());
	let requests = producer.requests();
	let _head = producer.create_empty(group::Info { start: 0 }).unwrap();
	producer
		.create_empty(group::Info { start: 1 })
		.unwrap()
		.finish()
		.unwrap();
	producer.finish_at(Position::group(2)).unwrap();
	assert!(producer.poll_closed(&noop).is_pending());
	requests.drop_groups(0..1).unwrap();
	let closed = producer.poll_closed(&noop);
	assert!(matches!(closed, Poll::Ready(Ok(()))), "{closed:?}");
}

/// A local session closing is a dead route to the origin, not finished content, so a
/// replacement route can take over where it left off.
#[test]
fn session_close_is_not_completion_and_keeps_the_resume_position() {
	let producer = track_producer("local", Info::timed());
	let consumer = producer.consume();
	producer.append_next().unwrap().finish().unwrap();
	let mut group = producer.append_next().unwrap();
	group
		.write_frame(Frame::new(group.key_time(), bytes::Bytes::from_static(b"a")))
		.unwrap();
	group
		.write_frame(Frame::new(group.key_time(), bytes::Bytes::from_static(b"b")))
		.unwrap();
	producer
		.abort(Error::Stream(StreamError::Session(crate::SessionError::Cancel)))
		.unwrap();
	assert!(matches!(
		consumer.poll_complete(&kio::Waiter::noop()),
		Poll::Ready(Err(_))
	));
	assert_eq!(consumer.resume_position(), Some(Position { group: 1, frame: 2 }));
}

/// `closed` settles once the declared end is reached, not when it is declared, and an
/// abort after that keeps the clean outcome.
#[test]
#[cfg(feature = "async")]
fn closed_settles_on_a_reached_end() {
	let waiter = kio::Waiter::noop();
	let mut producer = track_producer("test", Info::timed());
	let demand = producer.demand();
	producer.append_next().unwrap().finish().unwrap();
	producer.finish_at(Position::group(2)).unwrap();
	assert!(producer.poll_closed(&waiter).is_pending(), "group 1 is still to come");
	assert!(demand.closed().now_or_never().is_none());

	producer.append_next().unwrap().finish().unwrap();
	assert!(matches!(producer.poll_closed(&waiter), Poll::Ready(Ok(()))));
	assert!(matches!(demand.closed().now_or_never(), Some(Ok(()))));
	assert!(
		producer.poll_aborted(&waiter).is_pending(),
		"lower groups may still arrive"
	);

	producer.clone().abort(Error::Stream(StreamError::Cancel)).unwrap();
	assert!(matches!(producer.poll_closed(&waiter), Poll::Ready(Ok(()))));
	assert!(matches!(demand.closed().now_or_never(), Some(Ok(()))));
}

/// A group still open below a reached end keeps the outcome pending: it finishing settles
/// the end and wakes the wait, while an abort before then cuts the track off.
#[test]
#[cfg(feature = "async")]
fn closed_waits_for_open_groups_below_the_end() {
	use std::sync::atomic::{AtomicBool, Ordering};

	let mut producer = track_producer("test", Info::timed());
	let open = producer.append_next().unwrap();
	producer.finish_at(Position::group(1)).unwrap();
	let woken = Arc::new(AtomicBool::new(false));
	let waiter = kio::Waiter::new(futures::task::waker(Arc::new(FlagWake(woken.clone()))));
	assert!(producer.poll_closed(&waiter).is_pending(), "group 0 may still abort");
	open.finish().unwrap();
	assert!(woken.load(Ordering::SeqCst), "the group finishing wakes the wait");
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
		producer
			.create_empty(group::Info { start: key })
			.unwrap()
			.finish()
			.unwrap();
	}
	assert!(producer.poll_closed(&waiter).is_pending(), "held at the hole");
	elapse(&producer, ledger::GRACE);
	assert!(matches!(producer.poll_closed(&waiter), Poll::Ready(Ok(()))));

	let _long = producer.subscribe(Subscription::default().with_max(ledger::GRACE * 10));
	assert!(matches!(producer.poll_closed(&waiter), Poll::Ready(Ok(()))));
	producer.clone().abort(Error::Stream(StreamError::Cancel)).unwrap();
	assert!(matches!(producer.poll_closed(&waiter), Poll::Ready(Ok(()))));
}

/// A settled end is final: a late group below it and a later abort leave the outcome
/// `closed()` already saw.
#[test]
#[cfg(feature = "async")]
fn a_settled_end_survives_a_late_group_and_an_abort() {
	let waiter = kio::Waiter::noop();
	let mut producer = track_producer("test", Info::timed());
	let demand = producer.demand();
	producer
		.create_empty(group::Info { start: 5 })
		.unwrap()
		.finish()
		.unwrap();
	producer.finish_at(Position::group(6)).unwrap();
	assert!(matches!(producer.poll_closed(&waiter), Poll::Ready(Ok(()))));

	let _late = producer.create_empty(group::Info { start: 4 }).unwrap();
	assert!(matches!(producer.poll_closed(&waiter), Poll::Ready(Ok(()))));
	producer.clone().abort(Error::Stream(StreamError::Cancel)).unwrap();
	assert!(matches!(producer.poll_closed(&waiter), Poll::Ready(Ok(()))));
	assert!(matches!(demand.closed().now_or_never(), Some(Ok(()))));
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

/// An abort short of the end keeps the groups that finished for a reader that has not
/// pulled them yet: it gets them, then the abort. The open group nobody will finish
/// is gone, on both cursors.
#[test]
#[cfg(feature = "async")]
fn abort_keeps_finished_groups_for_a_slow_reader() {
	let producer = track_producer("test", Info::timed());
	let mut arrival = producer.subscribe(replay());
	let mut ordered = producer.subscribe(replay()).ordered();

	for key in 0..2 {
		producer
			.create_empty(group::Info { start: key })
			.unwrap()
			.finish()
			.unwrap();
	}
	let _open = producer.create_empty(group::Info { start: 2 }).unwrap();
	producer.abort(Error::Timeout).unwrap();

	assert_eq!(arrival.assert_group().start, 1);
	assert_eq!(arrival.assert_group().start, 0);
	let res = arrival.recv_group().now_or_never().expect("should not block");
	assert!(matches!(res, Err(Error::Timeout)), "expected the abort");

	assert_eq!(drain_ordered(&mut ordered), [0, 1]);
	let res = ordered
		.next_group()
		.now_or_never()
		.expect("should not block")
		.map(|item| item.map(|item| item.start));
	assert!(matches!(res, Err(Error::Timeout)), "expected the abort, got {res:?}");
}

/// The last producer dropping without a finish keeps the finished groups the same way.
#[test]
#[cfg(feature = "async")]
fn dropped_producer_keeps_finished_groups_for_a_slow_reader() {
	let producer = track_producer("test", Info::timed());
	let mut consumer = producer.subscribe(None);
	producer
		.create_empty(group::Info { start: 0 })
		.unwrap()
		.finish()
		.unwrap();
	drop(producer);

	assert_eq!(consumer.assert_group().start, 0);
	let res = consumer.recv_group().now_or_never().expect("should not block");
	assert!(matches!(res, Err(Error::Dropped)), "expected the drop");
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

/// An abort after every group below the declared end finished leaves the end standing.
#[test]
#[cfg(feature = "async")]
fn abort_after_the_end_settles_ends_clean() {
	let mut producer = track_producer("test", Info::timed());
	let mut consumer = producer.subscribe(replay());

	for key in 0..2 {
		let group = producer.create_empty(group::Info { start: key }).unwrap();
		group.finish().unwrap();
	}
	producer.finish_at(Position::group(2)).unwrap();
	assert_eq!(consumer.assert_group().start, 1);
	assert_eq!(consumer.assert_group().start, 0);

	producer.abort(Error::Timeout).unwrap();
	let res = consumer.recv_group().now_or_never().expect("should not block");
	assert!(matches!(res, Ok(None)));
}

/// The settled end stands on the ordered cursor even where it has nothing to read:
/// capped below the end, and with a gap below the cap. Parking is not an option on a
/// closed track (the channel would turn it into the abort), so these end clean.
#[test]
#[cfg(feature = "async")]
fn abort_after_the_end_settles_ends_clean_below_the_cap() {
	let mut producer = track_producer("test", Info::timed());
	let mut consumer = producer.subscribe(None).ordered();
	for key in 0..2 {
		producer
			.create_empty(group::Info { start: key })
			.unwrap()
			.finish()
			.unwrap();
	}
	producer.finish_at(Position::group(2)).unwrap();
	producer.abort(Error::Timeout).unwrap();

	consumer.set_range(..1);
	assert_eq!(drain_ordered(&mut consumer), [0]);
	let end = consumer
		.next_group()
		.now_or_never()
		.expect("should not block")
		.map(|item| item.map(|item| item.start));
	assert!(
		matches!(end, Ok(None)),
		"capped at the end: expected the clean end, got {end:?}"
	);

	let mut producer = track_producer("test", Info::timed());
	let mut consumer = producer.subscribe(None).ordered();
	for key in [0, 2] {
		producer
			.create_empty(group::Info { start: key })
			.unwrap()
			.finish()
			.unwrap();
	}
	producer.finish_at(Position::group(3)).unwrap();
	producer.abort(Error::Timeout).unwrap();

	consumer.set_range(..2);
	assert_eq!(drain_ordered(&mut consumer), [0]);
	let end = consumer
		.next_group()
		.now_or_never()
		.expect("should not block")
		.map(|item| item.map(|item| item.start));
	assert!(
		matches!(end, Ok(None)),
		"gap below the cap: expected the clean end, got {end:?}"
	);
}

#[test]
#[cfg(feature = "async")]
fn recv_group_finishes_without_waiting_for_gaps() {
	let producer = track_producer("test", Info::timed());
	producer
		.create_empty(group::Info { start: 1 })
		.unwrap()
		.finish()
		.unwrap();
	let producer = producer.finish().unwrap();

	let mut consumer = producer.subscribe(None);
	assert_eq!(consumer.assert_group().start, 1);

	let done = consumer
		.recv_group()
		.now_or_never()
		.expect("should not block")
		.expect("would have errored");
	assert!(done.is_none(), "track should finish without waiting for gaps");
}

/// A received copy, as a session's subscription feeds it, on a pinned wall clock.
#[cfg(feature = "async")]
fn received_producer(info: impl Into<Option<Info>>) -> Producer {
	let producer = track_producer("test", info);
	producer.received();
	elapse(&producer, Duration::ZERO);
	producer
}

/// A reader on a received copy that fails waits out a re-offer still held for its group,
/// then continues on it from its frame with nothing repeated or missed, even while another
/// duplicate waits on that re-offer. A released hold leaves the failure, as does a re-offer
/// starting past the reader's frame.
#[kio::test]
#[cfg(feature = "async")]
async fn a_failed_copy_continues_on_its_held_reoffer() {
	for case in ["reoffer", "released", "past"] {
		let producer = received_producer(Info::timed());
		let at = |millis| Timestamp::from_millis(millis).unwrap();
		let Ok(Received::Group(mut first)) = producer.create_group_at(group::Info { start: 3 }, 0, 0..0) else {
			panic!("the first copy opens");
		};
		first.write_frame(Frame::new(at(300), &b"a"[..])).unwrap();
		let mut reader = first.consume();
		assert_eq!(&reader.read_frame().await.unwrap().unwrap().payload[..], b"a", "{case}");

		let Ok(Received::Held(hold)) = producer.create_group_at(group::Info { start: 3 }, 0, 0..0) else {
			panic!("the re-offer waits on the copy still arriving");
		};
		let Ok(Received::Held(second)) = producer.create_group_at(group::Info { start: 3 }, 0, 0..0) else {
			panic!("a second duplicate waits too");
		};
		first.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
		let waiter = kio::Waiter::noop();
		assert!(
			reader.poll_read_frame(&waiter).is_pending(),
			"{case}: waits on the held re-offer"
		);

		if case == "released" {
			drop((hold, second));
			assert!(reader.read_frame().await.is_err(), "{case}");
			continue;
		}
		let start = if case == "past" { 2 } else { 0 };
		let Ok(Received::Group(mut again)) = producer.create_group_at(group::Info { start: 3 }, start, 0..0) else {
			panic!("the re-offer takes the group");
		};
		drop(hold);
		assert!(
			reader.poll_read_frame(&waiter).is_pending(),
			"{case}: the second still holds"
		);
		// The second duplicate now waits on the re-offer, which holds nobody reading the
		// failed copy.
		let Ok(Received::Held(third)) = producer.create_group_at(group::Info { start: 3 }, start, 0..0) else {
			panic!("the second duplicate waits on the re-offer still arriving");
		};
		drop(second);
		if case == "past" {
			assert!(reader.read_frame().await.is_err(), "{case}: frame 1 is in no copy");
			continue;
		}
		// Parked on frame 1, which the re-offer has yet to write.
		assert!(reader.poll_read_frame(&waiter).is_pending());
		again.write_frame(Frame::new(at(300), &b"a"[..])).unwrap();
		again.write_frame(Frame::new(at(301), &b"b"[..])).unwrap();
		assert_eq!(&reader.read_frame().await.unwrap().unwrap().payload[..], b"b");
		again.finish().unwrap();
		drop(third);
		assert!(reader.read_frame().await.unwrap().is_none());
	}
}

/// A header-only read, as a metadata Group Stream's, takes no payload, so a copy failing
/// partway through a frame it read the header of continues on a held re-offer from the next
/// frame, as a whole read would.
#[kio::test]
#[cfg(feature = "async")]
async fn a_header_read_continues_past_a_frame_its_copy_cut() {
	let producer = received_producer(Info::timed());
	let at = |millis| Timestamp::from_millis(millis).unwrap();
	let Ok(Received::Group(mut first)) = producer.create_group_at(group::Info { start: 3 }, 0, 0..0) else {
		panic!("the first copy opens");
	};
	first.write_frame(Frame::new(at(300), &b"a"[..])).unwrap();
	let mut reader = first.consume();
	let handle = first.handle();
	let mut open = first
		.create_frame(frame::Info {
			size: 4,
			timestamp: at(301),
		})
		.unwrap();
	open.write(&b"ab"[..]).unwrap();
	assert_eq!(
		kio::wait(|waiter| reader.poll_next_header(waiter))
			.await
			.unwrap()
			.unwrap()
			.info
			.size,
		1
	);
	assert_eq!(
		kio::wait(|waiter| reader.poll_next_header(waiter))
			.await
			.unwrap()
			.unwrap()
			.info
			.size,
		4
	);

	let Ok(Received::Held(hold)) = producer.create_group_at(group::Info { start: 3 }, 0, 0..0) else {
		panic!("the re-offer waits on the copy still arriving");
	};
	handle.abort(Error::Stream(StreamError::Cancel)).unwrap();
	drop(open);
	let Ok(Received::Group(mut reoffer)) = producer.create_group_at(group::Info { start: 3 }, 0, 0..0) else {
		panic!("the re-offer takes the group");
	};
	drop(hold);
	reoffer.write_frame(Frame::new(at(300), &b"a"[..])).unwrap();
	reoffer.write_frame(Frame::new(at(301), &b"abcd"[..])).unwrap();
	reoffer.write_frame(Frame::new(at(302), &b"c"[..])).unwrap();
	reoffer.finish().unwrap();
	assert_eq!(reader.next_frame().await.unwrap().unwrap().size, 1);
	assert!(reader.next_frame().await.unwrap().is_none());
}

/// A live copy whose frame disagrees with the content a fetched copy of its group holds is
/// refused, whole or streamed, and sets no bar for the group after it.
#[kio::test]
#[cfg(feature = "async")]
async fn a_conflicting_live_copy_sets_no_bar_for_the_next_group() {
	let at = |millis| Timestamp::from_millis(millis).unwrap();
	for streamed in [false, true] {
		let registry = stats::Registry::new(stats::Config::new());
		let scope = registry
			.tier(stats::Tier::default())
			.session(stats::SessionInfo::new(crate::Path::from_static("root")))
			.ingress(crate::Path::from_static("demo"));
		let producer = received_producer(Info::timed()).with_stats(scope);
		let mut fetched = producer
			.state
			.write()
			.ok()
			.unwrap()
			.insert_group_request(0, group::Bounds { start: 0, end: Some(1) }, None)
			.unwrap()
			.expect("a fresh group");
		fetched.write_frame(Frame::new(at(0), &b"key"[..])).unwrap();
		let _fetched = fetched.finish().unwrap();

		let Ok(Received::Group(mut live)) = producer.create_group_at(group::Info { start: 0 }, 0, 0..0) else {
			panic!("the live copy opens");
		};
		assert!(
			live.handle().content().is_some(),
			"it shares the fetched copy's content"
		);
		let conflict = frame::Info {
			size: 5,
			timestamp: at(90_000),
		};
		match streamed {
			false => {
				live.write_frame(Frame::new(conflict.timestamp, &b"other"[..]))
					.expect_err("frame 0 is `key`");
			}
			true => assert!(live.create_frame(conflict).is_err(), "frame 0 is `key`"),
		}
		let Ok(Received::Group(mut next)) = producer.create_group_at(group::Info { start: 1 }, 0, 0..0) else {
			panic!("the next group opens");
		};
		next.write_frame(Frame::new(at(40), &b"next"[..])).unwrap();
		let regressions = registry
			.snapshot()
			.traffic()
			.into_iter()
			.find(|(_, role, _)| *role == stats::Role::Subscriber)
			.map_or(0, |(_, _, traffic)| traffic.timestamp_regressions);
		assert_eq!(regressions, 0, "streamed: {streamed}");
	}
}

/// A failed copy's end follows its frame reads: it waits out a held re-offer rather than
/// report the failure, so a publisher watching it keeps the stream the re-offer continues.
#[kio::test]
#[cfg(feature = "async")]
async fn a_failed_copy_finishes_on_its_held_reoffer() {
	let producer = received_producer(Info::timed());
	let at = |millis| Timestamp::from_millis(millis).unwrap();
	let Ok(Received::Group(mut first)) = producer.create_group_at(group::Info { start: 3 }, 0, 0..0) else {
		panic!("the first copy opens");
	};
	first.write_frame(Frame::new(at(300), &b"a"[..])).unwrap();
	let mut reader = first.consume();
	assert_eq!(&reader.read_frame().await.unwrap().unwrap().payload[..], b"a");

	let Ok(Received::Held(hold)) = producer.create_group_at(group::Info { start: 3 }, 0, 0..0) else {
		panic!("the re-offer waits on the copy still arriving");
	};
	first.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
	let waiter = kio::Waiter::noop();
	assert!(reader.poll_finished(&waiter).is_pending(), "waits on the held re-offer");

	let Ok(Received::Group(mut again)) = producer.create_group_at(group::Info { start: 3 }, 0, 0..0) else {
		panic!("the re-offer takes the group");
	};
	drop(hold);
	again.write_frame(Frame::new(at(300), &b"a"[..])).unwrap();
	again.write_frame(Frame::new(at(301), &b"b"[..])).unwrap();
	assert!(reader.poll_finished(&waiter).is_pending(), "the re-offer is still open");
	again.finish().unwrap();
	assert_eq!(reader.finished().await.unwrap(), 1);
	assert_eq!(&reader.read_frame().await.unwrap().unwrap().payload[..], b"b");
}

/// A failed copy's end agrees with its frame reads when the reader still has frames it
/// prefetched from it: a re-offer starting past the reader's frame but not past those
/// continues it, and one starting past both does not.
#[kio::test]
#[cfg(feature = "async")]
async fn a_failed_copy_finishes_past_its_prefetched_frames() {
	for start in [2, 3] {
		let producer = received_producer(Info::timed());
		let at = |millis| Timestamp::from_millis(millis).unwrap();
		let Ok(Received::Group(mut first)) = producer.create_group_at(group::Info { start: 3 }, 0, 0..0) else {
			panic!("the first copy opens");
		};
		first.write_frame(Frame::new(at(300), &b"a"[..])).unwrap();
		first.write_frame(Frame::new(at(301), &b"b"[..])).unwrap();
		let mut reader = first.consume();
		// Takes frame 1 into its prefetch with frame 0.
		assert_eq!(&reader.read_frame().await.unwrap().unwrap().payload[..], b"a");

		let Ok(Received::Held(hold)) = producer.create_group_at(group::Info { start: 3 }, 0, 0..0) else {
			panic!("the re-offer waits on the copy still arriving");
		};
		first.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
		let waiter = kio::Waiter::noop();
		assert!(reader.poll_finished(&waiter).is_pending(), "{start}: waits on the hold");
		let Ok(Received::Group(mut again)) = producer.create_group_at(group::Info { start: 3 }, start, 0..0) else {
			panic!("the re-offer takes the group");
		};
		drop(hold);
		if start == 3 {
			assert!(reader.finished().await.is_err(), "frame 2 is in no copy");
			assert_eq!(&reader.read_frame().await.unwrap().unwrap().payload[..], b"b");
			assert!(reader.read_frame().await.is_err(), "nor can a read find it");
			continue;
		}
		again.write_frame(Frame::new(at(302), &b"c"[..])).unwrap();
		let res = reader.poll_finished(&waiter);
		assert!(res.is_pending(), "the re-offer is still open: {res:?}");
		// The end check keeps reading the re-offer, so a fetch would not abandon it.
		assert!(
			again.handle().poll_unwanted(&waiter).is_pending(),
			"the re-offer stays wanted"
		);
		again.finish().unwrap();
		// From where the reader stands, with frame 1 still to read.
		assert_eq!(reader.finished().await.unwrap(), 1);
		assert_eq!(&reader.read_frame().await.unwrap().unwrap().payload[..], b"b");
		assert_eq!(&reader.read_frame().await.unwrap().unwrap().payload[..], b"c");
		assert!(reader.read_frame().await.unwrap().is_none());
	}
}

/// A reader whose failed copy's end a re-offer answers past its prefetched frames reached
/// the group's end, so it no longer keeps the track wanted.
#[kio::test]
#[cfg(feature = "async")]
async fn a_failed_copy_finished_on_a_reoffer_releases_its_demand() {
	let producer = received_producer(Info::timed());
	let mut subscriber = producer.subscribe(None);
	let at = |millis| Timestamp::from_millis(millis).unwrap();
	let Ok(Received::Group(mut first)) = producer.create_group_at(group::Info { start: 3 }, 0, 0..0) else {
		panic!("the first copy opens");
	};
	first.write_frame(Frame::new(at(300), &b"a"[..])).unwrap();
	first.write_frame(Frame::new(at(301), &b"b"[..])).unwrap();
	let mut reader = subscriber.assert_group();
	drop(subscriber);
	// Takes frame 1 into its prefetch with frame 0.
	assert_eq!(&reader.read_frame().await.unwrap().unwrap().payload[..], b"a");

	let Ok(Received::Held(hold)) = producer.create_group_at(group::Info { start: 3 }, 0, 0..0) else {
		panic!("the re-offer waits on the copy still arriving");
	};
	first.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
	let Ok(Received::Group(mut again)) = producer.create_group_at(group::Info { start: 3 }, 2, 0..0) else {
		panic!("the re-offer takes the group");
	};
	drop(hold);
	again.write_frame(Frame::new(at(302), &b"c"[..])).unwrap();
	again.finish().unwrap();
	assert_eq!(producer.demand().wanted_start(), Some(0), "not read to its end yet");
	assert_eq!(reader.finished().await.unwrap(), 1);
	assert_eq!(producer.demand().wanted_start(), None, "the re-offer answered the end");
}

/// A capped reader continues on a copy cut short at the back no earlier than its cap, which
/// holds every frame it still reads.
#[kio::test]
#[cfg(feature = "async")]
async fn a_capped_reader_continues_on_a_copy_cut_at_its_cap() {
	let producer = received_producer(Info::timed());
	let at = |millis| Timestamp::from_millis(millis).unwrap();
	// Received from frame 1, so a fetch of the group's head can sit beside it.
	let Ok(Received::Group(mut first)) = producer.create_group_at(group::Info { start: 3 }, 1, 0..0) else {
		panic!("the first copy opens");
	};
	first.write_frame(Frame::new(at(301), &b"b"[..])).unwrap();
	let mut reader = first.consume().with_range(..3);
	assert_eq!(&reader.read_frame().await.unwrap().unwrap().payload[..], b"b");

	let mut head = producer
		.state
		.write()
		.ok()
		.unwrap()
		.insert_group_request(3, group::Bounds { start: 0, end: Some(3) }, None)
		.unwrap()
		.expect("a fresh group");
	for (millis, payload) in [(300, b"a"), (301, b"b"), (302, b"c")] {
		head.write_frame(Frame::new(at(millis), &payload[..])).unwrap();
	}
	head.finish().unwrap();
	first.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
	// An uncapped reader needs frames past the head, which no copy holds.
	assert!(reader.clone().with_end(None).read_frame().await.is_err());
	assert_eq!(&reader.read_frame().await.unwrap().unwrap().payload[..], b"c");
	assert!(reader.read_frame().await.unwrap().is_none());
}

/// A reader that raises its cap past a copy's cut before reaching it learns from its end
/// what its frame reads will: the frames past the cut are missing, whether the ones before
/// it are still in the copy or already prefetched.
#[kio::test]
#[cfg(feature = "async")]
async fn a_raised_cap_before_a_cut_ends_in_its_error() {
	let producer = received_producer(Info::timed());
	let at = |millis| Timestamp::from_millis(millis).unwrap();
	let mut head = producer
		.state
		.write()
		.ok()
		.unwrap()
		.insert_group_request(3, group::Bounds { start: 0, end: Some(3) }, None)
		.unwrap()
		.expect("a fresh group");
	let mut reader = head.consume().with_range(..3);
	for (millis, payload) in [(300, b"a"), (301, b"b"), (302, b"c")] {
		head.write_frame(Frame::new(at(millis), &payload[..])).unwrap();
	}
	head.finish().unwrap();
	// Takes frames 1 and 2 into its prefetch with frame 0.
	assert_eq!(&reader.read_frame().await.unwrap().unwrap().payload[..], b"a");
	let mut reader = reader.with_end(None);
	// A clone shares the cursor but not the prefetch, so frames 1 and 2 are the copy's.
	let mut unfetched = reader.clone();
	let res = unfetched.finished().await;
	assert!(res.is_err(), "frame 3 is in no copy: {res:?}");
	let res = reader.finished().await;
	assert!(res.is_err(), "nor past the prefetch: {res:?}");
	for payload in [b"b", b"c"] {
		assert_eq!(&reader.read_frame().await.unwrap().unwrap().payload[..], payload);
	}
	assert!(reader.read_frame().await.is_err(), "the reads agree");
}

/// A reader that skipped ahead of the frames its copy committed tore none of them, so it
/// continues on a held re-offer from where it skipped to.
#[kio::test]
#[cfg(feature = "async")]
async fn a_skipped_reader_continues_on_a_held_reoffer() {
	for chunked in [false, true] {
		let producer = received_producer(Info::timed());
		let at = |millis| Timestamp::from_millis(millis).unwrap();
		let Ok(Received::Group(mut first)) = producer.create_group_at(group::Info { start: 3 }, 0, 0..0) else {
			panic!("the first copy opens");
		};
		let mut reader = first.consume();
		if chunked {
			// Frame 0 streams to the reader while still being written, then commits.
			let mut frame = first
				.create_frame(frame::Info {
					size: 1,
					timestamp: at(300),
				})
				.unwrap();
			let mut part = reader.next_frame().await.unwrap().expect("frame 0 streams");
			frame.write(&b"a"[..]).unwrap();
			assert_eq!(&part.read_chunk().await.unwrap().unwrap()[..], b"a");
			first = frame.finish().unwrap();
		} else {
			first.write_frame(Frame::new(at(300), &b"a"[..])).unwrap();
			assert_eq!(&reader.read_frame().await.unwrap().unwrap().payload[..], b"a");
		}
		reader.skip_to(3);

		let Ok(Received::Held(hold)) = producer.create_group_at(group::Info { start: 3 }, 0, 0..0) else {
			panic!("the re-offer waits on the copy still arriving");
		};
		first.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
		let waiter = kio::Waiter::noop();
		assert!(
			reader.poll_read_frame(&waiter).is_pending(),
			"waits on the held re-offer"
		);
		let Ok(Received::Group(mut again)) = producer.create_group_at(group::Info { start: 3 }, 0, 0..0) else {
			panic!("the re-offer takes the group");
		};
		drop(hold);
		for (millis, payload) in [(300, b"a"), (301, b"b"), (302, b"c"), (303, b"d")] {
			again.write_frame(Frame::new(at(millis), &payload[..])).unwrap();
		}
		again.finish().unwrap();
		assert_eq!(
			&reader.read_frame().await.unwrap().unwrap().payload[..],
			b"d",
			"chunked: {chunked}"
		);
		assert!(reader.read_frame().await.unwrap().is_none());
	}
}

/// A reader waiting out a held re-offer is stalled, so its budget still gives up on it.
#[kio::test]
#[cfg(feature = "async")]
async fn waiting_on_a_held_reoffer_expires() {
	for finished in [false, true] {
		let producer = received_producer(Info::timed());
		let mut subscriber = producer.subscribe(Subscription::default().with_max(Duration::from_millis(500)));
		let at = |millis| Timestamp::from_millis(millis).unwrap();
		let Ok(Received::Group(mut first)) = producer.create_group_at(group::Info { start: 3 }, 0, 0..0) else {
			panic!("the first copy opens");
		};
		first.write_frame(Frame::new(at(0), &b"a"[..])).unwrap();
		let mut reader = subscriber.recv_group().await.unwrap().expect("group 3");
		assert_eq!(&reader.read_frame().await.unwrap().unwrap().payload[..], b"a");

		let Ok(Received::Held(_hold)) = producer.create_group_at(group::Info { start: 3 }, 0, 0..0) else {
			panic!("the re-offer waits on the copy still arriving");
		};
		first.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
		let waiter = kio::Waiter::noop();
		assert!(reader.poll_read_frame(&waiter).is_pending(), "{finished}");

		// Group 4 bounds group 3's reach at 1s, and group 5 puts the edge a second past it.
		let mut later = Vec::new();
		for (start, millis) in [(4, 1000), (5, 2000)] {
			let Ok(Received::Group(mut next)) = producer.create_group_at(group::Info { start }, 0, 0..0) else {
				panic!("group {start} opens");
			};
			next.write_frame(Frame::new(at(millis), &b"x"[..])).unwrap();
			later.push(next);
		}
		let res = match finished {
			true => reader.finished().await.map(|_| ()),
			false => reader.read_frame().await.map(|_| ()),
		};
		assert!(
			matches!(res, Err(Error::Stream(StreamError::Old))),
			"{finished}: {res:?}"
		);
	}
}

/// Create and finish group `key`, with one frame at `millis` on a timed track.
#[cfg(feature = "async")]
fn put(producer: &Producer, key: u64, millis: Option<u64>) {
	let mut group = producer.create_empty(group::Info { start: key }).unwrap();
	if let Some(millis) = millis {
		group
			.write_frame(Frame::new(Timestamp::from_millis(millis).unwrap(), &b"x"[..]))
			.unwrap();
	}
	group.finish().unwrap();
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
	let mut both = Subscription::default().with_ranges([
		Range::from(Start::Live {
			min: Some(Duration::ZERO),
			max: Some(budget),
		}),
		Range::from(Start::Live {
			min: Some(Duration::from_secs(1)),
			max: None,
		}),
	]);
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
		Range::from(Start::Live {
			min: Some(Duration::ZERO),
			max: Some(budget),
		}),
		Range {
			start: Start::Live {
				min: Some(Duration::from_secs(1)),
				max: None,
			},
			end: Some(2),
			..Default::default()
		},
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
	let woken = Arc::new(std::sync::atomic::AtomicBool::new(false));
	let waiter = kio::Waiter::new(futures::task::waker(Arc::new(FlagWake(woken))));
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

	let woken = Arc::new(std::sync::atomic::AtomicBool::new(false));
	let waiter = kio::Waiter::new(futures::task::waker(Arc::new(FlagWake(woken.clone()))));
	assert!(consumer.poll_next_group(&waiter).is_pending());
	elapse(&producer, budget - Duration::from_millis(1));
	assert!(!woken.load(Ordering::SeqCst), "woken before the budget");
	assert!(consumer.poll_next_group(&waiter).is_pending());
	elapse(&producer, Duration::from_millis(1));
	assert!(woken.load(Ordering::SeqCst), "the budget never woke the reader");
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
	later
		.write_frame(Frame::new(Timestamp::from_millis(7000).unwrap(), &b"start"[..]))
		.unwrap();
	let woken = Arc::new(std::sync::atomic::AtomicBool::new(false));
	let waiter = kio::Waiter::new(futures::task::waker(Arc::new(FlagWake(woken.clone()))));
	assert!(consumer.poll_next_group(&waiter).is_pending(), "group 6 is still owed");
	woken.store(false, Ordering::SeqCst);
	later
		.write_frame(Frame::new(Timestamp::from_millis(8999).unwrap(), &b"within"[..]))
		.unwrap();
	assert!(consumer.poll_next_group(&waiter).is_pending());
	woken.store(false, Ordering::SeqCst);
	later
		.write_frame(Frame::new(Timestamp::from_millis(9000).unwrap(), &b"deadline"[..]))
		.unwrap();
	assert!(woken.load(Ordering::SeqCst), "the deadline never woke the reader");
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
	edge.write_frame(Frame::new(Timestamp::from_millis(4000).unwrap(), &b"edge"[..]))
		.unwrap();

	let woken = Arc::new(std::sync::atomic::AtomicBool::new(false));
	let waiter = kio::Waiter::new(futures::task::waker(Arc::new(FlagWake(woken.clone()))));
	assert!(consumer.poll_next_group(&waiter).is_pending(), "group 1 is still owed");
	// Group 1 reaches only to group 2's start, a full budget behind the edge.
	put(&producer, 2, Some(2000));
	assert!(woken.load(Ordering::SeqCst), "the lower successor went unjudged");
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
	group
		.write_frame(Frame::new(Timestamp::from_millis(0).unwrap(), b"a".as_slice()))
		.unwrap();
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

	let woken = Arc::new(std::sync::atomic::AtomicBool::new(false));
	let waiter = kio::Waiter::new(futures::task::waker(Arc::new(FlagWake(woken.clone()))));
	assert!(consumer.poll_next_group(&waiter).is_pending(), "group 1 is still owed");
	elapse(&producer, Duration::from_millis(9));
	assert!(!woken.load(Ordering::SeqCst), "woken before the gap folds");
	elapse(&producer, Duration::from_millis(1));
	assert!(woken.load(Ordering::SeqCst), "the fold never woke the reader");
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
	assert!(!producer.state.read().lookup.contains_key(&5), "the slot was reclaimed");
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

	// Fill misses above the newest group widen `dropped_span`, but the keys between them the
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

/// A skip leaves a drop still waiting for the groups below it: every drop is final, and the
/// wire carries no skip over one.
#[test]
#[cfg(feature = "async")]
fn a_skip_leaves_a_buffered_gap() {
	let producer = received_producer(None);
	let mut ordered = producer.subscribe(Subscription::default().with_max(None)).ordered();
	put(&producer, 0, None);
	put(&producer, 2, None);
	producer.drop_groups(4..8);
	assert_eq!(items(&mut ordered), ["group 0", "pending"]);
	producer.skip_groups(5..7);
	producer.drop_groups(1..2);
	assert_eq!(items(&mut ordered), ["gap 1..2 (not found)", "group 2", "pending"]);
	put(&producer, 3, None);
	assert_eq!(items(&mut ordered), ["group 3", "gap 4..8 (not found)", "pending"]);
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
	let producer = track_producer("test", Info::timed());
	elapse(&producer, Duration::ZERO);
	let mut group = producer.create_empty(group::Info { start: 0 }).unwrap();
	group.write_frame(Frame::new(Timestamp::ZERO, &b"x"[..])).unwrap();
	group.finish_at(10).unwrap();
	elapse(&producer, Duration::from_millis(100));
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

/// What a range excludes from a gap that is partly covered stays a gap, so a range that
/// widens again over it reports it.
#[test]
#[cfg(feature = "async")]
fn a_gap_a_range_clips_keeps_what_the_range_excluded() {
	let producer = received_producer(None);
	let mut ordered = producer.subscribe(Subscription::default().with_max(None)).ordered();
	put(&producer, 2, None);
	producer.drop_groups(0..2);
	producer.drop_groups(3..6);
	let first = ordered.next_item().now_or_never().expect("ready").unwrap().unwrap();
	assert!(matches!(first, Item::Gap { range, .. } if range == (0..2)));
	ordered.set_range(4..5);
	assert_eq!(items(&mut ordered), ["gap 4..5 (not found)", "pending"]);
	ordered.set_range(..);
	assert_eq!(
		items(&mut ordered),
		["gap 3..4 (not found)", "gap 5..6 (not found)", "pending"]
	);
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

/// A drop found while a higher gap waits goes out first, in key order, rather than staying
/// hidden behind it.
#[test]
#[cfg(feature = "async")]
fn a_lower_drop_found_late_goes_before_a_buffered_gap() {
	let producer = received_producer(None);
	let mut ordered = producer.subscribe(Subscription::default().with_max(None)).ordered();
	put(&producer, 0, None);
	put(&producer, 2, None);
	producer.drop_groups(4..5);
	assert_eq!(items(&mut ordered), ["group 0", "pending"]);
	producer.drop_groups(1..2);
	assert_eq!(items(&mut ordered), ["gap 1..2 (not found)", "group 2", "pending"]);
	put(&producer, 3, None);
	assert_eq!(items(&mut ordered), ["group 3", "gap 4..5 (not found)", "pending"]);
}

/// A range narrowed after a gap went out ahead of a group read keeps that group back,
/// handing it out again once the range widens, and clips the gaps still waiting.
#[test]
#[cfg(feature = "async")]
fn a_range_moved_after_a_gap_applies_to_what_is_buffered() {
	let producer = track_producer("test", None);
	let mut ordered = producer.subscribe(replay()).ordered();
	put(&producer, 2, None);
	producer.drop_groups(0..2);
	producer.drop_groups(3..6);
	let first = ordered.next_item().now_or_never().expect("ready").unwrap().unwrap();
	assert!(matches!(first, Item::Gap { range, .. } if range == (0..2)));
	ordered.set_range(..2);
	assert_eq!(
		items(&mut ordered),
		["pending"],
		"capped below the held group, which waits for the range"
	);
	ordered.set_range(..4);
	assert_eq!(
		items(&mut ordered),
		["group 2", "gap 3..4 (not found)", "pending"],
		"the held group returns, and the gap above is clipped to the range"
	);

	let producer = track_producer("test", None);
	let mut ordered = producer.subscribe(replay()).ordered();
	put(&producer, 2, None);
	put(&producer, 3, None);
	producer.drop_groups(0..2);
	let first = ordered.next_item().now_or_never().expect("ready").unwrap().unwrap();
	assert!(matches!(first, Item::Gap { range, .. } if range == (0..2)));
	ordered.set_range(3..);
	assert_eq!(
		items(&mut ordered),
		["group 3", "pending"],
		"a floor raised over the held group passes it"
	);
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

/// A gap a moved range only partly covers returns that part, and the rest stays for the
/// range to widen over.
#[test]
#[cfg(feature = "async")]
fn a_moved_range_returns_a_buffered_gap_by_the_part_it_covers() {
	let producer = track_producer("test", None);
	let mut ordered = producer.subscribe(replay()).ordered();
	put(&producer, 2, None);
	producer.drop_groups(0..2);
	producer.drop_groups(3..6);
	let first = ordered.next_item().now_or_never().expect("ready").unwrap().unwrap();
	assert!(matches!(first, Item::Gap { range, .. } if range == (0..2)));
	ordered.set_range(..4);
	assert_eq!(
		items(&mut ordered),
		["group 2", "gap 3..4 (not found)", "pending"],
		"capped inside the gap"
	);
	ordered.set_range(..);
	assert_eq!(
		items(&mut ordered),
		["gap 4..6 (not found)", "pending"],
		"widening returns the rest"
	);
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
#[cfg(feature = "async")]
fn next_group_skips_late_arrivals() {
	let producer = track_producer("test", Info::timed());
	let mut consumer = producer.subscribe(within(Duration::ZERO, None)).ordered();

	// Seq 5 arrives first.
	producer
		.create_empty(group::Info { start: 5 })
		.unwrap()
		.finish()
		.unwrap();
	let group = consumer
		.next_group()
		.now_or_never()
		.expect("should not block")
		.expect("would have errored")
		.expect("track should not be closed");
	assert_eq!(group.start, 5);

	// Seq 3 arrives late, skipped because 3 <= 5.
	producer
		.create_empty(group::Info { start: 3 })
		.unwrap()
		.finish()
		.unwrap();
	// Seq 4 arrives late and is also skipped.
	producer
		.create_empty(group::Info { start: 4 })
		.unwrap()
		.finish()
		.unwrap();
	// Seq 7 arrives and is returned, after the groups it passed are reported.
	producer
		.create_empty(group::Info { start: 7 })
		.unwrap()
		.finish()
		.unwrap();

	assert_eq!(items(&mut consumer), ["gap 3..5 (old)", "group 7", "pending"]);
}

#[test]
#[cfg(feature = "async")]
fn next_group_returns_arrivals_in_order() {
	let producer = track_producer("test", Info::timed());
	let mut consumer = producer.subscribe(replay()).ordered();
	// The keys around them were never produced.
	producer.skip_groups(0..3);
	producer.skip_groups(4..5);

	// Seq 3 arrives first, then seq 5. Both should be returned in key order.
	producer
		.create_empty(group::Info { start: 3 })
		.unwrap()
		.finish()
		.unwrap();
	producer
		.create_empty(group::Info { start: 5 })
		.unwrap()
		.finish()
		.unwrap();

	let group = consumer
		.next_group()
		.now_or_never()
		.expect("should not block")
		.expect("would have errored")
		.expect("track should not be closed");
	assert_eq!(group.start, 3);

	let group = consumer
		.next_group()
		.now_or_never()
		.expect("should not block")
		.expect("would have errored")
		.expect("track should not be closed");
	assert_eq!(group.start, 5);
}

/// The key a peek reserves, without taking it.
fn peek(subscriber: &mut Subscriber, ordered: bool) -> Poll<Option<u64>> {
	subscriber
		.poll_peek_group(ordered, Pick::Next, &kio::Waiter::noop())
		.map(|res| res.unwrap().map(|reserved| reserved.key()))
}

#[test]
fn skipping_another_copys_groups_preserves_arrival_bounds_and_the_last_key() {
	let producer = track_producer("test", Info::timed());
	let mut subscriber = producer.subscribe(replay());
	for key in [u64::MAX - 2, u64::MAX - 1] {
		producer
			.create_empty(group::Info { start: key })
			.unwrap()
			.finish()
			.unwrap();
	}
	let _finished = producer.finish().unwrap();
	assert_eq!(peek(&mut subscriber, true), Poll::Ready(Some(u64::MAX - 2)));
	subscriber.skip_ordered(u64::MAX - 1);
	assert_eq!(peek(&mut subscriber, true), Poll::Ready(Some(u64::MAX - 1)));
	subscriber.skip_ordered(u64::MAX);
	subscriber.skip_ordered(0);
	assert_eq!(peek(&mut subscriber, true), Poll::Ready(None));
	assert_eq!(subscriber.record().delivered.runs(), 0, "skips are not deliveries");
	assert_eq!(subscriber.take_stale().groups, 0, "duplicates are not stale skips");
	let Inner::Plain(cursor) = &subscriber.inner else {
		unreachable!()
	};
	assert_eq!(cursor.min_key, 0);
	assert_eq!(cursor.end_key, None);
	assert_eq!(cursor.index, 0);
	// Both still held, the newer first.
	assert_eq!(peek(&mut subscriber, false), Poll::Ready(Some(u64::MAX - 1)));
}

#[test]
fn an_ordered_skip_counts_only_convictions_not_delivered_elsewhere() {
	let mut producer = track_producer("test", Info::timed());
	for second in 0..4 {
		append_at(&mut producer, second * 1000);
	}
	let mut subscriber = producer.subscribe(within(Duration::ZERO, None));
	let Poll::Ready(Ok(Some(reserved))) = subscriber.poll_peek_group(true, Pick::Next, &kio::Waiter::noop()) else {
		panic!("group 3 is servable");
	};
	assert_eq!(reserved.key(), 3);
	subscriber.skip_ordered(2);
	assert_eq!(subscriber.take(reserved).unwrap().start, 3);
	assert_eq!(subscriber.take_stale().groups, 1, "only group 2 was skipped for age");
	assert_eq!(subscriber.take_stale().groups, 0, "counted once");
}

/// A peek moves no cursor, so the bounds in force at the next read decide it.
#[test]
fn changed_bounds_after_a_peek_decide_the_next_read() {
	for ordered in [false, true] {
		for raise_floor in [false, true] {
			let producer = track_producer("test", Info::timed());
			let mut subscriber = producer.subscribe(replay().ordered(Order::Ascending));
			producer.skip_groups(0..1);
			for key in [1, 2] {
				producer
					.create_empty(group::Info { start: key })
					.unwrap()
					.finish()
					.unwrap();
			}
			let waiter = kio::Waiter::noop();
			assert_eq!(peek(&mut subscriber, ordered), Poll::Ready(Some(1)));
			if raise_floor {
				subscriber.set_range(2..);
				let Poll::Ready(Ok(Some(group))) = subscriber.poll_group(ordered, &waiter) else {
					panic!("group 2 is inside the new floor");
				};
				assert_eq!(group.start, 2);
			} else {
				subscriber.set_range(..0);
				assert!(subscriber.poll_group(ordered, &waiter).is_pending());
				subscriber.set_range(..);
				let Poll::Ready(Ok(Some(group))) = subscriber.poll_group(ordered, &waiter) else {
					panic!("group 1 was parked, not consumed");
				};
				assert_eq!(group.start, 1);
			}
		}
	}
}

#[test]
fn taking_a_peeked_group_does_not_substitute_after_eviction() {
	for ordered in [false, true] {
		let producer = track_producer("test", Info::timed());
		let mut subscriber = producer.subscribe(replay().ordered(Order::Ascending));
		producer.skip_groups(0..1);
		producer.skip_groups(2..3);
		for key in [1, 3] {
			producer
				.create_empty(group::Info { start: key })
				.unwrap()
				.finish()
				.unwrap();
		}
		let Poll::Ready(Ok(Some(reserved))) = subscriber.poll_peek_group(ordered, Pick::Next, &kio::Waiter::noop())
		else {
			panic!("group 1 is servable");
		};
		evict(&producer, 1);
		assert_eq!(
			subscriber.take(reserved).unwrap().start,
			1,
			"ordered={ordered}: eviction must not substitute group 3"
		);
	}
}

/// A group a widening re-offers stays owed while it is only peeked.
#[test]
fn peeking_keeps_a_re_offered_group_owed() {
	let producer = track_producer("test", Info::timed());
	let mut subscriber = producer.subscribe(replay().ordered(Order::Ascending));
	subscriber.set_range(..0);
	for key in [1, 2] {
		producer
			.create_empty(group::Info { start: key })
			.unwrap()
			.finish()
			.unwrap();
	}
	let waiter = kio::Waiter::noop();
	assert!(subscriber.poll_group(false, &waiter).is_pending());
	subscriber.set_range(..);
	for _ in 0..2 {
		assert_eq!(peek(&mut subscriber, false), Poll::Ready(Some(1)));
	}
	let mut read = Vec::new();
	while let Poll::Ready(Ok(Some(group))) = subscriber.poll_group(false, &waiter) {
		read.push(group.start);
	}
	assert_eq!(read, [1, 2]);
}

#[test]
fn peeking_keeps_each_orders_cursor_and_rechecks_bounds() {
	for ordered in [false, true] {
		let producer = track_producer("test", Info::timed());
		let mut subscriber = producer.subscribe(replay());
		producer.skip_groups(0..1);
		for key in [2, 1] {
			producer
				.create_empty(group::Info { start: key })
				.unwrap()
				.finish()
				.unwrap();
		}
		let waiter = kio::Waiter::noop();
		let first = if ordered { 1 } else { 2 };
		for _ in 0..2 {
			assert_eq!(peek(&mut subscriber, ordered), Poll::Ready(Some(first)));
		}
		let Poll::Ready(Ok(Some(group))) = subscriber.poll_group(ordered, &waiter) else {
			panic!("the peeked group is still available");
		};
		assert_eq!(group.start, first);
		let second = if ordered { 2 } else { 1 };
		subscriber.set_range(..0);
		assert!(subscriber.poll_peek_group(ordered, Pick::Next, &waiter).is_pending());
		subscriber.set_range(..);
		assert_eq!(peek(&mut subscriber, ordered), Poll::Ready(Some(second)));
	}
}

/// The ordered cursor reads in key order and the arrival cursor in the subscription's
/// Group Order, each from what it holds, whichever group arrived first.
#[test]
#[cfg(feature = "async")]
fn ordered_and_arrival_cursors_are_independent() {
	for (order, first) in [(Order::Descending, 5), (Order::Ascending, 3)] {
		for arrivals in [[5, 3], [3, 5]] {
			let producer = track_producer("test", Info::timed());
			let mut ordered = producer.subscribe(replay().ordered(order)).ordered();
			let mut arrival = producer.subscribe(replay().ordered(order));
			producer.skip_groups(0..3);
			producer.skip_groups(4..5);
			for key in arrivals {
				producer
					.create_empty(group::Info { start: key })
					.unwrap()
					.finish()
					.unwrap();
			}

			let group = ordered
				.next_group()
				.now_or_never()
				.expect("should not block")
				.expect("would have errored")
				.expect("track should not be closed");
			assert_eq!(group.start, 3, "{order:?} {arrivals:?}");
			assert_eq!(arrival.assert_group().start, first, "{order:?} {arrivals:?}");
		}
	}
}

#[test]
#[cfg(feature = "async")]
fn end_at_caps_next_group() {
	let producer = track_producer("test", Info::timed());
	let mut consumer = producer.subscribe(replay()).ordered();

	for s in 0..6 {
		producer
			.create_empty(group::Info { start: s })
			.unwrap()
			.finish()
			.unwrap();
	}

	consumer.set_range(..3);

	// Groups 0, 1, 2 are within the cap.
	assert_eq!(consumer.next_group().now_or_never().unwrap().unwrap().unwrap().start, 0);
	assert_eq!(consumer.next_group().now_or_never().unwrap().unwrap().unwrap().start, 1);
	assert_eq!(consumer.next_group().now_or_never().unwrap().unwrap().unwrap().start, 2);

	// Group 3 is beyond the cap: next_group parks even though cached groups exist.
	assert!(
		consumer.next_group().now_or_never().is_none(),
		"capped consumer must block instead of returning out-of-range groups"
	);
}

#[test]
#[cfg(feature = "async")]
fn end_at_release_drains_cached_groups() {
	let producer = track_producer("test", Info::timed());
	let mut consumer = producer.subscribe(replay()).ordered();

	for s in 0..6 {
		producer
			.create_empty(group::Info { start: s })
			.unwrap()
			.finish()
			.unwrap();
	}

	consumer.set_range(..2);
	assert_eq!(consumer.next_group().now_or_never().unwrap().unwrap().unwrap().start, 0);
	assert_eq!(consumer.next_group().now_or_never().unwrap().unwrap().unwrap().start, 1);
	assert!(consumer.next_group().now_or_never().is_none(), "capped at 2");

	// Raise the cap; previously-blocked cached groups become available again.
	consumer.set_range(..5);
	assert_eq!(consumer.next_group().now_or_never().unwrap().unwrap().unwrap().start, 2);
	assert_eq!(consumer.next_group().now_or_never().unwrap().unwrap().unwrap().start, 3);
	assert_eq!(consumer.next_group().now_or_never().unwrap().unwrap().unwrap().start, 4);
	assert!(consumer.next_group().now_or_never().is_none(), "capped at 5");

	// Remove the cap; everything remaining flows.
	consumer.set_range(..);
	assert_eq!(consumer.next_group().now_or_never().unwrap().unwrap().unwrap().start, 5);
	assert!(consumer.next_group().now_or_never().is_none(), "no more groups");
}

#[test]
#[cfg(feature = "async")]
fn end_at_lower_than_cursor_parks_consumer() {
	let producer = track_producer("test", Info::timed());
	let mut consumer = producer.subscribe(replay()).ordered();

	for s in 0..3 {
		producer
			.create_empty(group::Info { start: s })
			.unwrap()
			.finish()
			.unwrap();
	}

	// Drain everything with no cap.
	assert_eq!(consumer.next_group().now_or_never().unwrap().unwrap().unwrap().start, 0);
	assert_eq!(consumer.next_group().now_or_never().unwrap().unwrap().unwrap().start, 1);
	assert_eq!(consumer.next_group().now_or_never().unwrap().unwrap().unwrap().start, 2);

	// Lower the cap below the cursor. New groups beyond the cap are blocked.
	consumer.set_range(..2);
	producer
		.create_empty(group::Info { start: 3 })
		.unwrap()
		.finish()
		.unwrap();
	producer
		.create_empty(group::Info { start: 4 })
		.unwrap()
		.finish()
		.unwrap();
	assert!(
		consumer.next_group().now_or_never().is_none(),
		"cap is below cursor; nothing returnable until cap rises"
	);

	// Restoring the cap to no-limit (or any value >= cursor) releases them.
	consumer.set_range(..);
	assert_eq!(consumer.next_group().now_or_never().unwrap().unwrap().unwrap().start, 3);
	assert_eq!(consumer.next_group().now_or_never().unwrap().unwrap().unwrap().start, 4);
}

#[test]
#[cfg(feature = "async")]
fn end_at_toggling_around_late_arrivals() {
	let producer = track_producer("test", Info::timed());
	let mut consumer = producer.subscribe(replay()).ordered();

	consumer.set_range(..6);
	producer.skip_groups(0..2);
	producer.skip_groups(6..8);

	// Out-of-order arrivals all within the cap.
	producer
		.create_empty(group::Info { start: 2 })
		.unwrap()
		.finish()
		.unwrap();
	producer
		.create_empty(group::Info { start: 5 })
		.unwrap()
		.finish()
		.unwrap();
	producer
		.create_empty(group::Info { start: 3 })
		.unwrap()
		.finish()
		.unwrap();
	// One beyond the cap; should be held even though it arrived in the middle.
	producer
		.create_empty(group::Info { start: 8 })
		.unwrap()
		.finish()
		.unwrap();
	producer
		.create_empty(group::Info { start: 4 })
		.unwrap()
		.finish()
		.unwrap();

	// next_group walks in key order through everything <= cap.
	assert_eq!(consumer.next_group().now_or_never().unwrap().unwrap().unwrap().start, 2);
	assert_eq!(consumer.next_group().now_or_never().unwrap().unwrap().unwrap().start, 3);
	assert_eq!(consumer.next_group().now_or_never().unwrap().unwrap().unwrap().start, 4);
	assert_eq!(consumer.next_group().now_or_never().unwrap().unwrap().unwrap().start, 5);
	// Now blocked: 8 is still beyond the cap.
	assert!(consumer.next_group().now_or_never().is_none());

	// Raise the cap; cached seq 8 is finally served.
	consumer.set_range(..11);
	assert_eq!(consumer.next_group().now_or_never().unwrap().unwrap().unwrap().start, 8);
}

/// `recv_group` (arrival order) honors the `end_at` cap like `next_group`: a group
/// beyond it is passed, holding nothing, and a raised cap finds it in the cache again.
/// Once the track finishes, a capped reader ends with what it could read.
#[test]
#[cfg(feature = "async")]
fn end_at_caps_recv_group() {
	let producer = track_producer("test", Info::timed());
	let mut consumer = producer.subscribe(replay());

	for s in 0..3 {
		producer
			.create_empty(group::Info { start: s })
			.unwrap()
			.finish()
			.unwrap();
	}

	consumer.set_range(..2);
	assert_eq!(consumer.recv_group().now_or_never().unwrap().unwrap().unwrap().start, 1);
	assert_eq!(consumer.recv_group().now_or_never().unwrap().unwrap().unwrap().start, 0);
	assert!(consumer.recv_group().now_or_never().is_none(), "capped at 2");

	consumer.set_range(..);
	assert_eq!(consumer.recv_group().now_or_never().unwrap().unwrap().unwrap().start, 2);

	consumer.set_range(..3);
	let _open = producer.create_empty(group::Info { start: 3 }).unwrap();
	assert!(consumer.recv_group().now_or_never().is_none(), "capped at 3");
	let _producer = producer.finish().unwrap();
	assert!(
		matches!(consumer.recv_group().now_or_never(), Some(Ok(None))),
		"a finished track ends a capped reader"
	);
}

/// A group beyond the cap must not block in-range groups that arrive behind
/// it: a relay can ingest a burst micro-reordered (newest first).
#[test]
#[cfg(feature = "async")]
fn recv_group_serves_arrivals_behind_the_cap() {
	let producer = track_producer("test", Info::timed());
	let mut consumer = producer.subscribe(replay());

	consumer.set_range(..2);

	// Reordered burst: the beyond-cap group arrives first.
	producer
		.create_empty(group::Info { start: 2 })
		.unwrap()
		.finish()
		.unwrap();
	producer
		.create_empty(group::Info { start: 0 })
		.unwrap()
		.finish()
		.unwrap();
	producer
		.create_empty(group::Info { start: 1 })
		.unwrap()
		.finish()
		.unwrap();

	assert_eq!(consumer.recv_group().now_or_never().unwrap().unwrap().unwrap().start, 1);
	assert_eq!(consumer.recv_group().now_or_never().unwrap().unwrap().unwrap().start, 0);
	assert!(consumer.recv_group().now_or_never().is_none(), "capped at 2");

	consumer.set_range(..3);
	assert_eq!(consumer.recv_group().now_or_never().unwrap().unwrap().unwrap().start, 2);
}

#[kio::test]
#[cfg(feature = "async")]
async fn group_ranges_preserve_the_floor_when_the_cap_changes() {
	let producer = track_producer("test", Info::timed());
	let mut consumer = producer.subscribe(None);
	consumer.set_range(2..=2);
	producer
		.create_empty(group::Info { start: 2 })
		.unwrap()
		.finish()
		.unwrap();
	assert_eq!(consumer.recv_group().await.unwrap().unwrap().start, 2);
	consumer.set_range(..4);
	producer
		.create_empty(group::Info { start: 1 })
		.unwrap()
		.finish()
		.unwrap();
	producer
		.create_empty(group::Info { start: 3 })
		.unwrap()
		.finish()
		.unwrap();
	assert_eq!(consumer.recv_group().await.unwrap().unwrap().start, 3);
	consumer.set_range(0..=4);
	producer
		.create_empty(group::Info { start: 0 })
		.unwrap()
		.finish()
		.unwrap();
	producer
		.create_empty(group::Info { start: 4 })
		.unwrap()
		.finish()
		.unwrap();
	assert_eq!(consumer.recv_group().await.unwrap().unwrap().start, 4);
}

/// A raised `start_at` drops parked groups it overtook instead of re-offering
/// them once the cap rises.
#[test]
#[cfg(feature = "async")]
fn a_raised_floor_drops_parked_recv_groups() {
	let producer = track_producer("test", Info::timed());
	let mut consumer = producer.subscribe(None);

	consumer.set_range(..1);
	producer
		.create_empty(group::Info { start: 1 })
		.unwrap()
		.finish()
		.unwrap();
	assert!(
		consumer.recv_group().now_or_never().is_none(),
		"group 1 parked at the cap"
	);

	consumer.set_range(2..);
	producer
		.create_empty(group::Info { start: 2 })
		.unwrap()
		.finish()
		.unwrap();
	assert_eq!(
		consumer.recv_group().now_or_never().unwrap().unwrap().unwrap().start,
		2,
		"the overtaken parked group is dropped, not re-offered"
	);
}

/// A parked group the producer aborts (eviction/expiry) is dropped: it is
/// neither delivered once the cap rises nor allowed to hold the stream open
/// after the track finishes. This is what bounds parking by the cache policy.
#[test]
#[cfg(feature = "async")]
fn evicted_parked_recv_groups_are_dropped() {
	let producer = track_producer("test", Info::timed());
	let mut consumer = producer.subscribe(None);

	producer
		.create_empty(group::Info { start: 0 })
		.unwrap()
		.finish()
		.unwrap();
	assert_eq!(consumer.recv_group().now_or_never().unwrap().unwrap().unwrap().start, 0);

	consumer.set_range(..1);
	let straggler = producer.create_empty(group::Info { start: 1 }).unwrap();
	assert!(
		consumer.recv_group().now_or_never().is_none(),
		"group 1 parked at the cap"
	);

	// The cache evicts the parked group (abort-as-tombstone), then the track ends.
	straggler.handle().abort(Error::Stream(StreamError::Old)).unwrap();
	let _producer = producer.finish().unwrap();

	consumer.set_range(..);
	assert!(
		matches!(consumer.recv_group().now_or_never(), Some(Ok(None))),
		"a dead parked group must not be delivered or hold the stream open"
	);
}

/// An exclusive cap at 0 is the empty range: no group is delivered, even group 0.
#[test]
#[cfg(feature = "async")]
fn end_at_zero_is_the_empty_range() {
	let producer = track_producer("test", Info::timed());
	let mut consumer = producer.subscribe(replay());
	producer
		.create_empty(group::Info { start: 0 })
		.unwrap()
		.finish()
		.unwrap();
	producer
		.create_empty(group::Info { start: 1 })
		.unwrap()
		.finish()
		.unwrap();

	consumer.set_range(..0);
	assert!(
		consumer.recv_group().now_or_never().is_none(),
		"empty cap delivers nothing"
	);

	consumer.set_range(..1);
	assert_eq!(consumer.recv_group().now_or_never().unwrap().unwrap().unwrap().start, 0);
	assert!(consumer.recv_group().now_or_never().is_none(), "group 1 stays parked");
}

/// A requested empty range plus a local empty cap still parks while another
/// subscriber keeps aggregate demand unbounded.
#[test]
#[cfg(feature = "async")]
fn empty_local_cap_holds_while_another_subscriber_requests_everything() {
	let producer = track_producer("test", Info::timed());
	let mut everything = producer.subscribe(replay());
	let mut empty = producer.subscribe(replay().ordered(Order::Ascending));
	empty.set_range((Bound::Unbounded, Bound::Excluded(0)));

	for s in 0..3 {
		producer
			.create_empty(group::Info { start: s })
			.unwrap()
			.finish()
			.unwrap();
	}

	assert_eq!(
		everything.recv_group().now_or_never().unwrap().unwrap().unwrap().start,
		2
	);
	assert!(
		empty.recv_group().now_or_never().is_none(),
		"local empty cap must not ride the unbounded aggregate"
	);

	empty.set_range(..2);
	assert_eq!(empty.recv_group().now_or_never().unwrap().unwrap().unwrap().start, 0);
	assert_eq!(empty.recv_group().now_or_never().unwrap().unwrap().unwrap().start, 1);
	assert!(empty.recv_group().now_or_never().is_none(), "still capped at 2");

	empty.set_range(..);
	assert_eq!(empty.recv_group().now_or_never().unwrap().unwrap().unwrap().start, 2);
}

/// A frame-limited exclusive end includes the last group and stops before that frame.
#[test]
#[cfg(feature = "async")]
fn end_at_frame_limited_last_group() {
	let producer = track_producer("test", Info::timed());
	let mut consumer = producer.subscribe(replay()).ordered();
	let end = Position::new(1, 2);
	consumer.set_range((Bound::Unbounded, Bound::Included(end.group)));

	for s in 0..3u64 {
		let mut group = producer.create_empty(group::Info { start: s }).unwrap();
		for i in 0..3u8 {
			group.write_frame(Frame::new(group.key_time(), vec![i])).unwrap();
		}
		group.finish().unwrap();
	}

	assert_eq!(consumer.next_group().now_or_never().unwrap().unwrap().unwrap().start, 0);
	let mut last = consumer.next_group().now_or_never().unwrap().unwrap().unwrap();
	assert_eq!(last.start, 1);
	last = last.with_range(..end.frame);
	assert_eq!(
		last.read_frame().now_or_never().unwrap().unwrap().unwrap().payload[0],
		0
	);
	assert_eq!(
		last.read_frame().now_or_never().unwrap().unwrap().unwrap().payload[0],
		1
	);
	assert!(
		last.read_frame().now_or_never().unwrap().unwrap().is_none(),
		"frame cap is exclusive"
	);
	assert!(
		consumer.next_group().now_or_never().is_none(),
		"group 2 is past the exclusive group cap"
	);
}

/// Group `u64::MAX` is reserved, so every group fits an exclusive range: neither a create
/// nor an append reaches it, and an inclusive bound there withholds nothing.
#[test]
#[cfg(feature = "async")]
fn the_reserved_key_is_refused() {
	let producer = track_producer("test", Info::timed());
	let mut consumer = producer.subscribe(replay()).ordered();
	consumer.set_range(..=u64::MAX);
	producer.skip_groups(0..u64::MAX - 1);

	assert!(matches!(
		producer.create_empty(group::Info { start: u64::MAX }),
		Err(Error::BoundsExceeded(_))
	));
	producer
		.create_empty(group::Info { start: u64::MAX - 1 })
		.unwrap()
		.finish()
		.unwrap();
	assert!(matches!(producer.append_next(), Err(Error::BoundsExceeded(_))));
	assert_eq!(
		consumer.next_group().now_or_never().unwrap().unwrap().unwrap().start,
		u64::MAX - 1
	);
	// The track's end lands on the reserved key.
	let _finished = producer.finish().unwrap();
	assert!(consumer.next_group().now_or_never().unwrap().unwrap().is_none());
}

#[test]
fn rescale_matches_the_track_timeline() {
	let timed = Info::timed();
	let ms = Timestamp::from_micros(2_400).unwrap();
	let rescaled = timed.rescale(ms).unwrap();
	assert_eq!(rescaled, Timestamp::from_millis(2).unwrap());
	// Halfway rounds down too, as `@moq/net`'s `Track.rescale` does.
	let half = timed.rescale(Timestamp::from_micros(1_500).unwrap()).unwrap();
	assert_eq!(half, Timestamp::from_millis(1).unwrap());
	assert!(matches!(
		timed.rescale(Timestamp::unscaled(2)),
		Err(Error::Stream(StreamError::TimestampMismatch))
	));
	// (2^61-1) seconds overflows conversion to the milli-scale track.
	let huge = Timestamp::from_secs((1 << 61) - 1).unwrap();
	assert!(matches!(
		timed.rescale(huge),
		Err(Error::Stream(StreamError::TimestampMismatch))
	));

	let untimed = Info::default();
	assert_eq!(untimed.rescale(Timestamp::unscaled(2)).unwrap(), Timestamp::unscaled(2));
	assert!(matches!(
		untimed.rescale(ms),
		Err(Error::Stream(StreamError::TimestampMismatch))
	));
}

#[test]
fn write_frame_rejects_an_oversized_frame_before_appending_its_group() {
	let mut producer = track_producer("test", Info::timed());
	let frame = bytes::Bytes::from(vec![0; group::MAX_CACHE_BYTES as usize + 1]);

	assert!(matches!(
		producer.write_frame(Frame::new(Timestamp::ZERO, frame)),
		Err(Error::Stream(StreamError::FrameTooLarge))
	));
	assert_eq!(
		producer.latest_key(),
		None,
		"the rejected frame did not publish a group"
	);
}

#[kio::test]
#[cfg(feature = "async")]
async fn fetch_cache_hit() {
	let producer = track_producer("test", Info::timed());

	// Produce a cached group.
	let mut group = producer.append_next().unwrap(); // seq 0
	group
		.write_frame(Frame::new(group.key_time(), bytes::Bytes::from_static(b"hello")))
		.unwrap();
	group.finish().unwrap();

	// A cached group resolves immediately and never queues a request. `peek_group`
	// also returns it synchronously.
	let dynamic = producer.requests();
	let consumer = producer.consume();
	assert!(consumer.peek_group(0).is_some());
	let mut g = consumer.fetch_group(0, None).await.unwrap();
	assert_eq!(g.start, 0);
	assert_eq!(&g.read_frame().await.unwrap().unwrap().payload[..], b"hello");

	// Nothing was queued for the dynamic handler to serve.
	assert!(dynamic.poll_requested_fill_group(&kio::Waiter::noop()).is_pending());
}

#[kio::test]
#[cfg(feature = "async")]
async fn fetch_miss_signals_dynamic() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let consumer = producer.consume();

	// A cache miss isn't in `peek_group`, but a dynamic handler exists, so
	// `fetch_group` stays pending and queues a request. `*pending` derefs the
	// wrapper to the inner `Fetching` (a `kio::Task`).
	assert!(consumer.peek_group(5).is_none());
	let mut pending = consumer.fetch_group(5, group::Fetch::default().with_priority(7));
	assert!(kio::Task::poll(&mut *pending, &kio::Waiter::noop()).is_pending());

	let req = dynamic
		.requested_fill_group()
		.now_or_never()
		.expect("should not block")
		.unwrap();
	assert_eq!(req.key(), 5);
	assert_eq!(req.priority(), 7);

	// Serve it by accepting the request; the fetch then resolves.
	let mut group = req.accept(Info::timed()).unwrap().expect("a fresh group");
	group
		.write_frame(Frame::new(group.key_time(), bytes::Bytes::from_static(b"hi")))
		.unwrap();
	group.finish().unwrap();

	let mut g = pending.await.unwrap();
	assert_eq!(g.start, 5);
	assert_eq!(&g.read_frame().await.unwrap().unwrap().payload[..], b"hi");
}

#[kio::test]
#[cfg(feature = "async")]
async fn fetch_miss_rejects() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let consumer = producer.consume();

	let pending = consumer.fetch_group(5, None);
	let req = dynamic
		.requested_fill_group()
		.now_or_never()
		.expect("should not block")
		.unwrap();

	req.reject(Error::Stream(StreamError::Cancel));
	assert!(matches!(pending.await, Err(Error::Stream(StreamError::Cancel))));
	let fetch = producer.state.read().fills.clone();
	assert!(fetch.read().is_empty());
}

#[kio::test]
#[cfg(feature = "async")]
async fn fetch_miss_drop_rejects() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let consumer = producer.consume();

	let pending = consumer.fetch_group(5, None);
	let req = dynamic
		.requested_fill_group()
		.now_or_never()
		.expect("should not block")
		.unwrap();

	drop(req);
	assert!(matches!(pending.await, Err(Error::Dropped)));
}

/// A request stays wanted while any joined fetch waits, and once the last leaves it
/// is withdrawn: a later fetch starts a fresh request instead of joining it.
#[kio::test]
#[cfg(feature = "async")]
async fn fetch_request_unused_once_every_fetch_leaves() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let consumer = producer.consume();

	let first = consumer.fetch_group(5, None);
	let req = dynamic
		.requested_fill_group()
		.now_or_never()
		.expect("should not block")
		.unwrap();
	let second = consumer.fetch_group(5, None);

	drop(first);
	assert!(req.is_wanted());
	drop(second);
	assert!(!req.is_wanted());

	let retry = consumer.fetch_group(5, None);
	let fresh = dynamic
		.requested_fill_group()
		.now_or_never()
		.expect("the retry queues a fresh request")
		.unwrap();
	drop(req);
	assert!(fresh.is_wanted());
	fresh
		.accept(Info::timed())
		.unwrap()
		.expect("a fresh group")
		.finish()
		.unwrap();
	assert_eq!(retry.await.unwrap().start, 5);
}

/// A [`Requests`] handler doesn't keep its track open: dropping the last producer ends the
/// track for its readers, and a handler waiting on a fill learns the track ended.
#[kio::test]
#[cfg(feature = "async")]
async fn a_held_fill_handler_doesnt_keep_a_dropped_track_open() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let mut subscriber = producer.subscribe(None);
	assert!(
		subscriber.recv_group().now_or_never().is_none(),
		"wanted, so the drop fails it"
	);
	let waiting = dynamic.requested_fill();
	drop(producer);
	assert!(matches!(subscriber.recv_group().await, Err(Error::Dropped)));
	assert!(matches!(waiting.await, Ok(None)), "the fill loop exits");
	assert!(matches!(dynamic.requested_fill().await, Ok(None)), "and stays exited");
}

/// A fetch queued for a handler when the last producer drops ends rather than waiting on a
/// handler that will never serve it.
#[kio::test]
#[cfg(feature = "async")]
async fn a_queued_fetch_ends_with_its_dropped_track() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let consumer = producer.consume();
	let fetch = consumer.fetch_group(5, None);
	drop(producer);
	assert!(fetch.await.is_err());
	drop(dynamic);
}

/// Dropping the last fill handler ends a fetch it queued with the track unlocked, since the
/// fetch's wake may poll it inline, and polling reads the track.
#[test]
#[cfg(feature = "async")]
fn dropping_the_last_handler_wakes_its_queued_fetch_unlocked() {
	struct Inline {
		fetch: Mutex<Option<kio::Pending<Fetching>>>,
		answered: std::sync::atomic::AtomicBool,
	}
	impl std::task::Wake for Inline {
		fn wake(self: Arc<Self>) {
			self.wake_by_ref();
		}
		fn wake_by_ref(self: &Arc<Self>) {
			// Polled under the track lock, this hangs.
			let Ok(mut fetch) = self.fetch.try_lock() else { return };
			let Some(fetch) = fetch.as_mut() else { return };
			if kio::Task::poll(&mut **fetch, &kio::Waiter::noop()).is_ready() {
				self.answered.store(true, std::sync::atomic::Ordering::SeqCst);
			}
		}
	}

	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let consumer = producer.consume();
	let inline = Arc::new(Inline {
		fetch: Mutex::new(Some(consumer.fetch_group(5, None))),
		answered: Default::default(),
	});
	let waiter = kio::Waiter::new(std::task::Waker::from(inline.clone()));
	let queued = kio::Task::poll(&mut **inline.fetch.lock().unwrap().as_mut().unwrap(), &waiter);
	assert!(queued.is_pending(), "queued for the handler");
	drop(dynamic);
	assert!(
		inline.answered.load(std::sync::atomic::Ordering::SeqCst),
		"the fetch ended once its handler left"
	);
	drop(producer);
}

/// A finished track's handler stops too once its last producer drops, so a fill loop over a
/// finished track exits rather than outliving it.
#[kio::test]
#[cfg(feature = "async")]
async fn a_fill_handler_exits_once_a_finished_track_drops() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let finished = producer.finish().unwrap();
	assert!(
		dynamic.requested_fill().now_or_never().is_none(),
		"still served while held"
	);
	drop(finished);
	assert!(matches!(dynamic.requested_fill().await, Ok(None)));
}

/// A fetch abandoned before any handler took it is withdrawn from the queue too, so
/// no handler serves it.
#[kio::test]
#[cfg(feature = "async")]
async fn fetch_abandoned_while_queued_never_reaches_the_handler() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let consumer = producer.consume();

	drop(consumer.fetch_group(5, None));
	assert!(dynamic.requested_fill_group().now_or_never().is_none());
	let fetch = producer.state.read().fills.clone();
	assert!(fetch.read().is_empty());
}

/// The withdrawal happens as the last caller leaves, not when the handler notices: a
/// fetch arriving before the handler drops the abandoned request is not failed with it.
#[kio::test]
#[cfg(feature = "async")]
async fn fetch_after_the_last_caller_left_is_not_dropped() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let consumer = producer.consume();

	let first = consumer.fetch_group(5, None);
	let req = dynamic
		.requested_fill_group()
		.now_or_never()
		.expect("should not block")
		.unwrap();
	drop(first);

	let mut retry = consumer.fetch_group(5, None);
	drop(req);
	assert!(kio::Task::poll(&mut *retry, &kio::Waiter::noop()).is_pending());

	let fresh = dynamic
		.requested_fill_group()
		.now_or_never()
		.expect("the retry queues a fresh request")
		.unwrap();
	fresh
		.accept(Info::timed())
		.unwrap()
		.expect("a fresh group")
		.finish()
		.unwrap();
	assert_eq!(retry.await.unwrap().start, 5);
}

/// A handler that accepts after every caller left still caches the group, so a fetch
/// that queued a fresh request meanwhile resolves from it and that request is moot.
#[kio::test]
#[cfg(feature = "async")]
async fn fetch_accept_after_withdrawal_caches_the_group() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let consumer = producer.consume();

	let first = consumer.fetch_group(5, None);
	let req = dynamic
		.requested_fill_group()
		.now_or_never()
		.expect("should not block")
		.unwrap();
	drop(first);

	let retry = consumer.fetch_group(5, None);
	let fresh = dynamic
		.requested_fill_group()
		.now_or_never()
		.expect("the retry queues a fresh request")
		.unwrap();

	let mut group = req
		.accept(Info::timed())
		.expect("a withdrawn request still accepts")
		.expect("a fresh group");
	group
		.write_frame(Frame::new(group.key_time(), bytes::Bytes::from_static(b"hi")))
		.unwrap();
	group.finish().unwrap();

	let mut fetched = retry.await.unwrap();
	assert_eq!(&fetched.read_frame().await.unwrap().unwrap().payload[..], b"hi");
	assert!(!fresh.is_wanted(), "the retry left the fresh request");
	assert!(matches!(fresh.accept(Info::timed()), Ok(None)));
}

/// Dropping an auto trait from a published type is a semver break, so the group
/// consumer a cached fetch holds must not cost `Fetching` its unwind safety.
#[test]
fn fetching_is_unwind_safe() {
	fn assert_unwind_safe<T: std::panic::UnwindSafe + std::panic::RefUnwindSafe>() {}
	assert_unwind_safe::<Fetching>();
	assert_unwind_safe::<group::Consumer>();
}

/// A fetch that hits the cache holds the group until polled, so a handler that aborts
/// the group once nobody wants it (an abandoned upstream fetch) leaves it alone.
#[kio::test]
#[cfg(feature = "async")]
async fn fetch_hit_keeps_the_group_wanted() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let consumer = producer.consume();

	let first = consumer.fetch_group(5, None);
	let req = dynamic
		.requested_fill_group()
		.now_or_never()
		.expect("should not block")
		.unwrap();
	let mut group = req.accept(Info::timed()).unwrap().expect("a fresh group");
	group
		.write_frame(Frame::new(group.key_time(), bytes::Bytes::from_static(b"head")))
		.unwrap();
	drop(first.await.unwrap());

	let hit = consumer.fetch_group(5, None);
	assert!(
		!group.handle().abort_unwanted(Error::Stream(StreamError::Cancel)),
		"the pending hit wants the group"
	);
	let mut fetched = hit.await.unwrap();
	assert_eq!(&fetched.read_frame().await.unwrap().unwrap().payload[..], b"head");
}

/// A bounded FIN is local to its request, never proof that the original group ended.
#[kio::test]
#[cfg(feature = "async")]
async fn bounded_transport_copies_never_answer_whole_fetches() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let consumer = producer.consume();
	let request = |start, end| FetchOptions {
		options: group::Fetch {
			frame_start: start,
			..Default::default()
		},
		end,
	};
	let bounded = consumer.fetch_range(0, request(2, Some(4)));
	let fill = dynamic.requested_fill_group().await.unwrap();
	assert_eq!((fill.frame_start(), fill.frame_end()), (0, Some(4)));
	let mut prefix = fill.accept(Info::timed()).unwrap().expect("a fresh group");
	for _ in 0..4 {
		prefix
			.write_frame(Frame::new(prefix.key_time(), b"prefix".as_slice()))
			.unwrap();
	}
	prefix.finish().unwrap();
	let mut bounded = bounded.await.unwrap().with_range(2..).with_end(Some(4));
	for expected in 2..4 {
		assert_eq!(bounded.index(), expected);
		assert!(bounded.read_frame().await.unwrap().is_some());
	}
	assert!(bounded.read_frame().await.unwrap().is_none());
	assert!(
		consumer.cached_groups(0..1).is_empty(),
		"a bounded prefix is no whole cached group"
	);
	// A narrower bound reuses the same stored prefix.
	assert!(
		consumer
			.fetch_range(0, request(1, Some(3)))
			.now_or_never()
			.unwrap()
			.is_ok()
	);
	let mut whole = consumer.fetch_group(0, None);
	assert!(kio::Task::poll(&mut *whole, &kio::Waiter::noop()).is_pending());
	let fill = dynamic.requested_fill_group().await.unwrap();
	assert_eq!((fill.frame_start(), fill.frame_end()), (0, None));
	let mut complete = fill.accept(Info::timed()).unwrap().expect("a fresh group");
	for _ in 0..6 {
		complete
			.write_frame(Frame::new(complete.key_time(), b"prefix".as_slice()))
			.unwrap();
	}
	complete.finish().unwrap();
	let mut whole = whole.await.unwrap();
	for _ in 0..6 {
		assert!(whole.read_frame().await.unwrap().is_some());
	}
	assert!(whole.read_frame().await.unwrap().is_none());
	assert_eq!(producer.state.read().lookup[&0].copies().count(), 1);
}

/// Tail starts replace one backfill slot rather than retaining a copy per peer range.
#[kio::test]
#[cfg(feature = "async")]
async fn bounded_tail_refills_coalesce_behind_a_live_copy() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let consumer = producer.consume();
	let mut live = producer.create_empty(group::Info { start: 0 }).unwrap();
	live.start_at(200).unwrap();
	live.write_frame(Frame::new(live.key_time(), b"live".as_slice()))
		.unwrap();
	for start in (1..100).rev() {
		let fetched = consumer.fetch_range(
			0,
			FetchOptions {
				options: group::Fetch {
					frame_start: start,
					..Default::default()
				},
				end: Some(start + 1),
			},
		);
		let fill = dynamic.requested_fill_group().await.unwrap();
		assert_eq!((fill.frame_start(), fill.frame_end()), (start, Some(start + 1)));
		let mut tail = fill.accept(Info::timed()).unwrap().expect("a fresh group");
		tail.write_frame(Frame::new(tail.key_time(), b"tail".as_slice()))
			.unwrap();
		tail.finish().unwrap();
		assert_eq!(fetched.await.unwrap().index(), start);
		assert_eq!(producer.state.read().lookup[&0].copies().count(), 2);
	}
	let mut sub = producer.subscribe(None);
	let group = sub.recv_group().await.unwrap().unwrap();
	assert_eq!(
		group.with_range(0..).index(),
		200,
		"a bounded head does not replace the live feed for whole-group readers"
	);
	live.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
	// The backfill remains cache-owned after the live copy failed.
	assert!(!producer.state.read().lookup[&0].is_aborted());
}

/// A bounded fill that a later, disjoint one displaces from the cache still answers the
/// fetch that asked for it.
#[kio::test]
#[cfg(feature = "async")]
async fn a_displaced_bounded_fill_still_answers_its_fetch() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let consumer = producer.consume();
	let mut live = producer.create_empty(group::Info { start: 0 }).unwrap();
	live.start_at(200).unwrap();
	live.write_frame(Frame::new(live.key_time(), b"live".as_slice()))
		.unwrap();
	let range = |start, end| FetchOptions {
		options: group::Fetch {
			frame_start: start,
			..Default::default()
		},
		end: Some(end),
	};
	let fill = async |frames: std::ops::Range<u64>| {
		let fill = dynamic.requested_fill_group().await.unwrap();
		assert_eq!((fill.frame_start(), fill.frame_end()), (frames.start, Some(frames.end)));
		let mut group = fill.accept(Info::timed()).unwrap().expect("a fresh group");
		for _ in frames {
			group
				.write_frame(Frame::new(group.key_time(), b"tail".as_slice()))
				.unwrap();
		}
		group.finish().unwrap();
	};
	let later = consumer.fetch_range(0, range(4, 10));
	fill(4..10).await;
	let earlier = consumer.fetch_range(0, range(0, 3));
	fill(0..3).await;
	assert_eq!(earlier.await.unwrap().index(), 0);
	assert_eq!(later.await.unwrap().index(), 4);
}

/// A copy cut short at the back never displaces a fetched one that reaches the group's
/// end, so whole-group readers keep it, and it still answers its own fetch.
#[kio::test]
#[cfg(feature = "async")]
async fn a_bounded_fill_never_displaces_a_whole_tail() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let consumer = producer.consume();
	let mut live = producer.create_empty(group::Info { start: 0 }).unwrap();
	live.start_at(200).unwrap();
	live.write_frame(Frame::new(live.key_time(), b"live".as_slice()))
		.unwrap();
	let fill = async |start: u64, end: Option<u64>| {
		let fill = dynamic.requested_fill_group().await.unwrap();
		assert_eq!((fill.frame_start(), fill.frame_end()), (start, end));
		let mut group = fill.accept(Info::timed()).unwrap().expect("a fresh group");
		group
			.write_frame(Frame::new(group.key_time(), b"tail".as_slice()))
			.unwrap();
		group
	};
	let tail = consumer.fetch_group(
		0,
		group::Fetch {
			frame_start: 5,
			..Default::default()
		},
	);
	let _tail = fill(5, None).await;
	let head = consumer.fetch_range(
		0,
		FetchOptions {
			options: group::Fetch::default(),
			end: Some(1),
		},
	);
	fill(0, Some(1)).await.finish().unwrap();
	assert_eq!(head.await.unwrap().index(), 0);
	assert_eq!(tail.await.unwrap().index(), 5);
	let mut sub = producer.subscribe(None);
	assert_eq!(sub.assert_group().with_range(0..).index(), 5);
}

/// A track abort ends every copy still being written, including one the cache never held
/// or has since displaced: its reader gets the abort and its writer fails.
#[kio::test]
#[cfg(feature = "async")]
async fn a_track_abort_ends_uncached_copies() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let consumer = producer.consume();
	let range = |start, end| FetchOptions {
		options: group::Fetch {
			frame_start: start,
			..Default::default()
		},
		end,
	};
	let fill = async |frames: FetchOptions| {
		let fill = dynamic.requested_fill_group().await.unwrap();
		assert_eq!(
			(fill.frame_start(), fill.frame_end()),
			(frames.options.frame_start, frames.end)
		);
		let mut group = fill.accept(Info::timed()).unwrap().expect("a fresh group");
		group
			.write_frame(Frame::new(group.key_time(), b"copy".as_slice()))
			.unwrap();
		group
	};
	let fetch = async |key, frames: FetchOptions| {
		let pending = consumer.fetch_range(key, frames.clone());
		let held = fill(frames).await;
		(held, pending.await.unwrap())
	};
	let mut lives = Vec::new();
	for key in 0..2 {
		let mut live = producer.create_empty(group::Info { start: key }).unwrap();
		live.start_at(200).unwrap();
		live.write_frame(Frame::new(live.key_time(), b"live".as_slice()))
			.unwrap();
		lives.push(live);
	}
	// A bounded copy beside a cached whole tail never enters the cache.
	let _tail = fetch(0, range(5, None)).await;
	let kept = fetch(0, range(0, Some(3))).await;
	// A later copy displaces a live group's bounded head, and a fetched-only bounded copy.
	let head = fetch(1, range(4, Some(10))).await;
	let _wider = fetch(1, range(0, Some(3))).await;
	let fetched = fetch(2, range(0, Some(3))).await;
	let _wider = fetch(2, range(0, None)).await;
	let mut detached = [kept, head, fetched];
	for (_, fetched) in &mut detached {
		fetched.read_frame().await.unwrap().unwrap();
	}

	producer.abort(Error::Stream(StreamError::Cancel)).unwrap();
	for (mut held, mut fetched) in detached {
		assert!(matches!(
			fetched.read_frame().now_or_never(),
			Some(Err(Error::Stream(StreamError::Cancel)))
		));
		assert!(
			held.write_frame(Frame::new(held.key_time(), b"late".as_slice()))
				.is_err()
		);
	}
}

/// A track abort keeps a finished bounded copy for the reader still draining it, as it
/// does a finished whole group.
#[kio::test]
#[cfg(feature = "async")]
async fn a_track_abort_keeps_a_finished_bounded_copy() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let consumer = producer.consume();
	let fetch = consumer.fetch_range(
		0,
		FetchOptions {
			options: group::Fetch::default(),
			end: Some(2),
		},
	);
	let mut group = dynamic
		.requested_fill_group()
		.await
		.unwrap()
		.accept(Info::timed())
		.unwrap()
		.expect("a fresh group");
	for _ in 0..2 {
		group
			.write_frame(Frame::new(group.key_time(), b"copy".as_slice()))
			.unwrap();
	}
	group.finish().unwrap();
	let mut fetched = fetch.await.unwrap();

	producer.abort(Error::Stream(StreamError::Cancel)).unwrap();
	assert!(fetched.read_frame().await.unwrap().is_some());
	assert!(fetched.read_frame().await.unwrap().is_some());
	assert!(fetched.read_frame().await.unwrap().is_none());
}

/// A finished bounded copy below the declared end is nothing in flight, so an abort after
/// the end is reached still ends the track cleanly.
#[kio::test]
#[cfg(feature = "async")]
async fn a_finished_bounded_copy_lets_the_end_settle() {
	let mut producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let consumer = producer.consume();
	let fetch = consumer.fetch_range(
		0,
		FetchOptions {
			options: group::Fetch::default(),
			end: Some(1),
		},
	);
	let fill = dynamic.requested_fill_group().await.unwrap();
	assert_eq!(fill.frame_end(), Some(1));
	let mut group = fill.accept(Info::timed()).unwrap().expect("a fresh group");
	group
		.write_frame(Frame::new(group.key_time(), b"copy".as_slice()))
		.unwrap();
	// The end is reached while the copy is still being written, so only the abort
	// can find it settled.
	producer
		.create_empty(group::Info { start: 1 })
		.unwrap()
		.finish()
		.unwrap();
	producer.finish_at(Position::group(2)).unwrap();
	group.finish().unwrap();
	fetch.await.unwrap();

	producer.abort(Error::Timeout).unwrap();
	assert!(matches!(
		consumer.poll_complete(&kio::Waiter::noop()),
		Poll::Ready(Ok(()))
	));
}

/// A copy cut short at the back never answers a whole-group reader: a live group the
/// publisher aborted stays a hole, whatever bounded copy of it remains.
#[kio::test]
#[cfg(feature = "async")]
async fn a_back_cut_copy_never_answers_a_whole_group_reader() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let consumer = producer.consume();
	let bounded = async |key: u64| {
		let fetch = consumer.fetch_range(
			key,
			FetchOptions {
				options: group::Fetch::default(),
				end: Some(1),
			},
		);
		let mut group = dynamic
			.requested_fill_group()
			.await
			.unwrap()
			.accept(Info::timed())
			.unwrap()
			.expect("a fresh group");
		group
			.write_frame(Frame::new(group.key_time(), b"head".as_slice()))
			.unwrap();
		group.finish().unwrap();
		fetch.await.unwrap();
	};
	let history = Subscription::default().with_ranges([Range::ALL]);
	let mut arrival = producer.subscribe(history.clone());
	let mut ordered = producer.subscribe(history).ordered();
	for key in 0..2 {
		let mut live = producer.create_empty(group::Info { start: key }).unwrap();
		live.start_at(200).unwrap();
		live.write_frame(Frame::new(live.key_time(), b"live".as_slice()))
			.unwrap();
		bounded(key).await;
		live.abort();
	}
	// Fetched only, so it reaches the ordered reader alone.
	bounded(2).await;

	arrival.assert_no_group();
	assert!(
		ordered.next_group().now_or_never().is_none(),
		"neither an aborted group nor a copy ending short of its group is read"
	);
}

/// Queued ranges widen before dispatch; a taken cap does not promise an unseen suffix.
#[kio::test]
#[cfg(feature = "async")]
async fn bounded_fetches_widen_before_dispatch_and_split_after() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let consumer = producer.consume();
	let request = |end| FetchOptions {
		options: group::Fetch::default(),
		end: Some(end),
	};
	let _a = consumer.fetch_range(0, request(3));
	let _b = consumer.fetch_range(0, request(5));
	let first = dynamic.requested_fill_group().await.unwrap();
	assert_eq!(first.frame_end(), Some(5));
	let _c = consumer.fetch_range(0, request(8));
	let second = dynamic.requested_fill_group().await.unwrap();
	assert_eq!((first.frame_end(), second.frame_end()), (Some(5), Some(8)));
}

/// An accepted group starts where its request did before anyone can see it, so a
/// wider fetch arriving before the handler writes misses instead of being handed a
/// reader that would skip the head it asked for.
#[kio::test]
#[cfg(feature = "async")]
async fn accepted_group_starts_at_the_request() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let consumer = producer.consume();

	let _tail = consumer.fetch_group(
		5,
		group::Fetch {
			frame_start: 3,
			..Default::default()
		},
	);
	let req = dynamic
		.requested_fill_group()
		.now_or_never()
		.expect("should not block")
		.unwrap();
	let _group = req.accept(Info::timed()).unwrap().expect("a fresh group");

	let mut whole = consumer.fetch_group(5, None);
	let req = dynamic
		.requested_fill_group()
		.now_or_never()
		.expect("the wider fetch misses and queues its own request")
		.unwrap();
	assert_eq!(req.frame_start(), 0);
	assert!(kio::Task::poll(&mut *whole, &kio::Waiter::noop()).is_pending());
}

/// Once a group nobody wanted is aborted, a later fetch misses rather than reading
/// the abort, and queues a fresh request.
#[kio::test]
#[cfg(feature = "async")]
async fn fetch_misses_an_abandoned_group() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let consumer = producer.consume();

	let first = consumer.fetch_group(5, None);
	let req = dynamic
		.requested_fill_group()
		.now_or_never()
		.expect("should not block")
		.unwrap();
	let group = req.accept(Info::timed()).unwrap().expect("a fresh group");
	drop(first.await.unwrap());
	assert!(group.handle().abort_unwanted(Error::Stream(StreamError::Cancel)));

	let retry = consumer.fetch_group(5, None);
	let req = dynamic
		.requested_fill_group()
		.now_or_never()
		.expect("the retry queues a fresh request")
		.unwrap();
	req.accept(Info::timed())
		.unwrap()
		.expect("a fresh group")
		.finish()
		.unwrap();
	assert!(retry.await.unwrap().read_frame().await.unwrap().is_none());
}

#[kio::test]
#[cfg(feature = "async")]
async fn fetch_reject_does_not_poison_retry() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let consumer = producer.consume();

	let pending = consumer.fetch_group(5, None);
	let req = dynamic
		.requested_fill_group()
		.now_or_never()
		.expect("should not block")
		.unwrap();
	req.reject(Error::Stream(StreamError::Cancel));
	assert!(matches!(pending.await, Err(Error::Stream(StreamError::Cancel))));

	let retry = consumer.fetch_group(5, None);
	let req = dynamic
		.requested_fill_group()
		.now_or_never()
		.expect("should not block")
		.unwrap();
	let mut group = req.accept(Info::timed()).unwrap().expect("a fresh group");
	group
		.write_frame(Frame::new(group.key_time(), bytes::Bytes::from_static(b"retry")))
		.unwrap();
	group.finish().unwrap();

	let mut group = retry.await.unwrap();
	assert_eq!(&group.read_frame().await.unwrap().unwrap().payload[..], b"retry");
}

/// A group cached from a frame-bounded subscription starts partway in. Serving it to
/// someone who asked for the whole group would silently hand back a tail, so it is a
/// miss and the fetch goes upstream instead.
#[kio::test]
#[cfg(feature = "async")]
async fn fetch_ignores_a_group_that_starts_too_late() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let consumer = producer.consume();

	// The live subscription resumed mid-group, so only the tail is cached.
	let mut group = producer.create_empty(group::Info { start: 0 }).unwrap();
	group.start_at(3).unwrap();
	group
		.write_frame(Frame::new(group.key_time(), bytes::Bytes::from_static(b"tail")))
		.unwrap();
	group.finish().unwrap();

	// A fetch for the tail is covered and resolves from the cache.
	let fetch = consumer.fetch_group(
		0,
		group::Fetch {
			frame_start: 3,
			..Default::default()
		},
	);
	let cached = fetch.now_or_never().expect("covered by the cache").unwrap();
	assert_eq!(cached.index(), 3);

	// A fetch for the whole group is not, so it queues for a handler rather than
	// resolving to the tail.
	let mut fetch = std::pin::pin!(consumer.fetch_group(0, None));
	assert!(
		futures::poll!(fetch.as_mut()).is_pending(),
		"must not answer from the tail"
	);

	let request = dynamic.requested_fill_group().await.unwrap();
	assert_eq!((request.key(), request.frame_start()), (0, 0));

	// Serving it replaces the too-narrow entry rather than colliding with it.
	let mut whole = request.accept(Info::timed()).unwrap().expect("a fresh group");
	whole
		.write_frame(Frame::new(whole.key_time(), bytes::Bytes::from_static(b"head")))
		.unwrap();
	whole.finish().unwrap();

	let mut served = fetch.await.unwrap();
	assert_eq!(served.index(), 0);
	assert_eq!(
		served.read_frame().await.unwrap().unwrap().payload,
		bytes::Bytes::from_static(b"head")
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
/// head up, as an arrival read does, rather than wait on a fill that may never answer.
#[test]
#[cfg(feature = "async")]
fn a_bounded_ordered_read_ends_past_its_last_head_gone_stale() {
	for finished in [false, true] {
		let producer = track_producer("test", Info::timed());
		let dynamic = producer.requests();

		let mut first = producer.create_empty(group::Info { start: 0 }).unwrap();
		first
			.write_frame(Frame::new(first.key_time(), bytes::Bytes::from_static(b"x")))
			.unwrap();
		first.finish().unwrap();
		// Its GROUP_END ages it from its own end, with no successor.
		let mut live = producer.create_empty(group::Info { start: 1 }).unwrap();
		live.start_at(1).unwrap();
		live.write_frame(Frame::new(
			Timestamp::from_millis(1).unwrap(),
			bytes::Bytes::from_static(b"delta"),
		))
		.unwrap();
		live.finish_at(2).unwrap();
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

		let mut sub = producer.subscribe(within(Duration::ZERO, 1));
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
			let waiter = kio::Waiter::new(futures::task::waker(Arc::new(FlagWake(woken.clone()))));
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
		let waiter = kio::Waiter::new(futures::task::waker(Arc::new(FlagWake(woken.clone()))));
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
		let waiter = kio::Waiter::new(futures::task::waker(Arc::new(FlagWake(woken.clone()))));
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

/// A head left alone in its slot still joins the pool's access average when the
/// slot is demoted, so memory pressure can evict it.
#[kio::test]
#[cfg(feature = "async")]
async fn a_head_only_slot_yields_to_memory_pressure() {
	assert!(pressure_evicts_a_headed_slot(true).await);
}

/// A slot weighs its copies the way the pool's average samples them, so two copies
/// with different access stamps can't keep it above the average on their own.
#[kio::test]
#[cfg(feature = "async")]
async fn a_two_copy_slot_yields_to_memory_pressure() {
	assert!(pressure_evicts_a_headed_slot(false).await);
}

/// A fetch of a group's later frames reads what it would alone though a wider fill
/// already asks for that group from its first frame, whichever arrives first: the source
/// may hold only the later frames, so the fetch asks for them on its own, and a fill
/// asking more of the group never widens it.
#[cfg(feature = "async")]
fn a_suffix_fetch_keeps_its_start(fetch_first: bool) {
	let mut producer = track_producer("test", Info::timed());
	producer.received();
	let dynamic = producer.requests();
	let consumer = producer.consume();
	producer.start_at(3).unwrap();
	write_group(&producer, 3);
	let waiter = kio::Waiter::noop();
	let subscribe = || {
		let mut subscriber = producer.subscribe(replay().with_range(0..));
		assert_eq!(drain_groups(&mut subscriber), [3]);
		subscriber
	};
	let suffix = || {
		consumer.fetch_group(
			1,
			group::Fetch {
				frame_start: 2,
				..Default::default()
			},
		)
	};

	let _subscriber;
	let mut fetch;
	match fetch_first {
		true => {
			fetch = suffix();
			_subscriber = subscribe();
		}
		false => {
			_subscriber = subscribe();
			fetch = suffix();
		}
	}
	assert!(kio::Task::poll(&mut *fetch, &waiter).is_pending());
	// A whole-group fetch arriving later leaves the suffix's start alone too.
	let _whole = consumer.fetch_group(1, None);

	let mut fills = Vec::new();
	while let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) {
		fills.push(fill);
	}
	let (own, rest): (Vec<_>, Vec<_>) = fills
		.into_iter()
		.partition(|fill| fill.start() == Position { group: 1, frame: 2 });
	let [own] = <[_; 1]>::try_from(own).ok().expect("the suffix asks once");
	assert_eq!(own.end(), 2);
	let asked: RangeSet<u64> = rest.iter().map(|fill| fill.start().group..fill.end()).collect();
	assert!(
		asked.gaps(&(0..3)).next().is_none(),
		"the rest asks every group of the history"
	);
	let wholes: Vec<_> = rest
		.iter()
		.filter(|fill| (fill.start().group..fill.end()).contains(&1))
		.collect();
	assert_eq!(
		wholes.len(),
		1,
		"the whole-group fetch joins the fill asking group 1 whole"
	);

	// The source holds only group 1's frames from 2 on.
	for fill in wholes {
		assert_eq!(fill.frame_start(1), 0);
		fill.refuse_groups(1..2, Error::Stream(StreamError::NotFound));
	}
	assert!(kio::Task::poll(&mut *fetch, &waiter).is_pending());
	let mut group = own.accept(1, None).unwrap().expect("a fresh group");
	group.start_at(2).unwrap();
	group
		.write_frame(Frame::new(group.key_time(), bytes::Bytes::from_static(b"from2")))
		.unwrap();
	group.finish().unwrap();
	let Poll::Ready(Ok(group)) = kio::Task::poll(&mut *fetch, &waiter) else {
		panic!("the fetch reads the suffix");
	};
	assert_eq!(group.index(), 2);
}

#[test]
#[cfg(feature = "async")]
fn a_suffix_fetch_joining_a_wider_fill_keeps_its_start() {
	a_suffix_fetch_keeps_its_start(false);
}

#[test]
#[cfg(feature = "async")]
fn a_wider_fill_joining_a_suffix_fetch_keeps_its_start() {
	a_suffix_fetch_keeps_its_start(true);
}

/// A lite-07 drop answering a fill of a group's later frames refuses that fetch alone: it
/// says nothing of the group's earlier frames, nor of the group to another request, so a
/// whole-group fetch after it still asks the source, which delivers the group.
#[test]
#[cfg(feature = "async")]
fn a_dropped_suffix_fill_refuses_only_its_own_fetch() {
	let mut producer = track_producer("test", Info::timed());
	producer.received();
	let dynamic = producer.requests();
	let consumer = producer.consume();
	producer.start_at(3).unwrap();
	write_group(&producer, 3);
	let waiter = kio::Waiter::noop();

	let mut suffix = consumer.fetch_group(
		1,
		group::Fetch {
			frame_start: 2,
			..Default::default()
		},
	);
	assert!(kio::Task::poll(&mut *suffix, &waiter).is_pending());
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("the suffix asks its source");
	};
	assert_eq!(fill.start(), Position { group: 1, frame: 2 });
	fill.group(1).drop_groups(1..2);
	assert!(
		matches!(
			kio::Task::poll(&mut *suffix, &waiter),
			Poll::Ready(Err(Error::Stream(StreamError::NotFound)))
		),
		"the drop refuses the suffix"
	);

	let mut whole = consumer.fetch_group(1, None);
	assert!(
		kio::Task::poll(&mut *whole, &waiter).is_pending(),
		"the drop is not cached for the whole group"
	);
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("the whole group asks its source again");
	};
	assert_eq!(fill.start(), Position { group: 1, frame: 0 });
	let mut group = fill.accept(1, None).unwrap().expect("a fresh group");
	group
		.write_frame(Frame::new(group.key_time(), bytes::Bytes::from_static(b"whole")))
		.unwrap();
	group.finish().unwrap();
	let Poll::Ready(Ok(group)) = kio::Task::poll(&mut *whole, &waiter) else {
		panic!("the whole-group fetch reads the group");
	};
	assert_eq!(group.index(), 0);
}

/// A source holding groups `0..4`, each from frame `held[group]` of its 4, answering every
/// fill it takes: what it has, and a refusal for a group asked from a frame it lacks.
#[cfg(feature = "async")]
fn answer_from(fill: &FillGroups, held: &[u64; 4]) {
	for key in fill.start().group..fill.end().min(4) {
		let from = fill.frame_start(key);
		if from < held[key as usize] {
			fill.refuse_groups(key..key + 1, Error::Stream(StreamError::NotFound));
			continue;
		}
		let Ok(Some(mut group)) = fill.accept(key, None) else {
			continue;
		};
		group.start_at(from).unwrap();
		for _ in from..4 {
			group
				.write_frame(Frame::new(group.key_time(), bytes::Bytes::from_static(b"x")))
				.unwrap();
		}
		group.finish().unwrap();
	}
}

#[cfg(feature = "async")]
proptest::proptest! {
	/// Fetches from any frame, a history reader, and a source taking and answering fills
	/// in any interleaving: every fetch reads what it would alone, its group from its start
	/// frame when the source holds that much of it, and nothing otherwise.
	#[test]
	fn a_fetch_reads_what_it_would_alone(
		held in proptest::array::uniform4(0u64..4),
		ops in proptest::collection::vec((0u8..4, 0u64..4, 0u64..4), 1..12),
	) {
		let mut producer = track_producer("test", Info::timed());
		producer.received();
		let dynamic = producer.requests();
		let consumer = producer.consume();
		producer.start_at(4).unwrap();
		write_group(&producer, 4);
		let waiter = kio::Waiter::noop();
		let mut fetches = Vec::new();
		let mut readers = Vec::new();
		let mut taken = Vec::new();
		for (op, key, frame_start) in ops {
			match op {
				0 | 1 => {
					let mut fetch = consumer.fetch_group(key, group::Fetch { frame_start, ..Default::default() });
					let _ = kio::Task::poll(&mut *fetch, &waiter);
					fetches.push((key, frame_start, fetch));
				}
				2 => {
					let mut reader = producer.subscribe(replay().with_range(0..));
					let _ = drain_groups(&mut reader);
					readers.push(reader);
				}
				_ => {
					// Take what is queued, answering only what was taken before: a fill
					// stays on the wire while later readers arrive.
					for fill in taken.drain(..) {
						answer_from(&fill, &held);
					}
					while let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) {
						taken.push(fill);
					}
				}
			}
		}
		loop {
			for fill in taken.drain(..) {
				answer_from(&fill, &held);
			}
			while let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) {
				taken.push(fill);
			}
			if taken.is_empty() {
				break;
			}
		}
		for (key, frame_start, mut fetch) in fetches {
			let Poll::Ready(result) = kio::Task::poll(&mut *fetch, &waiter) else {
				panic!("fetch of {key} from {frame_start} never answered");
			};
			match frame_start >= held[key as usize] {
				true => proptest::prop_assert_eq!(result.map(|group| group.index()).ok(), Some(frame_start), "fetch of {} from {}", key, frame_start),
				false => proptest::prop_assert!(result.is_err(), "fetch of {} from {}", key, frame_start),
			}
		}
	}
}

/// A fetch from another frame of a group already asked, queued or taken, asks for its
/// own: a source may hold the group's later frames and not its earlier ones, so no fetch
/// moves another's start. One from the same frame joins.
#[kio::test]
#[cfg(feature = "async")]
async fn a_fetch_from_another_frame_asks_its_own() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let consumer = producer.consume();
	let from = |frame_start| group::Fetch {
		frame_start,
		..Default::default()
	};

	let mut narrow = std::pin::pin!(consumer.fetch_group(0, from(5)));
	assert!(futures::poll!(narrow.as_mut()).is_pending());
	let mut wider = std::pin::pin!(consumer.fetch_group(0, from(2)));
	assert!(futures::poll!(wider.as_mut()).is_pending());
	let request = dynamic.requested_fill_group().await.unwrap();
	let wide = dynamic.requested_fill_group().await.unwrap();
	assert_eq!((request.frame_start(), wide.frame_start()), (5, 2), "neither widened");

	// Taken now, and the same once on the wire.
	let mut whole = std::pin::pin!(consumer.fetch_group(0, from(0)));
	assert!(futures::poll!(whole.as_mut()).is_pending());
	let mut again = std::pin::pin!(consumer.fetch_group(0, from(0)));
	assert!(futures::poll!(again.as_mut()).is_pending());
	let mut twin = std::pin::pin!(consumer.fetch_group(0, from(5)));
	assert!(futures::poll!(twin.as_mut()).is_pending());
	let head = dynamic.requested_fill_group().await.unwrap();
	assert_eq!((head.key(), head.frame_start()), (0, 0), "the earlier frames are asked");
	assert!(
		dynamic.poll_requested_fill_group(&kio::Waiter::noop()).is_pending(),
		"a fetch from the same frame joins"
	);

	// A handler may keep tracking the group's readers past the accept, as the lite
	// subscriber does, which holds the result channel open.
	let _readers = request.readers();
	let mut group = request.accept(Info::timed()).unwrap().expect("a fresh group");
	// A handler numbers the frames from where it was asked to start, as `serve_fetch`
	// does; that offset is what makes the cached group too narrow for the wider fetches.
	group.start_at(5).unwrap();
	group
		.write_frame(Frame::new(group.key_time(), bytes::Bytes::from_static(b"from5")))
		.unwrap();
	assert_eq!(narrow.await.unwrap().index(), 5);
	assert_eq!(twin.await.unwrap().index(), 5);
	assert!(futures::poll!(wider.as_mut()).is_pending());
	group.finish().unwrap();
	// The fill routed for the group answered, and one from frame 2 still owes it.
	let mut late = std::pin::pin!(consumer.fetch_group(0, from(2)));
	assert!(futures::poll!(late.as_mut()).is_pending());
	assert!(
		dynamic.poll_requested_fill_group(&kio::Waiter::noop()).is_pending(),
		"a fetch from frame 2 joins the fill asking it"
	);

	let mut group = head.accept(None).unwrap().expect("a fresh group");
	group
		.write_frame(Frame::new(group.key_time(), bytes::Bytes::from_static(b"from0")))
		.unwrap();
	assert_eq!(whole.await.unwrap().index(), 0);
	assert_eq!(again.await.unwrap().index(), 0);
	group.finish().unwrap();
	drop(wide);
}

#[kio::test]
#[cfg(feature = "async")]
async fn private_fetch_decisions_separate_cache_and_shared_fill() {
	let registry = stats::Registry::private_media();
	let session = registry
		.tier(stats::Tier::default())
		.session(stats::SessionInfo::new(crate::Path::empty()));
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let consumer = producer
		.consume()
		.with_stats(session.egress(crate::Path::from_static("test")));
	let first = consumer.fetch_group(5, None);
	let second = consumer.fetch_group(5, None);
	let req = dynamic.requested_fill_group().await.unwrap();
	let third = consumer.fetch_group(5, None);
	assert!(dynamic.poll_requested_fill_group(&kio::Waiter::noop()).is_pending());
	let mut group = req.accept(Info::timed()).unwrap().expect("a fresh group");
	group
		.write_frame(Frame::new(group.key_time(), bytes::Bytes::from_static(b"hi")))
		.unwrap();
	group.finish().unwrap();
	let (a, b, c) = (first.await.unwrap(), second.await.unwrap(), third.await.unwrap());
	assert_eq!((a.start, b.start, c.start), (5, 5, 5));
	assert_eq!(consumer.fetch_group(5, None).await.unwrap().start, 5);
	let snapshot = registry.snapshot();
	let events: std::collections::HashMap<_, _> = snapshot.private_retrieval().unwrap().collect();
	assert_eq!(events["fill_queued"], 1);
	assert_eq!(events["fill_joined"], 2);
	assert_eq!(events["cache_selected"], 1);
	assert_eq!(events["reader_returned"], 4);
	assert_eq!(events["frame_range_flushed"], 0);
	assert_eq!(events["whole_range_flushed"], 0);
}

#[kio::test]
#[cfg(feature = "async")]
async fn fetch_coalesces_concurrent() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let consumer = producer.consume();

	// Two fetches for the same uncached group produce ONE handler request,
	// carrying the higher of the two priorities.
	let mut first = consumer.fetch_group(5, group::Fetch::default().with_priority(1));
	let second = consumer.fetch_group(5, group::Fetch::default().with_priority(7));
	assert!(kio::Task::poll(&mut *first, &kio::Waiter::noop()).is_pending());

	let req = dynamic
		.requested_fill_group()
		.now_or_never()
		.expect("should not block")
		.unwrap();
	assert_eq!(req.key(), 5);
	assert_eq!(req.priority(), 7);
	assert!(
		dynamic.poll_requested_fill_group(&kio::Waiter::noop()).is_pending(),
		"the second fetch queued a duplicate request"
	);

	// A fetch arriving while the request is already in flight joins it too.
	let third = consumer.fetch_group(5, None);

	// One accept resolves all of them.
	let mut group = req.accept(Info::timed()).unwrap().expect("a fresh group");
	group
		.write_frame(Frame::new(group.key_time(), bytes::Bytes::from_static(b"hi")))
		.unwrap();
	group.finish().unwrap();

	assert_eq!(first.await.unwrap().start, 5);
	assert_eq!(second.await.unwrap().start, 5);
	assert_eq!(third.await.unwrap().start, 5);
}

#[kio::test]
#[cfg(feature = "async")]
async fn fetch_coalesced_reject_fails_all() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let consumer = producer.consume();

	let first = consumer.fetch_group(5, None);
	let second = consumer.fetch_group(5, None);
	let req = dynamic
		.requested_fill_group()
		.now_or_never()
		.expect("should not block")
		.unwrap();
	req.reject(Error::Stream(StreamError::Cancel));

	assert!(matches!(first.await, Err(Error::Stream(StreamError::Cancel))));
	assert!(matches!(second.await, Err(Error::Stream(StreamError::Cancel))));

	// The rejected attempt is gone: a retry starts a fresh one.
	let mut retry = consumer.fetch_group(5, None);
	assert!(kio::Task::poll(&mut *retry, &kio::Waiter::noop()).is_pending());
	let req = dynamic
		.requested_fill_group()
		.now_or_never()
		.expect("should not block")
		.unwrap();
	assert_eq!(req.key(), 5);
}

#[kio::test]
#[cfg(feature = "async")]
async fn fetch_queued_fails_when_handlers_leave() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let consumer = producer.consume();

	// Queued but never popped: the last handler leaving fails it fast.
	let mut pending = consumer.fetch_group(5, None);
	assert!(kio::Task::poll(&mut *pending, &kio::Waiter::noop()).is_pending());
	drop(dynamic);
	assert!(matches!(pending.await, Err(Error::Stream(StreamError::NotFound))));

	// And the attempt didn't leak.
	let fetch = producer.state.read().fills.clone();
	assert!(fetch.read().is_empty());
}

#[kio::test]
#[cfg(feature = "async")]
async fn fetch_miss_no_dynamic_not_found() {
	// A track with no `Requests` can't serve old content, so a cache miss
	// resolves to NotFound instead of blocking forever.
	let producer = track_producer("test", Info::timed());
	let _open = producer.append_next().unwrap(); // seq 0, but we miss on seq 5
	let consumer = producer.consume();
	assert!(matches!(
		consumer.fetch_group(5, None).await,
		Err(Error::Stream(StreamError::NotFound))
	));
}

#[kio::test]
#[cfg(feature = "async")]
async fn fetch_past_final_not_found() {
	let producer = track_producer("test", Info::timed());
	let _open = producer.append_next().unwrap(); // seq 0
	producer.finish_shared().unwrap(); // final_key = 1

	// A group at or past the final key can never exist, even with a handler,
	// so it resolves to NotFound.
	let dynamic = producer.requests();
	let consumer = producer.consume();
	assert!(matches!(
		consumer.fetch_group(5, None).await,
		Err(Error::Stream(StreamError::NotFound))
	));

	// And it doesn't signal the dynamic handler.
	assert!(dynamic.poll_requested_fill_group(&kio::Waiter::noop()).is_pending());
}

/// Mint a track whose groups charge into a bounded [`cache::Pool`].
fn pooled_producer(capacity: u64) -> (Producer, cache::Pool) {
	let config = cache::Config::default()
		.with_capacity(capacity)
		.with_expiry(cache::DEFAULT_EXPIRY);
	let pool = cache::Pool::new(config);
	let broadcast = broadcast::Info {
		pool: pool.clone(),
		..Default::default()
	};
	let producer = Producer::new(Arc::new(broadcast), "test", Info::timed());
	(producer, pool)
}

fn finished_group(producer: &mut Producer, size: usize) -> u64 {
	let mut group = producer.append_next().unwrap();
	group
		.write_frame(Frame::new(group.key_time(), bytes::Bytes::from(vec![0u8; size])))
		.unwrap();
	let group = group.finish().unwrap();
	group.start
}

/// While the pool is over capacity, every append accrues debt and pays it by
/// evicting this track's own oldest groups, so the newest content survives.
#[test]
fn debt_evicts_oldest_group() {
	// Fits one 10k group; each additional group pushes the pool over budget.
	let (mut producer, pool) = pooled_producer(10_000);

	finished_group(&mut producer, 10_000); // seq 0
	finished_group(&mut producer, 10_000); // seq 1: over budget, debt starts accruing
	finished_group(&mut producer, 10_000); // seq 2: pays by evicting seq 0

	let consumer = producer.consume();
	assert!(consumer.peek_group(0).is_none(), "oldest group is evicted");
	assert!(consumer.peek_group(2).is_some(), "latest group survives");
	// Steady state carries the protected live edge plus the just-demoted group
	// (debt is charged before the demotion, so eviction lags one append).
	assert!(
		pool.used() <= 2 * (10_000 + cache::ENTRY_OVERHEAD),
		"usage hovers near capacity: {}",
		pool.used()
	);

	// A fresh subscriber skips the evicted groups entirely.
	let mut subscriber = producer.subscribe(replay());
	assert!(subscriber.assert_group().start > 0, "evicted group is not delivered");
}

/// A track with nothing stale in a shrink's first round still pays in a later one: the
/// stale groups another track evicted no longer hold the pool's mean access time down.
#[test]
fn a_shrink_retries_tracks_the_rising_mean_makes_stale() {
	let config = cache::Config::default()
		.with_capacity(u64::MAX / 2)
		.with_expiry(cache::DEFAULT_EXPIRY);
	let pool = cache::Pool::new(config);
	let broadcast = Arc::new(broadcast::Info {
		pool: pool.clone(),
		..Default::default()
	});
	let mut a = Producer::new(broadcast.clone(), "a", Info::timed());
	let mut b = Producer::new(broadcast, "b", Info::timed());
	for _ in 0..3 {
		finished_group(&mut b, 10_000);
	}
	pool.step(Duration::from_secs(1));
	for _ in 0..4 {
		finished_group(&mut a, 10_000);
	}
	finished_group(&mut b, 10_000);

	// Room for the two live edges alone: b's old groups go first, then a's.
	let group = 10_000 + cache::ENTRY_OVERHEAD;
	pool.resize(2 * group + cache::ENTRY_OVERHEAD);
	assert!(
		pool.used() <= 2 * group + 2 * cache::ENTRY_OVERHEAD,
		"the shrink evicted down to the live edges: {}",
		pool.used()
	);
}

/// A shrink below what idle tracks cache evicts their stalest groups at once, across
/// tracks and with no write behind it, keeping every live edge.
#[test]
fn a_shrink_evicts_idle_groups_without_a_write() {
	let config = cache::Config::default()
		.with_capacity(u64::MAX / 2)
		.with_expiry(cache::DEFAULT_EXPIRY);
	let pool = cache::Pool::new(config);
	let broadcast = Arc::new(broadcast::Info {
		pool: pool.clone(),
		..Default::default()
	});
	let mut a = Producer::new(broadcast.clone(), "a", Info::timed());
	let mut b = Producer::new(broadcast, "b", Info::timed());
	for _ in 0..8 {
		finished_group(&mut a, 10_000);
		finished_group(&mut b, 10_000);
	}
	let group = 10_000 + cache::ENTRY_OVERHEAD;
	assert!(pool.used() >= 16 * group, "everything cached: {}", pool.used());

	// Room for the two live edges and two more groups: neither track writes again.
	pool.resize(4 * group);
	assert!(
		pool.used() <= 4 * group + 2 * cache::ENTRY_OVERHEAD,
		"the shrink evicted down to the target: {}",
		pool.used()
	);
	for producer in [&a, &b] {
		let consumer = producer.consume();
		assert!(consumer.peek_group(7).is_some(), "the live edge survives");
		assert!(consumer.peek_group(0).is_none(), "the stalest group went first");
	}

	// A target below the live edges evicts everything else and keeps them.
	pool.resize(0);
	for producer in [&a, &b] {
		let consumer = producer.consume();
		assert!(consumer.peek_group(7).is_some(), "the live edge survives a zero target");
		assert!(
			(0..7).all(|key| consumer.peek_group(key).is_none()),
			"nothing else stays"
		);
	}
}

/// A shrink evicts the stalest groups first: one written since outlives them.
#[test]
fn a_shrink_evicts_the_stalest_groups_first() {
	let (mut producer, pool) = pooled_producer(u64::MAX / 2);
	finished_group(&mut producer, 10_000);
	finished_group(&mut producer, 10_000);
	pool.step(Duration::from_secs(1));
	finished_group(&mut producer, 10_000);
	finished_group(&mut producer, 10_000);

	// Room for the live edge and one more group: the stale two go, the fresh one stays.
	pool.resize(2 * (10_000 + cache::ENTRY_OVERHEAD) + cache::ENTRY_OVERHEAD);
	let consumer = producer.consume();
	assert!(consumer.peek_group(0).is_none(), "the stale group went");
	assert!(consumer.peek_group(1).is_none(), "the stale group went");
	assert!(consumer.peek_group(2).is_some(), "the group written since stays");
	assert!(consumer.peek_group(3).is_some(), "the live edge stays");
}

/// A shrink reaches stale groups queued behind more fresh ones than a write samples: a
/// replay fetching the oldest groups leaves them at the front of the eviction order.
#[test]
fn a_shrink_evicts_stale_groups_behind_fresh_ones() {
	let (mut producer, pool) = pooled_producer(u64::MAX / 2);
	let replayed = EVICT_SCAN as u64 + 2;
	for _ in 0..2 * replayed {
		finished_group(&mut producer, 10_000);
	}
	pool.step(Duration::from_secs(1));
	let consumer = producer.consume();
	for key in 0..replayed {
		consumer
			.fetch_group(key, None)
			.now_or_never()
			.expect("cached")
			.expect("fetched");
	}
	finished_group(&mut producer, 10_000);

	// Room for the live edge and the replayed groups: everything behind them goes.
	pool.resize((replayed + 1) * (10_000 + cache::ENTRY_OVERHEAD) + cache::ENTRY_OVERHEAD);
	for key in 0..replayed {
		assert!(consumer.peek_group(key).is_some(), "replayed group {key} stays");
	}
	for key in replayed..2 * replayed {
		assert!(consumer.peek_group(key).is_none(), "stale group {key} went");
	}
	assert!(consumer.peek_group(2 * replayed).is_some(), "the live edge stays");
}

/// A plain reader inflating a finished compressed track pays the debt its inflated copies
/// add, though no writer is left to: the pool returns to its capacity.
#[test]
#[cfg(feature = "async")]
fn inflating_settles_the_pool_debt() {
	let capacity = 1 << 20;
	let pool = cache::Pool::new(cache::Config::default().with_capacity(capacity));
	let broadcast = Arc::new(broadcast::Info {
		pool: pool.clone(),
		..Default::default()
	});
	let producer = Producer::new(broadcast, "test", Info::timed().with_compression(Compression::Deflate));
	let frame = bytes::Bytes::from(vec![0u8; 256 * 1024]);
	let groups = 16;
	for _ in 0..groups {
		let mut group = producer.append_next().unwrap();
		group.write_frame(Frame::new(group.key_time(), frame.clone())).unwrap();
		group.finish().unwrap();
	}
	assert!(pool.used() < capacity, "the slices fit: {}", pool.used());

	let consumer = producer.consume();
	for key in 0..groups {
		let Some(mut group) = consumer.peek_group(key) else {
			continue;
		};
		match group.read_frame().now_or_never().expect("cached") {
			Ok(Some(read)) => assert_eq!(read.payload.len(), frame.len()),
			Ok(None) => panic!("group {key} ended without its frame"),
			Err(err) => assert!(matches!(err, Error::Stream(StreamError::Evicted)), "group {key}: {err}"),
		}
	}
	// The live edge and the group being read stay, whatever the budget.
	let slack = 2 * (frame.len() as u64 + cache::ENTRY_OVERHEAD);
	assert!(
		pool.used() <= capacity + slack,
		"inflated copies left the pool over capacity: {}",
		pool.used()
	);
}

/// The latest group is never in the eviction order, so it survives any budget.
#[kio::test]
#[cfg(feature = "async")]
async fn latest_group_never_evicted() {
	// Far too small for even one group: the latest survives anyway.
	let (mut producer, pool) = pooled_producer(100);
	finished_group(&mut producer, 1000); // seq 0
	assert!(pool.used() > 100, "the latest may exceed the budget");

	// Later writes evict the demoted seq 0; each new latest is untouchable in turn.
	finished_group(&mut producer, 1000); // seq 1: demotes seq 0
	finished_group(&mut producer, 1000); // seq 2: pays by evicting seq 0

	let consumer = producer.consume();
	assert!(consumer.peek_group(0).is_none());
	let mut group = consumer.peek_group(2).expect("latest survives");
	assert_eq!(group.read_frame().await.unwrap().unwrap().payload.len(), 1000);
}

/// A broadcast ingested by a session whose live edges may hold `limit` bytes, caching into
/// `pool`.
#[cfg(feature = "async")]
fn session_broadcast(pool: &cache::Pool, limit: Option<u64>) -> Arc<broadcast::Info> {
	Arc::new(broadcast::Info {
		pool: pool.clone(),
		edges: cache::Edges::new(limit),
		..Default::default()
	})
}

/// Many quiet tracks, each holding one finished group of one frame, hold no more than
/// their session's live-edge budget, however small the pool: the session pays with its
/// oldest live edges, and another session's are untouched.
#[test]
#[cfg(feature = "async")]
fn a_session_pays_for_its_live_edges() {
	const FRAME: usize = 10_000;
	const TRACKS: usize = 200;
	// Ten frames: a shed edge's bookkeeping is left out.
	const LIMIT: u64 = 10 * FRAME as u64 + 1024;
	let pool = cache::Pool::new(
		cache::Config::default()
			.with_capacity(1_000)
			.with_expiry(cache::DEFAULT_EXPIRY),
	);

	// Another session's quiet track, written first so it is the oldest edge in the pool.
	let other = session_broadcast(&pool, Some(LIMIT));
	let mut bystander = Producer::new(other.clone(), "bystander", Info::timed());
	finished_group(&mut bystander, FRAME);

	let flood = session_broadcast(&pool, Some(LIMIT));
	let mut tracks: Vec<_> = (0..TRACKS)
		.map(|i| Producer::new(flood.clone(), format!("t{i}"), Info::timed()))
		.collect();
	for track in &mut tracks {
		finished_group(track, FRAME);
		let held = flood.edges.used();
		assert!(held <= LIMIT, "the session's live edges hold {held}");
	}
	assert!(
		pool.used() <= 2 * LIMIT + 2 * FRAME as u64 + 2 * (TRACKS as u64 + 1) * cache::ENTRY_OVERHEAD,
		"the pool holds every quiet edge: {}",
		pool.used()
	);

	// The newest edges survive, the oldest went, and nobody else paid.
	let newest = tracks.last().unwrap().consume();
	let read = |consumer: Consumer| {
		let mut group = consumer.peek_group(0).expect("the edge stays cached");
		group.read_frame().now_or_never().expect("cached")
	};
	assert!(matches!(read(newest), Ok(Some(_))), "the newest edge was shed");
	assert!(
		matches!(read(tracks[0].consume()), Err(Error::Stream(StreamError::Evicted))),
		"the oldest edge kept its frame"
	);
	assert!(matches!(read(bystander.consume()), Ok(Some(_))), "another session paid");
	assert!(other.edges.used() > 0);

	// A track whose edge went carries on: its next group is the new edge.
	finished_group(&mut tracks[0], FRAME);
	let mut subscriber = tracks[0].subscribe(live_join());
	assert_eq!(subscriber.assert_group().start, 1);

	// Every edge's bill leaves with its track.
	drop((subscriber, tracks, bystander));
	assert_eq!(flood.edges.used(), 0);
	assert_eq!(other.edges.used(), 0);
}

/// A live join on a copy whose live edge its session shed is placed as before: the shed
/// group still marks where the edge is, so the history below it never reads as newest.
#[test]
#[cfg(feature = "async")]
fn a_shed_live_edge_never_rewinds_a_live_join() {
	let pool = cache::Pool::unbounded();
	let broadcast = session_broadcast(&pool, Some(1 << 20));
	let producer = Producer::new(broadcast, "test", Info::timed());
	producer.received();
	for key in [18_000, 19_000, 20_000] {
		write_group(&producer, key);
	}
	let join = |millis| {
		Subscription::default()
			.with_ranges([Range::from(Start::Live {
				min: Some(Duration::from_millis(millis)),
				max: Some(std::time::Duration::ZERO),
			})])
			.with_max(None)
	};
	let placed = |subscriber: &mut Subscriber| subscriber.resolved_range(0).map(|resolved| resolved.start);
	assert_eq!(placed(&mut producer.subscribe(join(1000))), Some(19_000));

	let moves = producer.state.read().cache.moves();
	producer.state.write().ok().expect("open").shed_edge_all(moves);
	assert_eq!(
		placed(&mut producer.subscribe(join(1000))),
		Some(19_000),
		"the join moved once the edge's frames went"
	);
}

/// An edge the session shed that receives more frames is offered again: a later write
/// past the budget sheds it a second time, rather than leaving it to grow unchecked.
#[test]
#[cfg(feature = "async")]
fn a_shed_live_edge_that_grows_is_shed_again() {
	const FRAME: usize = 10_000;
	let pool = cache::Pool::unbounded();
	let broadcast = session_broadcast(&pool, Some(25_000));
	let a = Producer::new(broadcast.clone(), "a", Info::timed());
	let mut b = Producer::new(broadcast.clone(), "b", Info::timed());
	let mut c = Producer::new(broadcast.clone(), "c", Info::timed());
	let frame = || bytes::Bytes::from(vec![0u8; FRAME]);

	let mut open = a.append_next().unwrap();
	open.write_frame(Frame::new(open.key_time(), frame())).unwrap();
	// Past the budget: a's edge moved longest ago, so it is shed.
	finished_group(&mut b, 2 * FRAME);
	assert!(broadcast.edges.used() <= 25_000);
	// a's edge grows; b's is now the oldest queued, and goes.
	open.write_frame(Frame::new(open.key_time(), frame())).unwrap();
	assert!(broadcast.edges.used() <= 25_000);
	// A third track's write finds a's edge queued again, and sheds it.
	finished_group(&mut c, 2 * FRAME);
	assert!(broadcast.edges.used() <= 25_000, "{:?}", broadcast.edges);
	let mut group = a.consume().peek_group(0).expect("the edge stays cached");
	assert!(matches!(
		group.read_frame().now_or_never(),
		Some(Err(Error::Stream(StreamError::Evicted)))
	));
	drop(open);
}

/// A session past its live-edge budget sheds in delivery's order: the lowest-priority
/// edge first even when it is newer, a subscriber's priority over the publisher's, and
/// the older of two equal edges.
#[test]
#[cfg(feature = "async")]
fn a_session_sheds_its_lowest_priority_edge_first() {
	const FRAME: usize = 10_000;
	let pool = cache::Pool::unbounded();
	let broadcast = session_broadcast(&pool, Some(25_000));
	let track = |name: &str, priority| Producer::new(broadcast.clone(), name, Info::timed().with_priority(priority));
	let (mut old, mut low, mut mid, mut new) = (track("old", 0), track("low", -5), track("mid", 0), track("new", 0));
	let kept = |producer: &Producer| {
		let mut group = producer.consume().peek_group(0).expect("the edge stays cached");
		matches!(group.read_frame().now_or_never(), Some(Ok(Some(_))))
	};

	finished_group(&mut old, FRAME);
	finished_group(&mut low, FRAME);
	// Past the budget: `low` moved after `old`, but the publisher ranks it lower.
	finished_group(&mut mid, FRAME);
	assert!(broadcast.edges.used() <= 25_000, "{:?}", broadcast.edges);
	assert!(!kept(&low), "the lowest-priority edge kept its frame");
	assert!(kept(&old), "the older equal edge paid");
	assert!(kept(&mid), "the writer paid");

	// A subscriber's priority outranks any publisher's: `old` now pays after `mid`, the
	// older of the two equals left.
	let _urgent = old.subscribe(Subscription::default().prioritized(1));
	finished_group(&mut new, FRAME);
	assert!(broadcast.edges.used() <= 25_000, "{:?}", broadcast.edges);
	assert!(!kept(&mid), "the older of two equal edges kept its frame");
	assert!(kept(&old) && kept(&new), "a subscribed or newer edge paid");
}

/// Edges that move while a reclaim runs wait for the next one: a publisher opening empty
/// groups on its lowest-ranked tracks mid-pass never uses up the pass before it reaches
/// a lower-ranked edge than the writer's that covers the excess.
#[test]
#[cfg(feature = "async")]
fn edges_moved_during_a_reclaim_wait_for_the_next() {
	const FRAME: usize = 8_000;
	let pool = cache::Pool::unbounded();
	let broadcast = session_broadcast(&pool, Some(25_000));
	let track = |name: &str, priority| Producer::new(broadcast.clone(), name, Info::timed().with_priority(priority));
	let (mut low, mut mid, writer) = (track("low", -10), track("mid", -5), track("writer", 0));
	let empty = [track("e1", -10), track("e2", -10)];
	let opened = Arc::new(std::sync::Mutex::new(Vec::new()));

	// The lowest edge frees too little to cover the excess.
	finished_group(&mut low, 1_000);
	finished_group(&mut mid, 2 * FRAME);
	// Once the pass starts, empty edges open at the lowest rank, after `low`'s.
	broadcast.edges.on_pass({
		let opened = opened.clone();
		let empty = empty.clone();
		move || {
			let groups = empty.iter().map(|track| track.append_next().unwrap());
			opened.lock().unwrap().extend(groups);
		}
	});
	// The writer's two frames pass the budget.
	let mut open = writer.append_next().unwrap();
	for _ in 0..2 {
		open.write_frame(Frame::new(open.key_time(), bytes::Bytes::from(vec![0u8; FRAME])))
			.unwrap();
	}
	assert_eq!(opened.lock().unwrap().len(), 2, "no pass started");
	assert!(broadcast.edges.used() <= 25_000, "{:?}", broadcast.edges);
	let mut first = writer.consume().peek_group(0).expect("the edge stays cached");
	assert!(
		matches!(first.read_frame().now_or_never(), Some(Ok(Some(_)))),
		"the writer paid while a lower edge still held its frame"
	);
	let mut shed = mid.consume().peek_group(0).expect("the edge stays cached");
	assert!(matches!(
		shed.read_frame().now_or_never(),
		Some(Err(Error::Stream(StreamError::Evicted)))
	));
	drop(open);
}

/// Frames a reader took pay before any frame a reader is owed, whatever their priority:
/// a higher-priority edge whose reader caught up sheds what it read, and a lower one
/// whose reader lags keeps its frame.
#[test]
#[cfg(feature = "async")]
fn taken_frames_pay_before_owed_ones() {
	const FRAME: usize = 10_000;
	let pool = cache::Pool::unbounded();
	let broadcast = session_broadcast(&pool, Some(25_000));
	let track = |name: &str, priority| Producer::new(broadcast.clone(), name, Info::timed().with_priority(priority));
	let (mut low, mut high, mut new) = (track("low", -5), track("high", 5), track("new", 0));
	let write = |producer: &mut Producer| {
		let mut group = producer.append_next().unwrap();
		let reader = producer.consume().peek_group(group.start).expect("cached");
		group
			.write_frame(Frame::new(group.key_time(), bytes::Bytes::from(vec![0u8; FRAME])))
			.unwrap();
		(group, reader)
	};

	let (_low_group, mut lagging) = write(&mut low);
	let (_high_group, mut caught_up) = write(&mut high);
	assert!(matches!(caught_up.read_frame().now_or_never(), Some(Ok(Some(_)))));
	let _new = write(&mut new);
	assert!(broadcast.edges.used() <= 25_000, "{:?}", broadcast.edges);
	assert!(
		matches!(lagging.read_frame().now_or_never(), Some(Ok(Some(_)))),
		"an owed frame paid while a taken one was left"
	);
	let mut late = high.consume().peek_group(0).expect("the edge stays cached");
	assert!(
		matches!(
			late.read_frame().now_or_never(),
			Some(Err(Error::Stream(StreamError::Evicted)))
		),
		"the taken frame was kept"
	);
}

/// Shedding a received compressed edge whose plain copy a reader started inflates nothing
/// just to drop it: the plain copy goes with the slices, decoder included, a plain read of
/// them is evicted, and the edge bills only its fixed bookkeeping after.
#[kio::test]
#[cfg(feature = "async")]
async fn a_shed_compressed_edge_inflates_nothing() {
	let info = Info::timed().with_compression(Compression::Deflate);
	let stored = stored_slices(&info);
	let pool = cache::Pool::unbounded();
	let broadcast = session_broadcast(&pool, Some(1 << 30));
	let producer = Producer::new(broadcast.clone(), "test", info);
	let mut group = producer.create_empty(group::Info { start: 0 }).unwrap();
	// The plain copy starts on the first two slices, then lags the last two.
	for object in &stored[..2] {
		group = ingest_slice(group, object);
	}
	let mut reader = producer.consume().peek_group(0).expect("cached");
	assert!(reader.read_frame().await.unwrap().is_some());
	for object in &stored[2..] {
		group = ingest_slice(group, object);
	}
	assert!(broadcast.edges.used() > 0);

	let moves = producer.state.read().cache.moves();
	producer.state.write().ok().expect("open").shed_edge_all(moves);
	// Only fixed bookkeeping is left: no slice, inflated frame, or decoder.
	assert!(broadcast.edges.used() < 1024, "{:?}", broadcast.edges);
	// What a reader already took it keeps; a plain read of what was shed is evicted.
	drop(reader);
	let mut late = producer.consume().peek_group(0).expect("the edge stays cached");
	let read = late.read_frame().now_or_never();
	assert!(
		matches!(read, Some(Err(Error::Stream(StreamError::Evicted)))),
		"{read:?}"
	);
	drop(group);
}

/// Only reads of the live edge list its track for a reclaim, and the listing goes when the
/// edge moves: a reclaim never visits a track for frames taken from an older group.
#[test]
#[cfg(feature = "async")]
fn only_live_edge_reads_list_a_track() {
	let pool = cache::Pool::unbounded();
	let broadcast = session_broadcast(&pool, Some(1 << 30));
	let producer = Producer::new(broadcast, "test", Info::timed());
	let listed = || producer.state.read().cache.listed();
	let mut group = producer.append_next().unwrap();
	let mut reader = producer.consume().peek_group(group.start).expect("cached");
	let frame = || bytes::Bytes::from(vec![0u8; 100]);
	group.write_frame(Frame::new(group.key_time(), frame())).unwrap();
	assert!(!listed(), "listed before any read");
	assert!(matches!(reader.read_frame().now_or_never(), Some(Ok(Some(_)))));
	assert!(listed(), "a live-edge read went unreported");

	// Written after the first read, so the read after the move takes it from the group,
	// moving the reader's progress past a group that is no longer the edge.
	group.write_frame(Frame::new(group.key_time(), frame())).unwrap();
	let next = producer.append_next().unwrap();
	assert!(!listed(), "the listing outlived the edge");
	assert!(matches!(reader.read_frame().now_or_never(), Some(Ok(Some(_)))));
	assert!(!listed(), "a read behind the edge listed the track");
	drop((group, next));
}

/// A fetched copy of the live edge that another copy displaced from its slot lists nothing
/// when read: a reclaim visits only the slot's copies, so it would find nothing to shed.
#[test]
#[cfg(feature = "async")]
fn a_displaced_copys_reads_list_nothing() {
	let pool = cache::Pool::unbounded();
	let broadcast = session_broadcast(&pool, Some(1 << 30));
	let producer = Producer::new(broadcast, "test", Info::timed());
	producer.received();
	elapse(&producer, Duration::ZERO);
	let listed = || producer.state.read().cache.listed();
	let at = |millis| Timestamp::from_millis(millis).unwrap();
	let payload = || bytes::Bytes::from(vec![0u8; 100]);
	let fetched = |end| {
		producer
			.state
			.write()
			.ok()
			.unwrap()
			.insert_group_request(3, group::Bounds { start: 0, end }, None)
			.unwrap()
			.expect("a fresh group")
	};

	// The live copy, received from frame 1, beside a fetch of the head cut short at frame 1.
	let Ok(Received::Group(mut live)) = producer.create_group_at(group::Info { start: 3 }, 1, 0..0) else {
		panic!("the live copy opens");
	};
	live.write_frame(Frame::new(at(301), payload())).unwrap();
	let mut cut = fetched(Some(1));
	let mut reader = cut.consume();
	// A whole fetch of the group displaces the cut one from the slot.
	let whole = fetched(None);
	cut.write_frame(Frame::new(at(300), payload())).unwrap();
	assert!(matches!(reader.read_frame().now_or_never(), Some(Ok(Some(_)))));
	assert!(!listed(), "a displaced copy's read listed the track");
	drop((live, whole));
}

/// A reclaim wakes nothing while it holds its session's reclaim lock: a waker may poll its
/// task inline, and a task that settles a write on the same session would reclaim again
/// and wait on that lock forever. Here a reclaim's taken-frame shed wakes a parked writer.
#[test]
#[cfg(feature = "async")]
fn a_reclaim_wakes_nothing_under_its_lock() {
	struct Probe {
		edges: cache::Edges,
		woken: AtomicBool,
		locked: AtomicBool,
	}
	impl std::task::Wake for Probe {
		fn wake(self: Arc<Self>) {
			self.locked.fetch_or(self.edges.reclaiming(), Ordering::SeqCst);
			self.woken.store(true, Ordering::SeqCst);
		}
	}
	const FRAME: usize = 10_000;
	let pool = cache::Pool::unbounded();
	let broadcast = session_broadcast(&pool, Some(25_000));
	let a = Producer::new(broadcast.clone(), "a", Info::timed());
	let mut b = Producer::new(broadcast.clone(), "b", Info::timed());
	let frame = || bytes::Bytes::from(vec![0u8; FRAME]);

	// a's reader takes its first frame, and its writer parks a frame ahead of that reader.
	let mut group = a.append_next().unwrap();
	let mut reader = a.consume().peek_group(group.start).expect("cached");
	group.write_frame(Frame::new(group.key_time(), frame())).unwrap();
	assert!(matches!(reader.read_frame().now_or_never(), Some(Ok(Some(_)))));
	group.write_frame(Frame::new(group.key_time(), frame())).unwrap();
	let probe = Arc::new(Probe {
		edges: broadcast.edges.clone(),
		woken: AtomicBool::new(false),
		locked: AtomicBool::new(false),
	});
	let waiter = kio::Waiter::new(std::task::Waker::from(probe.clone()));
	assert!(group.poll_paced(&waiter, 0, 1).is_pending());

	// b's write passes the budget, and the reclaim sheds a's taken frame.
	finished_group(&mut b, FRAME);
	assert!(probe.woken.load(Ordering::SeqCst), "the shed left the writer parked");
	assert!(
		!probe.locked.load(Ordering::SeqCst),
		"a waker ran under the reclaim lock"
	);
	drop(group);
}

/// The stored slices a publisher of a compressed group would send.
#[cfg(feature = "async")]
fn stored_slices(info: &Info) -> arrayvec::ArrayVec<frame::Object, 4> {
	let source = track_producer("source", info.clone());
	let mut written = source.create_empty(group::Info { start: 0 }).unwrap();
	for index in 0..4 {
		let payload = bytes::Bytes::from(format!("frame {index}; ").repeat(1000));
		written.write_frame(Frame::new(written.key_time(), payload)).unwrap();
	}
	let written = written.finish().unwrap();
	let mut stored = arrayvec::ArrayVec::<frame::Object, 4>::new();
	assert!(matches!(
		written
			.consume()
			.compressed()
			.poll_read_objects(&kio::Waiter::noop(), &mut stored),
		Poll::Ready(Ok(4))
	));
	stored
}

/// Receive one stored slice into `group`, as a subscriber does.
#[cfg(feature = "async")]
fn ingest_slice(group: group::Producer, object: &frame::Object) -> group::Producer {
	let mut frame = group
		.create_object(frame::Header {
			info: frame::Info {
				size: object.payload.len() as u64,
				timestamp: object.timestamp,
			},
			fields: object.fields.clone(),
			inflated: object.inflated,
		})
		.unwrap();
	frame.write(object.payload.contiguous(0)).unwrap();
	frame.finish().unwrap()
}

/// A shed compressed edge whose plain copy had caught up keeps its decoder for the frames
/// still to come, and that codec state, a fixed cost per group, never bills the session:
/// shedding brings the session back under budget.
#[kio::test]
#[cfg(feature = "async")]
async fn a_shed_caught_up_compressed_edge_keeps_decoding_off_budget() {
	let info = Info::timed().with_compression(Compression::Deflate);
	let stored = stored_slices(&info);
	let pool = cache::Pool::unbounded();
	let broadcast = session_broadcast(&pool, Some(1 << 30));
	let producer = Producer::new(broadcast.clone(), "test", info);
	let mut group = producer.create_empty(group::Info { start: 0 }).unwrap();
	for object in &stored[..3] {
		group = ingest_slice(group, object);
	}
	let mut reader = producer.consume().peek_group(0).expect("cached");
	for _ in 0..3 {
		assert!(reader.read_frame().await.unwrap().is_some());
	}

	let moves = producer.state.read().cache.moves();
	producer.state.write().ok().expect("open").shed_edge_all(moves);
	assert!(broadcast.edges.used() < 1024, "{:?}", broadcast.edges);
	group = ingest_slice(group, &stored[3]);
	let frame = reader.read_frame().await.unwrap().expect("a frame");
	assert_eq!(frame.payload, "frame 3; ".repeat(1000).as_bytes());
	group.finish().unwrap();
}

/// A frame still arriving on a shed edge cannot be shed, so its copy is aborted: a
/// publisher leaving frames unfinished cannot hold their bytes past the budget.
#[test]
#[cfg(feature = "async")]
fn a_shed_live_edge_still_receiving_a_frame_is_aborted() {
	let pool = cache::Pool::unbounded();
	let broadcast = session_broadcast(&pool, Some(15_000));
	let a = Producer::new(broadcast.clone(), "a", Info::timed());
	let b = Producer::new(broadcast.clone(), "b", Info::timed());

	let group = a.append_next().unwrap();
	let mut partial = group
		.create_frame(frame::Info {
			size: 20_000,
			timestamp: Timestamp::ZERO,
		})
		.unwrap();
	partial.write(bytes::Bytes::from(vec![0u8; 10_000])).unwrap();
	// b's reader is owed its frame, so no frame a reader took can pay instead.
	let mut written = b.append_next().unwrap();
	let _reader = b.consume().peek_group(written.start).expect("cached");
	written
		.write_frame(Frame::new(written.key_time(), bytes::Bytes::from(vec![0u8; 10_000])))
		.unwrap();
	assert!(broadcast.edges.used() <= 15_000, "{:?}", broadcast.edges);
	// The rest of the frame lands in an aborted copy, which finishing reports.
	let _ = partial.write(bytes::Bytes::from(vec![0u8; 10_000]));
	assert!(partial.finish().is_err(), "the copy holding the frame survived");
	assert!(broadcast.edges.used() <= 15_000, "{:?}", broadcast.edges);
}

/// A live edge leaving the cache stops billing its session, though a writer still holds it.
#[test]
#[cfg(feature = "async")]
fn an_uncached_live_edge_stops_billing_the_session() {
	let pool = cache::Pool::unbounded();
	let broadcast = session_broadcast(&pool, Some(1 << 30));
	let producer = Producer::new(broadcast.clone(), "test", Info::timed());
	let mut group = producer.append_next().unwrap();
	group
		.write_frame(Frame::new(group.key_time(), bytes::Bytes::from(vec![0u8; 10_000])))
		.unwrap();
	assert!(broadcast.edges.used() >= 10_000);

	let key = 0;
	producer.state.write().ok().expect("open").uncache(key).expect("cached");
	assert_eq!(broadcast.edges.used(), 0, "{:?}", broadcast.edges);
	drop(group);
}

/// Two copies of a live edge's group sharing frame 1, the one received from frame 1
/// having written it first, with frames of `frame` bytes.
#[cfg(feature = "async")]
fn shared_live_edge(frame: usize) -> (Arc<broadcast::Info>, Producer, group::Producer, group::Producer) {
	let pool = cache::Pool::unbounded();
	let broadcast = session_broadcast(&pool, Some(1 << 30));
	let producer = Producer::new(broadcast.clone(), "test", Info::timed());
	producer.received();
	elapse(&producer, Duration::ZERO);
	let at = |millis| Timestamp::from_millis(millis).unwrap();
	let payload = |byte: u8| bytes::Bytes::from(vec![byte; frame]);

	// Received from frame 1, so a fetch of the group's head can sit beside it.
	let Ok(Received::Group(mut first)) = producer.create_group_at(group::Info { start: 3 }, 1, 0..0) else {
		panic!("the first copy opens");
	};
	first.write_frame(Frame::new(at(301), payload(b'b'))).unwrap();
	let mut head = producer
		.state
		.write()
		.ok()
		.unwrap()
		.insert_group_request(3, group::Bounds::default(), None)
		.unwrap()
		.expect("a fresh group");
	for (millis, byte) in [(300, b'a'), (301, b'b'), (302, b'c')] {
		head.write_frame(Frame::new(at(millis), payload(byte))).unwrap();
	}
	(broadcast, producer, first, head)
}

/// Copies of one group share its frames, each billed to whichever copy wrote it first:
/// that copy aborting leaves the frames billed while the live edge still holds them, even
/// frames smaller than the fixed overhead the aborted copy releases.
#[kio::test]
#[cfg(feature = "async")]
async fn a_live_edge_keeps_billing_frames_an_aborted_sibling_wrote() {
	const FRAME: usize = 100;
	let (broadcast, _producer, first, head) = shared_live_edge(FRAME);
	let before = broadcast.edges.used();
	assert!(
		before >= 3 * FRAME as u64,
		"the live edge holds 3 frames, billing {before}"
	);
	// Everything the aborted copy held, the live edge holds too.
	first.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
	assert_eq!(broadcast.edges.used(), before);
	head.finish().unwrap();
}

/// A live edge's sibling copies leaving the cache together stop billing the session,
/// though writers still hold both.
#[kio::test]
#[cfg(feature = "async")]
async fn uncached_sibling_live_edges_stop_billing_the_session() {
	let (broadcast, producer, first, head) = shared_live_edge(10_000);
	assert!(broadcast.edges.used() >= 30_000);
	producer.state.write().ok().expect("open").uncache(3).expect("cached");
	assert_eq!(broadcast.edges.used(), 0, "{:?}", broadcast.edges);
	drop((first, head));
}

/// A session with one live edge past its budget sheds that edge's older frames, keeping
/// the newest of the open group being written.
#[kio::test]
#[cfg(feature = "async")]
async fn a_lone_live_edge_sheds_down_to_its_newest_frame() {
	let pool = cache::Pool::unbounded();
	let broadcast = session_broadcast(&pool, Some(25_000));
	let producer = Producer::new(broadcast.clone(), "test", Info::timed());
	let mut group = producer.append_next().unwrap();
	// No reader holds the group yet, so none took a frame: each shed still keeps the newest.
	for _ in 0..5 {
		group
			.write_frame(Frame::new(group.key_time(), bytes::Bytes::from(vec![0u8; 10_000])))
			.unwrap();
		let held = broadcast.edges.used();
		assert!(held <= 25_000, "the open edge holds {held}");
		assert!(held >= 10_000, "the newest frame went too: {held}");
	}

	// Demoting the edge stops billing the session.
	let mut next = producer.append_next().unwrap();
	assert!(broadcast.edges.used() < 10_000);
	next.write_frame(Frame::new(next.key_time(), bytes::Bytes::from(vec![0u8; 100])))
		.unwrap();
	drop((group, next, producer));
}

#[cfg(feature = "async")]
const FETCH_REFRESH_PAYLOAD: usize = 3_000;
// Hold three complete groups so pressure starts on the append after the fetch.
#[cfg(feature = "async")]
const FETCH_REFRESH_CAPACITY: u64 = 3 * (cache::ENTRY_OVERHEAD + FETCH_REFRESH_PAYLOAD as u64);

/// A FETCH cache hit refreshes the group's access time: anything accessed more
/// recently than the pool-wide average is protected, so the eviction walk skips
/// it and evicts a never-read group instead, even one that arrived later.
#[kio::test]
#[cfg(feature = "async")]
async fn fetch_refresh_survives_eviction() {
	let (mut producer, _pool) = pooled_producer(FETCH_REFRESH_CAPACITY);
	let consumer = producer.consume();

	finished_group(&mut producer, FETCH_REFRESH_PAYLOAD); // seq 0
	elapse(&producer, Duration::from_secs(1));
	finished_group(&mut producer, FETCH_REFRESH_PAYLOAD); // seq 1
	elapse(&producer, Duration::from_secs(1));
	finished_group(&mut producer, FETCH_REFRESH_PAYLOAD); // seq 2
	elapse(&producer, Duration::from_millis(500));

	// FETCH seq 0: the cache hit lifts its access time above the average.
	let mut fetched = consumer.fetch_group(0, None).await.unwrap();
	elapse(&producer, Duration::from_millis(500));

	// Pressure: seq 0 is first in eviction order but freshly accessed, so it
	// rotates to the back and the never-read seq 1 dies instead.
	finished_group(&mut producer, FETCH_REFRESH_PAYLOAD); // seq 3
	elapse(&producer, Duration::from_secs(1));
	finished_group(&mut producer, FETCH_REFRESH_PAYLOAD); // seq 4

	assert!(consumer.peek_group(0).is_some(), "refreshed group survives");
	assert!(consumer.peek_group(1).is_none(), "unread group is evicted instead");
	assert_eq!(
		fetched.read_frame().await.unwrap().unwrap().payload.len(),
		FETCH_REFRESH_PAYLOAD
	);
}

/// A consumer holding an evicted group surfaces the eviction, not a hang or a
/// truncated clean end.
#[kio::test]
#[cfg(feature = "async")]
async fn eviction_aborts_readers() {
	let (mut producer, _pool) = pooled_producer(10_000);
	let mut subscriber = producer.subscribe(None);

	finished_group(&mut producer, 10_000); // seq 0
	let mut group0 = subscriber.assert_group();

	finished_group(&mut producer, 10_000); // seq 1: demotes seq 0
	finished_group(&mut producer, 10_000); // seq 2: pays by evicting seq 0

	let read = group0.read_frame().await;
	assert!(
		matches!(read, Err(Error::Stream(StreamError::Evicted))),
		"expected Evicted, got {read:?}"
	);
}

/// Waiting for enough debt to evict an old group must not shed the live group's
/// frames instead: its reader has not had a chance to take them yet.
#[kio::test]
#[cfg(feature = "async")]
async fn carried_debt_keeps_the_live_group() {
	let unit = 100 * cache::ENTRY_OVERHEAD;
	let (mut producer, _) = pooled_producer(22 * unit);
	finished_group(&mut producer, 20 * unit as usize);

	let mut group = producer.append_next().unwrap();
	let mut reader = group.consume();
	for _ in 0..3 {
		group
			.write_frame(Frame::new(group.key_time(), vec![0u8; unit as usize]))
			.unwrap();
	}
	group.finish().unwrap();
	for _ in 0..3 {
		assert_eq!(reader.read_frame().await.unwrap().unwrap().payload.len(), unit as usize);
	}
	assert!(reader.read_frame().await.unwrap().is_none());
}

/// A write smaller than the next victim carries debt instead of evicting: a
/// large group dies only once enough debt accumulates, never to pay off a
/// far smaller write.
#[test]
fn small_writes_carry_debt() {
	// Payloads dwarf the fixed per-group charge, so the budget arithmetic below is
	// about bytes written rather than bookkeeping.
	let unit = 100 * cache::ENTRY_OVERHEAD;
	let (mut producer, pool) = pooled_producer(22 * unit);
	let consumer = producer.consume();

	finished_group(&mut producer, 20 * unit as usize); // seq 0, the large victim-to-be

	// The first few small writes owe far less than seq 0's size: the debt
	// carries over instead of evicting it.
	for _ in 0..3 {
		finished_group(&mut producer, unit as usize);
	}
	assert!(consumer.peek_group(0).is_some(), "debt smaller than the victim carries");

	// Enough small writes accumulate the debt to finally evict it.
	for _ in 0..20 {
		finished_group(&mut producer, unit as usize);
	}
	assert!(
		consumer.peek_group(0).is_none(),
		"accumulated debt evicts the large group"
	);
	// Steady state hovers within about one group of capacity: a victim smaller
	// than the outstanding debt is never evicted, so the excess stays bounded.
	assert!(pool.used() <= 24 * unit, "usage hovers near capacity: {}", pool.used());
}

/// A `lite-07` publisher flooding disjoint `SUBSCRIBE_DROP` runs pays for the records they
/// leave out of its own track's arrivals and lost groups: the pool holds its capacity at
/// once, with or without an expiry sweep, and no other broadcast loses a cached group or a
/// failed copy's held head to it.
#[test]
fn a_flood_of_drops_pays_its_own_debt() {
	for expiry in [Some(cache::DEFAULT_EXPIRY), None] {
		let capacity = 64 * 1024;
		let mut config = cache::Config::default().with_capacity(capacity);
		if let Some(expiry) = expiry {
			config = config.with_expiry(expiry);
		}
		let pool = cache::Pool::new(config);
		let broadcast = Arc::new(broadcast::Info {
			pool: pool.clone(),
			..Default::default()
		});

		// Another broadcast's cached group and a failed copy's held head, both under capacity.
		let mut other = Producer::new(broadcast.clone(), "other", Info::timed());
		// Two groups, so the first is an evictable one and not the live edge.
		finished_group(&mut other, 1_000);
		finished_group(&mut other, 1_000);
		let failed = Producer::new(broadcast.clone(), "failed", Info::timed());
		let mut group = failed.append_next().unwrap();
		group
			.write_frame(Frame::new(group.key_time(), bytes::Bytes::from(vec![0u8; 1_000])))
			.unwrap();
		let handoff = group.consume().handoff();
		group
			.handle()
			.abort(crate::Error::Stream(crate::StreamError::Cancel))
			.unwrap();
		drop(failed);
		assert!(handoff.head().is_some());
		assert!(pool.used() < capacity);

		let victim = Producer::new(broadcast, "victim", Info::timed());
		for key in 0..20_000u64 {
			victim.drop_received(2 * key..2 * key + 1, Vec::new());
			assert!(
				pool.used() <= capacity,
				"{expiry:?}: drop {key} left the pool at {} of {capacity}",
				pool.used()
			);
		}

		assert!(
			other.consume().peek_group(0).is_some(),
			"{expiry:?}: a cached group went"
		);
		assert!(handoff.head().is_some(), "{expiry:?}: a held head went");
	}
}

/// A capacity shrink reclaims a failed group's held head before any cached group, even
/// in a pool with no idle window and once the failed copy's track is gone.
#[test]
fn a_shrink_reclaims_held_heads_first() {
	let pool = cache::Pool::new(cache::Config::default().with_capacity(1 << 40));
	let broadcast = Arc::new(broadcast::Info {
		pool: pool.clone(),
		..Default::default()
	});
	let failed = Producer::new(broadcast.clone(), "failed", Info::timed());
	let mut group = failed.append_next().unwrap();
	group
		.write_frame(Frame::new(group.key_time(), bytes::Bytes::from(vec![0u8; 1_000])))
		.unwrap();
	let handoff = group.consume().handoff();
	group
		.handle()
		.abort(crate::Error::Stream(crate::StreamError::Cancel))
		.unwrap();
	drop(failed);
	assert!(handoff.head().is_some(), "held for a successor route");

	let mut producer = Producer::new(broadcast, "live", Info::timed());
	finished_group(&mut producer, 1_000);
	// Room for the cached group, not the held head beside it.
	pool.resize(pool.used() - 1);
	finished_group(&mut producer, 1_000);

	assert!(
		handoff.head().is_none(),
		"the shrink left a stalled resumer's head held"
	);
	assert!(producer.consume().peek_group(0).is_some(), "a cached group went first");
}

/// One write pays at most twice what it produced, so a capacity shrink (or one
/// track's burst) drains gradually instead of one writer dumping its whole
/// backlog in a single call.
#[test]
fn payment_capped_per_write() {
	// Opened in an inert pool, so no shrink reaches the track: only its writes pay.
	let pool = cache::Pool::unbounded();
	let mut producer = track_producer_pooled("test", pool.clone());
	pool.resize(1 << 40);
	for _ in 0..10 {
		finished_group(&mut producer, 1_000);
	}

	pool.resize(100);
	let before = pool.used();

	// One 1k write may evict at most ~2k of backlog, not all ten groups.
	finished_group(&mut producer, 1_000);

	let consumer = producer.consume();
	assert!(consumer.peek_group(0).is_none(), "the oldest groups are evicted");
	assert!(consumer.peek_group(1).is_none());
	assert!(consumer.peek_group(2).is_some(), "the backlog drains gradually");
	assert!(pool.used() > before - 4_000, "one write must not dump the backlog");
}

/// A pool whose target sits below what its live edges hold still serves every live edge: a
/// new reader of a sparse-key track, a catalog's, receives its latest group whole.
#[test]
#[cfg(feature = "async")]
fn a_pool_below_its_live_edges_still_serves_them() {
	let pool = cache::Pool::new(cache::Config::default().with_capacity(1 << 40));
	let catalog = track_producer_pooled("catalog.json", pool.clone());
	for start in [0, 1_000, 2_000] {
		let mut group = catalog.create_empty(group::Info { start }).unwrap();
		group
			.write_frame(Frame::new(
				group.key_time(),
				bytes::Bytes::from(vec![start as u8; 2_000]),
			))
			.unwrap();
		group.finish().unwrap();
	}
	let mut video = track_producer_pooled("video", pool.clone());
	for _ in 0..8 {
		finished_group(&mut video, 10_000);
	}

	// What a headroom governor targets on a host with less memory available than its headroom.
	pool.resize(0);
	for _ in 0..64 {
		finished_group(&mut video, 10_000);
	}

	for _ in 0..2 {
		let mut subscriber = catalog.subscribe(None);
		let mut group = subscriber.assert_group();
		assert_eq!(group.start, 2_000, "the live edge");
		let frame = group.read_frame().now_or_never().unwrap().unwrap().unwrap();
		assert_eq!(frame.payload, bytes::Bytes::from(vec![2_000u16 as u8; 2_000]));
		subscriber.assert_no_group();
	}
}

/// Accepting a track after pre-accept backfill must keep the same write
/// counter: the counter is owned by the track state, so replacing the info
/// can't strand the bytes already-created groups keep charging.
#[kio::test]
#[cfg(feature = "async")]
async fn accept_preserves_write_accounting() {
	let config = cache::Config::default()
		.with_capacity(12_000)
		.with_expiry(cache::DEFAULT_EXPIRY);
	let pool = cache::Pool::new(config);
	let broadcast = broadcast::Info {
		pool: pool.clone(),
		..Default::default()
	};
	let request = Request::new(Arc::new(broadcast), "test");
	let dynamic = request.requests();
	let consumer = request.consume();

	// Serve a backfill before the track is accepted, then grow it.
	let pending = consumer.fetch_group(0, None);
	let req = dynamic
		.requested_fill_group()
		.now_or_never()
		.expect("should not block")
		.unwrap();
	let mut backfill = req.accept(Info::timed()).unwrap().expect("a fresh group");
	pending.await.unwrap();
	backfill
		.write_frame(Frame::new(backfill.key_time(), bytes::Bytes::from(vec![0u8; 30_000])))
		.unwrap();

	// Accept with a fresh Info: the pre-accept group's writes must still be
	// drained by this track's future charges.
	let producer = request.accept(Info::timed());
	producer.append_next().unwrap().finish().unwrap();
	producer.append_next().unwrap().finish().unwrap();

	assert!(
		producer.consume().peek_group(0).is_none(),
		"pre-accept backfill growth is reclaimed after accept"
	);
	assert!(pool.used() <= 13_000, "usage converges: {}", pool.used());
}

/// Re-serving a key many times must not accumulate eviction hints: stale
/// hints die on stamp mismatch and compaction reclaims them.
#[test]
fn recreated_key_bounds_eviction_hints() {
	let (producer, _pool) = pooled_producer(1 << 40);
	producer.create_empty(5u64.into()).unwrap().finish().unwrap();

	for _ in 0..200 {
		let group = producer.create_empty(1u64.into()).unwrap();
		group.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
	}

	let state = producer.state.read();
	assert!(
		state.eviction.order.len() <= 2 * state.lookup.len() + EVICT_SLACK,
		"stale hints are compacted: {} entries for {} slots",
		state.eviction.order.len(),
		state.lookup.len()
	);
}

/// A frame write within the same coarse tick still outranks merely-inserted
/// content, so the freshly-written group survives and the empty one pays.
#[test]
fn same_tick_write_outranks_inserted() {
	// Payloads dwarf the fixed per-group charge, so the budget arithmetic below is
	// about bytes written rather than bookkeeping.
	let unit = 100 * cache::ENTRY_OVERHEAD;
	// No time advances: every stamp lands in the same tick.
	let (mut producer, _pool) = pooled_producer(10 * unit);

	producer.append_next().unwrap().finish().unwrap(); // seq 0: empty
	finished_group(&mut producer, 3 * unit as usize); // seq 1: written
	finished_group(&mut producer, 3 * unit as usize); // seq 2
	finished_group(&mut producer, 3 * unit as usize); // seq 3
	finished_group(&mut producer, 3 * unit as usize); // seq 4: over budget, pays

	let consumer = producer.consume();
	assert!(consumer.peek_group(0).is_none(), "insert-only content pays first");
	assert!(consumer.peek_group(1).is_some(), "same-tick written content survives");
}

/// A track that only appends frames to an open group, never inserting another
/// group, still settles its eviction debt once enough bytes accumulate.
#[test]
fn frame_only_writer_pays() {
	let (producer, pool) = pooled_producer(2_000);
	let mut demoted = producer.append_next().unwrap(); // seq 0
	producer.append_next().unwrap().finish().unwrap(); // seq 1 demotes seq 0

	// One large frame crosses the charge threshold: the write itself pays,
	// with no further group insert on this track.
	demoted
		.write_frame(Frame::new(demoted.key_time(), bytes::Bytes::from(vec![0u8; 300_000])))
		.unwrap();

	assert!(
		pool.used() <= 5_000,
		"the frame write settled the debt: {}",
		pool.used()
	);
	assert!(matches!(demoted.finish(), Err(Error::Stream(StreamError::Evicted))));
}

/// One `Info` describing several tracks must not join their eviction accounting:
/// each track opens its own account against the pool.
#[test]
fn each_track_owns_its_account() {
	let broadcast = Arc::new(broadcast::Info::default());
	let info = Info::timed();
	let a = Producer::new(broadcast.clone(), "a", info.clone());
	let b = Producer::new(broadcast, "b", info);

	let a = a.state.read().cache.clone();
	let b = b.state.read().cache.clone();
	assert!(!Arc::ptr_eq(&a, &b), "each track owns its account");
}

/// A `Requests` handle doesn't keep the track open: its loop ends once the publisher lets
/// go, though the cached groups it holds the track state for stay until it drops.
#[test]
fn a_dynamic_holds_the_cache_but_not_the_track() {
	let (mut producer, pool) = pooled_producer(1 << 40);
	let dynamic = producer.requests();
	finished_group(&mut producer, 100);

	drop(producer);
	assert!(matches!(
		dynamic.poll_requested_fill(&kio::Waiter::noop()),
		Poll::Ready(Ok(None))
	));
	assert!(pool.used() > 0, "the state still holds the cache");

	drop(dynamic);
	assert_eq!(pool.used(), 0, "the last handle tears it down");
}

/// A finished track releases everything once every handle is gone.
///
/// Its groups hold the cache account, and the account links back here, so that link
/// has to be weak: anything stronger makes the state (and every cached frame in it)
/// immortal, even with no producer or consumer left.
#[test]
fn finished_track_frees_its_cache() {
	let (mut producer, pool) = pooled_producer(1 << 40);
	finished_group(&mut producer, 100);
	let state = producer.state.downgrade();
	let producer = producer.finish().unwrap();
	drop(producer);

	assert!(state.upgrade().is_none(), "the track state is freed");
	assert_eq!(pool.used(), 0, "so are its cached bytes");
}

/// A group settling its eviction debt upgrades the account's weak handle, which
/// counts as a producer on the track state. Teardown must not mistake that for a
/// surviving publisher, or an abrupt drop silently behaves like a clean finish.
#[test]
fn teardown_ignores_a_settling_group() {
	let (producer, pool) = pooled_producer(1 << 40);
	// Open, so only the abrupt teardown releases it.
	let mut group = producer.append_next().unwrap();
	group
		.write_frame(Frame::new(group.key_time(), bytes::Bytes::from(vec![0u8; 100])))
		.unwrap();
	drop(group);

	// Stand in for a concurrent `cache::Track::settle`, mid-upgrade.
	let settling = producer.state.downgrade().upgrade().expect("open");
	drop(producer);

	// What remains is the open group's lost record, held by the state so a reader asks
	// for it again.
	assert_eq!(
		pool.used(),
		miss::LOST_OVERHEAD,
		"the abrupt teardown still released the cache"
	);
	drop(settling);
}

/// A subscriber holding one cached group must not pin the whole track: a group
/// carries the track's properties by value, not a handle back to its state.
#[test]
fn cached_group_outlives_its_track() {
	let (mut producer, pool) = pooled_producer(1 << 40);
	let key = finished_group(&mut producer, 100);
	let group = producer.consume().peek_group(key).expect("cached");
	let state = producer.state.downgrade();
	let producer = producer.finish().unwrap();
	drop(producer);
	assert!(state.upgrade().is_none(), "the track state is freed");
	assert!(pool.used() > 0, "the retained group keeps its own bytes");

	drop(group);
	assert_eq!(pool.used(), 0, "which it releases when dropped");
}

/// A backfill served before the track was accepted settles its own debt: the
/// account exists from the moment the state does, so acceptance replacing the
/// `Info` can't leave already-created groups writing for free.
#[kio::test]
#[cfg(feature = "async")]
async fn pre_accept_backfill_settles_late_writes() {
	let config = cache::Config::default()
		.with_capacity(2_000)
		.with_expiry(cache::DEFAULT_EXPIRY);
	let pool = cache::Pool::new(config);
	let broadcast = broadcast::Info {
		pool: pool.clone(),
		..Default::default()
	};
	let request = Request::new(Arc::new(broadcast), "test");
	let dynamic = request.requests();
	let consumer = request.consume();

	// Serve backfill seq 0 before the track is accepted.
	let pending = consumer.fetch_group(0, None);
	let req = dynamic
		.requested_fill_group()
		.now_or_never()
		.expect("should not block")
		.unwrap();
	let mut backfill = req.accept(Info::timed()).unwrap().expect("a fresh group");
	pending.await.unwrap();

	// Accept, then demote the backfill with a live group.
	let producer = request.accept(Info::timed());
	producer.append_next().unwrap().finish().unwrap();

	// No further insert: the late write into the demoted backfill is the only
	// thing that can pay the debt it just took on.
	backfill
		.write_frame(Frame::new(backfill.key_time(), bytes::Bytes::from(vec![0u8; 300_000])))
		.unwrap();

	assert!(
		pool.used() <= 5_000,
		"the frame write settled the debt: {}",
		pool.used()
	);
}

/// A late frame write restarts the LRU clock (the window measures time since
/// last written or fetched), so an actively-growing group is not expired as
/// idle mid-write.
#[test]
fn write_restarts_retention_clock() {
	let (producer, _pool) = pooled_producer(1 << 40);
	let mut straggler = producer.append_next().unwrap(); // seq 0
	producer.append_next().unwrap().finish().unwrap(); // seq 1 demotes seq 0

	// Idle past the window, then the straggler receives a late frame.
	elapse(&producer, cache::DEFAULT_EXPIRY + Duration::from_secs(1));
	straggler
		.write_frame(Frame::new(straggler.key_time(), bytes::Bytes::from(vec![0u8; 100])))
		.unwrap();
	producer.append_next().unwrap().finish().unwrap(); // seq 2 runs expiry

	let consumer = producer.consume();
	assert!(consumer.peek_group(0).is_some(), "the write restarted the clock");

	// Once the writes stop, the group ages out normally.
	elapse(&producer, cache::DEFAULT_EXPIRY + Duration::from_secs(1));
	producer.append_next().unwrap().finish().unwrap(); // seq 3 runs expiry
	assert!(consumer.peek_group(0).is_none(), "idle content still expires");
}

/// Continuously refreshed entries at the front of the eviction order must not
/// starve expiry of entries behind them: the scan cursor rotates.
#[kio::test]
#[cfg(feature = "async")]
async fn refreshed_front_does_not_starve_expiry() {
	let (producer, _pool) = pooled_producer(1 << 40);
	let dynamic = producer.requests();
	let consumer = producer.consume();

	producer.create_empty(10u64.into()).unwrap().finish().unwrap();
	for key in 1..=5u64 {
		let pending = consumer.fetch_group(key, None);
		let req = dynamic
			.requested_fill_group()
			.now_or_never()
			.expect("should not block")
			.unwrap();
		let mut group = req.accept(Info::timed()).unwrap().expect("a fresh group");
		group
			.write_frame(Frame::new(group.key_time(), bytes::Bytes::from(vec![0u8; 100])))
			.unwrap();
		group.finish().unwrap();
		pending.await.unwrap();
	}

	// Age everything out, then refresh the first four backfills so they sit
	// fresh at the front of the eviction order, hiding the expired fifth.
	elapse(&producer, cache::DEFAULT_EXPIRY + Duration::from_secs(1));
	for key in 1..=4u64 {
		consumer.fetch_group(key, None).await.unwrap();
	}

	// The rotating cursor reaches the fifth entry within a few writes.
	for _ in 0..3 {
		producer.append_next().unwrap().finish().unwrap();
	}
	assert!(consumer.peek_group(5).is_none(), "expired backfill is reclaimed");
	assert!(consumer.peek_group(1).is_some(), "refreshed backfill survives");
}

/// A publisher re-creating an aborted key is delivered exactly once: the historical
/// arrival entry is dead.
#[test]
fn recreated_key_delivered_once() {
	let (producer, _pool) = pooled_producer(1 << 40);

	producer.create_empty(0u64.into()).unwrap().finish().unwrap();
	let aborted = producer.create_empty(1u64.into()).unwrap();
	aborted.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
	producer.create_empty(2u64.into()).unwrap().finish().unwrap();
	producer.create_empty(1u64.into()).unwrap().finish().unwrap();

	let mut subscriber = producer.subscribe(replay());
	assert_eq!(subscriber.assert_group().start, 2);
	assert_eq!(subscriber.assert_group().start, 1, "the replacement, once");
	assert_eq!(subscriber.assert_group().start, 0);
	subscriber.assert_no_group();
}

/// An aborted group releases its access sample along with its bytes, from any
/// handle: ghost samples must not linger in the pool mean where they'd hold it
/// in the past and over-protect every live group.
#[test]
fn aborted_group_leaves_no_ghost_sample() {
	let (producer, pool) = pooled_producer(1 << 40);
	let group0 = producer.append_next().unwrap();
	let _open = producer.append_next().unwrap(); // demotes seq 0 into the mean

	assert!(pool.average().is_some(), "demoted group is sampled");
	group0.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
	assert_eq!(pool.average(), None, "the abort must remove the sample");
}

/// Empty groups still carry fixed overhead; they must repay the budget when
/// evicted rather than being unevictable freeloaders.
#[test]
fn empty_groups_repay_overhead() {
	let (producer, pool) = pooled_producer(1_000);
	for _ in 0..100 {
		let group = producer.append_next().unwrap();
		group.finish().unwrap();
	}

	// A budget below one entry keeps the live group and the one it just demoted.
	assert!(
		pool.used() <= 2 * cache::ENTRY_OVERHEAD,
		"empty-group overhead must stay near the budget: {}",
		pool.used()
	);
}

/// Late growth on an already-demoted group is billed: the gross-write counter
/// feeds debt on the next append, so a straggler can't grow unbounded.
#[test]
fn growth_on_demoted_group_is_billed() {
	let (producer, pool) = pooled_producer(2_000);
	let mut straggler = producer.append_next().unwrap(); // seq 0
	producer.append_next().unwrap().finish().unwrap(); // seq 1 demotes seq 0

	// The demoted group balloons: no eviction yet (nothing ran), but billed.
	straggler
		.write_frame(Frame::new(straggler.key_time(), bytes::Bytes::from(vec![0u8; 10_000])))
		.unwrap();

	// The next append observes the growth and evicts the straggler.
	producer.append_next().unwrap().finish().unwrap(); // seq 2

	let consumer = producer.consume();
	assert!(consumer.peek_group(0).is_none(), "the ballooned group is evicted");
	assert!(
		pool.used() <= 2 * cache::ENTRY_OVERHEAD,
		"growth is reclaimed, leaving the two empty groups: {}",
		pool.used()
	);
}

/// A stale arrival entry whose key was later re-served by fetched backfill must
/// not put the replacement in the arrival walk, which a subscriber reads as backfill.
#[kio::test]
#[cfg(feature = "async")]
async fn a_refilled_key_stays_out_of_the_arrival_walk() {
	let (producer, _pool) = pooled_producer(1 << 40);
	let dynamic = producer.requests();
	let consumer = producer.consume();

	producer.create_empty(0u64.into()).unwrap().finish().unwrap();
	let aborted = producer.create_empty(1u64.into()).unwrap();
	aborted.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
	producer.create_empty(2u64.into()).unwrap().finish().unwrap();

	// Re-serve seq 1 as backfill; its slot replaces the aborted one, and the
	// old arrival entry for seq 1 now resolves to it.
	let pending = consumer.fetch_group(1, None);
	let req = dynamic
		.requested_fill_group()
		.now_or_never()
		.expect("should not block")
		.unwrap();
	let mut group = req.accept(Info::timed()).unwrap().expect("a fresh group");
	group
		.write_frame(Frame::new(group.key_time(), bytes::Bytes::from_static(b"backfill")))
		.unwrap();
	group.finish().unwrap();
	pending.await.unwrap();

	// The backfill serves by key, but never in arrival order.
	assert!(consumer.peek_group(1).is_some());
	let index = Cell::new(0);
	let window = {
		let state = producer.state.read();
		Window::new(&replay().ranges, None, &*state)
	};
	let mut keys = Vec::new();
	let walked = producer.state.read().poll_arrivals(&index, 0, &window, &mut keys);
	assert!(matches!(walked, Poll::Ready(Ok(true))), "{walked:?}");
	assert_eq!(keys, [0, 2]);
	// A reader takes it as the fill answer for the group the feed gave up, as it would
	// have asked a fill for it, and the stale arrival entry adds nothing.
	let mut subscriber = producer.subscribe(replay());
	let mut read: Vec<_> = (0..3).map(|_| subscriber.assert_group().start).collect();
	read.sort();
	assert_eq!(read, [0, 1, 2]);
	subscriber.assert_no_group();
}

/// An expired backfill can't hide behind a refreshed one: the eviction-order
/// expiry scans a bounded prefix instead of stopping at the first fresh entry.
#[kio::test]
#[cfg(feature = "async")]
async fn expired_backfill_behind_refreshed_reclaimed() {
	let (producer, _pool) = pooled_producer(1 << 40);
	let dynamic = producer.requests();
	let consumer = producer.consume();

	producer.create_empty(5u64.into()).unwrap().finish().unwrap();
	for key in [2u64, 3u64] {
		let pending = consumer.fetch_group(key, None);
		let req = dynamic
			.requested_fill_group()
			.now_or_never()
			.expect("should not block")
			.unwrap();
		let mut group = req.accept(Info::timed()).unwrap().expect("a fresh group");
		group
			.write_frame(Frame::new(group.key_time(), bytes::Bytes::from(vec![0u8; 100])))
			.unwrap();
		group.finish().unwrap();
		pending.await.unwrap();
	}

	// Keep seq 2 fresh while seq 3 (behind it in eviction order) expires.
	elapse(&producer, cache::DEFAULT_EXPIRY / 2 + Duration::from_secs(1));
	consumer.fetch_group(2, None).await.unwrap();
	elapse(&producer, cache::DEFAULT_EXPIRY / 2 + Duration::from_secs(1));
	producer.create_empty(6u64.into()).unwrap().finish().unwrap();

	let consumer = producer.consume();
	assert!(consumer.peek_group(2).is_some(), "refreshed backfill survives");
	assert!(consumer.peek_group(3).is_none(), "expired backfill is reclaimed");
}

/// A FETCH hit within the same coarse clock tick still protects the group: the
/// read outranks the writes at that tick, so it reads strictly newer than the mean.
#[kio::test]
#[cfg(feature = "async")]
async fn same_tick_fetch_protects() {
	// No time advances at all: every timestamp lands in the same tick.
	let (mut producer, _pool) = pooled_producer(FETCH_REFRESH_CAPACITY);
	let consumer = producer.consume();

	finished_group(&mut producer, FETCH_REFRESH_PAYLOAD); // seq 0
	finished_group(&mut producer, FETCH_REFRESH_PAYLOAD); // seq 1
	finished_group(&mut producer, FETCH_REFRESH_PAYLOAD); // seq 2

	consumer.fetch_group(0, None).await.unwrap();

	finished_group(&mut producer, FETCH_REFRESH_PAYLOAD); // seq 3
	finished_group(&mut producer, FETCH_REFRESH_PAYLOAD); // seq 4

	assert!(consumer.peek_group(0).is_some(), "same-tick refresh protects");
	assert!(consumer.peek_group(1).is_none(), "the unread group dies instead");
}

/// A refetched group that reclaims max_key is the live edge again: it must
/// not re-enter the eviction order, or memory pressure could evict the newest
/// content.
#[kio::test]
#[cfg(feature = "async")]
async fn refetched_latest_stays_protected() {
	let (producer, _pool) = pooled_producer(10_000);
	let dynamic = producer.requests();
	let consumer = producer.consume();

	let straggler = producer.append_next().unwrap(); // seq 0

	// The publisher aborts its own latest group; the key stays at the live edge.
	let latest = producer.append_next().unwrap(); // seq 1
	latest.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();

	// Re-fetch it: the replacement takes over max_key.
	let pending = consumer.fetch_group(1, None);
	let req = dynamic
		.requested_fill_group()
		.now_or_never()
		.expect("should not block")
		.unwrap();
	let mut group = req.accept(Info::timed()).unwrap().expect("a fresh group");
	group
		.write_frame(Frame::new(group.key_time(), bytes::Bytes::from(vec![0u8; 1000])))
		.unwrap();
	group.finish().unwrap();
	pending.await.unwrap();

	// The refetched latest is protected by omission: it has no entry in the
	// eviction order, so no amount of debt can select it.
	{
		let state = producer.state.read();
		assert!(state.lookup.contains_key(&1), "refetched group is cached");
		assert!(
			state.eviction.order.iter().all(|(key, _)| *key != 1),
			"the live edge must not be an eviction candidate"
		);
	}
	drop(straggler);
}

/// An evicted group is a cache miss, so a fetch re-fetches it and the accepted
/// replacement serves the key again (not `Error::Duplicate`).
#[kio::test]
#[cfg(feature = "async")]
async fn eviction_allows_refetch() {
	let (mut producer, _pool) = pooled_producer(10_000);
	let dynamic = producer.requests();

	finished_group(&mut producer, 10_000); // seq 0
	finished_group(&mut producer, 10_000); // seq 1: demotes seq 0
	finished_group(&mut producer, 10_000); // seq 2: pays by evicting seq 0

	let consumer = producer.consume();
	assert!(consumer.peek_group(0).is_none());
	let pending = consumer.fetch_group(0, None);

	let req = dynamic
		.requested_fill_group()
		.now_or_never()
		.expect("should not block")
		.unwrap();
	assert_eq!(req.key(), 0);

	let mut group = req.accept(Info::timed()).unwrap().expect("a fresh group");
	group
		.write_frame(Frame::new(group.key_time(), bytes::Bytes::from_static(b"refetched")))
		.unwrap();
	group.finish().unwrap();

	let mut group = pending.await.unwrap();
	assert_eq!(&group.read_frame().await.unwrap().unwrap().payload[..], b"refetched");
}

/// An aborted group is dead whatever frame it starts at: the key is claimable
/// again, and a cache lookup misses rather than handing back a slot that can no
/// longer serve it.
///
/// The abort and the group's first frame decide this together, so they are read
/// under one guard. Read separately, the abort can land between them and the slot
/// answers as a live duplicate on the strength of an offset it only still has
/// because it died. That interleaving is what the single guard rules out; this
/// pins the committed semantics it has to preserve.
#[test]
fn an_aborted_group_releases_its_key() {
	let producer = track_producer("test", Info::timed());
	let consumer = producer.consume();

	let mut group = producer.create_empty(group::Info { start: 3 }).unwrap();
	group
		.write_frame(Frame::new(group.key_time(), bytes::Bytes::from_static(b"head")))
		.unwrap();

	// While it lives the slot answers, so a claim of the key is left out.
	assert!(producer.claim_empty(group::Info { start: 3 }).unwrap().is_none());
	assert!(consumer.peek_group(3).is_some());

	group.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();

	assert!(consumer.peek_group(3).is_none(), "an aborted slot is a cache miss");
	producer
		.claim_empty(group::Info { start: 3 })
		.unwrap()
		.expect("an aborted slot releases its key")
		.finish()
		.unwrap();
}

/// A plain create replaces a live group holding its start: readers take the new one,
/// and a reader already draining the old one keeps it.
#[test]
#[cfg(feature = "async")]
fn create_group_replaces_a_held_start() {
	let producer = track_producer("test", Info::timed());
	let consumer = producer.consume();

	let mut old = producer.create_empty(group::Info { start: 3 }).unwrap();
	old.write_frame(Frame::new(old.key_time(), bytes::Bytes::from_static(b"old")))
		.unwrap();
	let mut draining = consumer.peek_group(3).expect("the old group answers");

	let mut new = producer.create_empty(group::Info { start: 3 }).unwrap();
	new.write_frame(Frame::new(new.key_time(), bytes::Bytes::from_static(b"new")))
		.unwrap();
	new.finish().unwrap();
	old.finish().unwrap();

	let mut group = consumer.peek_group(3).expect("the new group answers");
	let frame = group.read_frame().now_or_never().unwrap().unwrap().unwrap();
	assert_eq!(&frame.payload[..], b"new");
	let frame = draining.read_frame().now_or_never().unwrap().unwrap().unwrap();
	assert_eq!(&frame.payload[..], b"old");
}

/// Lowering the floor re-offers what the arrival walk could have read, a live group
/// before its first frame, and owes a fetched one as cached backfill. Only the walked
/// groups count as unread for a copy handing over.
#[kio::test]
#[cfg(feature = "async")]
async fn a_lowered_floor_reoffers_live_groups_and_owes_fetched_ones() {
	let (producer, _pool) = pooled_producer(1 << 40);
	let dynamic = producer.requests();
	let consumer = producer.consume();
	producer.create_empty(5u64.into()).unwrap().finish().unwrap();
	let mut subscriber = producer.subscribe(replay().with_range(5..));
	assert_eq!(subscriber.assert_group().start, 5);

	let pending = consumer.fetch_group(2, None);
	let req = dynamic
		.requested_fill_group()
		.now_or_never()
		.expect("should not block")
		.unwrap();
	let mut fetched = req.accept(Info::timed()).unwrap().expect("a fresh group");
	fetched
		.write_frame(Frame::new(fetched.key_time(), bytes::Bytes::from_static(b"backfill")))
		.unwrap();
	fetched.finish().unwrap();
	pending.await.unwrap();
	let _frameless = producer.create_empty(group::Info { start: 3 }).unwrap();

	subscriber.update(replay().with_range(0..)).unwrap();
	assert_eq!(subscriber.assert_group().start, 3, "offered before its first frame");
	assert_eq!(subscriber.assert_group().start, 2, "cached backfill is owed");
	subscriber.assert_no_group();

	// A cursor floor lowered before the next read counts only walked groups as unread.
	let mut lowered = producer.subscribe(replay());
	lowered.set_range(5..);
	assert_eq!(lowered.assert_group().start, 5);
	lowered.set_range(0..);
	let delivered = super::super::delivered::Delivered::default();
	let unread = Unread {
		start: 0,
		end: Some(3),
		delivered: &delivered,
	};
	assert!(!lowered.has_unread_group(&unread), "the fetched group 2 is not unread");
}

/// A group another reader's fill cached is owed to a subscriber whose window holds it,
/// as its own fill's answer would be, though the arrival walk never reaches it: a warm
/// cache serves what a cold one fills.
#[kio::test]
#[cfg(feature = "async")]
async fn cached_backfill_is_owed_to_a_subscriber() {
	let (producer, _pool) = pooled_producer(1 << 40);
	producer.received();
	let dynamic = producer.requests();
	let consumer = producer.consume();

	// The publisher starts at seq 5; earlier groups exist only upstream.
	producer.create_empty(5u64.into()).unwrap().finish().unwrap();
	producer.create_empty(6u64.into()).unwrap().finish().unwrap();

	// Fetch the gap: it lands in the cache and resolves the fetch...
	let pending = consumer.fetch_group(2, None);
	let req = dynamic
		.requested_fill_group()
		.now_or_never()
		.expect("should not block")
		.unwrap();
	let mut group = req.accept(Info::timed()).unwrap().expect("a fresh group");
	group
		.write_frame(Frame::new(group.key_time(), bytes::Bytes::from_static(b"backfill")))
		.unwrap();
	group.finish().unwrap();
	let mut fetched = pending.await.unwrap();
	assert_eq!(&fetched.read_frame().await.unwrap().unwrap().payload[..], b"backfill");
	assert!(consumer.peek_group(2).is_some(), "backfill is cached for later fetches");

	// ...and a subscriber reads it beside the live groups, asking no fill of its own.
	let mut subscriber = producer.subscribe(replay());
	let mut read: Vec<_> = (0..3).map(|_| subscriber.assert_group().start).collect();
	read.sort_unstable();
	assert_eq!(read, [2, 5, 6]);
	subscriber.assert_no_group();

	// A bounded read of it alone ends once it took it.
	let mut bounded = producer.subscribe(replay().with_range(2..3));
	assert_eq!(read_now(&mut bounded, false), Some(Some(2)));
	assert_eq!(read_now(&mut bounded, false), Some(None));
	assert!(
		dynamic.requested_fill_group().now_or_never().is_none(),
		"the cache answered both reads"
	);
}

/// The feed's copy of a group a fetch cached first takes the slot, so a subscriber reads
/// it, while the fetch's reader keeps its own copy, abandoned or not.
#[kio::test]
#[cfg(feature = "async")]
async fn the_feed_takes_a_group_a_fetch_cached_first() {
	let (producer, _pool) = pooled_producer(1 << 40);
	producer.received();
	let dynamic = producer.requests();
	let consumer = producer.consume();
	let mut subscriber = producer.subscribe(Subscription::default().with_ranges([Range::ALL]));

	let pending = consumer.fetch_group(0, None);
	let req = dynamic
		.requested_fill_group()
		.now_or_never()
		.expect("should not block")
		.unwrap();
	let mut fetching = req.accept(Info::timed()).unwrap().expect("a fresh group");
	fetching
		.write_frame(Frame::new(fetching.key_time(), bytes::Bytes::from_static(b"snapshot")))
		.unwrap();
	let mut fetched = pending.await.unwrap();
	subscriber.assert_no_group();

	let Ok(Received::Group(mut live)) = producer.create_group_at(0u64.into(), 0, 0..0) else {
		panic!("the feed takes the slot");
	};
	live.write_frame(Frame::new(live.key_time(), bytes::Bytes::from_static(b"snapshot")))
		.unwrap();
	let mut group = subscriber.assert_group();
	assert_eq!(group.start, 0);
	assert_eq!(&group.read_frame().await.unwrap().unwrap().payload[..], b"snapshot");
	assert_eq!(&fetched.read_frame().await.unwrap().unwrap().payload[..], b"snapshot");

	// The fetch giving up never cuts the group short for the subscriber.
	drop(fetched);
	fetching.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
	live.finish().unwrap();
	assert!(group.read_frame().await.unwrap().is_none());
	assert!(matches!(
		producer.create_group_at(0u64.into(), 0, 0..0),
		Err(Error::Duplicate)
	));
}

/// Fetched backfill isn't in arrival order, so it ages out through the eviction
/// order instead of lingering until the track closes.
#[kio::test]
#[cfg(feature = "async")]
async fn expired_backfill_reclaimed() {
	let (producer, pool) = pooled_producer(1 << 40);
	let dynamic = producer.requests();
	let consumer = producer.consume();

	producer.create_empty(5u64.into()).unwrap().finish().unwrap();

	// Serve a backfill fetch for an old key.
	let pending = consumer.fetch_group(2, None);
	let req = dynamic
		.requested_fill_group()
		.now_or_never()
		.expect("should not block")
		.unwrap();
	let mut group = req.accept(Info::timed()).unwrap().expect("a fresh group");
	group
		.write_frame(Frame::new(group.key_time(), bytes::Bytes::from(vec![0u8; 1000])))
		.unwrap();
	group.finish().unwrap();
	pending.await.unwrap();
	let used = pool.used();

	// Age past the pool's LRU window; the next write reclaims the backfill.
	elapse(&producer, cache::DEFAULT_EXPIRY + Duration::from_secs(1));
	producer.create_empty(6u64.into()).unwrap().finish().unwrap();

	assert!(consumer.peek_group(2).is_none(), "expired backfill is reclaimed");
	assert!(pool.used() < used, "its bytes are released");
}

/// Append a finished group of a 3 byte first frame and a `delta` byte delta.
fn refresh_group(producer: &Producer, delta: usize) {
	let mut group = producer.append_next().unwrap();
	group
		.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), &b"key"[..]))
		.unwrap();
	if delta > 0 {
		group
			.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), vec![0u8; delta]))
			.unwrap();
	}
	group.finish().unwrap();
}

/// Poll `demand` for a change without waiting.
fn wanted_changed(demand: &mut Demand) -> Option<bool> {
	match demand.poll_wanted_changed(&kio::Waiter::noop()) {
		Poll::Ready(res) => Some(res.unwrap()),
		Poll::Pending => None,
	}
}

/// Whether `demand` asks for a new group now.
fn refreshing(demand: &Demand) -> bool {
	match demand.poll_refresh(&kio::Waiter::noop()) {
		Poll::Ready(res) => {
			res.unwrap();
			true
		}
		Poll::Pending => false,
	}
}

/// The first consumer of a track with no group asks for one, and nobody wants it once
/// the last one leaves.
#[test]
fn wanted_follows_the_first_consumer() {
	let producer = track_producer("test", Info::default().with_refresh(Refresh::default().with_ratio(1)));
	let mut demand = producer.demand();
	assert!(!demand.wanted());
	assert!(!refreshing(&demand), "nobody asks");
	assert_eq!(wanted_changed(&mut demand), Some(false), "the first call reports");
	assert_eq!(wanted_changed(&mut demand), None, "then only changes");

	let subscriber = producer.subscribe(None);
	assert!(demand.wanted());
	assert!(refreshing(&demand), "the first group");
	assert_eq!(wanted_changed(&mut demand), Some(true));
	refresh_group(&producer, 0);
	assert!(!refreshing(&demand), "the group answered it");
	drop(subscriber);
	assert!(!demand.wanted());
	assert_eq!(wanted_changed(&mut demand), Some(false));
}

/// A join reads the newest group, and once its bytes after the first frame exceed the
/// ratio times the first frame it also wants the group after the newest. The cached group
/// is served either way: refresh is a request, not a hold.
#[test]
fn a_join_over_the_ratio_wants_a_new_group() {
	for (delta, wanted) in [(0, 0), (3, 0), (4, 1)] {
		let producer = track_producer("test", Info::default().with_refresh(Refresh::default().with_ratio(1)));
		refresh_group(&producer, delta);
		let mut subscriber = producer.subscribe(None);
		assert_eq!(producer.demand().wanted_start(), Some(wanted), "{delta} byte delta");
		assert_eq!(subscriber.assert_group().start, 0, "{delta} byte delta");
	}
}

/// A handed-out group keeps its track wanted once its subscription leaves, until a
/// reader reads its end: a finished group owes nothing more, even while still held.
#[test]
fn a_group_read_keeps_its_track_wanted_until_its_end() {
	let producer = track_producer("test", Info::timed());
	let mut subscriber = producer.subscribe(None);
	let mut writing = producer.append_next().unwrap();
	writing
		.write_frame(Frame::new(writing.key_time(), &b"key"[..]))
		.unwrap();
	let mut group = subscriber.assert_group();
	let other = group.clone();
	drop(subscriber);
	assert_eq!(producer.demand().wanted_start(), Some(0), "the group is read");

	writing.finish().unwrap();
	assert_eq!(producer.demand().wanted_start(), Some(0), "not read to its end yet");
	let waiter = kio::Waiter::noop();
	assert!(matches!(group.poll_read_frame(&waiter), Poll::Ready(Ok(Some(_)))));
	assert!(matches!(group.poll_read_frame(&waiter), Poll::Ready(Ok(None))));
	assert!(!producer.demand().wanted(), "a clone reading the end ends it for all");
	drop(other);
}

/// A reader stopping at its range cap has not reached the group's end: the group is
/// still open, so it keeps its track wanted for the others and for a raised cap.
#[test]
fn a_range_cap_is_not_the_groups_end() {
	let producer = track_producer("test", Info::timed());
	let mut subscriber = producer.subscribe(None);
	let mut writing = producer.append_next().unwrap();
	writing
		.write_frame(Frame::new(writing.key_time(), &b"key"[..]))
		.unwrap();
	let group = subscriber.assert_group();
	let mut capped = group.clone().with_range(..1);
	drop(subscriber);

	let waiter = kio::Waiter::noop();
	assert!(matches!(capped.poll_read_frame(&waiter), Poll::Ready(Ok(Some(_)))));
	assert!(matches!(capped.poll_read_frame(&waiter), Poll::Ready(Ok(None))));
	assert!(matches!(capped.poll_finished(&waiter), Poll::Ready(Ok(1))));
	assert_eq!(
		producer.demand().wanted_start(),
		Some(0),
		"the cap is not the group's end"
	);
	drop(group);
	let producer = producer
		.abort_unwanted(Error::Stream(StreamError::Cancel))
		.expect_err("the capped reader can raise its cap");

	writing
		.write_frame(Frame::new(writing.key_time(), &b"delta"[..]))
		.unwrap();
	let mut capped = capped.with_range(..);
	assert!(matches!(capped.poll_read_frame(&waiter), Poll::Ready(Ok(Some(_)))));
	writing.finish().unwrap();
	assert!(matches!(capped.poll_read_frame(&waiter), Poll::Ready(Ok(None))));
	assert_eq!(producer.demand().wanted_start(), None, "read to the group's end");
}

/// A fetched group keeps its track wanted after the fetch resolved, while it is read.
#[test]
#[cfg(feature = "async")]
fn a_fetched_group_keeps_its_track_wanted() {
	let producer = track_producer("test", Info::timed());
	let mut writing = producer.append_next().unwrap();
	writing
		.write_frame(Frame::new(writing.key_time(), &b"key"[..]))
		.unwrap();
	let group = producer
		.consume()
		.fetch_group(0, None)
		.now_or_never()
		.expect("cached")
		.unwrap();
	assert_eq!(producer.demand().wanted_start(), Some(0));
	drop(group);
	assert_eq!(producer.demand().wanted_start(), None);
}

/// Joins while a request is pending ask for the same group, so the publisher hears it
/// once. The group reaching it leaves nothing pending, and only a join over the ratio of
/// that group asks again.
#[test]
fn joins_coalesce_until_the_group_lands() {
	let producer = track_producer("test", Info::default().with_refresh(Refresh::default().with_ratio(1)));
	let demand = producer.demand();
	refresh_group(&producer, 4);
	let _a = producer.subscribe(None);
	assert_eq!(demand.asked(), Some(1));
	let _b = producer.subscribe(None);
	assert_eq!(demand.asked(), Some(1), "coalesced");

	refresh_group(&producer, 0);
	assert_eq!(demand.asked(), None, "group 1 answers it");
	let _c = producer.subscribe(None);
	assert_eq!(demand.asked(), None, "group 1 is under the ratio");

	refresh_group(&producer, 4);
	let _d = producer.subscribe(None);
	assert_eq!(demand.asked(), Some(3));
	assert!(refreshing(&demand));
}

/// A track without a ratio never asks for a group on a join.
#[test]
fn joins_without_refresh_ask_nothing() {
	let producer = track_producer("test", Info::default());
	refresh_group(&producer, 1000);
	let _subscriber = producer.subscribe(None);
	assert_eq!(producer.demand().wanted_start(), Some(0));
}

/// Only a join at the live edge counts: a subscription resuming from a fixed group
/// already has the newest group's start.
#[test]
fn a_fixed_start_is_no_join() {
	let producer = track_producer("test", Info::default().with_refresh(Refresh::default().with_ratio(1)));
	refresh_group(&producer, 4);
	let _subscriber = producer.subscribe(Subscription::default().with_range(0..));
	assert_eq!(producer.demand().wanted_start(), Some(0));
}

/// The demand reports the track's closure as its abort reason.
#[test]
fn wanted_changed_errors_once_closed() {
	let producer = track_producer("test", Info::default());
	let mut demand = producer.demand();
	producer.abort(Error::Stream(StreamError::Cancel)).unwrap();
	assert!(matches!(
		demand.poll_wanted_changed(&kio::Waiter::noop()),
		Poll::Ready(Err(Error::Stream(StreamError::Cancel)))
	));
	assert_eq!(demand.wanted_start(), None);
}

/// A refresh on a track with only a ratio is judged like a join: under the ratio it asks
/// nothing, over it the group past the newest.
#[test]
fn a_refresh_without_an_interval_is_judged_by_the_ratio() {
	let producer = track_producer("test", Info::default().with_refresh(Refresh::default().with_ratio(1)));
	let subscriber = producer.subscribe(None);
	refresh_group(&producer, 3);
	assert!(sent(&mut subscriber.refresh()), "nothing to send");
	assert_eq!(producer.demand().asked(), None);
	refresh_group(&producer, 4);
	let _refresh = subscriber.refresh();
	assert_eq!(producer.demand().asked(), Some(2));
}

/// A track that does not refresh never asks, however a reader asks.
#[test]
fn a_refresh_without_opting_in_asks_nothing() {
	let producer = track_producer("test", Info::default());
	let subscriber = producer.subscribe(None);
	refresh_group(&producer, 0);
	assert!(sent(&mut subscriber.refresh()), "nothing to send");
	elapse(&producer, Duration::from_secs(3600));
	assert!(!refreshing(&producer.demand()));
}

/// The interval caps how often a one-frame track makes groups: a request asks at once
/// when the newest group is old enough, and otherwise waits until it is, then asks once
/// however many readers asked meanwhile. A group landing first answers it.
#[test]
fn an_interval_defers_a_refresh_until_the_newest_group_is_old_enough() {
	let interval = Duration::from_secs(5);
	let info = Info::default().with_refresh(Refresh::default().with_interval(interval));
	let producer = track_producer("test", info);
	let demand = producer.demand();
	let subscriber = producer.subscribe(None);
	elapse(&producer, Duration::ZERO);
	assert!(refreshing(&demand), "the first group needs no interval");
	refresh_group(&producer, 0);
	assert!(!refreshing(&demand));

	elapse(&producer, Duration::from_secs(2));
	let _refresh = subscriber.refresh();
	let late = producer.subscribe(None);
	assert!(!refreshing(&demand), "deferred, not dropped");
	elapse(&producer, Duration::from_secs(2));
	assert!(!refreshing(&demand), "still within the interval");
	elapse(&producer, Duration::from_secs(1));
	assert!(refreshing(&demand), "due once the newest group is the interval old");
	assert_eq!(demand.asked(), Some(1), "one group for every request");
	refresh_group(&producer, 0);
	assert!(!refreshing(&demand), "the new group answers every request");

	// A request made long after the newest group asks at once.
	elapse(&producer, Duration::from_secs(60));
	let _late = late.refresh();
	assert!(refreshing(&demand));
	refresh_group(&producer, 0);

	// A group landing while a request waits answers it.
	let _refresh = subscriber.refresh();
	refresh_group(&producer, 0);
	elapse(&producer, interval);
	assert!(!refreshing(&demand), "the landed group answered it");
}

/// A deferred refresh wakes the publisher parked on it once it comes due.
#[test]
fn a_deferred_refresh_wakes_the_publisher() {
	let interval = Duration::from_secs(5);
	let info = Info::default().with_refresh(Refresh::default().with_interval(interval));
	let producer = track_producer("test", info);
	let demand = producer.demand();
	let subscriber = producer.subscribe(None);
	elapse(&producer, Duration::ZERO);
	refresh_group(&producer, 0);
	let _refresh = subscriber.refresh();

	struct Count(std::sync::atomic::AtomicUsize);
	impl std::task::Wake for Count {
		fn wake(self: Arc<Self>) {
			self.wake_by_ref();
		}
		fn wake_by_ref(self: &Arc<Self>) {
			self.0.fetch_add(1, Ordering::SeqCst);
		}
	}
	let count = Arc::new(Count(std::sync::atomic::AtomicUsize::new(0)));
	let waiter = kio::Waiter::new(std::task::Waker::from(count.clone()));
	assert!(demand.poll_refresh(&waiter).is_pending());
	elapse(&producer, Duration::from_secs(4));
	assert_eq!(count.0.load(Ordering::SeqCst), 0, "not due yet");
	elapse(&producer, Duration::from_secs(1));
	assert!(count.0.load(Ordering::SeqCst) > 0, "woken when due");
	assert!(demand.poll_refresh(&waiter).is_ready());
}

/// With both, a join must outweigh the ratio, while a refresh needs only the interval.
#[test]
fn a_refresh_skips_the_ratio_when_an_interval_is_declared() {
	let refresh = Refresh::default().with_ratio(1).with_interval(Duration::from_secs(1));
	let producer = track_producer("test", Info::default().with_refresh(refresh));
	let demand = producer.demand();
	let subscriber = producer.subscribe(None);
	elapse(&producer, Duration::ZERO);
	refresh_group(&producer, 0);
	elapse(&producer, Duration::from_secs(1));
	let _join = producer.subscribe(None);
	assert!(!refreshing(&demand), "a join under the ratio asks nothing");
	let _refresh = subscriber.refresh();
	assert!(refreshing(&demand), "a refresh asks");
}

/// Whether `refresh` resolved, without waiting.
fn sent(refresh: &mut Refreshing) -> bool {
	match refresh.poll(&kio::Waiter::noop()) {
		Poll::Ready(res) => {
			res.unwrap();
			true
		}
		Poll::Pending => false,
	}
}

/// A one-frame track whose refresh interval is 5s, with a subscriber, and a group made at
/// time zero.
fn interval_track() -> (Producer, Subscriber) {
	let info = Info::default().with_refresh(Refresh::default().with_interval(Duration::from_secs(5)));
	let producer = track_producer("test", info);
	let subscriber = producer.subscribe(None);
	elapse(&producer, Duration::ZERO);
	refresh_group(&producer, 0);
	(producer, subscriber)
}

/// A refresh resolves once it is sent: after the interval, when the publisher reads it.
/// Every caller in one interval window shares the one request and resolves with it.
#[test]
fn concurrent_refreshes_resolve_once_the_request_is_sent() {
	let (producer, subscriber) = interval_track();
	let demand = producer.demand();
	let mut first = subscriber.refresh();
	elapse(&producer, Duration::from_secs(2));
	let mut second = subscriber.refresh();
	let other = producer.subscribe(None);
	let mut third = other.ordered().control().refresh();
	assert!(!sent(&mut first) && !sent(&mut second) && !sent(&mut third), "deferred");

	elapse(&producer, Duration::from_secs(3));
	assert!(!sent(&mut first), "due, but nothing has read it");
	assert!(refreshing(&demand), "the publisher reads it");
	assert!(
		sent(&mut first) && sent(&mut second) && sent(&mut third),
		"one send resolves all"
	);
	assert!(
		sent(&mut subscriber.refresh()),
		"a later caller joins the request already sent"
	);
	assert_eq!(demand.asked(), Some(1), "one group answers them all");
}

/// A resolved refresh wakes its caller.
#[test]
#[cfg(feature = "async")]
fn a_sent_refresh_wakes_its_caller() {
	let (producer, subscriber) = interval_track();
	let refresh = subscriber.refresh();
	let mut task = std::pin::pin!(refresh);
	let waker = std::task::Waker::noop();
	let mut cx = std::task::Context::from_waker(waker);
	assert!(task.as_mut().poll(&mut cx).is_pending());
	elapse(&producer, Duration::from_secs(5));
	assert!(refreshing(&producer.demand()));
	assert!(matches!(task.as_mut().poll(&mut cx), Poll::Ready(Ok(()))));
}

/// Dropping the last caller's refresh before it is sent withdraws the request, but not
/// one another caller still waits on, one a join also made, or one already sent.
#[test]
fn dropping_a_refresh_withdraws_an_unsent_request() {
	let (producer, subscriber) = interval_track();
	let demand = producer.demand();
	drop(subscriber.refresh());
	elapse(&producer, Duration::from_secs(5));
	assert!(!refreshing(&demand), "withdrawn while deferred");

	// Due, but not yet read.
	drop(subscriber.refresh());
	assert!(!refreshing(&demand), "withdrawn while due");

	let kept = subscriber.refresh();
	drop(subscriber.refresh());
	assert!(refreshing(&demand), "another caller keeps it");
	drop(kept);
	assert!(refreshing(&demand), "sent, so it stays sent");
	refresh_group(&producer, 0);

	let refresh = subscriber.refresh();
	let _join = producer.subscribe(None);
	drop(refresh);
	elapse(&producer, Duration::from_secs(5));
	assert!(refreshing(&demand), "the join's request stays");
}

/// A refresh resolves without sending anything when a group answers it first, and
/// errors when the track closes first.
#[test]
fn a_refresh_ends_with_the_group_or_the_track() {
	let (producer, subscriber) = interval_track();
	let mut refresh = subscriber.refresh();
	refresh_group(&producer, 0);
	assert!(sent(&mut refresh), "the landed group answered it");

	let mut refresh = subscriber.refresh();
	producer.abort(Error::Stream(StreamError::Cancel)).unwrap();
	assert!(matches!(
		refresh.poll(&kio::Waiter::noop()),
		Poll::Ready(Err(Error::Stream(StreamError::Cancel)))
	));
}

/// A front reader's pending refresh outlives the copy it asked: once that copy closes
/// while the logical track is open, it asks the copy the route serves next, and resolves
/// when that one is sent. Only the logical track closing rejects it. The same holds
/// through a chain of fronts, where the switch happens on the inner one.
#[test]
fn a_front_refresh_moves_to_the_next_copy() {
	let info = Info::default().with_refresh(Refresh::default().with_interval(Duration::from_secs(5)));
	let copy = || {
		let copy = track_producer("test", info.clone());
		elapse(&copy, Duration::ZERO);
		refresh_group(&copy, 0);
		copy
	};
	let front = || {
		let routes = super::super::resume::Producer::new();
		let logical = Request::new(Arc::new(broadcast::Info::default()), "test")
			.routes(routes.consume())
			.accept(info.clone());
		(routes, logical)
	};
	for chained in [false, true] {
		let (routes, logical) = front();
		// The front whose route switches: the outer one's own, or the one it serves from.
		let (routes, _inner) = match chained {
			false => (routes, None),
			true => {
				let (inner_routes, inner) = front();
				routes.serve(inner.consume());
				(inner_routes, Some((routes, inner)))
			}
		};
		let first = copy();
		routes.serve(first.consume());
		let subscriber = logical.consume().subscribe(None).now_or_never().unwrap().unwrap();

		let (woken, waiter) = Flag::waiter();
		let mut refresh = subscriber.refresh();
		assert!(refresh.poll(&waiter).is_pending(), "deferred on the first copy");
		first.abort(Error::Stream(StreamError::Cancel)).unwrap();
		assert!(woken.take());
		assert!(refresh.poll(&waiter).is_pending(), "the logical track is still open");

		let second = copy();
		// Something reading the copy, so its publisher sees demand: a chained front's
		// reader subscribes only once it reads.
		let _reader = second.subscribe(None);
		routes.serve(second.consume());
		assert!(woken.take(), "the new copy wakes it");
		assert!(refresh.poll(&waiter).is_pending(), "deferred on the new copy");
		elapse(&second, Duration::from_secs(5));
		assert!(refreshing(&second.demand()), "asked of the new copy");
		assert!(sent(&mut refresh));

		refresh_group(&second, 0);
		let mut refresh = subscriber.refresh();
		assert!(refresh.poll(&waiter).is_pending());
		logical.abort(Error::Stream(StreamError::Cancel)).unwrap();
		assert!(matches!(
			refresh.poll(&waiter),
			Poll::Ready(Err(Error::Stream(StreamError::Cancel)))
		));
		assert!(
			matches!(
				subscriber.refresh().poll(&waiter),
				Poll::Ready(Err(Error::Stream(StreamError::Cancel)))
			),
			"asked after the logical track closed"
		);
	}
}

#[test]
#[cfg(feature = "async")]
fn request_and_dynamic_share_weak_track_demand() {
	let request = Request::new(Arc::new(broadcast::Info::default()), "demand");
	let dynamic = request.requests();
	let demand = request.demand();
	let consumer = request.consume();
	assert!(!demand.is_wanted(), "a bare handle is not demand");
	let query = consumer.info();
	assert!(demand.is_wanted());
	assert!(dynamic.demand().is_wanted());
	drop(query);
	assert!(!demand.is_wanted());
	let producer = request.accept(Info::timed());
	assert_eq!(producer.demand().name(), demand.name());
	drop(producer);
	drop(dynamic);
	assert!(matches!(
		demand.clone().wanted_changed().now_or_never(),
		Some(Err(Error::Dropped))
	));
}

/// Every fetch that joined a fill counts as its demand, and the last to leave
/// withdraws it.
#[test]
fn fill_demand_counts_every_joined_caller() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let consumer = producer.consume();
	let first = consumer.fetch_group(3, None);
	let second = consumer.fetch_group(3, None);
	let waiter = kio::Waiter::noop();
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("one fill for both fetches");
	};
	assert!(dynamic.poll_requested_fill(&waiter).is_pending(), "the second joined");
	assert_eq!((fill.start(), fill.end()), (Position::group(3), 4));
	assert_eq!(fill.wanted(), Some(3));
	drop(first);
	assert!(fill.poll_withdrawn(&waiter).is_pending());
	drop(second);
	assert!(fill.poll_withdrawn(&waiter).is_ready());
	assert_eq!(fill.wanted(), None);
	drop(fill);
	assert!(
		!producer.state.read().drops.map.contains_key(&3),
		"a withdrawn fill records nothing"
	);
}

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

/// A feed declared to start at group 2, with groups 2 and 3 written, read from group 0.
#[cfg(feature = "async")]
fn started_late() -> (Producer, Requests, Subscriber) {
	let mut producer = track_producer("test", Info::timed());
	producer.received();
	let dynamic = producer.requests();
	let subscriber = producer.subscribe(replay().with_range(0..));
	producer.start_at(2).unwrap();
	write_group(&producer, 2);
	write_group(&producer, 3);
	(producer, dynamic, subscriber)
}

fn write_filled(group: Result<Option<group::Producer>>, millis: u64) {
	let mut group = group.unwrap().expect("a fresh group");
	group
		.write_frame(Frame::new(Timestamp::from_millis(millis).unwrap(), &b"x"[..]))
		.unwrap();
	group.finish().unwrap();
}

#[cfg(feature = "async")]
fn drained_drops(subscriber: &mut Subscriber) -> Vec<(u64, u64)> {
	let mut dropped = Vec::new();
	while let Poll::Ready((range, _)) = subscriber.poll_drop(&kio::Waiter::noop()) {
		dropped.push((range.start, range.end));
	}
	dropped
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
	let mut producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let mut subscriber = producer.subscribe(within(Duration::from_secs(30), None));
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
	// Group 2 is as stale as the groups below it, superseded by group 3 as long ago.
	assert_eq!(next(&mut subscriber), Some(3));
	assert_eq!(drained_drops(&mut subscriber), [(0, 2)]);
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
	assert!(producer.state.read().drops.map.overlapping(&(8..10)).next().is_none());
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

/// A time start before every group held asks a fill for the group containing its time,
/// one key wide from the time and floored at 0, which no other reader joins: a handler
/// knowing only keys drops it, saying no group starts at or before the time, so the
/// reader asks no fill below the time itself: every key from there is in range. Another
/// range still asks for its own misses.
#[test]
#[cfg(feature = "async")]
fn a_time_start_before_the_cache_asks_nothing_below_it() {
	let mut producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let since = Range {
		start: crate::track::Start::Time(5),
		end: None,
		..Default::default()
	};
	let mut subscriber = producer.subscribe(
		replay()
			.with_ranges([Range::groups(0..2), since])
			.ordered(Order::Ascending),
	);
	producer.start_at(10).unwrap();
	write_group(&producer, 10);
	let waiter = kio::Waiter::noop();
	assert_eq!(
		drain_groups(&mut subscriber),
		Vec::<u64>::new(),
		"the time start waits on its fill"
	);
	let Poll::Ready(Ok(Some(start))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("the time start asks for its group");
	};
	assert_eq!((start.start(), start.floor(), start.end()), (Position::group(5), 0, 6));
	assert_eq!(start.wanted(), Some(5), "a handler knowing only keys serves the time's");
	start.drop_groups(5..6);
	drop(start);
	let mut read = drain_groups(&mut subscriber);
	let mut asked = Vec::new();
	while let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) {
		asked.push((fill.start().group, fill.end()));
		while let Some(key) = fill.wanted() {
			write_filled(fill.accept(key, None), key);
		}
		drop(fill);
		read.extend(drain_groups(&mut subscriber));
	}
	assert_eq!(asked, [(0, 2), (5, 10)], "nothing below 5 for the time start");
	assert_eq!(read, [10, 0, 1, 5, 6, 7, 8, 9]);
}

/// A time start before every group held starts at the group its fill answers, whose key
/// says where it starts, asking nothing below it; the misses past it through the time end
/// are filled.
#[test]
#[cfg(feature = "async")]
fn a_looked_up_time_range_reads_the_history() {
	let mut producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let mut subscriber = producer.subscribe(replay().with_ranges([Range {
		start: crate::track::Start::Time(5),
		end: Some(7),
		..Default::default()
	}]));
	producer.start_at(10).unwrap();
	write_group(&producer, 10);
	let waiter = kio::Waiter::noop();
	assert_eq!(
		drain_groups(&mut subscriber),
		Vec::<u64>::new(),
		"nothing reads until it is found"
	);
	let Poll::Ready(Ok(Some(start))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("the time start asks for its group");
	};
	assert_eq!(start.start().group, 5);
	let found = start.accept(5, None);
	drop(start);
	let mut read = drain_groups(&mut subscriber);
	assert_eq!(read, [5], "the group found is read at once: its key is its start");
	write_filled(found, 5);
	// The misses past the start, through the end.
	while let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) {
		while let Some(key) = fill.wanted() {
			assert!(key >= 5, "group {key} is below the looked-up start");
			write_filled(fill.accept(key, None), key);
		}
		drop(fill);
		read.extend(drain_groups(&mut subscriber));
	}
	// The misses come newest first, as the reader orders them.
	assert_eq!(read, [5, 7, 6]);
}

/// A handler that can tell which group holds a time, as from an index, answers a time
/// start with a group starting below it, down to the floor: the reader starts there and
/// asks the keys after it as misses. Below the floor is outside the fill, since the
/// cache holds a newer group at or before the time there.
#[test]
#[cfg(feature = "async")]
fn a_time_start_is_answered_by_the_group_below_it() {
	let mut producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let mut subscriber = producer.subscribe(
		replay()
			.with_ranges([Range {
				start: crate::track::Start::Time(7),
				end: Some(8),
				..Default::default()
			}])
			.ordered(Order::Ascending),
	);
	producer.start_at(10).unwrap();
	write_group(&producer, 10);
	let waiter = kio::Waiter::noop();
	assert_eq!(drain_groups(&mut subscriber), Vec::<u64>::new());
	let Poll::Ready(Ok(Some(start))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("the time start asks for its group");
	};
	assert_eq!((start.start().group, start.floor()), (7, 0));
	write_filled(start.accept(4, None), 4);
	assert!(start.accept(7, None).unwrap().is_none(), "the start is answered");
	assert_eq!(start.wanted(), None);
	drop(start);
	let mut read = drain_groups(&mut subscriber);
	let mut asked = Vec::new();
	while let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) {
		asked.push((fill.start().group, fill.end()));
		// The index says 5 through 7 hold none, as the answer did.
		fill.drop_groups(5..8);
		while let Some(key) = fill.wanted() {
			write_filled(fill.accept(key, None), key);
		}
		drop(fill);
		read.extend(drain_groups(&mut subscriber));
	}
	assert_eq!(asked, [(5, 9)]);
	assert_eq!(read, [4, 8]);

	// Past a group held below the time, the floor is past it too.
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	for key in 0..10 {
		write_group(&producer, key);
	}
	for key in 5..9 {
		evict(&producer, key);
	}
	let mut subscriber = producer.subscribe(replay().with_ranges([Range {
		start: crate::track::Start::Time(7),
		end: Some(7),
		..Default::default()
	}]));
	assert_eq!(drain_groups(&mut subscriber), Vec::<u64>::new());
	let Poll::Ready(Ok(Some(start))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("the time start asks for its group");
	};
	assert_eq!((start.start().group, start.floor()), (7, 5));
	assert!(matches!(start.accept(4, None), Err(Error::InvalidRange)));
	write_filled(start.accept(6, None), 6);
	drop(start);
	assert_eq!(drain_groups(&mut subscriber), [6]);

	// The group the floor was past evicted while the start was out, a drop still starts the
	// reader there, the group holding the time, which it asks back as a miss rather than
	// starting wherever the groups still held say.
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	for key in 0..10 {
		write_group(&producer, key);
	}
	for key in 5..9 {
		evict(&producer, key);
	}
	let mut subscriber = producer.subscribe(replay().with_ranges([Range {
		start: crate::track::Start::Time(7),
		end: Some(7),
		..Default::default()
	}]));
	assert_eq!(drain_groups(&mut subscriber), Vec::<u64>::new());
	let Poll::Ready(Ok(Some(start))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("the time start asks for its group");
	};
	assert_eq!(start.floor(), 5);
	evict(&producer, 4);
	// The index says 4 holds the time, below the floor: nothing from 5 does.
	start.drop_groups(5..8);
	drop(start);
	assert_eq!(drain_groups(&mut subscriber), Vec::<u64>::new());
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("the start's group is a miss");
	};
	assert_eq!((fill.start().group, fill.floor()), (4, 4), "a miss, not the time again");
	write_filled(fill.accept(4, None), 4);
	fill.drop_groups(5..8);
	drop(fill);
	assert_eq!(drain_groups(&mut subscriber), [4]);
}

/// A time in the pause past an evicted whole group starts where it would with that group
/// cached: the handler answers with the group, the reader waits for it to end, and its End
/// places the time past it, so the group is never read, even once the cache let the answer
/// go before the reader took it.
#[test]
#[cfg(feature = "async")]
fn a_looked_up_group_ending_before_the_time_starts_past_it() {
	for (cached, evicted) in [(true, false), (false, false), (false, true)] {
		let producer = track_producer("test", Info::timed());
		let dynamic = producer.requests();
		let append = |start: u64, end: u64| {
			let mut group = producer.append_empty(Timestamp::from_millis(start).unwrap()).unwrap();
			group
				.write_frame(Frame::new(Timestamp::from_millis(start).unwrap(), &b"x"[..]))
				.unwrap();
			drop(group.finish_at(end).unwrap());
		};
		append(0, 400);
		append(1000, 1400);
		append(3000, 3400);
		if !cached {
			evict(&producer, 1000);
		}
		let mut subscriber = producer.subscribe(
			replay()
				.with_ranges([Range {
					start: crate::track::Start::Time(1700),
					end: None,
					..Default::default()
				}])
				.ordered(Order::Ascending),
		);
		let waiter = kio::Waiter::noop();
		if !cached {
			assert_eq!(drain_groups(&mut subscriber), Vec::<u64>::new());
			let Poll::Ready(Ok(Some(start))) = dynamic.poll_requested_fill(&waiter) else {
				panic!("the time start asks for its group");
			};
			// From 0's End, where a group may start.
			assert_eq!((start.start().group, start.floor()), (1700, 400));
			let mut group = start.accept(1000, None).unwrap().expect("a fresh group");
			group
				.write_frame(Frame::new(Timestamp::from_millis(1000).unwrap(), &b"x"[..]))
				.unwrap();
			assert_eq!(drain_groups(&mut subscriber), Vec::<u64>::new(), "waits for its End");
			drop(group.finish_at(1400).unwrap());
			drop(start);
			if evicted {
				evict(&producer, 1000);
			}
		}
		assert_eq!(
			drain_groups(&mut subscriber),
			[3000],
			"cached: {cached}, evicted: {evicted}"
		);
		assert_eq!(
			subscriber.resolved_range(0).map(|resolved| resolved.start),
			Some(1400),
			"cached: {cached}, evicted: {evicted}"
		);
	}
}

/// A looked-up group aborting before it reaches the time proves nothing of where it ends, so
/// the read fails rather than start at it: a refill may yet show it ended before the time.
#[test]
#[cfg(feature = "async")]
fn a_looked_up_group_aborting_before_the_time_fails_the_read() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	for (start, end) in [(0, 400), (1000, 1400), (3000, 3400)] {
		let mut group = producer.append_empty(Timestamp::from_millis(start).unwrap()).unwrap();
		group
			.write_frame(Frame::new(Timestamp::from_millis(start).unwrap(), &b"x"[..]))
			.unwrap();
		drop(group.finish_at(end).unwrap());
	}
	evict(&producer, 1000);
	let mut subscriber = producer.subscribe(
		replay()
			.with_ranges([Range {
				start: crate::track::Start::Time(1700),
				end: None,
				..Default::default()
			}])
			.ordered(Order::Ascending),
	);
	let waiter = kio::Waiter::noop();
	assert_eq!(drain_groups(&mut subscriber), Vec::<u64>::new());
	let Poll::Ready(Ok(Some(start))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("the time start asks for its group");
	};
	let mut group = start.accept(1000, None).unwrap().expect("a fresh group");
	group
		.write_frame(Frame::new(Timestamp::from_millis(1000).unwrap(), &b"x"[..]))
		.unwrap();
	drop(start);
	assert!(subscriber.poll_recv_group(&waiter).is_pending(), "waits for its End");
	group.handle().abort(Error::Timeout).unwrap();
	assert!(
		matches!(subscriber.poll_recv_group(&waiter), Poll::Ready(Err(Error::Timeout))),
		"not group 1000, which may end before the time"
	);
}

/// A looked-up group still open is read once it holds a frame past the time, which puts its
/// End past the time too: a handler streaming the group from storage need not finish it first.
#[test]
#[cfg(feature = "async")]
fn a_looked_up_group_with_a_frame_past_the_time_is_read_before_it_ends() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	for start in [0, 1000, 3000] {
		let mut group = producer.append_empty(Timestamp::from_millis(start).unwrap()).unwrap();
		group
			.write_frame(Frame::new(Timestamp::from_millis(start).unwrap(), &b"x"[..]))
			.unwrap();
		drop(group.finish_at(start + 400).unwrap());
	}
	evict(&producer, 1000);
	let mut subscriber = producer.subscribe(
		replay()
			.with_ranges([Range {
				start: crate::track::Start::Time(1300),
				end: None,
				..Default::default()
			}])
			.ordered(Order::Ascending),
	);
	assert_eq!(drain_groups(&mut subscriber), Vec::<u64>::new());
	let waiter = kio::Waiter::noop();
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("the time start asks for its group");
	};
	let mut group = fill.accept(1000, None).unwrap().expect("a fresh group");
	drop(fill);
	for (time, read) in [(1000, Vec::<u64>::new()), (1300, Vec::new()), (1350, vec![1000, 3000])] {
		group
			.write_frame(Frame::new(Timestamp::from_millis(time).unwrap(), &b"x"[..]))
			.unwrap();
		let mut drained = drain_groups(&mut subscriber);
		drained.sort();
		assert_eq!(drained, read, "a frame at {time}");
	}
	assert_eq!(subscriber.resolved_range(0).map(|resolved| resolved.start), Some(1000));
	drop(group.finish_at(1400).unwrap());
}

/// A looked-up group whose frames before the time outgrow the group's retained tail sheds
/// its head before the reader may take it. With its handler gone, nothing can serve that
/// head again, so the read fails with an error rather than waiting or delivering short.
#[test]
#[cfg(feature = "async")]
fn a_looked_up_group_shedding_its_head_before_the_time_fails_the_read() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	for start in [0, 1000, 3000] {
		let mut group = producer.append_empty(Timestamp::from_millis(start).unwrap()).unwrap();
		group
			.write_frame(Frame::new(Timestamp::from_millis(start).unwrap(), &b"x"[..]))
			.unwrap();
		drop(group.finish_at(start + 400).unwrap());
	}
	evict(&producer, 1000);
	let mut subscriber = producer.subscribe(
		replay()
			.with_ranges([Range {
				start: crate::track::Start::Time(1300),
				end: None,
				..Default::default()
			}])
			.ordered(Order::Ascending),
	);
	assert_eq!(drain_groups(&mut subscriber), Vec::<u64>::new());
	let waiter = kio::Waiter::noop();
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("the time start asks for its group");
	};
	let mut group = fill.accept(1000, None).unwrap().expect("a fresh group");
	drop(fill);
	drop(dynamic);
	// Past the retained tail, all at or before the time.
	let chunk = bytes::Bytes::from(vec![0u8; 1 << 20]);
	let chunks = group::MAX_CACHE_BYTES / chunk.len() as u64 + 2;
	for _ in 0..chunks {
		group
			.write_frame(Frame::new(Timestamp::from_millis(1000).unwrap(), chunk.clone()))
			.unwrap();
	}
	assert_eq!(drain_groups(&mut subscriber), Vec::<u64>::new(), "still waiting");
	group
		.write_frame(Frame::new(Timestamp::from_millis(1350).unwrap(), &b"x"[..]))
		.unwrap();
	drop(group.finish_at(1400).unwrap());
	let mut reads = BTreeMap::new();
	while let Poll::Ready(Ok(Some(mut read))) = subscriber.poll_recv_group(&waiter) {
		let first = read.read_frame().now_or_never().expect("never waits");
		reads.insert(read.start, first.is_ok());
	}
	assert_eq!(
		reads,
		BTreeMap::from([(1000, false), (3000, true)]),
		"1000's shed head fails"
	);
}

/// A time past a held group's End, where the cache let the next group go, is looked up from
/// that End itself: a group may start there, and its own span places the time, so ordinary
/// fill never delivers it whole when it ends before the time.
#[test]
#[cfg(feature = "async")]
fn a_time_past_a_held_groups_end_looks_up_a_group_starting_there() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	for (start, end) in [(0, 1000), (1000, 1400), (3000, 3400)] {
		let mut group = producer.append_empty(Timestamp::from_millis(start).unwrap()).unwrap();
		group
			.write_frame(Frame::new(Timestamp::from_millis(start).unwrap(), &b"x"[..]))
			.unwrap();
		drop(group.finish_at(end).unwrap());
	}
	evict(&producer, 1000);
	let mut subscriber = producer.subscribe(
		replay()
			.with_ranges([Range {
				start: crate::track::Start::Time(1700),
				end: None,
				..Default::default()
			}])
			.ordered(Order::Ascending),
	);
	assert_eq!(drain_groups(&mut subscriber), Vec::<u64>::new());
	let waiter = kio::Waiter::noop();
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("the time start asks for its group");
	};
	assert_eq!(
		(fill.start().group, fill.floor()),
		(1700, 1000),
		"looked up from the End"
	);
	let mut group = fill.accept(1000, None).unwrap().expect("a fresh group");
	group
		.write_frame(Frame::new(Timestamp::from_millis(1000).unwrap(), &b"x"[..]))
		.unwrap();
	drop(group.finish_at(1400).unwrap());
	drop(fill);
	assert_eq!(drain_groups(&mut subscriber), [3000]);
	assert_eq!(subscriber.resolved_range(0).map(|resolved| resolved.start), Some(1400));
}

/// A lookup no group answers from its floor places the time by the span of the group the
/// floor is past: it waits for that group to reach the time, and keeps its End once the cache
/// lets it go.
#[test]
#[cfg(feature = "async")]
fn a_dropped_lookup_places_the_time_by_the_group_below_its_floor() {
	for evicted in [false, true] {
		let producer = track_producer("test", Info::timed());
		let dynamic = producer.requests();
		let mut open = producer.create_empty(group::Info { start: 1000 }).unwrap();
		open.write_frame(Frame::new(Timestamp::from_millis(1000).unwrap(), &b"x"[..]))
			.unwrap();
		let mut later = producer.create_empty(group::Info { start: 3000 }).unwrap();
		later
			.write_frame(Frame::new(Timestamp::from_millis(3000).unwrap(), &b"x"[..]))
			.unwrap();
		drop(later.finish_at(3400).unwrap());
		let mut subscriber = producer.subscribe(
			replay()
				.with_ranges([Range {
					start: crate::track::Start::Time(1700),
					end: None,
					..Default::default()
				}])
				.ordered(Order::Ascending),
		);
		assert_eq!(drain_groups(&mut subscriber), Vec::<u64>::new());
		let waiter = kio::Waiter::noop();
		let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) else {
			panic!("the time start asks for its group");
		};
		assert_eq!((fill.start().group, fill.floor()), (1700, 1001));
		fill.drop_groups(fill.floor()..fill.end());
		drop(fill);
		assert_eq!(
			drain_groups(&mut subscriber),
			Vec::<u64>::new(),
			"1000 may yet end before 1700"
		);
		drop(open.finish_at(1400).unwrap());
		if evicted {
			evict(&producer, 1000);
		}
		assert_eq!(drain_groups(&mut subscriber), [3000], "evicted: {evicted}");
		assert_eq!(
			subscriber.resolved_range(0).map(|resolved| resolved.start),
			Some(1400),
			"evicted: {evicted}"
		);
	}
}

/// A history handler pacing on its readers (see [`group::Producer::poll_ready`]) writes the
/// group a lookup waits on: the lookup reads it, so neither waits on the other.
#[test]
#[cfg(feature = "async")]
fn a_looked_up_group_is_read_while_its_writer_paces_on_readers() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	for start in [0, 1000, 3000] {
		let mut group = producer.append_empty(Timestamp::from_millis(start).unwrap()).unwrap();
		group
			.write_frame(Frame::new(Timestamp::from_millis(start).unwrap(), &b"x"[..]))
			.unwrap();
		drop(group.finish_at(start + 400).unwrap());
	}
	evict(&producer, 1000);
	let mut subscriber = producer.subscribe(
		replay()
			.with_ranges([Range {
				start: crate::track::Start::Time(1300),
				end: None,
				..Default::default()
			}])
			.ordered(Order::Ascending),
	);
	assert_eq!(drain_groups(&mut subscriber), Vec::<u64>::new());
	let waiter = kio::Waiter::noop();
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("the time start asks for its group");
	};
	let mut group = fill.accept(1000, None).unwrap().expect("a fresh group");
	drop(fill);
	assert_eq!(drain_groups(&mut subscriber), Vec::<u64>::new(), "waits on 1000");
	for time in [1000, 1350] {
		let info = frame::Info {
			size: 1,
			timestamp: Timestamp::from_millis(time).unwrap(),
		};
		assert!(
			group.poll_ready(&waiter, &info).is_ready(),
			"a reader holds it at {time}"
		);
		group.write_frame(Frame::new(info.timestamp, &b"x"[..])).unwrap();
	}
	let mut drained = drain_groups(&mut subscriber);
	drained.sort();
	assert_eq!(drained, [1000, 3000]);
	drop(group.finish_at(1400).unwrap());
}

/// Two readers look up the same time in a pause: the second handler's accept finds the group
/// the first created already cached, and the cache lets it go before the second reader takes
/// the answer. The answer still holds the group, so its End places that reader past it too.
#[test]
#[cfg(feature = "async")]
fn a_cached_lookup_answer_keeps_its_end_once_evicted() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	for (start, end) in [(0, 400), (3000, 3400)] {
		let mut group = producer.create_empty(group::Info { start }).unwrap();
		group
			.write_frame(Frame::new(Timestamp::from_millis(start).unwrap(), &b"x"[..]))
			.unwrap();
		drop(group.finish_at(end).unwrap());
	}
	let from = replay()
		.with_ranges([Range {
			start: crate::track::Start::Time(1700),
			end: None,
			..Default::default()
		}])
		.ordered(Order::Ascending);
	let mut first = producer.subscribe(from.clone());
	let mut second = producer.subscribe(from);
	assert_eq!(drain_groups(&mut first), Vec::<u64>::new());
	assert_eq!(drain_groups(&mut second), Vec::<u64>::new());
	let waiter = kio::Waiter::noop();
	let mut fills = Vec::new();
	while let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) {
		fills.push(fill);
	}
	assert_eq!(fills.len(), 2, "each reader looks its time up");
	let mut group = fills[0].accept(1000, None).unwrap().expect("a fresh group");
	group
		.write_frame(Frame::new(Timestamp::from_millis(1000).unwrap(), &b"x"[..]))
		.unwrap();
	drop(group.finish_at(1400).unwrap());
	assert!(fills[1].accept(1000, None).unwrap().is_none(), "already cached");
	drop(fills);
	assert_eq!(drain_groups(&mut first), [3000]);
	evict(&producer, 1000);
	assert_eq!(drain_groups(&mut second), [3000]);
	assert_eq!(second.resolved_range(0).map(|resolved| resolved.start), Some(1400));
}

/// A time start just past a held group asks only the time's own key, from a floor at the
/// time itself: still a time start, which a drop starts at the held group below.
#[test]
#[cfg(feature = "async")]
fn a_time_start_just_past_a_held_group_drops_to_it() {
	for ordered in [false, true] {
		let producer = track_producer("test", Info::timed());
		let dynamic = producer.requests();
		write_group(&producer, 4);
		write_group(&producer, 10);
		let subscriber = producer.subscribe(
			replay()
				.with_ranges([Range {
					start: crate::track::Start::Time(5),
					end: None,
					..Default::default()
				}])
				.ordered(Order::Ascending),
		);
		let waiter = kio::Waiter::noop();
		let (mut arrival, mut keyed) = match ordered {
			true => (None, Some(subscriber.ordered())),
			false => (Some(subscriber), None),
		};
		let mut read = || match (&mut arrival, &mut keyed) {
			(Some(subscriber), _) => drain_groups(subscriber),
			(_, Some(ordered)) => drain_ordered(ordered),
			_ => unreachable!("one reader"),
		};
		assert_eq!(read(), Vec::<u64>::new());
		let Poll::Ready(Ok(Some(start))) = dynamic.poll_requested_fill(&waiter) else {
			panic!("the time start asks for its group");
		};
		assert_eq!(
			(start.start().group, start.floor(), start.is_time_start()),
			(5, 5, true)
		);
		start.drop_groups(5..6);
		drop(start);
		let mut got = read();
		while let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) {
			assert!(!fill.is_time_start(), "a miss");
			fill.drop_groups(fill.start().group..fill.end());
			drop(fill);
			got.extend(read());
		}
		assert_eq!(got, [4, 10], "ordered {ordered}");
	}
}

/// A handler refusing a time start fails its reader with that refusal, rather than
/// starting where the groups held happen to say, until its ranges change, which asks again.
#[test]
#[cfg(feature = "async")]
fn a_refused_time_start_fails_its_reader() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	for key in 0..10 {
		write_group(&producer, key);
	}
	for key in 5..9 {
		evict(&producer, key);
	}
	let since = replay().with_ranges([Range {
		start: crate::track::Start::Time(7),
		end: None,
		..Default::default()
	}]);
	let mut subscriber = producer.subscribe(since);
	let waiter = kio::Waiter::noop();
	assert!(subscriber.poll_recv_group(&waiter).is_pending());
	let Poll::Ready(Ok(Some(start))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("the time start asks for its group");
	};
	assert_eq!((start.start().group, start.floor()), (7, 5));
	start.refuse_groups(7..8, Error::Timeout);
	drop(start);
	for _ in 0..2 {
		assert!(
			matches!(subscriber.poll_recv_group(&waiter), Poll::Ready(Err(Error::Timeout))),
			"not group 4, which the cache holds below the time"
		);
	}

	subscriber
		.update(replay().with_ranges([Range {
			start: crate::track::Start::Time(6),
			end: None,
			..Default::default()
		}]))
		.unwrap();
	assert!(subscriber.poll_recv_group(&waiter).is_pending());
	let Poll::Ready(Ok(Some(start))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("the time start asks again");
	};
	write_filled(start.accept(6, None), 6);
	drop(start);
	// In arrival order: 9 was cached before the fill brought 6.
	assert_eq!(drain_groups(&mut subscriber), [9, 6]);
}

/// A time end walking the history a handler serves takes no group the live feed
/// delivered and the cache evicted as gone: the history still holds it, and it may start
/// inside the end, so the end settles on what the history answers.
#[test]
#[cfg(feature = "async")]
fn a_time_end_walks_evicted_arrivals_through_the_history() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	for key in 0..10 {
		write_group(&producer, key);
	}
	for key in [0, 1, 2, 3, 5, 6, 7, 8] {
		evict(&producer, key);
	}
	let mut subscriber = producer.subscribe(replay().with_ranges([Range {
		start: crate::track::Start::Time(5),
		end: Some(6),
		..Default::default()
	}]));
	let waiter = kio::Waiter::noop();
	assert_eq!(drain_groups(&mut subscriber), Vec::<u64>::new());
	let Poll::Ready(Ok(Some(start))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("the time start in the evicted gap asks for its group");
	};
	assert_eq!((start.start().group, start.floor()), (5, 5));
	write_filled(start.accept(5, None), 5);
	drop(start);
	let mut read = drain_groups(&mut subscriber);
	while let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) {
		while let Some(key) = fill.wanted() {
			write_filled(fill.accept(key, None), key);
		}
		drop(fill);
		read.extend(drain_groups(&mut subscriber));
	}
	assert_eq!(read, [5, 6], "groups 7 and 8 start past the end");
}

/// A time end parked on a gap the history may still fill moves on once the reader's own
/// fill refuses it: what its fills give up counts gone for its walks, which wake on it.
#[test]
#[cfg(feature = "async")]
fn a_time_end_parked_on_a_gap_wakes_when_its_fill_refuses_it() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	for key in 0..7 {
		write_group(&producer, key);
	}
	for key in [3, 4] {
		evict(&producer, key);
	}
	let mut subscriber = producer.subscribe(
		replay()
			.with_ranges([Range {
				start: crate::track::Start::Time(0),
				end: Some(4),
				..Default::default()
			}])
			.ordered(Order::Ascending),
	);
	// Polled as an executor would, again whenever the read wakes itself.
	let (flag, waiter) = Flag::waiter();
	let mut poll = || loop {
		match subscriber.poll_group(true, &waiter) {
			Poll::Ready(res) => return Some(res.expect("no error").map(|group| group.start)),
			Poll::Pending if flag.take() => continue,
			Poll::Pending => return None,
		}
	};
	let (mut read, mut ended) = (Vec::new(), false);
	loop {
		while !ended && let Some(next) = poll() {
			match next {
				Some(key) => read.push(key),
				None => ended = true,
			}
		}
		let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&kio::Waiter::noop()) else {
			break;
		};
		while let Some(key) = fill.wanted() {
			fill.group(key).reject(Error::Stream(StreamError::App(key as u16)));
		}
	}
	assert_eq!(read, [0, 1, 2]);
	assert!(ended, "the end settles at group 5, past the refused 3 and 4");
}

/// A wide fill refused group by group, each with its own error, holds only the answers its
/// readers have yet to take, not one per refusal.
#[test]
#[cfg(feature = "async")]
fn a_wide_fill_forgets_refusals_its_readers_took() {
	let mut producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let mut subscriber = producer.subscribe(replay().with_range(0..).ordered(Order::Ascending));
	producer.start_at(100).unwrap();
	write_group(&producer, 100);
	let waiter = kio::Waiter::noop();
	while let Poll::Ready(Ok(Some(_))) = subscriber.poll_recv_group(&waiter) {}
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("below the start is a miss");
	};
	assert_eq!((fill.start().group, fill.end()), (0, 100));
	for key in 0..50 {
		assert_eq!(fill.wanted(), Some(key));
		fill.group(key).reject(Error::Stream(StreamError::App(key as u16)));
		let _ = subscriber.poll_recv_group(&waiter);
		assert!(fill.answers() <= 1, "group {key}: {} answers held", fill.answers());
	}
}

/// What a fill stopped owing is asked afresh by a reader that wants it later, rather than
/// joining a fetch its handler is cancelling.
#[test]
#[cfg(feature = "async")]
fn a_later_reader_asks_afresh_for_what_a_fill_stopped_owing() {
	let mut producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	// Descending, so the first reader narrows with its end, which settles at once.
	let descending = |groups: Range| replay().with_ranges([groups]).ordered(Order::Descending);
	let mut narrowed = producer.subscribe(descending(Range::groups(0..)));
	producer.start_at(10).unwrap();
	write_group(&producer, 10);
	let waiter = kio::Waiter::noop();
	while let Poll::Ready(Ok(Some(_))) = narrowed.poll_recv_group(&waiter) {}
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("below the start is a miss");
	};
	narrowed.update(descending(Range::groups(0..8))).unwrap();
	assert!(narrowed.poll_recv_group(&waiter).is_pending());

	let mut later = producer.subscribe(descending(Range::groups(0..)));
	while let Poll::Ready(Ok(Some(_))) = later.poll_recv_group(&waiter) {}
	let Poll::Ready(Ok(Some(again))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("what the first fill stopped owing is asked afresh");
	};
	assert_eq!((again.start().group, again.end()), (8, 10));
	assert_eq!(fill.wanted(), Some(7), "the first fill still owes only 7 and down");
	assert!(!fill.is_wanted(9), "a group stops being wanted for good");
}

/// A descending reader's disjoint misses queue newest first, so a handler serving one fill
/// at a time reaches the newer history first.
#[test]
#[cfg(feature = "async")]
fn a_descending_reader_asks_its_newest_miss_first() {
	let mut producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let mut subscriber =
		producer.subscribe(replay().with_ranges([Range::groups(0..2), Range::groups(4..6), Range::groups(8..)]));
	producer.start_at(8).unwrap();
	write_group(&producer, 8);
	// Held, so the middle range's time start names it and only 5 is a miss there.
	write_group(&producer, 4);
	let waiter = kio::Waiter::noop();
	while let Poll::Ready(Ok(Some(_))) = subscriber.poll_recv_group(&waiter) {}
	let mut asked = Vec::new();
	while let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) {
		asked.push((fill.start().group, fill.end()));
	}
	assert_eq!(asked, [(5, 6), (0, 2)]);
}

/// A group evicted after an arrival-order reader judged it cached, before it took it, is
/// asked of a fill like one evicted before: the reader still receives it, and a group it
/// took is never asked again.
#[test]
#[cfg(feature = "async")]
fn a_group_evicted_before_its_reader_took_it_is_refilled() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let mut subscriber = producer.subscribe(replay().ordered(Order::Ascending));
	for key in 0..3 {
		write_group(&producer, key);
	}
	let waiter = kio::Waiter::noop();
	let Poll::Ready(Ok(Some(first))) = subscriber.poll_recv_group(&waiter) else {
		panic!("group 0 is cached");
	};
	assert_eq!(first.start, 0);
	evict(&producer, 0);
	evict(&producer, 1);
	assert_eq!(drain_groups(&mut subscriber), [2]);
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("group 1 is a miss now");
	};
	assert_eq!((fill.start().group, fill.end()), (1, 2), "group 0 was taken");
	assert_eq!(fill.wanted(), Some(1));
	write_filled(fill.accept(1, None), 1);
	drop(fill);
	assert_eq!(drain_groups(&mut subscriber), [1]);
	assert!(dynamic.poll_requested_fill(&waiter).is_pending());
	assert!(drained_drops(&mut subscriber).is_empty(), "nothing was given up");
}

/// A filled group evicted before its reader took it is passed over when finding the lowest
/// it holds unread, as a lite publisher's start does, so the filled group above it counts.
#[test]
#[cfg(feature = "async")]
fn the_lowest_unread_group_passes_over_an_evicted_fill() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let mut subscriber = producer.subscribe(replay());
	for key in 0..4 {
		write_group(&producer, key);
	}
	evict(&producer, 1);
	evict(&producer, 2);
	let waiter = kio::Waiter::noop();
	let next = |subscriber: &mut Subscriber| match subscriber.poll_recv_group(&waiter) {
		Poll::Ready(Ok(Some(group))) => group.start,
		_ => panic!("a group is cached"),
	};
	assert_eq!(next(&mut subscriber), 3);
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("groups 1 and 2 are misses");
	};
	assert_eq!((fill.start().group, fill.end()), (1, 3));
	write_filled(fill.accept(1, None), 1);
	write_filled(fill.accept(2, None), 2);
	drop(fill);
	write_group(&producer, 4);
	// Newest first, this read takes in the fill's answers and leaves them unread.
	assert_eq!(next(&mut subscriber), 4);
	assert_eq!(subscriber.lowest_unread(1).map(|group| group.start), Some(1));
	evict(&producer, 1);
	assert_eq!(subscriber.lowest_unread(1).map(|group| group.start), Some(2));
}

proptest::proptest! {
	/// Where a publisher's delivery starts, over random held groups (whole or headless) and
	/// runs given up: from the lower of the source's start and the lowest held group it
	/// serves, the first group neither given up nor held unservable, and never past the
	/// first group out.
	#[test]
	#[cfg(feature = "async")]
	fn delivery_starts_at_the_first_group_it_can_serve(
		held in proptest::collection::btree_map(0u64..16, proptest::bool::ANY, 1..10),
		given_up in proptest::collection::vec((0u64..16, 1u64..4), 0..4),
		source in proptest::option::of(0u64..20),
	) {
		let producer = track_producer("test", Info::timed());
		let mut subscriber = producer.subscribe(replay());
		// The first group out is served whole.
		let first = *held.keys().last().unwrap();
		for (&key, &whole) in &held {
			let mut group = producer.create_empty(group::Info { start: key }).unwrap();
			if !whole && key != first {
				group.start_at(1).unwrap();
			}
			group.write_frame(Frame::new(Timestamp::from_millis(key).unwrap(), &b"x"[..])).unwrap();
			group.finish().unwrap();
		}
		// Newest first, the read hands out the last group written and holds the rest.
		let Poll::Ready(Ok(Some(out))) = subscriber.poll_recv_group(&kio::Waiter::noop()) else {
			panic!("a group is cached");
		};
		proptest::prop_assert_eq!(out.start, first);
		// Alternating drops and skips keep adjacent runs separate entries.
		let mut runs = RangeMap::new();
		for (index, &(start, len)) in given_up.iter().enumerate() {
			let hole = if index % 2 == 0 { Hole::Drop } else { Hole::Skip };
			runs.insert(start..start + len, hole);
		}
		let got = subscriber.delivery_start(Opening {
			first,
			source,
			given_up: &runs,
			serves: &|group| group.fetches_from(0),
		});
		let lowest = (held.iter())
			.find(|&(&key, &whole)| key < first && whole)
			.map_or(first, |(&key, _)| key);
		let from = source.map_or(lowest, |source| source.min(lowest));
		let want = (from..first)
			.find(|key| !runs.contains_key(key) && held.get(key) != Some(&false))
			.unwrap_or(first);
		proptest::prop_assert_eq!(got, want);
	}
}

/// Newest first, a stale group a fill answered is written off with the stale owed ones
/// below the first fresh group, so the lowest group held unread, where a lite publisher
/// starts, is one the read still hands out. A widened budget owes it again with the rest.
#[test]
#[cfg(feature = "async")]
fn a_stale_filled_group_is_written_off_before_the_newest_goes_out() {
	let budget = Duration::from_millis(100);
	let producer = track_producer("test", None);
	let dynamic = producer.requests();
	let mut subscriber = producer.subscribe(Subscription::default().with_max(budget));
	let write = |key: u64| {
		let mut group = producer.create_empty(group::Info { start: key }).unwrap();
		group
			.write_frame(Frame::new(Timestamp::unscaled(key), &b"x"[..]))
			.unwrap();
		group.finish().unwrap();
	};
	for key in 0..4 {
		write(key);
	}
	evict(&producer, 1);
	let waiter = kio::Waiter::noop();
	let next = |subscriber: &mut Subscriber| match subscriber.poll_recv_group(&waiter) {
		Poll::Ready(Ok(Some(group))) => group.start,
		_ => panic!("a group is cached"),
	};
	assert_eq!(next(&mut subscriber), 3);
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("group 1 is a miss");
	};
	// Answered once its successor 2 arrived a full budget ago, so it lands stale.
	producer.broadcast.pool.step(budget);
	let mut filled = fill.accept(1, None).unwrap().expect("a fresh group");
	filled
		.write_frame(Frame::new(Timestamp::unscaled(1), &b"x"[..]))
		.unwrap();
	filled.finish().unwrap();
	drop(fill);
	write(4);
	write(5);
	assert_eq!(next(&mut subscriber), 5);
	assert_eq!(subscriber.lowest_unread(0).map(|group| group.start), Some(4));
	assert_eq!(next(&mut subscriber), 4);
	// A widened budget owes the stale groups again, the filled one included.
	subscriber.update(subscriber.subscription().with_max(None)).unwrap();
	let mut widened = Vec::new();
	while let Poll::Ready(Ok(Some(group))) = subscriber.poll_recv_group(&waiter) {
		widened.push(group.start);
	}
	assert_eq!(widened, [2, 1, 0]);
}

/// A skipped run whose only cached group is a fill's answer is still held for a widening
/// to re-offer, as a run holding a live group is.
#[test]
#[cfg(feature = "async")]
fn a_skipped_run_holding_only_a_fill_answer_is_re_offered() {
	let budget = Duration::from_millis(100);
	let producer = track_producer("test", None);
	let dynamic = producer.requests();
	let mut subscriber = producer.subscribe(Subscription::default().with_max(budget));
	let write = |key: u64| {
		let mut group = producer.create_empty(group::Info { start: key }).unwrap();
		group
			.write_frame(Frame::new(Timestamp::unscaled(key), &b"x"[..]))
			.unwrap();
		group.finish().unwrap();
	};
	for key in 0..4 {
		write(key);
	}
	evict(&producer, 1);
	let waiter = kio::Waiter::noop();
	let next = |subscriber: &mut Subscriber| match subscriber.poll_recv_group(&waiter) {
		Poll::Ready(Ok(Some(group))) => group.start,
		_ => panic!("a group is cached"),
	};
	assert_eq!(next(&mut subscriber), 3);
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("group 1 is a miss");
	};
	producer.broadcast.pool.step(budget);
	let mut filled = fill.accept(1, None).unwrap().expect("a fresh group");
	filled
		.write_frame(Frame::new(Timestamp::unscaled(1), &b"x"[..]))
		.unwrap();
	filled.finish().unwrap();
	drop(fill);
	write(4);
	write(5);
	assert_eq!(next(&mut subscriber), 5);
	assert_eq!(next(&mut subscriber), 4);
	// The live groups of the skipped run go, leaving the fill's answer alone in it, and a
	// hand-out prunes the skipped runs.
	evict(&producer, 0);
	evict(&producer, 2);
	write(6);
	assert_eq!(next(&mut subscriber), 6);
	subscriber.update(subscriber.subscription().with_max(None)).unwrap();
	let mut widened = Vec::new();
	while let Poll::Ready(Ok(Some(group))) = subscriber.poll_recv_group(&waiter) {
		widened.push(group.start);
	}
	assert_eq!(widened, [1]);
}

/// A live arrival judged on its own keeps the history a resumed copy's live floor sits
/// above: a cached group the reader hasn't taken yet, evicted after, is still refilled.
#[test]
#[cfg(feature = "async")]
fn history_below_a_resumed_live_floor_is_refilled_after_a_live_arrival() {
	let mut producer = track_producer("test", None);
	let dynamic = producer.requests();
	producer.received();
	for key in 0..5 {
		framed(&producer, key, 1).finish().unwrap();
	}
	producer.set_idle();
	// The feed resumes at 8, above the cached 0..=4: its live floor is 5.
	producer.set_live(Some(Position::group(8)), Some(false), None).unwrap();
	framed(&producer, 8, 1).finish().unwrap();
	let mut reader = producer.subscribe(
		Subscription::default()
			.with_range(0..)
			.ordered(Order::Ascending)
			.with_max(None),
	);
	let waiter = kio::Waiter::noop();
	let next = |reader: &mut Subscriber| match reader.poll_next_group(&waiter) {
		Poll::Ready(Ok(Some(group))) => Some(group.start),
		_ => None,
	};
	assert_eq!(next(&mut reader), Some(0));
	// The gap the feed may still deliver arrives late, so nothing is deferred after.
	for key in 5..8 {
		framed(&producer, key, 1).finish().unwrap();
	}
	assert_eq!(next(&mut reader), Some(1));
	// Only the newest group moves before this read: judged on its own.
	framed(&producer, 9, 1).finish().unwrap();
	assert_eq!(next(&mut reader), Some(2));
	evict(&producer, 3);
	let _ = next(&mut reader);
	let mut asked = Vec::new();
	while let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) {
		asked.push((fill.start().group, fill.end()));
	}
	assert!(
		asked.iter().any(|&(start, end)| start <= 3 && 3 < end),
		"group 3 was evicted before the reader took it: asked {asked:?}"
	);
}

/// An eviction waits only for a reader that judged the evicted group cached: a reader
/// that judged once and stalled holds no more than what was cached then, however many
/// groups the feed caches and evicts after, late lower ones included. A reader that
/// took every group up to it holds none, since a group it took is never a miss again.
#[test]
#[cfg(feature = "async")]
fn an_eviction_waits_only_for_readers_that_judged_it_cached() {
	let producer = track_producer("test", Info::timed());
	let _dynamic = producer.requests();
	write_group(&producer, 0);
	write_group(&producer, 1);
	write_group(&producer, 1 << 40);
	let held = || producer.state.read().eviction.inboxes.lock().unwrap().held();
	evict(&producer, 0);
	assert!(held().is_empty(), "no reader judged group 0");

	let mut stalled = producer.subscribe(replay());
	let mut active = producer.subscribe(replay());
	drain_groups(&mut stalled);
	drain_groups(&mut active);
	// Late groups below the stalled reader's newest, cached after it judged.
	for key in (2..200).step_by(2) {
		write_group(&producer, key);
		drain_groups(&mut active);
		evict(&producer, key);
	}
	// The active reader judged each one cached, so it holds the last until it judges again.
	assert_eq!(held(), [vec![], vec![(198, 199)]], "the stalled reader judged none");
	drain_groups(&mut active);
	evict(&producer, 1);
	assert_eq!(
		held(),
		[vec![(1, 2)], vec![]],
		"the active reader judged after taking every group up to 2; the stalled one judged before it took group 1"
	);
	drain_groups(&mut active);
	assert_eq!(
		held(),
		[vec![(1, 2)], vec![]],
		"the active reader has nothing to take in"
	);
	drop(stalled);
	assert_eq!(held(), [vec![]], "a dropped reader holds nothing");
	write_group(&producer, 3);
	evict(&producer, 3);
	assert_eq!(
		producer.state.read().eviction.inboxes.lock().unwrap().len(),
		1,
		"an eviction prunes a dropped reader's inbox"
	);
}

/// An ordered reader forwarding drops asks nothing below what it took, though its drop
/// cursor reports from the window's floor.
#[test]
#[cfg(feature = "async")]
fn an_ordered_readers_drop_poll_asks_nothing_it_took() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let mut subscriber = producer.subscribe(replay().ordered(Order::Ascending));
	for key in 0..3 {
		write_group(&producer, key);
	}
	let waiter = kio::Waiter::noop();
	for expected in 0..2 {
		let Poll::Ready(Ok(Some(group))) = subscriber.poll_next_group(&waiter) else {
			panic!("group {expected} is cached");
		};
		assert_eq!(group.start, expected);
	}
	evict(&producer, 0);
	evict(&producer, 1);
	assert!(drained_drops(&mut subscriber).is_empty());
	assert!(dynamic.poll_requested_fill(&waiter).is_pending(), "both were taken");
}

/// An ordered reader waits on the refill of a group evicted at or above its next
/// key, and reads it in order.
#[test]
#[cfg(feature = "async")]
fn an_ordered_reader_refills_an_evicted_group_in_order() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let mut subscriber = producer.subscribe(replay().ordered(Order::Ascending));
	for key in 0..4 {
		write_group(&producer, key);
	}
	let waiter = kio::Waiter::noop();
	let next = |subscriber: &mut Subscriber| match subscriber.poll_next_group(&kio::Waiter::noop()) {
		Poll::Ready(Ok(Some(group))) => Some(group.start),
		_ => None,
	};
	assert_eq!(next(&mut subscriber), Some(0));
	evict(&producer, 1);
	evict(&producer, 2);
	assert_eq!(next(&mut subscriber), None, "group 1 comes before 3");
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("groups 1 and 2 are misses now");
	};
	assert_eq!((fill.start().group, fill.end()), (1, 3));
	while let Some(key) = fill.wanted() {
		write_filled(fill.accept(key, None), key);
	}
	drop(fill);
	assert_eq!([next(&mut subscriber), next(&mut subscriber)], [Some(1), Some(2)]);
	assert_eq!(next(&mut subscriber), Some(3));
}

/// An ordered reader asks again for a refill evicted while it waits on a lower one, rather
/// than giving it up: a key it is owed is never lost to the cache.
#[test]
#[cfg(feature = "async")]
fn an_ordered_reader_asks_again_for_a_refill_evicted_while_it_waits_below() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let mut subscriber = producer.subscribe(replay().ordered(Order::Ascending));
	for key in 0..4 {
		write_group(&producer, key);
	}
	let waiter = kio::Waiter::noop();
	let next = |subscriber: &mut Subscriber| match subscriber.poll_next_group(&kio::Waiter::noop()) {
		Poll::Ready(Ok(Some(group))) => Some(group.start),
		_ => None,
	};
	assert_eq!(next(&mut subscriber), Some(0));
	evict(&producer, 1);
	evict(&producer, 2);
	assert_eq!(next(&mut subscriber), None, "group 1 comes before 3");
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("groups 1 and 2 are misses now");
	};
	write_filled(fill.accept(2, None), 2);
	assert_eq!(next(&mut subscriber), None, "still waiting on group 1");
	evict(&producer, 2);
	assert_eq!(next(&mut subscriber), None, "still waiting on group 1");
	assert!(drained_drops(&mut subscriber).is_empty(), "nothing given up");
	let Poll::Ready(Ok(Some(again))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("group 2 is asked again");
	};
	assert_eq!((again.start().group, again.end()), (2, 3));
	write_filled(again.accept(2, None), 2);
	write_filled(fill.accept(1, None), 1);
	drop(fill);
	let read = [next(&mut subscriber), next(&mut subscriber), next(&mut subscriber)];
	assert_eq!(read, [Some(1), Some(2), Some(3)]);
	drop(again);
	assert!(drained_drops(&mut subscriber).is_empty(), "nothing given up");
}

/// A fill holds the group it wrote, which eviction passes over, only while a reader wants
/// it: once the reader leaves, the cache may evict it, and the hold ends with the fill.
#[test]
#[cfg(feature = "async")]
fn a_hold_ends_when_its_reader_leaves() {
	let (producer, pool) = pooled_producer(1 << 20);
	let dynamic = producer.requests();
	let mut subscriber = producer.subscribe(replay().ordered(Order::Ascending));
	for key in 0..3 {
		write_group(&producer, key);
	}
	let waiter = kio::Waiter::noop();
	assert!(matches!(subscriber.poll_recv_group(&waiter), Poll::Ready(Ok(Some(_)))));
	evict(&producer, 1);
	assert_eq!(drain_groups(&mut subscriber), [2]);
	let Poll::Ready(Ok(Some(mut fill))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("group 1 is a miss now");
	};
	assert_eq!(fill.poll_wanted_changed(&waiter), Poll::Ready(Some(1)));
	write_filled(fill.accept(1, None), 1);
	assert!(pool.held() > 0, "the pool counts it held");
	{
		let state = producer.state.read();
		assert_eq!(state.fill_holds.held_by(fill.id()), 1);
		assert!(state.spares(1), "held until its reader takes it");
	}
	assert!(
		fill.poll_wanted_changed(&waiter).is_pending(),
		"nothing more until then"
	);

	drop(subscriber);
	assert!(!producer.state.read().spares(1), "nobody wants it any more");
	assert_eq!(fill.poll_wanted_changed(&waiter), Poll::Ready(None));
	drop(fill);
	assert_eq!(
		producer.state.read().fill_holds.len(),
		0,
		"the hold ended with the fill"
	);
	assert_eq!(pool.held(), 0, "and so did its count");
}

/// Write `key` as one group of `size` bytes.
#[cfg(feature = "async")]
fn write_sized(group: Result<Option<group::Producer>>, key: u64, size: usize) {
	let mut group = group.unwrap().expect("a fresh group");
	group
		.write_frame(Frame::new(Timestamp::from_millis(key).unwrap(), vec![0u8; size]))
		.unwrap();
	group.finish().unwrap();
}

/// Serve every fill `requests` has queued or taken, writing each group it asks for as
/// `size` bytes, until none asks for more. Returns how many groups it wrote.
#[cfg(feature = "async")]
fn serve_fills(requests: &Requests, fills: &mut Vec<FillGroups>, size: usize) -> u64 {
	let waiter = kio::Waiter::noop();
	while let Poll::Ready(Ok(Some(fill))) = requests.poll_requested_fill(&waiter) {
		fills.push(fill);
	}
	let mut wrote = 0;
	fills.retain_mut(|fill| {
		loop {
			match fill.poll_wanted_changed(&waiter) {
				Poll::Ready(Some(key)) => {
					write_sized(fill.accept(key, None), key, size);
					wrote += 1;
				}
				Poll::Ready(None) => break false,
				Poll::Pending => break true,
			}
		}
	});
	wrote
}

/// A reader that lost twenty groups asks twenty fills, which all answer at once, yet holds
/// one group at a time: only the fill holding its next group holds what it answers. Each
/// fill holding its own answer held 2 MB of a 500 KB pool for one reader. It still reads
/// every group once, in order.
#[test]
#[cfg(feature = "async")]
fn a_reader_holds_one_group_however_many_fills_it_waits_on() {
	const SIZE: usize = 100_000;
	let (producer, pool) = pooled_producer(u64::MAX - 1);
	let requests = producer.requests();
	let mut subscriber = producer.subscribe(replay().ordered(Order::Ascending));
	for key in 0..41 {
		write_sized(producer.create_empty(group::Info { start: key }).map(Some), key, SIZE);
	}
	let waiter = kio::Waiter::noop();
	let mut read = Vec::new();
	let Poll::Ready(Ok(Some(group))) = subscriber.poll_next_group(&waiter) else {
		panic!("group 0 is cached");
	};
	read.push(group.start);
	for key in (1..41).step_by(2) {
		producer.evict(key);
	}
	pool.resize(500_000);
	let mut fills = Vec::new();
	let mut most = 0;
	let mut idle = 0;
	while idle < 2 {
		let wrote = serve_fills(&requests, &mut fills, SIZE);
		most = most.max(pool.held());
		match subscriber.poll_next_group(&waiter) {
			Poll::Ready(Ok(Some(group))) => {
				read.push(group.start);
				idle = 0;
			}
			_ if wrote == 0 => idle += 1,
			_ => idle = 0,
		}
	}
	assert!(most <= SIZE as u64 + 2_000, "one reader held {most} bytes");
	assert_eq!(read, (0..41).collect::<Vec<_>>(), "every group once, in order");
	assert!(drained_drops(&mut subscriber).is_empty(), "nothing given up");
}

/// A fill other than its reader's front holds none of what it accepts, even before its
/// handler polls again: counted held, it would crowd out the front's hold.
#[test]
#[cfg(feature = "async")]
fn only_the_front_fill_holds_what_it_accepts() {
	const SIZE: usize = 100_000;
	let (producer, pool) = pooled_producer(u64::MAX - 1);
	let requests = producer.requests();
	let mut subscriber = producer.subscribe(replay().ordered(Order::Ascending));
	for key in 0..5 {
		write_sized(producer.create_empty(group::Info { start: key }).map(Some), key, SIZE);
	}
	let waiter = kio::Waiter::noop();
	let Poll::Ready(Ok(Some(_))) = subscriber.poll_next_group(&waiter) else {
		panic!("group 0 is cached");
	};
	for key in [1, 3] {
		producer.evict(key);
	}
	assert!(subscriber.poll_next_group(&waiter).is_pending(), "group 1 is missed");
	let mut fills = Vec::new();
	while let Poll::Ready(Ok(Some(mut fill))) = requests.poll_requested_fill(&waiter) {
		let Poll::Ready(Some(key)) = fill.poll_wanted_changed(&waiter) else {
			panic!("a fill wants its group");
		};
		fills.push((key, fill));
	}
	fills.sort_by_key(|(key, _)| *key);
	assert_eq!(fills.iter().map(|(key, _)| *key).collect::<Vec<_>>(), [1, 3]);
	write_sized(fills[1].1.accept(3, None), 3, SIZE);
	assert_eq!(pool.held(), 0, "group 3's fill is not the reader's front");
	write_sized(fills[0].1.accept(1, None), 1, SIZE);
	assert!(pool.held() >= SIZE as u64, "the front's answer is held");
}

/// Readers whose holds outgrow the room the live edge leaves keep none of them past the
/// capacity: a held group is evicted like any other once the holds don't fit, so the
/// pool returns within its capacity as the feed writes on.
#[test]
#[cfg(feature = "async")]
fn holds_past_the_capacity_are_evicted() {
	const SIZE: usize = 100_000;
	const CAPACITY: u64 = 500_000;
	let (producer, pool) = pooled_producer(u64::MAX - 1);
	let requests = producer.requests();
	for key in 0..21 {
		write_sized(producer.create_empty(group::Info { start: key }).map(Some), key, SIZE);
	}
	for key in 0..20 {
		producer.evict(key);
	}
	pool.resize(CAPACITY);
	let waiter = kio::Waiter::noop();
	// Twenty readers, each owed one group, so each holds its own.
	let mut readers: Vec<_> = (0..20)
		.map(|key| producer.subscribe(Subscription::default().with_range(key..key + 1)))
		.collect();
	for reader in &mut readers {
		assert!(reader.poll_next_group(&waiter).is_pending(), "a miss");
	}
	let mut fills = Vec::new();
	serve_fills(&requests, &mut fills, SIZE);
	assert!(!pool.holds_fit(), "twenty holds outgrow the room");
	for key in 21..31 {
		write_sized(producer.create_empty(group::Info { start: key }).map(Some), key, SIZE);
	}
	assert!(
		pool.used() <= CAPACITY + 2 * SIZE as u64,
		"{} bytes cached against a {CAPACITY} byte capacity",
		pool.used()
	);
}

/// A refill bigger than the room the pins and holds leave is given up once evicted, not
/// asked again: it would land held past the capacity, be evicted as the holds no longer
/// fit, which frees its hold, and be asked again, forever, however little room is free.
#[test]
#[cfg(feature = "async")]
fn a_refill_too_big_to_hold_is_not_asked_again() {
	refill_too_big_to_hold(false);
}

/// The verdict that a refill does not fit stays with the fill that held it, so a debt or
/// a grace forgetting what the pool evicted cannot send the reader back to asking again.
#[test]
#[cfg(feature = "async")]
fn a_refill_too_big_to_hold_is_not_asked_again_once_its_eviction_is_forgotten() {
	refill_too_big_to_hold(true);
}

/// A reader of a 100 KB refill with 1 KB of room for a hold, its answer evicted for debt
/// each time it lands held, and the track's record of each eviction forgotten before the
/// reader looks if `forget`: it asks for the group once, then gives it up and reads on.
#[cfg(feature = "async")]
fn refill_too_big_to_hold(forget: bool) {
	const SIZE: usize = 100_000;
	let (producer, pool) = pooled_producer(u64::MAX - 1);
	let requests = producer.requests();
	let mut subscriber = producer.subscribe(replay().ordered(Order::Ascending));
	for key in 0..3 {
		write_sized(producer.create_empty(group::Info { start: key }).map(Some), key, SIZE);
	}
	let waiter = kio::Waiter::noop();
	let Poll::Ready(Ok(Some(_))) = subscriber.poll_next_group(&waiter) else {
		panic!("group 0 is cached");
	};
	assert!(drained_drops(&mut subscriber).is_empty(), "nothing given up yet");
	producer.evict(0);
	producer.evict(1);
	// Room for a hold beside the live edge, though not for one of these groups.
	pool.resize(pool.pinned() + 1_000);
	assert!(pool.hold_room(1) && !pool.hold_room(SIZE as u64));
	let mut fills = Vec::new();
	let mut asked = 0;
	let mut read = Vec::new();
	for _ in 0..10 {
		asked += serve_fills(&requests, &mut fills, SIZE);
		// Held past the capacity, so the next write's debt evicts it before the reader looks.
		if producer.state.read().lookup.contains_key(&1) {
			assert!(!pool.holds_fit(), "its hold does not fit");
			producer.evict_for_debt(1);
			if forget {
				producer.forget_lost();
			}
		}
		if let Poll::Ready(Ok(Some(group))) = subscriber.poll_next_group(&waiter) {
			read.push(group.start);
		}
	}
	assert_eq!(asked, 1, "group 1 is asked once");
	assert_eq!(read, [2], "the reader moves past it to the live edge");
	assert_eq!(drained_drops(&mut subscriber), [(1, 2)], "group 1 is given up");
}

/// The verdict that a group a fill held, landing before the fill answered it, would not fit
/// a hold again goes once no reader reads it, as an answer does.
#[test]
#[cfg(feature = "async")]
fn an_unfit_verdict_goes_with_its_last_reader() {
	let (mut producer, pool) = pooled_producer(u64::MAX - 1);
	let requests = producer.requests();
	let descending = |groups: Range| replay().with_ranges([groups]).ordered(Order::Descending);
	let mut subscriber = producer.subscribe(descending(Range::groups(0..)));
	producer.start_at(10).unwrap();
	write_group(&producer, 10);
	let waiter = kio::Waiter::noop();
	while let Poll::Ready(Ok(Some(_))) = subscriber.poll_recv_group(&waiter) {}
	let Poll::Ready(Ok(Some(fill))) = requests.poll_requested_fill(&waiter) else {
		panic!("below the start is a miss");
	};
	assert!(
		fill.next_run().is_some_and(|run| run.contains(&9)),
		"the fill awaits group 9"
	);
	// Group 9 lands from elsewhere, held for the fill, and a shrink evicts it at once with
	// no room to hold it again.
	write_sized(producer.create_empty(group::Info { start: 9 }).map(Some), 9, 100_000);
	assert!(producer.state.read().fill_holds.holds(9), "held as it lands");
	pool.resize(pool.pinned() + 1_000);
	assert!(
		!producer.state.read().lookup.contains_key(&9),
		"the shrink evicted group 9"
	);
	assert!(
		fill.unfit().iter().eq(std::iter::once(&(9..10))),
		"group 9 does not fit"
	);

	subscriber.update(descending(Range::groups(0..8))).unwrap();
	assert!(subscriber.poll_recv_group(&waiter).is_pending());
	assert!(fill.unfit().is_empty(), "nobody reads group 9 now");
}

/// The live groups the pool evicts are kept for readers to ask again, billed to the pool
/// like the arrivals: a pool with no room beside its live edges sheds them oldest first,
/// so a feed whose every group it evicts keeps only what one write's debt leaves.
#[test]
fn lost_groups_are_billed_to_the_pool() {
	let (producer, pool) = pooled_producer(1 << 20);
	for key in 0..50 {
		write_group(&producer, key);
	}
	let before = pool.used();
	{
		let mut state = producer.modify().unwrap();
		for key in 0..49 {
			state.evict_for_debt(key);
		}
		assert_eq!(state.eviction.lost.len(), 49);
		assert_eq!(state.eviction.lost_bill.size(), 49 * miss::LOST_OVERHEAD);
	}
	assert!(pool.used() < before, "the groups went");

	// No room beside the live edge: the next write's debt sheds what was lost.
	pool.resize(0);
	write_group(&producer, 50);
	let state = producer.state.read();
	assert!(
		state.eviction.lost.len() < 49,
		"{} lost groups kept",
		state.eviction.lost.len()
	);
	assert_eq!(
		state.eviction.lost_bill.size(),
		state.eviction.lost.len() as u64 * miss::LOST_OVERHEAD
	);
}

/// A refill evicted again before its reader took it is asked again, however often: a key
/// a reader is owed is never lost to the cache.
#[test]
#[cfg(feature = "async")]
fn a_refill_evicted_again_is_asked_again() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let mut subscriber = producer.subscribe(replay().ordered(Order::Ascending));
	for key in 0..3 {
		write_group(&producer, key);
	}
	let waiter = kio::Waiter::noop();
	assert!(matches!(subscriber.poll_recv_group(&waiter), Poll::Ready(Ok(Some(_)))));
	evict(&producer, 1);
	assert_eq!(drain_groups(&mut subscriber), [2]);
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("group 1 is a miss now");
	};
	assert_eq!(fill.wanted(), Some(1));
	write_filled(fill.accept(1, None), 1);
	drop(fill);
	evict(&producer, 1);
	assert!(drain_groups(&mut subscriber).is_empty());
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("group 1 is asked again");
	};
	assert_eq!(fill.wanted(), Some(1));
	write_filled(fill.accept(1, None), 1);
	assert_eq!(drain_groups(&mut subscriber), [1]);
	assert!(drained_drops(&mut subscriber).is_empty(), "nothing given up");
}

/// What [`read_slowly`] saw.
#[cfg(feature = "async")]
struct Slow {
	/// The groups the reader read, in order.
	read: Vec<u64>,
	/// How many groups the fills wrote.
	refilled: u64,
	/// What the reader gave up.
	drops: Vec<(u64, u64)>,
	/// Whether the pool was ever held past its capacity by what it pins.
	pinned: bool,
	/// The most groups any one fill held at once.
	held: usize,
}

/// A slow ascending reader on a pooled track holding `cached` groups, taking `pace` of
/// every four its feed writes, as behind a bufferbloated link, with `budget` as its delay
/// budget.
///
/// After each fill's handler looks, every group a fill holds is one a reader of that
/// fill still wants.
#[cfg(feature = "async")]
fn read_slowly(cached: usize, pace: u64, budget: Option<Duration>) -> Slow {
	let size = 10_000;
	let (producer, pool) = pooled_producer((cached * size) as u64);
	let dynamic = producer.requests();
	let mut subscriber = producer.subscribe(Subscription::default().with_max(budget).ordered(Order::Ascending));
	let write = |group: Result<Option<group::Producer>>, key: u64| {
		let mut group = group.unwrap().expect("a fresh group");
		group
			.write_frame(Frame::new(Timestamp::from_millis(key).unwrap(), vec![0u8; size]))
			.unwrap();
		group.finish().unwrap();
	};
	let waiter = kio::Waiter::noop();
	let (mut refilled, mut pinned, mut most) = (0, false, 0);
	let mut fills = Vec::new();
	let mut serve = || {
		while let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) {
			fills.push(fill);
		}
		fills.retain_mut(|fill| {
			loop {
				match fill.poll_wanted_changed(&waiter) {
					Poll::Ready(Some(key)) => {
						write(fill.accept(key, None), key);
						refilled += 1;
					}
					Poll::Ready(None) => break false,
					Poll::Pending => break true,
				}
			}
		});
		let state = producer.state.read();
		for fill in &fills {
			most = most.max(state.fill_holds.held_by(fill.id()));
		}
		let fills = state.fills.read();
		for (key, holders) in state.fill_holds.held() {
			assert!(
				holders.iter().all(|id| fills.wants(*id, key)),
				"group {key} held for no reader that wants it"
			);
		}
		pinned |= pool.capacity().is_some_and(|capacity| pool.pinned() >= capacity);
	};
	let (mut read, mut drops) = (Vec::new(), Vec::new());
	// A wire publisher forwards what the reader gives up as it reads.
	let mut take = |subscriber: &mut Subscriber| {
		let taken = match subscriber.poll_next_group(&kio::Waiter::noop()) {
			Poll::Ready(Ok(Some(group))) => {
				read.push(group.start);
				true
			}
			_ => false,
		};
		drops.extend(drained_drops(subscriber));
		taken
	};
	for key in 0..GROUPS {
		write(producer.create_empty(group::Info { start: key }).map(Some), key);
		if key % 4 < pace {
			take(&mut subscriber);
		}
		serve();
	}
	// The feed pauses and the reader drains what it can, refills included.
	loop {
		serve();
		if !take(&mut subscriber) {
			serve();
			if !take(&mut subscriber) {
				break;
			}
		}
	}
	Slow {
		read,
		refilled,
		drops,
		pinned,
		held: most,
	}
}

#[cfg(feature = "async")]
const GROUPS: u64 = 40;

/// A backlog a little past the cache: what the reader judged and lost to eviction is
/// refilled, so it receives every group once, in order, refilling no more than it reads.
#[test]
#[cfg(feature = "async")]
fn a_slow_reader_on_a_pooled_track_receives_every_group() {
	let Slow {
		read, refilled, drops, ..
	} = read_slowly(8, 3, Some(Duration::from_secs(30)));
	assert_eq!(read, (0..GROUPS).collect::<Vec<_>>(), "every group once, in order");
	assert!(drops.is_empty(), "nothing given up: {drops:?}");
	assert!(refilled > 0, "the backlog outgrew the cache");
	assert!(refilled <= GROUPS, "{refilled} refills for {GROUPS} groups read");
}

/// A backlog far past the cache, where refills evict the groups the reader reads next:
/// each fill holds the first group it wrote until the reader takes it, and the reader
/// asks again for any other it loses, so it receives every group once, in order.
#[test]
#[cfg(feature = "async")]
fn a_slow_reader_past_the_cache_receives_every_group() {
	let Slow { read, drops, held, .. } = read_slowly(4, 2, Some(Duration::from_secs(30)));
	assert_eq!(read, (0..GROUPS).collect::<Vec<_>>(), "every group once, in order");
	assert!(drops.is_empty(), "nothing given up: {drops:?}");
	assert!(held <= 1, "a fill held {held} groups at once");
}

/// A reader with no delay budget, in a pool held past its capacity by what it pins, whose
/// next group the pool evicts before it reads it: no hold fits, so writing a refill runs
/// up the debt that evicts it. Each lost group is asked once and then given up, rather
/// than refilled for as long as the feed writes, and every group is read or given up.
#[test]
#[cfg(feature = "async")]
fn a_pinned_pool_asks_each_lost_group_once() {
	let slow = read_slowly(1, 2, None);
	assert!(slow.pinned, "the pool was held past its capacity by what it pins");
	assert!(slow.refilled > 0, "the pool evicted groups before the reader read them");
	assert!(slow.refilled <= GROUPS, "{} refills for {GROUPS} groups", slow.refilled);
	let mut seen = slow.read.clone();
	for (start, end) in &slow.drops {
		seen.extend(*start..*end);
	}
	seen.sort_unstable();
	assert_eq!(
		seen,
		(0..GROUPS).collect::<Vec<_>>(),
		"every group read or given up, once"
	);
}

/// A batch far past the cache, asked by one slow reader: served through `wanted_changed`,
/// the fill writes one group at a time as the reader takes them, so nothing it wrote is
/// evicted before the reader gets it.
#[test]
#[cfg(feature = "async")]
fn a_batch_fill_waits_for_its_reader() {
	let size = 10_000;
	let (mut producer, _pool) = pooled_producer(4 * size as u64);
	let dynamic = producer.requests();
	let mut subscriber = producer.subscribe(replay().with_range(0..).ordered(Order::Ascending));
	let write = |group: Result<Option<group::Producer>>, key: u64| {
		let mut group = group.unwrap().expect("a fresh group");
		group
			.write_frame(Frame::new(Timestamp::from_millis(key).unwrap(), vec![0u8; size]))
			.unwrap();
		group.finish().unwrap();
	};
	producer.start_at(GROUPS).unwrap();
	write(producer.create_empty(group::Info { start: GROUPS }).map(Some), GROUPS);
	let waiter = kio::Waiter::noop();
	assert!(subscriber.poll_next_group(&waiter).is_pending(), "group 0 is a miss");
	let Poll::Ready(Ok(Some(mut fill))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("the reader asked for the batch");
	};
	assert_eq!((fill.start().group, fill.end()), (0, GROUPS));
	let (mut read, mut ahead) = (Vec::new(), 0);
	loop {
		let mut served = 0;
		while let Poll::Ready(Some(key)) = fill.poll_wanted_changed(&waiter) {
			write(fill.accept(key, None), key);
			served += 1;
		}
		ahead = ahead.max(served);
		match subscriber.poll_next_group(&waiter) {
			Poll::Ready(Ok(Some(group))) => read.push(group.start),
			_ => break,
		}
	}
	assert_eq!(read, (0..=GROUPS).collect::<Vec<_>>(), "every group once, in order");
	assert!(drained_drops(&mut subscriber).is_empty());
	assert_eq!(ahead, 1, "one group served at a time");
}

/// A reader subscribed newest first but reading in key order asks its fills oldest first,
/// so a fill never waits on a group the reader cannot take yet.
#[test]
#[cfg(feature = "async")]
fn a_fill_against_its_readers_order_still_finishes() {
	let mut producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let subscriber = producer.subscribe(replay().with_range(0..).ordered(Order::Descending));
	let mut ordered = subscriber.ordered();
	producer.start_at(4).unwrap();
	write_group(&producer, 4);
	let waiter = kio::Waiter::noop();
	assert!(ordered.poll_next_group(&waiter).is_pending(), "group 0 is a miss");
	let Poll::Ready(Ok(Some(mut fill))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("the reader asked for the batch");
	};
	assert_eq!(fill.order(), Order::Ascending);
	let (mut served, mut read) = (Vec::new(), Vec::new());
	while let Poll::Ready(Some(key)) = fill.poll_wanted_changed(&waiter) {
		write_filled(fill.accept(key, None), key);
		served.push(key);
		while let Poll::Ready(Ok(Some(item))) = ordered.poll_next_group(&waiter) {
			read.push(item.start);
		}
	}
	assert_eq!(served, [0, 1, 2, 3]);
	assert_eq!(read, [0, 1, 2, 3, 4]);
}

/// A front's key-order reader subscribed newest first asks its copy's fills oldest first
/// too, as a direct one does: the copy is read in key order whatever its subscription's.
#[test]
#[cfg(feature = "async")]
fn a_front_fill_against_its_readers_order_still_finishes() {
	let routes = super::super::resume::Producer::new();
	let logical = Request::new(Arc::new(broadcast::Info::default()), "test")
		.routes(routes.consume())
		.accept(Info::timed());
	let mut copy = track_producer("test", Info::timed());
	let dynamic = copy.requests();
	copy.start_at(4).unwrap();
	write_group(&copy, 4);
	routes.serve(copy.consume());
	let subscription = replay().with_range(0..).ordered(Order::Descending);
	let mut ordered = logical
		.consume()
		.subscribe(subscription)
		.now_or_never()
		.unwrap()
		.unwrap()
		.ordered();
	let waiter = kio::Waiter::noop();
	assert!(ordered.poll_next_group(&waiter).is_pending(), "group 0 is a miss");
	let Poll::Ready(Ok(Some(mut fill))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("the reader asked for the batch");
	};
	assert_eq!(fill.order(), Order::Ascending);
	let (mut served, mut read) = (Vec::new(), Vec::new());
	while let Poll::Ready(Some(key)) = fill.poll_wanted_changed(&waiter) {
		write_filled(fill.accept(key, None), key);
		served.push(key);
		while let Poll::Ready(Ok(Some(item))) = ordered.poll_next_group(&waiter) {
			read.push(item.start);
		}
	}
	assert_eq!(served, [0, 1, 2, 3]);
	assert_eq!(read, [0, 1, 2, 3, 4]);
}

/// A publisher out of stream credit still forwards drops, whose probe takes in a fill's
/// answers: only a read picks a group up, so the fill never runs ahead of a publisher
/// that cannot send what it wrote.
#[test]
#[cfg(feature = "async")]
fn a_drop_poll_does_not_pick_up_a_filled_group() {
	let mut producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let mut subscriber = producer.subscribe(replay().with_range(0..).ordered(Order::Ascending));
	producer.start_at(4).unwrap();
	write_group(&producer, 4);
	let waiter = kio::Waiter::noop();
	assert!(subscriber.poll_next_group(&waiter).is_pending(), "group 0 is a miss");
	let Poll::Ready(Ok(Some(mut fill))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("the reader asked for the batch");
	};
	assert_eq!(fill.poll_wanted_changed(&waiter), Poll::Ready(Some(0)));
	write_filled(fill.accept(0, None), 0);
	for _ in 0..3 {
		assert!(subscriber.poll_drop(&waiter).is_pending());
		assert!(
			fill.poll_wanted_changed(&waiter).is_pending(),
			"group 1 waits for a read"
		);
	}
	assert!(matches!(subscriber.poll_next_group(&waiter), Poll::Ready(Ok(Some(group))) if group.start == 0));
	assert_eq!(fill.poll_wanted_changed(&waiter), Poll::Ready(Some(1)));
}

/// A fetch that joined a batch fill picks up its group as it resolves, so the batch moves
/// on though the caller keeps the fetch and the reader that asked the batch narrowed past
/// that group.
#[test]
#[cfg(feature = "async")]
fn a_fetch_picks_up_its_group_in_a_batch_fill() {
	let mut producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	// Descending, so the reader narrows past group 2 with its end, which settles at once.
	let descending = |groups: Range| replay().with_ranges([groups]).ordered(Order::Descending);
	let mut subscriber = producer.subscribe(descending(Range::groups(0..)));
	producer.start_at(4).unwrap();
	write_group(&producer, 4);
	let waiter = kio::Waiter::noop();
	assert!(subscriber.poll_recv_group(&waiter).is_ready(), "the live group");
	assert!(
		subscriber.poll_recv_group(&waiter).is_pending(),
		"groups 0..4 are a miss"
	);
	let Poll::Ready(Ok(Some(mut fill))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("the reader asked for the batch");
	};
	assert_eq!((fill.start().group, fill.end()), (0, 4));
	let mut fetch = producer.consume().fetch_group(2, None);
	assert!(kio::Task::poll(&mut *fetch, &waiter).is_pending());
	assert!(
		dynamic.poll_requested_fill(&waiter).is_pending(),
		"the fetch joined the batch"
	);

	subscriber.update(descending(Range::groups(0..2))).unwrap();
	assert!(subscriber.poll_recv_group(&waiter).is_pending());
	assert_eq!(
		fill.poll_wanted_changed(&waiter),
		Poll::Ready(Some(2)),
		"only the fetch wants 2"
	);
	write_filled(fill.accept(2, None), 2);
	assert!(
		fill.poll_wanted_changed(&waiter).is_pending(),
		"1 waits for 2 to be picked up"
	);
	assert!(matches!(kio::Task::poll(&mut *fetch, &waiter), Poll::Ready(Ok(_))));
	assert_eq!(fill.poll_wanted_changed(&waiter), Poll::Ready(Some(1)));
}

/// A reader forgets the misses it gave up once its window moves past them, as it forgets
/// what it judged, so a feed skipping every other group costs it only the gaps it can
/// still read.
#[test]
#[cfg(feature = "async")]
fn a_reader_forgets_misses_behind_its_window() {
	let mut producer = track_producer("test", Info::timed());
	// A received copy, whose missing groups may still arrive.
	producer.received();
	let _dynamic = producer.requests();
	let ascending = |start| {
		Subscription::default()
			.with_ranges([Range::from(start)])
			.ordered(Order::Ascending)
	};
	let mut subscriber = producer.subscribe(ascending(Start::within(Duration::ZERO)));
	producer.start_at(0).unwrap();
	for key in (0..20).step_by(2) {
		write_group(&producer, key);
		drain_groups(&mut subscriber);
		elapse(&producer, Duration::from_secs(2));
		drain_groups(&mut subscriber);
	}
	let given_up = |subscriber: &Subscriber| -> Vec<(u64, u64)> {
		let Inner::Plain(cursor) = &subscriber.inner else {
			unreachable!("a plain subscription");
		};
		let misses = cursor.misses.as_ref().expect("the reader judged its misses");
		misses.given_up().iter().map(|run| (run.start, run.end)).collect()
	};
	assert_eq!(given_up(&subscriber).len(), 9, "each skipped group is given up");

	// Three milliseconds behind the live edge at group 18 is time 15, which group 14 holds.
	let behind = Start::Live {
		min: Some(Duration::from_millis(3)),
		max: Some(Duration::ZERO),
	};
	subscriber.update(ascending(behind)).unwrap();
	write_group(&producer, 20);
	drain_groups(&mut subscriber);
	assert_eq!(given_up(&subscriber), [(15, 16), (17, 18)]);
}

/// A descending reader's miss split by a fill already in flight queues its newer fragment
/// first too.
#[test]
#[cfg(feature = "async")]
fn a_descending_reader_asks_its_newest_fragment_first() {
	let mut producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let mut middle = producer.subscribe(replay().with_range(4..6));
	producer.start_at(8).unwrap();
	write_group(&producer, 8);
	// Held, so the middle reader's time start names it and only 5 is a miss.
	write_group(&producer, 4);
	let waiter = kio::Waiter::noop();
	while let Poll::Ready(Ok(Some(_))) = middle.poll_recv_group(&waiter) {}
	let Poll::Ready(Ok(Some(taken))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("group 5 is a miss");
	};
	assert_eq!((taken.start().group, taken.end()), (5, 6));

	let mut subscriber = producer.subscribe(replay().with_range(0..).ordered(Order::Descending));
	while let Poll::Ready(Ok(Some(_))) = subscriber.poll_recv_group(&waiter) {}
	let mut asked = Vec::new();
	while let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) {
		asked.push((fill.start().group, fill.end()));
	}
	assert_eq!(asked, [(6, 8), (0, 4)]);
}

/// A group the handler refused that still arrives live is delivered.
#[test]
#[cfg(feature = "async")]
fn a_refused_miss_that_arrives_late_is_read() {
	let (producer, dynamic, mut subscriber) = started_late();
	let waiter = kio::Waiter::noop();
	assert!(drained_drops(&mut subscriber).is_empty());
	while let Poll::Ready(Ok(Some(_))) = subscriber.poll_recv_group(&waiter) {}
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("below the start is a miss");
	};
	fill.drop_groups(0..2);
	write_group(&producer, 1);
	let Poll::Ready(Ok(Some(group))) = subscriber.poll_recv_group(&waiter) else {
		panic!("the late group is read");
	};
	assert_eq!(group.start, 1);
	elapse(&producer, Duration::from_secs(31));
	assert_eq!(drained_drops(&mut subscriber), [(0, 1)]);
}

/// A refused miss is named dropped as soon as the feed ends, since nothing more arrives,
/// and the read ends with it.
#[test]
#[cfg(feature = "async")]
fn a_refused_miss_is_dropped_once_the_feed_ends() {
	let (producer, dynamic, mut subscriber) = started_late();
	let waiter = kio::Waiter::noop();
	while let Poll::Ready(Ok(Some(_))) = subscriber.poll_recv_group(&waiter) {}
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("below the start is a miss");
	};
	fill.drop_groups(0..2);
	assert!(subscriber.poll_recv_group(&waiter).is_pending());
	assert!(
		drained_drops(&mut subscriber).is_empty(),
		"the feed may still deliver them"
	);
	let _producer = producer.finish().unwrap();
	assert_eq!(drained_drops(&mut subscriber), [(0, 2)]);
	assert!(matches!(subscriber.poll_recv_group(&waiter), Poll::Ready(Ok(None))));
}

/// An end declared ahead of the live edge does not end the feed yet: a group missing
/// below the edge may still arrive, so it is not named dropped.
#[test]
#[cfg(feature = "async")]
fn an_end_ahead_of_the_edge_keeps_a_late_group() {
	let mut producer = track_producer("test", Info::timed());
	// A received copy, whose missing groups may still arrive.
	producer.received();
	let mut subscriber = producer.subscribe(replay().with_range(0..));
	for key in [0, 1, 2, 4, 5] {
		write_group(&producer, key);
	}
	producer.finish_at(Position::group(10)).unwrap();
	assert_eq!(drain_groups(&mut subscriber), [5, 4, 2, 1, 0]);
	assert!(drained_drops(&mut subscriber).is_empty(), "group 3 may still arrive");
	write_group(&producer, 3);
	assert_eq!(drain_groups(&mut subscriber), [3]);
	assert!(drained_drops(&mut subscriber).is_empty());
}

/// With no handler to fill it, a miss is named dropped once the feed gives up on it.
#[test]
#[cfg(feature = "async")]
fn a_miss_with_no_handler_is_named_dropped() {
	let (producer, dynamic, mut subscriber) = started_late();
	drop(dynamic);
	let waiter = kio::Waiter::noop();
	assert!(drained_drops(&mut subscriber).is_empty());
	let mut read = Vec::new();
	while let Poll::Ready(Ok(Some(group))) = subscriber.poll_recv_group(&waiter) {
		read.push(group.start);
	}
	assert_eq!(read, [3, 2]);
	assert!(drained_drops(&mut subscriber).is_empty());
	elapse(&producer, Duration::from_secs(31));
	assert_eq!(drained_drops(&mut subscriber), [(0, 2)]);
}

/// A fill whose handler leaves before taking it settles by run: a peer that starts its
/// feed far past the reader's floor makes the miss wide, and walking it group by group
/// would never finish.
#[test]
#[cfg(feature = "async")]
fn a_wide_fill_its_handler_left_settles_by_run() {
	const WIDE: u64 = 1 << 40;
	let mut producer = track_producer("test", Info::timed());
	producer.received();
	let dynamic = producer.requests();
	let mut subscriber = producer.subscribe(replay().with_range(0..));
	producer.start_at(WIDE).unwrap();
	write_group(&producer, WIDE);
	assert_eq!(drain_groups(&mut subscriber), [WIDE]);
	drop(dynamic);
	assert!(subscriber.poll_recv_group(&kio::Waiter::noop()).is_pending());
	assert!(
		drained_drops(&mut subscriber).is_empty(),
		"the feed may still deliver them"
	);
	elapse(&producer, Duration::from_secs(31));
	assert_eq!(drained_drops(&mut subscriber), [(0, WIDE)]);
}

/// A handler refusing a wide fill one group at a time, as a FETCH-capable session does,
/// advances after each refusal and coalesces the resolved run, forgetting consumed answers.
/// `track_fill_refusal` benchmarks the cost over refusals and readers.
#[test]
#[cfg(feature = "async")]
fn a_fill_refused_group_by_group_stays_linear() {
	const WIDE: u64 = 1 << 40;
	const REFUSED: u64 = 32;
	let mut producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let mut subscriber = producer.subscribe(replay().with_range(0..));
	producer.start_at(WIDE).unwrap();
	write_group(&producer, WIDE);
	assert_eq!(drain_groups(&mut subscriber), [WIDE]);

	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&kio::Waiter::noop()) else {
		panic!("the miss below the start is asked");
	};
	for refused in 1..=REFUSED {
		let key = fill.wanted().unwrap();
		fill.drop_groups(key..key + 1);
		assert!(subscriber.poll_recv_group(&kio::Waiter::noop()).is_pending());
		assert_eq!(fill.wanted(), Some(WIDE - refused - 1));
		assert_eq!(fill.answers(), 0, "the reader consumed the refusal");
		assert_eq!(
			fill.resolved_runs(),
			vec![WIDE - refused..WIDE],
			"adjacent refusals remain one resolved run"
		);
	}
}

/// A descending reader joining a queued fill makes it newest first, as any descending
/// subscriber does a subscription.
#[test]
fn a_descending_reader_turns_a_queued_fill_newest_first() {
	let mut producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let mut ascending = producer.subscribe(replay().with_range(0..).ordered(Order::Ascending));
	let mut descending = producer.subscribe(replay().with_range(0..));
	producer.start_at(4).unwrap();
	write_group(&producer, 4);
	let _ = ascending.poll_recv_group(&kio::Waiter::noop());
	let _ = descending.poll_recv_group(&kio::Waiter::noop());

	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&kio::Waiter::noop()) else {
		panic!("the miss below the start is asked");
	};
	assert_eq!((fill.start().group, fill.end()), (0, 4));
	assert_eq!(fill.order(), Order::Descending);
	assert!(
		dynamic.poll_requested_fill(&kio::Waiter::noop()).is_pending(),
		"both readers share the fill"
	);
}

/// A run that passes over a group another request is bringing serves the groups around
/// it, across the runs that answered groups split the fill into, and leaves that group
/// to [`FillGroups::next_run`] once nothing else is owed.
#[test]
#[cfg(feature = "async")]
fn a_run_passes_over_a_skipped_group() {
	let mut producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let mut descending = producer.subscribe(replay().with_range(0..));
	producer.start_at(6).unwrap();
	write_group(&producer, 6);
	let _ = descending.poll_recv_group(&kio::Waiter::noop());
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&kio::Waiter::noop()) else {
		panic!("the miss below the start is asked");
	};
	assert_eq!(fill.order(), Order::Descending);
	assert_eq!(fill.next_run(), Some(0..6));
	assert_eq!(fill.next_run_except(5), Some(0..5));
	assert_eq!(fill.next_run_except(2), Some(3..6));

	fill.drop_groups(3..4);
	assert_eq!(fill.next_run(), Some(4..6));
	assert_eq!(fill.next_run_except(5), Some(4..5));
	assert_eq!(fill.next_run_except(4), Some(5..6));
	fill.drop_groups(4..5);
	assert_eq!(
		fill.next_run_except(5),
		Some(0..3),
		"older runs are served while 5 waits"
	);
	fill.drop_groups(0..3);
	assert_eq!(fill.next_run_except(5), None);
	assert_eq!(fill.next_run(), Some(5..6));
}

/// A reader changing its priority, budget, or order moves the fill it waits on, queued
/// or taken, so the handler serves the rest under the new values, even ones lower than
/// it was asked with.
#[test]
#[cfg(feature = "async")]
fn a_reader_update_reaches_its_fill() {
	let mut producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let mut subscriber = producer.subscribe(replay().with_range(0..).ordered(Order::Ascending));
	producer.start_at(4).unwrap();
	write_group(&producer, 4);
	let waiter = kio::Waiter::noop();
	assert_eq!(drain_groups(&mut subscriber), [4]);

	subscriber.update(subscriber.subscription().prioritized(3)).unwrap();
	assert!(subscriber.poll_recv_group(&waiter).is_pending());
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("the miss below the start is asked");
	};
	assert_eq!((fill.start().group, fill.end()), (0, 4));
	assert_eq!(
		(fill.priority(), fill.order()),
		(3, Order::Ascending),
		"refreshed while queued"
	);
	assert_eq!(fill.wanted(), Some(0));
	write_filled(fill.accept(0, None), 0);

	let budget = Duration::from_secs(20);
	let update = subscriber
		.subscription()
		.prioritized(-2)
		.with_max(budget)
		.ordered(Order::Descending);
	subscriber.update(update).unwrap();
	assert_eq!(drain_groups(&mut subscriber), [0]);
	assert_eq!(fill.priority(), -2);
	assert_eq!(fill.order(), Order::Descending);
	assert_eq!(fill.wanted(), Some(3), "the rest is served newest first");
}

/// A reader with many bounded time ranges below the feed's start asks where each later
/// range's time falls, asks that range as a miss once the handler closes the lookup
/// unanswered, and its priority update reaches every one of them.
#[test]
#[cfg(feature = "async")]
fn an_update_reaches_every_lookup_and_miss_below_the_start() {
	const RUNS: u64 = 16;
	let mut producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	producer.start_at(RUNS * 2).unwrap();
	write_group(&producer, RUNS * 2);
	// One single-group range per run, with a key between each that no range holds.
	let ranges = (0..RUNS).map(|run| Range {
		start: Start::Time(run * 2),
		end: Some(run * 2),
		..Default::default()
	});
	let mut subscriber =
		producer.subscribe(Subscription::default().with_ranges(ranges.chain([Range::from(Start::Time(RUNS * 2))])));
	let waiter = kio::Waiter::noop();
	assert_eq!(drain_groups(&mut subscriber), [RUNS * 2]);
	subscriber.update(subscriber.subscription().prioritized(1)).unwrap();
	assert!(subscriber.poll_recv_group(&waiter).is_pending());

	let (mut lookups, mut misses) = (0, 0);
	// The lookups go out first, and the misses they leave behind them.
	for _ in 0..2 {
		while let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) {
			assert_eq!(fill.priority(), 1, "the update reached the fill");
			match fill.floor() < fill.start().group {
				true => lookups += 1,
				false => {
					fill.drop_groups(fill.start().group..fill.end());
					misses += 1;
				}
			}
		}
		assert!(subscriber.poll_recv_group(&waiter).is_pending());
	}
	assert_eq!((lookups, misses), (RUNS - 1, RUNS));
}

/// A reader with many disjoint ranges below the feed's start reads every group the handler
/// fills for them, once it closes each range's time lookup unanswered.
#[test]
#[cfg(feature = "async")]
fn many_ranges_below_the_start_read_every_filled_group() {
	const RANGES: u64 = 16;
	let mut producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	// A gap before each single-group range keeps it its own fill.
	let start = RANGES * 2 + 1;
	producer.start_at(start).unwrap();
	write_group(&producer, start);
	let ranges = (0..RANGES).map(|i| Range {
		start: Start::Time(i * 2 + 1),
		end: Some(i * 2 + 1),
		..Default::default()
	});
	let mut subscriber = producer.subscribe(Subscription::default().with_ranges(ranges));
	let waiter = kio::Waiter::noop();
	assert!(subscriber.poll_recv_group(&waiter).is_pending(), "everything is a miss");

	let mut filled = Vec::new();
	for _ in 0..2 {
		while let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) {
			if fill.floor() < fill.start().group {
				continue;
			}
			while let Some(key) = fill.wanted() {
				write_filled(fill.accept(key, None), key);
			}
		}
		filled.extend(drain_groups(&mut subscriber));
	}
	filled.sort();
	assert_eq!(filled, (0..RANGES).map(|i| i * 2 + 1).collect::<Vec<_>>());
}

/// An ordered reader waits on a fill for its miss rather than skipping past it.
#[test]
#[cfg(feature = "async")]
fn an_ordered_read_waits_on_a_fill() {
	let (_producer, dynamic, mut subscriber) = started_late();
	let waiter = kio::Waiter::noop();
	let mut next = || match subscriber.poll_next_group(&waiter) {
		Poll::Ready(Ok(Some(group))) => Some(group.start),
		Poll::Pending => None,
		_ => panic!("the read ended"),
	};
	assert_eq!(next(), None, "group 0 is being filled");
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("below the start is a miss");
	};
	write_filled(fill.accept(0, None), 0);
	assert_eq!(next(), Some(0));
	assert_eq!(next(), None, "group 1 is being filled");
	fill.drop_groups(1..2);
	assert_eq!(next(), Some(2));
	assert_eq!(next(), Some(3));
}

/// A fill nobody waits on any more is withdrawn: it names nothing dropped, so a later
/// reader can still ask for the same history.
#[test]
#[cfg(feature = "async")]
fn a_withdrawn_fill_names_nothing_dropped() {
	let (producer, dynamic, mut subscriber) = started_late();
	let waiter = kio::Waiter::noop();
	while let Poll::Ready(Ok(Some(_))) = subscriber.poll_recv_group(&waiter) {}
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("the gap is a miss");
	};
	drop(subscriber);
	assert_eq!(fill.wanted(), None);
	drop(fill);
	assert!(drops(&producer).is_empty());
}

/// Fetch group 3 and drop it through the fill it queues, returning how the fetch ended.
fn drop_through_fill(producer: &Producer, dynamic: &Requests, drop_all: bool) -> Error {
	let consumer = producer.consume();
	let mut fetch = consumer.fetch_group(3, None);
	let waiter = kio::Waiter::noop();
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("the fill is ready");
	};
	match drop_all {
		true => fill.drop_groups(0..10),
		false => drop(fill),
	}
	match kio::Task::poll(&mut *fetch, &waiter) {
		Poll::Ready(Err(err)) => err,
		_ => panic!("the fetch fails"),
	}
}

fn drops(producer: &Producer) -> Vec<ops::Range<u64>> {
	producer
		.state
		.read()
		.drops
		.map
		.iter()
		.map(|(range, _)| range.clone())
		.collect()
}

/// A newest-first range's ranked pick looks past a group stale for it to an older one still
/// fresh, even where another range still wants the stale one: otherwise that range's lower
/// rank stands for the group the urgent range would send.
#[kio::test]
#[cfg(feature = "async")]
async fn a_ranked_range_looks_past_its_stale_group_another_range_holds() {
	let producer = track_producer("test", Info::timed());
	let live = Range::from(Start::within(Duration::from_secs(1))).with_priority(9);
	let history = Range::ALL.with_priority(1);
	let mut subscriber = producer.subscribe(Subscription::default().with_ranges([live, history]));
	let waiter = kio::Waiter::noop();
	write_group(&producer, 3);
	write_group(&producer, 4);
	let Poll::Ready(Ok(Some(group))) = subscriber.poll_recv_group_above(None, &waiter) else {
		panic!("the newest group is read");
	};
	assert_eq!(group.start, 4);

	// Group 3 went stale behind group 4 for the live join, while group 2 lands right behind
	// group 1 now. A history group 5 waits for credit.
	kio::clock::sim::advance(Duration::from_secs(2)).await;
	write_group(&producer, 1);
	write_group(&producer, 2);
	let waiting = (1, crate::priority::in_group(5, 0, Order::Descending));
	let Poll::Ready(Ok(Some(group))) = subscriber.poll_recv_group_above(Some(waiting), &waiter) else {
		panic!("group 1 still ranks by the live join");
	};
	assert_eq!(group.start, 1);
}

/// A group the source no longer has fails its fetch, and is named dropped for good only
/// once the live feed gave up on it too: a fetch answered before a late group header
/// arrives says nothing about the feed.
#[kio::test]
async fn dropped_fill_group_fails_its_fetch() {
	let producer = track_producer("test", Info::timed());
	producer.received();
	let dynamic = producer.requests();
	write_group(&producer, 5);
	assert!(matches!(
		drop_through_fill(&producer, &dynamic, true),
		Error::Stream(StreamError::NotFound)
	));
	assert!(drops(&producer).is_empty(), "the feed may still deliver 3");

	kio::clock::sim::advance(Duration::from_secs(60)).await;
	assert!(matches!(
		drop_through_fill(&producer, &dynamic, true),
		Error::Stream(StreamError::NotFound)
	));
	assert_eq!(drops(&producer), vec![3..4], "clipped to the fill");
}

/// Dropping a fill a reader still waits on names what it left as dropped.
#[kio::test]
async fn fill_dropped_unanswered_names_the_rest_dropped() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	write_group(&producer, 5);
	kio::clock::sim::advance(Duration::from_secs(60)).await;
	assert!(matches!(drop_through_fill(&producer, &dynamic, false), Error::Dropped));
	assert_eq!(drops(&producer), vec![3..4]);
}

#[kio::test]
#[cfg(feature = "async")]
async fn fetch_aborts_with_track() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let consumer = producer.consume();

	let mut pending = consumer.fetch_group(3, None);
	assert!(kio::Task::poll(&mut *pending, &kio::Waiter::noop()).is_pending());

	producer.abort(Error::Stream(StreamError::Cancel)).unwrap();
	assert!(pending.await.is_err());
	drop(dynamic);
}

/// A live join added behind a reader caught up at the live edge hands out the cached
/// groups it reaches back to, though the reader's own budget already gave up everything
/// below the groups it read: no range covered those, so none was judged.
#[test]
fn a_join_added_behind_a_caught_up_read_hands_out_what_it_reaches() {
	let producer = track_producer_aged(Duration::from_secs(30));
	write_group(&producer, 0);
	write_group(&producer, 1000);
	let edge = Range::from(Start::Live {
		min: Some(Duration::ZERO),
		max: Some(Duration::ZERO),
	});
	let mut subscriber = producer.subscribe(Subscription::default().with_ranges([edge]));
	assert_eq!(drain_groups(&mut subscriber), [1000]);
	write_group(&producer, 2000);
	assert_eq!(drain_groups(&mut subscriber), [2000]);
	let behind = Range::from(Start::Live {
		min: Some(Duration::from_secs(30)),
		max: Some(Duration::from_secs(30)),
	});
	subscriber
		.edit(Edit {
			placed: Default::default(),
			retire: Vec::new(),
			add: vec![(1, behind)],
		})
		.unwrap();
	assert_eq!(drain_groups(&mut subscriber), [0]);
}

/// A range added behind a reader caught up at the live edge of a relay's copy holding only
/// its newest groups hands out the older group its upstream sends after the update, though
/// the reader's own budget folded that gap before any range held it.
#[test]
fn a_range_added_behind_a_caught_up_relay_read_hands_out_what_arrives_later() {
	let mut producer = track_producer("test", Info::default().with_max_age(None));
	producer.received();
	producer.set_idle();
	producer.start_at(5).unwrap();
	producer.set_live(Some(Position::group(5)), Some(false), None).unwrap();
	framed(&producer, 5, 1).finish().unwrap();
	let mut subscriber = producer.subscribe(Subscription::default().with_ranges([Range::from(Start::LATEST)]));
	assert_eq!(drain_groups(&mut subscriber), [5]);
	framed(&producer, 6, 1).finish().unwrap();
	framed(&producer, 7, 1).finish().unwrap();
	assert_eq!(drain_groups(&mut subscriber), [7]);
	assert!(subscriber.record().delivered.contains(3), "the budget folded the gap");
	subscriber
		.edit(Edit {
			placed: Default::default(),
			retire: Vec::new(),
			add: vec![(1, Range::groups(3..=3))],
		})
		.unwrap();
	assert_eq!(
		drain_groups(&mut subscriber),
		Vec::<u64>::new(),
		"nothing held there yet"
	);
	framed(&producer, 3, 1).finish().unwrap();
	assert_eq!(drain_groups(&mut subscriber), [3]);
}

/// A time range added behind a reader caught up at the live edge hands out the group its
/// lookup finds, though the reader's budget folded that gap before any range held it: the
/// window moves when the answer lands, not when the ranges change.
#[test]
#[cfg(feature = "async")]
fn a_time_range_added_behind_a_caught_up_read_hands_out_the_group_it_looks_up() {
	let mut producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	producer.start_at(10).unwrap();
	write_group(&producer, 10);
	let mut subscriber = producer.subscribe(Subscription::default().with_ranges([Range::from(Start::LATEST)]));
	assert_eq!(drain_groups(&mut subscriber), [10]);
	write_group(&producer, 11);
	write_group(&producer, 12);
	assert_eq!(drain_groups(&mut subscriber), [12]);
	assert!(subscriber.record().delivered.contains(5), "the budget folded the gap");
	subscriber
		.edit(Edit {
			placed: Default::default(),
			retire: Vec::new(),
			add: vec![(
				1,
				Range {
					start: Start::Time(5),
					end: Some(5),
					..Default::default()
				},
			)],
		})
		.unwrap();
	assert_eq!(
		drain_groups(&mut subscriber),
		Vec::<u64>::new(),
		"nothing until it is found"
	);
	let waiter = kio::Waiter::noop();
	let Poll::Ready(Ok(Some(start))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("the time start asks for its group");
	};
	assert_eq!(start.start().group, 5);
	write_filled(start.accept(5, None), 5);
	drop(start);
	assert_eq!(drain_groups(&mut subscriber), [5]);
}

/// A reader at the live edge of a relay's copy, adding and retiring history ranges behind
/// it at random while older groups land late, hands out each group a history range holds
/// when it lands, and none twice while a range holds it: what its budget folded before a
/// range held it never stands in for a hand-out, nor makes one again.
#[test]
fn ranges_added_behind_a_live_read_hand_out_every_late_group_they_hold() {
	use rand::{RngExt, SeedableRng};
	let mut rng = rand::rngs::StdRng::seed_from_u64(0x666f6c64);
	for _ in 0..50 {
		let mut producer = track_producer("test", Info::default().with_max_age(None));
		producer.received();
		producer.set_idle();
		producer.start_at(100).unwrap();
		producer
			.set_live(Some(Position::group(100)), Some(false), None)
			.unwrap();
		framed(&producer, 100, 1).finish().unwrap();
		let mut subscriber = producer.subscribe(Subscription::default().with_ranges([Range::from(Start::LATEST)]));
		let mut handed: BTreeSet<u64> = drain_groups(&mut subscriber).into_iter().collect();
		let mut written = BTreeSet::from([100]);
		let mut ranges: BTreeMap<u64, ops::RangeInclusive<u64>> = BTreeMap::new();
		let mut owed = BTreeSet::new();
		let (mut edge, mut next_key) = (100, 1);
		for _ in 0..60 {
			match rng.random_range(0..4) {
				0 => {
					edge += rng.random_range(1..4);
					framed(&producer, edge, 1).finish().unwrap();
					written.insert(edge);
				}
				1 => {
					let start = rng.random_range(0..edge);
					let end = rng.random_range(start..edge);
					ranges.insert(next_key, start..=end);
					subscriber
						.edit(Edit {
							placed: Default::default(),
							retire: Vec::new(),
							add: vec![(next_key, Range::groups(start..=end))],
						})
						.unwrap();
					next_key += 1;
				}
				2 if !ranges.is_empty() => {
					let key = *ranges.keys().nth(rng.random_range(0..ranges.len())).unwrap();
					ranges.remove(&key);
					// A record retires what its ranges left behind, so ranges holding it again
					// may hand it out again (see `Record::retire`).
					handed.retain(|key| *key >= 100 || ranges.values().any(|range| range.contains(key)));
					subscriber
						.edit(Edit {
							placed: Default::default(),
							retire: vec![key],
							add: Vec::new(),
						})
						.unwrap();
				}
				_ => {
					let key = rng.random_range(0..edge);
					if written.insert(key) {
						framed(&producer, key, 1).finish().unwrap();
						if ranges.values().any(|range| range.contains(&key)) {
							owed.insert(key);
						}
					}
				}
			}
			for key in drain_groups(&mut subscriber) {
				assert!(handed.insert(key), "group {key} handed out twice");
				owed.remove(&key);
			}
			// A late group a range held as it landed is handed out, unless a retire since let it go.
			owed.retain(|key| ranges.values().any(|range| range.contains(key)));
			assert_eq!(owed, BTreeSet::new(), "late groups the ranges hold, with {ranges:?}");
		}
	}
}

/// Ranges edited one key at a time resolve and cover what the same ranges given whole do,
/// so an edit leaves the subscriber as a fresh subscription to the ranges it keeps would be.
#[test]
#[cfg(feature = "async")]
fn edited_ranges_match_the_same_ranges_given_whole() {
	use rand::{RngExt, SeedableRng};
	let mut rng = rand::rngs::StdRng::seed_from_u64(0x65646974);
	let producer = track_producer("test", Info::timed());
	for key in (0..20_000).step_by(1000) {
		write_group(&producer, key);
	}
	let range = |rng: &mut rand::rngs::StdRng| {
		let start = match rng.random_range(0..4) {
			0 => Start::Oldest,
			_ => Start::Time(rng.random_range(0..24_000)),
		};
		let end = rng.random_bool(0.6).then(|| rng.random_range(0..24_000));
		Range {
			start,
			end,
			..Default::default()
		}
	};
	// Key 0 is the default subscription's one range.
	let mut live = BTreeMap::from([(0, Range::ALL)]);
	let mut next = 0;
	let mut edited = producer.subscribe(Subscription::default());
	for step in 0..400 {
		let retire: Vec<u64> = live.keys().copied().filter(|_| rng.random_bool(0.2)).collect();
		let add: Vec<(u64, Range)> = (0..rng.random_range(0..3))
			.map(|_| {
				next += 1;
				(next, range(&mut rng))
			})
			.collect();
		for key in &retire {
			live.remove(key);
		}
		live.extend(add.iter().copied());
		edited
			.edit(Edit {
				placed: Default::default(),
				retire,
				add,
			})
			.unwrap();
		let mut whole = producer.subscribe(Subscription::default().with_ranges(live.values().copied()));
		for (index, key) in live.keys().enumerate() {
			assert_eq!(
				edited.resolved_range(*key),
				whole.resolved_range(index as u64),
				"step {step}, key {key}"
			);
		}
		assert_eq!(
			edited.runs_in_range(0, 30_000),
			whole.runs_in_range(0, 30_000),
			"step {step}"
		);
	}
}

/// A live join the subscriber placed stays where it was placed after more edits than the
/// change log holds: the subscriber reads what one that saw only the last edit reads,
/// whatever that edit did to the other ranges, rather than placing the join afresh at the
/// live edge, past groups it still owes.
#[test]
fn a_placed_live_join_keeps_its_place_once_the_change_log_overflows() {
	let read = |overflow: bool, last: Edit| {
		let producer = track_producer("test", Info::timed());
		for key in 0..=10 {
			write_group(&producer, key);
		}
		let join = Range {
			start: Start::Live {
				min: Some(Duration::from_millis(5)),
				max: None,
			},
			end: Some(8),
			..Default::default()
		};
		let ahead = Range {
			start: Start::Time(15),
			end: Some(17),
			..Default::default()
		};
		let mut subscriber = producer.subscribe(
			Subscription::default()
				.with_ranges([join, ahead])
				.ordered(Order::Ascending),
		);
		let Poll::Ready(Ok(Some(group))) = subscriber.poll_recv_group(&kio::Waiter::noop()) else {
			panic!("a group to read")
		};
		assert_eq!(group.start, 5);
		for key in 11..=20 {
			write_group(&producer, key);
		}
		// Edited behind the subscriber's back until the log no longer reaches its revision.
		let preferences = subscriber.preferences().clone();
		for _ in 0..if overflow { 40 } else { 0 } {
			let add = Edit {
				add: vec![(2, Range::ALL)],
				..Default::default()
			};
			preferences.edit(add).unwrap();
			let retire = Edit {
				retire: vec![2],
				..Default::default()
			};
			preferences.edit(retire).unwrap();
		}
		preferences.edit(last).unwrap();
		drain_groups(&mut subscriber)
	};
	let lasts = [
		Edit::default(),
		Edit {
			add: vec![(3, Range::span(Some(500), Some(600)).unwrap())],
			..Default::default()
		},
		Edit {
			retire: vec![1],
			..Default::default()
		},
	];
	for last in lasts {
		let name = format!("{last:?}");
		assert_eq!(read(true, last.clone()), read(false, last), "{name}");
	}
}

/// Write a finished one-frame group, presented at its key in milliseconds.
fn write_group(producer: &Producer, key: u64) {
	let mut group = producer.create_empty(group::Info { start: key }).unwrap();
	group
		.write_frame(Frame::new(Timestamp::from_millis(key).unwrap(), &b"x"[..]))
		.unwrap();
	group.finish().unwrap();
}

/// Every group the subscriber hands out right now, in arrival order.
fn drain_groups(subscriber: &mut Subscriber) -> Vec<u64> {
	let mut keys = Vec::new();
	while let Poll::Ready(Ok(Some(group))) = subscriber.poll_recv_group(&kio::Waiter::noop()) {
		keys.push(group.start);
	}
	keys
}

/// A key the publisher aborts and re-creates is handed out once.
#[test]
fn a_recreated_group_is_handed_out_once() {
	let producer = track_producer("test", Info::timed());
	let mut subscriber = producer.subscribe(replay());
	write_group(&producer, 0);
	let open = producer.create_empty(group::Info { start: 1 }).unwrap();
	assert_eq!(drain_groups(&mut subscriber), [1, 0]);

	open.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
	write_group(&producer, 1);
	write_group(&producer, 2);
	assert_eq!(drain_groups(&mut subscriber), [2]);
}

/// A gap is remembered until a group above it is past the budget, max delay or max
/// age alike. Then every group below that one counts as handed out.
#[test]
fn a_gap_is_forgotten_once_a_group_above_it_is_past_the_budget() {
	let budget = Duration::from_millis(10);
	let readers = [
		(Info::timed(), Subscription::default().with_max(budget)),
		(
			Info::timed().with_max_age(budget),
			Subscription::default().with_max(Duration::from_secs(3600)),
		),
	];
	for (info, subscription) in readers {
		let producer = track_producer("test", info);
		let mut subscriber = producer.subscribe(subscription);
		// Group 3 never arrives.
		for key in [0, 1, 2, 4, 5, 6] {
			write_group(&producer, key);
		}
		assert_eq!(drain_groups(&mut subscriber), [6, 5, 4, 2, 1, 0]);
		// Group 4 reaches until group 5 presents at 5ms, so it is past a 10ms budget once
		// the edge presents at 15ms.
		for key in 7..=14 {
			write_group(&producer, key);
			assert_eq!(drain_groups(&mut subscriber), [key]);
			assert_eq!(subscriber.delivered_runs(), 2, "the gap at 3 is kept at {key}");
		}
		write_group(&producer, 15);
		assert_eq!(drain_groups(&mut subscriber), [15]);
		assert_eq!(subscriber.delivered_runs(), 1, "the gap at 3 is forgotten");
		write_group(&producer, 3);
		assert_eq!(drain_groups(&mut subscriber), Vec::<u64>::new());
	}
}

/// An endless track with groups missing remembers only the gaps within the budget, and
/// still delivers an unseen group that arrives late within it.
#[test]
fn an_endless_track_with_gaps_stays_bounded() {
	let producer = track_producer("test", Info::timed());
	// Groups present 1ms apart, so the budget spans ten of them.
	let mut subscriber = producer.subscribe(Subscription::default().with_max(Duration::from_millis(10)));
	let mut most = 0;
	for key in 0..3000u64 {
		// Every third group never arrives.
		if key % 3 == 1 {
			continue;
		}
		write_group(&producer, key);
		assert_eq!(drain_groups(&mut subscriber), [key]);
		most = most.max(subscriber.delivered_runs());
	}
	assert_eq!(most, 5, "the floor and the gaps within the budget");

	// 2998 is within the budget, 2500 far past it.
	write_group(&producer, 2998);
	write_group(&producer, 2500);
	assert_eq!(drain_groups(&mut subscriber), [2998]);
}

/// A newest-first reader that never drains down to the groups the cache evicted under it
/// owes no more runs than the cache holds groups, however long the track runs.
#[test]
fn a_reader_forgets_the_owed_groups_the_cache_evicted() {
	let producer = track_producer("test", Info::timed());
	// Cached throughout, and never stale without a budget, so the oldest-end scan stops here.
	write_group(&producer, 0);
	let mut subscriber = producer.subscribe(Subscription::default().with_ranges([Range::ALL]).with_max(None));
	let waiter = kio::Waiter::noop();
	let (mut most, mut peak) = (0, 0);
	for batch in 1..200u64 {
		// Sparse keys, so no two owed groups merge into one run.
		let (older, newer) = (batch * 10, batch * 10 + 5);
		write_group(&producer, older);
		write_group(&producer, newer);
		peak = peak.max(producer.state.read().lookup.len());
		let Poll::Ready(Ok(Some(group))) = subscriber.poll_recv_group(&waiter) else {
			panic!("batch {batch} hands out a group");
		};
		assert_eq!(group.start, newer, "newest first");
		// The cache lets the older one go before the reader gets down to it, and the
		// last batch's newer one, handed out.
		evict(&producer, older);
		if batch > 1 {
			evict(&producer, newer - 10);
		}
		most = most.max(subscriber.owed_runs());
	}
	assert!(most <= 2 * peak, "{most} owed runs for at most {peak} cached groups");
	// Draining down still reads the group the cache kept.
	assert_eq!(drain_groups(&mut subscriber), [0]);
}

/// A group of one untimed frame at `key`.
fn write_untimed_group(producer: &Producer, key: u64) {
	let mut group = producer.create_empty(group::Info { start: key }).unwrap();
	group
		.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), &b"x"[..]))
		.unwrap();
	group.finish().unwrap();
}

/// The wall clock forgets the gaps on an untimed track, which has no media time to
/// measure them by.
#[test]
fn an_endless_untimed_track_with_gaps_stays_bounded() {
	let producer = track_producer("test", None);
	// Groups arrive 1ms apart, so the budget spans ten of them.
	let mut subscriber = producer.subscribe(Subscription::default().with_max(Duration::from_millis(10)));
	let mut most = 0;
	for key in 0..3000u64 {
		elapse(&producer, Duration::from_millis(1));
		// Every third group never arrives.
		if key % 3 == 1 {
			continue;
		}
		write_untimed_group(&producer, key);
		assert_eq!(drain_groups(&mut subscriber), [key]);
		most = most.max(subscriber.delivered_runs());
	}
	assert_eq!(most, 5, "the floor and the gaps within the budget");

	// 2998 is within the budget, 2500 far past it.
	write_untimed_group(&producer, 2998);
	write_untimed_group(&producer, 2500);
	assert_eq!(drain_groups(&mut subscriber), [2998]);
}

/// A scale-less track's starts are bare numbers, never milliseconds, so groups whose
/// starts jump age by arrival alone, anywhere in the key range.
#[test]
fn a_scale_less_track_ages_by_arrival_alone() {
	let budget = Duration::from_millis(5);
	for base in [0, 1u64 << 61, u64::MAX - 30_000] {
		let producer = track_producer("test", None);
		for offset in [0, 10_000, 20_000] {
			write_untimed_group(&producer, base + offset);
		}
		let subscribe = || producer.subscribe(Subscription::default().with_max(budget));
		// All three arrived at once, so however far apart their starts, none is stale yet.
		assert_eq!(
			drain_groups(&mut subscribe()),
			[base + 20_000, base + 10_000, base],
			"from {base}"
		);
		// Their successors arrived a full budget ago, so only the newest is left.
		elapse(&producer, budget);
		assert_eq!(drain_groups(&mut subscribe()), [base + 20_000], "from {base}");
	}
}

/// Retiring a group written off at the bound keeps a lower group still owed: it arrived
/// after a newer one, so its own successor may be fresh.
#[test]
fn a_group_written_off_at_the_bound_keeps_a_fresh_lower_one_owed() {
	let budget = Duration::from_millis(100);
	let producer = track_producer("test", Info::default().with_max_age(budget));
	let mut reader = producer.subscribe(Subscription::default().with_max(budget));
	write_untimed_group(&producer, 3);
	elapse(&producer, Duration::from_millis(140));
	write_untimed_group(&producer, 2);
	write_untimed_group(&producer, 1);
	// 2 went stale when 3 arrived a full budget ago, but 1's successor 2 arrived 10 ms ago.
	elapse(&producer, Duration::from_millis(10));
	assert_eq!(drain_groups(&mut reader), [3, 1]);
}

/// A scale-less group's end is a bare number, no time, so a group finished whole ages only
/// once a successor arrives, as any other group does.
#[kio::test]
#[cfg(feature = "async")]
async fn a_scale_less_whole_group_ages_only_once_superseded() {
	let producer = track_producer("test", Info::default().with_max_age(Duration::ZERO));
	elapse(&producer, Duration::ZERO);
	let mut group = producer.append_empty(Timestamp::unscaled(0)).unwrap();
	group
		.write_frame(Frame::new(Timestamp::unscaled(0), bytes::Bytes::from_static(b"x")))
		.unwrap();
	group.finish_at(1).unwrap();

	let consumer = producer.consume();
	elapse(&producer, Duration::from_secs(1));
	let fetched = consumer.fetch_group(0, None).now_or_never().unwrap();
	assert!(fetched.is_ok(), "before a successor: {:?}", fetched.err());
	write_untimed_group(&producer, 1);
	let fetched = consumer.fetch_group(0, None).now_or_never().unwrap();
	assert!(
		matches!(fetched, Err(Error::Stream(StreamError::Old))),
		"{:?}",
		fetched.err()
	);
}

/// An empty successor gives the lowest group above a gap no reach, so media time never
/// forgets that gap or any after it. The wall clock still does.
#[test]
fn an_empty_successor_still_lets_the_gaps_go() {
	let producer = track_producer("test", Info::timed());
	let mut subscriber = producer.subscribe(Subscription::default().with_max(Duration::from_millis(10)));
	let mut most = 0;
	for key in 0..3000u64 {
		elapse(&producer, Duration::from_millis(1));
		if key % 3 == 1 {
			continue;
		}
		// Group 2 sits above the first gap, and its successor never presents a frame.
		match key {
			3 => {
				producer
					.create_empty(group::Info { start: key })
					.unwrap()
					.finish()
					.unwrap();
			}
			_ => write_group(&producer, key),
		}
		assert_eq!(drain_groups(&mut subscriber), [key]);
		most = most.max(subscriber.delivered_runs());
	}
	assert_eq!(most, 5, "the floor and the gaps within the budget");
}

/// A gap within the budget below a run of frameless groups is forgotten once the group
/// above it is superseded for a full budget, so the run stops being rescanned.
#[test]
fn a_gap_below_a_frameless_run_lets_the_floor_advance() {
	const RUN: u64 = 100;
	let producer = track_producer("test", Info::timed());
	let mut subscriber = producer.subscribe(Subscription::default().with_max(Duration::from_secs(1)));
	write_group(&producer, 0);
	// Group 1 never arrives.
	let open: Vec<_> = (2..2 + RUN)
		.map(|key| producer.create_empty(group::Info { start: key }).unwrap())
		.collect();
	assert_eq!(
		drain_groups(&mut subscriber),
		(2..2 + RUN).rev().chain([0]).collect::<Vec<_>>()
	);
	assert_eq!(subscriber.delivered_runs(), 2, "the floor and the run above the gap");

	elapse(&producer, Duration::from_secs(1));
	write_group(&producer, 2 + RUN);
	assert_eq!(drain_groups(&mut subscriber), [2 + RUN]);
	assert_eq!(subscriber.delivered_runs(), 1, "the gap is forgotten");
	drop(open);
}

/// Gaps below groups aborted since, but still cached, share the successor past them, so
/// one hand-out that puts them all past the budget forgets every one. The gap below a
/// group still within it is kept. `track_gap_flush` measures the cost.
#[test]
fn gaps_below_aborted_groups_are_forgotten_together() {
	let producer = track_producer("test", Info::timed());
	let mut subscriber = producer.subscribe(Subscription::default().with_max(Duration::from_secs(1)));
	let mut handed = Vec::new();
	for key in (0..20).step_by(2) {
		let mut group = producer.create_empty(group::Info { start: key }).unwrap();
		group
			.write_frame(Frame::new(Timestamp::from_millis(key).unwrap(), &b"x"[..]))
			.unwrap();
		handed.push(group);
	}
	assert_eq!(drain_groups(&mut subscriber).len(), 10);
	for group in handed.drain(..5) {
		group.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
	}
	// Groups 0 to 8 reach until group 10 at 10ms, which a group at 1.01s puts past the
	// budget. Group 10 reaches until 12ms, so the gap at 9 is kept.
	write_group(&producer, 1010);
	assert_eq!(drain_groups(&mut subscriber), [1010]);
	assert_eq!(
		subscriber.delivered_runs(),
		7,
		"the floor at 8, then 10 to 18 and 1010 apart"
	);
}

/// A common wall-clock successor retires the gaps below an aborted prefix, but a
/// later arrival keeps the next gap within its budget.
#[test]
fn wall_time_batches_aborted_gaps_without_forgetting_a_fresh_successor() {
	let budget = Duration::from_secs(1);
	let producer = track_producer("test", None);
	let mut subscriber = producer.subscribe(Subscription::default().with_max(budget));
	let mut open = Vec::new();
	for key in (0..=10).step_by(2) {
		let mut group = producer.create_empty(group::Info { start: key }).unwrap();
		group
			.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), &b"x"[..]))
			.unwrap();
		open.push(group);
	}
	assert_eq!(drain_groups(&mut subscriber), [10, 8, 6, 4, 2, 0]);
	for group in open.drain(..5) {
		group.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
	}
	elapse(&producer, budget / 2);
	write_untimed_group(&producer, 12);
	assert_eq!(drain_groups(&mut subscriber), [12]);
	elapse(&producer, budget / 2);
	write_untimed_group(&producer, 14);
	assert_eq!(drain_groups(&mut subscriber), [14]);
	assert_eq!(subscriber.delivered_runs(), 4, "floor through 8, then 10, 12 and 14");
	assert!(
		!subscriber.record().delivered.contains(9),
		"the next gap is still remembered"
	);
	write_untimed_group(&producer, 11);
	assert_eq!(
		drain_groups(&mut subscriber),
		[11],
		"the gap below fresh group 12 remains"
	);
}

/// A fetched group at a gap's top, ended by its own end and written off for good, judges no
/// key below it: those share the late unstamped group above as successor, which leaves
/// their reach unbounded.
#[kio::test]
#[cfg(feature = "async")]
async fn a_reader_keeps_the_keys_below_a_fetched_group_ended_in_a_gap() {
	let budget = Duration::from_millis(200);
	let producer = track_producer("test", Info::timed().with_max_age(budget));
	producer.received();
	let dynamic = producer.requests();
	let consumer = producer.consume();
	let mut subscriber = producer.subscribe(Subscription::default().with_max(budget));
	write_group(&producer, 0);
	write_group(&producer, 60);
	assert_eq!(drain_groups(&mut subscriber), [60, 0]);
	elapse(&producer, budget / 2);
	producer
		.create_empty(group::Info { start: 40 })
		.unwrap()
		.finish()
		.unwrap();
	assert_eq!(drain_groups(&mut subscriber), [40]);
	let pending = consumer.fetch_group(39, None);
	let request = dynamic.requested_fill_group().await.unwrap();
	let mut fetched = request.accept(Info::timed()).unwrap().expect("a fresh group");
	fetched
		.write_frame(Frame::new(Timestamp::from_millis(39).unwrap(), &b"x"[..]))
		.unwrap();
	fetched.finish_at(40).unwrap();
	pending.await.unwrap();
	// 60 arrived a full budget ago, 40 only half of one.
	elapse(&producer, budget / 2);
	write_group(&producer, 300);
	assert_eq!(drain_groups(&mut subscriber), [300]);
	assert!(!subscriber.record().delivered.contains(38), "38 is still owed");
}

/// A fetched group ended by its own end judges itself by it, not by the group above, whose
/// leading frames may start before that end.
#[kio::test]
#[cfg(feature = "async")]
async fn a_reader_keeps_a_fetched_group_its_own_end_keeps_fresh() {
	let budget = Duration::from_millis(100);
	let producer = track_producer("test", Info::timed().with_max_age(budget));
	producer.received();
	let dynamic = producer.requests();
	let consumer = producer.consume();
	let mut subscriber = producer.subscribe(Subscription::default().with_max(budget));
	write_group(&producer, 0);
	for (key, first) in [(200, 150), (230, 160)] {
		let mut group = producer.create_empty(group::Info { start: key }).unwrap();
		group
			.write_frame(Frame::new(Timestamp::from_millis(first).unwrap(), &b"x"[..]))
			.unwrap();
		group.finish().unwrap();
	}
	assert_eq!(drain_groups(&mut subscriber), [230, 200, 0]);
	let pending = consumer.fetch_group(199, None);
	let request = dynamic.requested_fill_group().await.unwrap();
	let mut fetched = request.accept(Info::timed()).unwrap().expect("a fresh group");
	fetched
		.write_frame(Frame::new(Timestamp::from_millis(140).unwrap(), &b"x"[..]))
		.unwrap();
	fetched.finish_at(200).unwrap();
	pending.await.unwrap();
	elapse(&producer, budget / 2);
	let mut edge = producer.create_empty(group::Info { start: 300 }).unwrap();
	edge.write_frame(Frame::new(Timestamp::from_millis(260).unwrap(), &b"x"[..]))
		.unwrap();
	edge.finish().unwrap();
	assert_eq!(drain_groups(&mut subscriber), [300]);
	// 199 ends 60 ms behind the edge, though 200 starts presenting 110 ms behind it.
	assert!(!subscriber.record().delivered.contains(199), "199 is still owed");
}

/// What a reader's budget fold writes off, over random groups landing in any order (stamped,
/// empty, or yet to start), groups starting, the clock moving, budgets moving, and the cache
/// evicting, is only what each key's own successor puts past the budget then: a reader that
/// folded asks for no fewer keys than one that judges each key alone.
#[test]
fn a_fold_writes_off_only_keys_stale_by_their_own_successor() {
	use rand::{RngExt, SeedableRng};
	const KEYS: u64 = 120;
	let mut rng = rand::rngs::StdRng::seed_from_u64(0x666f6c64);
	for _ in 0..200 {
		// A max age at or under the budget writes a group off for good, and a cache shorter
		// than the budget lets go of groups still bounding the keys below them.
		let max_age = [None, Some(50), Some(100)][rng.random_range(0..3)].map(Duration::from_millis);
		let expiry = Duration::from_millis([150, 400][rng.random_range(0..2)]);
		let producer = Producer::new(
			Arc::new(broadcast::Info {
				pool: cache::Pool::new(cache::Config::default().with_expiry(expiry)),
				..Default::default()
			}),
			"test",
			Info::timed().with_max_age(max_age),
		);
		producer.received();
		let budgets = [20, 50, 100, 250].map(Duration::from_millis);
		let mut subscriber = producer.subscribe(Subscription::default().with_max(budgets[1]));
		// Each key that has drifted past the reader's budget now, as it judges that key alone.
		let stale = |subscriber: &Subscriber, key: u64| {
			let Inner::Plain(cursor) = &subscriber.inner else {
				unreachable!("a plain reader");
			};
			let Poll::Ready(Ok(drift)) = cursor.poll_drift(&cursor.servable, &kio::Waiter::noop()) else {
				return false;
			};
			let (state, budget) = (cursor.state.read(), drift.budget.at(key));
			key < state.cache_floor(budget) || state.drifted(key, &drift.edge, budget)
		};
		// A key the reader wrote off as stale itself stays so until a wider budget offers it
		// again: only what a fold writes off unseen is judged here.
		let written_off = |subscriber: &Subscriber, seen: &mut BTreeSet<u64>| {
			for run in subscriber.record().written_off.iter() {
				seen.extend(run.start..run.end.min(KEYS));
			}
		};
		let mut seen = BTreeSet::new();
		let mut handed = BTreeSet::new();
		let mut landed = BTreeSet::new();
		let mut open = Vec::new();
		let mut log: Vec<String> = Vec::new();
		for _ in 0..80 {
			written_off(&subscriber, &mut seen);
			let before: Vec<bool> = (0..KEYS)
				.map(|key| subscriber.record().delivered.contains(key))
				.collect();
			match rng.random_range(0..10) {
				0..6 => {
					let key = rng.random_range(0..KEYS);
					// One the cache already let go of below its window is refused.
					if landed.insert(key)
						&& let Ok(mut group) = producer.create_empty(group::Info { start: key })
					{
						let form = rng.random_range(0..4);
						log.push(format!("land {key} form {form}"));
						match form {
							0 => {
								group.finish().unwrap();
							}
							1 => open.push(group),
							_ => {
								group
									.write_frame(Frame::new(Timestamp::from_millis(key).unwrap(), &b"x"[..]))
									.unwrap();
								group.finish().unwrap();
							}
						}
					}
				}
				6 if !open.is_empty() => {
					let mut group: group::Producer = open.swap_remove(rng.random_range(0..open.len()));
					log.push(format!("start {}", group.start));
					// The cache may have let it go meanwhile.
					if rng.random_bool(0.5) {
						let _ = group.write_frame(Frame::new(Timestamp::from_millis(group.start).unwrap(), &b"x"[..]));
					}
					let _ = group.finish();
				}
				6..9 => {
					let ms = rng.random_range(1..300);
					log.push(format!("elapse {ms}"));
					elapse(&producer, Duration::from_millis(ms));
				}
				_ => {
					let budget = budgets[rng.random_range(0..budgets.len())];
					log.push(format!("budget {budget:?}"));
					subscriber.update(Subscription::default().with_max(budget)).unwrap();
				}
			}
			let drained = drain_groups(&mut subscriber);
			log.push(format!("  drained={drained:?}"));
			handed.extend(drained);
			written_off(&subscriber, &mut seen);
			for key in 0..KEYS {
				if !before[key as usize]
					&& subscriber.record().delivered.contains(key)
					&& !handed.contains(&key)
					&& !seen.contains(&key)
				{
					assert!(stale(&subscriber, key), "the fold wrote off fresh key {key}: {log:#?}");
				}
			}
		}
	}
}

/// A cached group a fill's stretch ends at judges only itself: a finished one whose own end is
/// past the budget does not stand for the keys above it, whose successor keeps them fresh.
#[test]
#[cfg(feature = "async")]
fn a_stalled_fill_judges_the_gap_after_a_finished_group_by_its_own_successor() {
	let mut producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let mut subscriber = producer.subscribe(within(Duration::from_millis(30), None));
	producer.start_at(100).unwrap();
	write_group(&producer, 100);
	let waiter = kio::Waiter::noop();
	assert!(subscriber.poll_next_group(&waiter).is_pending());
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("below the start is a miss");
	};
	// Both land before the reader polls again; 5 ends at 6, 94 ms behind the edge.
	let mut ended = producer.create_empty(group::Info { start: 5 }).unwrap();
	ended
		.write_frame(Frame::new(Timestamp::from_millis(5).unwrap(), &b"x"[..]))
		.unwrap();
	ended.finish_at(6).unwrap();
	write_group(&producer, 90);
	elapse(&producer, Duration::from_millis(1));
	let _ = subscriber.poll_next_group(&waiter);
	for key in [6, 7, 50, 89] {
		assert!(fill.is_wanted(key), "{key} is fresh by group 90");
	}
	for key in [0, 1, 4] {
		assert!(!fill.is_wanted(key), "{key} is stale by group 5");
	}
}

/// What a reader gives up of a stalled fill, over random groups landing in any order, the
/// clock moving, budgets moving, and the cache expiring groups, is only keys stale by their own
/// successor then: a key a fill still owes is never given up fresh.
#[test]
#[cfg(feature = "async")]
fn a_stalled_fill_is_given_up_only_for_keys_stale_by_their_own_successor() {
	use rand::{RngExt, SeedableRng};
	const KEYS: u64 = 60;
	let mut rng = rand::rngs::StdRng::seed_from_u64(0x66696c6c);
	for _ in 0..300 {
		let expiry = Duration::from_millis([150, 400][rng.random_range(0..2)]);
		let mut producer = Producer::new(
			Arc::new(broadcast::Info {
				pool: cache::Pool::new(cache::Config::default().with_expiry(expiry)),
				..Default::default()
			}),
			"test",
			Info::timed(),
		);
		let dynamic = producer.requests();
		let budgets = [20, 50, 100, 250].map(Duration::from_millis);
		let mut subscriber = producer.subscribe(Subscription::default().with_max(budgets[1]));
		producer.start_at(KEYS).unwrap();
		write_group(&producer, KEYS);
		let waiter = kio::Waiter::noop();
		let stale = |subscriber: &Subscriber, key: u64| {
			let Inner::Plain(cursor) = &subscriber.inner else {
				unreachable!("a plain reader");
			};
			let Poll::Ready(Ok(drift)) = cursor.poll_drift(&cursor.servable, &waiter) else {
				return false;
			};
			let (state, budget) = (cursor.state.read(), drift.budget.at(key));
			key < state.cache_floor(budget) || state.drifted(key, &drift.edge, budget)
		};
		// The handlers take every fill and never answer one.
		let mut fills = Vec::new();
		let mut landed = BTreeSet::new();
		let mut log: Vec<String> = Vec::new();
		for _ in 0..60 {
			let owed = |fills: &[FillGroups]| -> Vec<u64> {
				(0..KEYS)
					.filter(|key| fills.iter().any(|fill| fill.is_wanted(*key)))
					.collect()
			};
			let before = owed(&fills);
			match rng.random_range(0..10) {
				0..5 => {
					let key = rng.random_range(0..KEYS);
					if landed.insert(key) {
						log.push(format!("land {key}"));
						write_group(&producer, key);
					}
				}
				5..9 => {
					let ms = rng.random_range(1..120);
					log.push(format!("elapse {ms}"));
					elapse(&producer, Duration::from_millis(ms));
				}
				_ => {
					let budget = budgets[rng.random_range(0..budgets.len())];
					log.push(format!("budget {budget:?}"));
					subscriber.update(Subscription::default().with_max(budget)).unwrap();
				}
			}
			drain_groups(&mut subscriber);
			while let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) {
				fills.push(fill);
			}
			let after = owed(&fills);
			for key in before {
				if !after.contains(&key) && !landed.contains(&key) {
					assert!(stale(&subscriber, key), "gave up fresh key {key}: {log:#?}");
				}
			}
		}
	}
}

/// An untimed sparse feed whose groups all arrive within the budget keeps every gap
/// and still hands out every group. The hand-out cost stays flat over the retained
/// gaps; `track_sparse_read` measures it.
#[test]
fn an_untimed_sparse_feed_keeps_its_gaps() {
	let producer = untimed_producer();
	let mut subscriber = producer.subscribe(replay());
	for key in (0..2000u64).step_by(2) {
		let mut group = producer.create_empty(group::Info { start: key }).unwrap();
		group
			.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), &b"x"[..]))
			.unwrap();
		group.finish().unwrap();
		assert_eq!(drain_groups(&mut subscriber), [key]);
	}
	assert_eq!(subscriber.delivered_runs(), 1000);
}

/// A live reader of a track whose groups start at sparse keys, each ending whole where the
/// next starts, keeps a bounded record however long the track runs, whether the keys between
/// groups are skipped by the publisher's append or by the upstream's group end:
/// - Under a finite freshness budget (even with a huge pool), `reported` coalesces to O(1)
///   and budget retirement keeps `delivered` + `misses` bounded to the budget window.
/// - Under an unlimited budget and finite cache capacity, pool debt folds both reporting and
///   non-reporting readers to O(1) runs.
///
/// A healthy record peaks at 15 runs (the budget's window of groups), and one left unbounded
/// grows by a run or two per group: without budget retirement (`forget_past_budget`) the
/// budgeted readers reach about `GROUPS` runs, and without debt folding (`Record::fold`) the
/// pooled ones about twice that. `LIMIT` sits just above the healthy peak, so a leak of one
/// run every eight groups still fails.
#[test]
#[cfg(feature = "async")]
fn a_sparse_live_track_keeps_a_bounded_record() {
	#[derive(Clone, Copy, Debug)]
	enum Reader {
		Told,
		Dropped,
		Untold,
		Receive,
		Ordered,
	}
	const GROUPS: u64 = 200;
	const LIMIT: u64 = 24;
	const SPACING: u64 = 17;
	// Live groups start well above key 0, as a timestamp does.
	const BASE: u64 = 1_000_003;
	for reader in [
		Reader::Told,
		Reader::Dropped,
		Reader::Untold,
		Reader::Receive,
		Reader::Ordered,
	] {
		for received in [false, true] {
			// (pool_capacity, max_delay)
			let configs: &[(u64, Option<Duration>)] = &[
				// Finite freshness budget on a roomy pool (no debt folding needed).
				(1 << 40, Some(Duration::from_millis(200))),
				// Unlimited budget under finite pool capacity (debt folding keeps it O(1)).
				(1 << 11, None),
			];
			for &(capacity, max_delay) in configs {
				let (producer, pool) = pooled_producer(capacity);
				if received {
					producer.received();
				}
				let mut subscriber = Some(producer.subscribe(Subscription::default().with_max(max_delay)));
				let mut ordered = match reader {
					Reader::Ordered => subscriber.take().map(Subscriber::ordered),
					_ => None,
				};
				let mut most = 0;
				for n in 0..GROUPS {
					let key = BASE + n * SPACING;
					let span = key..key + SPACING;
					let frame = Frame::new(Timestamp::from_millis(key).unwrap(), &b"x"[..]);
					let group = match received {
						false => producer.append_group(frame).unwrap(),
						true => producer.create_group(frame).unwrap(),
					};
					group.finish_at(span.end).unwrap();
					// A GROUP_END accounts for the starts inside its span.
					if received {
						producer.skip_groups(key + 1..span.end);
					}
					if max_delay.is_some() {
						elapse(&producer, Duration::from_millis(SPACING));
					}
					match (&mut subscriber, &mut ordered) {
						(Some(subscriber), _) => {
							assert_eq!(
								drain_groups(subscriber),
								[key],
								"{reader:?} received={received} max_delay={max_delay:?}"
							);
							match reader {
								Reader::Told => {
									subscriber.record_mut().tell(span, Report::Final);
								}
								Reader::Dropped => {
									drained_drops(subscriber);
									subscriber.record_mut().tell(span, Report::Final);
								}
								Reader::Untold => {
									drained_drops(subscriber);
									subscriber.settle_if_dropping(key);
								}
								_ => {}
							}
							// A reader that tells only its own keys holds a run for each key the pool
							// forgot the skip above before the reader read it, until the pool's debt
							// folds its record: a few, however long the track runs.
							assert!(
								subscriber.record().reported.len() <= 3,
								"{reader:?} received={received} max_delay={max_delay:?}: reported grew to {}",
								subscriber.record().reported.len()
							);
						}
						(None, Some(ordered)) => {
							let mut items = Vec::new();
							while let Poll::Ready(Ok(Some(item))) = ordered.poll_next_item(&kio::Waiter::noop()) {
								items.push(match item {
									Item::Group(group) => group.start,
									Item::Gap { range, .. } => {
										panic!("{reader:?} received={received}: gap {range:?}")
									}
								});
							}
							assert_eq!(items, [key], "{reader:?} received={received}");
						}
						(None, None) => unreachable!(),
					}
					most = most.max(pool.recorded() / super::super::record::RUN_OVERHEAD);
				}
				assert!(
					most <= LIMIT,
					"{reader:?} received={received} max_delay={max_delay:?}: the record grew to {most} runs (limit {LIMIT})"
				);
			}
		}
	}
}

/// A group whose key was reported dropped and then arrives whole later is never silently
/// marked delivered: both an arrival-order subscriber and a key-order reader that has not
/// passed it still deliver the group.
#[test]
#[cfg(feature = "async")]
fn a_late_whole_group_after_a_reported_drop_is_still_delivered() {
	let oldest = || {
		Subscription::default().with_ranges([Range {
			start: Start::Oldest,
			end: None,
			..Default::default()
		}])
	};
	for ordered_mode in [false, true] {
		let (producer, _pool) = pooled_producer(1 << 30);
		producer.received();
		let mut sub = producer.subscribe(oldest());
		let mut group0 = producer.create_empty(group::Info { start: 100 }).unwrap();
		group0
			.write_frame(Frame::new(Timestamp::from_millis(100).unwrap(), &b"a"[..]))
			.unwrap();
		group0.finish_at(110).unwrap();
		producer.skip_groups(101..110);

		if ordered_mode {
			let mut ord = sub.ordered();
			assert!(matches!(
				ord.poll_next_item(&kio::Waiter::noop()),
				Poll::Ready(Ok(Some(Item::Group(g)))) if g.start == 100
			));
			// Drop 120 (coalesced with skip 121..130) while 110 is still open/owed.
			producer.give_up(120..121, Hole::Drop);
			producer.skip_groups(121..130);
			// Polling registers drop 120 in `reported` + `gaps`, blocked behind owed 110.
			assert!(ord.poll_next_item(&kio::Waiter::noop()).is_pending());
			// Now 110 and 120 both arrive whole!
			let mut g1 = producer.create_empty(group::Info { start: 110 }).unwrap();
			g1.write_frame(Frame::new(Timestamp::from_millis(110).unwrap(), &b"b"[..]))
				.unwrap();
			g1.finish_at(120).unwrap();
			producer.skip_groups(111..120);
			let mut g2 = producer.create_empty(group::Info { start: 120 }).unwrap();
			g2.write_frame(Frame::new(Timestamp::from_millis(120).unwrap(), &b"c"[..]))
				.unwrap();
			g2.finish_at(130).unwrap();
			let mut got = Vec::new();
			while let Poll::Ready(Ok(Some(item))) = ord.poll_next_item(&kio::Waiter::noop()) {
				if let Item::Group(g) = item {
					got.push(g.start);
				}
			}
			assert_eq!(got, [110, 120], "ordered reader must deliver late whole group 120");
		} else {
			assert_eq!(drain_groups(&mut sub), [100]);
			producer.give_up(110..111, Hole::Drop);
			producer.skip_groups(111..120);
			let drops = drained_drops(&mut sub);
			assert!(drops.iter().any(|(s, e)| (*s..*e).contains(&110)));
			// Late whole group 110 arrives after its drop was reported.
			let mut group1 = producer.create_empty(group::Info { start: 110 }).unwrap();
			group1
				.write_frame(Frame::new(Timestamp::from_millis(110).unwrap(), &b"b"[..]))
				.unwrap();
			group1.finish_at(120).unwrap();
			assert_eq!(
				drain_groups(&mut sub),
				[110],
				"arrival reader must still deliver late whole group 110"
			);
		}
	}
}

/// A lagging lite-07 viewer whose publisher reports stale `OLD` drops alternating with skips
/// keeps a bounded record, and a `Receive`-only reader with an unbounded budget keeps a
/// bounded record even when `GROUP_END` skips land after the next group opens.
#[test]
#[cfg(feature = "async")]
fn lagging_stale_drops_and_late_group_end_keep_a_bounded_record() {
	const GROUPS: u64 = 2000;
	const SPACING: u64 = 17;
	const BASE: u64 = 1_000_003;

	// Case 1: lagging wire viewer receiving stale OLD drops + skips.
	let (producer, pool) = pooled_producer(1 << 40);
	producer.received();
	let mut sub = producer.subscribe(Subscription::default().with_start(0).with_max(Duration::from_secs(1)));
	let mut most = 0;
	for n in 0..GROUPS {
		let key = BASE + n * SPACING;
		producer.give_up(key..key + 1, Hole::stale(Duration::from_secs(1)));
		producer.skip_groups(key + 1..key + SPACING);
		drained_drops(&mut sub);
		most = most.max(pool.recorded() / super::super::record::RUN_OVERHEAD);
	}
	assert!(most <= 8, "lagging stale drops grew record to {most} runs");

	// Case 2: Receive-only reader with unbounded budget (`Start::Oldest`) and out-of-order
	// `GROUP_END` skips arriving after the next group opens, bounded under finite pool capacity.
	let (producer, pool) = pooled_producer(64 * 1024);
	producer.received();
	let mut sub = producer.subscribe(Subscription::default().with_ranges([Range {
		start: Start::Oldest,
		end: None,
		..Default::default()
	}]));
	let mut open: Option<(u64, group::Producer)> = None;
	let mut most = 0;
	for n in 0..GROUPS {
		let key = BASE + n * SPACING;
		let mut group = producer.create_empty(group::Info { start: key }).unwrap();
		group
			.write_frame(Frame::new(Timestamp::from_millis(key).unwrap(), &b"x"[..]))
			.unwrap();
		assert_eq!(drain_groups(&mut sub), [key]);
		if let Some((prev, prev_group)) = open.take() {
			let _ = prev_group.finish_at(key);
			producer.skip_groups(prev + 1..key);
		}
		open = Some((key, group));
		most = most.max(pool.recorded() / super::super::record::RUN_OVERHEAD);
	}
	if let Some((_, prev_group)) = open.take() {
		let _ = prev_group.finish();
	}
	assert!(most <= 600, "out-of-order GROUP_END grew record to {most} runs");
}

/// A drop-reporting reader (plain or behind a front) under cache pool debt never absorbs
/// unreported skips on hand-out, so `Record::fold` cannot mark them `Final` before
/// `poll_drop` emits `SUBSCRIBE_SKIP`.
#[test]
#[cfg(feature = "async")]
fn a_reporting_reader_under_pool_debt_never_loses_an_unreported_skip() {
	let from_zero = || {
		Subscription::default().with_ranges([Range {
			start: Start::Time(0),
			end: None,
			..Default::default()
		}])
	};
	// Tracks opened in an inert pool, so the shrink below is paid on hand-out: a shrink
	// evicts at once from a track opened under a capacity, before the hand-out this
	// exercises.
	// Plain subscriber under pool debt.
	{
		let pool = cache::Pool::unbounded();
		let producer = track_producer_pooled("test", pool.clone());
		pool.resize(1 << 20);
		producer.received();
		let mut sub = producer.subscribe(from_zero());
		// Mark as drop-reporting (as TrackRun does before receiving groups).
		assert!(sub.poll_drop(&kio::Waiter::noop()).is_pending());

		let mut g0 = producer.create_empty(group::Info { start: 0 }).unwrap();
		g0.write_frame(Frame::new(Timestamp::from_millis(0).unwrap(), &b"a"[..]))
			.unwrap();
		g0.finish_at(10).unwrap();
		producer.skip_groups(1..10);
		assert_eq!(drain_groups(&mut sub), [0]);

		let mut g1 = producer.create_empty(group::Info { start: 10 }).unwrap();
		g1.write_frame(Frame::new(Timestamp::from_millis(10).unwrap(), &b"b"[..]))
			.unwrap();
		g1.finish_at(20).unwrap();
		producer.skip_groups(11..20);

		// Shrink the pool below what the track holds so handing out group 10 triggers
		// debt folding in `settle_record`.
		pool.resize(1);
		assert_eq!(drain_groups(&mut sub), [10]);
		let drops = drained_drops(&mut sub);
		assert!(
			drops.contains(&(1, 10)) && drops.contains(&(11, 20)),
			"unreported skips must survive pool debt: {drops:?}"
		);
	}
	// Front (resume) subscriber under pool debt.
	{
		let pool = crate::cache::Pool::unbounded();
		let broadcast = Arc::new(broadcast::Info {
			pool: pool.clone(),
			..Default::default()
		});
		let routes = super::super::resume::Producer::new();
		let logical = Request::new(broadcast.clone(), "sparse")
			.routes(routes.consume())
			.accept(crate::track::Info::timed());
		let source = Producer::new(broadcast, "sparse", crate::track::Info::timed());
		source.received();
		routes.serve(source.consume());
		pool.resize(1 << 20);

		let mut sub = match logical.consume().subscribe(from_zero()).poll_ok(&kio::Waiter::noop()) {
			Poll::Ready(Ok(sub)) => sub,
			_ => panic!("logical subscription should resolve"),
		};
		assert!(sub.poll_drop(&kio::Waiter::noop()).is_pending());

		let mut g0 = source.create_empty(group::Info { start: 0 }).unwrap();
		g0.write_frame(Frame::new(Timestamp::from_millis(0).unwrap(), &b"a"[..]))
			.unwrap();
		g0.finish_at(10).unwrap();
		source.skip_groups(1..10);
		assert_eq!(drain_groups(&mut sub), [0]);

		let mut g1 = source.create_empty(group::Info { start: 10 }).unwrap();
		g1.write_frame(Frame::new(Timestamp::from_millis(10).unwrap(), &b"b"[..]))
			.unwrap();
		g1.finish_at(20).unwrap();
		source.skip_groups(11..20);

		pool.resize(1);
		assert_eq!(drain_groups(&mut sub), [10]);
		let drops = drained_drops(&mut sub);
		assert!(
			drops.contains(&(1, 10)) && drops.contains(&(11, 20)),
			"front reader unreported skips must survive pool debt: {drops:?}"
		);
	}
}

/// A peer that keeps moving its ranges to a disjoint single group, up or down the track,
/// grows no record however long it hops, at any capacity: each gap its ranges leave
/// behind is retired once they no longer cover it.
#[test]
fn a_reader_hopping_between_single_groups_keeps_a_bounded_record() {
	const HOPS: u64 = 200;
	for capacity in [0, 1 << 30] {
		for descending in [false, true] {
			let (producer, _pool) = pooled_producer(capacity);
			let mut keys: Vec<u64> = (0..HOPS).map(|hop| 2 * hop).collect();
			if descending {
				keys.reverse();
			}
			let mut subscriber = producer.subscribe(Subscription::default().with_range(keys[0]..keys[0] + 1));
			let mut most = 0;
			for key in keys {
				subscriber
					.update(Subscription::default().with_range(key..key + 1))
					.unwrap();
				write_group(&producer, key);
				assert_eq!(
					drain_groups(&mut subscriber),
					[key],
					"capacity {capacity}, descending {descending}"
				);
				most = most.max(subscriber.delivered_runs() + subscriber.record().reported.len());
			}
			assert!(most <= 4, "capacity {capacity}, descending {descending}: {most} runs");
		}
	}
}

/// A gap a hopping reader's ranges left behind was never handed out, so ranges that cover
/// it again still get its group. The record forgot the stretch around it, so a group
/// handed out there before may come again.
#[test]
fn a_reader_hopping_back_gets_the_gaps_it_left() {
	let (producer, _pool) = pooled_producer(1 << 30);
	for key in 0..8 {
		write_group(&producer, key);
	}
	let mut subscriber = producer.subscribe(Subscription::default().with_range(0..1));
	for key in [0, 2, 4, 6] {
		subscriber
			.update(Subscription::default().with_range(key..key + 1))
			.unwrap();
		assert_eq!(drain_groups(&mut subscriber), [key]);
	}
	subscriber.update(Subscription::default().with_range(0..8)).unwrap();
	let served = drain_groups(&mut subscriber);
	for gap in [1, 3, 5, 7] {
		assert!(served.contains(&gap), "{gap} missing from {served:?}");
	}
}

/// A reader whose ranges never move, with no delay budget, at capacity 0, whose upstream
/// takes every fill and never answers one: the cache evicts every other group before the
/// reader takes it, each a gap of its own. Its unanswered asks stay within its allowance,
/// so neither they nor its record grow however long the feed runs.
#[test]
#[cfg(feature = "async")]
fn an_upstream_that_never_answers_keeps_a_bounded_record() {
	const GROUPS: u64 = 400;
	for order in [Order::Ascending, Order::Descending] {
		let (producer, _pool) = pooled_producer(0);
		let dynamic = producer.requests();
		let mut subscriber = producer.subscribe(Subscription::default().with_range(0..).ordered(order));
		let waiter = kio::Waiter::noop();
		let mut fills = Vec::new();
		let (mut most_runs, mut most_asks) = (0, 0);
		for key in 0..GROUPS {
			write_group(&producer, key);
			if key % 2 == 0 {
				if key > 0 {
					evict(&producer, key - 1);
				}
				drain_groups(&mut subscriber);
				drained_drops(&mut subscriber);
			}
			while let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) {
				fills.push(fill);
			}
			fills.retain(|fill| fill.wanted().is_some());
			let record = subscriber.record();
			most_runs = most_runs.max(subscriber.delivered_runs() + record.reported.len() + record.pending.len());
			most_asks = most_asks.max(fills.len());
		}
		assert!(most_asks <= 2, "{order:?}: {most_asks} fills unanswered at once");
		assert!(most_runs <= 4, "{order:?}: the record grew to {most_runs} runs");
	}
}

/// One ask for a long run below where the feed starts, which upstream never answers, split
/// by groups arriving late at every other key inside it: the fragments past the reader's
/// allowance go back to waiting unasked, so the record stays bounded as the arrivals split it.
#[test]
#[cfg(feature = "async")]
fn an_ask_split_by_late_arrivals_keeps_a_bounded_record() {
	const GROUPS: u64 = 400;
	let (mut producer, _pool) = pooled_producer(0);
	let dynamic = producer.requests();
	let mut subscriber = producer.subscribe(Subscription::default().with_range(0..).ordered(Order::Ascending));
	producer.start_at(GROUPS).unwrap();
	write_group(&producer, GROUPS);
	let waiter = kio::Waiter::noop();
	drain_groups(&mut subscriber);
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("everything below the start is a miss");
	};
	assert_eq!((fill.start().group, fill.end()), (0, GROUPS));
	let mut most = 0;
	for key in (0..GROUPS).step_by(2) {
		write_group(&producer, key);
		drain_groups(&mut subscriber);
		drained_drops(&mut subscriber);
		let record = subscriber.record();
		most = most.max(subscriber.delivered_runs() + record.reported.len() + record.pending.len());
	}
	assert!(most <= 6, "the record grew to {most} runs");
}

/// A track whose newest group is `newest`, every group fresh to [`replay`].
#[cfg(feature = "async")]
fn quiet_track(newest: u64) -> Producer {
	let mut producer = track_producer("test", Info::timed());
	for millis in 0..=newest {
		append_at(&mut producer, millis);
	}
	producer
}

/// A live range merged with one starting past the live edge still starts at the newest
/// group, and the aggregate keeps both rather than flooring the live one at the higher
/// start. The later start is a time the newest group contains, so both read it.
#[test]
#[cfg(feature = "async")]
fn a_live_range_merged_with_one_above_the_live_edge_gets_the_newest_group() {
	let mut producer = quiet_track(3);
	let mut ahead = producer.subscribe(replay().with_range(4..));
	let mut live = producer.subscribe(live_join());
	assert_eq!(
		producer.subscription().unwrap().ranges,
		[vec![Range::groups(4..)], live_join().ranges].concat()
	);
	assert_eq!(drain(&mut ahead), vec![3]);
	assert_eq!(drain(&mut live), vec![3]);

	append_at(&mut producer, 4);
	assert_eq!(drain(&mut ahead), vec![4]);
	assert_eq!(drain(&mut live), vec![4]);
}

/// A live range on a track with no groups yet starts at the first one to arrive.
#[test]
#[cfg(feature = "async")]
fn a_live_range_on_an_empty_track_starts_at_the_first_group() {
	let mut producer = track_producer("test", Info::timed());
	let mut live = producer.subscribe(live_join());
	assert_eq!(drain(&mut live), Vec::<u64>::new());
	append_at(&mut producer, 0);
	append_at(&mut producer, 1);
	assert_eq!(drain(&mut live), vec![1, 0]);
}

/// A received copy's fetched backfill past the newest group its feed delivered moves no
/// live join, whether the copy had a group at subscribe or not.
#[kio::test]
#[cfg(feature = "async")]
async fn a_live_range_ignores_a_fetched_group_past_the_newest_group() {
	let producer = track_producer("test", Info::timed());
	producer.received();
	let dynamic = producer.requests();
	let consumer = producer.consume();
	let mut early = producer.subscribe(live_join());
	let _fetching = consumer.fetch_group(5, None);
	let req = dynamic.requested_fill_group().now_or_never().unwrap().unwrap();
	req.accept(None).unwrap().expect("a fresh group").finish().unwrap();
	producer
		.create_empty(group::Info { start: 0 })
		.unwrap()
		.finish()
		.unwrap();
	let mut late = producer.subscribe(live_join());
	assert_eq!(drain(&mut early), vec![0]);
	assert_eq!(drain(&mut late), vec![0]);
}

/// A live join on an empty track starts at the first group to arrive, even once that group
/// is evicted before the subscriber reads.
#[test]
#[cfg(feature = "async")]
fn a_live_join_on_an_empty_track_survives_its_first_group_leaving() {
	let producer = untimed_producer();
	let mut behind = producer.subscribe(live_join());
	let write = |key| {
		let mut group = producer.create_empty(group::Info { start: key }).unwrap();
		group
			.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), &b"x"[..]))
			.unwrap();
		group.finish().unwrap();
	};
	write(10);
	elapse(&producer, cache::DEFAULT_EXPIRY + Duration::from_secs(1));
	write(11);
	assert!(!producer.state.read().lookup.contains_key(&10), "group 10 evicted");
	write(8);
	assert_eq!(drain(&mut behind), vec![11], "8 starts below the join, at 10");
}

/// A live join buffers its lag behind the live edge, whatever a range starting past the
/// edge merged beside it asks for: that one reads from the newest group, which contains its
/// start.
#[test]
#[cfg(feature = "async")]
fn a_buffering_join_merged_with_one_above_the_live_edge_keeps_its_backlog() {
	let mut producer = quiet_track(5);
	let mut ahead = producer.subscribe(replay().with_range(8..));
	let lag = Range::from(Start::Live {
		min: Some(Duration::from_millis(2)),
		max: Some(Duration::from_secs(30)),
	});
	let mut behind = producer.subscribe(Subscription::default().with_ranges([lag]));
	assert_eq!(producer.subscription().unwrap().ranges, vec![Range::groups(8..), lag]);
	assert_eq!(drain(&mut behind), vec![5, 4, 3]);

	for millis in 6..=8 {
		append_at(&mut producer, millis);
	}
	assert_eq!(drain(&mut behind), vec![8, 7, 6]);
	assert_eq!(drain(&mut ahead), vec![8, 7, 6, 5]);
}

/// A join on an untimed track reaching back past every group replays only what the wall
/// clock hasn't made stale.
#[test]
#[cfg(feature = "async")]
fn an_untimed_join_reaching_back_replays_what_is_still_fresh() {
	let mut producer = untimed_producer();
	for _ in 0..5 {
		append_untimed(&mut producer);
		elapse(&producer, Duration::from_secs(1));
	}
	let mut subscriber = producer.subscribe(within(Duration::from_millis(1500), None));
	assert_eq!(drain(&mut subscriber), vec![4, 3]);
}

/// A group `key` whose first frame lands at `millis`, or the write's refusal. A
/// refused group is aborted, as a caller would.
fn start_at_millis(producer: &Producer, key: u64, millis: u64) -> Result<group::Producer> {
	let mut group = producer.create_empty(group::Info { start: key })?;
	match group.write_frame(Frame::new(Timestamp::from_millis(millis).unwrap(), &b"x"[..])) {
		Ok(()) => Ok(group),
		Err(err) => {
			group.handle().abort(err.clone()).unwrap();
			Err(err)
		}
	}
}

/// Take group `key` out of the cache as eviction does.
fn evict(producer: &Producer, key: u64) {
	producer.modify().unwrap().evict_group(key, group::Abort::Evicted);
}

/// A rewound first frame is refused and leaves the group as it was, so the publisher can
/// still write a start at or after the group before it.
#[test]
fn an_appended_rewind_is_refused() {
	let mut producer = track_producer("test", Info::timed());
	append_at(&mut producer, 1000);

	let mut group = producer.append_next().unwrap();
	let refused = group.write_frame(Frame::new(Timestamp::from_millis(500).unwrap(), &b"x"[..]));
	assert!(
		matches!(refused, Err(Error::Stream(StreamError::TimestampMismatch))),
		"{refused:?}"
	);
	assert_eq!(group.frame_count(), 0);
	assert_eq!(group.handle().timestamp(), None);

	// Starts strictly increase, so an equal start is refused like a rewind.
	let tie = group.write_frame(Frame::new(Timestamp::from_millis(1000).unwrap(), &b"x"[..]));
	assert!(
		matches!(tie, Err(Error::Stream(StreamError::TimestampMismatch))),
		"{tie:?}"
	);
	group
		.write_frame(Frame::new(Timestamp::from_millis(1001).unwrap(), &b"x"[..]))
		.unwrap();
}

/// The one-shot write ends the group it appended rather than leaving it open.
#[test]
fn a_rewound_single_frame_group_is_aborted() {
	let mut producer = track_producer("test", Info::timed());
	append_at(&mut producer, 1000);
	let refused = producer.write_frame(Frame::new(Timestamp::from_millis(500).unwrap(), &b"x"[..]));
	assert!(
		matches!(refused, Err(Error::Stream(StreamError::TimestampMismatch))),
		"{refused:?}"
	);
	// Aborted, so the track reclaims it at once.
	assert!(!producer.state.read().lookup.contains_key(&500));
}

/// Groups land out of key order, so a start is bounded from above as well as below.
#[test]
fn a_rewind_is_refused_whichever_group_lands_first() {
	let producer = track_producer("test", Info::timed());
	start_at_millis(&producer, 5, 1000).unwrap().finish().unwrap();
	assert!(matches!(
		start_at_millis(&producer, 3, 2000),
		Err(Error::Stream(StreamError::TimestampMismatch))
	));
	start_at_millis(&producer, 3, 500).unwrap().finish().unwrap();
	for millis in [400, 500, 1000] {
		assert!(matches!(
			start_at_millis(&producer, 4, millis),
			Err(Error::Stream(StreamError::TimestampMismatch))
		));
	}
	start_at_millis(&producer, 4, 800).unwrap().finish().unwrap();
}

/// The batched and streamed writes check frame 0 the same way, before writing anything.
#[test]
fn every_write_path_refuses_a_rewind() {
	let mut producer = track_producer("test", Info::timed());
	append_at(&mut producer, 1000);
	let rewound = Timestamp::from_millis(500).unwrap();

	let mut batched = producer.append_next().unwrap();
	let mut frames = frame::Buffer::<4>::new();
	frames
		.push(frame::Frame::new(rewound, bytes::Bytes::from_static(b"x")))
		.unwrap();
	assert!(matches!(
		batched.write_frames(&mut frames),
		Err(Error::Stream(StreamError::TimestampMismatch))
	));
	assert_eq!(frames.len(), 1, "the batch is left to retry");
	assert_eq!(batched.frame_count(), 0);

	let streamed = producer.append_next().unwrap();
	let handle = streamed.handle();
	let refused = streamed
		.create_frame(frame::Info {
			size: 1,
			timestamp: rewound,
		})
		.err();
	assert!(
		matches!(refused, Some(Error::Stream(StreamError::TimestampMismatch))),
		"{refused:?}"
	);
	assert_eq!(handle.frame_count(), 0);
	assert!(handle.is_aborted(), "a refused frame aborts its group");
}

/// Eviction is not a key prefix: a group stamped after its predecessor was evicted
/// is still held above it, though an older group survives below.
#[test]
fn an_evicted_predecessor_still_bounds_a_delayed_stamp() {
	let producer = track_producer("test", Info::timed());
	start_at_millis(&producer, 0, 0).unwrap().finish().unwrap();
	start_at_millis(&producer, 1, 1000).unwrap().finish().unwrap();
	let mut delayed = producer.create_empty(group::Info { start: 2 }).unwrap();
	evict(&producer, 1);

	let refused = delayed.write_frame(Frame::new(Timestamp::from_millis(500).unwrap(), &b"x"[..]));
	assert!(
		matches!(refused, Err(Error::Stream(StreamError::TimestampMismatch))),
		"{refused:?}"
	);
	delayed
		.write_frame(Frame::new(Timestamp::from_millis(1500).unwrap(), &b"x"[..]))
		.unwrap();
}

/// A group at or below the eviction watermark is checked against what survives, and
/// otherwise accepted unverified: it bounds no later group, so a refetch of evicted
/// history is never refused on its account, and it drives no media-time expiry.
#[test]
fn a_late_group_below_the_watermark_is_unverified() {
	let producer = track_producer("test", Info::timed());
	for (key, millis) in [(0, 1000), (1, 2000), (2, 3000), (3, 4000)] {
		start_at_millis(&producer, key, millis).unwrap().finish().unwrap();
	}
	evict(&producer, 1);
	evict(&producer, 2);

	// Below the surviving group 0, or above the watermark at group 2.
	for millis in [500, 3500] {
		assert!(matches!(
			start_at_millis(&producer, 1, millis),
			Err(Error::Stream(StreamError::TimestampMismatch))
		));
	}
	let late = start_at_millis(&producer, 1, 2900).unwrap();
	assert_eq!(late.handle().bound(), None, "a late group bounds nothing");
	assert_eq!(late.handle().timestamp(), None, "nor drives media-time expiry");

	// Group 2 really started before late group 1 claimed to.
	start_at_millis(&producer, 2, 2500).unwrap().finish().unwrap();
}

/// Subscribers may have seen an aborted group's start, so a replacement at its key
/// leaves that start as the watermark, and no later group can start before it.
#[test]
fn a_replaced_aborted_group_still_bounds_later_ones() {
	let producer = track_producer("test", Info::timed());
	start_at_millis(&producer, 0, 1000)
		.unwrap()
		.handle()
		.abort(Error::Stream(StreamError::Cancel))
		.unwrap();
	let replacement = start_at_millis(&producer, 0, 500).unwrap();
	assert_eq!(replacement.handle().bound(), None, "a late replacement bounds nothing");
	assert!(matches!(
		start_at_millis(&producer, 1, 600),
		Err(Error::Stream(StreamError::TimestampMismatch))
	));
	start_at_millis(&producer, 1, 1500).unwrap().finish().unwrap();
}

/// A group received from past its first frame stamps a later frame, which may overlap
/// the next group's start. It has no known start, so it is neither checked nor a bound.
#[test]
fn a_resumed_partial_group_is_neither_checked_nor_a_bound() {
	let producer = track_producer("test", Info::timed());
	start_at_millis(&producer, 0, 1000).unwrap().finish().unwrap();
	let mut partial = producer.create_empty(group::Info { start: 1 }).unwrap();
	partial.start_at(3).unwrap();
	partial
		.write_frame(Frame::new(Timestamp::from_millis(2100).unwrap(), &b"x"[..]))
		.unwrap();
	start_at_millis(&producer, 2, 2000).unwrap().finish().unwrap();
}

/// An untimed track has no timeline, so its groups land in any order.
#[test]
fn an_untimed_track_takes_groups_in_any_order() {
	let producer = untimed_producer();
	for key in [5, 3, 4] {
		let mut group = producer.create_empty(group::Info { start: key }).unwrap();
		group
			.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), &b"x"[..]))
			.unwrap();
	}
}

/// A subscriber reads only its own ranges, whatever another subscriber's widen the
/// aggregate to, in arrival order and in key order alike.
#[test]
#[cfg(feature = "async")]
fn a_subscriber_reads_only_its_own_ranges() {
	let mut producer = track_producer("test", Info::timed());
	let mut everything = producer.subscribe(replay());
	let ranges = [Range::groups(1..3), Range::groups(5..)];
	let mut mine = producer.subscribe(replay().with_ranges(ranges));
	let mut ordered = producer.subscribe(replay().with_ranges(ranges)).ordered();
	for second in 0..7 {
		append_at(&mut producer, second * 1000);
	}
	assert_eq!(drain(&mut everything), vec![6, 5, 4, 3, 2, 1, 0]);
	assert_eq!(drain(&mut mine), vec![6, 5, 2, 1]);
	assert_eq!(drain_ordered(&mut ordered), vec![1, 2, 5, 6]);
}

/// Replacing the ranges re-offers what the old ones held back, and a live join starts at
/// the latest group as of the update, not the subscribe.
#[test]
#[cfg(feature = "async")]
fn replaced_ranges_resolve_again() {
	let mut producer = track_producer("test", Info::timed());
	let mut subscriber = producer.subscribe(replay().with_range(0..2));
	for second in 0..4 {
		append_at(&mut producer, second * 1000);
	}
	assert_eq!(drain(&mut subscriber), vec![1, 0]);

	subscriber.update(replay().with_range(0..)).unwrap();
	assert_eq!(
		drain(&mut subscriber),
		vec![3, 2],
		"held back, now in range, newest first"
	);

	// The latest group is 3 now, so the join starts there.
	let mut late = producer.subscribe(replay().with_range(..1));
	assert_eq!(drain(&mut late), vec![0]);
	late.update(live_join()).unwrap();
	assert_eq!(drain(&mut late), vec![3]);
	append_at(&mut producer, 4000);
	assert_eq!(drain(&mut late), vec![4]);
}

/// A cap moving beside fixed ranges owes, of every cached group, exactly what was owed and
/// is still admitted, and what is newly admitted: what the cap gains is owed where the
/// cache holds a group now, and what it loses is cut from what is owed.
#[test]
fn a_moving_cap_owes_what_it_newly_admits() {
	let seed = std::cell::Cell::new(0x2545_f491_4f6c_dd1d_u64);
	let next = |bound: u64| {
		let mut x = seed.get();
		x ^= x << 13;
		x ^= x >> 7;
		x ^= x << 17;
		seed.set(x);
		x % bound
	};
	let at = |millis| Timestamp::from_millis(millis).unwrap();
	const KEYS: u64 = 40;
	let mut owed = 0;
	for round in 0..150 {
		let producer = track_producer("test", Info::timed());
		// One open range, and fixed ranges around and above where the feed starts.
		let ranges = std::iter::once(Range {
			start: crate::track::Start::Time(next(KEYS)),
			end: None,
			..Default::default()
		})
		.chain((0..1 + next(6)).map(|_| {
			let start = next(KEYS);
			Range::groups(start..start + 1 + next(3))
		}));
		let mut subscriber = producer.subscribe(Subscription::default().with_ranges(ranges));
		let mut groups = Vec::new();
		for step in 0..30 {
			let key = next(KEYS);
			match next(5) {
				0 | 1 => {
					if let Ok(mut group) = producer.create_empty(group::Info { start: key }) {
						if next(2) == 0 {
							group
								.write_frame(Frame::new(at(key * 20), bytes::Bytes::from_static(b"x")))
								.unwrap();
						}
						groups.push(group);
					}
				}
				2 => {
					if let Some(group) = groups.iter_mut().find(|group| group.start == key)
						&& group.handle().timestamp().is_none()
					{
						let _ = group.write_frame(Frame::new(at(key * 20), bytes::Bytes::from_static(b"x")));
					}
				}
				3 => match next(4) {
					// The cap moves, and now and then lifts.
					0 => subscriber.set_range(..),
					_ => subscriber.set_range(..next(KEYS + 1)),
				},
				_ => {
					// Read now and then, so the walk passes groups and owes them again.
					let _ = subscriber.poll_recv_group(&kio::Waiter::noop());
				}
			}
			let Inner::Plain(cursor) = &mut subscriber.inner else {
				unreachable!("a local subscriber reads its own cursor");
			};
			cursor.sync();
			let (before, was, primed) = (
				cursor.filter.admitted.runs(),
				cursor.filter.owed.clone(),
				cursor.filter.admitted_at.is_some(),
			);
			cursor.admit();
			let now = cursor.filter.admitted.runs();
			let held = |runs: &[ops::RangeInclusive<u64>], key: u64| runs.iter().any(|run| run.contains(&key));
			let cached: Vec<u64> = cursor.state.read().lookup.keys().copied().collect();
			for key in cached {
				let expected = primed && held(&now, key) && (was.contains(&key) || !held(&before, key));
				assert_eq!(
					cursor.filter.owed.contains(&key),
					expected,
					"round {round} step {step}: group {key}, admitted {before:?} then {now:?}, owed {was:?}"
				);
				owed += usize::from(expected);
			}
			for run in cursor.filter.owed.iter() {
				assert!(
					cursor.filter.admitted.overlapping(run.clone()) == vec![run.clone()],
					"round {round} step {step}: owed {run:?} beyond {now:?}"
				);
			}
		}
	}
	assert!(owed > 100, "only {owed} groups owed");
}

/// A narrow reader under an open aggregate passes the groups outside its range holding
/// nothing for them, however many arrive, and widening its ranges still serves the
/// ones the cache holds in the new span, newest first and once each.
#[test]
#[cfg(feature = "async")]
fn a_narrow_reader_holds_nothing_for_excluded_groups() {
	let producer = track_producer("test", Info::timed());
	let _wide = producer.subscribe(replay());
	let mut narrow = producer.subscribe(replay().with_range(0..2));
	for key in 0..1000 {
		producer
			.create_empty(group::Info { start: key })
			.unwrap()
			.finish()
			.unwrap();
	}
	assert_eq!(drain(&mut narrow), vec![1, 0]);
	let Inner::Plain(cursor) = &narrow.inner else {
		unreachable!()
	};
	assert!(cursor.filter.owed.is_empty(), "nothing owed for excluded groups");
	assert_eq!(cursor.filter.admitted.runs().len(), 1, "only the range is kept");

	narrow
		.update(replay().with_ranges([Range::groups(0..2), Range::groups(5..8)]))
		.unwrap();
	assert_eq!(drain(&mut narrow), vec![7, 6, 5]);
	narrow.set_range(..9);
	narrow.update(replay().with_range(0..)).unwrap();
	assert_eq!(drain(&mut narrow), vec![8, 4, 3, 2]);
	narrow.set_range(..);
	assert_eq!(drain(&mut narrow), (9..1000).rev().collect::<Vec<_>>());
}

/// Lowering the floor re-offers the cached groups the arrival walk passed below it,
/// as widening any range does.
#[test]
#[cfg(feature = "async")]
fn a_lowered_floor_reoffers_what_arrived_below_it() {
	let mut producer = track_producer("test", Info::timed());
	for second in 0..6 {
		append_at(&mut producer, second * 1000);
	}
	let mut subscriber = producer.subscribe(replay().with_range(5..));
	assert_eq!(drain(&mut subscriber), vec![5]);

	subscriber.update(replay().with_range(2..)).unwrap();
	assert_eq!(
		drain(&mut subscriber),
		vec![4, 3, 2],
		"passed below the floor, now in range"
	);
	subscriber.update(replay().with_range(0..)).unwrap();
	assert_eq!(drain(&mut subscriber), vec![1, 0]);

	// Raising and lowering it again re-offers only what is cached in between, and
	// nothing already served goes out twice.
	subscriber.update(replay().with_range(4..)).unwrap();
	assert_eq!(drain(&mut subscriber), Vec::<u64>::new());
	subscriber.update(replay().with_range(0..)).unwrap();
	assert_eq!(drain(&mut subscriber), Vec::<u64>::new());
	append_at(&mut producer, 6000);
	assert_eq!(drain(&mut subscriber), vec![6]);
}

/// Lowering a reader's local floor offers the cached groups below the old one that it
/// passed over, in its order, and never a group twice.
#[test]
#[cfg(feature = "async")]
fn a_lowered_range_reoffers_the_unread_cached_groups() {
	let mut producer = track_producer("test", Info::timed());
	for second in 0..6 {
		append_at(&mut producer, second * 1000);
	}
	let mut subscriber = producer.subscribe(replay()).with_range(4..);
	assert_eq!(drain(&mut subscriber), vec![5, 4]);

	let mut subscriber = subscriber.with_range(1..);
	assert_eq!(drain(&mut subscriber), vec![3, 2, 1], "passed below the floor");
	let mut subscriber = subscriber.with_range(..=1);
	assert_eq!(drain(&mut subscriber), vec![0], "the floor and the cap both assign");
	let mut subscriber = subscriber.with_range(..);
	assert_eq!(drain(&mut subscriber), Vec::<u64>::new(), "nothing goes out twice");
	append_at(&mut producer, 6000);
	assert_eq!(drain(&mut subscriber), vec![6]);
}

/// Only the keys a subscriber asked for are named dropped to it.
#[test]
#[cfg(feature = "async")]
fn drops_are_named_only_within_the_ranges() {
	let producer = track_producer("test", Info::timed());
	// Held, so each range's time start names its own group.
	write_group(&producer, 2);
	write_group(&producer, 6);
	let mut subscriber = producer.subscribe(replay().with_ranges([Range::groups(2..4), Range::groups(6..8)]));
	for keys in [0..2, 3..6, 7..10] {
		producer.drop_groups(keys);
	}
	let waiter = kio::Waiter::noop();
	let mut dropped = Vec::new();
	while let Poll::Ready(range) = subscriber.poll_drop(&waiter) {
		dropped.push(range);
	}
	assert_eq!(dropped, vec![(3..4, Hole::Drop), (7..8, Hole::Drop)]);
}

/// A received stale run settles at once only a live reader no wider than the budget it was
/// judged under, whose range covers it and everything above it; any other reader, history
/// included, treats it as unknown. A skip settles every reader.
#[test]
#[cfg(feature = "async")]
fn a_received_stale_drop_settles_only_the_readers_it_covers() {
	let producer = track_producer("test", Info::timed());
	// A received copy's serving session keeps a handler, so an unsettled run is asked
	// rather than given up as unfillable.
	let _dynamic = producer.requests();
	let budget = Duration::from_millis(500);
	let reader = |max: Duration, last: Option<u64>| producer.subscribe(within(max, last));
	let mut covering = reader(budget, None);
	let mut narrower = reader(Duration::from_millis(100), None);
	let mut wider = reader(Duration::from_secs(5), None);
	let mut history = producer.subscribe(Subscription::default().with_range(0..));
	let mut capped = reader(budget, Some(4));
	// The latest group, so a join there lands on it rather than reaching below.
	write_group(&producer, 3);
	let mut above = producer.subscribe(Subscription::default().with_ranges([Range::from(Start::Live {
		min: Some(Duration::ZERO),
		max: Some(budget),
	})]));
	producer.give_up(1..3, Hole::stale(budget));
	producer.skip_groups(4..5);
	let waiter = kio::Waiter::noop();
	let dropped = |subscriber: &mut Subscriber| {
		let mut runs = Vec::new();
		while let Poll::Ready(run) = subscriber.poll_drop(&waiter) {
			runs.push(run);
		}
		runs
	};
	let settled = vec![(1..3, Hole::stale(budget)), (4..5, Hole::Skip)];
	assert_eq!(dropped(&mut covering), settled);
	assert_eq!(dropped(&mut narrower), settled, "a narrower budget is settled too");
	assert_eq!(dropped(&mut wider), [(4..5, Hole::Skip)], "a wider budget waits");
	assert_eq!(dropped(&mut history), [(4..5, Hole::Skip)], "so does history");
	assert_eq!(
		dropped(&mut capped),
		[(4..5, Hole::Skip)],
		"a capped range may judge otherwise"
	);
	assert_eq!(
		dropped(&mut above),
		[(4..5, Hole::Skip)],
		"the stale run is outside its range"
	);
}

/// The group streams and a stale drop are unordered, so a drop may reach the copy before the
/// groups it rests on. A reader capped where the upstream judged reads the same groups above
/// the run, so it takes the verdict instead of fetching a group the groups above would
/// still convict. A reader capped elsewhere may see other groups above the run. Mirrors JS.
#[test]
#[cfg(feature = "async")]
fn a_received_stale_drop_settles_a_reader_capped_where_the_upstream_judged_it() {
	let producer = track_producer("test", Info::timed());
	let _dynamic = producer.requests();
	let budget = Duration::from_millis(500);
	// Only group 0 is held: the groups above the run have not arrived.
	write_group(&producer, 0);
	let reader = |max: Duration, last: Option<u64>| producer.subscribe(within(max, last));
	let mut same = reader(budget, Some(3));
	let mut narrower = reader(Duration::from_millis(100), Some(3));
	let mut wider = reader(Duration::from_secs(5), Some(3));
	let mut lower = reader(budget, Some(2));
	let mut higher = reader(budget, Some(4));
	// Reading past the live edge, it needs no cap to match.
	let mut open = reader(budget, None);
	let verdict = Hole::stale(budget).capped(Some(4));
	producer.give_up(1..3, verdict.clone());
	let waiter = kio::Waiter::noop();
	assert_eq!(same.poll_drop(&waiter), Poll::Ready((1..3, verdict.clone())));
	assert_eq!(narrower.poll_drop(&waiter), Poll::Ready((1..3, verdict.clone())));
	assert_eq!(open.poll_drop(&waiter), Poll::Ready((1..3, verdict)));
	for (name, subscriber) in [
		("a wider budget", &mut wider),
		("a lower cap", &mut lower),
		("a higher cap", &mut higher),
	] {
		assert!(subscriber.poll_drop(&waiter).is_pending(), "{name} still asks");
	}
}

/// A received stale run in a reader's live range settles it once a group arriving places its
/// open join, so it reads every group above the run: it is reported then, as a scan of the
/// whole window would, though the window grew only above the run.
#[test]
#[cfg(feature = "async")]
fn a_stale_run_settles_once_the_open_range_reaches_it() {
	let producer = track_producer("test", Info::timed());
	// An unsettled run is asked of a handler rather than given up as unfillable.
	let _dynamic = producer.requests();
	let budget = Duration::from_millis(500);
	// Neither join is placed before a group arrives: the first then reaches back to group 0
	// through 5, and the open one lands on the group that arrived.
	let first = Range {
		start: Start::within(budget),
		end: Some(5),
		..Default::default()
	};
	let open = Range::from(Start::Live {
		min: Some(Duration::ZERO),
		max: Some(budget),
	});
	let mut reader = producer.subscribe(Subscription::default().with_ranges([first, open]));
	producer.give_up(5..6, Hole::stale(budget));
	let waiter = kio::Waiter::noop();
	assert!(
		reader.poll_drop(&waiter).is_pending(),
		"the groups above it are not all read"
	);
	let _group = producer.create_empty(group::Info { start: 6 }).unwrap();
	assert_eq!(reader.poll_drop(&waiter), Poll::Ready((5..6, Hole::stale(budget))));
}

/// A queue-only poll, which judges no drift, still reports the received stale runs the
/// last probing poll found settled, rather than forgetting them until the next probe.
#[test]
#[cfg(feature = "async")]
fn a_queued_drop_poll_keeps_the_last_drift() {
	let producer = track_producer("test", Info::timed());
	let budget = Duration::from_millis(500);
	// Held above the runs, so the join reaching back past it reads every group above them.
	write_group(&producer, 4);
	let mut subscriber = producer.subscribe(within(budget, None));
	producer.give_up(1..2, Hole::stale(budget));
	producer.give_up(3..4, Hole::stale(budget));
	let waiter = kio::Waiter::noop();
	assert_eq!(subscriber.poll_drop(&waiter), Poll::Ready((1..2, Hole::stale(budget))));
	assert_eq!(
		subscriber.poll_queued_drop(&waiter),
		Poll::Ready((3..4, Hole::stale(budget)))
	);
	assert!(subscriber.poll_queued_drop(&waiter).is_pending());
}

/// A stale run that settled a reader is no verdict once the reader's budget widens past
/// the one it was judged under: the wider reader asks a fill for it, as one that was
/// always that wide does.
#[test]
#[cfg(feature = "async")]
fn a_widened_budget_asks_a_fill_for_a_stale_run() {
	let mut producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	producer.start_at(3).unwrap();
	write_group(&producer, 3);
	let budget = Duration::from_millis(500);
	producer.give_up(0..3, Hole::stale(budget));
	let narrow = within(budget, None);
	let mut subscriber = producer.subscribe(narrow.clone());
	let waiter = kio::Waiter::noop();
	assert_eq!(drain_groups(&mut subscriber), [3]);
	assert!(
		dynamic.poll_requested_fill(&waiter).is_pending(),
		"the stale run settles the reader"
	);

	subscriber.update(narrow.with_max(Duration::from_secs(60))).unwrap();
	assert!(subscriber.poll_next_group(&waiter).is_pending());
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("the wider budget asks for the stale run");
	};
	assert_eq!((fill.start().group, fill.end()), (0, 3));
}

/// A fill's OLD answer under the publisher's max age binds every reader, so the track holds
/// it as a stale verdict under that age rather than a loss for good: the readers waiting now
/// are refused, a later reader no wider is settled without asking, and once the verdict is
/// forgotten, as a new upstream subscription or the drop set's expiry window forgets one, a
/// reader asks again. Mirrors JS.
#[test]
#[cfg(feature = "async")]
#[expect(clippy::single_range_in_vec_init, reason = "the forgotten runs are a set, here one")]
fn a_fills_old_answer_under_the_max_age_is_held_until_forgotten() {
	let max_age = Duration::from_secs(10);
	let mut producer = track_producer("test", Info::timed().with_max_age(max_age));
	let dynamic = producer.requests();
	producer.start_at(3).unwrap();
	write_group(&producer, 3);
	// No subscription feeds the copy, so nothing below the start arrives but what a fill does.
	producer.set_fed(Fed::none());
	let terms = || {
		Subscription::default()
			.with_ranges([Range::groups(0..)])
			.with_max(Duration::from_secs(60))
	};
	let mut subscriber = producer.subscribe(terms());
	let waiter = kio::Waiter::noop();
	assert_eq!(drain_groups(&mut subscriber), [3]);
	// A reader of the run alone, which the verdict does not settle, waits on the same fill.
	let mut bounded = producer.subscribe(terms().with_ranges([Range::groups(0..3)]));
	assert!(drain_groups(&mut bounded).is_empty());
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("a fill is asked below the start");
	};
	fill.reject_groups(0..3, Error::Stream(StreamError::Old));
	drop(fill);
	assert_eq!(drained_drops(&mut subscriber), [(0, 3)]);
	assert_eq!(
		drained_drops(&mut bounded),
		[(0, 3)],
		"the readers waiting now are refused"
	);
	assert!(dynamic.poll_requested_fill(&waiter).is_pending());
	assert_eq!(
		producer.state.read().drops.map.get(&0),
		Some(&Hole::stale(max_age)),
		"held under the max age, which a widening reverses"
	);

	let mut later = producer.subscribe(terms());
	assert_eq!(drain_groups(&mut later), [3]);
	assert_eq!(drained_drops(&mut later), [(0, 3)]);
	assert!(
		dynamic.poll_requested_fill(&waiter).is_pending(),
		"the verdict is not asked again"
	);

	assert_eq!(producer.supersede_stale(), RangeSet::from_iter([0..3]));
	let mut again = producer.subscribe(terms());
	assert_eq!(drain_groups(&mut again), [3]);
	assert!(
		matches!(dynamic.poll_requested_fill(&waiter), Poll::Ready(Ok(Some(_)))),
		"a forgotten verdict is asked again"
	);
}

/// A received stale run settles only a reader no wider than the budget it was judged under
/// that reads every group above it: a bounded reader or a wider one asks a fill for the run
/// instead, since the subscription that dropped it never delivers it. Group 3 is received,
/// so the readers have a newest group to judge against. Mirrors JS.
#[test]
#[cfg(feature = "async")]
fn a_received_stale_run_settles_only_a_reader_of_everything_above_it() {
	let producer = track_producer("test", Info::timed());
	producer.received();
	producer.anchored();
	let dynamic = producer.requests();
	let budget = Duration::from_millis(500);
	producer.give_up(0..2, Hole::stale(budget));
	// Its frame is the live edge a join measures from.
	write_group(&producer, 3);
	let reader = |max: Duration, last: Option<u64>| producer.subscribe(within(max, last));
	let waiter = kio::Waiter::noop();
	let mut open = reader(budget, None);
	assert_eq!(open.poll_drop(&waiter), Poll::Ready((0..2, Hole::stale(budget))));
	assert_eq!(drain_groups(&mut open), [3]);
	assert!(dynamic.poll_requested_fill(&waiter).is_pending(), "nothing is asked");

	let mut bounded = reader(budget, Some(1));
	assert!(
		bounded.poll_recv_group(&waiter).is_pending(),
		"it still wants the groups"
	);
	let mut wider = reader(Duration::from_secs(5), None);
	assert_eq!(drain_groups(&mut wider), [3]);
	assert!(wider.poll_drop(&waiter).is_pending(), "it still wants the groups");
	let mut asked = Vec::new();
	while let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) {
		asked.push((fill.start().group, fill.end()));
	}
	assert_eq!(asked, [(0, 2)], "one fill, which both join");
}

/// A wider coverage settling a received stale run wholly below a reader's floor owes
/// nothing, rather than a run read backwards from the floor.
#[test]
#[cfg(feature = "async")]
fn a_stale_run_below_the_floor_settles_nothing() {
	let producer = track_producer("test", Info::timed());
	producer.received();
	let _dynamic = producer.requests();
	let budget = Duration::from_millis(500);
	// The open range starts above the floor, so widening it to every group settles a run
	// from below the floor up.
	let mut reader = producer
		.subscribe(Subscription::default().with_ranges([Range::groups(0..2), Range::groups(12..)]))
		.with_range(9..);
	producer.give_up(1..2, Hole::stale(budget));
	// A cached group, so a run read backwards would panic looking it up.
	write_group(&producer, 12);
	let waiter = kio::Waiter::noop();
	assert!(reader.poll_drop(&waiter).is_pending(), "the run is below the floor");
	reader
		.update(Subscription::default().with_ranges([Range::groups(0..)]))
		.unwrap();
	assert!(
		reader.poll_drop(&waiter).is_pending(),
		"the run is still below the floor"
	);
}

/// A fill taken before the last handler closed still answers an unsettled stale run: a
/// reader that asks afterwards joins it while it runs, and reads its groups from the cache
/// once it is done.
#[test]
#[cfg(feature = "async")]
fn a_taken_fill_answers_an_unsettled_stale_run_after_its_handler_closes() {
	let producer = track_producer("test", Info::timed());
	producer.received();
	let dynamic = producer.requests();
	let budget = Duration::from_millis(500);
	producer.give_up(0..2, Hole::stale(budget));
	producer.give_up(4..6, Hole::stale(budget));
	// Stops at 2, though the upstream judged 0..2 against what is above it: the run is
	// unknown to it.
	let reader = || {
		producer.subscribe(
			Subscription::default()
				.with_ranges([Range::groups(0..2)])
				.with_max(budget),
		)
	};
	let waiter = kio::Waiter::noop();
	let mut first = reader();
	assert!(first.poll_recv_group(&waiter).is_pending());
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("the unsettled stale run is asked for");
	};
	assert_eq!((fill.start().group, fill.end()), (0, 2));
	drop(dynamic);
	let mut joined = reader();
	assert!(joined.poll_recv_group(&waiter).is_pending(), "it joins the taken fill");
	for key in 0..2 {
		let mut group = fill.accept(key, None).unwrap().expect("a fresh group");
		group
			.write_frame(Frame::new(Timestamp::from_millis(key).unwrap(), &b"x"[..]))
			.unwrap();
		group.finish().unwrap();
	}
	drop(fill);
	let mut late = reader();
	for subscriber in [&mut first, &mut joined, &mut late] {
		let mut got = drain_groups(subscriber);
		got.sort_unstable();
		assert_eq!(got, [0, 1]);
		assert!(matches!(subscriber.poll_recv_group(&waiter), Poll::Ready(Ok(None))));
	}
}

/// Creating a group past the next key says nothing about the gap: groups may be
/// created out of order, so a late one in it still reaches readers, and nothing is skipped.
#[test]
#[cfg(feature = "async")]
fn creating_a_group_past_a_gap_skips_nothing() {
	let producer = track_producer("test", Info::timed());
	let mut subscriber = producer.subscribe(replay().with_range(0..));
	let waiter = kio::Waiter::noop();
	write_group(&producer, 2);
	write_group(&producer, 5);
	assert!(producer.state.read().drops.map.is_empty());
	assert!(subscriber.poll_drop(&waiter).is_pending());
	assert_eq!(drain_groups(&mut subscriber), [5, 2]);

	write_group(&producer, 4);
	assert_eq!(drain_groups(&mut subscriber), [4]);
	assert!(producer.state.read().drops.map.is_empty());
}

/// Appending says the producer will not go back: every key below the new group it
/// never produced is skipped, down to 0, and readers are told at once.
#[test]
#[cfg(feature = "async")]
fn appending_skips_the_holes_below_it() {
	let producer = track_producer("test", Info::timed());
	let mut subscriber = producer.subscribe(replay().with_range(0..));
	let waiter = kio::Waiter::noop();
	write_group(&producer, 2);
	write_group(&producer, 5);
	write_group(&producer, 7);
	producer.append_next().unwrap().finish().unwrap();
	assert_eq!(subscriber.poll_drop(&waiter), Poll::Ready((0..2, Hole::Skip)));
	assert_eq!(subscriber.poll_drop(&waiter), Poll::Ready((3..5, Hole::Skip)));
	assert_eq!(subscriber.poll_drop(&waiter), Poll::Ready((6..7, Hole::Skip)));
	assert_eq!(drain_groups(&mut subscriber), [8, 7, 5, 2]);

	// The next append only names what was left since this one.
	write_group(&producer, 10);
	producer.append_next().unwrap().finish().unwrap();
	assert_eq!(subscriber.poll_drop(&waiter), Poll::Ready((9..10, Hole::Skip)));
	let skipped: Vec<_> = producer
		.state
		.read()
		.drops
		.map
		.iter()
		.map(|(run, hole)| (run.clone(), hole.clone()))
		.collect();
	assert_eq!(
		skipped,
		[
			(0..2, Hole::Skip),
			(3..5, Hole::Skip),
			(6..7, Hole::Skip),
			(9..10, Hole::Skip)
		]
	);
}

/// An append's skip leaves a drop below it alone, whatever its error: the publisher already
/// named that key, and the skip covers only what it left unsaid.
#[test]
#[cfg(feature = "async")]
fn appending_keeps_a_drop_below_it() {
	let producer = track_producer("test", Info::timed());
	write_group(&producer, 0);
	write_group(&producer, 4);
	producer.give_up(1..2, Hole::Drop);
	producer.append_next().unwrap().finish().unwrap();
	let drops: Vec<_> = producer
		.state
		.read()
		.drops
		.map
		.iter()
		.map(|(run, hole)| (run.clone(), hole.clone()))
		.collect();
	assert_eq!(drops, [(1..2, Hole::Drop), (2..4, Hole::Skip)]);
}

/// A drop a `Requests` handle gave stays settled once the cache forgets it: an append past
/// it does not skip it.
#[test]
#[cfg(feature = "async")]
fn an_append_keeps_a_drop_the_cache_forgot() {
	let producer = track_producer("test", Info::timed());
	let requests = producer.requests();
	requests.drop_groups(2..4).unwrap();
	producer.modify().unwrap().drops.map.remove(2..4);
	producer.append_key(6).unwrap().finish().unwrap();
	let drops: Vec<_> = producer
		.state
		.read()
		.drops
		.map
		.iter()
		.map(|(run, hole)| (run.clone(), hole.clone()))
		.collect();
	assert_eq!(drops, [(0..2, Hole::Skip), (4..6, Hole::Skip)]);
	// An empty range records nothing.
	requests.drop_groups(9..9).unwrap();
	#[expect(clippy::reversed_empty_ranges, reason = "a reversed range drops nothing")]
	requests.drop_groups(9..7).unwrap();
	assert_eq!(producer.state.read().drops.map.get(&9), None);
}

/// A drop the publisher's own fill gave is never later called a skip, even once the cache
/// forgets it: what it spanned is reported not found.
#[test]
#[cfg(feature = "async")]
fn an_append_keeps_a_fill_drop_the_cache_forgot() {
	let producer = fill_dropped_below_five();
	producer.append_key(8).unwrap().finish().unwrap();
	assert_eq!(drops_of(&producer), [(0..5, Hole::Drop), (6..8, Hole::Skip)]);
}

/// A fill split off for a group's later frames keeps that group owed after the last
/// `Requests` handle leaves, though the whole-group fill sharing its route has gone.
#[test]
#[cfg(feature = "async")]
fn a_frame_start_fill_keeps_its_group_past_the_last_handle() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	dynamic
		.create_group(Frame::new(Timestamp::from_millis(10).unwrap(), &b"x"[..]))
		.unwrap()
		.finish()
		.unwrap();
	let consumer = producer.consume();
	let waiter = kio::Waiter::noop();
	let whole = consumer.fetch_group(5, None);
	let mut suffix = consumer.fetch_group(
		5,
		group::Fetch {
			frame_start: 2,
			..Default::default()
		},
	);
	let mut fills = Vec::new();
	while let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) {
		fills.push(fill);
	}
	let (own, rest): (Vec<_>, Vec<_>) = fills
		.into_iter()
		.partition(|fill| fill.start() == Position { group: 5, frame: 2 });
	let [own] = <[_; 1]>::try_from(own).ok().expect("the suffix asks once");
	drop(whole);
	drop(rest);
	drop(dynamic);
	let mut group = own.accept(5, None).unwrap().expect("a fresh group");
	group.start_at(2).unwrap();
	group
		.write_frame(Frame::new(group.key_time(), bytes::Bytes::from_static(b"from2")))
		.unwrap();
	group.finish().unwrap();
	let Poll::Ready(Ok(group)) = kio::Task::poll(&mut *suffix, &waiter) else {
		panic!("the suffix fetch reads its group");
	};
	assert_eq!(group.index(), 2);
}

/// A track whose fill dropped keys 0..5 below a created group 5, with the cache having
/// forgotten that drop.
#[cfg(feature = "async")]
fn fill_dropped_below_five() -> Producer {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	dynamic
		.create_group(Frame::new(Timestamp::from_millis(5).unwrap(), &b"x"[..]))
		.unwrap()
		.finish()
		.unwrap();
	let mut subscriber = producer.subscribe(replay().with_range(0..));
	let waiter = kio::Waiter::noop();
	while let Poll::Ready(Ok(Some(_))) = subscriber.poll_recv_group(&waiter) {}
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("below the created group is a miss");
	};
	let groups = fill.start().group..fill.end();
	assert_eq!(groups, 0..5);
	fill.drop_groups(groups);
	producer.modify().unwrap().drops.map.remove(0..5);
	producer
}

#[cfg(feature = "async")]
fn drops_of(producer: &Producer) -> Vec<(ops::Range<u64>, Hole)> {
	let state = producer.state.read();
	state
		.drops
		.map
		.iter()
		.map(|(run, hole)| (run.clone(), hole.clone()))
		.collect()
}

/// A skip is final: creating or filling a group at a key an append or `skip_groups`
/// skipped is refused, while a dropped one may be created again.
#[test]
#[cfg(feature = "async")]
fn creating_a_skipped_key_is_refused() {
	let producer = track_producer("test", Info::timed());
	write_group(&producer, 0);
	write_group(&producer, 3);
	producer.append_next().unwrap().finish().unwrap();
	assert!(matches!(
		producer.create_empty(group::Info { start: 1 }),
		Err(Error::Skipped)
	));

	producer.skip_groups(5..7);
	assert!(matches!(
		producer.create_empty(group::Info { start: 6 }),
		Err(Error::Skipped)
	));
	// The next key, 5, was skipped too.
	assert!(matches!(producer.append_next(), Err(Error::Skipped)));
	// A later drop leaves a skipped key skipped.
	producer.give_up(1..2, Hole::Drop);
	assert!(matches!(
		producer.create_empty(group::Info { start: 1 }),
		Err(Error::Skipped)
	));
	// No fill holds a skipped key either.
	assert!(matches!(
		producer
			.state
			.write()
			.ok()
			.unwrap()
			.insert_group_request(6, group::Bounds::default(), None),
		Err(Error::Skipped)
	));
	// A dropped key may be created again.
	producer.give_up(9..10, Hole::Drop);
	write_group(&producer, 9);
}

/// A run given up longer than the pool's expiry window ago is forgotten by the sweep, even
/// on a track that caches nothing, so a pool with no byte target still bounds the drop set;
/// a run given up since stays.
#[test]
fn the_sweep_forgets_runs_past_the_expiry_window() {
	let producer = track_producer("test", Info::timed());
	producer.received();
	let pool = producer.broadcast.pool.clone();
	// A local track keeps what it skipped above its newest group, which its end relies on.
	let local = track_producer_pooled("local", pool.clone());
	local.skip_groups(5..10);
	let used = pool.used();
	producer.drop_groups(0..1);
	producer.drop_groups(2..3);
	elapse(&producer, cache::DEFAULT_EXPIRY / 2);
	producer.drop_groups(4..5);
	assert_eq!(
		pool.used(),
		used + 3 * (RUN_OVERHEAD + BORN_OVERHEAD),
		"each run and its expiry are billed"
	);

	elapse(&producer, cache::DEFAULT_EXPIRY);
	pool.sweep();
	let held: Vec<_> = producer
		.state
		.read()
		.drops
		.map
		.iter()
		.map(|(run, _)| run.start)
		.collect();
	assert_eq!(held, [4], "only the run given up within the window stays");
	assert_eq!(pool.used(), used + RUN_OVERHEAD + BORN_OVERHEAD);
	assert!(
		producer.state.read().given_up(0).is_none(),
		"a forgotten run is unknown again"
	);

	elapse(&producer, cache::DEFAULT_EXPIRY);
	pool.sweep();
	assert!(producer.state.read().drops.map.is_empty());
	assert_eq!(pool.used(), used);
	assert!(local.state.read().skipped(5), "a local skip above the edge stays");
}

/// A local track keeps the skip directly above each cached group while that group stays,
/// so a read across two held groups never finds a gap its publisher did not leave; once
/// the group below leaves, its run expires like any other.
#[test]
#[cfg(feature = "async")]
fn a_local_skip_between_held_groups_outlives_its_expiry() {
	let pool = cache::Pool::new(cache::Config::default().with_expiry(Duration::from_secs(10)));
	let producer = track_producer_pooled("test", pool.clone());
	let read = || {
		let mut ordered = producer
			.subscribe(Subscription::default().with_range(0..).with_max(None))
			.ordered();
		let mut items = Vec::new();
		while let Some(Ok(Some(item))) = ordered.next_item().now_or_never() {
			items.push(match item {
				Item::Group(group) => format!("g{}", group.start),
				Item::Gap { range, .. } => format!("gap{range:?}"),
			});
		}
		items
	};
	for millis in [1000, 3000, 4000] {
		producer
			.clone()
			.write_frame(Frame::new(Timestamp::from_millis(millis).unwrap(), &b"x"[..]))
			.unwrap();
	}
	let held = read();
	// Reading them again keeps the groups past their runs' expiry.
	elapse(&producer, Duration::from_secs(6));
	assert_eq!(read(), held);
	elapse(&producer, Duration::from_secs(7));
	pool.sweep();
	// Only the history below the oldest held group reads as forgotten.
	assert_eq!(held, ["g1000", "g3000", "g4000"]);
	assert_eq!(read(), ["gap0..1000", "g1000", "g3000", "g4000"]);

	elapse(&producer, Duration::from_secs(11));
	pool.sweep();
	assert!(
		producer.state.read().drops.map.is_empty(),
		"the runs expire once their groups go"
	);
}

/// Paying eviction debt also keeps the skip directly above each group a local track holds.
#[test]
fn paying_debt_keeps_a_local_skip_between_held_groups() {
	let producer = track_producer("test", Info::timed());
	for millis in [1000, 3000, 4000] {
		producer
			.clone()
			.write_frame(Frame::new(Timestamp::from_millis(millis).unwrap(), &b"x"[..]))
			.unwrap();
	}
	let mut state = producer.state.write().ok().unwrap();
	state.eviction.debt = u64::MAX;
	state.shed_drops(u64::MAX);
	let held: Vec<_> = state.drops.keys.iter().cloned().collect();
	assert_eq!(held, [1001..3000, 3001..4000]);
}

/// A forgotten run reaching a local track's first arrival extends it down, so a group
/// landing below it later opens no gap over the run for a reader to wait on.
#[test]
#[cfg(feature = "async")]
fn a_forgotten_run_under_the_first_arrival_stays_accounted() {
	let producer = track_producer("test", Info::timed());
	producer.give_up(1..2, Hole::Drop);
	write_group(&producer, 2);
	producer.forget_drops(1..2);
	write_group(&producer, 0);
	assert!(
		producer.state.read().production.arrivals.covers(0..3),
		"group 1 is not waited for"
	);
}

/// A received copy whose end a dropped gap let it reach stays ended once that run expires,
/// even for a reader whose budget outlasts the run, which would otherwise wait on the gap.
#[test]
#[cfg(feature = "async")]
fn a_reached_end_outlives_its_expired_drops() {
	let pool = cache::Pool::new(cache::Config::default().with_expiry(Duration::from_secs(10)));
	let mut producer = track_producer_pooled("test", pool.clone());
	producer.received();
	let mut subscriber = producer.subscribe(patient());
	write_group(&producer, 0);
	producer.drop_groups(1..2);
	write_group(&producer, 2);
	producer.finish_at(Position::group(3)).unwrap();
	drain_groups(&mut subscriber);
	let waiter = kio::Waiter::noop();
	assert!(matches!(subscriber.poll_recv_group(&waiter), Poll::Ready(Ok(None))));

	elapse(&producer, Duration::from_secs(40));
	pool.sweep();
	assert!(producer.state.read().drops.map.is_empty(), "the run expired");
	assert!(matches!(subscriber.poll_recv_group(&waiter), Poll::Ready(Ok(None))));
	let mut late = producer.subscribe(patient());
	drain_groups(&mut late);
	assert!(matches!(late.poll_recv_group(&waiter), Poll::Ready(Ok(None))));
}

/// A received copy that reached its end through a dropped gap, after that run expires.
#[cfg(feature = "async")]
fn reached_then_expired() -> (Producer, Subscriber, cache::Pool) {
	let pool = cache::Pool::new(cache::Config::default().with_expiry(Duration::from_secs(10)));
	let mut producer = track_producer_pooled("test", pool.clone());
	producer.received();
	let mut subscriber = producer.subscribe(patient());
	write_group(&producer, 0);
	producer.drop_groups(1..2);
	write_group(&producer, 2);
	producer.finish_at(Position::group(3)).unwrap();
	drain_groups(&mut subscriber);
	let waiter = kio::Waiter::noop();
	assert!(matches!(subscriber.poll_recv_group(&waiter), Poll::Ready(Ok(None))));
	elapse(&producer, Duration::from_secs(40));
	pool.sweep();
	assert!(producer.state.read().drops.map.is_empty(), "the run expired");
	(producer, subscriber, pool)
}

/// A subscription whose budget outlasts any run, so it would wait on a forgotten one.
#[cfg(feature = "async")]
fn patient() -> Subscription {
	Subscription::default()
		.with_range(0..)
		.with_max(Duration::from_secs(3600))
}

/// A reached end refined mid-group by a peer that named the boundary first stays reached
/// after its dropped gap is forgotten, since the forgotten run stays accounted for.
#[test]
#[cfg(feature = "async")]
fn a_refined_end_stays_reached_after_its_drops_expire() {
	let (mut producer, _subscriber, _pool) = reached_then_expired();
	producer.finish_at(Position { group: 2, frame: 1 }).unwrap();
	let mut late = producer.subscribe(patient());
	drain_groups(&mut late);
	assert!(matches!(
		late.poll_recv_group(&kio::Waiter::noop()),
		Poll::Ready(Ok(None))
	));
}

/// A reached end settles an abort after its dropped gap is forgotten: readers end cleanly.
#[test]
#[cfg(feature = "async")]
fn an_abort_after_a_reached_end_drops_expire_ends_readers_cleanly() {
	let (producer, mut subscriber, _pool) = reached_then_expired();
	producer.abort(Error::Stream(StreamError::Cancel)).unwrap();
	assert!(matches!(
		subscriber.poll_recv_group(&kio::Waiter::noop()),
		Poll::Ready(Ok(None))
	));
}

/// A reader that judged a dropped run before the pool forgot it keeps that verdict as its
/// own, so it asks no fill for the run once the track forgets it; only a reader that never
/// judged it finds it unknown and asks.
#[test]
#[cfg(feature = "async")]
fn a_forgotten_run_is_asked_only_by_a_reader_that_never_judged_it() {
	let pool = cache::Pool::new(cache::Config::default().with_expiry(Duration::from_secs(10)));
	let producer = track_producer_pooled("test", pool.clone());
	producer.received();
	let dynamic = producer.requests();
	let mut subscriber = producer.subscribe(patient().ordered(Order::Ascending));
	write_group(&producer, 0);
	producer.drop_groups(1..2);
	write_group(&producer, 2);
	let waiter = kio::Waiter::noop();
	let Poll::Ready(Ok(Some(first))) = subscriber.poll_recv_group(&waiter) else {
		panic!("group 0 is handed out");
	};
	assert_eq!(first.start, 0);
	assert!(
		dynamic.poll_requested_fill(&waiter).is_pending(),
		"a dropped run asks no fill"
	);

	elapse(&producer, Duration::from_secs(40));
	pool.sweep();
	assert!(producer.state.read().drops.map.is_empty(), "the run expired");
	let _ = subscriber.poll_recv_group(&waiter);
	assert!(
		dynamic.poll_requested_fill(&waiter).is_pending(),
		"the reader keeps its verdict on the forgotten run"
	);

	let mut later = producer.subscribe(patient());
	let _ = later.poll_recv_group(&waiter);
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("a reader that never judged the run asks a fill for it");
	};
	// With group 0, which expired too.
	assert_eq!(fill.start().group..fill.end(), 0..2);
}

/// A forgotten stale drop under the start stays unknown, since a newer upstream subscription
/// judges it afresh: only a skip there, which is final, is accounted.
#[test]
#[cfg(feature = "async")]
fn a_forgotten_stale_drop_under_the_start_stays_unknown() {
	let mut producer = track_producer_pooled("test", cache::Pool::new(cache::Config::default()));
	producer.received();
	producer.proven();
	producer.start_resolved(10).unwrap();
	producer.give_up(0..4, Hole::stale(Duration::from_secs(1)));
	producer.skip_received(4..8);
	producer.forget_drops(0..8);
	let state = producer.state.read();
	assert_eq!(
		state.production.arrivals.accounted(0..4).count(),
		0,
		"the stale drop stays unknown"
	);
	assert!(state.production.arrivals.covers(4..8), "the skip is accounted");
	assert_eq!(state.production.arrivals.lowest(), None, "nothing arrived");
}

/// A copy whose wire names every start forgets the skip below where its feed starts once
/// the pool's expiry window passes. A reader from the oldest group then asks a fill for the
/// keys under the start, and the upstream's answer settles them: the live feed never
/// delivers there, so the copy waits on nothing more for them.
#[test]
#[cfg(feature = "async")]
fn a_forgotten_skip_below_the_start_settles_on_the_fill_answer() {
	let pool = cache::Pool::new(cache::Config::default().with_expiry(Duration::from_secs(10)));
	let mut producer = track_producer_pooled("test", pool.clone());
	producer.received();
	producer.proven();
	producer.start_resolved(2).unwrap();
	let dynamic = producer.requests();
	producer.skip_received(0..2);
	write_group(&producer, 2);
	elapse(&producer, Duration::from_secs(40));
	write_group(&producer, 3);
	pool.sweep();
	assert!(producer.state.read().drops.map.is_empty(), "the skip expired");

	let mut later = producer.subscribe(patient()).ordered();
	assert!(later.next_item().now_or_never().is_none(), "the keys under 3 are owed");
	let waiter = kio::Waiter::noop();
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("the reader asks a fill for the keys under the start");
	};
	assert_eq!(fill.start().group..fill.end(), 0..3);
	fill.drop_groups(0..3);
	let items: Vec<_> = std::iter::from_fn(|| match later.next_item().now_or_never() {
		Some(Ok(Some(Item::Group(group)))) => Some(format!("g{}", group.start)),
		Some(Ok(Some(Item::Gap { range, .. }))) => Some(format!("gap{range:?}")),
		_ => None,
	})
	.collect();
	assert_eq!(
		items,
		["gap0..3", "g3"],
		"the fill's answer settles the keys under the start"
	);
	// Accounting them left the floor alone, so a start cleared later opens no gap under it.
	producer.start_at(None).unwrap();
	assert_eq!(producer.state.read().tail_floor(), 2);
}

/// A bounded read owes the keys its local floor keeps out until a skip accounts for them.
/// One its track forgot once the pool's expiry window passed is unknown again, so the read
/// asks a fill for it rather than wait for good, and ends on the upstream's answer.
#[test]
#[cfg(feature = "async")]
fn a_bounded_read_asks_again_for_a_kept_out_skip_its_track_forgot() {
	let pool = cache::Pool::new(cache::Config::default().with_expiry(Duration::from_secs(10)));
	let producer = track_producer_pooled("test", pool.clone());
	producer.received();
	let dynamic = producer.requests();
	write_group(&producer, 0);
	write_group(&producer, 6);
	let mut subscriber = producer.subscribe(Subscription::default().with_range(0..7));
	assert_eq!(drain_groups(&mut subscriber), [6, 0]);
	let mut subscriber = subscriber.with_range(6..7);
	let waiter = kio::Waiter::noop();
	producer.skip_groups(3..6);
	assert!(subscriber.poll_recv_group(&waiter).is_pending(), "1 and 2 are owed");
	assert!(
		dynamic.poll_requested_fill(&waiter).is_pending(),
		"the feed still owes them"
	);

	elapse(&producer, Duration::from_secs(60));
	pool.sweep();
	producer.skip_groups(1..3);
	assert!(
		subscriber.poll_recv_group(&waiter).is_pending(),
		"3 to 5 were forgotten"
	);
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("the forgotten skip is asked of a fill");
	};
	assert_eq!(fill.start().group..fill.end(), 3..6);
	// The upstream's answer, which a session records as the subscription's own skip.
	producer.skip_groups(3..6);
	assert!(matches!(subscriber.poll_recv_group(&waiter), Poll::Ready(Ok(None))));
}

/// A forgotten kept-out run spanning a history range and a live join is judged per budget:
/// the live part gone stale is given up, while the history part, which never goes stale,
/// stays asked.
#[test]
#[cfg(feature = "async")]
fn a_forgotten_kept_out_run_is_judged_by_each_ranges_budget() {
	let pool = cache::Pool::new(cache::Config::default().with_expiry(Duration::from_secs(10)));
	let producer = track_producer_pooled("test", pool.clone());
	producer.received();
	let dynamic = producer.requests();
	write_group(&producer, 0);
	write_group(&producer, 6);
	let live = Start::Live {
		min: None,
		max: Some(Duration::from_secs(1)),
	};
	let mut subscriber = producer.subscribe(Subscription::default().with_ranges([
		Range {
			start: Start::Time(0),
			end: Some(2),
			..Default::default()
		},
		Range {
			start: live,
			end: Some(7),
			..Default::default()
		},
	]));
	assert_eq!(drain_groups(&mut subscriber), [6, 0]);
	let mut subscriber = subscriber.with_range(6..8);
	let waiter = kio::Waiter::noop();
	producer.skip_groups(1..6);
	assert!(subscriber.poll_recv_group(&waiter).is_pending(), "7 is owed");

	// Past the pool's expiry window the track forgot the skip, so the read asks for it all
	// once 7 would otherwise end it.
	elapse(&producer, Duration::from_secs(60));
	pool.sweep();
	write_group(&producer, 7);
	assert_eq!(drain_groups(&mut subscriber), [7]);
	assert!(subscriber.poll_recv_group(&waiter).is_pending());
	let mut fills = Vec::new();
	while let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) {
		fills.push(fill);
	}
	let asked: Vec<_> = fills.iter().map(|fill| fill.start().group..fill.end()).collect();
	assert!(asked.iter().any(|run| run.contains(&1)), "{asked:?}");

	// 3 to 5 go stale behind 7, but 1 and 2 never do.
	elapse(&producer, Duration::from_secs(2));
	assert!(subscriber.poll_recv_group(&waiter).is_pending(), "1 and 2 are owed");
	assert!(fills.iter().any(|fill| fill.is_wanted(1)));
	assert!(!fills.iter().any(|fill| fill.is_wanted(3)));
	producer.skip_groups(1..3);
	assert!(matches!(subscriber.poll_recv_group(&waiter), Poll::Ready(Ok(None))));
}

/// A fill asked for a kept-out key is withdrawn once the feed ends the read: nothing reads
/// it, and a read polled again asks anew.
#[test]
#[cfg(feature = "async")]
fn a_kept_out_fill_is_withdrawn_when_the_feed_ends() {
	let pool = cache::Pool::new(cache::Config::default().with_expiry(Duration::from_secs(10)));
	let mut producer = track_producer_pooled("test", pool.clone());
	producer.received();
	let dynamic = producer.requests();
	write_group(&producer, 0);
	write_group(&producer, 6);
	let mut subscriber = producer.subscribe(Subscription::default().with_range(0..7));
	assert_eq!(drain_groups(&mut subscriber), [6, 0]);
	let mut subscriber = subscriber.with_range(6..7);
	let waiter = kio::Waiter::noop();
	producer.skip_groups(3..6);
	elapse(&producer, Duration::from_secs(60));
	pool.sweep();
	producer.skip_groups(1..3);
	assert!(subscriber.poll_recv_group(&waiter).is_pending());
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("the forgotten skip is asked of a fill");
	};
	assert!(fill.is_wanted(3));

	producer.finish_at(Position::group(7)).unwrap();
	assert!(matches!(subscriber.poll_recv_group(&waiter), Poll::Ready(Ok(None))));
	assert!(!fill.is_wanted(3), "nobody waits on the kept-out fill");
}

/// A source refusing a fill in disjoint groups pays for the runs it records, as a drop does.
#[test]
#[cfg(feature = "async")]
fn a_fragmented_fill_refusal_stays_within_the_pool() {
	const RUNS: u64 = 1000;
	const START: u64 = 2 * RUNS;
	let capacity = 64 * (RUN_OVERHEAD + BORN_OVERHEAD);
	let (mut producer, pool) = pooled_producer(capacity);
	let dynamic = producer.requests();
	let mut subscriber = producer.subscribe(replay().with_range(0..));
	producer.start_at(START).unwrap();
	write_group(&producer, START);
	assert_eq!(drain_groups(&mut subscriber), [START]);
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&kio::Waiter::noop()) else {
		panic!("the miss below the start is asked");
	};
	// Nothing arrives once the feed ends, so a refusal is a verdict on the track.
	producer.finish_shared().unwrap();
	for run in 0..RUNS {
		fill.drop_groups(2 * run..2 * run + 1);
	}
	let held = producer.state.read().drops.map.len() as u64;
	assert!(held > 0, "the refusals are recorded");
	assert!(held < RUNS, "the lowest runs were shed");
	assert!(
		pool.used() <= capacity + 2 * (RUN_OVERHEAD + BORN_OVERHEAD) + 1024,
		"{}",
		pool.used()
	);
}

/// A group its publisher holds waiting for stream credit stays above the record's fold, so
/// giving way still takes back what its publisher told its wire of it: a fold over it would
/// leave it told, never offered again nor reported.
#[test]
#[cfg(feature = "async")]
fn a_held_group_stays_above_the_fold() {
	const RUNS: u64 = 1000;
	let (producer, pool) = pooled_producer(1 << 30);
	producer.received();
	let waiter = kio::Waiter::noop();
	let mut subscriber = producer.subscribe(
		Subscription::default()
			.with_max(Duration::from_secs(60))
			.with_range(0..),
	);
	let write = |key: u64| {
		producer
			.append_group(Frame::new(Timestamp::from_millis(key).unwrap(), vec![0u8; 16 * 1024]))
			.unwrap()
	};
	// A flood of drops, each between two groups handed out: final runs, but none adjacent to
	// coalesce with another, so the record bills each until a debt folds them.
	for run in 0..RUNS {
		producer.give_up(2 * run + 1..2 * run + 2, Hole::Drop);
		subscriber.record_mut().delivered.insert(2 * run);
	}
	while subscriber.poll_drop(&waiter).is_ready() {}

	// Handed out and told as served, it waits for credit.
	let held = 2 * RUNS;
	let _first = write(held);
	let Poll::Ready(Ok(Some(group))) = subscriber.poll_recv_group(&waiter) else {
		panic!("the group is read");
	};
	assert_eq!(group.start, held);
	subscriber.record_mut().tell(held..held + 1, Report::Final);
	subscriber.hold(Some(held));

	// The pool shrinks, and the reads of the groups that land after it accrue the debt they
	// pay, as one taking its place would.
	pool.resize(64 * (RUN_OVERHEAD + BORN_OVERHEAD));
	let mut writing = Vec::new();
	for key in held + 1..held + 64 {
		writing.push(write(key));
		let Poll::Ready(Ok(Some(group))) = subscriber.poll_recv_group(&waiter) else {
			panic!("group {key} is read");
		};
		assert_eq!(group.start, key);
		if subscriber.record().folded(held - 1) {
			break;
		}
	}
	assert!(subscriber.record().folded(held - 1), "the flood folded");

	subscriber.record_mut().untell(held..held + 1);
	assert!(!subscriber.record().told(held), "its served mark is taken back");
}

/// A flood a reader reported, fragmented into runs alternating with upstream skips,
/// bills its record too. Once the pool shrinks under it and its track has shed what it
/// can, the reader folds the runs, stale or not, and the groups it read into its floor and
/// stays within the pool: every report is final.
#[test]
fn a_reported_flood_folds_into_the_floor() {
	const RUNS: u64 = 1000;
	let budget = Duration::from_secs(1);
	for stale in [false, true] {
		let (producer, pool) = pooled_producer(1 << 30);
		producer.received();
		let waiter = kio::Waiter::noop();
		let mut subscriber = producer.subscribe(Subscription::default().with_max(budget).with_range(0..));
		let hole = match stale {
			true => Hole::stale(budget),
			false => Hole::Drop,
		};
		let mut reported = RangeSet::new();
		let flood = |run: u64| {
			producer.give_up(2 * run..2 * run + 1, hole.clone());
			producer.give_up(2 * run + 1..2 * run + 2, Hole::Skip);
		};
		for run in 0..RUNS {
			flood(run);
		}
		while let Poll::Ready((run, _)) = subscriber.poll_drop(&waiter) {
			assert!(!reported.overlaps(&run), "stale={stale}: {run:?} reported twice");
			reported.insert(run);
		}
		assert_eq!(
			reported.iter().map(|run| run.end - run.start).sum::<u64>(),
			2 * RUNS,
			"stale={stale}"
		);
		assert!(subscriber.poll_recv_group(&waiter).is_pending(), "stale={stale}");
		let used = pool.used();
		assert!(
			used >= 2 * RUNS * super::super::record::RUN_OVERHEAD,
			"stale={stale}: the record is billed"
		);

		// The pool shrinks, and groups the reader reads above the flood accrue its debt: the
		// track sheds its own drop set first, then the reader pays.
		let capacity = 64 * (RUN_OVERHEAD + BORN_OVERHEAD);
		pool.resize(capacity);
		let mut read = None;
		for key in 2 * RUNS..2 * RUNS + 64 {
			let mut group = producer.create_empty(group::Info { start: key }).unwrap();
			group
				.write_frame(Frame::new(Timestamp::from_millis(key).unwrap(), vec![0u8; 16 * 1024]))
				.unwrap();
			group.finish().unwrap();
			match subscriber.poll_recv_group(&waiter) {
				Poll::Ready(Ok(Some(group))) => assert_eq!(group.start, key, "stale={stale}"),
				res => {
					read = Some(res.map(|res| res.map(|_| ())));
					break;
				}
			}
		}
		assert!(read.is_none(), "stale={stale}: the reader runs on");
		while let Poll::Ready((run, _)) = subscriber.poll_drop(&waiter) {
			assert!(
				!reported.overlaps(&run),
				"stale={stale}: {run:?}, folded, was reported again"
			);
		}
		assert!(
			pool.used() <= capacity + 2 * (16 * 1024 + cache::ENTRY_OVERHEAD),
			"stale={stale}: the pool holds {} past {capacity}",
			pool.used()
		);
	}
}

/// A drop-only flood of disjoint runs bills the pool and sheds its lowest runs to stay
/// within it, with no cached group to evict; a shed run is unknown again, so a wire cursor
/// reports only the runs the track still holds.
#[test]
fn a_drop_flood_stays_within_the_pool() {
	const RUNS: u64 = 1000;
	let capacity = 64 * (RUN_OVERHEAD + BORN_OVERHEAD);
	let (producer, pool) = pooled_producer(capacity);
	// A peer's drops, which a received copy holds.
	producer.received();
	let waiter = kio::Waiter::noop();
	let mut subscriber = producer.subscribe(replay().with_range(0..));
	let mut reported = Vec::new();
	for run in 0..RUNS {
		producer.drop_groups(2 * run..2 * run + 1);
		assert!(
			pool.used() <= capacity + 2 * (RUN_OVERHEAD + BORN_OVERHEAD),
			"run {run} took the pool to {}",
			pool.used()
		);
		// Midway, the cursor takes in every run held then, and reports the lowest; the
		// rest are shed before it reports them.
		if run == RUNS / 2 {
			let Poll::Ready((first, _)) = subscriber.poll_drop(&waiter) else {
				panic!("a run is owed");
			};
			reported.push(first);
		}
	}
	let held: Vec<_> = producer
		.state
		.read()
		.drops
		.map
		.iter()
		.map(|(run, _)| run.clone())
		.collect();
	// Each disjoint run is an entry in the drop set and one in its expiry index.
	assert_eq!(pool.used(), held.len() as u64 * (RUN_OVERHEAD + BORN_OVERHEAD));
	let lowest = held.first().expect("the newest runs stay").start;
	assert!(lowest > 0, "the lowest runs were shed first");
	assert!(
		held.windows(2).all(|pair| pair[1].start == pair[0].start + 2),
		"only a prefix was shed"
	);
	assert_eq!(held.last().map(|run| run.start), Some(2 * (RUNS - 1)));
	assert!(
		!producer.state.read().production.arrivals.has_gaps(),
		"the shed runs are accounted for without fragmenting the arrivals"
	);
	assert!(
		producer.state.read().given_up(0).is_none(),
		"a shed run is unknown again"
	);

	while let Poll::Ready((run, _)) = subscriber.poll_drop(&waiter) {
		reported.push(run);
	}
	// Billing the reader's record shed the track's lowest runs before it reported them.
	let held: Vec<_> = producer
		.state
		.read()
		.drops
		.map
		.iter()
		.map(|(run, _)| run.clone())
		.collect();
	assert_eq!(reported[1..], held[..]);
}

/// A peer fragmenting its arrivals under a grace that never folds a gap bills each run to
/// the pool, which folds the oldest gaps early to stay within it.
#[test]
fn an_arrival_flood_stays_within_the_pool() {
	const GROUPS: u64 = 1000;
	let capacity = 64 * ledger::RUN_OVERHEAD;
	let (producer, pool) = pooled_producer(capacity);
	producer.received();
	// A reader that waits an hour for a late group, so no gap folds by its grace.
	let _subscriber = producer.subscribe(Subscription::default().with_max(Duration::from_secs(3600)));
	for group in 0..GROUPS {
		write_group(&producer, 2 * group);
	}
	let state = producer.state.read();
	let runs = state.production.arrivals.len() as u64;
	assert!(runs > 1, "the youngest gaps are still waited for");
	assert!(runs < GROUPS, "the oldest gaps were folded");
	assert_eq!(state.production.arrivals_bill.size(), (runs - 1) * ledger::RUN_OVERHEAD);
	assert!(
		pool.used() <= capacity + 2 * cache::ENTRY_OVERHEAD,
		"the arrivals took the pool to {}",
		pool.used()
	);
	assert!(
		state.production.arrivals.covers(0..3),
		"a folded gap is no longer waited for"
	);
}

/// A local skip kept above the track's edge is dated once the edge passes it, so the next
/// expiry scan past its window forgets it with no other drop to rearm it.
#[test]
fn a_kept_local_skip_expires_once_the_edge_passes_it() {
	let producer = track_producer("test", Info::timed());
	let pool = producer.broadcast.pool.clone();
	producer.skip_groups(0..10);
	elapse(&producer, cache::DEFAULT_EXPIRY * 2);
	pool.sweep();
	assert!(producer.state.read().skipped(0), "a skip above the edge stays");

	// The write's own expiry scan finds the skip, with nothing else to rearm it.
	let _group = producer.create_empty(group::Info { start: 10 }).unwrap();
	let state = producer.state.read();
	assert!(!state.skipped(0), "the edge passed the skip");
	assert_eq!(state.drops.bill.size(), 0, "its bill went with it");
}

/// Skips are kept and reported as runs: a huge `skip_groups` or append gap costs one
/// entry and one report, whatever its length.
#[test]
#[cfg(feature = "async")]
fn a_huge_skip_costs_one_run() {
	const FAR: u64 = 1 << 61;
	let waiter = kio::Waiter::noop();
	// Presented just after group 0, since its key in milliseconds overflows.
	let write_far = |producer: &Producer| {
		let mut group = producer.create_empty(group::Info { start: FAR }).unwrap();
		group
			.write_frame(Frame::new(Timestamp::from_millis(1).unwrap(), &b"x"[..]))
			.unwrap();
		group.finish().unwrap();
	};
	let producer = track_producer("test", Info::timed());
	let mut subscriber = producer.subscribe(replay().with_range(0..));
	write_group(&producer, 0);
	producer.skip_groups(1..FAR);
	assert_eq!(producer.state.read().drops.map.iter().count(), 1);
	assert_eq!(subscriber.poll_drop(&waiter), Poll::Ready((1..FAR, Hole::Skip)));
	write_far(&producer);
	assert_eq!(drain_groups(&mut subscriber), [FAR, 0]);
	assert!(subscriber.poll_drop(&waiter).is_pending());

	let producer = track_producer("test", Info::timed());
	let mut subscriber = producer.subscribe(replay().with_range(0..));
	write_group(&producer, 0);
	write_far(&producer);
	producer.append_next().unwrap().finish().unwrap();
	assert_eq!(producer.state.read().drops.map.iter().count(), 1);
	assert_eq!(subscriber.poll_drop(&waiter), Poll::Ready((1..FAR, Hole::Skip)));
	assert_eq!(drain_groups(&mut subscriber), [FAR + 1, FAR, 0]);
}

/// A dropped key may be created again, as a group stream wins over its drop, such as
/// one whose group was aborted: only a skip is final.
#[test]
#[cfg(feature = "async")]
fn an_aborted_key_is_created_again() {
	let producer = track_producer("test", Info::timed());
	let mut subscriber = producer.subscribe(replay().with_range(0..));
	let group = producer.create_empty(group::Info { start: 0 }).unwrap();
	group.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
	write_group(&producer, 0);
	producer.append_next().unwrap().finish().unwrap();
	assert!(producer.state.read().drops.map.is_empty());
	let mut read = drain_groups(&mut subscriber);
	read.dedup();
	assert_eq!(read, [1, 0]);
}

/// `skip_groups` leaves a cached group alone, and replaces every drop, final or stale: the
/// skip is final, so a new upstream subscription never supersedes it.
#[test]
#[cfg(feature = "async")]
fn skipping_replaces_every_drop_but_leaves_a_cached_group() {
	let producer = track_producer("test", Info::timed());
	write_group(&producer, 1);
	producer.give_up(3..4, Hole::Drop);
	producer.give_up(4..5, Hole::stale(Duration::from_secs(1)));
	producer.skip_groups(0..5);
	producer.supersede_stale();
	let drops: Vec<_> = producer
		.state
		.read()
		.drops
		.map
		.iter()
		.map(|(run, hole)| (run.clone(), hole.clone()))
		.collect();
	assert_eq!(drops, [(0..1, Hole::Skip), (2..5, Hole::Skip)]);
}

/// An appended first group skips every key below it, down to 0: a time-keyed track's first
/// group starts at its wall-clock time, and a reader asking from the oldest group must not
/// wait on the keys below it. A received copy's append skips nothing below its first group.
#[test]
#[cfg(feature = "async")]
fn appending_the_first_group_skips_everything_below() {
	let producer = track_producer("test", Info::timed());
	let mut subscriber = producer.subscribe(replay().with_range(0..));
	let waiter = kio::Waiter::noop();
	producer.append_key(5).unwrap().finish().unwrap();
	assert_eq!(subscriber.poll_drop(&waiter), Poll::Ready((0..5, Hole::Skip)));
	assert_eq!(drain_groups(&mut subscriber), [5]);

	let copy = track_producer("test", Info::timed());
	copy.received();
	copy.append_key(5).unwrap().finish().unwrap();
	assert!(copy.state.read().drops.map.is_empty());
}

/// An append after a created first group skips from 0, not from the created group: the
/// producer said it will not go back, and nothing below the created group was produced.
#[test]
#[cfg(feature = "async")]
fn appending_after_a_created_group_skips_from_zero() {
	let producer = track_producer("test", Info::timed());
	let mut subscriber = producer.subscribe(replay().with_range(0..));
	write_group(&producer, 3);
	producer.append_next().unwrap().finish().unwrap();
	let drops: Vec<_> = producer
		.state
		.read()
		.drops
		.map
		.iter()
		.map(|(run, hole)| (run.clone(), hole.clone()))
		.collect();
	assert_eq!(drops, [(0..3, Hole::Skip)]);
	assert_eq!(drained_drops(&mut subscriber), [(0, 3)]);
}

/// A received copy's groups land in any order, so a gap above its newest is still owed.
#[test]
#[cfg(feature = "async")]
fn a_received_gap_is_not_skipped() {
	let producer = track_producer("test", Info::timed());
	producer.received();
	let mut subscriber = producer.subscribe(replay().with_range(0..));
	write_group(&producer, 2);
	write_group(&producer, 5);
	assert!(producer.state.read().drops.map.is_empty());
	assert!(drained_drops(&mut subscriber).is_empty());
	write_group(&producer, 3);
	assert_eq!(drain_groups(&mut subscriber), [5, 3, 2]);
}

/// A received stale run a new upstream subscription supersedes is unknown again, and a group
/// that subscription delivers wins over its drop.
#[test]
#[cfg(feature = "async")]
fn superseded_stale_runs_are_unknown_again() {
	let producer = track_producer("test", Info::timed());
	let budget = Duration::from_millis(500);
	let mut subscriber = producer.subscribe(
		Subscription::default()
			.with_ranges([Range::groups(0..)])
			.with_max(budget),
	);
	let waiter = kio::Waiter::noop();
	producer.give_up(1..2, Hole::stale(budget));
	producer.supersede_stale();
	assert!(
		subscriber.poll_drop(&waiter).is_pending(),
		"no verdict under the new subscription"
	);
	assert!(producer.state.read().drops.map.is_empty());
	write_group(&producer, 1);
	assert_eq!(drain_groups(&mut subscriber), [1]);
}

/// A superseded stale run leaves nothing a cursor still holds to report, even the part
/// of it queued behind an earlier report.
#[test]
#[cfg(feature = "async")]
fn superseding_withdraws_a_partly_reported_stale_run() {
	let producer = track_producer("test", Info::timed());
	let budget = Duration::from_millis(500);
	// Held above the runs, so the join reaching back past it reads every group above them.
	write_group(&producer, 7);
	let mut subscriber = producer.subscribe(within(budget, None));
	let waiter = kio::Waiter::noop();
	producer.drop_groups(4..5);
	assert_eq!(subscriber.poll_drop(&waiter), Poll::Ready((4..5, Hole::Drop)));
	producer.give_up(3..7, Hole::stale(budget));
	assert_eq!(subscriber.poll_drop(&waiter), Poll::Ready((3..4, Hole::stale(budget))));
	producer.supersede_stale();
	assert!(subscriber.poll_drop(&waiter).is_pending(), "5 and 6 are unknown again");
}

/// A report describes a miss, not a delivery: a late group is still handed out once.
#[test]
#[cfg(feature = "async")]
fn a_reported_drop_still_allows_a_late_group() {
	let producer = track_producer("test", Info::timed());
	let mut subscriber = producer.subscribe(replay());
	let waiter = kio::Waiter::noop();
	producer.drop_groups(2..4);
	assert_eq!(subscriber.poll_drop(&waiter), Poll::Ready((2..4, Hole::Drop)));
	assert!(subscriber.poll_drop(&waiter).is_pending());
	write_group(&producer, 3);
	assert_eq!(drain_groups(&mut subscriber), [3]);
	assert!(subscriber.poll_drop(&waiter).is_pending());
	assert!(drain_groups(&mut subscriber).is_empty());
}

/// A drop ends a group still arriving at once, for the reader already holding it, before
/// any stream reset or track end. A group that finished here stays whole.
#[test]
#[cfg(feature = "async")]
fn a_drop_ends_a_held_group() {
	let producer = track_producer("test", Info::timed());
	let mut subscriber = producer.subscribe(replay().ordered(Order::Ascending));
	let mut open = producer.create_empty(group::Info { start: 0 }).unwrap();
	open.write_frame(Frame::new(open.key_time(), &b"a"[..])).unwrap();
	let mut finished = producer.create_empty(group::Info { start: 1 }).unwrap();
	finished
		.write_frame(Frame::new(finished.key_time(), &b"b"[..]))
		.unwrap();
	finished.finish().unwrap();

	let mut held = subscriber.assert_group();
	assert_eq!(
		&held.read_frame().now_or_never().unwrap().unwrap().unwrap().payload[..],
		b"a"
	);
	assert!(
		held.read_frame().now_or_never().is_none(),
		"the group is still arriving"
	);

	producer.drop_groups(0..2);
	assert!(matches!(
		held.read_frame().now_or_never(),
		Some(Err(Error::Stream(StreamError::NotFound)))
	));
	let mut whole = subscriber.assert_group();
	assert_eq!(whole.start, 1);
	assert_eq!(
		&whole.read_frame().now_or_never().unwrap().unwrap().unwrap().payload[..],
		b"b"
	);
	assert!(matches!(whole.read_frame().now_or_never(), Some(Ok(None))));
}

/// A drop judges the subscription, not a fetch: a fetched head still arriving keeps
/// serving the group to its end after the drop ends the live copy.
#[kio::test]
#[cfg(feature = "async")]
async fn a_drop_spares_a_fetched_head_still_arriving() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let consumer = producer.consume();

	let mut live = producer.create_empty(group::Info { start: 0 }).unwrap();
	live.start_at(1).unwrap();
	live.write_frame(Frame::new(live.key_time(), &b"delta"[..])).unwrap();
	let _fetch = consumer.fetch_group(0, None);
	let fill = dynamic.requested_fill().await.unwrap().expect("a live track");
	let mut head = fill.accept(0, Info::timed()).unwrap().expect("a fresh group");
	head.write_frame(Frame::new(head.key_time(), &b"snapshot"[..])).unwrap();

	producer.drop_groups(0..1);
	head.write_frame(Frame::new(head.key_time(), &b"delta"[..])).unwrap();
	head.finish().unwrap();

	let mut group = consumer.peek_group(0).expect("the head still serves group 0");
	for payload in [&b"snapshot"[..], b"delta"] {
		assert_eq!(&group.read_frame().await.unwrap().unwrap().payload[..], payload);
	}
	assert!(matches!(group.read_frame().await, Ok(None)));
}

/// Cache policy and a cancel are deliberate holes, not cuts: an expired, evicted, or
/// cancelled group, and a reset carrying such a code, stay out of the readers' way.
#[test]
#[cfg(feature = "async")]
fn a_policy_abort_is_a_hole() {
	for err in [
		Error::Stream(StreamError::Old),
		Error::Stream(StreamError::Evicted),
		Error::Timeout,
		Error::Stream(StreamError::Cancel),
		Error::Stream(StreamError::Old),
		Error::Stream(StreamError::DeliveryTimeout),
		Error::Stream(StreamError::Cancel),
	] {
		let producer = track_producer("test", Info::timed());
		let mut subscriber = producer.subscribe(replay());
		let mut group = producer.create_empty(group::Info { start: 0 }).unwrap();
		group.write_frame(Frame::new(group.key_time(), &b"a"[..])).unwrap();
		group.handle().abort(err.clone()).unwrap();
		producer
			.create_empty(group::Info { start: 1 })
			.unwrap()
			.finish()
			.unwrap();
		assert_eq!(subscriber.assert_group().start, 1, "{err:?}");
	}
}

/// A time start is the group containing it, the newest starting at or before it, and a
/// time end includes the group containing it.
#[test]
#[cfg(feature = "async")]
fn time_anchors_resolve_against_the_keys() {
	let producer = track_producer("test", Info::timed());
	for key in [0, 1000, 2000, 3000] {
		write_group(&producer, key);
	}
	let time = |start, end| {
		replay().with_ranges([Range {
			start: crate::track::Start::Time(start),
			end: Some(end),
			..Default::default()
		}])
	};

	let mut seek = producer.subscribe(time(1500, 2000));
	assert_eq!(drain(&mut seek), vec![2000, 1000]);

	let mut early = producer.subscribe(time(0, 500));
	assert_eq!(drain(&mut early), vec![0]);

	// Past the newest start: open for the groups that start inside the end.
	let mut live = producer.subscribe(time(3000, 4500));
	assert_eq!(drain(&mut live), vec![3000]);
	for key in [4000, 5000, 6000] {
		write_group(&producer, key);
	}
	assert_eq!(drain(&mut live), vec![4000]);
}

/// A whole group's span runs from its start to its End: a time inside it starts at that
/// group, and a time in the pause past it belongs to no group, so a time start there starts
/// at the next group, even before that group exists, and a time end there stops after the
/// whole group. A group with no End spans up to the next start, as before.
#[test]
#[cfg(feature = "async")]
fn time_anchors_resolve_against_group_spans() {
	let producer = track_producer("test", Info::timed());
	let append = |start: u64, end: Option<u64>| {
		let mut group = producer.append_empty(Timestamp::from_millis(start).unwrap()).unwrap();
		group
			.write_frame(Frame::new(Timestamp::from_millis(start).unwrap(), &b"x"[..]))
			.unwrap();
		match end {
			Some(end) => drop(group.finish_at(end).unwrap()),
			None => drop(group.finish().unwrap()),
		}
	};
	let time = |start, end: Option<u64>| {
		replay().with_ranges([Range {
			start: crate::track::Start::Time(start),
			end,
			..Default::default()
		}])
	};
	let start = |subscriber: &mut Subscriber| subscriber.resolved_range(0).map(|resolved| resolved.start);
	append(0, Some(1000));
	append(1000, Some(1400));

	let mut inside = producer.subscribe(time(1200, None));
	assert_eq!(start(&mut inside), Some(1000), "inside the span");
	let mut paused = producer.subscribe(time(1700, None));
	assert_eq!(start(&mut paused), Some(1400), "in the pause: at the next group");
	let mut at_end = producer.subscribe(time(1400, None));
	assert_eq!(start(&mut at_end), Some(1400), "an End is past the span");
	assert_eq!(drain(&mut inside), vec![1000]);
	assert_eq!(drain(&mut paused), Vec::<u64>::new(), "1000 ended before 1700");
	assert_eq!(drain(&mut at_end), Vec::<u64>::new());

	append(2000, None);
	assert_eq!(drain(&mut inside), vec![2000]);
	assert_eq!(drain(&mut paused), vec![2000]);
	assert_eq!(drain(&mut at_end), vec![2000]);

	// Its own start names a group whatever its End.
	assert_eq!(start(&mut producer.subscribe(time(1000, None))), Some(1000));
	let mut through = producer.subscribe(time(0, Some(1700)));
	assert_eq!(
		drain(&mut through),
		vec![1000, 0],
		"a time end in the pause stops after 1000"
	);
	// 2000 has no End, so it spans up to the next start.
	let mut open = producer.subscribe(time(2500, None));
	assert_eq!(start(&mut open), Some(2000));
}

/// A group joined mid-group still starts at its key, whatever its first frame held says:
/// a time start inside it names it. The range is open, since a bounded read takes whole
/// groups only.
#[test]
#[cfg(feature = "async")]
fn a_partial_group_starts_at_its_key() {
	let producer = track_producer("test", Info::timed());
	write_group(&producer, 0);
	write_group(&producer, 1000);
	let mut partial = producer.create_empty(group::Info { start: 2000 }).unwrap();
	partial.start_at(1).unwrap();
	partial
		.write_frame(Frame::new(
			Timestamp::from_millis(2500).unwrap(),
			bytes::Bytes::from_static(b"x"),
		))
		.unwrap();
	partial.finish().unwrap();

	let mut seek = producer.subscribe(replay().with_ranges([Range {
		start: crate::track::Start::Time(2200),
		end: None,
		..Default::default()
	}]));
	assert_eq!(drain(&mut seek), vec![2000]);
}

/// A time start resolves on keys alone: groups opened before their first frames are read
/// from the one containing it.
#[test]
#[cfg(feature = "async")]
fn a_time_start_needs_no_frame() {
	for order in [Order::Ascending, Order::Descending] {
		let producer = track_producer("test", Info::timed());
		let _groups: Vec<_> = (2..10)
			.map(|second| producer.create_empty(group::Info { start: second * 1000 }).unwrap())
			.collect();
		let since = [Range {
			start: crate::track::Start::Time(2500),
			end: None,
			..Default::default()
		}];
		let mut subscriber = producer.subscribe(replay().with_ranges(since).ordered(order));
		let mut read = drain(&mut subscriber);
		read.sort_unstable();
		assert_eq!(
			read,
			(2..10).map(|second| second * 1000).collect::<Vec<_>>(),
			"{order:?}"
		);
	}
}

/// A time end settles on keys alone: a group opened before its first frame is inside the
/// end or past it by its key.
#[test]
#[cfg(feature = "async")]
fn a_time_end_needs_no_frame() {
	let producer = track_producer("test", Info::timed());
	let _groups: Vec<_> = [0, 400, 600]
		.into_iter()
		.map(|key| producer.create_empty(group::Info { start: key }).unwrap())
		.collect();
	let mut subscriber = producer.subscribe(replay().with_ranges([Range {
		start: crate::track::Start::Time(0),
		end: Some(500),
		..Default::default()
	}]));
	assert_eq!(drain(&mut subscriber), vec![400, 0]);
	assert_eq!(
		subscriber.resolved_keys([0]),
		vec![Some(Resolved {
			start: 0,
			end: Some(501),
			floored: true
		})]
	);
}

/// A scale-less track's keys are bare units, so a time anchor reads them as they are.
#[test]
#[cfg(feature = "async")]
fn an_untimed_track_reads_time_anchors_as_keys() {
	let producer = untimed_producer();
	for key in [0, 5, 10, 15] {
		producer
			.append_empty(Timestamp::unscaled(key))
			.unwrap()
			.finish()
			.unwrap();
	}
	let mut subscriber = producer.subscribe(replay().with_ranges([Range {
		start: crate::track::Start::Time(7),
		end: Some(10),
		..Default::default()
	}]));
	assert_eq!(drain(&mut subscriber), vec![10, 5]);
}

/// A widened budget re-offers the cached groups the cursor skipped as stale, newest
/// first by default, and never a group it already handed out.
#[test]
#[cfg(feature = "async")]
fn a_widened_budget_reoffers_what_it_skipped_as_stale() {
	let mut producer = track_producer("test", Info::timed());
	let narrow = Subscription::default().with_max(Duration::from_millis(1500));
	let mut subscriber = producer.subscribe(narrow.clone());
	append_at(&mut producer, 0);
	assert_eq!(drain(&mut subscriber), vec![0]);
	for millis in [1000, 2000, 3000, 6000] {
		append_at(&mut producer, millis);
	}
	// Groups 1 and 2 reach 2s and 3s, at least 1.5s behind the 6s edge.
	assert_eq!(drain(&mut subscriber), vec![4, 3]);

	subscriber.update(narrow.with_max(Duration::from_secs(10))).unwrap();
	assert_eq!(
		drain(&mut subscriber),
		vec![2, 1],
		"newest first, never 0, 3, or 4 again"
	);
	assert_eq!(drain(&mut subscriber), Vec::<u64>::new());
}

/// A group skipped as stale under the current budget is not one the subscriber may still
/// hand out, until the budget widens past the one it was judged under.
#[test]
#[cfg(feature = "async")]
fn a_stale_skip_may_be_taken_only_once_the_budget_widens() {
	let mut producer = track_producer("test", Info::timed());
	let narrow = Subscription::default().with_max(Duration::from_millis(1500));
	let mut subscriber = producer.subscribe(narrow.clone());
	append_at(&mut producer, 0);
	assert_eq!(drain(&mut subscriber), vec![0]);
	for millis in [1000, 2000, 3000, 6000] {
		append_at(&mut producer, millis);
	}
	assert_eq!(drain(&mut subscriber), vec![4, 3]);
	assert!(!subscriber.taking().may_take(0), "handed out");
	assert!(!subscriber.taking().may_take(1), "skipped as stale under this budget");
	assert!(subscriber.taking().may_take(5), "not arrived yet");

	subscriber.update(narrow.with_max(Duration::from_secs(10))).unwrap();
	assert!(subscriber.taking().may_take(1), "a wider budget offers it again");
	assert_eq!(drain(&mut subscriber), vec![2, 1]);
	assert!(!subscriber.taking().may_take(1), "handed out");
}

/// A stale skip stays one the subscriber may not hand out once the groups that convicted
/// it leave the cache: the walk passed it, and only a widening offers it again.
#[test]
#[cfg(feature = "async")]
fn a_stale_skip_may_not_be_taken_once_its_successors_leave() {
	let mut producer = track_producer("test", Info::timed());
	let narrow = Subscription::default().with_max(Duration::from_millis(1500));
	let mut subscriber = producer.subscribe(narrow.clone());
	append_at(&mut producer, 0);
	assert_eq!(drain(&mut subscriber), vec![0]);
	for millis in [1000, 2000, 3000, 6000] {
		append_at(&mut producer, millis);
	}
	assert_eq!(drain(&mut subscriber), vec![4, 3]);
	evict(&producer, 3);
	evict(&producer, 4);
	assert!(!subscriber.taking().may_take(1), "skipped, and no wider budget yet");
	assert!(!subscriber.taking().may_take(2), "skipped, and no wider budget yet");

	subscriber.update(narrow.with_max(Duration::from_secs(10))).unwrap();
	assert!(subscriber.taking().may_take(1), "a wider budget offers it again");
}

/// A widening owes a stale skip whether or not the pool evicted it meanwhile: one it lost
/// is asked of the fills, as any lost group a reader has yet to take is.
#[test]
#[cfg(feature = "async")]
fn a_widening_asks_again_for_a_lost_stale_skip() {
	let read = |lost: bool| {
		let mut producer = track_producer("test", Info::timed());
		let requests = producer.requests();
		let narrow = Subscription::default().with_max(Duration::from_millis(1500));
		let mut subscriber = producer.subscribe(narrow.clone());
		append_at(&mut producer, 0);
		assert_eq!(drain(&mut subscriber), vec![0]);
		for millis in [1000, 2000, 3000, 6000] {
			append_at(&mut producer, millis);
		}
		assert_eq!(drain(&mut subscriber), vec![4, 3]);
		if lost {
			producer.evict_for_debt(1);
			producer.evict_for_debt(2);
		}
		// Handing out a group prunes the skipped runs.
		append_at(&mut producer, 7000);
		assert_eq!(drain(&mut subscriber), vec![5]);
		subscriber.update(narrow.with_max(Duration::from_secs(10))).unwrap();
		let mut fills = Vec::new();
		let mut read = drain(&mut subscriber);
		while serve_fills(&requests, &mut fills, 1) > 0 {
			read.extend(drain(&mut subscriber));
		}
		read.sort();
		read
	};
	assert_eq!(read(false), [1, 2]);
	assert_eq!(read(true), [1, 2], "the lost skip is asked again");
}

/// Re-offered under a budget the track's max age bounds, a group still stale there is
/// final: the subscriber may not hand it out, though its skip is no longer recorded, nor
/// once the groups that convicted it leave the cache.
#[test]
#[cfg(feature = "async")]
fn a_stale_skip_at_the_max_age_bound_may_not_be_taken() {
	let info = Info::timed().with_max_age(Duration::from_millis(1500));
	let mut producer = track_producer("test", info);
	let narrow = Subscription::default().with_max(Duration::from_secs(1));
	let mut subscriber = producer.subscribe(narrow.clone());
	append_at(&mut producer, 0);
	assert_eq!(drain(&mut subscriber), vec![0]);
	for millis in [1000, 2000, 3000, 6000] {
		append_at(&mut producer, millis);
	}
	assert_eq!(drain(&mut subscriber), vec![4, 3]);

	subscriber.update(narrow.with_max(Duration::from_secs(10))).unwrap();
	assert_eq!(drain(&mut subscriber), Vec::<u64>::new(), "still stale at the bound");
	assert!(!subscriber.taking().may_take(1));
	assert!(!subscriber.taking().may_take(2));
	evict(&producer, 3);
	evict(&producer, 4);
	assert!(!subscriber.taking().may_take(1));
	assert!(!subscriber.taking().may_take(2));
}

/// An ascending subscription gets the re-offer lowest first.
#[test]
#[cfg(feature = "async")]
fn an_ascending_widening_reoffers_lowest_first() {
	let mut producer = track_producer("test", Info::timed());
	for millis in [0, 1000, 2000, 5000] {
		append_at(&mut producer, millis);
	}
	let narrow = Subscription::default()
		.with_max(Duration::from_millis(1500))
		.ordered(Order::Ascending);
	let mut subscriber = producer.subscribe(narrow.clone());
	assert_eq!(drain(&mut subscriber), vec![2, 3]);
	subscriber.update(narrow.with_max(Duration::from_secs(10))).unwrap();
	assert_eq!(drain(&mut subscriber), vec![0, 1]);
}

/// A widening that covers only the newer of two skipped groups hands it out without
/// folding the older one into the delivered floor: a further widening still owes it.
#[test]
#[cfg(feature = "async")]
fn a_partial_widening_keeps_the_older_skip_owed() {
	let mut producer = track_producer("test", Info::timed());
	let narrow = Subscription::default().with_max(Duration::from_millis(1500));
	let mut subscriber = producer.subscribe(narrow.clone());
	append_at(&mut producer, 0);
	assert_eq!(drain(&mut subscriber), vec![0]);
	for millis in [1000, 2000, 4000] {
		append_at(&mut producer, millis);
	}
	assert_eq!(drain(&mut subscriber), vec![3, 2]);
	for millis in [5000, 6000, 9000] {
		append_at(&mut producer, millis);
	}
	assert_eq!(drain(&mut subscriber), vec![6, 5]);

	// Group 4 reaches 6s, 3s behind the 9s edge; group 1 reaches 2s, 7s behind.
	subscriber
		.update(narrow.clone().with_max(Duration::from_secs(4)))
		.unwrap();
	assert_eq!(drain(&mut subscriber), vec![4]);
	subscriber.update(narrow.with_max(Duration::from_secs(10))).unwrap();
	assert_eq!(drain(&mut subscriber), vec![1]);
}

/// Handing out the newest group a widened range owes never folds the older ones it still
/// owes into the delivered floor before they are judged: a later budget widening gets the
/// ones judged stale.
#[test]
#[cfg(feature = "async")]
fn a_newest_first_range_reoffer_keeps_the_older_owed_groups() {
	let mut producer = track_producer("test", Info::timed());
	for millis in [0, 1000, 2000, 3000, 6000] {
		append_at(&mut producer, millis);
	}
	let narrow = Subscription::default().with_max(Duration::from_millis(1500));
	let mut subscriber = producer.subscribe(narrow.clone());
	subscriber.set_range(3..5);
	assert_eq!(drain(&mut subscriber), vec![4, 3]);
	for millis in [20_000, 40_000] {
		append_at(&mut producer, millis);
	}

	subscriber.set_range(0..);
	// Groups 0 through 2 reach 3s at most, far behind the 40s edge.
	assert_eq!(drain(&mut subscriber), vec![6, 5]);
	subscriber.update(narrow.with_max(Duration::from_secs(60))).unwrap();
	assert_eq!(drain(&mut subscriber), vec![2, 1, 0]);
}

/// How many runs of skipped groups `subscriber` holds.
#[cfg(feature = "async")]
fn skipped_runs(subscriber: &Subscriber) -> usize {
	let Inner::Plain(cursor) = &subscriber.inner else {
		unreachable!()
	};
	cursor.record.skipped.runs()
}

/// The groups handed out around a skipped one aging past the budget does not fold it in
/// with them: a widening still owes it.
#[test]
#[cfg(feature = "async")]
fn a_skipped_group_outlives_the_fold_of_its_neighbours() {
	let mut producer = track_producer("test", Info::timed());
	let narrow = Subscription::default().with_max(Duration::from_millis(1500));
	let mut subscriber = producer.subscribe(narrow.clone());
	append_at(&mut producer, 0);
	assert_eq!(drain(&mut subscriber), vec![0]);
	for millis in [1000, 2000, 3000, 6000] {
		append_at(&mut producer, millis);
	}
	assert_eq!(drain(&mut subscriber), vec![4, 3]);
	// Groups 3 and 4 are past the budget now, which would write off the gap below them.
	for millis in [20_000, 40_000] {
		append_at(&mut producer, millis);
		assert_eq!(drain(&mut subscriber).len(), 1);
	}
	assert_eq!(
		subscriber.delivered_runs(),
		2,
		"folded up to the skipped groups, no further"
	);

	subscriber.update(narrow.with_max(Duration::from_secs(60))).unwrap();
	assert_eq!(drain(&mut subscriber), vec![2, 1]);
}

/// A group skipped at the track's max age bound is final: no widening passes the bound, so
/// the cursor keeps no record of it and its gap folds as the groups above it age out.
#[test]
#[cfg(feature = "async")]
fn a_skip_at_the_max_age_bound_folds_into_the_floor() {
	let mut producer = track_producer("test", Info::timed().with_max_age(Duration::from_millis(500)));
	for millis in [0, 1000, 2000] {
		append_at(&mut producer, millis);
	}
	let mut subscriber = producer.subscribe(Subscription::default().with_max(Duration::from_secs(10)));
	assert_eq!(drain(&mut subscriber), vec![2, 1]);
	assert_eq!(skipped_runs(&subscriber), 0);
	append_at(&mut producer, 3000);
	assert_eq!(drain(&mut subscriber), vec![3]);
	assert_eq!(subscriber.delivered_runs(), 1, "the gap at group 0 folded");
}

/// A skipped group gone from the cache can never be offered again, so the cursor forgets
/// it and a widening finds nothing.
#[test]
#[cfg(feature = "async")]
fn an_evicted_skip_is_forgotten() {
	let mut producer = track_producer("test", Info::timed());
	let narrow = Subscription::default().with_max(Duration::from_millis(1500));
	let mut subscriber = producer.subscribe(narrow.clone());
	append_at(&mut producer, 0);
	assert_eq!(drain(&mut subscriber), vec![0]);
	for millis in [1000, 2000, 3000, 6000] {
		append_at(&mut producer, millis);
	}
	assert_eq!(drain(&mut subscriber), vec![4, 3]);
	assert_eq!(skipped_runs(&subscriber), 1);

	evict(&producer, 1);
	evict(&producer, 2);
	append_at(&mut producer, 7000);
	assert_eq!(drain(&mut subscriber), vec![5]);
	assert_eq!(skipped_runs(&subscriber), 0);
	subscriber.update(narrow.with_max(Duration::from_secs(60))).unwrap();
	assert_eq!(drain(&mut subscriber), Vec::<u64>::new());
}
/// Distinct transport starts retain delivery outcomes, but share the same indexed
/// bytes even while every earlier delivery is held by an unread consumer.
#[kio::test]
#[cfg(feature = "async")]
async fn distinct_tail_readers_share_canonical_content() {
	for size in [0, 1, 1024] {
		for bounded in [false, true] {
			let producer = track_producer("test", Info::timed());
			let pool = producer.broadcast.pool.clone();
			let dynamic = producer.requests();
			let consumer = producer.consume();
			let mut live = producer.create_empty(group::Info { start: 0 }).unwrap();
			live.start_at(32).unwrap();
			live.write_frame(Frame::new(live.key_time(), vec![32; size])).unwrap();
			assert!(
				live.handle().content().is_none(),
				"a single copy keeps its fast representation"
			);
			let mut held = Vec::new();
			let mut deliveries = vec![live.handle()];
			let end = if bounded { 17 } else { 33 };
			for start in (1..=8).rev() {
				let pending = consumer.fetch_range(
					0,
					FetchOptions {
						options: group::Fetch {
							frame_start: start,
							..Default::default()
						},
						end: bounded.then_some(end),
					},
				);
				let fill = dynamic.requested_fill_group().await.unwrap();
				let mut tail = fill.accept(Info::timed()).unwrap().expect("a fresh group");
				for frame in start..end {
					tail.write_frame(Frame::new(tail.key_time(), vec![frame as u8; size]))
						.unwrap();
				}
				let tail = tail.finish().unwrap();
				deliveries.push(tail.handle());
				held.push(pending.await.unwrap());
			}
			let owner = deliveries[0].content().unwrap();
			for delivery in &deliveries {
				assert!(Arc::ptr_eq(&owner, &delivery.content().unwrap()));
			}
			let (rows, bytes, _) = owner.cost();
			assert_eq!(rows, if bounded { 17 } else { 32 });
			assert_eq!(bytes, rows * size);
			let total = pool.used();
			let mut pointers = BTreeMap::new();
			for (copy, reader) in held.iter_mut().enumerate() {
				for index in (8 - copy) as u64..end {
					assert_eq!(reader.index(), index);
					let frame = reader.read_frame().await.unwrap().unwrap();
					assert_eq!(frame.payload.as_ref(), vec![index as u8; size]);
					if size != 0
						&& let Some(prior) = pointers.insert(index, frame.payload.as_ptr() as usize)
					{
						assert_eq!(
							prior,
							frame.payload.as_ptr() as usize,
							"one physical payload for every matching frame"
						);
					}
				}
				if bounded {
					assert!(reader.read_frame().await.unwrap().is_none());
				}
			}
			drop((pointers, owner, deliveries));
			assert_eq!(
				pool.used(),
				total,
				"identity probes neither own nor conceal payload copies"
			);
			drop(held);
			live.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
		}
	}
}

/// Activation preserves an already-streaming reader and producer, and every
/// delivery's progress, arrival and abort while sharing the origin's admission.
#[kio::test]
#[cfg(feature = "async")]
async fn canonical_activation_preserves_inflight_delivery_ownership() {
	for abort_first in [false, true] {
		let budget = frame::Budget::new(1024);
		let broadcast = Arc::new(broadcast::Info {
			frames: budget.clone(),
			..Default::default()
		});
		let producer = Producer::new(broadcast, "test", Info::timed());
		let mut first = producer.create_empty(group::Info { start: 0 }).unwrap();
		first.start_at(4).unwrap();
		let mut first_read = first.consume().with_range(4..);
		let mut first = first
			.create_frame(frame::Info {
				size: 1024,
				timestamp: Timestamp::ZERO,
			})
			.unwrap();
		first.write(vec![4; 512]).unwrap();
		let mut streaming = first_read.next_frame().await.unwrap().unwrap();
		let early = streaming.read_chunk().await.unwrap().unwrap();
		assert_eq!(early.as_ref(), &[4; 512]);
		let mut second = producer
			.state
			.write()
			.ok()
			.unwrap()
			.insert_group_request(0, group::Bounds { start: 3, end: Some(5) }, None)
			.unwrap()
			.expect("a fresh group");
		second
			.write_frame(Frame::new(second.key_time(), b"three".as_slice()))
			.unwrap();
		let mut second_read = second.consume().with_range(4..);
		let mut second = second
			.create_frame(frame::Info {
				size: 1024,
				timestamp: Timestamp::ZERO,
			})
			.unwrap();
		assert!(
			budget.reserve(1).is_none(),
			"overlap shares the first producer's reservation"
		);
		assert_eq!(first.remaining(), 512);
		second.write(vec![4; 256]).unwrap();
		assert_eq!(first.remaining(), 512, "another delivery credits no progress");
		assert!(streaming.read_chunk().now_or_never().is_none());
		kio::clock::sim::advance(Duration::from_millis(20)).await;
		if abort_first {
			first.abort_with(Error::Stream(StreamError::Cancel));
			assert!(budget.reserve(1).is_none(), "the survivor still holds admission");
			second.write(vec![4; 768]).unwrap();
			let second = second.finish().unwrap();
			second.finish().unwrap();
			assert!(matches!(
				streaming.read_chunk().await,
				Err(Error::Stream(StreamError::Cancel))
			));
			let frame = second_read.read_frame().await.unwrap().unwrap();
			assert_eq!(frame.payload.as_ref(), &[4; 1024]);
			assert_eq!(
				early.as_ptr(),
				frame.payload.as_ptr(),
				"the survivor reuses the published storage"
			);
		} else {
			second.write(vec![4; 768]).unwrap();
			let second = second.finish().unwrap();
			second.finish().unwrap();
			let later_copy = second_read.read_frame().await.unwrap().unwrap();
			assert!(
				budget.reserve(1).is_none(),
				"the slower first delivery still owns admission"
			);
			assert_eq!(first.remaining(), 512);
			assert!(streaming.read_chunk().now_or_never().is_none());
			kio::clock::sim::advance(Duration::from_millis(10)).await;
			first.write(vec![4; 512]).unwrap();
			let first = first.finish().unwrap();
			let first = first.finish().unwrap();
			let original_copy = first.consume().with_range(4..).read_frame().await.unwrap().unwrap();
			assert_eq!(
				original_copy.created.duration_since(later_copy.created),
				Duration::from_millis(10)
			);
			assert_eq!(original_copy.payload.as_ptr(), later_copy.payload.as_ptr());
			assert_eq!(early.as_ptr(), later_copy.payload.as_ptr());
			assert_eq!(streaming.read_chunk().await.unwrap().unwrap().as_ref(), &[4; 512]);
		}
		assert!(
			budget.reserve(1024).is_some(),
			"all completed producers return admission"
		);
	}
}
/// IETF Object IDs can occupy different delivery ordinals. Sharing bytes must
/// preserve their typed fields and each delivery's independent terminal record.
#[kio::test]
#[cfg(feature = "async")]
async fn canonical_content_keys_typed_objects_by_id_not_ordinal() {
	fn wire(first: u64) -> group::Wire {
		group::Wire {
			sparse: true,
			first_object: false,
			first_id: first,
			extensions: true,
			has_end: true,
			hole: None,
			last: None,
		}
	}
	fn write(group: group::Producer, id: u64, payload: &'static [u8]) -> group::Producer {
		let mut frame = group
			.create_object(frame::Header {
				info: frame::Info {
					size: payload.len() as u64,
					timestamp: Timestamp::ZERO,
				},
				fields: Some(Arc::new(super::super::object::Fields {
					id,
					properties: super::super::object::Properties {
						block: Some(super::super::object::Block {
							// Each Object ID's own property, so sharing can't swap them.
							bytes: bytes::Bytes::copy_from_slice(&[0x20, id as u8]),
							immutable: id.is_multiple_of(2),
						}),
					},
				})),
				inflated: None,
			})
			.unwrap();
		frame.write(payload).unwrap();
		frame.finish().unwrap()
	}
	let producer = track_producer("test", Info::timed());
	let mut live = producer.create_empty(group::Info { start: 0 }).unwrap();
	live.start_at(2).unwrap();
	live.set_wire(wire(100)).unwrap();
	let live = write(live, 100, b"a");
	let head = producer
		.state
		.write()
		.ok()
		.unwrap()
		.insert_group_request(0, group::Bounds { start: 1, end: Some(3) }, None)
		.unwrap()
		.expect("a fresh group");
	head.set_wire(wire(90)).unwrap();
	let head = write(head, 90, b"b");
	let head = write(head, 100, b"a");
	head.set_end_object(super::super::object::Fields {
		id: 101,
		properties: Default::default(),
	})
	.unwrap();
	let head = head.finish().unwrap();
	let earlier = producer
		.state
		.write()
		.ok()
		.unwrap()
		.insert_group_request(0, group::Bounds { start: 0, end: Some(2) }, None)
		.unwrap()
		.expect("a fresh group");
	earlier.set_wire(wire(90)).unwrap();
	let earlier = write(earlier, 90, b"b");
	let earlier = write(earlier, 95, b"c");
	let earlier = earlier.finish().unwrap();
	assert!(head.consume().end_object().is_some_and(|fields| fields.id == 101));
	assert!(
		earlier.consume().end_object().is_none(),
		"content sharing copies no terminal metadata"
	);
	let mut prior = head.consume().with_range(1..).compressed();
	let mut later = earlier.consume().compressed();
	let mut a = arrayvec::ArrayVec::<frame::Object, 4>::new();
	let mut b = arrayvec::ArrayVec::<frame::Object, 4>::new();
	assert!(matches!(
		prior.poll_read_objects(&kio::Waiter::noop(), &mut a),
		Poll::Ready(Ok(2))
	));
	assert!(matches!(
		later.poll_read_objects(&kio::Waiter::noop(), &mut b),
		Poll::Ready(Ok(2))
	));
	assert_eq!(
		a.iter()
			.map(|object| object.fields.as_ref().unwrap().id)
			.collect::<Vec<_>>(),
		[90, 100]
	);
	assert_eq!(
		b.iter()
			.map(|object| object.fields.as_ref().unwrap().id)
			.collect::<Vec<_>>(),
		[90, 95]
	);
	assert_eq!(
		a[0].payload.chunk_at(0).as_ptr(),
		b[0].payload.chunk_at(0).as_ptr(),
		"one Object ID shares bytes across different ordinals"
	);
	assert_eq!(
		b[1].payload.contiguous(0),
		b"c".as_slice(),
		"the same ordinal cannot alias a different Object ID"
	);
	for object in a.iter().chain(&b) {
		let fields = object.fields.as_ref().unwrap();
		let block = fields.properties.block.as_ref().unwrap();
		assert_eq!(&block.bytes[..], [0x20, fields.id as u8], "object {}", fields.id);
		assert_eq!(block.immutable, fields.id.is_multiple_of(2), "object {}", fields.id);
	}
	assert_eq!(live.handle().content().unwrap().cost().0, 3);
}

/// Compressed transport refills keep the received slices, share one inflation,
/// and continue widening hostile tail requests rather than minting local encoders.
#[kio::test]
#[cfg(feature = "async")]
async fn canonical_compressed_ingress_preserves_raw_plain_and_widening() {
	fn ingest(group: group::Producer, object: &frame::Object) -> group::Producer {
		assert!(
			object.inflated.is_some(),
			"compressed ingress carries the stored representation"
		);
		let mut frame = group
			.create_object(frame::Header {
				info: frame::Info {
					size: object.payload.len() as u64,
					timestamp: object.timestamp,
				},
				fields: object.fields.clone(),
				inflated: object.inflated,
			})
			.unwrap();
		let mut at = 0;
		while at < object.payload.len() {
			let chunk = object.payload.chunk_at(at);
			at += chunk.len();
			frame.write(bytes::Bytes::copy_from_slice(&chunk)).unwrap();
		}
		frame.finish().unwrap()
	}
	let info = Info::timed().with_compression(Compression::Deflate);
	let reference = track_producer("reference", info.clone());
	let mut source = reference.create_empty(group::Info { start: 0 }).unwrap();
	let expected: Vec<_> = (0..9)
		.map(|index| bytes::Bytes::from(format!("shared dictionary frame {index}; ").repeat(64)))
		.collect();
	for payload in &expected {
		source
			.write_frame(Frame::new(source.key_time(), payload.clone()))
			.unwrap();
	}
	let source = source.finish().unwrap();
	let mut stored = arrayvec::ArrayVec::<frame::Object, 16>::new();
	assert!(matches!(
		source
			.consume()
			.compressed()
			.poll_read_objects(&kio::Waiter::noop(), &mut stored),
		Poll::Ready(Ok(9))
	));
	let producer = track_producer("test", info.clone());
	let requests = producer.requests();
	let consumer = producer.consume();
	let mut live = producer.create_empty(group::Info { start: 0 }).unwrap();
	live.start_at(8).unwrap();
	let live = ingest(live, &stored[8]);
	let mut raw_live = live.consume().with_range(8..).compressed();
	let raw_live = raw_live.read_frame().await.unwrap().unwrap();
	assert!(
		matches!(live.consume().with_range(8..).read_frame().await, Err(Error::Lagged)),
		"canonical storage does not grant a missing compression prefix"
	);
	let pending = consumer.fetch_range(
		0,
		FetchOptions {
			options: group::Fetch {
				frame_start: 2,
				..Default::default()
			},
			end: Some(4),
		},
	);
	let fill = requests.requested_fill_group().await.unwrap();
	assert_eq!((fill.frame_start(), fill.frame_end()), (0, None));
	let mut head = fill.accept(info).unwrap().expect("a fresh group");
	for object in &stored[..8] {
		head = ingest(head, object);
	}
	let registry = stats::Registry::new(stats::Config::new());
	let meter = registry.publisher_meter(crate::Path::new("demo").unwrap(), &stats::Tier::default());
	let mut first = head.consume().with_meter(meter.clone());
	assert_eq!(first.read_frame().await.unwrap().unwrap().payload, expected[0]);
	kio::clock::sim::advance(Duration::from_millis(20)).await;
	head = ingest(head, &stored[8]);
	let head = head.finish().unwrap();
	pending.await.unwrap();
	let mut raw_head = head.consume().with_range(8..).compressed();
	let raw_head = raw_head.read_frame().await.unwrap().unwrap();
	assert_eq!(
		raw_live.payload.as_ptr(),
		raw_head.payload.as_ptr(),
		"stored compressed bytes are retained once"
	);
	assert_eq!(
		raw_head.payload,
		stored[8].payload.contiguous(0),
		"the relay does not recompress"
	);
	assert_eq!(
		raw_head.created.duration_since(raw_live.created),
		Duration::from_millis(20)
	);
	let mut second = head.consume().with_meter(meter);
	for (index, payload) in expected.iter().enumerate() {
		if index != 0 {
			assert_eq!(first.read_frame().await.unwrap().unwrap().payload, *payload);
		}
		assert_eq!(second.read_frame().await.unwrap().unwrap().payload, *payload);
	}
	let inflated: u64 = registry
		.snapshot()
		.traffic()
		.into_iter()
		.map(|(_, _, traffic)| traffic.inflated)
		.sum();
	assert_eq!(
		inflated,
		expected.iter().map(|payload| payload.len() as u64).sum::<u64>()
	);
	for start in 1..9 {
		consumer
			.fetch_range(
				0,
				FetchOptions {
					options: group::Fetch {
						frame_start: start,
						..Default::default()
					},
					end: Some(start + 1),
				},
			)
			.await
			.unwrap();
	}
	assert!(
		requests.poll_requested_fill_group(&kio::Waiter::noop()).is_pending(),
		"compressed tail starts coalesce through the established widening policy"
	);
	assert_eq!(head.handle().content().unwrap().cost().0, 9);
}

/// An evicted streaming reader still owns in-flight storage until it is dropped.
/// A refill must discover those same bytes without changing that reader's abort.
#[kio::test]
#[cfg(feature = "async")]
async fn canonical_owner_follows_an_evicted_streaming_frame_reader() {
	let producer = track_producer("test", Info::timed());
	let mut live = producer.create_empty(group::Info { start: 0 }).unwrap();
	live.start_at(4).unwrap();
	let observing = live.handle();
	let mut reader = live.consume().with_range(4..);
	let mut live = live
		.create_frame(frame::Info {
			size: 1024,
			timestamp: Timestamp::ZERO,
		})
		.unwrap();
	live.write(vec![4; 512]).unwrap();
	let mut streaming = reader.next_frame().await.unwrap().unwrap();
	let first = streaming.read_chunk().await.unwrap().unwrap();
	let original = first.as_ptr() as usize;
	drop(first);
	let mut head = producer
		.state
		.write()
		.ok()
		.unwrap()
		.insert_group_request(0, group::Bounds { start: 3, end: Some(4) }, None)
		.unwrap()
		.expect("a fresh group");
	head.write_frame(Frame::new(head.key_time(), b"three".as_slice()))
		.unwrap();
	head.finish().unwrap();
	let identity = Arc::downgrade(&observing.content().unwrap());
	producer
		.state
		.write()
		.ok()
		.unwrap()
		.uncache(0)
		.unwrap()
		.abort(group::Abort::Evicted);
	drop(live);
	assert!(
		identity.upgrade().is_some(),
		"the streaming frame still owns canonical storage"
	);
	let refill = producer
		.state
		.write()
		.ok()
		.unwrap()
		.insert_group_request(0, group::Bounds { start: 4, end: Some(5) }, None)
		.unwrap()
		.expect("a fresh group");
	assert!(Arc::ptr_eq(
		&identity.upgrade().unwrap(),
		&refill.handle().content().unwrap()
	));
	let mut refill = refill
		.create_frame(frame::Info {
			size: 1024,
			timestamp: Timestamp::ZERO,
		})
		.unwrap();
	refill.write(vec![4; 1024]).unwrap();
	let refill = refill.finish().unwrap();
	let refill = refill.finish().unwrap();
	let complete = refill.consume().with_range(4..).read_frame().await.unwrap().unwrap();
	assert_eq!(
		complete.payload.as_ptr() as usize,
		original,
		"refill reuses the reader-held content"
	);
	assert_eq!(complete.payload.as_ref(), &[4; 1024]);
	assert!(matches!(
		streaming.read_chunk().await,
		Err(Error::Stream(StreamError::Evicted))
	));
}

/// Frame `index` of the groups below: 16 KiB naming its index.
fn numbered(index: u32) -> bytes::Bytes {
	bytes::Bytes::from(index.to_le_bytes().repeat(4096))
}

/// One live group grows through a pool far smaller than it: pool debt sheds its front,
/// memory stays near the pool, a reader that keeps up reads every frame, and a late
/// reader is `Evicted`.
#[test]
#[cfg(feature = "async")]
fn a_live_group_sheds_its_front_under_pressure() {
	const POOL: u64 = 4 * 1024 * 1024;
	let pool = cache::Pool::new(cache::Config::default().with_capacity(POOL));
	let producer = track_producer_pooled("test", pool.clone());
	let mut live = producer.create_empty(group::Info { start: 0 }).unwrap();
	let mut reader = live.consume();
	let mut late = live.consume();
	// 48 MiB, past the 32 MiB tail: pool debt sheds first.
	for index in 0..3_000 {
		live.write_frame(Frame::new(live.key_time(), numbered(index))).unwrap();
		let frame = reader.read_frame().now_or_never().unwrap();
		let frame = frame.unwrap_or_else(|err| panic!("frame {index}: {err}")).unwrap();
		assert_eq!(frame.payload, numbered(index));
		assert!(pool.used() < 2 * POOL, "frame {index}: {} bytes held", pool.used());
	}
	assert!(matches!(
		late.read_frame().now_or_never().unwrap(),
		Err(Error::Stream(StreamError::Evicted))
	));
	assert!(!live.handle().is_aborted(), "shedding never ends the group");
}

/// A join onto a group whose first frame was shed asks for a new group on a track that
/// opts into refresh, rather than reading a group it could only see `Evicted` in.
#[test]
fn a_join_past_a_shed_first_frame_wants_a_new_group() {
	let pool = cache::Pool::new(cache::Config::default().with_capacity(256 * 1024));
	let producer = Producer::new(
		Arc::new(broadcast::Info {
			pool,
			..Default::default()
		}),
		"test",
		Info::default().with_refresh(Refresh::default().with_ratio(1_000_000)),
	);
	let mut live = producer.append_next().unwrap();
	for index in 0..1_000 {
		live.write_frame(Frame::new(crate::Timestamp::unscaled(live.start), numbered(index)))
			.unwrap();
	}
	let _subscriber = producer.subscribe(None);
	assert_eq!(producer.demand().wanted_start(), Some(1));
}

/// A reader that reaches a shed frame of the newest group asks for a new group on a
/// track that opts into refresh.
#[test]
#[cfg(feature = "async")]
fn a_reader_at_a_shed_frame_wants_a_new_group() {
	let pool = cache::Pool::new(cache::Config::default().with_capacity(256 * 1024));
	let producer = Producer::new(
		Arc::new(broadcast::Info {
			pool,
			..Default::default()
		}),
		"test",
		Info::default().with_refresh(Refresh::default().with_ratio(1_000_000)),
	);
	// Joined before the group grew, so the join asks for nothing.
	let _subscriber = producer.subscribe(None);
	let mut live = producer.append_next().unwrap();
	let mut reader = live.consume();
	for index in 0..1_000 {
		live.write_frame(Frame::new(crate::Timestamp::unscaled(live.start), numbered(index)))
			.unwrap();
	}
	assert_eq!(producer.demand().wanted_start(), Some(0), "nothing asked yet");
	assert!(matches!(
		reader.read_frame().now_or_never().unwrap(),
		Err(Error::Stream(StreamError::Evicted))
	));
	assert_eq!(producer.demand().wanted_start(), Some(1), "the reader asked");

	let _joined = producer.subscribe(None);
	assert_eq!(
		producer.demand().wanted_start(),
		Some(1),
		"a join asks for the same group"
	);
}

/// The frame a read takes right now, as its number in [`numbered`].
#[cfg(feature = "async")]
fn read_numbered(reader: &mut group::Consumer) -> Option<u32> {
	let frame = reader.read_frame().now_or_never()?;
	let frame = frame.expect("read failed").expect("the group ended");
	Some(u32::from_le_bytes(frame.payload[..4].try_into().unwrap()))
}

/// A reader partway through a live group the pool evicted with a frame still arriving is
/// owed the rest: it boards a flight from the frame it reached, as after a shed.
#[test]
#[cfg(feature = "async")]
fn a_reader_of_a_group_evicted_while_arriving_boards_a_flight() {
	let producer = track_producer("test", Info::default());
	let requests = producer.requests();
	let mut live = producer.append_next().unwrap();
	let mut reader = live.consume();
	live.write_frame(Frame::new(crate::Timestamp::unscaled(live.start), numbered(0)))
		.unwrap();
	assert_eq!(read_numbered(&mut reader), Some(0));
	let handle = live.handle();
	let payload = numbered(1);
	let mut arriving = live.create_frame(frame_info(&payload)).unwrap();
	arriving.write(payload.slice(..2)).unwrap();
	handle.shed_all();

	assert_eq!(read_numbered(&mut reader), None, "aboard, waiting on the handler");
	assert!(
		reader.poll_finished(&kio::Waiter::noop()).is_pending(),
		"the copy's eviction is not the group's end"
	);
	let fill = match requests.poll_requested_fill(&kio::Waiter::noop()) {
		Poll::Ready(fill) => fill.unwrap().expect("a live track"),
		Poll::Pending => panic!("a flight is asked"),
	};
	assert_eq!(fill.start(), Position { group: 0, frame: 1 });
	let mut flight = fill.accept(0, None).unwrap().expect("a fresh group");
	flight
		.write_frame(Frame::new(crate::Timestamp::unscaled(flight.start), numbered(1)))
		.unwrap();
	assert_eq!(read_numbered(&mut reader), Some(1), "the rest of the group");
	flight.finish().unwrap();
	assert!(
		matches!(reader.poll_finished(&kio::Waiter::noop()), Poll::Ready(Ok(2))),
		"the flight's end"
	);
	drop(arriving);
}

/// A frame taken still arriving, partly read when the pool evicts its copy, reads the
/// rest of its bytes from a flight of the group from that frame.
#[test]
#[cfg(feature = "async")]
fn a_frame_evicted_while_arriving_resumes_on_a_flight() {
	let noop = kio::Waiter::noop();
	let producer = track_producer("test", Info::default());
	let requests = producer.requests();
	let live = producer.append_next().unwrap();
	let mut reader = live.consume();
	let handle = live.handle();
	let payload = numbered(0);
	let mut arriving = live.create_frame(frame_info(&payload)).unwrap();
	arriving.write(payload.slice(..2)).unwrap();
	let Poll::Ready(Ok(Some(mut frame))) = reader.poll_next_frame(&noop) else {
		panic!("the arriving frame");
	};
	assert!(matches!(frame.poll_read_chunk(&noop), Poll::Ready(Ok(Some(chunk))) if chunk == payload[..2]));
	handle.shed_all();

	let (flag, waiter) = Flag::waiter();
	assert!(frame.poll_read_chunk(&waiter).is_pending(), "boarding a flight");
	let fill = match requests.poll_requested_fill(&noop) {
		Poll::Ready(fill) => fill.unwrap().expect("a live track"),
		Poll::Pending => panic!("a flight is asked"),
	};
	assert_eq!(fill.start(), Position { group: 0, frame: 0 });
	let flight = fill.accept(0, None).unwrap().expect("a fresh group");
	let demand = flight.handle();
	let mut flying = flight.create_frame(frame_info(&payload)).unwrap();
	flying.write(payload.slice(..8)).unwrap();
	assert!(flag.take(), "the flight woke the read");
	let mut rest = Vec::new();
	let mut read = |frame: &mut crate::frame::Consumer| loop {
		match frame.poll_read_chunk(&noop) {
			Poll::Ready(Ok(Some(chunk))) => rest.extend_from_slice(&chunk),
			Poll::Ready(Ok(None)) => return true,
			Poll::Pending => return false,
			other => panic!("the rest of the frame: {:?}", other.map(|res| res.map(|_| ()))),
		}
	};
	assert!(!read(&mut frame), "the flight's frame is still arriving");
	// The handler serves a flight its readers took for as long as its group is read.
	assert!(
		demand.poll_unwanted(&noop).is_pending(),
		"the frame being read keeps its flight wanted"
	);
	flying.write(payload.slice(8..)).unwrap();
	assert!(read(&mut frame), "the rest of the frame");
	assert_eq!(rest, payload[2..], "past the bytes already read");
	drop(arriving);
}

/// A caller that only awaits the end of a group the pool evicted mid-frame boards the
/// flight for the rest itself, so the flight wakes it and the group ends when the flight
/// does.
#[test]
#[cfg(feature = "async")]
fn the_end_of_a_group_evicted_while_arriving_waits_on_its_flight() {
	let producer = track_producer("test", Info::default());
	let requests = producer.requests();
	let mut live = producer.append_next().unwrap();
	let mut reader = live.consume();
	live.write_frame(Frame::new(crate::Timestamp::unscaled(live.start), numbered(0)))
		.unwrap();
	assert_eq!(read_numbered(&mut reader), Some(0));
	let handle = live.handle();
	let payload = numbered(1);
	let mut arriving = live.create_frame(frame_info(&payload)).unwrap();
	arriving.write(payload.slice(..2)).unwrap();
	handle.shed_all();

	let (flag, waiter) = Flag::waiter();
	assert!(
		reader.poll_finished(&waiter).is_pending(),
		"the copy's eviction is not the group's end"
	);
	let fill = match requests.poll_requested_fill(&kio::Waiter::noop()) {
		Poll::Ready(fill) => fill.unwrap().expect("a live track"),
		Poll::Pending => panic!("the end asks a flight"),
	};
	assert_eq!(fill.start(), Position { group: 0, frame: 1 });
	let mut flight = fill.accept(0, None).unwrap().expect("a fresh group");
	assert!(flag.take(), "the accepted flight woke the end");
	assert!(reader.poll_finished(&waiter).is_pending(), "the flight is open");
	flight
		.write_frame(Frame::new(crate::Timestamp::unscaled(flight.start), numbered(1)))
		.unwrap();
	flight.finish().unwrap();
	assert!(flag.take(), "the flight's finish woke the end");
	// The cursor's own index, as for any finished group, and the frame it has yet to
	// read comes from the flight.
	assert!(
		matches!(reader.poll_finished(&waiter), Poll::Ready(Ok(1))),
		"the flight's end"
	);
	assert_eq!(read_numbered(&mut reader), Some(1), "read from the flight");
	drop(arriving);
}

/// A reader of a compressed group that fell off, awaiting only its end, boards a flight
/// from frame 0 to rebuild the decoder, and the end it reports is its own frame, not the
/// flight's frame 0.
#[test]
#[cfg(feature = "async")]
fn the_end_of_a_compressed_group_on_its_flight_stays_where_the_reader_is() {
	let producer = track_producer("test", Info::default().with_compression(Compression::Deflate));
	let requests = producer.requests();
	let mut live = producer.append_next().unwrap();
	let mut reader = live.consume();
	let mut behind = live.consume();
	for index in 0..3_000 {
		live.write_frame(Frame::new(crate::Timestamp::unscaled(live.start), numbered(index)))
			.unwrap();
		assert_eq!(read_numbered(&mut reader), Some(index));
		if index < 10 {
			assert_eq!(read_numbered(&mut behind), Some(index));
		}
	}

	// The live copy shed frame 10, which the decoder is past.
	let waiter = kio::Waiter::noop();
	assert!(behind.poll_finished(&waiter).is_pending(), "boarding a flight");
	let fill = asked(&requests).expect("the end asks a flight");
	assert_eq!(fill.start(), Position { group: 0, frame: 0 }, "from frame 0");
	let mut flight = fill.accept(0, None).unwrap().expect("a fresh group");
	for index in 0..12 {
		flight
			.write_frame(Frame::new(crate::Timestamp::unscaled(flight.start), numbered(index)))
			.unwrap();
	}
	flight.finish().unwrap();
	assert!(
		matches!(behind.poll_finished(&waiter), Poll::Ready(Ok(10))),
		"the reader's own frame"
	);
	assert_eq!(read_numbered(&mut behind), Some(10), "read from the flight");
}

/// A group the pool evicted while it arrived, whose flight the handler refuses as too
/// old, ends `Old`: the frames are gone because the group is stale, which a reader skips
/// as within its budget, not because the cache lost them.
#[test]
#[cfg(feature = "async")]
fn a_flight_refused_as_stale_ends_the_group_old() {
	let producer = track_producer("test", Info::default());
	let requests = producer.requests();
	let mut live = producer.append_next().unwrap();
	let mut reader = live.consume();
	live.write_frame(Frame::new(crate::Timestamp::unscaled(live.start), numbered(0)))
		.unwrap();
	assert_eq!(read_numbered(&mut reader), Some(0));
	let handle = live.handle();
	let payload = numbered(1);
	let mut arriving = live.create_frame(frame_info(&payload)).unwrap();
	arriving.write(payload.slice(..2)).unwrap();
	handle.shed_all();

	let (flag, waiter) = Flag::waiter();
	assert!(reader.poll_finished(&waiter).is_pending(), "boarding a flight");
	let fill = match requests.poll_requested_fill(&kio::Waiter::noop()) {
		Poll::Ready(fill) => fill.unwrap().expect("a live track"),
		Poll::Pending => panic!("the end asks a flight"),
	};
	// As a session reads the refusal off the wire.
	fill.refuse_groups(0..1, Error::Stream(StreamError::Old));
	assert!(flag.take(), "the refusal woke the end");
	assert!(
		matches!(
			reader.poll_finished(&waiter),
			Poll::Ready(Err(Error::Stream(StreamError::Old)))
		),
		"stale, not evicted"
	);
	drop(arriving);
}

/// A read or end waiting on the flight for a group evicted mid-frame gives up once the
/// reader's budget does: the evicted copy has no frame left for the budget to judge.
#[test]
#[cfg(feature = "async")]
fn a_wait_on_a_flight_ends_on_the_budget() {
	for end_only in [false, true] {
		let noop = kio::Waiter::noop();
		let mut producer = track_producer("test", Info::timed());
		let requests = producer.requests();
		let mut subscriber = producer.subscribe(None);
		let mut live = producer.append_next().unwrap();
		live.write_frame(Frame::new(live.key_time(), numbered(0))).unwrap();
		let mut reader = subscriber
			.recv_group()
			.now_or_never()
			.unwrap()
			.unwrap()
			.expect("group 0");
		assert_eq!(read_numbered(&mut reader), Some(0));
		let handle = live.handle();
		let payload = numbered(1);
		let info = frame::Info {
			size: payload.len() as u64,
			timestamp: live.key_time(),
		};
		let mut arriving = live.create_frame(info).unwrap();
		arriving.write(payload.slice(..2)).unwrap();
		handle.shed_all();

		let poll = |reader: &mut group::Consumer| match end_only {
			true => reader.poll_finished(&noop).map(|res| res.map(drop)),
			false => reader.poll_next_frame(&noop).map(|res| res.map(drop)),
		};
		assert!(poll(&mut reader).is_pending(), "boarding a flight");
		let _fill = asked(&requests).expect("a flight is asked");
		append_at(&mut producer, 1000);
		assert!(
			matches!(poll(&mut reader), Poll::Ready(Err(Error::Stream(StreamError::Old)))),
			"end only: {end_only}"
		);
		drop(arriving);
	}
}

/// A frame of a sparse copy, taken still arriving, ends with its copy's eviction: a
/// flight asks from the frame's ordinal, which names another Object on that copy.
#[test]
#[cfg(feature = "async")]
fn a_sparse_frame_evicted_while_arriving_asks_no_flight() {
	let noop = kio::Waiter::noop();
	let producer = track_producer("test", Info::default());
	let requests = producer.requests();
	let live = producer.append_next().unwrap();
	live.set_wire(group::Wire {
		sparse: true,
		first_object: true,
		first_id: 0,
		extensions: false,
		has_end: false,
		hole: None,
		last: None,
	})
	.unwrap();
	let mut reader = live.consume();
	let handle = live.handle();
	let payload = numbered(0);
	let mut arriving = live.create_frame(frame_info(&payload)).unwrap();
	arriving.write(payload.slice(..2)).unwrap();
	let Poll::Ready(Ok(Some(mut frame))) = reader.poll_next_frame(&noop) else {
		panic!("the arriving frame");
	};
	assert!(matches!(frame.poll_read_chunk(&noop), Poll::Ready(Ok(Some(_)))));
	handle.shed_all();

	assert!(matches!(
		frame.poll_read_chunk(&noop),
		Poll::Ready(Err(Error::Stream(StreamError::Evicted)))
	));
	assert!(asked(&requests).is_none(), "no flight is asked");
	drop(arriving);
}

/// Only the pool's eviction boards a flight, not an abort that merely carries its error.
#[test]
#[cfg(feature = "async")]
fn an_abort_with_the_eviction_error_asks_no_flight() {
	let producer = track_producer("test", Info::default());
	let requests = producer.requests();
	let mut live = producer.append_next().unwrap();
	let mut reader = live.consume();
	live.write_frame(Frame::new(crate::Timestamp::unscaled(live.start), numbered(0)))
		.unwrap();
	assert_eq!(read_numbered(&mut reader), Some(0));
	live.handle().abort(Error::Stream(StreamError::Evicted)).unwrap();

	assert!(matches!(
		reader.poll_finished(&kio::Waiter::noop()),
		Poll::Ready(Err(Error::Stream(StreamError::Evicted)))
	));
	assert!(asked(&requests).is_none(), "no flight is asked");
}

/// A late joiner of a live group that shed its front boards a flight from frame 0,
/// served by the track's handler, reads it as the handler writes it, and hands over to
/// the live copy once that copy holds its frame within reach of the live reader. The
/// flight is then unwanted, so its handler stops.
#[test]
#[cfg(feature = "async")]
fn a_late_joiner_rides_a_flight_and_hands_over() {
	let producer = track_producer("test", Info::default());
	let requests = producer.requests();
	let mut live = producer.append_next().unwrap();
	let mut reader = live.consume();
	let mut late = live.consume();
	// 48 MiB, half again the live tail.
	const FRAMES: u32 = 3_000;
	for index in 0..FRAMES {
		live.write_frame(Frame::new(crate::Timestamp::unscaled(live.start), numbered(index)))
			.unwrap();
		assert_eq!(read_numbered(&mut reader), Some(index));
	}

	// Frame 0 was shed: the late reader asks the handler for a flight from it.
	assert_eq!(read_numbered(&mut late), None);
	let fill = match requests.poll_requested_fill(&kio::Waiter::noop()) {
		Poll::Ready(fill) => fill.unwrap().expect("a live track"),
		Poll::Pending => panic!("a flight is asked"),
	};
	assert_eq!(fill.start(), Position { group: 0, frame: 0 });
	let mut flight = fill.accept(0, None).unwrap().expect("a fresh group");
	assert_eq!(read_numbered(&mut late), None, "aboard, waiting on the handler");
	let unwanted = |flight: &group::Producer| flight.handle().poll_unwanted(&kio::Waiter::noop()).is_ready();
	assert!(!unwanted(&flight), "ridden");

	// The handler writes as the rider reads, until the rider leaves for the live copy.
	let mut index = 0;
	while !unwanted(&flight) {
		flight
			.write_frame(Frame::new(crate::Timestamp::unscaled(flight.start), numbered(index)))
			.unwrap();
		assert_eq!(read_numbered(&mut late), Some(index));
		index += 1;
		assert!(index < FRAMES, "handed over before the flight caught up");
	}
	// The live writer runs its whole window ahead of the live reader at once: the
	// rider, as far behind that reader as it was admitted, keeps its frame.
	let mut written = FRAMES;
	while live
		.poll_ready(&kio::Waiter::noop(), &frame_info(&numbered(0)))
		.is_ready()
	{
		live.write_frame(Frame::new(crate::Timestamp::unscaled(live.start), numbered(written)))
			.unwrap();
		written += 1;
	}
	assert!(written > FRAMES + 900, "a whole window: {written}");
	while index < written {
		assert_eq!(
			read_numbered(&mut late),
			Some(index),
			"frame {index} from the live copy"
		);
		index += 1;
	}
	assert_eq!(read_numbered(&mut late), None, "at the live edge");
}

/// A plain reader of a compressed group that fell off boards a flight from frame 0,
/// since every later frame builds on the ones before it, and skips the frames before its
/// own as the handler writes them. It then hands over to the live copy.
#[test]
#[cfg(feature = "async")]
fn a_compressed_flight_starts_at_frame_0_and_its_rider_skips_ahead() {
	let producer = track_producer("test", Info::default().with_compression(Compression::Deflate));
	let requests = producer.requests();
	let mut live = producer.append_next().unwrap();
	let mut reader = live.consume();
	let mut behind = live.consume();
	const FRAMES: u32 = 3_000;
	for index in 0..FRAMES {
		live.write_frame(Frame::new(crate::Timestamp::unscaled(live.start), numbered(index)))
			.unwrap();
		assert_eq!(read_numbered(&mut reader), Some(index));
		if index < 10 {
			assert_eq!(read_numbered(&mut behind), Some(index));
		}
	}

	// The live reader's inflated copy shed frame 10, which the decoder is past.
	assert_eq!(read_numbered(&mut behind), None);
	let fill = asked(&requests).expect("a flight");
	assert_eq!(fill.start(), Position { group: 0, frame: 0 }, "from frame 0");
	let mut flight = fill.accept(0, None).unwrap().expect("a fresh group");
	let unwanted = |flight: &group::Producer| flight.handle().poll_unwanted(&kio::Waiter::noop()).is_ready();
	for index in 0..10 {
		flight
			.write_frame(Frame::new(crate::Timestamp::unscaled(flight.start), numbered(index)))
			.unwrap();
		assert_eq!(read_numbered(&mut behind), None, "frame {index} is skipped");
	}
	let mut index = 10;
	while !unwanted(&flight) {
		flight
			.write_frame(Frame::new(crate::Timestamp::unscaled(flight.start), numbered(index)))
			.unwrap();
		assert_eq!(read_numbered(&mut behind), Some(index));
		index += 1;
		assert!(index < FRAMES, "handed over before the flight caught up");
	}
	while index < FRAMES {
		assert_eq!(
			read_numbered(&mut behind),
			Some(index),
			"frame {index} from the live copy"
		);
		index += 1;
	}
	assert_eq!(read_numbered(&mut behind), None, "at the live edge");
}

/// The size of `payload` as a frame, for [`group::Producer::poll_ready`], which weighs
/// nothing else.
#[cfg(feature = "async")]
fn frame_info(payload: &bytes::Bytes) -> frame::Info {
	frame::Info {
		size: payload.len() as u64,
		timestamp: Timestamp::unscaled(0),
	}
}

/// A live group of `frames` numbered frames past its tail, read along by a live reader,
/// on a track with a handler.
#[cfg(feature = "async")]
fn shed_live_group(frames: u32) -> (Producer, Requests, group::Producer, group::Consumer) {
	let producer = track_producer("test", Info::default());
	let requests = producer.requests();
	let mut live = producer.append_next().unwrap();
	let mut reader = live.consume();
	for index in 0..frames {
		live.write_frame(Frame::new(crate::Timestamp::unscaled(live.start), numbered(index)))
			.unwrap();
		assert_eq!(read_numbered(&mut reader), Some(index));
	}
	(producer, requests, live, reader)
}

/// The next fill asked of `requests`, if any.
#[cfg(feature = "async")]
fn asked(requests: &Requests) -> Option<FillGroups> {
	match requests.poll_requested_fill(&kio::Waiter::noop()) {
		Poll::Ready(fill) => Some(fill.unwrap().expect("a live track")),
		Poll::Pending => None,
	}
}

/// Joiners at the same shed frame share one flight; one joining later boards it while
/// its frame is within reach of the flight's fastest rider, and asks a flight of its
/// own once it is not.
#[test]
#[cfg(feature = "async")]
fn joiners_within_reach_share_one_flight() {
	let (_producer, requests, live, _reader) = shed_live_group(3_000);
	let (mut first, mut second) = (live.consume(), live.consume());
	assert_eq!(read_numbered(&mut first), None);
	assert_eq!(read_numbered(&mut second), None);
	let fill = asked(&requests).expect("a flight");
	assert!(asked(&requests).is_none(), "the second joiner shares it");
	let mut flight = fill.accept(0, None).unwrap().expect("a fresh group");
	// 8 MiB in, half the reach.
	for index in 0..500 {
		flight
			.write_frame(Frame::new(crate::Timestamp::unscaled(flight.start), numbered(index)))
			.unwrap();
		assert_eq!(read_numbered(&mut first), Some(index));
	}
	let mut near = live.consume();
	assert_eq!(read_numbered(&mut near), Some(0), "boards the flight at once");
	assert_eq!(read_numbered(&mut second), Some(0));
	assert!(asked(&requests).is_none(), "one upstream fill");
	// 17 MiB in, past the reach.
	for index in 500..1_100 {
		flight
			.write_frame(Frame::new(crate::Timestamp::unscaled(flight.start), numbered(index)))
			.unwrap();
		assert_eq!(read_numbered(&mut first), Some(index));
	}
	let mut far = live.consume();
	assert_eq!(read_numbered(&mut far), None, "too far behind the flight's rider");
	let own = asked(&requests).expect("a flight of its own");
	assert_eq!(own.start(), Position { group: 0, frame: 0 });
}

/// A flight sheds its front under pool debt like the copy it replays, so a pool far
/// smaller than one tail holds a live group and its flight near the pool.
#[test]
#[cfg(feature = "async")]
fn pool_debt_sheds_a_flight() {
	const POOL: u64 = 4 * 1024 * 1024;
	// A read held open elsewhere in the process stalls the log's deferred frees, which
	// must not stall what the pool counts as freed.
	let _read = crossbeam_epoch::pin();
	let pool = cache::Pool::new(cache::Config::default().with_capacity(POOL));
	let producer = Producer::new(
		Arc::new(broadcast::Info {
			pool: pool.clone(),
			..Default::default()
		}),
		"test",
		Info::default(),
	);
	let requests = producer.requests();
	let mut live = producer.append_next().unwrap();
	let mut late = live.consume();
	for index in 0..1_000 {
		live.write_frame(Frame::new(crate::Timestamp::unscaled(live.start), numbered(index)))
			.unwrap();
	}
	assert_eq!(read_numbered(&mut late), None);
	let mut flight = asked(&requests)
		.expect("a flight")
		.accept(0, None)
		.unwrap()
		.expect("a fresh group");
	assert_eq!(read_numbered(&mut late), None);
	for index in 0..1_000 {
		flight
			.write_frame(Frame::new(crate::Timestamp::unscaled(flight.start), numbered(index)))
			.unwrap();
		assert_eq!(read_numbered(&mut late), Some(index));
		assert!(pool.used() < 2 * POOL, "frame {index}: {} bytes held", pool.used());
	}
}

/// A reader waiting on the flight it asked for still goes stale: its budget gives up on
/// the group once a newer one supersedes it, though the handler never answered.
#[test]
#[cfg(feature = "async")]
fn a_reader_boarding_a_flight_goes_stale() {
	let producer = track_producer("test", Info::timed());
	let requests = producer.requests();
	let mut sub = producer.subscribe(None);
	let mut live = producer.append_next().unwrap();
	for index in 0..3_000u32 {
		let at = Timestamp::from_millis(index.into()).unwrap();
		live.write_frame(Frame::new(at, numbered(index))).unwrap();
	}
	let mut late = sub.recv_group().now_or_never().unwrap().unwrap().expect("group 0");
	assert!(late.read_frame().now_or_never().is_none(), "boarding");
	let _flight = asked(&requests).expect("a flight, never answered");
	let mut newer = producer.append_next().unwrap();
	newer
		.write_frame(Frame::new(Timestamp::from_millis(100_000).unwrap(), numbered(0)))
		.unwrap();
	assert!(matches!(
		late.read_frame().now_or_never(),
		Some(Err(Error::Stream(StreamError::Old)))
	));
}

/// A flight asks upstream with its rider's priority, a subscriber's or a fetch's, as any
/// other fill does, so a late joiner's replay is not ranked below live
/// traffic. It asks oldest first whatever the rider's order, since it holds one group.
#[test]
#[cfg(feature = "async")]
fn a_flight_asks_with_its_riders_priority() {
	let budget = Duration::from_secs(10);
	let producer = track_producer("test", Info::default());
	let requests = producer.requests();
	let mut sub = producer.subscribe(
		Subscription::default()
			.prioritized(5)
			.with_max(budget)
			.ordered(Order::Descending),
	);
	let mut live = producer.append_next().unwrap();
	for index in 0..3_000u32 {
		live.write_frame(Frame::new(crate::Timestamp::unscaled(live.start), numbered(index)))
			.unwrap();
	}
	let mut late = sub.recv_group().now_or_never().unwrap().unwrap().expect("group 0");
	assert_eq!(read_numbered(&mut late), None, "boarding");
	let fill = asked(&requests).expect("a flight");
	assert_eq!(fill.start(), Position { group: 0, frame: 0 });
	assert_eq!(fill.priority(), 5);
	assert_eq!(fill.order(), Order::Ascending);
	drop(late);
	drop(fill);

	let fetch = group::Fetch::default().with_priority(-3);
	let mut fetched = producer
		.consume()
		.fetch_group(0, fetch)
		.now_or_never()
		.expect("cached")
		.expect("group 0");
	assert_eq!(read_numbered(&mut fetched), None, "boarding");
	let fill = asked(&requests).expect("a flight");
	assert_eq!(fill.priority(), -3);
}

/// Pool debt sheds a flight even once the cached copy of its group was evicted whole.
#[test]
#[cfg(feature = "async")]
fn pool_debt_sheds_a_flight_without_its_cached_group() {
	const POOL: u64 = 4 * 1024 * 1024;
	// A read held open elsewhere in the process stalls the log's deferred frees, which
	// must not stall what the pool counts as freed.
	let _read = crossbeam_epoch::pin();
	let pool = cache::Pool::new(cache::Config::default().with_capacity(POOL));
	let producer = Producer::new(
		Arc::new(broadcast::Info {
			pool: pool.clone(),
			..Default::default()
		}),
		"test",
		Info::default(),
	);
	let requests = producer.requests();
	let mut old = producer.append_next().unwrap();
	let mut late = old.consume();
	for index in 0..1_000 {
		old.write_frame(Frame::new(crate::Timestamp::unscaled(old.start), numbered(index)))
			.unwrap();
	}
	assert_eq!(read_numbered(&mut late), None);
	let mut flight = asked(&requests)
		.expect("a flight")
		.accept(0, None)
		.unwrap()
		.expect("a fresh group");
	assert_eq!(read_numbered(&mut late), None);
	// A newer group leaves group 0 cold, and its cached copy goes whole.
	let mut newer = producer.append_next().unwrap();
	for index in 0..1_000 {
		newer
			.write_frame(Frame::new(crate::Timestamp::unscaled(newer.start), numbered(index)))
			.unwrap();
	}
	assert!(!producer.state.read().lookup.contains_key(&0), "group 0 evicted");
	for index in 0..1_000 {
		flight
			.write_frame(Frame::new(crate::Timestamp::unscaled(flight.start), numbered(index)))
			.unwrap();
		assert!(pool.used() < 2 * POOL, "frame {index}: {} bytes held", pool.used());
	}
	// Ending every copy frees what they held, though the read still holds their slots.
	flight.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
	drop((late, old, newer));
	assert_eq!(pool.used(), 0);
}

/// A handler that refuses a flight leaves the reader where a track without one does: a
/// track that opts into refresh asks for a new group, and the read is `Evicted`.
#[test]
#[cfg(feature = "async")]
fn a_refused_flight_falls_back_to_refresh() {
	let producer = track_producer(
		"test",
		Info::default().with_refresh(Refresh::default().with_ratio(1_000_000)),
	);
	let requests = producer.requests();
	// Joined before the group grew, so the join asks for nothing.
	let _subscriber = producer.subscribe(None);
	let mut live = producer.append_next().unwrap();
	let mut late = live.consume();
	for index in 0..3_000 {
		live.write_frame(Frame::new(crate::Timestamp::unscaled(live.start), numbered(index)))
			.unwrap();
	}
	assert_eq!(read_numbered(&mut late), None, "asks a flight");
	assert_eq!(producer.demand().wanted_start(), Some(0), "nothing refreshed yet");
	asked(&requests)
		.expect("a flight")
		.refuse_groups(0..1, Error::Stream(StreamError::NotFound));
	assert!(matches!(
		late.read_frame().now_or_never().unwrap(),
		Err(Error::Stream(StreamError::Evicted))
	));
	assert_eq!(
		producer.demand().wanted_start(),
		Some(1),
		"the reader asked for a new group"
	);
}

/// A rider that falls off its flight's tail never holds the flight's writer back, and
/// boards a flight of its own from the frame it fell off at.
#[test]
#[cfg(feature = "async")]
fn a_slow_rider_falls_off_and_flies_on_its_own() {
	let (_producer, requests, live, _reader) = shed_live_group(3_000);
	let (mut fast, mut slow) = (live.consume(), live.consume());
	assert_eq!(read_numbered(&mut fast), None);
	assert_eq!(read_numbered(&mut slow), None);
	let mut flight = asked(&requests)
		.unwrap()
		.accept(0, None)
		.unwrap()
		.expect("a fresh group");
	assert_eq!(read_numbered(&mut fast), None);
	assert_eq!(read_numbered(&mut slow), None);
	assert_eq!(read_numbered(&mut slow), None);
	for index in 0..2_500 {
		let payload = numbered(index);
		assert!(
			flight
				.poll_ready(&kio::Waiter::noop(), &frame_info(&payload))
				.is_ready(),
			"frame {index}: paced by the fast rider only"
		);
		flight
			.write_frame(Frame::new(crate::Timestamp::unscaled(flight.start), payload))
			.unwrap();
		assert_eq!(read_numbered(&mut fast), Some(index));
	}
	assert_eq!(read_numbered(&mut slow), None, "fell off");
	let own = asked(&requests).expect("a flight of its own");
	assert_eq!(own.start(), Position { group: 0, frame: 0 });
}

/// What a read returns right now: `Some(Some(key))` for a group, `Some(None)` for
/// its end, `None` while it parks.
fn read_now(subscriber: &mut Subscriber, ordered: bool) -> Option<Option<u64>> {
	match subscriber.poll_group(ordered, &kio::Waiter::noop()) {
		Poll::Ready(res) => Some(res.expect("would have errored").map(|group| group.start)),
		Poll::Pending => None,
	}
}

/// Exhaustion stays observable through repeated reads and unchanged or narrower ranges;
/// widening reopens the cursor without replaying groups already handed out.
fn bounded_read_reopens(track: &Consumer, source: &mut Producer) {
	for ordered in [false, true] {
		for parks in [false, true] {
			let subscription = replay()
				.with_ranges([Range::groups(1..2), Range::groups(3..4)])
				.ordered(Order::Ascending);
			let mut subscribing = track.subscribe(subscription.clone());
			let Poll::Ready(Ok(mut reader)) = kio::Task::poll(&mut *subscribing, &kio::Waiter::noop()) else {
				panic!("the track info is available");
			};
			if parks {
				reader = reader.parked();
			}
			let end = if parks { None } else { Some(None) };
			assert_eq!(read_now(&mut reader, ordered), Some(Some(1)));
			assert_eq!(read_now(&mut reader, ordered), Some(Some(3)));
			for _ in 0..3 {
				assert_eq!(read_now(&mut reader, ordered), end, "ordered={ordered}, parks={parks}");
			}
			source.set_idle();
			for _ in 0..2 {
				assert_eq!(read_now(&mut reader, ordered), end, "the source is idle");
			}
			source.set_live(Some(Position::group(5)), Some(false), None).unwrap();
			reader.update(subscription.clone()).unwrap();
			assert_eq!(read_now(&mut reader, ordered), end);
			reader.update(subscription.clone().with_range(3..4)).unwrap();
			assert_eq!(read_now(&mut reader, ordered), end);

			reader.update(subscription.clone().with_range(0..6)).unwrap();
			let newly_covered = if ordered { &[4, 5][..] } else { &[0, 2, 4, 5][..] };
			for key in newly_covered {
				assert_eq!(read_now(&mut reader, ordered), Some(Some(*key)));
			}
			for _ in 0..3 {
				assert_eq!(read_now(&mut reader, ordered), end);
			}
			reader.update(subscription.with_range(0..)).unwrap();
			assert_eq!(
				read_now(&mut reader, ordered),
				None,
				"the open range still owes new groups"
			);
		}
	}
}

#[test]
fn a_bounded_read_stays_ended_until_widened() {
	let mut producer = track_producer("test", Info::timed());
	for key in 0..6 {
		write_group(&producer, key);
	}
	bounded_read_reopens(&producer.consume(), &mut producer);
}

#[test]
fn a_routed_bounded_read_stays_ended_until_widened() {
	let routes = super::super::resume::Producer::new();
	let logical = Request::new(Arc::new(broadcast::Info::default()), "test")
		.routes(routes.consume())
		.accept(Info::timed());
	let mut producer = track_producer("test", Info::timed());
	for key in 0..6 {
		write_group(&producer, key);
	}
	routes.serve(producer.consume());
	bounded_read_reopens(&logical.consume(), &mut producer);
}

/// An open range, or a bounded one still owed a group, parks; a local cap alone bounds
/// nothing, since its reader may raise it again.
#[test]
fn a_read_with_more_to_come_parks() {
	let producer = track_producer("test", Info::timed());
	producer.create_empty(0u64.into()).unwrap().finish().unwrap();

	let mut open = producer.subscribe(replay().with_range(0..));
	assert_eq!(read_now(&mut open, false), Some(Some(0)));
	assert_eq!(read_now(&mut open, false), None);

	let mut capped = producer.subscribe(replay().with_range(0..)).with_range(..1);
	assert_eq!(read_now(&mut capped, false), Some(Some(0)));
	assert_eq!(read_now(&mut capped, false), None);

	let mut owed = producer.subscribe(replay().with_range(0..2));
	assert_eq!(read_now(&mut owed, false), Some(Some(0)));
	assert_eq!(read_now(&mut owed, false), None, "group 1 may still arrive");
	producer.create_empty(1u64.into()).unwrap().finish().unwrap();
	assert_eq!(read_now(&mut owed, false), Some(Some(1)));
	assert_eq!(read_now(&mut owed, false), Some(None));
}

/// A dropped group, or one skipped as stale, accounts for its place in a bounded window
/// as a group handed out does.
#[test]
fn a_bounded_read_ends_past_dropped_and_stale_groups() {
	let producer = track_producer("test", Info::timed());
	let mut dropped = producer.subscribe(replay().with_range(0..2));
	producer.create_empty(0u64.into()).unwrap().finish().unwrap();
	assert_eq!(read_now(&mut dropped, false), Some(Some(0)));
	assert_eq!(read_now(&mut dropped, false), None);
	producer.drop_groups(1..2);
	for _ in 0..3 {
		assert_eq!(read_now(&mut dropped, false), Some(None));
	}

	let producer = track_producer("test", Info::timed());
	// Group 1 runs on past where group 0 could still present.
	for (key, frames) in [(0u64, &[0u64][..]), (1, &[1_000, 1_100])] {
		let mut group = producer.create_empty(key.into()).unwrap();
		for at in frames {
			group
				.write_frame(Frame::new(
					Timestamp::from_millis(*at).unwrap(),
					bytes::Bytes::from_static(b"f"),
				))
				.unwrap();
		}
		group.finish().unwrap();
	}
	let mut stale = producer.subscribe(within(Duration::from_millis(10), 1).ordered(Order::Ascending));
	assert_eq!(read_now(&mut stale, false), Some(Some(1)), "group 0 is stale");
	for _ in 0..3 {
		assert_eq!(read_now(&mut stale, false), Some(None));
	}
}

/// A wire publisher's read parks past its window's end, since its peer would read the
/// end of the subscription as the track's.
#[test]
fn a_parked_bounded_read_waits_past_its_end() {
	let producer = track_producer("test", Info::timed());
	producer.create_empty(0u64.into()).unwrap().finish().unwrap();
	let mut reader = producer.subscribe(replay().with_range(0..1)).parked();
	assert_eq!(read_now(&mut reader, false), Some(Some(0)));
	assert_eq!(read_now(&mut reader, false), None);
}

/// A bounded read waits on the fill its miss asked, and ends once it took the answer.
#[kio::test]
#[cfg(feature = "async")]
async fn a_bounded_read_ends_after_its_fill() {
	let (producer, _pool) = pooled_producer(1 << 40);
	// A received copy, whose missing groups may still arrive.
	producer.received();
	let dynamic = producer.requests();
	producer.create_empty(0u64.into()).unwrap().finish().unwrap();
	producer.create_empty(2u64.into()).unwrap().finish().unwrap();
	let producer = producer.finish().unwrap();
	// From group 0, which a time start names without a lookup, through the hole at 1.
	let mut reader = producer.subscribe(replay().ordered(Order::Ascending).with_range(0..2));
	assert_eq!(read_now(&mut reader, false), Some(Some(0)));
	assert_eq!(read_now(&mut reader, false), None, "the fill is out");
	let fill = dynamic
		.requested_fill_group()
		.now_or_never()
		.expect("the miss asks a fill")
		.unwrap();
	assert_eq!(fill.key(), 1);
	let mut group = fill.accept(Info::timed()).unwrap().expect("a fresh group");
	group
		.write_frame(Frame::new(group.key_time(), bytes::Bytes::from_static(b"filled")))
		.unwrap();
	group.finish().unwrap();
	assert_eq!(read_now(&mut reader, false), Some(Some(1)));
	assert_eq!(read_now(&mut reader, false), Some(None));
}

/// A hole the live feed may still deliver is waited for over the arrival grace before
/// it is asked as a miss. With no budget and no publisher max age nothing bounds that
/// grace, so the wait is [`ledger::GRACE`]: a bounded read of a hole below where a live
/// feed started, with no start declared, ends rather than parking for good.
#[kio::test]
#[cfg(feature = "async")]
async fn a_hole_below_an_undeclared_start_is_asked_after_a_bounded_grace() {
	let (producer, _pool) = pooled_producer(1 << 40);
	producer.received();
	let dynamic = producer.requests();
	producer.create_empty(10u64.into()).unwrap().finish().unwrap();
	let mut reader = producer.subscribe(Subscription::default().with_max(None).with_range(0..1));
	assert_eq!(read_now(&mut reader, false), None, "group 0 may still arrive");
	assert!(dynamic.requested_fill_group().now_or_never().is_none());
	elapse(&producer, ledger::GRACE);
	assert_eq!(read_now(&mut reader, false), None, "the fill is out");
	let fill = dynamic
		.requested_fill_group()
		.now_or_never()
		.expect("the hole is asked once the grace passed")
		.unwrap();
	assert_eq!(fill.key(), 0);
	fill.reject(Error::Stream(StreamError::NotFound));
	assert_eq!(read_now(&mut reader, false), Some(None), "the refusal is final");

	// With no fill handler on a legacy received copy, the hole is given up once the grace passed.
	let (producer, _pool) = pooled_producer(1 << 40);
	producer.received();
	producer.create_empty(10u64.into()).unwrap().finish().unwrap();
	let mut reader = producer.subscribe(Subscription::default().with_max(None).with_range(0..1));
	assert_eq!(read_now(&mut reader, false), None);
	elapse(&producer, ledger::GRACE);
	assert_eq!(read_now(&mut reader, false), Some(None));
}

/// A hole below a declared start is asked at once: on a legacy received copy a refusal is held
/// for [`ledger::GRACE`] while the live feed may still deliver the group late, whereas on a
/// local track the refusal is final at once with no timer.
#[kio::test]
#[cfg(feature = "async")]
async fn a_refusal_below_the_start_is_held_for_a_bounded_grace() {
	for received in [false, true] {
		let (mut producer, _pool) = pooled_producer(1 << 40);
		if received {
			producer.received();
		}
		let dynamic = producer.requests();
		producer.start_at(10).unwrap();
		producer.create_empty(10u64.into()).unwrap().finish().unwrap();
		let mut reader = producer.subscribe(Subscription::default().with_max(None).with_range(0..1));
		assert_eq!(read_now(&mut reader, false), None, "received: {received}");
		let fill = dynamic
			.requested_fill_group()
			.now_or_never()
			.expect("a hole below the start is asked at once")
			.unwrap();
		assert_eq!(fill.key(), 0, "received: {received}");
		fill.reject(Error::Stream(StreamError::NotFound));
		if received {
			assert_eq!(
				read_now(&mut reader, false),
				None,
				"received: {received}: may still arrive"
			);
			elapse(&producer, ledger::GRACE);
		}
		assert_eq!(read_now(&mut reader, false), Some(None), "received: {received}");
	}
}

/// A copy its session holds no subscription for asks a bounded read's holes as misses
/// at once, though it is idle and its feed produced nothing, and the read ends once the
/// fill answered or refused each, since nothing else will deliver them.
#[kio::test]
#[cfg(feature = "async")]
async fn an_unfed_copy_asks_a_bounded_read_s_holes_at_once() {
	let (mut producer, _pool) = pooled_producer(1 << 40);
	let dynamic = producer.requests();
	producer.set_idle();
	let mut reader = producer.subscribe(replay().ordered(Order::Ascending).with_range(0..2));
	assert_eq!(read_now(&mut reader, false), None);
	assert!(
		dynamic.requested_fill().now_or_never().is_none(),
		"an idle copy a feed may still answer asks nothing"
	);

	producer.set_fed(Fed::none());
	assert_eq!(read_now(&mut reader, false), None, "the fill is out");
	let fill = dynamic
		.requested_fill()
		.now_or_never()
		.expect("the holes are asked at once")
		.unwrap()
		.expect("a live track");
	assert_eq!((fill.start(), fill.end()), (Position::group(0), 2));
	let mut group = fill.accept(0, Info::timed()).unwrap().expect("a fresh group");
	group
		.write_frame(Frame::new(group.key_time(), bytes::Bytes::from_static(b"filled")))
		.unwrap();
	group.finish().unwrap();
	fill.refuse_groups(1..2, Error::Stream(StreamError::NotSupported));
	assert_eq!(read_now(&mut reader, false), Some(Some(0)));
	assert_eq!(read_now(&mut reader, false), Some(None), "the refusal is final");
}

#[kio::test]
#[cfg(feature = "async")]
async fn a_one_shot_old_refusal_leaves_other_groups_of_a_fill_owed() {
	let (mut producer, _pool) = pooled_producer(1 << 40);
	let dynamic = producer.requests();
	producer.set_idle();
	producer.set_fed(Fed::none());
	let mut reader = producer.subscribe(replay().ordered(Order::Descending).with_range(0..2));
	assert_eq!(read_now(&mut reader, false), None);
	let fill = dynamic
		.requested_fill()
		.now_or_never()
		.expect("the holes are asked at once")
		.unwrap()
		.expect("a live track");
	assert_eq!(fill.next_run(), Some(0..2));
	assert_eq!(fill.wanted(), Some(1));

	fill.group(1).reject_old(Duration::from_secs(1));

	assert_eq!(fill.wanted(), Some(0));
}

/// A fetch can ask for a group above the newest held once the live feed drops it.
#[kio::test]
#[cfg(feature = "async")]
async fn a_fetch_asks_a_group_its_feed_dropped() {
	for (scoped, pending) in [(false, false), (true, false), (true, true)] {
		let (mut producer, _pool) = pooled_producer(1 << 40);
		producer.received();
		let dynamic = producer.requests();
		let mut group = producer.create_empty(group::Info { start: 0 }).unwrap();
		group
			.write_frame(Frame::new(group.key_time(), bytes::Bytes::from_static(b"0")))
			.unwrap();
		group.finish().unwrap();
		producer.report_largest(Position::group(2), false);
		producer.set_fed(Fed::Groups(std::iter::once(0..3).collect()));
		if pending {
			producer.request_start(None).unwrap();
		}
		let mut fetch = producer.subscribe(Subscription {
			history: true,
			placed: [(0, 1)].into(),
			..Subscription::default().with_ranges([Range {
				start: Start::Time(1),
				end: Some(1),
				..Default::default()
			}])
		});
		assert_eq!(read_now(&mut fetch, false), None, "the feed still brings it");
		assert!(dynamic.requested_fill().now_or_never().is_none());
		if scoped {
			producer.drop_received(1..2, Vec::new());
		} else {
			producer.give_up(1..2, Hole::stale(Duration::from_millis(1)));
		}
		assert_eq!(read_now(&mut fetch, false), None, "the fill is out");
		let fill = dynamic
			.requested_fill()
			.now_or_never()
			.unwrap_or_else(|| panic!("the dropped group is asked: scoped {scoped}, pending {pending}"))
			.unwrap()
			.expect("a live track");
		assert_eq!((fill.start(), fill.end()), (Position::group(1), 2));
	}
}

/// A fetch waiting on a group above the newest held, below the largest the upstream
/// reported, asks for it once the feed stops covering it, though the feed's start stays,
/// even when that start was pending as the feed changed.
#[kio::test]
#[cfg(feature = "async")]
async fn a_fetch_asks_a_group_its_feed_stops_covering() {
	for pending in [false, true] {
		let (mut producer, _pool) = pooled_producer(1 << 40);
		producer.received();
		let dynamic = producer.requests();
		let mut group = producer.create_empty(group::Info { start: 0 }).unwrap();
		group
			.write_frame(Frame::new(group.key_time(), bytes::Bytes::from_static(b"0")))
			.unwrap();
		group.finish().unwrap();
		producer.report_largest(Position::group(2), false);
		producer.set_fed(Fed::Groups(std::iter::once(0..3).collect()));
		let mut fetch = producer.subscribe(Subscription {
			history: true,
			placed: [(0, 1)].into(),
			..Subscription::default().with_ranges([Range {
				start: Start::Time(1),
				end: Some(1),
				..Default::default()
			}])
		});
		assert_eq!(
			read_now(&mut fetch, false),
			None,
			"pending: {pending}: the feed brings it"
		);
		assert!(
			dynamic.requested_fill().now_or_never().is_none(),
			"pending: {pending}: nothing is asked yet"
		);
		if pending {
			producer.request_start(None).unwrap();
		}
		producer.set_fed(Fed::Groups([0..1, 2..3].into_iter().collect()));
		if pending {
			assert_eq!(read_now(&mut fetch, false), None, "the start is pending");
			producer.start_at(None).unwrap();
		}
		assert_eq!(read_now(&mut fetch, false), None, "pending: {pending}: the fill is out");
		let fill = dynamic
			.requested_fill()
			.now_or_never()
			.expect("the uncovered group is asked")
			.unwrap()
			.expect("a live track");
		assert_eq!(
			(fill.start(), fill.end()),
			(Position::group(1), 2),
			"pending: {pending}"
		);
	}
}

/// A fetch on a received copy that reached nothing yet, such as a cold relay's, asks no
/// fill while no subscription feeds it: no group is history there, so the subscription the
/// read asks for delivers it, whether or not that subscription's start is still pending.
/// One a subscription already feeds without that group is asked at once.
#[kio::test]
#[cfg(feature = "async")]
async fn a_fetch_on_a_copy_that_reached_nothing_waits_for_its_subscription() {
	for pending in [false, true] {
		let (mut producer, _pool) = pooled_producer(1 << 40);
		producer.received();
		let dynamic = producer.requests();
		if pending {
			producer.request_start(None).unwrap();
		}
		producer.set_fed(Fed::none());
		let mut fetch = producer.subscribe(Subscription {
			history: true,
			placed: [(0, 0)].into(),
			..Subscription::default().with_ranges([Range {
				start: Start::Time(0),
				end: Some(0),
				..Default::default()
			}])
		});
		assert_eq!(read_now(&mut fetch, false), None, "pending: {pending}");
		assert!(
			dynamic.requested_fill().now_or_never().is_none(),
			"pending: {pending}: nothing is history yet"
		);
		if pending {
			producer.start_at(None).unwrap();
		}
		producer.set_fed(Fed::All);
		let mut group = producer.create_empty(group::Info { start: 0 }).unwrap();
		group
			.write_frame(Frame::new(group.key_time(), bytes::Bytes::from_static(b"0")))
			.unwrap();
		group.finish().unwrap();
		assert_eq!(read_now(&mut fetch, false), Some(Some(0)), "pending: {pending}");
		assert!(
			dynamic.requested_fill().now_or_never().is_none(),
			"pending: {pending}: the subscription delivered it"
		);
	}

	// A subscription that feeds only other groups never delivers it, so it is asked at once.
	let (producer, _pool) = pooled_producer(1 << 40);
	producer.received();
	let dynamic = producer.requests();
	producer.set_fed(Fed::Groups(std::iter::once(5..u64::MAX).collect()));
	let mut fetch = producer.subscribe(Subscription {
		history: true,
		placed: [(0, 0)].into(),
		..Subscription::default().with_ranges([Range {
			start: Start::Time(0),
			end: Some(0),
			..Default::default()
		}])
	});
	assert_eq!(read_now(&mut fetch, false), None, "the fill is out");
	let fill = dynamic
		.requested_fill()
		.now_or_never()
		.expect("the unfed group is asked")
		.unwrap()
		.expect("a live track");
	assert_eq!((fill.start(), fill.end()), (Position::group(0), 1));
}

/// On a copy no subscription feeds, a bounded read takes what the cache holds in its
/// window, idle or not, while an open read still waits for a feed to answer.
#[test]
fn an_unfed_copy_serves_a_bounded_read_from_its_cache() {
	let producer = idle_copy();
	producer.set_fed(Fed::none());
	let mut bounded = producer.subscribe(replay().ordered(Order::Ascending).with_range(1..3));
	assert_eq!(read_now(&mut bounded, false), Some(Some(1)));
	assert_eq!(read_now(&mut bounded, false), Some(Some(2)));
	assert_eq!(read_now(&mut bounded, false), Some(None));

	let mut open = producer.subscribe(replay().with_range(1..));
	assert_eq!(read_now(&mut open, false), None, "the cache is not the live edge");
}

/// A long bounded read that writes a group off as stale between each it hands out
/// remembers a write-off only while its group is cached, since only then can a wider
/// budget offer it again, and still ends.
#[test]
fn a_bounded_read_retires_its_write_offs_as_it_advances() {
	// Small enough that each round evicts the groups before it.
	let (producer, _pool) = pooled_producer(1);
	let mut reader = producer.subscribe(within(Duration::from_millis(10), 15).ordered(Order::Ascending));
	for round in 0..8u64 {
		// Group 2k+1 runs on past where group 2k could still present, so 2k is stale.
		let at = 2_000 * round;
		for (key, frames) in [(2 * round, vec![at]), (2 * round + 1, vec![at + 1_000, at + 1_100])] {
			let mut group = producer.create_empty(key.into()).unwrap();
			for at in frames {
				group
					.write_frame(Frame::new(
						Timestamp::from_millis(at).unwrap(),
						bytes::Bytes::from_static(b"f"),
					))
					.unwrap();
			}
			group.finish().unwrap();
		}
		assert_eq!(read_now(&mut reader, false), Some(Some(2 * round + 1)), "round {round}");
		assert!(
			reader.written_off_runs() <= 1,
			"round {round}: {}",
			reader.written_off_runs()
		);
	}
	assert_eq!(read_now(&mut reader, false), Some(None));
}

/// A read that skipped a group as stale while its window was open, then narrows to a
/// bounded window holding that group, still ends, whether the group is cached or evicted.
#[test]
fn a_read_narrowed_past_a_stale_skip_ends() {
	for evict in [false, true] {
		let (producer, _pool) = pooled_producer(if evict { 1 } else { 1 << 40 });
		let budget = Duration::from_millis(10);
		let mut reader = producer.subscribe(within(budget, None).ordered(Order::Ascending));
		for (key, frames) in [(0u64, &[0u64][..]), (1, &[1_000, 1_100])] {
			let mut group = producer.create_empty(key.into()).unwrap();
			for at in frames {
				group
					.write_frame(Frame::new(
						Timestamp::from_millis(*at).unwrap(),
						bytes::Bytes::from_static(b"f"),
					))
					.unwrap();
			}
			group.finish().unwrap();
		}
		assert_eq!(read_now(&mut reader, false), Some(Some(1)), "evict: {evict}");
		reader.update(within(budget, 1).ordered(Order::Ascending)).unwrap();
		assert_eq!(read_now(&mut reader, false), Some(None), "evict: {evict}");
	}
}

/// A hole below the start that no fill handler can take is held as refused while the feed
/// may still deliver it, and the hold ending wakes the parked reader.
#[kio::test]
#[cfg(feature = "async")]
async fn an_unfillable_hole_below_the_start_wakes_its_reader() {
	let (mut producer, _pool) = pooled_producer(1 << 40);
	producer.received();
	producer.start_at(10).unwrap();
	producer.create_empty(10u64.into()).unwrap().finish().unwrap();
	let mut reader = producer.subscribe(Subscription::default().with_max(None).with_range(0..1));
	let (flag, waiter) = Flag::waiter();
	assert!(reader.poll_group(false, &waiter).is_pending());
	flag.take();
	elapse(&producer, ledger::GRACE);
	assert!(flag.take(), "the hold's end woke the reader");
	assert_eq!(read_now(&mut reader, false), Some(None));
}

/// A proven received copy (lite-07) ends only once its session settles the tail, whatever it
/// holds: only the session knows what its ranges asked, so neither an unasked gap between two
/// disjoint ranges nor every asked group arriving decides it. Settling ends readers cleanly.
#[kio::test]
#[cfg(feature = "async")]
async fn a_proven_copy_ends_once_its_session_settles_its_tail() {
	let (mut producer, _pool) = pooled_producer(1 << 40);
	producer.received();
	producer.proven();
	let mut sub = producer.subscribe(
		Subscription::default()
			.with_ranges([Range::groups(0..2), Range::groups(10..12)])
			.ordered(Order::Ascending),
	);
	producer.start_at(0).unwrap();
	for key in [0u64, 1, 10, 11] {
		producer.create_empty(key.into()).unwrap().finish().unwrap();
	}
	producer.finish_at(Position::group(12)).unwrap();
	for expected in [0, 1, 10, 11] {
		assert_eq!(read_now(&mut sub, false), Some(Some(expected)));
	}
	assert!(!producer.modify().unwrap().is_complete(), "not settled yet");
	producer.finish_shared().unwrap();
	let end = sub
		.poll_recv_group(&kio::Waiter::noop())
		.map(|res| res.map(|opt| opt.map(|group| group.start)));
	assert!(matches!(end, Poll::Ready(Ok(None))), "clean end: {end:?}");
}

/// A lite-07 copy holding a whole burst for a live join still waiting on its upstream,
/// whose publisher declares the end before answering the join, as the draft lets it: each
/// range's SUBSCRIBE_START may come as late as the track's finish. The read is not over at
/// that end, nor placed from the cache, and the answer wakes it. The copy is complete only
/// once its session settles the tail.
#[cfg(feature = "async")]
fn ended_before_answered<R>(
	order: Order,
	open: impl FnOnce(Subscriber) -> R,
	poll: impl Fn(&mut R, &kio::Waiter) -> bool,
) -> R {
	let lag = Some(Duration::from_secs(1));
	let join =
		Subscription::default().with_ranges([Range::from(Start::Live { min: lag, max: None }).with_order(order)]);
	let mut producer = track_producer("test", Info::default().with_max_age(Duration::from_secs(30)));
	producer.received();
	producer.anchored();
	producer.proven();
	producer.answers_joins();
	// The SUBSCRIBE asked from the live edge, so where its feed starts waits on the answer.
	producer.request_start(None).unwrap();
	let mut reader = open(producer.subscribe(join));
	for key in 10..13 {
		let mut group = producer.create_empty(group::Info { start: key }).unwrap();
		group
			.write_frame(Frame::new(Timestamp::unscaled(key), &b"x"[..]))
			.unwrap();
		group.finish().unwrap();
	}
	producer.skip_groups(0..10);
	producer.finish_at(Position::group(13)).unwrap();
	let (woken, waiter) = Flag::waiter();
	assert!(
		poll(&mut reader, &waiter),
		"the end leaves the join waiting on its answer"
	);
	assert!(
		!producer.modify().unwrap().is_complete(),
		"the end alone completes nothing"
	);
	producer.answer_join(lag, None, Some(10), Duration::MAX);
	producer.start_resolved(10).unwrap();
	assert!(woken.take(), "the answer wakes the read");
	assert!(!producer.modify().unwrap().is_complete(), "nor does the answer");
	producer.finish_shared().unwrap();
	reader
}

/// An arrival read whose live join is answered after the end its publisher declared first
/// reads the join's groups before it ends.
#[test]
#[cfg(feature = "async")]
fn an_arrival_read_takes_a_join_answered_after_the_end() {
	let mut reader = ended_before_answered(
		Order::Descending,
		|reader| reader,
		|reader, waiter| reader.poll_recv_group(waiter).is_pending(),
	);
	assert_eq!(drain_groups(&mut reader), [12, 11, 10]);
	assert!(matches!(
		reader.poll_recv_group(&kio::Waiter::noop()),
		Poll::Ready(Ok(None))
	));
}

/// The ordered read of the same order reads the join's groups in key order before it ends.
#[test]
#[cfg(feature = "async")]
fn an_ordered_read_takes_a_join_answered_after_the_end() {
	let mut ordered = ended_before_answered(Order::Ascending, Subscriber::ordered, |ordered, waiter| {
		ordered.poll_next_item(waiter).is_pending()
	});
	assert_eq!(items(&mut ordered), ["group 10", "group 11", "group 12"]);
}

/// A copy whose wire names every start never folds a gap in its arrivals: neither paying
/// pool debt nor reclaiming a drop above it gives the gap up, so the group stays owed. Past
/// the arrivals' run bound it forgets its lowest runs instead, and a group below them is
/// asked for rather than waited on, never read as delivered. A copy whose wire does not
/// name every start folds the gap in each case.
#[test]
#[cfg(feature = "async")]
fn a_proven_copy_never_folds_an_arrival_gap() {
	for proven in [true, false] {
		let mut producer = track_producer("test", Info::default());
		producer.received();
		if proven {
			producer.proven();
		}
		producer.start_at(0).unwrap();
		framed(&producer, 0, 1).finish().unwrap();
		framed(&producer, 2, 1).finish().unwrap();
		framed(&producer, 4, 1).finish().unwrap();
		producer.drop_groups(6..7);
		let mut state = producer.modify().unwrap();
		state.eviction.debt = u64::MAX;
		state.shed_arrivals(u64::MAX);
		assert_eq!(
			!state.production.arrivals.covers(1..2),
			proven,
			"proven={proven}: pool debt"
		);
		state.forget_drops(6..7);
		assert_eq!(
			!state.production.arrivals.covers(5..6),
			proven,
			"proven={proven}: a reclaimed drop"
		);
		assert!(
			state.production.arrivals.covers(6..7),
			"proven={proven}: the drop stays accounted"
		);
	}

	let mut producer = track_producer("test", Info::default());
	producer.received();
	producer.proven();
	producer.start_at(0).unwrap();
	let runs = ledger::MAX_RUNS as u64 + 1;
	for key in 0..runs {
		producer
			.create_empty(group::Info { start: key * 2 })
			.unwrap()
			.finish()
			.unwrap();
	}
	let state = producer.modify().unwrap();
	assert_eq!(state.unproven(), 1, "the lowest run was forgotten");
	assert!(!state.production.arrivals.covers(0..1), "forgotten, never claimed");
	let landable = |groups: ops::Range<u64>| state.find_landable(groups, true, Duration::MAX, |open, _| Some(open));
	assert_eq!(
		landable(0..1),
		None,
		"below what it forgot, asked rather than waited on"
	);
	assert_eq!(landable(1..2), Some(1..2), "still owed");
	assert_eq!(
		state.production.arrivals.folds_at(0, Duration::MAX),
		Some(crate::clock::Instant::ZERO)
	);
	// A hole across the forgotten key gives up only that key; the feed still owes the next.
	let unfed = state.unfed(0..2, state.cache.pool().now_wall(), false);
	let never: Vec<_> = unfed.never.iter().cloned().collect();
	assert_eq!(never, vec![0..1], "the forgotten key is asked");
	let awaited: Vec<_> = unfed.awaited.iter().map(|(groups, _)| groups.clone()).collect();
	assert_eq!(awaited, vec![1..2], "the feed still owes the next");
}

/// A copy whose wire does not name every start waits for a late group by one timer,
/// whichever bounds it: the readers' max delay, the publisher's max age, or a grace when
/// neither does. The tail gives it up then, and so does a reader's read.
#[test]
#[cfg(feature = "async")]
fn a_legacy_copy_gives_a_gap_up_by_one_timer() {
	let age = Duration::from_millis(300);
	let cases = [
		(None, Some(Duration::from_millis(200)), Duration::from_millis(200)),
		(Some(age), None, age),
		(None, None, ledger::GRACE),
	];
	for (max_age, max_delay, grace) in cases {
		let mut producer = track_producer("test", Info::default().with_max_age(max_age));
		producer.received();
		elapse(&producer, Duration::ZERO);
		let mut reader = producer.subscribe(replay().with_max(max_delay));
		producer.start_at(0).unwrap();
		producer.finish_at(Position::group(2)).unwrap();
		framed(&producer, 1, 1).finish().unwrap();
		assert_eq!(read_now(&mut reader, false), Some(Some(1)));
		elapse(&producer, grace - Duration::from_millis(1));
		assert_eq!(
			read_now(&mut reader, false),
			None,
			"{max_age:?} {max_delay:?}: within the grace"
		);
		assert!(!producer.modify().unwrap().is_complete());
		elapse(&producer, Duration::from_millis(1));
		assert!(
			producer.modify().unwrap().is_complete(),
			"{max_age:?} {max_delay:?}: the tail"
		);
		assert_eq!(
			read_now(&mut reader, false),
			Some(None),
			"{max_age:?} {max_delay:?}: the read"
		);
	}
}

/// A copy that goes idle with a group still open drops it, and the next feed sends it again,
/// so a returning reader waits for it whatever end was declared and in whichever order: one
/// the ended feed declared, pending or settled, or one the next feed declares before the
/// group lands again, however long after the last reader left the next one returns. One that
/// never comes leaves an abort, not a clean end without it.
#[test]
#[cfg(feature = "async")]
fn an_idle_copy_waits_for_a_group_it_dropped() {
	#[derive(Clone, Copy, Debug, PartialEq)]
	enum Case {
		EndedPending,
		EndedSettled,
		EndedLater,
		Aborted,
	}
	let cases = [Case::EndedPending, Case::EndedSettled, Case::EndedLater, Case::Aborted];
	for (case, proven) in cases.into_iter().flat_map(|case| [(case, true), (case, false)]) {
		let mut producer = track_producer("test", Info::default());
		producer.received();
		if proven {
			producer.proven();
		}
		elapse(&producer, Duration::ZERO);
		let open = framed(&producer, 0, 1);
		if case != Case::EndedLater {
			producer.finish_at(Position::group(1)).unwrap();
		}
		if case == Case::EndedSettled {
			producer.finish_shared().unwrap();
		}
		// The last reader left before the group's stream finished.
		producer.set_idle();
		drop(open);
		// The next reader returns long after any grace.
		elapse(&producer, Duration::from_secs(60));

		let mut reader = producer.subscribe(Subscription::default());
		let noop = kio::Waiter::noop();
		if case == Case::Aborted {
			producer.abort(Error::Stream(StreamError::Cancel)).unwrap();
			assert!(
				matches!(reader.poll_recv_group(&noop), Poll::Ready(Err(_))),
				"{case:?} proven={proven}: the copy never held the whole track"
			);
			continue;
		}
		let (woken, waiter) = Flag::waiter();
		assert!(reader.poll_recv_group(&waiter).is_pending(), "{case:?} proven={proven}");

		// The next feed answers and may repeat the end before the group lands again.
		producer
			.set_live(Some(Position::group(0)), Some(true), Some(0))
			.unwrap();
		producer.finish_at(Position::group(1)).unwrap();
		assert!(
			reader.poll_recv_group(&waiter).is_pending(),
			"{case:?} proven={proven}: the end alone"
		);
		framed(&producer, 0, 1).finish().unwrap();
		producer.finish_shared().unwrap();
		assert!(woken.take(), "{case:?} proven={proven}: the group wakes the reader");
		let Poll::Ready(Ok(Some(mut group))) = reader.poll_recv_group(&noop) else {
			panic!("{case:?} proven={proven}: group 0 arrives");
		};
		assert_eq!(group.start, 0, "{case:?} proven={proven}");
		assert!(matches!(group.poll_read_frame(&noop), Poll::Ready(Ok(Some(_)))));
		assert!(
			matches!(reader.poll_recv_group(&noop), Poll::Ready(Ok(None))),
			"{case:?} proven={proven}: then the track ends"
		);
	}
}

/// A group an idle copy still owed is not given up while it idles, so a session abort
/// after any grace still reads as an abort: one it dropped below a group that finished,
/// one still in flight when it went idle, and one dropped before a second feed went idle
/// unanswered. The next answer restarts the grace for what is still owed.
#[test]
#[cfg(feature = "async")]
fn an_idle_copy_keeps_what_it_owed_across_an_abort() {
	#[derive(Clone, Copy, Debug)]
	enum Case {
		DroppedBelowArrival,
		InFlight,
		IdledTwice,
	}
	for case in [Case::DroppedBelowArrival, Case::InFlight, Case::IdledTwice] {
		for answered in [false, true] {
			let mut producer = track_producer("test", Info::default());
			producer.received();
			elapse(&producer, Duration::ZERO);
			framed(&producer, 0, 1).finish().unwrap();
			let open = match case {
				Case::DroppedBelowArrival => {
					let open = framed(&producer, 1, 1);
					framed(&producer, 2, 1).finish().unwrap();
					producer.finish_at(Position::group(3)).unwrap();
					Some(open)
				}
				Case::InFlight => {
					producer.finish_at(Position::group(2)).unwrap();
					None
				}
				Case::IdledTwice => {
					let open = framed(&producer, 1, 1);
					producer.finish_at(Position::group(2)).unwrap();
					Some(open)
				}
			};
			producer.set_idle();
			drop(open);
			if let Case::IdledTwice = case {
				elapse(&producer, Duration::from_secs(60));
				producer.set_idle();
			}
			elapse(&producer, Duration::from_secs(60));
			let mut reader = producer.subscribe(Subscription::default());
			if answered {
				producer.set_live(Some(Position::group(2)), None, Some(0)).unwrap();
				elapse(&producer, ledger::GRACE - Duration::from_millis(1));
				assert!(
					!producer.modify().unwrap().is_complete(),
					"{case:?}: a grace from the answer"
				);
			}
			producer.abort(Error::Stream(StreamError::Cancel)).unwrap();
			let noop = kio::Waiter::noop();
			loop {
				match reader.poll_recv_group(&noop) {
					Poll::Ready(Ok(Some(group))) => {
						assert_ne!(group.start, 1, "{case:?}: group 1 never arrived whole")
					}
					Poll::Ready(Ok(None)) => panic!("{case:?}: the copy never held group 1"),
					Poll::Ready(Err(_)) => break,
					Poll::Pending => panic!("{case:?}: an aborted track ends its readers"),
				}
			}
		}
	}
}

/// A finish from the feed after an idle copy's, one that delivered no group, settles the
/// tail: the dropped group is not coming.
#[test]
#[cfg(feature = "async")]
fn an_idle_copy_settles_on_a_finish_with_no_group() {
	for proven in [true, false] {
		let mut producer = track_producer("test", Info::default());
		producer.received();
		if proven {
			producer.proven();
		}
		elapse(&producer, Duration::ZERO);
		let open = framed(&producer, 0, 1);
		producer.finish_at(Position::group(1)).unwrap();
		producer.set_idle();
		drop(open);
		assert!(!producer.modify().unwrap().is_settled(), "proven={proven}: still owed");
		producer.finish_shared().unwrap();
		assert!(
			producer.modify().unwrap().is_complete(),
			"proven={proven}: the tail settled"
		);
	}
}

/// On a local track, a fill handler is asked immediately and its refusal is final at once
/// with zero clock advance. With no handler, a hole stays owed past [`ledger::GRACE`] until
/// created, skipped, ended, or a handler attaches.
#[kio::test]
#[cfg(feature = "async")]
async fn local_track_holes_settle_immediately_with_handler_and_wait_without_timer() {
	let (producer, _pool) = pooled_producer(1 << 40);
	let dynamic = producer.requests();
	producer.create_empty(10u64.into()).unwrap().finish().unwrap();
	let mut reader = producer.subscribe(Subscription::default().with_max(None).with_range(0..1));
	assert_eq!(read_now(&mut reader, false), None, "fill is asked immediately");
	let fill = dynamic
		.requested_fill_group()
		.now_or_never()
		.expect("local fill handler asked with zero timer")
		.unwrap();
	assert_eq!(fill.key(), 0);
	fill.reject(Error::Stream(StreamError::NotFound));
	assert_eq!(
		read_now(&mut reader, false),
		Some(None),
		"local refusal is final immediately"
	);

	// Without a handler, no timer drops the hole; attaching a handler later wakes the reader.
	let (producer, _pool) = pooled_producer(1 << 40);
	producer.create_empty(10u64.into()).unwrap().finish().unwrap();
	let mut reader = producer.subscribe(Subscription::default().with_max(None).with_range(0..1));
	let (flag, waiter) = Flag::waiter();
	assert!(reader.poll_group(false, &waiter).is_pending());
	flag.take();
	elapse(&producer, ledger::GRACE * 10);
	assert!(!flag.take(), "no grace timer fires on a local track");
	assert!(reader.poll_group(false, &waiter).is_pending());

	let dynamic = producer.requests();
	assert!(flag.take(), "attaching a fill handler wakes the parked reader");
	assert_eq!(read_now(&mut reader, false), None);
	let fill = dynamic
		.requested_fill_group()
		.now_or_never()
		.expect("newly attached handler is asked at once")
		.unwrap();
	fill.reject(Error::Stream(StreamError::NotFound));
	assert_eq!(read_now(&mut reader, false), Some(None));
}

/// A local group finished whole via `finish_at(end)` proves `(start + 1)..end` empty while
/// cached and preserves that skip when evicted from the cache.
#[kio::test]
#[cfg(feature = "async")]
async fn local_group_finish_at_skips_its_span_while_cached_and_after_eviction() {
	let (producer, _pool) = pooled_producer(1 << 40);
	producer.starts_at_keys();
	let dynamic = producer.requests();
	let group = producer.create_empty(10u64.into()).unwrap();
	group.finish_at(20).unwrap();

	let mut reader = producer.subscribe(Subscription::default().with_max(None).with_range(10..20));
	assert_eq!(read_now(&mut reader, false), Some(Some(10)));
	assert_eq!(
		read_now(&mut reader, false),
		Some(None),
		"whole span 11..20 is skipped without asking a fill"
	);
	assert!(dynamic.requested_fill().now_or_never().is_none());

	evict(&producer, 10);
	let mut after_evict = producer.subscribe(Subscription::default().with_max(None).with_range(10..20));
	assert_eq!(read_now(&mut after_evict, false), None);
	let fill = dynamic
		.requested_fill()
		.now_or_never()
		.expect("evicted group 10 is asked")
		.unwrap()
		.expect("a live track");
	assert!(!fill.is_time_start());
	assert_eq!(
		fill.start().group..fill.end(),
		10..11,
		"evicting group 10 preserves 11..20 as skipped"
	);
	fill.drop_groups(10..11);
	drop(fill);
	assert_eq!(
		read_now(&mut after_evict, false),
		Some(None),
		"after dropping 10, skipped 11..20 finishes immediately"
	);
	assert!(dynamic.requested_fill().now_or_never().is_none());
}

/// A read naming every group it reads, as a lite-07 peer's fetch, counts once in `fetches`
/// as it is requested, even one its track then refuses, and as a subscription and viewer
/// too once a change makes it live.
#[kio::test]
#[cfg(feature = "async")]
async fn a_fetch_counts_as_requested_and_as_a_viewer_once_live() {
	let registry = stats::Registry::new(stats::Config::new());
	let scope = registry
		.tier(stats::Tier::default())
		.session(stats::SessionInfo::new(crate::Path::from_static("")))
		.egress(crate::Path::from_static("room"));
	// Fetches, subscriptions opened, and viewers opened.
	let counts = || {
		(registry.snapshot().traffic().into_iter())
			.filter(|(_, role, _)| *role == stats::Role::Publisher)
			.fold((0, 0, 0), |(fetches, subscriptions, viewers), (_, _, traffic)| {
				(
					fetches + traffic.fetches,
					subscriptions + traffic.subscriptions_started,
					viewers + traffic.broadcasts_started,
				)
			})
	};
	let fetch = || Subscription {
		history: true,
		placed: [(0, 0)].into(),
		..Subscription::default().with_ranges([Range {
			start: Start::Time(0),
			end: Some(0),
			..Default::default()
		}])
	};

	let request = Request::new(Arc::new(broadcast::Info::default()), "missing");
	let refused = request.consume().with_stats(scope.clone()).subscribe(fetch());
	request.reject(Error::Stream(StreamError::NotFound));
	assert!(refused.await.is_err());
	assert_eq!(counts(), (1, 0, 0), "a refused fetch still counts");

	let producer = track_producer("test", Info::timed());
	producer
		.append_group(Frame::new(Timestamp::ZERO, b"0".as_ref()))
		.unwrap()
		.finish()
		.unwrap();
	let mut subscriber = producer.consume().with_stats(scope).subscribe(fetch()).await.unwrap();
	assert_eq!(counts(), (2, 0, 0));
	subscriber
		.edit(Edit {
			retire: Vec::new(),
			add: vec![(
				1,
				Range {
					start: Start::Time(1),
					end: None,
					..Default::default()
				},
			)],
			placed: BTreeMap::new(),
		})
		.unwrap();
	assert_eq!(counts(), (2, 1, 1), "made live, it counts as a viewer too");
}

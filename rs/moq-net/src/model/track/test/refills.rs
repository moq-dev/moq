//! Asking again for history the cache let go before its reader took it.

use super::*;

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

/// A copy from before lite-07 let its oldest groups go while an upstream session can still bring
/// them back: a later join reaching back that far asks for them, rather than start past them.
/// Mirrors JS `track: a join on a received copy asks again for what the cache let go of`.
#[test]
#[cfg(feature = "async")]
fn a_join_on_a_received_copy_asks_again_for_what_the_cache_let_go_of() {
	for served in [true, false] {
		let producer = track_producer("test", None);
		producer.received();
		producer.starts_at_keys();
		let dynamic = served.then(|| producer.requests());
		for key in 0..4 {
			framed(&producer, key, 1).finish().unwrap();
		}
		evict(&producer, 0);
		evict(&producer, 1);
		let mut reader = producer.subscribe(replay());
		assert_eq!(ready_groups(&mut reader), [3, 2]);
		let asked = dynamic.map(|dynamic| match dynamic.poll_requested_fill(&kio::Waiter::noop()) {
			Poll::Ready(Ok(Some(fill))) => (fill.start().group, fill.end()),
			_ => panic!("groups 0 and 1 are misses"),
		});
		assert_eq!(asked, served.then_some((0, 2)));
	}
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
	let mut subscriber = producer.subscribe(session().with_max(budget));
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
	// The answered fill no longer pins the delivery fold as sparse groups age.
	for key in (7..64).step_by(2) {
		producer.broadcast.pool.step(budget);
		producer.skip_groups(key - 1..key);
		write(key);
		assert_eq!(next(&mut subscriber), key);
	}
	assert!(subscriber.delivered_runs() <= 3);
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

/// A drop poll that sees the next live group leaves no eviction work behind.
/// If it disappears before delivery the next read still owes a fill.
#[test]
#[cfg(feature = "async")]
fn a_caught_up_reader_needs_no_eviction_notifications() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let mut reader = producer.subscribe(replay().with_range(0..));
	let (flag, waiter) = Flag::waiter();
	write_group(&producer, 0);
	assert!(reader.poll_drop(&waiter).is_pending());
	assert_eq!(producer.state.read().data.eviction.inboxes.lock().unwrap().len(), 0);
	flag.take();
	evict(&producer, 0);
	assert!(flag.take());
	assert!(reader.poll_recv_group(&waiter).is_pending());
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("the evicted group is still owed");
	};
	assert_eq!((fill.start().group, fill.end()), (0, 1));
	write_filled(fill.accept(0, None), 0);
	drop(fill);
	assert_eq!(drain_groups(&mut reader), [0]);
	assert!(drained_drops(&mut reader).is_empty());
}

/// A caught-up read still notices a sparse drop above the newest produced group and
/// an empty track's first drop, since either can be the only future event.
#[test]
fn caught_up_checks_drops_past_the_live_edge() {
	let producer = track_producer("test", Info::timed());
	write_group(&producer, 0);
	producer.drop_groups(1_001..1_002);
	{
		let state = producer.state.read();
		assert!(!state.caught_up(0, None, &Delivered::default()));
	}

	let empty = track_producer("empty", Info::timed());
	empty.drop_groups(1_001..1_002);
	{
		let state = empty.state.read();
		assert!(!state.caught_up(0, None, &Delivered::default()));
	}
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
	let held = || producer.state.read().data.eviction.inboxes.lock().unwrap().held();
	evict(&producer, 0);
	assert!(held().is_empty(), "no reader judged group 0");

	let mut stalled = producer.subscribe(as_session(replay()));
	let mut active = producer.subscribe(as_session(replay()));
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
		producer.state.read().data.eviction.inboxes.lock().unwrap().len(),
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

/// An ordered reader still owes a refill evicted while it waits on a lower one, rather than
/// giving it up, since a key it is owed is never lost to the cache, but asks for it again
/// only once it reads up to it: asked now, nothing would hold it until then.
#[test]
#[cfg(feature = "async")]
fn an_ordered_reader_asks_again_for_a_refill_evicted_while_it_waits_below() {
	check_lapsed_refill(replay(), None);
}

/// A refill the reader judged stale once it landed stays given up when the cache lets it go:
/// asked again, a full pool would evict it and the reader write it off without end.
#[test]
#[cfg(feature = "async")]
fn a_refill_written_off_as_stale_is_not_asked_again_once_evicted() {
	let budget = Duration::from_millis(50);
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let mut live = session().with_ranges([Range::from(Start::live(Some(budget)))]);
	live.placed = [(0, 0)].into();
	let mut subscriber = producer.subscribe(live.ordered(Order::Ascending));
	for key in 0..3 {
		write_group(&producer, key);
	}
	evict(&producer, 1);
	assert_eq!(drain_groups(&mut subscriber), [0, 2]);
	let waiter = kio::Waiter::noop();
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("group 1 is a miss");
	};
	write_filled(fill.accept(1, None), 1);
	drop(fill);
	elapse(&producer, budget);
	assert!(drain_groups(&mut subscriber).is_empty(), "group 1 expired in hand");
	assert_eq!(drained_drops(&mut subscriber), [(1, 2)]);
	evict(&producer, 1);
	assert!(drain_groups(&mut subscriber).is_empty());
	assert!(
		dynamic.poll_requested_fill(&waiter).is_pending(),
		"a verdict outlives the group"
	);
	// A wider budget overturns it.
	let mut wide = session().with_ranges([Range::from(Start::live(None))]);
	wide.placed = [(0, 0)].into();
	subscriber.update(wide).unwrap();
	assert!(drain_groups(&mut subscriber).is_empty());
	assert!(
		matches!(dynamic.poll_requested_fill(&waiter), Poll::Ready(Ok(Some(fill))) if fill.start().group == 1),
		"asked again for the wider budget"
	);
}

/// Stepping over a stale refill must request the next owed group before the reader parks.
/// The second range keeps group 2 due even after group 1 expires.
#[test]
#[cfg(feature = "async")]
fn an_ordered_reader_asks_again_past_a_stale_refill() {
	let budget = Duration::from_millis(50);
	let mut both = session().with_ranges([Range::from(Start::live(Some(budget))), Range::from(Start::live(None))]);
	both.placed = [(0, 0), (1, 2)].into();
	check_lapsed_refill(both, Some(budget));
}

#[cfg(feature = "async")]
fn check_lapsed_refill(subscription: Subscription, expire: Option<Duration>) {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let mut subscriber = producer.subscribe(subscription.ordered(Order::Ascending));
	for key in 0..4 {
		write_group(&producer, key);
	}
	let waiter = kio::Waiter::noop();
	let next = |subscriber: &mut Subscriber| match subscriber.poll_next_group(&kio::Waiter::noop()) {
		Poll::Ready(Ok(Some(group))) => Some(group.start),
		Poll::Pending => None,
		_ => panic!("the read ended"),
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
	assert!(
		dynamic.poll_requested_fill(&waiter).is_pending(),
		"group 2 waits until the reader gets to it"
	);
	write_filled(fill.accept(1, None), 1);
	drop(fill);
	if let Some(budget) = expire {
		// Only group 1 expires. The second range still owes group 2.
		elapse(&producer, budget);
	} else {
		assert_eq!(next(&mut subscriber), Some(1));
	}
	assert_eq!(next(&mut subscriber), None, "group 2 comes before 3");
	let Poll::Ready(Ok(Some(again))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("group 2 is asked again");
	};
	assert_eq!((again.start().group, again.end()), (2, 3));
	write_filled(again.accept(2, None), 2);
	assert_eq!([next(&mut subscriber), next(&mut subscriber)], [Some(2), Some(3)]);
	drop(again);
	assert_eq!(drained_drops(&mut subscriber), expire.map(|_| (1, 2)).as_slice());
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
		assert_eq!(state.data.fill_holds.held_by(fill.id()), 1);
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
		producer.state.read().data.fill_holds.len(),
		0,
		"the hold ended with the fill"
	);
	assert_eq!(pool.held(), 0, "and so did its count");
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
		producer.evict_expired_group(key);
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
	assert!(
		most <= SIZE as u64 + cache::ENTRY_OVERHEAD,
		"one reader held {most} bytes"
	);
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
		producer.evict_expired_group(key);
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
		producer.evict_expired_group(key);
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
	for forget in [false, true] {
		refill_too_big_to_hold(forget);
	}
}

/// The verdict that a refill does not fit stays with the fill that held it, so a debt or
/// a grace forgetting what the pool evicted cannot send the reader back to asking again.
/// A reader of a 100 KB refill with 1 KB of room for a hold asks for the group once,
/// then gives it up and reads on, including when the eviction record is forgotten.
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
	producer.evict_expired_group(0);
	producer.evict_expired_group(1);
	// Room for a hold beside the live edge, though not for one of these groups.
	pool.resize(pool.pinned() + 1_000);
	assert!(pool.hold_room(1) && !pool.hold_room(SIZE as u64));
	let mut fills = Vec::new();
	let mut asked = 0;
	let mut read = Vec::new();
	for _ in 0..10 {
		asked += serve_fills(&requests, &mut fills, SIZE);
		// Held past the capacity, so the next write's debt evicts it before the reader looks.
		if producer.state.read().data.lookup.contains_key(&1) {
			assert!(!pool.holds_fit(), "its hold does not fit");
			producer.evict(1);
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
	assert!(producer.state.read().data.fill_holds.holds(9), "held as it lands");
	pool.resize(pool.pinned() + 1_000);
	assert!(
		!producer.state.read().data.lookup.contains_key(&9),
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

/// A group whose source gives up every copy a fill answers is asked again once, then given up
/// by the reader that asked, whether or not it saw the copy first; a reader joining later
/// still asks for it, and a copy that lands reaches it.
#[test]
#[cfg(feature = "async")]
fn an_answer_its_source_keeps_giving_up_is_asked_again_once() {
	let waiter = kio::Waiter::noop();
	for seen in [false, true] {
		let (mut producer, _pool) = pooled_producer(u64::MAX - 1);
		let requests = producer.requests();
		producer.start_at(1).unwrap();
		write_group(&producer, 1);
		// From group 0, which a time start names whatever is held, so nothing is looked up first.
		let subscribe = || {
			let window = replay().with_ranges([Range::groups(0..)]).ordered(Order::Descending);
			let mut subscriber = producer.subscribe(window);
			drain_groups(&mut subscriber);
			subscriber
		};
		let next_fill = || match requests.poll_requested_fill(&waiter) {
			Poll::Ready(Ok(fill)) => fill,
			_ => None,
		};
		// The source's copy lands, which answers the fill.
		let land = |fill: &FillGroups| {
			assert_eq!(fill.next_run(), Some(0..1));
			let group = producer.create_empty(group::Info { start: 0 }).unwrap();
			assert_eq!(fill.next_run(), None, "answered by the cache");
			group
		};

		let mut subscriber = subscribe();
		let mut asked = 0;
		let given_up = loop {
			let fill = next_fill().unwrap_or_else(|| panic!("seen {seen}: neither asked nor told after {asked}"));
			asked += 1;
			assert!(asked < 10, "seen {seen}: asked without end");
			let group = land(&fill);
			// A reader stalled on what it reads now takes nothing, but still hears the answer.
			if seen {
				assert!(subscriber.poll_drop(&waiter).is_pending());
			}
			group
				.handle()
				.abort_received(Error::Stream(StreamError::TimestampMismatch))
				.unwrap();
			// Its session lets go of a fill it answered.
			drop(fill);
			if let Poll::Ready((run, _)) = subscriber.poll_drop(&waiter) {
				break run;
			}
		};
		assert_eq!((asked, given_up), (2, 0..1), "seen {seen}");
		assert!(next_fill().is_none(), "seen {seen}: given up for good");

		let mut later = subscribe();
		let fill = next_fill().expect("a later reader asks for itself");
		let mut group = land(&fill);
		group
			.write_frame(Frame::new(group.key_time(), b"x".as_slice()))
			.unwrap();
		group.finish().unwrap();
		assert_eq!(drain_groups(&mut later), [0], "seen {seen}");
	}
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
		assert_eq!(state.data.eviction.lost.len(), 49);
		assert_eq!(state.data.eviction.lost_bill.size(), 49 * miss::LOST_OVERHEAD);
	}
	assert!(pool.used() < before, "the groups went");

	// No room beside the live edge: the next write's debt sheds what was lost.
	pool.resize(0);
	write_group(&producer, 50);
	let state = producer.state.read();
	assert!(
		state.data.eviction.lost.len() < 49,
		"{} lost groups kept",
		state.data.eviction.lost.len()
	);
	assert_eq!(
		state.data.eviction.lost_bill.size(),
		state.data.eviction.lost.len() as u64 * miss::LOST_OVERHEAD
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
			most = most.max(state.data.fill_holds.held_by(fill.id()));
		}
		let fills = state.data.fills.read();
		for (key, holders) in state.data.fill_holds.held() {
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
	let routes = super::super::super::resume::Producer::new();
	let logical =
		RouteRequest::new(Arc::new(broadcast::Info::default()), "test", routes.consume()).accept(Info::timed());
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
	let mut subscriber = producer.subscribe(ascending(Start::live(Some(Duration::ZERO))));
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

	let mut behind = ascending(Start::LATEST);
	behind.placed = [(0, 14)].into();
	subscriber.update(behind).unwrap();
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

/// A session abort says nothing about whether another route can fill the same groups.
#[test]
#[cfg(feature = "async")]
fn an_aborted_copy_never_reports_its_pending_fill_as_lost() {
	for finished in [true, false] {
		let (mut producer, dynamic, mut reader) = started_late();
		let waiter = kio::Waiter::noop();
		assert_eq!(drain_groups(&mut reader), [3, 2]);
		let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) else {
			panic!("below the start is a miss");
		};
		assert_eq!(fill.next_run(), Some(0..2));
		assert!(reader.poll_drop(&waiter).is_pending());

		if finished {
			producer.finish_at(Position::group(4)).unwrap();
			assert!(producer.state.read().is_settled());
		}
		producer.abort(Error::IdleTimeout).unwrap();
		drop(fill);
		drop(dynamic);
		assert_eq!(reader.poll_drop(&waiter), Poll::Pending);
		assert!(matches!(
			reader.poll_recv_group(&waiter),
			Poll::Ready(Err(Error::IdleTimeout))
		));
	}
}

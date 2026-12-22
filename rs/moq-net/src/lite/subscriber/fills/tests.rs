use super::*;
use crate::frame::Frame;

/// A stale drop of groups a fill asked for is recovered once; a second one stands, and a
/// drop of groups no fill asked for refuses nothing.
#[test]
#[expect(clippy::single_range_in_vec_init, reason = "the recovered runs are a list, here one")]
fn a_stale_drop_is_recovered_once() {
	let mut fills = RangeFills::default();
	fills.ask.groups.insert(2..6);
	fills.refuse(3..5, Refusal::Stale);
	assert_eq!(fills.recover.iter().cloned().collect::<Vec<_>>(), [3..5]);
	assert!(fills.refused.is_empty(), "recovered, not refused");

	// Once recovered, the same groups dropped stale again stay dropped.
	fills.recovered.insert(3..5);
	fills.recover = Default::default();
	fills.refuse(2..5, Refusal::Stale);
	assert_eq!(fills.recover.iter().cloned().collect::<Vec<_>>(), [2..3]);
	assert_eq!(fills.refused.get(&3), Some(&Refusal::Stale));

	// A stale drop repeated while a recovery still asks for the groups waits on it.
	fills.recovering.insert(3..5);
	fills.refuse(3..5, Refusal::Stale);
	assert_eq!(fills.refused.get(&3), Some(&Refusal::Stale), "kept from before");
	fills.refused = Default::default();
	fills.refuse(3..5, Refusal::Stale);
	assert_eq!(fills.refused.get(&3), None, "a recovery still asks for it");
	fills.recovering = Default::default();

	fills.refuse(7..9, Refusal::Lost);
	assert_eq!(fills.refused.get(&7), None, "no fill asked for it");
	fills.refuse(5..6, Refusal::Lost);
	assert_eq!(fills.refused.get(&5), Some(&Refusal::Lost));
}

/// A lite-07 drop is this subscription's alone, so groups a fill asked for are recovered
/// once, as a stale drop's are, and a second drop answers them without recording a loss.
#[test]
#[expect(clippy::single_range_in_vec_init, reason = "the recovered runs are a list, here one")]
fn a_scoped_drop_is_recovered_once() {
	let mut fills = RangeFills::default();
	fills.ask.groups.insert(2..6);
	fills.refuse(3..5, Refusal::Scoped);
	assert_eq!(fills.recover.iter().cloned().collect::<Vec<_>>(), [3..5]);
	assert!(fills.refused.is_empty(), "recovered, not refused");

	fills.recovered.insert(3..5);
	fills.recover = Default::default();
	fills.refuse(3..5, Refusal::Scoped);
	assert!(fills.recover.is_empty(), "recovered once already");
	assert_eq!(fills.refused.get(&3), Some(&Refusal::Scoped), "answered, never lost");

	// A skip is never recovered: the source never had the groups.
	fills.refused = Default::default();
	fills.refuse(5..6, Refusal::Skipped);
	assert!(fills.recover.is_empty());
	assert_eq!(fills.refused.get(&5), Some(&Refusal::Skipped));
}

/// A refusal stands while a held fill covers its groups, and ends with them, so a later
/// request asks again and a loss stays recorded on the track alone.
#[test]
fn a_refusal_ends_with_its_fills() {
	let (_producer, _requests, _reader, fill) = missed();
	let mut fills = RangeFills::default();
	fills.held.push(fill);
	fills.refused.insert(0..2, Refusal::Passing(StreamError::Cancel));
	fills.refused.insert(2..5, Refusal::Lost);
	fills.forget_answered();
	assert!(fills.refused.get(&0).is_some(), "the held fill still owes it");
	assert!(fills.refused.get(&2).is_some(), "the held fill still owes it");
	assert_eq!(fills.refused.get(&3), None, "trimmed to the groups a held fill covers");

	fills.held.clear();
	fills.forget_answered();
	assert!(fills.refused.is_empty(), "no fill owes them any more");
}

/// A recovery still out hands each refusal over once: after the fills owing it end, a
/// later poll does not read it back for a later request.
#[test]
fn a_recovery_refusal_is_taken_once() {
	let mut fills = RangeFills::default();
	fills.recovering.insert(1..4);
	let mut fresh = RangeMap::new();
	let mut released = RangeSet::new();
	fresh.insert(1..3, Refusal::Passing(StreamError::Cancel));
	fills.take_refused(&mut fresh, &mut released, None);
	assert!(fills.refused.get(&1).is_some(), "handed over");
	// No longer covered, so a later request asks again rather than waiting on the rest.
	assert!(!fills.recovering.contains(&1), "released");
	assert!(fills.recovering.contains(&3), "still recovering");
	assert!(released.contains(&2));

	// No fill owes it any more, and the recovery is still out.
	fills.forget_answered();
	fills.take_refused(&mut fresh, &mut released, None);
	assert!(fills.refused.is_empty(), "not read back");
}

/// A track whose cache evicted groups 0..3, with a reader of them whose fill is the next
/// request.
fn missed() -> (track::Producer, track::Requests, track::Ordered, track::FillGroups) {
	let producer = track::Producer::new(
		std::sync::Arc::new(crate::broadcast::Info::default()),
		"test",
		track::Info::default()
			.with_timescale(crate::Timescale::MILLI)
			.with_max_age(None),
	);
	let requests = producer.requests();
	for key in 0..6 {
		let mut group = producer.create_empty(group::Info { start: key }).unwrap();
		group
			.write_frame(Frame::new(
				crate::Timestamp::from_millis(key * 1000).unwrap(),
				b"x".as_slice(),
			))
			.unwrap();
		group.finish().unwrap();
	}
	// From group 0, which a time start names whatever is held, so the reader asks the
	// missing groups straight away rather than looking up where its start falls.
	for key in 0..3 {
		producer.evict_expired_group(key);
	}
	let (reader, fill) = ask(&producer, &requests);
	(producer, requests, reader, fill)
}

/// A reader of groups 0..3, and the fill it asks for.
fn ask(producer: &track::Producer, requests: &track::Requests) -> (track::Ordered, track::FillGroups) {
	let waiter = kio::Waiter::noop();
	let mut reader = producer
		.subscribe(Subscription::default().with_max(None).with_range(0..3))
		.ordered();
	assert!(reader.poll_next_group(&waiter).is_pending(), "groups 0..3 are owed");
	let Poll::Ready(Ok(Some(fill))) = requests.poll_requested_fill(&waiter) else {
		panic!("groups 0..3 are a miss");
	};
	(reader, fill)
}

/// A range starting past what a fill asked is the subscriber's own choice: the fill's
/// readers stop waiting, but nothing is recorded, so once a lowered start reaches the
/// groups a later reader asks again and gets them. A genuine miss stays dropped.
#[test]
fn a_skipped_start_is_never_a_loss() {
	let waiter = kio::Waiter::noop();
	let (producer, requests, mut reader, fill) = missed();
	Refusal::Passing(StreamError::NotFound).answer(&fill, 0..3);
	assert!(
		reader.poll_next_group(&waiter).is_ready(),
		"the reader stops waiting for the skipped groups"
	);
	drop((reader, fill));

	// The lowered start asks for them again, and they arrive.
	let (mut reader, fill) = ask(&producer, &requests);
	for key in 0..3 {
		let mut group = fill.accept(key, None).unwrap().expect("a fresh group");
		group
			.write_frame(Frame::new(crate::Timestamp::from_millis(key).unwrap(), b"x".as_slice()))
			.unwrap();
		group.finish().unwrap();
	}
	for key in 0..3 {
		let Poll::Ready(Ok(Some(group))) = reader.poll_next_group(&waiter) else {
			panic!("group {key} was delivered");
		};
		assert_eq!(group.start, key);
	}

	// The publisher naming them not found is a loss: nobody asks again.
	let (producer, requests, reader, fill) = missed();
	Refusal::Lost.answer(&fill, 0..3);
	drop((reader, fill));
	let mut reader = producer
		.subscribe(Subscription::default().with_max(None).with_range(0..3))
		.ordered();
	let _ = reader.poll_next_group(&waiter);
	assert!(
		requests.poll_requested_fill(&waiter).is_pending(),
		"a lost group is not asked again"
	);
}

/// Groups a recovery's SUBSCRIBE_SKIP names were never produced: the reader passes over
/// them, not a gap, even once the pool forgets the skip the copy recorded to pay its debt.
#[test]
fn a_skip_answer_is_no_gap_once_the_cache_forgets_it() {
	let waiter = kio::Waiter::noop();
	let (producer, _requests, mut reader, fill) = missed();
	Refusal::Skipped.answer(&fill, 0..3);
	producer.forget_drops(0..3);
	assert!(
		matches!(reader.poll_next_item(&waiter), Poll::Ready(Ok(None))),
		"the read ends with no gap"
	);
	drop(fill);
}

/// A range starting past what it asked refuses those groups only while that range is live:
/// a later range asking for them again may start lower.
#[test]
fn a_skipped_start_stands_only_while_its_range_does() {
	let mut fills = RangeFills::default();
	fills.ask.groups.insert(2..6);
	fills.ask.groups.insert(8..10);
	fills.skip(2..6, 2..4);
	fills.skip(8..10, 8..9);
	assert_eq!(fills.refusal(3), Some((2..4, Refusal::Passing(StreamError::NotFound))));

	// Asking 2..6 whole keeps its range; asking 8..12 retires the range for 8..10.
	let mut asked = RangeSet::new();
	asked.insert(2..6);
	asked.insert(8..12);
	fills.retire_skipped(&asked);
	assert_eq!(fills.refusal(3), Some((2..4, Refusal::Passing(StreamError::NotFound))));
	assert_eq!(fills.refusal(8), None, "the new range says where it starts");

	// A drop stands whatever is asked.
	fills.refuse(4..5, Refusal::Lost);
	fills.retire_skipped(&RangeSet::new());
	assert_eq!(fills.refusal(3), None);
	assert_eq!(fills.refusal(4), Some((4..5, Refusal::Lost)));
}

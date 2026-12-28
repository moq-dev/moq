//! The caps and floors that bound what a reader is handed.

use super::*;

/// An ordered read parks at its cap whatever the cache holds above it, and a raised or lifted
/// cap releases the rest in key order, however the groups arrived.
#[test]
fn an_ordered_read_parks_at_its_cap() {
	let producer = track_producer("test", Info::timed());
	let mut consumer = producer.subscribe(replay()).ordered();
	consumer.set_range(..3);
	for key in [0, 2, 5, 3, 1, 4] {
		producer.put_empty(key);
	}
	assert_eq!(drain_ordered(&mut consumer), [0, 1, 2]);
	consumer.set_range(..5);
	assert_eq!(drain_ordered(&mut consumer), [3, 4]);
	consumer.set_range(..);
	assert_eq!(drain_ordered(&mut consumer), [5]);

	// A cap below the cursor holds what lands past it.
	consumer.set_range(..2);
	producer.put_empty(6);
	producer.put_empty(7);
	assert_eq!(drain_ordered(&mut consumer), Vec::<u64>::new());
	consumer.set_range(..);
	assert_eq!(drain_ordered(&mut consumer), [6, 7]);
}

/// Declared skips on both sides of a cap hold the ordered read at it all the same.
#[test]
fn an_ordered_cap_holds_past_skips() {
	let producer = track_producer("test", Info::timed());
	let mut consumer = producer.subscribe(replay()).ordered();
	consumer.set_range(..6);
	producer.skip_groups(0..2);
	producer.skip_groups(6..8);
	for key in [2, 5, 3, 8, 4] {
		producer.put_empty(key);
	}
	assert_eq!(drain_ordered(&mut consumer), [2, 3, 4, 5]);
	consumer.set_range(..11);
	assert_eq!(drain_ordered(&mut consumer), [8]);
}

/// `recv_group` (arrival order) honors the cap like `next_group`: a group beyond it is passed,
/// holding back none that land behind it, and a raised cap finds it in the cache again. Once
/// the track finishes, a capped reader ends with what it could read.
#[test]
fn end_at_caps_recv_group() {
	let producer = track_producer("test", Info::timed());
	let mut consumer = producer.subscribe(replay());
	// A burst reordered as a relay ingests it, the group beyond the cap first.
	consumer.set_range(..2);
	for key in [2, 0, 1] {
		producer.put_empty(key);
	}
	assert_eq!(drain(&mut consumer), [1, 0]);
	consumer.set_range(..3);
	assert_eq!(drain(&mut consumer), [2]);

	let _open = producer.create_empty(group::Info { start: 3 }).unwrap();
	assert_eq!(read_now(&mut consumer, false), None, "capped at 3");
	let _producer = producer.finish().unwrap();
	assert_eq!(
		read_now(&mut consumer, false),
		Some(None),
		"a finished track ends a capped reader"
	);
}

#[kio::test]
async fn group_ranges_preserve_the_floor_when_the_cap_changes() {
	let producer = track_producer("test", Info::timed());
	let mut consumer = producer.subscribe(None);
	consumer.set_range(2..=2);
	producer.put_empty(2);
	assert_eq!(consumer.recv_group().await.unwrap().unwrap().start, 2);
	consumer.set_range(..4);
	producer.put_empty(1);
	producer.put_empty(3);
	assert_eq!(consumer.recv_group().await.unwrap().unwrap().start, 3);
	consumer.set_range(0..=4);
	producer.put_empty(0);
	producer.put_empty(4);
	assert_eq!(consumer.recv_group().await.unwrap().unwrap().start, 4);
}

/// A raised floor drops the parked groups it overtook instead of re-offering them once the
/// cap rises.
#[test]
fn a_raised_floor_drops_parked_recv_groups() {
	let producer = track_producer("test", Info::timed());
	let mut consumer = producer.subscribe(None);
	consumer.set_range(..1);
	producer.put_empty(1);
	assert_eq!(read_now(&mut consumer, false), None, "group 1 parked at the cap");
	consumer.set_range(2..);
	producer.put_empty(2);
	assert_eq!(drain(&mut consumer), [2]);
}

/// A parked group the producer aborts (eviction/expiry) is dropped: it is
/// neither delivered once the cap rises nor allowed to hold the stream open
/// after the track finishes. This is what bounds parking by the cache policy.
#[test]
fn evicted_parked_recv_groups_are_dropped() {
	let producer = track_producer("test", Info::timed());
	let mut consumer = producer.subscribe(None);

	producer.put_empty(0);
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

/// An exclusive cap at 0 is the empty range: no group is delivered, even group 0, and another
/// subscriber asking for everything lends it nothing.
#[test]
fn an_empty_cap_holds_while_another_subscriber_requests_everything() {
	let producer = track_producer("test", Info::timed());
	let mut everything = producer.subscribe(replay());
	let mut empty = producer.subscribe(replay().ordered(Order::Ascending));
	empty.set_range(..0);
	for key in 0..3 {
		producer.put_empty(key);
	}
	assert_eq!(everything.assert_group().start, 2);
	assert_eq!(drain(&mut empty), Vec::<u64>::new());
	empty.set_range(..2);
	assert_eq!(drain(&mut empty), [0, 1]);
	empty.set_range(..);
	assert_eq!(drain(&mut empty), [2]);
}

/// A frame-limited exclusive end includes the last group and stops before that frame.
#[test]
fn end_at_frame_limited_last_group() {
	let producer = track_producer("test", Info::timed());
	let mut consumer = producer.subscribe(replay()).ordered();
	let end = Position::new(1, 2);
	consumer.set_range((Bound::Unbounded, Bound::Included(end.group)));

	for s in 0..3u64 {
		let mut group = producer.create_empty(group::Info { start: s }).unwrap();
		for i in 0..3u8 {
			group.put(vec![i]);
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

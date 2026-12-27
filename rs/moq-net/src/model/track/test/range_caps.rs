//! The caps and floors that bound what a reader is handed.

use super::*;

#[test]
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

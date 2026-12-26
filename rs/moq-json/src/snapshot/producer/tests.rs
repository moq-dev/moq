use std::task::Poll;

use moq_net::frame::Frame;
use serde_json::{Value, json};

use super::*;

const LIMIT: usize = 1024;

/// A group limit a test passes without megabytes of JSON.
fn small() -> Config {
	Config::default().with_max_group_bytes(LIMIT as u64)
}

/// A publish wakes a reader waiting for the next group, which, polled inline by its wake, must
/// find the producer unlocked: after a commit, and after a guard's failed publish on drop releases
/// the track.
#[test]
fn a_guard_wakes_its_reader_unlocked() {
	let track = moq_net::broadcast::Info::new()
		.produce()
		.create_track("test", moq_net::track::Info::default())
		.unwrap();
	let mut reader = track.subscribe(None);
	let mut producer = Producer::<Value>::new(track, small());
	let (waiter, reentry) = crate::state::reentrant(producer.inner.clone());
	assert!(reader.poll_recv_group(&waiter).is_pending());

	let mut guard = producer.modify(moq_net::Timestamp::unscaled(0)).unwrap();
	*guard = json!({ "n": 1 });
	guard.commit().unwrap();
	assert!(reentry.reentered(), "the commit's wake was not delivered once unlocked");

	let (waiter, reentry) = crate::state::reentrant(producer.inner.clone());
	assert!(matches!(reader.poll_recv_group(&waiter), Poll::Ready(Ok(Some(_)))));
	assert!(reader.poll_recv_group(&waiter).is_pending());
	*producer.modify(moq_net::Timestamp::unscaled(1)).unwrap() = json!("x".repeat(LIMIT));
	assert!(
		reentry.reentered(),
		"the release's wake was not delivered once unlocked"
	);
}

/// A released track is still the track a caller's own producer clone serves, so a later
/// subscriber reads what that clone writes rather than a track that already ended.
#[test]
fn a_released_track_still_serves_a_retained_clone() {
	let track = moq_net::broadcast::Info::new()
		.produce()
		.create_track("test", moq_net::track::Info::default())
		.unwrap();
	let raw = track.clone();
	let mut producer = Producer::<Value>::new(track, small());
	producer
		.update(&json!({ "n": 1 }), moq_net::Timestamp::unscaled(0))
		.unwrap();
	*producer.modify(moq_net::Timestamp::unscaled(1)).unwrap() = json!("x".repeat(LIMIT));
	assert!(producer.modify(moq_net::Timestamp::unscaled(1)).is_err());

	// The failure gave up the open group, so a late subscriber finds nothing yet, but the track
	// is still open: it reads what the retained clone writes next.
	let waiter = kio::Waiter::noop();
	let mut late = producer.consume();
	assert!(late.poll_recv_group(&waiter).is_pending());
	let _group = raw
		.append_group(Frame::new(moq_net::Timestamp::unscaled(1), b"{}".as_slice()))
		.unwrap();
	assert!(matches!(late.poll_recv_group(&waiter), Poll::Ready(Ok(Some(_)))));
}

/// A previous group already ended short fails the next snapshot, which gives up the group it just
/// published rather than leaving it to drop.
#[test]
fn a_previous_group_that_cannot_close_aborts_the_next() {
	let track = moq_net::broadcast::Info::new()
		.produce()
		.create_track("test", moq_net::track::Info::default())
		.unwrap();
	// Oldest first, as published.
	let mut groups = track.subscribe(
		moq_net::track::Subscription::default()
			.with_ranges([moq_net::track::Range::default().with_order(moq_net::track::Order::Ascending)]),
	);
	let mut producer = Producer::<Value>::new(track, Config::default().with_deltas(true));
	producer
		.update(&json!({ "n": 1 }), moq_net::Timestamp::unscaled(1))
		.unwrap();

	let mut inner = producer.inner.lock().unwrap();
	// Swap in a group whose track already dropped, keeping the handle.
	let other = moq_net::broadcast::Info::new()
		.produce()
		.create_track("other", moq_net::track::Info::default())
		.unwrap();
	let aborted = other
		.append_group(Frame::new(moq_net::Timestamp::unscaled(1), b"{}".as_slice()))
		.unwrap();
	drop(other);
	let open = inner
		.state
		.active_mut()
		.unwrap()
		.group
		.replace(aborted)
		.expect("an open group");
	let _finished = open.finish().unwrap();
	let err = inner
		.state
		.active_mut()
		.unwrap()
		.write_keyframe(moq_net::Timestamp::unscaled(2), bytes::Bytes::from_static(b"{}"))
		.unwrap_err();
	assert!(matches!(err, crate::Error::Net(_)), "{err}");
	assert!(inner.state.active().unwrap().group.is_none());
	drop(inner);

	let waiter = kio::Waiter::noop();
	let mut read = 0;
	while let Poll::Ready(Ok(Some(mut group))) = groups.poll_recv_group(&waiter) {
		let ended = loop {
			match group.poll_read_frame(&waiter) {
				Poll::Ready(Ok(Some(_))) => continue,
				other => break other,
			}
		};
		read += 1;
		assert!(matches!(ended, Poll::Ready(Ok(None))), "{ended:?}");
	}
	// The first group finished; the one the failed write published was given up before the
	// reader took it, so it is never handed out.
	assert_eq!(read, 1);
}

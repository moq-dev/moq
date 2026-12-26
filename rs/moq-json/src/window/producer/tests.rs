use std::task::Poll;

use futures_util::FutureExt;
use moq_net::frame::Frame;
use serde_json::{Value, json};

use super::*;
use crate::on_demand::OnDemand;

/// Serve a reader's lookup of the on-demand window with a producer holding one record,
/// returning it and the reader.
fn serve(broadcast: &mut OnDemand) -> (Producer<Value>, moq_net::track::Subscriber) {
	let (track, reader) = broadcast.serve();
	let mut producer = Producer::<Value>::new(track, Config::default());
	producer
		.push(&json!({ "n": 1 }), moq_net::Timestamp::unscaled(1))
		.unwrap();
	(producer, reader)
}

/// How a reader's track ends once it has read everything available.
fn ending(groups: &mut moq_net::track::Subscriber) -> Poll<moq_net::Result<()>> {
	let waiter = kio::Waiter::noop();
	loop {
		let mut group = match groups.poll_recv_group(&waiter) {
			Poll::Ready(Ok(Some(group))) => group,
			Poll::Ready(Ok(None)) => return Poll::Ready(Ok(())),
			Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
			Poll::Pending => return Poll::Pending,
		};
		loop {
			match group.poll_read_frame(&waiter) {
				Poll::Ready(Ok(Some(_))) => continue,
				Poll::Ready(Ok(None)) => break,
				Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
				Poll::Pending => return Poll::Pending,
			}
		}
	}
}

/// A window nobody reads any more ends cleanly when its producer drops unfinished, and a later
/// reader's lookup asks for a fresh window.
#[test]
fn an_unwanted_window_drops_cleanly() {
	let mut broadcast = OnDemand::new("window");
	let (producer, reader) = serve(&mut broadcast);
	drop(reader);
	let demand = producer.demand();
	assert!(!demand.wanted());

	drop(producer);
	let closed = demand.closed().now_or_never();
	assert!(matches!(closed, Some(Ok(()))), "{closed:?}");
	assert!(!broadcast.asked_again());

	let (producer, mut reader) = serve(&mut broadcast);
	let _finished = producer.finish().unwrap();
	assert!(matches!(ending(&mut reader), Poll::Ready(Ok(()))));
}

/// A previous group already ended short fails the next header, which gives up the group it
/// just published rather than leaving it to drop.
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
	let mut producer = Producer::<Value>::new(track, Config::default());
	producer
		.push(&json!({ "n": 1 }), moq_net::Timestamp::unscaled(1))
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

/// A finish that fails releases the track, so a reader waiting past the last group ends while
/// clones of the producer are still held, and those clones report the cause. That reader, polled
/// inline by its wake, must find the lock free.
#[test]
fn a_failed_finish_releases_the_track() {
	let track = moq_net::broadcast::Info::new()
		.produce()
		.create_track("test", moq_net::track::Info::default())
		.unwrap();
	let mut reader = track.subscribe(None);
	let mut producer = Producer::<Value>::new(track, Config::default());
	producer
		.push(&json!({ "n": 1 }), moq_net::Timestamp::unscaled(1))
		.unwrap();

	// Swap in a group whose track already dropped, which can't finish.
	let other = moq_net::broadcast::Info::new()
		.produce()
		.create_track("other", moq_net::track::Info::default())
		.unwrap();
	let aborted = other
		.append_group(Frame::new(moq_net::Timestamp::unscaled(1), b"{}".as_slice()))
		.unwrap();
	drop(other);
	let open = producer
		.inner
		.lock()
		.unwrap()
		.state
		.active_mut()
		.unwrap()
		.group
		.replace(aborted);
	let _finished = open.expect("an open group").finish().unwrap();

	let (waiter, reentry) = crate::state::reentrant(producer.inner.clone());
	assert!(matches!(reader.poll_recv_group(&waiter), Poll::Ready(Ok(Some(_)))));
	assert!(reader.poll_recv_group(&waiter).is_pending());
	assert!(producer.clone().finish().is_err());
	assert!(
		reentry.reentered(),
		"the reader was not woken, or was woken under the lock"
	);
	assert!(matches!(ending(&mut reader), Poll::Ready(Err(_))));
	assert!(
		producer
			.push(&json!({ "n": 2 }), moq_net::Timestamp::unscaled(2))
			.is_err()
	);
	assert!(producer.demand().closed().now_or_never().is_some());
	assert!(matches!(ending(&mut producer.consume()), Poll::Ready(Err(_))));
}

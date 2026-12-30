use super::*;

#[test]
fn receive_frame_cancellation_keeps_a_terminal() {
	let producer = group::Info { start: 0 }.produce();
	let mut consumer = producer.consume();
	let mut receiving = Group::new(producer);
	let frame = receiving
		.create_object(
			crate::frame::Info {
				size: 2,
				timestamp: crate::Timestamp::ZERO,
			}
			.into(),
		)
		.unwrap();
	drop(frame);
	drop(receiving);
	assert!(matches!(
		consumer.poll_read_frame(&kio::Waiter::noop()),
		std::task::Poll::Ready(Err(Error::Stream(crate::StreamError::Cancel)))
	));
}
#[test]
fn receive_frame_cancellation_preserves_an_explicit_abort() {
	let producer = group::Info { start: 0 }.produce();
	let mut consumer = producer.consume();
	let mut receiving = Group::new(producer);
	let frame = receiving
		.create_object(
			crate::frame::Info {
				size: 2,
				timestamp: crate::Timestamp::ZERO,
			}
			.into(),
		)
		.unwrap();
	receiving.abort(Error::Stream(crate::StreamError::App(42))).unwrap();
	drop(frame);
	assert!(matches!(
		consumer.poll_read_frame(&kio::Waiter::noop()),
		std::task::Poll::Ready(Err(Error::Stream(crate::StreamError::App(42))))
	));
}

/// A received group whose stream the transport evicted before any reader took it is lost to
/// the cache as one the pool evicts is: a key-order reader still owed it asks a fill for it,
/// and learns of it as a group or a gap, rather than reading past it with no verdict.
#[test]
fn a_transport_eviction_is_asked_again_not_passed() {
	use std::task::Poll;

	use futures_util::FutureExt;

	use crate::track::{self, Item};

	let waiter = kio::Waiter::noop();
	for victim in [1, 3] {
		let copy = track::Producer::new(
			std::sync::Arc::new(crate::broadcast::Info::default()),
			"video",
			track::Info::timed(),
		);
		copy.received();
		let requests = copy.requests();
		let all = track::Subscription::default().with_ranges([track::Range::from(track::Start::Time(0))]);
		let mut ordered = copy.consume().subscribe(all).now_or_never().unwrap().unwrap().ordered();
		let mut arriving = None;
		// Newest first, as a descending subscription delivers them.
		for key in (0..4).rev() {
			let mut group = copy.create_empty(group::Info { start: key }).unwrap();
			if key == victim {
				arriving = Some(Group::new(group));
				continue;
			}
			let timestamp = crate::Timestamp::from_millis(key).unwrap();
			group.write_frame(frame::Frame::new(timestamp, &b"x"[..])).unwrap();
			group.finish().unwrap();
		}
		let next = |ordered: &mut track::Ordered| match ordered.poll_next_item(&waiter) {
			Poll::Ready(Ok(Some(Item::Group(group)))) => format!("group {}", group.start),
			Poll::Ready(Ok(Some(Item::Gap { range, .. }))) => format!("gap {range:?}"),
			Poll::Ready(other) => format!("{:?}", other.map(|_| ())),
			Poll::Pending => "pending".to_string(),
		};
		assert_eq!(next(&mut ordered), "group 0", "victim {victim}");

		arriving.unwrap().evict();
		for key in 1..victim {
			assert_eq!(next(&mut ordered), format!("group {key}"), "victim {victim}");
		}
		assert_eq!(
			next(&mut ordered),
			"pending",
			"victim {victim}: waits on the evicted group"
		);
		let Poll::Ready(Ok(Some(fill))) = requests.poll_requested_fill(&waiter) else {
			panic!("victim {victim}: the evicted group is asked again");
		};
		assert_eq!(fill.start().group, victim);
		fill.drop_groups(victim..victim + 1);
		assert_eq!(
			next(&mut ordered),
			format!("gap {:?}", victim..victim + 1),
			"victim {victim}"
		);
		for key in victim + 1..4 {
			assert_eq!(next(&mut ordered), format!("group {key}"), "victim {victim}");
		}
	}
}

/// A GROUP_END past the next group's start breaks the span rule, so it is refused as a local
/// `finish_at` is, with [`crate::StreamError::TimestampMismatch`], aborting the group: a relay
/// serves no overlapping span downstream. An end at that start is adjacent, and taken.
#[test]
fn a_group_end_past_the_next_start_is_refused() {
	use crate::track;

	for (end, taken) in [(3, false), (2, true)] {
		let copy = track::Producer::new(
			std::sync::Arc::new(crate::broadcast::Info::default()),
			"video",
			track::Info::timed(),
		);
		copy.received();
		let at = |millis| crate::Timestamp::from_millis(millis).unwrap();
		let open = |key: u64| match copy.create_group_at(group::Info { start: key }, 0, 0..0) {
			Ok(track::Received::Group(group)) => Group::new(group),
			_ => panic!("group {key} opens"),
		};
		let mut lower = open(1);
		lower.write_frame(frame::Frame::new(at(1), &b"x"[..])).unwrap();
		let mut higher = open(2);
		higher.write_frame(frame::Frame::new(at(2), &b"x"[..])).unwrap();
		let handle = lower.handle().clone();
		match taken {
			true => lower.finish_at(end).unwrap(),
			false => assert!(matches!(
				lower.finish_at(end),
				Err(Error::Stream(crate::StreamError::TimestampMismatch))
			)),
		}
		assert_eq!(handle.is_aborted(), !taken, "end {end}");
		higher.finish().unwrap();
	}
}

/// A timestamp the track refuses is the peer's on a received group, so it keeps the wire code
/// on every path a frame arrives by.
#[test]
fn a_received_mismatch_keeps_its_wire_code() {
	use crate::track;

	let at = |millis| crate::Timestamp::from_millis(millis).unwrap();
	let header = |timestamp| frame::Header::from(frame::Info { size: 1, timestamp });
	let mismatch = |err: Option<Error>| {
		assert!(
			matches!(err, Some(Error::Stream(crate::StreamError::TimestampMismatch))),
			"{err:?}"
		);
	};
	for timestamp in [at(5), crate::Timestamp::unscaled(10)] {
		let copy = track::Producer::new(
			std::sync::Arc::new(crate::broadcast::Info::default()),
			"video",
			track::Info::timed(),
		);
		copy.received();
		let Ok(track::Received::Group(group)) = copy.create_group_at(group::Info { start: 10 }, 0, 0..0) else {
			panic!("the group opens");
		};
		let mut group = Group::new(group);
		group.write_frame(frame::Frame::new(at(10), &b"x"[..])).unwrap();
		mismatch(group.create_object(header(timestamp)).err());
	}
}

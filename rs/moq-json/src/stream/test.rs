use moq_net::frame::Frame;
use std::task::Poll;

use serde_json::{Value, json};

use super::*;
use crate::on_demand::OnDemand;

/// The next key of a scale-less track, whose writes name their group keys: keys only have to
/// increase, so one counter serves every track a test writes.
fn key() -> moq_net::Timestamp {
	thread_local!(static KEY: std::cell::Cell<u64> = const { std::cell::Cell::new(0) });
	moq_net::Timestamp::unscaled(KEY.with(|key| key.replace(key.get() + 1)))
}

/// A bare timestamp, or one the track's millisecond scale can't hold, is refused rather than
/// reaching the group as a hole that ends the log.
#[test]
fn a_timed_track_refuses_a_timestamp_it_cannot_carry() {
	let (mut producer, track) = producer_on(Config::default(), timed());
	let at = moq_net::Timestamp::from_millis(100).unwrap();
	let huge = moq_net::Timestamp::from_scale((1 << 61) - 1, 1).unwrap();
	let refuses = |producer: &mut Producer<Value>| {
		for at in [key(), huge] {
			assert!(matches!(
				producer.append(&json!({ "n": 2 }), at),
				Err(crate::Error::Net(moq_net::Error::Stream(
					moq_net::StreamError::TimestampMismatch
				)))
			));
		}
	};
	// Before the log's group opens, and in it.
	refuses(&mut producer);
	producer.append(&json!({ "n": 1 }), at).unwrap();
	refuses(&mut producer);
	producer.append(&json!({ "n": 3 }), at).unwrap();
	let _finished = producer.finish().unwrap();
	assert_eq!(drain(consume(track)), vec![json!({ "n": 1 }), json!({ "n": 3 })]);
}

/// Serve a reader's lookup of the on-demand log with a producer, returning it and the reader.
fn serve(broadcast: &mut OnDemand) -> (Producer<Value>, moq_net::track::Subscriber) {
	let (track, reader) = broadcast.serve();
	(Producer::new(track, Config::default()), reader)
}

/// A log nobody reads any more ends cleanly when its producer drops unfinished, and a later
/// reader's lookup asks for a fresh log.
#[test]
fn an_unwanted_log_drops_cleanly() {
	let mut broadcast = OnDemand::new("log");
	let (mut producer, reader) = serve(&mut broadcast);
	producer.append(&json!({ "n": 1 }), key()).unwrap();
	drop(reader);
	let demand = producer.demand();
	assert!(!demand.wanted());

	drop(producer);
	let closed = demand.closed().now_or_never();
	assert!(matches!(closed, Some(Ok(()))), "{closed:?}");
	assert!(!broadcast.asked_again());

	let (mut producer, reader) = serve(&mut broadcast);
	producer.append(&json!({ "n": 2 }), key()).unwrap();
	let _finished = producer.finish().unwrap();
	assert_eq!(drain(consume(reader)), vec![json!({ "n": 2 })]);
}

/// A millisecond track: the frames written here carry timestamps.
fn timed() -> moq_net::track::Info {
	moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI)
}

fn producer_on(config: Config, info: moq_net::track::Info) -> (Producer<Value>, moq_net::track::Subscriber) {
	let track = moq_net::broadcast::Info::new()
		.produce()
		.create_track("test", info)
		.unwrap();
	let consumer = track.subscribe(None);
	(Producer::new(track, config), consumer)
}

/// A compressed track.
fn compressed() -> moq_net::track::Info {
	moq_net::track::Info::default().with_compression(moq_net::track::Compression::Deflate)
}

fn consume(track: moq_net::track::Subscriber) -> Consumer<Value> {
	Consumer::new(track, Config::default())
}

/// Drain every record currently available without blocking.
fn drain(mut consumer: Consumer<Value>) -> Vec<Value> {
	let waiter = kio::Waiter::noop();
	let mut out = Vec::new();
	while let Poll::Ready(Ok(Some(value))) = consumer.poll_next(&waiter) {
		out.push(value.value);
	}
	out
}

/// Each record keeps its own capture time, and the returned size is the encoded frame.
#[test]
fn a_stamped_append_writes_its_capture_time() {
	let (mut producer, _track) = producer_on(
		Config::default(),
		timed().with_compression(moq_net::track::Compression::Deflate),
	);
	let mut groups = producer.consume();
	let captured = moq_net::Timestamp::from_millis(1_234).unwrap();
	let record = json!({ "n": 1 });
	let size = producer.append(&record, captured).unwrap();

	let waiter = kio::Waiter::noop();
	let Poll::Ready(Ok(Some(mut group))) = groups.poll_recv_group(&waiter) else {
		panic!("expected a group");
	};
	let Poll::Ready(Ok(Some(frame))) = group.poll_read_frame(&waiter) else {
		panic!("expected a frame");
	};
	assert_eq!(frame.timestamp.as_micros().unwrap(), captured.as_micros().unwrap());
	assert_eq!(size, frame.payload.len());
}

/// A record the encoder rejects must not have published a group first: a live consumer would
/// advance into it and wait there even though nothing was ever appended. It still ends the
/// track, since the log is missing the record either way, and so its waiting reader.
#[test]
fn a_rejected_record_does_not_open_a_group() {
	// A map with non-string keys can't be represented as JSON, so serialization fails.
	let track = moq_net::broadcast::Info::new()
		.produce()
		.create_track("test", timed())
		.unwrap();
	let mut subscriber = track.subscribe(None);
	let mut producer = Producer::<std::collections::BTreeMap<(u8, u8), u8>>::new(track, Config::default());

	let mut bad = std::collections::BTreeMap::new();
	bad.insert((1, 2), 3);
	assert!(
		producer
			.append(&bad, moq_net::Timestamp::from_millis(0).unwrap())
			.is_err()
	);

	assert_eq!(
		subscriber
			.largest()
			.now_or_never()
			.flatten()
			.map(|position| position.group),
		None,
		"a rejected record opened a group"
	);

	assert!(
		producer
			.append(
				&std::collections::BTreeMap::new(),
				moq_net::Timestamp::from_millis(1).unwrap()
			)
			.is_err(),
		"the log is missing a record, so it must refuse later appends rather than stay writable"
	);
	// The failure released the track, so a reader waiting for the first record ends while the
	// producer is still held, rather than waiting until every clone drops.
	let waiter = kio::Waiter::noop();
	assert!(
		matches!(subscriber.poll_recv_group(&waiter), Poll::Ready(Err(_))),
		"the failed log ends its reader with an error"
	);

	// What the producer still answers reports the released track.
	assert!(producer.demand().closed().now_or_never().is_some());
	assert!(matches!(
		producer.consume().poll_recv_group(&waiter),
		Poll::Ready(Err(_))
	));
}

/// A producer on a timed track whose log opened at ten seconds, so a record at [`rewound`]
/// lands in the published group and is refused there for presenting before the record ahead
/// of it. That stands in for any write failure inside the log's group (the reported one is a
/// frame over moq-net's 32 MB per-group cache) without allocating 32 MB to provoke it.
fn rejecting_producer() -> Producer<Value> {
	let track = moq_net::broadcast::Info::new()
		.produce()
		.create_track("test", timed())
		.unwrap();
	let mut producer = Producer::<Value>::new(track, Config::default());
	producer
		.append(&json!({ "n": 0 }), moq_net::Timestamp::from_millis(10_000).unwrap())
		.unwrap();
	producer
}

/// Before [`rejecting_producer`]'s first record, so an append at it fails inside the group.
fn rewound() -> moq_net::Timestamp {
	moq_net::Timestamp::from_millis(1_000).unwrap()
}

/// A failed write must reach a reader still reading, not just the caller. A clean close drains a
/// reader to `None`, which is exactly what a completed log looks like, so a truncated log would
/// be indistinguishable from a whole one.
#[test]
fn a_failed_write_fails_its_reader() {
	let mut producer = rejecting_producer();
	let mut subscriber = producer.consume();
	let Poll::Ready(Ok(Some(mut group))) = subscriber.poll_recv_group(&kio::Waiter::noop()) else {
		panic!("expected the log's group");
	};

	assert!(matches!(
		producer.append(&json!({ "n": 1 }), rewound()),
		Err(crate::Error::Net(_))
	));

	let waiter = kio::Waiter::noop();
	let ended = loop {
		match group.poll_read_frame(&waiter) {
			Poll::Ready(Ok(Some(_))) => continue,
			other => break other,
		}
	};
	assert!(
		matches!(ended, Poll::Ready(Err(_))),
		"a truncated log must surface an error rather than read as a completed one"
	);
	// The log ends with the group, so nothing opens a second one and splits it.
	assert!(matches!(
		producer.append(&json!({ "n": 2 }), rewound()),
		Err(crate::Error::Net(_))
	));
}

/// A completed log is still readable, so finishing must not end the track the way an abort does.
/// The append that follows fails on the closed track without turning it into a failure.
#[test]
fn appending_after_finish_fails_without_aborting() {
	let (mut producer, _track) = producer_on(Config::default(), compressed());
	producer.append(&json!({ "n": 0 }), key()).unwrap();
	let _finished = producer.clone().finish().unwrap();

	assert!(producer.append(&json!({ "n": 1 }), key()).is_err());
	assert_eq!(drain(consume(producer.consume())), vec![json!({ "n": 0 })]);
}

/// A stream is one group. A publisher that opens a second lost whatever would have completed the
/// first, so the read reports that rather than handing back the remainder as a continuous log.
/// A boundary-only check would never look at the track again while the first group is open, so
/// this parks forever without the eager check. Written by hand because this producer never rolls.
#[test]
fn a_second_group_is_reported_while_the_first_is_open() {
	let track = moq_net::broadcast::Info::new()
		.produce()
		.create_track("test", timed().with_max_age(None))
		.unwrap();

	// Ask for history, so the first group is delivered rather than skipped by the default live
	// join once a newer group exists. The track keeps it fresh with an unlimited max age.
	let subscription = moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::ALL]);
	let subscriber = track.subscribe(subscription);

	// Both groups stay open, the way a publisher writing to two at once leaves them.
	let mut first = track
		.append_group(Frame::new(
			moq_net::Timestamp::from_millis(0).unwrap(),
			br#"{"n":0}"#.as_slice(),
		))
		.unwrap();
	let _second = track
		.append_group(Frame::new(
			moq_net::Timestamp::from_millis(1).unwrap(),
			br#"{"n":1}"#.as_slice(),
		))
		.unwrap();

	let mut consumer = consume(subscriber);
	let waiter = kio::Waiter::noop();

	assert!(matches!(
		consumer.poll_next(&waiter),
		Poll::Ready(Ok(Some(value))) if value.value == json!({ "n": 0 })
	));
	assert!(matches!(
		consumer.poll_next(&waiter),
		Poll::Ready(Err(crate::Error::Rolled))
	));

	// Sticky: a later read must not report the rest of the first group as a whole log.
	first
		.write_frame(Frame::new(
			moq_net::Timestamp::from_millis(0).unwrap(),
			br#"{"n":2}"#.as_slice(),
		))
		.unwrap();
	assert!(matches!(
		consumer.poll_next(&waiter),
		Poll::Ready(Err(crate::Error::Rolled))
	));
}

fn info(compression: moq_net::track::Compression) -> moq_net::track::Info {
	moq_net::track::Info::default().with_compression(compression)
}

fn refused(result: crate::Result<usize>) -> bool {
	matches!(
		result,
		Err(crate::Error::Net(moq_net::Error::Stream(
			moq_net::StreamError::FrameTooLarge
		)))
	)
}

/// A frame limit small enough to pass cheaply, standing in for moq-net's 32 MiB cache.
const BUDGET: u64 = 32 * 1024;

/// A record larger than a frame is refused before anything is written, so the log carries on:
/// the next record lands and decodes.
#[test]
fn an_oversized_record_is_refused_and_the_log_continues() {
	for compression in [moq_net::track::Compression::None, moq_net::track::Compression::Deflate] {
		let (mut producer, track) = producer_on(Config::default(), info(compression));
		producer.set_max_frame_bytes(BUDGET);
		producer.append(&json!({ "n": 0 }), key()).unwrap();

		let oversized = Value::String("x".repeat(BUDGET as usize));
		assert!(
			refused(producer.append(&oversized, key())),
			"compression={compression:?}"
		);

		producer.append(&json!({ "n": 1 }), key()).unwrap();
		let _finished = producer.finish().unwrap();

		assert_eq!(
			drain(consume(track)),
			vec![json!({ "n": 0 }), json!({ "n": 1 })],
			"compression={compression:?}"
		);
	}
}

/// A log has no budget: its one group carries more records than a group once could, and reads
/// back whole.
#[test]
fn a_log_accepts_every_append() {
	for compression in [moq_net::track::Compression::None, moq_net::track::Compression::Deflate] {
		let (mut producer, mut track) = producer_on(Config::default(), info(compression));
		let expected: Vec<_> = (0..10_000).map(|n| json!({ "n": n })).collect();
		for record in &expected {
			producer.append(record, moq_net::Timestamp::unscaled(0)).unwrap();
		}
		let _finished = producer.finish().unwrap();
		assert_eq!(
			track.largest().now_or_never().flatten().map(|position| position.group),
			Some(0)
		);
		assert!(drain(consume(track)) == expected, "compression={compression:?}");
	}
}

use moq_net::frame::Frame;
use std::task::Poll;

use bytes::Bytes;
use serde_json::{Value, json};

use super::*;

/// The next key of a scale-less track, whose writes name their group keys: keys only have to
/// increase, so one counter serves every track a test writes.
fn key() -> moq_net::Timestamp {
	thread_local!(static KEY: std::cell::Cell<u64> = const { std::cell::Cell::new(0) });
	moq_net::Timestamp::unscaled(KEY.with(|key| key.replace(key.get() + 1)))
}

#[test]
fn editing_keeps_the_callers_timestamp_on_commit_and_drop() {
	let (mut producer, _) = producer_on(cfg(true), timed());
	let mut groups = producer.consume();
	let first = moq_net::Timestamp::from_millis(100).unwrap();
	let second = moq_net::Timestamp::from_millis(200).unwrap();
	producer.modify(first).unwrap()["n"] = json!(1);
	let mut edit = producer.modify(second).unwrap();
	edit["n"] = json!(2);
	edit.commit().unwrap();
	let waiter = kio::Waiter::noop();
	let Poll::Ready(Ok(Some(mut group))) = groups.poll_recv_group(&waiter) else {
		panic!("expected the edited snapshot");
	};
	for at in [first, second] {
		let Poll::Ready(Ok(Some(frame))) = group.poll_read_frame(&waiter) else {
			panic!("expected the edited value");
		};
		assert_eq!(frame.timestamp, at);
	}
}

/// A millisecond track: the frames written here carry timestamps.
fn timed() -> moq_net::track::Info {
	moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI)
}

/// A config with or without deltas.
fn cfg(deltas: bool) -> Config {
	Config::default().with_deltas(deltas)
}

/// Snapshots only, within a limit [`oversized`] passes.
fn small() -> Config {
	cfg(false).with_max_group_bytes(1024)
}

fn oversized() -> Value {
	json!("x".repeat(1024))
}

/// A compressed track.
fn compressed() -> moq_net::track::Info {
	moq_net::track::Info::default().with_compression(moq_net::track::Compression::Deflate)
}

fn producer(config: Config) -> (Producer<Value>, moq_net::track::Consumer) {
	producer_on(config, moq_net::track::Info::default())
}

fn producer_on(config: Config, info: moq_net::track::Info) -> (Producer<Value>, moq_net::track::Consumer) {
	let track = moq_net::broadcast::Info::new()
		.produce()
		.create_track("test", info)
		.unwrap();
	let consumer = track.consume();
	(Producer::new(track, config), consumer)
}

/// Drain newest states currently available from a plaintext consumer without blocking.
fn drain(track: moq_net::track::Consumer) -> Vec<Value> {
	drain_with(Consumer::<Value>::new(track, consumer::Config::default()))
}

/// Drain newest states currently available from an already-built consumer without blocking.
fn drain_with(mut consumer: Consumer<Value>) -> Vec<Value> {
	let waiter = kio::Waiter::noop();
	let mut out = Vec::new();
	while let Poll::Ready(Ok(Some(value))) = consumer.poll_latest(&waiter) {
		out.push(value.value);
	}
	out
}

/// A failed snapshot group is that group's gap, whether its publisher gave it up for now or
/// skipped it for good. A snapshot reader only wants the newest value, so it drops the group
/// and takes the replacement.
#[test]
fn a_lost_group_waits_for_its_replacement() {
	for skip in [false, true] {
		let track = moq_net::broadcast::Info::new()
			.produce()
			.create_track("test", timed())
			.unwrap();
		let mut consumer = Consumer::<Value>::new(track.consume(), consumer::Config::default());
		let waiter = kio::Waiter::noop();

		// Group 0 delivers a value, then stays open with the reader parked on its next frame.
		let group = track
			.append_group(Frame::new(moq_net::Timestamp::ZERO, Bytes::from_static(br#"{"a":1}"#)))
			.unwrap();
		assert!(matches!(consumer.poll_latest(&waiter), Poll::Ready(Ok(Some(v))) if v.value == json!({ "a": 1 })));
		assert!(consumer.poll_latest(&waiter).is_pending());

		// The group is lost out from under the reader.
		match skip {
			true => group.skip(),
			false => group.abort(),
		}
		assert!(
			consumer.poll_latest(&waiter).is_pending(),
			"a lost group must not end the reader"
		);

		// The replacement arrives and the reader picks up where the value now lives.
		let _group = track
			.append_group(Frame::new(
				moq_net::Timestamp::from_millis(1).unwrap(),
				Bytes::from_static(br#"{"a":2}"#),
			))
			.unwrap();
		assert!(matches!(consumer.poll_latest(&waiter), Poll::Ready(Ok(Some(v))) if v.value == json!({ "a": 2 })));
	}
}

/// Nothing replaces a lost group once the track is finished, so the reader ends cleanly on the
/// last value it reconstructed instead of reporting the eviction as a failure.
#[test]
fn a_lost_group_on_a_finished_track_ends_cleanly() {
	let track = moq_net::broadcast::Info::new()
		.produce()
		.create_track("test", timed())
		.unwrap();
	let mut consumer = Consumer::<Value>::new(track.consume(), consumer::Config::default());
	let waiter = kio::Waiter::noop();

	let group = track
		.append_group(Frame::new(moq_net::Timestamp::ZERO, Bytes::from_static(br#"{"a":1}"#)))
		.unwrap();
	assert!(matches!(consumer.poll_latest(&waiter), Poll::Ready(Ok(Some(v))) if v.value == json!({ "a": 1 })));

	group.abort();
	let _track = track.finish().unwrap();
	assert!(matches!(consumer.poll_latest(&waiter), Poll::Ready(Ok(None))));
}

/// A frame that fails to decode leaves no base for the rest of its group, so the reader drops
/// that group and resyncs from the next snapshot instead of ending or applying deltas to stale
/// state.
#[test]
fn a_frame_that_fails_to_decode_resyncs_from_the_next_group() {
	let bad: [&'static [u8]; 3] = [br#"{"a":1,"a":2}"#, br#"{"a":"#, b"\"\xff\""];
	let frame = |ms: u64, payload: &'static [u8]| {
		Frame::new(
			moq_net::Timestamp::from_millis(ms).unwrap(),
			Bytes::from_static(payload),
		)
	};
	let waiter = kio::Waiter::noop();
	let read = |consumer: &mut Consumer<Value>, skip: bool| match skip {
		true => consumer.poll_latest(&waiter),
		false => consumer.poll_next(&waiter),
	};
	for payload in bad {
		for skip in [false, true] {
			let track = moq_net::broadcast::Info::new()
				.produce()
				.create_track("test", timed())
				.unwrap();
			let mut consumer = Consumer::<Value>::new(track.consume(), consumer::Config::default());

			// A malformed delta, read frame by frame or caught up through as a backlog.
			let mut group = track.append_group(frame(0, br#"{"keep":true,"n":0}"#)).unwrap();
			if !skip {
				assert!(
					matches!(read(&mut consumer, skip), Poll::Ready(Ok(Some(v))) if v.value == json!({ "keep": true, "n": 0 }))
				);
			}
			group.write_frame(frame(1, payload)).unwrap();
			group.write_frame(frame(2, br#"{"n":1}"#)).unwrap();
			assert!(
				read(&mut consumer, skip).is_pending(),
				"nothing to yield from the group"
			);

			// A malformed snapshot: the delta after it is not applied as a snapshot.
			let mut group = track.append_group(frame(3, payload)).unwrap();
			group.write_frame(frame(4, br#"{"n":2}"#)).unwrap();
			assert!(
				read(&mut consumer, skip).is_pending(),
				"nothing to yield from the group"
			);

			let _group = track.append_group(frame(5, br#"{"n":3}"#)).unwrap();
			assert!(matches!(read(&mut consumer, skip), Poll::Ready(Ok(Some(v))) if v.value == json!({ "n": 3 })));
		}
	}
}

/// A scale-less group presents only at its key, so its end is known as soon as it is written.
#[test]
fn deltas_off_untimed_snapshots_declare_their_end() {
	let (mut producer, track) = producer(cfg(false));
	let at = key();
	producer.update(&json!({ "a": 1 }), at).unwrap();
	let mut group = track.fetch_group(at.value(), None).now_or_never().unwrap().unwrap();
	while group.read_frame().now_or_never().unwrap().unwrap().is_some() {}
	assert_eq!(group.end(), Some(group.start + 1));
}

/// `write_snapshot` closes the previous group and publishes a new one before writing the frame,
/// so rejecting an oversize frame inside `write_frame` would leave an empty newest group behind.
/// A snapshot consumer jumps to the newest, so the last good value would vanish on a failed
/// update.
#[test]
fn a_rejected_update_leaves_the_previous_value_readable() {
	let (mut producer, track) = producer(small());
	producer.update(&json!({ "keep": true }), key()).unwrap();

	assert!(producer.update(&oversized(), key()).is_err());
	let _finished = producer.finish().unwrap();

	// A reader arriving now still finds the last good value, not an empty superseding group.
	assert_eq!(drain(track), vec![json!({ "keep": true })]);
}

/// The frames of `group` received so far: each timestamp and decoded payload.
fn frames(group: &mut moq_net::group::Consumer) -> Vec<(moq_net::Timestamp, Value)> {
	let waiter = kio::Waiter::noop();
	let mut out = Vec::new();
	while let Poll::Ready(Ok(Some(frame))) = group.poll_read_frame(&waiter) {
		out.push((frame.timestamp, serde_json::from_slice(&frame.payload).unwrap()));
	}
	out
}

/// Every group `subscriber` has received so far.
fn groups(subscriber: &mut moq_net::track::Subscriber) -> Vec<moq_net::group::Consumer> {
	let waiter = kio::Waiter::noop();
	let mut out = Vec::new();
	while let Poll::Ready(Ok(Some(group))) = subscriber.poll_recv_group(&waiter) {
		out.push(group);
	}
	out
}

/// A joiner under the ratio reads the open group, and one over it gets the value restated in a
/// fresh group, where the next change rides as a delta.
#[test]
fn a_joiner_over_the_ratio_gets_a_fresh_snapshot() {
	let waiter = kio::Waiter::noop();
	let (mut producer, _track) = producer_on(
		cfg(true),
		moq_net::track::Info::default().with_refresh(moq_net::track::Refresh::default().with_ratio(1)),
	);

	// A 13 byte snapshot and a 7 byte delta: under the ratio.
	producer
		.update(&json!({ "n": 0, "p": 0 }), moq_net::Timestamp::unscaled(0))
		.unwrap();
	producer
		.update(&json!({ "n": 1, "p": 0 }), moq_net::Timestamp::unscaled(1))
		.unwrap();
	let _early = producer.consume();
	assert!(producer.poll_refresh(&waiter).is_pending(), "a join under the ratio");

	// A second delta takes the group past it, and the next join asks for a fresh one.
	producer
		.update(&json!({ "n": 2, "p": 0 }), moq_net::Timestamp::unscaled(2))
		.unwrap();
	assert!(producer.poll_refresh(&waiter).is_pending(), "no join, no refresh");
	let mut late = producer.consume();
	assert!(matches!(producer.poll_refresh(&waiter), Poll::Ready(Ok(()))));
	assert!(producer.poll_refresh(&waiter).is_pending(), "answered once");

	let mut fresh = groups(&mut late).pop().expect("the fresh group");
	// Restated at the newest key written, and a later delta rides in it under its key.
	let restated = moq_net::Timestamp::unscaled(2);
	assert_eq!(fresh.start, 2);
	assert_eq!(frames(&mut fresh), vec![(restated, json!({ "n": 2, "p": 0 }))]);

	producer
		.update(&json!({ "n": 3, "p": 0 }), moq_net::Timestamp::unscaled(3))
		.unwrap();
	assert_eq!(frames(&mut fresh), vec![(restated, json!({ "n": 3 }))]);
}

/// A timed refresh starts one track tick past the last edit.
#[test]
fn a_refresh_starts_after_the_newest_timestamp() {
	let ms = |n| moq_net::Timestamp::from_millis(n).unwrap();
	let (mut producer, _track) = producer_on(
		cfg(true),
		timed().with_refresh(moq_net::track::Refresh::default().with_ratio(1)),
	);
	producer.update(&json!({ "n": 0 }), ms(100)).unwrap();
	for n in 1..=3 {
		producer.update(&json!({ "n": n }), ms(100 + n)).unwrap();
	}

	let mut late = producer.consume();
	assert!(matches!(
		producer.poll_refresh(&kio::Waiter::noop()),
		Poll::Ready(Ok(()))
	));
	let mut fresh = groups(&mut late).pop().expect("the fresh group");
	assert_eq!(fresh.start, 104);
	assert_eq!(frames(&mut fresh), vec![(ms(104), json!({ "n": 3 }))]);
}

/// A group's timestamps never decrease, so an update below the newest one is refused.
#[test]
fn an_update_below_the_newest_is_refused() {
	let ms = |n| moq_net::Timestamp::from_millis(n).unwrap();
	let (mut producer, _track) = producer_on(cfg(true), timed());
	producer.update(&json!({ "n": 0 }), ms(130)).unwrap();
	assert!(producer.update(&json!({ "n": 1 }), ms(110)).is_err());
	producer.update(&json!({ "n": 2 }), ms(140)).unwrap();
}

/// A refresh restates the last value written, never one whose update was rejected, and the next
/// update rides as a delta against it.
#[test]
fn a_refresh_after_a_rejected_update_restates_the_last_written_value() {
	let ms = |n| moq_net::Timestamp::from_millis(n).unwrap();
	let (mut producer, track) = producer_on(
		cfg(true),
		timed().with_refresh(moq_net::track::Refresh::default().with_ratio(1)),
	);
	for n in 0..=3 {
		producer.update(&json!({ "n": n }), ms(100 + n)).unwrap();
	}

	// Unscaled on a timed track, so the frame is rejected before it reaches a group.
	assert!(matches!(
		producer.update(&json!({ "n": 99 }), key()),
		Err(crate::Error::Net(moq_net::Error::Stream(
			moq_net::StreamError::TimestampMismatch
		)))
	));

	let mut late = producer.consume();
	assert!(matches!(
		producer.poll_refresh(&kio::Waiter::noop()),
		Poll::Ready(Ok(()))
	));
	let mut fresh = groups(&mut late).pop().expect("the fresh group");
	assert_eq!(fresh.start, 104);
	assert_eq!(frames(&mut fresh), vec![(ms(104), json!({ "n": 3 }))]);

	producer.update(&json!({ "n": 4 }), ms(104)).unwrap();
	let _finished = producer.finish().unwrap();
	assert_eq!(drain(track).last(), Some(&json!({ "n": 4 })));
}

/// Without a ratio on the track, no join asks for a group, however large the deltas grow.
#[test]
fn no_ratio_never_refreshes() {
	let (mut producer, _track) = producer(cfg(true));
	for n in 0..=10 {
		producer.update(&json!({ "n": n }), key()).unwrap();
	}
	let _late = producer.consume();
	assert!(producer.poll_refresh(&kio::Waiter::noop()).is_pending());
}

/// `refresh` resolves on a join over the ratio and errors once the track closes.
#[test]
fn refresh_resolves_on_a_join_and_errors_on_close() {
	let (mut producer, _track) = producer_on(
		cfg(true),
		moq_net::track::Info::default().with_refresh(moq_net::track::Refresh::default().with_ratio(1)),
	);
	producer.update(&json!({ "n": 0 }), key()).unwrap();
	producer.update(&json!({ "n": 1 }), key()).unwrap();
	producer.update(&json!({ "n": 2 }), key()).unwrap();

	let mut refresh = Box::pin(producer.refresh());
	assert!(refresh.as_mut().now_or_never().is_none());
	let _late = producer.consume();
	assert!(matches!(refresh.now_or_never(), Some(Ok(()))));

	// A clone finishes, so the shared state refuses this handle's refresh.
	let _finished = producer.clone().finish().unwrap();
	assert!(matches!(producer.refresh().now_or_never(), Some(Err(_))));
}

/// A refresh waiting for the first update ends once a clone finishes the track.
#[test]
fn a_refresh_before_the_first_update_ends_with_the_track() {
	let (producer, _track) = producer_on(
		cfg(true),
		moq_net::track::Info::default().with_refresh(moq_net::track::Refresh::default().with_ratio(1)),
	);
	let (waiter, flag) = crate::refresh::flagged();
	assert!(producer.poll_refresh(&waiter).is_pending());
	let _finished = producer.clone().finish().unwrap();
	assert!(flag.take(), "the finish wakes it");
	assert!(matches!(producer.poll_refresh(&waiter), std::task::Poll::Ready(Err(_))));
}

#[test]
fn modify_refuses_a_value_of_another_shape() {
	// A published value that does not deserialize as `T` fails the edit instead of seeding a
	// default and publishing a value with every other field dropped.
	#[derive(serde::Deserialize, Default, PartialEq, Debug)]
	struct Doc {
		count: u32,
	}

	// Serializes to a shape its own `Deserialize` refuses, the way a schema drift does.
	impl serde::Serialize for Doc {
		fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
			json!({ "count": self.count.to_string(), "other": 1 }).serialize(serializer)
		}
	}

	let track = moq_net::broadcast::Info::new()
		.produce()
		.create_track("test", moq_net::track::Info::default())
		.unwrap();
	let consumer = Consumer::<Value>::new(track.consume(), consumer::Config::default());
	let mut producer = Producer::<Doc>::new(track, Config::default());
	producer.update(&Doc { count: 1 }, key()).unwrap();

	assert!(matches!(producer.modify(key()), Err(crate::Error::Json(_))));

	// The refused edit published nothing after the original value.
	let _finished = producer.finish().unwrap();
	assert_eq!(drain_with(consumer), vec![json!({ "count": "1", "other": 1 })]);
}

/// An end declared ahead of the live edge still admits the edit below it, and refuses the one
/// that would cross it.
#[test]
fn modify_admits_an_edit_below_a_declared_end() {
	let mut track = moq_net::broadcast::Info::new()
		.produce()
		.create_track("test", moq_net::track::Info::default())
		.unwrap();
	let mut producer = Producer::<Value>::new(track.clone(), cfg(false));
	producer.update(&json!({ "a": 1 }), key()).unwrap();
	track.finish_at(moq_net::track::Position::group(2)).unwrap();

	producer.modify(key()).unwrap()["a"] = json!(2);
	assert!(matches!(
		producer.modify(key()),
		Err(crate::Error::Net(moq_net::Error::Closed))
	));
}

/// Once this producer finished, it refuses edits even below an end another handle declared
/// further on, rather than opening a group nothing would finish.
#[test]
fn a_finished_producer_refuses_edits_below_a_declared_end() {
	let mut track = moq_net::broadcast::Info::new()
		.produce()
		.create_track("test", moq_net::track::Info::default())
		.unwrap();
	let mut producer = Producer::<Value>::new(track.clone(), cfg(false));
	producer.update(&json!({ "a": 1 }), key()).unwrap();
	track.finish_at(moq_net::track::Position::group(10)).unwrap();
	let _finished = producer.clone().finish().unwrap();

	assert!(matches!(
		producer.update(&json!({ "a": 2 }), key()),
		Err(crate::Error::Net(moq_net::Error::Closed))
	));
	assert!(matches!(
		producer.modify(key()),
		Err(crate::Error::Net(moq_net::Error::Closed))
	));
}

#[test]
fn mutate_composes_independent_owners() {
	// The closure form of the guard: the JS `Producer.mutate` rules, in Rust.
	#[derive(serde::Serialize, serde::Deserialize, Default, PartialEq, Debug)]
	struct Doc {
		#[serde(skip_serializing_if = "Option::is_none")]
		video: Option<String>,
		#[serde(skip_serializing_if = "Option::is_none")]
		scte35: Option<u32>,
	}

	let track = moq_net::broadcast::Info::new()
		.produce()
		.create_track("test", moq_net::track::Info::default())
		.unwrap();
	let mut raw = track.subscribe(None);
	let mut consumer = Consumer::<Doc>::new(track.consume(), consumer::Config::default());
	let mut producer = Producer::<Doc>::new(track, cfg(false));

	producer
		.mutate(|doc| doc.video = Some("v1".to_string()), key())
		.unwrap();

	// The second owner starts from the latest value and adds its own field without clobbering.
	producer.mutate(|doc| doc.scte35 = Some(42), key()).unwrap();

	// A closure that changes nothing publishes nothing: deltas are off, so each publish would
	// otherwise open a group of its own.
	producer.mutate(|_| {}, key()).unwrap();
	assert_eq!(
		raw.largest().now_or_never().flatten().map(|position| position.group),
		Some(1)
	);

	let _finished = producer.finish().unwrap();

	let waiter = kio::Waiter::noop();
	let mut last = None;
	while let Poll::Ready(Ok(Some(value))) = consumer.poll_latest(&waiter) {
		last = Some(value.value);
	}
	assert_eq!(
		last.unwrap(),
		Doc {
			video: Some("v1".to_string()),
			scte35: Some(42),
		}
	);
}

#[test]
fn a_dropped_failed_edit_stops_the_producer() {
	let (mut producer, track) = producer(small());
	producer.update(&json!({ "keep": true }), key()).unwrap();
	let mut subscriber = track.subscribe(None).now_or_never().unwrap().unwrap().ordered();

	*producer.modify(key()).unwrap() = oversized();

	// The publisher learns the cause at its next edit. The failure released the track, so the
	// consumer drains the snapshot that finished and then ends, rather than waiting on a
	// producer that will never publish again. The helper's broadcast is already gone, so the
	// reader looks for another route.
	assert!(matches!(
		producer.modify(key()),
		Err(crate::Error::Net(moq_net::Error::Stream(
			moq_net::StreamError::FrameTooLarge
		)))
	));
	assert!(matches!(
		subscriber.poll_next_group(&kio::Waiter::noop()),
		Poll::Ready(Ok(Some(_)))
	));
	let end = subscriber.poll_next_group(&kio::Waiter::noop());
	assert!(
		matches!(
			end,
			Poll::Ready(Err(moq_net::Error::Stream(moq_net::StreamError::Unroutable)))
		),
		"{:?}",
		end.map(|end| end.map(|group| group.map(|_| ())))
	);

	// What the producer still answers reports the released track: a late subscriber reads it as
	// the first reader did.
	assert!(producer.demand().closed().now_or_never().is_some());
	let mut late = producer.consume();
	assert!(matches!(
		late.poll_recv_group(&kio::Waiter::noop()),
		Poll::Ready(Ok(Some(_)))
	));
	assert!(matches!(
		late.poll_recv_group(&kio::Waiter::noop()),
		Poll::Ready(Err(moq_net::Error::Stream(moq_net::StreamError::Unroutable)))
	));
}

#[test]
fn a_failed_commit_leaves_the_track_open() {
	let (mut producer, track) = producer(small());
	producer.update(&json!({ "keep": true }), key()).unwrap();

	let mut guard = producer.modify(key()).unwrap();
	*guard = oversized();
	assert!(matches!(
		guard.commit(),
		Err(crate::Error::Net(moq_net::Error::Stream(
			moq_net::StreamError::FrameTooLarge
		)))
	));

	// The caller got the error, so the track stays usable for a smaller value.
	*producer.modify(key()).unwrap() = json!({ "keep": false });
	let _finished = producer.finish().unwrap();
	assert_eq!(drain(track).last().unwrap(), &json!({ "keep": false }));
}

#[test]
fn a_panicking_edit_does_not_publish() {
	let (mut producer, mut track) = producer(cfg(false));
	producer
		.update(&json!({ "a": 1 }), moq_net::Timestamp::unscaled(0))
		.unwrap();

	let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
		let mut guard = producer.modify(moq_net::Timestamp::unscaled(1)).unwrap();
		*guard = json!({ "a": 2 });
		panic!("torn edit");
	}));
	assert!(panicked.is_err());

	// A discarded edit is not a publish failure, so the track is still open for the next one, at
	// the key the torn edit would have taken had it published.
	*producer.modify(moq_net::Timestamp::unscaled(1)).unwrap() = json!({ "a": 3 });
	let _finished = producer.finish().unwrap();
	assert_eq!(
		track.largest().now_or_never().flatten().map(|position| position.group),
		Some(1),
		"the torn edit took a group"
	);
	assert_eq!(drain(track).last().unwrap(), &json!({ "a": 3 }));
}

/// A guard a cleanup `Drop` opens while a panic unwinds holds a whole edit, so it publishes.
#[test]
fn an_edit_opened_while_unwinding_publishes() {
	let (mut producer, track) = producer(cfg(false));
	producer
		.update(&json!({ "live": true }), moq_net::Timestamp::unscaled(0))
		.unwrap();

	struct Cleanup(Producer<serde_json::Value>);
	impl Drop for Cleanup {
		fn drop(&mut self) {
			*self.0.modify(moq_net::Timestamp::unscaled(1)).unwrap() = json!({ "live": false });
		}
	}
	let cleanup = Cleanup(producer.clone());
	let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
		let _cleanup = cleanup;
		panic!("the task failed");
	}));
	assert!(panicked.is_err());

	let _finished = producer.finish().unwrap();
	assert_eq!(drain(track).last().unwrap(), &json!({ "live": false }));
}

/// A rejected edit never reached the wire, so the next `modify` starts from the last value that
/// did: neither erased (every other field dropped) nor carrying the rejected edit, which would
/// fail again, or publish something its owner was told failed, under whoever edits next.
#[test]
fn a_rejected_edit_leaves_modify_at_the_last_written_value() {
	let ms = |n| moq_net::Timestamp::from_millis(n).unwrap();
	let (mut producer, _track) = producer_on(cfg(true), timed());
	producer
		.mutate(|value| *value = json!({ "video": "v1" }), ms(100))
		.unwrap();

	// Unscaled on a timed track, so the frame is rejected before it reaches a group.
	assert!(matches!(
		producer.mutate(|value| value["scte35"] = json!(42), key()),
		Err(crate::Error::Net(moq_net::Error::Stream(
			moq_net::StreamError::TimestampMismatch
		)))
	));

	let guard = producer.modify(ms(101)).unwrap();
	assert_eq!(*guard, json!({ "video": "v1" }));
}

/// A timed track whose newest group starts at ten seconds, so a group a frame at [`rewound`]
/// would open is refused for starting before it.
fn rejecting_track() -> moq_net::track::Producer {
	let track = moq_net::broadcast::Info::new()
		.produce()
		.create_track("test", timed())
		.unwrap();
	track
		.append_group(Frame::new(
			moq_net::Timestamp::from_millis(10_000).unwrap(),
			bytes::Bytes::from_static(b"{}"),
		))
		.unwrap()
		.finish()
		.unwrap();
	track
}

/// Before [`rejecting_track`]'s newest group, so a group opened at it is refused.
fn rewound() -> moq_net::Timestamp {
	moq_net::Timestamp::from_millis(1_000).unwrap()
}

/// A refused snapshot leaves no group behind for a subscriber to advance into and wait on.
#[test]
fn a_rejected_snapshot_publishes_no_group() {
	let track = rejecting_track();
	let mut subscriber = track.subscribe(None).ordered();
	let mut producer = Producer::<Value>::new(track, cfg(false));

	assert!(matches!(
		producer.update(&json!({ "a": 1 }), rewound()),
		Err(crate::Error::Net(_))
	));

	let waiter = kio::Waiter::noop();
	let Poll::Ready(Ok(Some(group))) = subscriber.poll_next_group(&waiter) else {
		panic!("the track's own group is there");
	};
	assert_eq!(group.start, 10_000);
	assert!(
		subscriber.poll_next_group(&waiter).is_pending(),
		"the refused snapshot published nothing"
	);
}

#[test]
fn open_group_pends_after_track_finish() {
	// A group appended before the track finishes may still deliver frames, so the consumer must
	// keep waiting on it rather than ending the stream. Regression for the backlog-collapse poll.
	let track = moq_net::broadcast::Info::new()
		.produce()
		.create_track("test", timed())
		.unwrap();
	let group = track
		.append_group(Frame::new(
			moq_net::Timestamp::ZERO,
			Bytes::from(serde_json::to_vec(&json!({ "a": 1 })).unwrap()),
		))
		.unwrap();
	let mut consumer = Consumer::<Value>::new(track.consume(), consumer::Config::default());
	let _track = track.finish().unwrap();
	let waiter = kio::Waiter::noop();

	match consumer.poll_latest(&waiter) {
		Poll::Ready(Ok(Some(value))) => assert_eq!(value.value, json!({ "a": 1 })),
		other => panic!("expected the catalog value, got {other:?}"),
	}
	// Track is finished but its group is still open: pending, not end-of-stream.
	assert!(matches!(consumer.poll_latest(&waiter), Poll::Pending));

	group.finish().unwrap();
	assert!(matches!(consumer.poll_latest(&waiter), Poll::Ready(Ok(None))));
}

/// A track of `info` driven by a script of updates and cuts reaches this newest group, and a late
/// joiner reads only the newest value.
#[test]
fn a_late_joiner_reads_the_newest_value_of_the_newest_group() {
	// `None` cuts.
	let cases: [(&str, bool, &[Option<u64>], u64); 8] = [
		("deltas share a group", true, &[Some(1), Some(2), Some(3)], 0),
		("each snapshot has its own", false, &[Some(1), Some(2)], 1),
		("an unchanged value writes nothing", true, &[Some(1), Some(1)], 0),
		("a cut opens no group itself", true, &[Some(1), None], 0),
		(
			"a cut rolls the next update",
			true,
			&[Some(1), Some(2), None, Some(3)],
			2,
		),
		("a cut restates an unchanged value", true, &[Some(1), None, Some(1)], 1),
		(
			"cuts are idempotent",
			true,
			&[None, None, Some(1), None, None, Some(2)],
			1,
		),
		("a cut is inert without deltas", false, &[Some(1), None, Some(2)], 1),
	];
	for (name, deltas, script, group) in cases {
		for info in [moq_net::track::Info::default(), compressed()] {
			let (mut producer, mut track) = producer_on(cfg(deltas), info);
			// Each update is at the next key.
			let (mut at, mut last) = (0, 0);
			for step in script {
				let Some(n) = step else {
					producer.cut().unwrap();
					continue;
				};
				producer
					.update(&json!({ "n": n }), moq_net::Timestamp::unscaled(at))
					.unwrap();
				at += 1;
				last = *n;
			}
			let _finished = producer.finish().unwrap();
			let largest = track.largest().now_or_never().flatten().map(|position| position.group);
			assert_eq!(largest, Some(group), "{name}");
			assert_eq!(drain(track), [json!({ "n": last })], "{name}");
		}
	}
}

/// A timestamp of another scale than the track's, or one its scale can't hold, is refused before
/// a replacement group is published, so the last value stays readable.
#[test]
fn a_timed_track_refuses_a_timestamp_it_cannot_carry() {
	let huge = moq_net::Timestamp::from_scale((1 << 61) - 1, 1).unwrap();
	for (deltas, at) in [(false, key()), (true, key()), (false, huge), (true, huge)] {
		let (mut producer, track) = producer_on(cfg(deltas), timed());
		let good = moq_net::Timestamp::from_millis(100).unwrap();
		producer.update(&json!({ "n": 1 }), good).unwrap();
		assert!(matches!(
			producer.update(&json!({ "n": 2 }), at),
			Err(crate::Error::Net(moq_net::Error::Stream(
				moq_net::StreamError::TimestampMismatch
			)))
		));
		let _finished = producer.finish().unwrap();
		assert_eq!(drain(track), vec![json!({ "n": 1 })], "deltas={deltas} at={at:?}");
	}
}

/// Finishing takes the open group with it, so the encoder must stop emitting deltas into a group
/// that no longer exists. A later update has to surface the closed track as an error rather than
/// writing a delta with nowhere to put it.
#[test]
fn update_after_finish_errors_instead_of_panicking() {
	let (mut producer, _track) = producer(cfg(true));
	producer.update(&json!({ "a": 1 }), key()).unwrap();
	producer.update(&json!({ "a": 2 }), key()).unwrap(); // a delta, so a group is open
	let _finished = producer.clone().finish().unwrap();

	assert!(matches!(
		producer.update(&json!({ "a": 3 }), key()),
		Err(crate::Error::Net(_))
	));
}

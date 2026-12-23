//! Lossy latest-value JSON publishing over [`moq-net`](moq_net) tracks.
//!
//! One value updated over time. `Consumer::next` yields each state with its frame timestamp,
//! in order, skipping every group a newer one supersedes; `Consumer::latest` skips to the
//! newest state. Superseded groups are lost, so use [`stream`](crate::stream) when every
//! record must survive, or [`window`](crate::window) for a bounded recent history.
//!
//! On the wire the value is published as a series of groups, where each group is
//! self-contained: its first frame is a full snapshot and any following frames are
//! [RFC 7396](https://www.rfc-editor.org/rfc/rfc7396.html) JSON Merge Patch deltas applied in
//! order. Every group starts independently, so a reader can resynchronize after skipping
//! superseded groups without needing earlier deltas.
//!
//! [`Config::deltas`] turns deltas off, so every change is a fresh snapshot group, matching a plain
//! "one JSON blob per group" track.
//!
//! # Refresh
//!
//! A group of deltas grows until a joiner wants a fresh one. A track created with a
//! [`refresh`](moq_net::track::Info::refresh) ratio asks for one when a subscriber joins while the
//! open group's deltas outweigh that ratio times its snapshot. The joiner still reads the cached
//! group meanwhile: the ratio limits how often groups roll, not what a joiner downloads.
//! [`Producer::poll_refresh`] answers by restating the value as a snapshot in
//! a new group; [`Encoder::snapshot`] does the same for a caller that owns the track. Without a ratio,
//! or behind a relay that cannot forward the ask, a group runs to the encoder's frame and byte caps.
//!
//! A caller can also roll a group for its own reasons with [`Producer::cut`]: it closes the open
//! group and leaves the next update to open the replacement with a full snapshot, so the deltas
//! already written stop being provisional without publishing an empty group.
//!
//! # Choosing a layer
//!
//! [`Producer`] and [`Consumer`] own a track: hand one a
//! [`track::Producer`](moq_net::track::Producer) and it manages the groups for you.
//!
//! [`Encoder`] and [`Decoder`] are the same logic without the track. The encoder turns values into
//! [`Encoded`] frame payloads and says where the group boundaries fall; the decoder reconstructs a
//! value from those payloads. Reach for them when something else is already in charge of the track,
//! for example a `moq_mux::container::Producer` also managing a timeline and a catalog estimate.
//! [`Encoded::keyframe`] maps straight onto `moq_mux::container::Frame::keyframe`.
//!
//! Encoding advances state that the frame's consumers depend on, so [`Encoder::update`] hands back a
//! [`Pending`] the caller commits once the write succeeds. Dropping it uncommitted resynchronizes
//! the encoder, which keeps a frame that never reached the wire from desyncing the stream.

pub mod consumer;
#[cfg(test)]
use futures::FutureExt;
mod decoder;
mod encoder;
pub mod producer;
#[cfg(test)]
mod rollover;

pub use consumer::{Consumer, Delay};
pub use decoder::Decoder;
pub use encoder::{Config, Encoded, Encoder, Pending};
pub use producer::{Finished, Guard, Producer};

#[cfg(test)]
mod test {
	use moq_net::frame::Frame;
	use std::task::Poll;

	use bytes::Bytes;
	use serde_json::{Value, json};

	use super::encoder::MAX_DELTA_FRAMES;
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

	#[test]
	fn an_unscaled_edit_timestamp_is_refused_on_a_timed_track() {
		let (mut producer, _) = producer_on(cfg(false), timed());
		let mut edit = producer.modify(key()).unwrap();
		edit["n"] = json!(1);
		assert!(matches!(
			edit.commit(),
			Err(crate::Error::Net(moq_net::Error::Stream(
				moq_net::StreamError::TimestampMismatch
			)))
		));
		let at = moq_net::Timestamp::from_millis(100).unwrap();
		producer.mutate(|value| value["n"] = json!(2), at).unwrap();
		let waiter = kio::Waiter::noop();
		let mut groups = producer.consume();
		let Poll::Ready(Ok(Some(mut group))) = groups.poll_recv_group(&waiter) else {
			panic!("expected the subsequent explicit publish");
		};
		let Poll::Ready(Ok(Some(frame))) = group.poll_read_frame(&waiter) else {
			panic!("expected a timed frame");
		};
		assert_eq!(frame.timestamp, at);
	}

	/// A clock that repeats, or steps back between the open group's start and its last delta, still
	/// lands where a delta or a snapshot is taken.
	#[test]
	fn a_clock_stamp_passes_the_last_edit() {
		let at = |ms| moq_net::Timestamp::from_millis(ms).unwrap();
		for deltas in [false, true] {
			let (mut producer, track) = producer_on(cfg(deltas), timed());
			for (n, clock, stamped) in [(1, 100, 100), (2, 110, 110), (3, 110, 111), (4, 105, 112)] {
				let stamp = producer.at_or_after(at(clock)).unwrap();
				assert_eq!(stamp, at(stamped), "deltas={deltas}");
				producer.update(&json!({ "n": n }), stamp).unwrap();
			}
			// A snapshot has to pass the last delta, where a delta could have shared its tick.
			producer.cut().unwrap();
			let stamp = producer.at_or_after(at(105)).unwrap();
			producer.update(&json!({ "n": 5 }), stamp).unwrap();
			assert_eq!(stamp, at(113));
			let _finished = producer.finish().unwrap();
			assert_eq!(drain(track).last(), Some(&json!({ "n": 5 })), "deltas={deltas}");
		}
	}

	/// Refused before a replacement group is published, so the last value stays readable.
	#[test]
	fn a_timed_track_refuses_a_bare_publish() {
		for deltas in [false, true] {
			let (mut producer, track) = producer_on(cfg(deltas), timed());
			let at = moq_net::Timestamp::from_millis(100).unwrap();
			producer.update(&json!({ "n": 1 }), at).unwrap();
			assert!(matches!(
				producer.update(&json!({ "n": 2 }), key()),
				Err(crate::Error::Net(moq_net::Error::Stream(
					moq_net::StreamError::TimestampMismatch
				)))
			));
			let _finished = producer.finish().unwrap();
			assert_eq!(drain(track), vec![json!({ "n": 1 })], "deltas={deltas}");
		}
	}

	/// A timestamp the track's millisecond scale can't hold is refused before a replacement group
	/// is published, so the last value stays readable.
	#[test]
	fn a_timed_track_refuses_an_unconvertible_timestamp() {
		let huge = moq_net::Timestamp::from_scale((1 << 61) - 1, 1).unwrap();
		for deltas in [false, true] {
			let (mut producer, track) = producer_on(cfg(deltas), timed());
			let at = moq_net::Timestamp::from_millis(100).unwrap();
			producer.update(&json!({ "n": 1 }), at).unwrap();
			assert!(matches!(
				producer.update(&json!({ "n": 2 }), huge),
				Err(crate::Error::Net(moq_net::Error::Stream(
					moq_net::StreamError::TimestampMismatch
				)))
			));
			let _finished = producer.finish().unwrap();
			assert_eq!(drain(track), vec![json!({ "n": 1 })], "deltas={deltas}");
		}
	}

	#[test]
	fn a_bare_publish_stays_untimed() {
		let track = moq_net::broadcast::Info::new()
			.produce()
			.create_track("untimed", moq_net::track::Info::default())
			.unwrap();
		let mut groups = track.subscribe(None);
		let mut producer = Producer::new(track, Config::default());
		producer.update(&json!({ "n": 1 }), key()).unwrap();
		let waiter = kio::Waiter::noop();
		let Poll::Ready(Ok(Some(mut group))) = groups.poll_recv_group(&waiter) else {
			panic!("expected an untimed group");
		};
		let Poll::Ready(Ok(Some(frame))) = group.poll_read_frame(&waiter) else {
			panic!("expected an untimed frame");
		};
		assert_eq!(frame.timestamp.scale(), None);
	}

	/// A millisecond track: the frames written here carry timestamps.
	fn timed() -> moq_net::track::Info {
		moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI)
	}

	/// A config with or without deltas.
	fn cfg(deltas: bool) -> Config {
		Config::default().with_deltas(deltas)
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

	/// Demand follows the track's subscribers, so a producer can idle while nobody is watching.
	#[test]
	fn demand_follows_subscribers() {
		let (producer, _track) = producer(Config::default());
		let demand = producer.demand();
		assert!(!demand.wanted());

		let _consumer = producer.consume();
		assert!(demand.wanted());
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

	#[test]
	fn next_preserves_intermediate_states() {
		let (mut producer, track) = producer(cfg(true));
		for n in [1, 2, 3] {
			producer
				.update(
					&json!({ "padding": "same-long-value-so-deltas-stay-in-one-group", "n": n }),
					key(),
				)
				.unwrap();
		}
		let _finished = producer.finish().unwrap();
		let mut consumer = Consumer::<Value>::new(track, consumer::Config::default());
		let mut values = Vec::new();
		while let Poll::Ready(Ok(Some(value))) = consumer.poll_next(&kio::Waiter::noop()) {
			assert_eq!(value.at.scale(), None);
			values.push(value.value["n"].as_u64().unwrap());
		}
		assert_eq!(values, vec![1, 2, 3]);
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

	#[test]
	fn a_cut_makes_the_next_update_a_snapshot_group() {
		let (mut producer, mut track) = producer(cfg(true));
		producer
			.update(&json!({ "a": 1, "b": 1 }), moq_net::Timestamp::unscaled(0))
			.unwrap();
		producer
			.update(&json!({ "a": 1, "b": 2 }), moq_net::Timestamp::unscaled(1))
			.unwrap();
		producer.cut().unwrap();
		producer
			.update(&json!({ "a": 1, "b": 3 }), moq_net::Timestamp::unscaled(2))
			.unwrap();
		let _finished = producer.finish().unwrap();

		// The ratio would have kept every update in one group; the cut rolled it anyway. A consumer
		// joining at the new group reads the whole value from its first frame, with none of the deltas
		// that preceded the cut.
		assert_eq!(
			track.largest().now_or_never().flatten().map(|position| position.group),
			Some(2)
		);
		assert_eq!(drain(track).last().unwrap(), &json!({ "a": 1, "b": 3 }));
	}

	#[test]
	fn a_cut_republishes_an_unchanged_value() {
		let (mut producer, mut track) = producer(cfg(true));
		producer.update(&json!({ "a": 1 }), key()).unwrap();
		producer.cut().unwrap();

		// An unchanged value normally writes nothing. After a cut it must still open the replacement
		// group, or the value would only exist in a group no new consumer reads.
		producer.update(&json!({ "a": 1 }), key()).unwrap();
		let _finished = producer.finish().unwrap();

		assert_eq!(
			track.largest().now_or_never().flatten().map(|position| position.group),
			Some(1)
		);
		assert_eq!(drain(track), vec![json!({ "a": 1 })]);
	}

	#[test]
	fn a_cut_opens_no_replacement_group() {
		let (mut producer, mut track) = producer(cfg(true));
		producer.update(&json!({ "a": 1 }), key()).unwrap();
		producer.cut().unwrap();
		let _finished = producer.finish().unwrap();

		// Cutting closes the open group and stops there: no empty group for a consumer to advance into
		// and wait on.
		assert_eq!(
			track.largest().now_or_never().flatten().map(|position| position.group),
			Some(0)
		);
		assert_eq!(drain(track), vec![json!({ "a": 1 })]);
	}

	#[test]
	fn a_cut_is_idempotent() {
		let (mut producer, mut track) = producer(cfg(true));

		// Nothing published yet, so there is no group to cut.
		producer.cut().unwrap();
		producer.cut().unwrap();
		producer.update(&json!({ "a": 1 }), key()).unwrap();
		assert_eq!(
			track.largest().now_or_never().flatten().map(|position| position.group),
			Some(0)
		);

		// And a repeated cut rolls once, not once per call.
		producer.cut().unwrap();
		producer.cut().unwrap();
		producer.update(&json!({ "a": 2 }), key()).unwrap();
		let _finished = producer.finish().unwrap();

		assert_eq!(
			track.largest().now_or_never().flatten().map(|position| position.group),
			Some(1)
		);
		assert_eq!(drain(track), vec![json!({ "a": 2 })]);
	}

	#[test]
	fn a_cut_is_inert_without_deltas() {
		let (mut producer, mut track) = producer(cfg(false));
		producer.update(&json!({ "a": 1 }), key()).unwrap();

		// With deltas off every frame already closes its own group, so there is never one to cut.
		producer.cut().unwrap();
		producer.update(&json!({ "a": 2 }), key()).unwrap();
		let _finished = producer.finish().unwrap();

		assert_eq!(
			track.largest().now_or_never().flatten().map(|position| position.group),
			Some(1)
		);
		assert_eq!(drain(track), vec![json!({ "a": 2 })]);
	}

	#[test]
	fn deltas_off_snapshot_per_group() {
		let (mut producer, mut track) = producer(cfg(false));
		producer.update(&json!({ "a": 1 }), key()).unwrap();
		producer.update(&json!({ "a": 2 }), key()).unwrap();
		let _finished = producer.finish().unwrap();

		// Two updates => two groups, each a full snapshot. A consumer that joins after both
		// exist only sees the latest, like the existing catalog consumer.
		assert_eq!(
			track.largest().now_or_never().flatten().map(|position| position.group),
			Some(1)
		);
		assert_eq!(drain(track), vec![json!({ "a": 2 })]);
	}

	#[test]
	fn live_consumer_sees_each_update() {
		let (mut producer, track) = producer(Config::default());
		let mut consumer = Consumer::<Value>::new(track, consumer::Config::default());
		let waiter = kio::Waiter::noop();

		for n in 1..=3 {
			producer.update(&json!({ "a": n }), key()).unwrap();
			match consumer.poll_latest(&waiter) {
				Poll::Ready(Ok(Some(value))) => assert_eq!(value.value, json!({ "a": n })),
				other => panic!("expected value, got {other:?}"),
			}
		}
	}

	/// `write_snapshot` closes the previous group and publishes a new one before writing the frame,
	/// so rejecting an oversize frame inside `write_frame` would leave an empty newest group behind.
	/// A snapshot consumer jumps to the newest, so the last good value would vanish on a failed
	/// update.
	#[test]
	fn a_rejected_update_leaves_the_previous_value_readable() {
		let (mut producer, track) = producer(cfg(false));
		producer.update(&json!({ "keep": true }), key()).unwrap();

		// Serializes past the group cache limit, so the frame cannot be published.
		let oversized = json!({ "big": "x".repeat(crate::MAX_GROUP_BYTES as usize + 1) });
		assert!(producer.update(&oversized, key()).is_err());
		let _finished = producer.finish().unwrap();

		// A reader arriving now still finds the last good value, not an empty superseding group.
		assert_eq!(drain(track), vec![json!({ "keep": true })]);
	}

	#[test]
	fn unchanged_value_writes_nothing() {
		let (mut producer, mut track) = producer(Config::default());
		assert_eq!(producer.update(&json!({ "a": 1 }), key()).unwrap(), Some(7));
		assert_eq!(
			producer.update(&json!({ "a": 1 }), key()).unwrap(),
			None,
			"an unchanged value reports that nothing was written"
		);
		let _finished = producer.finish().unwrap();

		assert_eq!(
			track.largest().now_or_never().flatten().map(|position| position.group),
			Some(0)
		);
		assert_eq!(drain(track), vec![json!({ "a": 1 })]);
	}

	/// A stamped value is written at its capture time, snapshot and delta alike, and the returned
	/// size is the encoded frame.
	#[test]
	fn a_stamped_update_writes_its_capture_time() {
		let (mut producer, _track) = producer_on(cfg(true), timed());
		let mut groups = producer.consume();
		let first = moq_net::Timestamp::from_millis(1_000).unwrap();
		let second = moq_net::Timestamp::from_millis(2_000).unwrap();
		let value = json!({ "a": 1, "b": "x".repeat(64) });
		let size = producer.update(&value, first).unwrap();
		let changed = json!({ "a": 2, "b": "x".repeat(64) });
		let delta = producer.update(&changed, second).unwrap();

		let waiter = kio::Waiter::noop();
		let Poll::Ready(Ok(Some(mut group))) = groups.poll_recv_group(&waiter) else {
			panic!("expected a group");
		};
		for (stamp, size) in [(first, size), (second, delta)] {
			let Poll::Ready(Ok(Some(frame))) = group.poll_read_frame(&waiter) else {
				panic!("expected a frame");
			};
			assert_eq!(frame.timestamp.as_micros().unwrap(), stamp.as_micros().unwrap());
			assert_eq!(size, Some(frame.payload.len()));
		}
	}

	/// With nobody joining, deltas pile up in one group however far they outweigh the snapshot.
	#[test]
	fn deltas_never_roll_without_a_joiner() {
		let (mut producer, mut track) = producer_on(
			cfg(true),
			moq_net::track::Info::default().with_refresh(moq_net::track::Refresh::default().with_ratio(1)),
		);
		for n in 0..=10 {
			producer.update(&json!({ "n": n }), key()).unwrap();
		}
		assert!(producer.poll_refresh(&kio::Waiter::noop()).is_pending());
		let _finished = producer.finish().unwrap();

		assert_eq!(
			track.largest().now_or_never().flatten().map(|position| position.group),
			Some(0)
		);
		assert_eq!(drain(track).last().unwrap(), &json!({ "n": 10 }));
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
	fn array_change_is_delta() {
		let (mut producer, mut track) = producer(cfg(true));
		producer.update(&json!({ "list": [1, 2] }), key()).unwrap();
		producer.update(&json!({ "list": [1, 2, 3] }), key()).unwrap();
		let _finished = producer.finish().unwrap();

		// The array is replaced wholesale in a delta, so it stays in the same group.
		assert_eq!(
			track.largest().now_or_never().flatten().map(|position| position.group),
			Some(0)
		);
		assert_eq!(drain(track).last().unwrap(), &json!({ "list": [1, 2, 3] }));
	}

	#[test]
	fn frame_cap_rolls_snapshot() {
		let (mut producer, mut track) = producer(cfg(true));
		// First update is the snapshot (frame 0); then MAX_DELTA_FRAMES - 1 deltas fill the group.
		for i in 0..=MAX_DELTA_FRAMES {
			producer
				.update(&json!({ "n": i }), moq_net::Timestamp::unscaled(i as u64))
				.unwrap();
		}
		let _finished = producer.finish().unwrap();

		// The frame cap forced exactly one extra snapshot group despite the huge ratio.
		assert_eq!(
			track.largest().now_or_never().flatten().map(|position| position.group),
			Some(MAX_DELTA_FRAMES as u64)
		);
		assert_eq!(drain(track).last().unwrap(), &json!({ "n": MAX_DELTA_FRAMES }));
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
	fn modify_composes_independent_owners() {
		// Mirrors the catalog use case: separate owners each edit their own field through the guard.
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
		let mut consumer = Consumer::<Doc>::new(track.consume(), consumer::Config::default());
		let mut producer = Producer::<Doc>::new(track, Config::default());

		// First owner sets its field.
		producer.modify(key()).unwrap().video = Some("v1".to_string());

		// Second owner starts from the latest value and adds its own field without clobbering.
		producer.modify(key()).unwrap().scte35 = Some(42);

		// Locking without mutating publishes nothing (the guard stays clean).
		let _ = producer.modify(key()).unwrap();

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
	fn mutate_returns_the_publish_error() {
		// Unlike a dropped guard, the closure form hands the failure back to the caller.
		let (mut producer, _track) = producer(cfg(false));
		producer.update(&json!({ "keep": true }), key()).unwrap();

		assert!(matches!(
			producer.mutate(
				|value| {
					*value = json!({ "big": "x".repeat(crate::MAX_GROUP_BYTES as usize + 1) });
				},
				key()
			),
			Err(crate::Error::Net(moq_net::Error::Stream(
				moq_net::StreamError::FrameTooLarge
			)))
		));
	}

	#[test]
	fn a_dropped_edit_publishes_a_snapshot_then_a_delta() {
		let (mut producer, mut track) = producer(cfg(true));

		*producer.modify(key()).unwrap() = json!({ "a": 1, "b": 1 });
		*producer.modify(key()).unwrap() = json!({ "a": 1, "b": 2 });
		let _finished = producer.finish().unwrap();

		// The ratio keeps both edits in one group: a snapshot plus a merge-patch delta.
		assert_eq!(
			track.largest().now_or_never().flatten().map(|position| position.group),
			Some(0)
		);
		assert_eq!(drain(track).last().unwrap(), &json!({ "a": 1, "b": 2 }));
	}

	#[test]
	fn modify_refuses_a_finished_track() {
		let (mut producer, track) = producer(cfg(false));
		producer.update(&json!({ "a": 1 }), key()).unwrap();
		let _finished = producer.clone().finish().unwrap();

		assert!(matches!(
			producer.modify(key()),
			Err(crate::Error::Net(moq_net::Error::Closed))
		));
		assert_eq!(drain(track), vec![json!({ "a": 1 })]);
	}

	#[test]
	fn a_dropped_failed_edit_stops_the_producer() {
		let (mut producer, track) = producer(cfg(false));
		producer.update(&json!({ "keep": true }), key()).unwrap();
		let mut subscriber = track.subscribe(None).now_or_never().unwrap().unwrap().ordered();

		*producer.modify(key()).unwrap() = json!({ "big": "x".repeat(crate::MAX_GROUP_BYTES as usize + 1) });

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
		let (mut producer, track) = producer(cfg(false));
		producer.update(&json!({ "keep": true }), key()).unwrap();

		let mut guard = producer.modify(key()).unwrap();
		*guard = json!({ "big": "x".repeat(crate::MAX_GROUP_BYTES as usize + 1) });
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
	fn commit_publishes_once() {
		#[derive(serde::Serialize, serde::Deserialize, Default, PartialEq, Debug)]
		struct Doc {
			a: u32,
		}

		let track = moq_net::broadcast::Info::new()
			.produce()
			.create_track("test", moq_net::track::Info::default())
			.unwrap();
		let mut consumer = track.subscribe(None);
		let mut producer = Producer::<Doc>::new(track, cfg(false));

		let mut guard = producer.modify(key()).unwrap();
		guard.a = 1;
		guard.commit().unwrap();

		// The drop that follows `commit` must not publish a second group.
		let _finished = producer.finish().unwrap();
		assert_eq!(
			consumer
				.largest()
				.now_or_never()
				.flatten()
				.map(|position| position.group),
			Some(0)
		);
	}

	#[test]
	fn newer_group_supersedes_in_progress_reconstruction() {
		// A couple of deltas fill group 0, then a cut leaves the last update to open group 3.
		let (mut producer, track) = producer(cfg(true));
		let mut observer = producer.consume();
		let mut consumer = Consumer::<Value>::new(track, consumer::Config::default());
		let waiter = kio::Waiter::noop();

		producer
			.update(&json!({ "a": 1 }), moq_net::Timestamp::unscaled(0))
			.unwrap(); // snapshot, group 0
		match consumer.poll_latest(&waiter) {
			Poll::Ready(Ok(Some(value))) => assert_eq!(value.value, json!({ "a": 1 })),
			other => panic!("expected first value, got {other:?}"),
		}

		producer
			.update(&json!({ "a": 2 }), moq_net::Timestamp::unscaled(1))
			.unwrap(); // delta in group 0
		producer
			.update(&json!({ "a": 3 }), moq_net::Timestamp::unscaled(2))
			.unwrap(); // delta in group 0
		producer.cut().unwrap();
		producer
			.update(&json!({ "a": 4 }), moq_net::Timestamp::unscaled(3))
			.unwrap(); // snapshot, group 3
		let _finished = producer.finish().unwrap();
		assert_eq!(
			observer
				.largest()
				.now_or_never()
				.flatten()
				.map(|position| position.group),
			Some(3)
		);

		// The consumer jumps to the newest group and never yields a stale value.
		let mut last = None;
		while let Poll::Ready(Ok(Some(value))) = consumer.poll_latest(&waiter) {
			last = Some(value.value);
		}
		assert_eq!(last.unwrap(), json!({ "a": 4 }));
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

	#[test]
	fn late_joiner_collapses_backlog_to_latest() {
		// A whole group's worth of snapshot + deltas is buffered before the consumer reads. It should
		// apply them all but yield only the latest value once, not replay every superseded state.
		let (mut producer, mut track) = producer(cfg(true));
		for n in 0..=20 {
			producer.update(&json!({ "n": n }), key()).unwrap();
		}
		let _finished = producer.finish().unwrap();

		// One group (ratio is generous), so a single poll drains the backlog into one yield.
		assert_eq!(
			track.largest().now_or_never().flatten().map(|position| position.group),
			Some(0)
		);
		let values = drain(track);
		assert_eq!(
			values,
			vec![json!({ "n": 20 })],
			"backlog should collapse to the latest value"
		);
	}

	#[test]
	fn compressed_late_joiner_collapses_backlog_to_latest() {
		// Same collapse, read through moq-net's inflated copy of the group.
		let (mut producer, mut track) = producer_on(cfg(true), compressed());
		for n in 0..=20 {
			producer.update(&json!({ "n": n }), key()).unwrap();
		}
		let _finished = producer.finish().unwrap();

		assert_eq!(
			track.largest().now_or_never().flatten().map(|position| position.group),
			Some(0)
		);
		let values = drain(track);
		assert_eq!(
			values,
			vec![json!({ "n": 20 })],
			"compressed backlog should collapse to the latest"
		);
	}

	#[test]
	fn compressed_snapshot_per_group_roundtrips() {
		let (mut producer, mut track) = producer_on(cfg(false), compressed());
		producer.update(&json!({ "a": 1 }), key()).unwrap();
		producer.update(&json!({ "a": 2 }), key()).unwrap();
		let _finished = producer.finish().unwrap();

		// Deltas disabled: one compressed snapshot per group, latest reconstructs identically.
		assert_eq!(
			track.largest().now_or_never().flatten().map(|position| position.group),
			Some(1)
		);
		let values = drain(track);
		assert_eq!(values, vec![json!({ "a": 2 })]);
	}

	/// A refresh on a compressed track opens a fresh group, so a late joiner rebuilds the value from
	/// the restated group alone.
	#[test]
	fn a_compressed_refresh_opens_a_fresh_group() {
		let (mut producer, mut track) = producer_on(
			cfg(true),
			compressed().with_refresh(moq_net::track::Refresh::default().with_ratio(1)),
		);
		for n in 0..=40 {
			producer
				.update(&json!({ "n": n }), moq_net::Timestamp::unscaled(n))
				.unwrap();
		}
		let late = Consumer::<Value>::new(track.clone(), consumer::Config::default());
		assert!(matches!(
			producer.poll_refresh(&kio::Waiter::noop()),
			Poll::Ready(Ok(()))
		));
		producer
			.update(&json!({ "n": 41 }), moq_net::Timestamp::unscaled(41))
			.unwrap();
		let _finished = producer.finish().unwrap();

		assert_eq!(
			track.largest().now_or_never().flatten().map(|position| position.group),
			Some(40),
			"restated at the newest key"
		);
		assert_eq!(drain_with(late).last().unwrap(), &json!({ "n": 41 }));
	}

	#[test]
	fn rejected_field_names_its_path() {
		#[derive(serde::Deserialize)]
		#[expect(dead_code, reason = "the test only checks that deserializing fails")]
		struct Inner {
			count: u8,
		}
		#[derive(serde::Deserialize)]
		#[expect(dead_code, reason = "the test only checks that deserializing fails")]
		struct Outer {
			inner: Inner,
		}

		let (mut producer, track) = producer(cfg(false));
		producer.update(&json!({ "inner": { "count": 300 } }), key()).unwrap();

		let mut consumer = Consumer::<Outer>::new(track, consumer::Config::default());
		let Poll::Ready(Err(err)) = consumer.poll_next(&kio::Waiter::noop()) else {
			panic!("expected a deserialize error");
		};

		// Deserializing from a Value has no line/column, so the path is the only locator a
		// consumer gets. See https://github.com/moq-dev/moq/issues/2509.
		assert!(err.to_string().starts_with("json: inner.count: "), "{err}");
	}

	#[test]
	fn rejected_root_omits_the_path() {
		let (mut producer, track) = producer(cfg(false));
		producer.update(&json!("not a map"), key()).unwrap();

		let mut consumer = Consumer::<std::collections::BTreeMap<String, u8>>::new(track, consumer::Config::default());
		let Poll::Ready(Err(err)) = consumer.poll_next(&kio::Waiter::noop()) else {
			panic!("expected a deserialize error");
		};
		assert_eq!(
			err.to_string(),
			"json: invalid type: string \"not a map\", expected a map"
		);
	}
}

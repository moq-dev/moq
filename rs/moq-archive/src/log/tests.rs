use std::task::Poll;

use serde_json::{Value, json};

use super::*;
use crate::mock::{Mock, Op};

fn log(store: &Mock) -> Log<Mock> {
	Log::new(Store::new(store.clone(), "state/p1"))
}

fn track() -> (track::Producer, track::Consumer) {
	let track = moq_net::broadcast::Info::new()
		.produce()
		.create_track("state.json", track::Info::default().with_max_age(None))
		.unwrap();
	let consumer = track.consume();
	(track, consumer)
}

/// The newest value a JSON reader of `track` can see right now.
fn latest(track: track::Consumer) -> Option<Value> {
	let mut consumer = moq_json::snapshot::Consumer::<Value>::new(track, Default::default());
	let waiter = kio::Waiter::noop();
	let mut out = None;
	while let Poll::Ready(Ok(Some(value))) = consumer.poll_latest(&waiter) {
		out = Some(value.value);
	}
	out
}

/// Encode `value` as the JSON encoder's next frame, committing it as written.
fn frame(encoder: &mut moq_json::snapshot::Encoder<Value>, value: Value) -> Frame {
	let pending = encoder.update(&value).unwrap().expect("changed");
	let frame = Frame {
		keyframe: pending.keyframe,
		payload: pending.payload.clone(),
	};
	pending.commit();
	frame
}

fn keyframe(value: Value) -> Frame {
	Frame {
		keyframe: true,
		payload: Bytes::from(serde_json::to_vec(&value).unwrap()),
	}
}

/// A restarted writer recovers the whole state from the store and publishes it again, so a
/// reader joining after the restart, with no earlier writer alive, reads it.
#[tokio::test]
async fn a_restarted_writer_recovers_and_republishes() {
	let store = Mock::memory();
	let mut encoder = moq_json::snapshot::Encoder::new(Default::default());
	{
		let (track, _) = track();
		let (mut writer, recovered) = Writer::open(log(&store), track).await.unwrap();
		assert_eq!(recovered, Recovered::default());
		for value in [json!({"a": 1}), json!({"a": 1, "b": 2}), json!({"a": 3, "b": 2})] {
			writer.write(vec![frame(&mut encoder, value)]).await.unwrap();
		}
		assert_eq!(writer.next(), 3);
	}

	let (track, reader) = track();
	let (mut writer, recovered) = Writer::open(log(&store), track).await.unwrap();
	assert_eq!(recovered.next, 3);
	assert_eq!(
		recovered.group.as_ref().map(|(start, frames)| (*start, frames.len())),
		Some((0, 3))
	);
	assert_eq!(latest(reader.clone()), Some(json!({"a": 3, "b": 2})));

	// A recovered writer's encoder is cold, so its first write restates the value as a keyframe.
	let mut encoder = moq_json::snapshot::Encoder::new(Default::default());
	let first = frame(&mut encoder, json!({"a": 3, "b": 4}));
	assert!(first.keyframe);
	assert_eq!(writer.write(vec![first]).await.unwrap(), 3);
	assert_eq!(latest(reader), Some(json!({"a": 3, "b": 4})));
}

/// Two writers that recovered the same log race for the next sequence: whatever each writes, an
/// append or a keyframe, only one is stored and the other is fenced, with its track aborted.
#[tokio::test]
async fn the_second_writer_at_a_sequence_is_fenced() {
	let store = Mock::memory();
	let (track_a, _) = track();
	let (mut a, _) = Writer::open(log(&store), track_a).await.unwrap();
	a.write(vec![keyframe(json!({"n": 0}))]).await.unwrap();

	let (track_b, reader_b) = track();
	let (mut b, _) = Writer::open(log(&store), track_b).await.unwrap();
	let (track_c, _) = track();
	let (mut c, _) = Writer::open(log(&store), track_c).await.unwrap();

	// b appends a delta at 1; c, unaware, writes a keyframe at 1, which a content-keyed layout
	// would have stored under a different key.
	b.write(vec![Frame {
		keyframe: false,
		payload: Bytes::from_static(br#"{"n":1}"#),
	}])
	.await
	.unwrap();
	assert_eq!(c.write(vec![keyframe(json!({"n": 9}))]).await, Err(Error::Fenced(1)));
	assert_eq!(a.write(vec![keyframe(json!({"n": 9}))]).await, Err(Error::Fenced(1)));

	let recovered = log(&store).recover().await.unwrap();
	assert_eq!(recovered.next, 2);
	assert_eq!(latest(reader_b), Some(json!({"n": 1})));
}

/// A write whose PUT landed but whose response was lost is retried with the same bytes, which
/// succeeds instead of fencing the writer that made it.
#[tokio::test]
async fn a_retried_append_is_idempotent() {
	let store = Mock::memory();
	let frames = [keyframe(json!({"n": 0}))];
	assert_eq!(log(&store).append(0, &frames).await, Ok(1));
	assert_eq!(log(&store).append(0, &frames).await, Ok(1));
	assert_eq!(
		log(&store).append(0, &[keyframe(json!({"n": 1}))]).await,
		Err(Error::Fenced(0))
	);
}

/// Compaction deletes everything before the newest keyframe, a reader that held the old group
/// receives the new one whole (a key the old group set is gone), and recovery still works.
#[tokio::test]
async fn compaction_keeps_the_newest_group() {
	let store = Mock::memory();
	let (track, reader) = track();
	let (mut writer, _) = Writer::open(log(&store), track).await.unwrap();
	let mut encoder = moq_json::snapshot::Encoder::new(Default::default());
	writer
		.write(vec![frame(&mut encoder, json!({"a": 1, "gone": true}))])
		.await
		.unwrap();
	writer
		.write(vec![frame(&mut encoder, json!({"a": 2, "gone": true}))])
		.await
		.unwrap();

	let mut held = moq_json::snapshot::Consumer::<Value>::new(reader.clone(), Default::default());
	let waiter = kio::Waiter::noop();
	let Poll::Ready(Ok(Some(first))) = held.poll_next(&waiter) else {
		panic!("expected the first state");
	};
	assert_eq!(first.value, json!({"a": 1, "gone": true}));

	encoder.reset();
	writer
		.write(vec![
			frame(&mut encoder, json!({"a": 3})),
			frame(&mut encoder, json!({"a": 4})),
		])
		.await
		.unwrap();
	assert_eq!(writer.compact().await.unwrap(), 2);

	let mut last = None;
	while let Poll::Ready(Ok(Some(value))) = held.poll_next(&waiter) {
		last = Some(value.value);
	}
	assert_eq!(last, Some(json!({"a": 4})));

	let recovered = log(&store).recover().await.unwrap();
	assert_eq!(recovered.next, 4);
	assert_eq!(
		recovered.group.map(|(start, frames)| (start, frames.len())),
		Some((2, 2))
	);
}

/// Steady state costs one PUT per write and nothing else; recovery costs one LIST and a GET per
/// object since the newest keyframe.
#[tokio::test]
async fn one_put_per_write() {
	let store = Mock::memory();
	let (track, _) = track();
	let (mut writer, _) = Writer::open(log(&store), track).await.unwrap();
	assert!(matches!(store.take().as_slice(), [Op::List { .. }]));

	writer.write(vec![keyframe(json!({"n": 0}))]).await.unwrap();
	for n in 1..=4 {
		let delta = Frame {
			keyframe: false,
			payload: Bytes::from(format!(r#"{{"n":{n}}}"#)),
		};
		writer.write(vec![delta]).await.unwrap();
	}
	let ops = store.take();
	assert_eq!(ops.len(), 5);
	assert!(ops.iter().all(|op| matches!(op, Op::Put(_))));

	log(&store).recover().await.unwrap();
	let ops = store.take();
	assert!(matches!(ops.first(), Some(Op::List { .. })));
	assert_eq!(ops.iter().filter(|op| matches!(op, Op::Get(_))).count(), 5);
}

/// A log whose oldest object holds no keyframe has lost its start and is refused.
#[tokio::test]
async fn a_log_without_a_keyframe_is_refused() {
	let store = Mock::memory();
	let delta = Frame {
		keyframe: false,
		payload: Bytes::from_static(b"{}"),
	};
	log(&store).append(0, &[delta]).await.unwrap();
	assert_eq!(log(&store).recover().await, Err(Error::NoKeyframe));
}

/// The fence holds only while the key exists: a writer stalled across a compaction recreates a
/// deleted key, its write is acknowledged, and recovery never sees it.
#[tokio::test]
async fn a_writer_stalled_across_a_compaction_is_not_fenced() {
	let store = Mock::memory();
	let (first_track, _) = track();
	let (mut first, _) = Writer::open(log(&store), first_track).await.unwrap();
	first.write(vec![keyframe(json!({"n": 0}))]).await.unwrap();

	// `stale` recovers at 1, then stalls.
	let (stale_track, _) = track();
	let (mut stale, _) = Writer::open(log(&store), stale_track).await.unwrap();
	assert_eq!(stale.next(), 1);

	// Meanwhile `first` writes 1, a keyframe at 2, and compacts 0 and 1 away.
	first
		.write(vec![Frame {
			keyframe: false,
			payload: Bytes::from_static(br#"{"n":1}"#),
		}])
		.await
		.unwrap();
	first.write(vec![keyframe(json!({"n": 2}))]).await.unwrap();
	assert_eq!(first.compact().await.unwrap(), 2);

	// The stale writer's create at 1 succeeds: the key it collides with is gone.
	assert_eq!(stale.write(vec![keyframe(json!({"lost": true}))]).await, Ok(1));
	let recovered = log(&store).recover().await.unwrap();
	assert_eq!(recovered.group.map(|(start, _)| start), Some(2));
}

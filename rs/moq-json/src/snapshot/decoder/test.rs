use super::super::consumer::Config as ConsumerConfig;
use super::super::encoder::MAX_DELTA_FRAMES;
use super::super::{Config, Encoder};
use super::*;
use serde_json::{Value, json};

/// A frame that repeats a key is refused rather than resolved to the last copy, so a reader
/// can't be handed a different value than a stricter parser would see.
#[test]
fn duplicate_keys_are_refused() {
	let vectors = crate::strict::test::vectors();
	for payload in &vectors.refused {
		let mut decoder = Decoder::<Value>::new(ConsumerConfig::default());
		let err = decoder.snapshot(payload.as_bytes()).unwrap_err();
		assert!(matches!(err, Error::DuplicateKey), "{payload}: {err}");
		assert!(decoder.value().is_none());

		decoder.snapshot(b"{}").unwrap();
		let err = decoder.delta(payload.as_bytes()).unwrap_err();
		assert!(matches!(err, Error::DuplicateKey), "{payload}: {err}");
		assert!(decoder.value().is_none());
	}
	for payload in &vectors.accepted {
		let mut decoder = Decoder::<Value>::new(ConsumerConfig::default());
		decoder.snapshot(payload.as_bytes()).unwrap();
		decoder.delta(payload.as_bytes()).unwrap();
	}
}

#[test]
fn patches_cannot_accumulate_past_the_budget() {
	let config = ConsumerConfig {
		max_size: Some(13),
		..Default::default()
	};
	let mut decoder = Decoder::<Value>::new(config);
	decoder.snapshot(br#"{"a":1}"#).unwrap();
	decoder.delta(br#"{"b":2}"#).unwrap(); // exactly 13 bytes
	assert_eq!(decoder.value(), Some(&json!({"a":1,"b":2})));
	decoder.delta(br#"{"a":null}"#).unwrap(); // deletion frees budget
	decoder.delta(br#"{"c":3}"#).unwrap();
	assert!(matches!(decoder.delta(br#"{"d":4}"#), Err(Error::TooLarge(13))));
	assert!(decoder.value().is_none());
	assert!(matches!(decoder.delta(b"{}"), Err(Error::MissingSnapshot)));
	// A fresh group can recover after refusal.
	decoder.snapshot(b"{}").unwrap();
}

#[test]
fn plain_frames_obey_the_budget_before_parsing() {
	let config = ConsumerConfig {
		max_size: Some(2),
		..Default::default()
	};
	let mut decoder = Decoder::<Value>::new(config);
	assert!(matches!(decoder.snapshot(b"not json"), Err(Error::TooLarge(2))));
	decoder.snapshot(b"{}").unwrap();
	assert!(matches!(decoder.delta(b"not json"), Err(Error::TooLarge(2))));
	assert!(decoder.value().is_none());
}

/// Deltas are per group, so a keyframe mid-stream has to restart the baseline on both sides. An
/// encoder that diffed across the boundary would emit patches a joiner starting at the new group
/// can't apply.
#[test]
fn roundtrip_across_a_group_boundary() {
	let mut encoder = Encoder::<Value>::new(Config::default().with_deltas(true));
	// One decoder reads every group in turn, and a joiner starts cold at each group, as a late
	// subscriber does.
	let mut decoder = Decoder::<Value>::new(ConsumerConfig::default());
	let mut joiner = Decoder::<Value>::new(ConsumerConfig::default());

	// The frame cap rolls the group partway through, and a restatement rolls it again.
	let restate = MAX_DELTA_FRAMES + 10;
	let mut keyframes = 0;
	for n in 0..=2 * MAX_DELTA_FRAMES {
		let value = json!({ "n": n });
		let frame = if n == restate {
			encoder.update(&value).unwrap().unwrap().commit();
			encoder.snapshot().unwrap().unwrap()
		} else {
			encoder.update(&value).unwrap().unwrap()
		};
		if frame.keyframe {
			keyframes += 1;
			joiner = Decoder::<Value>::new(ConsumerConfig::default());
			decoder.snapshot(&frame.payload).unwrap();
			joiner.snapshot(&frame.payload).unwrap();
		} else {
			decoder.delta(&frame.payload).unwrap();
			joiner.delta(&frame.payload).unwrap();
		}
		frame.commit();
		assert_eq!(decoder.decode().unwrap(), Some(value.clone()), "after update {n}");
		assert_eq!(joiner.decode().unwrap(), Some(value), "a joiner after update {n}");
	}

	// The first group, the cap roll, and the restatement.
	assert_eq!(keyframes, 3, "the stream has to cross group boundaries");
}

#[test]
fn a_delta_before_a_snapshot_is_an_error() {
	let mut decoder = Decoder::<Value>::new(ConsumerConfig::default());
	assert_eq!(decoder.decode().unwrap(), None);
	assert!(matches!(decoder.delta(br#"{"a":1}"#), Err(Error::MissingSnapshot)));
}

#[test]
fn a_rejected_field_names_its_path() {
	#[derive(serde::Deserialize, Debug)]
	#[expect(dead_code, reason = "the test only checks that deserializing fails")]
	struct Inner {
		count: u8,
	}
	#[derive(serde::Deserialize, Debug)]
	#[expect(dead_code, reason = "the test only checks that deserializing fails")]
	struct Outer {
		inner: Inner,
	}

	let mut decoder = Decoder::<Outer>::new(ConsumerConfig::default());
	decoder.snapshot(br#"{"inner":{"count":300}}"#).unwrap();

	let err = decoder.decode().unwrap_err();
	// Deserializing from a Value has no line or column, so the path is the only locator a reader
	// gets (https://github.com/moq-dev/moq/issues/2509). A root has none to name.
	assert!(err.to_string().starts_with("json: inner.count: "), "{err}");

	let mut decoder = Decoder::<std::collections::BTreeMap<String, u8>>::new(ConsumerConfig::default());
	decoder.snapshot(br#""not a map""#).unwrap();
	assert_eq!(
		decoder.decode().unwrap_err().to_string(),
		"json: invalid type: string \"not a map\", expected a map"
	);
}

/// A reader that configures nothing still refuses deltas that grow the value without bound.
#[test]
fn the_default_budget_stops_delta_growth() {
	let limit = crate::MAX_GROUP_BYTES as usize;
	let member = |key: &str, len: usize| format!(r#"{{"{key}":"{}"}}"#, "x".repeat(len)).into_bytes();
	let mut decoder = Decoder::<Value>::new(ConsumerConfig::default());
	// `{"a":"…","b":"…"}` takes 15 bytes besides the padding, so this is exactly the limit.
	decoder.snapshot(&member("a", limit / 2)).unwrap();
	decoder.delta(&member("b", limit / 2 - 15)).unwrap();
	assert!(decoder.value().is_some());
	assert!(matches!(decoder.delta(br#"{"c":1}"#), Err(Error::TooLarge(max)) if max == limit));
	assert!(decoder.value().is_none());
}

/// Catching up on tiny deltas costs their own size: walking a 1 MiB value for each of these would
/// write 50 GB, far past the test runner's limit.
#[test]
fn tiny_deltas_do_not_walk_the_document() {
	const DELTAS: usize = 50_000;
	let mut value = json!({ "n": 0, "rows": vec!["x".repeat(64); 1024 * 1024 / 67] });
	let mut decoder = Decoder::<Value>::new(ConsumerConfig::default());
	decoder.snapshot(&serde_json::to_vec(&value).unwrap()).unwrap();
	for n in 1..=DELTAS {
		decoder.delta(format!(r#"{{"n":{n}}}"#).as_bytes()).unwrap();
	}
	value["n"] = json!(DELTAS);
	assert_eq!(decoder.decode().unwrap(), Some(value));
}

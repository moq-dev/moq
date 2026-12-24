use super::*;

/// Frames every decoder must refuse or accept, shared with the TypeScript suite.
#[derive(serde::Deserialize)]
pub(crate) struct Vectors {
	pub refused: Vec<String>,
	pub accepted: Vec<String>,
}

pub(crate) fn vectors() -> Vectors {
	serde_json::from_str(include_str!("../../tests/duplicate-keys.json")).unwrap()
}

#[test]
fn duplicate_keys_are_refused() {
	let mut scratch = Scratch::default();
	let vectors = vectors();
	for payload in &vectors.refused {
		let err = check(payload.as_bytes(), &mut scratch).unwrap_err();
		assert!(matches!(err, Error::DuplicateKey), "{payload}: {err}");
	}
	for payload in &vectors.accepted {
		check(payload.as_bytes(), &mut scratch).unwrap_or_else(|err| panic!("{payload}: {err}"));
	}
}

fn nest(levels: usize) -> serde_json::Value {
	(0..levels).fold(serde_json::json!(0), |value, _| serde_json::Value::Array(vec![value]))
}

/// Every writer refuses what its reader would find nested too deeply, then keeps writing.
#[test]
fn writers_refuse_what_readers_refuse() {
	use serde_json::{Value, json};

	// A stream record decodes up to the limit itself.
	let mut encoder = crate::stream::Encoder::<Value>::new(Default::default());
	let mut decoder = crate::stream::Decoder::<Value>::new(Default::default());
	let record = encoder.encode(&nest(127)).unwrap();
	assert_eq!(decoder.decode(&record).unwrap(), nest(127));
	assert!(matches!(encoder.encode(&nest(128)), Err(Error::Json(_))));
	assert_eq!(decoder.decode(&encoder.encode(&json!(1)).unwrap()).unwrap(), json!(1));

	// A snapshot nests its deltas no deeper than the value they patch.
	let mut encoder = crate::snapshot::Encoder::<Value>::new(Default::default());
	let mut decoder = crate::snapshot::Decoder::<Value>::new(Default::default());
	let first = encoder.update(&json!({ "a": nest(126) })).unwrap().unwrap();
	decoder.snapshot(&first.payload).unwrap();
	first.commit();
	assert!(matches!(
		encoder.update(&json!({ "a": nest(127) })),
		Err(Error::Json(_))
	));
	let delta = encoder.update(&json!({ "a": nest(126), "b": 1 })).unwrap().unwrap();
	assert!(!delta.keyframe);
	decoder.delta(&delta.payload).unwrap();
	delta.commit();
	assert_eq!(decoder.decode().unwrap(), Some(json!({ "a": nest(126), "b": 1 })));

	// Without deltas a snapshot is never parsed back, so the check is all that refuses it.
	let mut encoder = crate::snapshot::Encoder::<Value>::new(crate::snapshot::Config::default().with_deltas(false));
	assert!(matches!(encoder.update(&nest(128)), Err(Error::Json(_))));
	let frame = encoder.update(&nest(127)).unwrap().unwrap();
	crate::snapshot::Decoder::<Value>::new(Default::default())
		.snapshot(&frame.payload)
		.unwrap();

	// A window record sits two containers deep in a header and one in an op.
	let mut encoder = crate::window::Encoder::<Value>::new(crate::window::Config::default().with_ops(true));
	let mut decoder = crate::window::Decoder::<Value>::new(Default::default());
	let mut group = decoder.group();
	let header = encoder.push(&nest(125)).unwrap();
	group.decode(&header.payload).unwrap();
	header.commit();
	assert!(matches!(encoder.push(&nest(126)), Err(Error::Json(_))));
	let op = encoder.push(&nest(125)).unwrap();
	assert!(!op.keyframe);
	group.decode(&op.payload).unwrap();
	op.commit();
	let restated = encoder.snapshot().unwrap();
	decoder.group().decode(&restated.payload).unwrap();

	// A raw record's nesting counts too, though it skips the formatter's container hooks.
	let raw = |levels: usize| serde_json::value::RawValue::from_string(nest(levels).to_string()).unwrap();
	let mut encoder = crate::window::Encoder::<Box<serde_json::value::RawValue>>::new(Default::default());
	assert!(matches!(encoder.push(&raw(126)), Err(Error::Json(_))));
	let header = encoder.push(&raw(125)).unwrap();
	crate::window::Decoder::<Value>::new(Default::default())
		.group()
		.decode(&header.payload)
		.unwrap();
	let mut encoder = crate::stream::Encoder::<Vec<Box<serde_json::value::RawValue>>>::new(Default::default());
	assert!(matches!(encoder.encode(&vec![raw(127)]), Err(Error::Json(_))));
	assert!(encoder.encode(&vec![raw(126)]).is_ok());
}

/// Every writer refuses a repeated key with the error its reader would raise, then keeps writing.
#[test]
fn writers_refuse_duplicate_keys() {
	use serde_json::value::RawValue;

	let vectors = vectors();
	// `RawValue` writes its text verbatim, so a repeated key reaches the encoder's output.
	let raw = |text: &str| RawValue::from_string(text.to_string()).unwrap();
	let refused = |text: &str, result: crate::Result<()>| {
		assert!(matches!(result, Err(Error::DuplicateKey)), "{text}: {result:?}");
	};

	for text in &vectors.refused {
		let mut encoder = crate::stream::Encoder::<Box<RawValue>>::new(Default::default());
		refused(text, encoder.encode(&raw(text)).map(drop));

		for deltas in [true, false] {
			let config = crate::snapshot::Config::default().with_deltas(deltas);
			// As the first value, then against a baseline holding what a lenient parse of it keeps.
			let mut encoder = crate::snapshot::Encoder::<Box<RawValue>>::new(config);
			refused(text, encoder.update(&raw(text)).map(drop));
			assert!(encoder.value().is_none());
			let last = serde_json::from_str::<serde_json::Value>(text).unwrap().to_string();
			encoder.update(&raw(&last)).unwrap().unwrap().commit();
			refused(text, encoder.update(&raw(text)).map(drop));
			// Nested under a key that changes, and in a group forced to restate.
			refused(text, encoder.update(&raw(&format!(r#"{{"k":{text}}}"#))).map(drop));
			// Once a diff commits, the next compares bytes, which may hold a raw value's whitespace.
			for value in ["0", "1"] {
				encoder
					.update(&raw(&format!(r#"{{"k":{value}}}"#)))
					.unwrap()
					.unwrap()
					.commit();
			}
			refused(text, encoder.update(&raw(&format!(r#"{{"k": {text}}}"#))).map(drop));
			encoder.reset();
			refused(text, encoder.update(&raw(text)).map(drop));
		}

		let mut encoder = crate::window::Encoder::<Box<RawValue>>::new(Default::default());
		refused(text, encoder.push(&raw(text)).map(drop));
		encoder.push(&raw("1")).unwrap().commit();
		refused(text, encoder.push(&raw(text)).map(drop));
		assert_eq!(encoder.window(), [1]);
	}

	for text in &vectors.accepted {
		let mut encoder = crate::stream::Encoder::<Box<RawValue>>::new(Default::default());
		encoder.encode(&raw(text)).unwrap();
		let mut encoder = crate::snapshot::Encoder::<Box<RawValue>>::new(Default::default());
		encoder.update(&raw(text)).unwrap().unwrap().commit();
		let mut encoder = crate::window::Encoder::<Box<RawValue>>::new(Default::default());
		encoder.push(&raw(text)).unwrap().commit();
	}
}

/// Nesting past serde_json's limit and numbers outside the double range, shared with the TypeScript suite.
#[test]
fn limits() {
	let mut scratch = Scratch::default();
	let vectors: Vectors = serde_json::from_str(include_str!("../../tests/limits.json")).unwrap();
	for payload in &vectors.refused {
		let err = check(payload.as_bytes(), &mut scratch).unwrap_err();
		assert!(matches!(err, Error::Json(_)), "{payload}: {err}");
	}
	for payload in &vectors.accepted {
		check(payload.as_bytes(), &mut scratch).unwrap_or_else(|err| panic!("{payload}: {err}"));
	}
}

/// A malformed frame stays a syntax error, and a refusal does not leak into the next check.
#[test]
fn malformed_json_is_not_a_duplicate() {
	let mut scratch = Scratch::default();
	assert!(matches!(
		check(br#"{"a":1,"a":2}"#, &mut scratch),
		Err(Error::DuplicateKey)
	));
	assert!(matches!(check(br#"{"a":1,"b""#, &mut scratch), Err(Error::Json(_))));
	assert!(matches!(check(br#"{"a":1} {}"#, &mut scratch), Err(Error::Json(_))));
}

/// What a large document filled is dropped at the next small one, while documents alike reuse it.
#[test]
fn scratch_follows_the_document_just_read() {
	let object = |keys: usize| {
		let members: Vec<_> = (0..keys).map(|key| format!(r#""{key:x}":0"#)).collect();
		format!("{{{}}}", members.join(","))
	};
	let mut scratch = Scratch::default();
	for document in [object(10_000), object(1), r#"{"":0}"#.to_string()] {
		check(document.as_bytes(), &mut scratch).unwrap();
		check(document.as_bytes(), &mut scratch).unwrap();
		assert!(
			!scratch.keys.is_empty(),
			"a repeated document keeps the buffers it filled"
		);
		let slots: usize = scratch.keys.iter().map(Vec::len).sum();
		assert!(
			slots <= document.len(),
			"{slots} keys kept after {} bytes",
			document.len()
		);
	}

	// Each document nests its keys one level deeper, so a scratch kept per level would add up.
	let deep = |levels: usize| format!("{}{}{}", "[".repeat(levels), object(1_000), "]".repeat(levels));
	for levels in 0..64 {
		check(deep(levels).as_bytes(), &mut scratch).unwrap();
	}
	let slots: usize = scratch.keys.iter().map(Vec::len).sum();
	assert!(slots <= 8_000, "{slots} keys kept across 64 documents");
}

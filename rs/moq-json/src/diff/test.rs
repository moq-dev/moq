use super::*;
use serde_json::{Map, json};

/// A straightforward Value-vs-Value merge-patch diff, used only as a test oracle: the production
/// `diff` (the serializer) must agree with it on every case.
fn reference(old: &Value, new: &Value) -> Diff {
	/// Whether merging `value` in would read one of its nulls as a deletion. An array is replaced
	/// whole, so its nulls survive.
	fn has_null(value: &Value) -> bool {
		match value {
			Value::Null => true,
			Value::Object(map) => map.values().any(has_null),
			_ => false,
		}
	}

	fn objects(old: &Map<String, Value>, new: &Map<String, Value>, patch: &mut Map<String, Value>, forced: &mut bool) {
		for key in old.keys() {
			if !new.contains_key(key) {
				patch.insert(key.clone(), Value::Null);
			}
		}
		for (key, new_val) in new {
			let old_val = old.get(key);
			if old_val == Some(new_val) {
				continue;
			}
			if let (Some(Value::Object(old_obj)), Value::Object(new_obj)) = (old_val, new_val) {
				let mut sub = Map::new();
				objects(old_obj, new_obj, &mut sub, forced);
				if !sub.is_empty() {
					patch.insert(key.clone(), Value::Object(sub));
				}
				continue;
			}
			*forced |= has_null(new_val);
			patch.insert(key.clone(), new_val.clone());
		}
	}

	if old == new {
		Diff {
			patch: json!({}),
			forced_snapshot: false,
		}
	} else if let (Value::Object(old_obj), Value::Object(new_obj)) = (old, new) {
		let mut patch = Map::new();
		let mut forced = false;
		objects(old_obj, new_obj, &mut patch, &mut forced);
		Diff {
			patch: Value::Object(patch),
			forced_snapshot: forced,
		}
	} else {
		Diff {
			patch: new.clone(),
			forced_snapshot: true,
		}
	}
}

/// The serializer must produce the same patch and forced flag as the reference oracle, and (when
/// not forced) applying the patch to `old` must reproduce `new`.
fn check(old: &impl Serialize, new: &impl Serialize) -> Diff {
	let typed = new;
	let old = serde_json::to_value(old).unwrap();
	let new = serde_json::to_value(new).unwrap();
	let want = reference(&old, &new);
	let got = diff(&old, typed);
	assert_eq!(got.patch, want.patch, "patch mismatch for {old} -> {new}");
	assert_eq!(
		got.forced_snapshot, want.forced_snapshot,
		"forced mismatch for {old} -> {new}"
	);
	// An unchanged value sends nothing, so its empty patch is never applied.
	if !got.forced_snapshot && old != new {
		let mut applied = old.clone();
		json_patch::merge(&mut applied, &got.patch);
		assert_eq!(applied, new, "patch did not roundtrip for {old} -> {new}");
	}
	got
}

/// Any edit of a document diffs as the oracle says, as does replacing it with another one.
#[test]
fn any_edit_matches_the_oracle() {
	use proptest::prelude::*;

	/// Set or remove the key at `path`, building objects along the way.
	fn edit(target: &mut Value, path: &[String], value: Option<Value>) {
		let (key, rest) = path.split_first().expect("a path");
		if !target.is_object() {
			*target = json!({});
		}
		let map = target.as_object_mut().unwrap();
		match (rest, value) {
			([], None) => map.retain(|k, _| k != key),
			([], Some(value)) => drop(map.insert(key.clone(), value)),
			(_, value) => edit(map.entry(key.clone()).or_insert(Value::Null), rest, value),
		}
	}

	let value = crate::property::value;
	let path = proptest::collection::vec(
		proptest::sample::select(vec!["a", "b", "c"]).prop_map(str::to_owned),
		1..4,
	);
	let edits = proptest::collection::vec((path, proptest::option::of(value())), 0..8);
	crate::property::run((value(), edits, value()), |(old, edits, other)| {
		check(&old, &other);
		let mut old = old;
		for (path, value) in edits {
			let mut new = old.clone();
			edit(&mut new, &path, value);
			check(&old, &new);
			check(&new, &new);
			old = new;
		}
		Ok(())
	});
}

/// The serializer diffs `T` without building its `Value`, so every shape serde derives has to
/// match the `Value` it stands for: skipped fields as deletions, and variants under their tag.
#[test]
fn typed_values_match_the_oracle() {
	#[derive(serde::Serialize, Clone)]
	enum Payload {
		Unit,
		Newtype(u32),
		Tuple(u32, String),
		Struct { x: u32, y: u32 },
	}
	#[derive(serde::Serialize, Clone)]
	struct Doc {
		#[serde(skip_serializing_if = "Option::is_none")]
		video: Option<&'static str>,
		tags: Vec<&'static str>,
		payload: Payload,
	}
	let mut docs = Vec::new();
	for payload in [
		Payload::Unit,
		Payload::Newtype(1),
		Payload::Newtype(2),
		Payload::Tuple(1, "a".into()),
		Payload::Tuple(2, "a".into()),
		Payload::Struct { x: 1, y: 2 },
		Payload::Struct { x: 1, y: 9 },
	] {
		for (video, tags) in [(None, vec!["a", "b"]), (Some("v1"), vec!["a", "c"])] {
			docs.push(Doc {
				video,
				tags,
				payload: payload.clone(),
			});
		}
	}
	for old in &docs {
		for new in &docs {
			assert!(!check(old, new).forced_snapshot, "no document holds a null");
		}
	}

	let old = &docs[11];
	let new = Doc {
		video: None,
		payload: Payload::Struct { x: 1, y: 9 },
		..old.clone()
	};
	assert_eq!(
		diff(&serde_json::to_value(old).unwrap(), &new).patch,
		json!({ "video": null, "payload": { "Struct": { "y": 9 } } })
	);
}

#[test]
fn duplicate_serialized_map_keys_force_a_snapshot() {
	struct Duplicate;
	impl Serialize for Duplicate {
		fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
			let mut map = serializer.serialize_map(Some(3))?;
			map.serialize_entry("key", &1)?;
			map.serialize_entry("other", &2)?;
			map.serialize_entry("key", &3)?;
			map.end()
		}
	}
	assert!(diff(&json!({ "key": 1, "other": 2 }), &Duplicate).forced_snapshot);
}

#[derive(serde::Deserialize)]
struct Vector {
	name: String,
	old: Value,
	new: Value,
	forced: bool,
	patch: Option<Value>,
}

/// Shared cross-impl fixture: the TS suite (js/json) asserts the same vectors so both
/// implementations agree on every snapshot/delta decision and patch shape.
#[test]
fn golden_vectors() {
	let vectors: Vec<Vector> = serde_json::from_str(include_str!("../../tests/vectors.json")).unwrap();
	for case in vectors {
		let result = diff(&case.old, &case.new);
		assert_eq!(result.forced_snapshot, case.forced, "{}: forced_snapshot", case.name);

		if let Some(expected) = case.patch {
			assert_eq!(result.patch, expected, "{}: patch", case.name);
			let mut applied = case.old.clone();
			json_patch::merge(&mut applied, &result.patch);
			assert_eq!(applied, case.new, "{}: roundtrip", case.name);
		}
	}
}

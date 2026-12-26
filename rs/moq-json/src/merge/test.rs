use super::*;
use proptest::prelude::*;
use serde_json::json;

/// Apply a patch, checking the tracked size against a fresh measurement.
fn patch_sized(target: &mut Value, bytes: &[u8]) -> crate::Result<()> {
	let mut size = compact_len(target);
	apply_bytes(target, Some(&mut size), bytes, &mut Scratch::default())?;
	assert_eq!(size, serde_json::to_vec(target).unwrap().len(), "{target}");
	Ok(())
}

#[test]
fn agrees_with_merge_patch_for_nested_additions_and_deletions() {
	for (mut target, patch) in [
		(
			json!({"same": 1, "old": {"gone": 1, "keep": 2}}),
			json!({"old": {"gone": null, "new": 3}}),
		),
		(json!({"old": 1}), json!({"new": {"absent": null, "kept": 1}})),
		(json!(1), json!({"nested": {"absent": null, "kept": 1}})),
		(json!({"old": 1}), json!([1, 2, 3])),
	] {
		let mut expected = target.clone();
		json_patch::merge(&mut expected, &patch);
		patch_sized(&mut target, serde_json::to_string(&patch).unwrap().as_bytes()).unwrap();
		assert_eq!(target, expected);
	}
}

#[test]
fn malformed_patch_does_not_change_the_baseline() {
	let mut target = json!({"a": 1, "b": 2});
	assert!(patch_sized(&mut target, br#"{"a":3,"b":[]"#).is_err());
	assert_eq!(target, json!({"a": 1, "b": 2}));
}

#[test]
fn empty_object_patch_does_not_panic() {
	let mut target = json!({ "value": 1 });
	patch_sized(&mut target, br#"{"value":{}}"#).unwrap();
	assert_eq!(target, json!({ "value": {} }));
}

#[test]
fn duplicate_keys_are_rejected_before_mutating_the_baseline() {
	let mut target = json!({ "outer": { "x": 1 }, "tail": 2 });
	let patch = br#"{"tail":3,"outer":{"x":2,"x":4}}"#;
	let err = patch_sized(&mut target, patch).unwrap_err();
	assert!(matches!(err, crate::Error::DuplicateKey), "{err}");
	assert_eq!(target, json!({ "outer": { "x": 1 }, "tail": 2 }));
}

#[test]
fn escaped_keys_and_array_nulls_match_merge_patch() {
	let mut target = json!({r#"escaped"key"#: 1, "array": [1]});
	let patch = br#"{"escaped\"key":2,"array":[null,3]}"#;
	let mut expected = target.clone();
	json_patch::merge(&mut expected, &serde_json::from_slice(patch).unwrap());
	patch_sized(&mut target, patch).unwrap();
	assert_eq!(target, expected);
}

#[test]
fn deletion_preserves_remaining_member_order() {
	let mut target: Value = serde_json::from_str(r#"{"a":1,"b":2,"c":3}"#).unwrap();
	patch_sized(&mut target, br#"{"a":null}"#).unwrap();
	assert_eq!(serde_json::to_string(&target).unwrap(), r#"{"b":2,"c":3}"#);

	let mut target: Value = serde_json::from_str(r#"{"a":1,"b":2,"c":3,"d":4}"#).unwrap();
	patch_sized(&mut target, br#"{"c":null,"e":5,"a":null,"b":6}"#).unwrap();
	assert_eq!(serde_json::to_string(&target).unwrap(), r#"{"b":6,"d":4,"e":5}"#);
}

/// A patch walks the object once, however many members it deletes.
#[test]
fn a_patch_deletes_many_members_in_one_pass() {
	const KEYS: usize = 200_000;
	let mut target: Value = (0..KEYS).map(|n| (n.to_string(), Value::from(n))).collect();
	let patch: Value = (1..KEYS).rev().map(|n| (n.to_string(), Value::Null)).collect();

	patch_sized(&mut target, serde_json::to_string(&patch).unwrap().as_bytes()).unwrap();
	assert_eq!(target, json!({ "0": 0 }));
}

/// An object, whose keys collide with other patches' often enough to update, nest and delete.
fn object() -> impl Strategy<Value = Value> {
	proptest::collection::vec((crate::property::key(), crate::property::value()), 0..6)
		.prop_map(|members| members.into_iter().collect())
}

/// The tracked size stays exact across any run of patches, and the merge agrees with `json_patch`.
#[test]
fn size_stays_exact_across_patches() {
	let patch = prop_oneof![8 => object(), 1 => crate::property::value()];
	let sequence = (crate::property::value(), proptest::collection::vec(patch, 1..24));
	crate::property::run(sequence, |(mut target, patches)| {
		let mut expected = target.clone();
		let mut size = compact_len(&target);
		for patch in patches {
			let bytes = serde_json::to_vec(&patch).unwrap();
			apply_bytes(&mut target, Some(&mut size), &bytes, &mut Scratch::default()).unwrap();
			json_patch::merge(&mut expected, &patch);
			prop_assert_eq!(&target, &expected);
			prop_assert_eq!(size, serde_json::to_vec(&target).unwrap().len(), "after {}", patch);
		}
		Ok(())
	});
}

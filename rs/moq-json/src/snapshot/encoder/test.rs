use super::*;
use serde_json::json;

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
struct PropertyStep {
	value: Value,
	reset: bool,
	/// Restate the previous value with [`Encoder::snapshot`] before this step.
	restate: bool,
}

fn property_sequence() -> proptest::strategy::BoxedStrategy<Vec<PropertyStep>> {
	use proptest::prelude::*;
	let roots = proptest::collection::vec((crate::property::value(), 0u8..16), 1..33).prop_map(|steps| {
		steps
			.into_iter()
			.map(|(value, reset)| PropertyStep {
				value,
				reset: reset == 0,
				restate: reset == 1,
			})
			.collect()
	});
	let edits = proptest::collection::vec(
		(crate::property::key(), crate::property::value(), any::<bool>(), 0u8..16),
		1..33,
	)
	.prop_map(|steps| {
		let mut current = serde_json::Map::new();
		steps
			.into_iter()
			.map(|(key, value, remove, reset)| {
				if remove {
					current.retain(|k, _| k != &key);
				} else {
					current.insert(key, value);
				}
				PropertyStep {
					value: Value::Object(current.clone()),
					reset: reset == 0,
					restate: reset == 1,
				}
			})
			.collect()
	});
	prop_oneof![roots, edits].boxed()
}

#[test]
fn snapshot_codec_property_regressions() {
	let cases: Vec<Regression> =
		serde_json::from_str(include_str!("../../../../../vectors/json/snapshot-regressions.json")).unwrap();
	assert!(!cases.is_empty());
	for case in cases {
		eprintln!("{}", case.name);
		check(case).unwrap();
	}
}

#[test]
fn snapshot_codec_property_reconstructs_each_json_value() {
	use proptest::prelude::*;
	let sequence = (any::<bool>(), property_sequence()).prop_map(|(deltas, steps)| Regression {
		name: "snapshot regression".into(),
		deltas,
		steps,
	});
	crate::property::run(sequence, check);
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct Regression {
	name: String,
	deltas: bool,
	steps: Vec<PropertyStep>,
}

fn check(Regression { deltas, steps, .. }: Regression) -> proptest::test_runner::TestCaseResult {
	use proptest::prelude::*;
	let mut encoder = Encoder::<Value>::new(Config::default().with_deltas(deltas));
	let mut decoder = super::super::Decoder::<Value>::new(super::super::consumer::Config::default());
	for (index, step) in steps.iter().enumerate() {
		if step.reset {
			encoder.reset();
		}
		if step.restate {
			let previous = decoder.decode().unwrap();
			match encoder.snapshot().unwrap() {
				Some(frame) => {
					prop_assert!(frame.keyframe);
					decoder.snapshot(&frame.payload).unwrap();
					frame.commit();
				}
				None => prop_assert!(index == 0, "a value was encoded before step {}", index),
			}
			prop_assert_eq!(decoder.decode().unwrap(), previous, "restate before step {}", index);
		}
		if let Some(frame) = encoder.update(&step.value).unwrap() {
			if frame.keyframe {
				decoder.snapshot(&frame.payload).unwrap();
			} else {
				decoder.delta(&frame.payload).unwrap();
			}
			frame.commit();
		}
		prop_assert_eq!(decoder.decode().unwrap(), Some(step.value.clone()), "step {}", index);
	}
	Ok(())
}

/// Encode one value and commit it, returning the frame.
fn commit(encoder: &mut Encoder<Value>, value: &Value) -> Option<Encoded> {
	let frame = encoder.update(value).unwrap()?;
	let encoded = Encoded {
		payload: frame.payload.clone(),
		keyframe: frame.keyframe,
	};
	frame.commit();
	Some(encoded)
}

/// A delta is only readable while its group still holds the snapshot, so one that would push the
/// group past its byte budget rolls a fresh snapshot instead of joining it.
#[test]
fn a_delta_past_the_budget_rolls_a_snapshot() {
	let value = json!({ "v": "x".repeat(1000) });
	let patched = json!({ "v": "y".repeat(1000) });

	let budget = (serde_json::to_vec(&value).unwrap().len() + 500) as u64;
	let mut encoder = Encoder::<Value>::new(Config::default().with_max_group_bytes(budget));
	assert!(commit(&mut encoder, &value).unwrap().keyframe);
	let rolled = commit(&mut encoder, &patched).expect("a rolled snapshot");
	assert!(
		rolled.keyframe,
		"a 1 KB patch must not ride in a group with 500 bytes left"
	);
	assert_eq!(
		serde_json::from_slice::<Value>(&rolled.payload).unwrap(),
		patched,
		"the snapshot carries the whole value, not a patch"
	);

	// The rolled group is charged afresh, so a small change rides as a delta again.
	let next = commit(&mut encoder, &json!({ "v": "y".repeat(1000), "q": 1 })).unwrap();
	assert!(!next.keyframe);
}

/// A snapshot past the budget is refused before its baseline is parsed, with or without deltas.
#[test]
fn a_snapshot_past_the_budget_is_refused() {
	for deltas in [false, true] {
		let config = Config::default().with_deltas(deltas).with_max_group_bytes(100);
		let mut encoder = Encoder::<Value>::new(config);
		assert!(
			matches!(
				encoder.update(&json!({ "v": "x".repeat(1000) })),
				Err(crate::Error::Net(moq_net::Error::Stream(
					moq_net::StreamError::FrameTooLarge
				)))
			),
			"deltas {deltas}"
		);
		assert!(
			encoder.value().is_none(),
			"a refused snapshot leaves the encoder as it was"
		);
	}
}

/// A budget above moq-net's cache limit is clamped to it.
#[test]
fn the_budget_is_clamped_to_the_cache_limit() {
	let encoder = Encoder::<Value>::new(Config::default().with_max_group_bytes(u64::MAX));
	assert_eq!(encoder.max_group_bytes, crate::MAX_GROUP_BYTES);
}

/// A value whose serialization changes on every call, standing in for a `Serialize` impl backed by
/// a clock, an atomic, or interior mutable state.
struct Ticking(std::cell::Cell<u32>);

impl serde::Serialize for Ticking {
	fn serialize<S: serde::Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
		use serde::ser::SerializeMap;

		let n = self.0.get();
		self.0.set(n + 1);

		let mut map = serializer.serialize_map(Some(1))?;
		map.serialize_entry("n", &n)?;
		map.end()
	}
}

/// A value built afresh by each serialization, counting them.
struct Counted {
	calls: std::cell::Cell<u32>,
	value: fn(u32) -> Value,
}

impl serde::Serialize for Counted {
	fn serialize<S: serde::Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
		let n = self.calls.get();
		self.calls.set(n + 1);
		(self.value)(n).serialize(serializer)
	}
}

/// Every transition into a snapshot reuses the one serialization the update already made, and
/// leaves the baseline at exactly the emitted value, so the deltas after it still apply.
#[test]
fn a_rolled_snapshot_serializes_its_value_once() {
	struct Case {
		name: &'static str,
		config: Config,
		value: fn(u32) -> Value,
		/// Updates until the snapshot under test, the seeding snapshot included.
		updates: u32,
	}
	let cases = [
		Case {
			name: "frame cap",
			config: Config::default(),
			value: |n| json!({ "n": n }),
			updates: MAX_DELTA_FRAMES as u32 + 1,
		},
		Case {
			name: "byte cap",
			// Fits a snapshot but not a delta on top of it.
			config: Config::default().with_max_group_bytes(12),
			value: |n| json!({ "n": n }),
			updates: 2,
		},
		Case {
			name: "null",
			config: Config::default(),
			value: |n| json!({ "n": n, "gone": if n % 2 == 1 { Value::Null } else { json!(n) } }),
			updates: 2,
		},
		Case {
			name: "deltas off",
			config: Config::default().with_deltas(false),
			value: |n| json!({ "n": n }),
			updates: 2,
		},
	];

	for case in cases {
		let name = case.name;
		let value = Counted {
			calls: std::cell::Cell::new(0),
			value: case.value,
		};
		let mut encoder = Encoder::<Counted>::new(case.config);
		for update in 1..=case.updates {
			let frame = encoder.update(&value).unwrap().expect("a changed value");
			assert_eq!(
				frame.keyframe,
				update == 1 || update == case.updates,
				"{name}: update {update}"
			);
			let payload = frame.payload.clone();
			frame.commit();
			assert_eq!(value.calls.get(), update, "{name}: serialized once per update");
			if update == case.updates {
				let emitted: Value = serde_json::from_slice(&payload).unwrap();
				assert_eq!(
					emitted,
					(case.value)(update - 1),
					"{name}: the snapshot carries the whole value"
				);
			}
			assert_eq!(
				encoder.value(),
				Some(&(case.value)(update - 1)),
				"{name}: baseline after update {update}"
			);
		}

		// The memo and baseline the rollover left behind diff the next value correctly.
		let frame = encoder.update(&value).unwrap().expect("a changed value");
		frame.commit();
		assert_eq!(
			encoder.value(),
			Some(&(case.value)(case.updates)),
			"{name}: baseline after the rollover"
		);
	}
}

/// A root entry the memo has not seen yet is diffed from the bytes the memo recorded, not
/// serialized again: a second pass could disagree with the first, leaving the memo describing a
/// value the baseline never held.
#[test]
fn a_delta_serializes_each_entry_once() {
	let value = std::collections::BTreeMap::from([("row", Ticking(std::cell::Cell::new(0)))]);
	let mut encoder = Encoder::new(Config::default().with_deltas(true));
	encoder.update(&value).unwrap().expect("a snapshot").commit();

	let frame = encoder.update(&value).unwrap().expect("a delta");
	assert!(!frame.keyframe);
	let emitted: Value = serde_json::from_slice(&frame.payload).unwrap();
	frame.commit();

	assert_eq!(
		value["row"].0.get(),
		2,
		"each update should serialize the entry exactly once"
	);
	assert_eq!(emitted, json!({ "row": { "n": 1 } }));
	assert_eq!(encoder.value(), Some(&emitted), "the baseline must be what was emitted");
}

/// A root object whose entries serialize in the order given, sorted or not.
struct Rows(Vec<(String, Value)>);

impl Serialize for Rows {
	fn serialize<S: serde::Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
		serializer.collect_map(self.0.iter().map(|(key, value)| (key, value)))
	}
}

/// A deterministic xorshift, so a failure replays.
struct Rng(u64);

impl Rng {
	fn below(&mut self, n: u64) -> u64 {
		self.0 ^= self.0 << 13;
		self.0 ^= self.0 >> 7;
		self.0 ^= self.0 << 17;
		self.0 % n
	}

	/// A row value covering what the memo has to get right: nested objects that gain and lose
	/// keys, values that change type, nulls in and out of arrays, and strings that look like JSON.
	fn row(&mut self) -> Value {
		let strings = ["plain", "q\"uote", "back\\slash", "},{\"x\":1", "null", "a:b,c"];
		let mut row = serde_json::Map::new();
		row.insert(
			"n".into(),
			match self.below(30) {
				0 => Value::Null,
				n => json!(n % 4),
			},
		);
		if self.below(4) > 0 {
			row.insert("s".into(), json!(strings[self.below(strings.len() as u64) as usize]));
		}
		let mut nested = serde_json::Map::new();
		nested.insert("a".into(), json!(self.below(3)));
		if self.below(3) == 0 {
			nested.insert("b".into(), json!([self.below(2), null]));
		}
		if self.below(40) == 0 {
			nested.insert("c".into(), Value::Null);
		}
		row.insert("o".into(), Value::Object(nested));
		row.insert(
			"t".into(),
			match self.below(5) {
				0 => json!({ "k": self.below(2) }),
				1 => json!({}),
				2 => json!([{ "k": null }]),
				3 => json!(1.5 + self.below(2) as f64),
				_ => json!("t"),
			},
		);
		if self.below(60) == 0 {
			row.insert("z".into(), Value::Null);
		}
		Value::Object(row)
	}
}

/// The memo is a shortcut past the value diff, so it must never change a frame: every payload and
/// keyframe has to match an encoder diffing without it, through inserts, deletions, reorders,
/// shape changes, forced snapshots, and group rolls. Without the memo the value is diffed as a
/// parsed `Value`, whose keys are sorted, so a delta from a root that stops ascending lists its
/// entries in another order and is compared as the patch it parses to.
#[test]
fn memo_matches_the_value_diff() {
	for seed in 1..=3 {
		let config = Config::default().with_deltas(true);
		let mut memoized = Encoder::<Rows>::new(config.clone());
		let mut plain = Encoder::<Rows>::new(config);
		plain.scratch = RefCell::new(crate::diff::Scratch::default());

		// Seed 2's keys need escaping, which the memoized encoder reads back out of its bytes.
		let key = |i: u64| match seed {
			2 => format!("r\"o\\w\n\u{e9}-{i:03}"),
			_ => format!("row-{i:03}"),
		};
		let mut rng = Rng(0x9E37_79B9_7F4A_7C15 ^ seed);
		let mut rows: Vec<(String, Value)> = (0..40).map(|i| (key(i), rng.row())).collect();
		let mut emitted = 0;
		for tick in 0..200 {
			for row in rows.iter_mut() {
				if rng.below(4) == 0 {
					row.1 = rng.row();
				}
			}
			if rng.below(3) == 0 {
				let index = rng.below(rows.len() as u64) as usize;
				rows.remove(index);
			}
			if rng.below(3) == 0 {
				rows.push((key(40 + rng.below(40)), rng.row()));
			}
			rows.sort_by(|a, b| a.0.cmp(&b.0));
			rows.dedup_by(|a, b| a.0 == b.0);
			// Now and then, a root that stops ascending.
			if seed == 3 && rng.below(10) == 0 {
				let (a, b) = (
					rng.below(rows.len() as u64) as usize,
					rng.below(rows.len() as u64) as usize,
				);
				rows.swap(a, b);
			}

			let value = Rows(rows.clone());
			let want = plain.update(&value).unwrap().map(|frame| {
				let encoded = (*frame).clone();
				frame.commit();
				encoded
			});
			let got = memoized.update(&value).unwrap().map(|frame| {
				let encoded = (*frame).clone();
				frame.commit();
				encoded
			});
			match (want, got) {
				(None, None) => {}
				(Some(want), Some(got)) => {
					assert_eq!(got.keyframe, want.keyframe, "seed {seed} tick {tick}: keyframe");
					if got.keyframe || seed != 3 {
						assert_eq!(got.payload, want.payload, "seed {seed} tick {tick}: payload");
					} else {
						let parse = |payload: &[u8]| serde_json::from_slice::<Value>(payload).unwrap();
						assert_eq!(
							parse(&got.payload),
							parse(&want.payload),
							"seed {seed} tick {tick}: patch"
						);
					}
					emitted += usize::from(!got.keyframe);
				}
				(want, got) => panic!("seed {seed} tick {tick}: {want:?} vs {got:?}"),
			}
			assert_eq!(memoized.value(), plain.value(), "seed {seed} tick {tick}: baseline");
		}
		assert!(emitted > 100, "seed {seed}: only {emitted} deltas exercised the memo");
	}
}

/// The keyframe flag of each frame `values` encode to.
fn keyframes(config: Config, values: &[Value]) -> Vec<bool> {
	let mut encoder = Encoder::<Value>::new(config);
	values
		.iter()
		.filter_map(|value| commit(&mut encoder, value))
		.map(|frame| frame.keyframe)
		.collect()
}

/// Only a change writes a frame, and it rides as a delta unless deltas are off or a merge patch
/// can't express it: a field set to null reads as a deletion.
#[test]
fn a_change_rides_as_a_delta_when_a_patch_expresses_it() {
	let (a, b, null) = (json!({ "a": 1 }), json!({ "a": 2 }), json!({ "a": null }));
	for (values, deltas, snapshots) in [
		(vec![&a, &a], vec![true], vec![true]),
		(vec![&a, &b, &a, &a], vec![true, false, false], vec![true, true, true]),
		(vec![&a, &null, &null], vec![true, true], vec![true, true]),
	] {
		let values: Vec<_> = values.into_iter().cloned().collect();
		assert_eq!(keyframes(Config::default(), &values), deltas, "{values:?}");
		let config = Config::default().with_deltas(false);
		assert_eq!(keyframes(config, &values), snapshots, "{values:?}, deltas off");
	}
}

/// There is no recursive merge patch for a root that isn't an object.
#[test]
fn a_non_object_root_forces_a_keyframe() {
	assert_eq!(
		keyframes(Config::default(), &[json!({ "a": 1 }), json!([1, 2, 3])]),
		[true, true]
	);
}

/// Deltas outweighing the snapshot never roll a group on their own: only the cap does.
#[test]
fn frame_cap_forces_a_keyframe() {
	let values: Vec<Value> = (0..=MAX_DELTA_FRAMES).map(|n| json!({ "n": n })).collect();
	let mut expected = vec![false; MAX_DELTA_FRAMES + 1];
	expected[0] = true;
	expected[MAX_DELTA_FRAMES] = true;
	assert_eq!(keyframes(Config::default(), &values), expected);
}

/// A frame that never reached the wire, or a group cut behind the encoder's back, leaves the
/// consumer's state unknown: the next update restates the whole value, even an unchanged one.
#[test]
fn a_lost_frame_or_a_reset_restates_the_value() {
	type Lose = fn(&mut Encoder<Value>);
	let cases: [(&str, Lose); 3] = [
		("a delta", |encoder| {
			let frame = encoder.update(&json!({ "a": 9 })).unwrap().expect("a delta");
			assert!(!frame.keyframe);
		}),
		("a restatement", |encoder| {
			assert!(encoder.snapshot().unwrap().expect("a snapshot").keyframe);
		}),
		("a reset", Encoder::reset),
	];
	for (name, lose) in cases {
		for next in [json!({ "a": 1, "b": 1 }), json!({ "a": 2, "b": 1 })] {
			let mut encoder = Encoder::<Value>::new(Config::default());
			let first = json!({ "a": 1, "b": 1 });
			// The very first frame lost is not mistaken for a published value.
			drop(encoder.update(&first).unwrap().expect("a snapshot"));
			assert!(commit(&mut encoder, &first).expect("the same value again").keyframe);

			lose(&mut encoder);
			let frame = commit(&mut encoder, &next).expect("a restatement");
			assert!(frame.keyframe, "after {name}");
			assert_eq!(serde_json::from_slice::<Value>(&frame.payload).unwrap(), next);
		}
	}
}

/// The baseline is the last value that reached the wire, whether it is kept parsed or, with
/// deltas off, as the emitted bytes.
#[test]
fn value_tracks_the_baseline() {
	for deltas in [true, false] {
		let mut encoder = Encoder::<Value>::new(Config::default().with_deltas(deltas));
		assert_eq!(encoder.value(), None);
		for b in [1, 2] {
			let value = json!({ "a": 1, "b": b });
			commit(&mut encoder, &value);
			assert_eq!(encoder.value(), Some(&value));
		}

		drop(encoder.update(&json!({ "a": 1, "b": 3 })).unwrap());
		assert_eq!(encoder.value(), Some(&json!({ "a": 1, "b": 2 })));
	}
}

//! Test support, enabled by the `_fuzz` feature: the fuzz target body for the frames a JSON
//! subscriber reads from any publisher, in each mode, plus its seeds.
//!
//! The body lives here rather than in the root `fuzz/` package's shim so the tests below replay it on
//! stable, which is what turns a crash the fuzzer found into a regression `just check` runs.
//!
//! It tracks the crate's internals, so it can change in any release. See `fuzz/README.md` for the workflow.

use serde_json::{Value, json};

use crate::{snapshot, stream, window};

/// One fuzz target body: it returns whether the input was accepted, which is what `seeds` is
/// checked against.
pub type Target = fn(&[u8]) -> bool;

/// Every target, keyed by the name of its `fuzz/fuzz_targets/moq-json/<name>.rs` shim.
pub const TARGETS: &[(&str, Target)] = &[("json", json)];

/// The byte that separates frames, which JSON text never contains; an empty frame opens a group.
const SEPARATOR: u8 = 0;

/// The frame budget the snapshot decoder gets when the selector asks for one.
const MAX_SIZE: usize = 256;

/// The frames of a JSON track, as a subscriber decodes them: the leading byte's remainder modulo 4
/// picks snapshot, window, stream, or snapshot under a `MAX_SIZE` budget, and the rest is the
/// track's frames split on NUL, an empty one opening the next group.
pub fn json(data: &[u8]) -> bool {
	let Some((&selector, data)) = data.split_first() else {
		return false;
	};
	let mut groups = vec![Vec::new()];
	for frame in data.split(|&byte| byte == SEPARATOR) {
		match frame.is_empty() {
			true => groups.push(Vec::new()),
			false => groups.last_mut().expect("a group is open").push(frame),
		}
	}
	match selector % 4 {
		0 => snapshot(&groups, None),
		1 => window(&groups),
		2 => stream(&groups),
		_ => snapshot(&groups, Some(MAX_SIZE)),
	}
}

/// Snapshot groups, as a consumer reads them: each group's first frame replaces the value and the
/// rest merge into it, and a frame the decoder refuses drops the rest of its group.
///
/// The value always equals what RFC 7396's own merge algorithm makes of the accepted frames.
fn snapshot(groups: &[Vec<&[u8]>], max_size: Option<usize>) -> bool {
	let config = snapshot::consumer::Config {
		max_size,
		..Default::default()
	};
	let mut decoder = snapshot::Decoder::<Value>::new(config);
	let mut accepted = false;
	for group in groups {
		let mut expected: Option<Value> = None;
		for (index, frame) in group.iter().enumerate() {
			let result = match index {
				0 => decoder.snapshot(frame),
				_ => decoder.delta(frame),
			};
			if result.is_err() {
				assert_eq!(decoder.value(), None, "a refused frame keeps a value");
				break;
			}
			// Accepted, so it is one value with no repeated key, which serde_json parses alike.
			let patch: Value = serde_json::from_slice(frame).expect("an accepted frame parses");
			expected = Some(match expected.take() {
				None => patch,
				Some(target) => merge(target, patch),
			});
			assert_eq!(decoder.value(), expected.as_ref(), "{frame:?}");
			let decoded = decoder.decode().expect("a value decodes as a value");
			assert_eq!(decoded.as_ref(), expected.as_ref());
			accepted = true;
		}
	}
	accepted
}

/// RFC 7396 section 2's MergePatch, as written there.
fn merge(target: Value, patch: Value) -> Value {
	let Value::Object(patch) = patch else {
		return patch;
	};
	let mut target = match target {
		Value::Object(target) => target,
		_ => serde_json::Map::new(),
	};
	for (name, value) in patch {
		if value.is_null() {
			target.retain(|k, _| k != &name);
		} else {
			let slot = target.entry(name).or_insert(Value::Null);
			*slot = merge(slot.take(), value);
		}
	}
	Value::Object(target)
}

/// Window groups, as a consumer reads them until a frame fails, which ends it.
///
/// Every index is reported once, in order, in a checkpoint, push or skip. A pop covers only indices
/// already reported, never one popped before; and the decoder's range never runs backwards.
fn window(groups: &[Vec<&[u8]>]) -> bool {
	let mut decoder = window::Decoder::<Value>::new(window::consumer::Config::default());
	let mut events = Events::default();
	let mut accepted = false;
	for frames in groups {
		let mut group = decoder.group();
		for frame in frames {
			if group.decode(frame).is_err() {
				return accepted;
			}
			accepted = true;
			while let Some(event) = group.next_event() {
				events.observe(event);
			}
			let range = group.range();
			assert!(range.start <= range.end, "{range:?}");
			assert!(range.start >= events.front, "the window front moved back to {range:?}");
			events.front = range.start;
		}
	}
	accepted
}

/// What a window reader has been told so far.
#[derive(Default)]
struct Events {
	/// The end of the indices delivered or skipped, once one was.
	reported: Option<u64>,
	/// The end of the indices popped.
	popped: u64,
	/// The decoder's front after the last frame.
	front: u64,
}

impl Events {
	fn observe(&mut self, event: window::Event<Value>) {
		match event {
			window::Event::Checkpoint { index, records } => self.report(index..index + records.len() as u64),
			window::Event::Push { index, .. } => self.report(index..index + 1),
			window::Event::Skip(range) => self.report(range),
			window::Event::Pop(range) => {
				assert!(!range.is_empty(), "an empty pop");
				assert!(
					range.start >= self.popped,
					"{range:?} pops again before {}",
					self.popped
				);
				let reported = self.reported.expect("a pop follows a report");
				assert!(range.end <= reported, "{range:?} pops past the {reported} reported");
				self.popped = range.end;
			}
		}
	}

	fn report(&mut self, range: std::ops::Range<u64>) {
		assert!(!range.is_empty(), "an empty checkpoint or skip");
		if let Some(reported) = self.reported {
			assert_eq!(range.start, reported, "{range:?} does not follow the last report");
		}
		self.reported = Some(range.end);
	}
}

/// Stream records, as a consumer reads them: a record that decodes and encodes again decodes back
/// to itself.
fn stream(groups: &[Vec<&[u8]>]) -> bool {
	let mut decoder = stream::Decoder::<Value>::new(stream::Config::default());
	let mut encoder = stream::Encoder::<Value>::new(stream::Config::default());
	let mut accepted = false;
	for frame in groups.iter().flatten() {
		let Ok(record) = decoder.decode(frame) else {
			continue;
		};
		accepted = true;
		// The encoder may refuse nesting the decoder reads; only what it writes must read back.
		if let Ok(encoded) = encoder.encode(&record) {
			let again = decoder.decode(&encoded).expect("an encoded record decodes");
			assert_eq!(again, record);
		}
	}
	accepted
}

/// One input to start a target from.
pub struct Seed {
	/// The target it feeds, a key of [`TARGETS`].
	pub target: &'static str,
	/// The input, selector byte included.
	pub data: Vec<u8>,
}

/// The starting corpus: what each mode's encoder writes for a document that changes, a window that
/// slides, and a log, with every group boundary the encoders chose.
///
/// Every seed is accepted, so the fuzzer starts from frames that reach past the first parse.
pub fn seeds() -> Vec<Seed> {
	let mut seeds = Vec::new();
	let mut add = |selector: u8, frames: Vec<(bool, Vec<u8>)>| {
		let mut data = vec![selector];
		for (index, (keyframe, frame)) in frames.into_iter().enumerate() {
			if index > 0 {
				data.push(SEPARATOR);
				if keyframe {
					data.push(SEPARATOR);
				}
			}
			data.extend_from_slice(&frame);
		}
		seeds.push(Seed { target: "json", data });
	};

	let documents = [
		json!({"name": "bunny", "size": {"width": 1280, "height": 720}, "tags": ["a", "b"]}),
		json!({"name": "bunny", "size": {"width": 1920, "height": 1080}, "tags": ["a", "b"], "live": true}),
		json!({"name": "bunny", "size": {"width": 1920}, "tags": [], "live": true}),
		json!({"name": null, "live": false, "score": 1.5e-7}),
		json!([1, 2, 3]),
		json!({"restart": {"deep": {"deeper": "value"}}}),
	];
	let mut encoder = snapshot::Encoder::<Value>::new(snapshot::Config::default());
	let mut frames = Vec::new();
	for document in &documents {
		if let Some(pending) = encoder.update(document).expect("a document encodes") {
			frames.push((pending.keyframe, pending.payload.to_vec()));
			pending.commit();
		}
	}
	add(0, frames.clone());
	add(3, frames);

	let mut encoder = window::Encoder::<Value>::new(window::Config::default());
	let mut frames = Vec::new();
	let mut record = |pending: window::Pending<'_, Value>| {
		frames.push((pending.keyframe, pending.payload.to_vec()));
		pending.commit();
	};
	for index in 0..4 {
		record(encoder.push(&json!({"index": index})).expect("a record encodes"));
	}
	record(encoder.pop(2).expect("a pop encodes").expect("the window holds two"));
	record(encoder.snapshot().expect("a header encodes"));
	record(encoder.push(&json!("after the roll")).expect("a record encodes"));
	add(1, frames);
	// A late joiner's header, which skips the records it never saw.
	add(1, vec![(true, br#"{"offset":5,"start":7,"records":[1,2]}"#.to_vec())]);

	let mut encoder = stream::Encoder::<Value>::new(stream::Config::default());
	let frames = documents
		.iter()
		.map(|document| (false, encoder.encode(document).expect("a record encodes").to_vec()))
		.collect();
	add(2, frames);

	seeds
}

#[cfg(test)]
mod tests {
	use super::*;

	fn target(name: &str) -> Target {
		TARGETS
			.iter()
			.find(|(target, _)| *target == name)
			.unwrap_or_else(|| panic!("no such target: {name}"))
			.1
	}

	/// Every seed is accepted, and every target has one.
	///
	/// A corpus the parser refuses leaves the fuzzer mutating noise against an early `return`.
	#[test]
	fn seeds_are_accepted() {
		let seeds = seeds();
		for (name, _) in TARGETS {
			assert!(seeds.iter().any(|seed| seed.target == *name), "no seed for {name}");
		}
		for (index, seed) in seeds.iter().enumerate() {
			assert!(target(seed.target)(&seed.data), "{} seed {index} refused", seed.target);
		}
	}

	/// The reference merge is RFC 7396's: its appendix A examples.
	#[test]
	fn merge_matches_the_rfc() {
		let cases = [
			(json!({"a": "b"}), json!({"a": "c"}), json!({"a": "c"})),
			(json!({"a": "b"}), json!({"b": "c"}), json!({"a": "b", "b": "c"})),
			(json!({"a": "b"}), json!({"a": null}), json!({})),
			(json!({"a": "b", "b": "c"}), json!({"a": null}), json!({"b": "c"})),
			(json!({"a": ["b"]}), json!({"a": "c"}), json!({"a": "c"})),
			(json!({"a": "c"}), json!({"a": ["b"]}), json!({"a": ["b"]})),
			(
				json!({"a": {"b": "c"}}),
				json!({"a": {"b": "d", "c": null}}),
				json!({"a": {"b": "d"}}),
			),
			(json!({"a": [{"b": "c"}]}), json!({"a": [1]}), json!({"a": [1]})),
			(json!(["a", "b"]), json!(["c", "d"]), json!(["c", "d"])),
			(json!({"a": "b"}), json!(["c"]), json!(["c"])),
			(json!({"a": "foo"}), json!(null), json!(null)),
			(json!({"a": "foo"}), json!("bar"), json!("bar")),
			(json!({"e": null}), json!({"a": 1}), json!({"e": null, "a": 1})),
			(json!([1, 2]), json!({"a": "b", "c": null}), json!({"a": "b"})),
			(json!({}), json!({"a": {"bb": {"ccc": null}}}), json!({"a": {"bb": {}}})),
		];
		for (target, patch, expected) in cases {
			assert_eq!(merge(target, patch.clone()), expected, "{patch}");
		}
	}

	/// Replay the inputs committed under `fuzz/regressions/`, so a bug the fuzzer found stays
	/// fixed on the stable toolchain, in the suite CI already runs.
	#[test]
	fn regressions() {
		let root =
			std::path::PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("cargo sets CARGO_MANIFEST_DIR"))
				.join("fuzz/regressions");

		for (name, target) in TARGETS {
			let dir = root.join(name);
			// Skip only a missing directory, so an unreadable one fails instead of passing empty.
			if !dir.try_exists().expect("could not check the regression directory") {
				continue;
			}
			for entry in std::fs::read_dir(&dir).expect("could not read the regression directory") {
				let path = entry.expect("could not read the regression directory").path();
				let data = std::fs::read(&path).expect("could not read a regression input");
				target(&data);
			}
		}
	}
}

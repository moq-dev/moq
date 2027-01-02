//! Test support, enabled by the `_fuzz` feature: the `archive` fuzz target body, plus its seeds.
//!
//! A consumer decodes whatever the store holds: object tables, `end` markers, and the keys it
//! lists. The body lives here rather than in the root `fuzz/` package's shims because the layout is
//! private, and so the tests below replay it on stable.
//!
//! It tracks the crate's internals, so it can change in any release. See `fuzz/README.md` for
//! the workflow.

use bytes::Bytes;
use futures_util::{FutureExt, stream};

use crate::Error;
use crate::layout::{
	At, End, Entry, Frame, Name, Object, SkipRecord, Start, Summary, Table, parse_skip, parse_track, skip_name,
};
use crate::path::encode_track;

/// One fuzz target body: it returns whether the input decoded.
pub type Target = fn(&[u8]) -> bool;

/// Every target, keyed by the name of its `fuzz/fuzz_targets/moq-archive/<name>.rs` shim.
pub const TARGETS: &[(&str, Target)] = &[("archive", archive)];

/// What the leading byte, modulo their count, decodes the rest as.
#[derive(Clone, Copy)]
enum Kind {
	/// An object of a track without a timescale.
	Untimed,
	/// An object of a track with a timescale.
	Timed,
	/// A track's `end` marker.
	End,
	/// The last segment of a key, as a track's directory or an entry under it.
	Key,
	/// A skip-only record.
	Skip,
}

const KINDS: [Kind; 5] = [Kind::Untimed, Kind::Timed, Kind::End, Kind::Key, Kind::Skip];

/// Something a consumer reads from the store, picked by the leading byte.
///
/// - An object that decodes encodes to one that decodes back the same, and its key, resume
///   position, and weight are defined.
/// - An object's summary, read in chunks, agrees with its table.
/// - An `end` that decodes encodes to one that decodes back the same.
/// - A skip-only record that decodes encodes to one that decodes back the same, and the highest
///   sequence read from it without decoding its runs is theirs.
/// - A key segment that parses is the one its parse names: no two segments parse the same.
pub fn archive(data: &[u8]) -> bool {
	let Some((&selector, data)) = data.split_first() else {
		return false;
	};
	match KINDS[selector as usize % KINDS.len()] {
		Kind::Untimed => object(data, false),
		Kind::Timed => object(data, true),
		Kind::End => end(data),
		Kind::Key => key(data),
		Kind::Skip => skip(data),
	}
}

/// A summary of an object read in small chunks is what its whole table says, and only a skip run
/// over an entry tells the two apart.
pub(crate) fn summary(data: &[u8], timed: bool) {
	let size = data.len() as u64;
	let chunks = data
		.chunks(1 + data.len() % 13)
		.map(|chunk| Ok(Bytes::copy_from_slice(chunk)));
	let summary = Summary::read(stream::iter(chunks), size, timed)
		.now_or_never()
		.expect("every chunk is ready");
	let table = Table::decode(data, size, timed).map(|table| {
		let table = table.expect("a whole object holds its table");
		Summary {
			start: table.start().expect("a decoded table has an entry"),
			last: table.entries.last().expect("a decoded table has an entry").sequence,
			next: table.next().expect("a decoded table has a next position"),
		}
	});
	// scan:allow(error-branch, test): the one refusal a summary may miss is a skip over an entry
	match (summary, table) {
		(Ok(summary), Ok(table)) => assert_eq!(summary, table, "{data:?}"),
		(Err(_), Err(_)) => {}
		(Ok(_), Err(Error::Sequence)) if Table::skips_only_interior_entries(data, timed) => {}
		(summary, table) => panic!("{summary:?} is not {table:?}: {data:?}"),
	}
}

fn object(data: &[u8], timed: bool) -> bool {
	summary(data, timed);
	let Ok(object) = Object::decode(data, timed) else {
		return false;
	};
	let version = match object.skips {
		None => 2,
		Some(_) => 3,
	};
	let encoded = object
		.encode(version, timed)
		.unwrap_or_else(|err| panic!("{object:?} does not encode: {err}"));
	let again =
		Object::decode(encoded.clone(), timed).unwrap_or_else(|err| panic!("{encoded:?} does not decode: {err}"));
	assert_eq!(again, object, "{data:?}");
	let start = object.start().expect("a decoded object has an entry");
	let name = start.name().expect("a decoded object's start is within the IDs");
	assert_eq!(Name::parse(&name).expect("an object key parses"), Name::Object(start));
	object.next().expect("a decoded object has a next position");
	object.timestamp();

	// A table read as a prefix is `None` until it is whole, then the same whatever follows it.
	let size = encoded.len() as u64;
	let table = Table::decode(&encoded, size, timed)
		.expect("an encoded object has a table")
		.expect("a whole object holds its table");
	table.weight();
	let len = table.entries[0].payload.start as usize;
	assert_eq!(
		Table::decode(&encoded[..len], size, timed).unwrap(),
		Some(table),
		"{data:?}"
	);
	assert_eq!(
		Table::decode(&encoded[..len - 1], size, timed).unwrap(),
		None,
		"{data:?}"
	);
	true
}

fn end(data: &[u8]) -> bool {
	let Ok(end) = End::decode(data) else {
		return false;
	};
	let encoded = end
		.encode()
		.unwrap_or_else(|err| panic!("{end:?} does not encode: {err}"));
	let again = End::decode(&encoded).unwrap_or_else(|err| panic!("{encoded:?} does not decode: {err}"));
	assert_eq!(again, end, "{data:?}");
	true
}

fn key(data: &[u8]) -> bool {
	let Ok(segment) = std::str::from_utf8(data) else {
		return false;
	};
	let mut accepted = false;
	if let Ok(name) = Name::parse(segment) {
		match name {
			Name::Object(start) => assert_eq!(start.name().expect("a parsed start is within the IDs"), segment),
			Name::Info | Name::End => {}
		}
		accepted = true;
	}
	if let Ok(seq) = parse_skip(segment) {
		assert_eq!(skip_name(seq).expect("a parsed skip seq is within the IDs"), segment);
		accepted = true;
	}
	if let Ok(track) = parse_track(segment) {
		assert_eq!(encode_track(&track).expect("a parsed track encodes"), segment);
		accepted = true;
	}
	accepted
}

fn skip(data: &[u8]) -> bool {
	let record = SkipRecord::decode(data);
	let high = record
		.as_ref()
		.ok()
		.and_then(|record| Some(record.skips.last()?.end - 1));
	assert_eq!(SkipRecord::decode_high(data).ok(), high, "{data:?}");
	let Ok(record) = record else {
		return false;
	};
	let encoded = record
		.encode(3)
		.unwrap_or_else(|err| panic!("{record:?} does not encode: {err}"));
	let again = SkipRecord::decode(&encoded).unwrap_or_else(|err| panic!("{encoded:?} does not decode: {err}"));
	assert_eq!(again, record, "{data:?}");
	true
}

/// One input to start a target from.
pub struct Seed {
	/// The target it feeds, a key of [`TARGETS`].
	pub target: &'static str,
	/// The input, selector byte included.
	pub data: Vec<u8>,
}

/// The starting corpus: objects with and without timestamps, an end-only object, `end`
/// markers at either end of the IDs, and keys of every kind.
pub fn seeds() -> Vec<Seed> {
	let mut seeds = Vec::new();
	let mut push = |kind: Kind, bytes: &[u8]| {
		let mut data = vec![kind as u8];
		data.extend_from_slice(bytes);
		seeds.push(Seed {
			target: "archive",
			data,
		});
	};

	let frame = |timestamp, payload: &'static [u8]| Frame {
		timestamp,
		payload: Bytes::from_static(payload),
	};
	let timed = Object {
		frame_start: 4,
		entries: vec![
			Entry {
				sequence: 3,
				end: Some(10),
				frames: vec![frame(Some(10), b"a"), frame(Some(9), b"bb")],
			},
			Entry {
				sequence: 7,
				end: None,
				frames: vec![frame(Some(crate::ID_MAX), b"ccc")],
			},
		],
		skips: None,
	};
	push(Kind::Timed, &timed.encode(2, true).expect("a seed encodes"));
	let v3_timed = Object {
		skips: Some(std::iter::once(4..6).collect()),
		..timed.clone()
	};
	push(Kind::Timed, &v3_timed.encode(3, true).expect("a seed encodes"));
	let untimed = Object {
		frame_start: 0,
		entries: vec![Entry {
			sequence: crate::ID_MAX,
			end: None,
			frames: vec![frame(None, b"x"), frame(None, b"yz")],
		}],
		skips: None,
	};
	push(Kind::Untimed, &untimed.encode(2, false).expect("a seed encodes"));
	let v3_untimed = Object {
		skips: Some(vec![0..2, 5..crate::ID_MAX]),
		..untimed.clone()
	};
	push(Kind::Untimed, &v3_untimed.encode(3, false).expect("a seed encodes"));
	let end_only = Object {
		frame_start: 3,
		entries: vec![Entry {
			sequence: 7,
			end: Some(u64::MAX),
			frames: Vec::new(),
		}],
		skips: None,
	};
	push(Kind::Untimed, &end_only.encode(2, false).expect("a seed encodes"));
	let v3_end_only = Object {
		skips: Some(Vec::new()),
		..end_only.clone()
	};
	push(Kind::Untimed, &v3_end_only.encode(3, false).expect("a seed encodes"));

	for at in [
		At { group: 5, frame: 3 },
		At {
			group: crate::ID_MAX + 1,
			frame: 0,
		},
	] {
		push(Kind::End, &End::Finish(at).encode().expect("a seed encodes"));
	}

	let skip_record = SkipRecord {
		skips: vec![0..2, 5..8, crate::ID_MAX..crate::ID_MAX + 1],
	};
	push(Kind::Skip, &skip_record.encode(3).expect("a seed encodes"));

	let start = Start {
		group: crate::ID_MAX,
		frame: 2,
	};
	push(Kind::Key, start.name().expect("a seed names").as_bytes());
	push(Kind::Key, skip_name(crate::ID_MAX).expect("a seed names").as_bytes());
	push(Kind::Key, b".info");
	push(Kind::Key, b"end");
	push(
		Kind::Key,
		encode_track("catalog.json").expect("a seed encodes").as_bytes(),
	);
	seeds
}

#[cfg(test)]
mod tests {
	use super::*;

	/// Every seed is accepted, so the fuzzer starts from inputs that reach past the first field.
	#[test]
	fn seeds_are_accepted() {
		for (index, seed) in seeds().iter().enumerate() {
			let (_, target) = TARGETS.iter().find(|(name, _)| *name == seed.target).unwrap();
			assert!(target(&seed.data), "{} seed {index} refused", seed.target);
		}
	}

	/// Every invariant holds near each seed too, where most inputs are almost valid.
	#[test]
	fn mutated_seeds() {
		let mut state = 0x9e37_79b9_7f4a_7c15u64;
		let mut random = |below: usize| {
			state ^= state << 13;
			state ^= state >> 7;
			state ^= state << 17;
			(state % below as u64) as usize
		};
		let (mut accepted, mut refused) = (0, 0);
		for seed in seeds() {
			for _ in 0..5_000 {
				let mut data = seed.data.clone();
				for _ in 0..1 + random(3) {
					// Past the selector, mostly to another small value, as most fields hold.
					let at = 1 + random(data.len() - 1);
					let byte = [random(12), random(256)][random(2)] as u8;
					match random(4) {
						0 => data.insert(at, byte),
						1 if data.len() > 2 => drop(data.remove(at)),
						_ => data[at] = byte,
					}
				}
				match archive(&data) {
					true => accepted += 1,
					false => refused += 1,
				}
			}
		}
		assert!(
			accepted > 1000 && refused > 1000,
			"{accepted} accepted, {refused} refused"
		);
	}

	/// The inputs under `fuzz/refused/` are out of the format's range (IDs past `ID_MAX`), so
	/// a decoder that starts taking one fails here rather than round-tripping it unnoticed.
	#[test]
	fn refused() {
		let root =
			std::path::PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("cargo sets CARGO_MANIFEST_DIR"))
				.join("fuzz/refused");
		for (name, target) in TARGETS {
			let entries = std::fs::read_dir(root.join(name)).expect("could not read the refused directory");
			for entry in entries {
				let path = entry.expect("could not read the refused directory").path();
				let data = std::fs::read(&path).expect("could not read a refused input");
				assert!(!target(&data), "{} accepted", path.display());
			}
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
			let entries = std::fs::read_dir(&dir).expect("could not read the regression directory");
			for entry in entries {
				let path = entry.expect("could not read the regression directory").path();
				let data = std::fs::read(&path).expect("could not read a regression input");
				target(&data);
			}
		}
	}
}

use super::*;
use crate::coding::Encode;

const VERSION: Version = Version::Lite07;

fn path(base: u64, keep: u64, rest: &str) -> PathRef {
	PathRef {
		base,
		keep,
		rest: Path::new(rest).unwrap(),
	}
}

fn literal(suffix: &str) -> PathRef {
	path(0, 0, suffix)
}

#[test]
fn resolves_a_path_head() {
	let mut decoder = AnnounceDecoder::default();
	decoder.start(Some(literal("pid/private/channel_1/health-1"))).unwrap();

	// Three leading segments of the latest START.
	let suffix = decoder.start(Some(path(1, 3, "health-2"))).unwrap().unwrap();
	assert_eq!(suffix.as_str(), "pid/private/channel_1/health-2");
}

#[test]
fn keeps_the_whole_path() {
	let mut decoder = AnnounceDecoder::default();
	decoder.start(Some(literal("a/b"))).unwrap();
	// A full keep with a rest names a route beneath the base's: not a duplicate,
	// since the rest extends it.
	let suffix = decoder.start(Some(path(1, 2, "c"))).unwrap().unwrap();
	assert_eq!(suffix.as_str(), "a/b/c");
	// And a full keep with an empty rest copies it whole.
	let suffix = decoder.start(Some(path(1, 3, ""))).unwrap().unwrap();
	assert_eq!(suffix.as_str(), "a/b/c");
}

#[test]
fn a_new_stream_has_no_base() {
	let mut decoder = AnnounceDecoder::default();
	assert!(matches!(
		decoder.start(Some(path(1, 0, "a"))),
		Err(Error::ProtocolViolation)
	));
}

#[test]
fn rejects_a_retired_or_unassigned_base() {
	let mut decoder = AnnounceDecoder::default();
	decoder.start(Some(literal("a"))).unwrap();
	decoder.start(Some(literal("b"))).unwrap();
	decoder.end(0).unwrap();

	// Id 0 is two back, and retired.
	assert!(matches!(
		decoder.start(Some(path(2, 1, "x"))),
		Err(Error::ProtocolViolation)
	));
	// Three back was never assigned.
	assert!(matches!(
		decoder.start(Some(path(3, 0, "x"))),
		Err(Error::ProtocolViolation)
	));
	// Id 1 is still live, so reusing it works after the END.
	let suffix = decoder.start(Some(path(1, 1, "x"))).unwrap().unwrap();
	assert_eq!(suffix.as_str(), "b/x");
}

#[test]
fn rejects_a_keep_longer_than_the_base() {
	let mut decoder = AnnounceDecoder::default();
	decoder.start(Some(literal("a/b"))).unwrap();
	assert!(matches!(
		decoder.start(Some(path(1, 3, "x"))),
		Err(Error::ProtocolViolation)
	));
}

/// A resolved path past the limits is content the peer forwarded: refused, its id
/// still assigned, and a base naming it refused too.
#[test]
fn refuses_a_resolved_path_too_deep() {
	let mut decoder = AnnounceDecoder::default();
	let deep = vec!["x"; Path::MAX_PARTS].join("/");
	decoder.start(Some(literal(&deep))).unwrap();
	assert_eq!(decoder.start(Some(path(1, Path::MAX_PARTS as u64, "y"))).unwrap(), None);
	assert_eq!(decoder.last(), 1);
	assert_eq!(decoder.start(Some(path(1, 1, "z"))).unwrap(), None);
	decoder.end(1).unwrap();
	assert!(matches!(decoder.end(1), Err(Error::ProtocolViolation)));
	// A start refused before its suffix resolved takes an id all the same.
	assert_eq!(decoder.start(None).unwrap(), None);
	assert_eq!(decoder.last(), 3);
}

#[test]
fn refuses_a_resolved_path_too_long() {
	let mut decoder = AnnounceDecoder::default();
	let head = "x".repeat(Path::MAX_BYTES - 2);
	decoder.start(Some(literal(&head))).unwrap();

	// `head/y` is exactly the limit, and one byte more is refused.
	let suffix = decoder.start(Some(path(1, 1, "y"))).unwrap().unwrap();
	assert_eq!(suffix.len(), Path::MAX_BYTES);
	assert_eq!(decoder.start(Some(path(1, 1, "yz"))).unwrap(), None);
}

/// Encode a START with `encoder`, decode it with `decoder`, and check that the
/// resolved suffix matches the input. Returns its id and wire size.
fn start(encoder: &mut AnnounceEncoder, decoder: &mut AnnounceDecoder, suffix: &str) -> (u64, usize) {
	let (id, wire) = encoder.start(Path::new(suffix).unwrap());
	let size = wire.encode_bytes(VERSION).unwrap().len();
	assert_eq!(decoder.start(Some(wire)).unwrap().unwrap().as_str(), suffix);
	(id.unwrap(), size)
}

#[test]
fn encoder_output_decodes_to_its_input() {
	let mut encoder = AnnounceEncoder::new(VERSION);
	let mut decoder = AnnounceDecoder::default();

	let mut ids = Vec::new();
	for n in 0..40u64 {
		let suffix = format!("pid{}/private/channel_{}/stream-health-{}", n % 4, n % 7, n);
		let (id, _) = start(&mut encoder, &mut decoder, &suffix);
		ids.push(id);
		// Retire every third one so bases come and go.
		if n % 3 == 0 {
			let id = ids.remove(0);
			encoder.end(id);
			decoder.end(id).unwrap();
		}
	}

	// A later START still matches what the encoder remembers.
	start(&mut encoder, &mut decoder, "pid0/private/channel_0/x");
}

#[test]
fn encoder_picks_the_longest_shared_head() {
	let mut encoder = AnnounceEncoder::new(VERSION);
	let mut decoder = AnnounceDecoder::default();
	start(&mut encoder, &mut decoder, "a/b/c");
	// Shares a byte prefix with `a/b/d`, but no second segment.
	start(&mut encoder, &mut decoder, "a/b-z");

	let (_, wire) = encoder.start(Path::from_static("a/b/d"));
	assert_eq!(wire, path(2, 2, "d"));
}

/// An escaped `/` stays inside its part, and a run of `\\` before a `/` leaves that `/` bare,
/// so `keep` counts decoded parts and a head never ends inside an escape.
#[test]
fn keeps_whole_parts_across_an_escape() {
	let mut encoder = AnnounceEncoder::new(VERSION);
	let mut decoder = AnnounceDecoder::default();
	start(&mut encoder, &mut decoder, r"room/a\/b/cam-1");
	start(&mut encoder, &mut decoder, r"room/c\\/d/cam-1");

	// `room` and `a\/b` are two parts.
	let (_, wire) = encoder.start(Path::from_static(r"room/a\/b/cam-2"));
	assert_eq!(wire, path(2, 2, "cam-2"));
	let suffix = decoder.start(Some(wire)).unwrap().unwrap();
	assert_eq!(suffix.as_str(), r"room/a\/b/cam-2");

	// `c\\` ends in an escaped backslash, so its `/` separates.
	let (_, wire) = encoder.start(Path::from_static(r"room/c\\/e"));
	assert_eq!(wire, path(2, 2, "e"));
	let suffix = decoder.start(Some(wire)).unwrap().unwrap();
	assert_eq!(suffix.as_str(), r"room/c\\/e");

	// A keep of 2 on `room/a\/b/cam-1` is the whole `a\/b` part, never `room/a\`; the
	// previous release would read it as 3 parts.
	let suffix = decoder.start(Some(path(4, 2, "x"))).unwrap().unwrap();
	assert_eq!(suffix.as_str(), r"room/a\/b/x");
	// And one more than it has is refused.
	assert!(matches!(
		decoder.start(Some(path(5, 4, "x"))),
		Err(Error::ProtocolViolation)
	));
}

/// Every pair of paths up to depth three over parts that hold `\/` and `\\`: the encoder's
/// output for the second always resolves to it against the first.
#[test]
fn every_escaped_pair_round_trips() {
	let parts = ["a", r"b\/c", r"d\\", r"e\\\/f"];
	let mut paths = vec![];
	for len in 1..=3u32 {
		for n in 0..parts.len().pow(len) {
			let picked: Vec<_> = (0..len).map(|i| parts[n / parts.len().pow(i) % parts.len()]).collect();
			paths.push(picked.join("/"));
		}
	}
	for first in &paths {
		for second in &paths {
			let mut encoder = AnnounceEncoder::new(VERSION);
			let mut decoder = AnnounceDecoder::default();
			start(&mut encoder, &mut decoder, first);
			start(&mut encoder, &mut decoder, second);
		}
	}
}

#[test]
fn encoder_sends_literal_when_nothing_is_shared() {
	let mut encoder = AnnounceEncoder::new(VERSION);
	let mut decoder = AnnounceDecoder::default();
	start(&mut encoder, &mut decoder, "a");
	let (_, wire) = encoder.start(Path::from_static("b"));
	assert_eq!(wire, PathRef::literal(Path::from_static("b")));
}

#[test]
fn lite06_assigns_ids_without_bases() {
	let mut encoder = AnnounceEncoder::new(Version::Lite06);
	let (id, _) = encoder.start(Path::from_static("a/b"));
	assert_eq!(id, Some(0));
	let (id, wire) = encoder.start(Path::from_static("a/c"));
	assert_eq!(id, Some(1));
	assert_eq!(wire, PathRef::literal(Path::from_static("a/c")));
	encoder.end(0);
}

/// A compressed stream pinned byte for byte. `js/net/src/lite/announce.test.ts` decodes
/// this hex too.
const GOLDEN: &str = "001600000a726f6f6d2f612f63616d01610000000000ff00000f0102036d696301610000000000ff0002070000000000ff0001020100000d0201016201610000000000ff00";

#[cfg(feature = "async")]
fn golden() -> Vec<crate::fuzz::Announced> {
	use crate::fuzz::Announced;
	// No relay announced these again, so their chains are empty.
	vec![
		Announced::Start(Path::from_static("room/a/cam"), vec![]),
		Announced::Start(Path::from_static("room/a/mic"), vec![]),
		Announced::Update(0, vec![]),
		Announced::End(1),
		Announced::Start(Path::from_static("room/b"), vec![]),
	]
}

#[test]
#[cfg(feature = "async")]
fn golden_stream_is_pinned() {
	let encoded = crate::fuzz::encode_announces(&golden(), true);
	let hex: String = encoded.iter().map(|b| format!("{b:02x}")).collect();
	assert_eq!(hex, GOLDEN);
	assert_eq!(crate::fuzz::decode_announces(&encoded, true), golden());
}

/// A compressed stream whose bases keep parts holding `\/` and `\\`, pinned byte for byte;
/// `js/net/src/lite/announce.test.ts` decodes this hex too.
const GOLDEN_ESCAPED: &str = "001b00000f726f6f6d2f615c2f622f63616d2d3101610000000000ff00001701010b635c5c2f642f63616d2d3101610000000000ff00001102020563616d2d3201610000000000ff00000d0202016501610000000000ff00";

#[cfg(feature = "async")]
fn golden_escaped() -> Vec<crate::fuzz::Announced> {
	use crate::fuzz::Announced;
	vec![
		Announced::Start(Path::from_static(r"room/a\/b/cam-1"), vec![]),
		Announced::Start(Path::from_static(r"room/c\\/d/cam-1"), vec![]),
		Announced::Start(Path::from_static(r"room/a\/b/cam-2"), vec![]),
		Announced::Start(Path::from_static(r"room/c\\/e"), vec![]),
	]
}

#[test]
#[cfg(feature = "async")]
fn golden_escaped_stream_is_pinned() {
	let encoded = crate::fuzz::encode_announces(&golden_escaped(), true);
	let hex: String = encoded.iter().map(|b| format!("{b:02x}")).collect();
	assert_eq!(hex, GOLDEN_ESCAPED);
	assert_eq!(crate::fuzz::decode_announces(&encoded, true), golden_escaped());
}

/// The literal lite-07 stream `js/net` writes for the same announcements, never picking a
/// base; `js/net/src/lite/announce.test.ts` pins its encoder to it.
const JS_LITERAL: &str = "001600000a726f6f6d2f612f63616d01610000000000ff00001600000a726f6f6d2f612f6d696301610000000000ff0002070000000000ff00010201000012000006726f6f6d2f6201610000000000ff00";

#[test]
#[cfg(feature = "async")]
fn js_literal_stream_decodes() {
	let bytes: Vec<u8> = (0..JS_LITERAL.len())
		.step_by(2)
		.map(|i| u8::from_str_radix(&JS_LITERAL[i..i + 2], 16).unwrap())
		.collect();
	assert_eq!(crate::fuzz::decode_announces(&bytes, true), golden());
}

/// A lite-06 start for a path that opens with U+FEFF, which is text and not a byte order mark;
/// `js/net/src/lite/announce.test.ts` pins its encoder and decoder to the same bytes.
const BOM_LITE06: &str = "00150aefbbbf636f6e636572740000ffffffffffffffff";

#[test]
#[cfg(feature = "async")]
fn a_leading_bom_is_part_of_the_path() {
	let announced = vec![crate::fuzz::Announced::Start(
		Path::from_static("\u{feff}concert"),
		vec![],
	)];
	let encoded = crate::fuzz::encode_announces(&announced, false);
	let hex: String = encoded.iter().map(|b| format!("{b:02x}")).collect();
	assert_eq!(hex, BOM_LITE06);
	assert_eq!(crate::fuzz::decode_announces(&encoded, false), announced);
}

/// A stream that once held a burst of live announcements gives back the room for them as
/// they end, rather than holding it for as long as the stream lives.
#[test]
fn ended_announcements_give_back_their_room() {
	const BURST: u64 = 4096;
	// Far below room for the whole burst, whatever the table rounds to.
	const DRAINED: usize = BURST as usize / 8;

	let mut encoder = AnnounceEncoder::new(VERSION);
	let mut decoder = AnnounceDecoder::default();
	let mut wires = Vec::new();
	for i in 0..BURST {
		let (id, wire) = encoder.start(Path::new(&format!("room/{i}")).unwrap());
		assert_eq!(id, Some(i));
		wires.push(wire);
	}
	for wire in wires {
		decoder.start(Some(wire)).unwrap();
	}
	// Refused paths take ids too.
	for _ in 0..BURST {
		decoder.start(None).unwrap();
	}

	// One stays live, holding the trie's `room` node and its table of children.
	for id in 1..BURST {
		encoder.end(id);
	}
	for id in 1..2 * BURST {
		decoder.end(id).unwrap();
	}

	assert!(
		encoder.live.suffixes.capacity() <= DRAINED,
		"{}",
		encoder.live.suffixes.capacity()
	);
	let room = &encoder.heads.children["room"];
	assert!(room.children.capacity() <= DRAINED, "{}", room.children.capacity());
	assert!(
		decoder.live.suffixes.capacity() <= DRAINED,
		"{}",
		decoder.live.suffixes.capacity()
	);
	assert!(decoder.refused.capacity() <= DRAINED, "{}", decoder.refused.capacity());
}

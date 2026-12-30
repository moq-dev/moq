use super::*;

#[test]
fn reserved_namespaces_keep_exact_tuple_fields_and_draft_boundaries() {
	for (fields, reserved) in [
		(vec!["."], true),
		(vec![".", "child"], true),
		(vec![".session"], true),
		(vec![".session", "extension"], true),
		(vec![".session/extension"], false),
		(vec![".application"], false),
		(vec![".sessionish"], false),
	] {
		let path = from_tuple(&fields).unwrap();
		assert_eq!(
			refusal(&path, super::super::Version::Draft22).is_some(),
			reserved,
			"{fields:?}"
		);
		assert!(refusal(&path, super::super::Version::Draft18).is_none());
	}
}
use crate::coding::Form;

const FORM: Form = Form::LeadingOnes;

fn encode_ns(path: &str) -> Vec<u8> {
	encode_path(&crate::Path::try_from(path.to_string()).unwrap())
}

fn encode_path(path: &Path) -> Vec<u8> {
	let mut buf = Vec::new();
	encode_namespace(&mut Encoder::new(&mut buf, FORM), path).unwrap();
	buf
}

fn decode_ns(bytes: &[u8]) -> Path {
	decode_namespace(&mut Decoder::new(bytes, FORM)).unwrap()
}

fn encode_tuple(parts: &[&str]) -> Vec<u8> {
	let mut buf = Vec::new();
	let mut w = Encoder::new(&mut buf, FORM);
	w.varint(parts.len() as u64).unwrap();
	for part in parts {
		w.string(part).unwrap();
	}
	buf
}

#[test]
fn empty_encodes_as_zero_length_tuple() {
	let bytes = encode_ns("");
	// Should be a single byte: varint 0 (zero parts)
	assert_eq!(bytes, vec![0x00]);
}

#[test]
fn empty_round_trip() {
	let bytes = encode_ns("");
	let decoded = decode_ns(&bytes);
	assert_eq!(decoded.as_str(), "");
}

#[test]
fn single_part_round_trip() {
	let bytes = encode_ns("test");
	let decoded = decode_ns(&bytes);
	assert_eq!(decoded.as_str(), "test");
}

#[test]
fn single_part_encodes_count_one() {
	let bytes = encode_ns("test");
	assert_eq!(bytes[0], 0x01);
}

#[test]
fn multi_part_round_trip() {
	let bytes = encode_ns("conference/room/123");
	let decoded = decode_ns(&bytes);
	assert_eq!(decoded.as_str(), "conference/room/123");
}

#[test]
fn multi_part_encodes_correct_count() {
	let bytes = encode_ns("a/b/c");
	assert_eq!(bytes[0], 0x03);
}

#[test]
fn slash_in_tuple_part_is_escaped() {
	let tuple = encode_tuple(&["foo/bar", "baz"]);
	let decoded = decode_ns(&tuple);
	assert_eq!(decoded.as_str(), r"foo\/bar/baz");
	assert_eq!(encode_path(&decoded), tuple);
}

#[test]
fn literal_backslash_round_trips() {
	let tuple = encode_tuple(&[r"foo\bar/baz", "qux"]);
	let decoded = decode_ns(&tuple);
	assert_eq!(decoded.as_str(), r"foo\\bar\/baz/qux");
	assert_eq!(encode_path(&decoded), tuple);
}

/// Every valid path a session sends, `\` and `/` included, encodes to a tuple that decodes back to it, so
/// a path crossing the IETF boundary keeps its one spelling.
#[test]
fn every_path_round_trips() {
	let mut texts = vec![String::new()];
	for _ in 0..10 {
		texts = texts
			.iter()
			.flat_map(|text| ['a', '/', '\\'].map(|c| format!("{text}{c}")))
			.collect();
		for text in &texts {
			// What 0.22 refuses is never sent (see `path::sendable`).
			if let Ok(path) = Path::new(text)
				&& crate::path::sendable(&path)
			{
				assert_eq!(decode_ns(&encode_path(&path)), path, "{text:?}");
			}
		}
	}
}

#[test]
fn slashes_at_field_boundaries() {
	// A `/` anywhere in a field escapes to content of one segment, never an empty one.
	for fields in [
		&["/foo", "/bar"][..],
		&["/foo", "b/ar", "/baz"],
		&["/foo", "bar/", "/baz/"],
		&["foo/", "bar"],
		&["/"],
		&["a//"],
		&["//", "/"],
	] {
		let tuple = encode_tuple(fields);
		let decoded = decode_ns(&tuple);
		assert_eq!(decoded.parts().count(), fields.len(), "{fields:?}");
		assert_eq!(
			decoded
				.parts()
				.map(|part| crate::path::unescape(part))
				.collect::<Vec<_>>(),
			fields,
		);
		// What 0.22 refuses is never sent (see `path::sendable`).
		if crate::path::sendable(&decoded) {
			assert_eq!(encode_path(&decoded), tuple, "{fields:?}");
		}
	}
	assert_eq!(decode_ns(&encode_tuple(&["/a/b", "c"])).as_str(), r"\/a\/b/c");
}

/// A namespace of 32 fields stays 32 segments however many of them hold a `/`.
#[test]
fn escaped_separators_never_add_fields() {
	let fields: Vec<String> = (0..Path::MAX_PARTS).map(|i| format!("{i}/{i}")).collect();
	let fields: Vec<&str> = fields.iter().map(String::as_str).collect();
	let tuple = encode_tuple(&fields);
	let decoded = decode_ns(&tuple);
	assert_eq!(decoded.parts().count(), Path::MAX_PARTS);
}

/// TEMPORARY MIGRATION, delete at the 0.24 version cut (see `path::sendable`): a namespace 0.22
/// refuses decodes, and is refused before anything is written.
#[test]
fn a_namespace_0_22_refuses_is_never_sent() {
	for fields in [&["a/"][..], &["a/", "b"], &["/"], &["a/b"; Path::MAX_PARTS]] {
		let path = decode_ns(&encode_tuple(fields));
		assert_eq!(path.parts().count(), fields.len());
		let mut bytes = Vec::new();
		let sent = encode_namespace(&mut Encoder::new(&mut bytes, FORM), &path);
		assert!(matches!(sent, Err(EncodeError::BoundsExceeded)), "{path:?}: {sent:?}");
		let sent = encode_track(&mut Encoder::new(&mut bytes, FORM), &path, "video");
		assert!(matches!(sent, Err(EncodeError::BoundsExceeded)), "{path:?}: {sent:?}");
		assert!(bytes.is_empty(), "refuse before writing");
	}
	let path = decode_ns(&encode_tuple(&["a/b", "/c"]));
	assert_eq!(decode_ns(&encode_path(&path)), path);
}

/// Draft-22 section 8.7: every field holds a byte, and a namespace or a whole Full Track
/// Name holds at most 4096.
#[test]
fn names_are_bounded() {
	let decode_track_slice = |bytes: &[u8]| decode_track(&mut Decoder::new(bytes, FORM)).map(|_| ());

	assert!(decode_namespace(&mut Decoder::new(&encode_tuple(&["a", "", "b"]), FORM)).is_err());

	let field = "n".repeat(4096);
	assert!(decode_namespace(&mut Decoder::new(&encode_tuple(&[&field]), FORM)).is_ok());
	let field = "n".repeat(4097);
	assert!(decode_namespace(&mut Decoder::new(&encode_tuple(&[&field]), FORM)).is_err());

	for (namespace, name, ok) in [(4095, 1, true), (4096, 1, false), (2048, 2049, false)] {
		let mut bytes = encode_tuple(&[&"n".repeat(namespace)]);
		Encoder::new(&mut bytes, FORM).string(&"x".repeat(name)).unwrap();
		assert_eq!(decode_track_slice(&bytes).is_ok(), ok, "{namespace} + {name}");
	}
}

/// Separators and escapes count toward a path but not its tuple fields, so every path
/// encodes, while a namespace dense with escaped slashes decodes only if its path fits.
#[test]
fn path_bound_covers_namespace_fields() {
	let segments = ["a"; Path::MAX_PARTS - 1].join("/");
	let deepest = format!("{segments}/{}", "é".repeat(Path::MAX_BYTES / 2 - 31));
	let deepest = Path::new(&deepest).unwrap();
	assert_eq!(deepest.len(), Path::MAX_BYTES);
	assert_eq!(decode_ns(&encode_path(&deepest)), deepest);

	let fits = format!("{}a", "/".repeat(Path::MAX_BYTES / 2 - 1));
	assert_eq!(decode_ns(&encode_tuple(&[&fits])).len(), Path::MAX_BYTES - 1);
	let too_long = format!("{}a", "/".repeat(Path::MAX_BYTES / 2));
	let err = decode_namespace(&mut Decoder::new(&encode_tuple(&[&too_long]), FORM)).unwrap_err();
	assert!(matches!(err, DecodeError::BoundsExceeded), "{err:?}");
}

/// A Full Track Name counts its namespace's field bytes plus its name, and one too long
/// is refused before anything is written.
#[test]
fn full_track_name_is_bounded_on_encode() {
	// 4095 path bytes holding 2048 field bytes.
	let namespace = Path::new(&format!("{}a", r"\\".repeat(Path::MAX_BYTES / 2 - 1))).unwrap();
	for (len, ok) in [(2048, true), (2049, false)] {
		let name = "x".repeat(len);
		let mut bytes = Vec::new();
		let result = encode_track(&mut Encoder::new(&mut bytes, FORM), &namespace, &name);
		assert_eq!(result.is_ok(), ok, "{len}");
		match ok {
			true => assert_eq!(
				decode_track(&mut Decoder::new(&bytes, FORM)).unwrap(),
				(namespace.clone(), name.as_str())
			),
			false => assert!(bytes.is_empty(), "refuse before writing"),
		}
	}
}

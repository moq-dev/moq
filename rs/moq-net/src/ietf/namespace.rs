use crate::{Path, coding::*};

/// A field's bytes with its escapes undone, in pieces. Every `\` in a valid path escapes
/// the `\` or `/` after it.
fn unescape(field: &str) -> impl Iterator<Item = &[u8]> {
	let mut rest = field.as_bytes();
	// Where to look for the next escape: never at the byte an escape just produced.
	let mut from = 0;
	std::iter::from_fn(move || {
		if rest.is_empty() {
			return None;
		}
		let Some(i) = rest[from..].iter().position(|&b| b == b'\\') else {
			return Some(std::mem::take(&mut rest));
		};
		let piece = &rest[..from + i];
		rest = &rest[from + i + 1..];
		from = 1;
		Some(piece)
	})
}

fn unescaped_len(field: &str) -> usize {
	unescape(field).map(<[u8]>::len).sum()
}

// Every `\` and `/` in a field is escaped, the only spelling a path accepts, so each field is
// one path segment and every path returns from its own tuple unchanged. A namespace whose
// separators and escapes push its path past `Path::MAX_BYTES` is refused, as, until the previous
// release is gone, is a field ending in `/` or holding `//`, which `Path::new` refuses.
fn from_tuple(parts: &[&str]) -> Result<Path, crate::path::Error> {
	// Joined on the stack, which `arrayvec` leaves uninitialized, so the path's own copy
	// is the only allocation, and a short path makes none.
	let mut path = arrayvec::ArrayVec::<u8, { Path::MAX_BYTES }>::new();
	let mut push = |b| path.try_push(b).map_err(|_| crate::path::Error::TooLong);
	for (i, part) in parts.iter().enumerate() {
		if i > 0 {
			push(b'/')?;
		}
		for &b in part.as_bytes() {
			if matches!(b, b'/' | b'\\') {
				push(b'\\')?;
			}
			push(b)?;
		}
	}
	Path::new(std::str::from_utf8(&path).expect("escaping keeps UTF-8"))
}

/// Encode a Track Namespace.
pub fn encode_namespace(w: &mut Encoder<'_>, namespace: &Path) -> Result<(), EncodeError> {
	check_fields(namespace)?;
	write_fields(w, namespace)
}

/// Encode a Full Track Name: a Track Namespace, then a Track Name, at most 4096 bytes together.
pub fn encode_track(w: &mut Encoder<'_>, namespace: &Path, name: &str) -> Result<(), EncodeError> {
	check_fields(namespace)?;
	if namespace.parts().map(unescaped_len).sum::<usize>() + name.len() > MAX_BYTES {
		return Err(BoundsExceeded.into());
	}
	write_fields(w, namespace)?;
	w.string(name)
}

fn check_fields(namespace: &Path) -> Result<(), EncodeError> {
	// Each segment is one field, and the fields drop the path's separators and escapes, so
	// `Path::MAX_BYTES` already bounds their bytes. Construction bounds a path's segments too,
	// so this re-checks them where they reach the wire.
	if namespace.parts().count() > Path::MAX_PARTS {
		return Err(BoundsExceeded.into());
	}
	Ok(())
}

/// Write each field straight from the path's text, so encoding copies nothing first.
fn write_fields(w: &mut Encoder<'_>, namespace: &Path) -> Result<(), EncodeError> {
	w.varint(namespace.parts().count() as u64)?;
	for field in namespace.parts() {
		w.varint(unescaped_len(field) as u64)?;
		for piece in unescape(field) {
			w.slice(piece);
		}
	}
	Ok(())
}

/// The most bytes a Track Namespace, or a whole Full Track Name, may hold on the wire.
const MAX_BYTES: usize = 4096;

// Every path encodes as a namespace.
const _: () = assert!(Path::MAX_BYTES <= MAX_BYTES);

/// Decode a namespace tuple, along with the sum of its field lengths.
///
/// Every limit here closes the session as a PROTOCOL_VIOLATION (draft-22 section 8.7):
/// more than 32 fields, an empty field, a field ending in `/` or holding `//` (until the previous
/// release is gone, see `Path::new`), or more than 4096 bytes.
/// So does a namespace too long as a [`Path`], which the draft allows but no path can hold.
fn decode_fields(r: &mut Decoder<'_>) -> Result<(Path, usize), DecodeError> {
	let count = r.varint()?;

	if count == 0 {
		return Ok((Path::empty(), 0));
	}

	if count > Path::MAX_PARTS as u64 {
		return Err(DecodeError::BoundsExceeded);
	}

	// Borrow each field from the wire, so only the joined path allocates.
	let mut parts = [""; Path::MAX_PARTS];
	let parts = &mut parts[..count as usize];
	let mut size = 0;
	for part in parts.iter_mut() {
		*part = r.str()?;
		if part.is_empty() {
			return Err(DecodeError::InvalidValue);
		}
		size += part.len();
		if size > MAX_BYTES {
			return Err(DecodeError::BoundsExceeded);
		}
	}

	Ok((from_tuple(parts)?, size))
}

/// Decode a Track Namespace.
pub fn decode_namespace(r: &mut Decoder<'_>) -> Result<Path, DecodeError> {
	Ok(decode_fields(r)?.0)
}

/// Decode a Full Track Name: a Track Namespace, then a Track Name, at most 4096 bytes together.
pub fn decode_track<'a>(r: &mut Decoder<'a>) -> Result<(Path, &'a str), DecodeError> {
	let (namespace, size) = decode_fields(r)?;
	let name = r.str()?;
	if size + name.len() > MAX_BYTES {
		return Err(DecodeError::BoundsExceeded);
	}
	Ok((namespace, name))
}

/// Session namespaces belong to the transport, and none of our extensions defines one.
pub(super) fn refusal(namespace: &Path, version: super::Version) -> Option<super::RequestError<'static>> {
	if matches!(version, super::Version::Draft18) {
		return None;
	}
	// Reserved literals contain no escapes, so the first field compares as written.
	if !matches!(namespace.parts().next(), Some("." | ".session")) {
		return None;
	}
	Some(super::RequestError::refuse(
		&crate::Error::Stream(crate::StreamError::NotFound),
		super::error::request::Kind::Subscribe,
		"reserved namespace does not exist",
		version,
	))
}

#[cfg(test)]
mod tests {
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

	/// Every valid path, `\` and `/` included, encodes to a tuple that decodes back to it, so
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
				if let Ok(path) = Path::new(text) {
					assert_eq!(decode_ns(&encode_path(&path)), path, "{text:?}");
				}
			}
		}
	}

	#[test]
	fn slashes_at_field_boundaries() {
		// A `/` anywhere in a field escapes to content of one segment, never an empty one.
		for fields in [&["/foo", "/bar"][..], &["/foo", "b/ar", "/baz"]] {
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
			assert_eq!(encode_path(&decoded), tuple, "{fields:?}");
		}
		assert_eq!(decode_ns(&encode_tuple(&["/a/b", "c"])).as_str(), r"\/a\/b/c");

		// TEMPORARY MIGRATION, delete at the next version cut and move these up: a field ending
		// in `/`, or holding `//`, spells a bare `/` beside an escaped one, which the previous
		// release would trim or collapse into another path, so it is refused until it is gone.
		for fields in [
			&["/foo", "bar/", "/baz/"][..],
			&["foo/", "bar"],
			&["/"],
			&["a//"],
			&["//", "/"],
		] {
			let tuple = encode_tuple(fields);
			let err = decode_namespace(&mut Decoder::new(&tuple, FORM)).unwrap_err();
			assert!(matches!(err, DecodeError::InvalidValue), "{fields:?}: {err:?}");
		}
	}

	/// A namespace of 32 fields stays 32 segments however many of them hold a `/`. Until the
	/// previous release is gone, `Path::depth` still counts each escaped `/`, so an origin
	/// refuses to publish this one and no lite peer is ever sent it.
	#[test]
	fn escaped_separators_never_add_fields() {
		let fields: Vec<String> = (0..Path::MAX_PARTS).map(|i| format!("{i}/{i}")).collect();
		let fields: Vec<&str> = fields.iter().map(String::as_str).collect();
		let tuple = encode_tuple(&fields);
		let decoded = decode_ns(&tuple);
		assert_eq!(decoded.parts().count(), Path::MAX_PARTS);
		assert_eq!(encode_path(&decoded), tuple);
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
		let namespace = Path::new(&format!("{}a", r"\/".repeat(Path::MAX_BYTES / 2 - 1))).unwrap();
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
}

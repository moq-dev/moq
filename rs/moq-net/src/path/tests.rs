use super::*;
use crate::lite::Version;

fn decode(mut wire: bytes::Bytes) -> Result<Path, DecodeError> {
	crate::coding::decode_buf(&mut wire, Version::Lite04, |r, v| Path::decode(r, v))
}

/// Decode `text` as a peer that checks nothing would send it.
fn decode_text(text: &str) -> Result<Path, DecodeError> {
	let mut wire = Vec::new();
	Encoder::new(&mut wire, Version::Lite04.into()).string(text).unwrap();
	decode(wire.into())
}

#[test]
fn decoding_refuses_empty_segments() {
	for text in ["/foo", "foo/", "foo//bar"] {
		assert!(matches!(decode_text(text), Err(DecodeError::InvalidValue)), "{text}");
	}
}

/// A path at each limit crosses the wire, and one past it is refused.
#[test]
fn the_wire_carries_a_path_up_to_its_limits() {
	let deepest = (0..Path::MAX_PARTS)
		.map(|i| i.to_string())
		.collect::<Vec<_>>()
		.join("/");
	let longest = "a".repeat(Path::MAX_BYTES);
	for (most, past) in [
		(&deepest, format!("{deepest}/extra")),
		(&longest, format!("{longest}b")),
	] {
		let wire = Path::new(most).unwrap().encode_bytes(Version::Lite04).unwrap();
		assert_eq!(decode(wire).unwrap().as_str(), most);
		assert!(matches!(decode_text(&past), Err(DecodeError::BoundsExceeded)));
	}
	assert_eq!(Path::new(&format!("{deepest}/extra")).err(), Some(Error::TooDeep));

	let tracks = crate::lite::Tracks {
		broadcast: Path::new(&longest).unwrap(),
		identity: None,
		node: None,
	};
	let wire = tracks.encode_bytes(Version::Lite07).unwrap();
	let (decoded, _) = crate::lite::Tracks::decode_slice(&wire, Version::Lite07).unwrap();
	assert_eq!(decoded.broadcast.as_str(), longest);
}

/// An escaped separator splits no part, but counts against the wire's depth (see [`wire_depth`]).
#[test]
fn encoding_refuses_a_path_its_escapes_make_too_deep() {
	let parts: Vec<_> = (0..Path::MAX_PARTS).map(|i| format!(r"{i}\/{i}")).collect();
	let escaped = Path::new(&parts.join("/")).unwrap();
	assert_eq!(escaped.parts().count(), Path::MAX_PARTS);
	assert!(matches!(
		escaped.encode_bytes(Version::Lite07),
		Err(EncodeError::BoundsExceeded)
	));
}

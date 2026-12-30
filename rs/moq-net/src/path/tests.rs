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

/// An escaped separator splits no part, so it counts nothing against the wire's depth.
#[test]
fn an_escape_never_makes_a_path_too_deep() {
	let parts: Vec<_> = (0..Path::MAX_PARTS).map(|i| format!(r"{i}\/{i}")).collect();
	let escaped = Path::new(&parts.join("/")).unwrap();
	assert_eq!(escaped.parts().count(), Path::MAX_PARTS);
	assert_eq!(decode_text(escaped.as_str()).unwrap(), escaped);
}

/// TEMPORARY MIGRATION, delete with [`sendable`] at the 0.24 version cut.
#[test]
fn a_path_0_22_refuses_decodes_but_is_never_sent() {
	let deep = [r"a\/b"; Path::MAX_PARTS].join("/");
	for text in [r"\/", r"a\/", r"a\//b", r"\/\/", r"a/\/", r"\//a", &deep] {
		let path = decode_text(text).unwrap();
		assert_eq!(path.as_str(), text);
		assert!(!sendable(&path), "{text}");
		assert!(member(&text.parse().unwrap()).is_none(), "{text}");
		let sent = path.encode_bytes(Version::Lite07);
		assert!(matches!(sent, Err(EncodeError::BoundsExceeded)), "{text}: {sent:?}");
	}

	// An escape 0.22 reads as this release does is sent, up to its count of 32.
	let most = format!(r"{}a\/b", r"a\/b/".repeat(15));
	for text in ["", "a", r"\/a", r"\/\/a", r"a/\/b", r"a\\/b", &most] {
		let path = Path::new(text).unwrap();
		let wire = path.encode_bytes(Version::Lite07).unwrap();
		assert_eq!(Path::decode_slice(&wire, Version::Lite07).unwrap().0, path);
	}
	let past = reroot(&Path::new(&most).unwrap(), &Path::from_static("c")).unwrap();
	assert!(!sendable(&past));
}

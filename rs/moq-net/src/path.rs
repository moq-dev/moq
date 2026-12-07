//! Broadcast paths and the prefixes that grant them.
//!
//! Re-exported from [`kixel_net::path`], with MoQ wire encoding and error conversions.

#[cfg(feature = "async")]
pub(crate) use kixel_net::path::Rooted;
pub(crate) use kixel_net::path::convert;
#[doc(inline)]
pub use kixel_net::path::{Error, InvalidPrefix, Parts, Path, Prefix, Prefixes, Relative, escape, parts, unescape};

use crate::coding::{Decode, DecodeError, Decoder, Encode, EncodeError, Encoder};

impl From<Error> for DecodeError {
	fn from(err: Error) -> Self {
		match err {
			Error::TooLong | Error::TooDeep => DecodeError::BoundsExceeded,
			Error::EmptySegment | Error::InvalidEscape | Error::Wildcard | Error::Navigation => {
				DecodeError::InvalidValue
			}
			_ => DecodeError::InvalidValue,
		}
	}
}

impl From<Error> for crate::Error {
	fn from(err: Error) -> Self {
		match err {
			Error::TooLong | Error::TooDeep => crate::Error::BoundsExceeded(crate::BoundsExceeded),
			err => crate::Error::Path(err),
		}
	}
}

impl<'a, V> Decode<'a, V> for Path {
	fn decode(r: &mut Decoder<'a>, _: V) -> Result<Self, DecodeError> {
		// Borrowed from the wire bytes, so the path's own copy is the only one.
		let path = Path::new(r.str()?)?;
		// TEMPORARY MIGRATION (see `Path::depth`): an escaped `/` counts here too.
		if path.depth() > Path::MAX_PARTS {
			return Err(DecodeError::BoundsExceeded);
		}
		Ok(path)
	}
}

impl<V> Encode<V> for Path {
	fn encode(&self, w: &mut Encoder<'_>, _: V) -> Result<(), EncodeError> {
		// TEMPORARY MIGRATION (see `Path::depth`): an escaped `/` counts here too.
		if self.depth() > Path::MAX_PARTS {
			return Err(EncodeError::BoundsExceeded);
		}
		w.string(self.as_str())
	}
}

/// A grant's prefixes as a count and each one's text, as AUTH_OK carries them.
impl<V> Encode<V> for Prefixes {
	fn encode(&self, w: &mut Encoder<'_>, _: V) -> Result<(), EncodeError> {
		w.varint(self.len() as u64)?;
		for prefix in self {
			w.string(prefix.as_str())?;
		}
		Ok(())
	}
}

impl<'a, V> Decode<'a, V> for Prefixes {
	fn decode(r: &mut Decoder<'a>, _: V) -> Result<Self, DecodeError> {
		let count = r.varint()?;
		// No preallocation: the count is peer-controlled, and the message size limit
		// is what bounds how many prefixes actually fit.
		let mut prefixes = Vec::new();
		for _ in 0..count {
			// A wildcard is refused like any other malformed prefix.
			let prefix = Prefix::try_from(r.string()?).map_err(|_| DecodeError::InvalidValue)?;
			prefixes.push(prefix);
		}
		// Reduce once, in one sort, so a peer's count never turns into quadratic work.
		Ok(prefixes.into_iter().collect())
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn test_decode_refuses_empty_segments() {
		use crate::lite::Version;

		for s in ["/foo", "foo/", "foo//bar"] {
			let mut buf = Vec::new();
			Encoder::new(&mut buf, Version::Lite04.into()).string(s).unwrap();
			assert!(matches!(
				crate::coding::decode_buf(&mut bytes::Bytes::from(buf), Version::Lite04, |r, v| Path::decode(r, v)),
				Err(DecodeError::InvalidValue)
			));
		}
	}

	#[test]
	fn test_wire_max_parts() {
		use crate::lite::Version;

		let ok = (0..Path::MAX_PARTS)
			.map(|i| i.to_string())
			.collect::<Vec<_>>()
			.join("/");
		let too_deep = format!("{ok}/extra");

		let mut buf = Vec::new();
		Path::new(&ok)
			.unwrap()
			.encode(&mut Encoder::new(&mut buf, Version::Lite04.into()), Version::Lite04)
			.unwrap();
		assert_eq!(Path::new(&too_deep).err(), Some(Error::TooDeep));

		let decoded =
			crate::coding::decode_buf(&mut bytes::Bytes::from(buf), Version::Lite04, |r, v| Path::decode(r, v))
				.unwrap();
		assert_eq!(decoded.as_str(), ok);

		let mut buf = Vec::new();
		Encoder::new(&mut buf, Version::Lite04.into())
			.string(too_deep.as_str())
			.unwrap();
		assert!(matches!(
			crate::coding::decode_buf(&mut bytes::Bytes::from(buf), Version::Lite04, |r, v| Path::decode(r, v)),
			Err(DecodeError::BoundsExceeded)
		));

		let escaped = (0..Path::MAX_PARTS)
			.map(|i| format!(r"{i}\/{i}"))
			.collect::<Vec<_>>()
			.join("/");
		let escaped = Path::new(&escaped).unwrap();
		assert_eq!(escaped.parts().count(), Path::MAX_PARTS);
		assert!(matches!(
			escaped.encode_bytes(Version::Lite07),
			Err(EncodeError::BoundsExceeded)
		));
	}

	#[test]
	fn test_wire_max_len() {
		use crate::lite::Version;

		let longest = "a".repeat(Path::MAX_BYTES);
		let longer = format!("{longest}b");

		let mut buf = Path::new(&longest).unwrap().encode_bytes(Version::Lite04).unwrap();
		let decoded = crate::coding::decode_buf(&mut buf, Version::Lite04, |r, v| Path::decode(r, v)).unwrap();
		assert_eq!(decoded.as_str(), longest);

		let tracks = crate::lite::Tracks {
			broadcast: Path::new(&longest).unwrap(),
			identity: None,
			node: None,
		};
		let buf = tracks.encode_bytes(Version::Lite07).unwrap();
		let (decoded, _) = crate::lite::Tracks::decode_slice(&buf, Version::Lite07).unwrap();
		assert_eq!(decoded.broadcast.as_str(), longest);

		let mut buf = Vec::new();
		Encoder::new(&mut buf, Version::Lite04.into()).string(&longer).unwrap();
		assert!(matches!(
			crate::coding::decode_buf(&mut bytes::Bytes::from(buf), Version::Lite04, |r, v| Path::decode(r, v)),
			Err(DecodeError::BoundsExceeded)
		));
	}
}

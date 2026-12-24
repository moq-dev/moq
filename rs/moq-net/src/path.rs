//! Broadcast paths and the prefixes that grant them.
//!
//! Re-exported from [`kixel_net::path`], with MoQ wire encoding and error conversions.

#[doc(inline)]
pub use kixel_net::path::{Error, InvalidPrefix, Parts, Path, Prefix, Prefixes, Relative, escape, parts, unescape};

use crate::coding::{Decode, DecodeError, Decoder, Encode, EncodeError, Encoder};

/// [`Path::join`] where the result is known to fit, like a prefix and the suffix split from
/// one path.
pub(crate) trait Rejoin {
	/// Panics if the joined path does not fit, since that breaks an internal invariant.
	fn rejoin(&self, other: &Path) -> Path;
}

impl Rejoin for Path {
	fn rejoin(&self, other: &Path) -> Path {
		self.join(other).expect("a rejoined path fits")
	}
}

/// Formats `root/path` for logs without allocating the joined path.
#[cfg(feature = "async")]
pub(crate) struct Rooted<'a>(pub &'a Path, pub &'a Path);

#[cfg(feature = "async")]
impl std::fmt::Display for Rooted<'_> {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		match (self.0.is_empty(), self.1.is_empty()) {
			(_, true) => write!(f, "{}", self.0),
			(true, false) => write!(f, "{}", self.1),
			(false, false) => write!(f, "{}/{}", self.0, self.1),
		}
	}
}

/// Convert an entry point's path argument, failing with the caller's error type.
pub(crate) fn convert<E>(path: impl TryInto<Path, Error: Into<E>>) -> Result<Path, E> {
	path.try_into().map_err(Into::into)
}

impl From<Error> for DecodeError {
	fn from(err: Error) -> Self {
		match err {
			Error::TooLong | Error::TooDeep => DecodeError::BoundsExceeded,
			Error::EmptySegment | Error::InvalidEscape | Error::Wildcard | Error::Navigation | Error::ControlChar => {
				DecodeError::InvalidValue
			}
			// `kixel_net::path::Error` is `#[non_exhaustive]`; map any new variants explicitly above.
			_ => DecodeError::InvalidValue,
		}
	}
}

/// How deep `path` counts against [`Path::MAX_PARTS`] on the wire.
///
/// TEMPORARY MIGRATION, delete at the next version cut (and count [`Path::parts`] instead):
/// the previous release splits at every `/`, escaped or not, and its decoder refuses a
/// path past 32 parts by that count by ending the whole announce stream. So until it is
/// gone, the limit counts every `/`, which is never fewer than the segments.
pub(crate) fn wire_depth(path: &Path) -> usize {
	path.as_str().split_terminator('/').count()
}

/// `rest` rooted at `base`, or `None` when no path this node can hold is that long or deep:
/// each may fit alone where the two together do not.
pub(crate) fn reroot(base: &Path, rest: &Path) -> Option<Path> {
	(base.join(rest).ok()).filter(|path| wire_depth(path) <= Path::MAX_PARTS)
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
		// TEMPORARY MIGRATION (see `wire_depth`): an escaped `/` counts here too.
		if wire_depth(&path) > Path::MAX_PARTS {
			return Err(DecodeError::BoundsExceeded);
		}
		Ok(path)
	}
}

impl<V> Encode<V> for Path {
	fn encode(&self, w: &mut Encoder<'_>, _: V) -> Result<(), EncodeError> {
		// TEMPORARY MIGRATION (see `wire_depth`): an escaped `/` counts here too.
		if wire_depth(self) > Path::MAX_PARTS {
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
			if prefix.as_str().len() > Path::MAX_BYTES {
				return Err(EncodeError::BoundsExceeded);
			}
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
			let text = r.str()?;
			if text.len() > Path::MAX_BYTES {
				return Err(DecodeError::InvalidValue);
			}
			let prefix = Prefix::try_from(text).map_err(|_| DecodeError::InvalidValue)?;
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

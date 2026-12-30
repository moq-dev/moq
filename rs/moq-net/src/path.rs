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
pub(crate) struct Rooted<'a>(pub &'a Path, pub &'a Path);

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

/// How deep `path` counts against [`Path::MAX_PARTS`] to a 0.22 relay, which splits at every `/`:
/// never fewer than its segments. TEMPORARY MIGRATION (see [`sendable`]).
pub(crate) fn wire_depth(path: &Path) -> usize {
	path.as_str().split_terminator('/').count()
}

/// Whether every deployed relay decodes `path` as itself, so it may be published and sent.
///
/// TEMPORARY MIGRATION, delete with its callers' checks at the 0.24 version cut: 0.22 splits at
/// every `/`, escaped or not. It refuses a path with an escaped `/` at the end or beside a
/// separator, or past [`Path::MAX_PARTS`] by that count, by ending the whole announce stream,
/// which takes every other broadcast on it down too. So this release decodes such a path but
/// never publishes, forwards, or asks for one.
pub(crate) fn sendable(path: &Path) -> bool {
	let text = path.as_str();
	// Without an escape both releases split alike, and `Path::new` already held it to the limits.
	!text.contains('\\') || (!text.ends_with('/') && !text.contains("//") && wire_depth(path) <= Path::MAX_PARTS)
}

/// The path a grant's `prefix` names, or `None` when no session can ask about it: one too long
/// for a path, or not [`sendable`].
pub(crate) fn member(prefix: &Prefix) -> Option<Path> {
	Path::new(prefix.as_str()).ok().filter(sendable)
}

/// `rest` rooted at `base`, or `None` when no path this node can hold is that long or deep:
/// each may fit alone where the two together do not.
pub(crate) fn reroot(base: &Path, rest: &Path) -> Option<Path> {
	(base.join(rest).ok()).filter(|path| path.parts().count() <= Path::MAX_PARTS)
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
		if path.parts().count() > Path::MAX_PARTS {
			return Err(DecodeError::BoundsExceeded);
		}
		Ok(path)
	}
}

impl<V> Encode<V> for Path {
	fn encode(&self, w: &mut Encoder<'_>, _: V) -> Result<(), EncodeError> {
		// TEMPORARY MIGRATION (see `sendable`).
		if self.parts().count() > Path::MAX_PARTS || !sendable(self) {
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
			// A wildcard or an overlong prefix is refused like any other malformed one.
			let text = r.str()?;
			let prefix = Prefix::try_from(text).map_err(|_| DecodeError::InvalidValue)?;
			prefixes.push(prefix);
		}
		// Reduce once, in one sort, so a peer's count never turns into quadratic work.
		Ok(prefixes.into_iter().collect())
	}
}

#[cfg(test)]
mod tests;

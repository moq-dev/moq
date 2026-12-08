//! Broadcast paths and the prefixes that grant them.
//!
//! [`Path`] is a literal coordinate: `/`-separated non-empty segments, with
//! segment-aware prefix operations. A `\` escapes the `\` or `/` after it, so `a\/b` is one
//! segment holding a `/`; [`parts`] is the one walk every segment reading goes through.
//! [`Prefixes`] is a grant or an origin scope: a set of [`Prefix`]es, each covering its
//! whole subtree.

mod parts;
mod prefix;

pub use parts::{Parts, escape, parts, unescape};
pub use prefix::{InvalidPrefix, Prefix, Prefixes};

use std::fmt::{self, Display};
use std::sync::Arc;

use crate::coding::{Decode, DecodeError, Decoder, Encode, EncodeError, Encoder};

// Paths up to this many bytes live inline, in the word `Shared` holds beside its `Arc` less the
// length and the tag: 22 bytes on 64-bit targets and 10 on 32-bit ones.
const INLINE: usize = size_of::<Arc<str>>() + size_of::<usize>() - 2;

/// Inline bytes, a static literal, or a suffix of a shared reference-counted buffer.
///
/// Short paths copy inline, so cloning one is a memcpy with no atomics. A long path shares
/// one allocation: cloning bumps a refcount and suffix operations like `strip_prefix` only
/// advance `start`, so one allocation serves every copy of a path as it fans out.
#[derive(Clone)]
enum Repr {
	Inline { len: u8, buf: [u8; INLINE] },
	Static(&'static str),
	Shared { start: u16, buf: Arc<str> },
}

const _: () = assert!(size_of::<Repr>() == INLINE + 2);
// Every path fits `MAX_BYTES`, so a `Shared` offset into one always fits its `u16`.
const _: () = assert!(Path::MAX_BYTES <= u16::MAX as usize);

impl Repr {
	// A copy of a string already known to fit `MAX_BYTES`.
	fn copy_bounded(s: &str) -> Self {
		debug_assert!(s.len() <= Path::MAX_BYTES);
		if s.len() <= INLINE {
			let mut buf = [0; INLINE];
			buf[..s.len()].copy_from_slice(s.as_bytes());
			Repr::Inline {
				len: s.len() as u8,
				buf,
			}
		} else {
			Repr::Shared {
				start: 0,
				buf: s.into(),
			}
		}
	}
}

/// Why a string is not a valid [`Path`] or [`Relative`].
#[derive(Debug, Copy, Clone, Eq, PartialEq, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
	/// Longer than [`Path::MAX_BYTES`].
	#[error("path is longer than {} bytes", Path::MAX_BYTES)]
	TooLong,

	/// A leading, trailing, or doubled `/`, which would give one path several spellings.
	#[error("path contains an empty segment")]
	EmptySegment,

	/// A `\` before anything but `\` or `/`, which would give one namespace field several spellings.
	#[error(r"path contains a `\` that escapes neither `\` nor `/`")]
	InvalidEscape,

	/// More segments than [`Path::MAX_PARTS`].
	#[error("path has more than {} segments", Path::MAX_PARTS)]
	TooDeep,

	/// A `*`, which no [`Prefix`] can name, so the path could never be listed or granted on
	/// its own. Refused where a broadcast or route is published.
	#[error("path contains a `*`")]
	Wildcard,

	/// A literal `.` or `..` segment. Refused where a broadcast or route is published.
	#[error("path contains a navigation segment")]
	Navigation,
}

// How many segments `s` has; an escaped `/` splits none.
fn segments(s: &str) -> usize {
	if s.is_empty() { 0 } else { parts(s).count() }
}

// A resolved path's segment bound, which a `Relative` (holding `..` steps) is exempt from.
fn bound_depth(s: &str) -> Result<(), Error> {
	match segments(s) > Path::MAX_PARTS {
		true => Err(Error::TooDeep),
		false => Ok(()),
	}
}

// A path is refused rather than normalized, so each one has exactly one spelling.
fn validate(s: &str) -> Result<(), Error> {
	if s.len() > Path::MAX_BYTES {
		return Err(Error::TooLong);
	}
	if s.is_empty() {
		return Ok(());
	}
	// Without a `\`, every `/` separates, so the plain checks are the whole rule.
	if !s.as_bytes().contains(&b'\\') {
		return match s.starts_with('/') || s.ends_with('/') || s.contains("//") {
			true => Err(Error::EmptySegment),
			false => Ok(()),
		};
	}
	// A `\` escapes the byte after it, which must be `\` or `/`: the IETF namespace mapping
	// writes a field's `\` and `/` that way and nothing else, so any other spelling could not
	// round-trip.
	let mut rest = s.as_bytes();
	while let Some(i) = rest.iter().position(|&b| b == b'\\') {
		match rest.get(i + 1) {
			Some(b'\\' | b'/') => rest = &rest[i + 2..],
			_ => return Err(Error::InvalidEscape),
		}
	}
	// TEMPORARY MIGRATION, delete at the next version cut: the previous release splits at every
	// `/`, escaped or not, and trims and collapses the empty segments that leaves, so it would
	// re-spell `a\//b` as `a\/b`, another broadcast's path. Refuse what it would re-spell.
	if s.ends_with('/') || s.contains("//") {
		return Err(Error::EmptySegment);
	}
	// An escaped `/` is content, so only a bare one can leave a segment empty.
	match parts(s).any(str::is_empty) {
		true => Err(Error::EmptySegment),
		false => Ok(()),
	}
}

/// A broadcast path that provides safe prefix matching operations.
///
/// This type wraps a string but provides path-aware operations that respect
/// delimiter boundaries, preventing issues like "foo" matching "foobar".
///
/// A path is a key of non-empty segments joined by `/`, so it has one spelling:
/// [`Path::new`] refuses a leading, trailing, or doubled `/` rather than collapsing it.
/// A `\` escapes the `\` or `/` after it, which is how a moq-transport namespace field holding
/// either one is spelled, and any other `\` is refused. An escaped `/` never splits a segment:
/// `a\/b` is one segment, a prefix never ends inside it, and a pattern's `*` matches all of it.
/// Until the previous release is gone, an escaped `/` still counts against [`Path::MAX_PARTS`],
/// and one beside a bare `/` or at the end is refused, since that release splits at every `/`.
/// A path is at most [`Path::MAX_BYTES`] long. The empty path has no segments; it is the
/// origin's root and prefixes every other path. The same type names an exact broadcast
/// and the prefix a route or announcement covers, so a broadcast's own path is the prefix
/// it announces, and a prefix needs no trailing `/`. See [`Relative`] for `..`-style
/// references.
///
/// Cloning is cheap: a short path is stored inline, and a long one shares a single
/// reference-counted allocation that suffix operations like [`Path::strip_prefix`] reuse.
///
/// # Examples
/// ```
/// use moq_net::Path;
///
/// // An empty segment is refused, not collapsed.
/// assert!(Path::new("/foo/bar/").is_err());
/// assert!(Path::new("foo//bar").is_err());
///
/// let base = Path::new("api/v1")?;
/// assert!(base.has_prefix(&Path::from_static("api")));
/// assert!(base.has_prefix(&Path::empty()));
///
/// let joined = base.join(&Path::from_static("users"))?;
/// assert_eq!(joined.as_str(), "api/v1/users");
/// # Ok::<(), moq_net::path::Error>(())
/// ```
#[derive(Clone)]
pub struct Path(Repr);

impl Path {
	/// Maximum number of segments in a path.
	///
	/// Matches the IETF moq-transport limit of 32 fields in a namespace tuple.
	/// moq-lite enforces the same bound: encoding or decoding a deeper path fails,
	/// and publishing one to an origin is rejected.
	pub const MAX_PARTS: usize = 32;

	/// Maximum length of a path in bytes.
	///
	/// Matches the IETF moq-transport limit of 4096 bytes for a namespace. Its tuple fields
	/// drop the path's separators and escapes, so every path fits both wires.
	pub const MAX_BYTES: usize = 4096;

	/// Create a new Path by copying a string slice.
	///
	/// The empty string is the root path. Anything else must be non-empty segments joined
	/// by `/`: a leading, trailing, or doubled `/` fails with [`Error::EmptySegment`], a `\`
	/// before anything but `\` or `/` with [`Error::InvalidEscape`], a string longer
	/// than [`Path::MAX_BYTES`] with [`Error::TooLong`], and one deeper than
	/// [`Path::MAX_PARTS`] with [`Error::TooDeep`].
	pub fn new(s: &str) -> Result<Self, Error> {
		let path = Self::any_depth(s)?;
		bound_depth(s)?;
		Ok(path)
	}

	// `new` without the depth bound, for a `Relative`'s `..` steps.
	fn any_depth(s: &str) -> Result<Self, Error> {
		validate(s)?;
		Ok(Self(Repr::copy_bounded(s)))
	}

	/// Create a new Path from a string literal without copying it, validated like [`Path::new`].
	///
	/// # Panics
	///
	/// If the literal is not a valid path.
	pub fn from_static(s: &'static str) -> Self {
		if let Err(err) = validate(s).and_then(|()| bound_depth(s)) {
			panic!("invalid path literal {s:?}: {err}");
		}
		Self(Repr::Static(s))
	}

	// A copy of this path skipping the first `n` bytes, reusing the shared buffer when possible.
	pub(crate) fn slice_from(&self, n: usize) -> Path {
		let rest = &self.as_str()[n..];
		match &self.0 {
			Repr::Static(s) => Path(Repr::Static(&s[n..])),
			Repr::Shared { buf, start } if rest.len() > INLINE => Path(Repr::Shared {
				buf: buf.clone(),
				// The offset stays within the buffer, which fits `MAX_BYTES` and so a `u16`.
				start: *start + n as u16,
			}),
			_ => Path(Repr::copy_bounded(rest)),
		}
	}

	/// Check if this path has the given prefix, respecting path boundaries.
	///
	/// Unlike String::starts_with, this ensures that "foo" does not match "foobar".
	/// The prefix must either:
	/// - Be exactly equal to this path
	/// - Be followed by a '/' delimiter in the original path
	/// - Be empty (matches everything)
	///
	/// # Examples
	/// ```
	/// use moq_net::Path;
	///
	/// let path = Path::from_static("foo/bar");
	/// assert!(path.has_prefix(&Path::from_static("foo")));
	/// assert!(!path.has_prefix(&Path::from_static("fo")));
	///
	/// let path = Path::from_static("foobar");
	/// assert!(!path.has_prefix(&Path::from_static("foo")));
	/// ```
	pub fn has_prefix(&self, prefix: &Path) -> bool {
		self.prefix_len(prefix).is_some()
	}

	// The bytes to skip past `prefix` and its delimiter, if it is a whole-segment prefix.
	fn prefix_len(&self, prefix: &Path) -> Option<usize> {
		let prefix = prefix.as_str();
		if prefix.is_empty() {
			return Some(0);
		}

		let s = self.as_str();
		if !s.starts_with(prefix) {
			return None;
		}

		// Check if the prefix is the exact match
		if s.len() == prefix.len() {
			return Some(s.len());
		}

		// Otherwise, ensure the character after the prefix is a delimiter
		(s.as_bytes().get(prefix.len()) == Some(&b'/')).then_some(prefix.len() + 1)
	}

	/// The remainder after removing `prefix`, or `None` if it isn't a prefix.
	///
	/// Only whole segments match: `a/bc` is not prefixed by `a/b`. An empty prefix
	/// returns the whole path.
	pub fn strip_prefix(&self, prefix: &Path) -> Option<Path> {
		let n = self.prefix_len(prefix)?;
		Some(self.slice_from(n))
	}

	/// The first `n` segments, or `None` if the path has fewer.
	///
	/// # Examples
	/// ```
	/// use moq_net::Path;
	///
	/// let path = Path::from_static("foo/bar/baz");
	/// assert_eq!(path.head(2), Some(Path::from_static("foo/bar")));
	/// assert_eq!(path.head(0), Some(Path::empty()));
	/// assert_eq!(path.head(4), None);
	///
	/// // An escaped `/` is inside a segment.
	/// assert_eq!(Path::from_static(r"foo\/bar/baz").head(1), Some(Path::from_static(r"foo\/bar")));
	/// ```
	pub fn head(&self, n: usize) -> Option<Path> {
		let end = self.head_len(n)?;
		let s = self.as_str();
		// A run of whole segments of a valid path is itself valid.
		Some(match &self.0 {
			Repr::Static(s) => Path(Repr::Static(&s[..end])),
			_ => Path(Repr::copy_bounded(&s[..end])),
		})
	}

	// The bytes the first `n` segments span, without the `/` after them, or `None` if the
	// path has fewer.
	pub(crate) fn head_len(&self, n: usize) -> Option<usize> {
		let mut parts = self.parts();
		let mut end = 0;
		for i in 0..n {
			end += parts.next()?.len() + usize::from(i > 0);
		}
		Some(end)
	}

	/// How deep the path counts against [`Path::MAX_PARTS`].
	///
	/// TEMPORARY MIGRATION, delete at the next version cut (and count [`Path::parts`] instead):
	/// the previous release splits at every `/`, escaped or not, and its decoder refuses a
	/// path past 32 parts by that count by ending the whole announce stream. So until it is
	/// gone, the limit counts every `/`, which is never fewer than the segments.
	pub(crate) fn depth(&self) -> usize {
		self.as_str().split_terminator('/').count()
	}

	/// Iterate over the segments of the path, split only at a `/` no `\` escapes, each still
	/// escaped as written. See [`unescape`] for a segment's content.
	///
	/// The empty path has no parts.
	///
	/// # Examples
	/// ```
	/// use moq_net::Path;
	///
	/// let path = Path::from_static(r"foo/bar\/baz");
	/// assert_eq!(path.parts().collect::<Vec<_>>(), ["foo", r"bar\/baz"]);
	/// assert_eq!(Path::empty().parts().count(), 0);
	/// ```
	pub fn parts(&self) -> Parts<'_> {
		// The route table walks this on every lookup, so a path without `\` costs a byte
		// compare per separator over a plain split.
		parts(self.as_str())
	}

	/// Whether a segment starts with `.`, which hides the path from announce
	/// discovery below the requested prefix.
	pub(crate) fn is_hidden(&self) -> bool {
		self.parts().any(|part| part.starts_with('.'))
	}

	/// The path as a string, with no leading or trailing slash.
	pub fn as_str(&self) -> &str {
		match &self.0 {
			// SAFETY: `Repr::copy_bounded` and `concat` fill `buf[..len]` only from whole `&str`s
			// and an ASCII `/`, so those bytes are valid UTF-8.
			Repr::Inline { len, buf } => unsafe { std::str::from_utf8_unchecked(&buf[..*len as usize]) },
			Repr::Static(s) => s,
			Repr::Shared { buf, start } => &buf[*start as usize..],
		}
	}

	/// The empty path, which prefixes every other path.
	pub const fn empty() -> Path {
		Path(Repr::Static(""))
	}

	/// Returns `true` if this is the empty path.
	pub fn is_empty(&self) -> bool {
		self.as_str().is_empty()
	}

	/// The length in bytes, not segments.
	pub fn len(&self) -> usize {
		self.as_str().len()
	}

	/// Join this path with another path component.
	///
	/// Fails if the result is longer than [`Path::MAX_BYTES`] or deeper than [`Path::MAX_PARTS`].
	///
	/// # Examples
	/// ```
	/// use moq_net::Path;
	///
	/// let base = Path::from_static("foo");
	/// let joined = base.join(&Path::from_static("bar"))?;
	/// assert_eq!(joined.as_str(), "foo/bar");
	///
	/// // The empty path is the identity.
	/// assert_eq!(base.join(&Path::empty())?.as_str(), "foo");
	/// # Ok::<(), moq_net::path::Error>(())
	/// ```
	pub fn join(&self, other: &Path) -> Result<Path, Error> {
		if self.is_empty() {
			Ok(other.clone())
		} else if other.is_empty() {
			Ok(self.clone())
		} else {
			Self::concat(self.as_str(), other.as_str())
		}
	}

	// `join` where the result is known to fit, like a prefix and the suffix split from
	// one path. Panics otherwise, since that breaks an internal invariant.
	pub(crate) fn rejoin(&self, other: &Path) -> Path {
		self.join(other).expect("a rejoined path fits")
	}

	// `a/b` for two non-empty valid paths, built in place.
	pub(crate) fn concat(a: &str, b: &str) -> Result<Path, Error> {
		let len = a.len() + 1 + b.len();
		if len > Self::MAX_BYTES {
			return Err(Error::TooLong);
		}
		if segments(a) + segments(b) > Self::MAX_PARTS {
			return Err(Error::TooDeep);
		}
		if len <= INLINE {
			let mut buf = [0; INLINE];
			buf[..a.len()].copy_from_slice(a.as_bytes());
			buf[a.len()] = b'/';
			buf[a.len() + 1..len].copy_from_slice(b.as_bytes());
			Ok(Path(Repr::Inline { len: len as u8, buf }))
		} else {
			// Joined on the stack, which `arrayvec` leaves uninitialized, so the shared buffer
			// is the only allocation: a `String` would be a second, copied again into it.
			let mut buf = arrayvec::ArrayString::<{ Self::MAX_BYTES }>::new();
			buf.push_str(a);
			buf.push('/');
			buf.push_str(b);
			Ok(Path(Repr::Shared {
				buf: buf.as_str().into(),
				start: 0,
			}))
		}
	}

	/// Resolve a [`Relative`] against this path.
	///
	/// A non-empty reference replaces the last segment of the base, matching relative URL
	/// resolution. `..` segments then pop another segment; other segments are appended.
	/// Excess `..` is a no-op once the base is empty (subsequent named segments still append).
	/// An empty `rel` returns this path unchanged.
	///
	/// [`Relative::new`] strips redundant `.` segments, but preserves a lone `.` so it can
	/// reference the base's parent.
	///
	/// Fails if the result is longer than [`Path::MAX_BYTES`] or deeper than [`Path::MAX_PARTS`].
	///
	/// # Examples
	/// ```
	/// use moq_net::{Path, path::Relative};
	///
	/// let base = Path::from_static("a/b/c");
	/// assert_eq!(base.resolve(&Relative::new("./d")?)?.as_str(), "a/b/d");
	/// assert_eq!(base.resolve(&Relative::new(".")?)?.as_str(), "a/b");
	/// assert_eq!(base.resolve(&Relative::new("../d")?)?.as_str(), "a/d");
	/// # Ok::<(), moq_net::path::Error>(())
	/// ```
	pub fn resolve(&self, rel: &Relative) -> Result<Path, Error> {
		if rel.is_empty() {
			return Ok(self.clone());
		}

		let mut segments: Vec<&str> = self.parts().collect();
		segments.pop();

		for seg in rel.0.parts() {
			if seg == "." {
				continue;
			} else if seg == ".." {
				segments.pop();
			} else {
				segments.push(seg);
			}
		}

		// Whole segments of valid paths rejoin into a valid path, unless it is too long.
		Path::new(&segments.join("/"))
	}

	/// Resolve a [`Relative`], returning `None` if it escapes above the root or
	/// [`Path::resolve`] would fail.
	///
	/// Unlike [`Path::resolve`], this distinguishes a valid reference to the empty root
	/// path from excess `..` segments. Use it when an untrusted relative reference must
	/// not be clamped to the root.
	pub fn try_resolve(&self, rel: &Relative) -> Option<Path> {
		if rel.is_empty() {
			return Some(self.clone());
		}

		let mut segments: Vec<&str> = self.parts().collect();
		segments.pop();

		for seg in rel.0.parts() {
			if seg == "." {
				continue;
			} else if seg == ".." {
				segments.pop()?;
			} else {
				segments.push(seg);
			}
		}

		Path::new(&segments.join("/")).ok()
	}

	/// Express this path relative to `base`: the inverse of [`Path::resolve`].
	///
	/// The result round-trips (`base.resolve(&rel) == self`) and never walks above the
	/// root, so [`Path::try_resolve`] accepts it too.
	///
	/// A relative reference replaces the last segment of the base, matching relative URL
	/// resolution, so a target nested under the base repeats the base's own last segment.
	///
	/// The empty reference names the base itself, so that is what a self-reference returns.
	///
	/// Returns `None` for a target no reference can name: a path segment may literally be
	/// `.` or `..`, which resolution reads as navigation instead of as a name. Only the
	/// segments past the shared prefix matter, since the rest are never emitted. A
	/// reference longer than [`Path::MAX_BYTES`] can't be named either.
	///
	/// # Examples
	/// ```
	/// use moq_net::Path;
	///
	/// // The base names a broadcast, so its last segment is replaced, not descended into.
	/// let base = Path::from_static("a/b");
	/// assert_eq!(Path::from_static("a/b/c").relative(&base).unwrap().as_str(), "b/c");
	/// assert_eq!(Path::from_static("a/c").relative(&base).unwrap().as_str(), "c");
	/// assert_eq!(Path::from_static("c").relative(&base).unwrap().as_str(), "../c");
	///
	/// // The lone `.` names the base's parent, which the empty reference cannot.
	/// assert_eq!(Path::from_static("a").relative(&base).unwrap().as_str(), ".");
	///
	/// // The base itself.
	/// assert_eq!(Path::from_static("a/b").relative(&base).unwrap().as_str(), "");
	///
	/// // A segment named `..` is a legal path component but an unnameable target.
	/// assert!(Path::from_static("a/..").relative(&base).is_none());
	/// ```
	pub fn relative(&self, base: &Path) -> Option<Relative> {
		// Only the empty reference can name a base whose last segment is itself `.` or `..`,
		// since resolution replaces that segment rather than emitting it.
		if self == base {
			return Some(Relative::empty());
		}

		// Resolution replaces the base's last segment, so walk from its parent.
		let mut dir: Vec<&str> = base.parts().collect();
		dir.pop();

		let target: Vec<&str> = self.parts().collect();
		let common = dir.iter().zip(&target).take_while(|(a, b)| a == b).count();

		let down = &target[common..];
		if down.iter().any(|part| *part == "." || *part == "..") {
			// Resolution would walk on these instead of naming them.
			return None;
		}

		let mut rel: Vec<&str> = vec![".."; dir.len() - common];
		rel.extend(down);

		if rel.is_empty() {
			// An empty reference resolves to the base itself, so name the parent explicitly.
			return Some(Relative(Path::from_static(".")));
		}

		Relative::new(&rel.join("/")).ok()
	}
}

// `root/path` for logs, without building the joined path.
#[cfg(feature = "async")]
pub(crate) struct Rooted<'a>(pub &'a Path, pub &'a Path);

#[cfg(feature = "async")]
impl Display for Rooted<'_> {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match (self.0.is_empty(), self.1.is_empty()) {
			(_, true) => write!(f, "{}", self.0),
			(true, false) => write!(f, "{}", self.1),
			(false, false) => write!(f, "{}/{}", self.0, self.1),
		}
	}
}

// An entry point's path argument, failing with the entry point's own error type.
pub(crate) fn convert<E>(path: impl TryInto<Path, Error: Into<E>>) -> Result<Path, E> {
	path.try_into().map_err(Into::into)
}

// Comparisons, ordering, and hashing all go through `as_str()` so paths with the same
// content behave identically whatever their representation (e.g. as map keys).
impl PartialEq for Path {
	fn eq(&self, other: &Path) -> bool {
		self.as_str() == other.as_str()
	}
}

impl Eq for Path {}

impl PartialOrd for Path {
	fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
		Some(self.cmp(other))
	}
}

impl Ord for Path {
	fn cmp(&self, other: &Self) -> std::cmp::Ordering {
		self.as_str().cmp(other.as_str())
	}
}

impl std::hash::Hash for Path {
	fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
		self.as_str().hash(state)
	}
}

/// Look up a `Path`-keyed map by `&str` without building a `Path`. The key must be a valid path.
impl std::borrow::Borrow<str> for Path {
	fn borrow(&self) -> &str {
		self.as_str()
	}
}

impl fmt::Debug for Path {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_tuple("Path").field(&self.as_str()).finish()
	}
}

impl serde::Serialize for Path {
	fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
		serializer.serialize_str(self.as_str())
	}
}

impl TryFrom<&str> for Path {
	type Error = Error;

	fn try_from(s: &str) -> Result<Self, Error> {
		Self::new(s)
	}
}

impl TryFrom<&String> for Path {
	type Error = Error;

	fn try_from(s: &String) -> Result<Self, Error> {
		Self::new(s)
	}
}

impl From<&Path> for Path {
	fn from(p: &Path) -> Self {
		p.clone()
	}
}

impl Default for Path {
	fn default() -> Self {
		Path::empty()
	}
}

impl TryFrom<String> for Path {
	type Error = Error;

	fn try_from(s: String) -> Result<Self, Error> {
		// `Arc<str>` can't adopt a `String`'s buffer, so this copies like `new`.
		Self::new(&s)
	}
}

impl AsRef<str> for Path {
	fn as_ref(&self) -> &str {
		self.as_str()
	}
}

impl Display for Path {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(f, "{}", self.as_str())
	}
}

impl From<Error> for DecodeError {
	fn from(err: Error) -> Self {
		match err {
			Error::TooLong | Error::TooDeep => DecodeError::BoundsExceeded,
			Error::EmptySegment | Error::InvalidEscape | Error::Wildcard | Error::Navigation => {
				DecodeError::InvalidValue
			}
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

/// A relative broadcast path, used to reference one broadcast from another broadcast's content.
///
/// Unlike [`Path`] (which is a complete reference within the broadcast namespace),
/// `Relative` may contain `.` and `..` segments to walk the namespace and is meaningful
/// only when resolved against a base [`Path`] via [`Path::resolve`]. The hang catalog uses it
/// to point a rendition at a track published in a sibling broadcast (e.g. `./source`).
///
/// `Relative` has no `Encode`/`Decode` impl, so it never appears in announce/subscribe
/// frames. It does serialize via serde for off-wire use (e.g. as a field inside a catalog
/// JSON payload, which itself travels as a track).
///
/// It is spelled like a [`Path`], so a leading, trailing, or doubled `/` or a lone `\` is
/// refused rather than collapsed, and an escaped `/` never splits a segment. Redundant `.` segments are stripped on creation. A reference
/// made only of `.` segments normalizes to `.` rather than empty because `.` resolves to the
/// base's parent while empty resolves to the base itself. `..` is preserved for resolve time.
///
/// # Examples
/// ```
/// use moq_net::{Path, path::Relative};
///
/// let rel = Relative::new("./source")?;
/// assert_eq!(Path::from_static("a/b").resolve(&rel)?.as_str(), "a/source");
///
/// // Redundant `.` segments are stripped on creation.
/// assert_eq!(Relative::new("./a/./b")?.as_str(), "a/b");
/// assert_eq!(Relative::new(".")?.as_str(), ".");
///
/// // An empty segment is refused, not collapsed.
/// assert!(Relative::new("./a/").is_err());
/// # Ok::<(), moq_net::path::Error>(())
/// ```
#[derive(Debug, PartialEq, Eq, Hash, Clone, Default)]
pub struct Relative(Path);

impl serde::Serialize for Relative {
	fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
		self.0.serialize(serializer)
	}
}

impl Relative {
	/// Create a new `Relative` from a string slice.
	///
	/// Fails like [`Path::new`] on a string that is not a valid path, and strips redundant
	/// `.` segments from one that is. See the type-level doc for the full rules.
	pub fn new(s: &str) -> Result<Self, Error> {
		// Unbounded in depth: `..` steps between two valid paths can pass `Path::MAX_PARTS`,
		// and only the path it resolves to is held to it.
		let path = Path::any_depth(s)?;
		if !path.parts().any(|seg| seg == ".") {
			return Ok(Self(path));
		}
		// Dropping whole segments leaves a valid path no longer than this one.
		Ok(Self(Path::any_depth(&normalize_relative_segments(&path))?))
	}

	/// The normalized path as a string slice.
	pub fn as_str(&self) -> &str {
		self.0.as_str()
	}

	/// The empty relative path, which resolves to the base path itself.
	pub const fn empty() -> Relative {
		Relative(Path::empty())
	}

	/// True if the path is empty (resolves to the base path itself).
	pub fn is_empty(&self) -> bool {
		self.0.is_empty()
	}

	/// The length of the normalized path in bytes.
	pub fn len(&self) -> usize {
		self.0.len()
	}
}

impl TryFrom<&str> for Relative {
	type Error = Error;

	fn try_from(s: &str) -> Result<Self, Error> {
		Self::new(s)
	}
}

impl TryFrom<&String> for Relative {
	type Error = Error;

	fn try_from(s: &String) -> Result<Self, Error> {
		Self::new(s)
	}
}

impl TryFrom<String> for Relative {
	type Error = Error;

	fn try_from(s: String) -> Result<Self, Error> {
		Self::new(&s)
	}
}

// A valid path with at least one `.` segment, without its redundant ones.
fn normalize_relative_segments(path: &Path) -> String {
	let segments = path.parts().filter(|seg| *seg != ".").collect::<Vec<_>>().join("/");
	if segments.is_empty() { ".".to_string() } else { segments }
}

impl AsRef<str> for Relative {
	fn as_ref(&self) -> &str {
		self.as_str()
	}
}

impl Display for Relative {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(f, "{}", self.as_str())
	}
}

impl<'de> serde::Deserialize<'de> for Relative {
	fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
	where
		D: serde::Deserializer<'de>,
	{
		let s = String::deserialize(deserializer)?;
		Relative::new(&s).map_err(serde::de::Error::custom)
	}
}

#[cfg(test)]
mod tests;

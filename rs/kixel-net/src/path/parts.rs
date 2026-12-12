//! The one walk that splits a broadcast path into segments.
//!
//! A `\` escapes the `\` or `/` after it, so a segment is the text between two `/` that no
//! escape covers: `a\/b` is one segment holding a `/`. Segments are yielded as written, escapes
//! included; [`unescape`] reads one's content.

use std::borrow::Cow;

/// The segments of `path`, split only at a `/` no escape covers and still escaped as written.
///
/// The empty path has none. Anything else yields one more segment than it has separators,
/// empty ones included, so a caller that requires non-empty segments checks them itself.
///
/// ```
/// let parts: Vec<_> = kixel_net::path::parts(r"room/a\/b/cam").collect();
/// assert_eq!(parts, ["room", r"a\/b", "cam"]);
/// assert_eq!(kixel_net::path::parts("").count(), 0);
/// ```
pub fn parts(path: &str) -> Parts<'_> {
	Parts {
		rest: (!path.is_empty()).then_some(path),
	}
}

/// The iterator [`parts`] returns, walking from either end.
#[derive(Clone, Debug)]
pub struct Parts<'a> {
	rest: Option<&'a str>,
}

// Whether the `/` at `at` is escaped: an odd run of `\` before it. `/` and `\` are ASCII, so
// the bytes before a separator never sit inside a multi-byte character. A path without `\`
// pays one byte compare per separator.
fn escaped(bytes: &[u8], at: usize) -> bool {
	bytes[..at].iter().rev().take_while(|&&b| b == b'\\').count() % 2 == 1
}

impl<'a> Iterator for Parts<'a> {
	type Item = &'a str;

	fn next(&mut self) -> Option<&'a str> {
		let s = self.rest?;
		let bytes = s.as_bytes();
		let mut from = 0;
		while let Some(i) = s[from..].find('/') {
			let at = from + i;
			if !escaped(bytes, at) {
				self.rest = Some(&s[at + 1..]);
				return Some(&s[..at]);
			}
			from = at + 1;
		}
		self.rest = None;
		Some(s)
	}
}

impl DoubleEndedIterator for Parts<'_> {
	fn next_back(&mut self) -> Option<Self::Item> {
		let s = self.rest?;
		let bytes = s.as_bytes();
		let mut to = s.len();
		while let Some(at) = s[..to].rfind('/') {
			if !escaped(bytes, at) {
				self.rest = Some(&s[..at]);
				return Some(&s[at + 1..]);
			}
			to = at;
		}
		self.rest = None;
		Some(s)
	}
}

impl std::iter::FusedIterator for Parts<'_> {}

/// A segment's content: each escaped `\` or `/` as the byte itself.
///
/// Borrows a segment with no escape. Expects a segment as [`parts`] yields it from a valid
/// path, where every `\` escapes the byte after it.
///
/// ```
/// assert_eq!(kixel_net::path::unescape(r"a\/b\\c"), r"a/b\c");
/// assert_eq!(kixel_net::path::unescape("plain"), "plain");
/// ```
pub fn unescape(segment: &str) -> Cow<'_, str> {
	if !segment.contains('\\') {
		return Cow::Borrowed(segment);
	}
	let mut out = String::with_capacity(segment.len());
	let mut chars = segment.chars();
	while let Some(c) = chars.next() {
		match c {
			'\\' => out.extend(chars.next()),
			c => out.push(c),
		}
	}
	Cow::Owned(out)
}

/// The segment holding `content`: each `\` or `/` escaped by a `\`. The inverse of [`unescape`].
///
/// Borrows content with neither.
///
/// ```
/// assert_eq!(kixel_net::path::escape(r"a/b\c"), r"a\/b\\c");
/// ```
pub fn escape(content: &str) -> Cow<'_, str> {
	if !content.contains(['\\', '/']) {
		return Cow::Borrowed(content);
	}
	let mut out = String::with_capacity(content.len() + 2);
	for c in content.chars() {
		if matches!(c, '\\' | '/') {
			out.push('\\');
		}
		out.push(c);
	}
	Cow::Owned(out)
}

/// Whether `segment` is escaped: every `\` escapes a `\` or `/`, and no `/` is bare. An empty
/// segment passes, so callers check emptiness themselves.
pub(crate) fn is_segment(segment: &str) -> bool {
	let mut bytes = segment.bytes();
	while let Some(b) = bytes.next() {
		match b {
			b'\\' if matches!(bytes.next(), Some(b'\\' | b'/')) => {}
			b'\\' | b'/' => return false,
			_ => {}
		}
	}
	true
}

#[cfg(test)]
mod tests;

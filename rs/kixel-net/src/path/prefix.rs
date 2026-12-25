use std::cmp::Ordering;
use std::fmt;
use std::str::FromStr;

use super::Path;
use super::parts::{is_segment, parts};

/// The most prefixes a serialized [`Prefixes`] may list, as many as a kixel Route Stream asks for.
/// Rooting a set copies the root into each member, so this bounds what a grant can make us copy.
const MAX_LISTED: usize = 1024;

/// Why a string is not a valid [`Prefix`].
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum InvalidPrefix {
	/// The text holds a `*`. A grant is a set of prefixes, each covering its whole subtree,
	/// so it takes no wildcard: `foo` already covers what `foo/**` meant.
	Wildcard(String),
	/// A segment is empty: a leading, trailing, or doubled `/`.
	EmptySegment,
	/// A segment holds a bare `/` or a `\` that escapes neither `\` nor `/`.
	InvalidSegment(String),
	/// More than [`Path::MAX_PARTS`] segments.
	TooManySegments,
	/// Longer than [`Path::MAX_BYTES`].
	TooLong,
}

impl fmt::Display for InvalidPrefix {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Wildcard(text) if text == "**" => {
				write!(
					f,
					"`**` is a wildcard: grants are prefixes, and the empty prefix covers every path"
				)
			}
			Self::Wildcard(text) => match text
				.strip_suffix("/**")
				.filter(|head| !head.is_empty() && !head.contains('*'))
			{
				Some(head) => write!(
					f,
					"`{text}` is a wildcard: grants are prefixes, and `{head}` covers `{head}` and every path beneath it"
				),
				None => write!(
					f,
					"`{text}` holds a wildcard: grants are prefixes, each covering one path and every path beneath it"
				),
			},
			Self::EmptySegment => write!(f, "invalid prefix: empty path segment"),
			Self::InvalidSegment(segment) => write!(f, "invalid prefix: invalid segment {segment:?}"),
			Self::TooManySegments => write!(f, "invalid prefix: more than {} segments", Path::MAX_PARTS),
			Self::TooLong => write!(f, "invalid prefix: more than {} bytes", Path::MAX_BYTES),
		}
	}
}

impl std::error::Error for InvalidPrefix {}

/// One member of a grant: a path, covering itself and every path beneath it.
///
/// The empty prefix covers every path. A prefix is spelled like a path: `/`-separated
/// segments, a `\` escaping the `\` or `/` after it, at most [`Path::MAX_PARTS`]
/// segments and [`Path::MAX_BYTES`] bytes, and no leading, trailing, or doubled `/`. It never holds a `*`: parsing one
/// fails loudly with [`InvalidPrefix::Wildcard`], since a grant never names a wildcard.
///
/// Ordered segment by segment, so a prefix sorts right before every path beneath it.
#[derive(Clone, Default, PartialEq, Eq, Hash)]
pub struct Prefix {
	text: String,
}

impl Prefix {
	/// The empty prefix, covering every path.
	pub fn all() -> Self {
		Self::default()
	}

	/// The canonical text.
	pub fn as_str(&self) -> &str {
		&self.text
	}

	/// Whether this is the empty prefix, covering every path.
	pub fn is_empty(&self) -> bool {
		self.text.is_empty()
	}

	/// Whether `path` is this prefix or beneath it. The path is normalized like a broadcast
	/// path (slashes trimmed and collapsed).
	pub fn matches(&self, path: &str) -> bool {
		beneath(path, &self.text)
	}

	/// Whether this prefix covers some path at or beneath `path`: one lies beneath the other.
	/// The path is normalized like a broadcast path.
	pub fn overlaps(&self, path: &str) -> bool {
		beneath(path, &self.text) || beneath(&self.text, path)
	}

	/// This prefix placed beneath the path `root`, normalized like a broadcast path (slashes
	/// trimmed and collapsed). Fails when `root` holds a wildcard or a malformed escape, or
	/// the result has too many segments or bytes.
	pub fn rooted(&self, root: &str) -> Result<Self, InvalidPrefix> {
		let root: Prefix = normalize(root).parse()?;
		match (root.is_empty(), self.is_empty()) {
			(true, _) => Ok(self.clone()),
			(false, true) => Ok(root),
			(false, false) => {
				if parts(&root.text).count() + parts(&self.text).count() > Path::MAX_PARTS {
					return Err(InvalidPrefix::TooManySegments);
				}
				if root.text.len() + 1 + self.text.len() > Path::MAX_BYTES {
					return Err(InvalidPrefix::TooLong);
				}
				Ok(Self {
					text: format!("{}/{}", root.text, self.text),
				})
			}
		}
	}

	/// This prefix as seen from the path `root`, normalized like a broadcast path: the rest
	/// beneath it, or the empty prefix when this one covers `root` already. `None` when they
	/// share no path.
	pub fn rebase(&self, root: &str) -> Option<Self> {
		// Segment by segment, so a root ending inside an escape matches no segment.
		let mut root = parts(root).filter(|part| !part.is_empty());
		let mut mine = parts(&self.text);
		let mut end = 0;
		loop {
			match (root.next(), mine.next()) {
				// This prefix ends at or above the root, so it covers all of it.
				(_, None) => return Some(Self::all()),
				// The root ends above this prefix: the rest of it is what lies beneath.
				(None, Some(_)) => {
					return Some(Self {
						text: self.text[end..].to_string(),
					});
				}
				(Some(theirs), Some(ours)) if theirs == ours => end += ours.len() + 1,
				(Some(_), Some(_)) => return None,
			}
		}
	}

	/// Whether `other` is this prefix or beneath it. Both are canonical and never end inside
	/// an escape, so the byte after this one is a separator exactly when it is a `/`.
	fn contains(&self, other: &Prefix) -> bool {
		let (path, prefix) = (&other.text, &self.text);
		path.starts_with(prefix.as_str())
			&& (prefix.is_empty() || path.len() == prefix.len() || path.as_bytes()[prefix.len()] == b'/')
	}
}

/// Whether `path` is `prefix` or beneath it, segment by segment with both normalized like a
/// broadcast path, so neither has to be canonical.
fn beneath(path: &str, prefix: &str) -> bool {
	let mut path = segments(path);
	segments(prefix).all(|segment| path.next() == Some(segment))
}

/// The segments of `path` normalized like a broadcast path: empty ones dropped.
fn segments(path: &str) -> impl Iterator<Item = &str> {
	parts(path).filter(|part| !part.is_empty())
}

/// `path` with its slashes trimmed and collapsed, as a broadcast path is normalized.
fn normalize(path: &str) -> std::borrow::Cow<'_, str> {
	if parts(path).all(|part| !part.is_empty()) {
		return path.into();
	}
	segments(path).collect::<Vec<_>>().join("/").into()
}

/// Segment-by-segment order of two canonical paths.
fn order(a: &str, b: &str) -> Ordering {
	parts(a).cmp(parts(b))
}

impl Ord for Prefix {
	fn cmp(&self, other: &Self) -> Ordering {
		order(&self.text, &other.text)
	}
}

impl PartialOrd for Prefix {
	fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
		Some(self.cmp(other))
	}
}

impl FromStr for Prefix {
	type Err = InvalidPrefix;

	/// Parse a prefix's text. A `*` anywhere is refused before anything else, so a wildcard
	/// written where a prefix belongs always says so. Slashes are not normalized: a
	/// leading, trailing, or doubled `/` is an error, so a typo cannot silently widen a grant.
	fn from_str(text: &str) -> Result<Self, InvalidPrefix> {
		if text.contains('*') {
			return Err(InvalidPrefix::Wildcard(text.to_string()));
		}
		if text.len() > Path::MAX_BYTES {
			return Err(InvalidPrefix::TooLong);
		}
		// One past the limit is enough to refuse, without splitting a peer's megabytes of
		// `a/a/...` first.
		let mut count = 0;
		for part in parts(text).take(Path::MAX_PARTS + 1) {
			count += 1;
			if part.is_empty() {
				return Err(InvalidPrefix::EmptySegment);
			}
			if !is_segment(part) {
				return Err(InvalidPrefix::InvalidSegment(part.to_string()));
			}
		}
		if count > Path::MAX_PARTS {
			return Err(InvalidPrefix::TooManySegments);
		}
		Ok(Self { text: text.to_string() })
	}
}

impl TryFrom<&str> for Prefix {
	type Error = InvalidPrefix;

	fn try_from(text: &str) -> Result<Self, InvalidPrefix> {
		text.parse()
	}
}

impl TryFrom<String> for Prefix {
	type Error = InvalidPrefix;

	fn try_from(text: String) -> Result<Self, InvalidPrefix> {
		text.parse()
	}
}

impl fmt::Display for Prefix {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str(&self.text)
	}
}

impl fmt::Debug for Prefix {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		fmt::Debug::fmt(&self.text, f)
	}
}

impl serde::Serialize for Prefix {
	fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
		serializer.serialize_str(&self.text)
	}
}

impl<'de> serde::Deserialize<'de> for Prefix {
	fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
		let text = <std::borrow::Cow<'de, str>>::deserialize(deserializer)?;
		text.parse().map_err(serde::de::Error::custom)
	}
}

/// A grant: a set of prefixes, reduced so no member lies beneath another.
///
/// Order is canonical (see [`Prefix`]), so two sets covering the same paths compare equal.
/// The empty set grants nothing; [`all`](Self::all) grants everything.
///
/// Every operation costs near-linear time in the members it reads: collecting sorts once
/// and sweeps, and a query binary-searches each prefix above the path it asks about, of
/// which there are at most [`Path::MAX_PARTS`] + 1. So a peer's grant costs
/// O(n log n) to read, whatever its shape.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Prefixes(Vec<Prefix>);

impl Prefixes {
	/// The empty set, which grants nothing.
	pub fn new() -> Self {
		Self::default()
	}

	/// The set of the empty prefix, which grants every path.
	pub fn all() -> Self {
		Self(vec![Prefix::all()])
	}

	/// Add a prefix, dropping the members beneath it. Returns `false` when a member already
	/// covers it, leaving the set unchanged.
	pub fn insert(&mut self, prefix: Prefix) -> bool {
		if self.holds(&prefix) {
			return false;
		}
		// Everything beneath the new member sorts right after where it goes.
		let at = self.0.partition_point(|member| member < &prefix);
		let end = at + self.0[at..].iter().take_while(|member| prefix.contains(member)).count();
		self.0.splice(at..end, [prefix]);
		true
	}

	/// Whether some member covers `path`, normalized like a broadcast path.
	pub fn matches(&self, path: &str) -> bool {
		!self.0.is_empty() && self.covering(&normalize(path)).is_some()
	}

	/// Whether some member covers `prefix`, which is canonical already.
	fn holds(&self, prefix: &Prefix) -> bool {
		self.covering(&prefix.text).is_some()
	}

	/// The member covering the normalized `path`, if any.
	fn covering(&self, path: &str) -> Option<&Prefix> {
		// Each prefix of the path at a segment boundary, the empty one first. No member is
		// deeper than a prefix may be, so the ancestors past that depth are never searched.
		let ancestors = std::iter::once(0).chain(parts(path).enumerate().scan(0, |end, (i, part)| {
			*end += usize::from(i > 0) + part.len();
			Some(*end)
		}));
		ancestors.take(Path::MAX_PARTS + 1).find_map(|end| {
			let ancestor = &path[..end];
			let index = self.0.binary_search_by(|member| order(&member.text, ancestor)).ok()?;
			Some(&self.0[index])
		})
	}

	/// Whether every member of `other` is covered here: `other` grants nothing this set
	/// does not. The empty set is covered by anything.
	pub fn covers(&self, other: &Self) -> bool {
		other.0.iter().all(|prefix| self.holds(prefix))
	}

	/// Whether some member covers a path at or beneath `path`, normalized like a broadcast
	/// path.
	pub fn overlaps(&self, path: &str) -> bool {
		if self.0.is_empty() {
			return false;
		}
		let path = normalize(path);
		let path = path.as_ref();
		if self.covering(path).is_some() {
			return true;
		}
		// Members beneath it sort right after it.
		let at = self
			.0
			.partition_point(|member| order(&member.text, path) == Ordering::Less);
		self.0.get(at).is_some_and(|member| beneath(&member.text, path))
	}

	/// The paths both sets grant. Each member of the result is a member of one side lying
	/// within the other, so it never grows past both sets together.
	pub fn intersect(&self, other: &Self) -> Self {
		let ours = self.0.iter().filter(|prefix| other.holds(prefix));
		let theirs = other.0.iter().filter(|prefix| self.holds(prefix));
		ours.chain(theirs).cloned().collect()
	}

	/// Every member as seen from the path `root`; see [`Prefix::rebase`].
	pub fn rebase(&self, root: &str) -> Self {
		self.0.iter().filter_map(|prefix| prefix.rebase(root)).collect()
	}

	/// Every member placed beneath the path `root`; see [`Prefix::rooted`].
	pub fn rooted(&self, root: &str) -> Result<Self, InvalidPrefix> {
		self.0.iter().map(|prefix| prefix.rooted(root)).collect()
	}

	/// The members, in canonical order.
	pub fn iter(&self) -> std::slice::Iter<'_, Prefix> {
		self.0.iter()
	}

	/// The number of members.
	pub fn len(&self) -> usize {
		self.0.len()
	}

	/// Whether there are no members, so nothing is granted.
	pub fn is_empty(&self) -> bool {
		self.0.is_empty()
	}
}

impl From<Prefix> for Prefixes {
	fn from(prefix: Prefix) -> Self {
		Self(vec![prefix])
	}
}

impl FromIterator<Prefix> for Prefixes {
	/// Reduce in one sort and one sweep: a member's subtree sorts right after it, so each
	/// prefix is beneath a member kept already only if it is beneath the last one kept.
	fn from_iter<I: IntoIterator<Item = Prefix>>(iter: I) -> Self {
		let mut sorted: Vec<Prefix> = iter.into_iter().collect();
		sorted.sort_unstable();
		let mut kept: Vec<Prefix> = Vec::with_capacity(sorted.len());
		for prefix in sorted {
			if kept.last().is_none_or(|last| !last.contains(&prefix)) {
				kept.push(prefix);
			}
		}
		kept.shrink_to_fit();
		Self(kept)
	}
}

impl Extend<Prefix> for Prefixes {
	/// Reduce the members and the new prefixes together, in one pass.
	fn extend<I: IntoIterator<Item = Prefix>>(&mut self, iter: I) {
		let members = std::mem::take(&mut self.0);
		*self = members.into_iter().chain(iter).collect();
	}
}

impl IntoIterator for Prefixes {
	type Item = Prefix;
	type IntoIter = std::vec::IntoIter<Prefix>;

	fn into_iter(self) -> Self::IntoIter {
		self.0.into_iter()
	}
}

impl<'a> IntoIterator for &'a Prefixes {
	type Item = &'a Prefix;
	type IntoIter = std::slice::Iter<'a, Prefix>;

	fn into_iter(self) -> Self::IntoIter {
		self.0.iter()
	}
}

impl serde::Serialize for Prefixes {
	fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
		serializer.collect_seq(self.iter())
	}
}

impl<'de> serde::Deserialize<'de> for Prefixes {
	/// Reads a list of at most 1,024 prefixes and reduces it, so a persisted grant is canonical
	/// after a round trip.
	fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
		let listed = Vec::<Prefix>::deserialize(deserializer)?;
		if listed.len() > MAX_LISTED {
			return Err(serde::de::Error::custom(format!("more than {MAX_LISTED} prefixes")));
		}
		Ok(listed.into_iter().collect())
	}
}

#[cfg(test)]
mod tests;

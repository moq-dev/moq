use std::borrow::Cow;
use std::cmp::Ordering;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::str::FromStr;
use std::sync::OnceLock;

use super::Path;
use super::parts::{is_segment, parts};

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
		}
	}
}

impl std::error::Error for InvalidPrefix {}

/// One member of a grant: a path, covering itself and every path beneath it.
///
/// The empty prefix covers every path. A prefix is spelled like a path: `/`-separated
/// segments, a `\` escaping the `\` or `/` after it, at most [`Path::MAX_PARTS`]
/// segments, and no leading, trailing, or doubled `/`. It never holds a `*`: parsing one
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
	/// the result has too many segments.
	pub fn rooted(&self, root: &str) -> Result<Self, InvalidPrefix> {
		let root: Prefix = normalize(root).parse()?;
		if parts(&root.text).count() + parts(&self.text).count() > Path::MAX_PARTS {
			return Err(InvalidPrefix::TooManySegments);
		}
		Ok(Self {
			text: join(&root.text, &self.text),
		})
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
fn normalize(path: &str) -> Cow<'_, str> {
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
		let text = <Cow<'de, str>>::deserialize(deserializer)?;
		text.parse().map_err(serde::de::Error::custom)
	}
}

/// `path` as seen from `root`, both normalized: the rest of it, or `None` when it is not
/// `root` or beneath it. Segment by segment, so a root ending inside an escape matches none.
fn strip<'a>(path: &'a str, root: &str) -> Option<&'a str> {
	let mut theirs = parts(path);
	let mut end = 0;
	for part in parts(root) {
		if theirs.next() != Some(part) {
			return None;
		}
		end += part.len() + 1;
	}
	// Past the end when the path is the root itself, which leaves nothing.
	Some(path.get(end..).unwrap_or_default())
}

/// The member covering the normalized `path`, if any. `members` are reduced and sorted.
fn covering<'a>(members: &'a [Prefix], path: &str) -> Option<&'a Prefix> {
	// Each prefix of the path at a segment boundary, the empty one first. No member is
	// deeper than a prefix may be, so the ancestors past that depth are never searched.
	let ancestors = std::iter::once(0).chain(parts(path).enumerate().scan(0, |end, (i, part)| {
		*end += usize::from(i > 0) + part.len();
		Some(*end)
	}));
	ancestors.take(Path::MAX_PARTS + 1).find_map(|end| {
		let ancestor = &path[..end];
		let index = members.binary_search_by(|member| order(&member.text, ancestor)).ok()?;
		Some(&members[index])
	})
}

/// The members at or beneath the normalized `path`: the run sorting right after it.
fn run<'a>(members: &'a [Prefix], path: &str) -> &'a [Prefix] {
	let at = members.partition_point(|member| order(&member.text, path) == Ordering::Less);
	let rest = &members[at..];
	&rest[..rest.partition_point(|member| strip(&member.text, path).is_some())]
}

/// The members as seen from the normalized `path`: the empty prefix alone when one covers it,
/// and otherwise the rest of each one beneath it.
fn within<'a>(members: &'a [Prefix], path: &str) -> Cow<'a, [Prefix]> {
	if path.is_empty() {
		return members.into();
	}
	if covering(members, path).is_some() {
		return vec![Prefix::all()].into();
	}
	let rest = run(members, path).iter().filter_map(|member| strip(&member.text, path));
	rest.map(|text| Prefix { text: text.to_string() }).collect()
}

/// The canonical path `path` placed beneath the canonical `root`.
fn join(root: &str, path: &str) -> String {
	match (root.is_empty(), path.is_empty()) {
		(true, _) => path.to_string(),
		(false, true) => root.to_string(),
		(false, false) => format!("{root}/{path}"),
	}
}

/// Sort and reduce in one sweep: a member's subtree sorts right after it, so each prefix is
/// beneath a member kept already only if it is beneath the last one kept.
fn reduce(mut sorted: Vec<Prefix>) -> Vec<Prefix> {
	sorted.sort_unstable();
	let mut kept: Vec<Prefix> = Vec::with_capacity(sorted.len());
	for prefix in sorted {
		if kept.last().is_none_or(|last| !last.contains(&prefix)) {
			kept.push(prefix);
		}
	}
	kept.shrink_to_fit();
	kept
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
///
/// A set [rooted](Self::rooted) beneath a path holds that path once, and only reading the
/// members out ([`iter`](Self::iter), encoding, hashing) spells it into each of them.
#[derive(Clone, Default)]
pub struct Prefixes(Set);

#[derive(Clone, Default)]
struct Set {
	/// The path every member lies beneath, when that is not every path. Any split between it and
	/// the members means the same set, so nothing compares it alone. `None` without members.
	root: Option<Box<Root>>,
	/// The members relative to the root, reduced and sorted.
	members: Vec<Prefix>,
}

/// The non-empty path a set's members share.
#[derive(Clone)]
struct Root {
	path: Prefix,
	/// The members with the path spelled into each, once something reads them.
	absolute: OnceLock<Vec<Prefix>>,
}

impl Prefixes {
	/// The empty set, which grants nothing.
	pub fn new() -> Self {
		Self::default()
	}

	/// The set of the empty prefix, which grants every path.
	pub fn all() -> Self {
		Prefix::all().into()
	}

	/// The set of the reduced, sorted `members` beneath the canonical `root`.
	fn beneath(root: String, members: Vec<Prefix>) -> Self {
		let root = (!root.is_empty() && !members.is_empty()).then(|| {
			Box::new(Root {
				path: Prefix { text: root },
				absolute: OnceLock::new(),
			})
		});
		Self(Set { root, members })
	}

	/// The path every member lies beneath.
	fn root(&self) -> &str {
		self.0.root.as_ref().map_or("", |root| root.path.as_str())
	}

	/// The members, each spelled in full.
	fn absolute(&self) -> &[Prefix] {
		let Some(root) = &self.0.root else {
			return &self.0.members;
		};
		root.absolute.get_or_init(|| {
			let texts = self.0.members.iter().map(|member| join(&root.path.text, &member.text));
			texts.map(|text| Prefix { text }).collect()
		})
	}

	/// Take the members out, each spelled in full.
	fn into_absolute(self) -> Vec<Prefix> {
		self.absolute();
		match self.0.root {
			Some(root) => root.absolute.into_inner().unwrap_or_default(),
			None => self.0.members,
		}
	}

	/// Add a prefix, dropping the members beneath it. Returns `false` when a member already
	/// covers it, leaving the set unchanged.
	pub fn insert(&mut self, prefix: Prefix) -> bool {
		if self.holds(&prefix) {
			return false;
		}
		let prefix = match strip(&prefix.text, self.root()) {
			Some(rest) => Prefix { text: rest.to_string() },
			// It lies outside the shared root, so the set no longer has one.
			None => {
				*self = Self::beneath(String::new(), std::mem::take(self).into_absolute());
				prefix
			}
		};
		if let Some(root) = &mut self.0.root {
			root.absolute.take();
		}
		// Everything beneath the new member sorts right after where it goes.
		let at = self.0.members.partition_point(|member| member < &prefix);
		let end = at + run(&self.0.members[at..], &prefix.text).len();
		self.0.members.splice(at..end, [prefix]);
		true
	}

	/// Whether some member covers `path`, normalized like a broadcast path.
	pub fn matches(&self, path: &str) -> bool {
		!self.is_empty() && self.covers_path(&normalize(path))
	}

	/// Whether some member covers `prefix`, which is canonical already.
	fn holds(&self, prefix: &Prefix) -> bool {
		self.covers_path(&prefix.text)
	}

	/// Whether some member covers the normalized `path`.
	fn covers_path(&self, path: &str) -> bool {
		strip(path, self.root()).is_some_and(|rest| covering(&self.0.members, rest).is_some())
	}

	/// Whether every member of `other` is covered here: `other` grants nothing this set
	/// does not. The empty set is covered by anything.
	pub fn covers(&self, other: &Self) -> bool {
		if let Some(rest) = strip(other.root(), self.root()) {
			let members = within(&self.0.members, rest);
			return (other.0.members.iter()).all(|prefix| covering(&members, &prefix.text).is_some());
		}
		let Some(rest) = strip(self.root(), other.root()) else {
			return other.is_empty();
		};
		(other.0.members.iter())
			.all(|prefix| strip(&prefix.text, rest).is_some_and(|path| covering(&self.0.members, path).is_some()))
	}

	/// Whether some member covers a path at or beneath `path`, normalized like a broadcast
	/// path.
	pub fn overlaps(&self, path: &str) -> bool {
		if self.is_empty() {
			return false;
		}
		let path = normalize(path);
		match strip(&path, self.root()) {
			Some(rest) => covering(&self.0.members, rest).is_some() || !run(&self.0.members, rest).is_empty(),
			// Every member lies beneath the root, so beneath a path above it too.
			None => strip(self.root(), &path).is_some(),
		}
	}

	/// The paths both sets grant. Each member of the result is a member of one side lying
	/// within the other, so it never grows past both sets together.
	pub fn intersect(&self, other: &Self) -> Self {
		// Compared beneath the deeper of the two roots, which holds everything both grant.
		let (outer, inner, rest) = match strip(other.root(), self.root()) {
			Some(rest) => (self, other, rest),
			None => match strip(self.root(), other.root()) {
				Some(rest) => (other, self, rest),
				None => return Self::new(),
			},
		};
		let theirs = &inner.0.members;
		let ours = within(&outer.0.members, rest);
		let held = |by: &[Prefix], prefix: &Prefix| covering(by, &prefix.text).is_some();
		let both = (ours.iter().filter(|prefix| held(theirs, prefix)))
			.chain(theirs.iter().filter(|prefix| held(&ours, prefix)));
		Self::beneath(inner.root().to_string(), reduce(both.cloned().collect()))
	}

	/// Every member as seen from the path `root`; see [`Prefix::rebase`].
	pub fn rebase(&self, root: &str) -> Self {
		let root = normalize(root);
		if let Some(rest) = strip(self.root(), &root) {
			return Self::beneath(rest.to_string(), self.0.members.clone());
		}
		match strip(&root, self.root()) {
			Some(rest) => Self::beneath(String::new(), within(&self.0.members, rest).into_owned()),
			None => Self::new(),
		}
	}

	/// Every member placed beneath the path `root`; see [`Prefix::rooted`]. The root is read
	/// and held once, whatever the number of members.
	pub fn rooted(&self, root: &str) -> Result<Self, InvalidPrefix> {
		if self.is_empty() {
			return Ok(Self::new());
		}
		let root = match &self.0.root {
			Some(above) => above.path.rooted(root)?,
			None => Prefix::all().rooted(root)?,
		};
		let deepest = (self.0.members.iter()).map(|member| parts(&member.text).count()).max();
		if parts(&root.text).count() + deepest.unwrap_or_default() > Path::MAX_PARTS {
			return Err(InvalidPrefix::TooManySegments);
		}
		Ok(Self::beneath(root.text, self.0.members.clone()))
	}

	/// The members, in canonical order.
	pub fn iter(&self) -> std::slice::Iter<'_, Prefix> {
		self.absolute().iter()
	}

	/// The number of members.
	pub fn len(&self) -> usize {
		self.0.members.len()
	}

	/// Whether there are no members, so nothing is granted.
	pub fn is_empty(&self) -> bool {
		self.0.members.is_empty()
	}
}

impl PartialEq for Prefixes {
	/// Whether both grant the same paths, wherever each splits its root from its members.
	fn eq(&self, other: &Self) -> bool {
		if self.len() != other.len() {
			return false;
		}
		let same = |outer: &Self, inner: &Self, rest: &str| {
			(outer.0.members.iter().zip(&inner.0.members)).all(|(a, b)| strip(&a.text, rest) == Some(b.text.as_str()))
		};
		if let Some(rest) = strip(other.root(), self.root()) {
			return same(self, other, rest);
		}
		strip(self.root(), other.root()).is_some_and(|rest| same(other, self, rest))
	}
}

impl Eq for Prefixes {}

impl Hash for Prefixes {
	/// Equal sets may split their roots differently, so this hashes the members in full.
	fn hash<H: Hasher>(&self, state: &mut H) {
		self.absolute().hash(state);
	}
}

impl fmt::Debug for Prefixes {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_tuple("Prefixes").field(&self.absolute()).finish()
	}
}

impl From<Prefix> for Prefixes {
	fn from(prefix: Prefix) -> Self {
		Self::beneath(String::new(), vec![prefix])
	}
}

impl FromIterator<Prefix> for Prefixes {
	/// Reduce in one sort and one sweep.
	fn from_iter<I: IntoIterator<Item = Prefix>>(iter: I) -> Self {
		Self::beneath(String::new(), reduce(iter.into_iter().collect()))
	}
}

impl Extend<Prefix> for Prefixes {
	/// Reduce the members and the new prefixes together, in one pass.
	fn extend<I: IntoIterator<Item = Prefix>>(&mut self, iter: I) {
		let members = std::mem::take(self).into_absolute();
		*self = members.into_iter().chain(iter).collect();
	}
}

impl IntoIterator for Prefixes {
	type Item = Prefix;
	type IntoIter = std::vec::IntoIter<Prefix>;

	fn into_iter(self) -> Self::IntoIter {
		self.into_absolute().into_iter()
	}
}

impl<'a> IntoIterator for &'a Prefixes {
	type Item = &'a Prefix;
	type IntoIter = std::slice::Iter<'a, Prefix>;

	fn into_iter(self) -> Self::IntoIter {
		self.iter()
	}
}

impl serde::Serialize for Prefixes {
	fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
		serializer.collect_seq(self.iter())
	}
}

impl<'de> serde::Deserialize<'de> for Prefixes {
	/// Reads a list and reduces it, so a persisted grant is canonical after a round trip.
	fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
		Ok(Vec::<Prefix>::deserialize(deserializer)?.into_iter().collect())
	}
}

#[cfg(test)]
mod tests;

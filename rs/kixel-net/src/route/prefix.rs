//! Lookups by prefix in the route layer's path-keyed maps.

use std::{
	collections::{BTreeMap, BTreeSet},
	ops::{Bound, RangeBounds},
};

use crate::Path;

/// Whether `path` is `prefix` or lies below it, matching whole segments.
pub fn within(path: &Path, prefix: &Path) -> bool {
	path.has_prefix(prefix)
}

/// All descendants of a prefix. Whole segments lie in `prefix/`..`prefix0`;
/// the root excludes only itself. Both map and set indexes use these bounds.
struct Descendants {
	lo: String,
	hi: Option<String>,
	root: bool,
}

impl Descendants {
	fn new(prefix: &Path) -> Self {
		Self {
			lo: if prefix.is_empty() {
				String::new()
			} else {
				format!("{prefix}/")
			},
			hi: (!prefix.is_empty()).then(|| format!("{prefix}0")),
			root: prefix.is_empty(),
		}
	}
}

impl RangeBounds<str> for Descendants {
	fn start_bound(&self) -> Bound<&str> {
		if self.root {
			Bound::Excluded(&self.lo)
		} else {
			Bound::Included(&self.lo)
		}
	}

	fn end_bound(&self) -> Bound<&str> {
		self.hi.as_deref().map_or(Bound::Unbounded, Bound::Excluded)
	}
}

/// The entries of `map` strictly below `prefix`, as one range.
pub fn below<'a, V>(map: &'a BTreeMap<Path, V>, prefix: &Path) -> impl Iterator<Item = (&'a Path, &'a V)> {
	map.range::<str, _>(Descendants::new(prefix))
}

/// The entries of `map` strictly below `prefix`, past each subtree strictly below one of
/// `skips` (whose own entry stays): one range lookup per skipped subtree rather than a walk
/// of it. Skips at or above `prefix` skip nothing.
pub fn below_except<'a, V>(
	map: &'a BTreeMap<Path, V>,
	prefix: &Path,
	skips: &'a BTreeSet<Path>,
) -> impl Iterator<Item = (&'a Path, &'a V)> + 'a {
	below_except_from(map, prefix, skips, None)
}

/// [`below_except`], from the path `from` below `prefix` on.
fn below_except_from<'a, V>(
	map: &'a BTreeMap<Path, V>,
	prefix: &Path,
	skips: &'a BTreeSet<Path>,
	from: Option<&Path>,
) -> impl Iterator<Item = (&'a Path, &'a V)> + 'a {
	let range = Descendants::new(prefix);
	let bounds = (range.start_bound(), range.end_bound());
	// Without a skip strictly below `prefix`, it is one walk of the range.
	let skipping = skips.range::<str, _>(bounds).next().is_some();
	let start = from.map_or(bounds.0, |from| Bound::Included(from.as_str()));
	let mut entries = map.range::<str, _>((start, bounds.1));
	let end = range.end_bound().map(str::to_string);
	// The heads of a path below `prefix` that lie strictly below it.
	let depth = prefix.parts().count() + 1;
	std::iter::from_fn(move || {
		loop {
			let (path, value) = entries.next()?;
			let skip = skipping
				.then(|| {
					let parts = path.parts().count();
					(heads(path).take(parts).skip(depth)).find(|head| skips.contains(*head))
				})
				.flatten();
			let Some(skip) = skip else {
				return Some((path, value));
			};
			// Whole segments below the skip lie in `skip/`..`skip0`, so its siblings sort
			// before that and nothing in its subtree after.
			let past = format!("{skip}0");
			entries = map.range::<str, _>((Bound::Included(past.as_str()), end.as_ref().map(String::as_str)));
		}
	})
}

/// The entries of `map` at or below `region` that read otherwise once a reader asks for it,
/// or no longer does, while it asks for `other` on the other side of that change: past each
/// subtree strictly below one of `other`, which both sides read alike. One of `other` above
/// `region` leaves only `region` itself, and `region` itself leaves nothing.
///
/// With `from`, one of those paths, it starts there, whether or not `map` still has it.
pub(crate) fn reshaped<'a, V>(
	map: &'a BTreeMap<Path, V>,
	region: &'a Path,
	other: &'a BTreeSet<Path>,
	from: Option<&Path>,
) -> impl Iterator<Item = (&'a Path, &'a V)> + 'a {
	let covering = heads(region).find(|head| other.contains(*head));
	let from = from.filter(|from| *from != region);
	let at = (covering != Some(region.as_str()) && from.is_none())
		.then(|| map.get_key_value(region))
		.flatten();
	let inside = covering.is_none().then(|| below_except_from(map, region, other, from));
	at.into_iter().chain(inside.into_iter().flatten())
}

/// The paths in `set` at or below `prefix`, without walking its siblings.
pub fn within_set<'a>(set: &'a BTreeSet<Path>, prefix: &Path) -> impl Iterator<Item = &'a Path> {
	set.get(prefix)
		.into_iter()
		.chain(set.range::<str, _>(Descendants::new(prefix)))
}

/// `path` and every prefix above it, the root first.
pub fn ancestors(path: &Path) -> impl DoubleEndedIterator<Item = Path> + '_ {
	(0..=path.parts().count()).filter_map(|n| path.head(n))
}

/// Whether `path` lies within any of `regions`: one lookup per segment.
pub fn within_any(path: &Path, regions: &BTreeSet<Path>) -> bool {
	heads(path).any(|head| regions.contains(head))
}

/// `path` and every prefix above it, the root first, as the strings a `Path`-keyed
/// map is looked up by.
pub fn heads(path: &Path) -> impl Iterator<Item = &str> {
	let s = path.as_str();
	let ends = path.parts().scan(0, |end, part| {
		*end += part.len() + usize::from(*end > 0);
		Some(*end)
	});
	std::iter::once(0).chain(ends).map(move |end| &s[..end])
}

#[cfg(test)]
mod tests;

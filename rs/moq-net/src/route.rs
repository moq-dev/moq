//! Re-exports the sans-IO path-vector router from [`kixel_net::route`] with MoQ-specific helpers.

#![cfg_attr(
	not(feature = "async"),
	allow(dead_code, unused_imports, reason = "only the async session drives it")
)]

pub(crate) use kixel_net::route::*;

/// How a session this error closes counts in its stats.
pub(crate) fn close(err: Error) -> crate::stats::RouteClose {
	use crate::stats::RouteClose;
	match err {
		Error::Malformed | Error::Nested | Error::UnknownPrefix => RouteClose::Malformed,
		Error::Role | Error::Partial => RouteClose::Role,
		Error::Unasked | Error::Unrouted => RouteClose::Unasked,
		Error::ZeroCost | Error::UnknownNeighbor | Error::Duplicate => RouteClose::Other,
		_ => RouteClose::Other,
	}
}

/// The lite-06 hop a relay travels as, so a relay translating a claim for a lite-06
/// peer recognizes it coming back.
pub(crate) fn hop(relay: Id) -> Option<crate::Hop> {
	std::num::NonZeroU64::new(relay).map(crate::Hop::from)
}

/// A region one of two sets of regions holds and the other lacks: only what lies at, above, or
/// beneath it can read otherwise under one than under the other.
pub(crate) struct Moved {
	/// The region, absolute, or where it is too deep for a path, the deepest path above it.
	at: crate::Path,
	/// Whether `at` is the region itself, which paths beneath it can lie in.
	whole: bool,
	/// The other set covers the region too, from a region at or above it.
	covered: bool,
	/// The other set's regions strictly beneath it, absolute, which cover their subtrees alike.
	kept: std::collections::BTreeSet<crate::Path>,
}

impl Moved {
	/// Where the absolute sets of regions `before` and `after` disagree.
	pub(crate) fn between(
		before: &std::collections::BTreeSet<crate::Path>,
		after: &std::collections::BTreeSet<crate::Path>,
	) -> Vec<Self> {
		let moved = |region: &crate::Path, other: &std::collections::BTreeSet<crate::Path>| Self {
			at: region.clone(),
			whole: true,
			covered: within_any(region, other),
			kept: within_set(other, region).cloned().collect(),
		};
		(before.difference(after).map(|region| moved(region, after)))
			.chain(after.difference(before).map(|region| moved(region, before)))
			.collect()
	}

	/// Where `before` and `after`, each relative to `root`, disagree.
	pub(crate) fn scopes(root: &crate::Path, before: &crate::Prefixes, after: &crate::Prefixes) -> Vec<Self> {
		let absolute = |prefix: &crate::Prefix| {
			let path = crate::Path::new(prefix.as_str()).ok()?;
			root.join(&path).ok()
		};
		let moved = |prefix: &crate::Prefix, other: &crate::Prefixes| {
			// The deepest path a peer could name along it, which claims above it lie at or above.
			let (at, whole) = match absolute(prefix) {
				Some(path) => (path, true),
				None => {
					let mut at = root.clone();
					for part in kixel_net::path::parts(prefix.as_str()) {
						match crate::Path::new(part).ok().and_then(|part| at.join(&part).ok()) {
							Some(deeper) => at = deeper,
							None => break,
						}
					}
					(at, false)
				}
			};
			Self {
				at,
				whole,
				covered: other.matches(prefix.as_str()),
				// One too deep for a path holds nothing a peer could name.
				kept: beneath(other, prefix).filter_map(absolute).collect(),
			}
		};
		let (gone, came) = crate::auth::differing(before, after);
		(gone.into_iter().map(|prefix| moved(prefix, after)))
			.chain(came.into_iter().map(|prefix| moved(prefix, before)))
			.collect()
	}

	/// The entries of `map` this can reach: at each path above the region, which reads what
	/// lies beneath it, and at or beneath the region where the other set does not cover it
	/// alike. Never visits a subtree both sets cover.
	pub(crate) fn reach<'a, V>(
		&'a self,
		map: &'a std::collections::BTreeMap<crate::Path, V>,
	) -> impl Iterator<Item = (&'a crate::Path, &'a V)> + 'a {
		let above = (heads(&self.at))
			.filter(move |head| !self.whole || *head != self.at.as_str())
			.filter_map(move |head| map.get_key_value(head));
		let inside = (self.whole && !self.covered)
			.then(|| (map.get_key_value(self.at.as_str()).into_iter()).chain(outside(map, &self.at, &self.kept)));
		above.chain(inside.into_iter().flatten())
	}
}

/// The entries of `map` strictly beneath `prefix` that lie within none of `skips`, skipping each
/// one's subtree rather than walking it.
fn outside<'a, V>(
	map: &'a std::collections::BTreeMap<crate::Path, V>,
	prefix: &crate::Path,
	skips: &'a std::collections::BTreeSet<crate::Path>,
) -> impl Iterator<Item = (&'a crate::Path, &'a V)> + 'a {
	use std::ops::Bound;
	// Whole segments beneath it lie in `prefix/`..`prefix0`; the root excludes only itself.
	let end = (!prefix.is_empty()).then(|| format!("{prefix}0"));
	let mut from = match prefix.is_empty() {
		true => Bound::Excluded(String::new()),
		false => Bound::Included(format!("{prefix}/")),
	};
	std::iter::from_fn(move || {
		loop {
			let upper = end.as_deref().map_or(Bound::Unbounded, Bound::Excluded);
			let lower = from.as_ref().map(String::as_str);
			let (path, value) = map.range::<str, _>((lower, upper)).next()?;
			let skip = heads(path).find(|head| skips.contains(*head));
			// Past a skipped region's own path lie its siblings, then its subtree.
			from = match skip {
				Some(skip) if skip != path.as_str() => Bound::Included(format!("{skip}0")),
				_ => Bound::Excluded(path.to_string()),
			};
			if skip.is_none() {
				return Some((path, value));
			}
		}
	})
}

/// The members of `prefixes` strictly beneath `prefix`, which sort right after it.
fn beneath<'a>(prefixes: &'a crate::Prefixes, prefix: &'a crate::Prefix) -> impl Iterator<Item = &'a crate::Prefix> {
	let members = prefixes.iter().as_slice();
	let at = members.partition_point(|member| member <= prefix);
	members[at..].iter().take_while(move |member| {
		let mut parts = kixel_net::path::parts(member.as_str());
		kixel_net::path::parts(prefix.as_str()).all(|part| parts.next() == Some(part))
	})
}

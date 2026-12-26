//! The broadcasts an export reads from.

/// One bound broadcast, stable across route changes that continue the same stream.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
#[non_exhaustive]
pub struct Source {
	/// Path relative to the resolving origin.
	pub path: moq_net::Path,
	/// Stream identity, absent for a standalone broadcast. Do not share anonymous cache entries.
	pub identity: Option<moq_net::Identity>,
}

impl Source {
	pub(super) fn new(info: &moq_net::broadcast::Info) -> Self {
		Self {
			path: info.path.clone(),
			identity: info.identity.clone(),
		}
	}
}

/// Distinct broadcasts supplying a resource, ordered by path and stream identity.
///
/// Masters and DASH manifests name the root catalog and the sources of visible variants.
/// A media playlist names the owners of its listed segments and any reported sibling renditions,
/// or its binding when ended without segments. Included resources also name the included catalog. A catalog-only
/// init can name the catalog before its media resolves.
///
/// Share a cache entry only when [`is_shareable`](Self::is_shareable) and after authorizing
/// the route and every source. Key playlists and manifests on the query too, since child
/// URLs carry it. Omitted variants leave no trace here. Never serve a restricted viewer's
/// filtered master or manifest to a viewer with broader grants.
#[derive(Clone, Debug, Default, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct Sources(pub(super) std::collections::BTreeSet<Source>);

impl Sources {
	/// Number of distinct bindings.
	pub fn len(&self) -> usize {
		self.0.len()
	}

	/// Whether the resource has no known bindings.
	pub fn is_empty(&self) -> bool {
		self.0.is_empty()
	}

	/// Whether at least one source is known and all have stream identities.
	/// Callers must still check authorization and variant visibility.
	pub fn is_shareable(&self) -> bool {
		!self.is_empty() && self.iter().all(|source| source.identity.is_some())
	}

	/// Distinct sources in path and identity order.
	pub fn iter(&self) -> impl ExactSizeIterator<Item = &Source> {
		self.0.iter()
	}
}

impl IntoIterator for Sources {
	type Item = Source;
	type IntoIter = std::collections::btree_set::IntoIter<Source>;

	fn into_iter(self) -> Self::IntoIter {
		self.0.into_iter()
	}
}

impl<'a> IntoIterator for &'a Sources {
	type Item = &'a Source;
	type IntoIter = std::collections::btree_set::Iter<'a, Source>;

	fn into_iter(self) -> Self::IntoIter {
		self.0.iter()
	}
}

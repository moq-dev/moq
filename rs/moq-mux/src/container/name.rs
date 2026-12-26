//! Rendition names an export keys its tracks by.

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

/// A rendition's name, compared and hashed by the number its [`Names`] gave it.
///
/// An export looks its tracks up several times a frame, and a name may take most of a catalog, so
/// only a catalog update reads one. Names from different [`Names`] never meet.
#[derive(Clone, Debug, Default)]
pub(crate) struct Name {
	id: u64,
	text: Arc<str>,
}

impl std::ops::Deref for Name {
	type Target = str;
	fn deref(&self) -> &str {
		&self.text
	}
}

impl std::fmt::Display for Name {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str(&self.text)
	}
}

impl PartialEq for Name {
	fn eq(&self, other: &Self) -> bool {
		self.id == other.id
	}
}

impl Eq for Name {}

impl Hash for Name {
	fn hash<H: Hasher>(&self, state: &mut H) {
		self.id.hash(state);
	}
}

impl PartialOrd for Name {
	fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
		Some(self.cmp(other))
	}
}

impl Ord for Name {
	fn cmp(&self, other: &Self) -> Ordering {
		self.id.cmp(&other.id)
	}
}

/// The names one export has numbered.
#[derive(Debug, Default)]
pub(crate) struct Names {
	names: BTreeMap<Arc<str>, Name>,
	/// The last number given out. A default name keeps zero.
	last: u64,
}

impl Names {
	/// The number `text` has, or a new one after every other. Frames due at once go out in this
	/// order, so number a catalog's names sorted.
	pub fn intern(&mut self, text: &str) -> Name {
		if let Some(name) = self.names.get(text) {
			return name.clone();
		}
		self.last += 1;
		let name = Name {
			id: self.last,
			text: text.into(),
		};
		self.names.insert(name.text.clone(), name.clone());
		name
	}

	pub fn get(&self, text: &str) -> Option<&Name> {
		self.names.get(text)
	}

	/// Forget every name `keep` refuses. One that comes back is numbered anew.
	pub fn retain(&mut self, mut keep: impl FnMut(&Name) -> bool) {
		self.names.retain(|_, name| keep(name));
	}
}

#[cfg(test)]
mod test;

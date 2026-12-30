use std::any::TypeId;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use super::hang::{Catalog, CatalogExt};

/// The most finished renditions a catalog lists: a quarter of what readers accept, which leaves the
/// rest to live ones.
pub(super) const MAX_RETAINED: usize = super::MAX_RENDITIONS / 4;

/// The finished renditions a catalog still lists, oldest first, each with its track.
pub(super) struct Retained<E: CatalogExt> {
	entries: Vec<Ended<E>>,
	max_age: Option<Duration>,
	/// How many are held, readable without the catalog's lock.
	count: Arc<AtomicUsize>,
}

/// A finished rendition.
pub(super) struct Ended<E: CatalogExt> {
	/// The section and name it holds.
	pub key: (TypeId, String),
	/// Removes the entry from its section.
	pub remove: fn(&mut Catalog<E>, &str),
	/// Held so the listed track is still served.
	pub track: moq_net::track::Producer,
	/// Whether its window leaves out nothing the track presented.
	pub whole: bool,
	/// Where its media ends.
	pub end: Option<Duration>,
	/// When it finished.
	pub at: kio::clock::Instant,
}

impl<E: CatalogExt> Retained<E> {
	/// Hold renditions for `max_age` of media or wall time, or `None` for the count alone.
	pub fn new(max_age: Option<Duration>) -> Self {
		Self {
			entries: Vec::new(),
			max_age,
			count: Default::default(),
		}
	}

	pub fn count(&self) -> Arc<AtomicUsize> {
		self.count.clone()
	}

	pub fn push(&mut self, ended: Ended<E>) {
		self.entries.push(ended);
		self.counted();
	}

	/// Whether the rendition `name` in section `ty` finished with nothing outside its window.
	pub fn is_whole(&self, ty: TypeId, name: &str) -> bool {
		(self.entries.iter()).any(|ended| ended.whole && ended.key.0 == ty && ended.key.1 == name)
	}

	/// Remove every entry held here from `catalog`.
	pub fn strip(&self, catalog: &mut Catalog<E>) {
		for ended in &self.entries {
			(ended.remove)(catalog, &ended.key.1);
		}
	}

	/// Take the oldest rendition, of those in `sections` when given.
	pub fn oldest(&mut self, sections: Option<&[TypeId]>) -> Option<Ended<E>> {
		let index = self
			.entries
			.iter()
			.position(|ended| sections.is_none_or(|sections| sections.contains(&ended.key.0)))?;
		Some(self.take(index))
	}

	/// Take the oldest rendition past the count, or one past the age: finished that long ago, or that
	/// far behind the media at `edge`.
	pub fn expired(&mut self, edge: Option<Duration>) -> Option<Ended<E>> {
		if self.entries.len() > MAX_RETAINED {
			return Some(self.take(0));
		}
		let max_age = self.max_age?;
		let now = kio::clock::now();
		let index = self.entries.iter().position(|ended| {
			now.saturating_duration_since(ended.at) >= max_age
				|| edge
					.zip(ended.end)
					.is_some_and(|(edge, end)| edge.checked_sub(end).is_some_and(|age| age >= max_age))
		})?;
		Some(self.take(index))
	}

	fn take(&mut self, index: usize) -> Ended<E> {
		let ended = self.entries.remove(index);
		self.counted();
		ended
	}

	fn counted(&self) {
		self.count.store(self.entries.len(), Ordering::Release);
	}
}

//! Bounded row admission for registry paths.
//!
//! Paths are isolated into admitted leading-segment buckets. A bucket has its own
//! cardinality budget, while the registry also enforces one global row budget.

use std::collections::{HashMap, HashSet};

use crate::{Path, util::shrink};

#[derive(Default)]
pub(super) struct Rows {
	/// Every path with a row at or beneath it, by prefix.
	prefixes: HashMap<Path, Beneath>,
	paths: HashSet<Path>,
	/// Number of traffic and session owners holding each admitted row.
	owners: HashMap<Path, usize>,
	/// Live row references by admitted bucket. The empty bucket is built in.
	buckets: HashMap<Path, usize>,
	/// Number of rows currently allocated.
	rows: usize,
	/// Number of new paths that could not be admitted into their preferred bucket.
	overflow: u64,
	/// Ensures the overflow warning is emitted once per registry.
	overflow_warned: bool,
}

#[derive(Default)]
struct Beneath {
	rows: usize,
	children: usize,
}

impl Rows {
	pub fn overflow(&self) -> u64 {
		self.overflow
	}

	fn bump_overflow(&mut self) {
		self.overflow = self.overflow.saturating_add(1);
		if !self.overflow_warned {
			self.overflow_warned = true;
			tracing::warn!("stats row admission limit reached, rolling new rows into an admitted prefix");
		}
	}

	fn active_buckets(&self) -> usize {
		self.buckets
			.len()
			.saturating_sub(usize::from(self.buckets.contains_key(&Path::empty())))
	}

	pub fn bucket_key(path: &Path, bucket_depth: usize) -> Path {
		if bucket_depth == 0 {
			Path::empty()
		} else {
			path.head(bucket_depth.min(path.parts().count()))
				.unwrap_or_else(Path::empty)
		}
	}

	pub fn contains(&self, path: &Path) -> bool {
		// The empty path is the built-in overflow bucket. It never needs a row
		// allocation, so it remains available after every bounded admission.
		path.is_empty() || self.paths.contains(path)
	}

	fn existing_or_root(&self, bucket: &Path) -> Path {
		if self.contains(bucket) {
			bucket.clone()
		} else {
			Path::empty()
		}
	}

	/// Select a row for a new path. Existing rows are handled by the caller before
	/// admission, so this method is the sole allocator for both traffic and labels.
	pub fn place(&mut self, path: &Path, max: usize, bucket_depth: usize, max_buckets: usize, max_rows: usize) -> Path {
		// A row admitted by another traffic tier or session label needs no new
		// budget, even when the global cap is full.
		if self.contains(path) {
			return path.clone();
		}
		let preferred = Self::bucket_key(path, bucket_depth);
		let existing = self.buckets.contains_key(&preferred);
		let overflowed_bucket = !preferred.is_empty() && !existing && self.active_buckets() >= max_buckets;
		let bucket = if preferred.is_empty() || existing {
			preferred.clone()
		} else if self.active_buckets() < max_buckets {
			preferred
		} else {
			self.bump_overflow();
			Path::empty()
		};
		if overflowed_bucket {
			return self.existing_or_root(&bucket);
		}
		let depth = path.parts().count();
		let floor = bucket.parts().count().min(depth);
		let head = |depth| path.head(depth).expect("no deeper than the path");
		let per_bucket = max.saturating_mul(Path::MAX_PARTS + 1 - bucket_depth.min(Path::MAX_PARTS + 1));
		if self.rows >= max_rows {
			self.bump_overflow();
			return self.existing_or_root(&bucket);
		}
		let bucket_rows = self.buckets.get(&bucket).copied().unwrap_or(0);
		// Keep one slot available for the bucket's own rollup row. This keeps a
		// saturated bucket isolated instead of spilling its next path to root.
		let needs_rollup = path != &bucket && !self.contains(&bucket);
		if per_bucket == 0 || bucket_rows >= per_bucket || (needs_rollup && bucket_rows + 1 >= per_bucket) {
			self.bump_overflow();
			return if per_bucket == 0 { Path::empty() } else { bucket };
		}
		let mut prefix = bucket.clone();
		for depth in floor..depth {
			let child = head(depth + 1);
			if !self.prefixes.contains_key(&child)
				&& self.prefixes.get(&prefix).map_or(0, |beneath| beneath.children) >= max
			{
				self.bump_overflow();
				return if self.rows < max_rows {
					prefix
				} else {
					self.existing_or_root(&prefix)
				};
			}
			prefix = child;
		}
		prefix
	}

	pub fn insert(&mut self, path: &Path, bucket_depth: usize) {
		if path.is_empty() {
			return;
		}
		if let Some(owners) = self.owners.get_mut(path) {
			*owners = owners.saturating_add(1);
			return;
		}
		if !self.paths.insert(path.clone()) {
			unreachable!("row owner map and path set diverged");
		}
		self.owners.insert(path.clone(), 1);
		self.rows += 1;
		let bucket = Self::bucket_key(path, bucket_depth);
		*self.buckets.entry(bucket).or_default() += 1;
		let mut fresh = false;
		for depth in (0..=path.parts().count()).rev() {
			let beneath = self
				.prefixes
				.entry(path.head(depth).expect("no deeper than path"))
				.or_default();
			beneath.children += usize::from(std::mem::replace(&mut fresh, beneath.rows == 0));
			beneath.rows += 1;
		}
	}

	pub fn remove(&mut self, path: &Path, bucket_depth: usize) {
		if path.is_empty() {
			return;
		}
		let Some(owners) = self.owners.get_mut(path) else {
			return;
		};
		if *owners > 1 {
			*owners -= 1;
			return;
		}
		self.owners.remove(path);
		if !self.paths.remove(path) {
			unreachable!("row owner map and path set diverged");
		}
		self.rows = self.rows.saturating_sub(1);
		let bucket = Self::bucket_key(path, bucket_depth);
		if let Some(count) = self.buckets.get_mut(&bucket) {
			*count = count.saturating_sub(1);
			if *count == 0 && !bucket.is_empty() {
				self.buckets.remove(&bucket);
			}
		}
		let mut gone = false;
		for depth in (0..=path.parts().count()).rev() {
			let prefix = path.head(depth).expect("no deeper than path");
			let beneath = self.prefixes.get_mut(&prefix).expect("a row was counted here");
			beneath.children = beneath.children.saturating_sub(usize::from(gone));
			beneath.rows = beneath.rows.saturating_sub(1);
			gone = beneath.rows == 0;
			if gone {
				self.prefixes.remove(&prefix);
			}
		}
		shrink(&mut self.prefixes);
	}

	#[cfg(test)]
	pub fn len(&self) -> usize {
		self.rows
	}

	#[cfg(test)]
	pub fn bucket_count(&self) -> usize {
		self.active_buckets()
	}
}

#[cfg(test)]
mod test;

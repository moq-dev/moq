//! Which row of a full [`Registry`](super::Registry) counts a path, so that what peers name never
//! grows it without bound.
//!
//! A path is counted on a row of its own until a prefix above it is full, then on that prefix's
//! row. A prefix is never rolled up past a [`Level`](super::Level) held at or above the path, so
//! the rows at and beneath a level always add up to everything counted there while it is held.

use std::collections::HashMap;

use crate::{Path, util::shrink};

/// The prefixes in use, by how much is beneath each.
#[derive(Default)]
pub(super) struct Rows {
	/// Every path with a row at or beneath it.
	prefixes: HashMap<Path, Beneath>,
	/// How many [`Level`](super::Level)s are held at each path.
	levels: HashMap<Path, usize>,
}

#[derive(Default)]
struct Beneath {
	/// Rows at or beneath the prefix.
	rows: usize,
	/// Distinct next segments any of those rows has.
	children: usize,
}

impl Rows {
	/// The path whose row counts `path`, which has none of its own, with at most `max` children
	/// beneath any prefix. Everything beneath one level, or outside every level, is held to a
	/// total as well, since children multiply with depth.
	pub fn place(&self, path: &Path, max: usize) -> Path {
		let depth = path.parts().count();
		let head = |depth| path.head(depth).expect("no deeper than the path");
		let floor = match self.levels.is_empty() {
			true => 0,
			false => (0..=depth)
				.rev()
				.find(|depth| self.levels.contains_key(&head(*depth)))
				.unwrap_or(0),
		};
		let level = head(floor);
		let total = max.saturating_mul(Path::MAX_PARTS + 1);
		if self.prefixes.get(&level).map_or(0, |beneath| beneath.rows) >= total {
			return level;
		}
		let mut prefix = level;
		for depth in floor..depth {
			let child = head(depth + 1);
			if !self.prefixes.contains_key(&child)
				&& self.prefixes.get(&prefix).map_or(0, |beneath| beneath.children) >= max
			{
				return prefix;
			}
			prefix = child;
		}
		prefix
	}

	/// A row was created at `path`.
	pub fn insert(&mut self, path: &Path) {
		let mut fresh = false;
		for depth in (0..=path.parts().count()).rev() {
			let beneath = (self.prefixes)
				.entry(path.head(depth).expect("no deeper than the path"))
				.or_default();
			beneath.children += usize::from(std::mem::replace(&mut fresh, beneath.rows == 0));
			beneath.rows += 1;
		}
	}

	/// The row at `path` was dropped.
	pub fn remove(&mut self, path: &Path) {
		let mut gone = false;
		for depth in (0..=path.parts().count()).rev() {
			let prefix = path.head(depth).expect("no deeper than the path");
			let beneath = self.prefixes.get_mut(&prefix).expect("a row was counted here");
			beneath.children -= usize::from(gone);
			beneath.rows -= 1;
			gone = beneath.rows == 0;
			if gone {
				self.prefixes.remove(&prefix);
			}
		}
		shrink(&mut self.prefixes);
	}

	pub fn hold(&mut self, level: &Path) {
		*self.levels.entry(level.clone()).or_default() += 1;
	}

	pub fn release(&mut self, level: &Path) {
		let held = self.levels.get_mut(level).expect("a held level is counted");
		*held -= 1;
		if *held == 0 {
			self.levels.remove(level);
			shrink(&mut self.levels);
		}
	}

	pub fn levels(&self) -> impl Iterator<Item = &Path> {
		self.levels.keys()
	}
}

#[cfg(test)]
mod test;

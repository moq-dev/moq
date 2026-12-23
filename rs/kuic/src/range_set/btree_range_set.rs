use std::{collections::BTreeMap, ops::Range};

/// Sorted, disjoint, non-adjacent runs. A second run promotes the set until it drains.
#[derive(Debug, Default, Clone)]
#[cfg_attr(test, derive(PartialEq, Eq, Hash))]
pub(crate) enum RangeSet {
	#[default]
	Empty,
	One(Range<u64>),
	Tree(BTreeMap<u64, u64>),
}

impl RangeSet {
	pub(crate) fn contains(&self, x: u64) -> bool {
		self.pred(x).is_some_and(|r| r.end > x)
	}

	/// Whether the set holds any heap
	#[inline]
	pub(crate) fn is_split(&self) -> bool {
		matches!(self, Self::Tree(_))
	}

	/// At least the bytes the set holds on the heap, within a small factor.
	///
	/// A B-tree node holds up to 11 runs in 192 bytes, plus 96 for its children, and every node
	/// but the root at least 5.
	pub(crate) fn heap(&self) -> usize {
		match self {
			Self::Empty | Self::One(_) => 0,
			Self::Tree(tree) => 192 + 48 * tree.len(),
		}
	}

	/// Last run starting at or before x.
	fn pred(&self, x: u64) -> Option<Range<u64>> {
		match self {
			Self::One(r) if r.start <= x => Some(r.clone()),
			Self::Tree(tree) => tree.range(..=x).next_back().map(|(&start, &end)| start..end),
			_ => None,
		}
	}

	/// First run starting at or after x.
	fn next(&self, x: u64) -> Option<Range<u64>> {
		match self {
			Self::One(r) if r.start >= x => Some(r.clone()),
			Self::Tree(tree) => tree.range(x..).next().map(|(&start, &end)| start..end),
			_ => None,
		}
	}

	/// Store an already disjoint run.
	fn put(&mut self, x: Range<u64>) {
		match self {
			Self::Empty => *self = Self::One(x),
			Self::One(r) => *self = Self::Tree(BTreeMap::from([(r.start, r.end), (x.start, x.end)])),
			Self::Tree(tree) => {
				tree.insert(x.start, x.end);
			}
		}
	}

	fn erase(&mut self, start: u64) {
		match self {
			Self::Tree(tree) => {
				tree.remove(&start);
			}
			Self::One(_) => *self = Self::Empty,
			Self::Empty => unreachable!(),
		}
	}

	/// A partial retransmit pops a run and reinserts its tail. Keep the leaf
	/// across two-to-one transitions so that packet needs no new allocation.
	fn compact(&mut self) {
		if let Self::Tree(tree) = self
			&& tree.is_empty()
		{
			*self = Self::Empty;
		}
	}

	pub(crate) fn insert(&mut self, mut x: Range<u64>) -> bool {
		if x.is_empty() {
			return false;
		}
		if let Some(r) = self.pred(x.start) {
			if r.end >= x.end {
				return false;
			}
			if r.end >= x.start {
				self.erase(r.start);
				x.start = r.start;
			}
		}
		while let Some(r) = self.next(x.start) {
			if r.start > x.end {
				break;
			}
			self.erase(r.start);
			x.end = x.end.max(r.end);
		}
		self.put(x);
		true
	}

	pub(crate) fn remove(&mut self, x: Range<u64>) -> bool {
		if x.is_empty() {
			return false;
		}
		let mut changed = false;
		let mut run = self
			.pred(x.start)
			.filter(|r| r.end > x.start)
			.or_else(|| self.next(x.start));
		while let Some(r) = run {
			if r.start >= x.end {
				break;
			}
			changed = true;
			self.erase(r.start);
			if r.start < x.start {
				self.put(r.start..x.start);
			}
			if r.end > x.end {
				self.put(x.end..r.end);
			}
			if r.end >= x.end {
				break;
			}
			run = self.next(x.start);
		}
		self.compact();
		changed
	}

	pub(crate) fn is_empty(&self) -> bool {
		matches!(self, Self::Empty)
	}

	pub(crate) fn min(&self) -> Option<u64> {
		match self {
			Self::Empty => None,
			Self::One(r) => Some(r.start),
			Self::Tree(tree) => tree.first_key_value().map(|(&start, _)| start),
		}
	}

	pub(crate) fn pop_min(&mut self) -> Option<Range<u64>> {
		match self {
			Self::Empty => None,
			Self::One(r) => {
				let result = r.clone();
				*self = Self::Empty;
				Some(result)
			}
			Self::Tree(tree) => {
				let (start, end) = tree.pop_first()?;
				self.compact();
				Some(start..end)
			}
		}
	}

	/// Visit overlapping runs in order, seeking past those wholly before x.
	pub(crate) fn overlapping(&self, x: Range<u64>) -> impl DoubleEndedIterator<Item = Range<u64>> + '_ {
		let mut one = None;
		let mut many = std::collections::btree_map::Range::default();
		if !x.is_empty() {
			match self {
				Self::Empty => {}
				Self::One(r) => one = (r.start < x.end && r.end > x.start).then(|| r.clone()),
				Self::Tree(tree) => {
					let first = self
						.pred(x.start)
						.filter(|r| r.end > x.start)
						.map_or(x.start, |r| r.start);
					many = tree.range(first..x.end);
				}
			}
		}
		one.into_iter().chain(many.map(|(&start, &end)| start..end))
	}
}

#[cfg(test)]
impl RangeSet {
	pub(super) fn new() -> Self {
		Self::default()
	}

	pub(super) fn max(&self) -> Option<u64> {
		self.overlapping(0..u64::MAX).next_back().map(|r| r.end - 1)
	}

	pub(super) fn len(&self) -> usize {
		match self {
			Self::Empty => 0,
			Self::One(_) => 1,
			Self::Tree(tree) => tree.len(),
		}
	}

	pub(super) fn elts(&self) -> impl Iterator<Item = u64> + '_ {
		self.overlapping(0..u64::MAX).flatten()
	}
}

use std::collections::{BTreeMap, VecDeque, vec_deque};
use std::ops::{Bound, RangeBounds};

/// Slots per chunk, one bit each in [`Chunk::mask`].
pub(super) const CHUNK: usize = 64;

/// Slots a chunk allocates until a packet number passes them, so an idle connection's few
/// packets in flight, such as a keep-alive's, hold a fraction of a full chunk.
const FIRST: usize = 4;

/// Slots allocated per entry held, past which the chunks count as sparse.
///
/// Packet numbers fill the chunks, so sparse ones hold at most one entry for every four numbers
/// inserted since the last compaction: moving those costs each insert a fraction of a move.
const SPARSE: usize = 4;

/// Slots the chunks may allocate however few entries they hold, so a small history is never sparse.
const SPARE: usize = 2 * CHUNK;

/// Entries keyed by increasing packet numbers, in chunks of [`CHUNK`] consecutive slots.
///
/// A port of [quinn-rs/quinn#2942](https://github.com/quinn-rs/quinn/pull/2942). Lookups near
/// either end are O(1), the rest O(log chunks). An emptied chunk is freed wherever it sits, so an
/// entry outliving its neighbors holds at most one chunk, rather than every slot after it as one
/// ring of packet numbers would. A chunk allocates [`FIRST`] slots, and all [`CHUNK`] only once
/// its packet numbers pass them.
///
/// Storage follows the entries: whenever another chunk starts, chunks that hold more than
/// [`SPARSE`] slots per entry past [`SPARE`] give their entries to a sorted map and are freed. Only
/// starting a chunk allocates, so nothing is checked per insert or removal.
pub(super) struct Slots<T> {
	/// Entries that outlived their neighbors, all numbered below the chunks
	sparse: BTreeMap<u64, T>,
	chunks: VecDeque<Chunk<T>>,
	/// Entries the chunks hold
	held: usize,
	/// Slots the chunks allocated
	allocated: usize,
}

struct Chunk<T> {
	/// The packet number of slot 0.
	offset: u64,
	/// [`FIRST`] or [`CHUNK`] slots.
	slots: Box<[Option<T>]>,
	/// Bit `i` is set when slot `i` holds an entry; never zero.
	mask: u64,
}

impl<T> Chunk<T> {
	fn slot(&self, pn: u64) -> Option<usize> {
		let slot = usize::try_from(pn.checked_sub(self.offset)?).ok()?;
		(slot < CHUNK).then_some(slot)
	}
}

impl<T> Default for Slots<T> {
	fn default() -> Self {
		Self {
			sparse: BTreeMap::new(),
			chunks: VecDeque::new(),
			held: 0,
			allocated: 0,
		}
	}
}

impl<T> Slots<T> {
	/// Insert `value` at `pn`, which must exceed every packet number inserted before.
	pub(super) fn insert(&mut self, pn: u64, value: T) {
		debug_assert!(self.last().is_none_or(|last| pn > last), "insertions must increase");
		self.held += 1;
		if let Some(chunk) = self.chunks.back_mut()
			&& let Some(slot) = chunk.slot(pn)
		{
			if slot >= chunk.slots.len() {
				let mut slots = std::mem::take(&mut chunk.slots).into_vec();
				self.allocated += CHUNK - slots.len();
				slots.reserve_exact(CHUNK - slots.len());
				slots.resize_with(CHUNK, || None);
				chunk.slots = slots.into_boxed_slice();
			}
			chunk.slots[slot] = Some(value);
			chunk.mask |= 1 << slot;
			return;
		}
		if self.allocated > SPARSE * self.held + SPARE {
			self.compact();
		}
		let mut slots: Box<[Option<T>]> = std::iter::repeat_with(|| None).take(FIRST).collect();
		slots[0] = Some(value);
		self.chunks.push_back(Chunk {
			offset: pn,
			slots,
			mask: 1,
		});
		self.allocated += FIRST;
	}

	/// Move every entry out of the chunks, as another starts, and free them.
	#[cold]
	#[inline(never)]
	fn compact(&mut self) {
		for chunk in self.chunks.drain(..) {
			let entries = (chunk.offset..).zip(chunk.slots.into_vec());
			self.sparse.extend(entries.filter_map(|(pn, value)| Some((pn, value?))));
		}
		// The entry being inserted
		self.held = 1;
		self.allocated = 0;
	}

	/// The highest packet number present.
	pub(super) fn last(&self) -> Option<u64> {
		let Some(chunk) = self.chunks.back() else {
			return self.sparse.last_key_value().map(|(&pn, _)| pn);
		};
		Some(chunk.offset + u64::from(63 - chunk.mask.leading_zeros()))
	}

	/// Whether the sorted map holds entries, for [`remove_sparse`](Self::remove_sparse) to try before
	/// [`remove_dense`](Self::remove_dense).
	#[inline(always)]
	pub(super) fn is_sparse(&self) -> bool {
		!self.sparse.is_empty()
	}

	pub(super) fn get(&self, pn: u64) -> Option<&T> {
		if self.is_sparse()
			&& let Some(value) = self.sparse.get(&pn)
		{
			return Some(value);
		}
		let chunk = &self.chunks[self.chunk(pn)?];
		chunk.slots.get(chunk.slot(pn)?)?.as_ref()
	}

	/// Remove and return the entry for `pn`, if the sorted map holds it.
	pub(super) fn remove_sparse(&mut self, pn: u64) -> Option<T> {
		self.sparse.remove(&pn)
	}

	/// Remove and return the entry for `pn`, if a chunk holds it.
	pub(super) fn remove_dense(&mut self, pn: u64) -> Option<T> {
		let index = self.chunk(pn)?;
		let chunk = &mut self.chunks[index];
		let slot = chunk.slot(pn)?;
		let value = chunk.slots.get_mut(slot)?.take()?;
		chunk.mask &= !(1 << slot);
		self.held -= 1;
		if chunk.mask == 0 {
			self.allocated -= chunk.slots.len();
			self.chunks.remove(index);
		}
		Some(value)
	}

	/// Present entries in `range`, in increasing packet-number order.
	pub(super) fn range(&self, range: impl RangeBounds<u64>) -> Range<'_, T> {
		let low = match range.start_bound() {
			Bound::Included(&pn) => pn,
			Bound::Excluded(&pn) => pn.saturating_add(1),
			Bound::Unbounded => 0,
		};
		let high = match range.end_bound() {
			Bound::Included(&pn) => pn.saturating_add(1),
			Bound::Excluded(&pn) => pn,
			Bound::Unbounded => u64::MAX,
		};
		let start = match self.chunks.front() {
			Some(chunk) if low < chunk.offset + CHUNK as u64 => 0,
			_ => self
				.chunks
				.partition_point(|chunk| chunk.offset <= low)
				.saturating_sub(1),
		};
		Range {
			low,
			high,
			offset: 0,
			mask: 0,
			slots: &[],
			sparse: self.is_sparse().then_some(&self.sparse),
			chunks: self.chunks.range(start..),
		}
	}

	/// Mutably iterate present entries numbered `low` or above, in increasing packet-number order.
	pub(super) fn values_mut(&mut self, low: u64) -> impl Iterator<Item = &mut T> + '_ {
		let start = self
			.chunks
			.partition_point(|chunk| chunk.offset + (CHUNK as u64) <= low);
		let chunks = self.chunks.range_mut(start..).flat_map(move |chunk| {
			let from = low.saturating_sub(chunk.offset) as usize;
			chunk.slots.iter_mut().skip(from).filter_map(Option::as_mut)
		});
		self.sparse.range_mut(low..).map(|(_, value)| value).chain(chunks)
	}

	/// Consume the slots, yielding present entries in increasing packet-number order.
	pub(super) fn into_values(self) -> impl Iterator<Item = T> {
		let chunks = self
			.chunks
			.into_iter()
			.flat_map(|chunk| chunk.slots.into_vec().into_iter().flatten());
		self.sparse.into_values().chain(chunks)
	}

	/// Slots allocated, present or not, and entries in the sorted map.
	#[cfg(test)]
	pub(super) fn slots(&self) -> usize {
		let allocated: usize = self.chunks.iter().map(|chunk| chunk.slots.len()).sum();
		assert_eq!(self.allocated, allocated);
		let held: u32 = self.chunks.iter().map(|chunk| chunk.mask.count_ones()).sum();
		assert_eq!(self.held, held as usize);
		allocated + self.sparse.len()
	}

	/// The index of the only chunk that may hold `pn`, checking the newest and oldest first.
	fn chunk(&self, pn: u64) -> Option<usize> {
		let last = self.chunks.len().checked_sub(1)?;
		if pn >= self.chunks[last].offset {
			return Some(last);
		}
		if pn < self.chunks[0].offset + CHUNK as u64 {
			return Some(0);
		}
		Some(self.chunks.partition_point(|chunk| chunk.offset <= pn) - 1)
	}
}

/// [`Slots::range`]: the sorted map's entries, then each chunk's by its mask.
///
/// Written out rather than chained, as an ACK walks thousands of entries: the map and the bounds
/// are read once per chunk, and each entry costs only the mask.
pub(super) struct Range<'a, T> {
	low: u64,
	high: u64,
	/// The packet number of the current chunk's slot 0
	offset: u64,
	/// The current chunk's occupied slots within the bounds, not yet visited
	mask: u64,
	slots: &'a [Option<T>],
	/// The sorted map, until its entries from `low` on run out
	sparse: Option<&'a BTreeMap<u64, T>>,
	/// The chunks after the current one
	chunks: vec_deque::Iter<'a, Chunk<T>>,
}

impl<'a, T> Iterator for Range<'a, T> {
	type Item = (u64, &'a T);

	#[inline]
	fn next(&mut self) -> Option<Self::Item> {
		while self.mask == 0 {
			if let Some(sparse) = self.sparse {
				if let Some((pn, value)) = first_from(sparse, self.low).filter(|&(pn, _)| pn < self.high) {
					self.low = pn + 1;
					return Some((pn, value));
				}
				self.sparse = None;
			}
			let chunk = self.chunks.next().filter(|chunk| chunk.offset < self.high)?;
			let below = u32::try_from(self.low.saturating_sub(chunk.offset)).unwrap_or(u32::MAX);
			let above = u32::try_from(self.high.saturating_sub(chunk.offset)).unwrap_or(u32::MAX);
			let from = u64::MAX.checked_shl(below).unwrap_or(0);
			let to = !u64::MAX.checked_shl(above).unwrap_or(0);
			self.offset = chunk.offset;
			self.mask = chunk.mask & from & to;
			self.slots = &chunk.slots;
		}
		let slot = self.mask.trailing_zeros() as usize;
		self.mask &= self.mask - 1;
		Some((self.offset + slot as u64, self.slots[slot].as_ref()?))
	}
}

/// The first entry of `map` numbered `low` or above.
///
/// Out of line, and searched for anew per entry, so that a walk of chunks alone carries no state of
/// the map's.
#[cold]
#[inline(never)]
fn first_from<T>(map: &BTreeMap<u64, T>, low: u64) -> Option<(u64, &T)> {
	map.range(low..).next().map(|(&pn, value)| (pn, value))
}

#[cfg(test)]
mod test;

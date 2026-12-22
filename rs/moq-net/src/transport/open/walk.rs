//! The line's choice of streams to reset, spelled out by walking every waiting open and every
//! open stream: the rule [`Line::victim`] has to agree with.

use super::*;

/// The opens waiting for credit, the first `resets` of them owed it.
#[derive(Clone, Debug, Default)]
pub(super) struct Walk {
	pub(super) waiting: BTreeSet<Key>,
	pub(super) resets: usize,
}

impl Walk {
	/// Give up a place in line, by opening a stream if `opened`.
	pub(super) fn leave(&mut self, key: Option<Key>, opened: bool) {
		if opened {
			self.resets = self.resets.saturating_sub(1);
		}
		if let Some(key) = key {
			assert!(self.waiting.remove(&key));
			self.resets = self.resets.min(self.waiting.len());
		}
	}

	/// Reset the lowest stream each open not yet owed credit preempts, passing over any that
	/// `ended`. Returns each open that reset one, and the stream.
	pub(super) fn make_room(&mut self, open: &BTreeSet<Stream>, ended: impl Fn(u64) -> bool) -> Vec<(Key, Stream)> {
		let mut open = open.clone();
		let mut resets = Vec::new();
		let mut waiting = self.waiting.iter().skip(self.resets).peekable();
		while let Some((key, stream)) = Self::next(&mut waiting, &open) {
			open.remove(&stream);
			if !ended(stream.1) {
				resets.push((key, stream));
				waiting.next();
			}
		}
		self.resets += resets.len();
		resets
	}

	fn next<'a>(
		waiting: &mut std::iter::Peekable<impl Iterator<Item = &'a Key>>,
		open: &BTreeSet<Stream>,
	) -> Option<(Key, Stream)> {
		let lowest = *open.first()?;
		while let Some(&&key) = waiting.peek() {
			let rank = key.rank.0;
			if rank.preempts(lowest.0) {
				return Some((key, lowest));
			}
			// No lower priority remains. A tied group's turn cannot make it a victim,
			// but the opening group's own oldest stream may still qualify.
			if let Rank::Grouped { group, turn, .. } = rank {
				let first = Rank::Grouped {
					group,
					turn,
					stream: i64::MIN,
				};
				if let Some(&oldest) = open.range((first, 0)..).next()
					&& rank.preempts(oldest.0)
				{
					return Some((key, oldest));
				}
			}
			waiting.next();
		}
		None
	}
}

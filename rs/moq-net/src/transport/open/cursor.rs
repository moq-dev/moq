//! One subscription's credit cursor. Its owner supplies current ranks, keeps the group
//! payloads and returns a displaced group unread. The ranked read must pick the best
//! before applying the threshold, or a low-ranked cache hit can hide a better one.

use crate::track;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) enum Cursor {
	#[default]
	Open,
	/// A rank change gives the cache one pass before the waiting open may take credit.
	Rerank,
}

/// Which groups a run's cursor may hand out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Admit {
	/// The waiting group can make room. Leave the backlog cached.
	None,
	/// Use the subscription's normal group order.
	All,
	/// Refill by rank after a give-back or when policies differ between ranges.
	Best,
	/// Take the best cached group only if the track ranks it above the stuck open's, keyed here.
	Above(u64),
}

impl Cursor {
	pub(crate) fn rerank(&mut self) {
		*self = Self::Rerank;
	}

	pub(crate) fn can_open(self) -> bool {
		self == Self::Open
	}

	/// `waiting` is the stuck open's key and, as each of `held`, where its stream ranks.
	pub(crate) fn admit(
		self,
		waiting: Option<(u64, track::Rank)>,
		mut held: impl Iterator<Item = track::Rank>,
		ranked: bool,
	) -> Admit {
		match waiting {
			None if ranked => Admit::Best,
			None => Admit::All,
			// With no streams of our own, a better group may still preempt another subscription.
			Some((key, rank)) if held.all(|other| other > rank) => Admit::Above(key),
			Some(_) => Admit::None,
		}
	}

	/// A completed pass after a rank change must immediately retry the open.
	pub(crate) fn take_rerank(&mut self) -> bool {
		std::mem::take(self) == Self::Rerank
	}

	/// On taking a group, give back the old one before installing its replacement.
	pub(crate) fn take<T>(&mut self, waiting: &mut Option<T>) -> Option<T> {
		self.take_rerank();
		waiting.take()
	}
}

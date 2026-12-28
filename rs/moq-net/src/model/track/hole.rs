use std::time::Duration;

use crate::StreamError;

/// Why a group key will not be delivered: never an arbitrary error code, so a track holds
/// at most these three kinds per run, whatever its publisher or a peer says.
///
/// lite-07 names a skip with `SUBSCRIBE_SKIP`, staleness under a finite `Max Age` with
/// `SUBSCRIBE_OLD`, and anything else with `SUBSCRIBE_DROP`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Hole {
	/// Never produced, as the publisher declared (see `group::Producer::skip`): final, and it
	/// ends no reader. Never inferred from a gap, since groups may be created out of order.
	Skip,
	/// Not delivered, and not known to exist: the origin has no copy (see
	/// `Requests::drop_groups`), or a reader gave it up. Unlike a skip it is not final: the
	/// group may still be created.
	Drop,
	/// Superseded by newer groups.
	Old {
		/// The budget the verdict was judged under: only a widening past it reverses it.
		/// `None` for a group a reader found superseded with no budget of its own, which a
		/// publisher names under the narrowest budget its live ranges ask.
		max_age: Option<Duration>,
		/// The exclusive group end the upstream subscription judged the verdict within,
		/// `None` when it followed the live edge or its end is not known to be the one it judged
		/// under. A reader capped at the same end reads the groups the verdict rests on.
		cap: Option<u64>,
	},
}

impl Hole {
	/// A group judged stale under `budget`.
	pub fn stale(budget: Duration) -> Self {
		Self::Old {
			max_age: Some(budget),
			cap: None,
		}
	}

	/// A group superseded with no budget of its own judging it, such as one that landed below
	/// where a reader already read.
	pub fn superseded() -> Self {
		Self::Old {
			max_age: None,
			cap: None,
		}
	}

	/// This verdict, judged within the exclusive group end `cap`.
	pub fn capped(mut self, cap: Option<u64>) -> Self {
		if let Self::Old { cap: judged, .. } = &mut self {
			*judged = cap;
		}
		self
	}

	/// This verdict, named by `budget` instead; anything but a judged staleness verdict stays as is.
	pub fn named(mut self, budget: Duration) -> Self {
		if let Self::Old {
			max_age: Some(judged), ..
		} = &mut self
		{
			*judged = budget;
		}
		self
	}

	/// A run a reader's misses gave up: stale under `stale` when that is the verdict,
	/// otherwise simply dropped. Never a skip, which only the publisher declares.
	pub fn missed(stale: Option<Duration>) -> Self {
		match stale {
			Some(budget) => Self::stale(budget),
			None => Self::Drop,
		}
	}

	/// The stream error a reader waiting on the key ends with.
	pub fn error(&self) -> StreamError {
		match self {
			Self::Skip => StreamError::Skip,
			Self::Drop => StreamError::NotFound,
			Self::Old { .. } => StreamError::Old,
		}
	}

	/// The budget a staleness verdict was judged under, if this is one.
	pub fn stale_budget(&self) -> Option<Duration> {
		match self {
			Self::Old { max_age, .. } => *max_age,
			Self::Skip | Self::Drop => None,
		}
	}

	/// The exclusive group end a staleness verdict was judged within, if it is one with a cap.
	pub fn stale_cap(&self) -> Option<u64> {
		match self {
			Self::Old {
				max_age: Some(_), cap, ..
			} => *cap,
			_ => None,
		}
	}
}

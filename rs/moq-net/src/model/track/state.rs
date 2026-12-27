use super::consumer::Debt;
use super::*;
use crate::util::WindowSet;

mod drops;
mod expiry;
mod groups;
mod lifecycle;
mod readers;
mod shedding;

/// How a new group enters the track's cache.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Placement {
	Append,
	Publish,
	Backfill,
}

/// Who gave a local track's verdict, which decides its freshness and what trimming spares.
#[derive(Clone, Copy)]
pub(super) enum Source<'a> {
	Publisher,
	/// A history handler's answer to the fill spanning these keys, whose other answers
	/// trimming spares until its readers take them.
	Answer(&'a ops::Range<u64>),
	/// The span of a finished group evicted after arriving at this time.
	Eviction(crate::clock::Instant),
}

impl<B> State<B> {
	/// Whether a Producer was minted, committed or not.
	pub(super) fn minted(&self) -> bool {
		matches!(self.publication, Publication::Staged | Publication::Published)
	}

	/// A dynamic handler took the request.
	pub(super) fn claim(&mut self) {
		self.publication = Publication::Claimed;
	}

	/// Mint the Producer, holding waiting subscribers until [`Self::commit`].
	pub(super) fn stage(&mut self, info: Info) {
		self.publication = Publication::Staged;
		self.install(Some(info));
	}

	/// Resolve waiting subscribers with what the minted Producer wrote.
	pub(super) fn commit(&mut self) {
		debug_assert_eq!(self.publication, Publication::Staged, "only a staged track commits");
		self.publication = Publication::Published;
	}

	/// Mint the Producer and resolve waiting subscribers at once.
	pub(super) fn publish(&mut self, info: Info) {
		self.publication = Publication::Published;
		self.install(Some(info));
	}

	pub(super) fn poll_info(&self) -> Poll<Result<Info>> {
		if let Some(info) = self.info.as_ref().filter(|_| self.publication != Publication::Staged) {
			Poll::Ready(Ok(info.clone()))
		} else if let Some(err) = self.outcome.aborted() {
			// Aborted before anyone served it, so the info can never arrive: fail the
			// waiting subscribes instead of parking them on a track nobody will fill.
			Poll::Ready(Err(err.clone()))
		} else {
			Poll::Pending
		}
	}
}

impl<B> State<B> {
	/// The local freshness bound, or `None` when unknown or unlimited: the publisher's max
	/// age under the local ceiling, how long a reader may wait for a late group, without
	/// changing the publisher's metadata.
	#[expect(deprecated, reason = "Preserve the legacy cache duration ceiling until removal")]
	pub(super) fn max_age_bound(&self) -> Option<Duration> {
		let published = self.info.as_ref()?.max_age;
		match published {
			Some(age) => Some(self.broadcast.cache_duration.map_or(age, |ceiling| age.min(ceiling))),
			None => self.demand_bound(),
		}
	}

	/// What a group judged stale under `budget`, clamped to [`Self::max_age_bound`], is named
	/// by: `budget`, unless the local cache ceiling decided the verdict, which names the ceiling,
	/// since upstream may still hold the group. A verdict the publisher's own max age decided
	/// names `budget`, so a reader wider than that max age settles on it rather than ask again.
	pub(super) fn stale_name(&self, budget: Duration) -> Duration {
		clamp_max_delay(budget, self.stale_naming_bound())
	}

	#[expect(deprecated, reason = "Preserve the legacy cache duration ceiling until removal")]
	pub(super) fn stale_naming_bound(&self) -> Option<Duration> {
		let published = self.info.as_ref()?.max_age;
		self.broadcast
			.cache_duration
			.filter(|&ceiling| published.is_none_or(|age| ceiling < age))
	}

	/// The bound on the aggregate subscription: the local cache ceiling alone, or `None`
	/// when unlimited. It needs no info, so a track asks upstream for the same demand
	/// before and after its info lands, and the publisher enforces its own max age.
	#[expect(deprecated, reason = "Preserve the legacy cache duration ceiling until removal")]
	pub(super) fn demand_bound(&self) -> Option<Duration> {
		self.broadcast.cache_duration
	}
}

impl<B> State<B> {
	/// A fill without publisher metadata needs provisional info for the cache only.
	fn install(&mut self, info: Option<Info>) {
		#[cfg(debug_assertions)]
		if let (Some(check), Some(info)) = (self.reuse.get(), &info) {
			check.info(info);
		}
		let info = info.unwrap_or_else(|| Info::default().with_max_age(None));
		self.cache.set_publisher(info.priority);
		// A replaced max age moves every parked read's budget.
		if self.info.replace(info).is_some() {
			self.cache.record_reset();
			self.cache.wakes().wake_all();
		}
	}
}

impl<B> State<B> {
	/// The declared end's position.
	pub(super) fn declared(&self) -> Option<Position> {
		self.outcome.end().map(|end| end.at)
	}

	/// The first group the end excludes whole: one past the last group that may exist.
	pub(super) fn final_key(&self) -> Option<u64> {
		self.declared().and_then(Position::final_key)
	}

	/// A drop or abort cuts off a read that reaches past its edge, unless the read
	/// starts within the part that settled before the abort. A capped history read
	/// below the edge also ends cleanly.
	pub(super) fn read_end(&self, floor: u64, cap: Option<u64>) -> Result<()> {
		if self.drained(floor) {
			return Ok(());
		}
		match self.outcome.cut() {
			Some((edge, err)) if cap.is_none_or(|cap| cap > edge) => Err(err),
			_ => Ok(()),
		}
	}

	/// Whether the track aborted with everything from `floor` to its declared end settled; see
	/// [`TailState::DrainedFrom`].
	pub(super) fn drained(&self, floor: u64) -> bool {
		matches!(self.outcome.end(), Some(End { tail: TailState::DrainedFrom(start), .. }) if floor >= *start)
	}

	/// [`Self::final_key`], or the edge a drop froze: no group at or past it may exist.
	pub(super) fn limit_key(&self) -> Option<u64> {
		match self.outcome {
			Outcome::Dropped { edge, .. } => Some(edge),
			_ => self.final_key(),
		}
	}
}

/// A drift verdict on one key, and what can still move it: see [`TrackState::poll_drift`].
pub(super) struct Drifting {
	pub(super) drifted: bool,
	/// When the wall clock convicts a fresh verdict: its successor's arrival plus the budget.
	pub(super) wall: Option<crate::clock::Instant>,
	/// The highest key the verdict read, `None` when nothing above it bounds the search, so a
	/// group landing anywhere above can move it.
	pub(super) read: Option<u64>,
	/// The group above whose start bounds the key's reach, `None` with an end of its own or none.
	/// The keys at or past it have another.
	pub(super) reach: Option<u64>,
	pub(super) own_end: bool,
}

#[cfg(all(test, feature = "async"))]
impl Producer {
	/// Why the track gave `key` up, if it did.
	pub(crate) fn refusal(&self, key: u64) -> Option<Error> {
		self.state.read().given_up(key)
	}

	/// Whether repeating `hole` on `groups` costs one comparison.
	pub(crate) fn repeats(&self, groups: ops::Range<u64>, hole: Hole) -> bool {
		self.state.read().repeats(&groups, &hole)
	}

	/// How many copies of `key` still arriving other streams wait on.
	pub(crate) fn waiting_on(&self, key: u64) -> usize {
		(self.state.read().data.copies.holds.get(&key)).map_or(0, Vec::len)
	}
}

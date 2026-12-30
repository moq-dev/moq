use super::*;

/// The oldest group a lite-07 upstream said it holds, answering its live ranges that reach back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Oldest {
	pub group: u64,
	/// The last time those ranges reach, `None` while one follows the live edge. A reader past it
	/// waits for an answer of its own, which names the edge its groups are judged against.
	pub through: Option<u64>,
}

impl Oldest {
	/// Whether the answer covers a live join ending at `end`.
	pub(super) fn covers(self, end: Option<u64>) -> bool {
		covers(self.through, end)
	}
}

/// How far the live ranges a lite-07 upstream answered bring what is published next, so the latest
/// group this copy knows of is the publisher's: one fed bounded history alone stops hearing of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Latest {
	/// The last time those ranges reach, `None` while one never ends.
	pub through: Option<u64>,
}

impl Latest {
	/// Whether it covers a live join ending at `end`.
	pub(super) fn covers(self, end: Option<u64>) -> bool {
		covers(self.through, end)
	}
}

/// The one range a feed asked for, every group of it accounted for, though the track may hold
/// others. Bounds are as its wire asked them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Settled {
	/// The first group, `None` for a range that named none.
	pub start: Option<u64>,
	/// The exclusive end.
	pub end: u64,
	/// The budget it was asked under, which may have left older groups out.
	pub budget: Duration,
	/// Whether the track ended, so no group is produced within it any more.
	pub ended: bool,
}

impl Settled {
	/// Whether a reader of the groups from `floor` up to `end`, within `budget`, reads no other.
	pub(super) fn holds(&self, floor: u64, end: u64, budget: Duration) -> bool {
		// A range naming no start reached back as far as its budget did.
		let start = self.start.or_else(|| (self.budget == Duration::MAX).then_some(0));
		start.is_some_and(|start| floor >= start) && end <= self.end && budget <= self.budget
	}

	/// Whether it accounted for all that a feed asking these would bring, always so for the same
	/// ask.
	pub(super) fn covers(&self, start: Option<u64>, end: u64, budget: Duration) -> bool {
		let from = match (start, self.start) {
			(Some(wanted), Some(start)) => wanted >= start,
			(wanted, start) => wanted == start,
		};
		from && end <= self.end && budget <= self.budget
	}
}

/// Whether ranges reaching `through` take in one ending at `end`, `None` for no end.
fn covers(through: Option<u64>, end: Option<u64>) -> bool {
	through.is_none_or(|through| end.is_some_and(|end| end <= through))
}

/// Upstream feed state, protocol capabilities, and range-start/join resolution tables for a
/// copy populated from a remote or session source.
#[derive(Default)]
pub(super) struct Upstream {
	/// The upstream publisher's Largest Object, retained even on a fetch-only copy, with the
	/// track's largest position once it was reported: anything received past that outdates it.
	pub(super) object_edge: Option<((u64, u64), Position)>,
	/// The immediate upstream speaks moq-transport, even if it sent no Track Properties.
	pub(super) moq_transport: bool,
	/// The narrowest budget any upstream subscription feeding this copy asked, `None` while
	/// none asked a live join: a group whose stream that upstream reset as too old may have
	/// been judged under it, so the verdict stands only for a reader no wider.
	pub(super) judging: Option<Duration>,
	/// The first key the live feed serves, as the publisher declared it (the wire's
	/// SUBSCRIBE_START). Lower groups are not waited for, though one may still arrive late
	/// or be fetched.
	pub(super) start: FeedStart,
	/// Whether this is a copy received from a remote publisher, and what its readers' range
	/// starts resolve against there.
	pub(super) anchors: Anchors,
	/// Whether readers ask no fills below `start`: its publisher resolved it from the
	/// budget, but neither this copy's timestamps nor a fill can judge an older group against
	/// a reader's budget. A widened budget reaches lower groups through the feed's re-offer,
	/// or once the feed's end is known, an unlimited one through a fill: see
	/// [`TrackState::unasked`](super::TrackState::unasked).
	pub(super) fills_from_start: bool,
	/// A pre-lite-07 edge had a non-empty bounded feed. Keep live joins waiting until an open feed
	/// delivers a group newer than the one held when the bounded feed was observed, or until the
	/// copy completes.
	pub(super) bounded_feed_seen: bool,
	/// The newest group held when the bounded feed was observed.
	pub(super) bounded_feed_latest: Option<u64>,
	/// The exclusive end of the bounded feed, retained while its in-flight groups arrive.
	pub(super) bounded_feed_end: Option<u64>,
	/// Whether readers start a time at the group starting there, held or not: the wire's
	/// publisher starts one at the first group at or after it, and a copy holding part of the
	/// track cannot tell which earlier group contains the time.
	pub(super) starts_at_keys: bool,
	/// The oldest group the upstream publisher said it holds, answering a lite-07 copy's live
	/// range that reaches back as far as its max age allows: where a reader's live join starts.
	/// `None` while no live range reaches back, or its answer is still out: a feed of the latest
	/// group alone, or from a group on, says nothing of the ones below it.
	pub(super) oldest: Option<Oldest>,
	/// How far the live ranges a lite-07 copy's upstream answered follow the live edge, `None`
	/// while none does: a live join past it waits for an answer of its own.
	pub(super) latest: Option<Latest>,
	/// The live edge when [`Self::latest`] was last answered, `None` for a track with no group
	/// then: where a live join that waited for that answer starts.
	pub(super) latest_from: Option<u64>,
	/// Whether the copy's wire names every start: a lite-07 publisher tells each with a group,
	/// its GROUP_END, a skip, a drop, or the track's end, so no gap is given up for its age.
	/// Another copy gives up a gap once its grace passes, as nothing else may ever name it.
	pub(super) proven: bool,
	/// How readers learn where the live feed is; see [`Subscriber::knows_edge`].
	pub(super) edge: EdgeSource,
	/// Where the upstream publisher started each of a lite-07 copy's live wire ranges, by the
	/// time it asked from (0 for the oldest group): a copy holding part of the track cannot tell
	/// which group contains a time it holds no group at, so a reader's time start it can't place
	/// asks its upstream with a range of its own (see [`Subscriptions::asks`](demand::Subscriptions::asks)). Replaced whole as
	/// the ranges change, so it holds at most one entry per time asked from.
	pub(super) time_starts: BTreeMap<u64, TimeStart>,
	/// The times asked for an ended copy's final group that its upstream answered: the last
	/// below the end, and the start of each group a later answer reported as the largest.
	pub(super) tail_answered: BTreeSet<u64>,
	/// Counts changes to how a time start is placed other than by groups arriving or drops:
	/// `time_starts`, `anchors`, and `starts_at_keys`. See [`Unplaced::mark`].
	pub(super) placing: u64,
	/// Whether the cache reflects the live feed: readers get nothing from it while it does
	/// not, since how stale it is cannot be told; fetches still do. A track is live from
	/// creation, and only a session's copy goes idle: when its upstream subscription ends
	/// with the copy still held, until the route's answer shows in the cache.
	pub(super) feed: Feed,
	/// The groups a subscription upstream feeds this copy. Set only by the session, from its
	/// own state, never judged from the cache. A bounded read's holes in history the copy
	/// reached that no subscription feeds are misses at once, with nothing to wait for (see
	/// [`TrackState::immediate_misses`] and `Misses::judge`).
	pub(super) fed: Fed,
	/// What the last feed that ended short of the track accounted for: see
	/// [`Producer::settle_range`](super::Producer::settle_range).
	pub(super) settled: Option<Settled>,
	/// Bumped whenever `fed` changes, so a fetch waiting on a group the feed no longer covers
	/// judges it again.
	pub(super) fed_revision: u64,
	/// The groups the demand's ranges may still deliver beside `fed`, each from the lowest its
	/// range could start at, while the publisher has yet to say where. Set only with `fed`. A
	/// read never waits for one, but the route owes it, so a standby counts it (see
	/// [`TrackState::debt`]).
	pub(super) unplaced: RangeSet<u64>,
	/// The route's live feed starts past a gap after everything cached, so the cache
	/// below this group is unjudgeable for readers with a finite delay budget.
	pub(super) live_floor: Option<u64>,
	/// The largest group upstream reported, once skipped: never produced, so no live edge, even
	/// after the cache forgets the skip.
	pub(super) skipped_largest: Option<u64>,
}

use super::*;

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
	/// a reader's budget. A widened budget reaches lower groups through the feed's re-offer.
	pub(super) fills_from_start: bool,
	/// Whether readers start a time at the group starting there, held or not: the wire's
	/// publisher starts one at the first group at or after it, and a copy holding part of the
	/// track cannot tell which earlier group contains the time.
	pub(super) starts_at_keys: bool,
	/// Whether readers place a live join only where the upstream answered a range asking it:
	/// a lite-07 copy, whose ranges carry each join and whose publisher reports where each
	/// starts. Another copy measures the live edge from what it holds and its upstream's
	/// Largest.
	pub(super) answers_joins: bool,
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
	/// How the upstream publisher answered the live joins a lite-07 copy asked it. Behind a lock
	/// of its own, so recording one never writes the track, which would wake every reader.
	pub(super) join_answers: kio::Lock<JoinAnswers>,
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
	/// Bumped whenever `fed` changes, so a fetch waiting on a group the feed no longer covers
	/// judges it again.
	pub(super) fed_revision: u64,
	/// The route's live feed starts past a gap after everything cached, so the cache
	/// below this group is unjudgeable for readers with a finite delay budget.
	pub(super) live_floor: Option<u64>,
}

/// How the upstream publisher answered each of a lite-07 copy's live wire ranges asking a live
/// join: only those answers place a reader's join, the live edge being the upstream's (see
/// [`Subscriptions::joins`](demand::Subscriptions::joins)).
///
/// The track's lock may be held while taking this one, never the reverse.
#[derive(Default)]
pub(super) struct JoinAnswers {
	/// By the join's lag and end, then the range's Range ID. Ranges asking one join under
	/// different maxes answer for different readers, so none replaces another's. Holds only the
	/// live ranges still asking.
	answers: BTreeMap<(Option<Duration>, Option<u64>), BTreeMap<u64, JoinAnswer>>,
	/// The readers with a join still waiting on an answer.
	waiting: kio::WaiterList,
}

impl JoinAnswers {
	/// Record `answer` for the range `id` asking the join `min` through `end`, replacing that
	/// range's earlier one. Returns the readers waiting, to wake once every lock is released.
	#[must_use]
	pub(super) fn record(
		&mut self,
		id: u64,
		min: Option<Duration>,
		end: Option<u64>,
		answer: JoinAnswer,
	) -> kio::WaiterList {
		self.answers.entry((min, end)).or_default().insert(id, answer);
		self.waiting.take()
	}

	/// Forget the answers of the ranges `keep` rejects. Wakes nobody: it places no join.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(super) fn retain(&mut self, keep: impl Fn(u64, Option<Duration>, Option<u64>) -> bool) {
		self.answers.retain(|&(min, end), answers| {
			answers.retain(|&id, _| keep(id, min, end));
			!answers.is_empty()
		});
	}

	/// The newest answer to the join `min` through `end` recorded after join tick `since` under
	/// at least `budget`.
	pub(super) fn newest(
		&self,
		min: Option<Duration>,
		end: Option<u64>,
		budget: Duration,
		since: u64,
	) -> Option<JoinAnswer> {
		(self.answers.get(&(min, end))?.values())
			.filter(|answer| answer.tick > since && budget <= answer.budget)
			.max_by_key(|answer| answer.tick)
			.copied()
	}

	/// Wake `waiter` on the next answer recorded.
	pub(super) fn watch(&mut self, waiter: &kio::Waiter) {
		waiter.register(&mut self.waiting);
	}
}

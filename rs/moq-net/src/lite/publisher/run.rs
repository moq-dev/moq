use super::*;

/// How many runs given up that go nowhere on the wire, held for the start or withheld below it,
/// one step of [`TrackRun::poll_forward_drop`] takes before yielding.
pub(super) const QUIET_RUNS: usize = 32;

/// A subscription's run loop: one subscriber cursor serving groups and SUBSCRIBE_UPDATE
/// messages, with a machine per group it serves, one at a time
/// waiting for stream credit.
pub(super) struct TrackRun {
	pub(super) ctx: Subscription,
	// The read cursor's floor and cap, assigned together on every move.
	floor: u64,
	cap: Bound<u64>,
	/// Broadcasts SUBSCRIBE_UPDATE priorities to the in-flight group machines.
	pub(super) steer_tx: kio::Producer<Steer>,
	/// Lite-07: the live ranges' policies and budgets, which `steer_tx` sums up.
	pub(super) steerings: Steerings,
	/// Provisional membership to revisit once a join resolves, on an edit or as it is placed.
	pub(super) unplaced: BTreeMap<u64, Option<std::ops::RangeInclusive<u64>>>,
	/// The track's [`track::Subscriber::placements`] when `unplaced` was last revisited.
	placements: u64,
	/// Lite-07 over a transport with send groups: the subscription's, by priority.
	groups: Option<Arc<SendGroups>>,
	// The frame bounds of the requested ranges, which the model leaves to `position_group`.
	pub(super) frames: Frames,
	/// Lite-07: each live range starting partway through a group, by Range ID, with that
	/// group and its first frame, so an edit recomputes [`Frames::first`] from what is live.
	positions: std::collections::BTreeMap<u64, (u64, u64)>,
	/// Lite-07: each live range ending partway through a group, by Range ID, with that group
	/// and the frame it stops before, so an edit recomputes [`Frames::stops`] from what is live.
	stops: std::collections::BTreeMap<u64, (u64, u64)>,
	/// Lite-07: the track's [`track::Subscriber::placements`] when `frames` was last computed,
	/// `None` once an edit outdates it; see [`Self::place_frames`].
	framed: Option<u64>,
	/// The requested ranges in the model's whole groups, by Range ID, and what the read
	/// cursor needs of them, kept current per edit.
	pub(super) requested: Requested,
	/// The live joins still to keep where they start, by Range ID: see [`Bounds::joining`].
	joining: std::collections::BTreeMap<u64, Option<Duration>>,
	// A SUBSCRIBE_UPDATE this track cannot serve, such as a time anchor on a track the
	// peer was told is untimed, which ends the subscription.
	refused: Option<Error>,
	// Where delivery starts, which SUBSCRIBE_START reports.
	pub(super) answer: Answer,
	/// Before lite-07: the history an update named, told as withdrawable until it goes out as
	/// drops one per step; see [`Self::name_history`].
	history: VecDeque<Range<u64>>,
	/// Before lite-07: where delivery first started, once a lowered start owes the drops below
	/// it; see [`Self::owed`].
	first_start: Option<u64>,
	/// Before lite-07: the keys [`Self::name_owed`] has walked, untold or not, contiguous.
	scanned: Range<u64>,
	end_sent: bool,
	/// Lite-07: the groups whose stream failed before its GROUP_END, still open when it did, by
	/// key, until they end; see [`Self::skip_unended`].
	unended: Vec<(u64, group::EndWatch)>,
	/// Lite-07: placed Range IDs still to check against cached whole spans (see [`Self::skip_spanned`]).
	spanned_pending: std::collections::BTreeSet<u64>,
	/// Lite-07: placed Range IDs whose containing whole span is currently covered without a frame
	/// stop, rechecked only after a range edit.
	spanned_covered: std::collections::BTreeSet<u64>,
	// Lite-07 with every range bounded: once every group in its ranges is given up, it is
	// answered without a group to resolve its start, rather than left unanswered.
	bounded: bool,
	/// A run given up that ended the one the last [`Self::poll_forward_drop`] step named: told
	/// already, and the next step's to name.
	next_drop: Option<(Range<u64>, Hole)>,
	/// The one group waiting for stream credit. The rest of the backlog waits in the cache,
	/// which bills, ages, and evicts it, and the cursor's budget skips whatever went stale
	/// meanwhile: a machine per parked group would hold state for as long as the peer
	/// withholds credit. One that cannot make room gives way to a group that outranks it
	/// (see [`Self::stuck`]).
	pub(super) opening: Option<Box<GroupServe>>,
	/// Admission and re-ranking for the one place, independent of its stream and cache.
	cursor: Cursor,
	/// Refill by rank until the cache drains after a group gives way.
	gave_way: bool,
	/// The groups with a stream, serving or awaiting the acknowledgement of their FIN.
	pub(super) children: SendCell<kio::Tasks<Box<GroupServe>>>,
	/// Drop the writers first so their final ACK polls precede the viewer's closing lag sample.
	pub(super) track: track::Subscriber,
	/// The track side's last poll, if it parked; see [`Self::poll_step`].
	idle: Option<Box<Idle>>,
	/// Whether [`Self::poll_track`] parked waiting for [`Self::children`] to drain.
	waited_on_children: bool,
	/// Lite-07: the subscriptions it shares its groups with, when a relay asked for it.
	pub(super) handover: Option<Handover>,
	/// Lite-05/06: the name's datagram track, which the subscription carries too.
	pub(super) datagrams: Option<LegacyDatagrams>,
	/// How many ranges the SUBSCRIBE carried, which the first SUBSCRIBE_START answers once
	/// they resolve.
	pub(super) initial: u64,
	/// Lite-07: the ranges whose start or end may still resolve; see [`Self::pin`].
	pub(super) unpinned: Unpinned,
	/// Lite-07: whether the subscriber cleanly FINed its send direction (no further updates;
	/// close the Subscribe Stream cleanly once every requested range is accounted for).
	peer_fin: bool,
}

/// A lite-07 range still waiting for its SUBSCRIBE_START, as it was asked.
#[derive(Clone, Copy, Debug)]
pub(super) struct Unstarted {
	/// It starts with a live join not yet placed, which starts at the history this hop vouches
	/// for from where it is placed, whatever its max: delivery names the groups the max expired
	/// as old.
	joins: bool,
	/// It is the latest-only live join, whose max is zero and whose first group must be placed
	/// before any historical skips are reported.
	latest: bool,
	/// It starts with a live join already placed, which starts there wherever delivery does:
	/// delivery names the groups from there that expired as old, and those skipped as skipped.
	joined: bool,
	/// It follows the live edge, starting with a live join or ending at none, so its answer
	/// waits until this hop knows the largest position.
	live: bool,
	/// It starts at the oldest group, which places it at group 0 on a track with none yet.
	pub(super) oldest: bool,
	/// The time it starts from, for a time start.
	time: Option<u64>,
}

impl Unstarted {
	pub(super) fn is_unplaced_latest(self) -> bool {
		self.joins && self.latest
	}

	/// `range`, a live join already `placed` or not, asked with no end when `open`.
	pub(super) fn new(range: &crate::track::Range, placed: bool, open: bool) -> Self {
		use crate::track::Start;
		let live = matches!(range.start, Start::Live { .. });
		Self {
			joins: live && !placed,
			latest: range.is_latest(),
			joined: live && placed,
			live: (live && !placed) || open,
			oldest: range.start == Start::Oldest,
			time: range.time(),
		}
	}

	/// A bounded time lookup has its own placement, independent of live delivery.
	fn history(&self) -> bool {
		self.time.is_some() && !self.live
	}

	/// Where its misses are told from once resolved to `resolved`: a time start reaching back
	/// past every group held, whichever group contains it being unknown, from that time, as a
	/// reader's window there tells them (see `Span::reads`).
	fn reach(&self, resolved: &track::Resolved) -> u64 {
		match (self.time, resolved.floored) {
			(Some(time), false) => time.max(resolved.start),
			_ => resolved.start,
		}
	}

	/// Where it starts once resolved to `resolved` on `track`, which `placer` places, with
	/// delivery starting as `delivery` says: `None` for no group there. The one rule for a range
	/// the SUBSCRIBE carried and one an update added, so both get the same answer from the same
	/// state. Pending while it waits on where the copy's feed starts, unless `finished`.
	///
	/// A live join starts at the history this hop vouches for from where it was placed, even
	/// past groups its max expired, which delivery names as old, so a wider max reads them
	/// later; that may be below where delivery starts, since a relay serves first the groups it
	/// holds, before those the join is owed arrive, and delivery then starts there too. A join
	/// placed before it was asked starts right there, on any copy, unless the source knows no
	/// group can start in its range.
	///
	/// On the track's own publisher, whose groups are the source's answer, any other range starts where
	/// the source does (see [`track::Subscriber::source_start`]), so a relay's fill reaching back
	/// past its live join is served the history the source still keeps, and one in which no group
	/// will start has none. Elsewhere, a time lookup or a range a copy placed as its upstream answered starts
	/// where it was placed; one reaching back there starts where the copy's feed does, once the
	/// copy knows, but not below a time no group contains, as a start there would name the group
	/// that does; and any other starts no earlier than delivery.
	pub(super) fn start(
		&self,
		track: &mut track::Subscriber,
		placer: Placer,
		resolved: &track::Resolved,
		delivery: DeliveryStart,
		finished: bool,
		waiter: &kio::Waiter,
	) -> Poll<Option<u64>> {
		let from = delivery.at();
		let start = match placer {
			_ if self.joins => Some(track.join_start(resolved.start, Duration::MAX)),
			Placer::Source if self.joined => {
				match track.source_start(resolved.start, self.reach(resolved), resolved.end, waiter) {
					SourceStart::Empty => None,
					SourceStart::Named(_) | SourceStart::At { .. } => Some(resolved.start),
				}
			}
			_ if self.joined => Some(resolved.start),
			Placer::Source => match track.source_start(resolved.start, self.reach(resolved), resolved.end, waiter) {
				SourceStart::Empty => None,
				SourceStart::Named(at) => Some(at),
				// A bounded range in a pause starts at the preceding End even when it also
				// includes a later group.
				SourceStart::At { floor, .. } if self.history() => Some(floor.max(self.reach(resolved))),
				// Never below the floor, as a delivery an earlier range lowered would put it, nor
				// below a delivery resolving with it in view, which passed every group below it
				// that it can't serve. Below one that started before it was asked, at what the
				// handler restores or the first group held there.
				SourceStart::At { floor, first } => {
					let start = floor.max(from);
					Some(match delivery {
						DeliveryStart::Resolving(_) => start,
						DeliveryStart::Started(_) => first.map_or(start, |first| first.min(start)),
					})
				}
			},
			_ if resolved.floored && (self.history() || matches!(placer, Placer::Upstream(_))) => Some(resolved.start),
			Placer::Upstream(feed) => match feed {
				Poll::Ready(source) => Some(self.reach(resolved).max(source.unwrap_or(from))),
				// Delivery starts where another range asked, which says nothing of one from the oldest group.
				Poll::Pending if finished && self.oldest => Some(resolved.start),
				Poll::Pending if finished => Some(resolved.start.max(from)),
				Poll::Pending => return Poll::Pending,
			},
			Placer::Held => Some(resolved.start.max(from)),
		};
		Poll::Ready(start.filter(|start| resolved.end.is_none_or(|end| end > *start)))
	}
}

/// Where delivery starts, as a lite-07 range being answered sees it (see [`Unstarted::start`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DeliveryStart {
	/// At this key, resolving now with the range in view: it starts no lower than every group
	/// held below it that delivery can't serve, given up or stale, which it passed over.
	Resolving(u64),
	/// At this key, since before the range was asked, which may still reach below it.
	Started(u64),
}

impl DeliveryStart {
	pub(super) fn at(self) -> u64 {
		match self {
			Self::Resolving(at) | Self::Started(at) => at,
		}
	}
}

/// What places a lite-07 range on the copy a run reads, which decides where it starts (see
/// [`Unstarted::start`]).
#[derive(Clone, Copy, Debug)]
pub(super) enum Placer {
	/// The track's own publisher's copy, which holds every group it produced and still keeps.
	Source,
	/// A relay's copy placing each range only where its upstream would (see
	/// [`TrackRun::per_range`]), with where its feed starts, polled once per batch of answers
	/// (see [`track::Subscriber::poll_start`]).
	Upstream(Poll<Option<u64>>),
	/// Any other copy, placing ranges from whatever groups it holds.
	Held,
}

/// Lite-07 ranges whose start or end may still resolve, by Range ID, each due
/// once the latest group reaches the lowest start that could resolve it; see [`TrackRun::pin`].
#[derive(Debug, Default)]
pub(super) struct Unpinned {
	due: std::collections::BTreeMap<u64, u64>,
	by_due: std::collections::BTreeSet<(u64, u64)>,
}

impl Unpinned {
	/// Hold range `id` until `due`, or let it go for `None`.
	pub(super) fn insert(&mut self, id: u64, due: Option<u64>) {
		self.remove(id);
		if let Some(due) = due {
			self.due.insert(id, due);
			self.by_due.insert((due, id));
		}
	}

	pub(super) fn remove(&mut self, id: u64) {
		if let Some(due) = self.due.remove(&id) {
			self.by_due.remove(&(due, id));
		}
	}

	/// The ranges due once the latest group starts at `latest`.
	fn due(&self, latest: u64) -> Vec<u64> {
		self.by_due.range(..=(latest, u64::MAX)).map(|(_, id)| *id).collect()
	}
}

/// The lowest latest group start that could resolve `range`'s start, unless `started`, then
/// its end. `None` once neither can move.
///
/// A start may resolve once any group is there, even a time start above every group, which
/// the latest group may contain. An end settles once a group starts past it. A live join is
/// never pinned: as a time start its groups would turn from live ones that expire past its max
/// age into history, and the model already keeps it placed by its Range ID.
pub(super) fn due(range: &crate::track::Range, started: bool) -> Option<u64> {
	if range.is_empty() || matches!(range.start, crate::track::Start::Live { .. }) {
		return None;
	}
	if !started && range.start != crate::track::Start::Oldest {
		return Some(0);
	}
	range.end.map(|last| last.saturating_add(1))
}

/// The exclusive end the read cursor stops at. A lite-07 range's end only bounds which groups are
/// delivered, which the model's window already does: newer groups past it still age the ones
/// before it, so it never caps the cursor. An older wire's subscription ends at its one range's
/// end, and judges only within it.
fn cap(version: Version, end: Option<u64>) -> Bound<u64> {
	match version.has_ranges() {
		true => Bound::Unbounded,
		false => end.map_or(Bound::Unbounded, Bound::Excluded),
	}
}

impl TrackRun {
	pub(super) fn new(
		ctx: Subscription,
		track: track::Subscriber,
		bounds: Bounds,
		floor: u64,
		(steer_tx, steerings): (kio::Producer<Steer>, Steerings),
	) -> Self {
		let cap = cap(ctx.version, bounds.groups().end());
		// The FIN of a covered subscription is the wire's to send, below.
		let mut track = track.with_range((Bound::Included(floor), cap)).parked();
		// This record is the wire publisher's subscription history. Keep delivered and reported
		// runs across range moves so lite-07 never reopens or renames a start.
		if ctx.version.has_ranges() {
			track.record_mut().retain_wire_history();
		}

		let mut answer = Answer::new(ctx.version);
		let bounded = bounds.ends(ctx.version);
		let initial = bounds.ranges.len() as u64;
		ctx.outcomes.set_stops(&bounds.frames.stops);

		let groups = match (&ctx.group, ctx.version.has_ranges()) {
			(Some(group), true) => Some(Arc::new(SendGroups::new(
				ctx.session.clone(),
				ctx.publisher,
				steer_tx.read().priority,
				group.clone(),
			))),
			_ => None,
		};
		let mut unpinned = Unpinned::default();
		if let Some(ranges) = answer.ranges() {
			for (id, range) in (0..).zip(&bounds.ranges) {
				let placed = bounds.placed.contains_key(&id);
				unpinned.insert(id, due(range, placed));
				ranges.ask(id, Unstarted::new(range, placed, bounds.open.contains(&id)));
			}
		}
		let requested = bounds.requested(0..);
		let spanned_pending = requested.placed.keys().copied().collect();
		Self {
			initial,
			unpinned,
			peer_fin: false,
			bounded,
			requested,
			joining: bounds.joining,
			frames: bounds.frames,
			positions: bounds.positions,
			stops: bounds.stops,
			framed: None,
			refused: None,
			ctx,
			track,
			floor,
			cap,
			steer_tx,
			steerings,
			unplaced: Default::default(),
			placements: 0,
			groups,
			answer,
			history: VecDeque::new(),
			first_start: None,
			scanned: 0..0,
			end_sent: false,
			unended: Vec::new(),
			spanned_pending,
			spanned_covered: Default::default(),
			next_drop: None,
			opening: None,
			cursor: Cursor::default(),
			gave_way: false,
			children: SendCell::default(),
			idle: None,
			waited_on_children: false,
			handover: None,
			datagrams: None,
		}
	}

	/// Note that the subscriber cleanly FINed its send direction (no further updates will come).
	pub(super) fn set_peer_fin(&mut self) {
		self.peer_fin = true;
		Idle::disarm(&mut self.idle);
	}

	/// Group machines held: the one waiting for stream credit, and those with a stream.
	#[cfg(test)]
	pub(super) fn machines(&self) -> usize {
		self.children.len() + usize::from(self.opening.is_some())
	}

	/// Apply a SUBSCRIBE_UPDATE.
	///
	/// Before lite-07 an end is a serving cap, not a subscription terminator: groups past
	/// the cap are held in the producer's cache until the subscriber raises the cap (or
	/// unsets it), then served in order. Only a peer FIN ends the subscription. This is
	/// what lets relays pause an upstream subscription across consumer churn without
	/// tearing it down. Lite-07 keeps every subscription open until the subscriber FINs.
	pub(super) fn update(&mut self, upd: LiveUpdate) {
		if let Some(datagrams) = &mut self.datagrams {
			datagrams.steer(upd.priority);
		}
		// The update moves the cursor and the bounds the track side judges against, which
		// notifies nothing it parked on.
		Idle::disarm(&mut self.idle);
		// Every update restates the wanted group. Past our largest it is a join, which
		// repeats the pending ask; at or below it the group already exists.
		if upd
			.wanted_group
			.is_some_and(|wanted| self.track.peek_largest().is_none_or(|largest| wanted > largest.group))
		{
			self.track.ask(crate::model::track::Ask::Refresh);
		}
		// The steer wakes every in-flight group, so an update that keeps it wakes none.
		if let lite::Applied::Edit {
			retired,
			added,
			retuned,
		} = &upd.ranges
		{
			let asked = self.steerings.budgets.first_key_value().map(|(budget, _)| *budget);
			if let (Some(asked), Some(ranges)) = (asked, self.answer.ranges()) {
				ranges.held_narrowest = ranges.held_narrowest.min(asked);
			}
			for id in retired {
				self.steerings.remove(*id);
			}
			for (id, range) in added.iter().chain(retuned) {
				self.steerings.insert(*id, Steering::of(range));
			}
		}
		// Read first: the edit moves them.
		let requested = self.requested.start();
		let widest = (!self.ctx.version.has_ranges()).then(|| self.track.subscription().widest());
		if self.ctx.version.has_ranges()
			&& matches!(
				&upd.ranges,
				lite::Applied::Edit {
					retired,
					added,
					..
				} if !retired.is_empty() || !added.is_empty()
			) {
			// Settle gaps the old ranges already covered before the edit makes them count as
			// stranded history. This reports publisher-known `Given` gaps instead of charging
			// them against the moved wire subscription's open-gap limit.
			self.track.judge_current_gaps(true);
		}
		let moved = match upd.ranges {
			lite::Applied::Edit {
				retired,
				added,
				retuned,
			} => self.edit(retired, added, retuned),
			lite::Applied::Replace(ranges) => {
				debug_assert!(
					self.steerings.ranges.is_empty(),
					"only lite-07 ranges steer by Range ID"
				);
				let legacy = Bounds::legacy(self.ctx.version, upd.max_delay);
				self.replace_ranges(ranges, legacy).then(Vec::new)
			}
		};
		let edited = moved.is_some();
		// A group already in flight goes out at the ranges wanting it now, which an edit may
		// retire, re-add under a new Range ID, retune, or join.
		if let Some(named) = moved
			&& self.ctx.version.has_ranges()
		{
			self.recover(named);
			// Before a group in flight is judged by the join at the latest group alone.
			if !self.joining.is_empty() {
				self.keep_joined();
			}
		}
		let steer = self.steerings.steer(upd.priority, upd.order);
		if *self.steer_tx.read() != steer {
			let priority = steer.priority;
			if let Ok(mut value) = self.steer_tx.write() {
				*value = steer;
			}
			// One move for the whole subscription; its streams keep their order within it.
			// Lite-07 streams instead move between the groups of their own priorities.
			if self.groups.is_none()
				&& let Some(group) = &mut self.ctx.group
			{
				group.set_priority(crate::priority::group(priority, self.ctx.publisher));
			}
		}
		if !edited {
			return;
		}
		let range = (self.floor, self.cap);
		self.cap = cap(self.ctx.version, self.requested.end());
		// Lite-07 reads every range's groups through the model's window, which places each
		// range where its own start lands, so the cursor's floor stays where the SUBSCRIBE put
		// it: a floor taken from a time start not placed yet would cut off the group holding it.
		let lowered = match self.ctx.version.has_ranges() {
			true => None,
			false => self.lower_floor(requested),
		};
		// Moving the cursor wakes its readers, so an update that keeps the range moves nothing.
		// It moves before the drops a lowered start owes are judged, within the new end: a stale
		// verdict judged within the old one would settle a key the new end leaves fetchable.
		if (self.floor, self.cap) != range {
			self.move_cursor();
		}
		if let Some(start) = lowered {
			self.lower_from(start);
		}
		// An update starts the walk of what is owed over: moving the cursor may leave keys the walk
		// passed untold again (a run given up below where the ranges start, see `name_skipped`).
		// The walk seeks past what is told, so going over it again costs nothing there.
		self.scanned = 0..0;
		if let Some(widest) = widest {
			self.name_history(widest);
		}
		self.bounded = self.ctx.version.has_ranges() && self.requested.bounded();
	}

	/// Before lite-07: move the read cursor's floor to where the ranges now start, `requested`
	/// the start they named before the update, returning that floor for [`Self::lower_from`]
	/// once the cursor moved.
	fn lower_floor(&mut self, requested: Option<u64>) -> Option<u64> {
		let floored = requested.is_some_and(|group| group > 0);
		let start = self.requested.start();
		// An explicit start moves the read cursor. Lite-06+ encodes an absent
		// start as no floor, so a subscription that had one above group 0 has to
		// drop back to 0: the cursor only rises on its own, and a finished group
		// below the old floor (a quiet catalog) is never served otherwise. A
		// cursor that was already at 0 stays where the first served group put it.
		// No fresh SUBSCRIBE_START follows: the subscriber clears its permanent-miss
		// floor on the same update, so both sides have to change together.
		// Pre-06 an absent start means the latest group: see the re-pin below.
		let lowered = match start {
			Some(start) => Some(start),
			None if floored && self.ctx.version.resolves_start() => Some(0),
			None => None,
		};
		// `position_cursor` pins an unfloored SUBSCRIBE to the latest group, so a pre-06
		// update that drops a named floor re-pins there too. On an empty track the next
		// group is the latest, whatever its key.
		let floor = match lowered {
			None if requested.is_some() && !self.ctx.version.resolves_start() => {
				Some(self.track.latest_key().unwrap_or(0))
			}
			floor => floor,
		};
		// Before SUBSCRIBE_START nothing is owed yet; the start accounts for it. A lowered
		// floor owes the groups it newly asks for, so the end sweep covers them. A raised one
		// sends no early drop: the subscriber already stops owing below its floor, and a later
		// update may lower it again to reopen those groups.
		if let Some(start) = floor {
			self.floor = start;
		}
		floor
	}

	/// Before lite-07, after an update that names no start and changes the budget, `before` the
	/// widest it was: name the history just below the first group the budget reaches, and below
	/// where delivery started, as one drop. The budget places delivery afresh, so a reader filling
	/// below the new start (a relay whose reader reaches lower) learns nothing there exists, as the
	/// join's [`Self::name_skipped`] tells it below the first start. Only the verdicts reaching up
	/// to that group unbroken that no later budget change can reverse: drops and skips, never a cached
	/// group or a stale run, which a wider budget or a capped read may still serve, nor a key this
	/// copy let go of, which upstream may still deliver. Naming every gap and group would cost a
	/// drop each, and a lite-06 track keyed by timestamp holds a gap per group, thousands a minute;
	/// they stay untold until a start lowered to them owes them (see [`Self::lower_from`]). Only
	/// the history this copy vouches for, from where a join with no budget would start: a relay's
	/// copy below where its own feed starts may still receive the groups a wider budget re-offers
	/// upstream, and the upstream's drops of the rest.
	fn name_history(&mut self, before: Duration) {
		let budget = self.track.subscription().widest();
		// History an earlier change named that has yet to go out is judged again under this
		// update, whatever it changed, which may serve some of it or end before it: only the wire
		// settles a key for good.
		let pending = !self.history.is_empty();
		for range in std::mem::take(&mut self.history) {
			self.track.record_mut().untell(range);
		}
		if budget == before && !pending {
			return;
		}
		let Some(from) = self.drop_floor() else {
			return;
		};
		// The groups the budget re-offers lower the start as they are served; below the first of
		// them nothing is owed. Nor at or past the first key a relay's copy has yet to account
		// for, which its upstream may still deliver (`join_start` stops there).
		let placed = (self.track.fresh_start(self.floor, budget, self.requested.end()))
			.min(self.track.join_start(self.floor, budget))
			.min(from);
		let vouched = self.track.join_start(self.floor, Duration::MAX);
		let Some(reach) = self.final_reach(vouched..placed) else {
			return;
		};
		// Withdrawable until it goes out: a fold under cache debt settles only what is final, so
		// an update before then can still take it back.
		let record = self.track.record_mut();
		let history = record.untold(reach..placed);
		for gap in history.iter() {
			record.tell(gap.clone(), Report::Stale(budget));
		}
		self.history.extend(history);
	}

	/// The lowest key of `keys` from which up to its end every key is a verdict no budget change
	/// reverses (a drop or a skip, not a stale run), `None` when the key just below its end is
	/// not. Found by a binary search that walks each verdict at most once: a probe that reaches
	/// the lowest key known to reach the end lowers it, and one that breaks rules out every key
	/// up to the break. So a long history costs the verdicts walked, never one lookup per gap.
	/// A front whose serving route has yet to answer knows no verdict, so nothing is final there.
	fn final_reach(&self, keys: Range<u64>) -> Option<u64> {
		let last = keys.end.checked_sub(1).filter(|last| *last >= keys.start)?;
		// Where a walk up from `from` over adjacent final verdicts stops: `to` or past it once it
		// reaches it, else the first key none covers.
		let walk = |from: u64, to: u64| {
			let mut at = from;
			while at < to {
				match self.track.next_settled_drop(at..to, &kio::Waiter::noop()) {
					Poll::Ready(Some((range, hole))) if range.start == at && hole.stale_budget().is_none() => {
						at = range.end;
					}
					_ => break,
				}
			}
			at
		};
		if walk(last, keys.end) < keys.end {
			return None;
		}
		let (mut low, mut reach) = (keys.start, last);
		while low < reach {
			let mid = low + (reach - low) / 2;
			match walk(mid, reach) {
				stop if stop >= reach => reach = mid,
				stop => low = stop + 1,
			}
		}
		Some(reach)
	}

	/// Before lite-07, for a subscription naming no start: where delivery starts, below which no
	/// drop is owed. A budget change places its live join afresh, reaching back to the oldest
	/// group held, so the scan judges the whole history again, or after a change that landed
	/// before the SUBSCRIBE_START, everything the start left untold below it; a relay's front
	/// also learns of history below its copy's feed start from upstream. Those drops stay untold
	/// until a start lowered to them owes them, one per gap and stale group otherwise.
	fn drop_floor(&self) -> Option<u64> {
		match &self.answer {
			Answer::Single(Single::Started(from)) if self.live_join() => Some(*from),
			_ => None,
		}
	}

	/// Before lite-07, whether this is a live join, naming no start, whose start lite-06+
	/// resolves: delivery starts where its budget reads, and no drop is owed below.
	fn live_join(&self) -> bool {
		matches!(self.answer, Answer::Single(_))
			&& self.ctx.version.resolves_start()
			&& self.requested.start().is_none()
	}

	/// Before lite-07: start delivery no higher than `group`, owing the drops the track holds
	/// below the old start from there up that settle the reader, within the ranges, which the
	/// scan left untold (see [`Self::owed`]).
	fn lower_from(&mut self, group: u64) {
		let Answer::Single(Single::Started(from)) = &mut self.answer else {
			return;
		};
		if group < *from {
			self.first_start.get_or_insert(*from);
			*from = group;
		}
	}

	/// Before lite-07: the keys a lowered start owes the drops of now, which nothing stores: below
	/// where delivery first started, from where it starts now, within the ranges' start and end.
	/// An update moving either bound moves what is owed with it.
	pub(super) fn owed(&self) -> Range<u64> {
		let (Some(first), Answer::Single(Single::Started(from))) = (self.first_start, &self.answer) else {
			return 0..0;
		};
		(*from).max(self.floor)..first.min(self.requested.end().unwrap_or(u64::MAX))
	}

	/// Before lite-07: send the next drop a lowered start owes, returning whether a step went to it.
	/// Walks [`Self::owed`] from where it left off, seeking past what the wire was told through the
	/// subscription's record, so history told already costs nothing. A walk below where the last
	/// one began starts over there, rejoining it once it reaches it.
	fn name_owed(
		&mut self,
		writer: &mut Writer<crate::transport::boxed::SendStream, Version>,
		waiter: &kio::Waiter,
	) -> Result<bool, Error> {
		let owed = self.owed();
		if owed.is_empty() {
			return Ok(false);
		}
		let scanned = self.scanned.clone();
		let resumed = (scanned.start..=scanned.end).contains(&owed.start);
		let from = if resumed { scanned.end } else { owed.start };
		let gap = self.track.record().first_untold(from..owed.end);
		// A front whose serving route has yet to answer knows no verdict there yet: the walk
		// waits on it rather than passing the gap by.
		let named = match gap.clone().map(|gap| self.track.next_settled_drop(gap, waiter)) {
			Some(Poll::Pending) => return Ok(false),
			Some(Poll::Ready(named)) => named,
			None => None,
		};
		let walked = match (&gap, &named) {
			// Nothing untold is left, so no step goes here until the window moves.
			(None, _) => owed.end.max(from),
			(Some(gap), None) => gap.end,
			(_, Some((range, Hole::Skip))) => range.end,
			(_, Some((range, Hole::Drop | Hole::Old { .. }))) => self.track.span_end(range.end),
		};
		let start = if resumed { scanned.start } else { owed.start };
		let rejoined = start <= scanned.start && scanned.start <= walked;
		self.scanned = start..if rejoined { walked.max(scanned.end) } else { walked };
		if let Some((range, hole)) = named {
			let range = range.start..walked;
			let record = self.track.record_mut();
			let untold: Vec<_> = record.untold(range).iter().cloned().collect();
			for gap in untold {
				self.track.record_mut().tell(gap.clone(), Report::Final);
				self.buffer_hole(gap, hole.clone(), writer)?;
			}
		}
		Ok(gap.is_some())
	}

	/// Lite-07: retire the ranges with Range IDs `retired`, add `added`, and give each range in
	/// `retuned` its new priority and order, and a live join its new max age, passing the edit straight to the model, so it costs
	/// the ranges it names whatever else is live. Returns the Range IDs it moved in the model,
	/// sorted, if any.
	///
	/// A range left live keeps where it resolved: the model keeps each by its Range ID, so it
	/// never places a live join again by a newer live edge, nor looks a time start up again in
	/// newer groups. A retuned range is the same range to the model at its new policy (and a
	/// join at its new max), resolved and placed where it was.
	pub(super) fn edit(
		&mut self,
		retired: Vec<u64>,
		added: Vec<(u64, lite::Range)>,
		retuned: Vec<(u64, lite::Range)>,
	) -> Option<Vec<u64>> {
		let (mut positions, mut stopping) = (Vec::new(), Vec::new());
		let mut placed = std::collections::BTreeMap::new();
		let mut joining = Vec::new();
		let mut open = BTreeSet::new();
		let hollow = &self.requested.hollow;
		let mut feed = retired.iter().filter(|id| hollow.contains(id)).count() < hollow.len();
		let added: Vec<(u64, crate::track::Range)> = added
			.into_iter()
			.map(|(id, range)| {
				let bounds = Bounds::new(std::slice::from_ref(&range), None);
				positions.extend(bounds.positions.values().map(|position| (id, *position)));
				stopping.extend(bounds.stops.values().map(|stop| (id, *stop)));
				placed.extend(bounds.placed.values().map(|group| (id, *group)));
				joining.extend(bounds.joining.values().map(|max| (id, *max)));
				if range.end.is_none() {
					open.insert(id);
				}
				feed |= bounds.hollow();
				(id, bounds.ranges[0])
			})
			.collect();
		for id in &retired {
			self.unpinned.remove(*id);
		}
		let mut pins: std::collections::BTreeMap<u64, crate::track::Range> = self.pin().into_iter().collect();
		// A retune changes only a range's policy and a live join's max: it keeps the range as it
		// resolved, pinned in this same edit or before, so a time start is never looked up again.
		let retuned: Vec<(u64, crate::track::Range)> = (retuned.into_iter())
			.filter_map(|(id, range)| {
				let bounds = Bounds::new(std::slice::from_ref(&range), None);
				let asked = bounds.ranges[0];
				let mut range = pins.remove(&id).or_else(|| self.requested.ranges.get(&id).copied())?;
				range.priority = asked.priority;
				range.order = asked.order;
				if let (crate::track::Start::Live { max, .. }, crate::track::Start::Live { max: retuned, .. }) =
					(&mut range.start, asked.start)
				{
					*max = retuned;
				}
				// One kept where it joined takes its new max there, and any other once it is.
				if let Some(&max) = bounds.joining.get(&0) {
					match self.requested.placed.contains_key(&id) {
						true => range.start = crate::track::Start::live(max),
						false => joining.push((id, max)),
					}
				}
				Some((id, range))
			})
			.collect();
		let pins: Vec<(u64, crate::track::Range)> = pins.into_iter().collect();
		for id in pins.iter().chain(&retuned).map(|(id, _)| id) {
			if let Some(&group) = self.requested.placed.get(id) {
				placed.insert(*id, group);
			}
		}
		let moved = !retired.is_empty() || !added.is_empty() || !pins.is_empty() || !retuned.is_empty();
		// A pinned or retuned range is replaced in place, keeping its Range ID.
		let replaced = || pins.iter().chain(&retuned);
		let edit = crate::track::Edit {
			retire: retired.iter().copied().chain(replaced().map(|(id, _)| *id)).collect(),
			add: replaced().chain(&added).copied().collect(),
			placed: placed.clone(),
			feed,
		};
		let mut named: Vec<u64> = (edit.retire.iter().copied())
			.chain(edit.add.iter().map(|(id, _)| *id))
			.collect();
		named.sort_unstable();
		named.dedup();
		// A refusal leaves the model's ranges as they were, so this side keeps them too.
		if let Err(err) = self.track.edit(edit) {
			self.refused = Some(err);
			return None;
		}
		for id in retired.iter().chain(retuned.iter().map(|(id, _)| id)) {
			self.joining.remove(id);
		}
		self.joining.extend(joining);
		for id in &retired {
			self.requested.remove(*id);
			self.spanned_pending.remove(id);
			self.spanned_covered.remove(id);
			if let Some(ranges) = self.answer.ranges() {
				ranges.retire(*id);
			}
		}
		for (id, range) in pins.into_iter().chain(retuned) {
			let open = self.requested.open.contains(&id);
			self.requested.insert(id, range, placed.get(&id).copied(), open);
		}
		// Retired and replaced ranges take their frame bounds with them.
		for id in retired.iter().chain(added.iter().map(|(id, _)| id)) {
			self.positions.remove(id);
			self.stops.remove(id);
		}
		for (id, range) in added {
			let is_placed = placed.contains_key(&id);
			let is_open = open.contains(&id);
			self.requested.insert(id, range, placed.get(&id).copied(), is_open);
			if is_placed {
				self.spanned_pending.insert(id);
			}
			self.unpinned.insert(id, due(&range, is_placed));
			if let Some(ranges) = self.answer.ranges() {
				ranges.ask(id, Unstarted::new(&range, is_placed, is_open));
			}
		}
		self.spanned_pending.extend(std::mem::take(&mut self.spanned_covered));
		self.positions.extend(positions);
		self.stops.extend(stopping);
		self.framed = None;
		self.place_frames();
		moved.then_some(named)
	}

	/// Lite-07: recompute [`Self::frames`] from the groups each range covers where it was placed,
	/// once an edit or a placement moved one. Returns whether a stop moved, which the groups in
	/// flight follow.
	///
	/// A range still unplaced may cover any group up to its end, so meanwhile it keeps every other
	/// range from stopping one there. A live join stops none itself either, as it may land past its
	/// end: a stream cut short is never resumed.
	fn place_frames(&mut self) -> bool {
		if !self.ctx.version.has_ranges()
			|| (self.positions.is_empty()
				&& self.stops.is_empty()
				&& self.frames.first.is_empty()
				&& self.frames.stops.is_empty())
		{
			return false;
		}
		if self.framed.is_some() && self.framed == Some(self.track.placements()) {
			return false;
		}
		let (mut starting, mut stopping) = (Vec::new(), Vec::new());
		let mut ending = Vec::new();
		let ranges = &self.requested.ranges;
		self.framed = Some(self.track.coverage(ranges.keys().copied(), |id, groups, unplaced| {
			let groups = match unplaced {
				// A time start still waiting counts from its time for the first frames, which are
				// chosen as a group opens, rather than resend what the peer already has.
				true => {
					let Some(asked) = covered(&ranges[&id]) else {
						return;
					};
					// Any other start lands at or before a group it ends in, so it stops that one now.
					if !matches!(ranges[&id].start, crate::track::Start::Live { .. }) {
						ending.extend(self.stops.get(&id));
					}
					stopping.push(0..=*asked.end());
					starting.push(asked);
					return;
				}
				false => groups,
			};
			let Some(groups) = groups else {
				return;
			};
			ending.extend(self.stops.get(&id).filter(|(group, _)| groups.contains(group)));
			starting.push(groups.clone());
			stopping.push(groups);
		}));
		self.frames.first = first_frames(self.positions.values().copied(), starting);
		let stops = stops(ending, stopping);
		if self.frames.stops == stops {
			return false;
		}
		self.frames.stops = stops;
		self.ctx.outcomes.set_stops(&self.frames.stops);
		// A stop decides whether a GROUP_END tells the starts inside its group's span.
		self.spanned_pending.extend(std::mem::take(&mut self.spanned_covered));
		true
	}

	/// Keep each live join in [`Self::joining`] at the latest group from there on, under its own
	/// max age, once the model places it: asked under that max to begin with, it would reach back
	/// past the group it joined at.
	fn keep_joined(&mut self) {
		let ids: Vec<u64> = self.joining.keys().copied().collect();
		let mut edit = crate::track::Edit {
			feed: !self.requested.hollow.is_empty(),
			..Default::default()
		};
		for (id, resolved) in ids.iter().zip(self.track.resolved_keys(ids.iter().copied())) {
			let (Some(resolved), Some(range)) = (resolved, self.requested.ranges.get(id)) else {
				continue;
			};
			let start = crate::track::Start::live(self.joining[id]);
			edit.retire.push(*id);
			edit.add.push((*id, crate::track::Range { start, ..*range }));
			edit.placed.insert(*id, resolved.start);
		}
		if edit.retire.is_empty() {
			return;
		}
		if let Err(err) = self.track.edit(edit.clone()) {
			self.refused = Some(err);
			return;
		}
		for (id, range) in edit.add {
			self.joining.remove(&id);
			let open = self.requested.open.contains(&id);
			(self.requested).insert(id, range, edit.placed.get(&id).copied(), open);
			self.spanned_pending.insert(id);
		}
		self.recover(edit.retire);
	}

	/// Recheck unresolved joins once per edit or placement. Only changed placements and named
	/// ranges reach the streams, even when many joins still await an answer.
	fn recover(&mut self, named: Vec<u64>) {
		if self.children.is_empty() && self.opening.is_none() {
			self.unplaced.clear();
			return;
		}
		let mut changes = Vec::new();
		let pending = std::mem::take(&mut self.unplaced);
		let ids = named
			.iter()
			.copied()
			.chain(pending.keys().copied().filter(|id| named.binary_search(id).is_err()));
		self.placements = self.track.coverage(ids, |id, groups, unplaced| {
			if unplaced {
				self.unplaced.insert(id, groups.clone());
				if named.binary_search(&id).is_err() && pending.get(&id) == Some(&groups) {
					return;
				}
			}
			changes.push((id, groups, self.steerings.ranges.get(&id).copied()));
		});
		for serve in self.children.iter().chain(&self.opening) {
			let mut members = serve.members.lock();
			let mut changed = false;
			for (id, groups, steering) in &changes {
				let next = steering.filter(|_| groups.as_ref().is_some_and(|groups| groups.contains(&serve.key)));
				if members.ranges.get(id).copied() != next {
					members.set(*id, next);
					changed = true;
				}
			}
			if changed {
				members.publish();
			}
		}
	}

	/// Each live range whose start or end resolved since the last update, with them replaced
	/// by the groups they resolved to: a range resolves once, so an update that leaves it live
	/// never looks a time start up again in newer groups, here or on a relay's copies, and its
	/// start names the group it resolved to for the read cursor's floor. A live join stays as
	/// asked (see [`due`]). A start reaching back to the oldest group held
	/// stays as it was, since an absolute start would turn it into a floor the subscriber never
	/// named.
	///
	/// Only the ranges still waiting on a start, or on an end a group passed, are asked (see
	/// [`due`]), once for the batch, and each is let go once its anchors settle: this costs
	/// the ranges still waiting rather than every range.
	fn pin(&mut self) -> Vec<(u64, crate::track::Range)> {
		use crate::track::Range;
		let Some(latest) = self.track.latest_key() else {
			return Vec::new();
		};
		let mut pins = Vec::new();
		let asked = self.unpinned.due(latest);
		let resolved = self.track.resolved_keys(asked.iter().copied());
		for (id, resolved) in asked.into_iter().zip(resolved) {
			let Some(range) = self.requested.ranges.get(&id).copied() else {
				self.unpinned.remove(id);
				continue;
			};
			let Some(resolved) = resolved else {
				continue;
			};
			let start = match resolved.floored {
				true => crate::track::Start::Time(resolved.start),
				false => range.start,
			};
			// An end resolves once it settles; until then it stays as given. One settled at
			// group 0 holds nothing.
			let pinned = match (range.end, resolved.end) {
				(Some(_), Some(end)) => match end.checked_sub(1) {
					Some(last) => Range {
						start,
						end: Some(last),
						..range
					},
					None => Range::EMPTY,
				},
				(end, _) => Range { start, end, ..range },
			};
			// The start settled; the end is due again once it may settle.
			let next = match resolved.end {
				Some(_) => None,
				None => due(&pinned, true),
			};
			self.unpinned.insert(id, next);
			if pinned != range {
				pins.push((id, pinned));
			}
		}
		pins
	}

	/// Before lite-07: restate every range, as an update there does. Returns whether it applied.
	fn replace_ranges(&mut self, ranges: Vec<(u64, lite::Range)>, legacy: Option<lite::Anchor>) -> bool {
		let (ids, ranges): (Vec<u64>, Vec<lite::Range>) = ranges.into_iter().unzip();
		let bounds = Bounds::new(&ranges, legacy);
		let model = bounds.groups();
		// Restated whole, so an absent start is placed afresh within the new max age rather
		// than retuned where the old one joined. A refusal leaves the model's ranges as they
		// were, so this side keeps them too.
		if let Err(err) = self.track.restate(model) {
			self.refused = Some(err);
			return false;
		}
		self.positions = (bounds.positions.iter())
			.map(|(index, position)| (ids[*index as usize], *position))
			.collect();
		self.stops = (bounds.stops.iter())
			.map(|(index, stop)| (ids[*index as usize], *stop))
			.collect();
		self.joining = (bounds.joining.iter())
			.map(|(index, max)| (ids[*index as usize], *max))
			.collect();
		self.requested = bounds.requested(ids);
		self.spanned_pending = self.requested.placed.keys().copied().collect();
		self.spanned_covered.clear();
		self.frames = bounds.frames;
		self.ctx.outcomes.set_stops(&self.frames.stops);
		true
	}

	/// Answer each range still waiting for its SUBSCRIBE_START once it resolves, or with no
	/// start once nothing can resolve it (`finished`). One that follows the live edge also
	/// waits until this hop knows the largest position, unless the track finished, after which
	/// nothing more tells it. Returns whether any was buffered. Waits for delivery to resolve,
	/// which [`Self::resolve`] does.
	fn report_started(
		&mut self,
		finished: bool,
		writer: &mut Writer<crate::transport::boxed::SendStream, Version>,
		waiter: &kio::Waiter,
	) -> Result<bool, Error> {
		let Some(from) = self.answer.from() else {
			return Ok(false);
		};
		let Some(ranges) = self.answer.ranges() else {
			return Ok(false);
		};
		if ranges.waiting.is_empty() {
			return Ok(false);
		}
		let known = self.largest(waiter);
		let largest = match finished {
			true => self.settled_largest(known, waiter),
			false => known,
		};
		let ranges = self.answer.ranges().expect("lite-07");
		if finished {
			ranges.due.extend(ranges.waiting.keys().copied());
		} else {
			ranges.refresh(&mut self.track);
		}
		if largest != lite::Edge::Unknown {
			ranges.due.append(&mut ranges.edge);
		}
		// Placed only once some range may be answered: polling an upstream copy's feed can walk
		// every group it holds.
		if ranges.due.is_empty() && ranges.feed.is_empty() {
			return Ok(false);
		}
		let placer = self.placer(waiter);
		let ranges = self.answer.ranges().expect("lite-07");
		if !ranges.feed.is_empty() && !matches!(placer, Placer::Upstream(Poll::Pending)) {
			ranges.due.append(&mut ranges.feed);
		}
		if ranges.due.is_empty() {
			return Ok(false);
		}
		let ids = std::mem::take(&mut ranges.due);
		let resolved = self.track.resolved_keys(ids.iter().copied());
		let mut answers = Vec::new();
		let mut lowest = from;
		let mut rescan = false;
		for (id, resolved) in ids.into_iter().zip(resolved) {
			let asked = ranges.waiting[&id];
			ranges.edge.remove(&id);
			ranges.feed.remove(&id);
			if asked.live && largest == lite::Edge::Unknown {
				if resolved.is_some() {
					ranges.edge.insert(id);
				}
				continue;
			}
			let start = match resolved {
				Some(resolved) => {
					let delivery = DeliveryStart::Started(from);
					let Poll::Ready(start) =
						asked.start(&mut self.track, placer, &resolved, delivery, finished, waiter)
					else {
						ranges.feed.insert(id);
						continue;
					};
					if let Some(start) = start {
						rescan |= start < from;
						if !asked.history() {
							lowest = lowest.min(start);
						}
					}
					start
				}
				None if finished => None,
				None => continue,
			};
			let largest = if asked.live { largest } else { known };
			answers.push(lite::SubscribeStart { id, start, largest });
		}
		let reported = !answers.is_empty();
		for start in answers {
			self.buffer_start(start, writer)?;
		}
		if let Some(ranges) = self.answer.ranges() {
			ranges.delivery.lower(lowest);
		}
		if rescan {
			self.track.rescan_drops();
		}
		Ok(reported)
	}

	/// Apply `update`, replacing every range with fresh Range IDs, as an update before
	/// lite-07 does.
	#[cfg(test)]
	pub(super) fn replace(&mut self, update: lite::SubscribeUpdate<Vec<lite::Range>>) {
		let next = self.requested.next().max(self.initial);
		let added = (next..).zip(update.ranges.iter().copied()).collect();
		let ranges = match self.ctx.version.has_ranges() {
			true => lite::Applied::Edit {
				retired: self.requested.ranges.keys().copied().collect(),
				added,
				retuned: Vec::new(),
			},
			false => lite::Applied::Replace(added),
		};
		self.update(update.with_ranges(ranges));
	}

	/// Apply [`Self::floor`] and [`Self::cap`] to the read cursor.
	fn move_cursor(&mut self) {
		self.track.set_range((Bound::Included(self.floor), self.cap));
	}

	/// Raise the read cursor's floor to `start`, keeping any higher floor already set.
	fn raise_floor(&mut self, start: u64) {
		if start > self.floor {
			self.floor = start;
			self.move_cursor();
		}
	}

	/// Serve until the live edge reaches the track's boundary.
	#[cfg(test)]
	pub(super) fn poll(
		&mut self,
		writer: &mut Writer<crate::transport::boxed::SendStream, Version>,
		waiter: &kio::Waiter,
	) -> Poll<Result<(), Error>> {
		while ready!(self.poll_step(writer, waiter))?.is_continue() {}
		writer.poll_flush(waiter)
	}

	/// Serve one ready group (`Continue`), or `Break` once the live edge
	/// reaches the track's boundary before lite-07, which then keeps the stream open for
	/// updates. Returning per item lets the caller watch the requester while work stays ready.
	pub(super) fn poll_step(
		&mut self,
		writer: &mut Writer<crate::transport::boxed::SendStream, Version>,
		waiter: &kio::Waiter,
	) -> Poll<Result<ControlFlow<()>, Error>> {
		// Deliver the buffered range messages before selecting more work.
		ready!(writer.poll_flush(waiter))?;

		// Drive the in-flight group machines first, so a retune moves their streams before the
		// group waiting for credit ranks against them; completions just retire.
		let mut running = self.children.len();
		let _ = self.children.poll(waiter);
		// The group waiting for stream credit joins the others once it has one, or fails
		// without one, and the cursor fills its place.
		// One that moved where it ranks, aging out of a range, is ranked anew against the cache
		// before it may take credit.
		self.rerank(waiter);
		let polled = self
			.opening
			.as_mut()
			.filter(|_| self.cursor.can_open())
			.map(|opening| opening.poll_open(&mut self.ctx.session, self.ctx.group.as_ref(), waiter));
		if let Some(Poll::Ready(res)) = polled {
			// The track side takes groups again.
			Idle::disarm(&mut self.idle);
			let mut opening = self.opening.take().expect("polled above");
			self.hold();
			match res {
				Ok(()) => {
					self.children.push(opening);
					running += 1;
					let _ = self.children.poll(waiter);
				}
				Err(err) => opening.settle_failed(&err),
			}
		}
		self.settle_handed(waiter);
		// A retired machine releases its group; wake the track side when a waiting open's
		// rank may now preempt or when the track side parked waiting on children to drain.
		if self.children.len() < running && (self.opening.is_some() || self.waited_on_children) {
			Idle::disarm(&mut self.idle);
		}
		// A group whose header does not fit this peer's varint wrote nothing. The
		// reset is on a stream the subscriber never tied to this subscription, so
		// forward it here or the reader waits forever.
		if let Some(err) = self.ctx.take_unencodable().or_else(|| self.refused.take()) {
			return Poll::Ready(Err(err));
		}

		// The starts inside a whole group's span went out with its GROUP_END, so the end of the
		// track names none of them.
		let whole = std::mem::take(&mut *self.ctx.outcomes.whole.lock().unwrap());
		if !whole.is_empty() {
			for span in whole {
				self.mark_served(span);
			}
			if self.peer_fin && self.bounded {
				Idle::disarm(&mut self.idle);
			}
		}
		// A reset may have cut a GROUP_END after its header arrived, so the starts it told go
		// out again as a skip, even one dropped before the group finished: its readers ended
		// already, and the producer did declare it empty.
		let cut = std::mem::take(&mut *self.ctx.outcomes.cut.lock().unwrap());
		if !cut.is_empty() && self.answer.emits_range() {
			for inner in cut {
				self.track.record_mut().tell(inner.clone(), Report::Final);
				self.buffer_hole(inner, Hole::Skip, writer)?;
			}
			return Poll::Ready(Ok(ControlFlow::Continue(())));
		}
		if self.skip_unended(writer, waiter)? {
			return Poll::Ready(Ok(ControlFlow::Continue(())));
		}
		// One per step, each once the last one flushed: a start lowered over a long history owes a
		// drop per run, which the subscriber's credit paces rather than a backlog buffered at once.
		if let Some(range) = self.history.pop_front() {
			self.buffer_hole(range.clone(), Hole::Drop, writer)?;
			// Final only once sent: until then a fold under cache debt must not settle it, or an
			// update judging it again could not take it back.
			self.track.record_mut().tell(range, Report::Final);
			return Poll::Ready(Ok(ControlFlow::Continue(())));
		}
		if self.name_owed(writer, waiter)? {
			return Poll::Ready(Ok(ControlFlow::Continue(())));
		}
		let dropped = std::mem::take(&mut *self.ctx.outcomes.dropped.lock().unwrap());
		if !dropped.is_empty() {
			// Each was served, so its record says so already, and the drop is final: nothing
			// is served or dropped over it again. The rest of its span is told with it, but for the
			// starts told already, so the end of the track names none of those starts again.
			for Dropped { span, ended, cause } in dropped {
				let mut named = rangemap::RangeSet::from_iter([span.clone()]);
				if self.answer.emits_range() {
					let record = self.track.record_mut();
					let untold = record.untold(span.start + 1..span.end);
					for gap in untold.iter() {
						record.tell(gap.clone(), Report::Final);
					}
					if !ended {
						named = untold;
						named.insert(span.start..span.start + 1);
					}
				}
				let hole = match cause {
					GroupDrop::Verdict(hole) => hole,
					GroupDrop::Unjudged(budget) => {
						if let Answer::Ranges(Ranges {
							delivery: Delivery::Unresolved { .. } | Delivery::Withheld { .. },
							held_narrowest,
							..
						}) = &mut self.answer
						{
							*held_narrowest = (*held_narrowest).min(budget);
							Hole::superseded()
						} else {
							Hole::stale(budget)
						}
					}
				};
				for run in named {
					self.buffer_hole(run, hole.clone(), writer)?;
				}
			}
			return Poll::Ready(Ok(ControlFlow::Continue(())));
		}

		// Most wakes are a group machine's frame or the writer's credit. Nothing the track
		// side parked on fired then, so it would park again: skip it rather than lock the
		// shared track state every subscriber of the track reads through.
		if Idle::parked(&self.idle, (), waiter) {
			return Poll::Pending;
		}
		let mut idle = Idle::start(&mut self.idle, waiter);
		let polled = idle.with_waiter(|waiter| self.poll_track(writer, waiter));
		idle.finish(&mut self.idle, (), polled.is_pending());
		polled
	}

	/// The track side of [`Self::poll_step`]: forward drops, resolve the start, and take the
	/// next group or boundary. Every wait here parks on the track subscriber.
	fn poll_track(
		&mut self,
		writer: &mut Writer<crate::transport::boxed::SendStream, Version>,
		waiter: &kio::Waiter,
	) -> Poll<Result<ControlFlow<()>, Error>> {
		self.waited_on_children = false;
		// Before any group is read, so none is judged by its max as the latest group alone.
		if !self.joining.is_empty() {
			self.keep_joined();
		}
		// A range placed since the groups in flight were ranked moves them at once, not on the
		// next edit: a live join waiting on its upstream's answer covered every group up to its
		// end meanwhile, and a stream backpressure stretches would keep its urgent rank.
		if !self.unplaced.is_empty() && self.track.placements() != self.placements {
			self.recover(Vec::new());
		}
		// Nor does a group in flight stop where a range placed since no longer has it stop.
		if self.place_frames() {
			return Poll::Ready(Ok(ControlFlow::Continue(())));
		}
		// A fresh live join has no placed window yet. Let the arrival read place it before
		// folding historical skips into the wire record, or an old sparse history can exhaust
		// the record's gap budget before the join's live contract narrows the scan.
		let defer_history = self.answer.has_unplaced_latest() && self.track.placements() == self.placements;
		let forwarded = match defer_history {
			true => false,
			false => self.poll_forward_drop(true, writer, waiter)?,
		};
		// Here too, as a group waiting for stream credit holds back the read that reports it.
		if let Some(err) = self.track.exceeded() {
			tracing::warn!(subscribe = self.ctx.id, track = %self.ctx.track_name, "subscription record exceeded its gap limit");
			return Poll::Ready(Err(err));
		}
		if self.skip_spanned(writer, waiter)? {
			return Poll::Ready(Ok(ControlFlow::Continue(())));
		}
		// Before the report reads them, so one placed any later in this step shows below.
		let placed = (self.answer.waiting() > 0).then(|| self.track.placements());
		if self.report_started(false, writer, waiter)? {
			return Poll::Ready(Ok(ControlFlow::Continue(())));
		}
		if forwarded && self.answer.is_unresolved() {
			return Poll::Ready(Ok(ControlFlow::Continue(())));
		}

		// Delivery resolves once the source says where its feed starts, or on lite-07 once one of
		// the SUBSCRIBE's ranges is placed. Lite-05/06 hold their first group until then; lite-07
		// serves its groups meanwhile, so a range waiting on its start holds back no other's.
		let unresolved = match &self.answer {
			Answer::Single(Single::Waiting { first: Some(_), .. }) => Some(true),
			Answer::Ranges(Ranges {
				delivery: Delivery::Unresolved { served: Some(_), .. },
				..
			}) => Some(false),
			_ => None,
		};
		if let Some(holding) = unresolved {
			// A pre-06 join that named no group is at the latest group: only a start the source
			// declared reaches below its first, not a fill of history this hop owes some reader.
			let polled = match self.requested.start().is_none() && !self.ctx.version.resolves_start() {
				true => self.track.poll_declared_start(waiter),
				false => self.track.poll_start(waiter),
			};
			let source = match polled {
				Poll::Ready(source) => Some(source),
				// Delivery starts at the floor, at or below where any range still unplaced starts,
				// so its answer later is never raised past its own start.
				Poll::Pending if self.places_any(waiter) => Some(Some(self.floor)),
				Poll::Pending => None,
			};
			match source {
				Some(source) => {
					self.start(source, writer)?;
					return Poll::Ready(Ok(ControlFlow::Continue(())));
				}
				None if holding => return Poll::Pending,
				None => {}
			}
		}
		if matches!(
			self.answer,
			Answer::Ranges(Ranges {
				delivery: Delivery::Unresolved { served: None, .. },
				..
			})
		) && self.resolve_empty(writer, waiter)?
		{
			return Poll::Ready(Ok(ControlFlow::Continue(())));
		}

		// One cursor drives the whole subscription: poll the cap-aware arrival read.
		self.ctx.steer_current();
		let emit_boundary = self.answer.emits_range() && !self.end_sent;
		// A group waiting for credit it cannot make room for must not hold back one that could:
		// the group ranked highest by the policy it would go out at now takes its place if it
		// outranks it, and the waiting one goes back to the cache unread. Nothing ranked lower
		// is handed out, so none holds back one ranked higher: the backlog waits in the cache,
		// which ages and evicts it. Behind a group that can make room, it waits there too.
		let admit = self.stuck();
		let polled = match poll_recv_next(&mut self.track, admit, emit_boundary, waiter) {
			// A relay's copy may have settled the range without learning where the track ends, which
			// lite-07 has no answer for: each group is named as it is given up.
			Poll::Ready(Ok(Recv::Finished))
				if self.ctx.version.has_ranges() && self.track.poll_finished(waiter).is_pending() =>
			{
				Poll::Pending
			}
			polled => polled,
		};
		// The read may have placed a range, which bounds the frames of the group it took.
		let restopped = self.place_frames();
		// A boundary or a skipped group leaves the next contender unexamined. Complete
		// the pass only on an empty read or when we actually take the new group.
		if polled.is_pending() {
			if admit == Admit::Best {
				self.gave_way = false;
			}
			let reranked = self.cursor.take_rerank();
			if reranked || forwarded || restopped {
				return Poll::Ready(Ok(ControlFlow::Continue(())));
			}
		}
		if let Poll::Ready(res) = polled {
			let recv = match res {
				Ok(recv) => recv,
				// A finished track owed history it could not recover: the groups in flight are whole,
				// so they drain as they do at a clean end, and the same error is read again after.
				Err(err) if self.track.lost_history(&err) && (!self.children.is_empty() || self.opening.is_some()) => {
					self.waited_on_children = !self.children.is_empty();
					return Poll::Pending;
				}
				Err(err) => return Poll::Ready(Err(err)),
			};
			match recv {
				Recv::Group(group) => {
					// Never a second stream for a key this subscription already accounted
					// for (served or dropped, stale or not): a group re-created after its DROP,
					// or handed out again by a route the front switched to, stays dropped, since
					// the subscriber settled it for good.
					let key = group.start;
					if self.answer.emits_range() && self.track.record_mut().told(key) {
						return Poll::Ready(Ok(ControlFlow::Continue(())));
					}
					let Some(group) = position_group(group, &self.frames, !self.ctx.version.has_ranges()) else {
						// Its head is gone with nothing upstream to fetch it from, and this
						// subscriber didn't ask for a partial group. Skip it rather than open
						// a stream that can only be reset; the next servable group resolves
						// the start.
						tracing::debug!(subscribe = self.ctx.id, track = %self.ctx.track_name, key, "skipping group with a missing head");
						let hole = Hole::Drop;
						match self.answer.is_unresolved() {
							true => self.hold_hole(key..key + 1, hole),
							false => {
								self.drop_range(key..key + 1, &hole, writer)?;
							}
						}
						return Poll::Ready(Ok(ControlFlow::Continue(())));
					};
					match &mut self.answer {
						Answer::Single(Single::Waiting { first, .. }) => {
							debug_assert!(first.is_none(), "a held group is resolved before the next");
							*first = Some(group);
						}
						Answer::Ranges(Ranges {
							delivery: Delivery::Unresolved { served, .. },
							..
						}) => {
							*served = Some(served.map_or(key, |served| served.min(key)));
							self.serve(group);
						}
						// A group a wider budget re-offers below the start starts delivery there.
						_ => {
							if self.drop_floor().is_some() {
								self.lower_from(key);
							}
							self.serve(group);
						}
					}
				}
				Recv::Boundary(mut end) => {
					// The track declared its exclusive final key. Forward it now,
					// even if trailing groups (below it) are still in flight, then
					// keep serving them until the live edge reaches the boundary.
					self.end_sent = true;
					// Lite-05/06 carry the name's datagrams on this subscription, keyed in the
					// groups' space: the end covers the highest datagram sent, everything above
					// the stream's own end is dropped, and no later datagram is sent. Keys below
					// that end stay open, since the stream's groups may be in flight.
					if let Some(datagrams) = self.datagrams.take() {
						let (combined, span) = datagrams.settle(end.group);
						end.group = combined;
						if let Some(span) = span {
							let hole = Hole::Drop;
							match self.answer.is_unresolved() {
								true => self.hold_hole(span, hole),
								false => {
									self.drop_range(span, &hole, writer)?;
								}
							}
						}
					}
					match &mut self.answer {
						Answer::Single(Single::Waiting { held_end, .. }) => *held_end = Some(end),
						_ => writer.buffer(&lite::SubscribeResponse::End(end))?,
					}
				}
				Recv::Finished => {
					let reranked = self.cursor.take_rerank();
					// A group waiting for credit is still in flight too. One whose open this pass
					// skipped to re-rank it gets that open now, since nothing is left to outrank it.
					if !self.children.is_empty() || self.opening.is_some() || self.handed().is_some() {
						// None of them reaches below its own start, so what lies below them all is final
						// already: a fetch an update added there waits on no group it never asked for.
						let sending = (self.children.iter().chain(&self.opening).map(|serve| serve.key))
							.chain(self.handed())
							.min();
						let final_below = self.ctx.version.has_ranges() && !self.awaits_upstream(waiter);
						// A verdict already reached goes out as what it is before the rest is not found.
						let dropped = final_below
							&& (self.poll_forward_drop(false, writer, waiter)?
								|| self.drop_unserved(sending, writer)?);
						if reranked || forwarded || dropped {
							return Poll::Ready(Ok(ControlFlow::Continue(())));
						}
						self.waited_on_children = !self.children.is_empty();
						return Poll::Pending;
					}
					// A verdict the read reached on its way to the end, such as a skip a copy it let
					// go of declared, goes out first: it is already answered, so no upstream wait
					// holds it back, and the drops below name not found only what is left.
					if self.poll_forward_drop(false, writer, waiter)? {
						return Poll::Ready(Ok(ControlFlow::Continue(())));
					}
					// An empty track's SUBSCRIBE_END at 0 answers every range on its own.
					// A relay waiting for an upstream START here would never see one.
					let end = if self.ctx.version.keeps_subscribe_open() {
						self.track.poll_finished(&kio::Waiter::noop()).map_ok(final_key)
					} else {
						Poll::Pending
					};
					if self.answer.is_unresolved()
						&& let Poll::Ready(Ok(0)) = end
					{
						self.answer_empty();
					}
					// A relay's copy places a range only as its upstream would, so one its upstream
					// has yet to answer may start below every group held: nothing it owes is final
					// until then.
					if !matches!(end, Poll::Ready(Ok(0))) && self.awaits_upstream(waiter) {
						return match forwarded {
							true => Poll::Ready(Ok(ControlFlow::Continue(()))),
							false => Poll::Pending,
						};
					}
					// The groups a range asks for before lite-07 are all accounted for, though the track
					// holds others, or a relay's copy never learned where it ends. The stream stays
					// open: a FIN would cut off an update raising the end to those groups, and says
					// the end is known. A start past the range says none of it exists.
					if !self.ctx.version.has_ranges()
						&& self.ctx.version.has_track_stream()
						&& let Some(end) = self.requested.end().filter(|end| *end > 0)
					{
						let fin = match self.track.poll_finished(waiter) {
							Poll::Ready(fin) => Some(final_key(fin?)),
							Poll::Pending => None,
						};
						match &self.answer {
							Answer::Single(Single::Waiting { .. }) if fin.is_none_or(|fin| end < fin) => {
								if self.track.poll_start(waiter).is_pending() {
									return Poll::Pending;
								}
								self.resolve(end, writer)?;
								return Poll::Ready(Ok(ControlFlow::Continue(())));
							}
							Answer::Single(Single::Started(from)) if fin.is_none_or(|_| *from >= end) => {
								return match forwarded {
									true => Poll::Ready(Ok(ControlFlow::Continue(()))),
									false => Poll::Pending,
								};
							}
							_ => {}
						}
					}
					// Lite-07 sends no FIN to say nothing was served, so name the start
					// before accounting for all unserved groups below a nonempty end.
					let mut answered = false;
					if self.answer.is_unresolved()
						&& let Poll::Ready(Ok(fin)) = end
					{
						self.resolve_held(self.floor, Some(fin), writer)?;
						answered = true;
					}
					// Nothing arrives to resolve a range still waiting on the live feed.
					let started = self.report_started(true, writer, waiter)?;
					let dropped = self.drop_unserved(None, writer)? || answered || started;
					if !self.ctx.version.keeps_subscribe_open() {
						// No group arrived to resolve the start, so the end goes out alone: nothing
						// was served.
						if let Answer::Single(Single::Waiting { held_end, .. }) = &mut self.answer
							&& let Some(end) = held_end.take()
						{
							writer.buffer(&lite::SubscribeResponse::End(end))?;
						}
						return Poll::Ready(Ok(ControlFlow::Break(())));
					}
					// Lite-07 leaves the stream open past SUBSCRIBE_END until the subscriber FINs:
					// once the subscriber has FINed (either upfront in one-shot mode or now), close
					// cleanly after any remaining drops flush.
					if !dropped {
						let watching_unended =
							!self.unended.is_empty() || !self.ctx.outcomes.unended.lock().unwrap().is_empty();
						if self.peer_fin && !watching_unended {
							return Poll::Ready(Ok(ControlFlow::Break(())));
						}
						return match forwarded {
							true => Poll::Ready(Ok(ControlFlow::Continue(()))),
							false => Poll::Pending,
						};
					}
				}
			}
			return Poll::Ready(Ok(ControlFlow::Continue(())));
		}

		// Receiving can queue a stale skip after the poll above found nothing, without a wake.
		// Its probe just judged the live edge, so this only collects what it queued.
		if self.poll_forward_drop(false, writer, waiter)? {
			return Poll::Ready(Ok(ControlFlow::Continue(())));
		}
		// Nor does it wake for a range it placed itself, such as a time start a route change raised
		// over groups already accounted for: answer that one now.
		if placed.is_some_and(|placed| placed != self.track.placements()) {
			return Poll::Ready(Ok(ControlFlow::Continue(())));
		}
		// A subscription none of whose groups can be served has no group to resolve
		// its start: answer it now, with the drops held for that start, so the subscriber
		// learns every group's fate without a FIN.
		if self.unservable() {
			self.resolve_held(self.floor, Some(self.floor), writer)?;
			// No group can resolve a range still waiting either, though one with no end still
			// waits to learn the live edge.
			self.report_started(self.bounded, writer, waiter)?;
			return Poll::Ready(Ok(ControlFlow::Continue(())));
		}
		// An open track may have only drops. Once the feed and edge are known, name
		// them after a proven start, without waiting for a group that may never come.
		let held = match &self.answer {
			Answer::Single(Single::Waiting {
				first: None, skipped, ..
			})
			| Answer::Ranges(Ranges {
				delivery: Delivery::Unresolved { served: None, skipped },
				..
			}) => !skipped.is_empty(),
			_ => false,
		};
		if held
			&& let Poll::Ready(source) = self.track.poll_start(waiter)
			&& self.largest(waiter) != lite::Edge::Unknown
		{
			// A copy placing each range upstream can vouch for history below its feed.
			let floor = if self.per_range(waiter) {
				self.floor
			} else {
				source.unwrap_or(self.floor)
			};
			if self.resolve_held(floor, None, writer)? {
				return Poll::Ready(Ok(ControlFlow::Continue(())));
			}
		}
		// One-shot bounded SUBSCRIBE (subscriber already FINed): close cleanly once every
		// range is answered, every group stream has drained, and every group is accounted for.
		if self.peer_fin && self.bounded {
			if !self.children.is_empty() {
				self.waited_on_children = true;
			} else if self.opening.is_none()
				&& self.handed().is_none()
				&& self.answer.waiting() == 0
				&& matches!(
					self.answer,
					Answer::Ranges(Ranges {
						delivery: Delivery::Answered { .. },
						..
					})
				) && self.track.told_covered(self.floor)
			{
				return Poll::Ready(Ok(ControlFlow::Break(())));
			}
		}
		Poll::Pending
	}

	/// Lite-07: whether a range still waiting has yet to be placed by this relay copy's
	/// upstream, which answers every range once the track ends. Registers `waiter` for the
	/// copy's placements.
	fn awaits_upstream(&mut self, waiter: &kio::Waiter) -> bool {
		if !self.per_range(waiter) {
			return false;
		}
		let Some(ranges) = self.answer.ranges() else {
			return false;
		};
		if ranges.waiting.is_empty() || self.track.poll_start(waiter).is_ready() {
			return false;
		}
		// Register before checking: the read may have placed another range since report_started.
		if ranges.delivery.from().is_some() {
			ranges.refresh(&mut self.track);
			if !ranges.due.is_empty() {
				waiter.waker().wake_by_ref();
				return true;
			}
			return ranges.waiting.len() > ranges.edge.len() + ranges.feed.len();
		}
		self.track
			.resolved_keys(ranges.waiting.keys().copied())
			.iter()
			.any(Option::is_none)
	}

	/// Lite-07, on a track that ended before its first group: its SUBSCRIBE_END at group 0
	/// answers every range, so none waits for a start, and nothing given up is owed.
	fn answer_empty(&mut self) {
		let Some(ranges) = self.answer.ranges() else {
			return;
		};
		ranges.waiting.clear();
		ranges.edge.clear();
		ranges.feed.clear();
		ranges.due.clear();
		ranges.oldest = 0;
		ranges.delivery = Delivery::Answered { from: 0 };
	}

	/// Whether a subscription still unanswered has given up every group its ranges name: a
	/// bounded one, or one whose ranges are all empty.
	fn unservable(&mut self) -> bool {
		let Answer::Ranges(Ranges {
			delivery: Delivery::Unresolved { served: None, skipped },
			..
		}) = &self.answer
		else {
			return false;
		};
		(self.bounded || self.requested.end() == Some(0))
			&& self.opening.is_none()
			&& self.track.covered(self.floor, skipped)
	}

	/// Hold `groups` given up as `hole` until delivery resolves, which names them then.
	fn hold_hole(&mut self, groups: Range<u64>, hole: Hole) {
		let asked = self.track.subscription().narrowest();
		match &mut self.answer {
			Answer::Single(Single::Waiting { skipped, .. }) => skipped.insert(groups, hole),
			Answer::Ranges(Ranges {
				delivery: Delivery::Unresolved { skipped, .. },
				held_narrowest,
				..
			}) => {
				*held_narrowest = (*held_narrowest).min(asked);
				skipped.insert(groups, hole);
			}
			_ => unreachable!("held only while delivery is unresolved"),
		}
	}

	/// Lite-05+ names a key as soon as this cursor gives it up; whether the step went to it.
	/// Before SUBSCRIBE_START there is no owed range yet, so the eventual start accounts
	/// for it instead, including ranges skipped while finding the first servable group.
	/// Without `probe`, only collects runs a read already gave up; see
	/// [`track::Subscriber::poll_queued_drop`].
	///
	/// Only a run that goes out on the wire takes the step, which the subscriber's credit paces,
	/// with the runs after it that continue it, up to [`QUIET_RUNS`] in one message: a join added
	/// or answered late gives up its history group by group, and a message each would send a
	/// burst that grows with it.
	/// Runs held for the start or withheld below it cost the wire nothing, so they are taken in
	/// bulk and leave the step to the group read once none is left, unless [`QUIET_RUNS`] of
	/// them used it up: a lite-05/06 live join reads from group 0, and over a key-sparse track
	/// (a lite-07 publisher's timestamp keys) every group and every gap below the join is a run
	/// of its own, which one step each would hold the first group behind, resolving the start
	/// below history the read has yet to pass, and then starve the live groups.
	fn poll_forward_drop(
		&mut self,
		probe: bool,
		writer: &mut Writer<crate::transport::boxed::SendStream, Version>,
		waiter: &kio::Waiter,
	) -> Result<bool, Error> {
		if !self.answer.emits_range() {
			return Ok(false);
		}
		if probe && self.name_track_start(writer)? {
			return Ok(true);
		}
		let mut taken = false;
		// The run this step names, told as it grew so the starts inside its span are not given up.
		let mut named = self.next_drop.take();
		for _ in 0..QUIET_RUNS {
			// The live edge is judged once a step; the rest are what that judgement gave up.
			let judged = probe && !taken;
			let polled = match judged {
				true => self.track.poll_drop(waiter),
				false => self.track.poll_queued_drop(waiter),
			};
			let Poll::Ready((mut range, hole)) = polled else {
				if named.is_some() {
					break;
				}
				// Every drop so far went out, so what bound them caps no later one.
				if let Answer::Ranges(ranges) = &mut self.answer
					&& judged && matches!(ranges.delivery, Delivery::Answered { .. })
				{
					ranges.held_narrowest = Duration::MAX;
				}
				return Ok(false);
			};
			taken = true;
			// Below where delivery starts, only a final run reaching up to it is named, as
			// [`Self::name_skipped`] names it at the join: one learned after the start resolved
			// still tells the subscriber the start's group has nothing before it. The rest stays
			// untold until a start lowered to it owes it, a stale one too, which a wider budget
			// may still serve.
			if let Some(floor) = self.drop_floor()
				&& range.start < floor
				&& (range.end < floor || hole.stale_budget().is_some())
			{
				self.track.untell(range.start..range.end.min(floor));
				range.start = floor.min(range.end);
			}
			// A later update cannot attach a verdict to a group given up without a finite Max Age.
			let hole = if self.ctx.version.has_ranges()
				&& matches!(hole, Hole::Old { max_age: None, .. })
				&& crate::track::max_of(self.track.subscription().narrowest()).is_none()
			{
				Hole::Drop
			} else {
				hole
			};
			match self.answer.is_unresolved() {
				_ if range.is_empty() => {}
				true => self.hold_hole(range, hole),
				false => {
					let range = self.tell_span(range, &hole, writer)?;
					match &mut named {
						None => named = Some((range, hole)),
						Some((run, same)) if run.end == range.start && *same == hole => run.end = range.end,
						Some(_) => {
							self.next_drop = Some((range, hole));
							break;
						}
					}
				}
			}
		}
		if let Some((run, hole)) = named {
			self.buffer_hole(run, hole, writer)?;
			return Ok(true);
		}
		Ok(taken)
	}

	/// Lite-07: skip the starts inside the span of each group whose stream failed before its
	/// GROUP_END but still accounts for it, once the group finishes whole: no other group starts
	/// inside its span, and the cache's hole walk passes over it, so nothing else would name them.
	/// Only the starts nothing named yet. Returns whether any was buffered.
	fn skip_unended(
		&mut self,
		writer: &mut Writer<crate::transport::boxed::SendStream, Version>,
		waiter: &kio::Waiter,
	) -> Result<bool, Error> {
		self.unended.append(&mut self.ctx.outcomes.unended.lock().unwrap());
		let mut skipped = false;
		let mut settled = false;
		let mut i = 0;
		while let Some((key, watch)) = self.unended.get(i) {
			let Poll::Ready(end) = watch.poll_end(waiter) else {
				i += 1;
				continue;
			};
			let key = *key;
			self.unended.swap_remove(i);
			settled = true;
			if let Some(end) = end
				&& key + 1 < end
			{
				skipped |= self.drop_range(key + 1..end, &Hole::Skip, writer)?;
			}
		}
		if settled {
			Idle::disarm(&mut self.idle);
		}
		Ok(skipped)
	}

	/// Lite-07: skip the starts a range placed at a position names strictly inside the span of a
	/// group held whole that no whole range covers. No GROUP_END on this subscription tells them,
	/// and the cache's hole walk passes over the span, so nothing else would: the range's
	/// SUBSCRIBE_START, and a one-shot SUBSCRIBE's close, would wait for the track to end.
	/// Registers `waiter` on an open candidate group's outcome so finishing it whole wakes this
	/// poll without a track-level write. Returns whether any was buffered.
	fn skip_spanned(
		&mut self,
		writer: &mut Writer<crate::transport::boxed::SendStream, Version>,
		waiter: &kio::Waiter,
	) -> Result<bool, Error> {
		if !self.answer.emits_range() || self.spanned_pending.is_empty() {
			return Ok(false);
		}
		let pending = std::mem::take(&mut self.spanned_pending);
		let mut skipped = false;
		for id in pending {
			let Some(&at) = self.requested.placed.get(&id) else {
				continue;
			};
			let Some(span) = self.track.poll_whole_around(at, waiter) else {
				self.spanned_pending.insert(id);
				continue;
			};
			// A range covering the group whole tells these starts with its GROUP_END;
			// a frame-limited slice ends with bare FIN and no GROUP_END.
			if self.track.holds_group(span.start) && end_of(&self.frames.stops, span.start).is_none() {
				self.spanned_covered.insert(id);
				continue;
			}
			let last = self.requested.ranges.get(&id).and_then(|range| range.end);
			let end = last.map_or(span.end, |last| span.end.min(last.saturating_add(1)));
			skipped |= self.drop_range(at..end, &Hole::Skip, writer)?;
		}
		Ok(skipped)
	}

	/// On lite-07, once delivery resolved at `from`, name what the wire has yet to hear of
	/// `[0, from)` when the track skipped all of it, as [`Self::name_skipped`] does at the join.
	/// A relay learns that skip from its upstream's subscribe stream, which can land after the
	/// first group's own stream resolved the join, and the cursor never yields it, since a join
	/// placed there starts its window at `from`. The skip is final, so naming it late contradicts
	/// nothing. Returns whether any was buffered.
	fn name_track_start(
		&mut self,
		writer: &mut Writer<crate::transport::boxed::SendStream, Version>,
	) -> Result<bool, Error> {
		let Some(from) = self
			.answer
			.from()
			.filter(|from| *from > 0 && self.ctx.version.has_skip())
		else {
			return Ok(false);
		};
		// The record first, which is local: once named, nothing below `from` is left untold, and only
		// then the track's runs, under its lock.
		if self.track.record().first_untold(0..from).is_none() || self.track.skipped_below(from) != from {
			return Ok(false);
		}
		while let Some(gap) = self.track.record().first_untold(0..from) {
			self.forward_range(gap, Hole::Skip, writer)?;
		}
		Ok(true)
	}

	/// Record `groups` as served, for [`Self::drop_unserved`]: a group's own start, or the
	/// span a whole group's GROUP_END accounted for.
	fn mark_served(&mut self, groups: Range<u64>) {
		if self.answer.emits_range() {
			self.track.record_mut().tell(groups, Report::Final);
		}
	}

	/// Forward a verdict the cursor reached on `range`, which its record already took in, so
	/// nothing went out over it. A drop takes in the rest of a whole group's span it reaches
	/// into. Returns whether any was buffered.
	pub(super) fn forward_range(
		&mut self,
		range: Range<u64>,
		hole: Hole,
		writer: &mut Writer<crate::transport::boxed::SendStream, Version>,
	) -> Result<bool, Error> {
		if !self.answer.emits_range() || range.is_empty() {
			return Ok(false);
		}
		let range = self.tell_span(range, &hole, writer)?;
		self.buffer_hole(range, hole, writer)?;
		Ok(true)
	}

	/// Tell a verdict on `range`, returning the run its message names: a drop takes in the rest of a
	/// whole group's span it reaches into, where no other group starts, up to any already told. What
	/// is left of the span past that goes out here.
	fn tell_span(
		&mut self,
		range: Range<u64>,
		hole: &Hole,
		writer: &mut Writer<crate::transport::boxed::SendStream, Version>,
	) -> Result<Range<u64>, Error> {
		let span = self.span(range.clone(), hole);
		let rest = self.track.record().first_untold(range.end..span.end);
		let end = rest
			.filter(|rest| rest.start == range.end)
			.map_or(range.end, |rest| rest.end);
		self.track.record_mut().tell(range.start..end, Report::Final);
		self.drop_range(end..span.end, hole, writer)?;
		Ok(range.start..end)
	}

	/// The starts giving up `range` as `hole` accounts for, told already or not.
	fn span(&self, range: Range<u64>, hole: &Hole) -> Range<u64> {
		match hole {
			Hole::Skip => range,
			Hole::Drop | Hole::Old { .. } => range.start..self.track.span_end(range.end),
		}
	}

	/// Give up, as `hole` says, whatever part of `range` this subscription has not been
	/// served or given up yet. Returns whether any was buffered.
	fn drop_range(
		&mut self,
		range: Range<u64>,
		hole: &Hole,
		writer: &mut Writer<crate::transport::boxed::SendStream, Version>,
	) -> Result<bool, Error> {
		if !self.answer.emits_range() || range.is_empty() {
			return Ok(false);
		}
		let gaps = self.track.record_mut().untold(range);
		for gap in gaps.iter() {
			self.track.record_mut().tell(gap.clone(), Report::Final);
			self.buffer_hole(gap.clone(), hole.clone(), writer)?;
		}
		Ok(!gaps.is_empty())
	}

	/// The message naming `groups` given up as `hole` (see [`lite::SubscribeResponse::given_up`]).
	/// An `OLD` drop with no verdict of its own names the narrowest `Max Age` its live ranges
	/// ask, and asked as each held drop was given up (see [`Ranges::held_narrowest`]), so only a reader no
	/// wider settles on it. With no finite `Max Age` among them, even a judged one is a drop,
	/// unless this hop's own cache ceiling judges its readers.
	fn hole(&mut self, groups: std::ops::Range<u64>, hole: &Hole) -> lite::SubscribeResponse {
		let asked = if matches!(hole, Hole::Old { .. }) {
			let held = match &self.answer {
				Answer::Ranges(ranges) => ranges.held_narrowest,
				_ => Duration::MAX,
			};
			let live = crate::track::max_of(self.track.subscription().narrowest().min(held));
			match hole.stale_budget() {
				Some(_) => live.or_else(|| self.track.ceiling()),
				None => live,
			}
		} else {
			None
		};
		// The last group can still abort after SUBSCRIBE_END. While it is
		// open, its arrival alone cannot establish a reusable age verdict for
		// earlier groups. Give them up only on this request.
		let asked = asked.filter(|_| {
			let Poll::Ready(Ok(end)) = self.track.poll_finished(&kio::Waiter::noop()) else {
				return true;
			};
			let last = final_key(end).checked_sub(1).filter(|key| *key >= groups.end);
			last.and_then(|key| self.track.peek_group(key))
				.is_none_or(|group| group.is_finished())
		});
		lite::SubscribeResponse::given_up(groups, hole, asked, self.ctx.version)
	}

	/// Send `groups` given up as `hole`, or hold it until a lite-07 subscription's first
	/// SUBSCRIBE_START.
	fn buffer_hole(
		&mut self,
		groups: Range<u64>,
		hole: Hole,
		writer: &mut Writer<crate::transport::boxed::SendStream, Version>,
	) -> Result<(), Error> {
		match &mut self.answer {
			// A group served before delivery resolved, whose stream failed: the start names it.
			Answer::Ranges(Ranges {
				delivery: Delivery::Unresolved { skipped: held, .. } | Delivery::Withheld { held, .. },
				held_narrowest,
				..
			}) => {
				let asked = self.track.subscription().narrowest();
				*held_narrowest = (*held_narrowest).min(asked);
				held.insert(groups, hole);
			}
			_ => writer.buffer(&self.hole(groups, &hole))?,
		}
		Ok(())
	}

	/// Send a lite-07 range's SUBSCRIBE_START, then whatever was withheld for the first one.
	fn buffer_start(
		&mut self,
		start: lite::SubscribeStart,
		writer: &mut Writer<crate::transport::boxed::SendStream, Version>,
	) -> Result<(), Error> {
		writer.buffer(&lite::SubscribeResponse::Start(start.clone()))?;
		let Some(ranges) = self.answer.ranges() else {
			return Ok(());
		};
		if let Some(at) = start.start {
			ranges.earliest = Some(ranges.earliest.map_or(at, |first| first.min(at)));
		}
		ranges.retire(start.id);
		let held = match &mut ranges.delivery {
			Delivery::Withheld { from, held } => {
				let held = std::mem::take(held);
				ranges.delivery = Delivery::Answered { from: *from };
				held
			}
			_ => return Ok(()),
		};
		// Empty while delivery resolves, whose own held drops go out after its starts.
		if held.is_empty() {
			return Ok(());
		}
		for (groups, hole) in held {
			writer.buffer(&self.hole(groups, &hole))?;
		}
		Ok(())
	}

	/// Name every key from the start to the end that this subscription never got. The
	/// track has ended, so none of them will be served now: groups the cursor passed over
	/// (stale, or missing their head), and gaps the publisher never declared skipped. Only
	/// those before `below`, the first group still being sent, if any.
	///
	/// Returns whether any drop was buffered.
	fn drop_unserved(
		&mut self,
		below: Option<u64>,
		writer: &mut Writer<crate::transport::boxed::SendStream, Version>,
	) -> Result<bool, Error> {
		let Some(start) = self.answer.from() else {
			// Without a SUBSCRIBE_START the subscriber owes itself no group (see
			// `SubStream::owed`), so there is nothing to drop.
			return Ok(false);
		};
		let Poll::Ready(Ok(fin)) = self.track.poll_finished(&kio::Waiter::noop()) else {
			// A track closed without a final key sent no SUBSCRIBE_END, so the subscriber
			// owes itself no range either.
			return Ok(false);
		};
		// A cap below the end bounds what the subscriber is owed, as on its side.
		let fin = final_key(fin);
		// Only the groups the ranges name: one between disjoint ranges is not owed, and
		// naming it would keep a later update widening over it from delivering it.
		let end = self.track.subscription().end().map_or(fin, |end| end.min(fin));
		let end = below.map_or(end, |below| end.min(below));
		// A key the publisher declared skipped went out as a skip already; one it never
		// declared might have existed, so it is not found.
		let hole = Hole::Drop;
		let mut dropped = false;
		let start = self
			.answer
			.ranges()
			.and_then(|ranges| ranges.earliest)
			.map_or(start, |first| start.min(first));
		for run in self.track.runs_in_range(start, end) {
			dropped |= self.drop_range(run, &hole, writer)?;
		}
		Ok(dropped)
	}
}

impl TrackRun {
	/// Where each of the SUBSCRIBE's ranges still waiting for its answer starts once delivery
	/// starts at `start`, by Range ID: `None` for one with no group there, and absent for one
	/// still waiting to resolve, whose answer [`Self::report_started`] sends once it does.
	fn starts(&mut self, start: u64, ids: impl std::ops::RangeBounds<u64>) -> Vec<(u64, Option<u64>)> {
		let Some(ranges) = self.answer.ranges() else {
			return Vec::new();
		};
		let asked: Vec<_> = ranges.waiting.range(ids).map(|(&id, &asked)| (id, asked)).collect();
		let ids: Vec<u64> = asked.iter().map(|(id, _)| *id).collect();
		let resolved = self.track.resolved_keys(ids.iter().copied());
		let unresolved: Vec<u64> = (ids.iter().zip(&resolved))
			.filter(|(_, resolved)| resolved.is_none())
			.map(|(id, _)| *id)
			.collect();
		let mut waiting = unresolved
			.iter()
			.copied()
			.zip(self.track.waiting_keys(unresolved.iter().copied()));
		let waiter = kio::Waiter::noop();
		let placer = self.placer(&waiter);
		let mut starts = Vec::new();
		for ((id, asked), resolved) in asked.into_iter().zip(resolved) {
			let at = match resolved {
				// As a range an update adds starts (see [`Self::report_started`]).
				Some(resolved) => {
					let delivery = DeliveryStart::Resolving(start);
					match asked.start(&mut self.track, placer, &resolved, delivery, false, &waiter) {
						Poll::Ready(at) => at,
						Poll::Pending => continue,
					}
				}
				// A time start still waiting at or below the floor, as an update before the start
				// leaves one: whichever group contains it is out of range, so the range starts
				// where delivery does, the answer placing it would give.
				None => match waiting.find(|(key, _)| *key == id).and_then(|(_, waits)| waits) {
					Some((time, end)) if time <= self.floor => end.is_none_or(|end| end > start).then_some(start),
					_ => continue,
				},
			};
			starts.push((id, at));
		}
		starts
	}

	/// Lite-07: whether the track is a relay's copy that places each range only where its
	/// upstream would, from that upstream's answer for it or groups proving it, so a range it
	/// placed waits on no other. A copy that places ranges from whatever groups it holds, or a
	/// local track, waits for where its whole feed starts.
	fn per_range(&mut self, waiter: &kio::Waiter) -> bool {
		self.ctx.version.has_ranges() && self.track.places_as_upstream(waiter)
	}

	/// What places a range on the copy this run reads. Polls where a copy placing ranges as its
	/// upstream does (see [`Self::per_range`]) starts its feed, registering `waiter`.
	fn placer(&mut self, waiter: &kio::Waiter) -> Placer {
		match self.per_range(waiter) {
			true => Placer::Upstream(self.track.poll_start(waiter)),
			false if self.track.reads_source(waiter) => Placer::Source,
			false => Placer::Held,
		}
	}

	/// While the source has yet to say where its whole feed starts: whether a range still
	/// unanswered, one the SUBSCRIBE carried or an update added since, names a group the
	/// copy placed as its upstream answered (see [`Self::per_range`]), so [`Self::resolve`]
	/// answers it now rather than wait on a live join or older history upstream still places.
	/// Registers `waiter` for the copy's placements and the feed going live.
	fn places_any(&mut self, waiter: &kio::Waiter) -> bool {
		if !self.per_range(waiter) {
			return false;
		}
		let known = self.largest(waiter) != lite::Edge::Unknown;
		let Some(ranges) = self.answer.ranges() else {
			return false;
		};
		let asked: Vec<(u64, Unstarted)> = ranges.waiting().collect();
		let resolved = self.track.resolved_keys(asked.iter().map(|(id, _)| *id));
		(asked.iter().zip(resolved))
			.any(|((_, asked), resolved)| resolved.is_some_and(|resolved| resolved.floored) && (known || !asked.live))
	}

	/// What this hop knows of the track's largest position: only what its live feed says, so a
	/// relay's copy that its route has yet to answer with the edge knows nothing, whatever its
	/// cache holds or wherever it ends (see [`track::Subscriber::vouches_edge`]). A peer holding
	/// more than this names takes the track for another one.
	/// A relay can hold just the first group of a backlog its source already answered past, so
	/// the source's largest says where the live feed is. Registers `waiter` for the feed going
	/// live.
	fn largest(&mut self, waiter: &kio::Waiter) -> lite::Edge {
		let Poll::Ready(live) = self.track.poll_live(waiter) else {
			return lite::Edge::Unknown;
		};
		if !self.track.vouches_edge(waiter) {
			return lite::Edge::Unknown;
		}
		match live.max(self.track.peek_largest()) {
			Some(position) => lite::Edge::Largest(lite::Largest {
				position,
				ended: self.track.largest_finished(position),
			}),
			None => lite::Edge::Empty,
		}
	}

	/// What a range following the edge is answered with once the track finished and `known`,
	/// [`Self::largest`], is still unknown: what this hop holds, since nothing more arrives to
	/// tell it and only such a range must be told an edge. Any other is answered `known`.
	fn settled_largest(&mut self, known: lite::Edge, waiter: &kio::Waiter) -> lite::Edge {
		match (known, self.track.peek_largest()) {
			(lite::Edge::Unknown, Some(position)) => lite::Edge::Largest(lite::Largest {
				position,
				ended: self.track.largest_finished(position),
			}),
			(lite::Edge::Unknown, None) if self.track.knows_edge(waiter) => lite::Edge::Empty,
			_ => known,
		}
	}

	/// Resolve delivery from the first group out, `source` being where the source's feed
	/// starts, raised to this cursor's floor; see [`track::Subscriber::delivery_start`]. Lite-05/06
	/// serve their held first group then; lite-07 already served its groups, and resolves from
	/// the lowest.
	///
	/// A relay caches groups in upstream arrival order, and a newer group's stream can
	/// beat an older one, so the first group here need not be the oldest the source
	/// serves.
	pub(super) fn start(
		&mut self,
		source: Option<u64>,
		writer: &mut Writer<crate::transport::boxed::SendStream, Version>,
	) -> Result<(), Error> {
		// Before lite-07 a live join with a bounded budget owes nothing that budget does not still
		// read: it starts at the lowest group this read holds unread, never at where a relay's
		// copy started its feed, which may be long ago and would owe every drop above, two per
		// group on a key-sparse track (a lite-07 publisher's timestamp keys). A group arriving
		// below later still lowers the start as it is served (see [`Self::lower_from`]). An
		// unbounded join reads all the copy vouches for, so the feed start stands and the copy
		// fills what it evicted.
		let bounded = self.track.subscription().widest() != Duration::MAX;
		let source = source.filter(|_| !(bounded && self.live_join()));
		let (first, held, skipped) = match &mut self.answer {
			Answer::Single(Single::Waiting { first, skipped, .. }) => {
				let group = first.take().expect("a held group");
				(group.start, Some(group), &*skipped)
			}
			Answer::Ranges(Ranges {
				delivery: Delivery::Unresolved {
					served: Some(served),
					skipped,
				},
				..
			}) => (*served, None, &*skipped),
			_ => unreachable!("a start resolves once, from a group"),
		};
		// A group given up, or held and not servable, cannot be where the feed starts.
		let start = self.track.delivery_start(track::Opening {
			first,
			source,
			given_up: skipped,
			serves: &|held| servable(held, &self.frames),
		});
		self.resolve(start, writer)?;
		let Some(group) = held else {
			return Ok(());
		};
		// SUBSCRIBE_START names where delivery starts. Groups already skipped between
		// the requested floor and this group are not served. A later group at or above an
		// explicit floor, still inside the subscriber's max age, is delivered, so the cursor
		// stays at that floor.
		//
		// A pre-06 subscription that named no group is the exception: those drafts define an
		// absent Group Start as the latest group, and the resolved start becomes the
		// floor. Lite-06 encodes a floor of group 0 as 0, which decodes as no named floor;
		// that 0 is group 0, so it is not pinned. Raised, not assigned: an update that
		// landed while the group was held may already have raised it past.
		if self.requested.start().is_none() && !self.ctx.version.resolves_start() {
			self.raise_floor(start);
		}
		self.serve(group);
		Ok(())
	}

	/// Resolve a start no group resolved: the lowest range start the cursor resolves, `floor` once
	/// every range is placed with no group there, or the explicit pre-07 floor. Without any, wait
	/// unless the caller supplies a fallback.
	/// As in [`Self::start`], never start above a group lite-07 already served.
	fn resolve_held(
		&mut self,
		floor: u64,
		fallback: Option<u64>,
		writer: &mut Writer<crate::transport::boxed::SendStream, Version>,
	) -> Result<bool, Error> {
		// An update may have replaced every initial range before the first answer.
		let start = match self.ctx.version.has_ranges() {
			true => {
				let starts = self.starts(floor, ..);
				// An unplaced range could start below every one answered now.
				let every = starts.len() == self.answer.waiting();
				let partial = fallback.is_none() && !every;
				// Every range placed with no group there is an answer too, which no group follows.
				let empty = every && !starts.is_empty();
				match starts.into_iter().filter_map(|(_, start)| start).min() {
					Some(start) if !partial => Some(start),
					Some(_) => Some(floor),
					None => empty.then_some(floor),
				}
			}
			false => self.requested.start().map(|start| start.max(floor)),
		};
		let Some(start) = start.or(fallback) else {
			return Ok(false);
		};
		let served = match &self.answer {
			Answer::Ranges(Ranges {
				delivery: Delivery::Unresolved { served, .. },
				..
			}) => *served,
			_ => None,
		};
		self.resolve(served.map_or(start, |served| served.min(start)), writer)?;
		Ok(true)
	}

	/// Lite-07, on a track known to have no group yet: answer each range starting at the oldest
	/// group at once, since every group the track produces is owed, so the subscriber learns
	/// the track is empty rather than wait on a group. A time start above the floor, or a live
	/// join, waits for a group to place it: a join on an empty track starts at the first group
	/// produced, which a lower one produced later does not precede. One at or below the floor
	/// starts where delivery does (see [`Self::starts`]). Returns whether any was answered.
	fn resolve_empty(
		&mut self,
		writer: &mut Writer<crate::transport::boxed::SendStream, Version>,
		waiter: &kio::Waiter,
	) -> Result<bool, Error> {
		if self.answer.ranges().is_none_or(|ranges| ranges.oldest == 0) {
			return Ok(false);
		}
		// A track that ended before its first group is answered by its end alone.
		if self.largest(waiter) != lite::Edge::Empty || self.track.poll_finished(&kio::Waiter::noop()).is_ready() {
			return Ok(false);
		}
		let Some(ranges) = self.answer.ranges() else {
			return Ok(false);
		};
		let oldest: Vec<u64> = (ranges.waiting())
			.filter(|(_, asked)| asked.oldest)
			.map(|(id, _)| id)
			.collect();
		self.resolve(0, writer)?;
		for id in oldest {
			// Answered with delivery, or retired by nothing since: still waiting, it starts here.
			if self.answer.ranges().is_some_and(|ranges| ranges.asked(id).is_some()) {
				self.buffer_start(
					lite::SubscribeStart {
						id,
						start: Some(0),
						largest: lite::Edge::Empty,
					},
					writer,
				)?;
			}
		}
		Ok(true)
	}

	/// Resolve delivery at `start`, then name the groups given up above it while it was held
	/// back. Before lite-07 the one SUBSCRIBE_START answers the subscription. On lite-07 each
	/// range resolved there is answered now; one still waiting, or one following the live edge
	/// before this hop knows where it is, is answered later (see [`Self::report_started`]), and
	/// the drops given up meanwhile wait for the first answer. The only way out of an unresolved
	/// delivery, so no start leaves its held drops unsent.
	fn resolve(
		&mut self,
		start: u64,
		writer: &mut Writer<crate::transport::boxed::SendStream, Version>,
	) -> Result<(), Error> {
		let skipped = match &mut self.answer {
			Answer::Single(single) => {
				let Single::Waiting {
					first,
					skipped,
					held_end,
				} = std::mem::replace(single, Single::Started(start))
				else {
					unreachable!("resolved once");
				};
				debug_assert!(first.is_none(), "a held group is taken before it resolves");
				// Only groups: the subscriber derives the start frame from its own request
				// (see `lite::SubscribeStart`).
				writer.buffer(&lite::SubscribeResponse::Start(lite::SubscribeStart {
					id: 0,
					start: Some(start),
					largest: lite::Edge::Unknown,
				}))?;
				self.name_skipped(start, skipped, writer)?;
				// An end declared while this start was held follows it.
				if let Some(end) = held_end {
					writer.buffer(&lite::SubscribeResponse::End(end))?;
				}
				return Ok(());
			}
			Answer::Ranges(ranges) => {
				let held = Delivery::Withheld {
					from: start,
					held: RangeMap::new(),
				};
				match std::mem::replace(&mut ranges.delivery, held) {
					Delivery::Unresolved { skipped, .. } => skipped,
					_ => unreachable!("resolved once"),
				}
			}
			Answer::Legacy => unreachable!("lite-03/04 report no start"),
		};
		let largest = self.largest(&kio::Waiter::noop());
		let mut lowest = start;
		for (id, at) in self.starts(start, ..self.initial) {
			let asked = self
				.answer
				.ranges()
				.and_then(|ranges| ranges.asked(id))
				.expect("waiting");
			if asked.live && largest == lite::Edge::Unknown {
				continue;
			}
			// A range answered below where delivery starts, a live join placed there or one placed
			// as the source or upstream does, moves delivery down to it.
			if !asked.history() {
				lowest = at.map_or(lowest, |at| lowest.min(at));
			}
			self.buffer_start(lite::SubscribeStart { id, start: at, largest }, writer)?;
		}
		if let Some(ranges) = self.answer.ranges() {
			ranges.delivery.lower(lowest);
		}
		// A range an update added before this start is answered with it, before the drops
		// below, which a subscriber reads only once a range has started.
		self.report_started(false, writer, &kio::Waiter::noop())?;
		let from = self.answer.from().expect("resolved above");
		self.name_skipped(from, skipped, writer)?;
		Ok(())
	}

	/// Name the runs in `skipped`, given up before delivery resolved at `start`, as they would
	/// have been after it: the subscriber owes itself everything from the start, so a run given
	/// up above it is named, while below it nothing is owed. The final runs reaching up to it
	/// unbroken are named all the same, so a reader filling below the start (a relay whose reader
	/// reaches lower) learns nothing there exists. The rest, past a stale run, a group still held,
	/// or a key nothing gave up, stay untold: naming them would send every gap in the track's
	/// history, as a lite-06 track keyed by timestamp holds one per group. An update that asks
	/// below the start names them then, and a wider budget may still serve a stale one. On
	/// lite-07, whose ranges bound what a stale verdict was judged within, a run stale under the
	/// track's own freshness bound is final all the same, since no budget reaches past that bound:
	/// a relay reading from the oldest group would otherwise wait on it forever. Earlier drafts
	/// name a drop with no range, which a capped read could still serve, so they stop there.
	///
	/// On lite-07, a skip run from 0 ending where those runs reach is named with them though
	/// this subscription never scanned it: a live join placed at a track's first group starts its
	/// window there, below which the append skipped everything, and a reader tells the track's
	/// first packet only from that skip. Earlier drafts carry a skip as a drop, which proves
	/// nothing.
	fn name_skipped(
		&mut self,
		start: u64,
		mut skipped: RangeMap<u64, Hole>,
		writer: &mut Writer<crate::transport::boxed::SendStream, Version>,
	) -> Result<(), Error> {
		let bound = self
			.ctx
			.version
			.has_ranges()
			.then(|| self.track.max_age_bound())
			.flatten();
		let final_stale = |budget: Duration| bound.is_some_and(|bound| budget >= bound);
		let mut reach = start;
		for (range, hole) in skipped.iter().rev() {
			if range.start >= reach {
				continue;
			}
			if range.end < reach || hole.stale_budget().is_some_and(|budget| !final_stale(budget)) {
				break;
			}
			reach = range.start;
		}
		if self.ctx.version.has_skip() && reach > 0 && self.track.skipped_below(reach) == reach {
			skipped.insert(0..reach, Hole::Skip);
			reach = 0;
		}
		// On lite-07, a subscription can also name history ranges and placed live joins from below
		// `reach`, whose groups were already given up before delivery resolved: forward their drops
		// too so the subscriber settles those ranges with the same verdict as a direct reader.
		let mut send = rangemap::RangeSet::new();
		send.insert(reach..u64::MAX);
		if self.ctx.version.has_ranges() && !skipped.is_empty() {
			// Before pinning, a bounded time range still names the requested time,
			// but its answer owes skips from the preceding End.
			let resolved = self.track.resolved_keys(self.requested.ranges.keys().copied());
			for ((id, range), placed) in self.requested.ranges.iter().zip(resolved) {
				let from = match range.start {
					track::Start::Time(from) => from,
					// A placed live join owes what its max age expired from there, as old.
					_ => match self.requested.placed.get(id) {
						Some(&at) => at,
						None => continue,
					},
				};
				let from = placed
					.filter(|p| range.end.is_some() && p.floored)
					.map_or(from, |p| p.start);
				let to = range.end.map_or(u64::MAX, |end| end.saturating_add(1));
				if from < to {
					send.insert(from..to);
				}
			}
		}
		// Below reach they stay untold: a start lowered to them owes them (see
		// [`Self::lower_from`]), and otherwise only a rescan names them again.
		//
		// A live join starts at the oldest group held, so this can be the track's whole history. A
		// drop names the rest of a whole group's span, so the skip of the starts inside it is not
		// named again, and neighbours share a message rather than sending one each.
		let mut named = RangeMap::new();
		let mut told = 0;
		for (range, hole) in skipped.iter() {
			for below in send.gaps(range) {
				self.track.untell(below);
			}
			for part in send.overlapping(range) {
				let part = part.start.max(range.start).max(told)..part.end.min(range.end);
				if part.is_empty() {
					continue;
				}
				// The record holds what is still to be named here as told, so only `told` bounds it.
				let part = self.span(part, hole);
				told = part.end;
				named.insert(part, hole.clone());
			}
		}
		for (range, hole) in named {
			self.track.record_mut().tell(range.clone(), Report::Final);
			self.buffer_hole(range, hole, writer)?;
		}
		Ok(())
	}

	/// Open a group machine for `group`, which waits for stream credit. The cursor hands it
	/// out past a group already waiting only if it outranks that one, which gives way.
	fn serve(&mut self, group: group::Consumer) {
		let key = group.start;
		let frame_start = group.index();
		self.mark_served(key..key + 1);
		let claim = match (self.handover.as_ref()).map(|handover| handover.take(key, frame_start, &group)) {
			None | Some(Turn::Apart) => None,
			Some(Turn::Ours(claim)) => Some(claim),
			Some(Turn::Theirs) => return self.hold(),
			Some(Turn::Sent { end }) => return self.mark_served(span(key, end)),
		};
		tracing::debug!(subscribe = self.ctx.id, track = %self.ctx.track_name, key, "serving group");
		self.give_way();
		self.open(group, frame_start, claim);
	}

	/// The lowest group left to a stream another subscription still sends.
	fn handed(&self) -> Option<u64> {
		self.handover.as_ref()?.counting()
	}

	/// Keep the groups whose served mark may still be taken back out of the record's fold: the
	/// one waiting for stream credit, and those another subscription still sends.
	fn hold(&mut self) {
		let opening = self.opening.as_ref().map(|opening| opening.key);
		self.track.hold(opening.into_iter().chain(self.handed()).min());
	}

	/// Take in how the groups left to another subscription went, sending those it didn't.
	fn settle_handed(&mut self, waiter: &kio::Waiter) {
		let Some(handover) = self.handover.clone() else {
			return;
		};
		while let Poll::Ready((key, settled)) = handover.poll_settled(waiter) {
			match settled {
				Ok(end) => self.mark_served(span(key, end)),
				Err(()) => {
					self.track.record_mut().untell(key..key + 1);
					self.track.give_back(key);
				}
			}
			self.hold();
			Idle::disarm(&mut self.idle);
		}
	}

	/// Once its stream ended: the groups another subscription counts on, still being read, and the
	/// track they are read from, asked for nothing else. `None` when no other does.
	pub(super) fn into_counted(mut self) -> Option<(SendCell<kio::Tasks<Box<GroupServe>>>, track::Subscriber)> {
		if !self.handover.as_ref()?.end() {
			return None;
		}
		let groups = (self.children.iter())
			.filter(|serve| serve.wanted())
			.map(|serve| crate::track::Range::from(crate::track::Start::Time(serve.key)).with_end(serve.key));
		let subscription = self.track.subscription().with_ranges(groups);
		// A track that ended feeds nothing more.
		let _ = self.track.restate(subscription);
		Some((self.children, self.track))
	}

	/// Refresh the waiting rank before the open, even on a pass that would otherwise park.
	fn rerank(&mut self, waiter: &kio::Waiter) {
		if self.opening.as_mut().is_some_and(|opening| opening.poll_rank(waiter)) {
			self.cursor.rerank();
			Idle::disarm(&mut self.idle);
		}
	}

	/// What the cursor may read given whether the waiting group is stuck. A finished
	/// stream awaiting acknowledgement cannot be taken over, so it has no vote.
	pub(super) fn stuck(&self) -> Admit {
		let held = self
			.children
			.iter()
			.filter(|serve| serve.serving())
			.map(|serve| serve.rank());
		self.cursor.admit(
			self.opening.as_ref().map(|serve| (serve.key, serve.rank())),
			held,
			self.gave_way || self.ctx.steer_seen.mixed,
		)
	}

	/// The live ranges covering the group at `key`, for the policy it goes out at; none when
	/// no range carries a policy of its own, so the subscription's applies.
	pub(super) fn covering(&mut self, key: u64) -> Membership {
		let mut members = Membership::default();
		if !self.steerings.ranges.is_empty() {
			self.track
				.coverage(self.steerings.ranges.keys().copied(), |id, groups, unplaced| {
					if unplaced {
						// Older streams still need the transition from their earlier coverage.
						self.unplaced.entry(id).or_insert_with(|| groups.clone());
					}
					if groups.is_some_and(|groups| groups.contains(&key)) {
						members.set(id, self.steerings.ranges.get(&id).copied());
					}
				});
			members.publish();
		}
		members
	}

	/// Take the group waiting for stream credit out of line, for one that outranks it, and give
	/// it back to the cache unread: congestion never gives up a group a range still wants. The
	/// cursor hands it out again while it is cached and wanted, and its budget and the cache
	/// account for it as for any group never handed out. At most one group per subscription
	/// waits for credit.
	pub(super) fn give_way(&mut self) {
		let Some(waiting) = self.cursor.take(&mut self.opening) else {
			return;
		};
		let key = waiting.key;
		tracing::debug!(subscribe = self.ctx.id, track = %self.ctx.track_name, key, "giving way to a higher-ranked group");
		self.gave_way = true;
		if self.answer.emits_range() {
			debug_assert!(!self.track.record().folded(key), "a held group stays above the fold");
			self.track.record_mut().untell(key..key + 1);
		}
		self.track.give_back(key);
		self.hold();
		// Keep the reader counted until the cursor has taken back its pacing obligation.
		waiting.give_way();
	}

	/// Open a group machine streaming `group` from `frame_start`, which waits for stream
	/// credit before the cursor hands out another.
	pub(super) fn open(&mut self, group: group::Consumer, frame_start: u64, claim: Option<Claim>) {
		let key = group.start;
		let end = self.frames.end(key);

		// Use the latest steer for new groups so SUBSCRIBE_UPDATE applies to them too.
		self.ctx.steer_current();
		let covers = self.covering(key);
		let (policy, _) = self.ctx.steer_seen.serving(&covers.frontier, None);
		let rank = self.ctx.rank(key, policy);
		let mut ctx = self.ctx.group_context();
		ctx.groups = self.groups.clone();
		debug_assert!(self.opening.is_none(), "one group waits for stream credit at a time");
		let serve = Box::new(GroupServe::new(ctx, key, frame_start, end, rank, group, claim));
		self.opening = Some(serve.covered_by(covers));
		// Held out of the record's fold, so giving way can take back its served mark.
		self.hold();
	}
}

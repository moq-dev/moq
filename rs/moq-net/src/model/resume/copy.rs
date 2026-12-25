use super::*;

/// The time start of `range` that a copy asked from `floor` raised to it, if any: that copy's
/// resolution says nothing of which group holds it, which only a copy asked from below it
/// places. Mirrors the JS `raised`.
pub(super) fn raised(range: &track::Range, floor: Option<u64>) -> Option<u64> {
	match (floor, range.start) {
		(Some(floor), track::Start::Time(time)) if time < floor => Some(time),
		_ => None,
	}
}

/// Whether `copy` lost its route, so an error read from it is no verdict on what it carried.
/// A terminal track verdict, unlike a delivery failure, still judges its content.
pub(super) fn copy_failed(copy: &track::Consumer) -> bool {
	matches!(copy.poll_complete(&kio::Waiter::noop()), Poll::Ready(Err(err)) if err.retryable())
}

/// Whether the copy's route failed, even after its declared end settled, which ends its readers
/// cleanly: a group it closed short may hold more on the route replacing it. Only a session
/// ending counts then: a subscription reset alone leaves the route serving, and nothing
/// replaces it. Mirrors the JS `routeLost`.
pub(super) fn route_lost(copy: &track::Consumer) -> bool {
	copy_failed(copy) || copy.aborted().is_some_and(|err| err.closing())
}

/// Whether the copy's route finished the track and still answers. While no other route serves,
/// that makes its word on each group final: every route serves what one publisher wrote, and the
/// publisher is done. Waiting for a route only staged instead can last as long as a dead session
/// goes unnoticed. Mirrors the JS `copyFinished`.
pub(super) fn copy_finished(copy: &track::Consumer, waiter: &kio::Waiter) -> bool {
	matches!(copy.poll_complete(waiter), Poll::Ready(Ok(_))) && !route_lost(copy)
}

/// A route's copy, as one reader reads it.
pub(super) struct Copy {
	pub(super) generation: u64,
	pub(super) harvest: Arc<Harvest>,
	pub(super) track: track::Consumer,
	pub(super) sub: Sub,
	/// Where the subscription was asked to start, so demand updates never ask for less.
	pub(super) floor: Option<u64>,
	/// Where the reader's live joins started, if an earlier copy knew when this one was asked.
	pub(super) joined: Option<u64>,
	/// A backfill asked from at or below a range's time start under the serving copy's resume
	/// point: its floor is where it was asked from, not a resume point of its own, so the group
	/// holding that time, which may lie under it, is read. A backfill of gaps alone owes
	/// nothing under its floor.
	pub(super) backfill: bool,
	/// Asked only for groups under the serving copy's resume point. They come as fills under
	/// where the track's live feed starts, which [`track::Consumer::may_land`] never waits
	/// for, so the reader waits for what only they may deliver until its own subscription
	/// accounts for it, it fails, or the reader's budget passes.
	pub(super) fills: bool,
	/// The frames of the group at `floor` the reader already held when this copy was asked,
	/// so it asks for that group from the next frame; see [`Reader::resume_at`].
	pub(super) resume: Option<Position>,
	/// The reader's ranges resolved, by the reader's key, so clamping never widens one: as
	/// the serving copy had them when this one was subscribed, until this one answers. A
	/// range left out is not resolved. The copy's own subscription keys each range as the
	/// reader does, so a change to the reader's ranges reaches it as an edit of those alone.
	pub(super) resolved: BTreeMap<u64, Resolved>,
	/// Replaced by a newer route.
	pub(super) replaced: bool,
	/// Capped when replaced, at the boundary the copy replacing it starts at, or for a
	/// backfill at the groups it fills: nothing past this group is taken from it or asked of
	/// it. Unset while it serves.
	pub(super) until: Option<Option<u64>>,
	/// The frame of the group at `until` the copy replacing it resumes at, which its wire
	/// subscription stops before, so the two send none of the group twice; see
	/// [`Subscription::cap`]. `None` asks the group whole.
	pub(super) cap: Option<Position>,
	/// The group channel ran out: cleanly with how many groups had arrived on the copy by
	/// then, since one arriving later is still in flight below its end, which a read still
	/// open takes.
	pub(super) done: Option<Result<usize>>,
	/// When the budget for every group under the cap started where the serving copy holds no
	/// newer group to judge it by: once that copy drained, or for a backfill, when it was asked.
	/// Otherwise the serving copy's groups judge it; see [`Self::expired`].
	pub(super) since: Option<Instant>,
	/// Held by every group handed out from this copy, so a replaced copy stays subscribed
	/// while one is still read from it.
	pub(super) lease: Arc<()>,
	/// Whether it may still deliver a group the reader lacks, as [`Reader::let_go`] last
	/// judged: a drop under its bound waits for it.
	pub(super) feeds: bool,
	/// The groups [`Reader::backfill_gaps`] left it to drain that the reader still lacks, each
	/// one it held then: once one no longer drains here, or the copy is let go, the serving
	/// route is asked for it after all (see [`Reader::rescan_drains`]).
	pub(super) drains: BTreeSet<u64>,
	/// How far [`Reader::poll_next_skip`] read this copy's skips.
	pub(super) skips_seen: track::SkipsSeen,
}

// Boxed: a copy holds one for its whole life, and neither arm should pad every copy.
pub(super) enum Sub {
	Pending(Box<kio::Pending<track::Subscribing>>),
	Ready(Box<track::Subscriber>),
}

/// Where a copy is asked from: no earlier than `floor`, up to the exclusive `end`, and the
/// group at `floor` from past the frames held of it.
pub(super) struct Span {
	pub(super) floor: Option<u64>,
	pub(super) end: Option<u64>,
	pub(super) resume: Option<Position>,
}

/// What the fills an ordered hand-out passes say of the groups below it; see
/// [`Reader::fill_owes_below`].
pub(super) enum Below {
	/// None owes one.
	Clear,
	/// One still owes a group there.
	Owed,
	/// A group landed on one since its read parked: walk again.
	Landed,
}

impl Copy {
	/// Include late skips outside the cap, sharing the outgoing scan with every reader.
	pub(super) fn keep_skips(&self, skips: &Skips) {
		self.harvest.release(&self.track, skips);
	}

	/// The parts of `groups` under this copy's bound that its publisher declared skipped:
	/// through its subscriber once ready, which for another front's track counts every route
	/// that front holds.
	pub(super) fn skipped_in(&self, groups: std::ops::Range<u64>, waiter: &kio::Waiter) -> RangeSet<u64> {
		let groups = groups.start..groups.end.min(self.end().unwrap_or(u64::MAX));
		if groups.is_empty() {
			return RangeSet::new();
		}
		match &self.sub {
			Sub::Ready(sub) => sub.skipped_in(groups, waiter),
			Sub::Pending(_) => self.track.skipped_in(groups, waiter),
		}
	}

	/// Whether this copy is of `serving`'s route, did not fail, and was asked for group `key`.
	pub(super) fn asked_for(&self, serving: &track::Consumer, key: u64) -> bool {
		!matches!(self.done, Some(Err(_)))
			&& self.track.same_channel(serving)
			&& self.floor.unwrap_or(0) <= key
			&& self.end().is_none_or(|end| key < end)
	}

	/// Whether a group in `groups` may still land on this copy; see
	/// [`track::Consumer::may_land`]. Through its subscriber once ready, which for another
	/// front's track asks every copy that front still keeps.
	pub(super) fn may_land(
		&self,
		groups: std::ops::Range<u64>,
		floor: bool,
		grace: Duration,
		delivered: Option<&Delivered>,
		waiter: &kio::Waiter,
	) -> bool {
		match &self.sub {
			Sub::Ready(sub) => sub.may_land(groups, floor, grace, delivered, waiter),
			Sub::Pending(_) => self.track.may_land(groups, floor, grace, delivered, waiter),
		}
	}

	/// Subscribe to `track` for `reader`, from `floor` up to the exclusive `end`, each range
	/// clamped by where `resolved` places it, keyed as the reader keys it.
	pub(super) fn subscribe(
		track: &track::Consumer,
		reader: &Mirrored,
		audience: Option<track::Audience>,
		at: Span,
		resolved: &BTreeMap<u64, Resolved>,
	) -> Sub {
		// The wire request carries the floor from the first message: some sessions read the
		// demand only once.
		let mut wire = reader.wire(at.floor, at.end, resolved);
		wire.resume = at.resume;
		let mut pending = track.subscribe(wire);
		pending.seat(audience);
		// Keyed by position as subscribed: the reader's own keys from then on.
		if !reader.ranges().keys().copied().eq(0..reader.ranges().len() as u64) {
			let _ = pending.preferences().rekey(reader.ranges().keys().copied());
		}
		Sub::Pending(Box::new(pending))
	}

	/// The copy's own subscription preferences.
	pub(super) fn preferences(&self) -> &track::Preferences {
		match &self.sub {
			Sub::Pending(pending) => pending.preferences(),
			Sub::Ready(sub) => sub.preferences(),
		}
	}

	/// The first group past where this copy was replaced, if any: one replaced before
	/// any group ends at 0, and one replaced at `u64::MAX` has no end.
	pub(super) fn end(&self) -> Option<u64> {
		self.until
			.and_then(|last| last.map_or(Some(0), |last| last.checked_add(1)))
	}

	/// Mirror `change` to the reader's preferences, which now read as `reader`.
	pub(super) fn update(&mut self, reader: &Mirrored, change: &Change) {
		self.reopen();
		match change {
			Change::Scalars => self.send(reader, []),
			Change::Edit { edited, retuned } => {
				let added: Vec<u64> = edited
					.iter()
					.copied()
					.filter(|key| reader.ranges().contains_key(key))
					.collect();
				for key in edited {
					self.resolved.remove(key);
				}
				// Added ranges resolve against this copy's cache now, as any subscriber's do;
				// a copy still unanswered resolves them once it answers.
				if let Sub::Ready(sub) = &mut self.sub {
					let subscription = reader.subscription(added.iter().copied());
					for (key, resolved) in added.iter().zip(sub.resolve_ranges(&subscription)) {
						if let Some(resolved) = resolved {
							self.resolved.insert(*key, resolved);
						}
					}
				}
				self.send(reader, edited.iter().chain(retuned).copied());
			}
			Change::All => {
				// Replaced ranges resolve against this copy's cache now, as any subscriber's
				// do, and the copy resolves them all again too.
				self.resolved = match &mut self.sub {
					Sub::Ready(sub) => keyed_resolution(
						reader.ranges().keys().copied(),
						sub.resolve_ranges(&reader.subscription(reader.ranges().keys().copied())),
					),
					Sub::Pending(_) => BTreeMap::new(),
				};
				self.ask_whole(reader);
			}
		}
	}

	/// Ask for every range as [`Self::wire`] has it, and the resume, in one replacement.
	pub(super) fn ask_whole(&mut self, reader: &Mirrored) {
		let mut wire = reader.wire(self.floor, self.end(), &self.resolved);
		wire.resume = self.resume;
		wire.cap = self.cap;
		// Restated, as the reader's ranges were: a live join whose `max` alone changed is
		// placed afresh rather than retuned where the copy placed the old one.
		let _ = match &mut self.sub {
			Sub::Pending(pending) => pending.preferences().restate(wire),
			Sub::Ready(sub) => sub.restate(wire),
		};
		// Keyed by position as replaced: the reader's own keys from then on.
		let keyed = self
			.preferences()
			.read()
			.ranges()
			.map(|(key, _)| key)
			.eq(reader.ranges().keys().copied());
		if !keyed {
			let _ = self.preferences().rekey(reader.ranges().keys().copied());
		}
	}

	/// Take nothing past group `until` from this replaced copy, and ask for nothing past it on
	/// the wire, nor past `stop`, a frame of it past its first: the copy replacing it starts
	/// there. A cap only narrows what it may deliver, so a copy that ran out stays out:
	/// reopened, it would be waited on with nothing left to wake the reader.
	///
	/// The rest of the group at `until` comes from the copy replacing it: a read of it here
	/// stalls at `stop`, and its [`Recover`] moves to that copy.
	pub(super) fn cap(&mut self, until: u64, stop: Option<Position>, reader: &Mirrored) {
		// Where a cap stops: a frame of its last group, or past every frame.
		let limit = |until: u64, stop: Option<Position>| (until, stop.is_none(), stop.map(|stop| stop.frame));
		match self.until {
			None => {}
			Some(None) => return,
			Some(Some(capped)) if limit(until, stop) >= limit(capped, self.cap) => return,
			Some(Some(_)) => {}
		}
		self.until = Some(Some(until));
		// Its own resolution, which capping its end must not move.
		if let Sub::Ready(sub) = &mut self.sub {
			let keys = reader.ranges().keys().copied();
			self.resolved = keyed_resolution(reader.ranges().keys().copied(), sub.resolved_keys(keys));
		}
		match stop == self.cap {
			true => self.send(reader, reader.ranges().keys().copied()),
			// An edit carries no cap, so a new one is asked whole.
			false => {
				self.cap = stop;
				self.ask_whole(reader);
			}
		}
	}

	/// Read this copy again: one that ran out under the reader's old ranges, budget, or
	/// bounds may hold a group the new ones admit, and runs out again at once otherwise. So does
	/// one that failed though its track finished, only owing groups the new ones may leave out.
	/// Any other copy that failed stays failed.
	pub(super) fn reopen(&mut self) {
		let reads = match &self.done {
			Some(Ok(_)) => true,
			Some(Err(_)) => matches!(self.sub, Sub::Ready(_)) && self.finished(),
			None => false,
		};
		if reads {
			self.done = None;
		}
	}

	/// Whether the copy's track finished, its declared end settled.
	fn finished(&self) -> bool {
		matches!(self.track.poll_complete(&kio::Waiter::noop()), Poll::Ready(Ok(_)))
	}

	/// The groups this copy failed to bring back, though its track finished: all it was asked
	/// for, when a backfill failed before it was answered.
	pub(super) fn lost(&self) -> track::Failed {
		let mut lost = track::Failed::default();
		if !self.finished() {
			return lost;
		}
		match (&self.sub, &self.done, self.floor, self.end()) {
			(Sub::Ready(sub), ..) => lost = sub.unrecovered(),
			(Sub::Pending(_), Some(Err(err)), Some(floor), Some(end)) if err.retryable() => {
				lost.insert(floor..end, err);
			}
			_ => {}
		}
		lost
	}

	/// The range keyed `key` as this copy is asked for it: the reader's own, from no earlier
	/// than where it was asked to start, and through no later than where it was replaced.
	pub(super) fn wire(&self, reader: &Mirrored, key: u64) -> Option<AskedRange> {
		reader.asked(key, self.floor, self.end(), self.resolved.get(&key).copied())
	}

	/// Ask for the reader's current terms, and for the ranges keyed in
	/// `keys` as [`Self::wire`] has them, answered or not: an edit of the ranges that moved.
	pub(super) fn send(&mut self, reader: &Mirrored, keys: impl IntoIterator<Item = u64>) {
		let (mut retire, mut add, mut placed) = (Vec::new(), Vec::new(), BTreeMap::new());
		{
			let held = self.preferences().read();
			// A feed an edit can't carry is asked whole, which keys the ranges by position.
			if held.feed != reader.feed {
				drop(held);
				return self.update(reader, &Change::All);
			}
			for key in keys {
				let wire = self.wire(reader, key);
				if wire == held.range(key).map(|range| (range, held.placed(key))) {
					continue;
				}
				match wire {
					Some((range, group)) => {
						add.push((key, range));
						placed.extend(group.map(|group| (key, group)));
					}
					None => retire.push(key),
				}
			}
		}
		let edit = track::Edit {
			retire,
			add,
			placed,
			feed: reader.feed,
		};
		let _ = match &mut self.sub {
			Sub::Pending(pending) => pending.preferences().edit(edit),
			Sub::Ready(sub) => sub.edit(edit),
		};
	}

	/// Count what this copy reads within the reader's local `groups` while it waits on its
	/// info, so a group that lands first is owed from now, not once the reader first polls.
	pub(super) fn reading(&mut self, front: track::Front, groups: (u64, Option<u64>)) {
		let start = self.start(groups.0);
		if let Sub::Pending(pending) = &mut self.sub {
			pending.reading(front, start, groups.1);
		}
	}

	/// The subscription, once the copy answered. `Err` once it refused.
	pub(super) fn poll_ready(
		&mut self,
		groups: (u64, Option<u64>),
		waiter: &kio::Waiter,
	) -> Poll<Result<&mut track::Subscriber>> {
		if let Sub::Pending(pending) = &mut self.sub {
			let sub = ready!(pending.poll_reader(waiter))?;
			// An anchor the wire kept may resolve below where the reader got to.
			// The routes judge where the reader ends, not each copy.
			let mut sub = sub
				.with_range((
					Bound::Included(self.start(groups.0)),
					groups.1.map_or(Bound::Unbounded, Bound::Excluded),
				))
				.parked();
			if let Some(joined) = self.joined {
				sub.set_joined(joined);
			}
			self.sub = Sub::Ready(Box::new(sub));
		}
		let Sub::Ready(sub) = &mut self.sub else { unreachable!() };
		Poll::Ready(Ok(sub))
	}

	/// See [`track::Subscriber::set_joined`].
	pub(super) fn set_joined(&mut self, joined: u64) {
		self.joined = Some(joined);
		if let Sub::Ready(sub) = &mut self.sub {
			sub.set_joined(joined);
		}
	}

	/// The local floor `start` as this copy applies it: never below its own resume point,
	/// since groups under it were handed out by an earlier route, or never owed. A backfill
	/// has none: the reader's window and what it handed out decide what it takes.
	pub(super) fn start(&self, start: u64) -> u64 {
		match self.floor {
			Some(floor) if !self.backfill => start.max(floor),
			_ => start,
		}
	}

	/// Whether `within` passed since [`Self::since`] started this copy's budget. Parks `waiter`
	/// until it has, so a reader waiting on the copy looks again then.
	pub(super) fn lapsed(&self, within: Duration, waiter: &kio::Waiter) -> bool {
		self.since.is_some_and(|since| {
			since
				.checked_add(within)
				.is_some_and(|at| self.track.poll_wall(at, waiter).is_ready())
		})
	}

	/// Whether this copy [`Self::lapsed`] with nothing left the reader's budget never gives up:
	/// a group since its live joins started, from the local floor `start`, with something to read.
	pub(super) fn is_spent(&self, within: Duration, start: u64, delivered: &Delivered, waiter: &kio::Waiter) -> bool {
		self.lapsed(within, waiter) && self.newest_kept((start, None), delivered).is_none()
	}

	/// The newest group within the local bounds `groups` the reader still lacks here and its
	/// budget never gives up; see [`track::Subscriber::newest_kept`].
	fn newest_kept(&self, (start, cap): (u64, Option<u64>), delivered: &Delivered) -> Option<u64> {
		let end = [self.end(), cap].into_iter().flatten().min().unwrap_or(u64::MAX);
		match &self.sub {
			Sub::Ready(sub) => sub.newest_kept(self.start(start)..end, delivered),
			Sub::Pending(_) => None,
		}
	}

	/// Whether the reader's budget never gives up group `key` here; see
	/// [`track::Subscriber::keeps`].
	fn keeps(&self, key: u64) -> bool {
		matches!(&self.sub, Sub::Ready(sub) if sub.keeps(key))
	}

	/// Whether group `key`, which this copy offers, fell `budget` behind on the serving copy,
	/// once a switch replaced this one and it has no eligible successor under its cap: the
	/// reader's next group past it is then the serving copy's, which this copy never gets, so
	/// nothing here ages it out. One past it here is its successor, which this copy's own reads
	/// judge it by, as one track's would. A backfill is judged by [`Self::lapsed`] alone: it fills
	/// groups under the serving copy's resume point, which that copy's groups would judge stale
	/// before they land. One the budget never gives up falls behind the track's max age alone.
	/// Parks `waiter` until it may have fallen behind.
	pub(super) fn superseded(&self, key: u64, budget: Duration, serving: &Serving<'_>, waiter: &kio::Waiter) -> bool {
		let budget = if self.keeps(key) { Duration::MAX } else { budget };
		self.replaced
			&& !self.fills
			&& !matches!(&self.sub, Sub::Ready(sub) if sub.has_successor(key, self.end()))
			&& serving.stale(key, budget, waiter)
	}

	/// The policy of `window` that group `key` ages down to by the serving copy's edge, or
	/// `None` when this copy's own judges it; see [`Self::superseded`].
	#[cfg(feature = "async")]
	pub(super) fn aged(
		&self,
		key: u64,
		window: &Window,
		serving: &Serving<'_>,
		waiter: &kio::Waiter,
	) -> Option<track::Policy> {
		if !self.replaced || self.fills {
			return None;
		}
		window.policy_at(key, |_, budget| self.superseded(key, budget, serving, waiter))
	}

	/// Whether the serving copy aged out the last possible group under this cap.
	fn expired(&self, end: u64, within: Duration, serving: &Serving<'_>, waiter: &kio::Waiter) -> bool {
		self.replaced
			&& !self.fills
			&& end
				.checked_sub(1)
				.is_some_and(|last| serving.stale(last, within, waiter))
	}

	/// Whether this copy drains group `key` for a reader from the local floor `start` within
	/// `budget`: replaced and still read, holding the group's head under its cap and inside its
	/// own ranges, and its read `taking` still offers it. A copy that failed or spent its drain
	/// budget delivers nothing more, even while a read still leases it, and one holding a group
	/// without its head may give that group up, so neither drains. Nor does one still
	/// unanswered, whose ranges are not placed yet. Parks `waiter` until the budget passes.
	pub(super) fn may_drain(
		&self,
		key: u64,
		taking: Option<&track::Taking<'_>>,
		start: u64,
		budget: Duration,
		serving: &Serving<'_>,
		waiter: &kio::Waiter,
	) -> bool {
		self.replaced
			&& self.done.is_none()
			&& (self.keeps(key) || !self.lapsed(budget, waiter))
			&& self.start(start) <= key
			&& self.end().is_some_and(|end| key < end)
			&& taking.is_some_and(|taking| taking.may_take(key))
			&& !copy_failed(&self.track)
			&& self.track.peek_group(key).is_some_and(|group| group.first_frame() == 0)
			&& !self.superseded(key, budget, serving, waiter)
	}

	/// Whether this backfill, capped at `end`, still owes where a range whose time start it was
	/// asked from starts: for as long as [`Reader::backfill_gaps`] would ask for it, so it is
	/// asked once and kept until it answers. Owed even when no group can land on the live feed,
	/// which may start above the whole backfill, or be left of a range read or skipped whole, and
	/// once the track ended, since its wire may still place the range.
	pub(super) fn places_raised(&self, window: &Window, delivered: &Delivered, end: u64) -> bool {
		self.backfill
			&& !window.is_settled()
			&& window
				.unsettled()
				.into_iter()
				.filter_map(|key| window.range(key)?.time())
				.any(|time| self.floor.is_some_and(|floor| floor <= time) && !delivered.judged(time..end))
	}

	/// How a reader still needs this copy, once replaced.
	pub(super) fn retains(&mut self, reader: &Retain<'_>) -> Retains {
		// Only groups keep a copy: a reader that never read one keeps none, whatever its budget.
		if !reader.groups_read {
			return Retains::No;
		}
		// The copy is let go as a whole, so it waits out the widest budget any group gets. One
		// whose wire names every start waits for it to, however long that takes.
		let budget = reader.widest;
		let grace = match self.track.is_proven() {
			true => Duration::MAX,
			false => ledger::grace(budget),
		};
		if self.done.is_none()
			&& let Some(end) = self.end()
			&& !self.is_spent(budget, reader.groups.0, reader.delivered, reader.waiter)
		{
			// A stale cap ends the wait for gaps. Late arrivals can still age one another.
			let expired =
				self.lapsed(budget, reader.waiter) || self.expired(end, budget, &reader.serving, reader.waiter);
			let start = reader.groups.0;
			if !expired {
				// From where it was asked to start, or else from what it first got. A backfill
				// owes what the reader's window hands out below its floor too.
				let floor = self.floor;
				let from = self.start(start);
				// A group still to land is waited for, as a gap is, but not one a copy declared
				// skipped: its publisher never produced it, so no route will.
				if reader
					.window
					.runs(from)
					.take_while(|run| *run.start() < end)
					.any(|run| {
						let end = run.end().saturating_add(1).min(end);
						reader.skipped.gaps(&(*run.start()..end)).any(|open| {
							self.may_land(open, floor.is_some(), grace, Some(reader.delivered), reader.waiter)
						})
					}) {
					return Retains::Wait;
				}
				if self.places_raised(reader.window, reader.delivered, end)
					&& !matches!(self.track.poll_complete(reader.waiter), Poll::Ready(Err(_)))
				{
					return Retains::Wait;
				}
				// A time start no copy placed at a group yet waits on the group holding its time,
				// which starts at or before it and past any group held below it, and on the rest of
				// its range under the cap. Below the copy's first arrival too: it was asked from there.
				if reader.window.unplaced_times().any(|(time, last)| {
					let held = (self.track.peek_before(time.saturating_add(1))).map_or(0, |group| group.start);
					let end = last.map_or(end, |last| end.min(last.saturating_add(1)));
					let groups = held.max(from)..end;
					!groups.is_empty() && self.may_land(groups, true, grace, Some(reader.delivered), reader.waiter)
				}) {
					return Retains::Wait;
				}
				// A fill still owes what the reader owes under its bound and its own feed has not
				// accounted for: unanswered, it may land.
				if self.fills {
					let lacking: Vec<std::ops::Range<u64>> = (reader.owed.overlapping(&(from..end)))
						.map(|run| run.start.max(from)..run.end.min(end))
						.collect();
					let owes = !lacking.is_empty()
						&& match self.poll_ready(reader.groups, &kio::Waiter::noop()) {
							Poll::Pending => true,
							Poll::Ready(Ok(sub)) => !sub.accounts_for(&[reader.delivered], &lacking, reader.waiter),
							Poll::Ready(Err(_)) => false,
						};
					if owes {
						if lacking.iter().any(|run| reader.fed.gaps(run).next().is_some()) {
							return Retains::Wait;
						}
						// Keep a backup only for what this fill asked for. A time start
						// can place lower, but does not ask for every key below it.
						if lacking.iter().any(|run| run.end > floor.unwrap_or(from)) {
							return Retains::Keep;
						}
					}
				}
			}
			// Inspect without moving either cursor: a later group poll still chooses its
			// order and applies the current bounds and drift budget. Until expiry ignore the local cap
			// here, since unread groups become eligible again when it rises.
			if let Poll::Ready(Ok(sub)) = self.poll_ready(reader.groups, &kio::Waiter::noop())
				&& sub.has_unread_group(&track::Unread {
					after_expiry: expired.then_some(reader.waiter),
					start,
					end: Some(end),
					delivered: reader.delivered,
				}) {
				return Retains::Wait;
			}
			// The last group under the cap has no successor here, so the serving copy judges it. One
			// the local cap keeps out ends the wait, as above.
			if expired
				&& let Some(key) = self.newest_kept(reader.groups, reader.delivered)
				&& !self.superseded(key, budget, &reader.serving, reader.waiter)
			{
				return Retains::Wait;
			}
		}
		// A group still read from it, or that it holds or may yet get within the grace a late
		// group is waited for: a failure of the copy that group is read from continues here.
		let lands = !self.lapsed(grace, reader.waiter)
			&& !self
				.end()
				.is_some_and(|end| self.expired(end, grace, &reader.serving, reader.waiter));
		let backs = |key: u64| {
			// A group at or past where it was asked to start may land even before its first
			// arrival; without a floor, only what follows its first arrival can.
			let asked = self.floor.is_some_and(|floor| self.backfill || floor <= key);
			self.track.peek_group(key).is_some()
				|| (lands && self.may_land(key..key.saturating_add(1), asked, grace, None, reader.waiter))
		};
		match Arc::strong_count(&self.lease) > 1 || reader.out.iter().any(|(key, _)| backs(*key)) {
			true => Retains::Keep,
			false => Retains::No,
		}
	}
}

/// What [`Copy::retains`] judges a replaced copy by: its reader, as it lets copies go.
pub(super) struct Retain<'a> {
	pub(super) groups: (u64, Option<u64>),
	pub(super) window: &'a Window,
	/// The widest budget any of the reader's groups gets.
	pub(super) widest: Duration,
	pub(super) groups_read: bool,
	pub(super) serving: Serving<'a>,
	pub(super) delivered: &'a Delivered,
	pub(super) out: &'a [(u64, Weak<()>)],
	/// What the reader lacks under the serving copy's resume point that no copy holds or declared skipped.
	pub(super) owed: &'a RangeSet<u64>,
	/// What another replaced copy can still deliver. Keep the fill without waiting on it.
	pub(super) fed: &'a RangeSet<u64>,
	/// What the reader recorded skipped or a copy declared skipped, under the replaced copies'
	/// caps: no copy waits for it.
	pub(super) skipped: &'a RangeSet<u64>,
	pub(super) waiter: &'a kio::Waiter,
}

/// The serving copy's track, which judges the groups a copy it replaced still holds: within the
/// reader's window and local cap, as a group moved onto it is (see [`Recover::poll_old`]). Its
/// newer groups outside them, held for other readers, supersede nothing of the reader's.
pub(super) struct Serving<'a> {
	pub(super) track: Option<&'a track::Consumer>,
	/// The reader's window's groups, `None` while a live join waits on a first group.
	pub(super) groups: Option<&'a Cover>,
	/// The reader's local exclusive cap.
	pub(super) cap: Option<u64>,
	/// The reader's index of the serving copy's live groups, kept across polls.
	pub(super) live: &'a Arc<track::Live>,
}

impl Serving<'_> {
	/// Whether group `key` fell a full `budget` behind the serving copy's live edge, as a reader
	/// would judge it there, whether that copy holds it or not. Parks `waiter` until it may.
	pub(super) fn stale(&self, key: u64, budget: Duration, waiter: &kio::Waiter) -> bool {
		self.track.is_some_and(|track| {
			let within = Some((self.groups.cloned(), self.cap));
			track.poll_stale(key, budget, within, self.live, waiter).is_ready()
		})
	}
}

/// How a reader still needs a replaced copy; see [`Copy::retains`].
pub(super) enum Retains {
	/// It may still deliver a group the reader lacks.
	Wait,
	/// It backs a group the reader handed out.
	Keep,
	/// Not at all.
	No,
}

#[cfg(test)]
impl Copy {
	/// What this copy is asked for, every range as [`Self::wire`] has it, a ready copy's
	/// resolution its own.
	pub(super) fn wire_all(&mut self, reader: &Mirrored) -> Subscription {
		if let Sub::Ready(sub) = &mut self.sub {
			let keys = reader.ranges().keys().copied();
			self.resolved = keyed_resolution(keys.clone(), sub.resolved_keys(keys));
		}
		reader.wire(self.floor, self.end(), &self.resolved)
	}
}

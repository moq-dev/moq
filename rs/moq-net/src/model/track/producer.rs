use super::*;

/// Group creation at any start, shared by [`Producer`] (crate-internal copies and tests) and
/// [`Requests`], the only public way to create a group below the head.
/// Writes into a track: as its producer, or as a [`Requests`] handle of the handler generation
/// it names, which a renewal retiring it refuses, checked under each write's lock.
pub(super) struct Writer<'a>(pub(super) &'a kio::Producer<TrackState>, pub(super) Option<u64>);

impl Writer<'_> {
	/// The track's lock, refused with [`Error::Dropped`] to a handler a renewal retired.
	pub(super) fn modify(&self) -> Result<kio::Mut<'_, TrackState>> {
		let state = self.lock()?;
		match self.retired(&state) {
			true => Err(Error::Dropped),
			false => Ok(state),
		}
	}

	/// The track's lock, which a handler may still take to fill the history of a track whose
	/// producer left.
	fn lock(&self) -> Result<kio::Mut<'_, TrackState>> {
		match self.1 {
			Some(_) => TrackState::modify_fill(self.0),
			None => TrackState::modify(self.0),
		}
	}

	/// Whether a renewal retired the handler this writes for.
	pub(super) fn retired(&self, state: &TrackState) -> bool {
		self.1
			.is_some_and(|generation| state.data.fills.read().generation() != generation)
	}

	/// `timestamp` in the track's timescale, for a group's first frame of `size` bytes, which
	/// starts the group at its key: refused before the group exists, so a refused frame leaves
	/// no group behind. That includes a start inside a neighbor's span, which frame 0 checks
	/// again as it lands.
	pub(super) fn first_frame(&self, timestamp: Timestamp, size: u64, meta: bool) -> Result<Timestamp> {
		if size > group::MAX_CACHE_BYTES {
			return Err(Error::Stream(StreamError::FrameTooLarge));
		}
		let state = self.modify()?;
		if state.meta != meta {
			return Err(Error::Stream(StreamError::NotSupported));
		}
		// A request not yet accepted has no timescale to place the frame by.
		let timestamp = state
			.info
			.as_ref()
			.ok_or(Error::Stream(StreamError::NotFound))?
			.rescale(timestamp)?;
		let start = timestamp.value();
		state.cache.spans().neighbors(start, Rule::Strict).admit(start)?;
		Ok(timestamp)
	}

	pub(super) fn create_group(&self, mut frame: frame::Frame) -> Result<group::Producer> {
		frame.timestamp = self.first_frame(frame.timestamp, frame.payload.len() as u64, false)?;
		let group = self.create_unopened(group::Info {
			start: frame.timestamp.value(),
		})?;
		open_with(group, frame)
	}

	pub(super) fn claim_group(&self, mut frame: frame::Frame) -> Result<Option<group::Producer>> {
		frame.timestamp = self.first_frame(frame.timestamp, frame.payload.len() as u64, false)?;
		match self.claim_unopened(group::Info {
			start: frame.timestamp.value(),
		})? {
			Some(group) => open_with(group, frame).map(Some),
			None => Ok(None),
		}
	}

	pub(super) fn create_frame(&self, frame: frame::Info) -> Result<frame::Producer> {
		let timestamp = self.first_frame(frame.timestamp, frame.size, false)?;
		let group = self.create_unopened(group::Info {
			start: timestamp.value(),
		})?;
		// It ends the group itself when it refuses the frame.
		group.create_frame(frame::Info { timestamp, ..frame })
	}

	/// A group at `group.start` with no frame yet, replacing any other there.
	pub(super) fn create_unopened(&self, group: group::Info) -> Result<group::Producer> {
		match self.create_group_inner(group, Admit::Replace, 0..0)? {
			Some(Received::Group(group)) => Ok(group),
			_ => unreachable!("a replacing create always creates"),
		}
	}

	/// A group at `group.start` with no frame yet, unless a live group holds it: a received
	/// copy whose frames arrive after it opens.
	pub(super) fn claim_unopened(&self, group: group::Info) -> Result<Option<group::Producer>> {
		match self.create_group_inner(group, Admit::Claim, 0..0)? {
			Some(Received::Group(group)) => Ok(Some(group)),
			None => Ok(None),
			Some(Received::Held(_)) => unreachable!("only a received copy waits on another"),
		}
	}

	/// A received copy starts at its wire offset before any reader can see it.
	///
	/// A copy that already answers from `start` holds the key: a finished one refuses
	/// this copy with [`Error::Duplicate`], and one still arriving is returned to wait on.
	///
	/// `passed` are the starts just below the group that its header says were never produced,
	/// recorded as [`Requests::skip_groups`] does whether or not the group is created. Both land
	/// under one lock: a relay names the skip below a group only as it opens the group's
	/// stream (a moq-transport Prior Group ID Gap), so one that saw the group first would
	/// leave its reader waiting on keys that never come.
	#[cfg(feature = "async")]
	pub(super) fn create_group_at(
		&self,
		group: group::Info,
		start: u64,
		fill: Option<Duration>,
		passed: ops::Range<u64>,
	) -> Result<Received> {
		let received = self.create_group_inner(group, Admit::Received { start, fill }, passed)?;
		Ok(received.expect("a received copy is refused or held, never passed over"))
	}

	pub(super) fn create_group_inner(
		&self,
		info: group::Info,
		admit: Admit,
		passed: ops::Range<u64>,
	) -> Result<Option<Received>> {
		// Reserved, so every group fits an exclusive range.
		if info.start == u64::MAX {
			return Err(coding::BoundsExceeded.into());
		}
		let mut state = self.modify()?;
		if !passed.is_empty() {
			let cached = state.skip_groups(passed.clone());
			state.charge_debt();
			// A group that arrived was produced after all, so the skip contradicts it: it
			// keeps the group, and the session goes on.
			if let Some(first) = cached.iter().next() {
				tracing::warn!(
					group = info.start,
					passed = ?passed,
					cached = first.start,
					"protocol error: GROUP passes over a group that arrived; keeping the group"
				);
			}
		}
		let admitted = self.admit_group(&mut state, info, admit);
		let deferred = state.deferred();
		drop(state);
		let admitted = admitted.map(|admitted| {
			admitted.map(|(received, adopted)| {
				if let (Received::Group(group), Some(adopted)) = (&received, adopted) {
					group.handle().settle_head(adopted);
				}
				received
			})
		});
		deferred.wake();
		admitted
	}

	/// [`Self::create_group_inner`] under the track lock, with the head the group adopted, which
	/// is settled once the lock is released.
	pub(super) fn admit_group(
		&self,
		state: &mut TrackState,
		info: group::Info,
		admit: Admit,
	) -> Result<Option<(Received, Option<group::Adopted>)>> {
		// A track whose producer left takes only the fills its handlers still serve.
		if state.outcome.is_released() || state.final_key().is_some_and(|fin| info.start >= fin) {
			return Err(Error::Closed);
		}
		// A skip says the key will never be produced, so it is final. A drop is not: a
		// publisher may re-create a group it cut or aborted.
		if state.refuse_skipped(info.start) {
			return Err(Error::Skipped);
		}
		let (start, content) = match admit {
			Admit::Replace => (0, None),
			Admit::Claim if state.holding_group(info.start, 0).is_some() => return Ok(None),
			Admit::Claim => (0, None),
			Admit::Received { start, .. } => {
				if let Some(holding) = state.holding_group(info.start, start) {
					if holding.is_settled() {
						return Err(Error::Duplicate);
					}
					let arriving = holding.clone();
					let holds = state.data.copies.holds.entry(info.start).or_default();
					match holds.iter_mut().find(|(held, _)| held.is_copy(&arriving)) {
						Some((_, waiting)) => *waiting += 1,
						None => holds.push((arriving.clone(), 1)),
					}
					let hold = Hold {
						arriving,
						track: self.0.downgrade(),
						key: info.start,
					};
					return Ok(Some((Received::Held(hold), None)));
				}
				(start, state.content_for_copy(info.start)?)
			}
		};
		let track = state.info.clone().unwrap();
		// Whatever holds the key lets it go; readers draining it keep their own handle. It still
		// dates the group below until then.
		if state.data.lookup.contains_key(&info.start) {
			state.mark_lapsed(info.start);
		}
		state.displace(info.start);
		// An upstream subscription can also answer fills outside the ranges feeding the copy.
		let live = !matches!(admit, Admit::Received { .. }) || state.data.upstream.fed.covers(info.start);
		let mut group = state.new_group(info, track, live);
		if let Admit::Received { fill: Some(budget), .. } = admit {
			group.mark_filled(budget);
		}
		if start != 0 {
			group.bound(group::Bounds { start, end: None })?;
		}
		if let Some(content) = content {
			group.handle().share_content(content);
		}
		// Before any reader can see it, so none takes it without the head (lock order is track
		// then group), settled once the track lock is released. A whole copy needs no loan,
		// and drops it; one the head does not reach leaves it for a wider arrival.
		let adopted = if start == 0 {
			state.take_lent(info.start);
			None
		} else {
			let adopted = state
				.peek_lent(info.start)
				.and_then(|head| group.handle().take_head(&head));
			if adopted.is_some() {
				state.take_lent(info.start);
			}
			adopted
		};
		state.cap(&group.handle())?;
		state.commit_group(&group.handle(), state::Placement::Publish);
		Ok(Some((Received::Group(group.publish()), adopted)))
	}

	/// `groups` were given up: an answer waiting for the cache to show one of them waits for
	/// nothing any more, so readers take the cache as it is, its live edge still where the answer
	/// put it. Wakes no reader otherwise.
	fn pass_answered(state: &mut kio::Mut<'_, TrackState>, groups: &ops::Range<u64>) {
		if let Feed::Answered { from } = state.data.upstream.feed
			&& groups.contains(&from)
			&& (state
				.data
				.lookup
				.range(..=from)
				.rev()
				.any(|(_, slot)| slot.holds_whole())
				|| state.skipped(from))
		{
			state.go_live(Some(from));
		}
	}

	/// Skip `groups`, returning the cached keys it left alone, since a copy finished them
	/// whole: none for a repeat of the last verdict, which reported them.
	pub(super) fn skip_received(&self, groups: ops::Range<u64>) -> RangeSet<u64> {
		let Ok(mut state) = self.modify() else {
			return RangeSet::new();
		};
		if state.repeats(&groups, &Hole::Skip) {
			Self::pass_answered(&mut state, &groups);
			return RangeSet::new();
		}
		// Every key is skipped or finished here already: nothing changes, so no reader wakes.
		let left = state.unnamed(&groups, &Hole::Skip);
		if state.finished_all(&left) {
			Self::pass_answered(&mut state, &groups);
			state.remember(groups, Hole::Skip);
			return left;
		}
		let cached = match self.1 {
			Some(_) => {
				let span = state.data.fills.read().answer_span(&groups);
				state.skip_from(groups.clone(), state::Source::Answer(&span))
			}
			None => state.skip_groups(groups.clone()),
		};
		Self::pass_answered(&mut state, &groups);
		state.remember(groups, Hole::Skip);
		state.charge_debt();
		let deferred = state.deferred();
		drop(state);
		deferred.wake();
		cached
	}

	/// Account for this subscription's drop so readers still owed the groups can ask for them.
	/// Give up its own writers unless a copy already finished the group whole.
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(super) fn drop_received(&self, groups: ops::Range<u64>, mut writers: Vec<group::Handle>) {
		if groups.is_empty() {
			return;
		}
		let Ok(mut state) = self.modify() else {
			return;
		};
		Self::pass_answered(&mut state, &groups);
		writers.retain(|group| !state.data.lookup.get(&group.start).is_some_and(Slot::finished_whole));
		// Dropped already: nothing changes, so no reader wakes.
		if writers.is_empty() && state.drop_recorded(&groups) {
			return;
		}
		state.account_dropped(groups.clone());
		Self::pass_answered(&mut state, &groups);
		state.charge_dropped();
		let deferred = state.deferred();
		drop(state);
		deferred.wake();
		// Ended with the track guard released.
		for group in writers {
			group.abort_unfinished(group::Abort::Received(Error::Stream(StreamError::Cancel)));
		}
	}

	/// Record `groups` given up as `hole` describes, returning the runs recorded: a drop
	/// leaves a skipped key skipped, and a group a copy still serves whole, since a group
	/// stream wins over its drop: a stale drop leaves it still arriving or not, and any other
	/// ends the live copy still arriving but leaves a group finished here or served by a
	/// fetched head.
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(super) fn give_up(&self, groups: ops::Range<u64>, hole: Hole) -> RangeSet<u64> {
		if groups.is_empty() {
			return RangeSet::new();
		}
		if hole == Hole::Skip {
			let mut runs = RangeSet::new();
			runs.insert(groups.clone());
			for cached in self.skip_received(groups).iter() {
				runs.remove(cached.clone());
			}
			return runs;
		}
		let Ok(mut state) = self.modify() else {
			return RangeSet::new();
		};
		Self::pass_answered(&mut state, &groups);
		let (runs, open) = Self::give_up_held(&mut state, groups.clone(), &hole, hole.stale_budget().is_none());
		Self::pass_answered(&mut state, &groups);
		drop(state);
		Self::abort_open(open, &hole);
		runs
	}

	/// [`Self::give_up`] a drop this track's own publisher gave through
	/// [`Requests::drop_groups`]: refused with [`Error::Closed`], recording nothing, once it
	/// names a key at or past the declared end's final key, where nothing exists to give up. A
	/// closed track records nothing but refuses the same drops, as js/net does. A copy's wire verdict there is forgotten instead (see
	/// [`TrackState::drop_groups`]), since refusing it would fail the session every broadcast on it
	/// shares.
	pub(super) fn drop_local(&self, groups: ops::Range<u64>) -> Result<()> {
		if groups.is_empty() {
			return Ok(());
		}
		let past = |state: &TrackState| state.limit_key().is_some_and(|fin| groups.end > fin);
		let Ok(mut state) = self.lock() else {
			return match past(&self.0.read()) {
				true => Err(Error::Closed),
				false => Ok(()),
			};
		};
		if self.retired(&state) {
			return Err(Error::Dropped);
		}
		if past(&state) {
			return Err(Error::Closed);
		}
		state.record_settled(groups.clone());
		let (_, open) = Self::give_up_held(&mut state, groups, &Hole::Drop, true);
		drop(state);
		Self::abort_open(open, &Hole::Drop);
		Ok(())
	}

	/// [`Self::give_up`]'s accounting under the track guard, returning the runs newly recorded and
	/// the copies still arriving that the drop ends. Keys it would not change are left alone,
	/// and no reader wakes when that is all of them.
	pub(super) fn give_up_held(
		state: &mut kio::Mut<'_, TrackState>,
		groups: ops::Range<u64>,
		hole: &Hole,
		end_open: bool,
	) -> (RangeSet<u64>, Vec<group::Handle>) {
		if state.repeats(&groups, hole) {
			return Default::default();
		}
		let unnamed = state.unnamed(&groups, hole);
		let mut left = unnamed.clone();
		let mut open = Vec::new();
		// A group still arriving may yet fail, which makes a later verdict on it news.
		let mut settled = true;
		for (&key, slot) in unnamed.iter().flat_map(|run| state.data.lookup.range(run.clone())) {
			if !slot.visible {
				continue;
			}
			// A drop ends only the live feed's copy still arriving: a fetched head or
			// fetch-only backfill may still complete.
			let arriving = !slot.group.is_aborted() && !slot.group.is_settled();
			if end_open && arriving {
				open.push(slot.group.clone());
			}
			// A lite-07 publisher may serve a group after its stale drop, and the group's
			// stream may land first. A group a copy still serves whole stays, whichever
			// copy serves it, as a re-sent copy the subscriber refused leaves it: naming
			// it given up would hide it from every reader.
			let ended = end_open && arriving && std::ptr::eq(slot.serving(), &slot.group);
			if !ended
				&& slot.serves_end()
				&& let Some(end) = key.checked_add(1)
			{
				left.remove(key..end);
				settled &= slot.finished_whole();
			}
		}
		let mut runs = RangeSet::new();
		// Writing to the state wakes its readers.
		if left.is_empty() {
			if settled {
				state.remember(groups, hole.clone());
			}
			return (runs, open);
		}
		for run in left.iter() {
			runs.extend(state.drop_groups(run.clone(), hole.clone()).iter().cloned());
		}
		if settled {
			state.remember(groups, hole.clone());
		}
		state.charge_debt();
		(runs, open)
	}

	/// Settle the readers of each group still arriving that `hole` ended, with the track guard
	/// released.
	pub(super) fn abort_open(open: Vec<group::Handle>, hole: &Hole) {
		let abort = if *hole == Hole::superseded() {
			group::Abort::LegacyDrop
		} else {
			group::Abort::Received(Error::Stream(hole.error()))
		};
		for group in open {
			group.abort_unfinished(abort.clone());
		}
	}
}

fn open_header(mut group: group::Producer, header: frame::Info) -> Result<group::Producer> {
	group.write_header(header)?;
	Ok(group)
}

/// Write frame 0 into a group just created for it, ending the group if it is refused.
pub(super) fn open_with(mut group: group::Producer, frame: frame::Frame) -> Result<group::Producer> {
	group.write_frame(frame)?;
	Ok(group)
}

/// A producer for a track, used to create new groups.
///
/// Clones share the track. [`Self::finish`] ends it cleanly; the last clone dropping
/// unfinished ends it too, which its readers see as [`Error::Dropped`] (or
/// [`StreamError::Unroutable`](crate::StreamError::Unroutable) once its broadcast closed), and
/// a track served on request may be renewed under the same name.
#[derive(Clone)]
#[must_use = "dropping the last unfinished track producer ends its readers with `Dropped`; call `finish()` when done"]
pub struct Producer {
	pub(super) name: Arc<str>,
	pub(super) info: Info,
	// The parent broadcast's info, inherited from [`broadcast::Producer::create_track`].
	// Top link of the ownership chain; carried for identity and future inheritance.
	pub(super) broadcast: Arc<broadcast::Info>,
	pub(super) state: kio::Producer<TrackState>,
	pub(super) prev_subscription: Option<Subscription>,
	pub(super) seen_demand: SeenDemand,
	// Shared with every clone and every `Requests`: its `Drop` is the teardown.
	pub(super) alive: Arc<Alive>,
}

impl Producer {
	/// The immutable publisher priority committed when this track was accepted.
	#[cfg(test)]
	#[cfg(feature = "async")]
	pub(crate) fn publisher_priority(&self) -> i8 {
		self.info.priority
	}

	/// Build a producer for the given track metadata.
	///
	/// Crate-private: tracks are born from their broadcast via
	/// [`broadcast::Producer::create_track`] (or served on demand through a
	/// [`Request`]), which threads the broadcast's `Arc<broadcast::Info>` down. The
	/// track opens its cache account against that broadcast's origin pool, and every
	/// group it creates charges into it.
	pub(crate) fn new(
		broadcast: Arc<broadcast::Info>,
		name: impl Into<Arc<str>>,
		info: impl Into<Option<Info>>,
	) -> Self {
		Self::create(broadcast, name.into(), info.into().unwrap_or_default(), false)
	}

	/// [`Self::new`] for a metadata copy, which a test reads a metadata Group Stream into.
	#[cfg(all(test, feature = "async"))]
	pub(crate) fn new_meta(broadcast: Arc<broadcast::Info>, name: impl Into<Arc<str>>, info: Info) -> Self {
		Self::create(broadcast, name.into(), info, true)
	}

	pub(super) fn create(broadcast: Arc<broadcast::Info>, name: Arc<str>, info: Info, meta: bool) -> Self {
		let state = TrackState::spawn(broadcast.clone(), meta);
		state.write().ok().expect("a new track is open").publish(info.clone());
		let alive = Alive::new(name.clone(), state.clone());
		alive.publish(None);
		Self {
			name,
			info,
			state,
			broadcast,
			prev_subscription: None,
			seen_demand: Default::default(),
			alive,
		}
	}

	/// Attach the parent broadcast's ingress stats scope, counting this track as one
	/// ingress subscription (closed when the last producer clone drops). Called by a
	/// tagged [`broadcast::Producer`] when it creates the track.
	pub(in super::super) fn with_stats(self, scope: stats::Scope) -> Self {
		self.alive.publish(Some(&scope));
		if let Ok(mut state) = self.state.write() {
			state.attach_ingress(scope);
		}
		self
	}

	/// Keep the broadcast's listing of this track until it leaves the table.
	pub(in super::super) fn listed(self, unlist: broadcast::Unlist) -> Self {
		self.alive.list(unlist);
		self
	}

	/// Tie the track to `home`, the broadcast it was created in, whose closing ends a track
	/// still read when its last producer leaves with [`StreamError::Unroutable`](crate::StreamError::Unroutable).
	pub(in super::super) fn homed(self, home: broadcast::Home) -> Self {
		let _ = self.alive.home.set(home);
		self
	}

	/// The track's name, unique within its broadcast.
	pub fn name(&self) -> &str {
		&self.name
	}

	/// The parent broadcast this track belongs to.
	pub fn broadcast(&self) -> &broadcast::Info {
		&self.broadcast
	}

	/// The properties this track was created with.
	pub fn info(&self) -> &Info {
		&self.info
	}

	/// The group creation this producer shares with its [`Requests`].
	pub(super) fn writer(&self) -> Writer<'_> {
		Writer(&self.state, None)
	}

	/// [`Requests::create_group`] without holding a handle: for tests of a cache that takes
	/// groups in any order, which leaves the keys below it neither owed nor skipped.
	#[cfg(all(test, feature = "async"))]
	pub(crate) fn create_group(&self, frame: frame::Frame) -> Result<group::Producer> {
		self.writer().create_group(frame)
	}

	/// Create group `group` with no frame yet, as a received GROUP header opens it: for tests
	/// that write its frames themselves.
	#[cfg(any(test, feature = "_fuzz"))]
	pub(crate) fn create_empty(&self, group: group::Info) -> Result<group::Producer> {
		self.writer().create_unopened(group)
	}

	/// Create group `key` and finish it with no frame.
	#[cfg(test)]
	#[track_caller]
	pub(crate) fn put_empty(&self, key: u64) {
		self.create_empty(group::Info { start: key }).unwrap().finish().unwrap();
	}

	/// Create group `key` and finish it with one frame, presented at its key in milliseconds.
	#[cfg(all(test, feature = "async"))]
	#[track_caller]
	pub(crate) fn put_group(&self, key: u64, payload: impl crate::IntoBytes) {
		let mut group = self.create_empty(group::Info { start: key }).unwrap();
		group.put(payload);
		group.finish().unwrap();
	}

	/// Create group `key` as a fill brings it: fetched, so it sets no live edge.
	#[cfg(test)]
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn create_fetched(&self, key: u64) -> Result<group::Producer> {
		self.modify()?
			.insert_group_request(key, group::Bounds::default(), None)?
			.ok_or(Error::Duplicate)
	}

	/// [`Self::create_empty`], unless another live group already holds the start.
	#[cfg(test)]
	pub(crate) fn claim_empty(&self, group: group::Info) -> Result<Option<group::Producer>> {
		self.writer().claim_unopened(group)
	}

	/// A group at `group.start` with no frame yet, unless a live group holds it: a received
	/// copy whose frames arrive after it opens.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "session-only"))]
	pub(crate) fn claim_unopened(&self, group: group::Info) -> Result<Option<group::Producer>> {
		self.writer().claim_unopened(group)
	}

	/// A received copy starts at its wire offset before any reader can see it; see
	/// [`Writer::create_group_at`].
	#[cfg(feature = "async")]
	pub(crate) fn create_group_at(&self, group: group::Info, start: u64, passed: ops::Range<u64>) -> Result<Received> {
		self.writer().create_group_at(group, start, None, passed)
	}

	/// [`Self::create_group_at`] for a copy that answers a fill on a subscription of its own,
	/// asked under `budget`, `Duration::MAX` for none.
	#[cfg(feature = "async")]
	pub(crate) fn fill_group_at(&self, group: group::Info, start: u64, budget: Duration) -> Result<Received> {
		self.writer().create_group_at(group, start, Some(budget), 0..0)
	}

	/// Create the next group, after every group this track holds, whose first frame is `frame`,
	/// whose timestamp is where the group starts.
	///
	/// A timed track converts that timestamp into its timescale, as [`Self::write_frame`] does; a
	/// scale-less track takes [`Timestamp::unscaled`] at the group's key. A timestamp that
	/// doesn't match the track, or that its scale can't hold, is [`StreamError::TimestampMismatch`].
	///
	/// Appending says the producer will not go back, so it skips every start below the new
	/// group that it never produced or dropped, from just past its previous append (from 0
	/// before the first, even after [`Requests::create_group`]), as [`Requests::skip_groups`]
	/// would: consecutive appends name the span between their starts. A drop given there stays
	/// a drop. The skipped starts are then final: creating one is refused. A start at or before
	/// a group this track holds, below an earlier append, or at or below the latest frame of the
	/// group before it or inside that group's finished span ([`group::Producer::finish_at`]) is
	/// [`StreamError::TimestampMismatch`], like a rewound frame (a skipped start is
	/// [`Error::Skipped`]), refused before the append skips or records anything.
	///
	/// The same broadcast, track, and group start must always name the same content.
	/// Keep starts moving forward for new content or use a fresh track name or broadcast
	/// identity. In debug builds a local broadcast remembers recent names and logs a
	/// rewind or a changed first frame at the last appended start, without rejecting it.
	/// This includes first frames committed through [`Self::append_frame`]. Rewinds are
	/// reported once per publication. Release builds keep no such history.
	pub fn append_group(&self, mut frame: frame::Frame) -> Result<group::Producer> {
		let (group, timestamp) = self.append_first(frame.timestamp, frame.payload.len() as u64, false)?;
		frame.timestamp = timestamp;
		#[cfg(debug_assertions)]
		let reuse = self.state.read().reuse.get().cloned();
		#[cfg(debug_assertions)]
		let append = reuse.map(|check| (check, frame.payload.clone()));
		let group = open_with(group, frame)?;
		#[cfg(debug_assertions)]
		if let Some((check, payload)) = append {
			check.append(timestamp.value(), payload);
		}
		Ok(group)
	}

	/// Append a group to a [metadata copy](broadcast::Producer::serve_meta) with its first
	/// frame's header. The timestamp and plain byte length must match the payload frame.
	/// Write subsequent headers with [`group::Producer::write_header`].
	pub fn append_header(&self, header: frame::Info) -> Result<group::Producer> {
		let (group, timestamp) = self.append_first(header.timestamp, header.size, true)?;
		open_header(group, frame::Info { timestamp, ..header })
	}

	/// [`Self::append_group`] with its first frame streamed: the group exists once this
	/// returns, and [`frame::Producer::finish`] hands it back to write the rest.
	pub fn append_frame(&self, frame: frame::Info) -> Result<frame::Producer> {
		let (group, timestamp) = self.append_first(frame.timestamp, frame.size, false)?;
		// It ends the group itself when it refuses the frame.
		let frame = group.create_frame(frame::Info { timestamp, ..frame })?;
		#[cfg(debug_assertions)]
		let frame = frame.with_reuse(self.state.read().reuse.get().cloned());
		Ok(frame)
	}

	/// Validate the first frame and reserve its group with one track lock.
	fn append_first(&self, timestamp: Timestamp, size: u64, meta: bool) -> Result<(group::Producer, Timestamp)> {
		if size > group::MAX_CACHE_BYTES {
			return Err(Error::Stream(StreamError::FrameTooLarge));
		}
		let state = self.modify()?;
		if state.meta != meta {
			return Err(Error::Stream(StreamError::NotSupported));
		}
		let timestamp = self.info.rescale(timestamp)?;
		let group = self.append_locked(state, timestamp.value(), Some(timestamp))?;
		Ok((group, timestamp))
	}

	/// [`Self::append_group`] with no frame yet, as a received GROUP header opens it: for tests
	/// that write its frames themselves.
	#[cfg(test)]
	pub(crate) fn append_empty(&self, start: Timestamp) -> Result<group::Producer> {
		let state = self.modify()?;
		let start = self.info.rescale(start)?.value();
		self.append_locked(state, start, None)
	}

	/// The next group at `start`, the group's key in the track's timescale, with no frame yet:
	/// the key of the `first` frame that will start it, if known.
	fn append_locked(
		&self,
		mut state: kio::Mut<'_, TrackState>,
		start: u64,
		first: Option<Timestamp>,
	) -> Result<group::Producer> {
		// Reserved, so every group fits an exclusive range.
		if start == u64::MAX {
			return Err(coding::BoundsExceeded.into());
		}
		if state.data.max_key.is_some_and(|max| start <= max) {
			return Err(Error::Stream(StreamError::TimestampMismatch));
		}
		if let Some(fin) = state.final_key()
			&& start >= fin
		{
			return Err(Error::Closed);
		}
		if state.refuse_skipped(start) {
			return Err(Error::Skipped);
		}
		// Below the head an append settled: the producer said it will not go back.
		if state.data.production.appended.is_some_and(|head| start < head) {
			return Err(Error::Stream(StreamError::TimestampMismatch));
		}
		// Inside a neighbor's span, refused before the append records anything; frame 0 checks
		// it again as it lands.
		if let Some(first) = first
			&& let Err(err) = state.cache.spans().neighbors(start, Rule::Strict).admit(start)
		{
			// Only payload frames feed the ingress meter.
			if !state.meta {
				state
					.data
					.ingress
					.meter()
					.opened(state.data.ingest.timing(), start, first);
			}
			return Err(err);
		}

		let group = state.new_group(group::Info { start }, self.info.clone(), true);
		state.cap(&group.handle())?;
		state.commit_group(&group.handle(), state::Placement::Append);
		state.appended(start);
		let deferred = state.deferred();
		drop(state);
		deferred.wake();

		Ok(group.publish())
	}

	#[cfg(all(test, feature = "async"))]
	pub(super) fn append_key(&self, start: u64) -> Result<group::Producer> {
		self.append_locked(self.modify()?, start, None)
	}

	/// [`Self::append_empty`] one past every group this track holds, or at 0 on an empty
	/// track: for tests that count groups rather than time them.
	#[cfg(any(test, feature = "_fuzz"))]
	pub(crate) fn append_next(&self) -> Result<group::Producer> {
		let state = self.modify()?;
		let start = state.next_key();
		self.append_locked(state, start, None)
	}

	/// Append a group holding only `frame`, whose timestamp is where the group starts.
	///
	/// The timestamp is converted into the track's timescale. On a scale-less track it is
	/// [`Timestamp::unscaled`] at the group's key. The group finishes after its frame,
	/// since nothing says where it ends (see [`group::Producer::finish`]).
	#[deprecated(note = "use append_group(frame).finish_at(end), passing the next group's start for live timed tracks")]
	pub fn write_frame(&mut self, frame: frame::Frame) -> Result<()> {
		#[expect(deprecated, reason = "the deprecated shorthand keeps its behavior until 0.23")]
		self.append_group(frame)?.finish()?;
		Ok(())
	}

	/// End the track after its highest group, or after the highest group
	/// [`Requests::drop_groups`] gave up above it, returning the [`Finished`] track: no group at
	/// or above that end can be created, but an older group below it still can. The keys
	/// between the highest group and that drop that were never produced are skipped, so a
	/// track that wrote groups 0 to 5 and dropped 8 and 9 ends at 10, with 6 and 7 skipped.
	///
	/// Other clones of this producer stay open handles, and refuse a group at or past the end
	/// with [`Error::Closed`]. Fails with [`Error::Closed`] if the track already declared an
	/// end, or with the abort error.
	pub fn finish(self) -> Result<Finished> {
		self.finish_shared()?;
		Ok(Finished { producer: self })
	}

	/// [`Self::finish`] through a shared handle, which a session keeps to take the lower
	/// groups still in flight.
	///
	/// On a received copy whose end was already declared, this settles the wait for its tail:
	/// the session has every group stream it will get, preserving the declared boundary even
	/// when trailing keys were skipped, dropped, or never asked.
	pub(crate) fn finish_shared(&self) -> Result<()> {
		// A session settles its copy as soon as its tail does, and again as it finishes.
		if let Outcome::Ending(declared) = &self.state.read().outcome
			&& declared.tail == TailState::Settled
		{
			return Ok(());
		}
		let mut state = self.modify()?;
		if let Outcome::Ending(declared) = &mut state.outcome
			&& declared.tail.is_received()
		{
			declared.tail = TailState::Settled;
			let fin = declared.at.final_key();
			state.latch_settled();
			if let Some(fin) = fin {
				state.cache.wakes().arrived(0..fin);
			}
			return Ok(());
		}
		state.finish_local()
	}

	/// Declare the track's exclusive end, possibly ahead of the live edge.
	///
	/// `end` is the first position that will never be produced. [`Position::group`]
	/// ends before a group, so a track whose last group is 89 finishes at
	/// `Position::group(90)`. A mid-group end such as `{ group: 89, frame: 5 }` also
	/// caps group 89 at frames 0 to 4. Passing an end beyond the live edge records a
	/// known ending before the remaining groups arrive (e.g. learning a track ends at
	/// group 89 while only 87 has been received).
	///
	/// Groups and frames below `end` may still be created afterwards; anything at or past
	/// it is rejected ([`Error::Closed`]). An end that would orphan a group or frame that
	/// already exists, or a group [`Requests::drop_groups`] gave up, is
	/// [`Error::ProtocolViolation`]; on a copy a session received, a drop its wire gave there
	/// is forgotten instead. Consumers only see end-of-stream
	/// once the live edge reaches the end's group, where a [`Requests::drop_groups`] above the
	/// newest group moves the edge as a produced group would. Use [`Self::finish`] to finish at the live
	/// edge, or past it when [`Requests::drop_groups`] gave up a higher group.
	///
	/// Repeating the declared end is a no-op, and a mid-group end may refine the group
	/// boundary it falls just before (a peer may name only the boundary first). Any other
	/// second end is [`Error::ProtocolViolation`].
	///
	/// On a copy a session received, groups below the end may still be in flight:
	/// readers wait for a missing one until a grace passes, the subscription's max delay
	/// or one second without one, before ending at the boundary.
	pub fn finish_at(&mut self, end: Position) -> Result<()> {
		let mut state = self.modify()?;
		// A received copy's readers wait out a grace for groups still in flight below its end.
		let tail = match state.data.upstream.anchors.received() {
			true => TailState::Pending(state.cache.pool().now_wall()),
			false => TailState::Local,
		};
		match std::mem::take(&mut state.outcome) {
			Outcome::Open => {
				state.refuse_dropped_past(end)?;
				state.declare(end, tail, false)?;
				#[cfg(debug_assertions)]
				if let (Some(check), Some(fin)) = (state.reuse.get(), end.final_key()) {
					check.finish(fin);
				}
				Ok(())
			}
			Outcome::Ending(declared) if declared.at == end => {
				state.outcome = Outcome::Ending(declared);
				Ok(())
			}
			Outcome::Ending(declared)
				if declared.at.frame == 0 && end.frame != 0 && end.final_key() == Some(declared.at.group) =>
			{
				let keep = match declared.tail {
					TailState::Local => tail,
					other => other,
				};
				let refined = state.declare(end, keep, declared.settled());
				if refined.is_err() {
					state.outcome = Outcome::Ending(declared);
				}
				refined
			}
			outcome => {
				state.outcome = outcome;
				Err(Error::ProtocolViolation)
			}
		}
	}

	/// Declare the first group the live feed serves (the wire's SUBSCRIBE_START,
	/// or the start the subscription itself requested): groups below `key`
	/// are not waited for, so a reader waiting for one fails over instead of
	/// stalling. One may still arrive late, and a fetch can still retrieve them.
	///
	/// Scoped to the current subscription's demand, so a later declaration
	/// replaces this one in either direction: a re-subscription may start
	/// earlier, and a narrowed subscription skips groups an earlier declaration
	/// still promised. Pass `None` to clear it, for demand at the live edge:
	/// its floor is unknown until the feed declares one.
	///
	/// Resolves a start a subscriber session left pending. A publisher's own track declares
	/// nothing this way: it drops what it no longer has with [`Requests::drop_groups`].
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "session-only"))]
	pub(crate) fn start_at(&mut self, key: impl Into<Option<u64>>) -> Result<()> {
		let start = key.into().map_or(FeedStart::Unknown, FeedStart::Declared);
		self.modify()?.set_start(start);
		Ok(())
	}

	/// [`Self::start_at`] a start the publisher resolved from its subscriber's budget. An
	/// update can cross the response, so that budget is unknown: every older group stays
	/// fillable, and a fill that finds none ends empty.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn start_resolved(&mut self, key: u64) -> Result<()> {
		self.modify()?.set_start(FeedStart::Resolved {
			start: key,
			limited: false,
		});
		Ok(())
	}

	/// [`Self::start_resolved`] a start asked under a max age, on a wire that names none of the
	/// `stale` groups it left out below `key`: given up as `hole` says for a reader within that
	/// max age, while a wider one may still be brought them.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn start_limited(&mut self, key: u64, stale: ops::Range<u64>, hole: &Hole) -> Result<()> {
		let mut state = self.modify()?;
		state.set_start(FeedStart::Resolved {
			start: key,
			limited: true,
		});
		if !stale.is_empty() {
			// A stale verdict ends no copy still arriving.
			Writer::give_up_held(&mut state, stale, hole, false);
		}
		Ok(())
	}

	/// Mark this track as a copy received from a remote publisher, before writing to it.
	///
	/// Its declared end waits for groups still in flight below it; see [`Self::finish_at`].
	/// Its readers' time starts and live joins resolve against what it holds, unless its
	/// session's wire reports where its publisher placed them (see [`Self::anchored`]).
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(crate) fn received(&self) {
		self.received_from(false);
	}

	/// Mark a copy received over moq-transport before exposing it to readers.
	#[cfg(feature = "async")]
	pub(crate) fn received_moq_transport(&self) {
		self.received_from(true);
	}

	pub(super) fn received_from(&self, moq_transport: bool) {
		if let Ok(mut state) = self.modify() {
			state.data.upstream.moq_transport = moq_transport;
			if state.data.upstream.anchors == Anchors::Local {
				state.data.upstream.anchors = Anchors::Refused;
				state.data.upstream.placing += 1;
			}
		}
	}

	/// Let this received copy's readers resolve time starts and live joins as its publisher
	/// does, for a wire that reports where each range starts and media time and asks for
	/// every group the budget allows.
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(crate) fn anchored(&self) {
		if let Ok(mut state) = self.modify() {
			state.data.upstream.anchors = Anchors::Wire;
			state.data.upstream.placing += 1;
		}
	}

	/// Have this received copy wait on its wire for every start rather than give a gap up once
	/// its grace passes: a lite-07 publisher names each one, with a group, its GROUP_END, a skip,
	/// a drop, or the track's end.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn proven(&self) {
		if let Ok(mut state) = self.modify() {
			state.data.upstream.proven = true;
			state.data.production.arrivals.prove();
		}
	}

	/// Have this lite-07 copy say nothing of the live edge until [`Self::answer_edge`]: it is
	/// accepted live, so its readers read what lands before its upstream says where the feed
	/// is. See [`Subscriber::knows_edge`].
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(crate) fn await_edge(&self) {
		if let Ok(mut state) = self.modify() {
			state.data.upstream.edge = EdgeSource::Answer { answered: false };
		}
	}

	/// Have this lite copy from before lite-07 say nothing of the live edge until it holds a live
	/// group: no answer on those wires says where the feed is, so its first group does.
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(crate) fn edge_from_groups(&self) {
		if let Ok(mut state) = self.modify() {
			state.data.upstream.edge = EdgeSource::FirstGroup { shown: false };
		}
	}

	/// Record that this lite-07 copy's upstream said where the live feed is, or that it holds
	/// nothing, once what it said is recorded; see [`Self::await_edge`].
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(crate) fn answer_edge(&self) {
		if let Ok(mut state) = self.modify()
			&& state.data.upstream.edge == (EdgeSource::Answer { answered: false })
		{
			state.data.upstream.edge = EdgeSource::Answer { answered: true };
		}
	}

	/// Have this received copy's readers ask no fills below the start its publisher resolved
	/// from the budget, for a wire whose fills and timestamps cannot bound them by it, except an
	/// unlimited reader once the feed's end is known.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn fills_from_start(&self) {
		if let Ok(mut state) = self.modify() {
			state.data.upstream.fills_from_start = true;
		}
	}

	/// Record where the upstream publisher started each of this lite-07 copy's live history
	/// ranges, as `(time, start)` by the time each asked from (0 for the oldest group), `None`
	/// for one with no group to deliver at or before its time, replacing the last set. A
	/// reader's time start this copy cannot place among its own groups resolves to the range
	/// asked from it: a start at or before the time names the group containing it, one past the
	/// time starts the range there, and no start says no group at or before the time is left.
	/// One naming a group [skipped since it was asked](Self::skipped_since) is not to be reported.
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(crate) fn time_starts(&self, starts: impl IntoIterator<Item = (u64, Option<u64>)>) {
		let mut merged: BTreeMap<u64, TimeStart> = BTreeMap::new();
		for (time, start) in starts {
			let held = merged.entry(time).or_default();
			if let Some(start) = start {
				held.start = Some(held.start.map_or(start, |held| held.min(start)));
			}
			held.past |= start.is_none_or(|start| start > time);
		}
		if let Ok(mut state) = self.modify() {
			let answered = state.tail_answers(&merged);
			// An ended copy's probe may repeat what the live subscription said before the end.
			if answered.is_empty() && state.data.upstream.time_starts == merged {
				return;
			}
			state.answer_tail(answered);
			state.data.upstream.time_starts = merged;
			state.data.upstream.placing += 1;
		}
	}

	/// The revision of the groups given up, which [`Self::skipped_since`] compares from.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn drops_revision(&self) -> u64 {
		self.state.read().data.drops.changes.revision()
	}

	/// How often an answer [`Self::time_starts`] reported was withdrawn, as the publisher skipped the
	/// group it names: one that still stands is reported again.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn retractions(&self) -> u64 {
		self.state.read().subscriptions.lock().retractions()
	}

	/// Whether the publisher may have skipped `group` since drops `revision`: an answer from a range asked
	/// then may name it as it was before, while a group below contains the time. One from a range
	/// asked later rightly names it: where the group below ends.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn skipped_since(&self, group: u64, revision: u64) -> bool {
		self.state.read().skipped_since(group, revision)
	}

	/// Watch exactly `groups`, those the session's answers name, so [`Self::skipped_since`] is exact for
	/// each from here on: a skip the copy has no room to remember is still heard, and no other passes
	/// for it.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn watch_skips(&self, groups: impl IntoIterator<Item = u64>) {
		self.state.read().data.drops.watch_skips(groups);
	}

	/// Report the demand to the session again even if it reads the same, as an answer some reader
	/// may wait on places nobody.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn ask_again(&self) {
		let subscriptions = self.state.read().subscriptions.clone();
		let mut wakes = subscriptions.lock().retract();
		wakes.wake();
	}

	/// Fail the readers of this lite-07 copy waiting now on time start `time` with `err`, as its
	/// upstream refused the range asked to place it, the way a refused fill fails the readers
	/// of its groups. A reader waiting on it later asks again.
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(crate) fn refuse_time(&self, time: u64, err: Error) {
		let subscriptions = self.state.read().subscriptions.clone();
		// Woken once the lock is released, so a watcher reading the demand at once finds it free.
		let mut wakes = subscriptions.lock().refuse(time, err);
		wakes.wake();
		// Recorded first, so a reader woken here finds it.
		if let Ok(mut state) = self.modify() {
			state.data.upstream.placing += 1;
		}
	}

	/// Record the oldest group the upstream publisher said it holds, as it answered a live range
	/// of this lite-07 copy reaching back past every group: where a reader's live join starts.
	/// `None` while no live range that was answered does, so one waits.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn report_oldest(&self, oldest: Option<super::Oldest>) {
		// Unchanged wakes nobody: every write wakes the readers.
		if self.state.read().data.upstream.oldest == oldest {
			return;
		}
		if let Ok(mut state) = self.modify() {
			state.data.upstream.oldest = oldest;
		}
	}

	/// Record how far the live ranges of this lite-07 copy that its upstream answered follow the
	/// live edge, once the largest each named is recorded: a reader's live join they cover starts at
	/// the latest group this copy knows of. `None` while none does, so one waits.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn report_latest(&self, latest: Option<super::Latest>) {
		// Unchanged wakes nobody: every write wakes the readers.
		if self.state.read().data.upstream.latest == latest {
			return;
		}
		if let Ok(mut state) = self.modify() {
			state.data.upstream.latest = latest;
			state.data.upstream.latest_from = state.latest_live();
		}
	}

	/// Have this received copy's readers start a time anchor at the group starting there,
	/// held or not, for a wire whose publisher starts one at the first group at or after it.
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(crate) fn starts_at_keys(&self) {
		if let Ok(mut state) = self.modify() {
			state.data.upstream.starts_at_keys = true;
			state.cache.spans().sequenced();
			state.data.upstream.placing += 1;
		}
	}

	/// Record that the publisher has no copy of `groups`, at any start; the public form is
	/// [`Requests::drop_groups`].
	#[cfg(any(test, feature = "_fuzz"))]
	pub(crate) fn drop_groups(&self, groups: ops::Range<u64>) {
		self.give_up(groups, Hole::Drop);
	}

	/// Skip `groups` at any start; the public form is [`Requests::skip_groups`].
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "session-only"))]
	pub(crate) fn skip_groups(&self, groups: ops::Range<u64>) {
		self.skip_received(groups);
	}

	/// [`Self::skip_groups`], returning the cached keys it left alone: a skip naming a
	/// group that finished whole contradicts it, which a subscriber reports.
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "session-only"))]
	pub(crate) fn skip_received(&self, groups: ops::Range<u64>) -> RangeSet<u64> {
		self.writer().skip_received(groups)
	}

	/// Account for `groups`, which the upstream subscription feeding this copy dropped for
	/// itself alone; see [`Writer::drop_received`].
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(crate) fn drop_received(&self, groups: ops::Range<u64>, writers: Vec<group::Handle>) {
		self.writer().drop_received(groups, writers);
	}

	/// The parts of `groups` recorded skipped, never to be produced: a cost in the skipped
	/// runs it overlaps, not its length.
	#[cfg(test)]
	pub(crate) fn skipped(&self, groups: ops::Range<u64>) -> RangeSet<u64> {
		self.state.read().skipped_in(groups)
	}

	/// The keys of `groups` the pool could not hold for a reader if recovered again (see
	/// [`TrackState::unholdable`]): each would be evicted again as it lands.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn unholdable(&self, groups: ops::Range<u64>) -> RangeSet<u64> {
		self.state.read().unholdable(groups)
	}

	/// Whether a reader owed a group the cache cannot hold for it still gets it, on a flight (see
	/// [`TrackState::flies_lost`]).
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn flies_lost(&self) -> bool {
		self.state.read().flies_lost()
	}

	/// Forget every run held as stale, and every run the subscription it replaces dropped for
	/// itself alone: a new upstream subscription judges them afresh, and may deliver them, so
	/// they are unknown again, and a reader that wants one fills it.
	/// Returns the runs forgotten; a group that arrived since its stale drop replaced it, so
	/// it is not among them.
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(crate) fn supersede_stale(&self) -> RangeSet<u64> {
		let Ok(mut state) = self.modify() else {
			return RangeSet::new();
		};
		state.supersede_stale()
	}

	/// Forget what was given up in `groups`, as the cache pool's expiry or debt does.
	#[cfg(all(test, feature = "async"))]
	pub(crate) fn forget_drops(&self, groups: ops::Range<u64>) {
		self.modify().unwrap().forget_drops(groups);
	}

	/// End only the writers owned by the subscription that sent an untyped drop.
	#[cfg(feature = "async")]
	pub(crate) fn abort_legacy(writers: Vec<group::Handle>) {
		Writer::abort_open(writers, &Hole::superseded());
	}

	/// The sending subscription already ended its writers. Preserve any arriving recovery.
	#[cfg(feature = "async")]
	pub(crate) fn legacy_gap(&self, groups: ops::Range<u64>) {
		if let Ok(mut state) = self.modify() {
			Writer::give_up_held(&mut state, groups, &Hole::superseded(), false);
		}
	}

	/// The parts of `groups` a fill of whole groups out, queued or taken, still owes.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn fills_owe(&self, groups: ops::Range<u64>) -> RangeSet<u64> {
		// Unlocked from the track before the fills, as their other readers do.
		let fills = self.state.read().data.fills.clone();
		fills.read().owing(groups)
	}

	/// Record `groups` given up as `hole` describes, returning the runs recorded; see
	/// [`Writer::give_up`].
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(crate) fn give_up(&self, groups: ops::Range<u64>, hole: Hole) -> RangeSet<u64> {
		self.writer().give_up(groups, hole)
	}

	/// Readers get nothing from the cache until [`Self::set_live`]: the upstream
	/// subscription ended with this copy still held, so what it cached may go stale.
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(crate) fn set_idle(&mut self) {
		if let Ok(mut state) = self.modify() {
			state.set_idle();
		}
	}

	/// The route answered with its largest position, `None` for nothing yet, and the first
	/// group its feed serves when the answer names it; see [`Self::set_idle`]. Readers
	/// resume once the cache shows the largest position. A no-op unless idle, but for
	/// recording the largest: with `finished`, whether its group ended there, it is the
	/// track's largest from then on; `None` for a largest in IETF Object IDs, which do not
	/// count frames.
	///
	/// [`Error::MalformedTrack`] when the answer is behind the cache (no Largest while the
	/// copy shows groups, or a Largest before its newest position): the cache is likely
	/// another track, so the caller fails the copy and the next request builds a fresh one.
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(crate) fn set_live(
		&mut self,
		largest: Option<Position>,
		finished: Option<bool>,
		start: Option<u64>,
	) -> Result<()> {
		match self.modify() {
			Ok(mut state) => state.set_live(largest, finished, start),
			Err(_) => Ok(()),
		}
	}

	/// [`Self::set_live`] for a feed that serves no group from `largest`'s on, such as a
	/// bounded subscription of history: readers resume at once, live joins measuring from
	/// `largest`'s group, or from the first the feed sends when the answer did not know it.
	/// A no-op unless idle, but for recording the largest.
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(crate) fn set_live_ahead(
		&mut self,
		largest: Option<Position>,
		finished: Option<bool>,
		start: Option<u64>,
	) -> Result<()> {
		match self.modify() {
			Ok(mut state) => state.set_live_ahead(largest, finished, start),
			Err(_) => Ok(()),
		}
	}

	/// [`Self::set_live`] for an answer with no Largest, where `first`, the first group the
	/// feed sent, stands in for it. The cache is not judged against it. A no-op unless idle.
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(crate) fn set_live_from(&mut self, first: Position, start: Option<u64>) {
		if let Ok(mut state) = self.modify() {
			state.set_live_from(first, start);
		}
	}

	/// Which groups a subscription upstream feeds this copy. Only the session knows, from its
	/// own state; the cache never tells. A bounded read's holes in history the copy reached
	/// that `fed` leaves out are misses at once, and while nothing feeds it, it reads the
	/// cache whether or not the copy is idle.
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(crate) fn set_fed(&self, fed: Fed) {
		self.set_fed_beside(fed, RangeSet::new());
	}

	/// [`Self::set_fed`] while the demand's ranges may still deliver `unplaced`, once the
	/// publisher says where they start: no read waits for those groups, but the route owes
	/// them to a standby that saw another deliver one.
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(crate) fn set_fed_beside(&self, fed: Fed, unplaced: RangeSet<u64>) {
		self.set_fed_beside_with_live(fed, unplaced, false);
	}

	/// [`Self::set_fed_beside`] with whether the feed contains a live join. A live join that ends
	/// at a finite group still follows the live edge to that end, so it is not bounded history.
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(crate) fn set_fed_beside_with_live(&self, fed: Fed, unplaced: RangeSet<u64>, has_live_join: bool) {
		// Unchanged wakes nobody: every write wakes the readers.
		let (refed, replaced) = {
			let state = self.state.read();
			let upstream = &state.data.upstream;
			(upstream.fed != fed, upstream.unplaced != unplaced)
		};
		if !refed && !replaced {
			return;
		}
		if let Ok(mut state) = self.modify() {
			if refed {
				// What sat here unfed may be long past at the publisher, whatever this feed brings.
				state.mark_unfed_lapsed();
			}
			let newest = state.data.newest_produced;
			let upstream = &mut state.data.upstream;
			upstream.unplaced = unplaced;
			if fed.is_bounded()
				&& !has_live_join
				&& !upstream.moq_transport
				&& matches!(upstream.edge, EdgeSource::FirstGroup { .. })
			{
				upstream.bounded_feed_seen = true;
				upstream.bounded_feed_latest = newest;
			}
			if refed {
				upstream.fed = fed;
				upstream.fed_revision += 1;
			}
		}
	}

	/// The feed accounted for all it `asked`. Each group of it that never came is given up, as a
	/// miss judged by at most `cap`, so a reader within the range ends. That says nothing of the
	/// groups outside it: a reader of one asks upstream again.
	#[cfg(feature = "async")]
	pub(crate) fn settle_range(&self, asked: Settled, cap: Option<u64>) {
		let Ok(mut state) = self.modify() else { return };
		let Settled { start, end, budget, .. } = asked;
		state.data.upstream.settled = Some(asked);
		let hole = Hole::missed(max_of(budget)).capped(cap);
		let mut from = start.unwrap_or(end);
		let accounted: Vec<_> = state.data.production.arrivals.accounted(from..end).collect();
		for run in accounted {
			Writer::give_up_held(&mut state, from..run.start, &hole, false);
			from = run.end;
		}
		Writer::give_up_held(&mut state, from..end, &hole, false);
	}

	/// Whether an earlier feed already accounted for all that one asking these would bring; see
	/// [`Self::settle_range`].
	#[cfg(feature = "async")]
	pub(crate) fn settled(&self, start: Option<u64>, end: Option<u64>, budget: Duration) -> bool {
		let settled = self.state.read().data.upstream.settled;
		settled
			.zip(end)
			.is_some_and(|(settled, end)| settled.covers(start, end, budget))
	}

	/// Whether `subscription` reads only history this copy already reached, which its fills
	/// answer without a subscription upstream.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn reached(&self, subscription: &Subscription) -> bool {
		self.state.read().reached(subscription)
	}

	/// The end, exclusive, of the history this copy reached; see [`Self::reached`].
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn reached_end(&self) -> Option<u64> {
		self.state.read().reached_end()
	}

	/// The groups the cache holds and still serves in `span` that are still open and owed to
	/// a reader: one holds it, or none has yet and a cursor admits it (see
	/// [`group::Handle::poll_released`]).
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(crate) fn owed_groups(&self, span: ops::Range<u64>) -> Vec<group::Handle> {
		let groups: Vec<_> = {
			let state = self.state.read();
			(state.data.lookup.range(span))
				.filter(|(_, slot)| slot.serves_end())
				.map(|(_, slot)| slot.serving().clone())
				.collect()
		};
		// Judged unlocked: owing a group polls this track's state.
		let waiter = kio::Waiter::noop();
		groups
			.into_iter()
			.filter(|group| group.poll_released(&waiter).is_pending())
			.collect()
	}

	/// The group of the newest Largest Object the upstream publisher's answers reported,
	/// kept however far the cache has moved past it: every group below it is history there.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn reported_group(&self) -> Option<u64> {
		self.state.read().data.upstream.object_edge.map(|((group, _), _)| group)
	}

	/// The live feed's route answered that it reaches `group`: a live join measures from it,
	/// rather than from whichever group lands first. A no-op unless live.
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(crate) fn report_edge(&self, group: u64) {
		// Most answers repeat an edge already recorded: skip the write lock that wakes every reader.
		if let Feed::Live {
			first: Some(_),
			edge: Some(edge),
		} = self.state.read().data.upstream.feed
			&& edge >= group
		{
			return;
		}
		if let Ok(mut state) = self.modify()
			&& let Feed::Live { first, edge } = &mut state.data.upstream.feed
		{
			*edge = (*edge).max(Some(group));
			first.get_or_insert(group);
		}
	}

	/// An upstream subscription feeding this copy asks a live join under `budget`, before it
	/// reaches the wire: that upstream may judge a group too old under it from then on.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn judge_under(&self, budget: Duration) {
		if self
			.state
			.read()
			.data
			.upstream
			.judging
			.is_some_and(|judging| judging <= budget)
		{
			return;
		}
		if let Ok(mut state) = self.modify() {
			state.data.upstream.judging = Some(
				state
					.data
					.upstream
					.judging
					.map_or(budget, |judging| judging.min(budget)),
			);
		}
	}

	/// Record the upstream Object ID separately from the frame ordinal readers count.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn report_object(&self, group: u64, object: u64) {
		if let Ok(mut state) = self.modify() {
			// A frame received past the report outdates it on arrival. A frame's ordinal never
			// exceeds its Object ID, so one past the reported object proves the report stale.
			if state
				.cache
				.largest()
				.is_some_and(|largest| largest > Position { group, frame: object })
			{
				return;
			}
			let edge = state.object_edge().max(Some((group, object)));
			state.cache.advance_largest(Position::group(group));
			let mark = state.cache.largest().unwrap_or(Position::group(group));
			state.data.upstream.object_edge = edge.map(|edge| (edge, mark));
		}
	}

	/// The source reported its largest frame, which [`Self::largest`] follows before the
	/// frame itself arrives, and whether its group ended there, which a relay forwards. A
	/// hint about the edge: it never makes the frame readable.
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(crate) fn report_largest(&self, largest: Position, finished: bool) {
		self.state.read().report_answer(Some(largest), Some(finished));
	}

	/// Whether readers may take from the cache; see [`Self::set_idle`].
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn is_live(&self) -> bool {
		self.state.read().data.upstream.feed.is_live()
	}

	/// While idle, the newest group cached when the track went idle: a route asked from
	/// its head sends it again, and its first frame says whether the cache is current.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn idle_newest(&self) -> Option<u64> {
		let state = self.state.read();
		match state.data.upstream.feed {
			Feed::Idle { newest, .. } => newest,
			_ => None,
		}
	}

	/// [`Request::request_start`] for a copy already accepted, which a held copy's next
	/// subscription asks for again.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn request_start(&mut self, key: Option<u64>) -> Result<()> {
		self.modify()?.set_start(FeedStart::Pending(key));
		Ok(())
	}

	/// The cached groups' keys in the order they arrived, which no reader's Group Order changes.
	#[cfg(all(test, feature = "async"))]
	pub(crate) fn arrival_order(&self) -> Vec<u64> {
		let state = self.state.read();
		(state.arrivals_from(0))
			.filter(|entry| state.is_current(entry.key, entry.stamp))
			.map(|entry| entry.key)
			.collect()
	}

	/// Evict group `key` from the cache, as expiry does.
	#[cfg(all(test, feature = "async"))]
	pub(crate) fn evict_expired_group(&self, key: u64) {
		self.modify().unwrap().evict_group(key, group::Abort::Evicted);
	}

	/// Let cached group `key` go as an unfed expiry does: lost to the cache, while a reader
	/// holding it reads on.
	#[cfg(all(test, feature = "async"))]
	pub(crate) fn let_go_group(&self, key: u64) {
		let mut state = self.modify().unwrap();
		let size = state.data.lookup[&key].cache_size();
		state.lose(key, size);
		state.let_go(key);
	}

	/// Force the pool to evict the open or finished group at `key`, if cached.
	/// Readers missing frames see [`StreamError::Evicted`] or retry through [`Requests`].
	///
	/// Behind the `test-support` feature: a test's door, not an API.
	#[cfg(any(test, feature = "test-support"))]
	pub fn evict(&self, key: u64) {
		if let Ok(mut state) = self.modify()
			&& state.data.lookup.contains_key(&key)
		{
			state.evict_for_debt(key);
		}
	}

	/// Forget every group the pool evicted, as a debt or the miss grace does.
	#[cfg(all(test, feature = "async"))]
	pub(crate) fn forget_lost(&self) {
		let mut state = self.modify().unwrap();
		while state.data.eviction.lost.forget_oldest() {}
		state.bill_lost();
	}

	/// The exclusive end, once [`Self::finish`] or [`Self::finish_at`] declared one.
	///
	/// `None` while the track is still open ended. Both methods reject a second end, so
	/// callers that may have already declared one check here first.
	pub fn finished(&self) -> Option<Position> {
		self.state.read().declared()
	}

	/// Abort the track with the given error, for a session or relay resetting it on the wire.
	///
	/// Publishers stop a track by dropping it instead, which carries no error.
	///
	/// Consumes the handle, since nothing can be written to an aborted track. Consumers
	/// still draining get the finished groups, then the abort error. Open groups, fetched
	/// copies included, are aborted with the same error and leave the cache, so a consumer
	/// that already pulled one ends with it too, and their writers fail. The pool's idle expiry (see
	/// [`cache::Config::with_expiry`]) reclaims the rest, the latest group included, so a
	/// stale [`Consumer`] can't pin them in memory forever.
	///
	/// If the declared end had settled (the final key from
	/// [`finish_at`](Self::finish_at) was reached and every group below it finished),
	/// consumers get that end instead of the error, as after [`finish`](Self::finish).
	///
	/// [`finish`](Self::finish) is deliberately not terminal: it declares the final
	/// key, and lower-numbered groups may still be written afterwards.
	pub(crate) fn abort(self, err: Error) -> Result<()> {
		// Unlisted first, so the track leaves the listing before its name is free again.
		self.alive.unlist(false);
		commit_abort(self.modify()?, err, None).abort();
		Ok(())
	}

	/// [`Self::abort`] the track while groups it once settled may be on their way again, as fills
	/// of what its cache let go: every reader short of its end gets `err`, even past a declared
	/// end that settled, rather than a clean end that hides what never came.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn cut(self, err: Error) -> Result<()> {
		self.alive.unlist(false);
		commit_cut(self.modify()?, err).abort();
		Ok(())
	}

	/// Abort the track as an upstream refusal that asked to be tried again after `retry`, so
	/// a relay refuses the readers still waiting with that interval.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn refuse(self, err: Error, retry: Duration) -> Result<()> {
		self.alive.unlist(false);
		commit_abort(self.modify()?, err, Some(retry)).abort();
		Ok(())
	}

	/// Abort an unwanted track, returning the producer unchanged if consumers remain.
	///
	/// For a session that keeps serving a reader that joined since the track went idle on the
	/// upstream subscription it already holds, rather than dropping the producer, which asks
	/// for the track again. Consumer creation and the unwanted check share a lock. `Ok(())`
	/// means the track is closed, including when it was already closed. The abort is the same
	/// as [`Self::abort`]. A reader still in a group it was handed counts as a consumer until
	/// it reads the group's end.
	#[expect(
		clippy::result_large_err,
		reason = "return the owned producer without allocating on an idle check"
	)]
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(crate) fn abort_unwanted(self, err: Error) -> std::result::Result<(), Self> {
		let wanted = match self.state.write_unwanted() {
			kio::Unwanted::Idle(guard) => {
				commit_abort(guard, err, None).abort();
				false
			}
			kio::Unwanted::Closed => false,
			kio::Unwanted::Wanted => true,
		};
		if wanted {
			return Err(self);
		}
		// After the track's own lock is released; a later track of the name, listed in
		// between, keeps its listing.
		self.alive.unlist(false);
		Ok(())
	}

	/// Resolves once the track's outcome is final: `Ok` once its declared end is reached, or the
	/// abort error. Every producer leaving without
	/// either ends it cleanly at its live edge while nobody wants it, and with
	/// [`Error::Dropped`] while a reader does and no broadcast asks for it again.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_closed(&self, waiter: &kio::Waiter) -> Poll<Result<()>> {
		TrackState::settle(self.state.poll_ref(waiter, |state| state.poll_outcome(waiter)))
	}

	/// Poll until the track is aborted, or every producer left; ready with the cause.
	// Sessions stop serving on an abort, but keep taking lower groups past a finish.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn poll_aborted(&self, waiter: &kio::Waiter) -> Poll<Error> {
		TrackState::poll_aborted(&self.state, waiter)
	}

	/// Return true if the track has been closed.
	pub fn is_closed(&self) -> bool {
		self.state.read().is_closed()
	}

	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(crate) fn latest_key(&self) -> Option<u64> {
		self.state.read().data.max_key
	}

	/// The track's largest location: its newest group at the newest frame (0 while empty), `None` before any.
	pub fn largest(&self) -> Option<Position> {
		self.state.read().cache.largest()
	}

	/// Ready once the track holds content past `key`, or is closed: a later group whose
	/// first frame opened or that finished. A frameless group header
	/// does not count, since nothing says the copy reached it yet.
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(crate) fn poll_past(&self, key: u64, waiter: &kio::Waiter) -> Poll<()> {
		let Some(next) = key.checked_add(1) else {
			return Poll::Pending;
		};
		let past = self.state.poll_ref(waiter, |state| {
			if state.shows(next) {
				return Poll::Ready(());
			}
			// A group starting wakes no reader parked on the track, so wait on each one past
			// it that has yet to start.
			let started = state
				.data
				.lookup
				.range(next..)
				.filter(|(_, slot)| slot.is_live())
				.any(|(_, slot)| slot.group.poll_started(waiter).is_ready() && !slot.group.is_aborted());
			match started {
				true => Poll::Ready(()),
				false => Poll::Pending,
			}
		});
		past.map(|_| ())
	}

	/// Return true if this is the same track.
	pub fn is_clone(&self, other: &Self) -> bool {
		self.state.is_clone(&other.state)
	}

	/// Create a weak reference that doesn't prevent auto-close.
	pub(in super::super) fn weak(&self) -> TrackWeak {
		TrackWeak::new(self.name.clone(), &self.state)
	}

	/// Create a [`Demand`]: a cloneable, watch-only handle to this track's
	/// subscriber demand.
	///
	/// Lets a publisher gate work (e.g. on-demand capture) on whether anyone is
	/// subscribed, without the ability to publish frames or close the track. The
	/// handle is weak, so holding one neither keeps the track alive nor pins its
	/// cached groups.
	pub fn demand(&self) -> Demand {
		Demand::new(self.name.clone(), Backend::Cached(self.state.passive()))
	}

	/// Get a consumer handle for this in-process track.
	///
	/// Unlike a wire subscription, the info is already known, so a subscription
	/// opened from this handle resolves immediately.
	pub fn consume(&self) -> Consumer {
		Consumer::new(
			self.name.clone(),
			Backend::Cached(self.state.passive().consume_passive()),
		)
	}

	/// Subscribing to this in-process track, resolving synchronously.
	///
	/// The info is fixed at creation, so there's nothing to wait for (no
	/// SUBSCRIBE_OK round trip). Pass `None` for [`Subscription::default`].
	///
	/// Reads only the groups the subscription's ranges cover. A live join delivers every group
	/// that lands from where it started, and gives up one it would have to wait for once the
	/// widest `max` convicts it, so the default [`Start::LATEST`] starts at the latest group and
	/// never blocks behind a newer one; a history range delivers every group it covers.
	pub fn subscribe(&self, subscription: impl Into<Option<Subscription>>) -> Subscriber {
		let preferences = subscription.into().unwrap_or_default();

		// Info is fixed at creation and survives a close/abort, so read it without
		// requiring a live producer state. If the track already ended, the returned
		// subscriber surfaces the close/abort on its first read; the preferences are
		// simply never registered (nothing aggregates them anymore).
		let info = self.info.clone();
		let subscription = Preferences::register(Backend::Cached(self.state.read()), preferences);

		// Hoisted: an inline `read()` guard would live to the end of the struct literal,
		// deadlocking against the `consume()` below.
		let broadcast = self.state.read().broadcast.clone();
		Subscriber {
			name: self.name.clone(),
			broadcast,
			info,
			inner: Inner::Plain(Cursor::new(self.state.consume(), subscription, None)),
			// A producer-side (in-process) subscribe is not egress: stay untagged.
			stats: stats::Scope::default(),
			stats_sub: Some(stats::Subscription::default()),
			_seat: None,
			largest: Reported::default(),
			arrival_end: 0,
			parks: false,
			held: None,
		}
	}

	/// A non-blocking snapshot of the current aggregate subscription, or `None`
	/// when there are no live subscribers. Unlike [`Self::subscription`], this
	/// doesn't wait for a change or advance the change cursor.
	///
	/// Each live join's `max` in the aggregate is the subscribers' own, capped only by
	/// the local cache ceiling ([`broadcast::Info::cache_duration`]). The publisher
	/// enforces its own [`Info::max_age`], which each reader's lateness budget also
	/// applies, so the demand asked upstream is the same before and after the info lands.
	pub fn subscription(&self) -> Option<Subscription> {
		let state = self.state.read();
		let (subs, bound) = (state.subscriptions.clone(), state.demand_bound());
		drop(state);
		snapshot_subscription(&subs, bound)
	}

	/// The aggregate delivery policy across live subscribers without materializing their ranges.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn policy(&self) -> Option<crate::model::subscription::Policy> {
		let subs = self.state.read().subscriptions.clone();
		subs.lock().policy()
	}

	/// The aggregate subscription once it changes: the most demanding request across all
	/// live subscribers, or `None` once the last one drops. Errors once the track is aborted.
	///
	/// Used by relays to forward downstream demand upstream (e.g. SUBSCRIBE_UPDATE).
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_subscription_changed(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<Subscription>>> {
		// Surface an abort as the stream ending. `poll_closed` parks on the closed
		// waiters, so per-group churn on the track state never wakes this poll.
		if self.state.poll_closed(waiter).is_ready() {
			let abort = self.state.read().outcome.aborted().cloned();
			return Poll::Ready(Err(abort.unwrap_or(Error::Dropped)));
		}

		// Read the bound before locking `subs`, so the aggregation never nests the two locks.
		let state = self.state.read();
		let (subs, bound) = (state.subscriptions.clone(), state.demand_bound());
		drop(state);

		poll_combined_changed(&subs, bound, &mut self.prev_subscription, &mut self.seen_demand, waiter).map(Ok)
	}

	/// Count `seen` as the aggregate already acted on, so
	/// [`Self::poll_subscription_changed`] reports only a change from it: the demand a
	/// subscriber session asked upstream for before accepting the track, or `None`
	/// after abandoning that setup.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn seen_subscription(&mut self, seen: Option<Subscription>) {
		self.prev_subscription = seen;
		self.seen_demand.revision = None;
	}

	/// How long a subscriber session's tail waits for a late group: `budget`, bounded by how
	/// long the publisher keeps one. The aggregate asked upstream is not bounded by it.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn tail_grace(&self, budget: Duration) -> Duration {
		ledger::grace(clamp_max_delay(budget, self.state.read().max_age_bound()))
	}

	/// An empty bill against this track's cache account, for a subscription's tail ledger.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn tail_bill(&self) -> cache::Reader {
		self.state.read().cache.reader()
	}

	/// Create a [`Requests`] handle that serves on-demand fetches of uncached
	/// (old) groups. Most producers never need this; a relay creates one to fetch
	/// past groups from upstream.
	pub fn requests(&self) -> Requests {
		Requests::new(self.name.clone(), self.state.clone())
	}

	pub(super) fn modify(&self) -> Result<kio::Mut<'_, TrackState>> {
		TrackState::modify(&self.state)
	}
}

/// A track whose producer [finished](Producer::finish) it: its end is declared, and it can
/// still take or serve an older group below that end, or be read, but not append.
///
/// Dropping it releases this handle like dropping a [`Producer`]: once no clone is left, the
/// track leaves its broadcast's listing as finished. Its broadcast still answers a read reaching
/// the groups its cache holds, or its [`Requests`] handlers still serve, until neither is left,
/// draining them to its end.
///
/// ```compile_fail,E0599
/// # fn cannot_append(track: moq_net::track::Finished) {
/// let _ = track.append_next();
/// # }
/// ```
#[must_use = "dropping the last handle releases the track, leaving readers only what its cache and handlers keep"]
pub struct Finished {
	pub(super) producer: Producer,
}

impl Finished {
	/// The track's name, unique within its broadcast.
	pub fn name(&self) -> &str {
		self.producer.name()
	}

	/// The parent broadcast this track belongs to.
	pub fn broadcast(&self) -> &broadcast::Info {
		self.producer.broadcast()
	}

	/// The properties this track was created with.
	pub fn info(&self) -> &Info {
		&self.producer.info
	}

	/// Serve on-demand fetches of uncached groups below the end; see [`Producer::requests`].
	pub fn requests(&self) -> Requests {
		self.producer.requests()
	}

	/// Create an empty older group below the end, for tests; see [`Producer::create_empty`].
	#[cfg(test)]
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn create_empty(&self, group: group::Info) -> Result<group::Producer> {
		self.producer.create_empty(group)
	}

	/// Abort the track as a session resetting a finished copy does, for tests; see
	/// [`Producer::abort`].
	#[cfg(test)]
	pub(crate) fn abort(self, err: Error) -> Result<()> {
		self.producer.abort(err)
	}

	/// Resolves once the track's outcome is final; see [`Producer::poll_closed`].
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_closed(&self, waiter: &kio::Waiter) -> Poll<Result<()>> {
		self.producer.poll_closed(waiter)
	}

	/// Get a consumer handle for this in-process track.
	pub fn consume(&self) -> Consumer {
		self.producer.consume()
	}

	/// Subscribe to this in-process track; see [`Producer::subscribe`].
	pub fn subscribe(&self, subscription: impl Into<Option<Subscription>>) -> Subscriber {
		self.producer.subscribe(subscription)
	}
}

/// Serves the groups a track's readers miss, the group-level analogue of
/// [`broadcast::Requests`].
///
/// Most tracks never serve old content, so this capability lives on a dedicated
/// handle rather than [`Producer`]: a relay creates one (via
/// [`Producer::requests`] or [`Request::requests`]) to pull past groups
/// from upstream. While at least one is alive a reader's miss queues a [`FillGroups`] for it
/// to serve; with none, the miss is named dropped, and a cache-miss
/// [`Consumer::fetch_group`] on an accepted track fails fast with `Error::Stream(StreamError::NotFound)`
/// for drops or `Error::Stream(StreamError::Skip)` for declared skips.
/// Keep taking fills until it drops: a reader waits on its fill until it is answered or
/// dropped, so a handle left alive but unread stalls that reader.
///
/// On the track's own publisher a fetch ([`Consumer::fetch_group`], or a peer's bounded read of
/// named groups) also asks for groups past the newest one produced. A handler that may still
/// produce such a group, as a store still recording does, leaves it unanswered while keeping the
/// fill: the live feed delivering it answers the fill. [`FillGroups::drop_groups`] says it never
/// will be.
///
/// A live handle also lets a reader at a frame a group copy shed replay it: a [`FillGroups`] of
/// that one group from that frame asks for a flight, a copy of its own paced by the readers
/// riding it, which they leave for the copy ahead once it holds their frame within reach.
/// Serve it like any group, and stop once nobody reads it: see [`FillGroups::is_wanted`].
pub struct Requests {
	pub(super) name: Arc<str>,
	// Kept to insert served groups into the cache and observe track abort.
	pub(super) state: kio::Producer<TrackState>,
	// The fills this handle drains; its handler count gates queueing. A handler doesn't keep
	// the track alive: the last producer dropping ends it, and the fills with it.
	pub(super) fills: kio::Shared<FillState>,
	// The handler generation it serves, which a renewal retires (see `FillState::retire`).
	pub(super) generation: u64,
	// Whether it serves fills from a frame past a group's first; see [`Self::partial_groups`].
	pub(super) partial: bool,
}

impl Requests {
	/// Declare that this handle serves a fill from any frame: a [`FillGroups`] whose
	/// [`frame_start`](FillGroups::frame_start) is past a group's first frame is answered with
	/// that group's frames from there, as a store or a relay asking for part of a group does.
	///
	/// While such a handle lives, the track's cache treats the frames every reader of a live
	/// group took as a flight away rather than gone: under pool pressure it sheds them before
	/// colder groups, keeping a warm head from frame 0 for joiners. Without one, as for a writer
	/// that only creates groups from their first frame, the cache keeps live groups whole while
	/// they fit, so a late reader never waits on a flight nobody serves.
	pub fn partial_groups(mut self) -> Self {
		if !self.partial {
			self.partial = true;
			self.fills.lock().partial_handler(self.generation);
		}
		self
	}

	/// The writer for an accepted request: before [`Request::accept`] mints its producer, a
	/// fill may have installed provisional info, which is no publisher's to write under.
	pub(super) fn writer(&self) -> Result<Writer<'_>> {
		match self.state.read().minted() {
			// A handle a renewal retired writes nothing into the next producer's track.
			true => Ok(Writer(&self.state, Some(self.generation))),
			false => Err(Error::Stream(StreamError::NotFound)),
		}
	}

	pub(super) fn new(name: Arc<str>, state: kio::Producer<TrackState>) -> Self {
		let fills = state.read().data.fills.clone();
		let (first, generation) = {
			let mut fills = fills.lock();
			let first = !fills.has_handlers();
			(first, fills.add_handler())
		};
		if first {
			state.read().cache.wakes().wake_all();
		}
		Self {
			name,
			state,
			fills,
			generation,
			partial: false,
		}
	}

	/// The track's name, unique within its broadcast.
	pub fn name(&self) -> &str {
		&self.name
	}

	/// The next run of groups readers miss, to serve via [`FillGroups::accept`] and
	/// [`FillGroups::drop_groups`], including the group containing a reader's time start that
	/// no group the cache holds places (see [`FillGroups::floor`]), and a fetch's groups past the
	/// newest one produced (see [`Requests`]).
	///
	/// A relay fetches the run upstream; an origin serves the groups its cache evicted
	/// from its own store, as `moq-archive` does. A handler never keeps the track live itself:
	/// once the track's last producer drops, finished or not, it goes on serving the groups below
	/// where the track ended while the track's broadcast stays open, then returns `None`. An
	/// aborted track returns its abort. A track renewed for a reader still on it ends this
	/// handler too: the next producer's own [`Producer::requests`] serves it.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_requested_fill(&self, waiter: &kio::Waiter) -> Poll<Result<Option<FillGroups>>> {
		fill::poll_requested(&self.state, &self.fills, self.generation, waiter)
	}

	/// The next fill, which a test expects to name a single group.
	#[cfg(test)]
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub(crate) fn poll_requested_fill_group(&self, waiter: &kio::Waiter) -> Poll<Result<GroupFill>> {
		// The track's end reads as `Dropped` here, so a test's `while let Ok(..)` loop exits.
		self.poll_requested_fill(waiter).map(|fill| {
			let fill = fill?.ok_or(Error::Dropped)?;
			assert_eq!(fill.end() - fill.start().group, 1, "a one-group fill");
			Ok(fill.group(fill.start().group))
		})
	}

	/// The next fill, already asked, where `why` says what asked it.
	#[cfg(test)]
	#[track_caller]
	pub(crate) fn expect_fill(&self, why: impl std::fmt::Display) -> FillGroups {
		match self.poll_requested_fill(&kio::Waiter::noop()) {
			Poll::Ready(fill) => fill.expect("the track is live").expect("the track has not ended"),
			Poll::Pending => panic!("no fill is asked: {why}"),
		}
	}

	/// As [`Self::expect_fill`], for a fill of a single group.
	#[cfg(all(test, feature = "async"))]
	#[track_caller]
	pub(crate) fn expect_fill_group(&self, why: impl std::fmt::Display) -> GroupFill {
		match self.poll_requested_fill_group(&kio::Waiter::noop()) {
			Poll::Ready(fill) => fill.expect("the track is live"),
			Poll::Pending => panic!("no fill is asked: {why}"),
		}
	}

	/// Watch subscriber demand without keeping the track alive.
	pub fn demand(&self) -> Demand {
		Demand::new(self.name.clone(), Backend::Cached(self.state.passive()))
	}

	/// Create a group whose first frame is `frame`, whose timestamp is where the group starts:
	/// its key on the track, in the track's timescale. Unlike [`Producer::append_group`] it may
	/// start below the newest group, as a store replaying history or an end-to-end copy does.
	///
	/// It says nothing about the starts around it. A start below it the track's own publisher
	/// never produced stays owed while a [`Requests`] handle lives, since that handle may still
	/// create it: an ordered reader waits on it, locally or through a relay. Once the last
	/// handle drops, every such start is skipped, except those a fill already taken still
	/// answers. A start already skipped is refused with [`Error::Skipped`], a timestamp that
	/// doesn't match the track with [`StreamError::TimestampMismatch`] (as
	/// [`Producer::write_frame`] says), and a request not yet accepted with [`StreamError::NotFound`](StreamError::NotFound).
	/// Spans never overlap, so a start at or below a lower group's latest frame or inside its
	/// finished span, or at or past a higher group's start, is
	/// [`StreamError::TimestampMismatch`] too, refused before any group exists.
	///
	/// A start another group holds is replaced: the new group takes the slot, and readers
	/// already draining the old one keep their own handle. The same broadcast, track, and
	/// group start must always name the same content. This method allows out-of-order
	/// replay and does not compare frame bytes. Two writers that may race to one start use
	/// [`Self::claim_group`] instead.
	///
	/// Refused with [`Error::Closed`] once the track is released, even while this handle still
	/// answers fills of its history.
	pub fn create_group(&self, frame: frame::Frame) -> Result<group::Producer> {
		self.writer()?.create_group(frame)
	}

	/// Create a metadata group at any start without skipping earlier history.
	/// Its first header follows [`Producer::append_header`]'s rules.
	pub fn create_header(&self, header: frame::Info) -> Result<group::Producer> {
		let writer = self.writer()?;
		let timestamp = writer.first_frame(header.timestamp, header.size, true)?;
		let group = writer.create_unopened(group::Info {
			start: timestamp.value(),
		})?;
		open_header(group, frame::Info { timestamp, ..header })
	}

	/// [`Self::create_group`], unless another live group already holds the start: then
	/// `None`, and that group is left alone. The first writer of a start wins.
	pub fn claim_group(&self, frame: frame::Frame) -> Result<Option<group::Producer>> {
		self.writer()?.claim_group(frame)
	}

	/// [`Self::create_group`] with its first frame streamed: the group exists once this
	/// returns, and [`frame::Producer::finish`] hands it back to write the rest.
	pub fn create_frame(&self, frame: frame::Info) -> Result<frame::Producer> {
		self.writer()?.create_frame(frame)
	}

	/// Whether a live group holds `start`, the key [`Self::claim_group`] would find taken: for
	/// a writer that skips the work of producing a group another writer already holds.
	pub fn has_group(&self, start: u64) -> bool {
		self.state.read().holding_group(start, 0).is_some()
	}

	/// Set the expiry of a cached group by storage time. Multiple
	/// objects can hold a group, so it leaves the cache with the first one to expire.
	#[cfg(feature = "_archive")]
	pub fn expire_at(&self, key: u64, at: kio::clock::Wall) {
		if let Ok(mut state) = Writer(&self.state, Some(self.generation)).modify()
			&& let Some(slot) = state.data.lookup.get_mut(&key)
		{
			slot.expires = Some(slot.expires.map_or(at, |previous| previous.min(at)));
		}
	}

	/// Say the store holds the open group at `key` through a frame at `latest`, in the track's
	/// timescale, and to its `end` once stored whole, before those frames are read from it: the live
	/// edge stands at `latest`, and a time past `end` starts at the next group. The group stays
	/// open, and must still be written so far and finish at the same end.
	#[cfg(feature = "_archive")]
	pub fn store_group(&self, key: u64, latest: Timestamp, end: Option<u64>) {
		// A read woken may poll inline, which takes the track lock.
		let _hold = kio::hold();
		if let Ok(mut state) = Writer(&self.state, Some(self.generation)).modify()
			&& let Some(slot) = state.data.lookup.get_mut(&key)
		{
			slot.stored = Some(slot::Stored { latest, end });
			state.cache.record_change(key);
			state.cache.wakes().wake_all();
		}
	}

	/// Say the store holds groups up to `end`, though the live feed produces none past its newest:
	/// readers ask fills for the keys between as history, and an end declared at `end` settles.
	#[cfg(feature = "_archive")]
	pub fn store_through(&self, end: u64) {
		// A read woken may poll inline, which takes the track lock.
		let _hold = kio::hold();
		if let Ok(mut state) = Writer(&self.state, Some(self.generation)).modify() {
			let stored = &mut state.data.production.stored;
			*stored = (*stored).max(Some(end));
			state.cache.wakes().wake_all();
		}
	}

	/// Say nothing of the live edge until a live group shows it, or [`Self::settle_edge`]: the store
	/// may hold groups the feed has yet to read, so an empty cache does not mean an empty track.
	/// Called before [`Request::accept`], no reader sees the track without it.
	#[cfg(feature = "_archive")]
	pub fn await_edge(&self) {
		if let Ok(mut state) = Writer(&self.state, Some(self.generation)).modify() {
			state.data.upstream.edge = EdgeSource::Archive { shown: false };
		}
	}

	/// Say the feed read the newest group the store holds, or that it holds none, so what the cache
	/// holds is the live edge again; see [`Self::await_edge`].
	#[cfg(feature = "_archive")]
	pub fn settle_edge(&self) {
		if let Ok(mut state) = Writer(&self.state, Some(self.generation)).modify()
			&& state.data.upstream.edge != EdgeSource::Cache
		{
			state.data.upstream.edge = EdgeSource::Cache;
		}
	}

	/// Record that the publisher has no copy of `groups`, at any start: none will arrive now,
	/// so a reader waiting on one moves past it as not found, a group still arriving in them
	/// ends, the declared end does not wait for them, and a relay serving this track forwards
	/// the drop.
	///
	/// For a producer that cannot produce a group it may have had, such as a replay whose copy
	/// was pruned or a store re-created without its earlier groups; one that never will
	/// produce it says so with [`Self::skip_groups`]. Unlike a skip it is not final: a group
	/// created there later is served, but only to a reader that has not yet moved past it. A
	/// reader the drop already settled, here or through a relay, never sees it: the same
	/// broadcast, track, and group start always name the same content, so a publisher that
	/// re-creates a group it dropped breaks that for its own broadcast alone. Unlike a group, a
	/// drop needs no track info, so it lands before the request is accepted too.
	///
	/// On the publisher's own track, a drop above its newest group moves the live edge as a
	/// produced group would: an end declared just past it settles, and readers ask fills for the
	/// keys below, as history rather than as owed to the live feed.
	///
	/// Once the track declared its end, naming any group at or past it is [`Error::Closed`], and
	/// nothing is recorded: no group exists there to give up. A handle a renewal retired records
	/// nothing either, with [`Error::Dropped`].
	pub fn drop_groups(&self, groups: ops::Range<u64>) -> Result<()> {
		Writer(&self.state, Some(self.generation)).drop_local(groups)
	}

	/// Declare that the track will never hold `groups`, at any start, as
	/// [`group::Producer::skip`] does for one group. A group that finished here keeps what it
	/// is, since it was produced after all; one still arriving, or cut short, ends for good.
	/// Unlike a group, a skip needs no track info, so it lands before the request is accepted
	/// too. Admission is bounded: a fresh skip is protected through the publisher's original
	/// finite [`crate::track::Info::max_age`], then up to 1,024 retired skip runs are retained. Once both
	/// indexes forget it, an old group may be admitted again. Keep a sufficiently long history
	/// handler authoritative for retired read verdicts and preserve skipped keys across replay.
	pub fn skip_groups(&self, groups: ops::Range<u64>) {
		Writer(&self.state, Some(self.generation)).skip_received(groups);
	}
}

impl Clone for Requests {
	fn clone(&self) -> Self {
		// Count each live handle (mirrors `broadcast::Requests`).
		self.fills.lock().join_handler(self.generation, self.partial);
		Self {
			name: self.name.clone(),
			state: self.state.clone(),
			fills: self.fills.clone(),
			generation: self.generation,
			partial: self.partial,
		}
	}
}

impl Drop for Requests {
	fn drop(&mut self) {
		// Unlike `broadcast::Requests`, dropping the last handle doesn't abort the track:
		// a live `Producer` may still be serving the subscription. It just stops serving
		// fills: a queued one no handler will ever take closes, so its readers stop
		// waiting on it, while one already taken stays with its `Fill`.
		//
		// The last handle was the only writer that could create a start below the head, so the
		// own publisher's starts it left unproduced are skipped first, under the track lock
		// (then the fills lock, as everywhere): a reader waiting on one sees the skip, not the
		// closed fill. A start a taken fill still answers stays with that fill.
		//
		// Ending a queued fill wakes its fetch, which reads the track inline: wakes wait for
		// both locks to drop.
		//
		// The last handle serving the history of a track whose producer left hands back the
		// listing that history kept, withdrawn once both locks drop.
		let _hold = kio::hold();
		let Ok(mut state) = TrackState::modify_fill(&self.state) else {
			let listing = self.fills.lock().remove_handler(self.generation, self.partial);
			drop(listing);
			return;
		};
		let mut fills = self.fills.lock();
		// A handle a renewal retired was counted out then, and skips nothing for the next
		// producer, whose own handles may still create those starts.
		if fills.generation() != self.generation {
			return;
		}
		let listing = fills.remove_handler(self.generation, self.partial);
		let skipped = TrackState::skip_unclaimed(&mut state, &fills, None);
		drop(fills);
		let deferred = skipped.then(|| {
			state.charge_debt();
			state.deferred()
		});
		drop(state);
		drop(listing);
		if let Some(deferred) = deferred {
			deferred.wake();
		}
	}
}

/// Ends the track when the last [`Producer`] drops. A [`Requests`] handler doesn't count.
///
/// A refcount rather than a "am I the last one?" check inside `Drop`: that answer is a
/// snapshot, and acting on it is exactly what invalidates it. The track state's own
/// producer count can't answer it either, since a group settling its eviction debt
/// upgrades the account's weak handle and counts there for the duration (see
/// [`cache::Track::settle`]). Holding a producer of its own also keeps the state
/// writable until the teardown has run, whatever order the last owner's fields drop in.
pub(super) struct Alive {
	pub(super) name: Arc<str>,
	pub(super) state: kio::Producer<TrackState>,

	// Set when a `Producer` is first minted, so a `Request` nobody accepted isn't reported as
	// an abandoned publisher.
	pub(super) published: AtomicBool,

	// Set for a request asking again for a track whose last producer dropped while read.
	pub(super) renewal: AtomicBool,

	// Ingress subscription for this track, opened by the tagged producer that claimed
	// it and closed when this guard drops.
	pub(super) stats: OnceLock<stats::Subscription>,

	// The broadcast the track was created or requested in. Its closing ends a track still
	// read when this guard drops with `Unroutable`, and a renewable track asks it again.
	pub(super) home: OnceLock<broadcast::Home>,

	// Set for a track a `Requests` handler took, which its home is asked for again when this
	// guard drops while a reader still wants it. A track created upfront never is.
	pub(super) renewable: AtomicBool,

	// The broadcast's listing of a track its producer created, withdrawn once the track
	// leaves the table: on abort, or when this guard drops.
	pub(super) listed: kio::Lock<Option<broadcast::Unlist>>,
}

impl Alive {
	pub(super) fn new(name: Arc<str>, state: kio::Producer<TrackState>) -> Arc<Self> {
		Arc::new(Self {
			name,
			state,
			published: Default::default(),
			renewal: Default::default(),
			stats: Default::default(),
			home: OnceLock::new(),
			renewable: Default::default(),
			listed: kio::Lock::new(None),
		})
	}

	pub(super) fn list(&self, unlist: broadcast::Unlist) {
		*self.listed.lock() = Some(unlist);
	}

	/// Withdraw the track from its broadcast's listing, as one that `finished` or left
	/// unfinished, returning whether it was listed. Never under the broadcast's lock.
	pub(super) fn unlist(&self, finished: bool) -> bool {
		let unlist = self.listed.lock().take();
		let listed = unlist.is_some();
		if let Some(unlist) = unlist {
			unlist.unlist(finished);
		}
		listed
	}

	/// Note that a [`Producer`] was minted from this track, optionally under a tagged
	/// broadcast's ingress scope (counted as one subscription for as long as the track
	/// has a publisher).
	pub(super) fn publish(&self, stats: Option<&stats::Scope>) {
		self.published.store(true, Ordering::Relaxed);
		if let Some(scope) = stats {
			// At most one scope ever arrives: a track is minted either through
			// `Producer::new` (+ `with_stats`) or through `Request::accept`, never both.
			let _ = self.stats.set(scope.subscribe());
		}
	}
}

impl Drop for Alive {
	fn drop(&mut self) {
		// Every wake the teardown makes, its fills' and a renewal's included, waits until its
		// locks drop: a reader polled inline from one reads this track or its broadcast.
		let _hold = kio::hold();
		let (finished, served) = {
			let state = self.state.read();
			let served = !state.data.upstream.anchors.received() && state.data.fills.read().has_handlers();
			(state.outcome.end().is_some(), served)
		};
		// A local track a handler serves, of a broadcast still open, may go on serving the fills
		// below its edge once closed (see [`Handoff`]), and an unfinished one stays listed
		// meanwhile. Otherwise it is withdrawn before the state closes, so the track leaves the
		// listing before a later one can take its name. It finished if its producer declared its
		// end. Only a served track asks its broadcast, whose lock one a failed create mints may
		// drop under.
		let published = self.published.load(Ordering::Relaxed);
		let home = (self.home.get()).filter(|home| served && published && !home.closing());
		let mut handoff = Handoff {
			home,
			homed: published && self.home.get().is_some(),
			state: &self.state,
			listing: None,
			kept: false,
		};
		match home.is_some() && !finished {
			true => handoff.listing = self.listed.lock().take(),
			false => {
				self.unlist(finished);
			}
		}
		if let Ok(mut state) = self.state.write() {
			state.release_ingress();
		}
		// A request nobody accepted was never publishing; there's nothing to tear down.
		if !self.published.load(Ordering::Relaxed) {
			// Unless it renewed a published track: end that as its producer's drop would have,
			// so the live edge held for the next producer stops being protected. Without asking
			// its broadcast again, whose queue may be dropping it under the broadcast's lock.
			if self.renewal.load(Ordering::Relaxed)
				&& let Ok(state) = self.state.write()
				&& matches!(state.outcome, Outcome::Open)
			{
				Self::drop_wanted(state, &self.name, &mut handoff);
			} else if let Ok(mut state) = self.state.write() {
				// Closed here, as `Request::reject` does: a `Requests` taken from it keeps none open.
				// A fill served before the accept may have cached a group, which the closed-track
				// sweep then reclaims.
				state.release_fills();
				state.close_cache();
				state.close();
			}
			return;
		}
		// Decided under the lock a lookup joins the track under: a reader either joins in
		// time to be handed to the next producer, or finds the track closed and asks afresh.
		let (mut state, home, unroutable) = match self.state.write_unwanted() {
			kio::Unwanted::Idle(state) => return Self::close_unwanted(state, &mut handoff),
			// Asked before the track's lock, which the broadcast's precedes: a broadcast nobody
			// serves leaves the track to end as dropped, its budget unspent, and one that closed
			// leaves it to end as unroutable.
			kio::Unwanted::Wanted => {
				let home = self.home.get();
				let unroutable = home.is_some_and(|home| home.closing());
				let home = home
					.filter(|home| self.renewable.load(Ordering::Relaxed) && home.serves())
					.cloned();
				match self.state.write() {
					Ok(state) => (state, home, unroutable),
					Err(_) => return,
				}
			}
			kio::Unwanted::Closed => return,
		};
		// The last producer going away ends what it declared: nothing protects its live edge
		// anymore, so the pool's idle expiry reclaims what a stale consumer would pin.
		match std::mem::take(&mut state.outcome) {
			Outcome::Open => {}
			// Groups still missing below the boundary can no longer arrive, so a reader
			// waiting on one ends cleanly instead of with `Dropped`.
			Outcome::Ending(end) => {
				state.outcome = Outcome::Sealed(end);
				state.close_cache();
				handoff.settle(&state);
				// Closed here, not by the last handle: a `Requests` or taken fill keeps none open.
				state.close();
				return;
			}
			outcome => {
				state.outcome = outcome;
				state.release_fills();
				return;
			}
		}
		// Its broadcast went offline: a reader looks for another route rather than waiting on a
		// producer that dropped.
		if unroutable {
			state.release_fills();
			commit_abort(state, Error::Stream(crate::StreamError::Unroutable), None).abort();
			return;
		}
		// Each renewal spends the budget a reader joining refilled: a handler failing each time
		// would otherwise loop for as long as the reader stays.
		let Some(home) = home else {
			return Self::drop_wanted(state, &self.name, &mut handoff);
		};
		if std::mem::replace(state.data.renewal_spent.get_mut(), true) {
			return Self::drop_wanted(state, &self.name, &mut handoff);
		}
		// A reader still wants the track, so its broadcast asks for it again, as a later lookup
		// would, and the reader waits on the same state for the next producer. The groups this
		// producer left open end as superseded: nobody can finish them, and the next producer's
		// groups replace them, so a reader holding one moves on as past any group gone old.
		let (resume, mut open) = state.tear_down(Error::Stream(StreamError::Old));
		state.publication = Publication::Pending;
		state.data.handoff = resume;
		// The outgoing producer's handlers go with it: one still waiting would otherwise take a
		// fill meant for the next producer, from a source that already stopped.
		let generation = state.data.fills.lock().retire();
		let cache = state.cache.clone();
		drop(state);
		// As a first handler appearing does (`Requests::new`): reads parked on their drift budget
		// look again now a handler counts in.
		cache.wakes().wake_all();
		// A track a handler served was never listed, so its renewal isn't either.
		let request = Request::renew(self.name.clone(), self.state.clone(), home.clone(), generation);
		let Err(request) = home.request(request) else {
			return open.abort();
		};
		// The broadcast stopped serving since it was asked, so nothing will serve it again: its
		// readers, and those holding only an open group, end as at an abrupt teardown, resuming
		// where this producer stopped, unless the broadcast's end already refused them.
		open.err = Error::Dropped;
		open.abort();
		if let Ok(state) = request.state.write()
			&& state.publication == Publication::Pending
			&& matches!(state.outcome, Outcome::Open)
		{
			let edge = state.settled_edge();
			Self::end_dropped(state, &self.name, resume, edge, &mut handoff);
		}
	}
}

/// What the last producer leaving hands the track's fills. A local track of a broadcast still
/// open, which a [`Requests`] handler serves, keeps that handler serving the fills below the
/// edge it closed at, an unfinished one keeping its listing meanwhile (see
/// [`fill::FillState::keep_serving`]); any other releases them. What it keeps ends with its last
/// handler, or with the broadcast.
pub(super) struct Handoff<'a> {
	// The broadcast, while it was open as the producer left, of a track a handler serves.
	home: Option<&'a broadcast::Home>,
	// Whether a producer published the track into a broadcast, which keeps it for later
	// lookups while it holds a group.
	homed: bool,
	state: &'a kio::Producer<TrackState>,
	// The unfinished track's listing, kept while its handlers serve it and withdrawn otherwise
	// once this drops, after the track's lock.
	listing: Option<broadcast::Unlist>,
	// Whether the handlers kept serving.
	kept: bool,
}

impl Handoff<'_> {
	/// Keep the fills serving, or release them, under the track's lock.
	fn settle(&mut self, state: &TrackState) {
		let mut fills = state.data.fills.lock();
		if self.home.is_some() {
			match fills.keep_serving(self.listing.take()) {
				Ok(()) => {
					self.kept = true;
					return;
				}
				Err(listing) => self.listing = listing,
			}
		}
		fills.release();
	}
}

impl Drop for Handoff<'_> {
	fn drop(&mut self) {
		// A broadcast closing since it was found open may have swept its tracks before this one
		// kept serving: end what it kept as that sweep would have.
		let ended = match self.kept && self.home.is_some_and(broadcast::Home::closing) {
			true => self.state.read().data.fills.lock().end_history(),
			false => None,
		};
		drop(ended);
	}
}

impl Alive {
	/// End a track nobody wants, cleanly at its live edge: no reader is left to tell, and a
	/// later lookup finds it closed and requests it afresh. Closed under the lock a lookup
	/// joins under, so none joins in between.
	pub(super) fn close_unwanted(mut state: kio::Mut<'_, TrackState>, handoff: &mut Handoff<'_>) {
		handoff.settle(&state);
		let open = match std::mem::take(&mut state.outcome) {
			Outcome::Open => {
				let edge = state.settled_edge();
				let (resume, open) = state.tear_down(Error::Stream(StreamError::Cancel));
				// A track its broadcast keeps for later lookups, holding groups or still served
				// by a handler, ends dropped: a reader joining it later must not take the drop
				// for a declared end.
				let kept = handoff.kept || (handoff.homed && state.holds_groups());
				let end = Position::group(state.next_key());
				state.outcome = match !kept && state.declare(end, TailState::Local, true).is_ok() {
					true => match std::mem::take(&mut state.outcome) {
						Outcome::Ending(end) => Outcome::Sealed(end),
						_ => unreachable!("declare sets the end"),
					},
					false => Outcome::Dropped { resume, edge },
				};
				Some(open)
			}
			Outcome::Ending(end) => {
				state.outcome = Outcome::Sealed(end);
				None
			}
			// Only an abort, which closes the channel, leaves another outcome while a producer
			// remains, and `write_unwanted` found it open.
			outcome => {
				state.outcome = outcome;
				return;
			}
		};
		state.close_cache();
		state.close();
		if let Some(open) = open {
			open.abort();
		}
	}

	/// End a track a reader still wants and no broadcast will ask for again, abruptly, as an
	/// abort with [`Error::Dropped`] does: the open groups go and the finished ones stay for
	/// readers still draining.
	pub(super) fn drop_wanted(mut state: kio::Mut<'_, TrackState>, name: &str, handoff: &mut Handoff<'_>) {
		let edge = state.settled_edge();
		let (resume, open) = state.tear_down(Error::Dropped);
		Self::end_dropped(state, name, resume, edge, handoff);
		open.abort();
	}

	/// End a torn-down track with [`Error::Dropped`], at the `resume` position and `edge` its
	/// teardown found: a second teardown would find the open groups already gone.
	pub(super) fn end_dropped(
		mut state: kio::Mut<'_, TrackState>,
		name: &str,
		resume: Option<Position>,
		edge: u64,
		handoff: &mut Handoff<'_>,
	) {
		handoff.settle(&state);
		tracing::warn!(track = %name, "track::Producer dropped without finish()");
		state.outcome = Outcome::Dropped { resume, edge };
		state.close_cache();
		state.close();
	}
}

/// Poll the counted aggregate without registering on individual readers.
pub(super) fn poll_combined_changed(
	subs: &SubscriptionsLock,
	bound: Option<Duration>,
	prev: &mut Option<Subscription>,
	seen: &mut SeenDemand,
	waiter: &kio::Waiter,
) -> Poll<Option<Subscription>> {
	subs.lock().poll_changed(bound, prev, seen, waiter)
}

/// Arm `waiter` for the next change to the counted aggregate, reading none of it.
pub(super) fn watch_combined<B>(state: &kio::Producer<SendCell<State<B>>>, waiter: &kio::Waiter) {
	let subs = state.read().subscriptions.clone();
	subs.lock().watch(waiter);
}

/// Read the counted aggregate without walking the audience.
pub(super) fn snapshot_subscription(subs: &SubscriptionsLock, bound: Option<Duration>) -> Option<Subscription> {
	clamp_combined(subs.lock().combined(), bound)
}

/// Clamp a drift budget to a max age: nobody can wait for a late group longer than it
/// stays fresh.
///
/// The single clamp point. Subscribers hold their preferences verbatim, so what they asked
/// for stays readable, and it is applied here on both sides of the aggregate: to the
/// combined request the publisher sees ([`clamp_combined`]), with the local cache ceiling
/// ([`TrackState::demand_bound`]), and to one subscriber's own budget when it decides a
/// group is stale ([`TrackState::is_stale`]), with the publisher's window too
/// ([`TrackState::max_age_bound`]). The publisher applies its own window to the request,
/// and `min` distributes over the `max` that combines the subscribers, so a group is stale
/// under the request exactly when it is stale for one of them. `bound` is `None` when
/// nothing imposes a window.
pub(super) fn clamp_max_delay(mut max_delay: Duration, bound: Option<Duration>) -> Duration {
	if let Some(bound) = bound {
		max_delay = max_delay.min(bound);
	}
	max_delay
}

/// Clamp each live join's `max` in the aggregate to `bound`; see [`clamp_max_delay`]. A
/// bound that doesn't lower a budget leaves it as is, so an unbounded one stays `None` on the
/// wire rather than becoming a huge value no version can carry. History ranges carry no
/// budget: what the publisher keeps bounds them.
pub(super) fn clamp_combined(combined: Option<Subscription>, bound: Option<Duration>) -> Option<Subscription> {
	let mut combined = combined?;
	let Some(bound) = bound else {
		return Some(combined);
	};
	for range in &mut combined.ranges {
		if let Start::Live { max, .. } = &mut range.start
			&& subscription::budget(*max) > bound
		{
			*max = Some(bound);
		}
	}
	Some(combined)
}

/// A front's logical track served from one route's copy, for benches.
#[cfg(any(feature = "_fuzz", all(test, feature = "async")))]
pub(crate) struct Routed {
	/// The logical track readers subscribe to.
	pub logical: RouteProducer,
	/// The route's copy, which its source writes.
	pub copy: Producer,
	/// Concludes the logical track once dropped.
	#[cfg_attr(
		not(all(test, feature = "async")),
		expect(dead_code, reason = "only tests switch routes")
	)]
	pub(super) routes: super::super::resume::Producer,
}

#[cfg(any(feature = "_fuzz", all(test, feature = "async")))]
impl Routed {
	/// A logical track named `name`, and a copy of it serving it, both with `info`.
	pub(crate) fn new(name: &str, info: Info) -> Self {
		let broadcast = Arc::new(broadcast::Info::default());
		let routes = super::super::resume::Producer::new();
		let logical = RouteRequest::new(broadcast.clone(), name, routes.consume()).accept(info.clone());
		let copy = Producer::new(broadcast, name, info);
		routes.serve(copy.consume());
		Self { logical, copy, routes }
	}

	/// Serve the logical track from `copy` from now on, as a front switching routes does.
	#[cfg(all(test, feature = "async"))]
	pub(crate) fn switch(&self, copy: &Producer) {
		self.routes.serve(copy.consume());
	}
}

/// A session at its live-edge budget, for benches: `quiet` edges that moved first, each
/// refilled by a handler, as a relay's are, and holding one frame nobody read, and one edge written a frame at a time, which a reader
/// takes as it lands. Each write past the budget reclaims.
#[cfg(all(feature = "async", any(test, feature = "_fuzz")))]
pub(crate) struct EdgesBench {
	pub(super) _quiet: Vec<(Producer, group::Producer, Requests)>,
	pub(super) written: Producer,
	pub(super) group: group::Producer,
	pub(super) reader: group::Consumer,
	pub(super) frame: bytes::Bytes,
	pub(super) frames: usize,
}

#[cfg(all(feature = "async", any(test, feature = "_fuzz")))]
impl EdgesBench {
	/// Frames the written edge takes before it moves to a new group.
	pub(super) const GROUP: usize = 1024;

	/// `quiet` quiet edges of a `frame`-byte frame each, and a written edge of `frame`-byte
	/// frames, with room past the quiet edges for a new group's first frame, two more, and
	/// the two log segments of slots a shed may leave billed, so only the written edge sheds.
	pub(crate) fn new(quiet: usize, frame: usize) -> Self {
		let frame = bytes::Bytes::from(vec![0u8; frame]);
		// What an edge of one frame bills, measured on a session that never sheds.
		let probe = Self::session(Some(u64::MAX));
		let (_edge, edge) = (Self::quiet(&probe, "probe", &frame), probe.edges.used());
		let slots = 2 * group::SEGMENT_HEAP;
		let room = edge + 2 * frame.len() as u64 + slots;
		let broadcast = Self::session(Some(edge * quiet as u64 + room));
		let quiet = (0..quiet)
			.map(|i| Self::quiet(&broadcast, &format!("quiet{i}"), &frame))
			.collect();
		let written = Producer::new(broadcast, "written", Info::timed());
		let (group, reader) = Self::open(&written);
		Self {
			_quiet: quiet,
			written,
			group,
			reader,
			frame,
			frames: 0,
		}
	}

	pub(super) fn session(limit: Option<u64>) -> Arc<broadcast::Info> {
		Arc::new(broadcast::Info {
			edges: cache::Edges::new(limit),
			..Default::default()
		})
	}

	pub(super) fn quiet(
		broadcast: &Arc<broadcast::Info>,
		name: &str,
		frame: &bytes::Bytes,
	) -> (Producer, group::Producer, Requests) {
		let producer = Producer::new(broadcast.clone(), name, Info::timed());
		let requests = producer.requests();
		let mut group = producer.append_next().expect("open");
		group
			.write_frame(frame::Frame::new(Self::time(&group), frame.clone()))
			.expect("open");
		(producer, group, requests)
	}

	/// Where `group` starts on a millisecond track, so groups start in key order.
	pub(super) fn time(group: &group::Producer) -> Timestamp {
		Timestamp::from_millis(group.start).expect("a bench key fits a timestamp")
	}

	pub(super) fn open(written: &Producer) -> (group::Producer, group::Consumer) {
		let group = written.append_next().expect("open");
		let reader = written.consume().peek_group(group.start).expect("cached");
		(group, reader)
	}

	/// Write one frame to the written edge and read it, moving to a new group every
	/// [`Self::GROUP`] frames.
	pub(crate) fn write(&mut self) {
		if self.frames == Self::GROUP {
			(self.group, self.reader) = Self::open(&self.written);
			self.frames = 0;
		}
		self.frames += 1;
		let time = Self::time(&self.group);
		self.group
			.write_frame(frame::Frame::new(time, self.frame.clone()))
			.expect("open");
		let read = self.reader.poll_read_frame(&kio::Waiter::noop());
		assert!(matches!(read, Poll::Ready(Ok(Some(_)))), "{read:?}");
	}
}

/// A track holding `empty` empty groups between a stamped group and a stamped edge whose own
/// span outruns [`Self::BUDGET`], for benches: every group below the edge is stale by its first
/// frame, so a live join placed at the oldest judges each in turn.
#[cfg(all(feature = "async", any(test, feature = "_fuzz")))]
pub(crate) struct JoinBench {
	producer: Producer,
	_edge: group::Producer,
	edge: u64,
}

#[cfg(all(feature = "async", any(test, feature = "_fuzz")))]
#[expect(
	deprecated,
	reason = "benches end groups without a declared end until 0.23 removes the call"
)]
impl JoinBench {
	/// The join's budget, which the edge's span outruns.
	const BUDGET: std::time::Duration = std::time::Duration::from_secs(1);

	pub(crate) fn new(empty: u64) -> Self {
		let producer = Producer::new(Arc::new(broadcast::Info::default()), "join", Info::timed());
		let frame = |millis| frame::Frame::new(Timestamp::from_millis(millis).expect("fits"), bytes::Bytes::new());
		let mut first = producer.append_next().expect("open");
		first.write_frame(frame(0)).expect("open");
		first.finish().expect("open");
		for _ in 0..empty {
			producer.append_next().expect("open").finish().expect("open");
		}
		let mut edge = producer.append_next().expect("open");
		edge.write_frame(frame(1000)).expect("open");
		edge.write_frame(frame(3000)).expect("open");
		Self {
			producer,
			edge: edge.start,
			_edge: edge,
		}
	}

	pub(crate) fn reader(&self) -> Subscriber {
		self.producer.subscribe(Subscription::from(Start::Time(1)))
	}

	/// Where a live join placed at the oldest group starts: the edge, past every group stale.
	pub(crate) fn join(&self) -> u64 {
		let start = self.producer.state.read().join_start(0, Self::BUDGET);
		assert_eq!(start, self.edge, "every group below the edge is stale");
		start
	}
}

/// A weak reference to a track that doesn't prevent auto-close.
#[derive(Clone)]
pub(in super::super) struct TrackWeak {
	pub(super) key: Key,
	pub(super) state: Observer,
	/// See [`Self::created`].
	pub(super) created: bool,
}

impl Observer {
	fn subscriptions(&self) -> (SubscriptionsLock, Option<Duration>) {
		dispatch!(self, |channel| {
			let state = channel.read();
			(state.subscriptions.clone(), state.demand_bound())
		})
	}
}

impl TrackWeak {
	pub(super) fn new(name: Arc<str>, state: &kio::Producer<TrackState>) -> Self {
		let meta = state.read().meta;
		Self {
			key: Key { name, meta },
			state: Backend::Cached(state.passive()),
			created: false,
		}
	}

	/// Mark the entry as one the broadcast's producer created or reserved, rather than one a
	/// handler served on request: metadata readers share its payload copy.
	pub(in super::super) fn created(mut self) -> Self {
		self.created = true;
		self
	}

	/// Whether the broadcast's producer created or reserved the track; see [`Self::created`].
	pub(in super::super) fn is_created(&self) -> bool {
		self.created
	}

	/// Join the cached track's demand, or `None` once it has closed, unless `kept`: the caller
	/// already found it closed but kept in its broadcast (see [`TrackState::retained`]) for a
	/// read it [answers](Self::answers), and joins it while it stays kept.
	///
	/// The count moves under the same lock an idle teardown closes the track under: a
	/// request either joins in time to be served by the next producer, or gets nothing and
	/// looks the track up again. It is never handed a track that is already on its way out,
	/// only one its broadcast keeps after its producer left, to read what it holds.
	pub(in super::super) fn try_consume(
		&self,
		subscription: Option<&Subscription>,
		kept: bool,
	) -> Option<(Active, Option<Preferences>)> {
		// Register before the first consumer can wake the serving session, while
		// still refusing a copy whose idle teardown already committed.
		match &self.state {
			Backend::Cached(copy) => {
				let state = copy.read();
				let retained = state.retained();
				// Only a cache writer can renew. Refill before the join counts as demand.
				state.data.renewal_spent.store(false, Ordering::Relaxed);
				let preferences =
					subscription.map(|value| Preferences::register(Backend::Cached(state), value.clone()));
				let consumer = match copy.try_consume() {
					Some(consumer) => consumer,
					None if kept && retained => copy.consume(),
					None => return None,
				};
				Some((Backend::Cached(consumer), preferences))
			}
			Backend::Routed(front) => {
				let preferences =
					subscription.map(|value| Preferences::register(Backend::Routed(front.read()), value.clone()));
				Some((Backend::Routed(front.try_consume()?), preferences))
			}
		}
	}

	/// Whether a producer serves the track, rather than a request still waiting for one.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(in super::super) fn minted(&self) -> bool {
		dispatch!(&self.state, |channel| channel.read().minted())
	}

	/// Read the cached track without joining its demand.
	pub(in super::super) fn peek(&self) -> Passive {
		match &self.state {
			Backend::Cached(copy) => Backend::Cached(copy.consume_passive()),
			Backend::Routed(front) => Backend::Routed(front.consume_passive()),
		}
	}

	/// The broadcast lookup key (clone is a refcount bump, and the same name `Arc` is shared
	/// with the track's handles).
	pub(in super::super) fn key(&self) -> &Key {
		&self.key
	}

	/// The shared name handle.
	pub(in super::super) fn name(&self) -> &Arc<str> {
		&self.key.name
	}

	/// Reject a track nothing ever served, resolving its pending subscribes with `err`.
	///
	/// A track whose [`Producer`] was minted is left alone and this returns false;
	/// so is one a handler claimed, and one that already carries an abort reason. Fetched backfill can install
	/// [`Info`] before acceptance, so metadata alone does not prove a publisher exists.
	///
	/// Closes the state like [`Producer::abort`], so a [`Request`] still held by the
	/// publisher can't `accept` its way back to life afterwards.
	pub(in super::super) fn reject(&self, err: Error) -> bool {
		dispatch!(&self.state, |channel| {
			let Some(producer) = channel.upgrade() else {
				return false;
			};
			let Ok(mut state) = producer.write() else {
				return false;
			};
			if state.publication != Publication::Pending || state.outcome.aborted().is_some() {
				return false;
			}
			state.reject(err.into());
			state.close();
			true
		})
	}

	/// Whether this track, closed but kept in its broadcast (see [`TrackState::retained`]),
	/// answers `read`, rather than the broadcast's own `handler` serving the name anew.
	///
	/// Below the edge a drop or an abort cut it off at, a fetch reads a group it holds, or its
	/// handlers still fill. So does a subscription ending below that edge, or below its declared
	/// end. The track's own publisher's copy is the truth of what it produced, so while no
	/// handler could serve the name anew, it also answers any other read its handlers still fill
	/// or that reaches a group it holds, which drains before ending as its producer left it. One
	/// reaching nothing it holds would only end there: a relay resuming past the cut, or a
	/// subscriber recovering skipped keys before lite-07, which a refusal accounts for. An
	/// origin front asking again once a read failed refuses a replay itself, which reaches no
	/// further than the copy that failed (see [`super::Consumer::written`]). A received copy
	/// holds only what reached it, proving no gap: it answers only a read of groups it holds
	/// whole within the publisher's max age, any other being upstream's.
	pub(in super::super) fn answers(&self, read: Read<'_>, handler: bool) -> bool {
		let Backend::Cached(copy) = &self.state else {
			return true;
		};
		let state = copy.read();
		let own = state.own_publisher();
		let history = state.serves_history();
		let cut = state.outcome.cut().map(|(edge, _)| edge);
		match read {
			Read::Info => history || !handler,
			Read::Fetch(key) => {
				cut.is_none_or(|edge| key < edge)
					&& (history
						|| state.data.lookup.get(&key).is_some_and(|slot| match own {
							true => !slot.is_aborted(),
							false => slot.holds_whole() && !state.lapsed(key),
						}))
			}
			Read::Subscribe(subscription) => {
				let below = (cut.or_else(|| state.final_key())).is_some_and(|edge| subscription.below(edge));
				match own {
					true => below || (!handler && (history || state.delivers(subscription))),
					false => below && state.holds_read(subscription),
				}
			}
		}
	}

	/// Whether its handlers still serve its history once its producer left.
	pub(in super::super) fn serves_history(&self) -> bool {
		match &self.state {
			Backend::Cached(copy) => copy.read().serves_history(),
			Backend::Routed(_) => false,
		}
	}

	/// End the history its handlers still serve once its producer left, as its broadcast closing
	/// does, handing back the listing it kept to drop once the broadcast's lock is released.
	#[must_use = "drop the listing once the broadcast's lock is released"]
	pub(in super::super) fn end_history(&self) -> Option<broadcast::Unlist> {
		match &self.state {
			Backend::Cached(copy) => copy.read().data.fills.lock().end_history(),
			Backend::Routed(_) => None,
		}
	}

	/// Whether its producer declared the track's end, which is how its listing ends too.
	pub(in super::super) fn is_finished(&self) -> bool {
		dispatch!(&self.state, |channel| channel.read().outcome.end().is_some())
	}

	/// Whether anyone is consuming the track right now. A closed track doesn't
	/// count even if consumers linger to drain its cache: no new work is owed.
	pub(in super::super) fn is_wanted(&self) -> bool {
		dispatch!(&self.state, |channel| !channel.is_closed() && channel.wanted())
	}

	/// Whether any handle still reads the track, closed or not, such as a fetch of a finished
	/// track still reading its group.
	pub(in super::super) fn is_held(&self) -> bool {
		dispatch!(&self.state, |channel| channel.wanted())
	}

	/// A [`Demand`] on the cached track, for a broadcast to watch.
	pub(in super::super) fn demand(&self) -> Demand {
		Demand::new(self.key.name.clone(), self.state.clone())
	}

	/// [`Self::subscription`] without its ranges, costing none of them.
	pub(in super::super) fn terms(&self) -> Option<(Subscription, usize)> {
		let (subs, bound) = self.state.subscriptions();
		let subs = subs.lock();
		Some((clamp_combined(subs.terms(), bound)?, subs.len()))
	}

	/// The widest staleness budget the readers' subscriptions ask (see
	/// [`subscription::budget`]), a limited one bounded by the publisher's max age, without
	/// building their ranges, or `None` without a subscription. `waiter` wakes once they change.
	pub(in super::super) fn poll_budget(&self, waiter: &kio::Waiter) -> Option<Duration> {
		let (subs, bound) = self.state.subscriptions();
		let mut subs = subs.lock();
		subs.watch(waiter);
		// A history range or an unlimited live one asks no limit, which the bound would mistake
		// for one as wide as the cache.
		(subs.len() != 0).then(|| match subs.max_delay() {
			Duration::MAX => Duration::MAX,
			widest => clamp_max_delay(widest, bound),
		})
	}

	/// Arm `waiter` for the next change to any reader's demand.
	pub(in super::super) fn watch_subscription(&self, waiter: &kio::Waiter) {
		self.state.subscriptions().0.lock().watch_readers(waiter);
	}

	/// The readers' aggregate demand and contribution count, or `None` without one.
	pub(in super::super) fn subscription(&self) -> Option<(Subscription, usize)> {
		let (subs, bound) = self.state.subscriptions();
		let subs = subs.lock();
		Some((clamp_combined(subs.combined(), bound)?, subs.len()))
	}

	/// End the track with `err` unless a reader holds it, atomically with lookups: a
	/// lookup either gets a consumer in time to keep it, or finds it closed and asks
	/// afresh. True once the track is gone.
	pub(in super::super) fn abort_unwanted(&self, err: Error) -> bool {
		match &self.state {
			Backend::Cached(copy) => {
				let Some(producer) = copy.upgrade() else { return true };
				match producer.write_unwanted() {
					kio::Unwanted::Idle(guard) => {
						commit_abort(guard, err, None).abort();
						true
					}
					kio::Unwanted::Closed => true,
					kio::Unwanted::Wanted => false,
				}
			}
			Backend::Routed(front) => {
				let Some(producer) = front.upgrade() else { return true };
				match producer.write_unwanted() {
					kio::Unwanted::Idle(mut guard) => {
						guard.reject(err.into());
						guard.close();
						true
					}
					kio::Unwanted::Closed => true,
					kio::Unwanted::Wanted => false,
				}
			}
		}
	}

	/// `Ready(Ok)` while anyone reads the open track, `Ready(Err)` once it closed, and
	/// otherwise park `waiter` for the next reader. Only `Pending` registers: act on the
	/// answer, not a later [`Self::is_wanted`], or a reader leaving in between is never seen.
	pub(in super::super) fn poll_wanted(&self, waiter: &kio::Waiter) -> Poll<std::result::Result<(), kio::Closed>> {
		dispatch!(&self.state, |channel| channel.poll_wanted_changed(waiter, false)).map_ok(drop)
	}

	/// `Ready` once [`Self::is_held`] differs from `last`, closed or not, and otherwise park
	/// `waiter` for the change.
	pub(in super::super) fn poll_held_changed(&self, waiter: &kio::Waiter, last: bool) -> Poll<bool> {
		dispatch!(&self.state, |channel| channel.poll_held_changed(waiter, last))
	}

	/// `Ready(Ok)` while nobody reads the track, `Ready(Err)` once it closed, and
	/// otherwise park `waiter` for the last reader leaving. Only `Pending` registers,
	/// as with [`Self::poll_wanted`].
	pub(in super::super) fn poll_unwanted(&self, waiter: &kio::Waiter) -> Poll<std::result::Result<(), kio::Closed>> {
		dispatch!(&self.state, |channel| channel.poll_wanted_changed(waiter, true)).map_ok(drop)
	}
}

impl super::super::WeakEntry for TrackWeak {
	/// Closed, and no longer kept for later lookups (see [`TrackState::retained`]).
	fn is_closed(&self) -> bool {
		match &self.state {
			Backend::Cached(copy) => copy.is_closed() && !copy.read().retained(),
			Backend::Routed(front) => front.is_closed(),
		}
	}

	fn is_live(&self) -> bool {
		dispatch!(&self.state, |channel| !channel.is_closed())
	}

	fn same_channel(&self, other: &Self) -> bool {
		match (&self.state, &other.state) {
			(Backend::Cached(a), Backend::Cached(b)) => a.is_clone(b),
			(Backend::Routed(a), Backend::Routed(b)) => a.is_clone(b),
			_ => false,
		}
	}
}

/// A cloneable, watch-only handle to a track's subscriber demand.
///
/// Obtained from [`Producer::demand`], [`Request::demand`], or [`Requests::demand`].
/// A publisher uses it to learn which group anyone subscribed, querying, or fetching
/// wants (on-demand capture / encoding) without being able to publish frames or close the
/// track. A bare [`Consumer`] is not demand. A group a subscription or fetch handed out
/// keeps its track wanted until a reader reads its end, and a wanted track makes its
/// broadcast wanted ([`broadcast::Demand`]). It's a weak handle, so it neither keeps
/// the track alive nor pins its cached groups; once the owning [`Producer`]
/// goes away, [`poll_wanted_changed`](Self::poll_wanted_changed) reports the track's
/// closure. Each clone watches on its own, so its first
/// [`poll_wanted_changed`](Self::poll_wanted_changed) reports the current value.
pub struct Demand {
	pub(super) name: Arc<str>,
	pub(super) state: Observer,
	// The value `poll_wanted_changed` last returned, or `None` before it returned any.
	pub(super) prev: Option<bool>,
}

impl Clone for Demand {
	fn clone(&self) -> Self {
		Self::new(self.name.clone(), self.state.clone())
	}
}

impl Demand {
	pub(super) fn new(name: Arc<str>, state: Observer) -> Self {
		Self {
			name,
			state,
			prev: None,
		}
	}

	/// The track name this handle is bound to.
	pub fn name(&self) -> &str {
		&self.name
	}

	/// Whether anyone consumes the open track: a subscription, query, fetch, or a group one
	/// of them handed out and a reader has not finished.
	pub fn wanted(&self) -> bool {
		self.is_wanted()
	}

	/// [`wanted`](Self::wanted) once it differs from what this handle last returned:
	/// immediately on the first call, then on each change. Errors once the track is closed
	/// or aborted.
	///
	/// So `while demand.wanted_changed().await? {}` runs while anyone wants the track, and
	/// `while !demand.wanted_changed().await? {}` waits for someone to. End a track nobody
	/// wants by dropping its [`Producer`]: a reader that joined since is served by the next
	/// request for it.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_wanted_changed(&mut self, waiter: &kio::Waiter) -> Poll<Result<bool>> {
		let active = match self.poll_state(waiter) {
			DemandState::Closed => return Poll::Ready(Err(self.abort_reason())),
			DemandState::Active => true,
			DemandState::Idle => false,
		};
		if self.prev == Some(active) {
			return Poll::Pending;
		}
		self.prev = Some(active);
		Poll::Ready(Ok(active))
	}

	/// Ready while a consumer asks for a new group: the first group of a track with none
	/// written, or a live join or [`Subscriber::refresh`] judged by [`Info::refresh`], once
	/// its interval has passed. The next group appended answers it, so a publisher waits
	/// here, opens a group (a keyframe or a snapshot), and waits again. Errors once the track
	/// is closed or aborted.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_refresh(&self, waiter: &kio::Waiter) -> Poll<Result<()>> {
		match self.poll_state(waiter) {
			DemandState::Closed => return Poll::Ready(Err(self.abort_reason())),
			DemandState::Idle => return Poll::Pending,
			DemandState::Active => {}
		}
		match self.poll_asked(waiter) {
			Some(_) => Poll::Ready(Ok(())),
			None => Poll::Pending,
		}
	}

	/// The group start consumers ask for when it is past every key written, whether or not
	/// anyone consumes now.
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(crate) fn asked(&self) -> Option<u64> {
		self.check_asked(None)
	}

	/// [`Self::asked`], arming `waiter` for a change otherwise, including a deferred refresh
	/// coming due.
	pub(crate) fn poll_asked(&self, waiter: &kio::Waiter) -> Option<u64> {
		self.check_asked(Some(waiter))
	}

	/// [`Self::poll_asked`] without marking the request sent, so its callers keep waiting.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn peek_asked(&self, waiter: &kio::Waiter) -> Option<u64> {
		self.read_asked(Some(waiter), false)
	}

	pub(super) fn check_asked(&self, waiter: Option<&kio::Waiter>) -> Option<u64> {
		self.read_asked(waiter, true)
	}

	/// The wanted group while one is asked, marking the request sent when `mark`, else arming
	/// `waiter` for a change.
	fn read_asked(&self, waiter: Option<&kio::Waiter>, mark: bool) -> Option<u64> {
		let (cache, subscriptions) = dispatch!(&self.state, |channel| {
			let state = channel.read();
			(state.cache.clone(), state.subscriptions.clone())
		});
		let now = cache.pool().now_wall();
		let mut subs = subscriptions.lock();
		if subs.asking(now) {
			let wanted = subs.wanted(now);
			if mark {
				let mut wakes = subs.sent(now);
				drop(subs);
				wakes.wake();
			}
			return Some(wanted);
		}
		let waiter = waiter?;
		subs.watch(waiter);
		let deferred = subs.deferred(now);
		drop(subs);
		if let Some(at) = deferred {
			cache.watch_wall(at, waiter);
		}
		None
	}

	/// The lowest group start consumers want, `None` while nobody consumes: past every key
	/// written while they ask for a new group.
	#[cfg(test)]
	pub(crate) fn wanted_start(&self) -> Option<u64> {
		if !self.is_wanted() {
			return None;
		}
		let now = dispatch!(&self.state, |channel| channel.read().cache.pool().now_wall());
		Some(
			dispatch!(&self.state, |channel| channel.read().subscriptions.clone())
				.lock()
				.wanted(now),
		)
	}

	/// Resolves once the track's outcome is final; see [`Producer::poll_closed`].
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_closed(&self, waiter: &kio::Waiter) -> Poll<Result<()>> {
		match &self.state {
			Backend::Cached(copy) => {
				TrackState::settle(copy.consume_passive().poll(waiter, |state| state.poll_outcome(waiter)))
			}
			Backend::Routed(front) => RoutedState::poll_complete(&front.consume_passive(), waiter),
		}
	}

	/// The publisher's tie-break priority, as set in [`Info::priority`].
	pub(in super::super) fn priority(&self) -> i8 {
		dispatch!(&self.state, |channel| channel
			.read()
			.info
			.as_ref()
			.map_or(DEFAULT_PRIORITY, |info| info.priority))
	}

	/// Whether the track is open and anyone consumes it right now, without waiting.
	pub(in super::super) fn is_wanted(&self) -> bool {
		!dispatch!(&self.state, |channel| channel.is_closed()) && dispatch!(&self.state, |channel| channel.wanted())
	}

	/// Whether the track is gone, without waiting.
	pub(in super::super) fn is_closed(&self) -> bool {
		dispatch!(&self.state, |channel| channel.is_closed())
	}

	/// Read the current demand and arm `waiter` for the next transition.
	///
	/// Level-triggered: it answers what the demand is *now* and wakes on whichever way it
	/// can move next, so a poll-driven caller watching several tracks at once doesn't have
	/// to track which edge it's waiting for.
	pub(in super::super) fn poll_state(&self, waiter: &kio::Waiter) -> DemandState {
		loop {
			match dispatch!(&self.state, |channel| channel.poll_wanted_changed(waiter, false)) {
				Poll::Ready(Err(_)) => return DemandState::Closed,
				// Not wanted, and armed for it becoming wanted.
				Poll::Pending => return DemandState::Idle,
				// Wanted, so arm for the reverse.
				Poll::Ready(Ok(_)) => match dispatch!(&self.state, |channel| channel.poll_wanted_changed(waiter, true))
				{
					Poll::Ready(Err(_)) => return DemandState::Closed,
					Poll::Pending => return DemandState::Active,
					// Went idle between the two reads, so neither poll armed anything.
					// Start over rather than returning a state with no waker behind it.
					Poll::Ready(Ok(_)) => continue,
				},
			}
		}
	}

	/// [`Self::poll_state`] counting only the subscriptions `audience`'s connection holds, or
	/// every consumer without one.
	pub(in super::super) fn poll_state_in(&self, audience: Option<Audience>, waiter: &kio::Waiter) -> DemandState {
		let state = self.poll_state(waiter);
		match (state, audience) {
			// A connection's subscription is a consumer, so an idle track has none of them.
			(DemandState::Active, Some(audience)) => {
				let subscriptions = dispatch!(&self.state, |channel| channel.read().subscriptions.clone());
				match subscriptions.lock().poll_seated(audience, waiter) {
					true => DemandState::Active,
					false => DemandState::Idle,
				}
			}
			_ => state,
		}
	}

	/// The recorded abort reason, or [`Error::Dropped`] if the track closed without one.
	pub(super) fn abort_reason(&self) -> Error {
		dispatch!(&self.state, |channel| channel
			.read()
			.outcome
			.aborted()
			.cloned()
			.unwrap_or(Error::Dropped))
	}
}

#[cfg(all(test, feature = "async"))]
impl Demand {
	/// Wait until [`Self::wanted`] satisfies `f`, returning it. Errors once the track closes.
	pub(crate) async fn until(&mut self, f: impl Fn(bool) -> bool) -> Result<bool> {
		kio::wait(|waiter| {
			loop {
				match self.poll_wanted_changed(waiter) {
					Poll::Ready(Ok(wanted)) if f(wanted) => return Poll::Ready(Ok(wanted)),
					Poll::Ready(Ok(_)) => continue,
					Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
					Poll::Pending => return Poll::Pending,
				}
			}
		})
		.await
	}
}

/// What [`Demand::poll_state`] found.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(in super::super) enum DemandState {
	/// At least one subscriber.
	Active,
	/// No subscribers, but the track is still open.
	Idle,
	/// The track is gone; it will never be demanded again.
	Closed,
}

/// A watch-only handle to a track's live arrivals.
// Legacy fetch batches share one ledger read per poll.
pub(crate) struct Arrivals {
	pub(super) state: kio::ConsumerPassive<TrackState>,
}

#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
impl Arrivals {
	/// Whether both handles watch the same track.
	// A fetch batch may share only one track's arrival ledger.
	pub(crate) fn same_channel(&self, other: &Self) -> bool {
		self.state.is_clone(&other.state)
	}

	/// Read the ledger and wake its owner when arrivals or terminal bounds change.
	// One owner watch opens batch deadlines without waking each held fetch.
	pub(crate) fn poll(&self, waiter: &kio::Waiter) -> ArrivalRead<'_> {
		let _ = self.state.poll(waiter, |_| Poll::<()>::Pending);
		let state = self.state.read();
		let grace = state.arrival_grace();
		ArrivalRead { state, grace }
	}
}

/// A locked arrival ledger, so a batch never copies or re-locks its runs per fetch.
pub(crate) struct ArrivalRead<'a> {
	pub(super) state: kio::Ref<'a, TrackState>,
	pub(super) grace: Duration,
}

#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
impl ArrivalRead<'_> {
	/// Whether the live feed can no longer deliver any missing group.
	// The batch checks closure without re-locking the track.
	pub(crate) fn is_closed(&self) -> bool {
		self.state.is_closed()
	}

	/// Gaps that can expire held fetches, including the gap before the first arrival.
	// Only the session's held-fetch deadline index needs all live gaps.
	pub(crate) fn folds(&self) -> impl Iterator<Item = (ops::Range<u64>, crate::clock::Instant)> + '_ {
		self.state.data.production.arrivals.folds(self.grace)
	}

	/// Judge one live group and register only for its own arrival or terminal bound: the
	/// group, the error it was given up with, or `None` once it is never coming.
	// Legacy wires lack FETCH, so held requests need the live-feed verdict.
	pub(crate) fn poll_group(
		&self,
		key: u64,
		now: crate::clock::Instant,
		waiter: &kio::Waiter,
	) -> Poll<Result<Option<group::Consumer>>> {
		match self.state.poll_arrival(key, now, self.grace, waiter) {
			Poll::Pending if self.state.is_closed() => Poll::Ready(Ok(None)),
			res => res,
		}
	}

	/// The groups of `groups` [`Self::poll_group`] gives up on, judged by run, so a span a
	/// peer made wide costs what the cache and ledger hold rather than its width.
	// Legacy wires lack FETCH, so a held fill settles what the feed gave up in bulk.
	pub(crate) fn given_up(&self, groups: ops::Range<u64>, now: crate::clock::Instant) -> RangeSet<u64> {
		let state = &*self.state;
		let mut gone = RangeSet::new();
		let mut give_up = |groups: ops::Range<u64>| {
			if !groups.is_empty() {
				gone.insert(groups);
			}
		};
		let closed = self.state.is_closed();
		let start = state.data.upstream.start.key().unwrap_or(0);
		let fin = state.final_key().unwrap_or(u64::MAX);
		for hole in miss::holes(state, groups) {
			if closed {
				give_up(hole);
				continue;
			}
			give_up(hole.start..hole.end.min(start));
			give_up(hole.start.max(fin)..hole.end);
			for (dropped, _) in state.data.drops.map.overlapping(&hole) {
				give_up(dropped.start.max(hole.start)..dropped.end.min(hole.end));
			}
			// Every group of a gap folds at once: its grace runs from the run above it.
			let folded = |gap: u64| {
				state
					.data
					.production
					.arrivals
					.folds_at(gap, self.grace)
					.is_some_and(|at| at <= now)
			};
			let mut from = hole.start;
			for arrived in state.data.production.arrivals.accounted(hole.clone()) {
				if from < arrived.start && folded(from) {
					give_up(from..arrived.start);
				}
				from = arrived.end;
				give_up(arrived);
			}
			if from < hole.end && folded(from) {
				give_up(from..hole.end);
			}
		}
		gone
	}
}

/// A live join newest first over the whole history oldest first, reading by rank a backlog of
/// groups a second apart that the live join finds stale, for the `publisher` bench: each read
/// hands out the oldest by the history, so a live join judging the backlog afresh on every read
/// shows up as a slope over it.
#[cfg(all(feature = "async", any(test, feature = "_fuzz")))]
pub(crate) struct RankedBench {
	_producer: Producer,
	subscriber: Subscriber,
	/// The groups left for the history.
	stale: u64,
}

#[cfg(all(feature = "async", any(test, feature = "_fuzz")))]
#[expect(
	deprecated,
	reason = "benches end groups without a declared end until 0.23 removes the call"
)]
impl RankedBench {
	/// `backlog` groups, of which the live join reads the newest two.
	pub(crate) fn new(backlog: u64) -> Self {
		use crate::{Timestamp, frame::Frame};
		let producer = Producer::new(Arc::new(crate::broadcast::Info::default()), "bench", Info::timed());
		let live = Range::from(Start::live(Some(Duration::from_secs(1)))).with_priority(9);
		let history = Range::ALL.with_priority(1).with_order(Order::Ascending);
		let subscriber = producer.subscribe(Subscription::default().with_ranges([live, history]));
		for key in 0..backlog {
			let mut group = producer.create_empty(crate::group::Info { start: key }).unwrap();
			let at = Timestamp::from_millis(key * 1000).unwrap();
			group.write_frame(Frame::new(at, &b"x"[..])).unwrap();
			group.finish().unwrap();
		}
		let mut bench = Self {
			_producer: producer,
			subscriber,
			stale: backlog.saturating_sub(2),
		};
		for _ in 0..backlog.min(2) {
			bench.read();
		}
		bench
	}

	/// Alternating priorities with two groups or a backlog in the lower priority.
	pub(crate) fn ranges(count: u64, backlog: bool) -> Self {
		let producer = Producer::new(Arc::new(crate::broadcast::Info::default()), "bench", Info::timed());
		producer.starts_at_keys();
		let ranges = (0..count).map(|key| {
			Range::from(Start::Time(key))
				.with_end(key)
				.with_priority((key % 2) as i8)
		});
		let subscriber = producer.subscribe(Subscription::default().with_ranges(ranges));
		let (end, step) = if backlog { (count, 2) } else { (2, 1) };
		for start in (0..end).step_by(step) {
			let mut group = producer.create_empty(crate::group::Info { start }).unwrap();
			if backlog {
				// Give the edge a timestamp so finding it does not walk empty groups.
				let at = crate::Timestamp::from_millis(start).unwrap();
				group.write_frame(crate::frame::Frame::new(at, &b"x"[..])).unwrap();
			}
			group.finish().unwrap();
		}
		let mut bench = Self {
			_producer: producer,
			subscriber,
			stale: 1,
		};
		// Settle the initial walk before timing the next pick.
		bench.read();
		bench
	}

	/// Admit empty ranges between the winning backlog and a cached upper key.
	pub(crate) fn edited(count: u64) -> Self {
		let producer = Producer::new(Arc::new(crate::broadcast::Info::default()), "bench", Info::timed());
		producer.starts_at_keys();
		let subscriber =
			producer.subscribe(Subscription::default().with_ranges([Range::ALL.with_end(3).with_priority(1)]));
		for start in [0, 1, 2, 3, 4 + 2 * count] {
			let at = crate::Timestamp::from_millis(start).unwrap();
			producer
				.append_group(crate::frame::Frame::new(at, &b"x"[..]))
				.unwrap()
				.finish()
				.unwrap();
		}
		let mut bench = Self {
			_producer: producer,
			subscriber,
			stale: 1,
		};
		bench.read();
		let add = (1..=count)
			.map(|id| {
				let key = 2 + 2 * id;
				(id, Range::from(Start::Time(key)).with_end(key))
			})
			.collect();
		bench
			.subscriber
			.edit(Edit {
				add,
				..Default::default()
			})
			.unwrap();
		bench.read();
		bench
	}

	/// Hand out the whole stale backlog.
	pub(crate) fn drain(&mut self) {
		for _ in 0..self.stale {
			self.read();
		}
	}

	fn read(&mut self) {
		#[expect(clippy::panic, reason = "the benchmark preloads the entire backlog")]
		let std::task::Poll::Ready(Ok(Some(_))) = self.subscriber.poll_recv_group_above(None, &kio::Waiter::noop())
		else {
			panic!("a group is unread");
		};
	}
}

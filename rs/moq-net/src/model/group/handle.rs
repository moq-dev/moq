use super::*;

/// Shared group state without permission to write frames or finish the group.
#[derive(Clone)]
// Sessions need an abortable observer while public callers use Demand.
pub(crate) struct Handle {
	// The group's frames reach its track and cache account, so the cell proves `Send`
	// once here instead of inside every session machine holding a group.
	pub(super) state: kio::Producer<ChannelState>,
	pub(super) info: Info,
	pub(super) track: track::Info,
	pub(super) cache: Arc<cache::Track>,
	pub(super) alive: Arc<Alive>,
}

/// A group the track no longer caches, held without keeping it open or allocated, so a
/// track abort can still end it while its writer adds to it.
pub(in crate::model) struct Detached {
	state: kio::Weak<ChannelState>,
	info: Info,
	track: track::Info,
	cache: Arc<cache::Track>,
	alive: Arc<Alive>,
}

impl Detached {
	/// The group, while it is neither finished nor aborted.
	pub(in crate::model) fn writing(&self) -> Option<Handle> {
		let handle = Handle {
			state: self.state.upgrade()?,
			info: self.info,
			track: self.track.clone(),
			cache: self.cache.clone(),
			alive: self.alive.clone(),
		};
		(!handle.is_settled()).then_some(handle)
	}

	/// The group, while anything still holds it and it is not aborted.
	pub(in crate::model) fn held(&self) -> Option<Handle> {
		let handle = Handle {
			state: self.state.upgrade()?,
			info: self.info,
			track: self.track.clone(),
			cache: self.cache.clone(),
			alive: self.alive.clone(),
		};
		(!handle.is_aborted()).then_some(handle)
	}
}

/// Whether a group failed, without holding it open or pinning its frames.
pub(in crate::model) struct Fate(Arc<Alive>);

impl Alive {
	/// The abort's phase. Acquire pairs with the abort's release.
	fn fall(&self) -> Fall {
		Fall::from_u8(self.fall.load(Ordering::Acquire))
	}
}

impl Fate {
	/// Whether the group was aborted other than by cache policy (`Old`, `Timeout`,
	/// `Evicted`): it failed or was given up, rather than aged out of a cache.
	pub(in crate::model) fn failed(&self) -> bool {
		self.0.fall() == Fall::Abandoned
	}
}

pub(super) struct Alive {
	// Monotone mirror of an aborted `GroupState::outcome`, with why, for track scans that
	// already hold the track lock. Set once, whole: an unset one only hands out a group
	// that is concurrently aborting, and it is set after the outcome, so it can never hide
	// a live group. Readable through [`Fate`] once the group is gone.
	//
	// Only ever read on its own. A decision that pairs the abort with something else
	// out of `GroupState` has to read both under one guard, or the two halves can
	// straddle the abort: see `Handle::live_first_frame`.
	//
	// A [`Fall`] as one atomic phase rather than a `OnceLock`, whose first set takes a
	// slow path on every released group.
	pub(super) fall: AtomicU8,
	// Set once frame 0's rewind check ran, so later writes skip the track lock it takes. A
	// stale false only takes that lock once more.
	pub(super) checked: AtomicBool,
	// Monotone mirror of `GroupState::started` for the first frame or the finish, set under
	// the group lock after `timeline`/`outcome` is updated and before the lock is released:
	// no reader can observe `GroupState::started()` true (so `poll_started` skips registering)
	// while seeing a stale false here.
	pub(super) started: AtomicBool,
	// The cache stamp `GroupState::charge` shares, held here as well so readers record their
	// accesses without the group lock, and so the eviction and expiry walks can weigh a
	// candidate without taking the group lock they already hold the track lock over.
	pub(super) access: Arc<cache::Access>,
	// The `GroupState::pace` cursors read committed frames from and report their reads to,
	// both without the group lock.
	pub(super) pace: Arc<Pace>,
	// When the group was created here, on the ambient clock; see [`Consumer::created`].
	pub(super) created: crate::clock::Instant,
	// Whether this is a metadata copy, mirroring `GroupState::meta` for reads without its lock.
	pub(super) meta: bool,
	// The budget a fill that delivers this copy asked under, `Duration::MAX` for none, unset for
	// the live feed's: set before the copy is published and never after, so a reader of it always
	// sees which.
	pub(super) filled: OnceLock<Duration>,
}

impl std::ops::Deref for Handle {
	type Target = Info;

	fn deref(&self) -> &Self::Target {
		&self.info
	}
}

impl Handle {
	/// Check a GROUP_END even while an in-flight frame owns the writer.
	#[cfg(any(feature = "async", test))]
	pub(crate) fn check_end(&self, end: u64) -> Result<()> {
		self.check_end_under(&self.cache.spans(), end).map(|_| ())
	}

	// A whole empty group has no frame 0 to admit its start. A partial copy still bounds
	// its end against the next start, but never binds a start of its own.
	pub(super) fn check_end_under(&self, spans: &track::Spans, end: u64) -> Result<Origin> {
		let state = self.state.read();
		let highest = match state.timeline {
			Timeline::Timed { latest, .. } => latest.value(),
			Timeline::Empty | Timeline::Untimed => 0,
		};
		if end < self.start.max(highest) {
			return Err(Error::Stream(StreamError::TimestampMismatch));
		}
		let neighbors = spans.neighbors(self.start, state.rule);
		neighbors.end(end)?;
		if state.next_index == 0 && state.range_end != Some(0) && state.wire().is_none_or(|wire| wire.first_object) {
			return neighbors.admit(self.start);
		}
		Ok(Origin::Unchecked)
	}

	#[cfg(feature = "async")]
	pub(crate) fn wire(&self) -> Option<Wire> {
		self.state.read().wire().cloned()
	}

	#[cfg(feature = "async")]
	pub(crate) fn set_wire(&self, mut wire: Wire) -> Result<()> {
		let mut state = modify(&self.state)?;
		// A head adopted before the header arrived holds the objects below the stream's.
		if let Some(first_object) = state.adopted {
			wire.first_object = first_object;
			wire.first_id = state.offset as u64;
			wire.last = wire.last.or((state.next_index as u64).checked_sub(1));
		}
		state.relay().wire = Some(wire);
		Ok(())
	}

	#[cfg(feature = "async")]
	pub(crate) fn mark_gap(&self, id: u64, gap: Option<u64>) -> Result<()> {
		if gap.is_some_and(|gap| gap > id) {
			return Err(Error::MalformedTrack);
		}
		let mut state = modify(&self.state)?;
		let offset = state.offset as u64;
		// Called before the frame carrying `id` is written, so it lands here.
		let next = state.next_index as u64;
		if let Some(wire) = state.wire_mut() {
			let missing = match wire.last {
				None => id.checked_sub(offset).ok_or(Error::MalformedTrack)?,
				Some(prior) => id
					.checked_sub(prior)
					.and_then(|step| step.checked_sub(1))
					.ok_or(Error::MalformedTrack)?,
			};
			if wire.last.is_some() && gap.is_some_and(|gap| gap > missing) {
				return Err(Error::MalformedTrack);
			}
			// A first object's gap may also cover IDs below where this copy starts. Timestamp
			// Object IDs skip the ticks between frames with no Prior Object ID Gap, so a FETCH
			// judges such a copy's missing head by its first ID instead (`ietf::publisher`).
			if self.track.timescale.is_none() && missing > 0 && gap.is_none_or(|gap| gap < missing) {
				wire.hole.get_or_insert(next);
			}
		}
		Ok(())
	}

	/// Keep GROUP_FIN for replay through a relay, independently of a following status object.
	#[cfg(feature = "async")]
	pub(crate) fn set_group_fin(&self, end: u64, fields: super::super::object::Fields) -> Result<()> {
		let mut state = modify(&self.state)?;
		if state.relay.as_ref().is_some_and(|relay| relay.group_fin.is_some()) {
			return Err(Error::MalformedTrack);
		}
		let bytes = fields.heap();
		state.charge.add(bytes);
		let relay = state.relay();
		relay.bytes += bytes;
		relay.group_fin = Some((end, Arc::new(fields)));
		Ok(())
	}

	#[cfg(feature = "async")]
	pub(crate) fn group_fin(&self) -> Option<u64> {
		self.state
			.read()
			.relay
			.as_ref()?
			.group_fin
			.as_ref()
			.map(|(end, _)| *end)
	}

	#[cfg(feature = "async")]
	pub(crate) fn set_end_object(&self, fields: super::super::object::Fields) -> Result<()> {
		let mut state = modify(&self.state)?;
		if state.outcome.frames().is_some() || state.relay.as_ref().is_some_and(|relay| relay.end_object.is_some()) {
			return Err(Error::MalformedTrack);
		}
		// Terminal metadata is bounded like a frame's fields and ends the group, so it sheds
		// nothing: trimming for it could evict a last frame no reader has taken yet.
		let bytes = fields.heap();
		state.charge.add(bytes);
		let relay = state.relay();
		relay.bytes += bytes;
		if let Some(wire) = &mut relay.wire {
			relay.last_before_end = wire.last;
			wire.last = Some(fields.id);
		}
		relay.end_object = Some(Arc::new(fields));
		Ok(())
	}

	/// Whether `reader` may ride this copy at its frame: it holds the frame, no further
	/// than [`admit`] behind the end of the last frame its fastest reader took, so the
	/// front shedding as the writer runs a whole window ahead, plus a frame as large as any
	/// it committed, still leaves it in place.
	pub(in crate::model) fn admits(&self, reader: &Consumer) -> bool {
		let index = reader.cursor.index;
		let state = self.state.read();
		// Frames adopted below the log sit off this copy's pace scale.
		if state.outcome.error().is_some() || index < state.log.base() {
			return false;
		}
		// A plain read of a compressed copy inflates its frame from every slice since the
		// last one inflated, which must all still be held, from frame 0.
		if let Some(plain) = state.plain(reader.cursor.raw)
			&& (state.offset != 0
				|| plain.len.load(Ordering::Acquire).min(index) < state.held()
				|| plain.shed_past(index))
		{
			return false;
		}
		let start = match state.frames().get(index) {
			Some(entry) => entry.end - entry.cost(),
			None if index == state.committed() => state.pace.written(),
			None => return false,
		};
		let lead = state.pace.window().saturating_add(state.largest);
		state.pace.read().saturating_sub(start) <= admit(lead)
	}

	/// How many frames this copy shows the group holds, if past `at`, to a reader at `index`;
	/// see [`GroupState::shown_past`].
	pub(in crate::model) fn shown_past(&self, at: usize, index: usize) -> Option<usize> {
		self.state.read().shown_past(at, index)
	}

	/// One past the last frame this copy committed: how far its writer got.
	pub(in crate::model) fn committed(&self) -> usize {
		self.state.read().committed()
	}

	/// Watch the live edge inside an open group, where commits do not wake the track.
	pub(in crate::model) fn watch_committed(&self, waiter: &kio::Waiter) -> usize {
		let mut committed = 0;
		let _ = self.state.poll_ref(waiter, |state| {
			committed = state.committed();
			Poll::<()>::Pending
		});
		committed
	}

	/// Whether a fill delivers this copy, rather than the live feed.
	pub(in crate::model) fn is_filled(&self) -> bool {
		self.alive.filled.get().is_some()
	}

	/// The frames this copy committed, from the first it was written from, watching for the next
	/// commit or its end as [`Self::watch_committed`] does.
	pub(in crate::model) fn watch_held(&self, waiter: &kio::Waiter) -> std::ops::Range<u64> {
		let mut held = 0..0;
		let _ = self.state.poll_ref(waiter, |state| {
			held = state.offset as u64..state.committed() as u64;
			Poll::<()>::Pending
		});
		held
	}

	/// Whether `reader` reads this copy.
	pub(in crate::model) fn is_read_by(&self, reader: &Consumer) -> bool {
		Arc::ptr_eq(&self.alive, &reader.cursor.alive)
	}

	/// Whether `other` is a handle of this same copy.
	pub(in crate::model) fn is_copy(&self, other: &Handle) -> bool {
		Arc::ptr_eq(&self.alive, &other.alive)
	}

	/// Abort the group without taking ownership of its writer.
	// Sessions cancel a group while its writer is in a frame.
	pub(crate) fn abort(&self, err: Error) -> Result<()> {
		self.close_aborted(err)?;
		self.abandoned();
		Ok(())
	}

	/// Give the copy up as this side's transport evicted its stream: its frames are freed, as
	/// the pool's eviction frees them, and its readers read `Error::Stream(StreamError::Evicted)`.
	/// A reader of the track yet to take it asks for it again; see
	/// [`track::TrackState::evict_received`].
	#[cfg(feature = "async")]
	pub(crate) fn evict_received(&self) {
		let cached =
			(self.cache.track()).is_some_and(|track| track::TrackState::evict_received(&track, self.start, self));
		if !cached {
			let _ = self.close_aborted(Abort::Evicted);
		}
	}

	/// Abort the group with the error its stream was reset with, as [`Abort::Received`]. A
	/// reset with [`StreamError::Skip`] is the publisher's word that the group will never
	/// exist, so the track records it skipped, as [`Producer::skip`] does.
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(crate) fn abort_received(&self, err: Error) -> Result<()> {
		let skipped = matches!(err, Error::Stream(StreamError::Skip));
		self.close_aborted(Abort::Received(err))?;
		match skipped {
			true => {
				if let Some(track) = self.cache.track() {
					track::TrackState::skip_group(&track, self.start);
				}
			}
			false => self.abandoned(),
		}
		Ok(())
	}

	/// [`Self::abort_unfinished`] with [`StreamError::Cancel`], telling the track if it gave the
	/// copy up. Takes the track lock, so never from a path that holds it: a group made under
	/// it is a [`Fresh`] until handed out.
	pub(super) fn abandon(&self) {
		if self.abort_unfinished(Error::Stream(StreamError::Cancel)) {
			self.abandoned();
		}
	}

	/// Tell the track this copy was given up for now, so it reclaims the slot at once: a
	/// reader owed it misses it now rather than once a scan reclaims it. Takes the track lock,
	/// so never from a path that holds it.
	pub(super) fn abandoned(&self) {
		if let Some(track) = self.cache.track() {
			track::TrackState::abandon_group(&track, self.start);
		}
	}

	/// Abort the group with `err` unless it already holds every frame: the publisher gave
	/// up a group still arriving, while one that finished here stays whole.
	// Sessions cancel an unfinished FETCH while its writer belongs to its data stream.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn abort_open(&self, err: Error) {
		self.abort_unfinished(err);
	}

	/// Abort the copy unless it already ended, returning whether it did.
	pub(in crate::model) fn abort_unfinished(&self, abort: impl Into<Abort>) -> bool {
		if let Ok(state) = self.state.write()
			&& state.outcome.frames().is_none()
		{
			self.commit_abort(state, abort);
			return true;
		}
		false
	}

	pub(in crate::model) fn content(&self) -> Option<Arc<Content>> {
		self.state.read().content.clone()
	}

	pub(in crate::model) fn activate_content(&self) -> Result<Option<Arc<Content>>> {
		let Ok(mut state) = self.state.write() else {
			return Ok(None);
		};
		if state.outcome.error().is_some() {
			return Ok(None);
		}
		if let Some(content) = &state.content {
			return Ok(Some(content.clone()));
		}
		let content = Content::new(&state.charge, state.flate.as_ref().map(|flate| flate.plain.clone()));
		content.attach(&state.charge);
		state.content = Some(content.clone());
		let loaded = (|| -> Result<()> {
			// The warm head's frames, then the tail run past the gap a shed left after them.
			let frames = state.frames();
			let held: Vec<(usize, Entry)> = (0..state.warm().len())
				.chain(state.held()..state.committed())
				.filter_map(|index| Some((index, frames.get(index)?.clone())))
				.collect();
			drop(frames);
			for (index, entry) in held {
				let key = Content::key(index, entry.fields.as_deref(), state.wire().is_some());
				let transferred = state.charge.transfer(entry.frame.payload.len() as u64);
				let shared = content.row(
					Spec {
						key,
						size: entry.frame.payload.len() as u64,
						inflated: state.flate.as_ref().map(|_| entry.inflated),
					},
					Input::Whole(entry.frame.payload),
					&state.charge,
					Some(transferred),
				)?;
				*state
					.frames()
					.get(index)
					.expect("entry remains under the group guard")
					.owner
					.lock() = Some(shared);
			}
			if state.partial.as_ref().is_some_and(|partial| !partial.scratch) {
				let partial = state.partial.as_ref().expect("checked above");
				let key = Content::key(state.next_index - 1, partial.fields.as_deref(), state.wire().is_some());
				let (buf, inflated, charged) = (partial.buf.clone(), partial.inflated, partial.charged);
				let transferred = state.charge.transfer(charged);
				buf.bill_view(state.charge.extra());
				content.row(
					Spec {
						key,
						size: buf.size() as u64,
						inflated,
					},
					Input::Stream(Some(buf)),
					&state.charge,
					Some(transferred),
				)?;
			}
			Ok(())
		})();
		if let Err(err) = loaded {
			self.commit_abort(state, err.clone());
			return Err(err);
		}
		Ok(Some(content))
	}

	pub(in crate::model) fn register_content(&self, contents: &Contents) {
		let state = self.state.read();
		if let Some(content) = &state.content {
			contents.insert(self.start, content, &state.charge);
		}
	}

	pub(in crate::model) fn share_content(&self, content: Arc<Content>) {
		let Ok(mut state) = self.state.write() else {
			return;
		};
		debug_assert!(state.partial.is_none() && state.next_index == state.offset);
		let plain = content.attach(&state.charge);
		if let Some(old) = state.content.replace(content) {
			old.detach(Error::Dropped);
		}
		if let (Some(flate), Some(plain)) = (&mut state.flate, plain) {
			flate.plain = plain;
		}
	}

	pub(in crate::model) fn same_content(&self, other: &Self) -> bool {
		match (self.content(), other.content()) {
			(Some(a), Some(b)) => Arc::ptr_eq(&a, &b),
			_ => false,
		}
	}

	/// Shed whole frames from the front toward `debt`, freeing at most about `cap`, and
	/// return the bytes freed: see [`GroupState::shed`]. Takes the group's lock, under the
	/// track's.
	pub(in crate::model) fn shed(&self, debt: u64, cap: u64) -> u64 {
		match self.state.write() {
			Ok(mut state) => state.shed(debt, cap),
			Err(_) => 0,
		}
	}

	/// Shed like [`Self::shed`] while the group still grows: a finished live edge is pinned,
	/// what a new reader starts from. When its writer paces, as a session's ingest does, never
	/// what its fastest reader, or one still to pick it up, has yet to take: nothing brings
	/// that back, and pacing bounds it.
	pub(in crate::model) fn shed_growing(&self, debt: u64, cap: u64) -> u64 {
		// Before the write guard, which this reads through the state.
		let owed = self.alive.pace.paces() && self.owed();
		match self.state.write() {
			Ok(mut state) if state.outcome.frames().is_none() => match owed {
				true => state.shed_owed(self.alive.pace.read(), debt, cap),
				false => state.shed(debt, cap),
			},
			_ => 0,
		}
	}

	/// Shed like [`Self::shed`] a flight, but of a compressed group never what its fastest rider
	/// has yet to take: one that loses a slice before inflating it replays the group from frame
	/// 0, and pacing bounds what it leaves.
	pub(in crate::model) fn shed_flight(&self, debt: u64, cap: u64) -> u64 {
		// Before the write guard, which this reads through the state.
		let owed = self.track.compressed() && self.alive.pace.paces() && self.owed();
		match self.state.write() {
			Ok(mut state) if owed => state.shed_owed(self.alive.pace.read(), debt, cap),
			Ok(mut state) => state.shed(debt, cap),
			Err(_) => 0,
		}
	}

	/// Shed every frame this copy holds, as [`GroupState::shed_all`] does. A frame still
	/// arriving cannot be shed, so a copy holding one is aborted with `Error::Stream(StreamError::Evicted)`
	/// instead: only a publisher leaving frames unfinished loses the group itself.
	pub(in crate::model) fn shed_all(&self) {
		let Ok(mut state) = self.state.write() else {
			return;
		};
		state.shed_all();
		if state.arriving() {
			self.commit_abort(state, Abort::Evicted);
		}
	}

	/// Shed the frames this copy's fastest reader took, see [`GroupState::shed_taken`]. A copy
	/// no reader holds keeps the rest: one not yet handed out is still owed downstream.
	pub(in crate::model) fn shed_taken(&self) {
		let Ok(mut state) = self.state.write() else {
			return;
		};
		state.shed_taken(self.alive.pace.read());
	}

	/// Whether the cache sheds this copy by tier: a plain group whose track refills part of a
	/// live group, so what its readers took goes before cold groups, and a reader reaching a
	/// shed frame boards a flight.
	pub(in crate::model) fn reflies(&self) -> bool {
		self.state.read().reflies()
	}

	/// Shed what every reader of this copy took (Tier 3), keeping its warm head, toward `debt`
	/// and freeing at most about `cap`; returns the bytes freed. With no reader left, one that
	/// held it once and left, or one no reader is owed, keeps only [`FLOOR`] of its tail run. A
	/// copy no reader held yet keeps every frame when it starts past frame 0, such as a flight
	/// waiting for its first rider. A no-op unless it [`reflies`](Self::reflies).
	pub(in crate::model) fn shed_read(&self, debt: u64, cap: u64) -> u64 {
		// Before the write guard, which these read through the state.
		let (owed, held) = (self.owed(), self.held());
		let Ok(mut state) = self.state.write() else {
			return 0;
		};
		if !state.reflies() {
			return 0;
		}
		// Under the guard, so a reader the state lets on since is counted.
		let end = match self.alive.pace.slowest() {
			Some(at) => at,
			None if owed || (!held && state.offset != 0) => return 0,
			None => {
				let released = state.charge.released_window();
				let end = state.floor_end();
				return state.shed_below(end, debt.max(released), cap.max(released));
			}
		};
		state.shed_below(end, debt, cap)
	}

	/// Shed what this copy's fastest reader took (Tier 2), keeping its warm head: slower readers
	/// board a flight for it. Never what that reader has yet to take within its pacing window
	/// (Tier 0), only what a writer that ran past its pacing left beyond it. Returns the bytes
	/// freed. A no-op unless it [`reflies`](Self::reflies).
	pub(in crate::model) fn shed_lag(&self, debt: u64, cap: u64) -> u64 {
		let Ok(mut state) = self.state.write() else {
			return 0;
		};
		if !state.reflies() {
			return 0;
		}
		let end = state.taken_end(self.alive.pace.read()).max(state.outrun_end());
		state.shed_below(end, debt, cap)
	}

	/// Drop this copy's warm head (Tier 1) toward `debt`, returning the bytes freed: a reader
	/// joining at frame 0 boards a flight from there instead. A head larger than `debt` stays,
	/// carrying the debt over as a whole group does, so a small write never costs one.
	pub(in crate::model) fn drop_warm(&self, debt: u64) -> u64 {
		let Ok(mut state) = self.state.write() else {
			return 0;
		};
		// A copy no handler refills any more keeps it: a joiner would find frame 0 evicted.
		match state.warm().is_empty()
			|| !state.reflies()
			|| state.warm_bytes() > debt
			|| state.charge.window_over_capacity()
		{
			true => 0,
			false => state.drop_warm(),
		}
	}

	/// Whether this copy keeps a warm head below a shed gap.
	#[cfg(all(test, feature = "async"))]
	pub(in crate::model) fn warm(&self) -> usize {
		self.state.read().warm().len()
	}

	/// Where the run past the gap a shed left starts.
	#[cfg(all(test, feature = "async"))]
	pub(in crate::model) fn tail_start(&self) -> usize {
		self.state.read().held()
	}

	/// What this copy holds of frames `start..end`.
	#[cfg(all(test, feature = "async"))]
	pub(in crate::model) fn content_range(&self, start: usize, end: usize) -> stats::Content {
		self.state.read().content_range(start, end)
	}

	pub(in crate::model) fn delivery_size(&self) -> u64 {
		let state = self.state.read();
		state.charge.size()
			+ state
				.flate
				.as_ref()
				.and_then(|flate| flate.release.as_ref())
				.map_or(0, |release| release.bill.size())
			+ state.partial.as_ref().map_or(0, |partial| partial.buf.view_size())
	}

	/// Adopt the frames of `head` below where this copy starts, so it holds the group
	/// from `head`'s start, as if this route had delivered them.
	///
	/// A no-op unless it [`Self::adopts`] `head` and the frames fit beside its live tail.
	/// Readers keep their positions, since frames keep their indices. A compressed group
	/// adopts only a compressed head, taking its inflated sizes beside the slices, so its
	/// plain readers inflate from the adopted frames.
	pub(in crate::model) fn adopt_head(&self, head: &Head) {
		if let Some(adopted) = self.take_head(head) {
			self.settle_head(adopted);
			self.cache.record_change(self.start);
		}
	}

	/// Whether a head of `extent` is worth building for this copy; see [`GroupState::adopts`].
	pub(in crate::model) fn adopts(&self, extent: &Extent) -> bool {
		self.state.read().adopts(extent)
	}

	/// The part of [`Self::adopt_head`] that touches only this group, so a track can run it
	/// under its own lock before any reader sees the group: then [`Self::settle_head`], with
	/// that lock released.
	pub(in crate::model) fn take_head(&self, head: &Head) -> Option<Adopted> {
		let Ok(mut state) = self.state.write() else {
			return None;
		};
		if !state.adopts(&head.extent) {
			return None;
		}
		let (start, offset) = (head.extent.start, state.offset);
		let count = offset - start;
		let entries = &head.entries[..count];
		let payload: u64 = entries.iter().map(|entry| entry.frame.payload.len() as u64).sum();
		let metadata: u64 = entries
			.iter()
			.filter_map(|entry| entry.fields.as_ref())
			.map(|fields| fields.heap())
			.sum();
		// Only a head that fits beside the live tail with both their slots, which nothing is
		// shed to make room for.
		let slots = state.slots() + (count * size_of::<Entry>()) as u64;
		if state.tail().saturating_add(payload + metadata + slots) > MAX_CACHE_BYTES {
			state.unfit = Some(start);
			return None;
		}
		let mut adopted = Vec::with_capacity(count);
		for (index, entry) in (start..).zip(entries) {
			let mut entry = entry.clone();
			if state.canonicalize(index, &mut entry).is_err() {
				state.unfit = Some(start);
				return None;
			}
			// Below the log, so off this copy's pace scale: taking it reports nothing.
			entry.end = 0;
			adopted.push(entry);
		}
		// Below the log's first frame, so these never enter it: readers find them here.
		let before = state.front.capacity();
		state.front.reserve(count);
		let growth = ((state.front.capacity() - before) * size_of::<Entry>()) as u64;

		for entry in adopted.into_iter().rev() {
			state.front.push_front(entry);
		}
		// Frames from 0 now come first: count them before the log's.
		if start == 0
			&& let Warm::Counting(_) = state.warm
		{
			let mut prefix = Prefix::default();
			let frames = state.frames();
			for (index, entry) in frames.range(0, state.committed()).enumerate() {
				prefix.push(index, entry.cost());
				if prefix.full {
					break;
				}
			}
			drop(frames);
			state.warm = Warm::Counting(prefix);
		}
		if metadata > 0 {
			state.relay().bytes += metadata;
		}
		state.offset = start;
		state.cache += payload;
		state.written += payload;
		let head_start = entries.iter().find_map(|entry| entry.frame.timestamp.timed());
		let head_latest = entries
			.iter()
			.filter_map(|entry| entry.frame.timestamp.timed())
			.reduce(Timestamp::later);
		state.timeline = match (state.timeline, head_start) {
			(Timeline::Timed { latest, .. }, Some(start)) => Timeline::Timed {
				start,
				latest: latest.later(head_latest.unwrap_or(start)),
			},
			(Timeline::Empty, Some(start)) => Timeline::Timed {
				start,
				latest: head_latest.unwrap_or(start),
			},
			(Timeline::Empty, None) => Timeline::Untimed,
			(timeline, _) => timeline,
		};
		state.adopted = Some(head.first_object);
		if let Some(relay) = state.relay.as_mut()
			&& let Some(wire) = &mut relay.wire
		{
			wire.first_object = head.first_object;
			wire.first_id = start as u64;
			wire.last = wire.last.or(Some(offset as u64 - 1));
			// A terminal object held before any frame leaves the head's last as the newest data.
			if relay.end_object.is_some() {
				relay.last_before_end = relay.last_before_end.or(Some(offset as u64 - 1));
			}
		}
		self.mark_started();
		let extra = metadata + growth + if state.content.is_none() { payload } else { 0 };
		Some(Adopted {
			now: state.charge.add(extra),
			latest: head_latest,
		})
	}

	/// Settle a head [`Self::take_head`] adopted with the track and the cache: the group
	/// counts as content now, as a first frame would make it.
	pub(in crate::model) fn settle_head(&self, adopted: Adopted) {
		// An earlier prefix can lower an already started copy's indexed timestamp.
		self.reveal_started();
		self.cache.settle(adopted.now);
		if let Some(latest) = adopted.latest {
			self.cache.wakes().presented(latest);
		}
	}

	/// One past the index of the last frame written (completed or in-flight), which is
	/// also the index the next frame will get.
	///
	/// Counts any frames the group started past, so it's the group's
	/// logical length rather than the number of frames this handle holds.
	// Sessions observe a group while its sole writer belongs to a frame.
	pub(crate) fn frame_count(&self) -> usize {
		self.state.read().next_index
	}

	/// Whether this copy stores compressed slices; see [`Producer::compressed`].
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn compressed(&self) -> bool {
		self.track.compressed() && !self.alive.meta
	}

	/// Whether this is a metadata copy, holding each frame's header alone.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn is_meta(&self) -> bool {
		self.alive.meta
	}

	/// The newest object's ID, by its moq-transport object ID when the group carries one,
	/// else its frame index; `None` before the first frame. A terminal object does not
	/// count: a publisher's Largest never names the END_OF_GROUP it sends past the last.
	pub(crate) fn last_data_object(&self) -> Option<u64> {
		self.state.read().last_data_object()
	}

	/// Cap the group at `frames`, for a track end inside it, or lift the cap with `None`:
	/// later writes past the cap are [`Error::Closed`]. A frame already at or past the cap is
	/// [`Error::ProtocolViolation`]. An aborted group gets no more frames, so it takes no cap.
	pub(in crate::model) fn limit(&self, frames: Option<u64>) -> Result<()> {
		let Ok(mut state) = self.state.write() else {
			return Ok(());
		};
		let frames = frames.map(|frames| usize::try_from(frames).unwrap_or(usize::MAX));
		if frames.is_some_and(|frames| state.next_index > frames) {
			return Err(Error::ProtocolViolation);
		}
		state.limit = frames;
		Ok(())
	}

	/// Abort with `err` only while nothing consumes the group, returning whether it is
	/// closed. Consumer creation and the check share a lock, so a reader arriving after
	/// [`poll_unwanted`](Self::poll_unwanted) keeps the group alive instead of reading the abort.
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(crate) fn abort_unwanted(&self, err: Error) -> bool {
		match self.state.write_unwanted() {
			kio::Unwanted::Idle(guard) if guard.returned.get().is_some_and(kio::Producer::wanted) => false,
			kio::Unwanted::Idle(guard) => {
				self.commit_abort(guard, err);
				true
			}
			kio::Unwanted::Closed => true,
			kio::Unwanted::Wanted => false,
		}
	}

	pub(in crate::model) fn close_aborted(&self, abort: impl Into<Abort>) -> Result<()> {
		self.commit_abort(modify(&self.state)?, abort);
		Ok(())
	}

	pub(super) fn commit_abort(&self, mut guard: kio::Mut<'_, ChannelState>, abort: impl Into<Abort>) {
		let abort = abort.into();
		let err = abort.error();
		let policy = !matches!(abort, Abort::Received(_) | Abort::LegacyDrop)
			&& matches!(
				err,
				Error::Stream(StreamError::Old) | Error::Timeout | Error::Stream(StreamError::Evicted)
			);
		// Cache policy frees the frames, as does an oversized group whichever write found it,
		// and a skip, which no copy of the group follows; a copy that failed or was given up
		// lends them on.
		let salvage = !policy
			&& !matches!(
				err,
				Error::Stream(StreamError::GroupTooLarge) | Error::Stream(StreamError::Skip)
			);
		let fall = match guard.outcome {
			// A finished group's outcome is settled: an abort only releases its cache.
			Outcome::Finished(..) => Fall::Released,
			_ if policy => Fall::Released,
			_ => Fall::Abandoned,
		};
		guard.outcome = match guard.outcome {
			Outcome::Finished(frames, end) => Outcome::Released(frames, end, abort),
			_ => Outcome::Aborted(abort),
		};
		// After the outcome exists, so a scan reading the mirror never hides a live group.
		// The group lock admits one abort, so this is the only store.
		self.alive.fall.store(fall as u8, Ordering::Release);
		if fall == Fall::Abandoned {
			self.cache.group_loosened(self.start);
		}
		guard.release(salvage);
		guard.close();
		self.cache.record_change(self.start);
	}

	/// Whether the group has been aborted (including pool eviction). The track's
	/// read paths treat an aborted cached group as absent.
	///
	/// Reads the mirror rather than the group's state, so a track scan holding the
	/// track lock never takes the group's. Monotone, and only ever conservative: a
	/// concurrent abort can still read as live for the length of [`Self::abort`],
	/// which hands out a group whose consumer then surfaces the abort.
	pub(crate) fn is_aborted(&self) -> bool {
		self.alive.fall() != Fall::Live
	}

	/// Whether a reader from the group's start finds something without waiting: a frame, or the
	/// group's end.
	pub(in crate::model) fn is_readable(&self) -> bool {
		let state = self.state.read();
		state.committed() > 0 || matches!(state.outcome, Outcome::Finished(..))
	}

	/// Whether the group was aborted only to free its cache, by cache policy or after it
	/// finished, rather than failed. Reads the mirror, like [`Self::is_aborted`].
	pub(in crate::model) fn is_released(&self) -> bool {
		self.alive.fall() == Fall::Released
	}

	/// This group as [`Detached`], for the track to end once it stops caching it.
	pub(in crate::model) fn detach(&self) -> Detached {
		Detached {
			state: self.state.downgrade(),
			info: self.info,
			track: self.track.clone(),
			cache: self.cache.clone(),
			alive: self.alive.clone(),
		}
	}

	/// This group's [`Fate`], readable after the group and its frames are gone.
	pub(in crate::model) fn fate(&self) -> Fate {
		Fate(self.alive.clone())
	}

	/// Whether a transport-bounded copy may answer these requested frames.
	pub(in crate::model) fn covers(&self, frames: Bounds) -> bool {
		let state = self.state.read();
		state.outcome.error().is_none()
			&& state.offset as u64 <= frames.start
			&& match (state.range_end, frames.end) {
				(None, _) => true,
				(Some(cap), Some(end)) => end <= cap as u64,
				(Some(_), None) => false,
			}
	}

	/// Whether the writer finished this copy holding every frame in `frames`: what it wrote,
	/// not its transport cap, reaches `frames.end`, or the group's end when that is `None`, and
	/// none of them was shed since. One guard for all of it, as for [`Self::live_first_frame`].
	pub(in crate::model) fn finished_holding(&self, frames: Bounds) -> bool {
		let state = self.state.read();
		let Some(written) = state.outcome.frames() else {
			return false;
		};
		state.outcome.error().is_none()
			&& usize::try_from(frames.start).is_ok_and(|start| state.resident_from(start))
			&& match frames.end {
				None => state.range_end.is_none(),
				Some(end) => written as u64 >= end,
			}
	}

	/// Mark this copy as back-cut at its current frame count (e.g., a lite-07 stream closed
	/// with bare FIN at a Position End without GROUP_END), so whole-group fetches do not treat
	/// it as covering frames past its current end.
	#[cfg(feature = "async")]
	pub(crate) fn bound_back(&self) {
		if let Ok(mut state) = modify(&self.state)
			&& state.range_end.is_none()
		{
			state.range_end = Some(state.next_index);
			drop(state);
			self.cache.record_change(self.start);
		}
	}

	/// Whether this copy was cut short at the back by its transport request.
	pub(in crate::model) fn back_cut(&self) -> bool {
		self.state.read().range_end.is_some()
	}

	/// Whether this copy holds every frame its request was bounded to, so the group may go on
	/// past it. One that ends before that reached the group's own end.
	pub(super) fn reached_bound(&self) -> bool {
		let state = self.state.read();
		state.range_end.is_some_and(|end| state.next_index >= end)
	}

	/// Whether the writer finished this copy, which a transport bound may end short of the
	/// group's end.
	pub(in crate::model) fn is_settled(&self) -> bool {
		self.state.read().outcome.frames().is_some()
	}

	/// Whether the group's outcome is final, finished or aborted; see [`Self::poll_closed`].
	pub(super) fn is_ended(&self) -> bool {
		self.state.read().poll_outcome().is_ready()
	}

	/// Where the group ends in its track's timescale, once its producer finished it whole
	/// (see [`Producer::finish_at`]).
	pub(crate) fn end(&self) -> Option<u64> {
		match self.state.read().outcome {
			Outcome::Finished(_, end) | Outcome::Released(_, end, _) => end,
			_ => None,
		}
	}

	/// Whether the group was finished: it holds every frame it will ever have.
	pub(crate) fn is_finished(&self) -> bool {
		{
			let state = self.state.read();
			state.outcome.frames().is_some() && state.range_end.is_none()
		}
	}

	/// The index of the first frame this group still holds, or `None` once it has been
	/// aborted. Non-zero when the group started later (see [`Self::start_at`]); a reader
	/// positioned below it fetches the frames it lacks or fails with [`Error::Lagged`].
	///
	/// One guard for both halves, deliberately. The track asks this to decide whether a
	/// cached slot can still answer a request, and reading the abort and the offset
	/// separately lets the abort land between them: the slot reads live, then hands
	/// back an offset it only has because it is dead. The mirror
	/// ([`Self::is_aborted`]) is for scans that ask about the abort alone.
	pub(in crate::model) fn live_first_frame(&self) -> Option<usize> {
		let state = self.state.read();
		state.outcome.error().is_none().then_some(state.offset)
	}

	/// One past the last frame committed to an unfinished group, when that is past its
	/// first: where a replacement route resumes. `None` once the group is finished, or
	/// while it holds nothing a replacement could continue.
	///
	/// The *committed* count, not the written one: a route dying midway through a
	/// chunked frame leaves that frame unusable, so the replacement has to send it
	/// again rather than start after it. Answered under one guard so the count can't be
	/// weighed against an offset from a different moment.
	///
	/// An aborted group still answers: readers that already consumed its head want the
	/// tail, and the count outlives the released cache.
	pub(in crate::model) fn resume_frame(&self) -> Option<usize> {
		let state = self.state.read();
		if (state.outcome.frames().is_some() && state.range_end.is_none()) || state.sparse() {
			return None;
		}
		(state.committed() > state.offset).then_some(state.committed())
	}

	/// Whether `other` is a handle to this same group.
	pub(in crate::model) fn is_clone(&self, other: &Self) -> bool {
		self.state.is_clone(&other.state)
	}

	/// Whether the group opened its first frame or finished, so the track counts it as
	/// content. An aborted group is not content either way.
	///
	/// Reads the mirror rather than the group's state, so a track scan holding the track
	/// lock never takes the group's.
	pub(in crate::model) fn is_started(&self) -> bool {
		self.alive.started.load(Ordering::Acquire)
	}

	/// Record the first frame opening or the group finishing under the group lock, before
	/// dropping the guard wakes `poll_started`. Returns `true` the first time, telling the
	/// caller to notify the track after releasing the group lock.
	pub(super) fn mark_started(&self) -> bool {
		!self.alive.started.swap(true, Ordering::Release)
	}

	/// Record how far a frame just written took the group's span under the spans guard its
	/// check held, then publish its first frame under the track guard, if any, already used to
	/// check its start. The group's lock is released first: whether the cache still holds the
	/// group is read through its slot.
	pub(super) fn frame_started(
		&self,
		track: Option<(&kio::Producer<track::TrackState>, kio::Ref<'_, track::TrackState>)>,
		mut spans: MutexGuard<'_, track::Spans>,
		reached: Reached,
		first: bool,
	) {
		if let (Some(start), Some((_, state))) = (reached.bound, &track)
			&& state.caches(self)
		{
			spans.bind(self.start, start);
		}
		if let Some(latest) = reached.latest {
			spans.reach(self.start, latest);
		}
		// Revealing may write the track, which no spans guard may wait on.
		drop(spans);
		match track {
			Some((producer, state)) if first => self.reveal_under(producer, state),
			Some(_) => {}
			None if first => self.reveal_started(),
			None => {}
		}
	}

	/// Tell the track once a group starts without holding a track guard, as on an
	/// untimed frame or a finish with no frames.
	pub(super) fn reveal_started(&self) {
		if let Some(track) = self.cache.track() {
			self.reveal_under(&track, track.read());
		}
	}

	/// Wake the reads that passed over this group while it was frameless.
	pub(super) fn reveal_under(
		&self,
		track: &kio::Producer<track::TrackState>,
		state: kio::Ref<'_, track::TrackState>,
	) {
		let answers = state.reveal(self);
		drop(state);
		if answers && let Ok(mut state) = track.write() {
			state.shown(self.start);
		}
	}

	/// Where the group starts in presentation time: its first frame's timestamp, or
	/// `None` while no frame has been opened or when that frame is untimed.
	///
	/// Stamped once, when the group's first frame arrives, so it measures the group's
	/// place in the media timeline rather than when it happened to be delivered. That
	/// is what lets the track tell a burst of old content apart from live content (see
	/// [`track::Subscriber`]).
	///
	/// `None` for a group accepted [unverified](Origin::Unverified) below the track's eviction
	/// watermark too: nothing proves where it starts, so it drives no media-time expiry.
	pub(in crate::model) fn timestamp(&self) -> Option<Timestamp> {
		let state = self.state.read();
		match state.timeline {
			Timeline::Timed { start, .. } if state.origin != Origin::Unverified => Some(start),
			_ => None,
		}
	}

	/// Highest PTS among this group's timed frames, or `None` while it is empty or untimed.
	///
	/// The newest servable group's highest PTS drives presentation-time drift.
	/// Decode-order B-frames cannot move that edge backwards.
	pub(in crate::model) fn latest(&self) -> Option<Timestamp> {
		let state = self.state.read();
		match state.timeline {
			Timeline::Timed { latest, .. } if state.origin != Origin::Unverified => Some(latest),
			_ => None,
		}
	}

	/// The group's full cached footprint (payload plus fixed overhead, and a compressed
	/// group's inflated copy as far as it is built), used by the track to size this group
	/// as an eviction victim.
	pub(in crate::model) fn cache_size(&self) -> u64 {
		let state = self.state.read();
		state.charge.size()
			+ state
				.flate
				.as_ref()
				.and_then(|flate| flate.release.as_ref())
				.map_or(0, |release| release.bill.size())
			+ state.content.as_ref().map_or_else(
				|| state.flate.as_ref().map_or(0, |flate| flate.plain.bill.size()),
				|content| content.size(),
			) + state.partial.as_ref().map_or(0, |partial| partial.buf.view_size())
	}

	/// Whether the payload written after the first frame exceeds `ratio` times the first
	/// frame: what [`track::Info::refresh`] judges a join by. A group holding no first
	/// frame (one started past it, or not written yet) has nothing to compare against,
	/// unless it shed it, which a joiner could only read as `Error::Stream(StreamError::Evicted)`.
	pub(in crate::model) fn over_refresh(&self, ratio: u32) -> bool {
		let state = self.state.read();
		if state.offset != 0 {
			return false;
		}
		let first = state.frames().get(0).map(|entry| entry.frame.payload.len() as u64);
		let Some(first) = first else {
			return state.outcome.error().is_none() && state.held() > 0;
		};
		// Every byte written past frame 0, not what is still cached: a middle shed behind the
		// warm head still grew the group.
		state.written.saturating_sub(first) > first.saturating_mul(ratio.into())
	}

	/// Tick of the group's last cache access, driving eviction protection and age
	/// expiry (see [`cache::Pool::average`]).
	pub(in crate::model) fn cache_accessed(&self) -> u64 {
		self.alive.access.get()
	}

	/// Coarse clock tick of the group's last cache access, used by age expiry.
	pub(in crate::model) fn cache_accessed_tick(&self, now: Option<u64>) -> Option<u64> {
		self.alive.access.tick(now)
	}

	/// Enter the group into the evictable population: demoted from the live edge,
	/// or inserted behind it. Idempotent; a no-op once the group is closed.
	pub(in crate::model) fn cache_demote(&self) {
		if let Ok(mut state) = self.state.write() {
			state.charge.demote();
			if let Some(content) = &state.content {
				content.siblings.demote();
			}
		}
	}

	/// Stop billing the session for this copy as it leaves the cache, though it lives on for
	/// its holders, unless a sibling copy sharing its frames is still the live edge.
	pub(in crate::model) fn cache_leave_edge(&self) {
		if let Ok(mut state) = self.state.write() {
			state.charge.leave_edge();
			if let Some(content) = &state.content {
				content.siblings.update(&state.charge);
			}
		}
	}

	/// Bill the group to its session's live edges: its track's newest, which eviction never
	/// takes. Idempotent; a no-op once demoted or closed.
	pub(in crate::model) fn cache_promote(&self) {
		if let Ok(mut state) = self.state.write() {
			state.charge.promote();
			if let Some(content) = &state.content {
				content.siblings.update(&state.charge);
			}
		}
	}

	/// Mark the group as a fill holding it, a consumer pinning it, or its track's floor keeping
	/// it does, or stop: see [`cache::Charge::mark`]. A fill's hold goes through a read guard,
	/// so holding wakes no consumer; a pin or floor moves the group's access sample, which
	/// takes the write guard, as demoting does. A no-op once the group is closed, whose
	/// charge cleared every mark.
	pub(in crate::model) fn cache_mark(&self, mark: cache::Mark, on: bool) {
		match mark {
			cache::Mark::Held => {
				let state = self.state.read();
				state.charge.hold(on);
				// Frames a sibling copy wrote first bill that copy, so it is marked with this one.
				if let Some(content) = &state.content {
					content.siblings.update(&state.charge);
				}
			}
			cache::Mark::Pinned | cache::Mark::Floor => {
				// Marks change only under the track lock, so a copy already as asked takes no
				// write, which would wake its readers: removing a slot clears every mark.
				if self.state.read().charge.marked(mark) == on {
					return;
				}
				if let Ok(mut state) = self.state.write() {
					state.charge.mark(mark, on);
					if let Some(content) = &state.content {
						content.siblings.update(&state.charge);
					}
				}
			}
		}
	}

	/// Record a cache access (delivery to a subscriber, a FETCH hit, or a fetched
	/// backfill's birth), protecting the group from eviction and restarting its
	/// expiry clock. Takes no lock and wakes no consumer parked on the group. Harmless
	/// on a closed group: its charge is already cleared.
	pub(in crate::model) fn cache_refresh(&self) {
		self.alive.access.refresh(self.cache.pool());
	}

	/// Create a new consumer for the group.
	// Sessions observe a group while its sole writer belongs to a frame.
	pub(crate) fn consume(&self) -> Consumer {
		let state = self.state.consume();
		self.hold();
		self.consumer(state)
	}

	/// Create a consumer, or `None` once the group is aborted. Paired with
	/// [`abort_unwanted`](Self::abort_unwanted): the closed check and the count share its
	/// lock, so a consumer either exists in time to decline the abort or is never made.
	pub(in crate::model) fn try_consume(&self) -> Option<Consumer> {
		let state = self.state.passive().try_consume()?;
		self.hold();
		Some(self.consumer(state))
	}

	/// Create a consumer that counts as a reader only while it lives: unlike [`Self::consume`],
	/// it marks the group held only once [`Consumer::hold`] says it was handed out, so a cursor
	/// that parks and drops it first leaves the group owed to the cursors that admit it.
	pub(crate) fn peek(&self) -> Consumer {
		let state = self.state.consume();
		self.consumer(state)
	}

	/// Mark the group held by a reader that already counts, so its readers all leaving means
	/// nobody is owed the rest.
	pub(super) fn hold(&self) {
		self.state.read().held.store(true, Ordering::Relaxed);
	}

	/// Whether a reader ever held the group.
	pub(super) fn held(&self) -> bool {
		self.state.read().held.load(Ordering::Relaxed)
	}

	pub(super) fn consumer(&self, state: kio::Consumer<ChannelState>) -> Consumer {
		Consumer {
			info: self.info,
			delivery: Arc::new(Delivery {
				timescale: self.track.timescale,
				#[cfg(feature = "async")]
				ietf: self.track.ietf(),
				created: self.alive.created,
				stale_counted: AtomicBool::new(false),
				stale_under: std::sync::OnceLock::new(),
			}),
			cursor: Cursor {
				state,
				index: 0,
				end: None,
				prefetch: Prefetch::default(),
				raw: false,
				partial: false,
				stall: Stall::Waiting,
				compressed: self.track.compressed() && !self.alive.meta,
				budget: InflateBudget::default(),
				cache: self.cache.clone(),
				alive: self.alive.clone(),
				reading: self.alive.pace.join(0),
			},
			// Untagged: a tagged track attaches the egress meter via `with_meter`
			// when it hands the consumer to a subscriber/fetch.
			stats: stats::Meter::default(),
			expiry: None,
			expired: false,
			single: false,
			lapse: Lapse::Off,
			adopted: false,
			carry: None,
			idle: None,
			parked: false,
		}
	}

	/// Register for the group's first frame, which settles its [`Self::timestamp`], while
	/// none has been opened.
	pub(in crate::model) fn poll_started(&self, waiter: &kio::Waiter) -> Poll<()> {
		match self.state.poll(waiter, |state| {
			let started = self.is_started() || self.is_aborted();
			#[cfg(debug_assertions)]
			debug_assert_eq!(
				started,
				state.started(),
				"Alive::started/fall mirror diverged from GroupState::started()"
			);
			let _ = state;
			if started { Poll::Ready(()) } else { Poll::Pending }
		}) {
			Poll::Ready(_) => Poll::Ready(()),
			Poll::Pending => Poll::Pending,
		}
	}

	/// Poll until the group's outcome is final: `Ok` once finished, or the abort error.
	// Sessions observe a group while its sole writer belongs to a frame.
	pub(crate) fn poll_closed(&self, waiter: &kio::Waiter) -> Poll<Result<()>> {
		settle(self.state.poll_ref(waiter, |state| state.poll_outcome()))
	}

	/// Poll until the group places `time` (see [`Self::unplaced_from`]): a frame past the time
	/// puts its End past the time too, so it contains the time whatever it ends at. Fails with
	/// the abort when the group aborts first, which proves nothing of where it ends.
	pub(crate) fn poll_past(&self, waiter: &kio::Waiter, time: u64) -> Poll<Result<()>> {
		let placed = |state: &GroupState| match state.places(time) {
			true => Poll::Ready(Ok(())),
			false => state.poll_outcome(),
		};
		Poll::Ready(match ready!(self.state.poll_ref(waiter, |state| placed(state))) {
			Ok(outcome) => outcome,
			Err(closed) => match placed(&closed) {
				Poll::Ready(outcome) => outcome,
				Poll::Pending => Err(Error::Dropped),
			},
		})
	}

	/// The first time the group can't place now, `None` once it finished: it places a time
	/// it holds a timed frame past, which puts its End past the time too. An aborted copy
	/// proves nothing of where its group ends.
	pub(crate) fn unplaced_from(&self) -> Option<u64> {
		self.state.read().unplaced_from()
	}

	/// Poll until the group is aborted, including by eviction and after it finished; ready
	/// with the cause. Finishing alone does not end it.
	// Sessions and track scans watch for an abort that frees a group, finished or not.
	pub(crate) fn poll_aborted(&self, waiter: &kio::Waiter) -> Poll<Error> {
		self.state
			.poll_closed(waiter)
			.map(|()| self.state.read().abort_reason())
	}

	/// Stop an incoming stream on a group abort or a plain reader's lazy decode failure.
	/// Only the receiver aborts its delivery. Track scans still observe the committed outcome.
	#[cfg(feature = "async")]
	pub(crate) fn poll_receive_error(&self, waiter: &kio::Waiter) -> Poll<Error> {
		let aborted = self.poll_aborted(waiter);
		if aborted.is_pending()
			&& self.compressed()
			&& let Some(flate) = &self.state.read().flate
		{
			match &mut *flate.plain.receivers() {
				Ok(receivers) => receivers.register(waiter),
				Err(err) => return Poll::Ready(err.clone()),
			}
		}
		aborted
	}

	/// Watch reader demand without keeping the group alive.
	// Sessions observe a group while its sole writer belongs to a frame.
	pub(crate) fn demand(&self) -> Demand {
		Demand {
			key: self.info.start,
			state: self.state.passive(),
			prev: None,
		}
	}

	/// Wait until neither an active reader nor an unread return needs this group.
	pub(crate) fn poll_unwanted(&self, waiter: &kio::Waiter) -> Poll<()> {
		loop {
			if ready!(self.state.poll_wanted_changed(waiter, true)).is_err() {
				return Poll::Ready(());
			}
			// A cursor takes the reader before dropping its return. Check both under
			// the lock that admits the first reader, just as in `owed`.
			let state = self.state.read();
			if let Some(returned) = state.returned.get()
				&& returned.poll_wanted_changed(waiter, true).is_pending()
			{
				drop(state);
				return self.state.poll_closed(waiter);
			}
			if !self.state.wanted() {
				return Poll::Ready(());
			}
		}
	}

	/// Keep this copy owed until the cursor takes it again or passes it.
	pub(in crate::model) fn give_back(&self) -> kio::Consumer<()> {
		self.state
			.read()
			.returned
			.get_or_init(|| kio::Producer::new(()))
			.consume()
	}

	/// A flight pays for writes out of its own front once the pool fills. Limit speculative
	/// reads to what spare capacity and cold history can absorb. At zero, a caught-up rider can
	/// still take one frame, the newest frame that shedding already leaves on an open copy.
	pub(super) fn pace_window(&self, source: Feed, window: u64) -> u64 {
		// Admission must leave room for the full window when pressure eases.
		let pace = &self.alive.pace;
		if !pace.paces() {
			let report = self.cache.watch(&self.state.read().charge);
			pace.start(report);
		}
		pace.pace_at(window);
		self.flight_window(source, window)
	}

	pub(super) fn flight_window(&self, source: Feed, window: u64) -> u64 {
		match source {
			Feed::Flight => self.cache.flight_window(window),
			Feed::Live | Feed::History => window,
		}
	}

	/// [`Producer::poll_paced`].
	pub(super) fn poll_paced(&self, source: Feed, waiter: &kio::Waiter, partial: u64, window: u64) -> Poll<()> {
		let window = self.pace_window(source, window);
		let pace = &self.alive.pace;
		if !pace.ahead(partial, window) {
			return Poll::Ready(());
		}
		// Either wakes the writer: nobody left to read the rest, or the group closing.
		if self.poll_unowed(waiter).is_ready() || self.state.poll_closed(waiter).is_ready() {
			return Poll::Ready(());
		}
		match pace.paced(pace.park(waiter), partial, window) {
			true => Poll::Pending,
			false => Poll::Ready(()),
		}
	}

	/// [`Producer::room`].
	pub(super) fn room(&self, source: Feed, partial: u64, window: u64) -> Option<u64> {
		if self.state.is_closed() {
			return None;
		}
		self.alive
			.pace
			.room(partial, self.pace_window(source, window), || self.owed())
	}

	/// Whether a reader holds the group, gave it back unread, or may still take it first.
	pub(in crate::model) fn owed(&self) -> bool {
		let state = self.state.read();
		if state.returned.get().is_some_and(kio::Producer::wanted) || self.state.wanted() {
			return true;
		}
		let held = state.held.load(Ordering::Relaxed);
		drop(state);
		!held && self.cache.admits().admits(self.info.start)
	}

	/// Ready once the group's outcome is final, finished included, or no reader is owed the
	/// rest of it (see [`Self::poll_unowed`]): a cursor that admits it but has not picked it up
	/// yet counts as one.
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(crate) fn poll_released(&self, waiter: &kio::Waiter) -> Poll<()> {
		if self.poll_closed(waiter).is_ready() {
			return Poll::Ready(());
		}
		self.poll_unowed(waiter)
	}

	/// Wait for all readers and unread returns to leave. Before the first hand-out,
	/// wait for every cursor to pass the group too. Closing the group ends either wait.
	///
	/// A group not yet handed out is owed to the cursors that admit it, since a session ingests
	/// only groups some reader asked for, and the first to pick it up reads from the start:
	/// reading on before then would hold more than a window, or shed what that reader wants.
	/// One every cursor passes over, outside its ranges or past its cap, is owed to nobody.
	pub(super) fn poll_unowed(&self, waiter: &kio::Waiter) -> Poll<()> {
		loop {
			let held = self.held();
			ready!(self.poll_unwanted(waiter));
			if held {
				return Poll::Ready(());
			}
			// The track gone or closed leaves nobody to hand it to.
			let Some(track) = self.cache.track() else {
				return Poll::Ready(());
			};
			if track.poll_closed(waiter).is_ready() {
				return Poll::Ready(());
			}
			if self.cache.admits().poll_passed(self.info.start, waiter).is_ready() {
				return Poll::Ready(());
			}
			match self.state.poll_wanted_changed(waiter, false) {
				Poll::Ready(Ok(_)) => continue,
				Poll::Ready(Err(_)) => return Poll::Ready(()),
				// A reader that arrived and left before that registered shows only here.
				// One that arrived since is still counted, and its arrival wakes `waiter`.
				Poll::Pending => {
					if !self.held() {
						return Poll::Pending;
					}
				}
			}
		}
	}
}

/// Where a group ends, watched without reading it or keeping it wanted; see
/// [`Consumer::end_watch`].
#[cfg(feature = "async")]
pub(crate) struct EndWatch {
	pub(super) state: kio::ConsumerPassive<ChannelState>,
}

#[cfg(feature = "async")]
impl EndWatch {
	/// Where the group ends once its outcome is final: `None` unless it finished whole with
	/// an end (see [`Producer::finish_at`]).
	pub(crate) fn poll_end(&self, waiter: &kio::Waiter) -> Poll<Option<u64>> {
		let end = |state: &ChannelState| match state.outcome {
			Outcome::Finished(_, end) | Outcome::Released(_, end, _) => end,
			Outcome::Open | Outcome::Aborted(_) => None,
		};
		let polled = self.state.poll(waiter, |state| match state.outcome {
			Outcome::Open => Poll::Pending,
			_ => Poll::Ready(end(state)),
		});
		Poll::Ready(match ready!(polled) {
			Ok(end) => end,
			Err(closed) => end(&closed),
		})
	}
}

/// The outcome of a group's state polled from a handle: the channel closing short of one
/// (every writer gone without a finish or abort) reads as [`Error::Dropped`].
pub(super) fn settle(poll: Poll<std::result::Result<Result<()>, kio::Ref<'_, ChannelState>>>) -> Poll<Result<()>> {
	Poll::Ready(match ready!(poll) {
		Ok(outcome) => outcome,
		Err(closed) => match closed.poll_outcome() {
			Poll::Ready(outcome) => outcome,
			Poll::Pending => Err(Error::Dropped),
		},
	})
}

/// A cloneable, watch-only handle to a group's readers.
///
/// A paced flight watches it to stop once its riders leave.
/// A frame being read counts as a reader of its group, and a group a track subscription
/// or fetch handed out keeps that track wanted until a reader reads its end
/// ([`track::Demand`]).
/// Once every handle to a finished group is gone, demand waits end with
/// [`Error::Dropped`]; an aborted group's keep its abort reason. Each clone watches on
/// its own, so its first [`poll_wanted_changed`](Self::poll_wanted_changed) reports the
/// current value.
pub struct Demand {
	pub(super) key: u64,
	pub(super) state: kio::ProducerPassive<ChannelState>,
	// The value `poll_wanted_changed` last returned, or `None` before it returned any.
	pub(super) prev: Option<bool>,
}

impl Clone for Demand {
	fn clone(&self) -> Self {
		Self {
			key: self.key,
			state: self.state.clone(),
			prev: None,
		}
	}
}

impl Demand {
	/// The start of the group this handle watches.
	pub fn start(&self) -> u64 {
		self.key
	}

	/// Whether the group is open and has readers right now.
	pub fn wanted(&self) -> bool {
		!self.state.is_closed() && self.state.wanted()
	}

	/// [`wanted`](Self::wanted) once it differs from what this handle last returned:
	/// immediately on the first call, then on each change. Errors once the group is closed.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_wanted_changed(&mut self, waiter: &kio::Waiter) -> Poll<Result<bool>> {
		loop {
			if self.state.is_closed() {
				return Poll::Ready(Err(self.state.read().abort_reason()));
			}
			let wanted = self.state.wanted();
			if self.prev != Some(wanted) {
				self.prev = Some(wanted);
				return Poll::Ready(Ok(wanted));
			}
			// Closing fails the wait, which errors above.
			let _ = ready!(self.state.poll_wanted_changed(waiter, wanted));
		}
	}

	/// Resolves once the group's outcome is final: `Ok` once finished, or the abort error.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_closed(&self, waiter: &kio::Waiter) -> Poll<Result<()>> {
		settle(self.state.consume_passive().poll(waiter, |state| state.poll_outcome()))
	}
}

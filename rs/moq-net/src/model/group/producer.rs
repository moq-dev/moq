use super::*;

/// Writes frames to a group in order.
///
/// Each group is delivered independently over a QUIC stream.
/// Use [Self::write_frame] for simple single-buffer frames,
/// or [Self::create_frame] for multi-chunk streaming writes.
///
/// The writer cannot be cloned; move it to its next owner instead.
///
/// ```compile_fail
/// # fn cannot_clone(producer: moq_net::group::Producer) {
/// let _: moq_net::group::Producer = producer.clone();
/// # }
/// ```
#[must_use = "dropping an unfinished group aborts it, as `abort()` does"]
pub struct Producer {
	pub(super) handle: Handle,
	pub(super) stats: stats::Meter,
	/// The track's timeline at ingest, which a live group's frames sample.
	pub(super) timing: stats::Timing,
	/// Only the live feed contributes to the lag edge shared by the track's viewers.
	pub(super) source: Feed,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Feed {
	Live,
	History,
	Flight,
}

/// Where a group's writer waits for its fastest reader between frames, watched without the writer;
/// see [`Producer::poll_paced`].
#[cfg(feature = "async")]
pub(crate) struct Gate {
	pub(super) handle: Handle,
	pub(super) source: Feed,
	pub(super) window: u64,
}

#[cfg(feature = "async")]
impl Gate {
	/// Poll until the writer may go on to its next frame.
	pub(crate) fn poll(&self, waiter: &kio::Waiter) -> Poll<()> {
		self.handle.poll_paced(self.source, waiter, 0, self.window)
	}

	/// How many more bytes the writer may take, as [`Producer::room`].
	pub(crate) fn room(&self) -> Option<u64> {
		self.handle.room(self.source, 0, self.window)
	}
}

impl Drop for Producer {
	fn drop(&mut self) {
		// The same teardown as [`Self::abort`]: a no-op once finished or aborted.
		self.handle.abandon();
	}
}

/// A group made under its track's lock and not yet handed out. Dropped there, as an early
/// return drops it, it aborts without telling the track, which never saw it and whose lock is
/// held; [`Self::publish`] hands out its [`Producer`], whose drop tells the track.
pub(in crate::model) struct Fresh(Option<Producer>);

impl Fresh {
	pub(in crate::model) fn new(producer: Producer) -> Self {
		Self(Some(producer))
	}

	/// Publish a replay whose writer shares spare pool space with other flights.
	pub(in crate::model) fn flight(self) -> Producer {
		let mut writer = self.publish();
		writer.source = Feed::Flight;
		writer
	}

	/// Hand out the producer, once the track holds the group.
	pub(in crate::model) fn publish(mut self) -> Producer {
		self.0.take().expect("held until published")
	}
}

impl std::ops::Deref for Fresh {
	type Target = Producer;

	fn deref(&self) -> &Producer {
		self.0.as_ref().expect("held until published")
	}
}

impl std::ops::DerefMut for Fresh {
	fn deref_mut(&mut self) -> &mut Producer {
		self.0.as_mut().expect("held until published")
	}
}

impl Drop for Fresh {
	fn drop(&mut self) {
		// Aborted first, so the producer's own drop finds nothing left to tell the track.
		if let Some(group) = &self.0 {
			group.handle.abort_unfinished(Error::Stream(StreamError::Cancel));
		}
	}
}

impl std::ops::Deref for Producer {
	type Target = Info;

	fn deref(&self) -> &Self::Target {
		&self.handle.info
	}
}

impl Producer {
	#[cfg(feature = "async")]
	pub(crate) fn wire(&self) -> Option<Wire> {
		self.handle.wire()
	}

	#[cfg(feature = "async")]
	pub(crate) fn set_wire(&self, wire: Wire) -> Result<()> {
		self.handle.set_wire(wire)
	}

	#[cfg(feature = "async")]
	pub(crate) fn mark_gap(&self, id: u64, gap: Option<u64>) -> Result<()> {
		self.handle.mark_gap(id, gap)
	}

	#[cfg(all(test, feature = "async"))]
	pub(crate) fn set_end_object(&self, fields: super::super::object::Fields) -> Result<()> {
		self.handle.set_end_object(fields)
	}

	/// Create a group producer bound to its parent track's [`track::Info`] and cache
	/// account.
	///
	/// Crate-private: groups are only constructed via [`track::Producer`], which
	/// threads both down so properties like the timescale are inherited rather than
	/// passed in. Every frame added to this group is normalized to the track's
	/// timescale by [`Self::create_frame`].
	///
	/// Charges the group into `cache`, so its cached bytes count against the budget the
	/// track evicts toward under memory pressure.
	pub(in crate::model) fn new(info: Info, track: track::Info, cache: Arc<cache::Track>) -> Self {
		Self::create(info, track, cache, false)
	}

	/// [`Self::new`] for a metadata copy, which holds each frame's header alone, written with
	/// [`Self::write_header`]. It stores no compressed stream whatever its track declares,
	/// since it holds no payload to compress.
	pub(in crate::model) fn new_meta(info: Info, track: track::Info, cache: Arc<cache::Track>) -> Self {
		Self::create(info, track, cache, true)
	}

	fn create(info: Info, track: track::Info, cache: Arc<cache::Track>, meta: bool) -> Self {
		let charge = cache.charge();
		let access = charge.access();
		let flate = (track.compressed() && !meta)
			.then(|| Box::new(Flate::new(Arc::new(Plain::new(charge.extra())), charge.extra())));
		let refly = flate.is_none() && !meta && cache.reflyable();
		let pace = Arc::new(Pace::new(cache.report(&charge, refly)));
		let group_state = GroupState {
			content: None,
			log: log::Writer::default(),
			front: VecDeque::new(),
			warm: Warm::default(),
			relay: None,
			flate,
			meta,
			partial: None,
			offset: 0,
			next_index: 0,
			limit: None,
			range_end: None,
			cache: 0,
			written: 0,
			largest: 0,
			overflowed: false,
			#[cfg(test)]
			small_tail: None,
			charge,
			timeline: Timeline::Empty,
			origin: Origin::Unchecked,
			keyed: false,
			rule: track::Rule::Strict,
			outcome: Outcome::Open,
			handoff: Mutex::new(Weak::new()),
			wrote: false,
			unfit: None,
			adopted: None,
			pace: pace.clone(),
			held: AtomicBool::new(false),
			returned: OnceLock::new(),
			#[cfg(feature = "async")]
			timed_last: Mutex::new(None),
		};
		let state = kio::Producer::new(SendCell::new(group_state));
		let alive = Arc::new(Alive {
			fall: AtomicU8::new(Fall::Live as u8),
			checked: AtomicBool::new(false),
			started: AtomicBool::new(false),
			access,
			pace,
			created: super::super::clock::now(),
			meta,
			filled: OnceLock::new(),
		});
		Self {
			handle: Handle {
				info,
				state,
				track,
				cache,
				alive,
			},
			stats: stats::Meter::default(),
			timing: stats::Timing::default(),
			source: Feed::History,
		}
	}

	/// A copy the pool evicted before it was handed out: it holds nothing, so a reader boards a
	/// flight for the group from its first frame, as one whose copy was evicted under it does.
	/// The track never caches it, so nothing is recorded changed.
	pub(in crate::model) fn evicted(info: Info, track: track::Info, cache: Arc<cache::Track>) -> Handle {
		let group = Self::new(info, track, cache);
		if let Ok(mut state) = group.handle.state.write() {
			state.outcome = Outcome::Aborted(Abort::Evicted);
			group.handle.alive.fall.store(Fall::Released as u8, Ordering::Release);
			state.release(false);
			state.close();
		}
		group.handle.clone()
	}

	/// Refuse a timed frame 0 that is not at the group's key, for a group handed out empty to a
	/// writer that stamps frame 0 itself: every other path creates the group from frame 0.
	pub(in crate::model) fn keyed(self) -> Self {
		if let Ok(mut state) = modify(&self.handle.state) {
			state.keyed = true;
		}
		self
	}

	/// Check this group's span as one a session receives, before its first frame.
	///
	/// TEMPORARY MIGRATION, delete in 0.23; see [`track::Rule::Received`].
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn mark_received(&self) {
		if let Ok(mut state) = modify(&self.handle.state) {
			state.rule = track::Rule::Received;
		}
	}

	/// Attach an ingress payload meter, counting this as one group once its first frame is
	/// written. Called by a tagged [`track::Producer`] when it creates the group.
	pub(in crate::model) fn with_meter(mut self, meter: stats::Meter) -> Self {
		self.stats = meter.with_group();
		self
	}

	/// Bill nothing written to it, as a copy of a group its session already received.
	#[cfg(feature = "async")]
	pub(crate) fn unmetered(&mut self) {
		self.stats = stats::Meter::default();
	}

	/// Mark this copy, not yet published, as one a fill delivers; see [`Consumer::filled`].
	pub(in crate::model) fn mark_filled(&self, budget: Duration) {
		let _ = self.handle.alive.filled.set(budget);
	}

	/// Sample the track's ingress `timing` with this group's frames: only a live group
	/// does, since a fetched one arrives behind the track's clock by design.
	pub(in crate::model) fn live(&mut self, timing: stats::Timing) {
		self.source = Feed::Live;
		self.timing = timing;
	}

	/// A recovery shares the feed's cache but its frames are history.
	#[cfg(feature = "async")]
	pub(crate) fn historical(&mut self) {
		self.source = Feed::History;
		self.timing = stats::Timing::default();
	}

	/// The parent track's timescale, or `None` when it declared no timeline.
	pub fn timescale(&self) -> Option<Timescale> {
		self.handle.track.timescale
	}

	/// Whether the parent track compresses and this is no metadata copy, so a received frame
	/// arrives as a stored slice with its inflated size ([`frame::Header::inflated`]).
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn compressed(&self) -> bool {
		self.handle.compressed()
	}

	/// The track to check this group's start against, while frame 0 may still be unwritten.
	///
	/// The caller holds its lock until the frame is recorded, so whether the cache still holds
	/// the group is settled with its span (locks are ordered track, spans, then group). Only a
	/// group not yet checked pays for it, once.
	fn first_frame_track(&self) -> Option<kio::Producer<track::TrackState>> {
		if self.handle.alive.checked.load(Ordering::Relaxed) {
			return None;
		}
		self.handle.cache.track()
	}

	/// Start the group at frame `index` rather than 0, so the first frame written lands
	/// there.
	///
	/// A group can be short at its front or its back, never in the middle: this trims
	/// the front. Transport cuts at the back also retain their incomplete provenance.
	/// The frames below `index` are not a gap this handle will ever fill. They belong to
	/// whoever produced the head of the group, typically another route serving the same
	/// track (see [`crate::track::Subscriber`]), so a reader positioned below it fetches
	/// them from there: a front recovers them from a route, or the track's
	/// [`crate::track::Requests`] handlers serve them. With neither, the read is
	/// [`Error::Lagged`]; a failed fetch fails it with the fetch's error.
	///
	/// The counterpart of [`Consumer::with_range`], which positions a *reader* the same
	/// way. Where the group begins is part of its shape, so this must come before the
	/// first frame; afterwards it returns [`Error::Closed`]. A second call may raise the
	/// start but not lower it, since the frame log's first index never moves back.
	pub(crate) fn start_at(&mut self, index: u64) -> Result<()> {
		let index = usize::try_from(index).map_err(|_| Error::BoundsExceeded(crate::coding::BoundsExceeded))?;
		if index == usize::MAX {
			return Err(Error::BoundsExceeded(crate::coding::BoundsExceeded));
		}

		let mut state = modify(&self.handle.state)?;
		// Every write advances `next_index` past `offset`, so this is "nothing written
		// yet".
		if state.outcome.frames().is_some() || state.next_index != state.offset || index < state.offset {
			return Err(Error::Closed);
		}
		state.offset = index;
		state.next_index = index;
		state.evict_log(index);
		Ok(())
	}

	/// Apply transport bounds before this copy is published to the cache.
	pub(crate) fn bound(&mut self, frames: Bounds) -> Result<()> {
		self.start_at(frames.start)?;
		if let Some(end) = frames.end {
			let end = usize::try_from(end).map_err(|_| Error::BoundsExceeded(crate::coding::BoundsExceeded))?;
			let mut state = modify(&self.handle.state)?;
			if end < state.offset {
				return Err(Error::InvalidRange);
			}
			state.range_end = Some(end);
			state.limit = Some(state.limit.map_or(end, |limit| limit.min(end)));
		}
		Ok(())
	}

	/// Write a whole `frame`, its payload one contiguous buffer.
	///
	/// If you want to write multiple chunks, use [Self::create_frame] to get a frame producer.
	/// But an upfront size is required.
	///
	/// Its timestamp is converted into the parent track's timescale. On a scale-less track it
	/// is [`Timestamp::unscaled`] at this group's start; a frame that doesn't match its track
	/// is [`StreamError::TimestampMismatch`]. So is one below the previous frame's timestamp: a
	/// group's timestamps never decrease, so a stream with B-frames stamps decode time and
	/// carries presentation time in its payload. So is one at or past the start of a group above
	/// this one on its track, since a lower group's frames come before a higher group's. The
	/// frame's [`frame::Frame::created`] is replaced with when it enters this group, so a frame
	/// copied from another group is restamped.
	pub fn write_frame(&mut self, frame: frame::Frame) -> Result<()> {
		// A metadata copy holds no payload, so nothing writes one into it.
		if self.handle.alive.meta {
			return Err(Error::Stream(StreamError::NotSupported));
		}
		self.write_stored(frame.timestamp, Stored::Payload(frame.payload))
	}

	/// Write the next frame's timestamp and exact plain byte length into a metadata copy.
	/// A payload group refuses this with [`StreamError::NotSupported`].
	pub fn write_header(&mut self, header: frame::Info) -> Result<()> {
		if header.size > MAX_CACHE_BYTES {
			return Err(Error::Stream(StreamError::FrameTooLarge));
		}
		self.write_object_header(header.into())
	}

	/// Keep a received header's object fields for a relay to forward.
	pub(crate) fn write_object_header(&mut self, header: frame::Header) -> Result<()> {
		if !self.handle.alive.meta {
			return Err(Error::Stream(StreamError::NotSupported));
		}
		let stored = Stored::Header {
			size: header.info.size,
			fields: header.fields,
		};
		self.write_stored(header.info.timestamp, stored)
	}

	/// Write one whole frame as the group stores it: a payload, or a metadata copy's empty
	/// one with its declared size beside it.
	fn write_stored(&mut self, timestamp: Timestamp, stored: Stored) -> Result<()> {
		let (payload, declared, fields) = match stored {
			Stored::Payload(payload) => (payload, None, None),
			Stored::Header { size, fields } => (Bytes::new(), Some(size), fields),
		};
		let timestamp = self.handle.track.rescale_in(timestamp, self.handle.info.start)?;
		if declared.is_none() {
			self.stats.opened(&self.timing, self.handle.info.start, timestamp);
		}
		if payload.len() as u64 > MAX_CACHE_BYTES {
			return Err(Error::Stream(StreamError::FrameTooLarge));
		}

		let _hold = kio::hold();
		let producer = self.first_frame_track();
		let track = producer.as_ref().map(|producer| (producer, producer.read()));
		let mut spans = self.handle.cache.spans();
		let mut state = modify(&self.handle.state)?;
		if state.outcome.frames().is_some() {
			return Err(Error::Closed);
		}
		debug_assert!(state.partial.is_none(), "a frame is already open");
		let next_index = state
			.next_index
			.checked_add(1)
			.ok_or(Error::BoundsExceeded(crate::coding::BoundsExceeded))?;
		state.admit(next_index)?;
		let checked = state.check_frame(
			&mut spans,
			track.is_some(),
			self.handle.info.start,
			timestamp,
			timestamp,
		)?;
		debug_assert!(state.partial.is_none(), "a frame is already open");
		let inflated = declared.unwrap_or(payload.len() as u64);
		let payload = match &mut state.flate {
			Some(flate) => flate.deflate(&payload),
			None => payload,
		};
		let size = payload.len() as u64;
		let metadata_bytes = fields.as_ref().map_or(0, |fields| fields.heap());
		state.trim_frame(size.saturating_add(metadata_bytes), self.handle.state.wanted());
		let inflated = if state.sized() { inflated } else { 0 };
		let created = super::super::clock::now();
		let frame = Cached {
			timestamp,
			payload: payload.into(),
			created,
		};
		let object_id = fields.as_ref().map_or(state.next_index as u64, |fields| fields.id);
		let mut entry = Entry {
			fields,
			..Entry::plain(frame, inflated)
		};
		// Checked here too, so a group without shared content skips the call.
		if state.content.is_some()
			&& let Err(err) = state.canonicalize(state.next_index, &mut entry)
		{
			return Err(self.abort_conflict(state, (spans, track), err));
		}
		if declared.is_none() {
			self.stats.accepted(&self.timing, self.handle.info.start, timestamp);
		}
		if metadata_bytes > 0 {
			state.relay().bytes += metadata_bytes;
			state.charge.add(metadata_bytes);
		}
		let index = state.next_index as u64;
		let timed = self.handle.track.timescale.is_some();
		state.relayed(object_id, index, self.handle.info.start, timestamp, timed);
		let now = state.commit(entry);
		state.next_index = next_index;
		state.wrote = true;
		let bound = state.settle(checked.origin);
		self.handle.alive.checked.store(true, Ordering::Relaxed);
		let first = self.handle.mark_started();
		self.advance_largest(&state);
		drop(state);
		let reached = Reached::new(checked, bound.then_some(timestamp.value()), timestamp.value());
		self.handle.frame_started(track, spans, reached, first);

		// With the group lock released (lock order is track then group), settle
		// eviction debt if enough has been written since the track last paid.
		self.handle.cache.settle(now);
		// An untimed frame presents nothing, so it can expire no read.
		if let Some(timestamp) = timestamp.timed() {
			self.handle.cache.wakes().presented(timestamp);
		}

		// Ingress payload: one whole frame written. A header alone delivers no frame.
		if declared.is_none() {
			self.produced(timestamp, size);
			self.stats.frames(1);
			self.stats
				.completed(&self.timing, self.handle.info.start, timestamp, size, created);
		}
		Ok(())
	}

	/// Write complete frames in order under one group lock.
	///
	/// As in [`Self::write_frame`], timestamps are converted to the track scale and each
	/// stored frame gets a fresh [`created`](frame::Frame::created) instant.
	/// The whole slice is validated before publishing any frame. A conflict with another
	/// copy fails the group. An empty slice only checks that the group can be written.
	/// A batch larger than the cache can evict its own first frames.
	pub fn write_batch(&mut self, frames: &[frame::Frame]) -> Result<()> {
		self.write_many(frames, |frames| frames.iter().cloned(), Vec::new())
	}

	/// Write a whole batch of frames at once, draining `frames`.
	///
	/// One lock covers the batch, so an ingest with several frames in hand pays the
	/// group mutex and the track's eviction settle once rather than per frame. Build
	/// the batch with [`frame::Buffer::push`].
	///
	/// The batch is validated before anything is written, so a rejected frame leaves
	/// both the group and the buffer exactly as they were, ready to retry or redirect,
	/// unless it fails the group: held differently by another copy.
	#[cfg(any(test, feature = "_fuzz"))]
	pub(crate) fn write_frames<const N: usize>(&mut self, frames: &mut frame::Buffer<N>) -> Result<()> {
		self.write_many(frames, frame::Buffer::drain, arrayvec::ArrayVec::<Entry, N>::new())
	}

	// Borrow for validation, then take ownership for commit. A fixed buffer can move
	// its payloads and stage shared entries on the stack.
	fn write_many<B: AsRef<[frame::Frame]>, I: Iterator<Item = frame::Frame>>(
		&mut self,
		batch: B,
		take: impl FnOnce(B) -> I,
		mut prepared: impl Extend<Entry> + IntoIterator<Item = Entry>,
	) -> Result<()> {
		if self.handle.alive.meta {
			return Err(Error::Stream(StreamError::NotSupported));
		}
		let frames = batch.as_ref();
		let start = self.handle.info.start;
		let mut prev: Option<Timestamp> = None;
		for frame in frames {
			let timestamp = self.handle.track.rescale_in(frame.timestamp, start)?;
			self.stats.opened(&self.timing, start, timestamp);
			if prev.is_some_and(|prev| timestamp.value() < prev.value()) {
				return Err(Error::Stream(StreamError::TimestampMismatch));
			}
			prev = Some(timestamp);
			if frame.payload.len() as u64 > MAX_CACHE_BYTES {
				return Err(Error::Stream(StreamError::FrameTooLarge));
			}
		}

		let count = frames.len();
		let _hold = kio::hold();
		let producer = frames.first().and_then(|_| self.first_frame_track());
		let track = producer.as_ref().map(|producer| (producer, producer.read()));
		let mut spans = self.handle.cache.spans();
		let mut state = modify(&self.handle.state)?;
		if state.outcome.frames().is_some() {
			return Err(Error::Closed);
		}
		let Some(first) = frames.first() else {
			return Ok(());
		};
		debug_assert!(state.partial.is_none(), "a frame is already open");
		let next_index = state
			.next_index
			.checked_add(count)
			.ok_or(Error::BoundsExceeded(crate::coding::BoundsExceeded))?;
		state.admit(next_index)?;
		let last = prev.expect("nonempty batch validated above");
		let first_time = self.handle.track.rescale_in(first.timestamp, start)?;
		let checked = state.check_frame(&mut spans, track.is_some(), start, first_time, last)?;

		let wanted = self.handle.state.wanted();
		let mut stored = 0;
		let mut now = None;
		let mut commit = |state: &mut GroupState, entry: Entry| {
			let size = entry.frame.payload.len() as u64;
			let timestamp = entry.frame.timestamp;
			let created = entry.frame.created;
			self.stats.accepted(&self.timing, start, timestamp);
			let index = state.next_index as u64;
			state.relayed(index, index, start, timestamp, self.handle.track.timescale.is_some());
			// Make room first: a lone DEFLATE slice may exceed the plain frame cap.
			state.trim_frame(size, wanted);
			now = state.commit(entry);
			state.next_index += 1;
			stored += size;
			self.stats.completed(&self.timing, start, timestamp, size, created);
		};
		// Only shared content can still refuse a frame. Check every such entry before
		// publishing the first. Other groups store even compressed frames as they go.
		for (offset, frame) in take(batch).enumerate() {
			let timestamp = self
				.handle
				.track
				.rescale_in(frame.timestamp, start)
				.expect("timestamp scale checked above");
			let (payload, inflated) = match &mut state.flate {
				Some(flate) => (flate.deflate(&frame.payload), frame.payload.len() as u64),
				None => (frame.payload, 0),
			};
			let mut entry = Entry::plain(
				Cached {
					timestamp,
					payload: payload.into(),
					created: super::super::clock::now(),
				},
				inflated,
			);
			if state.content.is_none() {
				commit(&mut state, entry);
				continue;
			}
			if let Err(err) = state.canonicalize(state.next_index + offset, &mut entry) {
				return Err(self.abort_conflict(state, (spans, track), err));
			}
			prepared.extend([entry]);
		}
		for entry in prepared {
			commit(&mut state, entry);
		}
		debug_assert_eq!(state.next_index, next_index);
		state.wrote = true;
		let bound = state.settle(checked.origin);
		self.handle.alive.checked.store(true, Ordering::Relaxed);
		let first = self.handle.mark_started();
		self.advance_largest(&state);
		let start = match state.timeline {
			Timeline::Timed { start, .. } => start.value(),
			Timeline::Empty | Timeline::Untimed => self.handle.info.start,
		};
		drop(state);
		let reached = Reached::new(checked, bound.then_some(start), last.value());
		self.handle.frame_started(track, spans, reached, first);
		self.handle.cache.settle(now);
		if let Some(latest) = prev.and_then(Timestamp::timed) {
			self.handle.cache.wakes().presented(latest);
		}
		self.stats.frames(count as u64);
		if self.source == Feed::Live {
			self.handle
				.cache
				.produced
				.record(self.handle.info.start, first_time, last, stored);
		}
		self.stats.bytes(stored);
		Ok(())
	}

	/// Create a frame with an upfront size and presentation timestamp, streamed in
	/// chunks. The returned [`frame::Producer`] takes this writer, so only one frame is
	/// open at a time; its [`finish`](frame::Producer::finish) hands the writer back.
	/// Use [`Self::write_frame`] for a frame already in one buffer.
	///
	/// The `timestamp` is converted into the parent track's timescale, so the scale you
	/// build it with doesn't have to match the track. A frame the group cannot take
	/// aborts the group with the error: [`StreamError::FrameTooLarge`] if the declared size
	/// exceeds 32 MiB, what a copy holds (refused before allocating),
	/// [`StreamError::TimestampMismatch`] if the timestamp can't be converted, falls below the
	/// previous frame's, or reaches the start of a group above this one, or [`Error::Closed`]
	/// once the group finished.
	///
	/// The declared size is allocated up front while the frames in flight through the
	/// origin handle fit its budget, and grows with the bytes written past that, so a
	/// peer's declaration cannot commit memory it never sends.
	pub fn create_frame(self, frame: frame::Info) -> Result<frame::Producer> {
		self.create_object(frame.into())
	}

	/// [`Self::create_frame`] with the moq-transport object fields a relay forwards.
	pub(crate) fn create_object(mut self, frame: frame::Header) -> Result<frame::Producer> {
		let scratch = self.handle.track.compressed() && frame.inflated.is_none();
		// A metadata copy holds no payload, so nothing streams one into it.
		let opened = match self.handle.alive.meta {
			true => Err(Error::Stream(StreamError::NotSupported)),
			false => self.open_frame(frame),
		};
		let (info, buf, admission) = match opened {
			Ok(opened) => opened,
			Err(err) => {
				let _ = self.handle.abort(err.clone());
				return Err(err);
			}
		};
		Ok(frame::Producer::new(self, buf, info, admission, scratch))
	}

	/// More bytes of a frame whose first chunk already recorded its timestamp.
	pub(in crate::model) fn chunk(&self, bytes: u64) {
		self.stats.bytes(bytes);
		if self.source == Feed::Live && self.timescale().is_some() {
			self.handle.cache.produced.chunk(bytes);
		}
	}

	/// Stored payload, in the track's scale. A batch commits in timestamp order.
	pub(in crate::model) fn produced(&self, timestamp: Timestamp, bytes: u64) {
		self.stats.bytes(bytes);
		if self.source == Feed::Live {
			self.handle
				.cache
				.produced
				.record(self.handle.info.start, timestamp, timestamp, bytes);
		}
	}

	/// Open `buf` as the in-flight frame, returning its header in the track's timescale.
	///
	/// Its bytes are charged to the cache as they are written, not here: the declared
	/// size is only a promise until they arrive.
	fn open_frame(&mut self, header: frame::Header) -> Result<(frame::Info, FrameBuf, Option<frame::Admission>)> {
		let frame = header.info;
		let timestamp = self.handle.track.rescale_in(frame.timestamp, self.handle.info.start)?;
		self.stats.opened(&self.timing, self.handle.info.start, timestamp);
		check_size(frame.size, header.inflated)?;
		// Only a compressed group takes a stored slice, and every frame a local producer
		// streams into one is plain until it commits.
		if header.inflated.is_some() && !self.handle.track.compressed() {
			return Err(Error::ProtocolViolation);
		}
		let scratch = self.handle.track.compressed() && header.inflated.is_none();

		let _hold = kio::hold();
		let producer = self.first_frame_track();
		let track = producer.as_ref().map(|producer| (producer, producer.read()));
		let mut spans = self.handle.cache.spans();
		let mut state = modify(&self.handle.state)?;
		if state.outcome.frames().is_some() {
			return Err(Error::Closed);
		}
		debug_assert!(state.partial.is_none(), "a frame is already open");
		let next_index = state
			.next_index
			.checked_add(1)
			.ok_or(Error::BoundsExceeded(crate::coding::BoundsExceeded))?;
		state.admit(next_index)?;
		let checked = state.check_frame(
			&mut spans,
			track.is_some(),
			self.handle.info.start,
			timestamp,
			timestamp,
		)?;
		// Only one frame is ever in flight, so the declared size is the most the cache
		// can grow by before the next check.
		let metadata_bytes = header.fields.as_ref().map_or(0, |fields| fields.heap());
		state.trim_frame(frame.size.saturating_add(metadata_bytes), self.handle.state.wanted());
		let (buf, admission) = match state.content.as_ref().filter(|_| !scratch) {
			Some(content) => {
				let key = Content::key(state.next_index, header.fields.as_deref(), state.wire().is_some());
				let row = content.row(
					Spec {
						key,
						size: frame.size,
						inflated: header.inflated,
					},
					Input::Stream(None),
					&state.charge,
					None,
				)?;
				let buf = row.fork();
				buf.bill_view(state.charge.extra());
				let admission = buf.admit(self.handle.cache.frames());
				(buf, admission)
			}
			None => FrameBuf::admitted(frame.size as usize, self.handle.cache.frames()),
		};
		self.stats.accepted(&self.timing, self.handle.info.start, timestamp);
		let now = state.charge.record_write();
		state.partial = Some(Partial {
			timestamp,
			fields: header.fields,
			buf: buf.clone(),
			charged: 0,
			inflated: header.inflated,
			scratch,
		});
		if metadata_bytes > 0 {
			state.relay().bytes += metadata_bytes;
			state.charge.add(metadata_bytes);
		}
		let object_id = state
			.partial
			.as_ref()
			.and_then(|partial| partial.fields.as_ref())
			.map_or(state.next_index as u64, |fields| fields.id);
		let timed = self.handle.track.timescale.is_some();
		state.relayed(
			object_id,
			(next_index - 1) as u64,
			self.handle.info.start,
			timestamp,
			timed,
		);
		state.next_index = next_index;
		state.wrote = true;
		// Opening the frame is enough: the header carries the timestamp, so the group's
		// place in time is known before a single payload byte streams in.
		state.stamp(timestamp);
		let bound = state.settle(checked.origin);
		self.handle.alive.checked.store(true, Ordering::Relaxed);
		let first = self.handle.mark_started();
		drop(state);
		let reached = Reached::new(checked, bound.then_some(timestamp.value()), timestamp.value());
		self.handle.frame_started(track, spans, reached, first);

		// With the group lock released (lock order is track then group), settle
		// eviction debt if enough has been written since the track last paid.
		self.handle.cache.settle(now);
		// An untimed frame presents nothing, so it can expire no read.
		if let Some(timestamp) = timestamp.timed() {
			self.handle.cache.wakes().presented(timestamp);
		}

		// Ingress payload: one frame opened; its bytes are counted per chunk as the
		// producer writes them.
		self.stats.frames(1);

		Ok((
			frame::Info {
				size: frame.size,
				timestamp,
			},
			buf,
			admission,
		))
	}

	/// Wake consumers parked on the group channel (called after a partial write).
	pub(in crate::model) fn frame_notify(&self) {
		// The chunk that was just written is charged, and is a write access: restart the
		// retention clock so a straggler group streaming a large frame isn't expired
		// mid-write. `charge_partial` takes `&mut`, which marks the guard modified: kio
		// only notifies on a mutably-accessed guard's release, and that notify is what
		// delivers the chunk to parked readers.
		let now = self
			.handle
			.state
			.write()
			.ok()
			.and_then(|mut state| state.charge_partial());
		// A long streamed frame also counts as track activity for the independent
		// expiry time gate.
		self.handle.cache.settle(now);
	}

	/// Commit the in-flight frame as a completed frame (called by [`frame::Producer::finish`]).
	pub(in crate::model) fn frame_commit(&mut self, frame: Cached) -> Result<()> {
		let mut state = modify(&self.handle.state)?;
		// Completing the frame charges whatever it wrote since the last notify, and is a
		// write access like any chunk, and the only one the payload is guaranteed to get:
		// the wire ingest defers its chunk notifications to the poll boundary, so a tail
		// that arrives and completes in one turn never reaches [`Self::frame_notify`].
		// Without this, a group whose payload streamed in across an idle gap would expire
		// the instant it finished.
		let mut now = state.charge_partial();
		let partial = state.partial.take();
		let mut frame = frame;
		let mut inflated = 0;
		let scratch = partial.as_ref().is_some_and(|partial| partial.scratch);
		if scratch {
			let flate = state.flate.as_mut().expect("scratch only opens on a compressed group");
			inflated = frame.payload.len() as u64;
			frame.payload = flate.deflate(&frame.payload.contiguous(0)).into();
			let size = frame.payload.len() as u64;
			// Admitted at its declared plain size, which the slice rarely passes.
			state.trim(size, self.handle.state.wanted());
			state.cache += size;
			state.written += size;
			let charged = if state.content.is_none() { size } else { 0 };
			now = state.charge.add(charged);
		} else if let Some(size) = partial.as_ref().and_then(|partial| partial.inflated) {
			// Declared when it opened.
			inflated = size;
		}
		// Stamped once readable, so a slow DEFLATE above counts against its lateness.
		frame.created = super::super::clock::now();
		let arrived = (frame.timestamp, frame.payload.len() as u64, frame.created);
		let owner = partial
			.as_ref()
			.filter(|partial| !partial.scratch && state.content.is_some())
			.map(|partial| partial.buf.shared());
		let owned = owner.is_some();
		let fields = partial.and_then(|partial| partial.fields);
		let mut entry = Entry {
			owner: kio::Mutex::new(owner),
			frame,
			fields,
			inflated,
			end: 0,
		};
		if !owned
			&& state.content.is_some()
			&& let Err(err) = state.canonicalize(state.next_index - 1, &mut entry)
		{
			return Err(self.abort_conflict(state, (), err));
		}
		// The slot was reserved and charged by `charge_partial` above.
		state.push(entry);
		debug_assert_eq!(
			state.committed(),
			state.next_index,
			"the in-flight frame was the last opened"
		);
		self.advance_largest(&state);
		drop(state);

		// With the group lock released (lock order is track then group), settle
		// eviction debt and age idle content out, reusing the tick above.
		self.handle.cache.settle(now);
		let (timestamp, bytes, created) = arrived;
		// Empty frames have no first chunk to publish their timestamp.
		if scratch || bytes == 0 {
			self.produced(timestamp, bytes);
		}
		self.stats
			.completed(&self.timing, self.handle.info.start, timestamp, bytes, created);
		Ok(())
	}

	/// Raise the track's largest to the last committed frame.
	fn advance_largest(&self, state: &GroupState) {
		self.handle.cache.advance_largest(track::Position {
			group: self.handle.info.start,
			frame: (state.committed() - 1) as u64,
		});
	}

	/// Give up the group because an in-flight frame couldn't complete (called by
	/// [`frame::Producer::abort`] / its drop), as [`Self::abort`] does.
	pub(in crate::model) fn frame_abort(&mut self) {
		self.handle.abandon();
	}

	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(in crate::model) fn frame_abort_received(&mut self, err: Error) {
		let _ = self.handle.abort_received(err);
	}

	/// End the group whole at `end`, the exclusive end of its presentation in its track's
	/// timescale, returning the [`Finished`] group: no more frames can be written, but it can
	/// still be read or aborted.
	///
	/// Once superseded, the group ages in media time from `end` (see
	/// [`crate::track::Info::max_age`]). Its span, from its start to `end`, holds no other group's
	/// start, so no successor may start before `end`. An `end` below the group's start, below
	/// any of its frames' timestamps, or past the start of a group above it on its track is
	/// [`StreamError::TimestampMismatch`], which aborts the group; one equal to either of the
	/// first two is a group that presents no further. Fails with the abort error if the group
	/// was already aborted, and with [`Error::InvalidRange`] on a copy bounded to the group's
	/// first frames once it holds them all, since it can't say where the rest ends.
	///
	/// Pass the end as soon as it is known: `start + 1` on an untimed track, or the next group's start
	/// when timestamps follow a fixed cadence. Otherwise hold the group until the next append and pass
	/// that group's start, so no gap is left to report skipped. Closing an earlier group at its
	/// [`latest`](Self::latest) timestamp makes later time seeks pass it by.
	///
	/// For the final group, pass the exclusive presentation end as `u64` ticks in the track's
	/// timescale, or the next key on an untimed track. If the duration is unknown, the last
	/// timestamp is accepted but a seek at that time can skip the group.
	/// ```
	/// # let broadcast = moq_net::broadcast::Info::new().produce();
	/// # let track = broadcast.create_track("data", None).unwrap();
	/// # let group = track.append_group(moq_net::frame::Frame::new(moq_net::Timestamp::unscaled(0), "hi"))?;
	/// let end = group.latest().map_or(group.start + 1, |t| t.value());
	/// group.finish_at(end)?;
	/// # Ok::<(), moq_net::Error>(())
	/// ```
	pub fn finish_at(self, end: u64) -> Result<Finished> {
		if self.handle.reached_bound() {
			return Err(Error::InvalidRange);
		}
		self.finish_whole(end)
	}

	/// [`Self::finish_at`] for a copy that may be bounded, as its source said the group ends here:
	/// it holds every frame after all, so it answers for the whole group.
	pub(crate) fn finish_whole(self, end: u64) -> Result<Finished> {
		// Held from the check through the end, so no group starts inside the span meanwhile.
		let _hold = kio::hold();
		let cache = self.handle.cache.clone();
		let producer = self.first_frame_track();
		let track = producer.as_ref().map(|producer| producer.read());
		let spans = cache.spans();
		let cached = track.is_some_and(|track| track.caches(&self.handle));
		let bind = match self.handle.check_end_under(&spans, end) {
			Ok(origin) => cached && origin == Origin::Bound,
			Err(err) => {
				// An abort may reach the track, which no spans guard may wait on.
				drop(spans);
				let _ = self.handle.abort(err.clone());
				return Err(err);
			}
		};
		let changed = (self.handle.cache.clone(), self.start);
		let result = self.end(Some((end, spans, bind)));
		if result.is_ok() {
			changed.0.record_change(changed.1);
		}
		result
	}

	/// End the group without saying where it ends, returning the [`Finished`] group: every
	/// frame written still reaches its readers, but they can't tell the group is whole, since
	/// only [`Self::finish_at`] declares the end a media reader checks against.
	/// What a producer that doesn't know its group's end calls, and how a relay ends a
	/// group that expired or arrived partial. Fails with the abort error if the group was
	/// already aborted.
	#[deprecated(
		note = "use finish_at with the end: start + 1 if untimed, else the next group's start, or latest() for the last group"
	)]
	pub fn finish(self) -> Result<Finished> {
		self.end(None)
	}

	/// End the group at `end`, raising its span to it under the `spans` guard that checked it.
	fn end(self, declared: Option<(u64, MutexGuard<'_, track::Spans>, bool)>) -> Result<Finished> {
		let end = declared.as_ref().map(|(end, ..)| *end);
		let mut state = modify(&self.handle.state)?;
		debug_assert!(state.partial.is_none(), "a frame is already open");
		let fin = state.next_index;
		if end.is_some() {
			state.range_end = None;
		}
		state.outcome = Outcome::Finished(fin, end);
		// No frame follows to compress.
		let original_fin = state.range_end.is_none().then_some(fin);
		// Finished short of its transport bound, a bounded copy reached the group's own end too.
		let whole = state.range_end.is_none_or(|bound| fin < bound);
		state.pace.flush_window();
		state.charge.finish(whole);
		if let Some(content) = &state.content {
			content.siblings.update(&state.charge);
		}
		if let Some(flate) = &mut state.flate {
			flate.finish(original_fin);
		}
		self.handle.mark_started();
		drop(state);
		if let Some((end, mut spans, bind)) = declared {
			if bind {
				spans.bind(self.start, self.start);
			}
			spans.finish(self.start, end);
		}
		// A group counts as content once its first frame opens or it ends. Re-checking a
		// previously opened group lets an answered feed go live when it finishes whole.
		self.handle.reveal_started();
		// A finished group can no longer raise the track's largest, which may end its stream.
		// A copy a transport bound cut short finished only its own range.
		if original_fin.is_some() {
			self.handle.cache.finish_largest(self.start);
		}
		Ok(Finished {
			handle: self.handle.clone(),
		})
	}

	/// Give up this copy of the group for now: its readers end with [`StreamError::Cancel`],
	/// and the track stops caching it at once as if it were evicted, though an end declared
	/// above it settles clean only once the group is created again whole, skipped, or dropped.
	/// Dropping the writer unfinished does the same. A reader still owed it asks the track's
	/// [`track::Requests`] for it again, or reads it as not found once no handler is left to
	/// serve it. Use [`Self::skip`] for a group that will never exist.
	#[deprecated(note = "drop the writer instead, which does the same")]
	pub fn abort(self) {
		self.handle.abandon();
	}

	/// Give up the group for good: it will never be produced. Its readers end with
	/// [`StreamError::Skip`], its cached frames are freed, and the track records its start
	/// skipped, as [`track::Requests::skip_groups`] does: creating it again is refused with
	/// [`Error::Skipped`], and a relay serving the track forwards the skip. Admission is bounded:
	/// a fresh skip is protected through the publisher's original finite [`crate::track::Info::max_age`],
	/// then up to 1,024 retired skip runs are retained. Once both indexes forget it, an old group
	/// may be admitted again, so keep a sufficiently long history handler authoritative for
	/// retired read verdicts and preserve skipped keys across replay. A no-op once the copy already
	/// ended, such as by eviction, as in JS.
	pub fn skip(self) {
		if self.handle.is_ended() {
			return;
		}
		// The track first, so whoever the abort wakes finds the start skipped.
		if let Some(track) = self.handle.cache.track() {
			track::TrackState::skip_group(&track, self.start);
		}
		self.handle.abort_unfinished(Error::Stream(StreamError::Skip));
	}

	/// Fail the group with a frame that another copy of it holds differently, and tell the
	/// track once `track`, any track lock frame 0's check reads it under, is released. A
	/// compressed group already took the frame into its history, which no reader gets.
	fn abort_conflict<T>(&self, state: kio::Mut<'_, ChannelState>, track: T, err: Error) -> Error {
		self.handle.commit_abort(state, err.clone());
		drop(track);
		self.handle.abandoned();
		err
	}

	/// Resolves once a reader holds the group and the next frame, described by `frame`, fits
	/// within 2 MiB past the end of the last frame its fastest reader took, so a local writer
	/// buffers little that nobody has read.
	///
	/// Ready once the group is closed, so the next write surfaces why. A reader that took
	/// every committed frame is waiting on the writer, so it never holds the writer back, even
	/// for a frame larger than the window, and one whose next frame was shed has fallen off
	/// the group and is not waited on. Writing without waiting never fails: the group sheds
	/// its front instead.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_ready(&self, waiter: &kio::Waiter, frame: &frame::Info) -> Poll<()> {
		ready!(self.poll_paced(waiter, frame.size, super::super::pace::LOCAL));
		// A closed group reports `Closed`, which is ready too.
		self.handle.state.poll_wanted_changed(waiter, false).map(|_| ())
	}

	/// Poll until the writer may take more from upstream, `partial` bytes into a frame
	/// it has not committed: until it is at most `window` bytes past the end of the last
	/// frame its fastest reader took. Ingest passes its stream's receive credit (see
	/// [`super::super::pace::window`]); a local writer passes [`super::super::pace::LOCAL`].
	///
	/// Ready at once while no reader is owed the group (see [`Handle::poll_unowed`]), so a
	/// group nobody watches keeps writing and sheds its front, and once it is closed, so the
	/// next write surfaces why.
	/// A reader that took every committed frame is waiting on the writer, so a frame
	/// larger than the window never stalls it, and one whose next frame was shed has
	/// fallen off the group and is not waited on.
	///
	/// A session's ingest waits on this; a local writer waits on [`Self::poll_ready`].
	pub(crate) fn poll_paced(&self, waiter: &kio::Waiter, partial: u64, window: u64) -> Poll<()> {
		self.handle.poll_paced(self.source, waiter, partial, window)
	}

	/// Whether a frame costing `size` fits the live tail beside every byte the fastest reader has
	/// yet to take, so a paced writer may still admit it without shedding any of those. Never for
	/// a flight once the pool has no room for it.
	#[cfg(feature = "async")]
	pub(crate) fn fits(&self, size: u64) -> bool {
		let tail = self.handle.flight_window(self.source, admit(0));
		!self.handle.alive.pace.ahead(size, tail)
	}

	/// The pace gate at the frame boundary after what is written now, which outlives this writer
	/// moving on to its next frame.
	#[cfg(feature = "async")]
	pub(crate) fn gate(&self, window: u64) -> Gate {
		Gate {
			handle: self.handle.clone(),
			source: self.source,
			window,
		}
	}

	/// How many more bytes the writer, `partial` bytes into a frame it has not committed, may
	/// take before [`Self::poll_paced`] holds it at `window`, or `None` once nothing would;
	/// see [`super::super::pace::Pace::room`].
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(crate) fn room(&self, partial: u64, window: u64) -> Option<u64> {
		self.handle.room(self.source, partial, window)
	}

	/// The non-writing observer used by the cache and built-in sessions.
	// Sessions need an abortable observer while public callers use Demand.
	pub(crate) fn handle(&self) -> Handle {
		self.handle.clone()
	}

	/// One past the index of the last frame written (completed or in-flight), which is
	/// also the index the next frame will get.
	///
	/// Counts any frames the group started past, so it's the group's
	/// logical length rather than the number of frames this handle holds.
	pub fn frame_count(&self) -> usize {
		self.handle.frame_count()
	}

	/// The highest timestamp written so far, already rescaled to the track's timescale,
	/// or `None` before a timed frame or on an untimed track.
	///
	/// A group's timestamps never decrease, so a timed frame below it is refused.
	pub fn latest(&self) -> Option<Timestamp> {
		match self.handle.state.read().timeline {
			Timeline::Timed { latest, .. } => Some(latest),
			_ => None,
		}
	}

	/// Create a new consumer for the group.
	pub fn consume(&self) -> Consumer {
		self.handle.consume()
	}

	/// Resolves once the group's outcome is final: `Ok` once finished, or the abort error,
	/// including eviction.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_closed(&self, waiter: &kio::Waiter) -> Poll<Result<()>> {
		self.handle.poll_closed(waiter)
	}

	/// Watch reader demand without keeping the group alive, such as for a paced flight to see
	/// its riders leave. [`track::FillGroups::poll_unwanted`] resolves as soon as readers take the group.
	pub fn demand(&self) -> Demand {
		self.handle.demand()
	}
}

/// A group whose writer [finished](Producer::finish) it: every frame is written, and it can
/// still be read or aborted, but not written to.
///
/// Dropping it leaves the group finished.
///
/// ```compile_fail,E0599
/// # fn cannot_write(group: moq_net::group::Finished) {
/// group.write_frame(moq_net::frame::Frame::new(moq_net::Timestamp::ZERO, b"late".as_slice())).unwrap();
/// # }
/// ```
pub struct Finished {
	pub(super) handle: Handle,
}

impl std::ops::Deref for Finished {
	type Target = Info;

	fn deref(&self) -> &Self::Target {
		&self.handle.info
	}
}

impl Finished {
	#[cfg(test)]
	pub(crate) fn handle(&self) -> Handle {
		self.handle.clone()
	}

	/// The number of frames the group holds, counting any it started past.
	pub fn frame_count(&self) -> usize {
		self.handle.frame_count()
	}

	/// Create a new consumer for the group.
	pub fn consume(&self) -> Consumer {
		self.handle.consume()
	}
}

#[cfg(test)]
impl Producer {
	/// This group's key read as milliseconds: a first frame there starts the group where its
	/// key says, so test groups start in key order on a millisecond track.
	pub(crate) fn key_time(&self) -> Timestamp {
		Timestamp::from_millis(self.start).expect("a test key fits a timestamp")
	}

	/// Write a frame at [`key_time`](Self::key_time), which the group must take.
	#[track_caller]
	pub(crate) fn put(&mut self, payload: impl crate::IntoBytes) {
		self.write_frame(crate::frame::Frame::new(self.key_time(), payload))
			.unwrap();
	}

	/// Write a frame at `millis`, which the group must take.
	#[track_caller]
	pub(crate) fn put_at(&mut self, millis: u64, payload: impl crate::IntoBytes) {
		self.write_frame(crate::frame::Frame::new(
			Timestamp::from_millis(millis).unwrap(),
			payload,
		))
		.unwrap();
	}

	/// Write a frame at the group's key on a scale-less track, which the group must take.
	#[track_caller]
	pub(crate) fn put_unscaled(&mut self, payload: impl crate::IntoBytes) {
		self.write_frame(crate::frame::Frame::new(Timestamp::unscaled(self.start), payload))
			.unwrap();
	}
}

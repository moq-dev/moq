use super::*;

/// The copy of its group `reader` continues on from frame `index` once the copy it reads
/// failed: one holding the group from there, once no re-offer of it is still held (see [`Hold`]). A
/// group's name fixes its content, so any such copy continues it.
pub(in super::super) fn successor(
	track: &kio::Producer<TrackState>,
	reader: &group::Consumer,
	index: usize,
	waiter: &kio::Waiter,
) -> Poll<Option<group::Consumer>> {
	let key = reader.start;
	// A copy cut short at the back still continues a reader capped no later than the cut.
	let frames = reader.unread(index);
	let found = track.poll_ref(waiter, |state| {
		// A hold on the copy read, or on any copy of the group that failed, promises a copy
		// that takes the group over, which continues this reader too. One on a copy still
		// arriving waits on that copy, which the reader takes instead.
		if state.data.copies.holds.get(&key).is_some_and(|held| {
			held.iter()
				.any(|(copy, _)| copy.is_read_by(reader) || copy.is_aborted())
		}) {
			return Poll::Pending;
		}
		// Every copy, since one that fails or cannot serve the frame may sit before one that can.
		Poll::Ready(
			state
				.data
				.lookup
				.get(&key)
				.into_iter()
				.flat_map(Slot::copies)
				.filter(|copy| copy.covers(frames) && !copy.is_read_by(reader))
				.filter_map(group::Handle::try_consume)
				.find(|copy| copy.continues(reader, index)),
		)
	});
	Poll::Ready(match found {
		Poll::Ready(Ok(copy)) => copy,
		Poll::Ready(Err(_closed)) => None,
		Poll::Pending => return Poll::Pending,
	})
}

/// Where a reader at a frame its copy shed goes: see [`board`].
pub(in super::super) enum Board {
	/// Ride this copy, a flight or a cached copy, which holds the frame.
	Ride(group::Consumer, bool),
	/// Wait for a flight the track's handlers were asked for.
	Wait(Boarding),
}

/// Board `reader`'s group at its frame, which the copy it read shed: ride a copy that
/// admits it, else ask the track's [`Requests`] handlers for a flight from that frame,
/// with the reader's priority.
/// `None` when no handler can serve one.
///
/// A compressed group's flight starts at frame 0, since a later frame builds on the ones
/// before it, and its riders skip to their frame.
pub(in super::super) fn board(track: &kio::Producer<TrackState>, reader: &group::Consumer) -> Option<Board> {
	let state = track.read();
	let compress = state.info.as_ref()?.compressed();
	if let Some((copy, flight)) = state.ride(reader, false)
		&& let Some(copy) = copy.try_consume()
	{
		return Some(Board::Ride(copy, flight));
	}
	drop(state);
	let frame = if compress { 0 } else { reader.copy_index() };
	// A group reader drains frames a flight starts it on before its own, so it may share one
	// starting a little earlier.
	board_at(track, reader.start, frame, reader.asking(), fill::NEAR).map(Board::Wait)
}

/// Ask `track`'s [`Requests`] handlers for a flight of group `key` from `frame`, sharing a
/// pending one that starts at most `near` frames before it.
pub(super) fn board_at(
	track: &kio::Producer<TrackState>,
	key: u64,
	frame: u64,
	asking: Asking,
	near: u64,
) -> Option<Boarding> {
	let fills = track.read().data.fills.clone();
	// One group either way, so it never turns a wider fill it joins newest first.
	let asking = fill::Asking {
		order: Order::Ascending,
		..asking
	};
	// The flight may start a few frames before `frame`, which the reader then skips.
	let (join, frame) = fills.lock().fly(&fills, key, frame, asking, near)?;
	Some(Boarding {
		join: Box::new(join),
		key,
		frame,
	})
}

/// Continues a frame handed out still arriving once the pool evicts its copy: a flight of
/// its group from that frame, which holds the same bytes under the same name.
pub(in super::super) struct Refly {
	pub(super) cache: Arc<cache::Track>,
	pub(super) key: u64,
	pub(super) frame: u64,
	pub(super) asking: Asking,
	pub(super) state: ReflyState,
}

pub(super) enum ReflyState {
	Idle,
	Boarding(Boarding),
	Aboard(group::Consumer),
}

impl Clone for Refly {
	/// A clone of the frame asks its own flight.
	fn clone(&self) -> Self {
		Self::new(self.cache.clone(), self.key, self.frame, self.asking)
	}
}

impl Refly {
	pub(in super::super) fn new(cache: Arc<cache::Track>, key: u64, frame: u64, asking: Asking) -> Self {
		Self {
			cache,
			key,
			frame,
			asking,
			state: ReflyState::Idle,
		}
	}

	/// The frame's index in its group.
	pub(in super::super) fn frame(&self) -> u64 {
		self.frame
	}

	/// Poll for the frame on a flight, or `Error::Stream(StreamError::Evicted)` when nothing serves one: the
	/// track is gone, has no handlers, or stores frames compressed, whose flights start at
	/// the group's first frame. Each call after an answer asks a new flight.
	pub(in super::super) fn poll_frame(&mut self, waiter: &kio::Waiter) -> Poll<Result<crate::frame::Consumer>> {
		loop {
			match &mut self.state {
				ReflyState::Idle => {
					let Some(track) = self.cache.track() else {
						return Poll::Ready(Err(Error::Stream(StreamError::Evicted)));
					};
					if track.read().info.as_ref().is_none_or(|info| info.compressed()) {
						return Poll::Ready(Err(Error::Stream(StreamError::Evicted)));
					}
					// Only a flight from this frame: skipping frames takes none of them, so on one
					// starting earlier the writer could stall on them once no other rider reads.
					let Some(boarding) = board_at(&track, self.key, self.frame, self.asking, 0) else {
						return Poll::Ready(Err(Error::Stream(StreamError::Evicted)));
					};
					self.state = ReflyState::Boarding(boarding);
				}
				ReflyState::Boarding(boarding) => {
					let res = ready!(boarding.poll(waiter));
					self.state = ReflyState::Idle;
					let mut group = res.map_err(flight_failed)?;
					group.skip_to(self.frame);
					self.state = ReflyState::Aboard(group);
				}
				ReflyState::Aboard(group) => {
					let res = ready!(group.poll_next_frame(waiter));
					self.state = ReflyState::Idle;
					return Poll::Ready(res?.ok_or(Error::WrongSize));
				}
			}
		}
	}
}

/// Whether `track`'s [`Requests`] handlers can serve a flight, which [`board`] asks of them.
pub(in super::super) fn flies(track: &kio::Producer<TrackState>) -> bool {
	track.read().data.fills.read().has_handlers()
}

/// The copy `reader`, riding a flight, hands over to: one further along that admits it,
/// and whether that is a flight. See [`TrackState::ride`].
pub(in super::super) fn hand_over(
	track: &kio::Producer<TrackState>,
	reader: &group::Consumer,
) -> Option<(group::Consumer, bool)> {
	let (copy, flight) = track.read().ride(reader, true)?;
	Some((copy.try_consume()?, flight))
}

/// A reader waiting on the flight it asked for.
pub(in super::super) struct Boarding {
	// Boxed: a reader holds one only while boarding.
	pub(super) join: Box<fill::Join>,
	pub(super) key: u64,
	pub(super) frame: u64,
}

impl Boarding {
	/// The frame the flight starts at.
	pub(in super::super) fn frame(&self) -> u64 {
		self.frame
	}

	/// Poll for a reader of the flight, or why none came: the handlers refused it, or went
	/// away without answering.
	pub(in super::super) fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Result<group::Consumer>> {
		let frames = group::Bounds {
			start: self.frame,
			end: None,
		};
		let key = self.key;
		let answer = self.join.outcome().poll(waiter, |outcome| match outcome.refused(key) {
			Some(err) => Poll::Ready(Err(err.clone())),
			None if outcome.is_accepted(key) => {
				Poll::Ready(outcome.partial(key, frames).ok_or(Error::Stream(StreamError::Cancel)))
			}
			None => Poll::Pending,
		});
		match ready!(answer.map(|answer| answer.map_err(drop))) {
			Ok(Ok(copy)) => Poll::Ready(copy.try_consume().ok_or(Error::Stream(StreamError::Cancel))),
			Ok(Err(err)) => Poll::Ready(Err(err)),
			Err(_closed) => Poll::Ready(Err(Error::Stream(StreamError::NotFound))),
		}
	}
}

/// Why a reader's frames are gone once the flight it boarded for them failed: the group is
/// stale when its handler judged it too old, else the cache's eviction stands.
pub(in super::super) fn flight_failed(err: Error) -> Error {
	match is_stale(&err) {
		true => Error::Stream(StreamError::Old),
		false => Error::Stream(StreamError::Evicted),
	}
}

/// Whether `err` judged a group too old, as a local verdict or one read off the wire.
pub(super) fn is_stale(err: &Error) -> bool {
	StreamError::from(err) == StreamError::Old
}

/// Demand wakes taken out of the track state, fired once its guard is gone.
#[must_use = "fire the wakes once the guard is released"]
pub(in super::super) struct Deferred(pub(super) Vec<kio::WaiterList>);

impl Deferred {
	pub(in super::super) fn wake(self) {
		for mut wakes in self.0 {
			wakes.wake();
		}
	}
}

/// Record `err` and close the track, the shared tail of every abort, returning the open
/// groups to abort once the guard is gone.
pub(super) fn commit_abort(state: kio::Mut<'_, TrackState>, err: Error, retry: Option<Duration>) -> OpenGroups {
	commit(state, err, retry, false)
}

/// [`commit_abort`], but no read ends cleanly, even one within a declared end that settled or
/// below where the track stopped: a group there may have been on its way again.
pub(super) fn commit_cut(state: kio::Mut<'_, TrackState>, err: Error) -> OpenGroups {
	commit(state, err, None, true)
}

fn commit(mut state: kio::Mut<'_, TrackState>, err: Error, retry: Option<Duration>, cut: bool) -> OpenGroups {
	// Decided before the open groups go: the groups below the end are the evidence. A gap
	// past the grace was lost before the abort rather than cut off by it.
	let now = state.cache.pool().now_wall();
	state.fold_arrivals(now);
	state.latch_settled();
	// Keep what finished for consumers still draining: they get it, then the abort (or
	// the clean end, when the end settled). Clearing here would abort finished groups a
	// slower reader has not pulled yet. The pool's idle expiry bounds how long they stay.
	let released = state.outcome.is_released();
	let edge = match cut {
		true => 0,
		false => state.settled_edge(),
	};
	// Snapshot the unresolved groups before teardown removes the open ones.
	if !cut
		&& let Some(from) = state.drained_from()
		&& let Some(end) = state.outcome.end_mut()
	{
		end.tail = TailState::DrainedFrom(from);
	}
	let (resume, open) = state.tear_down(err.clone());
	let mut end = match std::mem::take(&mut state.outcome) {
		Outcome::Ending(end) | Outcome::Sealed(end) => Some(end),
		_ => None,
	};
	if cut && let Some(end) = &mut end {
		*end.settled.get_mut() = false;
	}
	state.outcome = Outcome::Aborted {
		refusal: Refusal::Failed { err, retry },
		end,
		resume,
		edge,
	};
	if !released {
		state.close_cache();
	}
	state.close();
	open
}

/// The unfinished groups a teardown took out of the track, aborted once the track lock
/// is released.
#[must_use = "abort the open groups after releasing the track lock"]
pub(super) struct OpenGroups {
	pub(super) groups: Vec<group::Handle>,
	pub(super) err: Error,
}

impl OpenGroups {
	/// End each group with the teardown's error: its readers end and its writer fails.
	pub(super) fn abort(self) {
		for group in self.groups {
			let _ = group.abort(self.err.clone());
		}
	}
}

/// What an ordered read does with a group it held behind a gap; see [`Subscriber::held`].
pub(crate) enum Held {
	/// The ranges cover it: hand it out.
	Keep,
	/// A range not yet placed may come to hold it: keep it, and hand out nothing past it until
	/// that range places.
	Placing,
	/// Nothing in range from it on: hold it for the ranges to widen again.
	Wait,
	/// The ranges moved past it: pass it.
	Pass,
	/// The ranges can't be served, so every read fails with this until they change.
	Refused(Error),
}

/// Why a front's copy failed a read: a refusal the reader recovers from once its ranges change,
/// or the track's end, which the copy is done with.
#[derive(Debug)]
pub(in super::super) enum Failure {
	/// The ranges can't be served until they change.
	Refused(Error),
	/// The track failed.
	Ended(Error),
}

impl From<Failure> for Error {
	fn from(failure: Failure) -> Self {
		match failure {
			Failure::Refused(err) | Failure::Ended(err) => err,
		}
	}
}

/// A reader's local group bounds: the floor, and the exclusive cap (`None` for none).
#[derive(Clone, Copy, Debug, Default)]
pub(in super::super) struct Bounds {
	pub start: u64,
	pub end: Option<u64>,
}

impl Bounds {
	/// Whether group `key` is within these bounds.
	pub fn contains(&self, key: u64) -> bool {
		key >= self.start && super::super::subscription::before_end(key, self.end)
	}
}

/// Poll `cache` for a largest location within `bounds` newer than `seen`, recording it there.
///
/// The largest is what the source reported and what its feed delivered since, never what
/// the cache happens to hold, so `live` holds the stream until the track's feed is live: an
/// idle copy's largest is only what an ended feed left. Past the cap or below the floor it
/// reports nothing. `ended` polls the track for [`TrackState::largest_settled`], or its
/// channel closing without ending the cache (a dropped request), either of which ends the
/// stream.
pub(super) fn poll_largest(
	cache: &cache::Track,
	seen: &mut Option<Position>,
	bounds: Bounds,
	waiter: &kio::Waiter,
	live: impl FnOnce(&kio::Waiter) -> Poll<()>,
	ended: impl FnOnce(&kio::Waiter) -> Poll<()>,
) -> Poll<Option<Position>> {
	ready!(live(waiter));
	if let Poll::Ready(next) = cache.poll_largest(seen, bounds, waiter) {
		return Poll::Ready(next);
	}
	ready!(ended(waiter));
	Poll::Ready(cache.take_largest(seen, bounds))
}

/// The lowest key of `runs`, which ascend, that no hole `hole_end` reports covers.
pub(in super::super) fn first_open(
	runs: impl Iterator<Item = ops::RangeInclusive<u64>>,
	hole_end: impl Fn(u64) -> Option<u64>,
) -> Option<u64> {
	let mut floor = 0;
	for run in runs {
		let mut key = (*run.start()).max(floor);
		while key <= *run.end() {
			match hole_end(key) {
				Some(end) => key = end,
				None => return Some(key),
			}
		}
		floor = key;
	}
	None
}

/// Ready once the track's feed is live, or nothing more can move its largest. A declared
/// end that is not reached yet does not count: an idle copy's largest is still only what
/// its ended feed left.
pub(super) fn largest_live(state: &TrackState, waiter: &kio::Waiter) -> Poll<()> {
	match state.data.upstream.feed.is_live() || state.outcome.is_final() || state.largest_settled() {
		true => Poll::Ready(()),
		false => {
			state.watch_tail(waiter);
			Poll::Pending
		}
	}
}

/// Ready once the track's largest can no longer advance; see [`TrackState::largest_settled`] and
/// [`TrackState::poll_tail_unasked`].
pub(super) fn largest_ended(state: &TrackState, waiter: &kio::Waiter) -> Poll<()> {
	match state.largest_settled() {
		true => state.poll_tail_unasked(waiter),
		false => {
			state.watch_tail(waiter);
			Poll::Pending
		}
	}
}

/// How [`Writer::create_group_inner`] treats a start another group already holds.
#[derive(Clone, Copy)]
pub(super) enum Admit {
	/// Replace it: the producer says nothing else writes the start.
	Replace,
	/// Leave it and create nothing: the first writer wins.
	Claim,
	/// A received copy from this frame: refused once the holder settled, else held on it.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	/// `fill` is the budget of the fill it answers, `None` for the live feed's.
	Received { start: u64, fill: Option<Duration> },
}

/// Where a received copy of a group goes.
pub(crate) enum Received {
	/// A new group, for the copy to fill.
	Group(group::Producer),
	/// Another copy of the key that is still arriving: whether this one is needed
	/// depends on how that one settles.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	Held(Hold),
}

/// A received copy waiting on another copy of its key still arriving. While it waits,
/// a reader of that copy that fails waits for this one to take the group instead of failing.
pub(crate) struct Hold {
	pub(super) arriving: group::Handle,
	pub(super) track: kio::Weak<TrackState>,
	pub(super) key: u64,
}

#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
impl Hold {
	/// The copy still arriving.
	pub(crate) fn arriving(&self) -> &group::Handle {
		&self.arriving
	}
}

impl Drop for Hold {
	fn drop(&mut self) {
		let Some(track) = self.track.upgrade() else {
			return;
		};
		let Ok(mut state) = track.write() else {
			return;
		};
		if let btree_map::Entry::Occupied(mut holds) = state.data.copies.holds.entry(self.key) {
			let held = holds.get_mut();
			if let Some(at) = held.iter().position(|(held, _)| held.is_copy(&self.arriving)) {
				held[at].1 -= 1;
				if held[at].1 == 0 {
					held.swap_remove(at);
				}
			}
			if holds.get().is_empty() {
				holds.remove();
				// No copy took the group, so one given up for now is lost now.
				state.reclaim_abandoned(self.key);
			}
		}
	}
}

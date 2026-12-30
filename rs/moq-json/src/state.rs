use std::task::Poll;

use moq_net::frame::Frame;

use crate::Result;
use crate::refresh::Refresh;

/// Lock a producer's shared publishing state, recovering if a panic poisoned it.
///
/// Every producer serializes the caller's value before it changes any state, so a panic under the
/// lock (a `Serialize` impl, or an unwinding [`snapshot::Guard`](crate::snapshot::Guard) edit,
/// which is discarded) leaves the state as the last call that returned left it, except a stream,
/// whose lost record ends the log first. Poisoning would only turn the next call into a panic.
pub(crate) fn lock<T>(inner: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
	inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The open half of a producer lifecycle, holding the live track and any open group state.
pub(crate) trait OpenTrack {
	fn track(&self) -> &moq_net::track::Producer;
	/// Abort any open group, end any refresh waiters, and build the [`Released`] fallback before
	/// the caller drops `self` and its track handle.
	fn abort(&mut self) -> Released;
}

/// Lifecycle of a producer's track: open and publishing, finished cleanly, or aborted.
///
/// Another handle may end the track first, so the track alone can't say what this producer did:
/// its later calls report its own outcome. Keeping the track handle inside each variant makes
/// split states (such as open with a released track, finished with an open group, or aborted while
/// still retaining the producer handle) unrepresentable.
pub(crate) enum Lifecycle<T> {
	Open(T),
	/// Finished cleanly: the track producer is still retained so `Finished<T>` keeps the track
	/// discoverable until the last handle drops, while open-group and refresh state is gone.
	Finished(moq_net::track::Producer),
	/// Aborted with the first cause: the track producer has been released so waiting readers end,
	/// while `subscribe` and `demand` still answer through [`Released`].
	Aborted {
		err: crate::Error,
		released: Released,
	},
}

impl<T: OpenTrack> Lifecycle<T> {
	pub(crate) fn open(track: T) -> Self {
		Self::Open(track)
	}

	/// The active open track, or this producer's terminal error once ended.
	pub(crate) fn active(&self) -> Result<&T> {
		match self {
			Self::Open(open) => Ok(open),
			Self::Finished(_) => Err(moq_net::Error::Closed.into()),
			Self::Aborted { err, .. } => Err(err.clone()),
		}
	}

	/// The active open track mutably, or this producer's terminal error once ended.
	pub(crate) fn active_mut(&mut self) -> Result<&mut T> {
		match self {
			Self::Open(open) => Ok(open),
			Self::Finished(_) => Err(moq_net::Error::Closed.into()),
			Self::Aborted { err, .. } => Err(err.clone()),
		}
	}

	/// Transition to `Finished`, retaining a clone of the track producer while dropping `Open`.
	pub(crate) fn mark_finished(&mut self) {
		if let Self::Open(open) = self {
			let track = open.track().clone();
			*self = Self::Finished(track);
		}
	}

	/// The track, once finished cleanly.
	pub(crate) fn finished(&self) -> Option<moq_net::track::Producer> {
		match self {
			Self::Finished(track) => Some(track.clone()),
			Self::Open(_) | Self::Aborted { .. } => None,
		}
	}

	/// Stop publishing with `err`, releasing the track and giving up any open group.
	///
	/// The first abort cause wins. Call under a [`kio::hold`] opened before the producer's lock,
	/// which delivers the wakes once unlocked.
	pub(crate) fn abort(&mut self, err: crate::Error) {
		if let Self::Open(open) = self {
			let released = open.abort();
			*self = Self::Aborted { err, released };
		}
	}

	/// Subscribe to the track. Once aborted and released, the subscriber reads the same track,
	/// which ends as the released track's readers did unless the caller still holds a clone of its
	/// producer.
	pub(crate) fn subscribe(&self) -> moq_net::track::Subscriber {
		match self {
			Self::Open(open) => open.track().subscribe(None),
			Self::Finished(track) => track.subscribe(None),
			Self::Aborted { released, .. } => released.subscribe(),
		}
	}

	/// A watch-only handle to the track's demand, which reports the closure once released.
	pub(crate) fn demand(&self) -> moq_net::track::Demand {
		match self {
			Self::Open(open) => open.track().demand(),
			Self::Finished(track) => track.demand(),
			Self::Aborted { released, .. } => released.demand.clone(),
		}
	}
}

/// What a released track still answers: a passive reader of it, and its demand.
///
/// The reader neither keeps the track open nor counts as demand, so releasing still ends the
/// track once no other clone of its producer lives, while a caller's own clone keeps serving later
/// subscribers.
pub(crate) struct Released {
	track: moq_net::track::Consumer,
	info: moq_net::track::Info,
	demand: moq_net::track::Demand,
}

impl Released {
	/// Build a passive fallback from `track` before dropping the producer handle.
	pub(crate) fn from_track(track: &moq_net::track::Producer) -> Self {
		Self {
			track: track.consume(),
			info: track.info().clone(),
			demand: track.demand(),
		}
	}

	fn subscribe(&self) -> moq_net::track::Subscriber {
		// An in-process track's info is known, so its subscription resolves at once, even
		// once the track has ended. One sealed cleanly ended unread when this handle failed,
		// so it would pass the failure off as a complete track.
		let waiter = kio::Waiter::noop();
		if let Poll::Ready(Ok(mut subscriber)) = self.track.subscribe(None).poll_ok(&waiter)
			&& !matches!(subscriber.poll_finished(&waiter), Poll::Ready(Ok(_)))
		{
			return subscriber;
		}
		// A track still staged, or ended before it was, has no info to resolve with, and
		// one sealed reports no failure. Nothing will serve it from this handle, so a
		// stand-in under the same identity, dropped unfinished, ends the subscriber as
		// dropping a read track does.
		let broadcast = self.track.broadcast().clone().produce();
		let track = broadcast
			.create_track(self.track.name(), self.info.clone())
			.expect("a new broadcast holds no track");
		track.subscribe(None)
	}
}

/// Open publishing state shared by the group-rolling producers ([`window`](crate::window) and
/// [`snapshot`](crate::snapshot)): the live track, its current open group, and refresh tracking.
pub(crate) struct Rolling {
	track: moq_net::track::Producer,

	/// The group a non-keyframe frame (op or delta) would be appended to, open only while
	/// `keep_open` is true and a keyframe has opened one. Whatever clears it resets the encoder
	/// too, or the encoder's next non-keyframe frame would have no group to land in.
	pub(crate) group: Option<moq_net::group::Producer>,

	/// The start of the newest group written, which a refresh has to pass.
	largest: Option<u64>,

	/// Watches for a joiner wanting a group past the largest written.
	refresh: Refresh,

	/// The newest edit timestamp, which a timed refresh must pass. A group's timestamps never
	/// decrease, so a later write may not go below it, nor a new group start before it.
	/// `None` before the first write.
	at: Option<moq_net::Timestamp>,

	/// Whether a keyframe leaves its group open for subsequent non-keyframe frames. With this off
	/// every frame is a standalone group, closed the moment it is written.
	keep_open: bool,
}

impl Rolling {
	pub(crate) fn new(track: moq_net::track::Producer, keep_open: bool) -> Self {
		let refresh = Refresh::new(&track);
		Self {
			track,
			group: None,
			largest: None,
			refresh,
			at: None,
			keep_open,
		}
	}

	/// Refuse further edits once the track can't take another group.
	pub(crate) fn ensure_open(&self) -> Result<()> {
		// The same test `append_group` applies: a boundary declared ahead of the live edge still
		// admits the groups below it. The largest counts every group, even an empty one, so the
		// next group is the one after it.
		let next = self
			.track
			.largest()
			.map_or(0, |largest| largest.group.saturating_add(1));
		if self.track.is_closed()
			|| self
				.track
				.finished()
				.is_some_and(|end| moq_net::track::Position::group(next) >= end)
		{
			return Err(moq_net::Error::Closed.into());
		}
		Ok(())
	}

	/// `timestamp` at the track's timescale, or [`moq_net::Error::Timestamp`] when it
	/// is unscaled on a timed track, scaled on a scale-less one, or beyond what the scale can hold.
	///
	/// Checked before encoding: found by `write_frame` instead, the mismatch would come after a
	/// keyframe published its group, leaving an empty newest group behind, and the dropped frame
	/// would reset the encoder, rolling a group for nothing.
	pub(crate) fn rescale(&self, timestamp: moq_net::Timestamp) -> Result<moq_net::Timestamp> {
		Ok(self.track.info().rescale(timestamp)?)
	}

	/// Write one encoded frame at a timestamp already [rescaled](Self::rescale) to the track,
	/// rolling a group when `keyframe` is true.
	pub(crate) fn write(&mut self, timestamp: moq_net::Timestamp, keyframe: bool, payload: bytes::Bytes) -> Result<()> {
		// Check before touching a group. `write_keyframe` closes the previous group and publishes a
		// new one before any later frame is written, so discovering the limit inside `write_frame`
		// would leave an empty newest group behind.
		if payload.len() as u64 > crate::MAX_GROUP_BYTES {
			return Err(moq_net::Error::Stream(moq_net::StreamError::FrameTooLarge).into());
		}

		match keyframe {
			true => self.write_keyframe(timestamp, payload),
			false => self.write_delta(timestamp, payload),
		}
	}

	/// Write a keyframe as the first frame of a new group starting at `timestamp`, then close the
	/// previous group.
	///
	/// A start at or before the newest group's is [`moq_net::Error::Timestamp`], and
	/// a frame too large [`moq_net::StreamError::FrameTooLarge`]: both are refused before the
	/// previous group closes, leaving no group behind.
	pub(crate) fn write_keyframe(&mut self, timestamp: moq_net::Timestamp, payload: bytes::Bytes) -> Result<()> {
		let group = self.track.append_group(Frame::new(timestamp, payload))?;
		self.largest = Some(group.start);

		// The previous group is complete; no more frames will be appended to it. One that can't
		// close (already aborted) fails the write, taking the group just published with it rather
		// than leaving it to drop as `Dropped`.
		if let Some(previous) = self.group.take()
			&& let Err(err) = previous.finish_at(group.start)
		{
			return Err(err.into());
		}

		if self.keep_open {
			self.group = Some(group);
		} else if timestamp.scale().is_none() {
			// A scale-less group presents only at its key, so its end is known.
			crate::finish_last(group)?;
		} else {
			#[expect(
				deprecated,
				reason = "a snapshot closes when written, since a reader takes its group whole and nothing says when the next comes"
			)]
			group.finish()?;
		}

		Ok(())
	}

	/// Append a non-keyframe frame to the group the last keyframe opened.
	fn write_delta(&mut self, timestamp: moq_net::Timestamp, payload: bytes::Bytes) -> Result<()> {
		let group = self
			.group
			.as_mut()
			.expect("the encoder only emits a delta after a keyframe opened a group");
		group.write_frame(Frame::new(crate::frame_time(group, timestamp), payload))?;
		Ok(())
	}

	/// Record a written timestamp, waking any refresh waiting for time to advance past the newest
	/// group's start.
	pub(crate) fn note_timestamp(&mut self, timestamp: moq_net::Timestamp) {
		if self.at.is_none_or(|newest| timestamp > newest) {
			self.at = Some(timestamp);
			self.refresh.advanced();
		}
	}

	/// Wait until consumers want a fresh group and a timestamp past the newest group's start is
	/// available to restate at.
	pub(crate) fn poll_refresh(&mut self, waiter: &kio::Waiter) -> Poll<Result<moq_net::Timestamp>> {
		self.ensure_open()?;
		std::task::ready!(self.refresh.poll(self.largest, waiter))?;

		// Two groups never share a start, so a refresh at the newest group's own start waits for a
		// later write. Checked before encoding, since a keyframe dropped unwritten resets the
		// encoder.
		let Some(at) = self.at else {
			return self.refresh.park(waiter);
		};
		if !crate::starts_past(&self.track, at) {
			return self.refresh.park(waiter);
		}
		// A timed edit already occupies this tick in the old group. Scale-less edits
		// carry the old group's key, leaving the caller's new key free.
		let Some(scale) = at.scale() else {
			return Poll::Ready(Ok(at));
		};
		let Some(next) = at
			.value()
			.checked_add(1)
			.and_then(|value| moq_net::Timestamp::new(value, scale).ok())
		else {
			return self.refresh.park(waiter);
		};
		Poll::Ready(Ok(next))
	}

	/// Finish any open group and the underlying track.
	fn finish_inner(&mut self) -> Result<()> {
		if let Some(group) = self.group.take() {
			crate::finish_last(group)?;
		}
		// Another handle may have declared the end already, which stands. This shared state
		// keeps its own clone, whose appends the end refuses.
		if self.track.finished().is_none() {
			drop(self.track.clone().finish()?);
		}
		self.refresh.ended();
		Ok(())
	}
}

impl OpenTrack for Rolling {
	fn track(&self) -> &moq_net::track::Producer {
		&self.track
	}

	fn abort(&mut self) -> Released {
		self.group = None;
		self.refresh.ended();
		Released::from_track(&self.track)
	}
}

impl Lifecycle<Rolling> {
	/// Finish an open rolling producer, transitioning to `Finished` on success or `Aborted` (and
	/// releasing the track) on failure. Idempotent once already `Finished`.
	pub(crate) fn finish_rolling(&mut self, reset_encoder: impl FnOnce()) -> Result<()> {
		match self {
			Self::Open(_) => {}
			Self::Finished(_) => return Ok(()),
			Self::Aborted { err, .. } => return Err(err.clone()),
		}
		// The open group goes with the track, so the encoder must not keep appending deltas/ops to
		// it.
		reset_encoder();
		let Self::Open(open) = self else {
			unreachable!();
		};
		if let Err(err) = open.finish_inner() {
			// Half-finished, the track could still take groups, so it is released unfinished
			// instead and every later call reports the cause.
			self.abort(err.clone());
			return Err(err);
		}
		self.mark_finished();
		Ok(())
	}
}

/// A waiter whose wake checks whether `lock` is free, as a reader polled inline by its wake
/// and calling back into a producer clone would need it to be.
///
/// It tries the lock rather than taking it, so a wake under the lock fails the test instead of
/// deadlocking it.
#[cfg(test)]
pub(crate) fn reentrant<T: Send + 'static>(
	lock: std::sync::Arc<std::sync::Mutex<T>>,
) -> (kio::Waiter, std::sync::Arc<Reentry<T>>) {
	let reentry = std::sync::Arc::new(Reentry {
		lock,
		woken: Default::default(),
		blocked: Default::default(),
	});
	(kio::Waiter::new(reentry.clone().into()), reentry)
}

#[cfg(test)]
pub(crate) struct Reentry<T> {
	lock: std::sync::Arc<std::sync::Mutex<T>>,
	woken: std::sync::atomic::AtomicBool,
	blocked: std::sync::atomic::AtomicBool,
}

#[cfg(test)]
impl<T> Reentry<T> {
	/// Whether a wake arrived, and every one found the lock free.
	pub fn reentered(&self) -> bool {
		use std::sync::atomic::Ordering::SeqCst;
		self.woken.load(SeqCst) && !self.blocked.load(SeqCst)
	}
}

#[cfg(test)]
impl<T: Send> std::task::Wake for Reentry<T> {
	fn wake(self: std::sync::Arc<Self>) {
		self.wake_by_ref();
	}

	fn wake_by_ref(self: &std::sync::Arc<Self>) {
		use std::sync::atomic::Ordering::SeqCst;
		self.woken.store(true, SeqCst);
		if self.lock.try_lock().is_err() {
			self.blocked.store(true, SeqCst);
		}
	}
}

/// The limit an encoder refuses at is the one moq-net's group cache holds, so nothing it accepts is
/// refused on write.
#[cfg(test)]
#[test]
fn the_group_limit_is_what_a_track_accepts() {
	let limit = crate::MAX_GROUP_BYTES as usize;
	let payload = bytes::Bytes::from(vec![0; limit + 1]);
	for (len, fits) in [(limit, true), (limit + 1, false)] {
		let track = moq_net::broadcast::Info::new()
			.produce()
			.create_track("test", moq_net::track::Info::default())
			.unwrap();
		let frame = moq_net::frame::Frame::new(moq_net::Timestamp::unscaled(0), payload.slice(..len));
		assert_eq!(track.append_group(frame).is_ok(), fits, "{len} bytes");
	}
}

use super::*;

/// Consume a group, frame-by-frame.
///
/// A read's error belongs to this group alone, whatever it says: the track reads on, so a
/// reader moves to the next group rather than matching the error. Only the track's own reads
/// report that the track ended.
pub struct Consumer {
	pub(super) cursor: Cursor,

	// Immutable stream state.
	pub(super) info: Info,

	// Cold metadata shares the allocation that deduplicates expiry across clones.
	pub(super) delivery: Arc<Delivery>,

	// Egress payload meter, set by a tagged track via [`Self::with_meter`]. Empty
	// (no-op) for an untagged group. Also owns unread content discarded by expiry.
	pub(super) stats: stats::Meter,

	// Subscriber-specific drift policy. A group can become stale after the track
	// hands it out, while its reader is waiting for the first or next frame.
	pub(super) expiry: Option<Arc<dyn Expiry>>,
	pub(super) expired: bool,
	// Buffer no frame past the one a whole read returns, once a peek asked what it costs.
	pub(super) single: bool,
	// Whether the budget giving up on the read under way waits for it to try another copy
	// first; see [`Lapse`].
	pub(super) lapse: Lapse,
	// A replacement copy was adopted and has not yet returned a frame that matches. Its
	// ordinals match this group's only while its Object IDs do.
	pub(super) adopted: bool,
	// Carries the read across route changes and onto flights. Boxed: it is the rare case.
	pub(super) carry: Option<SendBox<Carry>>,
	// The frame read that last parked, answered again without the read path until something
	// it parked on fires, once a read parks twice in a row; see [`Self::poll_read_as`].
	pub(super) idle: Option<Box<Idle<()>>>,
	// The last frame read parked with no gate set up yet.
	pub(super) parked: bool,
}

/// Whether the budget giving up on a read waits for the read to try another copy first: only a
/// read in [`Consumer::poll_resumed`] can take one in the same poll, so every other wait, such as
/// a publisher's or the wire's, keeps the budget's verdict.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum Lapse {
	#[default]
	Off,
	Armed,
	/// The budget gave up on a read stalled on an ended track's serving copy, or past a close
	/// that still stands.
	Lapsed,
}

/// What a read in [`Consumer::poll_resumed`] needs from a copy to get on.
#[derive(Clone, Copy)]
enum Progress {
	/// The next frame, or the group's end there.
	Frame,
	/// The group's end.
	End,
}

/// Drop an end check's held copy once the reader moved to another copy itself.
pub(super) fn drop_finishing(carry: &mut Option<SendBox<Carry>>) {
	if let Some(carry) = carry {
		carry.finishing = None;
	}
}

/// What carries a read past the copy it reads; see [`Consumer::with_recover`] and
/// [`track::board`].
#[derive(Default)]
pub(super) struct Carry {
	// Handed out from a front's logical track: carries the read across route changes.
	pub(super) recover: Option<super::super::resume::Recover>,
	// Boarding or riding a flight, once the copy read shed the frame read next.
	pub(super) ride: Option<Ride>,
	// The copy an end check waits on past the frames this reader prefetched, with the frame
	// it reads that copy from: held between polls so the copy keeps this reader's demand.
	pub(super) finishing: Option<(usize, Consumer)>,
	// A short batch returns its frames first. Only this cursor owes that error once.
	pub(super) deferred: Option<Error>,
	// A terminal failure, even after another route change or a clone.
	pub(super) failed: Option<Error>,
	// The frames up to the cursor this reader skipped rather than read: where it started, or
	// where a skip moved it, until it reads on. A copy closing inside them took no frame back.
	pub(super) unread: std::ops::Range<usize>,
	// How far a copy's clean close of the group stands, once the read looked past it.
	pub(super) closed: Option<Closed>,
}

/// A copy closed the group cleanly without declaring its end, and the read went on to another
/// copy that may hold more. That close still ends the group there unless a copy holds more.
#[derive(Clone, Copy)]
pub(super) enum Closed {
	/// Closed after this many frames. It gives way once the copy read shows one past them.
	Pending(usize),
	/// Another copy showed this many frames, so a close below them ends nothing.
	Outrun(usize),
	/// No copy could show more, so the group ended there: every later read ends cleanly.
	Final,
}

impl Clone for Carry {
	fn clone(&self) -> Self {
		Self {
			recover: self.recover.clone(),
			// A clone reads in parallel, so it boards for itself.
			ride: self.ride.as_ref().map(|ride| Ride {
				boarding: None,
				..*ride
			}),
			finishing: None,
			deferred: None,
			failed: self.failed.clone(),
			unread: self.unread.clone(),
			closed: self.closed,
		}
	}
}

/// A reader's flight: a separate copy of its group, from a frame the copy it read shed.
pub(super) struct Ride {
	// The flight asked for, until its copy is accepted.
	boarding: Option<track::Boarding>,
	// Whether the copy read is a flight, which the reader hands over from.
	aboard: bool,
	// Frames still to read and drop before the reader's own: a compressed flight starts at
	// frame 0, and its rider inflates its way to the frame it boarded at.
	skip: usize,
}

impl Ride {
	/// Reading the copy boarded, a flight when `flight`, with `skip` frames to drop first.
	fn aboard(flight: bool, skip: usize) -> Self {
		Self {
			boarding: None,
			aboard: flight,
			skip,
		}
	}
}

/// Per-delivery state shared by a consumer's clones and its frame readers.
/// Kept across replacement copies, so provenance and arrival remain the original's.
pub(in crate::model) struct Delivery {
	pub(super) timescale: Option<Timescale>,
	#[cfg(feature = "async")]
	pub(super) ietf: Option<crate::ietf::Version>,
	pub(super) created: crate::clock::Instant,
	// Whichever reader observes expiry first records its unread tail only once.
	pub(in crate::model) stale_counted: AtomicBool,
	// The budget the first verdict judged the group stale under.
	pub(super) stale_under: std::sync::OnceLock<std::time::Duration>,
}

/// Subscriber-specific policy for a group after it was handed out: when it expires, and
/// the track demand its readers hold until they read its end.
///
/// Unwind safe so the [`Consumer`] holding it is, and so the published
/// [`track::Fetching`] that holds a consumer stays unwind safe too.
pub(in crate::model) trait Expiry:
	Send + Sync + std::panic::UnwindSafe + std::panic::RefUnwindSafe
{
	/// A reader read the group's end, so it no longer keeps the track wanted.
	fn ended(&self) {}

	/// The budget the group was judged stale under, `Duration::MAX` for the publisher's max
	/// age, or `None` while it is not stale, registering `waiter` for anything that could
	/// change the answer while the group remains live.
	/// A logical reader's `recover` supplies its current budget after the original copy is
	/// gone, asked only once a verdict needs it.
	fn is_expired(
		&self,
		recover: Option<&super::super::resume::Recover>,
		waiter: &kio::Waiter,
	) -> Option<std::time::Duration>;

	/// Whether the group has aged past `budget`, held to the publisher's max age, as
	/// [`Self::is_expired`] judges its own, registering `waiter` for anything that could change
	/// the answer while it has not.
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	fn aged(
		&self,
		budget: std::time::Duration,
		recover: Option<&super::super::resume::Recover>,
		waiter: &kio::Waiter,
	) -> bool;

	/// Keep the reader's budget and cap while following a replacement track's edge.
	fn for_replacement(&self, replacement: &super::super::resume::Replacement) -> Arc<dyn Expiry>;

	/// What the reader asks a fill with, such as the flight it boards.
	fn asking(&self) -> super::super::track::Asking;
}

/// What a reader under `expiry` asks a fill with: its subscription's or fetch's, else the
/// defaults.
pub(in crate::model) fn asking(expiry: Option<&Arc<dyn Expiry>>) -> track::Asking {
	expiry.map_or(
		track::Asking {
			priority: 0,
			order: super::super::subscription::Order::Ascending,
			max_age: std::time::Duration::MAX,
		},
		|expiry| expiry.asking(),
	)
}

/// Why a read found nothing.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum Stall {
	/// It waits on the group.
	#[default]
	Waiting,
	/// A frame is still arriving, which only [`Consumer::poll_next_frame`] can stream, so
	/// callers that fall back to it can skip it otherwise.
	Partial,
	/// Nothing: it spent its [`InflateBudget`] and already woke its task to read on.
	Yielded,
}

impl Clone for Consumer {
	fn clone(&self) -> Self {
		Self {
			cursor: self.cursor.clone(),
			info: self.info,
			delivery: self.delivery.clone(),
			// Inherit the meter without its group: the handle the track handed out counts
			// it, so a clone never counts it again.
			stats: self.stats.clone(),
			expiry: self.expiry.clone(),
			expired: self.expired,
			single: self.single,
			lapse: Lapse::Off,
			adopted: self.adopted,
			carry: self.carry.as_deref().cloned().map(SendBox::new),
			// A clone reads in parallel, so it parks for itself.
			idle: None,
			parked: false,
		}
	}
}

impl std::ops::Deref for Consumer {
	type Target = Info;

	fn deref(&self) -> &Self::Target {
		&self.info
	}
}

impl Consumer {
	/// The cache that delivered this cursor, even if a front has switched again since.
	pub(in crate::model) fn source(&self) -> &Arc<cache::Track> {
		&self.cursor.cache
	}

	/// The final frame count once the group has settled (finished or released), or `None`
	/// while frames may still arrive.
	#[cfg(feature = "async")]
	pub(crate) fn settled_frames(&self) -> Option<usize> {
		self.cursor.state.read().outcome.frames()
	}

	/// Whether this copy settled at its transport back-cut at or before `index`.
	pub(in crate::model) fn past_cut(&self, index: usize) -> bool {
		self.cursor.state.read().past_cut(index)
	}

	/// The last data object's ID, as [`Handle::last_data_object`]: never the terminal object.
	#[cfg(feature = "async")]
	pub(crate) fn last_data_object(&self) -> Option<u64> {
		self.cursor.state.read().last_data_object()
	}

	/// The ordinal of the last frame written, which a dense Object ID equals.
	#[cfg(feature = "async")]
	pub(crate) fn last_frame(&self) -> Option<u64> {
		(self.cursor.state.read().next_index as u64).checked_sub(1)
	}

	/// The moq-timestamp Object ID of frame `index` (see [`GroupState::timed_ids`]), or `None`
	/// when it is not written yet or this copy no longer holds frame 0.
	#[cfg(feature = "async")]
	pub(crate) fn timed_id(&self, index: u64) -> Option<u64> {
		let index = usize::try_from(index).ok()?;
		self.cursor.state.read().timed_ids(self.start)?.nth(index)
	}

	/// The last object's egress ID and the next frame ordinal from the same snapshot.
	/// Without frame 0, a timed copy can only provide a lower bound from the last timestamp.
	#[cfg(feature = "async")]
	pub(crate) fn last_object_edge(&self) -> Option<ObjectEdge> {
		let state = self.cursor.state.read();
		let next_frame = state.next_index as u64;
		let (id, estimated) = if self.timescale().is_some()
			&& let Outcome::Finished(_, Some(end)) | Outcome::Released(_, Some(end), _) = state.outcome
		{
			if let Some((_, fin)) = state.relay.as_ref().and_then(|relay| relay.group_fin.as_ref()) {
				(fin.id, false)
			} else {
				let prior = state
					.next_index
					.checked_sub(1)
					.and_then(|last| state.timed_id(self.start, last));
				let (id, _) = crate::ietf::object::timestamp_object_id(self.start, prior, end);
				(id, prior.is_none() && next_frame > 0)
			}
		} else if let Some(wire) = state.wire() {
			(wire.last?, false)
		} else {
			let last = state.next_index.checked_sub(1)?;
			if self.timescale().is_none() {
				(last as u64, false)
			} else if let Some(id) = state.timed_id(self.start, last) {
				(id, false)
			} else {
				let Timeline::Timed { latest, .. } = state.timeline else {
					return None;
				};
				(latest.value().saturating_sub(self.start), true)
			}
		};
		Some(ObjectEdge {
			id,
			next_frame,
			estimated,
		})
	}

	/// The first frame whose moq-timestamp Object ID is at least `id`, or the next frame to be
	/// written when none is yet; `None` when this copy no longer holds frame 0.
	#[cfg(feature = "async")]
	pub(crate) fn timed_frame(&self, id: u64) -> Option<u64> {
		let state = self.cursor.state.read();
		let mut ids = state.timed_ids(self.start)?;
		Some(match ids.position(|timed| timed >= id) {
			Some(index) => index as u64,
			None => state.next_index as u64,
		})
	}

	/// Whether the group finished with every frame written, not cut short by its transport.
	#[cfg(feature = "async")]
	pub(crate) fn is_finished(&self) -> bool {
		let state = self.cursor.state.read();
		state.outcome.frames().is_some() && state.range_end.is_none()
	}

	/// Whether this copy holds a whole group that finished without objects.
	#[cfg(feature = "async")]
	pub(crate) fn is_finished_empty(&self) -> bool {
		let state = self.cursor.state.read();
		matches!(state.outcome, Outcome::Finished(0, end) if end.is_none() || self.timescale().is_none())
			&& state.offset == 0
			&& state.range_end.is_none()
			&& state.wire().is_none_or(|wire| wire.first_object && wire.last.is_none())
	}

	#[cfg(feature = "async")]
	pub(crate) fn wire(&self) -> Option<Wire> {
		self.cursor.state.read().wire().cloned()
	}

	/// The relay state an egress header describes, once the ingest has set it, or
	/// `Error::Stream(StreamError::Old)` once the drift budget gives up on the group first. A copy
	/// evicted before its ingest set any says nothing of the group, so the flight that brings the
	/// rest of it does.
	#[cfg(feature = "async")]
	pub(crate) fn poll_wire(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<Wire>>> {
		if self.cursor.state.read().lost_wire() {
			ready!(self.poll_resumed(waiter, Progress::Frame, |group, waiter| {
				group.poll_flown(waiter, |group, _| {
					Poll::Ready(match group.cursor.state.read().lost_wire() {
						true => Err(Error::Stream(StreamError::Evicted)),
						false => Ok(Some(())),
					})
				})
			}))?;
		}
		// A dropped producer settled whatever it was going to.
		let res = self
			.cursor
			.poll(waiter, |state| state.poll_wire())
			.map(|res| Ok(res.unwrap_or_else(|_| self.wire())));
		self.poll_expired_if_blocked(waiter, res)
	}

	/// Whether this cursor emits compressed slices with their inflated sizes.
	#[cfg(feature = "async")]
	pub(crate) fn stored_compressed(&self) -> bool {
		self.cursor.compressed && self.cursor.raw
	}

	/// Recover the copy from frame zero as a read would, without consuming that frame.
	#[cfg(feature = "async")]
	pub(crate) fn poll_head(&mut self, waiter: &kio::Waiter) -> Poll<Result<()>> {
		if self.index() != 0 {
			return Poll::Ready(Err(Error::Lagged));
		}
		let head = ready!(self.poll_resumed(waiter, Progress::Frame, |group, waiter| {
			group.poll_flown(waiter, |group, _| {
				let state = group.cursor.state.read();
				Poll::Ready(state.check_read(0, group.cursor.raw).map(Some))
			})
		}))?;
		Poll::Ready(head.ok_or(Error::Lagged))
	}

	/// Read a compressed group's stored DEFLATE slices instead of plain frames, with each
	/// frame's inflated size beside it ([`frame::Object::inflated`],
	/// [`frame::Consumer::inflated`]), for egress that carries compression. A no-op on a
	/// plain group.
	pub(crate) fn compressed(mut self) -> Self {
		Idle::disarm(&mut self.idle);
		self.cursor.raw = true;
		self.cursor.prefetch = Prefetch::default();
		self
	}

	/// Resolves once the group's outcome is final, wherever this cursor is: `Ok` once
	/// finished, or the abort error.
	pub(crate) fn poll_closed(&self, waiter: &kio::Waiter) -> Poll<Result<()>> {
		if self.ended_closed() {
			return Poll::Ready(Ok(()));
		}
		self.cursor.poll(waiter, |state| state.poll_outcome())
	}

	/// Watch where the copy this cursor reads ends, without reading it or keeping it wanted.
	#[cfg(feature = "async")]
	pub(crate) fn end_watch(&self) -> EndWatch {
		EndWatch {
			state: self.cursor.state.passive(),
		}
	}

	/// The index of the first frame the group holds (see `Producer::start_at`).
	pub(crate) fn first_frame(&self) -> u64 {
		self.cursor.state.read().offset as u64
	}

	#[cfg(feature = "async")]
	pub(crate) fn group_fin(&self) -> Option<Arc<super::super::object::Fields>> {
		Some(self.cursor.state.read().relay.as_ref()?.group_fin.as_ref()?.1.clone())
	}

	#[cfg(feature = "async")]
	pub(crate) fn end_object(&self) -> Option<Arc<super::super::object::Fields>> {
		self.cursor.state.read().relay.as_ref()?.end_object.clone()
	}

	/// Whether the copy was cut short at the back by its subscription.
	#[cfg(feature = "async")]
	pub(crate) fn back_cut(&self) -> bool {
		self.cursor.state.read().range_end.is_some()
	}

	/// Whether the last parked [`Self::poll_read_objects`] observed an in-flight chunked frame
	/// that [`Self::poll_next_frame`] may stream before it commits.
	#[cfg(feature = "async")]
	pub(crate) fn saw_partial(&self) -> bool {
		self.cursor.stall == Stall::Partial
	}

	/// Fill a private batch without losing metadata through the public frame view.
	#[cfg(feature = "async")]
	pub(crate) fn poll_read_objects<const N: usize>(
		&mut self,
		waiter: &kio::Waiter,
		out: &mut arrayvec::ArrayVec<frame::Object, N>,
	) -> Poll<Result<usize>> {
		out.clear();
		match self.poll_drain(waiter, N, Self::poll_read_object, |frame| out.push(frame)) {
			Poll::Ready(Err(err)) if out.is_empty() => Poll::Ready(Err(err)),
			Poll::Pending => Poll::Pending,
			Poll::Ready(_) => Poll::Ready(Ok(out.len())),
		}
	}

	/// Drain ready frames, reporting errors even after a prefix so the caller can defer them.
	fn poll_drain<T>(
		&mut self,
		waiter: &kio::Waiter,
		max: usize,
		read: impl Fn(&mut Self, &kio::Waiter) -> Poll<Result<Option<T>>>,
		mut push: impl FnMut(T),
	) -> Poll<Result<()>> {
		let mut short_refill = false;
		let mut inflated = 0;
		let unbounded_refill = !self.cursor.compressed || self.cursor.raw;
		for index in 0..max {
			// Draining a short refill reaches the live edge. Don't park just to confirm it. Nor
			// inflate more than one poll's worth while frames are already in hand.
			if index > 0 && self.cursor.prefetch.is_drained() && (short_refill || inflated >= InflateBudget::LIMIT) {
				break;
			}
			let was_drained = self.cursor.prefetch.is_drained();
			match read(self, waiter) {
				Poll::Ready(Ok(Some(frame))) => {
					push(frame);
					if was_drained {
						short_refill = unbounded_refill && self.cursor.prefetch.len() < Prefetch::CAP;
						inflated += u64::from(self.cursor.budget.spent);
					}
				}
				Poll::Ready(Ok(None)) => break,
				Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
				Poll::Pending if index == 0 => return Poll::Pending,
				Poll::Pending => break,
			}
		}
		Poll::Ready(Ok(()))
	}

	/// Snapshot the content this cursor would discard if its group were skipped.
	pub(in crate::model) fn content(&self) -> stats::Content {
		self.cursor.state.read().content()
	}

	/// Attach an egress payload meter, counting this as one group once its first frame is
	/// read or, [delegated](Self::delegate), delivered. Called by a tagged track when it hands
	/// the consumer to a subscriber or fetch.
	pub(crate) fn with_meter(mut self, meter: stats::Meter) -> Self {
		self.stats = meter.with_group();
		self
	}

	/// Hand this consumer's payload counts, and its clones' made after, to a wire writer that
	/// bills them as the transport delivers them. See [`stats::Meter::delegate`].
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn delegate(&mut self) -> stats::Meter {
		// Which cache account each session is served from, which `test/mixed-cache` reads to
		// tell a track's role and a joiner's first group.
		tracing::debug!(
			target: "moq_net::cache::serve",
			track = self.cursor.cache.id(),
			group = self.start,
			frame = self.cursor.index,
			"group served",
		);
		self.stats.delegate()
	}

	/// Keep applying this subscription's drift budget while the group is read.
	pub(in crate::model) fn with_expiry(mut self, expiry: Arc<dyn Expiry>) -> Self {
		Idle::disarm(&mut self.idle);
		self.expiry = Some(expiry);
		self
	}

	/// What this reader asks a fill with: its subscription's or fetch's, else the defaults.
	pub(in crate::model) fn asking(&self) -> super::super::track::Asking {
		asking(self.expiry.as_ref())
	}

	/// Ask, once the copy ends, whether it lent its committed frames on rather than freeing
	/// them; asking holds the hand-off a reader that could resume it elsewhere shares.
	#[cfg(all(test, feature = "async"))]
	pub(crate) fn lends(&self) -> impl Fn() -> bool + use<> {
		let handoff = self.handoff();
		move || handoff.head().is_some()
	}

	/// The hand-off of this copy's head, shared by every reader that could resume it
	/// elsewhere.
	pub(in crate::model) fn handoff(&self) -> Arc<Handoff> {
		let state = self.cursor.state.read();
		let mut handoff = state.handoff.lock().unwrap_or_else(PoisonError::into_inner);
		if let Some(handoff) = handoff.upgrade() {
			return handoff;
		}
		let shared = Arc::new(Handoff {
			state: Some(self.cursor.state.passive()),
			salvaged: Mutex::default(),
		});
		*handoff = Arc::downgrade(&shared);
		shared
	}

	/// The budget of the fill that delivers the copy read, `Duration::MAX` for one that asked
	/// under none, or `None` for the live feed's: what a too-old verdict on that copy answers.
	pub(in crate::model) fn filled(&self) -> Option<Duration> {
		self.cursor.alive.filled.get().copied()
	}

	/// Carry this group across a front's route changes; see [`super::super::resume`].
	pub(in crate::model) fn with_recover(mut self, recover: super::super::resume::Recover) -> Self {
		Idle::disarm(&mut self.idle);
		let index = self.position();
		let carry = self.carry.get_or_insert_default();
		carry.recover = Some(recover);
		carry.unread = 0..index;
		self
	}

	/// The frame this reader reads next: the cursor, plus the frames a compressed flight it
	/// boarded still inflates and drops to get back there.
	fn position(&self) -> usize {
		let skip = self
			.carry
			.as_ref()
			.and_then(|carry| carry.ride.as_ref())
			.map_or(0, |ride| ride.skip);
		self.cursor.index.saturating_add(skip)
	}

	/// Whether this reader reached its range's end: by the frame it returns next, so a rider
	/// capped there needs none of the frames it would drop first.
	fn capped(&self) -> bool {
		self.cursor.end.is_some_and(|end| self.position() >= end)
	}

	/// Note that the read moved from position `from` to where it is without reading the frames
	/// between.
	fn skipped(&mut self, from: usize) {
		let to = self.position();
		if let Some(carry) = self.carry.as_mut()
			&& to > from
		{
			carry.deferred = None;
			if carry.recover.is_none() {
				return;
			}
			match carry.unread.end == from {
				true => carry.unread.end = to,
				false => carry.unread = from..to,
			}
		}
	}

	/// Run `read`, and once this copy fails with its route, stalls while a newer route serves,
	/// or closes the group short after a newer route took over, continue from the serving
	/// route's copy at the same frame and read again.
	///
	/// `read` ends with `None` only at the end of the group as this copy holds it.
	///
	/// A copy that closed the group without declaring its end may be short of it, so the read
	/// looks for more on the route replacing it. Once that fails or outlasts the budget, the
	/// close stands and ends the read cleanly, unless a copy showed the group runs past it.
	fn poll_resumed<T>(
		&mut self,
		waiter: &kio::Waiter,
		progress: Progress,
		mut read: impl FnMut(&mut Self, &kio::Waiter) -> Poll<Result<Option<T>>>,
	) -> Poll<Result<Option<T>>> {
		// Once no copy gave a lapsed read progress, the budget's verdict stands.
		let mut arm = true;
		loop {
			if let Some(err) = self.carry.as_ref().and_then(|carry| carry.failed.clone()) {
				return Poll::Ready(Err(err));
			}
			if self.ended_closed() {
				return Poll::Ready(Ok(None));
			}
			self.lapse = if arm { Lapse::Armed } else { Lapse::Off };
			let res = read(self, waiter);
			// A stall on an ended track's serving copy, or past a close that stands, outlasted
			// the budget: another copy that gives the read progress continues it, else that close
			// ends it, else the budget's verdict stands. Ordinals name the same frames across
			// copies only on a dense group.
			if std::mem::replace(&mut self.lapse, Lapse::Off) == Lapse::Lapsed {
				let dense = !self.cursor.state.read().sparse();
				match self.lapsed(progress).filter(|_| dense) {
					Some(replacement) => {
						let index = self.cursor.index;
						if let Some(recover) = self.recover_mut() {
							recover.recovering(index, &Cause::Stalled);
						}
						self.adopt(replacement);
					}
					None if let Some(at) = self.standing()
						&& !self.outrun(at) =>
					{
						return Poll::Ready(Ok(self.end_closed()));
					}
					None => arm = false,
				}
				continue;
			}
			// The reader's own budget gave up on it: that is no route's doing.
			if self.expired {
				return res;
			}
			let index = self.cursor.index;
			let short = matches!(res, Poll::Ready(Ok(None))) && self.closed_short();
			// A copy taken over mid-group may close it below the frames already read from the
			// copy before it, or that one showed, so its close cannot be where this read ends. One
			// below only frames the read skipped still ends it cleanly, as an empty range does.
			let standing = self.standing();
			let mut past = short && standing.is_none() && self.closed_past();
			// Where a close that still stands ended the group: an earlier copy's, else this one's.
			let mut closed = standing.or_else(|| match short && !past {
				true => self.cursor.state.read().outcome.frames(),
				false => None,
			});
			let Some(recover) = self.carry.as_mut().and_then(|carry| carry.recover.as_mut()) else {
				return match &res {
					Poll::Ready(Err(_)) if standing.is_some() => Poll::Ready(Ok(self.end_closed())),
					_ if past => Poll::Ready(Err(self.fail(Error::Stream(StreamError::NotFound)))),
					_ => res,
				};
			};
			let cause = match &res {
				Poll::Ready(Ok(Some(_))) => {
					recover.resumed();
					// The old copy was dense through this frame, so the replacement must be too.
					// Even at the last object, the advanced cursor must never signal clean EOF.
					if self.adopted {
						if self.cursor.state.read().sparse() {
							// `read_frame` pops prefetched frames without coming back here.
							self.cursor.prefetch = Prefetch::default();
							return Poll::Ready(Err(self.fail(Error::Stream(StreamError::NotSupported))));
						}
						self.adopted = false;
					}
					return res;
				}
				// Closed short of a known end: a route that replaced this copy may hold more.
				Poll::Ready(Ok(None)) if short => Cause::Closed,
				// Read to its end: no route is needed for it any more.
				Poll::Ready(Ok(None)) => {
					self.let_go();
					return res;
				}
				// Content that failed to inflate is the group's under its name, so no copy fixes it.
				Poll::Ready(Err(err)) if !self.cursor.raw && self.cursor.state.read().malformed() => {
					recover.failed(index, err);
					return res;
				}
				// A lite-07 Position End cap cut this copy short at `range_end`: distinct from
				// ordinary cache eviction so route switch-back recovers the missing suffix.
				Poll::Ready(Err(Error::Stream(StreamError::Evicted))) if self.cursor.state.read().past_cut(index) => {
					Cause::Cut
				}
				Poll::Ready(Err(err)) => self.cursor.state.read().outcome.failure(err),
				// Still inflating its way to a frame this copy holds.
				Poll::Pending if self.cursor.stall == Stall::Yielded => return res,
				Poll::Pending => Cause::Stalled,
			};
			// poll_flown already tried a flight for a local eviction. Only a
			// peer's EVICTED reset warrants another fetch from this same route.
			if !recover.wants(&cause, waiter)
				|| (cause.error().is_some() && self.cursor.state.read().outcome.evicted() && recover.serves_copy())
			{
				match &cause {
					Cause::Failed(err) => recover.failed(index, err),
					Cause::LegacyDrop => recover.failed(index, &Error::Stream(StreamError::Old)),
					Cause::Cut => recover.failed(index, &Error::Stream(StreamError::Evicted)),
					// The copy being read still serves and holds no more than was read, so
					// nothing continues the group.
					Cause::Closed if past => {
						recover.failed(index, &Error::Stream(StreamError::NotFound));
						return Poll::Ready(Err(self.fail(Error::Stream(StreamError::NotFound))));
					}
					// The copy being read still serves, so its close is the group's end.
					Cause::Closed => self.let_go(),
					Cause::Stalled => return res,
				}
				// The copy continuing a group closed cleanly failed without showing more of it.
				if standing.is_some() {
					return Poll::Ready(Ok(self.end_closed()));
				}
				return res;
			}
			recover.recovering(index, &cause);
			let replacement = self.replacement(cause, waiter);
			// A copy the read cannot continue from may still show the close is short.
			if !matches!(replacement, Poll::Ready(Ok(_)))
				&& let Some(at) = closed
				&& self.outrun(at)
			{
				(closed, past) = (None, true);
			}
			let replacement = match replacement {
				Poll::Ready(Ok(replacement)) => replacement,
				Poll::Ready(Err(err)) => {
					if let Some(recover) = self.recover_mut() {
						recover.failed(index, &err);
					}
					// Nothing continues a group closed cleanly, so it ends where it closed.
					if closed.is_some() {
						return Poll::Ready(Ok(self.end_closed()));
					}
					// Gone stale while waiting, named by the budget that judged it as
					// `poll_expiry` does.
					if let Some(budget) = self.recover().and_then(|recover| recover.stale_under()) {
						let _ = self.delivery.stale_under.set(budget);
						if !self.delivery.stale_counted.swap(true, Ordering::Relaxed) {
							self.stats.stale(self.cursor.unread_content());
						}
					}
					if past {
						return Poll::Ready(Err(self.fail(err)));
					}
					return Poll::Ready(Err(err));
				}
				// The reader's budget bounds the wait for the rest, as it does a stall, and
				// ends the group where it closed, if that close stands.
				Poll::Pending
					if res.is_ready()
						&& (past || closed.is_some())
						&& self
							.expiry
							.as_ref()
							.is_some_and(|e| e.is_expired(self.recover(), waiter).is_some()) =>
				{
					if closed.is_some() {
						return Poll::Ready(Ok(self.end_closed()));
					}
					// Named by the budget that judged it, as `poll_expiry` records it.
					let budget = (self.expiry.as_ref()).and_then(|expiry| expiry.is_expired(self.recover(), waiter));
					if let Some(budget) = budget {
						let _ = self.delivery.stale_under.set(budget);
					}
					return Poll::Ready(Err(self.fail(Error::Stream(StreamError::Old))));
				}
				Poll::Pending => return Poll::Pending,
			};
			if let Some(at) = closed {
				self.carry.get_or_insert_default().closed = Some(Closed::Pending(at));
			}
			self.adopt(replacement);
		}
	}

	/// The serving route's copy to continue this group from once its copy looks past itself for
	/// `cause`, or the error that ends the read instead.
	fn replacement(&mut self, cause: Cause, waiter: &kio::Waiter) -> Poll<Result<super::super::resume::Replacement>> {
		// An ordinal FETCH would request different content after an Object ID gap.
		if self.cursor.state.read().sparse() {
			return Poll::Ready(Err(Error::Stream(StreamError::NotSupported)));
		}
		let index = self.cursor.index as u64;
		let recover = self.recover_mut().expect("only a recovering group needs a replacement");
		let replacement = ready!(recover.poll(index, &cause, waiter))?;
		let failed = cause.error().cloned();
		// A plain read inflates from frame 0, which a replacement starting later lacks
		// when the failed route's head was not lent to it.
		if !self.cursor.raw
			&& replacement.group.first_frame() > 0
			&& replacement.group.cursor.state.read().flate.is_some()
		{
			return Poll::Ready(Err(failed.unwrap_or(Error::Lagged)));
		}
		// A copy that shed the frame read next can't continue it, and recovering onto it
		// again would only fail the same way. One that starts past it lags only itself.
		if let Err(err) = replacement
			.group
			.cursor
			.state
			.read()
			.check_read(self.cursor.index, self.cursor.raw)
			&& !matches!(err, Error::Lagged)
		{
			return Poll::Ready(Err(failed.unwrap_or(err)));
		}
		Poll::Ready(Ok(replacement))
	}

	/// Whether the subscription this group was handed out under has given up on it, waking
	/// once it does.
	///
	/// A publisher still writing the group polls this while it waits on its own transport,
	/// which the group's reads cannot see: once the `max` of the live joins reaching it
	/// ([`Start::Live`](crate::track::Start::Live)) expires the group, it abandons
	/// the stream, even with every frame already read off. It abandons it too once
	/// [`Self::poll_finished`] fails. Stays `true` once set.
	#[cfg(any(feature = "async", test))]
	pub(crate) fn poll_expired(&mut self, waiter: &kio::Waiter) -> bool {
		self.poll_expiry(waiter, true)
	}

	/// Whether the group has aged past `budget` under the subscription it was handed out
	/// under, waking once it does: a range wanting it for that long stops wanting it then,
	/// though another may still. `false` for a group handed out under none.
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(crate) fn poll_aged(&self, budget: std::time::Duration, waiter: &kio::Waiter) -> bool {
		(self.expiry.as_ref()).is_some_and(|expiry| expiry.aged(budget, self.recover(), waiter))
	}

	/// Apply the drift budget to a read that found nothing and is about to park, failing
	/// it with `Error::Stream(StreamError::Old)` once the budget gives up.
	///
	/// A group with frames in hand is always drained to its end: the budget bounds a
	/// group that has *stalled* while the live edge moved on, not one whose reader is
	/// merely slower than the wire. Judging every read instead would truncate the tail
	/// of every group, since the arrival of the next group is exactly what makes the
	/// current one no longer newest.
	///
	/// A reader that took every frame still fails: the producer never finished the
	/// group, so a clean end would pass the prefix off as the whole group to anyone it
	/// is served to.
	///
	/// Keeping it off the ready path also keeps it off the hot path: evaluating the
	/// policy walks the track's group cache under its lock, which is shared by every
	/// subscriber of that track.
	fn poll_expired_if_blocked<T>(&mut self, waiter: &kio::Waiter, res: Poll<Result<T>>) -> Poll<Result<T>> {
		// A read still inflating its way to its frame has it in hand too.
		let blocked = res.is_pending() && self.cursor.stall != Stall::Yielded;
		match blocked && self.poll_expiry(waiter, false) {
			true => Poll::Ready(Err(Error::Stream(StreamError::Old))),
			false => res,
		}
	}

	/// Apply the drift budget, judging even a group whose cursor has nothing left to
	/// discard when `held`, since its reader still holds data from it.
	fn poll_expiry(&mut self, waiter: &kio::Waiter, held: bool) -> bool {
		if !self.expired
			&& (held || self.expiry_pending())
			&& let Some(budget) = (self.expiry.as_ref()).and_then(|expiry| expiry.is_expired(self.recover(), waiter))
		{
			// A read stalled on an ended track's serving copy, or past a close that stands, tries
			// another copy first, in the same poll (see `poll_resumed`); it goes stale only if
			// none gives it progress and no close ends it.
			if self.lapse == Lapse::Armed
				&& (self.standing().is_some() || self.recover().is_some_and(|recover| recover.stalls_ended()))
			{
				self.lapse = Lapse::Lapsed;
				return false;
			}
			self.expired = true;
			let _ = self.delivery.stale_under.set(budget);
			// Another read, such as `poll_expired`, may judge a frame read parked before it.
			Idle::disarm(&mut self.idle);
			if !self.delivery.stale_counted.swap(true, Ordering::Relaxed) {
				self.stats.stale(self.cursor.unread_content());
			}
		}
		self.expired
	}

	/// The copy that continues a read whose budget lapsed while it stalled on an ended track's
	/// serving copy: one that gives `progress` at the cursor and can serve this read.
	fn lapsed(&self, progress: Progress) -> Option<super::super::resume::Replacement> {
		let index = self.cursor.index;
		self.recover()?.held(index as u64, |group| {
			let progressed = {
				let state = group.cursor.state.read();
				match (progress, &state.outcome) {
					// A frame to read, or the group's declared end right there.
					(Progress::Frame, Outcome::Finished(frames, Some(_)) | Outcome::Released(frames, Some(_), _)) => {
						*frames == index || state.committed() > index
					}
					(Progress::Frame, _) => state.committed() > index,
					// An end check resolves only on a copy that ended the group whole: an open
					// one may stall too, leaving the check where it was.
					(Progress::End, Outcome::Finished(frames, Some(_))) => *frames >= index,
					(Progress::End, Outcome::Released(frames, Some(_), _)) => *frames == index,
					(Progress::End, _) => false,
				}
			};
			progressed && group.continues(self, index)
		})
	}

	/// Continue the read on `replacement`, a copy of the same group: only the channel changes,
	/// read progress and the cap stay this cursor's.
	fn adopt(&mut self, replacement: super::super::resume::Replacement) {
		let recover =
			(self.carry.as_mut().and_then(|carry| carry.recover.as_mut())).expect("a replacement comes from recovery");
		recover.adopt(&replacement);
		self.expiry = self.expiry.as_ref().map(|expiry| expiry.for_replacement(&replacement));
		// A flight boarded for the copy left behind no longer feeds this read, which would
		// otherwise wait on it before the copy adopted; only the frames still to drop carry over.
		let skip = self.ride_mut().map_or(0, |ride| ride.skip);
		self.set_ride((skip > 0).then(|| Ride::aboard(false, skip)));
		self.adopt_copy(replacement.group);
		self.adopted = true;
	}

	/// The budget this group was judged stale under, `Duration::MAX` for the publisher's max
	/// age, or `None` while it was not.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn expired_under(&self) -> Option<std::time::Duration> {
		self.delivery.stale_under.get().copied()
	}

	/// Whether expiry can still discard content or unblock a group that may grow.
	fn expiry_pending(&self) -> bool {
		self.cursor.expiry_pending()
	}

	/// Mark the group held, as [`Handle::consume`] does, once a [`Handle::peek`] is handed out.
	pub(crate) fn hold(&self) {
		self.cursor.state.read().held.store(true, Ordering::Relaxed);
	}

	/// Mark the group as still being read, so a slow batch drain does not expire it.
	pub(crate) fn keep_alive(&self) {
		self.cursor.refresh_if_stale();
	}

	/// Record a cache access from the consumer side: a parked group re-offered to
	/// its subscriber. Same stamp as [`Producer::cache_refresh`].
	pub(in crate::model) fn cache_refresh(&self) {
		self.keep_alive();
	}

	/// The parent track's timescale, or `None` when it declared no timeline.
	pub fn timescale(&self) -> Option<Timescale> {
		self.delivery.timescale
	}

	/// When the group was created at this hop, before its first frame, on the ambient clock:
	/// when its header was received, or when it was fetched or created here.
	///
	/// Fixed for the consumer's life, so a reader that pulls the group late still measures
	/// from when it landed, as [`frame::Frame::created`] does for each frame. A consumer
	/// resumed onto a replacement copy keeps the original group's arrival.
	pub fn created(&self) -> crate::clock::Instant {
		self.delivery.created
	}

	/// The draft the parent track's moq-transport publisher spoke, which serialized every
	/// object's properties, or `None` for a moq-lite one.
	#[cfg(feature = "async")]
	pub(crate) fn ietf(&self) -> Option<crate::ietf::Version> {
		self.delivery.ietf
	}

	/// The index of the next frame this consumer will return.
	///
	/// Starts at 0, or at the group's first available frame once [`Self::with_range`] has
	/// clamped it, and advances by one per frame read. A reader catching up on a flight that
	/// starts below it still reports the frame it returns next, not the ones it drops first.
	pub fn index(&self) -> u64 {
		self.position() as u64
	}

	/// The frame this reader reads next from the copy it reads: below [`Self::index`] while it
	/// drops the frames a flight started it on before its own.
	pub(in crate::model) fn copy_index(&self) -> u64 {
		self.cursor.index as u64
	}

	/// Limit subsequent reads to these frame indices without rewinding read progress,
	/// returning `self` for chaining.
	///
	/// `2..=5` includes frames 2 through 5; `2..5` excludes frame 5, and `..0` is the empty
	/// range. The start skips ahead, clamped *up* to the group's first available frame:
	/// frames the group never held (see `Producer::start_at`) can't be returned, so read
	/// [`Self::index`] back to learn where the cursor landed. A start below the cursor is
	/// ignored, since those frames may already have been handed out. The end is assigned:
	/// reads past it end cleanly (`None`), as if the group finished there, and an omitted
	/// end removes the cap. Raising the cap re-offers frames that are still cached.
	pub fn with_range(mut self, frames: impl RangeBounds<u64>) -> Self {
		let (start, end) = super::super::subscription::key_bounds(frames);
		let from = self.position();
		self.advance(start, Cursor::start_at);
		self.skipped(from);
		self.end_at(end);
		self
	}

	/// Cap reads before frame `end`, or remove the cap with `None`, without moving the
	/// start, which [`Self::with_range`] would clamp up to the first available frame.
	pub(crate) fn with_end(mut self, end: impl Into<Option<u64>>) -> Self {
		self.end_at(end);
		self
	}

	/// [`Self::with_end`] in place.
	pub(crate) fn end_at(&mut self, end: impl Into<Option<u64>>) {
		Idle::disarm(&mut self.idle);
		let end = end.into().map(|end| usize::try_from(end).unwrap_or(usize::MAX));
		if self.cursor.end != end
			&& let Some(carry) = &mut self.carry
		{
			carry.deferred = None;
		}
		self.cursor.end = end;
	}

	/// Advance the read cursor to `index`, skipping every frame below it.
	///
	/// Unlike [`Self::with_range`], this does not clamp past a requested frame the group
	/// never held. A `Producer::start_at` floor above `index` makes a read fetch the
	/// frames below it, from a front's route or the track's [`crate::track::Requests`]
	/// handlers, and surfaces as [`Error::Lagged`] when neither can serve them.
	pub fn skip_to(&mut self, index: u64) {
		Idle::disarm(&mut self.idle);
		let from = self.position();
		self.advance(index, Cursor::skip_to);
		self.skipped(from);
	}

	/// Move the frame read next forward to `index` through `cursor`, or, while a flight's
	/// rider still drops the frames it started on below its own, by dropping through to it:
	/// its writer paces on frames taken, so the rider skips none of them.
	fn advance(&mut self, index: u64, cursor: fn(&mut Cursor, u64)) {
		let ahead = usize::try_from(index)
			.unwrap_or(usize::MAX)
			.saturating_sub(self.position());
		match self.ride_mut().filter(|ride| ride.skip > 0) {
			Some(ride) => ride.skip = ride.skip.saturating_add(ahead),
			None => cursor(&mut self.cursor, index),
		}
	}

	/// The number of frames written so far (completed plus any in-flight), independent of
	/// how many this consumer has read. The final total once the group is finished.
	pub fn frame_count(&self) -> usize {
		let state = self.cursor.state.read();
		state.outcome.frames().unwrap_or(state.next_index)
	}

	/// Where the group ends in its track's timescale, once its producer finished it whole
	/// with [`Producer::finish_at`], kept after its cache is released: `None` while it is open,
	/// when it was aborted unfinished, or when it finished without an end.
	pub fn end(&self) -> Option<u64> {
		match self.cursor.state.read().outcome {
			Outcome::Finished(_, end) | Outcome::Released(_, end, _) => end,
			_ => None,
		}
	}

	/// The next frame, as a consumer for chunked reading.
	///
	/// Returns None if the group is finished and the index is out of range, or the cursor
	/// passed the [`Self::with_range`] cap.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_next_frame(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<frame::Consumer>>> {
		self.poll_next_frame_as::<false>(waiter)
	}

	/// Read the next frame's header without waiting for a locally compressed slice to commit.
	pub(crate) fn poll_next_header(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<frame::Header>>> {
		self.poll_next_frame_as::<true>(waiter)
			.map_ok(|frame| frame.map(|frame| frame.header()))
	}

	fn poll_next_frame_as<const HEADER: bool>(
		&mut self,
		waiter: &kio::Waiter,
	) -> Poll<Result<Option<frame::Consumer>>> {
		self.check_deferred()?;
		let res = match !self.resumes() {
			true => match self.poll_next_frame_once::<HEADER>(waiter) {
				// A frame still arriving loses its rest if the pool evicts the copy, which a
				// flight of the group from that frame brings instead.
				Poll::Ready(Ok(Some(frame))) if self.cursor.partial => {
					let index = self.cursor.index as u64 - 1;
					Poll::Ready(Ok(Some(frame.with_flight(self.start, index))))
				}
				res => self.ended_on(res),
			},
			false => match (
				self.poll_resumed(waiter, Progress::Frame, Self::poll_next_frame_once::<HEADER>),
				self.recover(),
			) {
				// A frame read from a copy that may fail too carries on the same way.
				(Poll::Ready(Ok(Some(frame))), Some(recover)) if !HEADER => Poll::Ready(Ok(Some(
					frame.with_recover(recover.clone(), self.cursor.index as u64 - 1),
				))),
				(res, _) => self.ended_on(res),
			},
		};
		// The cursor moved past a frame that may still be arriving, which a whole-frame read
		// parked on it waits out: that read never hears of the move.
		if let Poll::Ready(Ok(Some(_))) = &res {
			Idle::disarm(&mut self.idle);
		}
		res
	}

	/// Pass a read through, releasing the track demand once it reached the group's end,
	/// or asking for a new group once it reached a frame the copy shed.
	fn ended_on<T>(&self, res: Poll<Result<Option<T>>>) -> Poll<Result<Option<T>>> {
		match res {
			Poll::Ready(Ok(None)) => self.release_if_finished(),
			Poll::Ready(Err(Error::Stream(StreamError::Evicted))) => {
				if let Some(track) = self.cursor.cache.track() {
					track::TrackState::shed_read(track.read(), self.info.start);
				}
			}
			_ => {}
		}
		res
	}

	/// Release the track demand this group holds once it finished, since the track owes it
	/// nothing more. A range cap ends only this reader, and can be raised, so it keeps it.
	fn release_if_finished(&self) {
		if let Some(expiry) = &self.expiry
			&& (self.ended_closed() || self.cursor.state.read().outcome.frames().is_some())
		{
			expiry.ended();
		}
	}

	fn poll_next_frame_once<const HEADER: bool>(
		&mut self,
		waiter: &kio::Waiter,
	) -> Poll<Result<Option<frame::Consumer>>> {
		self.poll_flown(waiter, Self::poll_next_frame_copy::<HEADER>)
	}

	fn poll_next_frame_copy<const HEADER: bool>(
		&mut self,
		waiter: &kio::Waiter,
	) -> Poll<Result<Option<frame::Consumer>>> {
		if self.expired {
			return Poll::Ready(Err(Error::Stream(StreamError::Old)));
		}
		let expiry = self
			.expiry
			.as_ref()
			.map(|policy| frame::Expiry::new(policy.clone(), self.stats.clone(), self.delivery.clone()));
		let res = self.cursor.poll_next_frame::<HEADER>(waiter, &mut self.stats, expiry);
		self.poll_expired_if_blocked(waiter, res)
	}

	/// The next complete frame's size and timestamp, without reading it: for a reader that
	/// reserves memory for a frame before taking it.
	///
	/// Waits and ends exactly as [`Self::poll_read_frame`] does, which reads that frame next, but
	/// costs nothing meanwhile: a frame left unread stays the cache's to hold or evict, and a
	/// compressed one is not inflated. The size is what the read returns, before compression.
	///
	/// From the first peek on, this reader reads frames one at a time: a whole-frame read buffers
	/// nothing past the frame it returns, which other readers do to save locking. A read right
	/// after a peek can still wait or fail, if the cache evicts the frame in between.
	#[kio::wrapper]
	pub fn poll_peek_frame(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<frame::Info>>> {
		self.check_deferred()?;
		self.single = true;
		let res = match !self.resumes() {
			true => self.poll_flown(waiter, Self::poll_peek_frame_copy),
			false => self.poll_resumed(waiter, Progress::Frame, |this, waiter| {
				this.poll_flown(waiter, Self::poll_peek_frame_copy)
			}),
		};
		if res.is_ready() {
			// A read parked before this may have parked on the copy left behind.
			Idle::disarm(&mut self.idle);
		}
		self.ended_on(res)
	}

	fn poll_peek_frame_copy(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<frame::Info>>> {
		// A flight's rider drops the frames below its own, which only reading them does.
		if self.ride_mut().is_some_and(|ride| ride.skip > 0) {
			return self
				.poll_next_frame_copy::<false>(waiter)
				.map_ok(|frame| frame.map(|frame| *frame));
		}
		if self.expired {
			return Poll::Ready(Err(Error::Stream(StreamError::Old)));
		}
		let res = self.cursor.poll_peek_frame(waiter);
		self.poll_expired_if_blocked(waiter, res)
	}

	/// Read the next frame (timestamp and payload) all at once, without blocking.
	pub fn poll_read_frame(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<frame::Frame>>> {
		self.poll_read_as(waiter, Prefetch::pop)
	}

	/// Read the next frame as stored, so a frame in segments stays in them.
	#[cfg(feature = "async")]
	fn poll_read_cached(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<Cached>>> {
		self.poll_read_as(waiter, Prefetch::pop_cached)
	}

	/// Read the next frame through the prefetch with `take`, which picks its form.
	///
	/// A read that parked is answered again with `Pending` until something it parked on
	/// fires: the group, its expiry, the reader's subscription, or the route. A read parks
	/// only with its prefetch drained, so `take` does not change that answer.
	///
	/// The gate is set up once a read parks twice in a row, as it does for a task that polls
	/// it whenever another reader wakes, and arms on the read after: a group read whose next
	/// poll is its own wake, as one task per group has it, never pays for one.
	#[inline]
	fn poll_read_as<T>(
		&mut self,
		waiter: &kio::Waiter,
		take: impl Fn(&mut Prefetch) -> Option<T> + Copy,
	) -> Poll<Result<Option<T>>> {
		self.check_deferred()?;
		// Most reads of a backlog: kept off the read path below, whose bookkeeping costs
		// every frame drained more than the pop.
		if let Some(frame) = self.take_prefetched(take) {
			return Poll::Ready(Ok(Some(frame)));
		}
		self.poll_refill(waiter, take)
	}

	fn poll_refill<T>(
		&mut self,
		waiter: &kio::Waiter,
		take: impl Fn(&mut Prefetch) -> Option<T> + Copy,
	) -> Poll<Result<Option<T>>> {
		if Idle::parked(&self.idle, (), waiter) {
			return Poll::Pending;
		}
		let mut gate = self.idle.is_some().then(|| Idle::start(&mut self.idle, waiter));
		let mut read = |read: &kio::Waiter| match !self.resumes() {
			true => self.poll_read_frame_once(read, take),
			false => self.poll_resumed(read, Progress::Frame, |this, waiter| {
				this.poll_read_frame_once(waiter, take)
			}),
		};
		let res = match &mut gate {
			Some(gate) => gate.with_waiter(read),
			None => read(waiter),
		};
		let parked = res.is_pending();
		match gate {
			Some(gate) => gate.finish(&mut self.idle, (), parked),
			None => {
				if parked && self.parked {
					// Parked twice in a row: the next read parks through a gate. Unarmed, since
					// this read registered on the task's own waiter, not the gate's.
					Idle::start(&mut self.idle, waiter).finish(&mut self.idle, (), false);
				}
				self.parked = parked;
			}
		}
		self.ended_on(res)
	}

	/// Read the next frame with its relay metadata, for wire egress.
	#[cfg(feature = "async")]
	pub(crate) fn poll_read_object(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<frame::Object>>> {
		// Every frame is served through the cursor's prefetch, which holds its fields.
		let frame = ready!(self.poll_read_cached(waiter))?;
		Poll::Ready(Ok(frame.map(|frame| frame::Object {
			frame,
			fields: self.cursor.prefetch.take_fields(),
			inflated: self.cursor.prefetch.take_inflated(),
		})))
	}

	fn poll_read_frame_once<T>(
		&mut self,
		waiter: &kio::Waiter,
		take: impl Fn(&mut Prefetch) -> Option<T> + Copy,
	) -> Poll<Result<Option<T>>> {
		self.poll_flown(waiter, |this, waiter| this.poll_read_frame_copy(waiter, take))
	}

	/// Read through `read` from the copy the cursor reads, carried onto a flight once that
	/// copy shed the frame read next, and from a flight onto a copy further along once one
	/// admits the reader (see [`track::board`]).
	fn poll_flown<T>(
		&mut self,
		waiter: &kio::Waiter,
		mut read: impl FnMut(&mut Self, &kio::Waiter) -> Poll<Result<Option<T>>>,
	) -> Poll<Result<Option<T>>> {
		self.cursor.start_read();
		// Dropping frames never moves the reader's position, so a cap it has not reached here
		// stays unreached through the catch-up below. An expired reader stays `Old` regardless,
		// as its copy read answers.
		if !self.expired && self.capped() {
			return Poll::Ready(Ok(None));
		}
		let mut boarded = false;
		loop {
			ready!(self.poll_boarding(waiter))?;
			if let Some(ride) = self.ride_mut()
				&& ride.aboard
				&& self.cursor.prefetch.is_drained()
				&& let Some(track) = self.cursor.cache.track()
				&& let Some((copy, flight)) = track::hand_over(&track, self)
			{
				let skip = self.ride_mut().map_or(0, |ride| ride.skip);
				self.adopt_copy(copy);
				self.set_ride((flight || skip > 0).then(|| Ride::aboard(flight, skip)));
			}
			let res = read(self, waiter);
			if let Poll::Ready(Ok(Some(_))) = &res
				&& let Some(ride) = self.ride_mut()
				&& ride.skip > 0
			{
				ride.skip -= 1;
				continue;
			}
			if !matches!(res, Poll::Ready(Err(_))) {
				return res;
			}
			if ready!(self.poll_successor(waiter))? {
				continue;
			}
			if !self.board(&mut boarded) {
				return res;
			}
		}
	}

	/// Board a flight, or a copy riding one, for the frames the copy read next shed or lost.
	/// Returns whether it did. `boarded` says it already did in this read: the copy just
	/// boarded shed the frame before the reader took it, so pool debt outruns the reader, and
	/// boarding again now would fare no better.
	fn board(&mut self, boarded: &mut bool) -> bool {
		if !self.shed_next() || std::mem::replace(boarded, true) {
			return false;
		}
		let Some(track) = self.cursor.cache.track() else {
			return false;
		};
		// A rider still skipping to its frame keeps what it has left to skip.
		let skip = self.ride_mut().map_or(0, |ride| ride.skip);
		let board = track::board(&track, self);
		if tracing::enabled!(target: "moq_net::cache::board", tracing::Level::DEBUG) {
			let frame = self.cursor.index;
			let state = self.cursor.state.read();
			// A joiner that read a kept warm head boards where it ends, since no reader starts
			// mid-group: this is that warm-head start.
			let warm = state.warm().len();
			let evicted = state.outcome.evicted();
			drop(state);
			// Whether the copy that shed the frame was a flight, rather than a cached copy.
			let aboard = self.ride_mut().is_some_and(|ride| ride.aboard);
			tracing::debug!(
				target: "moq_net::cache::board",
				track = self.cursor.cache.id(),
				group = self.start,
				frame,
				warm = warm > 0 && warm == frame,
				aboard,
				evicted,
				outcome = match &board {
					None => "none",
					Some(track::Board::Ride(_, true)) => "flight",
					Some(track::Board::Ride(_, false)) => "copy",
					Some(track::Board::Wait(_)) => "wait",
				},
				"shed frame boarded",
			);
		}
		match board {
			None => return false,
			Some(track::Board::Ride(copy, flight)) => {
				self.adopt_copy(copy);
				self.set_ride(Some(Ride::aboard(flight, skip)));
			}
			Some(track::Board::Wait(boarding)) => self.set_ride(Some(Ride {
				boarding: Some(boarding),
				aboard: true,
				skip,
			})),
		}
		true
	}

	/// Wait for the flight this reader is boarding, if any, and move onto it. Fails with
	/// `Error::Stream(StreamError::Evicted)` when nothing serves the frame, so the shed read stands, or
	/// `Error::Stream(StreamError::Old)` when its handler judged the group stale or the reader's budget gave up
	/// on the wait. A reader capped where it stands needs nothing from the flight, so it
	/// waits only once its cap is raised.
	fn poll_boarding(&mut self, waiter: &kio::Waiter) -> Poll<Result<()>> {
		if self.capped() {
			return Poll::Ready(Ok(()));
		}
		let Some(ride) = self.ride_mut() else {
			return Poll::Ready(Ok(()));
		};
		// Frames still to drop when the flight boarded, before the ones it starts below the
		// reader.
		let pending = ride.skip;
		let Some(boarding) = &mut ride.boarding else {
			return Poll::Ready(Ok(()));
		};
		let copy = match boarding.poll(waiter) {
			Poll::Ready(Ok(copy)) => copy,
			Poll::Ready(Err(err)) => {
				self.set_ride(None);
				return Poll::Ready(Err(track::flight_failed(err)));
			}
			// The copy read brings the reader nothing more, even one its pool evicted, which
			// leaves no frame to expire: the budget judges the wait itself.
			Poll::Pending => {
				return match self.poll_expiry(waiter, true) {
					true => Poll::Ready(Err(Error::Stream(StreamError::Old))),
					false => Poll::Pending,
				};
			}
		};
		let start = usize::try_from(boarding.frame()).unwrap_or(usize::MAX);
		let start = start.min(self.cursor.index);
		let skip = pending + (self.cursor.index - start);
		self.adopt_copy(copy);
		self.cursor.index = start;
		self.cursor.at(start);
		self.set_ride(Some(Ride::aboard(true, skip)));
		Poll::Ready(Ok(()))
	}

	/// Continue on another copy of this group in the same track once the copy read failed or
	/// ended at a cut short of the reader's cap, such as a re-offer held while that copy was
	/// still arriving (see [`track::successor`]).
	/// Returns whether the reader moved to one, or `Error::Stream(StreamError::Old)` once its budget gives up
	/// on the wait.
	fn poll_successor(&mut self, waiter: &kio::Waiter) -> Poll<Result<bool>> {
		let Some(copy) = ready!(self.poll_successor_at(waiter, self.cursor.index))? else {
			return Poll::Ready(Ok(false));
		};
		if let Some(recover) = self.recover_mut() {
			recover.successor(&copy);
		}
		self.adopt_copy(copy);
		Poll::Ready(Ok(true))
	}

	/// The copy that continues this reader from frame `index`, at or past its cursor, once
	/// the copy read failed or ended at a cut short of its cap; see [`Self::poll_successor`].
	fn poll_successor_at(&mut self, waiter: &kio::Waiter, index: usize) -> Poll<Result<Option<Consumer>>> {
		{
			let state = self.cursor.state.read();
			// Only a delivery failure: content that failed to inflate is the group's under its
			// name, and a frame this reader took from the copy partly is lost with it. Ordinals
			// stand for frames only on a dense copy. A copy cut short at the back that the
			// reader's raised cap passed lacks the rest, like a failed one.
			if self.expired
				|| self.carry.as_ref().is_some_and(|carry| carry.ride.is_some())
				|| (state.outcome.error().is_none() && !state.past_cut(index))
				|| (!self.cursor.raw && state.malformed())
				|| (self.cursor.partial && state.committed() < self.cursor.index)
				|| state.sparse()
			{
				return Poll::Ready(Ok(None));
			}
		}
		let Some(track) = self.cursor.cache.track() else {
			return Poll::Ready(Ok(None));
		};
		match track::successor(&track, self, index, waiter) {
			Poll::Ready(copy) => Poll::Ready(Ok(copy)),
			// A stall the budget bounds, though the copy read can receive nothing more.
			Poll::Pending => match self.poll_expiry(waiter, true) {
				true => Poll::Ready(Err(Error::Stream(StreamError::Old))),
				false => Poll::Pending,
			},
		}
	}

	/// Whether this copy can continue `reader` from frame `index`.
	pub(in crate::model) fn continues(&self, reader: &Consumer, index: usize) -> bool {
		let raw = reader.cursor.raw;
		let state = self.cursor.state.read();
		// A plain read inflates from frame 0, and a copy that shed the frame can't serve it.
		!state.sparse() && (raw || state.flate.is_none() || state.offset == 0) && state.check_read(index, raw).is_ok()
	}

	fn recover(&self) -> Option<&super::super::resume::Recover> {
		self.carry.as_ref()?.recover.as_ref()
	}

	/// Drop the recovery once the group ended: no route is needed for it any more.
	fn let_go(&mut self) {
		if let Some(carry) = &mut self.carry {
			carry.recover = None;
		}
	}

	/// Whether this reader read to the end of a copy that closed the group short of a known
	/// end, as a FIN without GROUP_END does, below the reader's own cap: the group may hold
	/// more than this copy got.
	fn closed_short(&self) -> bool {
		!self.capped()
			&& matches!(
				self.cursor.state.read().outcome,
				Outcome::Finished(frames, None) | Outcome::Released(frames, None, _) if self.cursor.index >= frames
			)
	}

	/// End every later read with `err`, which a route change no longer undoes, and return it.
	/// The recovery goes, so no replaced copy stays subscribed for a read that ended.
	fn fail(&mut self, err: Error) -> Error {
		let carry = self.carry.get_or_insert_default();
		carry.recover = None;
		carry.failed = Some(err.clone());
		err
	}

	/// Whether reads go through [`Self::poll_resumed`]: the group carries on across route
	/// changes, or a failure or clean close that ended it stands.
	pub(in crate::model) fn resumes(&self) -> bool {
		self.carry
			.as_ref()
			.is_some_and(|carry| carry.recover.is_some() || carry.failed.is_some() || carry.closed.is_some())
	}

	/// Where an earlier copy closed the group cleanly, while the copy read since shows nothing
	/// past it: whatever becomes of this copy, that close still ends the group.
	fn standing(&self) -> Option<usize> {
		match self.carry.as_ref()?.closed? {
			Closed::Pending(at) if self.cursor.state.read().shown_past(at, self.position()).is_none() => Some(at),
			Closed::Pending(_) | Closed::Outrun(_) | Closed::Final => None,
		}
	}

	/// Overrule the close at frame `at` if a copy this reader has yet to move to shows the group
	/// runs past it, so ending there would pass a prefix off as whole. Kept, since that copy may
	/// not be.
	fn outrun(&mut self, at: usize) -> bool {
		let position = self.position();
		let shown = self.recover().and_then(|recover| recover.shown_past(at, position));
		if let Some(shown) = shown {
			self.carry.get_or_insert_default().closed = Some(Closed::Outrun(shown));
		}
		shown.is_some()
	}

	/// End the group cleanly where a copy closed it, for this read and every later one.
	fn end_closed<T>(&mut self) -> Option<T> {
		self.let_go();
		self.carry.get_or_insert_default().closed = Some(Closed::Final);
		None
	}

	/// Whether the group ended where a copy closed it, whatever became of the copies since.
	fn ended_closed(&self) -> bool {
		(self.carry.as_ref()).is_some_and(|carry| matches!(carry.closed, Some(Closed::Final)))
	}

	/// Whether the copy read closed the group short below a frame this reader read, from the
	/// copy before it: not only below frames it skipped. Or below one that copy showed, past an
	/// earlier close.
	fn closed_past(&self) -> bool {
		let index = self.position();
		let carry = self.carry.as_ref();
		let unread = carry.map_or(0..0, |carry| carry.unread.clone());
		let outrun = match carry.and_then(|carry| carry.closed) {
			Some(Closed::Outrun(shown)) => shown,
			_ => 0,
		};
		let frames = self.cursor.state.read().outcome.frames();
		frames.is_some_and(|frames| {
			outrun > frames || (index > frames && !(unread.start <= frames && unread.end >= index))
		})
	}

	fn recover_mut(&mut self) -> Option<&mut super::super::resume::Recover> {
		self.carry.as_mut()?.recover.as_mut()
	}

	fn ride_mut(&mut self) -> Option<&mut Ride> {
		self.carry.as_mut()?.ride.as_mut()
	}

	fn set_ride(&mut self, ride: Option<Ride>) {
		match (&mut self.carry, ride) {
			(Some(carry), ride) => carry.ride = ride,
			(None, Some(ride)) => {
				self.carry = Some(SendBox::new(Carry {
					ride: Some(ride),
					..Default::default()
				}))
			}
			(None, None) => {}
		}
	}

	/// Whether the copy read lacks the frame read next, having shed it or started past it,
	/// rather than failing. Ordinals stand for frames only on a dense group, so only one
	/// boards a flight. A plain read of a compressed copy also loses a frame its inflated copy
	/// shed, which the decoder, already past it, cannot inflate again, and one past slices shed
	/// before it inflated them. A group handed out
	/// from a front recovers a frame its copy started past from a route instead. A copy the
	/// pool evicted, such as with a frame still arriving, lacks every frame from the reader's
	/// on, as if shed: the reader is owed the rest of the group, which a flight brings.
	pub(super) fn shed_next(&self) -> bool {
		let state = self.cursor.state.read();
		let index = self.cursor.index;
		if state.sparse() {
			return false;
		}
		if state.outcome.evicted() {
			return true;
		}
		if state.outcome.error().is_some() {
			return false;
		}
		if index < state.offset {
			return self.recover().is_none();
		}
		let raw = self.cursor.raw;
		!state.holds(index) || state.severed(index, raw) || state.plain(raw).is_some_and(|plain| plain.shed_past(index))
	}

	/// Whether reading from frame `index` can fetch the frames below where this copy starts:
	/// a front recovers them from a route, and a track's [`track::Requests`] handlers serve
	/// them as a flight. A failed or refused fetch fails the read.
	pub(crate) fn fetches_from(&self, index: u64) -> bool {
		let state = self.cursor.state.read();
		if index >= state.offset as u64 {
			return true;
		}
		if state.outcome.error().is_some() || state.sparse() {
			return false;
		}
		drop(state);
		self.recover().is_some() || self.cursor.cache.track().is_some_and(|track| track::flies(&track))
	}

	/// Start reads at frame `index`, even below the first frame this copy holds, which a read
	/// then fetches (see [`Self::fetches_from`]). A start below the cursor is ignored.
	#[cfg(feature = "async")]
	pub(crate) fn fetching_from(mut self, index: u64) -> Self {
		self.skip_to(index);
		self
	}

	/// Read the same frames from `copy` from here on, keeping this reader's place and cap.
	fn adopt_copy(&mut self, copy: Consumer) {
		let (index, end, raw) = (self.cursor.index, self.cursor.end, self.cursor.raw);
		// Another read may move the cursor while a frame read is parked on the old copy.
		Idle::disarm(&mut self.idle);
		// What the copy left behind showed of the group outlives it.
		let position = self.position();
		if let Some(closed) = self.carry.as_mut().and_then(|carry| carry.closed.as_mut())
			&& let Closed::Pending(at) = *closed
			&& let Some(shown) = self.cursor.state.read().shown_past(at, position)
		{
			*closed = Closed::Outrun(shown);
		}
		self.cursor = copy.cursor;
		self.cursor.index = index;
		self.cursor.at(index);
		self.cursor.end = end;
		self.cursor.raw = raw;
		drop_finishing(&mut self.carry);
		let filled = self.filled();
		if let Some(recover) = self.recover_mut() {
			recover.reads(filled);
		}
	}

	/// The frames this reader has yet to read from `index` on: up to its cap.
	pub(in crate::model) fn unread(&self, index: usize) -> Bounds {
		Bounds {
			start: index as u64,
			end: self.cursor.end.map(|end| end as u64),
		}
	}

	/// One past the last frame the copy read committed.
	pub(in crate::model) fn committed(&self) -> usize {
		self.cursor.state.read().committed()
	}

	fn poll_read_frame_copy<T>(
		&mut self,
		waiter: &kio::Waiter,
		take: impl Fn(&mut Prefetch) -> Option<T> + Copy,
	) -> Poll<Result<Option<T>>> {
		if self.expired {
			return Poll::Ready(Err(Error::Stream(StreamError::Old)));
		}
		let batch = if self.single { 1 } else { Prefetch::CAP };
		let res = self.cursor.poll_read_frame(waiter, batch, &mut self.stats, take);
		self.poll_expired_if_blocked(waiter, res)
	}

	/// Read the next frame (timestamp and payload) all at once.
	#[cfg(feature = "async")]
	pub async fn read_frame(&mut self) -> Result<Option<frame::Frame>> {
		self.check_deferred()?;
		// Without building a future or allocating a waker.
		if let Some(frame) = self.take_prefetched(Prefetch::pop) {
			return Ok(Some(frame));
		}
		kio::wait(|waiter| self.poll_read_frame(waiter)).await
	}

	/// The next frame from the prefetched batch, through `take`. A read parks only with its
	/// batch drained, so neither the drift budget, which judges only a read that would park,
	/// nor the idle gate, nor a route applies: one adopted onto a new copy starts empty.
	///
	/// The copy's own cap suffices here: a flight's rider still dropping frames holds no batch.
	fn take_prefetched<T>(&mut self, take: impl Fn(&mut Prefetch) -> Option<T>) -> Option<T> {
		if self.expired || self.cursor.capped() {
			return None;
		}
		let frame = take(&mut self.cursor.prefetch)?;
		self.cursor.refresh_if_stale();
		self.cursor.index += 1;
		Some(frame)
	}

	fn check_deferred(&mut self) -> Result<()> {
		if let Some(err) = self.carry.as_mut().and_then(|carry| carry.deferred.take()) {
			return Err(err);
		}
		Ok(())
	}

	/// Clear `out` and read up to `max` complete frames, returning as soon as any are ready.
	///
	/// With a positive limit, an empty success means end of group or range. A zero limit
	/// clears `out` without advancing or observing errors. If a read fails after some frames,
	/// those frames are returned first and the next read or end check reports the error.
	/// Moving the cursor or changing its range cap discards that pending report.
	/// Clones inherit terminal failures, but do not inherit a pending report.
	///
	/// The first poll clears the vector, so cancellation while waiting leaves it empty.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_read_batch(
		&mut self,
		waiter: &kio::Waiter,
		out: &mut Vec<frame::Frame>,
		max: usize,
	) -> Poll<Result<()>> {
		out.clear();
		match self.poll_drain(waiter, max, Self::poll_read_frame, |frame| out.push(frame)) {
			Poll::Ready(Err(err)) if !out.is_empty() => {
				self.carry.get_or_insert_default().deferred = Some(err);
				Poll::Ready(Ok(()))
			}
			res => res,
		}
	}

	/// Fill `out` with every frame that is ready, up to its capacity, without blocking.
	///
	/// This is a short read: it returns as soon as anything is ready rather than
	/// waiting for `out` to fill. A zero count means the group ended when the buffer
	/// has non-zero capacity.
	#[cfg(feature = "async")]
	#[cfg(any(test, feature = "_fuzz"))]
	pub(crate) fn poll_read_frames<const N: usize>(
		&mut self,
		waiter: &kio::Waiter,
		out: &mut frame::Buffer<N>,
	) -> Poll<Result<usize>> {
		out.clear();
		if out.capacity() == 0 {
			return Poll::Ready(Ok(0));
		}

		while !out.is_full() {
			match self.poll_read_frame(waiter) {
				Poll::Ready(Ok(Some(frame))) => out.push(frame).expect("buffer capacity checked"),
				Poll::Ready(Ok(None)) => break,
				Poll::Ready(Err(err)) => {
					if out.is_empty() {
						return Poll::Ready(Err(err));
					}
					break;
				}
				Poll::Pending if !out.is_empty() => break,
				Poll::Pending => return Poll::Pending,
			}
		}

		Poll::Ready(Ok(out.len()))
	}

	/// Fill `out` with every frame that is ready, blocking until a frame arrives or
	/// the group ends. Returns the current batch, empty only at the end of the group.
	#[cfg(feature = "async")]
	#[cfg(any(test, feature = "_fuzz"))]
	pub(crate) async fn read_frames<'a, const N: usize>(
		&mut self,
		out: &'a mut frame::Buffer<N>,
	) -> Result<&'a mut [frame::Frame]> {
		kio::wait(|waiter| self.poll_read_frames(waiter, out)).await?;
		Ok(out.filled_mut())
	}

	/// This cursor's next frame index once the group terminates, or this cursor reaches
	/// the end of its range.
	///
	/// This answers for the cursor, not the group: a reader that drained every frame gets the
	/// clean end even if the group was aborted afterwards to release its cache, while one that
	/// stopped short gets that abort. A prior [`Self::skip_to`] contributes to the index even
	/// though those frames were not read. Use [`Self::frame_count`] for the producer's total.
	///
	/// An error means the frames this cursor has yet to read are gone (evicted, cut, or
	/// failed upstream) and no route will continue them.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_finished(&mut self, waiter: &kio::Waiter) -> Poll<Result<u64>> {
		self.check_deferred()?;
		let res = match !self.resumes() {
			true => self.poll_finished_once(waiter),
			// A reader at the end of a copy that closed the group short reads on from the route
			// that replaced it, as a frame read does, so its end is that copy's.
			false => self
				.poll_resumed(waiter, Progress::End, |this, waiter| {
					this.poll_finished_once(waiter)
						.map(|res| res.map(|index| (!this.closed_short()).then_some(index)))
				})
				.map(|res| res.map(|index| index.unwrap_or(self.position() as u64))),
		};
		if let Poll::Ready(Ok(_)) = res {
			self.release_if_finished();
		}
		res
	}

	/// Like a frame read, a failed copy's end waits out a re-offer held for the group and
	/// reports the end of the copy that took it over (see [`Self::poll_successor`]), or of
	/// the flight that brings the frames the copy shed or lost.
	fn poll_finished_once(&mut self, waiter: &kio::Waiter) -> Poll<Result<u64>> {
		self.cursor.start_read();
		let mut boarded = false;
		loop {
			ready!(self.poll_boarding(waiter))?;
			let res = self.poll_finished_copy(waiter);
			if !matches!(res, Poll::Ready(Err(_))) {
				return res;
			}
			// Frames this reader already prefetched, and those a copy cut short of its cap
			// still holds up to the cut, are read before a successor is needed, so the end is
			// judged past them, without leaving them behind.
			let mut drained = self.cursor.index + self.cursor.prefetch.buffered().0 as usize;
			{
				let state = self.cursor.state.read();
				if let Some(cut) = state.cut()
					&& self.cursor.end.is_none_or(|end| end > cut)
					&& state.check_read(drained, self.cursor.raw).is_ok()
				{
					drained = drained.max(cut);
				}
			}
			if drained > self.cursor.index {
				return self.poll_finished_past(waiter, drained, res);
			}
			if !ready!(self.poll_successor(waiter))? && !self.board(&mut boarded) {
				return res;
			}
		}
	}

	/// This reader's end once it drained its prefetch up to `drained`: its cap's, if
	/// that comes first, else the end of the copy that continues it from there, judged on a
	/// copy of the reader so its cursor stays on the frames still to drain. `failed` is the
	/// copy's own answer, which stands without one.
	fn poll_finished_past(
		&mut self,
		waiter: &kio::Waiter,
		drained: usize,
		failed: Poll<Result<u64>>,
	) -> Poll<Result<u64>> {
		let index = self.position() as u64;
		if self.cursor.end.is_some_and(|end| drained >= end) {
			return Poll::Ready(Ok(index));
		}
		let kept = self.carry.as_mut().and_then(|carry| carry.finishing.take());
		let mut next = match kept {
			// It hands over to a later copy itself, should it fail too. A cap or mode changed
			// since asks again: the copy kept may not cover the new range.
			Some((at, next))
				if at == drained && next.cursor.end == self.cursor.end && next.cursor.raw == self.cursor.raw =>
			{
				next
			}
			_ => {
				let copy = ready!(self.poll_successor_at(waiter, drained))?;
				let mut next = self.clone();
				next.cursor.index = drained;
				next.cursor.at(drained);
				match copy {
					Some(copy) => {
						next.adopt_copy(copy);
						next.cursor.index = drained;
						next.cursor.at(drained);
					}
					// Nothing replaced the copy, so the frames past the prefetch come on a
					// flight, as they would for the reader once it drains that far.
					None if next.board(&mut false) => {}
					None => return failed,
				}
				next
			}
		};
		match next.poll_finished_once(waiter) {
			Poll::Ready(res) => {
				// The failed copy holds no end, so the copy that answered releases the demand.
				if res.is_ok() {
					next.release_if_finished();
				}
				Poll::Ready(res.map(|_| index))
			}
			Poll::Pending => {
				// Dropped, it would leave the copy unwanted, and a fetch could abandon it.
				self.carry.get_or_insert_default().finishing = Some((drained, next));
				match self.poll_expiry(waiter, true) {
					true => Poll::Ready(Err(Error::Stream(StreamError::Old))),
					false => Poll::Pending,
				}
			}
		}
	}

	fn poll_finished_copy(&mut self, waiter: &kio::Waiter) -> Poll<Result<u64>> {
		if self.expired {
			return Poll::Ready(Err(Error::Stream(StreamError::Old)));
		}
		let index = self.cursor.index;
		// Where the reader stands, past the frames a compressed flight it boarded still
		// inflates from frame 0 and drops.
		let position = self.position() as u64;
		// Reads end cleanly at the range's end, whatever becomes of the frames past it.
		if self.capped() {
			return Poll::Ready(Ok(position));
		}
		let (raw, end) = (self.cursor.raw, self.cursor.end);
		// Frames already prefetched are this cursor's whatever the group sheds since, so
		// only the first one past them can be evicted.
		let mut unread = index + self.cursor.prefetch.buffered().0 as usize;
		// The frames below where this copy starts come from a flight, and the group ends
		// where this copy does.
		let offset = self.cursor.state.read().offset;
		if unread < offset && self.recover().is_none() && self.fetches_from(unread as u64) {
			unread = offset;
		}
		let res = self
			.cursor
			.poll(waiter, |state| state.poll_end(index, unread, raw, end))
			.map(|res| res.map(|()| position));
		self.poll_expired_if_blocked(waiter, res)
	}
}

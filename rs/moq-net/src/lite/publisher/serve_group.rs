use super::*;

/// A batch of frames read for egress, each with what the wire needs beside it.
pub(super) type Objects = arrayvec::ArrayVec<frame::Object, 8>;

/// Buffer the per-frame timing prefix when the track advertises a timescale: a timestamp
/// delta, which lite-07's frame 0 omits. With `None` the field is omitted entirely, saving
/// the bytes on tracks where timing isn't meaningful (catalogs, control channels, IETF
/// transport).
///
/// `clock` carries the running baseline: the group's start on lite-07, else 0. The
/// model layer (`group::Producer::create_frame`) already converted a timed frame into
/// the track timescale, so its raw value goes straight onto the wire. Mirrors the
/// decode in the subscriber's `run_group`.
pub(super) fn buffer_frame_info<W: crate::transport::poll::SendStream>(
	writer: &mut Writer<W, Version>,
	version: Version,
	timestamp: crate::Timestamp,
	body: Body,
	stamp: Option<Stamp>,
	clock: &mut lite::Clock,
) -> Result<(), Error> {
	let (size, inflated, payload) = match body {
		Body::Payload { size, inflated } => (size, inflated, true),
		Body::Meta { size } => (size, None, false),
	};
	// Lite-07 leads with the size plus one, leaving 0 for GROUP_END.
	let length_first = version.has_length_first();
	if length_first {
		let length = size
			.checked_add(1)
			.ok_or(Error::BoundsExceeded(crate::coding::BoundsExceeded))?;
		writer.buffer_varint(length)?;
	}
	if let Some(stamp) = stamp
		&& let Some(delta) = clock.encode_delta(stamp.wire(timestamp)?)?
	{
		writer.buffer_varint(delta)?;
	}
	// Only a compressed group read in its stored form has one, and only on lite-07.
	if let Some(inflated) = inflated {
		writer.buffer_varint(inflated)?;
	}
	if !length_first {
		writer.buffer_varint(size)?;
	}
	// A metadata header delivers no frame: only a payload counts toward the delivered frames.
	if payload {
		writer.frame(size, Some(timestamp));
	}
	Ok(())
}

/// What follows a FRAME's header on a Group Stream.
#[derive(Clone, Copy, Debug)]
pub(super) enum Body {
	/// The payload of `size` bytes, after its `Inflated Size` when the group goes out
	/// compressed (lite-07).
	Payload { size: u64, inflated: Option<u64> },
	/// Nothing: a metadata subscription's FRAME is its header alone, its `Payload Length`
	/// naming the frame's plain size, so a compressed frame is never inflated to send it.
	Meta { size: u64 },
}

impl Body {
	/// What follows the header of a frame of `size` stored bytes, `inflated` once plain.
	pub(super) fn new(meta: bool, size: u64, inflated: Option<u64>) -> Self {
		match meta {
			true => Self::Meta {
				size: inflated.unwrap_or(size),
			},
			false => Self::Payload { size, inflated },
		}
	}
}

/// How a lite hop stamps a track's frames and a datagram track's datagrams.
#[derive(Clone, Copy, Debug)]
pub(super) struct Stamp {
	/// The wire timescale TRACK_INFO declared (see [`Version::wire_timescale`]), or `None` on
	/// a scale-less lite-07 track, whose timestamps go out as bare numbers.
	pub(super) timescale: Option<crate::Timescale>,
}

impl Stamp {
	/// How `version` stamps a track's frames with `timescale`, or `None` when they carry no
	/// timestamps: before lite-05, and on a scale-less lite-07 track, whose frames each take
	/// their group's start. Lite-05/06 declare milliseconds for a scale-less track.
	pub(super) fn new(version: Version, timescale: Option<crate::Timescale>) -> Option<Self> {
		match version.has_track_stream() {
			true => version.wire_timescale(timescale).map(|timescale| Self {
				timescale: Some(timescale),
			}),
			false => None,
		}
	}

	/// A frame or datagram's `timestamp` as its raw wire value. A scale-less track's carries no
	/// time: on lite-05/06, which declare it milliseconds, it goes out as 0, since a wide key
	/// would overflow a zigzag delta and receivers drop it; a lite-07 datagram's goes out bare.
	pub(super) fn wire(self, timestamp: crate::Timestamp) -> Result<u64, Error> {
		if timestamp.scale().is_none() {
			return Ok(match self.timescale {
				Some(_) => 0,
				None => timestamp.value(),
			});
		}
		// A timed timestamp on a track declared scale-less: the model never writes one.
		let timescale = self.timescale.ok_or(Error::Stream(StreamError::TimestampMismatch))?;
		timestamp
			.convert(timescale)
			.map(|time| time.value())
			.map_err(|_| Error::BoundsExceeded(crate::coding::BoundsExceeded))
	}
}

/// Where a group stream is ranked.
pub(super) enum Rank {
	/// In the subscription's send group, by its key in the subscription's order.
	Group,
	/// In the session-wide queue, on a transport without send groups.
	Queue(PriorityHandle),
}

/// Why to stop writing `group` while the transport parks it: the subscription's budget gave
/// it up, or the frames this cursor has yet to read are gone with no route to continue them.
/// A clean finish is no reason.
///
/// Waking on every frame written to a parked group costs what a reader parked at the live
/// edge already pays: each of its pending reads judges the budget too.
pub(super) fn poll_given_up(group: &mut group::Consumer, waiter: &kio::Waiter) -> Option<Error> {
	if group.poll_expired(waiter) {
		return Some(Error::Stream(StreamError::Old));
	}
	match group.poll_finished(waiter) {
		Poll::Ready(Err(err)) => Some(err),
		_ => None,
	}
}

/// The frame group `key` stops before among `stops` once it moved from `end`, registering
/// `waiter` until it does.
pub(super) fn poll_stop(
	stops: &kio::Consumer<Vec<(u64, u64)>>,
	key: u64,
	end: Option<u64>,
	waiter: &kio::Waiter,
) -> Poll<Option<u64>> {
	match stops.poll(waiter, |stops| match end_of(stops, key) {
		moved if moved != end => Poll::Ready(moved),
		_ => Poll::Pending,
	}) {
		Poll::Ready(Ok(end)) => Poll::Ready(end),
		_ => Poll::Pending,
	}
}

/// Whether a lite-07 stream of `group` reached its Position End before its next frame,
/// `unsent` frames of the batch read behind the cursor. A group already settled at or
/// before `next` still proceeds so `buffer_group_end` emits GROUP_END.
pub(super) fn stopped(version: Version, end: Option<u64>, group: &group::Consumer, unsent: usize) -> bool {
	let Some(end) = end.filter(|_| version.has_ranges()) else {
		return false;
	};
	let next = group.index() - unsent as u64;
	next >= end && group.settled_frames().is_none_or(|frames| frames as u64 > next)
}

/// Buffer GROUP_END once a lite-07 stream without the `ietf` extension's object records read
/// `group` to the end of a finished group: a `Payload Length` of 0, then the group's
/// exclusive end, counted from the highest timestamp `clock` carried. Returns the end when it
/// did, so the FIN follows it; otherwise the FIN alone says the group closed.
pub(super) fn buffer_group_end<W: crate::transport::poll::SendStream>(
	writer: &mut Writer<W, Version>,
	version: Version,
	records: bool,
	group: &group::Consumer,
	clock: &lite::Clock,
) -> Result<Option<u64>, Error> {
	if !version.has_group_end() || records {
		return Ok(None);
	}
	let Some(end) = group.end().filter(|_| group.index() >= group.frame_count() as u64) else {
		return Ok(None);
	};
	// A stream from frame 0 ends after one frame at least: a group starts at its first frame.
	if group.index() == 0 {
		return Ok(None);
	}
	// A group never ends below a frame of its own (see `group::Producer::finish_at`).
	let delta = clock
		.end_delta(end)
		.ok_or(Error::Stream(StreamError::TimestampMismatch))?;
	writer.buffer_varint(0)?;
	writer.buffer_varint(delta)?;
	Ok(Some(end))
}

/// Serves one group on its own unidirectional stream: the header, then every
/// frame, applying queue and SUBSCRIBE_UPDATE priority changes as they land.
///
/// Boxed once it is built, holding its frame batch in the same allocation: it moves from
/// waiting for credit to serving, and into and out of its task slot, for every group.
pub(super) struct GroupServe {
	ctx: GroupContext,
	rank: Rank,
	/// Its place in line for the peer's stream credit while it waits to open.
	open: crate::transport::open::Open,
	group: group::Consumer,
	pub(super) key: u64,
	frame_start: u64,
	/// The frame a range ending partway through the group stops it before, if any. Lite-06
	/// keeps the one it opened with and FINs there, so its FIN cannot end the group. Lite-07
	/// follows [`GroupOutcomes::stops`] and parks there with the stream open, for an update
	/// that moves the end to send the rest on it.
	end: Option<u64>,
	/// Lite-07: the subscription's frame ends, followed while the stream serves.
	stops: kio::Consumer<Vec<(u64, u64)>>,
	/// The times the stream carried, which each FRAME's delta and GROUP_END count from.
	clock: lite::Clock,
	/// Lite-07: the live ranges covering the group, as it opened or an update last moved them.
	pub(super) members: kio::Shared<Membership>,
	pub(super) covers: Arc<[Steering]>,
	/// The widest budget among `covers` the group is known to have aged past.
	aged: Option<Duration>,
	/// The priority and order the stream is ranked at; see [`Steer::serving`].
	pub(super) policy: lite::Policy,
	state: GroupState,
	/// The frame streamed chunk by chunk, before the next batch.
	frame: Option<frame::Consumer>,
	/// The frames read at once, written from `batch_pos` on.
	batch: Objects,
	batch_pos: usize,
	// A long cached group drains a slice per poll, so its siblings still run.
	budget: kio::coop::Budget,
	/// Bills the group's payload as each stream delivers it.
	meter: crate::stats::Meter,
	/// Lite-07: tells the subscriptions sharing the group how its stream goes.
	claim: Option<Claim>,
	/// Another subscription's copy of the group, which carries it on once this one's stops short.
	spare: Option<group::Consumer>,
	/// Frames the group handed out ahead of the next read, as a spare takes over.
	next: Option<(frame::Header, Option<frame::Consumer>)>,
	/// The bytes read of [`Self::frame`], with its size as it was announced.
	read: (u64, u64),
	/// The next frame a spare reads, or the one it is reading, went out up to here already, its
	/// header included.
	resume: Option<u64>,
}

pub(super) enum GroupState {
	/// Waiting for stream credit on the subscription's session handle.
	Open,
	/// Streaming frames: the write buffer drains first, then the pending chunk,
	/// then the pending frame, then the next frame.
	Serve {
		writer: Writer<crate::transport::boxed::SendStream, Version>,
		chunk: Option<crate::frame::Payload>,
		/// The `ietf` extension's object records, when negotiated and the track carries them.
		records: Option<lite::ietf::Records>,
		ending: Ending,
	},
	/// Every frame is written and the FIN sent: wait for the acknowledgement so a late
	/// cancel or expiry can still reset the stream.
	Closed {
		closing: CancelUnacked<crate::transport::boxed::SendStream, Version>,
		/// The End its GROUP_END told, if any.
		ended: Option<u64>,
	},
	/// Finished, or failed in a way the control stream names in a drop.
	Done,
	/// Lite-07: failed as [`Self::Done`], but after its GROUP_END went out, which a reset may lose
	/// with the header.
	Cut,
	/// Lite-07: failed, but the stream still accounts for its group (see `accounts`), so no
	/// drop names it.
	Accounted,
}

impl GroupState {
	fn set_priority(&mut self, priority: i64) {
		match self {
			Self::Serve { writer, .. } => writer.set_priority(priority),
			Self::Closed { closing, .. } => closing.set_priority(priority),
			_ => {}
		}
	}

	fn set_group(&mut self, group: &GroupOf<Transport>) {
		match self {
			Self::Serve { writer, .. } => writer.set_group(group),
			Self::Closed { closing, .. } => closing.set_group(group),
			_ => {}
		}
	}
}

/// Why a serving Group Stream stopped sending.
enum Step {
	/// It is over, whole or not.
	Ended(Result<(), Error>),
	/// The group's copy has nothing to send yet, or failed.
	Stalled(Option<Error>),
}

/// How a serving Group Stream ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Ending {
	/// With the group: a FIN once its frames run out, after a GROUP_END on lite-07 if it
	/// finished whole.
	Group,
	/// Lite-07: the GROUP_END is buffered for this End, so the FIN follows once it flushes.
	Whole(u64),
}

impl GroupServe {
	/// Whether it holds a stream still sending, which a higher-ranked group may take over.
	pub(super) fn serving(&self) -> bool {
		matches!(self.state, GroupState::Serve { .. })
	}
	pub(super) fn new(
		ctx: GroupContext,
		key: u64,
		frame_start: u64,
		end: Option<u64>,
		rank: Rank,
		group: group::Consumer,
		claim: Option<Claim>,
	) -> Self {
		// A lite-07 peer receives a compressed group as stored, others inflated.
		let mut group = match ctx.version.has_compression() {
			true => group.compressed(),
			false => group,
		};
		let meter = group.delegate();
		let clock = lite::Clock::new(ctx.version, key, frame_start);
		let stops = ctx.outcomes.stops.consume();
		let policy = ctx.steer_seen.whole();
		Self {
			ctx,
			rank,
			open: Default::default(),
			group,
			clock,
			members: Default::default(),
			covers: Default::default(),
			aged: None,
			policy,
			key,
			frame_start,
			end,
			stops,
			state: GroupState::Open,
			frame: None,
			batch: Objects::new(),
			batch_pos: 0,
			budget: kio::coop::Budget::new(32),
			meter,
			claim,
			spare: None,
			next: None,
			read: (0, 0),
			resume: None,
		}
	}

	/// Whether another subscription counts on its stream.
	pub(super) fn wanted(&self) -> bool {
		self.claim.as_ref().is_some_and(Claim::wanted)
	}

	/// The peer received the whole stream.
	fn settle_sent(&mut self) {
		if let Some(claim) = self.claim.take() {
			claim.sent(self.group.end());
		}
	}

	/// Carry the group on from a later subscription's copy once it has more of it than this one,
	/// or at once when this one `failed`. Returns whether the copy took over.
	///
	/// A route moves off a node because it stopped, so its copy may never bring the rest.
	fn poll_spare(&mut self, failed: bool, waiter: &kio::Waiter) -> bool {
		let Some(claim) = &self.claim else {
			return false;
		};
		// A frame cut short is read again from its start, past the bytes that went out.
		let cut = self.resume.or_else(|| self.frame.as_ref().map(|_| self.read.0));
		let unsent = self.batch.len().saturating_sub(self.batch_pos)
			+ usize::from(self.frame.is_some())
			+ usize::from(self.next.is_some());
		let next = self.group.index() - unsent as u64;
		if self.spare.is_none()
			&& let Poll::Ready(spare) = claim.poll_spare(waiter)
		{
			let mut spare = match self.ctx.version.has_compression() {
				true => spare.compressed(),
				false => spare,
			};
			// The stream bills its own bytes.
			drop(spare.delegate());
			self.spare = Some(spare).filter(|spare| spare.stored_compressed() == self.group.stored_compressed());
		}
		let Some(spare) = &mut self.spare else {
			return false;
		};
		spare.skip_to(next);
		let read = match self.ctx.meta {
			true => (spare.poll_next_header(waiter)).map_ok(|header| header.map(|header| (header, None))),
			false => (spare.poll_next_frame(waiter)).map_ok(|frame| frame.map(|frame| (frame.header(), Some(frame)))),
		};
		match read {
			Poll::Ready(Ok(read)) => self.next = read,
			Poll::Ready(Err(_)) => {
				self.spare = None;
				return false;
			}
			Poll::Pending if !failed => return false,
			Poll::Pending => {}
		}
		tracing::debug!(key = self.key, next, "carrying the group on from another subscription");
		self.group = self.spare.take().expect("read above");
		self.frame = None;
		self.batch.clear();
		self.batch_pos = 0;
		self.resume = cut;
		true
	}

	/// Follow both the subscription and this stream's own policy frontier.
	fn poll_steer(
		ctx: &mut GroupContext,
		members: &kio::Shared<Membership>,
		covers: &mut Arc<[Steering]>,
		waiter: &kio::Waiter,
	) {
		while let Poll::Ready(current) = members.poll(waiter, |value| {
			if Arc::ptr_eq(&value.frontier, covers) {
				Poll::Pending
			} else {
				Poll::Ready(())
			}
		}) {
			*covers = current.frontier.clone();
		}
		loop {
			let seen = &ctx.steer_seen;
			let Poll::Ready(Ok(value)) = ctx.steer.poll(waiter, |value| match **value != *seen {
				true => Poll::Ready((**value).clone()),
				false => Poll::Pending,
			}) else {
				return;
			};
			ctx.steer_seen = value;
		}
	}

	/// This, ranked by the policies of `covers`, the live ranges covering its group.
	pub(super) fn covered_by(mut self: Box<Self>, members: Membership) -> Box<Self> {
		self.policy = self.ctx.steer_seen.serving(&members.frontier, None).0;
		self.covers = members.frontier.clone();
		*self.members.lock() = members;
		self
	}

	/// Give up its place in line for stream credit, never having opened a stream, so its group
	/// goes back to the cache.
	pub(super) fn give_way(self: Box<Self>) {
		debug_assert!(
			matches!(self.state, GroupState::Open),
			"only a group waiting for credit gives way"
		);
	}

	/// Where its stream ranks against the subscription's others: by priority, then by its key
	/// in that priority's order. Which cached group may take its place is the track's to rank:
	/// see [`track::Subscriber::poll_recv_group_above`].
	pub(super) fn rank(&self) -> (i8, i64) {
		(
			self.policy.priority,
			crate::priority::in_group(self.key, self.frame_start, self.policy.order),
		)
	}

	/// Count opened streams for the scheduling tests.
	fn settle_open(&mut self, _opened: bool) {
		#[cfg(test)]
		if _opened {
			self.ctx.outcomes.opened.fetch_add(1, Ordering::Relaxed);
		}
	}

	/// Take in the policy the group goes out at now, as a retune or its aging moves it,
	/// returning whether that moved where it ranks.
	pub(super) fn poll_rank(&mut self, waiter: &kio::Waiter) -> bool {
		let ranked = self.rank();
		Self::poll_steer(&mut self.ctx, &self.members, &mut self.covers, waiter);
		let policy = poll_policy(&self.ctx.steer_seen, &self.covers, &mut self.aged, &self.group, waiter);
		if let Rank::Queue(handle) = &mut self.rank
			&& policy != self.policy
		{
			handle.steer(policy.priority, policy.order);
		}
		self.policy = policy;
		self.rank() != ranked
	}

	/// Wait for stream credit, then write the group header, leaving the machine serving.
	/// Gives up once the group can no longer be sent, so a parked group never spends the
	/// credit it was waiting for on a reset.
	pub(super) fn poll_open(
		&mut self,
		session: &mut Transport,
		group: Option<&GroupOf<Transport>>,
		waiter: &kio::Waiter,
	) -> Poll<Result<(), Error>> {
		if !matches!(self.state, GroupState::Open) {
			return Poll::Ready(Ok(()));
		}
		if let Some(err) = poll_given_up(&mut self.group, waiter) {
			self.settle_open(false);
			self.state = GroupState::Done;
			return Poll::Ready(Err(err));
		}
		// A retune while it waits moves where it ranks, which may let it preempt a stream.
		self.poll_rank(waiter);
		let policy = self.policy;
		// A lite-07 stream opens in the send group of its own priority.
		let joined = match (&self.rank, &self.ctx.groups) {
			(Rank::Group, Some(groups)) => groups.at(policy.priority),
			_ => None,
		};
		let options = match &mut self.rank {
			Rank::Group => SendOptions {
				group: joined.as_ref().or(group),
				priority: crate::priority::in_group(self.key, self.frame_start, policy.order),
			},
			Rank::Queue(handle) => SendOptions {
				group: None,
				priority: PriorityHandle::send_order_of(handle.watch(waiter)).into(),
			},
		};
		// A higher-priority open waiting for credit can reset this stream: the reader fell too
		// far behind the publisher's streams. Like any reset, it accounts for the group or the
		// control stream drops it (see `accounts`).
		let preempt = self.ctx.version.encode_stream_code(&StreamError::TooFarBehind);
		let stream = match ready!(session.poll_open_group(&mut self.open, waiter, options, preempt)) {
			Ok(stream) => stream,
			Err(err) => {
				self.settle_open(false);
				self.state = GroupState::Done;
				return Poll::Ready(Err(Error::from_transport(err)));
			}
		};
		self.settle_open(true);
		let mut writer = Writer::new(stream, self.ctx.version);
		writer.bill(self.meter.clone());

		let msg = lite::Group {
			subscribe: self.ctx.id,
			key: self.key,
			frame_start: self.frame_start,
		};
		let header = writer.buffer(&lite::DataType::Group).and_then(|()| writer.buffer(&msg));
		let records = match header {
			Ok(()) => self.ctx.object_records.then(lite::ietf::Records::default),
			Err(err) => {
				// The header wrote nothing, so the group-stream reset has nothing to pin
				// it to this subscription. The run loop reads the slot and resets the
				// subscribe stream instead.
				self.ctx.note_unencodable(&err);
				self.state = GroupState::Done;
				writer.abort(&err);
				return Poll::Ready(Err(err));
			}
		};
		self.state = GroupState::Serve {
			writer,
			chunk: None,
			records,
			ending: Ending::Group,
		};
		Poll::Ready(Ok(()))
	}

	/// Serve the group, aborting the stream with the real reason (Old, Lagged,
	/// Evicted, ...) on failure so the subscriber can tell a truncated group from
	/// a routine cancel. Without this the Writer's Drop fallback would report
	/// every failure as Cancel.
	pub(super) fn poll_serve(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		let res = self.poll_serving(waiter);
		// Parked, perhaps right after writing a frame: an acknowledgement then wakes this to
		// bill it, rather than the next frame or the stream's end.
		if res.is_pending()
			&& let GroupState::Serve { writer, .. } = &mut self.state
		{
			writer.poll_settle(waiter);
		}
		res
	}

	fn poll_serving(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		loop {
			// Queue and SUBSCRIBE_UPDATE priority changes apply on every pass, whatever
			// the stream is blocked on, including a FIN awaiting its acknowledgement
			// (the transport still schedules its retransmissions). The rank is re-read
			// as a send order when handled, since the two conventions are inverted.
			if matches!(self.state, GroupState::Serve { .. } | GroupState::Closed { .. }) {
				if let Rank::Queue(handle) = &mut self.rank {
					while let Poll::Ready(rank) = handle.poll_next(waiter) {
						self.state.set_priority(PriorityHandle::send_order_of(rank).into());
					}
				}
				// A dropped producer just disables this arm, like the queue arm above.
				Self::poll_steer(&mut self.ctx, &self.members, &mut self.covers, waiter);
				// Before lite-07 the run loop moves the send group itself, and a stream only
				// follows the order. A lite-07 group's policy also falls as it ages past the
				// ranges ranked above, moving it to the send group of its new priority.
				let policy = poll_policy(&self.ctx.steer_seen, &self.covers, &mut self.aged, &self.group, waiter);
				if policy != self.policy {
					let priority = match &mut self.rank {
						Rank::Group => {
							if policy.priority != self.policy.priority
								&& let Some(group) =
									self.ctx.groups.as_ref().and_then(|groups| groups.at(policy.priority))
							{
								self.state.set_group(&group);
							}
							crate::priority::in_group(self.key, self.frame_start, policy.order)
						}
						Rank::Queue(handle) => {
							PriorityHandle::send_order_of(handle.steer(policy.priority, policy.order)).into()
						}
					};
					self.state.set_priority(priority);
					self.policy = policy;
				}
				// Lite-07: an update moved where a range ends partway through this group.
				if matches!(self.state, GroupState::Serve { .. })
					&& self.ctx.version.has_ranges()
					&& let Poll::Ready(end) = poll_stop(&self.stops, self.key, self.end, waiter)
				{
					self.end = end;
				}
			}

			match &mut self.state {
				GroupState::Open => unreachable!("the subscription opens a group before scheduling it"),
				GroupState::Serve {
					writer,
					chunk,
					records,
					ending,
				} => {
					let step = 'serve: {
						let (frame, batch, batch_pos) = (&mut self.frame, &mut self.batch, &mut self.batch_pos);
						// Its request ended, and no other subscription counts on it.
						if let Some(claim) = &self.claim
							&& claim.poll_unwanted(waiter).is_ready()
						{
							break 'serve Step::Ended(Err(Error::Stream(StreamError::Cancel)));
						}
						// The stream closing first cancels the group, or fails it with the reason
						// it was reset for.
						if let Poll::Ready(closed) = writer.poll_closed(waiter) {
							break 'serve Step::Ended(Err(closed.err().unwrap_or(Error::Stream(StreamError::Cancel))));
						}
						loop {
							ready!(self.budget.poll_yield(waiter));
							// Take an available first chunk before flushing its header. When the
							// payload stalls, the header must still reach the peer.
							if chunk.is_none()
								&& let Some(pending) = frame
							{
								match pending.poll_read_chunk(waiter) {
									Poll::Ready(Ok(Some(mut next))) => {
										let from = self.read.0;
										self.read.0 += next.len() as u64;
										if let Some(sent) = self.resume {
											let skip =
												next.len().min(usize::try_from(sent - from).unwrap_or(usize::MAX));
											bytes::Buf::advance(&mut next, skip);
											self.resume = self.resume.filter(|sent| *sent > self.read.0);
										}
										if next.is_empty() {
											continue;
										}
										*chunk = Some(next.into());
									}
									Poll::Ready(Ok(None)) => {
										*frame = None;
										self.resume = None;
									}
									Poll::Ready(Err(err)) => break 'serve Step::Stalled(Some(err)),
									Poll::Pending => {}
								}
							}
							if chunk.is_none() {
								match writer.poll_flush(waiter) {
									// The first flush is the header alone: nothing else is buffered before it.
									Poll::Ready(Ok(())) if !writer.held() && self.ctx.reliable_reset => writer.hold(),
									Poll::Ready(Ok(())) => {}
									Poll::Ready(Err(err)) => break 'serve Step::Ended(Err(err)),
									// Parking on the transport is the one stall the group cursor cannot
									// see, and the only place a served group applies the drift budget:
									// flow control must not pin a stream that has gone stale, or one
									// whose unread rest the cache evicted.
									Poll::Pending => {
										if let Some(err) = poll_given_up(&mut self.group, waiter) {
											break 'serve Step::Stalled(Some(err));
										}
										return Poll::Pending;
									}
								}
							}
							if let Some(records) = records {
								match records.poll_state(writer, &mut self.group, self.end.is_some(), waiter) {
									Poll::Ready(Ok(())) => {}
									Poll::Ready(Err(err)) => break 'serve Step::Ended(Err(err)),
									Poll::Pending => return Poll::Pending,
								}
							}
							if let Some(pending) = chunk {
								match writer.poll_write(waiter, pending) {
									Poll::Ready(Ok(_)) => {
										if !bytes::Buf::has_remaining(pending) {
											*chunk = None;
										}
									}
									Poll::Ready(Err(err)) => break 'serve Step::Ended(Err(err)),
									// Parking on the transport is the one stall the group cursor cannot
									// see, and the only place a served group applies the drift budget:
									// flow control must not pin a stream that has gone stale, or one
									// whose unread rest the cache evicted.
									Poll::Pending => {
										if let Some(err) = poll_given_up(&mut self.group, waiter) {
											break 'serve Step::Stalled(Some(err));
										}
										return Poll::Pending;
									}
								}
							} else if frame.is_some() {
								break 'serve Step::Stalled(None);
							} else if matches!(*ending, Ending::Whole(_)) {
								// Everything flushed after the GROUP_END.
								break 'serve Step::Ended(Ok(()));
							} else if stopped(
								self.ctx.version,
								self.end,
								&self.group,
								batch.len().saturating_sub(*batch_pos),
							) && !self.claim.as_ref().is_some_and(Claim::wanted)
							{
								// Reached a lite-07 Position End: finish cleanly with bare FIN
								// (no GROUP_END, since this is a slice rather than the whole group).
								if let Some(claim) = &mut self.claim {
									claim.cut();
									// A subscriber yet to learn that ended reads a FIN as the whole group.
									if claim.outlived() {
										break 'serve Step::Ended(Err(Error::Stream(StreamError::Cancel)));
									}
								}
								break 'serve Step::Ended(Ok(()));
							} else if *batch_pos < batch.len() {
								let index = self.group.index() - batch.len() as u64 + *batch_pos as u64;
								let batched = &mut batch[*batch_pos];
								if let Some(fields) = &batched.fields
									&& let Err(err) = crate::ietf::flate::egress_object(
										&fields.properties,
										self.group.ietf(),
										self.ctx.version.has_compression(),
									) {
									break 'serve Step::Ended(Err(err));
								}
								let buffered = records
									.as_mut()
									.map_or(Ok(()), |records| {
										records.frame(writer, index, batched.fields.as_deref())
									})
									.and_then(|()| {
										buffer_frame_info(
											writer,
											self.ctx.version,
											batched.frame.timestamp,
											Body::new(false, batched.frame.payload.len() as u64, batched.inflated),
											self.ctx.stamp,
											&mut self.clock,
										)
									});
								if let Err(err) = buffered {
									break 'serve Step::Ended(Err(err));
								}
								let payload = std::mem::take(&mut batched.frame.payload);
								if !payload.is_empty() {
									*chunk = Some(payload);
								}
								*batch_pos += 1;
								self.group.keep_alive();
							} else {
								// A header may be ready while the payload cursor is blocked on a
								// DEFLATE slice. Only let a payload read judge that stall.
								// So does a spare, which may have to start inside a frame.
								let single = self.ctx.meta || self.next.is_some() || self.resume.is_some();
								let batched = if single {
									Poll::Pending
								} else {
									self.group.poll_read_objects(waiter, batch)
								};
								match batched {
									Poll::Ready(Ok(count)) if count > 0 => {
										*batch_pos = 0;
										continue;
									}
									// Taken, so the next pass finishes once the record flushed.
									Poll::Ready(Ok(_)) => match records.take() {
										Some(mut records) => {
											match records.end(writer, &self.group, &mut self.clock, self.ctx.meta) {
												Ok(()) => continue,
												Err(err) => break 'serve Step::Ended(Err(err)),
											}
										}
										None => {
											match buffer_group_end(
												writer,
												self.ctx.version,
												self.ctx.object_records,
												&self.group,
												&self.clock,
											) {
												Ok(Some(end)) => {
													self.ctx.outcomes.whole(self.key, end);
													*ending = Ending::Whole(end);
													continue;
												}
												Ok(None) => break 'serve Step::Ended(Ok(())),
												Err(err) => break 'serve Step::Ended(Err(err)),
											}
										}
									},
									Poll::Ready(Err(err)) => break 'serve Step::Stalled(Some(err)),
									Poll::Pending if !single && !self.group.saw_partial() => {
										break 'serve Step::Stalled(None);
									}
									Poll::Pending => {}
								}

								let next = if let Some(next) = self.next.take() {
									Poll::Ready(Ok(Some(next)))
								} else if self.ctx.meta {
									self.group
										.poll_next_header(waiter)
										.map_ok(|header| header.map(|header| (header, None)))
								} else {
									self.group
										.poll_next_frame(waiter)
										.map_ok(|frame| frame.map(|frame| (frame.header(), Some(frame))))
								};
								match next {
									// Its header went out with the copy that stopped inside it.
									Poll::Ready(Ok(Some((header, payload)))) if self.resume.is_some() => {
										if header.info.size != self.read.1 {
											break 'serve Step::Ended(Err(Error::Lagged));
										}
										self.read.0 = 0;
										self.resume = self.resume.filter(|sent| *sent > 0);
										*frame = payload;
									}
									Poll::Ready(Ok(Some((header, payload)))) => {
										let index = self.group.index() - 1;
										if let Some(fields) = &header.fields
											&& let Err(err) = crate::ietf::flate::egress_object(
												&fields.properties,
												self.group.ietf(),
												self.ctx.version.has_compression(),
											) {
											break 'serve Step::Ended(Err(err));
										}
										let buffered = records
											.as_mut()
											.map_or(Ok(()), |records| {
												records.frame(writer, index, header.fields.as_deref())
											})
											.and_then(|()| {
												buffer_frame_info(
													writer,
													self.ctx.version,
													header.info.timestamp,
													Body::new(self.ctx.meta, header.info.size, header.inflated),
													self.ctx.stamp,
													&mut self.clock,
												)
											});
										if let Err(err) = buffered {
											break 'serve Step::Ended(Err(err));
										}
										self.read = (0, header.info.size);
										*frame = payload;
									}
									Poll::Ready(Ok(None)) => match records.take() {
										Some(mut records) => {
											match records.end(writer, &self.group, &mut self.clock, self.ctx.meta) {
												Ok(()) => continue,
												Err(err) => break 'serve Step::Ended(Err(err)),
											}
										}
										None => {
											match buffer_group_end(
												writer,
												self.ctx.version,
												self.ctx.object_records,
												&self.group,
												&self.clock,
											) {
												Ok(Some(end)) => {
													self.ctx.outcomes.whole(self.key, end);
													*ending = Ending::Whole(end);
													continue;
												}
												Ok(None) => break 'serve Step::Ended(Ok(())),
												Err(err) => break 'serve Step::Ended(Err(err)),
											}
										}
									},
									Poll::Ready(Err(err)) => break 'serve Step::Stalled(Some(err)),
									Poll::Pending => break 'serve Step::Stalled(None),
								}
							}
						}
					};
					let outcome = match step {
						Step::Ended(outcome) => outcome,
						Step::Stalled(failed) => {
							if self.poll_spare(failed.is_some(), waiter) {
								continue;
							}
							match failed {
								Some(err) => Err(err),
								None => return Poll::Pending,
							}
						}
					};

					// Let go of what it read but never wrote, while the stream may live on.
					self.frame = None;
					self.batch.clear();
					let GroupState::Serve { mut writer, ending, .. } =
						std::mem::replace(&mut self.state, GroupState::Done)
					else {
						unreachable!()
					};
					let ended = match ending {
						Ending::Whole(end) => Some(end),
						Ending::Group => None,
					};
					match outcome {
						Ok(()) => {
							// The buffer drained before the final frame resolved, so the
							// FIN follows the last byte.
							match writer.closing_tracked() {
								// If the transport already acknowledged the FIN, retire without
								// another steering pass.
								Ok(closing) => {
									let closing = CancelUnacked::new(closing);
									self.state = GroupState::Closed { closing, ended };
									return self.poll_closing(waiter);
								}
								Err((err, fate)) => {
									self.settle_reset(Some(&err), fate, ended);
									return Poll::Ready(Err(err));
								}
							}
						}
						Err(err) => {
							let (failed, fate) = writer.ending();
							self.settle_reset(failed.as_ref(), fate, ended);
							// Failed before any GROUP_END told the starts inside the group's span,
							// which are named once it ends, watched without holding the group. A FIN
							// without one ends the stream short of the group on purpose.
							if ended.is_none() && matches!(self.state, GroupState::Accounted) {
								let watch = self.group.end_watch();
								self.ctx.outcomes.unended.lock().unwrap().push((self.key, watch));
							}
							writer.abort(&err);
							return Poll::Ready(Err(err));
						}
					}
				}
				GroupState::Closed { .. } => return self.poll_closing(waiter),
				GroupState::Done | GroupState::Cut | GroupState::Accounted => return Poll::Ready(Ok(())),
			}
		}
	}

	/// Wait for the peer to acknowledge the finished stream, giving up on what it lacks once
	/// nobody wants it or it expired.
	fn poll_closing(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		let GroupState::Closed { closing, ended } = &mut self.state else {
			unreachable!("polled once finished")
		};
		let ended = *ended;
		match closing.poll_tracked(waiter) {
			Poll::Ready(Ok(())) => {
				self.state = GroupState::Done;
				self.settle_sent();
				tracing::debug!(key = self.key, "finished group");
				return Poll::Ready(Ok(()));
			}
			Poll::Ready(Err((err, fate))) => {
				self.settle_reset(Some(&err), fate, ended);
				return Poll::Ready(Err(err));
			}
			Poll::Pending => {}
		}
		let unwanted = (self.claim.as_ref()).is_some_and(|claim| claim.poll_unwanted(waiter).is_ready());
		let err = match self.group.poll_expired(waiter) {
			true => Error::Stream(StreamError::Old),
			false if unwanted => Error::Stream(StreamError::Cancel),
			false => return Poll::Pending,
		};
		// Free the bytes from the send window, including any GROUP_END. A bare FIN holds no
		// bytes, and resetting it can turn clean EOF into loss.
		if closing.acknowledged() {
			return Poll::Pending;
		}
		let fate = closing.fate();
		if let GroupState::Closed { closing, .. } = std::mem::replace(&mut self.state, GroupState::Done) {
			closing.abort(&err);
		}
		self.settle_reset(None, fate, ended);
		Poll::Ready(Err(err))
	}
}

impl kio::Task for Box<GroupServe> {
	type Output = ();

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		if let Err(err) = ready!(self.poll_serve(waiter)) {
			self.settle_failed(&err);
		}
		Poll::Ready(())
	}
}

/// Lite-07: whether a Group Stream left at `fate` still accounts for its group: one that `failed`
/// on the transport, or that this side resets.
/// A reset of this side's delivers the header once the transport took it ([held](Writer::held)),
/// which does. Only a [reliable reset](GroupContext::reliable_reset) holds it: a plain one lets
/// the peer discard a header it has not read. A STOP_SENDING owes a drop only when it evicted
/// the stream before the peer acknowledged the header, since the subscriber may never have read
/// which group it carried; any other the subscriber sent knowing the group, or wanting none of it.
pub(super) fn accounts(version: Version, failed: Option<&Error>, fate: StreamFate) -> bool {
	if !version.has_reliable_reset() {
		return false;
	}
	match failed {
		Some(err) if !fate.preempted => StreamError::from(err) != StreamError::Evicted || fate.held_acked,
		_ => fate.held,
	}
}

impl GroupServe {
	/// Leave the machine failed, `Accounted` when its stream still accounts for its group (see
	/// [`accounts`]).
	fn settle_reset(&mut self, failed: Option<&Error>, fate: StreamFate, ended: Option<u64>) {
		self.state = match (accounts(self.ctx.version, failed, fate), ended) {
			(true, _) => GroupState::Accounted,
			(false, Some(_)) => GroupState::Cut,
			(false, None) => GroupState::Done,
		};
		// The header arrives, but the reset may cut the GROUP_END after it, so the starts it
		// told are named again. A drop of a group whose header never arrived names its span.
		if matches!(self.state, GroupState::Accounted)
			&& let Some(end) = ended
			&& self.key + 1 < end
		{
			self.ctx.outcomes.cut.lock().unwrap().push(self.key + 1..end);
		}
	}

	/// Account for a group that failed with `err`: one that never got a stream, or whose
	/// header a reset may lose, is named on the control stream, superseded when it went stale,
	/// skipped when its producer skipped it, and otherwise dropped for this subscription alone.
	pub(super) fn settle_failed(&mut self, err: &Error) {
		self.settle(match StreamError::from(err) {
			StreamError::Old => Hole::superseded(),
			StreamError::Skip => Hole::Skip,
			_ => Hole::Drop,
		});
	}

	/// Name the group in a drop as `failed` says, unless it went stale, which names the budget
	/// it was judged under.
	pub(super) fn settle(&mut self, failed: Hole) {
		if !self.ctx.version.has_track_stream() || matches!(self.state, GroupState::Accounted) {
			return;
		}
		let span = span(self.key, self.group.end());
		let cause = match self.group.expired_under() {
			Some(budget) => GroupDrop::Verdict(Hole::stale(budget)),
			None if failed == Hole::superseded() && self.ctx.version.has_skip() => {
				let narrowest = self.ctx.steer.read().narrowest;
				match narrowest.and_then(crate::track::max_of) {
					Some(budget) => GroupDrop::Unjudged(budget),
					None => GroupDrop::Verdict(Hole::Drop),
				}
			}
			None => GroupDrop::Verdict(failed),
		};
		let ended = matches!(self.state, GroupState::Cut);
		(self.ctx.outcomes.dropped.lock().unwrap()).push(Dropped { span, ended, cause });
	}
}

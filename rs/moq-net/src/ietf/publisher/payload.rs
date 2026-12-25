use super::*;

/// Write a whole fetch object's length and payload, after its header.
pub(super) struct FetchPayloadWrite {
	pub(in crate::ietf::publisher) payload: crate::frame::Payload,
	state: FetchPayloadState,
}

#[kio::machine(self.state: FetchPayloadState)]
impl FetchPayloadWrite {
	pub(in crate::ietf::publisher) fn new(payload: crate::frame::Payload) -> Self {
		Self {
			payload,
			state: FetchPayloadState::Start,
		}
	}

	pub(in crate::ietf::publisher) fn poll(
		&mut self,
		waiter: &kio::Waiter,
		stream: &mut Writer<Ranked<crate::transport::boxed::SendStream>, Version>,
	) -> Poll<Result<(), Error>> {
		stream.buffer_varint(self.payload.len() as u64)?;
		stream.frame(self.payload.len() as u64, None);
		Poll::Ready(wait!(Payload => if self.payload.is_empty() {
			stream.poll_flush(waiter)
		} else {
			stream.poll_write_all(waiter, &mut self.payload)
		}))
	}
}

/// Send a track's original terminal on a separate stream when its group already sent FIN,
/// ranked as the group it ends.
pub(super) struct EndOfTrack {
	pub(in crate::ietf::publisher) end: track::Position,
	pub(in crate::ietf::publisher) open: crate::transport::open::Open,
	state: EndOfTrackState,
}

#[kio::machine(self.state: EndOfTrackState)]
impl EndOfTrack {
	pub(in crate::ietf::publisher) fn new(end: track::Position) -> Self {
		Self {
			end,
			open: Default::default(),
			state: EndOfTrackState::Start,
		}
	}

	pub(in crate::ietf::publisher) fn poll(
		&mut self,
		waiter: &kio::Waiter,
		serve: &mut TrackServe,
	) -> Poll<Result<(), Error>> {
		let mut rank: Rank<GroupOf<Transport>> = serve.ranking.rank(Location {
			group: self.end.group,
			object: self.end.frame,
		});
		let stream = wait!(Open => serve.session.poll_open_uni(&mut self.open, waiter, rank.options()))
			.map_err(|err| serve.version.transport_error(err))?;
		serve.opened.fetch_add(1, Ordering::Relaxed);
		let stream = Ranked::new(stream, Some(rank));
		let mut writer: Writer<Ranked<crate::transport::boxed::SendStream>, Version> =
			Writer::new(stream, serve.version);
		writer.buffer(&ietf::GroupHeader {
			track_alias: serve.request_id.0,
			group_id: self.end.group,
			sub_group_id: 0,
			publisher_priority: super::priority::to_wire(serve.track.info().priority),
			flags: ietf::GroupFlags {
				has_end: false,
				first_object: self.end.frame == 0,
				..Default::default()
			},
		})?;
		writer.buffer_varint(self.end.frame)?;
		writer.buffer_varint(0)?;
		writer.buffer_varint(END_OF_TRACK)?;
		wait!(Flush => writer.poll_flush(waiter))?;
		// Keeps the stream, and its rank, until the acknowledgement, like `settle`.
		writer.finish()?;
		Poll::Ready(wait!(Close => writer.poll_close(waiter)))
	}
}

/// A group stream's place in the session's send order: its subscription's priority, then
/// its key in the subscription's GROUP_ORDER.
pub(super) enum Rank<G> {
	/// In the request's send group, at a place fixed for the stream's life: the request's
	/// priority moves the whole group.
	Group { group: G, order: i64 },
	/// In the session's queue, on a transport without send groups.
	Queue(Queued),
}

impl<G> Rank<G> {
	/// A group ranked only against itself, for driving one group machine alone.
	#[cfg(test)]
	pub(in crate::ietf::publisher) fn solo(priority: kio::Consumer<i8>) -> Self {
		Self::Queue(Queued::solo(priority))
	}

	/// Where a newly opened stream goes.
	pub(in crate::ietf::publisher) fn options(&mut self) -> SendOptions<'_, G> {
		match self {
			Self::Group { group, order } => SendOptions {
				group: Some(&*group),
				priority: *order,
			},
			Self::Queue(queued) => SendOptions {
				group: None,
				priority: queued.handle.send_order().into(),
			},
		}
	}

	/// A send order for the stream once the subscription priority or the queue moved it.
	pub(in crate::ietf::publisher) fn poll_moved(&mut self, waiter: &kio::Waiter) -> Option<i64> {
		match self {
			Self::Group { .. } => None,
			Self::Queue(queued) => queued.poll_moved(waiter).map(Into::into),
		}
	}
}

/// A stream's entry in the session's queue, following its subscription's priority.
pub(super) struct Queued {
	pub(in crate::ietf::publisher) handle: PriorityHandle,
	/// The subscription's priority, followed while the stream is open.
	pub(in crate::ietf::publisher) priority: kio::Consumer<i8>,
	/// The priority last applied to [`Self::handle`].
	pub(in crate::ietf::publisher) applied: i8,
	/// The subscription's GROUP_ORDER, fixed for its life: no update carries it.
	pub(in crate::ietf::publisher) order: Order,
}

impl Queued {
	/// A group ranked only against itself, for driving one group machine alone.
	#[cfg(test)]
	pub(in crate::ietf::publisher) fn solo(priority: kio::Consumer<i8>) -> Self {
		let applied = *priority.read();
		Self {
			handle: PriorityQueue::default().insert(Priority::new(applied, 0, 0)),
			priority,
			applied,
			order: Order::Descending,
		}
	}

	/// A send order for the stream once the subscription priority or the queue moved it.
	pub(in crate::ietf::publisher) fn poll_moved(&mut self, waiter: &kio::Waiter) -> Option<u8> {
		let applied = self.applied;
		let mut moved = None;
		if let Poll::Ready(Ok(priority)) = self.priority.poll(waiter, |priority| match **priority == applied {
			true => Poll::Pending,
			false => Poll::Ready(**priority),
		}) {
			self.applied = priority;
			moved = Some(PriorityHandle::send_order_of(self.handle.steer(priority, self.order)));
		}
		while let Poll::Ready(rank) = self.handle.poll_next(waiter) {
			moved = Some(PriorityHandle::send_order_of(rank));
		}
		moved
	}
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

/// A fetch write parked on flow control: still pending, unless the group's budget gave it up,
/// as it does a subgroup stream's, since flow control must not pin a stale group.
pub(super) fn poll_parked(group: &mut group::Consumer, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
	poll_given_up(group, waiter).map_or(Poll::Pending, |err| Poll::Ready(Err(err)))
}

/// Serves one group on its own unidirectional stream in the moq-transport
/// subgroup format.
pub(super) struct GroupServe {
	pub(in crate::ietf::publisher) session: Transport,
	/// The subscription's count of opened streams, bumped once this one opens.
	pub(in crate::ietf::publisher) opened: Arc<AtomicU64>,
	/// Bills the group's payload as its stream delivers it.
	pub(in crate::ietf::publisher) meter: crate::stats::Meter,
	pub(in crate::ietf::publisher) msg: ietf::GroupHeader,
	pub(in crate::ietf::publisher) rank: Rank<GroupOf<Transport>>,
	/// Its place in line for the peer's stream credit while it waits to open.
	pub(in crate::ietf::publisher) open: crate::transport::open::Open,
	pub(in crate::ietf::publisher) group: group::Consumer,
	/// The keys just below this group its track's publisher declared it never produced,
	/// which the group's first object names as its Prior Group ID Gap.
	pub(in crate::ietf::publisher) group_gap: u64,
	pub(in crate::ietf::publisher) version: Version,
	pub(in crate::ietf::publisher) prior_object: Option<u64>,
	/// Lower bound on the next wire Object ID, for immediate `slice.until` completion.
	pub(in crate::ietf::publisher) next_min_id: u64,
	/// Whether this stream emits moq-timestamp Object IDs and TIMESTAMP_TIE properties.
	pub(in crate::ietf::publisher) timed: bool,
	/// Whether a relayed group's wire Object IDs are served verbatim.
	pub(in crate::ietf::publisher) relayed: bool,
	/// The moq-timestamp IDs this stream assigns as it reads, when it derives them.
	pub(in crate::ietf::publisher) ids: TimedIds,
	pub(in crate::ietf::publisher) slice: GroupSlice,
	pub(in crate::ietf::publisher) bounds: Option<kio::Consumer<ServeRange>>,
	pub(in crate::ietf::publisher) fate: Arc<OnceLock<Fate>>,
	pub(in crate::ietf::publisher) ended: bool,
	pub(in crate::ietf::publisher) terminal: Option<Arc<Terminal>>,
	pub(in crate::ietf::publisher) marked: bool,
	state: GroupState,
	/// A long cached group drains a slice per poll, so its siblings still run.
	pub(in crate::ietf::publisher) budget: kio::coop::Budget,
}

#[expect(
	clippy::large_enum_variant,
	reason = "a state machine's enum is its storage: one transient instance per stream, so the big variant is the working state, not padding held in bulk"
)]
pub(super) enum GroupState {
	/// Waiting for stream credit on this machine's own session handle.
	Open,
	/// The stream is open, and its header waits for the group's relay state, which a relayed
	/// group settles after it becomes visible.
	Describe {
		writer: Writer<crate::transport::boxed::SendStream, Version>,
	},
	/// Streaming objects: the write buffer drains first, then the pending chunk,
	/// then the pending frame, then the next frame.
	Serve {
		writer: Writer<crate::transport::boxed::SendStream, Version>,
		/// Pending frame and whether its header was written (false when draining a frame before `slice.skip`).
		frame: Option<(frame::Consumer, bool)>,
		chunk: Option<crate::frame::Payload>,
		batch: Box<arrayvec::ArrayVec<frame::Object, 8>>,
		batch_pos: usize,
	},
	/// Every frame is written and the FIN sent: wait for the acknowledgement so a
	/// late cancel or expiry can still reset the stream.
	Closed {
		writer: Writer<crate::transport::boxed::SendStream, Version>,
	},
	Done,
}

impl kio::Task for GroupServe {
	type Output = ();

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		// Errors just drop the writer, whose Drop resets the stream, exactly like
		// the old future being discarded.
		ready!(self.poll_serve(waiter)).map(|()| ()).unwrap_or(());
		Poll::Ready(())
	}
}

impl GroupServe {
	pub(in crate::ietf::publisher) fn new(
		session: Transport,
		msg: ietf::GroupHeader,
		rank: Rank<GroupOf<Transport>>,
		mut group: group::Consumer,
		version: Version,
		slice: GroupSlice,
	) -> Self {
		Self {
			timed: group.timescale().is_some(),
			session,
			opened: Default::default(),
			meter: group.delegate(),
			ids: TimedIds::new(group.start),
			msg,
			rank,
			open: Default::default(),
			group,
			group_gap: 0,
			version,
			prior_object: None,
			next_min_id: 0,
			relayed: false,
			slice,
			bounds: None,
			fate: Default::default(),
			ended: false,
			terminal: None,
			marked: false,
			state: GroupState::Open,
			budget: kio::coop::Budget::new(32),
		}
	}

	pub(in crate::ietf::publisher) fn bounded(
		mut self,
		bounds: kio::Consumer<ServeRange>,
		fate: Arc<OnceLock<Fate>>,
	) -> Self {
		self.bounds = Some(bounds);
		self.fate = fate;
		self
	}

	/// Name `gap` keys below this group as never produced, on its first object.
	pub(in crate::ietf::publisher) fn gapped(mut self, gap: u64) -> Self {
		self.group_gap = gap;
		self
	}

	/// A narrowed filter gives back a stream still writing objects it now excludes, whole
	/// group or within it, without ending its siblings. A stream whose FIN is already sent
	/// keeps the objects it delivered.
	pub(in crate::ietf::publisher) fn poll_excluded(&self, waiter: &kio::Waiter) -> bool {
		if matches!(self.state, GroupState::Closed { .. }) {
			return false;
		}
		let excluded = self.bounds.as_ref().is_some_and(|bounds| {
			matches!(
				bounds.poll(waiter, |range| {
					if range.excludes(self.msg.group_id, self.slice) {
						Poll::Ready(())
					} else {
						Poll::Pending
					}
				}),
				Poll::Ready(Ok(()))
			)
		});
		if excluded {
			let _ = self.fate.set(Fate::Retired);
		}
		excluded
	}

	pub(in crate::ietf::publisher) fn terminal(mut self, terminal: Arc<Terminal>) -> Self {
		self.terminal = Some(terminal);
		self
	}

	/// Count this group's stream into `opened` once it opens.
	pub(in crate::ietf::publisher) fn counted(mut self, opened: Arc<AtomicU64>) -> Self {
		self.opened = opened;
		self
	}

	/// One past the last Object ID `group` holds, once a stream wrote every frame. A stream
	/// deriving moq-timestamp IDs passes its own `ids`, which stay exact once the copy shed the
	/// frames it read, where the copy's own edge could only estimate them.
	pub(in crate::ietf::publisher) fn end_id(group: &group::Consumer, ids: Option<&TimedIds>) -> u64 {
		match ids {
			Some(ids) => ids.next_min(),
			None => group_last_id(group).map_or(0, |last| last.saturating_add(1)),
		}
	}

	/// The END_OF_GROUP status this stream ends with, once every frame is written: the one a
	/// moq-transport publisher sent, or for our own group, `id` (see [`Self::end_id`]) once it
	/// finished whole, unless the track's END_OF_TRACK marks the same place.
	pub(in crate::ietf::publisher) fn end_object(
		group: &group::Consumer,
		terminal: Option<&Terminal>,
		key: u64,
		relayed: bool,
		id: u64,
	) -> Option<Arc<crate::model::object::Fields>> {
		if relayed && let Some(end) = group.end_object() {
			return Some(status_fields(end));
		}
		if relayed || (group.end().is_none() && group.end_object().is_none()) {
			return None;
		}
		let marked = terminal
			.and_then(|terminal| terminal.end.get())
			.is_some_and(|end| end.group == key && end.frame == id);
		(!marked).then(|| {
			Arc::new(crate::model::object::Fields {
				id,
				properties: Default::default(),
			})
		})
	}

	/// Fill in the header flags and the read slice from the group's relay state.
	pub(in crate::ietf::publisher) fn describe(&mut self, wire: Option<group::Wire>) -> Result<(), Error> {
		let relayed = wire.is_some();
		// A moq-transport publisher's objects carry its own Prior Group ID Gap, which passes
		// through untouched, and only frame 0 names ours.
		if wire.is_some() || self.slice.skip > 0 {
			self.group_gap = 0;
		}
		self.relayed = relayed;
		let timed_egress = !relayed && self.timed;
		let flags = &mut self.msg.flags;
		flags.has_extensions |= wire.as_ref().is_some_and(|wire| wire.extensions) || self.group_gap > 0 || timed_egress;
		flags.first_object = match &wire {
			Some(wire) => wire.first_object && self.slice.skip <= wire.first_id,
			// A timed slice may still include the first object, even when that's GROUP_FIN.
			None if self.slice.skip == 0 => true,
			None if self.timed => self
				.group
				.timed_id(0)
				.or_else(|| {
					let edge = self.group.last_object_edge()?;
					(edge.next_frame == 0).then_some(edge.id)
				})
				.is_some_and(|id| id >= self.slice.skip),
			None => false,
		};
		// A stream capped by the range stops before the group may end, so its FIN cannot
		// claim END_OF_GROUP. Our own group may close without saying it is whole, which only
		// an explicit END_OF_GROUP once it finished does, so its FIN claims nothing either.
		flags.has_end = self.slice.until.is_none() && wire.as_ref().is_some_and(|wire| wire.has_end);
		if !relayed {
			if self.timed {
				// IDs are timestamp offsets: start at the first frame whose ID reaches the
				// slice, and continue the IDs from the frame before it. The ending is by ID too.
				if self.slice.skip > 0 {
					let frame = self
						.group
						.timed_frame(self.slice.skip)
						.ok_or(Error::Stream(StreamError::NotSupported))?;
					self.group.skip_to(frame);
				}
				self.ids = TimedIds::at(&self.group)?;
				self.next_min_id = self.ids.next_min();
			} else {
				// Only the end: a start would clamp past a prefix the group never held, which
				// `skip_to` leaves the read to fetch through the track's handlers or a front's
				// route, or to fail as `Lagged` when neither serves it.
				self.group.skip_to(self.slice.skip);
				self.group.end_at(self.slice.until);
			}
		}
		Ok(())
	}

	/// Wait for stream credit, leaving the machine to describe the group on its stream.
	/// Gives up once the group can no longer be sent, so a parked group never spends the
	/// credit it was waiting for on a reset.
	pub(in crate::ietf::publisher) fn poll_open(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		if self.poll_excluded(waiter) {
			self.state = GroupState::Done;
			return Poll::Ready(Err(Error::Stream(StreamError::Cancel)));
		}
		if !matches!(self.state, GroupState::Open) {
			return Poll::Ready(Ok(()));
		}
		if let Some(err) = poll_given_up(&mut self.group, waiter) {
			self.state = GroupState::Done;
			return Poll::Ready(Err(err));
		}
		// The current rank, so a move while parked applies to the stream as it opens.
		let _ = self.rank.poll_moved(waiter);
		let stream = match ready!(self.session.poll_open_group(
			&mut self.open,
			waiter,
			self.rank.options(),
			self.version.encode_stream_code(&StreamError::TooFarBehind),
		)) {
			Ok(stream) => stream,
			Err(err) => {
				self.state = GroupState::Done;
				return Poll::Ready(Err(self.version.transport_error(err)));
			}
		};
		self.opened.fetch_add(1, Ordering::Relaxed);

		let mut writer = Writer::new(stream, self.version);
		writer.bill(self.meter.clone());
		self.state = GroupState::Describe { writer };
		Poll::Ready(Ok(()))
	}

	pub(in crate::ietf::publisher) fn poll_serve(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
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

	pub(in crate::ietf::publisher) fn poll_serving(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		if self.poll_excluded(waiter) {
			self.state = GroupState::Done;
			return Poll::Ready(Err(Error::Stream(StreamError::Cancel)));
		}
		// A REQUEST_UPDATE can move the subscriber priority while this stream is open, and
		// the session's other group streams can move its rank. Serve and Closed, the only
		// states holding a writer, apply the change; Open reads the current rank once it
		// gets its stream.
		let mut moved = self.rank.poll_moved(waiter);
		loop {
			match &mut self.state {
				GroupState::Open => {
					ready!(self.poll_open(waiter))?;
					// The current rank, which already includes anything `moved` saw.
					moved = None;
				}
				GroupState::Describe { writer } => {
					if let Some(priority) = moved.take() {
						writer.set_priority(priority);
					}
					// The peer closing first cancels the group.
					if writer.poll_closed(waiter).is_ready() {
						self.state = GroupState::Done;
						return Poll::Ready(Err(Error::Stream(StreamError::Cancel)));
					}
					let wire = match ready!(self.group.poll_wire(waiter)) {
						// Earlier ties can lift every subsequent Object ID. Recover before slicing,
						// then describe the replacement once its own relay state settles.
						Ok(None) if self.timed && self.group.first_frame() > 0 => {
							ready!(self.group.poll_head(waiter))?;
							continue;
						}
						Ok(wire) => wire,
						Err(err) => {
							self.state = GroupState::Done;
							return Poll::Ready(Err(err));
						}
					};
					let GroupState::Describe { mut writer } = std::mem::replace(&mut self.state, GroupState::Done)
					else {
						unreachable!("matched above");
					};
					self.describe(wire)?;
					writer.buffer(&self.msg)?;
					self.state = GroupState::Serve {
						writer,
						frame: None,
						chunk: None,
						batch: Box::new(arrayvec::ArrayVec::new()),
						batch_pos: 0,
					};
				}
				GroupState::Serve {
					writer,
					frame,
					chunk,
					batch,
					batch_pos,
				} => {
					if let Some(priority) = moved.take() {
						writer.set_priority(priority);
					}
					// The peer closing first cancels the group.
					if writer.poll_closed(waiter).is_ready() {
						self.state = GroupState::Done;
						return Poll::Ready(Err(Error::Stream(StreamError::Cancel)));
					}
					let res = 'serve: {
						loop {
							ready!(self.budget.poll_yield(waiter));
							// Take an available first chunk before flushing its header. When the
							// payload stalls, the header must still reach the peer.
							if chunk.is_none()
								&& let Some((pending, emit)) = frame
							{
								match pending.poll_read_chunk(waiter) {
									Poll::Ready(Ok(Some(next))) => {
										if !*emit {
											continue;
										}
										*chunk = Some(next.into());
									}
									Poll::Ready(Ok(None)) => *frame = None,
									Poll::Ready(Err(err)) => break 'serve Err(err),
									Poll::Pending => {}
								}
							}
							if chunk.is_none() {
								match writer.poll_flush(waiter) {
									Poll::Ready(Ok(())) => {}
									Poll::Ready(Err(err)) => break 'serve Err(err),
									// Parking on the transport is the one stall the group cursor cannot
									// see, and the only place a served group applies the drift budget:
									// flow control must not pin a stream that has gone stale, or one
									// whose unread rest the cache evicted.
									Poll::Pending => {
										if let Some(err) = poll_given_up(&mut self.group, waiter) {
											break 'serve Err(err);
										}
										return Poll::Pending;
									}
								}
							}
							if let Some(pending) = chunk {
								match writer.poll_write(waiter, pending) {
									Poll::Ready(Ok(_)) => {
										if !bytes::Buf::has_remaining(pending) {
											*chunk = None;
										}
									}
									Poll::Ready(Err(err)) => break 'serve Err(err),
									// Parking on the transport is the one stall the group cursor cannot
									// see, and the only place a served group applies the drift budget:
									// flow control must not pin a stream that has gone stale, or one
									// whose unread rest the cache evicted.
									Poll::Pending => {
										if let Some(err) = poll_given_up(&mut self.group, waiter) {
											break 'serve Err(err);
										}
										return Poll::Pending;
									}
								}
							} else if frame.is_some() {
								return Poll::Pending;
							} else if self.slice.until.is_some_and(|until| self.next_min_id >= until) {
								// Every subsequent Object ID is strictly >= next_min_id >= until,
								// so the slice cap is satisfied without waiting for another frame.
								break 'serve Ok(());
							} else if *batch_pos < batch.len() {
								let ordinal = self.group.index() - batch.len() as u64 + *batch_pos as u64;
								let batched = &mut batch[*batch_pos];
								let (id, tie) = if self.relayed {
									// A plain relayed object elides `fields` when its wire Object ID equals its ordinal.
									(batched.fields.as_ref().map_or(ordinal, |fields| fields.id), None)
								} else if self.timed {
									let (id, tie) = self.ids.next(batched.frame.timestamp);
									(id, Some(tie))
								} else {
									(ordinal, Some(None))
								};
								*batch_pos += 1;
								self.next_min_id = id.saturating_add(1);
								if self.slice.until.is_some_and(|until| id >= until) {
									break 'serve Ok(());
								}
								if id < self.slice.skip {
									continue;
								}
								let delta = object_delta(self.prior_object, id)?;
								buffer_object(
									writer,
									Object {
										delta,
										group_gap: (ordinal == 0 && self.group_gap > 0).then_some(self.group_gap),
										tie,
										timestamp: Some(batched.frame.timestamp),
										size: batched.payload.len() as u64,
										inflated: batched.inflated,
										status: 0,
										fields: batched.fields.as_deref(),
									},
									ObjectEncoding {
										extensions: self.msg.flags.has_extensions,
										version: self.version,
										source: self.group.ietf(),
									},
								)?;
								self.prior_object = Some(id);
								let payload = std::mem::take(&mut batched.frame.payload);
								if !payload.is_empty() {
									*chunk = Some(payload);
								}
								self.group.keep_alive();
							} else {
								match self.group.poll_read_objects(waiter, batch) {
									Poll::Ready(Ok(count)) if count > 0 => {
										*batch_pos = 0;
										continue;
									}
									// Finish through the common EOF path so a terminal status
									// follows batched frames just as it follows streamed frames.
									Poll::Ready(Ok(_)) => {}
									Poll::Ready(Err(err)) => break 'serve Err(err),
									Poll::Pending => {}
								}

								match self.group.poll_next_frame(waiter) {
									Poll::Ready(Ok(Some(next))) => {
										let ordinal = self.group.index() - 1;
										let (id, tie) = if self.relayed {
											// A plain relayed object elides `fields` when its wire Object ID equals its ordinal.
											(next.fields.as_ref().map_or(ordinal, |fields| fields.id), None)
										} else if self.timed {
											let (id, tie) = self.ids.next(next.timestamp);
											(id, Some(tie))
										} else {
											(ordinal, Some(None))
										};
										self.next_min_id = id.saturating_add(1);
										if self.slice.until.is_some_and(|until| id >= until) {
											break 'serve Ok(());
										}
										if id < self.slice.skip {
											// The skipped partial frame still drains before the next object.
											*frame = Some((next, false));
											continue;
										}
										buffer_object(
											writer,
											Object {
												delta: object_delta(self.prior_object, id)?,
												group_gap: (ordinal == 0 && self.group_gap > 0)
													.then_some(self.group_gap),
												tie,
												timestamp: Some(next.timestamp),
												size: next.size,
												inflated: next.inflated,
												status: 0,
												fields: next.fields.as_deref(),
											},
											ObjectEncoding {
												extensions: self.msg.flags.has_extensions,
												version: self.version,
												source: self.group.ietf(),
											},
										)?;
										self.prior_object = Some(id);
										// An empty object has no payload to stream.
										if next.size > 0 {
											*frame = Some((next, true));
										}
									}
									Poll::Ready(Ok(None)) => {
										if self.marked || self.ended {
											break 'serve Ok(());
										}
										let gap =
											(self.group.index() == 0 && self.group_gap > 0).then_some(self.group_gap);
										let fin = group_fin(&self.group, &self.ids, self.version, gap)?;
										let end_oid = match &fin {
											Some(fin) => fin.id.checked_add(1).ok_or(Error::MalformedTrack)?,
											None => Self::end_id(
												&self.group,
												(self.timed && !self.relayed).then_some(&self.ids),
											),
										};
										if let Some(fin) = fin {
											if self.slice.until.is_some_and(|until| fin.id >= until) {
												break 'serve Ok(());
											}
											if fin.id >= self.slice.skip {
												buffer_object(
													writer,
													Object {
														delta: object_delta(self.prior_object, fin.id)?,
														group_gap: None,
														tie: None,
														size: 0,
														inflated: self.group.stored_compressed().then_some(0),
														status: 0,
														timestamp: None,
														fields: Some(&fin),
													},
													ObjectEncoding {
														extensions: true,
														version: self.version,
														source: self.group.ietf().or(Some(self.version)),
													},
												)?;
												self.prior_object = Some(fin.id);
												// Flush this last object even when no status follows.
												self.ended = true;
											}
										}
										if let Some(end) = Self::end_object(
											&self.group,
											self.terminal.as_deref(),
											self.msg.group_id,
											self.relayed,
											end_oid,
										) && end.id >= self.slice.skip && self
											.slice
											.until
											.is_none_or(|until| end.id < until)
										{
											buffer_object(
												writer,
												Object {
													delta: object_delta(self.prior_object, end.id)?,
													group_gap: None,
													tie: None,
													size: 0,
													inflated: None,
													status: 3,
													timestamp: None,
													fields: Some(&end),
												},
												ObjectEncoding {
													extensions: self.msg.flags.has_extensions,
													version: self.version,
													source: self.group.ietf(),
												},
											)?;
											self.ended = true;
											self.prior_object = Some(end.id);
											continue;
										}
										// The track ends right after this group's last object, so
										// the marker rides this stream rather than a separate one.
										// Not after an END_OF_GROUP already took that Object ID: a
										// track finished while it waited to flush ends on its own
										// stream instead.
										if let Some(end) =
											self.terminal.as_ref().and_then(|terminal| terminal.end.get())
											&& end.group == self.msg.group_id && end.frame == end_oid
											&& end_oid >= self.slice.skip && self
											.slice
											.until
											.is_none_or(|until| end_oid < until)
										{
											writer.buffer_varint(object_delta(self.prior_object, end.frame)?)?;
											if self.msg.flags.has_extensions {
												writer.buffer_varint(0)?;
											}
											writer.buffer_varint(0)?;
											writer.buffer_varint(END_OF_TRACK)?;
											self.marked = true;
											continue;
										}
										if self.ended {
											continue;
										}
										break 'serve Ok(());
									}
									Poll::Ready(Err(err)) => break 'serve Err(err),
									Poll::Pending => return Poll::Pending,
								}
							}
						}
					};

					let GroupState::Serve { writer, .. } = std::mem::replace(&mut self.state, GroupState::Done) else {
						unreachable!()
					};
					match res {
						Ok(()) => {
							let mut writer = writer;
							match writer.finish() {
								Ok(()) => {
									let _ = self.fate.set(Fate::Finished);
									self.state = GroupState::Closed { writer };
								}
								Err(err) => return Poll::Ready(Err(err)),
							}
						}
						Err(err) => return Poll::Ready(Err(err)),
					}
				}
				GroupState::Closed { writer } => {
					if let Some(priority) = moved.take() {
						writer.set_priority(priority);
					}
					// Wait until everything is acknowledged by the peer so we can still
					// cancel the stream. poll_close releases the stream on completion so
					// the Drop fallback cannot reset the acknowledged stream.
					let res = match writer.poll_close(waiter) {
						Poll::Ready(res) => res,
						// Free stale bytes from the send window, including any END_OF_TRACK:
						// dropping the writer resets the stream. A bare FIN holds no bytes, and
						// resetting it can turn clean EOF into loss.
						Poll::Pending if self.group.poll_expired(waiter) && !writer.acknowledged() => {
							self.state = GroupState::Done;
							return Poll::Ready(Err(Error::Stream(StreamError::Old)));
						}
						Poll::Pending => return Poll::Pending,
					};
					let key = self.msg.group_id;
					self.state = GroupState::Done;
					// Only an acknowledged marker spares the standalone one: a stream reset
					// after its FIN may never deliver it.
					if res.is_ok()
						&& self.marked && let Some(terminal) = &self.terminal
					{
						terminal.sent.store(true, Ordering::Relaxed);
					}
					return Poll::Ready(res.map(|()| {
						tracing::debug!(key, "finished group");
					}));
				}
				GroupState::Done => return Poll::Ready(Ok(())),
			}
		}
	}
}

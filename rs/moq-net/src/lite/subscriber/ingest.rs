use super::*;

/// One accepted uni stream, dispatched on its first varint.
pub(super) struct UniServe {
	pub(super) subscriber: Subscriber,
	pub(super) state: UniState,
}
pub(super) enum UniState {
	/// Reading the stream's type.
	Start {
		reader: Reader<crate::transport::boxed::RecvStream, Version>,
	},
	/// Reading the peer's single SETUP message, recorded so capability-gated
	/// streams (PROBE) can consult it. lite-05+ only.
	Setup {
		reader: Reader<crate::transport::boxed::RecvStream, Version>,
	},
	SetupTrailing {
		reader: Reader<crate::transport::boxed::RecvStream, Version>,
	},
	Group(Box<GroupRecv>),
	Done,
}

impl kio::Task for UniServe {
	type Output = ();

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		if let Err(err) = ready!(self.poll_serve(waiter)) {
			tracing::debug!(%err, "error running uni stream");
			if matches!(err, Error::ProtocolViolation) {
				self.subscriber
					.session
					.clone()
					.close(crate::SessionError::ProtocolViolation.to_code(), &err.to_string());
			}
		}
		Poll::Ready(())
	}
}

impl UniServe {
	/// Abort the stream with the given error, wherever the reader currently lives.
	pub(super) fn abort(&mut self, err: &Error) {
		match &mut self.state {
			UniState::Start { reader } | UniState::Setup { reader } | UniState::SetupTrailing { reader } => {
				reader.abort(err)
			}
			UniState::Group(recv) => recv.reader.abort(err),
			UniState::Done => {}
		}
	}

	pub(super) fn poll_serve(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		loop {
			match &mut self.state {
				UniState::Start { reader } => {
					// An unknown type is stopped, never the session's failure, so a later
					// version can add one.
					let version = self.subscriber.version;
					let typ = ready!(reader.poll_varint(waiter))?;
					let kind = match lite::DataType::read(typ, version) {
						// A link says the rest itself.
						Some(kind) if version.is_link() && kind != lite::DataType::Group => {
							reader.abort(&Error::Stream(crate::StreamError::NotSupported));
							return Poll::Ready(Ok(()));
						}
						Some(lite::DataType::Setup) if version.has_setup_stream() => {
							// Two incomplete SETUPs are duplicates too.
							self.subscriber.peer_setup.claim()?;
							lite::DataType::Setup
						}
						Some(lite::DataType::Announce) if version.has_routes() => lite::DataType::Announce,
						Some(lite::DataType::Group) => lite::DataType::Group,
						_ => {
							reader.abort(&Error::Stream(crate::StreamError::NotSupported));
							return Poll::Ready(Ok(()));
						}
					};
					let UniState::Start { reader } = std::mem::replace(&mut self.state, UniState::Done) else {
						unreachable!()
					};
					self.state = match kind {
						lite::DataType::Group => {
							UniState::Group(Box::new(GroupRecv::new(self.subscriber.clone(), reader)))
						}
						lite::DataType::Setup => {
							let mut reader = reader;
							reader.set_priority(crate::priority::RECV_CONTROL);
							UniState::Setup { reader }
						}
						lite::DataType::Announce => {
							let mut reader = reader;
							// The route layer reads it, and closes the session on a second.
							reader.set_priority(crate::priority::RECV_CONTROL);
							let _ = self.subscriber.announce_streams.try_push(Box::new(reader));
							return Poll::Ready(Ok(()));
						}
					};
				}
				UniState::Setup { reader } => {
					let res = ready!(reader.poll_decode::<lite::setup::ReceivedSetup>(waiter));
					match res {
						Ok(setup) => {
							tracing::debug!(?setup, "received peer setup");
							self.subscriber.peer_setup.receive(setup)?;
							let UniState::Setup { reader } = std::mem::replace(&mut self.state, UniState::Done) else {
								unreachable!()
							};
							self.state = UniState::SetupTrailing { reader };
						}
						// The slot is claimed, so no other SETUP can arrive and the streams
						// waiting on it would hang. The session cannot continue.
						Err(err) => {
							tracing::debug!(%err, "failed to read peer setup");
							self.abort(&err);
							return Poll::Ready(Err(Error::ProtocolViolation));
						}
					}
				}

				UniState::SetupTrailing { reader } => return super::super::session::poll_trailing(reader, waiter),
				UniState::Group(recv) => {
					let res = ready!(recv.poll_serve(waiter));
					if let Err(err) = res {
						recv.forget_span();
						self.abort(&err);
					}
					return Poll::Ready(Ok(()));
				}
				UniState::Done => return Poll::Ready(Ok(())),
			}
		}
	}
}

/// Receives one GROUP stream into its subscription's track producer.
pub(super) struct GroupRecv {
	subscriber: Subscriber,
	reader: Reader<crate::transport::boxed::RecvStream, Version>,
	state: GroupRecvState,
	/// Held while parked on the peer's SETUP, so a drain can tell it never arrives.
	setup_wait: Option<SetupWait>,
	/// Held while parked on the subscription's TRACK_INFO, so a drain reads it first.
	park_wait: Option<ParkWait>,
	/// The subscription and group a header named, until the group's span is accounted for.
	pub(super) unspanned: Option<(u64, u64)>,
}

/// Counts one GROUP stream parked on the peer's SETUP for as long as it lives.
pub(super) struct SetupWait(Arc<atomic::AtomicUsize>);

impl SetupWait {
	pub(super) fn new(waits: &Arc<atomic::AtomicUsize>) -> Self {
		waits.fetch_add(1, atomic::Ordering::Relaxed);
		Self(waits.clone())
	}
}

impl Drop for SetupWait {
	fn drop(&mut self) {
		self.0.fetch_sub(1, atomic::Ordering::Relaxed);
	}
}

#[kio::machine(self.state: GroupRecvState)]
impl GroupRecv {
	#[cfg(test)]
	pub(super) fn state_name(&self) -> &'static str {
		self.state.name()
	}

	/// The stream keeps its [unidentified](crate::priority::RECV_UNIDENTIFIED) rank until its
	/// header is read, and ranks [parked](crate::priority::RECV_PARKED) only while it waits
	/// unread, so a full window stops what holds the most first.
	pub(super) fn new(subscriber: Subscriber, reader: Reader<crate::transport::boxed::RecvStream, Version>) -> Self {
		Self {
			subscriber,
			reader,
			state: GroupRecvState::Start,
			setup_wait: None,
			park_wait: None,
			unspanned: None,
		}
	}

	/// Lite-07: a stream the transport evicted after its header but before its span was
	/// accounted for discarded the GROUP_END that proved the starts inside the span, and the
	/// publisher, which may have seen its FIN acknowledged, never names them again: the
	/// subscription's tail stops vouching for them until the control stream names them again
	/// (see [`Tail::forget_span`]).
	fn forget_span(&self) {
		let Some((subscribe, key)) = self.unspanned else {
			return;
		};
		if !self.reader.evicted() || !self.subscriber.version.has_group_span() {
			return;
		}
		if let Some(entry) = self.subscriber.subscribes.lock().get(&subscribe)
			&& let Ok(mut tail) = entry.tail.write()
		{
			tail.forget_span(key, self.subscriber.runtime.now());
		}
	}

	pub(super) fn poll_serve(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		// Decode GROUP before waiting on SETUP or TRACK_INFO: `lite::Group` does not depend on
		// SETUP, and reading it first lets us account for `hdr.key` in the subscription's tail
		// before parking, so a reset or eviction while parked never drops the group unaccounted.
		let hdr: lite::Group = wait!(Header => self.reader.poll_decode::<lite::Group>(waiter))?;
		// A SUBSCRIBE sent alongside its TRACK may be served before the TRACK_INFO that says
		// how to read it: the stream parks, unread, until the accept opens its group.
		let parked: Option<(kio::Consumer<SendCell<Parked>>, u64)> = {
			let mut subs = self.subscriber.subscribes.lock();
			let entry = subs.get_mut(&hdr.subscribe);
			if let Some(entry) = &entry {
				entry.refuse_duplicate(&hdr, self.subscriber.version)?;
			}
			// Only the stream carrying the group answers for its span.
			self.unspanned = Some((hdr.subscribe, hdr.key));
			match entry {
				Some(entry) if !entry.is_ready() => {
					self.park_wait = Some(ParkWait::new(&self.subscriber.park_waits));
					self.reader.set_priority(crate::priority::RECV_PARKED);
					Some(entry.park(&hdr, self.subscriber.runtime.now()))
				}
				_ => None,
			}
		};
		// Closed once the subscription went, which the lookup below reports.
		let accepted: Result<(), Error> = wait!(Accept => match parked {
			Some((parked, ticket)) => match parked.poll(waiter, |parked| match parked.opened.contains_key(ticket) {
				true => Poll::Ready(()),
				false => Poll::Pending,
			}) {
				Poll::Ready(_) => Poll::Ready(Ok(())),
				// Unread meanwhile, so a reset or an eviction would otherwise go unseen, and an
				// evicted stream holds further eviction off until it is stopped.
				Poll::Pending => {
					self.reader.park();
					self.reader.poll_reset(waiter).map(Err)
				}
			},
			None => Poll::Ready(Ok(())),
		});
		self.park_wait = None;
		if let (Err(err), Some((_, ticket))) = (&accepted, &parked)
			&& let Some(entry) = self.subscriber.subscribes.lock().get_mut(&hdr.subscribe)
		{
			let failure = Failure {
				err: err.clone(),
				evicted: self.reader.evicted(),
			};
			entry.withdraw(*ticket, failure);
		}
		accepted?;

		let open = {
			let mut subs = self.subscriber.subscribes.lock();
			let entry = subs
				.get_mut(&hdr.subscribe)
				.ok_or(Error::Stream(crate::StreamError::Cancel))?;
			match &parked {
				Some((_, ticket)) => entry.unpark(*ticket),
				None => entry.open(&hdr, self.subscriber.version, self.subscriber.runtime.now()),
			}
		};
		let mut open: Option<Open> = Some(open?);
		if matches!(open, Some(Open::Duplicate(_))) {
			self.reader.set_priority(crate::priority::RECV_PARKED);
		}
		// A duplicate of a copy still arriving waits, unread, for that copy to settle.
		let ready_open: ReadyOpen = wait!(Hold => loop {
			let mut duplicate = match open.take() {
				Some(Open::Group(opened)) => break Poll::Ready(Ok(ReadyOpen::Group(opened))),
				Some(Open::Fill(reading)) => break Poll::Ready(Ok(ReadyOpen::Fill(reading))),
				Some(Open::Duplicate(duplicate)) => duplicate,
				None => break Poll::Ready(Err(Error::Stream(crate::StreamError::Cancel))),
			};
			duplicate.reading.park();
			self.reader.park();
			if let Poll::Ready(err) = self.reader.poll_reset(waiter) {
				break Poll::Ready(Err(err));
			}
			if let Poll::Ready(err) = duplicate.track.poll_aborted(waiter) {
				break Poll::Ready(Err(err));
			}
			match duplicate.arriving.arriving().poll_closed(waiter) {
				Poll::Pending => {
					*open = Some(Open::Duplicate(duplicate));
					break Poll::Pending;
				}
				// The copy holds every frame, so this one only duplicates it. A whole copy's span
				// holds no other start, which this subscription accounts for as the copy's own
				// stream did for its subscription.
				Poll::Ready(Ok(())) => {
					if let Some(end) = duplicate.arriving.arriving().end() {
						duplicate
							.reading
							.account(hdr.key..end, self.subscriber.runtime.now());
						self.unspanned = None;
					}
					break Poll::Ready(Err(Error::Duplicate));
				}
				Poll::Ready(Err(_)) => {
					let subs = self.subscriber.subscribes.lock();
					let Some(entry) = subs.get(&hdr.subscribe) else {
						break Poll::Ready(Err(Error::Stream(crate::StreamError::Cancel)));
					};
					let Duplicate {
						arriving, mut reading, ..
					} = *duplicate;
					// Taking the group, this stream alone holds the end open for it.
					reading.resume();
					let reopened = entry.reopen(hdr, self.subscriber.version, reading, self.subscriber.runtime.now());
					// Released once the group is opened again, so the failed copy's readers
					// waiting on it find this copy.
					drop(arriving);
					match reopened {
						Ok(reopened) => *open = Some(reopened),
						Err(err) => break Poll::Ready(Err(err)),
					}
				}
			}
		})?;
		// Wait for the peer's SETUP only once `hdr.key` is accounted for, to know whether the
		// `ietf` extension's object records precede each frame.
		let ietf: Result<bool, Error> = wait!(Setup => {
			match self.subscriber.peer_setup.poll_ietf(waiter) {
				Poll::Ready(ietf) => {
					self.setup_wait = None;
					Poll::Ready(Ok(ietf))
				}
				Poll::Pending => {
					if self.setup_wait.is_none() {
						self.setup_wait = Some(SetupWait::new(&self.subscriber.setup_waits));
						self.reader.set_priority(crate::priority::RECV_PARKED);
					}
					// Unread meanwhile, so a reset or an eviction would otherwise go unseen.
					self.reader.park();
					self.reader.poll_reset(waiter).map(Err)
				}
			}
		});
		let ietf = match ietf {
			Ok(ietf) => ietf,
			Err(err) => {
				// An evicted stream gives its opened group up, so a reader asks for it again.
				if self.reader.evicted()
					&& let ReadyOpen::Group(opened) = ready_open
				{
					opened.group.evict();
				}
				return Poll::Ready(Err(err));
			}
		};
		let opened = match ready_open {
			ReadyOpen::Group(opened) => opened,
			ReadyOpen::Fill(reading) => {
				let mut subs = self.subscriber.subscribes.lock();
				let entry = subs
					.get_mut(&hdr.subscribe)
					.ok_or(Error::Stream(crate::StreamError::Cancel))?;
				entry.open_fill(&hdr, reading)?
			}
		};
		let Opened {
			group,
			target,
			framing,
			reading,
		} = opened;
		let records: bool = ietf && framing.ietf.is_some();
		let (priority, order) = match &target {
			OpenedTarget::Copy(track) => track
				.policy()
				.map_or((0, Default::default()), |policy| (policy.priority, policy.order)),
			OpenedTarget::Fill(_, priority) => (*priority, Default::default()),
		};
		self.reader
			.set_priority(crate::priority::recv_group(priority, hdr.key, order));

		// The timescale came from TRACK_INFO, so frames decode immediately. No
		// SUBSCRIBE_OK to wait on.
		// Guarded: dropping this machine mid-group is a cancellation, not a clean end.
		let group: crate::recv::Group = group;
		let target: OpenedTarget = target;
		let clock = lite::Clock::new(self.subscriber.version, hdr.key, hdr.frame_start);
		let mut ingest: FrameIngest = FrameIngest::new(framing, records, hdr.frame_start, clock);
		let reading: Reading = reading;

		// Filling the group, bailing if the track or group dies first. The track or group
		// dying cancels the stream; the peer's own close arrives through the ingest's reads.
		let res = wait!(Serve => {
			if let OpenedTarget::Copy(track) = &target
				&& let Poll::Ready(err) = track.poll_aborted(waiter)
			{
				Poll::Ready(Err(err))
			} else if let Poll::Ready(err) = group.handle().poll_receive_error(waiter) {
				// If the entire stream up to FIN already arrived in the transport buffer, the
				// publisher may already have received the FIN ACK and retired the group stream,
				// so a STOP_SENDING would not trigger a re-sent skip. Drain locally to extract
				// GROUP_END without blocking or allocating; if more bytes are still on the wire,
				// STOP_SENDING reaches the live publisher stream and it re-sends the cut span.
				if self.subscriber.version.has_group_span()
					&& let Some(end) = ingest.try_drain_end(&mut self.reader, group.compressed(), group.is_meta())
					&& group.handle().check_end(end).is_ok()
				{
					reading.account(hdr.key..end, self.subscriber.runtime.now());
					self.unspanned = None;
					if let OpenedTarget::Copy(track) = &target {
						track.skip_groups(hdr.key.saturating_add(1)..end);
					}
				}
				Poll::Ready(Err(err))
			} else {
				match ingest.poll(&mut self.reader, group, waiter) {
					Poll::Ready(res) => Poll::Ready(res),
					Poll::Pending => {
						if let OpenedTarget::Fill(readers, _) = &target
							&& readers.poll_unwanted(waiter).is_ready()
							&& group.handle().poll_unwanted(waiter).is_ready()
							&& group.handle().abort_unwanted(Error::Stream(crate::StreamError::Cancel))
						{
							Poll::Ready(Err(Error::Stream(crate::StreamError::Cancel)))
						} else {
							Poll::Pending
						}
					}
				}
			}
		});

		let res = match res {
			// Whole at a GROUP_END's end, else closed: every frame sent arrived. A whole group's
			// span holds no other start, so its stream accounts for those starts too, and the
			// track records them skipped, as its own publisher's append did.
			Ok(end) => {
				// Only a GROUP_END the group accepts accounts for its span: one below a frame it
				// holds is malformed, and names nothing. A bare FIN on a group that was capped
				// mid-group by a Position End marks the copy back-cut so switch-back fetches the
				// remaining frames rather than reusing the truncated slice.
				let capped = end.is_none()
					&& !ingest.saw_end_object()
					&& self.subscriber.version.has_group_end()
					&& self
						.subscriber
						.subscribes
						.lock()
						.get(&hdr.subscribe)
						.is_some_and(|entry| entry.is_capped(hdr.key));
				let ended = if capped { group.end_slice() } else { group.end(end) };
				if ended.is_ok()
					&& let Some(end) = end
				{
					reading.account(hdr.key..end, self.subscriber.runtime.now());
					self.unspanned = None;
					if let OpenedTarget::Copy(track) = &target {
						track.skip_groups(hdr.key.saturating_add(1)..end);
					}
				}
				ended
			}
			Err(err @ Error::Stream(crate::StreamError::Cancel)) => {
				let _ = group.abort(err);
				Ok(())
			}
			Err(err) => {
				tracing::debug!(%err, group = %group.key, "group error");
				match self.reader.evicted() {
					true => group.evict(),
					false => {
						let _ = group.abort(err.clone());
					}
				}
				Err(err)
			}
		};
		// Held until the group settles above, so a frame the track or group cut short
		// drops into an already-aborted group instead of reporting a loss.
		drop((ingest, reading));
		Poll::Ready(res)
	}
}

/// Pumps bare FRAME messages from a reader into a group producer: the wire
/// format shared by GROUP streams and FETCH responses.
pub(crate) struct FrameIngest {
	/// Whether frames carry the zigzag-delta timestamp prefix, in the track's timescale:
	/// lite-05+, except a scale-less lite-07 track, whose frames each take their group's start.
	framing: lite::Framing,
	/// The times the stream carried, which each FRAME's delta and GROUP_END count from.
	clock: lite::Clock,
	pub(super) phase: IngestPhase,
	/// Where the stream's frames start, the first Object ID until a record names it.
	frame_start: u64,
	/// Whether no FRAME arrived yet, which GROUP_END may follow only partway into a group.
	empty: bool,
	/// `Some` once the Group State of the `ietf` extension arrived: every frame follows an
	/// object record.
	records: Option<RecordIngest>,
}

/// A group's object records on ingest, under the `ietf` extension.
pub(super) struct RecordIngest {
	/// The Group State carried relay state. Otherwise every record is plain: its Object ID
	/// is the frame's index, with no properties and no END_OF_GROUP.
	relayed: bool,
	/// The Group State set EXTENSIONS, without which no record has properties.
	extensions: bool,
	/// The previous record's Object ID, `None` before the first.
	prior: Option<u64>,
	/// The record of the frame being read: its Object ID and properties block.
	///
	/// It is checked when the frame is created, which charges it to the cache, so a stalled
	/// stream holds only the bytes it read.
	pending: Option<(u64, bytes::Bytes)>,
}

pub(super) enum IngestPhase {
	/// Reading the `ietf` extension's Group State.
	State,
	/// Reading the next object record. Stream end here means the group has no more objects.
	Object,
	/// Reading the record's properties block, whose size comes first.
	Properties { id: u64, end: bool, size: Option<usize> },
	/// The END_OF_GROUP record arrived, so only the stream end may follow.
	Ended,
	/// Lite-07: reading the `Payload Length`, the payload size plus one, which leads the
	/// frame, or 0 for GROUP_END. Stream end here means the group closed incomplete.
	Length,
	/// Lite-07: reading GROUP_END's `End`, the group's exclusive end as a delta from the
	/// stream's highest timestamp.
	GroupEnd,
	/// Lite-07: GROUP_END said where the group ends, so only the stream end may follow.
	Finished { end: u64 },
	/// Reading the timestamp delta (skipped when frames carry none), after the size on lite-07.
	/// Stream end here before lite-07 means the group has no more frames.
	Timing { size: Option<u64> },
	/// Reading a compressed Track's inflated size (lite-07), or skipped. Stream end here
	/// also ends the group on an untimed Track before lite-07, where nothing precedes it.
	Inflated {
		size: Option<u64>,
		timestamp: Option<Timestamp>,
	},
	/// Before lite-07: reading the frame size, which ends the header. Stream end here also
	/// ends the group (pre-lite-05, where there is no timing prefix to act as the sentinel).
	Size {
		timestamp: Option<Timestamp>,
		inflated: Option<u64>,
	},
	/// Waiting to admit the frame until the group's fastest reader leaves room for it.
	Admit { header: frame::Header },
	/// Streaming the frame payload.
	Payload { frame: frame::Producer },
}

impl FrameIngest {
	/// `records` when the session negotiated the `ietf` extension and a moq-transport
	/// publisher made the track, so the stream starts with a Group State. `clock` counts the
	/// stream's times from its group's start.
	pub(crate) fn new(framing: lite::Framing, records: bool, frame_start: u64, clock: lite::Clock) -> Self {
		Self {
			framing,
			clock,
			phase: match records {
				true => IngestPhase::State,
				false => Self::first_field(framing),
			},
			frame_start,
			empty: true,
			records: None,
		}
	}

	/// The phase that starts the next frame.
	fn next_frame(&self) -> IngestPhase {
		match self.records {
			Some(_) => IngestPhase::Object,
			None => Self::first_field(self.framing),
		}
	}

	/// The phase reading a FRAME's first field, after any object record.
	fn first_field(framing: lite::Framing) -> IngestPhase {
		match framing.length_first {
			true => IngestPhase::Length,
			false => IngestPhase::Timing { size: None },
		}
	}

	/// Whether an explicit IETF `END_OF_GROUP` record completed this stream.
	fn saw_end_object(&self) -> bool {
		matches!(self.phase, IngestPhase::Ended)
	}

	/// The header of the frame whose fields were just read, checking the object record that
	/// preceded it under the `ietf` extension.
	fn header(
		&mut self,
		group: &mut crate::recv::Group,
		timestamp: Option<Timestamp>,
		inflated: Option<u64>,
		size: u64,
	) -> Result<IngestPhase, Error> {
		// A frame that says nothing a plain frame would not keeps no fields.
		let fields = match &mut self.records {
			Some(records) => {
				let (id, block) = records.pending.take().expect("a record precedes each frame");
				let lite::ietf::Decoded {
					properties,
					gap,
					fin_tie,
				} = lite::ietf::decode_properties(&block, self.framing)?;
				let plain = id == group.frame_count() as u64 && properties.is_empty();
				if !plain && !records.relayed {
					return Err(Error::MalformedTrack);
				}
				// Only a frame we accept names the keys below its group.
				group.mark_gap(id, gap)?;
				if let Some(tie) = fin_tie {
					let end = group
						.key
						.checked_add(id)
						.and_then(|sum| sum.checked_sub(tie))
						.ok_or(Error::MalformedTrack)?;
					let stamp = timestamp.ok_or(Error::MalformedTrack)?;
					if size != 0
						|| inflated.is_some_and(|size| size != 0)
						|| ((!self.empty || self.frame_start != 0) && stamp.value() != end)
					{
						return Err(Error::MalformedTrack);
					}
					group
						.handle()
						.set_group_fin(end, crate::model::object::Fields { id, properties })?;
					return Ok(IngestPhase::Object);
				}
				(!plain).then(|| Arc::new(crate::model::object::Fields { id, properties }))
			}
			None => None,
		};
		let timestamp = Timestamp::received(timestamp, group.key);
		self.empty = false;
		Ok(IngestPhase::Admit {
			header: frame::Header {
				info: frame::Info { size, timestamp },
				fields,
				inflated,
			},
		})
	}

	/// Read a frame header varint. EOF may end a plain group only at a frame's
	/// first field (`boundary`); a truncated header is an error.
	fn poll_header_varint<R: crate::transport::poll::RecvStream>(
		&self,
		reader: &mut Reader<R, Version>,
		boundary: bool,
		waiter: &kio::Waiter,
	) -> Poll<Result<Option<u64>, Error>> {
		if boundary && self.records.is_none() {
			reader.poll_varint_maybe(waiter)
		} else {
			reader.poll_varint(waiter).map_ok(Some)
		}
	}

	/// `Ready(Ok(end))` once the stream FINs on a frame boundary, with the group's end when a
	/// GROUP_END preceded the FIN. The caller finishes, closes, or aborts the group; a frame
	/// cut short mid-payload was already aborted here with the reason.
	pub(crate) fn poll<R: crate::transport::poll::RecvStream + crate::coding::Pause>(
		&mut self,
		reader: &mut Reader<R, Version>,
		group: &mut crate::recv::Group,
		waiter: &kio::Waiter,
	) -> Poll<Result<Option<u64>, Error>> {
		let mut budget = kio::coop::Budget::new(32);
		loop {
			match &mut self.phase {
				IngestPhase::State => {
					let state = ready!(reader.poll_varint(waiter))?;
					let wire = lite::ietf::decode_state(state, self.frame_start)?;
					let relayed = wire.is_some();
					let extensions = wire.as_ref().is_some_and(|wire| wire.extensions);
					if let Some(wire) = wire {
						group.set_wire(wire)?;
					}
					self.records = Some(RecordIngest {
						relayed,
						extensions,
						prior: None,
						pending: None,
					});
					self.phase = IngestPhase::Object;
				}
				IngestPhase::Object => {
					let Some(code) = ready!(reader.poll_varint_maybe(waiter))? else {
						return Poll::Ready(Ok(group.handle().group_fin()));
					};
					let records = self.records.as_mut().expect("the Group State came first");
					let (id, end) = lite::ietf::decode_object(records.prior, code)?;
					if records.prior.is_none()
						&& let Some(mut wire) = group.wire()
					{
						wire.first_id = id;
						group.set_wire(wire)?;
					}
					records.prior = Some(id);
					self.phase = IngestPhase::Properties { id, end, size: None };
				}
				IngestPhase::Properties { id, end, size } => {
					let len = match size {
						Some(len) => *len,
						None => {
							let len = ready!(reader.poll_varint(waiter))?;
							if len > lite::ietf::MAX_PROPERTIES as u64 {
								return Poll::Ready(Err(Error::BoundsExceeded(crate::coding::BoundsExceeded)));
							}
							*size.insert(len as usize)
						}
					};
					let block = ready!(reader.poll_read_exact(waiter, len))?;
					let (id, end) = (*id, *end);
					let records = self.records.as_mut().expect("the Group State came first");
					if (end && !records.relayed) || (!block.is_empty() && !records.extensions) {
						return Poll::Ready(Err(Error::MalformedTrack));
					}
					if end {
						let decoded = lite::ietf::decode_end(&block, self.framing)?;
						group.mark_gap(id, decoded.gap)?;
						group.set_end_object(crate::model::object::Fields {
							id,
							properties: decoded.properties,
						})?;
						self.phase = IngestPhase::Ended;
					} else {
						records.pending = Some((id, block));
						self.phase = Self::first_field(self.framing);
					}
				}
				IngestPhase::Ended => {
					if ready!(reader.poll_has_more(waiter))? {
						return Poll::Ready(Err(Error::MalformedTrack));
					}
					return Poll::Ready(Ok(group.handle().group_fin()));
				}
				IngestPhase::Length => {
					let Some(length) = ready!(self.poll_header_varint(reader, true, waiter))? else {
						return Poll::Ready(Ok(None));
					};
					// 0 is GROUP_END, where a frame would start. Under object records a record
					// precedes every FRAME, and the group's end is the stream's.
					let Some(size) = length.checked_sub(1) else {
						if self.records.is_some() {
							return Poll::Ready(Err(Error::MalformedTrack));
						}
						self.phase = IngestPhase::GroupEnd;
						continue;
					};
					self.phase = IngestPhase::Timing { size: Some(size) };
				}
				IngestPhase::GroupEnd => {
					// A group starts at its first frame, so a stream from frame 0 carries one.
					if self.empty && self.frame_start == 0 {
						return Poll::Ready(Err(Error::MalformedTrack));
					}
					let delta = ready!(reader.poll_varint(waiter))?;
					let end = self
						.clock
						.end(delta)
						.ok_or(Error::BoundsExceeded(crate::coding::BoundsExceeded))?;
					self.phase = IngestPhase::Finished { end };
				}
				IngestPhase::Finished { end } => {
					let end = *end;
					if ready!(reader.poll_has_more(waiter))? {
						return Poll::Ready(Err(Error::MalformedTrack));
					}
					return Poll::Ready(Ok(Some(end)));
				}
				IngestPhase::Timing { size } => {
					let size = *size;
					if !self.framing.stamped() {
						self.phase = IngestPhase::Inflated { size, timestamp: None };
						continue;
					}
					// Lite-05/06's timestamp delta is read and dropped: their copy is scale-less, so
					// each frame takes its group's key. It doubles as the per-frame sentinel.
					if self.clock.dropped() {
						let Some(_) = ready!(self.poll_header_varint(reader, size.is_none(), waiter))? else {
							return Poll::Ready(Ok(None));
						};
						self.phase = IngestPhase::Inflated { size, timestamp: None };
						continue;
					}
					let next = match self.clock.implicit() {
						true => self.clock.decode_implicit(),
						false => {
							// Before lite-07 the timestamp delta doubles as the per-frame sentinel.
							let Some(raw) = ready!(self.poll_header_varint(reader, size.is_none(), waiter))? else {
								return Poll::Ready(Ok(None));
							};
							self.clock
								.decode_delta(raw)
								.ok_or(Error::BoundsExceeded(crate::coding::BoundsExceeded))?
						}
					};
					let scale = self.framing.timescale.expect("only a timed track is stamped");
					let timestamp = Timestamp::new(next, scale)
						.map_err(|_| Error::BoundsExceeded(crate::coding::BoundsExceeded))?;
					self.phase = IngestPhase::Inflated {
						size,
						timestamp: Some(timestamp),
					};
				}
				IngestPhase::Inflated { size, timestamp } => {
					let (size, timestamp) = (*size, *timestamp);
					// Only a compressed Track carries it, and only lite-07 can mark one. A
					// metadata copy's FRAME carries none, its length being the plain size.
					let inflated = match group.compressed() {
						true => {
							let boundary = size.is_none() && !self.framing.stamped();
							let Some(inflated) = ready!(self.poll_header_varint(reader, boundary, waiter))? else {
								return Poll::Ready(Ok(None));
							};
							Some(inflated)
						}
						false => None,
					};
					let Some(size) = size else {
						self.phase = IngestPhase::Size { timestamp, inflated };
						continue;
					};
					self.phase = self.header(group, timestamp, inflated, size)?;
				}
				IngestPhase::Size { timestamp, inflated } => {
					let (timestamp, inflated) = (*timestamp, *inflated);
					let boundary = !self.framing.stamped() && !group.compressed();
					let Some(size) = ready!(self.poll_header_varint(reader, boundary, waiter))? else {
						return Poll::Ready(Ok(None));
					};
					self.phase = self.header(group, timestamp, inflated, size)?;
				}
				IngestPhase::Admit { header } => {
					ready!(reader.poll_admit(waiter, group, header))?;
					let IngestPhase::Admit { header } = std::mem::replace(&mut self.phase, IngestPhase::Length) else {
						unreachable!()
					};
					if group.is_meta() {
						// A metadata FRAME is its header alone: no payload follows it.
						group.write_header(header)?;
						self.phase = self.next_frame();
						ready!(budget.poll_yield(waiter));
						continue;
					}
					// `create_object` is the allocation chokepoint: it rejects an oversized
					// `size` and allocates up front only within the origin's budget, so no
					// pre-check is needed. No wire timestamp (pre-lite-05) means an untimed
					// frame. A compressed frame stores the slice as it arrives, its inflated
					// size checked against the same limits before anything inflates.
					let frame = group.create_object(header)?;
					self.phase = IngestPhase::Payload { frame };
				}
				IngestPhase::Payload { frame } => {
					let failed = ready!(reader.poll_read_frame(waiter, frame)).err();

					let next = self.next_frame();
					let IngestPhase::Payload { frame } = std::mem::replace(&mut self.phase, next) else {
						unreachable!()
					};
					match failed {
						None => group.restore(frame.finish()?),
						Some(err) => {
							// Fail the group with the reason, not the Drop fallback's
							// generic `Dropped`; the peer's reset unless the transport
							// evicted the stream here.
							match reader.evicted() {
								true => frame.evict(),
								false => frame.abort_received(err.clone()),
							}
							return Poll::Ready(Err(err));
						}
					}
					// An empty frame is a few bytes, so a peer keeping them ready must not
					// hold the session's other tasks.
					ready!(budget.poll_yield(waiter));
				}
			}
		}
	}

	/// Synchronously drain any already-buffered lite-07 frames to extract a trailing `GROUP_END`
	/// without allocating or blocking. Returns `Some(end)` only when the entire stream up to
	/// `GROUP_END` + `FIN` is already buffered locally; returns `None` if more bytes are still on
	/// the wire (in which case stopping the stream sends `STOP_SENDING` to the still-live
	/// publisher stream).
	pub(super) fn try_drain_end<R: crate::transport::poll::RecvStream>(
		&mut self,
		reader: &mut Reader<R, Version>,
		compressed: bool,
		meta: bool,
	) -> Option<u64> {
		if self.records.is_some() || !self.framing.length_first {
			return None;
		}
		let noop = kio::Waiter::noop();
		let mut max_ts = 0u64;
		// Whether no frame began: a stream from frame 0 carries one before GROUP_END.
		let mut empty = self.empty && matches!(self.phase, IngestPhase::Length);
		// A partial frame owns the writer. Leave it in the ingest until the receiver has
		// committed the abort reason, or dropping it here would cancel the group first.
		let mut skip = 0;
		let mut phase = match &self.phase {
			IngestPhase::Payload { frame } => {
				skip = frame.remaining() as u64;
				IngestPhase::Length
			}
			IngestPhase::Admit { header } => {
				if header.info.timestamp.scale().is_some() {
					max_ts = max_ts.max(header.info.timestamp.value());
				}
				// A metadata FRAME paused to admit has no payload behind it to skip.
				if !meta {
					skip = header.info.size;
				}
				IngestPhase::Length
			}
			_ => std::mem::replace(&mut self.phase, IngestPhase::Length),
		};
		loop {
			if skip > 0 {
				match reader.poll_skip(&noop, &mut skip) {
					Poll::Ready(Ok(())) => continue,
					Poll::Ready(Err(_)) | Poll::Pending => return None,
				}
			}
			match phase {
				IngestPhase::Length => match reader.poll_varint_maybe(&noop) {
					Poll::Ready(Ok(Some(0))) => phase = IngestPhase::GroupEnd,
					Poll::Ready(Ok(Some(length))) => {
						empty = false;
						phase = IngestPhase::Timing { size: Some(length - 1) };
					}
					Poll::Ready(Ok(None)) | Poll::Ready(Err(_)) | Poll::Pending => return None,
				},
				IngestPhase::Timing { size } => {
					if self.framing.stamped() {
						let next = match self.clock.implicit() {
							true => self.clock.decode_implicit(),
							false => {
								let Poll::Ready(Ok(delta)) = reader.poll_varint(&noop) else {
									return None;
								};
								self.clock.decode_delta(delta)?
							}
						};
						max_ts = max_ts.max(next);
					}
					phase = IngestPhase::Inflated { size, timestamp: None };
				}
				IngestPhase::Inflated { size, timestamp } => {
					let size = size?;
					if let Some(ts) = timestamp {
						max_ts = max_ts.max(ts.value());
					}
					if compressed {
						let Poll::Ready(Ok(_)) = reader.poll_varint(&noop) else {
							return None;
						};
					}
					// A metadata FRAME has no payload to skip.
					skip = if meta { 0 } else { size };
					phase = IngestPhase::Length;
				}
				IngestPhase::GroupEnd => {
					if empty && self.frame_start == 0 {
						return None;
					}
					let Poll::Ready(Ok(delta)) = reader.poll_varint(&noop) else {
						return None;
					};
					let end = self.clock.end(delta)?;
					if end < max_ts {
						return None;
					}
					phase = IngestPhase::Finished { end };
				}
				IngestPhase::Finished { end } => {
					if end < max_ts {
						return None;
					}
					return match reader.poll_has_more(&noop) {
						Poll::Ready(Ok(false)) => Some(end),
						_ => None,
					};
				}
				_ => return None,
			}
		}
	}
}

/// Receives QUIC datagrams and routes each to its subscription's track producer
/// (lite-05 §6.4).
///
/// A decode error or an unknown subscribe id drops that datagram without tearing
/// down the session (best-effort); only a transport-level failure ends the loop.
pub(super) struct DatagramRecv {
	subscriber: Subscriber,
	pub(super) enabled: bool,
	/// The datagrams with no known track before the sources ran, routed once they have. At
	/// most one pass's budget, and empty again by the end of each driver poll.
	pub(super) held: Vec<bytes::Bytes>,
	/// Whether the last pass read the transport's queue empty, or the receive ended, rather
	/// than stopping at its budget.
	pub(super) caught_up: bool,
}

impl DatagramRecv {
	pub(super) fn new(subscriber: Subscriber) -> Self {
		let enabled = subscriber.version.has_datagrams() && subscriber.session.max_datagram_size() > 0;
		Self {
			subscriber,
			enabled,
			held: Vec::new(),
			caught_up: true,
		}
	}

	/// Route the ready datagrams. With `hold`, before the sources run, keep each with no known
	/// track: its answer may be among what they decode. The pass after them, in the same
	/// driver poll, routes those first, then the rest, dropping and counting each that still
	/// finds no track.
	pub(super) fn poll(&mut self, waiter: &kio::Waiter, hold: bool) -> Poll<Result<(), Error>> {
		if !self.enabled {
			return Poll::Ready(Ok(()));
		}
		if !hold {
			for payload in std::mem::take(&mut self.held) {
				self.route(payload, false);
			}
		}
		// A peer keeping datagrams ready must not hold the session's other tasks, and bounds
		// what the first pass holds.
		let mut budget = kio::coop::Budget::new(32);
		loop {
			self.caught_up = false;
			ready!(budget.poll_yield(waiter));
			self.caught_up = true;
			let payload = match ready!(self.subscriber.session.poll_recv_datagram(waiter)) {
				Ok(payload) => payload,
				Err(err) => {
					// The session ends without the sources' answers: what is held finds no track.
					for payload in std::mem::take(&mut self.held) {
						self.route(payload, false);
					}
					return Poll::Ready(Err(Error::from_transport(err)));
				}
			};
			self.route(payload, hold);
		}
	}

	/// Route one datagram, holding it with `hold` when its track isn't known yet.
	fn route(&mut self, payload: bytes::Bytes, hold: bool) {
		match self.subscriber.route_datagram(payload.clone()) {
			Ok(None) => {}
			Ok(Some(_)) if hold => self.held.push(payload),
			Ok(Some(subscribe)) => {
				self.subscriber
					.datagrams_unrouted
					.fetch_add(1, atomic::Ordering::Relaxed);
				tracing::debug!(subscribe, "dropping datagram for a subscription with no datagram track");
			}
			Err(err) => tracing::debug!(%err, "dropping datagram"),
		}
	}
}

/// Opens a PROBE stream, or has the link run one, on demand while a consumer is interested,
/// and sends it the viewers' target when the peer probes up to one.
///
/// Loops forever: wait for a consumer, race the probe stream against the
/// consumer leaving, then loop back. Transport errors stay per-stream; malformed
/// control bytes end the session.
pub(super) struct RecvBandwidth {
	subscriber: Subscriber,
	state: BandwidthState,
	/// The viewers' target, followed only once the peer advertised `Increase`.
	target: Option<bandwidth::Target>,
	/// The target last read from it.
	wanted: bandwidth::Rate,
}
pub(super) enum BandwidthState {
	/// lite-05+ negotiates probing: only open a PROBE stream if the peer
	/// advertised it (Report or higher) in its SETUP. Older versions have no
	/// SETUP, so probe is always available there.
	Gate,
	/// Wait until at least one consumer is interested in the estimate.
	WaitUsed,
	/// Race the last consumer leaving against the probe stream ending. Boxed, so a session
	/// nobody reads the estimate of keeps no room for the stream.
	Probing(Box<ProbeStream>),
	/// The same, of the link's own, with what it last reported.
	Linked(Option<kixel_net::link::Report>),
}

impl RecvBandwidth {
	pub(super) fn new(subscriber: Subscriber) -> Self {
		Self {
			subscriber,
			state: BandwidthState::Gate,
			target: None,
			wanted: bandwidth::Rate::ZERO,
		}
	}

	pub(super) fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		loop {
			match &mut self.state {
				BandwidthState::Gate => {
					if self.subscriber.recv_bandwidth.is_none() {
						return Poll::Ready(Ok(()));
					}
					if self.subscriber.version.has_setup_stream() {
						let level = ready!(self.subscriber.peer_setup.poll_probe_level(waiter));
						if level < lite::ProbeLevel::Report {
							tracing::debug!("peer does not support probing; skipping probe stream");
							return Poll::Ready(Ok(()));
						}
						// A Report-level peer ignores a target, so only a peer that probes is sent one.
						if level >= lite::ProbeLevel::Increase {
							self.target = Some(self.subscriber.viewers.target());
						}
					}
					self.state = BandwidthState::WaitUsed;
				}
				BandwidthState::WaitUsed => {
					let bandwidth = self.subscriber.recv_bandwidth.as_ref().expect("gated above");
					match ready!(bandwidth.poll_wanted_changed(waiter, false)) {
						Ok(_) if self.subscriber.link.is_some() => self.state = BandwidthState::Linked(None),
						Ok(_) => self.state = BandwidthState::Probing(Box::new(ProbeStream::new(&self.subscriber))),
						Err(_) => return Poll::Ready(Ok(())),
					}
				}
				BandwidthState::Linked(last) => {
					let bandwidth = self.subscriber.recv_bandwidth.as_ref().expect("gated above");
					let rights = self.subscriber.link.as_ref().expect("checked as it started");
					match bandwidth.poll_wanted_changed(waiter, true) {
						// As below.
						Poll::Ready(wanted) => {
							rights.link.probe(None);
							if wanted.is_err() {
								return Poll::Ready(Ok(()));
							}
							let _ = bandwidth.set(None);
							self.state = BandwidthState::WaitUsed;
							continue;
						}
						Poll::Pending => {}
					}
					if let Some(target) = &mut self.target {
						while let Poll::Ready(rate) = target.poll_changed(waiter) {
							self.wanted = rate;
						}
					}
					rights.link.probe(Some(self.wanted));
					// The link's close ends the session through its transport.
					let Ok(report) = ready!(rights.link.poll_report(waiter, *last)) else {
						return Poll::Ready(Ok(()));
					};
					let _ = bandwidth.set(report.bitrate);
					*last = Some(report);
				}
				BandwidthState::Probing(probe) => {
					let bandwidth = self.subscriber.recv_bandwidth.as_ref().expect("gated above");
					match bandwidth.poll_wanted_changed(waiter, true) {
						// Loop back: a new consumer may arrive later. Dropping the probe
						// machine resets its stream, and clearing the estimate keeps that
						// consumer from reading a stale rate before the new stream reports.
						Poll::Ready(Ok(_)) => {
							let _ = bandwidth.set(None);
							self.state = BandwidthState::WaitUsed;
							continue;
						}
						// The channel closed: give up for the rest of the session.
						Poll::Ready(Err(_)) => return Poll::Ready(Ok(())),
						Poll::Pending => {}
					}
					if let Some(target) = &mut self.target {
						while let Poll::Ready(rate) = target.poll_changed(waiter) {
							self.wanted = rate;
						}
					}
					if let Err(err) = ready!(probe.poll(waiter, self.wanted)) {
						tracing::debug!(%err,"probe stream ended");
					}
					// The stream ended (peer FIN'd or errored). Don't hammer an
					// uncooperative peer; give up for the rest of the session, and
					// clear the estimate so consumers don't keep reading its last rate.
					let bandwidth = self.subscriber.recv_bandwidth.as_ref().expect("gated above");
					let _ = bandwidth.set(None);
					return Poll::Ready(Ok(()));
				}
			}
		}
	}
}

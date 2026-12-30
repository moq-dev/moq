use super::*;

/// Answers a SUBSCRIBE stream: streams the track's groups
/// until the track ends.
pub(super) enum SubscribeServe {
	/// Waiting for the model subscription to be confirmed.
	Confirm {
		/// Boxed: the request is far larger than the other states' handles.
		msg: Box<lite::Subscribe<'static>>,
		bounds: Bounds,
		subscribing: track::Subscribing,
		/// The newest group when the SUBSCRIBE arrived; see [`cursor_floor`].
		latest: Option<u64>,
		update: Option<LiveUpdate>,
		legacy: Option<Box<Legacy>>,
		/// Whether the subscriber already FINed its send direction (one-shot SUBSCRIBE).
		peer_fin: bool,
	},
	/// Streaming groups. Boxed: by far the largest state, and the enum is moved on every
	/// transition.
	Run(Box<TrackRun>),
	/// Lite-07: fetching a run of one group's frames, then streaming it.
	Slice(Box<SliceServe>),
	/// Lite-05/06: a name no stream track has, served from its datagram track as group
	/// datagrams keyed by its sequence.
	Datagrams {
		consumer: datagram::Consumer,
		id: u64,
		priority: i8,
		/// Set once the track's info is known.
		send: Option<DatagramSend>,
	},
	/// The track finished: draining the in-flight group streams before the FIN.
	Drain {
		children: SendCell<kio::Tasks<Box<GroupServe>>>,
		/// The subscription's demand lasts until its groups drain. A relay cancels its
		/// upstream subscription once nobody subscribes, and the publisher then resets
		/// every group still on the wire. `None` only in passing between states.
		_track: Option<Box<track::Subscriber>>,
	},
}

impl Request for SubscribeServe {
	const KIND: &'static str = "subscribed";
	// Ending a subscription early is still a valid end.
	const GRACEFUL: bool = true;
	const DATA: bool = true;
	const HOLDS: bool = false;
	type Message = lite::Subscribe<'static>;

	fn subscribe_id(msg: &Self::Message) -> Option<u64> {
		Some(msg.id)
	}

	type Update = lite::SubscribeUpdate;

	fn join(shared: &Shared, msg: &Self::Message) {
		shared.handovers.join(msg);
	}

	fn decode(r: &mut Decoder<'_>, version: Version) -> Result<Self::Message, DecodeError> {
		lite::Subscribe::decode(r, version).map(lite::Subscribe::into_owned)
	}

	fn target(msg: &Self::Message) -> (&crate::Path, &str) {
		(&msg.broadcast, &msg.track)
	}

	fn take_track(msg: &mut Self::Message) -> Cow<'static, str> {
		std::mem::take(&mut msg.track)
	}

	fn identity(msg: &Self::Message) -> Option<&crate::Identity> {
		msg.identity.as_ref()
	}

	fn node(msg: &Self::Message) -> Option<crate::route::NodeName> {
		msg.node
	}

	fn start(
		shared: &Shared,
		msg: Self::Message,
		track: &str,
		broadcast: crate::broadcast::Consumer,
	) -> Result<Self, Error> {
		let legacy =
			Legacy::new(shared.version, &broadcast, track).map(|legacy| legacy.adopting(&shared.held_datagrams));
		// A metadata subscription reads the copy apart for it where the broadcast keeps one,
		// so payload crosses no hop for it.
		let track = match broadcast.lookup(track, msg.meta) {
			Ok(track) => track,
			Err(unserved) => return Ok(Self::datagrams(Legacy::datagrams(legacy, unserved.into())?, &msg, None)),
		};
		let latest = track.latest_key();
		if let Some((key, frames)) = slice::slice(shared.version, &msg) {
			return Ok(Self::Slice(Box::new(SliceServe::new(msg, &track, latest, key, frames))));
		}
		let bounds = Bounds::new(&msg.ranges, Bounds::legacy(shared.version, msg.max_delay));
		Ok(Self::subscribe(msg, bounds, &track, latest, None, legacy))
	}

	fn update(&mut self, update: LiveUpdate) {
		match self {
			Self::Confirm { update: pending, .. } => {
				*pending = Some(match pending.take() {
					Some(earlier) => then(earlier, update),
					None => update,
				})
			}
			Self::Run(run) => run.update(update),
			// The peer ended its updates before the slice went out.
			Self::Slice(slice) if slice.serving() => {}
			// Asking for something else now, which only a subscription follows.
			Self::Slice(_) => self.leave_slice(Some(update)),
			Self::Datagrams {
				consumer,
				priority,
				send,
				..
			} => {
				*priority = update.priority;
				consumer.set_priority(update.priority);
				if let Some(send) = send {
					send.steer(update.priority);
				}
			}
			// The track is over: nothing left to steer.
			Self::Drain { .. } => {}
		}
	}

	fn owed(self) -> Option<Self> {
		let Self::Run(run) = self else {
			return None;
		};
		let (children, track) = run.into_counted()?;
		Some(Self::Drain {
			children,
			_track: Some(Box::new(track)),
		})
	}

	fn poll_owed(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		match self {
			Self::Drain { children, .. } => children.poll(waiter),
			_ => Poll::Ready(()),
		}
	}

	fn via(&self) -> Option<(Via, WritePath)> {
		let via = match self {
			Self::Confirm { subscribing, .. } => subscribing.via(),
			Self::Slice(slice) => slice.via()?,
			_ => return None,
		};
		Some((via, |writer, path| writer.buffer(&lite::SubscribeResponse::Path(path))))
	}

	fn accepts_fin(version: Version) -> bool {
		version.keeps_subscribe_open()
	}

	fn deferring(&self) -> bool {
		matches!(self, Self::Confirm { .. })
	}

	fn peer_fin(&mut self) {
		match self {
			Self::Confirm { peer_fin, .. } => *peer_fin = true,
			Self::Run(run) => run.set_peer_fin(),
			Self::Slice(slice) => slice.peer_fin(),
			Self::Datagrams { .. } | Self::Drain { .. } => {}
		}
	}

	fn poll(
		&mut self,
		shared: &Shared,
		writer: &mut Writer<crate::transport::boxed::SendStream, Version>,
		waiter: &kio::Waiter,
	) -> Poll<Result<ControlFlow<()>, Error>> {
		loop {
			match self {
				Self::Confirm {
					subscribing, legacy, ..
				} => {
					let ietf = ready!(shared.peer_setup.poll_ietf(waiter));
					let track = match subscribing.poll_ok(waiter) {
						Poll::Ready(track) => track.map_err(|err| subscribing.refusal().unwrap_or_else(|| err.into())),
						Poll::Pending => {
							let consumer = ready!(Legacy::poll_datagrams(legacy, waiter));
							let Self::Confirm { msg, update, .. } = std::mem::replace(
								self,
								Self::Drain {
									children: Default::default(),
									_track: None,
								},
							) else {
								unreachable!()
							};
							*self = Self::datagrams(consumer, &msg, update);
							continue;
						}
					};
					let Self::Confirm {
						msg,
						bounds,
						latest,
						update,
						legacy,
						peer_fin,
						..
					} = std::mem::replace(
						self,
						Self::Drain {
							children: Default::default(),
							_track: None,
						},
					)
					else {
						unreachable!()
					};
					let mut track = match track {
						Ok(track) => track,
						Err(refusal) => {
							*self = Self::datagrams(Legacy::datagrams(legacy, refusal)?, &msg, update);
							continue;
						}
					};
					crate::ietf::flate::egress(track.info(), shared.version.has_compression())?;

					// Lite05+ accepts implicitly: no SUBSCRIBE_OK, the immutable properties
					// live in TRACK_INFO, and the resolved range arrives as
					// SUBSCRIBE_START/END from the run loop. Older drafts still acknowledge
					// with SUBSCRIBE_OK here.
					if !shared.version.has_track_stream() {
						let info = lite::SubscribeOk {
							priority: msg.priority,
							max_delay: Duration::ZERO,
							start_group: None,
							end_group: None,
						};
						writer.buffer(&lite::SubscribeResponse::Ok(info))?;
					}

					// Track-level subscriber priority and group order. SUBSCRIBE_UPDATE
					// messages broadcast new values to the run loop (so future groups inherit
					// them) and the in-flight group machines (so they update via
					// PriorityHandle::steer). Lite-07 ranges carry their own, by Range ID.
					let steerings = Steerings::new(shared.version, &msg.ranges);
					let steer_tx = kio::Producer::new(steerings.steer(msg.priority, msg.order));
					let timescale = track.info().timescale;
					let sub = Subscription::new(shared, &msg, track.name(), track.info(), ietf, &steer_tx);

					let latest = latest
						.max(track.latest_key())
						.max(track.peek_largest().map(|largest| largest.group));
					let floor = cursor_floor(shared.version, bounds.groups().start(), latest);
					let mut run = TrackRun::new(sub, track, bounds, floor, (steer_tx, steerings));
					// Object records tell a copy's own state, so each subscription sends its own.
					run.handover = (shared.handovers.get(msg.id)).filter(|_| !run.ctx.object_records);
					if let Some(handover) = &run.handover {
						handover.describe(run.track.info());
					}
					run.datagrams = LegacyDatagrams::join(legacy, msg.id, msg.priority, timescale);
					if let Some(update) = update {
						run.update(update);
					}
					if peer_fin {
						run.set_peer_fin();
					}
					*self = Self::Run(Box::new(run));
				}
				Self::Run(run) => {
					// One datagram a step, beside the groups.
					let sent = match &mut run.datagrams {
						Some(datagrams) => match datagrams.poll_send(shared, waiter) {
							Poll::Ready(sent) => sent,
							Poll::Pending => false,
						},
						None => false,
					};
					// The live edge reached the boundary, so SUBSCRIBE_END was already sent (or
					// the version predates the track stream). Drain the in-flight group
					// machines, then FIN. Lite-07 never gets here: the subscriber's FIN ends it.
					match run.poll_step(writer, waiter) {
						Poll::Ready(Ok(ControlFlow::Continue(()))) => {
							return Poll::Ready(Ok(ControlFlow::Continue(())));
						}
						Poll::Ready(Ok(ControlFlow::Break(()))) => {}
						// A read can fail with one group's verdict, as when the group placing a time start is
						// retracted: the reset ends the others too.
						Poll::Ready(Err(err)) => return Poll::Ready(Err(err.beyond_group())),
						Poll::Pending if sent => return Poll::Ready(Ok(ControlFlow::Continue(()))),
						Poll::Pending => return Poll::Pending,
					}
					let Self::Run(run) = std::mem::replace(
						self,
						Self::Drain {
							children: Default::default(),
							_track: None,
						},
					) else {
						unreachable!()
					};
					let TrackRun { children, track, .. } = *run;
					*self = Self::Drain {
						children,
						_track: Some(Box::new(track)),
					};
				}
				Self::Slice(slice) => {
					if ready!(slice.poll(shared, writer, waiter))?.is_break() {
						return Poll::Ready(Ok(ControlFlow::Break(())));
					}
					self.leave_slice(None);
				}
				Self::Drain { children, .. } => {
					ready!(children.poll(waiter));
					return Poll::Ready(Ok(ControlFlow::Break(())));
				}
				Self::Datagrams {
					consumer,
					id,
					priority,
					send,
				} => {
					if send.is_none() {
						let info = ready!(consumer.poll_info(waiter))?;
						let stats = consumer.delegate();
						*send = Some(DatagramSend::new(shared, *id, info, *priority, stats));
					}
					let send = send.as_mut().expect("set above");
					return match ready!(consumer.poll_recv_wire(waiter))? {
						Some((datagram, wire)) => {
							send.send(datagram, wire)?;
							Poll::Ready(Ok(ControlFlow::Continue(())))
						}
						None => {
							// A lite-05/06 subscriber reads a FIN as the end only after
							// SUBSCRIBE_END declared it, as a stream track's does. No stream
							// track holds groups below it, so every key is dropped, and the
							// subscriber settles without its tail grace.
							let (end, span) = DatagramEnd(send.end).settle(0);
							if let Some(span) = span {
								writer.buffer(&lite::SubscribeResponse::Drop(lite::SubscribeDrop { groups: span }))?;
							}
							writer.buffer(&lite::SubscribeResponse::End(lite::SubscribeEnd { group: end }))?;
							Poll::Ready(Ok(ControlFlow::Break(())))
						}
					};
				}
			}
		}
	}
}

impl SubscribeServe {
	/// Open the model subscription for `msg`'s `bounds`.
	///
	/// One subscriber for the whole subscription, so a track opens exactly one (no duplicate
	/// demand).
	pub(super) fn subscribe(
		msg: lite::Subscribe<'static>,
		bounds: Bounds,
		track: &track::Consumer,
		latest: Option<u64>,
		update: Option<LiveUpdate>,
		legacy: Option<Box<Legacy>>,
	) -> Self {
		let subscribing = track.subscribe(bounds.groups()).into_inner();
		Self::Confirm {
			msg: Box::new(msg),
			bounds,
			subscribing,
			latest,
			update,
			legacy,
			peer_fin: false,
		}
	}

	/// Answer a slice through a subscription instead; see [`SliceServe::subscribe`].
	fn leave_slice(&mut self, update: Option<LiveUpdate>) {
		let drained = Self::Drain {
			children: Default::default(),
			_track: None,
		};
		let Self::Slice(slice) = std::mem::replace(self, drained) else {
			unreachable!("only a slice is left")
		};
		*self = slice.subscribe(update);
	}

	/// Serve `msg` from the name's datagram track, at the priority of its latest `update`.
	pub(super) fn datagrams(
		mut consumer: datagram::Consumer,
		msg: &lite::Subscribe<'static>,
		update: Option<LiveUpdate>,
	) -> Self {
		let priority = update.map_or(msg.priority, |update| update.priority);
		consumer.set_priority(priority);
		Self::Datagrams {
			consumer,
			id: msg.id,
			priority,
			send: None,
		}
	}
}

/// Answers a lite-05/06 FETCH stream: one group, or a slice of its frames, streamed in
/// order and closed with a bare FIN.
#[cfg_attr(
	not(target_arch = "wasm32"),
	expect(
		clippy::large_enum_variant,
		reason = "a state machine's enum is its storage: one transient instance per stream, so the big variant is the working state, not padding held in bulk"
	)
)]
pub(super) enum FetchServe {
	/// Waiting for the fetched group, from the cache or upstream.
	Fetch {
		msg: lite::Fetch<'static>,
		fetching: track::Fetching,
	},
	/// Streaming the group's frames in order, their times counted from 0.
	Serve {
		group: group::Consumer,
		/// Where the reply ranks against the session's group streams, held until it ends.
		rank: FetchRank,
		stamp: Option<Stamp>,
		clock: lite::Clock,
		frame: Option<frame::Consumer>,
		chunk: Option<crate::frame::Payload>,
		batch: Box<Objects>,
		batch_pos: usize,
	},
}

impl Request for FetchServe {
	const KIND: &'static str = "fetch";
	// The response carries no header, so a run cut short would read as whole. Released
	// clients keep their side open until the reply ends, so a FIN reads as leaving.
	const GRACEFUL: bool = false;
	const DATA: bool = true;
	const HOLDS: bool = false;
	type Message = lite::Fetch<'static>;
	type Update = NoUpdate;

	fn decode(r: &mut Decoder<'_>, version: Version) -> Result<Self::Message, DecodeError> {
		lite::Fetch::decode(r, version).map(lite::Fetch::into_owned)
	}

	fn target(msg: &Self::Message) -> (&crate::Path, &str) {
		(&msg.broadcast, &msg.track)
	}

	fn take_track(msg: &mut Self::Message) -> Cow<'static, str> {
		std::mem::take(&mut msg.track)
	}

	fn identity(_: &Self::Message) -> Option<&crate::Identity> {
		None
	}

	fn node(_: &Self::Message) -> Option<crate::route::NodeName> {
		None
	}

	fn start(
		_: &Shared,
		msg: Self::Message,
		track: &str,
		broadcast: crate::broadcast::Consumer,
	) -> Result<Self, Error> {
		let fetching = broadcast
			.track(track)?
			.fetch_range(
				msg.group,
				track::FetchOptions {
					options: group::Fetch {
						priority: msg.priority,
						frame_start: msg.start_frame,
						..Default::default()
					},
					end: msg.end_frame.and_then(|end| end.checked_add(1)),
				},
			)
			.into_inner();
		Ok(Self::Fetch { msg, fetching })
	}

	fn update(&mut self, update: NoUpdate) {
		match update {}
	}

	fn stale(self) -> Option<group::Consumer> {
		match self {
			Self::Fetch { .. } => None,
			Self::Serve { group, .. } => Some(group),
		}
	}

	fn poll(
		&mut self,
		shared: &Shared,
		writer: &mut Writer<crate::transport::boxed::SendStream, Version>,
		waiter: &kio::Waiter,
	) -> Poll<Result<ControlFlow<()>, Error>> {
		loop {
			match self {
				Self::Fetch { msg, fetching } => {
					// A cache hit or a fill from upstream may hand back a cursor at frame 0, so
					// position it before checking it starts where the request does.
					let group = ready!(kio::Task::poll(fetching, waiter))?.with_range(msg.start_frame..);
					// The response carries no header, so a run starting elsewhere would read as
					// the one requested: serve only a range this cursor covers exactly.
					if group.index() != msg.start_frame {
						return Poll::Ready(Err(Error::Lagged));
					}
					// The end caps only what this reply serves; the cached group stays whole for
					// anyone else.
					let mut group = group.with_end(msg.end_frame.and_then(|end| end.checked_add(1)));
					writer.bill(group.delegate());
					let rank = FetchRank::new(shared, writer, msg);
					// Matches the timescale TRACK_INFO declared for the track.
					let stamp = Stamp::new(shared.version, group.timescale());
					let clock = lite::Clock::new(shared.version, group.start, msg.start_frame);
					*self = Self::Serve {
						group,
						rank,
						stamp,
						clock,
						frame: None,
						chunk: None,
						batch: Box::default(),
						batch_pos: 0,
					};
				}
				Self::Serve {
					group,
					rank,
					stamp,
					clock,
					frame,
					chunk,
					batch,
					batch_pos,
				} => loop {
					rank.poll(writer, waiter);
					// Parked on the transport, the group's budget still applies, as it does to a
					// subscription's Group Stream: flow control must not pin a stale reply.
					let Poll::Ready(flushed) = writer.poll_flush(waiter) else {
						return poll_given_up(group, waiter).map_or(Poll::Pending, |err| Poll::Ready(Err(err)));
					};
					flushed?;
					if let Some(pending) = chunk {
						let Poll::Ready(written) = writer.poll_write(waiter, pending) else {
							return poll_given_up(group, waiter).map_or(Poll::Pending, |err| Poll::Ready(Err(err)));
						};
						written?;
						if !bytes::Buf::has_remaining(pending) {
							*chunk = None;
						}
					} else if let Some(pending) = frame {
						match ready!(pending.poll_read_chunk(waiter))? {
							Some(next) => *chunk = Some(next.into()),
							None => *frame = None,
						}
					} else if *batch_pos < batch.len() {
						let batched = &mut batch[*batch_pos];
						if let Some(fields) = &batched.fields {
							crate::ietf::flate::egress_object(&fields.properties, group.ietf(), false)?;
						}
						buffer_frame_info(
							writer,
							shared.version,
							batched.frame.timestamp,
							Body::new(false, batched.frame.payload.len() as u64, batched.inflated),
							*stamp,
							clock,
						)?;
						let payload = std::mem::take(&mut batched.frame.payload);
						if !payload.is_empty() {
							*chunk = Some(payload);
						}
						*batch_pos += 1;
						group.keep_alive();
					} else {
						match group.poll_read_objects(waiter, batch) {
							Poll::Ready(Ok(count)) if count > 0 => {
								*batch_pos = 0;
								return Poll::Ready(Ok(ControlFlow::Continue(())));
							}
							// The group, or the slice the request names, ended: the FIN follows.
							Poll::Ready(Ok(_)) => return Poll::Ready(Ok(ControlFlow::Break(()))),
							Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
							Poll::Pending if !group.saw_partial() => return Poll::Pending,
							Poll::Pending => {}
						}
						// A frame still arriving streams in chunks rather than waiting whole.
						match ready!(group.poll_next_frame(waiter))? {
							Some(next) => {
								if let Some(fields) = &next.fields {
									crate::ietf::flate::egress_object(&fields.properties, group.ietf(), false)?;
								}
								buffer_frame_info(
									writer,
									shared.version,
									next.timestamp,
									Body::new(false, next.size, next.inflated),
									*stamp,
									clock,
								)?;
								*frame = Some(next);
								return Poll::Ready(Ok(ControlFlow::Continue(())));
							}
							None => return Poll::Ready(Ok(ControlFlow::Break(()))),
						}
					}
				},
			}
		}
	}
}

/// Where a FETCH reply ranks: the accepted stream starts at control priority, which would
/// let a history fetch starve live media, so it moves beside the session's group streams.
pub(super) enum FetchRank {
	/// In a send group at the request's priority, as a subscription's groups are.
	Group { _group: GroupOf<Transport> },
	/// In the session-wide queue, on a transport without send groups.
	Queue(PriorityHandle),
}

impl FetchRank {
	pub(super) fn new(
		shared: &Shared,
		writer: &mut Writer<crate::transport::boxed::SendStream, Version>,
		msg: &lite::Fetch<'static>,
	) -> Self {
		// A FETCH carries no publisher priority or subscription; it ranks as subscription 0's
		// group would, which only matters against a tie.
		match shared.session.send_group(crate::priority::group(msg.priority, 0)) {
			Some(group) => {
				writer.set_group(&group);
				writer.set_priority(crate::priority::in_group(msg.group, msg.start_frame, Order::Descending));
				Self::Group { _group: group }
			}
			None => {
				let mut handle = shared
					.priority
					.insert(Priority::new(msg.priority, 0, msg.group).with_start(msg.start_frame));
				writer.set_priority(handle.send_order().into());
				Self::Queue(handle)
			}
		}
	}

	/// Follow the queue as other streams join or leave it.
	pub(super) fn poll(
		&mut self,
		writer: &mut Writer<crate::transport::boxed::SendStream, Version>,
		waiter: &kio::Waiter,
	) {
		if let Self::Queue(handle) = self {
			while let Poll::Ready(rank) = handle.poll_next(waiter) {
				writer.set_priority(PriorityHandle::send_order_of(rank).into());
			}
		}
	}
}

/// What [`recv_next`] pulled from the one subscriber: the next group to serve, the track
/// declaring its exclusive final key, or the track finishing (the live edge having
/// reached that boundary).
pub(super) enum Recv {
	Group(group::Consumer),
	Boundary(lite::SubscribeEnd),
	Finished,
}

/// The group boundary SUBSCRIBE_END carries. Lite cannot name a frame, so a mid-group end
/// rounds up past its group, whose own stream FIN says where it stops.
pub(super) fn final_key(end: track::Position) -> u64 {
	end.final_key().unwrap_or(u64::MAX)
}

/// Poll a single [`track::Subscriber`] for the next group (cap-aware, as an arrival read).
///
/// Groups are served as an arrival read (`poll_recv_group`) serves them, not by a key cursor:
/// of the groups held unread, the first in the subscription's Group Order, and never past a
/// lower one that lands late. On a relay, a burst can be ingested micro-reordered by the
/// upstream leg, and a key cursor would then permanently skip the older group even though it
/// is cached and in demand. Staleness is governed by max age and the subscriber's max delay,
/// not arrival raciness.
///
/// The cursor hands out groups as `admit` says, leaving the rest in the cache; unless it
/// admits all, it then never reports [`Recv::Finished`].
///
/// When `emit_boundary` is set, a declared-but-not-yet-reached final key surfaces as
/// [`Recv::Boundary`] in an idle moment (after groups), so the caller can send
/// SUBSCRIBE_END as soon as the ending is known rather than waiting for the live edge to reach
/// it. The caller clears `emit_boundary` after the first boundary so it fires once.
pub(super) fn poll_recv_next(
	track: &mut track::Subscriber,
	admit: Admit,
	emit_boundary: bool,
	waiter: &kio::Waiter,
) -> Poll<Result<Recv, Error>> {
	{
		let mut groups_finished = false;
		let next = match admit {
			Admit::All => track.poll_recv_group(waiter),
			Admit::Best => track.poll_recv_group_above(None, waiter),
			Admit::Above(waiting) => track.poll_recv_group_above(Some(waiting), waiter),
			Admit::None => Poll::Pending,
		};
		match next {
			Poll::Ready(Ok(Some(group))) => return Poll::Ready(Ok(Recv::Group(group))),
			Poll::Ready(Ok(None)) => groups_finished = true,
			Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
			Poll::Pending => {}
		}
		// No live data ready: report the boundary (if declared) before signalling Finished, so a
		// future boundary reaches the subscriber while the trailing groups are still in flight.
		if emit_boundary && let Poll::Ready(res) = track.poll_finished(waiter) {
			return Poll::Ready(res.map(|end| Recv::Boundary(lite::SubscribeEnd { group: final_key(end) })));
		}
		if groups_finished {
			return Poll::Ready(Ok(Recv::Finished));
		}
		Poll::Pending
	}
}

/// The async form of [`poll_recv_next`], for callers with nothing else to poll.
#[cfg(test)]
pub(super) async fn recv_next(track: &mut track::Subscriber, emit_boundary: bool) -> Result<Recv, Error> {
	kio::wait(|waiter| poll_recv_next(track, Admit::All, emit_boundary, waiter)).await
}

/// Bound `group` to what this subscription asked for, or `None` when it cannot be served
/// at all. Its read stops at the frame a range ends partway through it when `capped`, as
/// lite-06 does; a lite-07 stream stops there itself, its read left free to see the group end.
///
/// Frame bounds qualify the start and end group only; everything in between is served
/// whole. A copy missing frames asked for reads them from upstream, as a cache only makes
/// things faster. `None` means nothing upstream can supply them and the subscriber never
/// asked for a partial group, so it must be skipped: a group is the unit of decodability,
/// and only the subscriber knows whether a partial one is any use to it.
pub(super) fn position_group(group: group::Consumer, frames: &Frames, capped: bool) -> Option<group::Consumer> {
	if !servable(&group, frames) {
		return None;
	}
	let expected = frames.start(group.start);
	let end = frames.end(group.start).filter(|_| capped);
	Some(group.with_end(end).fetching_from(expected))
}

/// Whether [`position_group`] can serve `group` at all.
pub(super) fn servable(group: &group::Consumer, frames: &Frames) -> bool {
	group.fetches_from(frames.start(group.start))
}

/// The frame bounds of a subscription, which the model leaves to the publisher: it reads
/// whole groups.
///
/// A frame bound qualifies the group its range starts or ends at, so everything in between
/// is served whole.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Frames {
	/// Each group a range starts partway through, and the first frame it serves of it.
	pub(super) first: Vec<(u64, u64)>,
	/// Each group a range ends partway through, and the frame it stops before, by group.
	pub(super) stops: Vec<(u64, u64)>,
}

impl Frames {
	/// The first frame to serve of `group`: 0 unless the range starts partway through it.
	pub(super) fn start(&self, group: u64) -> u64 {
		(self.first.iter())
			.find(|(at, _)| *at == group)
			.map_or(0, |(_, first)| *first)
	}

	/// The frame to stop `group` before, or `None` for all of it.
	pub(super) fn end(&self, group: u64) -> Option<u64> {
		end_of(&self.stops, group)
	}
}

/// A subscription's requested ranges, in the model's whole groups, with the frame bounds
/// the model leaves to [`position_group`].
#[derive(Debug)]
pub(super) struct Bounds {
	pub(super) ranges: Vec<crate::track::Range>,
	pub(super) frames: Frames,
	/// Lite-07: each range starting partway through a group, by its index in `ranges`, with
	/// that group and the first frame of it. [`Frames::first`] keeps those no other range
	/// covers.
	pub(super) positions: std::collections::BTreeMap<u64, (u64, u64)>,
	/// Lite-07: the group each live join already placed starts at, by its index in `ranges`
	/// (see [`lite::Anchor::Joined`]).
	pub(super) placed: std::collections::BTreeMap<u64, u64>,
	/// The max age of each live join that starts at the latest group yet keeps the later ones
	/// too, by its index in `ranges`, which holds it as [`Start::LATEST`] until it is placed; see
	/// [`TrackRun::keep_joined`].
	///
	/// [`Start::LATEST`]: crate::track::Start::LATEST
	pub(super) joining: std::collections::BTreeMap<u64, Option<Duration>>,
	/// Each range ending partway through a group, by its index in `ranges`, with that group
	/// and the frame it stops before. [`Frames::stops`] keeps those no other range covers.
	pub(super) stops: std::collections::BTreeMap<u64, (u64, u64)>,
	/// The ranges with no end, by their index in `ranges`. One there may still be empty, which
	/// follows the live edge all the same but which the model holds as [`Range::EMPTY`].
	///
	/// [`Range::EMPTY`]: crate::track::Range::EMPTY
	pub(super) open: BTreeSet<u64>,
}

/// The reserved group key: no group ever has it, so a range placed there covers none. The model
/// holds only keys a group can have.
pub(super) const RESERVED: u64 = u64::MAX;

impl Bounds {
	/// Read `ranges` as they arrived. Group IDs are group starts, so an absolute anchor and a
	/// time anchor both name a start. Lite-07 carries times, both ends inclusive, and a start
	/// partway through a group as an absolute one.
	///
	/// A `legacy` wire (one without ranges) carries only absolute anchors, and its range with
	/// no start takes the one [`Self::legacy`] gives.
	///
	/// A range placed at the [`RESERVED`] key is empty, and one stopping partway through it stops
	/// before it.
	pub(super) fn new(ranges: &[lite::Range], legacy: Option<lite::Anchor>) -> Self {
		use crate::track::{Range, Start};

		let mut bounds = Self {
			ranges: Vec::with_capacity(ranges.len()),
			frames: Frames::default(),
			positions: Default::default(),
			placed: Default::default(),
			joining: Default::default(),
			stops: Default::default(),
			open: Default::default(),
		};
		for range in ranges {
			if range.end.is_none() {
				bounds.open.insert(bounds.ranges.len() as u64);
			}
			// Empty partway through a group, which whole groups can't say: keep its place,
			// covering no group and narrowing no frame of one.
			if let (
				Some(lite::Anchor::Absolute(start) | lite::Anchor::Joined { at: start, .. }),
				Some(lite::Anchor::Absolute(end)),
			) = (range.start, range.end)
				&& end <= start
			{
				bounds.ranges.push(Range::EMPTY);
				continue;
			}
			// Before lite-07, one max age bounds the whole subscription, a named start included:
			// that start is a live join placed there, as lite-07 says with a Joined anchor.
			let legacy_max = match legacy {
				Some(lite::Anchor::Live { max: Some(max), .. }) => Some(max),
				_ => None,
			};
			let mut joining = None;
			let start = match range.start.or(legacy) {
				None => Start::Oldest,
				Some(lite::Anchor::Absolute(_)) if legacy_max.is_some() => Start::live(legacy_max),
				Some(lite::Anchor::Absolute(position)) => Start::Time(position.group),
				Some(lite::Anchor::Time(time)) => Start::Time(time),
				// Lite01/02, and TEMPORARY MIGRATION: a deployed 0.22.0..0.22.4 lite-07 peer, whose
				// `Min Age` of 0 asks no group from before it joined. On the next bump after 0.23,
				// delete the lite-07 case, with `lite::Anchor::Live::latest`.
				Some(lite::Anchor::Live { latest: true, max }) if max != Some(Duration::ZERO) => {
					joining = Some(max);
					Start::LATEST
				}
				// One placed already starts where it was, and expires under its max age.
				Some(lite::Anchor::Live { max, .. } | lite::Anchor::Joined { max, .. }) => Start::live(max),
			};
			let position = match range.start {
				Some(lite::Anchor::Absolute(start) | lite::Anchor::Joined { at: start, .. }) if start.frame != 0 => {
					Some((start.group, start.frame))
				}
				_ => None,
			};
			// A position matches the exact group, never falling back to an earlier group whose span
			// contains it, so place it directly: a legacy start names the first group at or after
			// it alike.
			let joined = match range.start {
				Some(lite::Anchor::Joined { at, .. } | lite::Anchor::Absolute(at)) => Some(at.group),
				_ => None,
			};
			if joined == Some(RESERVED) || start == Start::Time(RESERVED) {
				bounds.ranges.push(Range::EMPTY);
				continue;
			}
			let mut stop = None;
			let end = match range.end {
				None => None,
				Some(lite::Anchor::Absolute(end)) => match end.frame {
					_ if end.group == RESERVED => Some(RESERVED - 1),
					0 => match end.group.checked_sub(1) {
						Some(group) => Some(group),
						// An exclusive end at group 0 holds nothing, whatever the start.
						None => {
							bounds.ranges.push(Range::EMPTY);
							continue;
						}
					},
					// A mid-group end includes its group, up to the frame before it.
					frame => {
						stop = Some((end.group, frame));
						Some(end.group)
					}
				},
				Some(lite::Anchor::Time(end)) => Some(end),
				// Only a start may join live, which decoding enforces.
				Some(lite::Anchor::Live { .. } | lite::Anchor::Joined { .. }) => {
					bounds.ranges.push(Range::EMPTY);
					continue;
				}
			};
			let range = Range {
				start,
				end,
				priority: range.priority,
				order: range.order,
			};
			if range.is_empty() || matches!((joined, end), (Some(group), Some(end)) if end < group) {
				bounds.ranges.push(Range::EMPTY);
				continue;
			}
			// One ending before the group it starts partway through covers nothing, so it starts
			// no group partway, and an empty one stops none.
			if let Some((group, frame)) = position {
				bounds.positions.insert(bounds.ranges.len() as u64, (group, frame));
			}
			if let Some(group) = joined {
				bounds.placed.insert(bounds.ranges.len() as u64, group);
			}
			if let Some(max) = joining {
				bounds.joining.insert(bounds.ranges.len() as u64, max);
			}
			if let Some(stop) = stop {
				bounds.stops.insert(bounds.ranges.len() as u64, stop);
			}
			bounds.ranges.push(range);
		}
		// As asked: lite-07 bounds them anew by where each range is placed (see
		// [`TrackRun::place_frames`]).
		let covers = || bounds.ranges.iter().filter_map(covered);
		bounds.frames.first = first_frames(bounds.positions.values().copied(), covers());
		bounds.frames.stops = stops(bounds.stops.values().copied(), covers());
		bounds
	}

	/// The start a range with none takes on a `version` before lite-07, where one
	/// `Subscriber Max Age` bounds the whole subscription, `None` for the oldest group, as on
	/// lite-07, which carries one on each live start instead.
	///
	/// Lite01/02 carry no max age, so theirs joins at the latest group, and its groups expire
	/// only at the publisher's max age: a range from the oldest group would have a relay's route
	/// replay everything it retains. Later wires take every group still within their max age, or
	/// every group with none. Lite-06 resolves it there. On lite03-05 an absent start is the
	/// latest group, which [`TrackRun::start`] places as the floor once the source's feed says
	/// where it starts, so a group arriving ahead of an older one doesn't drop it, as a live
	/// join placed at the first arrival would. A named start with a max age is a live join
	/// placed there; without one, a history floor bounded by the publisher's max age.
	pub(super) fn legacy(version: Version, max_delay: Option<Duration>) -> Option<lite::Anchor> {
		match version {
			Version::Lite01 | Version::Lite02 => Some(lite::Anchor::Live {
				latest: true,
				max: None,
			}),
			_ if version.has_ranges() => None,
			_ => max_delay.map(|max| lite::Anchor::live(Some(max))),
		}
	}

	/// Whether a subscription to these ranges over `version` is answered once they are
	/// covered, even with no group to resolve its start: lite-07 with every range bounded.
	pub(super) fn ends(&self, version: Version) -> bool {
		version.has_ranges() && self.open.is_empty()
	}

	/// The model's preferences for these ranges. A read of history the track reached adds no
	/// demand: the publisher's own fetches answer it. An empty range with no end asks for the live
	/// edge its answer names.
	pub(super) fn groups(&self) -> crate::track::Subscription {
		crate::track::Subscription {
			placed: self.placed.clone(),
			session: true,
			feed: self.hollow(),
			..crate::track::Subscription::default().with_ranges(self.ranges.iter().copied())
		}
	}

	/// Whether some range follows the live edge while covering no group.
	pub(super) fn hollow(&self) -> bool {
		(0..)
			.zip(&self.ranges)
			.any(|(index, range)| range.is_empty() && self.open.contains(&index))
	}

	/// These ranges by the Range IDs `ids` give them, in order.
	pub(super) fn requested(&self, ids: impl IntoIterator<Item = u64>) -> Requested {
		let mut requested = Requested::default();
		for ((index, range), id) in (0..).zip(&self.ranges).zip(ids) {
			let open = self.open.contains(&index);
			requested.insert(id, *range, self.placed.get(&index).copied(), open);
		}
		requested
	}
}

/// The groups `range` may cover as asked: from its time, or from any group without one, through
/// its end. `None` when it covers none.
pub(super) fn covered(range: &crate::track::Range) -> Option<std::ops::RangeInclusive<u64>> {
	(!range.is_empty()).then(|| range.time().unwrap_or(0)..=range.end.unwrap_or(u64::MAX))
}

/// The frame starts of `positions` that apply among ranges covering `covers`, none empty: a
/// group delivers once across the ranges, so a frame start applies only to a group no other
/// range may cover, since another range's would ask for it from frame 0. A peer may send
/// thousands of ranges, so this sorts their bounds once rather than scanning them per position,
/// and costs nothing while no range starts partway through a group.
pub(super) fn first_frames(
	positions: impl IntoIterator<Item = (u64, u64)>,
	covers: impl IntoIterator<Item = std::ops::RangeInclusive<u64>>,
) -> Vec<(u64, u64)> {
	let mut positions: Vec<_> = positions.into_iter().collect();
	if positions.is_empty() {
		return positions;
	}
	// A range covers a group unless it starts past it or ends before it. None does both, so the
	// ranges covering a group are the rest less those two counts.
	let (mut starts, mut ends): (Vec<_>, Vec<_>) = (covers.into_iter()).map(|groups| groups.into_inner()).unzip();
	starts.sort_unstable();
	ends.sort_unstable();
	positions.retain(|(group, _)| {
		let started = starts.partition_point(|start| start <= group);
		let before = ends.partition_point(|end| end < group);
		started - before <= 1
	});
	positions
}

/// The frame `group` stops before among `stops`, sorted by group, or `None` for all of it.
pub(super) fn end_of(stops: &[(u64, u64)], group: u64) -> Option<u64> {
	let index = stops.binary_search_by_key(&group, |(at, _)| *at).ok()?;
	Some(stops[index].1)
}

/// The frame ends of `stops` that apply among ranges covering `covers`, sorted by group: as for
/// [`first_frames`], only a group no other range may cover stops partway through.
pub(super) fn stops(
	stops: impl IntoIterator<Item = (u64, u64)>,
	covers: impl IntoIterator<Item = std::ops::RangeInclusive<u64>>,
) -> Vec<(u64, u64)> {
	let mut stops = first_frames(stops, covers);
	stops.sort_unstable();
	stops
}

/// A subscription's requested ranges in the model's whole groups, by Range ID, with the
/// bounds the read cursor takes from them counted, so an edit moves them in what it costs.
#[derive(Debug, Default)]
pub(super) struct Requested {
	pub(super) ranges: std::collections::BTreeMap<u64, crate::track::Range>,
	/// The group each live join already placed starts at, by Range ID.
	pub(super) placed: std::collections::BTreeMap<u64, u64>,
	/// The time starts of the non-empty ranges, and how many of them start otherwise.
	starts: std::collections::BTreeMap<u64, usize>,
	unnamed: usize,
	/// The time ends of the non-empty ranges, and how many of them end otherwise.
	ends: std::collections::BTreeMap<u64, usize>,
	unbounded: usize,
	/// The Range IDs of the ranges with no end; see [`Bounds::open`].
	pub(super) open: BTreeSet<u64>,
	/// Those of them covering no group; see [`Bounds::hollow`].
	pub(super) hollow: BTreeSet<u64>,
}

impl Requested {
	#[cfg(test)]
	pub(super) fn new(ranges: impl IntoIterator<Item = (u64, crate::track::Range)>) -> Self {
		let mut requested = Self::default();
		for (id, range) in ranges {
			requested.insert(id, range, None, range.end.is_none());
		}
		requested
	}

	/// Hold `range` under Range ID `id`, a live join `placed` at that group, asked with no end
	/// when `open`.
	pub(super) fn insert(&mut self, id: u64, range: crate::track::Range, placed: Option<u64>, open: bool) {
		self.remove(id);
		if open {
			self.open.insert(id);
			if range.is_empty() {
				self.hollow.insert(id);
			}
		}
		if let Some(group) = placed {
			self.placed.insert(id, group);
		}
		self.count(&range, placed, 1);
		self.ranges.insert(id, range);
	}

	pub(super) fn remove(&mut self, id: u64) {
		if let Some(range) = self.ranges.remove(&id) {
			let placed = self.placed.remove(&id);
			self.open.remove(&id);
			self.hollow.remove(&id);
			self.count(&range, placed, -1);
		}
	}

	fn count(&mut self, range: &crate::track::Range, placed: Option<u64>, delta: isize) {
		let tally = |counts: &mut std::collections::BTreeMap<u64, usize>, key: u64| {
			let count = counts.entry(key).or_default();
			*count = count.checked_add_signed(delta).expect("a counted range");
			if *count == 0 {
				counts.remove(&key);
			}
		};
		let shift = |count: &mut usize| *count = count.checked_add_signed(delta).expect("a counted range");
		if range.is_empty() {
			return;
		}
		match placed.or(range.time()) {
			Some(start) => tally(&mut self.starts, start),
			None => shift(&mut self.unnamed),
		}
		match range.end {
			Some(last) => tally(&mut self.ends, last),
			None => shift(&mut self.unbounded),
		}
	}

	/// The lowest group the ranges name, `None` unless each names its start; see
	/// [`crate::track::Subscription::start`].
	pub(super) fn start(&self) -> Option<u64> {
		match self.unnamed {
			0 => self.starts.first_key_value().map(|(start, _)| *start),
			_ => None,
		}
	}

	/// The exclusive end past every range, `None` when one is open or counts back; see
	/// [`crate::track::Subscription::end`].
	pub(super) fn end(&self) -> Option<u64> {
		match self.unbounded {
			0 => self
				.ends
				.last_key_value()
				.map_or(Some(0), |(last, _)| last.checked_add(1)),
			_ => None,
		}
	}

	/// Whether every range has an end; see [`Bounds::ends`].
	pub(super) fn bounded(&self) -> bool {
		self.open.is_empty()
	}

	/// One past the highest Range ID held.
	#[cfg(test)]
	pub(super) fn next(&self) -> u64 {
		self.ranges.last_key_value().map_or(0, |(id, _)| id + 1)
	}
}

/// The part of each group's rank a SUBSCRIBE_UPDATE can move.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Steer {
	/// The subscription's as a whole: what a group no live range wants goes out at, and the
	/// order the cursor hands groups out in.
	pub(super) priority: i8,
	order: Order,
	/// Lite-07: whether the live ranges rank groups at more than one policy, so the next group
	/// in the subscription's order may not be its best.
	pub(super) mixed: bool,
	/// Lite-07: the narrowest budget among the live ranges.
	pub(super) narrowest: Option<Duration>,
}

/// A stream owns its membership, so reopening a group always starts from the current window.
/// Only the widest budget at each policy can win, and only if it outlasts all better ones.
#[derive(Default)]
pub(super) struct Membership {
	pub(super) ranges: BTreeMap<u64, Steering>,
	policies: BTreeMap<lite::Policy, BTreeMap<Duration, usize>>,
	pub(super) frontier: Arc<[Steering]>,
}

impl Membership {
	pub(super) fn set(&mut self, id: u64, next: Option<Steering>) {
		if let Some(old) = self.ranges.remove(&id) {
			let budgets = self.policies.get_mut(&old.policy).expect("counted policy");
			let count = budgets.get_mut(&old.budget).expect("counted budget");
			*count -= 1;
			if *count == 0 {
				budgets.remove(&old.budget);
			}
			if budgets.is_empty() {
				self.policies.remove(&old.policy);
			}
		}
		if let Some(steering) = next {
			self.ranges.insert(id, steering);
			*self
				.policies
				.entry(steering.policy)
				.or_default()
				.entry(steering.budget)
				.or_default() += 1;
		}
	}

	pub(super) fn publish(&mut self) {
		let mut best = Vec::<Steering>::new();
		for (&policy, budgets) in self.policies.iter().rev() {
			let (&budget, _) = budgets.last_key_value().expect("counted policy");
			if best.last().is_none_or(|top| top.budget < budget) {
				best.push(Steering { policy, budget });
				if budget == Duration::MAX {
					break;
				}
			}
		}
		self.frontier = best.into();
	}
}

/// Lite-07: each live range's [`Steering`] by Range ID, with their policies and budgets
/// counted, so an update costs the ranges it names rather than every live one.
#[derive(Debug, Default)]
pub(super) struct Steerings {
	pub(super) ranges: std::collections::BTreeMap<u64, Steering>,
	policies: std::collections::BTreeMap<(std::cmp::Reverse<i8>, std::cmp::Reverse<Order>), usize>,
	pub(super) budgets: std::collections::BTreeMap<Duration, usize>,
}

impl Steerings {
	/// The ranges of a lite-07 SUBSCRIBE, by Range ID from 0; none on an earlier wire, which
	/// carries one policy for the whole subscription.
	pub(super) fn new(version: Version, ranges: &[lite::Range]) -> Self {
		let mut this = Self::default();
		if version.has_ranges() {
			for (id, range) in (0..).zip(ranges) {
				this.insert(id, Steering::of(range));
			}
		}
		this
	}

	pub(super) fn insert(&mut self, id: u64, steering: Steering) {
		if let Some(replaced) = self.ranges.insert(id, steering) {
			self.uncount(replaced);
		}
		*self.policies.entry(steering.policy.rank()).or_default() += 1;
		*self.budgets.entry(steering.budget).or_default() += 1;
	}

	pub(super) fn remove(&mut self, id: u64) {
		if let Some(removed) = self.ranges.remove(&id) {
			self.uncount(removed);
		}
	}

	fn uncount(&mut self, steering: Steering) {
		fn uncount<K: Ord>(counts: &mut std::collections::BTreeMap<K, usize>, key: K) {
			if let std::collections::btree_map::Entry::Occupied(mut held) = counts.entry(key) {
				*held.get_mut() -= 1;
				if *held.get() == 0 {
					held.remove();
				}
			}
		}
		uncount(&mut self.policies, steering.policy.rank());
		uncount(&mut self.budgets, steering.budget);
	}

	/// The steer of a subscription at `priority` and `order` as a whole, over these ranges.
	pub(super) fn steer(&self, priority: i8, order: Order) -> Steer {
		Steer {
			priority,
			order,
			mixed: self.policies.len() > 1,
			narrowest: self.budgets.first_key_value().map(|(budget, _)| *budget),
		}
	}
}

/// What one lite-07 range ranks its groups by: its policy, until a group ages past its budget.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Steering {
	pub(super) policy: lite::Policy,
	pub(super) budget: Duration,
}

impl Steering {
	/// `range` as it now reads, a retune included.
	pub(super) fn of(range: &lite::Range) -> Self {
		let max = match range.start {
			Some(lite::Anchor::Live { max, .. } | lite::Anchor::Joined { max, .. }) => max,
			_ => None,
		};
		Self {
			policy: range.policy(),
			budget: max.unwrap_or(Duration::MAX),
		}
	}
}

impl Steer {
	/// The subscription's priority and order as a whole.
	pub(super) fn whole(&self) -> lite::Policy {
		lite::Policy {
			priority: self.priority,
			order: self.order,
		}
	}

	/// The policy a group goes out at, `covers` being the ranges covering it, each at its
	/// current budget, and `aged` the widest budget it is known to have aged past: the highest
	/// priority among the ranges still wanting it, at that priority's order, newest first
	/// breaking a tie. The subscription's as a whole when no range with a policy wants it.
	///
	/// Also returns the budget whose aging may lower that policy, `None` once none can: a
	/// range ranked below it wanting the group for longer.
	pub(super) fn serving(&self, covers: &[Steering], aged: Option<Duration>) -> (lite::Policy, Option<Duration>) {
		let first = covers.partition_point(|entry| aged.is_some_and(|age| entry.budget <= age));
		match covers.get(first) {
			Some(top) => (top.policy, (first + 1 < covers.len()).then_some(top.budget)),
			None => (self.whole(), None),
		}
	}
}

/// The policy `group` goes out at now, as `steer` and how far the group `aged` past the
/// budgets of `covers` set it, registering `waiter` for the aging that would lower it.
pub(super) fn poll_policy(
	steer: &Steer,
	covers: &[Steering],
	aged: &mut Option<Duration>,
	group: &group::Consumer,
	waiter: &kio::Waiter,
) -> lite::Policy {
	loop {
		let (policy, lasts) = steer.serving(covers, *aged);
		match lasts {
			Some(budget) if group.poll_aged(budget, waiter) => *aged = Some(budget),
			_ => return policy,
		}
	}
}

/// A lite-07 subscription's send groups, one per subscriber priority its groups go out at,
/// each made as a group first goes out at it: a group's priority falls as it ages past the
/// ranges ranked above, so the subscription's streams rank in more than one.
pub(super) struct SendGroups {
	session: Transport,
	/// The publisher's priority for the track, which breaks subscriber priority ties.
	publisher: i8,
	groups: Mutex<std::collections::BTreeMap<i8, GroupOf<Transport>>>,
}

impl SendGroups {
	/// The groups of `session`, `group` among them at the subscriber `priority`.
	pub(super) fn new(session: Transport, publisher: i8, priority: i8, group: GroupOf<Transport>) -> Self {
		Self {
			session,
			publisher,
			groups: Mutex::new([(priority, group)].into()),
		}
	}

	/// The send group at the subscriber `priority`.
	pub(super) fn at(&self, priority: i8) -> Option<GroupOf<Transport>> {
		let mut groups = self.groups.lock().unwrap();
		if let Some(group) = groups.get(&priority) {
			return Some(group.clone());
		}
		let group = self
			.session
			.send_group(crate::priority::group(priority, self.publisher))?;
		groups.insert(priority, group.clone());
		Some(group)
	}
}

/// The subscription owns the transport handles used to open its group streams.
pub(super) struct Subscription {
	pub(super) session: Transport,
	pub(super) id: u64,
	pub(super) track_name: Arc<str>,
	pub(super) priority: PriorityQueue,
	/// The publisher's priority for the track, which breaks subscriber priority ties.
	pub(super) publisher: i8,
	/// The subscription's send group, ranking it against the session's others, or `None`
	/// on a transport without groups, where `priority` ranks every group stream instead.
	pub(super) group: Option<GroupOf<Transport>>,
	pub(super) steer: kio::Consumer<Steer>,
	/// Last steer observed by this clone, so a change only fires once.
	pub(super) steer_seen: Steer,
	pub(super) version: Version,
	/// How frames are stamped, or `None` when they carry no timestamp.
	pub(super) stamp: Option<Stamp>,
	/// Outcomes shared by the subscription and every group it serves.
	pub(super) outcomes: Arc<GroupOutcomes>,
	/// Whether the session negotiated the `ietf` extension and a moq-transport publisher made
	/// the track, so its group streams carry object records.
	pub(super) object_records: bool,
	/// Whether the subscriber asked for each frame's header alone (lite-07 `Meta`).
	pub(super) meta: bool,
}

/// Each group keeps its own steering cursor, without a session or send-group owner.
pub(super) struct GroupContext {
	pub(super) id: u64,
	pub(super) steer: kio::Consumer<Steer>,
	/// Last steer observed by this clone, so a change only fires once.
	pub(super) steer_seen: Steer,
	pub(super) version: Version,
	/// How frames are stamped, or `None` when they carry no timestamp.
	pub(super) stamp: Option<Stamp>,
	/// Outcomes shared by the subscription and every group it serves.
	pub(super) outcomes: Arc<GroupOutcomes>,
	/// Whether the session negotiated the `ietf` extension and a moq-transport publisher made
	/// the track, so its group streams carry object records.
	pub(super) object_records: bool,
	/// Lite-07 over a transport whose resets still deliver a GROUP header
	/// ([reliable_reset](crate::transport::poll::Session::reliable_reset)), so a reset group
	/// stream accounts for its group and no SUBSCRIBE_DROP names it.
	pub(super) reliable_reset: bool,
	/// Lite-07 over a transport with send groups: the subscription's, by priority, which a
	/// stream moves between as its group's priority falls. `None` keeps the stream in the
	/// group it opened in.
	pub(super) groups: Option<Arc<SendGroups>>,
	/// Whether each FRAME goes out as its header alone (lite-07 `Meta`).
	pub(super) meta: bool,
}

impl GroupContext {
	/// Remember an encode failure the group stream could not carry.
	///
	/// The first one wins. The run loop resets the subscribe stream with it.
	pub(super) fn note_unencodable(&self, err: &Error) {
		let mut slot = self.outcomes.unencodable.lock().unwrap();
		if slot.is_none() {
			*slot = Some(err.clone());
		}
	}
}

/// Group outcomes the subscription must report even if no header reached the peer.
#[derive(Default)]
pub(super) struct GroupOutcomes {
	#[cfg(test)]
	pub(super) opened: std::sync::atomic::AtomicU64,
	unencodable: Mutex<Option<Error>>,
	/// Groups whose stream failed, for the control stream to name.
	pub(super) dropped: Mutex<Vec<Dropped>>,
	/// The spans of the groups whose GROUP_END went out, which their stream accounts for.
	pub(super) whole: Mutex<Vec<Range<u64>>>,
	/// Lite-07: the starts strictly inside a whole group's span whose GROUP_END a reset may
	/// have cut after its header arrived, which the control stream names again.
	pub(super) cut: Mutex<Vec<Range<u64>>>,
	/// Lite-07: the groups whose stream, still accounting for the group, failed before any
	/// GROUP_END told the starts inside its span, by key, each with where it ends once known.
	pub(super) unended: Mutex<Vec<(u64, group::EndWatch)>>,
	/// Lite-07: the frame each group a range ends partway through stops before, by group
	/// ([`Frames::stops`]), which a group already streaming follows as an update moves it.
	pub(super) stops: kio::Producer<Vec<(u64, u64)>>,
}

/// A group whose stream failed without accounting for it.
pub(super) struct Dropped {
	/// The starts it accounts for (see [`span`]).
	pub(super) span: Range<u64>,
	/// Its GROUP_END went out on the lost stream, so the record holds starts inside the span as
	/// told that the peer may never hear of, and the drop names the span whole.
	pub(super) ended: bool,
	pub(super) cause: GroupDrop,
}

pub(super) enum GroupDrop {
	Verdict(Hole),
	/// A stream reset OLD without a verdict, with the narrowest Max Age at the reset.
	Unjudged(Duration),
}

impl GroupOutcomes {
	/// Record that the GROUP_END of the group at `key`, ending at `end`, went out.
	pub(super) fn whole(&self, key: u64, end: u64) {
		self.whole.lock().unwrap().push(span(key, Some(end)));
	}

	/// Publish the frame ends `stops` to the groups streaming, waking them only when they move.
	pub(super) fn set_stops(&self, stops: &[(u64, u64)]) {
		if self.stops.read().as_slice() != stops
			&& let Ok(mut held) = self.stops.write()
		{
			*held = stops.to_vec();
		}
	}
}

/// The starts a group at `key` accounts for: through its `end` once it finished whole, since no
/// other group starts inside a whole group's span, and otherwise its own.
pub(super) fn span(key: u64, end: Option<u64>) -> Range<u64> {
	let next = key.saturating_add(1);
	key..end.map_or(next, |end| end.max(next))
}

impl Subscription {
	/// What `msg`'s groups of the track `name`, described by `info`, go out with, following
	/// `steer` as updates move it.
	pub(super) fn new(
		shared: &Shared,
		msg: &lite::Subscribe<'static>,
		name: &str,
		info: &track::Info,
		ietf: bool,
		steer: &kio::Producer<Steer>,
	) -> Self {
		let session = shared.session.clone();
		let group = session.send_group(crate::priority::group(msg.priority, info.priority));
		Self {
			session,
			id: msg.id,
			track_name: Arc::from(name),
			priority: shared.priority.clone(),
			publisher: info.priority,
			group,
			steer: steer.consume(),
			steer_seen: steer.read().clone(),
			version: shared.version,
			// `None` omits the per-frame timestamp prefix: any track before Lite05,
			// whose frames still carry timestamps in the model, just not on this wire.
			// Lite07 stamps a scale-less track's frames with their group's start.
			stamp: Stamp::new(shared.version, info.timescale),
			outcomes: Default::default(),
			object_records: ietf && info.ietf().is_some(),
			meta: msg.meta,
		}
	}

	/// Where the stream of group `key` ranks at `policy`.
	pub(super) fn rank(&self, key: u64, policy: lite::Policy) -> Rank {
		match &self.group {
			Some(_) => Rank::Group,
			// The subscribe id scopes the group tie-break: one queue serves every
			// subscription on the session, and only groups of the same one may be
			// ranked against each other by key, in that subscription's order.
			None => Rank::Queue(
				self.priority.insert(
					Priority::new(policy.priority, self.id, key)
						.with_publisher(self.publisher)
						.with_order(policy.order),
				),
			),
		}
	}

	pub(super) fn group_context(&self) -> GroupContext {
		GroupContext {
			id: self.id,
			steer: self.steer.clone(),
			steer_seen: self.steer_seen.clone(),
			version: self.version,
			stamp: self.stamp,
			outcomes: self.outcomes.clone(),
			object_records: self.object_records,
			reliable_reset: self.version.has_reliable_reset() && self.session.reliable_reset(),
			groups: None,
			meta: self.meta,
		}
	}

	/// Read the latest SUBSCRIBE_UPDATE steer, marking it seen.
	pub(super) fn steer_current(&mut self) -> &Steer {
		self.steer_seen = self.steer.read().clone();
		&self.steer_seen
	}

	/// Take the encode failure, if a group recorded one.
	pub(super) fn take_unencodable(&self) -> Option<Error> {
		self.outcomes.unencodable.lock().unwrap().take()
	}

	/// Test shim: open and serve one group stream to its end, surfacing the
	/// error the machine otherwise swallows after aborting the stream.
	#[cfg(test)]
	pub(super) async fn serve_group(
		mut self,
		key: u64,
		frame_start: u64,
		priority: PriorityHandle,
		group: group::Consumer,
	) -> Result<(), Error> {
		let mut serve = Box::new(GroupServe::new(
			self.group_context(),
			key,
			frame_start,
			None,
			Rank::Queue(priority),
			group,
			None,
		));
		kio::wait(|waiter| serve.poll_open(&mut self.session, self.group.as_ref(), waiter)).await?;
		kio::wait(move |waiter| serve.poll_serve(waiter)).await
	}
}

/// What the Subscribe Stream has said of where delivery starts.
pub(super) enum Answer {
	/// Lite-03/04 send no SUBSCRIBE_START, and so no drops either.
	Legacy,
	/// Lite-05/06: one SUBSCRIBE_START answers the whole subscription, as its first message.
	Single(Single),
	/// Lite-07: each range is answered on its own.
	Ranges(Ranges),
}

/// A lite-05/06 subscription's one SUBSCRIBE_START.
pub(super) enum Single {
	/// Not yet reported.
	Waiting {
		/// The first servable group, held until the source resolves where its feed starts: the
		/// START is the first message, and names where delivery starts for good.
		first: Option<group::Consumer>,
		/// Groups given up meanwhile, with why, named once the start is.
		skipped: RangeMap<u64, Hole>,
		/// The track's end, declared meanwhile. A SUBSCRIBE_END ahead of the START says no group
		/// was served, so it waits for the start, or goes out alone once none can arrive.
		held_end: Option<lite::SubscribeEnd>,
	},
	/// Reported: delivery starts at this group.
	Started(u64),
}

/// A lite-07 subscription's answers, one per range.
pub(super) struct Ranges {
	/// Only unanswered IDs are needed: retirement and an answer both forget the range.
	pub(super) waiting: BTreeMap<u64, Unstarted>,
	/// Placed ranges waiting for the live edge or the start of the whole feed.
	pub(super) edge: BTreeSet<u64>,
	pub(super) feed: BTreeSet<u64>,
	/// New or changed placements to answer on the next pass.
	pub(super) due: BTreeSet<u64>,
	/// How many of those waiting start at the oldest group, so a pass with none costs nothing.
	pub(super) oldest: usize,
	pub(super) delivery: Delivery,
	/// The end sweep owes history below live delivery, clipped to the active window.
	pub(super) earliest: Option<u64>,
	/// The narrowest max age the subscription asked since every drop given up was last read,
	/// `Duration::MAX` once they are. A drop is held for delivery to resolve or for the first
	/// SUBSCRIBE_START, and read only once the live join it falls to is placed, so an unjudged
	/// `OLD` names no wider: a widening meanwhile never judged it.
	pub(super) held_narrowest: Duration,
}

/// Where a lite-07 subscription's delivery starts, and what holds the drops a subscriber
/// reads only after the first SUBSCRIBE_START.
pub(super) enum Delivery {
	/// Not known yet. Groups are served meanwhile, so a range waiting on its start never holds
	/// back another's groups, nor keeps the cursor from judging what went stale.
	Unresolved {
		/// The lowest group served so far, which delivery starts at or below.
		served: Option<u64>,
		/// Groups given up meanwhile, with why, named once delivery resolves.
		skipped: RangeMap<u64, Hole>,
	},
	/// Delivery starts at `from`, but no range is answered yet, as one following an edge this
	/// hop does not know leaves it: the drops given up since, sent after the first START.
	Withheld { from: u64, held: RangeMap<u64, Hole> },
	/// A range is answered, so drops go out as they are given up.
	Answered { from: u64 },
}

impl Answer {
	pub(super) fn new(version: Version) -> Self {
		match (version.has_track_stream(), version.has_ranges()) {
			// Lite03 and Lite04 declare no end, so neither side could settle on a drop.
			(false, _) => Self::Legacy,
			(true, false) => Self::Single(Single::Waiting {
				first: None,
				skipped: RangeMap::new(),
				held_end: None,
			}),
			(true, true) => Self::Ranges(Ranges {
				waiting: BTreeMap::new(),
				edge: BTreeSet::new(),
				feed: BTreeSet::new(),
				due: BTreeSet::new(),
				oldest: 0,
				earliest: None,
				delivery: Delivery::Unresolved {
					served: None,
					skipped: RangeMap::new(),
				},
				held_narrowest: Duration::MAX,
			}),
		}
	}

	/// Whether the Subscribe Stream reports the range (SUBSCRIBE_START, DROP, FINISH).
	pub(super) fn emits_range(&self) -> bool {
		!matches!(self, Self::Legacy)
	}

	/// Where delivery starts, once resolved.
	pub(super) fn from(&self) -> Option<u64> {
		match self {
			Self::Legacy | Self::Single(Single::Waiting { .. }) => None,
			Self::Single(Single::Started(from)) => Some(*from),
			Self::Ranges(ranges) => ranges.delivery.from(),
		}
	}

	/// Whether nothing says yet where delivery starts.
	pub(super) fn is_unresolved(&self) -> bool {
		match self {
			Self::Legacy => false,
			Self::Single(single) => matches!(single, Single::Waiting { .. }),
			Self::Ranges(ranges) => matches!(ranges.delivery, Delivery::Unresolved { .. }),
		}
	}

	/// The lite-07 ranges, `None` before lite-07.
	pub(super) fn ranges(&mut self) -> Option<&mut Ranges> {
		match self {
			Self::Ranges(ranges) => Some(ranges),
			_ => None,
		}
	}

	/// How many lite-07 ranges still wait for their SUBSCRIBE_START.
	pub(super) fn waiting(&self) -> usize {
		match self {
			Self::Ranges(ranges) => ranges.waiting.len(),
			_ => 0,
		}
	}

	/// Whether a latest-only live range still needs its first placement. Historical drops must
	/// wait until this join is placed, because they are outside the join's live-join contract before then.
	pub(super) fn has_unplaced_latest(&self) -> bool {
		match self {
			Self::Ranges(ranges) => ranges.waiting.values().copied().any(Unstarted::is_unplaced_latest),
			_ => false,
		}
	}

	/// The resolved start, if any.
	#[cfg(any(test, feature = "_fuzz"))]
	pub(super) fn resolved(&self) -> Option<u64> {
		self.from()
	}

	/// The groups held back for the start.
	#[cfg(any(test, feature = "_fuzz"))]
	pub(super) fn skipped(&self) -> Option<&RangeMap<u64, Hole>> {
		match self {
			Self::Single(Single::Waiting { skipped, .. })
			| Self::Ranges(Ranges {
				delivery: Delivery::Unresolved { skipped, .. },
				..
			}) => Some(skipped),
			_ => None,
		}
	}
}

impl Delivery {
	pub(super) fn from(&self) -> Option<u64> {
		match self {
			Self::Unresolved { .. } => None,
			Self::Withheld { from, .. } | Self::Answered { from } => Some(*from),
		}
	}

	/// Lower where delivery starts to `start`, once resolved.
	pub(super) fn lower(&mut self, start: u64) {
		if let Self::Withheld { from, .. } | Self::Answered { from } = self {
			*from = (*from).min(start);
		}
	}
}

impl Ranges {
	/// Ask range `id` as `asked`, waiting for its SUBSCRIBE_START.
	pub(super) fn ask(&mut self, id: u64, asked: Unstarted) {
		self.retire(id);
		self.waiting.insert(id, asked);
		self.oldest += usize::from(asked.oldest);
	}

	/// A retired or answered range is owed no further SUBSCRIBE_START.
	pub(super) fn retire(&mut self, id: u64) {
		if let Some(asked) = self.waiting.remove(&id) {
			self.oldest -= usize::from(asked.oldest);
			self.edge.remove(&id);
			self.feed.remove(&id);
			self.due.remove(&id);
		}
	}

	/// The ranges still waiting, by Range ID, each as it was asked.
	pub(super) fn waiting(&self) -> impl Iterator<Item = (u64, Unstarted)> + '_ {
		self.waiting.iter().map(|(&id, &asked)| (id, asked))
	}

	pub(super) fn asked(&self, id: u64) -> Option<Unstarted> {
		self.waiting.get(&id).copied()
	}

	/// Recheck only IDs the window placed since the last pass. Its first snapshot and a
	/// rebuild invalidate all placements, including those held for the edge or feed.
	pub(super) fn refresh(&mut self, track: &mut track::Subscriber) {
		match track.take_changes() {
			Some(ids) => self
				.due
				.extend(ids.into_iter().filter(|id| self.waiting.contains_key(id))),
			None => self.due.extend(self.waiting.keys().copied()),
		}
	}
}

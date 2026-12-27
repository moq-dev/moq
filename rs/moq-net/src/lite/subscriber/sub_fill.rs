use super::*;

/// The track's info for a fetch: known, or still in the TRACK_INFO sent alongside it, which
/// the fetch's response waits for unread in the stream.
pub(super) type FetchInfo = crate::util::Later<track::Info>;

/// Why the TRACK_INFO a fetch was sent alongside failed, once it has.
pub(super) fn info_failed(info: &FetchInfo) -> Option<Error> {
	info.peek()?.err()
}

/// The handler serving `request`'s cache misses upstream. Only a wire with a request for part
/// of a group serves flights, so only it lets the cache shed a live group's taken frames for a
/// flight to bring back.
pub(super) fn fill_handler(serve: &TrackServe, request: &track::Request) -> track::Requests {
	let requests = request.requests();
	match serve.subscriber.version.has_ranges() {
		true => requests.partial_groups(),
		false => requests,
	}
}

/// Whether `fill` asks for more than one whole group.
pub(super) fn spans_groups(fill: &track::FillGroups) -> bool {
	let last = fill.end().saturating_sub(1);
	!fill.is_flight() && fill.start().frame == 0 && fill.start().group < last && fill.group(last).frame_end().is_none()
}

/// Whether `fill` asks for one or more whole groups (not a flight, frame slice, or mid-group
/// start), so it can union into an active SUBSCRIBE or ride `RangeFills`.
pub(super) fn whole_groups(fill: &track::FillGroups) -> bool {
	let last = fill.end().saturating_sub(1);
	fill.start().frame == 0 && replayable(fill) && fill.group(last).frame_end().is_none()
}

/// A legacy range can deliver the whole group and let the cursor skip its prefix, or stop
/// at its cap. Only a flight requires a frame boundary on the wire.
pub(super) fn replayable(fill: &track::FillGroups) -> bool {
	!fill.is_flight()
}

/// Serves one fill a group at a time, newest first for a descending reader, each with its
/// own [`SubFillRun`], until it is answered or nobody waits on it.
pub(super) struct FillServeRun {
	serve: TrackServe,
	fill: track::FillGroups,
	info: FetchInfo,
	run: Option<(u64, SubFillRun)>,
	/// The group the last run answered.
	last: Option<u64>,
}

impl Drop for FillServeRun {
	fn drop(&mut self) {
		// The fetch went out before TRACK_INFO, which failed: that is the answer for every
		// group still owed, not a miss.
		if let Some(err) = info_failed(&self.info) {
			self.fill.refuse(err);
		}
	}
}

impl FillServeRun {
	pub(super) fn new(serve: TrackServe, fill: track::FillGroups, info: FetchInfo) -> Self {
		debug_assert!(
			serve.subscriber.version.has_ranges(),
			"only lite-07 asks part of a group"
		);
		Self {
			serve,
			fill,
			info,
			run: None,
			last: None,
		}
	}
}

impl kio::Task for FillServeRun {
	type Output = ();

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		loop {
			if let Some((key, run)) = &mut self.run {
				ready!(kio::Task::poll(run, waiter));
				self.last = Some(*key);
				self.run = None;
			}
			// Withdrawn: nobody waits on what is left, so it records nothing.
			if self.fill.poll_withdrawn(waiter).is_ready() {
				return Poll::Ready(());
			}
			// The next fetch waits for a reader to pick up the group the last one brought, so a
			// fill wider than the cache never evicts its own groups before they are read.
			ready!(self.fill.poll_paced(waiter));
			// Answered, the fill lives until its readers take what it holds for them.
			let Some(key) = self.fill.wanted() else {
				ready!(self.fill.poll_taken(waiter));
				return Poll::Ready(());
			};
			// Every run answers its group, so the same one coming back is a bug; ending the
			// fill names it dropped rather than fetching it forever.
			if self.last == Some(key) {
				debug_assert!(false, "fill group {key} left unanswered");
				return Poll::Ready(());
			}
			let run = SubFillRun::new(self.serve.clone(), self.fill.group(key), self.info.clone());
			self.run = Some((key, run));
		}
	}
}

/// Serves one group fill (frame slice, head fill, mid-group start, shed-frame flight, or
/// standalone pre-TRACK_INFO fetch) over a lite-07 one-shot bounded `SUBSCRIBE` + immediate `FIN`.
pub(super) struct SubFillRun {
	open: crate::transport::open::Open,
	validity: crate::model::broadcast::RequestValidity,
	gate: crate::auth::Gate,
	serve: TrackServe,
	session: Transport,
	info: FetchInfo,
	group: u64,
	id: u64,
	tail: kio::Producer<Tail>,
	readers: track::FillReaders,
	answers: super::super::Answers,
	state: SubFillState,
	_working: crate::session::Working,
}

pub(super) enum SubFillState {
	Open {
		request: Option<track::GroupFill>,
	},
	Send {
		request: Option<track::GroupFill>,
		stream: Stream<Transport, Version>,
		frame_end: Option<u64>,
	},
	Active {
		/// Held only until TRACK_INFO lands and installs the FillTarget on TrackEntry.
		request: Option<track::GroupFill>,
		/// Our FIN went out with the SUBSCRIBE, so only the responses are left.
		reader: Reader<crate::transport::boxed::RecvStream, Version>,
		frame_end: Option<u64>,
		started: bool,
		ended: bool,
	},
	Drain {
		/// Kept if SUBSCRIBE FIN landed before TRACK_INFO installed the FillTarget.
		request: Option<track::GroupFill>,
		frame_end: Option<u64>,
		settle: Box<Settle>,
	},
	Done,
}

impl SubFillRun {
	pub(super) fn new(serve: TrackServe, request: track::GroupFill, info: FetchInfo) -> Self {
		let session = serve.subscriber.session.clone();
		let group = request.key();
		let readers = request.readers();
		let id = serve.subscriber.next_id.fetch_add(1, atomic::Ordering::Relaxed);
		let tail = kio::Producer::new(Tail::proven_group(group));
		let entry = TrackEntry::new(None, tail.clone());
		serve.subscriber.subscribes.lock().insert(id, entry);
		Self {
			open: Default::default(),
			validity: serve.validity.start(),
			gate: serve.gate(),
			answers: serve.answers(),
			serve,
			_working: session.work().start(),
			session,
			info,
			group,
			id,
			tail,
			readers,
			state: SubFillState::Open { request: Some(request) },
		}
	}

	/// Take any still-unaccepted `GroupFill` (from `state` or `TrackEntry`).
	fn take_unaccepted(&mut self) -> Option<track::GroupFill> {
		let from_state = match &mut self.state {
			SubFillState::Open { request }
			| SubFillState::Send { request, .. }
			| SubFillState::Active { request, .. }
			| SubFillState::Drain { request, .. } => request.take(),
			SubFillState::Done => None,
		};
		from_state.or_else(|| {
			self.serve
				.subscriber
				.subscribes
				.lock()
				.get_mut(&self.id)
				.and_then(TrackEntry::take_fill_request)
		})
	}

	/// Whether no group stream has accepted this fill yet.
	fn is_unaccepted(&self) -> bool {
		let held = matches!(
			&self.state,
			SubFillState::Open { request: Some(_) }
				| SubFillState::Send { request: Some(_), .. }
				| SubFillState::Active { request: Some(_), .. }
				| SubFillState::Drain { request: Some(_), .. }
		);
		held || self
			.serve
			.subscriber
			.subscribes
			.lock()
			.get(&self.id)
			.is_some_and(TrackEntry::fill_pending)
	}

	fn install_target(
		serve: &TrackServe,
		id: u64,
		request: track::GroupFill,
		info: track::Info,
		frame_end: Option<u64>,
	) {
		let version = serve.subscriber.version;
		let framing = lite::Framing::new(&info, version);
		if let Some(entry) = serve.subscriber.subscribes.lock().get_mut(&id) {
			entry.accept_fill(FillTarget {
				request: Some(request),
				info,
				framing,
				frame_end,
			});
		}
	}

	fn finish_err(&mut self, err: Error) {
		let req = self.take_unaccepted();
		self.serve.subscriber.remove_subscribe(self.id);
		match std::mem::replace(&mut self.state, SubFillState::Done) {
			SubFillState::Send { mut stream, .. } => {
				stream.writer.abort(&err);
				stream.reader.abort(&err);
			}
			SubFillState::Active { mut reader, .. } => {
				reader.abort(&err);
			}
			SubFillState::Open { .. } | SubFillState::Drain { .. } | SubFillState::Done => {}
		}
		if let Some(req) = req {
			req.reject(err);
		}
	}
}

impl Drop for SubFillRun {
	fn drop(&mut self) {
		if matches!(self.state, SubFillState::Done) {
			return;
		}
		let auth = &self.serve.subscriber.auth;
		let direction = crate::auth::Direction::Subscribe;
		let path = self.serve.path.as_str();
		let allowed = match self.serve.route {
			Some(_) => auth.allows(direction, path),
			None => auth.within_limit(direction, path),
		};
		let err = match allowed {
			false => Some(Error::Stream(crate::StreamError::Unauthorized)),
			true => info_failed(&self.info),
		};
		let req = self.take_unaccepted();
		self.serve.subscriber.remove_subscribe(self.id);
		let abort = err.as_ref().unwrap_or(&Error::Stream(crate::StreamError::Cancel));
		match std::mem::replace(&mut self.state, SubFillState::Done) {
			SubFillState::Send { mut stream, .. } => {
				stream.writer.abort(abort);
				stream.reader.abort(abort);
			}
			SubFillState::Active { mut reader, .. } => {
				reader.abort(abort);
			}
			SubFillState::Open { .. } | SubFillState::Drain { .. } | SubFillState::Done => {}
		}
		if let (Some(req), Some(err)) = (req, err) {
			req.reject(err);
		}
	}
}

impl kio::Task for SubFillRun {
	type Output = ();

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		if matches!(self.state, SubFillState::Open { .. } | SubFillState::Send { .. })
			&& let Err(err) = self.validity.check(waiter)
		{
			self.finish_err(err);
			return Poll::Ready(());
		}
		loop {
			// If every caller left before any group stream accepted the fill, cancel upstream.
			if !matches!(self.state, SubFillState::Done)
				&& self.is_unaccepted()
				&& self.readers.poll_unwanted(waiter).is_ready()
			{
				tracing::debug!(track = %self.serve.name, group = self.group, "subscribe fill abandoned");
				self.serve.subscriber.remove_subscribe(self.id);
				match std::mem::replace(&mut self.state, SubFillState::Done) {
					SubFillState::Send { mut stream, .. } => {
						stream.writer.abort(&Error::Stream(crate::StreamError::Cancel));
						stream.reader.abort(&Error::Stream(crate::StreamError::Cancel));
					}
					SubFillState::Active { mut reader, .. } => {
						reader.abort(&Error::Stream(crate::StreamError::Cancel));
					}
					SubFillState::Open { .. } | SubFillState::Drain { .. } | SubFillState::Done => {}
				}
				return Poll::Ready(());
			}

			match &mut self.state {
				SubFillState::Open { request } => {
					ready!(self.gate.poll_ready(waiter));
					let mut stream = match ready!(Stream::poll_open(
						&self.session,
						&mut self.open,
						self.serve.subscriber.version,
						waiter
					)) {
						Ok(stream) => stream,
						Err(err) => {
							tracing::warn!(track = %self.serve.name, %err, "subscribe fill stream open failed");
							self.finish_err(err);
							return Poll::Ready(());
						}
					};
					let request = request.take().expect("request pending");
					let known = self.info.peek().and_then(Result::ok);
					let compressed = known.as_ref().map(track::Info::compressed);
					// A compressed slice inflates from the group's first frame alone, and until
					// TRACK_INFO lands the track may be compressed. Such a prefix still inflates, so
					// only a track known compressed asks past the cap, to keep its group whole.
					let frame_start = if compressed == Some(false) {
						request.frame_start()
					} else {
						0
					};
					let frame_end = if compressed == Some(true) {
						None
					} else {
						request.frame_end()
					};
					let end_pos = match frame_end {
						Some(end) => Position {
							group: self.group,
							frame: end,
						},
						None => match self.group.checked_add(1) {
							Some(next) => Position::group(next),
							None => {
								let err = Error::from(crate::coding::BoundsExceeded);
								stream.writer.abort(&err);
								self.serve.subscriber.remove_subscribe(self.id);
								request.reject(err);
								self.state = SubFillState::Done;
								return Poll::Ready(());
							}
						},
					};
					let msg = lite::Subscribe {
						identity: self.serve.identity.clone(),
						node: self.serve.node,
						id: self.id,
						broadcast: self.serve.path.clone(),
						track: self.serve.name.as_str().into(),
						priority: request.priority(),
						max_delay: None,
						// Lite-07 reads the policy off each range alone.
						ranges: vec![
							lite::Range {
								start: Some(lite::Anchor::Absolute(Position {
									group: self.group,
									frame: frame_start,
								})),
								end: Some(lite::Anchor::Absolute(end_pos)),
								..lite::Range::OPEN
							}
							.with_policy(lite::Policy {
								priority: request.priority(),
								order: crate::track::Order::Ascending,
							}),
						],
						order: crate::track::Order::Ascending,
						meta: self.serve.meta,
						continues: None,
					};
					tracing::debug!(
						broadcast = %self.serve.subscriber.log_path(&self.serve.path),
						track = %self.serve.name,
						group = self.group,
						frame_start,
						?frame_end,
						id = self.id,
						"one-shot subscribe fill started"
					);
					stream = stream.with_stats(self.serve.subscriber.origin.stats());
					let buffered = stream
						.writer
						.buffer(&lite::ControlType::Subscribe)
						.and_then(|()| stream.writer.buffer(&msg));
					if let Err(err) = buffered {
						stream.writer.abort(&err);
						self.serve.subscriber.remove_subscribe(self.id);
						request.reject(err);
						self.state = SubFillState::Done;
						return Poll::Ready(());
					}
					let held = match known {
						Some(info) => {
							Self::install_target(&self.serve, self.id, request, info, frame_end);
							None
						}
						None => Some(request),
					};
					self.state = SubFillState::Send {
						request: held,
						stream,
						frame_end,
					};
				}
				SubFillState::Send { stream, .. } => {
					if let Err(err) = ready!(stream.writer.poll_flush(waiter)) {
						self.finish_err(err);
						return Poll::Ready(());
					}
					let SubFillState::Send {
						request,
						stream: Stream { writer, reader },
						frame_end,
					} = std::mem::replace(&mut self.state, SubFillState::Done)
					else {
						unreachable!()
					};
					let closed = writer.closing();
					self.state = SubFillState::Active {
						request,
						reader,
						frame_end,
						started: false,
						ended: false,
					};
					if let Err(err) = closed {
						self.finish_err(err);
						return Poll::Ready(());
					}
				}
				SubFillState::Active {
					request,
					reader,
					frame_end,
					started,
					ended,
				} => {
					if request.is_some()
						&& let Poll::Ready(res) = self.info.poll(waiter)
					{
						match res {
							Ok(info) => {
								let req = request.take().expect("checked");
								let fe = *frame_end;
								Self::install_target(&self.serve, self.id, req, info, fe);
							}
							Err(err) => {
								self.finish_err(err);
								return Poll::Ready(());
							}
						}
					}
					let res = match ready!(self.answers.poll(reader, waiter)) {
						Ok(res) => res,
						Err(looped) => {
							self.finish_err(looped.into());
							return Poll::Ready(());
						}
					};
					let version = self.serve.subscriber.version;
					let key = self.group;
					let now = self.serve.subscriber.runtime.now();
					match res {
						Recv::Message(lite::SubscribeResponse::Start(start)) if !*started && start.id == 0 => {
							*started = true;
							// FIN supplies NotFound only if no explicit verdict follows START.
							if start.start.is_none_or(|s| s > key)
								&& let Ok(mut tail) = self.tail.write()
							{
								tail.account(key..key.saturating_add(1), now);
							}
						}
						// A lite-07 drop answers this request alone: it will not deliver the groups,
						// which a later request may still get.
						Recv::Message(lite::SubscribeResponse::Drop(dropped)) if version.has_skip() => {
							if let Ok(mut tail) = self.tail.write() {
								tail.account(dropped.groups.clone(), now);
							}
							if dropped.groups.contains(&key)
								&& let Some(req) = self.take_unaccepted()
							{
								req.drop_groups(dropped.groups);
							}
						}
						// Before lite-07, a drop only ever named staleness, without a Max Age.
						Recv::Message(lite::SubscribeResponse::Drop(lite::SubscribeDrop { groups })) => {
							if let Ok(mut tail) = self.tail.write() {
								tail.account(groups.clone(), now);
							}
							if groups.contains(&key)
								&& let Some(req) = self.take_unaccepted()
							{
								req.reject(Error::Stream(crate::StreamError::Old));
							}
						}
						Recv::Message(lite::SubscribeResponse::Old(old)) => {
							if let Ok(mut tail) = self.tail.write() {
								tail.account(old.groups.clone(), now);
							}
							if old.groups.contains(&key)
								&& let Some(req) = self.take_unaccepted()
							{
								req.reject_old(old.max_age);
							}
						}
						Recv::Message(lite::SubscribeResponse::Skip(skipped)) => {
							if let Ok(mut tail) = self.tail.write() {
								tail.account(skipped.groups.clone(), now);
							}
							if skipped.groups.contains(&key)
								&& let Some(req) = self.take_unaccepted()
							{
								req.skip();
							}
						}
						Recv::Message(lite::SubscribeResponse::End(end)) if !*ended => {
							*ended = true;
							if end.group <= key {
								if let Ok(mut tail) = self.tail.write() {
									tail.account(key..key.saturating_add(1), now);
								}
								if let Some(req) = self.take_unaccepted() {
									req.reject(Error::Stream(crate::StreamError::NotFound));
								}
							}
						}
						Recv::Message(lite::SubscribeResponse::Ok(_)) => {}
						Recv::Message(msg) => {
							tracing::warn!(?msg, "unexpected subscribe fill response");
							self.finish_err(protocol_violation(
								&self.serve.subscriber.session,
								"unexpected subscribe fill response",
							));
							return Poll::Ready(());
						}
						Recv::Ended => {
							let settled = {
								let tail = self.tail.read();
								tail.covers(key..key.saturating_add(1)) && !tail.is_reading()
							};
							if settled {
								if let Some(req) = self.take_unaccepted() {
									req.reject(Error::Stream(crate::StreamError::NotFound));
								}
								self.serve.subscriber.remove_subscribe(self.id);
								self.state = SubFillState::Done;
								return Poll::Ready(());
							}
							let request = request.take();
							let frame_end = *frame_end;
							self.state = SubFillState::Drain {
								request,
								frame_end,
								settle: Box::new(Settle::new(&self.serve.subscriber.runtime, self.tail.consume())),
							};
						}
						Recv::Malformed(err) => {
							tracing::warn!(%err, "malformed subscribe fill response");
							self.finish_err(protocol_violation(&self.serve.subscriber.session, err));
							return Poll::Ready(());
						}
						Recv::Reset(err, _) | Recv::Truncated(err) => {
							self.finish_err(err);
							return Poll::Ready(());
						}
					}
				}
				SubFillState::Drain {
					request,
					frame_end,
					settle,
				} => {
					if request.is_some()
						&& let Poll::Ready(res) = self.info.poll(waiter)
					{
						match res {
							Ok(info) => {
								let req = request.take().expect("checked");
								let fe = *frame_end;
								Self::install_target(&self.serve, self.id, req, info, fe);
							}
							Err(err) => {
								self.finish_err(err);
								return Poll::Ready(());
							}
						}
					}
					let key = self.group;
					ready!(settle.poll(waiter, |tail, _| tail.covers(key..key.saturating_add(1))));
					if let Some(req) = self.take_unaccepted() {
						req.reject(Error::Stream(crate::StreamError::NotFound));
					}
					self.serve.subscriber.remove_subscribe(self.id);
					self.state = SubFillState::Done;
					return Poll::Ready(());
				}
				SubFillState::Done => return Poll::Ready(()),
			}
		}
	}
}

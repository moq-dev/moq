use super::*;

/// One kind of request stream (TRACK, SUBSCRIBE, FETCH), served by [`RequestServe`].
pub(super) trait Request: Sized {
	/// Names the request in logs.
	const KIND: &'static str;
	/// Whether we answer the requester's FIN with our own. Otherwise we reset: the reply
	/// would end short, and a FIN there would read as a whole one.
	const GRACEFUL: bool;
	/// The active ID shared by SUBSCRIBE and DATAGRAMS, also counted in the subscriptions peak.
	fn subscribe_id(_msg: &Self::Message) -> Option<u64> {
		None
	}
	/// Whether the request carries track data (a subscription or a fetch), which keeps
	/// the session from reading as idle while it is open.
	const DATA: bool = false;
	/// Whether the request stays open past its reply, keeping what serving it took, until
	/// the requester closes its side.
	const HOLDS: bool;
	/// The message that opens the stream, owned so it outlives the bytes it came from.
	type Message: std::fmt::Debug;

	/// The group a finished reply carried, kept until the peer acknowledges it so the stream
	/// resets if the group expires first.
	fn stale(self) -> Option<group::Consumer> {
		None
	}
	/// What the requester may send after the request, as it travels; [`NoUpdate`] for nothing.
	type Update: Resolve<Self::Message>;

	/// Decode the message that opens the stream.
	fn decode(r: &mut Decoder<'_>, version: Version) -> Result<Self::Message, DecodeError>;

	/// The broadcast and track the request names.
	fn target(msg: &Self::Message) -> (&crate::Path, &str);

	/// Move the track name out of the message as the request starts, so the log context
	/// keeps the one copy.
	fn take_track(msg: &mut Self::Message) -> Cow<'static, str>;

	/// The identity the request pins, if any.
	fn identity(msg: &Self::Message) -> Option<&crate::Identity>;

	/// The origin node the request names (lite-07), or 0 to let this side select, and
	/// how many leading segments of its broadcast make up the prefix of the route it
	/// follows.
	fn node(msg: &Self::Message) -> Option<crate::route::NodeName>;

	/// Start answering, once the broadcast resolves. `track` is the name [`Request::take_track`]
	/// moved out of `msg`, which no longer holds it.
	fn start(
		shared: &Shared,
		msg: Self::Message,
		track: &str,
		broadcast: crate::broadcast::Consumer,
	) -> Result<Self, Error>;

	/// Apply an update from the requester.
	fn update(&mut self, update: Resolved<Self>);

	/// Take in a request just decoded, before the next one is.
	fn join(_shared: &Shared, _msg: &Self::Message) {}

	/// What the request still owes other requests once it ended on its own stream, if anything:
	/// then polled to its end by [`Self::poll_owed`].
	fn owed(self) -> Option<Self>
	where
		Self: Sized,
	{
		None
	}

	/// Send what [`Self::owed`] kept.
	fn poll_owed(&mut self, _waiter: &kio::Waiter) -> Poll<()> {
		Poll::Ready(())
	}

	/// Whether a clean FIN from the requester on `version` means "no further updates; deliver
	/// what was requested and close cleanly once accounted for" rather than cancelling.
	fn accepts_fin(_version: Version) -> bool {
		false
	}

	/// Note that the requester cleanly FINed its send direction (no further updates will come).
	fn peer_fin(&mut self) {}

	/// Follows the relays what it sends comes through, with how to write them, as it starts.
	/// `None` for a reply that never says.
	fn via(&self) -> Option<(Via, WritePath)> {
		None
	}

	/// Whether updates wait to apply, the request still asking for what it did before them.
	fn deferring(&self) -> bool {
		false
	}

	/// Write the reply: `Continue` after each unit of work, so the requester is checked
	/// between them even while work stays ready, and `Break` once all of it is buffered.
	fn poll(
		&mut self,
		shared: &Shared,
		writer: &mut Writer<crate::transport::boxed::SendStream, Version>,
		waiter: &kio::Waiter,
	) -> Poll<Result<ControlFlow<()>, Error>>;
}

/// Writes a path as its stream's own message.
pub(super) type WritePath =
	fn(&mut Writer<crate::transport::boxed::SendStream, Version>, lite::RelayPath) -> Result<(), Error>;

/// The update of a request that takes none: any byte after the request is a violation.
#[derive(Debug)]
pub(in super::super) enum NoUpdate {}

impl<'a> Decode<'a, Version> for NoUpdate {
	fn decode(_: &mut Decoder<'a>, _: Version) -> Result<Self, DecodeError> {
		Err(DecodeError::ExpectedEnd)
	}
}

/// An update as it travels, resolved against what the stream carried before it.
pub(super) trait Resolve<M>: for<'a> Decode<'a, Version> + std::fmt::Debug {
	/// What the stream carried so far, seeded by the request.
	type State;
	/// The update [`Request::update`] applies.
	type Resolved: std::fmt::Debug;

	fn state(msg: &M, version: Version) -> Self::State;
	fn resolve(self, state: &mut Self::State) -> Result<Self::Resolved, DecodeError>;

	/// The ranges the stream lists beyond its first, counted against the session's.
	fn extra_ranges(_state: &Self::State) -> usize {
		0
	}

	/// `earlier` followed by `later`, for updates that wait on the reply to start: by default
	/// the later replaces the earlier.
	fn then(earlier: Self::Resolved, later: Self::Resolved) -> Self::Resolved {
		let _ = earlier;
		later
	}
}

/// The update a request applies.
pub(super) type Resolved<R> = <<R as Request>::Update as Resolve<<R as Request>::Message>>::Resolved;

impl<M> Resolve<M> for NoUpdate {
	type State = ();
	type Resolved = Self;

	fn state(_: &M, _: Version) {}

	fn resolve(self, _: &mut ()) -> Result<Self, DecodeError> {
		match self {}
	}
}

impl Resolve<lite::Datagrams<'static>> for lite::DatagramsUpdate {
	type State = ();
	type Resolved = Self;

	fn state(_: &lite::Datagrams<'static>, _: Version) {}

	fn resolve(self, _: &mut ()) -> Result<Self, DecodeError> {
		Ok(self)
	}
}

/// Each lite-07 update edits the live ranges, which only the stream's history names.
impl Resolve<lite::Subscribe<'static>> for lite::SubscribeUpdate {
	type State = lite::LiveRanges;
	type Resolved = LiveUpdate;

	fn state(msg: &lite::Subscribe<'static>, version: Version) -> lite::LiveRanges {
		lite::LiveRanges::new(version, &msg.ranges)
	}

	fn resolve(mut self, live: &mut lite::LiveRanges) -> Result<LiveUpdate, DecodeError> {
		let edit = std::mem::replace(&mut self.ranges, lite::RangeEdit::Replace(Vec::new()));
		let ranges = live.apply(edit)?;
		// Lite-07 carries a priority and order per range, which rank each group by the ranges
		// wanting it (see [`Steer::serving`]). The subscription's as a whole still ranks a group
		// no range wants, orders the cursor, and asks upstream.
		if live.reports_starts() {
			let policy = live.top();
			self.priority = policy.priority;
			self.order = policy.order;
		}
		Ok(self.with_ranges(ranges))
	}

	fn extra_ranges(live: &lite::LiveRanges) -> usize {
		live.extra()
	}

	fn then(earlier: LiveUpdate, later: LiveUpdate) -> LiveUpdate {
		then(earlier, later)
	}
}

/// A SUBSCRIBE_UPDATE resolved by Range ID.
pub(super) type LiveUpdate = lite::SubscribeUpdate<lite::Applied>;

/// `earlier` followed by `later`: the later's preferences, and both edits as one.
pub(super) fn then(earlier: LiveUpdate, mut later: LiveUpdate) -> LiveUpdate {
	let ranges = std::mem::replace(&mut later.ranges, lite::Applied::Replace(Vec::new()));
	later.with_ranges(earlier.ranges.then(ranges))
}

/// Serves one request stream: decode the request, resolve its broadcast, drive the
/// kind's reply, then FIN.
///
/// It owns the reader for the whole wait, so however the reply is waiting, the requester
/// closing its send direction (FIN or reset) ends it. An abandoned request then releases
/// its upstream lookup instead of pinning it for an answer nobody reads. Updates are not a
/// close: they reach the reply, held until it starts.
pub(super) struct RequestServe<R: Request> {
	shared: Arc<Shared>,
	pub(super) reply: Reply,
	pub(super) state: RequestState<R::Message, R>,
	// Counted in `Shared::owed` until the reply is delivered, so a draining close waits for it.
	owing: bool,
	// Retained through Drain, even after the request message is gone.
	subscription: Option<Subscribed>,
	// Holds the session busy while a subscription or fetch is open.
	_working: Option<crate::session::Working>,
	// What resolves each update, seeded once the request decodes.
	history: Option<<R::Update as Resolve<R::Message>>::State>,
	// The updates that arrived before the reply started, folded into one.
	update: Option<Resolved<R>>,
	/// Ends the request, even mid-reply, once the session stops allowing its broadcast.
	gate: Option<crate::origin::Admission>,
	// Log context, filled in after the decode. Relative to the origin's root, so a path
	// too long under it is refused by the lookup, on this stream alone.
	broadcast: crate::Path,
	// Moved out of the message as the request starts; until then, read from the message.
	// See `RequestServe::track`.
	track: Cow<'static, str>,
	// A reply that always has another group ready still lets the session's other tasks run.
	budget: kio::coop::Budget,
	// The requester cleanly FINed its send direction (accepted on lite-07 SUBSCRIBE: no further
	// updates, deliver the requested ranges and FIN once accounted for).
	peer_fin: bool,
	// Over a link between two relays: what the peer is told of the relays before this one.
	tell: Option<Box<(super::super::Tell, WritePath)>>,
}

/// The request's stream, by how far its reply is.
pub(super) enum Reply {
	Open(Stream<Transport, Version>),
	/// The FIN is sent, and the peer may not have all of the reply yet.
	Closing {
		reader: Reader<crate::transport::boxed::RecvStream, Version>,
		closing: Closing<crate::transport::boxed::SendStream, Version>,
	},
	/// Aborted, or its FIN failed.
	Gone,
}

impl Reply {
	pub(super) fn reader(&mut self) -> &mut Reader<crate::transport::boxed::RecvStream, Version> {
		match self {
			Self::Open(stream) => &mut stream.reader,
			Self::Closing { reader, .. } => reader,
			Self::Gone => unreachable!("read after the stream ended"),
		}
	}

	fn writer(&mut self) -> &mut Writer<crate::transport::boxed::SendStream, Version> {
		match self {
			Self::Open(stream) => &mut stream.writer,
			_ => unreachable!("written after the reply finished"),
		}
	}

	/// Flush the reply and send its FIN. Ready at once when that is done already.
	pub(super) fn poll_finish(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		let Self::Open(stream) = self else {
			return Poll::Ready(Ok(()));
		};
		ready!(stream.writer.poll_flush(waiter))?;
		let Self::Open(Stream { writer, reader }) = std::mem::replace(self, Self::Gone) else {
			unreachable!("matched above");
		};
		*self = Self::Closing {
			reader,
			closing: writer.closing()?,
		};
		Poll::Ready(Ok(()))
	}

	/// Resolves once the peer acknowledges a finished reply, or the stream dies.
	pub(super) fn poll_acked(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		match self {
			Self::Closing { closing, .. } => closing.poll(waiter),
			_ => unreachable!("waited on before the reply finished"),
		}
	}

	/// Reset what the peer has yet to acknowledge, handing back the requester's half.
	pub(super) fn abort(&mut self, err: &Error) -> Option<Reader<crate::transport::boxed::RecvStream, Version>> {
		match std::mem::replace(self, Self::Gone) {
			Self::Open(Stream { writer, reader }) => {
				writer.abort(err);
				Some(reader)
			}
			Self::Closing { reader, closing } => {
				// The peer has all of it, and resetting the FIN alone could turn a clean end into a loss.
				if !closing.acknowledged() {
					closing.abort(err);
				}
				Some(reader)
			}
			Self::Gone => None,
		}
	}
}

/// What a subscription holds of its session, released on drop.
pub(super) struct Subscribed {
	id: u64,
	_slot: crate::session::Slot,
	/// Its ranges beyond the first.
	ranges: crate::session::Slot,
}

pub(super) enum RequestState<M, R> {
	Decode,
	/// Resolving the split-horizon origin (waits on the peer's SETUP), then the
	/// broadcast (may wait on a dynamic handler).
	Resolve {
		msg: M,
		requesting: Option<origin::Lookup>,
	},
	Serve(R),
	/// The requester's stream ended, with streams another request counts on still going out.
	Owed(R),
	/// FIN the reply, and keep the request until the requester closes its side.
	Hold {
		// Held for what serving it took (TRACK: the query).
		_request: R,
	},
	/// FIN and wait for the acknowledgement.
	Finish {
		/// The group a reply carried, which resets the stream if it expires first.
		stale: Option<group::Consumer>,
	},
}

impl<R: Request> RequestServe<R> {
	pub(super) fn new(shared: Arc<Shared>, stream: Stream<Transport, Version>) -> Self {
		shared.owed.fetch_add(1, Ordering::Relaxed);
		let _working = R::DATA.then(|| shared.session.work().start());
		Self {
			shared,
			reply: Reply::Open(stream),
			state: RequestState::Decode,
			owing: true,
			subscription: None,
			_working,
			history: None,
			update: None,
			gate: None,
			broadcast: Default::default(),
			track: Default::default(),
			budget: kio::coop::Budget::new(32),
			peer_fin: false,
			tell: None,
		}
	}

	/// The track name, for logs: one copy, held by the message until the request starts.
	fn track(&self) -> &str {
		match &self.state {
			RequestState::Resolve { msg, .. } => R::target(msg).1,
			_ => &self.track,
		}
	}

	/// The reply no longer owes the peer anything a draining close should wait for.
	pub(super) fn settle(&mut self) {
		if std::mem::take(&mut self.owing) {
			self.shared.owed.fetch_sub(1, Ordering::Relaxed);
		}
	}

	pub(super) fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		if let RequestState::Owed(request) = &mut self.state {
			// What outlives the stream still ends with the grant.
			let denied =
				(self.gate.as_mut()).is_some_and(|gate| !gate.pending() && gate.auth.poll_denied(waiter).is_ready());
			if !denied {
				ready!(request.poll_owed(waiter));
			}
			return Poll::Ready(Ok(()));
		}
		match ready!(self.poll_serve(waiter)) {
			Ok(()) => {
				tracing::debug!(broadcast = %crate::path::Rooted(self.shared.origin.root(), &self.broadcast), track = %self.track(), "{} complete", R::KIND);
				Poll::Ready(Ok(()))
			}
			Err(err) if matches!(self.state, RequestState::Decode) => Poll::Ready(Err(err)),
			Err(err) => {
				tracing::debug!(broadcast = %crate::path::Rooted(self.shared.origin.root(), &self.broadcast), track = %self.track(), %err, "{} ended", R::KIND);
				self.reply.abort(&err);
				self.settle();
				let ended = RequestState::Finish { stale: None };
				let RequestState::Serve(request) = std::mem::replace(&mut self.state, ended) else {
					return Poll::Ready(Ok(()));
				};
				let Some(request) = request.owed() else {
					return Poll::Ready(Ok(()));
				};
				self.state = RequestState::Owed(request);
				self.poll(waiter)
			}
		}
	}

	pub(super) fn poll_serve(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		if let Some(gate) = &mut self.gate
			&& !gate.pending()
			&& gate.auth.poll_denied(waiter).is_ready()
		{
			return Poll::Ready(Err(Error::Stream(StreamError::Unauthorized)));
		}
		loop {
			if self.budget.poll_yield(waiter).is_pending() {
				// A reply that never stalls only parks here, so bill what was delivered: unsettled
				// frames would otherwise pile up for the whole transfer.
				if let Reply::Open(stream) = &mut self.reply {
					stream.writer.poll_settle(waiter);
				}
				return Poll::Pending;
			}
			// Once answered, the requester's FIN is the normal end, not a cancel. On lite-07
			// SUBSCRIBE, a clean requester FIN means no further updates will follow: keep
			// delivering the requested ranges until accounted for, while watching writer close
			// so STOP_SENDING still cancels promptly.
			if matches!(self.state, RequestState::Resolve { .. } | RequestState::Serve(_)) {
				if !self.peer_fin {
					if let Poll::Ready(next) = self.poll_requester(waiter) {
						// One update per pass, so the budget above charges each; reading again
						// before serving keeps the reader's waker registered.
						if let Some(update) = next? {
							self.apply(update);
							continue;
						}
						if R::accepts_fin(self.shared.version) {
							self.peer_fin = true;
							if let RequestState::Serve(request) = &mut self.state {
								request.peer_fin();
							}
							continue;
						}
						if !R::GRACEFUL {
							return Poll::Ready(Err(Error::Stream(StreamError::Cancel)));
						}
						// Drop the reply mid-flight: anything half-sent is cancelled rather than
						// completed for nobody. A request that never started moves its name into
						// the log context, as `start` would.
						self.gate = None;
						if let RequestState::Resolve { mut msg, .. } =
							std::mem::replace(&mut self.state, RequestState::Finish { stale: None })
						{
							self.track = R::take_track(&mut msg);
						}
					}
				} else if let Poll::Ready(closed) = self.reply.writer().poll_closed(waiter) {
					return Poll::Ready(Err(closed.err().unwrap_or(Error::Stream(StreamError::Cancel))));
				}
			}

			match &mut self.state {
				RequestState::Decode => {
					let version = self.shared.version;
					let msg = ready!(self.reply.reader().poll_recv_with(waiter, |r| R::decode(r, version)))
						.required(&self.shared.session)?;
					self.history = Some(R::Update::state(&msg, version));
					let (broadcast, track) = R::target(&msg);
					self.broadcast = broadcast.clone();
					if let Some(id) = R::subscribe_id(&msg) {
						if !self.shared.subscribe_ids.lock().unwrap().insert(id) {
							return Poll::Ready(Err(protocol_violation(
								&self.shared.session,
								"duplicate subscription ID",
							)));
						}
						self.subscription = Some(Subscribed {
							id,
							_slot: self.shared.subscriptions.hold(),
							ranges: self.shared.ranges.empty(),
						});
						R::join(&self.shared, &msg);
					}
					tracing::debug!(broadcast = %crate::path::Rooted(self.shared.origin.root(), &self.broadcast), track = %track, request = ?msg, "{} started", R::KIND);
					self.state = RequestState::Resolve { msg, requesting: None };
					// Decoded, so a refusal is answered on the stream.
					self.count_ranges()?;
				}
				RequestState::Resolve { msg, requesting } => {
					if self.gate.is_none() {
						// A claim can reach the reader before its route lands. Wait for that
						// route and exclude the ingress peer before deciding this is a miss.
						let origin = ready!(self.shared.poll_serving_origin(waiter));
						let path = R::target(msg).0;
						let identity = R::identity(msg);
						let node = R::node(msg);
						let Some(origin) = ready!(self.shared.poll_node_filter(origin, path, identity, node, waiter))
						else {
							return Poll::Ready(Err(Error::Stream(StreamError::Unroutable)));
						};
						let mut admission = if node.is_some() {
							crate::origin::Admission::table(crate::auth::Gate::new(
								self.shared.auth.clone(),
								path.clone(),
								crate::auth::Direction::Publish,
							))
						} else {
							origin.request_gate(&self.shared.auth, path, identity)
						};
						if !admission.pending() {
							if admission.auth.poll_denied(waiter).is_ready() {
								return Poll::Ready(Err(Error::Stream(StreamError::Unauthorized)));
							}
							*requesting = Some(origin.lookup(path.clone(), identity).into_inner());
						}
						self.gate = Some(admission);
					}
					let broadcast = if let Some(lookup) = requesting {
						ready!(lookup.poll_ok(waiter))?
					} else {
						let admission = self.gate.as_mut().expect("resolved origin");
						ready!(admission.poll_select(waiter))?;
						if admission.auth.poll_denied(waiter).is_ready() {
							return Poll::Ready(Err(Error::Stream(StreamError::Unauthorized)));
						}
						admission.selected().expect("unlisted selection")
					};
					// Any placeholder but `Decode`, so a failed start is answered on the stream.
					let RequestState::Resolve { mut msg, .. } =
						std::mem::replace(&mut self.state, RequestState::Finish { stale: None })
					else {
						unreachable!()
					};
					self.track = R::take_track(&mut msg);
					let mut request = R::start(&self.shared, msg, &self.track, broadcast)?;
					if let Some(update) = self.update.take() {
						request.update(update);
					}
					if self.peer_fin {
						request.peer_fin();
					}
					self.tell = self.shared.tell(&request);
					self.state = RequestState::Serve(request);
				}
				RequestState::Serve(request) => {
					let writer = self.reply.writer();
					// Before the reply, which nothing may ever feed. One at a time, so a peer that
					// stalled hears where the track comes from now.
					if let Some((tell, write)) = self.tell.as_deref_mut() {
						while writer.poll_flush(waiter)?.is_ready()
							&& let Poll::Ready(path) = tell.poll(waiter)
						{
							write(writer, path)?;
						}
					}
					let step = request.poll(&self.shared, writer, waiter);
					// Parked, perhaps right after writing a frame: an acknowledgement then wakes
					// this to bill it.
					if step.is_pending() {
						writer.poll_settle(waiter);
					}
					// Any update that waited may have applied.
					self.count_ranges()?;
					if ready!(step)?.is_break() {
						let RequestState::Serve(request) =
							std::mem::replace(&mut self.state, RequestState::Finish { stale: None })
						else {
							unreachable!()
						};
						if R::HOLDS {
							self.state = RequestState::Hold { _request: request };
						} else {
							self.state = RequestState::Finish { stale: request.stale() };
						}
					}
				}
				RequestState::Hold { .. } => {
					// A reply blocked on flow control may never unblock, so a requester
					// leaving before it is out cancels it and lets go of the request.
					if self.reply.poll_finish(waiter)?.is_pending() {
						let closed = ready!(self.poll_closed(waiter));
						self.state = RequestState::Finish { stale: None };
						closed?;
						return Poll::Ready(Err(Error::Stream(StreamError::Cancel)));
					}
					// The reply is the peer's once acknowledged; the hold itself owes nothing.
					let delivered = self.reply.poll_acked(waiter).is_ready();
					if delivered {
						self.settle();
					}
					// A FIN or reset both release the hold. A stray byte closes the
					// session in poll_requester before we let go of the request.
					let _ = ready!(self.poll_closed(waiter));
					self.gate = None;
					self.state = RequestState::Finish { stale: None };
					if delivered {
						return Poll::Ready(Ok(()));
					}
				}
				RequestState::Owed(_) => unreachable!("polled apart, without a stream"),
				RequestState::Finish { .. } => {
					// Those bytes hold the connection until acknowledged, so a reply gone stale
					// while it waits is reset rather than left to stall the streams behind it.
					let Poll::Ready(finished) = self.reply.poll_finish(waiter) else {
						return self.poll_stale(waiter);
					};
					finished?;
					// Only transport teardown remains once the subscriber has settled its tail.
					// A transport ACK does not say the application read the tail, and a
					// receiver may drop unread bytes on close: the subscriber FINs once its
					// tail accounting settles, so wait for that unless it already FINed.
					if R::GRACEFUL && self.shared.version.waits_for_subscriber_fin() && !self.peer_fin {
						ready!(self.poll_closed(waiter))?;
					}
					self.gate = None;
					return match self.reply.poll_acked(waiter) {
						Poll::Ready(closed) => Poll::Ready(closed),
						Poll::Pending => self.poll_stale(waiter),
					};
				}
			}
		}
	}

	/// Read the requester's next message while we answer: an update, or `None` once it FINs
	/// its send direction.
	fn poll_requester(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<Resolved<R>>, Error>> {
		let update = ready!(self.reply.reader().poll_recv::<R::Update>(waiter)).optional(&self.shared.session)?;
		let Some(update) = update else {
			return Poll::Ready(Ok(None));
		};
		let history = self.history.as_mut().expect("seeded by the request");
		let update = update
			.resolve(history)
			.map_err(|err| protocol_violation(&self.shared.session, err))?;
		self.count_ranges()?;
		Poll::Ready(Ok(Some(update)))
	}

	/// Count the ranges the subscription now lists, refusing it alone when they take the
	/// session past its limit. Ranges it retired stay counted until the update applies.
	fn count_ranges(&mut self) -> Result<(), Error> {
		let (Some(subscription), Some(history)) = (&mut self.subscription, &self.history) else {
			return Ok(());
		};
		let listed = R::Update::extra_ranges(history);
		let held = subscription.ranges.count();
		let deferring = match &self.state {
			RequestState::Resolve { .. } => true,
			RequestState::Serve(request) => request.deferring(),
			_ => false,
		};
		if listed == held || (deferring && listed < held) {
			return Ok(());
		}
		subscription
			.ranges
			.resize(&self.shared.ranges, listed)
			// `TOO_MANY_REQUESTS` is a session code alone.
			.map_err(|_| Error::Stream(StreamError::NotSupported))
	}

	/// Ready with `Old` once a finishing reply's group goes stale while its bytes wait.
	fn poll_stale(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		let RequestState::Finish { stale: Some(group), .. } = &mut self.state else {
			return Poll::Pending;
		};
		// As in [`Reply::abort`].
		if matches!(&self.reply, Reply::Closing { closing, .. } if closing.acknowledged()) {
			return Poll::Pending;
		}
		match group.poll_expired(waiter) {
			true => Poll::Ready(Err(Error::Stream(StreamError::Old))),
			false => Poll::Pending,
		}
	}

	/// Ready once the requester closes its send direction, `Ok` for a FIN. Updates until then
	/// still reach the reply, each charged to the budget.
	fn poll_closed(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		while let Some(update) = ready!(self.poll_requester(waiter))? {
			self.apply(update);
			ready!(self.budget.poll_yield(waiter));
		}
		Poll::Ready(Ok(()))
	}

	/// Each update reaches the reply, or waits for it to start.
	fn apply(&mut self, update: Resolved<R>) {
		match &mut self.state {
			RequestState::Serve(request) => request.update(update),
			_ => {
				self.update = Some(match self.update.take() {
					Some(earlier) => <R::Update as Resolve<R::Message>>::then(earlier, update),
					None => update,
				})
			}
		}
	}
}

impl<R: Request> Drop for RequestServe<R> {
	fn drop(&mut self) {
		if let Some(subscription) = &self.subscription {
			self.shared.handovers.leave(subscription.id);
			self.shared.subscribe_ids.lock().unwrap().remove(&subscription.id);
		}
		self.settle();
	}
}

/// Answers a TRACK stream with the track's TRACK_INFO.
///
/// The open stream is interest in the track: the query that answered it stays until the
/// requester closes its side, so demand holds while the requester moves on to SUBSCRIBE.
pub(super) enum TrackInfoServe {
	/// The stream track's query, its Lite-05/06 fallback, and once answered, the name's
	/// datagram track held for the SUBSCRIBE alongside.
	Track(track::Resolving, Option<Box<Legacy>>, Option<DatagramHold>),
	/// Lite-05/06: a name no stream track has, answered for its datagram track.
	Datagrams(datagram::Consumer),
	/// Answered from the datagram track, which stays asked for while held for the SUBSCRIBE
	/// alongside.
	Held(
		#[expect(dead_code, reason = "held for its drop")] datagram::Consumer,
		#[expect(dead_code, reason = "held for its drop")] DatagramHold,
	),
}

impl Request for TrackInfoServe {
	const KIND: &'static str = "track info";
	const GRACEFUL: bool = false;
	const HOLDS: bool = true;
	type Message = lite::Track<'static>;
	type Update = NoUpdate;

	fn decode(r: &mut Decoder<'_>, version: Version) -> Result<Self::Message, DecodeError> {
		lite::Track::decode(r, version).map(lite::Track::into_owned)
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
		_: Self::Message,
		track: &str,
		broadcast: crate::broadcast::Consumer,
	) -> Result<Self, Error> {
		let legacy = Legacy::new(shared.version, &broadcast, track);
		match broadcast.lookup(track, false) {
			Ok(track) => Ok(Self::Track(track.info().into_inner(), legacy, None)),
			Err(unserved) => Ok(Self::Datagrams(Legacy::datagrams(legacy, unserved.into())?)),
		}
	}

	fn update(&mut self, update: NoUpdate) {
		match update {}
	}

	fn poll(
		&mut self,
		shared: &Shared,
		writer: &mut Writer<crate::transport::boxed::SendStream, Version>,
		waiter: &kio::Waiter,
	) -> Poll<Result<ControlFlow<()>, Error>> {
		let ietf = ready!(shared.peer_setup.poll_ietf(waiter));
		if let Self::Track(querying, legacy, _) = self {
			match querying.poll_ok(waiter) {
				Poll::Ready(Err(err)) => {
					let refusal = querying.refusal().unwrap_or_else(|| err.into());
					*self = Self::Datagrams(Legacy::datagrams(legacy.take(), refusal)?);
				}
				Poll::Ready(Ok(_)) => {}
				Poll::Pending => {
					if let Poll::Ready(consumer) = Legacy::poll_datagrams(legacy, waiter) {
						*self = Self::Datagrams(consumer);
					}
				}
			}
		}
		let (querying, legacy, held) = match self {
			Self::Track(querying, legacy, held) => (querying, legacy, held),
			Self::Datagrams(consumer) => {
				let info = ready!(consumer.poll_info(waiter))?;
				writer.set_priority(crate::coding::TRACK_INFO_SEND_ORDER);
				writer.buffer(&lite::TrackInfo {
					refresh: crate::track::Refresh::default(),
					priority: info.priority,
					max_age: None,
					timescale: info.timescale,
					compression: crate::track::Compression::None,
				})?;
				// As a stream track's answer does, though only lite-05/06 get here, which
				// never negotiate the extension.
				if ietf {
					writer.buffer(&lite::ietf::TrackProperties(Default::default()))?;
				}
				let hold = shared.held_datagrams.hold(consumer);
				*self = Self::Held(consumer.clone(), hold);
				return Poll::Ready(Ok(ControlFlow::Break(())));
			}
			Self::Held(..) => unreachable!("answered once"),
		};
		let info = ready!(querying.poll_ok(waiter))?;
		crate::ietf::flate::egress(&info, shared.version.has_compression())?;
		// The datagrams beside the stream track, read from this answer on. A pending ask goes,
		// rather than held as long as the requester keeps the stream open.
		*held = legacy
			.take()
			.and_then(|legacy| legacy.live())
			.map(|consumer| shared.held_datagrams.hold(&consumer));

		// Ahead of the track's groups, which a subscriber holds unread until it lands.
		writer.set_priority(crate::coding::TRACK_INFO_SEND_ORDER);
		// TRACK_INFO only flows on Lite05+ (the encode errors otherwise).
		writer.buffer(&lite::TrackInfo::serve(&info, shared.version))?;
		if ietf {
			writer.buffer(&lite::ietf::TrackProperties(info.properties.clone()))?;
		}
		Poll::Ready(Ok(ControlFlow::Break(())))
	}
}

/// Answers a TRACKS stream: the broadcast's listed tracks, SYNCED, then each change,
/// until the broadcast ends or a newer listing of it on the session replaces this one.
///
/// Each listing queues the broadcast's whole listed set, so the session lists each
/// broadcast once: duplicates would multiply that memory and every change's fanout. A
/// newer listing replaces the older rather than being refused, since a subscriber that
/// stops listing and lists again can open the new stream before we see the old one close.
pub(super) struct TracksServe {
	pub(super) tracks: crate::broadcast::Tracks,
}

impl Request for TracksServe {
	const KIND: &'static str = "tracks";
	const GRACEFUL: bool = false;
	const HOLDS: bool = false;
	type Message = lite::Tracks;
	type Update = NoUpdate;

	fn decode(r: &mut Decoder<'_>, version: Version) -> Result<Self::Message, DecodeError> {
		lite::Tracks::decode(r, version)
	}

	fn target(msg: &Self::Message) -> (&crate::Path, &str) {
		(&msg.broadcast, "")
	}

	fn take_track(_: &mut Self::Message) -> Cow<'static, str> {
		Cow::Borrowed("")
	}

	fn identity(msg: &Self::Message) -> Option<&crate::Identity> {
		msg.identity.as_ref()
	}

	fn node(msg: &Self::Message) -> Option<crate::route::NodeName> {
		msg.node
	}

	fn start(shared: &Shared, _: Self::Message, _: &str, broadcast: crate::broadcast::Consumer) -> Result<Self, Error> {
		Ok(Self {
			tracks: broadcast.tracks_as(shared.lister)?,
		})
	}

	fn update(&mut self, update: NoUpdate) {
		match update {}
	}

	fn poll(
		&mut self,
		shared: &Shared,
		writer: &mut Writer<crate::transport::boxed::SendStream, Version>,
		waiter: &kio::Waiter,
	) -> Poll<Result<ControlFlow<()>, Error>> {
		// Pull an event only once the last is out, so a stalled requester's changes collapse
		// in the listing's queue rather than pile up here.
		ready!(writer.poll_flush(waiter))?;
		let next = if ready!(shared.peer_setup.poll_track_resync(waiter)) {
			self.tracks.poll_next_update(waiter)
		} else {
			self.tracks
				.poll_next(waiter)
				.map(|result| result.map(|event| event.map(crate::broadcast::TracksUpdate::Event)))
		};
		let event = match ready!(next)? {
			Some(crate::broadcast::TracksUpdate::Event(crate::broadcast::TracksEvent::Added { name, info })) => {
				lite::TracksEvent::Added {
					name: name.to_string().into(),
					info: match info {
						crate::broadcast::Listed::Track(info) => {
							lite::Listed::Track(lite::TrackInfo::serve(&info, shared.version))
						}
						crate::broadcast::Listed::Datagrams(info) => lite::Listed::Datagrams(info.into()),
					},
				}
			}
			Some(crate::broadcast::TracksUpdate::Event(crate::broadcast::TracksEvent::Removed { kind, name })) => {
				lite::TracksEvent::Removed {
					kind,
					name: name.to_string().into(),
				}
			}
			Some(crate::broadcast::TracksUpdate::Event(crate::broadcast::TracksEvent::Finished { kind, name })) => {
				lite::TracksEvent::Finished {
					kind,
					name: name.to_string().into(),
				}
			}
			Some(crate::broadcast::TracksUpdate::Event(crate::broadcast::TracksEvent::Synced)) => {
				lite::TracksEvent::Synced
			}
			Some(crate::broadcast::TracksUpdate::Incomplete) => lite::TracksEvent::Incomplete,
			None => return Poll::Ready(Ok(ControlFlow::Break(()))),
		};
		writer.buffer(&event)?;
		Poll::Ready(Ok(ControlFlow::Continue(())))
	}
}

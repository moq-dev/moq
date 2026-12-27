use super::*;
use crate::coding::Encoder;
use bytes::Buf;

/// An advertisement [`Publisher::sync_namespace`] decided on, waiting for a stream of its own.
pub(super) struct Advertise {
	pub(in crate::ietf::publisher) suffix: crate::Path,
	pub(in crate::ietf::publisher) path: crate::Path,
	pub(in crate::ietf::publisher) advert: Advert,
	pub(in crate::ietf::publisher) auth: Option<crate::auth::Credential>,
	/// Whether the peer should hold the namespace.
	pub(in crate::ietf::publisher) wanted: bool,
}

/// Open a stream for one advertisement, or `None` if it did not get the peer's stream credit
/// and take its header in time.
///
/// The announce loop is single-threaded over origin updates, so an open that parks forever
/// parks everything, including the unannounces that release the streams the peer is waiting
/// on us to retire. Giving up instead keeps the loop moving.
///
/// An advertisement that gave up comes back on the retry timer: it is our own state the peer
/// should hold, and credit returning raises no signal the loop could wait on.
pub(super) struct Opening {
	pub(in crate::ietf::publisher) advertise: Advertise,
	pub(in crate::ietf::publisher) open: crate::transport::open::Open,
	pub(in crate::ietf::publisher) timeout: crate::clock::Deadline,
}

impl Opening {
	pub(in crate::ietf) fn new(publisher: &Publisher, advertise: Advertise) -> Self {
		Self {
			advertise,
			open: Default::default(),
			timeout: crate::clock::Deadline::after(&publisher.runtime, ADVERTISE_TIMEOUT),
		}
	}

	pub(in crate::ietf) fn poll(
		&mut self,
		waiter: &kio::Waiter,
		publisher: &Publisher,
	) -> Poll<Result<Option<Stream<Transport, Version>>, Error>> {
		if let Poll::Ready(res) = Stream::poll_open(&publisher.session, &mut self.open, publisher.version, waiter) {
			return Poll::Ready(res.map(|stream| Some(stream.with_stats(publisher.origin.stats()))));
		}
		if self.timeout.poll(waiter).is_ready() {
			return Poll::Ready(Ok(None));
		}
		Poll::Pending
	}
}

/// A step of an announce loop's event left for the loop to finish, in order, before it reads
/// the next event.
pub(super) enum NamespaceWork {
	/// Reconcile one route (un)announce, through [`Publisher::apply_update`].
	Apply(crate::announce::Announce, bool),
	/// Bring one namespace in line, through [`Publisher::sync_namespace`].
	Sync(crate::Path),
}

/// The grant and routes used to compute NAMESPACE_COUNT before flushing REQUEST_OK.
pub(super) struct CountedNamespaces {
	pub(in crate::ietf::publisher) permit: crate::auth::Permit,
	pub(in crate::ietf::publisher) epoch: u64,
	pub(in crate::ietf::publisher) routes: Vec<crate::announce::Announce>,
}

/// Forward origin (un)announces to the peer until the loop ends, leaving a token still being
/// verified in the [`Namespaces`] it runs over: [`NamespaceLoop`]'s body.
pub(super) struct ForwardNamespaces {
	pub(in crate::ietf::publisher) announced: crate::origin::Feed,
	pub(in crate::ietf::publisher) prefix: crate::Path,
	/// The routes counted before the loop started, applied ahead of any change.
	pub(in crate::ietf::publisher) initial: Option<CountedNamespaces>,
	pub(in crate::ietf::publisher) finished: bool,
	/// Registered on the first poll, as the loop starts.
	pub(in crate::ietf::publisher) withdrawing: Option<crate::session::Withdrawing>,
	/// When to re-offer whatever the peer should hold and doesn't, and how long to wait the
	/// next time that fails. Jittered so a relay's namespaces don't all come back on the same
	/// tick.
	pub(in crate::ietf::publisher) retry: crate::clock::Deadline,
	pub(in crate::ietf::publisher) retry_at: Option<crate::clock::Instant>,
	pub(in crate::ietf::publisher) retry_delay: Duration,
	/// When the earliest update in flight gives up on its answer.
	pub(in crate::ietf::publisher) answer_by: crate::clock::Deadline,
	/// A peer streaming REQUEST_UPDATEs must not hold the session's other tasks.
	pub(in crate::ietf::publisher) budget: kio::coop::Budget,
	/// Whether this turn already yielded to the budget and armed the retry.
	pub(in crate::ietf::publisher) yielded: bool,
	/// What the last event left to do.
	pub(in crate::ietf::publisher) work: VecDeque<NamespaceWork>,
	/// The advertisement waiting on its stream, which holds up the work behind it.
	pub(in crate::ietf::publisher) opening: Option<Opening>,
	state: ForwardState,
}

pub(super) enum ForwardState {
	Start,
	/// Waiting on the peer's SETUP, which says which extensions an advertisement carries.
	Setup,
	/// Keep at most one counted name buffered so a stalled write can recheck its grant.
	Counted {
		routes: std::vec::IntoIter<crate::announce::Announce>,
		pending: Option<crate::Path>,
	},
	/// Streaming updates (origin route (un)announces), until the peer closes its side.
	Run,
	/// The origin is gone and everything is withdrawn: finish the stream and wait for
	/// delivery, once a verification still holding the request's credit lets go of it.
	Drain,
	/// Ending the request with what is buffered on its stream.
	Finish,
	/// Waiting for the peer to acknowledge the end.
	Closing {
		closing: Closing<crate::transport::boxed::SendStream, Version>,
		_reader: Reader<crate::transport::boxed::RecvStream, Version>,
	},
}

impl ForwardNamespaces {
	pub(in crate::ietf) fn new(
		publisher: &Publisher,
		announced: crate::origin::Feed,
		prefix: crate::Path,
		initial: Option<CountedNamespaces>,
	) -> Self {
		Self {
			announced,
			prefix,
			initial,
			finished: false,
			withdrawing: None,
			retry: crate::clock::Deadline::new(&publisher.runtime),
			retry_at: None,
			retry_delay: RETRY_BASE,
			answer_by: crate::clock::Deadline::new(&publisher.runtime),
			budget: kio::coop::Budget::new(32),
			yielded: false,
			work: VecDeque::new(),
			opening: None,
			state: ForwardState::Start,
		}
	}

	pub(in crate::ietf) fn poll(
		&mut self,
		waiter: &kio::Waiter,
		publisher: &Publisher,
		ns: &mut Namespaces,
	) -> Poll<Result<(), Error>> {
		loop {
			match &mut self.state {
				ForwardState::Start => {
					self.withdrawing = Some(publisher.withdrawal.register());
					if publisher.withdrawal.poll(&kio::Waiter::noop()).is_ready() {
						return Poll::Ready(Ok(()));
					}
					self.state = ForwardState::Setup;
				}
				ForwardState::Setup => {
					ready!(publisher.peer_setup.poll_get(waiter));
					if let Some(initial) = self.initial.take() {
						// A wider grant is a live update after the counted batch. Keep its old
						// epoch so poll_event reconciles even the routes we skipped.
						ns.permit = initial.permit;
						ns.epoch = initial.epoch;
						self.state = ForwardState::Counted {
							routes: initial.routes.into_iter(),
							pending: None,
						};
					} else {
						(ns.permit, ns.epoch) = publisher.permit_now(ns.gate.as_ref());
						self.state = ForwardState::Run;
					}
				}
				ForwardState::Counted { routes, pending } => {
					if let Some(path) = pending {
						// Skipping a revoked name would leave the peer waiting for the advertised count.
						if !publisher.permit_now(ns.gate.as_ref()).0.matches(path.as_str()) {
							return Poll::Ready(Err(Error::Stream(StreamError::Unauthorized)));
						}
						ready!(ns.target.stream().expect("inline count").writer.poll_flush(waiter))?;
						*pending = None;
					}
					let Some(update) = routes.next() else {
						self.state = ForwardState::Run;
						continue;
					};
					let path = self.prefix.rejoin(&update.prefix);
					publisher.apply_update(ns, &self.prefix, update, true)?;
					if !ns.target.stream().expect("inline count").writer.is_flushed() {
						*pending = Some(path);
					}
				}
				ForwardState::Run => {
					if let Some(res) = ready!(self.poll_run(waiter, publisher, ns))? {
						return Poll::Ready(self.end(publisher, ns, res));
					}
				}
				ForwardState::Drain => {
					if ns.target.stream().is_none() {
						return Poll::Ready(Ok(()));
					}
					self.state = ForwardState::Finish;
				}
				ForwardState::Finish => {
					let stream = ns.target.stream().expect("finishing a stream");
					ready!(stream.writer.poll_flush(waiter))?;
					// What this loop advertised rides that stream, so nothing is left to withdraw.
					let Target::Inline(stream) = std::mem::replace(&mut ns.target, Target::Requests) else {
						unreachable!("flushed above");
					};
					let Stream { writer, reader } = *stream;
					self.state = ForwardState::Closing {
						closing: writer.closing()?,
						_reader: reader,
					};
				}
				ForwardState::Closing { closing, .. } => {
					let res = ready!(closing.poll(waiter));
					return Poll::Ready(self.end(publisher, ns, res));
				}
			}
		}
	}

	/// This loop's advertisements die with it.
	pub(in crate::ietf::publisher) fn end(
		&mut self,
		publisher: &Publisher,
		ns: &mut Namespaces,
		res: Result<(), Error>,
	) -> Result<(), Error> {
		publisher.withdraw_requests(&mut ns.target, &mut ns.requests, &mut ns.watched);
		res
	}

	/// Make the advertisement `sync` left, if any, before anything after it.
	pub(in crate::ietf::publisher) fn advertise(&mut self, publisher: &Publisher, advertise: Option<Advertise>) {
		if let Some(advertise) = advertise {
			self.opening = Some(Opening::new(publisher, advertise));
		}
	}

	/// Run the loop until an event ends it, ready with how; a state change to finish the
	/// request is ready with `None`.
	pub(in crate::ietf) fn poll_run(
		&mut self,
		waiter: &kio::Waiter,
		publisher: &Publisher,
		ns: &mut Namespaces,
	) -> Poll<Result<Option<Result<(), Error>>, Error>> {
		loop {
			if let Some(opening) = &mut self.opening {
				let stream = ready!(opening.poll(waiter, publisher))?;
				let Opening { advertise, .. } = self.opening.take().expect("opening");
				publisher.advertised(ns, advertise, stream)?;
				continue;
			}
			if let Some(work) = self.work.pop_front() {
				let advertise = match work {
					NamespaceWork::Apply(update, active) => publisher.apply_update(ns, &self.prefix, update, active)?,
					NamespaceWork::Sync(suffix) => {
						let path = self.prefix.rejoin(&suffix);
						publisher.sync_namespace(ns, &suffix, &path)?
					}
				};
				self.advertise(publisher, advertise);
				continue;
			}
			// What the last event wrote inline goes out before anything else happens.
			if let Some(stream) = ns.target.stream() {
				ready!(stream.writer.poll_flush(waiter))?;
			}

			if !self.yielded {
				ready!(self.budget.poll_yield(waiter));
				self.yielded = true;
				let now = publisher.runtime.now();
				let ready = (ns.watched.values())
					.filter(|watch| watch.deferred)
					.filter_map(|watch| watch.refused.offerable_at(now))
					.min();
				match ready {
					// The backoff is armed on the edge, so a turn that changes nothing else
					// doesn't push it out forever. Nothing goes out before the earliest wait a
					// refusal named, so the sweep waits for that rather than waking for nothing
					// and overshooting it by a doubled backoff.
					Some(ready) => {
						let backoff = *self
							.retry_at
							.get_or_insert_with(|| now.saturating_add(jitter(self.retry_delay)));
						self.retry.set(Some(backoff.max(ready)));
					}
					None => {
						self.retry_at = None;
						self.retry_delay = RETRY_BASE;
						self.retry.set(None);
					}
				}
				let rerooted = publisher.prune_updates(ns, &self.prefix);
				if !rerooted.is_empty() {
					self.work.extend(rerooted.into_iter().map(NamespaceWork::Sync));
					continue;
				}
			}

			let event = ready!(self.poll_event(waiter, publisher, ns));
			self.yielded = false;
			if let Some(end) = self.handle(publisher, ns, event)? {
				return Poll::Ready(Ok(Some(end)));
			}
			if !matches!(self.state, ForwardState::Run) {
				return Poll::Ready(Ok(None));
			}
		}
	}

	pub(in crate::ietf) fn poll_event(
		&mut self,
		waiter: &kio::Waiter,
		publisher: &Publisher,
		ns: &mut Namespaces,
	) -> Poll<NamespaceEvent> {
		let Namespaces {
			target,
			requests,
			inflight,
			woken,
			updates,
			epoch,
			gate,
			..
		} = ns;
		if publisher.withdrawal.poll(waiter).is_ready() {
			return Poll::Ready(NamespaceEvent::Update(None));
		}
		// A grant change applies before the next update, so a namespace it no longer covers is
		// withdrawn rather than re-sent.
		let permit = match gate {
			Some(gate) => gate.poll_permit(epoch, waiter),
			None => publisher
				.auth
				.poll_permit(crate::auth::Direction::Publish, epoch, waiter),
		};
		if let Poll::Ready(permit) = permit {
			return Poll::Ready(NamespaceEvent::Regrant(permit));
		}
		if let Poll::Ready(event) = target.poll_event(&mut self.finished, publisher.version, waiter) {
			return Poll::Ready(event);
		}
		// Advertisements and updates flush and read on their own streams, so none holds up the
		// withdrawals behind it.
		let now = publisher.runtime.now();
		if let Poll::Ready((suffix, answer)) = Publisher::poll_answer(requests, inflight, woken, now, waiter) {
			return Poll::Ready(NamespaceEvent::Answered(suffix, answer));
		}
		// The front is now the earliest update still waiting.
		self.answer_by.set(inflight.front().map(|(deadline, _)| *deadline));
		let _ = self.answer_by.poll(waiter);
		if !updates.is_empty() {
			return Poll::Ready(NamespaceEvent::Renew(publisher.control.next_request_id()));
		}
		if let Poll::Ready(next) = self.announced.poll_next(waiter) {
			return Poll::Ready(NamespaceEvent::Update(next.map(|event| match event {
				crate::origin::RouteEvent {
					kind: crate::origin::RouteKind::Start | crate::origin::RouteKind::Update,
					announce: update,
				} => (update, true, false),
				crate::origin::RouteEvent {
					kind: crate::origin::RouteKind::Restart,
					announce: update,
				} => (update, true, true),
				crate::origin::RouteEvent {
					kind: crate::origin::RouteKind::End | crate::origin::RouteKind::Offline,
					announce: update,
				} => (update, false, false),
			})));
		}
		if self.retry.poll(waiter).is_ready() {
			return Poll::Ready(NamespaceEvent::Retry);
		}
		Poll::Pending
	}

	/// Apply one event: `Some` with how the loop ends, or `None` to carry on, perhaps in a
	/// state that ends it.
	pub(in crate::ietf::publisher) fn handle(
		&mut self,
		publisher: &Publisher,
		ns: &mut Namespaces,
		event: NamespaceEvent,
	) -> Result<Option<Result<(), Error>>, Error> {
		let version = publisher.version;
		match event {
			// Only a solicited loop has a stream to close, and its request task closes the
			// session over a protocol violation.
			NamespaceEvent::Closed(res) => return Ok(Some(res)),
			NamespaceEvent::Request(mut update) => {
				if let Err(err) = publisher.control.accept(update.request_id) {
					if matches!(err, Error::GoingAway) {
						update.refused = Some(err);
					} else {
						publisher.session.clone().close(
							super::error::to_session_code(&crate::SessionError::from(&err)),
							"invalid request ID",
						);
						return Ok(Some(Err(err)));
					}
				}
				let refusal = update
					.refused
					.map(|error| {
						let kind = request::Kind::SubscribeNamespace;
						ietf::RequestError::refuse(&error, kind, "namespace update refused", version)
					})
					.or_else(|| {
						update
							.prefix
							.as_ref()
							.and_then(|prefix| super::namespace::refusal(prefix, version))
					});
				if let Some(error) = refusal {
					let stream = ns.target.stream().expect("update has a stream");
					stream.writer.buffer_message(ietf::RequestError::ID, &error)?;
					self.state = ForwardState::Finish;
					return Ok(None);
				}
				// A session token only adds to the scope, which filters discovery, so the update is
				// answered without its verdict.
				if let Some(token) = update.authorization_token {
					ns.gate.as_ref().expect("update has a gate").renew(token.0);
				}
				if publisher.rescope(ns, &mut self.prefix, &mut self.announced, update.prefix)? {
					self.retry_at = None;
					self.retry_delay = RETRY_BASE;
				}
			}
			NamespaceEvent::Retry => {
				self.retry_at = None;
				self.retry_delay = (self.retry_delay * 2).min(RETRY_MAX);

				// A minimum wait the peer named is enforced by `sync_namespace`, which every
				// path goes through, so a namespace still inside one simply makes no offer this
				// turn.
				self.work.extend(
					ns.watched
						.iter()
						.filter(|(_, watch)| watch.deferred)
						.map(|(suffix, _)| NamespaceWork::Sync(suffix.clone())),
				);
			}
			NamespaceEvent::Regrant(permit) => {
				ns.permit = permit;
				self.work
					.extend(ns.watched.keys().map(|suffix| NamespaceWork::Sync(suffix.clone())));
			}
			NamespaceEvent::Renew(request_id) => publisher.send_update(ns, &self.prefix, request_id)?,
			NamespaceEvent::Answered(suffix, answer) => {
				let advertise = publisher.answered(ns, &self.prefix, suffix, answer)?;
				self.advertise(publisher, advertise);
			}
			NamespaceEvent::Update(None) => {
				// The origin is gone: withdraw everything, then finish the stream and wait for
				// delivery.
				publisher.withdraw_requests(&mut ns.target, &mut ns.requests, &mut ns.watched);
				self.state = ForwardState::Drain;
			}
			NamespaceEvent::Update(Some((update, active, restart))) => {
				// moq-transport has no restart: the peer sees the namespace end and start
				// again, and resubscribes.
				if restart {
					self.work.push_back(NamespaceWork::Apply(update.clone(), false));
				}
				self.work.push_back(NamespaceWork::Apply(update, active));
			}
		}
		Ok(None)
	}
}

/// Forward origin (un)announces to the peer until the loop ends.
///
/// Shared by both announce paths: they differ in where the advertisements go ([`Target`]) and
/// where the origin is rooted (`prefix`, empty when nothing asked for a subset).
pub(super) struct NamespaceLoop {
	pub(in crate::ietf::publisher) ns: Namespaces,
	/// `None` once the loop ended.
	pub(in crate::ietf::publisher) forward: Option<ForwardNamespaces>,
	/// How the loop ended, until any verification lets go of the request.
	pub(in crate::ietf::publisher) ended: Option<Result<(), Error>>,
}

impl NamespaceLoop {
	pub(in crate::ietf) fn new(
		publisher: &Publisher,
		announced: crate::origin::Feed,
		prefix: crate::Path,
		ns: Namespaces,
		initial: Option<CountedNamespaces>,
	) -> Self {
		Self {
			ns,
			forward: Some(ForwardNamespaces::new(publisher, announced, prefix, initial)),
			ended: None,
		}
	}

	pub(in crate::ietf) fn poll(&mut self, waiter: &kio::Waiter, publisher: &Publisher) -> Poll<Result<(), Error>> {
		if let Some(forward) = &mut self.forward {
			let res = ready!(forward.poll(waiter, publisher, &mut self.ns));
			self.forward = None;
			self.ended = Some(res);
		}
		Poll::Ready(self.ended.take().expect("polled after it finished"))
	}
}

/// Advertise every namespace we can, without waiting to be asked.
///
/// moq-transport itself says nothing about which of the two discovery messages a peer
/// expects, and the peers that never send SUBSCRIBE_NAMESPACE are exactly the ones
/// expecting a publisher to announce itself, so the default has to be to announce. A
/// peer that would rather ask says so with the MoQ Solicit extension
/// ([`solicit`](super::solicit)),
/// and then this loop does nothing.
/// [`Publisher::serve_subscribe_namespace_stream`] also carries every
/// match, so a peer that did not ask hears each namespace both ways. A NAMESPACE is
/// discovery only, not a second route.
pub(in crate::ietf) struct PublishNamespaces {
	pub(in crate::ietf::publisher) publisher: Publisher,
	/// Started once the peer's SETUP says to advertise unasked.
	pub(in crate::ietf::publisher) run: Option<NamespaceLoop>,
}

impl PublishNamespaces {
	pub(in crate::ietf) fn new(publisher: Publisher) -> Self {
		Self { publisher, run: None }
	}

	pub(in crate::ietf) fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		if let Some(run) = &mut self.run {
			return run.poll(waiter, &self.publisher);
		}
		if ready!(self.publisher.poll_requires_solicitation(waiter)) {
			return Poll::Ready(Ok(()));
		}

		// The cluster extension changes what an advertisement carries, so nothing can be
		// sent until the peer's SETUP says whether it speaks it.
		let peer = ready!(self.publisher.poll_peer(waiter));
		let hidden = ready!(self.publisher.peer_setup.poll_get(waiter)).hidden;

		let hidden = !hidden || self.publisher.origin.includes_hidden();
		let announced = self.publisher.announced(&crate::Path::empty(), &peer, hidden);

		let ns = Namespaces::new(peer, Target::Requests);
		let run = NamespaceLoop::new(&self.publisher, announced, crate::Path::empty(), ns, None);
		self.run.insert(run).poll(waiter, &self.publisher)
	}
}

/// Handle a SUBSCRIBE_NAMESPACE on its bidi stream.
///
/// All the announce state is local to this task (mirroring `lite::Publisher`'s announce
/// handling): whatever this subscription advertised is withdrawn when its stream ends. Every
/// match is a NAMESPACE on this stream, whatever the peer's SETUP said.
#[expect(
	clippy::large_enum_variant,
	reason = "a state machine's enum is its storage: one transient instance per stream, so the big variant is the working state, not padding held in bulk; an allow, since the size gap varies by target"
)]
pub(super) enum NamespaceServe {
	/// Answering the request on its stream.
	Open(NamespaceOpen),
	Reject(super::request_stream::Reject),
	/// Running the announce loop, whose [`Target`] carries the stream and which holds the
	/// gate.
	Run {
		publisher: Publisher,
		run: Box<NamespaceLoop>,
	},
	Done,
}

/// A SUBSCRIBE_NAMESPACE being answered on its request stream.
pub(super) struct NamespaceOpen {
	pub(in crate::ietf::publisher) publisher: Publisher,
	pub(in crate::ietf::publisher) stream: Stream<Transport, Version>,
	pub(in crate::ietf::publisher) prefix: crate::Path,
	/// Whether the requester asked for hidden namespaces too.
	pub(in crate::ietf::publisher) wants_hidden: bool,
	/// The request's gate, filtering discovery by the scope.
	pub(in crate::ietf::publisher) gate: crate::auth::Gate,
	state: NamespaceServeState,
}

/// What the announce loop starts from once the request is acknowledged.
pub(super) struct Acknowledged {
	pub(in crate::ietf::publisher) peer: cluster::Peer,
	pub(in crate::ietf::publisher) hidden: bool,
	pub(in crate::ietf::publisher) announced: crate::origin::Feed,
	pub(in crate::ietf::publisher) initial: Option<CountedNamespaces>,
}

pub(super) enum NamespaceServeState {
	Start(Option<super::token::RequestToken>),
	/// The extension changes what an advertisement carries, so nothing can be sent until the
	/// peer's SETUP says whether it speaks it. The same SETUP says whether the OK counts what
	/// it sends first (MoQ Active Count).
	Setup,
	/// The acknowledgement, sent only while the token is live, even behind stream credit.
	Ok {
		peer: cluster::Peer,
		hidden: bool,
		// Boxed: the routes cursor dwarfs every other state.
		announced: Box<crate::origin::Feed>,
		initial: Option<CountedNamespaces>,
		/// Taken once buffered.
		ok: Option<ietf::RequestOk>,
	},
	/// The refusal is buffered.
	Reject,
	/// Between two steps.
	Done,
}

impl NamespaceServe {
	pub(in crate::ietf) fn new(
		publisher: Publisher,
		stream: Stream<Transport, Version>,
		msg: ietf::SubscribeNamespace,
		gate: crate::auth::Gate,
	) -> Self {
		Self::Open(NamespaceOpen {
			publisher,
			stream,
			prefix: msg.namespace,
			wants_hidden: msg.hidden,
			gate,
			state: NamespaceServeState::Start(msg.authorization_token),
		})
	}

	pub(in crate::ietf) fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		loop {
			*self = match std::mem::replace(self, NamespaceServe::Done) {
				NamespaceServe::Open(mut open) => match open.poll(waiter) {
					Poll::Ready(Ok(Some(acked))) => {
						let Acknowledged {
							peer,
							hidden,
							announced,
							initial,
						} = acked;
						let NamespaceOpen {
							publisher,
							stream,
							prefix,
							gate,
							..
						} = open;
						let mut ns = Namespaces::new(peer, Target::Inline(Box::new(stream)));
						ns.gate = Some(gate);
						ns.hidden = hidden;
						let run = Box::new(NamespaceLoop::new(&publisher, announced, prefix, ns, initial));
						NamespaceServe::Run { publisher, run }
					}
					Poll::Ready(Ok(None)) => {
						NamespaceServe::Reject(super::request_stream::Reject::buffered(open.stream, Ok(())))
					}
					Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
					Poll::Pending => {
						*self = NamespaceServe::Open(open);
						return Poll::Pending;
					}
				},
				NamespaceServe::Reject(mut reject) => {
					let res = reject.poll(waiter);
					if res.is_pending() {
						*self = NamespaceServe::Reject(reject);
					}
					return res;
				}
				NamespaceServe::Run { publisher, mut run } => {
					let res = run.poll(waiter, &publisher);
					*self = NamespaceServe::Run { publisher, run };
					return res;
				}
				#[expect(clippy::panic, reason = "the caller must stop polling after Ready")]
				NamespaceServe::Done => panic!("polled after it finished"),
			};
		}
	}
}

impl NamespaceOpen {
	/// MoQ Active Count: take what is advertised now, so the OK can say how many NAMESPACE
	/// messages carry it. They go out first, ahead of any change.
	pub(in crate::ietf::publisher) fn count(
		&mut self,
		peer: cluster::Peer,
		hidden: bool,
		mut announced: crate::origin::Feed,
	) {
		let (permit, epoch) = self.publisher.permit_now(Some(&self.gate));
		let routes = Publisher::snapshot(&mut announced);
		let count = routes
			.iter()
			.filter(|update| permit.matches(self.prefix.rejoin(&update.prefix).as_str()))
			.filter(|update| self.publisher.select(&update.route, &peer).wanted())
			.count();
		self.state = NamespaceServeState::Ok {
			peer,
			hidden,
			announced: Box::new(announced),
			initial: Some(CountedNamespaces { permit, epoch, routes }),
			ok: Some(ietf::RequestOk {
				largest: None,
				active: Some(count as u64),
			}),
		};
	}

	/// Ready once the request is acknowledged, with what the announce loop starts from, or
	/// `None` once its refusal is buffered instead.
	pub(in crate::ietf) fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<Acknowledged>, Error>> {
		loop {
			let stream = &mut self.stream;
			let gate = &mut self.gate;
			match &mut self.state {
				NamespaceServeState::Start(token) => {
					if let Some(error) = super::namespace::refusal(&self.prefix, self.publisher.version) {
						stream.writer.buffer_message(ietf::RequestError::ID, &error)?;
						self.state = NamespaceServeState::Reject;
						continue;
					}
					// Discovery is filtered by the scope rather than refused, so it goes on whatever
					// its token's verdict, and a grant widens what it shows.
					if let Some(token) = token.take() {
						gate.renew(token.0);
					}
					tracing::debug!(prefix = %crate::path::Rooted(self.publisher.origin.root(), &self.prefix), "subscribe_namespace stream");
					self.state = NamespaceServeState::Setup;
				}
				NamespaceServeState::Setup => {
					let peer = ready!(self.publisher.poll_peer(waiter));
					let declared = ready!(self.publisher.peer_setup.poll_get(waiter));

					// Peers that declared MoQ Hidden filter namespaces unless they opted in. A
					// publish origin that already opted in (the caller's choice for this peer)
					// keeps them.
					let hidden = !declared.hidden || self.wants_hidden || self.publisher.origin.includes_hidden();

					// A NAMESPACE is discovery, not a route, so a peer that also hears the
					// unsolicited PUBLISH_NAMESPACE still gets the match here.
					let announced = self.publisher.announced(&self.prefix, &peer, hidden);

					match declared.active_count {
						true => self.count(peer, hidden, announced),
						false => {
							self.state = NamespaceServeState::Ok {
								peer,
								hidden,
								announced: Box::new(announced),
								initial: None,
								ok: Some(ietf::RequestOk {
									largest: None,
									active: None,
								}),
							}
						}
					}
				}
				NamespaceServeState::Ok { ok, .. } => {
					if let Some(ok) = ok.take() {
						stream.writer.buffer_message(ietf::RequestOk::ID, &ok)?;
					}
					ready!(stream.writer.poll_flush(waiter))?;
					let NamespaceServeState::Ok {
						peer,
						hidden,
						announced,
						initial,
						..
					} = std::mem::replace(&mut self.state, NamespaceServeState::Done)
					else {
						unreachable!("acknowledging");
					};
					return Poll::Ready(Ok(Some(Acknowledged {
						peer,
						hidden,
						announced: *announced,
						initial,
					})));
				}
				NamespaceServeState::Reject => {
					self.state = NamespaceServeState::Done;
					return Poll::Ready(Ok(None));
				}

				#[expect(clippy::panic, reason = "the caller must stop polling after Ready")]
				NamespaceServeState::Done => panic!("polled after it finished"),
			}
		}
	}
}

/// Serves a track's groups, one machine per group. One at a time waits for stream credit;
/// the rest wait in the cache, so what a peer withholding credit makes this hold is bounded
/// by the credit it grants, not by how long it withholds it.
pub(super) struct TrackServe {
	pub(in crate::ietf::publisher) datagrams: Option<DatagramForward>,
	pub(in crate::ietf::publisher) datagram_track: Option<track::Producer>,
	pub(in crate::ietf::publisher) session: Transport,
	pub(in crate::ietf::publisher) request_id: RequestId,
	pub(in crate::ietf::publisher) version: Version,
	pub(in crate::ietf::publisher) range: ServeRange,
	pub(in crate::ietf::publisher) requested: ServeRange,
	/// The live cursor's lowest group, which only a widening filter lowers.
	pub(in crate::ietf::publisher) floor: u64,
	/// The live join it asks for, `None` once an absolute filter names its start.
	pub(in crate::ietf::publisher) join: Option<LiveJoin>,
	pub(in crate::ietf::publisher) filled: Option<Filled>,
	/// Active group streams also observe narrowing, even while waiting for another frame.
	pub(in crate::ietf::publisher) bounds: kio::Producer<ServeRange>,
	pub(in crate::ietf::publisher) filter: Filter,
	/// The one group waiting for stream credit. The cursor hands out no other meanwhile, so
	/// the backlog stays in the cache, which bills, ages, and evicts it, and the cursor's
	/// budget skips whatever went stale.
	pub(in crate::ietf::publisher) opening: Option<GroupServe>,
	pub(in crate::ietf::publisher) tail: Option<Box<FillTail>>,
	/// The stream serving the highest group, where a widening fill's tail resumes.
	pub(in crate::ietf::publisher) live: Option<LiveGroup>,
	/// The last object a draft-18 joining FETCH carries of the Largest group this subscription
	/// joined: no range serves that FETCH's objects here, even once an update widens the range
	/// below the join. Draft-22 replaced joining FETCH with subscription fills.
	pub(in crate::ietf::publisher) joined: Option<Location>,
	/// The groups with a stream, serving or awaiting the acknowledgement of their FIN.
	pub(in crate::ietf::publisher) children: kio::Tasks<GroupServe>,
	/// Drop the writers first so their final ACK polls precede the viewer's closing lag sample.
	pub(in crate::ietf::publisher) track: track::Subscriber,
	/// The subscriber priority, which every group stream follows while it is open.
	pub(in crate::ietf::publisher) priority: kio::Producer<i8>,
	/// Where the group streams are ranked: the subscription's send group, or the session's
	/// queue once [`Self::ranked`] on a transport without groups.
	pub(in crate::ietf::publisher) ranking: Ranking<GroupOf<Transport>>,
	pub(in crate::ietf::publisher) phase: ServePhase,
	/// Group streams opened, shared with the group machines.
	pub(in crate::ietf::publisher) opened: Arc<AtomicU64>,
	pub(in crate::ietf::publisher) terminal: Arc<Terminal>,
	pub(in crate::ietf::publisher) compression: bool,
	/// Whether this subscription delivers moq-timestamp Object IDs: the track declares a
	/// timescale. They never depend on whether the request asked for track properties, so an
	/// Object ID names one frame.
	pub(in crate::ietf::publisher) timed: bool,
	/// A track that always has another group ready still lets the session's other tasks run.
	pub(in crate::ietf::publisher) budget: kio::coop::Budget,
	/// Whether the track advertised DYNAMIC_GROUPS, which an update's NEW_GROUP_REQUEST
	/// needs.
	pub(in crate::ietf::publisher) dynamic: bool,
}

/// Where serving a track's groups stands. Only [`TrackServe`] holds it, so an update that
/// widens a drained range serves again on the next poll.
pub(super) enum ServePhase {
	/// Handing out groups as they arrive.
	Serving,
	/// The groups ran out, so the group machines in flight drain, then FIN. Holds the track's
	/// exclusive end when the track finishing is what ran them out, or the error that ends the
	/// subscription when it finished owing history it could not recover. Entered only once no
	/// group waits to open and no fill tail is owed.
	Draining(Result<Option<track::Position>, Error>),
	/// Reading the track failed, which ends the subscription.
	Failed(Error),
}

/// Forwards a broadcast's datagram track; dropped once that track ends or fails.
pub(super) struct DatagramForward {
	pub(in crate::ietf::publisher) consumer: crate::datagram::Consumer,
	/// Counts each datagram the transport takes, under the session's current tier.
	pub(in crate::ietf::publisher) stats: crate::stats::Scope,
	/// The datagram track's priority, once its info resolved.
	pub(in crate::ietf::publisher) publisher: Option<i8>,
	pub(in crate::ietf::publisher) demand: bool,
}

impl TrackServe {
	pub(in crate::ietf) fn new(
		session: Transport,
		mut track: track::Subscriber,
		request_id: RequestId,
		version: Version,
		range: ServeRange,
	) -> Self {
		let floor = match range.start {
			Some(start) => start.group,
			None => track
				.latest_key()
				.max(track.peek_largest().map(|largest| largest.group))
				.unwrap_or(0),
		};
		let end = range.end.map_or(Bound::Unbounded, |end| Bound::Included(end.group));
		let track = track.with_range((Bound::Included(floor), end));
		let dynamic = track.info().refresh.enabled();
		let timed = track.info().timescale.is_some();
		let priority = kio::Producer::new(track.subscription().policy().priority);
		let publisher = track.info().priority;
		let session = session;
		let ranking = Ranking {
			queue: PriorityQueue::default(),
			group: session.send_group(crate::priority::group(
				track.subscription().policy().priority,
				publisher,
			)),
			request_id,
			priority: priority.consume(),
			publisher,
			order: track.subscription().policy().order,
		};

		Self {
			datagrams: None,
			datagram_track: None,
			compression: false,
			session,
			request_id,
			version,
			range,
			requested: range,
			floor,
			join: None,
			track,
			filled: None,
			bounds: kio::Producer::new(range),
			filter: Filter::Unfiltered,
			opening: None,
			tail: None,
			live: None,
			joined: None,
			children: kio::Tasks::new(),
			priority,
			ranking,
			phase: ServePhase::Serving,
			opened: Default::default(),
			terminal: Default::default(),
			timed,
			budget: kio::coop::Budget::new(32),
			dynamic,
		}
	}

	/// Also forward `datagrams` as OBJECT_DATAGRAM with object ID 0.
	pub(in crate::ietf::publisher) fn with_datagrams(
		mut self,
		mut datagrams: crate::datagram::Consumer,
		demand: bool,
	) -> Self {
		if demand {
			datagrams.set_priority(self.track.subscription().policy().priority);
		}
		let stats = datagrams.delegate();
		self.datagrams = Some(DatagramForward {
			stats,
			consumer: datagrams,
			demand,
			publisher: None,
		});
		self
	}

	pub(in crate::ietf::publisher) fn compression(mut self, negotiated: bool) -> Self {
		self.compression = negotiated && self.track.info().compressed();
		self
	}

	/// Rank this subscription's group streams in `queue`, shared with the session's other
	/// subscriptions. Without it they are only ranked against each other.
	pub(in crate::ietf::publisher) fn ranked(mut self, queue: PriorityQueue) -> Self {
		self.ranking.queue = queue;
		self
	}

	/// Replace the requested range and keep its filled head separate from the live tail.
	pub(in crate::ietf::publisher) fn update_range(
		&mut self,
		update: &super::request_stream::Update,
	) -> Result<Option<SubscriptionFill>, Error> {
		let cache = self.track.consume();
		let edge = live_edge(&cache);
		let previous = self.requested;
		if let Some(filter) = update.filter {
			self.filter = filter;
			// Unfiltered on an update widens back to zero. A fresh live join here
			// would discard history before an empty relay can request its fill.
			self.requested = match filter {
				Filter::Unfiltered if Filter::is_draft20(self.version) => ServeRange {
					start: Some(Location { group: 0, object: 0 }),
					end: None,
				},
				_ => filter_range(filter, edge)?,
			};
		}
		let mut range = self.requested;
		if let Ok(mut bounds) = self.bounds.write() {
			*bounds = range;
		}
		let mut subscription = self.track.subscription();
		// Only a new filter moves the request: the edge an old one resolved against has moved.
		if update.filter.is_some() {
			let knows_edge = self.track.knows_edge(&kio::Waiter::noop());
			self.join = range.request(&mut subscription, self.filter, edge, knows_edge, self.join);
		}
		self.track.update(subscription)?;
		let fill = update.fill.map(|fill| fill_range(fill, self.filter, edge));
		// Below its floor the live cursor already passed every group or never owned it, so
		// only a filter reaching outside the previous range lowers it: a fill-only or
		// narrowing update would hand those groups out a second time.
		let keep_floor = update.filter.is_none() || previous.contains(range);
		if !keep_floor {
			self.filled = None;
		}
		let options = group::Fetch {
			priority: self.track.subscription().policy().priority,
			..Default::default()
		};
		let tail = |start: Location| {
			Box::new(FillTail {
				start,
				fetch: cache.fetch_group(start.group, options).into_inner(),
			})
		};
		if let Some(next) = range.fill_tail(fill, edge) {
			// A stream still serving this group from the fill's edge keeps what it covers, so
			// the tail resumes where that stream stops and nothing goes out twice.
			let live = self.live.as_ref().filter(|live| {
				live.key == next.group
					&& live.slice.skip <= next.object
					&& live.fate.get() != Some(&Fate::Retired)
					&& !range.excludes(live.key, live.slice)
			});
			let start = match live {
				Some(live) => live.slice.until.map(|until| Location {
					group: next.group,
					object: next.object.max(until),
				}),
				None => Some(next),
			};
			let start = start.filter(|start| range.reaches(*start));
			self.filled = match (start, live) {
				(Some(start), _) => Some(Filled {
					start,
					fate: Default::default(),
				}),
				(None, Some(live)) => Some(Filled {
					start: Location {
						group: live.key,
						object: live.slice.skip,
					},
					fate: live.fate.clone(),
				}),
				(None, None) => None,
			};
			self.tail = start.map(tail);
			// The tail has its own cursor: fetched groups are not live arrival entries.
			range.start = Some(Location {
				group: next.group.saturating_add(1),
				object: 0,
			});
		} else if update.filter.is_some()
			&& let Some(filled) = &mut self.filled
			&& filled.fate.get() != Some(&Fate::Finished)
			&& range.excludes(
				filled.start.group,
				GroupSlice {
					skip: filled.start.object,
					until: self.range.slice(filled.start.group).until,
				},
			) {
			// The narrowing retires that stream, so another serves what is still selected of
			// its group. It starts over rather than where the old one got to: the reset drops
			// whatever was in flight.
			let start = range.start.map_or(filled.start, |start| start.max(filled.start));
			self.tail = None;
			if start.group == filled.start.group && range.reaches(start) {
				*filled = Filled {
					start,
					fate: Default::default(),
				};
				self.tail = Some(tail(start));
			}
		}
		let mut start = range.start.map_or(0, |start| start.group);
		if keep_floor {
			start = start.max(self.floor);
		}
		self.floor = start;
		let end = range.end.map_or(Bound::Unbounded, |end| Bound::Included(end.group));
		self.track.set_range((Bound::Included(start), end));
		self.range = range;
		if let ServePhase::Draining(_) = self.phase {
			self.phase = ServePhase::Serving;
		}
		Ok(fill.map(|fill| SubscriptionFill {
			fill,
			largest: edge.largest,
			request_id: update.request_id,
			track: cache,
			ranking: self.ranking.clone(),
			opened: self.opened.clone(),
		}))
	}

	/// Keep a live join where the track placed it; see [`LiveJoin`].
	pub(in crate::ietf::publisher) fn keep_joined(&mut self) -> Result<(), Error> {
		if self.join != Some(LiveJoin::Latest) {
			return Ok(());
		}
		let Some(resolved) = self.track.resolved_keys([0]).pop().flatten() else {
			return Ok(());
		};
		// The latest group may be one its upstream only reported, still on its way.
		let reported = self.track.peek_largest().map_or(0, |largest| largest.group);
		let join = LiveJoin::At(resolved.start.max(self.floor.min(reported)));
		self.join = Some(join);
		let mut subscription = self.track.subscription();
		join.apply(&mut subscription);
		self.track.update(subscription)
	}

	/// Move the subscriber priority, for the group streams already open as well as later ones.
	pub(in crate::ietf::publisher) fn set_priority(&mut self, priority: i8) -> Result<(), Error> {
		let subscription = self.track.subscription().prioritized(priority);
		self.track.update(subscription)?;
		// Only a closed channel refuses the write, and this is the producer, which never closes it.
		if let Ok(mut current) = self.priority.write() {
			*current = priority;
		}
		if let Some(datagrams) = &mut self.datagrams
			&& datagrams.demand
		{
			datagrams.consumer.set_priority(priority);
		}
		// One move for the whole subscription; its streams keep their place within it.
		if let Some(group) = &mut self.ranking.group {
			group.set_priority(crate::priority::group(priority, self.ranking.publisher));
		}
		Ok(())
	}

	/// The subscriber's NEW_GROUP_REQUEST counts as a join, judged by the track's refresh
	/// ratio rather than forwarded as is: every hop's cache holds the same group. One
	/// naming a group already held asks nothing, since that group is on its way.
	pub(in crate::ietf::publisher) fn request_new_group(&self, value: u64) {
		if value != 0 && self.track.latest_key().is_some_and(|latest| value <= latest) {
			return;
		}
		self.track.ask(crate::model::track::Ask::Refresh);
	}

	/// Group streams opened so far.
	pub(in crate::ietf::publisher) fn opened(&self) -> u64 {
		self.opened.load(Ordering::Relaxed)
	}

	/// Close every group stream still in flight. Dropping a group machine resets its
	/// stream, as a cancelled subscription's would; a drained track has none left.
	pub(in crate::ietf::publisher) fn close_groups(&mut self) {
		self.tail = None;
		self.opening = None;
		self.children = kio::Tasks::new();
		self.datagrams = None;
	}

	/// Group machines held: the one waiting for stream credit, and those with a stream.
	#[cfg(test)]
	pub(in crate::ietf::publisher) fn machines(&self) -> usize {
		self.children.len() + usize::from(self.opening.is_some())
	}

	/// Translate a model `track::Position` (frame ordinal) to a wire `END_OF_TRACK` location.
	pub(in crate::ietf::publisher) fn wire_end(&self, end: track::Position) -> Option<track::Position> {
		if !self.timed || end.frame == 0 {
			return Some(end);
		}
		// Resolved while the end group was still cached.
		if let Some(resolved) = self.terminal.end.get().filter(|resolved| resolved.group == end.group) {
			return Some(*resolved);
		}
		let group = self.track.peek_group(end.group)?;
		match timed_end(&group, end.frame) {
			Some(frame) => Some(track::Position {
				group: end.group,
				frame,
			}),
			// An empty finished group was delivered, moving the subscriber's live edge past it.
			None if group.is_finished() && group.last_frame().is_none() => Some(track::Position {
				group: end.group.saturating_add(1),
				frame: 0,
			}),
			// An Object ID this copy cannot prove is no end to declare.
			None => None,
		}
	}

	/// Where the track ends, when the subscription ran to that end rather than stopping at
	/// its own range first.
	pub(in crate::ietf::publisher) fn end(&self) -> Option<track::Position> {
		if self.datagram_track.is_some() {
			return None;
		}
		let ServePhase::Draining(Ok(Some(end))) = self.phase else {
			return None;
		};
		if self.terminal.sent.load(Ordering::Relaxed) {
			return None;
		}
		let wire = self.wire_end(end)?;
		let reached = self.range.end.is_none_or(|last| {
			if wire.frame == 0 {
				if last.group >= wire.group {
					true
				} else if last.group.saturating_add(1) == wire.group {
					// Ordinary finish() places the end at (G+1, 0): if the subscription capped
					// objects within group G, it reached the end only when its cap covers G's
					// last delivered object.
					last.object.is_none_or(|obj| match self.track.peek_group(last.group) {
						Some(group) => group_last_id(&group).is_none_or(|last_id| obj >= last_id),
						None => self.track.latest_key().is_none_or(|latest| latest < last.group),
					})
				} else {
					false
				}
			} else if last.group > wire.group {
				true
			} else if last.group < wire.group {
				false
			} else {
				last.object.is_none_or(|obj| obj.saturating_add(1) >= wire.frame)
			}
		});
		reached.then_some(wire)
	}

	/// Await [`EndOfTrack`].
	#[cfg(test)]
	pub(in crate::ietf::publisher) async fn write_end_of_track(&mut self, end: track::Position) -> Result<(), Error> {
		let mut marker = EndOfTrack::new(end);
		kio::wait(|waiter| marker.poll(waiter, self)).await
	}

	pub(in crate::ietf::publisher) fn serve_group(&mut self, group: group::Consumer, slice: GroupSlice) -> GroupServe {
		let group = if self.compression { group.compressed() } else { group };
		let key = group.start;
		let msg = ietf::GroupHeader {
			track_alias: self.request_id.0,
			group_id: key,
			sub_group_id: 0,
			// The publisher's own ranking of its tracks, which is what a relay
			// prefers when it can't pick between its subscribers' priorities. The
			// model ranks higher-first and this wire field lower-first.
			publisher_priority: super::priority::to_wire(self.track.info().priority),
			// A compressed object declares its inflated size among its properties. The
			// relay state and the Prior Group ID Gap add to these once the group settles
			// (see `GroupState::Describe`).
			flags: ietf::GroupFlags {
				has_extensions: self.compression,
				..Default::default()
			},
		};

		let rank = self.ranking.rank(Location {
			group: key,
			object: slice.skip,
		});
		let fate = Arc::new(OnceLock::new());
		if self.live.as_ref().is_none_or(|live| key >= live.key) {
			self.live = Some(LiveGroup {
				key,
				slice,
				fate: fate.clone(),
			});
		}
		let gap = self.track.skipped_below(key);
		GroupServe::new(self.session.clone(), msg, rank, group, self.version, slice)
			.gapped(gap)
			.counted(self.opened.clone())
			.terminal(self.terminal.clone())
			.bounded(self.bounds.consume(), fate)
	}

	pub(in crate::ietf) fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		if self.datagram_track.is_some() {
			self.poll_datagrams(waiter);
		}
		let result = self.poll_groups(waiter);
		if self.datagram_track.is_none() {
			self.poll_datagrams(waiter);
		}
		result
	}

	pub(in crate::ietf) fn poll_groups(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		// Before the groups, so one finishing on this poll sees an end declared beside it.
		if self.terminal.end.get().is_none()
			&& let Poll::Ready(Ok(end)) = self.track.poll_finished(waiter)
		{
			// A timed group's GROUP_FIN can still move the terminal ID until the group settles.
			if let Some(end) = self.wire_end(end) {
				let _ = self.terminal.end.set(end);
			}
		}
		match &self.phase {
			ServePhase::Serving => {}
			ServePhase::Draining(end) => {
				ready!(self.children.poll(waiter));
				return Poll::Ready(end.clone().map(|_| ()));
			}
			ServePhase::Failed(err) => return Poll::Ready(Err(err.clone())),
		}

		let _ = self.children.poll(waiter);
		loop {
			// Still serves the groups already started below.
			if self.budget.poll_yield(waiter).is_pending() {
				break;
			}
			if self.opening.is_none()
				&& let Some(tail) = self.tail.as_mut()
			{
				match kio::Task::poll(&mut tail.fetch, waiter) {
					Poll::Ready(result) => {
						let tail = self.tail.take().expect("polled above");
						if let Ok(group) = result {
							let until = self
								.range
								.end
								.filter(|end| end.group == tail.start.group)
								.and_then(|end| end.object)
								.map(|end| end.saturating_add(1));
							let opening = self.serve_group(
								group,
								GroupSlice {
									skip: tail.start.object,
									until,
								},
							);
							if let Some(filled) = &mut self.filled {
								filled.fate = opening.fate.clone();
							}
							self.opening = Some(opening);
						}
					}
					Poll::Pending => {}
				}
			}
			if let Some(opening) = &mut self.opening {
				let Poll::Ready(res) = opening.poll_open(waiter) else {
					break;
				};
				let opening = self.opening.take().expect("polled above");
				// A group that failed without a stream has nothing to reset.
				if res.is_ok() {
					self.children.push(opening);
				}
			}
			self.keep_joined()?;
			match self.track.poll_recv_group(waiter) {
				Poll::Ready(Ok(Some(group))) => {
					let key = group.start;
					tracing::debug!(subscribe = %self.request_id, track = %self.track.name(), key, "serving group");

					let mut slice = self.range.slice(key);
					if let Some(joined) = self.joined.filter(|joined| joined.group == key) {
						match joined.object.checked_add(1) {
							Some(next) => slice.skip = slice.skip.max(next),
							// The FETCH carries every object the group can hold.
							None => continue,
						}
					}
					if slice.until.is_some_and(|until| until <= slice.skip) {
						continue;
					}

					self.opening = Some(self.serve_group(group, slice));
				}
				Poll::Ready(Ok(None)) => {
					if self.tail.is_some() {
						return Poll::Pending;
					}
					// Exhausting an updated filter does not end the track. Keep the
					// request updatable once its current range runs out, unless the source ended
					// without saying where: nothing follows, so the peer asks afresh for more.
					if self.range.end.is_some()
						&& self.track.poll_finished(waiter).is_pending()
						&& !self.track.source_ended()
					{
						let _ = self.children.poll(waiter);
						return Poll::Pending;
					}
					let end = match self.track.poll_finished(waiter) {
						Poll::Ready(Ok(end)) => Some(end),
						_ => None,
					};
					self.phase = ServePhase::Draining(Ok(end));
					return self.children.poll(waiter).map(Ok);
				}
				Poll::Ready(Err(err)) if self.track.lost_history(&err) => {
					if self.tail.is_some() {
						return Poll::Pending;
					}
					self.phase = ServePhase::Draining(Err(err.clone()));
					ready!(self.children.poll(waiter));
					return Poll::Ready(Err(err));
				}
				Poll::Ready(Err(err)) => {
					self.phase = ServePhase::Failed(err.clone());
					return Poll::Ready(Err(err));
				}
				Poll::Pending => break,
			}
		}
		// Newly created group machines start now rather than on the next wake.
		let _ = self.children.poll(waiter);
		Poll::Pending
	}
	/// Send every buffered datagram as an OBJECT_DATAGRAM with object ID 0.
	///
	/// Best-effort: an oversized or unencodable datagram is dropped. The datagram track
	/// ending or failing stops this and leaves the stream track alone.
	pub(in crate::ietf) fn poll_datagrams(&mut self, waiter: &kio::Waiter) {
		loop {
			if self.budget.poll_yield(waiter).is_pending() {
				return;
			}
			let Some(forward) = self.datagrams.as_mut() else {
				return;
			};
			let publisher = match forward.publisher {
				Some(publisher) => publisher,
				None => match forward.consumer.poll_info(waiter) {
					Poll::Pending => return,
					Poll::Ready(Ok(info)) => *forward.publisher.insert(info.priority),
					Poll::Ready(Err(err)) => {
						tracing::debug!(%err, "datagram track ended before it started");
						self.datagrams = None;
						return;
					}
				},
			};
			let (datagram, wire) = match forward.consumer.poll_recv_wire(waiter) {
				Poll::Pending => return,
				Poll::Ready(Ok(Some(next))) => next,
				Poll::Ready(Ok(None)) => {
					self.datagrams = None;
					if let Some(track) = &self.datagram_track {
						let _ = track.finish_shared();
					}
					return;
				}
				Poll::Ready(Err(err)) => {
					tracing::debug!(%err, "stopping datagrams on this subscription");
					self.datagrams = None;
					if let Some(track) = &self.datagram_track {
						let _ = track.clone().abort(err);
					}
					return;
				}
			};
			// Only lite-05/06 and IETF carry both kinds on one subscription. Both supply
			// a wire key, even if the route has since moved or been retracted.
			if self.datagram_track.is_none() && wire.is_none() {
				continue;
			}
			// A datagram that crossed a legacy hop keeps its key; any other is keyed by its
			// timestamp, as a group is by its start.
			let key = wire.unwrap_or(datagram.timestamp.value());
			let sent = emit_datagram(
				&self.session,
				self.version,
				self.request_id.0,
				SendOptions {
					group: self.ranking.group.as_ref(),
					priority: crate::priority::in_group(key, 0, self.ranking.order),
				},
				publisher,
				key,
				&datagram,
			);
			if sent {
				forward.stats.meter().datagram(datagram.payload.len() as u64);
			}
		}
	}
}

/// Send one datagram track payload as OBJECT_DATAGRAM, object ID 0, best-effort. Returns
/// whether the transport took it.
pub(super) fn emit_datagram(
	session: &Transport,
	version: Version,
	alias: u64,
	options: SendOptions<'_, GroupOf<Transport>>,
	publisher: i8,
	key: u64,
	datagram: &crate::datagram::Datagram,
) -> bool {
	let body = ietf::ObjectDatagram {
		track_alias: alias,
		group_id: key,
		object_id: None,
		publisher_priority: Some(super::priority::to_wire(publisher)),
		end_of_group: true,
		properties: None,
		body: ietf::DatagramBody::Payload(bytes::Bytes::new()),
	};
	// Type, two varints and priority. This sender emits no properties or explicit object ID.
	let mut header = [0; 32];
	let mut out = &mut header[..];
	if body.encode_header(&mut Encoder::new(&mut out, version.into())).is_err() {
		tracing::debug!(key, "dropping a datagram this draft cannot encode");
		return false;
	}
	let used = 32 - out.len();
	let mut body = header[..used].chain(datagram.payload.clone());
	let max = session.max_datagram_size();
	if body.remaining() > max {
		tracing::debug!(
			key,
			size = body.remaining(),
			max,
			"dropping datagram larger than the transport limit"
		);
		return false;
	}
	session.send_datagram_buf(&mut body, options).is_ok()
}

/// Where one request's streams are ranked: the session's queue, keyed by the request's id
/// and following its subscriber priority.
#[derive(Clone)]
pub(super) struct Ranking<G> {
	pub(in crate::ietf::publisher) queue: PriorityQueue,
	/// The request's send group, which replaces the queue on a transport that has them.
	pub(in crate::ietf::publisher) group: Option<G>,
	pub(in crate::ietf::publisher) request_id: RequestId,
	pub(in crate::ietf::publisher) priority: kio::Consumer<i8>,
	/// The publisher's priority for the track, breaking ties between requests at one
	/// subscriber priority.
	pub(in crate::ietf::publisher) publisher: i8,
	/// The request's GROUP_ORDER, fixed for its life: no update carries it.
	pub(in crate::ietf::publisher) order: Order,
}

impl<G: Clone> Ranking<G> {
	/// A stream carrying a group from `start` on, ranked among the request's others.
	pub(in crate::ietf::publisher) fn rank(&self, start: Location) -> Rank<G> {
		if let Some(group) = &self.group {
			return Rank::Group {
				group: group.clone(),
				order: crate::priority::in_group(start.group, start.object, self.order),
			};
		}
		let applied = *self.priority.read();
		Rank::Queue(Queued {
			handle: self.queue.insert(
				Priority::new(applied, self.request_id.0, start.group)
					.with_publisher(self.publisher)
					.with_order(self.order)
					.with_start(start.object),
			),
			priority: self.priority.clone(),
			applied,
			order: self.order,
		})
	}
}

/// A send stream that follows its [`Rank`] until it settles, for one written by async code
/// rather than a [`GroupServe`] machine, which follows its own.
///
/// Every write and close poll applies a move first. A stream parked on its group still
/// polls its close to notice the subscriber leaving, so a move reaches the transport
/// whatever the stream waits on.
pub(super) struct Ranked<T: crate::transport::poll::SendStream> {
	// Locked only by `poll_closed`, which observes through `&self` yet must still apply a
	// move; every other method reaches it through `get_mut`, which is free.
	pub(in crate::ietf::publisher) inner: std::sync::Mutex<RankedInner<T>>,
}

pub(super) struct RankedInner<T: crate::transport::poll::SendStream> {
	pub(in crate::ietf::publisher) stream: T,
	/// Absent for a stream that only carries a refusal.
	pub(in crate::ietf::publisher) rank: Option<Rank<T::Group>>,
}

impl<T: crate::transport::poll::SendStream> Ranked<T> {
	/// Wrap a stream opened with its rank's [options](Rank::options).
	pub(in crate::ietf) fn new(stream: T, rank: Option<Rank<T::Group>>) -> Self {
		Self {
			inner: std::sync::Mutex::new(RankedInner { stream, rank }),
		}
	}

	pub(in crate::ietf::publisher) fn get_mut(&mut self) -> &mut RankedInner<T> {
		self.inner.get_mut().unwrap()
	}
}

impl<T: crate::transport::poll::SendStream> RankedInner<T> {
	pub(in crate::ietf::publisher) fn follow(&mut self, waiter: &kio::Waiter) {
		if let Some(rank) = &mut self.rank
			&& let Some(order) = rank.poll_moved(waiter)
		{
			self.stream.set_priority(order);
		}
	}
}

impl<T: crate::transport::poll::SendStream> crate::transport::poll::SendStream for Ranked<T> {
	type Error = T::Error;
	type Group = T::Group;
	type Offset = T::Offset;

	fn offset(&self) -> Self::Offset {
		self.inner.lock().unwrap().stream.offset()
	}

	fn poll_acked(&self, waiter: &kio::Waiter, offset: &Self::Offset) -> Poll<Result<(), Self::Error>> {
		self.inner.lock().unwrap().stream.poll_acked(waiter, offset)
	}

	fn observe_acks(&self, offset: &Self::Offset, report: Box<dyn FnMut(u64, u64) + Send + Sync>) {
		self.inner.lock().unwrap().stream.observe_acks(offset, report)
	}

	fn unsent(&self, offset: &Self::Offset) -> u64 {
		self.inner.lock().unwrap().stream.unsent(offset)
	}

	fn poll_write(&mut self, waiter: &kio::Waiter, buf: &[u8]) -> Poll<Result<usize, Self::Error>> {
		let inner = self.get_mut();
		inner.follow(waiter);
		inner.stream.poll_write(waiter, buf)
	}

	fn poll_write_buf<B: bytes::Buf>(&mut self, waiter: &kio::Waiter, buf: &mut B) -> Poll<Result<usize, Self::Error>> {
		let inner = self.get_mut();
		inner.follow(waiter);
		inner.stream.poll_write_buf(waiter, buf)
	}

	fn poll_write_buf_fin<B: bytes::Buf>(
		&mut self,
		waiter: &kio::Waiter,
		buf: &mut B,
	) -> Poll<Result<usize, Self::Error>> {
		let inner = self.get_mut();
		inner.follow(waiter);
		inner.stream.poll_write_buf_fin(waiter, buf)
	}

	fn set_priority(&mut self, order: i64) {
		self.get_mut().stream.set_priority(order);
	}

	fn set_group(&mut self, group: &Self::Group) {
		self.get_mut().stream.set_group(group);
	}

	fn finish(&mut self) -> Result<(), Self::Error> {
		self.get_mut().stream.finish()
	}

	fn reset(&mut self, code: u32) {
		self.get_mut().stream.reset(code);
	}

	fn reset_at(&mut self, offset: &Self::Offset, code: u32) {
		self.get_mut().stream.reset_at(offset, code);
	}

	fn poll_closed(&self, waiter: &kio::Waiter) -> Poll<Result<(), Self::Error>> {
		let mut inner = self.inner.lock().unwrap();
		inner.follow(waiter);
		inner.stream.poll_closed(waiter)
	}
}

/// Write one group's frames in the negotiated draft's FETCH object layout.
///
/// The first object carries its absolute Group and Object IDs plus the priority;
/// every later one inherits them and increments the Object ID, so only a relayed
/// object's properties and the payload go on the wire. A fetch object has no status
/// field.
pub(super) struct FetchGroupWrite {
	pub(in crate::ietf::publisher) previous_group: Option<u64>,
	pub(in crate::ietf::publisher) group: group::Consumer,
	pub(in crate::ietf::publisher) key: u64,
	pub(in crate::ietf::publisher) slice: GroupSlice,
	pub(in crate::ietf::publisher) version: Version,
	pub(in crate::ietf::publisher) priority: u8,
	/// The Object ID of the frame being read or written.
	pub(in crate::ietf::publisher) index: u64,
	/// The Object ID written last.
	pub(in crate::ietf::publisher) prior: Option<u64>,
	pub(in crate::ietf::publisher) buf: arrayvec::ArrayVec<frame::Object, 8>,
	/// A long cached group is written a slice per poll, so the session's other tasks still run.
	pub(in crate::ietf::publisher) budget: kio::coop::Budget,
	state: FetchGroupState,
	/// Bills the group's payload once the first poll has the stream to bill it on.
	pub(in crate::ietf::publisher) meter: Option<crate::stats::Meter>,
	/// What follows the last object once every object is written: see [`Self::ending`].
	pub(in crate::ietf::publisher) tail: Option<ietf::FetchObject>,
	/// Every object is written, and only the tail is left to flush.
	pub(in crate::ietf::publisher) written: bool,
	/// Whether this fetch emits moq-timestamp Object IDs and TIMESTAMP_TIE properties.
	pub(in crate::ietf::publisher) timed: bool,
	/// Whether a relayed group's wire Object IDs are served verbatim.
	pub(in crate::ietf::publisher) relayed: bool,
	/// The moq-timestamp IDs this fetch assigns as it reads, when it derives them.
	pub(in crate::ietf::publisher) ids: TimedIds,
}

pub(super) enum FetchGroupState {
	/// Yield to the budget before reading on.
	Yield,
	/// Read whole cached objects, or else the next frame as it arrives.
	Read,
	/// Write the batch in `buf` from `next`, one object's payload at a time.
	Batch {
		next: usize,
		payload: Option<FetchPayloadWrite>,
	},
	/// Drain a frame before the slice, which still advances the cursor.
	Skip(frame::Consumer),
	/// Stream a frame whose header and size are buffered, chunk by chunk.
	Partial {
		frame: frame::Consumer,
		chunk: Option<bytes::Bytes>,
	},
}

impl FetchGroupWrite {
	pub(in crate::ietf) fn new(
		mut group: group::Consumer,
		key: u64,
		slice: GroupSlice,
		version: Version,
		priority: u8,
	) -> Result<Self, Error> {
		// A relayed copy missing an Object ID it can't account for can't answer what upstream
		// would.
		if misses_head(&group, slice.skip) || group.wire().is_some_and(|wire| !wire.fetchable()) {
			return Err(Error::Stream(StreamError::NotSupported));
		}
		let relayed = group.wire().is_some();
		let timed = group.timescale().is_some();
		// A copy from another protocol derives moq-timestamp IDs, refusing a group that starts
		// past a frame whose ID it cannot prove.
		let (ids, index) = match timed && !relayed {
			true => {
				let ids = TimedIds::at(&group)?;
				(ids, ids.next_min())
			}
			// A FETCH's group may be found from its first object in range.
			false => (TimedIds::new(key), group.index()),
		};
		Ok(Self {
			previous_group: None,
			meter: Some(group.delegate()),
			index,
			group,
			key,
			slice,
			version,
			priority,
			prior: None,
			buf: arrayvec::ArrayVec::new(),
			budget: kio::coop::Budget::new(32),
			state: FetchGroupState::Yield,
			tail: None,
			written: false,
			timed,
			relayed,
			ids,
		})
	}

	/// Follow the last object with `tail`: draft-23 (section 3.2.2) makes a publisher mark
	/// an object known to end its Group, or the Track. Nothing is written after no object.
	pub(in crate::ietf::publisher) fn ending(mut self, tail: Option<ietf::FetchObject>) -> Self {
		self.tail = tail;
		self
	}

	/// The cap is the Largest Object snapshot: the group may keep growing, but everything
	/// past the snapshot belongs to the subscription, not the fill.
	pub(in crate::ietf::publisher) fn capped(slice: GroupSlice, index: u64) -> bool {
		slice.until.is_some_and(|until| index >= until)
	}

	/// The result once writing stops: a slice that ends before its cap lost objects. A cap
	/// past the group's terminal object ends at it, since that status is no frame.
	pub(in crate::ietf::publisher) fn finish(&self) -> Result<(), Error> {
		let end_id = match self.group.end_object().filter(|_| self.relayed) {
			Some(end) => Some(end.id),
			None if self.group.end_object().is_some() => {
				Some(group_last_id(&self.group).map_or(0, |last| last.saturating_add(1)))
			}
			None => None,
		};
		let cap = self.slice.until.filter(|until| end_id.is_none_or(|end| *until <= end));
		match cap.is_some_and(|until| self.index < until) {
			true => Err(Error::Stream(StreamError::NotFound)),
			false => Ok(()),
		}
	}

	pub(in crate::ietf::publisher) fn next_id(
		&mut self,
		fields: Option<&crate::model::object::Fields>,
		timestamp: crate::Timestamp,
	) -> Result<(u64, Option<Option<u64>>), Error> {
		Ok(if self.relayed {
			// A plain relayed object elides `fields` when its wire Object ID equals its ordinal.
			(fields.map_or(self.index, |fields| fields.id), None)
		} else if self.timed {
			let (id, tie) = self.ids.next(timestamp);
			(id, Some(tie))
		} else {
			(self.index, Some(None))
		})
	}

	/// The Group ID a group's first object carries: absolute on the stream's first object,
	/// else the delta past the prior group written, less one (ascending order).
	pub(in crate::ietf::publisher) fn wire_group(&self) -> u64 {
		self.previous_group.map_or(self.key, |prior| self.key - prior - 1)
	}

	// Wait for the head before sampling the gap. A relayed object already carries its
	// publisher's properties, including any Prior Group ID Gap.
	fn group_gap(&self, track: &track::Consumer, ordinal: u64) -> Option<u64> {
		(ordinal == 0 && self.slice.skip == 0 && !self.relayed)
			.then(|| track.skipped_below(self.key))
			.filter(|gap| *gap > 0)
	}

	pub(in crate::ietf::publisher) fn object<'a>(
		&self,
		frame: &'a frame::Object,
		group_gap: Option<u64>,
		tie: Option<Option<u64>>,
	) -> Result<FetchObjectInfo<'a>, Error> {
		Ok(FetchObjectInfo {
			key: self.wire_group(),
			object: self.index,
			prior: fetch_prior(self.prior, self.index)?,
			priority: self.priority,
			inflated: frame.inflated,
			group_gap,
			tie,
			version: self.version,
			fields: frame.fields.as_deref(),
			source: self.group.ietf(),
		})
	}

	pub(in crate::ietf) fn poll(
		&mut self,
		waiter: &kio::Waiter,
		stream: &mut Writer<Ranked<crate::transport::boxed::SendStream>, Version>,
		track: &track::Consumer,
	) -> Poll<Result<(), Error>> {
		if let Some(meter) = self.meter.take() {
			stream.bill(meter);
			stream.group();
		}
		let res = match self.written {
			true => Poll::Ready(Ok(())),
			false => self.poll_objects(waiter, stream, track),
		};
		let res = match res {
			Poll::Ready(Ok(())) => {
				self.written = true;
				// Parked on flow control with only the tail left, a group gone stale resets its
				// stream rather than pin its credit and rank.
				match self.poll_tail(waiter, stream) {
					Poll::Pending if self.poll_stale(waiter) => Poll::Ready(Err(Error::Stream(StreamError::Old))),
					tail => tail,
				}
			}
			other => other,
		};
		// Parked, perhaps right after writing a frame: an acknowledgement then wakes this to
		// bill it.
		if res.is_pending() {
			stream.poll_settle(waiter);
		}
		res
	}

	/// Write what follows the last object, if anything does, and flush it: the caller
	/// finishes the stream next, which wants nothing left buffered.
	pub(in crate::ietf) fn poll_tail(
		&mut self,
		waiter: &kio::Waiter,
		stream: &mut Writer<Ranked<crate::transport::boxed::SendStream>, Version>,
	) -> Poll<Result<(), Error>> {
		if let Some(tail) = self.tail.take().filter(|_| self.prior.is_some()) {
			stream.buffer(&tail)?;
		}
		stream.poll_flush(waiter)
	}

	/// Whether the group expired, so a written stream awaiting its acknowledgement resets
	/// rather than hold the connection for stale bytes.
	pub(in crate::ietf) fn poll_stale(&mut self, waiter: &kio::Waiter) -> bool {
		self.group.poll_expired(waiter)
	}

	pub(in crate::ietf) fn poll_objects(
		&mut self,
		waiter: &kio::Waiter,
		stream: &mut Writer<Ranked<crate::transport::boxed::SendStream>, Version>,
		track: &track::Consumer,
	) -> Poll<Result<(), Error>> {
		loop {
			match &mut self.state {
				FetchGroupState::Yield => {
					ready!(self.budget.poll_yield(waiter));
					if self.group.wire().is_some_and(|wire| !wire.fetchable())
						|| misses_head(&self.group, self.slice.skip)
					{
						return Poll::Ready(Err(Error::Stream(StreamError::NotSupported)));
					}
					if Self::capped(self.slice, self.index) {
						return Poll::Ready(self.finish());
					}
					self.state = FetchGroupState::Read;
				}
				FetchGroupState::Read => {
					if stream.poll_closed(waiter).is_ready() {
						return Poll::Ready(Err(Error::Stream(StreamError::Cancel)));
					}
					let step = match self.group.poll_read_objects(waiter, &mut self.buf) {
						Poll::Pending => match ready!(self.group.poll_next_frame(waiter))? {
							Some(frame) => FillStep::Partial(frame),
							None => FillStep::Done,
						},
						Poll::Ready(Ok(0)) => FillStep::Done,
						Poll::Ready(Ok(_)) => FillStep::Batch,
						Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
					};
					match step {
						FillStep::Batch => self.state = FetchGroupState::Batch { next: 0, payload: None },
						FillStep::Partial(frame) => {
							let (id, tie) = self.next_id(frame.fields.as_deref(), frame.timestamp)?;
							self.index = id;
							if Self::capped(self.slice, self.index) {
								return Poll::Ready(self.finish());
							}
							if self.index < self.slice.skip {
								self.state = FetchGroupState::Skip(frame);
								continue;
							}
							let header = FetchObjectInfo {
								key: self.wire_group(),
								object: self.index,
								prior: fetch_prior(self.prior, self.index)?,
								priority: self.priority,
								inflated: frame.inflated,
								group_gap: self.group_gap(track, self.group.index() - 1),
								tie,
								version: self.version,
								fields: frame.fields.as_deref(),
								source: self.group.ietf(),
							};
							Publisher::buffer_fetch_object(stream, header)?;
							stream.buffer_varint(frame.size)?;
							stream.frame(frame.size, None);
							self.prior = Some(self.index);
							self.index += 1;
							self.state = FetchGroupState::Partial { frame, chunk: None };
						}
						FillStep::Done => {
							let gap = self.group_gap(track, self.group.index());
							if let Some(fin) = group_fin(&self.group, &self.ids, self.version, gap)? {
								self.index = fin.id;
								if self.index >= self.slice.skip && !Self::capped(self.slice, self.index) {
									Publisher::buffer_fetch_object(
										stream,
										FetchObjectInfo {
											key: self.wire_group(),
											object: fin.id,
											prior: fetch_prior(self.prior, fin.id)?,
											priority: self.priority,
											inflated: self.group.stored_compressed().then_some(0),
											group_gap: None,
											tie: None,
											version: self.version,
											fields: Some(&fin),
											source: self.group.ietf().or(Some(self.version)),
										},
									)?;
									stream.buffer_varint(0)?;
									self.prior = Some(fin.id);
									self.index += 1;
								}
							}
							return Poll::Ready(self.finish());
						}
					}
				}
				FetchGroupState::Batch { next, payload } => {
					if let Some(write) = payload {
						let Poll::Ready(written) = write.poll(waiter, stream) else {
							return poll_parked(&mut self.group, waiter);
						};
						written?;
						*payload = None;
						self.index += 1;
						self.group.keep_alive();
						continue;
					}
					let Some(frame) = self.buf.get(*next) else {
						self.state = FetchGroupState::Yield;
						continue;
					};
					// Yield charged the first object before reading the batch.
					if *next > 0 {
						ready!(self.budget.poll_yield(waiter));
					}
					*next += 1;
					if Self::capped(self.slice, self.index) {
						return Poll::Ready(self.finish());
					}
					let ordinal = self.group.index() - self.buf.len() as u64 + *next as u64 - 1;
					let frame = frame.clone();
					let (id, tie) = self.next_id(frame.fields.as_deref(), frame.frame.timestamp)?;
					self.index = id;
					if Self::capped(self.slice, self.index) {
						return Poll::Ready(self.finish());
					}
					if self.index < self.slice.skip {
						self.index += 1;
						self.group.keep_alive();
						continue;
					}
					let header = self.object(&frame, self.group_gap(track, ordinal), tie)?;
					Publisher::buffer_fetch_object(stream, header)?;
					self.prior = Some(self.index);
					let FetchGroupState::Batch { payload, .. } = &mut self.state else {
						unreachable!("writing a batch");
					};
					*payload = Some(FetchPayloadWrite::new(frame.frame.payload));
				}
				FetchGroupState::Skip(frame) => {
					if stream.poll_closed(waiter).is_ready() {
						return Poll::Ready(Err(Error::Stream(StreamError::Cancel)));
					}
					if ready!(frame.poll_read_chunk(waiter))?.is_none() {
						self.index += 1;
						self.state = FetchGroupState::Yield;
					}
				}
				FetchGroupState::Partial { frame, chunk } => {
					if chunk.is_none()
						&& !stream.is_flushed()
						&& let Poll::Ready(Some(bytes)) = frame.poll_read_chunk(waiter)?
					{
						*chunk = Some(bytes);
					}
					if chunk.is_none() {
						let Poll::Ready(flushed) = stream.poll_flush(waiter) else {
							return poll_parked(&mut self.group, waiter);
						};
						flushed?;
					}
					if let Some(bytes) = chunk {
						let Poll::Ready(written) = stream.poll_write_all(waiter, bytes) else {
							return poll_parked(&mut self.group, waiter);
						};
						written?;
						*chunk = None;
					}
					if stream.poll_closed(waiter).is_ready() {
						return Poll::Ready(Err(Error::Stream(StreamError::Cancel)));
					}
					match ready!(frame.poll_read_chunk(waiter))? {
						Some(bytes) => *chunk = Some(bytes),
						None => self.state = FetchGroupState::Yield,
					}
				}
			}
		}
	}
}

use super::*;

/// One PROBE stream: send the type, then feed the peer's estimates into the
/// bandwidth producer until it FINs, sending each new target along the way.
pub(super) struct ProbeStream {
	/// Its place in line for the peer's stream credit while its stream opens.
	open: crate::transport::open::Open,
	subscriber: Subscriber,
	session: Transport,
	state: ProbeState,
	/// The target last sent; zero sends none.
	sent: bandwidth::Rate,
}

#[kio::machine(self.state: ProbeState)]
impl ProbeStream {
	pub(super) fn new(subscriber: &Subscriber) -> Self {
		Self {
			open: Default::default(),
			subscriber: subscriber.clone(),
			session: subscriber.session.clone(),
			state: ProbeState::Start,
			sent: bandwidth::Rate::ZERO,
		}
	}

	/// Run the stream, sending `target` whenever it differs from the last one sent.
	pub(super) fn poll(&mut self, waiter: &kio::Waiter, target: bandwidth::Rate) -> Poll<Result<(), Error>> {
		let mut stream: Stream<Transport, Version> = wait!(Open => {
			// Probe is best-effort telemetry; a session that is going away
			// has no use for a new estimate, so skip it rather than erroring.
			if self.subscriber.draining.going_away.is_set() {
				return Poll::Ready(Ok(()));
			}
			Stream::poll_open_with_log(&self.session, &mut self.open, self.subscriber.version, waiter, self.session.control_log())
		})?
		.with_stats(self.subscriber.origin.stats());
		stream.writer.buffer(&lite::ControlType::Probe)?;
		wait!(Send => stream.writer.poll_flush(waiter))?;
		Poll::Ready(wait!(Read => {
			// Deliver the target without holding up the estimates behind it. Only a flushed
			// writer takes the next one, so a peer that stops reading holds one target, and
			// the latest is sent once it drains.
			if let Poll::Ready(res) = stream.writer.poll_flush(waiter) {
				res?;
				if target != self.sent {
					// Zero reads as unknown on the wire, which retracts the last target.
					let bitrate = (target > bandwidth::Rate::ZERO).then_some(target.as_bps());
					stream.writer.buffer(&lite::Probe { bitrate, rtt: None })?;
					self.sent = target;
					if let Poll::Ready(res) = stream.writer.poll_flush(waiter) {
						res?;
					}
				}
			}
			let bandwidth = self.subscriber.recv_bandwidth.as_ref().expect("gated by RecvBandwidth");
			// Each estimate wakes every reader, so a peer streaming them must not hold
			// the session's other tasks.
			let mut budget = kio::coop::Budget::new(32);
			loop {
				ready!(budget.poll_yield(waiter));
				let Some(probe) = ready!(stream.reader.poll_recv::<lite::Probe>(waiter)).optional(&self.subscriber.session)? else {
					break Poll::Ready(Ok(()));
				};
				bandwidth.set(probe.bitrate.map(bandwidth::Rate::from_bps))?;
			}
		}))
	}
}

/// One announce-interest stream: sends the ANNOUNCE_REQUEST for a prefix, then
/// feeds every received announce into the origin. Only its *error* ends the
/// session; a publisher FIN is a clean end for the prefix alone.
pub(super) struct AnnouncePrefix {
	/// Its place in line for the peer's stream credit while its stream opens.
	open: crate::transport::open::Open,
	subscriber: Subscriber,
	/// The prefix discovery wants, which keys the machine.
	pub(super) prefix: Path,
	state: PrefixState,
	/// Holds the origin's announce consumers under the prefix unsynced
	/// until the peer's initial set is in. Dropped at the boundary the version
	/// marks, or with the stream.
	snapshot: Option<crate::model::Snapshot>,
	/// What the peer advertises on the stream, outside its state so [`limit`] reaches it.
	announced: Announced,
}

/// Apply a new limit to every announce stream of a session: hold back what the peer may no
/// longer publish to us, then bring back what it may again. The peer still holds each
/// advertisement either way.
///
/// The streams share the session's announce cap, so all of them give places back before any
/// takes more, and a limit that moves places between routes fits whatever order they are in.
pub(super) fn limit(permit: &crate::auth::Permit, streams: &mut [AnnouncePrefix]) -> Result<(), Error> {
	for stream in streams.iter_mut() {
		stream.announced.withhold(permit, &stream.subscriber);
	}
	for stream in streams {
		stream.announced.restore(permit, &stream.subscriber)?;
	}
	Ok(())
}

impl kio::Task for AnnouncePrefix {
	type Output = Result<(), Error>;

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Self::Output> {
		let res = ready!(AnnouncePrefix::poll(self, waiter));
		if res.is_err() {
			// Ending the session, this drops a set the peer never delivered before the session's
			// close says why.
			self.subscriber.origin.unsync();
		}
		Poll::Ready(res)
	}
}

/// The announce-decode loop's state.
pub(super) struct PrefixRun {
	pub(super) responder_origin: Option<crate::Hop>,
	/// What we charge every announcement arriving on this stream. Resolved once:
	/// it comes from the connect config or the peer's SETUP, neither of which
	/// changes for the life of the session.
	pub(super) link_cost: u64,
	// Lite06+: announce ids. Each received `active` implicitly assigns the next
	// per-stream ordinal; `ended`/`restart` reference it instead of repeating the
	// path, and lite-07 bases name it too. Tracked even for announces we drop
	// locally (reflected loops), since the sender doesn't know we dropped them.
	pub(super) decoder: lite::AnnounceDecoder,
	/// Lite05+: the ANNOUNCE_STARTs of the initial set still to read. Anything else
	/// before them, or the stream ending, cuts the counted set short.
	initial: u64,
}

#[kio::machine(self.state: PrefixState)]
impl AnnouncePrefix {
	/// `snapshot` was taken when the prefix was first wanted, so a consumer of the
	/// origin never reads as synced before the request even goes out.
	pub(super) fn new(subscriber: Subscriber, prefix: Path, snapshot: crate::model::Snapshot) -> Self {
		Self {
			open: Default::default(),
			announced: Announced::new(subscriber.announces.clone(), subscriber.minted.clone()),
			subscriber,
			prefix,
			state: PrefixState::Start,
			snapshot: Some(snapshot),
		}
	}

	/// Fails the session on any error, [`Error::TooManyRequests`] included: a peer
	/// announcing more than the session allows loses the session.
	pub(super) fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		// Opening the control stream (after the GOAWAY gate).
		let mut stream: Stream<Transport, Version> = wait!(Open => Stream::poll_open(
			&self.subscriber.session,
			&mut self.open,
			self.subscriber.version,
			waiter
		))?
		.with_stats(self.subscriber.origin.stats());
		stream.writer.buffer(&lite::ControlType::Announce)?;
		// Lite04/05: ask the peer to filter out announces that already passed
		// through us, so the reflected ones never hit the wire. Encoding drops
		// this on every other version, where start_announce below is the only
		// filter.
		stream.writer.buffer(&lite::AnnounceRequest {
			prefix: self.prefix.clone(),
			exclude_hop: self.subscriber.self_origin,
		})?;
		wait!(Send => stream.writer.poll_flush(waiter))?;

		let version: Version = self.subscriber.version;
		// Lite03/04 mark no initial set, so the request going out is the best
		// boundary. Lite01/02 use ANNOUNCE_INIT, lite05/06 a count.
		if !version.has_announce_ok()
			&& !matches!(version, Version::Lite01 | Version::Lite02)
			&& let Some(snapshot) = self.snapshot.take()
		{
			snapshot.land_unmarked();
		}

		// Lite05+: reading the publisher's ANNOUNCE_OK.
		let ok = wait!(ReadOk => match self.subscriber.version.has_announce_ok() {
			true => stream.reader.poll_recv::<lite::AnnounceOk>(waiter).map(|msg| msg.announce().required(&self.subscriber.session)).map_ok(Some),
			false => Poll::Ready(Ok(None)),
		})?;
		// The publisher reports its own origin id, which we stamp onto every received
		// Announce's hop chain since it no longer does so itself. A peer may legally
		// report id 0 (no identity). Keep it: the assigned identity stays on `via` and
		// is never forwarded as a hop. Lite05/06 mark the initial set by count, the
		// ANNOUNCE_STARTs the publisher counted into it.
		let (responder_origin, initial): (Option<crate::Hop>, u64) = match ok {
			Some(ok) => {
				if ok.active == 0 {
					self.snapshot = None;
				}
				(Some(ok.origin), ok.active)
			}
			None => (None, 0),
		};

		// Waiting for the link cost (may block on the peer's SETUP).
		let link_cost: u64 = wait!(Cost => self.subscriber.poll_link_cost(waiter));
		let mut run: PrefixRun = PrefixRun {
			responder_origin,
			link_cost,
			decoder: lite::AnnounceDecoder::default(),
			initial,
		};
		self.announced.draining = self.subscriber.draining.is_set();

		// Lite01/02 send the initial set as one ANNOUNCE_INIT message, so they
		// read that before the update stream. Every other version streams it as
		// ordinary announces. Each suffix takes an announce slot, so a set past
		// what is left of the budget is refused before it is decoded.
		let init = wait!(ReadInit => match self.subscriber.version {
			Version::Lite01 | Version::Lite02 => {
				let budget = self.announced.slots.available();
				stream
					.reader
					.poll_recv_with(waiter, |r| lite::AnnounceInit::decode_within(r, *version, budget)).map(|msg| msg.announce().required(&self.subscriber.session))
					.map_ok(Some)
			}
			_ => Poll::Ready(Ok(None)),
		})?;
		if let Some(init) = init {
			for suffix in init.suffixes {
				let path = self.prefix.join(&suffix)?;
				// Lite01/02 don't carry hop information; the broadcast starts with
				// an empty chain and an unpriced link. Stats are attributed in the
				// model when this enters the origin via `route`.
				self.subscriber.start_announce(
					path,
					None,
					crate::Hops::new(),
					crate::origin::Cost::UNKNOWN,
					0,
					run.responder_origin,
					&mut self.announced,
				)?;
			}
			self.snapshot = None;
		}

		// Streaming announce updates.
		wait!(Run => 'run: {
			// A draining peer usually stops announcing, and a stale one says nothing at all,
			// so react to the signal itself; waiting for another message would leave the
			// route primary until the session finally closed.
			while let Poll::Ready(draining) = self.subscriber.draining.poll_changed(waiter, self.announced.draining) {
				self.announced.drain(draining);
			}
			// Each announce routes into the origin, so a peer streaming them must not hold
			// the session's other tasks. A yield has woken the task, and this arm always
			// ends Pending, so the routes below are still served this turn.
			let mut budget = kio::coop::Budget::new(32);
			while budget.poll_yield(waiter).is_ready() {
				match stream.reader.poll_recv::<lite::AnnounceBroadcast>(waiter).map(|msg| msg.announce().optional(&self.subscriber.session)) {
					Poll::Ready(Ok(Some(announce))) => {
						if run.initial > 0 {
							match announce {
								lite::AnnounceBroadcast::Active { .. } => run.initial -= 1,
								// An unknown type is no change, so it neither counts nor cuts.
								lite::AnnounceBroadcast::Skipped => {}
								_ => return Poll::Ready(Err(Error::ProtocolViolation)),
							}
						}
						self.subscriber.handle_announce(&self.prefix, announce, run, &mut self.announced)?;
						// Released only once the last counted route is in the origin.
						if run.initial == 0 {
							self.snapshot = None;
						}
					}
					Poll::Ready(Ok(None)) if run.initial > 0 => {
						return Poll::Ready(Err(Error::ProtocolViolation));
					}
					Poll::Ready(Ok(None)) => {
						// The publisher FINed: it has nothing (more) to announce for this
						// prefix (e.g. a publish-only peer). That's a clean completion of
						// this announce stream, not a session error, so finish our side
						// below and return Ok. Tearing down only the announce stream is correct
						// since no further progress can be made, but we must not
						// propagate an error that would kill the whole connection.
						break 'run Poll::Ready(());
					}
					Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
					Poll::Pending => break,
				}
			}
			// Serve the routes whose request queue woke, including any attached
			// above. Each route parks on its own waker, so the rest cost nothing.
			self.announced.poll_serve(&self.subscriber, waiter);
			Poll::Pending
		});
		let _ = stream.writer.closing();
		Poll::Ready(Ok(()))
	}
}

/// A source the announce half minted for one requested path, for the driver to serve.
pub(super) struct MintedSource {
	pub(super) path: Path,
	/// The identity the route announced, asked for on every request.
	pub(super) identity: Option<crate::Identity>,
	/// The node every request names (lite-07), or none to let the peer select.
	pub(super) node: Option<crate::route::NodeName>,
	pub(super) source: crate::model::broadcast::SourceGuard,
	/// The source's handlers, registered before its requester could ask it for anything.
	pub(super) handlers: crate::model::broadcast::SourceHandlers,
	/// Closes when the route that minted the source goes, or `None` for a direct
	/// single-session broadcast with no announcing route.
	pub(super) route: Option<kio::Consumer<()>>,
}

/// Serves the origin's track requests for one minted source until it closes: its
/// route goes, the peer stops selecting its identity, nothing holds it any more, or
/// the session dies. A closed source
/// takes no new tracks but lets those in flight run to their own end (moq-lite:
/// retraction does not disturb subscriptions already in flight); the session
/// dying drops them.
pub(super) struct SourceServe {
	pub(super) subscriber: Subscriber,
	path: Path,
	identity: Option<crate::Identity>,
	node: Option<crate::route::NodeName>,
	pub(super) source: crate::model::broadcast::SourceGuard,
	pub(super) dynamic: crate::broadcast::Requests,
	route: Option<kio::Consumer<()>>,
	// A dedicated close-watch handle, since each pending operation needs its own.
	closed: Transport,
	// Prove these nested tasks separately from the session's source task set.
	tracks: SendCell<kio::Tasks<TrackServeRun>>,
	/// Answers the datagram tracks consumers ask the source for.
	pub(super) datagram_requests: crate::broadcast::DatagramRequests,
	datagrams: SendCell<kio::Tasks<DatagramServe>>,
	// The source ended: no more track requests will arrive.
	ended: bool,
	/// Answers listings of the source with the peer's TRACKS.
	lister: crate::broadcast::Lister,
	/// The peer's listing, while anyone lists the source.
	///
	/// Boxed: a poll takes it out while it runs, and most sources have none.
	listing: Option<Box<TracksRecv>>,
}

/// Forwards the peer's TRACKS listing of a source into the source's lister.
pub(super) struct TracksRecv {
	/// Its place in line for the peer's stream credit while its stream opens.
	open: crate::transport::open::Open,
	session: Transport,
	stream: Option<Stream<Transport, Version>>,
	/// What the peer lists, by kind then name, each holding a `tracks` slot: discovery
	/// state the peer makes us hold.
	listed: TracksListed,
	synced: bool,
	/// Each event fans out to every reader, so a peer streaming add/remove churn must not
	/// hold the thread for as long as its bytes keep arriving.
	budget: kio::coop::Budget,
	/// A listing is a subscribe: it waits for a token that may cover the broadcast, and
	/// ends once the session stops allowing it.
	gate: crate::auth::Gate,
	/// Until the peer answers, what the source must still hold: the selected identity
	/// until the request is out, then no replacement, since a TRACKS request without an
	/// identity lists whichever one won the path when it arrived.
	unanswered: Option<crate::model::broadcast::RequestValidity>,
}

/// The tracks a peer lists, one map per kind since each kind is a namespace apart.
#[derive(Default)]
pub(super) struct TracksListed {
	tracks: HashMap<Arc<str>, crate::session::Slot>,
	datagrams: HashMap<Arc<str>, crate::session::Slot>,
}

impl TracksListed {
	fn of(&mut self, kind: crate::broadcast::Kind) -> &mut HashMap<Arc<str>, crate::session::Slot> {
		match kind {
			crate::broadcast::Kind::Track => &mut self.tracks,
			crate::broadcast::Kind::Datagrams => &mut self.datagrams,
		}
	}

	/// The key listed for `name` of `kind`, shared rather than copied.
	fn known(&self, kind: crate::broadcast::Kind, name: &str) -> Option<Arc<str>> {
		let listed = match kind {
			crate::broadcast::Kind::Track => &self.tracks,
			crate::broadcast::Kind::Datagrams => &self.datagrams,
		};
		listed.get_key_value(name).map(|(name, _)| name.clone())
	}
}

/// A TRACKS event, with its name resolved against what the listing holds.
#[derive(Debug)]
pub(super) enum Listing {
	Added(Arc<str>, lite::Listed),
	/// The listed name of that kind, or `None` if nothing of that kind and name is listed.
	Removed(crate::broadcast::Kind, Option<Arc<str>>),
	/// Like [`Self::Removed`].
	Finished(crate::broadcast::Kind, Option<Arc<str>>),
	Synced,
	Incomplete,
}

impl TracksRecv {
	/// Apply the peer's events until it ends the listing, or the error that ends it.
	pub(super) fn poll(&mut self, source: &SourceServe, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		match (&self.unanswered, &self.stream) {
			(Some(validity), None) => validity.check(waiter)?,
			(Some(validity), Some(_)) => validity.check_unanswered(waiter)?,
			(None, _) => {}
		}
		ready!(self.gate.poll_ready(waiter));
		if self.gate.poll_denied(waiter).is_ready() {
			return Poll::Ready(Err(Error::Stream(crate::StreamError::Unauthorized)));
		}
		let version = source.subscriber.version;
		let stream = match &mut self.stream {
			Some(stream) => stream,
			None => {
				let mut stream = ready!(Stream::poll_open(&self.session, &mut self.open, version, waiter))?;
				stream = stream.with_stats(source.subscriber.origin.stats());
				stream.writer.buffer(&lite::ControlType::Tracks)?;
				stream.writer.buffer(&lite::Tracks {
					broadcast: source.path.clone(),
					identity: source.identity.clone(),
					node: source.node,
				})?;
				self.stream.insert(stream)
			}
		};
		ready!(stream.writer.poll_flush(waiter))?;
		let resync = ready!(source.subscriber.peer_setup.poll_track_resync(waiter));
		loop {
			ready!(self.budget.poll_yield(waiter));
			// Resolved while the name is still the wire's: only a new listing copies it, and
			// a removal is a lookup.
			let listed = &self.listed;
			let event = ready!(stream.reader.poll_recv_with(waiter, |r| {
				Ok(match lite::TracksEvent::decode(r, version)? {
					lite::TracksEvent::Added { name, info } => Listing::Added(name.as_ref().into(), info),
					lite::TracksEvent::Removed { kind, name } => Listing::Removed(kind, listed.known(kind, &name)),
					lite::TracksEvent::Finished { kind, name } => Listing::Finished(kind, listed.known(kind, &name)),
					lite::TracksEvent::Synced => Listing::Synced,
					lite::TracksEvent::Incomplete => Listing::Incomplete,
				})
			}))
			.optional(&source.subscriber.session)?;
			self.unanswered = None;
			let Some(event) = event else {
				return Poll::Ready(Ok(()));
			};
			match event {
				Listing::Added(name, info) => {
					let listed = self.listed.of(info.kind());
					if listed.contains_key(&name) {
						return Poll::Ready(Err(protocol_violation(
							&source.subscriber.session,
							"duplicate TRACKS event",
						)));
					}
					let slot = source.subscriber.tracks.acquire()?;
					match info {
						lite::Listed::Track(info) => source.lister.add(name.clone(), crate::track::Info::from(info))?,
						lite::Listed::Datagrams(info) => source.lister.add(name.clone(), datagram::Info::from(info))?,
					}
					listed.insert(name, slot);
				}
				Listing::Removed(kind, name) => {
					let name =
						name.ok_or_else(|| protocol_violation(&source.subscriber.session, "unknown listed track"))?;
					self.listed.of(kind).remove(&name);
					source.lister.remove(kind, name)?;
				}
				Listing::Finished(kind, name) => {
					let name =
						name.ok_or_else(|| protocol_violation(&source.subscriber.session, "unknown listed track"))?;
					self.listed.of(kind).remove(&name);
					source.lister.finish(kind, name)?;
				}
				Listing::Incomplete => {
					if !resync || !self.synced {
						return Poll::Ready(Err(protocol_violation(
							&source.subscriber.session,
							"unexpected TRACKS_INCOMPLETE",
						)));
					}
					self.synced = false;
					source.lister.unsync();
				}
				Listing::Synced => {
					if std::mem::replace(&mut self.synced, true) {
						return Poll::Ready(Err(protocol_violation(
							&source.subscriber.session,
							"duplicate TRACKS event",
						)));
					}
					// Synced when the peer is, so a track listed after it is new upstream too.
					source.lister.synced();
				}
			}
		}
	}
}

impl SourceServe {
	pub(super) fn gate(&self) -> crate::auth::Gate {
		if self.route.is_none() {
			crate::auth::Gate::direct(self.subscriber.auth.clone(), self.path.clone())
		} else {
			crate::auth::Gate::new(
				self.subscriber.auth.clone(),
				self.path.clone(),
				crate::auth::Direction::Subscribe,
			)
		}
	}

	pub(super) fn new(mut subscriber: Subscriber, minted: MintedSource) -> Self {
		if subscriber.version.has_datagrams() && !subscriber.version.has_datagram_tracks() {
			subscriber.legacy_datagrams = Default::default();
		}
		let closed = subscriber.session.clone();
		Self {
			lister: minted.handlers.lister,
			listing: None,
			subscriber,
			path: minted.path,
			identity: minted.identity,
			node: minted.node,
			source: minted.source,
			datagram_requests: minted.handlers.datagrams,
			dynamic: minted.handlers.tracks,
			route: minted.route,
			closed,
			tracks: SendCell::default(),
			datagrams: SendCell::default(),
			ended: false,
		}
	}

	/// Answer the source's listings while anyone lists it, from the peer's TRACKS.
	fn poll_listing(&mut self, waiter: &kio::Waiter) {
		// Taken out while it runs, since it reads the rest of the source.
		let mut listing = self.listing.take();
		loop {
			match &mut listing {
				None => {
					if !matches!(self.lister.poll_wanted(waiter), Poll::Ready(Ok(()))) {
						break;
					}
					if !self.subscriber.version.has_tracks() {
						// An empty answer would claim the peer lists nothing.
						self.lister.abort(Error::Stream(crate::StreamError::NotSupported));
						continue;
					}
					listing = Some(Box::new(TracksRecv {
						open: Default::default(),
						session: self.subscriber.session.clone(),
						stream: None,
						listed: TracksListed::default(),
						synced: false,
						budget: kio::coop::Budget::new(32),
						gate: self.gate(),
						unanswered: Some(self.dynamic.validity().start()),
					}));
				}
				Some(_) if self.lister.poll_unwanted(waiter).is_ready() => {
					// Dropping the stream resets it.
					listing = None;
					self.lister.clear();
				}
				Some(recv) => match recv.poll(self, waiter) {
					Poll::Pending => break,
					// The peer's broadcast ended, whether or not its retraction has arrived:
					// end the listing and let go of what it listed.
					Poll::Ready(Ok(())) => {
						listing = None;
						self.lister.end();
					}
					Poll::Ready(Err(err)) => {
						tracing::debug!(broadcast = %self.path, %err, "tracks failed");
						if let Some(stream) = recv.stream.take() {
							stream.writer.abort(&err);
						}
						listing = None;
						self.lister.abort(err);
					}
				},
			}
		}
		self.listing = listing;
	}
}

impl kio::Task for SourceServe {
	type Output = ();

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		let _ = self.tracks.poll(waiter);
		let _ = self.datagrams.poll(waiter);
		// A batch of queued requests must not hold the thread from the session's other tasks.
		let mut budget = kio::coop::Budget::new(32);

		loop {
			if self.closed.poll_closed(waiter).is_ready() {
				// Session gone.
				return Poll::Ready(());
			}
			self.poll_listing(waiter);
			if self.ended {
				// Done once the tracks in flight are.
				ready!(self.datagrams.poll(waiter));
				return self.tracks.poll(waiter);
			}
			if let Poll::Ready(Ok(request)) = self.datagram_requests.poll_requested(waiter) {
				let serve = DatagramServe::new(
					self.gate(),
					self.subscriber.clone(),
					self.path.clone(),
					(self.identity.clone(), self.node),
					self.dynamic.validity().clone(),
					self.source.consume(),
					request,
				);
				self.datagrams.push(serve);
				ready!(budget.poll_yield(waiter));
				continue;
			}
			match self.dynamic.poll_requested_track(waiter) {
				Poll::Ready(Ok(request)) => {
					let serve = TrackServe {
						validity: self.dynamic.validity().clone(),
						route: self.route.clone(),
						source: Some((*self.source).clone()),
						subscriber: self.subscriber.clone(),
						path: self.path.clone(),
						identity: self.identity.clone(),
						node: self.node,
						name: request.name().to_string(),
						meta: request.meta(),
						share: self
							.subscriber
							.version
							.has_skip()
							.then(|| self.subscriber.budget.open()),
						told: self.subscriber.link.is_some().then(|| request.told()),
					};
					// One machine per track serves its lone subscription and any number
					// of fetches concurrently.
					self.tracks.push(TrackServeRun::new(serve, request));
					ready!(budget.poll_yield(waiter));
				}
				// The source was finished (unannounced) or aborted.
				Poll::Ready(Err(err)) => {
					tracing::debug!(%err, "source closed");
					self.ended = true;
				}
				Poll::Pending => {
					// The route that minted the source went: close it now.
					if self
						.route
						.as_ref()
						.is_some_and(|route| route.poll_closed(waiter).is_ready())
					{
						self.source.close();
						continue;
					}
					// Nothing holds the source and no track is on its way: retire it, so
					// what the session keeps for the path goes with the fronts that used
					// it, and a later request asks the route afresh. Declined when a holder
					// or a track got there first, so look again either way.
					if self.source.poll_unheld(waiter).is_pending() {
						break;
					}
					self.source.close_unheld();
				}
			}
		}

		// Newly requested tracks start now rather than on the next wake.
		let _ = self.tracks.poll(waiter);
		let _ = self.datagrams.poll(waiter);
		Poll::Pending
	}
}

/// Every advertisement the peer currently has live on one announce stream.
///
/// A declined advertisement remains present with no route because the peer still
/// owns its path and announce id until it retracts or restarts it.
pub(super) struct Announced {
	routes: HashMap<Path, Held>,
	/// The session's announce cap, and one slot taken from it per entry in `routes`.
	slots: crate::session::Slots,
	held: Vec<crate::session::Slot>,
	/// The identity and epoch each advertisement serves, kept while it stands even when
	/// declined, so a restart that attaches it later serves the same stream, and whether
	/// the session minted it.
	identities: HashMap<Path, ((crate::Identity, u64), bool)>,
	minted: Minted,
	/// Attached routes whose request queue woke since the last serve pass. The
	/// driver wakes for every group the session carries, so a pass must cost what
	/// was requested, not every route the peer announced.
	pub(super) ready: kio::Queue<Path>,
	/// Whether this stream's routes rank as draining. New and reauthorized routes take it
	/// rather than the live signal, so one that changed since the last pass reaches them all
	/// through [`Self::drain`].
	pub(super) draining: bool,
}

/// What we made of one advertisement the peer holds.
pub(super) enum Held {
	/// Not in the origin for good: a reflection, or outside our origin's scope.
	Declined,
	/// Outside the session's limit: the route as advertised, attached once a
	/// limit allows it.
	Withheld(crate::origin::RouteInfo),
	/// In the origin, serving requests, with a slot for each place past the first it is filed at.
	Attached {
		route: Box<AnnouncedRoute>,
		_slots: crate::session::Slot,
	},
}

#[cfg(test)]
impl Default for Announced {
	fn default() -> Self {
		Self::new(Default::default(), Default::default())
	}
}

impl Drop for Announced {
	fn drop(&mut self) {
		// The stream closing ends none of its advertisements, which another may still carry.
		for (path, ((identity, _), minted)) in std::mem::take(&mut self.identities) {
			if minted {
				self.minted.release(&path, &identity, false);
			}
		}
	}
}

impl Announced {
	pub(super) fn new(slots: crate::session::Slots, minted: Minted) -> Self {
		Self {
			routes: HashMap::new(),
			slots,
			held: Vec::new(),
			identities: HashMap::new(),
			minted,
			ready: Default::default(),
			draining: false,
		}
	}

	pub(super) fn contains(&self, path: &Path) -> bool {
		self.routes.contains_key(path)
	}

	/// Attach a route, queued for its first serve pass.
	fn attach(
		&mut self,
		path: Path,
		route: crate::origin::RouteInfo,
		dynamic: crate::origin::Claim,
		slots: crate::session::Slot,
	) {
		let wake = crate::util::QueueWake::new(path.clone(), self.ready.clone());
		let route = AnnouncedRoute::new(route, dynamic, wake);
		route.waker.wake_by_ref();
		let held = Held::Attached {
			route: Box::new(route),
			_slots: slots,
		};
		self.routes.insert(path, held);
	}

	/// Put the peer's route into the origin, so paths under it resolve through this
	/// session on demand, or hold it back when the session's limit does not cover it.
	/// Returns whether it attached.
	///
	/// Fails with [`Error::TooManyRequests`] once the places it is filed at pass the session's cap.
	pub(super) fn offer(
		&mut self,
		subscriber: &Subscriber,
		path: Path,
		route: crate::origin::RouteInfo,
	) -> Result<bool, Error> {
		if !subscriber
			.auth
			.within_limit(crate::auth::Direction::Subscribe, path.as_str())
		{
			tracing::debug!(route = %subscriber.log_path(&path), "withholding announce outside the limit");
			self.routes.insert(path, Held::Withheld(route));
			return Ok(false);
		}
		// `reserve` took the slot of the first place.
		let slots = (self.slots).take(subscriber.origin.places(&path).saturating_sub(1))?;
		// An error means the prefix is outside our origin's scope, so don't serve it.
		match subscriber.origin.forward(&path, route.clone()) {
			Ok(dynamic) => {
				self.attach(path, route, dynamic, slots);
				Ok(true)
			}
			Err(_) => {
				self.declined(path);
				Ok(false)
			}
		}
	}

	pub(super) fn declined(&mut self, path: Path) {
		// Dropping a replaced route closes its sources.
		self.routes.insert(path, Held::Declined);
	}

	/// Record an advertisement before deciding what to do with it.
	///
	/// The peer owns the prefix from the moment it announces, whatever the receiver makes
	/// of it, so the record is taken up front and every way out of the decision leaves it
	/// standing. Accepting replaces it via [`Self::attach`]. Doing it this way rather than
	/// at each rejection is what stops the next early return from silently freeing a path
	/// the peer still holds.
	/// Only valid on a prefix the peer does not already hold, which the caller establishes
	/// with [`Self::contains`]. Overwriting an attached route is [`Self::declined`]'s job.
	///
	/// Fails with [`Error::TooManyRequests`] once the session holds as many as it allows.
	pub(super) fn reserve(&mut self, path: Path, identity: Option<(crate::Identity, u64)>) -> Result<(), Error> {
		debug_assert!(!self.routes.contains_key(&path), "reserved a prefix already advertised");
		self.held.push(self.slots.acquire()?);
		let identity = match identity {
			Some(identity) => (identity, false),
			None => ((self.minted.acquire(&path), 0), true),
		};
		self.forget(&path, false);
		self.identities.insert(path.clone(), identity);
		self.routes.insert(path, Held::Declined);
		Ok(())
	}

	/// The identity and epoch the advertisement at `path` serves.
	pub(super) fn identity(&self, path: &Path) -> Option<(crate::Identity, u64)> {
		self.identities.get(path).map(|(identity, _)| identity.clone())
	}

	/// Drop the identity recorded for `path`, releasing it if the session minted it, and
	/// retiring it if the peer `ended` the advertisement.
	fn forget(&mut self, path: &Path, ended: bool) {
		if let Some(((identity, _), true)) = self.identities.remove(path) {
			self.minted.release(path, &identity, ended);
		}
	}

	pub(super) fn attached(&mut self, path: &Path) -> Option<&mut AnnouncedRoute> {
		match self.routes.get_mut(path)? {
			Held::Attached { route, .. } => Some(route.as_mut()),
			_ => None,
		}
	}

	/// Retire this session's advertisement without invalidating another live
	/// session from the same peer. Dropping its sources closes their requests.
	pub(super) fn withdraw(&mut self, path: &Path) {
		self.forget(path, true);
		let Some(held) = self.routes.remove(path) else {
			return;
		};
		self.held.pop();
		if let Held::Attached { route: entry, .. } = held {
			entry.dynamic.withdrawn();
		}
	}

	/// Serve queued requests on every ready route: mint a source per requested
	/// path, answer the requester with its consumer, and hand the source to the
	/// driver's serve machines, which own it from then on.
	pub(super) fn poll_serve(&mut self, subscriber: &Subscriber, waiter: &kio::Waiter) {
		while let Poll::Ready(Ok(path)) = self.ready.poll_pop(waiter) {
			// A route retired since it woke has nothing left to serve.
			let Some(Held::Attached { route: entry, .. }) = self.routes.get_mut(&path) else {
				continue;
			};
			// No origin node to name before lite-07.
			mint_sources(subscriber, entry, None);
		}
	}

	/// Hold back every attached route `permit` no longer covers, closing its sources (tracks in
	/// flight end on their own gates, with `Unauthorized`) and giving back the slots it took
	/// past its first.
	fn withhold(&mut self, permit: &crate::auth::Permit, subscriber: &Subscriber) {
		for (path, held) in &mut self.routes {
			if let Held::Attached { route, .. } = held
				&& !permit.within_limit(path.as_str())
			{
				tracing::info!(route = %subscriber.log_path(path), "announce no longer authorized");
				*held = Held::Withheld(route.route.clone());
			}
		}
	}

	/// Attach every withheld route `permit` covers.
	fn restore(&mut self, permit: &crate::auth::Permit, subscriber: &Subscriber) -> Result<(), Error> {
		let covered: Vec<_> = (self.routes.iter())
			.filter_map(|(path, held)| match held {
				Held::Withheld(route) if permit.within_limit(path.as_str()) => Some((path.clone(), route.clone())),
				_ => None,
			})
			.collect();
		for (path, mut route) in covered {
			tracing::info!(route = %subscriber.log_path(&path), "announce authorized again");
			route.draining = self.draining;
			self.offer(subscriber, path, route)?;
		}
		Ok(())
	}

	/// Rank every attached route last (the peer sent a GOAWAY or is stale), or not (it is
	/// live again).
	fn drain(&mut self, draining: bool) {
		self.draining = draining;
		for held in self.routes.values_mut() {
			if let Held::Attached { route: entry, .. } = held {
				entry.drain(draining);
			}
		}
	}
}

/// Serve the queued requests on a route whose queue woke: mint a source per requested
/// path, answer the requester with its consumer, and hand the source to the driver's
/// serve machines. Every request through it names `node`, which claims the broadcast
/// (lite-07; none lets the peer select).
pub(super) fn mint_sources<K: Clone + Send + Sync + 'static>(
	subscriber: &Subscriber,
	entry: &mut AnnouncedRoute<K>,
	node: Option<crate::route::NodeName>,
) {
	let root = subscriber.origin.root();
	// Cleared before polling, so a request landing mid-pass queues the route again.
	entry.wake.popped();
	let cx = std::task::Context::from_waker(&entry.waker);
	while let Poll::Ready(Some(request)) = entry.park.poll(&cx, |waiter| entry.dynamic.poll_requested(waiter)) {
		// The request path is absolute; the wire (and our origin handle)
		// speak paths relative to the session's root.
		let Some(path) = request.path().strip_prefix(root) else {
			// Outside our root: nothing we could name on the wire.
			continue;
		};
		let path = path.clone();
		// A request naming the identity reaches only that stream, so only a source on
		// a wire that cannot name one must stop once the peer no longer selects what
		// minted it.
		let validity = if subscriber.version.has_identity() {
			Default::default()
		} else {
			crate::model::broadcast::RequestValidity::for_source(&entry.dynamic, request.path())
		};
		// The source is whole before the requester sees it: relayed, and with every
		// handler in place, so what it asks for before the serve machine first runs
		// queues instead of failing `NotFound`, and its listing waits for the peer's.
		// Accepted before the push, so the requester holds the source before its serve
		// machine can see it unheld.
		let source = crate::model::broadcast::SourceGuard::new(
			subscriber.origin.create_source(path.clone(), validity),
			subscriber.version.has_datagram_tracks(),
		);
		// A metadata reader gets a copy of its own, filled by a metadata subscription.
		if subscriber.version.has_meta() {
			source.serve_meta();
		}
		let handlers = crate::model::broadcast::SourceHandlers::new(source.requests());
		request.serve(&*source);
		let _ = subscriber.sources.try_push(MintedSource {
			path,
			identity: entry.route.identity.clone(),
			node,
			source,
			handlers,
			route: Some(entry.live.consume()),
		});
	}
}

/// One received announce: the served route announced into the origin (the
/// advertisement plus its request queue), which mints a source per requested path
/// beneath it.
pub(super) struct AnnouncedRoute<K = Path> {
	/// The route as last announced (post-charge), so a drain can rank it last
	/// without recomputing the chain.
	pub(super) route: crate::origin::RouteInfo,
	/// Dropping it retracts the route and rejects its queued requests.
	pub(super) dynamic: crate::origin::Claim,
	/// Closes as the route goes, which closes every source it minted.
	live: kio::Producer<()>,
	/// Queues this route on its prefix's ready set when its request queue wakes.
	wake: Arc<crate::util::QueueWake<K>>,
	pub(super) waker: std::task::Waker,
	/// Keeps this route's registration on its request queue alive between passes.
	park: kio::Park,
}

impl<K: Clone + Send + Sync + 'static> AnnouncedRoute<K> {
	pub(super) fn new(
		route: crate::origin::RouteInfo,
		dynamic: crate::origin::Claim,
		wake: Arc<crate::util::QueueWake<K>>,
	) -> Self {
		Self {
			route,
			dynamic,
			live: Default::default(),
			waker: std::task::Waker::from(wake.clone()),
			wake,
			park: kio::Park::default(),
		}
	}

	/// Update the route metadata without changing its content identity.
	pub(super) fn update(&mut self, route: crate::origin::RouteInfo) {
		self.route = route.clone();
		let _ = self.dynamic.update(route);
	}

	/// Rank the route last (the peer sent a GOAWAY or is stale), or not: every other
	/// candidate outranks a draining one while it stays selectable as the last path, at its
	/// real cost.
	fn drain(&mut self, draining: bool) {
		if self.route.draining == draining {
			return;
		}
		self.route.draining = draining;
		let _ = self.dynamic.update(self.route.clone());
	}
}

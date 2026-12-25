use super::*;

/// Serves one PROBE stream: bandwidth estimates until the peer closes its side.
///
/// Reports when the supervisor's estimate moves enough to matter, or once the
/// last report ages out, rather than on a timer: an idle session costs nothing.
pub(super) struct ProbeServe {
	pub(super) shared: Arc<Shared>,
	runtime: crate::clock::Deadlines,
	pub(super) stream: Option<Stream<Transport, Version>>,
	/// The supervisor's estimate. Holding it is what keeps the supervisor sampling.
	estimate: kio::Consumer<crate::session::Estimate>,
	/// The estimate last weighed, so only a new one wakes this stream.
	seen: Option<crate::session::Estimate>,
	last_sent: Option<(lite::Probe, crate::clock::Instant)>,
	/// When the unsent change becomes worth reporting by age alone.
	due: crate::clock::Deadline,
	/// A peer streaming targets still lets the session's other tasks run.
	budget: kio::coop::Budget,
	/// This stream's key in the session's `peer_targets`.
	pub(super) id: u64,
}

impl ProbeServe {
	/// The shortest age the bitrate threshold decays from.
	const PROBE_INTERVAL: Duration = Duration::from_millis(100);
	const PROBE_MAX_AGE: Duration = Duration::from_secs(10);
	const PROBE_MAX_DELTA: f64 = 0.25;
	const PROBE_RTT_DELTA: f64 = 0.25;

	/// Whether a metric moved enough to be worth another report. Gaining or
	/// losing a value always counts; both unknown never does.
	fn moved(prev: Option<u64>, next: Option<u64>, threshold: f64) -> bool {
		match (prev, next) {
			(None, None) => false,
			(Some(prev), Some(next)) => {
				if prev == 0 {
					return next != 0;
				}
				(next as f64 - prev as f64).abs() / prev as f64 >= threshold
			}
			_ => true,
		}
	}

	/// How old the last report must be before this bitrate change is worth
	/// another. The threshold decays linearly from [`Self::PROBE_MAX_DELTA`] at
	/// [`Self::PROBE_INTERVAL`] to zero at [`Self::PROBE_MAX_AGE`]: a stale estimate
	/// is worth refreshing for a smaller move.
	fn bitrate_due(prev: Option<u64>, next: Option<u64>) -> Duration {
		let (Some(prev), Some(next)) = (prev, next) else {
			return match prev == next {
				true => Self::PROBE_MAX_AGE,
				false => Duration::ZERO,
			};
		};
		if prev == 0 {
			return match next {
				0 => Self::PROBE_MAX_AGE,
				_ => Duration::ZERO,
			};
		}
		let delta = (next as f64 - prev as f64).abs() / prev as f64;
		if delta >= Self::PROBE_MAX_DELTA {
			return Duration::ZERO;
		}
		let range = Self::PROBE_MAX_AGE - Self::PROBE_INTERVAL;
		Self::PROBE_MAX_AGE - range.mul_f64(delta / Self::PROBE_MAX_DELTA)
	}

	pub(super) fn new(
		shared: Arc<Shared>,
		runtime: crate::clock::Deadlines,
		stream: Stream<Transport, Version>,
	) -> Self {
		Self {
			id: shared.probe_streams.fetch_add(1, Ordering::Relaxed) + 1,
			estimate: shared.estimate.consume(),
			seen: None,
			shared,
			stream: Some(stream),
			last_sent: None,
			due: crate::clock::Deadline::new(&runtime),
			runtime,
			budget: kio::coop::Budget::new(32),
		}
	}

	pub(super) fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		let res = ready!(self.poll_probe(waiter));
		// The stream carried the target, so it lapses with it, back to another open
		// stream's target if a replacement already sent one.
		self.shared.clear_peer_target(self.id);
		if let Err(err) = &res {
			self.stream.take().expect("stream present").writer.abort(err);
		}
		Poll::Ready(res)
	}

	pub(super) fn poll_probe(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		let stream = self.stream.as_mut().expect("stream present");

		loop {
			// Deliver the previous estimate before weighing the next one.
			ready!(stream.writer.poll_flush(waiter))?;

			// The peer's target, recorded for the session's sender. Without one the
			// session ignores it, as a Report-level publisher must, but it is still
			// consumed so buffered bytes cannot hide the peer's FIN or a malformed
			// complete message.
			loop {
				match stream
					.reader
					.poll_recv::<lite::Probe>(waiter)
					.map(|msg| msg.optional(&self.shared.session))
				{
					Poll::Ready(Ok(Some(probe))) => {
						let target = probe.bitrate.map(crate::bandwidth::Rate::from_bps);
						self.shared
							.set_peer_target(self.id, target.unwrap_or(crate::bandwidth::Rate::ZERO));
						ready!(self.budget.poll_yield(waiter))
					}
					Poll::Ready(Ok(None)) => return Poll::Ready(Ok(())),
					Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
					Poll::Pending => break,
				}
			}

			let estimate = match self.seen {
				// The first report reads the transport: the supervisor only samples
				// for this stream from the next poll on.
				None => {
					// Mark the current value seen, so only the supervisor's next change wakes us.
					self.seen = Some(*self.estimate.read());
					crate::session::Estimate::read(&self.shared.session)
				}
				Some(seen) => {
					let changed = match self.estimate.poll(waiter, |current| match **current != seen {
						true => Poll::Ready(**current),
						false => Poll::Pending,
					}) {
						Poll::Ready(Ok(current)) => Some(current),
						// The session is ending; age alone can still refresh a report.
						Poll::Ready(Err(_)) | Poll::Pending => None,
					};
					match changed {
						Some(current) => {
							self.seen = Some(current);
							current
						}
						None => {
							ready!(self.due.poll(waiter));
							*self.estimate.read()
						}
					}
				}
			};

			// The two fields are independent on the wire, each using 0 for unknown,
			// so a transport that exposes only one still has something to report.
			// Anything this version can't carry is dropped here rather than by the
			// encoder, so it reads as unknown to every check below.
			let report = lite::Probe {
				bitrate: estimate.send_rate.map(crate::bandwidth::Rate::as_bps),
				rtt: self
					.shared
					.version
					.has_probe_rtt()
					.then(|| estimate.rtt.map(|d| d.as_millis() as u64))
					.flatten(),
			};

			// Nothing left to report. Say so once if it retracts a value the peer is
			// still holding, then stay quiet rather than repeating "unknown" every
			// time the max age comes around.
			let unknown = report.bitrate.is_none() && report.rtt.is_none();
			if unknown
				&& !self
					.last_sent
					.as_ref()
					.is_some_and(|(prev, _)| prev.bitrate.is_some() || prev.rtt.is_some())
			{
				self.due.set(None);
				continue;
			}

			let now = self.runtime.now();
			let due = match &self.last_sent {
				None => Some(now),
				Some((prev, at)) => {
					let wait = match Self::moved(prev.rtt, report.rtt, Self::PROBE_RTT_DELTA) {
						true => Duration::ZERO,
						false => Self::bitrate_due(prev.bitrate, report.bitrate),
					};
					at.checked_add(wait)
				}
			};

			if due.is_some_and(|due| due <= now) {
				stream.writer.buffer(&report)?;
				self.last_sent = Some((report, now));
				// A retraction is final until something is measured again.
				self.due.set(match unknown {
					true => None,
					false => now.checked_add(Self::PROBE_MAX_AGE),
				});
			} else {
				self.due.set(due);
			}
		}
	}
}

/// Serves one announce-interest stream: the initial set, then updates as routes,
/// demand, and the origin change.
pub(super) struct AnnounceServe {
	_withdrawing: crate::session::Withdrawing,
	shared: Arc<Shared>,
	stream: Option<Stream<Transport, Version>>,
	state: AnnounceState,
}

#[kio::machine(self.state: AnnounceState)]
impl AnnounceServe {
	pub(super) fn new(shared: Arc<Shared>, stream: Stream<Transport, Version>) -> Self {
		Self {
			_withdrawing: shared.withdrawal.register(),
			shared,
			stream: Some(stream),
			state: AnnounceState::Start,
		}
	}

	pub(super) fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		// Reading the ANNOUNCE_REQUEST.
		let interest = wait!(Decode => {
			let stream = self.stream.as_mut().expect("stream present");
			stream.reader.poll_recv::<lite::AnnounceRequest>(waiter).map(|msg| msg.announce().required(&self.shared.session))
		})?;
		let prefix: crate::Path = interest.prefix.clone();
		// The identity whose routes we filter out. Lite-04/05 carry it per
		// announce stream; lite-06+ reads the session-wide SETUP Hop
		// parameter, the same identity the subscribe path excludes. A peer that
		// declares nothing falls back to the identity the session assigned it.
		let assigned: Hop = self.shared.peer_node.into();
		let exclude_hop: Option<Hop> = match self.shared.version.has_exclude_hop() {
			true => Some(match interest.exclude_hop {
				Hop::UNKNOWN => assigned,
				hop => hop,
			}),
			// Waits on the peer's SETUP below (lite-05, whose wire carries no
			// per-stream exclude_hop).
			false if self.shared.version.has_setup_stream() => None,
			false => Some(assigned),
		};
		let exclude_hop = wait!(ExcludeHop => match exclude_hop {
			Some(hop) => Poll::Ready(*hop),
			None => self.shared.peer_setup.poll_hop(waiter).map(|hop| hop.unwrap_or(*assigned)),
		});
		let (origin, announced, run): (origin::Consumer, origin::Routes, AnnounceRun) = self.start(prefix, exclude_hop);

		// Streaming announce updates.
		wait!(Run => {
			let stream = self.stream.as_mut().expect("stream present");
			let withdrawing = self.shared.withdrawal.poll(waiter).is_ready();
			if withdrawing {
				run.withdraw(stream, origin, announced)?;
			}
			let res = ready!(run.poll(stream, origin, announced, waiter, || protocol_violation(&self.shared.session,"unexpected bytes after ANNOUNCE_REQUEST")));
			if let Err(err) = res {
				Self::abort(&mut self.stream, origin.root(), err);
			}
			Poll::Ready(())
		});
		Poll::Ready(Ok(()))
	}

	/// End the stream on an error, quietly when the session is only closing.
	fn abort(stream: &mut Option<Stream<Transport, Version>>, prefix: &crate::Path, err: Error) {
		tracing::debug!(%err, %prefix, "announce stream ended");
		stream.take().expect("stream present").writer.abort(&err);
	}

	pub(super) fn start(
		&self,
		prefix: crate::Path,
		exclude_hop: Hop,
	) -> (origin::Consumer, origin::Routes, AnnounceRun) {
		// If the requested prefix is outside our scope (an empty origin, or a token
		// that doesn't grant it), we simply have nothing to announce. Respond with an
		// empty set and keep the stream open (the subscriber treats a FIN here as a
		// fatal stream close), rather than erroring, which would reset the stream.
		// The wire prefix decodes as a literal path, scoped as its whole subtree; a prefix
		// no grant can spell (holding a `*`) reaches nothing.
		// The cursor is rooted at the prefix so every update arrives named as its
		// wire suffix, a route covering the prefix included: that one presents at
		// the root, as the empty suffix.
		let origin = self
			.shared
			.origin
			.scope(&prefix, &crate::Prefixes::all())
			.unwrap_or_else(|_| self.shared.origin.empty());
		// Register the split-horizon peer on the announce cursor too. The origin
		// model uses this exposure to park a reflected copy before it can replace
		// the source we are currently advertising to that peer.
		let origin = origin.excluding(exclude_hop);
		// Lite03 and later carry the hop path, so only routes with room for our hop
		// under the origin's cap are advertised; Lite01/02 hide the depth entirely.
		let origin = match self.shared.version {
			Version::Lite01 | Version::Lite02 => origin,
			_ => origin.forwardable(),
		};
		let announced = origin.routes();
		let mut run = AnnounceRun::new(prefix, self.shared.self_origin, self.shared.version);
		run.auth = Some(crate::auth::Gate::new(
			self.shared.auth.clone(),
			run.prefix.clone(),
			crate::auth::Direction::Publish,
		));
		(origin, announced, run)
	}
}

/// The announce loop's state, minus the handles it borrows per poll so the test
/// shim can supply its own.
pub(super) struct AnnounceRun {
	// The requested prefix. Updates arrive named relative to it, but the grant
	// matches paths relative to the origin's root.
	prefix: crate::Path,
	self_origin: Hop,
	version: Version,
	// Lite06+: announce ids. Every `active` we send implicitly assigns the next
	// per-stream ordinal, and `ended` references the id instead of repeating the
	// path. Only announces that actually hit the wire get an id (filtered ones
	// were never seen by the peer). Lite07 also picks compression bases here.
	encoder: lite::AnnounceEncoder,
	// The routes the peer currently holds, keyed by the suffix under the requested
	// prefix.
	live: HashMap<crate::Path, Advertised>,
	phase: AnnouncePhase,
	initial: Option<usize>,
	replay: bool,
	// Our grant and the ceiling on the peer: only what both let us publish is
	// announced, and a shrink withdraws what they no longer cover.
	pub(super) auth: Option<crate::auth::Gate>,
	epoch: u64,
	// What we may announce right now.
	permit: crate::auth::Permit,
}

/// What the peer holds for one advertised suffix.
pub(super) struct Advertised {
	/// The announce id, on versions that assign them.
	id: Option<u64>,
	/// The chain and cost last put on the wire. The origin also reports changes the
	/// wire cannot carry (the route's source, servability), which must not restart.
	hops: Hops,
	cost: crate::origin::Cost,
}

pub(super) enum AnnouncePhase {
	/// The version-specific initial burst has not been sent yet.
	Init,
	Running,
	Withdrawing,
	/// The origin ended: FIN sent, waiting for the acknowledgement.
	Closing,
}

impl AnnounceRun {
	pub(super) fn new(prefix: crate::Path, self_origin: Hop, version: Version) -> Self {
		Self {
			prefix,
			self_origin,
			version,
			encoder: lite::AnnounceEncoder::new(version),
			live: HashMap::new(),
			phase: AnnouncePhase::Init,
			initial: None,
			replay: false,
			auth: None,
			epoch: 0,
			permit: Default::default(),
		}
	}

	fn sent(&mut self, stream: &mut Stream<Transport, Version>) -> Result<(), Error> {
		if let Some(remaining) = &mut self.initial {
			*remaining = remaining.saturating_sub(1);
			if *remaining == 0 {
				stream.writer.buffer(&lite::AnnounceBroadcast::Synced { prefix: 0 })?;
				self.initial = None;
			}
		}
		Ok(())
	}

	/// Whether we may announce `suffix` (relative to the requested prefix).
	fn permitted(&self, suffix: &crate::Path) -> bool {
		self.permit.matches(self.prefix.rejoin(suffix).as_str())
	}

	/// Apply a change to what we may announce: withdraw what it no longer covers and,
	/// when it grew, re-read the origin to announce what it now does.
	fn regrant(
		&mut self,
		stream: &mut Stream<Transport, Version>,
		origin: &origin::Consumer,
		permit: crate::auth::Permit,
	) -> Result<(), Error> {
		let grew = !self.permit.covers(&permit);
		self.permit = permit;
		if self.version.has_synced() {
			self.replay = true;
			return Ok(());
		}

		let revoked: Vec<_> = self
			.live
			.keys()
			.filter(|suffix| !self.permitted(suffix))
			.cloned()
			.collect();
		for suffix in revoked {
			let absolute = origin.root().rejoin(&suffix);
			tracing::debug!(route = %absolute, "announce no longer authorized");
			self.retract(stream, suffix, &absolute)?;
		}
		if !grew {
			return Ok(());
		}

		// A route withheld earlier left no trace on the cursor, so read the origin's current
		// state from a fresh one and start what the grant now covers. The cursor itself stays:
		// whatever it has pending for the routes the peer holds (an update, a restart, an end
		// still waiting out its hold) arrives through the loop as usual.
		let mut snapshot = origin.routes();
		let mut current: HashMap<crate::Path, crate::origin::RouteInfo> = HashMap::new();
		while let Some(event) = snapshot.try_next() {
			match event {
				origin::RouteEvent {
					kind: origin::RouteKind::Start | origin::RouteKind::Update | origin::RouteKind::Restart,
					announce: update,
				} => {
					current.insert(update.prefix, update.route);
				}
				origin::RouteEvent {
					kind: origin::RouteKind::End | origin::RouteKind::Offline,
					announce: update,
				} => {
					current.remove(&update.prefix);
				}
			}
		}

		for (suffix, route) in current {
			if self.live.contains_key(&suffix) || !self.permitted(&suffix) {
				continue;
			}
			let absolute = origin.root().rejoin(&suffix);
			if let Some((hops, cost)) = self.outgoing(&route, &absolute) {
				self.advertise(stream, suffix, hops, cost, &absolute)?;
			}
		}
		Ok(())
	}

	/// Put `suffix` on the wire with this chain and cost: start it, restart it in place
	/// when its metadata changed, or leave it alone when the peer already holds it.
	fn advertise(
		&mut self,
		stream: &mut Stream<Transport, Version>,
		suffix: crate::Path,
		hops: Hops,
		cost: crate::origin::Cost,
		absolute: &crate::Path,
	) -> Result<(), Error> {
		match self.live.get_mut(&suffix) {
			// The peer would decode what it already holds.
			Some(advertised) if advertised.hops == hops && advertised.cost == cost => {}
			// A metadata update on a live advertisement: restart it in
			// place (lite-05 restarts via a duplicate ANNOUNCE).
			Some(advertised) if lite::update_supported(self.version) => {
				tracing::debug!(route = %absolute, "reannounce");
				advertised.hops = hops.clone();
				advertised.cost = cost;
				match advertised.id {
					Some(id) => stream
						.writer
						.buffer(&lite::AnnounceBroadcast::Update { id, hops, cost })?,
					// lite-05: a duplicate ANNOUNCE, which assigns no id.
					None => stream.writer.buffer(&lite::AnnounceBroadcast::Active {
						suffix: lite::PathRef::literal(suffix),
						hops,
						cost,
					})?,
				}
				self.sent(stream)?;
			}
			// Pre-restart versions have no way to update a live
			// advertisement; the peer keeps the original chain.
			Some(_) => {}
			None => {
				tracing::debug!(route = %absolute, "announce");
				self.start(stream, suffix, hops, cost)?;
			}
		}
		Ok(())
	}

	/// The chain and cost to put on the wire for `route`, or `None` when it must
	/// not be forwarded.
	fn outgoing(
		&self,
		route: &crate::origin::RouteInfo,
		absolute: &crate::Path,
	) -> Option<(Hops, crate::origin::Cost)> {
		let mut hops = route.hops.clone();

		// A route that already passed through us is a reflection. The origin
		// filters these on receive, so this is defensive.
		if self.self_origin != Hop::UNKNOWN && hops.contains(&self.self_origin) {
			tracing::debug!(route = %absolute, "dropping reflected route");
			return None;
		}

		// Lite05+ moves the self-stamp to the receiver, which appends our id (reported
		// once via AnnounceOk) on receipt. Older versions stamp it here, dropping if the
		// chain is full.
		if !self.version.has_announce_ok() && hops.push(self.self_origin).is_err() {
			tracing::warn!(route = %absolute, "dropping announce; hop chain at MAX_HOPS (possible loop)");
			return None;
		}

		// Pre-lite-06 wires carry no cost at all, leaving hop count as the
		// effective metric exactly as before.
		let cost = match self.version.has_route_cost() {
			true => route.cost,
			false => crate::origin::Cost::UNKNOWN,
		};
		Some((hops, cost))
	}

	/// Start advertising `suffix`, recording its announce id.
	pub(super) fn start(
		&mut self,
		stream: &mut Stream<Transport, Version>,
		suffix: crate::Path,
		hops: Hops,
		cost: crate::origin::Cost,
	) -> Result<(), Error> {
		let (id, wire) = self.encoder.start(suffix.clone());
		self.live.insert(
			suffix,
			Advertised {
				id,
				hops: hops.clone(),
				cost,
			},
		);
		stream.writer.buffer(&lite::AnnounceBroadcast::Active {
			suffix: wire,
			hops,
			cost,
		})?;
		self.sent(stream)?;
		Ok(())
	}

	/// Replace the peer's advertisement for `suffix` with another identity or epoch: an
	/// end and a fresh start, so the peer mints another identity for it.
	fn restart(
		&mut self,
		stream: &mut Stream<Transport, Version>,
		suffix: crate::Path,
		hops: Hops,
		cost: crate::origin::Cost,
		absolute: &crate::Path,
	) -> Result<(), Error> {
		tracing::debug!(route = %absolute, "restart");
		self.retract(stream, suffix.clone(), absolute)?;
		self.start(stream, suffix, hops, cost)?;
		Ok(())
	}

	/// Retract the peer's advertisement for `suffix`, if it holds one.
	fn retract(
		&mut self,
		stream: &mut Stream<Transport, Version>,
		suffix: crate::Path,
		absolute: &crate::Path,
	) -> Result<(), Error> {
		let Some(advertised) = self.live.remove(&suffix) else {
			// Filtered on the way out; the peer never saw it.
			return Ok(());
		};
		crate::util::shrink(&mut self.live);
		tracing::debug!(route = %absolute, "unannounce");
		match advertised.id {
			Some(id) => {
				self.encoder.end(id);
				stream.writer.buffer(&lite::AnnounceBroadcast::EndedId { id })?
			}
			// An ended announce doesn't need hops; the receiver matches on path only.
			None => stream.writer.buffer(&lite::AnnounceBroadcast::Ended {
				suffix,
				hops: Hops::new(),
			})?,
		}
		self.sent(stream)?;
		Ok(())
	}

	/// Buffer ANNOUNCE_INIT (Lite01/02) or ANNOUNCE_OK and its initial actives (Lite05+).
	fn init(
		&mut self,
		stream: &mut Stream<Transport, Version>,
		origin: &origin::Consumer,
		announced: &mut origin::Routes,
	) -> Result<(), Error> {
		if !matches!(self.version, Version::Lite01 | Version::Lite02) && !self.version.has_announce_ok() {
			return Ok(());
		}
		if self.version.has_synced() {
			stream.writer.buffer(&lite::AnnounceOk {
				origin: self.self_origin,
				active: 0,
			})?;
			self.initial = Some(announced.pending_len());
			return Ok(());
		}
		let initial: Vec<_> = super::super::replay::initial(std::iter::from_fn(|| announced.try_next()))
			.into_iter()
			.filter_map(|update| {
				let suffix = update.prefix;
				if !self.permitted(&suffix) {
					return None;
				}
				let absolute = origin.root().rejoin(&suffix);
				let (hops, cost) = self.outgoing(&update.route, &absolute)?;
				tracing::debug!(route = %absolute, "announce");
				Some((suffix, hops, cost))
			})
			.collect();
		match self.version {
			Version::Lite01 | Version::Lite02 => {
				let suffixes = initial.iter().map(|(suffix, ..)| suffix.clone()).collect();
				stream.writer.buffer(&lite::AnnounceInit { suffixes })?;
				// The peer holds these now, so a later retraction or narrower grant ends them.
				for (suffix, hops, cost) in initial {
					self.live.insert(suffix, Advertised { id: None, hops, cost });
				}
			}
			_ => {
				stream.writer.buffer(&lite::AnnounceOk {
					origin: self.self_origin,
					active: initial.len() as u64,
				})?;
				for (suffix, hops, cost) in initial {
					self.start(stream, suffix, hops, cost)?;
				}
			}
		}
		Ok(())
	}

	/// Retract every live announcement and FIN once flushed. An unanswered request
	/// still gets its initial burst first, since the peer expects that before a FIN.
	pub(super) fn withdraw(
		&mut self,
		stream: &mut Stream<Transport, Version>,
		origin: &origin::Consumer,
		announced: &mut origin::Routes,
	) -> Result<(), Error> {
		match self.phase {
			AnnouncePhase::Withdrawing | AnnouncePhase::Closing => return Ok(()),
			AnnouncePhase::Init => self.init(stream, origin, announced)?,
			AnnouncePhase::Running => {}
		}
		for suffix in self.live.keys().cloned().collect::<Vec<_>>() {
			self.retract(stream, suffix.clone(), &origin.root().rejoin(&suffix))?;
		}
		if self.initial.take().is_some() {
			stream.writer.buffer(&lite::AnnounceBroadcast::Synced { prefix: 0 })?;
		}
		self.phase = AnnouncePhase::Withdrawing;
		Ok(())
	}

	/// Stream updates as they arrive. Closure wins the race so a dead peer can't
	/// stall on a busy announce feed.
	pub(super) fn poll(
		&mut self,
		stream: &mut Stream<Transport, Version>,
		origin: &origin::Consumer,
		announced: &mut origin::Routes,
		waiter: &kio::Waiter,
		violation: impl FnOnce() -> Error,
	) -> Poll<Result<(), Error>> {
		if matches!(self.phase, AnnouncePhase::Init) {
			// Start from the grant the setup token earns, so the initial set never
			// advertises something it would withdraw, or abort over, a moment later.
			if let Some(auth) = &self.auth {
				ready!(auth.poll_setup_answered(waiter));
				if let Poll::Ready(permit) = auth.poll_permit(&mut self.epoch, waiter) {
					self.permit = permit;
				}
			}
			self.init(stream, origin, announced)?;
			self.phase = AnnouncePhase::Running;
		}

		loop {
			// Deliver the buffered updates before selecting more work.
			ready!(stream.writer.poll_flush(waiter))?;

			if matches!(self.phase, AnnouncePhase::Withdrawing) {
				stream.writer.finish()?;
				self.phase = AnnouncePhase::Closing;
			}

			if matches!(self.phase, AnnouncePhase::Closing) {
				return stream.writer.poll_closed(waiter);
			}

			if self.replay {
				let revoked = self
					.live
					.keys()
					.filter(|suffix| !self.permitted(suffix))
					.cloned()
					.collect();
				announced.replay(self.live.keys(), &revoked);
				self.replay = false;
			}

			// A grant change applies before the next update, so a route it no longer
			// covers is withdrawn rather than re-sent.
			if let Some(auth) = &self.auth
				&& let Poll::Ready(permit) = auth.poll_permit(&mut self.epoch, waiter)
				&& self.permit != permit
			{
				self.regrant(stream, origin, permit)?;
				continue;
			}

			if let Poll::Ready(res) = stream.reader.poll_recv::<NoUpdate>(waiter) {
				return Poll::Ready(match res {
					Received::Ended => Ok(()),
					Received::Reset(err, _) => Err(err),
					Received::Malformed(_) | Received::Truncated(_) => Err(violation()),
					Received::Message(never) => match never {},
				});
			}
			if self.initial == Some(0) {
				stream.writer.buffer(&lite::AnnounceBroadcast::Synced { prefix: 0 })?;
				self.initial = None;
				continue;
			}
			let Poll::Ready(next) = announced.poll_next(waiter) else {
				if self.initial.take().is_some() {
					stream.writer.buffer(&lite::AnnounceBroadcast::Synced { prefix: 0 })?;
					continue;
				}
				return Poll::Pending;
			};

			let (update, active, restart) = match next {
				Some(origin::RouteEvent {
					kind: origin::RouteKind::Start | origin::RouteKind::Update,
					announce: update,
				}) => (update, true, false),
				Some(origin::RouteEvent {
					kind: origin::RouteKind::Restart,
					announce: update,
				}) => (update, true, true),
				Some(origin::RouteEvent {
					kind: origin::RouteKind::End | origin::RouteKind::Offline,
					announce: update,
				}) => (update, false, false),
				None => {
					if self.initial.take().is_some() {
						stream.writer.buffer(&lite::AnnounceBroadcast::Synced { prefix: 0 })?;
						continue;
					}
					// The buffer is empty (flushed at the loop top), so FIN now and
					// wait for the acknowledgement.
					stream.writer.finish()?;
					self.phase = AnnouncePhase::Closing;
					continue;
				}
			};

			let absolute = origin.root().rejoin(&update.prefix);
			let suffix = update.prefix;

			if !active || !self.permitted(&suffix) {
				self.retract(stream, suffix, &absolute)?;
				continue;
			}

			match self.outgoing(&update.route, &absolute) {
				Some((hops, cost)) if restart && self.live.contains_key(&suffix) => {
					self.restart(stream, suffix, hops, cost, &absolute)?;
				}
				Some((hops, cost)) => self.advertise(stream, suffix, hops, cost, &absolute)?,
				// The chain must not be forwarded (reflected, or full): retract
				// whatever the peer holds.
				None => self.retract(stream, suffix, &absolute)?,
			}
		}
	}
}

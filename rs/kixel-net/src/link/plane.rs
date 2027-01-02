//! Runs one service's Route Streams, one each way.

use std::{
	collections::BTreeSet,
	sync::Arc,
	task::{Poll, ready},
	time::Duration,
};

use super::{
	Error, Limits, Peer, Reader, ResetCode, Writer,
	answer::Answer,
	driver,
	error::Fault,
	heard::{Heard, Usage},
	rooted::{self, Rooted},
	service::{Lane, Plane as Shown, Service},
	stream::{Ended, Recv},
	violation,
};
use crate::{
	Path, Prefixes,
	auth::Grant,
	clock::{Deadline, Deadlines, Instant},
	goaway::GoingAway,
	route::{self, NodeName, node, relay},
	transport::{Metrics as _, poll::Session},
	wire::{self, Header, Route},
};

/// What the link knows that its planes act on.
pub(super) struct Context<'a, S: Session> {
	pub session: &'a S,
	pub clock: &'a Deadlines,
	pub limits: &'a Limits,
	pub peer: Option<&'a Peer>,
	pub rights: &'a Rights,
	pub going_away: &'a GoingAway,
	/// The transport says the peer went quiet.
	pub stale: bool,
	pub min_rtt: Option<u64>,
}

/// What each end may do, as last read from the link's state.
#[derive(Clone, Default, PartialEq)]
pub(super) struct Rights {
	/// What the peer may, and whether that is decided.
	pub issued: Grant,
	pub decided: bool,
	/// What this end may, and whether the peer said.
	pub granted: Grant,
	pub answered: bool,
}

impl Rights {
	/// Whether both grants cover the whole tree, so the two ends may exchange routes.
	fn whole(&self, service: Service) -> bool {
		[&self.issued, &self.granted].into_iter().all(|grant| {
			let whole = |prefixes: &Prefixes| prefixes.matches("");
			whole(service.claims(grant)) && whole(service.requests(grant))
		})
	}

	/// Where the peer is told of claims: what it may request, and this end may claim.
	fn regions(&self, service: Service) -> BTreeSet<Path> {
		let regions = service.requests(&self.issued).intersect(service.claims(&self.granted));
		// One no path fits covers no claim.
		regions
			.iter()
			.filter_map(|prefix| Path::new(prefix.as_str()).ok())
			.collect()
	}
}

/// This end's Route Stream.
enum Sending<S: Session> {
	/// Waiting for the transport to open it.
	Opening,
	Open(Writer<S>),
}

/// How the plane stands.
enum Phase {
	/// Before this end says whether it would exchange routes.
	Deciding,
	/// It would, so the peer's own word decides.
	Offering,
	Running(Box<Running>),
	/// The peer does not run the service, or stopped.
	Off,
}

/// A baseline can restate every route on this connection. Coalesce qualifying
/// changes onto the driver's existing wakeup, with no periodic measurement timer.
pub(super) struct Baseline {
	pub sent: Option<u64>,
	at: Option<Instant>,
	pub deferred: Option<Instant>,
}

impl Baseline {
	pub(super) fn new(sent: Option<u64>, at: Instant) -> Self {
		Self {
			sent,
			at: sent.map(|_| at),
			deferred: None,
		}
	}

	pub(super) fn due(&self) -> Option<Instant> {
		self.at.map(|at| at.saturating_add(Duration::from_secs(5)))
	}

	pub(super) fn changed(&mut self, next: Option<u64>, now: Instant) -> bool {
		self.deferred = None;
		if self.sent == next {
			return false;
		}
		if let (Some(sent), Some(next)) = (self.sent, next) {
			let delta = sent.abs_diff(next);
			if delta < 5 || delta < sent.div_ceil(5) {
				return false;
			}
		}
		if let Some(due) = self.due().filter(|due| now < *due) {
			self.deferred = Some(due);
			return false;
		}
		self.at = Some(now);
		self.sent = next;
		true
	}
}

pub(super) fn baseline(session: &impl Session) -> Option<u64> {
	let ms = session.metrics().min_rtt()?.as_millis();
	Some(ms.min(u128::from(route::MAX_COST)) as u64)
}

struct Running {
	min_rtt: Option<u64>,
	stream: Arc<node::Stream>,
	/// The same, in the paths the peer uses.
	rooted: Rooted,
	routing: bool,
	/// The peer's cost and priority are in effect.
	priced: bool,
	/// The peer sent GOAWAY.
	peer_left: bool,
	/// This side sent GOAWAY, or leaves.
	leaving: bool,
	stale: bool,
	rights: Rights,
	answer: Answer,
	heard: Heard,
	/// Until the peer sent what it held at first; see [`Lane::synced`].
	syncing: Option<kio::Shared<bool>>,
	/// See [`Lane::asks`].
	asks: kio::Shared<u64>,
	/// The peer answered since `asks` last counted.
	answered: bool,
	/// How many claims broader than one of its prefixes the peer is told, as charged to it.
	presented: usize,
	/// Messages for the peer the writer has yet to take.
	out: Vec<Route>,
	/// When the peer counts as no longer reading, and what it had read when that was set.
	stall: Option<(Deadline, u64)>,
	/// Passes before the plane yields to the rest of the link.
	budget: kio::coop::Budget,
}

pub(super) struct Plane<S: Session> {
	lane: Arc<Lane<S>>,
	tag: u64,
	/// The node this end forwards as.
	node: Option<NodeName>,
	priority: i8,
	sending: Sending<S>,
	/// The peer's stream, once it opened one, and whether it would exchange routes.
	reader: Option<(Reader<S>, bool)>,
	phase: Phase,
}

impl<S: Session> Plane<S> {
	pub fn new(lane: Arc<Lane<S>>, tag: u64, node: Option<NodeName>, priority: i8) -> Self {
		Self {
			lane,
			tag,
			node,
			priority,
			sending: Sending::Opening,
			reader: None,
			phase: Phase::Deciding,
		}
	}

	/// The peer opened its Route Stream for the service.
	pub fn accept(&mut self, mut reader: Reader<S>, routing: bool) -> Result<(), Error> {
		if matches!(self.phase, Phase::Off) {
			reader.stop(ResetCode::NOT_SUPPORTED);
			return Ok(());
		}
		match self.reader.replace((reader, routing)) {
			None => Ok(()),
			Some(_) => {
				let fault = Fault::malformed("a second Route Stream for one service");
				Err(self.count(fault))
			}
		}
	}

	/// Why the link ends, counted if the route layer ends it.
	fn count(&self, fault: Fault) -> Error {
		match fault {
			Fault::Route(reason, err) => {
				if let Some(stats) = &self.lane.attach.stats {
					stats.route_closed(reason);
				}
				err
			}
			Fault::Link(err) => err,
		}
	}

	/// The peer runs the service no longer: what it gave goes.
	fn off(&mut self, usage: &mut Usage) {
		if let Phase::Running(running) = &mut self.phase {
			running.heard.clear(usage);
			usage.release_presented(std::mem::take(&mut running.presented));
		}
		self.phase = Phase::Off;
		if let Sending::Open(writer) = &mut self.sending {
			writer.reset(ResetCode::NOT_SUPPORTED);
		}
		self.lane.end();
	}

	/// An error ends the link, so it is counted once.
	pub fn poll(&mut self, link: &Context<'_, S>, usage: &mut Usage, waiter: &kio::Waiter) -> Result<(), Error> {
		self.run(link, usage, waiter).map_err(|fault| self.count(fault))
	}

	fn run(&mut self, link: &Context<'_, S>, usage: &mut Usage, waiter: &kio::Waiter) -> Result<(), Fault> {
		if matches!(self.phase, Phase::Off) {
			return Ok(());
		}
		let service = self.lane.service;
		if link.peer.is_some_and(|peer| !peer.services.contains(&service)) {
			self.off(usage);
			return Ok(());
		}
		if let (Some((_, true)), Some(Peer { node: None, .. })) = (&self.reader, link.peer) {
			return Err(Fault::role("routes from a peer that names no node"));
		}
		if matches!(self.phase, Phase::Deciding) {
			// One that never forwards has nothing to wait for, so its claims are asked for in
			// its first flight. One that does learns first whether the two exchange routes.
			let routing = match self.node {
				None => false,
				Some(_) => {
					let Some(peer) = link.peer.filter(|_| link.rights.decided && link.rights.answered) else {
						return Ok(());
					};
					peer.node.is_some() && self.lane.attach.exchanges() && link.rights.whole(service)
				}
			};
			self.phase = match routing {
				true => Phase::Offering,
				false => self.start(link, None)?,
			};
		}
		if matches!(self.phase, Phase::Offering)
			&& let Some((_, routing)) = &self.reader
		{
			// A grant may have narrowed since this end offered.
			if *routing && !link.rights.whole(service) {
				return Err(Error::Unauthorized.into());
			}
			let peer = link.peer.and_then(|peer| peer.node).filter(|_| *routing);
			self.phase = self.start(link, peer.map(NodeName::new))?;
		}
		if let Sending::Opening = self.sending {
			let Poll::Ready(stream) = link.session.poll_open_uni(waiter, driver::first()) else {
				return Ok(());
			};
			let mut writer = Writer::<S>::new(stream.map_err(|err| Error::transport(&err))?);
			let routing = match &self.phase {
				Phase::Offering => true,
				Phase::Running(running) => running.routing,
				Phase::Deciding | Phase::Off => false,
			};
			let mut out = wire::Encoder::default();
			out.varint(wire::stream::ROUTE);
			Header { service, routing }.encode(&mut out);
			writer.buffer(&out.into_inner());
			self.sending = Sending::Open(writer);
		}
		let Sending::Open(writer) = &mut self.sending else {
			return Ok(());
		};
		let Phase::Running(running) = &mut self.phase else {
			return match writer.poll_flush(waiter) {
				Poll::Ready(Err(ended)) => self.stopped(ended, usage),
				_ => Ok(()),
			};
		};
		match running.poll(
			service,
			link,
			self.priority,
			writer,
			self.reader.as_mut(),
			usage,
			waiter,
		)? {
			None => Ok(()),
			Some(Over::Stopped(ended)) => self.stopped(ended, usage),
			Some(Over::Finished) => {
				writer.finish();
				self.sending = Sending::Opening;
				self.off(usage);
				Ok(())
			}
		}
	}

	/// The peer no longer reads this end's stream.
	fn stopped(&mut self, ended: Ended, usage: &mut Usage) -> Result<(), Fault> {
		match ended {
			// Ahead of the SETUP that says so.
			Ended::Reset(ResetCode::NOT_SUPPORTED) => {
				self.off(usage);
				Ok(())
			}
			// Not counted, as a moq-lite-07 session's is not.
			Ended::Reset(_) => Err(violation("a Route Stream was stopped").into()),
			Ended::Failed(err) => Err(err.into()),
		}
	}

	/// File the link with the service's router, exchanging routes with `peer`.
	fn start(&self, link: &Context<'_, S>, peer: Option<NodeName>) -> Result<Phase, Fault> {
		let attach = &self.lane.attach;
		let service = self.lane.service;
		let role = match peer {
			Some(peer) => relay::Role::Routing(peer),
			None => relay::Role::Scoped(rooted::join(&attach.root, &attach.watch)?),
		};
		// The router ranks routes; a peer's claims are ranked as they arrive.
		let priority = link.peer.map_or(self.priority, |peer| self.priority.min(peer.priority));
		// A client is told of each claim apart; a relay only once both ends offered to say it.
		let reach = match peer {
			Some(_) => service.signals_reach() && link.peer.is_some_and(|peer| peer.reach.contains(&service)),
			None => true,
		};
		let min_rtt = link.min_rtt;
		let port = relay::Port {
			min_rtt,
			cost: link.peer.map_or(1, |peer| peer.cost),
			priority,
			// What an end that never forwards learns here goes nowhere else.
			upstream: attach.upstream || self.node.is_none(),
			local: attach.local,
			view_local: attach.view_local,
			reach,
			role,
		};
		let mut stream = attach.node.connect(self.tag, port)?.with_clock(link.clock.clone());
		if let Some(stats) = &attach.stats {
			stream = stream.with_stats(stats.clone());
		}
		let stream = Arc::new(stream);
		*self.lane.plane.lock() = Shown::Running(stream.clone());
		let routing = peer.is_some();
		let allowed = service.claims(&link.rights.issued).clone();
		Ok(Phase::Running(Box::new(Running {
			min_rtt,
			rooted: Rooted::new(stream.clone(), attach)?,
			stream,
			routing,
			priced: link.peer.is_some(),
			peer_left: false,
			leaving: false,
			stale: false,
			rights: link.rights.clone(),
			answer: Answer::new(routing, link.rights.regions(service)),
			heard: Heard::new(routing, allowed, priority, attach.hidden),
			syncing: Some(self.lane.synced.clone()),
			asks: self.lane.asks.clone(),
			answered: false,
			presented: 0,
			out: Vec::new(),
			stall: None,
			budget: kio::coop::Budget::new(64),
		})))
	}
}

impl<S: Session> Drop for Plane<S> {
	fn drop(&mut self) {
		self.lane.end();
	}
}

/// How a running plane ends.
enum Over {
	Stopped(Ended),
	Finished,
}

/// Where a pass of sending leaves off.
enum Sent {
	/// The budget is spent, and the task is woken for the rest.
	Yielded,
	/// Until the node has more to say, or the peer reads more.
	Waiting,
	/// The peer no longer listens.
	Stopped(Ended),
}

impl Running {
	#[expect(clippy::too_many_arguments, reason = "borrowed apart from the plane, once a poll")]
	fn poll<S: Session>(
		&mut self,
		service: Service,
		link: &Context<'_, S>,
		priority: i8,
		writer: &mut Writer<S>,
		mut reader: Option<&mut (Reader<S>, bool)>,
		usage: &mut Usage,
		waiter: &kio::Waiter,
	) -> Result<Option<Over>, Fault> {
		if !self.peer_left && link.going_away.poll(waiter).is_ready() {
			self.peer_left = true;
			self.stream.goaway();
		}
		if !self.leaving && link.going_away.poll_sent(waiter).is_ready() {
			self.leaving = true;
			self.stream.leave();
		}
		let min_rtt = link.min_rtt;
		if self.min_rtt != min_rtt {
			self.min_rtt = min_rtt;
			self.stream.set_min_rtt(min_rtt);
		}
		if self.stale != link.stale {
			self.stale = link.stale;
			self.stream.stale(link.stale);
		}
		// Before the first message, which the price applies to.
		if !self.priced
			&& let Some(peer) = link.peer
		{
			self.priced = true;
			self.stream.price(peer.cost)?;
			self.heard.prioritize(priority.min(peer.priority));
		}
		if self.rights != *link.rights {
			if self.routing && !link.rights.whole(service) {
				return Err(Error::Unauthorized.into());
			}
			self.rights = link.rights.clone();
			self.heard
				.permit(&self.rooted, service.claims(&self.rights.issued).clone())?;
			let regions = self.rights.regions(service);
			self.answer.permit(&mut self.rooted, regions, &mut self.out)?;
		}
		loop {
			while let Poll::Ready(now) = self.rooted.poll_broader(waiter) {
				usage.present(link.limits, self.presented, now)?;
				self.presented = now;
			}
			let yielded = match self.poll_send(link, writer, waiter)? {
				Sent::Stopped(over) => return Ok(Some(Over::Stopped(over))),
				Sent::Yielded => true,
				Sent::Waiting => false,
			};
			// Answered before its grant is decided, the peer would take there to be no claims.
			let Some((reader, _)) = reader.as_deref_mut().filter(|_| self.priced && self.rights.decided) else {
				return Ok(None);
			};
			let read = self.poll_recv(link, reader, usage, waiter);
			// A burst reaches the node's other links as one change.
			self.stream.flush();
			// Only a flush takes a prefix out of what is unsynced.
			if std::mem::take(&mut self.answered) {
				*self.asks.lock() += 1;
			}
			if self.heard.synced()
				&& let Some(synced) = self.syncing.take()
			{
				*synced.lock() = true;
			}
			match read? {
				// One read each poll, so a long send never starves it.
				Poll::Ready(None) if yielded => return Ok(None),
				Poll::Ready(None) => {}
				Poll::Ready(Some(over)) => return Ok(Some(over)),
				Poll::Pending => return Ok(None),
			}
		}
	}

	/// Send what the node has to say, until there is none, the peer reads no more, or the
	/// budget is spent.
	fn poll_send<S: Session>(
		&mut self,
		link: &Context<'_, S>,
		writer: &mut Writer<S>,
		waiter: &kio::Waiter,
	) -> Result<Sent, Fault> {
		loop {
			if self.budget.poll_yield(waiter).is_pending() {
				return Ok(Sent::Yielded);
			}
			for msg in self.out.drain(..) {
				writer.push(&msg)?;
			}
			match writer.poll_flush(waiter) {
				Poll::Ready(Ok(())) => self.stall = None,
				Poll::Ready(Err(ended)) => return Ok(Sent::Stopped(ended)),
				Poll::Pending => {
					// The node holds back no more than what changed, however slowly the peer
					// reads, so only one that stops reading is cut off.
					let written = writer.written();
					let patience = link.limits.patience;
					let stall = (self.stall.take())
						.filter(|(_, at)| *at == written)
						.unwrap_or_else(|| (Deadline::after(link.clock, patience), written));
					let (deadline, _) = self.stall.insert(stall);
					return match deadline.poll(waiter) {
						Poll::Ready(()) => Err(Fault::Route(
							route::Close::Stalled,
							Error::Timeout("a Route Stream stalled"),
						)),
						Poll::Pending => Ok(Sent::Waiting),
					};
				}
			}
			match self.rooted.poll_wire(waiter) {
				Poll::Ready(node::Msg::Ask(edit)) => self.heard.ask(edit, &mut self.out),
				Poll::Ready(msg) => self.answer.output(&mut self.rooted, msg, &mut self.out)?,
				Poll::Pending => {
					return Ok(match writer.poll_stopped(waiter) {
						Poll::Ready(ended) => Sent::Stopped(ended),
						Poll::Pending => Sent::Waiting,
					});
				}
			}
		}
	}

	/// Read what the peer sent, until it runs dry or enough is read. Ready with `None` for what
	/// that queued to be sent.
	fn poll_recv<S: Session>(
		&mut self,
		link: &Context<'_, S>,
		reader: &mut Reader<S>,
		usage: &mut Usage,
		waiter: &kio::Waiter,
	) -> Result<Poll<Option<Over>>, Fault> {
		let mut read = false;
		for _ in 0..32 {
			let msg = match reader.poll_message::<Route>(waiter) {
				Poll::Ready(Recv::Message(msg)) => msg,
				Poll::Ready(Recv::Finished) => return Ok(Poll::Ready(Some(Over::Finished))),
				Poll::Ready(Recv::Ended(Ended::Failed(err))) => return Err(err.into()),
				Poll::Ready(Recv::Ended(Ended::Reset(_))) => {
					let reason = "a Route Stream was reset";
					// The transport's close may reset the stream before the link hears of it.
					return Err(match link.session.poll_closed(waiter) {
						Poll::Ready(_) => violation(reason).into(),
						Poll::Pending => Fault::malformed(reason),
					});
				}
				Poll::Ready(Recv::Malformed(err)) => return Err(Fault::malformed(err.to_string())),
				Poll::Pending => {
					return Ok(match read {
						true => Poll::Ready(None),
						false => Poll::Pending,
					});
				}
			};
			read = true;
			match msg {
				Route::Request { remove, add } if !self.heard.batching() => {
					self.answer.request(&mut self.rooted, remove, add)?;
				}
				msg => {
					let answers = matches!(msg, Route::Ok | Route::Synced { .. });
					self.heard.recv(&self.rooted, msg, link.limits, usage, &mut self.out)?;
					self.answered |= answers;
				}
			}
		}
		Ok(Poll::Ready(None))
	}
}

/// Reads the header of a Route Stream the peer opened, `None` if it reset the stream first or
/// names a service unknown here.
pub(super) fn poll_header<S: Session>(
	reader: &mut Reader<S>,
	waiter: &kio::Waiter,
) -> Poll<Result<Option<Header>, Error>> {
	Poll::Ready(match ready!(reader.poll_header(waiter, Header::decode)) {
		Recv::Message(header) => Ok(header),
		// The peer's SETUP may have crossed one that says this end lacks the service.
		Recv::Ended(Ended::Reset(_)) => Ok(None),
		Recv::Ended(Ended::Failed(err)) => Err(err),
		Recv::Finished => Err(violation("a Route Stream without a header")),
		Recv::Malformed(err) => Err(violation(err.to_string())),
	})
}

//! Lite-07: the session's two Announce Streams, one each way.
//!
//! Each endpoint says everything about routing on one unidirectional stream: as a
//! subscriber, the edits of the prefixes it asks for, and as a publisher, the routes
//! and claims answering what its peer asks for. One stream each way keeps a side's
//! messages in order, so a route's claims never overtake the route.
//!
//! The session is one neighbour of the origin's route node for both directions. When
//! the session publishes from one origin and subscribes into another, each origin's
//! node gets a key of its own, and the two halves only share the streams.

use std::{
	collections::BTreeMap,
	sync::Arc,
	task::{Poll, ready},
};

use crate::{
	Error, Path, SessionError, coding,
	discovery::Change,
	lite::{self, AnnounceBroadcast as Msg, Version},
	origin,
	route::{node, relay},
	stats::RouteClose,
	transport::poll::Session as _,
};

use super::{Subscriber, protocol_violation, routed::Routed};
use crate::lite::publisher::routed::Answer;
use coding::{Recv, ResetKind};

/// The stream this session's messages go out on.
pub(in crate::lite) type Writer = coding::Writer<crate::transport::boxed::SendStream, Version>;

/// The stream the peer's messages arrive on.
pub(in crate::lite) type Reader = coding::Reader<crate::transport::boxed::RecvStream, Version>;

/// What the session answers its peer from.
pub(in crate::lite) struct Publish {
	pub origin: Arc<origin::Consumer>,
	pub auth: crate::auth::Link,
	pub withdrawal: crate::session::Withdrawal,
	pub start: Start,
}

/// When this side's route layer first asks the peer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::lite) enum Start {
	/// Its SETUP declared a Node ID: it forwards and trusts the peer with the whole tree,
	/// so it waits for the grant and the peer's SETUP to say how the two route.
	Routing,
	/// Its SETUP carried a token: it waits for that token's grant, so it never asks for
	/// more than the token earns.
	Granted,
	/// In its first flight.
	Now,
}

/// How long the peer may leave this side's stream unread before the session closes.
const STALL: std::time::Duration = std::time::Duration::from_secs(10);

/// Closes the session whose peer stopped reading the stream.
#[derive(Default)]
struct Stall {
	/// When the stream counts as stalled, and how much it had written when that was set.
	armed: Option<(crate::clock::Deadline, u64)>,
}

impl Stall {
	/// Ready once the writer made no progress for [`STALL`].
	fn poll(&mut self, subscriber: &Subscriber, written: u64, waiter: &kio::Waiter) -> Poll<()> {
		if self.armed.as_ref().is_none_or(|(_, at)| *at != written) {
			let deadline = crate::clock::Deadline::after(&subscriber.runtime, STALL);
			self.armed = Some((deadline, written));
		}
		let (deadline, _) = self.armed.as_mut().expect("armed above");
		ready!(deadline.poll(waiter));
		subscriber.session.close(
			lite::error::to_session_code(&SessionError::Timeout),
			"announce stream stalled",
		);
		Poll::Ready(())
	}
}

/// Where this side's stream stands.
enum Sending {
	Open(Writer),
	/// The session is leaving: the stream finishes once what it holds is flushed, which
	/// ends everything the peer was sent.
	Ending(Writer),
	/// Finished: waiting for the peer to read it.
	Closing(coding::Closing<crate::transport::boxed::SendStream, Version>),
	Closed,
}

impl Sending {
	/// The stream, until its FIN.
	fn writer(&mut self) -> Option<&mut Writer> {
		match self {
			Self::Open(writer) | Self::Ending(writer) => Some(writer),
			Self::Closing(_) | Self::Closed => None,
		}
	}
}

/// What reading the peer's stream waits on.
enum Reading {
	/// The setup token's answer, so an answer starts from the grant it earns, and the
	/// link's price when the session asked before learning it, since what the peer sends
	/// is charged it.
	Setup {
		priced: bool,
	},
	Open,
}

/// The route layer of a running session.
struct Running {
	sending: Sending,
	/// The peer's stream, once it opened one.
	reader: Option<Reader>,
	/// The peer finished its stream.
	finished: bool,
	reading: Reading,
	/// The session's keys on the route nodes: the subscribe origin's, then the publish
	/// origin's when that is another node.
	streams: Vec<Arc<node::Stream>>,
	routed: Routed,
	answer: Answer,
	/// Whether the route layer heard of the peer's GOAWAY.
	peer_left: bool,
	/// Whether the route layer heard that this side is leaving.
	leaving: bool,
	/// Whether the route layer last heard the peer is stale.
	stale: bool,
	stall: Stall,
	/// Passes before the machine yields, so a busy node cannot hold the task.
	budget: kio::coop::Budget,
}

enum State {
	/// Opening this side's stream.
	Opening,
	/// Waiting for what a routing session's route layer files it under: the grant, and the
	/// peer's SETUP.
	Setup(Box<Writer>),
	Running(Box<Running>),
}

/// Runs a lite-07 session's route layer on its two Announce Streams.
pub(super) struct RouteStream {
	subscriber: Subscriber,
	publish: Publish,
	/// Held until this side's routes are ended, so a draining session waits for that.
	withdrawing: Option<crate::session::Withdrawing>,
	open: crate::transport::open::Open,
	/// Held until the peer answers every token and the route layer applied what they grant: until
	/// then a prefix answered may still have more to show.
	owed: Option<crate::model::Owed>,
	/// What the origin wanted before the route layer started.
	wants: BTreeMap<Path, crate::model::Snapshot>,
	state: State,
}

impl kio::Task for RouteStream {
	type Output = Error;

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Error> {
		RouteStream::poll(self, waiter)
	}
}

impl RouteStream {
	pub(super) fn new(subscriber: Subscriber, publish: Publish) -> Self {
		Self {
			withdrawing: Some(publish.withdrawal.register()),
			owed: Some(subscriber.origin.owe()),
			subscriber,
			publish,
			open: Default::default(),
			wants: BTreeMap::new(),
			state: State::Opening,
		}
	}

	/// Keep just the current demand while the session is still starting.
	pub(super) fn update(&mut self, changes: impl Iterator<Item = Change>) {
		if let State::Running(running) = &mut self.state {
			running.routed.update(changes);
			return;
		}
		for change in changes {
			match change {
				Change::Open(prefix, snapshot) => self.wants.insert(prefix, snapshot),
				Change::Close(prefix) => self.wants.remove(&prefix),
			};
		}
	}

	/// Ready only with the error that ends the session.
	pub(super) fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Error> {
		let res = self.poll_run(waiter);
		if self.withdrawing.is_some() && !self.owes(waiter) {
			self.withdrawing = None;
		}
		match res {
			Poll::Ready(Err(err)) => {
				// Dropping this releases what the peer never delivered, before the session's close
				// says why.
				self.subscriber.origin.unsync();
				Poll::Ready(err)
			}
			Poll::Ready(Ok(())) | Poll::Pending => Poll::Pending,
		}
	}

	/// Whether a draining close still waits on this stream: until its FIN is acknowledged,
	/// unless the peer was never sent a route or claim for the FIN to end.
	fn owes(&self, waiter: &kio::Waiter) -> bool {
		match &self.state {
			State::Running(running) => match running.sending {
				Sending::Open(_) => true,
				Sending::Ending(_) | Sending::Closing(_) => running.answer.announced(),
				Sending::Closed => false,
			},
			// Nothing is announced before the route layer runs, and a leaving session never
			// starts it announcing.
			State::Opening | State::Setup(_) => self.publish.withdrawal.poll(waiter).is_pending(),
		}
	}

	pub(super) fn poll_run(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		loop {
			match &mut self.state {
				State::Opening => {
					let session = &self.subscriber.session;
					let stream = ready!(session.poll_open_uni(&mut self.open, waiter, Default::default()))
						.map_err(Error::from_transport)?;
					let mut writer: Writer =
						Writer::new(stream, self.subscriber.version).with_stats(self.subscriber.origin.stats());
					writer.buffer(&lite::DataType::Announce)?;
					self.state = State::Setup(Box::new(writer));
				}
				State::Setup(_) => {
					let running = ready!(self.poll_setup(waiter))?;
					self.state = State::Running(Box::new(running));
				}
				State::Running(running) => {
					// Read before the grant is, so the last answer's grant is applied by the release.
					let answered = self.owed.is_some() && self.publish.auth.poll_answered(waiter).is_ready();
					let res = running.poll(&self.subscriber, &self.publish, waiter);
					if answered && res.is_pending() {
						self.owed = None;
					}
					return res;
				}
			}
		}
	}

	/// File the session with the route nodes once [`Start`] allows, reading the peer's
	/// answers once [`Reading`] does.
	fn poll_setup(&mut self, waiter: &kio::Waiter) -> Poll<Result<Running, Error>> {
		let subscriber = &self.subscriber;
		if self.publish.start == Start::Granted {
			ready!(self.publish.auth.poll_setup_answered(waiter));
		}
		let (link_cost, routing, priced) = match self.publish.start {
			Start::Routing => {
				// Start from the grant the setup token earns, so the initial set never
				// advertises something it would end a moment later.
				ready!(self.publish.auth.poll_setup_answered(waiter));
				let link_cost = ready!(subscriber.poll_link_cost(waiter));
				// Two endpoints that both declared a Node ID exchange routes.
				let peer = ready!(subscriber.peer_setup.poll_node(waiter));
				(link_cost, peer, true)
			}
			// No routes to exchange, so nothing waits on the peer's SETUP: the link is priced
			// at the default until it says otherwise, before anything it sends is read.
			Start::Granted | Start::Now => match subscriber.poll_link_cost(waiter) {
				Poll::Ready(link_cost) => (link_cost, None, true),
				Poll::Pending => (lite::DEFAULT_COST, None, false),
			},
		};
		let permit = subscriber.auth.view(crate::auth::Direction::Subscribe);

		let answering = self.publish.origin.route_node();
		let shared = answering.same(&subscriber.origin.route_node());
		let routing = routing.filter(|_| shared);
		let mut routed = Routed::new(
			subscriber,
			link_cost,
			permit,
			shared.then_some(&self.publish.origin),
			routing,
		)?;
		let mut streams = vec![routed.stream()];
		if !shared {
			let port = relay::Port {
				min_rtt: None,
				// The peer prices the link on what it receives; nothing here charges it.
				cost: 1,
				priority: 0,
				upstream: self.publish.origin.upstream() || !self.publish.origin.proxy(),
				// It gives this node nothing.
				local: false,
				view_local: self.publish.origin.local_view(),
				reach: true,
				// This origin asks the peer for nothing.
				role: relay::Role::Scoped(Vec::new()),
			};
			let stats = self.publish.origin.stats();
			let stream = (answering.connect(subscriber.peer_setup.tag(), port))
				.map_err(|err| {
					stats.route_closed(crate::route::close(err));
					Error::ProtocolViolation
				})?
				.with_clock(subscriber.runtime.clone())
				.with_stats(Arc::new(stats.clone()));
			streams.push(Arc::new(stream));
		}
		let main = streams.last().expect("the session's key").clone();
		let answer = Answer::new(
			self.publish.origin.clone(),
			self.publish.auth.clone(),
			main,
			subscriber.announces.clone(),
			routing.is_some(),
		);
		// A routing peer is sent everything and sends anything, so neither grant may
		// leave part of the tree out.
		if routing.is_some() && !(answer.whole() && routed.whole()) {
			return Poll::Ready(Err(Error::Stream(crate::StreamError::Unauthorized)));
		}
		let wants = std::mem::take(&mut self.wants);
		routed.update(
			wants
				.into_iter()
				.map(|(prefix, snapshot)| Change::Open(prefix, snapshot)),
		);
		let State::Setup(writer) = std::mem::replace(&mut self.state, State::Opening) else {
			unreachable!("polled in setup");
		};
		Poll::Ready(Ok(Running {
			sending: Sending::Open(*writer),
			reader: None,
			finished: false,
			reading: Reading::Setup { priced },
			streams,
			routed,
			answer,
			peer_left: false,
			leaving: false,
			stale: false,
			stall: Stall::default(),
			budget: kio::coop::Budget::new(32),
		}))
	}
}

impl Running {
	fn poll(&mut self, subscriber: &Subscriber, publish: &Publish, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		// A draining peer usually stops announcing, so react to the GOAWAY itself. Each
		// signal stays set, so each is taken once rather than locking the node every poll.
		let going_away = &subscriber.draining.going_away;
		if !self.peer_left && going_away.poll(waiter).is_ready() {
			self.peer_left = true;
			self.routed.goaway();
		}
		// Our leaving also offers this side's routes over the session as draining. Either way a
		// successor session to the peer ranks as usual.
		if !self.leaving && going_away.poll_sent(waiter).is_ready() {
			self.leaving = true;
			self.routed.leave();
		}
		// A stale peer's routes rank as draining until it is live again, where a GOAWAY lasts.
		while let Poll::Ready(stale) = subscriber.draining.poll_stale(waiter, self.stale) {
			self.stale = stale;
			self.routed.stale(stale);
		}
		// Before the grant below, so the grant the answer earns applies before any read.
		if let Reading::Setup { priced } = &mut self.reading {
			if !*priced && let Poll::Ready(link_cost) = subscriber.poll_link_cost(waiter) {
				// As `Routed::new` prices it.
				self.routed.stream().price(link_cost.max(1)).map_err(|err| {
					subscriber.origin.stats().route_closed(crate::route::close(err));
					Error::ProtocolViolation
				})?;
				*priced = true;
			}
			if *priced && publish.auth.poll_setup_answered(waiter).is_ready() {
				self.reading = Reading::Open;
			}
		}

		if let Err(err) = self.routed.poll_permit(&subscriber.auth, waiter) {
			// A narrowed grant is not the route layer's; only what the node refused is.
			if let Some(kind) = self.routed.cause() {
				subscriber.origin.stats().route_closed(kind);
			}
			return Poll::Ready(Err(err));
		}

		// What the node queued goes out before the peer's next messages are read, and
		// what those queue is served before the machine rests. The peer's stream is
		// read whether or not it reads this side's, so two peers that both fell behind
		// never wait on each other.
		loop {
			self.answer.poll_charge(waiter)?;
			if let Poll::Ready(Err(err)) = self.poll_send(subscriber, publish, waiter) {
				return Poll::Ready(Err(err));
			}
			if !self.poll_receive(subscriber, waiter)? {
				break;
			}
		}
		// Serve the claims whose request queue woke. Each parks on its own waker, so
		// the rest cost nothing.
		self.routed.poll(waiter);
		Poll::Pending
	}

	/// Send what the node queued for the peer, and serve what it queued for the origin.
	/// Ready only with an error.
	fn poll_send(
		&mut self,
		subscriber: &Subscriber,
		publish: &Publish,
		waiter: &kio::Waiter,
	) -> Poll<Result<(), Error>> {
		loop {
			ready!(self.budget.poll_yield(waiter));
			// What the node serves through the session goes into the origin whether or not
			// the peer reads this side's stream.
			for stream in &self.streams {
				while let Poll::Ready(output) = stream.poll_serve(waiter) {
					self.routed.output(output);
				}
			}
			match &mut self.sending {
				Sending::Open(writer) | Sending::Ending(writer) => {
					// Deliver what is buffered before taking more work.
					match writer.poll_flush(waiter) {
						Poll::Ready(flushed) => {
							flushed?;
							self.stall.armed = None;
						}
						Poll::Pending => {
							// What the node has yet to send stays as large as what changed, however
							// slowly the peer reads, so only a peer that stops reading is cut off.
							if self.stall.poll(subscriber, writer.written(), waiter).is_ready() {
								subscriber.origin.stats().route_closed(RouteClose::Stalled);
								return Poll::Ready(Err(Error::Timeout));
							}
							break;
						}
					}
					let leaving = publish.withdrawal.poll(waiter).is_ready();
					match std::mem::replace(&mut self.sending, Sending::Closed) {
						Sending::Ending(writer) => {
							self.sending = Sending::Closing(writer.closing()?);
							continue;
						}
						Sending::Open(writer) if leaving => {
							// The session is leaving: finishing the stream ends what the peer was sent.
							self.answer.withdraw();
							self.routed.silence();
							self.sending = Sending::Ending(writer);
							continue;
						}
						sending => self.sending = sending,
					}
					// A grant change applies before the next batch, so a claim it no longer
					// covers is ended rather than sent.
					self.answer.poll_permit(waiter)?;
					let writer = self.sending.writer().expect("still open");
					if let Poll::Ready(res) = self.answer.poll_limited(writer, waiter) {
						res?;
					}
				}
				Sending::Closing(closing) => {
					if let Poll::Ready(closed) = closing.poll(waiter) {
						closed?;
						self.sending = Sending::Closed;
					}
				}
				Sending::Closed => {}
			}

			// The session's key waits while a grant change's mounts send their initial sets,
			// which the peer's next ANNOUNCE_OK follows.
			let holding = self.answer.holding();
			let main = self.streams.len() - 1;
			let streams = self.streams.iter().enumerate().filter(|(i, _)| !holding || *i != main);
			let ready = streams
				.map(|(_, stream)| stream)
				.find_map(|stream| match stream.poll_wire(waiter) {
					Poll::Ready(msg) => Some(msg),
					Poll::Pending => None,
				});
			// Once finished, neither half has anything to say: both let go as the session began
			// to leave.
			let mut writer = self.sending.writer();
			if let Some(msg) = ready {
				if let Some(writer) = &mut writer {
					match msg {
						node::Msg::Ask(edit) => {
							for request in self.routed.ask(edit) {
								writer.buffer(&request)?;
							}
						}
						msg => self.answer.output(writer, msg)?,
					}
				}
				continue;
			}
			let mounts = match &mut writer {
				Some(writer) => self.answer.poll_mounts(writer, waiter),
				None => Poll::Pending,
			};
			match mounts {
				Poll::Ready(res) => res?,
				Poll::Pending => {
					// A grant change can buffer claims with nothing queued behind them, and the
					// wakeup that brought it is spent: flush before resting.
					if writer.is_some_and(|writer| !writer.is_flushed()) {
						continue;
					}
					// Everything the node queued is served, so what the peer synced shows.
					self.routed.release();
					break;
				}
			}
		}
		Poll::Pending
	}

	/// Read the peer's stream: its requests go to the half answering them, everything
	/// else to the half that asked. Returns whether it read anything.
	fn poll_receive(&mut self, subscriber: &Subscriber, waiter: &kio::Waiter) -> Result<bool, Error> {
		while let Poll::Ready(Ok(reader)) = subscriber.announce_streams.poll_pop(waiter) {
			// The peer opens one stream for the session.
			if self.reader.replace(*reader).is_some() {
				subscriber.origin.stats().route_closed(RouteClose::Malformed);
				return Err(protocol_violation(&subscriber.session, Error::ProtocolViolation));
			}
		}
		if self.reader.is_none() || self.finished || !matches!(self.reading, Reading::Open) {
			return Ok(false);
		}
		// Each message goes into the node, so a peer streaming them must not hold the
		// session's other tasks.
		let mut budget = kio::coop::Budget::new(32);
		let read = self.read(subscriber, &mut budget, waiter);
		// One pass of messages reaches the node's other sessions as one change.
		for stream in &self.streams {
			stream.flush();
		}
		read
	}

	/// Read what the peer's stream holds, until it runs dry or `budget` does.
	fn read(
		&mut self,
		subscriber: &Subscriber,
		budget: &mut kio::coop::Budget,
		waiter: &kio::Waiter,
	) -> Result<bool, Error> {
		let reader = self.reader.as_mut().expect("checked by the caller");
		let mut read = false;
		loop {
			// Out of budget: the yield wakes the machine, which sends before it reads on.
			if budget.poll_yield(waiter).is_pending() {
				return Ok(false);
			}
			// Whatever the peer sends that closes the session counts as a route-layer close.
			let stats = subscriber.origin.stats();
			match reader.poll_recv::<Msg>(waiter) {
				Poll::Ready(Recv::Message(Msg::Request { more, remove, add })) => {
					if let Err(err) = self.answer.request(more, remove, add) {
						stats.route_closed(self.answer.closed());
						return Err(err);
					}
				}
				// Nothing comes between the ANNOUNCE_REQUESTs of one edit.
				Poll::Ready(Recv::Message(_)) if self.answer.continuing() => {
					stats.route_closed(RouteClose::Malformed);
					return Err(protocol_violation(&subscriber.session, Error::ProtocolViolation));
				}
				Poll::Ready(Recv::Message(announce)) => {
					if let Err(err) = self.routed.receive(announce) {
						stats.route_closed(self.routed.closed());
						return Err(err);
					}
				}
				// What the peer sent ended, while what it asked for is still answered.
				Poll::Ready(Recv::Ended) => {
					self.finished = true;
					self.routed.finish();
					return Ok(true);
				}
				// The Announce Stream lives as long as the session. Its reset loses routes,
				// but a session close may reach the reader before the session reports it.
				Poll::Ready(Recv::Reset(err, ResetKind::Session)) => return Err(err),
				Poll::Ready(Recv::Reset(err, _)) if subscriber.session.poll_ending(waiter).is_ready() => {
					return Err(err);
				}
				Poll::Ready(Recv::Reset(err, _) | Recv::Truncated(err)) => {
					stats.route_closed(RouteClose::Malformed);
					return Err(protocol_violation(&subscriber.session, err));
				}
				Poll::Ready(Recv::Malformed(err)) => {
					stats.route_closed(RouteClose::Malformed);
					return Err(protocol_violation(&subscriber.session, err));
				}
				Poll::Pending => return Ok(read),
			}
			read = true;
		}
	}
}

#[cfg(test)]
impl Publish {
	/// A session with nothing of its own to answer the peer from.
	pub(in crate::lite) fn idle() -> Self {
		use crate::model::ProduceTest as _;
		Self {
			origin: Arc::new(
				crate::origin::Config::new(std::num::NonZeroU64::new(0x7e57).unwrap())
					.produce()
					.consume(),
			),
			auth: crate::auth::Link::new(false),
			withdrawal: Default::default(),
			start: Start::Now,
		}
	}
}

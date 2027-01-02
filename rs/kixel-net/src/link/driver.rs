use std::{
	collections::BTreeMap,
	sync::Arc,
	task::{Poll, ready},
};

use super::{
	Alive, Auth, CloseCode, Config, Control, Error, Lanes, Limits, Link, Peer, Reader, ResetCode, State, Work, Writer,
	auth,
	dispatch::{Dispatch, Gate, Incoming},
	heard::Usage,
	plane::{self, Plane, Rights},
	probe::{self, Probe},
	service::{self, Lane, Service},
	stream::{Ended, Recv},
	violation,
};
use crate::{
	NodeId,
	clock::{Deadline, Deadlines, Instant},
	goaway::{self, Goaway},
	route::NodeName,
	transport::{
		Address, Liveness,
		poll::{self, Session},
	},
	wire,
};

/// Whether the link itself runs streams of type `typ`.
pub(super) fn control(typ: u64) -> bool {
	(wire::stream::SETUP..=wire::stream::GOAWAY).contains(&typ)
}

/// How the link's own streams are scheduled: ahead of anything they make way for.
pub(super) fn first<G>() -> poll::SendOptions<'static, G> {
	poll::SendOptions {
		group: None,
		priority: i64::MAX,
	}
}

/// Read a SETUP.
pub(super) fn poll_setup<R: poll::RecvStream>(
	reader: &mut super::stream::Reader<R>,
	waiter: &kio::Waiter,
) -> Poll<Result<wire::Setup, Error>> {
	Poll::Ready(match ready!(reader.poll_message::<wire::Setup>(waiter)) {
		Recv::Message(setup) => Ok(setup),
		Recv::Ended(Ended::Failed(err)) => Err(err),
		Recv::Finished | Recv::Ended(Ended::Reset(_)) => Err(violation("a SETUP stream without a SETUP")),
		Recv::Malformed(err) => Err(violation(err.to_string())),
	})
}

/// Refuse a SETUP that says what its sender may not.
pub(super) fn check_setup(setup: &wire::Setup, from_client: bool, address: Address) -> Result<(), Error> {
	match setup.path {
		Some(_) if !from_client => Err(violation("a SETUP Path from a server")),
		Some(_) if address != Address::Setup => Err(violation("a SETUP Path over a transport with a request URI")),
		_ => Ok(()),
	}
}

/// Runs a [`Link`].
///
/// Poll it when woken, and at the instant it last returned. Completion is cached: every poll
/// after the link closed returns the same error. Dropping it closes the link.
#[must_use = "the link makes no progress unless its driver is polled"]
pub struct Driver<S: Session> {
	core: Box<Core<S>>,
	ended: Option<Error>,
}

impl<S: Session> std::fmt::Debug for Driver<S> {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Driver")
			.field("ended", &self.ended)
			.finish_non_exhaustive()
	}
}

impl<S: Session> Driver<S> {
	/// Process what is ready at `now`, and return when to poll next, however quiet it stays.
	///
	/// Fails once the link closed, saying why.
	///
	/// # Panics
	///
	/// When `now` is earlier than at the last poll.
	pub fn poll(&mut self, now: Instant, waiter: &kio::Waiter) -> Result<Option<Instant>, Error> {
		if let Some(err) = &self.ended {
			return Err(err.clone());
		}
		let core = &mut self.core;
		let polled = waiter.batch(|| {
			core.clock.advance(now);
			core.poll(waiter)?;
			Ok(core.clock.park(waiter).into_iter().chain(core.baseline.deferred).min())
		});
		polled.map_err(|err| self.end(err))
	}

	/// Run the link until it closes, on the runtime's clock, and return why it did.
	pub async fn run(mut self) -> Error {
		let mut sleep: Option<(Instant, kio::clock::Sleep)> = None;
		kio::wait(move |waiter| {
			loop {
				let at = match self.poll(kio::clock::now(), waiter) {
					Ok(at) => at,
					Err(err) => return Poll::Ready(err),
				};
				let Some(at) = at else { return Poll::Pending };
				if sleep.as_ref().is_none_or(|(armed, _)| *armed != at) {
					sleep = Some((at, kio::clock::sleep_until(at)));
				}
				let Some((_, timer)) = &mut sleep else {
					return Poll::Pending;
				};
				ready!(waiter.poll_future(std::pin::Pin::new(timer)));
				sleep = None;
			}
		})
		.await
	}

	/// The link is over: everything waiting on it hears why.
	fn end(&mut self, err: Error) -> Error {
		let core = &mut self.core;
		// A stream fails with its session, which knows better why.
		let closed = core.session.poll_closed(&kio::Waiter::noop());
		let err = match (err, closed) {
			(Error::Transport(_), Poll::Ready(why)) => Error::transport(&why),
			(err, _) => err,
		};
		// Before the connection closes, whose own word for it says less. A service may have heard the
		// peer close it first, which stands.
		let err = core.state.lock().closed.get_or_insert(err).clone();
		core.session.close(err.code().0, &core.reason(&err));
		core.requests.close();
		core.planes.clear();
		core.usage.clear();
		core.lanes.values().for_each(|lane| lane.end());
		self.ended = Some(err.clone());
		err
	}
}

impl<S: Session> Drop for Driver<S> {
	fn drop(&mut self) {
		if self.ended.is_none() {
			self.end(Error::Cancelled);
		}
	}
}

/// Reads what a Route Stream opens with.
struct Heading<S: Session>(Option<Reader<S>>);

impl<S: Session> kio::Task for Heading<S> {
	type Output = Option<(Reader<S>, Result<Option<wire::Header>, Error>)>;

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Self::Output> {
		let Some(reader) = &mut self.0 else {
			return Poll::Ready(None);
		};
		let header = ready!(plane::poll_header::<S>(reader, waiter));
		Poll::Ready(self.0.take().map(|reader| (reader, header)))
	}
}

/// A stream this end sends one message on.
enum Notice<S: Session> {
	/// Waiting for the transport to open it.
	Opening(Vec<u8>),
	Open(Writer<S>),
	Done,
}

impl<S: Session> Notice<S> {
	fn new(typ: u64, msg: &impl wire::Message) -> Result<Self, Error> {
		let mut out = wire::Encoder::default();
		out.varint(typ);
		out.bytes(&msg.to_vec().map_err(|_| Error::Invalid("a message past 65535 bytes"))?);
		Ok(Self::Opening(out.into_inner()))
	}

	fn poll(&mut self, session: &S, waiter: &kio::Waiter) -> Result<(), Error> {
		if let Self::Opening(bytes) = self {
			let Poll::Ready(stream) = session.poll_open_uni(waiter, first()) else {
				return Ok(());
			};
			let mut writer = Writer::<S>::new(stream.map_err(|err| Error::transport(&err))?);
			writer.buffer(bytes);
			*self = Self::Open(writer);
		}
		if let Self::Open(writer) = self
			&& let Poll::Ready(flushed) = writer.poll_flush(waiter)
		{
			match flushed {
				Ok(()) => writer.finish(),
				Err(Ended::Reset(_)) => return Err(violation("a control stream was stopped")),
				Err(Ended::Failed(err)) => return Err(err),
			}
			*self = Self::Done;
		}
		Ok(())
	}
}

/// The peer's SETUP.
enum Hearing<S: Session> {
	/// Waiting for it, until the deadline.
	Waiting(Deadline, Option<Reader<S>>),
	Heard,
}

struct Core<S: Session> {
	session: Arc<S>,
	client: bool,
	node: Option<NodeId>,
	limits: Limits,
	clock: Deadlines,
	state: kio::Shared<State>,
	requests: kio::Queue<Auth>,
	lanes: Lanes<S>,
	setup: Notice<S>,
	hearing: Hearing<S>,
	peer: Option<Peer>,
	/// The [`State::revision`] `rights` was read at.
	revision: Option<u64>,
	rights: Rights,
	auth: auth::Streams<S>,
	dispatch: Dispatch<S>,
	goaway: goaway::Protocol,
	/// Enforces this end's own GOAWAY.
	leave: goaway::Deadline,
	leaving: Option<Notice<S>>,
	/// The stream of the peer's.
	left: Option<Reader<S>>,
	liveness: Liveness,
	baseline: plane::Baseline,
	latest: Option<u64>,
	samples: Option<kio::Watch<Option<Option<u64>>>>,
	probe: Probe<S>,
	headings: kio::Tasks<Heading<S>>,
	planes: BTreeMap<Service, Plane<S>>,
	usage: Usage,
	budget: kio::coop::Budget,
}

/// Run one end of a link, a server's once it has the client's `setup`. Closes `session` if it
/// cannot.
pub(super) fn start<S: Session>(
	session: Arc<S>,
	config: Config,
	setup: Option<wire::Setup>,
	dispatch: Dispatch<S>,
	now: Instant,
) -> Result<(Link<S>, Driver<S>), Error> {
	let started = build(session.clone(), config, setup, dispatch, now);
	if let Err(err) = &started {
		session.close(err.code().0, &err.to_string());
	}
	started
}

fn build<S: Session>(
	session: Arc<S>,
	config: Config,
	setup: Option<wire::Setup>,
	dispatch: Dispatch<S>,
	now: Instant,
) -> Result<(Link<S>, Driver<S>), Error> {
	let client = setup.is_none();
	let clock = Deadlines::new(now);
	let tag = crate::route::session_tag();
	let mut notice = Notice::<S>::new(wire::stream::SETUP, &config.setup(&*session))?;
	// Before the caller opens any stream, so the peer never has to look past those for it.
	notice.poll(&*session, &kio::Waiter::noop())?;
	let state = kio::Shared::new(State {
		revision: 0,
		peer: None,
		auth: auth::State::new(config.grant),
		probe: probe::State::default(),
		closing: None,
		closed: None,
	});
	let (handle, goaway) = goaway::Handle::new(!client);
	let lanes: Lanes<S> = (config.services.into_iter())
		.map(|(service, attach)| (service, Arc::new(Lane::new(service, attach))))
		.collect();
	let node = config.node.map(NodeName::new);
	let planes = (lanes.iter())
		.map(|(service, lane)| (*service, Plane::new(lane.clone(), tag, node, config.priority)))
		.collect();
	let usage = Usage::new((lanes.values()).filter_map(|lane| lane.attach.stats.clone()).collect());
	let requests = kio::Queue::bounded(config.limits.credentials.max(1));
	// Subscribe before taking the initial snapshot so an intervening ACK cannot be missed.
	let samples = session.wire().map(|wire| wire.watch_min_rtt());
	let latest = plane::baseline(&*session);
	let mut core = Core {
		baseline: plane::Baseline::new(latest, clock.now()),
		latest,
		samples,
		session: session.clone(),
		client,
		node: config.node,
		limits: config.limits,
		state: state.clone(),
		requests: requests.clone(),
		lanes: lanes.clone(),
		setup: notice,
		hearing: Hearing::Waiting(Deadline::after(&clock, config.limits.patience), None),
		peer: None,
		revision: None,
		rights: Rights::default(),
		auth: auth::Streams::new(&clock),
		dispatch,
		goaway,
		leave: handle.deadline(&clock),
		leaving: None,
		left: None,
		liveness: Liveness::default(),
		probe: Probe::new(),
		headings: kio::Tasks::new(),
		planes,
		usage,
		budget: kio::coop::Budget::new(64),
		clock,
	};
	if let Some(setup) = setup {
		core.hear(&setup)?;
	}
	let alive = Alive {
		session,
		tag,
		dialed: client,
		node: config.node,
		control: Control {
			state,
			goaway: Arc::new(handle),
			requests,
		},
		lanes,
		work: Work::default(),
	};
	let driver = Driver {
		core: Box::new(core),
		ended: None,
	};
	Ok((Link::new(alive), driver))
}

impl<S: Session> Core<S> {
	/// What the peer is told of `err`.
	fn reason(&self, err: &Error) -> String {
		match err {
			Error::Closed { reason, .. } => reason.clone(),
			Error::Cancelled => String::new(),
			err => err.to_string(),
		}
	}

	/// The peer's SETUP arrived.
	fn hear(&mut self, setup: &wire::Setup) -> Result<(), Error> {
		if setup.node.is_some() && setup.node == self.node {
			return Err(violation("the peer is this very node"));
		}
		let peer = Peer::new(setup);
		self.state.lock().peer = Some(peer.clone());
		self.peer = Some(peer);
		self.hearing = Hearing::Heard;
		Ok(())
	}

	fn poll(&mut self, waiter: &kio::Waiter) -> Result<(), Error> {
		if let Poll::Ready(err) = self.session.poll_closed(waiter) {
			return Err(Error::transport(&err));
		}
		if let Poll::Ready(Some(_)) = self.leave.poll(waiter) {
			return Err(Error::Closed {
				code: CloseCode::GOAWAY_TIMEOUT,
				reason: "the peer outstayed a GOAWAY".to_owned(),
			});
		}
		self.setup.poll(&self.session, waiter)?;
		let now = self.clock.now();
		if let Some(samples) = &mut self.samples {
			let _ = samples.poll(waiter, |sample| {
				if let Some(next) = **sample {
					self.latest = next;
				}
				Poll::<()>::Pending
			});
		} else if self.baseline.due().is_none_or(|due| now >= due) {
			// Snapshot-only transports have no connection counters to signal a change.
			self.latest = plane::baseline(&*self.session);
		}
		self.baseline.changed(self.latest, now);
		loop {
			if self.budget.poll_yield(waiter).is_pending() {
				return Ok(());
			}
			self.poll_setup(waiter)?;
			self.poll_state()?;
			// Before whatever takes in the streams it sorts.
			self.poll_dispatch(waiter)?;
			// What the Auth Streams are sure to have seen.
			let seen = self.revision;
			(self.auth).poll(
				&self.session,
				&self.state,
				&self.requests,
				self.limits.credentials,
				&self.clock,
				waiter,
			)?;
			// Again, so no plane acts on a grant that just lapsed.
			self.poll_state()?;
			self.poll_datagrams(waiter)?;
			self.poll_goaway(waiter)?;
			(self.probe).poll(&self.session, self.peer.as_ref(), &self.state, &self.clock, waiter)?;
			self.poll_planes(waiter)?;
			// Whatever changed what this acts on meanwhile, on this thread or another, has it
			// look again, even if the rights above already count it.
			let changed = self.state.poll(waiter, |state| match Some(state.revision) == seen {
				true => Poll::Pending,
				false => Poll::Ready(()),
			});
			if changed.is_pending() {
				return Ok(());
			}
		}
	}

	/// Take in what the link's handles and its Auth Streams changed.
	fn poll_state(&mut self) -> Result<(), Error> {
		let state = self.state.read();
		if self.revision == Some(state.revision) {
			return Ok(());
		}
		if let Some((code, reason)) = &state.closing {
			return Err(Error::Closed {
				code: *code,
				reason: reason.clone(),
			});
		}
		self.revision = Some(state.revision);
		self.rights = Rights {
			issued: state.auth.issued(),
			decided: state.auth.decided(),
			granted: state.auth.granted(),
			answered: state.auth.answered(),
		};
		Ok(())
	}

	fn poll_setup(&mut self, waiter: &kio::Waiter) -> Result<(), Error> {
		if let Hearing::Waiting(_, reader @ None) = &mut self.hearing {
			let known =
				|typ: u64| control(typ) || Service::of(typ).is_some_and(|service| self.lanes.contains_key(&service));
			if let Poll::Ready(stream) = self.dispatch.poll(&self.session, Gate::Setup, known, waiter) {
				match stream?.1 {
					Incoming::Uni(recv) => *reader = Some(Reader::<S>::new(recv)),
					Incoming::Bi(_) => return Err(violation("a SETUP on a bidirectional stream")),
				}
			}
		}
		let Hearing::Waiting(deadline, reader) = &mut self.hearing else {
			return Ok(());
		};
		if let Some(reader) = reader
			&& let Poll::Ready(setup) = poll_setup(reader, waiter)
		{
			let setup = setup?;
			check_setup(&setup, !self.client, self.session.address())?;
			return self.hear(&setup);
		}
		match deadline.poll(waiter) {
			Poll::Ready(()) => Err(Error::Timeout("no SETUP")),
			Poll::Pending => Ok(()),
		}
	}

	/// Route each stream the peer opened to what runs it.
	fn poll_dispatch(&mut self, waiter: &kio::Waiter) -> Result<(), Error> {
		if self.peer.is_none() {
			return Ok(());
		}
		let gate = match self.rights.decided {
			true => Gate::Open,
			false => Gate::Control,
		};
		loop {
			let known =
				|typ: u64| control(typ) || Service::of(typ).is_some_and(|service| self.lanes.contains_key(&service));
			let Poll::Ready(stream) = self.dispatch.poll(&self.session, gate, known, waiter) else {
				break;
			};
			match stream? {
				(wire::stream::SETUP, _) => return Err(violation("a second SETUP stream")),
				(wire::stream::AUTH, Incoming::Bi(stream)) => self.auth.accept(stream),
				(wire::stream::PROBE, Incoming::Bi(stream)) => self.probe.accept(stream, &self.clock),
				(wire::stream::ROUTE, Incoming::Uni(recv)) => self.headings.push(Heading(Some(Reader::<S>::new(recv)))),
				(wire::stream::GOAWAY, Incoming::Uni(recv)) => {
					if self.goaway.going_away().is_set() {
						return Err(violation("a second GOAWAY stream"));
					}
					if self.left.replace(Reader::<S>::new(recv)).is_some() {
						return Err(violation("a second GOAWAY"));
					}
				}
				(typ, stream) => {
					let Some(service) = Service::of(typ) else {
						return Err(violation("a control stream of the wrong direction"));
					};
					let Some(lane) = self.lanes.get(&service) else {
						// A server holds it before it knows what it runs.
						service::refuse::<S>(stream);
						continue;
					};
					// The lane takes no more once the peer said it does not run the service.
					match stream {
						Incoming::Uni(recv) => {
							if let Err(err) = lane.uni.try_push((typ, recv)) {
								service::refuse::<S>(Incoming::Uni(err.into_inner().1));
							}
						}
						Incoming::Bi(stream) => {
							if let Err(err) = lane.bi.try_push((typ, stream)) {
								service::refuse::<S>(Incoming::Bi(err.into_inner().1));
							}
						}
					}
				}
			}
		}
		let mut failed = Ok(());
		let planes = &mut self.planes;
		let _ = self.headings.poll_each(waiter, |_, heading| {
			let Some((mut reader, header)) = heading else { return };
			// The first failure ends the link, so nothing after it counts.
			if failed.is_err() {
				return;
			}
			failed = header.and_then(|header| {
				match header.and_then(|header| Some((planes.get_mut(&header.service)?, header.routing))) {
					Some((plane, routing)) => plane.accept(reader, routing),
					None => {
						reader.stop(ResetCode::NOT_SUPPORTED);
						Ok(())
					}
				}
			});
		});
		failed
	}

	fn poll_datagrams(&mut self, waiter: &kio::Waiter) -> Result<(), Error> {
		// The transport holds those that came first, or drops them.
		if self.peer.is_none() || !self.rights.decided {
			return Ok(());
		}
		service::datagrams(&*self.session, &self.lanes, waiter).map_err(|err| Error::transport(&err))
	}

	fn poll_goaway(&mut self, waiter: &kio::Waiter) -> Result<(), Error> {
		if self.leaving.is_none()
			&& let Poll::Ready(Some(goaway)) = self.goaway.poll_triggered(waiter)
		{
			let goaway = wire::Goaway {
				uri: goaway.uri().to_owned(),
				timeout: goaway.timeout(),
			};
			self.leaving = Some(Notice::new(wire::stream::GOAWAY, &goaway)?);
		}
		if let Some(leaving) = &mut self.leaving {
			leaving.poll(&self.session, waiter)?;
		}
		if let Some(reader) = &mut self.left {
			if !self.goaway.going_away().is_set()
				&& let Poll::Ready(recv) = reader.poll_message::<wire::Goaway>(waiter)
			{
				let goaway = match recv {
					Recv::Message(goaway) => goaway,
					Recv::Ended(Ended::Failed(err)) => return Err(err),
					Recv::Finished | Recv::Ended(Ended::Reset(_)) => {
						return Err(violation("a GOAWAY stream without a GOAWAY"));
					}
					Recv::Malformed(err) => return Err(violation(err.to_string())),
				};
				if !self.client && !goaway.uri.is_empty() {
					return Err(violation("a client's GOAWAY names a URI"));
				}
				(self.goaway).record(Goaway::redirect(goaway.uri).with_timeout(goaway.timeout))?;
			}

			if self.goaway.going_away().is_set() {
				match reader.poll_fin(waiter) {
					Poll::Pending => {}
					Poll::Ready(Ok(true)) => self.left = None,
					Poll::Ready(Ok(false)) => return Err(violation("trailing bytes after GOAWAY")),
					Poll::Ready(Err(Ended::Failed(err))) => return Err(err),
					Poll::Ready(Err(Ended::Reset(_))) => {
						return Err(violation("GOAWAY stream ended without FIN"));
					}
				}
			}
		}
		while let Poll::Ready(liveness) = self.session.poll_liveness(waiter, self.liveness) {
			self.liveness = liveness;
		}
		Ok(())
	}

	fn poll_planes(&mut self, waiter: &kio::Waiter) -> Result<(), Error> {
		let link = plane::Context {
			session: &*self.session,
			clock: &self.clock,
			limits: &self.limits,
			peer: self.peer.as_ref(),
			rights: &self.rights,
			going_away: self.goaway.going_away(),
			stale: self.liveness == Liveness::Stale,
			min_rtt: self.baseline.sent,
		};
		for plane in self.planes.values_mut() {
			plane.poll(&link, &mut self.usage, waiter)?;
		}
		Ok(())
	}
}

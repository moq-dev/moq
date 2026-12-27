//! Runs the tunnels of one link.

use std::{
	collections::HashMap,
	num::NonZeroU64,
	sync::Arc,
	task::{Poll, ready},
	time::Duration,
};

use bytes::{Buf, Bytes};

use super::{
	Metadata, RecvStream, RefuseCode, SendStream,
	flow::{Flow, Pool, Window, code},
	switch::{self, Awaited, Call, Dial, Exit, Judge, Retry, Switch, Verdict},
};
use crate::{
	Path,
	auth::Grant,
	clock::{Deadline, Deadlines, Instant},
	link::{Ended, Reader, Recv, ResetCode, Service, Weak},
	transport::{
		Metrics as _,
		poll::{self, RecvStream as _, SendOptions, SendStream as _, Session},
	},
	wire::{self, Message as _},
};

/// What a relay says of whoever dials a path, or pushes to it, from what it granted them. `None`
/// refuses that, as when what covered the path was withdrawn a moment ago.
pub type Lookup = Arc<dyn Fn(&Path) -> Option<Metadata> + Send + Sync>;

/// What the two ends of a link are to each other, which decides who says who dials, or who pushes a
/// track.
#[derive(Clone)]
#[non_exhaustive]
pub enum Role {
	/// This end is a client, and the peer the relay it uses.
	///
	/// Its dials say nothing of who dials, and the peer's word is taken for tunnels that arrive.
	/// Only what this end dials or accepts itself goes through the link: it passes on nobody
	/// else's tunnels.
	Client,
	/// This end is the relay, and the peer a client of it.
	///
	/// Every tunnel the peer dials carries what the function returns for the path, in the peer's
	/// own paths. One that says who dials is refused, since a client has no say in that.
	Relay(Lookup),
	/// Both are relays, and each takes the other's word for who dials, whoever that is.
	Mesh,
}

impl Role {
	/// Who sends what the peer opened at `path`, in the peer's own paths, where it `said` so much of
	/// that itself. `None` refuses it as unauthorized: the peer may not say, or nothing covers the
	/// path any more.
	pub fn vouch(&self, path: &Path, said: Option<Metadata>) -> Option<Metadata> {
		match (self, said) {
			(Self::Relay(_), Some(_)) => None,
			(Self::Relay(lookup), None) => lookup(path),
			(Self::Client | Self::Mesh, said) => Some(said.unwrap_or_default()),
		}
	}

	/// What the peer is told of a sender that `metadata` names. `None` says nothing at all, as a
	/// client must.
	pub fn say(&self, metadata: &Metadata) -> Option<Metadata> {
		match self {
			Self::Client => None,
			Self::Relay(_) | Self::Mesh => Some(metadata.clone()),
		}
	}

	/// What the peer dials, once its grant is known to cover the path: the next hop's to route,
	/// below `root`.
	pub(crate) fn admit(&self, root: &Path, header: wire::Dial) -> Result<Dial, RefuseCode> {
		let said = header.metadata.map_err(|_| RefuseCode::INVALID_METADATA)?;
		let metadata = self.vouch(&header.path, said).ok_or(RefuseCode::UNAUTHORIZED)?;
		Ok(Dial {
			path: root.join(&header.path).map_err(|_| RefuseCode::UNROUTABLE)?,
			identity: header.identity,
			node: header.node,
			protocol: header.protocol,
			metadata,
		})
	}

	/// What the peer is sent for `dial`, whose path is `path` in the peer's own paths. `None` when
	/// the link may not carry it: a client passes on nobody else's.
	pub(crate) fn header(&self, path: Path, dial: &Dial, own: bool) -> Option<wire::Dial> {
		let client = matches!(self, Self::Client);
		(own || !client).then(|| wire::Dial {
			path,
			identity: dial.identity.clone(),
			node: dial.node,
			protocol: dial.protocol.clone(),
			metadata: Ok(self.say(&dial.metadata)),
		})
	}
}

impl std::fmt::Debug for Role {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str(match self {
			Self::Client => "Client",
			Self::Relay(_) => "Relay",
			Self::Mesh => "Mesh",
		})
	}
}

/// Bounds on what one link's tunnels make this end hold.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Limits {
	/// Tunnels the peer may have open at once, and as many toward it. One past either is refused
	/// for want of [room](RefuseCode::NO_CAPACITY).
	pub tunnels: usize,
	/// Bytes held for one tunnel each way while the next hop takes no more. Past it, flow control
	/// holds the sender back.
	pub buffer: usize,
	/// How long tunnels may go on delivering what already arrived once the peer closes the link
	/// cleanly. Zero cuts them at once, as any other close does. No grant expires meanwhile, but
	/// one taken back still cuts what it covered.
	pub drain_timeout: Duration,
}

impl Default for Limits {
	fn default() -> Self {
		Self {
			tunnels: 256,
			buffer: 64 * 1024,
			drain_timeout: Duration::from_secs(10),
		}
	}
}

impl Limits {
	/// The window each tunnel gets, of the `connection` bytes the peer may send in all.
	///
	/// A transport that lets a stream send more before anything reads it
	/// (`kuic::Limits::initial_bidi_window`) lets tunnels nobody reads stall the whole link.
	pub fn initial_window(&self, connection: NonZeroU64) -> NonZeroU64 {
		let tunnels = NonZeroU64::new(self.tunnels as u64).unwrap_or(NonZeroU64::MIN);
		NonZeroU64::new(connection.get() / 4 / tunnels).unwrap_or(NonZeroU64::MIN)
	}
}

/// How a link runs tunnels.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Config {
	/// What the two ends are to each other.
	pub role: Role,
	/// Bounds on what its tunnels hold.
	pub limits: Limits,
}

impl Config {
	/// Run tunnels as `role` says, within the default limits.
	pub fn new(role: Role) -> Self {
		Self {
			role,
			limits: Limits::default(),
		}
	}

	/// Hold no more than `limits`.
	pub fn with_limits(mut self, limits: Limits) -> Self {
		self.limits = limits;
		self
	}
}

/// What a link's tunnels share.
struct Shared<S: Session> {
	link: Weak<S>,
	switch: Switch,
	exit: Exit,
	config: Config,
	clock: Deadlines,
	pool: Arc<Pool>,
	/// What every tunnel is sent in, so that together they take one neutral group's share beside
	/// the link's other services, and all of what those leave. A stream outside every group would
	/// go ahead of them.
	group: Option<<S::SendStream as poll::SendStream>::Group>,
}

impl<S: Session> Shared<S> {
	/// Bound what the peer may send on `recv` unread.
	fn window(&self, recv: &mut S::RecvStream) -> Option<Window> {
		let receive = self.link.session().receive_window()?;
		let window = Window::new(&receive, &self.pool, &self.config.limits, self.clock.now())?;
		// One the transport cannot shape keeps the credit it has.
		recv.set_window(window.size())?;
		Some(window)
	}
}

/// How far a [`Driver`] came.
enum Phase {
	Running,
	/// The peer closed the link cleanly. What its tunnels sent goes on until the deadline.
	Draining(Deadline),
	Over,
}

/// Runs a link's tunnels, beside the link's own [`Driver`](crate::link::Driver).
///
/// Poll it when woken: the switch's [`Timers`](super::Timers) fire its deadline. Dropping it resets
/// every tunnel over the link.
#[must_use = "no tunnel makes progress unless its driver is polled"]
pub struct Driver<S: Session> {
	shared: Arc<Shared<S>>,
	/// What the peer may do, once that is decided.
	issued: Option<Grant>,
	legs: kio::Tasks<Leg<S>>,
	keys: HashMap<u64, kio::TaskKey>,
	/// What ended here and the peer may not have yet: no tunnel, but closing the link cuts it.
	tails: kio::Tasks<Tail<S>>,
	next: u64,
	held: Held,
	/// What of [`Exit::work`] is its own: the rest is still on the way here, or another service's.
	open: usize,
	phase: Phase,
	budget: kio::coop::Budget,
}

impl<S: Session> std::fmt::Debug for Driver<S> {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Driver")
			.field("tunnels", &self.legs.len())
			.finish_non_exhaustive()
	}
}

pub(super) fn start<S: Session>(switch: Switch, link: Weak<S>, exit: Exit, config: Config, now: Instant) -> Driver<S> {
	let shared = Shared {
		group: link.session().send_group(0),
		link,
		switch,
		exit,
		config,
		clock: Deadlines::new(now),
		pool: Arc::default(),
	};
	Driver {
		shared: Arc::new(shared),
		issued: None,
		legs: kio::Tasks::new(),
		keys: HashMap::new(),
		tails: kio::Tasks::new(),
		next: 0,
		held: Held::default(),
		open: 0,
		phase: Phase::Running,
		budget: kio::coop::Budget::new(64),
	}
}

impl<S: Session> Driver<S> {
	/// Process what is ready at `now`. Ready once the link runs no more tunnels, whether it
	/// closed or its peer does not run them. After a clean close by the peer, that is once they
	/// delivered what arrived, or [`Limits::drain_timeout`] passed.
	pub fn poll(&mut self, now: Instant, waiter: &kio::Waiter) -> Poll<()> {
		if matches!(self.phase, Phase::Over) {
			return Poll::Ready(());
		}
		self.shared.clock.advance(now);
		let res = waiter.batch(|| self.poll_tunnels(waiter));
		self.count(self.legs.len() + self.tails.len());
		res
	}

	/// Tell the link of the tunnels it has now.
	fn count(&mut self, open: usize) {
		let was = std::mem::replace(&mut self.open, open);
		if open != was {
			let mut total = self.shared.exit.work.0.lock();
			*total = *total + open - was;
		}
	}

	/// Run them until none is left on a closed link, on the runtime's clock.
	#[cfg(feature = "async")]
	pub async fn run(self) {
		// A session's streams need not be `Unpin`.
		let mut driver = Box::new(self);
		kio::wait(move |waiter| driver.poll(kio::clock::now(), waiter)).await
	}

	fn poll_tunnels(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		loop {
			ready!(self.budget.poll_yield(waiter));
			let mut quiet = true;
			if let Poll::Ready(issued) = self.shared.link.poll_issued(waiter, self.issued.as_ref()) {
				self.permit(issued);
				quiet = false;
			}
			if matches!(self.phase, Phase::Running) {
				self.shared.link.serve(waiter);
				match self.shared.link.poll_accept_bi(waiter) {
					Poll::Ready(Some((send, recv))) => {
						self.take(send, recv);
						quiet = false;
					}
					Poll::Ready(None) => {
						let timeout = self.shared.config.limits.drain_timeout;
						if timeout.is_zero() || !self.shared.link.left() {
							self.end();
							return Poll::Ready(());
						}
						self.drain(timeout);
					}
					Poll::Pending => {}
				}
				// What the peer may accept has to be known first.
				if self.issued.is_some()
					&& let Poll::Ready(Ok(call)) = self.shared.exit.calls.poll_pop(waiter)
				{
					self.place(call);
					quiet = false;
				}
			}
			let mut broken = None;
			let (keys, held, tails) = (&mut self.keys, &mut self.held, &mut self.tails);
			let _ = self.legs.poll_each(waiter, |leg, over| {
				keys.remove(&leg.id);
				held.leave(leg.from);
				match over {
					Ok(Some(send)) => {
						tails.insert(Tail(send));
					}
					Ok(None) => {}
					Err(reason) => broken = Some(reason),
				}
			});
			let _ = self.tails.poll_each(waiter, |_, ()| {});
			if let Some(reason) = broken {
				self.shared.link.violation(&reason);
			}
			if let Phase::Draining(until) = &mut self.phase
				&& (self.legs.is_empty() || until.poll(waiter).is_ready())
			{
				self.end();
				return Poll::Ready(());
			}
			if quiet {
				return Poll::Pending;
			}
		}
	}

	/// The peer may do otherwise: tunnels no credential of its covers any more are cut.
	fn permit(&mut self, issued: Grant) {
		self.cut_if(ResetCode::UNAUTHORIZED, |leg| !leg.allowed(&issued));
		self.issued = Some(issued);
	}

	/// Cut every tunnel `which` picks.
	fn cut_if(&mut self, code: ResetCode, which: impl Fn(&Leg<S>) -> bool) {
		let ids: Vec<u64> = (self.legs.iter()).filter(|leg| which(leg)).map(|leg| leg.id).collect();
		for id in ids {
			let Some(mut leg) = self.keys.remove(&id).and_then(|key| self.legs.remove(key)) else {
				continue;
			};
			self.held.leave(leg.from);
			leg.cut(code);
		}
	}

	/// The peer opened a stream.
	fn take(&mut self, mut send: S::SendStream, mut recv: S::RecvStream) {
		if let Some(group) = &self.shared.group {
			send.set_group(group);
		}
		let full = self.held.inbound >= self.shared.config.limits.tunnels;
		let window = self.shared.window(&mut recv);
		let stage = match full {
			true => Stage::refuse(send, recv, RefuseCode::NO_CAPACITY),
			false => Stage::Reading(send, Reader::<S>::new(recv)),
		};
		self.push((!full).then_some(Opener::Peer), window, stage);
	}

	/// A tunnel leaves over the link.
	fn place(&mut self, call: Call) {
		self.open += 1;
		if self.held.outbound >= self.shared.config.limits.tunnels {
			call.overflow(self.shared.link.tag());
			return;
		}
		self.push(Some(Opener::Here), None, Stage::Opening(call));
	}

	fn push(&mut self, from: Option<Opener>, window: Option<Window>, stage: Stage<S>) {
		let id = self.next;
		self.next += 1;
		self.held.enter(from);
		let leg = Leg {
			id,
			from,
			shared: self.shared.clone(),
			covered: None,
			window,
			trace: None,
			stage,
		};
		self.keys.insert(id, self.legs.insert(leg));
	}

	/// The peer closed the link cleanly. It has nothing more to send or to take, so only a tunnel
	/// that was answered goes on: the answer may be among what arrived.
	fn drain(&mut self, timeout: Duration) {
		let until = self.shared.clock.now().checked_add(timeout);
		self.phase = Phase::Draining(self.shared.switch.deadline(until));
		self.detach();
		self.cut_if(ResetCode::SESSION_CLOSED, |leg| {
			!matches!(leg.stage, Stage::Dialing { .. } | Stage::Open { .. })
		});
	}

	/// The link is over, and every tunnel over it.
	fn end(&mut self) {
		if matches!(std::mem::replace(&mut self.phase, Phase::Over), Phase::Over) {
			return;
		}
		self.detach();
		self.cut_if(ResetCode::SESSION_CLOSED, |_| true);
		self.count(0);
	}

	/// Nothing more goes over the link.
	fn detach(&mut self) {
		self.shared.switch.detach(self.shared.link.tag());
		let calls = &self.shared.exit.calls;
		calls.close();
		while let Ok(Some(_)) = calls.try_pop() {
			self.open += 1;
		}
		self.tails = kio::Tasks::new();
	}
}

impl<S: Session> Drop for Driver<S> {
	fn drop(&mut self) {
		self.end();
	}
}

/// What of the peer's grant a tunnel needs.
enum Covered {
	/// The peer dialed the path.
	Dial(Path),
	/// The peer accepts at the path.
	Accept(Path),
}

/// Which end of the link opened a tunnel's stream.
#[derive(Clone, Copy)]
enum Opener {
	Peer,
	Here,
}

/// The tunnels that count against [`Limits::tunnels`].
#[derive(Default)]
struct Held {
	inbound: usize,
	outbound: usize,
}

impl Held {
	fn enter(&mut self, from: Option<Opener>) {
		match from {
			Some(Opener::Peer) => self.inbound += 1,
			Some(Opener::Here) => self.outbound += 1,
			None => {}
		}
	}

	fn leave(&mut self, from: Option<Opener>) {
		match from {
			Some(Opener::Peer) => self.inbound -= 1,
			Some(Opener::Here) => self.outbound -= 1,
			None => {}
		}
	}
}

/// One tunnel over the link, with the other side of it a pipe away.
struct Leg<S: Session> {
	id: u64,
	/// Whose tunnels it counts among. `None` for one refused for want of room.
	from: Option<Opener>,
	shared: Arc<Shared<S>>,
	covered: Option<Covered>,
	/// The window of the stream the peer sends on.
	window: Option<Window>,
	trace: Option<Trace>,
	stage: Stage<S>,
}

/// What this relay logs of a tunnel, once however many links it crosses here.
pub(crate) struct Trace {
	dial: Dial,
	opened: bool,
}

impl Trace {
	pub fn new(dial: &Dial) -> Self {
		Self {
			dial: dial.clone(),
			opened: false,
		}
	}

	pub fn open(&mut self) {
		self.opened = true;
		let Dial {
			path,
			protocol,
			metadata,
			..
		} = &self.dial;
		tracing::debug!(?path, protocol, ?metadata, "tunnel opened");
	}
}

impl Drop for Trace {
	fn drop(&mut self) {
		if self.opened {
			let Dial { path, metadata, .. } = &self.dial;
			tracing::debug!(?path, ?metadata, "tunnel ended");
		}
	}
}

/// What the peer sends, on its way to the pipe, and what the pipe holds for it.
type Inward<S> = Flow<<S as Session>::RecvStream, SendStream>;
type Outward<S> = Flow<RecvStream, <S as Session>::SendStream>;

enum Stage<S: Session> {
	/// The peer dials: its DIAL is on the way.
	Reading(S::SendStream, Reader<S>),
	/// Where it goes is not known yet.
	Routing(Dial, S::SendStream, S::RecvStream),
	/// It went on. The dialer's bytes follow while the answer is awaited.
	Asked {
		inward: Inward<S>,
		awaited: Awaited,
		send: S::SendStream,
		recv: RecvStream,
	},
	/// It is refused, once the peer is told.
	Refusing(S::SendStream, Bytes),
	/// This end dials: the transport has yet to open a stream.
	Opening(Call),
	/// The dial and the dialer's bytes are on their way, and the answer is awaited.
	Dialing {
		outward: Outward<S>,
		reader: Reader<S>,
		judge: Judge,
		send: SendStream,
		/// Behind the streams, as in [`Call::retry`].
		retry: Option<Box<Retry>>,
	},
	Open {
		inward: Inward<S>,
		outward: Outward<S>,
	},
	Over,
}

fn message(verdict: wire::Verdict) -> Bytes {
	// An answer always fits a message.
	verdict.to_vec().unwrap_or_default().into()
}

impl<S: Session> Stage<S> {
	fn refuse(send: S::SendStream, mut recv: S::RecvStream, code: RefuseCode) -> Self {
		recv.stop(ResetCode::CANCELLED.0);
		Self::Refusing(send, message(wire::Verdict::Refuse(code)))
	}

	/// Whether whoever awaits the answer no longer does, and the code it left with.
	fn poll_hangup(&mut self, waiter: &kio::Waiter) -> Option<ResetCode> {
		let stopped = match self {
			Self::Asked { send, .. } => send.poll_closed(waiter).map(|end| end.err().map(|err| code(&err))),
			Self::Opening(Call { send, .. }) | Self::Dialing { send, .. } => {
				send.poll_closed(waiter).map(|end| end.err().map(|err| code(&err)))
			}
			_ => return None,
		};
		match stopped {
			Poll::Ready(stopped) => Some(stopped.unwrap_or(ResetCode::CANCELLED)),
			Poll::Pending => None,
		}
	}

	fn cut(&mut self, code: ResetCode) {
		match std::mem::replace(self, Self::Over) {
			Self::Reading(mut send, mut reader) => {
				send.reset(code.0);
				reader.stop(code);
			}
			Self::Routing(_, mut send, mut recv) => {
				send.reset(code.0);
				recv.stop(code.0);
			}
			Self::Asked {
				mut inward,
				mut send,
				mut recv,
				..
			} => {
				inward.cut(code);
				send.reset(code.0);
				recv.stop(code.0);
			}
			Self::Refusing(mut send, _) => send.reset(code.0),
			Self::Opening(Call {
				mut judge,
				mut recv,
				mut send,
				..
			}) => {
				judge.settle(Verdict::Lost(code));
				recv.stop(code.0);
				send.reset(code.0);
			}
			Self::Dialing {
				mut outward,
				mut reader,
				mut judge,
				mut send,
				..
			} => {
				judge.settle(Verdict::Lost(code));
				outward.cut(code);
				reader.stop(code);
				send.reset(code.0);
			}
			Self::Open {
				mut inward,
				mut outward,
			} => {
				inward.cut(code);
				outward.cut(code);
			}
			Self::Over => {}
		}
	}
}

impl<S: Session> Leg<S> {
	/// Whether `issued` still covers the tunnel. One whose path is unknown is checked once it is.
	fn allowed(&self, issued: &Grant) -> bool {
		match &self.covered {
			Some(Covered::Dial(path)) => Service::Stream.requests(issued).matches(path.as_str()),
			Some(Covered::Accept(path)) => Service::Stream.claims(issued).matches(path.as_str()),
			None => true,
		}
	}

	/// Whether what the peer may do as of now covers `covered`, which the tunnel needs from here on.
	fn cover(&mut self, covered: Covered) -> bool {
		self.covered = Some(covered);
		let issued = self.shared.link.poll_issued(&kio::Waiter::noop(), None);
		matches!(issued, Poll::Ready(issued) if self.allowed(&issued))
	}

	fn cut(&mut self, code: ResetCode) {
		self.stage.cut(code);
	}

	/// The peer's DIAL, checked and made the next hop's.
	fn admit(&mut self, header: wire::Dial) -> Result<Dial, RefuseCode> {
		if !self.cover(Covered::Dial(header.path.clone())) {
			return Err(RefuseCode::UNAUTHORIZED);
		}
		self.shared.config.role.admit(&self.shared.exit.root, header)
	}

	/// The DIAL the peer is sent for `dial`, unless the link may not carry it.
	fn header(&mut self, dial: &Dial, own: bool) -> Option<Bytes> {
		let path = dial.path.strip_prefix(&self.shared.exit.root)?;
		let header = self.shared.config.role.header(path.clone(), dial, own)?;
		if !self.cover(Covered::Accept(path)) {
			return None;
		}
		let mut out = wire::Encoder::default();
		out.varint(Service::Stream.id());
		out.bytes(&header.to_vec().ok()?);
		Some(out.into_inner().into())
	}

	/// The window the peer's stream is read under, if its transport shapes one.
	fn size(&self) -> Option<u64> {
		self.window.as_ref().map(Window::size)
	}

	/// Poll what the peer sends toward the pipe, and let its window follow.
	fn poll_inward(&mut self, inward: &mut Inward<S>, waiter: &kio::Waiter) -> Poll<()> {
		let over = inward.poll(waiter);
		match over {
			// The next tunnel may have its credit.
			Poll::Ready(()) => self.window = None,
			Poll::Pending => {
				let read = inward.read();
				if let Some(window) = self.window.as_mut().filter(|window| window.due(read)) {
					let session = self.shared.link.session();
					let receive = session.receive_window();
					let rtt = session.metrics().rtt();
					let size = receive.and_then(|receive| window.grow(&receive, rtt, self.shared.clock.now(), read));
					if let Some(size) = size {
						inward.set_window(size);
					}
				}
			}
		}
		over
	}

	/// Move `stage` on as far as it goes, or say how the peer broke the protocol.
	fn advance(&mut self, stage: Stage<S>, waiter: &kio::Waiter) -> Result<Next<S>, String> {
		Ok(match stage {
			Stage::Reading(mut send, mut reader) => match reader.poll_message::<wire::Dial>(waiter) {
				Poll::Pending => Next::Wait(Stage::Reading(send, reader)),
				Poll::Ready(Recv::Message(header)) => match self.admit(header) {
					Ok(dial) => Next::Go(Stage::Routing(dial, send, reader.into_inner())),
					Err(code) => Next::Go(Stage::refuse(send, reader.into_inner(), code)),
				},
				Poll::Ready(Recv::Ended(_)) => {
					send.reset(ResetCode::CANCELLED.0);
					Next::Over
				}
				Poll::Ready(Recv::Finished) => return Err("a tunnel without a DIAL".to_owned()),
				Poll::Ready(Recv::Malformed(err)) => return Err(err.to_string()),
			},
			Stage::Routing(dial, send, mut recv) => {
				let (tag, buffer) = (self.shared.link.tag(), self.shared.exit.buffer);
				match (self.shared.switch).poll_place(Some(tag), &dial, Some(buffer), waiter) {
					Poll::Pending => {
						// What it sent ahead waits unread, which must not keep a stuck window stuck.
						if self.window.is_some() {
							recv.set_window(0);
						}
						// A dialer that only reset may still want the answer.
						let gone = send.poll_closed(waiter).is_ready();
						let mut stage = Stage::Routing(dial, send, recv);
						if gone {
							stage.cut(ResetCode::CANCELLED);
							return Ok(Next::Over);
						}
						Next::Wait(stage)
					}
					Poll::Ready(None) => Next::Go(Stage::refuse(send, recv, RefuseCode::UNROUTABLE)),
					Poll::Ready(Some(placed)) => {
						self.trace = Some(Trace::new(&dial));
						Next::Go(Stage::Asked {
							inward: Flow::new(recv, self.size(), placed.send, Bytes::new()),
							awaited: placed.awaited,
							send,
							recv: placed.recv,
						})
					}
				}
			}
			Stage::Asked {
				mut inward,
				awaited,
				mut send,
				recv,
			} => {
				let _ = self.poll_inward(&mut inward, waiter);
				let Poll::Ready(verdict) = awaited.poll(waiter) else {
					let mut stage = Stage::Asked {
						inward,
						awaited,
						send,
						recv,
					};
					// A dialer that stops listening hangs up.
					if let Some(code) = stage.poll_hangup(waiter) {
						stage.cut(code);
						return Ok(Next::Over);
					}
					return Ok(Next::Wait(stage));
				};
				match verdict {
					Verdict::Accepted => {
						self.open();
						Next::Go(Stage::Open {
							inward,
							outward: Flow::new(recv, None, send, message(wire::Verdict::Accept)),
						})
					}
					Verdict::Refused(code) => {
						inward.cut(ResetCode::CANCELLED);
						Next::Go(Stage::Refusing(send, message(wire::Verdict::Refuse(code))))
					}
					Verdict::Lost(code) => {
						inward.cut(code);
						send.reset(code.0);
						Next::Over
					}
				}
			}
			Stage::Refusing(mut send, mut held) => {
				while held.has_remaining() {
					match send.poll_write_buf(waiter, &mut held) {
						Poll::Ready(Ok(_)) => {}
						Poll::Ready(Err(_)) => return Ok(Next::Over),
						Poll::Pending => return Ok(Next::Wait(Stage::Refusing(send, held))),
					}
				}
				// It fails only on a stream the peer stopped, which it need not read then.
				let _ = send.finish();
				Next::Sent(send)
			}
			Stage::Opening(mut call) => {
				let Some(header) = self.header(&call.dial, call.own) else {
					call.judge.settle(Verdict::Refused(RefuseCode::UNROUTABLE));
					return Ok(Next::Over);
				};
				let options = SendOptions {
					group: self.shared.group.as_ref(),
					..Default::default()
				};
				match self.shared.link.session().poll_open_bi(waiter, options) {
					Poll::Pending => {
						let mut stage = Stage::Opening(call);
						if let Some(code) = stage.poll_hangup(waiter) {
							stage.cut(code);
							return Ok(Next::Over);
						}
						Next::Wait(stage)
					}
					// The link is closing, and says why for itself.
					Poll::Ready(Err(_)) => Next::Over,
					Poll::Ready(Ok((out, mut back))) => {
						self.window = self.shared.window(&mut back);
						self.trace = call.own.then(|| Trace::new(&call.dial));
						Next::Go(Stage::Dialing {
							outward: Flow::new(call.recv, None, out, header),
							reader: Reader::<S>::new(back),
							judge: call.judge,
							send: call.send,
							retry: call.retry,
						})
					}
				}
			}
			Stage::Dialing {
				mut outward,
				mut reader,
				mut judge,
				send,
				retry,
			} => {
				let _ = outward.poll(waiter);
				let Poll::Ready(answer) = reader.poll_message::<wire::Verdict>(waiter) else {
					let mut stage = Stage::Dialing {
						outward,
						reader,
						judge,
						send,
						retry,
					};
					if let Some(code) = stage.poll_hangup(waiter) {
						stage.cut(code);
						return Ok(Next::Over);
					}
					return Ok(Next::Wait(stage));
				};
				match answer {
					Recv::Message(wire::Verdict::Accept) => {
						judge.settle(Verdict::Accepted);
						self.open();
						Next::Go(Stage::Open {
							inward: Flow::new(reader.into_inner(), self.size(), send, Bytes::new()),
							outward,
						})
					}
					Recv::Message(wire::Verdict::Refuse(code)) => {
						switch::refuse(code, judge, send, retry);
						outward.cut(ResetCode::CANCELLED);
						Next::Over
					}
					Recv::Ended(ended) => {
						let code = match ended {
							Ended::Reset(code) => code,
							Ended::Failed(_) => ResetCode::SESSION_CLOSED,
						};
						judge.settle(Verdict::Lost(code));
						outward.cut(code);
						Next::Over
					}
					Recv::Finished => return Err("a tunnel that ended unanswered".to_owned()),
					Recv::Malformed(err) => return Err(err.to_string()),
				}
			}
			Stage::Open {
				mut inward,
				mut outward,
			} => {
				let ends = [self.poll_inward(&mut inward, waiter), outward.poll(waiter)];
				match ends.iter().all(Poll::is_ready) {
					true => outward.into_tail().map_or(Next::Over, Next::Sent),
					false => Next::Wait(Stage::Open { inward, outward }),
				}
			}
			Stage::Over => Next::Over,
		})
	}

	/// The far end took the tunnel.
	fn open(&mut self) {
		if let Some(trace) = &mut self.trace {
			trace.open();
		}
	}
}

/// How far a stage came.
enum Next<S: Session> {
	/// Until something it waits for wakes it.
	Wait(Stage<S>),
	Go(Stage<S>),
	/// It is over, apart from what the peer may not have yet.
	Sent(S::SendStream),
	Over,
}

/// A stream finished here, until the peer has all of it or wants no more.
struct Tail<S: Session>(S::SendStream);

impl<S: Session> kio::Task for Tail<S> {
	type Output = ();

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		self.0.poll_closed(waiter).map(drop)
	}
}

impl<S: Session> kio::Task for Leg<S> {
	/// What the peer may not have yet. Fails when the peer broke the protocol, saying how.
	type Output = Result<Option<S::SendStream>, String>;

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Self::Output> {
		loop {
			let stage = std::mem::replace(&mut self.stage, Stage::Over);
			match self.advance(stage, waiter) {
				Ok(Next::Wait(stage)) => {
					self.stage = stage;
					return Poll::Pending;
				}
				Ok(Next::Go(stage)) => self.stage = stage,
				Ok(Next::Sent(send)) => return Poll::Ready(Ok(Some(send))),
				Ok(Next::Over) => return Poll::Ready(Ok(None)),
				Err(reason) => return Poll::Ready(Err(reason)),
			}
		}
	}
}

//! Runs the flows of one link.

use std::{
	collections::{HashMap, VecDeque, hash_map},
	sync::{Arc, Mutex, MutexGuard, PoisonError},
	task::{Poll, ready},
};

use bytes::{Buf, Bytes};

use super::{
	flow::{End, Flow, Half, Waiting},
	switch::{Call, Exit, Switch},
};
use crate::{
	Path,
	auth::Grant,
	link::{Ended, Reader, Recv, ResetCode, Service, Weak},
	stream::{Awaited, Dial, Judge, RefuseCode, Role, Trace, Verdict},
	transport::{
		Error as _,
		poll::{self, SendOptions, SendStream as _, Session},
	},
	wire::{self, DatagramVerdict, DialDatagram, MAX_DATAGRAM, Message as _, varint_size},
};

/// Datagrams from the peer handed on before the flows get a turn, and then sent to it before the
/// peer gets another.
const BATCH: usize = 32;

/// How many flows' [buffers](Limits::buffer) all of those in line may hold between them, so that
/// what waits for a slow link, and so how long, does not grow with the flows. By default that is
/// 256 KiB, a quarter of the datagrams a QUIC connection queues.
const WAITING: usize = 4;

/// What each flow's stream is ranked at, ahead of every flow's [datagrams](Open::rank): flows still
/// open while there are always more of those to send.
const CONTROL: i64 = 1;

/// Bounds on what one link's flows make this end hold.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Limits {
	/// Flows the peer may have open at once, and as many toward it. One past either is refused for
	/// want of [room](RefuseCode::NO_CAPACITY).
	pub flows: usize,
	/// Bytes held for one flow each way until the next link's transport or the application takes
	/// them. Past it, the oldest datagrams are lost. A transport takes one from each flow in turn,
	/// and no more than it [has room for](Session::poll_datagram_ready). Once the flows waiting for
	/// one hold four times this between them, those past an equal share of that lose their oldest too.
	pub buffer: usize,
}

impl Default for Limits {
	fn default() -> Self {
		Self {
			flows: 256,
			buffer: 64 * 1024,
		}
	}
}

/// How a link runs flows.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Config {
	/// What the two ends are to each other.
	pub role: Role,
	/// Bounds on what its flows hold.
	pub limits: Limits,
}

impl Config {
	/// Run flows as `role` says, within the default limits.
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

/// Which end of the link opened a flow.
#[derive(Clone, Copy)]
enum Opener {
	Peer,
	Here,
}

/// The flows open over the link.
struct Open {
	/// Those the peer opened, and those opened here, against [`Limits::flows`].
	count: [usize; 2],
	/// Where to leave what the peer sends on each, by Flow ID. `None` until it is routed.
	inlets: HashMap<u64, Option<Half>>,
	/// The flows with something to send, by Flow ID, in the order of their turns: each sends one
	/// datagram and goes to the back. Each is in it once at most, until its [`Place`] drops.
	line: VecDeque<(u64, Half)>,
	/// What those in line hold.
	waiting: Waiting,
	/// The next Flow ID to open one with. The client's are even and the server's odd.
	next: u64,
	/// What the last datagram sent is ranked at, each one below the last. A flow's end ranked there
	/// too goes behind it, and ahead of whatever is sent later.
	rank: i64,
}

/// What a link's flows share.
struct Shared<S: Session> {
	link: Weak<S>,
	switch: Switch,
	exit: Exit,
	config: Config,
	/// What every flow is sent in, so that together they take one neutral group's share beside the
	/// link's other services, and all of what those leave. A datagram outside every group would go
	/// ahead of them, and one in the tunnels' group ahead of those.
	group: Option<<S::SendStream as poll::SendStream>::Group>,
	open: Mutex<Open>,
}

impl<S: Session> Shared<S> {
	fn open(&self) -> MutexGuard<'_, Open> {
		self.open.lock().unwrap_or_else(PoisonError::into_inner)
	}

	/// The largest payload the link takes on `flow` now.
	fn fits(&self, flow: u64) -> usize {
		let header = varint_size(Service::Datagram.id()) + varint_size(flow);
		let size = self.link.session().max_datagram_size();
		size.saturating_sub(header).min(MAX_DATAGRAM)
	}

	/// Send one datagram of the flow whose turn it is, once the transport has room. Ready with
	/// whether any flow was in line.
	fn poll_turn(&self, waiter: &kio::Waiter) -> Poll<bool> {
		if self.open().line.is_empty() {
			return Poll::Ready(false);
		}
		let options = SendOptions {
			group: self.group.as_ref(),
			priority: 0,
		};
		// A session that failed takes and loses the rest, and says so on its streams.
		let _ = ready!(self.link.session().poll_datagram_ready(waiter, options));
		let mut open = self.open();
		let flows = open.line.len();
		let next = open.line.pop_front();
		drop(open);
		let Some((flow, half)) = next else {
			return Poll::Ready(false);
		};
		let (payload, lined) = half.take(self.config.limits.buffer.saturating_mul(WAITING), flows);
		if let Some(payload) = payload {
			self.send(flow, &payload);
		}
		if lined {
			self.open().line.push_back((flow, half));
		}
		Poll::Ready(true)
	}

	/// Send `payload` on `flow`, or lose it.
	fn send(&self, flow: u64, payload: &[u8]) {
		if payload.len() > self.fits(flow) {
			return;
		}
		let mut out = wire::Encoder::default();
		out.varint(Service::Datagram.id());
		out.varint(flow);
		out.bytes(payload);
		let mut open = self.open();
		open.rank -= 1;
		let options = SendOptions {
			group: self.group.as_ref(),
			priority: open.rank,
		};
		drop(open);
		// One it no longer fits is lost, and a session that failed says so on its streams.
		let _ = self
			.link
			.session()
			.send_datagram_buf(&mut bytes::Bytes::from(out.into_inner()), options);
	}

	/// Leave a datagram from the peer where its flow goes. One for no flow here is lost.
	fn deliver(&self, mut datagram: Bytes) {
		let mut header = wire::Decoder::new(&datagram);
		let Ok(flow) = header.varint() else { return };
		datagram.advance(datagram.len() - header.remaining());
		if let Some(Some(inlet)) = self.open().inlets.get(&flow) {
			// A flow that just ended takes no more.
			let _ = inlet.push(datagram);
		}
	}
}

/// A flow's place among the link's, until it drops.
struct Place<S: Session> {
	shared: Arc<Shared<S>>,
	from: Opener,
	/// Its Flow ID, once it has one.
	flow: Option<u64>,
}

impl<S: Session> Place<S> {
	/// `None` when there is no room.
	fn take(shared: &Arc<Shared<S>>, from: Opener) -> Option<Self> {
		let count = &mut shared.open().count[from as usize];
		(*count < shared.config.limits.flows).then(|| {
			*count += 1;
			Self {
				shared: shared.clone(),
				from,
				flow: None,
			}
		})
	}

	/// Name the flow as the peer that opened it does, unless it may not.
	fn claim(&mut self, flow: u64) -> Result<(), &'static str> {
		// The client's are even, so one is the peer's when just one of these holds.
		if flow.is_multiple_of(2) == self.shared.link.dialed() {
			return Err("a Flow ID the peer may not choose");
		}
		match self.shared.open().inlets.entry(flow) {
			hash_map::Entry::Occupied(_) => return Err("a Flow ID in use"),
			hash_map::Entry::Vacant(entry) => _ = entry.insert(None),
		}
		self.flow = Some(flow);
		Ok(())
	}

	/// Name a flow opened here, whose datagrams from the peer go in `inlet`.
	fn name(&mut self, inlet: Half) -> u64 {
		let mut open = self.shared.open();
		let flow = open.next;
		open.next += 2;
		open.inlets.insert(flow, Some(inlet));
		self.flow = Some(flow);
		flow
	}

	/// Leave what the peer sends on the flow in `inlet` from here on.
	fn bind(&self, inlet: Half) {
		if let Some(flow) = self.flow {
			self.shared.open().inlets.insert(flow, Some(inlet));
		}
	}
}

impl<S: Session> Drop for Place<S> {
	fn drop(&mut self) {
		let mut open = self.shared.open();
		open.count[self.from as usize] -= 1;
		if let Some(flow) = self.flow {
			open.inlets.remove(&flow);
			// What it held goes with it, ahead of another flow of that ID.
			open.line.retain(|(lined, half)| {
				if *lined == flow {
					half.leave();
				}
				*lined != flow
			});
		}
	}
}

/// The stream a flow lives by. It carries the dial and its answer, then nothing until it ends.
struct Control<S: Session> {
	send: S::SendStream,
	reader: Reader<S>,
	/// What the peer has yet to be sent.
	held: Bytes,
}

impl<S: Session> Control<S> {
	/// Ready once the transport took everything held, or never will.
	fn poll_flush(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		while self.held.has_remaining() {
			if ready!(self.send.poll_write_buf(waiter, &mut self.held)).is_err() {
				break;
			}
		}
		Poll::Ready(())
	}

	/// Ready once the peer ended the flow, or broke the protocol, saying how.
	fn poll_end(&mut self, waiter: &kio::Waiter) -> Poll<Result<End, String>> {
		if let Poll::Ready(Err(err)) = self.send.poll_closed(waiter) {
			let code = err.stream_error().map_or(ResetCode::SESSION_CLOSED, ResetCode);
			return Poll::Ready(Ok(End::Reset(code)));
		}
		Poll::Ready(match ready!(self.reader.poll_peek(waiter)) {
			Recv::Finished => Ok(End::Finished),
			Recv::Ended(ended) => Ok(End::Reset(code(ended))),
			Recv::Message(_) | Recv::Malformed(_) => Err("more on the stream of an open flow".to_owned()),
		})
	}

	/// End both directions as `end` says.
	fn end(mut self, end: End) -> Stage<S> {
		match end {
			End::Finished => self.finish(),
			End::Reset(code) => {
				self.send.reset(code.0);
				self.reader.stop(code);
				Stage::Over
			}
		}
	}

	/// End this direction, and wait for the peer to end its own.
	fn finish(mut self) -> Stage<S> {
		// It fails only on a stream the peer stopped, which needs no end.
		let _ = self.send.finish();
		Stage::Closing(self)
	}
}

fn code(ended: Ended) -> ResetCode {
	match ended {
		Ended::Reset(code) => code,
		Ended::Failed(_) => ResetCode::SESSION_CLOSED,
	}
}

fn message(verdict: DatagramVerdict) -> Bytes {
	// An answer always fits a message.
	verdict.to_vec().unwrap_or_default().into()
}

enum Stage<S: Session> {
	/// The peer dials: its DIAL_DATAGRAM is on the way.
	Reading(Control<S>),
	/// Where it goes is not known yet. With the largest payload that reaches the peer.
	Routing(Control<S>, Dial, usize),
	/// It went on, and the answer is awaited.
	Asked(Control<S>, Awaited, Flow),
	/// It is refused, once the peer is told.
	Refusing(Control<S>),
	/// This end dials, with these bytes: the transport has yet to open a stream.
	Opening(Call, Bytes),
	/// The dial is on its way, and the answer is awaited.
	Dialing(Control<S>, Judge, Flow),
	Open(Control<S>, Flow),
	/// This direction is finished, and the peer has yet to have all of it and finish its own.
	Closing(Control<S>),
	Over,
}

impl<S: Session> Stage<S> {
	fn refuse(mut control: Control<S>, code: RefuseCode) -> Self {
		control.reader.stop(ResetCode::CANCELLED);
		control.held = message(DatagramVerdict::Refuse(code));
		Self::Refusing(control)
	}

	fn cut(self, code: ResetCode) {
		let end = End::Reset(code);
		let control = match self {
			Self::Reading(control) | Self::Routing(control, ..) | Self::Refusing(control) | Self::Closing(control) => {
				control
			}
			Self::Asked(control, _, flow) | Self::Open(control, flow) => {
				flow.end(end);
				control
			}
			Self::Opening(Call { mut judge, flow, .. }, _) => {
				judge.settle(Verdict::Lost(code));
				return flow.end(end);
			}
			Self::Dialing(control, mut judge, flow) => {
				judge.settle(Verdict::Lost(code));
				flow.end(end);
				control
			}
			Self::Over => return,
		};
		control.end(end);
	}
}

/// What of the peer's grant a flow needs.
enum Covered {
	/// The peer dialed the path.
	Dial(Path),
	/// The peer accepts at the path.
	Accept(Path),
}

/// One flow over the link, with the other side of it a [`Flow`] away.
struct Leg<S: Session> {
	id: u64,
	shared: Arc<Shared<S>>,
	/// `None` for one refused for want of room, and one that is over but for its last bytes.
	place: Option<Place<S>>,
	covered: Option<Covered>,
	trace: Option<Trace>,
	stage: Stage<S>,
	budget: kio::coop::Budget,
}

/// How far a stage came.
enum Next<S: Session> {
	/// Until something it waits for wakes it.
	Wait(Stage<S>),
	Go(Stage<S>),
}

impl<S: Session> Leg<S> {
	/// Whether `issued` still covers the flow. One whose path is unknown is checked once it is.
	fn allowed(&self, issued: &Grant) -> bool {
		match &self.covered {
			Some(Covered::Dial(path)) => Service::Datagram.requests(issued).matches(path.as_str()),
			Some(Covered::Accept(path)) => Service::Datagram.claims(issued).matches(path.as_str()),
			None => true,
		}
	}

	/// Whether what the peer may do as of now covers `covered`, which the flow needs from here on.
	fn cover(&mut self, covered: Covered) -> bool {
		self.covered = Some(covered);
		let issued = self.shared.link.poll_issued(&kio::Waiter::noop(), None);
		matches!(issued, Poll::Ready(issued) if self.allowed(&issued))
	}

	/// The largest payload the peer takes now on the flow, which has its Flow ID.
	fn fits(&self) -> usize {
		let flow = self.place.as_ref().and_then(|place| place.flow);
		flow.map_or(0, |flow| self.shared.fits(flow))
	}

	/// The bytes that open `call` over the link, naming its flow, unless the link may not carry it.
	fn header(&mut self, call: &Call) -> Option<Bytes> {
		let shared = self.shared.clone();
		let path = call.dial.path.strip_prefix(&shared.exit.root)?;
		let dial = shared.config.role.header(path.clone(), &call.dial, call.own)?;
		if !self.cover(Covered::Accept(path)) {
			return None;
		}
		let header = DialDatagram {
			flow: self.place.as_mut()?.name(call.flow.inlet()),
			max: call.flow.max_datagram_size(),
			dial,
		};
		let mut out = wire::Encoder::default();
		out.varint(Service::Datagram.id());
		out.bytes(&header.to_vec().ok()?);
		Some(out.into_inner().into())
	}

	/// The far end took the flow.
	fn open(&mut self) {
		if let Some(trace) = &mut self.trace {
			trace.open();
		}
	}

	/// The peer's dial, for the next hop to route, and what reaches the peer.
	fn admit(&mut self, header: DialDatagram) -> Result<(Dial, usize), RefuseCode> {
		if !self.cover(Covered::Dial(header.dial.path.clone())) {
			return Err(RefuseCode::UNAUTHORIZED);
		}
		let dial = (self.shared.config.role).admit(&self.shared.exit.root, header.dial)?;
		Ok((dial, header.max.min(self.fits())))
	}

	/// Move `stage` on as far as it goes, or say how the peer broke the protocol.
	fn advance(&mut self, stage: Stage<S>, waiter: &kio::Waiter) -> Result<Next<S>, String> {
		Ok(match stage {
			Stage::Reading(mut control) => match control.reader.poll_message::<DialDatagram>(waiter) {
				Poll::Pending => Next::Wait(Stage::Reading(control)),
				Poll::Ready(Recv::Message(header)) => {
					if let Some(place) = &mut self.place {
						place.claim(header.flow)?;
					}
					Next::Go(match self.admit(header) {
						Ok((dial, fits)) => Stage::Routing(control, dial, fits),
						Err(code) => Stage::refuse(control, code),
					})
				}
				Poll::Ready(Recv::Ended(_)) => Next::Go(control.end(End::Reset(ResetCode::CANCELLED))),
				Poll::Ready(Recv::Finished) => return Err("a flow without a DIAL_DATAGRAM".to_owned()),
				Poll::Ready(Recv::Malformed(err)) => return Err(err.to_string()),
			},
			Stage::Routing(mut control, mut dial, fits) => {
				if let Poll::Ready(end) = control.poll_end(waiter) {
					return Ok(Next::Go(control.end(end?)));
				}
				let tag = self.shared.link.tag();
				match self.shared.switch.poll_route(Some(tag), &mut dial, waiter) {
					Poll::Pending => Next::Wait(Stage::Routing(control, dial, fits)),
					Poll::Ready(None) => Next::Go(Stage::refuse(control, RefuseCode::UNROUTABLE)),
					Poll::Ready(Some((way, load))) => {
						self.trace = Some(Trace::new(&dial));
						let placed = way.dial(dial, false, self.shared.exit.buffer, fits, Some(load));
						if let Some(place) = &self.place {
							place.bind(placed.flow.inlet());
						}
						Next::Go(Stage::Asked(control, placed.awaited, placed.flow))
					}
				}
			}
			Stage::Asked(mut control, awaited, flow) => match awaited.poll(waiter) {
				Poll::Ready(Verdict::Accepted) => {
					self.open();
					control.held = message(DatagramVerdict::Accept(flow.max_datagram_size()));
					Next::Go(Stage::Open(control, flow))
				}
				Poll::Ready(Verdict::Refused(code)) => Next::Go(Stage::refuse(control, code)),
				Poll::Ready(Verdict::Lost(code)) => Next::Go(control.end(End::Reset(code))),
				// A dialer that ends the flow now hangs up.
				Poll::Pending => match control.poll_end(waiter) {
					Poll::Ready(end) => {
						let end = end?;
						flow.end(end);
						Next::Go(control.end(end))
					}
					Poll::Pending => Next::Wait(Stage::Asked(control, awaited, flow)),
				},
			},
			Stage::Refusing(mut control) => match control.poll_flush(waiter) {
				Poll::Ready(()) => Next::Go(control.finish()),
				Poll::Pending => Next::Wait(Stage::Refusing(control)),
			},
			Stage::Opening(call, held) => {
				if call.flow.poll_ended(waiter).is_ready() {
					return Ok(Next::Go(Stage::Over));
				}
				let options = SendOptions {
					group: self.shared.group.as_ref(),
					priority: CONTROL,
				};
				match self.shared.link.session().poll_open_bi(waiter, options) {
					Poll::Pending => Next::Wait(Stage::Opening(call, held)),
					// The link is closing, and says why for itself.
					Poll::Ready(Err(_)) => Next::Go(Stage::Over),
					Poll::Ready(Ok((send, recv))) => {
						self.trace = call.own.then(|| Trace::new(&call.dial));
						let reader = Reader::<S>::new(recv);
						Next::Go(Stage::Dialing(Control { send, reader, held }, call.judge, call.flow))
					}
				}
			}
			Stage::Dialing(mut control, mut judge, flow) => {
				let _ = control.poll_flush(waiter);
				match control.reader.poll_message::<DatagramVerdict>(waiter) {
					Poll::Pending => match flow.poll_ended(waiter) {
						// Even a clean end is a hangup before the answer.
						Poll::Ready(End::Finished) => Next::Go(control.end(End::Reset(ResetCode::CANCELLED))),
						Poll::Ready(end) => Next::Go(control.end(end)),
						Poll::Pending => Next::Wait(Stage::Dialing(control, judge, flow)),
					},
					Poll::Ready(Recv::Message(DatagramVerdict::Accept(max))) => {
						flow.set_fits(max.min(self.fits()));
						judge.settle(Verdict::Accepted);
						self.open();
						Next::Go(Stage::Open(control, flow))
					}
					Poll::Ready(Recv::Message(DatagramVerdict::Refuse(code))) => {
						judge.settle(Verdict::Refused(code));
						Next::Go(control.end(End::Reset(ResetCode::CANCELLED)))
					}
					Poll::Ready(Recv::Ended(ended)) => {
						let code = code(ended);
						judge.settle(Verdict::Lost(code));
						Next::Go(control.end(End::Reset(code)))
					}
					Poll::Ready(Recv::Finished) => return Err("a flow that ended unanswered".to_owned()),
					Poll::Ready(Recv::Malformed(err)) => return Err(err.to_string()),
				}
			}
			Stage::Open(mut control, flow) => {
				// The answer goes first, then what arrived before the end does.
				let flushed = control.poll_flush(waiter).is_ready();
				if let Poll::Ready(end) = control.poll_end(waiter) {
					let end = end?;
					// Datagrams that arrived with a clean end were sent before it.
					if end == End::Finished {
						loop {
							if self.budget.poll_yield(waiter).is_pending() {
								return Ok(Next::Wait(Stage::Open(control, flow)));
							}
							let Poll::Ready(datagram) = self.shared.link.poll_arrived_datagram(waiter) else {
								break;
							};
							self.shared.deliver(datagram);
						}
					}
					flow.end(end);
					return Ok(Next::Go(control.end(end)));
				}
				let id = self.place.as_ref().and_then(|place| place.flow);
				while flushed && let Some(id) = id {
					let mut open = self.shared.open();
					match flow.poll_line(&open.waiting, waiter) {
						Poll::Pending => break,
						Poll::Ready(Ok(Some(half))) => open.line.push_back((id, half)),
						Poll::Ready(Ok(None)) => {
							// Behind all that was sent on the flow.
							control.send.set_priority(open.rank);
							drop(open);
							return Ok(Next::Go(control.finish()));
						}
						Poll::Ready(Err(err)) => {
							drop(open);
							let code = err.stream_error().map_or(ResetCode::CANCELLED, ResetCode);
							return Ok(Next::Go(control.end(End::Reset(code))));
						}
					}
				}
				Next::Wait(Stage::Open(control, flow))
			}
			Stage::Closing(mut control) => {
				// No flow any more, but closing the link would cut its end.
				self.place = None;
				let sent = control.send.poll_closed(waiter).is_ready();
				let heard = control.reader.poll_peek(waiter).is_ready();
				Next::Go(match sent && heard {
					true => Stage::Over,
					false => return Ok(Next::Wait(Stage::Closing(control))),
				})
			}
			Stage::Over => Next::Wait(Stage::Over),
		})
	}
}

impl<S: Session> kio::Task for Leg<S> {
	/// Fails when the peer broke the protocol, saying how.
	type Output = Result<(), String>;

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Self::Output> {
		loop {
			let stage = std::mem::replace(&mut self.stage, Stage::Over);
			match self.advance(stage, waiter)? {
				Next::Wait(Stage::Over) => return Poll::Ready(Ok(())),
				Next::Wait(stage) => {
					self.stage = stage;
					return Poll::Pending;
				}
				Next::Go(stage) => self.stage = stage,
			}
		}
	}
}

/// Runs a link's flows, beside the link's own [`Driver`](crate::link::Driver).
///
/// Poll it when woken. Dropping it resets every flow over the link.
#[must_use = "no flow makes progress unless its driver is polled"]
pub struct Driver<S: Session> {
	shared: Arc<Shared<S>>,
	/// What the peer may do, once that is decided.
	issued: Option<Grant>,
	legs: kio::Tasks<Leg<S>>,
	keys: HashMap<u64, kio::TaskKey>,
	next: u64,
	/// What of [`Exit::work`] is its own: the rest is still on the way here, or another service's.
	open: usize,
	over: bool,
	budget: kio::coop::Budget,
}

impl<S: Session> std::fmt::Debug for Driver<S> {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Driver")
			.field("flows", &self.legs.len())
			.finish_non_exhaustive()
	}
}

pub(super) fn start<S: Session>(switch: Switch, link: Weak<S>, exit: Exit, config: Config) -> Driver<S> {
	let shared = Shared {
		group: link.session().send_group(0),
		open: Mutex::new(Open {
			count: [0; 2],
			inlets: HashMap::new(),
			line: VecDeque::new(),
			waiting: Waiting::default(),
			next: (!link.dialed()).into(),
			rank: 0,
		}),
		link,
		switch,
		exit,
		config,
	};
	Driver {
		shared: Arc::new(shared),
		issued: None,
		legs: kio::Tasks::new(),
		keys: HashMap::new(),
		next: 0,
		open: 0,
		over: false,
		budget: kio::coop::Budget::new(64),
	}
}

impl<S: Session> Driver<S> {
	/// Process what is ready. Ready once the link runs no more flows, whether it closed or its peer
	/// does not run them.
	pub fn poll(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		if self.over {
			return Poll::Ready(());
		}
		let res = waiter.batch(|| self.poll_flows(waiter));
		self.count(self.legs.len());
		res
	}

	/// Run them until the link closes.
	#[cfg(feature = "async")]
	pub async fn run(self) {
		// A session's streams need not be `Unpin`.
		let mut driver = Box::new(self);
		kio::wait(move |waiter| driver.poll(waiter)).await
	}

	/// Tell the link of the flows it has now.
	fn count(&mut self, open: usize) {
		let was = std::mem::replace(&mut self.open, open);
		if open != was {
			let mut total = self.shared.exit.work.0.lock();
			*total = *total + open - was;
		}
	}

	fn poll_flows(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		loop {
			ready!(self.budget.poll_yield(waiter));
			let mut quiet = true;
			if let Poll::Ready(issued) = self.shared.link.poll_issued(waiter, self.issued.as_ref()) {
				self.permit(issued);
				quiet = false;
			}
			self.shared.link.serve(waiter);
			match self.shared.link.poll_accept_bi(waiter) {
				Poll::Ready(Some((send, recv))) => {
					self.take(send, recv);
					quiet = false;
				}
				Poll::Ready(None) => {
					self.end();
					return Poll::Ready(());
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
			// Ahead of the flows, one of which may be about to end. None is sent before the flow is
			// known here: the dialer waits for the answer.
			for _ in 0..BATCH {
				let Poll::Ready(datagram) = self.shared.link.poll_recv_datagram(waiter) else {
					break;
				};
				self.shared.deliver(datagram);
				quiet = false;
			}
			// The flows line up with what they have, and get their turns. One that a turn left empty
			// may have more, or be about to end.
			let mut turns = 0;
			loop {
				self.poll_legs(waiter);
				let before = turns;
				while turns < BATCH && self.shared.poll_turn(waiter) == Poll::Ready(true) {
					turns += 1;
				}
				if turns == BATCH {
					quiet = false;
					break;
				}
				if turns == before {
					break;
				}
			}
			if quiet {
				return Poll::Pending;
			}
		}
	}

	/// Move every flow that was woken on as far as it goes.
	fn poll_legs(&mut self, waiter: &kio::Waiter) {
		let mut broken = None;
		let keys = &mut self.keys;
		let _ = self.legs.poll_each(waiter, |leg, over| {
			keys.remove(&leg.id);
			if let Err(reason) = over {
				broken = Some(reason);
			}
		});
		if let Some(reason) = broken {
			self.shared.link.violation(&reason);
		}
	}

	/// The peer may do otherwise: flows no credential of its covers any more are cut.
	fn permit(&mut self, issued: Grant) {
		self.cut_if(ResetCode::UNAUTHORIZED, |leg| !leg.allowed(&issued));
		self.issued = Some(issued);
	}

	/// Cut every flow `which` picks.
	fn cut_if(&mut self, code: ResetCode, which: impl Fn(&Leg<S>) -> bool) {
		let ids: Vec<u64> = (self.legs.iter()).filter(|leg| which(leg)).map(|leg| leg.id).collect();
		for id in ids {
			if let Some(mut leg) = self.keys.remove(&id).and_then(|key| self.legs.remove(key)) {
				std::mem::replace(&mut leg.stage, Stage::Over).cut(code);
			}
		}
	}

	/// The peer opened a stream.
	fn take(&mut self, mut send: S::SendStream, recv: S::RecvStream) {
		if let Some(group) = &self.shared.group {
			send.set_group(group);
		}
		send.set_priority(CONTROL);
		let control = Control {
			send,
			reader: Reader::<S>::new(recv),
			held: Bytes::new(),
		};
		let place = Place::take(&self.shared, Opener::Peer);
		let stage = match place.is_some() {
			true => Stage::Reading(control),
			false => Stage::refuse(control, RefuseCode::NO_CAPACITY),
		};
		let mut leg = self.leg(place);
		leg.stage = stage;
		self.push(leg);
	}

	/// A flow leaves over the link.
	fn place(&mut self, mut call: Call) {
		self.open += 1;
		let Some(place) = Place::take(&self.shared, Opener::Here) else {
			// There is no retry on another link. Rank this end last on the next dial.
			return call.judge.settle(Verdict::Refused(RefuseCode::NO_CAPACITY));
		};
		let mut leg = self.leg(Some(place));
		let Some(header) = leg.header(&call) else {
			return call.judge.settle(Verdict::Refused(RefuseCode::UNROUTABLE));
		};
		leg.stage = Stage::Opening(call, header);
		self.push(leg);
	}

	fn leg(&mut self, place: Option<Place<S>>) -> Leg<S> {
		let id = self.next;
		self.next += 1;
		Leg {
			id,
			shared: self.shared.clone(),
			place,
			covered: None,
			trace: None,
			stage: Stage::Over,
			budget: kio::coop::Budget::new(16),
		}
	}

	fn push(&mut self, leg: Leg<S>) {
		self.keys.insert(leg.id, self.legs.insert(leg));
	}

	/// The link is over, and every flow over it.
	fn end(&mut self) {
		if std::mem::replace(&mut self.over, true) {
			return;
		}
		self.shared.switch.detach(self.shared.link.tag());
		let calls = &self.shared.exit.calls;
		calls.close();
		while let Ok(Some(_)) = calls.try_pop() {
			self.open += 1;
		}
		self.cut_if(ResetCode::SESSION_CLOSED, |_| true);
		self.count(0);
	}
}

impl<S: Session> Drop for Driver<S> {
	fn drop(&mut self) {
		self.end();
	}
}

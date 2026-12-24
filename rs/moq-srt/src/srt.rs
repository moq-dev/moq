//! The driver for [`kodecs_srt`]'s sans-io state machines.
//!
//! A [`Listener`] reads a UDP socket, or its share of a port demuxed beside QUIC, and feeds the
//! datagrams to a [`kodecs_srt::Listener`]. It hands each handshake to [`Server`](crate::Server) as an
//! [`Incoming`] and forwards each open connection's datagrams to its own task. [`call`] dials a listener
//! from a socket of its own. A [`Connection`] is the handle to a task driving one [`kodecs_srt::Connection`].

use std::collections::HashMap;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use kio::clock::{self, Instant};
use kodecs_srt::access::{CoreRejectReason, RejectReason};
use kodecs_srt::statistics::SocketStatistics;
use kodecs_srt::{
	AcceptError, Config, ConnectionId, Dial, Encryption, Event, ListenerEvent, Negotiated, Reason, Received, Transmit,
};
use tokio::sync::{mpsc, oneshot, watch};

use crate::rate::Credit;

mod udp;

use udp::Route;
pub(crate) use udp::{Network, Socket};
#[cfg(test)]
pub(crate) use udp::{SHARED_PAYLOAD, SRT_PAYLOAD};

/// Payloads queued each way between a [`Connection`] and its task.
const DATA_QUEUE: usize = 128;

/// Datagrams the listener queues for one connection's task before dropping the rest, as the
/// network would: retransmission recovers them, and the listener never waits on one connection.
const PACKET_QUEUE: usize = 1024;

/// Handshakes waiting on [`Server::accept`](crate::Server::accept); past this, a new one is
/// dropped and its caller retries.
const REQUEST_QUEUE: usize = 64;

/// The largest UDP payload, so no datagram is ever truncated into a different packet.
const MAX_DATAGRAM: usize = 65_535;

/// How often a connection reports its statistics, and so how stale the
/// [`Wire`](moq_net::transport::Wire) counts taken from them run until it ends and reports the rest.
const STATISTICS_INTERVAL: Duration = Duration::from_millis(250);

/// Converts between kio's clock, which the handles and timers use, and the time since an origin
/// that kodecs-srt takes. A listener and every connection it opens share one origin.
#[derive(Clone, Copy)]
struct Clock {
	origin: Instant,
}

impl Clock {
	/// A clock whose origin is now.
	fn start() -> Self {
		Self { origin: Instant::now() }
	}

	fn now(self) -> kodecs_srt::Instant {
		self.to_srt(Instant::now())
	}

	/// `at` for kodecs-srt. An instant before the origin is the origin, which is no later than
	/// any connection's start, before which kodecs-srt stamps everything alike anyway.
	fn to_srt(self, at: Instant) -> kodecs_srt::Instant {
		kodecs_srt::Instant::from_elapsed(at.saturating_duration_since(self.origin))
	}

	fn to_kio(self, at: kodecs_srt::Instant) -> Instant {
		self.origin.saturating_add(at.as_elapsed())
	}

	/// Sleep until `at`, or forever without one.
	async fn sleep_until(self, at: Option<kodecs_srt::Instant>) {
		match at {
			Some(at) => clock::sleep_until(self.to_kio(at)).await,
			None => std::future::pending().await,
		}
	}
}

/// The handle to a task driving one open SRT connection.
///
/// Dropping it closes the connection once what was sent has been delivered or given up on.
pub(crate) struct Connection {
	negotiated: Negotiated,
	max_payload: usize,
	send: mpsc::Sender<(Instant, Bytes)>,
	received: mpsc::Receiver<(Instant, Bytes)>,
	statistics: watch::Receiver<SocketStatistics>,
	/// Ends the connection at once instead of draining it; see [`abort`](Self::abort).
	abort: oneshot::Sender<()>,
	/// Why the connection closed, sent before `received` ends; see [`ended`](Self::ended).
	closed: oneshot::Receiver<Reason>,
	/// What the connection's retransmissions draw on, uncapped by default.
	credit: Credit,
}

impl Connection {
	/// Drive the connected `link` on its own task.
	fn spawn(link: Link, negotiated: Negotiated, packets: Packets) -> Self {
		let clock = link.clock;
		let max_payload = link.socket.max_payload();
		let credit = link.credit.clone();
		let (send, outgoing) = mpsc::channel(DATA_QUEUE);
		let (released, received) = mpsc::channel(DATA_QUEUE);
		let (report, statistics) = watch::channel(SocketStatistics::default());
		let (abort, aborted) = oneshot::channel();
		let (close, closed) = oneshot::channel();
		let task = Task {
			link,
			packets,
			outgoing,
			released,
			report,
			aborted,
		};
		udp::spawn(async move {
			let (held, released, reason) = task.run().await;
			let _ = close.send(reason);
			// The connection is over and has let go of its socket, the network and the handle's
			// sends, so the last payload waits only for the handle to take it or drop.
			if let Some((at, payload)) = held {
				let _ = released.send((clock.to_kio(at), payload)).await;
			}
		});
		Self {
			negotiated,
			max_payload,
			send,
			received,
			statistics,
			abort,
			closed,
			credit,
		}
	}

	/// Shut the connection down now: send the peer a shutdown, stop reading what it sends, and
	/// report the final statistics, rather than waiting, as dropping does, for a peer that may
	/// never stop sending.
	pub fn abort(self) {
		let _ = self.abort.send(());
	}

	/// What the handshake settled on: each direction's TSBPD latency.
	pub fn negotiated(&self) -> &Negotiated {
		&self.negotiated
	}

	/// The credit the connection's retransmissions draw on, for an egress to cap and share.
	pub fn credit(&self) -> Credit {
		self.credit.clone()
	}

	/// The most a payload should carry to reach the peer, a whole number of TS packets.
	pub fn max_payload(&self) -> usize {
		self.max_payload
	}

	/// Queue `payload` to go out with `at` as its origin time, which the receiver's TSBPD
	/// releases it a latency after.
	#[cfg(any(test, feature = "_sim"))]
	pub async fn send(&mut self, at: Instant, payload: Bytes) -> io::Result<()> {
		self.send
			.send((at, payload))
			.await
			.map_err(|_| io::Error::new(io::ErrorKind::NotConnected, "the SRT connection closed"))
	}

	/// Split the send queue from the disconnect signal, so either can wake a blocked egress.
	/// Keep draining unexpected inbound data until the connection task closes its end.
	pub fn into_egress(mut self) -> (mpsc::Sender<(Instant, Bytes)>, impl Future<Output = ()>) {
		(self.send, async move { while self.received.recv().await.is_some() {} })
	}

	/// The next payload TSBPD releases, with its origin time, or `None` once the connection ends.
	pub async fn recv(&mut self) -> Option<(Instant, Bytes)> {
		self.received.recv().await
	}

	/// Once [`recv`](Self::recv) has ended, whether the peer meant it to: an error unless the
	/// peer shut the connection down.
	pub async fn ended(&mut self) -> io::Result<()> {
		match (&mut self.closed).await {
			Ok(Reason::Shutdown) => Ok(()),
			Ok(reason) => Err(failure(reason)),
			Err(_) => Err(io::Error::new(
				io::ErrorKind::ConnectionAborted,
				"the SRT connection failed",
			)),
		}
	}

	/// The connection's statistics, reported every [`STATISTICS_INTERVAL`] and once more as it ends.
	pub fn statistics(&self) -> watch::Receiver<SocketStatistics> {
		self.statistics.clone()
	}
}

/// `reason` as the I/O error a connection it ended fails with.
fn failure(reason: Reason) -> io::Error {
	let kind = match reason {
		Reason::Refused(_) | Reason::Handshake(_) => io::ErrorKind::ConnectionRefused,
		Reason::Timeout | Reason::PeerIdle => io::ErrorKind::TimedOut,
		_ => io::ErrorKind::ConnectionAborted,
	};
	io::Error::new(kind, reason)
}

/// A connection and what sends its datagrams.
struct Link {
	connection: kodecs_srt::Connection,
	clock: Clock,
	socket: Arc<Socket>,
	/// Charged for each retransmission, or refusing it.
	credit: Credit,
	/// Reused to serialize each datagram.
	buffer: Vec<u8>,
}

impl Link {
	fn new(connection: kodecs_srt::Connection, clock: Clock, socket: Arc<Socket>) -> Self {
		Self {
			connection,
			clock,
			socket,
			credit: Credit::default(),
			buffer: Vec::new(),
		}
	}

	/// Send everything the connection has ready, skipping each retransmission its [`Credit`] can't
	/// cover, which the peer's next loss report or the retransmission timeout offers again.
	///
	/// A repair costs its whole payload: the TS inside may be encrypted by now, so the overhead
	/// can't be told apart.
	async fn flush(&mut self) {
		loop {
			let now = Instant::now();
			let mut transmit = None;
			self.credit.repair(now, |budget| {
				transmit = self
					.connection
					.poll_transmit(self.clock.to_srt(now), budget, 1, &mut self.buffer);
				transmit.map_or(0, |transmit| transmit.retransmitted)
			});
			let Some(transmit) = transmit else { return };
			send(&self.socket, &self.buffer, &transmit).await;
		}
	}

	/// Wait until the connection next has something to do.
	async fn timeout(&self) {
		self.clock.sleep_until(self.connection.poll_timeout()).await;
	}
}

/// Where a connection's task reads its datagrams from.
enum Packets {
	/// A caller's own socket, and a buffer to read into.
	Socket(Arc<Socket>, Vec<u8>),
	/// A listener's socket, through the listener's task, which closes it once the socket is gone.
	Listener {
		packets: mpsc::Receiver<Received>,
		_session: Session,
	},
}

impl Packets {
	/// The next datagram, or `None` once the socket is dead.
	async fn recv(&mut self) -> Option<Received> {
		match self {
			Self::Socket(socket, buffer) => match receive(socket, buffer).await {
				Ok(received) => received,
				Err(err) => {
					tracing::warn!(%err, "an SRT caller's socket failed");
					None
				}
			},
			Self::Listener { packets, .. } => packets.recv().await,
		}
	}
}

/// Tells the listener its connection `id` is over once dropped, and keeps a demuxed port routing
/// the caller to SRT until then.
struct Session {
	id: ConnectionId,
	commands: mpsc::UnboundedSender<Command>,
	_route: Route,
}

impl Drop for Session {
	fn drop(&mut self) {
		let _ = self.commands.send(Command::Remove(self.id));
	}
}

/// Send one datagram. The protocol recovers from a send failure as it would from a lost datagram.
async fn send(socket: &Socket, datagram: &[u8], transmit: &Transmit) {
	if let Err(err) = socket.send_to(datagram, transmit.remote, transmit.local).await {
		tracing::debug!(to = %transmit.remote, %err, "failed to send an SRT packet");
	}
}

/// Receive one datagram, or `None` once a demuxed port is released.
async fn receive(socket: &Socket, buffer: &mut Vec<u8>) -> io::Result<Option<Received>> {
	buffer.resize(MAX_DATAGRAM, 0);
	let received = socket.recv_from(buffer).await?;
	Ok(received.map(|(size, from, local)| Received::new(from, local, &buffer[..size])))
}

/// The task behind a [`Connection`].
struct Task {
	link: Link,
	packets: Packets,
	outgoing: mpsc::Receiver<(Instant, Bytes)>,
	released: mpsc::Sender<(Instant, Bytes)>,
	report: watch::Sender<SocketStatistics>,
	/// Fires when the handle aborts, or fails once the handle is gone without aborting.
	aborted: oneshot::Receiver<()>,
}

impl Task {
	/// Drive the connection until it is over. A payload the handle has no room for waits for room
	/// while the task keeps serving the network and the handle's sends: a handle that stops reading
	/// backs the peer off through flow control rather than stalling the connection.
	///
	/// Returns the payload still waiting for room when the connection ended, with where it goes,
	/// and why it closed.
	async fn run(
		mut self,
	) -> (
		Option<(kodecs_srt::Instant, Bytes)>,
		mpsc::Sender<(Instant, Bytes)>,
		Reason,
	) {
		let clock = self.link.clock;
		// Until the handle drops, which asks the connection to flush and close.
		let mut sending = true;
		// Until the socket dies, after which the connection only releases what already arrived.
		let mut receiving = true;
		// A payload TSBPD released, waiting for room in `released`.
		let mut held = None;
		let mut report = Instant::now().saturating_add(STATISTICS_INTERVAL);
		let reason = loop {
			self.link.connection.handle_timeout(clock.now());
			self.link.flush().await;
			if held.is_none() {
				held = self.link.connection.poll_recv(clock.now());
			}
			if let Some(Event::Closed(reason)) = self.link.connection.poll_event() {
				break reason;
			}
			tokio::select! {
				_ = self.link.timeout() => {}
				_ = clock::sleep_until(report) => {
					self.report();
					report = Instant::now().saturating_add(STATISTICS_INTERVAL);
				}
				permit = self.released.reserve(), if held.is_some() => {
					// The handle may be gone while the connection drains; the data has nowhere to go.
					if let (Ok(permit), Some((at, payload))) = (permit, held.take()) {
						permit.send((clock.to_kio(at), payload));
					}
				}
				received = self.packets.recv(), if receiving => match received {
					Some(received) => self.link.connection.handle(clock.now(), received),
					None => {
						receiving = false;
						self.link.connection.disconnect(clock.now());
					}
				},
				data = self.outgoing.recv(), if sending => match data {
					Some((at, payload)) => {
						// The handle learns that the connection closed once `released` ends.
						if let Err(err) = self.link.connection.send(clock.now(), clock.to_srt(at), payload) {
							tracing::debug!(%err, "dropped an SRT payload");
						}
					}
					None => {
						sending = false;
						self.link.connection.close(clock.now());
					}
				},
				aborted = &mut self.aborted, if !self.aborted.is_terminated() => {
					if aborted.is_ok() {
						self.link.connection.abort(clock.now());
					}
				}
			}
		};
		// Count what the connection did since the last report.
		self.report();
		#[cfg(feature = "_sim")]
		crate::sim::ended(&self.report.borrow());
		(held, self.released, reason)
	}

	fn report(&self) {
		self.report
			.send_replace(self.link.connection.stats(self.link.clock.now()));
	}
}

/// A handshake waiting for [`Server`](crate::Server) to accept or reject it.
///
/// Dropping it unanswered refuses the handshake with libsrt's `PEER` reason.
pub(crate) struct Incoming {
	remote: SocketAddr,
	stream_id: Option<String>,
	/// Taken by the answer, so the handshake is answered at most once.
	request: Option<kodecs_srt::Incoming>,
	commands: mpsc::UnboundedSender<Command>,
}

/// Where an accepted handshake delivers its connection, or why the listener refused it.
type Opened = oneshot::Sender<Result<Connection, RejectReason>>;

/// What a [`ListenerTask`] is asked to do. Each caller asks for at most an answer and a removal.
enum Command {
	/// Open the caller's connection, under the encryption given.
	Accept(kodecs_srt::Incoming, Option<Encryption>, Opened),
	Reject(kodecs_srt::Incoming, RejectReason),
	/// Forget a connection that is over.
	Remove(ConnectionId),
}

impl Incoming {
	/// The caller's address.
	pub fn remote(&self) -> SocketAddr {
		self.remote
	}

	/// The stream id the caller sent, if any.
	pub fn stream_id(&self) -> Option<&str> {
		self.stream_id.as_deref()
	}

	/// Accept the handshake, under `encryption` when given, resolving once the connection is
	/// open, or with the reason the listener refused the caller instead, such as encryption that
	/// does not match.
	pub async fn accept(mut self, encryption: Option<Encryption>) -> io::Result<Result<Connection, RejectReason>> {
		let (opened, connection) = oneshot::channel();
		self.answer(|request| Command::Accept(request, encryption, opened))?;
		connection
			.await
			.map_err(|_| io::Error::new(io::ErrorKind::NotConnected, "the SRT handshake ended before opening"))
	}

	/// Reject the handshake for `reason`, which the listener sends the caller.
	pub fn reject(mut self, reason: RejectReason) -> io::Result<()> {
		self.answer(|request| Command::Reject(request, reason))
	}

	fn answer(&mut self, command: impl FnOnce(kodecs_srt::Incoming) -> Command) -> io::Result<()> {
		self.request
			.take()
			.and_then(|request| self.commands.send(command(request)).ok())
			.ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "the SRT listener closed"))
	}
}

impl Drop for Incoming {
	fn drop(&mut self) {
		// Fails once answered.
		let _ = self.answer(|request| Command::Reject(request, CoreRejectReason::Peer.into()));
	}
}

/// An SRT listener on one UDP port, yielding each handshake as an [`Incoming`].
///
/// Its task outlives it while any connection it opened, or handshake it yielded, is still
/// around, so dropping the listener stops only new handshakes.
pub(crate) struct Listener {
	requests: mpsc::Receiver<Incoming>,
	local_addr: SocketAddr,
	/// Keeps the task running.
	_commands: mpsc::UnboundedSender<Command>,
}

impl Listener {
	/// Bind `addr` on `network` and start listening, with `config` for every connection.
	pub async fn bind(network: &Network, addr: SocketAddr, config: Config) -> io::Result<Self> {
		Self::start(network.bind(addr).await?, config)
	}

	/// Listen on the SRT share of a demuxed port, with `config` for every connection, on the
	/// current tokio runtime.
	#[cfg(feature = "demux")]
	pub fn feed(srt: moq_tokio::quic::demux::Srt, config: Config) -> io::Result<Self> {
		// Its task runs on the caller's runtime, which a synchronous constructor can't assume.
		udp::spawnable()?;
		Self::start(Socket::Fed(srt), config)
	}

	fn start(socket: Socket, config: Config) -> io::Result<Self> {
		let local_addr = socket.local_addr()?;
		let (requests_tx, requests) = mpsc::channel(REQUEST_QUEUE);
		let (commands_tx, commands) = mpsc::unbounded_channel();
		let clock = Clock::start();
		let task = ListenerTask {
			listener: kodecs_srt::Listener::new(clock.now(), &config, &mut rand::rng()),
			clock,
			socket: Arc::new(socket),
			requests: requests_tx,
			commands_tx: commands_tx.downgrade(),
			commands,
			open: HashMap::new(),
		};
		udp::spawn(task.run());
		Ok(Self {
			requests,
			local_addr,
			_commands: commands_tx,
		})
	}

	/// The bound address, with any `:0` port resolved.
	pub fn local_addr(&self) -> SocketAddr {
		self.local_addr
	}

	/// The next handshake, or `None` once a demuxed port is released.
	pub async fn accept(&mut self) -> Option<Incoming> {
		self.requests.recv().await
	}
}

/// The task behind a [`Listener`].
struct ListenerTask {
	listener: kodecs_srt::Listener,
	clock: Clock,
	socket: Arc<Socket>,
	requests: mpsc::Sender<Incoming>,
	/// Cloned into each [`Incoming`] and [`Session`]. Weak, so `commands` ends once nothing can use
	/// the listener any more: its owner, every handshake it yielded, and every connection it opened
	/// are gone.
	commands_tx: mpsc::WeakUnboundedSender<Command>,
	commands: mpsc::UnboundedReceiver<Command>,
	/// Each open connection's datagram queue.
	open: HashMap<ConnectionId, mpsc::Sender<Received>>,
}

impl ListenerTask {
	async fn run(mut self) {
		let mut incoming = Vec::new();
		let mut outgoing = Vec::new();
		loop {
			while let Some(transmit) = self.listener.poll_transmit(&mut outgoing) {
				send(&self.socket, &outgoing, &transmit).await;
			}
			tokio::select! {
				biased;
				command = self.commands.recv() => match command {
					Some(command) => self.command(command).await,
					None => break,
				},
				// Ahead of the socket, so sustained traffic can't starve it.
				_ = self.clock.sleep_until(self.listener.poll_timeout()) => {
					self.listener.handle_timeout(self.clock.now());
				}
				received = receive(&self.socket, &mut incoming) => match received {
					Ok(Some(received)) => self.handle(received),
					// The demuxed port is gone, and every session on it.
					Ok(None) => break,
					// Such as Windows reporting that some caller's port closed.
					Err(err) => tracing::debug!(%err, "failed to receive an SRT packet"),
				},
			}
		}
	}

	/// Pass a datagram to its connection, or a new caller to the [`Listener`].
	fn handle(&mut self, received: Received) {
		match self.listener.handle(self.clock.now(), received) {
			Some(ListenerEvent::Connection(id, received)) => {
				if let Some(packets) = self.open.get(&id) {
					// A full queue drops the datagram, as a congested network would.
					let _ = packets.try_send(received);
				}
			}
			Some(ListenerEvent::Incoming(request)) => {
				let Some(commands) = self.commands_tx.upgrade() else {
					return self.listener.ignore(request);
				};
				let incoming = Incoming {
					remote: request.remote(),
					stream_id: request.stream_id().map(str::to_owned),
					request: Some(request),
					commands,
				};
				// A full queue, or a dropped listener: forget the handshake without a verdict, so
				// the caller's next conclusion asks again.
				if let Err(err) = self.requests.try_send(incoming)
					&& let Some(request) = err.into_inner().request.take()
				{
					self.listener.ignore(request);
				}
			}
			_ => {}
		}
	}

	async fn command(&mut self, command: Command) {
		match command {
			Command::Accept(request, encryption, opened) => self.accept(request, encryption, opened).await,
			Command::Reject(request, reason) => self.listener.reject(request, reason),
			Command::Remove(id) => {
				self.open.remove(&id);
				self.listener.remove(id);
			}
		}
	}

	async fn accept(&mut self, request: kodecs_srt::Incoming, encryption: Option<Encryption>, opened: Opened) {
		// Nobody is left to take the connection.
		let Some(commands) = self.commands_tx.upgrade() else {
			return self.listener.reject(request, CoreRejectReason::Peer.into());
		};
		let remote = request.remote();
		let (id, connection) = match self.listener.accept(self.clock.now(), request, encryption) {
			Ok(accepted) => accepted,
			Err(AcceptError::Refused(reason)) => {
				let _ = opened.send(Err(reason));
				return;
			}
			// The caller gave up first, which dropping `opened` reports.
			Err(_) => return,
		};
		let session = Session {
			id,
			commands,
			// Before answering, so nothing the caller sends after the answer reaches another
			// stack on a demuxed port.
			_route: self.socket.route(remote),
		};
		let mut link = Link::new(connection, self.clock, self.socket.clone());
		// Answer before handing the connection over, so the caller connects even if the acceptor
		// aborts at once.
		link.flush().await;
		let Some(Event::Connected(negotiated)) = link.connection.poll_event() else {
			unreachable!("an accepted connection starts connected");
		};
		let (packets_tx, packets) = mpsc::channel(PACKET_QUEUE);
		self.open.insert(id, packets_tx);
		let connection = Connection::spawn(
			link,
			negotiated,
			Packets::Listener {
				packets,
				_session: session,
			},
		);
		// If the acceptor gave up, dropping the connection closes it.
		let _ = opened.send(Ok(connection));
	}
}

/// Make the call `dial` describes from `network` as `config` says, resolving once the handshake
/// completes or failing after kodecs-srt's connect timeout.
///
/// A refusal fails with [`io::ErrorKind::ConnectionRefused`] around the [`Reason`].
pub(crate) async fn call(network: &Network, dial: Dial, config: Config) -> io::Result<Connection> {
	let socket = Arc::new(network.bind_caller(dial.remote).await?);
	let (link, negotiated) = connect(socket.clone(), dial, config).await?;
	Ok(Connection::spawn(link, negotiated, Packets::Socket(socket, Vec::new())))
}

/// Run a caller's handshake from `socket`.
async fn connect(socket: Arc<Socket>, dial: Dial, config: Config) -> io::Result<(Link, Negotiated)> {
	let clock = Clock::start();
	let connection = kodecs_srt::Connection::dial(clock.now(), dial, &config, &mut rand::rng());
	let mut link = Link::new(connection, clock, socket);
	let mut buffer = Vec::new();
	loop {
		link.connection.handle_timeout(clock.now());
		link.flush().await;
		match link.connection.poll_event() {
			Some(Event::Connected(negotiated)) => return Ok((link, negotiated)),
			Some(Event::Closed(reason)) => return Err(failure(reason)),
			_ => {}
		}
		tokio::select! {
			_ = link.timeout() => {}
			received = receive(&link.socket, &mut buffer) => match received {
				Ok(Some(received)) => link.connection.handle(clock.now(), received),
				Ok(None) => return Err(io::ErrorKind::NotConnected.into()),
				// Windows reports a port not open yet, which the next attempt may find open.
				Err(err) if err.kind() == io::ErrorKind::ConnectionReset => {}
				Err(err) => return Err(err),
			},
		}
	}
}

#[cfg(test)]
mod test;

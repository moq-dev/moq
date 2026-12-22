//! The driver for [`kodecs_srt`]'s sans-io state machines.
//!
//! A [`Listener`] reads a UDP socket, or its share of a port demuxed beside QUIC, and feeds the
//! datagrams to a [`MultiplexListener`]. It hands each handshake to [`Server`](crate::Server) as an [`Incoming`] and forwards
//! each open connection's datagrams to its own task. [`call`] dials a listener from a
//! socket of its own. A [`Connection`] is the handle to a task driving one [`DuplexConnection`].

use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use kio::clock::{self, Instant};
use kodecs_srt::access::RejectReason;
use kodecs_srt::caller::{ConclusionStep, Connect, InductionStep};
use kodecs_srt::connection::{self, Close, ConnectionSettings, DuplexConnection};
use kodecs_srt::listener::{
	AccessControlRequest, AccessControlResponse, Action, Input, MultiplexListener, NextInputContext, SessionId,
};
use kodecs_srt::options::{OptionsError, SocketOptions, StreamId};
use kodecs_srt::packet::{Packet, ReceivePacketResult};
use kodecs_srt::settings::{ConnInitSettings, KeySettings};
use kodecs_srt::statistics::SocketStatistics;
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

/// How often the caller repeats its handshake, as libsrt.
const HANDSHAKE_RETRY: Duration = Duration::from_millis(100);

/// The largest UDP payload, so no datagram is ever truncated into a different packet.
const MAX_DATAGRAM: usize = 65_535;

/// How long a caller's handshake may take, as libsrt's default `SRTO_CONNTIMEO`.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);

/// The IPv4, UDP and SRT header bytes kodecs-srt counts on every data packet beside its payload.
const DATA_HEADERS: usize = 20 + 8 + 16;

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
}

/// The handle to a task driving one open SRT connection.
///
/// Dropping it closes the connection once what was sent has been delivered or given up on.
pub(crate) struct Connection {
	settings: ConnectionSettings,
	max_payload: usize,
	send: mpsc::Sender<(Instant, Bytes)>,
	received: mpsc::Receiver<(Instant, Bytes)>,
	statistics: watch::Receiver<SocketStatistics>,
	/// Ends the connection at once instead of draining it; see [`abort`](Self::abort).
	abort: oneshot::Sender<()>,
	/// Why the connection closed, sent before `received` ends; see [`ended`](Self::ended).
	closed: oneshot::Receiver<Close>,
	/// What the connection's retransmissions draw on, uncapped by default.
	credit: Credit,
}

impl Connection {
	/// Drive `connection` on its own task, answering from `local` until the peer reaches another
	/// local address.
	fn spawn(
		connection: connection::Connection,
		clock: Clock,
		socket: Arc<Socket>,
		local: Option<IpAddr>,
		packets: Packets,
	) -> Self {
		let settings = connection.settings.clone();
		let max_payload = socket.max_payload();
		let (send, outgoing) = mpsc::channel(DATA_QUEUE);
		let (released, received) = mpsc::channel(DATA_QUEUE);
		let (report, statistics) = watch::channel(SocketStatistics::default());
		let (abort, aborted) = oneshot::channel();
		let (close, closed) = oneshot::channel();
		let credit = Credit::default();
		let task = Task {
			connection: DuplexConnection::new(connection),
			credit: credit.clone(),
			clock,
			socket,
			buffer: Vec::new(),
			local,
			packets,
			outgoing,
			released,
			report,
			aborted,
		};
		udp::spawn(async move {
			let (held, released, cause) = task.run().await;
			if let Some(cause) = cause {
				let _ = close.send(cause);
			}
			// The connection is over and has let go of its socket, the network and the handle's
			// sends, so the last payload waits only for the handle to take it or drop.
			if let Some((at, payload)) = held {
				let _ = released.send((clock.to_kio(at), payload)).await;
			}
		});
		Self {
			settings,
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

	/// What the handshake settled on, including each direction's TSBPD latency.
	pub fn settings(&self) -> &ConnectionSettings {
		&self.settings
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
	#[cfg(test)]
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
		let (kind, reason) = match (&mut self.closed).await {
			Ok(Close::Shutdown) => return Ok(()),
			Ok(Close::PeerIdle) => (io::ErrorKind::TimedOut, "the SRT peer went silent"),
			_ => (io::ErrorKind::ConnectionAborted, "the SRT connection failed"),
		};
		Err(io::Error::new(kind, reason))
	}

	/// The connection's statistics, reported every statistics interval and once more as it ends.
	pub fn statistics(&self) -> watch::Receiver<SocketStatistics> {
		self.statistics.clone()
	}
}

/// Where a connection's task reads its datagrams from.
enum Packets {
	/// A caller's own socket, and a buffer to read into.
	Socket(Arc<Socket>, Vec<u8>),
	/// A listener's socket, through the listener's task, which closes it to end the connection.
	Listener {
		packets: mpsc::Receiver<Delegated>,
		/// Keeps a demuxed port routing the caller to SRT until the connection ends.
		_route: Route,
	},
}

/// A datagram the listener hands an open connection, with the local address it arrived on
/// where a demuxed port reports it.
type Delegated = (Packet, SocketAddr, Option<IpAddr>);

impl Packets {
	/// The next datagram, with its local address where known, or `None` once the listener drops
	/// the connection.
	async fn recv(&mut self) -> Option<(ReceivePacketResult, Option<IpAddr>)> {
		match self {
			Self::Socket(socket, buffer) => receive(socket, buffer).await,
			Self::Listener { packets, .. } => {
				let (packet, from, local) = packets.recv().await?;
				Some((Ok((packet, from)), local))
			}
		}
	}
}

/// Send one packet, from `local` where given. The protocol recovers from a send failure as it
/// would from a lost datagram.
async fn send(
	socket: &Socket,
	buffer: &mut Vec<u8>,
	(packet, to): &(Packet, SocketAddr),
	local: Option<IpAddr>,
) -> io::Result<()> {
	buffer.clear();
	packet.serialize(buffer);
	let sent = socket.send_to(buffer, *to, local).await;
	if let Err(err) = &sent {
		tracing::debug!(%to, %err, "failed to send an SRT packet");
	}
	sent
}

/// Options kodecs-srt refuses, such as a latency past the handshake's 16-bit field.
fn invalid_options(err: OptionsError) -> io::Error {
	io::Error::new(io::ErrorKind::InvalidInput, err)
}

/// Receive and parse one datagram, with the local address it arrived on where known, or `None`
/// once a demuxed port is released.
async fn receive(socket: &Socket, buffer: &mut Vec<u8>) -> Option<(ReceivePacketResult, Option<IpAddr>)> {
	buffer.resize(MAX_DATAGRAM, 0);
	let (size, from, local) = match socket.recv_from(buffer).await {
		Ok(received) => received?,
		Err(err) => return Some((Err(err.into()), None)),
	};
	// A handshake's addresses are laid out by the family its sender reached us over.
	let packet = Packet::parse(&mut &buffer[..size], from.is_ipv6());
	Some((packet.map(|packet| (packet, from)).map_err(Into::into), local))
}

/// The task behind a [`Connection`].
struct Task {
	connection: DuplexConnection,
	/// Charged for each retransmission, or refusing it.
	credit: Credit,
	clock: Clock,
	socket: Arc<Socket>,
	/// Reused to serialize each packet.
	buffer: Vec<u8>,
	/// The local address the peer last reached, which a demuxed wildcard port answers from.
	local: Option<IpAddr>,
	packets: Packets,
	outgoing: mpsc::Receiver<(Instant, Bytes)>,
	released: mpsc::Sender<(Instant, Bytes)>,
	report: watch::Sender<SocketStatistics>,
	/// Fires when the handle aborts, or fails once the handle is gone without aborting.
	aborted: oneshot::Receiver<()>,
}

impl Task {
	/// Drive the connection as [`DuplexConnection::handle_input`] does, except that a payload
	/// the handle has no room for waits for room while the task keeps serving the network and
	/// the handle's sends: a handle that stops reading backs the peer off through flow control
	/// rather than stalling the connection.
	///
	/// Returns the payload still waiting for room when the connection ended, with where it goes,
	/// and why it closed, or `None` if the listener dropped it first.
	async fn run(
		mut self,
	) -> (
		Option<(kodecs_srt::Instant, Bytes)>,
		mpsc::Sender<(Instant, Bytes)>,
		Option<Close>,
	) {
		// Until the handle drops, which asks the connection to flush and close.
		let mut sending = true;
		// A payload TSBPD released, waiting for room in `released`.
		let mut held = None;
		let mut abort = false;
		loop {
			let now = self.clock.now();
			if self.connection.should_close(now) {
				break;
			}
			if self.connection.should_update_statistics(now) {
				self.connection.update_statistics(now);
				self.report.send_replace(self.connection.statistics().clone());
				continue;
			}
			if let Some(packet) = self.next_packet(now) {
				let _ = send(&self.socket, &mut self.buffer, &packet, self.local).await;
				continue;
			}
			if held.is_none() {
				held = self.connection.next_data(now);
			}
			let wait = self
				.connection
				.next_timer(now, held.is_none())
				.saturating_duration_since(now);
			tokio::select! {
				_ = clock::sleep(wait) => {}
				permit = self.released.reserve(), if held.is_some() => {
					// The handle may be gone while the connection drains; the data has nowhere to go.
					if let (Ok(permit), Some((at, payload))) = (permit, held.take()) {
						permit.send((self.clock.to_kio(at), payload));
					}
				}
				packet = self.packets.recv() => match packet {
					Some((packet, local)) => {
						self.local = local.or(self.local);
						self.connection.handle_packet_input(self.clock.now(), packet);
					}
					None => break,
				},
				data = self.outgoing.recv(), if sending => {
					sending = data.is_some();
					let data = data.map(|(at, payload)| (self.clock.to_srt(at), payload));
					self.connection.handle_data_input(self.clock.now(), data);
				}
				aborted = &mut self.aborted, if !self.aborted.is_terminated() => {
					if aborted.is_ok() {
						abort = true;
					}
				}
			}
			if abort {
				self.abort().await;
				break;
			}
		}
		// The connection reports on an interval, so count what it did since the last one.
		self.report.send_replace(self.connection.statistics().clone());
		#[cfg(feature = "_sim")]
		crate::sim::ended(self.connection.statistics());
		(held, self.released, self.connection.close_cause())
	}

	/// The next packet to send, skipping each retransmission the connection's [`Credit`] can't
	/// cover, which the peer's next loss report or the retransmission timeout offers again.
	///
	/// A repair costs its whole payload: the TS inside may be encrypted by now, so the overhead
	/// can't be told apart.
	fn next_packet(&mut self, now: kodecs_srt::Instant) -> Option<(Packet, SocketAddr)> {
		let at = self.clock.to_kio(now);
		self.connection.next_packet_with(now, |repair| {
			self.credit
				.repair(repair.wire_size().saturating_sub(DATA_HEADERS) as u64, at)
		})
	}

	/// Send the peer a shutdown and stop. kodecs-srt has no public abort, and its idle timeout
	/// is the public way to queue a shutdown and stop taking the peer's packets.
	async fn abort(&mut self) {
		let now = self.clock.now();
		self.connection.on_peer_idle_timeout(now);
		while let Some(packet) = self.next_packet(now) {
			let _ = send(&self.socket, &mut self.buffer, &packet, self.local).await;
		}
	}
}

/// A handshake waiting for [`Server`](crate::Server) to accept or reject it.
///
/// Dropping it unanswered refuses the handshake with libsrt's `PEER` reason.
pub(crate) struct Incoming {
	/// Which of its address's handshakes this is: kodecs-srt applies no answer to a later one.
	session: SessionId,
	/// The local address it arrived on, where a demuxed port reports it.
	local: Option<IpAddr>,
	request: AccessControlRequest,
	/// Taken by the answer, so the handshake is answered at most once.
	responses: Option<mpsc::UnboundedSender<Response>>,
}

/// Where an accepted handshake delivers its connection, or why the listener refused it.
type Opened = oneshot::Sender<Result<Connection, RejectReason>>;

/// An answer to an [`Incoming`], and where to deliver its connection if it opens.
struct Response {
	session: SessionId,
	local: Option<IpAddr>,
	answer: AccessControlResponse,
	accepted: Option<Opened>,
}

impl Incoming {
	/// The caller's address.
	pub fn remote(&self) -> SocketAddr {
		self.request.remote
	}

	/// The stream id the caller sent, if any.
	pub fn stream_id(&self) -> Option<&str> {
		self.request.stream_id.as_deref().map(String::as_str)
	}

	/// Accept the handshake, encrypting with `keys` when given, resolving once the connection is
	/// open, or with the reason the listener refused the caller instead, such as encryption that
	/// does not match `keys`.
	pub async fn accept(mut self, keys: Option<KeySettings>) -> io::Result<Result<Connection, RejectReason>> {
		let (accepted, connection) = oneshot::channel();
		self.answer(AccessControlResponse::Accepted(keys), Some(accepted))?;
		connection
			.await
			.map_err(|_| io::Error::new(io::ErrorKind::NotConnected, "the SRT handshake ended before opening"))
	}

	/// Reject the handshake for `reason`, which the listener sends the caller.
	pub fn reject(mut self, reason: RejectReason) -> io::Result<()> {
		self.answer(AccessControlResponse::Rejected(reason), None)
	}

	fn answer(&mut self, answer: AccessControlResponse, accepted: Option<Opened>) -> io::Result<()> {
		let response = Response {
			session: self.session,
			local: self.local,
			answer,
			accepted,
		};
		self.responses
			.take()
			.and_then(|responses| responses.send(response).ok())
			.ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "the SRT listener closed"))
	}
}

impl Drop for Incoming {
	fn drop(&mut self) {
		if self.responses.is_some() {
			let _ = self.answer(AccessControlResponse::Dropped, None);
		}
	}
}

/// An SRT listener on one UDP port, yielding each handshake as an [`Incoming`].
///
/// Its task outlives it while any connection it opened, or handshake it yielded, is still
/// around, so dropping the listener stops only new handshakes.
pub(crate) struct Listener {
	requests: mpsc::Receiver<Incoming>,
	local_addr: SocketAddr,
}

impl Listener {
	/// Bind `addr` on `network` and start listening, with `options` for every connection.
	pub async fn bind(network: &Network, addr: SocketAddr, options: SocketOptions) -> io::Result<Self> {
		let settings = ConnInitSettings::try_from(options).map_err(invalid_options)?;
		Self::start(network.bind(addr).await?, settings)
	}

	/// Listen on the SRT share of a demuxed port, with `options` for every connection, on the
	/// current tokio runtime.
	#[cfg(feature = "demux")]
	pub fn feed(srt: moq_tokio::quic::demux::Srt, options: SocketOptions) -> io::Result<Self> {
		let settings = ConnInitSettings::try_from(options).map_err(invalid_options)?;
		// Its task runs on the caller's runtime, which a synchronous constructor can't assume.
		tokio::runtime::Handle::try_current().map_err(io::Error::other)?;
		Self::start(Socket::Fed(srt), settings)
	}

	fn start(socket: Socket, settings: ConnInitSettings) -> io::Result<Self> {
		let local_addr = socket.local_addr()?;
		let (requests_tx, requests) = mpsc::channel(REQUEST_QUEUE);
		let (responses_tx, responses) = mpsc::unbounded_channel();
		let clock = Clock::start();
		let task = ListenerTask {
			listener: MultiplexListener::new(clock.now(), local_addr, settings, &mut rand::rng()),
			clock,
			socket: Arc::new(socket),
			requests: requests_tx,
			responses_tx,
			responses,
			open: HashMap::new(),
		};
		udp::spawn(task.run());
		Ok(Self { requests, local_addr })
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
	listener: MultiplexListener,
	clock: Clock,
	socket: Arc<Socket>,
	requests: mpsc::Sender<Incoming>,
	/// Cloned into each [`Incoming`]; unbounded because each holds one answer at most.
	responses_tx: mpsc::UnboundedSender<Response>,
	responses: mpsc::UnboundedReceiver<Response>,
	/// Each open connection's datagram queue.
	open: HashMap<SessionId, mpsc::Sender<Delegated>>,
}

impl ListenerTask {
	async fn run(mut self) {
		let mut buffer = Vec::new();
		let mut out = Vec::new();
		let mut input = Input::Timer;
		// Where an acceptance in `input` delivers its connection: the listener opens it, or
		// refuses it, in answer to that input alone.
		let mut accepted = None;
		// The local address `input` arrived on, or its handshake did, which its answer leaves from.
		let mut local = None;
		loop {
			let action = self.listener.handle_input(self.clock.now(), input);
			let opening: Option<(SessionId, Opened)> = accepted.take();
			let next = NextInputContext::for_action(&action);
			let result = match action {
				Action::SendPacket(packet) => send(&self.socket, &mut out, &packet, local).await.map_err(drop),
				Action::RequestAccess(session, request) => {
					let incoming = Incoming {
						session,
						local,
						request,
						responses: Some(self.responses_tx.clone()),
					};
					match self.requests.try_send(incoming) {
						Ok(()) => Ok(()),
						// A full queue, or a dropped listener: forget the handshake without a
						// verdict, so the caller's next conclusion asks again.
						Err(err) => {
							let mut incoming = err.into_inner();
							incoming.responses = None;
							Err(())
						}
					}
				}
				Action::RejectConnection(session, reason, packet) => {
					if let Some((_, accepted)) = opening.filter(|(accepted, _)| *accepted == session) {
						let _ = accepted.send(Err(reason));
					}
					send(&self.socket, &mut out, &packet, local).await.map_err(drop)
				}
				Action::OpenConnection(session, opened) => {
					let (packet, connection) = *opened;
					// Before answering, so nothing the caller sends after the answer reaches another
					// stack on a demuxed port.
					let route = self.socket.route(connection.settings.remote);
					// Conclude before the connection can send anything the caller isn't ready for.
					if let Some(packet) = packet {
						let _ = send(&self.socket, &mut out, &packet, local).await;
					}
					let (packets, queue) = mpsc::channel(PACKET_QUEUE);
					let connection = Connection::spawn(
						connection,
						self.clock,
						self.socket.clone(),
						local,
						Packets::Listener {
							packets: queue,
							_route: route,
						},
					);
					// If the acceptor gave up, dropping the connection closes it.
					if let Some((_, accepted)) = opening.filter(|(accepted, _)| *accepted == session) {
						let _ = accepted.send(Ok(connection));
					}
					self.open.insert(session, packets);
					Ok(())
				}
				Action::DelegatePacket(session, packet) => match self.open.get(&session) {
					Some(packets) if !packets.is_closed() => {
						// A full queue drops the datagram, as a congested network would.
						let (packet, from) = packet;
						let _ = packets.try_send((packet, from, local));
						Ok(())
					}
					// The connection ended; the listener drops its session.
					_ => Err(()),
				},
				Action::DropConnection(session) => {
					self.open.remove(&session);
					Ok(())
				}
				Action::UpdateStatistics(_) => Ok(()),
				Action::WaitForInput => {
					if self.idle() {
						break;
					}
					let deadline = self.listener.next_timer(self.clock.now());
					input = tokio::select! {
						biased;
						// kodecs-srt applies no answer that outlived its handshake.
						Some(response) = self.responses.recv() => {
							local = response.local;
							accepted = response.accepted.map(|accepted| (response.session, accepted));
							Input::AccessResponse(Some((response.session, response.answer)))
						}
						// Ahead of the socket, so sustained traffic can't starve it.
						_ = clock::sleep_until(self.clock.to_kio(deadline)) => {
							self.open.retain(|_, packets| !packets.is_closed());
							local = None;
							Input::Timer
						}
						received = receive(&self.socket, &mut buffer) => match received {
							Some((packet, at)) => {
								local = at;
								Input::Packet(packet)
							}
							// The demuxed port is gone, and every session on it.
							None => break,
						},
					};
					continue;
				}
				Action::Close => break,
			};
			input = next.input_from(result);
		}
	}

	/// Whether nothing can use the listener any more: its owner, every handshake it yielded,
	/// and every connection it opened are gone.
	fn idle(&self) -> bool {
		self.requests.is_closed()
			// Only the task's own sender remains, so no `Incoming` is still out there to answer,
			// and checking the queue after that sees every answer they sent.
			&& self.responses_tx.strong_count() == 1
			&& self.responses.is_empty()
			&& self.open.values().all(|packets| packets.is_closed())
	}
}

/// Dial the SRT listener at `remote` from `network` with `stream_id`, as `options` says, resolving once the
/// handshake completes or failing after the connect timeout.
///
/// A rejection fails with [`io::ErrorKind::ConnectionRefused`] around the
/// [`ConnectionReject`](kodecs_srt::caller::ConnectionReject).
pub(crate) async fn call(
	network: &Network,
	remote: SocketAddr,
	stream_id: Option<StreamId>,
	options: SocketOptions,
) -> io::Result<Connection> {
	let (connection, clock, socket) = connect(network, remote, stream_id, options).await?;
	Ok(Connection::spawn(
		connection,
		clock,
		socket.clone(),
		None,
		Packets::Socket(socket, Vec::new()),
	))
}

async fn connect(
	network: &Network,
	remote: SocketAddr,
	stream_id: Option<StreamId>,
	options: SocketOptions,
) -> io::Result<(connection::Connection, Clock, Arc<Socket>)> {
	let socket = Arc::new(network.bind_caller(remote).await?);
	let (connection, clock) = handshake(&socket, remote, stream_id, options).await?;
	Ok((connection, clock, socket))
}

/// Run a caller's handshake with `remote` from `socket`.
async fn handshake(
	socket: &Socket,
	remote: SocketAddr,
	stream_id: Option<StreamId>,
	options: SocketOptions,
) -> io::Result<(connection::Connection, Clock)> {
	let local = socket.local_addr()?;
	let settings = ConnInitSettings::try_from(options).map_err(invalid_options)?;
	let clock = Clock::start();
	let connect = Connect::new(remote, local.ip(), settings, stream_id, &mut rand::rng());

	let handshake = async {
		let mut buffer = Vec::new();
		let mut out = Vec::new();
		let (mut induction, packet) = connect.start();
		let _ = send(socket, &mut out, &packet, None).await;
		let mut tick = Instant::now().saturating_add(HANDSHAKE_RETRY);
		let mut conclusion = loop {
			tokio::select! {
				_ = clock::sleep_until(tick) => {
					tick = Instant::now().saturating_add(HANDSHAKE_RETRY);
					let _ = send(socket, &mut out, &induction.retransmit(), None).await;
				}
				Some((packet, _)) = receive(socket, &mut buffer) => match induction.handle_packet(packet, clock.now()) {
					InductionStep::Concluding(next, packet) => {
						let _ = send(socket, &mut out, &packet, None).await;
						break next;
					}
					InductionStep::Pending(next) => induction = next,
					InductionStep::NotHandled(next, err) => {
						tracing::debug!(%remote, %err, "ignored an SRT handshake packet");
						induction = next;
					}
					InductionStep::Failure(err) => return Err(err),
				},
			}
		};
		tick = Instant::now().saturating_add(HANDSHAKE_RETRY);
		loop {
			tokio::select! {
				_ = clock::sleep_until(tick) => {
					tick = Instant::now().saturating_add(HANDSHAKE_RETRY);
					let _ = send(socket, &mut out, &conclusion.retransmit(clock.now()), None).await;
				}
				Some((packet, _)) = receive(socket, &mut buffer) => match conclusion.handle_packet(packet, clock.now()) {
					ConclusionStep::Connected(connection) => return Ok(connection),
					ConclusionStep::Rejected(reject) => {
						return Err(io::Error::new(io::ErrorKind::ConnectionRefused, reject));
					}
					ConclusionStep::Pending(next) => conclusion = next,
					ConclusionStep::NotHandled(next, err) => {
						tracing::debug!(%remote, %err, "ignored an SRT handshake packet");
						conclusion = next;
					}
					ConclusionStep::Failure(err) => return Err(err),
				},
			}
		}
	};
	let connection = clock::timeout(CONNECT_TIMEOUT, handshake)
		.await
		.map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "the SRT handshake timed out"))??;
	Ok((connection, clock))
}

#[cfg(test)]
mod test;

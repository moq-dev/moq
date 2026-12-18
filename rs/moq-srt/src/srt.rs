//! The tokio driver for [`kodecs_srt`]'s sans-io state machines.
//!
//! A [`Listener`] owns one UDP socket, or its share of a port demuxed beside QUIC, and
//! multiplexes every connection on it: its task feeds the datagrams to a [`MultiplexListener`],
//! hands each handshake to [`Server`](crate::Server) as an [`Incoming`], and forwards an open
//! connection's datagrams to that connection's own task. [`call`] dials a listener from a socket
//! of its own. Either way, a [`Connection`] is the handle to a task driving one
//! [`DuplexConnection`].

use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use kio::clock::{self, Instant};
use kodecs_srt::access::RejectReason;
use kodecs_srt::caller::{ConclusionStep, Connect, InductionStep};
use kodecs_srt::connection::{self, ConnectionSettings, DuplexConnection};
use kodecs_srt::listener::{
	AccessControlRequest, AccessControlResponse, Action, Input, MultiplexListener, NextInputContext, SessionId,
};
use kodecs_srt::options::{OptionsError, SocketOptions, StreamId};
use kodecs_srt::packet::{Packet, ReceivePacketResult};
use kodecs_srt::settings::{ConnInitSettings, KeySettings};
use kodecs_srt::statistics::SocketStatistics;
use moq_tokio::quic::demux::{Datagram, Pin, Srt, Transmit};
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, oneshot, watch};

/// Payloads queued each way between a [`Connection`] and its task.
const DATA_QUEUE: usize = 128;

/// Datagrams the listener queues for one connection's task before dropping the rest, as the
/// network would: retransmission recovers them, and the listener never waits on one connection.
const PACKET_QUEUE: usize = 1024;

/// Handshakes waiting on [`Server::accept`](crate::Server::accept); past this, a new one is
/// dropped and its caller retries.
const REQUEST_QUEUE: usize = 64;

/// How often the listener expires sessions and the caller repeats its handshake, as libsrt.
const TICK: Duration = Duration::from_millis(100);

/// The largest UDP payload, so no datagram is ever truncated into a different packet.
const MAX_DATAGRAM: usize = 65_535;

/// How long a caller's handshake may take, as libsrt's default `SRTO_CONNTIMEO`.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);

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
	send: mpsc::Sender<(Instant, Bytes)>,
	received: mpsc::Receiver<(Instant, Bytes)>,
	statistics: watch::Receiver<SocketStatistics>,
	/// Ends the connection at once instead of draining it; see [`abort`](Self::abort).
	abort: oneshot::Sender<()>,
}

impl Connection {
	/// Drive `connection` on its own task, answering from `local` until the caller reaches
	/// another local address.
	fn spawn(
		connection: connection::Connection,
		clock: Clock,
		socket: Socket,
		local: Option<IpAddr>,
		packets: Packets,
	) -> Self {
		let settings = connection.settings.clone();
		let (send, outgoing) = mpsc::channel(DATA_QUEUE);
		let (released, received) = mpsc::channel(DATA_QUEUE);
		let (report, statistics) = watch::channel(SocketStatistics::default());
		let (abort, aborted) = oneshot::channel();
		let task = Task {
			connection: DuplexConnection::new(connection),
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
		tokio::spawn(async move {
			let (held, released) = task.run().await;
			// The connection is over and has let go of its socket, the network and the handle's
			// sends, so the last payload waits only for the handle to take it or drop.
			if let Some((at, payload)) = held {
				let _ = released.send((clock.to_kio(at), payload)).await;
			}
		});
		Self {
			settings,
			send,
			received,
			statistics,
			abort,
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

	/// The connection's statistics, reported every statistics interval and once more as it ends.
	pub fn statistics(&self) -> watch::Receiver<SocketStatistics> {
		self.statistics.clone()
	}
}

/// Where a connection's task reads its datagrams from.
enum Packets {
	/// A caller's own socket, whether it is IPv6, and a buffer to read into.
	Socket(Arc<UdpSocket>, bool, Vec<u8>),
	/// A listener's socket, through the listener's task, which closes it to end the connection.
	Listener {
		packets: mpsc::Receiver<Delegated>,
		/// On a demuxed port, keeps the caller's address routed to SRT until the connection ends.
		_pin: Option<Pin>,
	},
}

/// A datagram the listener hands an open connection, with the local address it arrived on
/// where a demuxed port reports it.
type Delegated = (Packet, SocketAddr, Option<IpAddr>);

impl Packets {
	/// The next datagram, with its local address if known, or `None` once the listener drops
	/// the connection.
	async fn recv(&mut self) -> Option<(ReceivePacketResult, Option<IpAddr>)> {
		match self {
			Self::Socket(socket, ipv6, buffer) => Some((receive(socket, *ipv6, buffer).await, None)),
			Self::Listener { packets, .. } => {
				let (packet, from, local) = packets.recv().await?;
				Some((Ok((packet, from)), local))
			}
		}
	}
}

/// Where SRT packets go out from, and a listener's come in.
#[derive(Clone)]
enum Socket {
	/// A UDP socket of its own, and whether it is IPv6.
	Udp(Arc<UdpSocket>, bool),
	/// The SRT share of a port demuxed beside QUIC.
	Fed(Arc<Srt>),
}

impl Socket {
	/// Serialize one packet into `buffer` and send it from `local` where given, logging a
	/// failure: the protocol recovers from a lost datagram.
	async fn send(
		&self,
		buffer: &mut Vec<u8>,
		(packet, to): &(Packet, SocketAddr),
		local: Option<IpAddr>,
	) -> io::Result<()> {
		buffer.clear();
		packet.serialize(buffer);
		let sent = match self {
			Self::Udp(socket, _) => socket.send_to(buffer, to).await.map(drop),
			Self::Fed(srt) => {
				let transmit = Transmit {
					destination: *to,
					ecn: None,
					contents: buffer,
					segment_size: None,
					src_ip: local,
				};
				srt.send(&transmit).await
			}
		};
		if let Err(err) = &sent {
			tracing::debug!(%to, %err, "failed to send an SRT packet");
		}
		sent
	}

	/// The next datagram, parsed, with the local address it arrived on where known, or `None`
	/// once a demuxed port's listener is gone.
	async fn recv(&self, buffer: &mut Vec<u8>) -> Option<(ReceivePacketResult, Option<IpAddr>)> {
		match self {
			Self::Udp(socket, ipv6) => Some((receive(socket, *ipv6, buffer).await, None)),
			Self::Fed(srt) => {
				let Datagram {
					remote, local, data, ..
				} = srt.recv().await?;
				// The demux folds an IPv4-mapped caller to IPv4, which then wrote an IPv4 handshake.
				let packet = Packet::parse(&mut &data[..], remote.is_ipv6()).map(|packet| (packet, remote));
				Some((packet.map_err(Into::into), local))
			}
		}
	}
}

/// Options kodecs-srt refuses, such as a latency past the handshake's 16-bit field.
fn invalid_options(err: OptionsError) -> io::Error {
	io::Error::new(io::ErrorKind::InvalidInput, err)
}

/// Receive and parse one datagram on a socket bound to an IPv6 address if `ipv6`.
async fn receive(socket: &UdpSocket, ipv6: bool, buffer: &mut Vec<u8>) -> ReceivePacketResult {
	buffer.resize(MAX_DATAGRAM, 0);
	let (size, from) = socket.recv_from(buffer).await?;
	let packet = Packet::parse(&mut &buffer[..size], ipv6)?;
	Ok((packet, from))
}

/// The reason a handshake refusal carries: SRT puts it in the handshake type field, a big-endian
/// `i32` 36 bytes in (16 of header, then version, encryption and extension, sequence number,
/// MSS, and flow window), which kodecs-srt doesn't expose on its packets.
fn refusal(packet: &Packet) -> Option<RejectReason> {
	let mut bytes = Vec::new();
	packet.serialize(&mut bytes);
	// A handshake is control type 0.
	if bytes.get(..2)? != [0x80, 0] {
		return None;
	}
	let shake = i32::from_be_bytes(bytes.get(36..40)?.try_into().ok()?);
	RejectReason::try_from(shake).ok()
}

/// The task behind a [`Connection`].
struct Task {
	connection: DuplexConnection,
	clock: Clock,
	socket: Socket,
	/// Reused to serialize each packet.
	buffer: Vec<u8>,
	/// The local address the caller last reached, which a demuxed wildcard port answers from.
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
	/// Returns the payload still waiting for room when the connection ended, with where it goes.
	async fn run(mut self) -> (Option<(kodecs_srt::Instant, Bytes)>, mpsc::Sender<(Instant, Bytes)>) {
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
			if let Some(packet) = self.connection.next_packet(now) {
				let _ = self.socket.send(&mut self.buffer, &packet, self.local).await;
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
		(held, self.released)
	}

	/// Send the peer a shutdown and stop. kodecs-srt has no public abort, and its idle timeout
	/// is the public way to queue a shutdown and stop taking the peer's packets.
	async fn abort(&mut self) {
		let now = self.clock.now();
		self.connection.on_peer_idle_timeout(now);
		while let Some(packet) = self.connection.next_packet(now) {
			let _ = self.socket.send(&mut self.buffer, &packet, self.local).await;
		}
	}
}

/// A handshake waiting for [`Server`](crate::Server) to accept or reject it.
///
/// Dropping it unanswered refuses the handshake with libsrt's `PEER` reason.
pub(crate) struct Incoming {
	/// Which of its address's handshakes this is: kodecs-srt applies no answer to a later one.
	session: SessionId,
	/// The local address the handshake reached, which the answer leaves from.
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

/// An SRT listener on one UDP socket, or a demuxed port's SRT share, yielding each handshake
/// as an [`Incoming`].
///
/// Its task outlives it while any connection it opened, or handshake it yielded, is still
/// around, so dropping the listener stops only new handshakes.
pub(crate) struct Listener {
	requests: mpsc::Receiver<Incoming>,
	local_addr: SocketAddr,
}

impl Listener {
	/// Bind `addr` and start listening, with `options` for every connection.
	pub async fn bind(addr: SocketAddr, options: SocketOptions) -> io::Result<Self> {
		let settings = ConnInitSettings::try_from(options).map_err(invalid_options)?;
		let socket = Arc::new(UdpSocket::bind(addr).await?);
		let local_addr = socket.local_addr()?;
		Ok(Self::start(
			Socket::Udp(socket, local_addr.is_ipv6()),
			local_addr,
			settings,
		))
	}

	/// Listen on the SRT share of a demuxed port, with `options` for every connection, on the
	/// current tokio runtime.
	pub fn feed(srt: Srt, options: SocketOptions) -> io::Result<Self> {
		let settings = ConnInitSettings::try_from(options).map_err(invalid_options)?;
		// Its task runs on the caller's runtime, which a synchronous constructor can't assume.
		tokio::runtime::Handle::try_current().map_err(io::Error::other)?;
		let local_addr = srt.local_addr();
		Ok(Self::start(Socket::Fed(Arc::new(srt)), local_addr, settings))
	}

	fn start(socket: Socket, local_addr: SocketAddr, settings: ConnInitSettings) -> Self {
		let (requests_tx, requests) = mpsc::channel(REQUEST_QUEUE);
		let (responses_tx, responses) = mpsc::unbounded_channel();
		let clock = Clock::start();
		let task = ListenerTask {
			listener: MultiplexListener::new(clock.now(), local_addr, settings),
			clock,
			socket,
			requests: requests_tx,
			responses_tx,
			responses,
			open: HashMap::new(),
		};
		tokio::spawn(task.run());
		Self { requests, local_addr }
	}

	/// The bound address, with any `:0` port resolved.
	pub fn local_addr(&self) -> SocketAddr {
		self.local_addr
	}

	/// The next handshake. `None` only once a demuxed port's listening sockets are released; a
	/// bound socket never stops.
	pub async fn accept(&mut self) -> Option<Incoming> {
		self.requests.recv().await
	}
}

/// The task behind a [`Listener`].
struct ListenerTask {
	listener: MultiplexListener,
	clock: Clock,
	socket: Socket,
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
		let mut tick = Instant::now();
		let mut input = Input::Timer;
		// The local address the datagram in `input` arrived on, which every packet sent in
		// answer to it leaves from.
		let mut local = None;
		// Where an acceptance in `input` delivers its connection: the listener opens it, or
		// refuses it, in answer to that input alone.
		let mut accepted = None;
		loop {
			let action = self.listener.handle_input(self.clock.now(), input);
			let opening: Option<(SessionId, Opened)> = accepted.take();
			let next = NextInputContext::for_action(&action);
			let result = match action {
				Action::SendPacket(packet) => self.socket.send(&mut out, &packet, local).await.map_err(drop),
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
				Action::RejectConnection(session, packet) => {
					let reason = packet.as_ref().and_then(|(packet, _)| refusal(packet));
					if let Some((_, accepted)) = opening.filter(|(accepted, _)| *accepted == session)
						&& let Some(reason) = reason
					{
						let _ = accepted.send(Err(reason));
					}
					match packet {
						Some(packet) => self.socket.send(&mut out, &packet, local).await.map_err(drop),
						None => Ok(()),
					}
				}
				Action::OpenConnection(session, opened) => {
					let (packet, connection) = *opened;
					// Route the caller's session here before answering, so nothing it sends after
					// the answer reaches another stack on a demuxed port.
					let pin = match &self.socket {
						Socket::Udp(..) => None,
						Socket::Fed(srt) => Some(srt.pin(connection.settings.remote)),
					};
					// Conclude before the connection can send anything the caller isn't ready for.
					if let Some(packet) = packet {
						let _ = self.socket.send(&mut out, &packet, local).await;
					}
					let (packets, queue) = mpsc::channel(PACKET_QUEUE);
					let connection = Connection::spawn(
						connection,
						self.clock,
						self.socket.clone(),
						local,
						Packets::Listener {
							packets: queue,
							_pin: pin,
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
					input = tokio::select! {
						biased;
						// kodecs-srt applies no answer that outlived its handshake.
						Some(response) = self.responses.recv() => {
							local = response.local;
							accepted = response.accepted.map(|accepted| (response.session, accepted));
							Input::AccessResponse(Some((response.session, response.answer)))
						}
						// Ahead of the socket, so sustained traffic can't starve it.
						_ = clock::sleep_until(tick) => {
							tick = Instant::now().saturating_add(TICK);
							self.open.retain(|_, packets| !packets.is_closed());
							local = None;
							Input::Timer
						}
						received = self.socket.recv(&mut buffer) => match received {
							Some((packet, at)) => {
								local = at;
								Input::Packet(packet)
							}
							// The demuxed port's listener is gone, and its sessions with it.
							None => return,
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

/// Dial the SRT listener at `remote` with `stream_id`, as `options` says, resolving once the
/// handshake completes or failing after the connect timeout.
///
/// A rejection fails with [`io::ErrorKind::ConnectionRefused`] around the
/// [`ConnectionReject`](kodecs_srt::caller::ConnectionReject).
pub(crate) async fn call(
	remote: SocketAddr,
	stream_id: Option<StreamId>,
	options: SocketOptions,
) -> io::Result<Connection> {
	let (connection, clock, socket) = connect(remote, stream_id, options).await?;
	let ipv6 = remote.is_ipv6();
	Ok(Connection::spawn(
		connection,
		clock,
		Socket::Udp(socket.clone(), ipv6),
		None,
		Packets::Socket(socket, ipv6, Vec::new()),
	))
}

async fn connect(
	remote: SocketAddr,
	stream_id: Option<StreamId>,
	options: SocketOptions,
) -> io::Result<(connection::Connection, Clock, Arc<UdpSocket>)> {
	let local: SocketAddr = match remote {
		SocketAddr::V4(_) => (Ipv4Addr::UNSPECIFIED, 0).into(),
		SocketAddr::V6(_) => (Ipv6Addr::UNSPECIFIED, 0).into(),
	};
	let socket = Arc::new(UdpSocket::bind(local).await?);
	let (connection, clock) = handshake(&socket, remote, stream_id, options).await?;
	Ok((connection, clock, socket))
}

/// Run a caller's handshake with `remote` from `socket`.
async fn handshake(
	socket: &Arc<UdpSocket>,
	remote: SocketAddr,
	stream_id: Option<StreamId>,
	options: SocketOptions,
) -> io::Result<(connection::Connection, Clock)> {
	let local = socket.local_addr()?;
	let settings = ConnInitSettings::try_from(options).map_err(invalid_options)?;
	let clock = Clock::start();
	let connect = Connect::new(remote, local.ip(), settings, stream_id);

	let ipv6 = local.is_ipv6();
	let sender = Socket::Udp(socket.clone(), ipv6);
	let handshake = async {
		let mut buffer = Vec::new();
		let mut out = Vec::new();
		let (mut induction, packet) = connect.start();
		let _ = sender.send(&mut out, &packet, None).await;
		let mut tick = Instant::now().saturating_add(TICK);
		let mut conclusion = loop {
			tokio::select! {
				_ = clock::sleep_until(tick) => {
					tick = Instant::now().saturating_add(TICK);
					let _ = sender.send(&mut out, &induction.retransmit(), None).await;
				}
				packet = receive(socket, ipv6, &mut buffer) => match induction.handle_packet(packet, clock.now()) {
					InductionStep::Concluding(next, packet) => {
						let _ = sender.send(&mut out, &packet, None).await;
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
		tick = Instant::now().saturating_add(TICK);
		loop {
			tokio::select! {
				_ = clock::sleep_until(tick) => {
					tick = Instant::now().saturating_add(TICK);
					let _ = sender.send(&mut out, &conclusion.retransmit(), None).await;
				}
				packet = receive(socket, ipv6, &mut buffer) => match conclusion.handle_packet(packet, clock.now()) {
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

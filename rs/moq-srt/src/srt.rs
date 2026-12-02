//! The tokio driver for [`kodecs_srt`]'s sans-io state machines.
//!
//! A [`Listener`] owns one UDP socket and multiplexes every connection on it: its task feeds
//! the socket's datagrams to a [`MultiplexListener`], hands each handshake to [`Server`](crate::Server)
//! as an [`Incoming`], and forwards an open connection's datagrams to that connection's own task.
//! [`call`] dials a listener from a socket of its own. Either way, a [`Connection`] is the
//! handle to a task driving one [`DuplexConnection`].

use std::collections::HashMap;
use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use kio::clock::{self, Instant};
use kodecs_srt::connection::{self, ConnectionSettings, DuplexConnection};
use kodecs_srt::listener::{
	AccessControlRequest, AccessControlResponse, Action, Input, MultiplexListener, NextInputContext, SessionId,
};
use kodecs_srt::options::SocketOptions;
use kodecs_srt::packet::{Packet, ReceivePacketResult, RejectReason};
use kodecs_srt::protocol::pending_connection::ConnectionResult;
use kodecs_srt::protocol::pending_connection::connect::Connect;
use kodecs_srt::statistics::SocketStatistics;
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

/// The handle to a task driving one open SRT connection.
///
/// Dropping it closes the connection once what was sent has been delivered or given up on.
pub(crate) struct Connection {
	settings: ConnectionSettings,
	send: mpsc::Sender<(Instant, Bytes)>,
	received: mpsc::Receiver<(Instant, Bytes)>,
	statistics: watch::Receiver<SocketStatistics>,
}

impl Connection {
	fn spawn(connection: connection::Connection, socket: Arc<UdpSocket>, packets: Packets) -> Self {
		let settings = connection.settings.clone();
		let (send, outgoing) = mpsc::channel(DATA_QUEUE);
		let (released, received) = mpsc::channel(DATA_QUEUE);
		let (report, statistics) = watch::channel(SocketStatistics::default());
		let task = Task {
			connection: DuplexConnection::new(connection),
			socket,
			packets,
			outgoing,
			released,
			report,
		};
		tokio::spawn(task.run());
		Self {
			settings,
			send,
			received,
			statistics,
		}
	}

	/// What the handshake settled on, including each direction's TSBPD latency.
	pub fn settings(&self) -> &ConnectionSettings {
		&self.settings
	}

	/// Queue `payload` to go out with `at` as its origin time, which the receiver's TSBPD
	/// releases it a latency after.
	pub async fn send(&mut self, at: Instant, payload: Bytes) -> io::Result<()> {
		self.send
			.send((at, payload))
			.await
			.map_err(|_| io::Error::new(io::ErrorKind::NotConnected, "the SRT connection closed"))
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
	/// A caller's own socket.
	Socket(Arc<UdpSocket>, Vec<u8>),
	/// A listener's socket, through the listener's task, which closes it to end the connection.
	Listener(mpsc::Receiver<(Packet, SocketAddr)>),
}

impl Packets {
	/// The next datagram, or `None` once the listener drops the connection.
	async fn recv(&mut self) -> Option<ReceivePacketResult> {
		match self {
			Self::Socket(socket, buffer) => Some(receive(socket, buffer).await),
			Self::Listener(packets) => Some(Ok(packets.recv().await?)),
		}
	}
}

/// Receive and parse one datagram.
async fn receive(socket: &UdpSocket, buffer: &mut Vec<u8>) -> ReceivePacketResult {
	buffer.resize(MAX_DATAGRAM, 0);
	let (size, from) = socket.recv_from(buffer).await?;
	let packet = Packet::parse(&mut &buffer[..size], socket.local_addr()?.is_ipv6())?;
	Ok((packet, from))
}

/// Serialize and send one packet, logging a failure: the protocol recovers from a lost datagram.
async fn send(socket: &UdpSocket, (packet, to): &(Packet, SocketAddr)) -> io::Result<()> {
	let mut buffer = Vec::with_capacity(packet.wire_size());
	packet.serialize(&mut buffer);
	let sent = socket.send_to(&buffer, to).await;
	if let Err(err) = &sent {
		tracing::debug!(%to, %err, "failed to send an SRT packet");
	}
	sent.map(drop)
}

/// The task behind a [`Connection`].
struct Task {
	connection: DuplexConnection,
	socket: Arc<UdpSocket>,
	packets: Packets,
	outgoing: mpsc::Receiver<(Instant, Bytes)>,
	released: mpsc::Sender<(Instant, Bytes)>,
	report: watch::Sender<SocketStatistics>,
}

impl Task {
	async fn run(mut self) {
		use connection::{Action, Input};

		// Until the handle drops, which asks the connection to flush and close.
		let mut sending = true;
		let mut input = Input::Timer;
		loop {
			let now = Instant::now();
			input = match self.connection.handle_input(now, input) {
				Action::Close => break,
				Action::ReleaseData(data) => {
					// The handle may be gone while the connection drains; the data has nowhere to go.
					let _ = self.released.send(data).await;
					Input::DataReleased
				}
				Action::SendPacket(packet) => {
					let _ = send(&self.socket, &packet).await;
					Input::PacketSent
				}
				Action::UpdateStatistics(statistics) => {
					self.report.send_replace(statistics.clone());
					Input::StatisticsUpdated
				}
				Action::WaitForData(wait) => tokio::select! {
					_ = clock::sleep(wait) => Input::Timer,
					packet = self.packets.recv() => match packet {
						Some(packet) => Input::Packet(packet),
						None => break,
					},
					data = self.outgoing.recv(), if sending => {
						sending = data.is_some();
						Input::Data(data)
					}
				},
			};
		}
		// The connection reports on an interval, so count what it did since the last one.
		self.report.send_replace(self.connection.statistics().clone());
	}
}

/// A handshake waiting for [`Server`](crate::Server) to accept or reject it.
///
/// Dropping it unanswered drops the handshake, as if it never arrived.
pub(crate) struct Incoming {
	session: SessionId,
	request: AccessControlRequest,
	responses: mpsc::UnboundedSender<Response>,
	answered: bool,
}

/// An answer to an [`Incoming`], and where to deliver its connection if it opens.
struct Response {
	session: SessionId,
	answer: AccessControlResponse,
	accepted: Option<oneshot::Sender<Connection>>,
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

	/// Accept the handshake, resolving once the connection is open.
	pub async fn accept(mut self) -> io::Result<Connection> {
		let (accepted, connection) = oneshot::channel();
		self.answer(AccessControlResponse::Accepted(None), Some(accepted))?;
		connection
			.await
			.map_err(|_| io::Error::new(io::ErrorKind::NotConnected, "the SRT handshake ended before opening"))
	}

	/// Reject the handshake for `reason`, which the listener sends the caller.
	pub fn reject(mut self, reason: RejectReason) -> io::Result<()> {
		self.answer(AccessControlResponse::Rejected(reason), None)
	}

	fn answer(
		&mut self,
		answer: AccessControlResponse,
		accepted: Option<oneshot::Sender<Connection>>,
	) -> io::Result<()> {
		self.answered = true;
		let response = Response {
			session: self.session,
			answer,
			accepted,
		};
		self.responses
			.send(response)
			.map_err(|_| io::Error::new(io::ErrorKind::NotConnected, "the SRT listener closed"))
	}
}

impl Drop for Incoming {
	fn drop(&mut self) {
		if !self.answered {
			let _ = self.answer(AccessControlResponse::Dropped, None);
		}
	}
}

/// An SRT listener on one UDP socket, yielding each handshake as an [`Incoming`].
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
		let socket = Arc::new(UdpSocket::bind(addr).await?);
		let local_addr = socket.local_addr()?;
		let (requests_tx, requests) = mpsc::channel(REQUEST_QUEUE);
		let (responses_tx, responses) = mpsc::unbounded_channel();
		let task = ListenerTask {
			listener: MultiplexListener::new(Instant::now(), local_addr, options.into()),
			socket,
			requests: requests_tx,
			responses_tx,
			responses,
			accepting: HashMap::new(),
			open: HashMap::new(),
		};
		tokio::spawn(task.run());
		Ok(Self { requests, local_addr })
	}

	/// The bound address, with any `:0` port resolved.
	pub fn local_addr(&self) -> SocketAddr {
		self.local_addr
	}

	/// The next handshake. Never `None` while the listener is alive.
	pub async fn accept(&mut self) -> Option<Incoming> {
		self.requests.recv().await
	}
}

/// The task behind a [`Listener`].
struct ListenerTask {
	listener: MultiplexListener,
	socket: Arc<UdpSocket>,
	requests: mpsc::Sender<Incoming>,
	/// Cloned into each [`Incoming`]; unbounded because each holds one answer at most.
	responses_tx: mpsc::UnboundedSender<Response>,
	responses: mpsc::UnboundedReceiver<Response>,
	/// Accepted handshakes, waiting for the listener to open their connections.
	accepting: HashMap<SessionId, oneshot::Sender<Connection>>,
	/// Each open connection's datagram queue.
	open: HashMap<SessionId, mpsc::Sender<(Packet, SocketAddr)>>,
}

impl ListenerTask {
	async fn run(mut self) {
		let mut buffer = Vec::new();
		let mut tick = Instant::now();
		let mut input = Input::Timer;
		loop {
			let now = Instant::now();
			let action = self.listener.handle_input(now, input);
			let next = NextInputContext::for_action(&action);
			let result = match action {
				Action::SendPacket(packet) => send(&self.socket, &packet).await.map_err(drop),
				Action::RequestAccess(session, request) => {
					let incoming = Incoming {
						session,
						request,
						responses: self.responses_tx.clone(),
						answered: false,
					};
					// A full queue, or a dropped listener, drops the handshake on its way back.
					let _ = self.requests.try_send(incoming);
					Ok(())
				}
				Action::RejectConnection(session, packet) => {
					self.accepting.remove(&session);
					match packet {
						Some(packet) => send(&self.socket, &packet).await.map_err(drop),
						None => Ok(()),
					}
				}
				Action::OpenConnection(session, opened) => {
					let (packet, connection) = *opened;
					let (packets, queue) = mpsc::channel(PACKET_QUEUE);
					let connection = Connection::spawn(connection, self.socket.clone(), Packets::Listener(queue));
					// If the acceptor gave up, dropping the connection closes it.
					if let Some(accepted) = self.accepting.remove(&session) {
						let _ = accepted.send(connection);
					}
					self.open.insert(session, packets);
					if let Some(packet) = packet {
						let _ = send(&self.socket, &packet).await;
					}
					Ok(())
				}
				Action::DelegatePacket(session, packet) => match self.open.get(&session) {
					Some(packets) if !packets.is_closed() => {
						// A full queue drops the datagram, as a congested network would.
						let _ = packets.try_send(packet);
						Ok(())
					}
					// The connection ended; the listener drops its session.
					_ => Err(()),
				},
				Action::DropConnection(session) => {
					self.open.remove(&session);
					self.accepting.remove(&session);
					Ok(())
				}
				Action::UpdateStatistics(_) => Ok(()),
				Action::WaitForInput => {
					if self.idle() {
						break;
					}
					input = tokio::select! {
						biased;
						Some(response) = self.responses.recv() => {
							if let Some(accepted) = response.accepted {
								self.accepting.insert(response.session, accepted);
							}
							Input::AccessResponse(Some((response.session, response.answer)))
						}
						packet = receive(&self.socket, &mut buffer) => Input::Packet(packet),
						_ = clock::sleep_until(tick) => {
							tick = Instant::now().saturating_add(TICK);
							self.open.retain(|_, packets| !packets.is_closed());
							Input::Timer
						}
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
			&& self.responses.is_empty()
			// Only the task's own sender remains, so no `Incoming` is still out there.
			&& self.responses_tx.strong_count() == 1
			&& self.accepting.is_empty()
			&& self.open.values().all(|packets| packets.is_closed())
	}
}

/// Dial the SRT listener at `remote` with `stream_id`, as `options` says, resolving once the
/// handshake completes or failing after the connect timeout.
///
/// A rejection fails with [`io::ErrorKind::ConnectionRefused`] around the
/// [`ConnectionReject`](kodecs_srt::protocol::pending_connection::ConnectionReject).
pub(crate) async fn call(remote: SocketAddr, stream_id: String, options: SocketOptions) -> io::Result<Connection> {
	let local: SocketAddr = match remote {
		SocketAddr::V4(_) => (Ipv4Addr::UNSPECIFIED, 0).into(),
		SocketAddr::V6(_) => (Ipv6Addr::UNSPECIFIED, 0).into(),
	};
	let socket = Arc::new(UdpSocket::bind(local).await?);
	let timeout = options.connect.timeout;
	let mut connect = Connect::new(remote, local.ip(), options.into(), Some(stream_id), rand::random());

	let handshake = async {
		let mut buffer = Vec::new();
		let mut tick = Instant::now();
		loop {
			let result = tokio::select! {
				_ = clock::sleep_until(tick) => {
					tick = Instant::now().saturating_add(TICK);
					connect.handle_tick(Instant::now())
				}
				packet = receive(&socket, &mut buffer) => connect.handle_packet(packet, Instant::now()),
			};
			match result {
				ConnectionResult::SendPacket(packet) => {
					let _ = send(&socket, &packet).await;
				}
				ConnectionResult::Connected(packet, connection) => {
					if let Some(packet) = packet {
						let _ = send(&socket, &packet).await;
					}
					return Ok(connection);
				}
				ConnectionResult::Reject(packet, reject) => {
					if let Some(packet) = packet {
						let _ = send(&socket, &packet).await;
					}
					return Err(io::Error::new(io::ErrorKind::ConnectionRefused, reject));
				}
				ConnectionResult::Failure(err) => return Err(err),
				ConnectionResult::NotHandled(err) => tracing::debug!(%remote, %err, "ignored an SRT handshake packet"),
				ConnectionResult::NoAction | ConnectionResult::RequestAccess(_) => {}
			}
		}
	};
	let connection = clock::timeout(timeout, handshake)
		.await
		.map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "the SRT handshake timed out"))??;
	let buffer = Vec::new();
	Ok(Connection::spawn(
		connection,
		socket.clone(),
		Packets::Socket(socket, buffer),
	))
}

#[cfg(test)]
mod tests {
	use super::*;

	/// A connection's last report counts everything it did, however long its statistics
	/// interval: here, longer than the connection lives.
	#[tokio::test]
	async fn a_connection_reports_once_more_as_it_ends() {
		clock::host_time(); // real SRT sockets
		const MESSAGES: u64 = 10;
		let mut options = crate::server::options(Duration::from_millis(50));
		options.session.statistics_interval = Duration::from_secs(3600);

		let mut listener = Listener::bind("127.0.0.1:0".parse().unwrap(), options.clone())
			.await
			.unwrap();
		let caller = tokio::spawn(call(listener.local_addr(), "report".to_string(), options));
		let mut sender = listener.accept().await.expect("a handshake").accept().await.unwrap();
		let mut receiver = caller.await.unwrap().unwrap();

		let mut statistics = sender.statistics();
		for _ in 0..MESSAGES {
			sender
				.send(Instant::now(), Bytes::from_static(&[7; 188]))
				.await
				.unwrap();
		}
		for _ in 0..MESSAGES {
			clock::timeout(Duration::from_secs(3), receiver.recv())
				.await
				.expect("the receiver stalled")
				.expect("the sender closed early");
		}
		drop(sender);

		// Wait for the task to end, which closes the channel after its last report.
		let report = clock::timeout(Duration::from_secs(10), async {
			while statistics.changed().await.is_ok() {}
			statistics.borrow().clone()
		})
		.await
		.expect("the connection never ended");
		assert_eq!(report.tx_unique_data, MESSAGES);
	}
}

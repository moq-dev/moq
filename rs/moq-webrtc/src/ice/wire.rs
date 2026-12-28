use std::io;
use std::net::{IpAddr, SocketAddr};
#[cfg(any(feature = "demux", feature = "test-support"))]
use std::panic::RefUnwindSafe;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::task::Poll;

use kuic_sock::udp::UdpSocketState;
use moq_net::{stats, transport};
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, oneshot};

#[cfg(any(feature = "client", feature = "test-support"))]
use super::canonical;

/// Keeps a remote routed to WebRTC on a port shared with other stacks, until dropped.
pub type Pin = Box<dyn Send>;

/// A UDP port an agent shares with other stacks, such as a QUIC listener's, which
/// it sends through rather than a socket of its own.
///
/// `RefUnwindSafe` keeps [`crate::Server`], which holds one, unwind safe.
#[cfg(any(feature = "demux", feature = "test-support"))]
pub trait Transmit: Send + Sync + RefUnwindSafe + 'static {
	/// Send `transmit`, or register `waiter` to wake once the port may have room. Any
	/// number of agents may wait at once. Its destination is in [`canonical`] form, and
	/// the implementation maps it to what the real socket accepts.
	fn poll_send(&self, waiter: &kio::Waiter, transmit: &kuic_sock::udp::Transmit<'_>) -> Poll<io::Result<()>>;

	/// Route every datagram from `remote` to WebRTC, whatever its first byte, until the
	/// returned guard drops.
	fn pin(&self, remote: SocketAddr) -> Pin;
}

/// Where an agent's datagrams leave from.
#[derive(Clone)]
pub enum Link {
	/// A UDP socket WebRTC alone reads: a client's own, or a bound server mux's, whose
	/// `state` sends from the local IP each peer reached.
	Udp {
		socket: Arc<UdpSocket>,
		state: Option<Arc<UdpSocketState>>,
	},
	/// A port shared with other stacks, which maps destinations itself.
	#[cfg(any(feature = "demux", feature = "test-support"))]
	Shared(Arc<dyn Transmit>),
}

impl From<Arc<UdpSocket>> for Link {
	fn from(socket: Arc<UdpSocket>) -> Self {
		Self::Udp { socket, state: None }
	}
}

impl Link {
	/// Whether destinations need IPv4 mapped to IPv6 before sending, as an AF_INET6 socket
	/// requires. A shared port maps them itself.
	pub(super) fn v6(&self) -> io::Result<bool> {
		match self {
			Self::Udp { socket, .. } => Ok(socket.local_addr()?.is_ipv6()),
			#[cfg(any(feature = "demux", feature = "test-support"))]
			Self::Shared(_) => Ok(false),
		}
	}

	/// The port pins `remote` to WebRTC, where it is shared with other stacks.
	pub(super) fn pin(&self, _remote: SocketAddr) -> Option<Pin> {
		match self {
			Self::Udp { .. } => None,
			#[cfg(any(feature = "demux", feature = "test-support"))]
			Self::Shared(transmit) => Some(transmit.pin(_remote)),
		}
	}

	/// Send now, or `Pending` while the socket is full.
	fn try_send(&self, data: &[u8], dst: SocketAddr, src_ip: Option<IpAddr>) -> Poll<io::Result<()>> {
		let result = match self {
			Self::Udp { socket, state: None } => socket.try_send_to(data, dst).map(drop),
			Self::Udp {
				socket,
				state: Some(state),
			} => socket.try_io(tokio::io::Interest::WRITABLE, || {
				state.try_send(socket.as_ref().into(), &transmit(data, dst, src_ip))
			}),
			#[cfg(any(feature = "demux", feature = "test-support"))]
			Self::Shared(shared) => return shared.poll_send(&kio::Waiter::noop(), &transmit(data, dst, src_ip)),
		};
		match result {
			// tokio reports a full socket only as this kind.
			Err(err) if err.kind() == io::ErrorKind::WouldBlock => Poll::Pending,
			result => Poll::Ready(result),
		}
	}

	async fn send(&self, data: &[u8], dst: SocketAddr, src_ip: Option<IpAddr>) -> io::Result<()> {
		match self {
			Self::Udp { socket, .. } => loop {
				socket.writable().await?;
				if let Poll::Ready(result) = self.try_send(data, dst, src_ip) {
					return result;
				}
			},
			#[cfg(any(feature = "demux", feature = "test-support"))]
			Self::Shared(shared) => kio::wait(|waiter| shared.poll_send(waiter, &transmit(data, dst, src_ip))).await,
		}
	}
}

#[cfg(test)]
impl Link {
	/// The UDP socket a test sends from, which a shared port has none of.
	pub(crate) fn udp(&self) -> &Arc<UdpSocket> {
		match self {
			Self::Udp { socket, .. } => socket,
			Self::Shared(_) => panic!("a shared port has no socket of its own"),
		}
	}
}

fn transmit(data: &[u8], dst: SocketAddr, src_ip: Option<IpAddr>) -> kuic_sock::udp::Transmit<'_> {
	kuic_sock::udp::Transmit {
		destination: dst,
		src_ip,
		contents: data,
		ecn: None,
		segment_size: None,
	}
}

/// A routed datagram.
pub struct Packet {
	pub data: Vec<u8>,
	pub src: SocketAddr,
	pub dst_ip: Option<IpAddr>,
	/// The mux found the peer's signature on it, a binding request or a successful answer to
	/// a check. Only such a datagram teaches the agent a return path.
	pub signed: bool,
	/// Another session also received this datagram and counted its bytes.
	pub copy: bool,
}

#[cfg(any(feature = "client", feature = "test-support"))]
impl Packet {
	pub fn new(data: Vec<u8>, src: SocketAddr) -> Self {
		Self {
			data,
			src,
			dst_ip: None,
			signed: false,
			copy: false,
		}
	}
}

/// Bound on a session's inbound datagram queue, sized like a socket buffer: past
/// it, datagrams are dropped rather than buffered, since ICE, DTLS, and RTP tolerate loss
/// and a stalled session must not grow memory without limit.
pub const INBOX: usize = 256;

/// One agent writes these totals. Reports and the final read on drop need only
/// the counters, so the registry never holds a socket or a mux route open.
#[derive(Default)]
struct Totals {
	sent: AtomicU64,
	received: AtomicU64,
}

struct Source(Arc<Totals>);

impl transport::WireSource for Source {
	fn refresh(&self, wire: &transport::Wire) {
		wire.set_sent_bytes(self.0.sent.load(Relaxed));
		wire.set_received_bytes(self.0.received.load(Relaxed));
	}
}

struct Meter {
	totals: Arc<Totals>,
	_guard: stats::Wire,
}

/// The UDP socket an [`super::Agent`] runs on: where it sends, what it receives,
/// and the host candidates it is reachable at.
pub struct Socket {
	/// Remote addresses the agent may exchange datagrams with.
	pub(crate) policy: kuic_sock::DialPolicy,
	pub(super) sender: Sender,
	/// The host candidates advertised to the peer, not the socket's bind address.
	/// Must not be empty.
	pub(super) locals: Vec<SocketAddr>,
	pub(super) packets: mpsc::Receiver<Packet>,
	/// Why the queue ended early: a socket the agent owns failed, or the mux gave the session up.
	pub(super) failure: Option<oneshot::Receiver<super::Error>>,
}

/// The pacer can send while the agent waits for incoming datagrams.
pub(crate) struct Sender {
	pub(crate) link: Link,
	pub(super) route: Option<crate::server::Route>,
	meter: Option<Meter>,
	/// DTLS ClientHello flights sent, so a test can tell a retransmit happened.
	#[cfg(test)]
	client_hellos: Arc<std::sync::atomic::AtomicUsize>,
}

impl Sender {
	pub(crate) fn new(link: Link, route: Option<crate::server::Route>) -> Self {
		Self {
			link,
			route,
			meter: None,
			#[cfg(test)]
			client_hellos: Default::default(),
		}
	}

	/// The UDP socket a test sends from.
	#[cfg(test)]
	pub(crate) fn udp(&self) -> &Arc<UdpSocket> {
		self.link.udp()
	}

	/// Send now, or `Pending` while the socket is full.
	pub(crate) fn try_send(&self, data: &[u8], dst: SocketAddr, src_ip: Option<IpAddr>) -> Poll<io::Result<()>> {
		let result = std::task::ready!(self.link.try_send(data, dst, src_ip));
		if result.is_ok() {
			self.sent(data);
		}
		Poll::Ready(result)
	}

	/// Send once the socket has room. Cancel safe: a cancelled send sent nothing.
	pub(crate) async fn send(&self, data: &[u8], dst: SocketAddr, src_ip: Option<IpAddr>) -> io::Result<()> {
		self.link.send(data, dst, src_ip).await?;
		self.sent(data);
		Ok(())
	}

	/// Count the whole datagram once the socket accepts it, including paced media and repairs.
	fn sent(&self, data: &[u8]) {
		if let Some(meter) = &self.meter {
			meter.totals.sent.fetch_add(data.len() as u64, Relaxed);
		}
		// A DTLS handshake record (type 22) whose message, after the 13-byte record
		// header, is a ClientHello (type 1).
		#[cfg(test)]
		if data.first() == Some(&22) && data.get(13) == Some(&1) {
			self.client_hellos.fetch_add(1, Relaxed);
		}
	}
}

impl Socket {
	/// Build a socket with at least one advertised host candidate.
	pub fn new(link: impl Into<Link>, locals: Vec<SocketAddr>, inbound: Inbound) -> std::io::Result<Self> {
		if locals.is_empty() {
			return Err(std::io::Error::new(
				std::io::ErrorKind::InvalidInput,
				"no host candidate to receive on",
			));
		}
		let link = link.into();
		// Shared ports opt into host time at their own bind site. A simulated
		// feed must leave kio's guard against host clock reads in place.
		if matches!(link, Link::Udp { .. }) {
			kio::clock::host_time();
		}
		Ok(Self {
			policy: Default::default(),
			sender: Sender::new(link, inbound.route),
			locals,
			packets: inbound.packets,
			failure: inbound.failure,
		})
	}

	/// Register before ICE can send its first check.
	pub fn with_stats(mut self, stats: &stats::Session) -> Self {
		let totals = Arc::new(Totals::default());
		let wire = transport::Wire::from_source(Source(totals.clone()));
		self.sender.meter = Some(Meter {
			totals,
			_guard: stats.wire(wire),
		});
		self
	}

	pub(super) fn received(&self, len: usize) {
		if let Some(meter) = &self.sender.meter {
			meter.totals.received.fetch_add(len as u64, Relaxed);
		}
	}

	/// The count of DTLS ClientHello flights this socket sends.
	#[cfg(all(test, feature = "client", feature = "server"))]
	pub(crate) fn client_hellos(&self) -> Arc<std::sync::atomic::AtomicUsize> {
		self.sender.client_hellos.clone()
	}

	/// The advertised host candidates, which are never empty.
	#[cfg(any(feature = "client", test))]
	pub fn locals(&self) -> &[SocketAddr] {
		&self.locals
	}
}

/// The datagrams routed to one [`super::Agent`].
pub struct Inbound {
	/// Ends once every sender is dropped, which ends the agent.
	pub packets: mpsc::Receiver<Packet>,
	/// Where a shared socket routes them, which the agent tells of its checks and its ICE
	/// connecting. `None` for a socket the agent owns.
	pub(crate) route: Option<crate::server::Route>,
	/// Receives the error that ended `packets` early.
	pub(crate) failure: Option<oneshot::Receiver<super::Error>>,
}

/// A client socket, with one reader per ICE agent.
#[cfg(any(feature = "client", feature = "test-support"))]
pub(crate) trait Receive: Send + Sync + 'static {
	fn receive(&self, buf: &mut [u8]) -> impl Future<Output = io::Result<(usize, SocketAddr)>> + Send;
}

#[cfg(any(feature = "client", test))]
impl Receive for UdpSocket {
	async fn receive(&self, buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
		self.recv_from(buf).await
	}
}

/// Drive a private client socket until its agent drops.
#[cfg(any(feature = "client", feature = "test-support"))]
pub fn reader(socket: Arc<impl Receive>) -> Inbound {
	let (tx, rx) = mpsc::channel(INBOX);
	let (failed, failure) = oneshot::channel();
	crate::task::detach(async move {
		let mut buf = vec![0u8; 65_535];
		loop {
			tokio::select! {
				res = socket.receive(&mut buf) => match res {
					Ok((len, src)) => {
						// Bounded like a socket buffer: drop on full.
						if let Err(mpsc::error::TrySendError::Closed(_)) = tx.try_send(Packet::new(buf[..len].to_vec(), canonical(src))) {
							break;
						}
					}
					Err(err) => {
						// Sent before `tx` drops, so the agent finds it once the queue ends.
						let _ = failed.send(super::Error::Socket(super::SocketError(Arc::new(err))));
						break;
					}
				},
				_ = tx.closed() => break,
			}
		}
	});
	Inbound {
		packets: rx,
		route: None,
		failure: Some(failure),
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[tokio::test]
	async fn construction_refuses_a_socket_without_advertised_candidates() {
		let udp = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
		let (_, packets) = mpsc::channel(INBOX);
		let inbound = Inbound {
			packets,
			route: None,
			failure: None,
		};
		let Err(err) = Socket::new(udp, Vec::new(), inbound) else {
			panic!("an unusable socket escaped construction");
		};
		assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
	}
}

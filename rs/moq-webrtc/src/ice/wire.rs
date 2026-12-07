use std::future::Future;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use tokio::net::UdpSocket;
use tokio::sync::mpsc;

use super::canonical;

/// One inbound UDP datagram and the address it came from.
pub type Packet = (Vec<u8>, SocketAddr);

/// Bound on a session's inbound datagram queue, sized like a socket buffer: past
/// it, datagrams are dropped rather than buffered, since ICE, DTLS, and RTP tolerate loss
/// and a stalled session must not grow memory without limit.
pub const INBOX: usize = 256;

/// Keeps a remote address routed to WebRTC on a port shared with other stacks, until dropped.
pub type Pin = Box<dyn Send + Sync>;

/// A send waiting for room in the socket.
pub type Sending<'a> = std::pin::Pin<Box<dyn Future<Output = io::Result<()>> + Send + 'a>>;

/// Where an [`super::Agent`] sends from: a UDP socket of its own, or a port it shares
/// with other stacks. Every destination is in [`canonical`] form: the implementation maps
/// it to what the real socket accepts.
pub trait Transmit: Send + Sync + 'static {
	/// Send `data` to `dst` now, returning whether it went: `false` while the socket is full.
	fn try_send(&self, data: &[u8], dst: SocketAddr) -> io::Result<bool>;

	/// Send `data` to `dst`, waiting for room. Every session sharing the socket may wait at once.
	fn send<'a>(&'a self, data: &'a [u8], dst: SocketAddr) -> Sending<'a>;

	/// Route every datagram from `remote` to WebRTC, whatever it looks like, until the
	/// returned guard drops. `None` where nothing else shares the port.
	fn pin(&self, remote: SocketAddr) -> Option<Pin>;
}

/// A UDP socket WebRTC alone reads and writes.
struct Udp {
	socket: Arc<UdpSocket>,
	/// Whether `socket` is AF_INET6, which needs IPv4 destinations mapped.
	v6: bool,
}

// Tokio's `poll_send_to` keeps one waker per socket, which sessions sharing it would
// overwrite, so these use `try_send_to` and `send_to`, whose waits each keep their own.
impl Transmit for Udp {
	fn try_send(&self, data: &[u8], dst: SocketAddr) -> io::Result<bool> {
		match self.socket.try_send_to(data, to_family(dst, self.v6)) {
			Ok(_) => Ok(true),
			// Tokio reports a full socket as this kind and no other way.
			Err(err) if err.kind() == io::ErrorKind::WouldBlock => Ok(false),
			Err(err) => Err(err),
		}
	}

	fn send<'a>(&'a self, data: &'a [u8], dst: SocketAddr) -> Sending<'a> {
		let dst = to_family(dst, self.v6);
		Box::pin(async move { self.socket.send_to(data, dst).await.map(drop) })
	}

	fn pin(&self, _remote: SocketAddr) -> Option<Pin> {
		None
	}
}

/// Send from a UDP socket WebRTC alone uses.
pub fn udp(socket: Arc<UdpSocket>) -> io::Result<Arc<dyn Transmit>> {
	// ICE on a real socket races the network on the host clock: pacing, checks, and
	// retransmits fire whenever the scheduler lets them.
	kio::clock::host_time();
	let v6 = socket.local_addr()?.is_ipv6();
	Ok(Arc::new(Udp { socket, v6 }))
}

/// Adapt a destination to what the socket accepts: an AF_INET6 socket only sends
/// to IPv6, so an IPv4 destination goes back to its mapped form.
fn to_family(addr: SocketAddr, socket_v6: bool) -> SocketAddr {
	match addr.ip() {
		IpAddr::V4(ip) if socket_v6 => SocketAddr::new(IpAddr::V6(ip.to_ipv6_mapped()), addr.port()),
		_ => addr,
	}
}

/// The UDP socket an [`super::Agent`] runs on: where it sends, what it receives,
/// and the host candidates it is reachable at.
pub struct Socket {
	/// Sends datagrams, possibly shared by several agents (a demuxed server socket).
	pub(crate) transmit: Arc<dyn Transmit>,
	/// The host candidates advertised to the peer, not the socket's bind address.
	/// Must not be empty.
	pub(crate) locals: Vec<SocketAddr>,
	/// The datagrams routed to this agent.
	pub(crate) inbound: Inbound,
}

impl Socket {
	/// Build a socket with at least one advertised host candidate.
	pub fn new(transmit: Arc<dyn Transmit>, locals: Vec<SocketAddr>, inbound: Inbound) -> io::Result<Self> {
		if locals.is_empty() {
			return Err(io::Error::new(
				io::ErrorKind::InvalidInput,
				"no host candidate to receive on",
			));
		}
		Ok(Self {
			transmit,
			locals,
			inbound,
		})
	}

	/// A UDP socket the caller owns 1:1, read by its own [`reader`].
	pub fn udp(socket: Arc<UdpSocket>, locals: Vec<SocketAddr>) -> io::Result<Self> {
		Self::new(udp(socket.clone())?, locals, reader(socket))
	}

	/// The advertised host candidates, which are never empty.
	pub fn locals(&self) -> &[SocketAddr] {
		&self.locals
	}
}

/// The datagrams routed to one [`super::Agent`].
pub struct Inbound {
	/// Ends once every sender is dropped, which ends the agent.
	pub packets: mpsc::Receiver<Packet>,
	/// Where a shared socket routes them, which the agent confirms the path its ICE
	/// connected on with. `None` for a socket the agent owns.
	pub(crate) route: Option<crate::server::Route>,
}

/// Pump every datagram from a socket the caller owns 1:1 into a queue for
/// an agent, until the queue's receiver is dropped.
fn reader(socket: Arc<UdpSocket>) -> Inbound {
	let (tx, rx) = mpsc::channel(INBOX);
	tokio::spawn(async move {
		let mut buf = vec![0u8; 65_535];
		loop {
			tokio::select! {
				res = socket.recv_from(&mut buf) => match res {
					Ok((len, src)) => {
						// Bounded like a socket buffer: drop on full.
						if let Err(mpsc::error::TrySendError::Closed(_)) = tx.try_send((buf[..len].to_vec(), canonical(src))) {
							break;
						}
					}
					Err(err) => {
						tracing::warn!(%err, "webrtc socket recv failed");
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
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[tokio::test]
	async fn construction_refuses_a_socket_without_advertised_candidates() {
		let udp = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
		let Err(err) = Socket::udp(udp, Vec::new()) else {
			panic!("an unusable socket escaped construction");
		};
		assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
	}

	#[test]
	fn mapped_addresses_round_trip() {
		let v4: SocketAddr = "1.2.3.4:5000".parse().unwrap();
		let mapped = to_family(v4, true);
		assert_eq!(mapped, "[::ffff:1.2.3.4]:5000".parse().unwrap());
		assert_eq!(canonical(mapped), v4);
		assert_eq!(to_family(v4, false), v4);
	}
}

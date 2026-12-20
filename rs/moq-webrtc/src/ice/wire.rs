use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use moq_net::{stats, transport};
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, oneshot};

use super::canonical;

/// A routed datagram. Only authenticated checks can teach the agent a return path.
pub struct Packet {
	pub data: Vec<u8>,
	pub src: SocketAddr,
	pub dst_ip: Option<IpAddr>,
	pub signed: bool,
	/// Another session also received this datagram and counted its bytes.
	pub copy: bool,
}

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
	/// Why the queue ended, when a socket the agent owns failed to receive.
	pub(super) failure: Option<oneshot::Receiver<std::io::Error>>,
}

/// The pacer can send while the agent waits for incoming datagrams.
pub(crate) struct Sender {
	pub(crate) udp: Arc<UdpSocket>,
	pub(super) route: Option<crate::server::Route>,
	meter: Option<Meter>,
	/// DTLS ClientHello flights sent, so a test can tell a retransmit happened.
	#[cfg(test)]
	client_hellos: Arc<std::sync::atomic::AtomicUsize>,
}

impl Sender {
	pub(crate) fn new(udp: Arc<UdpSocket>, route: Option<crate::server::Route>) -> Self {
		Self {
			udp,
			route,
			meter: None,
			#[cfg(test)]
			client_hellos: Default::default(),
		}
	}

	/// Count the whole datagram once UDP accepts it, including paced media and repairs.
	pub(crate) fn try_send(&self, data: &[u8], dst: SocketAddr, src_ip: Option<IpAddr>) -> std::io::Result<()> {
		if let Some(route) = &self.route {
			let transmit = kuic_sock::udp::Transmit {
				destination: dst,
				src_ip,
				contents: data,
				ecn: None,
				segment_size: None,
			};
			self.udp.try_io(tokio::io::Interest::WRITABLE, || {
				route.state.try_send(self.udp.as_ref().into(), &transmit)
			})?;
		} else {
			self.udp.try_send_to(data, dst)?;
		}
		if let Some(meter) = &self.meter {
			meter.totals.sent.fetch_add(data.len() as u64, Relaxed);
		}
		// A DTLS handshake record (type 22) whose message, after the 13-byte record
		// header, is a ClientHello (type 1).
		#[cfg(test)]
		if data.first() == Some(&22) && data.get(13) == Some(&1) {
			self.client_hellos.fetch_add(1, Relaxed);
		}
		Ok(())
	}
}

impl Socket {
	/// Build a socket with at least one advertised host candidate.
	pub fn new(udp: Arc<UdpSocket>, locals: Vec<SocketAddr>, inbound: Inbound) -> std::io::Result<Self> {
		if locals.is_empty() {
			return Err(std::io::Error::new(
				std::io::ErrorKind::InvalidInput,
				"no host candidate to receive on",
			));
		}
		// ICE on a real socket races the network on the host clock: pacing, checks, and
		// retransmits fire whenever the scheduler lets them.
		kio::clock::host_time();
		Ok(Self {
			policy: Default::default(),
			sender: Sender::new(udp, inbound.route),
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
	#[cfg(test)]
	pub(crate) fn client_hellos(&self) -> Arc<std::sync::atomic::AtomicUsize> {
		self.sender.client_hellos.clone()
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
	/// Receives the error that ended `packets` early. `None` for a shared socket,
	/// whose routes end only when the session or the server does.
	pub(crate) failure: Option<oneshot::Receiver<std::io::Error>>,
}

/// Pump every datagram from a socket the caller owns 1:1 into a queue for
/// an agent, until the queue's receiver is dropped or the socket fails to receive,
/// which ends the queue with that error.
pub fn reader(socket: Arc<UdpSocket>) -> Inbound {
	let (tx, rx) = mpsc::channel(INBOX);
	let (failed, failure) = oneshot::channel();
	tokio::spawn(async move {
		let mut buf = vec![0u8; 65_535];
		loop {
			tokio::select! {
				res = socket.recv_from(&mut buf) => match res {
					Ok((len, src)) => {
						// Bounded like a socket buffer: drop on full.
						if let Err(mpsc::error::TrySendError::Closed(_)) = tx.try_send(Packet::new(buf[..len].to_vec(), canonical(src))) {
							break;
						}
					}
					Err(err) => {
						// Sent before `tx` drops, so the agent finds it once the queue ends.
						let _ = failed.send(err);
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

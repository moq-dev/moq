//! Where the SRT driver's sockets bind and its tasks run: the host's UDP and tokio, or, behind
//! the private `_sim` feature, kuic's seeded UDP network on `kio::clock::sim`.

use std::io;
use std::net::{IpAddr, SocketAddr};

/// The payload of a socket of SRT's own: 7 MPEG-TS packets, the de-facto standard for TS over SRT.
/// The kernel fragments it where a path is too narrow.
pub(crate) const SRT_PAYLOAD: usize = 7 * 188;

/// The payload on a port shared with QUIC, whose socket forbids fragmentation: as many TS packets
/// as fit, behind SRT's 16-byte header, the 1200-byte datagrams every QUIC path carries.
#[cfg(feature = "demux")]
pub(crate) const SHARED_PAYLOAD: usize = (1_200 - 16) / 188 * 188;

/// The network a listener or caller binds its socket on.
#[derive(Clone, Debug, Default)]
pub(crate) enum Network {
	/// Real UDP sockets on the ambient tokio runtime.
	#[default]
	Host,
	/// A simulated host, whose tasks run on the simulator.
	#[cfg(feature = "_sim")]
	Sim(crate::sim::Host),
}

impl Network {
	/// The network `sim` names, else the host's.
	#[cfg(feature = "_sim")]
	pub fn new(sim: Option<crate::sim::Host>) -> Self {
		sim.map_or(Self::Host, Self::Sim)
	}

	/// Bind a caller's socket for `remote`: any port on the host, or the simulated host's address.
	pub async fn bind_caller(&self, remote: SocketAddr) -> io::Result<Socket> {
		#[cfg(feature = "_sim")]
		if let Self::Sim(sim) = self {
			return self.bind(sim.bind).await;
		}
		let local: SocketAddr = match remote {
			SocketAddr::V4(_) => (std::net::Ipv4Addr::UNSPECIFIED, 0).into(),
			SocketAddr::V6(_) => (std::net::Ipv6Addr::UNSPECIFIED, 0).into(),
		};
		Ok(Socket::Host(tokio::net::UdpSocket::bind(local).await?))
	}

	/// Bind `addr`, resolving a `:0` port.
	pub async fn bind(&self, addr: SocketAddr) -> io::Result<Socket> {
		match self {
			Self::Host => {
				let socket = kuic_sock::bind::udp(kuic_sock::bind::Udp::new(addr))?;
				socket.set_nonblocking(true)?;
				Ok(Socket::Host(tokio::net::UdpSocket::from_std(socket)?))
			}
			#[cfg(feature = "_sim")]
			Self::Sim(sim) => sim.network.bind(addr).map(Socket::Sim),
		}
	}
}

/// A UDP socket, or a share of one.
pub(crate) enum Socket {
	Host(tokio::net::UdpSocket),
	#[cfg(feature = "_sim")]
	Sim(kuic::sim::udp::Socket),
	/// The SRT share of a port demuxed beside QUIC.
	#[cfg(feature = "demux")]
	Fed(moq_tokio::quic::demux::Srt),
}

/// Keeps a demuxed port routing one address to SRT until dropped. A socket of SRT's own reads
/// every address anyway.
#[derive(Debug, Default)]
pub(crate) struct Route {
	#[cfg(feature = "demux")]
	_pin: Option<moq_tokio::quic::demux::Pin>,
}

impl Socket {
	/// The most an SRT payload sent here should carry, a whole number of TS packets.
	pub fn max_payload(&self) -> usize {
		match self {
			#[cfg(feature = "demux")]
			Self::Fed(_) => SHARED_PAYLOAD,
			_ => SRT_PAYLOAD,
		}
	}

	/// Route everything from `remote` here, whatever its first byte.
	pub fn route(&self, remote: SocketAddr) -> Route {
		#[cfg(not(feature = "demux"))]
		let _ = remote;
		match self {
			#[cfg(feature = "demux")]
			Self::Fed(srt) => Route {
				_pin: Some(srt.pin(remote)),
			},
			_ => Route::default(),
		}
	}

	pub fn local_addr(&self) -> io::Result<SocketAddr> {
		match self {
			Self::Host(socket) => socket.local_addr(),
			#[cfg(feature = "_sim")]
			Self::Sim(socket) => Ok(socket.local_addr()),
			#[cfg(feature = "demux")]
			Self::Fed(srt) => Ok(srt.local_addr()),
		}
	}

	/// Send one datagram to `to`, from `local` where given, which only a demuxed port reports.
	pub async fn send_to(&self, datagram: &[u8], to: SocketAddr, local: Option<IpAddr>) -> io::Result<()> {
		#[cfg(not(feature = "demux"))]
		let _ = local;
		match self {
			Self::Host(socket) => socket.send_to(datagram, to).await.map(drop),
			#[cfg(feature = "_sim")]
			Self::Sim(socket) => {
				socket.send(to, None, datagram);
				Ok(())
			}
			#[cfg(feature = "demux")]
			Self::Fed(srt) => {
				srt.send(&moq_tokio::quic::demux::Transmit {
					destination: to,
					ecn: None,
					contents: datagram,
					segment_size: None,
					src_ip: local,
				})
				.await
			}
		}
	}

	/// Receive one datagram into `buffer`, returning its size, its sender, and the local address it
	/// arrived on, which only a demuxed port reports, or `None` once that port is released.
	pub async fn recv_from(&self, buffer: &mut [u8]) -> io::Result<Option<(usize, SocketAddr, Option<IpAddr>)>> {
		// Truncate what doesn't fit, as a real socket does; the caller's buffer holds the largest
		// UDP payload, so nothing does.
		#[cfg(any(feature = "_sim", feature = "demux"))]
		let fill = |buffer: &mut [u8], contents: &[u8]| {
			let size = contents.len().min(buffer.len());
			buffer[..size].copy_from_slice(&contents[..size]);
			size
		};
		match self {
			Self::Host(socket) => {
				let (size, from) = socket.recv_from(buffer).await?;
				Ok(Some((size, from, None)))
			}
			#[cfg(feature = "_sim")]
			Self::Sim(socket) => {
				let datagram = kio::wait(|waiter| socket.poll_recv(waiter)).await;
				Ok(Some((fill(buffer, &datagram.contents), datagram.from, None)))
			}
			#[cfg(feature = "demux")]
			Self::Fed(srt) => {
				// QUIC workers on other threads can keep the feed ready forever, and tokio's budget
				// cannot see a kio poll, so charge it here to let the connections it feeds run.
				tokio::task::consume_budget().await;
				let datagram = srt.recv().await;
				Ok(datagram.map(|datagram| (fill(buffer, &datagram.data), datagram.remote, datagram.local)))
			}
		}
	}
}

/// Fails where [`spawn`] would panic: outside both a tokio runtime and the simulator.
#[cfg(feature = "demux")]
pub(crate) fn spawnable() -> io::Result<()> {
	#[cfg(feature = "_sim")]
	if kio::clock::sim::is_running() {
		return Ok(());
	}
	tokio::runtime::Handle::try_current()
		.map(drop)
		.map_err(io::Error::other)
}

/// Run `future` in the background: on the simulator inside one, else on the ambient tokio runtime.
pub(crate) fn spawn<F>(future: F)
where
	F: Future<Output = ()> + Send + 'static,
{
	#[cfg(feature = "_sim")]
	if kio::clock::sim::is_running() {
		drop(kio::clock::sim::spawn(future));
		return;
	}
	drop(tokio::spawn(future));
}

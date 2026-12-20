//! Where the SRT driver's sockets bind and its tasks run: the host's UDP and tokio, or, behind
//! the private `_sim` feature, kuic's seeded UDP network on `kio::clock::sim`.

use std::io;
use std::net::SocketAddr;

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
		let local: SocketAddr = match self {
			Self::Host => match remote {
				SocketAddr::V4(_) => (std::net::Ipv4Addr::UNSPECIFIED, 0).into(),
				SocketAddr::V6(_) => (std::net::Ipv6Addr::UNSPECIFIED, 0).into(),
			},
			#[cfg(feature = "_sim")]
			Self::Sim(sim) => sim.bind,
		};
		self.bind(local).await
	}

	/// Bind `addr`, resolving a `:0` port.
	pub async fn bind(&self, addr: SocketAddr) -> io::Result<Socket> {
		match self {
			Self::Host => Ok(Socket::Host(tokio::net::UdpSocket::bind(addr).await?)),
			#[cfg(feature = "_sim")]
			Self::Sim(sim) => sim.network.bind(addr).map(Socket::Sim),
		}
	}
}

/// A bound UDP socket.
pub(crate) enum Socket {
	Host(tokio::net::UdpSocket),
	#[cfg(feature = "_sim")]
	Sim(kuic::sim::udp::Socket),
}

impl Socket {
	pub fn local_addr(&self) -> io::Result<SocketAddr> {
		match self {
			Self::Host(socket) => socket.local_addr(),
			#[cfg(feature = "_sim")]
			Self::Sim(socket) => Ok(socket.local_addr()),
		}
	}

	/// Send one datagram to `to`.
	pub async fn send_to(&self, datagram: &[u8], to: SocketAddr) -> io::Result<()> {
		match self {
			Self::Host(socket) => socket.send_to(datagram, to).await.map(drop),
			#[cfg(feature = "_sim")]
			Self::Sim(socket) => {
				socket.send(to, None, datagram);
				Ok(())
			}
		}
	}

	/// Receive one datagram into `buffer`, returning its size and sender.
	pub async fn recv_from(&self, buffer: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
		match self {
			Self::Host(socket) => socket.recv_from(buffer).await,
			#[cfg(feature = "_sim")]
			Self::Sim(socket) => {
				let datagram = kio::wait(|waiter| socket.poll_recv(waiter)).await;
				// As a real socket does, truncate what doesn't fit; the caller's buffer holds the
				// largest UDP payload, so nothing does.
				let size = datagram.contents.len().min(buffer.len());
				buffer[..size].copy_from_slice(&datagram.contents[..size]);
				Ok((size, datagram.from))
			}
		}
	}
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

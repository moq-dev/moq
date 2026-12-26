//! Test support, enabled by the `test-support` feature: QUIC with no sockets, endpoints on kio's
//! simulator joined by seeded, impaired paths
//!
//! A [`Network`] binds a [`Socket`] per address for [`Endpoint::new`](super::endpoint::Endpoint::new),
//! and a [`Host`] is one machine's address on it, where a [`Client`](crate::Client) or
//! [`Server`](crate::Server) binds its QUIC endpoint in place of a UDP socket.
//! Each datagram within the MTU crosses the [`Path`] from sender to destination: the [`Link`]'s
//! bottleneck queue, a fixed one-way latency, then its loss, duplication, jitter, and
//! reordering, all drawn from the network's seed. With each endpoint's `rng_seed` set too, the seed
//! replays network draws for the same sequence of sends. A destination nobody bound drops the datagram, as UDP does.
//! Every QUIC datagram is checked against QUIC's [`Rules`], panicking on the first that breaks one.
//!
//! It runs only inside `kio::clock::sim::run`, where every arrival is a simulated timer.
//!
//! It tracks the crate's internals, so it can change in any release.

use super::endpoint::{AsyncUdpSocket, proto_ecn};
pub use kuic::sim::{
	Bottleneck, Link, QueueStats, Rules,
	udp::{self, Path},
};
use kuic_sock::udp::{RecvMeta, Transmit};
use std::{
	io::{self, IoSliceMut},
	net::{IpAddr, SocketAddr},
	sync::{Arc, Mutex},
	task::{Context, Poll},
};

/// QUIC endpoints sharing one observer on a UDP network.
#[derive(Clone, Debug)]
pub struct Network(udp::Network, Arc<Mutex<Rules>>);

impl Network {
	/// Create a seeded network for QUIC.
	pub fn new(seed: u64) -> Self {
		Self::from_udp(udp::Network::new(seed))
	}

	/// Run QUIC alongside raw sockets on this network.
	pub fn from_udp(udp: udp::Network) -> Self {
		Self(udp, Default::default())
	}

	/// The machine at `ip`, which binds its endpoints' sockets on this network
	pub fn host(&self, ip: IpAddr) -> Host {
		Host {
			network: self.clone(),
			ip,
		}
	}

	/// Bind `addr`, which receives until the socket drops
	///
	/// # Panics
	///
	/// If `addr` is already bound.
	pub fn bind(&self, addr: SocketAddr) -> Socket {
		Socket {
			udp: self.0.bind(addr).unwrap_or_else(|e| panic!("{addr}: {e}")),
			rules: self.1.clone(),
			park: Default::default(),
		}
	}

	/// Bind a direct driver endpoint drawing its seed from this network unless supplied.
	pub fn endpoint(
		&self,
		addr: SocketAddr,
		mut config: super::endpoint::Config,
	) -> Result<super::endpoint::Endpoint, super::endpoint::Error> {
		config.rng_seed.get_or_insert_with(|| self.0.endpoint_seed());
		super::endpoint::Endpoint::new(config, self.bind(addr))
	}

	/// Run `f` on the path from `from` to `to`, to set its impairments or read its queue's stats
	pub fn path<R>(&self, from: SocketAddr, to: SocketAddr, f: impl FnOnce(&mut Path) -> R) -> R {
		self.0.path(from, to, f)
	}
}

/// One machine's address on a [`Network`]
///
/// Set it as [`client::Sim::Host`](crate::client::Sim::Host) or
/// [`server::Config::sim`](crate::server::Config::sim) to bind that side's QUIC endpoint
/// here, on the configured bind port, instead of opening a UDP socket. Each endpoint it binds
/// draws its random seed from the network's, so a seed replays the endpoints too.
#[derive(Clone, Debug)]
pub struct Host {
	network: Network,
	ip: IpAddr,
}

impl Host {
	/// The machine's address
	pub fn ip(&self) -> IpAddr {
		self.ip
	}

	/// This machine once its address changes to `ip`
	pub(crate) fn at(&self, ip: IpAddr) -> Self {
		self.network.host(ip)
	}

	/// Bind `port`, or a free ephemeral one for 0, and draw a seed for the endpoint using it
	pub(crate) fn bind(&self, port: u16) -> io::Result<(Socket, [u8; 32])> {
		let udp = self.network.0.bind(SocketAddr::new(self.ip, port))?;
		Ok((
			Socket {
				udp,
				rules: self.network.1.clone(),
				park: Default::default(),
			},
			self.network.0.endpoint_seed(),
		))
	}
}

/// A QUIC socket with path observations shared across endpoints.
#[derive(Debug)]
pub struct Socket {
	udp: udp::Socket,
	park: Mutex<kio::Park>,
	rules: Arc<Mutex<Rules>>,
}

impl AsyncUdpSocket for Socket {
	fn poll_recv(
		&self,
		cx: &mut Context<'_>,
		bufs: &mut [IoSliceMut<'_>],
		meta: &mut [RecvMeta],
	) -> Poll<io::Result<usize>> {
		let mut park = self.park.lock().unwrap();
		park.poll(cx, |waiter| {
			let mut received = 0;
			for (buf, meta) in bufs.iter_mut().zip(meta.iter_mut()) {
				let Poll::Ready(datagram) = self.udp.poll_recv(waiter) else {
					break;
				};
				let len = datagram.contents.len().min(buf.len());
				buf[..len].copy_from_slice(&datagram.contents[..len]);
				*meta = RecvMeta::default();
				meta.addr = datagram.from;
				meta.len = len;
				meta.stride = len;
				meta.ecn = datagram.ecn.map(super::udp_ecn);
				meta.dst_ip = Some(self.udp.local_addr().ip());
				received += 1;
			}
			if received == 0 {
				return Poll::Pending;
			}
			Poll::Ready(Ok(received))
		})
	}

	fn try_send(&self, transmit: &Transmit<'_>) -> io::Result<()> {
		let segment = transmit.segment_size.unwrap_or(transmit.contents.len()).max(1);
		for contents in transmit.contents.chunks(segment) {
			let from = self.udp.local_addr();
			let to = transmit.destination;
			let mut rules = self.rules.lock().unwrap();
			if let Err(violation) = rules.sent(kio::clock::now(), from, to, contents) {
				panic!("{violation}");
			}
			for arrival in self.udp.send(to, transmit.ecn.map(proto_ecn), contents) {
				rules.received(arrival, from, to, contents);
			}
		}
		Ok(())
	}

	fn poll_writable(&self, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
		Poll::Ready(Ok(()))
	}

	fn local_addr(&self) -> io::Result<SocketAddr> {
		Ok(self.udp.local_addr())
	}

	/// A path carries a datagram whole or, past its MTU, drops it, as a real socket with the
	/// don't-fragment bit set does, so path MTU discovery runs here as it does there.
	fn may_fragment(&self) -> bool {
		false
	}
}

impl From<Socket> for super::endpoint::Socket {
	fn from(socket: Socket) -> Self {
		(Box::new(socket) as Box<dyn AsyncUdpSocket>).into()
	}
}

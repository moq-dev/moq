use std::io;
use std::net::{SocketAddr, UdpSocket};
use std::num::NonZeroU16;

use crate::{Error, Result, quic::Cids};

/// UDP sockets the caller bound, sharing one address, for a worker group to serve in
/// place of binding a steered one.
///
/// Nothing here steers packets. The caller does, such as with its own `SO_REUSEPORT`
/// filter, which has to deliver each connection's packets to the socket at the position
/// named to the generator that issued its connection ID. So the generators come with the
/// sockets: each worker's is built with its position in the list and no
/// [`Shard`](crate::quic::Shard).
#[derive(Debug)]
pub struct External {
	sockets: Vec<UdpSocket>,
	cids: Cids,
	addr: SocketAddr,
}

impl External {
	/// Take `sockets` in worker order, with what builds each worker's generator.
	///
	/// Fails on an empty list, on sockets bound to different addresses, and on one
	/// generator shared by several sockets, which could not tell their workers apart.
	pub fn new(sockets: Vec<UdpSocket>, cids: Cids) -> Result<Self> {
		let first = sockets
			.first()
			.ok_or_else(|| Error::ExternalSockets("no sockets were supplied".into()))?;
		let addr = first.local_addr().map_err(crate::quic::Error::BindSocket)?;
		if u16::try_from(sockets.len()).is_err() {
			return Err(Error::ExternalSockets(format!(
				"{} sockets exceed {} workers",
				sockets.len(),
				u16::MAX
			)));
		}
		for (worker, socket) in sockets.iter().enumerate() {
			let other = socket.local_addr().map_err(crate::quic::Error::BindSocket)?;
			if other != addr {
				return Err(Error::ExternalSockets(format!(
					"worker {worker}'s socket is bound to {other}, not {addr}"
				)));
			}
		}
		if sockets.len() > 1 && cids.shared() {
			return Err(Error::ExternalSockets(
				"every worker needs a connection ID generator of its own: build them with Cids::new".into(),
			));
		}
		Ok(Self { sockets, cids, addr })
	}

	/// The address every socket is bound to.
	pub fn local_addr(&self) -> SocketAddr {
		self.addr
	}

	/// How many workers serve the sockets.
	pub fn count(&self) -> NonZeroU16 {
		let count = u16::try_from(self.sockets.len()).expect("checked by new");
		NonZeroU16::new(count).expect("checked by new")
	}

	/// What builds each worker's connection ID generator.
	pub fn cids(&self) -> &Cids {
		&self.cids
	}

	/// A serving handle for each socket, in worker order. Dropping one leaves the socket
	/// itself bound for as long as this is held.
	pub fn members(&self) -> io::Result<Vec<UdpSocket>> {
		self.sockets.iter().map(UdpSocket::try_clone).collect()
	}
}

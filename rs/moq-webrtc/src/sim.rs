//! WebRTC peers on the seeded UDP network for gateway benchmarks.
use crate::ice;
use kuic::sim::udp;
use std::{io, net::SocketAddr, sync::Arc, task::Poll};

impl ice::Transmit for udp::Socket {
	fn poll_send(&self, _: &kio::Waiter, packet: &kuic_sock::udp::Transmit<'_>) -> Poll<io::Result<()>> {
		self.send(packet.destination, None, packet.contents);
		Poll::Ready(Ok(()))
	}

	fn pin(&self, _: SocketAddr) -> ice::Pin {
		Box::new(())
	}
}

impl ice::Receive for udp::Socket {
	async fn receive(&self, buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
		let packet = self.recv().await;
		buf[..packet.contents.len()].copy_from_slice(&packet.contents);
		Ok((packet.contents.len(), packet.from))
	}
}

/// A simulated client driving the same ICE and DTLS loop as a socket client.
pub struct Peer(ice::Agent);

impl Peer {
	/// Advertise the socket and offer the requested codecs.
	pub fn new(socket: udp::Socket, codecs: &[str0m::format::Codec]) -> Self {
		let addr = socket.local_addr();
		let socket = Arc::new(socket);
		let link = ice::Link::Shared(socket.clone());
		let socket = ice::Socket::new(link, vec![addr], ice::reader(socket)).unwrap();
		let mut rtc = crate::session::rtc_config_with_codecs(codecs)
			.enable_raw_packets(true)
			.build(kio::clock::now().into_std());
		rtc.add_local_candidate(str0m::Candidate::host(addr, "udp").unwrap());
		Self(ice::Agent::with_raw_packets(rtc, socket, true).unwrap())
	}

	/// Apply a signaling change or write media, draining str0m afterwards.
	pub fn rtc(&mut self) -> impl std::ops::DerefMut<Target = str0m::Rtc> + '_ {
		self.0.rtc_mut()
	}

	/// Drive the client until the next event.
	pub async fn event(&mut self) -> str0m::Event {
		self.0.next().await.unwrap()
	}
}

//! str0m peers for tests, and a simulated network to meet the gateway on while signaling in process.

use std::sync::Arc;
use std::time::Duration;

use kio::clock::{self, Instant};
use kuic::sim::udp;
use str0m::change::{SdpAnswer, SdpOffer, SdpPendingOffer};
use str0m::media::{Direction, MediaKind, Mid};
use str0m::{Candidate, Rtc, RtcConfig};

use crate::{Server, ice, session};

/// The one-way delay between the gateway and each peer.
pub(crate) const LATENCY: Duration = Duration::from_millis(10);

/// A gateway on a simulated UDP network.
pub(crate) struct Net {
	network: udp::Network,
	pub(crate) server: Server,
}

impl Net {
	/// Must run inside `#[kio::test]`.
	pub(crate) async fn new() -> Self {
		Self::with_config(Default::default()).await
	}

	/// The same, with a gateway set up by `config`.
	pub(crate) async fn with_config(config: crate::server::Config) -> Self {
		// str0m 0.26 takes a write as due only past its process epoch, which the simulator
		// starts long before.
		#[expect(
			clippy::disallowed_types,
			clippy::disallowed_methods,
			reason = "str0m's epoch is on std's clock"
		)]
		let host = Instant::from_std(std::time::Instant::now());
		clock::sim::advance(host.saturating_duration_since(clock::now())).await;

		let network = udp::Network::new(1);
		let socket = network.bind(([10, 0, 0, 1], 5000).into()).unwrap();
		let server = Server::simulated_with(socket, config).unwrap();
		Self { network, server }
	}

	/// An address of a peer's own, [`LATENCY`] from the gateway.
	pub(crate) fn bind(&self) -> udp::Socket {
		let socket = self.network.bind(([10, 0, 0, 2], 0).into()).unwrap();
		let (peer, gateway) = (socket.local_addr(), self.server.local_addr());
		for (from, to) in [(peer, gateway), (gateway, peer)] {
			self.network.path(from, to, |path| path.latency = LATENCY);
		}
		socket
	}

	/// The same as the socket an agent runs on.
	pub(crate) fn socket(&self) -> ice::Socket {
		let udp = Arc::new(self.bind());
		socket(&udp, udp.clone())
	}
}

/// The socket of an agent that sends from `udp` and hears what `reader` lets through.
pub(crate) fn socket(udp: &Arc<udp::Socket>, reader: Arc<impl ice::Receive>) -> ice::Socket {
	let link = ice::Link::Shared(udp.clone());
	ice::Socket::new(link, vec![udp.local_addr()], ice::reader(reader)).unwrap()
}

/// A peer that offered media and awaits the answer.
pub(crate) struct Offer {
	rtc: Rtc,
	socket: ice::Socket,
	pending: SdpPendingOffer,
	/// The offered lines, in order.
	pub(crate) mids: Vec<Mid>,
}

impl Offer {
	/// Offer `media` from a peer on `socket`.
	pub(crate) fn new(config: RtcConfig, socket: ice::Socket, media: &[(MediaKind, Direction)]) -> (Self, SdpOffer) {
		let mut rtc = config.enable_raw_packets(true).build(clock::now().into_std());
		for addr in socket.locals() {
			rtc.add_local_candidate(Candidate::host(*addr, "udp").unwrap());
		}
		let mut api = rtc.sdp_api();
		let mids = (media.iter())
			.map(|(kind, direction)| api.add_media(*kind, *direction, None, None, None))
			.collect();
		let (sdp, pending) = api.apply().unwrap();
		let offer = Self {
			rtc,
			socket,
			pending,
			mids,
		};
		(offer, sdp)
	}

	/// Drive the peer on `answer`.
	pub(crate) fn accept(mut self, answer: SdpAnswer) -> ice::Agent {
		self.rtc.sdp_api().accept_answer(self.pending, answer).unwrap();
		ice::Agent::with_raw_packets(self.rtc, self.socket, true).unwrap()
	}

	/// The same, on the SDP the gateway returned.
	pub(crate) fn answered(self, response: &crate::Response) -> ice::Agent {
		self.accept(SdpAnswer::from_sdp_string(&response.answer).unwrap())
	}
}

/// One audio line offered by a peer that never sends a datagram.
pub(crate) fn absent(direction: Direction) -> SdpOffer {
	let mut rtc = session::rtc_config().build(clock::now().into_std());
	let mut api = rtc.sdp_api();
	api.add_media(MediaKind::Audio, direction, None, None, None);
	api.apply().unwrap().0
}

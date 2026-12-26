use super::{Source, Viewer, opus_output};
use crate::peer::{LATENCY, Net, Offer};
use crate::{ice, server};
use kio::clock;
use moq_net::stats;
use str0m::media::{Direction, Frequency, MediaKind, MediaTime, Mid};

fn session(registry: &stats::Registry, tier: &'static str) -> stats::Session {
	registry
		.tier(stats::Tier::new(moq_net::Path::from_static(tier)))
		.session(stats::SessionInfo::new(moq_net::Path::from_static("source")))
}

fn presence(registry: &stats::Registry, tier: &str) -> stats::Presence {
	registry
		.snapshot()
		.sessions()
		.into_iter()
		.find(|(key, _)| key.as_str() == tier)
		.unwrap()
		.1
}

/// Negotiate the broadcast `source` of `origin`, which a peer publishes or views as `direction`
/// says. Only the peer knows a candidate at first, so the mux has a route before the server's
/// first check is answered.
pub(super) async fn negotiate(
	net: &Net,
	origin: &moq_net::origin::Producer,
	registry: &stats::Registry,
	direction: Direction,
) -> (ice::Agent, Mid, server::Response) {
	let socket = net.socket().with_stats(&session(registry, "peer"));
	let (offer, sdp) = Offer::new(crate::session::rtc_config(), socket, &[(MediaKind::Audio, direction)]);
	let sdp = sdp.to_sdp_string();
	let stats = session(registry, "gateway");
	let path = moq_net::Path::from_static("source");
	let response = if direction == Direction::SendOnly {
		let publisher = origin.clone().with_stats(stats);
		server::whip::accept(&net.server, server::whip::Request::new(&publisher, path, &sdp)).await
	} else {
		let subscriber = origin.consume().with_stats(stats);
		server::whep::accept(&net.server, server::whep::Request::new(&subscriber, path, &sdp)).await
	}
	.unwrap();
	let mid = offer.mids[0];
	(offer.answered(&response), mid, response)
}

// One Opus packet per frame, at least a 12-byte RTP header and 10-byte SRTP tag.
const PACKET: &[u8] = &[0xfc; 800];
const MEDIA: u64 = 3 * (PACKET.len() as u64 + 12 + 10);

/// A session counts every datagram that crosses its socket, from the handshake on: what its
/// peer counts the other way, for a publisher and for a viewer.
#[kio::test]
async fn a_session_counts_its_peers_datagrams() {
	for direction in [Direction::SendOnly, Direction::RecvOnly] {
		let registry = stats::Registry::new(stats::Config::new());
		let origin = moq_tokio::origin::spawn();
		let mut source = (direction == Direction::RecvOnly).then(|| Source::new(&origin));
		if let Some(source) = &mut source {
			source.push(PACKET);
		}
		let net = Net::new().await;
		let (mut peer, mid, response) = negotiate(&net, &origin, &registry, direction).await;
		let task = clock::sim::spawn(response.run());
		while !peer.rtc().is_connected() {
			peer.next().await.unwrap();
		}
		let mut report = stats::Report::default();
		registry.report(&mut report, clock::now());
		let handshake = (report.sessions.iter())
			.find(|row| row.tier.as_str() == "gateway")
			.unwrap()
			.presence;
		assert!(handshake.wire_rx > 0 && handshake.wire_tx > 0);

		if let Some(source) = &mut source {
			// Keep publishing until the viewer has joined the live edge.
			let three = async {
				let mut frames = 0;
				while frames < 3 {
					if let str0m::Event::MediaData(data) = peer.next().await.unwrap() {
						assert_eq!(&*data.data, PACKET);
						frames += 1;
					}
				}
			};
			source.until(PACKET, three).await;
		} else {
			let output = origin.consume().request("source", None).await.unwrap();
			let pt = (peer.rtc_mut().writer(mid).unwrap().payload_params().next().unwrap()).pt();
			// str0m packetizes one write per timeout and drains ICE, DTLS and RTCP
			// before RTP. With no further input, the last frame fences the whole burst.
			for n in 0..3 {
				let now = clock::now().into_std();
				let time = MediaTime::new(960 * n, Frequency::FORTY_EIGHT_KHZ);
				let mut packet = PACKET.to_vec();
				packet[1] = n as u8;
				(peer.rtc_mut().writer(mid).unwrap())
					.write(pt, now, time, packet)
					.unwrap();
				peer.rtc_mut().handle_input(str0m::Input::Timeout(now)).unwrap();
			}
			let mut track = opus_output(&output).await;
			while track.played().await.unwrap()[1] != 2 {}
		}

		// The peer is still, so the gateway takes in all it sent.
		clock::sleep(LATENCY * 2).await;
		task.abort();
		assert!(task.await.unwrap_err().is_cancelled());
		let gateway = presence(&registry, "gateway");
		assert_eq!(gateway.wire_rx, presence(&registry, "peer").wire_tx);
		peer.settle().await;
		assert_eq!(gateway.wire_tx, presence(&registry, "peer").wire_rx);
		let (before, after) = match source {
			Some(_) => (handshake.wire_tx, gateway.wire_tx),
			None => (handshake.wire_rx, gateway.wire_rx),
		};
		assert!(after >= before + MEDIA, "{direction:?}: {before} to {after}");
	}
}

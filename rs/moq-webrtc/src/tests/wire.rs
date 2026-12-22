use super::{Live, Server, Viewer, opus_output, publish_opus, push, server};
use crate::ice;
use moq_net::stats;
use str0m::media::{Direction, Frequency, MediaKind, MediaTime};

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

/// Exchange SDP directly with the gateway, then use real UDP on both sides.
/// Only the client knows a candidate at first, so the mux has a route before
/// the server's first check is answered.
pub(super) async fn negotiate(
	server: &Server,
	origin: &moq_net::origin::Producer,
	registry: &stats::Registry,
	direction: Direction,
) -> (ice::Agent, str0m::media::Mid, server::Response) {
	let socket = crate::session::bind_udp(Default::default())
		.await
		.unwrap()
		.with_stats(&session(registry, "peer"));
	let mut rtc = crate::session::rtc_config().build(kio::clock::now().into_std());
	let mut api = rtc.sdp_api();
	let mid = api.add_media(MediaKind::Audio, direction, None, None, None);
	let (offer, pending) = api.apply().unwrap();
	let offer = offer.to_sdp_string();
	rtc.add_local_candidate(str0m::Candidate::host(socket.locals()[0], "udp").unwrap());
	let stats = session(registry, "gateway");
	let path = moq_net::Path::from_static("source");
	let response = match direction {
		Direction::SendOnly => {
			let publisher = origin.clone().with_stats(stats);
			server::whip::accept(server, server::whip::Request::new(&publisher, path, &offer)).await
		}
		Direction::RecvOnly => {
			let subscriber = origin.consume().with_stats(stats);
			server::whep::accept(server, server::whep::Request::new(&subscriber, path, &offer)).await
		}
		_ => unreachable!(),
	}
	.unwrap();
	let answer = str0m::change::SdpAnswer::from_sdp_string(&response.answer).unwrap();
	rtc.sdp_api().accept_answer(pending, answer).unwrap();
	(ice::Agent::new(rtc, socket).unwrap(), mid, response)
}

/// [`negotiate`], then run the session until the client connects.
async fn connect(
	server: &Server,
	origin: &moq_net::origin::Producer,
	registry: &stats::Registry,
	direction: Direction,
) -> (
	ice::Agent,
	str0m::media::Mid,
	tokio::task::JoinHandle<crate::Result<()>>,
) {
	let (mut agent, mid, response) = negotiate(server, origin, registry, direction).await;
	let task = tokio::spawn(response.run());
	while !agent.rtc().is_connected() {
		agent.next().await.unwrap();
	}
	(agent, mid, task)
}

// One Opus packet per frame, at least a 12-byte RTP header and 10-byte SRTP tag.
const PACKET: &[u8] = &[0xfc; 800];
const MIN_WIRE: u64 = PACKET.len() as u64 + 12 + 10;

#[tokio::test]
async fn whip_counts_the_publishers_datagrams() {
	kio::clock::host_time();
	let registry = stats::Registry::new(stats::Config::new());
	let origin = moq_tokio::origin::spawn();
	let server = Server::bind("127.0.0.1:0".parse().unwrap(), Default::default())
		.await
		.unwrap();
	let (mut peer, mid, task) = connect(&server, &origin, &registry, Direction::SendOnly).await;
	let mut report = stats::Report::default();
	registry.report(&mut report, kio::clock::now());
	let handshake = report
		.sessions
		.iter()
		.find(|row| row.tier.as_str() == "gateway")
		.unwrap()
		.presence;
	assert!(handshake.wire_rx > 0 && handshake.wire_tx > 0);
	let output = origin.consume().request("source", None).await.unwrap();
	let pt = (peer.rtc_mut().writer(mid).unwrap().payload_params().next().unwrap()).pt();
	// str0m packetizes one write per timeout and drains ICE, DTLS and RTCP
	// before RTP. With no further input, the last frame fences the whole burst.
	for n in 0..3 {
		let time = MediaTime::new(960 * n, Frequency::FORTY_EIGHT_KHZ);
		let mut packet = PACKET.to_vec();
		packet[1] = n as u8;
		peer.rtc_mut()
			.writer(mid)
			.unwrap()
			.write(pt, kio::clock::now().into_std(), time, packet)
			.unwrap();
		peer.rtc_mut()
			.handle_input(str0m::Input::Timeout(kio::clock::now().into_std()))
			.unwrap();
	}
	let mut track = opus_output(&output).await;
	while track.played().await.unwrap()[1] != 2 {}
	task.abort();
	assert!(task.await.unwrap_err().is_cancelled());
	let received = presence(&registry, "gateway").wire_rx;
	assert!(received >= handshake.wire_rx + 3 * MIN_WIRE);
	assert_eq!(received, presence(&registry, "peer").wire_tx);
}

#[tokio::test]
async fn whep_counts_the_viewers_datagrams() {
	kio::clock::host_time();
	let registry = stats::Registry::new(stats::Config::new());
	let origin = moq_tokio::origin::spawn();
	let (_route, mut bridge, _catalog) = publish_opus(&origin, moq_net::Identity::random());
	push(&mut *bridge, 0, PACKET);
	let server = Server::bind("127.0.0.1:0".parse().unwrap(), Default::default())
		.await
		.unwrap();
	let (mut peer, _, task) = connect(&server, &origin, &registry, Direction::RecvOnly).await;
	let before = presence(&registry, "peer").wire_rx;
	// Keep publishing until the viewer has joined the live edge.
	let mut live = Live::new(&mut *bridge);
	live.until(PACKET, async {
		let mut frames = 0;
		while frames < 3 {
			if let str0m::Event::MediaData(data) = peer.next().await.unwrap() {
				assert_eq!(&*data.data, PACKET);
				frames += 1;
			}
		}
	})
	.await;
	task.abort();
	assert!(task.await.unwrap_err().is_cancelled());
	peer.drain_loopback(server.mux().socket().udp()).await;
	let sent = presence(&registry, "gateway").wire_tx;
	assert!(sent >= before + 3 * MIN_WIRE);
	assert_eq!(sent, presence(&registry, "peer").wire_rx);
}

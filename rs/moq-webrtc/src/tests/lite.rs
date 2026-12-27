//! What an accepted session sends, and when a server refuses one.
use std::net::SocketAddr;

use kio::clock;
use moq_net::stats;
use str0m::media::{Direction, MediaKind};

use super::{OPUS_PACKET, Source, TIMEOUT, server, wire};
use crate::peer::Net;

const DIRECTIONS: [Direction; 2] = [Direction::SendOnly, Direction::RecvOnly];

/// An offer of one Opus line from a peer that claims to be at `candidate`.
fn offer(direction: Direction, candidate: SocketAddr) -> String {
	let mut rtc = crate::session::rtc_with_codecs(&[str0m::format::Codec::Opus]);
	rtc.add_local_candidate(str0m::Candidate::host(candidate, "udp").unwrap());
	let mut api = rtc.sdp_api();
	api.add_media(MediaKind::Audio, direction, None, None, None);
	let offer = api.apply().unwrap().0.to_sdp_string();
	assert!(offer.contains("a=candidate:"));
	offer
}

/// WHIP and WHEP answer as ICE-lite agents, and send nothing to the addresses in an offer.
#[kio::test]
async fn an_offered_address_is_never_contacted() {
	let origin = moq_tokio::origin::spawn();
	let mut source = Source::new(&origin);
	source.push(OPUS_PACKET);
	let subscriber = origin.consume();
	let net = Net::new().await;
	for direction in DIRECTIONS {
		let victim = net.bind();
		let offer = offer(direction, victim.local_addr());
		let response = match direction {
			Direction::SendOnly => {
				let path = moq_net::Path::from_static("ingested");
				server::whip::accept(&net.server, server::whip::Request::new(&origin, path, &offer)).await
			}
			_ => {
				let path = moq_net::Path::from_static("source");
				server::whep::accept(&net.server, server::whep::Request::new(&subscriber, path, &offer)).await
			}
		}
		.unwrap();
		assert!(response.answer.contains("\r\na=ice-lite\r\n"), "{}", response.answer);

		// A full agent checks an offered candidate at once.
		tokio::select! {
			_ = kio::wait(|waiter| victim.poll_recv(waiter)) => panic!("the server contacted the victim"),
			ended = response.run() => panic!("the session ended: {ended:?}"),
			_ = clock::sleep(TIMEOUT) => {}
		}
	}
}

/// A policy that excludes the peer's address keeps the session from ever answering it.
#[kio::test]
async fn a_policy_filters_whom_a_session_answers() {
	let registry = stats::Registry::new(stats::Config::new());
	let origin = moq_tokio::origin::spawn();
	let config = server::Config {
		policy: kuic_sock::DialPolicy::public(),
		..Default::default()
	};
	let net = Net::with_config(config).await;
	let (mut peer, _, response) = wire::negotiate(&net, &origin, &registry, Direction::SendOnly).await;
	let connected = response.connected();
	tokio::select! {
		_ = connected.wait() => panic!("a private peer connected"),
		ended = response.run() => panic!("the session ended: {ended:?}"),
		_ = async { while peer.next().await.is_ok() {} } => panic!("the peer ended"),
		_ = clock::sleep(TIMEOUT) => {}
	}
	let snapshot = registry.snapshot();
	let sent = snapshot
		.sessions()
		.into_iter()
		.map(|(tier, presence)| (tier.as_str().to_string(), presence.wire_tx));
	let sent: std::collections::HashMap<_, _> = sent.collect();
	assert!(sent["peer"] > 0, "the peer never asked");
	assert_eq!(sent["gateway"], 0);
}

/// The server's limit refuses an offer once a session is connected, and takes one again when it ends.
#[kio::test]
async fn a_full_server_refuses_offers() {
	let registry = stats::Registry::new(stats::Config::new());
	let origin = moq_tokio::origin::spawn();
	let config = server::Config {
		max_sessions: Some(1),
		..Default::default()
	};
	let net = Net::with_config(config).await;
	let (mut peer, _, response) = wire::negotiate(&net, &origin, &registry, Direction::SendOnly).await;
	// A second offer is fine until the first session connects, and then cannot connect itself.
	let (mut late, _, late_response) = wire::negotiate(&net, &origin, &registry, Direction::SendOnly).await;

	let connected = response.connected();
	let session = clock::sim::spawn(response.run());
	let _peer = clock::sim::spawn(async move { while peer.next().await.is_ok() {} });
	assert!(clock::timeout(TIMEOUT, connected.wait()).await.unwrap());

	let late_connected = late_response.connected();
	let _late = clock::sim::spawn(async move { while late.next().await.is_ok() {} });
	let ended = clock::timeout(TIMEOUT, late_response.run()).await.unwrap();
	assert!(matches!(ended, Err(crate::Error::SessionLimit)), "{ended:?}");
	assert!(!late_connected.wait().await);

	let offer = offer(Direction::SendOnly, "127.0.0.1:9".parse().unwrap());
	let path = moq_net::Path::from_static("ingested");
	let accept = || server::whip::accept(&net.server, server::whip::Request::new(&origin, path.clone(), &offer));
	assert!(matches!(accept().await, Err(crate::Error::SessionLimit)));
	#[cfg(feature = "server")]
	{
		// A dynamic origin would see a request even if negotiation later returned 503.
		let upstream = moq_tokio::origin::spawn();
		let claim = upstream.claim("source", Default::default()).unwrap();
		tokio::select! {
			biased;
			_ = claim.requested() => panic!("a refused offer reached the origin"),
			status = post(&net.server, &upstream, None, &offer) => assert_eq!(status, [503, 503]),
		}
		assert!(claim.poll_requested(&kio::Waiter::noop()).is_pending());
	}

	session.abort();
	let _ = session.await;
	accept().await.expect("the ended session freed its place");
}

/// The status the bundled WHIP and WHEP routers give `offer`, posted from `remote`.
#[cfg(feature = "server")]
async fn post(
	server: &crate::Server,
	origin: &moq_net::origin::Producer,
	remote: Option<SocketAddr>,
	offer: &str,
) -> [u16; 2] {
	use tower::ServiceExt;

	let whip = server.publish_router(origin.clone(), Default::default(), None);
	let whep = server.subscribe_router(origin.consume());
	let send = |router: axum::Router, path: &str, offer: String| {
		let mut request = axum::http::Request::post(path)
			.header("content-type", "application/sdp")
			.body(axum::body::Body::from(offer))
			.unwrap();
		if let Some(remote) = remote {
			request.extensions_mut().insert(axum::extract::ConnectInfo(remote));
		}
		async move { router.oneshot(request).await.unwrap().status().as_u16() }
	};
	[
		send(whip, "/ingested", offer.replace("a=recvonly", "a=sendonly")).await,
		send(whep, "/source", offer.replace("a=sendonly", "a=recvonly")).await,
	]
}

/// The routers refuse an ICE-lite offer as a bad request, and tell offers apart by where they
/// were posted from when the listener says.
#[cfg(feature = "server")]
#[kio::test]
async fn the_routers_refuse_ice_lite_and_note_the_source() {
	let origin = moq_tokio::origin::spawn();
	let mut source = Source::new(&origin);
	source.push(OPUS_PACKET);
	let net = Net::new().await;
	let offer = offer(Direction::SendOnly, "127.0.0.1:9".parse().unwrap());
	let lite = offer.replacen("t=0 0\r\n", "t=0 0\r\na=ice-lite\r\n", 1);
	assert_eq!(post(&net.server, &origin, None, &lite).await, [400, 400]);

	let remote = "[2001:db8:0:1:2:3:4:5]:443".parse().unwrap();
	assert_eq!(post(&net.server, &origin, None, &offer).await, [201, 201]);
	assert_eq!(post(&net.server, &origin, Some(remote), &offer).await, [201, 201]);
	let source = Some("2001:db8:0:1::".parse().unwrap());
	assert_eq!(net.server.mux().pending_sources(), [None, None, source, source]);
}

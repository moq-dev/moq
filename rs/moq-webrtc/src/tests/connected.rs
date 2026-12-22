use futures::FutureExt;
use moq_net::stats;
use str0m::media::{Direction, MediaKind};

use super::{OPUS_PACKET, Server, TIMEOUT, publish_opus, push, server, wire};

async fn bind() -> Server {
	Server::bind("127.0.0.1:0".parse().unwrap(), Default::default())
		.await
		.unwrap()
}

/// Accept a WHIP offer whose encoder never sends a datagram.
async fn accept_absent(server: &Server, ingest: moq_mux::Ingest) -> server::Response {
	let mut rtc = crate::session::rtc_with_codecs(&[str0m::format::Codec::Opus]);
	let mut api = rtc.sdp_api();
	api.add_media(MediaKind::Audio, Direction::SendOnly, None, None, None);
	let offer = api.apply().unwrap().0.to_sdp_string();
	let origin = moq_tokio::origin::spawn();
	let mut request = server::whip::Request::new(&origin, moq_net::Path::from_static("live"), &offer);
	request.ingest = ingest;
	server::whip::accept(server, request).await.unwrap()
}

/// The handle resolves while the session still runs, and stays `true` once it ended.
async fn check_connects(direction: Direction) {
	kio::clock::host_time(); // real sockets
	let registry = stats::Registry::new(stats::Config::new());
	let origin = moq_tokio::origin::spawn();
	let _source = (direction == Direction::RecvOnly).then(|| {
		let mut source = publish_opus(&origin, moq_net::Identity::random());
		push(&mut *source.1, 0, OPUS_PACKET);
		source
	});
	let server = bind().await;
	let (mut peer, _, response) = wire::negotiate(&server, &origin, &registry, direction).await;
	let connected = response.connected();
	let late = connected.clone();
	assert_eq!(connected.wait().now_or_never(), None, "resolved before the session ran");

	let mut session = tokio::spawn(response.run());
	let resolved = kio::clock::timeout(TIMEOUT, async {
		tokio::select! {
			resolved = connected.wait() => resolved,
			ended = &mut session => panic!("the session ended: {ended:?}"),
			_ = async { while peer.next().await.is_ok() {} } => panic!("the peer ended"),
		}
	})
	.await
	.expect("the handle never resolved");
	assert!(resolved);
	assert!(!session.is_finished());

	session.abort();
	assert!(session.await.unwrap_err().is_cancelled());
	assert!(late.wait().await, "a late wait forgot the connection");
}

#[tokio::test]
async fn whip_connects() {
	check_connects(Direction::SendOnly).await;
}

#[tokio::test]
async fn whep_connects() {
	check_connects(Direction::RecvOnly).await;
}

#[tokio::test(start_paused = true)]
async fn an_absent_peer_never_connects() {
	let server = bind().await;
	let response = accept_absent(&server, Default::default()).await;
	let connected = response.connected();
	let (ended, connected) = tokio::join!(response.run(), connected.wait());
	assert!(matches!(ended, Err(crate::Error::IceTimeout)), "{ended:?}");
	assert!(!connected);
}

/// A DELETE before ICE connects resolves the handle at once, not after the WHIP linger.
#[tokio::test(start_paused = true)]
async fn a_delete_resolves_before_the_linger() {
	let server = bind().await;
	let mut ingest = moq_mux::Ingest::default();
	ingest.linger = TIMEOUT * 100;
	let stop = ingest.stop.clone();
	let response = accept_absent(&server, ingest).await;
	let connected = response.connected();
	assert!(server.terminate(&response.resource_id));

	let started = kio::clock::now();
	let session = tokio::spawn(response.run());
	assert!(!connected.wait().await);
	assert_eq!(kio::clock::now(), started, "waited out the linger");
	assert!(!session.is_finished(), "the session did not linger");
	stop.stop();
	session.await.unwrap().unwrap();
}

#[tokio::test(start_paused = true)]
async fn dropping_the_response_resolves() {
	let server = bind().await;
	let response = accept_absent(&server, Default::default()).await;
	let connected = response.connected();
	assert_eq!(connected.wait().now_or_never(), None);
	drop(response);
	assert_eq!(connected.wait().now_or_never(), Some(false));
}

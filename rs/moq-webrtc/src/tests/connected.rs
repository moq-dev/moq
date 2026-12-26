use futures_util::FutureExt;
use kio::clock;
use moq_net::stats;
use str0m::media::Direction;

use super::{OPUS_PACKET, Source, TIMEOUT, server, wire};
use crate::peer::{self, Net};

/// Accept a WHIP offer for `live` whose encoder never sends a datagram.
async fn accept_absent(net: &Net, origin: &moq_net::origin::Producer, ingest: moq_mux::Ingest) -> server::Response {
	let offer = peer::absent(Direction::SendOnly).to_sdp_string();
	let mut request = server::whip::Request::new(origin, moq_net::Path::from_static("live"), &offer);
	request.ingest = ingest;
	server::whip::accept(&net.server, request).await.unwrap()
}

/// The handle resolves while the session still runs, and stays `true` once it ended.
#[kio::test]
async fn a_session_connects() {
	for direction in [Direction::SendOnly, Direction::RecvOnly] {
		let registry = stats::Registry::new(stats::Config::new());
		let origin = moq_tokio::origin::spawn();
		let _source = (direction == Direction::RecvOnly).then(|| {
			let mut source = Source::new(&origin);
			source.push(OPUS_PACKET);
			source
		});
		let net = Net::new().await;
		let (mut peer, _, response) = wire::negotiate(&net, &origin, &registry, direction).await;
		let connected = response.connected();
		let late = connected.clone();
		assert_eq!(connected.wait().now_or_never(), None, "resolved before the session ran");

		let mut session = clock::sim::spawn(response.run());
		let resolved = clock::timeout(TIMEOUT, async {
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
}

/// A session whose peer never shows up times out without connecting, and drops its tracks
/// unfinished rather than ending them cleanly.
#[kio::test]
async fn an_absent_peer_never_connects() {
	let net = Net::new().await;
	let origin = moq_tokio::origin::spawn();
	let response = accept_absent(&net, &origin, Default::default()).await;
	let broadcast = origin.consume().request("live", None).await.unwrap();
	let mut catalog = broadcast
		.track(hang::Catalog::DEFAULT_NAME)
		.unwrap()
		.subscribe(None)
		.await
		.unwrap();
	let connected = response.connected();
	let (ended, connected) = tokio::join!(response.run(), connected.wait());
	assert!(matches!(ended, Err(crate::Error::IceTimeout)), "{ended:?}");
	assert!(!connected);
	let end = loop {
		match catalog.recv_group().await {
			Ok(Some(_)) => continue,
			end => break end.map(|_| ()),
		}
	};
	assert!(matches!(end, Err(moq_net::Error::Dropped)), "{end:?}");
}

/// A DELETE before ICE connects resolves the handle at once, not after the WHIP linger, and so
/// does dropping a response that never ran.
#[kio::test]
async fn an_ended_session_resolves_the_handle_at_once() {
	let net = Net::new().await;
	let origin = moq_tokio::origin::spawn();
	let mut ingest = moq_mux::Ingest::default();
	ingest.linger = TIMEOUT * 100;
	let stop = ingest.stop.clone();
	let response = accept_absent(&net, &origin, ingest).await;
	let connected = response.connected();
	assert!(net.server.terminate(&response.resource_id));

	let started = clock::now();
	let session = clock::sim::spawn(response.run());
	assert!(!connected.wait().await);
	assert_eq!(clock::now(), started, "waited out the linger");
	assert!(!session.is_finished(), "the session did not linger");
	stop.stop();
	session.await.unwrap().unwrap();

	let response = accept_absent(&net, &origin, Default::default()).await;
	let connected = response.connected();
	assert_eq!(connected.wait().now_or_never(), None);
	drop(response);
	assert_eq!(connected.wait().now_or_never(), Some(false));
	net.server.assert_idle();
}

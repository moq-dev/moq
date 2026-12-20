use super::*;

/// A server fed by a dual-stack QUIC listener's port serves an IPv4 viewer through that
/// port: ICE, DTLS, and RTP all cross the listener's socket.
#[tokio::test]
async fn a_whep_viewer_plays_through_a_shared_quic_port() {
	kio::clock::host_time(); // real sockets
	moq_crypto::provider::install_default();
	let origin = moq_tokio::origin::spawn();
	let (_route, mut bridge, _catalog) = publish_opus(&origin, moq_net::Identity::random());
	let mut live = Live::new(&mut *bridge);

	let mut quic = moq_tokio::server::Config::default();
	quic.listen.bind = Some("[::]:0".parse().unwrap());
	quic.listen.tls.generate = vec!["localhost".into()];
	let demux = quic.demux.clone();
	let listener = quic.init().unwrap().listen().await.unwrap();
	let port = listener.local_addr().expect("QUIC listener bound").port();

	let config = server::Config {
		ice_candidates: vec!["127.0.0.1:0".parse().unwrap()],
	};
	let server = Server::feed(demux.webrtc(), config).unwrap();
	assert_eq!(server.local_addr().port(), port);

	let (url, http, mut sessions) = serve_whep_on(server, &origin).await;
	let (viewer, mut played) = raw_view(url).await;
	let session = kio::clock::timeout(TIMEOUT, sessions.recv())
		.await
		.expect("WHEP negotiation timed out")
		.unwrap();
	assert_eq!(live.play(OPUS_PACKET, &mut played).await, OPUS_PACKET);
	assert_eq!(demux.counters().get(moq_tokio::quic::demux::Discard::Unclaimed), 0);

	session.abort();
	let _ = session.await;
	viewer.abort();
	http.abort();
	drop(listener);
}

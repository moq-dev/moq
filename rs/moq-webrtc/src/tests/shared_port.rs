use super::*;

/// A server fed by a dual-stack QUIC listener's port serves an IPv4 viewer through that
/// port: ICE, DTLS, and RTP all cross the listener's socket.
#[tokio::test]
async fn a_whep_viewer_plays_through_a_shared_quic_port() {
	moq_crypto::provider::install_default();
	let (origin, mut source) = live();

	let mut quic = moq_tokio::server::Config::default();
	quic.listen.bind = Some("[::]:0".parse().unwrap());
	quic.listen.tls.generate = vec!["localhost".into()];
	let demux = quic.demux.clone();
	let listener = quic.init().unwrap().listen().await.unwrap();
	let port = listener.local_addr().expect("QUIC listener bound").port();

	let config = server::Config {
		ice_candidates: vec!["127.0.0.1:0".parse().unwrap()],
		..Default::default()
	};
	let server = Server::feed(demux.webrtc(), config).unwrap();
	assert_eq!(server.local_addr().port(), port);

	let mut gateway = Gateway::on(server, &origin, None).await;
	let mut viewer = RawView::new(gateway.url("whep/source")).await;
	let _session = gateway.session().await;
	source.play(OPUS_PACKET, &mut viewer).await;
	assert_eq!(demux.counters().get(moq_tokio::quic::demux::Discard::Unclaimed), 0);
}

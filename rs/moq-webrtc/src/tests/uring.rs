use super::*;

/// A MoQ publisher and an IPv4 WHEP viewer share the dual-stack port a relay serves from
/// io_uring workers, so every packet crosses it once as QUIC and once as WebRTC. ICE, DTLS, and
/// RTP all pass between the workers' threads and this one's session.
#[tokio::test]
async fn a_whep_viewer_plays_a_publisher_on_its_own_port() {
	kio::clock::host_time(); // real sockets
	moq_crypto::provider::install_default();
	match moq_uring::Worker::new(Default::default()) {
		Ok(_) => {}
		Err(moq_uring::Error::Unsupported(reason)) if std::env::var_os("CI_STRICT").is_none() => {
			eprintln!("skipping io_uring WebRTC test: {reason}");
			return;
		}
		Err(err) => panic!("io_uring worker setup failed: {err}"),
	}
	let mut config = moq_relay::test_config();
	config.listen.bind = Some("[::]:0".parse().unwrap());
	config.runtime.workers = moq_relay::runtime::Workers::Count(std::num::NonZeroU16::new(2).unwrap());
	config.runtime.pin = false;
	config.runtime.io_uring = true;
	let mut relay = moq_relay::TestRelay::start(config).await.unwrap();
	let port = relay.quic.port();

	let config = server::Config {
		ice_candidates: vec!["127.0.0.1:0".parse().unwrap()],
	};
	let feed = relay.relay.webrtc().expect("the workers share their port");
	let server = Server::feed(feed, config).unwrap();
	assert_eq!(server.local_addr().port(), port);
	let served = relay.relay.cluster().origin.clone();
	tokio::spawn(relay.relay.run());

	let origin = moq_tokio::origin::spawn();
	let (_route, mut bridge, _catalog) = publish_opus(&origin, moq_net::Identity::random());
	let mut live = Live::new(&mut *bridge);
	let mut client = moq_tokio::connect::Config::default();
	client.tls.insecure = Some(true);
	client.websocket.enabled = Some(false);
	let client = client
		.init(Default::default())
		.unwrap()
		.with_publisher(origin.consume());
	let url: url::Url = format!("https://localhost:{port}").parse().unwrap();
	let _publisher = kio::clock::timeout(TIMEOUT, client.with_reconnect(false).connect(url))
		.await
		.expect("the QUIC handshake hung")
		.expect("the QUIC session failed");
	let mut published = served.consume().follow("source", None).unwrap();
	let published = kio::clock::timeout(TIMEOUT, published.available()).await;
	assert!(published.expect("the publisher never arrived").unwrap().is_some());

	let (url, http, mut sessions) = serve_whep_on(server, &served).await;
	let (viewer, mut played) = live.until(OPUS_PACKET, raw_view(url)).await;
	let session = kio::clock::timeout(TIMEOUT, sessions.recv())
		.await
		.expect("WHEP negotiation timed out")
		.unwrap();
	assert_eq!(live.play(OPUS_PACKET, &mut played).await, OPUS_PACKET);

	session.abort();
	let _ = session.await;
	viewer.abort();
	http.abort();
}

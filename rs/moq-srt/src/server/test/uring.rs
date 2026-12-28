//! The shared-port tests on a relay's io_uring workers, which carry SRT between their own
//! threads' sockets and this one's connections.

use super::*;

/// A running relay whose two io_uring workers serve QUIC, the SRT listener on its port, and that
/// port. `None` on a kernel its workers do not support, unless CI_STRICT.
async fn relay() -> Option<(Server, SocketAddr, origin::Producer)> {
	kio::clock::host_time(); // real sockets
	match moq_uring::Worker::new(Default::default()) {
		Ok(_) => {}
		Err(moq_uring::Error::Unsupported(reason)) if std::env::var_os("CI_STRICT").is_none() => {
			eprintln!("skipping io_uring SRT test: {reason}");
			return None;
		}
		Err(err) => panic!("io_uring worker setup failed: {err}"),
	}
	let mut config = moq_relay::test_config();
	config.runtime.workers = moq_relay::runtime::Workers::Count(std::num::NonZeroU16::new(2).unwrap());
	config.runtime.pin = Some(false);
	config.runtime.io_uring = Some(true);
	let relay = moq_relay::TestRelay::start(config).await.unwrap();
	let server = fed(relay.relay.srt().expect("the workers share their port"));
	let origin = relay.relay.cluster().origin.clone();
	tokio::spawn(relay.relay.run());
	Some((server, relay.quic, origin))
}

#[tokio::test]
async fn srt_shares_the_quic_port() {
	let Some((server, quic, _)) = relay().await else { return };
	srt_shares(server, quic).await;
}

#[tokio::test]
async fn accept_libsrt() {
	let Some((server, ..)) = relay().await else { return };
	accept_libsrt_on(server, libsrt_cases()).await;
}

#[tokio::test]
async fn a_shared_port_sends_payloads_a_quic_path_carries() {
	let Some((server, ..)) = relay().await else { return };
	sends_payloads(server, &Network::Host, SHARED_PAYLOAD).await;
}

#[tokio::test]
async fn a_shared_port_refuses_a_wrong_passphrase() {
	let Some((server, ..)) = relay().await else { return };
	refuses_a_wrong_passphrase(server, &Network::Host).await;
}

/// One port takes a clip in over SRT and gives it back out over both QUIC and SRT.
#[tokio::test]
async fn a_clip_plays_over_moq_and_srt_from_the_port_it_was_published_to() {
	const WAIT: Duration = Duration::from_secs(10);
	let Some((mut server, quic, origin)) = relay().await else {
		return;
	};
	tokio::spawn(async move {
		while let Some(request) = server.accept().await {
			let origin = origin.clone();
			tokio::spawn(async move {
				let name = moq_net::Path::from_static("live");
				match request {
					Request::Publish(publish) => publish.accept(Import::new(&origin, name)).await,
					Request::Play(play) => play.accept(Export::new(&origin.consume(), name)).await,
				}
			});
		}
	});

	let received = moq_tokio::origin::spawn();
	let _session = dial_quic(quic_client().with_subscriber(received.clone()), quic).await;
	let mut publisher = call(&Network::Host, quic, "#!::r=live,m=publish", LATENCY).await;
	let publish = async {
		for payload in CLIP.chunks(SRT_PAYLOAD) {
			let payload = Bytes::from_static(payload);
			publisher.send(kio::clock::now(), payload).await.unwrap();
			kio::clock::sleep(Duration::from_millis(10)).await;
		}
		std::future::pending::<()>().await;
	};
	let play = async {
		assert!(cached(&received.consume(), "live", WAIT).await, "no media over MoQ");
		let mut player = call(&Network::Host, quic, "#!::r=live,m=request", LATENCY).await;
		let (_, payload) = player.recv().await.expect("no media over SRT");
		assert_eq!(payload[0], 0x47, "not a TS packet");
	};
	kio::clock::timeout(WAIT, async {
		tokio::select! {
			() = publish => {}
			() = play => {}
		}
	})
	.await
	.expect("the clip never played");
}

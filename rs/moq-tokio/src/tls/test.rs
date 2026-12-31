use super::*;

/// An `http://` pin bootstrap never overrides explicit trust settings.
#[test]
fn http_bootstrap_yields_to_explicit_trust() {
	assert!(allows_http_bootstrap(&Connect::default()));
	let rooted = Trust::Roots {
		roots: vec!["ca.pem".into()],
		system: false,
	};
	assert!(allows_http_bootstrap(&trusting(rooted)));
	assert!(!allows_http_bootstrap(&trusting(Trust::Fingerprints(vec![[0xab; 32]]))));
	assert!(!allows_http_bootstrap(&trusting(Trust::Insecure)));
	let mut pinned = trusting(Trust::Roots {
		roots: vec!["ca.pem".into()],
		system: false,
	});
	pinned.leaf_pins = Some(LeafPins::new([[0xab; 32]]).unwrap());
	assert!(!allows_http_bootstrap(&pinned));
}

/// A deployed server speaks only qmux-01. A newer server can require qmux-02.
#[tokio::test]
async fn tls_dials_single_version_servers() {
	use moq_net::transport::poll::Session as _;

	kio::clock::host_time(); // real sockets
	let serve = serve();
	let tls = trusting(Trust::Insecure).build().unwrap();
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let addr = listener.local_addr().unwrap();
	let pace = crate::failover::Pace {
		race: crate::connect::DEFAULT_RACE,
		resolution_delay: crate::connect::DEFAULT_RESOLUTION_DELAY,
	};
	for version in [qmux::Version::QMux01, qmux::Version::QMux02] {
		let server = qmux::tls::Server::new(serve.config(Vec::new()).unwrap())
			.with_protocol("moq-lite-06", &[version])
			.require_protocol();
		let accept = async {
			let (stream, _) = listener.accept().await.unwrap();
			crate::spawn_qmux(server.accept(stream).await.unwrap())
		};
		let dial = async {
			crate::tcp::connect_tls(
				format!("tls://{addr}").parse().unwrap(),
				&["moq-lite-06"],
				&tls,
				Some("localhost"),
				&crate::qmux_default(),
				pace,
				&Default::default(),
			)
			.await
			.unwrap()
		};
		let (server, client) = tokio::join!(accept, dial);
		for session in [server, client] {
			assert_eq!(session.protocol(), Some("moq-lite-06"));
			assert_eq!(session.version(), version);
			assert_eq!(session.reliable_reset(), version == qmux::Version::QMux02);
		}
	}
}

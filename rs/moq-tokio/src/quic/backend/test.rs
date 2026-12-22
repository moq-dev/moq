//! The listener's handshake backlog, on a simulated network.

use super::*;
use url::Url;

fn sim_server(
	network: &driver::sim::Network,
	addr: net::SocketAddr,
) -> Server {
	let config = listen::Config {
		bind: Some(listen::Bind::Addr(addr)),
		tls: crate::tls::generated(),
		..Default::default()
	};
	let tls = config.tls.load().unwrap();
	Server::new(Options {
		config,
		quic: Default::default(),
		member: None,
		tls,
		demux: Default::default(),
		sim: Some(network.host(addr.ip())),
	})
	.expect("sim server init")
}

fn sim_client(
	network: &driver::sim::Network,
	bind: net::SocketAddr,
	fingerprints: Vec<String>,
) -> (Client, rustls::ClientConfig) {
	let mut tls_config = crate::tls::Connect::default();
	tls_config.fingerprint = fingerprints;
	let config = connect::Config {
		bind: Some(bind),
		tls: tls_config,
		..Default::default()
	};
	let tls = config.tls.build().expect("tls config");
	let client = Client::simulated(
		&config,
		&crate::quic::Config::default(),
		tls.crypto_provider().clone(),
		network.host(bind.ip()),
	)
	.expect("sim client init");
	(client, tls)
}

/// Dial `server` from `source` in the background, over a path with `latency` each way.
///
/// Resolves to how long the handshake took, once it completes.
fn sim_dial(
	network: &driver::sim::Network,
	server: &Server,
	source: net::SocketAddr,
	latency: Duration,
) -> impl std::future::Future<Output = Result<Duration>> + use<> {
	let addr = server.local_addr();
	for (from, to) in [(source, addr), (addr, source)] {
		network.path(from, to, |path| path.latency = latency);
	}
	let (client, tls) = sim_client(network, source, server.certificates().fingerprints());
	let url: Url = format!("moqt://{addr}/public").parse().unwrap();
	let dial = kio::clock::sim::spawn(async move {
		let start = kio::clock::Instant::now();
		let versions = moq_net::Versions::default();
		client.connect(&tls, url.into(), &versions).await?;
		Ok(kio::clock::Instant::now() - start)
	});
	async move { dial.await.expect("dial task") }
}

/// Unproven peers fill only their own budget: past it a client pays a Retry and lands in the
/// validated one, which is bounded too.
#[test]
fn public_backlog_sends_retry_only_once_full() {
	const LATENCY: Duration = Duration::from_millis(50);
	const RTT: Duration = Duration::from_millis(100);
	const LIMIT: Duration = Duration::from_secs(5);

	kio::clock::sim::run(async {
		let network = driver::sim::Network::new(3);
		let mut server = sim_server(&network, "10.0.0.1:443".parse().unwrap());
		server.set_backlog(1);
		let versions = moq_net::Versions::default();
		let dial = |source: &str| sim_dial(&network, &server, source.parse().unwrap(), LATENCY);
		let admit = || async {
			kio::clock::timeout(LIMIT, server.accept_with_admission())
				.await
				.expect("nothing was admitted")
				.expect("listener closed")
		};

		// 1. Under the bound, a client is admitted on its first Initial.
		let dialed = dial("10.0.0.2:1000");
		let (incoming, permit) = admit().await;
		assert!(!incoming.address_validated(), "a Retry was sent under the bound");
		let _first = super::accept(incoming, versions.alpns(), server.tls.clone())
			.await
			.expect("first handshake");
		drop(permit);
		let direct = dialed.await.expect("first dial");

		// 2. A handshake that never proves its address holds the unvalidated budget.
		let _stalled = dial("10.0.0.3:1000");
		let _unvalidated = admit().await;

		// 3. The next client is asked for its address, and then admitted.
		let dialed = dial("10.0.0.4:1000");
		let (incoming, permit) = admit().await;
		assert!(incoming.address_validated(), "admitted without proving its address");
		let _second = super::accept(incoming, versions.alpns(), server.tls.clone())
			.await
			.expect("handshake after a Retry");
		drop(permit);
		let retried = dialed.await.expect("dial after a Retry");
		assert!(
			retried.saturating_sub(direct) > RTT / 2,
			"a Retry costs a round trip (direct={direct:?}, retried={retried:?})"
		);

		// 4. A stalled validated handshake fills the other budget, so nothing more is admitted.
		let _stalled = dial("10.0.0.5:1000");
		let validated = admit().await;
		assert!(validated.0.address_validated());
		let dialed = dial("10.0.0.6:1000");
		assert!(
			kio::clock::timeout(LIMIT, server.accept_with_admission())
				.await
				.is_err(),
			"both budgets are full"
		);

		// 5. The dropped client retransmits, and lands once a handshake ends.
		drop(validated);
		let (incoming, _permit) = admit().await;
		assert_eq!(incoming.remote_address(), "10.0.0.6:1000".parse().unwrap());
		let _third = super::accept(incoming, versions.alpns(), server.tls.clone())
			.await
			.expect("handshake once a slot is free");
		dialed.await.expect("dial once a slot is free");

		server.shutdown().await;
	});
}

/// A flood of attempts over the bound yields to the rest of the accept loop before it is drained.
#[test]
fn rejected_attempts_yield_to_the_accept_loop() {
	use futures::FutureExt;

	kio::clock::sim::run(async {
		let network = driver::sim::Network::new(4);
		let mut server = sim_server(&network, "10.0.0.1:443".parse().unwrap());
		server.set_backlog(0);

		let mut tls = crate::tls::Connect::default();
		tls.fingerprint = server.certificates().fingerprints();
		let config = driver::client::Config::new(Arc::new(tls.build().expect("tls config")));
		let client = network
			.endpoint("10.0.0.2:1000".parse().unwrap(), driver::endpoint::Config::default())
			.expect("client endpoint");
		let _dials: Vec<_> = (0..100)
			.map(|_| client.connect(&config, server.local_addr(), "localhost").unwrap())
			.collect();
		kio::clock::sleep(Duration::from_millis(500)).await;

		assert!(server.accept_with_admission().now_or_never().is_none());
		assert!(
			server.quic.wait_queued().now_or_never().is_some(),
			"one poll drained the whole flood"
		);
	});
}

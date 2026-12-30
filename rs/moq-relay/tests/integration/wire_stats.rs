//! Transport wire counters across the shared-runtime and io_uring listener boundary.

use moq_net::stats::{Presence, Registry, Tier};
use moq_relay::Relay;
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_secs(10);

fn presence(registry: &Registry) -> Presence {
	registry
		.snapshot()
		.sessions()
		.into_iter()
		.find(|(tier, _)| *tier == Tier::default())
		.map_or(Presence::default(), |(_, value)| value)
}

async fn wire_sources(io_uring: bool, full: bool) {
	kio::clock::host_time(); // a real relay on real sockets
	// Process-wide: another test in this binary may have installed it first.
	moq_tokio::crypto::install_default();
	let mut config = crate::relay_config();
	config.listen.config.bind = Some("127.0.0.1:0".parse().unwrap());
	config.listen.config.tls.generate = vec!["localhost".into()];
	// Keep TCP plaintext explicitly. A configured [listen.tls] identity otherwise enables TLS.
	// The WebSocket upgrade and byte streams still count their qmux bytes through the kernel.
	config.listen.config.tcp.bind = Some("127.0.0.1:0".parse().unwrap());
	config.listen.config.tcp.tls = Some(false);
	config.web.http.listen = Some("127.0.0.1:0".parse().unwrap());
	config.auth.public = vec![moq_auth::Prefix::all()];
	config.internal.listen = Some("127.0.0.1:0".parse().unwrap());
	config.drain_timeout = Some(Duration::ZERO.into());
	if io_uring {
		config.runtime.workers = moq_relay::runtime::Workers::Count(std::num::NonZeroU16::new(1).unwrap());
		config.runtime.pin = Some(false);
		config.runtime.io_uring = Some(true);
	}
	let builder = Relay::builder(config);
	let builder = if full {
		builder.with_stats(Registry::new(Default::default()))
	} else {
		builder
	};
	let relay = builder.load().await.unwrap().with_signals(false);
	// A custom registry overrides the internal listener's default.
	assert_eq!(
		relay.config().stats.mode,
		(!full).then_some(moq_relay::stats::Mode::Aggregate)
	);
	let addr = relay.quic_addr().unwrap();
	let tcp = relay.tcp_addr().unwrap();
	let ws = relay.web_addrs().http.unwrap();
	let metrics = format!("http://{}/metrics", relay.internal().addr().unwrap());
	let registry = relay.cluster().stats.clone();
	let trigger = relay.shutdown_trigger().clone();
	let ready = relay.ready();
	let running = tokio::spawn(relay.run());
	ready.wait().await.expect("relay ready");
	// Both adapters must expose UDP totals without asking Session::stats(),
	// which would arm a periodic sampler. Snapshot reads the source directly.
	// Only Linux's TCP_INFO counts bytes; elsewhere a byte stream's session contributes zero.
	let streams: &[&str] = if cfg!(target_os = "linux") { &["tcp", "ws"] } else { &[] };
	let http = reqwest::Client::new();
	for scheme in ["moql", "https"].iter().chain(streams) {
		let mut client = moq_tokio::connect::Config::default();
		client.tls.insecure = Some(true);
		client.bind = Some("127.0.0.1:0".parse().unwrap());
		let client = client.init(Default::default()).unwrap();
		let addr = match *scheme {
			"tcp" => tcp,
			"ws" => ws,
			_ => addr,
		};
		// A closed session's final count stays in the row, so each must add to what's there.
		let base = presence(&registry);
		let url: url::Url = format!("{scheme}://{addr}/wire").parse().unwrap();
		let connection = kio::clock::timeout(TIMEOUT, client.with_reconnect(false).connect(url))
			.await
			.unwrap()
			.unwrap();
		let before = kio::clock::timeout(TIMEOUT, async {
			loop {
				let row = presence(&registry);
				if row.active() == 1
					&& row.wire_tx > base.wire_tx
					&& row.wire_rx > base.wire_rx
					&& registry.snapshot().control().iter().any(|(_, class, bytes)| {
						*class == moq_net::stats::Message::Session && bytes.tx > 0 && bytes.rx > 0
					}) {
					break row;
				}
				tokio::task::yield_now().await;
			}
		})
		.await
		.expect("admitted session has direct wire counters");
		let body = http
			.get(&metrics)
			.send()
			.await
			.unwrap()
			.error_for_status()
			.unwrap()
			.text()
			.await
			.unwrap();
		assert_eq!(
			body.lines()
				.any(|line| line == r#"moq_relay_tokio_tx_oversized_total{worker="0"} 0"#),
			!io_uring,
			"{body}"
		);
		for direction in ["tx", "rx"] {
			let prefix = format!("moq_relay_wire_{direction}_bytes_total{{tier=\"\"}} ");
			let total: u64 = body
				.lines()
				.find_map(|line| line.strip_prefix(&prefix))
				.expect("wire metric")
				.parse()
				.unwrap();
			assert!(total > 0, "live {scheme} transport must reach the ops endpoint: {body}");
		}
		for direction in ["tx", "rx"] {
			let prefix = format!("moq_relay_control_{direction}_bytes_total{{tier=\"\",class=\"session\"}} ");
			let total: u64 = body
				.lines()
				.find_map(|line| line.strip_prefix(&prefix))
				.expect("control metric")
				.parse()
				.unwrap();
			assert!(total > 0, "{scheme}: {body}");
		}
		drop(connection);
		let after = kio::clock::timeout(TIMEOUT, async {
			loop {
				let row = presence(&registry);
				if row.active() == 0 {
					break row;
				}
				tokio::task::yield_now().await;
			}
		})
		.await
		.expect("dropping the client closes its stats context");
		assert!(after.wire_tx >= before.wire_tx && after.wire_rx >= before.wire_rx);
		assert_eq!(presence(&registry), after, "a closed source is unregistered");
	}
	trigger.start();
	kio::clock::timeout(TIMEOUT, running).await.unwrap().unwrap().unwrap();
}

#[tokio::test]
async fn native_sessions_supply_direct_wire_counters() {
	wire_sources(false, false).await;
	wire_sources(false, true).await;
}

#[cfg(uring)]
#[tokio::test]
async fn uring_sessions_supply_direct_wire_counters() {
	if !crate::runtime_uring::supported() {
		return;
	}

	wire_sources(true, true).await;
}

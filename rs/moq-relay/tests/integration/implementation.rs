//! The relay names itself in SETUP unless the operator renames or omits it, and the
//! auth request carries what the dialing side advertised.

use std::time::Duration;

use moq_relay::{Config, Relay};

const TIMEOUT: Duration = Duration::from_secs(10);

/// What the relay advertises when the operator sets nothing.
fn relay_default() -> String {
	format!("moq-relay/{} {}", env!("CARGO_PKG_VERSION"), moq_net::IMPLEMENTATION)
}

/// A relay on a loopback TCP listener, configured by `set`, whose admissions the test decides.
async fn spawn_relay(
	linked: bool,
	name: Option<&str>,
	set: impl FnOnce(&mut Config),
) -> (u16, moq_relay::auth::Admissions, tokio::task::JoinHandle<()>) {
	let _ = rind_rustls::default_provider().install_default();
	let mut config = crate::relay_config();
	config.kixel.enabled = Some(linked);
	config.listen.config.version = vec!["moq-lite-07".parse().expect("lite-07")];
	config.connect.version = config.listen.config.version.clone();
	config.listen.config.tcp.bind = Some("127.0.0.1:0".parse().expect("parse bind"));
	set(&mut config);
	let mut relay = Relay::builder(config);
	if let Some(name) = name {
		relay = relay.with_implementation(name);
	}
	let mut relay = relay.load().await.expect("load relay").with_signals(false);
	let port = relay.tcp_addr().expect("TCP listener is configured").port();
	let admissions = relay.admissions().expect("embedded auth");
	let task = tokio::spawn(async move {
		let _ = relay.run().await;
	});
	(port, admissions, task)
}

/// Admit the next session, returning the implementation its auth request carried.
async fn admit_next(admissions: &mut moq_relay::auth::Admissions) -> Option<String> {
	let admission = kio::clock::timeout(TIMEOUT, admissions.next())
		.await
		.expect("admission timeout")
		.expect("admission");
	let implementation = admission.request.implementation.clone();
	let all = moq_auth::Prefixes::all();
	admission.grant(moq_auth::lease::Consumer::fixed(moq_auth::Grant::new(all.clone(), all)));
	implementation
}

#[tokio::test]
async fn the_relay_and_client_exchange_implementations() {
	exchange(false).await;
}

#[tokio::test]
async fn the_relay_and_a_linked_client_exchange_implementations() {
	exchange(true).await;
}

/// Check the client-facing SETUP and use the same default and overridden
/// listeners to check what the cluster dial advertises to its upstream.
async fn exchange(linked: bool) {
	kio::clock::host_time();
	let (port, mut upstream, server) = spawn_relay(linked, None, |_| {}).await;
	check_client(linked, port, &mut upstream, Some(relay_default())).await;

	let (edge, mut admissions, downstream) = spawn_relay(linked, Some("edge/1"), |config| {
		config.cluster.connect = vec![moq_relay::cluster::Peer::new(format!("tcp://127.0.0.1:{port}"))];
	})
	.await;
	assert_eq!(admit_next(&mut upstream).await.as_deref(), Some("edge/1"));
	check_client(linked, edge, &mut admissions, Some("edge/1".to_string())).await;
	downstream.abort();
	server.abort();

	let (port, mut admissions, relay) = spawn_relay(linked, Some(""), |_| {}).await;
	check_client(linked, port, &mut admissions, None).await;
	relay.abort();
}

async fn check_client(linked: bool, port: u16, admissions: &mut moq_relay::auth::Admissions, expected: Option<String>) {
	let (session, driver) = if linked {
		let url: url::Url = format!("tcp://127.0.0.1:{port}").parse().expect("url");
		let dialed = kio::clock::timeout(TIMEOUT, crate::client().link(url, Default::default()))
			.await
			.expect("dial timeout")
			.expect("dial a link");
		let moq = moq_net::link::Service::new().with_implementation("app/1 moq-net-rs/9");
		let link = dialed.start(moq.config().expect("config")).expect("start the link");
		moq.start(&link, kio::clock::now()).expect("start MoQ")
	} else {
		let (transport, driver) = qmux::tcp::connect(("127.0.0.1", port), {
			let mut config = qmux::Config::new(qmux::Version::QMux01);
			config.protocol = qmux::Protocol::Negotiate(vec!["moq-lite-07".into()]);
			config
		})
		.await
		.expect("connect TCP");
		tokio::spawn(driver);
		moq_net::Client::new()
			.with_versions("moq-lite-07".parse::<moq_net::Version>().expect("lite-07").into())
			.with_implementation("app/1 moq-net-rs/9")
			.connect(moq_net::clock::Instant::now(), transport)
			.await
			.expect("client handshake")
	};
	tokio::spawn(moq_net::clock::run(driver));

	assert_eq!(
		admit_next(admissions).await.as_deref(),
		Some("app/1 moq-net-rs/9"),
		"{expected:?}"
	);
	let seen = kio::clock::timeout(TIMEOUT, session.peer_implementation())
		.await
		.expect("relay SETUP timeout");
	assert_eq!(seen, expected, "{expected:?}");
}

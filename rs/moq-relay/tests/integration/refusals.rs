//! Sessions admission refuses reach `/metrics` by reason, through a real relay
//! over QUIC and WebSocket.

use std::net::SocketAddr;
use std::time::Duration;

use moq_relay::{Config, Relay};

use crate::{certificate, client};

const TIMEOUT: Duration = Duration::from_secs(10);

/// QUIC and HTTP on ephemeral ports, `/metrics` on the internal listener, and no
/// admission configured: each test sets its own. WebSocket is served only when `ws`,
/// on the HTTP port. A QUIC dial's WebSocket fallback goes to the QUIC port, where
/// nothing listens over TCP, so it cannot reach admission and count a second time.
pub(crate) fn config(dir: &std::path::Path, ws: bool) -> Config {
	let (cert, key) = certificate(dir);
	let mut config = crate::relay_config();
	config.listen.config.bind = Some("127.0.0.1:0".parse().unwrap());
	config.listen.config.tls.cert = vec![cert];
	config.listen.config.tls.key = vec![key];
	config.web.http.listen = Some("127.0.0.1:0".parse().expect("parse http"));
	config.web.ws = Some(ws);
	config.internal.listen = Some("127.0.0.1:0".parse().unwrap());
	config.drain_timeout = Some((Duration::ZERO).into());
	config
}

struct Running {
	stats: moq_net::stats::Registry,
	origin: moq_net::origin::Consumer,
	quic: SocketAddr,
	http: SocketAddr,
	metrics: String,
	trigger: moq_relay::shutdown::Trigger,
	running: tokio::task::JoinHandle<anyhow::Result<()>>,
}

async fn start(config: Config) -> Running {
	launch(Relay::builder(config), None).await
}

async fn launch(builder: moq_relay::Builder, publish_depth: Option<usize>) -> Running {
	let _ = rind_rustls::default_provider().install_default();
	let relay = builder.load().await.expect("load relay").with_signals(false);
	let stats = relay.cluster().stats.clone();
	let origin = relay.cluster().origin.consume();
	let quic = relay.quic_addr().expect("quic listener bound");
	let http = relay.web_addrs().http.expect("http listener bound");
	let internal = relay.internal().addr().expect("internal listener bound");
	let trigger = relay.shutdown_trigger().clone();
	let ready = relay.ready();
	let running = match publish_depth {
		Some(depth) => crate::run_with_stats(relay, "test", depth, Duration::from_millis(50)),
		None => tokio::spawn(relay.run()),
	};
	ready.wait().await.expect("relay ready");
	Running {
		stats,
		origin,
		quic,
		http,
		metrics: format!("http://{internal}/metrics"),
		trigger,
		running,
	}
}

impl Running {
	async fn stop(self) {
		self.trigger.start();
		kio::clock::timeout(TIMEOUT, self.running)
			.await
			.expect("run did not return after the shutdown trigger")
			.expect("run panicked")
			.expect("run returned an error after shutdown");
	}

	/// The `/metrics` count for one refusal reason.
	async fn refused(&self, reason: &str) -> u64 {
		let body = reqwest::get(&self.metrics)
			.await
			.expect("scrape")
			.text()
			.await
			.expect("metrics body");
		let row = format!("moq_relay_sessions_refused_total{{reason=\"{reason}\"}} ");
		body.lines()
			.find_map(|line| line.strip_prefix(row.as_str()))
			.unwrap_or_else(|| panic!("no {reason} row in /metrics:\n{body}"))
			.parse()
			.expect("refusal count")
	}
}

/// Dial `url` as a publisher or a subscriber and require the relay to refuse.
/// A client may finish connecting before the relay's verdict lands, so a session
/// that closes promptly counts as refused too.
async fn assert_refused(url: url::Url, publisher: bool) {
	let origin = moq_tokio::origin::spawn();
	let client = match publisher {
		true => client().with_publisher(origin.consume()),
		false => client().with_subscriber(origin),
	};
	let connected = kio::clock::timeout(TIMEOUT, client.with_reconnect(false).connect(url))
		.await
		.expect("connect timeout");
	if let Ok(session) = connected {
		// How it closed does not matter here; /metrics says why.
		let _ = kio::clock::timeout(TIMEOUT, session.closed())
			.await
			.expect("the relay kept a session it should refuse");
	}
}

/// Count path refusals and publishing without a grant separately, with stats disabled.
#[tokio::test]
async fn admission_refusals_are_counted_by_reason() {
	let dir = tempfile::tempdir().expect("tempdir");
	let mut config = config(dir.path(), true);
	config.auth.public_subscribe = vec!["anon".parse().unwrap()];
	config.stats.mode = Some(moq_relay::stats::Mode::Off);
	let relay = start(config).await;
	assert!(
		!relay.stats.is_enabled(),
		"explicit off overrides the internal-listen default"
	);

	assert_eq!(relay.refused("refused").await, 0);
	for (index, url) in [
		format!("https://{}/rooms", relay.quic),
		format!("ws://{}/rooms", relay.http),
	]
	.into_iter()
	.enumerate()
	{
		assert_refused(url.parse().unwrap(), false).await;
		assert_eq!(relay.refused("refused").await, index as u64 + 1, "{url}");
		assert_eq!(relay.refused("forbidden").await, 0, "{url}");
	}

	assert_refused(format!("https://{}/anon", relay.quic).parse().unwrap(), true).await;
	assert_eq!(relay.refused("forbidden").await, 1);
	assert_eq!(relay.refused("refused").await, 2);
	relay.stop().await;
}

/// The LAN proof rides in the dialed path. Even a rejected proof must stay
/// private when the empty label's subscribers see the membership refusal.
#[tokio::test]
async fn membership_and_peer_closes_are_counted_separately() {
	let dir = tempfile::tempdir().unwrap();
	let mut config = config(dir.path(), false);
	config.auth.public = vec![moq_auth::Prefix::all()];
	let relay = launch(Relay::builder(config).with_stats(crate::stats_registry()), Some(0)).await;
	let broadcast = relay
		.origin
		.follow(".stats/node/test", None)
		.unwrap()
		.available()
		.await
		.unwrap()
		.unwrap();
	let mut outcomes = broadcast.track("outcomes.json").unwrap().subscribe(None).await.unwrap();
	let url = format!("https://{}/.cluster/private-proof", relay.quic);
	assert_refused(url.parse().unwrap(), false).await;
	assert_eq!(relay.refused("membership").await, 1);
	assert_eq!(relay.refused("refused").await, 0);
	let frame = kio::clock::timeout(TIMEOUT, async {
		let mut group = outcomes.recv_group().await.unwrap().unwrap();
		group.read_frame().await.unwrap().unwrap()
	})
	.await
	.expect("membership refusal");
	assert!(!std::str::from_utf8(&frame.payload).unwrap().contains("private-proof"));
	let event: moq_net::stats::Outcome = serde_json::from_slice(&frame.payload).unwrap();
	let moq_net::stats::Outcome::Refused {
		reason,
		endpoint: Some(endpoint),
		..
	} = event
	else {
		panic!("missing membership endpoint")
	};
	assert_eq!(reason, moq_net::stats::RefusalKind::Membership);
	assert_eq!(endpoint.path, "/.cluster");
	assert_eq!(endpoint.transport, "webtransport");

	// Typed peer closes over the same listener feed failure stats, each under its own kind.
	use moq_net::stats::{Failure, Outcome};
	let consumer = moq_stats::Consumer::new(broadcast);
	let mut totals = consumer.totals().unwrap();
	let mut outcomes = consumer.outcomes(moq_net::Path::empty()).unwrap();
	let mut seen = Vec::new();
	for (index, (error, kind)) in [
		(moq_net::Error::Stream(moq_net::StreamError::Cancel), None),
		(
			moq_net::Error::Stream(moq_net::StreamError::App(42)),
			Some(Failure::Application),
		),
		(moq_net::Error::ProtocolViolation, Some(Failure::ProtocolViolation)),
		(
			moq_net::Error::Session(moq_net::SessionError::MalformedAuthToken),
			Some(Failure::Unauthorized),
		),
		(moq_net::Error::TooManyRequests, Some(Failure::TooManyRequests)),
	]
	.into_iter()
	.enumerate()
	{
		let connection = client()
			.with_reconnect(false)
			.connect(format!("https://{}/", relay.quic).parse::<url::Url>().unwrap());
		let session = connection.await.unwrap();
		session.abort(error);
		seen.extend(kind);
		kio::clock::timeout(TIMEOUT, async {
			loop {
				let frame = totals.next().await.unwrap().unwrap();
				if let Some(total) = frame.get("")
					&& total.sessions.sessions_ended > index as u64
				{
					for kind in Failure::ALL {
						let expected = seen.iter().filter(|seen| *seen == kind).count() as u64;
						assert_eq!(total.sessions.sessions_failed.count(*kind), expected, "{kind:?}");
					}
					break;
				}
			}
			// The clean close leaves no record, so the next failure is this close's.
			while let Some(kind) = kind {
				if let Outcome::Failed { reason, .. } = outcomes.next().await.unwrap().unwrap() {
					assert_eq!(reason, kind);
					break;
				}
			}
		})
		.await
		.expect("peer close reaches the session stats");
	}
	let metrics = reqwest::get(&relay.metrics).await.unwrap().text().await.unwrap();
	for kind in ["application", "protocol_violation", "unauthorized", "too_many_requests"] {
		let row = format!("moq_relay_sessions_failed_total{{tier=\"\",kind=\"{kind}\"}} 1");
		assert!(metrics.lines().any(|line| line == row), "no {row} in:\n{metrics}");
	}
	relay.stop().await;
}

/// An auth server whose connection fails is `unavailable`, apart from a refusal.
#[tokio::test]
async fn unavailable_auth_server_is_counted() {
	moq_tokio::crypto::install_default();
	// Listen to reserve the port on every OS, then hang up before answering HTTP.
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
		.await
		.expect("auth listener");
	let address = listener.local_addr().expect("reserved address");
	assert!(
		std::net::TcpListener::bind(address).is_err(),
		"auth port must stay reserved"
	);
	let mut tasks = tokio::task::JoinSet::new();
	tasks.spawn(async move {
		loop {
			let (stream, _) = listener.accept().await.expect("accept auth connection");
			drop(stream);
		}
	});
	let auth_url = format!("http://{address}/");
	assert!(reqwest::get(&auth_url).await.is_err(), "auth endpoint must fail HTTP");

	let dir = tempfile::tempdir().expect("tempdir");
	let mut config = config(dir.path(), false);
	config.auth.url = Some(auth_url.parse().unwrap());
	let relay = start(config).await;

	assert_refused(format!("https://{}/rooms", relay.quic).parse().unwrap(), false).await;
	assert_eq!(relay.refused("unavailable").await, 1);
	assert_eq!(relay.refused("refused").await, 0);
	relay.stop().await;
}

/// An auth server that rejects the relay's own secret is `unavailable`: it judged no client.
#[tokio::test]
async fn a_wrong_auth_secret_is_counted_as_unavailable() {
	let server = moq_auth::serve::Server::new(moq_auth::serve::Policy::default())
		.unwrap()
		.with_secret("right")
		.unwrap();
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
		.await
		.expect("auth listener");
	let address = listener.local_addr().expect("auth address");
	let mut tasks = tokio::task::JoinSet::new();
	tasks.spawn(async move { axum::serve(listener, server.router()).await });

	let dir = tempfile::tempdir().expect("tempdir");
	let mut config = config(dir.path(), false);
	config.auth.url = Some(format!("http://relay:wrong@{address}/").parse().unwrap());
	let relay = start(config).await;

	assert_refused(format!("https://{}/rooms", relay.quic).parse().unwrap(), false).await;
	assert_eq!(relay.refused("unavailable").await, 1);
	assert_eq!(relay.refused("refused").await, 0);
	relay.stop().await;
}

/// A refusal creates the root stats group even when no session was ever admitted.
#[tokio::test]
async fn refused_only_stats_depth_one_has_root_totals_and_shared_embedder_metrics() {
	use moq_net::stats::{RefusalKind, Tier};
	let dir = tempfile::tempdir().unwrap();
	let mut config = config(dir.path(), false);
	config.auth.public = vec!["anon".parse().unwrap()];
	let relay = launch(Relay::builder(config).with_stats(crate::stats_registry()), Some(1)).await;
	assert_refused(format!("https://{}/rooms", relay.quic).parse().unwrap(), false).await;
	assert_eq!(
		relay.refused("refused").await,
		1,
		"native admission counts exactly once"
	);
	let broadcast = kio::clock::timeout(
		TIMEOUT,
		relay.origin.follow(".stats/node/test", None).unwrap().available(),
	)
	.await
	.unwrap()
	.unwrap()
	.unwrap();
	let consumer = moq_stats::Consumer::new(broadcast);
	let mut totals = consumer.totals().unwrap();
	kio::clock::timeout(TIMEOUT, async {
		loop {
			let frame = totals.next().await.unwrap().unwrap();
			if frame
				.get("")
				.is_some_and(|total| total.sessions.sessions_refused.refused == 1)
			{
				break;
			}
		}
	})
	.await
	.expect("refusal-only root totals");
	relay
		.stats
		.tier(Tier::new(moq_net::Path::from_static("gateway")))
		.refuse(moq_net::stats::Refusal::new(
			moq_net::Path::from_static("tenant"),
			RefusalKind::Forbidden,
		));
	assert_eq!(
		relay.refused("forbidden").await,
		1,
		"embedder stats and metrics share the counter"
	);
	let _session = relay
		.stats
		.tier(Tier::new(moq_net::Path::from_static("gateway")))
		.session(moq_net::stats::SessionInfo::new(moq_net::Path::empty()));
	let metrics = reqwest::get(&relay.metrics).await.unwrap().text().await.unwrap();
	assert!(
		metrics
			.lines()
			.any(|row| row == r#"moq_relay_sessions_opened_total{tier="gateway"} 1"#),
		"{metrics}"
	);
	kio::clock::timeout(TIMEOUT, async {
		loop {
			let frame = totals.next().await.unwrap().unwrap();
			if frame
				.get("gateway")
				.is_some_and(|total| total.sessions.sessions_refused.forbidden == 1)
			{
				break;
			}
		}
	})
	.await
	.expect("embedder outcome in its own tier");
	relay.stop().await;
}

#[tokio::test]
async fn explicit_auth_server_refusal_counts_once() {
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let url = format!("http://{}/", listener.local_addr().unwrap());
	let app = axum::Router::new().route(
		"/",
		axum::routing::post(|| async { axum::http::StatusCode::UNAUTHORIZED }),
	);
	let (stop, stopped) = tokio::sync::oneshot::channel();
	let server = tokio::spawn(async move {
		axum::serve(listener, app)
			.with_graceful_shutdown(async {
				let _ = stopped.await;
			})
			.await
			.unwrap();
	});
	let dir = tempfile::tempdir().unwrap();
	let mut config = config(dir.path(), false);
	config.auth.url = Some(url.parse().unwrap());
	let relay = launch(
		Relay::builder(config).with_stats(moq_net::stats::Registry::new(Default::default())),
		None,
	)
	.await;
	assert_refused(format!("https://{}/room", relay.quic).parse().unwrap(), false).await;
	assert_eq!(relay.refused("refused").await, 1);
	assert_eq!(relay.stats.snapshot().sessions()[0].1.sessions_refused.refused, 1);
	relay.stop().await;
	stop.send(()).unwrap();
	server.await.unwrap();
}

/// `moq auth serve` admitting one session per address, at the returned URL while the tasks run.
async fn one_session_auth() -> (url::Url, tokio::task::JoinSet<std::io::Result<()>>) {
	// The auth server bounds its grants by the wall clock, over real sockets.
	kio::clock::host_time();
	let mut policy = moq_auth::serve::Policy::default();
	policy.public.subscribe = moq_auth::Prefixes::all();
	policy.limits.remote = Some(1);
	policy.revalidate = Some(Duration::from_secs(60));
	policy.expires = Some(Duration::from_secs(3600));
	let server = moq_auth::serve::Server::new(policy).unwrap();
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let auth_url = format!("http://{}/", listener.local_addr().unwrap());
	let mut tasks = tokio::task::JoinSet::new();
	tasks.spawn(async move { axum::serve(listener, server.router()).await });
	(auth_url.parse().unwrap(), tasks)
}

/// Linux routes the whole loopback /8, so a rebind can change the client's IP as well as its port.
#[cfg(target_os = "linux")]
async fn migration(io_uring: bool, scheme: &str) {
	use moq_relay::session::{List, Nudged};

	let (auth_url, _tasks) = one_session_auth().await;
	let dir = tempfile::tempdir().unwrap();
	let mut config = config(dir.path(), false);
	config.auth.url = Some(auth_url);
	if io_uring {
		config.runtime.io_uring = Some(true);
		config.runtime.pin = Some(false);
		config.runtime.workers = moq_relay::runtime::Workers::Count(std::num::NonZeroU16::new(1).unwrap());
	}
	let relay = start(config).await;
	let url: url::Url = format!("{scheme}://{}/room", relay.quic).parse().unwrap();
	let sessions = format!("{}/sessions", relay.metrics.strip_suffix("/metrics").unwrap());
	let http = reqwest::Client::new();
	let list = async |query: &str| {
		http.get(format!("{sessions}{query}"))
			.send()
			.await
			.unwrap()
			.error_for_status()
			.unwrap()
			.json::<List>()
			.await
			.unwrap()
			.sessions
	};
	let revalidate = async |query: &str| {
		http.post(format!("{sessions}/revalidate{query}"))
			.send()
			.await
			.unwrap()
			.error_for_status()
			.unwrap()
			.json::<Nudged>()
			.await
			.unwrap()
			.ids
	};
	let viewer = client().with_subscriber(moq_tokio::origin::spawn());
	let connection = viewer.connect(url.clone()).await.unwrap();
	let monitor = connection.monitor();
	monitor.synced().await.unwrap();
	let before = list("?remote=127.0.0.1").await;
	assert_eq!(before.len(), 1);
	let id = &before[0].id;

	// Wait for the server's QUIC address report. No delay or HTTP polling races migration.
	viewer.rebind("127.0.0.2:0".parse().unwrap()).unwrap();
	let mut watch = monitor.watch();
	let mut state = watch.current();
	let moved = loop {
		if let Some(addr) = state.observed_address
			&& addr.ip() == std::net::Ipv4Addr::new(127, 0, 0, 2)
		{
			break addr;
		}
		state = watch.changed().await.unwrap();
	};
	assert_eq!(connection.connects(), 1);
	for query in ["", "?remote=127.0.0.2", "?remote=127.0.0.2/31"] {
		let rows = list(query).await;
		assert_eq!(rows.len(), 1);
		assert_eq!(&rows[0].id, id);
		assert_eq!(rows[0].remote, Some(moved));
	}
	assert!(list("?remote=127.0.0.1").await.is_empty());
	assert!(revalidate("?remote=127.0.0.1").await.is_empty());
	assert_eq!(revalidate("?remote=127.0.0.2").await, std::slice::from_ref(id));

	// The original IP still holds its only slot. A distinct session can use the new IP's slot.
	assert_refused(url.clone(), false).await;
	assert_eq!(relay.refused("limit").await, 1);
	let other = client().with_subscriber(moq_tokio::origin::spawn());
	other.rebind("127.0.0.2:0".parse().unwrap()).unwrap();
	let second = other.connect(url).await.unwrap();
	second.monitor().synced().await.unwrap();
	assert_eq!(list("?remote=127.0.0.2").await.len(), 2);
	drop((connection, second));
	relay.stop().await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn tokio_sessions_follow_migration_but_caps_stay_at_accept() {
	kio::clock::host_time();
	kio::clock::timeout(TIMEOUT, migration(false, "moql")).await.unwrap();
}

#[cfg(uring)]
#[tokio::test]
async fn uring_sessions_follow_migration_but_caps_stay_at_accept() {
	kio::clock::host_time();
	if crate::runtime_uring::supported() {
		kio::clock::timeout(TIMEOUT, migration(true, "https")).await.unwrap();
	}
}

/// `moq auth serve` at its cap: every transport reports the limit rather than a bad credential, and
/// the refusals count apart.
#[tokio::test]
async fn a_session_limit_is_refused_as_too_many_requests() {
	let (auth_url, _tasks) = one_session_auth().await;

	let dir = tempfile::tempdir().unwrap();
	let mut config = config(dir.path(), true);
	config.auth.url = Some(auth_url);
	let relay = launch(
		Relay::builder(config).with_stats(moq_net::stats::Registry::new(Default::default())),
		None,
	)
	.await;
	let dial = async |url: String| {
		let client = client().with_subscriber(moq_tokio::origin::spawn());
		let connecting = client.with_reconnect(false).connect(url.parse::<url::Url>().unwrap());
		kio::clock::timeout(TIMEOUT, connecting).await.expect("connect timeout")
	};
	// Holds the address's only place.
	let _admitted = dial(format!("https://{}/room", relay.quic)).await.unwrap();

	for url in [
		format!("https://{}/room", relay.quic),
		format!("ws://{}/room", relay.http),
	] {
		// A client may finish connecting before the relay's verdict lands.
		let error = match dial(url.clone()).await {
			Ok(session) => kio::clock::timeout(TIMEOUT, session.closed())
				.await
				.expect("the relay kept a session past the limit")
				.expect_err("the refusal ended the session cleanly"),
			Err(error) => error,
		};
		assert!(
			matches!(
				error,
				moq_tokio::Error::MoqNet(moq_net::Error::Session(moq_net::SessionError::TooManyRequests))
			),
			"{url}: {error:?}"
		);
		assert!(!error.is_auth(), "{url}: a limit is no fault of the credential");
	}
	for path in ["announced/room", "fetch/room/video"] {
		let response = reqwest::get(format!("http://{}/{path}", relay.http)).await.unwrap();
		assert_eq!(response.status(), reqwest::StatusCode::TOO_MANY_REQUESTS, "{path}");
	}

	assert_eq!(relay.refused("limit").await, 4);
	assert_eq!(relay.refused("refused").await, 0);
	let refused: u64 = relay
		.stats
		.snapshot()
		.sessions()
		.iter()
		.map(|(_, presence)| presence.sessions_refused.limit)
		.sum();
	assert_eq!(refused, 4);
	relay.stop().await;
}

/// A first connect past the relay's session limit waits its turn on the backoff, then serves once
/// the session holding the place leaves. A moq-lite-02 dial is refused during its own handshake.
#[tokio::test]
async fn a_first_connect_past_the_limit_retries_until_a_place_opens() {
	let (auth_url, _tasks) = one_session_auth().await;

	let dir = tempfile::tempdir().unwrap();
	let mut config = config(dir.path(), false);
	config.auth.url = Some(auth_url);
	let relay = start(config).await;
	let url: url::Url = format!("https://{}/room", relay.quic).parse().unwrap();

	let mut refused = 0;
	for version in ["moq-lite-02", "moq-lite-06", "moq-lite-07"] {
		let holder = client().with_subscriber(moq_tokio::origin::spawn());
		// The previous round's session may still hold the place.
		let holder = kio::clock::timeout(TIMEOUT, holder.with_reconnect(true).connect(url.clone()))
			.await
			.expect("connect timeout")
			.unwrap();
		refused = refused.max(relay.refused("limit").await);

		let mut config = moq_tokio::connect::Config::default();
		config.version = vec![version.parse().unwrap()];
		config.tls.insecure = Some(true);
		config.websocket.enabled = Some(false);
		config.bind = Some("127.0.0.1:0".parse().unwrap());
		let waiting = config.init(Default::default()).unwrap();
		let waiting = waiting.with_subscriber(moq_tokio::origin::spawn()).connect(url.clone());
		let mut watch = waiting.monitor().lifecycle();
		let connecting = tokio::spawn(async move { waiting.await });
		// Two refusals: the second proves a redial.
		let mut offline = 0;
		while offline < 2 {
			let state = kio::clock::timeout(TIMEOUT, watch.changed())
				.await
				.expect("the refused client stopped redialing")
				.unwrap();
			let moq_tokio::connection::Phase::Connecting { failure, .. } = state.phase else {
				panic!("{version}: {:?}", state.phase)
			};
			let Some(failure) = failure else { continue };
			assert!(
				matches!(
					failure,
					moq_tokio::Error::MoqNet(moq_net::Error::Session(moq_net::SessionError::TooManyRequests))
				),
				"{version}: {failure:?}"
			);
			offline += 1;
		}
		assert!(relay.refused("limit").await >= refused + 2, "{version}");

		drop(holder);
		let admitted = kio::clock::timeout(TIMEOUT, connecting)
			.await
			.expect("no place opened")
			.unwrap()
			.unwrap();
		drop(admitted);
		refused = relay.refused("limit").await;
	}
	relay.stop().await;
}

#[tokio::test]
async fn expired_verified_tokens_count_under_the_token_root_and_admitted_auth_tier() {
	let keys = tempfile::tempdir().unwrap();
	let key = moq_auth::SigningKey::generate(moq_auth::Algorithm::HS256, None).unwrap();
	let key_path = keys.path().join("key.jwk");
	key.to_file(&key_path).unwrap();
	let mut claims = moq_auth::Claims::default()
		.with_root("verified/tenant")
		.with_subscribe([moq_auth::Prefix::all()]);
	claims.expires = Some(kio::clock::Wall::UNIX_EPOCH + Duration::from_secs(1));
	let token = key.sign(&claims).unwrap();
	for tier in [None, Some("edge")] {
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let mut policy = moq_auth::serve::Policy::default();
		policy.keys = Some(moq_auth::serve::Keys::File(key_path.clone()));
		policy.tier = tier.map(str::to_owned);
		let server = moq_auth::serve::Server::new(policy).unwrap();
		let auth_url = format!("http://{}/", listener.local_addr().unwrap());
		let running = tokio::spawn(async move {
			axum::serve(listener, server.router()).await.unwrap();
		});
		let dir = tempfile::tempdir().unwrap();
		let mut config = config(dir.path(), false);
		config.auth.url = Some(auth_url.parse().unwrap());
		// Drain the registry ourselves below, preserving the closed session.
		let relay = launch(
			Relay::builder(config).with_stats(moq_net::stats::Registry::new(Default::default())),
			None,
		)
		.await;
		if let Some(tier) = tier {
			relay
				.stats
				.try_tier(moq_net::stats::Tier::new(moq_net::Path::from_static(tier)))
				.unwrap();
		}
		assert_refused(
			format!("https://{}/attacker/path?jwt={token}", relay.quic)
				.parse()
				.unwrap(),
			false,
		)
		.await;
		assert_eq!(relay.refused("expired").await, 1);
		assert_eq!(relay.refused("refused").await, 0);
		let mut report = moq_net::stats::Report::default();
		relay.stats.report(&mut report, moq_net::clock::Instant::now());
		assert_eq!(report.sessions.len(), 1);
		let entry = &report.sessions[0];
		assert_eq!(entry.tier.as_str(), tier.unwrap_or(""));
		assert_eq!(entry.label.as_str(), "verified/tenant");
		let presence = entry.presence;
		assert_eq!(presence.sessions_started, 0);
		assert_eq!(presence.sessions_refused.expired, 1);
		relay.stop().await;
		running.abort();
		assert!(running.await.unwrap_err().is_cancelled());
	}
}

/// Presence is forbidden even when Path is empty or matches the HTTP request.
async fn uri_setup_paths(io_uring: bool) {
	use moq_tokio::quic::{driver, web};

	moq_tokio::crypto::install_default();
	let versions: Vec<moq_net::Version> = [
		"moq-lite-05",
		"moq-lite-06",
		"moq-lite-07",
		"moq-transport-18",
		"moq-transport-22",
	]
	.into_iter()
	.map(|version| version.parse().unwrap())
	.collect();
	let dir = tempfile::tempdir().unwrap();
	let mut config = config(dir.path(), false);
	config.listen.config.version = versions.clone();
	if io_uring {
		config.runtime.workers = moq_relay::runtime::Workers::Count(std::num::NonZeroU16::new(1).unwrap());
		config.runtime.pin = Some(false);
		config.runtime.io_uring = Some(true);
	}
	let mut relay = Relay::load(config).await.unwrap().with_signals(false);
	let addr = relay.quic_addr().unwrap();
	let mut admissions = relay.admissions().unwrap();
	let trigger = relay.shutdown_trigger().clone();
	let ready = relay.ready();
	let running = tokio::spawn(relay.run());
	ready.wait().await.expect("relay ready");
	let mut tls = crate::insecure_tls();
	tls.alpn_protocols = vec![b"h3".to_vec()];
	let endpoint =
		driver::endpoint::Endpoint::new(Default::default(), std::net::UdpSocket::bind("127.0.0.1:0").unwrap()).unwrap();
	let client = driver::client::Config::new(std::sync::Arc::new(tls));
	let url = format!("https://{addr}/room?jwt=url-token")
		.parse::<url::Url>()
		.unwrap();
	let setup = async |version: moq_net::Version, path: Option<&str>| {
		let peer = kio::clock::timeout(TIMEOUT, async {
			let conn = endpoint.connect(&client, addr, "localhost").unwrap().await.unwrap();
			let request = web::ConnectRequest::new(url.clone()).with_protocol(version.alpn());
			web::Session::connect(conn, request).await.unwrap()
		})
		.await
		.unwrap();
		// Minimal SETUP: lite has a parameter count and varint size; IETF has
		// delta-encoded option IDs and a u16 size. All values here fit one byte.
		let mut params = if version.is_lite() {
			vec![u8::from(path.is_some())]
		} else {
			Vec::new()
		};
		if let Some(path) = path {
			params.extend_from_slice(&[if version.is_lite() { 2 } else { 1 }, path.len() as u8]);
			params.extend_from_slice(path.as_bytes());
		}
		let mut bytes = if version.is_lite() {
			vec![1, params.len() as u8]
		} else {
			vec![0xaf, 0, 0, params.len() as u8]
		};
		bytes.extend(params);
		let mut setup = peer.open_uni(Default::default()).await.unwrap();
		setup.write_all(&bytes[..]).await.unwrap();
		let stream = if version.is_lite() {
			drop(setup.finish());
			None
		} else {
			Some(setup)
		};
		(peer, stream)
	};

	// Independent forbidden paths can wait for their closes together. Admit
	// the positive control only after every negative case has closed.
	for version in versions {
		let rejected = ["", "/room?jwt=url-token", "/admin?jwt=setup-token"].map(async |path| {
			let (peer, _stream) = setup(version, Some(path)).await;
			let error = peer.closed().await;
			assert!(
				matches!(error, web::Error::Closed(3, _)),
				"{version}, {path:?}: {error:?}"
			);
		});
		kio::clock::timeout(TIMEOUT, async {
			tokio::select! {
				_ = admissions.next() => panic!("{version} admitted a forbidden SETUP Path"),
				_ = futures_util::future::join_all(rejected) => {}
			}
		})
		.await
		.expect("forbidden SETUP Path must close the session");

		let (_peer, _stream) = setup(version, None).await;
		let admission = kio::clock::timeout(TIMEOUT, admissions.next()).await.unwrap().unwrap();
		assert_eq!(admission.request.path, "/room", "{version}");
		assert_eq!(admission.request.query.as_deref(), Some("jwt=url-token"), "{version}");
	}
	trigger.start();
	kio::clock::timeout(TIMEOUT, running).await.unwrap().unwrap().unwrap();
}

#[tokio::test]
async fn tokio_refuses_uri_setup_paths() {
	uri_setup_paths(false).await;
}

#[cfg(uring)]
#[tokio::test]
async fn uring_refuses_uri_setup_paths() {
	if !crate::runtime_uring::supported() {
		return;
	}

	uri_setup_paths(true).await;
}

/// An abnormal end logs its error, the negotiated version, and the transport, whichever
/// protocol the session speaks and whether the connection died or the peer refused.
#[tokio::test]
async fn an_abnormal_end_logs_its_error_version_and_transport() {
	kio::clock::host_time(); // real sockets
	moq_tokio::crypto::install_default();
	let mut config = crate::relay_config();
	config.listen.config.tcp.bind = Some("127.0.0.1:0".parse().unwrap());
	config.auth.public = vec![moq_auth::Prefix::all()];
	config.drain_timeout = Some(Duration::ZERO.into());
	let relay = Relay::load(config).await.unwrap().with_signals(false);
	let addr = relay.tcp_addr().unwrap();
	let trigger = relay.shutdown_trigger().clone();
	let running = tokio::spawn(relay.run());

	for version in ["moq-lite-04", "moq-lite-07", "moq-transport-18"] {
		let mut config = moq_tokio::connect::Config::default();
		config.version = vec![version.parse().unwrap()];
		let client = config.init(Default::default()).unwrap().with_reconnect(false);
		let dial = async |addr: std::net::SocketAddr| {
			let url: url::Url = format!("tcp://{addr}/").parse().unwrap();
			let connected = kio::clock::timeout(TIMEOUT, client.connect(url)).await;
			connected.expect("connect timeout").expect("connect")
		};
		// Each end gets its own capture. The client's stats name no transport, so its own
		// lines never match.
		let ends = async |message: &str, end: &mut dyn FnMut()| {
			let logs = crate::logs::Logs::default();
			let targets = tracing_subscriber::filter::Targets::new().with_target("moq_net", tracing::Level::INFO);
			let _logging = logs.capture_only(targets);
			end();
			let fields = format!(" version={version} transport=\"tcp\"");
			let logged = kio::clock::timeout(TIMEOUT, logs.wait_for(&fields)).await;
			let text = logs.text();
			assert!(logged.is_ok(), "no{fields} in:\n{text}");
			let line = text.lines().find(|line| line.contains(&fields)).unwrap();
			assert!(line.contains(&format!("{message} err=")), "{line}");
		};

		// A forwarder dropped mid-session cuts the connection with no close.
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let through = listener.local_addr().unwrap();
		let forwarder = tokio::spawn(async move {
			let (mut near, _) = listener.accept().await.unwrap();
			let mut far = tokio::net::TcpStream::connect(addr).await.unwrap();
			let _ = tokio::io::copy_bidirectional(&mut near, &mut far).await;
		});
		let _cut = dial(through).await;
		ends("session terminated", &mut || forwarder.abort()).await;

		let refusing = dial(addr).await;
		ends("session error", &mut || {
			refusing.abort(moq_net::Error::ProtocolViolation)
		})
		.await;
	}

	trigger.start();
	running.await.unwrap().unwrap();
}

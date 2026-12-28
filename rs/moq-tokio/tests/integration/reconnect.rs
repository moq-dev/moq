//! What ends the reconnect loop, and where a peer's GOAWAY can send it.
//!
//! Dials over plain TCP (`tcp://`): no TLS material and no QUIC handshake, so the assertions are
//! about the loop rather than about how a particular backend connects.

use std::time::Duration;

/// A client whose reconnect loop escalates fast enough to assert on inside a test.
fn client(backoff: moq_tokio::Backoff) -> moq_tokio::Client {
	let mut config = moq_tokio::connect::Config::default();
	config.backoff = backoff;
	config.init(Default::default()).expect("failed to init client")
}

/// The retry window decides whether a new attempt starts, not how long one may take: a handshake
/// slower than the window, but inside the connect timeout, lands on the first dial. Cutting it at
/// the window would only fail it, and every redial the same way.
#[tokio::test]
async fn a_handshake_slower_than_the_retry_window_still_lands() {
	const WINDOW: Duration = Duration::from_millis(300);
	const HANDSHAKE: Duration = Duration::from_secs(1);

	// `tls://`, so the dial waits on the server's half of the TLS handshake.
	let mut listen = moq_tokio::listen::Config::default();
	listen.tcp.bind = Some("127.0.0.1:0".parse().expect("parse addr"));
	listen.tcp.tls = Some(true);
	listen.tls.generate = vec!["localhost".into()];
	let mut server = listen
		.init(Default::default())
		.expect("init server")
		.listen()
		.await
		.expect("bind tcp listener");
	let server_addr = server.tcp_local_addr().expect("tcp listener bound");
	let (accepted, mut sessions) = tokio::sync::mpsc::unbounded_channel();
	let _server = tokio::spawn(async move {
		let origin = moq_tokio::origin::spawn();
		while let Ok(request) = server.accept().await {
			if let Ok(session) = request.with_publisher(&origin).ok().await {
				let _ = accepted.send(session);
			}
		}
	});

	// Holds each connection for the handshake's length before forwarding it to the server.
	let proxy = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind proxy");
	let port = proxy.local_addr().expect("proxy bound").port();
	let (dialed, mut dials) = tokio::sync::mpsc::unbounded_channel();
	let _proxy = tokio::spawn(async move {
		while let Ok((mut client, _)) = proxy.accept().await {
			let _ = dialed.send(());
			tokio::spawn(async move {
				kio::clock::sleep(HANDSHAKE).await;
				let mut upstream = tokio::net::TcpStream::connect(server_addr)
					.await
					.expect("connect to the server");
				let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
			});
		}
	});

	let mut config = moq_tokio::connect::Config::default();
	config.tls.insecure = Some(true);
	config.backoff.timeout = Some((WINDOW).into());
	let client = config.init(Default::default()).expect("failed to init client");
	let url: url::Url = format!("tls://127.0.0.1:{port}/").parse().expect("parse url");
	let connection = client.connect(url);

	let _session = tokio::select! {
		session = sessions.recv() => session.expect("server stopped accepting"),
		res = async { connection.await?.closed().await } => panic!("gave up mid-handshake: {res:?}"),
		_ = kio::clock::sleep(Duration::from_secs(30)) => panic!("never connected"),
	};
	dials.recv().await.expect("proxy stopped");
	assert!(dials.try_recv().is_err(), "the first dial was cut short and redialed");
}

#[tokio::test]
async fn monitor_is_cloneable_without_keeping_the_connection_alive() {
	tokio::time::pause();
	let connection = quick_client(Default::default()).connect("tcp://127.0.0.1:1".parse::<url::Url>().unwrap());
	let monitor: moq_tokio::connection::Monitor = connection.monitor();
	let mut cloned = monitor.clone();
	let snapshot: Option<moq_tokio::connection::Snapshot> = cloned.snapshot();
	assert!(snapshot.is_none());
	assert!(monitor.stats().is_none());
	let presence = monitor.presence();
	assert_eq!((presence.sessions_started, presence.sessions_ended), (0, 0));
	assert_eq!(presence.subscribers, None);

	drop(connection);
	assert!(matches!(
		cloned.presence_changed().await,
		Err(moq_tokio::Error::Stopped)
	));
	assert!(monitor.snapshot().is_none());
}

/// The monitor reads what the serving session's peer says it is, and nothing once none serves.
#[tokio::test]
async fn the_monitor_reads_the_peers_implementation() {
	let (port, _sessions, _task) = spawn_server().await;
	let url: url::Url = format!("tcp://localhost:{port}/").parse().expect("parse url");
	let connecting = quick_client(Default::default()).connect(url);
	let monitor = connecting.monitor();
	assert_eq!(monitor.peer_implementation(), None, "nothing serves yet");
	let connection = kio::clock::timeout(Duration::from_secs(10), connecting)
		.await
		.expect("dial timed out")
		.expect("connects");
	kio::clock::timeout(Duration::from_secs(10), monitor.synced())
		.await
		.expect("never synced")
		.expect("serves");
	assert_eq!(monitor.peer_implementation().as_deref(), Some(moq_net::IMPLEMENTATION));

	let mut watch = monitor.lifecycle();
	let live = connection.live().unwrap();
	drop(connection);
	let state = kio::clock::timeout(Duration::from_secs(10), watch.changed())
		.await
		.expect("the loop never ended")
		.unwrap();
	assert!(matches!(state.phase, moq_tokio::connection::Phase::Closed { .. }));
	assert!(live.consume_broadcast("after-close").is_err());
	assert_eq!(monitor.peer_implementation(), None, "nothing serves anymore");
}

/// A stream-only moq server on an ephemeral loopback TCP port.
///
/// Returns the port, a receiver yielding every accepted session (so a test can
/// drain one), and the listener task.
async fn spawn_server() -> (
	u16,
	tokio::sync::mpsc::UnboundedReceiver<moq_net::Session>,
	tokio::task::JoinHandle<()>,
) {
	let mut config = moq_tokio::listen::Config::default();
	config.tcp.bind = Some("127.0.0.1:0".parse().expect("parse addr"));
	let server = config.init(Default::default()).expect("init server");
	let mut server = server.listen().await.expect("bind tcp listener");
	let port = server.tcp_local_addr().expect("tcp listener bound").port();

	let (accepted, sessions) = tokio::sync::mpsc::unbounded_channel();
	let handle = tokio::spawn(async move {
		while let Ok(request) = server.accept().await {
			let origin = moq_tokio::origin::spawn();
			match request.with_publisher(&origin).ok().await {
				Ok(session) => {
					let _ = accepted.send(session);
				}
				Err(err) => tracing::warn!(%err, "accept failed"),
			}
		}
	});

	(port, sessions, handle)
}

/// A client that redials fast, so a migration lands inside the test's patience.
fn quick_client(redirect: moq_tokio::Redirect) -> moq_tokio::Client {
	let mut config = moq_tokio::connect::Config::default();
	config.backoff.initial = Some((Duration::from_millis(20)).into());
	config.backoff.max = Some((Duration::from_millis(40)).into());
	config.backoff.timeout = Some(moq_tokio::cli::Bound::NONE);
	config.goaway.redirect = redirect;
	config.init(Default::default()).expect("failed to init client")
}

/// The first session keeps serving while the signer replaces a stale credential.
#[tokio::test]
async fn redial_replaces_a_live_session_and_restarts_pending_signing() {
	let (port, mut sessions, _task) = spawn_server().await;
	let url: url::Url = format!("tcp://localhost:{port}/").parse().unwrap();
	let dials = moq_tokio::connection::Dials::new();
	let connecting = quick_client(Default::default())
		.with_credentials(dials.clone())
		.connect(url);
	dials.next().await.unwrap().present(Vec::new());
	let connection = connecting.await.unwrap();
	let first = sessions.recv().await.unwrap();
	let old = connection.live().unwrap();
	let mut watch = connection.monitor().lifecycle();

	connection.clone().redial();
	let stale = dials.next().await.unwrap();
	assert!(matches!(
		watch.changed().await.unwrap().phase,
		moq_tokio::connection::Phase::Migrating { .. }
	));
	assert!(connection.live().is_some());
	assert!(first.poll_closed(&kio::Waiter::noop()).is_pending());
	connection.redial();
	let fresh = dials.next().await.unwrap();
	stale.fail(moq_tokio::Error::Stopped);
	fresh.present(Vec::new());
	let _second = sessions.recv().await.unwrap();
	let state = watch.changed().await.unwrap();
	assert!(matches!(state.phase, moq_tokio::connection::Phase::Connected { .. }));
	assert_eq!((state.connects, state.disconnects), (2, 0));
	first.closed().await;
	assert!(old.consume_broadcast("cam").is_err());
	assert!(connection.live().unwrap().consume_broadcast("cam").is_ok());
}

/// The default refuses a peer-selected host change, and the refusal ends the
/// connection: the peer is leaving, so redialing the configured URL would ignore it.
#[tokio::test]
async fn a_redirect_to_another_host_is_refused_by_default() {
	let (port_a, mut sessions_a, _task_a) = spawn_server().await;
	let (port_b, mut sessions_b, _task_b) = spawn_server().await;

	let url: url::Url = format!("tcp://localhost:{port_a}/").parse().expect("parse url");
	let connection = quick_client(Default::default()).connect(url);

	let first = kio::clock::timeout(Duration::from_secs(10), sessions_a.recv())
		.await
		.expect("first dial timed out")
		.expect("server A stopped accepting");

	first
		.goaway(moq_net::goaway::Goaway::redirect(format!("tcp://127.0.0.1:{port_b}/")))
		.expect("send goaway");

	let err = kio::clock::timeout(Duration::from_secs(10), async { connection.await?.closed().await })
		.await
		.expect("the refusal never ended the connection")
		.expect_err("a refused redirect must end with an error");
	assert!(matches!(err, moq_tokio::Error::RefusedRedirect(_)), "ended with {err}");

	assert!(sessions_a.try_recv().is_err(), "redialed the configured URL");
	assert!(
		sessions_b.try_recv().is_err(),
		"the peer moved us onto the host it named"
	);
}

/// `--connect-goaway-redirect follow` is the opt-in that hands the peer the host, so the
/// same redirect is followed. Without this the default above would be
/// indistinguishable from ignoring the URI outright.
#[tokio::test]
async fn follow_still_honors_a_cross_host_redirect() {
	let (port_a, mut sessions_a, _task_a) = spawn_server().await;
	let (port_b, mut sessions_b, _task_b) = spawn_server().await;

	let url: url::Url = format!("tcp://localhost:{port_a}/").parse().expect("parse url");
	let _connection = quick_client(moq_tokio::Redirect::Follow).connect(url);

	let first = kio::clock::timeout(Duration::from_secs(10), sessions_a.recv())
		.await
		.expect("first dial timed out")
		.expect("server A stopped accepting");

	first
		.goaway(moq_net::goaway::Goaway::redirect(format!("tcp://127.0.0.1:{port_b}/")))
		.expect("send goaway");

	let _redirected = kio::clock::timeout(Duration::from_secs(10), sessions_b.recv())
		.await
		.expect("never followed the redirect")
		.expect("server B stopped accepting");
}

/// A refused redirect must not fall through to a caller-selected fallback either.
#[tokio::test]
async fn a_refused_redirect_skips_configured_fallbacks() {
	let (port_a, mut sessions_a, task_a) = spawn_server().await;
	let (port_b, mut sessions_b, _task_b) = spawn_server().await;
	let primary: url::Url = format!("tcp://localhost:{port_a}/").parse().expect("primary URL");
	let fallback: url::Url = format!("tcp://127.0.0.1:{port_b}/").parse().expect("fallback URL");
	let addrs = moq_tokio::connect::Addrs::new(primary).or(fallback);
	let connection = quick_client(Default::default()).connect(addrs);
	let first = kio::clock::timeout(Duration::from_secs(10), sessions_a.recv())
		.await
		.expect("first dial timed out")
		.expect("server A stopped accepting");

	// Stop accepting before GOAWAY so any redial could only land on the fallback.
	task_a.abort();
	assert!(task_a.await.expect_err("listener was aborted").is_cancelled());
	first
		.goaway(moq_net::goaway::Goaway::redirect("tcp://127.0.0.1:1/"))
		.expect("send goaway");

	let err = kio::clock::timeout(Duration::from_secs(10), async { connection.await?.closed().await })
		.await
		.expect("the refusal never ended the connection")
		.expect_err("a refused redirect must end with an error");
	assert!(matches!(err, moq_tokio::Error::RefusedRedirect(_)), "ended with {err}");
	assert!(
		sessions_b.try_recv().is_err(),
		"fell through to the configured fallback"
	);
}

/// An empty GOAWAY is "reconnect to me", which keeps every caller-selected fallback.
#[tokio::test]
async fn an_empty_goaway_preserves_configured_fallbacks() {
	let (port_a, mut sessions_a, task_a) = spawn_server().await;
	let (port_b, mut sessions_b, _task_b) = spawn_server().await;
	let primary: url::Url = format!("tcp://localhost:{port_a}/").parse().expect("primary URL");
	let fallback: url::Url = format!("tcp://127.0.0.1:{port_b}/").parse().expect("fallback URL");
	let addrs = moq_tokio::connect::Addrs::new(primary).or(fallback);
	let _connection = quick_client(Default::default()).connect(addrs);
	let first = kio::clock::timeout(Duration::from_secs(10), sessions_a.recv())
		.await
		.expect("first dial timed out")
		.expect("server A stopped accepting");

	// Stop accepting before GOAWAY so the migration must use the configured fallback.
	task_a.abort();
	assert!(task_a.await.expect_err("listener was aborted").is_cancelled());
	first.goaway(moq_net::goaway::Goaway::new()).expect("send goaway");

	let _fallback = kio::clock::timeout(Duration::from_secs(10), sessions_b.recv())
		.await
		.expect("configured fallback was discarded")
		.expect("server B stopped accepting");
}

/// A graceful restart: the server keeps accepting while it drains, and sends every new session
/// an empty-URI GOAWAY at once, for longer than the retry window. Each of those sessions serves
/// until the client moves on, so none is a failure, and the client is still there to land on
/// the first session the server lets stay.
#[tokio::test]
async fn a_draining_peer_does_not_exhaust_the_retry_window() {
	// Each redial waits at least a quarter of its 200ms delay, so the drained sessions alone span
	// more than twice the window. A GOAWAY arriving inside the 200ms health bar is what makes a
	// session count as drained at once rather than as a healthy session that later migrated.
	let mut backoff = moq_tokio::Backoff::default();
	backoff.initial = Some((Duration::from_millis(200)).into());
	backoff.max = Some((Duration::from_millis(200)).into());
	backoff.timeout = Some((Duration::from_millis(500)).into());
	rides_out_a_drain(backoff, 22).await;
}

/// A restart's pacing sleep can be longer than the retry window. It must not spend the window,
/// or the loop would give up right after the sleep without redialing the restarting peer.
#[tokio::test]
async fn a_drain_backoff_longer_than_the_retry_window_still_redials() {
	// From the second drained session on, the delay is 400ms against a 100ms window.
	let mut backoff = moq_tokio::Backoff::default();
	backoff.initial = Some((Duration::from_millis(200)).into());
	backoff.max = Some((Duration::from_millis(400)).into());
	backoff.timeout = Some((Duration::from_millis(100)).into());
	rides_out_a_drain(backoff, 4).await;
}

/// Connect with `backoff` to a server that sends its first `drained` sessions an empty-URI
/// GOAWAY at once, and assert the client is still there to land on the session after them.
async fn rides_out_a_drain(backoff: moq_tokio::Backoff, drained: usize) {
	let client = client(backoff);

	let mut server = moq_tokio::listen::Config::default();
	server.tcp.bind = Some("127.0.0.1:0".parse().expect("parse addr"));
	let mut server = server
		.init(Default::default())
		.expect("init server")
		.listen()
		.await
		.expect("bind tcp listener");
	let port = server.tcp_local_addr().expect("tcp listener bound").port();

	let (served_tx, mut served) = tokio::sync::mpsc::unbounded_channel();
	let _task = tokio::spawn(async move {
		let origin = moq_tokio::origin::spawn();
		// Held, as a draining server does: each one closes when the client leaves it.
		let mut held = Vec::new();
		while let Ok(request) = server.accept().await {
			let Ok(session) = request.with_publisher(&origin).ok().await else {
				continue;
			};
			if held.len() < drained {
				session
					.goaway(moq_net::goaway::Goaway::new().with_timeout(Some(Duration::from_secs(30))))
					.expect("send goaway");
				held.push(session);
			} else {
				let _ = served_tx.send(session);
			}
		}
	});

	let url: url::Url = format!("tcp://127.0.0.1:{port}/").parse().expect("parse url");
	let connection = client.connect(url);

	let _session = tokio::select! {
		session = served.recv() => session.expect("server stopped accepting"),
		res = async { connection.await?.closed().await } => panic!("gave up during the drain: {res:?}"),
		_ = kio::clock::sleep(Duration::from_secs(30)) => panic!("never landed after the drain"),
	};
}

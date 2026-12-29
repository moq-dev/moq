//! Broadcasts end to end over real sockets: every protocol version over each transport it
//! speaks, and what a session ending, draining, or refusing means to the dialing side.
//!
//! What the protocol promises whatever carries it is tested in `moq-net`.

use std::time::Duration;

use crate::support::*;

async fn broadcast_test(server_version: Option<&str>, cases: impl IntoIterator<Item = (&'static str, &'static str)>) {
	use moq_tokio::Transport;

	let broadcast = Broadcast::holding(b"hello");
	let (mut server, addr) = server(server_version.map(|version| version.parse().unwrap())).await;
	let mut expected = std::collections::HashSet::new();
	let mut subscribers = tokio::task::JoinSet::new();
	for (scheme, version) in cases {
		let version: moq_net::Version = version.parse().unwrap();
		let transport = match scheme {
			"moqt" => Transport::Quic,
			"https" => Transport::WebTransport,
			_ => panic!("unexpected broadcast scheme: {scheme}"),
		};
		assert!(
			expected.insert((transport, version)),
			"duplicate {scheme} {version} case"
		);
		// One accept per case. Racing both localhost addresses can complete two raw QUIC handshakes.
		let url: url::Url = format!("{scheme}://[::1]:{}", addr.port()).parse().unwrap();
		subscribers.spawn(async move {
			let mut viewer = Viewer::new();
			let client = client(Some(version)).with_subscriber(viewer.origin.clone());
			let (_client, connection) = connect_once(client, url)
				.await
				.unwrap_or_else(|err| panic!("{scheme} {version} connect failed: {err}"));
			assert_eq!(connection.live().unwrap().version, version, "{scheme} {version}");
			viewer.receive(b"hello").await;
		});
	}

	// Clients dial concurrently, so check the set of transport/version pairs accepted by the listener.
	let publisher = async {
		let mut sessions = Vec::with_capacity(expected.len());
		while !expected.is_empty() {
			let request = server.accept().await.expect("no incoming connection");
			let transport = request.transport();
			let session = request
				.with_publisher(&broadcast.origin)
				.ok()
				.await
				.expect("accept session");
			let version = session.version();
			assert!(
				expected.remove(&(transport, version)),
				"unexpected {transport} {version}"
			);
			sessions.push(session);
		}
		for session in sessions {
			let _ = session.closed().await;
		}
	};
	within("the broadcast matrix", async {
		tokio::join!(publisher, subscribers.join_all())
	})
	.await;
}

#[tokio::test]
async fn broadcast_pinned_versions() {
	let mut listeners = tokio::task::JoinSet::new();
	for (version, schemes) in [
		("moq-lite-01", &["moqt", "https"][..]),
		("moq-lite-02", &["moqt", "https"][..]),
		("moq-lite-03", &["moqt", "https"][..]),
		("moq-lite-06", &["moqt"][..]),
		("moq-lite-07", &["moqt"][..]),
		("moq-transport-18", &["moqt", "https"][..]),
		("moq-transport-22", &["moqt", "https"][..]),
	] {
		listeners.spawn(broadcast_test(
			Some(version),
			schemes.iter().map(move |&scheme| (scheme, version)),
		));
	}
	listeners.join_all().await;
}

#[tokio::test]
async fn broadcast_pinned_client_against_default_server() {
	let cases = ["moq-lite-01", "moq-lite-02", "moq-lite-03", "moq-transport-18"]
		.into_iter()
		.flat_map(|version| [("moqt", version), ("https", version)]);
	broadcast_test(None, cases).await;
}

#[tokio::test]
async fn quic_driver_task_inherits_connection_span() {
	use tracing::Instrument;

	#[derive(Clone, Default)]
	struct Logs(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

	impl std::io::Write for Logs {
		fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
			self.0.lock().unwrap().write(data)
		}

		fn flush(&mut self) -> std::io::Result<()> {
			Ok(())
		}
	}

	let logs = Logs::default();
	let writer = logs.clone();
	let subscriber = tracing_subscriber::fmt()
		.with_ansi(false)
		.with_max_level(tracing::Level::DEBUG)
		.with_writer(move || writer.clone())
		.finish();
	let _guard = tracing::subscriber::set_default(subscriber);
	// A second dispatcher keeps callsites first hit on another test thread from caching no interest.
	let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());

	let broadcast = Broadcast::holding(b"hello");
	let (mut server, addr) = server(None).await;
	let accept = async {
		let request = server.accept().await.unwrap().with_publisher(&broadcast.origin);
		let span = tracing::info_span!("conn", id = 12345);
		request.ok().instrument(span).await.unwrap()
	};
	let mut viewer = Viewer::new();
	let client = client(None).with_subscriber(viewer.origin.clone());
	let (_session, connection) = tokio::join!(accept, connect_once(client, url("moqt", addr)));
	let (_client, _connection) = connection.unwrap();

	// The publisher driver must have handled the subscription before the frame arrives.
	viewer.receive(b"hello").await;
	let logs = String::from_utf8(std::mem::take(&mut *logs.0.lock().unwrap())).unwrap();
	let line = logs
		.lines()
		.find(|line| line.contains("subscribed started"))
		.expect("missing publisher subscription log");
	assert!(
		line.contains("conn{id=12345}"),
		"driver lost the connection span: {line}"
	);
}

/// The newest moq-lite version both sides advertise by default.
///
/// Bump this whenever [`moq_net::Versions::default`] gains a newer Lite variant
/// so both WebSocket cases keep checking the newest version.
const NEWEST_LITE: &str = "moq-lite-07";

/// Both direct and fallback dials reach the WebSocket listener, with the URI
/// passed through. A stale version on the direct dial means the subprotocol
/// fell through to legacy SETUP.
#[tokio::test]
async fn broadcast_websocket_direct_and_fallback() {
	kio::clock::host_time(); // real sockets
	let broadcast = Broadcast::holding(b"hello");
	let mut config = moq_tokio::server::Config::default();
	config.listen = listen_config("[::]:0");
	config.websocket = Some(
		moq_tokio::websocket::Listener::bind("[::]:0".parse().unwrap())
			.await
			.expect("failed to bind WebSocket listener"),
	);
	let mut server = config.init().unwrap().listen().await.unwrap();
	let port = server.websocket_local_addr().unwrap().port();
	let newest: moq_net::Version = NEWEST_LITE.parse().unwrap();

	// The fallback dials UDP on the WebSocket port and races it with a TCP dial.
	for (scheme, path, query) in [("ws", "", None), ("http", "/admin", Some("jwt=test"))] {
		let suffix = query.map_or(String::new(), |query| format!("?{query}"));
		let url: url::Url = format!("{scheme}://localhost:{port}{path}{suffix}").parse().unwrap();
		let publisher = async {
			let request = server.accept().await.expect("no incoming connection");
			assert_eq!(request.transport(), moq_tokio::Transport::WebSocket, "{scheme}");
			assert_eq!(request.path(), path, "{scheme}");
			assert_eq!(request.authority(), Some("localhost"), "{scheme}");
			assert_eq!(request.query(), query, "{scheme}");
			assert_eq!(request.url().and_then(url::Url::query), query, "{scheme}");
			let session = request
				.with_publisher(&broadcast.origin)
				.ok()
				.await
				.expect("accept session");
			assert_eq!(session.version(), newest, "{scheme}");
			let _ = session.closed().await;
		};
		let subscriber = async {
			let mut viewer = Viewer::new();
			let mut config = client_config();
			config.websocket.delay = Some(Duration::ZERO.into());
			let client = config
				.init(Default::default())
				.unwrap()
				.with_subscriber(viewer.origin.clone());
			let (_client, connection) = connect_once(client, url).await.expect("client connect failed");
			assert_eq!(connection.live().unwrap().version, newest, "{scheme}");
			viewer.receive(b"hello").await;
			drop(connection);
		};
		within(scheme, async { tokio::join!(publisher, subscriber) }).await;
	}
}

/// Active viewers on the publisher, summed across every tier. This is the number
/// the relay's stats broadcast reports as viewers of a broadcast.
fn active_viewers(registry: &moq_net::stats::Registry) -> u64 {
	registry
		.snapshot()
		.traffic()
		.into_iter()
		.filter(|(_, role, _)| matches!(role, moq_net::stats::Role::Publisher))
		.map(|(_, _, traffic)| traffic.active_broadcasts())
		.sum()
}

/// The last consumer leaving must release the publisher's viewer refcount.
///
/// The refcount is held by the publisher's per-session subscription, so an
/// upstream SUBSCRIBE that outlives its demand keeps the broadcast reporting a
/// viewer nobody is watching (chained through relays, one phantom per hop).
#[tokio::test]
async fn idle_subscription_releases_the_viewer_count() {
	let broadcast = Broadcast::holding(b"hello");
	let (mut server, addr) = server(None).await;

	// The publisher counts viewers through a stats context, exactly like the relay.
	let registry = moq_net::stats::Registry::new(moq_net::stats::Config::new());
	let stats = registry
		.tier(moq_net::stats::Tier::default())
		.session(moq_net::stats::SessionInfo::new(moq_net::Path::empty()));

	let mut viewer = Viewer::new();
	let client = client(None).with_subscriber(viewer.origin.clone());
	let accept = async {
		let request = server.accept().await.expect("accept");
		let request = request.with_publisher(&broadcast.origin).with_stats(stats);
		request.ok().await.expect("session")
	};
	let (_session, connection) = tokio::join!(accept, connect_once(client, url("moqt", addr)));
	let _connection = connection.expect("connect");

	let track = viewer.receive(b"hello").await;
	assert_eq!(active_viewers(&registry), 1, "the live consumer must count as a viewer");

	// Stop watching, keeping the session (and its announce) open: a real viewer
	// closing a player, not disconnecting.
	drop(track);
	within("the viewer count to drop", async {
		while active_viewers(&registry) != 0 {
			kio::clock::sleep(Duration::from_millis(10)).await;
		}
	})
	.await;
}

/// A peer that expresses announce-interest in a prefix the publisher can't serve (e.g. a
/// subscribe-restricted token) must not tear down the whole session. The publisher FINs that
/// announce stream cleanly; the connection and other announce streams keep working.
#[tokio::test]
async fn announce_interest_unauthorized_keeps_session_alive() {
	let broadcast = Broadcast::new("allowed/test");
	let prefixes = |paths: &[&str]| {
		let paths = paths.iter().map(|path| moq_net::Prefix::try_from(*path).unwrap());
		paths.collect::<moq_net::Prefixes>()
	};
	let publish = broadcast.origin.consume().scope("", &prefixes(&["allowed"])).unwrap();
	let (mut server, addr) = server(None).await;

	// "denied" is disjoint from the publisher's scope, so its announce stream is FINed.
	let origin = moq_tokio::origin::spawn();
	let interested = origin.scope("", &prefixes(&["allowed", "denied"])).unwrap();
	let mut announced = interested.consume().announced();
	let client = client(None).with_subscriber(interested);
	let accept = async {
		let request = server.accept().await.expect("accept");
		request.with_publisher(publish).ok().await.expect("session")
	};
	let (session, connection) = tokio::join!(accept, connect_once(client, url("https", addr)));
	let (_client, connection) = connection.expect("connect");

	let (update, active) = next_announce(&mut announced).await;
	assert_eq!((update.prefix.as_str(), active), ("allowed/test", true));

	// Leave cleanly. Had the unauthorized "denied" interest torn the session down,
	// the server would see that failure rather than our clean close.
	let (reason, closed) = within("the close", async {
		tokio::join!(session.closed(), connection.close())
	})
	.await;
	closed.expect("close");
	assert!(
		matches!(reason, moq_net::Error::Session(moq_net::SessionError::Cancel)),
		"session closed after unauthorized announce interest: {reason}"
	);
}

/// A WebSocket upgrade refused with a 401 is a typed error that ends the dial, with or without
/// the reconnect loop.
#[tokio::test]
async fn websocket_unauthorized_ends_the_dial() {
	use tokio::io::{AsyncReadExt, AsyncWriteExt};

	kio::clock::host_time(); // real sockets
	for reconnect in [false, true] {
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let url: url::Url = format!("ws://{}", listener.local_addr().unwrap()).parse().unwrap();
		let refuse = async {
			let (mut stream, _) = listener.accept().await.unwrap();
			let _ = stream.read(&mut [0; 1024]).await.unwrap();
			let response = b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
			stream.write_all(response).await.unwrap();
		};
		let mut config = moq_tokio::connect::Config::default();
		config.websocket.delay = Some(Duration::ZERO.into());
		let client = config
			.init(Default::default())
			.expect("client")
			.with_reconnect(reconnect);
		let (_, connection) = within("the refusal", async {
			tokio::join!(refuse, async { client.connect(url).await })
		})
		.await;
		assert_refused(connection, moq_tokio::ConnectError::Unauthorized);
	}
}

/// A GOAWAY ends a one-shot connection instead of being ignored.
///
/// The peer here sends a GOAWAY naming no deadline and then waits, which is the
/// case that deadlocks if the client ignores it: nothing force-closes, the peer
/// has stopped accepting requests and is waiting for us to leave, and we would
/// sit on the session waiting for the peer. A one-shot client cannot dial the
/// replacement, so leaving is the only answer it has.
///
/// The assertion is that `closed()` resolves at all, even without reconnecting.
#[tokio::test]
async fn one_shot_goaway_ends_the_connection() {
	let (mut server, addr) = server(None).await;
	let peer = async {
		let session = server.accept().await.expect("accept").ok().await.expect("session");
		// No deadline, so nothing on the peer's side ever force-closes us.
		session.goaway(moq_net::goaway::Goaway::default()).expect("send goaway");
		// Wait for the client to leave, exactly as a draining peer does.
		session.closed().await;
	};
	let connection = client(None).with_reconnect(false).connect(url("https", addr));
	let (_, closed) = within("the client to leave", async {
		tokio::join!(peer, async { connection.await?.closed().await })
	})
	.await;
	closed.expect("leaving on request is a clean close, not an error");
}

/// With reconnecting disabled, the session ending ends the connection: its close
/// reason surfaces through `closed()` and the loop never dials again.
#[tokio::test]
async fn one_shot_connect_surfaces_the_session_close() {
	use std::sync::Arc;
	use std::sync::atomic::{AtomicUsize, Ordering};

	let (mut server, addr) = server(None).await;

	// Keep accepting so a buggy redial would show up as a second accept, and
	// close each session as soon as it lands.
	let accepts = Arc::new(AtomicUsize::new(0));
	let server_accepts = accepts.clone();
	let pub_origin = moq_tokio::origin::spawn();
	// Each session is aborted once the client is established on it: one aborted sooner is a
	// refusal, which `established` reports instead.
	let (established, mut wait_established) = tokio::sync::mpsc::unbounded_channel::<()>();
	let server_handle = tokio::spawn(async move {
		while let Ok(request) = server.accept().await {
			server_accepts.fetch_add(1, Ordering::SeqCst);
			let session = request.with_publisher(&pub_origin).ok().await?;
			wait_established.recv().await;
			session.abort(moq_net::Error::Stream(moq_net::StreamError::Cancel));
		}
		Ok::<_, anyhow::Error>(())
	});

	let mut config = client_config();
	// A tiny backoff, so a buggy redial lands well before the close times out.
	config.backoff.initial = Some(Duration::from_millis(10).into());
	let client = config.init(Default::default()).expect("client");
	let (_client, connection) = connect_once(client, url("https", addr)).await.expect("connect");
	established.send(()).unwrap();

	// The server aborts the session; one-shot mode turns that into the terminal error.
	within("the close", connection.closed())
		.await
		.expect_err("a severed session must surface as an error");
	assert!(!connection.connected());

	// `closed` resolved, so the loop has stopped: its own count is final, and a
	// redial that landed before then would also have reached the server.
	assert_eq!(connection.connects(), 1, "one-shot mode must dial exactly once");
	assert_eq!(
		accepts.load(Ordering::SeqCst),
		1,
		"one-shot mode must dial exactly once"
	);

	drop(connection);
	server_handle.abort();
}

/// A dead session unannounces the broadcasts it fed immediately, even while the
/// reconnect loop keeps retrying (`timeout = 0` retries forever). The reconnect
/// exists to restore service, not to hide the outage: the application observes
/// the loss, and a successful redial re-announces.
#[tokio::test]
async fn a_dead_session_unannounces_while_the_reconnect_retries() {
	let broadcast = Broadcast::new("live");
	let (mut server, addr) = server(None).await;

	let mut viewer = Viewer::new();
	let mut config = client_config();
	// Retry forever with a fast cadence: the worst case for a stale announce.
	config.backoff.initial = Some(Duration::from_millis(10).into());
	config.backoff.timeout = Some(moq_tokio::cli::Bound::NONE);
	let client = config
		.init(Default::default())
		.expect("client")
		.with_subscriber(viewer.origin.clone());
	// Only the first session is accepted. Later redials are left hanging, so the subscriber is
	// observed mid-outage with the retry loop still running.
	let accept = async {
		let request = server.accept().await.expect("accept");
		request.with_publisher(&broadcast.origin).ok().await.expect("session")
	};
	let (session, connection) = within("connect", async {
		tokio::join!(accept, async { client.connect(url("https", addr)).await })
	})
	.await;
	let _connection = connection.expect("connect");

	let (update, active) = next_announce(&mut viewer.announced).await;
	assert_eq!((update.prefix.as_str(), active), ("live", true));

	// The retraction lands promptly, while the connection is still retrying.
	session.abort(moq_net::Error::Stream(moq_net::StreamError::Cancel));
	let (update, active) = next_announce(&mut viewer.announced).await;
	assert_eq!(
		(update.prefix.as_str(), active),
		("live", false),
		"a dead session must retract, not linger"
	);
}

/// Server drains the client with a GOAWAY over a real transport; the client
/// observes the URI, and the deadline on versions that carry one, before leaving.
///
/// Real-QUIC coverage matters beyond the mock: on moq-transport the GOAWAY rides
/// the SETUP uni streams, where dropping the reader mid-session would emit a
/// STOP_SENDING a strict peer treats as a protocol violation.
async fn goaway_test(scheme: &str, version: &str, wire_timeout: Option<Duration>) {
	let version: moq_net::Version = version.parse().unwrap();
	let broadcast = Broadcast::holding(b"pre-goaway");
	let (mut server, addr) = server(Some(version)).await;

	let mut viewer = Viewer::new();
	let client = client(Some(version)).with_subscriber(viewer.origin.clone());
	let accept = async {
		let request = server.accept().await.expect("accept");
		request.with_publisher(&broadcast.origin).ok().await.expect("session")
	};
	let (session, connection) = tokio::join!(accept, connect_once(client, url(scheme, addr)));
	let (_client, connection) = connection.expect("connect");
	let track = viewer.receive(b"pre-goaway").await;

	// Take the drain handle while the session is still up. Honoring a GOAWAY ends a
	// one-shot connection, so `live()` is `None` once the notice actually lands.
	let draining = connection.live().expect("connected").draining;
	let deadline = Duration::from_secs(5);
	session
		.goaway(moq_net::goaway::Goaway::redirect("https://elsewhere.example/").with_timeout(Some(deadline)))
		.expect("send goaway");
	let goaway = within("the goaway", kio::wait(|waiter| draining.poll(waiter)))
		.await
		.expect("session closed before GOAWAY");
	assert_eq!(goaway.uri(), "https://elsewhere.example/");
	assert_eq!(goaway.timeout(), wire_timeout);
	assert!(matches!(
		draining.poll(&kio::Waiter::noop()),
		std::task::Poll::Ready(Ok(_))
	));

	// Honor the GOAWAY: leave, letting the server's drain complete cleanly.
	drop(track);
	drop(connection);
	within("the server's drain", session.closed()).await;
}

#[tokio::test]
async fn goaway_moq_lite_05_webtransport() {
	goaway_test("https", "moq-lite-05", None).await;
}

#[tokio::test]
async fn goaway_moq_transport_22_quic() {
	goaway_test("moqt", "moq-transport-22", Some(Duration::from_secs(5))).await;
}

/// Reject every session with `code`, counting them.
fn reject_all(
	mut server: moq_tokio::Listener,
	code: moq_net::SessionError,
) -> tokio::sync::mpsc::UnboundedReceiver<()> {
	let (accepted, accepts) = tokio::sync::mpsc::unbounded_channel();
	tokio::spawn(async move {
		while let Ok(request) = server.accept().await {
			let _ = accepted.send(());
			request.reject(code.clone());
		}
	});
	accepts
}

/// Check the dial failed as `expected`.
fn assert_refused(connection: moq_tokio::Result<moq_tokio::Connection>, expected: moq_tokio::ConnectError) {
	let err = connection.expect_err("the dial unexpectedly succeeded");
	assert_eq!(err.connect_error(), Some(expected), "unexpected error: {err}");
}

/// A rejection at the MoQ layer lands after the transport handshake, so the dial
/// itself succeeds and the rejection arrives as the session's close, before the client
/// ever reports it connected. That close rides the specified UNAUTHORIZED session code, so
/// it decodes back into a typed error rather than an opaque transport string, which
/// `established` returns.
#[tokio::test]
async fn session_close_surfaces_a_rejection_code() {
	let (server, addr) = server(None).await;
	let _accepts = reject_all(server, moq_net::SessionError::Unauthorized);
	let connection = connect_once(client(None), url("https", addr)).await;
	assert_refused(
		connection.map(|(_, connection)| connection),
		moq_tokio::ConnectError::Unauthorized,
	);
}

/// The same rejection of a first session under the reconnect loop ends it with the code,
/// as a refused first dial does: on these versions the refusal arrives after ALPN, so the
/// transport connected first, yet redialing would only present the same credential again.
/// The refused session never reports as connected.
#[tokio::test]
async fn reconnect_ends_on_a_first_session_rejection() {
	for code in [
		moq_net::SessionError::Unauthorized,
		moq_net::SessionError::MalformedAuthToken,
		moq_net::SessionError::Expired,
	] {
		let (server, addr) = server(None).await;
		let mut accepts = reject_all(server, code.clone());
		let connection = client(None).connect(url("https", addr));
		let monitor = connection.monitor();
		within("the rejection to end the loop", connection)
			.await
			.expect_err("a rejected first session must surface as an error");
		assert_eq!(
			monitor.state().connects,
			0,
			"{code:?} showed the refused session as connected"
		);
		accepts.try_recv().expect("the first dial");
		assert!(accepts.try_recv().is_err(), "{code:?} was redialed");
	}
}

/// Once a session stayed up past the healthy bar, the same rejection redials with backoff
/// like any other close: the loop does not judge the error's kind.
#[tokio::test]
async fn reconnect_retries_a_rejection_after_a_healthy_session() {
	const HEALTHY: Duration = Duration::from_millis(50);
	let (mut server, addr) = server(None).await;

	let (accepted, mut accepts) = tokio::sync::mpsc::unbounded_channel();
	let (end_first, first_ended) = tokio::sync::oneshot::channel::<()>();
	let server_handle = tokio::spawn(async move {
		let first = server.accept().await.expect("no first session").ok().await?;
		let _ = accepted.send(());
		let _ = first_ended.await;
		first.abort(moq_net::Error::Stream(moq_net::StreamError::Cancel));
		while let Ok(request) = server.accept().await {
			let _ = accepted.send(());
			request.reject(moq_net::SessionError::Unauthorized);
		}
		Ok::<_, anyhow::Error>(())
	});

	let mut config = moq_tokio::client::Config::default();
	config.connect = client_config();
	config.healthy = Some(HEALTHY);
	let connection = config.init().unwrap().connect(url("https", addr));
	let connection = within("connect", connection).await.unwrap();
	within("accept", accepts.recv()).await.unwrap();
	kio::clock::sleep(HEALTHY).await;
	end_first.send(()).unwrap();
	for _ in 0..2 {
		tokio::select! {
			accepted = accepts.recv() => assert_eq!(accepted, Some(()), "the server stopped accepting"),
			result = connection.closed() => panic!("the rejection ended the loop: {result:?}"),
			_ = kio::clock::sleep(TIMEOUT) => panic!("never redialed"),
		}
	}
	server_handle.abort();
}

/// `abort` must carry its code to the peer, not merely stop the loop: the code is
/// the whole reason it takes one. Reconnecting stays on, since that is the mode
/// where the loop would otherwise redial straight past the stop.
///
/// This covers the ordinary path, where a session is live when `abort` runs. The
/// race it is paired with (a redial landing inside the abort window) is not
/// reachable from here, since it turns on when tokio cancels the loop task.
#[tokio::test]
async fn abort_carries_its_code_to_the_peer() {
	let (mut server, addr) = server(None).await;
	let accept = async { server.accept().await.expect("accept").ok().await.expect("session") };
	let (session, connection) = within("connect", async {
		tokio::join!(accept, async { client(None).connect(url("https", addr)).await })
	})
	.await;

	connection
		.expect("connect")
		.abort(moq_net::Error::Stream(moq_net::StreamError::App(42)));
	let reason = within("the peer to see the close", session.closed()).await;
	assert!(
		matches!(reason, moq_net::Error::Session(moq_net::SessionError::App(42))),
		"unexpected close: {reason}"
	);
}

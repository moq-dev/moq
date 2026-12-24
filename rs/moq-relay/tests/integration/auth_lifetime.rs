//! End-to-end tests of the lease a session holds, through a real moq-relay.
//!
//! Stands up the relay's native accept loop (`Connection::run` over `tcp://`
//! or QUIC) or its axum WebSocket path (`serve_ws` over `ws://`), points it at a
//! scripted auth server, connects a publisher and a subscriber, confirms media
//! flows, then asserts the relay follows the server's word: a re-check that moves
//! the tier retags the live session's stats, a changed grant re-authorizes it in
//! place, a moved root or a refusal closes it, and every close reports `end` with
//! what it moved.
//! The last tests swap the server for an in-process decider answering
//! `Admissions`, and prove the lease it drives reaches the session the same way,
//! including an outage that keeps it until exactly `expires`, on a clock only
//! the test moves.

use moq_net::frame::Frame;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use moq_auth::{Event, Grant, Prefixes, Request};
use moq_net::stats;
use moq_relay::web;
use moq_relay::{Config, Connection, Relay, auth, cluster};

use crate::{next_update, signed_client, timed};

/// Bounds a wait on the host clock. Under `crate::manual()` it never fires, and nextest's
/// `terminate-after` bounds the test instead.
const TIMEOUT: Duration = Duration::from_secs(10);

/// What the scripted server answers next, per event.
#[derive(Clone)]
enum Answer {
	Grant(Grant),
	Status(u16),
	Token(Grant, moq_auth::Token),
	/// A 403 carrying a typed refusal.
	Refuse(moq_auth::refusal::Reason),
}

/// A server whose answers the test changes mid-session, recording every request.
#[derive(Clone)]
struct Script {
	connect: Arc<Mutex<Answer>>,
	revalidate: Arc<Mutex<Answer>>,
	/// A re-check answer for one-shot HTTP sessions only, so a test can move a
	/// fetch without touching the sessions serving it.
	revalidate_http: Arc<Mutex<Option<Answer>>>,
	seen: Arc<Mutex<Vec<Request>>>,
	/// Answers each `end` only once a permit is added, when [`Self::hold_ends`] set it.
	end_gate: Arc<Mutex<Option<Arc<tokio::sync::Semaphore>>>>,
	/// Bumped as each request arrives, so a test awaits one instead of sleeping.
	arrived: Arc<tokio::sync::watch::Sender<()>>,
}

impl Script {
	fn new(grant: Grant) -> Self {
		Self {
			connect: Arc::new(Mutex::new(Answer::Grant(grant.clone()))),
			revalidate: Arc::new(Mutex::new(Answer::Grant(grant))),
			revalidate_http: Arc::new(Mutex::new(None)),
			seen: Arc::new(Mutex::new(Vec::new())),
			end_gate: Arc::default(),
			arrived: Arc::new(tokio::sync::watch::Sender::new(())),
		}
	}

	/// Hold every `end` reply until the returned gate gets a permit.
	fn hold_ends(&self) -> Arc<tokio::sync::Semaphore> {
		let gate = Arc::new(tokio::sync::Semaphore::new(0));
		*self.end_gate.lock().unwrap() = Some(gate.clone());
		gate
	}

	fn on_connect(&self, answer: Answer) {
		*self.connect.lock().unwrap() = answer;
	}

	fn on_revalidate(&self, answer: Answer) {
		*self.revalidate.lock().unwrap() = answer;
	}

	fn on_revalidate_http(&self, answer: Answer) {
		*self.revalidate_http.lock().unwrap() = Some(answer);
	}

	fn ends(&self) -> Vec<Request> {
		self.seen
			.lock()
			.unwrap()
			.iter()
			.filter(|r| is_end(r))
			.cloned()
			.collect()
	}

	/// Wait until the requests seen so far satisfy `done`, and return them.
	async fn until(&self, what: &str, done: impl Fn(&[Request]) -> bool) -> Vec<Request> {
		let mut arrived = self.arrived.subscribe();
		let waited = kio::clock::timeout(TIMEOUT, async {
			loop {
				let seen = self.seen.lock().unwrap().clone();
				if done(&seen) {
					return seen;
				}
				arrived.changed().await.expect("the script outlives its waiters");
			}
		})
		.await;
		waited.unwrap_or_else(|_| panic!("{what}: got {:?}", self.seen.lock().unwrap()))
	}

	/// Wait for at least `n` `end`s, and return every one.
	async fn ends_at_least(&self, n: usize, what: &str) -> Vec<Request> {
		self.until(what, |seen| seen.iter().filter(|r| is_end(r)).count() >= n)
			.await;
		self.ends()
	}

	async fn handle(State(script): State<Script>, Json(request): Json<Request>) -> Response {
		script.seen.lock().unwrap().push(request.clone());
		script.arrived.send_replace(());
		let answer = match request.event {
			Event::Connect | Event::Attach { .. } => script.connect.lock().unwrap().clone(),
			Event::Revalidate { .. } if request.transport == moq_auth::Transport::Http => script
				.revalidate_http
				.lock()
				.unwrap()
				.clone()
				.unwrap_or_else(|| script.revalidate.lock().unwrap().clone()),
			Event::Revalidate { .. } => script.revalidate.lock().unwrap().clone(),
			Event::End { .. } => {
				let gate = script.end_gate.lock().unwrap().clone();
				if let Some(gate) = gate {
					drop(gate.acquire().await);
				}
				return StatusCode::NO_CONTENT.into_response();
			}
			_ => return StatusCode::BAD_REQUEST.into_response(),
		};
		match answer {
			Answer::Grant(grant) => Json(grant).into_response(),
			Answer::Token(grant, token) if request.token.as_ref() == Some(&token) => Json(grant).into_response(),
			Answer::Token(..) => StatusCode::UNAUTHORIZED.into_response(),
			Answer::Status(code) => StatusCode::from_u16(code).unwrap().into_response(),
			Answer::Refuse(reason) => {
				let mut refusal = moq_auth::Refusal::default();
				refusal.reason = reason;
				(StatusCode::FORBIDDEN, Json(refusal)).into_response()
			}
		}
	}

	/// Serve on a loopback port for the test's lifetime, returning the URL.
	async fn spawn(&self) -> url::Url {
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind auth");
		let url = format!("http://{}/", listener.local_addr().unwrap()).parse().unwrap();
		let app = Router::new().route("/", post(Self::handle)).with_state(self.clone());
		tokio::spawn(async move { axum::serve(listener, app).await });
		url
	}
}

fn all() -> Prefixes {
	Prefixes::all()
}

/// How often [`grant`] asks to be re-checked.
const CADENCE: Duration = Duration::from_secs(1);

/// Everything under the dialed path, re-checked every [`CADENCE`], good for `expires_in`.
fn grant(expires_in: Duration) -> Grant {
	let mut grant = Grant::new(all(), all());
	grant.expires = Some(kio::clock::wall() + expires_in);
	grant.revalidate = Some(CADENCE);
	grant
}

/// An `Auth` asking the server at `url`.
fn build_auth(url: url::Url) -> moq_relay::auth::Auth {
	let mut config = auth::Config::default();
	config.url = Some(url);
	config
		.init("test-relay", &moq_tokio::tls::Connect::default(), false)
		.expect("auth init")
}

/// Stand up the relay's accept loop on a plain-TCP qmux listener and return the
/// port plus an abort handle.
async fn spawn_relay(auth: moq_relay::auth::Auth) -> (u16, tokio::task::JoinHandle<()>) {
	let cluster = crate::spawn_cluster(cluster::Options::default());
	spawn_relay_with(auth, cluster).await
}

/// [`spawn_relay`] serving `cluster`.
async fn spawn_relay_with(
	auth: moq_relay::auth::Auth,
	cluster: cluster::Cluster,
) -> (u16, tokio::task::JoinHandle<()>) {
	spawn_relay_config(auth, cluster, moq_tokio::listen::Config::default()).await
}

async fn spawn_relay_config(
	auth: moq_relay::auth::Auth,
	cluster: cluster::Cluster,
	mut config: moq_tokio::listen::Config,
) -> (u16, tokio::task::JoinHandle<()>) {
	let _ = rind_rustls::default_provider().install_default();
	config.tcp.bind = Some("127.0.0.1:0".parse().expect("parse addr"));
	let server = config.init(Default::default()).expect("server init");
	let mut server = server.listen().await.expect("listen");
	let port = server.tcp_local_addr().expect("TCP listener is configured").port();

	let handle = tokio::spawn(async move {
		let mut id = 0;
		while let Ok(request) = server.accept().await {
			let conn = Connection::new(request, cluster.clone(), auth.clone()).with_id(id);
			id += 1;
			tokio::spawn(async move {
				conn.run().await;
			});
		}
	});

	(port, handle)
}

/// Stand up the relay's axum web stack with WebSocket enabled and return the
/// port plus an abort handle.
async fn spawn_ws_relay(auth: moq_relay::auth::Auth) -> (u16, tokio::task::JoinHandle<()>) {
	let cluster = crate::spawn_cluster(cluster::Options::default());
	spawn_ws_relay_with(auth, cluster).await
}

async fn spawn_ws_relay_with(
	auth: moq_relay::auth::Auth,
	cluster: cluster::Cluster,
) -> (u16, tokio::task::JoinHandle<()>) {
	let _ = rind_rustls::default_provider().install_default();

	let mut web_config = web::Config::default();
	web_config.ws = true;
	web_config.http.listen = Some("127.0.0.1:0".parse().expect("parse listen"));
	let listen = moq_tokio::listen::Config::default();
	let web = web::Builder::new(auth, cluster, crate::certificates(), web_config)
		.with_listen(&listen)
		.expect("valid listen config")
		.build()
		.bind()
		.expect("bind web listener");
	let port = web.addrs().http.expect("HTTP listener is configured").port();

	let handle = tokio::spawn(async move {
		let _ = web.run().await;
	});

	(port, handle)
}

fn client() -> moq_tokio::Client {
	client_versions(Vec::new())
}

/// [`client`] offering only `versions`, or the defaults when empty.
fn client_versions(versions: Vec<moq_net::Version>) -> moq_tokio::Client {
	let mut config = moq_tokio::connect::Config::default();
	config.version = versions;
	config.tls.insecure = Some(true);
	config.websocket.delay = Some((Duration::ZERO).into());
	config.bind = Some("127.0.0.1:0".parse().expect("parse bind"));
	config
		.init(Default::default())
		.expect("client init")
		.with_reconnect(false)
}

fn room_url(scheme: &str, port: u16) -> url::Url {
	format!("{scheme}://127.0.0.1:{port}/room?jwt=token")
		.parse()
		.expect("parse url")
}

/// Connect a publisher and a subscriber to `url` and prove one frame
/// round-trips. Returns both sessions so the caller can watch them close.
async fn connect_and_round_trip(url: &url::Url) -> (moq_tokio::Connection, moq_tokio::Connection) {
	let pub_origin = moq_tokio::origin::spawn();
	let broadcast = pub_origin
		.route("test", moq_net::origin::RouteOptions::default())
		.expect("create broadcast");
	let track = broadcast
		.broadcast()
		.create_track("video", timed())
		.expect("create track");
	let group = track
		.append_group(Frame::new(
			moq_net::Timestamp::from_millis(track.largest().map_or(0, |largest| largest.group + 1)).unwrap(),
			b"hello".as_ref(),
		))
		.expect("append group");
	group.finish().expect("finish group");

	let pub_session = kio::clock::timeout(
		TIMEOUT,
		client()
			.with_publisher(pub_origin.consume())
			.with_reconnect(false)
			.connect(url.clone()),
	)
	.await
	.expect("publisher connect timeout")
	.expect("publisher connect failed");

	let sub_origin = moq_tokio::origin::spawn();
	let sub_consumer = sub_origin.consume();
	let mut announcements = sub_consumer.routes();
	let sub_session = kio::clock::timeout(
		TIMEOUT,
		client()
			.with_subscriber(sub_origin)
			.with_reconnect(false)
			.connect(url.clone()),
	)
	.await
	.expect("subscriber connect timeout")
	.expect("subscriber connect failed");

	let (update, active) = kio::clock::timeout(TIMEOUT, next_update(&mut announcements))
		.await
		.expect("announcement timeout")
		.expect("origin closed");
	assert_eq!(update.prefix.as_str(), "test");
	assert!(active, "expected announce, got retraction");
	let bc = sub_consumer
		.request("test", None)
		.await
		.expect("announced broadcast resolves");

	let mut track_sub = bc.track("video").unwrap().subscribe(None).await.expect("consume_track");
	let mut group_sub = kio::clock::timeout(TIMEOUT, track_sub.recv_group())
		.await
		.expect("recv_group timeout")
		.expect("recv_group failed")
		.expect("track closed prematurely");
	let frame = kio::clock::timeout(TIMEOUT, group_sub.read_frame())
		.await
		.expect("read_frame timeout")
		.expect("read_frame failed")
		.expect("group closed prematurely");
	assert_eq!(&frame.payload[..], b"hello");

	drop(track);
	drop(broadcast);

	(pub_session, sub_session)
}

/// A connect the server refuses, or cannot answer, never carries a session: the
/// transport may complete its handshake before the relay's verdict, so a session
/// that establishes has to close right away.
async fn assert_refused(url: &url::Url) {
	assert_refused_with(client(), url).await;
}

async fn assert_refused_with(client: moq_tokio::Client, url: &url::Url) {
	let origin = moq_tokio::origin::spawn();
	let result = kio::clock::timeout(
		TIMEOUT,
		client
			.with_subscriber(origin)
			.with_reconnect(false)
			.connect(url.clone()),
	)
	.await
	.expect("connect timeout");
	if let Ok(session) = result {
		let closed = kio::clock::timeout(Duration::from_secs(3), session.closed())
			.await
			.expect("the relay admitted a session the server refused");
		assert!(closed.is_err(), "a refused session closed cleanly");
	}
}

/// A QUIC relay, verifying client certificates against `root` when given.
async fn spawn_quic_relay(
	auth: moq_relay::auth::Auth,
	root: Option<std::path::PathBuf>,
) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
	let cluster = crate::spawn_cluster(cluster::Options::default());
	spawn_quic_relay_with(auth, root, cluster).await
}

/// [`spawn_quic_relay`] serving `cluster`.
async fn spawn_quic_relay_with(
	auth: moq_relay::auth::Auth,
	root: Option<std::path::PathBuf>,
	cluster: cluster::Cluster,
) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
	let _ = rind_rustls::default_provider().install_default();
	let mut config = moq_tokio::listen::Config::default();
	config.bind = Some("127.0.0.1:0".parse().unwrap());
	config.tls.generate = vec!["localhost".into()];
	config.tls.root = root.into_iter().collect();
	let server = config.init(Default::default()).expect("server init");
	let addr = server.local_addr().expect("quic addr");
	let mut server = server.listen().await.expect("listen");
	let handle = tokio::spawn(async move {
		while let Ok(request) = server.accept().await {
			let conn = Connection::new(request, cluster.clone(), auth.clone());
			tokio::spawn(async move {
				conn.run().await;
			});
		}
	});
	(addr, handle)
}

async fn assert_closed(session: moq_tokio::Connection, what: &str) {
	let _ = kio::clock::timeout(TIMEOUT, session.closed())
		.await
		.unwrap_or_else(|_| panic!("relay should close the {what} session"));
}

fn is_end(request: &Request) -> bool {
	matches!(request.event, Event::End { .. })
}

/// The reason an `end` carries for a session its client closed.
fn client_closed() -> moq_auth::lease::Reason {
	"closed".into()
}

/// Close `sessions` from the client and assert each `end` reports that close, so the
/// relay had ended none of them first. Earlier ends must have arrived already.
async fn assert_open_until_closed(
	script: &Script,
	sessions: impl IntoIterator<Item = moq_tokio::Connection>,
	what: &str,
) {
	let before = script.ends().len();
	let mut closing = 0;
	for session in sessions {
		session.abort(moq_net::Error::Stream(moq_net::StreamError::Cancel));
		closing += 1;
	}
	let ends = script.ends_at_least(before + closing, what).await;
	for end in &ends[before..] {
		let Event::End { reason, .. } = &end.event else {
			unreachable!()
		};
		assert_eq!(*reason, client_closed(), "{what}: the relay ended the session first");
	}
}

/// The scripted server admits, and every request carries what the relay knows.
#[tokio::test]
async fn admits_and_reports_the_session() {
	let _clock = crate::manual();
	let script = Script::new(grant(Duration::from_secs(3600)));
	let (port, relay) = spawn_relay(build_auth(script.spawn().await)).await;
	let (pub_session, sub_session) = connect_and_round_trip(&room_url("tcp", port)).await;

	let seen = script.seen.lock().unwrap().clone();
	let connect = seen.iter().find(|r| r.event == Event::Connect).expect("a connect");
	assert_eq!(connect.node, "test-relay");
	assert_eq!(connect.transport, moq_auth::Transport::Tcp);
	assert_eq!(pub_session.transport(), Some(moq_tokio::Transport::Tcp));
	assert_eq!(connect.path, "/room");
	assert_eq!(connect.query.as_deref(), Some("jwt=token"));
	assert!(connect.remote.is_some_and(|addr| addr.ip().is_loopback()));
	assert!(connect.local.is_some_and(|addr| addr.port() == port));
	assert!(connect.tls.is_none());
	assert!(connect.token.is_none(), "moq-lite carries no SETUP token");

	drop(pub_session);
	drop(sub_session);
	relay.abort();
}

/// A `tls://` session reaches the auth server as `tls`, and both ends of it report `tls`, so
/// a policy keyed on `tcp` sees only the plaintext link.
#[tokio::test]
async fn reports_a_tls_session_as_tls() {
	let _clock = crate::manual();
	let script = Script::new(grant(Duration::from_secs(3600)));
	let mut config = moq_tokio::listen::Config::default();
	config.tcp.tls = Some(true);
	config.tls.generate = vec!["localhost".into()];
	let cluster = crate::spawn_cluster(cluster::Options::default());
	let (port, relay) = spawn_relay_config(build_auth(script.spawn().await), cluster, config).await;
	let (pub_session, sub_session) = connect_and_round_trip(&room_url("tls", port)).await;

	let seen = script.seen.lock().unwrap().clone();
	let connect = seen.iter().find(|r| r.event == Event::Connect).expect("a connect");
	assert_eq!(connect.transport, moq_auth::Transport::Tls);
	assert_eq!(pub_session.transport(), Some(moq_tokio::Transport::Tls));
	assert_eq!(sub_session.transport(), Some(moq_tokio::Transport::Tls));

	drop(pub_session);
	drop(sub_session);
	relay.abort();
}

/// Write all of `data` to a raw qmux stream.
async fn write_all(send: &mut qmux::SendStream, mut data: &[u8]) {
	use moq_net::transport::poll::SendStream as _;
	while !data.is_empty() {
		let n = send.write(data).await.expect("write");
		data = &data[n..];
	}
}

/// A moq-transport client's SETUP token reaches the auth server byte for byte.
#[tokio::test]
async fn forwards_the_setup_token() {
	let _clock = crate::manual();
	use moq_net::transport::poll::{RecvStream as _, Session as _};

	for websocket in [false, true] {
		let value = [0x00, 0xff, 0x80, b'x'];
		let token = moq_auth::Token::new(moq_auth::Token::OUT_OF_BAND, value.to_vec());
		let script = Script::new(grant(Duration::from_secs(3600)));
		// Anonymous admission fails, so a SERVER_SETUP proves the token's grant was used.
		script.on_connect(Answer::Token(grant(Duration::from_secs(3600)), token.clone()));
		let auth = build_auth(script.spawn().await);
		let (port, relay) = if websocket {
			spawn_ws_relay(auth).await
		} else {
			spawn_relay(auth).await
		};

		// Draft-18 SETUP (0x2F00): AUTHORIZATION TOKEN (3), USE_VALUE (3), Token Type 0.
		let encoded = [&[0x03, 0x00][..], &value].concat();
		let params = [&[0x03, encoded.len() as u8][..], &encoded].concat();
		let setup = [&[0xaf, 0x00][..], &(params.len() as u16).to_be_bytes(), &params].concat();
		let session = if websocket {
			let (session, driver) = qmux::ws::Client::new()
				.with_protocol("moqt-18", &[qmux::Version::QMux01])
				.connect(&format!("ws://127.0.0.1:{port}/room?source=setup"))
				.await
				.expect("connect WebSocket");
			tokio::spawn(driver);
			session
		} else {
			let (session, driver) = qmux::tcp::connect(("127.0.0.1", port), {
				let mut config = qmux::Config::new(qmux::Version::QMux01);
				config.protocol = qmux::Protocol::Negotiate(vec!["moqt-18".into()]);
				config
			})
			.await
			.expect("connect TCP");
			tokio::spawn(driver);
			session
		};
		let mut send = session
			.open_uni(Default::default())
			.await
			.expect("open the setup stream");
		write_all(&mut send, &setup).await;
		let mut recv = kio::clock::timeout(TIMEOUT, session.accept_uni())
			.await
			.expect("SETUP timeout")
			.expect("the server's setup stream");
		let reply = kio::clock::timeout(TIMEOUT, recv.read_chunk(1))
			.await
			.expect("SETUP timeout")
			.expect("SETUP");
		assert_eq!(reply.map(|chunk| chunk.len()), Some(1));
		let seen = script.seen.lock().unwrap().clone();
		let connect = seen.iter().find(|r| r.event == Event::Connect).expect("a connect");
		assert_eq!(connect.token, Some(token));
		if websocket {
			assert_eq!(connect.transport, moq_auth::Transport::WebSocket);
			assert_eq!(connect.path, "/room");
			assert_eq!(connect.query.as_deref(), Some("source=setup"));
			// Plain `ws://` has no SNI; the `Host` header never stands in for one.
			assert_eq!(connect.server_name, None);
			assert!(connect.remote.is_some_and(|addr| addr.ip().is_loopback()));
			assert_eq!(connect.alpn.as_deref(), Some("qmux-01.moqt-18"));
		}
		relay.abort();
	}
}

/// A configured token is the connection credential: on lite-07 it reaches the auth server
/// as the SETUP token with nothing in the query, and on lite-06, which has no SETUP token,
/// in the query as a `?jwt=`.
#[tokio::test]
async fn a_configured_token_is_the_connection_credential() {
	let _clock = crate::manual();
	let token = moq_auth::Token::new(moq_auth::Token::OUT_OF_BAND, b"credential".to_vec());
	for (versions, setup, query) in [
		(vec!["moq-lite-07"], Some(token.clone()), None),
		(vec!["moq-lite-06"], None, Some("jwt=credential")),
	] {
		let script = Script::new(grant(Duration::from_secs(3600)));
		// Over SETUP, anonymous admission fails, so an established session proves the token
		// was used. The scripted server cannot check a query token, so that case only asserts
		// what it was sent.
		if let Some(token) = &setup {
			script.on_connect(Answer::Token(grant(Duration::from_secs(3600)), token.clone()));
		}
		let (port, relay) = spawn_relay(build_auth(script.spawn().await)).await;

		let mut config = moq_tokio::connect::Config::default();
		config.version = versions.iter().map(|version| version.parse().unwrap()).collect();
		let client = config
			.init(Default::default())
			.unwrap()
			.with_credentials(vec!["credential".parse().unwrap()]);
		let url: url::Url = format!("tcp://127.0.0.1:{port}/room").parse().unwrap();
		let session = kio::clock::timeout(
			TIMEOUT,
			client
				.with_reconnect(false)
				.with_subscriber(moq_tokio::origin::spawn())
				.connect(url),
		)
		.await
		.expect("connect timeout")
		.expect("the configured token was refused");
		if setup.is_some() {
			// Lite-07 answers the SETUP token over AUTH, so its grant proves admission.
			let mut grant = session.auth().grant();
			kio::clock::timeout(TIMEOUT, async {
				while grant.peek().is_none() {
					grant.changed().await.expect("the relay refused the configured token");
				}
			})
			.await
			.expect("grant timeout");
		}

		// Lite-06 has no AUTH answer and a client is live before admission, so wait for
		// what the server was sent.
		let seen = script
			.until(&format!("{versions:?}: a connect"), |seen| {
				seen.iter().any(|r| r.event == Event::Connect)
			})
			.await;
		let connect = seen.iter().find(|r| r.event == Event::Connect).expect("a connect");
		assert_eq!(connect.token, setup, "{versions:?}");
		assert_eq!(connect.query.as_deref(), query, "{versions:?}");
		session.abort(moq_net::Error::Stream(moq_net::StreamError::Cancel));
		relay.abort();
	}
}

/// A URL carrying a lone empty `?jwt=` still connects with a configured token: the dial
/// replaces it rather than sending a second `jwt` the verifier refuses as a duplicate.
#[tokio::test]
async fn a_configured_token_replaces_an_empty_url_jwt() {
	let keys = tempfile::tempdir().unwrap();
	let key = moq_auth::Key::generate(moq_auth::Algorithm::HS256, None).unwrap();
	let key_path = keys.path().join("key.jwk");
	key.to_file(&key_path).unwrap();
	let claims = moq_auth::Claims::default()
		.with_root("room")
		.with_subscribe([moq_auth::Prefix::all()]);
	let token = key.sign(&claims).unwrap();

	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let mut policy = moq_auth::serve::Policy::default();
	policy.keys = Some(moq_auth::serve::Keys::File(key_path));
	let server = moq_auth::serve::Server::new(policy).unwrap();
	let auth_url: url::Url = format!("http://{}/", listener.local_addr().unwrap()).parse().unwrap();
	let verifier = tokio::spawn(async move { axum::serve(listener, server.router()).await.unwrap() });
	let (port, relay) = spawn_relay(build_auth(auth_url)).await;

	// The default versions include ones without a SETUP token, so the token rides the URL too.
	let client = client().with_credentials(vec![token.parse().unwrap()]);
	let url: url::Url = format!("tcp://127.0.0.1:{port}/room?jwt=").parse().unwrap();
	let session = kio::clock::timeout(TIMEOUT, client.with_subscriber(moq_tokio::origin::spawn()).connect(url))
		.await
		.expect("connect timeout")
		.expect("the configured token was refused");
	let mut grant = session.auth().grant();
	kio::clock::timeout(TIMEOUT, async {
		while grant.peek().is_none() {
			grant.changed().await.expect("the relay refused the configured token");
		}
	})
	.await
	.expect("grant timeout");

	session.abort(moq_net::Error::Stream(moq_net::StreamError::Cancel));
	relay.abort();
	verifier.abort();
}

/// A refusal at connect, a 5xx, and a garbage reply all refuse the session.
#[tokio::test]
async fn refusals_and_outages_refuse_at_connect() {
	let _clock = crate::manual();
	let script = Script::new(grant(Duration::from_secs(3600)));
	let (port, relay) = spawn_relay(build_auth(script.spawn().await)).await;

	for status in [403, 500, 503] {
		script.on_connect(Answer::Status(status));
		assert_refused(&room_url("tcp", port)).await;
	}
	script.on_connect(Answer::Grant(Grant::default()));
	assert_refused(&room_url("tcp", port)).await;

	relay.abort();
}

/// A refused session logs the path it dialed, escaped, and neither its token nor a LAN proof.
#[tokio::test]
async fn a_refusal_logs_the_dialed_path_without_credentials() {
	let _clock = crate::manual();
	let script = Script::new(grant(Duration::from_secs(3600)));
	script.on_connect(Answer::Status(403));
	let (port, relay) = spawn_relay(build_auth(script.spawn().await)).await;

	for (dialed, logged) in [
		("rooms/lobby?jwt=private-token", r#"path="/rooms/lobby""#),
		(".cluster/private-proof", r#"path="/.cluster""#),
	] {
		let logs = crate::logs::Logs::default();
		let _logging = logs.capture();
		let url = format!("tcp://127.0.0.1:{port}/{dialed}").parse().unwrap();
		assert_refused(&url).await;
		logs.wait_for("connection closed").await;
		let text = logs.text();
		assert!(text.contains(logged), "{text}");
		assert!(!text.contains("private"), "{text}");
	}

	relay.abort();
}

/// A re-check that moves the tier and stats label keeps the session and retags its
/// stats live: both sessions' presence leaves the old tier and label for the new
/// ones, and media sent afterwards records there in both directions.
#[tokio::test]
async fn a_moved_tier_retags_the_live_session() {
	let clock = crate::manual();
	let mut labeled = grant(Duration::from_secs(3600));
	labeled.label = Some("project/key/1".into());
	let script = Script::new(labeled);
	let mut cluster = crate::spawn_cluster(cluster::Options::default());
	cluster.stats = stats::Registry::new(stats::Config::new());
	let registry = cluster.stats.clone();
	let (port, relay) = spawn_relay_with(build_auth(script.spawn().await), cluster).await;
	let url = room_url("tcp", port);

	let moved = stats::Tier::new(moq_net::Path::from_static("moved"));
	let active = |tier: &stats::Tier| {
		registry
			.snapshot()
			.sessions()
			.into_iter()
			.find(|(t, _)| t == tier)
			.map_or(0, |(_, presence)| presence.active())
	};
	let bytes = |tier: &stats::Tier, role: stats::Role| {
		registry
			.snapshot()
			.traffic()
			.into_iter()
			.find(|(t, r, _)| t == tier && *r == role)
			.map_or(0, |(_, _, traffic)| traffic.bytes)
	};
	// Each label's (active sessions, sent bytes, received bytes), from one report.
	let labels = || {
		let mut report = stats::Report::default();
		registry.report(&mut report, moq_net::clock::Instant::now());
		report
			.sessions
			.into_iter()
			.map(|entry| {
				let presence = entry.presence;
				(
					(entry.tier, entry.label.to_string()),
					(presence.active(), presence.sent_bytes, presence.received_bytes),
				)
			})
			.collect::<HashMap<_, _>>()
	};

	// A publisher whose track stays open across the move, and a subscriber to it.
	let pub_origin = moq_tokio::origin::spawn();
	let broadcast = pub_origin
		.route("test", moq_net::origin::RouteOptions::default())
		.expect("create broadcast");
	let track = broadcast
		.broadcast()
		.create_track("video", timed())
		.expect("create track");
	let pub_session = kio::clock::timeout(
		TIMEOUT,
		client()
			.with_publisher(pub_origin.consume())
			.with_reconnect(false)
			.connect(url.clone()),
	)
	.await
	.expect("publisher connect timeout")
	.expect("publisher connect failed");

	let sub_origin = moq_tokio::origin::spawn();
	let sub_consumer = sub_origin.consume();
	let mut announcements = sub_consumer.routes();
	let sub_session = kio::clock::timeout(
		TIMEOUT,
		client()
			.with_subscriber(sub_origin)
			.with_reconnect(false)
			.connect(url.clone()),
	)
	.await
	.expect("subscriber connect timeout")
	.expect("subscriber connect failed");
	let (update, announced) = kio::clock::timeout(TIMEOUT, next_update(&mut announcements))
		.await
		.expect("announcement timeout")
		.expect("origin closed");
	assert_eq!(update.prefix.as_str(), "test");
	assert!(announced, "expected announce, got retraction");
	let bc = sub_consumer
		.request("test", None)
		.await
		.expect("announced broadcast resolves");
	let mut track_sub = bc.track("video").unwrap().subscribe(None).await.expect("subscribe");

	let mut round_trip = async |payload: &'static [u8]| {
		let group = track
			.append_group(Frame::new(
				moq_net::Timestamp::from_millis(track.largest().map_or(0, |largest| largest.group + 1)).unwrap(),
				payload,
			))
			.expect("append group");
		group.finish().expect("finish group");
		let mut group = kio::clock::timeout(TIMEOUT, track_sub.recv_group())
			.await
			.expect("recv_group timeout")
			.expect("recv_group failed")
			.expect("track closed prematurely");
		let frame = kio::clock::timeout(TIMEOUT, group.read_frame())
			.await
			.expect("read_frame timeout")
			.expect("read_frame failed")
			.expect("group closed prematurely");
		assert_eq!(&frame.payload[..], payload);
	};

	round_trip(b"before").await;
	assert_eq!(active(&stats::Tier::default()), 2);
	assert_eq!(active(&moved), 0);
	assert_eq!(
		labels()[&(stats::Tier::default(), "project/key/1".to_string())],
		(2, 6, 6),
		"sessions and bytes count under the grant's label"
	);

	let mut moved_grant = grant(Duration::from_secs(3600));
	moved_grant.tier = Some("moved".into());
	moved_grant.label = Some("project/key/2".into());
	script.on_revalidate(Answer::Grant(moved_grant));

	clock.advance(CADENCE);
	// The stats signal no retag, so yield until both re-checks land; the clock stands still.
	while active(&moved) < 2 {
		tokio::task::yield_now().await;
	}
	assert_eq!(active(&stats::Tier::default()), 0, "presence left the old tier");

	let before = (
		bytes(&stats::Tier::default(), stats::Role::Publisher),
		bytes(&stats::Tier::default(), stats::Role::Subscriber),
	);
	round_trip(b"after").await;
	assert_eq!(
		(
			bytes(&stats::Tier::default(), stats::Role::Publisher),
			bytes(&stats::Tier::default(), stats::Role::Subscriber),
		),
		before,
		"nothing more records under the old tier"
	);
	assert_eq!(bytes(&moved, stats::Role::Subscriber), 5, "ingress from the publisher");
	assert_eq!(bytes(&moved, stats::Role::Publisher), 5, "egress to the subscriber");
	let labels = labels();
	assert_eq!(
		labels[&(stats::Tier::default(), "project/key/1".to_string())],
		(0, 6, 6),
		"earlier bytes stay under the old label"
	);
	assert_eq!(
		labels[&(moved.clone(), "project/key/2".to_string())],
		(2, 5, 5),
		"later presence and bytes move to the new label"
	);

	assert_open_until_closed(&script, [pub_session, sub_session], "a tier change").await;
	relay.abort();
}

/// A lost claim can first be advertised as unavailable while another route
/// gets a chance to replace it.
async fn wait_for_route(routes: &mut moq_net::origin::Routes, path: &str, available: bool) {
	loop {
		let (route, active) = next_update(routes).await.expect("the origin closed");
		if route.prefix.as_str() == path && (active && route.route.available()) == available {
			return;
		}
	}
}

/// A re-check resizes the live session in place, over TCP and WebSocket and on lite-06
/// and lite-07: a narrower grant resets the deafened path with `Unauthorized` and takes it
/// offline while a sibling under the same prefix keeps flowing, a wider one brings the path
/// back, and neither session closes.
#[tokio::test]
async fn a_rechecked_grant_resizes_live_sessions() {
	let clock = crate::manual();
	let runs = ["tcp", "ws"].map(|scheme| ["moq-lite-06", "moq-lite-07"].map(|version| (scheme, version)));
	for (scheme, version) in runs.into_iter().flatten() {
		let label = format!("{scheme} {version}");
		let client = || client_versions(vec![version.parse().unwrap()]);
		let script = Script::new(grant(Duration::from_secs(3600)));
		let auth = build_auth(script.spawn().await);
		let (port, relay) = match scheme {
			"tcp" => spawn_relay(auth).await,
			_ => spawn_ws_relay(auth).await,
		};
		let url = room_url(scheme, port);

		let pub_origin = moq_tokio::origin::spawn();
		let mut tracks = Vec::new();
		for path in ["alice/audio", "alice/video"] {
			let broadcast = pub_origin
				.route(path, moq_net::origin::RouteOptions::hidden())
				.expect("create broadcast");
			let track = broadcast
				.broadcast()
				.create_track("media", timed())
				.expect("create track");
			broadcast.announce().expect("announce broadcast");
			tracks.push((broadcast, track));
		}
		let pub_session = kio::clock::timeout(
			TIMEOUT,
			client()
				.with_publisher(pub_origin.consume())
				.with_reconnect(false)
				.connect(url.clone()),
		)
		.await
		.expect("publisher connect timeout")
		.expect("publisher connect failed");

		let sub_origin = moq_tokio::origin::spawn();
		let sub_consumer = sub_origin.consume();
		let sub_session = kio::clock::timeout(
			TIMEOUT,
			client()
				.with_subscriber(sub_origin)
				.with_reconnect(false)
				.connect(url.clone()),
		)
		.await
		.expect("subscriber connect timeout")
		.expect("subscriber connect failed");

		// Watches the deafened path come and go.
		let mut following = sub_consumer.follow("alice/audio", None).unwrap();
		let mut audio_routes = sub_consumer.routes();
		let mut subs = Vec::new();
		for path in ["alice/audio", "alice/video"] {
			let available = match path {
				"alice/audio" => kio::clock::timeout(TIMEOUT, following.available()).await,
				_ => kio::clock::timeout(TIMEOUT, sub_consumer.follow(path, None).unwrap().available()).await,
			};
			let broadcast = available
				.expect("announcement timeout")
				.expect("announced broadcast resolves")
				.unwrap();
			subs.push(
				broadcast
					.track("media")
					.unwrap()
					.subscribe(None)
					.await
					.expect("subscribe"),
			);
		}
		// Read past the path's announcement, so its loss is what comes next.
		wait_for_route(&mut audio_routes, "alice/audio", true).await;
		let send = |index: usize, sequence: u64| {
			let group = tracks[index]
				.1
				.append_group(Frame::new(
					moq_net::Timestamp::from_millis(tracks[index].1.largest().map_or(0, |largest| largest.group + 1))
						.unwrap(),
					b"media".as_ref(),
				))
				.expect("append group");
			let group = group.finish().expect("finish group");
			assert_eq!(group.start, sequence);
		};
		for (index, sub) in subs.iter_mut().enumerate() {
			send(index, 0);
			kio::clock::timeout(TIMEOUT, sub.recv_group())
				.await
				.expect("recv_group timeout")
				.expect("recv_group failed")
				.expect("track closed prematurely");
		}

		// Deafen alice's audio: everything else stays as admitted.
		let mut narrow = grant(Duration::from_secs(3600));
		narrow.subscribe.path = ["alice/video".parse().unwrap()].into_iter().collect();
		script.on_revalidate(Answer::Grant(narrow));
		clock.advance(CADENCE);

		let err = loop {
			match kio::clock::timeout(TIMEOUT, subs[0].recv_group())
				.await
				.expect("the deafened track never ended")
			{
				Ok(Some(_)) => continue,
				Ok(None) => panic!("{label}: the deafened track finished instead of ending"),
				Err(err) => break err,
			}
		};
		assert!(
			matches!(err, moq_net::Error::Stream(moq_net::StreamError::Unauthorized)),
			"{label}: {err:?}"
		);

		send(1, 1);
		let group = kio::clock::timeout(TIMEOUT, subs[1].recv_group())
			.await
			.expect("recv_group timeout")
			.expect("recv_group failed")
			.expect("the sibling track closed");
		assert_eq!(group.start, 1, "{label}");

		// The subscriber lets go of the deafened path. On lite-07 it first shows the lost
		// claim unavailable for a moment, in case another route brings it back, and hands
		// that out still: wait until it has, then move the clock past that moment (800 ms)
		// but short of the next re-check, so the wider grant below is the one that runs.
		wait_for_route(&mut audio_routes, "alice/audio", false).await;
		let hold = CADENCE * 9 / 10;
		clock.advance(hold);
		let offline = kio::clock::timeout(TIMEOUT, following.available())
			.await
			.expect("the deafened path never went offline")
			.expect("follow");
		assert!(offline.is_none(), "{label}: the deafened path is still handed out");

		// Undeafen: the path is announced again and a new subscription flows.
		script.on_revalidate(Answer::Grant(grant(Duration::from_secs(3600))));
		clock.advance(CADENCE - hold);
		let broadcast = kio::clock::timeout(TIMEOUT, following.available())
			.await
			.expect("the undeafened path was never announced again")
			.expect("announced broadcast resolves")
			.expect("the undeafened path is handed out again");
		let mut audio = broadcast
			.track("media")
			.unwrap()
			.subscribe(None)
			.await
			.expect("subscribe");
		send(0, 1);
		// The SUBSCRIBE went out with the TRACK, so the latest group when it arrived may come first.
		loop {
			let group = kio::clock::timeout(TIMEOUT, audio.recv_group())
				.await
				.expect("recv_group timeout")
				.expect("recv_group failed")
				.expect("the undeafened track closed");
			if group.start >= 1 {
				break;
			}
		}

		assert_open_until_closed(&script, [pub_session, sub_session], &format!("{label}: a resize")).await;
		relay.abort();
	}
}

/// A re-check that moves the root still closes the session: nothing it holds is
/// named the same way under the new one.
#[tokio::test]
async fn a_moved_root_closes_live_sessions() {
	let clock = crate::manual();
	let script = Script::new(grant(Duration::from_secs(3600)));
	let (port, relay) = spawn_relay(build_auth(script.spawn().await)).await;
	let (pub_session, sub_session) = connect_and_round_trip(&room_url("tcp", port)).await;

	let mut moved = grant(Duration::from_secs(3600));
	moved.root = Some("elsewhere".into());
	script.on_revalidate(Answer::Grant(moved));

	clock.advance(CADENCE);
	assert_closed(pub_session, "publisher").await;
	assert_closed(sub_session, "subscriber").await;
	relay.abort();
}

/// A refusal on re-check closes the session, and the `end` says why: a 401 refuses the
/// credential, while a 403 or an empty grant forbids a credential that reaches nothing here.
#[tokio::test]
async fn a_refusal_closes_live_sessions() {
	let clock = crate::manual();
	let answers = [
		("403", Answer::Status(403), moq_auth::lease::Reason::Forbidden),
		("401", Answer::Status(401), moq_auth::lease::Reason::Refused),
		(
			"empty grant",
			Answer::Grant(Grant::default()),
			moq_auth::lease::Reason::Forbidden,
		),
	];
	for (label, answer, expected) in answers {
		let script = Script::new(grant(Duration::from_secs(3600)));
		let (port, relay) = spawn_relay(build_auth(script.spawn().await)).await;
		let (pub_session, sub_session) = connect_and_round_trip(&room_url("tcp", port)).await;

		script.on_revalidate(answer);

		clock.advance(CADENCE);
		assert_closed(pub_session, &format!("{label} publisher")).await;
		assert_closed(sub_session, &format!("{label} subscriber")).await;

		let ends = script.ends_at_least(2, &format!("{label}: an end per session")).await;
		for end in &ends {
			let Event::End { reason, .. } = &end.event else {
				unreachable!()
			};
			assert_eq!(*reason, expected, "{label}");
		}

		relay.abort();
	}
}

#[tokio::test]
async fn http_read_trace_context() {
	let _clock = crate::manual();
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let url = format!("http://{}/", listener.local_addr().unwrap()).parse().unwrap();
	check_read_traces(listener, url).await;
}

#[cfg(unix)]
#[tokio::test]
async fn unix_read_trace_context() {
	let _clock = crate::manual();
	let dir = tempfile::tempdir().unwrap();
	let path = dir.path().join("auth.sock");
	let listener = tokio::net::UnixListener::bind(&path).unwrap();
	check_read_traces(listener, format!("unix://{}", path.display()).parse().unwrap()).await;
}

async fn check_read_traces(listener: impl axum::serve::Listener<Addr: std::fmt::Debug>, url: url::Url) {
	use axum::http::HeaderMap;
	use serde_json::Value;

	// Hold both admissions open together. The raw query distinguishes two reads
	// of the same path independently of the trace headers and arrival order.
	let both = Arc::new(tokio::sync::Barrier::new(2));
	let (send, mut seen) = tokio::sync::mpsc::unbounded_channel();
	let app = Router::new().route(
		"/",
		post(move |headers: HeaderMap, Json(body): Json<Value>| {
			let both = both.clone();
			let send = send.clone();
			async move {
				let connect = body["event"] == "connect";
				send.send((headers, body)).unwrap();
				if connect {
					both.wait().await;
				}
				Json(Grant::new(all(), all()))
			}
		}),
	);
	let server = tokio::spawn(async move { axum::serve(listener, app).await });
	let (port, relay) = spawn_ws_relay(build_auth(url)).await;
	let http = reqwest::Client::new();
	let read = |path| http.get(format!("http://127.0.0.1:{port}/{path}"));
	let first = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
	let second = "00-1234567890abcdef1234567890abcdef-1234567890abcdef-00";
	let (announced, fetch) = tokio::join!(
		read("announced/room?key=a%2Fb")
			.header("traceparent", first)
			.header("tracestate", "vendor=one")
			.header("baggage", "private=value")
			.send(),
		read("fetch/room/video?key=b")
			.header("traceparent", second)
			.header("tracestate", "vendor=two")
			.send(),
	);
	assert_eq!(announced.unwrap().status(), StatusCode::OK);
	assert_eq!(fetch.unwrap().status(), StatusCode::NOT_FOUND);
	let (missing, invalid) = tokio::join!(
		read("announced/room?key=c").send(),
		read("announced/room?key=d")
			.header("traceparent", "invalid")
			.header("tracestate", "vendor=orphan")
			.send(),
	);
	assert_eq!(missing.unwrap().status(), StatusCode::OK);
	assert_eq!(invalid.unwrap().status(), StatusCode::OK);
	let mut events = std::collections::HashSet::new();
	// One connect and one end per read, in any order across leases.
	while events.len() < 8 {
		let (headers, body) = seen.recv().await.unwrap();
		assert_eq!(body["path"], "/room");
		let query = body["query"].as_str().unwrap();
		let (parent, state) = match query {
			"key=a%2Fb" => (Some(first), Some("vendor=one")),
			"key=b" => (Some(second), Some("vendor=two")),
			"key=c" | "key=d" => (None, None),
			_ => panic!("unexpected query {query}"),
		};
		let event = body["event"].as_str().unwrap();
		assert!(matches!(event, "connect" | "end"));
		assert!(events.insert((query.to_owned(), event.to_owned())));
		for (name, expected) in [("traceparent", parent), ("tracestate", state), ("baggage", None)] {
			assert_eq!(
				headers.get(name).map(|v| v.to_str().unwrap()),
				expected,
				"{query} {name}"
			);
			assert!(body.get(name).is_none());
		}
	}
	relay.abort();
	server.abort();
}

/// The one-shot HTTP routes are sessions of their own: `/announced` is admitted
/// as `http` and ended when it answers, and `/fetch` holds its lease for as long
/// as the body streams, so a refusal on re-check cuts the transfer and the `end`
/// says why.
#[tokio::test]
async fn http_routes_hold_a_lease() {
	let clock = crate::manual();
	let script = Script::new(grant(Duration::from_secs(3600)));
	let (port, relay) = spawn_ws_relay(build_auth(script.spawn().await)).await;

	// A publisher whose group stays open, so a fetch of it keeps streaming.
	let pub_origin = moq_tokio::origin::spawn();
	let broadcast = pub_origin
		.route("test", moq_net::origin::RouteOptions::default())
		.expect("create broadcast");
	let track = broadcast
		.broadcast()
		.create_track("video", timed())
		.expect("create track");
	let group = track
		.append_group(Frame::new(
			moq_net::Timestamp::from_millis(track.largest().map_or(0, |largest| largest.group + 1)).unwrap(),
			b"hello".as_ref(),
		))
		.expect("append group");
	let pub_session = kio::clock::timeout(
		TIMEOUT,
		client()
			.with_publisher(pub_origin.consume())
			.with_reconnect(false)
			.connect(room_url("ws", port)),
	)
	.await
	.expect("publisher connect timeout")
	.expect("publisher connect failed");

	// Wait until the announcement reaches the relay before asking over HTTP:
	// the /announced handler only reports what has arrived so far.
	let sub_origin = moq_tokio::origin::spawn();
	let mut announcements = sub_origin.consume().routes();
	let _sub_session = kio::clock::timeout(
		TIMEOUT,
		client()
			.with_subscriber(sub_origin)
			.with_reconnect(false)
			.connect(room_url("ws", port)),
	)
	.await
	.expect("subscriber connect timeout")
	.expect("subscriber connect failed");
	let (update, active) = kio::clock::timeout(TIMEOUT, next_update(&mut announcements))
		.await
		.expect("announcement timeout")
		.expect("origin closed");
	assert_eq!(update.prefix.as_str(), "test");
	assert!(active, "expected announce, got retraction");

	let http = reqwest::Client::new();
	let announced = http
		.get(format!("http://127.0.0.1:{port}/announced/room?jwt=token"))
		.send()
		.await
		.expect("announced request");
	assert_eq!(announced.status(), 200);
	assert_eq!(announced.text().await.expect("announced body").trim(), "test");

	let connects: Vec<Request> = script
		.seen
		.lock()
		.unwrap()
		.iter()
		.filter(|r| r.event == Event::Connect && r.transport == moq_auth::Transport::Http)
		.cloned()
		.collect();
	assert_eq!(connects.len(), 1, "one http session for the announced request");
	assert_eq!(connects[0].path, "/room");
	assert_eq!(connects[0].query.as_deref(), Some("jwt=token"));
	assert!(connects[0].remote.is_some_and(|addr| addr.ip().is_loopback()));
	let ends = |script: &Script| -> Vec<Request> {
		script
			.ends()
			.into_iter()
			.filter(|r| r.transport == moq_auth::Transport::Http)
			.collect()
	};
	let end_reason = |request: &Request| match &request.event {
		Event::End { reason, .. } => reason.clone(),
		_ => unreachable!(),
	};
	let http_ends = |n: usize| {
		move |seen: &[Request]| {
			seen.iter()
				.filter(|r| is_end(r) && r.transport == moq_auth::Transport::Http)
				.count() >= n
		}
	};
	script.until("the announced session ended", http_ends(1)).await;
	let done = ends(&script);
	assert_eq!(done.len(), 1, "the announced session ended");
	assert_eq!(end_reason(&done[0]), "done".into());

	let mut fetch = http
		.get(format!("http://127.0.0.1:{port}/fetch/room/test/video?jwt=token"))
		.send()
		.await
		.expect("fetch request");
	assert_eq!(fetch.status(), 200);
	let first = kio::clock::timeout(TIMEOUT, fetch.chunk())
		.await
		.expect("first frame timeout")
		.expect("first frame")
		.expect("body ended early");
	assert_eq!(&first[..], b"hello");

	// A refusal on the fetch's re-check cuts the transfer; the publisher is untouched.
	script.on_revalidate_http(Answer::Status(403));
	clock.advance(CADENCE);
	let cut = kio::clock::timeout(TIMEOUT, async {
		loop {
			match fetch.chunk().await {
				Ok(Some(_)) => continue,
				other => break other,
			}
		}
	})
	.await
	.expect("the refused fetch kept streaming");
	assert!(cut.is_err(), "a refused fetch must not end cleanly: {cut:?}");

	script.until("the fetch session ended", http_ends(2)).await;
	let ended = ends(&script);
	assert_eq!(ended.len(), 2, "the fetch session ended");
	// Forbidden, not `done`: the lease was still held while the body streamed.
	assert_eq!(end_reason(&ended[1]), moq_auth::lease::Reason::Forbidden);
	assert_open_until_closed(&script, [pub_session], "refusing the fetch").await;

	drop(group);
	drop(track);
	drop(broadcast);
	relay.abort();
}

/// A session the client closes reports `end` with its duration and byte counters.
/// Over QUIC, the one transport whose connection reports its totals.
#[tokio::test]
async fn the_end_carries_duration_and_bytes() {
	// QUIC over real UDP, whose pacing and loss timers run on real time.
	kio::clock::host_time();
	let script = Script::new(grant(Duration::from_secs(3600)));
	let (addr, relay) = spawn_quic_relay(build_auth(script.spawn().await), None).await;
	let url: url::Url = format!("moql://127.0.0.1:{}/room?jwt=token", addr.port())
		.parse()
		.unwrap();
	// Each lease starts after `dialing` and is reported ended before `reported`.
	let dialing = kio::clock::now();
	let (pub_session, sub_session) = connect_and_round_trip(&url).await;
	drop(pub_session);
	drop(sub_session);

	let ends = script.ends_at_least(2, "an end per session").await;
	let reported = kio::clock::now();
	for end in &ends {
		let Event::End { duration, bytes, .. } = &end.event else {
			unreachable!()
		};
		assert!(
			!duration.is_zero() && *duration <= reported - dialing,
			"duration {duration:?}"
		);
		assert!(bytes.sent > 0 && bytes.received > 0, "bytes {bytes:?}");
	}

	relay.abort();
}

/// The drain distinguishes a deadline cut from a peer already closed and only
/// reporting its end, and holds both registrations until those reports finish.
#[tokio::test]
async fn the_drain_waits_for_a_closed_session_to_report_its_end() {
	let clock = crate::manual();
	let script = Script::new(grant(Duration::from_secs(3600)));
	let gate = script.hold_ends();
	let auth = build_auth(script.spawn().await);
	let drain_timeout = Duration::from_secs(4);
	let (trigger, mut observer) = moq_relay::shutdown::Observer::new(drain_timeout);
	let registry = moq_relay::session::Registry::new();
	let mut clients = Vec::new();
	let mut supervised = Vec::new();
	for _ in 0..2 {
		let request = auth.request(moq_auth::Transport::Quic, "/room");
		let lease = auth.admit(request.clone()).await.expect("admitted before draining");
		let registration = registry.register(request);
		let (client, server, _driving) = memory_sessions().await;
		clients.push(client);
		supervised.push(tokio::spawn(moq_relay::supervise(
			server,
			lease,
			observer.serve(),
			Some(registration),
		)));
	}
	let tally = observer.changed().await;
	assert_eq!((tally.open, tally.ending), (2, 0));
	for view in registry.list(&Default::default()) {
		assert_eq!(view.closed, None);
		assert!(serde_json::to_value(view).unwrap().get("closed").is_none());
	}

	trigger.start();
	let started = kio::clock::now();
	for client in &clients {
		kio::clock::timeout(TIMEOUT, kio::wait(|waiter| client.draining().poll(waiter)))
			.await
			.expect("GOAWAY timeout")
			.expect("a GOAWAY");
	}
	clock.advance(Duration::from_secs(1));
	let closed = kio::clock::wall();
	clients[0].abort(moq_net::Error::Stream(moq_net::StreamError::Cancel));
	script.ends_at_least(1, "first end").await;
	let tally = observer.changed().await;
	assert_eq!((tally.open, tally.ending), (1, 1));
	let views = registry.list(&Default::default());
	assert_eq!(views.iter().filter(|view| view.closed == Some(closed)).count(), 1);
	let view = views.iter().find(|view| view.closed.is_some()).unwrap();
	let json = serde_json::to_value(view).unwrap();
	assert!(json["closed"].is_number(), "{json}");
	assert_eq!(serde_json::from_value::<moq_relay::session::View>(json).unwrap(), *view);

	let drained = tokio::spawn({
		let observer = observer.clone();
		async move { observer.drained().await }
	});
	clock.advance(drain_timeout - Duration::from_secs(1));
	script.ends_at_least(2, "deadline end").await;
	let tally = observer.changed().await;
	assert_eq!((tally.open, tally.ending), (0, 2));
	assert!(
		!drained.is_finished(),
		"drain ended before the server answered the ends"
	);
	let views = registry.list(&Default::default());
	assert_eq!(views.iter().filter(|view| view.closed.is_some()).count(), 2);

	clock.advance(Duration::from_secs(2));
	gate.add_permits(2);
	let summary = kio::clock::timeout(TIMEOUT, drained)
		.await
		.expect("drain outlived the ends")
		.unwrap();
	for supervised in supervised {
		supervised.await.expect("supervisor task").expect("drained session");
	}
	assert_eq!(
		(summary.forced, summary.ending, summary.elapsed),
		(1, 1, Duration::from_secs(6))
	);
	assert_eq!(observer.tally(), Default::default());
	assert!(registry.list(&Default::default()).is_empty());
	clock.advance(Duration::from_secs(100));
	assert!(started.elapsed() > summary.elapsed);
	assert_eq!(observer.drained().await, summary, "a late observer changed the outcome");
	let ends = script.ends();
	assert_eq!(ends.len(), 2);
	assert!(
		ends.iter().all(|end| matches!(
			end.event,
			Event::End {
				reason: moq_auth::lease::Reason::Shutdown,
				..
			}
		)),
		"{ends:?}"
	);
}

/// A certificate is a fact: with no server grant for it, a verified peer is
/// refused; with a narrow one, it is scoped to that and nothing more. Over QUIC
/// with a client certificate, and over WebSocket where none can be presented.
#[tokio::test]
async fn a_certificate_admits_only_what_the_server_grants() {
	kio::clock::host_time(); // QUIC over real UDP.
	let _ = rind_rustls::default_provider().install_default();
	let dir = tempfile::tempdir().expect("tempdir");
	let (root, client_cert, client_key) = signed_client(dir.path());

	let policy = |rules: moq_auth::Permissions| {
		let mut policy = moq_auth::serve::Policy::default();
		policy.mtls = rules;
		policy
	};
	let serve = |policy: moq_auth::serve::Policy| async move {
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let url: url::Url = format!("http://{}/", listener.local_addr().unwrap()).parse().unwrap();
		let server = moq_auth::serve::Server::new(policy).unwrap();
		tokio::spawn(async move { axum::serve(listener, server.router()).await });
		url
	};

	let mtls_client = || {
		let mut config = moq_tokio::connect::Config::default();
		config.tls.insecure = Some(true);
		config.bind = Some("127.0.0.1:0".parse().expect("parse bind"));
		config.tls.cert = Some(client_cert.clone());
		config.tls.key = Some(client_key.clone());
		config
			.init(Default::default())
			.expect("client init")
			.with_reconnect(false)
	};
	// Inspect the connect request as received by an HTTP auth server.
	let script = Script::new(grant(Duration::from_secs(3600)));
	let (addr, relay) = spawn_quic_relay(build_auth(script.spawn().await), Some(root.clone())).await;
	let url: url::Url = format!("moql://127.0.0.1:{}/room", addr.port()).parse().unwrap();
	let session = mtls_client().connect(url).await.unwrap();
	{
		let seen = script.seen.lock().unwrap();
		let connect = seen.iter().find(|r| r.event == Event::Connect).unwrap();
		assert_eq!(connect.tls.as_ref().unwrap().serial.as_deref(), Some("abcd"));
	}
	drop(session);
	relay.abort();

	// No grant for certificates: refused, over QUIC with a certificate and over
	// WebSocket without one.
	let none = serve(policy(moq_auth::Permissions::default())).await;
	let (addr, relay) = spawn_quic_relay(build_auth(none.clone()), Some(root.clone())).await;
	let url: url::Url = format!("moql://127.0.0.1:{}/room", addr.port()).parse().unwrap();
	assert_refused_with(mtls_client(), &url).await;
	relay.abort();
	let (port, relay) = spawn_ws_relay(build_auth(none)).await;
	assert_refused(&format!("ws://127.0.0.1:{port}/room").parse().unwrap()).await;
	relay.abort();

	// A narrow grant: the certificate publishes under `mine` and nothing else.
	let narrow = serve(policy(moq_auth::Permissions::new(
		"mine".parse::<moq_auth::Prefix>().unwrap(),
		Prefixes::new(),
	)))
	.await;
	let cluster = crate::spawn_cluster(cluster::Options::default());
	let relayed = cluster.origin.consume();
	let (addr, relay) = spawn_quic_relay_with(build_auth(narrow), Some(root.clone()), cluster).await;
	let url: url::Url = format!("moql://127.0.0.1:{}/mine", addr.port()).parse().unwrap();
	let origin = moq_tokio::origin::spawn();
	let _broadcast = origin
		.route("cam", moq_net::origin::RouteOptions::default())
		.expect("create broadcast");
	let session = kio::clock::timeout(
		TIMEOUT,
		mtls_client()
			.with_publisher(origin.consume())
			.with_reconnect(false)
			.connect(url.clone()),
	)
	.await
	.expect("connect timeout")
	.expect("a scoped certificate is admitted");
	// The session can establish before the verdict; its announce reaching the relay
	// is what proves the verdict admitted it.
	kio::clock::timeout(TIMEOUT, relayed.follow("mine/cam", None).unwrap().available())
		.await
		.expect("the scoped publisher's announce never reached the relay")
		.expect("announced broadcast resolves");
	// A subscribe-only client has nothing granted, so it is refused at the handshake.
	assert_refused_with(mtls_client(), &url).await;
	// The rules are rooted at `/`, so a certificate dialed outside `mine` gets nothing.
	let room: url::Url = format!("moql://127.0.0.1:{}/room", addr.port()).parse().unwrap();
	assert_refused_with(mtls_client(), &room).await;
	drop(session);
	relay.abort();
}

/// A relay dialing in with a certificate, admitted by `moq auth serve --mtls-link peer`,
/// is a cluster peer: what it announces entered the cluster elsewhere.
#[tokio::test]
async fn an_mtls_peer_is_a_cluster_peer() {
	let source = mtls_route_source(true).await;
	assert!(source.is_some(), "an mTLS peer's route counted as entering here");
}

/// Without `--mtls-link peer`, a certificate identifies a client ingesting here.
#[tokio::test]
async fn an_mtls_client_ingests_here() {
	assert_eq!(mtls_route_source(false).await, None);
}

/// `--cluster-listen` admits a certificate peer and refuses a client without one at
/// the handshake, even where the auth server would admit it. The public listener
/// asks nobody for a certificate, so the same peer dialing it arrives anonymous.
#[tokio::test]
async fn the_cluster_listener_requires_a_certificate() {
	kio::clock::host_time(); // QUIC over real UDP.
	let _ = rind_rustls::default_provider().install_default();
	let dir = tempfile::tempdir().expect("tempdir");
	let (root, client_cert, client_key) = signed_client(dir.path());

	let mut policy = moq_auth::serve::Policy::default();
	policy.public = moq_auth::Permissions::new(all(), all());
	policy.mtls = moq_auth::Permissions::new(all(), all());
	policy.mtls_link = Some(moq_auth::Link::Peer);
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let auth_url: url::Url = format!("http://{}/", listener.local_addr().unwrap()).parse().unwrap();
	let server = moq_auth::serve::Server::new(policy).unwrap();
	tokio::spawn(async move { axum::serve(listener, server.router()).await });

	// The cluster listener serves its own identity, apart from the public one.
	let key = rind_rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).expect("keypair");
	let served = rcgen::CertificateParams::new(vec!["localhost".to_string()])
		.map(|mut params| {
			params.serial_number = Some(1u64.into());
			params
		})
		.expect("cert params")
		.self_signed(&key)
		.expect("self-signed cert");
	let cert = dir.path().join("cluster.pem");
	let cert_key = dir.path().join("cluster.key.pem");
	std::fs::write(&cert, served.pem()).expect("write cert");
	std::fs::write(
		&cert_key,
		pem::encode(&pem::Pem::new("PRIVATE KEY", key.serialized_der())),
	)
	.expect("write key");

	let mut config = Config::default();
	config.listen.bind = Some("127.0.0.1:0".parse().unwrap());
	config.listen.tls.generate = vec!["localhost".into()];
	config.cluster.listen.bind = Some("127.0.0.1:0".parse().unwrap());
	config.cluster.listen.cert = vec![cert];
	config.cluster.listen.key = vec![cert_key];
	config.cluster.listen.root = vec![root];
	config.auth.url = Some(auth_url);
	config.drain_timeout = Some(Duration::ZERO.into());
	let relay = Relay::load(config).await.expect("load relay").with_signals(false);
	let public = relay.quic_addr().expect("public listener");
	let peers = relay.cluster_addr().expect("cluster listener");
	assert_ne!(public, peers);
	let mut announced = relay.cluster().origin.consume().routes();
	let trigger = relay.shutdown_trigger().clone();
	let ready = relay.ready();
	let running = tokio::spawn(relay.run());
	ready.wait().await.expect("relay ready");

	let client = |cert: bool| {
		let mut config = moq_tokio::connect::Config::default();
		config.tls.insecure = Some(true);
		config.bind = Some("127.0.0.1:0".parse().expect("parse bind"));
		if cert {
			config.tls.cert = Some(client_cert.clone());
			config.tls.key = Some(client_key.clone());
		}
		config
			.init(Default::default())
			.expect("client init")
			.with_reconnect(false)
	};
	let url =
		|addr: std::net::SocketAddr| -> url::Url { format!("moql://127.0.0.1:{}/", addr.port()).parse().unwrap() };

	// No certificate: the cluster listener ends the handshake, so no session exists to refuse.
	let anonymous = kio::clock::timeout(
		TIMEOUT,
		client(false)
			.with_subscriber(moq_tokio::origin::spawn())
			.connect(url(peers)),
	)
	.await
	.expect("connect timeout");
	assert!(
		anonymous.is_err(),
		"the cluster listener admitted a client without a certificate"
	);

	// Each dial publishes one broadcast and reports where the relay saw it enter,
	// returning what keeps it announced.
	let mut publish = async |addr: std::net::SocketAddr, name: &str| {
		let origin = moq_tokio::origin::spawn();
		let broadcast = origin
			.route(name, moq_net::origin::RouteOptions::default())
			.expect("create");
		let session = kio::clock::timeout(
			TIMEOUT,
			client(true).with_publisher(origin.consume()).connect(url(addr)),
		)
		.await
		.expect("connect timeout")
		.expect("a certificate client was refused");
		let (update, _) = kio::clock::timeout(TIMEOUT, next_update(&mut announced))
			.await
			.expect("timed out waiting for the announce")
			.expect("origin closed");
		assert_eq!(update.prefix.as_str(), name);
		(update.route.peer_node(), (session, broadcast))
	};

	// The public listener never asks for the certificate, so the same client is
	// admitted there anonymous: ingesting here, not a peer.
	let (source, _public) = publish(public, "public").await;
	assert_eq!(source, None, "the public listener read a certificate");
	// The cluster listener verifies it: a peer, whose announce entered elsewhere.
	let (source, _peer) = publish(peers, "peer").await;
	assert!(source.is_some(), "the peer's route counted as entering here");

	trigger.start();
	running.await.expect("relay task").expect("relay run");
}

/// The peer the relay records a broadcast announced over a certificate session as
/// entering from, admitted by `moq auth serve` with the peer link role when requested,
/// or `None` when it entered here.
async fn mtls_route_source(mtls_peer: bool) -> Option<moq_net::NodeId> {
	kio::clock::host_time(); // QUIC over real UDP.
	let _ = rind_rustls::default_provider().install_default();
	let dir = tempfile::tempdir().expect("tempdir");
	let (root, client_cert, client_key) = signed_client(dir.path());

	let mut policy = moq_auth::serve::Policy::default();
	policy.mtls = moq_auth::Permissions::new(all(), all());
	policy.mtls_link = mtls_peer.then_some(moq_auth::Link::Peer);
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let auth_url: url::Url = format!("http://{}/", listener.local_addr().unwrap()).parse().unwrap();
	let server = moq_auth::serve::Server::new(policy).unwrap();
	tokio::spawn(async move { axum::serve(listener, server.router()).await });

	let cluster = crate::spawn_cluster(cluster::Options::default());
	let (addr, relay) = spawn_quic_relay_with(build_auth(auth_url), Some(root), cluster.clone()).await;

	let mut config = moq_tokio::connect::Config::default();
	config.tls.insecure = Some(true);
	config.bind = Some("127.0.0.1:0".parse().expect("parse bind"));
	config.tls.cert = Some(client_cert);
	config.tls.key = Some(client_key);
	let peer = moq_tokio::origin::spawn();
	let _forwarded = peer
		.route("forwarded", moq_net::origin::RouteOptions::default())
		.expect("create");
	let url: url::Url = format!("moql://127.0.0.1:{}/", addr.port()).parse().unwrap();
	let _session = kio::clock::timeout(
		TIMEOUT,
		config
			.init(Default::default())
			.expect("client init")
			.with_publisher(peer.consume())
			.with_reconnect(false)
			.connect(url),
	)
	.await
	.expect("connect timeout")
	.expect("the peer is admitted");

	let mut announced = cluster.origin.consume().routes();
	let (update, _) = kio::clock::timeout(TIMEOUT, next_update(&mut announced))
		.await
		.expect("timed out waiting for forwarded")
		.expect("origin closed");
	assert_eq!(update.prefix.as_str(), "forwarded");
	relay.abort();
	update.route.peer_node()
}

/// An in-process decider: grants every admission `grant`, keeping the producers
/// so a test can revoke a session and the requests so it can check what arrived.
struct Decider {
	producers: Arc<Mutex<Vec<moq_auth::lease::Producer>>>,
	seen: Arc<Mutex<Vec<Request>>>,
}

impl Decider {
	fn spawn(mut admissions: moq_relay::auth::Admissions, grant: Grant) -> Self {
		let producers = Arc::new(Mutex::new(Vec::new()));
		let seen = Arc::new(Mutex::new(Vec::new()));
		let decider = Self {
			producers: producers.clone(),
			seen: seen.clone(),
		};
		tokio::spawn(async move {
			while let Some(admission) = admissions.next().await {
				seen.lock().unwrap().push(admission.request.clone());
				let (producer, consumer) = moq_auth::lease::Producer::new(grant.clone());
				producers.lock().unwrap().push(producer);
				admission.grant(consumer);
			}
		});
		decider
	}
}

/// The embedder's grant admits a session, its request carries what the relay
/// knows, and revoking the producer closes the session; once the decider is
/// gone, nobody is admitted.
#[tokio::test]
async fn an_embedded_decider_admits_and_revokes() {
	let _clock = crate::manual();
	let (auth, admissions) = moq_relay::auth::Auth::embedded("test-relay");
	let decider = Decider::spawn(admissions, grant(Duration::from_secs(3600)));
	let (port, relay) = spawn_relay(auth.clone()).await;
	let (pub_session, sub_session) = connect_and_round_trip(&room_url("tcp", port)).await;

	let seen = decider.seen.lock().unwrap().clone();
	assert_eq!(seen.len(), 2, "one admission per session");
	assert_eq!(seen[0].node, "test-relay");
	assert_eq!(seen[0].transport, moq_auth::Transport::Tcp);
	assert_eq!(seen[0].path, "/room");
	assert_eq!(seen[0].query.as_deref(), Some("jwt=token"));

	// The publisher was admitted first; revoking its lease closes it alone.
	let publisher = decider.producers.lock().unwrap().remove(0);
	publisher.revoke(moq_auth::lease::Reason::Refused);
	assert_closed(pub_session, "publisher").await;
	// The subscriber's lease reports the client's own close, so the revocation had
	// not ended it.
	let subscriber = decider.producers.lock().unwrap().remove(0);
	sub_session.abort(moq_net::Error::Stream(moq_net::StreamError::Cancel));
	let (reason, _) = kio::clock::timeout(TIMEOUT, subscriber.closed())
		.await
		.expect("the subscriber's lease never ended");
	assert_eq!(reason, client_closed(), "revoking one lease ended the other session");

	// A refusal reaches the session's transport before it establishes.
	let (refusing, mut refusals) = moq_relay::auth::Auth::embedded("test-relay");
	tokio::spawn(async move {
		while let Some(admission) = refusals.next().await {
			admission.refuse(moq_relay::auth::Error::Refused(Default::default()));
		}
	});
	let (refused_port, refusing_relay) = spawn_relay(refusing).await;
	assert_refused(&room_url("tcp", refused_port)).await;

	// Nobody answering is an outage: no session gets through.
	let (orphaned, admissions) = moq_relay::auth::Auth::embedded("test-relay");
	drop(admissions);
	let (orphan_port, orphan_relay) = spawn_relay(orphaned).await;
	assert_refused(&room_url("tcp", orphan_port)).await;

	relay.abort();
	refusing_relay.abort();
	orphan_relay.abort();
}

/// A fixed lease has no driver, so the relay itself closes the session at the
/// grant's `expires`. The TCP and WebSocket paths hand their lease to the same
/// `supervise`, as `a_rechecked_grant_resizes_live_sessions` proves.
#[tokio::test(start_paused = true)]
async fn a_fixed_lease_still_expires() {
	let clock = crate::manual();
	closes_at_expires(&clock, moq_auth::lease::Consumer::fixed(expiring())).await;
}

/// A connected `(client, server)` session pair over the in-memory transport, so a
/// test on Tokio's paused clock never waits on a socket: the clock only advances
/// once every message in flight has landed. The handle can pause the server driver.
async fn memory_sessions() -> (moq_net::Session, moq_net::Session, kio::Producer<bool>) {
	let mut config = moq_net::transport::memory::Config::default();
	config.protocol = Some(crate::memory::newest().alpn().to_string());
	let (client, server) = moq_net::transport::memory::pair(config);

	let now = moq_net::clock::Instant::now();
	let client = async {
		let (session, driver) = moq_net::Client::new()
			.connect(now, client)
			.await
			.expect("client handshake");
		tokio::spawn(moq_net::clock::run(driver));
		session
	};
	let driving = kio::Producer::new(true);
	let gate = driving.consume();
	let server = async {
		let (session, driver) = moq_net::Server::new()
			.accept(now, server)
			.await
			.expect("server handshake");
		tokio::spawn(async move {
			let mut driver = std::pin::pin!(moq_net::clock::run(driver));
			kio::wait(|waiter| {
				std::task::ready!(gate.poll(waiter, |running| match **running {
					true => std::task::Poll::Ready(()),
					false => std::task::Poll::Pending,
				}))
				.unwrap_or(());
				waiter.poll_future(driver.as_mut())
			})
			.await
		});
		session
	};
	let (client, server) = tokio::join!(client, server);
	(client, server, driving)
}

/// An outage keeps the session until `expires`, then closes it as expired and
/// reports that as its end. A decider that never answers again is an outage as
/// far as the relay can tell, so the relay enforces `expires` itself; how an auth
/// server's outage keeps the grant is `moq_auth::Client`'s to test.
#[tokio::test(start_paused = true)]
async fn an_outage_keeps_the_session_until_expires() {
	let clock = crate::manual();
	let (producer, consumer) = moq_auth::lease::Producer::new(expiring());
	closes_at_expires(&clock, consumer).await;
	let (reason, _) = producer.closed().await;
	assert_eq!(reason, moq_auth::lease::Reason::Expired);
}

/// How long after the manual clock's start [`expiring`] grants run out.
const EXPIRES: Duration = Duration::from_secs(3);

/// Everything under the dialed path, until [`EXPIRES`] from now on the ambient clock.
fn expiring() -> Grant {
	let mut grant = Grant::new(all(), all());
	grant.expires = Some(kio::clock::wall() + EXPIRES);
	grant
}

/// Supervise an in-memory session admitted on `consumer`, whose grant nobody renews,
/// and assert it closes at exactly [`EXPIRES`] on `clock`.
async fn closes_at_expires(clock: &kio::clock::Installed, consumer: moq_auth::lease::Consumer) {
	let (auth, mut admissions) = moq_relay::auth::Auth::embedded("test-relay");
	let (lease, ()) = tokio::join!(auth.admit(auth.request(moq_auth::Transport::Tcp, "/room")), async {
		admissions.next().await.expect("an admission").grant(consumer);
	});
	let (client, server, driving) = memory_sessions().await;
	let observer = moq_relay::shutdown::Observer::disabled();
	let registry = moq_relay::session::Registry::new();
	let registration = registry.register(auth.request(moq_auth::Transport::Tcp, "/room"));
	let supervised = tokio::spawn(moq_relay::supervise(
		server,
		lease.expect("admitted"),
		observer.serve(),
		Some(registration),
	));

	clock.advance(EXPIRES - Duration::from_nanos(1));
	// Paused tokio fires this watchdog only once nothing else can run, and never
	// moves the manual clock.
	#[expect(
		clippy::disallowed_methods,
		reason = "the watchdog runs on paused tokio, beside the installed manual clock"
	)]
	let early = tokio::time::timeout(Duration::from_secs(1), client.closed()).await;
	assert!(early.is_err(), "closed before expires");
	*driving.write().unwrap_or_else(|_| panic!("driver gate closed")) = false;
	clock.advance(Duration::from_nanos(1));
	#[expect(
		clippy::disallowed_methods,
		reason = "the watchdog runs on paused tokio, beside the installed manual clock"
	)]
	let parked = tokio::time::timeout(Duration::from_secs(1), client.closed()).await;
	assert!(parked.is_err(), "the paused driver closed the transport");
	let tally = observer.tally();
	assert_eq!((tally.open, tally.ending), (1, 0));
	let views = registry.list(&Default::default());
	assert_eq!(views.len(), 1, "registration left before its transport closed");
	assert_eq!(views[0].closed, None);
	*driving.write().unwrap_or_else(|_| panic!("driver gate closed")) = true;
	#[expect(
		clippy::disallowed_methods,
		reason = "the watchdog runs on paused tokio, beside the installed manual clock"
	)]
	tokio::time::timeout(TIMEOUT, client.closed())
		.await
		.expect("closed at expires");
	supervised
		.await
		.expect("supervisor")
		.expect("a lease end is not a session error");
	assert_eq!(observer.tally(), Default::default());
	assert!(registry.list(&Default::default()).is_empty());
}

/// A relay whose config names no auth source is the embedder's to decide: `run`
/// refuses to start until the admissions are taken, and once they are, the
/// decider's grant admits sessions through the assembled relay.
#[tokio::test]
async fn a_relay_without_an_auth_source_is_decided_by_the_embedder() {
	let _clock = crate::manual();
	let _ = rind_rustls::default_provider().install_default();
	let config = || {
		let mut config = Config::default();
		config.listen.tcp.bind = Some("127.0.0.1:0".parse().expect("parse addr"));
		// The sessions are gone by the time the trigger fires; no need to wait out the default window.
		config.drain_timeout = Some((Duration::from_millis(100)).into());
		config
	};

	let untaken = Relay::load(config()).await.expect("load relay").with_signals(false);
	let err = untaken.run().await.expect_err("nobody can authenticate");
	assert!(err.to_string().contains("nobody can authenticate"), "{err}");

	let mut relay = Relay::load(config()).await.expect("load relay").with_signals(false);
	let port = relay.tcp_addr().expect("TCP listener bound").port();
	let admissions = relay.admissions().expect("an empty [auth] hands over the admissions");
	assert!(relay.admissions().is_none(), "taken once");
	let decider = Decider::spawn(admissions, grant(Duration::from_secs(3600)));
	let trigger = relay.shutdown_trigger().clone();
	let running = tokio::spawn(relay.run());

	let (pub_session, sub_session) = connect_and_round_trip(&room_url("tcp", port)).await;
	assert_eq!(decider.seen.lock().unwrap().len(), 2, "one admission per session");
	drop(pub_session);
	drop(sub_session);

	trigger.start();
	kio::clock::timeout(TIMEOUT, running)
		.await
		.expect("run returned after the trigger")
		.expect("relay task panicked")
		.expect("relay exited with an error");
}

/// A relay deciding admissions in process, listening on TCP with `timeout` as its
/// handshake deadline (`None` for none), and a client connecting to it.
async fn connect_through_embedded_admission(
	timeout: Option<Duration>,
) -> (
	Relay,
	auth::Admissions,
	tokio::task::JoinHandle<moq_tokio::Result<moq_tokio::Connection>>,
) {
	let _ = rind_rustls::default_provider().install_default();
	let mut config = Config::default();
	config.listen.tcp.bind = Some("127.0.0.1:0".parse().expect("parse addr"));
	config.listen.timeout = Some((timeout).into());
	config.drain_timeout = Some((Duration::from_millis(100)).into());
	let mut relay = Relay::load(config).await.expect("load relay").with_signals(false);
	let port = relay.tcp_addr().expect("TCP listener bound").port();
	let admissions = relay.admissions().expect("an empty [auth] hands over the admissions");
	let url = room_url("tcp", port);
	let connecting = tokio::spawn(async move { client().with_reconnect(false).connect(url).await });
	(relay, admissions, connecting)
}

/// `listen.timeout` bounds admission as part of the handshake: a decision that never
/// comes closes the connection at the deadline, not after a fixed cap of its own.
#[tokio::test]
async fn an_unanswered_admission_closes_at_the_handshake_deadline() {
	let clock = crate::manual();
	let deadline = Duration::from_secs(1);
	let (relay, mut admissions, connecting) = connect_through_embedded_admission(Some(deadline)).await;
	let trigger = relay.shutdown_trigger().clone();
	let running = tokio::spawn(relay.run());
	let admission = admissions.next().await.expect("the admission is asked");

	// Only timers decide what follows: the deadline passes with nobody answering, then
	// the clock stands still, so the close owes nothing to any other bound.
	clock.advance(deadline);
	let connecting = kio::clock::timeout(TIMEOUT, connecting)
		.await
		.expect("the client never settled")
		.expect("client task");
	if let Ok(connection) = connecting {
		kio::clock::timeout(TIMEOUT, connection.closed())
			.await
			.expect("the connection outlived the handshake deadline")
			.expect_err("closed as refused, not cleanly");
	}
	// A decision now has nobody to tell.
	drop(admission);

	trigger.start();
	kio::clock::timeout(TIMEOUT, running)
		.await
		.expect("run returned after the trigger")
		.expect("relay task panicked")
		.expect("relay exited with an error");
}

/// Admission has no bound but the handshake deadline: a decision after more than
/// ten seconds still admits the session, under a deadline or with `"0"`, which
/// sets none. The wait stays under the transport's keep-alive, which a longer jump
/// of the clock would trip on its own.
#[tokio::test]
async fn a_late_decision_within_the_deadline_admits() {
	let clock = crate::manual();
	let wait = Duration::from_secs(11);
	for timeout in [Some(Duration::from_secs(30)), None] {
		let (relay, mut admissions, connecting) = connect_through_embedded_admission(timeout).await;
		let trigger = relay.shutdown_trigger().clone();
		let running = tokio::spawn(relay.run());
		let admission = admissions.next().await.expect("the admission is asked");

		clock.advance(wait);
		let (lease, consumer) = moq_auth::lease::Producer::new(grant(Duration::from_secs(3600)));
		admission.grant(consumer);
		let connection = kio::clock::timeout(TIMEOUT, connecting)
			.await
			.expect("the late decision never reached the client")
			.expect("client task")
			.unwrap_or_else(|err| panic!("{timeout:?}: refused after {wait:?}: {err}"));
		// Admitted, so the lease lives until the client's own close ends it.
		connection.abort(moq_net::Error::Stream(moq_net::StreamError::Cancel));
		let (reason, _) = kio::clock::timeout(TIMEOUT, lease.closed())
			.await
			.expect("the lease never ended");
		assert_eq!(
			reason,
			client_closed(),
			"{timeout:?}: ended after the decision {wait:?} in"
		);

		trigger.start();
		kio::clock::timeout(TIMEOUT, running)
			.await
			.expect("run returned after the trigger")
			.expect("relay task panicked")
			.expect("relay exited with an error");
	}
}

/// The auth server sees the accepted transport, independent of negotiated MoQ ALPN.
/// An IP-literal dial sends no SNI, so neither reports a `server_name`: the
/// WebTransport CONNECT host selected no certificate and never stands in for one.
#[tokio::test]
async fn quic_and_webtransport_report_distinct_auth_transports() {
	// QUIC over real UDP, whose pacing and loss timers run on real time.
	kio::clock::host_time();
	let script = Script::new(grant(Duration::from_secs(3600)));
	let (addr, relay) = spawn_quic_relay(build_auth(script.spawn().await), None).await;
	for (scheme, expected) in [("moql", "quic"), ("https", "webtransport")] {
		let path = format!("/transport/{scheme}");
		let url: url::Url = format!("{scheme}://127.0.0.1:{}{path}", addr.port()).parse().unwrap();
		let connections = connect_and_round_trip(&url).await;
		let seen = script.seen.lock().unwrap();
		let request = seen
			.iter()
			.find(|r| r.event == Event::Connect && r.path == path)
			.unwrap_or_else(|| panic!("auth connect for {path}: {seen:?}"));
		assert_eq!(request.transport.as_str(), expected, "{scheme}");
		assert!(request.alpn.as_ref().is_some_and(|alpn| alpn.starts_with("moq-lite-")));
		assert_eq!(request.server_name, None, "{scheme}");
		drop(connections);
	}
	relay.abort();
	let _ = relay.await;
}

/// Only the attachment covers b. Losing that coverage must reach the grant watch,
/// the route and the running subscription, while a keeps flowing.
#[tokio::test]
async fn in_band_tokens_widen_and_withdraw_live_prefixes() {
	#[derive(Clone, Copy, Debug)]
	enum Loss {
		Withdraw,
		Narrow,
		Revoke,
		Expire,
	}
	let clock = crate::manual();
	let losses = [Loss::Withdraw, Loss::Narrow, Loss::Revoke, Loss::Expire];
	for (scheme, loss) in ["tcp", "ws"].into_iter().flat_map(|s| losses.map(|loss| (s, loss))) {
		let mut initial = Grant::new(all(), "a".parse::<moq_auth::Prefix>().unwrap());
		initial.expires = Some(kio::clock::wall() + Duration::from_secs(3600));
		let script = Script::new(initial);
		let auth = build_auth(script.spawn().await);
		let (port, relay) = if scheme == "tcp" {
			spawn_relay(auth).await
		} else {
			spawn_ws_relay(auth).await
		};
		let client = || {
			let mut config = moq_tokio::connect::Config::default();
			config.version = vec!["moq-lite-07".parse().unwrap()];
			config.websocket.delay = Some((Duration::ZERO).into());
			config.init(Default::default()).unwrap().with_reconnect(false)
		};
		let origin = moq_tokio::origin::spawn();
		let a = origin.route("a/cam", moq_net::origin::RouteOptions::hidden()).unwrap();
		let a_track = a.broadcast().create_track("video", timed()).unwrap();
		a.announce().unwrap();
		let b = origin.route("b/cam", moq_net::origin::RouteOptions::hidden()).unwrap();
		let b_track = b.broadcast().create_track("video", timed()).unwrap();
		b.announce().unwrap();
		let publisher = kio::clock::timeout(
			TIMEOUT,
			client()
				.with_publisher(origin.consume())
				.connect(room_url(scheme, port)),
		)
		.await
		.unwrap()
		.unwrap();
		let received = moq_tokio::origin::spawn();
		let read = received.consume();
		let subscriber = kio::clock::timeout(
			TIMEOUT,
			client().with_subscriber(received).connect(room_url(scheme, port)),
		)
		.await
		.unwrap()
		.unwrap();
		let a_read = kio::clock::timeout(TIMEOUT, read.follow("a/cam", None).unwrap().available())
			.await
			.unwrap()
			.unwrap()
			.unwrap();
		let mut a_sub = a_read.track("video").unwrap().subscribe(None).await.unwrap();
		let mut replacement = Grant::new(all(), "b".parse::<moq_auth::Prefix>().unwrap());
		replacement.expires = Some(kio::clock::wall() + Duration::from_secs(3600));
		// Only the attachment revalidates, so the decision cannot affect the
		// initial grants on either session.
		match loss {
			Loss::Withdraw => {}
			Loss::Narrow | Loss::Revoke => replacement.revalidate = Some(CADENCE),
			Loss::Expire => replacement.expires = Some(kio::clock::wall() + CADENCE),
		}
		script.on_connect(Answer::Grant(replacement));
		let token = subscriber.auth().add("replacement").unwrap();
		kio::clock::timeout(TIMEOUT, token.answered()).await.unwrap().unwrap();
		// The credential rides `token`; the query is exactly what the client dialed.
		let attach = script
			.seen
			.lock()
			.unwrap()
			.iter()
			.find(|request| matches!(request.event, Event::Attach { .. }))
			.cloned()
			.expect("the token was never attached");
		assert_eq!(attach.query.as_deref(), Some("jwt=token"), "{scheme}");
		assert_eq!(
			attach.token,
			Some(moq_auth::Token::new(
				moq_auth::Token::OUT_OF_BAND,
				b"replacement".to_vec()
			)),
			"{scheme}"
		);
		let mut routes = read.routes();
		let b_read = kio::clock::timeout(TIMEOUT, read.follow("b/cam", None).unwrap().available())
			.await
			.expect("new prefix not announced")
			.unwrap()
			.unwrap();
		let mut b_sub = b_read.track("video").unwrap().subscribe(None).await.unwrap();
		let group = b_track
			.append_group(Frame::new(
				moq_net::Timestamp::from_millis(b_track.largest().map_or(0, |largest| largest.group + 1)).unwrap(),
				b"new prefix".as_ref(),
			))
			.unwrap();
		group.finish().unwrap();
		assert!(
			kio::clock::timeout(TIMEOUT, b_sub.recv_group())
				.await
				.unwrap()
				.unwrap()
				.is_some()
		);
		wait_for_route(&mut routes, "b/cam", true).await;
		let mut union = subscriber.auth().grant();
		assert!(union.peek().unwrap().subscribe.matches("b/cam"));
		match loss {
			Loss::Withdraw => drop(token),
			Loss::Narrow => {
				let mut narrow = grant(Duration::from_secs(3600));
				narrow.subscribe.path = "b/other".parse::<moq_auth::Prefix>().unwrap().into();
				let mut watch = token.grant();
				script.on_revalidate(Answer::Grant(narrow));
				clock.advance(CADENCE);
				let fresh = watch.changed().await.unwrap().unwrap();
				assert!(fresh.subscribe.matches("b/other"));
				assert!(!fresh.subscribe.matches("b/cam"));
			}
			Loss::Revoke => {
				script.on_revalidate(Answer::Refuse(moq_auth::refusal::Reason::Refused));
				clock.advance(CADENCE);
				assert!(matches!(
					token.closed().await,
					moq_net::Error::Session(moq_net::SessionError::Unauthorized)
				));
			}
			Loss::Expire => {
				clock.advance(CADENCE);
				assert!(matches!(
					token.closed().await,
					moq_net::Error::Session(moq_net::SessionError::Expired)
				));
			}
		}
		let remaining = union.changed().await.unwrap().unwrap();
		assert!(remaining.subscribe.matches("a/cam"));
		assert!(!remaining.subscribe.matches("b/cam"), "{scheme} {loss:?}");
		let ended = kio::clock::timeout(TIMEOUT, b_sub.recv_group())
			.await
			.expect("withdrawn prefix stayed authorized");
		assert!(
			matches!(ended, Err(moq_net::Error::Stream(moq_net::StreamError::Unauthorized))),
			"{scheme} {loss:?}: {:?}",
			ended.as_ref().err()
		);
		wait_for_route(&mut routes, "b/cam", false).await;
		let group = a_track
			.append_group(Frame::new(
				moq_net::Timestamp::from_millis(a_track.largest().map_or(0, |largest| largest.group + 1)).unwrap(),
				b"original prefix".as_ref(),
			))
			.unwrap();
		group.finish().unwrap();
		assert!(
			kio::clock::timeout(TIMEOUT, a_sub.recv_group())
				.await
				.unwrap()
				.unwrap()
				.is_some()
		);
		subscriber.abort(moq_net::Error::Stream(moq_net::StreamError::Cancel));
		publisher.abort(moq_net::Error::Stream(moq_net::StreamError::Cancel));
		relay.abort();
		let _ = relay.await;
	}
}

/// Request tokens share one auth-server lease until their last announce ends.
#[tokio::test]
async fn request_token_lease_ends_before_the_connection_and_reopens_later() {
	let script = Script::new(Grant::new(all(), all()));
	let mut server = moq_tokio::listen::Config::default();
	server.decline_solicit = true;
	let cluster = crate::spawn_cluster(cluster::Options::default());
	let (port, relay) = spawn_relay_config(build_auth(script.spawn().await), cluster, server).await;
	let mut config = moq_tokio::connect::Config::default();
	config.version = vec!["moq-transport-22".parse().unwrap()];
	config.decline_solicit = true;
	let client = config.init(Default::default()).unwrap().with_reconnect(false);
	let origin = moq_tokio::origin::spawn();
	let publisher = client
		.clone()
		.with_publisher(origin.consume())
		.connect(room_url("tcp", port))
		.await
		.unwrap();
	let received = moq_tokio::origin::spawn();
	let read = received.consume();
	let subscriber = client
		.with_subscriber(received)
		.connect(room_url("tcp", port))
		.await
		.unwrap();
	let token = publisher.auth().add("shared").unwrap();
	token.answered().await.unwrap();
	let first = origin
		.route(
			"first",
			moq_net::origin::RouteOptions::default().with_auth(token.clone()),
		)
		.unwrap();
	let second = origin
		.route(
			"second",
			moq_net::origin::RouteOptions::default().with_auth(token.clone()),
		)
		.unwrap();
	for path in ["first", "second"] {
		kio::clock::timeout(TIMEOUT, read.follow(path, None).unwrap().available())
			.await
			.unwrap()
			.unwrap();
	}
	// The route token's, not the session credential each moq-transport request carries.
	let shared = Some(moq_auth::Token::new(moq_auth::Token::OUT_OF_BAND, b"shared".to_vec()));
	let attaches = || {
		script
			.seen
			.lock()
			.unwrap()
			.iter()
			.filter(|request| matches!(request.event, Event::Attach { .. }) && request.token == shared)
			.cloned()
			.collect::<Vec<_>>()
	};
	let attached = attaches();
	assert_eq!(attached.len(), 1);
	let mut announced = read.routes();
	drop(first);
	kio::clock::timeout(TIMEOUT, async {
		while let Some((route, live)) = next_update(&mut announced).await {
			if route.prefix.as_str() == "first" && !live {
				break;
			}
		}
	})
	.await
	.unwrap();
	assert!(script.ends().iter().all(|request| request.event.auth().is_none()));
	drop(second);
	script.ends_at_least(1, "the attach's end").await;
	let ended = script.ends();
	assert_eq!(ended.len(), 1);
	assert_eq!(ended[0].id, attached[0].id);
	assert_eq!(ended[0].event.auth(), attached[0].event.auth());
	assert!(ended[0].event.auth().is_some());
	let _later = origin
		.route("later", moq_net::origin::RouteOptions::default().with_auth(token))
		.unwrap();
	kio::clock::timeout(TIMEOUT, read.follow("later", None).unwrap().available())
		.await
		.unwrap()
		.unwrap();
	let reopened = attaches();
	assert_eq!(reopened.len(), 2);
	assert_ne!(reopened[0].event.auth(), reopened[1].event.auth());
	publisher.abort(moq_net::Error::Stream(moq_net::StreamError::Cancel));
	subscriber.abort(moq_net::Error::Stream(moq_net::StreamError::Cancel));
	relay.abort();
	let _ = relay.await;
}

/// Both admission paths apply the selected cap before starting the session driver.
#[tokio::test]
async fn relay_request_limits_distinguish_clients_and_peers() {
	for scheme in ["tcp", "ws"] {
		for peer in [false, true] {
			let mut grant = Grant::new(all(), all());
			grant.link = peer.then_some(moq_auth::Link::Peer);
			let script = Script::new(grant);
			let auth = build_auth(script.spawn().await);
			let mut options = cluster::Options::default();
			options.client.announces = 1;
			options.peer.announces = 2;
			let cluster = crate::spawn_cluster(options);
			let consumer = cluster.origin.consume();
			let mut observed = consumer.routes();
			let (port, relay) = match scheme {
				"tcp" => spawn_relay_with(auth, cluster).await,
				_ => spawn_ws_relay_with(auth, cluster).await,
			};
			let origin = moq_tokio::origin::spawn();
			let session = client()
				.with_publisher(origin.consume())
				.with_reconnect(false)
				.connect(room_url(scheme, port))
				.await
				.unwrap();
			let _first = origin.route("one", moq_net::origin::RouteOptions::default()).unwrap();
			kio::clock::timeout(TIMEOUT, next_update(&mut observed))
				.await
				.unwrap()
				.unwrap();
			let _second = origin.route("two", moq_net::origin::RouteOptions::default()).unwrap();
			if peer {
				let (route, active) = kio::clock::timeout(TIMEOUT, next_update(&mut observed))
					.await
					.unwrap()
					.unwrap();
				assert!(active, "the peer must retain its second announcement: {route:?}");
			} else {
				let error = kio::clock::timeout(TIMEOUT, session.closed())
					.await
					.expect("the second client announcement exceeds the cap");
				assert!(
					matches!(
						error,
						Err(moq_tokio::Error::MoqNet(moq_net::Error::Session(
							moq_net::SessionError::TooManyRequests
						)))
					),
					"{error:?}"
				);
			}
			drop(session);
			relay.abort();
			let _ = relay.await;
		}
	}
}

/// Browser-visible policy refusals happen after the WebSocket upgrade, in MoQ's close registry.
#[tokio::test]
async fn websocket_refusal_is_in_band() {
	let _clock = crate::manual();
	use moq_auth::refusal::Reason;
	use moq_net::transport::{
		Error as _,
		poll::{SendStream as _, Session as _},
	};
	for (answer, code) in [
		(Answer::Status(401), moq_net::SessionError::Unauthorized),
		(Answer::Status(403), moq_net::SessionError::Unauthorized),
		(Answer::Status(502), moq_net::SessionError::App(502)),
		(Answer::Refuse(Reason::Forbidden), moq_net::SessionError::Unauthorized),
		(Answer::Refuse(Reason::Expired), moq_net::SessionError::Expired),
		(
			Answer::Refuse(Reason::Malformed),
			moq_net::SessionError::MalformedAuthToken,
		),
		(Answer::Refuse(Reason::Limit), moq_net::SessionError::TooManyRequests),
	] {
		let script = Script::new(grant(Duration::from_secs(3600)));
		script.on_connect(answer);
		let (port, relay) = spawn_ws_relay(build_auth(script.spawn().await)).await;
		let (session, driver) = qmux::ws::Client::new()
			.with_protocol("moq-lite-06", &[qmux::Version::QMux01])
			.connect(&format!("ws://127.0.0.1:{port}/room"))
			.await
			.expect("policy refusal must not reject the browser-opaque HTTP upgrade");
		tokio::spawn(driver);
		let mut send = session.open_uni(Default::default()).await.expect("open SETUP");
		write_all(&mut send, &[1, 1, 0]).await;
		send.finish().expect("finish SETUP");
		let closed = kio::clock::timeout(TIMEOUT, session.closed())
			.await
			.expect("refused session stayed open");
		assert_eq!(closed.session_error().map(|(code, _)| code), Some(code.to_code()));
		relay.abort();
	}
}

/// The role seen at SETUP reaches the shared admission gate on the WebSocket path.
#[tokio::test]
async fn websocket_publisher_role_is_refused_by_a_subscribe_only_grant() {
	let script = Script::new(Grant::new(Prefixes::new(), all()));
	let (port, relay) = spawn_ws_relay(build_auth(script.spawn().await)).await;
	let url = room_url("ws", port);
	let origin = moq_tokio::origin::spawn();
	let result = kio::clock::timeout(
		TIMEOUT,
		client()
			.with_publisher(origin.consume())
			.with_reconnect(false)
			.connect(url),
	)
	.await
	.expect("publisher handshake timed out");

	let error = match result {
		Ok(session) => kio::clock::timeout(TIMEOUT, session.closed())
			.await
			.expect("mismatched publisher stayed open")
			.unwrap_err(),
		Err(error) => error,
	};
	assert_eq!(error.connect_error(), Some(moq_tokio::ConnectError::Unauthorized));
	let seen = script.seen.lock().unwrap().clone();
	let connect = seen
		.iter()
		.find(|request| request.event == Event::Connect)
		.expect("auth saw no connection");
	assert_eq!(connect.role, Some(moq_auth::Role::Publisher));
	relay.abort();
}

/// An in-band unauthorized refusal of the first session ends the native reconnect loop,
/// as a refused dial does: it never went live, so a redial would present the same credential.
#[tokio::test]
async fn websocket_unauthorized_ends_a_first_session() {
	let _clock = crate::manual();
	let script = Script::new(grant(Duration::from_secs(3600)));
	script.on_connect(Answer::Status(401));
	let (port, relay) = spawn_ws_relay(build_auth(script.spawn().await)).await;
	let connection = client().with_reconnect(true).connect(room_url("ws", port));
	kio::clock::timeout(TIMEOUT, connection)
		.await
		.expect("the refusal kept the loop redialing")
		.expect_err("the refusal ended the loop cleanly");
	let connects = script
		.seen
		.lock()
		.unwrap()
		.iter()
		.filter(|request| request.event == Event::Connect)
		.count();
	assert_eq!(connects, 1, "redialed after the refusal");
	relay.abort();
}

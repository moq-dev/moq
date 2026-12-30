//! Push a re-check to live sessions through the internal listener.
//!
//! Stands up the same accept loop as [`auth_lifetime`], plus the ops routes, and
//! a scripted auth server whose reply the test flips. A POST is a re-check, not
//! an authority: the server's next word is what kicks, reties, or keeps the
//! session.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use moq_auth::{Event, Grant, Prefixes, Request};
use moq_relay::session::{Filter, List, Nudged};
use moq_relay::{Connection, auth, cluster, internal, web};

/// Bounds a wait on the host clock. Under `crate::manual()` it never fires, and nextest's
/// `terminate-after` bounds the test instead.
const TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone)]
enum Answer {
	Grant(Box<Grant>),
	Status(u16),
	/// A 401 that rejects the relay's own secret, as `moq auth serve` answers a wrong one.
	WrongSecret,
}

#[derive(Clone)]
struct Script {
	connect: Arc<Mutex<Answer>>,
	revalidate: Arc<Mutex<Answer>>,
	/// The answer to an attached credential's re-check, when it differs from the connection's.
	attached: Arc<Mutex<Option<Answer>>>,
	/// Holds each `connect` answer, already decided, until it is `true`.
	release: Arc<tokio::sync::watch::Sender<bool>>,
	seen: Arc<Mutex<Vec<Request>>>,
	/// Bumped as each request arrives, so a test awaits one instead of sleeping.
	arrived: Arc<tokio::sync::watch::Sender<()>>,
}

impl Script {
	fn new(grant: Grant) -> Self {
		Self {
			connect: Arc::new(Mutex::new(Answer::Grant(Box::new(grant.clone())))),
			revalidate: Arc::new(Mutex::new(Answer::Grant(Box::new(grant)))),
			attached: Arc::new(Mutex::new(None)),
			release: Arc::new(tokio::sync::watch::Sender::new(true)),
			seen: Arc::new(Mutex::new(Vec::new())),
			arrived: Arc::new(tokio::sync::watch::Sender::new(())),
		}
	}

	fn on_revalidate(&self, answer: Answer) {
		*self.revalidate.lock().unwrap() = answer;
	}

	fn events(&self) -> Vec<Event> {
		self.seen.lock().unwrap().iter().map(|r| r.event.clone()).collect()
	}

	fn revalidate_ids(&self) -> Vec<String> {
		self.seen
			.lock()
			.unwrap()
			.iter()
			.filter(|r| matches!(r.event, Event::Revalidate { .. }))
			.map(|r| r.id.clone())
			.collect()
	}

	fn ends(&self) -> Vec<Request> {
		self.seen
			.lock()
			.unwrap()
			.iter()
			.filter(|r| matches!(r.event, Event::End { .. }))
			.cloned()
			.collect()
	}

	/// Wait until the requests seen so far satisfy `done`.
	async fn until(&self, what: &str, done: impl Fn(&Self) -> bool) {
		let mut arrived = self.arrived.subscribe();
		kio::clock::timeout(TIMEOUT, async {
			while !done(self) {
				arrived.changed().await.expect("the script outlives its waiters");
			}
		})
		.await
		.unwrap_or_else(|_| panic!("{what}: got {:?}", self.events()));
	}

	/// The `end` of session `id`, once it arrives.
	async fn end_of(&self, id: &str) -> moq_auth::lease::Reason {
		self.until(&format!("{id} ended"), |script| {
			script.ends().iter().any(|r| r.id == id)
		})
		.await;
		let end = self.ends().into_iter().find(|r| r.id == id).unwrap();
		match end.event {
			Event::End { reason, .. } => reason,
			_ => unreachable!(),
		}
	}

	async fn handle(State(script): State<Script>, Json(request): Json<Request>) -> Response {
		script.seen.lock().unwrap().push(request.clone());
		script.arrived.send_replace(());
		let answer = match request.event {
			Event::Connect | Event::Attach { .. } => script.connect.lock().unwrap().clone(),
			Event::Revalidate { auth: Some(_) } if let Some(answer) = script.attached.lock().unwrap().clone() => answer,
			Event::Revalidate { .. } => script.revalidate.lock().unwrap().clone(),
			Event::End { .. } => return StatusCode::NO_CONTENT.into_response(),
			_ => return StatusCode::BAD_REQUEST.into_response(),
		};
		if matches!(request.event, Event::Connect) {
			let mut release = script.release.subscribe();
			release
				.wait_for(|release| *release)
				.await
				.expect("the script outlives its answers");
		}
		match answer {
			Answer::Grant(grant) => Json(*grant).into_response(),
			Answer::Status(code) => StatusCode::from_u16(code).unwrap().into_response(),
			Answer::WrongSecret => (
				StatusCode::UNAUTHORIZED,
				[(axum::http::header::WWW_AUTHENTICATE, "Basic")],
			)
				.into_response(),
		}
	}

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

/// A grant that lasts an hour and would not re-check on its own during a test.
fn grant() -> Grant {
	let mut grant = Grant::new(all(), all());
	grant.expires = Some(kio::clock::wall() + Duration::from_secs(3600));
	grant.revalidate = Some(Duration::from_secs(3600));
	grant
}

fn build_auth(url: url::Url) -> moq_relay::auth::Auth {
	let mut config = auth::Config::default();
	config.url = Some(url);
	config
		.init("test-relay", &moq_tokio::tls::Connect::default(), false)
		.expect("auth init")
}

struct Fixture {
	url: url::Url,
	internal: url::Url,
	sessions: moq_relay::session::Registry,
	stats: moq_net::stats::Registry,
	_relay: tokio::task::JoinHandle<()>,
}

impl Fixture {
	async fn tcp(auth: moq_relay::auth::Auth) -> Self {
		Self::spawn(auth, false).await
	}

	async fn ws(auth: moq_relay::auth::Auth) -> Self {
		Self::spawn(auth, true).await
	}

	async fn spawn(auth: moq_relay::auth::Auth, websocket: bool) -> Self {
		let _ = rind_rustls::default_provider().install_default();
		let sessions = moq_relay::session::Registry::new();
		let mut internal_config = internal::Config::default();
		internal_config.listen = Some("127.0.0.1:0".parse().unwrap());
		let internal = internal::Internal::new(internal_config, moq_net::stats::Registry::disabled())
			.with_sessions(sessions.clone())
			.bind()
			.expect("bind internal listener");
		let internal_addr = internal.addr().expect("internal listener is configured");
		tokio::spawn(async move {
			let _ = internal.run().await;
		});

		let mut cluster = crate::spawn_cluster(cluster::Options::default());
		cluster.stats = moq_net::stats::Registry::new(moq_net::stats::Config::new());
		let stats = cluster.stats.clone();
		let (url, handle) = if websocket {
			let mut web_config = web::Config::default();
			web_config.ws = Some(true);
			web_config.http.listen = Some("127.0.0.1:0".parse().expect("parse listen"));
			let web = web::Builder::new(auth, cluster, crate::certificates(), web_config)
				.with_sessions(sessions.clone())
				.build()
				.bind()
				.expect("bind web listener");
			let port = web.addrs().http.expect("HTTP listener is configured").port();
			let handle = tokio::spawn(async move {
				let _ = web.run().await;
			});
			(format!("ws://127.0.0.1:{port}").parse().unwrap(), handle)
		} else {
			let mut config = moq_tokio::listen::Config::default();
			config.tcp.bind = Some("127.0.0.1:0".parse().expect("parse addr"));
			let server = config.init(Default::default()).expect("server init");
			let mut server = server.listen().await.expect("listen");
			let port = server.tcp_local_addr().expect("TCP listener is configured").port();
			let sessions = sessions.clone();
			let handle = tokio::spawn(async move {
				let mut id = 0;
				while let Ok(request) = server.accept().await {
					let conn = Connection::new(request, cluster.clone(), auth.clone())
						.with_id(id)
						.with_sessions(sessions.clone());
					id += 1;
					tokio::spawn(async move {
						conn.run().await;
					});
				}
			});
			(format!("tcp://127.0.0.1:{port}").parse().unwrap(), handle)
		};

		Self {
			url,
			internal: format!("http://{internal_addr}").parse().unwrap(),
			sessions,
			stats,
			_relay: handle,
		}
	}

	fn path(&self, path: &str) -> url::Url {
		let mut url = self.url.clone();
		url.set_path(path);
		url
	}

	async fn list(&self, query: &str) -> (reqwest::StatusCode, List) {
		let url = format!("{}{query}", self.sessions_url());
		let response = reqwest::Client::new().get(&url).send().await.expect("GET /sessions");
		let status = response.status();
		let list = if status.is_success() {
			response.json().await.expect("list body")
		} else {
			let _ = response.text().await;
			List::default()
		};
		(status, list)
	}

	fn sessions_url(&self) -> String {
		format!("{}/sessions", self.internal.as_str().trim_end_matches('/'))
	}

	async fn list_err(&self, query: &str) -> (reqwest::StatusCode, String) {
		let url = format!("{}{query}", self.sessions_url());
		let response = reqwest::Client::new().get(&url).send().await.expect("GET /sessions");
		(response.status(), response.text().await.expect("error body"))
	}

	async fn revalidate(&self, query: &str) -> (reqwest::StatusCode, Nudged) {
		let url = format!("{}/revalidate{query}", self.sessions_url());
		let response = reqwest::Client::new()
			.post(&url)
			.send()
			.await
			.expect("POST /sessions/revalidate");
		let status = response.status();
		let body = response.json().await.expect("nudge body");
		(status, body)
	}
}

fn client_at(bind: &str) -> moq_tokio::Client {
	let mut config = moq_tokio::connect::Config::default();
	config.tls.insecure = Some(true);
	config.websocket.delay = Some((Duration::ZERO).into());
	config.bind = Some(bind.parse().expect("parse bind"));
	config
		.init(Default::default())
		.expect("client init")
		.with_reconnect(false)
}

async fn connect(url: url::Url, bind: &str) -> moq_tokio::Connection {
	kio::clock::timeout(
		TIMEOUT,
		client_at(bind)
			.with_subscriber(moq_tokio::origin::spawn())
			.with_reconnect(false)
			.connect(url),
	)
	.await
	.expect("connect timeout")
	.expect("connect failed")
}

/// Every session on the node, once all `n` are. A session registers when admitted,
/// which its client's handshake need not wait for, and the registry signals nothing,
/// so yield until it holds them; no timer runs.
async fn listed(fixture: &Fixture, n: usize) -> List {
	while fixture.sessions.list(&Filter::default()).len() < n {
		tokio::task::yield_now().await;
	}
	let (status, list) = fixture.list("").await;
	assert_eq!(status, reqwest::StatusCode::OK);
	assert_eq!(list.sessions.len(), n, "{list:?}");
	list
}

/// A standalone relay has no node name. A clustered relay uses its cluster
/// identity for both the authorization request and the operator's session view.
#[tokio::test]
async fn auth_and_sessions_share_the_cluster_node() {
	let _clock = crate::manual();
	moq_tokio::crypto::install_default();
	for node in [None, Some("https://edge.example")] {
		let script = Script::new(grant());
		let mut config = crate::relay_config();
		config.listen.config.tcp.bind = Some("127.0.0.1:0".parse().unwrap());
		config.internal.listen = Some("127.0.0.1:0".parse().unwrap());
		config.auth.url = Some(script.spawn().await);
		config.cluster.node = node.map(str::to_owned);
		let relay = moq_relay::Relay::load(config).await.unwrap().with_signals(false);
		let trigger = relay.shutdown_trigger().clone();
		let url = format!("tcp://{}/room", relay.tcp_addr().unwrap());
		let fixture = Fixture {
			url: url.parse().unwrap(),
			internal: format!("http://{}/", relay.internal().addr().unwrap()).parse().unwrap(),
			sessions: relay.sessions().clone(),
			stats: relay.cluster().stats.clone(),
			_relay: tokio::spawn(async move { relay.run().await.unwrap() }),
		};
		let session = connect(fixture.url.clone(), "127.0.0.1:0").await;
		let listed = listed(&fixture, 1).await;
		assert_eq!(script.seen.lock().unwrap()[0].node, node.unwrap_or_default());
		assert_eq!(listed.sessions[0].node, node.unwrap_or_default());
		drop(session);
		trigger.start();
		fixture._relay.await.unwrap();
	}
}

/// A push by id closes a refused session with the clock standing still, so no
/// cadence did, and `end` says `refused`.
#[tokio::test]
async fn push_by_id_refuses_inside_the_cadence() {
	let _clock = crate::manual();
	let script = Script::new(grant());
	let fixture = Fixture::tcp(build_auth(script.spawn().await)).await;
	let session = connect(fixture.path("/room"), "127.0.0.1:0").await;
	let list = listed(&fixture, 1).await;
	assert_eq!(list.sessions.len(), 1);
	assert!(
		serde_json::to_value(&list.sessions[0]).unwrap().get("query").is_none(),
		"GET /sessions must omit query"
	);
	let id = list.sessions[0].id.clone();

	script.on_revalidate(Answer::Status(401));
	let (status, nudged) = fixture.revalidate(&format!("?id={id}")).await;
	assert_eq!(status, reqwest::StatusCode::ACCEPTED);
	assert_eq!(nudged.ids.as_slice(), std::slice::from_ref(&id));

	session.closed().await.expect_err("refused as Unauthorized");

	assert_eq!(script.end_of(&id).await, moq_auth::lease::Reason::Refused);
	assert_eq!(script.ends().len(), 1);
}

/// A push while the auth server's `connect` answer is on its way re-checks the session it admits.
#[tokio::test]
async fn a_push_during_admission_rechecks_the_admitted_session() {
	let _clock = crate::manual();
	let script = Script::new(grant());
	let fixture = Fixture::tcp(build_auth(script.spawn().await)).await;
	script.release.send_replace(false);
	let url = fixture.path("/room");
	let connecting = tokio::spawn(async move {
		let client = client_at("127.0.0.1:0").with_subscriber(moq_tokio::origin::spawn());
		// Refused before or after its handshake finishes, whichever the client sees first.
		if let Ok(session) = client.connect(url).await {
			let _ = session.closed().await;
		}
	});
	script
		.until("the connect arrives", |script| !script.events().is_empty())
		.await;
	assert!(fixture.list("").await.1.sessions.is_empty(), "listed before admission");

	script.on_revalidate(Answer::Status(401));
	let (status, nudged) = fixture.revalidate("").await;
	assert_eq!(status, reqwest::StatusCode::ACCEPTED);
	assert_eq!(nudged.ids.len(), 1);
	script.release.send_replace(true);

	assert_eq!(script.end_of(&nudged.ids[0]).await, moq_auth::lease::Reason::Refused);
	connecting.await.unwrap();
}

/// A re-check that rejects the relay's own secret says nothing about the client, so its session
/// lives on. Re-checks go out one at a time: a second proves the first reply ended nothing.
#[tokio::test]
async fn a_wrong_secret_keeps_the_session() {
	let _clock = crate::manual();
	let script = Script::new(grant());
	let fixture = Fixture::tcp(build_auth(script.spawn().await)).await;
	let session = connect(fixture.path("/room"), "127.0.0.1:0").await;
	let id = listed(&fixture, 1).await.sessions[0].id.clone();

	script.on_revalidate(Answer::WrongSecret);
	for asked in 1..=2 {
		fixture.revalidate(&format!("?id={id}")).await;
		script
			.until("a re-check or an end", |script| {
				script.revalidate_ids().len() >= asked || !script.ends().is_empty()
			})
			.await;
		assert!(
			script.ends().is_empty(),
			"the relay ended the session: {:?}",
			script.events()
		);
	}

	session.abort(moq_net::Error::Stream(moq_net::StreamError::Cancel));
	assert_eq!(script.end_of(&id).await, "closed".into());
}

/// A path prefix and a CIDR each match the right subset of three sessions.
#[tokio::test]
async fn path_and_cidr_select_a_subset() {
	let _clock = crate::manual();
	let script = Script::new(grant());
	let fixture = Fixture::tcp(build_auth(script.spawn().await)).await;

	let a = connect(fixture.path("/demo/one"), "127.0.0.1:0").await;
	let b = connect(fixture.path("/demo/two"), "127.0.0.1:0").await;
	let c = connect(fixture.path("/other"), "127.0.0.1:0").await;
	let all = listed(&fixture, 3).await;
	let id_of = |path: &str| {
		let session = all.sessions.iter().find(|session| session.path == path);
		session.unwrap_or_else(|| panic!("{path} is listed")).id.clone()
	};

	let (status, path) = fixture.list("?prefix=demo").await;
	assert_eq!(status, reqwest::StatusCode::OK);
	assert_eq!(path.sessions.len(), 2);
	assert!(path.sessions.iter().all(|s| s.path.starts_with("/demo/")));

	// Live tcp sessions all come from 127.0.0.1; the CIDR selector is proven
	// with the request the server would have seen from other addresses.
	let mut net = Request::new("test-relay", moq_auth::Transport::Tcp, "/cidr");
	net.id = "net".into();
	net.remote = Some("203.0.113.9:1".parse().unwrap());
	let mut other_net = Request::new("test-relay", moq_auth::Transport::Tcp, "/cidr");
	other_net.id = "out".into();
	other_net.remote = Some("198.51.100.2:1".parse().unwrap());
	let _net = fixture.sessions.register(net);
	let _out = fixture.sessions.register(other_net);
	let (status, cidr) = fixture.list("?remote=203.0.113.0/24").await;
	assert_eq!(status, reqwest::StatusCode::OK);
	assert_eq!(cidr.sessions.len(), 1);
	assert_eq!(cidr.sessions[0].id, "net");

	script.on_revalidate(Answer::Status(403));
	let (status, nudged) = fixture.revalidate("?prefix=demo").await;
	assert_eq!(status, reqwest::StatusCode::ACCEPTED);
	let mut ids = nudged.ids.clone();
	ids.sort();
	let mut matched = vec![id_of("/demo/one"), id_of("/demo/two")];
	matched.sort();
	assert_eq!(ids, matched, "only the matched sessions are re-checked");

	kio::clock::timeout(Duration::from_secs(3), a.closed())
		.await
		.expect("path match a")
		.expect_err("refused");
	kio::clock::timeout(Duration::from_secs(3), b.closed())
		.await
		.expect("path match b")
		.expect_err("refused");
	// The unmatched session's end reports its client's own close, so the push had not
	// ended it.
	c.abort(moq_net::Error::Stream(moq_net::StreamError::Cancel));
	assert_eq!(
		script.end_of(&id_of("/other")).await,
		"closed".into(),
		"the unmatched session must stay"
	);
}

/// A WebSocket session is listed and closes on a push like a QUIC one.
#[tokio::test]
async fn websocket_is_listed_and_closes_on_a_push() {
	let _clock = crate::manual();
	let script = Script::new(grant());
	let fixture = Fixture::ws(build_auth(script.spawn().await)).await;
	let session = connect(fixture.path("/room"), "127.0.0.1:0").await;
	let list = listed(&fixture, 1).await;
	assert_eq!(list.sessions[0].transport, moq_auth::Transport::WebSocket);

	script.on_revalidate(Answer::Status(403));
	let (status, _) = fixture.revalidate(&format!("?id={}", list.sessions[0].id)).await;
	assert_eq!(status, reqwest::StatusCode::ACCEPTED);
	kio::clock::timeout(Duration::from_secs(3), session.closed())
		.await
		.expect("websocket push")
		.expect_err("refused");
}

/// An empty filter reaches every session on this node.
#[tokio::test]
async fn empty_filter_reaches_all() {
	let _clock = crate::manual();
	let script = Script::new(grant());
	let fixture = Fixture::tcp(build_auth(script.spawn().await)).await;
	let _a = connect(fixture.path("/a"), "127.0.0.1:0").await;
	let _b = connect(fixture.path("/b"), "127.0.0.1:0").await;
	listed(&fixture, 2).await;

	let (status, nudged) = fixture.revalidate("").await;
	assert_eq!(status, reqwest::StatusCode::ACCEPTED);
	assert_eq!(nudged.ids.len(), 2);

	script
		.until("empty filter re-POSTs once per session", |script| {
			script.revalidate_ids().len() >= 2
		})
		.await;
}

/// A retier arrives on the next reply after a push, and the session stays.
#[tokio::test]
async fn a_pushed_retier_arrives_on_the_next_reply() {
	let _clock = crate::manual();
	let script = Script::new(grant());
	let fixture = Fixture::tcp(build_auth(script.spawn().await)).await;
	let session = connect(fixture.path("/room"), "127.0.0.1:0").await;
	let id = listed(&fixture, 1).await.sessions[0].id.clone();

	let mut moved = grant();
	moved.tier = Some("gold".into());
	script.on_revalidate(Answer::Grant(Box::new(moved)));
	let (status, _) = fixture.revalidate("").await;
	assert_eq!(status, reqwest::StatusCode::ACCEPTED);

	// A re-check applies a new tier only once it has decided to keep the session. The
	// stats signal no change, so yield until the reply lands; the clock stands still.
	let gold = moq_net::stats::Tier::new(moq_net::Path::from_static("gold"));
	while !fixture
		.stats
		.snapshot()
		.sessions()
		.iter()
		.any(|(tier, presence)| *tier == gold && presence.active() == 1)
	{
		tokio::task::yield_now().await;
	}
	session.abort(moq_net::Error::Stream(moq_net::StreamError::Cancel));
	assert_eq!(
		script.end_of(&id).await,
		"closed".into(),
		"a retier must not close the session"
	);
}

/// A live session's transport counters are listed on its entry, and never as `/metrics` series.
#[tokio::test]
async fn a_live_session_lists_its_transport_stats() {
	let _clock = crate::manual();
	let script = Script::new(grant());
	let fixture = Fixture::tcp(build_auth(script.spawn().await)).await;
	let _session = connect(fixture.path("/room"), "127.0.0.1:0").await;
	let id = listed(&fixture, 1).await.sessions[0].id.clone();

	// It registers before SETUP finishes, so yield until it is established.
	while fixture.sessions.list(&Filter::default())[0].stats.is_none() {
		tokio::task::yield_now().await;
	}
	let (_, list) = fixture.list("").await;
	assert!(list.sessions[0].stats.is_some(), "{list:?}");

	let metrics = fixture.internal.join("metrics").unwrap();
	let body = reqwest::get(metrics).await.unwrap().text().await.unwrap();
	assert!(body.contains("\nmoq_relay_build_info{version=\""), "{body}");
	assert!(!body.contains(&id), "{body}");
}

/// Unknown fields and a `query` filter are refused; no match is 200 with an
/// empty list.
#[tokio::test]
async fn unknown_fields_are_refused() {
	let _clock = crate::manual();
	let script = Script::new(grant());
	let fixture = Fixture::tcp(build_auth(script.spawn().await)).await;

	let (status, body) = fixture.list_err("?query=jwt=secret").await;
	assert_eq!(status, reqwest::StatusCode::BAD_REQUEST);
	assert!(body.contains("query"), "{body}");

	let (status, body) = fixture.list_err("?foo=bar").await;
	assert_eq!(status, reqwest::StatusCode::BAD_REQUEST);
	assert!(body.contains("foo"), "{body}");

	let (status, nudged) = fixture.revalidate("?id=missing").await;
	assert_eq!(status, reqwest::StatusCode::OK);
	assert!(nudged.ids.is_empty());

	assert!(Filter::from_query(Some("query=x")).is_err());
}

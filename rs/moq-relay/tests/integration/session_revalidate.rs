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
	/// A 403 with this body.
	Refused(moq_auth::Refusal),
}

#[derive(Clone)]
struct Script {
	connect: Arc<Mutex<Answer>>,
	revalidate: Arc<Mutex<Answer>>,
	/// The answer to an attached credential's re-check, when it differs from the connection's.
	attached: Arc<Mutex<Option<Answer>>>,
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
		match answer {
			Answer::Grant(grant) => Json(*grant).into_response(),
			Answer::Status(code) => StatusCode::from_u16(code).unwrap().into_response(),
			Answer::Refused(refusal) => (StatusCode::FORBIDDEN, Json(refusal)).into_response(),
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
	build_auth_with(url, None)
}

fn build_auth_with(url: url::Url, codes: Option<auth::Codes>) -> moq_relay::auth::Auth {
	let mut config = auth::Config::default();
	config.url = Some(url);
	config.codes = codes;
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
			web_config.ws = true;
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

/// A forbidding refusal whose detail the embedder recognizes closes the session under
/// the application code it maps to, at admission and on a re-check, and `end` carries
/// the detail; a detail it does not recognize closes the session `Unauthorized`.
#[tokio::test]
async fn a_forbidding_detail_closes_under_its_mapped_code() {
	use moq_net::SessionError;
	let _clock = crate::manual();
	let codes = auth::Codes::new(|detail| (detail.as_str() == "plan-limit").then_some(4031));
	let code_of = |err: &moq_tokio::Error| match err {
		moq_tokio::Error::MoqNet(err) => err.session().cloned(),
		_ => None,
	};
	let forbidden = |detail: &str| {
		let mut refusal = moq_auth::Refusal::default();
		refusal.reason = moq_auth::refusal::Reason::Forbidden;
		refusal.detail = Some(detail.parse().unwrap());
		Answer::Refused(refusal)
	};
	for (detail, code) in [
		("plan-limit", SessionError::App(4031)),
		("unknown", SessionError::Unauthorized),
	] {
		let script = Script::new(grant());
		let fixture = Fixture::tcp(build_auth_with(script.spawn().await, Some(codes.clone()))).await;

		// On a re-check.
		let session = connect(fixture.path("/room"), "127.0.0.1:0").await;
		let id = listed(&fixture, 1).await.sessions[0].id.clone();
		script.on_revalidate(forbidden(detail));
		let (status, _) = fixture.revalidate(&format!("?id={id}")).await;
		assert_eq!(status, reqwest::StatusCode::ACCEPTED);
		let err = session.closed().await.expect_err("forbidden");
		assert_eq!(code_of(&err), Some(code.clone()), "{detail}: {err}");
		assert_eq!(script.end_of(&id).await, moq_auth::lease::Reason::Forbidden);
		let end = script.ends().into_iter().find(|end| end.id == id).unwrap();
		assert_eq!(end.detail.as_ref().map(|detail| detail.as_str()), Some(detail));

		// At admission.
		*script.connect.lock().unwrap() = forbidden(detail);
		let err = kio::clock::timeout(
			TIMEOUT,
			client_at("127.0.0.1:0")
				.with_subscriber(moq_tokio::origin::spawn())
				.connect(fixture.path("/room")),
		)
		.await
		.expect("connect timeout")
		.expect_err("forbidden at admission");
		assert_eq!(code_of(&err), Some(code), "{detail}: {err}");
	}
}

/// After an in-band credential renews the session, the connection credential forbidden
/// with one detail and the replacement later forbidden with a mapped one, or none, the
/// session closes under the replacement's code and the connection's `end` carries its
/// detail, never the connection credential's.
#[tokio::test]
async fn the_last_credential_forbidden_names_the_connection_end() {
	let _clock = crate::manual();
	for last in [Some("plan-limit"), None] {
		renewed_then_forbidden(last).await;
	}
}

async fn renewed_then_forbidden(last: Option<&str>) {
	use moq_net::SessionError;
	let codes = auth::Codes::new(|detail| (detail.as_str() == "plan-limit").then_some(4031));
	let forbidden = |detail: Option<&str>| {
		let mut refusal = moq_auth::Refusal::default();
		refusal.reason = moq_auth::refusal::Reason::Forbidden;
		refusal.detail = detail.map(|detail| detail.parse().unwrap());
		Answer::Refused(refusal)
	};
	let mut initial = grant();
	initial.subscribe = Prefixes::from_iter(["a".parse::<moq_auth::Prefix>().unwrap()]).into();
	let mut replacement = grant();
	replacement.subscribe = Prefixes::from_iter(["b".parse::<moq_auth::Prefix>().unwrap()]).into();
	let script = Script::new(initial);
	let fixture = Fixture::tcp(build_auth_with(script.spawn().await, Some(codes))).await;

	let mut config = moq_tokio::connect::Config::default();
	config.version = vec!["moq-lite-07".parse().unwrap()];
	let session = kio::clock::timeout(
		TIMEOUT,
		config
			.init(Default::default())
			.unwrap()
			.with_reconnect(false)
			.with_subscriber(moq_tokio::origin::spawn())
			.connect(fixture.path("/room")),
	)
	.await
	.expect("connect timeout")
	.expect("connect failed");
	let id = listed(&fixture, 1).await.sessions[0].id.clone();
	*script.connect.lock().unwrap() = Answer::Grant(Box::new(replacement.clone()));
	let token = session.auth().add("replacement").unwrap();
	kio::clock::timeout(TIMEOUT, token.answered()).await.unwrap().unwrap();

	// The connection credential is forbidden; the replacement keeps the session.
	let mut union = session.auth().grant();
	script.on_revalidate(forbidden(Some("first")));
	*script.attached.lock().unwrap() = Some(Answer::Grant(Box::new(replacement)));
	fixture.revalidate(&format!("?id={id}")).await;
	kio::clock::timeout(TIMEOUT, async {
		while union.peek().is_some_and(|grant| grant.subscribe.matches("a/cam")) {
			union.changed().await.unwrap();
		}
	})
	.await
	.expect("the connection credential was never withdrawn");

	// Then the replacement is forbidden too.
	*script.attached.lock().unwrap() = Some(forbidden(last));
	fixture.revalidate(&format!("?id={id}")).await;
	let err = kio::clock::timeout(TIMEOUT, session.closed())
		.await
		.expect("the session outlived its last credential")
		.expect_err("forbidden");
	let moq_tokio::Error::MoqNet(err) = err else {
		panic!("{err}")
	};
	let code = match last {
		Some(_) => SessionError::App(4031),
		None => SessionError::Unauthorized,
	};
	assert_eq!(err.session(), Some(&code), "{err}");
	let connection = |end: &&Request| end.event.auth().is_none();
	script
		.until("the connection ended", |script| {
			script.ends().iter().any(|end| connection(&end))
		})
		.await;
	let ends = script.ends();
	let end = ends.iter().find(connection).unwrap();
	assert!(
		matches!(&end.event, Event::End { reason, .. } if *reason == moq_auth::lease::Reason::Forbidden),
		"{end:?}"
	);
	assert_eq!(end.detail.as_ref().map(|detail| detail.as_str()), last, "{last:?}");
	let attached = ends
		.iter()
		.find(|end| end.event.auth().is_some())
		.expect("the attachment's end");
	assert_eq!(attached.detail.as_ref().map(|detail| detail.as_str()), last, "{last:?}");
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

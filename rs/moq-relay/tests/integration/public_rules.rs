//! Public rules are rooted at `/`, like a token with an empty root, through a real
//! relay: on the relay's own `--auth-public` and on `moq auth serve --public-*`
//! behind `--auth-url`.
//!
//! Every other test grants the empty prefix, which reads the same whether rooted at `/`
//! or at the dialed path. These use `anon` and `event`, which do not: rooted at the
//! dialed path, `anon` at `/anon` meant `anon/anon`, and at `/rooms/123` it let an
//! anonymous client into `rooms/123/anon`.

use std::time::Duration;

use moq_relay::{auth, cluster, web};

/// A millisecond track: the frames written here carry timestamps.
fn timed() -> moq_net::track::Info {
	moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI)
}

const TIMEOUT: Duration = Duration::from_secs(10);

fn client() -> moq_tokio::Client {
	let mut config = moq_tokio::connect::Config::default();
	{
		config.websocket.delay = Some((Duration::ZERO).into());
	}
	config.bind = Some("127.0.0.1:0".parse().expect("parse bind"));
	config
		.init(Default::default())
		.expect("client init")
		.with_reconnect(false)
}

/// The relay's web stack with WebSocket and the HTTP routes, admitting through `auth`.
async fn spawn_relay(auth: auth::Config) -> (u16, tokio::task::JoinHandle<()>) {
	let _ = rind_rustls::default_provider().install_default();
	let auth = auth
		.init("test", &moq_tokio::tls::Connect::default(), false)
		.expect("auth init");
	let cluster = crate::spawn_cluster(cluster::Options::default());

	let mut web_config = web::Config::default();
	web_config.ws = true;
	web_config.http.listen = Some("127.0.0.1:0".parse().expect("parse listen"));
	let web = web::Builder::new(auth, cluster, crate::certificates(), web_config)
		.build()
		.bind()
		.expect("bind web listener");
	let port = web.addrs().http.expect("HTTP listener is configured").port();
	let handle = tokio::spawn(async move {
		let _ = web.run().await;
	});
	(port, handle)
}

fn url(port: u16, path: &str) -> url::Url {
	format!("ws://127.0.0.1:{port}{path}").parse().expect("parse url")
}

/// Publish `name` at `url` with one open group holding `hello`. Keep the returned
/// handles alive for as long as the broadcast should stay announced.
async fn publish(url: url::Url, name: &str) -> Box<dyn std::any::Any> {
	let origin = moq_tokio::origin::spawn();
	let broadcast = origin
		.route(name, moq_net::origin::RouteOptions::default())
		.expect("create broadcast");
	let track = broadcast
		.broadcast()
		.create_track("video", timed())
		.expect("create track");
	let mut group = track
		.append_group(moq_net::Timestamp::from_millis(track.largest().map_or(0, |largest| largest.group + 1)).unwrap())
		.expect("append group");
	group
		.write_frame(moq_net::Timestamp::from_millis(group.start).unwrap(), b"hello".as_ref())
		.expect("write frame");
	let session = kio::clock::timeout(
		TIMEOUT,
		client()
			.with_publisher(origin.consume())
			.with_reconnect(false)
			.connect(url)
			.established(),
	)
	.await
	.expect("publisher connect timeout")
	.expect("publisher connect failed");
	Box::new((session, broadcast, track, group))
}

/// Subscribe at `url` and return the first broadcast announced, after reading one
/// frame of its `video` track.
async fn first_broadcast(url: url::Url) -> String {
	let origin = moq_tokio::origin::spawn();
	let consumer = origin.consume();
	let mut announcements = consumer.routes();
	let _session = kio::clock::timeout(
		TIMEOUT,
		client()
			.with_subscriber(origin)
			.with_reconnect(false)
			.connect(url)
			.established(),
	)
	.await
	.expect("subscriber connect timeout")
	.expect("subscriber connect failed");

	let update = kio::clock::timeout(TIMEOUT, async {
		match announcements.next().await.expect("origin closed") {
			moq_net::origin::RouteEvent {
				kind: moq_net::origin::RouteKind::Start,
				announce: update,
				..
			} => update,
			other => panic!("expected announce, got {other:?}"),
		}
	})
	.await
	.expect("announcement timeout");
	let name = update.prefix.to_string();

	let broadcast = consumer.request(&name, None).await.expect("broadcast resolves");
	let mut track = broadcast
		.track("video")
		.unwrap()
		.subscribe(None)
		.await
		.expect("subscribe");
	let mut group = kio::clock::timeout(TIMEOUT, track.recv_group())
		.await
		.expect("group timeout")
		.expect("group failed")
		.expect("track closed");
	let frame = kio::clock::timeout(TIMEOUT, group.read_frame())
		.await
		.expect("frame timeout")
		.expect("frame failed")
		.expect("group closed");
	assert_eq!(&frame.payload[..], b"hello");
	name
}

/// A session the relay refuses never carries media: the transport may finish its
/// handshake before the verdict, so an established one has to close right away.
async fn assert_refused(url: url::Url) {
	let origin = moq_tokio::origin::spawn();
	let result = kio::clock::timeout(
		TIMEOUT,
		client()
			.with_subscriber(origin)
			.with_reconnect(false)
			.connect(url.clone())
			.established(),
	)
	.await
	.expect("connect timeout");
	if let Ok(session) = result {
		let closed = kio::clock::timeout(Duration::from_secs(3), session.closed())
			.await
			.unwrap_or_else(|_| panic!("the relay admitted {url}"));
		assert!(closed.is_err(), "a refused session at {url} closed cleanly");
	}
}

fn anon() -> auth::Config {
	let mut config = auth::Config::default();
	config.public = vec!["anon".parse().unwrap()];
	config
}

#[tokio::test]
async fn anon_rules_admit_under_anon_and_refuse_elsewhere() {
	let (port, relay) = spawn_relay(anon()).await;

	let _publisher = publish(url(port, "/anon"), "test.hang").await;
	assert_eq!(first_broadcast(url(port, "/")).await, "anon/test.hang");
	assert_eq!(first_broadcast(url(port, "/anon")).await, "test.hang");

	// Rooted at the dialed path, this was `rooms/123/anon`.
	assert_refused(url(port, "/rooms/123")).await;
	assert_refused(url(port, "/other")).await;

	relay.abort();
}

/// A public rule is a prefix: a wildcard is refused where it is parsed, naming the
/// prefix to write instead, rather than read as a narrower or wider grant.
#[test]
fn a_wildcard_public_rule_is_refused() {
	for (rule, hint) in [
		("anon/**", "`anon` covers"),
		("**", "the empty prefix"),
		("*", "wildcard"),
	] {
		let err = rule.parse::<moq_auth::Prefix>().unwrap_err().to_string();
		assert!(err.contains(hint), "{rule}: {err}");
	}
}

#[tokio::test]
async fn http_routes_follow_the_anon_rules() {
	let (port, relay) = spawn_relay(anon()).await;
	let _publisher = publish(url(port, "/anon/bbb"), "cam").await;
	// The HTTP routes report only what has reached the relay.
	assert_eq!(first_broadcast(url(port, "/anon")).await, "bbb/cam");

	let http = reqwest::Client::new();
	let get = |path: &str| http.get(format!("http://127.0.0.1:{port}{path}")).send();

	let announced = get("/announced/anon").await.expect("announced request");
	assert_eq!(announced.status(), 200);
	assert_eq!(announced.text().await.expect("announced body").trim(), "bbb/cam");

	let mut fetch = get("/fetch/anon/bbb/cam/video").await.expect("fetch request");
	assert_eq!(fetch.status(), 200);
	let first = kio::clock::timeout(TIMEOUT, fetch.chunk())
		.await
		.expect("fetch timeout")
		.expect("fetch body")
		.expect("fetch body ended early");
	assert_eq!(&first[..], b"hello");

	for path in ["/announced/other", "/fetch/other/cam/video"] {
		assert_eq!(get(path).await.expect("request").status(), 401, "{path}");
	}

	relay.abort();
}

/// The reported upgrade: `moq auth serve --public-subscribe event` behind
/// `--auth-url`, with a viewer at `/event` watching a camera published under a
/// `root=event` token. Rooted at the dialed path, the viewer saw `event/event`.
#[tokio::test]
async fn auth_server_public_rules_are_rooted_at_slash() {
	let dir = tempfile::tempdir().expect("tempdir");
	let key = moq_auth::Key::generate(moq_auth::Algorithm::HS256, None).expect("generate key");
	let key_path = dir.path().join("key.jwk");
	key.to_file(&key_path).expect("write key");

	let mut policy = moq_auth::serve::Policy::default();
	policy.keys = Some(moq_auth::serve::Keys::File(key_path));
	policy.public = moq_auth::Permissions::new(moq_auth::Prefixes::new(), "event".parse::<moq_auth::Prefix>().unwrap());
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let server_url: url::Url = format!("http://{}/", listener.local_addr().unwrap()).parse().unwrap();
	let server = moq_auth::serve::Server::new(policy).unwrap();
	tokio::spawn(async move { server.serve(listener).await });

	let mut config = auth::Config::default();
	config.url = Some(server_url);
	let (port, relay) = spawn_relay(config).await;

	let claims = moq_auth::Claims::default()
		.with_root("event")
		.with_publish(["".parse().unwrap()]);
	let jwt = key.sign(&claims).expect("sign");
	let mut camera = url(port, "/event");
	camera.query_pairs_mut().append_pair("jwt", &jwt);
	let _publisher = publish(camera, "cam1.hang").await;

	assert_eq!(first_broadcast(url(port, "/event")).await, "cam1.hang");
	assert_refused(url(port, "/rooms/123")).await;

	relay.abort();
}

/// Public rules grant a certificate what they grant anyone, so a client CA on a
/// public-only relay is refused rather than left to verify certificates for nothing.
#[tokio::test]
async fn a_client_ca_needs_an_auth_server() {
	for web in [false, true] {
		let mut config = moq_relay::Config::default();
		config.auth = anon();
		match web {
			false => config.listen.tls.root = vec!["ca.pem".into()],
			true => config.web.https.root = vec!["ca.pem".into()],
		}
		let error = match moq_relay::Relay::load(config).await {
			Ok(_) => panic!("a client CA was accepted under --auth-public"),
			Err(error) => error.to_string(),
		};
		assert!(error.contains("--auth-public ignores"), "{error}");
	}
}

/// A relay with only a plaintext TCP listener has no QUIC or `tls://` listener to
/// verify a client CA, and plaintext TCP never asks for a client certificate, so
/// the CA is refused rather than silently ignored.
#[tokio::test]
async fn a_client_ca_needs_a_verifying_listener() {
	let mut config = moq_relay::Config::default();
	config.auth.url = Some("http://127.0.0.1:4440/".parse().expect("parse url"));
	config.listen.tcp.bind = Some("127.0.0.1:0".parse().expect("parse addr"));
	config.listen.tls.root = vec!["ca.pem".into()];
	let error = match moq_relay::Relay::load(config).await {
		Ok(_) => panic!("a stream-only relay accepted a client CA"),
		Err(error) => error.to_string(),
	};
	assert!(error.contains("needs a QUIC listener"), "{error}");
}

/// A token is issued only for a root a session can use: one with an escaped `/`
/// carries a broadcast beneath it through the relay, and one `moq_net::Path::new`
/// refuses is never issued. The root is not dialed as a URL path, where `\` reads as `/`.
#[tokio::test]
async fn an_issued_root_with_an_escaped_separator_is_dialable() {
	let dir = tempfile::tempdir().expect("tempdir");
	let key = moq_auth::Key::generate(moq_auth::Algorithm::HS256, None).expect("generate key");
	let key_path = dir.path().join("key.jwk");
	key.to_file(&key_path).expect("write key");

	let mut policy = moq_auth::serve::Policy::default();
	policy.keys = Some(moq_auth::serve::Keys::File(key_path));
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let server_url: url::Url = format!("http://{}/", listener.local_addr().unwrap()).parse().unwrap();
	let server = moq_auth::serve::Server::new(policy).unwrap();
	tokio::spawn(async move { server.serve(listener).await });

	let mut config = auth::Config::default();
	config.url = Some(server_url);
	let (port, relay) = spawn_relay(config).await;

	let all = || ["".parse::<moq_auth::Prefix>().unwrap()];
	let refused = moq_auth::Claims::default().with_root(r"cam\//1").with_publish(all());
	assert!(key.sign(&refused).is_err(), "issued a root moq_net::Path::new refuses");

	let claims = moq_auth::Claims::default()
		.with_root(r"cam\/1")
		.with_publish(all())
		.with_subscribe(all());
	let jwt = key.sign(&claims).expect("sign");
	let mut dial = url(port, "/");
	dial.query_pairs_mut().append_pair("jwt", &jwt);
	let _publisher = publish(dial.clone(), r"cam\/1/feed.hang").await;
	assert_eq!(first_broadcast(dial).await, r"cam\/1/feed.hang");

	relay.abort();
}

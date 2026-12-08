//! Configured tokens reach the server as the connection credential: in SETUP where the
//! negotiated version carries one, and in the URL query where it might not. A refusal of
//! the first session ends the connection, even once the client has a new credential.

use std::{sync::Arc, time::Duration};

/// What the server saw on one handshake.
#[derive(Debug, PartialEq)]
struct Seen {
	query: Option<String>,
	token: Option<String>,
}

struct Server {
	port: u16,
	seen: tokio::sync::mpsc::UnboundedReceiver<Seen>,
	/// Releases a held `refused` handshake to be rejected.
	release: Arc<tokio::sync::Notify>,
}

/// Serve `version`, rejecting as unauthorized any handshake presenting `refused`, once
/// [`Server::release`] lets it go.
async fn serve(version: &str, refused: &'static str) -> Server {
	let mut config = moq_tokio::server::Config::default();
	config.listen.bind = Some("127.0.0.1:0".parse().unwrap());
	config.listen.tls.generate = vec!["localhost".into()];
	config.listen.version = vec![version.parse().unwrap()];
	let mut listener = config
		.init()
		.expect("failed to init server")
		.listen()
		.await
		.expect("failed to listen");
	let port = listener.local_addr().expect("no quic addr").port();
	let (sender, seen) = tokio::sync::mpsc::unbounded_channel();
	let release = Arc::new(tokio::sync::Notify::new());

	let notify = release.clone();
	tokio::spawn(async move {
		while let Ok(request) = listener.accept().await {
			let seen = Seen {
				query: request.query().map(str::to_string),
				token: request
					.token()
					.map(|token| String::from_utf8(token.value.clone()).unwrap()),
			};
			let rejected = seen.token.as_deref() == Some(refused)
				|| seen
					.query
					.as_deref()
					.is_some_and(|query| query.contains(&format!("jwt={refused}")));
			sender.send(seen).ok();
			let notify = notify.clone();
			tokio::spawn(async move {
				if rejected {
					notify.notified().await;
					request.reject(moq_net::SessionError::Unauthorized);
					return;
				}
				let Ok(_session) = request.ok().await else {
					return;
				};
				// Hold the session until the test's runtime shuts down.
				std::future::pending::<()>().await;
			});
		}
	});

	Server { port, seen, release }
}

fn client(version: &str, tokens: &[&str]) -> moq_tokio::Client {
	config(version, tokens)
		.init(Default::default())
		.expect("failed to init client")
}

fn config(version: &str, tokens: &[&str]) -> moq_tokio::connect::Peer {
	let mut dial = moq_tokio::connect::Peer::default();
	dial.config.tls.insecure = Some(true);
	dial.config.version = vec![version.parse().unwrap()];
	dial.target.tokens = tokens.iter().map(|token| token.parse().unwrap()).collect();
	dial
}

async fn next(server: &mut Server) -> Seen {
	kio::clock::timeout(Duration::from_secs(10), server.seen.recv())
		.await
		.expect("no handshake arrived")
		.unwrap()
}

/// lite-07 carries the credential in SETUP, so the URL stays as the caller wrote it.
#[tokio::test]
async fn lite_07_presents_the_token_in_setup() {
	let mut server = serve("moq-lite-07", "refused").await;
	let client = client("moq-lite-07", &["credential"]);
	let url: url::Url = format!("moqt://localhost:{}/room", server.port).parse().unwrap();
	let _connection = client.connect(url);
	assert_eq!(
		next(&mut server).await,
		Seen {
			query: None,
			token: Some("credential".into()),
		}
	);
}

/// lite-05 has no SETUP token, so the credential rides the request target's query, and the
/// server's SETUP accepts it.
#[tokio::test]
async fn lite_05_presents_the_token_in_the_url() {
	let mut server = serve("moq-lite-05", "refused").await;
	let client = client("moq-lite-05", &["credential"]);
	let url: url::Url = format!("moqt://localhost:{}/room", server.port).parse().unwrap();
	let connection = client.connect(url);
	assert_eq!(
		next(&mut server).await,
		Seen {
			query: Some("jwt=credential".into()),
			token: None,
		}
	);
	kio::clock::timeout(Duration::from_secs(10), connection.tokens().answered())
		.await
		.expect("the credential was never answered")
		.expect("the credential was refused");
}

/// A first session refused after it connected ends the connection like a refused dial,
/// even for a credential the client has since replaced: the app reconnects with it.
#[tokio::test]
async fn a_refused_first_session_ends_the_connection() {
	let mut server = serve("moq-lite-07", "old").await;
	let client = client("moq-lite-07", &["old"]);
	let url: url::Url = format!("moqt://localhost:{}/", server.port).parse().unwrap();
	let connection = client.connect(url);
	assert_eq!(next(&mut server).await.token.as_deref(), Some("old"));

	connection.tokens().set(vec!["new".parse().unwrap()]);
	server.release.notify_one();
	kio::clock::timeout(Duration::from_secs(10), connection)
		.await
		.expect("the refusal was redialed")
		.expect_err("the refusal ended the connection cleanly");
	assert!(server.seen.try_recv().is_err(), "redialed after the refusal");
}

/// A refused credential is the tokens' answer.
#[tokio::test]
async fn a_refused_credential_answers_the_tokens() {
	refused_credential_answers(config("moq-lite-07", &["old"])).await;
}

/// Without AUTH, a refusal after the session went live is still the answer, never a grant.
#[tokio::test]
async fn a_refused_credential_without_auth_answers_the_tokens() {
	refused_credential_answers(config("moq-lite-05", &["old"])).await;
	refused_credential_answers(config("moq-transport-22", &["old"])).await;
}

async fn refused_credential_answers(config: moq_tokio::connect::Peer) {
	let version = config.config.version[0].to_string();
	let mut server = serve(&version, "old").await;
	let client = config.init(Default::default()).expect("failed to init client");
	let url: url::Url = format!("moqt://localhost:{}/", server.port).parse().unwrap();
	let connection = client.connect(url);
	let tokens = connection.tokens();
	let seen = next(&mut server).await;
	assert!(
		seen.token.as_deref() == Some("old") || seen.query.as_deref() == Some("jwt=old"),
		"{seen:?}"
	);
	server.release.notify_one();
	let answer = kio::clock::timeout(Duration::from_secs(10), tokens.answered())
		.await
		.expect("the refusal never answered the tokens")
		.expect_err("the refused credential was answered");
	let unauthorized =
		|err: &moq_net::Error| matches!(err, moq_net::Error::Session(moq_net::SessionError::Unauthorized));
	assert!(unauthorized(&answer), "{answer:?}");
}

/// A lite-07 server that hands every token the client presents to the test to answer.
async fn serve_requests() -> (u16, tokio::sync::mpsc::UnboundedReceiver<moq_net::auth::Request>) {
	let mut config = moq_tokio::server::Config::default();
	config.listen.bind = Some("127.0.0.1:0".parse().unwrap());
	config.listen.tls.generate = vec!["localhost".into()];
	config.listen.version = vec!["moq-lite-07".parse().unwrap()];
	let mut listener = config
		.init()
		.expect("failed to init server")
		.listen()
		.await
		.expect("failed to listen");
	let port = listener.local_addr().expect("no quic addr").port();
	let (sender, received) = tokio::sync::mpsc::unbounded_channel();
	tokio::spawn(async move {
		while let Ok(mut request) = listener.accept().await {
			let mut requests = request.requests();
			let sender = sender.clone();
			tokio::spawn(async move {
				let Ok(_session) = request.ok().await else {
					return;
				};
				while let Some(request) = requests.next().await {
					sender.send(request).ok();
				}
				// Hold the session until the test's runtime shuts down.
				std::future::pending::<()>().await;
			});
		}
	});
	(port, received)
}

fn room() -> moq_net::auth::Grant {
	let mut grant = moq_net::auth::Grant::default();
	grant.subscribe = ["room".parse::<moq_net::Prefix>().unwrap()].into_iter().collect();
	grant
}

/// Wait for configured token `name`'s status to satisfy `done`.
async fn status(
	tokens: &moq_net::auth::Tokens,
	name: &str,
	done: impl Fn(&moq_net::auth::TokenStatus) -> bool,
) -> moq_net::auth::TokenStatus {
	let mut watch = tokens.watch(&name.parse().unwrap());
	kio::clock::timeout(Duration::from_secs(10), async {
		let mut status = watch.peek();
		while !done(&status) {
			status = watch.changed().await.expect("the handle ended");
		}
		status
	})
	.await
	.unwrap_or_else(|_| panic!("{name} never reached the status"))
}

fn refused(status: &moq_net::auth::TokenStatus) -> bool {
	matches!(
		status.verdict,
		Some(Err(moq_net::Error::Session(moq_net::SessionError::Unauthorized)))
	)
}

/// With another token granting the same path, each configured token reports its own verdict on
/// a real session: a refusal names the refused token alone, and so does a revocation after a
/// grant, while the connection credential in SETUP reports its own.
#[tokio::test]
async fn each_configured_token_reports_its_own_verdict() {
	let (port, mut requests) = serve_requests().await;
	let client = client("moq-lite-07", &["primary", "alpha", "beta"]);
	let url: url::Url = format!("moqt://localhost:{port}/").parse().unwrap();
	let connection = client.connect(url);
	let tokens = connection.tokens();

	let mut presented = std::collections::HashMap::new();
	while presented.len() < 3 {
		let request = kio::clock::timeout(Duration::from_secs(10), requests.recv())
			.await
			.expect("a token never arrived")
			.unwrap();
		presented.insert(request.token().to_vec(), request);
	}
	// The connection credential rides SETUP, answered on its own empty AUTH stream.
	let _primary = presented.remove(b"".as_slice()).unwrap().accept(room());
	presented
		.remove(b"alpha".as_slice())
		.unwrap()
		.reject(moq_net::SessionError::Unauthorized, "bad signature");
	let beta = presented.remove(b"beta".as_slice()).unwrap();

	status(&tokens, "alpha", refused).await;
	let primary = status(&tokens, "primary", |status| status.grant.is_some()).await;
	assert!(matches!(primary.verdict, Some(Ok(()))), "{primary:?}");
	assert_eq!(primary.grant, Some(room()));
	assert!(
		tokens.watch(&"beta".parse().unwrap()).peek().verdict.is_none(),
		"beta was answered"
	);

	let issued = beta.accept(room());
	let granted = status(&tokens, "beta", |status| status.grant.is_some()).await;
	assert!(matches!(granted.verdict, Some(Ok(()))), "{granted:?}");
	issued.revoke(moq_net::SessionError::Unauthorized, "revoked");
	let revoked = status(&tokens, "beta", refused).await;
	assert_eq!(revoked.grant, None);
	let primary = tokens.watch(&"primary".parse().unwrap()).peek();
	assert!(matches!(primary.verdict, Some(Ok(()))), "{primary:?}");
}

/// A dial the relay refuses for auth before any session, here with HTTP 401 to the WebSocket
/// upgrade whose URL carried the credential (lite-06 has no SETUP token), answers that
/// credential, as the tokens' answer does.
#[tokio::test]
async fn a_dial_refused_before_any_session_answers_its_credential() {
	use tokio::io::{AsyncReadExt, AsyncWriteExt};

	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let addr = listener.local_addr().unwrap();
	let (sender, mut requests) = tokio::sync::mpsc::unbounded_channel();
	tokio::spawn(async move {
		while let Ok((mut stream, _)) = listener.accept().await {
			let mut buf = [0; 1024];
			let read = stream.read(&mut buf).await.unwrap_or(0);
			sender.send(String::from_utf8_lossy(&buf[..read]).into_owned()).ok();
			let _ = stream
				.write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
				.await;
		}
	});

	let mut config = config("moq-lite-06", &["old"]);
	config.config.websocket.delay = Some(Duration::ZERO.into());
	let client = config.init(Default::default()).expect("failed to init client");
	let connection = client.connect(format!("ws://{addr}/").parse::<url::Url>().unwrap());
	let tokens = connection.tokens();

	let unauthorized = |err: &moq_net::Error| matches!(err, moq_net::Error::Stream(moq_net::StreamError::Unauthorized));
	let old = status(&tokens, "old", |status| status.verdict.is_some()).await;
	assert!(matches!(&old.verdict, Some(Err(err)) if unauthorized(err)), "{old:?}");
	assert_eq!(old.grant, None);
	let answer = kio::clock::timeout(Duration::from_secs(10), tokens.answered())
		.await
		.expect("the refusal never answered the tokens")
		.expect_err("the refused credential was answered");
	assert!(unauthorized(&answer), "{answer:?}");
	kio::clock::timeout(Duration::from_secs(10), connection)
		.await
		.expect("the refusal was redialed")
		.expect_err("the refusal ended the connection cleanly");
	let request = requests.recv().await.expect("no upgrade arrived");
	assert!(
		request.contains("jwt=old"),
		"the upgrade never carried the credential: {request}"
	);
}

//! Grants, tokens, and the credentials a session carries.

use super::*;

/// Wait until `session` grants `want`, following its changes.
async fn await_grant(session: &MoqSession, want: crate::auth::MoqGrant) {
	// A fresh consumer starts from the grant as it is now, so `changed` follows from there.
	let grants = session.grants();
	let mut current = grants.grant();
	kio::clock::timeout(TIMEOUT, async {
		while current.as_ref() != Some(&want) {
			current = grants.changed().await.expect("grant watch ended");
		}
	})
	.await
	.unwrap_or_else(|_| panic!("timed out waiting for {want:?}, last {current:?}"));
}

fn grant(publish: &[&str], subscribe: &[&str]) -> crate::auth::MoqGrant {
	let patterns = |patterns: &[&str]| patterns.iter().map(|p| p.to_string()).collect();
	crate::auth::MoqGrant {
		publish: patterns(publish),
		subscribe: patterns(subscribe),
		expires: None,
	}
}

/// The peer's answer to the tokens set last.
async fn answered(session: &MoqSession) -> Result<(), MoqError> {
	let tokens = session.tokens().expect("a client session has tokens");
	kio::clock::timeout(TIMEOUT, tokens.answered())
		.await
		.expect("the tokens were never answered")
}

/// Both sides of a lite-07 session read the grant their peer gave them, and a peer that verifies
/// no tokens of its own refuses another one as unsupported.
#[tokio::test]
async fn auth_reads_the_peer_grant() {
	let (server, client, accepted) = kio::clock::timeout(TIMEOUT, session_pair("moq-lite-07"))
		.await
		.expect("pair");

	// Each side's origins span the root, so its peer grants it everything.
	await_grant(&client, grant(&[""], &[""])).await;
	await_grant(&accepted, grant(&[""], &[""])).await;
	assert!(accepted.tokens().is_none(), "an accepted session presents no tokens");

	// The live session was dialed without a credential, so this one rides AUTH.
	let tokens = client.tokens().unwrap();
	tokens.set(vec!["extra".into()]).unwrap();
	let err = answered(&client)
		.await
		.expect_err("the default acceptor refuses a token");
	assert!(matches!(err, MoqError::Unsupported), "refusal: {err:?}");
	assert_eq!(
		client.grants().grant(),
		Some(grant(&[""], &[""])),
		"a refusal leaves the union"
	);

	client.cancel(0);
	accepted.cancel(0);
	server.cancel();
}

/// A live session without AUTH (moq-lite before 07) has nothing to carry a new token on, so the
/// answer is that the session cannot carry it.
#[tokio::test]
async fn auth_refuses_a_token_nothing_carries() {
	let (server, client, accepted) = kio::clock::timeout(TIMEOUT, session_pair("moq-lite-06"))
		.await
		.expect("pair");
	client.tokens().unwrap().set(vec!["extra".into()]).unwrap();
	let err = answered(&client).await.expect_err("a token nothing carries is refused");
	assert!(matches!(err, MoqError::Unsupported), "refusal: {err:?}");
	for session in [&client, &accepted] {
		assert_eq!(session.grants().grant(), None, "no AUTH, no grant");
	}

	client.cancel(0);
	accepted.cancel(0);
	server.cancel();
}

/// A replacement token joins the union once answered, leaves it when replaced, and a
/// refusal carries the peer's code. Each grant consumer follows the changes on its own.
#[tokio::test]
async fn auth_tokens_join_and_leave_the_union() {
	crate::ffi::start_host_clock();
	let version: moq_net::Version = "moq-lite-07".parse().unwrap();
	let mut config = moq_tokio::listen::Config::default();
	config.tcp.bind = Some("127.0.0.1:0".parse().unwrap());
	config.version = vec![version];
	let mut listener = config.init(Default::default()).unwrap().listen().await.unwrap();
	let addr = listener.tcp_local_addr().unwrap();

	let publish = |prefix: &str| {
		let mut grant = moq_net::auth::Grant::default();
		grant.publish = prefix.parse::<moq_net::Prefix>().unwrap().into();
		grant
	};
	let serving = tokio::spawn(async move {
		let mut request = listener.accept().await.expect("accept");
		let mut requests = request.requests();
		let session = request.ok().await.unwrap();
		let mut issued = Vec::new();
		while let Some(request) = requests.next().await {
			match request.token().as_ref() {
				b"" => issued.push(request.accept(publish("setup"))),
				b"extra" => issued.push(request.accept(publish("extra"))),
				_ => request.reject(moq_net::SessionError::Unauthorized, "unknown token"),
			}
		}
		drop((session, issued));
	});

	let client = MoqClient::new(MoqClientConfig {
		versions: vec!["moq-lite-07".into()],
		bind: Some("127.0.0.1:0".into()),
		mode: crate::session::MoqReconnectMode::Once,
		..Default::default()
	})
	.unwrap();
	let session = kio::clock::timeout(TIMEOUT, client.connect(format!("tcp://{addr}")))
		.await
		.expect("connect timed out")
		.unwrap();
	await_grant(&session, grant(&["setup"], &[])).await;
	// A second consumer watches on its own and starts from the grant it was made with.
	let watcher = session.grants();
	// The session was dialed without a credential, so the empty set is already answered.
	answered(&session).await.expect("no tokens to refuse");

	let tokens = session.tokens().unwrap();
	tokens.set(vec!["extra".into()]).unwrap();
	answered(&session).await.expect("the extra token was refused");
	// Prefixes are kept sorted.
	await_grant(&session, grant(&["extra", "setup"], &[])).await;
	let seen = kio::clock::timeout(TIMEOUT, watcher.changed())
		.await
		.expect("the second consumer sees the change")
		.unwrap();
	assert_eq!(seen, Some(grant(&["extra", "setup"], &[])));

	// A refused replacement still withdraws the token it replaces.
	tokens.set(vec!["bogus".into()]).unwrap();
	let refused = answered(&session).await.expect_err("refused");
	assert_protocol(
		&refused,
		crate::error::MoqErrorScope::Session,
		MoqProtocolKind::Unauthorized,
	);
	await_grant(&session, grant(&["setup"], &[])).await;

	session.cancel(0);
	kio::clock::timeout(TIMEOUT, serving)
		.await
		.expect("server ended")
		.unwrap();
}

/// A TCP server for one session on `version` whose test answers every non-empty token the
/// client presents, in band or on a request. Declines Solicit, so on moq-transport only
/// requests carry tokens.
async fn token_server(
	version: &str,
) -> (
	std::net::SocketAddr,
	tokio::sync::mpsc::UnboundedReceiver<moq_net::auth::Request>,
	tokio::task::JoinHandle<()>,
	tokio::sync::oneshot::Receiver<()>,
) {
	let version: moq_net::Version = version.parse().unwrap();
	let mut config = moq_tokio::server::Config::default();
	config.listen.tcp.bind = Some("127.0.0.1:0".parse().unwrap());
	config.listen.version = vec![version];
	config.decline_solicit = true;
	let mut listener = config.init().unwrap().listen().await.unwrap();
	let addr = listener.tcp_local_addr().unwrap();
	let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
	let (accepted_tx, accepted) = tokio::sync::oneshot::channel();
	let serving = tokio::spawn(async move {
		let mut request = listener.accept().await.expect("accept");
		let mut requests = request.requests();
		let (sink, _driver) = moq_net::origin::Producer::new(moq_net::origin::Config::default());
		let session = request.with_subscriber(sink).ok().await.unwrap();
		let _ = accepted_tx.send(());
		let mut setup = Vec::new();
		while let Some(request) = requests.next().await {
			if request.token().is_empty() {
				setup.push(request.accept(moq_net::auth::Grant::all()));
			} else if tx.send(request).is_err() {
				break;
			}
		}
		drop((session, setup));
	});
	(addr, rx, serving, accepted)
}

/// Dial `addr` once over TCP on `version`.
async fn token_client(addr: std::net::SocketAddr, version: &str) -> Arc<MoqSession> {
	crate::ffi::start_host_clock();
	let client = MoqClient::new(MoqClientConfig {
		versions: vec![version.into()],
		bind: Some("127.0.0.1:0".into()),
		mode: crate::session::MoqReconnectMode::Once,
		..Default::default()
	})
	.unwrap();
	kio::clock::timeout(TIMEOUT, client.connect(format!("tcp://{addr}")))
		.await
		.expect("connect timed out")
		.unwrap()
}

/// The next token the client presented.
async fn next_token(
	tokens: &mut tokio::sync::mpsc::UnboundedReceiver<moq_net::auth::Request>,
) -> moq_net::auth::Request {
	kio::clock::timeout(TIMEOUT, tokens.recv())
		.await
		.expect("no token presented")
		.expect("the server ended")
}

/// A refusal or revocation belongs only to the token the peer answered.
#[tokio::test]
async fn token_watch_follows_individual_verdicts() {
	use crate::auth::MoqTokenVerdict;

	let (addr, mut requests, serving, _) = token_server("moq-lite-07").await;
	let session = token_client(addr, "moq-lite-07").await;
	let tokens = session.tokens().unwrap();
	assert!(matches!(tokens.watch(String::new()), Err(MoqError::Config { .. })));
	let first = tokens.watch("first".into()).unwrap();
	let second = tokens.watch("second".into()).unwrap();
	let refused = tokens.watch("refused".into()).unwrap();
	let idle = tokens.watch("idle".into()).unwrap();
	let cancelled = tokens.watch("first".into()).unwrap();
	cancelled.cancel();
	assert!(matches!(cancelled.changed().await, Err(MoqError::Cancelled)));
	for watch in [&first, &refused, &idle] {
		assert!(matches!(watch.status().verdict, MoqTokenVerdict::Pending));
	}
	assert_eq!(first.status().grant, None);

	let mut configured = Vec::new();
	let mut issue = async |name: &str| {
		configured.push(name.to_owned());
		tokens.set(configured.clone()).unwrap();
		let request = next_token(&mut requests).await;
		assert_eq!(request.token().as_ref(), name.as_bytes());
		request
	};
	let mut limited = moq_net::auth::Grant::default();
	limited.publish = "one".parse::<moq_net::Prefix>().unwrap().into();
	let issued = issue("first").await.accept(limited);
	answered(&session).await.unwrap();
	assert_eq!(first.status().grant, Some(grant(&["one"], &[])));
	let granted = kio::clock::timeout(TIMEOUT, first.changed()).await.unwrap().unwrap();
	assert!(matches!(granted.verdict, MoqTokenVerdict::Granted));
	assert_eq!(granted.grant, Some(grant(&["one"], &[])));
	let _other = issue("second").await.accept(moq_net::auth::Grant::all());
	answered(&session).await.unwrap();
	// Start after the answer. The next call below must park instead of replaying the grant.
	assert_eq!(second.status().grant, Some(grant(&[""], &[""])));
	let granted = kio::clock::timeout(TIMEOUT, second.changed()).await.unwrap().unwrap();
	assert!(matches!(granted.verdict, MoqTokenVerdict::Granted));

	issue("refused").await.reject(moq_net::SessionError::Unauthorized, "no");
	let denied = kio::clock::timeout(TIMEOUT, refused.changed()).await.unwrap().unwrap();
	let MoqTokenVerdict::Refused { error } = denied.verdict else {
		panic!("expected refusal: {denied:?}");
	};
	assert_protocol(
		&error,
		crate::error::MoqErrorScope::Session,
		MoqProtocolKind::Unauthorized,
	);
	assert_eq!(denied.grant, None);
	assert_eq!(first.status().grant, Some(grant(&["one"], &[])));

	issued.revoke(moq_net::SessionError::Expired, "expired");
	// AUTH_ERROR removes the grant before the stream driver records its terminal verdict.
	let mut revoked = kio::clock::timeout(TIMEOUT, first.changed()).await.unwrap().unwrap();
	if matches!(revoked.verdict, MoqTokenVerdict::Granted) {
		assert_eq!(revoked.grant, None);
		revoked = kio::clock::timeout(TIMEOUT, first.changed()).await.unwrap().unwrap();
	}
	let MoqTokenVerdict::Refused { error } = revoked.verdict else {
		panic!("expected revocation: {revoked:?}");
	};
	assert_protocol(&error, crate::error::MoqErrorScope::Session, MoqProtocolKind::Expired);
	assert_eq!(revoked.grant, None);
	assert!(matches!(second.status().verdict, MoqTokenVerdict::Granted));

	let parked = spawn_parked({
		let second = second.clone();
		async move { second.changed().await }
	})
	.await;
	second.cancel();
	assert!(matches!(
		kio::clock::timeout(TIMEOUT, parked).await.unwrap().unwrap(),
		Err(MoqError::Cancelled)
	));
	assert!(matches!(second.changed().await, Err(MoqError::Cancelled)));
	assert_eq!(second.status().grant, Some(grant(&[""], &[""])));

	session.cancel(0);
	assert!(matches!(
		kio::clock::timeout(TIMEOUT, idle.changed()).await.unwrap(),
		Err(MoqError::Closed)
	));
	kio::clock::timeout(TIMEOUT, serving).await.unwrap().unwrap();
}

/// On moq-lite 07 a credential's answer is the peer's AUTH verdict, and cancelling one the
/// peer holds withdraws it and ends the wait.
#[tokio::test]
async fn a_credential_is_answered_over_auth_and_cancelled_while_held() {
	let (addr, mut tokens, serving, _) = token_server("moq-lite-07").await;
	let session = token_client(addr, "moq-lite-07").await;
	assert!(matches!(
		session.credential(String::new()),
		Err(MoqError::Config { .. })
	));

	let granted = session.credential("granted".into()).unwrap();
	let request = next_token(&mut tokens).await;
	assert_eq!(request.token().as_ref(), b"granted");
	let _issued = request.accept(moq_net::auth::Grant::all());
	kio::clock::timeout(TIMEOUT, granted.answered()).await.unwrap().unwrap();

	let refused = session.credential("refused".into()).unwrap();
	next_token(&mut tokens)
		.await
		.reject(moq_net::SessionError::Unauthorized, "no");
	let err = kio::clock::timeout(TIMEOUT, refused.answered())
		.await
		.unwrap()
		.expect_err("refused");
	assert_protocol(
		&err,
		crate::error::MoqErrorScope::Session,
		MoqProtocolKind::Unauthorized,
	);

	let held = session.credential("held".into()).unwrap();
	let request = next_token(&mut tokens).await;
	let waiting = tokio::spawn({
		let held = held.clone();
		async move { held.answered().await }
	});
	held.cancel();
	let result = kio::clock::timeout(TIMEOUT, waiting).await.unwrap().unwrap();
	assert!(matches!(result, Err(MoqError::Cancelled)), "{result:?}");
	kio::clock::timeout(TIMEOUT, request.closed())
		.await
		.expect("cancelling withdraws the token");
	let route = session
		.publish()
		.route(
			"room/x".into(),
			MoqRouteOptions {
				hidden: true,
				..Default::default()
			},
		)
		.unwrap();
	assert!(matches!(route.set_auth(Some(held.clone())), Err(MoqError::Cancelled)));

	session.cancel(0);
	kio::clock::timeout(TIMEOUT, serving)
		.await
		.expect("server ended")
		.unwrap();
}

/// On moq-lite before 07 nothing can carry a credential.
#[tokio::test]
async fn a_credential_without_auth_is_unsupported() {
	let (addr, _tokens, serving, accepted) = token_server("moq-lite-06").await;
	let session = token_client(addr, "moq-lite-06").await;
	// The verdict is local and the client's Connected precedes its SETUP reaching the server,
	// so wait for the server's accept: cancelling earlier leaves it waiting to accept.
	kio::clock::timeout(TIMEOUT, accepted)
		.await
		.expect("server accepted")
		.unwrap();
	let credential = session.credential("token".into()).unwrap();
	let err = kio::clock::timeout(TIMEOUT, credential.answered())
		.await
		.unwrap()
		.expect_err("unsupported");
	assert!(matches!(err, MoqError::Unsupported), "{err:?}");
	session.cancel(0);
	kio::clock::timeout(TIMEOUT, serving)
		.await
		.expect("server ended")
		.unwrap();
}

/// On moq-transport a route's and a claim's credentials ride their announcements, and
/// swapping one renews the request, withdrawing the old token.
#[tokio::test]
async fn route_and_claim_credentials_ride_the_moq_transport_announce() {
	let (addr, mut tokens, serving, _) = token_server("moq-transport-18").await;
	let session = token_client(addr, "moq-transport-18").await;
	let hidden = || MoqRouteOptions {
		hidden: true,
		..Default::default()
	};

	let first = session.credential("first".into()).unwrap();
	kio::clock::timeout(TIMEOUT, first.answered()).await.unwrap().unwrap();
	let route = session.publish().route("room/x".into(), hidden()).unwrap();
	route.set_auth(Some(first.clone())).unwrap();
	first.cancel();
	route.announce().unwrap();
	let presented = next_token(&mut tokens).await;
	assert_eq!(
		presented.token().as_ref(),
		b"first",
		"the route keeps its own reference"
	);
	let presented = presented.accept(moq_net::auth::Grant::all());

	let second = session.credential("second".into()).unwrap();
	route.set_auth(Some(second)).unwrap();
	let renewed = next_token(&mut tokens).await;
	assert_eq!(renewed.token().as_ref(), b"second");
	let _renewed = renewed.accept(moq_net::auth::Grant::all());
	kio::clock::timeout(TIMEOUT, presented.closed())
		.await
		.expect("the old token is withdrawn");

	let claimed = session.credential("claimed".into()).unwrap();
	let claim = session.publish().claim("live".into(), hidden()).unwrap();
	claim.set_auth(Some(claimed)).unwrap();
	claim.announce().unwrap();
	let presented = next_token(&mut tokens).await;
	assert_eq!(presented.token().as_ref(), b"claimed");
	let presented = presented.accept(moq_net::auth::Grant::all());
	claim.set_auth(None).unwrap();
	kio::clock::timeout(TIMEOUT, presented.closed())
		.await
		.expect("None announces under the session's scope");

	route.cancel();
	claim.cancel();
	session.cancel(0);
	kio::clock::timeout(TIMEOUT, serving)
		.await
		.expect("server ended")
		.unwrap();
}

use super::*;
use crate::{
	Algorithm, Bytes, Claims, Client, Error, KeyError, KeyOperation, Peer, SigningKey, Transport, lease::Reason,
};
use moq_net::Prefixes;
use tracing::Instrument;

fn prefixes(texts: &[&str]) -> Prefixes {
	texts.iter().map(|text| text.parse().unwrap()).collect()
}

fn rules(publish: &[&str], subscribe: &[&str]) -> Permissions {
	Permissions::new(prefixes(publish), prefixes(subscribe))
}

fn request(path: &str) -> Request {
	let mut request = Request::new("relay-1", Transport::Quic, path);
	request.remote = Some("203.0.113.9:4433".parse().unwrap());
	request
}

#[tokio::test(start_paused = true)]
#[tracing_test::traced_test]
async fn refusal_fields_are_escaped_and_credentials_are_redacted() {
	let secret = "credential-that-must-not-be-logged";
	let mut facts = with_token(request("/room\nforged-record\r\x1b[31m"), secret);
	facts.id = "id\nforged-id".into();
	facts.token = Some(Token {
		kind: Token::OUT_OF_BAND,
		value: secret.as_bytes().to_vec(),
	});
	tracing::trace!(request = ?facts, "admission diagnostics");
	let response = handle(State(Server::new(Policy::default()).unwrap()), Json(facts)).await;
	assert_eq!(response.status(), StatusCode::FORBIDDEN);
	logs_assert(|lines| match lines.iter().find(|line| line.contains("refused")) {
		Some(line) if line.contains(" INFO ") && line.contains("NoKeys") => Ok(()),
		line => Err(format!("expected the refusal at INFO: {line:?}")),
	});
	assert!(!logs_contain(secret));
	let decimal = format!("{:?}", secret.as_bytes());
	assert!(!logs_contain(&decimal[1..decimal.len() - 1]));
	assert!(!logs_contain("\nforged-record"));
	assert!(!logs_contain("\nforged-id"));

	let (dir, key) = key_dir();
	let root = "root\nforged-root\r\x1b[31m";
	let jwt = sign(&key, root, &[""], &[], None);
	let policy = keyed(&dir);
	let response = handle(
		State(Server::new(policy).unwrap()),
		Json(with_token(request("/elsewhere"), &jwt)),
	)
	.await;
	assert_eq!(response.status(), StatusCode::FORBIDDEN);
	assert!(logs_contain("RootMismatch"));
	assert!(!logs_contain(&jwt));
	assert!(!logs_contain("\nforged-root"));
	for err in [
		Denial::RootMismatch {
			root: root.into(),
			path: "path\nforged-path".into(),
		}
		.to_string(),
		Denial::NoAccess {
			root: None,
			path: "path\nforged-path".into(),
		}
		.to_string(),
		crate::Error::RootMismatch("path\nforged-path".into()).to_string(),
		crate::Error::NoAccess("path\nforged-path".into()).to_string(),
	] {
		assert!(!err.contains('\n'));
	}
}

fn with_token(mut request: Request, jwt: &str) -> Request {
	request.query = Some(format!("jwt={jwt}"));
	request
}

fn with_peer(mut request: Request, expires: Option<kio::clock::Wall>) -> Request {
	request.tls = Some(Peer {
		name: "edge0".into(),
		fingerprint: "ab".repeat(32),
		chain: vec!["ab".repeat(32)],
		expires,
		issuer: "CN=cluster".into(),
		serial: None,
	});
	request
}

/// A certificate session whose leaf is `leaf`, issued under each of `ancestors` in turn.
fn with_chain(mut request: Request, leaf: &str, ancestors: &[&str]) -> Request {
	let chain: Vec<String> = std::iter::once(leaf)
		.chain(ancestors.iter().copied())
		.map(fingerprint)
		.collect();
	request.tls = Some(Peer {
		name: "affiliate".into(),
		fingerprint: chain[0].clone(),
		chain,
		expires: None,
		issuer: "CN=affiliates".into(),
		serial: None,
	});
	request
}

/// A distinct fingerprint per name of up to 32 bytes: its bytes in hex, zero padded.
fn fingerprint(name: &str) -> String {
	let hex: String = name.bytes().map(|byte| format!("{byte:02x}")).collect();
	format!("{hex:0<64}")
}

fn cert_rule(publish: &[&str], subscribe: &[&str]) -> CertRule {
	CertRule {
		publish: Some(prefixes(publish).into()),
		subscribe: Some(prefixes(subscribe).into()),
		..Default::default()
	}
}

fn rule(publish: &[&str], subscribe: &[&str]) -> Rule {
	Rule::Grant(cert_rule(publish, subscribe))
}

fn certificates(rules: impl IntoIterator<Item = (&'static str, Rule)>) -> BTreeMap<Fingerprint, Rule> {
	rules
		.into_iter()
		.map(|(name, rule)| (fingerprint(name).parse().unwrap(), rule))
		.collect()
}

#[test]
fn certificate_rule_toml_rejects_contradictory_revocation() {
	for body in ["revoked = true\npublish = [\"room\"]", "revoked = false"] {
		assert!(
			toml::from_str::<Rule>(body).is_err(),
			"accepted contradictory rule: {body}"
		);
	}
	assert!(matches!(
		toml::from_str::<Rule>("revoked = true").unwrap(),
		Rule::Revoked
	));
}

/// A key on disk under its kid, the way `--key-dir` reads it.
fn key_dir() -> (tempfile::TempDir, SigningKey) {
	let dir = tempfile::tempdir().unwrap();
	let key = hs256("kid1");
	key.to_file(dir.path().join("kid1.jwk")).unwrap();
	(dir, key)
}

fn hs256(kid: &str) -> SigningKey {
	SigningKey::generate(Algorithm::HS256, Some(KeyId::decode(kid).unwrap())).unwrap()
}

/// A policy admitting tokens signed by the keys in `dir`.
fn keyed(dir: &tempfile::TempDir) -> Policy {
	Policy {
		keys: Some(Keys::Dir(dir.path().into())),
		..Default::default()
	}
}

fn sign(
	key: &SigningKey,
	root: &str,
	publish: &[&str],
	subscribe: &[&str],
	expires: Option<kio::clock::Wall>,
) -> String {
	let claims = Claims::default()
		.with_root(root)
		.with_publish(prefixes(publish))
		.with_subscribe(prefixes(subscribe))
		.with_expires(expires);
	key.sign(&claims).unwrap()
}

/// The server behind a client, with a signal for each `end` it has handled.
async fn serve(policy: Policy) -> (Client, Arc<tokio::sync::Notify>) {
	let server = Server::new(policy).unwrap();
	let ended = Arc::new(tokio::sync::Notify::new());
	let router = Router::new()
		.route(
			"/",
			post({
				let ended = ended.clone();
				move |state: State<Server>, Json(request): Json<Request>| async move {
					let is_end = matches!(request.event, Event::End { .. });
					let response = handle(state, Json(request)).await;
					if is_end {
						ended.notify_one();
					}
					response
				}
			}),
		)
		.with_state(server);
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let url = format!("http://{}/", listener.local_addr().unwrap());
	tokio::spawn(async move { axum::serve(listener, router).await });
	(Client::new(url.parse().unwrap(), None).unwrap(), ended)
}

#[tokio::test(start_paused = true)]
async fn a_token_is_its_own_grant() {
	let (dir, key) = key_dir();
	let policy = Policy {
		tier: Some("gold".into()),
		..keyed(&dir)
	};
	// `exp` is whole seconds on the wire.
	let secs = kio::clock::wall()
		.checked_duration_since(kio::clock::Wall::UNIX_EPOCH)
		.unwrap()
		.as_secs()
		+ 600;
	let exp = kio::clock::Wall::UNIX_EPOCH + Duration::from_secs(secs);
	let jwt = sign(&key, "demo/room", &["alice"], &[""], Some(exp));

	let grant = policy.decide(&with_token(request("/demo/room/"), &jwt)).await.unwrap();
	assert_eq!(grant.publish.path, prefixes(&["alice"]));
	assert_eq!(grant.subscribe.path, prefixes(&[""]));
	assert_eq!(grant.expires, Some(exp));
	assert_eq!(grant.revalidate, None);
	assert_eq!(grant.tier.as_deref(), Some("gold"));
	assert_eq!(grant.root, None);
}

/// Every way in grants `push` and `listen` at the dialed path, and neither implies another verb.
#[tokio::test(start_paused = true)]
async fn push_and_listen_reach_the_grant() {
	let (dir, key) = key_dir();
	let pushes = |push: &[&str], listen: &[&str]| {
		Permissions::default()
			.with_push(prefixes(push))
			.with_listen(prefixes(listen))
	};
	let policy = Policy {
		public: pushes(&["inbox"], &[]),
		mtls: pushes(&["inbox"], &["inbox/shared"]),
		certificates: certificates([(
			"collector",
			Rule::Grant(CertRule {
				push: Some(Prefixes::new()),
				listen: Some(prefixes(&["inbox/own"])),
				..Default::default()
			}),
		)]),
		..keyed(&dir)
	};
	let token = |claims: Claims| {
		let jwt = key.sign(&claims.with_root("inbox")).unwrap();
		with_token(request("/inbox"), &jwt)
	};
	for (request, push, listen) in [
		(request("/inbox"), &[""][..], &[][..]),
		(with_chain(request("/inbox"), "bob", &[]), &[""], &["shared"]),
		(with_chain(request("/inbox"), "collector", &[]), &[], &["own"]),
		(token(Claims::default().with_push(prefixes(&["a"]))), &["a"], &[]),
		(token(Claims::default().with_listen(prefixes(&["b"]))), &[], &["b"]),
	] {
		let grant = policy.decide(&request).await.unwrap();
		let mut expected = Grant::default();
		(expected.push, expected.listen) = (prefixes(push), prefixes(listen));
		assert_eq!(grant, expected);
		grant.validate().unwrap();
	}
	assert!(matches!(
		policy.decide(&request("/other")).await,
		Err(Denial::NoAccess { .. })
	));
}

/// The relay reads the challenge as an outage, and this server's log names the wrong secret.
#[tokio::test]
#[tracing_test::traced_test]
async fn a_wrong_secret_warns_without_logging_it() {
	let server = Server::new(Policy::default())
		.unwrap()
		.with_secret("the-right-secret")
		.unwrap();
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let addr = listener.local_addr().unwrap();
	tokio::spawn(async move { axum::serve(listener, server.router()).await }.in_current_span());

	for (userinfo, presented) in [("", false), ("relay:the-wrong-secret@", true)] {
		let client = Client::new(format!("http://{userinfo}{addr}/").parse().unwrap(), None).unwrap();
		let err = client
			.connect(with_token(request("/demo"), "the-token"))
			.await
			.unwrap_err();
		assert!(matches!(err, crate::Error::Unavailable(_)), "{err}");
		logs_assert(|lines| {
			let mut warnings = lines
				.iter()
				.filter(|line| line.contains(" WARN ") && line.contains("listen secret mismatch"));
			match warnings.next_back() {
				Some(line) if line.contains(&format!("presented={presented}")) => Ok(()),
				line => Err(format!("expected a warning with presented={presented}: {line:?}")),
			}
		});
	}
	use base64::Engine;
	let encoded = base64::engine::general_purpose::STANDARD.encode("relay:the-wrong-secret");
	for credential in ["the-right-secret", "the-wrong-secret", "the-token", &encoded] {
		assert!(!logs_contain(credential), "logged {credential}");
	}
}

#[tokio::test]
async fn the_secret_guards_the_route() {
	let server = Server::new(Policy {
		public: rules(&[""], &[]),
		..Default::default()
	})
	.unwrap()
	.with_secret("hunter2:x")
	.unwrap();
	assert!(matches!(server.clone().with_secret(""), Err(crate::Error::EmptySecret)));
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let addr = listener.local_addr().unwrap();
	tokio::spawn(async move { axum::serve(listener, server.router()).await });

	let http = reqwest::Client::builder()
		.use_preconfigured_tls(crate::crypto::tls().unwrap())
		.build()
		.unwrap();
	for (userinfo, admitted) in [
		("", false),
		("relay:wrong@", false),
		("hunter2:x@", false),
		("relay:hunter2%3Ax@", true),
		(":hunter2%3Ax@", true),
	] {
		let response = http
			.post(format!("http://{userinfo}{addr}/"))
			.json(&request("/demo"))
			.send()
			.await
			.unwrap();
		assert_eq!(response.status() == StatusCode::UNAUTHORIZED, !admitted, "{userinfo}");
		let challenge = response.headers().get(reqwest::header::WWW_AUTHENTICATE);
		assert_eq!(
			challenge.map(|value| value.as_bytes()),
			(!admitted).then_some(&b"Basic"[..]),
			"{userinfo}"
		);
	}

	// The relay's client sends the secret from its URL's userinfo.
	let client = Client::new(format!("http://relay:hunter2%3Ax@{addr}/").parse().unwrap(), None).unwrap();
	client.connect(request("/demo")).await.unwrap();
	let client = Client::new(format!("http://{addr}/").parse().unwrap(), None).unwrap();
	client.connect(request("/demo")).await.unwrap_err();

	// The scheme matches case-insensitively.
	use base64::Engine;
	let credentials = base64::engine::general_purpose::STANDARD.encode("relay:hunter2:x");
	for scheme in ["basic", "BASIC", "Basic", "Bearer"] {
		let status = http
			.post(format!("http://{addr}/"))
			.json(&request("/demo"))
			.header(reqwest::header::AUTHORIZATION, format!("{scheme} {credentials}"))
			.send()
			.await
			.unwrap()
			.status();
		assert_eq!(status == StatusCode::UNAUTHORIZED, scheme == "Bearer", "{scheme}");
	}
}

#[tokio::test(start_paused = true)]
async fn a_token_is_authorized_at_the_dialed_path() {
	let (dir, key) = key_dir();
	let policy = keyed(&dir);
	let jwt = sign(&key, "demo", &["alice"], &[""], None);
	let grant = policy.decide(&with_token(request("/demo/alice"), &jwt)).await.unwrap();
	assert_eq!(grant.publish.path, prefixes(&[""]));
	assert_eq!(grant.subscribe.path, prefixes(&[""]));

	let err = policy.decide(&with_token(request("/other"), &jwt)).await.unwrap_err();
	assert!(matches!(err, Denial::RootMismatch { .. }), "{err}");

	let jwt = sign(&key, "", &[], &["demo"], None);
	let err = policy.decide(&with_token(request("/other"), &jwt)).await.unwrap_err();
	assert!(matches!(err, Denial::NoAccess { .. }), "{err}");
}

/// A key file is parsed once and re-read only when it changes, so rotating it still
/// takes effect without a restart.
#[tokio::test(start_paused = true)]
async fn a_key_file_is_cached_until_it_changes() {
	let (dir, key) = key_dir();
	let path = dir.path().join("kid1.jwk");
	let policy = keyed(&dir);
	let old = with_token(request("/demo"), &sign(&key, "demo", &[""], &[], None));
	policy.decide(&old).await.unwrap();

	// Rewritten at the same size and modification time, the cached key still answers.
	let before = std::fs::metadata(&path).unwrap();
	let rotated = hs256("kid1");
	rotated.to_file(&path).unwrap();
	let file = std::fs::File::options().write(true).open(&path).unwrap();
	assert_eq!(file.metadata().unwrap().len(), before.len());
	file.set_modified(before.modified().unwrap()).unwrap();
	policy.decide(&old).await.unwrap();

	// A new modification time reads the rotated key.
	file.set_modified(before.modified().unwrap() + Duration::from_secs(1))
		.unwrap();
	assert!(matches!(policy.decide(&old).await, Err(Denial::InvalidToken(_))));
	let new = with_token(request("/demo"), &sign(&rotated, "demo", &[""], &[], None));
	policy.decide(&new).await.unwrap();

	// A removed file forgets its key.
	std::fs::remove_file(&path).unwrap();
	assert_eq!(policy.decide(&new).await.unwrap_err(), Denial::UnknownKey);
}

fn with_setup_token(mut request: Request, kind: u64, value: &str) -> Request {
	request.token = Some(Token {
		kind,
		value: value.as_bytes().to_vec(),
	});
	request
}

/// An attachment is its `token` alone: the dialed query's `jwt` is the connection's, so
/// it neither conflicts with the token nor stands in for a missing one.
#[tokio::test(start_paused = true)]
async fn an_attached_credential_is_read_from_its_token() {
	let (dir, key) = key_dir();
	let server = Server::new(keyed(&dir)).unwrap();
	// The connection dialed with a credential that has since expired.
	let expired = Some(kio::clock::Wall::UNIX_EPOCH + Duration::from_secs(1));
	let dialed = sign(&key, "demo", &[""], &[], expired);
	let attached = sign(&key, "demo", &[], &[""], None);
	let mut attach = with_setup_token(with_token(request("/demo"), &dialed), Token::OUT_OF_BAND, &attached);
	attach.event = Event::Attach {
		auth: "attachment".into(),
	};
	let grant = server.answer(&attach).await.unwrap().unwrap();
	assert_eq!(grant.subscribe.path, prefixes(&[""]));
	assert!(
		grant.publish.path.is_empty(),
		"the dialed query's grant leaked into the attachment"
	);

	// Its revalidation reads the same token, not the expired query.
	let mut revalidate = attach.clone();
	revalidate.event = Event::Revalidate {
		auth: Some("attachment".into()),
	};
	assert!(server.answer(&revalidate).await.is_ok());

	// An attachment with no token is refused, never decided anonymously or on a `jwt` in the
	// query, even one that would verify.
	let mut bare = attach.clone();
	bare.token = None;
	for query in [None, Some(format!("jwt={attached}"))] {
		bare.query = query;
		for event in [attach.event.clone(), revalidate.event.clone()] {
			bare.event = event;
			assert!(matches!(
				server.answer(&bare).await.unwrap_err(),
				Denial::MalformedToken(_)
			));
		}
	}
}

/// Two `jwt` parameters would leave the server guessing which one the client meant.
#[tokio::test(start_paused = true)]
async fn a_duplicate_jwt_is_refused() {
	let (dir, key) = key_dir();
	let policy = Policy {
		public: rules(&[""], &[""]),
		..keyed(&dir)
	};
	let jwt = sign(&key, "demo", &[""], &[], None);

	let mut request = request("/demo");
	request.query = Some(format!("a=1&jwt={jwt}"));
	assert_eq!(query_jwt(&request).unwrap().as_deref(), Some(jwt.as_str()));
	assert!(policy.decide(&request).await.is_ok());

	// Even the same token twice, an empty second one, or an escaped key.
	for query in [
		format!("jwt={jwt}&jwt={jwt}"),
		format!("jwt={jwt}&jwt="),
		format!("jwt=&jwt={jwt}"),
		format!("jwt={jwt}&j%77t=stale"),
	] {
		request.query = Some(query);
		assert_eq!(policy.decide(&request).await.unwrap_err(), Denial::DuplicateJwt);
	}

	// An empty one alone is no token, so the session is anonymous.
	request.query = Some("jwt=&b=2".into());
	assert_eq!(query_jwt(&request).unwrap(), None);
	assert!(policy.decide(&request).await.is_ok());

	// The value is percent-decoded once.
	request.query = Some(format!("jwt={}", jwt.replace('.', "%2E")));
	assert_eq!(query_jwt(&request).unwrap().as_deref(), Some(jwt.as_str()));
}

#[tokio::test(start_paused = true)]
async fn a_certificate_is_a_fact_and_admits_only_what_is_granted() {
	let none = Policy::default();
	assert_eq!(
		none.decide(&with_peer(request("/"), None)).await.unwrap_err(),
		Denial::NoMtlsGrant
	);

	let policy = Policy {
		mtls: rules(&[""], &[""]),
		..Default::default()
	};
	let not_after = kio::clock::wall() + Duration::from_secs(86400 * 30);
	let grant = policy.decide(&with_peer(request("/"), Some(not_after))).await.unwrap();
	assert_eq!(grant.publish.path, prefixes(&[""]));
	assert_eq!(grant.expires, Some(not_after));

	// A certificate without a bound gets none by default, like 0.14.
	let grant = policy.decide(&with_peer(request("/"), None)).await.unwrap();
	assert_eq!(grant.expires, None);
	// A certificate is a client unless the policy says it is a relay.
	assert_eq!(grant.link, None);

	// The certificate does not stand in for a public grant.
	assert_eq!(policy.decide(&request("/")).await.unwrap_err(), Denial::NoPublicGrant);
}

/// A rule scopes a leaf, or every leaf under an intermediate; the one nearest the
/// leaf wins, and a certificate no rule names falls back to the shared grant.
#[tokio::test]
async fn certificate_rules_scope_by_the_nearest_named_certificate() {
	let policy = Policy {
		mtls: rules(&["shared"], &[]),
		mtls_link: Some(Link::Peer),
		tier: Some("base".into()),
		certificates: certificates([
			(
				"affiliate-ca",
				Rule::Grant(CertRule {
					tier: Some("affiliate".into()),
					link: Some(RuleLink::None),
					publish: Some(
						Access::new(prefixes(&["affiliate"])).with_rate(crate::Rate::from_bps(1_000_000).unwrap()),
					),
					..cert_rule(&[], &["affiliate"])
				}),
			),
			(
				"vip",
				Rule::Grant(CertRule {
					subscribe: Some(prefixes(&[""]).into()),
					..Default::default()
				}),
			),
		]),
		..Default::default()
	};

	// An intermediate rule covers a leaf issued under it, replacing the shared patterns.
	let grant = policy
		.decide(&with_chain(request("/"), "alice", &["affiliate-ca", "root"]))
		.await
		.unwrap();
	assert_eq!(grant.publish.path, prefixes(&["affiliate"]));
	assert_eq!(grant.subscribe.path, prefixes(&["affiliate"]));
	assert_eq!(grant.tier.as_deref(), Some("affiliate"));
	assert_eq!(grant.publish.rate, crate::Rate::from_bps(1_000_000).ok());
	assert_eq!(grant.link, None, "the rule drops the shared link role");

	// A leaf rule beats its intermediate's, and what it omits inherits the server-wide
	// values, not the intermediate rule's.
	let grant = policy
		.decide(&with_chain(request("/"), "vip", &["affiliate-ca", "root"]))
		.await
		.unwrap();
	assert_eq!(grant.publish.path, prefixes(&["shared"]));
	assert_eq!(grant.subscribe.path, prefixes(&[""]));
	assert_eq!(grant.tier.as_deref(), Some("base"));
	assert_eq!(grant.publish.rate, None);
	assert_eq!(grant.link, Some(Link::Peer));

	// No rule names the chain: the shared grant.
	let grant = policy
		.decide(&with_chain(request("/"), "bob", &["other-ca"]))
		.await
		.unwrap();
	assert_eq!(grant.publish.path, prefixes(&["shared"]));
	assert!(grant.subscribe.path.is_empty());

	// A relay that predates the chain reports only the leaf, which a leaf rule matches.
	let mut legacy = with_chain(request("/"), "vip", &[]);
	legacy.tls.as_mut().unwrap().chain.clear();
	let grant = policy.decide(&legacy).await.unwrap();
	assert_eq!(grant.subscribe.path, prefixes(&[""]));

	// A rule that grants nothing refuses, even where the shared grant would admit.
	let revoked = Policy {
		certificates: certificates([("affiliate-ca", rule(&[], &[]))]),
		..policy.clone()
	};
	assert_eq!(
		revoked
			.decide(&with_chain(request("/"), "alice", &["affiliate-ca"]))
			.await
			.unwrap_err(),
		Denial::NoMtlsGrant
	);

	let mut malformed = with_chain(request("/"), "alice", &[]);
	malformed.tls.as_mut().unwrap().chain.push("not hex".into());
	assert_eq!(policy.decide(&malformed).await.unwrap_err(), Denial::MalformedChain);
}

#[tokio::test]
async fn certificate_revocation_is_fail_closed_across_the_chain() {
	let mut mtls = rules(&["publish"], &["subscribe"]);
	mtls = mtls.with_push(prefixes(&["push"])).with_listen(prefixes(&["listen"]));

	let leaf = with_chain(request("/"), "leaf", &[]);
	let policy = Policy {
		mtls,
		mtls_link: Some(Link::Peer),
		certificates: certificates([("leaf", Rule::revoked())]),
		..Default::default()
	};
	let response = handle(State(Server::new(policy.clone()).unwrap()), Json(leaf.clone())).await;
	assert_eq!(response.status(), StatusCode::FORBIDDEN);
	assert_eq!(policy.decide(&leaf).await.unwrap_err(), Denial::Revoked);

	for revoked in ["intermediate", "root"] {
		let policy = Policy {
			mtls: rules(&["shared"], &["shared"]),
			certificates: certificates([
				(
					"leaf",
					Rule::Grant(CertRule {
						publish: Some(prefixes(&["affiliate"]).into()),
						..Default::default()
					}),
				),
				(revoked, Rule::revoked()),
			]),
			..Default::default()
		};
		let session = with_chain(request("/"), "leaf", &["intermediate", "root"]);
		assert_eq!(policy.decide(&session).await.unwrap_err(), Denial::Revoked, "{revoked}");
	}
}

#[tokio::test]
async fn an_expired_certificate_has_no_token_root() {
	let _clock = kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	let expired = with_peer(request("/"), Some(kio::clock::wall()));
	let denial = Policy::default().decide(&expired).await.unwrap_err();
	assert_eq!(denial, Denial::Expired { root: None });
	let refusal = denial.body(None);
	assert_eq!(refusal.reason, crate::refusal::Reason::Expired);
	assert_eq!(refusal.root, None);
}

#[tokio::test]
async fn an_expired_certificate_is_rejected_before_remote_limit_accounting() {
	let _clock = kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	let server = Server::new(Policy {
		mtls: rules(&[""], &[]),
		limits: Limits {
			token: None,
			remote: Some(1),
		},
		revalidate: Some(Duration::from_secs(60)),
		expires: Some(Duration::from_secs(3600)),
		..Default::default()
	})
	.unwrap();
	let expired = with_peer(request("/"), Some(kio::clock::wall() - Duration::from_secs(1)));
	let response = handle(State(server.clone()), Json(expired)).await;
	assert_eq!(response.status(), StatusCode::FORBIDDEN);
	let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
	assert_eq!(body, r#"{"reason":"expired"}"#);
	let valid = with_peer(request("/"), Some(kio::clock::wall() + Duration::from_secs(60)));
	assert!(server.answer(&valid).await.unwrap().is_some());
}

#[tokio::test]
async fn an_expired_jwt_keeps_its_root_in_the_http_refusal() {
	let _clock = kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	let (dir, key) = key_dir();
	let server = Server::new(keyed(&dir)).unwrap();
	let past = Some(kio::clock::wall() - Duration::from_secs(1));
	for (root, expected) in [
		("tenant", r#"{"reason":"expired","root":"tenant"}"#),
		("", r#"{"reason":"expired","root":""}"#),
	] {
		let jwt = sign(&key, root, &[""], &[], past);
		let response = handle(State(server.clone()), Json(with_token(request("/"), &jwt))).await;
		assert_eq!(response.status(), StatusCode::FORBIDDEN);
		let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
		assert_eq!(body, expected);
	}
}

#[tokio::test]
async fn an_invalid_key_update_keeps_the_active_policy_and_cache() {
	let _clock = kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	let (dir, key) = key_dir();
	let server = Server::new(keyed(&dir)).unwrap();
	let jwt = sign(&key, "demo", &[""], &[], None);
	let request = with_token(request("/demo"), &jwt);
	assert!(server.answer(&request).await.unwrap().is_some());
	let missing = dir.path().join("missing.jwk");
	assert!(
		server
			.update(Policy {
				keys: Some(Keys::File(missing)),
				..Default::default()
			})
			.is_err()
	);
	assert!(server.answer(&request).await.unwrap().is_some());
}

/// An update narrows or revokes a live session at its next re-check, and one the
/// server would refuse leaves the current policy answering.
#[tokio::test]
async fn an_update_applies_at_the_next_recheck_and_a_bad_one_is_refused() {
	let provisioned = Policy {
		certificates: certificates([("alice", rule(&[""], &[""]))]),
		..Default::default()
	};
	let server = Server::new(provisioned.clone()).unwrap();
	let mut session = with_chain(request("/"), "alice", &["ca"]);
	assert_eq!(
		server.answer(&session).await.unwrap().unwrap().publish.path,
		prefixes(&[""])
	);

	session.event = Event::Revalidate { auth: None };
	server
		.update(Policy {
			certificates: certificates([("alice", rule(&["alice"], &[]))]),
			..Default::default()
		})
		.unwrap();
	assert_eq!(
		server.answer(&session).await.unwrap().unwrap().publish.path,
		prefixes(&["alice"])
	);

	let invalid = Policy {
		certificates: certificates([(
			"alice",
			Rule::Grant(CertRule {
				tier: Some("not a tier!".into()),
				publish: Some(prefixes(&[""]).into()),
				subscribe: Some(prefixes(&[""]).into()),
				..Default::default()
			}),
		)]),
		..Default::default()
	};
	assert!(server.update(invalid).is_err());
	assert_eq!(
		server.answer(&session).await.unwrap().unwrap().publish.path,
		prefixes(&["alice"])
	);

	server.update(Policy::default()).unwrap();
	assert_eq!(server.answer(&session).await.unwrap_err(), Denial::NoMtlsGrant);
}

#[test]
fn a_refusal_names_a_legacy_root_as_it_matched() {
	let body = Denial::Expired {
		root: Some("/rooms/123/".into()),
	}
	.body(None);
	let parsed: crate::Refusal = serde_json::from_str(&serde_json::to_string(&body).unwrap()).unwrap();
	assert_eq!(parsed.reason, crate::refusal::Reason::Expired);
	assert_eq!(parsed.root.as_deref(), Some("rooms/123"));
}

#[test]
fn a_session_limit_is_refused_as_limit() {
	for root in [None, Some("tenant")] {
		let root = root.map(str::to_owned);
		for denial in [
			Denial::TokenLimit { root: root.clone() },
			Denial::RemoteLimit { root: root.clone() },
		] {
			let mut expected = serde_json::json!({"reason": "limit", "tier": "edge"});
			if let Some(root) = &root {
				expected["root"] = root.as_str().into();
			}
			let body = serde_json::to_value(denial.body(Some("edge".into()))).unwrap();
			assert_eq!(body, expected, "{denial}");
		}
	}
}

#[test]
fn fingerprints_are_64_hex_digits() {
	let text = "AB".repeat(32);
	let parsed: Fingerprint = text.parse().unwrap();
	assert_eq!(parsed.to_string(), "ab".repeat(32));
	for bad in [
		"ab".repeat(31),
		"ab".repeat(33),
		"zz".repeat(32),
		"é".repeat(32),
		"+1".repeat(32),
	] {
		assert!(bad.parse::<Fingerprint>().is_err(), "{bad}");
	}
}

/// A certificate would override a JWT meant to narrow it, and a JWT would narrow or
/// refuse a peer by accident, so presenting both is refused, even with a bad JWT.
#[tokio::test(start_paused = true)]
async fn a_jwt_and_a_certificate_together_are_refused() {
	let (dir, key) = key_dir();
	let policy = Policy {
		mtls: rules(&[""], &[""]),
		..keyed(&dir)
	};
	let jwt = sign(&key, "demo", &[""], &[], None);
	for request in [
		with_peer(with_token(request("/demo"), &jwt), None),
		with_peer(with_token(request("/demo"), "garbage"), None),
		with_peer(with_setup_token(request("/demo"), Token::OUT_OF_BAND, &jwt), None),
	] {
		assert_eq!(policy.decide(&request).await.unwrap_err(), Denial::TokenAndCertificate);
	}
	assert!(policy.decide(&with_peer(request("/demo"), None)).await.is_ok());
	assert!(policy.decide(&with_token(request("/demo"), &jwt)).await.is_ok());
}

#[tokio::test]
async fn anonymous_gets_the_public_rules() {
	let policy = Policy {
		public: rules(&[], &["anon"]),
		..Default::default()
	};
	let grant = policy.decide(&request("/")).await.unwrap();
	assert_eq!(grant.subscribe.path, prefixes(&["anon"]));
	assert!(grant.publish.path.is_empty());
	// Never re-checked or closed by default, like 0.14.
	assert_eq!(grant.expires, None);
	assert_eq!(grant.revalidate, None);
}

/// The rules are rooted at `/`, not at the dialed path: `anon` scopes a session
/// dialed anywhere to `anon/`, and refuses one dialed outside it. The empty prefix
/// reads the same either way, which is how rooting them at the dialed path went
/// unnoticed.
#[tokio::test]
async fn public_and_mtls_rules_are_rooted_at_slash() {
	let policy = Policy {
		public: rules(&["anon"], &["anon", "lobby/chat"]),
		mtls: rules(&["origin"], &["origin"]),
		..Default::default()
	};

	for (path, publish, subscribe) in [
		("/", &["anon"][..], &["anon", "lobby/chat"][..]),
		("/anon", &[""], &[""]),
		("/anon/room", &[""], &[""]),
		("/lobby", &[], &["chat"]),
	] {
		let grant = policy.decide(&request(path)).await.unwrap();
		assert_eq!(grant.publish.path, prefixes(publish), "{path}");
		assert_eq!(grant.subscribe.path, prefixes(subscribe), "{path}");
		assert_eq!(grant.root, None, "{path}");
	}

	// Before, `/rooms/123` got `rooms/123/anon`: into any room, anonymously.
	for path in ["/rooms/123", "/other/room", "/anonymous/room"] {
		assert_eq!(
			policy.decide(&request(path)).await.unwrap_err(),
			Denial::NoAccess {
				path: path.trim_start_matches('/').into(),
				root: None
			},
		);
	}

	let grant = policy.decide(&with_peer(request("/origin/edge0"), None)).await.unwrap();
	assert_eq!(grant.publish.path, prefixes(&[""]));
	let err = policy.decide(&with_peer(request("/anon"), None)).await.unwrap_err();
	assert!(matches!(err, Denial::NoAccess { .. }), "{err}");
}

#[tokio::test]
async fn limits_count_connect_end_and_aging() {
	tokio::time::pause();
	let server = Server::new(Policy {
		public: rules(&[""], &[""]),
		limits: Limits {
			token: None,
			remote: Some(2),
		},
		revalidate: Some(Duration::from_secs(60)),
		expires: Some(Duration::from_secs(24 * 60 * 60)),
		..Default::default()
	})
	.unwrap();

	// Every transport counts toward the same limit.
	let mut first = request("/");
	first.transport = Transport::Rtmp;
	let mut second = request("/");
	second.transport = Transport::Srt;
	let mut third = request("/");
	third.transport = Transport::WebRtc;
	server.answer(&first).await.unwrap();
	server.answer(&second).await.unwrap();
	assert_eq!(
		server.answer(&third).await.unwrap_err(),
		Denial::RemoteLimit { root: None }
	);

	// A repeated connect for a known id refreshes rather than double-counting.
	server.answer(&first).await.unwrap();
	assert_eq!(
		server.answer(&third).await.unwrap_err(),
		Denial::RemoteLimit { root: None }
	);

	// Another address is unaffected.
	let mut elsewhere = request("/");
	elsewhere.remote = Some("[::ffff:198.51.100.7]:1".parse().unwrap());
	server.answer(&elsewhere).await.unwrap();

	// An end frees the slot.
	let mut ended = first.clone();
	ended.event = Event::End {
		auth: None,
		reason: Reason::Dropped,
		duration: Duration::ZERO,
		bytes: Bytes::default(),
		detail: None,
	};
	assert!(server.answer(&ended).await.unwrap().is_none());
	server.answer(&third).await.unwrap();

	// A session that misses two cadences ages out; one that revalidates stays.
	let mut revalidate = second.clone();
	revalidate.event = Event::Revalidate { auth: None };
	tokio::time::advance(Duration::from_secs(90)).await;
	server.answer(&revalidate).await.unwrap();
	tokio::time::advance(Duration::from_secs(90)).await;
	// `third` is 180s old and gone; `second` was seen 90s ago and holds its slot.
	let fourth = request("/");
	server.answer(&fourth).await.unwrap();
	assert_eq!(
		server.answer(&request("/")).await.unwrap_err(),
		Denial::RemoteLimit { root: None }
	);
}

/// The re-check a session table ages out by, which every limit needs.
fn limited() -> Policy {
	Policy {
		revalidate: Some(Duration::from_secs(60)),
		expires: Some(Duration::from_secs(3600)),
		..Default::default()
	}
}

/// Regression: `--revalidate` near `Duration::MAX` overflowed the two-cadence
/// sweep and panicked every answer once a limit kept a session table.
#[tokio::test(start_paused = true)]
async fn a_cadence_past_the_clock_keeps_every_slot() {
	let server = Server::new(Policy {
		public: rules(&[""], &[""]),
		limits: Limits {
			token: None,
			remote: Some(1),
		},
		revalidate: Some(Duration::MAX),
		..limited()
	})
	.unwrap();
	server.answer(&request("/")).await.unwrap();
	assert_eq!(
		server.answer(&request("/")).await.unwrap_err(),
		Denial::RemoteLimit { root: None }
	);
}

/// With no limit to count against, nothing is kept per session, so a relay that
/// dies without sending `end` leaks nothing here.
#[tokio::test]
async fn no_limits_keep_no_sessions() {
	let server = Server::new(Policy {
		public: rules(&[""], &[""]),
		..Default::default()
	})
	.unwrap();
	for _ in 0..3 {
		server.answer(&request("/")).await.unwrap();
	}
	assert!(server.sessions.lock().unwrap().slots.is_empty());
}

#[tokio::test(start_paused = true)]
async fn limits_count_sessions_per_token_and_fold_mapped_addresses() {
	let (dir, key) = key_dir();
	let server = Server::new(Policy {
		keys: Some(Keys::Dir(dir.path().into())),
		limits: Limits {
			token: Some(1),
			remote: Some(1),
		},
		..limited()
	})
	.unwrap();
	let jwt = sign(&key, "demo", &[""], &[], None);

	server.answer(&with_token(request("/demo"), &jwt)).await.unwrap();
	let mut mapped = with_token(request("/demo"), &jwt);
	mapped.remote = Some("[::ffff:203.0.113.9]:9".parse().unwrap());
	assert_eq!(
		server.answer(&mapped).await.unwrap_err(),
		Denial::TokenLimit {
			root: Some("demo".into())
		}
	);

	let other = sign(
		&key,
		"demo",
		&[""],
		&[],
		Some(kio::clock::wall() + Duration::from_secs(60)),
	);
	let mut same_host = with_token(request("/demo"), &other);
	same_host.remote = Some("[::ffff:203.0.113.9]:9".parse().unwrap());
	assert_eq!(
		server.answer(&same_host).await.unwrap_err(),
		Denial::RemoteLimit {
			root: Some("demo".into())
		}
	);
}

/// An ECDSA signature `(r, s)` has a twin `(r, n - s)` that verifies the same
/// claims, so the cap must count the signing input, not the compact string.
#[tokio::test(start_paused = true)]
async fn a_malleated_signature_shares_its_tokens_cap() {
	use base64::Engine;
	const N: [u8; 32] = [
		0xff, 0xff, 0xff, 0xff, 0x00, 0x00, 0x00, 0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xbc, 0xe6,
		0xfa, 0xad, 0xa7, 0x17, 0x9e, 0x84, 0xf3, 0xb9, 0xca, 0xc2, 0xfc, 0x63, 0x25, 0x51,
	];
	let dir = tempfile::tempdir().unwrap();
	let key = SigningKey::generate(Algorithm::ES256, Some(KeyId::decode("kid1").unwrap())).unwrap();
	key.to_file(dir.path().join("kid1.jwk")).unwrap();
	let server = Server::new(Policy {
		keys: Some(Keys::Dir(dir.path().into())),
		limits: Limits {
			token: Some(1),
			remote: None,
		},
		..limited()
	})
	.unwrap();
	let jwt = sign(&key, "demo", &[""], &[], None);

	let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
	let (input, signature) = jwt.rsplit_once('.').unwrap();
	let mut signature = b64.decode(signature).unwrap();
	let mut borrow = 0i16;
	for i in (0..32).rev() {
		let diff = N[i] as i16 - signature[32 + i] as i16 - borrow;
		signature[32 + i] = diff.rem_euclid(256) as u8;
		borrow = (diff < 0) as i16;
	}
	let twin = format!("{input}.{}", b64.encode(signature));
	assert_ne!(twin, jwt);

	server.answer(&with_token(request("/demo"), &jwt)).await.unwrap();
	let mut second = with_token(request("/demo"), &twin);
	second.id = "second".into();
	assert_eq!(
		server.answer(&second).await.unwrap_err(),
		Denial::TokenLimit {
			root: Some("demo".into())
		}
	);
}

/// An in-band credential arrives as a `connect` for a live session id. It takes
/// no new remote slot, but counts against its own JWT's cap like a session would.
#[tokio::test(start_paused = true)]
async fn attached_tokens_count_against_their_own_cap() {
	let (dir, key) = key_dir();
	let server = Server::new(Policy {
		keys: Some(Keys::Dir(dir.path().into())),
		limits: Limits {
			token: Some(1),
			remote: None,
		},
		..limited()
	})
	.unwrap();
	let exp = Some(kio::clock::wall() + Duration::from_secs(60));
	let a = sign(&key, "demo", &[""], &[], None);
	let b = sign(&key, "demo", &[""], &[], exp);
	let c = sign(
		&key,
		"demo",
		&[""],
		&[],
		Some(kio::clock::wall() + Duration::from_secs(61)),
	);

	let mut first = with_token(request("/demo"), &a);
	first.id = "first".into();
	let mut second = with_token(request("/demo"), &c);
	second.id = "second".into();
	server.answer(&first).await.unwrap();
	server.answer(&second).await.unwrap();

	let attach = |session: &Request| {
		// The dialed query still holds the connection's own `jwt`.
		let mut attach = with_setup_token(session.clone(), Token::OUT_OF_BAND, &b);
		attach.event = Event::Attach {
			auth: "attachment".into(),
		};
		attach
	};
	server.answer(&attach(&first)).await.unwrap();
	// Re-presenting a JWT the session already holds is not another use of it.
	server.answer(&attach(&first)).await.unwrap();
	assert_eq!(
		server.answer(&attach(&second)).await.unwrap_err(),
		Denial::TokenLimit {
			root: Some("demo".into())
		}
	);
	assert_eq!(server.sessions.lock().unwrap().slots.len(), 2);
	let mut duplicate = attach(&first);
	duplicate.event = Event::Attach {
		auth: "duplicate".into(),
	};
	server.answer(&duplicate).await.unwrap();
	let end = |mut request: Request| {
		request.event = Event::End {
			auth: request.event.auth().map(str::to_owned),
			reason: crate::lease::Reason::Dropped,
			duration: Duration::ZERO,
			bytes: Default::default(),
			detail: None,
		};
		request
	};
	server.answer(&end(attach(&first))).await.unwrap();
	assert!(matches!(
		server.answer(&attach(&second)).await,
		Err(Denial::TokenLimit { .. })
	));
	server.answer(&end(duplicate)).await.unwrap();
	server.answer(&attach(&second)).await.unwrap();
	assert_eq!(server.sessions.lock().unwrap().slots.len(), 2);
}

/// `request` as `event`, for the session `id`.
fn event(id: &str, event: Event) -> Request {
	let mut request = request("/");
	request.id = id.into();
	request.event = event;
	request
}

fn ended(auth: Option<String>) -> Event {
	Event::End {
		auth,
		reason: Reason::Dropped,
		duration: Duration::ZERO,
		bytes: Bytes::default(),
		detail: None,
	}
}

impl Sessions {
	/// Assert every index says exactly what the slots do.
	fn check(&self) {
		let mut seen = BTreeSet::new();
		let mut tokens = HashMap::<u64, usize>::new();
		let mut remotes = HashMap::<IpAddr, usize>::new();
		for (id, slot) in &self.slots {
			seen.insert((slot.seen, id.clone()));
			let held: HashSet<u64> = slot.credentials.values().filter_map(|held| held.token).collect();
			held.into_iter()
				.for_each(|token| *tokens.entry(token).or_default() += 1);
			slot.remote
				.into_iter()
				.for_each(|remote| *remotes.entry(remote).or_default() += 1);
			assert!(slot.credentials.keys().flatten().count() <= MAX_ATTACHED);
		}
		assert_eq!(self.seen, seen);
		assert_eq!(self.tokens.0, tokens);
		assert_eq!(self.remotes.0, remotes);
	}
}

/// One JWT attached over and over fills its session's share and no more, and neither a
/// re-check nor another session's attachments get around that.
#[tokio::test(start_paused = true)]
async fn a_session_holds_a_bounded_number_of_attached_tokens() {
	let (dir, key) = key_dir();
	let server = Server::new(Policy {
		keys: Some(Keys::Dir(dir.path().into())),
		limits: Limits {
			token: Some(1),
			remote: None,
		},
		..limited()
	})
	.unwrap();
	let jwt = sign(&key, "demo", &[""], &[], None);
	let request = |event| {
		let mut request = with_setup_token(request("/demo"), Token::OUT_OF_BAND, &jwt);
		request.id = "session".into();
		request.event = event;
		request
	};
	let attach = |index: usize| {
		request(Event::Attach {
			auth: format!("auth{index}"),
		})
	};
	let recheck = |index: Option<usize>| {
		request(Event::Revalidate {
			auth: index.map(|index| format!("auth{index}")),
		})
	};
	let refused = Denial::TokenLimit {
		root: Some("demo".into()),
	};
	let check = || server.sessions.lock().unwrap().check();

	server.answer(&request(Event::Connect)).await.unwrap();
	for index in 0..MAX_ATTACHED {
		server.answer(&attach(index)).await.unwrap();
	}
	assert_eq!(server.answer(&attach(MAX_ATTACHED)).await.unwrap_err(), refused);
	// An attachment already held is no new one, and a re-check is answered but adds nothing.
	server.answer(&attach(0)).await.unwrap();
	server.answer(&recheck(Some(MAX_ATTACHED))).await.unwrap();
	check();

	// An end makes room for one.
	server.answer(&request(ended(Some("auth0".into())))).await.unwrap();
	server.answer(&attach(MAX_ATTACHED)).await.unwrap();
	assert_eq!(server.answer(&attach(0)).await.unwrap_err(), refused);

	// Attachments whose end was lost stop holding room after two cadences, while the session
	// and the one attachment still re-checked live on.
	for _ in 0..2 {
		tokio::time::advance(Duration::from_secs(60)).await;
		server.answer(&recheck(None)).await.unwrap();
		server.answer(&recheck(Some(1))).await.unwrap();
	}
	server.answer(&attach(0)).await.unwrap();
	check();
	let mut held: Vec<_> = server.sessions.lock().unwrap().slots["session"]
		.credentials
		.keys()
		.cloned()
		.collect();
	held.sort();
	assert_eq!(held, [None, Some("auth0".into()), Some("auth1".into())]);

	server.answer(&request(ended(None))).await.unwrap();
	check();
	assert!(server.sessions.lock().unwrap().slots.is_empty());
}

/// One session as [`Scan`] holds it.
#[derive(Debug, PartialEq)]
struct Scanned {
	tokens: HashMap<Option<String>, Option<u64>>,
	remote: Option<IpAddr>,
	seen: Instant,
}

/// The table as a plain scan over every session, to compare the indexed one against.
#[derive(Default)]
struct Scan(HashMap<String, Scanned>);

impl Scan {
	fn sweep(&mut self, cadence: Duration) {
		let now = Instant::now();
		self.0
			.retain(|_, slot| now.saturating_duration_since(slot.seen) < cadence.saturating_mul(2));
	}

	fn connect(&mut self, request: &Request, token: Option<u64>, limits: Limits) -> Result<(), Denial> {
		let known = self.0.get(&request.id);
		if let (Some(cap), Some(_)) = (limits.token, token) {
			let holds = |slot: &Scanned| slot.tokens.values().any(|held| *held == token);
			if !known.is_some_and(holds) && self.0.values().filter(|slot| holds(slot)).count() >= cap {
				return Err(Denial::TokenLimit { root: None });
			}
		}
		if let (Some(cap), Some(remote), None) = (limits.remote, remote(request), known)
			&& self.0.values().filter(|slot| slot.remote == Some(remote)).count() >= cap
		{
			return Err(Denial::RemoteLimit { root: None });
		}
		self.revalidate(request, token);
		Ok(())
	}

	fn revalidate(&mut self, request: &Request, token: Option<u64>) {
		let seen = Instant::now();
		let slot = self.0.entry(request.id.clone()).or_insert_with(|| Scanned {
			tokens: HashMap::new(),
			remote: remote(request),
			seen,
		});
		slot.tokens.insert(request.event.auth().map(str::to_owned), token);
		slot.seen = seen;
	}

	fn end(&mut self, request: &Request) {
		match request.event.auth() {
			Some(auth) => {
				if let Some(slot) = self.0.get_mut(&request.id) {
					slot.tokens.remove(&Some(auth.to_owned()));
				}
			}
			None => {
				self.0.remove(&request.id);
			}
		}
	}
}

/// Random connects, attachments, re-checks, ends, clock steps, and cadence updates decide
/// and leave behind exactly what scanning every session would, and leak no count.
#[tokio::test(start_paused = true)]
async fn the_indexes_match_a_full_scan() {
	use rand::{RngExt, SeedableRng};
	let mut refusals = [0; 2];
	for seed in 0..16 {
		let mut rng = rand::rngs::StdRng::seed_from_u64(seed);
		let (mut sessions, mut scan) = (Sessions::default(), Scan::default());
		let mut caps = Caps {
			limits: Limits {
				token: Some(2),
				remote: Some(3),
			},
			cadence: Duration::from_secs(60),
		};
		for _ in 0..500 {
			tokio::time::advance(Duration::from_secs(rng.random_range(0..12))).await;
			if rng.random_ratio(1, 50) {
				caps.cadence = Duration::from_secs(rng.random_range(10..90));
			}
			let auth = format!("auth{}", rng.random_range(0..4));
			let either = rng.random_bool(0.5).then(|| auth.clone());
			let kind = rng.random_range(0..4);
			let mut request = event(
				&format!("session{}", rng.random_range(0..12)),
				match kind {
					0 => Event::Connect,
					1 => Event::Attach { auth },
					2 => Event::Revalidate { auth: either },
					_ => ended(either),
				},
			);
			request.remote = rng
				.random_bool(0.9)
				.then(|| ([10, 0, 0, rng.random_range(0..3)], 1).into());
			let token = rng.random_bool(0.9).then(|| rng.random_range(0..5));
			if kind != 3 {
				sessions.sweep(caps.cadence);
				scan.sweep(caps.cadence);
			}
			match kind {
				0 | 1 => {
					let decided = sessions.connect(&request, token, caps, None);
					assert_eq!(decided, scan.connect(&request, token, caps.limits), "seed {seed}");
					match decided {
						Err(Denial::TokenLimit { .. }) => refusals[0] += 1,
						Err(_) => refusals[1] += 1,
						Ok(()) => {}
					}
				}
				2 => {
					assert!(sessions.record(&request, token, caps.cadence));
					scan.revalidate(&request, token);
				}
				_ => {
					sessions.end(&request);
					scan.end(&request);
				}
			}
			sessions.check();
			let held: HashMap<_, _> = sessions
				.slots
				.iter()
				.map(|(id, slot)| {
					let tokens = slot.credentials.iter().map(|(auth, held)| (auth.clone(), held.token));
					let scanned = Scanned {
						tokens: tokens.collect(),
						remote: slot.remote,
						seen: slot.seen,
					};
					(id.to_string(), scanned)
				})
				.collect();
			assert_eq!(held, scan.0, "seed {seed}");
		}
		tokio::time::advance(caps.cadence * 2).await;
		sessions.sweep(caps.cadence);
		sessions.check();
		assert!(sessions.slots.is_empty());
	}
	assert!(refusals.iter().all(|&count| count > 0), "{refusals:?}");
}

#[tokio::test]
async fn the_client_admits_and_reads_the_refusal() {
	// A real HTTP server, so this runs on the wall clock.
	kio::clock::host_time();
	let (client, ended) = serve(Policy {
		public: rules(&[""], &[]),
		limits: Limits {
			token: None,
			remote: Some(1),
		},
		..limited()
	})
	.await;

	let consumer = client.connect(request("/demo")).await.unwrap();
	assert_eq!(consumer.grant().publish.path, prefixes(&[""]));

	let err = client.connect(request("/demo")).await.unwrap_err();
	assert!(
		matches!(&err, Error::Refused(refusal) if refusal.reason == crate::refusal::Reason::Limit),
		"{err}"
	);

	// The end frees the slot for the next session.
	consumer.close("done", Bytes::default());
	ended.notified().await;
	client.connect(request("/demo")).await.unwrap();
}

#[tokio::test]
async fn serve_client_refusals_attribute_only_verified_roots() {
	// A real HTTP server, so this runs on the wall clock.
	kio::clock::host_time();
	use crate::refusal::Reason;
	let (dir, key) = key_dir();
	let stranger = SigningKey::generate(Algorithm::HS256, key.kid.clone()).unwrap();
	let expired = Some(kio::clock::Wall::UNIX_EPOCH + Duration::from_secs(1));
	for tier in [None, Some("edge")] {
		let (client, _) = serve(Policy {
			tier: tier.map(str::to_owned),
			..keyed(&dir)
		})
		.await;
		let expired_jwt = sign(&key, "tenant", &["media"], &[], expired);
		let valid_jwt = sign(&key, "tenant", &["media"], &[], None);
		let forged_jwt = sign(&stranger, "forged", &[""], &[], expired);
		for (path, token, reason, root) in [
			(
				"/attacker/path",
				Some(expired_jwt.as_str()),
				Reason::Expired,
				Some("tenant"),
			),
			(
				"/attacker/path",
				Some(valid_jwt.as_str()),
				Reason::Forbidden,
				Some("tenant"),
			),
			(
				"/tenant/no-access",
				Some(valid_jwt.as_str()),
				Reason::Forbidden,
				Some("tenant"),
			),
			("/attacker/path", Some(forged_jwt.as_str()), Reason::Refused, None),
			("/attacker/path", Some("nope"), Reason::Malformed, None),
			("/attacker/path", None, Reason::Refused, None),
		] {
			let mut request = request(path);
			if let Some(jwt) = token {
				request = with_token(request, jwt);
			}
			let Error::Refused(refusal) = client.connect(request).await.unwrap_err() else {
				panic!("expected refusal")
			};
			assert_eq!(refusal.reason, reason);
			assert_eq!(refusal.root.as_deref(), root);
			assert_eq!(refusal.tier.as_deref(), tier);
		}
	}
}

#[tokio::test]
async fn expired_out_of_scope_claims_are_never_attributed() {
	let (dir, key) = key_dir();
	let scoped = key
		.clone()
		.with_scope(crate::Scope {
			root: "tenant".into(),
			publish: prefixes(&["allowed"]),
			..Default::default()
		})
		.unwrap();
	scoped.to_file(dir.path().join("kid1.jwk")).unwrap();
	let (client, _) = serve(keyed(&dir)).await;
	let token = sign(
		&key,
		"attacker",
		&[""],
		&[],
		Some(kio::clock::Wall::UNIX_EPOCH + Duration::from_secs(1)),
	);
	let Error::Refused(refusal) = client
		.connect(with_token(request("/attacker"), &token))
		.await
		.unwrap_err()
	else {
		panic!("expected refusal")
	};
	assert_eq!(refusal, crate::Refusal::default());
}

#[cfg(unix)]
#[tokio::test]
async fn serves_on_a_unix_socket() {
	let dir = tempfile::tempdir().unwrap();
	let path = dir.path().join("auth.sock");
	let listener = tokio::net::UnixListener::bind(&path).unwrap();
	let server = Server::new(Policy {
		public: rules(&[""], &[""]),
		..Default::default()
	})
	.unwrap();
	tokio::spawn(async move { axum::serve(listener, server.router()).await });

	let url = url::Url::from_file_path(&path).unwrap();
	let url = format!("unix://{}", url.path()).parse().unwrap();
	let client = Client::new(url, None).unwrap();
	let consumer = client.connect(request("/")).await.unwrap();
	assert_eq!(consumer.grant().subscribe.path, prefixes(&[""]));
}

/// A grant with no `exp` of its own, token or not, ends after the policy's bound.
#[tokio::test(start_paused = true)]
async fn an_unbounded_grant_gets_the_default_bound() {
	let (dir, key) = key_dir();
	let bound = Duration::from_secs(3600);
	let policy = Policy {
		public: rules(&[""], &[]),
		expires: Some(bound),
		..keyed(&dir)
	};
	let jwt = sign(&key, "demo", &[""], &[], None);
	for request in [request("/demo"), with_token(request("/demo"), &jwt)] {
		let before = kio::clock::wall();
		let expires = policy.decide(&request).await.unwrap().expires.unwrap();
		assert!(expires >= before + bound && expires <= kio::clock::wall() + bound);
	}
}

#[tokio::test(start_paused = true)]
async fn a_bad_token_never_falls_through_to_public() {
	let (dir, key) = key_dir();
	let policy = Policy {
		public: rules(&[""], &[""]),
		..keyed(&dir)
	};
	let refused = async |policy: &Policy, jwt: &str| {
		// The same token in either place is the same refusal.
		let query = policy.decide(&with_token(request("/demo"), jwt)).await.unwrap_err();
		let setup = with_setup_token(request("/demo"), Token::OUT_OF_BAND, jwt);
		assert_eq!(policy.decide(&setup).await.unwrap_err(), query);
		query
	};

	let past = Some(kio::clock::wall() - Duration::from_secs(1));
	let err = refused(&policy, &sign(&key, "demo", &[""], &[], past)).await;
	assert!(matches!(err, Denial::Expired { .. }), "{err}");
	// Signed by a stranger.
	let err = refused(&policy, &sign(&hs256("kid1"), "demo", &[""], &[], None)).await;
	assert!(matches!(err, Denial::InvalidToken(_)), "{err}");
	let err = refused(&policy, "nope").await;
	assert!(matches!(err, Denial::MalformedToken(_)), "{err}");
	let unknown = sign(&hs256("kid2"), "demo", &[""], &[], None);
	assert_eq!(refused(&policy, &unknown).await, Denial::UnknownKey);
	let bare = SigningKey::generate(Algorithm::HS256, None).unwrap();
	let bare = sign(&bare, "demo", &[""], &[], None);
	assert_eq!(refused(&policy, &bare).await, Denial::MissingKeyId);
	let keyless = Policy {
		keys: None,
		..policy.clone()
	};
	assert_eq!(refused(&keyless, &bare).await, Denial::NoKeys);

	// The same request with no token is admitted by the public rules.
	assert!(policy.decide(&request("/demo")).await.is_ok());
}

/// A key from a file, a set, or memory verifies its own tokens, and never answers for
/// another kid.
#[tokio::test(start_paused = true)]
async fn every_key_source_selects_by_kid() {
	let dir = tempfile::tempdir().unwrap();
	let (key, other) = (hs256("kid1"), hs256("kid2"));
	let (file, jwks) = (dir.path().join("key.jwk"), dir.path().join("keys.jwks"));
	key.to_file(&file).unwrap();
	let set = VerifyingSet::new([key.verifying().unwrap(), other.verifying().unwrap()]).unwrap();
	set.to_file(&jwks).unwrap();
	let policy = |keys| Policy {
		keys: Some(keys),
		..Default::default()
	};
	let signed = |key: &SigningKey| with_token(request("/demo"), &sign(key, "demo", &[""], &[], None));
	let renamed = |kid: &str| {
		let mut key = key.to_jwk();
		key.kid = Some(KeyId::decode(kid).unwrap());
		signed(&key.into_signing().unwrap())
	};

	for keys in [Keys::File(file), Keys::Set(jwks.clone()), Keys::Loaded(Arc::new(set))] {
		let policy = policy(keys);
		policy.decide(&signed(&key)).await.unwrap();
		assert_eq!(
			policy.decide(&renamed("unexpected")).await.unwrap_err(),
			Denial::UnknownKey
		);
		// `kid2` names the other key, which did not sign this, or no key at all.
		let expected = match &policy.keys {
			Some(Keys::File(_)) => matches!(policy.decide(&renamed("kid2")).await, Err(Denial::UnknownKey)),
			_ => matches!(policy.decide(&renamed("kid2")).await, Err(Denial::InvalidToken(_))),
		};
		assert!(expected, "{:?}", policy.keys);
	}

	// A set read as a single key is no key, whatever the set cached, and a key rotated out
	// of a loaded set no longer answers.
	let rotated = Keys::Loaded(Arc::new(VerifyingSet::new([other.verifying().unwrap()]).unwrap()));
	for keys in [Keys::File(jwks), rotated] {
		assert_eq!(
			policy(keys).decide(&signed(&key)).await.unwrap_err(),
			Denial::UnknownKey
		);
	}

	// A single key file needs no kid at all.
	let key = SigningKey::generate(Algorithm::ES256, None).unwrap();
	let path = dir.path().join("bare.jwk");
	key.to_file(&path).unwrap();
	policy(Keys::File(path)).decide(&signed(&key)).await.unwrap();
}

/// A type-0 SETUP token is the deployment's JWT, verified like `?jwt=`. Beside a query JWT
/// it must be the same credential, or the server would guess which one the client meant.
#[tokio::test(start_paused = true)]
async fn a_setup_token_is_one_credential() {
	let (dir, key) = key_dir();
	let policy = Policy {
		public: rules(&[""], &[""]),
		..keyed(&dir)
	};
	let jwt = sign(&key, "demo", &["alice"], &[], None);
	let other = sign(&key, "demo", &[], &[""], None);
	let setup = |kind, query: Option<&str>| {
		let request = query.map_or(request("/demo"), |jwt| with_token(request("/demo"), jwt));
		with_setup_token(request, kind, &jwt)
	};
	for query in [None, Some(jwt.as_str())] {
		let grant = policy.decide(&setup(Token::OUT_OF_BAND, query)).await.unwrap();
		assert_eq!(grant.publish.path, prefixes(&["alice"]));
	}
	for (request, denial) in [
		(setup(Token::OUT_OF_BAND, Some(&other)), Denial::TwoTokens),
		// The same bytes under another token type are still a second credential.
		(setup(Token::CAT, Some(&jwt)), Denial::TwoTokens),
		(setup(Token::CAT, None), Denial::UnsupportedToken(Token::CAT)),
	] {
		assert_eq!(policy.decide(&request).await.unwrap_err(), denial);
	}
	assert_eq!(
		Denial::UnsupportedToken(Token::CAT).to_string(),
		"SETUP token type 0x1 is not supported; only type 0 (a JWT) is"
	);

	// Bytes that are not text cannot be a JWT, whoever signed them.
	let mut binary = request("/demo");
	binary.token = Some(Token {
		kind: Token::OUT_OF_BAND,
		value: vec![0xff],
	});
	let err = policy.decide(&binary).await.unwrap_err();
	assert!(matches!(err, Denial::MalformedToken(_)), "{err}");
}

/// The link role marks only a certificate's grant, never an anonymous session or JWT. Each
/// role reads back through the strict reader, without the `peer` 0.22 wrote.
#[tokio::test(start_paused = true)]
async fn mtls_link_roles_mark_only_certificates() {
	let (dir, key) = key_dir();
	for link in [None, Some(Link::Peer), Some(Link::Upstream)] {
		let policy = Policy {
			public: rules(&[""], &[""]),
			mtls: rules(&[""], &[""]),
			mtls_link: link,
			..keyed(&dir)
		};
		let grant = policy.decide(&with_peer(request("/"), None)).await.unwrap();
		assert_eq!(grant.link, link);
		grant.validate().unwrap();
		let json = serde_json::to_value(&grant).unwrap();
		assert_eq!(json.get("peer"), None);
		assert_eq!(serde_json::from_value::<Grant>(json).unwrap(), grant);

		let jwt = sign(&key, "", &[""], &[], None);
		for request in [request("/"), with_token(request("/"), &jwt)] {
			assert_eq!(policy.decide(&request).await.unwrap().link, None);
		}
	}
}

#[tokio::test(start_paused = true)]
async fn an_unworkable_policy_is_refused_at_startup() {
	type Expected = fn(&Error) -> bool;
	let secs = |secs| Some(Duration::from_secs(secs));
	let bounds = |revalidate, expires| Policy {
		public: rules(&[""], &[""]),
		revalidate,
		expires,
		..Default::default()
	};
	let short: Expected = |err| matches!(err, Error::ShortRevalidate);
	let mut cases: Vec<(Policy, Expected)> = vec![
		// Without a re-check, a relay that died would hold its slots forever.
		(
			Policy {
				limits: Limits {
					token: Some(1),
					remote: None,
				},
				..Default::default()
			},
			|err| matches!(err, Error::LimitsWithoutRevalidate),
		),
		// A re-check without a bound would outlive an outage.
		(bounds(secs(60), None), |err| matches!(err, Error::UnboundedRevalidate)),
		(
			Policy {
				tier: Some("edge\"".into()),
				..Default::default()
			},
			|err| matches!(err, Error::InvalidTier(_)),
		),
		(bounds(secs(60), secs(0)), |err| matches!(err, Error::ExpiresOutOfRange)),
		(bounds(None, Some(Duration::MAX)), |err| {
			matches!(err, Error::ExpiresOutOfRange)
		}),
	];
	// A cadence under a second would write as zero in the grant it stamps.
	for millis in [0, 400, 999] {
		cases.push((bounds(Some(Duration::from_millis(millis)), secs(60)), short));
	}
	for (index, (policy, expected)) in cases.into_iter().enumerate() {
		let Err(err) = Server::new(policy) else {
			panic!("case {index}: started");
		};
		assert!(expected(&err), "case {index}: {err}");
	}

	// The policy alone refuses the session rather than grant it no bound.
	let endless = bounds(None, Some(Duration::MAX));
	assert_eq!(
		endless.decide(&request("/")).await.unwrap_err(),
		Denial::ExpiresOutOfRange
	);
}

#[test]
fn key_sources_fail_loud_with_the_path_and_reason() {
	let dir = tempfile::tempdir().unwrap();
	let file = dir.path().join("broken.jwk");
	std::fs::write(&file, "not a jwk").unwrap();
	let err = match Server::new(Policy {
		keys: Some(Keys::File(file.clone())),
		..Default::default()
	}) {
		Ok(_) => panic!("invalid key accepted"),
		Err(err) => err,
	};
	assert!(
		matches!(err, Error::Key(KeyError::InvalidFile { path, reason }) if path == file.display().to_string() && !reason.is_empty())
	);

	let key_dir = dir.path().join("keys");
	std::fs::create_dir(&key_dir).unwrap();
	std::fs::write(key_dir.join("README.txt"), "operator notes").unwrap();
	std::fs::write(key_dir.join("bad.jwk"), "{}").unwrap();
	let err = match Server::new(Policy {
		keys: Some(Keys::Dir(key_dir.clone())),
		..Default::default()
	}) {
		Ok(_) => panic!("invalid key accepted"),
		Err(err) => err,
	};
	assert!(matches!(err, Error::Key(KeyError::InvalidFile { path, .. }) if path.ends_with("bad.jwk")));
}

#[test]
fn a_sign_only_key_is_rejected_when_configured_for_verification() {
	let dir = tempfile::tempdir().unwrap();
	let path = dir.path().join("sign-only.jwk");
	let key = hs256("sign-only").with_operations([KeyOperation::Sign]);
	key.to_file(&path).unwrap();
	let err = match Server::new(Policy {
		keys: Some(Keys::File(path.clone())),
		..Default::default()
	}) {
		Ok(_) => panic!("invalid key accepted"),
		Err(err) => err,
	};
	assert!(matches!(err, Error::Key(KeyError::InvalidFile { path: got, .. }) if got == path.display().to_string()));
}

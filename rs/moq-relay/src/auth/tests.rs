use super::*;

#[test]
fn a_server_answer_can_be_created_and_dropped_without_a_runtime() {
	let client = moq_auth::Client::new("http://127.0.0.1:1/".parse().unwrap(), None).unwrap();
	let auth = Auth::new("test", Decider::Server { client, packaged: None });
	let answer = auth.submit(auth.request(moq_auth::Transport::Http, "/"), None).unwrap();
	drop(answer);
}

#[tokio::test]
async fn dropping_an_admission_cancels_the_http_exchange() {
	use tokio::io::AsyncReadExt;

	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let url = format!("http://{}/", listener.local_addr().unwrap()).parse().unwrap();
	let client = moq_auth::Client::new(url, None).unwrap();
	let auth = Auth::new("test", Decider::Server { client, packaged: None });
	// Through `Auth::admit`, so detaching the answer anywhere on that path fails here.
	let mut admission = Box::pin(auth.admit(auth.request(moq_auth::Transport::Http, "/")));
	let (mut socket, _) = tokio::select! {
		accepted = listener.accept() => accepted.unwrap(),
		result = &mut admission => panic!("admitted before the server accepted: {:?}", result.err()),
	};
	let mut buffer = [0; 1024];
	let received = tokio::select! {
		received = socket.read(&mut buffer) => received.unwrap(),
		result = &mut admission => panic!("admitted before the server replied: {:?}", result.err()),
	};
	assert_ne!(received, 0, "the caller drove an HTTP request");
	drop(admission);
	// A request awaiting its response cannot return its connection to the pool.
	// Cancelling it closes that connection even while the auth server is stalled.
	loop {
		match socket.read(&mut buffer).await {
			Ok(0) => break,
			Ok(_) => {}
			Err(err) if err.kind() == std::io::ErrorKind::ConnectionReset => break,
			Err(err) => panic!("reading the cancelled request: {err}"),
		}
	}
}

/// Only the default loopback address gets the hint for the packaged auth server.
#[test]
fn the_packaged_auth_server_is_known_by_its_address() {
	for (url, packaged) in [
		("http://127.0.0.1:4440/", true),
		("http://localhost:4440/", true),
		("http://[::1]:4440/", true),
		("http://127.0.0.1:4441/", false),
		("https://auth.example.com:4440/", false),
		("unix:///run/moq/auth.sock", false),
	] {
		let url = url.parse().unwrap();
		assert_eq!(packaged::Server::new(&url).is_some(), packaged, "{url}");
	}
}

/// A relay started before its auth server says how to start one, once however many
/// sessions it refuses, and stays quiet about a server that is up but failing.
#[tokio::test]
async fn an_absent_auth_server_is_hinted_once() {
	use tokio::io::{AsyncReadExt, AsyncWriteExt};
	kio::clock::host_time();

	let logs = crate::connection::logs::Logs::default();
	let _capture = logs.capture();
	let hints = || logs.text().matches("systemctl enable --now moq-auth").count();

	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let addr = listener.local_addr().unwrap();
	let client = moq_auth::Client::new(format!("http://{addr}/").parse().unwrap(), None).unwrap();
	// Like localhost with a server on only its second address. Reserve the
	// first port without listening so no other test can answer the probe.
	let closed = tokio::net::TcpSocket::new_v4().unwrap();
	closed.bind("127.0.0.1:0".parse().unwrap()).unwrap();
	let packaged = Some(Arc::new(packaged::Server::at(vec![closed.local_addr().unwrap(), addr])));
	let auth = Auth::new("test", Decider::Server { client, packaged });
	let admit = || auth.admit(auth.request(moq_auth::Transport::Http, "/"));

	let failing = async {
		let (mut socket, _) = listener.accept().await.unwrap();
		assert_ne!(socket.read(&mut [0; 1024]).await.unwrap(), 0);
		let reply = b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
		socket.write_all(reply).await.unwrap();
	};
	let (refused, ()) = tokio::join!(admit(), failing);
	assert!(matches!(refused, Err(Error::Unavailable(_))));
	assert_eq!(hints(), 0, "{}", logs.text());

	drop(listener);
	for _ in 0..3 {
		assert!(matches!(admit().await, Err(Error::Unavailable(_))));
	}
	assert_eq!(hints(), 0, "{}", logs.text());
}

fn submit_embedded(auth: &Auth, path: &str) -> Answer {
	auth.submit(auth.request(moq_auth::Transport::Http, path), None)
		.unwrap()
}

#[tokio::test]
async fn abandoned_embedded_admissions_are_pruned_without_a_decider() {
	let (auth, mut admissions) = Auth::embedded("test");
	let waiting: Vec<_> = (0..32)
		.map(|i| submit_embedded(&auth, &format!("/waiting/{i}")))
		.collect();
	for i in 0..1024 {
		drop(submit_embedded(&auth, &format!("/gone/{i}")));
		let queued = admissions.0.lock().pending.len();
		assert!(queued <= 2 * waiting.len(), "{queued} admissions queued");
	}
	for i in 0..waiting.len() {
		let admission = admissions.next().await.unwrap();
		assert_eq!(
			admission.request.path,
			format!("/waiting/{i}"),
			"waiting sessions keep their order"
		);
	}
	drop(waiting);
	assert!(
		admissions
			.0
			.lock()
			.pending
			.iter()
			.all(|admission| admission.reply.is_closed())
	);
}

#[tokio::test]
async fn a_cancelled_burst_is_reclaimed_without_a_later_push() {
	let (auth, admissions) = Auth::embedded("test");
	// A stalled decider takes none of the burst, then every session times out
	// and nothing is pushed afterwards.
	let burst: Vec<_> = (0..1024)
		.map(|i| submit_embedded(&auth, &format!("/burst/{i}")))
		.collect();
	assert_eq!(admissions.0.lock().pending.len(), 1024);
	drop(burst);
	assert!(
		admissions.0.lock().pending.is_empty(),
		"a burst whose sessions all gave up is reclaimed"
	);
}

#[tokio::test]
async fn dropping_embedded_admissions_fails_waiting_and_later_sessions() {
	let (auth, admissions) = Auth::embedded("test");
	let waiting = submit_embedded(&auth, "/waiting");
	drop(admissions);
	assert!(matches!(waiting.await, Err(Error::Unavailable(_))));
	let later = auth.submit(auth.request(moq_auth::Transport::Http, "/later"), None);
	assert!(matches!(later.err(), Some(Error::Unavailable(_))));
}

#[tokio::test]
async fn queued_embedded_admissions_survive_the_last_auth() {
	let (auth, mut admissions) = Auth::embedded("test");
	let waiting = submit_embedded(&auth, "/waiting");
	drop(auth);
	let admission = admissions
		.next()
		.await
		.expect("a queued admission outlives the last Auth");
	assert_eq!(admission.request.path, "/waiting");
	admission.refuse(Error::Refused(Default::default()));
	assert!(matches!(waiting.await, Err(Error::Refused(_))));
	assert!(admissions.next().await.is_none());
}

fn prefixes(texts: &[&str]) -> moq_auth::Prefixes {
	texts.iter().map(|text| text.parse().unwrap()).collect()
}

fn config(url: Option<&str>, public: &[&str]) -> Config {
	Config {
		url: url.map(|url| url.parse().unwrap()),
		public: public.iter().map(|p| p.parse().unwrap()).collect(),
		..Default::default()
	}
}

/// An embedder's grant meets the contract an auth server's does.
#[test]
fn a_lease_refuses_a_grant_the_contract_refuses() {
	let mut tier = Grant::new(moq_net::Prefix::all(), moq_net::Prefix::all());
	tier.tier = Some("a b".into());
	assert!(Lease::new("/room", lease::Consumer::fixed(tier)).is_err());
}

#[tokio::test(start_paused = true)]
async fn an_invalid_label_at_revalidation_ends_the_lease() {
	let grant = Grant::new(moq_net::Prefix::all(), moq_net::Prefix::all());
	let (producer, consumer) = lease::Producer::new(grant.clone());
	let mut lease = Lease::new("/room", consumer).unwrap();
	let mut wildcard = grant;
	wildcard.label = Some("project/*".into());
	producer.update(wildcard);
	assert!(lease.ended().await.to_string().contains("invalid stats label"));
	assert!(lease.granted().label.is_empty(), "the label never applied");
}

#[test]
fn typed_refusal_preserves_transport_status() {
	use moq_auth::refusal::Reason;
	use moq_net::SessionError;
	for (reason, status, code) in [
		(
			Reason::Refused,
			http::StatusCode::UNAUTHORIZED,
			SessionError::Unauthorized,
		),
		(Reason::Expired, http::StatusCode::UNAUTHORIZED, SessionError::Expired),
		(
			Reason::Forbidden,
			http::StatusCode::FORBIDDEN,
			SessionError::Unauthorized,
		),
		(
			Reason::Malformed,
			http::StatusCode::UNAUTHORIZED,
			SessionError::MalformedAuthToken,
		),
		(
			Reason::Limit,
			http::StatusCode::TOO_MANY_REQUESTS,
			SessionError::TooManyRequests,
		),
	] {
		let mut refusal = moq_auth::Refusal::default();
		refusal.reason = reason;
		let error = Error::from(moq_auth::Error::Refused(refusal));
		assert_eq!(http::StatusCode::from(&error), status);
		assert_eq!(SessionError::from(&error), code);
	}
	let outage = Error::Unavailable("down".into());
	assert_eq!(SessionError::from(&outage), SessionError::App(502));
}

#[test]
fn every_transport_has_an_auth_name() {
	use moq_tokio::Transport as T;
	for transport in [T::Quic, T::WebTransport, T::WebSocket, T::Tcp, T::Tls, T::Unix] {
		assert_eq!(super::transport(transport).as_str(), transport.as_str());
	}
}

/// Nothing holds a session admitted without a pacer to a cap, whatever its transport
/// claims, so a capped grant is refused rather than dropped: at admission, and on a
/// lease built without one.
#[tokio::test(start_paused = true)]
async fn capped_grants_are_refused_without_a_pacer() {
	use moq_auth::Transport::*;
	let rate = moq_auth::Rate::from_bps(8000).unwrap();
	for transport in [Quic, WebTransport, WebSocket, Tcp, Tls, Unix, Http, Rtmp, Srt] {
		for publish in [false, true] {
			let mut grant = Grant::new(Prefix::all(), Prefix::all());
			match publish {
				true => grant.publish.rate = Some(rate),
				false => grant.subscribe.rate = Some(rate),
			}
			let (auth, mut admissions) = Auth::embedded("test");
			let request = auth.request(transport, "/room");
			let (result, ()) = tokio::join!(auth.admit(request), async {
				admissions
					.next()
					.await
					.unwrap()
					.grant(lease::Consumer::fixed(grant.clone()));
			});
			let Err(Error::Unenforced { reason: message, .. }) = result else {
				panic!("{transport} admitted a cap it cannot enforce");
			};
			assert_eq!(message, caps::UNENFORCED, "{transport}");

			let (auth, mut admissions) = Auth::embedded("test");
			let request = auth.request(transport, "/room");
			let pacer = Pacer::new(|_| {});
			let (result, ()) = tokio::join!(auth.admit_paced(request, Some(pacer)), async {
				admissions
					.next()
					.await
					.unwrap()
					.grant(lease::Consumer::fixed(grant.clone()));
			});
			assert_eq!(result.expect("paced").caps(), Caps::of(&grant), "{transport}");

			assert!(matches!(
				Lease::new("/room", lease::Consumer::fixed(grant)),
				Err(Error::Unenforced { .. })
			));
		}
	}
}

/// A lease without in-band auth applies a re-checked cap through its pacer, and ends
/// on one without a pacer.
#[tokio::test(start_paused = true)]
async fn a_rechecked_cap_reaches_the_connection() {
	use futures_util::FutureExt;
	let rate = moq_auth::Rate::from_bps(8000).unwrap();
	let uncapped = Grant::new(Prefix::all(), Prefix::all());
	let mut capped = uncapped.clone();
	capped.subscribe.rate = Some(rate);

	let applied = Arc::new(std::sync::Mutex::new(Vec::new()));
	let record = applied.clone();
	let pacer = Pacer::new(move |caps| record.lock().unwrap().push(caps));
	let (producer, consumer) = lease::Producer::new(uncapped.clone());
	let (auth, mut admissions) = Auth::embedded("test");
	let request = auth.request(moq_auth::Transport::Quic, "/room");
	let (lease, ()) = tokio::join!(auth.admit_paced(request, Some(pacer)), async {
		admissions.next().await.unwrap().grant(consumer);
	});
	let mut lease = lease.unwrap();
	for grant in [&capped, &uncapped] {
		producer.update(grant.clone());
		assert!(lease.ended().now_or_never().is_none(), "a cap change keeps the lease");
	}
	producer.revoke(lease::Reason::Refused);
	assert_eq!(lease.ended().await, lease::Reason::Refused);
	assert_eq!(*applied.lock().unwrap(), [Caps::of(&capped), Caps::default()]);

	let (producer, consumer) = lease::Producer::new(uncapped);
	let mut lease = Lease::new("/room", consumer).unwrap();
	producer.update(capped);
	assert_eq!(lease.ended().await.to_string(), caps::UNENFORCED);
}

#[kio::test]
async fn a_gateway_lease_only_admits_caps_its_transport_enforces() {
	use futures_util::FutureExt;
	use moq_net::bandwidth::{Cap, Limit, Rate};

	let mut publish = Limit::default();
	let limits = Limits {
		publish: Some(publish.clone()),
		..Limits::default()
	};
	let mut grant = Grant::new(Prefix::all(), Prefix::all());
	grant.publish.rate = Some(moq_auth::Rate::from_bps(8000).unwrap());
	let (producer, consumer) = lease::Producer::new(grant.clone());
	let mut lease = Lease::gateway("/room", consumer, limits.clone()).unwrap();
	assert_eq!(publish.get(), Some(Cap::new(Rate::from_bps(8000))));

	grant.publish.rate = None;
	producer.update(grant.clone());
	assert!(lease.ended().now_or_never().is_none());
	assert_eq!(publish.get(), None);

	grant.subscribe.rate = Some(moq_auth::Rate::from_bps(8000).unwrap());
	assert!(matches!(
		Lease::gateway("/room", lease::Consumer::fixed(grant.clone()), limits),
		Err(Error::Unenforced { .. })
	));
	producer.update(grant);
	assert_eq!(lease.ended().await.to_string(), caps::UNENFORCED);
}

#[test]
fn exactly_one_source() {
	assert!(config(None, &[]).validate(false).is_err());
	assert!(config(Some("http://127.0.0.1:4440/"), &[""]).validate(false).is_err());
	assert!(config(Some("http://127.0.0.1:4440/"), &[]).validate(false).is_ok());
	assert!(config(None, &["anon"]).validate(false).is_ok());

	let split = Config {
		public_subscribe: prefixes(&["anon"]).into_iter().collect(),
		..Default::default()
	};
	assert!(split.validate(false).is_ok());
	let grant = split.public_grant().unwrap();
	assert_eq!(grant.subscribe.path, prefixes(&["anon"]));
	assert!(grant.publish.path.is_empty());
}

/// The public rules are rooted at `/`, like a token with an empty root, and grant a certificate
/// exactly what they grant anyone. A path they don't reach is refused, never an outage the client
/// retries, even one sharing a prefix's bytes. How prefixes narrow is `moq-auth`'s to test.
#[tokio::test]
async fn public_rules_admit_what_they_reach() {
	let init = |public: &[&str]| {
		let config = config(None, public);
		config
			.init("relay-1", &moq_tokio::tls::Connect::default(), false)
			.unwrap()
	};
	let (anon, everything) = (init(&["anon"]), init(&[""]));
	let request = |path| anon.request(moq_auth::Transport::Quic, path);
	let mut peer = moq_auth::Peer::new("edge0", "ab".repeat(32));
	peer.chain = vec!["ab".repeat(32)];
	peer.issuer = "CN=cluster".into();
	let mut certificate = request("/anon/room");
	certificate.tls = Some(peer.clone());
	for (auth, request, root, granted) in [
		(&anon, request("/"), "", "anon"),
		(&anon, request("/anon"), "anon", ""),
		(&anon, request("/anon/room"), "anon/room", ""),
		(&anon, certificate, "anon/room", ""),
		(&everything, request("/other/room"), "other/room", ""),
	] {
		let lease = auth.admit(request).await.unwrap();
		assert_eq!(lease.granted().root, Path::new(root).unwrap());
		assert_eq!(lease.granted().publish, prefixes(&[granted]).into(), "{root}");
		assert_eq!(lease.granted().subscribe, prefixes(&[granted]).into(), "{root}");
		assert_eq!(lease.granted().tier, Tier::default());
	}
	for path in ["/rooms/123", "/anonymous/room"] {
		let err = anon.admit(request(path)).await.err().expect(path);
		assert!(matches!(err, Error::Refused(_)), "{path}: {err}");
		assert_eq!(http::StatusCode::from(&err), http::StatusCode::UNAUTHORIZED);
	}
	// A certificate whose lineage could not be traced is refused before any decider sees it as a
	// bare leaf, which would hide the intermediate a server scopes by.
	peer.chain.clear();
	let mut untraced = request("/anon/room");
	untraced.tls = Some(peer);
	assert!(matches!(anon.admit(untraced).await, Err(Error::Request(_))));
}

/// An unknown `[auth]` key, such as the never-released `verifications`, fails to parse.
#[test]
fn unknown_keys_are_refused() {
	let error = toml::from_str::<Config>("url = \"http://127.0.0.1:4440/\"\nverifications = 4\n").unwrap_err();
	assert!(error.to_string().contains("verifications"), "{error}");
}

/// Public rules verify nothing, so a token is refused rather than ignored.
#[tokio::test]
async fn public_rules_refuse_a_token() {
	let auth = config(None, &[""])
		.init("relay-1", &moq_tokio::tls::Connect::default(), false)
		.unwrap();
	let mut setup = auth.request(moq_auth::Transport::Quic, "/");
	setup.token = Some(moq_auth::Token::new(moq_auth::Token::CAT, b"anything".to_vec()));
	let Err(err) = auth.admit(setup).await else {
		panic!("a token was admitted on the public grant");
	};
	assert!(matches!(err, Error::Refused(_)), "{err}");

	// A query is the client's own: the relay reads no parameter in it as a token.
	let mut query = auth.request(moq_auth::Transport::WebSocket, "/");
	query.query = Some("jwt=eyJ".into());
	assert!(auth.admit(query).await.is_ok());
}

/// A certificate admits until its chain ends, not after.
#[tokio::test]
async fn an_ended_certificate_chain_is_refused() {
	let clock = kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	let auth = config(None, &["anon"])
		.init("relay-1", &moq_tokio::tls::Connect::default(), false)
		.unwrap();
	let mut request = auth.request(moq_auth::Transport::Quic, "/anon/room");
	request.tls = Some({
		let mut peer = moq_auth::Peer::new("edge0", "ab".repeat(32));
		peer.chain = vec!["ab".repeat(32)];
		peer.expires = Some(clock.wall() + std::time::Duration::from_secs(60));
		peer
	});
	assert!(auth.admit(request.clone()).await.is_ok());
	clock.advance(std::time::Duration::from_secs(60)).unwrap();
	let Err(Error::Refused(refusal)) = auth.admit(request).await else {
		panic!("an ended chain was admitted");
	};
	assert_eq!(refusal.reason, moq_auth::refusal::Reason::Expired);
}

/// A listener with no roots trusts the leaf alone, so a client still sending its
/// expired issuer is admitted.
#[tokio::test]
async fn an_expired_issuer_is_admitted_without_roots() {
	let _clock = kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	let root_key = rind_rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
	let mut root_params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
	root_params.serial_number = Some(1u64.into());
	root_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
	root_params.not_before = rcgen::date_time_ymd(1970, 1, 1);
	root_params.not_after = rcgen::date_time_ymd(1970, 1, 2);
	let root = root_params.self_signed(&root_key).unwrap();
	let issuer = rcgen::Issuer::new(root_params, root_key);
	let key = rind_rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
	let mut leaf = rcgen::CertificateParams::new(vec!["edge0.invalid".to_string()]).unwrap();
	leaf.serial_number = Some(2u64.into());
	let leaf = leaf.signed_by(&key, &issuer).unwrap();

	let mut listen = moq_tokio::tls::Listen::default();
	listen.generate = vec!["localhost".into()];
	listen.client_auth = moq_tokio::tls::ClientAuth::Any { require: false };
	let serve = listen.load().unwrap();

	let auth = config(None, &["anon"])
		.init("relay-1", &moq_tokio::tls::Connect::default(), false)
		.unwrap();
	let mut request = auth.request(moq_auth::Transport::Quic, "/anon/room");
	request.tls = peer(&serve.peer(vec![leaf.into(), root.into()]));
	assert_eq!(
		request.tls.as_ref().unwrap().chain.len(),
		2,
		"the issuer is still listed"
	);
	auth.admit(request).await.unwrap();
}

/// The relay reports the chain the leaf provably descends from, leaf first, ending
/// at the listener root it verified against even when the client sent only its leaf.
#[test]
fn a_peer_reports_its_lineage_to_the_listener_root() {
	let root_key = rind_rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
	let mut root_params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
	root_params.serial_number = Some(1u64.into());
	root_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
	let root = root_params.self_signed(&root_key).unwrap();
	let issuer = rcgen::Issuer::new(root_params, root_key);
	let key = rind_rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
	let mut leaf = rcgen::CertificateParams::new(vec!["edge0.invalid".to_string()]).unwrap();
	leaf.serial_number = Some(2u64.into());
	let leaf = leaf.signed_by(&key, &issuer).unwrap();

	let dir = tempfile::tempdir().unwrap();
	let path = dir.path().join("root.pem");
	std::fs::write(&path, root.pem()).unwrap();
	let mut listen = moq_tokio::tls::Listen::default();
	listen.generate = vec!["localhost".into()];
	listen.client_auth = moq_tokio::tls::ClientAuth::Roots {
		roots: vec![path],
		require: false,
	};
	let serve = listen.load().unwrap();

	let peer = peer(&serve.peer(vec![leaf.into()])).unwrap();
	let root = serve.peer(vec![root.into()]).fingerprint().unwrap();
	assert_eq!(peer.chain, vec![peer.fingerprint.clone(), root]);
}

/// The embedder's answer is the session's verdict; an answer that never comes,
/// or a decider that is gone, is an outage rather than a refusal.
#[tokio::test]
async fn an_embedded_auth_admits_what_the_embedder_answers() {
	let (auth, mut admissions) = Auth::embedded("relay-1");
	let request = || auth.request(moq_auth::Transport::Quic, "/anon/room");

	let decide = async {
		let admission = admissions.next().await.expect("an admission");
		assert_eq!(admission.request.path, "/anon/room");
		admission.grant(lease::Consumer::fixed(Grant::new(prefixes(&[""]), prefixes(&[""]))));
		let admission = admissions.next().await.expect("an admission");
		admission.refuse(Error::Refused(Default::default()));
		// A grant that admits nothing is the decider's mistake, refused like a server's.
		let admission = admissions.next().await.expect("an admission");
		admission.grant(lease::Consumer::fixed(Grant::new(Prefixes::new(), Prefixes::new())));
		// Dropped without an answer.
		drop(admissions.next().await.expect("an admission"));
		admissions
	};
	let admit = async {
		let lease = auth.admit(request()).await.expect("granted");
		assert_eq!(lease.granted().root, Path::from_static("anon/room"));
		assert!(matches!(auth.admit(request()).await, Err(Error::Refused(_))));
		assert!(matches!(auth.admit(request()).await, Err(Error::Refused(_))));
		assert!(matches!(auth.admit(request()).await, Err(Error::Unavailable(_))));
	};
	let (admissions, ()) = tokio::join!(decide, admit);

	drop(admissions);
	assert!(matches!(auth.admit(request()).await, Err(Error::Unavailable(_))));
}

#[tokio::test]
async fn dropping_the_last_auth_ends_admissions() {
	use futures_util::FutureExt;

	let (auth, mut admissions) = Auth::embedded("relay-1");
	let clone = auth.clone();
	drop(auth);
	assert!(admissions.next().now_or_never().is_none(), "a clone still admits");
	drop(clone);
	assert!(admissions.next().await.is_none());
}

#[tokio::test]
async fn refuse_answers_the_admission_queue() {
	let auth = Auth::refuse("relay-1");
	let request = auth.request(moq_auth::Transport::Quic, "/anon/room");
	assert!(matches!(auth.admit(request).await, Err(Error::Refused(_))));
}

/// The session supervisor re-polls `ended` on every nudge; that must not
/// restart the countdown to `expires`.
#[kio::test]
async fn re_polling_keeps_the_expiry_deadline() {
	use std::time::Duration;

	let start = kio::clock::now();
	let mut grant = Grant::new(prefixes(&[""]), prefixes(&[""]));
	grant.expires = Some(kio::clock::wall() + Duration::from_secs(10));
	let mut lease = Lease::new("/room", lease::Consumer::fixed(grant)).unwrap();
	for _ in 0..9 {
		assert!(
			kio::clock::timeout(Duration::from_secs(1), lease.ended())
				.await
				.is_err()
		);
	}
	assert_eq!(lease.ended().await, lease::Reason::Expired);
	assert_eq!(
		kio::clock::now(),
		start.saturating_add(Duration::from_secs(10)),
		"expired at the deadline despite re-polling"
	);
}

#[kio::test]
async fn an_expired_grant_ends_at_once() {
	use std::time::Duration;

	let mut grant = Grant::new(prefixes(&[""]), prefixes(&[""]));
	grant.expires = Some(kio::clock::wall() + Duration::from_secs(1));
	let (producer, consumer) = lease::Producer::new(grant.clone());
	let mut lease = Lease::new("/room", consumer).unwrap();

	grant.expires = Some(kio::clock::wall() - Duration::from_secs(1));
	let start = kio::clock::now();
	producer.update(grant.clone());
	assert_eq!(lease.ended().await, lease::Reason::Expired);
	assert_eq!(kio::clock::now(), start, "no grace after expiry");

	// Nor is a lease taken on one already past.
	let Err(err) = Lease::new("/room", lease::Consumer::fixed(grant)) else {
		panic!("an expired grant was leased");
	};
	assert_eq!(moq_net::SessionError::from(&err), moq_net::SessionError::Expired);
}

#[test]
fn token_keeps_every_grant_prefix() {
	let mut grant = Grant::new(prefixes(&["alice"]), prefixes(&[""]));
	grant.root = Some("pid/room".into());
	grant.tier = Some("gold".into());
	grant.label = Some("project/key/123".into());
	let token = Granted::new("/vanity/room", &grant).unwrap();
	assert_eq!(token.root, Path::from_static("pid/room"));
	assert_eq!(token.publish.path, prefixes(&["alice"]));
	assert_eq!(token.subscribe.path, prefixes(&[""]));
	assert_eq!(token.tier, Tier::new(moq_net::Path::from_static("gold")));
	assert_eq!(token.label, Path::from_static("project/key/123"));

	let all = prefixes(&["lobby/chat", "alice", ""]);
	let token = Granted::new("/", &Grant::new(all.clone(), Prefixes::new())).unwrap();
	assert_eq!(token.publish.path, all);
	assert!(
		token.label.is_empty(),
		"an absent label is the empty label, not the root"
	);
}

/// A dot segment never reaches the decider, however it is spelled; a name that
/// only contains dots is an ordinary segment.
#[tokio::test]
async fn admit_refuses_dot_segments() {
	let auth = config(None, &[""])
		.init("relay-1", &moq_tokio::tls::Connect::default(), false)
		.unwrap();
	for path in ["/tenant-a/../tenant-b", "/..", "/a/.", "/a/%2e%2E/b", "/a/.%2e", "/%2E"] {
		let Err(err) = auth.admit(auth.request(moq_auth::Transport::Quic, path)).await else {
			panic!("{path} was admitted");
		};
		assert!(matches!(err, Error::Request(_)), "{path}: {err}");
	}
	for path in ["/a/...", "/.hidden", "/a/..b"] {
		auth.admit(auth.request(moq_auth::Transport::Quic, path))
			.await
			.unwrap_or_else(|err| panic!("{path}: {err}"));
	}
}

#[test]
fn token_refuses_empty_segments() {
	let all = || Grant::new(prefixes(&[""]), prefixes(&[""]));
	// The dialed URL path's one leading `/` is syntax; any other empty segment is the client's.
	assert_eq!(Granted::new("/room", &all()).unwrap().root, Path::from_static("room"));
	for dialed in ["/room/", "//room", "/room//cam"] {
		assert!(
			matches!(Granted::new(dialed, &all()), Err(Error::Request(_))),
			"{dialed}"
		);
	}

	// A grant naming one is the auth server's.
	let mut grant = all();
	grant.root = Some("room/".into());
	assert!(matches!(Granted::new("/room", &grant), Err(Error::Forbidden(_))));
}

#[test]
fn a_narrower_recheck_is_not_covered() {
	let wide = Granted::new("/room", &Grant::new(prefixes(&[""]), prefixes(&[""]))).unwrap();
	let narrow = Granted::new("/room", &Grant::new(prefixes(&["alice"]), prefixes(&[""]))).unwrap();
	let moved = Granted::new("/other", &Grant::new(prefixes(&[""]), prefixes(&[""]))).unwrap();
	let mut mounted = Grant::new(prefixes(&[""]), prefixes(&[""]));
	mounted.mounts.insert(".svc".into(), ".svc/room".into());
	let mounted = Granted::new("/room", &mounted).unwrap();
	assert_eq!(
		mounted.mounts,
		[(Path::from_static(".svc"), Path::from_static(".svc/room"))]
	);
	assert!(wide.covered_by(&wide));
	assert!(narrow.covered_by(&wide));
	assert!(!wide.covered_by(&narrow));
	assert!(!wide.covered_by(&moved));
	// A mount moves what a path resolves to, so either way it is a new scope.
	assert!(!wide.covered_by(&mounted));
	assert!(!mounted.covered_by(&wide));
}

/// Routes a session announced were recorded as a peer's or not; a re-check that
/// flips it closes the session rather than misreport them.
#[tokio::test]
async fn a_recheck_that_flips_the_link_closes() {
	let grant = Grant::new(prefixes(&[""]), prefixes(&[""]));
	let (producer, consumer) = lease::Producer::new(grant.clone());
	let mut lease = Lease::new("/", consumer).unwrap();
	assert_eq!(lease.granted().link, None);

	let mut peer = grant;
	peer.link = Some(moq_auth::Link::Peer);
	producer.update(peer.clone());
	assert_eq!(lease.ended().await.to_string(), "link changed");

	// Routes already offered to (or withheld from) the session were filtered
	// by whether it is upstream, so flipping that closes it too.
	let (producer, consumer) = lease::Producer::new(peer.clone());
	let mut lease = Lease::new("/", consumer).unwrap();
	let mut upstream = peer;
	upstream.link = Some(moq_auth::Link::Upstream);
	producer.update(upstream);
	assert_eq!(lease.ended().await.to_string(), "link changed");
}

#[test]
fn a_recheck_resolves_a_dropped_root_to_the_dialed_path() {
	let everything = || Grant::new(prefixes(&[""]), prefixes(&[""]));
	let mut aliased = everything();
	aliased.root = Some("pid/room".into());
	let token = Granted::new("/vanity/room", &aliased).unwrap();
	assert_eq!(token.root, Path::from_static("pid/room"));

	// The same alias still names the same root.
	assert_eq!(token.recheck(&aliased).unwrap().root, token.root);
	// A grant without the alias is relative to what was dialed, not to the old root.
	assert_eq!(
		token.recheck(&everything()).unwrap().root,
		Path::from_static("vanity/room")
	);
}

/// The signer and the origin agree on every root spelled with `a`, `/`, and `\` up to
/// seven bytes, so a token is never issued for a root nothing can be published at, nor
/// refused for one it can.
#[test]
fn a_signer_issues_exactly_the_roots_an_origin_publishes() {
	let config = moq_net::origin::Config::new(std::num::NonZeroU64::new(1).unwrap());
	let (origin, _driver) = moq_net::origin::Producer::new(config);
	let key = moq_auth::SigningKey::generate(moq_auth::Algorithm::HS256, None).unwrap();
	let mut frontier = vec![String::new()];
	let mut roots = frontier.clone();
	for _ in 0..7 {
		frontier = frontier
			.iter()
			.flat_map(|root| ['a', '/', '\\'].map(|c| format!("{root}{c}")))
			.collect();
		roots.extend(frontier.iter().cloned());
	}
	assert_eq!(roots.len(), 3280);
	for root in roots {
		let claims = moq_auth::Claims::default()
			.with_root(&root)
			.with_publish([moq_auth::Prefix::all()]);
		let publishes = origin
			.claim(root.as_str(), moq_net::origin::RouteOptions::hidden())
			.is_ok();
		assert_eq!(key.sign(&claims).is_ok(), publishes, "{root:?}");
	}
}

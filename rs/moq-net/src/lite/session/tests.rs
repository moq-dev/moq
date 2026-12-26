use super::*;
use crate::coding::Encode;
use crate::lite::test_transport::ScriptedSession;

#[kio::test]
async fn malformed_auth_replies_close_the_session() {
	// Unknown reply, invalid code, truncated error, and trailing body bytes.
	for script in [
		vec![99],
		vec![1, 9, 0xc0, 0, 0, 1, 0, 0, 0, 0, 0],
		vec![1, 1, 1],
		vec![1, 3, 1, 0, 0],
	] {
		malformed_auth_reply(script).await;
	}
}

/// A protocol error on a live connection must end partial receive reads before
/// waiting for them, otherwise receive draining could wait for new peer data.
#[kio::test]
async fn malformed_auth_closes_before_draining_a_partial_group_header() {
	assert_session_closes(
		ScriptedSession::per_stream(vec![vec![99]]).with_incoming_unis(vec![vec![0]]),
		Setup::default(),
	)
	.await;
}

/// After close, no stream can deliver the peer SETUP a GROUP stream waits on to read
/// its header, whether the SETUP stream was truncated or never opened.
#[kio::test]
async fn drain_ends_when_groups_wait_on_an_undeliverable_setup() {
	let version = Version::Lite07;
	let mut group = Vec::new();
	DataType::Group
		.encode(&mut crate::coding::Encoder::new(&mut group, version.into()), version)
		.unwrap();
	let mut setup = Vec::new();
	DataType::Setup
		.encode(&mut crate::coding::Encoder::new(&mut setup, version.into()), version)
		.unwrap();
	let ietf = Setup {
		ietf: true,
		..Default::default()
	};
	for unis in [vec![group.clone(), setup], vec![group]] {
		assert_session_closes(
			ScriptedSession::per_stream(vec![vec![99]]).with_incoming_unis(unis),
			ietf.clone(),
		)
		.await;
	}
}

async fn malformed_auth_reply(script: Vec<u8>) {
	// The setup token's AUTH stream is the first one the session opens.
	let transport = ScriptedSession::per_stream(vec![script]);
	let log = transport.log.clone();

	let start = start(Config {
		runtime: crate::clock::sim(),
		stats: Default::default(),
		client: true,
		limits: Default::default(),
		viewers: Default::default(),
		session: crate::driver::Transport::new(transport.clone()),
		link: None,
		setup_stream: None,
		publish: None,
		subscribe: None,
		peer_node: crate::NodeId::TEST_PEER,
		version: Version::Lite07,
		our_setup: Setup::default(),
		peer_setup: None,
		auth: crate::auth::Link::new(true),
	})
	.unwrap();
	let mut driver = start.driver;

	let res = kio::clock::timeout(
		std::time::Duration::from_secs(10),
		kio::wait(|waiter| driver.poll(waiter)),
	)
	.await
	.expect("the session outlived a malformed AUTH_ERROR");
	assert!(matches!(res, Err(Error::ProtocolViolation)), "{res:?}");
	assert_eq!(log.closes()[0].0, SessionError::ProtocolViolation.to_code());
}

/// An AUTH_OK granting nothing, forever.
fn empty_grant(version: Version) -> Vec<u8> {
	let mut grant = Vec::new();
	let mut w = crate::coding::Encoder::new(&mut grant, version.into());
	w.varint(0).unwrap();
	let prefix = w.prefix_varint();
	for _ in 0..3 {
		w.varint(0).unwrap();
	}
	w.fill(prefix).unwrap();
	grant
}

/// Run a client session on a shared handle over `transport` for five simulated seconds,
/// presenting one token, and return it after checking the session still runs.
async fn present_on_shared_handle(transport: ScriptedSession) -> crate::auth::Credential {
	let handle = crate::auth::Handle::new();
	let start = start(Config {
		runtime: crate::clock::sim(),
		stats: Default::default(),
		client: true,
		limits: Default::default(),
		viewers: Default::default(),
		session: crate::driver::Transport::new(transport),
		link: None,
		setup_stream: None,
		publish: None,
		subscribe: None,
		peer_node: crate::NodeId::TEST_PEER,
		version: Version::Lite07,
		our_setup: Setup::default(),
		peer_setup: None,
		auth: crate::auth::Link::attach(&handle, true, false).unwrap(),
	})
	.unwrap();
	let mut driver = start.driver;
	let token = handle.add(bytes::Bytes::from_static(b"token")).unwrap();

	let res = kio::clock::timeout(
		std::time::Duration::from_secs(5),
		kio::wait(|waiter| driver.poll(waiter)),
	)
	.await;
	assert!(res.is_err(), "the session ended: {res:?}");
	token
}

/// A granted token whose stream the peer resets is presented again on the same session,
/// backing off while each attempt is lost before a reply: at 0s, 1s, and 3s.
#[kio::test]
async fn a_lost_stream_is_presented_again() {
	let grant = empty_grant(Version::Lite07);
	let transport = ScriptedSession::per_stream(vec![grant.clone(), grant]);
	transport.close(crate::lite::test_transport::Close::ResetStream(
		crate::StreamError::Internal.to_code(),
	));
	let log = transport.log.clone();
	let token = present_on_shared_handle(transport).await;

	let writes = log.writes.lock().unwrap().clone();
	assert_eq!(writes.windows(5).filter(|window| *window == b"token").count(), 3);
	assert!(
		futures_util::FutureExt::now_or_never(token.closed()).is_none(),
		"a lost stream ended the token"
	);
}

/// A token whose stream the transport evicts here before any reply was not refused: the
/// peer never answered, so it is presented again rather than ended as unsupported.
#[kio::test]
async fn a_locally_evicted_stream_is_presented_again() {
	let transport = ScriptedSession::per_stream(Vec::new());
	transport.close(crate::lite::test_transport::Close::Evicted);
	let log = transport.log.clone();
	let token = present_on_shared_handle(transport).await;

	let writes = log.writes.lock().unwrap().clone();
	assert!(writes.windows(5).filter(|window| *window == b"token").count() > 1);
	assert!(
		futures_util::FutureExt::now_or_never(token.closed()).is_none(),
		"an eviction ended the token"
	);
}

/// A retry's stream that ends before its reply is lost, not a peer without AUTH: the
/// peer already answered the token, so it is presented again, backing off from the
/// refusal's delay: at 0s, 1s, and 3s.
#[kio::test]
async fn a_lost_retry_is_presented_again() {
	let version = Version::Lite07;
	let mut busy = Vec::new();
	let mut w = crate::coding::Encoder::new(&mut busy, version.into());
	w.varint(1).unwrap();
	let prefix = w.prefix_varint();
	w.varint(SessionError::TooManyRequests.to_code().into()).unwrap();
	w.bytes(b"busy").unwrap();
	w.fill(prefix).unwrap();

	// The setup token is granted and then closed, which settles it. Ours is refused
	// transiently, and every retry's stream ends without a reply.
	let transport = ScriptedSession::per_stream_eof(vec![empty_grant(version), busy]);
	let log = transport.log.clone();
	let token = present_on_shared_handle(transport).await;

	assert_eq!(log.bi_opens(), 4, "the setup token once, ours three times");
	assert!(
		futures_util::FutureExt::now_or_never(token.closed()).is_none(),
		"a lost retry ended the token"
	);
}

#[kio::test]
async fn malformed_presenter_auth_closes_the_session() {
	for script in [vec![7, 1, 2], vec![7, 1, 0, 0]] {
		let transport = ScriptedSession::new(Vec::new()).with_incoming_bidis(vec![script]);
		let log = transport.log.clone();
		let start = start(Config {
			runtime: crate::clock::sim(),
			stats: Default::default(),
			client: false,
			limits: Default::default(),
			viewers: Default::default(),
			session: crate::driver::Transport::new(transport.clone()),
			link: None,
			setup_stream: None,
			publish: None,
			subscribe: None,
			peer_node: crate::NodeId::TEST_PEER,
			version: Version::Lite07,
			our_setup: Setup::default(),
			peer_setup: None,
			auth: crate::auth::Link::new(true),
		})
		.unwrap();
		let mut driver = start.driver;
		let _ = driver.poll(&kio::Waiter::noop());
		assert_eq!(
			log.closes().first().map(|close| close.0),
			Some(SessionError::ProtocolViolation.to_code())
		);
	}
}

#[kio::test]
async fn malformed_auth_ok_closes_the_session() {
	for pattern in [
		b"*/**".as_slice(),
		b"/room",
		vec!["room"; 33].join("/").as_bytes(),
		b"\xff",
	] {
		let mut script = Vec::new();
		let mut w = crate::coding::Encoder::new(&mut script, Version::Lite07.into());
		w.varint(0).unwrap();
		let prefix = w.prefix_varint();
		w.varint(1).unwrap();
		w.bytes(pattern).unwrap();
		w.varint(0).unwrap();
		w.varint(0).unwrap();
		w.fill(prefix).unwrap();
		assert_malformed_reply_closes(script).await;
	}
	let mut script = Vec::new();
	let mut w = crate::coding::Encoder::new(&mut script, Version::Lite07.into());
	w.varint(0).unwrap();
	let prefix = w.prefix_varint();
	w.varint(0).unwrap();
	w.varint(0).unwrap();
	w.varint(1 << 53).unwrap();
	w.fill(prefix).unwrap();
	assert_malformed_reply_closes(script).await;
}

/// A reply cut off inside its declared size fails to decode, unlike a peer that
/// resets before answering.
#[kio::test]
async fn truncated_auth_reply_closes_the_session() {
	let mut script = Vec::new();
	let mut w = crate::coding::Encoder::new(&mut script, Version::Lite07.into());
	w.varint(0).unwrap();
	w.varint(4).unwrap();
	w.varint(0).unwrap();
	assert_session_closes(ScriptedSession::per_stream_eof(vec![script]), Setup::default()).await;
}

#[kio::test]
async fn malformed_auth_error_reasons_close_the_session() {
	for reason in [vec![0xff], vec![b'a'; 8193]] {
		let mut script = Vec::new();
		let mut w = crate::coding::Encoder::new(&mut script, Version::Lite07.into());
		w.varint(1).unwrap();
		let prefix = w.prefix_varint();
		w.varint(SessionError::Unauthorized.to_code().into()).unwrap();
		w.bytes(&reason).unwrap();
		w.fill(prefix).unwrap();
		assert_malformed_reply_closes(script).await;
	}
}

async fn assert_malformed_reply_closes(script: Vec<u8>) {
	assert_session_closes(ScriptedSession::per_stream(vec![script]), Setup::default()).await;
}

async fn assert_session_closes(transport: ScriptedSession, our_setup: Setup) {
	let log = transport.log.clone();
	let start = start(Config {
		runtime: crate::clock::sim(),
		stats: Default::default(),
		client: true,
		limits: Default::default(),
		viewers: Default::default(),
		session: crate::driver::Transport::new(transport.clone()),
		link: None,
		setup_stream: None,
		publish: None,
		subscribe: None,
		peer_node: crate::NodeId::TEST_PEER,
		version: Version::Lite07,
		our_setup,
		peer_setup: None,
		auth: crate::auth::Link::new(true),
	})
	.unwrap();
	let mut driver = start.driver;
	let res = kio::clock::timeout(
		std::time::Duration::from_secs(10),
		kio::wait(|waiter| driver.poll(waiter)),
	)
	.await
	.expect("the session outlived a malformed AUTH reply");
	assert!(matches!(res, Err(Error::ProtocolViolation)), "{res:?}");
	assert_eq!(log.closes()[0].0, SessionError::ProtocolViolation.to_code());
}

#[kio::test]
async fn accept_setup_does_not_wait_on_an_early_stream_header() {
	let version = Version::Lite05;
	let mut setup = Vec::new();
	DataType::Setup
		.encode(&mut crate::coding::Encoder::new(&mut setup, version.into()), version)
		.unwrap();
	Setup::default()
		.encode(&mut crate::coding::Encoder::new(&mut setup, version.into()), version)
		.unwrap();
	let session =
		crate::lite::test_transport::ScriptedSession::new(Vec::new()).with_incoming_unis(vec![Vec::new(), setup]);
	let accepted = accept_setup(&crate::driver::Transport::new(session.clone()), version)
		.await
		.unwrap();
	assert_eq!(accepted.early.len(), 1);
}

#[kio::test]
async fn accept_setup_refuses_two_incomplete_setup_streams() {
	use futures_util::FutureExt;
	let session =
		crate::lite::test_transport::ScriptedSession::new(Vec::new()).with_incoming_unis(vec![vec![1], vec![1]]);
	assert!(matches!(
		accept_setup(&crate::driver::Transport::new(session.clone()), Version::Lite05).now_or_never(),
		Some(Err(Error::ProtocolViolation))
	));
}

#[kio::test]
async fn duplicate_setup_closes_the_session() {
	for version in [Version::Lite05, Version::Lite06, Version::Lite07] {
		for complete in [false, true] {
			let mut first = Vec::new();
			DataType::Setup
				.encode(&mut crate::coding::Encoder::new(&mut first, version.into()), version)
				.unwrap();
			if complete {
				Setup::default()
					.encode(&mut crate::coding::Encoder::new(&mut first, version.into()), version)
					.unwrap();
			}
			let session = crate::lite::test_transport::ScriptedSession::new(Vec::new())
				.with_incoming_unis(vec![first.clone(), first]);
			let log = session.log.clone();
			let mut started = start(Config {
				runtime: crate::clock::sim(),
				stats: Default::default(),
				session: crate::driver::Transport::new(session.clone()),
				link: None,
				setup_stream: None,
				publish: None,
				subscribe: None,
				peer_node: crate::NodeId::TEST_PEER,
				version,
				our_setup: Setup::default(),
				peer_setup: None,
				client: false,
				auth: crate::auth::Link::new(version.has_auth()),
				limits: Default::default(),
				viewers: Default::default(),
			})
			.unwrap();
			let _ = started.driver.poll(&kio::Waiter::noop());
			assert!(
				log.closes()
					.iter()
					.any(|(code, _)| *code == SessionError::ProtocolViolation.to_code()),
				"{version:?}, complete={complete}: duplicate SETUP must close the session"
			);
		}
	}
}

/// A SETUP that fails to decode leaves nothing to wait on, since the Setup Stream is
/// already claimed.
#[kio::test]
async fn malformed_setup_closes_the_session() {
	for version in [Version::Lite05, Version::Lite06, Version::Lite07] {
		let mut truncated = Vec::new();
		DataType::Setup
			.encode(
				&mut crate::coding::Encoder::new(&mut truncated, version.into()),
				version,
			)
			.unwrap();

		// Two empty parameters with the same ID.
		let mut repeated = truncated.clone();
		let mut w = crate::coding::Encoder::new(&mut repeated, version.into());
		let prefix = w.prefix_varint();
		w.varint(2).unwrap();
		for _ in 0..2 {
			w.varint(0).unwrap();
			w.bytes(&[]).unwrap();
		}
		w.fill(prefix).unwrap();

		for (case, setup) in [("truncated", truncated), ("repeated parameter", repeated)] {
			let session = crate::lite::test_transport::ScriptedSession::eof(Vec::new()).with_incoming_unis(vec![setup]);
			let log = session.log.clone();
			let mut started = start(Config {
				runtime: crate::clock::sim(),
				stats: Default::default(),
				session: crate::driver::Transport::new(session.clone()),
				link: None,
				setup_stream: None,
				publish: None,
				subscribe: None,
				peer_node: crate::NodeId::TEST_PEER,
				version,
				our_setup: Setup::default(),
				peer_setup: None,
				client: false,
				auth: crate::auth::Link::new(version.has_auth()),
				limits: Default::default(),
				viewers: Default::default(),
			})
			.unwrap();
			let _ = started.driver.poll(&kio::Waiter::noop());
			assert!(
				log.closes()
					.iter()
					.any(|(code, _)| *code == SessionError::ProtocolViolation.to_code()),
				"{version:?}, {case}: SETUP must close the session"
			);
		}
	}
}

fn raw_session(
	transport: ScriptedSession,
	version: Version,
	client: bool,
	peer_setup: Option<AcceptedSetup>,
) -> SessionStart {
	start(Config {
		runtime: crate::clock::sim(),
		stats: Default::default(),
		client,
		session: crate::driver::Transport::new(transport.clone()),
		link: None,
		setup_stream: None,
		publish: None,
		subscribe: None,
		peer_node: crate::NodeId::TEST_PEER,
		version,
		our_setup: Setup::default(),
		peer_setup,
		auth: crate::auth::Link::new(version.has_auth()),
		limits: Default::default(),
		viewers: Default::default(),
	})
	.unwrap()
}

#[kio::test]
async fn server_setup_client_parameters_close_the_session() {
	for version in [Version::Lite05, Version::Lite06, Version::Lite07] {
		for body in [vec![1, 2, 0], vec![1, 3, 1, 0], vec![1, 3, 1, 1], vec![1, 3, 1, 3]] {
			let mut script = vec![1, body.len() as u8];
			script.extend(body);
			let transport = ScriptedSession::new(Vec::new()).with_incoming_unis(vec![script]);
			let log = transport.log.clone();
			let mut started = raw_session(transport, version, true, None);
			let _ = started.driver.poll(&kio::Waiter::noop());
			assert!(
				log.closes()
					.iter()
					.any(|(code, _)| *code == SessionError::ProtocolViolation.to_code()),
				"{version}"
			);
		}
	}
}

#[kio::test]
async fn unknown_client_role_remains_bidirectional() {
	for version in [Version::Lite05, Version::Lite06, Version::Lite07] {
		let transport = ScriptedSession::new(Vec::new()).with_incoming_unis(vec![vec![1, 4, 1, 3, 1, 3]]);
		let setup = accept_setup(&crate::driver::Transport::new(transport.clone()), version)
			.await
			.unwrap();
		assert_eq!(setup.setup.role, None);
		let log = transport.log.clone();
		let mut started = raw_session(transport, version, false, Some(setup));
		let _ = started.driver.poll(&kio::Waiter::noop());
		assert!(log.closes().is_empty(), "{version}");
	}
}

#[kio::test]
async fn malformed_probe_reports_close_the_session() {
	for version in [Version::Lite05, Version::Lite06, Version::Lite07] {
		let transport = if version.has_auth() {
			let grant = super::super::AuthReply::Ok(super::super::AuthOk {
				publish: Default::default(),
				subscribe: Default::default(),
				expires: None,
			});
			ScriptedSession::per_stream(vec![grant.encode_bytes(version).unwrap().to_vec(), vec![0]])
		} else {
			ScriptedSession::new(vec![0])
		};
		let log = transport.log.clone();
		let mut setup = vec![DataType::Setup as u8];
		setup.extend(
			Setup {
				probe: super::super::ProbeLevel::Report,
				..Default::default()
			}
			.encode_bytes(version)
			.unwrap(),
		);
		let transport = transport.with_incoming_unis(vec![setup]);
		let peer_setup = accept_setup(&Transport::new(transport.clone()), version).await.unwrap();
		let mut started = raw_session(transport, version, true, Some(peer_setup));
		let _bandwidth = started.recv_bandwidth.take().unwrap().consume();
		let _ = started.driver.poll(&kio::Waiter::noop());
		assert!(
			log.closes()
				.iter()
				.any(|(code, _)| *code == SessionError::ProtocolViolation.to_code()),
			"{version}"
		);
	}
}

#[kio::test]
async fn malformed_group_headers_remain_per_stream() {
	for version in [Version::Lite05, Version::Lite06, Version::Lite07] {
		let transport = ScriptedSession::new(Vec::new()).with_incoming_unis(vec![vec![0, 0]]);
		let log = transport.log.clone();
		let mut started = raw_session(transport, version, true, None);
		let _ = started.driver.poll(&kio::Waiter::noop());
		assert!(log.closes().is_empty(), "{version}");
		assert!(!log.stops().is_empty(), "{version}: data stream was not refused");
	}
}

// Refusing GOAWAY without credit would leave the peer unaware that we are draining.
#[kio::test]
async fn goaway_waits_for_stream_credit() {
	let transport = ScriptedSession::new(Vec::new()).without_credit();
	let log = transport.log.clone();
	let mut server = raw_session(transport.clone(), Version::Lite07, false, None);
	server.goaway.send(crate::goaway::Goaway::new()).unwrap();
	let _ = server.driver.poll(&kio::Waiter::noop());
	assert_eq!(log.bi_opens(), 0, "GOAWAY waits for stream credit");
	transport.grant_credit();
	let _ = server.driver.poll(&kio::Waiter::noop());
	// The GOAWAY and the announce interest that waited beside it.
	assert_eq!(log.bi_opens(), 2, "GOAWAY stream was not opened");
	assert!(log.closes().is_empty());
}

#[kio::test]
async fn clients_never_emit_a_goaway_redirect() {
	for version in [Version::Lite04, Version::Lite05, Version::Lite06, Version::Lite07] {
		let client = raw_session(ScriptedSession::new(Vec::new()), version, true, None);
		assert!(
			matches!(
				client
					.goaway
					.send(crate::goaway::Goaway::redirect("https://other.example/")),
				Err(Error::ProtocolViolation)
			),
			"{version}"
		);
		let server = raw_session(ScriptedSession::new(Vec::new()), version, false, None);
		assert!(
			server
				.goaway
				.send(crate::goaway::Goaway::redirect("https://other.example/"))
				.is_ok(),
			"{version}"
		);
	}
}

#[kio::test]
async fn unsupported_uni_types_stop_only_the_stream() {
	for (version, kind) in [
		(Version::Lite04, DataType::Setup as u8),
		(Version::Lite06, DataType::Announce as u8),
		(Version::Lite07, 10),
	] {
		let transport = ScriptedSession::new(Vec::new()).with_incoming_unis(vec![vec![kind]]);
		let log = transport.log.clone();
		let mut started = raw_session(transport, version, true, None);
		let _ = started.driver.poll(&kio::Waiter::noop());
		assert_eq!(
			log.stops(),
			vec![crate::StreamError::NotSupported.to_code()],
			"{version}"
		);
		assert!(log.closes().is_empty());
	}
}

#[kio::test]
async fn setup_trailing_data_closes_even_after_admission() {
	let version = Version::Lite07;
	for client in [true, false] {
		let mut script = vec![DataType::Setup as u8];
		script.extend(Setup::default().encode_bytes(version).unwrap());
		script.push(0);
		let transport = ScriptedSession::new(Vec::new()).with_incoming_unis(vec![script]);
		let log = transport.log.clone();
		let accepted = if client {
			None
		} else {
			Some(accept_setup(&Transport::new(transport.clone()), version).await.unwrap())
		};
		let mut started = raw_session(transport, version, client, accepted);
		let _ = started.driver.poll(&kio::Waiter::noop());
		assert_eq!(
			log.closes().first().map(|c| c.0),
			Some(SessionError::ProtocolViolation.to_code()),
			"client={client}"
		);
	}
}

#[kio::test]
async fn goaway_is_delivered_before_fin_and_rejects_more_bytes() {
	for trailing in [false, true] {
		let mut script = vec![super::super::ControlType::Goaway as u8, 1, 0];
		if trailing {
			script.push(0);
		}
		let transport = ScriptedSession::new(Vec::new()).with_incoming_bidis(vec![script]);
		let log = transport.log.clone();
		let mut started = raw_session(transport, Version::Lite07, true, None);
		let _ = started.driver.poll(&kio::Waiter::noop());
		assert!(started.goaway.draining());
		assert_eq!(
			log.closes().first().map(|c| c.0),
			trailing.then(|| SessionError::ProtocolViolation.to_code())
		);
	}
}

#[kio::test]
async fn setup_and_goaway_teardown_is_not_trailing_data() {
	use crate::lite::test_transport::Close;

	for end in [Close::Fin, Close::Reset] {
		let transport = ScriptedSession::new(Vec::new())
			.with_incoming_unis(vec![vec![DataType::Setup as u8, 1, 0]])
			.with_incoming_bidis(vec![vec![super::super::ControlType::Goaway as u8, 1, 0]]);
		transport.close(end);
		let log = transport.log.clone();
		let mut started = raw_session(transport, Version::Lite06, true, None);
		let _ = started.driver.poll(&kio::Waiter::noop());
		assert!(started.goaway.draining());
		assert!(log.closes().is_empty());
	}
}

#[kio::test]
async fn only_legacy_sessions_have_a_bidi_session_stream() {
	for version in [Version::Lite01, Version::Lite02] {
		let transport = ScriptedSession::new(Vec::new()).with_incoming_bidis(vec![vec![0]]);
		let log = transport.log.clone();
		let mut started = raw_session(transport, version, true, None);
		let _ = started.driver.poll(&kio::Waiter::noop());
		assert_eq!(
			log.closes().first().map(|c| c.0),
			Some(SessionError::ProtocolViolation.to_code())
		);
	}
}

#[kio::test]
async fn probe_predates_setup_advertisement() {
	for version in [Version::Lite03, Version::Lite04] {
		let transport =
			ScriptedSession::new(Vec::new()).with_incoming_bidis(vec![vec![super::super::ControlType::Probe as u8]]);
		let log = transport.log.clone();
		let mut started = raw_session(transport, version, true, None);
		let _ = started.driver.poll(&kio::Waiter::noop());
		assert!(log.resets().is_empty());
		assert!(log.closes().is_empty());
	}
}

#[kio::test]
async fn a_finished_grant_is_not_presented_again() {
	let grant = empty_grant(Version::Lite07);
	let session = ScriptedSession::per_stream_eof(vec![grant.clone(), grant]);
	let log = session.log.clone();
	let _token = present_on_shared_handle(session).await;
	assert_eq!(
		log.writes
			.lock()
			.unwrap()
			.windows(5)
			.filter(|window| *window == b"token")
			.count(),
		1
	);
	assert!(log.closes().is_empty());
}

#[kio::test]
async fn legacy_session_info_ends() {
	use crate::lite::test_transport::Close;
	for (close, expected) in [
		(Some(Close::Fin), Error::Stream(crate::StreamError::Cancel)),
		(
			Some(Close::ResetStream(crate::StreamError::Internal.to_code())),
			Error::Stream(crate::StreamError::Internal),
		),
		(None, Error::ProtocolViolation),
	] {
		let session = ScriptedSession::new(Vec::new());
		if let Some(close) = close {
			session.close(close);
		} else {
			session.push(&[0]);
		}
		let mut stream = Stream::open(&Transport::new(session), Version::Lite02).await.unwrap();
		let err = kio::wait(|waiter| poll_session_stream(&mut stream, waiter)).await;
		assert_eq!(err.stream(), expected.stream());
		assert_eq!(SessionError::from(&err), SessionError::from(&expected));
	}
}

mod lifecycle_model;

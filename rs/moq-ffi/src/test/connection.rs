//! Clients and servers over real transports: dialing, state, and reconnects.

use super::*;

/// Retry pacing fast enough for a test, retrying forever.
fn fast_backoff() -> MoqBackoff {
	MoqBackoff {
		initial: Some(Duration::from_millis(50)),
		multiplier: Some(2),
		max: MoqBound::Duration {
			value: Duration::from_millis(200),
		},
		timeout: None,
	}
}

#[tokio::test]
async fn server_client_roundtrip() {
	server_client_run_end("moq-lite-07").await;
}

#[tokio::test]
async fn server_client_run_end_draft18() {
	server_client_run_end("moq-transport-18").await;
}

#[tokio::test]
async fn server_client_run_end_draft20() {
	server_client_run_end("moq-transport-20").await;
}

#[tokio::test]
async fn server_client_run_end_draft22() {
	server_client_run_end("moq-transport-22").await;
}

/// Finished media ends cleanly. Withdrawing the broadcast ends the unfinished track with
/// a protocol-specific error. The follower finds the next run through its announcement.
async fn server_client_run_end(version: &str) {
	crate::ffi::start_host_clock();
	// Server side: bind, set a publish origin, accept incoming sessions.
	let server_origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let server = MoqServer::new(MoqServerConfig {
		versions: vec![version.into()],
		bind: Some("127.0.0.1:0".into()),
		tls: localhost_tls(),
		origins: MoqSessionOrigins::Separate {
			publish: Some(server_origin.clone()),
			consume: None,
		},
		..Default::default()
	})
	.unwrap();

	let addr = kio::clock::timeout(TIMEOUT, server.listen())
		.await
		.expect("listen timed out")
		.expect("listen failed");
	let url = format!("https://{addr}/test?foo=bar");

	let accept_server = server.clone();
	let accept = tokio::spawn(async move {
		let request = accept_server
			.accept()
			.await
			.expect("accept errored")
			.expect("accept returned None");
		assert_eq!(request.path(), "/test");
		assert_eq!(request.query().as_deref(), Some("foo=bar"));
		let core = format!("moq-ffi/{} {}", env!("CARGO_PKG_VERSION"), moq_net::IMPLEMENTATION);
		assert_eq!(request.peer_implementation(), Some(format!("app/1 wrapper/2 {core}")));
		request
			.accept(MoqSessionOrigins::default())
			.await
			.expect("handshake failed")
	});

	// Client side: connect, subscribe via a consume origin.
	let client_origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let client = MoqClient::new(MoqClientConfig {
		versions: vec![version.into()],
		tls: insecure_tls(),
		bind: Some("127.0.0.1:0".into()),
		origins: MoqSessionOrigins::Separate {
			publish: None,
			consume: Some(client_origin.clone()),
		},
		implementation: Some("app/1 wrapper/2".into()),
		..Default::default()
	})
	.unwrap();
	let cs = kio::clock::timeout(TIMEOUT, client.connect(url))
		.await
		.expect("connect timed out")
		.expect("connect failed");

	let server_session = kio::clock::timeout(TIMEOUT, accept)
		.await
		.expect("server accept timed out")
		.expect("server accept task panicked");

	// Publish a broadcast on the server side.
	let broadcast = create_announced(&server_origin, "hello");
	let init = opus_head();
	let media = MoqMediaTrackProducer::audio(
		&broadcast,
		MoqMediaTarget::Named { name: None },
		audio_init(MoqAudioFormat::opus(), init),
	)
	.unwrap();

	// Receive the announcement on the client side via the consume origin.
	let consumer = client_origin.consume();
	let announced = consumer.announced(MoqAnnounceConfig::default()).unwrap();
	let announcement = next_announced(&announced).await;
	assert_eq!(announcement.prefix, "hello");

	// Follow the path as a player does, then subscribe and verify a frame round-trips.
	let following = consumer.follow("hello".into(), None).unwrap();
	let bc = kio::clock::timeout(TIMEOUT, following.available())
		.await
		.expect("timed out waiting for the first run")
		.unwrap()
		.unwrap();
	let unfinished = broadcast
		.publish_track("unfinished".into(), Some(timed_info()))
		.unwrap();
	let unfinished_consumer = bc.subscribe_track("unfinished".into(), None).await.unwrap();
	let group = unfinished.append_group(group_frame(b"still live")).unwrap();
	group.finish().unwrap();
	assert_eq!(
		kio::clock::timeout(TIMEOUT, unfinished_consumer.read_frame())
			.await
			.expect("unfinished track read timed out")
			.unwrap()
			.unwrap()
			.payload,
		b"still live"
	);
	let catalog_consumer = MoqMediaCatalogConsumer::subscribe(&bc, Duration::ZERO).await.unwrap();
	let catalog = kio::clock::timeout(TIMEOUT, catalog_consumer.next())
		.await
		.expect("timed out waiting for catalog")
		.unwrap()
		.expect("expected a catalog");
	let (track_name, audio) = catalog.audio.iter().next().unwrap();
	let media_consumer = MoqMediaTrackConsumer::subscribe(
		&bc,
		MoqMediaTrackConfig {
			rendition: MoqRendition::Audio {
				id: track_name.clone(),
				config: audio.clone(),
			},
			subscription: None,
		},
	)
	.await
	.unwrap();

	let payload = b"hello over the wire".to_vec();
	media
		.write_frame(MoqFrame {
			payload: payload.clone(),
			timestamp: us(1_000_000),
		})
		.unwrap();

	let frame = kio::clock::timeout(TIMEOUT, next_encoded_frame(&media_consumer))
		.await
		.expect("timed out waiting for frame")
		.unwrap()
		.expect("expected a frame");
	assert_eq!(frame.payload, payload);
	assert_eq!(micros(frame.timestamp), 1_000_000);

	media.finish().unwrap();
	assert!(
		kio::clock::timeout(TIMEOUT, next_encoded_frame(&media_consumer))
			.await
			.expect("media end timed out")
			.unwrap()
			.is_none(),
		"{version}: finished media did not end cleanly"
	);
	broadcast.close().unwrap();
	let Err(error) = kio::clock::timeout(TIMEOUT, unfinished_consumer.read_frame())
		.await
		.expect("unfinished track end timed out")
	else {
		panic!("withdrawal falsely declared the unfinished track complete");
	};
	if version == "moq-lite-07" {
		assert_protocol(&error, crate::error::MoqErrorScope::Stream, MoqProtocolKind::Unroutable);
	} else {
		// The IETF PUBLISH_DONE registry has no Unroutable, so the publisher sends INTERNAL_ERROR
		// and the reader keeps it. Neither TRACK_ENDED nor an EOF fits withdrawn content.
		assert!(matches!(error, MoqError::Internal { .. }), "{version}: {error:?}");
	}
	while kio::clock::timeout(TIMEOUT, catalog_consumer.next())
		.await
		.expect("catalog end timed out")
		.unwrap()
		.is_some()
	{}
	kio::clock::timeout(TIMEOUT, bc.closed())
		.await
		.expect("broadcast end timed out")
		.unwrap();

	// The announcement, not the track's error, ends the run.
	match next_event(&announced).await {
		MoqAnnounceEvent::Absent { announce } => assert_eq!(announce.prefix, "hello"),
		other => panic!("{version}: expected the run's end, got {other:?}"),
	}

	// The follower reports the run's end, then hands out a replacement run at the same path.
	let ended = kio::clock::timeout(TIMEOUT, following.available())
		.await
		.unwrap_or_else(|_| panic!("{version}: the run's end never reached the follower"))
		.unwrap();
	assert!(ended.is_none(), "{version}: expected the run's end");
	let replacement = create_announced(&server_origin, "hello");
	let replacement_media = MoqMediaTrackProducer::audio(
		&replacement,
		MoqMediaTarget::Named { name: None },
		audio_init(MoqAudioFormat::opus(), opus_head()),
	)
	.unwrap();
	let next = kio::clock::timeout(TIMEOUT, following.available())
		.await
		.unwrap_or_else(|_| panic!("{version}: the next run was never handed out"))
		.unwrap()
		.expect("the next run, not an end");
	let next_track = subscribe_audio(&next).await;
	roundtrip(&replacement_media, &next_track, b"next run", 2_000_000).await;
	replacement_media.finish().unwrap();
	replacement.close().unwrap();
	following.cancel();

	// Exercise both shutdown paths after content ended with the session still open.
	cs.shutdown();
	cs.closed().await.unwrap();
	server_session.cancel(0);
	server.cancel();
}

/// A server relaying through one `proxy` origin forwards one client's broadcast to another
/// over moq-lite-07, which forwards only an origin's own broadcasts without it.
#[tokio::test]
async fn a_proxy_origin_relays_between_sessions() {
	crate::ffi::start_host_clock();
	const LITE_07: &str = "moq-lite-07";
	let relay = MoqOriginProducer::new(MoqOriginConfig {
		proxy: true,
		..Default::default()
	});
	let server = MoqServer::new(MoqServerConfig {
		versions: vec![LITE_07.into()],
		bind: Some("127.0.0.1:0".into()),
		tls: localhost_tls(),
		origins: MoqSessionOrigins::Shared { origin: relay.clone() },
		..Default::default()
	})
	.unwrap();
	let addr = kio::clock::timeout(TIMEOUT, server.listen())
		.await
		.expect("listen timed out")
		.expect("listen failed");
	let url = format!("https://{addr}");

	let accept_server = server.clone();
	let accept = tokio::spawn(async move {
		let mut sessions = Vec::new();
		for _ in 0..2 {
			let request = accept_server
				.accept()
				.await
				.expect("accept errored")
				.expect("accept returned None");
			sessions.push(
				request
					.accept(MoqSessionOrigins::default())
					.await
					.expect("handshake failed"),
			);
		}
		sessions
	});

	let connect = |publish: Option<Arc<MoqOriginProducer>>, consume: Option<Arc<MoqOriginProducer>>| {
		MoqClient::new(MoqClientConfig {
			versions: vec![LITE_07.into()],
			tls: insecure_tls(),
			bind: Some("127.0.0.1:0".into()),
			origins: MoqSessionOrigins::Separate { publish, consume },
			..Default::default()
		})
		.unwrap()
	};
	let source = MoqOriginProducer::new(MoqOriginConfig::default());
	let publisher = kio::clock::timeout(TIMEOUT, connect(Some(source.clone()), None).connect(url.clone()))
		.await
		.expect("publisher connect timed out")
		.expect("publisher connect failed");
	let sink = MoqOriginProducer::new(MoqOriginConfig::default());
	let viewer = kio::clock::timeout(TIMEOUT, connect(None, Some(sink.clone())).connect(url))
		.await
		.expect("viewer connect timed out")
		.expect("viewer connect failed");
	let sessions = kio::clock::timeout(TIMEOUT, accept)
		.await
		.expect("server accept timed out")
		.expect("server accept task panicked");

	let broadcast = create_announced(&source, "relayed");
	let track = broadcast.publish_track("events".into(), Some(timed_info())).unwrap();

	let following = sink.consume().follow("relayed".into(), None).unwrap();
	let relayed = kio::clock::timeout(TIMEOUT, following.available())
		.await
		.expect("the relay never forwarded the broadcast")
		.unwrap()
		.unwrap();
	let consumer = relayed.subscribe_track("events".into(), None).await.unwrap();
	track.append_group(group_frame(b"relayed")).unwrap().finish().unwrap();
	let frame = kio::clock::timeout(TIMEOUT, consumer.read_frame())
		.await
		.expect("relayed frame timed out")
		.unwrap()
		.unwrap();
	assert_eq!(frame.payload, b"relayed");

	following.cancel();
	broadcast.close().unwrap();
	for session in [&publisher, &viewer] {
		session.shutdown();
		session.closed().await.unwrap();
	}
	for session in sessions {
		session.cancel(0);
	}
	server.cancel();
}

#[tokio::test]
async fn server_client_roundtrip_auto_origin() {
	crate::ffi::start_host_clock();
	// Same shape as `server_client_roundtrip` but the client config omits
	// origins: the auto-created origin sides on
	// `MoqClientSession` are what drive publishing and subscribing.
	let server = MoqServer::new(MoqServerConfig {
		bind: Some("127.0.0.1:0".into()),
		tls: localhost_tls(),
		..Default::default()
	})
	.unwrap();

	let addr = kio::clock::timeout(TIMEOUT, server.listen())
		.await
		.expect("listen timed out")
		.expect("listen failed");
	let url = format!("https://{addr}");

	let accept_server = server.clone();
	let accept = tokio::spawn(async move {
		let request = accept_server
			.accept()
			.await
			.expect("accept errored")
			.expect("accept returned None");
		request
			.accept(MoqSessionOrigins::default())
			.await
			.expect("handshake failed")
	});

	// No configured origins, so this uses the auto-origin path.
	let client = MoqClient::new(MoqClientConfig {
		tls: insecure_tls(),
		bind: Some("127.0.0.1:0".into()),
		..Default::default()
	})
	.unwrap();
	let cs = kio::clock::timeout(TIMEOUT, client.connect(url))
		.await
		.expect("connect timed out")
		.expect("connect failed");

	let consumer = cs.consume();

	let server_session = kio::clock::timeout(TIMEOUT, accept)
		.await
		.expect("server accept timed out")
		.expect("server accept task panicked");

	// The server's default accepted-session origins are separate. Its publish side still reaches
	// the client over the session, while the server's own consumer cannot see it as a loopback.
	let broadcast = create_announced(&server_session.publish(), "hello");
	let init = opus_head();
	let media = MoqMediaTrackProducer::audio(
		&broadcast,
		MoqMediaTarget::Named { name: None },
		audio_init(MoqAudioFormat::opus(), init),
	)
	.unwrap();

	let announced = consumer.announced(MoqAnnounceConfig::default()).unwrap();
	let announcement = next_announced(&announced).await;
	assert_eq!(announcement.prefix, "hello");

	// The default session topology is isolated in both directions. A local route on the
	// client or accepted server session must not become visible through that session's consumer.
	let client_local = create_announced(&cs.publish(), "client-only");
	let client_follow = consumer.follow("client-only".into(), None).unwrap();
	assert!(
		kio::clock::timeout(Duration::from_millis(100), client_follow.available())
			.await
			.is_err(),
		"the default client origins must not loop back"
	);
	client_local.close().unwrap();

	let server_consumer = server_session.consume();
	let server_local = create_announced(&server_session.publish(), "server-only");
	let server_follow = server_consumer.follow("server-only".into(), None).unwrap();
	assert!(
		kio::clock::timeout(Duration::from_millis(100), server_follow.available())
			.await
			.is_err(),
		"the default accepted-session origins must not loop back"
	);
	server_local.close().unwrap();

	media.finish().unwrap();
	broadcast.close().unwrap();
	cs.shutdown();
	cs.closed().await.unwrap();
	server_session.cancel(0);
	server.cancel();
}

/// Every connection knob set at once still dials, so none of them is refused or misapplied.
#[tokio::test]
async fn client_connects_with_every_knob_set() {
	crate::ffi::start_host_clock();
	let server = MoqServer::new(MoqServerConfig {
		bind: Some("127.0.0.1:0".into()),
		tls: localhost_tls(),
		..Default::default()
	})
	.unwrap();
	let addr = kio::clock::timeout(TIMEOUT, server.listen())
		.await
		.expect("listen timed out")
		.expect("listen failed");
	// Pinned by fingerprint, with the SNI override naming the certificate's host.
	let url = format!("https://{addr}");

	let accept_server = server.clone();
	let accept = tokio::spawn(async move {
		let request = accept_server
			.accept()
			.await
			.expect("accept errored")
			.expect("accept returned None");
		request
			.accept(MoqSessionOrigins::default())
			.await
			.expect("handshake failed")
	});

	let client = MoqClient::new(MoqClientConfig {
		bind: Some("127.0.0.1:0".into()),
		timeout: MoqBound::Duration {
			value: Duration::from_secs(5),
		},
		race: Some(Duration::ZERO),
		resolution_delay: Some(Duration::ZERO),
		tls: MoqClientTls {
			host_name: Some("localhost".into()),
			fingerprints: server.cert_fingerprints().unwrap(),
			..Default::default()
		},
		quic: MoqQuicConfig {
			max_streams: Some(64),
			idle_timeout: MoqBound::Duration {
				value: Duration::from_secs(5),
			},
			ping_interval: None,
			gso: Some(false),
			mtu_discovery: Some(true),
			congestion_control: Some(MoqCongestionControl::cubic()),
			qlog: None,
			keylog: Some(false),
		},
		websocket: MoqWebSocketConfig {
			enabled: Some(false),
			delay: None,
		},
		..Default::default()
	})
	.unwrap();
	let session = kio::clock::timeout(TIMEOUT, client.connect(url))
		.await
		.expect("connect timed out")
		.expect("connect failed");
	let server_session = kio::clock::timeout(TIMEOUT, accept)
		.await
		.expect("server accept timed out")
		.expect("server accept task panicked");

	session.cancel(0);
	server_session.cancel(0);
	client.cancel();
	server.cancel();
}

/// Wait for a state whose phase passes `reached`.
async fn wait_phase(
	session: &MoqSession,
	reached: fn(&MoqConnectionPhase) -> bool,
) -> Result<crate::session::MoqConnectionState, MoqError> {
	let mut state = session.state();
	while !reached(&state.phase) {
		state = session.state_changed(state.revision).await?;
	}
	Ok(state)
}

/// A failing first dial ends the connect with its error rather than retrying: nothing has ever
/// connected, so the cause is likely setup.
#[tokio::test]
async fn connect_names_a_failing_first_dial() {
	// Nextest runs each test in its own process, so this one starts the runtime on a clock
	// only it moves: the dial times out when the test says, not when the host is slow.
	assert!(
		crate::ffi::start_test_clock(),
		"the runtime already started: run under nextest"
	);
	let clock = crate::ffi::test_clock().unwrap();
	let silent = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
	let addr = silent.local_addr().unwrap();
	const DIAL: Duration = Duration::from_millis(100);
	let client = MoqClient::new(MoqClientConfig {
		tls: insecure_tls(),
		bind: Some("127.0.0.1:0".into()),
		timeout: MoqBound::Duration { value: DIAL },
		websocket: MoqWebSocketConfig {
			enabled: Some(false),
			..Default::default()
		},
		..Default::default()
	})
	.unwrap();
	let url = format!("https://{addr}");
	let connecting = tokio::spawn(async move { client.connect(url).await.err() });
	// The dial fixes its deadline before it sends, so once its first packet lands, passing
	// the timeout fails it.
	kio::clock::timeout(TIMEOUT, silent.recv_from(&mut [0; 2048]))
		.await
		.unwrap()
		.unwrap();
	clock.advance(DIAL).unwrap();
	let err = kio::clock::timeout(TIMEOUT, connecting).await.unwrap().unwrap();
	assert!(matches!(err, Some(MoqError::Connect { .. })), "{err:?}");
}

/// Connects on one client dial side by side: one whose peer never answers holds up no other.
#[tokio::test]
async fn a_pending_connect_blocks_no_other_on_its_client() {
	crate::ffi::start_host_clock();
	let silent = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
	let server = MoqServer::new(MoqServerConfig {
		bind: Some("127.0.0.1:0".into()),
		tls: localhost_tls(),
		..Default::default()
	})
	.unwrap();
	let addr = kio::clock::timeout(TIMEOUT, server.listen()).await.unwrap().unwrap();
	let client = MoqClient::new(MoqClientConfig {
		tls: insecure_tls(),
		bind: Some("127.0.0.1:0".into()),
		websocket: MoqWebSocketConfig {
			enabled: Some(false),
			..Default::default()
		},
		..Default::default()
	})
	.unwrap();
	let hanging = tokio::spawn({
		let client = client.clone();
		let url = format!("https://{}", silent.local_addr().unwrap());
		async move { client.connect(url).await.err() }
	});
	kio::clock::timeout(TIMEOUT, silent.recv_from(&mut [0; 2048]))
		.await
		.unwrap()
		.unwrap();

	let connecting = tokio::spawn({
		let client = client.clone();
		let url = format!("https://{addr}");
		async move { client.connect(url).await }
	});
	let request = kio::clock::timeout(TIMEOUT, server.accept())
		.await
		.expect("the second dial waited on the first")
		.unwrap()
		.unwrap();
	let _accepted = kio::clock::timeout(TIMEOUT, request.accept(MoqSessionOrigins::default()))
		.await
		.unwrap()
		.unwrap();
	kio::clock::timeout(TIMEOUT, connecting)
		.await
		.unwrap()
		.unwrap()
		.unwrap();
	assert!(!hanging.is_finished(), "the silent peer's connect resolved");

	client.cancel();
	let err = kio::clock::timeout(TIMEOUT, hanging).await.unwrap().unwrap();
	assert!(matches!(err, Some(MoqError::Cancelled)), "{err:?}");
}

/// A WebSocket-only listener forces the HTTP dial to fall back from WebTransport.
#[tokio::test]
async fn session_transport_reports_websocket_fallback() {
	crate::ffi::start_host_clock();
	let websocket = moq_tokio::websocket::Listener::bind("127.0.0.1:0".parse().unwrap())
		.await
		.unwrap();
	let addr = websocket.local_addr().unwrap();
	let mut config = moq_tokio::server::Config::default();
	config.websocket = Some(websocket);
	let mut listener = config.init_streams().unwrap().listen().await.unwrap();
	let client = MoqClient::new(MoqClientConfig {
		tls: insecure_tls(),
		websocket: MoqWebSocketConfig {
			delay: Some(Duration::ZERO),
			..Default::default()
		},
		mode: crate::session::MoqReconnectMode::Once,
		..Default::default()
	})
	.unwrap();
	let accept = async {
		let request = listener.accept().await.unwrap();
		assert_eq!(request.transport(), moq_tokio::Transport::WebSocket);
		request.ok().await.unwrap()
	};
	let (session, _peer) = kio::clock::timeout(TIMEOUT, async {
		tokio::join!(client.connect(format!("http://{addr}")), accept)
	})
	.await
	.expect("WebSocket fallback timed out");
	let session = session.unwrap();
	assert_eq!(session.transport(), Some(MoqTransport::WebSocket));
	session.cancel(0);
}

/// The accepting side of a session reports its own lifecycle, and the client reads the
/// peer's close of a connected session as an outage it redials.
#[tokio::test]
async fn session_state_reports_an_accepted_session() {
	crate::ffi::start_host_clock();
	let server = MoqServer::new(MoqServerConfig {
		bind: Some("127.0.0.1:0".into()),
		tls: localhost_tls(),
		..Default::default()
	})
	.unwrap();
	let addr = kio::clock::timeout(TIMEOUT, server.listen()).await.unwrap().unwrap();
	let client = MoqClient::new(MoqClientConfig {
		tls: insecure_tls(),
		bind: Some("127.0.0.1:0".into()),
		websocket: MoqWebSocketConfig {
			enabled: Some(false),
			..Default::default()
		},
		mode: crate::session::redial_mode(fast_backoff()),
		..Default::default()
	})
	.unwrap();
	let url = format!("https://{addr}");
	let connecting = tokio::spawn({
		let client = client.clone();
		async move { client.connect(url).await }
	});
	let request = kio::clock::timeout(TIMEOUT, server.accept())
		.await
		.unwrap()
		.unwrap()
		.unwrap();
	let accepted = kio::clock::timeout(TIMEOUT, request.accept(MoqSessionOrigins::default()))
		.await
		.unwrap()
		.unwrap();
	// Connect resolves only once the session is established.
	let session = kio::clock::timeout(TIMEOUT, connecting)
		.await
		.unwrap()
		.unwrap()
		.unwrap();
	let connected = session.state();
	assert!(matches!(connected.phase, MoqConnectionPhase::Connected { .. }));
	assert_eq!(connected.connects, 1);
	assert_eq!(session.transport(), Some(MoqTransport::WebTransport));
	let initial_accepted = accepted.state();
	assert!(matches!(initial_accepted.phase, MoqConnectionPhase::Connected { .. }));
	assert_eq!(initial_accepted.connects, 1);
	assert_eq!(accepted.transport(), Some(request.transport()));
	assert_eq!(accepted.transport(), session.transport());
	let ending = accepted.state_changed(initial_accepted.revision);
	tokio::pin!(ending);
	assert!(
		std::future::poll_fn(|cx| std::task::Poll::Ready(ending.as_mut().poll(cx)))
			.await
			.is_pending()
	);
	accepted.cancel(0);
	let terminal = kio::clock::timeout(TIMEOUT, ending).await.unwrap().unwrap();
	assert_eq!(accepted.transport(), None);
	assert!(matches!(
		terminal.phase,
		MoqConnectionPhase::Closed { failure: Some(_) }
	));
	assert_eq!(accepted.state().revision, terminal.revision);
	assert!(accepted.state_changed(terminal.revision).await.is_err());
	// The client reported the session connected, so the peer had accepted it, and its end is
	// an outage the client redials rather than a refusal.
	let dropped = kio::clock::timeout(
		TIMEOUT,
		wait_phase(&session, |phase| {
			matches!(phase, MoqConnectionPhase::Disconnected { .. })
		}),
	)
	.await
	.unwrap()
	.unwrap();
	assert_eq!(dropped.connects, 1);
	assert_eq!(session.transport(), None);
	session.cancel(0);
	kio::clock::timeout(TIMEOUT, session.closed())
		.await
		.expect("client close timed out")
		.expect("client close failed");
	assert_eq!(session.transport(), None);
	accepted.cancel(0);
	server.cancel();
}

/// The #2609 regression: a client session must ride out a transport drop on its
/// own. The server kills the first session; after the automatic redial, a
/// broadcast published on the server still reaches the client's consume origin.
/// With the old one-shot dial this stalled silently forever.
#[tokio::test]
async fn client_reconnects_and_resumes_announcements() {
	crate::ffi::start_host_clock();
	let server_origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let server = MoqServer::new(MoqServerConfig {
		bind: Some("127.0.0.1:0".into()),
		tls: localhost_tls(),
		origins: MoqSessionOrigins::Separate {
			publish: Some(server_origin.clone()),
			consume: None,
		},
		..Default::default()
	})
	.unwrap();

	let addr = kio::clock::timeout(TIMEOUT, server.listen())
		.await
		.expect("listen timed out")
		.expect("listen failed");
	let url = format!("https://{addr}");

	// Hand the first session back to the test body (so the kill happens only after
	// the client observed the connect), and gate the second accept so the
	// disconnected state is observable: until the gate opens, the client's redial
	// has no session to complete against.
	let (first_tx, first_rx) = tokio::sync::oneshot::channel();
	let (regate_tx, regate_rx) = tokio::sync::oneshot::channel::<()>();
	let accept_server = server.clone();
	let accept = tokio::spawn(async move {
		let first = accept_server
			.accept()
			.await
			.expect("first accept errored")
			.expect("first accept returned None");
		let first = first
			.accept(MoqSessionOrigins::default())
			.await
			.expect("first handshake failed");
		if first_tx.send(first).is_err() {
			panic!("test body gone");
		}
		regate_rx.await.expect("regate dropped");

		let second = accept_server
			.accept()
			.await
			.expect("second accept errored")
			.expect("second accept returned None");
		second
			.accept(MoqSessionOrigins::default())
			.await
			.expect("second handshake failed")
	});

	let client_origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let client = MoqClient::new(MoqClientConfig {
		tls: insecure_tls(),
		bind: Some("127.0.0.1:0".into()),
		origins: MoqSessionOrigins::Separate {
			publish: None,
			consume: Some(client_origin.clone()),
		},
		// Fast retries so the test doesn't wait out the default backoff.
		mode: crate::session::redial_mode(fast_backoff()),
		..Default::default()
	})
	.unwrap();

	let cs = kio::clock::timeout(TIMEOUT, client.connect(url))
		.await
		.expect("connect timed out")
		.expect("connect failed");

	// Observe the first successful connect through the same state as its initial dial.
	let status = kio::clock::timeout(
		TIMEOUT,
		wait_phase(&cs, |phase| matches!(phase, MoqConnectionPhase::Connected { .. })),
	)
	.await
	.expect("status timed out")
	.expect("status errored");
	assert_eq!(status.connects, 1);
	let MoqConnectionPhase::Connected { version } = status.phase else {
		panic!("waited for a connect, got {:?}", status.phase);
	};
	crate::session::parse_versions(&[version]).expect("the version is spelled like the config's");

	// Kill the transport under the client, simulating a relay restart.
	// Nothing accepts the redial until the gate opens.
	let first = kio::clock::timeout(TIMEOUT, first_rx)
		.await
		.expect("first session timed out")
		.expect("accept task gone");
	// Connected means the peer accepted the session, so the drop redials rather than ending it.
	first.cancel(0);

	let status = kio::clock::timeout(
		TIMEOUT,
		wait_phase(&cs, |phase| matches!(phase, MoqConnectionPhase::Disconnected { .. })),
	)
	.await
	.expect("disconnect status timed out")
	.expect("disconnect status errored");
	// Recorded before the status moved, so the watcher woken by the drop finds why.
	assert!(
		matches!(status.phase, MoqConnectionPhase::Disconnected { failure: Some(_) }),
		"the drop must report its reason"
	);
	assert!(cs.stats().version.is_none(), "nothing is live to report a version");

	// Open the gate; the redial completes.
	regate_tx.send(()).expect("accept task gone");
	let status = kio::clock::timeout(
		TIMEOUT,
		wait_phase(&cs, |phase| matches!(phase, MoqConnectionPhase::Connected { .. })),
	)
	.await
	.expect("reconnect status timed out")
	.expect("reconnect status errored");
	assert!(cs.stats().version.is_some(), "the reconnect reports its version");
	assert_eq!(cs.transport(), Some(MoqTransport::WebTransport));

	assert_eq!(status.connects, 2, "phase and count come from one observation");

	let server_session = kio::clock::timeout(TIMEOUT, accept)
		.await
		.expect("server accept timed out")
		.expect("server accept task panicked");

	// A broadcast published only after the reconnect must reach the client.
	let broadcast = create_announced(&server_origin, "after-reconnect");

	let consumer = client_origin.consume();
	let announced = consumer.announced(MoqAnnounceConfig::default()).unwrap();
	let announcement = next_announced(&announced).await;
	assert_eq!(announcement.prefix, "after-reconnect");

	broadcast.close().unwrap();
	cs.cancel(0);
	server_session.cancel(0);
	server.cancel();
}

/// With reconnecting disabled the old contract holds: the transport's close ends
/// the session, surfacing through `closed()` instead of a redial.
#[tokio::test]
async fn one_shot_client_close_surfaces_through_closed() {
	crate::ffi::start_host_clock();
	let server = MoqServer::new(MoqServerConfig {
		bind: Some("127.0.0.1:0".into()),
		tls: localhost_tls(),
		..Default::default()
	})
	.unwrap();

	let addr = kio::clock::timeout(TIMEOUT, server.listen())
		.await
		.expect("listen timed out")
		.expect("listen failed");
	let url = format!("https://{addr}");

	let accept_server = server.clone();
	let accept = tokio::spawn(async move {
		let request = accept_server
			.accept()
			.await
			.expect("accept errored")
			.expect("accept returned None");
		request
			.accept(MoqSessionOrigins::default())
			.await
			.expect("handshake failed")
	});

	let client = MoqClient::new(MoqClientConfig {
		tls: insecure_tls(),
		bind: Some("127.0.0.1:0".into()),
		mode: crate::session::MoqReconnectMode::Once,
		..Default::default()
	})
	.unwrap();

	let cs = kio::clock::timeout(TIMEOUT, client.connect(url))
		.await
		.expect("connect timed out")
		.expect("connect failed");

	let server_session = kio::clock::timeout(TIMEOUT, accept)
		.await
		.expect("server accept timed out")
		.expect("server accept task panicked");

	server_session.cancel(7);
	kio::clock::timeout(TIMEOUT, cs.closed())
		.await
		.expect("closed timed out")
		.expect_err("a severed one-shot session must surface as an error");

	server.cancel();
}

/// A rejection at the MoQ layer refuses the first session before it is established, so connect
/// returns it; mirrors py test_server_request_close, which drives the same path through the
/// bindings.
#[tokio::test]
async fn rejected_session_fails_the_connect() {
	crate::ffi::start_host_clock();
	let server = MoqServer::new(MoqServerConfig {
		bind: Some("127.0.0.1:0".into()),
		tls: localhost_tls(),
		..Default::default()
	})
	.unwrap();

	let addr = kio::clock::timeout(TIMEOUT, server.listen())
		.await
		.expect("listen timed out")
		.expect("listen failed");
	let url = format!("https://{addr}");

	let accept_server = server.clone();
	let reject = tokio::spawn(async move {
		loop {
			let Ok(Some(request)) = accept_server.accept().await else {
				return;
			};
			request.reject_unauthorized().await.expect("reject failed");
		}
	});

	let client = MoqClient::new(MoqClientConfig {
		tls: insecure_tls(),
		bind: Some("127.0.0.1:0".into()),
		mode: crate::session::MoqReconnectMode::Once,
		..Default::default()
	})
	.unwrap();

	let err = kio::clock::timeout(TIMEOUT, client.connect(url))
		.await
		.expect("connect timed out")
		.err()
		.expect("a rejected session must fail the connect");
	assert!(err.is_auth(), "an unauthorized rejection read as {err:?}");

	reject.abort();
	server.cancel();
}

/// `MoqClient::cancel` must abort connects even when called first, reconnect
/// loop or not; the kt BindingsSmokeTest relies on this to fail fast.
#[tokio::test]
async fn cancel_before_connect_fails_fast() {
	let client = MoqClient::new(MoqClientConfig {
		tls: insecure_tls(),
		..Default::default()
	})
	.unwrap();
	client.cancel();
	let result = kio::clock::timeout(
		Duration::from_secs(5),
		client.connect("https://localhost:0/test".into()),
	)
	.await
	.expect("connect did not fail fast");
	let Err(err) = result else {
		panic!("connect must fail after cancel");
	};
	assert!(matches!(err, MoqError::Cancelled), "unexpected error: {err}");
}

/// A caller that stops waiting must not swallow the event it gave up on.
/// Dropping the future returned by a `Task::run` call used to leave the spawned
/// closure detached and still holding the state lock, so it consumed the next
/// transition into its own cursor and the retry blocked behind it, missing the
/// edge. Session `status` still sits on that path; the poll-native reads have their
/// own cancelled-call tests.
#[tokio::test]
async fn cancelled_state_wait_does_not_swallow_the_next_transition() {
	crate::ffi::start_host_clock();
	let server = MoqServer::new(MoqServerConfig {
		bind: Some("127.0.0.1:0".into()),
		tls: localhost_tls(),
		..Default::default()
	})
	.unwrap();

	let addr = kio::clock::timeout(TIMEOUT, server.listen())
		.await
		.expect("listen timed out")
		.expect("listen failed");
	let url = format!("https://{addr}");

	// Accept exactly once. Nothing serves the redial, so `Disconnected` is the
	// only transition left after the kill: if it gets eaten, nothing replaces it.
	let accept_server = server.clone();
	let accept = tokio::spawn(async move {
		let request = accept_server
			.accept()
			.await
			.expect("accept errored")
			.expect("accept returned None");
		request
			.accept(MoqSessionOrigins::default())
			.await
			.expect("handshake failed")
	});

	let client = MoqClient::new(MoqClientConfig {
		tls: insecure_tls(),
		bind: Some("127.0.0.1:0".into()),
		mode: crate::session::redial_mode(fast_backoff()),
		..Default::default()
	})
	.unwrap();

	let cs = kio::clock::timeout(TIMEOUT, client.connect(url))
		.await
		.expect("connect timed out")
		.expect("connect failed");

	let server_session = kio::clock::timeout(TIMEOUT, accept)
		.await
		.expect("server accept timed out")
		.expect("server accept task panicked");

	let status = kio::clock::timeout(
		TIMEOUT,
		wait_phase(&cs, |phase| matches!(phase, MoqConnectionPhase::Connected { .. })),
	)
	.await
	.expect("status timed out")
	.expect("status errored");

	// Give up on a status that isn't coming, once the call has parked on it: a call that
	// never reached its await would pass either way.
	let abandoned = {
		let cs = cs.clone();
		let revision = status.revision;
		spawn_parked(async move { cs.state_changed(revision).await }).await
	};
	abandoned.abort();
	match abandoned.await {
		Err(err) => assert!(err.is_cancelled()),
		Ok(status) => panic!("no transition was pending, got {status:?}"),
	}

	// Both a parked caller and one starting after the change must see the same revision.
	let parked = {
		let cs = cs.clone();
		let revision = status.revision;
		spawn_parked(async move { cs.state_changed(revision).await }).await
	};

	// The transition the abandoned call would have eaten: a disconnect, since the session was
	// accepted and so redials rather than ends.
	server_session.cancel(0);

	let disconnected = kio::clock::timeout(TIMEOUT, parked)
		.await
		.expect("the cancelled waiter swallowed the disconnect")
		.expect("waiter panicked")
		.expect("status errored");
	assert!(matches!(disconnected.phase, MoqConnectionPhase::Disconnected { .. }));
	assert_ne!(disconnected.revision, status.revision);
	let late = cs.state_changed(status.revision).await.unwrap();
	assert_eq!(late.revision, disconnected.revision);
	assert_eq!(cs.state().revision, late.revision);

	cs.cancel(0);
	server.cancel();
}

async fn one_shot_peers() -> (Arc<MoqSession>, Arc<MoqSession>, Arc<MoqServer>) {
	let server = MoqServer::new(MoqServerConfig {
		bind: Some("127.0.0.1:0".into()),
		tls: localhost_tls(),
		..Default::default()
	})
	.unwrap();
	let addr = kio::clock::timeout(TIMEOUT, server.listen())
		.await
		.expect("listen timed out")
		.expect("listen failed");
	let url = format!("https://{addr}");

	let accept_server = server.clone();
	let accept = tokio::spawn(async move {
		let request = accept_server
			.accept()
			.await
			.expect("accept errored")
			.expect("accept returned None");
		request
			.accept(MoqSessionOrigins::default())
			.await
			.expect("handshake failed")
	});

	let client = MoqClient::new(MoqClientConfig {
		tls: insecure_tls(),
		bind: Some("127.0.0.1:0".into()),
		mode: crate::session::MoqReconnectMode::Once,
		..Default::default()
	})
	.unwrap();
	let client_session = kio::clock::timeout(TIMEOUT, client.connect(url))
		.await
		.expect("connect timed out")
		.expect("connect failed");
	let server_session = kio::clock::timeout(TIMEOUT, accept)
		.await
		.expect("server accept timed out")
		.expect("server accept task panicked");
	(client_session, server_session, server)
}

fn protocol(err: MoqError) -> crate::error::MoqProtocolError {
	match err {
		MoqError::Protocol { details: protocol } => protocol,
		other => panic!("expected Protocol, got {other:?}"),
	}
}

/// A peer's session code survives the FFI: known, application, and unknown.
#[tokio::test]
async fn session_protocol_codes_cross_the_ffi() {
	crate::ffi::start_host_clock();
	use crate::error::{MoqErrorScope, MoqProtocolKind};

	for (code, kind) in [
		(0x2, MoqProtocolKind::Unauthorized),
		(64 + 404, MoqProtocolKind::App),
		(0x1f, MoqProtocolKind::Unknown),
	] {
		let (client, server_session, server) = one_shot_peers().await;
		server_session.cancel(code);
		let err = match kio::clock::timeout(TIMEOUT, client.closed())
			.await
			.expect("closed timed out")
		{
			Err(err) => err,
			Ok(()) => panic!("a session close with a code is an error"),
		};
		let protocol = protocol(err);
		assert_eq!(protocol.scope, MoqErrorScope::Session, "code {code:#x}");
		assert_eq!(protocol.code, code, "code {code:#x}");
		assert_eq!(protocol.kind, kind, "code {code:#x}");
		server.cancel();
	}
}

/// Cancelling the client aborts a connect whose first dial is still running.
#[tokio::test]
async fn cancelling_the_client_aborts_its_first_dial() {
	crate::ffi::start_host_clock();
	let silent = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
	let addr = silent.local_addr().unwrap();
	let client = MoqClient::new(MoqClientConfig {
		tls: insecure_tls(),
		bind: Some("127.0.0.1:0".into()),
		mode: crate::session::MoqReconnectMode::Once,
		websocket: MoqWebSocketConfig {
			enabled: Some(false),
			delay: None,
		},
		..Default::default()
	})
	.unwrap();
	let url = format!("https://{addr}");
	let connecting = tokio::spawn({
		let client = client.clone();
		async move { client.connect(url).await.err() }
	});
	// Its first packet shows the dial is under way.
	kio::clock::timeout(TIMEOUT, async {
		silent.set_nonblocking(true).unwrap();
		let silent = tokio::net::UdpSocket::from_std(silent).unwrap();
		silent.recv_from(&mut [0; 2048]).await.unwrap();
	})
	.await
	.unwrap();
	client.cancel();
	let err = kio::clock::timeout(TIMEOUT, connecting).await.unwrap().unwrap();
	assert!(matches!(err, Some(MoqError::Cancelled)), "{err:?}");
}

/// `MoqSession::consume_broadcast` subscribes directly over one session without waiting for announcements.
#[tokio::test(start_paused = true)]
async fn session_consume_broadcast_subscribes_directly() {
	for version in ["moq-lite-07", "moq-transport-22"] {
		let (publisher, viewer) = memory_pair(version).await;
		let origin = publisher.publish();
		let route = origin.route("direct/live".into(), MoqRouteOptions::default()).unwrap();
		let track = route
			.broadcast()
			.publish_track("data".into(), Some(timed_info()))
			.unwrap();
		let group = track.append_group(frame(us(0), b"ffi-direct")).unwrap();
		group.finish().unwrap();

		let broadcast = viewer.consume_broadcast("direct/live".into()).unwrap();
		let consumer = kio::clock::timeout(TIMEOUT, broadcast.subscribe_track("data".into(), None))
			.await
			.expect("subscribe timed out")
			.expect("subscribe succeeded");
		let received = kio::clock::timeout(TIMEOUT, consumer.read_frame())
			.await
			.expect("read_frame timed out")
			.expect("read_frame succeeded")
			.expect("frame present");
		assert_eq!(received.payload, b"ffi-direct", "{version}");

		consumer.cancel();
		track.finish().unwrap();
		route.broadcast().close().unwrap();
		route.cancel();
	}
}

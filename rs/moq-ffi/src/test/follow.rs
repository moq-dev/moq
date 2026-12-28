//! Following a path through replacements and pinned identities.

use super::*;

#[tokio::test]
async fn follow() {
	let origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let _broadcast = create_announced(&origin, "test/broadcast");

	let consumer = origin.consume();
	let announced = consumer.announced(MoqAnnounceConfig::default()).unwrap();

	let announcement = next_announced(&announced).await;

	assert_eq!(announcement.prefix, "test/broadcast");
	let _catalog = MoqMediaCatalogConsumer::subscribe(
		await_announced(&consumer, &announcement.prefix).await.as_ref(),
		Duration::ZERO,
	)
	.await
	.unwrap();
	// Finish so consumers observe a deliberate end (the canonical end for a
	// publisher; dropping without finish reads as a failure).
	_broadcast.close().unwrap();
}

/// A replacement session from the same publisher re-announces every route while the old one
/// is still open, as a GOAWAY drain does. Below lite-07 the receiver mints each session's
/// identity, so that is another identity: the next `available()` hands it out, and reading it
/// carries on past the old session's close. Lite-07 carries the publisher's own identity, so
/// there the replacement is the same broadcast.
#[tokio::test]
async fn follow_follows_a_minted_replacement() {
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
	let accepting = server.clone();
	let accept = tokio::spawn(async move {
		let mut sessions = Vec::new();
		while let Ok(Some(request)) = accepting.accept().await {
			sessions.push(
				request
					.accept(MoqSessionOrigins::default())
					.await
					.expect("handshake failed"),
			);
		}
		sessions
	});

	let broadcast = create_announced(&server_origin, "cam");
	let media = MoqMediaTrackProducer::audio(
		&broadcast,
		MoqMediaTarget::Named { name: None },
		audio_init(MoqAudioFormat::opus(), opus_head()),
	)
	.unwrap();

	let viewer = MoqOriginProducer::new(MoqOriginConfig::default());
	let connect = || async {
		let client = MoqClient::new(MoqClientConfig {
			tls: insecure_tls(),
			bind: Some("127.0.0.1:0".into()),
			origins: MoqSessionOrigins::Separate {
				publish: None,
				consume: Some(viewer.clone()),
			},
			versions: vec!["moq-lite-06".into()],
			..Default::default()
		})
		.unwrap();
		kio::clock::timeout(TIMEOUT, client.connect(url.clone()))
			.await
			.expect("connect timed out")
			.expect("connect failed")
	};

	let first = connect().await;
	let followed = viewer.consume().follow("cam".into(), None).unwrap();
	let old = kio::clock::timeout(TIMEOUT, followed.available())
		.await
		.expect("timed out waiting for the broadcast")
		.unwrap()
		.unwrap();
	let old_track = subscribe_audio(&old).await;
	roundtrip(&media, &old_track, b"before", 1_000_000).await;

	let second = connect().await;
	let fresh = kio::clock::timeout(TIMEOUT, followed.available())
		.await
		.expect("the replacement was never handed out")
		.unwrap()
		.unwrap();
	first.shutdown();
	first.closed().await.unwrap();

	let fresh_track = subscribe_audio(&fresh).await;
	roundtrip(&media, &fresh_track, b"after", 2_000_000).await;

	media.finish().unwrap();
	broadcast.close().unwrap();
	second.shutdown();
	second.closed().await.unwrap();
	server.cancel();
	drop(accept.await.unwrap());
}

/// A foreign cancel only drops the `available()` future, so a caller retrying after a timeout
/// keeps the same handle. Dropped while the identity is covered but not yet served, the retry
/// must still hand that identity out rather than wait for another.
#[tokio::test]
async fn follow_retries_a_dropped_wait() {
	let origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let dynamic = serve(&origin, "");
	let followed = origin.consume().follow("live".into(), None).unwrap();

	let waiting = followed.clone();
	let dropped = tokio::spawn(async move { waiting.available().await });
	let request = kio::clock::timeout(TIMEOUT, requested(&dynamic))
		.await
		.expect("the wait never asked for the broadcast")
		.unwrap();
	dropped.abort();
	assert!(matches!(dropped.await, Err(err) if err.is_cancelled()));

	let retry = tokio::spawn(async move { followed.available().await });
	let served = request.route(MoqRouteOptions::default()).unwrap();
	kio::clock::timeout(TIMEOUT, retry)
		.await
		.expect("the retry waited for another identity")
		.unwrap()
		.unwrap();
	served.broadcast().close().unwrap();
}

/// Another identity taking over while `available()` resolves is the one it hands out, and
/// nothing follows it. `dynamic_at` is where the route the wait first resolves through covers
/// the path: above it, the takeover's restart lands while resolving; at it, the origin holds
/// that restart. The hold runs on the FFI driver's clock, so moq-net's follow tests prove on a
/// simulated clock that the held restart never hands it out again.
async fn follow_hands_out_a_takeover_once(dynamic_at: &str) {
	let origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let dynamic = serve(&origin, dynamic_at);
	let followed = origin.consume().follow("live".into(), None).unwrap();

	let waiting = followed.clone();
	let first = tokio::spawn(async move { waiting.available().await });
	// The wait is on the dynamic route's answer when the exact path takes over under another identity.
	let _unanswered = kio::clock::timeout(TIMEOUT, requested(&dynamic))
		.await
		.expect("the wait never asked for the broadcast")
		.unwrap();
	let takeover = create_announced(&origin, "live");
	let _held = kio::clock::timeout(TIMEOUT, first)
		.await
		.expect("the takeover never resolved")
		.unwrap()
		.unwrap();

	let next = std::pin::pin!(followed.available());
	assert!(
		next.poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
			.is_pending(),
		"the takeover was handed out twice"
	);
	takeover.close().unwrap();
}

#[tokio::test]
async fn follow_hands_out_a_takeover_once_while_resolving() {
	follow_hands_out_a_takeover_once("").await;
}

#[tokio::test]
async fn follow_hands_out_a_held_takeover_once() {
	follow_hands_out_a_takeover_once("live").await;
}

/// An end is a gap that ended every request on the old route, even when a claim above the path
/// answers under the same identity. So the stream serving the path afterwards is handed out
/// again, though its identity is the one the caller still holds.
#[tokio::test]
async fn follow_hands_out_the_identity_again_after_an_end() {
	let origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let followed = origin.consume().follow("live".into(), None).unwrap();
	let options = MoqRouteOptions {
		identity: Some(MoqStableIdentity {
			id: MoqIdentity::wrap(moq_net::Identity::random()),
			epoch: 0,
		}),
		..Default::default()
	};
	let first_route = origin.route("live".into(), options.clone()).unwrap();
	let first = kio::clock::timeout(TIMEOUT, followed.available())
		.await
		.expect("timed out waiting for the broadcast")
		.unwrap()
		.unwrap();

	// The path goes unserved, then a covering claim answers under the same identity.
	first_route.withdraw().unwrap();
	let end = kio::clock::timeout(TIMEOUT, followed.available())
		.await
		.expect("timed out waiting for the end")
		.unwrap();
	assert!(end.is_none(), "the end comes first");
	let dynamic = serve(&origin, "");
	let again = tokio::spawn(async move { followed.available().await });
	let request = kio::clock::timeout(TIMEOUT, requested(&dynamic))
		.await
		.expect("the identity never asked the route above the path")
		.unwrap();
	let served = request.route(options).unwrap();

	let again = kio::clock::timeout(TIMEOUT, again)
		.await
		.expect("the identity was never handed out again")
		.unwrap()
		.unwrap()
		.expect("the identity, not an end");
	assert_eq!(
		again.inner().info().identity,
		first.inner().info().identity,
		"the claim above did not answer the same identity"
	);
	drop((served, dynamic));
	first_route.broadcast().close().unwrap();
}

/// An identity pins both resolutions to one publisher identity: a request for another one is
/// unroutable, and a follower never hands out another one taking over.
#[tokio::test]
async fn an_identity_pins_request_and_follow() {
	let origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let consumer = origin.consume();
	let identity = MoqIdentity::wrap(moq_net::Identity::random());
	let first = origin
		.route(
			"live".into(),
			MoqRouteOptions {
				identity: Some(MoqStableIdentity {
					id: identity.clone(),
					epoch: 0,
				}),
				..Default::default()
			},
		)
		.unwrap();

	let pinned = kio::clock::timeout(TIMEOUT, consumer.request("live".into(), Some(identity.clone())))
		.await
		.expect("timed out requesting the pinned identity")
		.unwrap();
	assert_eq!(pinned.inner().info().identity.as_ref(), Some(&identity.0));
	let err = kio::clock::timeout(
		TIMEOUT,
		consumer.request("live".into(), Some(MoqIdentity::wrap(moq_net::Identity::random()))),
	)
	.await
	.expect("timed out requesting another identity")
	.err()
	.expect("another identity is unroutable");
	assert_protocol(
		&err,
		crate::error::MoqErrorScope::Stream,
		crate::error::MoqProtocolKind::Unroutable,
	);
	let followed = consumer.follow("live".into(), Some(identity.clone())).unwrap();
	kio::clock::timeout(TIMEOUT, followed.available())
		.await
		.expect("timed out following the pinned identity")
		.unwrap()
		.unwrap();
	let second = origin.route("live".into(), MoqRouteOptions::default()).unwrap();
	// An unpinned request resolves the takeover and holds it, so a follower resolving it joins
	// that answer at once: one poll, which applies the takeover first, would hand it out.
	let takeover = kio::clock::timeout(TIMEOUT, consumer.request("live".into(), None))
		.await
		.expect("timed out requesting the takeover")
		.unwrap();
	assert_ne!(takeover.inner().info().identity.as_ref(), Some(&identity.0));
	// Another identity taking over ends the pinned follow, which hands out nothing else.
	let ended = kio::clock::timeout(TIMEOUT, followed.available())
		.await
		.expect("timed out waiting for the pinned follow's end")
		.unwrap();
	assert!(ended.is_none(), "the follower handed out another identity");
	let next = std::pin::pin!(followed.available());
	assert!(
		next.poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
			.is_pending(),
		"the follower handed out another identity"
	);
	drop(takeover);
	first.broadcast().close().unwrap();
	second.broadcast().close().unwrap();
}

/// A route that crossed lite-06 carries an identity its session minted. The announcement
/// reports it minted, and passing that identity back pins request and follow to its stream,
/// while its text names another, named identity that nothing serves.
#[tokio::test]
async fn a_minted_identity_pins_request_and_follow() {
	crate::ffi::start_host_clock();
	let server_origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let versions = vec!["moq-lite-06".to_string()];
	let server = MoqServer::new(MoqServerConfig {
		bind: Some("127.0.0.1:0".into()),
		tls: localhost_tls(),
		versions: versions.clone(),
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
	let accepting = server.clone();
	let accept = tokio::spawn(async move {
		let request = accepting.accept().await.unwrap().expect("a session");
		request
			.accept(MoqSessionOrigins::default())
			.await
			.expect("handshake failed")
	});
	let broadcast = create_announced(&server_origin, "live");

	let viewer = MoqOriginProducer::new(MoqOriginConfig::default());
	let client = MoqClient::new(MoqClientConfig {
		tls: insecure_tls(),
		versions,
		bind: Some("127.0.0.1:0".into()),
		origins: MoqSessionOrigins::Separate {
			publish: None,
			consume: Some(viewer.clone()),
		},
		..Default::default()
	})
	.unwrap();
	let _session = kio::clock::timeout(TIMEOUT, client.connect(format!("https://{addr}")))
		.await
		.expect("connect timed out")
		.expect("connect failed");
	let _server_session = kio::clock::timeout(TIMEOUT, accept).await.unwrap().unwrap();

	let consumer = viewer.consume();
	let announced = consumer.announced(MoqAnnounceConfig::default()).unwrap();
	let minted = next_announced(&announced).await.route.identity;
	assert!(minted.is_minted());

	let pinned = kio::clock::timeout(TIMEOUT, consumer.request("live".into(), Some(minted.clone())))
		.await
		.expect("timed out requesting the minted identity")
		.unwrap();
	assert_eq!(pinned.inner().info().identity.as_ref(), Some(&minted.0));
	let followed = consumer.follow("live".into(), Some(minted.clone())).unwrap();
	let resolved = kio::clock::timeout(TIMEOUT, followed.available())
		.await
		.expect("timed out following the minted identity")
		.unwrap()
		.expect("the minted identity");
	assert_eq!(resolved.inner().info().identity.as_ref(), Some(&minted.0));

	let named = MoqIdentity::parse(minted.text()).unwrap();
	assert_ne!(named, minted);
	let err = kio::clock::timeout(TIMEOUT, consumer.request("live".into(), Some(named)))
		.await
		.expect("timed out requesting the named text")
		.err()
		.expect("the same text, named, is another identity");
	assert_protocol(
		&err,
		crate::error::MoqErrorScope::Stream,
		crate::error::MoqProtocolKind::Unroutable,
	);
	drop(broadcast);
}

/// Dropping a handed-out handle changes nothing about the path, so the follower hands out
/// nothing until another identity takes it over. moq-net's follow tests prove on a simulated
/// clock that nothing comes past the origin's update hold either.
#[tokio::test]
async fn follow_waits_for_another_identity_after_a_dropped_takeover() {
	let origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let dynamic = serve(&origin, "live");
	let followed = origin.consume().follow("live".into(), None).unwrap();

	let waiting = followed.clone();
	let first = tokio::spawn(async move { waiting.available().await });
	let _unanswered = kio::clock::timeout(TIMEOUT, requested(&dynamic))
		.await
		.expect("the wait never asked for the broadcast")
		.unwrap();
	let takeover = create_announced(&origin, "live");
	drop(
		kio::clock::timeout(TIMEOUT, first)
			.await
			.expect("the takeover never resolved")
			.unwrap()
			.unwrap(),
	);

	let mut available = std::pin::pin!(followed.available());
	assert!(
		available
			.as_mut()
			.poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
			.is_pending(),
		"the dropped takeover was handed out again"
	);

	let next = create_announced(&origin, "live");
	kio::clock::timeout(TIMEOUT, available)
		.await
		.expect("the next identity was never handed out")
		.unwrap()
		.unwrap();
	takeover.close().unwrap();
	next.close().unwrap();
}

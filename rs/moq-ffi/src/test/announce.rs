//! Origins, routes, and the broadcasts they announce and resolve.

use super::*;

#[test]
fn origin_config_set_cache_capacity() {
	let origin = MoqOriginProducer::new(MoqOriginConfig {
		cache_capacity_bytes: Some(4096),
		..Default::default()
	});
	assert_eq!(origin.inner().config().pool.capacity(), Some(4096));
	assert_eq!(
		origin.inner().config().pool.expiry(),
		Some(moq_net::cache::DEFAULT_EXPIRY)
	);
}

#[tokio::test]
async fn route_options_reach_the_announced_route() {
	let origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let consumer = origin.consume();
	let route = origin
		.route(
			"priced-route".into(),
			MoqRouteOptions {
				cost: 9,
				..Default::default()
			},
		)
		.unwrap();

	// Reading an advertisement preserves its static production price and the route's
	// identity.
	let announced = consumer.announced(MoqAnnounceConfig::default()).unwrap();
	let info = next_announced(&announced).await.route;
	assert_eq!(info.cost, 9);
	assert_eq!(info.identity, route.identity());

	// Re-pricing changes the route in place: the listing never reports it, but a fresh
	// listing reads the new price under the same identity.
	route.set_cost(4).unwrap();
	let repriced = consumer.announced(MoqAnnounceConfig::default()).unwrap();
	let info = next_announced(&repriced).await.route;
	assert_eq!(info.cost, 4);
	assert_eq!(info.identity, route.identity());

	route.broadcast().close().unwrap();
}

#[tokio::test]
async fn route_options_name_an_identity_or_refuse() {
	let origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let consumer = origin.consume();
	let announced = consumer.announced(MoqAnnounceConfig::default()).unwrap();

	// A stable identity is served as named.
	let route = origin
		.route(
			"identity-route".into(),
			MoqRouteOptions {
				identity: Some(MoqStableIdentity {
					id: MoqIdentity::parse("cam".into()).unwrap(),
					epoch: 3,
				}),
				..Default::default()
			},
		)
		.unwrap();
	let served = route.identity();
	assert_eq!(served.text(), "cam");
	assert!(!served.is_minted());
	assert_eq!(next_announced(&announced).await.route.identity, served);

	// Even a cheaper route for the same stream cannot displace a newer epoch.
	route.set_cost(7).unwrap();
	let older = origin
		.route(
			"identity-route".into(),
			MoqRouteOptions {
				identity: Some(MoqStableIdentity { id: served, epoch: 2 }),
				..Default::default()
			},
		)
		.unwrap();
	let fresh = consumer.announced(MoqAnnounceConfig::default()).unwrap();
	assert_eq!(next_announced(&fresh).await.route.cost, 7);
	older.cancel();

	// An identity is never empty, and text never names a minted one.
	assert!(matches!(
		MoqIdentity::parse(String::new()),
		Err(MoqError::InvalidIdentity { .. })
	));
	assert!(!MoqIdentity::parse("~cam".into()).unwrap().is_minted());

	route.cancel();
}

#[tokio::test]
async fn a_new_route_at_a_path_restarts_its_followers() {
	let origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let consumer = origin.consume();
	let announced = consumer.announced(MoqAnnounceConfig::default()).unwrap();
	let following = consumer.follow("identity-route".into(), None).unwrap();
	let first = origin.route("identity-route".into(), Default::default()).unwrap();
	let announce = next_announced(&announced).await;
	assert_eq!(announce.route.identity, first.identity());
	following.available().await.unwrap().unwrap();

	// A new run of the same publisher is a new route with its own identity: followers
	// restart onto it, while the path stays listed.
	let second = origin.route("identity-route".into(), Default::default()).unwrap();
	assert_ne!(first.identity(), second.identity());
	kio::clock::timeout(TIMEOUT, following.available())
		.await
		.expect("the new identity is handed out")
		.unwrap()
		.unwrap();

	// The next listed event is the path going absent: the restart was never read, so the
	// absence retracts the identity the listing holds.
	first.withdraw().unwrap();
	second.withdraw().unwrap();
	match next_event(&announced).await {
		MoqAnnounceEvent::Absent { announce } => assert_eq!(announce.route.identity, first.identity()),
		other => panic!("expected an absence, got {other:?}"),
	}

	first.cancel();
	second.cancel();
}

/// A hidden route does not exist for anyone: nothing crosses the announce cursor and
/// nothing resolves until `announce`, locally exactly as for a peer. `follow` waits for
/// the announcement.
#[tokio::test]
async fn a_hidden_route_is_invisible_until_announced() {
	let origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let consumer = origin.consume();
	let route = origin.route("live".into(), hidden()).unwrap();

	let unroutable = kio::clock::timeout(TIMEOUT, consumer.request("live".into(), None))
		.await
		.expect("an unroutable request answers at once");
	assert!(unroutable.is_err(), "an unannounced broadcast is unroutable");

	// Creating a route updates every cursor at once, so a first poll sees anything it advertised.
	let announced = consumer.announced(MoqAnnounceConfig::default()).unwrap();
	let mut pending = std::pin::pin!(announced.next());
	let waiting = consumer.follow("live".into(), None).unwrap();
	let mut waited = std::pin::pin!(waiting.available());
	let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
	assert!(
		pending.as_mut().poll(&mut cx).is_pending(),
		"a hidden route must not advertise the path"
	);
	assert!(
		waited.as_mut().poll(&mut cx).is_pending(),
		"an unannounced broadcast must not resolve"
	);

	route.announce().unwrap();
	kio::clock::timeout(TIMEOUT, waited)
		.await
		.expect("timed out waiting for the announced broadcast")
		.expect("the announced broadcast resolves");
	let update = kio::clock::timeout(TIMEOUT, pending)
		.await
		.expect("timed out waiting for announce")
		.expect("announce reaches the cursor")
		.expect("the cursor is still open");
	assert!(
		matches!(&update, MoqAnnounceEvent::Present { announce } if announce.prefix == "live"),
		"{update:?}"
	);
	route.broadcast().close().unwrap();
}

/// Waiting for an exact path must hand the broadcast back named by that path, the base a
/// catalog's relative `broadcast` references resolve against. Implementing the wait by
/// rooting the cursor *at* the path would name it "", making the broadcast its own root, so
/// a legal `../sibling` reference would read as escaping for every binding built on this.
#[tokio::test]
async fn follow_keeps_the_requested_path() {
	let origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let consumer = origin.consume();
	let broadcast = create_announced(&origin, "a/pub");

	let announced = consumer.follow("a/pub".into(), None).unwrap();
	let waited = kio::clock::timeout(TIMEOUT, announced.available())
		.await
		.expect("timed out waiting for the announcement")
		.unwrap()
		.unwrap();
	assert_eq!(waited.inner().info().path.as_str(), "a/pub");

	// The same broadcast reached by request names itself identically.
	let requested = kio::clock::timeout(TIMEOUT, consumer.request("a/pub".into(), None))
		.await
		.expect("timed out requesting the broadcast")
		.unwrap();
	assert_eq!(requested.inner().info().path.as_str(), "a/pub");

	broadcast.close().unwrap();
}

/// A catalog rendition may name a sibling broadcast (`./source`), and the track then lives
/// there, not on the broadcast the catalog came from. Dropping the reference either fails to
/// find the track or silently decodes a same-named local one with mismatched metadata.
#[tokio::test]
async fn audio_consumer_follows_a_sibling_broadcast_reference() {
	let origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let consumer = origin.consume();

	// The catalog's broadcast deliberately has no "audio" track: only the sibling serves it.
	let catalog = create_announced(&origin, "a/pub");
	let source = create_announced(&origin, "a/source");
	let _audio = source.publish_track("audio".into(), None).unwrap();

	// Both, not just the catalog broadcast: the reference resolves against `a/source`.
	let broadcast = await_announced(&consumer, "a/pub").await;
	await_announced(&consumer, "a/source").await;

	let decoded = kio::clock::timeout(
		TIMEOUT,
		crate::audio::MoqAudioConsumer::subscribe(
			&broadcast,
			crate::audio::MoqAudioTrackConfig {
				id: "audio".into(),
				rendition: sibling_audio("./source"),
				output: audio_output(),
			},
		),
	)
	.await
	.expect("timed out subscribing to the referenced track");
	decoded.expect("the rendition's broadcast reference should resolve to the sibling");

	// Without the reference the same call has nowhere to find the track.
	let missing = kio::clock::timeout(
		TIMEOUT,
		crate::audio::MoqAudioConsumer::subscribe(
			&broadcast,
			crate::audio::MoqAudioTrackConfig {
				id: "audio".into(),
				rendition: sibling_audio(""),
				output: audio_output(),
			},
		),
	)
	.await
	.expect("timed out subscribing to the catalog broadcast");
	assert!(
		missing.is_err(),
		"the catalog broadcast does not serve the track itself"
	);

	catalog.close().unwrap();
	source.close().unwrap();
}

/// A container subscription and a group fetch take the rendition, not a track name, and follow
/// both its broadcast reference and its `track`. Every other pairing of broadcast and name serves
/// a decoy, so dropping either half of the rendition reads the wrong content.
#[tokio::test]
async fn media_consumers_follow_a_rendition_track_in_a_sibling_broadcast() {
	let origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let consumer = origin.consume();
	let catalog = create_announced(&origin, "a/pub");
	let source = create_announced(&origin, "a/source");

	let publish = |broadcast: &MoqBroadcastProducer, name: &str, payload: &'static [u8]| {
		let track = broadcast
			.with_state(|state| Ok(state.broadcast.create_track(name, timed()).unwrap()))
			.unwrap();
		let mut media = moq_mux::container::Producer::new(
			track,
			moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Data),
		);
		media
			.write(
				moq_mux::container::Frame::new(
					moq_net::Timestamp::from_micros(0).unwrap(),
					bytes::Bytes::from_static(payload),
				)
				.with_keyframe(true),
			)
			.unwrap();
		media
	};
	let _right = publish(&source, "camera", b"right");
	let _decoys = [
		publish(&source, "hd", b"wrong"),
		publish(&catalog, "hd", b"wrong"),
		publish(&catalog, "camera", b"wrong"),
	];

	let broadcast = await_announced(&consumer, "a/pub").await;
	await_announced(&consumer, "a/source").await;

	let MoqRendition::Video { mut config, .. } = rendition("hd", MoqContainer::Legacy) else {
		unreachable!()
	};
	config.broadcast = Some("./source".into());
	config.track = Some("camera".into());
	let rendition = MoqRendition::Video {
		id: "hd".into(),
		config,
	};

	let live = kio::clock::timeout(
		TIMEOUT,
		MoqMediaTrackConsumer::subscribe(
			&broadcast,
			MoqMediaTrackConfig {
				rendition: rendition.clone(),
				subscription: None,
			},
		),
	)
	.await
	.expect("timed out subscribing to the rendition")
	.unwrap();
	let frame = kio::clock::timeout(TIMEOUT, next_encoded_frame(&live))
		.await
		.expect("timed out reading the rendition")
		.unwrap()
		.expect("expected a frame");
	assert_eq!(frame.payload, b"right");

	let fetched = kio::clock::timeout(
		TIMEOUT,
		MoqMediaGroupConsumer::fetch(
			&broadcast,
			MoqMediaGroupConfig {
				rendition,
				start: 0,
				options: None,
			},
		),
	)
	.await
	.expect("timed out fetching the rendition")
	.unwrap();
	let frame = kio::clock::timeout(TIMEOUT, fetched.next())
		.await
		.expect("timed out reading the fetched group")
		.unwrap()
		.expect("expected a frame");
	assert_eq!(frame.payload, b"right");

	catalog.close().unwrap();
	source.close().unwrap();
}

/// An announcement prefix does not re-root the origin, so relative broadcast references
/// keep the same meaning as they have on the whole consumer.
#[tokio::test]
async fn followed_broadcasts_resolve_siblings_under_the_prefix() {
	let origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let consumer = origin.consume();
	let announced = consumer
		.announced(MoqAnnounceConfig {
			prefix: "a".into(),
			hidden: false,
		})
		.unwrap();

	let catalog = create_announced(&origin, "a/pub");
	let source = create_announced(&origin, "a/source");
	let _video = source.publish_track("video".into(), None).unwrap();

	// `a/source` may be announced first, so keep reading until the catalog broadcast arrives.
	let broadcast = loop {
		let announcement = next_announced(&announced).await;
		let prefix = announcement.prefix;
		assert!(
			matches!(prefix.as_str(), "a/pub" | "a/source"),
			"covered prefix should stay relative to the origin: {prefix}"
		);
		if prefix == "a/pub" {
			break await_announced(&consumer, "a/pub").await;
		}
	};

	await_announced(&consumer, "a/source").await;

	let sibling = kio::clock::timeout(TIMEOUT, broadcast.resolve(referencing(Some("./source"))))
		.await
		.expect("timed out resolving the reference")
		.unwrap();
	kio::clock::timeout(TIMEOUT, sibling.subscribe_track("video".into(), None))
		.await
		.expect("timed out subscribing on the resolved broadcast")
		.unwrap();

	catalog.close().unwrap();
	source.close().unwrap();
}

/// A prefix lists itself and what lies beneath it, and refuses a wildcard loudly.
#[tokio::test]
async fn announced_lists_a_prefix_and_refuses_a_wildcard() {
	let origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let consumer = origin.consume();
	let announced = consumer
		.announced(MoqAnnounceConfig {
			prefix: "room/alice".into(),
			hidden: false,
		})
		.unwrap();
	let _other = create_announced(&origin, "room/bob/chat");
	let _chat = create_announced(&origin, "room/alice/chat");
	assert_eq!(next_announced(&announced).await.prefix, "room/alice/chat");

	let wildcard = consumer.announced(MoqAnnounceConfig {
		prefix: "room/*".into(),
		hidden: false,
	});
	assert!(matches!(wildcard, Err(MoqError::InvalidPrefix { .. })));
}

/// A `.`-named broadcast is listed only when the config opts in or the prefix names it.
#[tokio::test]
async fn announced_hides_dot_paths_unless_asked() {
	let origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let consumer = origin.consume();
	let _stats = create_announced(&origin, ".stats/node");
	let _cam = create_announced(&origin, "cam");

	for (prefix, hidden, expected) in [
		("", false, "cam"),
		("", true, ".stats/node"),
		(".stats", false, ".stats/node"),
	] {
		let announced = consumer
			.announced(MoqAnnounceConfig {
				prefix: prefix.into(),
				hidden,
			})
			.unwrap();
		// Updates arrive in path order, and `.` sorts before letters.
		let update = next_announced(&announced).await;
		assert_eq!(update.prefix, expected, "prefix {prefix:?}, hidden {hidden}");
	}
}

/// A broadcast consumed straight from a local producer has no origin, so a rendition naming a
/// sibling names nothing. Reporting that beats silently reading the catalog's own broadcast.
#[tokio::test]
async fn resolve_rejects_a_reference_without_an_origin() {
	let broadcast = moq_net::broadcast::Info::new().produce();
	let _audio = broadcast.create_track("audio", timed()).unwrap();
	let consumer = MoqBroadcastConsumer::new(broadcast.consume());

	// An absent or empty reference still names this broadcast, so it needs no origin. A reference
	// made only of slashes is refused rather than read as the empty one.
	consumer.resolve(referencing(None)).await.unwrap();
	consumer.resolve(referencing(Some(""))).await.unwrap();
	assert!(consumer.resolve(referencing(Some("/"))).await.is_err());

	// Reported in normalized form, matching `EscapingBroadcast` and libmoq: it names what the
	// resolver actually tried to reach, not the caller's spelling of it.
	match consumer.resolve(referencing(Some("./source"))).await {
		Err(MoqError::UnresolvableBroadcast { reason: reference }) => assert_eq!(reference, "source"),
		Err(err) => panic!("wrong error for an unresolvable reference: {err:?}"),
		Ok(_) => panic!("a standalone broadcast cannot resolve a sibling"),
	}
}

/// A resolved sibling carries the origin too, so its own catalog's references keep resolving.
#[tokio::test]
async fn resolve_returns_a_broadcast_that_resolves_further_references() {
	let origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let consumer = origin.consume();

	let catalog = create_announced(&origin, "a/pub");
	let source = create_announced(&origin, "a/source");
	let _video = source.publish_track("video".into(), None).unwrap();

	let broadcast = await_announced(&consumer, "a/pub").await;
	await_announced(&consumer, "a/source").await;

	let sibling = kio::clock::timeout(TIMEOUT, broadcast.resolve(referencing(Some("./source"))))
		.await
		.expect("timed out resolving the reference")
		.unwrap();
	assert_eq!(sibling.inner().info().path.as_str(), "a/source");

	// The sibling is a full consumer: the referenced track subscribes on it directly.
	kio::clock::timeout(TIMEOUT, sibling.subscribe_track("video".into(), None))
		.await
		.expect("timed out subscribing on the resolved broadcast")
		.unwrap();

	// And it can follow a reference of its own, back to where we started.
	let back = kio::clock::timeout(TIMEOUT, sibling.resolve(referencing(Some("./pub"))))
		.await
		.expect("timed out resolving back")
		.unwrap();
	assert_eq!(back.inner().info().path.as_str(), "a/pub");

	catalog.close().unwrap();
	source.close().unwrap();
}

#[tokio::test]
async fn announce_and_withdraw_toggle_discovery() {
	let origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let consumer = origin.consume();
	let route = origin.route("live".into(), MoqRouteOptions::default()).unwrap();

	// The consumer observes the flag through the announce stream: an active
	// announcement, then its retraction.
	let announced = consumer.announced(MoqAnnounceConfig::default()).unwrap();
	async fn wait_live(announced: &MoqAnnounceConsumer, active: bool) -> MoqAnnounce {
		loop {
			match next_event(announced).await {
				MoqAnnounceEvent::Present { announce } if active && announce.prefix == "live" => return announce,
				MoqAnnounceEvent::Absent { announce } if !active && announce.prefix == "live" => return announce,
				_ => {}
			}
		}
	}
	assert_eq!(wait_live(&announced, true).await.route.identity, route.identity());

	route.withdraw().unwrap();
	wait_live(&announced, false).await;

	// Withdrawn for local consumers exactly as for peers.
	let unroutable = kio::clock::timeout(TIMEOUT, consumer.request("live".into(), None))
		.await
		.expect("an unroutable request answers at once");
	assert!(unroutable.is_err(), "a withdrawn broadcast is unroutable");

	// Announcing again brings the same stream back.
	route.announce().unwrap();
	assert_eq!(wait_live(&announced, true).await.route.identity, route.identity());
	kio::clock::timeout(TIMEOUT, consumer.request("live".into(), None))
		.await
		.expect("timed out requesting the reannounced broadcast")
		.expect("a reannounced broadcast resolves");

	route.broadcast().close().unwrap();
}

/// The route alone keeps its broadcast announced: dropping the broadcast handle retracts
/// nothing, while dropping or cancelling the route retracts it and its broadcast lives on.
#[tokio::test]
async fn the_route_keeps_its_broadcast_announced() {
	let origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let consumer = origin.consume();
	let live = origin.route("live".into(), MoqRouteOptions::default()).unwrap();
	let broadcast = live.broadcast();
	assert!(Arc::ptr_eq(&broadcast, &live.broadcast()));
	drop(broadcast);
	await_announced(&consumer, "live").await;

	let dropped = origin.route("dropped".into(), MoqRouteOptions::default()).unwrap();
	let dropped_broadcast = dropped.broadcast();
	await_announced(&consumer, "dropped").await;
	drop(dropped);
	let cancelled = origin.route("cancelled".into(), MoqRouteOptions::default()).unwrap();
	let cancelled_broadcast = cancelled.broadcast();
	await_announced(&consumer, "cancelled").await;
	cancelled.cancel();
	assert!(matches!(cancelled.announce(), Err(MoqError::Cancelled)));
	for path in ["dropped", "cancelled"] {
		let unroutable = kio::clock::timeout(TIMEOUT, consumer.request(path.into(), None))
			.await
			.expect("an unroutable request answers at once");
		assert!(unroutable.is_err(), "a retracted route is unroutable");
	}
	for broadcast in [dropped_broadcast, cancelled_broadcast] {
		broadcast.publish_track("data".into(), None).unwrap();
		broadcast.close().unwrap();
	}

	live.broadcast().close().unwrap();
	let unroutable = kio::clock::timeout(TIMEOUT, consumer.request("live".into(), None))
		.await
		.expect("an unroutable request answers at once");
	assert!(unroutable.is_err(), "a closed broadcast is unroutable");
}

/// A route outliving its closed broadcast cannot announce, re-price, or withdraw the route
/// that replaced it at the same path.
#[tokio::test]
async fn a_closed_route_leaves_its_replacement_alone() {
	let origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let consumer = origin.consume();
	let stale = origin.route("live".into(), MoqRouteOptions::default()).unwrap();
	stale.broadcast().close().unwrap();

	let replacement = origin.route("live".into(), MoqRouteOptions::default()).unwrap();
	assert!(matches!(stale.announce(), Err(MoqError::Closed)));
	assert!(matches!(stale.set_cost(1), Err(MoqError::Closed)));
	stale.withdraw().unwrap();
	kio::clock::timeout(TIMEOUT, consumer.request("live".into(), None))
		.await
		.expect("timed out requesting the replacement")
		.expect("the replacement still resolves");

	replacement.broadcast().close().unwrap();
}

#[tokio::test]
async fn finish_unpublishes() {
	let origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let consumer = origin.consume();
	let broadcast = create_announced(&origin, "live");

	let announced = consumer.follow("live".into(), None).unwrap();
	kio::clock::timeout(TIMEOUT, announced.available())
		.await
		.expect("timed out waiting for the announcement")
		.unwrap()
		.unwrap();

	// A graceful finish detaches immediately; the path stops resolving. Removal is
	// asynchronous, so poll until it takes effect.
	broadcast.close().unwrap();
	let removed = kio::clock::timeout(TIMEOUT, async {
		loop {
			if consumer.request("live".into(), None).await.is_err() {
				return;
			}
			kio::clock::sleep(std::time::Duration::from_millis(10)).await;
		}
	})
	.await;
	assert!(removed.is_ok(), "close should unpublish the broadcast");
}

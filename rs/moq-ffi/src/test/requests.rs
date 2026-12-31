//! Serving track and broadcast requests as they arrive.

use super::*;

#[tokio::test]
async fn track_request_demand_ends_on_rejection() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let dynamic = broadcast.requests().unwrap();
	let consumer = broadcast.consume().unwrap();
	let subscribe = tokio::spawn(async move { consumer.subscribe_track_ordered("events".into(), None).await });
	let request = dynamic.requested_track().await.unwrap().expect("the requests ended");
	let demand = request.demand().unwrap();
	request.reject(404).unwrap();
	assert!(subscribe.await.unwrap().is_err());
	assert!(demand.until_wanted().await.is_err());
	assert!(matches!(request.demand(), Err(MoqError::AlreadyResponded)));
}

#[tokio::test]
async fn dynamic_track_request() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let dynamic = broadcast.requests().unwrap();
	let consumer = broadcast.consume().unwrap();

	// The subscribe stays pending until the request is accepted below, so run it on a
	// concurrent task.
	let subscribe = {
		let consumer = consumer.clone();
		tokio::spawn(async move { consumer.subscribe_track_ordered("events".into(), None).await })
	};

	let request = kio::clock::timeout(TIMEOUT, dynamic.requested_track())
		.await
		.expect("timed out waiting for requested track")
		.unwrap()
		.expect("the requests ended");
	assert_eq!(request.name().unwrap(), "events");

	// Accept the request as a raw track (which unblocks the subscribe), then write.
	let track = request.accept(Some(timed_info())).unwrap();
	let payload = b"hello dynamic track".to_vec();
	track
		.write_frame(MoqFrame {
			payload: payload.clone(),
			timestamp: us(0),
		})
		.unwrap();

	let track_consumer = kio::clock::timeout(TIMEOUT, subscribe)
		.await
		.expect("timed out waiting for subscribe")
		.expect("subscribe task panicked")
		.unwrap();

	let frame = kio::clock::timeout(TIMEOUT, track_consumer.read_frame())
		.await
		.expect("timed out waiting for dynamic track frame")
		.unwrap()
		.expect("expected a frame");

	assert_eq!(frame.payload, payload);
	assert_eq!(micros(frame.timestamp), 0);
	track.finish().unwrap();
}

#[tokio::test]
async fn dynamic_track_request_can_abort() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let dynamic = broadcast.requests().unwrap();
	let consumer = broadcast.consume().unwrap();

	// The subscribe stays pending until the request is resolved; aborting an
	// unaccepted request rejects it, so the subscribe fails instead of succeeding.
	let subscribe = {
		let consumer = consumer.clone();
		tokio::spawn(async move { consumer.subscribe_track_ordered("unknown".into(), None).await })
	};

	let track = kio::clock::timeout(TIMEOUT, dynamic.requested_track())
		.await
		.expect("timed out waiting for requested track")
		.unwrap()
		.expect("the requests ended");

	track.reject(404).unwrap();
	assert!(matches!(track.name(), Err(MoqError::AlreadyResponded)));

	let result = kio::clock::timeout(TIMEOUT, subscribe)
		.await
		.expect("timed out waiting for subscribe")
		.expect("subscribe task panicked");
	assert!(result.is_err(), "subscribe to a rejected track should fail");
}

#[tokio::test]
async fn requested_track_keeps_its_name() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let dynamic = broadcast.requests().unwrap();
	let consumer = broadcast.consume().unwrap();
	let subscribe = tokio::spawn(async move {
		MoqMediaTrackConsumer::subscribe(
			&consumer,
			MoqMediaTrackConfig {
				rendition: rendition("requested", crate::media::MoqContainer::Legacy),
				subscription: None,
			},
		)
		.await
	});

	let request = kio::clock::timeout(TIMEOUT, dynamic.requested_track())
		.await
		.expect("timed out waiting for requested track")
		.unwrap()
		.expect("the requests ended");

	let media = MoqMediaTrackProducer::video(
		&broadcast,
		MoqMediaTarget::Requested {
			request: request.clone(),
		},
		video_init(MoqVideoFormat::h264(), h264_init()),
	)
	.unwrap();
	assert_eq!(media.demand().unwrap().name(), "requested");
	subscribe.abort();
}

/// An answered request refuses a second answer as such, and one whose answer failed after taking
/// it reports that failure rather than looking answered.
#[tokio::test]
async fn a_track_request_reports_its_answer() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let dynamic = broadcast.requests().unwrap();
	let consumer = broadcast.consume().unwrap();
	let subscribe = |name: &'static str| {
		let consumer = consumer.clone();
		tokio::spawn(async move { consumer.subscribe_track_ordered(name.into(), None).await })
	};
	let _first = subscribe("first");
	let first = kio::clock::timeout(TIMEOUT, dynamic.requested_track())
		.await
		.unwrap()
		.unwrap()
		.expect("the requests ended");
	first.accept(None).unwrap();
	let rejected = first.reject(0);

	let _second = subscribe("second");
	let second = kio::clock::timeout(TIMEOUT, dynamic.requested_track())
		.await
		.unwrap()
		.unwrap()
		.expect("the requests ended");
	let failed = MoqMediaTrackProducer::audio(
		&broadcast,
		MoqMediaTarget::Requested {
			request: second.clone(),
		},
		audio_init(MoqAudioFormat::opus(), vec![1, 2, 3]),
	);
	let failed = failed.map(|_| ());
	assert!(matches!(failed, Err(MoqError::Codec { .. })), "{failed:?}");
	let later = second.reject(0);
	assert!(matches!(rejected, Err(MoqError::AlreadyResponded)), "{rejected:?}");
	// The saved failure is the import's own error, reason included.
	assert_eq!(format!("{later:?}"), format!("{failed:?}"));
}

#[tokio::test]
async fn dynamic_track_request_can_publish_media() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let dynamic = broadcast.requests().unwrap();
	let consumer = broadcast.consume().unwrap();
	let catalog_consumer = MoqMediaCatalogConsumer::subscribe(&consumer, Duration::ZERO)
		.await
		.unwrap();

	// Importing onto the request accepts it (at the media timescale), which is what
	// unblocks the media subscribe, so it runs on a concurrent task until then.
	let subscribe = {
		let consumer = consumer.clone();
		tokio::spawn(async move {
			MoqMediaTrackConsumer::subscribe(
				&consumer,
				MoqMediaTrackConfig {
					rendition: rendition("requested-audio", crate::media::MoqContainer::Legacy),
					subscription: None,
				},
			)
			.await
		})
	};

	let track = kio::clock::timeout(TIMEOUT, dynamic.requested_track())
		.await
		.expect("timed out waiting for requested track")
		.unwrap()
		.expect("the requests ended");
	assert_eq!(track.name().unwrap(), "requested-audio");

	let media = MoqMediaTrackProducer::audio(
		&broadcast,
		MoqMediaTarget::Requested { request: track.clone() },
		audio_init(MoqAudioFormat::opus(), opus_head()),
	)
	.unwrap();
	assert_eq!(media.demand().unwrap().name(), "requested-audio");
	assert!(matches!(track.name(), Err(MoqError::AlreadyResponded)));

	let media_consumer = kio::clock::timeout(TIMEOUT, subscribe)
		.await
		.expect("timed out waiting for subscribe")
		.expect("subscribe task panicked")
		.unwrap();

	let catalog = kio::clock::timeout(TIMEOUT, catalog_consumer.next())
		.await
		.expect("timed out waiting for catalog")
		.unwrap()
		.expect("expected a catalog");
	let audio = catalog
		.audio
		.get("requested-audio")
		.expect("requested track should be in catalog");
	assert_eq!(audio.codec, "opus");
	assert_eq!(audio.sample_rate, 48000);
	assert_eq!(audio.channel_count, 2);

	let payload = b"dynamic opus frame".to_vec();
	media
		.write_frame(MoqFrame {
			payload: payload.clone(),
			timestamp: us(20_000),
		})
		.unwrap();

	let frame = kio::clock::timeout(TIMEOUT, next_encoded_frame(&media_consumer))
		.await
		.expect("timed out waiting for media frame")
		.unwrap()
		.expect("expected a frame");
	assert_eq!(frame.payload, payload);
	assert_eq!(micros(frame.timestamp), 20_000);

	media.discontinuity().unwrap();
	media.finish(None).unwrap();
	assert!(matches!(media.discontinuity(), Err(MoqError::Closed)));
}

#[tokio::test]
async fn dynamic_broadcast_request() {
	let origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let dynamic = serve(&origin, "");
	let consumer = origin.consume();

	let requesting = {
		let consumer = consumer.clone();
		tokio::spawn(async move { consumer.request("dynamic/broadcast".into(), None).await })
	};

	let request = kio::clock::timeout(TIMEOUT, requested(&dynamic))
		.await
		.expect("timed out waiting for requested broadcast")
		.unwrap();
	assert_eq!(request.path().unwrap(), "dynamic/broadcast");

	let job = request.route(hidden()).unwrap();
	let served = job.broadcast();
	let track = served.publish_track("status".into(), Some(timed_info())).unwrap();
	// Only announce answers the requester, under the job's own identity and after admission.
	let identity = job.identity();
	let routing = dynamic.identity();
	assert_ne!(identity, routing, "the job took the claim's identity");
	job.announce().unwrap();
	// A re-price keeps the identity the answer was announced under.
	job.set_cost(7).unwrap();
	assert_eq!(job.identity(), identity);
	assert!(matches!(request.path(), Err(MoqError::AlreadyResponded)));

	let broadcast = kio::clock::timeout(TIMEOUT, requesting)
		.await
		.expect("timed out waiting for requested broadcast result")
		.expect("request task panicked")
		.unwrap();

	let track_consumer = broadcast.subscribe_track_ordered("status".into(), None).await.unwrap();
	let payload = b"served dynamically".to_vec();
	track
		.write_frame(MoqFrame {
			payload: payload.clone(),
			timestamp: us(20_000),
		})
		.unwrap();

	let frame = kio::clock::timeout(TIMEOUT, track_consumer.read_frame())
		.await
		.expect("timed out waiting for dynamic broadcast frame")
		.unwrap()
		.expect("expected a frame");
	assert_eq!(frame.payload, payload);
	assert_eq!(micros(frame.timestamp), 20_000);

	// The job's end leaves the claim's identity as it is.
	track.finish().unwrap();
	served.close().unwrap();
	job.cancel();
	assert_eq!(job.identity(), identity);
	assert_eq!(dynamic.identity(), routing);
}

/// A prefix serves requests beneath it; cancelling the handle
/// rejects what it parked and later requests are unroutable.
#[tokio::test]
async fn dynamic_serves_a_request_under_a_prefix() {
	let origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let consumer = origin.consume();
	let dynamic = serve(&origin, "live");

	let requesting = {
		let consumer = consumer.clone();
		tokio::spawn(async move { consumer.request("live/cam".into(), None).await })
	};
	let request = kio::clock::timeout(TIMEOUT, requested(&dynamic))
		.await
		.expect("timed out waiting for the prefix request")
		.unwrap();
	assert_eq!(request.path().unwrap(), "live/cam");
	let job = request.route(MoqRouteOptions::default()).unwrap();
	let served = job.broadcast();
	kio::clock::timeout(TIMEOUT, requesting)
		.await
		.expect("timed out waiting for the request to resolve")
		.expect("request task panicked")
		.expect("the handler served the path");

	dynamic.cancel();
	let err = kio::clock::timeout(TIMEOUT, consumer.request("live/other".into(), None))
		.await
		.expect("timed out waiting for the retraction to reject the request")
		.err()
		.expect("nothing serves the prefix any more");
	assert_protocol(
		&err,
		crate::error::MoqErrorScope::Stream,
		crate::error::MoqProtocolKind::Unroutable,
	);

	served.close().unwrap();
}

/// A dynamic handler keeps its origin alive: dropping (or GC-finalizing) the
/// last `MoqOriginProducer` leaves the route serving, and a consumer made
/// earlier still resolves through it.
#[tokio::test]
async fn dynamic_keeps_the_origin_alive() {
	let origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let consumer = origin.consume();
	let dynamic = serve(&origin, "");
	drop(origin);

	let requesting = {
		let consumer = consumer.clone();
		tokio::spawn(async move { consumer.request("live".into(), None).await })
	};
	let request = kio::clock::timeout(TIMEOUT, requested(&dynamic))
		.await
		.expect("the handler must still receive requests")
		.unwrap();
	let job = request.route(MoqRouteOptions::default()).unwrap();
	let served = job.broadcast();
	kio::clock::timeout(TIMEOUT, requesting)
		.await
		.expect("timed out waiting for the request to resolve")
		.expect("request task panicked")
		.expect("the handler served the path");

	served.close().unwrap();
}

/// Cancelling a handler retracts its route before returning.
#[tokio::test]
async fn cancel_retracts_the_route_synchronously() {
	let origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let dynamic = serve(&origin, "");
	let inner = origin.inner().consume();

	let mut queued = inner.request("x", None).into_inner();
	assert!(
		queued.poll_ok(&kio::Waiter::noop()).is_pending(),
		"the route must serve while the handler lives"
	);
	drop(queued);

	dynamic.cancel();
	let mut verdict = inner.request("y", None).into_inner();
	match verdict.poll_ok(&kio::Waiter::noop()) {
		std::task::Poll::Ready(Err(moq_net::Error::Stream(moq_net::StreamError::Unroutable))) => {}
		std::task::Poll::Ready(Err(err)) => panic!("unexpected error: {err}"),
		std::task::Poll::Ready(Ok(_)) => panic!("resolved through a retracted route"),
		std::task::Poll::Pending => panic!("queued on a route that cancel should have retracted"),
	}
}

#[tokio::test]
async fn dynamic_broadcast_request_can_reject() {
	let origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let dynamic = serve(&origin, "");
	let consumer = origin.consume();

	let requesting = {
		let consumer = consumer.clone();
		tokio::spawn(async move { consumer.request("missing".into(), None).await })
	};

	let request = kio::clock::timeout(TIMEOUT, requested(&dynamic))
		.await
		.expect("timed out waiting for requested broadcast")
		.unwrap();
	assert_eq!(request.path().unwrap(), "missing");

	request.reject(404).unwrap();
	assert!(matches!(request.path(), Err(MoqError::AlreadyResponded)));

	let result = kio::clock::timeout(TIMEOUT, requesting)
		.await
		.expect("timed out waiting for rejected broadcast")
		.expect("request task panicked");
	assert!(result.is_err(), "request for a rejected broadcast should fail");
}

#[tokio::test]
async fn cancelling_dynamic_broadcasts_unregisters_the_handler() {
	let origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let dynamic = serve(&origin, "");
	let consumer = origin.consume();

	dynamic.cancel();
	assert!(matches!(dynamic.requested().await, Err(MoqError::Cancelled)));

	let result = kio::clock::timeout(TIMEOUT, consumer.request("missing".into(), None))
		.await
		.expect("request stayed pending after the dynamic handler was cancelled");
	let err = match result {
		Err(err) => err,
		Ok(_) => panic!("expected Unroutable, got a broadcast"),
	};
	assert_protocol(
		&err,
		crate::error::MoqErrorScope::Stream,
		crate::error::MoqProtocolKind::Unroutable,
	);
}

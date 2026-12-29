//! Fetching single groups, and the handlers that fill a miss.

use super::*;

#[tokio::test]
async fn fetches_cached_group_without_subscribing() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast.publish_track("events".into(), Some(timed_info())).unwrap();
	let group = track.append_group(frame(us(0), b"first")).unwrap();
	group.write_frame(frame(us(20_000), b"second")).unwrap();
	group.finish().unwrap();

	let consumer = broadcast.consume().unwrap();
	let fetched = consumer
		.fetch_group("events".into(), 0, Some(MoqFetchGroupOptions { priority: 7 }))
		.await
		.unwrap();

	assert_eq!(fetched.start(), 0);
	let frame = fetched.read_frame().await.unwrap().expect("expected first frame");
	assert_eq!(frame.payload, b"first".to_vec());
	assert_eq!(micros(frame.timestamp), 0);
	let frame = fetched.read_frame().await.unwrap().expect("expected second frame");
	assert_eq!(frame.payload, b"second".to_vec());
	assert_eq!(micros(frame.timestamp), 20_000);
	assert!(fetched.read_frame().await.unwrap().is_none());
}

#[tokio::test]
async fn fetches_cached_media_group_and_decodes_container() {
	let broadcast = moq_net::broadcast::Info::new().produce();
	let track = broadcast.create_track("media", timed()).unwrap();
	let consumer = MoqBroadcastConsumer::new(broadcast.consume());
	let mut media = moq_mux::container::Producer::new(
		track,
		moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Data),
	);

	media
		.write(
			moq_mux::container::Frame::new(
				moq_net::Timestamp::from_micros(1_000_000).unwrap(),
				bytes::Bytes::from_static(b"keyframe"),
			)
			.with_keyframe(true),
		)
		.unwrap();
	media
		.write(moq_mux::container::Frame::new(
			moq_net::Timestamp::from_micros(1_020_000).unwrap(),
			bytes::Bytes::from_static(b"delta"),
		))
		.unwrap();
	let _finished = media.finish().unwrap();

	let fetched = MoqMediaGroupConsumer::fetch(
		&consumer,
		MoqMediaGroupConfig {
			rendition: rendition("media", crate::media::MoqContainer::Legacy),
			// The group starts at its first frame, a second in, in the track's milliseconds.
			start: 1000,
			options: Some(MoqFetchGroupOptions { priority: 7 }),
		},
	)
	.await
	.unwrap();

	assert_eq!(fetched.start(), 1000);
	let frame = fetched.next().await.unwrap().expect("expected keyframe");
	assert_eq!(frame.payload, b"keyframe");
	assert_eq!(micros(frame.timestamp), 1_000_000);
	assert!(frame.keyframe);
	let frame = fetched.next().await.unwrap().expect("expected delta frame");
	assert_eq!(frame.payload, b"delta");
	assert_eq!(micros(frame.timestamp), 1_020_000);
	assert!(!frame.keyframe);
	assert!(fetched.next().await.unwrap().is_none());
}

#[tokio::test]
async fn fetch_media_group_rejects_invalid_container_before_fetching() {
	let broadcast = moq_net::broadcast::Info::new().produce();
	let _track = broadcast.create_track("media", timed()).unwrap();
	let consumer = MoqBroadcastConsumer::new(broadcast.consume());

	let result = MoqMediaGroupConsumer::fetch(
		&consumer,
		MoqMediaGroupConfig {
			rendition: rendition("media", crate::media::MoqContainer::Cmaf { init: Vec::new() }),
			start: 0,
			options: None,
		},
	)
	.await;

	assert!(matches!(result, Err(MoqError::Codec { .. })));
}

#[tokio::test]
async fn fetch_media_group_decodes_multiple_cmaf_samples() {
	let mut config = hang::catalog::VideoConfig::new(hang::catalog::VideoCodec::VP8);
	config.coded_width = Some(320);
	config.coded_height = Some(240);
	let muxer = moq_mux::container::fmp4::Muxer::video(&config).unwrap();
	let init = muxer.init().unwrap().expect("VP8 init should be available");
	let catalog_container = hang::catalog::Container::Cmaf { init: init.clone() };
	let container = moq_mux::catalog::hang::Wire::new(&catalog_container, moq_mux::container::Kind::Video).unwrap();

	let broadcast = moq_net::broadcast::Info::new().produce();
	// A CMAF track counts in its init's ticks. The group outlives its end, which a finished
	// track's last group otherwise ages from.
	let info = moq_net::track::Info::default()
		.with_timescale(muxer.timescale())
		.with_max_age(None);
	let track = broadcast.create_track("video", info).unwrap();
	let consumer = MoqBroadcastConsumer::new(broadcast.consume());
	// Buffer both samples into one moof+mdat, which is what this decodes.
	let mut media = moq_mux::container::Producer::new(track, container).with_buffer(Duration::from_secs(1));
	for (timestamp_us, payload, keyframe) in [
		(2_000_000, bytes::Bytes::from_static(b"keyframe"), true),
		(2_020_000, bytes::Bytes::from_static(b"delta"), false),
	] {
		media
			.write(
				moq_mux::container::Frame::new(moq_net::Timestamp::from_micros(timestamp_us).unwrap(), payload)
					.with_keyframe(keyframe)
					.with_duration(Some(moq_net::Timestamp::from_micros(20_000).unwrap())),
			)
			.unwrap();
	}
	let _finished = media.finish().unwrap();
	let fetched = kio::clock::timeout(
		TIMEOUT,
		MoqMediaGroupConsumer::fetch(
			&consumer,
			MoqMediaGroupConfig {
				rendition: rendition("video", crate::media::MoqContainer::Cmaf { init: init.to_vec() }),
				// The group starts at its first sample, in the init's ticks.
				start: moq_net::Timestamp::from_micros(2_000_000)
					.unwrap()
					.convert(muxer.timescale())
					.unwrap()
					.value(),
				options: None,
			},
		),
	)
	.await
	.expect("timed out fetching CMAF group")
	.unwrap();

	let first = kio::clock::timeout(TIMEOUT, fetched.next())
		.await
		.expect("timed out reading first CMAF sample")
		.unwrap()
		.expect("expected first sample");
	assert_eq!(first.payload, b"keyframe");
	assert_eq!(micros(first.timestamp), 2_000_000);
	assert!(first.keyframe);
	let second = kio::clock::timeout(TIMEOUT, fetched.next())
		.await
		.expect("timed out reading second CMAF sample")
		.unwrap()
		.expect("expected second sample");
	assert_eq!(second.payload, b"delta");
	assert_eq!(micros(second.timestamp), 2_020_000);
	assert!(!second.keyframe);
	assert!(
		kio::clock::timeout(TIMEOUT, fetched.next())
			.await
			.expect("timed out finishing CMAF group")
			.unwrap()
			.is_none()
	);
}

#[tokio::test]
async fn dynamic_track_serves_fetch_miss_and_priority() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast.publish_track("events".into(), Some(timed_info())).unwrap();
	let dynamic = track.requests().unwrap();
	let consumer = broadcast.consume().unwrap();

	let fetch = tokio::spawn(async move {
		consumer
			.fetch_group("events".into(), 5, Some(MoqFetchGroupOptions { priority: 11 }))
			.await
	});

	let request = kio::clock::timeout(TIMEOUT, dynamic.requested_fill())
		.await
		.expect("timed out waiting for fill")
		.unwrap()
		.expect("the requests ended");
	assert_eq!(request.start(), MoqPosition { group: 5, frame: 0 });
	assert_eq!(request.end(), 6);
	assert_eq!(request.priority().unwrap(), 11);
	assert_eq!(request.wanted(), Some(5));

	let group = request.accept(5).unwrap();
	group
		.write_frame(MoqFrame {
			payload: b"fetched".to_vec(),
			timestamp: us(5),
		})
		.unwrap();
	group.finish().unwrap();

	let fetched = kio::clock::timeout(TIMEOUT, fetch)
		.await
		.expect("timed out waiting for fetch")
		.expect("fetch task panicked")
		.unwrap();
	assert_eq!(fetched.start(), 5);
	let frame = fetched.read_frame().await.unwrap().expect("expected fetched frame");
	assert_eq!(frame.payload, b"fetched".to_vec());
	assert_eq!(micros(frame.timestamp), 5);
}

/// A handler answers a reader's time start that no cached group places with the group below
/// the time, from anywhere down to the fill's floor, as an index would.
#[tokio::test]
async fn a_fill_answers_a_time_start_from_its_floor() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast
		.publish_track("events".into(), Some(unlimited_info()))
		.unwrap();
	let dynamic = track.requests().unwrap();
	dynamic
		.create_group(frame(us(10_000), b"live"))
		.unwrap()
		.finish()
		.unwrap();
	let reader = track
		.consume_ordered(Some(MoqSubscription {
			delay: MoqDelay {
				min: Some(Duration::ZERO),
				max: Some(Duration::from_secs(10)),
			},
			ranges: Some(vec![MoqRange {
				start: Some(MoqTimestamp::unscaled(7_000)),
				order: Some(MoqOrder::Ascending),
				..Default::default()
			}]),
		}))
		.unwrap();
	let first = tokio::spawn(async move { reader.next_group().await.map(|group| group.map(|group| group.start())) });

	let fill = kio::clock::timeout(TIMEOUT, dynamic.requested_fill())
		.await
		.expect("timed out waiting for the time start's fill")
		.unwrap()
		.expect("the requests ended");
	assert_eq!(
		(fill.start(), fill.floor(), fill.end()),
		(MoqPosition { group: 7_000, frame: 0 }, 0, 7_001)
	);
	let group = fill.accept(4_000).unwrap();
	assert!(
		fill.is_wanted(7_000) && !fill.is_wanted(4_000),
		"readers still want the start's key while its answer fills"
	);
	group.write_frame(frame(us(4_000), b"history")).unwrap();
	group.finish().unwrap();
	assert_eq!(fill.wanted(), None, "the group below answers the start");

	let first = kio::clock::timeout(TIMEOUT, first)
		.await
		.expect("timed out waiting for the reader")
		.unwrap()
		.unwrap();
	assert_eq!(first, Some(4_000));
}

#[tokio::test]
async fn fill_goes_unwanted_when_the_fetcher_leaves() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast.publish_track("events".into(), None).unwrap();
	let dynamic = track.requests().unwrap();
	let consumer = broadcast.consume().unwrap();

	let fetch = tokio::spawn(async move { consumer.fetch_group("events".into(), 5, None).await });
	let fill = kio::clock::timeout(TIMEOUT, dynamic.requested_fill())
		.await
		.expect("timed out waiting for fill")
		.unwrap()
		.expect("the requests ended");
	assert_eq!(fill.wanted_changed().await.unwrap(), Some(5));
	assert!(fill.is_wanted(5));
	assert!(!fill.is_wanted(6), "outside the fill");

	fetch.abort();
	let wanted = kio::clock::timeout(TIMEOUT, fill.wanted_changed())
		.await
		.expect("timed out waiting for the abandoned fetch to become unwanted")
		.unwrap();
	assert_eq!(wanted, None);
	assert_eq!(fill.wanted(), None);
	kio::clock::timeout(TIMEOUT, fill.unwanted(5))
		.await
		.expect("an unwanted fill wants none of its groups")
		.unwrap();
	assert!(!fill.is_wanted(5));
}

/// Cancelling a fill releases it at once: its waits end, and the fetcher hears the group dropped.
#[tokio::test]
async fn cancelling_a_fill_releases_it() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast.publish_track("events".into(), None).unwrap();
	let dynamic = track.requests().unwrap();
	let consumer = broadcast.consume().unwrap();

	let fetch = tokio::spawn(async move { consumer.fetch_group("events".into(), 5, None).await });
	let fill = kio::clock::timeout(TIMEOUT, dynamic.requested_fill())
		.await
		.expect("timed out waiting for fill")
		.unwrap()
		.expect("the requests ended");
	assert_eq!(fill.wanted_changed().await.unwrap(), Some(5));
	let parked = {
		let fill = fill.clone();
		tokio::spawn(async move { fill.unwanted(5).await })
	};
	tokio::task::yield_now().await;

	fill.cancel();
	assert!(matches!(parked.await.unwrap(), Err(MoqError::Cancelled)));
	assert!(matches!(fill.wanted_changed().await, Err(MoqError::Cancelled)));
	assert!(matches!(fill.accept(5), Err(MoqError::Cancelled)));
	assert!(matches!(fill.priority(), Err(MoqError::Cancelled)));
	assert_eq!((fill.wanted(), fill.is_wanted(5), fill.end()), (None, false, 6));
	let fetched = kio::clock::timeout(TIMEOUT, fetch)
		.await
		.expect("the released fill should answer the fetch")
		.unwrap();
	assert!(fetched.is_err(), "a dropped group is not served");
}

/// Cancelling a demand watcher ends its parked and later waits.
#[tokio::test]
async fn cancelling_a_demand_ends_its_waits() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast.publish_track("events".into(), None).unwrap();
	let demand = track.demand().unwrap();
	assert!(!demand.wanted_changed().await.unwrap());
	let parked = {
		let demand = demand.clone();
		tokio::spawn(async move { demand.wanted_changed().await })
	};
	tokio::task::yield_now().await;

	demand.cancel();
	assert!(matches!(parked.await.unwrap(), Err(MoqError::Cancelled)));
	assert!(matches!(demand.refresh().await, Err(MoqError::Cancelled)));
	assert_eq!(demand.name(), "events");
}

/// A foreign cancel only stops polling `wanted_changed`; uniffi drops it later, at
/// `rust_future_free`. Until then the cancelled call must not consume the change the next
/// call is waiting for.
#[tokio::test]
async fn fill_wanted_changed_cancelled_before_free_leaves_the_change() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast.publish_track("events".into(), None).unwrap();
	let dynamic = track.requests().unwrap();
	let consumer = broadcast.consume().unwrap();

	let fetch = tokio::spawn(async move { consumer.fetch_group("events".into(), 5, None).await });
	let fill = kio::clock::timeout(TIMEOUT, dynamic.requested_fill())
		.await
		.expect("timed out waiting for fill")
		.unwrap()
		.expect("the requests ended");
	assert_eq!(fill.wanted_changed().await.unwrap(), Some(5));

	// Poll once, then stop without dropping, which is all `rust_future_cancel` does.
	let mut cancelled = Box::pin(fill.wanted_changed());
	let first = std::future::poll_fn(|cx| std::task::Poll::Ready(cancelled.as_mut().poll(cx))).await;
	assert!(first.is_pending());

	fetch.abort();
	// Give anything still driving the cancelled call the chance to take the change.
	ffi_caught_up().await;

	let next = fill.wanted_changed();
	drop(cancelled);
	let wanted = kio::clock::timeout(TIMEOUT, next)
		.await
		.expect("the cancelled call took the change")
		.unwrap();
	assert_eq!(wanted, None);
}

#[tokio::test]
async fn dynamic_track_rejects_fetch_miss() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast.publish_track("events".into(), None).unwrap();
	let dynamic = track.requests().unwrap();
	let consumer = broadcast.consume().unwrap();

	let fetch = tokio::spawn(async move { consumer.fetch_group("events".into(), 5, None).await });
	let fill = kio::clock::timeout(TIMEOUT, dynamic.requested_fill())
		.await
		.expect("timed out waiting for fill")
		.unwrap()
		.expect("the requests ended");
	fill.drop_groups(5, 6);
	assert_eq!(fill.wanted(), None, "the dropped group is answered");

	let result = kio::clock::timeout(TIMEOUT, fetch)
		.await
		.expect("timed out waiting for rejected fetch")
		.expect("fetch task panicked");
	assert!(matches!(result, Err(MoqError::NotFound)), "got {:?}", result.err());
	assert!(fill.accept(5).is_err(), "a dropped group is answered already");
}

#[tokio::test]
async fn fetch_miss_without_dynamic_is_not_found() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let _track = broadcast.publish_track("events".into(), None).unwrap();
	let consumer = broadcast.consume().unwrap();

	let result = consumer.fetch_group("events".into(), 5, None).await;
	assert!(matches!(result, Err(MoqError::NotFound)));
}

#[tokio::test]
async fn fetch_unknown_track_is_not_found() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let consumer = broadcast.consume().unwrap();

	let result = consumer.fetch_group("missing".into(), 0, None).await;
	assert!(matches!(result, Err(MoqError::NotFound)));
}

#[tokio::test]
async fn requested_track_dynamic_survives_accept() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let broadcast_dynamic = broadcast.requests().unwrap();
	let consumer = broadcast.consume().unwrap();

	let fetch = tokio::spawn(async move { consumer.fetch_group("archive".into(), 9, None).await });
	let request = kio::clock::timeout(TIMEOUT, broadcast_dynamic.requested_track())
		.await
		.expect("timed out waiting for track request")
		.unwrap()
		.expect("the requests ended");
	let track_dynamic = request.requests().unwrap();
	let _track = request.accept(Some(timed_info())).unwrap();

	let fill = kio::clock::timeout(TIMEOUT, track_dynamic.requested_fill())
		.await
		.expect("timed out waiting for fill")
		.unwrap()
		.expect("the requests ended");
	assert_eq!(fill.start().group, 9);
	let group = fill.accept(9).unwrap();
	group
		.write_frame(MoqFrame {
			payload: b"archive".to_vec(),
			timestamp: us(9),
		})
		.unwrap();
	group.finish().unwrap();

	let fetched = kio::clock::timeout(TIMEOUT, fetch)
		.await
		.expect("timed out waiting for fetch")
		.expect("fetch task panicked")
		.unwrap();
	let frame = fetched.read_frame().await.unwrap().expect("expected archive frame");
	assert_eq!(frame.payload, b"archive".to_vec());
	assert_eq!(micros(frame.timestamp), 9);
}

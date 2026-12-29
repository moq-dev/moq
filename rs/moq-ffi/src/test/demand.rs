//! Watching who reads a track, and refreshing it for them.

use super::*;

/// A media track reserves through its demand, so an app that publishes
/// pre-encoded frames (OBS) can follow the grant like a raw track can.
#[tokio::test]
async fn media_track_reserves_through_its_demand() {
	let estimate = moq_net::bandwidth::Producer::new();
	estimate
		.set(Some(moq_net::bandwidth::Rate::from_bps(3_000_000)))
		.unwrap();
	let bandwidth = crate::bandwidth::MoqAllocator::new(moq_net::bandwidth::Allocator::new(estimate.consume()));

	let broadcast = MoqBroadcastProducer::new().unwrap();
	let audio = |name: &str| {
		MoqMediaTrackProducer::audio(
			&broadcast,
			MoqMediaTarget::Named {
				name: Some(name.into()),
			},
			audio_init(MoqAudioFormat::opus(), opus_head()),
		)
		.unwrap()
	};
	let media = audio("media");
	let sibling = audio("sibling");
	let demand = media.demand().unwrap();
	let sibling_demand = sibling.demand().unwrap();
	let _sibling_sub = subscribe(&broadcast, &sibling_demand.name()).await;
	let reservation = bandwidth.reserve(&demand, 4_000_000);
	let sibling_reservation = bandwidth.reserve(&sibling_demand, 4_000_000);
	// No subscriber yet: it claims nothing from its sibling, and reads what it would get.
	assert_eq!(sibling_reservation.rate(), Some(3_000_000));
	assert_eq!(reservation.rate(), Some(1_500_000));

	let _sub = subscribe(&broadcast, &demand.name()).await;
	assert_eq!(sibling_reservation.rate(), Some(1_500_000));
	assert_eq!(reservation.rate(), Some(1_500_000));
}

#[tokio::test]
async fn raw_track_activity() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast.publish_track("status".into(), None).unwrap();
	let demand = track.demand().unwrap();
	assert_eq!(demand.name(), "status");

	let consumer = track.consume_ordered(None).unwrap();
	kio::clock::timeout(TIMEOUT, demand.until_wanted())
		.await
		.expect("timed out waiting for raw track to become used")
		.unwrap();

	drop(consumer);
	kio::clock::timeout(TIMEOUT, demand.until_unwanted())
		.await
		.expect("timed out waiting for raw track to become unused")
		.unwrap();
}

/// A subscription from the oldest group, urgent, which a default reader's demand never asks.
fn history() -> moq_net::track::Subscription {
	moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::ALL.with_priority(7)])
}

/// Cancelling a track consumer releases its ranges and priority from the track's demand at
/// once, while another reader keeps the track open, and later updates and refreshes fail.
#[tokio::test]
async fn cancelled_track_consumer_releases_its_demand() {
	let broadcast = moq_net::broadcast::Info::default().produce();
	let track = broadcast
		.create_track("status", Some(moq_net::track::Info::default()))
		.unwrap();
	let _other = track.subscribe(None);
	let alone = track.subscription();

	let consumer = MoqOrderedTrackConsumer::new(
		track.subscribe(history()),
		true,
		Default::default(),
		crate::ffi::Background::default(),
	);
	assert_ne!(track.subscription(), alone, "the consumer's ranges join the demand");
	consumer.cancel();
	assert_eq!(
		track.subscription(),
		alone,
		"released at cancel, not when the handle drops"
	);
	assert!(matches!(
		consumer.update(moq_subscription_defaults()),
		Err(MoqError::Cancelled)
	));
	assert!(matches!(consumer.refresh().await, Err(MoqError::Cancelled)));
}

/// Cancelling a metadata consumer releases its ranges and priority from the track's demand at
/// once, while another reader keeps the track open, and later updates fail.
#[tokio::test]
async fn cancelled_meta_consumer_releases_its_demand() {
	let broadcast = moq_net::broadcast::Info::default().produce();
	let track = broadcast
		.create_track("status", Some(moq_net::track::Info::default()))
		.unwrap();
	let _other = track.subscribe(None);
	let alone = track.subscription();

	let meta = kio::clock::timeout(
		TIMEOUT,
		broadcast.consume().meta("status").unwrap().subscribe(history()),
	)
	.await
	.unwrap()
	.unwrap();
	let consumer = MoqMetaConsumer::new(meta, Default::default(), crate::ffi::Background::default());
	assert_ne!(track.subscription(), alone, "the consumer's ranges join the demand");
	consumer.cancel();
	assert_eq!(
		track.subscription(),
		alone,
		"released at cancel, not when the handle drops"
	);
	assert!(matches!(
		consumer.update(moq_subscription_defaults()),
		Err(MoqError::Cancelled)
	));
}

/// A demand handle waits without the producer, and fails once the track is gone.
///
/// After `finish`, demand stays open until the raw track handle is released or, for a media
/// track handed to the broadcast, until the broadcast closes.
#[tokio::test]
async fn demand_handle_outlives_finish() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast.publish_track("status".into(), None).unwrap();
	let media = MoqMediaTrackProducer::audio(
		&broadcast,
		MoqMediaTarget::Named { name: None },
		audio_init(MoqAudioFormat::opus(), opus_head()),
	)
	.unwrap();
	let track_demand = track.demand().unwrap();
	let media_demand = media.demand().unwrap();
	assert_eq!(media_demand.name(), media.demand().unwrap().name());

	let consumer = track.consume_ordered(None).unwrap();
	kio::clock::timeout(TIMEOUT, track_demand.until_wanted())
		.await
		.expect("timed out waiting for the raw track to become used")
		.unwrap();
	drop(consumer);

	track.finish().unwrap();
	drop(track);
	media.finish().unwrap();
	broadcast.close().unwrap();
	let track_err = kio::clock::timeout(TIMEOUT, track_demand.until_wanted())
		.await
		.expect("timed out waiting for the finished raw track");
	let media_err = kio::clock::timeout(TIMEOUT, media_demand.until_wanted())
		.await
		.expect("timed out waiting for the finished media track");
	assert!(matches!(track_err, Err(MoqError::Closed)), "{track_err:?}");
	assert!(matches!(media_err, Err(MoqError::Closed)), "{media_err:?}");
}

/// A demand's refresh resolves while a subscriber asks for a new group: the first group of a
/// track with none, then a join over the ratio. The next group answers each, and a finished
/// track ends the wait.
#[tokio::test]
async fn demand_refresh_asks_for_a_group() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let info = MoqTrackInfo {
		refresh: MoqTrackRefresh {
			ratio: Some(0),
			interval: None,
		},
		..timed_info()
	};
	let track = broadcast.publish_track("status".into(), Some(info)).unwrap();
	let demand = track.demand().unwrap();
	let noop = || std::task::Context::from_waker(std::task::Waker::noop());
	assert!(
		Box::pin(demand.refresh()).as_mut().poll(&mut noop()).is_pending(),
		"nobody asks"
	);

	let first = track.consume_ordered(None).unwrap();
	kio::clock::timeout(TIMEOUT, demand.refresh())
		.await
		.expect("timed out waiting for the first group to be asked for")
		.unwrap();
	let group = track.append_group(frame(us(0), b"key")).unwrap();
	group.write_frame(frame(us(1), b"delta")).unwrap();
	assert!(
		Box::pin(demand.refresh()).as_mut().poll(&mut noop()).is_pending(),
		"the group answered it"
	);

	let join = track.consume_ordered(None).unwrap();
	kio::clock::timeout(TIMEOUT, demand.refresh())
		.await
		.expect("timed out waiting for the join to ask for a group")
		.unwrap();

	drop((first, join));
	group.finish().unwrap();
	track.finish().unwrap();
	drop(track);
	broadcast.close().unwrap();
	let err = kio::clock::timeout(TIMEOUT, demand.refresh())
		.await
		.expect("timed out waiting for the finished track");
	assert!(matches!(err, Err(MoqError::Closed)), "{err:?}");
}

/// A subscriber's refresh returns once the publisher reads the request, and cancelling it
/// before then withdraws the request.
#[tokio::test]
async fn subscriber_refresh_returns_once_sent() {
	let _runtime = crate::ffi::enter();
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let info = MoqTrackInfo {
		refresh: MoqTrackRefresh {
			ratio: Some(0),
			interval: None,
		},
		..timed_info()
	};
	let track = broadcast.publish_track("status".into(), Some(info)).unwrap();
	let demand = track.demand().unwrap();
	let consumer = track.consume_ordered(None).unwrap();
	let group = track.append_group(frame(us(0), b"key")).unwrap();
	group.write_frame(frame(us(1), b"delta")).unwrap();
	let noop = || std::task::Context::from_waker(std::task::Waker::noop());

	let mut withdrawn = Box::pin(consumer.refresh());
	assert!(withdrawn.as_mut().poll(&mut noop()).is_pending(), "not read yet");
	drop(withdrawn);
	assert!(
		Box::pin(demand.refresh()).as_mut().poll(&mut noop()).is_pending(),
		"the cancelled call withdrew its request"
	);

	let (sent, asked) = tokio::join!(
		kio::clock::timeout(TIMEOUT, consumer.refresh()),
		kio::clock::timeout(TIMEOUT, demand.refresh())
	);
	asked.expect("timed out waiting for the request").unwrap();
	sent.expect("timed out waiting for the send").unwrap();
}

/// A standalone broadcast drives its own cache pool, so a refresh its track's interval defers
/// still goes out once the interval passes, even after the broadcast handle drops without a
/// close and leaves the track to end on its own.
#[test]
fn standalone_refresh_waits_out_the_interval() {
	// Nextest runs each test in its own process, so this one starts the runtime, on a clock
	// only it moves.
	assert!(
		crate::ffi::start_test_clock(),
		"the runtime already started: run under nextest"
	);
	let clock = crate::ffi::test_clock().unwrap();
	// Every read on this thread, such as a group's arrival, on that clock too.
	let _runtime = crate::ffi::enter();
	const INTERVAL: Duration = Duration::from_millis(200);
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let info = MoqTrackInfo {
		refresh: MoqTrackRefresh {
			ratio: None,
			interval: Some(INTERVAL),
		},
		..timed_info()
	};
	let track = broadcast.publish_track("status".into(), Some(info)).unwrap();
	let demand = track.demand().unwrap();
	let consumer = track.consume_ordered(None).unwrap();
	drop(broadcast);
	track.append_group(frame(us(0), b"")).unwrap().finish().unwrap();

	struct Woken(std::sync::Mutex<std::sync::mpsc::Sender<()>>);
	impl std::task::Wake for Woken {
		fn wake(self: Arc<Self>) {
			let _ = self.0.lock().unwrap().send(());
		}
	}
	let (wake, woken) = std::sync::mpsc::channel();
	let waker = std::task::Waker::from(Arc::new(Woken(std::sync::Mutex::new(wake))));
	let mut cx = std::task::Context::from_waker(&waker);
	let mut sent = std::pin::pin!(consumer.refresh());
	let mut asked = std::pin::pin!(demand.refresh());
	assert!(sent.as_mut().poll(&mut cx).is_pending(), "deferred");
	clock.advance(INTERVAL - Duration::from_millis(1)).unwrap();
	assert!(asked.as_mut().poll(&mut cx).is_pending(), "not due yet");
	assert!(sent.as_mut().poll(&mut cx).is_pending());

	while woken.try_recv().is_ok() {}
	clock.advance(Duration::from_millis(1)).unwrap();
	// Only the pool's driver fires the deadline that wakes the waiting publisher.
	woken
		.recv_timeout(TIMEOUT)
		.expect("the driver wakes the publisher once due");
	assert!(matches!(asked.as_mut().poll(&mut cx), std::task::Poll::Ready(Ok(()))));
	assert!(matches!(sent.as_mut().poll(&mut cx), std::task::Poll::Ready(Ok(()))));
}

#[tokio::test]
async fn track_request_demand_survives_accept() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let dynamic = broadcast.requests().unwrap();
	let consumer = broadcast.consume().unwrap();
	let subscribe = tokio::spawn(async move { consumer.subscribe_track_ordered("events".into(), None).await });
	let request = dynamic.requested_track().await.unwrap().expect("the requests ended");
	let demand = request.demand().unwrap();
	assert_eq!(demand.name(), "events");
	assert!(demand.wanted());
	let track = request.accept(None).unwrap();
	assert!(matches!(request.demand(), Err(MoqError::AlreadyResponded)));
	let consumer = subscribe.await.unwrap().unwrap();
	demand.until_wanted().await.unwrap();
	consumer.cancel();
	demand.until_unwanted().await.unwrap();
	let consumer = track.consume_ordered(None).unwrap();
	demand.until_wanted().await.unwrap();
	consumer.cancel();
	demand.until_unwanted().await.unwrap();
	// Released unfinished and unwanted, the track ends, which its watcher reports as `Closed`.
	drop(track);
	broadcast.close().unwrap();
	let Err(err) = demand.until_wanted().await else {
		panic!("the watcher outlived its track");
	};
	assert!(matches!(err, MoqError::Closed), "{err:?}");
}

/// A cancelled foreign wait can remain allocated until the host frees it. It must neither
/// consume another demand change nor prevent a second call from observing that change.
#[tokio::test]
async fn demand_cancelled_before_free_leaves_the_change() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast.publish_track("events".into(), None).unwrap();
	let demand = track.demand().unwrap();
	assert!(!demand.wanted_changed().await.unwrap());
	let mut abandoned = Box::pin(demand.wanted_changed());
	assert!(
		abandoned
			.as_mut()
			.poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
			.is_pending()
	);
	ffi_caught_up().await;
	let consumer = track.consume_ordered(None).unwrap();
	let wanted = kio::clock::timeout(TIMEOUT, demand.wanted_changed())
		.await
		.expect("the abandoned wait stole the change")
		.unwrap();
	assert!(wanted);
	drop(abandoned);
	drop(consumer);
}

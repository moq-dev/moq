//! Which handles keep a broadcast live, and what ends it while they are held.

use super::*;

/// Whether `path` resolves, which answers at once on a local origin.
async fn routable(consumer: &MoqOriginConsumer, path: &str) -> bool {
	kio::clock::timeout(TIMEOUT, consumer.request(path.into(), None))
		.await
		.expect("a local request answers at once")
		.is_ok()
}

/// A handle as a test drops it.
type Handle = Box<dyn std::any::Any + Send>;

/// One of every handle that publishes on `route`'s broadcast, each made alone on its own route.
///
/// The second value is what the handle needs to exist without publishing, such as the reader whose
/// request it answers.
async fn publish(kind: &str, route: &MoqRoute) -> Option<(Handle, Handle)> {
	let broadcast = route.broadcast();
	let named = |name: &str| MoqMediaTarget::Named {
		name: Some(name.into()),
	};
	let track = || broadcast.publish_track("track".into(), Some(timed_info())).unwrap();
	let catalog = || MoqMediaCatalogProducer::new(broadcast.clone()).unwrap();
	let handle: Handle = match kind {
		"broadcast" => Box::new(broadcast),
		"catalog" => Box::new(catalog()),
		"catalog finished" => {
			let catalog = catalog();
			catalog.finish().unwrap();
			Box::new(catalog)
		}
		"raw" => Box::new(track()),
		"raw finished" => {
			let track = track();
			track.finish().unwrap();
			Box::new(track)
		}
		"datagram" => Box::new(broadcast.create_datagrams("events".into(), None).unwrap()),
		"datagram finished" => {
			let producer = broadcast.create_datagrams("events".into(), None).unwrap();
			producer.finish().unwrap();
			Box::new(producer)
		}
		"json snapshot" => Box::new(
			MoqJsonSnapshotProducer::new(&broadcast, &track(), MoqJsonSnapshotConfig { deltas: true }).unwrap(),
		),
		"json snapshot finished" => {
			let producer =
				MoqJsonSnapshotProducer::new(&broadcast, &track(), MoqJsonSnapshotConfig { deltas: true }).unwrap();
			producer.finish().unwrap();
			Box::new(producer)
		}
		"json stream" => Box::new(MoqJsonStreamProducer::new(&broadcast, &track()).unwrap()),
		"json stream finished" => {
			let producer = MoqJsonStreamProducer::new(&broadcast, &track()).unwrap();
			producer.finish().unwrap();
			Box::new(producer)
		}
		"json window" => Box::new(
			MoqJsonWindowProducer::new(
				&track(),
				MoqJsonWindowConfig {
					checkpoint_records: None,
				},
			)
			.unwrap(),
		),
		"json window finished" => {
			let producer = MoqJsonWindowProducer::new(
				&track(),
				MoqJsonWindowConfig {
					checkpoint_records: None,
				},
			)
			.unwrap();
			producer.finish().unwrap();
			Box::new(producer)
		}
		"audio" => Box::new(crate::audio::MoqAudioProducer::new(&catalog(), on_demand::microphone(None)).unwrap()),
		"audio finished" => {
			let producer = crate::audio::MoqAudioProducer::new(&catalog(), on_demand::microphone(None)).unwrap();
			producer.finish().unwrap();
			Box::new(producer)
		}
		"video" => Box::new(
			crate::video::MoqVideoProducer::open(&catalog(), on_demand::camera(None))
				.await
				.unwrap(),
		),
		"video finished" => {
			let video = crate::video::MoqVideoProducer::open(&catalog(), on_demand::camera(None))
				.await
				.unwrap();
			video.finish(None).await.unwrap();
			Box::new(video)
		}
		"media" => Box::new(
			MoqMediaTrackProducer::audio(
				&broadcast,
				named("media"),
				audio_init(MoqAudioFormat::opus(), opus_head()),
			)
			.unwrap(),
		),
		"media finished" => {
			let producer = MoqMediaTrackProducer::audio(
				&broadcast,
				named("media"),
				audio_init(MoqAudioFormat::opus(), opus_head()),
			)
			.unwrap();
			producer.finish(None).unwrap();
			Box::new(producer)
		}
		"media stream" => Box::new(
			MoqMediaTrackStreamProducer::video(
				&broadcast,
				named("media"),
				video_init(MoqVideoFormat::h264(), Vec::new()),
			)
			.unwrap(),
		),
		"media stream finished" => {
			let producer = MoqMediaTrackStreamProducer::video(
				&broadcast,
				named("media"),
				video_init(MoqVideoFormat::h264(), Vec::new()),
			)
			.unwrap();
			producer.finish().unwrap();
			Box::new(producer)
		}
		"container" => Box::new(
			MoqMediaContainerProducer::new(
				&broadcast,
				MoqContainerInit {
					format: MoqContainerFormat::ts(),
					data: Vec::new(),
					timebase: None,
				},
			)
			.unwrap(),
		),
		"container finished" => {
			let producer = MoqMediaContainerProducer::new(
				&broadcast,
				MoqContainerInit {
					format: MoqContainerFormat::ts(),
					data: Vec::new(),
					timebase: None,
				},
			)
			.unwrap();
			producer.finish().unwrap();
			Box::new(producer)
		}
		"broadcast requests" => Box::new(broadcast.requests().unwrap()),
		"datagram requests" => Box::new(broadcast.requests().unwrap().datagrams().unwrap()),
		"track requests" => Box::new(track().requests().unwrap()),
		"track request" => {
			let requests = broadcast.requests().unwrap();
			let reader = spawn_subscribe_any(&broadcast, "wanted");
			let request = requests.requested_track().await.unwrap().unwrap();
			return Some((Box::new(request), Box::new(reader)));
		}
		"track request handler" => {
			let requests = broadcast.requests().unwrap();
			let reader = spawn_subscribe_any(&broadcast, "wanted");
			let request = requests.requested_track().await.unwrap().unwrap();
			return Some((Box::new(request.requests().unwrap()), Box::new(reader)));
		}
		"accepted track" => {
			let requests = broadcast.requests().unwrap();
			let reader = spawn_subscribe_any(&broadcast, "wanted");
			let request = requests.requested_track().await.unwrap().unwrap();
			let track = request.accept(Some(timed_info())).unwrap();
			return Some((Box::new(track), Box::new(reader)));
		}
		"datagram request" => {
			let requests = broadcast.requests().unwrap().datagrams().unwrap();
			let reader = broadcast.consume().unwrap().datagrams("events".into()).unwrap();
			let request = requests.requested().await.unwrap().unwrap();
			return Some((Box::new(request), Box::new(reader)));
		}
		"fill" => {
			let track = broadcast.publish_track("track".into(), Some(unlimited_info())).unwrap();
			let requests = track.requests().unwrap();
			// Created through the handler, so the group below it stays owed.
			let live = requests.create_group(frame(us(10), b"live")).unwrap();
			live.finish().unwrap();
			let consumer = broadcast.consume().unwrap();
			let reader = tokio::spawn(async move { consumer.fetch_group("track".into(), 5, None).await.map(drop) });
			let fill = requests.requested_fill().await.unwrap().unwrap();
			return Some((Box::new(fill), Box::new(reader)));
		}
		_ => return None,
	};
	Some((handle, Box::new(())))
}

/// Subscribe to a track whose request the test may never answer.
fn spawn_subscribe_any(broadcast: &MoqBroadcastProducer, name: &str) -> tokio::task::JoinHandle<()> {
	let consumer = broadcast.consume().unwrap();
	let name = name.to_string();
	tokio::spawn(async move { drop(consumer.subscribe_track_ordered(name, None).await) })
}

const KINDS: [&str; 22] = [
	"broadcast",
	"catalog",
	"catalog finished",
	"raw",
	"raw finished",
	"datagram",
	"json snapshot",
	"json stream",
	"json window",
	"audio",
	"video",
	"media",
	"media stream",
	"container",
	"broadcast requests",
	"datagram requests",
	"track requests",
	"track request",
	"track request handler",
	"accepted track",
	"datagram request",
	"fill",
];

const FINISHED_KINDS: [&str; 9] = [
	"audio finished",
	"video finished",
	"media finished",
	"media stream finished",
	"json snapshot finished",
	"json stream finished",
	"json window finished",
	"datagram finished",
	"container finished",
];

/// Any handle publishing on a broadcast keeps it announced and readable once every other one
/// dropped, as a garbage collector drops a route nobody holds, and dropping it too ends the route.
#[tokio::test]
async fn each_publishing_handle_keeps_its_broadcast_live() {
	for kind in KINDS {
		let origin = MoqOriginProducer::new(MoqOriginConfig::default());
		let consumer = origin.consume();
		let route = origin.route("live".into(), MoqRouteOptions::default()).unwrap();
		let (handle, _reader) = kio::clock::timeout(TIMEOUT, publish(kind, &route))
			.await
			.unwrap_or_else(|_| panic!("timed out making the {kind} handle"))
			.unwrap_or_else(|| panic!("no {kind} handle"));
		drop(route);
		assert!(routable(&consumer, "live").await, "{kind} let its broadcast go");
		drop(handle);
		assert!(!routable(&consumer, "live").await, "the route outlived its last {kind}");
	}
}

/// Finishing consumes a producer's inner writer and releases its broadcast hold even while the
/// host still owns the finished wrapper. This is the regression for every consuming producer.
#[tokio::test]
async fn finished_producers_release_their_broadcast_hold() {
	for kind in FINISHED_KINDS {
		let origin = MoqOriginProducer::new(MoqOriginConfig::default());
		let consumer = origin.consume();
		let route = origin.route("live".into(), MoqRouteOptions::default()).unwrap();
		let (handle, _reader) = kio::clock::timeout(TIMEOUT, publish(kind, &route))
			.await
			.unwrap_or_else(|_| panic!("timed out making the {kind} handle"))
			.unwrap_or_else(|| panic!("no {kind} handle"));
		drop(route);
		assert!(!routable(&consumer, "live").await, "{kind} kept its route after finish");
		drop(handle);
	}
}

/// The route alone keeps its broadcast live too, and handles that only watch or read, a group's
/// writer, and a shared timebase do not.
#[tokio::test]
async fn handles_that_publish_nothing_let_the_broadcast_go() {
	let origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let consumer = origin.consume();
	let route = origin.route("live".into(), MoqRouteOptions::default()).unwrap();
	let broadcast = route.broadcast();
	let track = broadcast.publish_track("track".into(), Some(timed_info())).unwrap();
	let _demand = track.demand().unwrap();
	let _reader = track.consume_ordered(None).unwrap();
	let _group = track.append_group(frame(us(0), b"head")).unwrap();
	let _timebase = MoqMediaTimebase::new(broadcast.clone()).unwrap();
	let _local = broadcast.consume().unwrap();
	drop(track);
	drop(broadcast);
	assert!(routable(&consumer, "live").await, "the route let its broadcast go");
	drop(route);
	assert!(!routable(&consumer, "live").await, "a watcher kept the route");
}

/// The report behind the rule: a publisher that returns only its track, then writes to it.
#[tokio::test]
async fn a_track_returned_alone_still_reaches_readers() {
	fn start(origin: &MoqOriginProducer) -> Arc<MoqTrackProducer> {
		let route = origin.route("live".into(), MoqRouteOptions::default()).unwrap();
		route
			.broadcast()
			.publish_track("track".into(), Some(timed_info()))
			.unwrap()
	}
	let origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let track = start(&origin);
	let live = await_announced(&origin.consume(), "live").await;
	let reader = live.subscribe_track_ordered("track".into(), None).await.unwrap();
	track.append_group(frame(us(0), b"hello")).unwrap().finish().unwrap();
	let read = kio::clock::timeout(TIMEOUT, reader.read_frame())
		.await
		.expect("timed out reading the track")
		.unwrap();
	assert_eq!(read.unwrap().payload, b"hello");
}

/// Closing or cancelling a handle lets go at once, without waiting for its drop.
#[tokio::test]
async fn a_closed_handle_lets_go_before_it_drops() {
	let origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let consumer = origin.consume();
	type Close = Box<dyn Fn()>;
	type Make = fn(&MoqBroadcastProducer) -> Close;
	let kinds: [(&str, Make); 7] = [
		("raw", |broadcast| {
			let track = broadcast.publish_track("track".into(), None).unwrap();
			Box::new(move || track.close())
		}),
		("raw finished", |broadcast| {
			let track = broadcast.publish_track("track".into(), None).unwrap();
			track.finish().unwrap();
			Box::new(move || track.close())
		}),
		("datagram", |broadcast| {
			let track = broadcast.create_datagrams("track".into(), None).unwrap();
			Box::new(move || track.close())
		}),
		("json", |broadcast| {
			let track = broadcast.publish_track("track".into(), Some(timed_info())).unwrap();
			let json = MoqJsonStreamProducer::new(broadcast, &track).unwrap();
			// The taken-over track handle, still held, has let go for the writer.
			Box::new(move || {
				let _track = &track;
				json.close();
			})
		}),
		("broadcast requests", |broadcast| {
			let requests = broadcast.requests().unwrap();
			Box::new(move || requests.cancel())
		}),
		("datagram requests", |broadcast| {
			let requests = broadcast.requests().unwrap().datagrams().unwrap();
			Box::new(move || requests.cancel())
		}),
		("track requests", |broadcast| {
			let track = broadcast.publish_track("track".into(), None).unwrap();
			let requests = track.requests().unwrap();
			Box::new(move || requests.cancel())
		}),
	];
	for (kind, make) in kinds {
		let route = origin.route("live".into(), MoqRouteOptions::default()).unwrap();
		let close = make(&route.broadcast());
		drop(route);
		assert!(routable(&consumer, "live").await, "{kind} let its broadcast go");
		close();
		assert!(!routable(&consumer, "live").await, "a closed {kind} kept its broadcast");
	}
}

/// Cancelling the route retracts it under a live track, which its broadcast's readers keep reading.
#[tokio::test]
async fn cancel_retracts_the_route_under_a_live_track() {
	let origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let consumer = origin.consume();
	let route = origin.route("live".into(), MoqRouteOptions::default()).unwrap();
	let track = route
		.broadcast()
		.publish_track("track".into(), Some(timed_info()))
		.unwrap();
	assert!(routable(&consumer, "live").await);

	route.cancel();
	assert!(!routable(&consumer, "live").await, "the route outlived its cancel");
	assert!(matches!(route.announce(), Err(MoqError::Cancelled)));
	assert!(matches!(route.set_cost(1), Err(MoqError::Cancelled)));
	route.cancel();

	let reader = subscribe(&route.broadcast(), "track").await;
	track.append_group(frame(us(0), b"on")).unwrap().finish().unwrap();
	next_group(&reader, "track").await;
}

/// Closing the broadcast ends everything, whichever handles are still held.
#[tokio::test]
async fn close_ends_the_route_under_live_children() {
	let origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let consumer = origin.consume();
	let route = origin.route("live".into(), MoqRouteOptions::default()).unwrap();
	let broadcast = route.broadcast();
	let track = broadcast.publish_track("track".into(), Some(timed_info())).unwrap();
	let catalog = MoqMediaCatalogProducer::new(broadcast.clone()).unwrap();
	let requests = broadcast.requests().unwrap();
	drop(route);
	assert!(routable(&consumer, "live").await);

	broadcast.close().unwrap();
	assert!(!routable(&consumer, "live").await, "the route outlived its broadcast");
	assert!(matches!(
		track.write_frame(frame(us(0), b"late")),
		Err(MoqError::Closed)
	));
	assert!(matches!(catalog.now(), Err(MoqError::Closed)));
	assert!(requests.requested_track().await.unwrap().is_none());
}

/// The last other handle dropping while the broadcast closes neither deadlocks nor leaves the
/// path routed, whichever comes first.
#[test]
fn a_drop_racing_a_close_ends_the_broadcast_once() {
	let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
	let origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let consumer = origin.consume();
	for _ in 0..200 {
		let route = origin.route("live".into(), MoqRouteOptions::default()).unwrap();
		let broadcast = route.broadcast();
		let track = broadcast.publish_track("track".into(), None).unwrap();
		let requests = track.requests().unwrap();
		let start = std::sync::Barrier::new(4);
		std::thread::scope(|scope| {
			scope.spawn(|| {
				start.wait();
				broadcast.close().unwrap();
			});
			for handle in [Box::new(track) as Handle, Box::new(requests), Box::new(route)] {
				let start = &start;
				scope.spawn(move || {
					start.wait();
					drop(handle);
				});
			}
		});
		let resolved = runtime.block_on(consumer.request("live".into(), None));
		assert!(resolved.is_err(), "the path outlived its broadcast");
	}
}

/// A media importer refuses a request from another broadcast, which it would not keep live.
#[tokio::test]
async fn an_importer_refuses_another_broadcasts_request() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let requests = broadcast.requests().unwrap();
	let _reader = spawn_subscribe_any(&broadcast, "wanted");
	let request = requests.requested_track().await.unwrap().unwrap();
	let target = || MoqMediaTarget::Requested {
		request: request.clone(),
	};
	let init = || audio_init(MoqAudioFormat::opus(), opus_head());

	let other = MoqBroadcastProducer::new().unwrap();
	assert!(matches!(
		MoqMediaTrackProducer::audio(&other, target(), init()),
		Err(MoqError::Codec { reason }) if reason.contains("another broadcast")
	));
	// Refused before it was taken, so its own broadcast can still answer it.
	MoqMediaTrackProducer::audio(&broadcast, target(), init()).unwrap();
}

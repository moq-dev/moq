//! Handles taken on a routed broadcast before a route serves it.

use super::*;

/// Raw reads of a broadcast a peer resolved through a cold on-demand claim follow the claim onto
/// the job it starts, then stay on that job: once it ends, a read neither follows the path nor
/// starts another job.
#[tokio::test(start_paused = true)]
async fn raw_reads_follow_a_cold_claim_onto_its_job_and_stay() {
	let (worker, viewer) = memory_pair("moq-lite-07").await;
	let claim = worker
		.publish()
		.claim("live".into(), MoqRouteOptions::default())
		.unwrap();
	let (started, mut jobs) = tokio::sync::mpsc::unbounded_channel();
	let _handler = {
		let claim = claim.clone();
		tokio::spawn(async move {
			let mut number = 0;
			while let Ok(Some(request)) = claim.requested().await {
				let job = request.route(hidden()).unwrap();
				let track = job
					.broadcast()
					.publish_track("data".into(), Some(timed_info()))
					.unwrap();
				number += 1;
				let number = number - 1;
				let group = track
					.append_group(frame(us(0), format!("job{number}").as_bytes()))
					.unwrap();
				group.finish().unwrap();
				job.announce().unwrap();
				if started.send((job, track)).is_err() {
					return;
				}
			}
		})
	};

	let broadcast = kio::clock::timeout(TIMEOUT, viewer.consume().request("live/cam".into(), None))
		.await
		.expect("the path resolves")
		.unwrap();
	let fetched = kio::clock::timeout(TIMEOUT, broadcast.fetch_group("data".into(), 0, None))
		.await
		.expect("the fetch answers")
		.expect("the fetch follows onto the job");
	let read = fetched.read_frame().await.unwrap().expect("the group's frame");
	assert_eq!(read.payload, b"job0".to_vec());
	let reader = kio::clock::timeout(TIMEOUT, broadcast.subscribe_track_ordered("data".into(), None))
		.await
		.expect("the subscription answers")
		.expect("the subscription reads the same job");
	let read = kio::clock::timeout(TIMEOUT, reader.read_frame())
		.await
		.expect("the job's frame arrives")
		.unwrap()
		.expect("the job's frame");
	assert_eq!(read.payload, b"job0".to_vec());

	let (job, track) = jobs.recv().await.expect("one job started");
	track.finish().unwrap();
	job.broadcast().close().unwrap();
	job.cancel();
	drop((reader, fetched));
	kio::clock::timeout(TIMEOUT, broadcast.closed())
		.await
		.expect("the broadcast ends with the job its reads settled on")
		.unwrap();
	let again = kio::clock::timeout(TIMEOUT, broadcast.subscribe_track_ordered("data".into(), None))
		.await
		.expect("the read settles rather than waiting on the path");
	assert!(again.is_err(), "a read after the job ended followed the path");
	assert!(jobs.try_recv().is_err(), "a read after the job ended started another");
	claim.cancel();
}

/// Calling `datagrams()` or answering a request with `serve()` on a cold claim does not lock the
/// broadcast handle onto the claim: both datagrams and stream reads still follow onto the job.
///
/// Each datagram track ages its datagrams on the clock it captured when created, here on this
/// runtime (the sessions) or the FFI runtime (`create_datagrams`, `datagrams`): both run on
/// frozen manual clocks, so a slow host can't expire a datagram. Its timeouts wait on the
/// frozen clock too, so a hang ends at nextest's terminate-after instead.
#[tokio::test]
async fn datagrams_and_serve_do_not_settle_a_cold_claim() {
	// Nextest runs each test in its own process, so this one starts the FFI runtime.
	assert!(
		crate::ffi::start_test_clock(),
		"the runtime already started: run under nextest"
	);
	let _clock = kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	let (worker, viewer) = memory_pair("moq-lite-07").await;
	let claim = worker
		.publish()
		.claim("live".into(), MoqRouteOptions::default())
		.unwrap();
	let (started, mut jobs) = tokio::sync::mpsc::unbounded_channel();
	let _handler = {
		let claim = claim.clone();
		tokio::spawn(async move {
			while let Ok(Some(request)) = claim.requested().await {
				let job = request.route(hidden()).unwrap();
				let track = job
					.broadcast()
					.publish_track("data".into(), Some(timed_info()))
					.unwrap();
				let group = track.append_group(frame(us(0), b"job")).unwrap();
				group.finish().unwrap();
				let datagrams = job.broadcast().create_datagrams("events".into(), None).unwrap();
				job.announce().unwrap();
				if started.send((job, track, datagrams)).is_err() {
					return;
				}
			}
		})
	};

	let broadcast = kio::clock::timeout(TIMEOUT, viewer.consume().request("live/cam".into(), None))
		.await
		.expect("the path resolves")
		.unwrap();

	// Opening datagrams before any stream read must neither settle the cold claim nor fail.
	let datagrams = broadcast.datagrams("events".into()).unwrap();

	// Serving the handle through another claim must also leave its provisional pin movable.
	let local = MoqOriginProducer::new(MoqOriginConfig::default());
	let local_claim = local.claim("proxy".into(), MoqRouteOptions::default()).unwrap();
	let local_consumer = local.consume();
	let serve_task = {
		let local_claim = local_claim.clone();
		let broadcast = broadcast.clone();
		tokio::spawn(async move {
			let request = local_claim.requested().await.unwrap().unwrap();
			request.serve(&broadcast).unwrap();
		})
	};
	let _proxied = kio::clock::timeout(TIMEOUT, local_consumer.request("proxy/cam".into(), None))
		.await
		.expect("proxy resolves")
		.unwrap();
	serve_task.await.unwrap();

	// Stream reads still follow the cold claim onto its job.
	let reader = kio::clock::timeout(TIMEOUT, broadcast.subscribe_track_ordered("data".into(), None))
		.await
		.expect("the subscription answers")
		.expect("stream read follows the cold claim onto its job");
	let read = kio::clock::timeout(TIMEOUT, reader.read_frame())
		.await
		.expect("the job's frame arrives")
		.unwrap()
		.expect("the job's frame");
	assert_eq!(read.payload, b"job".to_vec());

	// And the datagram consumer opened before the handoff also reads from the job.
	kio::clock::timeout(TIMEOUT, datagrams.info())
		.await
		.expect("datagrams info resolves")
		.expect("datagrams follow onto the job");
	let (job, track, dg_producer) = jobs.recv().await.expect("one job started");
	dg_producer
		.write(MoqDatagram {
			timestamp: MoqTimestamp::unscaled(1),
			payload: b"ping".to_vec(),
		})
		.unwrap();
	let received = kio::clock::timeout(TIMEOUT, datagrams.recv())
		.await
		.expect("datagram arrives")
		.unwrap()
		.expect("a datagram");
	assert_eq!(received.payload, b"ping");

	drop((reader, datagrams, track, dg_producer));
	job.broadcast().close().unwrap();
	job.cancel();
	claim.cancel();
	local_claim.cancel();
}

/// Constructing a routed JSON consumer starts its subscription immediately so publisher demand
/// becomes visible before its first read is awaited.
#[tokio::test(start_paused = true)]
async fn routed_json_consumers_start_demand_at_construction() {
	let (publisher, viewer) = memory_pair("moq-lite-07").await;
	let route = publisher
		.publish()
		.route("live".into(), MoqRouteOptions::default())
		.unwrap();
	let tracks = ["snapshot", "stream", "window"].map(|name| {
		route
			.broadcast()
			.publish_track(name.into(), Some(timed_info()))
			.unwrap()
	});

	let remote = kio::clock::timeout(TIMEOUT, viewer.consume().request("live".into(), None))
		.await
		.expect("the path resolves")
		.unwrap();
	let _snapshot = MoqJsonSnapshotConsumer::new(&remote, "snapshot".into(), None).unwrap();
	let _stream = MoqJsonStreamConsumer::new(&remote, "stream".into(), None).unwrap();
	let _window = MoqJsonWindowConsumer::new(&remote, "window".into(), None).unwrap();

	for track in tracks {
		let demand = track.demand().unwrap();
		while !demand.wanted() {
			kio::clock::timeout(TIMEOUT, demand.wanted_changed())
				.await
				.expect("publisher demand did not activate on construction")
				.unwrap();
		}
	}
}

/// Each JSON consumer of a cold on-demand path follows the claim onto the job its subscription
/// starts.
#[tokio::test(start_paused = true)]
async fn json_consumers_follow_a_cold_claim_onto_its_job() {
	let (worker, viewer) = memory_pair("moq-lite-07").await;
	let claim = worker
		.publish()
		.claim("live".into(), MoqRouteOptions::default())
		.unwrap();
	let (started, mut jobs) = tokio::sync::mpsc::unbounded_channel();
	let _handler = {
		let claim = claim.clone();
		tokio::spawn(async move {
			while let Ok(Some(request)) = claim.requested().await {
				let job = request.route(hidden()).unwrap();
				let broadcast = job.broadcast();
				let track = |name: &str| broadcast.publish_track(name.into(), Some(timed_info())).unwrap();
				let snapshot = MoqJsonSnapshotProducer::new(
					&broadcast,
					&track("snapshot"),
					MoqJsonSnapshotConfig { deltas: true },
				)
				.unwrap();
				snapshot.update("1".into(), us(0)).unwrap();
				let stream = MoqJsonStreamProducer::new(&broadcast, &track("stream")).unwrap();
				stream.append("2".into(), us(0)).unwrap();
				let window = MoqJsonWindowProducer::new(
					&track("window"),
					MoqJsonWindowConfig {
						checkpoint_records: None,
					},
				)
				.unwrap();
				window.push("3".into(), us(0)).unwrap();
				job.announce().unwrap();
				started.send((job, snapshot, stream, window)).unwrap();
			}
		})
	};

	for (name, expected) in [("snapshot", "1"), ("stream", "2"), ("window", "3")] {
		let broadcast = kio::clock::timeout(TIMEOUT, viewer.consume().request("live/cam".into(), None))
			.await
			.expect("the path resolves")
			.unwrap();
		let value = kio::clock::timeout(TIMEOUT, async {
			match name {
				"snapshot" => {
					let consumer = MoqJsonSnapshotConsumer::new(&broadcast, name.into(), None).unwrap();
					consumer.next().await.unwrap().unwrap().value
				}
				"stream" => {
					let consumer = MoqJsonStreamConsumer::new(&broadcast, name.into(), None).unwrap();
					consumer.next().await.unwrap().unwrap().value
				}
				_ => {
					let consumer = MoqJsonWindowConsumer::new(&broadcast, name.into(), None).unwrap();
					match consumer.next().await.unwrap().unwrap().event {
						MoqJsonWindowEvent::Push { value, .. } => value,
						other => panic!("expected a push: {other:?}"),
					}
				}
			}
		})
		.await
		.expect("the read follows the claim onto its job");
		assert_eq!(value, expected);
	}
	jobs.recv().await.expect("a job started");
	claim.cancel();
}

/// Sibling references resolved through a long-lived broadcast handle are not permanently pinned on
/// the parent handle, so a sibling that republishes under a new identity is reached on the next
/// resolution instead of staying stuck on the old one.
#[tokio::test(start_paused = true)]
async fn sibling_resolution_does_not_pin_stale_siblings_on_parent() {
	let (publisher, viewer) = memory_pair("moq-lite-07").await;
	let origin = publisher.publish();
	let consumer = viewer.consume();

	let catalog = origin.route("a/pub".into(), MoqRouteOptions::default()).unwrap();
	let first_sibling = origin.route("a/source".into(), MoqRouteOptions::default()).unwrap();
	let _first_audio = first_sibling
		.broadcast()
		.publish_track("audio".into(), Some(timed_info()))
		.unwrap();

	let broadcast = kio::clock::timeout(TIMEOUT, consumer.request("a/pub".into(), None))
		.await
		.expect("catalog resolves")
		.unwrap();

	let resolved_first = kio::clock::timeout(TIMEOUT, broadcast.resolve(referencing(Some("./source"))))
		.await
		.expect("first resolve")
		.unwrap();
	let first_id = resolved_first.inner().info().identity.clone();
	kio::clock::timeout(TIMEOUT, resolved_first.subscribe_track_ordered("audio".into(), None))
		.await
		.expect("first subscribe")
		.unwrap();
	drop(resolved_first);

	// Retire the first sibling and announce a replacement at the same sibling path.
	first_sibling.broadcast().close().unwrap();
	first_sibling.cancel();
	let second_sibling = origin.route("a/source".into(), MoqRouteOptions::default()).unwrap();
	let _second_audio = second_sibling
		.broadcast()
		.publish_track("audio2".into(), Some(timed_info()))
		.unwrap();
	let following = consumer.follow("a/source".into(), None).unwrap();
	loop {
		let next = kio::clock::timeout(TIMEOUT, following.available())
			.await
			.expect("replacement sibling announces")
			.unwrap();
		if next.is_some_and(|b| b.inner().info().identity != first_id) {
			break;
		}
	}

	let resolved_second = kio::clock::timeout(TIMEOUT, broadcast.resolve(referencing(Some("./source"))))
		.await
		.expect("second resolve")
		.unwrap();
	kio::clock::timeout(TIMEOUT, resolved_second.subscribe_track_ordered("audio2".into(), None))
		.await
		.expect("second subscribe")
		.expect("parent handle should resolve the replacement sibling, not a stale pin");

	catalog.broadcast().close().unwrap();
	catalog.cancel();
	second_sibling.broadcast().close().unwrap();
	second_sibling.cancel();
}

/// On a routed local broadcast with an on-demand datagram handler, `set_priority` before the
/// handler accepts the request updates the in-flight consumer immediately so the handler sees it.
#[tokio::test(start_paused = true)]
async fn routed_datagrams_apply_priority_before_handler_accepts() {
	let (origin, driver) = moq_net::origin::Producer::new(moq_net::origin::Config::default());
	let _driver = tokio::spawn(moq_net::clock::run(driver));
	let route = origin.route("live", Default::default()).unwrap();
	let requests = route.broadcast().requests();
	let mut datagrams = requests.datagrams();
	let consumer = origin.consume();
	let raw = kio::clock::timeout(TIMEOUT, consumer.request("live", None))
		.await
		.expect("route resolves")
		.unwrap();
	let routed = MoqBroadcastConsumer::routed(raw, consumer, crate::ffi::Background::default());

	let sub = routed.datagrams("events".into()).unwrap();
	sub.set_priority(10).unwrap();

	let request = kio::clock::timeout(TIMEOUT, datagrams.requested())
		.await
		.expect("handler receives datagram request")
		.unwrap();
	assert_eq!(
		request.priority(),
		Some(10),
		"handler should see priority change made before acceptance"
	);
	let _producer = request.accept(Default::default());
	kio::clock::timeout(TIMEOUT, sub.info())
		.await
		.expect("info resolves")
		.unwrap();
	assert_eq!(sub.priority().unwrap(), 10);
}

/// On a local broadcast obtained through `follow()`, opening a missing datagram track with no
/// request handler returns `NotFound` synchronously from `datagrams()`.
#[tokio::test(start_paused = true)]
async fn routed_local_datagrams_returns_not_found_synchronously() {
	let (origin, driver) = moq_net::origin::Producer::new(moq_net::origin::Config::default());
	let _driver = tokio::spawn(moq_net::clock::run(driver));
	let _route = origin.route("live", Default::default()).unwrap();
	let consumer = origin.consume();
	let raw = kio::clock::timeout(TIMEOUT, consumer.follow("live", None).unwrap().available())
		.await
		.expect("route announces")
		.unwrap()
		.expect("broadcast available");
	let followed = MoqBroadcastConsumer::pinned(raw, consumer, crate::ffi::Background::default());

	assert!(
		matches!(followed.datagrams("missing".into()), Err(MoqError::NotFound)),
		"missing local datagram track without handler should fail synchronously with NotFound"
	);
}

/// A broadcast requested without an identity ends only once nothing serves its path: when the
/// identity it resolved closes, as a cold claim's does once its job announces through a relay, it
/// follows the identity that took the path over. One requested by identity ends with it.
#[tokio::test(start_paused = true)]
async fn closed_follows_a_routed_broadcast_onto_its_replacement() {
	let (publisher, viewer) = memory_pair("moq-lite-07").await;
	let origin = publisher.publish();
	let old = origin.route("live".into(), MoqRouteOptions::default()).unwrap();
	let consumer = viewer.consume();
	let routed = kio::clock::timeout(TIMEOUT, consumer.request("live".into(), None))
		.await
		.expect("the path resolves")
		.unwrap();
	let pinned = kio::clock::timeout(TIMEOUT, consumer.request("live".into(), Some(old.identity())))
		.await
		.expect("the identity resolves")
		.unwrap();
	let new = origin.route("live".into(), MoqRouteOptions::default()).unwrap();
	let track = new
		.broadcast()
		.publish_track("data".into(), Some(timed_info()))
		.unwrap();

	old.broadcast().close().unwrap();
	old.cancel();
	kio::clock::timeout(TIMEOUT, pinned.closed())
		.await
		.expect("a broadcast requested by identity ends with it")
		.unwrap();
	assert!(
		kio::clock::timeout(TIMEOUT, routed.closed()).await.is_err(),
		"the identity that took the path over still serves"
	);
	// Reads follow it too.
	let reader = kio::clock::timeout(TIMEOUT, routed.subscribe_track_ordered("data".into(), None))
		.await
		.expect("the subscription answers")
		.expect("the subscription reads the replacement");

	track.finish().unwrap();
	new.broadcast().close().unwrap();
	new.cancel();
	kio::clock::timeout(TIMEOUT, routed.closed())
		.await
		.expect("nothing serves the path any more")
		.unwrap();
	drop(reader);
}

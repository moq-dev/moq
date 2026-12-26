//! What a publish leaves in the origin, and how it ends there.

use super::*;

/// The max age a publish declares has to reach the media tracks the FLV importer
/// mints, not stop at the catalog producer it was set on.
#[tokio::test(start_paused = true)]
async fn publisher_declares_the_configured_max_age() {
	let origin = moq_tokio::origin::spawn();
	let config = moq_mux::catalog::Config::default().with_max_age(Duration::from_secs(3));
	let mut publisher = Publisher::new(&origin, "live/cam0", config, Default::default()).unwrap();
	// The track is minted at the first keyframe, which says where the parameter sets live.
	for message in one_keyframe() {
		publisher.push(flv::TAG_VIDEO, 0, &message.data).unwrap();
	}
	let broadcast = available(&origin.consume()).await;
	let info = broadcast.track("0.flv-v").unwrap().info().await.unwrap();
	assert_eq!(info.max_age, Some(Duration::from_secs(3)));
}

/// How [`a_publish_ends_as_its_client_does`] ends one.
#[derive(Clone, Copy, Debug)]
enum Cause {
	Unpublish,
	Hangup,
	Stop,
	TimestampRestart,
}

/// An unpublish is a clean end: the finished broadcast stays up for the linger, then closes. A
/// hangup and a fired stop finish the media and catalog where they got to and close at once, so a
/// reader sees the publisher go. A restarted timestamp domain fails the publish instead, leaving
/// its tracks unfinished.
#[tokio::test(start_paused = true)]
async fn a_publish_ends_as_its_client_does() {
	const LINGER: Duration = Duration::from_secs(10);
	for (cause, linger, clean) in [
		(Cause::Unpublish, LINGER, true),
		(Cause::Hangup, Duration::ZERO, true),
		(Cause::Stop, Duration::ZERO, true),
		(Cause::TimestampRestart, Duration::ZERO, false),
	] {
		let origin = moq_tokio::origin::spawn();
		let consumer = origin.consume();
		let (encoder, edge) = pipe();
		let mut ingest = moq_mux::Ingest::default();
		ingest.linger = LINGER;
		let stop = ingest.stop.clone();
		let accept = tokio::spawn(async move {
			let mut import = Import::new(&origin, cam0());
			import.ingest = ingest;
			publish_request(edge).await.accept(import).await
		});
		let mut encoder = forward::dial(encoder).await.unwrap();
		let [before @ .., restart] = &forward::rewind()[..4] else {
			unreachable!()
		};
		forward::send(&mut encoder, before).await;

		let broadcast = available(&consumer).await;
		let mut media = subscribe(&broadcast, "0.flv-a").await;
		let mut catalog = subscribe(&broadcast, hang::Catalog::DEFAULT_NAME).await;
		assert!(media.recv_group().await.unwrap().is_some(), "the media is published");

		let start = kio::clock::Instant::now();
		// Held through the end, so only `cause` ends the publish.
		let _encoder = match cause {
			Cause::Unpublish => {
				encoder.finish().await.unwrap();
				None
			}
			Cause::Hangup => {
				drop(encoder);
				None
			}
			Cause::Stop => {
				stop.stop();
				Some(encoder)
			}
			Cause::TimestampRestart => {
				forward::send(&mut encoder, std::slice::from_ref(restart)).await;
				Some(encoder)
			}
		};
		let result = accept.await.unwrap();
		assert_eq!(result.is_ok(), clean, "{cause:?}: {result:?}");
		assert_eq!(start.elapsed(), linger, "{cause:?}");
		assert!(broadcast.is_closed(), "{cause:?}");
		for track in [&mut media, &mut catalog] {
			let end = loop {
				match track.recv_group().await {
					Ok(Some(_)) => continue,
					end => break end.map(drop),
				}
			};
			assert_eq!(end.is_ok(), clean, "{cause:?}: {end:?}");
		}
	}
}

/// A client that never reads its replies cannot hold a publish past the idle budget, nor past a
/// stop.
#[tokio::test(start_paused = true)]
async fn a_blocked_control_reply_cannot_hold_a_publish() {
	for stop_after in [None, Some(Duration::from_secs(1))] {
		let (mut publish, _client) = pending().await;
		peer::fill(&mut publish.wire.stream);
		let origin = moq_tokio::origin::spawn();
		let import = import(&origin);
		let stop = import.ingest.stop.clone();
		let start = kio::clock::Instant::now();
		let (result, ()) = tokio::join!(publish.accept(import), async {
			if let Some(after) = stop_after {
				kio::clock::sleep(after).await;
				stop.stop();
			}
		});
		match stop_after {
			Some(_) => result.unwrap(),
			None => {
				let err = result.unwrap_err().to_string();
				assert!(err.contains("blocked RTMP control output"), "{err}");
			}
		}
		assert_eq!(start.elapsed(), stop_after.unwrap_or(PUBLISH_IDLE_TIMEOUT));
	}
}

#[tokio::test(start_paused = true)]
#[tracing_test::traced_test]
async fn publish_metadata_drops_warn_once() {
	let (client, server) = pipe();
	// Neither data that is no AMF0 nor a custom script message describes the stream.
	let messages = [bytes::Bytes::new(), peer::cue_point().into()]
		.map(|data| Message::new(MessageKind::Data, data, 0))
		.into();
	let origin = moq_tokio::origin::spawn();
	let (result, ()) = tokio::join!(
		async { publish_request(server).await.accept(import(&origin)).await },
		publish_messages(client, messages, Leave::Unpublish)
	);
	result.unwrap();
	logs_assert(|lines| discarded_once(lines, 2));
}

/// A publish withdrawn (`deleteStream`) in the same read as its request is no request.
#[tokio::test(start_paused = true)]
async fn a_publish_withdrawn_in_one_read_is_no_request() {
	let (client, server) = pipe();
	let client = async {
		let mut wire = Wire::new(client);
		let mut client = kodecs_rtmp::Client::publish(client::Config::default(), APP, "cam0", SEED);
		loop {
			let client::Step::Pending(pending) = client.poll_ready(wire.elapsed()) else {
				panic!("the withdrawn publish was answered");
			};
			client = pending;
			let io = client.io();
			// Only once `publish` is queued can it be withdrawn, in the same write.
			if io.outgoing().windows(7).any(|name| name == b"publish") {
				let withdrawn = [io.outgoing(), &peer::delete_stream()].concat();
				wire.stream.write_all(&withdrawn).await.unwrap();
				let _ = wire.stream.read_to_end(&mut Vec::new()).await;
				return;
			}
			wire.exchange(io).await.unwrap();
		}
	};
	let (request, ()) = tokio::join!(Request::handshake(server, "127.0.0.1:1935".parse().unwrap()), client);
	assert!(request.unwrap().is_none(), "a withdrawn publish was handed out");
}

/// Encoders carry tokens in `app`, `tcUrl`, and the stream key, so no
/// log event may repeat them, whether in the query, the path, or the userinfo.
#[tokio::test(start_paused = true)]
#[tracing_test::traced_test]
async fn connect_and_publish_logs_leak_no_credentials() {
	const SECRET: &str = "s3cr3t-tok3n";

	let (client, server) = pipe();
	let client = async move {
		let mut wire = Wire::new(client);
		let mut config = client::Config::default();
		config.tc_url = Some(format!(
			"rtmp://user:{SECRET}@ingest.test:1935/live/{SECRET}?jwt={SECRET}"
		));
		let (app, key) = (
			format!("live/{SECRET}?jwt={SECRET}"),
			format!("private-camera?jwt={SECRET}"),
		);
		let ask = kodecs_rtmp::Client::publish(config, &app, &key, SEED);
		let publisher = peer::dial(&mut wire, ask).await.unwrap().unwrap();
		let mut io = publisher.finish(wire.elapsed()).unwrap();
		wire.flush(&mut io).await.unwrap();
	};
	let server = async move {
		let mut published = publish_request(server).await.open().await.unwrap();
		assert_eq!(published.next().await.unwrap(), None);
		assert!(published.unpublished());
	};
	tokio::join!(client, server);

	assert!(logs_contain("rtmp connect"), "the connect event never logged");
	assert!(logs_contain("rtmp publish opened"), "the publish event never logged");
	assert!(logs_contain("ingest.test"), "the dialed host should still be logged");
	assert!(!logs_contain("private-camera"));
	assert!(!logs_contain(SECRET), "a credential reached the logs");
}

/// Publish one keyframe into `origin` over a new connection, returning the encoder's task and the
/// accepting one.
fn publish_keyframe(
	origin: &origin::Producer,
	linger: Duration,
	leave: Leave,
) -> (tokio::task::JoinHandle<()>, tokio::task::JoinHandle<Result<()>>) {
	let (encoder, edge) = pipe();
	let encoder = tokio::spawn(publish_messages(encoder, one_keyframe(), leave));
	let origin = origin.clone();
	let accept = tokio::spawn(async move {
		let mut import = Import::new(&origin, cam0());
		import.ingest.linger = linger;
		publish_request(edge).await.accept(import).await
	});
	(encoder, accept)
}

/// The server hangs up on an encoder that unpublished before it lingers. A late subscriber still
/// reads the finished media during the linger, and an encoder reconnecting under the same key takes the path without ending it.
#[tokio::test(start_paused = true)]
async fn a_reconnect_leaves_the_linger_running() {
	const LINGER: Duration = Duration::from_secs(10);
	let origin = moq_tokio::origin::spawn();
	let consumer = origin.consume();
	let start = kio::clock::Instant::now();
	let (encoder, accept) = publish_keyframe(&origin, LINGER, Leave::Unpublish);
	encoder.await.unwrap();
	assert_eq!(
		start.elapsed(),
		Duration::ZERO,
		"the encoder was held through the linger"
	);

	kio::clock::sleep(Duration::from_secs(5)).await;
	let finished = consumer.request("live/cam0", None).await.unwrap();
	let mut video = subscribe(&finished, "0.flv-v").await;
	assert!(
		video.recv_group().await.unwrap().is_some(),
		"the late subscriber reads the tail"
	);

	let _reconnect = publish_keyframe(&origin, LINGER, Leave::Hangup);
	kio::clock::sleep(Duration::from_secs(1)).await;
	assert!(!accept.is_finished(), "the newer publisher leaves the linger running");
	assert!(!finished.is_closed());

	accept.await.unwrap().unwrap();
	assert_eq!(start.elapsed(), LINGER);
	assert!(finished.is_closed());
}

/// An encoder reconnecting under the same key while its stale connection is still
/// open restarts the broadcast at once: each connection is its own identity, so a
/// fresh request reaches the reconnect, while the stale viewer stays on the old one
/// until it leaves.
#[tokio::test(start_paused = true)]
async fn a_reconnect_replaces_the_stale_publish() {
	let origin = moq_tokio::origin::spawn();
	let consumer = origin.consume();
	let (_encoder, stale_accept) = publish_keyframe(&origin, Duration::ZERO, Leave::Stay);
	let stale = available(&consumer).await;
	let mut catalog = subscribe(&stale, hang::Catalog::DEFAULT_NAME).await;

	let start = kio::clock::Instant::now();
	let mut routes = consumer.routes();
	let _fresh = publish_keyframe(&origin, Duration::ZERO, Leave::Stay);
	loop {
		let event = routes.next().await.expect("the routes ended");
		if matches!(event.kind, moq_net::origin::RouteKind::Restart) {
			break;
		}
	}
	assert_eq!(
		start.elapsed(),
		Duration::ZERO,
		"the reconnect restarts the broadcast at once"
	);

	let drained = async { while catalog.recv_group().await.unwrap().is_some() {} };
	let ended = kio::clock::timeout(Duration::from_secs(1), drained).await;
	assert!(ended.is_err(), "the stale viewer ended");
	assert!(!stale_accept.is_finished(), "the stale connection is still open");

	let fresh = consumer.request("live/cam0", None).await.unwrap();
	assert!(!fresh.is_clone(&stale), "viewers reach the reconnected publish");
}

//! Datagram tracks, in process and across a connection.

use super::*;

#[tokio::test]
async fn raw_track_datagram_roundtrip() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	// A datagram track captures its clock at creation. Freeze just that clock so a
	// scheduling pause between write and recv cannot expire the only datagram, while
	// leaving the runtime and recv timeout on their own clocks.
	let track = {
		let _clock = frozen_datagram_clock();
		broadcast
			.create_datagrams(
				"events".into(),
				Some(MoqDatagramInfo {
					priority: 0,
					timescale: Some(1_000_000),
				}),
			)
			.unwrap()
	};
	let consumer = track.consume().unwrap();
	let payload = b"hello datagram".to_vec();

	// A local reader receives what is sent after it was created, before its first read.
	track
		.write(MoqDatagram {
			timestamp: us(123_456),
			payload: payload.clone(),
		})
		.unwrap();
	let datagram = kio::clock::timeout(TIMEOUT, consumer.recv())
		.await
		.expect("timed out waiting for datagram")
		.unwrap()
		.expect("expected a datagram");

	assert_eq!(micros(datagram.timestamp), 123_456);
	assert_eq!(datagram.payload, payload);
}

/// A datagram handler keeps its broadcast alive independently of the stream handler.
#[tokio::test]
async fn requested_datagrams_outlive_the_broadcast_handle() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let requests = broadcast.requests().unwrap();
	let datagrams = requests.datagrams().unwrap();
	let consumer = broadcast.consume().unwrap().datagrams("events".into()).unwrap();
	drop(requests);
	drop(broadcast);
	let request = datagrams.requested().await.unwrap().expect("the requests ended");
	assert_eq!(request.name().unwrap(), "events");
	assert_eq!(request.priority().unwrap(), Some(0));
	let producer = request.accept(None).unwrap();
	producer
		.write(MoqDatagram {
			timestamp: MoqTimestamp::unscaled(0),
			payload: b"beep".to_vec(),
		})
		.unwrap();
	assert_eq!(consumer.recv().await.unwrap().unwrap().payload, b"beep");
}

/// A server publishing `path` and a client following it over `versions`, the defaults when
/// empty: the server's broadcast, the client's view of it, the client's session,
/// and what keeps the server side alive.
async fn datagram_connection(
	path: &str,
	versions: Vec<String>,
) -> (Announced, Arc<MoqBroadcastConsumer>, Arc<MoqSession>, impl Sized) {
	crate::ffi::start_host_clock();
	let server_origin = MoqOriginProducer::new(MoqOriginConfig::default());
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
	let broadcast = create_announced(&server_origin, path);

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
	let session = kio::clock::timeout(TIMEOUT, client.connect(format!("https://{addr}")))
		.await
		.expect("connect timed out")
		.expect("connect failed");
	let server_session = kio::clock::timeout(TIMEOUT, accept).await.unwrap().unwrap();
	let followed = viewer.consume().follow(path.into(), None).unwrap();
	let remote = kio::clock::timeout(TIMEOUT, followed.available())
		.await
		.expect("timed out waiting for the broadcast")
		.unwrap()
		.unwrap();
	(broadcast, remote, session, (server, server_origin, server_session))
}

/// Freezes the clock of each datagram track created while held. A track ages its datagrams
/// on the clock it captured when created and drops them past 20 ms, so a loaded host slow to
/// schedule a session or the reader would lose the only one a test writes. Hold it only around
/// creating tracks: a timer armed under it never fires. A remote reader's track is created
/// under it only when its broadcast is already available, so its consumer opens at once.
fn frozen_datagram_clock() -> impl Sized {
	kio::clock::Deadlines::with_wall(kio::clock::Instant::ZERO, kio::clock::Manual::WALL_START).enter()
}

/// A native datagram-only reader reaches a publisher over the lite-06 bridge.
#[tokio::test]
async fn datagrams_cross_lite06() {
	let (broadcast, remote, session, _server) = datagram_connection("sensor", vec!["moq-lite-06".into()]).await;
	let (producer, consumer) = {
		let _clock = frozen_datagram_clock();
		let producer = broadcast
			.create_datagrams(
				"events".into(),
				Some(MoqDatagramInfo {
					timescale: Some(90_000),
					priority: 7,
				}),
			)
			.unwrap();
		(producer, remote.datagrams("events".into()).unwrap())
	};
	// A lite-06 receiver drops the wire's timestamps, so the track is scale-less and a datagram
	// carries its sequence, the sender's key.
	assert_eq!(consumer.info().await.unwrap().timescale, None);
	producer.priority_changed(None).await.unwrap();
	producer
		.write(MoqDatagram {
			timestamp: MoqTimestamp {
				value: 1,
				scale: Some(90_000),
			},
			payload: b"tick".to_vec(),
		})
		.unwrap();
	let datagram = kio::clock::timeout(TIMEOUT, consumer.recv())
		.await
		.unwrap()
		.unwrap()
		.unwrap();
	assert_eq!(datagram.payload, b"tick");
	assert_eq!(datagram.timestamp, MoqTimestamp { value: 1, scale: None });
	assert!(matches!(session.state().phase, MoqConnectionPhase::Connected { version } if version == "moq-lite-06"));
}

/// An on-demand datagram-only track reaches a reader over the lite-06 bridge while a
/// stream handler leaves the name unanswered: the datagram handler's answer serves it.
#[tokio::test]
async fn requested_datagrams_cross_lite06() {
	requested_datagrams_cross(vec!["moq-lite-06".into()], "moq-lite-06").await;
}

#[tokio::test]
async fn requested_datagrams_cross_a_default_connection() {
	requested_datagrams_cross(vec![], "moq-lite-07").await;
}

#[tokio::test]
async fn requested_datagrams_cross_lite07() {
	requested_datagrams_cross(vec!["moq-lite-07".into()], "moq-lite-07").await;
}

/// Reads a datagram track a datagram handler accepts over `versions`, which negotiate
/// `negotiated`, while the broadcast's stream handler stays alive and never answers.
async fn requested_datagrams_cross(versions: Vec<String>, negotiated: &str) {
	let (broadcast, remote, session, _server) = datagram_connection("sensor", versions).await;
	let requests = broadcast.requests().unwrap();
	let datagrams = requests.datagrams().unwrap();
	// A local reader asks first, so the request the remote reader joins was created on the
	// frozen clock rather than by the server session on the host clock.
	let (_local, consumer) = {
		let _clock = frozen_datagram_clock();
		let local = broadcast.consume().unwrap().datagrams("events".into()).unwrap();
		(local, remote.datagrams("events".into()).unwrap())
	};
	let request = kio::clock::timeout(TIMEOUT, datagrams.requested())
		.await
		.unwrap()
		.unwrap()
		.expect("the requests ended");
	let producer = request.accept(None).unwrap();
	consumer.info().await.unwrap();
	producer
		.write(MoqDatagram {
			timestamp: MoqTimestamp::unscaled(0),
			payload: b"only".to_vec(),
		})
		.unwrap();
	let datagram = kio::clock::timeout(TIMEOUT, consumer.recv())
		.await
		.unwrap()
		.unwrap()
		.unwrap();
	assert_eq!(datagram.payload, b"only");
	assert!(matches!(session.state().phase, MoqConnectionPhase::Connected { version } if version == negotiated));
}

#[tokio::test]
async fn datagram_demand_is_independent_and_aggregates_priority() {
	// The track captures the FFI runtime's clock at creation. Host scheduling
	// must not expire the datagrams while we check priority and stream demand.
	assert!(
		crate::ffi::start_test_clock(),
		"the runtime already started: run under nextest"
	);
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let stream = broadcast.publish_track("events".into(), None).unwrap();
	let demand = stream.demand().unwrap();
	let producer = broadcast.create_datagrams("events".into(), None).unwrap();
	assert_eq!(producer.priority().unwrap(), None);
	producer
		.write(MoqDatagram {
			timestamp: MoqTimestamp::unscaled(0),
			payload: b"before".to_vec(),
		})
		.unwrap();
	let first = broadcast.consume().unwrap().datagrams("events".into()).unwrap();
	let second = producer.consume().unwrap();
	first.set_priority(-5).unwrap();
	second.set_priority(10).unwrap();
	assert_eq!(producer.priority().unwrap(), Some(10));
	assert!(!demand.wanted());
	producer
		.write(MoqDatagram {
			timestamp: MoqTimestamp::unscaled(7),
			payload: b"seven".to_vec(),
		})
		.unwrap();
	let received = first.recv().await.unwrap().unwrap();
	assert_eq!(received.timestamp, MoqTimestamp::unscaled(7));
	assert_eq!(received.payload, b"seven");
	producer
		.write(MoqDatagram {
			timestamp: MoqTimestamp::unscaled(8),
			payload: b"eight".to_vec(),
		})
		.unwrap();
	second.cancel();
	assert_eq!(producer.priority_changed(Some(10)).await.unwrap(), Some(-5));
	stream.finish().unwrap();
	assert_eq!(first.recv().await.unwrap().unwrap().payload, b"eight");
	producer.finish().unwrap();
	assert!(first.recv().await.unwrap().is_none());
}

#[tokio::test]
async fn datagram_cancel_releases_demand_and_wakes_reads() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let producer = broadcast.create_datagrams("events".into(), None).unwrap();
	let consumer = producer.consume().unwrap();
	let pending = {
		let consumer = consumer.clone();
		spawn_parked(async move { consumer.recv().await }).await
	};
	consumer.cancel();
	assert!(matches!(pending.await.unwrap(), Err(MoqError::Cancelled)));
	assert_eq!(producer.priority_changed(Some(0)).await.unwrap(), None);
}

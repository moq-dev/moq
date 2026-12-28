//! JSON snapshot, stream, and window tracks.

use super::*;

/// `next` yields every state in order with its timestamp; `latest` skips to the newest.
#[tokio::test]
async fn json_snapshot_roundtrip() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let config = MoqJsonSnapshotConfig { deltas: true };
	let info = MoqTrackInfo {
		priority: 0,
		max_age: Some(Duration::ZERO),
		timescale: Some(1_000_000),
		refresh: Default::default(),
		compression: Some(MoqCompression::deflate()),
	};
	let track = broadcast.publish_track("meta".into(), Some(info)).unwrap();
	let producer = MoqJsonSnapshotProducer::new(&broadcast, &track, config.clone()).unwrap();
	assert!(
		matches!(track.demand(), Err(MoqError::Closed)),
		"the producer takes over the track"
	);
	let consumer = MoqJsonSnapshotConsumer::new(&broadcast.consume().unwrap(), "meta".into(), None).unwrap();

	for n in 1..=4 {
		producer.update(format!(r#"{{"a":{n}}}"#), us(n * 1000)).unwrap();
	}

	let value = kio::clock::timeout(TIMEOUT, consumer.next())
		.await
		.expect("timed out waiting for json snapshot")
		.unwrap()
		.expect("expected a value");
	assert_eq!(
		serde_json::from_str::<serde_json::Value>(&value.value).unwrap(),
		serde_json::json!({ "a": 1 })
	);
	assert_eq!(micros(value.timestamp), 1000);

	let value = kio::clock::timeout(TIMEOUT, consumer.next())
		.await
		.expect("timed out waiting for json snapshot delta")
		.unwrap()
		.expect("expected a value");
	assert_eq!(
		serde_json::from_str::<serde_json::Value>(&value.value).unwrap(),
		serde_json::json!({ "a": 2 })
	);
	assert_eq!(micros(value.timestamp), 2000);

	// `latest` skips the buffered third state.
	let value = kio::clock::timeout(TIMEOUT, consumer.latest())
		.await
		.expect("timed out waiting for the latest json snapshot")
		.unwrap()
		.expect("expected a value");
	assert_eq!(
		serde_json::from_str::<serde_json::Value>(&value.value).unwrap(),
		serde_json::json!({ "a": 4 })
	);
	assert_eq!(micros(value.timestamp), 4000);

	producer.finish().unwrap();
	assert!(matches!(
		producer.update(r#"{"a":5}"#.into(), us(5000)),
		Err(MoqError::Closed)
	));
	let end = kio::clock::timeout(TIMEOUT, consumer.next())
		.await
		.expect("timed out waiting for the end of the json snapshot")
		.unwrap();
	assert_eq!(end, None);
}

/// An idle snapshot producer restates its value in a fresh group once a join finds more deltas
/// than the track's refresh ratio allows.
#[tokio::test]
async fn json_snapshot_refreshes_for_a_joiner() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast
		.publish_track(
			"meta".into(),
			Some(MoqTrackInfo {
				priority: 127,
				max_age: Some(Duration::ZERO),
				refresh: MoqTrackRefresh {
					ratio: Some(1),
					interval: None,
				},
				timescale: Some(1_000_000),
				compression: None,
			}),
		)
		.unwrap();
	let config = MoqJsonSnapshotConfig { deltas: true };
	let producer = MoqJsonSnapshotProducer::new(&broadcast, &track, config.clone()).unwrap();
	for n in 0..4 {
		producer.update(format!(r#"{{"n":{n}}}"#), us(n * 1000)).unwrap();
	}

	// The join crosses the ratio, so the producer restates the value without another update. The
	// joiner may read the open group first or skip straight to the restatement.
	let joiner = subscribe(&broadcast, "meta").await;
	let refreshed = kio::clock::timeout(TIMEOUT, async {
		loop {
			let group = joiner.recv_group().await.unwrap().expect("expected a group");
			if group.start() > 0 {
				return group;
			}
		}
	})
	.await
	.expect("timed out waiting for the refresh");
	assert_eq!(
		refreshed.start(),
		3001,
		"the restatement starts one tick after the value"
	);
	let consumer = MoqJsonSnapshotConsumer::new(&broadcast.consume().unwrap(), "meta".into(), None).unwrap();
	let value = kio::clock::timeout(TIMEOUT, consumer.next())
		.await
		.expect("timed out waiting for the restated value")
		.unwrap()
		.expect("expected a value");
	assert_eq!(
		serde_json::from_str::<serde_json::Value>(&value.value).unwrap(),
		serde_json::json!({ "n": 3 })
	);

	producer.finish().unwrap();
}

/// JSON producers report subscriber demand through a handle, like the media and raw track producers.
#[tokio::test]
async fn json_demand() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let snapshot_config = MoqJsonSnapshotConfig { deltas: true };
	let track = broadcast.publish_track("status".into(), Some(timed_info())).unwrap();
	let snapshot = MoqJsonSnapshotProducer::new(&broadcast, &track, snapshot_config.clone()).unwrap();
	let track = broadcast.publish_track("events".into(), Some(timed_info())).unwrap();
	let stream = MoqJsonStreamProducer::new(&broadcast, &track).unwrap();
	let snapshot_demand = snapshot.demand().unwrap();
	let stream_demand = stream.demand().unwrap();
	assert_eq!(snapshot_demand.name(), "status");
	assert_eq!(stream_demand.name(), "events");
	assert!(!snapshot_demand.wanted());

	let snapshot_consumer = MoqJsonSnapshotConsumer::new(&broadcast.consume().unwrap(), "status".into(), None).unwrap();
	let stream_consumer = MoqJsonStreamConsumer::new(&broadcast.consume().unwrap(), "events".into(), None).unwrap();

	kio::clock::timeout(TIMEOUT, snapshot_demand.until_wanted())
		.await
		.expect("timed out waiting for the json snapshot to become used")
		.unwrap();
	kio::clock::timeout(TIMEOUT, stream_demand.until_wanted())
		.await
		.expect("timed out waiting for the json stream to become used")
		.unwrap();
	assert!(snapshot_demand.wanted());

	drop(snapshot_consumer);
	drop(stream_consumer);
	kio::clock::timeout(TIMEOUT, snapshot_demand.until_unwanted())
		.await
		.expect("timed out waiting for the json snapshot to become unused")
		.unwrap();
	kio::clock::timeout(TIMEOUT, stream_demand.until_unwanted())
		.await
		.expect("timed out waiting for the json stream to become unused")
		.unwrap();

	snapshot.finish().unwrap();
	stream.finish().unwrap();
	assert!(matches!(snapshot.demand(), Err(MoqError::Closed)));
	assert!(matches!(stream.demand(), Err(MoqError::Closed)));
	assert!(matches!(snapshot_demand.until_wanted().await, Err(MoqError::Closed)));
	assert!(matches!(stream_demand.until_wanted().await, Err(MoqError::Closed)));
}

/// Read the next window event, failing the test if none arrives.
async fn next_window(consumer: &MoqJsonWindowConsumer) -> Option<MoqJsonWindowTimed> {
	kio::clock::timeout(TIMEOUT, consumer.next())
		.await
		.expect("timed out waiting for a json window event")
		.unwrap()
}

fn window_push(index: u64, n: u64) -> MoqJsonWindowEvent {
	MoqJsonWindowEvent::Push {
		index,
		value: format!(r#"{{"n":{n}}}"#),
	}
}

/// A live reader sees each push and pop in order, with its timestamp.
#[tokio::test]
async fn json_window_roundtrip() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let config = MoqJsonWindowConfig {
		checkpoint_records: None,
	};
	let track = broadcast.publish_track("log".into(), Some(timed_info())).unwrap();
	let producer = MoqJsonWindowProducer::new(&track, config.clone()).unwrap();
	assert!(
		matches!(track.demand(), Err(MoqError::Closed)),
		"the producer takes over the track"
	);
	let consumer = MoqJsonWindowConsumer::new(&broadcast.consume().unwrap(), "log".into(), None).unwrap();

	for n in 0..3 {
		producer.push(format!(r#"{{"n":{n}}}"#), us(n * 1000)).unwrap();
	}
	producer.pop(2, us(3000)).unwrap();

	for n in 0..3 {
		let event = next_window(&consumer).await.expect("expected a push");
		assert_eq!(
			event,
			MoqJsonWindowTimed {
				event: window_push(n, n),
				timestamp: us(n * 1000),
			}
		);
	}
	assert_eq!(
		next_window(&consumer).await,
		Some(MoqJsonWindowTimed {
			event: MoqJsonWindowEvent::Pop { start: 0, end: 2 },
			timestamp: us(3000),
		})
	);

	producer.finish().unwrap();
	assert!(matches!(
		producer.push(r#"{"n":3}"#.into(), us(4000)),
		Err(MoqError::Closed)
	));
	assert!(matches!(producer.pop(1, us(4000)), Err(MoqError::Closed)));
	assert_eq!(next_window(&consumer).await, None);
}

/// A finished window outlives its handles: the broadcast keeps it, so a late subscriber still
/// reads it until the broadcast closes.
#[tokio::test]
async fn json_window_finish_serves_a_late_subscriber() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let config = MoqJsonWindowConfig {
		checkpoint_records: None,
	};
	let track = broadcast.publish_track("log".into(), Some(timed_info())).unwrap();
	let producer = MoqJsonWindowProducer::new(&track, config.clone()).unwrap();
	producer.push(r#"{"n":0}"#.into(), us(0)).unwrap();
	producer.finish().unwrap();
	// A binding's garbage collector may release both handles before the broadcast closes.
	drop(producer);
	drop(track);

	let consumer = MoqJsonWindowConsumer::new(&broadcast.consume().unwrap(), "log".into(), None).unwrap();
	assert_eq!(
		next_window(&consumer).await,
		Some(MoqJsonWindowTimed {
			event: window_push(0, 0),
			timestamp: us(0),
		})
	);
	assert_eq!(next_window(&consumer).await, None);
}

/// A cut closes the open group, so the next push opens a new group whose header restates the
/// retained window, while a live reader sees only the new record.
#[tokio::test]
async fn json_window_cut_restates_the_window() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let config = MoqJsonWindowConfig {
		checkpoint_records: None,
	};
	let track = broadcast.publish_track("log".into(), Some(timed_info())).unwrap();
	let producer = MoqJsonWindowProducer::new(&track, config.clone()).unwrap();
	let raw = subscribe(&broadcast, "log").await;
	let consumer = MoqJsonWindowConsumer::new(&broadcast.consume().unwrap(), "log".into(), None).unwrap();

	for n in 0..3 {
		producer.push(format!(r#"{{"n":{n}}}"#), us(n * 1000)).unwrap();
	}
	producer.pop(1, us(3000)).unwrap();
	let events = [
		(window_push(0, 0), 0),
		(window_push(1, 1), 1000),
		(window_push(2, 2), 2000),
		(MoqJsonWindowEvent::Pop { start: 0, end: 1 }, 3000),
	];
	for (event, at) in events {
		assert_eq!(
			next_window(&consumer).await,
			Some(MoqJsonWindowTimed {
				event,
				timestamp: us(at),
			})
		);
	}

	producer.cut().unwrap();
	producer.cut().unwrap();
	producer.push(r#"{"n":3}"#.into(), us(4000)).unwrap();

	let group = kio::clock::timeout(TIMEOUT, async {
		loop {
			let group = raw.recv_group().await.unwrap().expect("expected a group");
			if group.start() > 0 {
				return group;
			}
		}
	})
	.await
	.expect("timed out waiting for the cut's group");
	assert_eq!(
		group.start(),
		4000,
		"a repeated cut opens no extra group: the next starts at the next push"
	);
	let header = group.read_frame().await.unwrap().expect("expected the header");
	assert_eq!(
		serde_json::from_slice::<serde_json::Value>(&header.payload).unwrap(),
		serde_json::json!({ "offset": 1, "records": [{ "n": 1 }, { "n": 2 }, { "n": 3 }] })
	);

	// The restated records are already delivered, so the live reader sees only the new one.
	assert_eq!(
		next_window(&consumer).await,
		Some(MoqJsonWindowTimed {
			event: window_push(3, 3),
			timestamp: us(4000),
		})
	);

	producer.finish().unwrap();
	assert!(matches!(producer.cut(), Err(MoqError::Closed)));
}

/// A joiner past the refresh ratio gets the window restated in a fresh group, holding only the
/// checkpoint's records, so it learns of the older ones as a skip.
#[tokio::test]
async fn json_window_refreshes_a_bounded_checkpoint_for_a_joiner() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast
		.publish_track(
			"log".into(),
			Some(MoqTrackInfo {
				priority: 127,
				max_age: Some(Duration::ZERO),
				refresh: MoqTrackRefresh {
					ratio: Some(1),
					interval: None,
				},
				timescale: Some(1_000_000),
				compression: None,
			}),
		)
		.unwrap();
	let config = MoqJsonWindowConfig {
		checkpoint_records: Some(2),
	};
	let producer = MoqJsonWindowProducer::new(&track, config.clone()).unwrap();
	for n in 0..5 {
		producer.push(format!(r#"{{"n":{n}}}"#), us(n * 1000)).unwrap();
	}

	// The join crosses the ratio, so the producer restates the window without another edit.
	let joiner = subscribe(&broadcast, "log").await;
	kio::clock::timeout(TIMEOUT, async {
		while joiner.recv_group().await.unwrap().expect("expected a group").start() == 0 {}
	})
	.await
	.expect("timed out waiting for the refresh");

	let consumer = MoqJsonWindowConsumer::new(&broadcast.consume().unwrap(), "log".into(), None).unwrap();
	let events = [
		MoqJsonWindowEvent::Skip { start: 0, end: 3 },
		window_push(3, 3),
		window_push(4, 4),
	];
	for event in events {
		assert_eq!(next_window(&consumer).await.map(|timed| timed.event), Some(event));
	}

	producer.finish().unwrap();
}

#[test]
fn json_window_refuses_zero_checkpoint_records() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast.publish_track("log".into(), None).unwrap();
	let config = MoqJsonWindowConfig {
		checkpoint_records: Some(0),
	};
	assert!(matches!(
		MoqJsonWindowProducer::new(&track, config),
		Err(MoqError::JsonTrack { .. })
	));
	assert!(track.demand().is_ok(), "a refused config leaves the track open");
}

/// Every edit is timed, so a track without a timescale is refused up front and handed back.
#[test]
fn json_window_refuses_an_untimed_track() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast.publish_track("log".into(), None).unwrap();
	let config = MoqJsonWindowConfig {
		checkpoint_records: None,
	};
	let refused = MoqJsonWindowProducer::new(&track, config);
	assert!(
		matches!(&refused, Err(MoqError::Protocol { details }) if details.kind == MoqProtocolKind::TimestampMismatch),
		"{:?}",
		refused.err()
	);
	assert!(track.demand().is_ok(), "a refused track stays open");
}

/// The window producer reports subscriber demand. Its finish hands the track to the broadcast,
/// so the demand ends when the broadcast does.
#[tokio::test]
async fn json_window_demand() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let config = MoqJsonWindowConfig {
		checkpoint_records: None,
	};
	let track = broadcast.publish_track("log".into(), Some(timed_info())).unwrap();
	let producer = MoqJsonWindowProducer::new(&track, config.clone()).unwrap();
	let demand = producer.demand().unwrap();
	assert_eq!(demand.name(), "log");
	assert!(!demand.wanted());

	let consumer = MoqJsonWindowConsumer::new(&broadcast.consume().unwrap(), "log".into(), None).unwrap();
	kio::clock::timeout(TIMEOUT, demand.until_wanted())
		.await
		.expect("timed out waiting for the json window to become used")
		.unwrap();
	drop(consumer);
	kio::clock::timeout(TIMEOUT, demand.until_unwanted())
		.await
		.expect("timed out waiting for the json window to become unused")
		.unwrap();

	producer.finish().unwrap();
	assert!(matches!(producer.demand(), Err(MoqError::Closed)));
	broadcast.close().unwrap();
	let ended = kio::clock::timeout(TIMEOUT, demand.until_wanted())
		.await
		.expect("timed out waiting for the finished window");
	assert!(matches!(ended, Err(MoqError::Closed)), "{ended:?}");
}

#[tokio::test]
async fn json_stream_roundtrip() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast.publish_track("events".into(), Some(timed_info())).unwrap();
	let producer = MoqJsonStreamProducer::new(&broadcast, &track).unwrap();
	let consumer = MoqJsonStreamConsumer::new(&broadcast.consume().unwrap(), "events".into(), None).unwrap();

	for n in 0..3 {
		producer.append(format!(r#"{{"n":{n}}}"#), us(n * 1000)).unwrap();
		let value = kio::clock::timeout(TIMEOUT, consumer.next())
			.await
			.expect("timed out waiting for json stream record")
			.unwrap()
			.expect("expected a record");
		assert_eq!(
			serde_json::from_str::<serde_json::Value>(&value.value).unwrap(),
			serde_json::json!({ "n": n })
		);
		assert_eq!(micros(value.timestamp), n * 1000);
	}
	producer.finish().unwrap();
}

/// A JSON producer serves a track a subscriber requested, which the broadcast never created by name.
#[tokio::test]
async fn json_on_requested_track() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let dynamic = broadcast.requests().unwrap();

	// The consumer subscribes as it is constructed, which asks for the track.
	let consumer = MoqJsonStreamConsumer::new(&broadcast.consume().unwrap(), "events".into(), None).unwrap();
	let request = kio::clock::timeout(TIMEOUT, dynamic.requested_track())
		.await
		.expect("timed out waiting for requested track")
		.unwrap()
		.expect("the requests ended");
	let producer = MoqJsonStreamProducer::new(&broadcast, &request.accept(Some(timed_info())).unwrap()).unwrap();

	producer.append(r#"{"n":1}"#.into(), us(1000)).unwrap();
	let value = kio::clock::timeout(TIMEOUT, consumer.next())
		.await
		.expect("timed out waiting for json stream record")
		.unwrap()
		.expect("expected a record");
	assert_eq!(value.value, r#"{"n":1}"#);
}

/// A window reader whose newest group loses its stream to a more urgent track's, on a session short
/// of stream credit, reads it again and carries on, without the publisher opening another.
#[tokio::test(start_paused = true)]
async fn json_window_reads_a_lost_group_again() {
	// The session's own control stream takes one.
	let (publisher, viewer) = memory_pair_with("moq-lite-07", Some(2)).await;
	let route = publisher
		.publish()
		.route("live".into(), MoqRouteOptions::default())
		.unwrap();
	let broadcast = route.broadcast();
	let log = broadcast.publish_track("log".into(), Some(timed_info())).unwrap();
	let raw = log.consume(None).unwrap();
	let window = MoqJsonWindowProducer::new(
		&log,
		MoqJsonWindowConfig {
			checkpoint_records: None,
		},
	)
	.unwrap();
	let urgent = broadcast.publish_track("urgent".into(), Some(timed_info())).unwrap();

	let remote = kio::clock::timeout(TIMEOUT, viewer.consume().request("live".into(), None))
		.await
		.expect("the path resolves")
		.unwrap();
	let consumer = MoqJsonWindowConsumer::new(&remote, "log".into(), None).unwrap();
	let range = MoqRange {
		priority: 9,
		..Default::default()
	};
	let asked = MoqSubscription {
		ranges: Some(vec![range]),
		..moq_subscription_defaults()
	};
	let _urgent = kio::clock::timeout(TIMEOUT, remote.subscribe_track("urgent".into(), Some(asked)))
		.await
		.expect("the subscription answers")
		.unwrap();

	for index in 0..6 {
		window.push(index.to_string(), us(index)).unwrap();
		let event = kio::clock::timeout(TIMEOUT, consumer.next())
			.await
			.expect("the lost group is read again")
			.unwrap()
			.expect("an open window");
		let value = index.to_string();
		assert_eq!(event.event, MoqJsonWindowEvent::Push { index, value });

		// Their streams take the window's, and give it back. The memory transport has no send
		// groups, so the window's is only ranked below the first once the second opens (#14770).
		for at in [2 * index, 2 * index + 1] {
			let group = urgent.append_group(frame(us(at), b"now")).unwrap();
			group.finish().unwrap();
			kio::clock::sleep(Duration::from_millis(1)).await;
		}
	}
	window.finish().unwrap();
	let group = raw.recv_group().await.unwrap().expect("the window's group");
	assert_eq!(group.start(), 0);
	assert!(
		raw.recv_group().await.unwrap().is_none(),
		"the publisher opened no other group"
	);
}

/// Each consumer asks for the subscription it is given as it is constructed, and refuses one it
/// cannot carry.
#[tokio::test]
async fn json_consumers_ask_for_their_subscription() {
	type Open = fn(&MoqBroadcastConsumer, String, MoqSubscription) -> Result<Arc<dyn std::any::Any>, MoqError>;
	let open: [(&str, Open); 3] = [
		("snapshot", |broadcast, name, asked| {
			Ok(MoqJsonSnapshotConsumer::new(broadcast, name, Some(asked))?)
		}),
		("stream", |broadcast, name, asked| {
			Ok(MoqJsonStreamConsumer::new(broadcast, name, Some(asked))?)
		}),
		("window", |broadcast, name, asked| {
			Ok(MoqJsonWindowConsumer::new(broadcast, name, Some(asked))?)
		}),
	];
	let broadcast = moq_net::broadcast::Info::default().produce();
	let consumer = MoqBroadcastConsumer::new(broadcast.consume());
	for (name, open) in open {
		let track = broadcast
			.create_track(name, Some(moq_net::track::Info::default()))
			.unwrap();
		let open = |asked| open(&consumer, name.into(), asked);
		let defaults = moq_subscription_defaults();
		let range = MoqRange {
			priority: 7,
			..Default::default()
		};
		let scaled = MoqRange {
			start: Some(us(1)),
			..range
		};
		let delay = MoqDelay {
			min: Some(Duration::ZERO),
			max: None,
		};

		let _reader = open(MoqSubscription {
			ranges: Some(vec![range]),
			..defaults
		})
		.unwrap();
		let asked = track.subscription().expect("subscribed at construction");
		assert_eq!(asked.ranges[0].priority, 7, "{name}");
		assert!(
			open(MoqSubscription {
				ranges: Some(vec![scaled]),
				..defaults
			})
			.is_err(),
			"{name}: a scaled start"
		);
		assert!(
			matches!(open(MoqSubscription { delay, ..defaults }), Err(MoqError::Unsupported)),
			"{name}: a stated min"
		);
	}
}

/// JSON tracks are advertised in the catalog (no `set_catalog_section` needed) and retired on finish.
#[tokio::test]
async fn json_tracks_are_advertised_in_the_catalog() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let snapshot = MoqJsonSnapshotProducer::new(
		&broadcast,
		&broadcast.publish_track("status".into(), Some(timed_info())).unwrap(),
		MoqJsonSnapshotConfig { deltas: true },
	)
	.unwrap();
	let stream = MoqJsonStreamProducer::new(
		&broadcast,
		&broadcast.publish_track("events".into(), Some(timed_info())).unwrap(),
	)
	.unwrap();

	let catalog = published_catalog(&broadcast);
	let entry = catalog.json.tracks.get("status").expect("snapshot track advertised");
	assert_eq!(entry.mode, hang::catalog::Mode::Snapshot);
	let entry = catalog.json.tracks.get("events").expect("stream track advertised");
	assert_eq!(entry.mode, hang::catalog::Mode::Stream);

	snapshot.finish().unwrap();
	let catalog = published_catalog(&broadcast);
	assert!(
		!catalog.json.tracks.contains_key("status"),
		"finished track still advertised"
	);
	assert!(catalog.json.tracks.contains_key("events"));
	stream.finish().unwrap();
	assert!(published_catalog(&broadcast).json.tracks.is_empty());
}

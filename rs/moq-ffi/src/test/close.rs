//! Closing, dropping, and finishing handles, and how the tracks they hold end.

use super::*;

#[tokio::test]
async fn call_cancels_inner_on_drop() {
	struct DropSignal(Option<tokio::sync::oneshot::Sender<()>>);

	impl Drop for DropSignal {
		fn drop(&mut self) {
			let _ = self.0.take().unwrap().send(());
		}
	}

	let (started_tx, started_rx) = tokio::sync::oneshot::channel();
	let (dropped_tx, dropped_rx) = tokio::sync::oneshot::channel();
	let outer = tokio::spawn(crate::ffi::run(async move {
		let _drop = DropSignal(Some(dropped_tx));
		started_tx.send(()).unwrap();
		std::future::pending::<Result<(), MoqError>>().await
	}));

	kio::clock::timeout(TIMEOUT, started_rx)
		.await
		.expect("timed out waiting for call to start")
		.unwrap();
	outer.abort();
	assert!(outer.await.unwrap_err().is_cancelled());
	kio::clock::timeout(TIMEOUT, dropped_rx)
		.await
		.expect("timed out waiting for call to be dropped")
		.unwrap();
}

#[test]
fn close_twice_is_a_noop() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let init = opus_head();
	let _media = MoqMediaTrackProducer::audio(
		&broadcast,
		MoqMediaTarget::Named { name: None },
		audio_init(MoqAudioFormat::opus(), init.clone()),
	)
	.unwrap();
	broadcast.close().unwrap();
	broadcast.close().unwrap();

	let Err(err) = MoqMediaTrackProducer::audio(
		&broadcast,
		MoqMediaTarget::Named { name: None },
		audio_init(MoqAudioFormat::opus(), init),
	) else {
		panic!("publishing after close succeeded");
	};
	assert!(
		matches!(err, crate::error::MoqError::Closed),
		"expected Closed error, got {err}"
	);
}

/// Closing a typed producer ends its unwanted track there, while the handle still lives, and
/// leaves the handle refusing calls.
#[tokio::test]
async fn closing_a_typed_producer_ends_its_track() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = |name: &str| broadcast.publish_track(name.into(), Some(timed_info())).unwrap();
	let named = |name: &str| MoqMediaTarget::Named {
		name: Some(name.into()),
	};
	async fn ended(demand: Arc<crate::demand::MoqTrackDemand>) {
		kio::clock::timeout(TIMEOUT, async { while demand.wanted_changed().await.is_ok() {} })
			.await
			.expect("the track outlived its producer's close");
	}

	let config = MoqJsonSnapshotConfig { deltas: true };
	let snapshot = MoqJsonSnapshotProducer::new(&broadcast, &track("snapshot"), config).unwrap();
	let demand = snapshot.demand().unwrap();
	snapshot.close();
	snapshot.close();
	ended(demand).await;
	assert!(matches!(snapshot.update("1".into(), us(0)), Err(MoqError::Closed)));
	assert!(matches!(snapshot.finish(), Err(MoqError::Closed)));

	let stream = MoqJsonStreamProducer::new(&broadcast, &track("stream")).unwrap();
	let demand = stream.demand().unwrap();
	stream.close();
	stream.close();
	ended(demand).await;
	assert!(matches!(stream.append("1".into(), us(0)), Err(MoqError::Closed)));

	let config = MoqJsonWindowConfig {
		checkpoint_records: None,
	};
	let window = MoqJsonWindowProducer::new(&track("window"), config).unwrap();
	let demand = window.demand().unwrap();
	window.close();
	window.close();
	ended(demand).await;
	assert!(matches!(window.push("1".into(), us(0)), Err(MoqError::Closed)));

	let init = audio_init(MoqAudioFormat::opus(), opus_head());
	let media = MoqMediaTrackProducer::audio(&broadcast, named("media"), init).unwrap();
	let demand = media.demand().unwrap();
	media.close();
	media.close();
	ended(demand).await;
	assert!(matches!(media.write_frame(frame(us(0), b"a")), Err(MoqError::Closed)));

	let init = video_init(MoqVideoFormat::h264(), Vec::new());
	let bytes = MoqMediaTrackStreamProducer::video(&broadcast, named("bytes"), init).unwrap();
	let demand = bytes.demand().unwrap();
	bytes.close();
	bytes.close();
	ended(demand).await;
	assert!(matches!(bytes.write(vec![0]), Err(MoqError::Closed)));
}

/// A closed datagram producer reports `Closed` to a wait it interrupts and to every later call.
#[tokio::test]
async fn a_closed_datagram_producer_reports_closed() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let producer = broadcast.create_datagrams("events".into(), None).unwrap();
	let pending = spawn_parked({
		let producer = producer.clone();
		async move { producer.priority_changed(None).await }
	})
	.await;
	producer.close();
	assert!(matches!(pending.await.unwrap(), Err(MoqError::Closed)));
	assert!(matches!(producer.priority_changed(None).await, Err(MoqError::Closed)));
	assert!(matches!(producer.finish(), Err(MoqError::Closed)));
}

/// Wait for the announcement of `path` to end, failing the test if it doesn't.
async fn await_unannounced(announced: &MoqAnnounceConsumer) {
	match next_event(announced).await {
		MoqAnnounceEvent::Absent { .. } => {}
		other => panic!("expected the announcement to end, got {other:?}"),
	}
}

/// A finished broadcast stays announced and serves its finished tracks to a late subscriber,
/// even once their handles are released, until it closes.
#[tokio::test]
async fn finish_serves_finished_tracks_until_close() {
	let origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let consumer = origin.consume();
	let announced = consumer.announced(MoqAnnounceConfig::default()).unwrap();
	let broadcast = create_announced(&origin, "finish");
	next_announced(&announced).await;

	let audio = broadcast.publish_track("audio".into(), Some(timed_info())).unwrap();
	audio
		.write_frame(MoqFrame {
			payload: b"tail".to_vec(),
			timestamp: us(0),
		})
		.unwrap();
	audio.finish().unwrap();
	// A binding's garbage collector may release a finished handle before the broadcast closes.
	drop(audio);
	let catalog = crate::media::MoqMediaCatalogProducer::new(broadcast.clone()).unwrap();
	catalog.finish().unwrap();

	let late = await_announced(&consumer, "finish").await;
	let track = late.subscribe_track_ordered("audio".into(), None).await.unwrap();
	let frame = kio::clock::timeout(TIMEOUT, track.read_frame())
		.await
		.expect("timed out reading the finished track")
		.unwrap()
		.expect("expected the finished track's frame");
	assert_eq!(frame.payload, b"tail");

	broadcast.close().unwrap();
	await_unannounced(&announced).await;
	assert!(matches!(catalog.finish(), Err(MoqError::Closed)));
}

/// One raw and one media handle on `broadcast`, each with a subscriber reading it.
async fn children(
	broadcast: &MoqBroadcastProducer,
) -> (
	Arc<MoqTrackProducer>,
	Arc<MoqMediaTrackProducer>,
	[Arc<MoqOrderedTrackConsumer>; 2],
) {
	let consumer = broadcast.consume().unwrap();
	let raw = broadcast.publish_track("raw".into(), Some(timed_info())).unwrap();
	let media = MoqMediaTrackProducer::audio(
		broadcast,
		MoqMediaTarget::Named {
			name: Some("media".into()),
		},
		audio_init(MoqAudioFormat::opus(), opus_head()),
	)
	.unwrap();
	let readers = [
		consumer.subscribe_track_ordered("raw".into(), None).await.unwrap(),
		consumer.subscribe_track_ordered("media".into(), None).await.unwrap(),
	];
	(raw, media, readers)
}

/// Each reader ends with `Unroutable`, the cause of a publisher leaving.
async fn assert_left<const N: usize>(readers: [Arc<MoqOrderedTrackConsumer>; N]) {
	for reader in readers {
		let read = kio::clock::timeout(TIMEOUT, reader.read_frame()).await;
		let Err(err) = read.expect("the track carried on") else {
			panic!("the track ended without a cause");
		};
		assert_protocol(
			&err,
			crate::error::MoqErrorScope::Stream,
			crate::error::MoqProtocolKind::Unroutable,
		);
	}
}

/// Releasing an unfinished producer while the broadcast stays open gives each reader `Dropped`.
async fn assert_released<const N: usize>(readers: [Arc<MoqOrderedTrackConsumer>; N]) {
	for reader in readers {
		let read = kio::clock::timeout(TIMEOUT, reader.read_frame()).await;
		let Err(err) = read.expect("the track carried on") else {
			panic!("the track ended cleanly");
		};
		assert!(matches!(err, MoqError::Dropped), "{err:?}");
	}
}

/// Closing a broadcast ends every track handle still open on it the way a publisher leaving
/// does, and the handles refuse later calls.
#[tokio::test(start_paused = true)]
async fn closing_a_broadcast_ends_its_open_tracks() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let (raw, media, readers) = children(&broadcast).await;
	broadcast.close().unwrap();
	assert_left(readers).await;

	let frame = MoqFrame {
		payload: b"late".to_vec(),
		timestamp: us(0),
	};
	assert!(matches!(raw.write_frame(frame.clone()), Err(MoqError::Closed)));
	assert!(matches!(raw.finish(), Err(MoqError::Closed)));
	assert!(matches!(media.write_frame(frame), Err(MoqError::Closed)));
	assert!(matches!(media.finish(None), Err(MoqError::Closed)));
}

/// Broadcast close ends pending and future fill calls cleanly. Explicit cancellation stays terminal.
#[tokio::test(start_paused = true)]
async fn closing_a_broadcast_ends_its_fill_handlers() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast.publish_track("filled".into(), Some(timed_info())).unwrap();
	let requests = track.requests().unwrap();
	let mut demand = track.track_demand().unwrap();
	let cancelled = track.requests().unwrap();
	cancelled.cancel();
	let mut pending = std::pin::pin!(requests.requested_fill());
	assert!(
		std::future::poll_fn(|cx| std::task::Poll::Ready(pending.as_mut().poll(cx)))
			.await
			.is_pending()
	);
	broadcast.close().unwrap();
	assert!(pending.await.unwrap().is_none());
	assert!(requests.requested_fill().await.unwrap().is_none());
	assert!(matches!(cancelled.requested_fill().await, Err(MoqError::Cancelled)));
	assert!(matches!(track.requests(), Err(MoqError::Closed)));
	let closed = kio::clock::timeout(TIMEOUT, async { while demand.wanted_changed().await.is_ok() {} });
	closed.await.expect("the track stayed open");
}

/// A fill handler held when its track closes unfinished goes on serving the track's history, the
/// groups below where it dropped: a reader past that edge ends `Dropped`, a fetch below it still
/// reaches the handler, and the broadcast closing ends the fill loop with `None`.
#[tokio::test(start_paused = true)]
async fn a_held_fill_handler_serves_its_closed_track_until_the_broadcast_closes() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast
		.publish_track("filled".into(), Some(unlimited_info()))
		.unwrap();
	let requests = track.requests().unwrap();
	let reader = subscribe(&broadcast, "filled").await;
	// Created through the handler, so the groups below it stay owed rather than skipped.
	requests
		.create_group(MoqFrame {
			payload: b"live".to_vec(),
			timestamp: us(10),
		})
		.unwrap()
		.finish()
		.unwrap();
	track.close();
	let err = ended(&reader, "filled").await;
	assert!(matches!(err, MoqError::Dropped), "{err:?}");

	let consumer = broadcast.consume().unwrap();
	let fetch = tokio::spawn(async move { consumer.fetch_group("filled".into(), 5, None).await });
	let fill = kio::clock::timeout(TIMEOUT, requests.requested_fill())
		.await
		.expect("the fill loop ended with its track")
		.unwrap()
		.expect("the requests ended");
	assert_eq!(fill.start(), MoqPosition { group: 5, frame: 0 });
	let group = fill.accept(5).unwrap();
	group
		.write_frame(MoqFrame {
			payload: b"history".to_vec(),
			timestamp: us(5),
		})
		.unwrap();
	group.finish().unwrap();
	let fetched = kio::clock::timeout(TIMEOUT, fetch)
		.await
		.expect("timed out waiting for the fetch")
		.unwrap()
		.unwrap();
	let frame = fetched.read_frame().await.unwrap().expect("expected the fetched frame");
	assert_eq!(frame.payload, b"history".to_vec());

	let waiting = {
		let requests = requests.clone();
		tokio::spawn(async move { requests.requested_fill().await })
	};
	broadcast.close().unwrap();
	let loop_end = kio::clock::timeout(TIMEOUT, waiting)
		.await
		.expect("the fill loop outlived its broadcast")
		.unwrap();
	assert!(matches!(loop_end, Ok(None)), "the fill loop ends with its broadcast");
}

/// A track handle released without a finish, as a garbage collector does, ends its track as
/// dropped: its broadcast stays, so no route was lost.
#[tokio::test(start_paused = true)]
async fn dropping_an_unfinished_track_handle_ends_it() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let (raw, media, readers) = children(&broadcast).await;
	drop((raw, media));
	assert_released(readers).await;
	broadcast.close().unwrap();
}

/// A track finished before its broadcast closes ends cleanly, even once its handle is released.
#[tokio::test(start_paused = true)]
async fn finishing_before_close_ends_tracks_cleanly() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let (raw, media, readers) = children(&broadcast).await;
	raw.finish().unwrap();
	media.finish(None).unwrap();
	drop(raw);
	broadcast.close().unwrap();
	for reader in readers {
		let read = kio::clock::timeout(TIMEOUT, reader.read_frame()).await;
		assert!(read.expect("the track carried on").unwrap().is_none());
	}
}

/// One writer of each data kind on `broadcast`, each with a subscriber reading its track.
async fn data_children(
	broadcast: &MoqBroadcastProducer,
) -> (
	(
		Arc<MoqJsonSnapshotProducer>,
		Arc<MoqJsonStreamProducer>,
		Arc<MoqJsonWindowProducer>,
	),
	[Arc<MoqOrderedTrackConsumer>; 3],
) {
	let consumer = broadcast.consume().unwrap();
	let track = |name: &str| broadcast.publish_track(name.into(), Some(timed_info())).unwrap();
	let writers = (
		MoqJsonSnapshotProducer::new(
			broadcast,
			&track("json-snapshot"),
			MoqJsonSnapshotConfig { deltas: true },
		)
		.unwrap(),
		MoqJsonStreamProducer::new(broadcast, &track("json-stream")).unwrap(),
		MoqJsonWindowProducer::new(
			&track("json-window"),
			MoqJsonWindowConfig {
				checkpoint_records: None,
			},
		)
		.unwrap(),
	);
	let readers = [
		consumer
			.subscribe_track_ordered("json-snapshot".into(), None)
			.await
			.unwrap(),
		consumer
			.subscribe_track_ordered("json-stream".into(), None)
			.await
			.unwrap(),
		consumer
			.subscribe_track_ordered("json-window".into(), None)
			.await
			.unwrap(),
	];
	(writers, readers)
}

/// Closing a broadcast ends its data tracks the way it ends media ones, and their writers
/// refuse later calls.
#[tokio::test(start_paused = true)]
async fn closing_a_broadcast_ends_its_open_data_tracks() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let ((json_snapshot, json_stream, json_window), readers) = data_children(&broadcast).await;
	broadcast.close().unwrap();
	assert_left(readers).await;

	assert!(matches!(json_snapshot.update("1".into(), us(0)), Err(MoqError::Closed)));
	assert!(matches!(json_stream.append("1".into(), us(0)), Err(MoqError::Closed)));
	assert!(matches!(json_window.push("1".into(), us(0)), Err(MoqError::Closed)));
}

/// A data writer released without a finish ends its track as dropped.
#[tokio::test(start_paused = true)]
async fn dropping_an_unfinished_data_writer_ends_it() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let (writers, readers) = data_children(&broadcast).await;
	drop(writers);
	assert_released(readers).await;
	broadcast.close().unwrap();
}

/// A track handle goes to one writer: while one is built from it, another is refused, and a
/// construction that fails hands the handle back.
#[tokio::test(start_paused = true)]
async fn a_track_is_adopted_by_one_writer() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast.publish_track("json".into(), Some(timed_info())).unwrap();
	let config = || MoqJsonSnapshotConfig { deltas: false };
	let failed = track.adopt::<MoqJsonSnapshotProducer>(|_| {
		assert!(matches!(
			MoqJsonSnapshotProducer::new(&broadcast, &track, config()),
			Err(MoqError::Closed)
		));
		Err(MoqError::JsonTrack {
			reason: "refused".into(),
		})
	});
	assert!(matches!(failed, Err(MoqError::JsonTrack { .. })));
	let writer = MoqJsonSnapshotProducer::new(&broadcast, &track, config()).unwrap();
	assert!(matches!(
		MoqJsonSnapshotProducer::new(&broadcast, &track, config()),
		Err(MoqError::Closed)
	));
	drop(writer);
	broadcast.close().unwrap();
}

/// A media finish that fails gives the track up, rather than ending it as if complete.
#[tokio::test(start_paused = true)]
async fn a_failed_finish_gives_the_track_up() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let consumer = broadcast.consume().unwrap();
	let stream = MoqMediaTrackStreamProducer::video(
		&broadcast,
		MoqMediaTarget::Named {
			name: Some("video".into()),
		},
		video_init(MoqVideoFormat::h264(), h264_init()),
	)
	.unwrap();
	let reader = consumer.subscribe_track_ordered("video".into(), None).await.unwrap();

	// A delta slice with no keyframe before it, held by the splitter until the finish flushes it.
	stream.write(vec![0, 0, 0, 1, 0x61, 0xe0, 0x12, 0x34]).unwrap();
	assert!(matches!(stream.finish(), Err(MoqError::Codec { .. })));

	assert_released([reader]).await;
	broadcast.close().unwrap();
}

/// A request accepted after its broadcast closed is refused rather than accepted and released, so
/// its subscriber sees the publisher leave.
#[tokio::test(start_paused = true)]
async fn accepting_a_request_after_close_is_refused() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let dynamic = broadcast.requests().unwrap();
	let consumer = broadcast.consume().unwrap();
	let subscribe = tokio::spawn(async move { consumer.subscribe_track_ordered("late".into(), None).await });
	let request = dynamic.requested_track().await.unwrap().expect("the requests ended");
	broadcast.close().unwrap();
	assert!(matches!(request.accept(None), Err(MoqError::Closed)));
	let Err(err) = subscribe.await.unwrap() else {
		panic!("a refused request was served");
	};
	assert_protocol(
		&err,
		crate::error::MoqErrorScope::Stream,
		crate::error::MoqProtocolKind::Unroutable,
	);
}

/// A broadcast's request handlers end with `None` once it closes.
#[tokio::test]
async fn request_handlers_end_with_none() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let tracks = broadcast.requests().unwrap();
	let datagrams = tracks.datagrams().unwrap();

	broadcast.close().unwrap();
	assert!(tracks.requested_track().await.unwrap().is_none());
	assert!(datagrams.requested().await.unwrap().is_none());
}

/// A broadcast consumer's `closed` resolves once its producer closes.
#[tokio::test]
async fn broadcast_consumer_closed_resolves_on_close() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let consumer = broadcast.consume().unwrap();

	let closed = {
		let consumer = consumer.clone();
		spawn_parked(async move { consumer.closed().await }).await
	};
	assert!(!closed.is_finished(), "closed resolved while the broadcast is live");

	broadcast.close().unwrap();
	kio::clock::timeout(TIMEOUT, closed)
		.await
		.expect("timed out waiting for closed")
		.expect("closed panicked")
		.unwrap();
}

/// A panic under a broadcast's lock fails its later calls rather than panicking again, and a
/// close still ends the broadcast and its tracks for readers.
#[tokio::test]
async fn a_poisoned_broadcast_reports_the_panic_and_still_closes() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast.publish_track("data".into(), None).unwrap();
	let consumer = broadcast.consume_inner().unwrap();

	std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
		broadcast.with_state(|_| -> Result<(), MoqError> { panic!("injected panic under the lock") })
	}))
	.unwrap_err();

	let refused = broadcast.publish_track("late".into(), None).map(|_| ());
	assert!(matches!(refused, Err(MoqError::Task { .. })), "{refused:?}");

	let closed = broadcast.close();
	assert!(matches!(closed, Err(MoqError::Task { .. })), "{closed:?}");
	kio::clock::timeout(TIMEOUT, consumer.closed())
		.await
		.expect("the broadcast outlived its close");
	assert!(matches!(track.finish(), Err(MoqError::Closed)));
	broadcast.close().expect("closing again is a no-op");
}

/// A data track from another broadcast is refused, even under a name the catalog already
/// carries, leaving the first entry. The refused track's handle stays open for the caller.
#[tokio::test]
async fn data_tracks_from_another_broadcast_are_refused() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let first = MoqJsonSnapshotProducer::new(
		&broadcast,
		&broadcast.publish_track("state".into(), Some(timed_info())).unwrap(),
		MoqJsonSnapshotConfig { deltas: false },
	)
	.unwrap();
	let other = MoqBroadcastProducer::new().unwrap();
	let track = other.publish_track("state".into(), Some(timed_info())).unwrap();
	for result in [
		MoqJsonStreamProducer::new(&broadcast, &track).map(drop),
		MoqJsonSnapshotProducer::new(&broadcast, &track, MoqJsonSnapshotConfig { deltas: false }).map(drop),
	] {
		assert!(
			matches!(&result, Err(MoqError::Codec { reason }) if reason.contains("another broadcast")),
			"{:?}",
			result.err()
		);
	}
	// A finished track takes no new records, so it is refused on its own broadcast too.
	let finished = broadcast.publish_track("done".into(), Some(timed_info())).unwrap();
	finished.finish().unwrap();
	assert!(matches!(
		MoqJsonStreamProducer::new(&broadcast, &finished),
		Err(MoqError::Codec { reason }) if reason.contains("finished")
	));
	assert_eq!(track.demand().unwrap().name(), "state");
	assert_eq!(
		published_catalog(&broadcast)
			.json
			.tracks
			.get("state")
			.map(|e| e.mode.clone()),
		Some(hang::catalog::Mode::Snapshot)
	);
	first.finish().unwrap();
}

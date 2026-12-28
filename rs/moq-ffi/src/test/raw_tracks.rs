//! Raw tracks: timestamps, groups, skips, and the reads that take them.

use super::*;

/// A millisecond track published straight through moq-net, so a test can open a group whose
/// first frame is still arriving, as one does over the wire, and a raw reader of it.
fn streaming_track() -> (
	moq_net::broadcast::Producer,
	moq_net::track::Producer,
	Arc<MoqTrackConsumer>,
) {
	streaming_track_with(None)
}

/// Run `read_frame` until it has taken the group `demand` watches, proving it did not treat
/// the current group as EOF, then abort that call. The group stays in the reader.
async fn cancel_parked_read_frame(consumer: &Arc<MoqTrackConsumer>, demand: moq_net::group::Demand) {
	let mut read = {
		let consumer = consumer.clone();
		spawn_parked(async move { consumer.read_frame().await }).await
	};
	tokio::select! {
		result = &mut read => match result {
			Ok(Ok(Some(_))) => panic!("read_frame returned a frame before one was written"),
			Ok(Ok(None)) => panic!("read_frame returned EOF before a frame was written"),
			Ok(Err(err)) => panic!("read_frame errored before a frame was written: {err:?}"),
			Err(err) => panic!("read task failed: {err:?}"),
		},
		_ = wait_group_acquired(demand) => {}
	}
	read.abort();
	match read.await {
		Err(err) => assert!(err.is_cancelled()),
		Ok(Ok(Some(_))) => panic!("aborted read returned a frame"),
		Ok(Ok(None)) => panic!("aborted read returned EOF"),
		Ok(Err(err)) => panic!("aborted read errored: {err:?}"),
	}
}

#[tokio::test]
async fn raw_track_info_reports_publisher_properties() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let info = MoqTrackInfo {
		priority: 7,
		max_age: Some(Duration::from_millis(2_500)),
		refresh: MoqTrackRefresh {
			ratio: Some(2),
			interval: Some(Duration::from_millis(500)),
		},
		timescale: Some(90_000),
		compression: Some(MoqCompression::deflate()),
	};
	let track = broadcast.publish_track("status".into(), Some(info)).unwrap();
	let consumer = track.consume(None).unwrap();

	let got = consumer.info();
	assert_eq!(got.priority, 7);
	assert_eq!(got.max_age, Some(Duration::from_millis(2_500)));
	assert_eq!(
		got.refresh,
		MoqTrackRefresh {
			ratio: Some(2),
			interval: Some(Duration::from_millis(500)),
		}
	);
	assert_eq!(got.timescale, Some(90_000));
	assert_eq!(got.compression.unwrap().name(), "deflate");
}

#[tokio::test]
async fn raw_track_update_does_not_wait_for_pending_read() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast.publish_track("status".into(), Some(timed_info())).unwrap();
	let consumer = track.consume(None).unwrap();

	let read = {
		let consumer = consumer.clone();
		tokio::spawn(async move { consumer.read_frame().await })
	};

	consumer
		.update(MoqSubscription {
			delay: MoqDelay {
				min: Some(Duration::ZERO),
				max: Some(Duration::from_millis(25)),
			},
			ranges: Some(vec![MoqRange {
				start: Some(MoqTimestamp::unscaled(0)),
				end: None,
				..Default::default()
			}]),
		})
		.unwrap();

	let payload = b"updated subscription".to_vec();
	track
		.write_frame(MoqFrame {
			payload: payload.clone(),
			timestamp: us(20_000),
		})
		.unwrap();

	let frame = kio::clock::timeout(TIMEOUT, read)
		.await
		.expect("timed out waiting for raw frame")
		.expect("read task panicked")
		.unwrap()
		.expect("expected a frame");
	assert_eq!(frame.payload, payload);
	assert_eq!(micros(frame.timestamp), 20_000);
}

/// A stated `delay.min` joins no further back, and holds that join where it started: a reader that
/// has yet to read loses nothing written since.
#[tokio::test]
async fn a_stated_min_keeps_everything_since_the_join() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast
		.publish_track("status".into(), Some(unlimited_info()))
		.unwrap();
	let subscription = MoqSubscription {
		delay: MoqDelay {
			min: Some(Duration::ZERO),
			max: None,
		},
		ranges: None,
	};
	let consumer = broadcast.consume().unwrap();
	let remote = async || {
		let track = consumer.subscribe_track("status".into(), Some(subscription.clone()));
		track.await.unwrap()
	};
	let write = |at: std::ops::Range<u64>| {
		for at in at {
			let group = track.append_group(frame(us(at * 20_000), at.to_string().as_bytes()));
			group.unwrap().finish().unwrap();
		}
	};

	let first = [track.consume(Some(subscription.clone())).unwrap(), remote().await];
	write(1..4);
	let second = [track.consume(Some(subscription.clone())).unwrap(), remote().await];
	write(4..7);
	track.finish().unwrap();

	for (consumers, expected) in [(first, 1..7), (second, 3..7)] {
		for consumer in consumers {
			for at in expected.clone() {
				let group = kio::clock::timeout(TIMEOUT, consumer.next_group()).await.unwrap();
				assert_eq!(group.unwrap().unwrap().start(), at * 20_000);
			}
			assert!(consumer.next_group().await.unwrap().is_none());
		}
	}
}

#[tokio::test]
async fn raw_untimed_frames_roundtrip() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast.publish_track("untimed".into(), None).unwrap();
	let consumer = track.consume(None).unwrap();
	assert_eq!(consumer.info().timescale, None);
	// A scale-less frame's timestamp is its group key: a track write opens the group there.
	track
		.write_frame(MoqFrame {
			payload: b"frame".to_vec(),
			timestamp: MoqTimestamp::unscaled(5),
		})
		.unwrap();
	let read = consumer.read_frame().await.unwrap().unwrap();
	assert_eq!(read.payload, b"frame");
	assert_eq!(read.timestamp, MoqTimestamp::unscaled(5));
	let mismatched = track.append_group(frame(MoqTimestamp::unscaled(5), b"group"));
	assert!(matches!(mismatched, Err(MoqError::Invalid { .. })));
	let group = track.append_group(frame(MoqTimestamp::unscaled(6), b"group")).unwrap();
	assert_eq!(group.start(), 6);
	let reader = group.consume().unwrap();
	group.finish().unwrap();
	let frame = reader.read_frame().await.unwrap().unwrap();
	assert_eq!(frame.payload, b"group");
	assert_eq!(frame.timestamp, MoqTimestamp::unscaled(6));
	track.finish().unwrap();
}

/// `append_group` starts the group at its timestamp, in the track's timescale, and only moving
/// forward.
#[test]
fn append_group_starts_at_its_timestamp() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast.publish_track("timed".into(), Some(timed_info())).unwrap();
	let millis = MoqTimestamp {
		value: 2,
		scale: Some(1_000),
	};
	assert_eq!(track.append_group(frame(millis, b"")).unwrap().start(), 2_000);
	let repeated = track.append_group(frame(us(2_000), b"")).err().unwrap();
	assert_eq!(
		repeated.to_string(),
		"a group can't start at 2ms, with the newest group at 2ms: stamp it at or after 2001µs"
	);
	assert!(matches!(repeated, MoqError::Invalid { .. }), "{repeated:?}");
	assert!(track.append_group(frame(MoqTimestamp::unscaled(3_000), b"")).is_err());
	assert_eq!(track.append_group(frame(us(2_001), b"")).unwrap().start(), 2_001);
}

/// An explicitly timed raw track refuses unscaled timestamps.
#[test]
fn raw_timed_writes_need_a_scale() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast.publish_track("status".into(), Some(timed_info())).unwrap();
	let untimed = || MoqFrame {
		payload: b"ready".to_vec(),
		timestamp: MoqTimestamp::unscaled(0),
	};
	let refused = |err: MoqError| matches!(err, MoqError::Invalid { .. });
	assert!(refused(track.write_frame(untimed()).unwrap_err()));
	assert!(refused(track.append_group(untimed()).err().unwrap()));
	let group = track.append_group(frame(us(0), b"")).unwrap();
	assert!(refused(group.write_frame(untimed()).unwrap_err()));
}

#[tokio::test]
async fn raw_frame_timestamps() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast.publish_track("status".into(), Some(timed_info())).unwrap();
	let consumer = track.consume(None).unwrap();

	let payload = b"ready".to_vec();
	track
		.write_frame(MoqFrame {
			payload: payload.clone(),
			timestamp: us(12_345),
		})
		.unwrap();

	let read = kio::clock::timeout(TIMEOUT, consumer.read_frame())
		.await
		.expect("timed out waiting for raw track frame")
		.unwrap()
		.expect("expected a frame");
	assert_eq!(read.payload, payload);
	assert_eq!(micros(read.timestamp), 12_345);

	let payload = b"group frame".to_vec();
	let group = track.append_group(frame(us(23_456), &payload)).unwrap();
	let group_consumer = group.consume().unwrap();
	group.finish().unwrap();

	let frame = kio::clock::timeout(TIMEOUT, group_consumer.read_frame())
		.await
		.expect("timed out waiting for raw group frame")
		.unwrap()
		.expect("expected a frame");
	assert_eq!(frame.payload, payload);
	assert_eq!(micros(frame.timestamp), 23_456);

	track.finish().unwrap();
}

#[tokio::test]
async fn timestamps_are_exact() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let info = MoqTrackInfo {
		timescale: Some(90_000),
		..timed_info()
	};
	let track = broadcast.publish_track("video".into(), Some(info)).unwrap();
	let consumer = track.consume(None).unwrap();

	// A present zero stays present, and one 90 kHz tick reads back as itself rather than
	// the 11 µs it floors to.
	for value in [0, 1] {
		let timestamp = MoqTimestamp {
			value,
			scale: Some(90_000),
		};
		track
			.write_frame(MoqFrame {
				payload: b"frame".to_vec(),
				timestamp,
			})
			.unwrap();
		let frame = kio::clock::timeout(TIMEOUT, consumer.read_frame())
			.await
			.unwrap()
			.unwrap()
			.unwrap();
		assert_eq!(frame.timestamp, timestamp);
	}

	for invalid in [
		MoqTimestamp {
			value: 0,
			scale: Some(0),
		},
		MoqTimestamp {
			value: 0,
			scale: Some(1 << 62),
		},
		MoqTimestamp {
			value: 1 << 61,
			scale: Some(90_000),
		},
	] {
		let frame = MoqFrame {
			payload: b"frame".to_vec(),
			timestamp: invalid,
		};
		assert!(
			matches!(track.write_frame(frame), Err(MoqError::TimeOverflow)),
			"{invalid:?}"
		);
	}
}

#[test]
fn raw_track_supports_sparse_groups_and_known_end() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast.publish_track("sparse".into(), None).unwrap();
	let at = |key| frame(MoqTimestamp::unscaled(key), b"");

	let group = track.append_group(at(2)).unwrap();
	assert_eq!(group.start(), 2);
	group.finish().unwrap();

	track.finish_at(5).unwrap();
	let group = track.append_group(at(4)).unwrap();
	group.finish().unwrap();
	assert!(track.append_group(at(5)).is_err());
	track.finish().unwrap();
}

#[test]
fn raw_track_skips_are_final() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast.publish_track("skipped".into(), None).unwrap();
	let at = |key| frame(MoqTimestamp::unscaled(key), b"");

	let requests = track.requests().unwrap();
	requests.create_group(at(0)).unwrap().finish().unwrap();
	requests.skip_groups(0, 3).unwrap();
	// The written group keeps what it is; the rest of the range is final.
	assert!(requests.create_group(at(2)).is_err());
	requests.create_group(at(3)).unwrap().finish().unwrap();
	requests.skip_groups(4, 5).unwrap();
	assert!(track.append_group(at(4)).is_err());
	// A group skipped mid-write is final too.
	let group = track.append_group(at(5)).unwrap();
	group.skip().unwrap();
	assert!(requests.create_group(at(5)).is_err());
	assert!(matches!(group.skip(), Err(MoqError::Closed)));
	track.close();
}

/// Every item a moq-net reader of `name` from the oldest group returns until one would block,
/// as `group 3` or `gap 0..3 (error)`: the bindings pass gaps over, so a test reads them here.
/// The caller runs on a paused clock, so the wait for a blocked read costs no time.
async fn raw_items(broadcast: &MoqBroadcastProducer, name: &str) -> Vec<String> {
	let subscription = moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::ALL]);
	let track = broadcast.consume_inner().unwrap().track(name).unwrap();
	let mut ordered = track.subscribe(Some(subscription)).await.unwrap().ordered();
	let mut items = Vec::new();
	loop {
		let next = kio::clock::timeout(Duration::from_millis(50), ordered.next_item()).await;
		match next {
			Ok(Ok(Some(moq_net::track::Item::Group(group)))) => items.push(format!("group {}", group.start)),
			Ok(Ok(Some(moq_net::track::Item::Gap { range, error, .. }))) => {
				items.push(format!("gap {range:?} ({error})"))
			}
			Ok(Ok(Some(_))) => items.push("unknown".into()),
			Ok(Ok(None)) => return items,
			Ok(Err(err)) => panic!("read failed: {err}"),
			Err(_) => return items,
		}
	}
}

#[tokio::test(start_paused = true)]
async fn raw_track_drops_below_its_first_group() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let at = |key| frame(MoqTimestamp::unscaled(key), b"");

	// The first append skips every group below it.
	let skipped = broadcast.publish_track("skipped".into(), None).unwrap();
	skipped.append_group(at(3)).unwrap().finish().unwrap();

	let dropped = broadcast.publish_track("dropped".into(), None).unwrap();
	let requests = dropped.requests().unwrap();
	requests.drop_groups(0, 3).unwrap();
	dropped.append_group(at(3)).unwrap().finish().unwrap();

	let skips = raw_items(&broadcast, "skipped").await;
	let drops = raw_items(&broadcast, "dropped").await;
	// Skipped groups never existed, so they leave no gap.
	assert_eq!(skips, ["group 3"]);
	let not_found = moq_net::Error::Stream(moq_net::StreamError::NotFound).to_string();
	assert_eq!(drops, [format!("gap 0..3 ({not_found})"), "group 3".into()]);

	// Unlike a skip, a drop is not final.
	assert!(skipped.requests().unwrap().create_group(at(1)).is_err());
	requests.create_group(at(1)).unwrap().finish().unwrap();

	dropped.close();
}

#[test]
fn track_requests_drops_are_not_final() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast.publish_track("dropped".into(), None).unwrap();
	let at = |key| frame(MoqTimestamp::unscaled(key), b"");

	let requests = track.requests().unwrap();
	requests.drop_groups(0, 3).unwrap();
	// Unlike a skip, a dropped group may still be created.
	requests.create_group(at(2)).unwrap().finish().unwrap();
	requests.cancel();
	assert!(matches!(requests.drop_groups(3, 4), Err(MoqError::Cancelled)));
}

/// Closing a finished track's handle leaves the clean end it declared, since its broadcast keeps
/// the finished track, and closes only the handle.
#[tokio::test]
async fn close_after_finish_keeps_the_end() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast.publish_track("closed".into(), Some(timed_info())).unwrap();
	let consumer = track.consume(None).unwrap();

	track
		.write_frame(MoqFrame {
			payload: b"last".to_vec(),
			timestamp: us(0),
		})
		.unwrap();
	track.finish().unwrap();
	track.close();
	track.close();
	assert!(matches!(track.largest(), Err(MoqError::Closed)));
	assert!(consumer.read_frame().await.unwrap().is_some());
	assert!(consumer.read_frame().await.unwrap().is_none());
}

/// A finished group was produced: aborting it only releases the handle, so its readers still
/// read it whole.
#[tokio::test]
async fn abort_after_finish_keeps_the_group() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast.publish_track("aborted".into(), Some(timed_info())).unwrap();
	let group = track.append_group(frame(us(0), b"late abort")).unwrap();
	let consumer = group.consume().unwrap();

	group.finish().unwrap();
	group.abort().unwrap();

	let read = consumer.read_frame().await.unwrap().expect("the finished frame");
	assert_eq!(read.payload, b"late abort");
	assert!(consumer.read_frame().await.unwrap().is_none());
}

#[tokio::test]
async fn raw_group_abort_reaches_consumer() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast.publish_track("aborted".into(), None).unwrap();
	let group = track.append_group(frame(MoqTimestamp::unscaled(0), b"head")).unwrap();
	let consumer = group.consume().unwrap();

	group.abort().unwrap();
	assert!(consumer.read_frame().await.is_err());
}

/// A track's frame read passes a group its publisher aborted, as it does any failed group: only
/// the track's own end ends the read.
#[tokio::test]
async fn track_read_frame_passes_an_aborted_group() {
	let (_broadcast, track, consumer) = streaming_track();

	// The read takes the open group, then waits on its first frame when the abort lands.
	let cut = open_frame(&track, 0, 1);
	let read = {
		let consumer = consumer.clone();
		spawn_parked(async move { consumer.read_frame().await }).await
	};
	wait_group_acquired(cut.group().demand()).await;
	cut.abort();
	let next = track
		.append_group(Frame::new(
			moq_net::Timestamp::from_millis(1).unwrap(),
			b"next".as_slice(),
		))
		.unwrap();
	next.finish().unwrap();
	let frame = kio::clock::timeout(TIMEOUT, read)
		.await
		.expect("the read never ended")
		.unwrap()
		.unwrap()
		.expect("the group after the abort");
	assert_eq!(frame.payload, b"next");

	drop(track);
	assert!(
		matches!(consumer.read_frame().await, Err(MoqError::Dropped)),
		"releasing the track ends the read"
	);
}

/// The ordered cursor commits on first use, so every later read has to reach the same
/// converted handle. Repeating the conversion (or dropping it on the way through) leaves
/// the track in its transient state and panics the next read.
#[tokio::test]
async fn raw_track_next_group_is_repeatable() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast.publish_track("commands".into(), Some(timed_info())).unwrap();
	let consumer = broadcast
		.consume()
		.unwrap()
		.subscribe_track("commands".into(), None)
		.await
		.unwrap();

	for (at, payload) in [b"one".to_vec(), b"two".to_vec(), b"three".to_vec()]
		.into_iter()
		.enumerate()
	{
		// Each group starts at its frame's time, and starts strictly increase.
		track
			.write_frame(MoqFrame {
				payload: payload.clone(),
				timestamp: us(at as u64),
			})
			.unwrap();

		let group = kio::clock::timeout(TIMEOUT, consumer.next_group())
			.await
			.expect("timed out waiting for a group")
			.unwrap()
			.expect("expected a group");
		let frame = kio::clock::timeout(TIMEOUT, group.read_frame())
			.await
			.expect("timed out waiting for a frame")
			.unwrap()
			.expect("expected a frame");
		assert_eq!(frame.payload, payload);
	}

	// The arrival cursor is gone once the track committed to start order.
	assert!(matches!(consumer.recv_group().await, Err(MoqError::AlreadyCommitted)));
}

/// The first group read commits the cursor either way: mixing arrival and start
/// reads on one track is refused rather than silently interleaving two cursors.
#[tokio::test]
async fn raw_track_group_order_commits_on_first_read() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast.publish_track("commands".into(), Some(timed_info())).unwrap();
	let consumer = broadcast
		.consume()
		.unwrap()
		.subscribe_track("commands".into(), None)
		.await
		.unwrap();

	track
		.write_frame(MoqFrame {
			payload: b"one".to_vec(),
			timestamp: us(0),
		})
		.unwrap();

	// An arrival read commits the track to arrival order.
	let group = kio::clock::timeout(TIMEOUT, consumer.recv_group())
		.await
		.expect("timed out waiting for a group")
		.unwrap()
		.expect("expected a group");
	assert_eq!(group.start(), 0);
	assert!(matches!(consumer.next_group().await, Err(MoqError::AlreadyCommitted)));
	assert!(matches!(consumer.read_frame().await, Err(MoqError::AlreadyCommitted)));

	// The commitment refuses the other cursor without poisoning this one.
	track
		.write_frame(MoqFrame {
			payload: b"two".to_vec(),
			timestamp: us(1),
		})
		.unwrap();
	let group = kio::clock::timeout(TIMEOUT, consumer.recv_group())
		.await
		.expect("timed out waiting for a group")
		.unwrap()
		.expect("expected a group");
	assert_eq!(group.start(), 1);
}

/// `largest` follows the newest group and its newest frame.
#[test]
fn raw_track_largest_follows_writes() {
	let (_broadcast, track, _consumer) = raw_track();
	assert_eq!(track.largest().unwrap(), None);

	// Created, as an append would skip the older keys.
	let requests = track.requests().unwrap();
	let group = requests.create_group(frame(us(3), b"one")).unwrap();
	assert_eq!(track.largest().unwrap(), Some(MoqPosition { group: 3, frame: 0 }));
	group.write_frame(frame(us(3), b"two")).unwrap();
	assert_eq!(track.largest().unwrap(), Some(MoqPosition { group: 3, frame: 1 }));

	// An older group never moves it back.
	requests.create_group(frame(us(1), b"old")).unwrap();
	assert_eq!(track.largest().unwrap(), Some(MoqPosition { group: 3, frame: 1 }));
}

/// A group a hop reset as expired is skipped, as a locally expired group is
/// (`test_a_pending_timer_waits_for_advance` in py covers that).
#[tokio::test]
async fn raw_read_frame_skips_a_group_reset_as_old() {
	let broadcast = moq_net::broadcast::Info::default().produce();
	let track = broadcast
		.create_track(
			"status",
			Some(moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI)),
		)
		.unwrap();
	let consumer = MoqTrackConsumer::new(
		track.subscribe(None),
		true,
		Default::default(),
		crate::ffi::Background::default(),
	);

	let expired = open_frame(&track, 0, 1);
	// The read holds the group when the reset lands, as one arriving over the wire does.
	let read = spawn_parked(async move { consumer.read_frame().await }).await;
	expired.abort();
	let _later = track
		.append_group(Frame::new(
			moq_net::Timestamp::from_millis(1).unwrap(),
			b"later".as_slice(),
		))
		.unwrap();

	let frame = kio::clock::timeout(TIMEOUT, read)
		.await
		.expect("timed out skipping the expired group")
		.expect("read task panicked")
		.unwrap()
		.expect("expected the later group's first frame");
	assert_eq!(frame.payload, b"later");
}

/// A foreign cancel only stops polling a read; uniffi drops it later, at `rust_future_free`.
/// Until then the cancelled read must not take the frame the next read is waiting for.
#[tokio::test]
async fn raw_read_frame_cancelled_before_free_leaves_the_frame() {
	let (_broadcast, track, consumer) = raw_track();

	// Poll once, then stop without dropping, which is all `rust_future_cancel` does.
	let mut cancelled = Box::pin(consumer.read_frame());
	let first = std::future::poll_fn(|cx| std::task::Poll::Ready(cancelled.as_mut().poll(cx))).await;
	assert!(first.is_pending());

	track.write_frame(group_frame(b"next")).unwrap();
	// Give anything still driving the cancelled read the chance to take the frame.
	ffi_caught_up().await;

	let next = consumer.read_frame();
	drop(cancelled);
	let frame = kio::clock::timeout(TIMEOUT, next)
		.await
		.expect("the cancelled read took the frame")
		.unwrap()
		.expect("expected a frame");
	assert_eq!(frame.payload, b"next".to_vec());
}

/// Cancelling `read_frame` after it has taken the next group must not drop that
/// group: the next read still returns its first frame.
#[tokio::test]
async fn raw_read_frame_keeps_group_across_cancelled_call() {
	let (_broadcast, track, consumer) = streaming_track();

	let payload = b"kept".to_vec();
	let mut first = open_frame(&track, 3, payload.len() as u64);
	cancel_parked_read_frame(&consumer, first.group().demand()).await;

	first.write(payload.clone()).unwrap();
	first.finish().unwrap().finish().unwrap();
	let _finished = track.finish().unwrap();

	let frame = kio::clock::timeout(TIMEOUT, consumer.read_frame())
		.await
		.expect("timed out reading the preserved group")
		.unwrap()
		.expect("cancelled read_frame must not lose the group's first frame");
	assert_eq!(frame.payload, payload);
	assert_eq!(micros(frame.timestamp), 3_000);

	assert!(
		kio::clock::timeout(TIMEOUT, consumer.read_frame())
			.await
			.expect("timed out waiting for track EOF")
			.unwrap()
			.is_none()
	);
}

/// `next_group` and `read_frame` share one ordered cursor. A cancelled
/// `read_frame` leaves its group for `next_group`; a group `next_group` has
/// already returned is not also read as a first frame.
#[tokio::test]
async fn raw_read_frame_and_next_group_share_the_cursor() {
	let (_broadcast, mut track, consumer) = streaming_track();

	let mut first = open_frame(&track, 0, 5);
	cancel_parked_read_frame(&consumer, first.group().demand()).await;
	first.write(b"first".as_slice()).unwrap();
	first.finish().unwrap().finish().unwrap();

	let group = kio::clock::timeout(TIMEOUT, consumer.next_group())
		.await
		.expect("timed out taking the pending group")
		.unwrap()
		.expect("next_group should return the group read_frame acquired");
	let frame = kio::clock::timeout(TIMEOUT, group.read_frame())
		.await
		.expect("timed out reading the handed-off group")
		.unwrap()
		.expect("expected the first group's frame");
	assert_eq!(frame.payload, b"first".to_vec());

	track
		.write_frame(Frame::new(
			moq_net::Timestamp::from_millis(1).unwrap(),
			b"second".as_slice(),
		))
		.unwrap();
	let frame = kio::clock::timeout(TIMEOUT, consumer.read_frame())
		.await
		.expect("timed out reading the next group")
		.unwrap()
		.expect("read_frame should skip the group next_group already returned");
	assert_eq!(frame.payload, b"second".to_vec());
}

/// Terminal cancel drops the pending group and releases subscription demand.
#[tokio::test]
async fn raw_read_frame_terminal_cancel_releases_demand() {
	let (_broadcast, track, consumer) = streaming_track();
	let demand = crate::demand::MoqTrackDemand::new(track.demand());

	kio::clock::timeout(TIMEOUT, demand.until_wanted())
		.await
		.expect("timed out waiting for the subscriber")
		.unwrap();

	let open = open_frame(&track, 0, 1);
	let read = {
		let consumer = consumer.clone();
		spawn_parked(async move { consumer.read_frame().await }).await
	};
	wait_group_acquired(open.group().demand()).await;

	consumer.cancel();
	let err = kio::clock::timeout(TIMEOUT, read)
		.await
		.expect("timed out waiting for the cancelled read")
		.expect("read task panicked");
	match err {
		Err(MoqError::Cancelled) => {}
		Err(other) => panic!("unexpected error: {other:?}"),
		Ok(Some(_)) => panic!("cancelled read returned a frame"),
		Ok(None) => panic!("cancelled read returned EOF"),
	}

	kio::clock::timeout(TIMEOUT, demand.until_unwanted())
		.await
		.expect("timed out waiting for demand to drop")
		.unwrap();

	assert!(matches!(consumer.read_frame().await, Err(MoqError::Cancelled)));
}

#[test]
fn without_runtime() {
	std::thread::spawn(|| {
		let origin = MoqOriginProducer::new(MoqOriginConfig::default());
		let consumer = origin.consume();

		let broadcast = create_announced(&origin, "test");
		let init = opus_head();
		let media = MoqMediaTrackProducer::audio(
			&broadcast,
			MoqMediaTarget::Named { name: None },
			audio_init(MoqAudioFormat::opus(), init),
		)
		.unwrap();
		media
			.write_frame(MoqFrame {
				payload: b"hello".to_vec(),
				timestamp: us(1000),
			})
			.unwrap();

		let announced = consumer.announced(MoqAnnounceConfig::default()).unwrap();
		let announcement = match pollster::block_on(announced.next()).unwrap().unwrap() {
			MoqAnnounceEvent::Present { announce } => announce,
			other => panic!("expected an announcement, got {other:?}"),
		};
		assert_eq!(announcement.prefix, "test");
		let _bc = pollster::block_on(consumer.request("test".into(), None)).unwrap();

		let client = MoqClient::new(MoqClientConfig {
			tls: insecure_tls(),
			origins: MoqSessionOrigins::Separate {
				publish: None,
				consume: Some(origin),
			},
			..Default::default()
		})
		.unwrap();

		announced.cancel();
		client.cancel();
		media.finish().unwrap();
		broadcast.close().unwrap();
		drop(client);
		drop(consumer);
		drop(announcement);
		drop(announced);
	})
	.join()
	.expect("client thread panicked, FFI method missing runtime guard");
}

/// An ascending subscription reaching back over a cached backlog reads it oldest first,
/// and the order and ranges reach moq-net as asked.
#[tokio::test]
async fn ascending_subscription_reads_a_cached_backlog_oldest_first() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast
		.publish_track("events".into(), Some(unlimited_info()))
		.unwrap();
	for timestamp_us in [0, 1_000, 2_000] {
		let group = track
			.append_group(MoqFrame {
				payload: b"x".to_vec(),
				timestamp: us(timestamp_us),
			})
			.unwrap();
		group.finish().unwrap();
	}

	let subscription = MoqSubscription {
		delay: MoqDelay {
			min: Some(Duration::ZERO),
			max: Some(Duration::from_secs(10)),
		},
		ranges: Some(vec![MoqRange {
			start: Some(MoqTimestamp::unscaled(0)),
			order: Some(MoqOrder::Ascending),
			..Default::default()
		}]),
	};
	let converted = moq_net::track::Subscription::try_from(subscription.clone()).unwrap();
	assert_eq!(
		converted.ranges,
		vec![moq_net::track::Range::from(moq_net::track::Start::Time(0)).with_order(moq_net::track::Order::Ascending)]
	);

	let consumer = track.consume(Some(subscription)).unwrap();
	let mut starts = Vec::new();
	for _ in 0..3 {
		let group = kio::clock::timeout(TIMEOUT, consumer.recv_group())
			.await
			.expect("timed out waiting for a cached group")
			.unwrap()
			.expect("expected a group");
		starts.push(group.start());
	}
	assert_eq!(starts, vec![0, 1_000, 2_000]);
}

/// A range with no start is placed by the delay: a stated zero `min` joins at the latest group,
/// and an unstated one reaches back as far as `max` allows.
#[tokio::test]
async fn delay_min_places_a_range_with_no_start() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast
		.publish_track("events".into(), Some(unlimited_info()))
		.unwrap();
	for timestamp_us in [0, 1_000, 2_000] {
		let group = track
			.append_group(MoqFrame {
				payload: b"x".to_vec(),
				timestamp: us(timestamp_us),
			})
			.unwrap();
		group.finish().unwrap();
	}

	let first = async |min| {
		let consumer = track
			.consume(Some(MoqSubscription {
				delay: MoqDelay { min, max: None },
				ranges: Some(vec![MoqRange {
					order: Some(MoqOrder::Ascending),
					..Default::default()
				}]),
			}))
			.unwrap();
		kio::clock::timeout(TIMEOUT, consumer.recv_group())
			.await
			.expect("timed out waiting for a cached group")
			.unwrap()
			.expect("expected a group")
			.start()
	};
	assert_eq!(first(Some(Duration::ZERO)).await, 2_000, "a live join");
	assert_eq!(first(None).await, 0, "everything still fresh");
}

/// A time start is the group containing it and a time end includes the groups starting at or
/// before it, so a former exclusive end at `t` is `Time(t - 1)`. A scale-less track
/// compares a time with bare starts. Its time is unscaled, in the track's timescale: a scaled
/// one is refused rather than read in units the subscription can't check.
#[tokio::test]
async fn range_times_select_the_containing_groups() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast
		.publish_track("events".into(), Some(unlimited_info()))
		.unwrap();
	for timestamp_us in [0, 1_000, 2_000, 3_000] {
		// Each group starts at its frame's time, in the track's microseconds.
		let group = track
			.append_group(MoqFrame {
				payload: b"x".to_vec(),
				timestamp: us(timestamp_us),
			})
			.unwrap();
		group.finish().unwrap();
	}

	let time = |timestamp_us| Some(MoqTimestamp::unscaled(timestamp_us));
	let subscription = |ranges| MoqSubscription {
		delay: MoqDelay {
			min: Some(Duration::ZERO),
			max: Some(Duration::from_secs(10)),
		},
		ranges,
	};
	let between = |start, end: Option<u64>| {
		subscription(Some(vec![MoqRange {
			start: time(start),
			end: end.and_then(time),
			order: Some(MoqOrder::Ascending),
			..Default::default()
		}]))
	};
	let scaled = MoqRange {
		start: Some(us(1_500)),
		end: None,
		..Default::default()
	};
	assert!(matches!(scaled.resolve(), Err(MoqError::Invalid { .. })));
	let scaled_end = MoqRange {
		start: None,
		end: Some(us(1_500)),
		..Default::default()
	};
	assert!(matches!(scaled_end.resolve(), Err(MoqError::Invalid { .. })));
	// No start is the range a subscription's delay places.
	let joined = MoqRange {
		start: None,
		end: None,
		..Default::default()
	};
	assert_eq!(joined.resolve().unwrap(), moq_net::track::Range::ALL);

	// Every group a read hands out before it ends, by start. Start order ends at the first
	// group past the range, where arrival order waits for a straggler until it ages out.
	let starts = async |subscription| {
		let consumer = track.consume(Some(subscription)).unwrap();
		let mut starts = Vec::new();
		while let Some(group) = kio::clock::timeout(TIMEOUT, consumer.next_group())
			.await
			.expect("timed out waiting for a cached group")
			.unwrap()
		{
			starts.push(group.start());
		}
		starts
	};
	assert_eq!(starts(between(1_500, Some(2_000))).await, vec![1_000, 2_000]);
	// What a former exclusive end at 2000 becomes: every group starting before 2000.
	let migrated = MoqRange {
		start: time(1_500),
		end: time(1_999),
		..Default::default()
	};
	assert_eq!(
		migrated.resolve().unwrap(),
		moq_net::track::Range::from(moq_net::track::Start::Time(1_500)).with_end(1_999)
	);
	// An exclusive end at 0 asked for nothing: an empty list, unlike the omitted default.
	assert_eq!(starts(subscription(Some(Vec::new()))).await, Vec::<u64>::new());

	let open = track.consume(Some(subscription(None))).unwrap();
	kio::clock::timeout(TIMEOUT, open.next_group())
		.await
		.expect("timed out waiting for a cached group")
		.unwrap()
		.expect("omitted ranges read the track");

	let untimed = broadcast
		.publish_track(
			"status".into(),
			Some(MoqTrackInfo {
				timescale: None,
				..timed_info()
			}),
		)
		.unwrap();
	let consumer = untimed.consume(None).unwrap();
	consumer.update(between(0, None)).unwrap();
}

/// A metadata subscription reads each frame's declared size and timestamp, an empty frame as
/// size 0, and ends the group and the track where the payload reads would.
#[tokio::test]
async fn subscribe_meta_reads_headers() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast.publish_track("video".into(), Some(timed_info())).unwrap();
	let meta = broadcast
		.consume()
		.unwrap()
		.subscribe_meta("video".into(), None)
		.await
		.unwrap();
	let group = track.append_group(frame(us(0), b"key")).unwrap();
	group.write_frame(frame(us(1), b"")).unwrap();
	group.finish().unwrap();

	let read = kio::clock::timeout(TIMEOUT, meta.recv_group())
		.await
		.unwrap()
		.unwrap()
		.expect("a group");
	assert_eq!(read.start(), 0);
	let mut headers = Vec::new();
	while let Some(header) = kio::clock::timeout(TIMEOUT, read.next_header()).await.unwrap().unwrap() {
		headers.push((header.size, micros(header.timestamp)));
	}
	assert_eq!(headers, [(3, 0), (0, 1)]);

	track.finish().unwrap();
	let end = kio::clock::timeout(TIMEOUT, meta.recv_group()).await.unwrap().unwrap();
	assert!(end.is_none(), "the track finished");
}

/// A name a live track holds is `Duplicate` whichever producer asks for it, so a caller can
/// pick another one.
#[tokio::test]
async fn a_taken_track_name_is_a_duplicate() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let catalog = crate::media::MoqMediaCatalogProducer::new(broadcast.clone()).unwrap();
	let named = || MoqMediaTarget::Named {
		name: Some("taken".into()),
	};
	let _track = broadcast.publish_track("taken".into(), None).unwrap();
	// Datagram tracks have a namespace of their own.
	let _datagrams = broadcast.create_datagrams("taken".into(), None).unwrap();

	let video = crate::video::MoqVideoProducer::open(&catalog, on_demand::camera(Some("taken".into()))).await;
	let audio = crate::audio::MoqAudioProducer::new(&catalog, on_demand::microphone(Some("taken".into())));
	let init = || video_init(MoqVideoFormat::h264(), h264_init());
	let refused = [
		("raw", broadcast.publish_track("taken".into(), None).err()),
		("datagrams", broadcast.create_datagrams("taken".into(), None).err()),
		("media", MoqMediaTrackProducer::video(&broadcast, named(), init()).err()),
		(
			"media stream",
			MoqMediaTrackStreamProducer::video(&broadcast, named(), init()).err(),
		),
		("audio", audio.err()),
		("video", video.err()),
	];
	for (producer, err) in refused {
		assert!(matches!(err, Some(MoqError::Duplicate)), "{producer}: {err:?}");
	}
}

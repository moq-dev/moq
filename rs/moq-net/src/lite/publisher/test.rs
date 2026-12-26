use super::*;
use crate::Timestamp;
use crate::frame::Frame;

/// A pre-06 wire is served from the live edge when it names no start: those drafts
/// define an absent `Group Start` as the latest group, and Lite01/02 additionally get
/// an unbounded budget (so nothing is dropped under them) that must not read as a
/// request to replay the whole cache.
#[test]
fn a_pre06_wire_is_pinned_to_the_live_edge() {
	use futures_util::FutureExt;

	let producer = track_producer("test");
	for second in 0..3 {
		let mut group = producer.append_next().unwrap();
		group
			.write_frame(Frame::new(
				Timestamp::from_millis(second * 1000).unwrap(),
				b"x".to_vec(),
			))
			.unwrap();
		group.finish().unwrap();
	}

	// What run_subscribe hands the model for a Lite01/02 peer, which sends no budget at all.
	let served = || producer.subscribe(track::Subscription::default().with_max(None));
	let drain = |subscriber: &mut track::Subscriber| {
		let mut keys = Vec::new();
		while let Some(Ok(Some(group))) = subscriber.recv_group().now_or_never() {
			keys.push(group.start);
		}
		keys
	};

	let mut unpinned = served();
	assert_eq!(
		drain(&mut unpinned),
		vec![2, 1, 0],
		"the unbounded budget alone resolves to the whole cache"
	);

	let legacy = served();
	let mut legacy = legacy.with_range(cursor_floor(Version::Lite01, None, producer.latest_key())..);
	assert_eq!(drain(&mut legacy), vec![2]);

	// Lite03-05 declare a budget, but their drafts define it as a staleness tolerance
	// and an absent start as the latest group, so they are pinned all the same.
	let tolerant = producer.subscribe(track::Subscription::default().with_max(std::time::Duration::from_secs(5)));
	let mut tolerant = tolerant.with_range(cursor_floor(Version::Lite05, None, producer.latest_key())..);
	assert_eq!(drain(&mut tolerant), vec![2]);

	// On lite-06 the declared budget is what resolves the start, so it stands.
	let declared = producer.subscribe(track::Subscription::default().with_max(std::time::Duration::from_secs(5)));
	let mut declared = declared.with_range(cursor_floor(Version::Lite06, None, producer.latest_key())..);
	assert_eq!(drain(&mut declared), vec![2, 1, 0]);
}

/// An unfloored join adopts the first served group: the cursor rises to it, so a
/// group created below it is not served. An explicit floor does not; see
/// [`explicit_floor_delivers_a_late_lower_group`].
#[kio::test]
async fn start_floor_suppresses_late_lower_arrivals() {
	use futures_util::FutureExt;

	let mut producer = track_producer("test");
	let mut subscriber = producer.subscribe(None);

	let write = |producer: &mut track::Producer, key: u64| {
		let mut group = producer.create_empty(crate::group::Info { start: key }).unwrap();
		group.write_frame(Frame::new(group.key_time(), b"x".to_vec())).unwrap();
		group.finish().unwrap();
	};

	// Group 7 arrives first: run_track resolves the start there and raises
	// the floor.
	write(&mut producer, 7);
	match recv_next(&mut subscriber, false).await.unwrap() {
		Recv::Group(group) => {
			assert_eq!(group.start, 7);
			subscriber.set_range(group.start..);
		}
		_ => panic!("expected the first group"),
	}

	// Group 5 lands late: below the resolved start, it must not be served.
	write(&mut producer, 5);
	assert!(
		recv_next(&mut subscriber, false).now_or_never().is_none(),
		"a group below the resolved start must be suppressed"
	);
}

/// The explicit-floor twin of [`start_floor_suppresses_late_lower_arrivals`].
/// The subscription named group 0, so group 5 is still inside the floor when
/// it is created after group 7.
#[kio::test]
async fn explicit_floor_delivers_a_late_lower_group() {
	let mut producer = track_producer("test");
	let mut subscriber = producer.subscribe(
		track::Subscription::default()
			.with_start(0)
			.with_max(std::time::Duration::from_secs(60)),
	);

	let write = |producer: &mut track::Producer, key: u64| {
		let mut group = producer.create_empty(crate::group::Info { start: key }).unwrap();
		group.write_frame(Frame::new(group.key_time(), b"x".to_vec())).unwrap();
		group.finish().unwrap();
	};

	write(&mut producer, 7);
	match recv_next(&mut subscriber, false).await.unwrap() {
		Recv::Group(group) => assert_eq!(group.start, 7),
		_ => panic!("expected the first group"),
	}

	write(&mut producer, 5);
	match recv_next(&mut subscriber, false).await.unwrap() {
		Recv::Group(group) => assert_eq!(group.start, 5),
		_ => panic!("expected the late group above the floor"),
	}
}

#[kio::test]
async fn recv_next_reports_future_boundary_before_finished() {
	let mut producer = track_producer("test");
	let mut subscriber = producer.subscribe(None);

	// The last group is 6 (exclusive 7), but only group 5 has been produced so far.
	producer
		.create_empty(group::Info { start: 5 })
		.unwrap()
		.finish()
		.unwrap();
	producer.finish_at(track::Position::group(7)).unwrap();

	// Group 5 is delivered first.
	match recv_next(&mut subscriber, true).await.unwrap() {
		Recv::Group(group) => assert_eq!(group.start, 5),
		_ => panic!("expected group 5"),
	}

	// With no more groups ready yet, the declared boundary surfaces even though the
	// track isn't finished (group 6 is still outstanding).
	match recv_next(&mut subscriber, true).await.unwrap() {
		Recv::Boundary(end) => assert_eq!(end.group, 7),
		_ => panic!("expected the future boundary"),
	}

	// The caller stops requesting the boundary once sent. The trailing group arrives,
	// then the track finishes.
	producer
		.create_empty(group::Info { start: 6 })
		.unwrap()
		.finish()
		.unwrap();
	match recv_next(&mut subscriber, false).await.unwrap() {
		Recv::Group(group) => assert_eq!(group.start, 6),
		_ => panic!("expected group 6"),
	}
	match recv_next(&mut subscriber, false).await.unwrap() {
		Recv::Finished => {}
		_ => panic!("expected finished once the boundary is reached"),
	}
}

/// A relay can ingest back-to-back groups micro-reordered (the upstream leg
/// sends newest-first). The older group is cached and in demand, so serving
/// must still deliver it; a key cursor would skip it permanently.
#[kio::test]
async fn recv_next_serves_late_arrival_after_newer_group() {
	use futures_util::FutureExt;

	let mut producer = track_producer("test");
	let mut subscriber = producer.subscribe(track::Subscription::default().with_max(Duration::from_secs(5)));

	producer
		.create_empty(group::Info { start: 2 })
		.unwrap()
		.finish()
		.unwrap();
	match recv_next(&mut subscriber, false).await.unwrap() {
		Recv::Group(group) => assert_eq!(group.start, 2),
		_ => panic!("expected group 2"),
	}

	// Group 1 lands after group 2 was already served.
	producer
		.create_empty(group::Info { start: 1 })
		.unwrap()
		.finish()
		.unwrap();
	match recv_next(&mut subscriber, false).now_or_never() {
		Some(Ok(Recv::Group(group))) => assert_eq!(group.start, 1),
		Some(_) => panic!("expected the late-arriving group"),
		None => panic!("the late-arriving group was skipped"),
	}

	// Staleness is the max delay window's job, not arrival order's: the track
	// still finishes normally afterward.
	producer.finish_at(track::Position::group(3)).unwrap();
	match recv_next(&mut subscriber, false).await.unwrap() {
		Recv::Finished => {}
		_ => panic!("expected finished"),
	}
}

//! Creating, appending, and abandoning groups, and the writes a track refuses.

use super::*;

#[test]
fn authored_tracks_discard_the_upstream_properties() {
	let broadcast = broadcast::Info::default().produce();
	let mut info = Info::timed();
	info.properties = Some(Arc::new(crate::model::object::TrackProperties {
		version: crate::ietf::Version::Draft23,
		values: Vec::new(),
	}));
	let upstream = broadcast.reserve_track("upstream").unwrap().stage(info).commit();
	assert!(upstream.info().properties.is_some());
	let edited = upstream.info().clone().with_priority(42);

	// A fill may install provisional metadata before the live track is accepted.
	let request = broadcast.reserve_track("history").unwrap();
	let dynamic = request.requests();
	let _fetch = request.consume().fetch_group(2, None);
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&kio::Waiter::noop()) else {
		panic!("expected a fill");
	};
	let _group = fill.accept(2, edited.clone()).unwrap().unwrap();
	assert!(request.state.read().info.as_ref().unwrap().properties.is_none());

	for track in [
		broadcast.create_track("new", edited.clone()).unwrap(),
		broadcast.unique_track(".new", edited.clone()),
		broadcast.reserve_track("reserved").unwrap().accept(edited),
	] {
		assert_eq!(track.info().priority, 42);
		assert!(track.info().properties.is_none(), "{}", track.name());
	}
}

/// A cached observer must not keep an unfinished writer alive or serve its dead copy, and the
/// track reclaims the slot at once, as [`group::Producer::abort`] does.
#[kio::test]
async fn dropped_group_writer_aborts_and_releases_its_cached_copy() {
	let pool = cache::Pool::unbounded();
	let producer = track_producer_pooled("test", pool.clone());
	let mut group = producer.create_empty(group::Info { start: 3 }).unwrap();
	group
		.write_frame(Frame::new(group.key_time(), bytes::Bytes::from_static(b"head")))
		.unwrap();
	let mut reader = group.consume();
	assert!(pool.used() > 0);
	drop(group);

	assert!(matches!(
		reader.poll_read_frame(&kio::Waiter::noop()),
		Poll::Ready(Err(Error::Stream(StreamError::Cancel)))
	));
	let state = producer.state.read();
	assert!(!state.data.lookup.contains_key(&3), "reclaimed at once");
	// What it billed is gone, but for the record that it was lost, which a reader still owed
	// it asks for again.
	assert_eq!(state.data.eviction.lost.len(), 1);
	drop(state);
	assert_eq!(pool.used(), miss::LOST_OVERHEAD);
}

#[kio::test]
async fn dropped_group_writer_is_absent_and_its_key_can_be_recreated() {
	let producer = track_producer("test", Info::timed());
	let mut group = producer.create_empty(group::Info { start: 3 }).unwrap();
	group
		.write_frame(Frame::new(group.key_time(), bytes::Bytes::from_static(b"head")))
		.unwrap();
	drop(group);

	// The writer gave the group up for now: like an evicted group, nobody is handed it.
	let mut reader = producer.subscribe(Subscription::default().with_range(0..));
	assert!(reader.poll_recv_group(&kio::Waiter::noop()).is_pending());
	let mut replacement = producer
		.create_empty(group::Info { start: 3 })
		.expect("the dead copy is replaceable");
	replacement
		.write_frame(Frame::new(replacement.key_time(), bytes::Bytes::from_static(b"head")))
		.unwrap();
	replacement.finish().unwrap();
	let mut later = producer.subscribe(Subscription::default().with_range(0..));
	assert!(matches!(
		later.poll_recv_group(&kio::Waiter::noop()),
		Poll::Ready(Ok(Some(_)))
	));
}

/// Dropping an unfinished frame's writer gives its group up, and the track reclaims the slot at
/// once, as [`group::Producer::abort`] does.
#[kio::test]
async fn a_dropped_frame_writer_reclaims_its_group_at_once() {
	let producer = track_producer("test", Info::timed());
	let mut group = producer.create_empty(group::Info { start: 3 }).unwrap();
	let timestamp = group.key_time();
	group
		.write_frame(Frame::new(timestamp, bytes::Bytes::from_static(b"head")))
		.unwrap();
	let frame = group.create_frame(frame::Info { size: 4, timestamp }).unwrap();
	assert!(producer.state.read().data.lookup.contains_key(&3));
	drop(frame);
	assert!(!producer.state.read().data.lookup.contains_key(&3), "reclaimed at once");
}

/// An end below the group's latest frame fails the group, and the track reclaims the slot at
/// once, as [`group::Producer::abort`] does.
#[test]
fn a_refused_end_reclaims_its_group_at_once() {
	let producer = Producer::new(Arc::new(broadcast::Info::default()), "test", Info::timed());
	let mut group = producer.create_empty(group::Info { start: 10 }).unwrap();
	group
		.write_frame(Frame::new(Timestamp::from_millis(30).unwrap(), b"x".as_slice()))
		.unwrap();
	assert!(producer.state.read().data.lookup.contains_key(&10));
	assert!(matches!(
		group.finish_at(20),
		Err(Error::Stream(StreamError::TimestampMismatch))
	));
	assert!(
		!producer.state.read().data.lookup.contains_key(&10),
		"reclaimed at once"
	);
}

/// A copy failed by a frame another copy holds differently tells the track at once, as an
/// abort does, once the track lock frame 0's check read under is released.
#[kio::test]
#[cfg(feature = "async")]
async fn a_conflicting_copy_is_reclaimed_at_once() {
	let at = |millis| Timestamp::from_millis(millis).unwrap();
	let producer = received_producer(Info::timed());
	let Ok(Received::Group(mut live)) = producer.create_group_at(group::Info { start: 0 }, 0, 0..0) else {
		panic!("the live copy opens");
	};
	// A flight of the group, held apart from the cached copy, shares its content.
	let mut flight = producer
		.state
		.write()
		.ok()
		.unwrap()
		.insert_flight(0, group::Bounds::default(), None)
		.unwrap();
	assert!(live.handle().same_content(&flight.handle()));
	flight.write_frame(Frame::new(at(0), &b"key"[..])).unwrap();
	assert!(producer.state.read().data.lookup.contains_key(&0));
	live.write_frame(Frame::new(at(0), &b"other"[..]))
		.expect_err("frame 0 is `key`");
	assert!(!producer.state.read().data.lookup.contains_key(&0), "reclaimed at once");
}

/// A group made under the track lock that fails before the track holds it aborts without
/// telling the track, whose lock its maker holds.
#[test]
fn a_fresh_group_refused_under_the_track_lock_tells_nothing() {
	let state = TrackState::spawn(Arc::new(broadcast::Info::default()), false);
	let mut guard = state.write().ok().unwrap();
	for bounds in [
		group::Bounds { start: 2, end: Some(1) },
		group::Bounds {
			start: u64::MAX,
			end: None,
		},
	] {
		assert!(guard.insert_group_request(0, bounds, None).is_err(), "{bounds:?}");
		assert!(guard.insert_flight(0, bounds, None).is_err(), "{bounds:?}");
	}
	assert!(!guard.data.lookup.contains_key(&0));
}

/// A group whose writer dropped mid-frame leaves the cache at once, as an aborted one does, so
/// a replacement route resumes past it rather than continuing a copy nothing holds.
#[kio::test]
async fn dropped_group_writer_resumes_past_its_abandoned_group() {
	let producer = track_producer("test", Info::timed());
	let consumer = producer.consume();
	let mut group = producer.create_empty(group::Info { start: 3 }).unwrap();
	group
		.write_frame(Frame::new(group.key_time(), bytes::Bytes::from_static(b"head")))
		.unwrap();
	let handle = group.handle();
	let _partial = group
		.create_frame(frame::Info {
			size: 2,
			timestamp: Timestamp::from_millis(3).unwrap(),
		})
		.unwrap();
	assert_eq!(handle.frame_count(), 2);
	drop(_partial);
	assert_eq!(handle.resume_frame(), Some(1));
	assert_eq!(consumer.resume_position(), Some(Position::group(4)));
}

/// No group holds the reserved key, so its fetch fails at once rather than parking
/// until every handler goes.
#[test]
#[cfg(feature = "async")]
fn the_reserved_key_misses_with_a_handler() {
	let producer = track_producer("test", None);
	let dynamic = producer.requests();
	let consumer = producer.consume();
	let fetch = consumer.fetch_group(u64::MAX, None).now_or_never();
	assert!(matches!(fetch, Some(Err(Error::Stream(StreamError::NotFound)))));
	assert!(dynamic.requested_fill().now_or_never().is_none(), "nothing to fill");
}

/// Group `u64::MAX` is reserved, so every group fits an exclusive range: neither a create
/// nor an append reaches it, and an inclusive bound there withholds nothing.
#[test]
#[cfg(feature = "async")]
fn the_reserved_key_is_refused() {
	let producer = track_producer("test", Info::timed());
	let mut consumer = producer.subscribe(replay()).ordered();
	consumer.set_range(..=u64::MAX);
	producer.skip_groups(0..u64::MAX - 1);

	assert!(matches!(
		producer.create_empty(group::Info { start: u64::MAX }),
		Err(Error::BoundsExceeded(_))
	));
	producer
		.create_empty(group::Info { start: u64::MAX - 1 })
		.unwrap()
		.finish()
		.unwrap();
	assert!(matches!(producer.append_next(), Err(Error::BoundsExceeded(_))));
	assert_eq!(
		consumer.next_group().now_or_never().unwrap().unwrap().unwrap().start,
		u64::MAX - 1
	);
	// The track's end lands on the reserved key.
	let _finished = producer.finish().unwrap();
	assert!(consumer.next_group().now_or_never().unwrap().unwrap().is_none());
}

#[test]
fn rescale_matches_the_track_timeline() {
	let timed = Info::timed();
	let ms = Timestamp::from_micros(2_400).unwrap();
	let rescaled = timed.rescale(ms).unwrap();
	assert_eq!(rescaled, Timestamp::from_millis(2).unwrap());
	// Halfway rounds down too, as `@moq/net`'s `Track.rescale` does.
	let half = timed.rescale(Timestamp::from_micros(1_500).unwrap()).unwrap();
	assert_eq!(half, Timestamp::from_millis(1).unwrap());
	assert!(matches!(
		timed.rescale(Timestamp::unscaled(2)),
		Err(Error::Stream(StreamError::TimestampMismatch))
	));
	// (2^61-1) seconds overflows conversion to the milli-scale track.
	let huge = Timestamp::from_secs((1 << 61) - 1).unwrap();
	assert!(matches!(
		timed.rescale(huge),
		Err(Error::Stream(StreamError::TimestampMismatch))
	));

	let untimed = Info::default();
	assert_eq!(untimed.rescale(Timestamp::unscaled(2)).unwrap(), Timestamp::unscaled(2));
	assert!(matches!(
		untimed.rescale(ms),
		Err(Error::Stream(StreamError::TimestampMismatch))
	));
}

#[test]
fn write_frame_rejects_an_oversized_frame_before_appending_its_group() {
	let mut producer = track_producer("test", Info::timed());
	let frame = bytes::Bytes::from(vec![0; group::MAX_CACHE_BYTES as usize + 1]);

	assert!(matches!(
		producer.write_frame(Frame::new(Timestamp::ZERO, frame)),
		Err(Error::Stream(StreamError::FrameTooLarge))
	));
	assert_eq!(
		producer.latest_key(),
		None,
		"the rejected frame did not publish a group"
	);
}

#[cfg(debug_assertions)]
#[test]
fn reuse_ignores_provisional_fill_info() {
	for flight in [false, true] {
		let broadcast = broadcast::Info::new().produce();
		let events = crate::test_tracing::capture(tracing::Level::ERROR, || {
			let request = broadcast.reserve_track("audio").unwrap();
			let group = {
				let mut state = request.state.write().ok().unwrap();
				if flight {
					state.insert_flight(0, group::Bounds::default(), None).unwrap()
				} else {
					state
						.insert_group_request(0, group::Bounds::default(), None)
						.unwrap()
						.unwrap()
				}
			};
			group.finish().unwrap();
			drop(request.accept(None));
			drop(broadcast.create_track("audio", None).unwrap());
		});
		assert!(events.is_empty(), "{events:?}");
	}
}

//! A reader carried from a failed copy onto a re-offered one.

use super::*;

/// A reader on a received copy that fails waits out a re-offer still held for its group,
/// then continues on it from its frame with nothing repeated or missed, even while another
/// duplicate waits on that re-offer. A released hold leaves the failure, as does a re-offer
/// starting past the reader's frame.
#[kio::test]
async fn a_failed_copy_continues_on_its_held_reoffer() {
	for case in ["reoffer", "released", "past"] {
		let producer = received_producer(Info::timed());
		let at = |millis| Timestamp::from_millis(millis).unwrap();
		let Ok(Received::Group(mut first)) = producer.create_group_at(group::Info { start: 3 }, 0, 0..0) else {
			panic!("the first copy opens");
		};
		first.write_frame(Frame::new(at(300), &b"a"[..])).unwrap();
		let mut reader = first.consume();
		assert_eq!(&reader.read_frame().await.unwrap().unwrap().payload[..], b"a", "{case}");

		let Ok(Received::Held(hold)) = producer.create_group_at(group::Info { start: 3 }, 0, 0..0) else {
			panic!("the re-offer waits on the copy still arriving");
		};
		let Ok(Received::Held(second)) = producer.create_group_at(group::Info { start: 3 }, 0, 0..0) else {
			panic!("a second duplicate waits too");
		};
		first.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
		let waiter = kio::Waiter::noop();
		assert!(
			reader.poll_read_frame(&waiter).is_pending(),
			"{case}: waits on the held re-offer"
		);

		if case == "released" {
			drop((hold, second));
			assert!(reader.read_frame().await.is_err(), "{case}");
			continue;
		}
		let start = if case == "past" { 2 } else { 0 };
		let Ok(Received::Group(mut again)) = producer.create_group_at(group::Info { start: 3 }, start, 0..0) else {
			panic!("the re-offer takes the group");
		};
		drop(hold);
		assert!(
			reader.poll_read_frame(&waiter).is_pending(),
			"{case}: the second still holds"
		);
		// The second duplicate now waits on the re-offer, which holds nobody reading the
		// failed copy.
		let Ok(Received::Held(third)) = producer.create_group_at(group::Info { start: 3 }, start, 0..0) else {
			panic!("the second duplicate waits on the re-offer still arriving");
		};
		drop(second);
		if case == "past" {
			assert!(reader.read_frame().await.is_err(), "{case}: frame 1 is in no copy");
			continue;
		}
		// Parked on frame 1, which the re-offer has yet to write.
		assert!(reader.poll_read_frame(&waiter).is_pending());
		again.write_frame(Frame::new(at(300), &b"a"[..])).unwrap();
		again.write_frame(Frame::new(at(301), &b"b"[..])).unwrap();
		assert_eq!(&reader.read_frame().await.unwrap().unwrap().payload[..], b"b");
		again.finish().unwrap();
		drop(third);
		assert!(reader.read_frame().await.unwrap().is_none());
	}
}

/// A header-only read, as a metadata Group Stream's, takes no payload, so a copy failing
/// partway through a frame it read the header of continues on a held re-offer from the next
/// frame, as a whole read would.
#[kio::test]
async fn a_header_read_continues_past_a_frame_its_copy_cut() {
	let producer = received_producer(Info::timed());
	let at = |millis| Timestamp::from_millis(millis).unwrap();
	let Ok(Received::Group(mut first)) = producer.create_group_at(group::Info { start: 3 }, 0, 0..0) else {
		panic!("the first copy opens");
	};
	first.write_frame(Frame::new(at(300), &b"a"[..])).unwrap();
	let mut reader = first.consume();
	let handle = first.handle();
	let mut open = first
		.create_frame(frame::Info {
			size: 4,
			timestamp: at(301),
		})
		.unwrap();
	open.write(&b"ab"[..]).unwrap();
	assert_eq!(
		kio::wait(|waiter| reader.poll_next_header(waiter))
			.await
			.unwrap()
			.unwrap()
			.info
			.size,
		1
	);
	assert_eq!(
		kio::wait(|waiter| reader.poll_next_header(waiter))
			.await
			.unwrap()
			.unwrap()
			.info
			.size,
		4
	);

	let Ok(Received::Held(hold)) = producer.create_group_at(group::Info { start: 3 }, 0, 0..0) else {
		panic!("the re-offer waits on the copy still arriving");
	};
	handle.abort(Error::Stream(StreamError::Cancel)).unwrap();
	drop(open);
	let Ok(Received::Group(mut reoffer)) = producer.create_group_at(group::Info { start: 3 }, 0, 0..0) else {
		panic!("the re-offer takes the group");
	};
	drop(hold);
	reoffer.write_frame(Frame::new(at(300), &b"a"[..])).unwrap();
	reoffer.write_frame(Frame::new(at(301), &b"abcd"[..])).unwrap();
	reoffer.write_frame(Frame::new(at(302), &b"c"[..])).unwrap();
	reoffer.finish().unwrap();
	assert_eq!(reader.next_frame().await.unwrap().unwrap().size, 1);
	assert!(reader.next_frame().await.unwrap().is_none());
}

/// A live copy whose frame disagrees with the content a fetched copy of its group holds is
/// refused, whole or streamed, and sets no bar for the group after it.
#[kio::test]
async fn a_conflicting_live_copy_sets_no_bar_for_the_next_group() {
	let at = |millis| Timestamp::from_millis(millis).unwrap();
	for streamed in [false, true] {
		let registry = stats::Registry::new(stats::Config::new());
		let scope = registry
			.tier(stats::Tier::default())
			.session(stats::SessionInfo::new(crate::Path::from_static("root")))
			.ingress(crate::Path::from_static("demo"));
		let producer = received_producer(Info::timed()).with_stats(scope);
		let mut fetched = producer
			.state
			.write()
			.ok()
			.unwrap()
			.insert_group_request(0, group::Bounds { start: 0, end: Some(1) }, None)
			.unwrap()
			.expect("a fresh group");
		fetched.write_frame(Frame::new(at(0), &b"key"[..])).unwrap();
		let _fetched = fetched.finish().unwrap();

		let Ok(Received::Group(mut live)) = producer.create_group_at(group::Info { start: 0 }, 0, 0..0) else {
			panic!("the live copy opens");
		};
		assert!(
			live.handle().content().is_some(),
			"it shares the fetched copy's content"
		);
		let conflict = frame::Info {
			size: 5,
			timestamp: at(90_000),
		};
		match streamed {
			false => {
				live.write_frame(Frame::new(conflict.timestamp, &b"other"[..]))
					.expect_err("frame 0 is `key`");
			}
			true => assert!(live.create_frame(conflict).is_err(), "frame 0 is `key`"),
		}
		let Ok(Received::Group(mut next)) = producer.create_group_at(group::Info { start: 1 }, 0, 0..0) else {
			panic!("the next group opens");
		};
		next.write_frame(Frame::new(at(40), &b"next"[..])).unwrap();
		let regressions = registry
			.snapshot()
			.traffic()
			.into_iter()
			.find(|(_, role, _)| *role == stats::Role::Subscriber)
			.map_or(0, |(_, _, traffic)| traffic.timestamp_regressions);
		assert_eq!(regressions, 0, "streamed: {streamed}");
	}
}

/// A failed copy's end follows its frame reads: it waits out a held re-offer rather than
/// report the failure, so a publisher watching it keeps the stream the re-offer continues.
#[kio::test]
async fn a_failed_copy_finishes_on_its_held_reoffer() {
	let producer = received_producer(Info::timed());
	let at = |millis| Timestamp::from_millis(millis).unwrap();
	let Ok(Received::Group(mut first)) = producer.create_group_at(group::Info { start: 3 }, 0, 0..0) else {
		panic!("the first copy opens");
	};
	first.write_frame(Frame::new(at(300), &b"a"[..])).unwrap();
	let mut reader = first.consume();
	assert_eq!(&reader.read_frame().await.unwrap().unwrap().payload[..], b"a");

	let Ok(Received::Held(hold)) = producer.create_group_at(group::Info { start: 3 }, 0, 0..0) else {
		panic!("the re-offer waits on the copy still arriving");
	};
	first.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
	let waiter = kio::Waiter::noop();
	assert!(reader.poll_finished(&waiter).is_pending(), "waits on the held re-offer");

	let Ok(Received::Group(mut again)) = producer.create_group_at(group::Info { start: 3 }, 0, 0..0) else {
		panic!("the re-offer takes the group");
	};
	drop(hold);
	again.write_frame(Frame::new(at(300), &b"a"[..])).unwrap();
	again.write_frame(Frame::new(at(301), &b"b"[..])).unwrap();
	assert!(reader.poll_finished(&waiter).is_pending(), "the re-offer is still open");
	again.finish().unwrap();
	assert_eq!(reader.finished().await.unwrap(), 1);
	assert_eq!(&reader.read_frame().await.unwrap().unwrap().payload[..], b"b");
}

/// A failed copy's end agrees with its frame reads when the reader still has frames it
/// prefetched from it: a re-offer starting past the reader's frame but not past those
/// continues it, and one starting past both does not.
#[kio::test]
async fn a_failed_copy_finishes_past_its_prefetched_frames() {
	for start in [2, 3] {
		let producer = received_producer(Info::timed());
		let at = |millis| Timestamp::from_millis(millis).unwrap();
		let Ok(Received::Group(mut first)) = producer.create_group_at(group::Info { start: 3 }, 0, 0..0) else {
			panic!("the first copy opens");
		};
		first.write_frame(Frame::new(at(300), &b"a"[..])).unwrap();
		first.write_frame(Frame::new(at(301), &b"b"[..])).unwrap();
		let mut reader = first.consume();
		// Takes frame 1 into its prefetch with frame 0.
		assert_eq!(&reader.read_frame().await.unwrap().unwrap().payload[..], b"a");

		let Ok(Received::Held(hold)) = producer.create_group_at(group::Info { start: 3 }, 0, 0..0) else {
			panic!("the re-offer waits on the copy still arriving");
		};
		first.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
		let waiter = kio::Waiter::noop();
		assert!(reader.poll_finished(&waiter).is_pending(), "{start}: waits on the hold");
		let Ok(Received::Group(mut again)) = producer.create_group_at(group::Info { start: 3 }, start, 0..0) else {
			panic!("the re-offer takes the group");
		};
		drop(hold);
		if start == 3 {
			assert!(reader.finished().await.is_err(), "frame 2 is in no copy");
			assert_eq!(&reader.read_frame().await.unwrap().unwrap().payload[..], b"b");
			assert!(reader.read_frame().await.is_err(), "nor can a read find it");
			continue;
		}
		again.write_frame(Frame::new(at(302), &b"c"[..])).unwrap();
		let res = reader.poll_finished(&waiter);
		assert!(res.is_pending(), "the re-offer is still open: {res:?}");
		// The end check keeps reading the re-offer, so a fetch would not abandon it.
		assert!(
			again.handle().poll_unwanted(&waiter).is_pending(),
			"the re-offer stays wanted"
		);
		again.finish().unwrap();
		// From where the reader stands, with frame 1 still to read.
		assert_eq!(reader.finished().await.unwrap(), 1);
		assert_eq!(&reader.read_frame().await.unwrap().unwrap().payload[..], b"b");
		assert_eq!(&reader.read_frame().await.unwrap().unwrap().payload[..], b"c");
		assert!(reader.read_frame().await.unwrap().is_none());
	}
}

/// A reader whose failed copy's end a re-offer answers past its prefetched frames reached
/// the group's end, so it no longer keeps the track wanted.
#[kio::test]
async fn a_failed_copy_finished_on_a_reoffer_releases_its_demand() {
	let producer = received_producer(Info::timed());
	let mut subscriber = producer.subscribe(None);
	let at = |millis| Timestamp::from_millis(millis).unwrap();
	let Ok(Received::Group(mut first)) = producer.create_group_at(group::Info { start: 3 }, 0, 0..0) else {
		panic!("the first copy opens");
	};
	first.write_frame(Frame::new(at(300), &b"a"[..])).unwrap();
	first.write_frame(Frame::new(at(301), &b"b"[..])).unwrap();
	let mut reader = subscriber.assert_group();
	drop(subscriber);
	// Takes frame 1 into its prefetch with frame 0.
	assert_eq!(&reader.read_frame().await.unwrap().unwrap().payload[..], b"a");

	let Ok(Received::Held(hold)) = producer.create_group_at(group::Info { start: 3 }, 0, 0..0) else {
		panic!("the re-offer waits on the copy still arriving");
	};
	first.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
	let Ok(Received::Group(mut again)) = producer.create_group_at(group::Info { start: 3 }, 2, 0..0) else {
		panic!("the re-offer takes the group");
	};
	drop(hold);
	again.write_frame(Frame::new(at(302), &b"c"[..])).unwrap();
	again.finish().unwrap();
	assert_eq!(producer.demand().wanted_start(), Some(0), "not read to its end yet");
	assert_eq!(reader.finished().await.unwrap(), 1);
	assert_eq!(producer.demand().wanted_start(), None, "the re-offer answered the end");
}

/// A capped reader continues on a copy cut short at the back no earlier than its cap, which
/// holds every frame it still reads.
#[kio::test]
async fn a_capped_reader_continues_on_a_copy_cut_at_its_cap() {
	let producer = received_producer(Info::timed());
	let at = |millis| Timestamp::from_millis(millis).unwrap();
	// Received from frame 1, so a fetch of the group's head can sit beside it.
	let Ok(Received::Group(mut first)) = producer.create_group_at(group::Info { start: 3 }, 1, 0..0) else {
		panic!("the first copy opens");
	};
	first.write_frame(Frame::new(at(301), &b"b"[..])).unwrap();
	let mut reader = first.consume().with_range(..3);
	assert_eq!(&reader.read_frame().await.unwrap().unwrap().payload[..], b"b");

	let mut head = producer
		.state
		.write()
		.ok()
		.unwrap()
		.insert_group_request(3, group::Bounds { start: 0, end: Some(3) }, None)
		.unwrap()
		.expect("a fresh group");
	for (millis, payload) in [(300, b"a"), (301, b"b"), (302, b"c")] {
		head.write_frame(Frame::new(at(millis), &payload[..])).unwrap();
	}
	head.finish().unwrap();
	first.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
	// An uncapped reader needs frames past the head, which no copy holds.
	assert!(reader.clone().with_end(None).read_frame().await.is_err());
	assert_eq!(&reader.read_frame().await.unwrap().unwrap().payload[..], b"c");
	assert!(reader.read_frame().await.unwrap().is_none());
}

/// A reader that raises its cap past a copy's cut before reaching it learns from its end
/// what its frame reads will: the frames past the cut are missing, whether the ones before
/// it are still in the copy or already prefetched.
#[kio::test]
async fn a_raised_cap_before_a_cut_ends_in_its_error() {
	let producer = received_producer(Info::timed());
	let at = |millis| Timestamp::from_millis(millis).unwrap();
	let mut head = producer
		.state
		.write()
		.ok()
		.unwrap()
		.insert_group_request(3, group::Bounds { start: 0, end: Some(3) }, None)
		.unwrap()
		.expect("a fresh group");
	let mut reader = head.consume().with_range(..3);
	for (millis, payload) in [(300, b"a"), (301, b"b"), (302, b"c")] {
		head.write_frame(Frame::new(at(millis), &payload[..])).unwrap();
	}
	head.finish().unwrap();
	// Takes frames 1 and 2 into its prefetch with frame 0.
	assert_eq!(&reader.read_frame().await.unwrap().unwrap().payload[..], b"a");
	let mut reader = reader.with_end(None);
	// A clone shares the cursor but not the prefetch, so frames 1 and 2 are the copy's.
	let mut unfetched = reader.clone();
	let res = unfetched.finished().await;
	assert!(res.is_err(), "frame 3 is in no copy: {res:?}");
	let res = reader.finished().await;
	assert!(res.is_err(), "nor past the prefetch: {res:?}");
	for payload in [b"b", b"c"] {
		assert_eq!(&reader.read_frame().await.unwrap().unwrap().payload[..], payload);
	}
	assert!(reader.read_frame().await.is_err(), "the reads agree");
}

/// A reader that skipped ahead of the frames its copy committed tore none of them, so it
/// continues on a held re-offer from where it skipped to.
#[kio::test]
async fn a_skipped_reader_continues_on_a_held_reoffer() {
	for chunked in [false, true] {
		let producer = received_producer(Info::timed());
		let at = |millis| Timestamp::from_millis(millis).unwrap();
		let Ok(Received::Group(mut first)) = producer.create_group_at(group::Info { start: 3 }, 0, 0..0) else {
			panic!("the first copy opens");
		};
		let mut reader = first.consume();
		if chunked {
			// Frame 0 streams to the reader while still being written, then commits.
			let mut frame = first
				.create_frame(frame::Info {
					size: 1,
					timestamp: at(300),
				})
				.unwrap();
			let mut part = reader.next_frame().await.unwrap().expect("frame 0 streams");
			frame.write(&b"a"[..]).unwrap();
			assert_eq!(&part.read_chunk().await.unwrap().unwrap()[..], b"a");
			first = frame.finish().unwrap();
		} else {
			first.write_frame(Frame::new(at(300), &b"a"[..])).unwrap();
			assert_eq!(&reader.read_frame().await.unwrap().unwrap().payload[..], b"a");
		}
		reader.skip_to(3);

		let Ok(Received::Held(hold)) = producer.create_group_at(group::Info { start: 3 }, 0, 0..0) else {
			panic!("the re-offer waits on the copy still arriving");
		};
		first.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
		let waiter = kio::Waiter::noop();
		assert!(
			reader.poll_read_frame(&waiter).is_pending(),
			"waits on the held re-offer"
		);
		let Ok(Received::Group(mut again)) = producer.create_group_at(group::Info { start: 3 }, 0, 0..0) else {
			panic!("the re-offer takes the group");
		};
		drop(hold);
		for (millis, payload) in [(300, b"a"), (301, b"b"), (302, b"c"), (303, b"d")] {
			again.write_frame(Frame::new(at(millis), &payload[..])).unwrap();
		}
		again.finish().unwrap();
		assert_eq!(
			&reader.read_frame().await.unwrap().unwrap().payload[..],
			b"d",
			"chunked: {chunked}"
		);
		assert!(reader.read_frame().await.unwrap().is_none());
	}
}

/// A reader waiting out a held re-offer is stalled, so its budget still gives up on it.
#[kio::test]
async fn waiting_on_a_held_reoffer_expires() {
	for finished in [false, true] {
		let producer = received_producer(Info::timed());
		let mut subscriber = producer.subscribe(Subscription::default().with_max(Duration::from_millis(500)));
		let at = |millis| Timestamp::from_millis(millis).unwrap();
		let Ok(Received::Group(mut first)) = producer.create_group_at(group::Info { start: 3 }, 0, 0..0) else {
			panic!("the first copy opens");
		};
		first.write_frame(Frame::new(at(0), &b"a"[..])).unwrap();
		let mut reader = subscriber.recv_group().await.unwrap().expect("group 3");
		assert_eq!(&reader.read_frame().await.unwrap().unwrap().payload[..], b"a");

		let Ok(Received::Held(_hold)) = producer.create_group_at(group::Info { start: 3 }, 0, 0..0) else {
			panic!("the re-offer waits on the copy still arriving");
		};
		first.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
		let waiter = kio::Waiter::noop();
		assert!(reader.poll_read_frame(&waiter).is_pending(), "{finished}");

		// Group 4 bounds group 3's reach at 1s, and group 5 puts the edge a second past it.
		let mut later = Vec::new();
		for (start, millis) in [(4, 1000), (5, 2000)] {
			let Ok(Received::Group(mut next)) = producer.create_group_at(group::Info { start }, 0, 0..0) else {
				panic!("group {start} opens");
			};
			next.write_frame(Frame::new(at(millis), &b"x"[..])).unwrap();
			later.push(next);
		}
		let res = match finished {
			true => reader.finished().await.map(|_| ()),
			false => reader.read_frame().await.map(|_| ()),
		};
		assert!(
			matches!(res, Err(Error::Stream(StreamError::Old))),
			"{finished}: {res:?}"
		);
	}
}

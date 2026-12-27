//! Where a live join starts, against the cache and the feed's answer.

use super::*;

/// A live join starts at the oldest group still within its max age of the newest frame, and
/// plays through to live.
#[test]
fn a_live_join_reaches_back_by_its_max_age() {
	let mut producer = half_second_groups();
	let mut reader = producer.subscribe(within(Duration::from_secs(2), None));
	assert_eq!(
		ready_groups(&mut reader),
		vec![5000, 4500, 4000, 3500, 3000],
		"four groups back"
	);
	assert_eq!(append_half_second(&mut producer), 5500);
	assert_eq!(ready_groups(&mut reader), vec![5500], "no gap to live");

	// Measured from the newest frame, not the latest group's start.
	let producer = half_second_groups();
	let mut group = producer.create_empty(group::Info { start: 5500 }).unwrap();
	group
		.write_frame(Frame::new(Timestamp::from_millis(5900).unwrap(), &b"x"[..]))
		.unwrap();
	let mut reader = producer.subscribe(within(Duration::from_secs(2), None));
	assert_eq!(ready_groups(&mut reader), vec![5500, 5000, 4500, 4000, 3500]);
}

/// A live join with a zero max age joins at the latest group, one with none at the oldest, as a
/// range with no start and one from time 0 do. `min` changes none of it.
#[test]
fn a_live_join_starts_by_its_max_age_alone() {
	let producer = half_second_groups();
	let all: Vec<u64> = (0..=10).rev().map(|half| half * 500).collect();
	for min in [None, Some(Duration::ZERO), Some(Duration::from_secs(1))] {
		let reach = |max| {
			let join = Range::from(Start::Live { min, max });
			ready_groups(&mut producer.subscribe(Subscription::default().with_ranges([join])))
		};
		assert_eq!(reach(Some(Duration::ZERO)), vec![5000], "{min:?}");
		assert_eq!(reach(Some(Duration::from_secs(1))), vec![5000, 4500, 4000], "{min:?}");
		assert_eq!(reach(None), all, "{min:?}");
	}
	for start in [Start::Oldest, Start::Time(0)] {
		let mut reader = producer.subscribe(Subscription::default().with_ranges([Range::from(start)]));
		assert_eq!(ready_groups(&mut reader), all, "{start:?}");
	}
}

/// A join's end bounds which groups it delivers, not what ages them: its max age is still
/// measured from the live edge, while a range starting at a time never expires under it.
#[test]
fn a_live_join_ends_where_its_range_says() {
	let producer = half_second_groups();
	let reach = |start, end| {
		let range = Range {
			start,
			end,
			..Default::default()
		};
		ready_groups(&mut producer.subscribe(Subscription::default().with_ranges([range])))
	};
	let live = Start::live(Some(Duration::from_secs(1)));
	assert_eq!(reach(Start::Time(1000), Some(2000)), vec![2000, 1500, 1000]);
	assert_eq!(reach(Start::Time(4500), None), vec![5000, 4500]);
	assert_eq!(reach(live, Some(4000)), vec![4000], "1 s behind the edge at 5000");
	assert_eq!(reach(live, Some(500)), Vec::<u64>::new());
	// Position and unbounded-start history likewise only end there.
	assert_eq!(reach(Start::Oldest, Some(1000)), vec![1000, 500, 0]);
	// The latest group is past the end.
	assert_eq!(reach(Start::LATEST, Some(1000)), Vec::<u64>::new());
}

/// A scale-less track has no media time, so a join reaches back by arrival on this hop's
/// clock, as expiry measures it.
#[test]
fn a_scale_less_join_reaches_back_by_arrival() {
	let producer = track_producer("test", None);
	// Group N arrives N seconds in, and the join comes at 5 s.
	for key in 0..5 {
		framed(&producer, key, 1).finish().unwrap();
		elapse(&producer, Duration::from_secs(1));
	}
	let mut reader = producer.subscribe(within(Duration::from_millis(2500), None));
	assert_eq!(ready_groups(&mut reader), vec![4, 3, 2]);
	let mut far = producer.subscribe(within(Duration::from_secs(10), None));
	assert_eq!(ready_groups(&mut far), vec![4, 3, 2, 1, 0]);
	framed(&producer, 5, 1).finish().unwrap();
	assert_eq!(ready_groups(&mut reader), vec![5]);
}

/// A copy whose wire keys groups by sequence measures the reach back by where each group's
/// first frame presented, not by its key.
#[test]
fn a_sequence_keyed_copy_reaches_back_by_first_frames() {
	let producer = track_producer("test", Info::timed());
	producer.received();
	producer.starts_at_keys();
	for key in 0..10 {
		let mut group = producer.create_empty(group::Info { start: key }).unwrap();
		group
			.write_frame(Frame::new(Timestamp::from_millis(key * 500).unwrap(), &b"x"[..]))
			.unwrap();
		group.finish().unwrap();
	}
	let mut reader = producer.subscribe(within(Duration::from_secs(2), None));
	assert_eq!(ready_groups(&mut reader), vec![9, 8, 7, 6, 5]);
	let mut far = producer.subscribe(within(Duration::from_secs(60), None));
	assert_eq!(ready_groups(&mut far), (0..10).rev().collect::<Vec<_>>());
}

/// A join reaches back past a group the publisher gave up to the ones below still within its
/// max age.
#[test]
fn a_live_join_reaches_back_past_an_aborted_group() {
	let mut producer = track_producer("test", Info::timed());
	for _ in (0..=2500).step_by(500) {
		append_half_second(&mut producer);
	}
	let aborted = producer.create_empty(group::Info { start: 3000 }).unwrap();
	aborted.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
	let mut group = producer.create_empty(group::Info { start: 3500 }).unwrap();
	group
		.write_frame(Frame::new(Timestamp::from_millis(3500).unwrap(), &b"x"[..]))
		.unwrap();
	group.finish().unwrap();
	for _ in (4000..=5000).step_by(500) {
		append_half_second(&mut producer);
	}
	let mut reader = producer.subscribe(within(Duration::from_secs(2), None));
	assert_eq!(ready_groups(&mut reader).last(), Some(&2500));
}

/// A newest group given up does not move the live edge: the join measures from the content
/// still held, so it keeps the buffering prefix.
#[test]
fn a_live_join_measures_from_groups_still_held() {
	let producer = half_second_groups();
	let aborted = producer.create_empty(group::Info { start: 10_000 }).unwrap();
	aborted.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
	let mut reader = producer.subscribe(within(Duration::from_secs(2), None));
	assert_eq!(ready_groups(&mut reader).last(), Some(&3000));
}

/// A live join that has not started yet reaches back by the max age an update replaced it
/// with.
#[test]
fn an_update_reaches_a_join_not_yet_started() {
	let mut producer = track_producer("test", Info::timed());
	let mut reader = producer.subscribe(as_session(within(Duration::from_secs(1), None)));
	assert_eq!(ready_groups(&mut reader), Vec::<u64>::new());
	reader.update(within(Duration::from_secs(2), None)).unwrap();
	for _ in (0..=5000).step_by(500) {
		append_half_second(&mut producer);
	}
	assert_eq!(ready_groups(&mut reader), vec![5000, 4500, 4000, 3500, 3000]);
}

/// A live join taken while the copy is idle starts at the live feed's latest group once
/// the route answers, not at the newest one an ended feed left.
#[test]
fn a_live_join_on_an_idle_copy_starts_at_the_live_feed() {
	let mut producer = idle_copy();
	let mut reader = producer.subscribe(live_join());
	assert_eq!(ready_groups(&mut reader), Vec::<u64>::new(), "the copy is idle");
	assert_eq!(reader.floor(), None, "the start waits for the live feed");

	producer.set_live(Some(Position::group(4)), Some(false), None).unwrap();
	framed(&producer, 4, 1).finish().unwrap();
	assert_eq!(ready_groups(&mut reader), vec![4]);
}

/// A live join waits past groups the route resends below its answer: the feed goes live,
/// and the start resolves, only once the answer shows.
#[test]
fn a_live_join_on_an_idle_copy_waits_for_the_answer_to_show() {
	let mut producer = idle_copy();
	let mut reader = producer.subscribe(live_join());
	producer.set_live(Some(Position::group(5)), Some(false), None).unwrap();
	framed(&producer, 4, 1).finish().unwrap();
	assert_eq!(ready_groups(&mut reader), Vec::<u64>::new(), "the answer has not shown");

	framed(&producer, 5, 1).finish().unwrap();
	assert_eq!(ready_groups(&mut reader), vec![5]);
}

/// A route answer behind what an idle copy cached, with no Largest or one before the
/// newest position the copy holds, is malformed, and the copy's cache is dropped.
#[test]
fn an_answer_behind_an_idle_copys_cache_is_malformed() {
	let behind = [None, Some(Position::group(2)), Some(Position { group: 3, frame: 0 })];
	let current = [Some(Position { group: 3, frame: 1 }), Some(Position::group(4))];
	for (largest, ok) in behind
		.map(|largest| (largest, false))
		.into_iter()
		.chain(current.map(|largest| (largest, true)))
	{
		let mut producer = track_producer("test", None);
		framed(&producer, 2, 1).finish().unwrap();
		framed(&producer, 3, 2).finish().unwrap();
		producer.set_idle();
		let mut reader = producer.subscribe(replay());

		let answered = producer.set_live(largest, Some(false), None);
		assert_eq!(answered.is_ok(), ok, "{largest:?}");
		if let Err(err) = answered {
			assert!(matches!(err, Error::MalformedTrack), "{largest:?}");
			// The session fails the copy, and its readers get the error, not the cache.
			producer.abort(err).unwrap();
			let noop = kio::Waiter::noop();
			assert!(
				matches!(reader.poll_recv_group(&noop), Poll::Ready(Err(Error::MalformedTrack))),
				"{largest:?}"
			);
		}
	}

	let mut producer = idle_copy();
	assert!(matches!(
		producer.set_live_ahead(Some(Position::group(2)), Some(false), None),
		Err(Error::MalformedTrack)
	));

	// Largest names the newest object, which an empty newest group does not hold.
	for (largest, ok) in [(Some(Position::group(2)), true), (None, false)] {
		let mut producer = track_producer("test", None);
		framed(&producer, 2, 1).finish().unwrap();
		framed(&producer, 3, 0).finish().unwrap();
		producer.set_idle();
		assert_eq!(producer.set_live(largest, Some(false), None).is_ok(), ok, "{largest:?}");
	}
}

/// The answer is judged against what the ended feed left, not the next feed's groups
/// that land before it: a group in flight at idle is sent again, past the answer.
#[test]
fn an_idle_copy_judges_its_answer_against_the_ended_feed() {
	let mut producer = track_producer("test", None);
	framed(&producer, 2, 1).finish().unwrap();
	let _open = framed(&producer, 3, 1);
	producer.set_idle();

	let resent = framed(&producer, 3, 3);
	producer
		.set_live(Some(Position { group: 3, frame: 0 }), Some(false), None)
		.unwrap();
	drop(resent);
}

/// Largest names a moq-transport object by its ID, which a sparse group's frame count
/// does not give.
#[cfg(feature = "async")]
#[test]
fn an_idle_copy_judges_a_sparse_group_by_object_id() {
	let wire = group::Wire {
		sparse: true,
		first_object: true,
		first_id: 0,
		extensions: false,
		has_end: false,
		hole: None,
		last: None,
	};
	for (object, ok) in [(50, false), (100, true)] {
		let mut producer = track_producer("test", None);
		let mut group = producer.create_empty(group::Info { start: 2 }).unwrap();
		group.set_wire(wire.clone()).unwrap();
		for id in [0, 100] {
			let mut frame = group
				.create_object(frame::Header {
					info: frame::Info {
						size: 1,
						timestamp: Timestamp::unscaled(2),
					},
					fields: Some(Arc::new(super::super::super::object::Fields {
						id,
						properties: Default::default(),
					})),
					inflated: None,
				})
				.unwrap();
			frame.write(&b"x"[..]).unwrap();
			group = frame.finish().unwrap();
		}
		group.finish().unwrap();
		producer.set_idle();
		let answered = producer.set_live(
			Some(Position {
				group: 2,
				frame: object,
			}),
			// An Object ID, which the cache does not record.
			None,
			None,
		);
		// Judged in Object IDs, but the largest stays at what the cache holds.
		if ok {
			let held = Position { group: 2, frame: 1 };
			assert_eq!(producer.subscribe(replay()).largest().now_or_never(), Some(Some(held)));
		}
		assert_eq!(answered.is_ok(), ok, "object {object}");
	}
}

/// A timed copy held from mid-group whose timestamp Object IDs skip the ticks between frames
/// is not sparse on any draft: its IDs are the ones its timestamps derive.
#[cfg(feature = "async")]
#[test]
fn a_mid_group_timed_copy_is_not_sparse_when_its_ids_skip() {
	for version in [
		crate::ietf::Version::Draft18,
		crate::ietf::Version::Draft20,
		crate::ietf::Version::Draft22,
		crate::ietf::Version::Draft23,
	] {
		let mut info = Info::timed().with_max_age(None);
		info.properties = Some(Arc::new(crate::model::object::TrackProperties {
			version,
			values: Vec::new(),
		}));
		let producer = track_producer("test", info);
		let mut group = producer.create_empty(group::Info { start: 0 }).unwrap();
		group.start_at(3).unwrap();
		group
			.set_wire(group::Wire {
				sparse: false,
				first_object: false,
				first_id: 3,
				extensions: true,
				has_end: false,
				hole: None,
				last: None,
			})
			.unwrap();
		for id in [3, 9] {
			let mut frame = group
				.create_object(frame::Header {
					info: frame::Info {
						size: 1,
						timestamp: Timestamp::from_millis(id).unwrap(),
					},
					fields: Some(Arc::new(super::super::super::object::Fields {
						id,
						properties: Default::default(),
					})),
					inflated: None,
				})
				.unwrap();
			frame.write(&b"x"[..]).unwrap();
			group = frame.finish().unwrap();
		}
		assert!(!group.wire().unwrap().sparse, "{version:?}");
	}
}

/// Largest never counts the END_OF_GROUP a publisher sends past a group's last object, so
/// the answer to a group the copy holds with its terminal object is the object before it.
#[cfg(feature = "async")]
#[test]
fn an_idle_copy_judges_its_answer_below_a_terminal_object() {
	let wire = group::Wire {
		sparse: false,
		first_object: true,
		first_id: 0,
		extensions: false,
		has_end: true,
		hole: None,
		last: None,
	};
	// A group of `objects` objects 0.., then its END_OF_GROUP, offered each answer.
	for (objects, object, ok) in [(1, 0, true), (1, 1, true), (2, 0, false), (2, 1, true)] {
		let mut producer = track_producer("test", None);
		let mut group = producer.create_empty(group::Info { start: 2 }).unwrap();
		group.set_wire(wire.clone()).unwrap();
		for id in 0..objects {
			let mut frame = group
				.create_object(frame::Header {
					info: frame::Info {
						size: 1,
						timestamp: Timestamp::unscaled(2),
					},
					fields: Some(Arc::new(super::super::super::object::Fields {
						id,
						properties: Default::default(),
					})),
					inflated: None,
				})
				.unwrap();
			frame.write(&b"x"[..]).unwrap();
			group = frame.finish().unwrap();
		}
		group
			.set_end_object(super::super::super::object::Fields {
				id: objects,
				properties: Default::default(),
			})
			.unwrap();
		group.finish().unwrap();
		producer.set_idle();
		let answered = producer.set_live(
			Some(Position {
				group: 2,
				frame: object,
			}),
			None,
			None,
		);
		assert_eq!(answered.is_ok(), ok, "{objects} objects, answer {object}");
	}
}

/// A group standing in for a missing Largest says nothing of how far the route's feed
/// reaches, so one below the cache does not judge it.
#[test]
fn a_first_group_below_an_idle_copys_cache_is_not_judged() {
	let mut producer = idle_copy();
	let mut reader = producer.subscribe(replay());
	producer.set_live_from(Position::group(0), None);
	assert_eq!(ready_groups(&mut reader), vec![3, 2, 1, 0]);
}

/// An end the idle copy has not reached does not make its cache the whole track: until
/// the route answers, it serves nothing and places no live join.
#[test]
fn an_idle_copy_with_a_future_end_waits_for_the_live_feed() {
	let mut producer = idle_copy();
	producer.finish_at(Position::group(10)).unwrap();
	let mut live = producer.subscribe(live_join());
	let mut oldest = producer.subscribe(replay());
	assert_eq!(ready_groups(&mut live), Vec::<u64>::new(), "the copy is idle");
	assert_eq!(live.floor(), None, "the start waits for the live feed");
	assert_eq!(ready_groups(&mut oldest), Vec::<u64>::new(), "the copy is idle");

	producer.set_live(Some(Position::group(4)), Some(false), None).unwrap();
	framed(&producer, 4, 1).finish().unwrap();
	assert_eq!(ready_groups(&mut live), vec![4]);
	assert_eq!(ready_groups(&mut oldest), vec![4, 3, 2, 1, 0]);
}

/// An idle copy that ends without going live makes its cache the whole track, so a live
/// join that waited starts at its newest group, not where the earlier feed began.
#[test]
fn a_live_join_on_an_idle_copy_that_ends_starts_at_its_newest_group() {
	let producer = idle_copy();
	let mut reader = producer.subscribe(live_join());
	assert_eq!(ready_groups(&mut reader), Vec::<u64>::new(), "the copy is idle");

	let _producer = producer.finish().unwrap();
	assert_eq!(ready_groups(&mut reader), vec![3]);
}

/// A live join's answer places a reader's live join where it says the feed is, even once
/// a newer group lands before the one it named.
#[test]
fn a_live_join_starts_at_the_answered_edge() {
	let producer = track_producer("test", Info::default());
	for key in [2, 3] {
		framed(&producer, key, 1).finish().unwrap();
	}
	producer.report_edge(4);
	let mut reader = producer.subscribe(live_join());
	framed(&producer, 5, 1).finish().unwrap();
	assert_eq!(ready_groups(&mut reader), vec![5]);
	assert_eq!(reader.floor(), Some(4), "the answer places the start");
}

/// A join already placed, as a route switch asks a new copy for one, settles nothing for
/// a live join beside it still waiting on its upstream's answer: where delivery starts
/// waits on that answer, since a publisher starting before it names no start for the
/// join, for good.
#[test]
#[cfg(feature = "async")]
fn a_placed_join_waits_on_an_unanswered_one_to_start() {
	let join = Range::from(Start::live(Some(Duration::from_secs(1))));
	let mut both = Subscription::default().with_ranges([join, join]);
	both.placed = [(1, 0)].into();
	let producer = track_producer("test", Info::default());
	producer.received();
	producer.anchored();
	producer.await_edge();
	let mut group = producer.create_empty(group::Info { start: 0 }).unwrap();
	group
		.write_frame(Frame::new(Timestamp::unscaled(0), &b"x"[..]))
		.unwrap();
	group.finish().unwrap();
	let mut reader = producer.subscribe(both);
	let starts = |reader: &mut Subscriber| -> Vec<Option<u64>> {
		reader
			.resolved_keys([0, 1])
			.into_iter()
			.map(|resolved| resolved.map(|resolved| resolved.start))
			.collect()
	};
	assert_eq!(starts(&mut reader), vec![None, Some(0)]);
	assert!(
		reader.poll_start(&kio::Waiter::noop()).is_pending(),
		"waits on the answer"
	);

	producer.report_oldest(Some(crate::track::Oldest {
		group: 0,
		through: None,
	}));
	assert!(reader.poll_start(&kio::Waiter::noop()).is_ready());
	assert_eq!(starts(&mut reader), vec![Some(0), Some(0)]);
}

/// A lite-07 copy whose end was declared before any answer, once every group below it
/// arrived, places a join at the oldest group held, even while the last group still fills: no
/// answer comes, and its read ends with the feed.
#[test]
#[cfg(feature = "async")]
fn a_complete_received_copy_places_a_join_past_every_group() {
	let past = Subscription::default().with_ranges([Range::from(Start::live(Some(Duration::from_secs(1))))]);
	let mut producer = track_producer("test", Info::default());
	producer.received();
	producer.anchored();
	producer.await_edge();
	let mut reader = producer.subscribe(past);
	let start = Timestamp::unscaled(0);
	let mut group = producer.create_empty(group::Info { start: 0 }).unwrap();
	group.write_frame(Frame::new(start, &b"x"[..])).unwrap();
	producer.finish_at(Position::group(1)).unwrap();
	assert_eq!(drain_groups(&mut reader), vec![0]);
	group.finish().unwrap();
}

/// A bounded history subscription can settle without ever asking for the final group.
#[test]
#[cfg(feature = "async")]
fn a_live_reader_fills_the_tail_beyond_a_settled_history_read() {
	let info = Info::timed();
	let mut producer = track_producer("test", info.clone());
	producer.received();
	producer.anchored();
	producer.proven();
	producer.await_edge();
	let requests = producer.requests();
	producer.set_idle();
	producer
		.set_live_ahead(Some(Position::group(407)), Some(true), Some(0))
		.unwrap();
	producer.skip_groups(0..407);
	producer.finish_at(Position::group(408)).unwrap();
	producer.finish_shared().unwrap();

	let mut reader = producer.subscribe(Subscription::default().with_max(Duration::from_secs(60)));
	let noop = kio::Waiter::noop();
	assert!(reader.poll_recv_group(&noop).is_pending());
	let Poll::Ready(Ok(fill)) = requests.poll_requested_fill_group(&noop) else {
		panic!("no fill for the missing tail");
	};
	assert_eq!(fill.key(), 407);
	fill.accept(info).unwrap().unwrap().finish().unwrap();
	assert_eq!(drain_groups(&mut reader), [407]);
	assert!(matches!(reader.poll_recv_group(&noop), Poll::Ready(Ok(None))));
}

/// A lite-07 copy's end alone leaves a waiting join to its upstream's answer, which may come
/// as late as the end: the read neither ends nor places it from the cache. Its settled end
/// can land on another thread between a read settling its window and walking the track: the
/// join then places at the group the walk passed, rather than the read ending without it.
#[test]
#[cfg(feature = "async")]
fn a_read_finding_the_end_places_its_waiting_join_first() {
	for ordered in [false, true] {
		let mut producer = track_producer("test", Info::default());
		producer.received();
		producer.anchored();
		producer.proven();
		producer.await_edge();
		let mut reader = producer
			.subscribe(Subscription::default().with_ranges([Range::from(Start::live(Some(Duration::from_secs(1))))]));
		let mut group = producer.create_empty(group::Info { start: 0 }).unwrap();
		group
			.write_frame(Frame::new(Timestamp::unscaled(0), &b"x"[..]))
			.unwrap();
		group.finish().unwrap();
		assert_eq!(drain_groups(&mut reader), Vec::<u64>::new(), "waits on its upstream");
		producer.finish_at(Position::group(1)).unwrap();
		assert_eq!(
			drain_groups(&mut reader),
			Vec::<u64>::new(),
			"the end alone waits on it"
		);

		let Inner::Plain(cursor) = &mut reader.inner else {
			unreachable!("a plain track");
		};
		let noop = kio::Waiter::noop();
		cursor.sync();
		producer.finish_shared().unwrap();
		let Poll::Ready(Ok(mut drift)) = cursor.poll_drift(&cursor.servable(), &noop) else {
			panic!("a drift");
		};
		let walked = match ordered {
			true => cursor.poll_next_with(
				cursor.next_key.max(cursor.floor()),
				&mut drift,
				&mut Scan::next(true),
				&noop,
			),
			false => cursor.poll_recv_with(&mut drift, Pick::Next, &noop),
		};
		let Poll::Ready(Ok(Walked::Again)) = walked else {
			panic!("ordered={ordered}: the read ended without the group");
		};
		let peeked = match ordered {
			true => cursor.poll_peek_next(&mut Scan::next(true), &noop),
			false => cursor.poll_peek_recv(Pick::Next, &noop),
		};
		let Poll::Ready(Ok(Some(peeked))) = peeked else {
			panic!("ordered={ordered}: the read started over without the group");
		};
		assert_eq!(peeked.group.start, 0, "ordered={ordered}");
	}
}

/// A probe whose last sync places a waiting join, its end landing while the probe ran,
/// says so: the read probes again under the placed window, so a fill asks for the evicted
/// group the join covers rather than the read ending without it.
#[test]
#[cfg(feature = "async")]
fn a_join_placed_as_probing_ends_asks_for_what_it_covers() {
	for ordered in [false, true] {
		let mut producer = track_producer("test", Info::default());
		producer.received();
		producer.anchored();
		producer.proven();
		producer.await_edge();
		let requests = producer.requests();
		let mut reader = producer
			.subscribe(Subscription::default().with_ranges([Range::from(Start::live(Some(Duration::from_secs(1))))]));
		let mut group = producer.create_empty(group::Info { start: 0 }).unwrap();
		group
			.write_frame(Frame::new(Timestamp::unscaled(0), &b"x"[..]))
			.unwrap();
		group.finish().unwrap();
		assert_eq!(drain_groups(&mut reader), Vec::<u64>::new(), "waits on its upstream");
		producer.finish_at(Position::group(1)).unwrap();
		assert_eq!(drain_groups(&mut reader), Vec::<u64>::new());
		producer.evict(0);

		let Inner::Plain(cursor) = &mut reader.inner else {
			unreachable!("a plain track");
		};
		let noop = kio::Waiter::noop();
		cursor.sync();
		producer.finish_shared().unwrap();
		let (_, moved) = cursor.probe(cursor.floor(), !ordered, &noop);
		assert!(moved, "ordered={ordered}: the probe's last sync placed the join");
		let peeked = match ordered {
			true => cursor.poll_peek_next(&mut Scan::next(true), &noop),
			false => cursor.poll_peek_recv(Pick::Next, &noop),
		};
		assert!(peeked.is_pending(), "ordered={ordered}: the read waits on the fill");
		let Poll::Ready(Ok(fill)) = requests.poll_requested_fill_group(&noop) else {
			panic!("ordered={ordered}: no fill for the evicted group");
		};
		assert_eq!(fill.key(), 0, "ordered={ordered}");
	}
}

/// An untimed copy whose upstream reports no starts, such as a moq-transport one, places a
/// join at the oldest group held while its feed runs: no answer comes to wait for.
#[test]
#[cfg(feature = "async")]
fn an_unanswered_copy_places_a_join_past_every_group_at_once() {
	let past = Subscription::default().with_ranges([Range::from(Start::live(Some(Duration::from_secs(1))))]);
	let producer = track_producer("test", Info::default());
	producer.received();
	producer.anchored();
	let mut reader = producer.subscribe(past);
	let mut group = producer.create_empty(group::Info { start: 0 }).unwrap();
	group
		.write_frame(Frame::new(Timestamp::unscaled(0), &b"x"[..]))
		.unwrap();
	group.finish().unwrap();
	assert_eq!(drain_groups(&mut reader), vec![0]);
}

/// A lite-07 copy holds only part of the track, so a live join waits for its upstream to say
/// how far back it reaches, reading nothing meanwhile, whatever its max age. The one answer
/// places every join, a later one at once and without asking anything more. Mirrors JS
/// `track: one answer places every live join of a received copy`.
#[test]
#[cfg(feature = "async")]
fn one_answer_places_every_live_join_of_a_received_copy() {
	let join = |max| Subscription::default().with_ranges([Range::from(Start::live(max))]);
	let placed = |subscriber: &mut Subscriber| subscriber.resolved_range(0).map(|resolved| resolved.start);
	let producer = track_producer("test", Info::timed());
	producer.received();
	producer.anchored();
	producer.await_edge();
	write_group(&producer, 9);

	// The group held would place both, but only upstream knows whether it holds older ones.
	let mut narrow = producer.subscribe(join(Some(Duration::from_millis(3))));
	let mut wide = producer.subscribe(join(None));
	assert_eq!((placed(&mut narrow), placed(&mut wide)), (None, None));
	assert_eq!(drain_groups(&mut wide), Vec::<u64>::new(), "reads nothing meanwhile");
	let asked = producer.subscription().unwrap();
	assert_eq!(asked.ranges, join(None).ranges, "one range asks for both");

	producer.report_oldest(Some(crate::track::Oldest {
		group: 4,
		through: None,
	}));
	producer.answer_edge();
	write_group(&producer, 5);
	write_group(&producer, 4);
	assert_eq!((placed(&mut narrow), placed(&mut wide)), (Some(4), Some(4)));
	assert_eq!(drain_groups(&mut narrow), [9, 5], "4 is past its max age");
	assert_eq!(drain_groups(&mut wide), [9, 5, 4]);

	let mut later = producer.subscribe(join(Some(Duration::from_millis(7))));
	assert_eq!(placed(&mut later), Some(4));
	assert_eq!(drain_groups(&mut later), [9, 5, 4]);
	assert_eq!(producer.subscription().unwrap(), asked, "it asks nothing more");

	// With no range reaching back live, nothing says it any more.
	drop((narrow, wide, later));
	producer.report_oldest(None);
	assert_eq!(placed(&mut producer.subscribe(join(None))), None);
}

/// A copy fed the latest group alone says nothing of the ones below it, so a join there starts
/// at once while one reaching back waits. Mirrors JS
/// `track: a join at the latest group needs no answer about older ones`.
#[test]
#[cfg(feature = "async")]
fn a_join_at_the_latest_group_needs_no_answer_about_older_ones() {
	let producer = track_producer("test", Info::timed());
	producer.received();
	producer.anchored();
	producer.await_edge();
	let mut latest = producer.subscribe(Subscription::default().with_ranges([Range::from(Start::LATEST)]));
	write_group(&producer, 9);
	assert_eq!(drain_groups(&mut latest), Vec::<u64>::new(), "9 may not be the latest");
	producer.report_latest(Some(crate::track::Latest { through: None }));
	producer.answer_edge();
	assert_eq!(drain_groups(&mut latest), [9]);
	let mut back = producer.subscribe(within(Duration::from_secs(1), None));
	assert_eq!(drain_groups(&mut back), Vec::<u64>::new());
	producer.report_oldest(Some(crate::track::Oldest {
		group: 9,
		through: None,
	}));
	assert_eq!(drain_groups(&mut back), [9]);
}

/// A copy fed bounded history alone stops hearing of the groups published since, so a join waits for
/// an answer of its own, unless one answered already reaches as far as the join does. Mirrors JS
/// `track: a join waits for the live edge once no answered range follows it`.
#[test]
#[cfg(feature = "async")]
fn a_join_waits_for_the_live_edge_once_no_answered_range_follows_it() {
	use crate::track::Latest;
	let producer = track_producer("test", Info::timed());
	producer.received();
	producer.anchored();
	producer.await_edge();
	let join = |end: Option<u64>| {
		let range = Range::from(Start::LATEST).with_end(end);
		producer.subscribe(Subscription::default().with_ranges([range]))
	};
	write_group(&producer, 5);
	producer.report_latest(Some(Latest { through: None }));
	producer.answer_edge();
	assert_eq!(drain_groups(&mut join(None)), [5]);

	producer.report_latest(None);
	let mut waiting = join(None);
	assert_eq!(
		drain_groups(&mut waiting),
		Vec::<u64>::new(),
		"5 may be long superseded"
	);
	producer.report_latest(Some(Latest { through: Some(7) }));
	assert_eq!(drain_groups(&mut join(Some(7))), [5]);
	assert_eq!(
		drain_groups(&mut waiting),
		Vec::<u64>::new(),
		"it reaches past the answer"
	);
	write_group(&producer, 9);
	producer.report_latest(Some(Latest { through: None }));
	assert_eq!(drain_groups(&mut waiting), [9]);
}

/// Each way a reader waits on its live join, as a poll of it that parks until then.
#[cfg(feature = "async")]
type JoinWait = (&'static str, fn(&mut Subscriber, &kio::Waiter) -> bool);

#[cfg(feature = "async")]
const JOIN_WAITS: [JoinWait; 4] = [
	("group", |reader, waiter| reader.poll_recv_group(waiter).is_pending()),
	("start", |reader, waiter| reader.poll_start(waiter).is_pending()),
	("drop", |reader, waiter| reader.poll_drop(waiter).is_pending()),
	("anchors", |reader, waiter| {
		reader.poll_place_anchors(waiter);
		true
	}),
];

/// A lite-07 copy holding group 9, whose upstream has yet to say how far back it reaches.
#[cfg(feature = "async")]
fn answering_copy() -> Producer {
	let producer = track_producer("test", Info::timed());
	producer.received();
	producer.anchored();
	producer.await_edge();
	write_group(&producer, 9);
	producer
}

/// An upstream saying how far back it reaches wakes a reader waiting on it, however it waits.
#[test]
#[cfg(feature = "async")]
fn an_answer_wakes_a_waiting_joiner() {
	for (name, wait) in JOIN_WAITS {
		let producer = answering_copy();
		let mut joiner = producer.subscribe(within(Duration::from_secs(1), None));
		let (wakes, waiter) = counted();
		assert!(wait(&mut joiner, &waiter), "{name}: waits on its answer");
		producer.report_oldest(Some(crate::track::Oldest {
			group: 9,
			through: None,
		}));
		assert!(wakes.load(Ordering::SeqCst) > 0, "{name}");
		assert_eq!(
			joiner.resolved_range(0).map(|resolved| resolved.start),
			Some(9),
			"{name}"
		);
	}
}

/// A joiner whose upstream never answers wakes when the track ends, finished or dropped.
#[test]
#[cfg(feature = "async")]
fn an_unanswered_joiner_wakes_when_the_track_ends() {
	for (name, wait) in JOIN_WAITS {
		for finished in [true, false] {
			let mut producer = answering_copy();
			let mut joiner = producer.subscribe(within(Duration::from_secs(1), None));
			let (wakes, waiter) = counted();
			assert!(wait(&mut joiner, &waiter), "{name}");
			if finished {
				producer.finish_at(Position::group(10)).unwrap();
			}
			drop(producer);
			assert!(wakes.load(Ordering::SeqCst) > 0, "{name}: finished={finished}");
		}
	}
}

/// A declared end may arrive before the groups below it, so a live join no answer placed waits
/// on. Once the end settles, with the producer still held, it reaches back over what is held
/// rather than waiting forever on an answer that won't come.
/// Mirrors JS `track: a declared end resolves an unanswered live join`.
#[test]
#[cfg(feature = "async")]
fn a_settled_end_resolves_an_unanswered_live_join() {
	let mut producer = track_producer("test", Info::timed());
	producer.received();
	elapse(&producer, Duration::ZERO);
	producer.anchored();
	producer.await_edge();
	write_group(&producer, 1000);
	write_group(&producer, 3000);
	producer.finish_at(Position::group(6001)).unwrap();
	let mut reader = producer.subscribe(Subscription::default().with_ranges([Range::from(Start::live(None))]));
	assert_eq!(
		drain_groups(&mut reader),
		Vec::<u64>::new(),
		"groups below the end are owed"
	);
	write_group(&producer, 4000);
	write_group(&producer, 6000);
	assert_eq!(drain_groups(&mut reader), Vec::<u64>::new(), "the gaps are still owed");
	// The gaps are given up a grace later, with the producer still held: the end settles.
	elapse(&producer, Duration::from_secs(3600));
	assert_eq!(drain_groups(&mut reader), vec![6000, 4000, 3000, 1000]);
}

/// A received lite-07 copy's live joins stay where its upstream's answer placed them once the
/// end is declared, though a group below that end is still owed. Mirrors JS
/// `track: a received copy keeps a join answer past its declared end`.
#[test]
#[cfg(feature = "async")]
fn a_received_copy_keeps_a_join_answer_past_its_declared_end() {
	let mut producer = track_producer("test", Info::timed());
	producer.received();
	producer.anchored();
	producer.await_edge();
	let mut reader = producer.subscribe(within(Duration::from_secs(3), None));
	producer.report_oldest(Some(crate::track::Oldest {
		group: 4000,
		through: None,
	}));
	producer.finish_at(Position::group(7001)).unwrap();
	write_group(&producer, 4000);
	write_group(&producer, 6000);
	let start = reader.resolved_range(0).map(|resolved| resolved.start);
	assert_eq!(start, Some(4000));
	assert_eq!(drain_groups(&mut reader), [6000, 4000]);
}

/// A bounded live join whose upstream's oldest group is past its end delivers nothing, whether
/// the end is declared or not, rather than wait on groups. Mirrors JS
/// `track: a bounded join answered empty delivers nothing past a declared end`.
#[test]
#[cfg(feature = "async")]
fn a_bounded_join_answered_empty_delivers_nothing() {
	for ended in [false, true] {
		let mut producer = track_producer("test", Info::timed());
		producer.received();
		producer.anchored();
		producer.await_edge();
		let mut reader = producer.subscribe(within(Duration::from_secs(1), 500));
		assert!(reader.resolved_range(0).is_none());
		producer.report_oldest(Some(crate::track::Oldest {
			group: 501,
			through: None,
		}));
		if ended {
			// An end past the groups held, still owed the ones between.
			producer.finish_at(Position::group(7001)).unwrap();
		}
		write_group(&producer, 1000);
		assert!(reader.resolved_range(0).is_some());
		assert!(reader.poll_start(&kio::Waiter::noop()).is_ready());
		assert_eq!(drain_groups(&mut reader), Vec::<u64>::new());
	}
}

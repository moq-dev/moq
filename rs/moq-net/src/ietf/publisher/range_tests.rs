use super::*;
use crate::frame::Frame;
use crate::ietf::EndLocation;
use crate::ietf::GroupOrder;

fn subscribe(filter: Filter) -> ietf::Subscribe<'static> {
	ietf::Subscribe {
		new_group: None,
		request_id: RequestId(1),
		track_namespace: crate::Path::from_static("broadcast"),
		track_name: "video".into(),
		subscriber_priority: 128,
		group_order: GroupOrder::Descending,
		filter,
		fill: None,
		properties_wanted: true,
		forward: true,
		rendezvous: false,
		range_filters: false,
		authorization_token: None,
	}
}

/// A live edge of group 100 whose current group has objects 0 through 4.
const EDGE: LiveEdge = LiveEdge {
	latest: Some(100),
	largest: Some(Location { group: 100, object: 4 }),
	next: Some(Location { group: 100, object: 5 }),
	reported: None,
};

/// A start past the live edge is what the subscriber asked for, so it is used as given.
/// Clamping it to the live edge would serve a group outside the requested range.
#[kio::test]
async fn a_future_start_is_not_clamped_to_the_live_edge() {
	let track = track::Producer::new(
		std::sync::Arc::new(crate::broadcast::Info::default()),
		"video",
		crate::track::Info::timed(),
	);
	track.create_empty(group::Info { start: 7 }).unwrap().finish().unwrap();
	track.create_empty(group::Info { start: 8 }).unwrap().finish().unwrap();

	// Next Group against a live edge of 8 asks for 9, which does not exist yet.
	let mut subscriber = track.subscribe(None);
	subscriber.set_range(9..);
	assert!(
		futures_util::poll!(std::pin::pin!(subscriber.recv_group())).is_pending(),
		"a future start must wait for its group rather than serving the live edge"
	);

	// The group it asked for is what it gets once published.
	track.create_empty(group::Info { start: 9 }).unwrap().finish().unwrap();
	let group = subscriber.recv_group().await.unwrap().expect("group 9");
	assert_eq!(group.start, 9);
}

/// An update's range replaces the held one whole, wherever the two lie: one starting past the
/// held end keeps its start, rather than asking the route for everything from the oldest group.
#[test]
fn an_updated_range_replaces_a_disjoint_one() {
	let absolute = |start: u64, end: Option<u64>| Filter::Absolute {
		start: Location {
			group: start,
			object: 0,
		},
		end: end.map(|group| EndLocation { group, object: None }),
	};
	let held = [(4, Some(5)), (4, None)];
	let updates = [
		(0, Some(1)),
		(3, Some(4)),
		(5, Some(9)),
		(6, Some(7)),
		(8, Some(9)),
		(8, None),
	];
	for (from, to) in held {
		for (start, end) in updates {
			let mut subscription = Subscription::default().with_span(Some(from), to.map(|to| to + 1));
			let filter = absolute(start, end);
			filter_range(filter, EDGE)
				.unwrap()
				.request(&mut subscription, filter, EDGE, true, None);
			let expected = track::Range::from(track::Start::Time(start)).with_end(end);
			assert_eq!(
				subscription.ranges,
				[expected],
				"from {from}..={to:?} to {start}..={end:?}"
			);
		}
	}
}

/// An absolute start and end retain their bounds on every draft.
#[test]
fn absolute_filters_keep_their_bounds() {
	let msg = subscribe(Filter::Absolute {
		start: Location { group: 4, object: 0 },
		end: Some(EndLocation { group: 9, object: None }),
	});
	assert_eq!(
		filter_range(msg.filter, EDGE).unwrap(),
		ServeRange {
			start: Some(Location { group: 4, object: 0 }),
			end: Some(EndLocation { group: 9, object: None })
		}
	);
}

/// An absent filter is "no restriction on what is forwarded", not a request for
/// history, so it joins at the live edge.
#[test]
fn an_unfiltered_subscription_stays_live() {
	let msg = subscribe(Filter::Unfiltered);
	assert_eq!(filter_range(msg.filter, EDGE).unwrap(), ServeRange::default());
}

/// An absolute start from group 0 is the request for history the absent filter is not.
#[test]
fn an_absolute_zero_start_includes_history() {
	let msg = subscribe(Filter::Absolute {
		start: Location::default(),
		end: None,
	});
	assert_eq!(
		filter_range(msg.filter, EDGE).unwrap(),
		ServeRange {
			start: Some(Location::default()),
			end: None
		}
	);
}

/// Next Object starts one past the Largest Object, mid-group. Everything below it,
/// including the current group's head, is outside the requested range.
#[test]
fn next_object_starts_past_the_largest_object() {
	let msg = subscribe(Filter::NextObject);
	assert_eq!(
		filter_range(msg.filter, EDGE).unwrap(),
		ServeRange {
			start: Some(Location { group: 100, object: 5 }),
			end: None,
		}
	);
}

/// When the edge cannot be read precisely, Next Object falls back to the next group
/// boundary: never below the true Next Object, so nothing already published is sent.
#[test]
fn next_object_without_a_precise_edge_waits_for_the_next_group() {
	let edge = LiveEdge {
		latest: Some(100),
		largest: None,
		next: Some(Location { group: 101, object: 0 }),
		reported: None,
	};
	let msg = subscribe(Filter::NextObject);
	assert_eq!(
		filter_range(msg.filter, edge).unwrap(),
		ServeRange {
			start: Some(Location { group: 101, object: 0 }),
			end: None,
		}
	);
}

/// `{Largest.Group + 1 - groups, 0}`: one is the current group and zero is the next one.
/// Larger values reach further back, which group arithmetic on keys that are starts can't
/// serve, so they are refused.
#[test]
fn relative_counts_back_from_the_next_group() {
	for (groups, expected) in [(0, 101), (1, 100)] {
		let msg = subscribe(Filter::Relative(groups));
		assert_eq!(
			filter_range(msg.filter, EDGE).unwrap(),
			ServeRange {
				start: Some(Location {
					group: expected,
					object: 0,
				}),
				end: None,
			},
			"{groups} groups back"
		);
	}
	for groups in [2, 5, 500] {
		let msg = subscribe(Filter::Relative(groups));
		assert!(
			matches!(
				filter_range(msg.filter, EDGE),
				Err(Error::Stream(StreamError::NotSupported))
			),
			"{groups} groups back"
		);
		assert!(matches!(
			filter_range(msg.filter, LiveEdge::default()),
			Err(Error::Stream(StreamError::NotSupported))
		));
	}
}

/// Relative counts from `Largest.Group`, which is below the newest group while that
/// group has no objects yet, so a current-group join still reaches the content.
#[test]
fn relative_counts_from_the_largest_group_over_an_empty_newest_group() {
	let edge = LiveEdge {
		latest: Some(1),
		largest: Some(Location { group: 0, object: 2 }),
		next: Some(Location { group: 0, object: 3 }),
		reported: None,
	};
	let msg = subscribe(Filter::Relative(1));
	assert_eq!(
		filter_range(msg.filter, edge).unwrap(),
		ServeRange {
			start: Some(Location { group: 0, object: 0 }),
			end: None,
		}
	);
}

/// Nothing published yet means there is no edge to join at.
#[test]
fn relative_without_an_edge_stays_live() {
	let msg = subscribe(Filter::Relative(1));
	assert_eq!(
		filter_range(msg.filter, LiveEdge::default()).unwrap(),
		ServeRange::default()
	);
}

/// A group created but not yet written has no objects, so the largest sits in an
/// earlier group. Losing it would tell a fill-requesting peer the track is empty, and
/// a floor above the true Next Object would strand a late object of the earlier group
/// between the fill cap and the subscription: a group may keep writing after a newer
/// one exists, so the earlier group is deliberately left unfinished here.
#[test]
fn an_empty_newest_group_walks_back_for_the_largest() {
	let track = track::Producer::new(
		std::sync::Arc::new(crate::broadcast::Info::default()),
		"video",
		crate::track::Info::timed(),
	);
	let mut first = track.create_empty(group::Info { start: 0 }).unwrap();
	for _ in 0..3 {
		first
			.write_frame(Frame::new(
				crate::Timestamp::from_millis(0).unwrap(),
				b"frame".as_slice(),
			))
			.unwrap();
	}
	let _open = track.create_empty(group::Info { start: 1 }).unwrap();

	let edge = live_edge(&track.consume());
	assert_eq!(edge.latest, Some(1));
	assert_eq!(
		edge.largest,
		Some(Location { group: 0, object: 2 }),
		"the largest object is the previous group's last frame"
	);
	assert_eq!(
		edge.next,
		Some(Location { group: 0, object: 3 }),
		"the floor is one past the largest, so a late object of group 0 is not stranded"
	);
}

/// A fill reaching the Largest Object of a group a relay holds with its END_OF_GROUP
/// ends at that status, which is no frame: the objects below it are the whole fill.
#[test]
fn a_fill_through_the_terminal_object_is_complete() {
	let track = track::Producer::new(
		std::sync::Arc::new(crate::broadcast::Info::default()),
		"catalog",
		crate::track::Info::timed(),
	);
	let group = track.create_empty(group::Info { start: 7 }).unwrap();
	group
		.set_wire(group::Wire {
			sparse: false,
			first_object: true,
			first_id: 0,
			extensions: false,
			has_end: true,
			hole: None,
			last: None,
		})
		.unwrap();
	let mut frame = group
		.create_object(crate::frame::Header {
			info: crate::frame::Info {
				size: 1,
				timestamp: crate::Timestamp::from_millis(0).unwrap(),
			},
			fields: Some(std::sync::Arc::new(crate::model::object::Fields {
				id: 0,
				properties: Default::default(),
			})),
			inflated: None,
		})
		.unwrap();
	frame.write(&b"x"[..]).unwrap();
	let group = frame.finish().unwrap();
	group
		.set_end_object(crate::model::object::Fields {
			id: 1,
			properties: Default::default(),
		})
		.unwrap();
	let group = group.finish().unwrap();

	// The frame at object 0 is written, so the writer stands at object 1.
	for (until, ok) in [(Some(1), true), (Some(2), true), (Some(3), true), (None, true)] {
		let mut write =
			FetchGroupWrite::new(group.consume(), 7, GroupSlice { skip: 0, until }, Version::Draft22, 0).unwrap();
		write.index = 1;
		assert_eq!(write.finish().is_ok(), ok, "until {until:?}");
	}

	// Without the terminal object the same cap lost an object.
	let mut bare = track.create_empty(group::Info { start: 8 }).unwrap();
	bare.write_frame(Frame::new(bare.key_time(), &b"x"[..])).unwrap();
	let bare = bare.finish().unwrap();
	let mut write = FetchGroupWrite::new(
		bare.consume(),
		8,
		GroupSlice {
			skip: 0,
			until: Some(2),
		},
		Version::Draft22,
		0,
	)
	.unwrap();
	write.index = 1;
	assert!(matches!(write.finish(), Err(Error::Stream(StreamError::NotFound))));
}

/// Anything received past the upstream's last reported Largest Object outdates it, a
/// later object of its group or a newer group, even once the cache evicted what arrived,
/// so the edge never moves back to the report. A report that lands after a frame past it
/// arrived is stale on arrival.
#[test]
fn received_objects_outdate_the_report_after_eviction() {
	for (key, frames, reported_first) in [(3, 6, true), (3, 6, false), (9, 1, true), (9, 1, false)] {
		let track = track::Producer::new(
			std::sync::Arc::new(crate::broadcast::Info::default()),
			"video",
			crate::track::Info::timed(),
		);
		if reported_first {
			track.report_object(3, 4);
		}
		let mut newer = track.create_empty(group::Info { start: key }).unwrap();
		for _ in 0..frames {
			newer
				.write_frame(Frame::new(
					crate::Timestamp::from_millis(0).unwrap(),
					b"frame".as_slice(),
				))
				.unwrap();
		}
		if !reported_first {
			track.report_object(3, 4);
		}
		newer.handle().abort(Error::Stream(StreamError::Evicted)).unwrap();

		let edge = live_edge(&track.consume());
		assert_eq!(edge.latest, Some(key));
		assert_eq!(edge.largest, None, "group {key}: the stale report is not the largest");
	}
}

/// A moq-lite upstream reports a group's frames before they reach a copy that already opened the
/// group. A SUBSCRIBE_OK snapshotted in between would call the track empty, so it waits for the
/// first object, or for the group to end or be passed. A group the upstream never reported holds
/// up nothing, nor does one this copy has yet to open.
#[kio::test]
async fn a_reported_group_is_waited_for_its_first_object() {
	#[derive(Clone, Copy, Debug)]
	enum Settled {
		Object,
		Finished,
		Aborted,
		Passed,
	}
	let waiter = kio::Waiter::noop();
	for settled in [Settled::Object, Settled::Finished, Settled::Aborted, Settled::Passed] {
		let track = track::Producer::new(
			std::sync::Arc::new(crate::broadcast::Info::default()),
			"video",
			crate::track::Info::timed(),
		);
		let cache = track.consume();
		let write = |group: &mut group::Producer| {
			let time = crate::Timestamp::from_millis(9).unwrap();
			group.write_frame(Frame::new(time, b"frame".as_slice())).unwrap();
		};
		track.report_largest(track::Position { group: 5, frame: 4 }, false);
		assert!(
			poll_first_object(&cache, &waiter).is_ready(),
			"{settled:?}: not held yet"
		);
		let mut group = track.create_empty(group::Info { start: 5 }).unwrap();
		assert_eq!(live_edge(&cache).largest, None);

		assert!(poll_first_object(&cache, &waiter).is_pending(), "{settled:?}");
		let settle = async {
			kio::clock::sleep(std::time::Duration::from_millis(1)).await;
			let mut newer = None;
			match settled {
				Settled::Object => write(&mut group),
				Settled::Finished => drop(group.finish().unwrap()),
				Settled::Aborted => group.handle().abort(Error::Stream(StreamError::Evicted)).unwrap(),
				Settled::Passed => write(newer.insert(track.create_empty(group::Info { start: 9 }).unwrap())),
			}
			newer
		};
		let settling = kio::wait(|waiter| poll_first_object(&cache, waiter));
		let settling = kio::clock::timeout(std::time::Duration::from_millis(10), settling);
		let (woken, _newer) = futures_util::future::join(settling, settle).await;
		assert!(woken.is_ok(), "{settled:?} wakes it");
	}

	let track = track::Producer::new(
		std::sync::Arc::new(crate::broadcast::Info::default()),
		"video",
		crate::track::Info::timed(),
	);
	let _open = track.create_empty(group::Info { start: 5 }).unwrap();
	assert!(
		poll_first_object(&track.consume(), &waiter).is_ready(),
		"nothing reported"
	);
}

/// A relay holding groups of a requested track stages them before committing, so the
/// Largest Location that SUBSCRIBE_OK snapshots as soon as the subscribe resolves always
/// names the replayed group (#5862). Raced on real threads, many times.
#[test]
fn subscribe_ok_reports_a_staged_replay() {
	// Miri repeats this race across scheduler seeds within the Nightly budget.
	let attempts = if cfg!(miri) { 32 } else { 500 };
	for _ in 0..attempts {
		let broadcast = crate::broadcast::Info::new().produce();
		let request = broadcast.reserve_track("video").unwrap();
		let cache = broadcast.consume().track("video").unwrap();
		let snapshot = std::thread::spawn(move || {
			pollster::block_on(async {
				let mut track = cache.subscribe(None).await.unwrap();
				kio::wait(|waiter| track.poll_live(waiter)).await;
				live_edge(&cache).largest
			})
		});
		let staged = request.stage(crate::track::Info::timed());
		for key in 0..3 {
			let mut group = staged.create_empty(group::Info { start: key }).unwrap();
			for _ in 0..2 {
				group
					.write_frame(Frame::new(
						crate::Timestamp::from_millis(key).unwrap(),
						b"frame".as_slice(),
					))
					.unwrap();
			}
			group.finish().unwrap();
		}
		let _track = staged.commit();
		assert_eq!(snapshot.join().unwrap(), Some(Location { group: 2, object: 1 }));
	}
}

/// Group numbering may legally skip keys, so the walk follows the cache's own
/// order rather than decrementing by one.
#[test]
fn the_walkback_crosses_a_gap_in_the_numbering() {
	let track = track::Producer::new(
		std::sync::Arc::new(crate::broadcast::Info::default()),
		"video",
		crate::track::Info::timed(),
	);
	let mut first = track.create_empty(group::Info { start: 0 }).unwrap();
	first
		.write_frame(Frame::new(
			crate::Timestamp::from_millis(0).unwrap(),
			b"frame".as_slice(),
		))
		.unwrap();
	first.finish().unwrap();
	// Key 1 never exists; the newest group is empty.
	let _open = track.create_empty(group::Info { start: 2 }).unwrap();

	let edge = live_edge(&track.consume());
	assert_eq!(edge.latest, Some(2));
	assert_eq!(edge.largest, Some(Location { group: 0, object: 0 }));
	assert_eq!(edge.next, Some(Location { group: 0, object: 1 }));
}

/// A newest group that cannot be read, such as one aborted when an idle copy cancelled
/// it, leaves the last object held before it as the largest, while a subscription still
/// starts past it so nothing is stranded behind its floor.
#[test]
fn an_aborted_newest_group_leaves_the_earlier_largest() {
	let track = track::Producer::new(
		std::sync::Arc::new(crate::broadcast::Info::default()),
		"video",
		crate::track::Info::timed(),
	);
	let mut first = track.create_empty(group::Info { start: 0 }).unwrap();
	for _ in 0..2 {
		first
			.write_frame(Frame::new(
				crate::Timestamp::from_millis(0).unwrap(),
				b"frame".as_slice(),
			))
			.unwrap();
	}
	first.finish().unwrap();
	let mut newest = track.create_empty(group::Info { start: 1 }).unwrap();
	newest
		.write_frame(Frame::new(newest.key_time(), b"frame".as_slice()))
		.unwrap();
	newest.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();

	let edge = live_edge(&track.consume());
	assert_eq!(edge.latest, Some(1));
	assert_eq!(edge.largest, Some(Location { group: 0, object: 1 }));
	assert_eq!(edge.next, Some(Location { group: 2, object: 0 }));
}

/// Both ends carry through, object bounds included, so the boundary groups can be
/// trimmed rather than widened.
#[test]
fn absolute_carries_both_ends() {
	let msg = subscribe(Filter::Absolute {
		start: Location { group: 4, object: 3 },
		end: Some(EndLocation {
			group: 9,
			object: Some(6),
		}),
	});
	assert_eq!(
		filter_range(msg.filter, EDGE).unwrap(),
		ServeRange {
			start: Some(Location { group: 4, object: 3 }),
			end: Some(EndLocation {
				group: 9,
				object: Some(6)
			}),
		}
	);
}

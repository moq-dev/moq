use super::*;
use crate::coding::Encode;
use crate::frame::Frame;
use crate::lite::test_transport::*;
use crate::{Timestamp, broadcast};
use futures_util::FutureExt;

/// Read as a wire publisher does, whose budget still sheds a group its reader fell behind on
/// whatever it holds.
fn session() -> track::Subscription {
	track::Subscription {
		session: true,
		..Default::default()
	}
}

/// The wire's bounds map to the model's whole groups with an exclusive end: a frame
/// bound widens to its group, which `position_group` cuts when serving.
#[test]
fn bounds_convert_to_whole_groups() {
	let group = |group, frame| Some(lite::Anchor::Absolute(track::Position { group, frame }));
	let bounds = |start, end| {
		Bounds::new(
			&[lite::Range {
				start,
				end,
				..lite::Range::OPEN
			}],
			None,
		)
	};

	let whole = bounds(None, group(6, 0));
	assert_eq!(whole.groups().end(), Some(6));
	assert_eq!(whole.frames, Frames::default());

	// Through frame 2 of group 5.
	let capped = bounds(None, group(5, 3));
	assert_eq!(capped.groups().end(), Some(6));
	assert_eq!(capped.frames.end(5), Some(3));

	let started = bounds(group(5, 3), None);
	assert_eq!((started.groups().start(), started.groups().end()), (Some(5), None));
	assert_eq!(started.frames.start(5), 3);

	// Empty partway through group 5 covers no group, rather than all of it.
	let empty = bounds(group(5, 3), group(5, 3));
	assert_eq!(empty.ranges, [crate::track::Range::EMPTY]);
	assert_eq!(empty.frames, Frames::default());

	// An exclusive end at group 0 holds nothing, and one at group 1 holds group 0.
	assert_eq!(bounds(None, group(0, 0)).ranges, [crate::track::Range::EMPTY]);
	let first = bounds(group(0, 0), group(1, 0));
	assert_eq!(
		first.ranges,
		[crate::track::Range {
			start: crate::track::Start::Time(0),
			end: Some(0),
			..Default::default()
		}]
	);

	// A group ID is a start, so a time anchor names one too, timed or not.
	let time = [lite::Range {
		start: Some(lite::Anchor::Time(1_000)),
		end: None,
		..lite::Range::OPEN
	}];
	assert_eq!(
		Bounds::new(&time, None).ranges[0].start,
		crate::track::Start::Time(1_000)
	);
}

/// Every published moq-lite version, and the next.
const VERSIONS: [Version; 7] = [
	Version::Lite01,
	Version::Lite02,
	Version::Lite03,
	Version::Lite04,
	Version::Lite05,
	Version::Lite06,
	Version::Lite07,
];

/// A range from frame `frame` of the reserved group key, placed as a live join when `joined`.
fn reserved_range(frame: u64, joined: bool, end: Option<lite::Anchor>) -> lite::Range {
	let at = track::Position { group: RESERVED, frame };
	lite::Range {
		start: Some(match joined {
			true => lite::Anchor::Joined { at, max: None },
			false => lite::Anchor::Absolute(at),
		}),
		end,
		..lite::Range::OPEN
	}
}

/// No group has the reserved key, so a range placed there is empty and the model never holds the
/// key, while a range with no end still follows the live edge.
#[test]
fn a_range_at_the_reserved_key_is_empty() {
	let ends = [
		None,
		Some(lite::Anchor::Absolute(track::Position {
			group: RESERVED,
			frame: 5,
		})),
		Some(lite::Anchor::Time(RESERVED)),
	];
	for end in ends {
		let range = lite::Range {
			start: Some(lite::Anchor::Time(RESERVED)),
			..reserved_range(0, false, end)
		};
		let bounds = Bounds::new(&[range], None);
		assert_eq!(bounds.ranges, [crate::track::Range::EMPTY], "{end:?}");
		assert_eq!(bounds.open.contains(&0), end.is_none(), "{end:?}");
	}
	for version in VERSIONS {
		for max in [None, Some(Duration::from_secs(1))] {
			let legacy = Bounds::legacy(version, max);
			for (frame, joined) in [(0, false), (3, false), (0, true), (3, true)] {
				for end in ends {
					let bounds = Bounds::new(&[reserved_range(frame, joined, end)], legacy);
					let case = format!("{version} {max:?} {frame} {joined} {end:?}");
					assert_eq!(bounds.ranges, [crate::track::Range::EMPTY], "{case}");
					assert!(bounds.groups().placed.is_empty(), "{case}");
					assert_eq!(bounds.frames, Frames::default(), "{case}");
					assert_eq!(bounds.open.contains(&0), end.is_none(), "{case}");
				}
			}
		}
	}

	// Stopping partway through the reserved group is stopping before it.
	let until = |frame| {
		let end = Some(lite::Anchor::Absolute(track::Position { group: RESERVED, frame }));
		Bounds::new(
			&[lite::Range {
				end,
				..lite::Range::OPEN
			}],
			None,
		)
	};
	assert_eq!(until(5).ranges, until(0).ranges);
	assert_eq!(until(5).frames, Frames::default());
	assert_eq!(until(5).groups().end(), Some(RESERVED));
}

/// A run serving `track` as a SUBSCRIBE for `ranges` on `version` does.
fn run_ranges(
	version: Version,
	session: SinkSession,
	track: &track::Producer,
	ranges: &[lite::Range],
) -> (TrackRun, Writer<crate::transport::boxed::SendStream, Version>, Log) {
	let bounds = Bounds::new(ranges, Bounds::legacy(version, None));
	let (run, writer, log) = lite_run(version, session, track.subscribe(bounds.groups()));
	(
		TrackRun::new(run.ctx, run.track, bounds, 0, (run.steer_tx, run.steerings)),
		writer,
		log,
	)
}

/// A subscription at the reserved key delivers no group and stays open until the track ends, and
/// neither the track's demand nor its other viewer sees it.
#[kio::test]
async fn a_viewer_at_the_reserved_key_waits_for_the_end() {
	for version in VERSIONS {
		let mut track = track_producer("test");
		let mut viewer = track.subscribe(track::Subscription::from(track::Start::Oldest));
		let demand = track.subscription();
		let session = Log::default();
		let (mut run, mut writer, log) = run_ranges(
			version,
			SinkSession::new(session.clone()),
			&track,
			&[reserved_range(0, false, None)],
		);
		run.set_peer_fin();
		assert_eq!(
			track.subscription().map(|sub| (sub.ranges, sub.placed)),
			demand.map(|sub| (sub.ranges, sub.placed)),
			"{version}"
		);

		write_group(&mut track, 1, 1);
		settle_run(&mut run, &mut writer).await;
		write_group(&mut track, 2, 2);
		settle_run(&mut run, &mut writer).await;
		if version.has_ranges() {
			assert!(
				matches!(
					responses(&mut writer, &log).await.as_slice(),
					[lite::SubscribeResponse::Start(lite::SubscribeStart {
						id: 0,
						start: None,
						largest: lite::Edge::Largest(_),
					})]
				),
				"{version}"
			);
		}
		assert!(
			kio::wait(|waiter| run.poll(&mut writer, waiter))
				.now_or_never()
				.is_none(),
			"{version}: open while the track is"
		);

		let _finished = track.finish().unwrap();
		kio::wait(|waiter| run.poll(&mut writer, waiter)).await.unwrap();
		assert_eq!(group_headers(&session, version), [] as [u64; 0], "{version}");
		for key in [2, 1] {
			assert_eq!(viewer.recv_group().await.unwrap().unwrap().start, key, "{version}");
		}
		assert!(viewer.recv_group().await.unwrap().is_none(), "{version}");
	}
}

/// A range at the reserved key has no end, so its answer names the live edge: a copy that does
/// not know it yet waits, whether the SUBSCRIBE carried the range or an update added it, and
/// other ranges are answered and served all the same.
#[kio::test]
async fn lite07_a_range_at_the_reserved_key_is_answered_with_the_edge() {
	let reserved = reserved_range(0, false, None);
	let bounded = lite::Range::span(Some(1), 0, Some(2), None);
	for (carried, added) in [
		(vec![reserved], vec![]),
		(vec![reserved, bounded], vec![]),
		(vec![bounded], vec![reserved]),
	] {
		let case = format!("{} carried", carried.len());
		let mut track = track_producer("test");
		track.received();
		track.await_edge();
		track.set_live(None, None, Some(1)).unwrap();
		write_group(&mut track, 1, 1);
		write_group(&mut track, 2, 2);
		let session = Log::default();
		let (mut run, mut writer, log) =
			run_ranges(Version::Lite07, SinkSession::new(session.clone()), &track, &carried);
		settle_run(&mut run, &mut writer).await;
		let live: Vec<_> = (0..).zip(carried.iter().copied()).collect();
		run.update(lite07_add(&run, &live, live.len() as u64, &added));
		settle_run(&mut run, &mut writer).await;

		let id = u64::from(!added.is_empty());
		let answer = |sent: &[lite::SubscribeResponse]| {
			(sent.iter()).find_map(|msg| match msg {
				lite::SubscribeResponse::Start(start) if start.id == id => Some(start.clone()),
				_ => None,
			})
		};
		let sent = responses(&mut writer, &log).await;
		assert_eq!(answer(&sent), None, "{case}: the edge is unknown");
		assert!(track.subscription().unwrap().feed, "{case}: the edge is asked for");

		track.answer_edge();
		settle_run(&mut run, &mut writer).await;
		let sent = responses(&mut writer, &log).await;
		let start = answer(&sent).expect(&case);
		assert_eq!(start.start, None, "{case}");
		assert!(matches!(start.largest, lite::Edge::Largest(_)), "{case}: {start:?}");
		if carried.len() + added.len() > 1 {
			assert_eq!(group_headers(&session, Version::Lite07), [1, 2], "{case}");
			assert!(starts(&sent).contains(&(1 - id, Some(1))), "{case}: {sent:?}");
		}

		let mut retire = lite07_add(&run, &[], 2, &[]);
		if let lite::Applied::Edit { retired, .. } = &mut retire.ranges {
			*retired = vec![id];
		}
		run.update(retire);
		assert!(!track.subscription().unwrap().feed, "{case}: retired");
	}
}

/// A placed live join starts at its position, frames included, with no lag to place it by,
/// and stays a live join under its max age.
#[test]
fn a_joined_start_is_a_placed_live_join() {
	let max = Some(Duration::from_secs(1));
	let joined = |frame| {
		Bounds::new(
			&[lite::Range {
				start: Some(lite::Anchor::Joined {
					at: track::Position { group: 5, frame },
					max,
				}),
				end: None,
				..lite::Range::OPEN
			}],
			None,
		)
	};
	let placed = joined(3);
	let groups = placed.groups();
	assert_eq!(
		groups.ranges,
		[crate::track::Range::from(crate::track::Start::live(max))]
	);
	assert_eq!(groups.placed, [(0, 5)].into());
	assert_eq!(groups.start(), Some(5));
	assert_eq!(placed.frames.start(5), 3);
	assert_eq!(placed.requested(0..).start(), Some(5));
	// Frame 0 is the whole group.
	assert_eq!(joined(0).frames, Frames::default());
}

/// A wire without ranges means its start as the first group at or after it, which is
/// where a lite-07 Position places its range: never at an earlier group containing it.
#[test]
fn a_legacy_start_is_placed_at_its_group() {
	let start = [lite::Range {
		start: Some(lite::Anchor::Absolute(track::Position { group: 5, frame: 0 })),
		end: None,
		..lite::Range::OPEN
	}];
	let legacy = Bounds::new(&start, Bounds::legacy(Version::Lite06, None));
	let ranged = Bounds::new(&start, None);
	assert_eq!(legacy.ranges, ranged.ranges);
	assert_eq!(legacy.placed, [(0, 5)].into());
	assert_eq!(legacy.placed, ranged.placed);
}

/// Before lite-07, one max age bounds a named start too, so the start is a live join placed
/// there, exactly as lite-07's Joined anchor says it.
#[test]
fn a_legacy_start_with_a_max_age_is_a_placed_join() {
	let at = track::Position { group: 5, frame: 0 };
	let max = Duration::from_secs(2);
	let legacy = Bounds::new(
		&[lite::Range {
			start: Some(lite::Anchor::Absolute(at)),
			end: None,
			..lite::Range::OPEN
		}],
		Bounds::legacy(Version::Lite06, Some(max)),
	);
	let joined = Bounds::new(
		&[lite::Range {
			start: Some(lite::Anchor::Joined { at, max: Some(max) }),
			end: None,
			..lite::Range::OPEN
		}],
		None,
	);
	assert_eq!(legacy.ranges, joined.ranges);
	assert_eq!(legacy.placed, joined.placed);
}

/// A range inside one group keeps both of its bounds there.
#[test]
fn frames_bound_one_group_at_both_ends() {
	let group = |group, frame| Some(lite::Anchor::Absolute(track::Position { group, frame }));
	let inside = Bounds::new(
		&[lite::Range {
			start: group(5, 2),
			end: group(5, 4),
			..lite::Range::OPEN
		}],
		None,
	);
	assert_eq!((inside.frames.start(5), inside.frames.end(5)), (2, Some(4)));
	assert_eq!((inside.frames.start(4), inside.frames.end(6)), (0, None));
}

/// The sweep in `first_frames` keeps exactly the positions a scan of every range per
/// position keeps: those no more than one range covers, as asked or where it was placed, which
/// may be nowhere.
#[test]
fn first_frames_matches_a_scan_of_every_range() {
	use rand::{RngExt, SeedableRng};
	let mut rng = rand::rngs::StdRng::seed_from_u64(0x6672616d6573);
	for _ in 0..2000 {
		let covers: Vec<_> = (0..rng.random_range(0..6))
			.filter_map(|_| {
				let start = rng.random_range(0..8);
				let end = rng.random_bool(0.6).then(|| rng.random_range(0..8));
				// A live join reads from where it was placed, and any other as asked.
				match rng.random_bool(0.3) {
					true => Some(start..=end.unwrap_or(u64::MAX)).filter(|groups| !groups.is_empty()),
					false => covered(&track::Range {
						start: match rng.random_bool(0.7) {
							true => crate::track::Start::Time(start),
							false => crate::track::Start::Oldest,
						},
						end,
						..Default::default()
					}),
				}
			})
			.collect();
		let positions: Vec<(u64, u64)> = (0..rng.random_range(0..4))
			.map(|_| (rng.random_range(0..8), rng.random_range(1..4)))
			.collect();
		let scanned: Vec<(u64, u64)> = (positions.iter().copied())
			.filter(|(group, _)| covers.iter().filter(|groups| groups.contains(group)).count() <= 1)
			.collect();
		let first = first_frames(positions.iter().copied(), covers.iter().cloned());
		assert_eq!(first, scanned, "{covers:?} {positions:?}");
	}
}

/// Each lite-07 range starting partway through a group serves that group from its frame,
/// unless another range may cover it too, which asks for it whole.
#[test]
fn frame_starts_apply_per_group() {
	let at = |group, frame| Some(lite::Anchor::Absolute(track::Position { group, frame }));
	let time = |time| Some(lite::Anchor::Time(time));
	let disjoint = Bounds::new(
		&[
			lite::Range {
				start: at(7, 4),
				end: time(8),
				..lite::Range::OPEN
			},
			lite::Range {
				start: at(9, 2),
				end: None,
				..lite::Range::OPEN
			},
		],
		None,
	);
	assert_eq!((disjoint.frames.start(7), disjoint.frames.start(9)), (4, 2));
	assert_eq!(disjoint.frames.start(8), 0);

	// A range ending before the group it starts partway through covers nothing, so another
	// range covering that group asks for it whole.
	let empty = Bounds::new(
		&[
			lite::Range {
				start: at(7, 4),
				end: time(6),
				..lite::Range::OPEN
			},
			lite::Range {
				start: None,
				end: None,
				..lite::Range::OPEN
			},
		],
		None,
	);
	assert_eq!(empty.frames.start(7), 0);

	let overlapping = Bounds::new(
		&[
			lite::Range {
				start: at(7, 4),
				end: None,
				..lite::Range::OPEN
			},
			lite::Range {
				start: at(9, 2),
				end: None,
				..lite::Range::OPEN
			},
		],
		None,
	);
	assert_eq!((overlapping.frames.start(7), overlapping.frames.start(9)), (4, 0));
}

/// A group whose head the publisher no longer holds is skipped, not served short:
/// only a subscriber that asked for a partial group may receive one.
#[test]
fn position_group_skips_a_missing_head() {
	let track = track_producer("video");
	let mut group = track.create_empty(group::Info { start: 3 }).unwrap();
	group.start_at(5).unwrap();
	group
		.write_frame(Frame::new(group.key_time(), b"tail".to_vec()))
		.unwrap();
	let starting = |frame| Frames {
		first: vec![(3, frame)],
		..Frames::default()
	};

	// Asked for whole groups, so the missing frames 0..5 make this unservable.
	assert!(position_group(group.consume(), &Frames::default(), true).is_none());

	// Asked for exactly where it starts: servable, and positioned there.
	let consumer = position_group(group.consume(), &starting(5), true).unwrap();
	assert_eq!(consumer.index(), 5);

	// Asked for an earlier frame than the group holds: still a hole, still skipped.
	assert!(position_group(group.consume(), &starting(2), true).is_none());

	// The offset belongs to the start group only; a later group is served whole.
	let mut other = track.create_empty(group::Info { start: 4 }).unwrap();
	other
		.write_frame(Frame::new(other.key_time(), b"whole".to_vec()))
		.unwrap();
	let consumer = position_group(other.consume(), &starting(5), true).unwrap();
	assert_eq!(consumer.index(), 0);
}

/// The end bound caps the end group and leaves the others whole.
#[test]
fn position_group_caps_the_end_group() {
	let track = track_producer("video");
	let mut group = track.create_empty(group::Info { start: 7 }).unwrap();
	for i in 0..4u8 {
		group.write_frame(Frame::new(group.key_time(), vec![i])).unwrap();
	}
	let group = group.finish().unwrap();
	let ending = |group, frame| Frames {
		stops: vec![(group, frame)],
		..Frames::default()
	};

	let mut consumer = position_group(group.consume(), &ending(7, 2), true).unwrap();
	assert_eq!(
		consumer.read_frame().now_or_never().unwrap().unwrap().unwrap().payload[0],
		0
	);
	assert_eq!(
		consumer.read_frame().now_or_never().unwrap().unwrap().unwrap().payload[0],
		1
	);
	assert!(
		consumer.read_frame().now_or_never().unwrap().unwrap().is_none(),
		"capped"
	);

	// A cap naming another group leaves this one uncapped.
	let mut consumer = position_group(group.consume(), &ending(8, 2), true).unwrap();
	for i in 0..4u8 {
		assert_eq!(
			consumer.read_frame().now_or_never().unwrap().unwrap().unwrap().payload[0],
			i
		);
	}
}

/// A scale-less track's frames carry no time: 0 as milliseconds on lite-05/06, which cannot
/// encode a scale-less track, whatever their key (one at 2^61 would overflow a zigzag delta),
/// and nothing on lite-07, where each frame takes its group's start. A timed track carries
/// its own timestamps on every version from lite-05, and nothing before lite-05 carries one.
#[test]
fn a_scale_less_track_goes_out_untimed() {
	let stamped = Timestamp::from_millis(36_000_000).unwrap();
	for version in [Version::Lite06, Version::Lite07] {
		let stamp = Stamp::new(version, Some(crate::Timescale::MILLI)).unwrap();
		assert_eq!(stamp.wire(stamped).unwrap(), stamped.value(), "{version}");
	}
	let stamp = Stamp::new(Version::Lite06, None).unwrap();
	assert_eq!(stamp.wire(Timestamp::unscaled(1 << 61)).unwrap(), 0);
	let mut clock = lite::Clock::new(Version::Lite06, 1 << 61, 0);
	assert_eq!(clock.encode_delta(0).unwrap(), Some(0));
	assert_eq!(stamp.timescale, Some(crate::Timescale::MILLI));
	assert!(Stamp::new(Version::Lite07, None).is_none());
	assert!(Stamp::new(Version::Lite04, Some(crate::Timescale::MILLI)).is_none());
}

#[kio::test]
async fn resets_with_the_abort_code() {
	let log = Log::default();
	let session = SinkSession::new(log.clone());

	let steer = kio::Producer::new(Steer::default());
	let subscription = Subscription {
		session: crate::driver::Transport::new(session.clone()),
		id: 0,
		track_name: "test".into(),
		priority: PriorityQueue::default(),
		publisher: 0,
		group: None,
		steer: steer.consume(),
		steer_seen: Steer::default(),
		version: Version::Lite06,
		stamp: Stamp::new(Version::Lite06, Some(crate::Timescale::MILLI)),
		outcomes: Default::default(),
		object_records: false,
		meta: false,
	};

	let track = track_producer("test");
	let mut group = track.create_empty(group::Info { start: 0 }).unwrap();
	group
		.write_frame(Frame::new(Timestamp::from_millis(0).unwrap(), b"hello".as_slice()))
		.unwrap();

	let handle = subscription.priority.insert(Priority::new(0, 0, 0));
	let mut serve = std::pin::pin!(subscription.serve_group(0, 0, handle, group.consume()));

	// Drain the frame, leaving the task parked awaiting the next one.
	assert!(futures_util::poll!(serve.as_mut()).is_pending());

	// The group is dropped from the cache mid-stream: a truncated group, not a cancel.
	group.handle().abort(Error::Stream(StreamError::Old)).unwrap();

	assert!(matches!(serve.await, Err(Error::Stream(StreamError::Old))));
	assert_eq!(log.resets(), vec![crate::StreamError::Old.to_code()]);
}

/// A subscription group keeps checking the max delay while a transport write is
/// flow-control blocked, so a stalled send cannot pin the stream indefinitely.
#[kio::test]
async fn blocked_transport_write_expires_with_the_group() {
	let gate = kio::Producer::new(false);
	let session = SinkSession::gated_uni(gate.consume());
	let log = session.log.clone();
	let steer = kio::Producer::new(Steer::default());
	let subscription = Subscription {
		session: crate::driver::Transport::new(session.clone()),
		id: 0,
		track_name: "test".into(),
		priority: PriorityQueue::default(),
		publisher: 0,
		group: None,
		steer: steer.consume(),
		steer_seen: Steer::default(),
		version: Version::Lite06,
		stamp: Stamp::new(Version::Lite06, Some(crate::Timescale::MILLI)),
		outcomes: Default::default(),
		object_records: false,
		meta: false,
	};

	let track = track_producer("test");
	let mut subscriber = track.subscribe(None);
	let mut old = track.append_next().unwrap();
	old.write_frame(Frame::new(old.key_time(), b"old".as_slice())).unwrap();
	old.finish().unwrap();
	let group = subscriber.recv_group().await.unwrap().expect("old group");

	let handle = subscription.priority.insert(Priority::new(0, 0, 0));
	let mut serve = std::pin::pin!(subscription.serve_group(0, 0, handle, group));
	assert!(
		futures_util::poll!(serve.as_mut()).is_pending(),
		"transport write is blocked"
	);

	kio::clock::sim::advance(Duration::from_secs(1)).await;
	let mut edge = track.append_next().unwrap();
	edge.write_frame(Frame::new(Timestamp::from_millis(1000).unwrap(), b"edge".as_slice()))
		.unwrap();
	edge.finish().unwrap();

	assert!(matches!(serve.await, Err(Error::Stream(StreamError::Old))));
	assert_eq!(log.resets(), vec![crate::StreamError::Old.to_code()]);
}

/// A lite-07 subscription on `session` stamping in milliseconds, for serving one group.
fn lite07_subscription(session: SinkSession) -> Subscription {
	let steer = kio::Producer::new(Steer::default());
	Subscription {
		session: crate::driver::Transport::new(session),
		id: 0,
		track_name: "test".into(),
		priority: PriorityQueue::default(),
		publisher: 0,
		group: None,
		steer: steer.consume(),
		steer_seen: Steer::default(),
		version: Version::Lite07,
		stamp: Stamp::new(Version::Lite07, Some(crate::Timescale::MILLI)),
		outcomes: Default::default(),
		object_records: false,
		meta: false,
	}
}

/// What the first send stream wrote, and whether it then FINed.
fn first_stream(log: &Log) -> (Vec<u8>, bool) {
	let mut bytes = Vec::new();
	let mut fin = false;
	for (id, sent) in log.trail() {
		match (id, sent) {
			(0, Sent::Write(write)) => bytes.extend(write),
			(0, Sent::Finish) => fin = true,
			_ => {}
		}
	}
	(bytes, fin)
}

/// Lite-07 ends a finished group's stream with GROUP_END, a zero `Payload Length` then the
/// End, before the FIN; a closed group's ends with the FIN alone.
#[kio::test]
async fn lite07_ends_a_finished_group_with_group_end() {
	for finished in [true, false] {
		let log = Log::default();
		let subscription = lite07_subscription(SinkSession::new(log.clone()));
		let track = track_producer("test");
		let mut group = track.create_empty(group::Info { start: 0 }).unwrap();
		group
			.write_frame(Frame::new(Timestamp::from_millis(0).unwrap(), b"x".as_slice()))
			.unwrap();
		match finished {
			true => group.finish_at(5).unwrap(),
			false => group.finish().unwrap(),
		};
		let handle = subscription.priority.insert(Priority::new(0, 0, 0));
		subscription
			.serve_group(0, 0, handle, track.consume().peek_group(0).unwrap())
			.await
			.unwrap();

		let (bytes, fin) = first_stream(&log);
		assert!(fin, "finished={finished}: no FIN");
		assert_eq!(log.offers.lock().unwrap()[0], (2, false), "length and payload together");
		// Frame 0: its length plus one and the payload, with no delta since it sits at the
		// group's start; then GROUP_END, its End 5 past that frame.
		let tail: &[u8] = match finished {
			true => &[2, b'x', 0, 5],
			false => &[2, b'x'],
		};
		assert!(bytes.ends_with(tail), "finished={finished}: {bytes:?}");
		assert!(log.resets().is_empty(), "finished={finished}");
	}
}

/// A metadata subscription's Group Stream carries each frame's header alone: its plain
/// size plus one and its timestamp delta, with no payload, so an empty frame's 1 stays
/// apart from GROUP_END's 0. A compressed frame names its declared plain size and is
/// served from its stored slice, never inflated.
#[kio::test]
async fn lite07_meta_serves_each_frame_header_alone() {
	for compression in [crate::track::Compression::None, crate::track::Compression::Deflate] {
		let log = Log::default();
		let mut subscription = lite07_subscription(SinkSession::new(log.clone()));
		subscription.meta = true;
		let pool = crate::cache::Pool::unbounded();
		let track = track::Producer::new(
			Arc::new(broadcast::Info {
				pool: pool.clone(),
				..Default::default()
			}),
			"test",
			crate::track::Info::timed().with_compression(compression),
		);
		let mut group = track.create_empty(group::Info { start: 0 }).unwrap();
		let big = vec![b'a'; 300];
		group
			.write_frame(Frame::new(Timestamp::from_millis(0).unwrap(), big.clone()))
			.unwrap();
		group
			.write_frame(Frame::new(Timestamp::from_millis(1).unwrap(), b"".as_slice()))
			.unwrap();
		group
			.write_frame(Frame::new(Timestamp::from_millis(2).unwrap(), b"hello".as_slice()))
			.unwrap();
		group.finish_at(3).unwrap();
		let used = pool.used();
		let handle = subscription.priority.insert(Priority::new(0, 0, 0));
		subscription
			.serve_group(0, 0, handle, track.consume().peek_group(0).unwrap())
			.await
			.unwrap();
		assert_eq!(pool.used(), used, "{compression:?}: a header read inflated nothing");

		let (bytes, fin) = first_stream(&log);
		assert!(fin, "{compression:?}: no FIN");
		// 301 as a two-byte varint with no delta for frame 0, then 1ms unsigned for the empty
		// frame (length 1) and "hello" (length 6), then GROUP_END, its End 1 past the frame
		// at 2.
		let tail: &[u8] = &[0x81, 0x2d, 1, 1, 6, 1, 0, 1];
		assert!(bytes.ends_with(tail), "{compression:?}: {bytes:?}");
		let info = crate::track::Info::timed().with_compression(compression);
		assert_eq!(
			ingest_meta_group(&bytes, info),
			(0, vec![300, 0, 5], vec![0, 1, 2], Some(3)),
			"{compression:?}: the ingest reads it back"
		);
		assert!(
			!bytes.windows(5).any(|w| w == b"hello"),
			"{compression:?}: a payload went out"
		);
	}
}

/// A metadata Group Stream's frames, read without payloads: each plain size and timestamp,
/// and the End its GROUP_END names.
fn read_meta_group(bytes: &[u8]) -> (u64, Vec<u64>, Vec<u64>, Option<u64>) {
	use crate::coding::Decode;
	let version = Version::Lite07;
	let mut r = crate::coding::Decoder::new(bytes, version.into());
	assert_eq!(r.varint().unwrap(), 0, "a group stream");
	let header = lite::Group::decode(&mut r, version).unwrap();
	let mut clock = lite::group::Clock::new(version, header.key, header.frame_start);
	let (mut sizes, mut times, mut end) = (Vec::new(), Vec::new(), None);
	while !r.is_empty() {
		match r.varint().unwrap() {
			0 => end = Some(clock.end(r.varint().unwrap()).unwrap()),
			length => {
				times.push(match clock.implicit() {
					true => clock.decode_implicit(),
					false => clock.decode_delta(r.varint().unwrap()).unwrap(),
				});
				sizes.push(length - 1);
			}
		}
	}
	(header.key, sizes, times, end)
}

/// A metadata Group Stream read through the subscriber's ingest into a metadata copy of a
/// track with `info`: the group's key, each frame's declared size and timestamp, and the End
/// its GROUP_END names.
fn ingest_meta_group(bytes: &[u8], info: crate::track::Info) -> (u64, Vec<u64>, Vec<u64>, Option<u64>) {
	use crate::coding::Decode;

	/// The rest of the stream in one read, then its FIN.
	struct Once(Option<bytes::Bytes>);
	impl crate::transport::poll::Chunks for Once {
		type Error = Error;
		fn poll_read_chunk(
			&mut self,
			_: &kio::Waiter,
			_: usize,
		) -> std::task::Poll<Result<Option<bytes::Bytes>, Self::Error>> {
			std::task::Poll::Ready(Ok(self.0.take()))
		}
		fn stop(&mut self, _: u32) {}
	}

	let version = Version::Lite07;
	let mut r = crate::coding::Decoder::new(bytes, version.into());
	assert_eq!(r.varint().unwrap(), 0, "a group stream");
	let header = lite::Group::decode(&mut r, version).unwrap();
	let rest = bytes::Bytes::copy_from_slice(r.rest());
	let mut reader = crate::coding::Reader::new(crate::transport::poll::Buffered::new(Once(Some(rest))), version);
	let track = track::Producer::new_meta(Arc::new(broadcast::Info::default()), "test", info.clone());
	let producer = track.create_empty(group::Info { start: header.key }).unwrap();
	let mut consumer = producer.consume();
	let mut group = crate::recv::Group::new(producer);
	let framing = lite::Framing::new(&info, version);
	let mut ingest = lite::FrameIngest::new(
		framing,
		false,
		header.frame_start,
		lite::Clock::new(version, header.key, header.frame_start),
	);
	let waiter = kio::Waiter::noop();
	// The whole stream is ready, so only the ingest's own yields leave it pending.
	let end = (0..bytes.len() + 64)
		.find_map(|_| match ingest.poll(&mut reader, &mut group, &waiter) {
			std::task::Poll::Ready(end) => Some(end.unwrap()),
			std::task::Poll::Pending => None,
		})
		.expect("the ingest stalled on a complete stream");
	match end {
		Some(end) => group.finish_at(end).unwrap(),
		None => group.finish().unwrap(),
	}
	let (mut sizes, mut times) = (Vec::new(), Vec::new());
	while let std::task::Poll::Ready(Ok(Some(object))) = consumer.poll_read_object(&waiter) {
		assert!(object.frame.payload.is_empty(), "a metadata frame holds no payload");
		sizes.push(object.inflated.expect("a metadata frame declares its size"));
		times.push(object.frame.timestamp.as_millis().unwrap() as u64);
	}
	(header.key, sizes, times, end)
}

/// Metadata ingest waits on its group's fastest reader as payload ingest does, so a long
/// group of headers pauses its stream instead of shedding a header that reader has yet to
/// take.
#[test]
fn metadata_ingest_waits_for_its_reader() {
	/// The rest of the stream in one read, and never its FIN.
	struct Open(Option<bytes::Bytes>);
	impl crate::transport::poll::Chunks for Open {
		type Error = Error;
		fn poll_read_chunk(
			&mut self,
			_: &kio::Waiter,
			_: usize,
		) -> std::task::Poll<Result<Option<bytes::Bytes>, Self::Error>> {
			match self.0.take() {
				Some(chunk) => std::task::Poll::Ready(Ok(Some(chunk))),
				None => std::task::Poll::Pending,
			}
		}
		fn stop(&mut self, _: u32) {}
	}

	let version = Version::Lite07;
	let info = crate::track::Info::default();
	// Empty untimed frames, each `Payload Length` 1: far more headers than the pace window
	// holds, which the cache would shed from the front unpaced.
	let headers = 400_000;
	let stream = bytes::Bytes::from(vec![1u8; headers]);
	let mut reader = crate::coding::Reader::new(crate::transport::poll::Buffered::new(Open(Some(stream))), version);
	let track = track::Producer::new_meta(Arc::new(broadcast::Info::default()), "test", info.clone());
	let producer = track.create_empty(group::Info { start: 0 }).unwrap();
	let mut idle = producer.consume();
	let mut group = crate::recv::Group::new(producer);
	let mut ingest = lite::FrameIngest::new(
		lite::Framing::new(&info, version),
		false,
		0,
		lite::Clock::new(version, 0, 0),
	);
	let waiter = kio::Waiter::noop();
	// Polled until a poll writes nothing more: the ingest's own yields always progress.
	let mut written = 0;
	loop {
		assert!(ingest.poll(&mut reader, &mut group, &waiter).is_pending());
		let count = group.frame_count();
		if count == written {
			break;
		}
		written = count;
	}
	assert!(
		written > 0 && written < headers,
		"{written} of {headers} headers written"
	);
	let std::task::Poll::Ready(Ok(Some(first))) = idle.poll_read_object(&waiter) else {
		panic!("the reader's next header was shed");
	};
	assert_eq!(first.inflated, Some(0));
}

/// Metadata subscriptions across the Rust/JS boundary: each reads the other's metadata Group
/// Stream through its own ingest, each frame's header alone, compressed or not: JS a Rust
/// publisher's, and Rust a JS publisher's answer to a Rust-encoded metadata SUBSCRIBE.
#[kio::test]
#[ignore = "requires Bun; run by just test interop"]
async fn lite07_meta_interop() {
	#[derive(serde::Deserialize)]
	struct Read {
		key: String,
		sizes: Vec<u64>,
		times: Vec<String>,
		end: Option<String>,
	}
	for compression in [crate::track::Compression::None, crate::track::Compression::Deflate] {
		let log = Log::default();
		let mut subscription = lite07_subscription(SinkSession::new(log.clone()));
		subscription.meta = true;
		let track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed().with_compression(compression),
		);
		let mut group = track.create_empty(group::Info { start: 0 }).unwrap();
		group
			.write_frame(Frame::new(Timestamp::from_millis(0).unwrap(), vec![b'a'; 300]))
			.unwrap();
		group
			.write_frame(Frame::new(Timestamp::from_millis(1).unwrap(), b"".as_slice()))
			.unwrap();
		group
			.write_frame(Frame::new(Timestamp::from_millis(2).unwrap(), b"hello".as_slice()))
			.unwrap();
		group.finish_at(3).unwrap();
		let handle = subscription.priority.insert(Priority::new(0, 0, 0));
		subscription
			.serve_group(0, 0, handle, track.consume().peek_group(0).unwrap())
			.await
			.unwrap();
		let (bytes, _) = first_stream(&log);
		let input = serde_json::json!({ "mode": "read", "bytes": bytes });
		let read: Read = serde_json::from_slice(&crate::test_interop::bun("meta", input)).unwrap();
		assert_eq!(read.key, "0");
		assert_eq!(read.sizes, [300, 0, 5], "{compression:?}");
		assert_eq!(read.times, ["0", "1", "2"], "{compression:?}");
		assert_eq!(read.end.as_deref(), Some("3"), "{compression:?}");

		let subscribe = lite::Subscribe {
			id: 0,
			broadcast: crate::Path::from_static("room"),
			identity: None,
			node: None,
			track: "video".into(),
			priority: 0,
			max_delay: None,
			ranges: vec![lite::Range::OPEN],
			order: crate::track::Order::Descending,
			meta: true,
			continues: None,
		};
		let bytes = subscribe.encode_bytes(Version::Lite07).unwrap();
		let info = crate::track::Info::timed().with_compression(compression);
		let compression = match compression {
			crate::track::Compression::None => serde_json::Value::Null,
			crate::track::Compression::Deflate => "deflate".into(),
		};
		let input = serde_json::json!({ "mode": "serve", "bytes": bytes.to_vec(), "compression": compression });
		let served: Vec<u8> = serde_json::from_slice(&crate::test_interop::bun("meta", input)).unwrap();
		assert_eq!(
			ingest_meta_group(&served, info),
			(0, vec![300, 0, 5], vec![0, 1, 2], Some(3)),
			"{compression}"
		);
	}
}

/// One case of `fixtures/stamps.json`, which `js/net` replays too.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct StampCase {
	name: String,
	version: crate::Version,
	start: u64,
	payloads: Vec<String>,
	hex: String,
}

/// Lite-05/06 stamp a scale-less frame at 0, never a clock or its key: the Group Stream
/// matches the shared fixture byte for byte.
#[kio::test]
async fn a_scale_less_group_stream_matches_the_shared_fixture() {
	let cases: Vec<StampCase> =
		serde_json::from_str(include_str!("../../../fixtures/stamps.json")).expect("a malformed fixture");
	assert!(!cases.is_empty(), "the fixture is empty");
	for case in cases {
		let crate::Version(crate::Draft::Lite(version)) = case.version else {
			panic!("{}: not a moq-lite version", case.name);
		};
		let log = Log::default();
		let mut subscription = lite07_subscription(SinkSession::new(log.clone()));
		subscription.version = version;
		subscription.stamp = Stamp::new(version, None);
		let track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::default(),
		);
		let mut group = track.create_empty(group::Info { start: case.start }).unwrap();
		for payload in &case.payloads {
			group
				.write_frame(Frame::new(Timestamp::unscaled(case.start), payload.as_bytes()))
				.unwrap();
		}
		group.finish().unwrap();
		let handle = subscription.priority.insert(Priority::new(0, 0, 0));
		subscription
			.serve_group(case.start, 0, handle, track.consume().peek_group(case.start).unwrap())
			.await
			.unwrap();

		let (bytes, fin) = first_stream(&log);
		assert!(fin, "{}: no FIN", case.name);
		let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
		assert_eq!(hex, case.hex, "{}", case.name);
	}
}

/// A lite-07 group expiring while its stream is open, here behind a blocked transport
/// write, resets the stream with OLD, sends none of the frames written since, and fails so
/// its subscription names it in a stale drop.
#[kio::test]
async fn lite07_resets_a_group_that_expires_on_its_stream() {
	let gate = kio::Producer::new(false);
	let session = SinkSession::gated_uni(gate.consume());
	let log = session.log.clone();
	let subscription = lite07_subscription(session);
	let track = track_producer("test");
	let mut subscriber = track.subscribe(None);
	let mut old = track.append_next().unwrap();
	old.write_frame(Frame::new(old.key_time(), b"old".as_slice())).unwrap();
	let group = subscriber.recv_group().await.unwrap().expect("old group");
	let outcomes = subscription.outcomes.clone();

	let handle = subscription.priority.insert(Priority::new(0, 0, 0));
	let mut serve = std::pin::pin!(subscription.serve_group(0, 0, handle, group));
	assert!(
		futures_util::poll!(serve.as_mut()).is_pending(),
		"transport write is blocked"
	);

	kio::clock::sim::advance(Duration::from_secs(1)).await;
	let mut edge = track.append_next().unwrap();
	edge.write_frame(Frame::new(Timestamp::from_millis(1000).unwrap(), b"edge".as_slice()))
		.unwrap();
	edge.finish().unwrap();
	// The group goes on, but its stream sends no more of it.
	old.write_frame(Frame::new(Timestamp::from_millis(10).unwrap(), b"more".as_slice()))
		.unwrap();

	assert!(matches!(serve.await, Err(Error::Stream(StreamError::Old))));
	assert_eq!(log.resets(), [StreamError::Old.to_code()]);
	let (bytes, fin) = first_stream(&log);
	assert!(!fin, "FIN");
	// Nothing past the GROUP header the transport took before blocking.
	assert!(!bytes.windows(4).any(|w| w == b"more"), "{bytes:?}");
	assert!(
		outcomes.dropped.lock().unwrap().is_empty(),
		"serve_group settles nothing"
	);
}

/// Egress counts only payload the transport took: a group reset while its frames wait in
/// the read-ahead batch bills none of them, and one served whole bills every byte.
#[kio::test]
async fn egress_bills_only_payload_the_transport_took() {
	const FRAME: usize = 1000;
	const FRAMES: usize = 4;
	let registry = crate::stats::Registry::new(crate::stats::Config::new());
	let billed = || {
		registry
			.snapshot()
			.traffic()
			.into_iter()
			.filter(|(_, role, _)| *role == crate::stats::Role::Publisher)
			.map(|(_, _, traffic)| (traffic.bytes, traffic.frames, traffic.groups))
			.fold((0, 0, 0), |(bytes, frames, groups), (b, f, g)| {
				(bytes + b, frames + f, groups + g)
			})
	};
	// The payload bytes among `writes`: everything but the frames' headers.
	let payload = |writes: &[u8]| writes.iter().filter(|byte| **byte == b'x').count() as u64;

	for (budget, sent_frames) in [(2, 0), (usize::MAX, FRAMES)] {
		let budget = kio::Producer::new(budget);
		let session = SinkSession::stepped_uni(budget.consume());
		let log = session.log.clone();
		let steer = kio::Producer::new(Steer::default());
		let subscription = Subscription {
			session: crate::driver::Transport::new(session.clone()),
			id: 0,
			track_name: "test".into(),
			priority: PriorityQueue::default(),
			publisher: 0,
			group: None,
			steer: steer.consume(),
			steer_seen: Steer::default(),
			version: Version::Lite06,
			stamp: Stamp::new(Version::Lite06, Some(crate::Timescale::MILLI)),
			outcomes: Default::default(),
			object_records: false,
			meta: false,
		};
		let track = track_producer("test");
		let mut subscriber = track.subscribe(None);
		let mut group = track.append_empty(Timestamp::from_millis(0).unwrap()).unwrap();
		for _ in 0..FRAMES {
			group
				.write_frame(Frame::new(Timestamp::ZERO, vec![b'x'; FRAME]))
				.unwrap();
		}
		group.finish().unwrap();
		let before = billed();
		let meter = registry.publisher_meter(crate::Path::from_static("demo"), &crate::stats::Tier::default());
		let consumer = subscriber
			.recv_group()
			.await
			.unwrap()
			.expect("the group")
			.with_meter(meter);

		let handle = subscription.priority.insert(Priority::new(0, 0, 0));
		let serve = subscription.serve_group(0, 0, handle, consumer);
		if sent_frames == FRAMES {
			serve.await.unwrap();
		} else {
			let mut serve = Box::pin(serve);
			assert!(
				futures_util::poll!(serve.as_mut()).is_pending(),
				"the transport took 2 writes"
			);
			drop(serve);
			assert!(!log.resets().is_empty(), "the unserved group resets");
		}
		let (bytes, frames, groups) = billed();
		let sent = payload(&log.writes.lock().unwrap());
		assert_eq!(sent, (sent_frames * FRAME) as u64, "budget {:?}", *budget.read());
		// The group counts with its first delivered frame: a reset before any counts none.
		let sent_groups = u64::from(sent_frames > 0);
		assert_eq!(
			(bytes - before.0, frames - before.1, groups - before.2),
			(sent, sent_frames as u64, sent_groups)
		);
	}
}

/// A metadata subscription's headers deliver no frame: serving one bills no frames or bytes.
#[kio::test]
async fn meta_egress_bills_no_frames() {
	let registry = crate::stats::Registry::new(crate::stats::Config::new());
	let billed = || {
		registry
			.snapshot()
			.traffic()
			.into_iter()
			.filter(|(_, role, _)| *role == crate::stats::Role::Publisher)
			.map(|(_, _, traffic)| (traffic.bytes, traffic.frames))
			.fold((0, 0), |(bytes, frames), (b, f)| (bytes + b, frames + f))
	};
	let log = Log::default();
	let mut subscription = lite07_subscription(SinkSession::new(log.clone()));
	subscription.meta = true;
	let track = track_producer("test");
	let mut group = track.create_empty(group::Info { start: 0 }).unwrap();
	group
		.write_frame(Frame::new(Timestamp::ZERO, vec![b'x'; 1000]))
		.unwrap();
	group.write_frame(Frame::new(Timestamp::ZERO, b"".as_slice())).unwrap();
	group.finish().unwrap();
	let meter = registry.publisher_meter(crate::Path::from_static("demo"), &crate::stats::Tier::default());
	let consumer = track.consume().peek_group(0).unwrap().with_meter(meter);
	let before = billed();
	let handle = subscription.priority.insert(Priority::new(0, 0, 0));
	subscription.serve_group(0, 0, handle, consumer).await.unwrap();
	assert_eq!(billed(), before);
}

/// A metadata subscription to a live group sends each frame's header on open, uses the
/// declared plain size for compressed frames, and bills nothing.
#[kio::test]
async fn lite07_meta_serves_a_live_group_header_by_header() {
	for compression in [crate::track::Compression::None, crate::track::Compression::Deflate] {
		let registry = crate::stats::Registry::new(crate::stats::Config::new());
		let billed = || {
			registry
				.snapshot()
				.traffic()
				.into_iter()
				.filter(|(_, role, _)| *role == crate::stats::Role::Publisher)
				.map(|(_, _, traffic)| (traffic.bytes, traffic.frames))
				.fold((0, 0), |(bytes, frames), (b, f)| (bytes + b, frames + f))
		};
		let log = Log::default();
		let mut subscription = lite07_subscription(SinkSession::new(log.clone()));
		subscription.meta = true;
		let track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed().with_compression(compression),
		);
		let group = track.create_empty(group::Info { start: 0 }).unwrap();
		let meter = registry.publisher_meter(crate::Path::from_static("demo"), &crate::stats::Tier::default());
		let consumer = track.consume().peek_group(0).unwrap().with_meter(meter);
		let before = billed();
		let handle = subscription.priority.insert(Priority::new(0, 0, 0));
		let mut serve = std::pin::pin!(subscription.serve_group(0, 0, handle, consumer));
		assert!(futures_util::poll!(serve.as_mut()).is_pending(), "{compression:?}");

		let mut group = group;
		group
			.write_frame(Frame::new(Timestamp::from_millis(0).unwrap(), vec![b'a'; 300]))
			.unwrap();
		let mut open = group
			.create_frame(crate::frame::Info {
				size: 10,
				timestamp: Timestamp::from_millis(1).unwrap(),
			})
			.unwrap();
		open.write(b"hello".as_slice()).unwrap();
		assert!(futures_util::poll!(serve.as_mut()).is_pending(), "{compression:?}");
		let (bytes, _) = first_stream(&log);
		assert_eq!(read_meta_group(&bytes).1, vec![300, 10], "{compression:?}");

		open.write(b"world".as_slice()).unwrap();
		let group = open.finish().unwrap();
		group.finish_at(2).unwrap();
		serve.await.unwrap();
		let (bytes, fin) = first_stream(&log);
		assert!(fin, "{compression:?}: no FIN");
		assert_eq!(
			read_meta_group(&bytes),
			(0, vec![300, 10], vec![0, 1], Some(2)),
			"{compression:?}"
		);
		assert!(
			!bytes.windows(5).any(|w| w == b"hello" || w == b"world"),
			"{compression:?}: a payload went out"
		);
		assert_eq!(billed(), before, "{compression:?}");
	}
}

/// The delay budget can give up on a stalled payload while its header is ready to serve.
#[kio::test]
async fn lite07_meta_serves_an_open_deflate_header_before_judging_the_stall() {
	let log = Log::default();
	let mut subscription = lite07_subscription(SinkSession::new(log.clone()));
	subscription.meta = true;
	let track = track::Producer::new(
		Arc::new(broadcast::Info::default()),
		"test",
		crate::track::Info::timed().with_compression(crate::track::Compression::Deflate),
	);
	let mut subscriber = track.subscribe(None);
	let mut old = track.append_next().unwrap();
	old.write_frame(Frame::new(Timestamp::from_millis(0).unwrap(), b"head".as_slice()))
		.unwrap();
	let group = subscriber.recv_group().await.unwrap().unwrap().compressed();
	let handle = subscription.priority.insert(Priority::new(0, 0, 0));
	let mut serve = std::pin::pin!(subscription.serve_group(0, 0, handle, group));
	assert!(futures_util::poll!(serve.as_mut()).is_pending());
	assert_eq!(read_meta_group(&first_stream(&log).0).1, vec![4]);

	let open = old
		.create_frame(crate::frame::Info {
			timestamp: Timestamp::from_millis(1).unwrap(),
			size: 1,
		})
		.unwrap();

	kio::clock::sim::advance(Duration::from_secs(1)).await;
	let mut edge = track.append_next().unwrap();
	edge.write_frame(Frame::new(Timestamp::from_millis(1000).unwrap(), b"edge".as_slice()))
		.unwrap();
	edge.finish().unwrap();

	assert!(matches!(serve.await, Err(Error::Stream(StreamError::Old))));
	assert_eq!(read_meta_group(&first_stream(&log).0).1, vec![4, 1]);
	drop(open);
}

/// A group left open after its last frame bills that frame once the transport acknowledges
/// it. Nothing else happens on the stream, and an acknowledgement never wakes `poll_closed`
/// (as on QUIC), so the serve loop must be waiting on delivery while it waits for a frame.
#[kio::test]
async fn an_idle_group_bills_its_last_frame_when_acknowledged() {
	const FRAME: usize = 1000;
	let registry = crate::stats::Registry::new(crate::stats::Config::new());
	let billed = || {
		registry
			.snapshot()
			.traffic()
			.into_iter()
			.filter(|(_, role, _)| *role == crate::stats::Role::Publisher)
			.map(|(_, _, traffic)| (traffic.bytes, traffic.frames))
			.fold((0, 0), |(bytes, frames), (b, f)| (bytes + b, frames + f))
	};
	let session = SinkSession::default();
	let log = session.log.clone();
	log.ack(0);
	let steer = kio::Producer::new(Steer::default());
	let subscription = Subscription {
		session: crate::driver::Transport::new(session.clone()),
		id: 0,
		track_name: "test".into(),
		priority: PriorityQueue::default(),
		publisher: 0,
		group: None,
		steer: steer.consume(),
		steer_seen: Steer::default(),
		version: Version::Lite06,
		stamp: Stamp::new(Version::Lite06, Some(crate::Timescale::MILLI)),
		outcomes: Default::default(),
		object_records: false,
		meta: false,
	};
	let track = track_producer("test");
	let mut subscriber = track.subscribe(None);
	let mut group = track.append_empty(Timestamp::from_millis(0).unwrap()).unwrap();
	group
		.write_frame(Frame::new(Timestamp::ZERO, vec![b'x'; FRAME]))
		.unwrap();
	let meter = registry.publisher_meter(crate::Path::from_static("demo"), &crate::stats::Tier::default());
	let consumer = subscriber
		.recv_group()
		.await
		.unwrap()
		.expect("the group")
		.with_meter(meter);

	let handle = subscription.priority.insert(Priority::new(0, 0, 0));
	let mut serve = Box::pin(subscription.serve_group(0, 0, handle, consumer));
	let woken = Arc::new(Woken::default());
	let waker = std::task::Waker::from(woken.clone());
	let mut cx = std::task::Context::from_waker(&waker);
	assert!(serve.as_mut().poll(&mut cx).is_pending(), "the group stays open");
	assert!(
		log.writes.lock().unwrap().iter().filter(|byte| **byte == b'x').count() == FRAME,
		"the transport took the frame"
	);
	assert_eq!(billed(), (0, 0), "nothing is acknowledged yet");

	woken.0.store(false, Ordering::Relaxed);
	log.ack(u64::MAX);
	assert!(
		woken.0.load(Ordering::Relaxed),
		"the acknowledgement wakes the serve loop"
	);
	assert!(serve.as_mut().poll(&mut cx).is_pending(), "the group stays open");
	assert_eq!(billed(), (FRAME as u64, 1));
	drop(group);
}

/// A waker that records being woken.
#[derive(Default)]
struct Woken(std::sync::atomic::AtomicBool);

impl std::task::Wake for Woken {
	fn wake(self: Arc<Self>) {
		self.0.store(true, Ordering::Relaxed);
	}
}

/// A group parked at its tail when the budget gives up resets with `Old`. A FIN would
/// tell the next hop the frames it already has are the whole group.
#[kio::test]
async fn a_group_parked_at_its_tail_expires_with_old() {
	let log = Log::default();
	let session = SinkSession::new(log.clone());
	let steer = kio::Producer::new(Steer::default());
	let subscription = Subscription {
		session: crate::driver::Transport::new(session.clone()),
		id: 0,
		track_name: "test".into(),
		priority: PriorityQueue::default(),
		publisher: 0,
		group: None,
		steer: steer.consume(),
		steer_seen: Steer::default(),
		version: Version::Lite06,
		stamp: Stamp::new(Version::Lite06, Some(crate::Timescale::MILLI)),
		outcomes: Default::default(),
		object_records: false,
		meta: false,
	};

	let track = track_producer("test");
	let mut subscriber = track.subscribe(None);
	let mut old = track.append_next().unwrap();
	old.write_frame(Frame::new(old.key_time(), b"old".as_slice())).unwrap();
	let group = subscriber.recv_group().await.unwrap().expect("old group");

	let handle = subscription.priority.insert(Priority::new(0, 0, 0));
	let mut serve = std::pin::pin!(subscription.serve_group(0, 0, handle, group));
	assert!(
		futures_util::poll!(serve.as_mut()).is_pending(),
		"parked waiting for the next frame"
	);

	kio::clock::sim::advance(Duration::from_secs(1)).await;
	let mut edge = track.append_next().unwrap();
	edge.write_frame(Frame::new(Timestamp::from_millis(1000).unwrap(), b"edge".as_slice()))
		.unwrap();
	edge.finish().unwrap();

	assert!(matches!(serve.await, Err(Error::Stream(StreamError::Old))));
	assert_eq!(log.resets(), vec![crate::StreamError::Old.to_code()]);
	old.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
}

/// The final payload remains guarded after its frame has advanced the group cursor.
#[kio::test]
async fn blocked_final_transport_chunk_expires_with_the_group() {
	let gate = kio::Producer::new(true);
	let session = SinkSession::gated_uni(gate.consume());
	let log = session.log.clone();
	let steer = kio::Producer::new(Steer::default());
	let subscription = Subscription {
		session: crate::driver::Transport::new(session.clone()),
		id: 0,
		track_name: "test".into(),
		priority: PriorityQueue::default(),
		publisher: 0,
		group: None,
		steer: steer.consume(),
		steer_seen: Steer::default(),
		version: Version::Lite06,
		stamp: Stamp::new(Version::Lite06, Some(crate::Timescale::MILLI)),
		outcomes: Default::default(),
		object_records: false,
		meta: false,
	};

	let track = track_producer("test");
	let mut subscriber = track.subscribe(None);
	let old = track.append_next().unwrap();
	let mut frame = old
		.create_frame(frame::Info {
			timestamp: Timestamp::ZERO,
			size: 2,
		})
		.unwrap();
	frame.write(b"a".as_slice()).unwrap();
	let group = subscriber.recv_group().await.unwrap().expect("old group");

	let handle = subscription.priority.insert(Priority::new(0, 0, 0));
	let mut serve = std::pin::pin!(subscription.serve_group(0, 0, handle, group));
	assert!(
		futures_util::poll!(serve.as_mut()).is_pending(),
		"waiting for the final byte"
	);

	{
		let Ok(mut open) = gate.write() else {
			panic!("transport gate closed");
		};
		*open = false;
	}
	frame.write(b"b".as_slice()).unwrap();
	frame.finish().unwrap().finish().unwrap();
	assert!(
		futures_util::poll!(serve.as_mut()).is_pending(),
		"the final byte is transport-blocked"
	);

	kio::clock::sim::advance(Duration::from_secs(1)).await;
	let mut edge = track.append_next().unwrap();
	edge.write_frame(Frame::new(Timestamp::from_millis(1000).unwrap(), b"edge".as_slice()))
		.unwrap();
	edge.finish().unwrap();

	assert!(matches!(serve.await, Err(Error::Stream(StreamError::Old))));
	assert_eq!(log.resets(), vec![crate::StreamError::Old.to_code()]);
}

/// A subscription group keeps checking the max delay while transport stream credit is
/// exhausted, so returning credit is reserved for content that is still live.
#[kio::test]
async fn blocked_transport_open_expires_with_the_group() {
	let gate = kio::Producer::new(false);
	let session = SinkSession::gated_open_uni(gate.consume());
	let steer = kio::Producer::new(Steer::default());
	let subscription = Subscription {
		session: crate::driver::Transport::new(session.clone()),
		id: 0,
		track_name: "test".into(),
		priority: PriorityQueue::default(),
		publisher: 0,
		group: None,
		steer: steer.consume(),
		steer_seen: Steer::default(),
		version: Version::Lite06,
		stamp: Stamp::new(Version::Lite06, Some(crate::Timescale::MILLI)),
		outcomes: Default::default(),
		object_records: false,
		meta: false,
	};

	let track = track_producer("test");
	let mut subscriber = track.subscribe(None);
	let mut old = track.append_next().unwrap();
	old.write_frame(Frame::new(old.key_time(), b"old".as_slice())).unwrap();
	old.finish().unwrap();
	let group = subscriber.recv_group().await.unwrap().expect("old group");

	let handle = subscription.priority.insert(Priority::new(0, 0, 0));
	let mut serve = std::pin::pin!(subscription.serve_group(0, 0, handle, group));
	assert!(
		futures_util::poll!(serve.as_mut()).is_pending(),
		"stream credit is exhausted"
	);

	kio::clock::sim::advance(Duration::from_secs(1)).await;
	let mut edge = track.append_next().unwrap();
	edge.write_frame(Frame::new(Timestamp::from_millis(1000).unwrap(), b"edge".as_slice()))
		.unwrap();
	edge.finish().unwrap();

	assert!(matches!(serve.await, Err(Error::Stream(StreamError::Old))));
}

/// Step `run` until it has nothing ready, yielding between steps so a long drain stays
/// under the simulator's per-poll limit.
async fn settle_run(run: &mut TrackRun, writer: &mut Writer<crate::transport::boxed::SendStream, Version>) {
	while run.poll_step(writer, &kio::Waiter::noop()).is_ready() {
		kio::clock::sim::yield_now().await;
	}
}

/// A peer withholding stream credit makes each subscription hold one group machine, however
/// many tracks it subscribes to and groups they publish: the backlog waits in the cache.
/// Granting credit then serves every group still worth sending.
#[kio::test]
async fn withheld_credit_holds_one_group_machine_per_subscription() {
	for (tracks, groups) in [(1, 1), (1, 64), (16, 1), (16, 64)] {
		let gate = kio::Producer::new(false);
		let session = SinkSession::gated_open_uni(gate.consume());
		let mut runs: Vec<_> = (0..tracks)
			.map(|_| {
				let track = track_producer("test");
				// Nothing goes stale, so only the credit bounds what is held.
				let subscriber = track.subscribe(track::Subscription::default().with_max(Duration::from_secs(3600)));
				let (run, writer, _) = lite_run(Version::Lite07, session.clone(), subscriber);
				(track, run, writer)
			})
			.collect();

		for key in 0..groups {
			for (track, run, writer) in &mut runs {
				write_group(track, key, key);
				settle_run(run, writer).await;
			}
			let held: usize = runs.iter().map(|(_, run, _)| run.machines()).sum();
			assert_eq!(held, tracks, "{tracks} tracks after {} groups each", key + 1);
		}

		*gate.write().ok().unwrap() = true;
		for (_, run, writer) in &mut runs {
			settle_run(run, writer).await;
			assert_eq!(run.ctx.outcomes.opened.load(Ordering::Relaxed), groups);
			assert_eq!(run.machines(), 0, "every group was served");
		}
	}
}

/// A group waiting for stream credit that the cache evicts leaves at once, named with
/// SUBSCRIBE_DROP, rather than spending the credit on a reset once it arrives. The next
/// group takes its place.
#[kio::test]
async fn an_evicted_group_waiting_for_credit_leaves_at_once() {
	let version = Version::Lite07;
	let gate = kio::Producer::new(false);
	let mut track = track_producer("test");
	let subscriber = track.subscribe(track::Subscription::default().with_max(Duration::from_secs(3600)));
	let (mut run, mut writer, log) = lite_run(version, SinkSession::gated_open_uni(gate.consume()), subscriber);

	let mut group = track.create_empty(group::Info { start: 0 }).unwrap();
	group
		.write_frame(Frame::new(group.key_time(), b"x".as_slice()))
		.unwrap();
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	assert_eq!(run.machines(), 1, "group 0 waits for credit");

	group.handle().abort(Error::Stream(StreamError::Evicted)).unwrap();
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	assert_eq!(run.machines(), 0, "the evicted group leaves without credit");
	assert_eq!(drops(&mut writer, &log, version).await, [(0, 0)]);

	write_group(&mut track, 1, 1);
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	assert_eq!(run.machines(), 1, "group 1 takes its place");

	*gate.write().ok().unwrap() = true;
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	assert_eq!(
		run.ctx.outcomes.opened.load(Ordering::Relaxed),
		1,
		"the credit goes to group 1 alone"
	);
}

/// A finished stream waiting for its acknowledgement holds credit no group can take over, so
/// it doesn't rank the group waiting for credit: a newer group still outranks the late one
/// waiting and takes its place, resetting the older stream still serving to make room.
#[kio::test]
async fn a_closing_stream_does_not_rank_a_waiting_group() {
	let gate = kio::Producer::new(true);
	let session = SinkSession::new(Log::default())
		.with_unacked_fin()
		.with_open_uni_gate(gate.consume());
	let mut track = track_producer("test");
	let subscriber = track.subscribe(track::Subscription::default().with_max(Duration::from_secs(3600)));
	let (mut run, mut writer, _) = lite07_run(session.clone(), subscriber);

	// Group 7 finishes, so its stream waits for the acknowledgement; group 10 keeps serving.
	write_group(&mut track, 7, 7);
	settle_run(&mut run, &mut writer).await;
	let mut held = track.create_empty(group::Info { start: 10 }).unwrap();
	held.write_frame(Frame::new(Timestamp::from_millis(10).unwrap(), b"x".as_slice()))
		.unwrap();
	settle_run(&mut run, &mut writer).await;
	assert_eq!(run.ctx.outcomes.opened.load(Ordering::Relaxed), 2);
	assert!(session.log.resets().is_empty());

	// Out of credit: the late group ranks above the closing stream but below the serving one.
	*gate.write().ok().unwrap() = false;
	write_group(&mut track, 8, 8);
	settle_run(&mut run, &mut writer).await;
	assert_eq!(run.opening.as_ref().map(|opening| opening.key), Some(8));

	write_group(&mut track, 11, 11);
	settle_run(&mut run, &mut writer).await;
	assert_eq!(
		run.opening.as_ref().map(|opening| opening.key),
		Some(11),
		"the newer group takes the late one's place"
	);
	assert_eq!(session.log.resets().len(), 1, "group 10 makes room for it");
	drop(held);
}

/// After a stall, the credit goes to the live edge: the group parked when credit ran out
/// expires, and the cursor skips the backlog the budget gave up on while it waited.
#[kio::test]
async fn credit_after_a_stall_serves_the_live_edge() {
	let version = Version::Lite07;
	let gate = kio::Producer::new(false);
	let mut track = track_producer("test");
	let subscriber = track.subscribe(session().with_max(Duration::from_secs(1)));
	let (mut run, mut writer, log) = lite_run(version, SinkSession::gated_open_uni(gate.consume()), subscriber);
	for key in 0..10 {
		write_group(&mut track, key, key * 1000);
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		assert!(run.machines() <= 1);
		kio::clock::sim::advance(Duration::from_secs(1)).await;
	}

	*gate.write().ok().unwrap() = true;
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	assert_eq!(
		run.ctx.outcomes.opened.load(Ordering::Relaxed),
		1,
		"one stream, for the newest group"
	);
	let drops = drops(&mut writer, &log, version).await;
	assert_eq!(drops.first(), Some(&(0, 0)), "the parked group expired");
	assert!(
		drops.iter().all(|&(_, end)| end < 9),
		"the newest group is not dropped: {drops:?}"
	);
}

/// A stream parked on the transport resets once the cache evicts the part of its group
/// it has not read: the rest can never be sent, so the buffered bytes are released
/// rather than held until the peer grants flow control.
#[kio::test]
async fn blocked_transport_write_resets_once_the_group_is_evicted() {
	let gate = kio::Producer::new(false);
	let session = SinkSession::gated_uni(gate.consume());
	let log = session.log.clone();
	let steer = kio::Producer::new(Steer::default());
	let subscription = Subscription {
		session: crate::driver::Transport::new(session.clone()),
		id: 0,
		track_name: "test".into(),
		priority: PriorityQueue::default(),
		publisher: 0,
		group: None,
		steer: steer.consume(),
		steer_seen: Steer::default(),
		version: Version::Lite06,
		stamp: Stamp::new(Version::Lite06, Some(crate::Timescale::MILLI)),
		outcomes: Default::default(),
		object_records: false,
		meta: false,
	};

	let track = track_producer("test");
	let mut subscriber = track.subscribe(None);
	let mut producer = track.append_next().unwrap();
	producer
		.write_frame(Frame::new(Timestamp::ZERO, b"head".as_slice()))
		.unwrap();
	let group = subscriber.recv_group().await.unwrap().expect("group");

	let handle = subscription.priority.insert(Priority::new(0, 0, 0));
	let mut serve = std::pin::pin!(subscription.serve_group(0, 0, handle, group));
	assert!(
		futures_util::poll!(serve.as_mut()).is_pending(),
		"transport write is blocked"
	);

	producer.handle().abort(Error::Stream(StreamError::Evicted)).unwrap();
	assert!(matches!(
		futures_util::poll!(serve.as_mut()),
		Poll::Ready(Err(Error::Stream(StreamError::Evicted)))
	));
	assert_eq!(log.resets(), vec![crate::StreamError::Evicted.to_code()]);
}

/// A group that completes cleanly must not reset at all. The completion path
/// releases the stream via `poll_close`; leaving the writer to drop after
/// `finish()` would fire the Drop fallback and tack a spurious Cancel reset
/// onto a stream the peer already acknowledged.
#[kio::test]
async fn completed_group_does_not_reset() {
	let log = Log::default();
	let session = SinkSession::new(log.clone());

	let steer = kio::Producer::new(Steer::default());
	let subscription = Subscription {
		session: crate::driver::Transport::new(session.clone()),
		id: 0,
		track_name: "test".into(),
		priority: PriorityQueue::default(),
		publisher: 0,
		group: None,
		steer: steer.consume(),
		steer_seen: Steer::default(),
		version: Version::Lite06,
		stamp: Stamp::new(Version::Lite06, Some(crate::Timescale::MILLI)),
		outcomes: Default::default(),
		object_records: false,
		meta: false,
	};

	let track = track_producer("test");
	let mut group = track.create_empty(group::Info { start: 0 }).unwrap();
	group
		.write_frame(Frame::new(Timestamp::from_millis(0).unwrap(), b"hello".as_slice()))
		.unwrap();
	let consumer = group.consume();
	group.finish().unwrap();

	let handle = subscription.priority.insert(Priority::new(0, 0, 0));
	subscription.serve_group(0, 0, handle, consumer).await.unwrap();

	assert_eq!(log.resets(), Vec::<u32>::new(), "clean completion must not reset");

	// The group held rank 0 (most urgent); the transport sends higher values
	// first, so every send order set on the stream must be the maximum.
	let priorities = log.priorities();
	assert!(!priorities.is_empty(), "the group stream must set a priority");
	assert!(
		priorities.iter().all(|&p| p == 255),
		"rank 0 must reach the transport as send order 255: {priorities:?}",
	);
}

/// Expiry frees stale payload, but must not race a bare FIN with a reset.
#[kio::test]
async fn expiry_while_waiting_for_fin() {
	for version in [Version::Lite06, Version::Lite07] {
		for all_acked in [true, false] {
			expire_finished_group(version, all_acked).await;
		}
	}
}

async fn expire_finished_group(version: Version, all_acked: bool) {
	let session = SinkSession::new(Log::default()).with_unacked_fin();
	let log = session.log.clone();
	log.ack(0);
	let steer = kio::Producer::new(Steer::default());
	let subscription = Subscription {
		session: crate::driver::Transport::new(session.clone()),
		id: 0,
		track_name: "test".into(),
		priority: PriorityQueue::default(),
		publisher: 0,
		group: None,
		steer: steer.consume(),
		steer_seen: Steer::default(),
		version,
		stamp: Stamp::new(version, Some(crate::Timescale::MILLI)),
		outcomes: Default::default(),
		object_records: false,
		meta: false,
	};

	let track = track_producer("test");
	let mut subscriber = track.subscribe(None);
	let mut old = track.append_next().unwrap();
	old.write_frame(Frame::new(old.key_time(), b"old".as_slice())).unwrap();
	let group = subscriber.recv_group().await.unwrap().expect("old group");

	let handle = subscription.priority.insert(Priority::new(0, 0, 0));
	let mut serve = std::pin::pin!(subscription.serve_group(0, 0, handle, group));
	assert!(
		futures_util::poll!(serve.as_mut()).is_pending(),
		"waiting for another frame"
	);
	assert!(log.resets().is_empty());

	let written = log.writes.lock().unwrap().len() as u64;
	log.ack(written - u64::from(!all_acked));

	kio::clock::sim::advance(Duration::from_secs(1)).await;
	let mut edge = track.append_next().unwrap();
	edge.write_frame(Frame::new(Timestamp::from_millis(1000).unwrap(), b"edge".as_slice()))
		.unwrap();
	// Match snapshot rollover: publish the next group and finish the previous one
	// before the serving task runs again.
	old.finish().unwrap();

	if all_acked {
		assert!(futures_util::poll!(serve.as_mut()).is_pending());
		assert!(log.resets().is_empty());
		return;
	}
	assert!(matches!(
		futures_util::poll!(serve.as_mut()),
		Poll::Ready(Err(Error::Stream(StreamError::Old)))
	));
	assert_eq!(log.resets(), vec![crate::StreamError::Old.to_code()]);
}

/// Cancelling a group stream after its FIN takes back bytes the peer lacks, but never the FIN
/// alone, which is a clean end.
#[kio::test]
async fn cancelling_after_the_fin_spares_what_was_acknowledged() {
	for version in [Version::Lite06, Version::Lite07] {
		for all_acked in [true, false] {
			let session = SinkSession::new(Log::default()).with_unacked_fin();
			let log = session.log.clone();
			log.ack(0);
			let subscription = Subscription {
				session: crate::driver::Transport::new(session.clone()),
				id: 0,
				track_name: "test".into(),
				priority: PriorityQueue::default(),
				publisher: 0,
				group: None,
				steer: kio::Producer::new(Steer::default()).consume(),
				steer_seen: Steer::default(),
				version,
				stamp: Stamp::new(version, Some(crate::Timescale::MILLI)),
				outcomes: Default::default(),
				object_records: false,
				meta: false,
			};
			let track = track_producer("test");
			let mut group = track.create_empty(group::Info { start: 0 }).unwrap();
			group
				.write_frame(Frame::new(group.key_time(), b"hello".as_slice()))
				.unwrap();
			let consumer = group.consume();
			group.finish().unwrap();

			let handle = subscription.priority.insert(Priority::new(0, 0, 0));
			let mut serve = Box::pin(subscription.serve_group(0, 0, handle, consumer));
			assert!(futures_util::poll!(serve.as_mut()).is_pending());
			assert_eq!(log.trail().last(), Some(&(0, Sent::Finish)));

			let written = log.writes.lock().unwrap().len() as u64;
			log.ack(written - u64::from(!all_acked));
			drop(serve);
			let expected = match all_acked {
				true => vec![],
				false => vec![StreamError::Cancel.to_code()],
			};
			assert_eq!(log.resets(), expected, "{version}, all_acked: {all_acked}");
		}
	}
}

/// Whether a stream lost after its FIN still tells a lite-07 subscriber which group it carried:
/// a reset of this side's delivers a held header, while an eviction may have beaten it.
#[test]
fn a_lost_stream_accounts_for_the_header_it_delivers() {
	let evicted = Error::Stream(StreamError::Evicted);
	let cancelled = Error::Stream(StreamError::Cancel);
	for held in [false, true] {
		for held_acked in [false, true] {
			for (preempted, failed, expected) in [
				(true, Some(&cancelled), held),
				(false, None, held),
				(false, Some(&evicted), held_acked),
				(false, Some(&cancelled), true),
			] {
				let fate = StreamFate {
					held,
					held_acked,
					preempted,
				};
				assert_eq!(
					accounts(Version::Lite07, failed, fate),
					expected,
					"{fate:?}, {failed:?}"
				);
				assert!(!accounts(Version::Lite06, failed, fate), "it accounts for no group");
			}
		}
	}
}

/// The transport keeps scheduling a finished stream's retransmissions until the
/// FIN is acknowledged, so queue and SUBSCRIBE_UPDATE reorders still reach it.
#[kio::test]
async fn unacknowledged_fin_follows_priority_changes() {
	let session = SinkSession::new(Log::default()).with_unacked_fin();
	let log = session.log.clone();
	let steer = kio::Producer::new(Steer::default());
	let subscription = Subscription {
		session: crate::driver::Transport::new(session.clone()),
		id: 0,
		track_name: "test".into(),
		priority: PriorityQueue::default(),
		publisher: 0,
		group: None,
		steer: steer.consume(),
		steer_seen: Steer::default(),
		version: Version::Lite06,
		stamp: Stamp::new(Version::Lite06, Some(crate::Timescale::MILLI)),
		outcomes: Default::default(),
		object_records: false,
		meta: false,
	};

	let track = track_producer("test");
	let mut group = track.create_empty(group::Info { start: 0 }).unwrap();
	group
		.write_frame(Frame::new(group.key_time(), b"hello".as_slice()))
		.unwrap();
	let consumer = group.consume();
	group.finish().unwrap();

	let handle = subscription.priority.insert(Priority::new(0, 0, 0));
	let queue = subscription.priority.clone();
	let mut serve = std::pin::pin!(subscription.serve_group(0, 0, handle, consumer));
	assert!(
		futures_util::poll!(serve.as_mut()).is_pending(),
		"the FIN is unacknowledged"
	);
	assert_eq!(log.priorities().last(), Some(&255));

	// A newer group of the same subscription goes first.
	let _newer = queue.insert(Priority::new(0, 0, 1));
	assert!(futures_util::poll!(serve.as_mut()).is_pending());
	assert_eq!(log.priorities().last(), Some(&254));

	// A SUBSCRIBE_UPDATE raising this track reranks it above the newer group.
	steer.write().ok().expect("the group watches the priority").priority = 1;
	assert!(futures_util::poll!(serve.as_mut()).is_pending());
	assert_eq!(log.priorities().last(), Some(&255));
	assert!(log.resets().is_empty());
}

/// A lite-07 subscription's run loop, from group 0, and the log of its subscribe stream.
fn lite07_run(
	session: SinkSession,
	track: track::Subscriber,
) -> (TrackRun, Writer<crate::transport::boxed::SendStream, Version>, Log) {
	lite_run(Version::Lite07, session, track)
}

/// A subscription's run loop on `version`, from group 0, and the log of its subscribe stream.
/// Forward the parts of `range` a cursor would, which its record lets out over what it
/// already reported.
fn forward(
	run: &mut TrackRun,
	range: Range<u64>,
	hole: &Hole,
	writer: &mut Writer<crate::transport::boxed::SendStream, Version>,
) {
	while let Some(gap) = run.track.record_mut().report(range.clone(), hole, false) {
		run.forward_range(gap, hole.clone(), writer).unwrap();
	}
}

/// Each Group Stream's Group Start on `log`'s session, in order.
fn group_headers(log: &Log, version: Version) -> Vec<u64> {
	let mut streams = std::collections::BTreeMap::<_, Vec<u8>>::new();
	for (id, sent) in log.trail() {
		if let Sent::Write(bytes) = sent {
			streams.entry(id).or_default().extend(bytes);
		}
	}
	let mut headers: Vec<_> = streams
		.values()
		.map(|bytes| {
			crate::coding::decode_buf(&mut bytes.as_slice(), version, |r, v| {
				assert_eq!(lite::DataType::decode(r, v)?, lite::DataType::Group);
				let group = lite::Group::decode(r, v)?;
				Ok(group.key)
			})
			.unwrap()
		})
		.collect();
	headers.sort();
	headers
}

pub(super) fn lite_run(
	version: Version,
	session: SinkSession,
	track: track::Subscriber,
) -> (TrackRun, Writer<crate::transport::boxed::SendStream, Version>, Log) {
	let log = Log::default();
	let writer = Writer::new(
		crate::transport::boxed::SendStream::new(SinkSend::new(log.clone())),
		version,
	);
	let steer = kio::Producer::new(Steer::default());
	let ctx = Subscription {
		session: crate::driver::Transport::new(session.clone()),
		id: 0,
		track_name: "test".into(),
		priority: PriorityQueue::default(),
		publisher: 0,
		group: None,
		steer: steer.consume(),
		steer_seen: Steer::default(),
		version,
		stamp: Stamp::new(Version::Lite06, Some(crate::Timescale::MILLI)),
		outcomes: Default::default(),
		object_records: false,
		meta: false,
	};
	let start_range = if version.has_ranges() {
		lite::Range {
			start: Some(lite::Anchor::Time(0)),
			end: None,
			..lite::Range::OPEN
		}
	} else {
		lite::Range::span(Some(0), 0, None, None)
	};
	let bounds = Bounds::new(&[start_range], None);
	(
		TrackRun::new(ctx, track, bounds, 0, (steer, Steerings::default())),
		writer,
		log,
	)
}

/// [`lite07_run`] with the SUBSCRIBE asking for `ranges` on `track`.
fn lite07_run_ranges(
	track: &track::Producer,
	ranges: &[lite::Range],
) -> (TrackRun, Writer<crate::transport::boxed::SendStream, Version>, Log) {
	let bounds = Bounds::new(ranges, None);
	// The ranges as the SUBSCRIBE asked them: on lite-07 only a live join's own max expires a group.
	let subscriber = track.subscribe(track::Subscription::default().with_ranges(bounds.ranges.iter().copied()));
	let (mut run, writer, log) = lite07_run(SinkSession::new(Log::default()), subscriber);
	asked(&mut run, &bounds.ranges);
	run.steerings = Steerings::new(Version::Lite07, ranges);
	(run, writer, log)
}

/// Make `run` answer a SUBSCRIBE that carried `ranges`, as [`TrackRun::new`] does.
fn asked(run: &mut TrackRun, ranges: &[crate::track::Range]) {
	run.initial = ranges.len() as u64;
	run.requested = Requested::new((0..).zip(ranges.iter().copied()));
	run.answer = Answer::new(run.ctx.version);
	if let Some(answer) = run.answer.ranges() {
		for (id, range) in (0..).zip(ranges) {
			answer.ask(id, Unstarted::new(range, false, range.end.is_none()));
		}
	}
	run.unpinned = Unpinned::default();
	for (id, range) in (0..).zip(ranges) {
		run.unpinned.insert(id, due(range, false));
	}
}

/// [`lite_run`] with the SUBSCRIBE naming group `start`.
fn lite_run_from(
	version: Version,
	track: track::Subscriber,
	start: u64,
) -> (TrackRun, Writer<crate::transport::boxed::SendStream, Version>, Log) {
	let (run, writer, log) = lite_run(version, SinkSession::new(Log::default()), track);
	let bounds = Bounds::new(&[lite::Range::span(Some(start), 0, None, None)], None);
	(
		TrackRun::new(run.ctx, run.track, bounds, start, (run.steer_tx, run.steerings)),
		writer,
		log,
	)
}

#[kio::test]
async fn wanted_updates_ignore_stale_groups_and_recheck_the_ratio() {
	let track = track::Producer::new(
		Arc::new(broadcast::Info::default()),
		"refresh",
		track::Info::default().with_refresh(crate::track::Refresh::default().with_ratio(1)),
	);
	let subscriber = track.subscribe(None);
	let (mut run, _, _) = lite_run(Version::Lite07, SinkSession::new(Log::default()), subscriber);
	let mut group = track.append_next().unwrap();
	group
		.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), &b"key"[..]))
		.unwrap();
	group
		.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), &b"more"[..]))
		.unwrap();
	group.finish().unwrap();
	let update = |wanted_group| lite::SubscribeUpdate {
		wanted_group,
		priority: 0,
		max_delay: Some(Duration::ZERO),
		ranges: vec![lite::Range::span(None, 0, None, None)],
		order: Order::Descending,
	};
	run.replace(update(Some(0)));
	assert_eq!(track.demand().wanted_start(), Some(0), "stale request is not a join");
	run.replace(update(Some(1)));
	assert_eq!(track.demand().wanted_start(), Some(1));
	let mut group = track.append_next().unwrap();
	group
		.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), &b"key"[..]))
		.unwrap();
	group.finish().unwrap();
	run.replace(update(Some(1)));
	assert_eq!(
		track.demand().wanted_start(),
		Some(1),
		"answered request stays answered"
	);
	run.replace(update(Some(2)));
	assert_eq!(track.demand().wanted_start(), Some(1), "new hop judges its own ratio");
}

fn write_group(track: &mut track::Producer, key: u64, millis: u64) {
	let mut group = track.create_empty(group::Info { start: key }).unwrap();
	group
		.write_frame(Frame::new(Timestamp::from_millis(millis).unwrap(), b"x".as_slice()))
		.unwrap();
	group.finish().unwrap();
}

/// A datagram sender for subscription 0 on `session`, stamping in milliseconds.
fn datagram_send(version: Version, session: impl crate::transport::poll::Boxable) -> DatagramSend {
	let session = crate::driver::Transport::new(session);
	let group = session.send_group(crate::priority::group(3, 0));
	DatagramSend {
		session,
		id: 0,
		version,
		stamp: Stamp::new(version, Some(crate::Timescale::MILLI)).unwrap(),
		publisher: 0,
		group,
		stats: crate::stats::Scope::default(),
		end: 0,
	}
}

/// The sender, boxed adapter and memory queue must all retain the same allocation.
#[kio::test]
async fn datagram_payload_stays_shared_until_received() {
	for version in [Version::Lite05, Version::Lite06, Version::Lite07] {
		let (a, b) = crate::transport::memory::pair(Default::default());
		let mut send = datagram_send(version, Arc::new(a));
		let payload = bytes::Bytes::from(vec![7; 1024]);
		send.send(crate::datagram::Datagram::new(Timestamp::ZERO, payload.clone()), None)
			.unwrap();
		assert!(!payload.is_unique(), "{version} copied the payload");
		let Poll::Ready(Ok(body)) = b.poll_recv_datagram(&kio::Waiter::noop()) else {
			panic!("missing datagram")
		};
		assert!(payload.is_unique());
		assert_eq!(lite::Datagram::decode(body, version).unwrap().payload, payload);
	}
}

/// The encoded body must fit both the wire cap and the transport's smaller limit.
#[kio::test]
async fn datagrams_fit_the_wire_and_transport_limits() {
	for version in [Version::Lite05, Version::Lite06, Version::Lite07] {
		for transport in [900usize, 1200, 1400] {
			for size in [899usize, 900, 901, 1199, 1200, 1201] {
				let session = SinkSession::new(Log::default()).with_datagrams(transport);
				let log = session.log.clone();
				// Three one-byte fields: lite-07's type, subscribe, and timestamp, or the
				// older subscribe, sequence, and timestamp.
				let header = 3;
				datagram_send(version, session)
					.send(
						crate::datagram::Datagram::new(Timestamp::ZERO, vec![0; size - header]),
						None,
					)
					.unwrap();
				assert_eq!(
					log.datagrams.lock().unwrap().len(),
					usize::from(size <= transport.min(1200)),
					"{version}: body {size}, transport {transport}"
				);
			}
		}
	}
}

/// A datagram a lite-05/06 hop delivered under a sequence goes out under it again, so two
/// payloads at one tick stay distinct; any other takes its unrescaled timestamp key, so
/// microsecond datagrams never collide on one millisecond.
#[kio::test]
async fn legacy_sequences_survive_a_hop_and_derive_from_the_unrescaled_key() {
	for version in [Version::Lite05, Version::Lite06] {
		let session = SinkSession::new(Log::default()).with_datagrams(1200);
		let log = session.log.clone();
		let mut send = datagram_send(version, session);
		let tick = Timestamp::new(7, crate::Timescale::MILLI).unwrap();
		for (payload, wire) in [("a", Some(1)), ("b", Some(2))] {
			send.send(crate::datagram::Datagram::new(tick, payload), wire).unwrap();
		}
		let micros = Timestamp::new(1_234_567, crate::Timescale::MICRO).unwrap();
		send.send(crate::datagram::Datagram::new(micros, "c"), None).unwrap();

		let sent: Vec<_> = log
			.datagrams
			.lock()
			.unwrap()
			.iter()
			.map(|body| lite::Datagram::decode(body.clone(), version).unwrap())
			.map(|body| (body.sequence, body.timestamp))
			.collect();
		assert_eq!(
			sent,
			[(Some(1), 7), (Some(2), 7), (Some(1_234_567), 1_234)],
			"{version}"
		);
		// The end declares the highest sequence, and drops everything below it.
		let (end, span) = DatagramEnd(send.end).settle(0);
		assert_eq!(end, 1_234_568);
		assert_eq!(span, Some(0..1_234_568));
	}
}

/// A datagram track that ends before its stream track keeps the keys it sent for the
/// stream's end, so a client that took a datagram never sees an end at or below it.
#[kio::test]
async fn legacy_datagram_keys_outlive_their_track() {
	let mut producer = datagram::Info::default()
		.with_timescale(crate::Timescale::MILLI)
		.produce("events");
	let session = SinkSession::new(Log::default()).with_datagrams(1200);
	let mut legacy = LegacyDatagrams {
		demand: false,
		id: 0,
		priority: 0,
		timescale: Some(crate::Timescale::MILLI),
		phase: DatagramPhase::Sending {
			consumer: producer.consume(),
			send: datagram_send(Version::Lite06, session),
		},
	};
	producer
		.write(crate::datagram::Datagram::new(
			Timestamp::new(20, crate::Timescale::MILLI).unwrap(),
			"d",
		))
		.unwrap();
	let waiter = kio::Waiter::noop();
	assert_eq!(legacy.poll_next(&waiter), Poll::Ready(true));
	producer.finish();
	assert_eq!(legacy.poll_next(&waiter), Poll::Ready(false));
	assert!(
		matches!(legacy.phase, DatagramPhase::Ended { end: 21 }),
		"the ended track's demand is released"
	);
	assert_eq!(legacy.poll_next(&waiter), Poll::Ready(false));
	// The stream ends at 5 while key 20 went out: the end covers it, and drops what's above 5.
	assert_eq!(legacy.settle(5), (21, Some(5..21)));
}

/// SUBSCRIBE_END covers the highest datagram key, and drops everything above the stream's own
/// end, but never a key below it, which the stream's groups may still be in flight at.
#[test]
fn datagram_end_settles_above_the_streams_end() {
	assert_eq!(DatagramEnd(0).settle(4), (4, None));
	assert_eq!(DatagramEnd(13).settle(4), (13, Some(4..13)));
	// A key below the stream's end opens nothing above it.
	assert_eq!(DatagramEnd(3).settle(4), (4, None));
	// A stream end past every datagram key stays the end, with nothing to drop.
	assert_eq!(DatagramEnd(13).settle(20), (20, None));
}

/// A datagram goes in its subscription's send group, newest first.
#[kio::test]
async fn datagrams_rank_within_their_subscription() {
	let session = SinkSession::new(Log::default()).with_groups().with_datagrams(1200);
	let log = session.log.clone();
	let mut send = datagram_send(Version::Lite07, session);
	for key in [4, 9] {
		send.send(
			crate::datagram::Datagram::new(Timestamp::new(key, crate::Timescale::MILLI).unwrap(), "d"),
			None,
		)
		.unwrap();
	}
	assert_eq!(
		log.datagram_ranks(),
		[4, 9].map(|key| (Some(0), crate::priority::in_group(key, 0, Order::Descending)))
	);

	// Without send groups, the rank goes alone.
	let session = SinkSession::new(Log::default()).with_datagrams(1200);
	let log = session.log.clone();
	datagram_send(Version::Lite07, session)
		.send(
			crate::datagram::Datagram::new(Timestamp::new(4, crate::Timescale::MILLI).unwrap(), "d"),
			None,
		)
		.unwrap();
	assert_eq!(
		log.datagram_ranks(),
		[(None, crate::priority::in_group(4, 0, Order::Descending))]
	);
}

/// On a transport with send groups, a subscription opens one at its priority and its
/// group streams join it, ranked newest first by key alone: the session-wide queue
/// takes no part. A SUBSCRIBE_UPDATE moves the group once, and an order flip re-stamps
/// the open streams.
#[kio::test]
async fn grouped_streams_rank_within_their_subscription() {
	let mut track = track_producer("test");
	// Old groups stay worth sending, so both are in flight at once.
	let subscriber = track.subscribe(track::Subscription::default().with_max(Duration::from_secs(3600)));
	let session = SinkSession::new(Log::default()).with_groups().with_unacked_fin();
	let log = session.log.clone();
	let (mut run, mut writer, _) = lite_run(Version::Lite06, session.clone(), subscriber);
	run.ctx.group = crate::transport::poll::Session::send_group(&run.ctx.session, 3);

	write_group(&mut track, 0, 0);
	write_group(&mut track, 1, 1);
	{
		let mut poll = std::pin::pin!(kio::wait(|waiter| run.poll(&mut writer, waiter)));
		assert!(futures_util::poll!(poll.as_mut()).is_pending());
	}
	assert_eq!(log.groups(), [(0, 3)]);
	assert_eq!(
		log.joins(),
		[(0, 0), (1, 0)],
		"each stream joins the subscription's group"
	);
	assert_eq!(log.orders(), [(0, 3), (1, 1)], "newer groups first");
	assert!(log.priorities().is_empty(), "the session queue ranks no stream");

	run.replace(lite::SubscribeUpdate {
		wanted_group: None,
		order: Order::Ascending,
		priority: 7,
		max_delay: Some(Duration::ZERO),
		ranges: vec![lite::Range::span(None, 0, None, None)],
	});
	{
		let mut poll = std::pin::pin!(kio::wait(|waiter| run.poll(&mut writer, waiter)));
		assert!(futures_util::poll!(poll.as_mut()).is_pending());
	}
	assert_eq!(
		log.groups(),
		[(0, 3), (0, crate::priority::group(7, 0))],
		"one move for the subscription"
	);
	let mut flipped = log.orders()[2..].to_vec();
	flipped.sort();
	// Stream 0 carries group 1, which went first.
	assert_eq!(flipped, [(0, -1), (1, 1)], "older groups first");
}

/// A group with more frames ready than one poll's budget drains over several polls,
/// so a sibling (the transport's driver, say) runs in between.
#[kio::test]
async fn a_long_group_drains_within_the_budget() {
	/// `GroupServe`'s passes per poll; each writes at most one frame.
	const BUDGET: usize = 32;
	const FRAMES: usize = 4_000;
	const PAYLOAD: usize = 100;

	type Task = Box<dyn FnMut(&kio::Waiter) -> Poll<()>>;

	let track = track_producer("test");
	let subscriber = track.subscribe(track::Subscription::default().with_max(Duration::from_secs(3600)));
	let log = Log::default();
	let (mut run, mut writer, _) = lite07_run(SinkSession::new(log.clone()).with_unacked_fin(), subscriber);

	let mut group = track.create_empty(group::Info { start: 0 }).unwrap();
	for millis in 0..FRAMES as u64 {
		group
			.write_frame(Frame::new(Timestamp::from_millis(millis).unwrap(), vec![0u8; PAYLOAD]))
			.unwrap();
	}
	group.finish().unwrap();

	let mut tasks: kio::Tasks<Task> = kio::Tasks::new();
	let turns = Arc::new(AtomicU64::new(0));
	let counted = turns.clone();
	tasks.push(Box::new(move |waiter: &kio::Waiter| {
		counted.fetch_add(1, Ordering::Relaxed);
		waiter.waker().wake_by_ref();
		Poll::Pending
	}));
	tasks.push(Box::new(move |waiter: &kio::Waiter| {
		run.poll(&mut writer, waiter).map(|res| res.expect("serve"))
	}));

	// A frame's header takes well under a payload more, and a poll may also flush what
	// the last one buffered.
	let most = 2 * (BUDGET + 1) * 2 * PAYLOAD;
	let mut polls = 0;
	kio::wait(|owner| {
		if log.writes.lock().unwrap().len() >= FRAMES * PAYLOAD {
			return Poll::Ready(());
		}
		let before = log.writes.lock().unwrap().len();
		assert!(tasks.poll(owner).is_pending(), "the serve never ends");
		polls += 1;
		let wrote = log.writes.lock().unwrap().len() - before;
		assert!(wrote <= most, "one poll wrote {wrote} bytes");
		assert_eq!(turns.load(Ordering::Relaxed), polls, "the sibling missed a turn");
		assert!(polls <= FRAMES as u64, "the serve stalled");
		Poll::Pending
	})
	.await;
}

/// SUBSCRIBE_START tells the subscriber where each range's start landed, which a live join
/// or time start leaves it no way to work out from the groups it receives.
#[kio::test]
async fn lite07_start_names_each_resolved_range_start() {
	use crate::track::Range;

	let mut track = track_producer("test");
	for key in 0..5 {
		write_group(&mut track, key * 1000, key * 1000);
	}
	let ranges = track::Subscription::default()
		.with_ranges([
			// At the latest group, at 4 s.
			Range::from(crate::track::Start::LATEST),
			Range {
				start: crate::track::Start::Time(1500),
				end: Some(1999),
				..Default::default()
			},
			// Empty, so it starts nowhere.
			Range::EMPTY,
			// Empty only once its join resolves to group 4000.
			Range {
				start: crate::track::Start::LATEST,
				end: Some(1999),
				..Default::default()
			},
			// Back to the oldest group, though its max age expired it.
			Range::from(crate::track::Start::live(Some(Duration::from_secs(1)))),
		])
		.ranges;
	let subscriber = track.subscribe(track::Subscription::default().with_ranges(ranges.clone()));
	let (mut run, mut writer, log) = lite07_run(SinkSession::new(Log::default()), subscriber);
	asked(&mut run, &ranges);
	let mut run = std::pin::pin!(kio::wait(move |waiter| run.poll(&mut writer, waiter)));
	assert!(futures_util::poll!(run.as_mut()).is_pending());

	let writes = log.writes.lock().unwrap().clone();
	let mut buf = writes.as_slice();
	let mut sent = Vec::new();
	while !buf.is_empty() {
		let (msg, size) = lite::SubscribeResponse::decode_slice(buf, Version::Lite07).unwrap();
		buf = &buf[size..];
		sent.push(msg);
	}
	assert_eq!(
		starts(&sent),
		[(0, Some(4000)), (1, Some(1000)), (2, None), (3, None), (4, Some(0))]
	);
}

/// A scoped drop of an aborted successor lets a warm copy re-advertise its held history.
#[kio::test]
async fn lite07_re_advertises_held_history_after_an_aborted_successor() {
	let mut track = track_producer("test");
	track.received();
	track.anchored();
	write_group(&mut track, 0, 0);
	let successor = track.create_empty(group::Info { start: 2_000 }).unwrap();
	successor.abort();
	track.set_idle();
	track.judge_under(Duration::from_secs(1));
	track
		.set_live(Some(track::Position::group(2_000)), Some(false), Some(0))
		.unwrap();
	track.skip_groups(1..2_000);
	track.drop_received(2_000..2_001, Vec::new());

	let ranges = [
		live_at(Duration::from_secs(1), 0, Order::Descending),
		history_at(0, Order::Descending),
	];
	let bounds = Bounds::new(&ranges, None);
	let subscriber = track.subscribe(track::Subscription::default().with_ranges(bounds.ranges.iter().copied()));
	let session = Log::default();
	let (mut run, mut writer, log) = lite07_run(SinkSession::new(session.clone()), subscriber);
	asked(&mut run, &bounds.ranges);
	run.steerings = Steerings::new(Version::Lite07, &ranges);
	settle_run(&mut run, &mut writer).await;
	let sent = responses(&mut writer, &log).await;
	assert_eq!(starts(&sent), [(0, Some(0)), (1, Some(0))]);
	assert_eq!(group_headers(&session, Version::Lite07), [0]);
}

/// An absent history group never becomes a fabricated start after an aborted successor.
#[kio::test]
async fn lite07_does_not_fabricate_history_after_an_aborted_successor() {
	let mut track = track_producer("test");
	track.received();
	track.anchored();
	let successor = track.create_empty(group::Info { start: 2_000 }).unwrap();
	successor.abort();
	track.set_idle();
	track.judge_under(Duration::from_secs(1));
	track
		.set_live(Some(track::Position::group(2_000)), Some(false), Some(0))
		.unwrap();
	track.skip_groups(1..2_000);
	track.drop_received(2_000..2_001, Vec::new());

	let ranges = [
		live_at(Duration::from_secs(1), 0, Order::Descending),
		history_at(0, Order::Descending),
	];
	let bounds = Bounds::new(&ranges, None);
	let subscriber = track.subscribe(track::Subscription::default().with_ranges(bounds.ranges.iter().copied()));
	let session = Log::default();
	let (mut run, mut writer, log) = lite07_run(SinkSession::new(session.clone()), subscriber);
	asked(&mut run, &bounds.ranges);
	run.steerings = Steerings::new(Version::Lite07, &ranges);
	settle_run(&mut run, &mut writer).await;
	let sent = responses(&mut writer, &log).await;
	assert_eq!(starts(&sent), [], "sent={sent:?}");
	assert!(group_headers(&session, Version::Lite07).is_empty());
}

/// A time range ending before the first group held, or a relay's probe of one time, starts
/// at its time, never below it: a start at or before the time names the group containing it.
/// So it does whether nothing accounts for the keys below that group or the producer
/// skipped them, and whether the SUBSCRIBE carried the range or an update added it.
#[kio::test]
async fn lite07_a_time_range_ending_before_every_group_starts_at_its_time() {
	use crate::track::Range;

	let time = |end| lite::Range {
		start: Some(lite::Anchor::Time(5)),
		end: Some(lite::Anchor::Time(end)),
		..lite::Range::OPEN
	};
	for skipped in [false, true] {
		let mut track = track_producer("test");
		for key in [10, 11] {
			match skipped {
				true => {
					let frame = Frame::new(Timestamp::from_millis(key).unwrap(), b"x".as_slice());
					track.append_group(frame).unwrap().finish().unwrap();
				}
				false => write_group(&mut track, key, key),
			}
		}
		let ranges = track::Subscription::default()
			.with_ranges([
				Range {
					start: crate::track::Start::Time(5),
					end: Some(8),
					..Default::default()
				},
				Range {
					start: crate::track::Start::Time(5),
					end: Some(5),
					..Default::default()
				},
			])
			.with_max(Duration::from_secs(3600))
			.ranges;
		let subscriber = track.subscribe(track::Subscription::default().with_ranges(ranges.clone()));
		let _finished = track.finish().unwrap();
		let (mut run, mut writer, log) = lite07_run(SinkSession::new(Log::default()), subscriber);
		asked(&mut run, &ranges);
		let _ = futures_util::poll!(std::pin::pin!(kio::wait(|waiter| run.poll(&mut writer, waiter))));
		assert_eq!(
			starts(&responses(&mut writer, &log).await),
			[(0, Some(5)), (1, Some(5))],
			"carried, skipped {skipped}"
		);
		let live = [(0, time(8)), (1, time(5))];
		run.update(lite07_add(&run, &live, 2, &[time(8), time(5)]));
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		let added: Vec<_> = (starts(&responses(&mut writer, &log).await).into_iter())
			.filter(|(id, _)| *id >= 2)
			.collect();
		assert_eq!(added, [(2, Some(5)), (3, Some(5))], "added, skipped {skipped}");
	}
}

/// Every response a run loop's subscribe stream carried, once flushed.
async fn responses(
	writer: &mut Writer<crate::transport::boxed::SendStream, Version>,
	log: &Log,
) -> Vec<lite::SubscribeResponse> {
	kio::wait(|waiter| writer.poll_flush(waiter)).await.unwrap();
	let writes = log.writes.lock().unwrap().clone();
	let mut buf = writes.as_slice();
	let mut responses = Vec::new();
	while !buf.is_empty() {
		let (msg, size) = lite::SubscribeResponse::decode_slice(buf, Version::Lite07).unwrap();
		buf = &buf[size..];
		responses.push(msg);
	}
	responses
}

/// Where each SUBSCRIBE_START in `responses` says its range starts, by Range ID.
fn starts(responses: &[lite::SubscribeResponse]) -> Vec<(u64, Option<u64>)> {
	(responses.iter())
		.filter_map(|msg| match msg {
			lite::SubscribeResponse::Start(start) => Some((start.id, start.start)),
			_ => None,
		})
		.collect()
}

/// A lite-07 update that keeps the ranges of `live` and adds `added`, each taking the next
/// Range ID from `next`: every other range `run` holds is retired.
fn lite07_add(run: &TrackRun, live: &[(u64, lite::Range)], next: u64, added: &[lite::Range]) -> LiveUpdate {
	let kept: Vec<u64> = live.iter().map(|(id, _)| *id).collect();
	lite::SubscribeUpdate {
		wanted_group: None,
		priority: 0,
		max_delay: Some(Duration::from_secs(3600)),
		ranges: lite::Applied::Edit {
			retired: run
				.requested
				.ranges
				.keys()
				.filter(|id| !kept.contains(id))
				.copied()
				.collect(),
			added: (next..).zip(added.iter().copied()).collect(),
			retuned: Vec::new(),
		},
		order: Order::Descending,
	}
}

/// An update to `version` that keeps the one range the subscription holds, `range`.
fn kept_range(version: Version, range: lite::Range) -> lite::Applied {
	match version.has_ranges() {
		true => lite::Applied::Edit {
			retired: Vec::new(),
			added: Vec::new(),
			retuned: Vec::new(),
		},
		false => lite::Applied::Replace(vec![(0, range)]),
	}
}

/// A lite-07 update that adds or retires a range starting partway through a group moves
/// that group's frame start with it, and another range covering the group serves it whole.
#[kio::test]
async fn lite07_an_edit_moves_frame_starts_with_its_ranges() {
	let track = track::Producer::new(Arc::new(broadcast::Info::default()), "test", track::Info::default());
	let (mut run, _, _) = lite07_run(SinkSession::new(Log::default()), track.subscribe(None));
	let edit = |retired: &[u64], added: &[(u64, lite::Range)]| lite::SubscribeUpdate {
		wanted_group: None,
		priority: 0,
		max_delay: Some(Duration::from_secs(3600)),
		ranges: lite::Applied::Edit {
			retired: retired.to_vec(),
			added: added.to_vec(),
			retuned: Vec::new(),
		},
		order: Order::Descending,
	};
	let resume = lite::Range::span(Some(5), 2, None, None);
	run.update(edit(&[0], &[(1, resume)]));
	assert_eq!(run.frames.start(5), 2, "an added position");
	run.update(edit(&[], &[(2, lite::Range::span(Some(3), 0, None, None))]));
	assert_eq!(run.frames.start(5), 0, "another range covers the group");
	run.update(edit(&[2], &[]));
	assert_eq!(run.frames.start(5), 2, "the covering range retired");
	run.update(edit(&[], &[(1, lite::Range::span(Some(5), 0, None, None))]));
	assert_eq!(run.frames.start(5), 0, "replaced by a whole group");
	run.update(edit(&[], &[(1, resume)]));
	run.update(edit(&[1], &[(3, lite::Range::span(Some(4), 0, None, None))]));
	assert_eq!(run.frames.start(5), 0, "the position retired");
}

/// A live join added behind the SUBSCRIBE's start reports where it was placed, even when a
/// later update lands before its SUBSCRIBE_START goes out: the update leaves it a live
/// join, never pinned to a time start, which would turn its groups into history.
#[kio::test]
async fn lite07_a_join_updated_before_its_report_keeps_its_start() {
	let mut track = track_producer("test");
	for key in 0..5 {
		write_group(&mut track, key * 1000, key * 1000);
	}
	let first = lite::Range::span(Some(4000), 0, None, None);
	let subscriber = track.subscribe(
		track::Subscription::default()
			.with_max(Duration::from_secs(3600))
			.with_range(4000..),
	);
	let (mut run, mut writer, log) = lite_run_from(Version::Lite07, subscriber, 4000);

	// A live join reaches back to group 0, before delivery.
	let back = lite::Range {
		start: Some(lite::Anchor::live(None)),
		end: None,
		..lite::Range::OPEN
	};
	run.update(lite07_add(&run, &[(0, first)], 1, &[back]));
	// Before any SUBSCRIBE_START, another update leaves the join live.
	run.update(lite07_add(
		&run,
		&[(0, first), (1, back)],
		2,
		&[lite::Range::span(Some(9000), 0, None, None)],
	));
	assert_eq!(
		run.track.subscription().ranges[1].start,
		crate::track::Start::live(None),
		"still a live join"
	);
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	let started: Vec<_> = starts(&responses(&mut writer, &log).await)
		.into_iter()
		.filter(|(id, _)| *id == 1)
		.map(|(_, start)| start)
		.collect();
	assert_eq!(started, [Some(0)]);
}

/// An added live join reaching back past groups its max already expired starts where it
/// was placed, and names the expired groups in SUBSCRIBE_OLD under its max, so a reader
/// that widens the max asks for them again.
#[kio::test]
async fn lite07_an_added_join_names_the_groups_its_max_expired() {
	let mut track = track_producer("test");
	for key in 0..5 {
		write_group(&mut track, key * 1000, key * 1000);
	}
	let first = lite::Range::span(Some(0), 0, Some(0), None);
	let subscriber = track.subscribe(
		track::Subscription::default()
			.with_max(Duration::from_secs(3600))
			.with_range(0..1),
	);
	let (mut run, mut writer, log) = lite07_run(SinkSession::new(Log::default()), subscriber);
	while run.answer.resolved().is_none() {
		assert!(run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready());
	}

	// It reaches back to group 0, but groups 0 and 1 can present nothing within 1.5 s of the
	// 4 s edge.
	let back = lite::Range {
		start: Some(lite::Anchor::live(Some(Duration::from_millis(1500)))),
		end: None,
		..lite::Range::OPEN
	};
	run.update(lite07_add(&run, &[(0, first)], 1, &[back]));
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	let responses = responses(&mut writer, &log).await;
	let started: Vec<_> = starts(&responses).into_iter().filter(|(id, _)| *id == 1).collect();
	assert_eq!(started, [(1, Some(0))]);
	let old: Vec<_> = (responses.iter())
		.filter_map(|msg| match msg {
			lite::SubscribeResponse::Old(old) => Some((old.groups.clone(), old.max_age)),
			_ => None,
		})
		.collect();
	assert_eq!(old, [(1000..1001, Duration::from_millis(1500))], "{responses:?}");
}

/// Write `count` whole groups end to end, each spanning `span` starts.
fn write_spans(track: &track::Producer, count: u64, span: u64) {
	for key in (0..count).map(|n| n * span) {
		let at = Timestamp::from_millis(key).unwrap();
		let mut group = track.append_empty(at).unwrap();
		group.write_frame(Frame::new(at, b"x".as_slice())).unwrap();
		group.finish_at(key + span).unwrap();
	}
}

/// A live join starts at the oldest group held, so a track switched back to owes a verdict on
/// all it sent before. The expired groups touch, so one OLD names them, rather than an OLD and
/// a SKIP each: a burst that grows with the history delays the media beside it.
#[kio::test]
async fn lite07_a_live_join_names_the_expired_history_in_one_old() {
	let track = track_producer("test");
	write_spans(&track, 200, 100);
	let join = live_at(Duration::from_millis(250), 0, Order::Descending);
	let (mut run, mut writer, log) = lite07_run_ranges(&track, &[join]);
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	let mut named = holes(&mut writer, &log).await;
	// The groups the join still serves may each skip the starts inside their own span.
	named.retain(|(kind, run)| !(*kind == "skip" && run.start > 19_600));
	assert_eq!(named, [("old", 0..19_600)]);
}

/// As above for a join added once delivery started, whose expired groups are named as they are
/// read: each step names a run of them, not one group.
#[kio::test]
async fn lite07_an_added_join_names_the_expired_history_in_runs() {
	const GROUPS: u64 = 200;
	let track = track_producer("test");
	write_spans(&track, GROUPS, 100);
	let first = lite::Range::span(Some(0), 0, Some(0), None);
	let (mut run, mut writer, log) = lite07_run_ranges(&track, &[first]);
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	assert_eq!(holes(&mut writer, &log).await, []);

	let join = live_at(Duration::from_millis(250), 0, Order::Descending);
	run.update(lite07_add(&run, &[(0, first)], 1, &[join]));
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	let named = holes(&mut writer, &log).await;
	// Each start up to the first group the join leaves fresh once, whichever message names it: a step
	// or two may skip the starts inside a group before the read reaches it.
	let mut runs: Vec<_> = named.iter().map(|(_, run)| run.clone()).collect();
	runs.sort_by_key(|run| run.start);
	assert_eq!(runs.first().map(|run| run.start), Some(100), "{named:?}");
	assert_eq!(runs.last().map(|run| run.end), Some(19_600), "{named:?}");
	assert!(runs.windows(2).all(|pair| pair[0].end == pair[1].start), "{named:?}");
	assert!(named.len() as u64 <= GROUPS / 10, "{named:?}");
}

/// Verdicts that differ, or that leave a start nothing gave up between them, keep their own
/// messages.
#[kio::test]
async fn lite07_only_touching_runs_of_one_verdict_share_a_message() {
	let mut track = track_producer("test");
	track.received();
	let (mut run, mut writer, log) = lite07_run_ranges(&track, &[lite::Range::OPEN]);
	write_group(&mut track, 0, 0);
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	track.give_up(1..3, Hole::Drop);
	track.skip_groups(3..5);
	track.give_up(6..8, Hole::Drop);
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	assert_eq!(
		holes(&mut writer, &log).await,
		[("drop", 1..3), ("skip", 3..5), ("drop", 6..8)]
	);
}

/// A range an update adds learns where it starts from SUBSCRIBE_START, after
/// SUBSCRIBE_START, and keeps that start however many later updates leave it live.
#[kio::test]
async fn lite07_an_added_range_reports_its_start_and_keeps_it() {
	let mut track = track_producer("test");
	for key in 0..5 {
		write_group(&mut track, key * 1000, key * 1000);
	}
	// Bounded below the groups the added range reaches, so its start is its own.
	let first = lite::Range::span(Some(0), 0, Some(0), None);
	let subscriber = track.subscribe(
		track::Subscription::default()
			.with_max(Duration::from_secs(3600))
			.with_range(0..1),
	);
	let (mut run, mut writer, log) = lite07_run(SinkSession::new(Log::default()), subscriber);
	while run.answer.resolved().is_none() {
		assert!(run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready());
	}

	// A live join at the latest group, at 4 s.
	let back = lite::Range {
		start: Some(lite::Anchor::live(Some(Duration::ZERO))),
		end: None,
		..lite::Range::OPEN
	};
	let join = |update: LiveUpdate| update;
	let live = [(0, first)];
	run.update(join(lite07_add(&run, &live, 1, &[back])));
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	let started = starts(&responses(&mut writer, &log).await);
	assert_eq!(started, [(0, Some(0)), (1, Some(4000))]);

	// Newer groups arrive, and another update leaves the range live: it still starts at 4 s.
	for key in 5..8 {
		write_group(&mut track, key * 1000, key * 1000);
	}
	let live = [(0, first), (1, back)];
	run.update(join(lite07_add(
		&run,
		&live,
		2,
		&[lite::Range::span(Some(9000), 0, None, None)],
	)));
	let resolved = run.track.resolved_range(1).map(|r| (r.start, r.end));
	assert_eq!(resolved, Some((4000, None)), "the update kept where it started");
	// The model keeps it a live join, placed by its Range ID rather than pinned to a time
	// start, so its groups stay live ones that expire past its max age.
	assert_eq!(
		run.track.subscription().ranges[1],
		track::Range {
			start: crate::track::Start::LATEST,
			end: None,
			..Default::default()
		}
	);
}

/// A time start serves the group it resolved to once an update leaves it live, though that
/// group starts below the time.
#[kio::test]
async fn lite07_a_time_start_serves_the_group_it_resolved_to() {
	let mut track = track_producer("test");
	write_group(&mut track, 4000, 4000);
	write_group(&mut track, 6000, 6000);
	let served = lite::Range::span(Some(6000), 0, Some(6000), None);
	let subscriber = track.subscribe(
		track::Subscription::default()
			.with_max(Duration::from_secs(3600))
			.with_range(6000..6001),
	);
	let session = Log::default();
	let (mut run, mut writer, _log) = lite07_run(SinkSession::new(session.clone()), subscriber);
	while run.answer.resolved().is_none() {
		assert!(run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready());
	}
	// 4.5 s falls in the group at 4 s.
	let time = lite::Range {
		start: Some(lite::Anchor::Time(4500)),
		end: None,
		..lite::Range::OPEN
	};
	run.update(lite07_add(&run, &[(0, served)], 1, &[time]));
	let live = [(0, served), (1, time)];
	run.update(lite07_add(
		&run,
		&live,
		2,
		&[lite::Range::span(Some(9000), 0, None, None)],
	));
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	let served: Vec<u64> = group_headers(&session, Version::Lite07);
	assert!(served.contains(&4000), "served {served:?}");
}

/// On the track's own publisher, a range an update adds below where delivery started starts
/// at the first group it holds there, and serves them: a relay's fill reaching back past its
/// live join asks for history only the source may still hold, so answering it with no start
/// would have the relay give up groups the publisher has. One inside a group's span has
/// none to deliver, wherever delivery starts.
#[kio::test]
async fn lite07_an_added_range_below_delivery_starts_where_the_source_holds_it() {
	let track = track_producer("test");
	// Each group is held whole, so its span is known.
	for start in [0, 1000, 2000, 3000] {
		let mut group = track.create_empty(group::Info { start }).unwrap();
		group
			.write_frame(Frame::new(Timestamp::from_millis(start).unwrap(), b"x".as_slice()))
			.unwrap();
		group.finish_at(start + 1000).unwrap();
	}
	let live = lite::Range::span(Some(3000), 0, None, None);
	let subscriber = track.subscribe(
		track::Subscription::default()
			.with_max(Duration::from_secs(3600))
			.with_range(3000..),
	);
	let session = Log::default();
	let (run, mut writer, log) = lite07_run(SinkSession::new(session.clone()), subscriber);
	let bounds = Bounds::new(&[live], None);
	// A lite-07 cursor's floor is 0: SUBSCRIBE_START says where delivery starts.
	let mut run = TrackRun::new(run.ctx, run.track, bounds, 0, (run.steer_tx, run.steerings));
	while run.answer.resolved().is_none() {
		assert!(run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready());
	}

	// A range inside group 1000's span, where no other group starts, has none to deliver.
	let inside = lite::Range {
		start: Some(lite::Anchor::Absolute(track::Position::group(1100))),
		end: Some(lite::Anchor::Absolute(track::Position::group(1200))),
		..lite::Range::OPEN
	};
	run.update(lite07_add(&run, &[(0, live)], 1, &[inside]));
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}

	// The groups below the live join, as a relay's fill asks for them.
	let fill = lite::Range {
		start: Some(lite::Anchor::Absolute(track::Position::group(0))),
		end: Some(lite::Anchor::Absolute(track::Position::group(3000))),
		..lite::Range::OPEN
	};
	run.update(lite07_add(&run, &[(0, live), (1, inside)], 2, &[fill]));
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	let started: Vec<_> = starts(&responses(&mut writer, &log).await)
		.into_iter()
		.filter(|(id, _)| *id != 0)
		.collect();
	assert_eq!(started, [(1, None), (2, Some(0))]);
	assert_eq!(group_headers(&session, Version::Lite07), [0, 1000, 2000, 3000]);

	// Now that delivery starts at 0, the range inside group 1000's span still has none.
	run.update(lite07_add(&run, &[(0, live), (1, inside), (2, fill)], 3, &[inside]));
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	let started = starts(&responses(&mut writer, &log).await);
	assert_eq!(started.last(), Some(&(3, None)), "{started:?}");

	// One starting inside that span and reaching past it starts at the span's end.
	let across = lite::Range {
		start: Some(lite::Anchor::Absolute(track::Position::group(1100))),
		end: Some(lite::Anchor::Absolute(track::Position::group(3000))),
		..lite::Range::OPEN
	};
	run.update(lite07_add(
		&run,
		&[(0, live), (1, inside), (2, fill), (3, inside)],
		4,
		&[across],
	));
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	let started = starts(&responses(&mut writer, &log).await);
	assert_eq!(started.last(), Some(&(4, Some(2000))), "{started:?}");
}

/// A bounded Position range starting strictly inside a whole group's span, outside every range's
/// groups, has those starts skipped while the track is live, whatever frame it names: no GROUP_END
/// on this subscription names them, and the cache's hole walk passes over the span. So a one-shot
/// SUBSCRIBE settles and closes without waiting for the track to end.
#[kio::test]
async fn lite07_a_bounded_position_inside_a_span_settles_live() {
	let at = |group, frame| Some(lite::Anchor::Absolute(track::Position { group, frame }));
	// Inside [1000, 2000) and ending there, inside and reaching past it, and at the span's start.
	for (start, end, skipped, started) in [
		(at(1100, 0), at(1200, 0), vec![("skip", 1100..1200)], None),
		(at(1100, 2), at(1200, 0), vec![("skip", 1100..1200)], None),
		(at(1100, 0), at(3000, 0), vec![("skip", 1100..2000)], Some(2000)),
		(at(1001, 0), at(2000, 0), vec![("skip", 1001..2000)], None),
		(at(1000, 0), at(2000, 0), vec![], Some(1000)),
	] {
		let track = track_producer("test");
		for key in [0, 1000, 2000] {
			let mut group = track.create_empty(group::Info { start: key }).unwrap();
			group
				.write_frame(Frame::new(Timestamp::from_millis(key).unwrap(), b"x".as_slice()))
				.unwrap();
			group.finish_at(key + 1000).unwrap();
		}
		let range = lite::Range {
			start,
			end,
			..lite::Range::OPEN
		};
		// As the Subscribe Stream starts it: the model places the Position at its own group.
		let bounds = Bounds::new(&[range], None);
		let (run, mut writer, log) = lite07_run(SinkSession::new(Log::default()), track.subscribe(bounds.groups()));
		let mut run = TrackRun::new(run.ctx, run.track, bounds, 0, (run.steer_tx, run.steerings));
		run.set_peer_fin();
		let mut closed = false;
		for _ in 0..1000 {
			match run.poll_step(&mut writer, &kio::Waiter::noop()) {
				Poll::Ready(Ok(ControlFlow::Break(()))) => {
					closed = true;
					break;
				}
				Poll::Ready(Ok(ControlFlow::Continue(()))) => continue,
				Poll::Ready(Err(err)) => panic!("{range:?}: {err}"),
				Poll::Pending => break,
			}
		}
		let responses = responses(&mut writer, &log).await;
		let starts: Vec<_> = (responses.iter())
			.filter_map(|msg| match msg {
				lite::SubscribeResponse::Start(start) => Some(start.start),
				_ => None,
			})
			.collect();
		let holes: Vec<_> = (responses.into_iter())
			.filter_map(|msg| match msg {
				lite::SubscribeResponse::Skip(skip) => Some(("skip", skip.groups)),
				lite::SubscribeResponse::Drop(drop) => Some(("drop", drop.groups)),
				lite::SubscribeResponse::Old(old) => Some(("old", old.groups)),
				_ => None,
			})
			.collect();
		assert_eq!(starts, [started], "{range:?}");
		assert_eq!(holes, skipped, "{range:?}");
		assert!(
			closed,
			"{range:?}: the one-shot SUBSCRIBE closes while the track is live"
		);
		drop(track);
	}
}

/// Finishing an open containing group wakes a parked bounded Position request inside its span,
/// emits SUBSCRIBE_SKIP, and closes the one-shot subscription without any other track write.
#[kio::test]
async fn lite07_an_open_containing_group_wakes_a_bounded_position_on_finish() {
	let track = track_producer("test");
	let mut group = track.create_empty(group::Info { start: 1000 }).unwrap();
	group
		.write_frame(Frame::new(Timestamp::from_millis(1000).unwrap(), b"x".as_slice()))
		.unwrap();

	let range = lite::Range {
		start: Some(lite::Anchor::Absolute(track::Position { group: 1100, frame: 0 })),
		end: Some(lite::Anchor::Absolute(track::Position { group: 1200, frame: 0 })),
		..lite::Range::OPEN
	};
	let bounds = Bounds::new(&[range], None);
	let (run, mut writer, log) = lite07_run(SinkSession::new(Log::default()), track.subscribe(bounds.groups()));
	let mut run = TrackRun::new(run.ctx, run.track, bounds, 0, (run.steer_tx, run.steerings));
	run.set_peer_fin();

	{
		let mut serving = std::pin::pin!(kio::wait(|waiter| run.poll(&mut writer, waiter)));
		assert!(
			futures_util::poll!(serving.as_mut()).is_pending(),
			"group 1000 is still open so the span is not proven yet"
		);

		group.finish_at(2000).unwrap();
		serving.await.unwrap();
	}
	assert_eq!(holes(&mut writer, &log).await, [("skip", 1100..1200)]);
	drop(track);
}

/// A frame-limited range covering a group ends with bare FIN (no GROUP_END), so it must not
/// suppress SUBSCRIBE_SKIP for a second Position range strictly inside that group's span.
#[kio::test]
async fn lite07_a_frame_limited_range_does_not_suppress_inner_position_skip() {
	let track = track_producer("test");
	let mut group = track.create_empty(group::Info { start: 1000 }).unwrap();
	group
		.write_frame(Frame::new(Timestamp::from_millis(1000).unwrap(), b"a".as_slice()))
		.unwrap();
	group
		.write_frame(Frame::new(Timestamp::from_millis(1050).unwrap(), b"b".as_slice()))
		.unwrap();
	group.finish_at(2000).unwrap();

	let ranges = [
		lite::Range {
			start: Some(lite::Anchor::Absolute(track::Position { group: 1000, frame: 0 })),
			end: Some(lite::Anchor::Absolute(track::Position { group: 1000, frame: 1 })),
			..lite::Range::OPEN
		},
		lite::Range {
			start: Some(lite::Anchor::Absolute(track::Position { group: 1100, frame: 0 })),
			end: Some(lite::Anchor::Absolute(track::Position { group: 1200, frame: 0 })),
			..lite::Range::OPEN
		},
	];
	let bounds = Bounds::new(&ranges, None);
	let (run, mut writer, log) = lite07_run(SinkSession::new(Log::default()), track.subscribe(bounds.groups()));
	let mut run = TrackRun::new(run.ctx, run.track, bounds, 0, (run.steer_tx, run.steerings));
	run.set_peer_fin();

	kio::wait(|waiter| run.poll(&mut writer, waiter)).await.unwrap();
	assert_eq!(holes(&mut writer, &log).await, [("skip", 1100..1200)]);
	drop(track);
}

/// On a source with a fill handler, a range an update adds below delivery starts at its own
/// start, so a group its cache let go there is asked of the handler, not skipped past.
#[kio::test]
async fn lite07_an_added_range_below_delivery_asks_the_source_fill_handler() {
	let mut track = track_producer("test");
	let requests = track.requests();
	for key in [1000, 2000, 3000] {
		write_group(&mut track, key, key);
	}
	// The cache let group 1000 go, which the handler restores from the source's store.
	track.evict_expired_group(1000);
	let live = lite::Range::span(Some(3000), 0, None, None);
	let subscriber = track.subscribe(
		track::Subscription::default()
			.with_max(Duration::from_secs(3600))
			.with_range(3000..),
	);
	let session = Log::default();
	let (run, mut writer, log) = lite07_run(SinkSession::new(session.clone()), subscriber);
	let bounds = Bounds::new(&[live], None);
	let mut run = TrackRun::new(run.ctx, run.track, bounds, 0, (run.steer_tx, run.steerings));
	while run.answer.resolved().is_none() {
		assert!(run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready());
	}

	let fill = lite::Range {
		start: Some(lite::Anchor::Absolute(track::Position::group(1000))),
		end: Some(lite::Anchor::Absolute(track::Position::group(3000))),
		..lite::Range::OPEN
	};
	run.update(lite07_add(&run, &[(0, live)], 1, &[fill]));
	let waiter = kio::Waiter::noop();
	// The keys between the groups the source holds name none it ever produced.
	let restore = (0..100)
		.find_map(|_| {
			let _ = run.poll_step(&mut writer, &waiter);
			let Poll::Ready(Ok(Some(fill))) = requests.poll_requested_fill(&waiter) else {
				return None;
			};
			let keys = fill.start().group..fill.end();
			if keys.contains(&1000) {
				return Some(fill);
			}
			fill.drop_groups(keys);
			None
		})
		.expect("the handler is asked for the group the source lacks");
	let mut group = restore.accept(1000, None).unwrap().expect("not yet held");
	group
		.write_frame(Frame::new(Timestamp::from_millis(1000).unwrap(), b"x".as_slice()))
		.unwrap();
	group.finish().unwrap();
	drop(restore);
	while run.poll_step(&mut writer, &waiter).is_ready() {}
	let started: Vec<_> = starts(&responses(&mut writer, &log).await)
		.into_iter()
		.filter(|(id, _)| *id != 0)
		.collect();
	assert_eq!(started, [(1, Some(1000))]);
	let mut served = group_headers(&session, Version::Lite07);
	served.sort();
	assert_eq!(served, [1000, 2000, 3000]);
}

/// On a source with a fill handler, a range an update adds starting inside a group's span
/// starts at that span's end, since no group starts in it for the handler to restore.
#[kio::test]
async fn lite07_an_added_range_inside_a_span_skips_it_on_a_fill_handler_source() {
	let track = track_producer("test");
	let requests = track.requests();
	// Each group is held whole, so its span is known.
	for start in [1000, 2000, 3000] {
		let mut group = track.create_empty(group::Info { start }).unwrap();
		group
			.write_frame(Frame::new(Timestamp::from_millis(start).unwrap(), b"x".as_slice()))
			.unwrap();
		group.finish_at(start + 1000).unwrap();
	}
	let live = lite::Range::span(Some(3000), 0, None, None);
	let subscriber = track.subscribe(
		track::Subscription::default()
			.with_max(Duration::from_secs(3600))
			.with_range(3000..),
	);
	let session = Log::default();
	let (run, mut writer, log) = lite07_run(SinkSession::new(session.clone()), subscriber);
	let bounds = Bounds::new(&[live], None);
	let mut run = TrackRun::new(run.ctx, run.track, bounds, 0, (run.steer_tx, run.steerings));
	while run.answer.resolved().is_none() {
		assert!(run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready());
	}

	// Starts inside group 1000's span [1000, 2000) and reaches past it.
	let fill = lite::Range {
		start: Some(lite::Anchor::Absolute(track::Position::group(1100))),
		end: Some(lite::Anchor::Absolute(track::Position::group(3000))),
		..lite::Range::OPEN
	};
	// A range below every group, which lowers delivery to 0.
	let below = lite::Range {
		start: Some(lite::Anchor::Absolute(track::Position::group(0))),
		end: Some(lite::Anchor::Absolute(track::Position::group(500))),
		..lite::Range::OPEN
	};
	let waiter = kio::Waiter::noop();
	let mut settle = |run: &mut TrackRun| {
		for _ in 0..100 {
			let _ = run.poll_step(&mut writer, &waiter);
			if let Poll::Ready(Ok(Some(fill))) = requests.poll_requested_fill(&waiter) {
				fill.drop_groups(fill.start().group..fill.end());
			}
		}
	};
	run.update(lite07_add(&run, &[(0, live)], 1, &[fill]));
	settle(&mut run);
	run.update(lite07_add(&run, &[(0, live), (1, fill)], 2, &[below]));
	settle(&mut run);
	// The span's end still bounds it from below once delivery starts under it.
	run.update(lite07_add(&run, &[(0, live), (1, fill), (2, below)], 3, &[fill]));
	settle(&mut run);
	let started: Vec<_> = starts(&responses(&mut writer, &log).await)
		.into_iter()
		.filter(|(id, _)| *id != 0)
		.collect();
	assert_eq!(started, [(1, Some(2000)), (2, Some(0)), (3, Some(2000))]);
}

/// Where the track's own publisher starts each of `asked`, alongside a live join,
/// when the SUBSCRIBE carries them (`carried`) or an update adds them once delivery started:
/// one rule answers both. Fills the handler asks for restore group 1000 and drop the rest.
async fn own_source_starts(track: &track::Producer, asked: &[lite::Range], carried: bool) -> Vec<Option<u64>> {
	let requests = track.requests();
	let live = lite::Range {
		start: Some(lite::Anchor::live(Some(Duration::ZERO))),
		..lite::Range::OPEN
	};
	let mut ranges = vec![live];
	if carried {
		ranges.extend_from_slice(asked);
	}
	let bounds = Bounds::new(&ranges, None);
	// As a SUBSCRIBE subscribes, so an exact start names its group, not one whose span holds it.
	let subscriber = track.subscribe(bounds.groups());
	let (run, mut writer, log) = lite07_run(SinkSession::new(Log::default()), subscriber);
	// A lite-07 cursor's floor is 0: SUBSCRIBE_START says where delivery starts.
	let mut run = TrackRun::new(run.ctx, run.track, bounds, 0, (run.steer_tx, run.steerings));
	let waiter = kio::Waiter::noop();
	// The handler answers only once the run parks, so each range is answered from what the
	// cache holds, as a handler slower than the subscribe stream leaves it.
	let mut settle = |run: &mut TrackRun| {
		for _ in 0..100 {
			while run.poll_step(&mut writer, &waiter).is_ready() {}
			let Poll::Ready(Ok(Some(fill))) = requests.poll_requested_fill(&waiter) else {
				break;
			};
			let keys = fill.start().group..fill.end();
			if keys.contains(&1000)
				&& let Some(mut group) = fill.accept(1000, None).unwrap()
			{
				group
					.write_frame(Frame::new(Timestamp::from_millis(1000).unwrap(), b"x".as_slice()))
					.unwrap();
				group.finish().unwrap();
			}
			fill.drop_groups(keys);
		}
	};
	settle(&mut run);
	if !carried {
		assert!(run.answer.resolved().is_some(), "the live join started delivery");
		run.update(lite07_add(&run, &[(0, live)], 1, asked));
		settle(&mut run);
	}
	let started = starts(&responses(&mut writer, &log).await);
	(1..=asked.len() as u64)
		.map(|id| {
			let found = started.iter().find(|(at, _)| *at == id);
			found.unwrap_or_else(|| panic!("range {id} unanswered: {started:?}")).1
		})
		.collect()
}

/// On a source with a fill handler, a range the SUBSCRIBE carries starts where the same range
/// an update adds does: at its own start, so the handler restores a group the cache let go,
/// and past a whole group's span it starts in, where no group starts for the handler to restore.
#[kio::test]
async fn lite07_a_carried_range_asks_the_source_fill_handler_as_an_added_one_does() {
	let fill = lite::Range {
		start: Some(lite::Anchor::Absolute(track::Position::group(1000))),
		end: Some(lite::Anchor::Absolute(track::Position::group(3000))),
		..lite::Range::OPEN
	};
	let across = lite::Range {
		start: Some(lite::Anchor::Absolute(track::Position::group(2100))),
		end: Some(lite::Anchor::Absolute(track::Position::group(3500))),
		..lite::Range::OPEN
	};
	// Open-ended, so it reaches back from the live edge rather than looking up history.
	let open = lite::Range {
		start: Some(lite::Anchor::Absolute(track::Position::group(1000))),
		..lite::Range::OPEN
	};
	for carried in [false, true] {
		let mut track = track_producer("test");
		write_group(&mut track, 1000, 1000);
		// Held whole, so its span [2000, 3000) is known.
		let mut group = track.create_empty(group::Info { start: 2000 }).unwrap();
		group
			.write_frame(Frame::new(Timestamp::from_millis(2000).unwrap(), b"x".as_slice()))
			.unwrap();
		group.finish_at(3000).unwrap();
		write_group(&mut track, 3000, 3000);
		// The cache let group 1000 go, which the handler restores from the source's store.
		track.evict_expired_group(1000);
		let started = own_source_starts(&track, &[fill, across, open], carried).await;
		assert_eq!(started, [Some(1000), Some(3000), Some(1000)], "carried {carried}");
	}
}

/// On the track's own publisher, a range the SUBSCRIBE carries inside a whole group's span
/// starts nowhere, and one reaching past that span starts at its end, as when an update adds
/// them: no other group starts inside the span.
#[kio::test]
async fn lite07_a_carried_range_inside_a_span_starts_as_an_added_one_does() {
	let inside = lite::Range {
		start: Some(lite::Anchor::Absolute(track::Position::group(1100))),
		end: Some(lite::Anchor::Absolute(track::Position::group(1200))),
		..lite::Range::OPEN
	};
	let across = lite::Range {
		start: Some(lite::Anchor::Absolute(track::Position::group(1100))),
		end: Some(lite::Anchor::Absolute(track::Position::group(3000))),
		..lite::Range::OPEN
	};
	// Open-ended, so it reaches back from the live edge rather than looking up history.
	let open = lite::Range {
		start: Some(lite::Anchor::Absolute(track::Position::group(2000))),
		..lite::Range::OPEN
	};
	for carried in [false, true] {
		let track = track_producer("test");
		// Each group is held whole, so its span is known.
		for start in [1000, 2000, 3000] {
			let mut group = track.create_empty(group::Info { start }).unwrap();
			group
				.write_frame(Frame::new(Timestamp::from_millis(start).unwrap(), b"x".as_slice()))
				.unwrap();
			group.finish_at(start + 1000).unwrap();
		}
		let started = own_source_starts(&track, &[inside, across, open], carried).await;
		assert_eq!(started, [None, Some(2000), Some(2000)], "carried {carried}");
	}
}

/// An update the model refuses, here a time start whose lookup the track's history
/// handler refuses, ends the subscription with the refusal once the run reads under it,
/// rather than serving under terms the model never took.
#[kio::test]
async fn lite07_a_refused_update_ends_the_subscription() {
	let mut track = track_producer("test");
	let requests = track.requests();
	write_group(&mut track, 9000, 9000);
	let subscriber = track.subscribe(
		track::Subscription::default()
			.with_max(Duration::from_secs(3600))
			.with_range(9000..9001),
	);
	let (mut run, mut writer, _log) = lite07_run(SinkSession::new(Log::default()), subscriber);
	while run.answer.resolved().is_none() {
		assert!(run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready());
	}

	// Swap range 0 for a time before every group held, which the handler looks up.
	let later = lite::Range {
		start: Some(lite::Anchor::Time(7000)),
		end: Some(lite::Anchor::Time(100_000)),
		..lite::Range::OPEN
	};
	run.update(lite07_add(&run, &[], 1, &[later]));
	let waiter = kio::Waiter::noop();
	let lookup = (0..100)
		.find_map(|_| {
			let _ = run.poll_step(&mut writer, &waiter);
			match requests.poll_requested_fill(&waiter) {
				Poll::Ready(Ok(Some(lookup))) => Some(lookup),
				_ => None,
			}
		})
		.expect("the time start asks the handler for its group");
	lookup.refuse_groups(7000..7001, Error::Timeout);
	drop(lookup);
	let result = (0..100)
		.find_map(|_| match run.poll_step(&mut writer, &waiter) {
			Poll::Ready(Err(err)) => Some(err),
			_ => None,
		})
		.expect("the refusal ends the subscription");
	assert!(matches!(result, Error::Timeout), "ended with {result:?}");
}

/// Where an added time start `time` resolves among `groups` (starts, in milliseconds),
/// before and after a group starting at `newer` arrives and another update leaves it live,
/// with whether it names that group. The run serves group `first` first.
async fn time_start_across_an_update(groups: &[u64], first: u64, time: u64, newer: u64) -> [(u64, bool); 2] {
	let mut track = track_producer("test");
	for &key in groups {
		write_group(&mut track, key, key);
	}
	let served = lite::Range::span(Some(first), 0, Some(first), None);
	let subscriber = track.subscribe(
		track::Subscription::default()
			.with_max(Duration::from_secs(3600))
			.with_range(first..first + 1),
	);
	let (mut run, mut writer, _log) = lite07_run(SinkSession::new(Log::default()), subscriber);
	while run.answer.resolved().is_none() {
		assert!(run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready());
	}
	let time = lite::Range {
		start: Some(lite::Anchor::Time(time)),
		end: None,
		..lite::Range::OPEN
	};
	run.update(lite07_add(&run, &[(0, served)], 1, &[time]));
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	let before = run.track.resolved_range(1).expect("resolved");

	write_group(&mut track, newer, newer);
	let live = [(0, served), (1, time)];
	run.update(lite07_add(
		&run,
		&live,
		2,
		&[lite::Range::span(Some(99), 0, None, None)],
	));
	let after = run.track.resolved_range(1).expect("resolved");
	[(before.start, before.floored), (after.start, after.floored)]
}

/// A time start resolves once too: a newer group starting before its time doesn't move it
/// once an update leaves the range live, group 0 included. One older than every group held
/// still reaches back to the oldest, rather than becoming a floor at group 0.
#[kio::test]
async fn lite07_an_added_time_start_keeps_its_start() {
	let five = [0, 1000, 2000, 3000, 4000];
	// 4.5 s falls in the group at 4 s, the newest starting at or before it, until a group
	// starts at 4.2 s.
	assert_eq!(
		time_start_across_an_update(&five, 0, 4500, 4200).await,
		[(4000, true), (4000, true)]
	);
	// 1 s falls in the group at 0 until a group starts at 0.5 s.
	assert_eq!(
		time_start_across_an_update(&[0], 0, 1000, 500).await,
		[(0, true), (0, true)]
	);
	// 0.1 s is older than the group at 5 s, the oldest held.
	assert_eq!(
		time_start_across_an_update(&[5000], 5000, 100, 6000).await,
		[(0, false), (0, false)]
	);
}

/// A time start above every group held resolves to the latest group, which contains it,
/// and serves it once an update leaves it live, before any group is served.
#[kio::test]
async fn lite07_a_time_start_in_the_latest_group_is_served() {
	let mut track = track_producer("test");
	write_group(&mut track, 4000, 4000);
	let subscriber = track.subscribe(
		track::Subscription::default()
			.with_max(Duration::from_secs(3600))
			.with_range(0..),
	);
	let session = Log::default();
	let (mut run, mut writer, _log) = lite07_run(SinkSession::new(session.clone()), subscriber);
	let time = lite::Range {
		start: Some(lite::Anchor::Time(4500)),
		end: None,
		..lite::Range::OPEN
	};
	run.update(lite07_add(&run, &[], 1, &[time]));
	assert_eq!(run.track.resolved_range(1).map(|r| r.start), Some(4000));
	run.update(lite07_add(
		&run,
		&[(1, time)],
		2,
		&[lite::Range::span(Some(9000), 0, None, None)],
	));
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	let served: Vec<u64> = group_headers(&session, Version::Lite07);
	assert!(served.contains(&4000), "served {served:?}");
}

/// The gaps a lite-07 subscription's hopping ranges left behind were never served, so a
/// range added back over them gets their groups rather than waiting on keys the wire
/// never hears of.
#[kio::test]
async fn lite07_a_range_added_back_gets_the_gaps_left_behind() {
	let mut track = track_producer("test");
	for key in 0..8 {
		write_group(&mut track, key, key);
	}
	let single = |key| lite::Range::span(Some(key), 0, Some(key), None);
	let bounds = Bounds::new(&[single(0)], None);
	let subscriber = track.subscribe(track::Subscription::default().with_ranges(bounds.ranges.iter().copied()));
	let session = Log::default();
	let (mut run, mut writer, log) = lite07_run(SinkSession::new(session.clone()), subscriber);
	asked(&mut run, &bounds.ranges);
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	for (id, key) in [(1, 2), (2, 4), (3, 6)] {
		run.update(lite07_add(&run, &[], id, &[single(key)]));
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	}
	assert_eq!(group_headers(&session, Version::Lite07), [0, 2, 4, 6]);

	run.update(lite07_add(
		&run,
		&[],
		4,
		&[lite::Range::span(Some(0), 0, Some(7), None)],
	));
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	let served = group_headers(&session, Version::Lite07);
	assert_eq!(served.len(), 8, "no group stream reopens a delivered start");
	let mut sorted = served.clone();
	sorted.sort_unstable();
	assert_eq!(sorted, [0, 1, 2, 3, 4, 5, 6, 7]);
	let holes: Vec<_> = (responses(&mut writer, &log).await.into_iter())
		.filter(|msg| matches!(msg, lite::SubscribeResponse::Drop(_)))
		.collect();
	assert!(holes.is_empty(), "nothing was given up: {holes:?}");
}

/// Sparse groups stay unique when a lite-07 subscriber replaces its range, adds two history
/// ranges, then restores the original open range. The unanswered holes are the important part:
/// they are what made the old record retirement forget delivered starts.
#[kio::test]
async fn lite07_sparse_range_moves_never_reopen_a_group_stream() {
	let mut track = track_producer("test");
	for key in [0, 3, 6, 9, 12] {
		write_group(&mut track, key, key);
	}
	let _requests = track.requests();
	let open = lite::Range::OPEN;
	let at = |key| lite::Range::span(Some(key), 0, None, None);
	let bounds = Bounds::new(&[open], None);
	let subscriber = track.subscribe(track::Subscription::default().with_ranges(bounds.ranges.iter().copied()));
	let session = Log::default();
	let (mut run, mut writer, _log) = lite07_run(SinkSession::new(session.clone()), subscriber);
	asked(&mut run, &bounds.ranges);
	settle_run(&mut run, &mut writer).await;

	run.update(lite07_add(&run, &[], 1, &[at(13)]));
	settle_run(&mut run, &mut writer).await;
	run.update(lite07_add(&run, &[(1, at(13))], 2, &[at(10)]));
	settle_run(&mut run, &mut writer).await;
	run.update(lite07_add(&run, &[(1, at(13)), (2, at(10))], 3, &[open]));
	settle_run(&mut run, &mut writer).await;
	run.update(lite07_add(&run, &[(3, open)], 4, &[]));
	settle_run(&mut run, &mut writer).await;

	assert_eq!(group_headers(&session, Version::Lite07), [0, 3, 6, 9, 12]);
}

/// A delivered sparse group is never named in a later drop when a lite-07 range narrows and
/// widens around it before the track finishes.
#[kio::test]
async fn lite07_sparse_range_moves_never_drop_a_delivered_group() {
	let mut track = track_producer("test");
	for key in [0, 1, 3, 5] {
		write_group(&mut track, key, key);
	}
	let _requests = track.requests();
	let bounded = lite::Range::span(Some(1), 0, Some(5), None);
	let at_five = lite::Range::span(Some(5), 0, Some(5), None);
	let whole = lite::Range::span(Some(0), 0, Some(5), None);
	let (mut run, mut writer, log) = lite07_run_ranges(&track, &[bounded]);
	settle_run(&mut run, &mut writer).await;

	run.update(lite07_add(&run, &[], 1, &[at_five]));
	settle_run(&mut run, &mut writer).await;
	run.update(lite07_add(&run, &[(1, at_five)], 2, &[whole]));
	settle_run(&mut run, &mut writer).await;
	track.finish_shared().unwrap();
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}

	let drops = holes(&mut writer, &log).await;
	assert!(
		!drops.iter().any(|(kind, range)| {
			*kind == "drop" && [1, 3].iter().any(|key| range.start <= *key && *key < range.end)
		}),
		"delivered groups were named again: {drops:?}"
	);
}

/// Once a lite-07 subscriber FINs, skips for the sparse holes account for the old delivered
/// runs and let the publisher close without waiting for the track itself to finish.
#[kio::test]
async fn lite07_sparse_range_moves_close_after_fin_when_holes_are_skipped() {
	let mut track = track_producer("test");
	for key in [0, 1, 3, 5] {
		write_group(&mut track, key, key);
	}
	let _requests = track.requests();
	let bounded = lite::Range::span(Some(1), 0, Some(5), None);
	let at_five = lite::Range::span(Some(5), 0, Some(5), None);
	let whole = lite::Range::span(Some(0), 0, Some(5), None);
	let (mut run, mut writer, _log) = lite07_run_ranges(&track, &[bounded]);
	settle_run(&mut run, &mut writer).await;
	run.update(lite07_add(&run, &[], 1, &[at_five]));
	settle_run(&mut run, &mut writer).await;
	run.update(lite07_add(&run, &[(1, at_five)], 2, &[whole]));
	settle_run(&mut run, &mut writer).await;
	run.set_peer_fin();
	track.skip_groups(2..3);
	track.skip_groups(4..5);

	let closed = kio::wait(|waiter| run.poll(&mut writer, waiter)).await;
	assert!(
		closed.is_ok(),
		"publisher stayed open after the subscriber FIN: {closed:?}"
	);
}

/// The logical record of a routed subscriber keeps its wire history when the serving copy changes.
/// The replacement contributes new sparse groups, while widening the old range never reopens a
/// stream from the first copy.
#[kio::test]
async fn lite07_routed_range_moves_keep_wire_history_across_route_switch() {
	let mut routed = track::Routed::new("test", track::Info::timed());
	for key in [0, 3, 6] {
		write_group(&mut routed.copy, key, key);
	}
	let _requests = routed.copy.requests();
	let open = lite::Range::OPEN;
	let bounds = Bounds::new(&[open], None);
	let subscriber = routed
		.logical
		.consume()
		.subscribe(track::Subscription::default().with_ranges(bounds.ranges.iter().copied()))
		.now_or_never()
		.expect("an accepted logical track answers at once")
		.unwrap();
	let session = Log::default();
	let (mut run, mut writer, _) = lite07_run(SinkSession::new(session.clone()), subscriber);
	asked(&mut run, &bounds.ranges);
	settle_run(&mut run, &mut writer).await;

	let at = |key| lite::Range::span(Some(key), 0, None, None);
	let mut replacement = track_producer("test");
	replacement.received();
	let _replacement_requests = replacement.requests();
	run.update(lite07_add(&run, &[], 1, &[at(13)]));
	settle_run(&mut run, &mut writer).await;
	routed.switch(&replacement);
	for key in [9, 12] {
		write_group(&mut replacement, key, key);
	}
	settle_run(&mut run, &mut writer).await;
	run.update(lite07_add(&run, &[(1, at(13))], 2, &[open]));
	settle_run(&mut run, &mut writer).await;

	let served = group_headers(&session, Version::Lite07);
	assert_eq!(served, [0, 3, 6, 9, 12]);
}

/// A deterministic range-edit script exercises add, replace, and remove operations over
/// unsettled sparse gaps before finally widening to the complete track.
#[kio::test]
async fn lite07_seeded_range_edits_keep_history_unique() {
	let mut track = track_producer("test");
	for key in (0..32).step_by(3) {
		write_group(&mut track, key, key);
	}
	let _requests = track.requests();
	let single = |key| lite::Range::span(Some(key), 0, Some(key), None);
	let initial = single(0);
	let bounds = Bounds::new(&[initial], None);
	let subscriber = track.subscribe(track::Subscription::default().with_ranges(bounds.ranges.iter().copied()));
	let session = Log::default();
	let (mut run, mut writer, _) = lite07_run(SinkSession::new(session.clone()), subscriber);
	let mut active = vec![(0, initial)];
	let mut next = 1;
	settle_run(&mut run, &mut writer).await;

	let mut seed = 0x9e37_79b9_u64;
	for _ in 0..64 {
		seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
		let key = (seed >> 32) as u32 as u64 % 32;
		match seed % 3 {
			0 => {
				let range = single(key);
				let old = active.clone();
				run.update(lite07_add(&run, &old, next, &[range]));
				active.push((next, range));
				next += 1;
			}
			1 if active.len() > 1 => {
				let index = (seed as usize) % active.len();
				let id = active[index].0;
				let kept: Vec<_> = active.iter().copied().filter(|(kept, _)| *kept != id).collect();
				run.update(lite07_add(&run, &kept, next, &[]));
				active = kept;
			}
			_ => {
				let index = (seed as usize) % active.len();
				let id = active[index].0;
				let range = single(key);
				let kept: Vec<_> = active.iter().copied().filter(|(kept, _)| *kept != id).collect();
				run.update(lite07_add(&run, &kept, next, &[range]));
				active = kept;
				active.push((next, range));
				next += 1;
			}
		}
		settle_run(&mut run, &mut writer).await;
	}

	run.update(lite07_add(
		&run,
		&[],
		next,
		&[lite::Range::span(Some(0), 0, Some(31), None)],
	));
	settle_run(&mut run, &mut writer).await;
	assert_eq!(
		group_headers(&session, Version::Lite07),
		(0..32).step_by(3).collect::<Vec<_>>()
	);
}

/// The publisher-side settlement path applies the same bound as the record unit tests. A small
/// test limit makes an unanswered sparse gap cancel the wire subscription without requiring a
/// multi-thousand-group fixture.
#[kio::test]
async fn lite07_sparse_range_moves_trip_the_gap_limit_during_settlement() {
	let mut track = track_producer("test");
	for key in [0, 2, 4, 6] {
		write_group(&mut track, key, key);
	}
	let first = lite::Range::span(Some(0), 0, Some(0), None);
	let next = lite::Range::span(Some(2), 0, Some(2), None);
	let last = lite::Range::span(Some(4), 0, Some(4), None);
	let (mut run, mut writer, _log) = lite07_run_ranges(&track, &[first]);
	run.track.record_mut().limit_gaps(1);
	settle_run(&mut run, &mut writer).await;
	run.update(lite07_add(&run, &[], 1, &[next]));
	settle_run(&mut run, &mut writer).await;
	run.update(lite07_add(&run, &[], 2, &[last]));
	let result = (0..100)
		.find_map(|_| match run.poll_step(&mut writer, &kio::Waiter::noop()) {
			Poll::Ready(Err(err)) => Some(err),
			_ => None,
		})
		.expect("unanswered gaps did not end the publisher record");
	assert!(
		matches!(result, Error::Stream(StreamError::Cancel)),
		"ended with {result:?}"
	);
}

/// Serving a newer group gives up the older ones its live join's max age expires, on the wire too:
/// one landing late counts as handed out here, so a range added over it later never serves it, and a
/// subscriber told nothing of it would wait until the track ends. The update adding the range lands
/// after each of the publisher's steps in turn, so one before it told the wire withdraws nothing.
#[kio::test]
async fn lite07_a_range_reopened_over_late_groups_leaves_none_unanswered() {
	let late = [10_000, 10_500];
	for (routed, steps) in [false, true]
		.into_iter()
		.flat_map(|routed| (0..8).map(move |steps| (routed, steps)))
	{
		let mut source = track::Routed::new("test", crate::track::Info::timed());
		let join = lite::Range {
			start: Some(lite::Anchor::Joined {
				at: track::Position::group(9500),
				max: Some(Duration::from_secs(1)),
			}),
			end: None,
			priority: 0,
			order: Order::Descending,
		};
		let terms = Bounds::new(&[join], None).groups();
		let subscriber = match routed {
			true => (source.logical.consume().subscribe(terms).now_or_never())
				.expect("an accepted logical track answers at once")
				.unwrap(),
			false => source.copy.subscribe(terms),
		};
		let session = SinkSession::new(Log::default()).with_groups().with_unacked_fin();
		let streams = session.log.clone();
		let (mut run, (mut writer, log)) = lite07_policy_run_on(session, subscriber, &[join]);
		for key in [11_500, 12_000] {
			write_group(&mut source.copy, key, key);
			settle_run(&mut run, &mut writer).await;
		}
		write_group(&mut source.copy, 13_000, 13_000);
		for _ in 0..steps {
			let _ = run.poll_step(&mut writer, &kio::Waiter::noop());
		}

		for key in late {
			write_group(&mut source.copy, key, key);
		}
		let history = from_group(9500, -1, Order::Ascending);
		run.update(lite07_add(&run, &[(0, join)], 1, &[history]));
		settle_run(&mut run, &mut writer).await;

		let served = group_headers(&streams, Version::Lite07);
		let named: Vec<_> = (responses(&mut writer, &log).await.into_iter())
			.filter_map(|msg| match msg {
				lite::SubscribeResponse::Old(old) => Some(old.groups),
				lite::SubscribeResponse::Drop(drop) => Some(drop.groups),
				_ => None,
			})
			.collect();
		for key in late {
			assert!(
				served.contains(&key) || named.iter().any(|groups| groups.contains(&key)),
				"routed {routed}, {steps} steps: group {key} is neither served ({served:?}) nor named ({named:?})"
			);
		}
	}
}

/// A range retired before SUBSCRIBE_START reported it gets none, and one still waiting
/// once the track ends is reported with no start.
#[kio::test]
async fn lite07_a_retired_range_reports_no_start() {
	let mut track = track_producer("test");
	write_group(&mut track, 0, 0);
	let first = lite::Range::span(Some(0), 0, None, None);
	let subscriber = track.subscribe(
		track::Subscription::default()
			.with_max(Duration::from_secs(3600))
			.with_range(0..),
	);
	let (mut run, mut writer, log) = lite07_run(SinkSession::new(Log::default()), subscriber);
	let added = lite::Range::span(Some(4), 0, None, None);
	// Added and retired before the run reported it.
	run.update(lite07_add(&run, &[(0, first)], 1, &[added]));
	run.update(lite07_add(&run, &[(0, first)], 2, &[]));
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	assert!(run.answer.resolved().is_some());
	assert_eq!(
		starts(&responses(&mut writer, &log).await),
		[(0, Some(0))],
		"a retired range was reported"
	);
}

/// An update before SUBSCRIBE_START that leaves only a start a lite-07 copy can't place yet
/// answers it once the copy places it, never from the cursor's floor: the group the copy's
/// upstream places it in may start below every group held.
#[kio::test]
async fn lite07_an_unplaced_start_waits_for_its_copy() {
	// Open, and through group 1000, which the copy already holds.
	for end in [None, Some(lite::Anchor::Time(1000))] {
		let mut track = track_producer("test");
		track.received();
		track.anchored();
		write_group(&mut track, 1000, 1000);
		let kept = lite::Range {
			end,
			..lite::Range::span(Some(500), 0, None, None)
		};
		let (mut run, mut writer, log) =
			lite07_run_ranges(&track, &[lite::Range::span(Some(100), 0, None, None), kept]);
		assert!(run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready());
		assert!(
			run.answer.resolved().is_none(),
			"time 100 waits on the copy to place it"
		);

		run.update(lite07_add(&run, &[(1, kept)], 2, &[]));
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		assert_eq!(starts(&responses(&mut writer, &log).await), [], "ending at {end:?}");

		track.time_starts([(500, Some(1000))]);
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		// The retired range is owed no answer.
		let starts = starts(&responses(&mut writer, &log).await);
		assert_eq!(starts, [(1, Some(1000))], "ending at {end:?}");
	}
}

/// As [`lite07_an_unplaced_start_waits_for_its_copy`], on a relay's front
/// whose copy already resolved a later range: that range names the group it resolved to,
/// whatever the unplaced one still waits on.
#[kio::test]
async fn lite07_a_routed_range_past_an_unplaced_start_reports_its_start() {
	let mut routed = track::Routed::new("test", crate::track::Info::timed());
	routed.copy.received();
	routed.copy.anchored();
	write_group(&mut routed.copy, 1000, 1000);
	let initial = [
		lite::Range::span(Some(100), 0, None, None),
		lite::Range::span(Some(500), 0, None, None),
		lite::Range::span(Some(1000), 0, None, None),
	];
	let bounds = Bounds::new(&initial, None);
	let subscriber = routed
		.logical
		.consume()
		.subscribe(
			track::Subscription::default()
				.with_ranges(bounds.ranges.iter().copied())
				.with_max(Duration::from_secs(3600)),
		)
		.now_or_never()
		.expect("an accepted logical track answers at once")
		.unwrap();
	let (mut run, mut writer, log) = lite07_run(SinkSession::new(Log::default()), subscriber);
	asked(&mut run, &bounds.ranges);
	assert!(run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready());
	assert!(
		run.answer.resolved().is_none(),
		"time 100 waits on the copy to place it"
	);

	let live = [(1, initial[1]), (2, initial[2])];
	run.update(lite07_add(&run, &live, 3, &[]));
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	// A range an update adds afterwards is told where it starts too.
	run.update(lite07_add(&run, &live, 3, &[initial[2]]));
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	let answers = starts(&responses(&mut writer, &log).await);
	assert_eq!(answers, [(2, Some(1000)), (3, Some(1000))]);

	// The unplaced one is answered once its copy places it.
	routed.copy.time_starts([(500, Some(1000))]);
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	assert_eq!(
		starts(&responses(&mut writer, &log).await),
		[(2, Some(1000)), (3, Some(1000)), (1, Some(1000))]
	);
}

/// A relay's front that switched routes forwards the skips the replaced copy's publisher
/// declared, never naming them not found once the track ends: every copy of the identity
/// holds one content, so no route will produce those groups.
#[kio::test]
async fn lite07_a_front_forwards_a_replaced_copys_skips() {
	let mut routed = track::Routed::new("test", crate::track::Info::timed());
	routed.copy.received();
	routed.copy.anchored();
	write_group(&mut routed.copy, 0, 0);
	routed.copy.skip_groups(1..3);
	write_group(&mut routed.copy, 3, 3);
	let bounds = Bounds::new(&[lite::Range::span(None, 0, None, None)], None);
	let subscriber = routed
		.logical
		.consume()
		.subscribe(
			track::Subscription::default()
				.with_ranges(bounds.ranges.iter().copied())
				.with_max(Duration::from_secs(3600)),
		)
		.now_or_never()
		.expect("an accepted logical track answers at once")
		.unwrap();
	let (mut run, mut writer, log) = lite07_run(SinkSession::new(Log::default()), subscriber);
	asked(&mut run, &bounds.ranges);

	// Switched before the run reports anything, so only the replaced copy knew the skip.
	let mut b = track_producer("test");
	b.received();
	b.anchored();
	write_group(&mut b, 3, 3);
	write_group(&mut b, 4, 4);
	routed.switch(&b);
	b.finish_at(track::Position::group(5)).unwrap();
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	let holes = holes(&mut writer, &log).await;
	assert!(holes.contains(&("skip", 1..3)), "{holes:?}");
	assert!(
		!(holes.iter()).any(|(kind, run)| *kind == "drop" && run.start < 3 && run.end > 1),
		"{holes:?}"
	);
}

/// A relay's fresh copy is readable before its upstream answers, but says nothing of the live
/// edge until then: a range from the oldest group is answered Empty only once the upstream
/// says the track holds nothing, never from the empty cache alone.
#[kio::test]
async fn lite07_a_fresh_copy_answers_empty_only_once_its_upstream_does() {
	let track = track_producer("test");
	track.received();
	track.anchored();
	track.await_edge();
	let (mut run, mut writer, log) = lite07_run_ranges(&track, &[lite::Range::span(None, 0, None, None)]);
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	assert!(responses(&mut writer, &log).await.is_empty());

	track.answer_edge();
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	let answered = responses(&mut writer, &log).await;
	assert!(
		matches!(
			answered.as_slice(),
			[lite::SubscribeResponse::Start(lite::SubscribeStart {
				id: 0,
				start: Some(0),
				largest: lite::Edge::Empty,
			})]
		),
		"{answered:?}"
	);
}

/// History stale under the track's own freshness bound is named below an oldest range's
/// start, as a final run is: no budget a subscriber asks reaches past that bound, so a relay
/// copy reading from the oldest group would otherwise wait on it forever.
#[kio::test]
#[expect(deprecated, reason = "Preserve the legacy cache duration ceiling until removal")]
async fn lite07_names_history_stale_under_the_bound_below_the_start() {
	let info = broadcast::Info {
		cache_duration: Some(Duration::from_secs(30)),
		..Default::default()
	};
	let track = track::Producer::new(Arc::new(info), "test", crate::track::Info::timed());
	let at = |millis| Timestamp::from_millis(millis).unwrap();
	let mut old = track.append_empty(at(10)).unwrap();
	old.write_frame(Frame::new(at(10), b"x".as_slice())).unwrap();
	old.finish().unwrap();
	let mut open = track.append_empty(at(1_000)).unwrap();
	for n in 0..60 {
		open.write_frame(Frame::new(at(1_000 + n * 1_000), b"x".as_slice()))
			.unwrap();
		kio::clock::sleep(Duration::from_secs(1)).await;
	}
	let (mut run, mut writer, log) = lite07_run_ranges(&track, &[lite::Range::span(None, 0, None, None)]);
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	assert_eq!(run.answer.from(), Some(1_000));
	let named = holes(&mut writer, &log).await;
	assert_eq!(named.first().map(|(_, run)| run.start), Some(0), "{named:?}");
	assert_eq!(named.last().map(|(_, run)| run.end), Some(1_000), "{named:?}");
}

#[kio::test]
async fn lite07_drops_history_expired_under_publisher_max_age() {
	let mut track = track::Producer::new(
		Arc::new(broadcast::Info::default()),
		"test",
		crate::track::Info::timed().with_max_age(Duration::ZERO),
	);
	write_group(&mut track, 5, 5);
	write_group(&mut track, 6, 6);
	let (mut run, mut writer, log) = lite07_run_ranges(&track, &[lite::Range::OPEN]);
	settle_run(&mut run, &mut writer).await;
	assert_eq!(holes(&mut writer, &log).await, [("drop", 5..6)]);
}

/// The verdict names a max age only where a live join asked a finite one: past the track's own,
/// what history or an unlimited join reads is dropped.
#[kio::test]
async fn lite07_names_groups_past_publisher_max_age_by_the_joins_covering_them() {
	let finite = live_at(Duration::from_secs(5), 0, Order::Descending);
	let unlimited = lite::Range {
		start: Some(lite::Anchor::live(None)),
		..lite::Range::OPEN
	};
	let first = lite::Range::span(Some(0), 0, Some(0), None);
	let cases = [
		(vec![lite::Range::OPEN], vec![("drop", 0..2)]),
		(vec![unlimited], vec![("drop", 0..2)]),
		(vec![finite], vec![("old", 0..2)]),
		(vec![first, finite], vec![("drop", 0..1), ("old", 1..2)]),
	];
	for (ranges, expected) in cases {
		let mut track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed().with_max_age(Duration::from_secs(1)),
		);
		for key in [0, 1, 2, 10_000] {
			write_group(&mut track, key, key);
		}
		let (mut run, mut writer, log) = lite07_run_ranges(&track, &ranges);
		settle_run(&mut run, &mut writer).await;
		assert_eq!(holes(&mut writer, &log).await, expected, "{ranges:?}");
	}
}

/// A drop names the span of the group it gives up, but not the starts inside it told already:
/// each is named once, whether the join gives the group up unread or its stream does.
#[kio::test]
async fn lite07_a_widened_drop_leaves_out_what_was_told() {
	let cases = [
		(12..14, vec![("old", 10..12), ("drop", 12..14), ("old", 14..20)]),
		(15..20, vec![("old", 10..15), ("drop", 15..20)]),
		(11..13, vec![("old", 10..11), ("drop", 11..13), ("old", 13..20)]),
	];
	for ((told, expected), unread) in cases.into_iter().flat_map(|case| [(case.clone(), true), (case, false)]) {
		let mut track = track_producer("test");
		write_group(&mut track, 0, 0);
		let join = live_at(Duration::from_millis(100), 0, Order::Descending);
		let (mut run, mut writer, log) = lite07_run_ranges(&track, &[join]);
		settle_run(&mut run, &mut writer).await;
		track.give_up(told.clone(), Hole::Drop);
		settle_run(&mut run, &mut writer).await;
		assert_eq!(holes(&mut writer, &log).await, [("drop", told.clone())]);

		// Whole and behind the live edge. Landing with it, the group is handed out first, and its
		// stream gives it up before opening.
		write_group(&mut track, 1000, 1000);
		if unread {
			settle_run(&mut run, &mut writer).await;
		}
		let mut group = track.create_empty(group::Info { start: 10 }).unwrap();
		let at = Timestamp::from_millis(10).unwrap();
		group.write_frame(Frame::new(at, b"x".as_slice())).unwrap();
		group.finish_at(20).unwrap();
		settle_run(&mut run, &mut writer).await;
		let mut named = holes(&mut writer, &log).await;
		named.sort_by_key(|(_, run)| run.start);
		assert_eq!(named, expected, "told {told:?}, unread {unread}");
	}
}

/// A copy whose feed start resolved before its upstream said where the live edge is resolves
/// delivery with no range answered: a range following the edge waits for it. A skip given
/// up meanwhile waits for that START too, since a subscriber reads none before the first.
#[kio::test]
async fn lite07_withholds_drops_until_a_range_is_answered() {
	let mut track = track_producer("test");
	track.received();
	track.await_edge();
	track.set_live(None, None, Some(0)).unwrap();
	let (mut run, mut writer, log) = lite07_run_ranges(&track, &[lite::Range::span(None, 0, None, None)]);
	track.skip_groups(0..2);
	write_group(&mut track, 2, 2);
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	assert_eq!(run.answer.resolved(), Some(2), "delivery resolved");
	assert!(responses(&mut writer, &log).await.is_empty());

	track.answer_edge();
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	let answered = responses(&mut writer, &log).await;
	assert!(
		matches!(
			answered.as_slice(),
			[
				lite::SubscribeResponse::Start(lite::SubscribeStart {
					id: 0,
					start: Some(_),
					largest: lite::Edge::Largest(_),
				}),
				lite::SubscribeResponse::Skip(skip),
			] if skip.groups == (0..2)
		),
		"{answered:?}"
	);
}

/// A relay's copy its upstream told the end but never the largest position says it is unknown:
/// the end names no group, and a peer holding more than an empty or lower largest takes the
/// track for another one. An end with room for no other group does name it.
#[kio::test]
async fn lite07_an_end_names_no_largest() {
	let whole = lite::Edge::Largest(lite::Largest {
		position: track::Position::group(0),
		ended: true,
	});
	for (held, skipped, end, largest) in [
		(false, 1..6, 73, lite::Edge::Unknown),
		(true, 1..6, 73, lite::Edge::Unknown),
		(true, 1..6, 1, whole),
		(true, 1..73, 73, whole),
		(false, 0..73, 73, lite::Edge::Empty),
	] {
		let case = format!("held {held}, skipped {skipped:?}, end {end}");
		let mut track = track_producer("test");
		track.received();
		track.anchored();
		track.await_edge();
		// The upstream answered a bounded range before it knew its own edge.
		track.set_live_ahead(None, None, Some(0)).unwrap();
		track.start_resolved(0).unwrap();
		let range = lite::Range {
			start: Some(lite::Anchor::Time(0)),
			end: Some(lite::Anchor::Time(5)),
			..lite::Range::OPEN
		};
		let (mut run, mut writer, log) = lite07_run_ranges(&track, &[range]);
		if held {
			write_group(&mut track, 0, 0);
		}
		track.finish_at(track::Position::group(end)).unwrap();
		track.time_starts([(0, Some(0))]);
		track.skip_groups(skipped.start..skipped.end.min(end));
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		// The group may land only after the end and the skips past it.
		if !held && skipped.start > 0 {
			write_group(&mut track, 0, 0);
			while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		}
		let answered = responses(&mut writer, &log).await;
		let told: Vec<_> = (answered.iter())
			.filter_map(|msg| match msg {
				lite::SubscribeResponse::Start(start) => Some(start.largest),
				_ => None,
			})
			.collect();
		assert_eq!(told, [largest], "{case}: {answered:?}");
	}
}

/// A copy whose source has yet to say where its feed starts serves each group as it lands,
/// rather than hold the first one and the cursor behind it until the source answers.
#[kio::test]
async fn lite07_serves_groups_before_the_source_says_where_its_feed_starts() {
	let mut track = track_producer("test");
	track.received();
	track.request_start(None).unwrap();
	let session = Log::default();
	let bounds = Bounds::new(&[lite::Range::OPEN], None);
	let subscriber = track.subscribe(track::Subscription::default().with_ranges(bounds.ranges.iter().copied()));
	let (mut run, mut writer, log) = lite07_run(SinkSession::new(session.clone()), subscriber);
	asked(&mut run, &bounds.ranges);
	write_group(&mut track, 5, 5);
	write_group(&mut track, 6, 6);
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	assert_eq!(group_headers(&session, Version::Lite07), [5, 6]);
	assert_eq!(starts(&responses(&mut writer, &log).await), []);

	track.start_resolved(5).unwrap();
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	assert_eq!(starts(&responses(&mut writer, &log).await), [(0, Some(5))]);
}

/// A time start a relay's copy has yet to place, added beside a range starting later, is
/// served from the group its upstream places it in, though that group starts below the time.
#[kio::test]
async fn lite07_an_unplaced_time_start_serves_the_group_below_its_time() {
	let mut track = track_producer("test");
	track.received();
	track.anchored();
	track.request_start(Some(0)).unwrap();
	track.time_starts([(2000, Some(2000))]);
	write_group(&mut track, 1000, 1000);
	write_group(&mut track, 2000, 2000);
	let time = |at| lite::Range {
		start: Some(lite::Anchor::Time(at)),
		..lite::Range::OPEN
	};
	let session = Log::default();
	let bounds = Bounds::new(&[time(2000)], None);
	let subscriber = track.subscribe(track::Subscription::default().with_ranges(bounds.ranges.iter().copied()));
	let (mut run, mut writer, _log) = lite07_run(SinkSession::new(session.clone()), subscriber);
	asked(&mut run, &bounds.ranges);
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	run.update(lite07_add(&run, &[(0, time(2000))], 1, &[time(5000)]));
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	let live = [(0, time(2000)), (1, time(5000))];
	run.update(lite07_add(&run, &live, 2, &[time(1500)]));
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}

	track.time_starts([(2000, Some(2000)), (1500, Some(1000))]);
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	assert_eq!(group_headers(&session, Version::Lite07), [1000, 2000]);
}

/// A range following the live edge on a copy whose track declared its end before this hop
/// learned the edge is still answered once the track finishes, and the drop withheld for
/// that first answer goes out after it.
#[kio::test]
async fn lite07_a_finished_track_answers_a_live_range_and_its_withheld_drops() {
	let mut track = track_producer("test");
	track.received();
	track.await_edge();
	track.request_start(Some(0)).unwrap();
	let (mut run, mut writer, log) = lite07_run_ranges(&track, &[lite::Range::OPEN]);
	write_group(&mut track, 0, 0);
	track.give_up(1..2, crate::track::Hole::superseded());
	track.start_resolved(0).unwrap();
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	assert_eq!(starts(&responses(&mut writer, &log).await), [], "the edge is unknown");

	track.finish_at(track::Position::group(2)).unwrap();
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	let answered = responses(&mut writer, &log).await;
	assert_eq!(starts(&answered), [(0, Some(0))], "{answered:?}");
	assert!(
		answered
			.iter()
			.any(|msg| matches!(msg, lite::SubscribeResponse::Drop(drop) if drop.groups == (1..2))),
		"{answered:?}"
	);
}

mod shed_model;

/// A track that ends before its first group answers every range with its SUBSCRIBE_END at
/// group 0, so none is left waiting on a start no group will resolve.
#[kio::test]
async fn lite07_an_empty_finished_track_leaves_no_range_waiting() {
	let track = track_producer("test");
	let (mut run, mut writer, log) = lite07_run_ranges(
		&track,
		&[lite::Range {
			start: Some(lite::Anchor::Time(1000)),
			..lite::Range::OPEN
		}],
	);
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	track.finish_shared().unwrap();
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	let answered = responses(&mut writer, &log).await;
	assert!(
		matches!(answered.as_slice(), [lite::SubscribeResponse::End(end)] if end.group == 0),
		"{answered:?}"
	);
	assert_eq!(run.answer.waiting(), 0, "a range still waits");
	assert!(!run.answer.is_unresolved(), "delivery still unresolved");
}

/// A lite-07 run loop for a SUBSCRIBE of `ranges` on `track` over `session`, each range at
/// its own policy, as the publisher starts one.
fn lite07_policy_run(
	session: SinkSession,
	track: &track::Producer,
	ranges: &[lite::Range],
) -> (TrackRun, Writer<crate::transport::boxed::SendStream, Version>, Log) {
	let subscriber = track.subscribe(Bounds::new(ranges, None).groups());
	let (run, writer) = lite07_policy_run_on(session, subscriber, ranges);
	(run, writer.0, writer.1)
}

/// [`lite07_policy_run`] reading `subscriber`, already subscribed to `ranges`.
fn lite07_policy_run_on(
	session: SinkSession,
	subscriber: track::Subscriber,
	ranges: &[lite::Range],
) -> (TrackRun, (Writer<crate::transport::boxed::SendStream, Version>, Log)) {
	let bounds = Bounds::new(ranges, None);
	let whole = lite::Policy::top(ranges.iter().map(lite::Range::policy));
	let steerings = Steerings::new(Version::Lite07, ranges);
	let steer = steerings.steer(whole.priority, whole.order);
	let steer_tx = kio::Producer::new(steer.clone());
	let transport = crate::driver::Transport::new(session);
	let group = transport.send_group(crate::priority::group(whole.priority, 0));
	let ctx = Subscription {
		session: transport,
		id: 0,
		track_name: "test".into(),
		priority: PriorityQueue::default(),
		publisher: 0,
		group,
		steer: steer_tx.consume(),
		steer_seen: steer,
		version: Version::Lite07,
		stamp: Stamp::new(Version::Lite07, Some(crate::Timescale::MILLI)),
		outcomes: Default::default(),
		object_records: false,
		meta: false,
	};
	let log = Log::default();
	let writer = Writer::new(
		crate::transport::boxed::SendStream::new(SinkSend::new(log.clone())),
		Version::Lite07,
	);
	(
		TrackRun::new(ctx, subscriber, bounds, 0, (steer_tx, steerings)),
		(writer, log),
	)
}

/// A live join at `priority` and `order` whose groups go stale `max` behind the edge,
/// reaching back past every group.
fn live_at(max: Duration, priority: i8, order: Order) -> lite::Range {
	lite::Range {
		start: Some(lite::Anchor::live(Some(max))),
		end: None,
		priority,
		order,
	}
}

/// A history range from time 0 at `priority` and `order`.
fn history_at(priority: i8, order: Order) -> lite::Range {
	lite::Range {
		start: Some(lite::Anchor::Time(0)),
		end: None,
		priority,
		order,
	}
}

/// A group goes out at the highest priority among the ranges still wanting it, at that
/// priority's order with newest first breaking a tie, and falls to the next once it ages
/// past the budget of every range at the top.
#[test]
fn lite07_a_group_goes_out_at_the_top_range_still_wanting_it() {
	let policy = |priority, order| lite::Policy { priority, order };
	let (short, long) = (Duration::from_secs(1), Duration::from_secs(2));
	let steering = |priority, order, budget| Steering {
		policy: policy(priority, order),
		budget,
	};
	let mut ranges = Steerings::default();
	ranges.insert(0, steering(5, Order::Ascending, long));
	ranges.insert(1, steering(5, Order::Descending, short));
	ranges.insert(2, steering(1, Order::Ascending, Duration::MAX));
	ranges.insert(3, steering(1, Order::Ascending, short));
	let steer = ranges.steer(9, Order::Ascending);
	assert!(steer.mixed, "the ranges rank at more than one policy");
	assert_eq!(steer.narrowest, Some(short));

	let frontier = |ranges: &Steerings, ids: &[u64]| {
		let mut members = Membership::default();
		for &id in ids {
			members.set(id, ranges.ranges.get(&id).copied());
		}
		members.publish();
		members.frontier
	};
	let covers = frontier(&ranges, &[2, 0, 1]);
	assert_eq!(
		steer.serving(&covers, None),
		(policy(5, Order::Descending), Some(short)),
		"newest first breaks a tie"
	);
	assert_eq!(
		steer.serving(&covers, Some(short)),
		(policy(5, Order::Ascending), Some(long)),
		"the order of the range left at the top"
	);
	assert_eq!(
		steer.serving(&covers, Some(long)),
		(policy(1, Order::Ascending), None),
		"history keeps the group at its own priority"
	);
	assert_eq!(
		steer.serving(&frontier(&ranges, &[0, 3]), None),
		(policy(5, Order::Ascending), None),
		"a range ranked below that ages first lowers nothing"
	);
	assert_eq!(
		steer.serving(&frontier(&ranges, &[7]), None),
		(policy(9, Order::Ascending), None),
		"a retired range leaves the subscription's"
	);
	ranges.insert(0, steering(5, Order::Ascending, short));
	assert_eq!(
		steer.serving(&frontier(&ranges, &[0, 2]), Some(short)),
		(policy(1, Order::Ascending), None),
		"a retuned max age moves a group already aged past it"
	);
	ranges.remove(1);
	ranges.remove(2);
	ranges.remove(3);
	let steer = ranges.steer(9, Order::Ascending);
	assert!(!steer.mixed, "what is left ranks at one policy");
	assert_eq!(steer.narrowest, Some(short));
	assert_eq!(steer.serving(&[], None), (policy(9, Order::Ascending), None));
}

/// An in-flight group a live join and a history range both want goes out at the live
/// join's priority, then moves to the history range's send group once it ages past the
/// join's max age, while a newer group the join still wants stays at its priority.
#[kio::test]
async fn lite07_a_group_falls_to_the_history_range_once_it_ages_past_the_live_join() {
	let mut track = track_producer("test");
	let session = SinkSession::new(Log::default()).with_groups().with_unacked_fin();
	let log = session.log.clone();
	let ranges = [
		live_at(Duration::from_secs(1), 5, Order::Descending),
		history_at(1, Order::Ascending),
	];
	let (mut run, mut writer, _) = lite07_policy_run(session, &track, &ranges);
	let (live, history) = (crate::priority::group(5, 0), crate::priority::group(1, 0));

	write_group(&mut track, 0, 0);
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	assert_eq!(log.groups(), [(0, live)]);
	assert_eq!(log.joins(), [(0, 0)], "the live join's group");

	// Group 0 reaches to group 1, a second and a half behind the edge; group 1 reaches the edge.
	write_group(&mut track, 1, 500);
	write_group(&mut track, 2, 2000);
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	assert_eq!(log.groups(), [(0, live), (1, history)]);
	let mut joins = log.joins();
	joins.sort();
	assert_eq!(joins, [(0, 0), (0, 1), (1, 0), (2, 0)], "only group 0 aged");
	assert_eq!(
		log.orders().into_iter().rfind(|(stream, _)| *stream == 0),
		Some((0, crate::priority::in_group(0, 0, Order::Ascending))),
		"the history range's order"
	);
}

/// Behind a group waiting for credit it cannot make room for, a group only an oldest-first
/// history range wants, ranked below the waiting one, waits in the cache rather than being
/// given up, however a newest-first range above it ranks the subscription as a whole.
#[kio::test]
async fn lite07_history_ranked_below_a_waiting_group_waits_in_the_cache() {
	let version = Version::Lite07;
	let mut track = track_producer("test");
	let gate = kio::Producer::new(true);
	let session = SinkSession::gated_open_uni(gate.consume());
	let urgent = lite::Range {
		end: Some(lite::Anchor::Time(0)),
		..history_at(5, Order::Descending)
	};
	let ranges = [urgent, history_at(1, Order::Ascending)];
	let (mut run, mut writer, log) = lite07_policy_run(session, &track, &ranges);
	let waiter = kio::Waiter::noop();

	write_group(&mut track, 0, 0);
	// Left open, so its stream keeps serving.
	let mut open = Vec::new();
	let mut write_open = |track: &mut track::Producer, key: u64| {
		let group = track
			.append_group(Frame::new(Timestamp::from_millis(key).unwrap(), b"x".as_slice()))
			.unwrap();
		open.push(group);
	};
	write_open(&mut track, 1000);
	while run.poll_step(&mut writer, &waiter).is_ready() {}
	assert_eq!(run.ctx.outcomes.opened.load(Ordering::Relaxed), 2);

	*gate.write().ok().unwrap() = false;
	write_open(&mut track, 2000);
	while run.poll_step(&mut writer, &waiter).is_ready() {}
	assert!(run.opening.is_some(), "group 2000 waits for credit");
	write_open(&mut track, 3000);
	while run.poll_step(&mut writer, &waiter).is_ready() {}
	assert_eq!(drops(&mut writer, &log, version).await, [], "nothing is given up");

	*gate.write().ok().unwrap() = true;
	for group in open {
		group.finish().unwrap();
	}
	while run.poll_step(&mut writer, &waiter).is_ready() {}
	assert_eq!(
		run.ctx.outcomes.opened.load(Ordering::Relaxed),
		4,
		"every group went out"
	);
}

/// A group, left open so its stream keeps serving, written at `key` and `key` milliseconds.
fn write_open(track: &mut track::Producer, key: u64) -> group::Producer {
	track
		.create_group(Frame::new(Timestamp::from_millis(key).unwrap(), b"x".as_slice()))
		.unwrap()
}

/// A range from group `start`, at `priority` and `order`.
fn from_group(start: u64, priority: i8, order: Order) -> lite::Range {
	lite::Range {
		start: Some(lite::Anchor::Absolute(track::Position::group(start))),
		end: None,
		priority,
		order,
	}
}

/// Under congestion, a backlog group a history range still wants is never handed out to be
/// given up: a live join that superseded it no longer ranks it, so it ranks by the history
/// range, below the group waiting for credit, and waits in the cache.
#[kio::test]
async fn lite07_a_backlog_group_history_wants_waits_rather_than_being_shed() {
	let version = Version::Lite07;
	let mut track = track_producer("test");
	let gate = kio::Producer::new(true);
	let session = SinkSession::gated_open_uni(gate.consume());
	// An urgent range on group 0 alone, whose stream outranks the live edge, a live join at
	// no max age, and a history range from the start.
	let urgent = lite::Range {
		end: Some(lite::Anchor::Absolute(track::Position::group(1))),
		..from_group(0, 9, Order::Descending)
	};
	let live = lite::Range {
		start: Some(lite::Anchor::live(Some(Duration::ZERO))),
		end: None,
		priority: 5,
		order: Order::Descending,
	};
	let ranges = [urgent, live, from_group(0, 0, Order::Ascending)];
	let (mut run, mut writer, log) = lite07_policy_run(session, &track, &ranges);
	let waiter = kio::Waiter::noop();

	let mut open = vec![write_open(&mut track, 0)];
	while run.poll_step(&mut writer, &waiter).is_ready() {}
	assert_eq!(run.ctx.outcomes.opened.load(Ordering::Relaxed), 1);

	// Both land before the run looks: the newest goes first and waits for credit.
	*gate.write().ok().unwrap() = false;
	open.push(write_open(&mut track, 1));
	open.push(write_open(&mut track, 2));
	while run.poll_step(&mut writer, &waiter).is_ready() {}
	assert_eq!(run.opening.as_ref().map(|serve| serve.key), Some(2));
	assert_eq!(drops(&mut writer, &log, version).await, [], "group 1 is not given up");

	*gate.write().ok().unwrap() = true;
	for group in open {
		group.finish().unwrap();
	}
	while run.poll_step(&mut writer, &waiter).is_ready() {}
	assert_eq!(
		run.ctx.outcomes.opened.load(Ordering::Relaxed),
		3,
		"every group went out"
	);
}

/// A subscription whose ranges rank at more than one policy spends free credit on its
/// best group first, not the next in its order: an urgent live group opens before the
/// older history the same oldest-first order would take first.
#[kio::test]
async fn lite07_mixed_ranges_open_the_best_group_first() {
	let mut track = track_producer("test");
	let gate = kio::Producer::new(true);
	let session = SinkSession::gated_open_uni(gate.consume()).with_groups();
	let log = session.log.clone();
	let urgent = lite::Range {
		start: Some(lite::Anchor::Absolute(track::Position::group(5))),
		end: None,
		priority: 9,
		order: Order::Ascending,
	};
	let ranges = [urgent, from_group(0, 1, Order::Ascending)];
	let open = [write_open(&mut track, 0), write_open(&mut track, 5)];
	let (mut run, mut writer, _) = lite07_policy_run(session, &track, &ranges);
	let waiter = kio::Waiter::noop();

	while run.poll_step(&mut writer, &waiter).is_ready() {}
	let groups: std::collections::HashMap<usize, i64> = log.groups().into_iter().collect();
	let opened: Vec<i64> = (log.joins().into_iter()).map(|(_, group)| groups[&group]).collect();
	let at = |priority: i8| crate::priority::group(priority, 0);
	assert_eq!(opened, [at(9), at(1)], "by rank");
	drop(open);
}

/// A group waiting for credit that ages out of its live join into a lower history rank is
/// ranked anew against the groups waiting in the cache before it may take credit, so one that
/// now outranks it takes its place without a track event first, credit freeing as it ages or
/// not, an upstream drop forwarded on that pass or not, and the first contender missing its
/// head, so the cursor passes it for the next.
#[kio::test]
async fn lite07_a_waiting_group_aging_down_lets_a_cached_one_take_its_place() {
	let cases = [
		(false, false, false),
		(true, false, false),
		(true, true, false),
		(true, false, true),
	];
	for (credit, upstream_drop, headless) in cases {
		let mut track = track_producer("test");
		let gate = kio::Producer::new(false);
		let session = SinkSession::gated_open_uni(gate.consume()).with_groups();
		let log = session.log.clone();
		let live = lite::Range {
			start: Some(lite::Anchor::live(Some(Duration::from_secs(1)))),
			end: Some(lite::Anchor::Absolute(track::Position::group(6))),
			priority: 9,
			order: Order::Descending,
		};
		let ranges = [live, from_group(0, 1, Order::Ascending)];
		let (mut run, mut writer, _) = lite07_policy_run(session, &track, &ranges);
		let waiter = kio::Waiter::noop();

		let mut open = vec![write_open(&mut track, 5)];
		while run.poll_step(&mut writer, &waiter).is_ready() {}
		assert_eq!(run.opening.as_ref().map(|serve| serve.key), Some(5));
		// Only the history range wants group 1, below the live group waiting.
		match headless {
			// Its head is gone, so group 2 behind it is the cached contender.
			true => {
				let mut group = track.create_empty(group::Info { start: 1 }).unwrap();
				group.start_at(1).unwrap();
				group
					.write_frame(Frame::new(Timestamp::from_millis(1).unwrap(), b"x".as_slice()))
					.unwrap();
				open.push(group);
				open.push(write_open(&mut track, 2));
			}
			false => open.push(write_open(&mut track, 1)),
		}
		while run.poll_step(&mut writer, &waiter).is_ready() {}
		assert_eq!(
			run.opening.as_ref().map(|serve| serve.key),
			Some(5),
			"group 1 ranks below"
		);

		// Group 6, past the live join's end, supersedes group 5, which ages past the join's
		// max into the history range, where the older group 1 goes first.
		open.push(write_open(&mut track, 6));
		while run.poll_step(&mut writer, &waiter).is_ready() {}
		assert_eq!(
			run.opening.as_ref().map(|serve| serve.key),
			Some(5),
			"group 6 ranks below"
		);
		kio::clock::sim::advance(Duration::from_secs(2)).await;
		*gate.write().ok().unwrap() = credit;
		if upstream_drop {
			track.give_up(3..4, crate::track::Hole::superseded());
		}
		while run.poll_step(&mut writer, &waiter).is_ready() {}
		let first = log.orders().first().map(|(_, order)| *order);
		let contender = if headless { 2 } else { 1 };
		match credit {
			true => assert_eq!(
				first,
				Some(crate::priority::in_group(contender, 0, Order::Ascending)),
				"group {contender} opened first"
			),
			false => assert_eq!(run.opening.as_ref().map(|serve| serve.key), Some(1), "group 5 gave way"),
		}
		drop(open);
	}
}

/// Under congestion, history ranked below the group waiting for credit never holds back a
/// group behind it that outranks that one: it takes the waiting one's place, which waits
/// on, not given up, since its range still wants it.
#[kio::test]
async fn lite07_history_below_a_waiting_group_holds_back_no_group_that_outranks_it() {
	let version = Version::Lite07;
	let mut track = track_producer("test");
	let gate = kio::Producer::new(true);
	let session = SinkSession::gated_open_uni(gate.consume());
	// Oldest first from group 30 at a high priority, and from the start at a low one: the
	// cursor hands groups out oldest first.
	let ranges = [from_group(30, 9, Order::Ascending), from_group(0, 1, Order::Ascending)];
	let (mut run, mut writer, log) = lite07_policy_run(session, &track, &ranges);
	let waiter = kio::Waiter::noop();

	let mut open = vec![write_open(&mut track, 35)];
	while run.poll_step(&mut writer, &waiter).is_ready() {}
	assert_eq!(run.ctx.outcomes.opened.load(Ordering::Relaxed), 1);

	*gate.write().ok().unwrap() = false;
	open.push(write_open(&mut track, 40));
	while run.poll_step(&mut writer, &waiter).is_ready() {}
	assert_eq!(
		run.opening.as_ref().map(|serve| serve.key),
		Some(40),
		"group 40 waits for credit"
	);

	// Group 10 is next oldest first, below group 40; group 30 outranks group 40.
	open.push(write_open(&mut track, 10));
	open.push(write_open(&mut track, 30));
	while run.poll_step(&mut writer, &waiter).is_ready() {}
	assert_eq!(
		run.opening.as_ref().map(|serve| serve.key),
		Some(30),
		"group 30 goes next"
	);
	assert_eq!(drops(&mut writer, &log, version).await, [], "nothing is given up");

	*gate.write().ok().unwrap() = true;
	for group in open {
		group.finish().unwrap();
	}
	while run.poll_step(&mut writer, &waiter).is_ready() {}
	assert_eq!(
		run.ctx.outcomes.opened.load(Ordering::Relaxed),
		4,
		"every group went out"
	);
	assert_eq!(drops(&mut writer, &log, version).await, [], "nothing is given up");
}

/// Step `run` until it parks, which it must within a few steps per cached group: the clock is
/// frozen and nothing lands meanwhile, so a longer run is swapping the waiting group forever.
fn parks(run: &mut TrackRun, writer: &mut Writer<crate::transport::boxed::SendStream, Version>) {
	for _ in 0..100 {
		if run.poll_step(writer, &kio::Waiter::noop()).is_pending() {
			return;
		}
	}
	panic!(
		"group {:?} keeps giving way",
		run.opening.as_ref().map(|serve| serve.key)
	);
}

/// Let `by` pass, each copy's cache pool then waking the reads parked on a deadline it crossed.
async fn elapse(by: Duration, copies: &[&track::Producer]) {
	kio::clock::sim::advance(by).await;
	for copy in copies {
		let _ = (copy.broadcast().pool).poll(crate::clock::Instant::now(), &kio::Waiter::noop());
	}
}

/// A front that switched routes ranks what the replaced copy still drains as the subscriber's
/// ranges do, not as that copy placed them: a live join added since starts at each copy's
/// own latest group, so the replaced one takes for live what the reader reads as history. Two
/// such groups would otherwise each outrank the other while it waits for credit, and take its
/// place forever.
#[kio::test]
async fn lite07_a_replaced_copy_ranks_by_the_readers_ranges() {
	let mut routed = track::Routed::new("test", crate::track::Info::timed());
	for key in [1000, 7000, 8000, 9000, 10_000] {
		write_group(&mut routed.copy, key, key);
	}
	let gate = kio::Producer::new(false);
	let session = SinkSession::gated_open_uni(gate.consume()).with_groups();
	let subscriber = routed
		.logical
		.consume()
		.subscribe(Bounds::new(&[history_at(1, Order::Ascending)], None).groups())
		.now_or_never()
		.expect("an accepted logical track answers at once")
		.unwrap();
	let (mut run, (mut writer, _)) = lite07_policy_run_on(session, subscriber, &[history_at(1, Order::Ascending)]);
	parks(&mut run, &mut writer);
	assert_eq!(run.opening.as_ref().map(|serve| serve.key), Some(1000));

	let mut b = track_producer("test");
	for key in [10_000, 18_000, 20_000] {
		write_group(&mut b, key, key);
	}
	routed.switch(&b);
	parks(&mut run, &mut writer);

	// At the latest group: from 10000 on the replaced copy, from 20000 for the reader.
	let live = lite::Range {
		start: Some(lite::Anchor::live(Some(Duration::ZERO))),
		end: None,
		priority: 9,
		order: Order::Ascending,
	};
	run.update(lite07_add(&run, &[(0, history_at(1, Order::Ascending))], 1, &[live]));
	parks(&mut run, &mut writer);
	assert_eq!(run.opening.as_ref().map(|serve| serve.key), Some(20_000));
}

/// A copy a switch replaced gets nothing past its last group, so that group ages by what lands
/// on the serving copy: aged out of the live join, it ranks as history whether it waits for
/// credit or in the cache, and holds back no fresh group.
#[kio::test]
async fn lite07_a_replaced_copys_last_group_ages_by_the_serving_copy() {
	let live = lite::Range {
		start: Some(lite::Anchor::Joined {
			at: track::Position::group(5000),
			max: Some(Duration::from_secs(2)),
		}),
		end: None,
		priority: 9,
		order: Order::Ascending,
	};
	let urgent = lite::Range {
		end: Some(lite::Anchor::Absolute(track::Position::group(3001))),
		..from_group(3000, 10, Order::Ascending)
	};
	for cached in [false, true] {
		let mut routed = track::Routed::new("test", crate::track::Info::timed());
		for key in [3000, 5000] {
			write_group(&mut routed.copy, key, key);
		}
		let ranges = match cached {
			true => vec![history_at(1, Order::Ascending), live, urgent],
			false => vec![history_at(1, Order::Ascending), live],
		};
		let gate = kio::Producer::new(false);
		let session = SinkSession::gated_open_uni(gate.consume()).with_groups();
		let subscriber = routed
			.logical
			.consume()
			.subscribe(Bounds::new(&ranges, None).groups())
			.now_or_never()
			.expect("an accepted logical track answers at once")
			.unwrap();
		let (mut run, (mut writer, _)) = lite07_policy_run_on(session, subscriber, &ranges);
		parks(&mut run, &mut writer);
		let waiting = if cached { 3000 } else { 5000 };
		assert_eq!(run.opening.as_ref().map(|serve| serve.key), Some(waiting));

		let mut b = track_producer("test");
		if !cached {
			write_group(&mut b, 5000, 5000);
		}
		routed.switch(&b);
		parks(&mut run, &mut writer);
		write_group(&mut b, 6000, 6000);
		parks(&mut run, &mut writer);
		assert_eq!(run.opening.as_ref().map(|serve| serve.key), Some(waiting));

		elapse(Duration::from_secs(3), &[&routed.copy, &b]).await;
		if cached {
			run.update(lite::SubscribeUpdate {
				wanted_group: None,
				priority: 9,
				max_delay: None,
				ranges: lite::Applied::Edit {
					retired: vec![2],
					added: Vec::new(),
					retuned: Vec::new(),
				},
				order: Order::Ascending,
			});
		}
		parks(&mut run, &mut writer);
		assert_eq!(
			run.opening.as_ref().map(|serve| serve.key),
			Some(6000),
			"cached {cached}"
		);
	}
}

/// TEMPORARY MIGRATION, delete with [`TrackRun::keep_joined`]: a deployed 0.22.0..0.22.4 peer sends
/// a `Min Age` of 0 beside a wider `Max Age` to join at the latest group and keep every later one
/// within that max. It gets nothing from before the group it joined at, and a retune moves it nowhere.
#[kio::test]
async fn lite07_a_min_age_of_zero_keeps_the_groups_since_it_joined() {
	let minute = Duration::from_secs(60);
	for max in [None, Some(minute)] {
		let mut track = track_producer("test");
		for key in 0..3 {
			write_group(&mut track, key, key);
		}
		let range = lite::Range {
			start: Some(lite::Anchor::Live { latest: true, max }),
			end: None,
			priority: 2,
			order: Order::Descending,
		};
		let session = SinkSession::new(Log::default()).with_groups().with_unacked_fin();
		let streams = session.log.clone();
		let (mut run, mut writer, log) = lite07_policy_run(session, &track, &[range]);
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		assert_eq!(group_headers(&streams, Version::Lite07), [2], "max {max:?}");
		assert_eq!(starts(&responses(&mut writer, &log).await), [(0, Some(2))]);
		let live = crate::track::Start::live(max);
		assert_eq!(
			run.track.subscription().ranges[0].start,
			live,
			"asks under its own max age"
		);

		// Every later group goes out, though a newer one supersedes each at once.
		for key in 3..6 {
			write_group(&mut track, key, key);
		}
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		assert_eq!(group_headers(&streams, Version::Lite07), [2, 3, 4, 5], "max {max:?}");

		run.update(lite::SubscribeUpdate {
			wanted_group: None,
			priority: 3,
			max_delay: None,
			ranges: lite::Applied::Edit {
				retired: Vec::new(),
				added: Vec::new(),
				retuned: vec![(0, live_at(minute, 3, Order::Descending))],
			},
			order: Order::Descending,
		});
		write_group(&mut track, 6, 6);
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		assert_eq!(group_headers(&streams, Version::Lite07), [2, 3, 4, 5, 6], "max {max:?}");
	}
}

/// A time range retuned before its copy places it ranks only the groups it reads once placed.
#[kio::test]
async fn lite07_a_range_retuned_before_it_is_placed_ranks_what_it_reads() {
	let mut routed = track::Routed::new("test", crate::track::Info::timed());
	let time = lite::Range {
		start: Some(lite::Anchor::Time(5000)),
		end: None,
		priority: 5,
		order: Order::Ascending,
	};
	let ranges = [history_at(1, Order::Ascending), time];
	let gate = kio::Producer::new(false);
	let session = SinkSession::gated_open_uni(gate.consume()).with_groups();
	let subscriber = routed
		.logical
		.consume()
		.subscribe(Bounds::new(&ranges, None).groups())
		.now_or_never()
		.expect("an accepted logical track answers at once")
		.unwrap();
	let (mut run, (mut writer, _)) = lite07_policy_run_on(session, subscriber, &ranges);
	parks(&mut run, &mut writer);
	run.update(lite::SubscribeUpdate {
		wanted_group: None,
		priority: 9,
		max_delay: None,
		ranges: lite::Applied::Edit {
			retired: Vec::new(),
			added: Vec::new(),
			retuned: vec![(
				1,
				time.with_policy(lite::Policy {
					priority: 9,
					order: Order::Ascending,
				}),
			)],
		},
		order: Order::Ascending,
	});
	parks(&mut run, &mut writer);
	for key in [1000, 5000, 6000] {
		write_group(&mut routed.copy, key, key);
	}
	parks(&mut run, &mut writer);
	assert_eq!(run.opening.as_ref().map(|serve| serve.key), Some(5000));
}

/// Whatever the routes, ranges, and groups do while credit is withheld, the subscription parks
/// on the group its own ranges rank highest: none keeps taking another's place, and none a
/// copy ranks by its own placements holds back a better one.
#[kio::test]
async fn lite07_the_best_group_waits_across_routes_and_edits() {
	use rand::{RngExt, SeedableRng};
	const SEC: u64 = 1000;
	let hour = Duration::from_secs(3600);
	for seed in 0..if cfg!(miri) { 2 } else { 100 } {
		let mut rng = rand::rngs::StdRng::seed_from_u64(seed);
		// Half age out of short budgets. The rest never do, so where each group belongs is always
		// known.
		let ages = seed % 2 == 0;
		let policy = |rng: &mut rand::rngs::StdRng| lite::Policy {
			priority: rng.random_range(1..4),
			order: [Order::Ascending, Order::Descending][rng.random_range(0..2)],
		};
		let range = |rng: &mut rand::rngs::StdRng| {
			let start = match rng.random_range(0..4) {
				0 => lite::Anchor::Time(rng.random_range(0..12) * SEC),
				1 => lite::Anchor::Absolute(track::Position {
					group: rng.random_range(1..12) * SEC,
					frame: rng.random_range(0..2),
				}),
				_ => lite::Anchor::live(Some(match ages {
					true => Duration::from_secs(rng.random_range(1..8)),
					false => hour,
				})),
			};
			let policy = policy(rng);
			lite::Range {
				start: Some(start),
				end: None,
				priority: policy.priority,
				order: policy.order,
			}
		};

		let mut routed = track::Routed::new("test", crate::track::Info::timed());
		// Each copy with the last key it is read to, `None` while it serves.
		let mut copies = vec![(routed.copy.clone(), None)];
		let mut held = std::collections::BTreeSet::new();
		for key in 1..6 {
			if rng.random() {
				write_group(&mut routed.copy, key * SEC, key * SEC);
				held.insert(key * SEC);
			}
		}
		let mut live = std::collections::BTreeMap::from([(0, history_at(1, Order::Ascending)), (1, range(&mut rng))]);
		let ranges: Vec<_> = live.values().copied().collect();
		let gate = kio::Producer::new(false);
		let session = SinkSession::gated_open_uni(gate.consume()).with_groups();
		let subscriber = routed
			.logical
			.consume()
			.subscribe(Bounds::new(&ranges, None).groups())
			.now_or_never()
			.expect("an accepted logical track answers at once")
			.unwrap();
		let (mut run, (mut writer, _)) = lite07_policy_run_on(session, subscriber, &ranges);
		parks(&mut run, &mut writer);

		let mut next = 2;
		for _ in 0..12 {
			let (mut retired, mut added, mut retuned) = (Vec::new(), Vec::new(), Vec::new());
			let mut aged = false;
			match rng.random_range(0..6) {
				0 => {
					let boundary = held.last().copied();
					let mut copy = track_producer("test");
					if let Some(key) = boundary {
						write_group(&mut copy, key, key);
					}
					routed.switch(&copy);
					copies.last_mut().unwrap().1 = Some(boundary.unwrap_or(0));
					copies.push((copy, None));
				}
				1 if ages => {
					// Half outlast every budget, so where each group belongs is known again.
					aged = rng.random();
					let secs = if aged { 10 } else { rng.random_range(1..5) };
					let copies: Vec<_> = copies.iter().map(|(copy, _)| copy).collect();
					elapse(Duration::from_secs(secs), &copies).await;
				}
				1 | 2 => {
					let at = rng.random_range(0..copies.len());
					let newest = held.last().copied().unwrap_or(0);
					let (copy, end) = &mut copies[at];
					// Late under a replaced copy's cap, or past everything on the serving one.
					let key = match end {
						Some(end) => rng.random_range(0..=*end / SEC) * SEC,
						None => newest + rng.random_range(1..4) * SEC,
					};
					if held.insert(key) {
						write_group(copy, key, key);
					}
				}
				3 => {
					added.push((next, range(&mut rng)));
					next += 1;
				}
				4 if live.len() > 1 => retired.push(*live.keys().nth(rng.random_range(0..live.len())).unwrap()),
				_ => {
					let (&id, &old) = live.iter().nth(rng.random_range(0..live.len())).unwrap();
					retuned.push((id, old.with_policy(policy(&mut rng))));
				}
			}
			for id in &retired {
				live.remove(id);
			}
			live.extend(added.iter().chain(&retuned).copied());
			if !(retired.is_empty() && added.is_empty() && retuned.is_empty()) {
				let top = lite::Policy::top(live.values().map(lite::Range::policy));
				run.update(lite::SubscribeUpdate {
					wanted_group: None,
					priority: top.priority,
					max_delay: None,
					ranges: lite::Applied::Edit {
						retired,
						added,
						retuned,
					},
					order: top.order,
				});
			}
			parks(&mut run, &mut writer);

			// The best group by the ranges covering it, which the run reads apart from any copy.
			let waiting = run.opening.as_ref().map(|serve| serve.key);
			let best = held.iter().filter_map(|&key| {
				if waiting != Some(key) && !run.track.is_unread(key) {
					return None;
				}
				let frontier = run.covering(key).frontier;
				// Aged out of every finite budget, unless nothing came after it.
				let policy = match aged && held.last() != Some(&key) {
					true => frontier.last().filter(|widest| widest.budget == Duration::MAX)?.policy,
					false => frontier.first()?.policy,
				};
				Some((policy.priority, crate::priority::in_group(key, 0, policy.order), key))
			});
			if let Some((.., best)) = best.max().filter(|_| !ages || aged) {
				assert_eq!(waiting, Some(best), "seed {seed}: {live:?} over {held:?}");
			}
		}
		*gate.write().ok().unwrap() = true;
		parks(&mut run, &mut writer);
		kio::clock::sim::yield_now().await;
	}
}

/// With no stream of its own serving, as when another subscription holds the session's
/// credit, a group waiting for credit still gives way to one that outranks it.
#[kio::test]
async fn lite07_a_waiting_group_gives_way_with_no_stream_of_its_own_serving() {
	let version = Version::Lite07;
	let mut track = track_producer("test");
	let gate = kio::Producer::new(false);
	let session = SinkSession::gated_open_uni(gate.consume());
	let ranges = [from_group(30, 9, Order::Ascending), from_group(0, 1, Order::Ascending)];
	let (mut run, mut writer, log) = lite07_policy_run(session, &track, &ranges);
	let waiter = kio::Waiter::noop();

	let mut open = vec![write_open(&mut track, 10)];
	while run.poll_step(&mut writer, &waiter).is_ready() {}
	assert_eq!(run.opening.as_ref().map(|serve| serve.key), Some(10));
	open.push(write_open(&mut track, 30));
	while run.poll_step(&mut writer, &waiter).is_ready() {}
	assert_eq!(
		run.opening.as_ref().map(|serve| serve.key),
		Some(30),
		"group 30 goes next"
	);

	assert!(open[0].handle().poll_released(&waiter).is_pending());

	*gate.write().ok().unwrap() = true;
	for group in open {
		group.finish().unwrap();
	}
	while run.poll_step(&mut writer, &waiter).is_ready() {}
	assert_eq!(
		run.ctx.outcomes.opened.load(Ordering::Relaxed),
		2,
		"every group went out"
	);
	assert_eq!(drops(&mut writer, &log, version).await, [], "nothing is given up");
}

/// A group that gave way waits in the cache like any group never handed out: once the cache
/// evicts it, it takes no credit, so what waits for credit stays bounded by the cache.
#[kio::test]
async fn lite07_a_group_that_gave_way_then_evicted_takes_no_credit() {
	let version = Version::Lite07;
	let mut track = track_producer("test");
	let gate = kio::Producer::new(false);
	let session = SinkSession::gated_open_uni(gate.consume());
	let (mut run, mut writer, log) = lite07_policy_run(session, &track, &[from_group(0, 0, Order::Descending)]);
	let waiter = kio::Waiter::noop();

	let first = write_open(&mut track, 1);
	while run.poll_step(&mut writer, &waiter).is_ready() {}
	let second = write_open(&mut track, 2);
	while run.poll_step(&mut writer, &waiter).is_ready() {}
	assert_eq!(run.opening.as_ref().map(|serve| serve.key), Some(2), "group 1 gave way");

	first
		.finish()
		.unwrap()
		.handle()
		.abort(Error::Stream(StreamError::Evicted))
		.unwrap();
	*gate.write().ok().unwrap() = true;
	second.finish().unwrap();
	while run.poll_step(&mut writer, &waiter).is_ready() {}
	assert_eq!(
		run.ctx.outcomes.opened.load(Ordering::Relaxed),
		1,
		"only group 2 went out"
	);
	let _ = drops(&mut writer, &log, version).await;
}

/// A group that gave way and whose received copy then fails while a re-offer is held for it
/// is not given up: it goes out from the re-offer, as a group never handed out would.
#[kio::test]
async fn lite07_a_group_that_gave_way_goes_out_from_its_reoffer() {
	let version = Version::Lite07;
	let mut track = track_producer("test");
	track.received();
	let gate = kio::Producer::new(false);
	let session = SinkSession::gated_open_uni(gate.consume());
	let (mut run, mut writer, log) = lite07_policy_run(session, &track, &[from_group(0, 0, Order::Descending)]);
	let waiter = kio::Waiter::noop();
	let at = |millis| Timestamp::from_millis(millis).unwrap();

	let Ok(track::Received::Group(mut first)) = track.create_group_at(group::Info { start: 1 }, 0, 0..0) else {
		panic!("the first copy opens");
	};
	first.write_frame(Frame::new(at(1), b"x".as_slice())).unwrap();
	while run.poll_step(&mut writer, &waiter).is_ready() {}
	let second = write_open(&mut track, 2);
	while run.poll_step(&mut writer, &waiter).is_ready() {}
	assert_eq!(run.opening.as_ref().map(|serve| serve.key), Some(2), "group 1 gave way");

	let Ok(track::Received::Held(hold)) = track.create_group_at(group::Info { start: 1 }, 0, 0..0) else {
		panic!("the re-offer waits on the copy still arriving");
	};
	first.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
	while run.poll_step(&mut writer, &waiter).is_ready() {}
	assert_eq!(drops(&mut writer, &log, version).await, [], "group 1 is not given up");

	let Ok(track::Received::Group(mut again)) = track.create_group_at(group::Info { start: 1 }, 0, 0..0) else {
		panic!("the re-offer takes the group");
	};
	drop(hold);
	again.write_frame(Frame::new(at(1), b"x".as_slice())).unwrap();
	again.finish().unwrap();
	*gate.write().ok().unwrap() = true;
	second.finish().unwrap();
	while run.poll_step(&mut writer, &waiter).is_ready() {}
	assert_eq!(
		run.ctx.outcomes.opened.load(Ordering::Relaxed),
		2,
		"both groups went out"
	);
	assert_eq!(drops(&mut writer, &log, version).await, [], "nothing is given up");
}

/// Once a group gave way, each slot credit returns goes to the best group unread, whether it
/// gave way or never went out: a priority-5 group arriving late during the stall goes
/// before the newer priority-1 group a priority-9 one displaced. A relay's copy, since a
/// track's own publisher finds a group it skipped below its newest one not found.
#[kio::test]
async fn lite07_a_slot_goes_to_the_best_unread_group_once_one_gave_way() {
	let mut track = track_producer("test");
	track.received();
	let gate = kio::Producer::new(false);
	let session = SinkSession::gated_open_uni(gate.consume()).with_groups();
	let log = session.log.clone();
	let only = |key: u64, priority: i8| lite::Range {
		end: Some(lite::Anchor::Absolute(track::Position::group(key + 1))),
		..from_group(key, priority, Order::Descending)
	};
	// Newest first, the subscription's order would take group 2 before group 1.
	let ranges = [only(1, 5), only(2, 1), only(3, 9)];
	let (mut run, mut writer, _) = lite07_policy_run(session, &track, &ranges);
	let waiter = kio::Waiter::noop();

	let mut open = Vec::new();
	for key in [2, 3] {
		open.push(write_open(&mut track, key));
		while run.poll_step(&mut writer, &waiter).is_ready() {}
	}
	assert_eq!(run.opening.as_ref().map(|serve| serve.key), Some(3), "group 2 gave way");
	open.push(write_open(&mut track, 1));
	while run.poll_step(&mut writer, &waiter).is_ready() {}

	*gate.write().ok().unwrap() = true;
	while run.poll_step(&mut writer, &waiter).is_ready() {}
	// Each stream joins its priority's send group as it opens.
	let groups: std::collections::HashMap<usize, i64> = log.groups().into_iter().collect();
	let opened: Vec<i64> = (log.joins().into_iter()).map(|(_, group)| groups[&group]).collect();
	let at = |priority: i8| crate::priority::group(priority, 0);
	assert_eq!(opened, [at(9), at(5), at(1)], "by rank");
	drop(open);
}

/// Once a group gave way, the place refills by rank: the group a retune raised takes the
/// credit a stream returns, ahead of one it used to rank below.
#[kio::test]
async fn lite07_a_retune_ranks_groups_that_gave_way_before_the_slot_refills() {
	let mut track = track_producer("test");
	let gate = kio::Producer::new(false);
	let session = SinkSession::gated_open_uni(gate.consume()).with_groups();
	let log = session.log.clone();
	let lone = lite::Range {
		end: Some(lite::Anchor::Absolute(track::Position::group(2))),
		..from_group(1, 1, Order::Descending)
	};
	let (mut run, mut writer, _) = lite07_policy_run(session, &track, &[lone, from_group(2, 1, Order::Descending)]);
	let waiter = kio::Waiter::noop();

	let mut open = Vec::new();
	for key in [1, 2, 3] {
		open.push(write_open(&mut track, key));
		while run.poll_step(&mut writer, &waiter).is_ready() {}
	}
	assert_eq!(
		run.opening.as_ref().map(|serve| serve.key),
		Some(3),
		"groups 1 and 2 gave way"
	);

	run.update(lite::SubscribeUpdate {
		wanted_group: None,
		priority: 9,
		max_delay: None,
		ranges: lite::Applied::Edit {
			retired: Vec::new(),
			added: Vec::new(),
			retuned: vec![(
				0,
				lone.with_policy(lite::Policy {
					priority: 9,
					order: Order::Descending,
				}),
			)],
		},
		order: Order::Descending,
	});
	*gate.write().ok().unwrap() = true;
	while run.poll_step(&mut writer, &waiter).is_ready() {}
	let streams: Vec<i64> = (log.orders().into_iter())
		.filter(|(stream, _)| *stream == 1)
		.map(|(_, order)| order)
		.collect();
	assert_eq!(
		streams.first(),
		Some(&crate::priority::in_group(1, 0, Order::Descending)),
		"group 1 goes after group 3"
	);
	drop(open);
}

/// A group that gave way and then ages past its budget is named, as one never handed out
/// would be.
#[kio::test]
async fn lite07_a_group_that_gave_way_aging_out_is_named() {
	let version = Version::Lite07;
	let gate = kio::Producer::new(false);
	let mut track = track_producer("test");
	let subscriber = track.subscribe(session().with_max(Duration::from_secs(1)));
	let (mut run, mut writer, log) = lite_run(version, SinkSession::gated_open_uni(gate.consume()), subscriber);
	let waiter = kio::Waiter::noop();

	let mut open = vec![write_open(&mut track, 0)];
	while run.poll_step(&mut writer, &waiter).is_ready() {}
	kio::clock::sim::advance(Duration::from_millis(500)).await;
	open.push(write_open(&mut track, 500));
	while run.poll_step(&mut writer, &waiter).is_ready() {}
	assert_eq!(
		run.opening.as_ref().map(|serve| serve.key),
		Some(500),
		"group 0 gave way"
	);

	// Group 500 landing above lets the clock convict group 0. An update that admits nothing
	// wakes the track side to look.
	kio::clock::sim::advance(Duration::from_secs(3)).await;
	run.update(lite::SubscribeUpdate {
		wanted_group: None,
		priority: 0,
		max_delay: None,
		ranges: lite::Applied::Edit {
			retired: Vec::new(),
			added: Vec::new(),
			retuned: Vec::new(),
		},
		order: Order::Descending,
	});
	while run.poll_step(&mut writer, &waiter).is_ready() {}
	assert_eq!(drops(&mut writer, &log, version).await, [(0, 0)], "group 0 aged out");
	drop(open);
}

/// A blocked stream leaves fresh late groups on the old route. Once its cap
/// expires, polling drops must not wake the publisher again at the same instant.
#[kio::test]
async fn lite07_a_stale_cap_does_not_spin_while_waiting_for_credit() {
	let budget = Duration::from_secs(1);
	let info = crate::track::Info::timed().with_max_age(budget);
	let mut routed = track::Routed::new("test", info.clone());
	let pool = crate::cache::Pool::unbounded();
	let mut serving = track::Producer::new(
		Arc::new(broadcast::Info {
			pool: pool.clone(),
			..Default::default()
		}),
		"test",
		info,
	);
	pool.poll(kio::clock::now(), &kio::Waiter::noop());
	let mut sub = routed
		.logical
		.consume()
		.subscribe(track::Subscription::default().with_max(budget))
		.now_or_never()
		.unwrap()
		.unwrap();
	write_group(&mut routed.copy, 0, 0);
	write_group(&mut routed.copy, 5, 5);
	let held = sub.assert_group();
	assert_eq!(held.start, 5);
	assert_eq!(sub.assert_group().start, 0);
	routed.switch(&serving);
	write_group(&mut serving, 6, 6);

	let gate = kio::Producer::new(false);
	let (mut run, mut writer, _log) = lite07_run(SinkSession::gated_open_uni(gate.consume()), sub);
	let woken = Arc::new(Woken::default());
	let waiter = kio::Waiter::new(woken.clone().into());
	while run.poll_step(&mut writer, &waiter).is_ready() {}
	assert_eq!(run.opening.as_ref().map(|serve| serve.key), Some(6));

	kio::clock::sim::advance(budget / 2).await;
	for key in [4, 2] {
		write_group(&mut routed.copy, key, key);
	}
	drop(held);
	while run.poll_step(&mut writer, &waiter).is_ready() {}
	kio::clock::sim::advance(budget / 2).await;
	woken.0.store(false, Ordering::Relaxed);
	pool.poll(kio::clock::now(), &kio::Waiter::noop());
	assert!(woken.0.load(Ordering::Relaxed), "the publisher wakes at expiry");
	while run.poll_step(&mut writer, &waiter).is_ready() {}
	assert_eq!(run.opening.as_ref().map(|serve| serve.key), Some(6));
	assert!(routed.copy.subscription().is_some(), "group 2 remains fresh");
	woken.0.store(false, Ordering::Relaxed);
	pool.poll(kio::clock::now(), &kio::Waiter::noop());
	assert!(!woken.0.load(Ordering::Relaxed), "expired cap woke the publisher again");
}

/// A group that gave way, refused while the group that took its place waits for credit, wakes
/// the run when it ages out, so its OLD drop goes out without anything else happening first.
#[kio::test]
async fn lite07_a_refused_group_aging_out_wakes_the_run() {
	let version = Version::Lite07;
	let gate = kio::Producer::new(false);
	let pool = crate::cache::Pool::unbounded();
	let mut track = track::Producer::new(
		Arc::new(broadcast::Info {
			pool: pool.clone(),
			..Default::default()
		}),
		"test",
		crate::track::Info::timed(),
	);
	// Driven, so a wall-clock deadline is collected.
	pool.poll(kio::clock::now(), &kio::Waiter::noop());
	let subscriber = track.subscribe(session().with_max(Duration::from_secs(1)));
	let (mut run, mut writer, log) = lite_run(version, SinkSession::gated_open_uni(gate.consume()), subscriber);
	let woken = Arc::new(Woken::default());
	let waiter = kio::Waiter::new(std::task::Waker::from(woken.clone()));

	let mut open = vec![write_open(&mut track, 0)];
	while run.poll_step(&mut writer, &waiter).is_ready() {}
	kio::clock::sim::advance(Duration::from_millis(500)).await;
	open.push(write_open(&mut track, 500));
	while run.poll_step(&mut writer, &waiter).is_ready() {}
	assert_eq!(
		run.opening.as_ref().map(|serve| serve.key),
		Some(500),
		"group 0 gave way"
	);

	woken.0.store(false, Ordering::Relaxed);
	kio::clock::sim::advance(Duration::from_secs(3)).await;
	pool.poll(kio::clock::now(), &kio::Waiter::noop());
	assert!(woken.0.load(Ordering::Relaxed), "group 0 aging out wakes the run");
	while run.poll_step(&mut writer, &waiter).is_ready() {}
	assert_eq!(drops(&mut writer, &log, version).await, [(0, 0)], "group 0 aged out");
	drop(open);
}

/// A live join's `Range End` bounds which groups it delivers, not what ages them: a newer group
/// past it, never sent, still expires the open one before it a full max age after arriving, as
/// it would with no end, whether asked bounded or narrowed by an update.
#[kio::test]
async fn lite07_a_group_past_the_range_end_expires_the_one_before_it() {
	let max = Duration::from_secs(1);
	let at = |group| track::Position::group(group);
	let join = |start, end: Option<u64>| lite::Range {
		start: Some(start),
		end: end.map(|end| lite::Anchor::Absolute(at(end))),
		..lite::Range::OPEN
	};
	let joined = lite::Anchor::Joined {
		at: at(1),
		max: Some(max),
	};
	let live = lite::Anchor::live(Some(max));
	for (asked, narrowed) in [
		(join(joined, None), None),
		(join(joined, Some(4)), None),
		(join(live, Some(4)), None),
		(join(joined, None), Some(join(joined, Some(4)))),
		(join(live, None), Some(join(live, Some(4)))),
	] {
		let mut track = track_producer("test");
		write_group(&mut track, 1, 1);
		write_group(&mut track, 2, 2);
		let open = write_open(&mut track, 3);
		let groups = Log::default();
		let subscriber = track.subscribe(Bounds::new(&[asked], None).groups());
		let (mut run, (mut writer, _)) = lite07_policy_run_on(SinkSession::new(groups.clone()), subscriber, &[asked]);
		settle_run(&mut run, &mut writer).await;
		if let Some(narrowed) = narrowed {
			run.update(lite07_add(&run, &[], 1, &[narrowed]));
			settle_run(&mut run, &mut writer).await;
		}

		// Nothing supersedes group 3 yet, however long it takes.
		elapse(max * 2, &[&track]).await;
		settle_run(&mut run, &mut writer).await;
		assert_eq!(groups.resets(), Vec::<u32>::new(), "{asked:?} {narrowed:?}");

		write_group(&mut track, 4, 4);
		settle_run(&mut run, &mut writer).await;
		elapse(max - Duration::from_millis(1), &[&track]).await;
		settle_run(&mut run, &mut writer).await;
		assert_eq!(groups.resets(), Vec::<u32>::new(), "{asked:?} {narrowed:?}");
		elapse(Duration::from_millis(2), &[&track]).await;
		settle_run(&mut run, &mut writer).await;
		assert_eq!(
			groups.resets(),
			[crate::StreamError::Old.to_code()],
			"{asked:?} {narrowed:?}"
		);
		drop(open);
	}
}

/// A bounded live join wholly behind the live edge under a zero max age names its groups old,
/// while history over the same groups delivers them all.
#[kio::test]
async fn lite07_a_bounded_join_behind_the_edge_is_old_and_history_is_not() {
	let at = |group| track::Position::group(group);
	let range = |start| lite::Range {
		start,
		end: Some(lite::Anchor::Absolute(at(3))),
		..lite::Range::OPEN
	};
	let zero = lite::Anchor::Joined {
		at: at(1),
		max: Some(Duration::ZERO),
	};
	for (start, want) in [
		(Some(zero), Some(1..3)),
		(Some(lite::Anchor::Absolute(at(1))), None),
		(Some(lite::Anchor::Time(1)), None),
		(None, None),
	] {
		let mut track = track_producer("test");
		for key in 1..=5 {
			write_group(&mut track, key, key);
		}
		let asked = range(start);
		let subscriber = track.subscribe(Bounds::new(&[asked], None).groups());
		let (mut run, (mut writer, log)) = lite07_policy_run_on(SinkSession::new(Log::default()), subscriber, &[asked]);
		settle_run(&mut run, &mut writer).await;
		elapse(Duration::from_secs(60), &[&track]).await;
		settle_run(&mut run, &mut writer).await;
		let mut old = rangemap::RangeSet::new();
		for msg in responses(&mut writer, &log).await {
			if let lite::SubscribeResponse::Old(msg) = msg {
				old.insert(msg.groups);
			}
		}
		assert_eq!(
			old.iter().cloned().collect::<Vec<_>>(),
			Vec::from_iter(want),
			"{start:?}"
		);
	}
}

/// A placed join whose first groups its max age expired names them in SUBSCRIBE_OLD from where
/// it was placed, though delivery starts past them, so a relay's one-shot request for the run
/// is accounted for whole and ends.
#[kio::test]
async fn lite07_a_placed_join_names_what_expired_from_its_start() {
	let mut track = track_producer("test");
	for key in 0..5 {
		write_group(&mut track, key * 1000, key * 1000);
	}
	let max = Duration::from_millis(1500);
	let asked = lite::Range {
		start: Some(lite::Anchor::Joined {
			at: track::Position::group(0),
			max: Some(max),
		}),
		end: Some(lite::Anchor::Absolute(track::Position::group(3000))),
		..lite::Range::OPEN
	};
	let subscriber = track.subscribe(Bounds::new(&[asked], None).groups());
	let (mut run, (mut writer, log)) = lite07_policy_run_on(SinkSession::new(Log::default()), subscriber, &[asked]);
	settle_run(&mut run, &mut writer).await;
	let old: Vec<_> = (responses(&mut writer, &log).await.into_iter())
		.filter_map(|msg| match msg {
			lite::SubscribeResponse::Old(old) => Some((old.groups, old.max_age)),
			_ => None,
		})
		.collect();
	assert_eq!(old, [(0..1, max), (1000..1001, max)]);
}

/// Under congestion, a newest-first history group that gives way to a newer one waits for
/// credit rather than being given up: no budget expired it, so no OLD drop may claim one did.
#[kio::test]
async fn lite07_a_newest_first_group_giving_way_waits_rather_than_being_given_up() {
	let version = Version::Lite07;
	let mut track = track_producer("test");
	let gate = kio::Producer::new(true);
	let session = SinkSession::gated_open_uni(gate.consume());
	let (mut run, mut writer, log) = lite07_policy_run(session, &track, &[from_group(0, 0, Order::Descending)]);
	let waiter = kio::Waiter::noop();

	let mut open = vec![write_open(&mut track, 5)];
	while run.poll_step(&mut writer, &waiter).is_ready() {}
	assert_eq!(run.ctx.outcomes.opened.load(Ordering::Relaxed), 1);

	// Group 3 ranks below the stream holding the credit, and group 4 outranks it.
	*gate.write().ok().unwrap() = false;
	open.push(write_open(&mut track, 3));
	while run.poll_step(&mut writer, &waiter).is_ready() {}
	assert_eq!(run.opening.as_ref().map(|serve| serve.key), Some(3));
	open.push(write_open(&mut track, 4));
	while run.poll_step(&mut writer, &waiter).is_ready() {}
	assert_eq!(
		run.opening.as_ref().map(|serve| serve.key),
		Some(4),
		"group 4 goes next"
	);
	assert_eq!(drops(&mut writer, &log, version).await, [], "group 3 is not given up");

	*gate.write().ok().unwrap() = true;
	for group in open {
		group.finish().unwrap();
	}
	while run.poll_step(&mut writer, &waiter).is_ready() {}
	assert_eq!(
		run.ctx.outcomes.opened.load(Ordering::Relaxed),
		3,
		"every group went out"
	);
	assert_eq!(drops(&mut writer, &log, version).await, [], "nothing is given up");
}

/// A retune raising an oldest-first range moves its open streams before the group waiting
/// for credit ranks against them, so the waiting one, newer, never preempts an older one the
/// same range sends first.
#[kio::test]
async fn lite07_a_retune_moves_open_streams_before_the_waiting_group_ranks() {
	let track = track_producer("test");
	let gate = kio::Producer::new(true);
	let session = SinkSession::gated_open_uni(gate.consume()).with_groups();
	let log = session.log.clone();
	let range = history_at(2, Order::Ascending);
	let (mut run, mut writer, _) = lite07_policy_run(session, &track, &[range]);
	let waiter = kio::Waiter::noop();
	// Left open, so its stream keeps serving.
	let mut open = Vec::new();
	for key in [0, 1000] {
		if key == 1000 {
			*gate.write().ok().unwrap() = false;
		}
		let group = track
			.append_group(Frame::new(Timestamp::from_millis(key).unwrap(), b"x".as_slice()))
			.unwrap();
		open.push(group);
		while run.poll_step(&mut writer, &waiter).is_ready() {}
	}
	assert!(run.opening.is_some(), "group 1000 waits for credit");

	run.update(lite::SubscribeUpdate {
		wanted_group: None,
		priority: 7,
		max_delay: None,
		ranges: lite::Applied::Edit {
			retired: Vec::new(),
			added: Vec::new(),
			retuned: vec![(
				0,
				range.with_policy(lite::Policy {
					priority: 7,
					order: Order::Ascending,
				}),
			)],
		},
		order: Order::Ascending,
	});
	while run.poll_step(&mut writer, &waiter).is_ready() {}
	assert_eq!(log.resets(), Vec::<u32>::new(), "group 0 still goes first");
	assert!(run.opening.is_some(), "group 1000 still waits");
}

/// The last group, waiting for credit, still opens when a retune re-ranks it as the track
/// ends and credit frees: the cursor finding nothing left lets the open run.
#[kio::test]
async fn lite07_a_reranked_last_group_opens_once_the_track_ends() {
	let mut track = track_producer("test");
	let gate = kio::Producer::new(false);
	let session = SinkSession::gated_open_uni(gate.consume()).with_groups();
	let log = session.log.clone();
	let range = history_at(2, Order::Descending);
	let (mut run, mut writer, _) = lite07_policy_run(session, &track, &[range]);
	let waiter = kio::Waiter::noop();
	let open = write_open(&mut track, 0);
	while run.poll_step(&mut writer, &waiter).is_ready() {}
	assert_eq!(run.opening.as_ref().map(|serve| serve.key), Some(0));

	let retuned = range.with_policy(lite::Policy {
		priority: 7,
		order: Order::Descending,
	});
	run.update(lite::SubscribeUpdate {
		wanted_group: None,
		priority: 7,
		max_delay: None,
		ranges: lite::Applied::Edit {
			retired: Vec::new(),
			added: Vec::new(),
			retuned: vec![(0, retuned)],
		},
		order: Order::Descending,
	});
	track.finish_at(track::Position::group(1)).unwrap();
	*gate.write().ok().unwrap() = true;
	while run.poll_step(&mut writer, &waiter).is_ready() {}
	assert_eq!(run.opening.as_ref().map(|serve| serve.key), None, "group 0 opened");
	assert_eq!(log.orders().len(), 1, "its stream opened");
	drop(open);
}

/// An update retuning a range's priority moves the in-flight groups it ranks.
#[kio::test]
async fn lite07_a_retuned_range_moves_its_in_flight_groups() {
	let mut track = track_producer("test");
	let session = SinkSession::new(Log::default()).with_groups().with_unacked_fin();
	let log = session.log.clone();
	let range = history_at(2, Order::Descending);
	let (mut run, mut writer, _) = lite07_policy_run(session, &track, &[range]);
	write_group(&mut track, 0, 0);
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	assert_eq!(log.joins(), [(0, 0)]);

	let retuned = range.with_policy(lite::Policy {
		priority: 7,
		order: Order::Descending,
	});
	run.update(lite::SubscribeUpdate {
		wanted_group: None,
		priority: 7,
		max_delay: None,
		ranges: lite::Applied::Edit {
			retired: Vec::new(),
			added: Vec::new(),
			retuned: vec![(0, retuned)],
		},
		order: Order::Descending,
	});
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	assert_eq!(
		log.groups(),
		[(0, crate::priority::group(2, 0)), (1, crate::priority::group(7, 0))]
	);
	assert_eq!(log.joins(), [(0, 0), (0, 1)]);
}

/// A range an update adds over a group already in flight moves it, and so does one that
/// re-adds a retired range's span under a new Range ID: a group goes out at the ranges
/// wanting it now, not those that covered it when it opened.
#[kio::test]
async fn lite07_an_edit_moves_the_in_flight_groups_it_covers() {
	let mut track = track_producer("test");
	let session = SinkSession::new(Log::default()).with_groups().with_unacked_fin();
	let log = session.log.clone();
	let (mut run, mut writer, _) = lite07_policy_run(session, &track, &[history_at(2, Order::Descending)]);
	write_group(&mut track, 0, 0);
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	assert_eq!(log.joins(), [(0, 0)]);

	let mut edit = |retired: Vec<u64>, added: Vec<(u64, lite::Range)>| {
		run.update(lite::SubscribeUpdate {
			wanted_group: None,
			priority: 1,
			max_delay: None,
			ranges: lite::Applied::Edit {
				retired,
				added,
				retuned: Vec::new(),
			},
			order: Order::Descending,
		});
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	};
	edit(Vec::new(), vec![(1, history_at(7, Order::Descending))]);
	assert_eq!(log.joins(), [(0, 0), (0, 1)], "an added range moves it");
	// Retire both and re-add the lower one's span: the group falls back to it, rather than
	// to the subscription's as a whole.
	edit(vec![0, 1], vec![(2, history_at(4, Order::Descending))]);
	assert_eq!(
		log.groups(),
		[
			(0, crate::priority::group(2, 0)),
			(1, crate::priority::group(7, 0)),
			(2, crate::priority::group(4, 0))
		]
	);
	assert_eq!(log.joins(), [(0, 0), (0, 1), (0, 2)], "a re-added span moves it");
}

/// Retiring the range a group in flight goes out at moves it to the range still wanting it,
/// and an edit naming only ranges elsewhere leaves it where it is.
#[kio::test]
async fn lite07_retiring_a_range_moves_the_in_flight_groups_it_covered() {
	let mut track = track_producer("test");
	let session = SinkSession::new(Log::default()).with_groups().with_unacked_fin();
	let log = session.log.clone();
	let ranges = [history_at(2, Order::Descending), history_at(7, Order::Descending)];
	let (mut run, mut writer, _) = lite07_policy_run(session, &track, &ranges);
	write_group(&mut track, 0, 0);
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	assert_eq!(log.groups(), [(0, crate::priority::group(7, 0))]);
	assert_eq!(log.joins(), [(0, 0)]);

	let mut edit = |retired: Vec<u64>, added: Vec<(u64, lite::Range)>| {
		run.update(lite::SubscribeUpdate {
			wanted_group: None,
			priority: 1,
			max_delay: None,
			ranges: lite::Applied::Edit {
				retired,
				added,
				retuned: Vec::new(),
			},
			order: Order::Descending,
		});
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	};
	let later = Some(lite::Anchor::Absolute(track::Position::group(5)));
	let past = lite::Range {
		start: later,
		end: later,
		..history_at(9, Order::Descending)
	};
	edit(Vec::new(), vec![(2, past)]);
	assert_eq!(log.joins(), [(0, 0)], "a range past the group leaves it");
	edit(vec![1], Vec::new());
	assert_eq!(
		log.groups(),
		[(0, crate::priority::group(7, 0)), (1, crate::priority::group(2, 0))]
	);
	assert_eq!(
		log.joins(),
		[(0, 0), (0, 1)],
		"the retired range's group falls to the one left"
	);
}

/// A retune changes only a resolved time range's policy: the range keeps the group it
/// resolved to rather than looking its time up again.
#[kio::test]
async fn lite07_a_retune_keeps_a_time_range_where_it_resolved() {
	let mut track = track_producer("test");
	let session = SinkSession::new(Log::default()).with_groups().with_unacked_fin();
	let range = lite::Range {
		start: Some(lite::Anchor::Time(4500)),
		..history_at(2, Order::Descending)
	};
	let (mut run, mut writer, _) = lite07_policy_run(session, &track, &[range]);
	write_group(&mut track, 4000, 4000);
	write_group(&mut track, 5000, 5000);
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}

	let retuned = range.with_policy(lite::Policy {
		priority: 7,
		order: Order::Ascending,
	});
	run.update(lite::SubscribeUpdate {
		wanted_group: None,
		priority: 7,
		max_delay: None,
		ranges: lite::Applied::Edit {
			retired: Vec::new(),
			added: Vec::new(),
			retuned: vec![(0, retuned)],
		},
		order: Order::Ascending,
	});
	let kept = run.requested.ranges[&0];
	assert_eq!(kept.start, crate::track::Start::Time(4000), "where it resolved");
	assert_eq!((kept.priority, kept.order), (7, Order::Ascending));
}

/// A copy fed over a wire before lite-07, whose answers say nothing of the live edge, learns
/// it from its first live group: until one lands, a range from the oldest group is not
/// answered Empty. Its answer says where the feed starts, and a group's header can land
/// after that and before the group's first frame, which alone shows the edge: that frame
/// wakes the run to answer.
#[kio::test]
async fn lite07_a_copy_from_an_older_wire_learns_its_edge_from_its_first_group() {
	let mut track = track_producer("test");
	track.received();
	track.edge_from_groups();
	track.request_start(None).unwrap();
	let (mut run, mut writer, log) = lite07_run_ranges(&track, &[lite::Range::span(None, 0, None, None)]);
	let waiter = kio::Waiter::noop();
	while run.poll_step(&mut writer, &waiter).is_ready() {}
	assert!(responses(&mut writer, &log).await.is_empty());

	track.start_resolved(5).unwrap();
	let mut group = track.create_empty(group::Info { start: 5 }).unwrap();
	while run.poll_step(&mut writer, &waiter).is_ready() {}
	assert!(
		responses(&mut writer, &log).await.is_empty(),
		"a frameless header shows no edge"
	);

	group
		.write_frame(Frame::new(Timestamp::from_millis(5).unwrap(), b"x".as_slice()))
		.unwrap();
	while run.poll_step(&mut writer, &waiter).is_ready() {}
	let answered = responses(&mut writer, &log).await;
	assert!(
		matches!(
			answered.as_slice(),
			[lite::SubscribeResponse::Start(lite::SubscribeStart {
				id: 0,
				start: Some(5),
				largest: lite::Edge::Largest(_),
			})]
		),
		"{answered:?}"
	);
}

/// A relay's copy that finished holding only groups past a range's time answers that range
/// only once its upstream placed the time, never empty for want of the history it doesn't
/// hold: the subscriber reads an empty answer as no group at or before the time.
#[kio::test]
async fn lite07_a_finished_copy_answers_a_time_only_once_placed() {
	let mut track = track_producer("test");
	track.received();
	track.anchored();
	track.request_start(Some(0)).unwrap();
	let (mut run, mut writer, log) = lite07_run_ranges(&track, &[lite::Range::span(Some(1000), 0, None, None)]);
	write_group(&mut track, 5000, 5000);
	write_group(&mut track, 6000, 6000);
	track.finish_shared().unwrap();
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	assert_eq!(starts(&responses(&mut writer, &log).await), []);

	track.time_starts([(1000, Some(1000))]);
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	assert_eq!(starts(&responses(&mut writer, &log).await), [(0, Some(1000))]);
}

/// A relay's copy that placed one range from its upstream's answer, which also asked for
/// the oldest group held: that range starts where the copy's feed does, so it is answered
/// only once the copy knows, never at the floor delivery started from.
#[kio::test]
async fn lite07_a_range_reaching_back_waits_for_the_copys_start() {
	let mut track = track_producer("test");
	track.received();
	track.anchored();
	track.request_start(Some(0)).unwrap();
	track.time_starts([(5000, Some(5000))]);
	write_group(&mut track, 5000, 5000);
	write_group(&mut track, 6000, 6000);
	let (mut run, mut writer, log) = lite07_run_ranges(
		&track,
		&[
			lite::Range::span(None, 0, Some(5500), None),
			lite::Range::span(Some(5000), 0, Some(6000), None),
		],
	);
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	assert_eq!(starts(&responses(&mut writer, &log).await), [(1, Some(5000))]);

	track.start_resolved(5000).unwrap();
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	assert_eq!(
		starts(&responses(&mut writer, &log).await),
		[(1, Some(5000)), (0, Some(5000))]
	);
}

/// An update before any SUBSCRIBE_START retires the range the SUBSCRIBE carried and adds
/// two on a relay's copy, whose upstream placed one of them: that one is answered at once,
/// where it was placed, without waiting on the other.
#[kio::test]
async fn lite07_a_range_added_before_the_start_is_answered_once_placed() {
	let mut track = track_producer("test");
	track.received();
	track.anchored();
	track.request_start(Some(0)).unwrap();
	track.time_starts([(5000, Some(5000))]);
	write_group(&mut track, 5000, 5000);
	write_group(&mut track, 6000, 6000);
	let (mut run, mut writer, log) = lite07_run_ranges(
		&track,
		&[lite::Range {
			start: Some(lite::Anchor::Time(3000)),
			end: Some(lite::Anchor::Time(4000)),
			..lite::Range::OPEN
		}],
	);
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	assert_eq!(starts(&responses(&mut writer, &log).await), []);

	let added = [
		lite::Range {
			start: Some(lite::Anchor::Time(1000)),
			end: Some(lite::Anchor::Time(2000)),
			..lite::Range::OPEN
		},
		lite::Range {
			start: Some(lite::Anchor::Time(5000)),
			end: Some(lite::Anchor::Time(6000)),
			..lite::Range::OPEN
		},
	];
	run.update(lite07_add(&run, &[], 1, &added));
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	assert_eq!(starts(&responses(&mut writer, &log).await), [(2, Some(5000))]);
}

/// On a relay's copy whose upstream placed one range and still places an older one, the
/// placed range is answered and served at once. The older one is answered once placed,
/// where it starts, below the range answered first.
#[kio::test]
async fn lite07_a_placed_range_goes_out_before_an_older_unplaced_one() {
	let mut track = track_producer("test");
	track.received();
	track.anchored();
	track.request_start(Some(0)).unwrap();
	track.time_starts([(5000, Some(5000))]);
	write_group(&mut track, 5000, 5000);
	write_group(&mut track, 6000, 6000);
	let (mut run, mut writer, log) = lite07_run_ranges(
		&track,
		&[
			lite::Range::span(Some(1000), 0, Some(2000), None),
			lite::Range::span(Some(5000), 0, Some(6000), None),
		],
	);
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	assert_eq!(starts(&responses(&mut writer, &log).await), [(1, Some(5000))]);

	track.time_starts([(1000, Some(1000)), (5000, Some(5000))]);
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	assert_eq!(
		starts(&responses(&mut writer, &log).await),
		[(1, Some(5000)), (0, Some(1000))]
	);
}

/// A gap the publisher never declared might have existed, so the end names it with a
/// DROP rather than a SKIP: here the reader passed it, so it is stale.
#[kio::test]
async fn lite07_end_drops_an_undeclared_gap() {
	let mut track = track_producer("test");
	let subscriber = track.subscribe(None);
	let (mut run, mut writer, log) = lite07_run(SinkSession::new(Log::default()), subscriber);
	let mut run = std::pin::pin!(kio::wait(move |waiter| run.poll(&mut writer, waiter)));

	write_group(&mut track, 0, 0);
	assert!(futures_util::poll!(run.as_mut()).is_pending());
	write_group(&mut track, 2, 2);
	let _track = track.finish().unwrap();
	assert!(futures_util::poll!(run.as_mut()).is_pending(), "the stream stays open");

	// SUBSCRIBE_START for range 0 starting at group 0 (encoded 1), with a Largest (2) of
	// group 0 frame 0 ended, an OLD (5) for groups [1, 2) judged under the reader's max age
	// of zero, which the end gives up on at once, and SUBSCRIBE_END at 3.
	assert_eq!(
		*log.writes.lock().unwrap(),
		[4, 6, 0, 1, 2, 0, 0, 1, 5, 3, 1, 2, 0, 1, 1, 3]
	);
}

/// A key the publisher declared it will never produce goes out as SUBSCRIBE_SKIP, with no
/// stream, even below a group whose stream opens.
#[kio::test]
async fn lite07_sends_a_declared_skip() {
	let mut track = track_producer("test");
	let subscriber = track.subscribe(None);
	let session = Log::default();
	let (mut run, mut writer, log) = lite07_run(SinkSession::new(session.clone()), subscriber);
	write_group(&mut track, 0, 0);
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	track.skip_groups(1..3);
	write_group(&mut track, 3, 3);
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	assert_eq!(group_headers(&session, Version::Lite07), [0, 3]);
	assert_eq!(holes(&mut writer, &log).await, [("skip", 1..3)]);
}

/// A live join placed at a track's first group names the skip its append declared below it,
/// though the join's window starts at that group: a reader tells the track's first packet by it.
#[kio::test]
async fn lite07_a_join_at_the_first_group_names_the_skip_below_it() {
	let track = track_producer("test");
	let subscriber = track.subscribe(None);
	let session = Log::default();
	let (mut run, mut writer, log) = lite07_run(SinkSession::new(session.clone()), subscriber);
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	let mut group = track.append_empty(Timestamp::from_millis(5).unwrap()).unwrap();
	group
		.write_frame(Frame::new(Timestamp::from_millis(5).unwrap(), b"x".as_slice()))
		.unwrap();
	group.finish().unwrap();
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	assert_eq!(group_headers(&session, Version::Lite07), [5]);
	assert_eq!(holes(&mut writer, &log).await, [("skip", 0..5)]);
}

/// A relay learns its upstream's skip below the track's first group on the subscribe stream,
/// which can land after the group's own stream: a join already placed at that group still
/// names the skip once it arrives, as a live join from a viewer does.
#[kio::test]
async fn lite07_a_skip_below_the_first_group_learned_after_the_join_is_named() {
	let live = lite::Range {
		start: Some(lite::Anchor::live(Some(Duration::from_secs(1)))),
		..lite::Range::OPEN
	};
	for ranges in [None, Some(live)] {
		let mut track = track_producer("test");
		let (mut run, mut writer, log, session) = match ranges {
			None => {
				let session = Log::default();
				let (run, writer, log) = lite07_run(SinkSession::new(session.clone()), track.subscribe(None));
				(run, writer, log, session)
			}
			Some(range) => {
				let bounds = Bounds::new(&[range], None);
				let subscriber =
					track.subscribe(track::Subscription::default().with_ranges(bounds.ranges.iter().copied()));
				let session = Log::default();
				let (mut run, writer, log) = lite07_run(SinkSession::new(session.clone()), subscriber);
				asked(&mut run, &bounds.ranges);
				(run, writer, log, session)
			}
		};
		settle_run(&mut run, &mut writer).await;
		write_group(&mut track, 5, 5);
		settle_run(&mut run, &mut writer).await;
		assert_eq!(
			run.answer.from(),
			Some(5),
			"{ranges:?}: the join resolved at the first group"
		);
		assert_eq!(group_headers(&session, Version::Lite07), [5]);
		track.skip_groups(0..5);
		settle_run(&mut run, &mut writer).await;
		assert_eq!(holes(&mut writer, &log).await, [("skip", 0..5)], "{ranges:?}");
	}
}

/// A skip learned after the join that leaves a key below it unaccounted for proves nothing
/// about the first group, so it stays untold, as at the join.
#[kio::test]
async fn lite07_a_late_skip_short_of_key_zero_stays_untold() {
	let mut track = track_producer("test");
	let session = Log::default();
	let (mut run, mut writer, log) = lite07_run(SinkSession::new(session.clone()), track.subscribe(None));
	settle_run(&mut run, &mut writer).await;
	write_group(&mut track, 5, 5);
	settle_run(&mut run, &mut writer).await;
	track.skip_groups(1..5);
	settle_run(&mut run, &mut writer).await;
	assert_eq!(holes(&mut writer, &log).await, []);
}

/// Appending skips the starts between groups, but a whole group's GROUP_END names those in
/// its span first, so the SKIP names only the pause from its end to the next start, and
/// contiguous groups send none, even when each finishes as the next is appended.
#[kio::test]
async fn lite07_skips_only_past_a_whole_groups_end() {
	let track = track_producer("test");
	let subscriber = track.subscribe(None);
	let session = Log::default();
	let (mut run, mut writer, log) = lite07_run(SinkSession::new(session.clone()), subscriber);
	let open = |start: u64| {
		let mut group = track.append_empty(Timestamp::from_millis(start).unwrap()).unwrap();
		group
			.write_frame(Frame::new(Timestamp::from_millis(start).unwrap(), b"x".as_slice()))
			.unwrap();
		group
	};
	// Each group finishes as the next is appended, before the publisher runs again.
	let group = open(0);
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	group.finish_at(4).unwrap();
	let group = open(4);
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	group.finish_at(6).unwrap();
	let group = open(10);
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	group.finish_at(12).unwrap();
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	assert_eq!(group_headers(&session, Version::Lite07), [0, 4, 10]);
	assert_eq!(holes(&mut writer, &log).await, [("skip", 6..10)]);
}

/// A drop of a group held whole names its span, which no other group starts inside, so the
/// subscriber accounts for those starts too.
#[kio::test]
async fn lite07_a_whole_groups_drop_names_its_span() {
	let mut track = track_producer("test");
	track.received();
	let subscriber = track.subscribe(None);
	let (mut run, mut writer, log) = lite07_run(SinkSession::new(Log::default()), subscriber);
	write_group(&mut track, 0, 0);
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	let mut group = track.create_empty(group::Info { start: 3 }).unwrap();
	group
		.write_frame(Frame::new(Timestamp::from_millis(3).unwrap(), b"x".as_slice()))
		.unwrap();
	group.finish_at(6).unwrap();
	forward(&mut run, 3..4, &Hole::Drop, &mut writer);
	assert_eq!(holes(&mut writer, &log).await, [("drop", 3..6)]);
	// A skip names only the starts it covers.
	forward(&mut run, 1..3, &Hole::Skip, &mut writer);
	assert_eq!(holes(&mut writer, &log).await, [("drop", 3..6), ("skip", 1..3)]);
}

/// A whole group's span holds no other start, so the end of the track names none of them,
/// while the gap past its end that nothing declared is dropped as any other.
#[kio::test]
async fn lite07_a_whole_groups_span_is_not_dropped_at_the_end() {
	let mut track = track_producer("test");
	let subscriber = track.subscribe(None);
	let (mut run, mut writer, log) = lite07_run(SinkSession::new(Log::default()), subscriber);
	let mut run = std::pin::pin!(kio::wait(move |waiter| run.poll(&mut writer, waiter)));

	let mut group = track.create_empty(group::Info { start: 0 }).unwrap();
	group
		.write_frame(Frame::new(Timestamp::from_millis(0).unwrap(), b"x".as_slice()))
		.unwrap();
	group.finish_at(4).unwrap();
	assert!(futures_util::poll!(run.as_mut()).is_pending());
	write_group(&mut track, 6, 6);
	let _track = track.finish().unwrap();
	assert!(futures_util::poll!(run.as_mut()).is_pending(), "the stream stays open");

	let writes = log.writes.lock().unwrap().clone();
	let mut buf = writes.as_slice();
	let mut holes = Vec::new();
	while !buf.is_empty() {
		let (msg, size) = lite::SubscribeResponse::decode_slice(buf, Version::Lite07).unwrap();
		buf = &buf[size..];
		match msg {
			lite::SubscribeResponse::Drop(drop) => holes.push(("drop", drop.groups)),
			lite::SubscribeResponse::Old(old) => holes.push(("old", old.groups)),
			_ => {}
		}
	}
	// Superseded, judged under the subscription's live-join max age.
	assert_eq!(holes, vec![("old", 4..6)]);
}

/// A reset that may have cut a GROUP_END after the header arrived names the starts it told
/// again, as a skip.
#[kio::test]
async fn lite07_a_cut_group_end_is_named_again() {
	let track = track_producer("test");
	let subscriber = track.subscribe(None);
	let (mut run, mut writer, log) = lite07_run(SinkSession::new(Log::default()), subscriber);
	let mut group = track.append_empty(Timestamp::from_millis(0).unwrap()).unwrap();
	group
		.write_frame(Frame::new(Timestamp::from_millis(0).unwrap(), b"x".as_slice()))
		.unwrap();
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	group.finish_at(3).unwrap();
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	// The GROUP_END told 1 and 2, so nothing else names them.
	assert_eq!(holes(&mut writer, &log).await, []);

	// Group 0's stream reset after its GROUP_END, unacknowledged.
	run.ctx.outcomes.cut.lock().unwrap().push(1..3);
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	assert_eq!(holes(&mut writer, &log).await, [("skip", 1..3)]);
}

/// A stream reset after its header but before its GROUP_END still accounts for its group, but
/// tells none of the starts inside its span: once the group finishes whole, they are skipped,
/// whether it finished before the reset or after, and once only.
#[kio::test]
async fn lite07_a_reset_before_the_group_end_skips_its_span() {
	let version = Version::Lite07;
	for finished_first in [false, true] {
		let track = track_producer("test");
		let session = SinkSession::new(Log::default());
		let streams = session.log.clone();
		let (mut run, mut writer, log) = lite07_run(session, track.subscribe(None));
		let mut group = track.create_empty(group::Info { start: 0 }).unwrap();
		group
			.write_frame(Frame::new(Timestamp::from_millis(0).unwrap(), b"x".as_slice()))
			.unwrap();
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		assert_eq!(group_headers(&streams, version), [0], "the header went out");

		streams.stop_sends(version.encode_stream_code(&crate::StreamError::Cancel));
		// The next frame wakes the stream to the stop.
		group
			.write_frame(Frame::new(Timestamp::from_millis(1).unwrap(), b"y".as_slice()))
			.unwrap();
		let mut open = Some(group);
		if finished_first {
			open.take().unwrap().finish_at(3).unwrap();
		}
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		assert_eq!(
			group_resets(&streams, version).len(),
			1,
			"finished first: {finished_first}"
		);
		if let Some(group) = open {
			assert_eq!(holes(&mut writer, &log).await, [], "the span is not known yet");
			group.finish_at(3).unwrap();
			while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		}
		// Named while the track is live, not left for its end.
		assert_eq!(
			holes(&mut writer, &log).await,
			[("skip", 1..3)],
			"finished first: {finished_first}"
		);
		// Group 3 follows; the end of the track names nothing again.
		let mut track = track;
		write_group(&mut track, 3, 3);
		let _track = track.finish().unwrap();
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		assert_eq!(
			holes(&mut writer, &log).await,
			[("skip", 1..3)],
			"finished first: {finished_first}"
		);
	}
}

/// Retiring the last reset EndWatch disarms the track idle gate so a finished subscription
/// whose peer FIN'd closes cleanly, both when the group ends without a skip and when unbounded.
#[kio::test]
async fn lite07_a_reset_watch_retiring_wakes_a_parked_finished_subscription() {
	let version = Version::Lite07;
	for (bounded, end_at) in [(true, None), (false, Some(3))] {
		let track = track_producer("test");
		let session = SinkSession::new(Log::default());
		let streams = session.log.clone();
		let range = lite::Range {
			start: Some(lite::Anchor::Absolute(track::Position { group: 0, frame: 0 })),
			end: bounded.then_some(lite::Anchor::Absolute(track::Position { group: 3, frame: 0 })),
			..lite::Range::OPEN
		};
		let bounds = Bounds::new(&[range], None);
		let (run, mut writer, log) = lite07_run(session, track.subscribe(bounds.groups()));
		let mut run = TrackRun::new(run.ctx, run.track, bounds, 0, (run.steer_tx, run.steerings));

		let mut group = track.create_empty(group::Info { start: 0 }).unwrap();
		group
			.write_frame(Frame::new(Timestamp::from_millis(0).unwrap(), b"x".as_slice()))
			.unwrap();
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		assert_eq!(group_headers(&streams, version), [0]);

		streams.stop_sends(version.encode_stream_code(&crate::StreamError::Cancel));
		group
			.write_frame(Frame::new(Timestamp::from_millis(1).unwrap(), b"y".as_slice()))
			.unwrap();
		let _finished_track = track.finish().unwrap();
		run.set_peer_fin();

		{
			let mut serving = std::pin::pin!(kio::wait(|waiter| run.poll(&mut writer, waiter)));
			assert!(
				futures_util::poll!(serving.as_mut()).is_pending(),
				"bounded={bounded}: open reset watch holds the finished subscription open"
			);

			match end_at {
				Some(end) => group.finish_at(end).unwrap(),
				None => group.finish().unwrap(),
			};
			serving.await.unwrap();
		}
		let expected = match end_at {
			Some(end) => vec![("skip", 1..end)],
			None => vec![],
		};
		assert_eq!(holes(&mut writer, &log).await, expected, "bounded={bounded}");
	}
}

#[kio::test]
async fn lite07_a_queued_old_keeps_its_max_age() {
	let mut track = track_producer("test");
	let short = Duration::from_millis(100);
	let long = Duration::from_secs(1);
	let range = |max| live_at(max, 0, Order::Descending);
	let (mut run, mut writer, log) = lite07_policy_run(SinkSession::new(Log::default()), &track, &[range(short)]);
	write_group(&mut track, 0, 0);
	settle_run(&mut run, &mut writer).await;
	assert!(run.answer.from().is_some());

	let group = track.create_empty(group::Info { start: 3 }).unwrap();
	run.open(group.consume(), 0, None);
	let mut failed = run.opening.take().unwrap();
	failed.settle_failed(&StreamError::Old.into());
	run.ctx.outcomes.cut.lock().unwrap().push(1..3);
	assert!(run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready());
	run.update(lite::SubscribeUpdate {
		wanted_group: None,
		priority: 0,
		order: Order::Descending,
		max_delay: None,
		ranges: lite::Applied::Edit {
			retired: Vec::new(),
			added: Vec::new(),
			retuned: vec![(0, range(long))],
		},
	});
	settle_run(&mut run, &mut writer).await;
	let named = responses(&mut writer, &log)
		.await
		.into_iter()
		.find_map(|response| match response {
			lite::SubscribeResponse::Old(old) if old.groups == (3..4) => Some(old.max_age),
			_ => None,
		});
	assert_eq!(named, Some(short));
}

/// A whole group whose stream fails before its GROUP_END names its span in its drop, which
/// tells the rest of the span too, so the end of the track names none of it again.
#[kio::test]
async fn lite07_a_failed_whole_groups_span_is_not_dropped_again_at_the_end() {
	let mut track = track_producer("test");
	let subscriber = track.subscribe(None);
	let (mut run, mut writer, log) = lite07_run(SinkSession::new(Log::default()), subscriber);
	write_group(&mut track, 0, 0);
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	// Group 0's stream failed while its span reached 4.
	run.ctx.outcomes.dropped.lock().unwrap().push(dropped(0..4));
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	write_group(&mut track, 6, 6);
	let _track = track.finish().unwrap();
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	assert_eq!(holes(&mut writer, &log).await, [("drop", 0..4), ("old", 4..6)]);
}

/// A relay forwards no SKIP over a DROP it already forwarded for the same groups: every
/// drop is final on the wire, though the track itself records the skip.
#[kio::test]
async fn no_skip_goes_out_over_a_forwarded_drop() {
	for version in [Version::Lite07, Version::Lite06] {
		let mut track = track_producer("test");
		track.received();
		let subscriber = track.subscribe(None);
		let (mut run, mut writer, log) = lite_run(version, SinkSession::new(Log::default()), subscriber);
		write_group(&mut track, 0, 0);
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		assert!(run.answer.resolved().is_some(), "{version}: started");
		track.give_up(1..3, Hole::Drop);
		write_group(&mut track, 3, 3);
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		track.skip_groups(0..4);
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		kio::wait(|waiter| writer.poll_flush(waiter)).await.unwrap();

		let writes = log.writes.lock().unwrap().clone();
		let mut buf = writes.as_slice();
		let mut holes = Vec::new();
		while !buf.is_empty() {
			let (msg, size) = lite::SubscribeResponse::decode_slice(buf, version).unwrap();
			buf = &buf[size..];
			match msg {
				lite::SubscribeResponse::Skip(skip) => holes.push(("skip", skip.groups)),
				lite::SubscribeResponse::Drop(drop) => holes.push(("drop", drop.groups)),
				lite::SubscribeResponse::Old(old) => holes.push(("old", old.groups)),
				_ => {}
			}
		}
		assert_eq!(holes, [("drop", 1..3)], "{version}");
	}
}

/// A huge declared skip goes out at a cost independent of its length, as one SUBSCRIBE_SKIP,
/// and the end settles over it.
#[kio::test]
async fn lite07_skips_a_huge_run_at_once() {
	const FAR: u64 = 1 << 61;
	let mut track = track_producer("test");
	let subscriber = track.subscribe(None);
	let session = Log::default();
	let (mut run, mut writer, log) = lite07_run(SinkSession::new(session.clone()), subscriber);
	write_group(&mut track, 0, 0);
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	track.skip_groups(1..FAR);
	track.skip_groups(FAR + 1..FAR + 5);
	write_group(&mut track, FAR, 1);
	let _track = track.finish().unwrap();
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	kio::wait(|waiter| writer.poll_flush(waiter)).await.unwrap();

	let writes = log.writes.lock().unwrap().clone();
	let mut buf = writes.as_slice();
	let (mut skips, mut drops) = (Vec::new(), 0);
	while !buf.is_empty() {
		let (msg, size) = lite::SubscribeResponse::decode_slice(buf, Version::Lite07).unwrap();
		buf = &buf[size..];
		match msg {
			lite::SubscribeResponse::Skip(skip) => skips.push((skip.groups.start, skip.groups.end)),
			lite::SubscribeResponse::Drop(_) | lite::SubscribeResponse::Old(_) => drops += 1,
			_ => {}
		}
	}
	assert_eq!((skips, drops), (vec![(1, FAR), (FAR + 1, FAR + 5)], 0));
	assert_eq!(group_headers(&session, Version::Lite07), [0, FAR]);
}

/// A relay that holds only the first group of a backlog answers with the largest its
/// source reported, so a live joiner downstream starts at the newest group rather than
/// the oldest one the budget serves.
#[kio::test]
async fn lite07_start_reports_the_sources_largest() {
	let mut track = track_producer("test");
	// The source answered with group 4 as its largest; only group 0 has landed.
	track.report_largest(track::Position::group(4), false);
	let subscriber = track.subscribe(None);
	let (mut run, mut writer, log) = lite07_run(SinkSession::new(Log::default()), subscriber);
	write_group(&mut track, 0, 0);
	while run.answer.resolved().is_none() {
		assert!(run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready());
	}
	kio::wait(|waiter| writer.poll_flush(waiter)).await.unwrap();

	let writes = log.writes.lock().unwrap().clone();
	let (msg, _) = lite::SubscribeResponse::decode_slice(&writes, Version::Lite07).unwrap();
	let lite::SubscribeResponse::Start(start) = msg else {
		panic!("expected SUBSCRIBE_START, got {msg:?}");
	};
	assert_eq!(
		(start.start, start.largest),
		(
			Some(0),
			lite::Edge::Largest(lite::Largest {
				position: track::Position::group(4),
				ended: false,
			})
		)
	);
}

/// SUBSCRIBE_START says whether its largest group ended: one closed or finished here, or one
/// the source said ended. Open and skipped groups both report Largest Ended = 0.
#[kio::test]
async fn lite07_start_says_whether_the_largest_ended() {
	for (case, ended) in [
		("open", false),
		("closed", true),
		("reported", true),
		("skipped", false),
	] {
		let mut track = track_producer("test");
		write_group(&mut track, 0, 0);
		let position = track::Position::group(4);
		let mut group = track.create_empty(group::Info { start: position.group }).unwrap();
		group
			.write_frame(Frame::new(group.key_time(), b"x".as_slice()))
			.unwrap();
		match case {
			"closed" => drop(group.finish().unwrap()),
			"reported" => track.report_largest(position, true),
			"skipped" => group.skip(),
			_ => {}
		}
		let (mut run, mut writer, log) = lite07_run_ranges(&track, &[lite::Range::span(Some(0), 0, None, None)]);
		while run.answer.resolved().is_none() {
			assert!(run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready());
		}
		kio::wait(|waiter| writer.poll_flush(waiter)).await.unwrap();

		let writes = log.writes.lock().unwrap().clone();
		let (msg, _) = lite::SubscribeResponse::decode_slice(&writes, Version::Lite07).unwrap();
		let lite::SubscribeResponse::Start(start) = msg else {
			panic!("expected SUBSCRIBE_START, got {msg:?}");
		};
		assert_eq!(start.start, Some(0), "{case}");
		assert_eq!(
			start.largest,
			lite::Edge::Largest(lite::Largest { position, ended }),
			"{case}"
		);
	}
}

/// The SUBSCRIBE_DROP and SUBSCRIBE_OLD ranges a run loop's subscribe stream carried, once
/// flushed, each as its first and last group.
async fn drops(
	writer: &mut Writer<crate::transport::boxed::SendStream, Version>,
	log: &Log,
	version: Version,
) -> Vec<(u64, u64)> {
	// The serve flushes what the run loop buffered before its FIN.
	kio::wait(|waiter| writer.poll_flush(waiter)).await.unwrap();
	let writes = log.writes.lock().unwrap().clone();
	let mut buf = writes.as_slice();
	let mut drops = Vec::new();
	while !buf.is_empty() {
		let (msg, size) = lite::SubscribeResponse::decode_slice(buf, version).unwrap();
		buf = &buf[size..];
		if let lite::SubscribeResponse::Drop(lite::SubscribeDrop { groups })
		| lite::SubscribeResponse::Old(lite::SubscribeOld { groups, .. }) = msg
		{
			drops.push((groups.start, groups.end - 1));
		}
	}
	drops
}

/// A group whose stream failed before any GROUP_END, dropped for no verdict of its own.
fn dropped(span: Range<u64>) -> Dropped {
	Dropped {
		span,
		ended: false,
		cause: GroupDrop::Verdict(Hole::Drop),
	}
}

/// The lite-07 SUBSCRIBE_SKIP, SUBSCRIBE_DROP, and SUBSCRIBE_OLD messages a run loop's
/// subscribe stream carried, in order, once flushed.
async fn holes(
	writer: &mut Writer<crate::transport::boxed::SendStream, Version>,
	log: &Log,
) -> Vec<(&'static str, Range<u64>)> {
	responses(writer, log)
		.await
		.into_iter()
		.filter_map(|msg| match msg {
			lite::SubscribeResponse::Skip(skip) => Some(("skip", skip.groups)),
			lite::SubscribeResponse::Drop(drop) => Some(("drop", drop.groups)),
			lite::SubscribeResponse::Old(old) => Some(("old", old.groups)),
			_ => None,
		})
		.collect()
}

/// A stale (OLD) drop is final on every version: a final drop of the same group does not go
/// out over it, and a group handed out after it, as when a front switches to a route that
/// delivers what the old route reported stale, is not served.
#[kio::test]
async fn a_stale_drop_is_final() {
	for version in [Version::Lite06, Version::Lite07] {
		let mut track = track_producer("test");
		let subscriber = track.subscribe(None);
		let (mut run, mut writer, log) = lite_run(version, SinkSession::new(Log::default()), subscriber);
		write_group(&mut track, 0, 0);
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		assert!(run.answer.resolved().is_some(), "{version}: started");
		let stale = Hole::stale(Duration::from_secs(1));
		forward(&mut run, 1..3, &stale, &mut writer);
		forward(&mut run, 1..2, &Hole::Drop, &mut writer);
		write_group(&mut track, 2, 2);
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}

		assert_eq!(drops(&mut writer, &log, version).await, [(1, 2)], "{version}");
		assert_eq!(run.ctx.outcomes.opened.load(Ordering::Relaxed), 1, "{version}");
	}
}

/// An update reopens no drop: a stale group already named in SUBSCRIBE_DROP stays dropped
/// whether the update widens the max age past it or keeps the budget, and so does a group
/// whose stream expired. Nothing is sent again for either.
#[kio::test]
async fn an_update_reopens_no_drop() {
	for version in [Version::Lite05, Version::Lite06, Version::Lite07] {
		for widen in [true, false] {
			let mut track = track_producer("test");
			let budget = Duration::from_millis(1500);
			let subscriber = track.subscribe(session().with_max(budget));
			let (mut run, mut writer, log) = lite_run(version, SinkSession::new(Log::default()), subscriber);
			write_group(&mut track, 0, 0);
			while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
			// Groups 1 and 2 reach 2s and 3s, at least 1.5s behind the 6s edge.
			for (key, millis) in [(1, 1000), (2, 2000), (3, 3000), (4, 6000)] {
				write_group(&mut track, key, millis);
			}
			while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
			// Group 3's stream expired, as a blocked transport would leave it.
			run.ctx.outcomes.dropped.lock().unwrap().push(dropped(3..4));
			while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
			let case = format!("{version:?}, widen={widen}");
			assert_eq!(run.ctx.outcomes.opened.load(Ordering::Relaxed), 3, "{case}");
			assert_eq!(drops(&mut writer, &log, version).await, [(1, 2), (3, 3)], "{case}");

			run.update(lite::SubscribeUpdate {
				wanted_group: None,
				priority: 0,
				max_delay: Some(if widen { Duration::from_secs(10) } else { budget }),
				ranges: kept_range(version, lite::Range::span(None, 0, None, None)),
				order: Order::Descending,
			});
			while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
			assert_eq!(run.ctx.outcomes.opened.load(Ordering::Relaxed), 3, "{case}: no stream");
			assert_eq!(
				drops(&mut writer, &log, version).await,
				[(1, 2), (3, 3)],
				"{case}: no drop again"
			);
		}
	}
}

/// None of what a range asks for exists on a finished track that holds others: a start past the
/// range says so without a FIN, so an update raising its end still delivers them. An empty track
/// holds nothing to widen to, so its end FINs.
#[kio::test]
async fn an_empty_range_stays_open_to_a_widening() {
	for version in [Version::Lite05, Version::Lite06] {
		let mut track = track_producer("test");
		write_group(&mut track, 5, 5000);
		track.finish_at(track::Position::group(6)).unwrap();
		let bounded = track::Subscription::default().with_range(1..3);
		let ranges = |end| vec![lite::Range::span(Some(1), 0, end, None)];
		let run_on = |track: &track::Producer| {
			let subscriber = track.subscribe(bounded.clone());
			let (run, writer, log) = lite_run(version, SinkSession::new(Log::default()), subscriber);
			let bounds = Bounds::new(&ranges(Some(2)), None);
			let run = TrackRun::new(run.ctx, run.track, bounds, 1, (run.steer_tx, run.steerings));
			(run, writer, log)
		};

		let (mut run, mut writer, _log) = run_on(&track);
		parks(&mut run, &mut writer);
		assert_eq!(run.answer.resolved(), Some(3), "{version}: past the range");
		assert_eq!(run.ctx.outcomes.opened.load(Ordering::Relaxed), 0, "{version}");

		run.replace(lite::SubscribeUpdate {
			wanted_group: None,
			priority: 0,
			max_delay: None,
			ranges: ranges(None),
			order: Order::Descending,
		});
		while let Poll::Ready(step) = run.poll_step(&mut writer, &kio::Waiter::noop()) {
			if step.unwrap().is_break() {
				break;
			}
		}
		assert_eq!(run.ctx.outcomes.opened.load(Ordering::Relaxed), 1, "{version}: widened");

		let mut empty = track_producer("empty");
		empty.finish_at(track::Position::group(0)).unwrap();
		let (mut run, mut writer, _) = run_on(&empty);
		let ended = loop {
			match run.poll_step(&mut writer, &kio::Waiter::noop()) {
				Poll::Ready(Ok(ControlFlow::Continue(()))) => {}
				step => break matches!(step, Poll::Ready(Ok(ControlFlow::Break(())))),
			}
		};
		assert!(ended, "{version}: an empty track FINs");
	}
}

/// A relay's copy settling the range it serves without learning the track's end parks the
/// subscription, once the drops that settled it are on the wire: nothing wakes it to send them later.
#[kio::test]
async fn a_settled_range_sends_its_drops_before_parking() {
	for version in [Version::Lite05, Version::Lite06] {
		let mut track = track_producer("test");
		track.received();
		track.start_resolved(1).unwrap();
		let subscriber = track.subscribe(track::Subscription::default().with_range(1..10));
		let (run, mut writer, log) = lite_run(version, SinkSession::new(Log::default()), subscriber);
		let bounds = Bounds::new(&[lite::Range::span(Some(1), 0, Some(9), None)], None);
		let mut run = TrackRun::new(run.ctx, run.track, bounds, 1, (run.steer_tx, run.steerings));
		write_group(&mut track, 1, 1000);
		parks(&mut run, &mut writer);
		assert_eq!(run.answer.resolved(), Some(1), "{version}");

		let asked = track::Settled {
			start: Some(1),
			end: 10,
			budget: Duration::MAX,
			ended: true,
		};
		track.settle_range(asked, None);
		parks(&mut run, &mut writer);
		let sent = log.writes.lock().unwrap().len();
		kio::wait(|waiter| writer.poll_flush(waiter)).await.unwrap();
		assert_eq!(log.writes.lock().unwrap().len(), sent, "{version}: left unsent");
		assert!(run.track.record_mut().told(9), "{version}: the drops went out");
	}
}

/// A group whose stream wrote its FIN, and on lite-07 its GROUP_END, but goes stale before
/// its last byte is acknowledged resets with OLD, so its bytes stop holding the send window. Before
/// lite-07 a stale drop names it; lite-07's reset delivers the header instead, so a
/// subscriber that read the stream whole first is never told otherwise, unless the
/// transport resets plainly, which may lose the header, so a drop names the group again.
/// It is never served again: the reset is final even when a later update widens the budget.
#[kio::test]
async fn a_stale_unacknowledged_fin_is_never_served_again() {
	for (version, plain) in [
		(Version::Lite06, false),
		(Version::Lite07, false),
		(Version::Lite07, true),
	] {
		let budget = Duration::from_millis(1500);
		let mut track = track_producer("test");
		let subscriber = track.subscribe(track::Subscription::default().with_max(budget));
		let session = Log::default();
		session.ack(0);
		let sink = SinkSession::new(session.clone()).with_unacked_fin();
		let sink = if plain { sink.with_plain_reset() } else { sink };
		let (mut run, mut writer, log) = lite_run(version, sink, subscriber);
		let update = |max_delay| lite::SubscribeUpdate {
			wanted_group: None,
			priority: 0,
			max_delay: Some(max_delay),
			ranges: kept_range(version, lite::Range::span(None, 0, None, None)),
			order: Order::Descending,
		};

		// Group 0 goes out whole: every frame and the FIN, which the peer has yet to
		// acknowledge.
		write_group(&mut track, 0, 0);
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		assert_eq!(run.ctx.outcomes.opened.load(Ordering::Relaxed), 1, "{version}");

		// A group 1s in, and one at 6s leaves group 0 past the budget while its FIN is still
		// unacknowledged.
		write_group(&mut track, 1000, 1000);
		write_group(&mut track, 6000, 6000);
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		let reliable = version.has_reliable_reset() && !plain;
		let dropped: &[(u64, u64)] = match reliable {
			true => &[],
			false => &[(0, 0)],
		};
		assert_eq!(drops(&mut writer, &log, version).await, dropped, "{version}");
		assert_eq!(
			group_resets(&session, version),
			[(0, reliable, StreamError::Old)],
			"{version}"
		);

		let opened = run.ctx.outcomes.opened.load(Ordering::Relaxed);
		run.update(update(Duration::from_secs(10)));
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		assert_eq!(
			run.ctx.outcomes.opened.load(Ordering::Relaxed),
			opened,
			"{version}: group 0 is not served again"
		);
		assert_eq!(drops(&mut writer, &log, version).await, dropped, "{version}");
	}
}

/// Lite-05 and later name every key below the end that the subscription never
/// got once the track ends: one skipped between groups, and one past the last.
#[kio::test]
async fn the_end_drops_the_keys_never_served() {
	for version in [Version::Lite05, Version::Lite06] {
		let mut track = track_producer("test");
		let subscriber = track.subscribe(None);
		let (mut run, mut writer, log) = lite_run(version, SinkSession::new(Log::default()), subscriber);
		{
			let mut run = std::pin::pin!(kio::wait(|waiter| run.poll(&mut writer, waiter)));
			track.finish_at(track::Position::group(4)).unwrap();
			write_group(&mut track, 0, 0);
			assert!(futures_util::poll!(run.as_mut()).is_pending());
			write_group(&mut track, 2, 2);
			// The last producer going ends the track with group 3 never produced.
			drop(track);
			run.await.unwrap();
		}
		assert_eq!(drops(&mut writer, &log, version).await, [(1, 1), (3, 3)], "{version:?}");
	}
}

/// An upstream DROP is forwarded while the track is still live, and the end sweep
/// does not name it again.
#[kio::test]
async fn an_explicit_drop_is_forwarded_early_once() {
	for version in [Version::Lite05, Version::Lite06] {
		let mut track = track_producer("test");
		let subscriber = track.subscribe(None);
		let (mut run, mut writer, log) = lite_run(version, SinkSession::new(Log::default()), subscriber);
		write_group(&mut track, 0, 0);
		while run.answer.resolved().is_none() {
			assert!(run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready());
		}

		track.drop_groups(1..2);
		assert!(run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready());
		assert_eq!(drops(&mut writer, &log, version).await, [(1, 1)], "{version:?}");

		track.finish_at(track::Position::group(2)).unwrap();
		drop(track);
		let Poll::Ready(result) = run.poll(&mut writer, &kio::Waiter::noop()) else {
			panic!("run did not finish");
		};
		result.unwrap();
		assert_eq!(drops(&mut writer, &log, version).await, [(1, 1)], "{version:?}");
	}
}

/// A group the publisher cuts is dropped once, while the track is live, and the end
/// sweep does not name it again.
#[kio::test]
async fn a_cut_is_dropped_early_once() {
	let version = Version::Lite06;
	let mut track = track_producer("test");
	let subscriber = track.subscribe(None);
	let (mut run, mut writer, log) = lite_run(version, SinkSession::new(Log::default()), subscriber);
	write_group(&mut track, 0, 0);
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	assert!(run.answer.resolved().is_some());

	let group = track.create_empty(group::Info { start: 1 }).unwrap();
	group.handle().abort(Error::Stream(StreamError::App(1))).unwrap();
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	assert_eq!(drops(&mut writer, &log, version).await, [(1, 1)]);

	write_group(&mut track, 2, 2);
	track.finish_at(track::Position::group(3)).unwrap();
	drop(track);
	kio::wait(|waiter| run.poll(&mut writer, waiter)).await.unwrap();
	assert_eq!(drops(&mut writer, &log, version).await, [(1, 1)]);
}

/// A group stream the subscriber stopped is named in SUBSCRIBE_DROP: a stream stopped before
/// its header was read leaves the subscriber no other way to learn which group it carried.
#[kio::test]
async fn a_stopped_group_stream_is_dropped() {
	for version in [Version::Lite05, Version::Lite06, Version::Lite07] {
		let mut track = track_producer("test");
		let subscriber = track.subscribe(None);
		let evicted = version.encode_stream_code(&crate::StreamError::Evicted);
		let session = SinkSession::new(Log::default()).with_stopped_unis(evicted);
		let (mut run, mut writer, log) = lite_run(version, session, subscriber);
		write_group(&mut track, 0, 0);
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}

		kio::wait(|waiter| writer.poll_flush(waiter)).await.unwrap();
		let writes = log.writes.lock().unwrap().clone();
		let mut buf = writes.as_slice();
		let mut dropped = Vec::new();
		while !buf.is_empty() {
			let (msg, size) = lite::SubscribeResponse::decode_slice(buf, version).unwrap();
			buf = &buf[size..];
			if let lite::SubscribeResponse::Drop(drop) = msg {
				dropped.push((drop.groups.start, drop.groups.end));
			}
		}
		assert_eq!(dropped, [(0, 1)], "{version:?}");
	}
}

/// Lite-07 names a stopped group stream in SUBSCRIBE_DROP only when the stop evicted it
/// before the peer acknowledged its GROUP header: otherwise the subscriber read which group
/// the stream carried, and stopped it knowing, as a duplicate or wanting none of it.
#[kio::test]
async fn lite07_names_only_an_eviction_before_the_header_is_acknowledged() {
	let version = Version::Lite07;
	for (stop, acked, named) in [
		(crate::StreamError::Evicted, false, true),
		(crate::StreamError::Evicted, true, false),
		// What a subscriber stops a duplicate with.
		(crate::StreamError::from(&Error::Duplicate), false, false),
		(crate::StreamError::Cancel, false, false),
	] {
		let track = track_producer("test");
		let session = SinkSession::new(Log::default());
		let streams = session.log.clone();
		if !acked {
			streams.ack(0);
		}
		let (mut run, mut writer, log) = lite07_run(session, track.subscribe(None));
		let mut group = track.create_empty(group::Info { start: 0 }).unwrap();
		group
			.write_frame(Frame::new(Timestamp::from_millis(0).unwrap(), b"x".as_slice()))
			.unwrap();
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		assert_eq!(group_headers(&streams, version), [0], "the header went out");

		streams.stop_sends(version.encode_stream_code(&stop));
		// The next frame wakes the stream to the stop.
		group
			.write_frame(Frame::new(Timestamp::from_millis(1).unwrap(), b"y".as_slice()))
			.unwrap();
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		let dropped: &[(u64, u64)] = match named {
			true => &[(0, 0)],
			false => &[],
		};
		assert_eq!(
			drops(&mut writer, &log, version).await,
			dropped,
			"{stop:?} acked: {acked}"
		);
		assert_eq!(
			group_resets(&streams, version).len(),
			1,
			"{stop:?}: the stop is answered"
		);
	}
}

/// A lite-07 group stream that fails after its header, whatever this side gives it up for,
/// resets still delivering that header, which accounts for the group: no drop names it. One
/// that fails before the transport took the header resets plainly, and a drop names it, as
/// does one whose transport resets plainly, since its peer may discard the unread header.
#[kio::test]
async fn lite07_a_reset_after_the_header_delivers_it_and_names_nothing() {
	let version = Version::Lite07;
	for (written, plain) in [(true, false), (false, false), (true, true)] {
		let track = track_producer("test");
		// A stream whose writes park keeps its header buffered.
		let gate = kio::Producer::new(written);
		let session = SinkSession::gated_uni(gate.consume());
		let session = if plain { session.with_plain_reset() } else { session };
		let streams = session.log.clone();
		let (mut run, mut writer, log) = lite07_run(session, track.subscribe(None));
		let mut group = track.create_empty(group::Info { start: 0 }).unwrap();
		group
			.write_frame(Frame::new(Timestamp::from_millis(0).unwrap(), b"x".as_slice()))
			.unwrap();
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}

		group.handle().abort(Error::Stream(StreamError::Evicted)).unwrap();
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		match (written, plain) {
			(true, false) => {
				assert_eq!(group_resets(&streams, version), [(0, true, StreamError::Evicted)]);
				assert_eq!(drops(&mut writer, &log, version).await, []);
			}
			// A plain reset may lose the header the peer has not read, so a drop names it.
			(true, true) => {
				assert_eq!(group_resets(&streams, version), [(0, false, StreamError::Evicted)]);
				assert_eq!(drops(&mut writer, &log, version).await, [(0, 0)]);
			}
			(false, _) => {
				assert!(group_resets(&streams, version).is_empty(), "no header went out");
				assert_eq!(streams.resets(), [StreamError::Evicted.to_code()]);
				assert_eq!(drops(&mut writer, &log, version).await, [(0, 0)]);
			}
		}
	}
}

/// A wide upstream DROP is held and forwarded as a range, never one entry per key,
/// and a wider one later forwards only what is new.
#[kio::test]
async fn a_wide_drop_is_forwarded_as_a_range() {
	const WIDE: u64 = 1 << 40;
	let version = Version::Lite06;
	let mut track = track_producer("test");
	let subscriber = track.subscribe(None);
	let (mut run, mut writer, log) = lite_run(version, SinkSession::new(Log::default()), subscriber);
	write_group(&mut track, 0, 0);
	while run.answer.resolved().is_none() {
		assert!(run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready());
	}

	track.drop_groups(2..WIDE);
	assert!(run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready());
	assert_eq!(drops(&mut writer, &log, version).await, [(2, WIDE - 1)]);

	track.drop_groups(1..WIDE + 2);
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	assert_eq!(
		drops(&mut writer, &log, version).await,
		[(2, WIDE - 1), (1, 1), (WIDE, WIDE + 1)]
	);
}

/// A lite-05/06 subscription joined at a 100 ms budget over a long history of gaps, as a lite-06
/// track keyed by timestamp carries one per group: groups every 20 ms from 0 to 980, with the
/// keys between them dropped, served plain or through a relay's front.
struct GappedJoin {
	run: TrackRun,
	writer: Writer<crate::transport::boxed::SendStream, Version>,
	log: Log,
	/// Where delivery started.
	start: u64,
	/// How many drops the join named.
	named: usize,
	_track: (Option<track::Producer>, Option<track::Routed>),
}

impl GappedJoin {
	/// Join, checking it names only the gaps from the group below its start up, and that an
	/// update keeping its start names none of the rest: they lie past a group its budget
	/// skipped, which the subscriber is not owed.
	async fn new(version: Version, routed: bool) -> Self {
		Self::fed(version, routed, None).await
	}

	/// [`Self::new`], a relay's front reading a received copy whose own feed starts at `feed`
	/// when given, holding the history below it from an earlier feed.
	async fn fed(version: Version, routed: bool, feed: Option<u64>) -> Self {
		let mut plain = None;
		let mut front = None;
		let track = match routed {
			false => plain.insert(track_producer("test")),
			true => {
				&mut front
					.insert(track::Routed::new("test", crate::track::Info::timed()))
					.copy
			}
		};
		if feed.is_some() {
			track.received();
		}
		for key in (0..1000).step_by(20) {
			write_group(track, key, key);
			track.drop_groups(key + 1..key + 20);
		}
		if let Some(feed) = feed {
			track.start_resolved(feed).unwrap();
		}
		let subscription = track::Subscription::default().with_max(Duration::from_millis(100));
		let subscriber = match &front {
			None => plain.as_ref().unwrap().subscribe(subscription),
			Some(front) => front
				.logical
				.consume()
				.subscribe(subscription)
				.now_or_never()
				.expect("an accepted logical track answers at once")
				.unwrap(),
		};
		let (mut run, mut writer, log) = lite_run(version, SinkSession::new(Log::default()), subscriber);
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		let start = run.answer.resolved().expect("resolved");
		let joined = drops(&mut writer, &log, version).await;
		let below: Vec<_> = (joined.iter().copied()).filter(|(first, _)| *first < start).collect();
		assert_eq!(
			below,
			[(start - 19, start - 1)],
			"{version:?} routed {routed}: start {start}"
		);

		let mut this = Self {
			run,
			writer,
			log,
			start,
			named: joined.len(),
			_track: (plain, front),
		};
		this.update(None, 100);
		assert_eq!(
			this.drops().await,
			[],
			"{version:?} routed {routed}: an update keeping the start"
		);
		this
	}

	/// Restate the subscription from `start` within `max` milliseconds, then serve until idle,
	/// returning how many steps that took.
	fn update(&mut self, start: Option<u64>, max: u64) -> usize {
		self.update_to(start, None, max)
	}

	/// [`Self::update`], up to the last group `end` when given.
	fn update_to(&mut self, start: Option<u64>, end: Option<u64>, max: u64) -> usize {
		self.restate(start, end, max);
		let mut steps = 0;
		while self.run.poll_step(&mut self.writer, &kio::Waiter::noop()).is_ready() {
			steps += 1;
		}
		steps
	}

	/// Restate the subscription as [`Self::update_to`] does, without serving.
	fn restate(&mut self, start: Option<u64>, end: Option<u64>, max: u64) {
		self.run.replace(lite::SubscribeUpdate {
			wanted_group: None,
			order: crate::track::Order::Descending,
			priority: 1,
			max_delay: Some(Duration::from_millis(max)),
			ranges: vec![lite::Range::span(start, 0, end, None)],
		});
	}

	/// Every drop named since the join, as its first and last group.
	async fn drops(&mut self) -> Vec<(u64, u64)> {
		let version = self.run.ctx.version;
		drops(&mut self.writer, &self.log, version).await.split_off(self.named)
	}
}

/// A join over a long history of gaps names none of it past the group below its start. One
/// lowering its start asks for them, so they are named then, on a relay's front too, whose
/// copies reported them once already.
#[kio::test]
async fn a_join_names_no_gap_past_a_skipped_group() {
	for (version, routed) in [Version::Lite05, Version::Lite06]
		.into_iter()
		.flat_map(|v| [(v, false), (v, true)])
	{
		let mut join = GappedJoin::new(version, routed).await;
		let steps = join.update(Some(1), 100);
		let lowered = join.drops().await;
		// Each goes out in a step of its own, once the last one flushed.
		assert!(
			steps >= lowered.len(),
			"{version:?} routed {routed}: {steps} steps for {} drops",
			lowered.len()
		);
		for key in (0..join.start - 20).step_by(20) {
			assert!(
				lowered.contains(&(key + 1, key + 19)),
				"{version:?} routed {routed}: gap {key} after a lowered start"
			);
		}
	}
}

/// A drop learned after the start resolved, reaching up to it, is named as the join names
/// that run: the start's group has nothing before it there. One further below is not, nor a
/// stale one, which a wider budget may still serve.
#[kio::test]
async fn a_drop_reaching_the_start_after_it_resolved_is_named() {
	for stale in [false, true] {
		a_drop_reaching_the_start(stale).await;
	}
}

async fn a_drop_reaching_the_start(stale: bool) {
	let version = Version::Lite06;
	let mut track = track_producer("test");
	for key in (0..1000).step_by(20) {
		write_group(&mut track, key, key);
		if key != 860 && key != 820 {
			track.drop_groups(key + 1..key + 20);
		}
	}
	let subscriber = track.subscribe(track::Subscription::default().with_max(Duration::from_millis(100)));
	let (mut run, mut writer, log) = lite_run(version, SinkSession::new(Log::default()), subscriber);
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	assert_eq!(run.answer.resolved(), Some(880));
	// Restated with no start, as a player asks.
	run.replace(lite::SubscribeUpdate {
		wanted_group: None,
		order: crate::track::Order::Descending,
		priority: 1,
		max_delay: Some(Duration::from_millis(100)),
		ranges: vec![lite::Range::span(None, 0, None, None)],
	});
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	let named = drops(&mut writer, &log, version).await.len();
	track.drop_groups(821..840);
	match stale {
		true => {
			track.give_up(861..880, Hole::stale(Duration::from_millis(100)));
		}
		false => track.drop_groups(861..880),
	}
	track.drop_groups(1001..1020);
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	let late = drops(&mut writer, &log, version).await.split_off(named);
	let expected: &[(u64, u64)] = match stale {
		true => &[(1001, 1019)],
		false => &[(861, 879), (1001, 1019)],
	};
	assert_eq!(late, expected, "stale {stale}");
}

/// A start lowered by an update that also ends the subscription owes only the drops up to
/// that end, not every one held below where delivery started.
#[kio::test]
async fn a_lowered_start_names_only_the_drops_within_its_end() {
	for (version, routed) in [Version::Lite05, Version::Lite06]
		.into_iter()
		.flat_map(|v| [(v, false), (v, true)])
	{
		let mut join = GappedJoin::new(version, routed).await;
		join.update_to(Some(1), Some(100), 100);
		let lowered = join.drops().await;
		assert!(
			lowered.iter().all(|(first, _)| *first <= 100),
			"{version:?} routed {routed}: {lowered:?}"
		);
		assert!(lowered.contains(&(21, 39)), "{version:?} routed {routed}: {lowered:?}");
	}
}

/// A group a wider budget re-offers lowers the start, owing the gaps above it. An update ending
/// the subscription at that group cuts them out, and one restoring the end owes them again,
/// though it moves no start: what is owed follows the ranges, as nothing stores it.
#[kio::test]
async fn a_restored_end_owes_what_a_narrower_one_cut_out() {
	let mut join = GappedJoin::new(Version::Lite06, false).await;
	let start = join.start;
	join.restate(None, None, 200);
	while join.run.owed().is_empty() {
		assert!(
			join.run.poll_step(&mut join.writer, &kio::Waiter::noop()).is_ready(),
			"a re-offered group"
		);
	}
	let served = join.run.owed().start;
	assert_eq!(join.run.owed(), served..start);
	join.restate(None, Some(served), 200);
	assert_eq!(join.run.owed(), served..served + 1);
	join.restate(None, None, 200);
	assert_eq!(join.run.owed(), served..start);
}

/// Random updates lowering, raising, narrowing, and restoring a lite-06 subscription's start, end,
/// and budget, served a random number of steps between them, name exactly what a brute-force
/// model owes: every drop goes out within the ranges asked for when it does and names no cached
/// group, which a wider budget may still serve, and once served, every key the ranges ask for
/// between where delivery starts and where it first started is told.
#[kio::test]
async fn what_a_lowered_start_owes_matches_a_model() {
	use rand::{RngExt, SeedableRng};
	// Within the ranges asked for, over gaps alone. A group served before they moved off it goes
	// out as a drop once its stream is cut, which is no verdict on history.
	let within = |low: u64, high: u64, start: Option<u64>, end: Option<u64>| {
		(low == high && low.is_multiple_of(20))
			|| (start.unwrap_or(0) <= low
				&& end.is_none_or(|end| high <= end)
				&& !(low..=high).any(|key| key.is_multiple_of(20)))
	};
	for routed in [false, true] {
		let mut rng = rand::rngs::StdRng::seed_from_u64(0x6f776564);
		for round in 0..40 {
			let mut join = GappedJoin::new(Version::Lite06, routed).await;
			let first = join.start;
			let mut seen = join.drops().await.len();
			let (mut start, mut end): (Option<u64>, Option<u64>) = (None, None);
			let mut max = 100;
			let mut trace = Vec::new();
			for _ in 0..8 {
				let floor = start.unwrap_or(0);
				match rng.random_range(0..5) {
					0 => start = Some(rng.random_range(0..floor.max(1))),
					1 => start = Some(rng.random_range(floor..first)),
					2 => end = Some(rng.random_range(start.unwrap_or(0)..first)),
					3 => end = None,
					_ => max = [50, 100, 200, 400][rng.random_range(0..4)],
				}
				if end.is_some_and(|end| end < start.unwrap_or(0)) {
					end = start;
				}
				trace.push((start, end, max));
				join.restate(start, end, max);
				let steps = rng.random_range(0..40);
				for _ in 0..steps {
					// Each step its own poll, as the session's would be.
					kio::clock::sim::yield_now().await;
					let ready = join.run.poll_step(&mut join.writer, &kio::Waiter::noop()).is_ready();
					let named = join.drops().await;
					for &(low, high) in &named[seen..] {
						assert!(
							within(low, high, start, end),
							"routed {routed} round {round}: ({low}, {high}) outside {trace:?}"
						);
					}
					seen = named.len();
					if !ready {
						break;
					}
				}
			}
			while join.run.poll_step(&mut join.writer, &kio::Waiter::noop()).is_ready() {
				kio::clock::sim::yield_now().await;
			}
			let named = join.drops().await;
			for &(low, high) in &named[seen..] {
				assert!(
					within(low, high, start, end),
					"routed {routed} round {round}: ({low}, {high}) outside {trace:?}"
				);
			}
			let from = join.run.answer.resolved().expect("started");
			let owed = from.max(start.unwrap_or(0))..first.min(end.map_or(u64::MAX, |end| end + 1));
			let record = join.run.track.record();
			for key in owed.filter(|key| key % 20 != 0) {
				assert!(
					record.told(key),
					"routed {routed} round {round}: key {key} untold after {trace:?}"
				);
			}
		}
	}
}

/// A stale verdict a relay's copy received below where delivery starts, which settles the
/// reader, is named once a group a wider budget re-offers lowers the start past it: the
/// reader's scan takes it in again, as nothing else would while the track stays live.
#[kio::test]
async fn a_lowered_start_names_a_stale_verdict_it_passes() {
	let mut join = GappedJoin::fed(Version::Lite06, false, Some(0)).await;
	let start = join.start;
	let key = start - 70;
	let track = join._track.0.as_mut().expect("a plain track");
	track.give_up(key..key + 1, Hole::stale(Duration::from_millis(200)));
	join.update(None, 100);
	assert_eq!(join.drops().await, [], "withheld below where delivery starts");
	join.update(None, 200);
	let widened = join.drops().await;
	assert!(widened.contains(&(key, key)), "start {start}: {widened:?}");
}

/// A start lowered by an update that also raises the end judges the drops it owes within the
/// new end: a stale verdict judged within the old one no longer settles the reader, so it
/// stays untold rather than settling a key the new end leaves fetchable.
#[kio::test]
async fn a_lowered_start_judges_its_drops_within_the_raised_end() {
	let mut join = GappedJoin::fed(Version::Lite06, false, Some(0)).await;
	let start = join.start;
	let (old, new) = (start + 40, start + 80);
	join.update_to(None, Some(old), 100);
	assert_eq!(join.drops().await, [], "an update capping the subscription");
	let key = start - 70;
	let track = join._track.0.as_mut().expect("a plain track");
	track.give_up(
		key..key + 1,
		Hole::stale(Duration::from_millis(200)).capped(Some(old + 1)),
	);
	join.update_to(Some(1), Some(new), 100);
	let lowered = join.drops().await;
	assert!(lowered.contains(&(21, 39)), "start {start}: {lowered:?}");
	assert!(!lowered.contains(&(key, key)), "start {start}: {lowered:?}");
}

/// A wider budget places its join on the groups a copy holds, judged against the reader's
/// cap rather than the newest group, and nowhere of its own on a copy whose upstream says
/// how far back it reaches: the groups owed there may not have arrived yet.
#[test]
fn a_fresh_start_judges_within_the_cap_and_defers_to_an_answering_upstream() {
	let mut track = track_producer("test");
	for key in (0..1000).step_by(20) {
		write_group(&mut track, key, key);
	}
	let reader = track.subscribe(track::Subscription::default());
	let budget = Duration::from_millis(200);
	assert_eq!(reader.fresh_start(0, budget, None), 780);
	assert_eq!(reader.fresh_start(0, budget, Some(500)), 280);
	track.await_edge();
	assert_eq!(reader.fresh_start(0, budget, None), 0);
}

/// A wider budget serves the cached groups it newly covers below the start, names the gaps
/// between them, and of the history below them only the drop reaching up to the lowest: the
/// stale groups past it a still wider budget may serve, and naming each gap past them would cost
/// a drop per gap and group, as a lite-06 track keyed by timestamp holds thousands a minute. On
/// lite-05 the start pins the floor, so it serves none. A start lowered after that names every
/// gap left untold.
#[kio::test]
async fn a_widened_budget_names_the_history_once() {
	for (version, routed) in [Version::Lite05, Version::Lite06]
		.into_iter()
		.flat_map(|v| [(v, false), (v, true)])
	{
		let mut join = GappedJoin::new(version, routed).await;
		let start = join.start;
		let steps = join.update(None, 200);
		let mut widened = join.drops().await;
		widened.sort();
		let covered: Vec<_> = match version.resolves_start() {
			true => (start - 120..start - 20)
				.step_by(20)
				.map(|key| (key + 1, key + 19))
				.collect(),
			false => Vec::new(),
		};
		assert_eq!(widened, covered, "{version:?} routed {routed}: a widened budget");
		// Each group re-offered costs its serve and the gap below it, never a step per run of
		// the history.
		assert!(
			steps <= 3 * covered.len() + 2,
			"{version:?} routed {routed}: {steps} steps to widen"
		);

		join.update(Some(1), 200);
		let lowered = join.drops().await;
		for key in (0..start - 20).step_by(20) {
			assert!(
				(lowered.iter()).any(|(first, last)| *first <= key + 1 && key + 19 <= *last),
				"{version:?} routed {routed}: gap {key} after a lowered start"
			);
		}
	}
}

/// A relay's copy whose own feed starts above history it holds from an earlier feed vouches
/// for none of that history, so a wider budget names none of it: the scan holds it below where
/// delivery starts.
#[kio::test]
async fn a_widened_budget_names_no_history_below_a_copys_feed() {
	let mut join = GappedJoin::fed(Version::Lite06, true, Some(500)).await;
	let start = join.start;
	join.update(None, 200);
	let mut widened = join.drops().await;
	widened.sort();
	let covered: Vec<_> = (start - 120..start - 20)
		.step_by(20)
		.map(|key| (key + 1, key + 19))
		.collect();
	assert_eq!(widened, covered);
}

/// After a route switch, a relay's new copy whose upstream started its feed below where delivery
/// starts, and has yet to deliver the groups between, names none of them stale on a wider
/// budget: upstream may still deliver them.
#[kio::test]
async fn a_widened_budget_names_no_history_a_new_route_still_owes() {
	let mut join = GappedJoin::new(Version::Lite06, true).await;
	let start = join.start;
	let feed = start - 100;
	let mut copy = track_producer("test");
	copy.received();
	copy.start_resolved(feed).unwrap();
	write_group(&mut copy, start + 100, start + 100);
	join._track.1.as_ref().expect("a front").switch(&copy);
	join.update(None, 200);
	let widened = join.drops().await;
	assert!(
		widened.iter().all(|&(first, last)| last < feed || first >= start),
		"feed {feed}, start {start}: {widened:?}"
	);
}

/// Two budget changes read before any of the history the first named goes out are judged as
/// the last: the groups the wider one serves are not named stale by the narrower one first.
#[kio::test]
async fn back_to_back_widenings_name_the_history_of_the_last() {
	let mut join = GappedJoin::new(Version::Lite06, false).await;
	let start = join.start;
	join.restate(None, None, 150);
	join.update(None, 200);
	let mut widened = join.drops().await;
	widened.sort();
	let covered: Vec<_> = (start - 120..start - 20)
		.step_by(20)
		.map(|key| (key + 1, key + 19))
		.collect();
	assert_eq!(widened, covered);
}

/// A narrower budget names none of the cached history below the start, so a wider one after it
/// still serves every group it re-offers there, and a wider one still the groups below those:
/// only drops and skips are final, never a group a budget left stale.
#[kio::test]
async fn a_narrowed_budget_leaves_the_history_a_later_widening_serves() {
	for routed in [false, true] {
		let mut join = GappedJoin::new(Version::Lite06, routed).await;
		let start = join.start;
		join.update(None, 50);
		assert_eq!(join.drops().await, [], "routed {routed}: a narrowed budget");
		let mut named = 0;
		for (max, placed) in [(200, start - 100), (400, start - 300)] {
			join.update(None, max);
			let drops = join.drops().await;
			let widened = &drops[named..];
			named = drops.len();
			assert_eq!(
				join.run.answer.resolved(),
				Some(placed),
				"routed {routed}: delivery starts at the lowest group {max} ms re-offers"
			);
			for key in (placed..start).step_by(20) {
				assert!(
					join.run.track.record().told(key),
					"routed {routed}: {max} ms, group {key}"
				);
				assert!(
					widened.iter().all(|&(first, last)| key < first || key > last),
					"routed {routed}: {max} ms dropped group {key}: {widened:?}"
				);
			}
			assert!(
				widened.contains(&(placed - 19, placed - 1)),
				"routed {routed}: {max} ms names the drop below the lowest group: {widened:?}"
			);
		}
	}
}

/// History a widening named is withdrawable until it goes out, so a fold under cache debt
/// leaves it. A second widening read before it drains takes it back, judging it afresh, and a
/// start lowered later still owes it, rather than finding it settled though no drop went out.
#[kio::test]
async fn a_double_widening_under_cache_debt_leaves_the_queued_history_owed() {
	let pool = crate::cache::Pool::unbounded();
	let info = Arc::new(crate::broadcast::Info {
		pool: pool.clone(),
		..Default::default()
	});
	let mut track = track::Producer::new(info, "test", track::Info::timed());
	// Two old groups below the live ones, each with the keys up to the next dropped: the history
	// a widening names then reaches down to the oldest, so a fold could raise the floor over it.
	for (key, next) in [(0, 700), (700, 880)] {
		write_group(&mut track, key, key);
		track.drop_groups(key + 1..next);
	}
	for key in (880..1000).step_by(20) {
		write_group(&mut track, key, key);
		track.drop_groups(key + 1..key + 20);
	}
	let subscription = track::Subscription::default().with_max(Duration::from_millis(100));
	let subscriber = track.subscribe(subscription);
	let (mut run, mut writer, log) = lite_run(Version::Lite06, SinkSession::new(Log::default()), subscriber);
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	assert_eq!(run.answer.resolved(), Some(880));
	let joined = drops(&mut writer, &log, Version::Lite06).await.len();
	let update = |run: &mut TrackRun, start: Option<u64>, max: u64| {
		run.replace(lite::SubscribeUpdate {
			wanted_group: None,
			order: crate::track::Order::Descending,
			priority: 1,
			max_delay: Some(Duration::from_millis(max)),
			ranges: vec![lite::Range::span(start, 0, None, None)],
		})
	};
	// 200 ms re-offers the group at 700 and queues the drop below it; 250 ms leaves 0 stale.
	update(&mut run, None, 200);
	assert!(run.track.record().told(650), "queued");
	// The pool runs short before it drains, so the next update's settle folds what is final.
	pool.resize(1);
	run.track.owe(u64::MAX);
	update(&mut run, None, 250);
	assert!(!run.track.record().folded(650), "folded while queued");
	pool.resize(None);
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	// The pressure shed the old groups and their drops; the drops arrive again, as a relay's
	// upstream sends them once a lowered start asks.
	track.drop_groups(1..700);
	update(&mut run, Some(1), 250);
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	let named = drops(&mut writer, &log, Version::Lite06).await.split_off(joined);
	assert_eq!(
		named
			.iter()
			.filter(|&&(first, last)| first <= 650 && 650 <= last)
			.count(),
		1,
		"{named:?}"
	);
}

/// History a widening named that has yet to go out is judged again by an update keeping the
/// budget: one starting above it or ending below it names none of it outside the request.
#[kio::test]
async fn an_update_keeping_the_budget_judges_queued_history_again() {
	for routed in [false, true] {
		for (first, last) in [(None, Some(60)), (Some(60), None)] {
			let mut join = GappedJoin::new(Version::Lite06, routed).await;
			let start = join.start;
			let (first, last) = (first.map(|back| start - back), last.map(|back| start - back));
			join.restate(None, None, 200);
			join.update_to(first, last, 200);
			let named = join.drops().await;
			assert!(
				named
					.iter()
					.all(|&(low, high)| first.is_none_or(|first| low >= first) && last.is_none_or(|last| high <= last)),
				"routed {routed}, {first:?}..={last:?}: {named:?}"
			);
		}
	}
}

/// A budget changed while the start waits on the source places delivery afresh, so the scan
/// judges the history again once the start resolves: it names only the gaps from where delivery
/// starts, as a join under that budget would, not a drop per gap and group below.
#[kio::test]
async fn a_budget_changed_before_the_start_names_no_history() {
	for version in [Version::Lite05, Version::Lite06] {
		let mut track = track_producer("test");
		track.request_start(Some(0)).unwrap();
		for key in (0..1000).step_by(20) {
			write_group(&mut track, key, key);
			track.drop_groups(key + 1..key + 20);
		}
		let subscriber = track.subscribe(track::Subscription::default().with_max(Duration::from_millis(100)));
		let (mut run, mut writer, log) = lite_run(version, SinkSession::new(Log::default()), subscriber);
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		assert_eq!(
			run.answer.resolved(),
			None,
			"{version:?}: the start waits on the source"
		);
		run.replace(lite::SubscribeUpdate {
			wanted_group: None,
			order: crate::track::Order::Descending,
			priority: 1,
			max_delay: Some(Duration::from_millis(200)),
			ranges: vec![lite::Range::span(None, 0, None, None)],
		});
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		track.start_at(0).unwrap();
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		// Lite-06 serves the groups the wider budget re-offers below the start, which starts
		// delivery at the lowest and owes the gaps above it; lite-05's start pins the floor.
		let start = run.answer.resolved().expect("resolved");
		let mut named = drops(&mut writer, &log, version).await;
		named.sort();
		let below = (!version.resolves_start()).then_some((start - 19, start - 1));
		let owed: Vec<_> = (below.into_iter())
			.chain((start..1000).step_by(20).map(|key| (key + 1, key + 19)))
			.collect();
		assert_eq!(named, owed, "{version:?}: start {start}");
	}
}

/// A lite-06 live join on a relay's copy fed by a lite-07 publisher, whose feed started long
/// before and whose timestamp keys leave a gap after every group, starts where its budget
/// reads and names only the gaps from there: not at the feed's start, owing every gap in the
/// history as a drop of its own, nor behind one step per run of it, holding the first group
/// back while live groups arrive. Polled as a session's request does, up to 32 steps a wake.
#[kio::test]
#[expect(deprecated, reason = "Preserve the legacy cache duration ceiling until removal")]
async fn a_lite06_join_on_a_sparse_copy_starts_where_its_budget_reads() {
	const STEP: u64 = 20;
	// Some copies learned the gaps only for their recent history, as one fed since before
	// its upstream named every start.
	let cases = [false, true]
		.into_iter()
		.flat_map(|routed| [(routed, None, 0), (routed, Some(5), 0), (routed, None, 800)]);
	for (routed, cached, named_from) in cases {
		let info = Arc::new(broadcast::Info {
			cache_duration: cached.map(Duration::from_secs),
			..Default::default()
		});
		let mut plain = None;
		let mut front = None;
		let track = match routed {
			false => plain.insert(track::Producer::new(info, "test", crate::track::Info::timed())),
			true => {
				&mut front
					.insert(track::Routed::new("test", crate::track::Info::timed()))
					.copy
			}
		};
		track.received();
		track.start_resolved(0).unwrap();
		let write = |track: &mut track::Producer, group: u64| {
			write_group(track, group * STEP, group * 20);
			if group >= named_from {
				track.skip_groups(group * STEP + 1..(group + 1) * STEP);
			}
		};
		// 18 s of 20 ms groups.
		for group in 0..900 {
			write(&mut *track, group);
			kio::clock::sleep(Duration::from_millis(20)).await;
		}
		let budget = Duration::from_millis(400);
		// As a lite-06 SUBSCRIBE naming no start asks.
		let legacy = Bounds::legacy(Version::Lite06, Some(Duration::from_millis(300)));
		let subscription = Bounds::new(&[lite::Range::span(None, 0, None, None)], legacy).groups();
		let subscriber = match &front {
			None => plain.as_ref().unwrap().subscribe(subscription),
			Some(front) => front
				.logical
				.consume()
				.subscribe(subscription)
				.now_or_never()
				.unwrap()
				.unwrap(),
		};
		let (mut run, mut writer, log) = lite_run(Version::Lite06, SinkSession::new(Log::default()), subscriber);
		// The player widens its budget before the start resolves.
		run.replace(lite::SubscribeUpdate {
			wanted_group: None,
			order: crate::track::Order::Descending,
			priority: 1,
			max_delay: Some(budget),
			ranges: vec![lite::Range::span(None, 0, None, None)],
		});
		let mut started = None;
		for group in 900..1000 {
			for _ in 0..32 {
				if run.poll_step(&mut writer, &kio::Waiter::noop()).is_pending() {
					break;
				}
			}
			if started.is_none()
				&& let Some(start) = run.answer.resolved()
			{
				started = Some((group, start));
			}
			let track = match routed {
				false => plain.as_mut().unwrap(),
				true => &mut front.as_mut().unwrap().copy,
			};
			write(track, group);
			kio::clock::sleep(Duration::from_millis(20)).await;
		}
		let label = format!("routed {routed}, cached {cached:?}, gaps named from {named_from}");
		let (at, start) = started.unwrap_or_else(|| panic!("{label}: the start never resolved"));
		// The first group goes out within a budget of joining, at most a budget back.
		assert!(at < 900 + 20, "{label}: started only at group {at}");
		assert!(
			start + 2 * 20 * STEP >= 900 * STEP - 20 * STEP,
			"{label}: started at {start}"
		);
		// At most a group and its gap from the start up, and the gap reaching up to it, which
		// the join names: never the history's, about two runs per group below.
		let named = drops(&mut writer, &log, Version::Lite06).await;
		assert!(
			named.iter().all(|&(_, last)| last + 1 >= start),
			"{label}: start {start}, named {named:?}"
		);
		assert!(
			named.len() as u64 <= 2 * (1000 * STEP - start) / STEP + 1,
			"{label}: start {start}, {} named",
			named.len()
		);
	}
}

/// An upstream drop below the floor is forwarded once an update lowers the floor to it,
/// not only at the end.
#[kio::test]
async fn a_lowered_start_forwards_a_drop_held_below_it() {
	let version = Version::Lite06;
	let mut track = track_producer("test");
	let subscription = track::Subscription::default()
		.with_start(5)
		.with_max(Duration::from_secs(60));
	let subscriber = track.subscribe(subscription);
	let (mut run, mut writer, log) = lite_run(version, SinkSession::new(Log::default()), subscriber);
	write_group(&mut track, 5, 5);
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	assert_eq!(run.answer.resolved(), Some(5));

	track.drop_groups(2..3);
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	assert_eq!(drops(&mut writer, &log, version).await, []);

	run.replace(lite::SubscribeUpdate {
		wanted_group: None,
		order: crate::track::Order::Descending,
		priority: 0,
		max_delay: Some(Duration::from_secs(60)),
		ranges: vec![lite::Range::span(Some(0), 0, None, None)],
	});
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	assert_eq!(drops(&mut writer, &log, version).await, [(2, 2)]);
}

/// A group the publisher cuts and then re-creates is served, not dropped.
#[kio::test]
async fn a_recreated_cut_is_not_dropped() {
	let version = Version::Lite06;
	let mut track = track_producer("test");
	let subscriber = track.subscribe(None);
	let (mut run, mut writer, log) = lite_run(version, SinkSession::new(Log::default()), subscriber);
	write_group(&mut track, 0, 0);
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}

	// Recorded as a drop on the track, as a relay does for an upstream SUBSCRIBE_DROP,
	// before this run looks.
	track.drop_groups(1..2);
	write_group(&mut track, 1, 1);
	track.finish_at(track::Position::group(2)).unwrap();
	drop(track);
	kio::wait(|waiter| run.poll(&mut writer, waiter)).await.unwrap();
	assert_eq!(drops(&mut writer, &log, version).await, []);
}

/// A cut this run already dropped stays dropped: the subscriber accounted for it, so a
/// group the publisher re-creates under it afterwards is not served.
#[kio::test]
async fn a_cut_dropped_then_recreated_is_not_served() {
	let version = Version::Lite06;
	let mut track = track_producer("test");
	let subscriber = track.subscribe(track::Subscription::default().with_max(Duration::from_secs(60)));
	let (mut run, mut writer, log) = lite_run(version, SinkSession::new(Log::default()), subscriber);
	write_group(&mut track, 0, 0);
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	assert!(run.answer.resolved().is_some());

	let group = track.create_empty(group::Info { start: 1 }).unwrap();
	group.handle().abort(Error::Stream(StreamError::App(1))).unwrap();
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	assert_eq!(drops(&mut writer, &log, version).await, [(1, 1)]);

	write_group(&mut track, 1, 1);
	write_group(&mut track, 2, 2);
	track.finish_at(track::Position::group(3)).unwrap();
	drop(track);
	kio::wait(|waiter| run.poll(&mut writer, waiter)).await.unwrap();
	assert_eq!(drops(&mut writer, &log, version).await, [(1, 1)]);
	assert_eq!(
		run.ctx.outcomes.opened.load(Ordering::Relaxed),
		2,
		"groups 0 and 2 only"
	);
}

/// A late group the cursor skips as stale is dropped at once, even when it is the only
/// unread group and nothing else wakes the run.
#[kio::test]
async fn a_late_stale_group_is_dropped_early() {
	let version = Version::Lite06;
	let mut track = track_producer("test");
	// A received copy, whose groups may land out of order.
	track.received();
	let subscriber = track.subscribe(track::Subscription::default().with_max(Duration::from_secs(1)));
	let (mut run, mut writer, log) = lite_run(version, SinkSession::new(Log::default()), subscriber);
	write_group(&mut track, 0, 0);
	write_group(&mut track, 2, 2);
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	assert!(run.answer.resolved().is_some());
	assert_eq!(drops(&mut writer, &log, version).await, []);

	// Its successor arrived a full budget ago, so group 1 is stale on the wall clock.
	kio::clock::sim::advance(Duration::from_secs(2)).await;
	write_group(&mut track, 1, 1);
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	assert_eq!(
		run.ctx.outcomes.opened.load(Ordering::Relaxed),
		2,
		"group 1 is not served"
	);
	assert_eq!(drops(&mut writer, &log, version).await, [(1, 1)]);
}

/// A placed live join is served from where it was placed, not from where its lag would
/// place it, and its groups go stale under its max age as a live join's do: a late group
/// a history start would serve is dropped.
#[kio::test]
async fn lite07_a_joined_start_is_served_from_its_position_and_expires() {
	let version = Version::Lite07;
	let max = Some(Duration::from_secs(1));
	// Placed at group 1000; a join with no lag would start at the latest, 3000. A time start
	// there is history instead, whose groups never go stale.
	let joined = lite::Anchor::Joined {
		at: track::Position::group(1000),
		max,
	};
	for (start, served) in [
		(joined, vec![1000, 3000]),
		(lite::Anchor::Time(1000), vec![1000, 2000, 3000]),
	] {
		let mut track = track_producer("test");
		// A received copy, whose groups may land out of order.
		track.received();
		for key in [0, 1000, 3000] {
			write_group(&mut track, key, key);
		}
		let bounds = Bounds::new(
			&[lite::Range {
				start: Some(start),
				end: None,
				..lite::Range::OPEN
			}],
			None,
		);
		let subscriber = track.subscribe(bounds.groups());
		let session = Log::default();
		let (run, mut writer, log) = lite07_run(SinkSession::new(session.clone()), subscriber);
		let mut run = TrackRun::new(run.ctx, run.track, bounds, 0, (run.steer_tx, run.steerings));
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		assert_eq!(run.answer.resolved(), Some(1000), "{start:?}");
		assert_eq!(drops(&mut writer, &log, version).await, [], "{start:?}");

		// Group 2000's successor arrived a full max age ago, so it lands stale for a live join.
		kio::clock::sim::advance(Duration::from_secs(2)).await;
		write_group(&mut track, 2000, 2000);
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		assert_eq!(group_headers(&session, version), served, "{start:?}");
	}
}

/// A group skipped for a missing head after SUBSCRIBE_START is dropped at once, not
/// left for the end sweep.
#[kio::test]
async fn a_missing_head_is_dropped_early() {
	let version = Version::Lite06;
	let mut track = track_producer("test");
	let subscriber = track.subscribe(track::Subscription::default().with_max(Duration::from_secs(60)));
	let (mut run, mut writer, log) = lite_run(version, SinkSession::new(Log::default()), subscriber);
	write_group(&mut track, 0, 0);
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	assert!(run.answer.resolved().is_some());

	let mut headless = track.create_empty(group::Info { start: 1 }).unwrap();
	headless.start_at(1).unwrap();
	headless
		.write_frame(Frame::new(Timestamp::from_millis(1).unwrap(), b"x".as_slice()))
		.unwrap();
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	assert_eq!(drops(&mut writer, &log, version).await, [(1, 1)]);

	// Given up and re-created whole after its DROP, it stays dropped.
	headless.handle().abort(Error::Stream(StreamError::App(1))).unwrap();
	write_group(&mut track, 1, 1);
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	assert_eq!(
		run.ctx.outcomes.opened.load(Ordering::Relaxed),
		1,
		"only group 0 is served"
	);
	assert_eq!(drops(&mut writer, &log, version).await, [(1, 1)]);
}

/// A group missing its head on a track whose handler serves history is fetched from
/// that handler and served whole, as the source would: a cache only makes things
/// faster. Refused, its stream, already open, resets after its header, which names it.
#[kio::test]
async fn a_missing_head_is_fetched() {
	for refuse in [false, true] {
		let version = Version::Lite07;
		let mut track = track_producer("test");
		let dynamic = track.requests();
		let subscriber = track.subscribe(track::Subscription::default().with_max(Duration::from_secs(60)));
		let session = SinkSession::new(Log::default());
		let streams = session.log.clone();
		let (mut run, mut writer, log) = lite_run(version, session, subscriber);
		write_group(&mut track, 0, 0);
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}

		let mut headless = track.create_empty(group::Info { start: 1 }).unwrap();
		headless.start_at(1).unwrap();
		headless
			.write_frame(Frame::new(Timestamp::from_millis(1).unwrap(), b"tail".as_slice()))
			.unwrap();
		headless.finish().unwrap();
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}

		let fill = dynamic.requested_fill_group().now_or_never().expect("a fill").unwrap();
		assert_eq!((fill.key(), fill.frame_start()), (1, 0), "asks for the head");
		match refuse {
			false => {
				let mut whole = fill.accept(crate::track::Info::timed()).unwrap().unwrap();
				for payload in [b"head", b"tail"] {
					whole
						.write_frame(Frame::new(Timestamp::from_millis(1).unwrap(), payload.as_slice()))
						.unwrap();
				}
				whole.finish().unwrap();
			}
			true => drop(fill),
		}
		drop(dynamic);
		for _ in 0..8 {
			while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
			kio::clock::sim::advance(Duration::from_millis(1)).await;
		}

		let stream = group_stream(&streams, version, 1);
		match refuse {
			false => {
				let (frame_start, frames) = stream.expect("group 1 is served");
				assert_eq!(frame_start, 0, "served from its first frame");
				let head = frames.windows(4).position(|w| w == b"head").expect("the head");
				let tail = frames.windows(4).position(|w| w == b"tail").expect("the tail");
				assert!(head < tail);
				assert_eq!(drops(&mut writer, &log, version).await, []);
			}
			true => {
				assert_eq!(drops(&mut writer, &log, version).await, []);
				let resets = group_resets(&streams, version);
				assert_eq!(
					resets.iter().map(|(key, held, _)| (*key, *held)).collect::<Vec<_>>(),
					[(1, true)]
				);
			}
		}
	}
}

/// A relay whose route copy holds only the later frames of a group fetches the rest from
/// that route and serves the group whole, as the publisher would.
#[kio::test]
async fn a_relay_fetches_a_missing_head_from_its_route() {
	use crate::model::ProduceTest;
	let version = Version::Lite07;
	let relay = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
	let route = relay.forward("room", crate::origin::RouteInfo::new()).unwrap();
	let pending = relay.consume().request("room", None);
	let upstream = broadcast::Info::new().produce();
	let mut dynamic = upstream.requests();
	let request = loop {
		if let Poll::Ready(Some(request)) = route.poll_requested(&kio::Waiter::noop()) {
			break request;
		}
		kio::clock::sim::advance(Duration::from_millis(1)).await;
	};
	request.serve(&upstream);
	let resolved = pending.await.unwrap();

	let track = resolved.track("test").unwrap();
	let subscribing = kio::clock::sim::spawn(async move {
		track
			.subscribe(track::Subscription::default().with_max(Duration::from_secs(60)))
			.await
	});
	let copy = dynamic
		.requested_track()
		.await
		.unwrap()
		.accept(crate::track::Info::timed());
	let fetches = copy.requests();
	let mut headless = copy.create_empty(group::Info { start: 0 }).unwrap();
	headless.start_at(1).unwrap();
	headless
		.write_frame(Frame::new(Timestamp::from_millis(0).unwrap(), b"tail".as_slice()))
		.unwrap();
	headless.finish().unwrap();
	let subscriber = subscribing.await.unwrap().unwrap();

	let session = SinkSession::new(Log::default());
	let streams = session.log.clone();
	let (mut run, mut writer, log) = lite_run(version, session, subscriber);
	let serving = kio::clock::sim::spawn(async move {
		let fill = fetches.requested_fill_group().await.unwrap();
		assert_eq!((fill.key(), fill.frame_start()), (0, 0), "asks for the head");
		let mut whole = fill.accept(crate::track::Info::timed()).unwrap().unwrap();
		for payload in [b"head", b"tail"] {
			whole
				.write_frame(Frame::new(Timestamp::from_millis(0).unwrap(), payload.as_slice()))
				.unwrap();
		}
		whole.finish().unwrap();
		fetches
	});
	for _ in 0..16 {
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		kio::clock::sim::advance(Duration::from_millis(1)).await;
	}
	let _fetches = kio::clock::timeout(Duration::from_secs(1), serving)
		.await
		.expect("the relay asks its route for the head")
		.unwrap();
	for _ in 0..16 {
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		kio::clock::sim::advance(Duration::from_millis(1)).await;
	}

	let (frame_start, frames) = group_stream(&streams, version, 0).expect("group 0 is served");
	assert_eq!(frame_start, 0, "served from its first frame");
	let head = frames.windows(4).position(|w| w == b"head").expect("the head");
	let tail = frames.windows(4).position(|w| w == b"tail").expect("the tail");
	assert!(head < tail);
	assert_eq!(drops(&mut writer, &log, version).await, []);
}

/// A lite-07 range ending at a Position stops its group there with the stream left open: an
/// update moving the end sends the rest on the same stream, one moving it lower stops a
/// stream already past it, and a group finishing at or before the end ends as usual.
#[kio::test]
async fn lite07_a_position_end_parks_the_group_until_an_update_moves_it() {
	let at = |frame: Option<u64>| lite::Range {
		start: Some(lite::Anchor::Time(0)),
		end: frame.map(|frame| lite::Anchor::Absolute(track::Position::new(0, frame))),
		..lite::Range::OPEN
	};
	// The group stream's bytes, whether it FINed, and whether it was reset.
	let stream = |log: &Log| {
		let (mut bytes, mut fin, mut reset) = (Vec::new(), false, false);
		for (_, sent) in log.trail() {
			match sent {
				Sent::Write(write) => bytes.extend(write),
				Sent::Finish => fin = true,
				Sent::Reset(_) | Sent::ResetAt { .. } => reset = true,
			}
		}
		(bytes, fin, reset)
	};
	let sent = |bytes: &[u8], frame: &[u8]| bytes.windows(frame.len()).any(|w| w == frame);

	for initially in [Some(2), None] {
		let track = track_producer("test");
		let mut group = track.create_empty(group::Info { start: 0 }).unwrap();
		group
			.write_frame(Frame::new(Timestamp::from_millis(0).unwrap(), b"aaaa".as_slice()))
			.unwrap();
		let bounds = Bounds::new(&[at(initially)], None);
		let subscriber = track.subscribe(track::Subscription::default().with_ranges(bounds.ranges.iter().copied()));
		let streams = Log::default();
		let (run, mut writer, _log) = lite07_run(SinkSession::new(streams.clone()), subscriber);
		let mut run = TrackRun::new(run.ctx, run.track, bounds, 0, (run.steer_tx, run.steerings));
		let drive = |run: &mut TrackRun, writer: &mut Writer<_, _>| {
			while run.poll_step(writer, &kio::Waiter::noop()).is_ready() {}
		};
		drive(&mut run, &mut writer);
		if initially.is_none() {
			assert!(sent(&stream(&streams).0, b"aaaa"));
			// Stopped before frame 2 while the stream is already open.
			run.update(lite07_add(&run, &[], 1, &[at(Some(2))]));
		}
		group
			.write_frame(Frame::new(Timestamp::from_millis(1).unwrap(), b"bbbb".as_slice()))
			.unwrap();
		group
			.write_frame(Frame::new(Timestamp::from_millis(2).unwrap(), b"cccc".as_slice()))
			.unwrap();
		drive(&mut run, &mut writer);
		let (bytes, fin, reset) = stream(&streams);
		assert!(sent(&bytes, b"aaaa") && sent(&bytes, b"bbbb"), "{initially:?}");
		assert!(!sent(&bytes, b"cccc"), "{initially:?}: nothing past the end");
		assert!(
			fin && !reset,
			"{initially:?}: clean FIN at Position end without parking"
		);
		assert_eq!(group_headers(&streams, Version::Lite07), [0], "one stream");
	}

	// A group finishing at the end closes cleanly with GROUP_END as usual.
	let track = track_producer("test");
	let mut group = track.create_empty(group::Info { start: 0 }).unwrap();
	group
		.write_frame(Frame::new(Timestamp::from_millis(0).unwrap(), b"aaaa".as_slice()))
		.unwrap();
	group
		.write_frame(Frame::new(Timestamp::from_millis(1).unwrap(), b"bbbb".as_slice()))
		.unwrap();
	let bounds = Bounds::new(&[at(Some(2))], None);
	let subscriber = track.subscribe(track::Subscription::default().with_ranges(bounds.ranges.iter().copied()));
	let streams = Log::default();
	let (run, mut writer, _log) = lite07_run(SinkSession::new(streams.clone()), subscriber);
	let mut run = TrackRun::new(run.ctx, run.track, bounds, 0, (run.steer_tx, run.steerings));
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	assert!(stream(&streams).1, "clean FIN as soon as frame 2's boundary is reached");

	// A completed Position-end slice is already closed cleanly, so a later group never
	// expires it with OLD.
	let mut track = track::Producer::new(
		Arc::new(broadcast::Info::default()),
		"test",
		crate::track::Info::timed().with_max_age(Duration::ZERO),
	);
	let mut group = track.create_empty(group::Info { start: 0 }).unwrap();
	group
		.write_frame(Frame::new(Timestamp::from_millis(0).unwrap(), b"aaaa".as_slice()))
		.unwrap();
	group
		.write_frame(Frame::new(Timestamp::from_millis(1).unwrap(), b"bbbb".as_slice()))
		.unwrap();
	let mut ranges = vec![at(Some(1))];
	// Placed at group 1: a time start at 1 would land on group 0, whose span holds it, and want it whole.
	ranges.push(lite::Range {
		start: position(1, 0),
		end: None,
		..lite::Range::OPEN
	});
	let bounds = Bounds::new(&ranges, None);
	let subscriber = track.subscribe(bounds.groups());
	let streams = Log::default();
	let (run, mut writer, _log) = lite07_run(SinkSession::new(streams.clone()), subscriber);
	let mut run = TrackRun::new(run.ctx, run.track, bounds, 0, (run.steer_tx, run.steerings));
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	let (bytes, fin, reset) = stream(&streams);
	assert!(sent(&bytes, b"aaaa") && !sent(&bytes, b"bbbb") && fin && !reset);
	// Past group 0's last frame, where the next group may start.
	write_group(&mut track, 1, 2);
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	assert!(
		!streams
			.resets()
			.contains(&Version::Lite07.encode_stream_code(&StreamError::Old)),
		"closed slice must not expire as OLD"
	);
}

/// A lite-07 stream bounded by a Position end closes with clean FIN without promising or
/// emitting END_OF_GROUP (it delivers a slice, not the whole group).
#[kio::test]
async fn lite07_a_position_end_keeps_the_end_of_group_record() {
	let at = |frame: Option<u64>| lite::Range {
		start: Some(lite::Anchor::Time(0)),
		end: frame.map(|frame| lite::Anchor::Absolute(track::Position::new(0, frame))),
		..lite::Range::OPEN
	};
	let track = track_producer("test");
	let mut group = track.create_empty(group::Info { start: 0 }).unwrap();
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
	for (millis, payload) in [(0, b"aaaa"), (1, b"bbbb"), (2, b"cccc")] {
		group
			.write_frame(Frame::new(Timestamp::from_millis(millis).unwrap(), payload.as_slice()))
			.unwrap();
	}
	let bounds = Bounds::new(&[at(Some(2))], None);
	let subscriber = track.subscribe(track::Subscription::default().with_ranges(bounds.ranges.iter().copied()));
	let streams = Log::default();
	let (mut run, mut writer, _log) = lite07_run(SinkSession::new(streams.clone()), subscriber);
	run.ctx.object_records = true;
	let mut run = TrackRun::new(run.ctx, run.track, bounds, 0, (run.steer_tx, run.steerings));
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}

	let (_, bytes) = group_stream(&streams, Version::Lite07, 0).expect("group 0 is served");
	let state = bytes[0];
	assert_eq!(
		state & 0x8,
		0,
		"Position-bounded slice must not promise END_OF_GROUP: {bytes:?}"
	);
	assert!(bytes.windows(4).any(|w| w == b"aaaa"));
	assert!(bytes.windows(4).any(|w| w == b"bbbb"));
	assert!(!bytes.windows(4).any(|w| w == b"cccc"));
	assert!(streams.resets().is_empty());
}

/// A Position cap beyond the last frame permits GROUP_FIN, even if lifted while open.
#[kio::test]
async fn lite07_position_cap_keeps_group_fin() {
	for lift in [false, true] {
		let track = track_producer("test");
		let mut group = track.create_empty(group::Info { start: 0 }).unwrap();
		group
			.set_wire(group::Wire {
				sparse: false,
				first_object: true,
				first_id: 0,
				extensions: true,
				has_end: false,
				hole: None,
				last: None,
			})
			.unwrap();
		group
			.write_frame(Frame::new(Timestamp::from_millis(0).unwrap(), b"live".as_slice()))
			.unwrap();
		let range = lite::Range {
			start: Some(lite::Anchor::Time(0)),
			..lite::Range::OPEN
		};
		let bounds = Bounds::new(
			&[lite::Range {
				end: Some(lite::Anchor::Absolute(track::Position::new(0, 2))),
				..range
			}],
			None,
		);
		let subscriber = track.subscribe(track::Subscription::default().with_ranges(bounds.ranges.iter().copied()));
		let streams = Log::default();
		let (mut run, mut writer, _log) = lite07_run(SinkSession::new(streams.clone()), subscriber);
		run.ctx.object_records = true;
		let mut run = TrackRun::new(run.ctx, run.track, bounds, 0, (run.steer_tx, run.steerings));
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		assert!(group_stream(&streams, Version::Lite07, 0).unwrap().1.ends_with(b"live"));

		if lift {
			run.update(lite07_add(&run, &[], 1, &[range]));
		}
		let fin = crate::ietf::object::group_fin(0, Some(0), 10, crate::ietf::Version::Draft23, None).unwrap();
		let block = fin.properties.block.as_ref().unwrap().bytes.clone();
		group.handle().set_group_fin(10, fin).unwrap();
		group.finish_at(10).unwrap();
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		assert_eq!(group_headers(&streams, Version::Lite07), [0]);
		let (_, bytes) = group_stream(&streams, Version::Lite07, 0).unwrap();
		assert!(bytes.windows(block.len()).any(|part| part == block));
	}
}

/// The frame payloads of a lite-07 Group Stream served from frame 0, past its header, and its
/// GROUP_END's delta, if it carried one.
fn decode_records(mut buf: &[u8]) -> (Vec<Vec<u8>>, Option<u64>) {
	let mut frames = Vec::new();
	let mut group_end = None;
	while !buf.is_empty() {
		let size = crate::coding::decode_buf(&mut buf, Version::Lite07, |r, _| r.varint()).unwrap();
		if size == 0 {
			let delta = crate::coding::decode_buf(&mut buf, Version::Lite07, |r, _| r.varint()).unwrap();
			group_end = Some(delta);
		} else {
			// Every FRAME but frame 0, at the group's start, carries a delta.
			if !frames.is_empty() {
				let _ = crate::coding::decode_buf(&mut buf, Version::Lite07, |r, _| r.varint()).unwrap();
			}
			let size = size as usize - 1;
			frames.push(buf[..size].to_vec());
			buf = &buf[size..];
		}
	}
	(frames, group_end)
}

/// The Position at frame `frame` of group `group`, as an anchor.
fn position(group: u64, frame: u64) -> Option<lite::Anchor> {
	Some(lite::Anchor::Absolute(track::Position { group, frame }))
}

/// A lite-07 run serving `ranges` of `track`, placed as its SUBSCRIBE asked them, with the logs of
/// its group streams and its Subscribe Stream.
fn placed_run(
	track: &track::Producer,
	ranges: &[lite::Range],
) -> (TrackRun, Writer<crate::transport::boxed::SendStream, Version>, Log, Log) {
	let session = Log::default();
	let (run, writer, log) = lite07_policy_run(SinkSession::new(session.clone()), track, ranges);
	(run, writer, session, log)
}

/// A placed live join starts where it was placed, whatever delivery starts at, on the track's own
/// publisher, with a fill handler or not, and on a relay's copy: the groups from there its max
/// already expired are named in SUBSCRIBE_OLD, so no group in the range goes unnamed.
#[kio::test]
async fn lite07_a_joined_start_names_the_groups_its_max_expired() {
	for (fills, received) in [(false, false), (true, false), (false, true)] {
		let case = format!("fills={fills} received={received}");
		let mut track = track_producer("test");
		if received {
			track.received();
		}
		let requests = fills.then(|| track.requests());
		// Groups 1..4 are 5 s behind the last two; group 4 may still reach up to them.
		for key in [1, 2, 3, 4, 5004, 5005] {
			write_group(&mut track, key, key);
		}
		let range = lite::Range {
			start: Some(lite::Anchor::Joined {
				at: track::Position::group(1),
				max: Some(Duration::from_secs(1)),
			}),
			end: None,
			..lite::Range::OPEN
		};
		let (mut run, mut writer, session, log) = placed_run(&track, &[range]);
		let waiter = kio::Waiter::noop();
		loop {
			while run.poll_step(&mut writer, &waiter).is_ready() {}
			// The store lacks whatever the cache does.
			let Some(Poll::Ready(Ok(Some(fill)))) =
				requests.as_ref().map(|requests| requests.poll_requested_fill(&waiter))
			else {
				break;
			};
			fill.drop_groups(fill.start().group..fill.end());
		}
		let answered = responses(&mut writer, &log).await;
		assert_eq!(starts(&answered), [(0, Some(1))], "{case}");
		let old: Vec<_> = (answered.iter())
			.filter_map(|msg| match msg {
				lite::SubscribeResponse::Old(old) => Some(old.groups.clone()),
				_ => None,
			})
			.collect();
		for key in 1..4 {
			assert!(
				old.iter().any(|groups| groups.contains(&key)),
				"{case}: group {key} is not named old: {answered:?}"
			);
		}
		assert_eq!(group_headers(&session, Version::Lite07), [4, 5004, 5005], "{case}");
	}
}

/// A relay's copy of a track with `max_age`, holding group 4000 alone: a live reader asking
/// `judged` had the upstream give up groups 0 and 2000 in SUBSCRIBE_OLD.
fn given_up_for_another(max_age: Duration, judged: Duration) -> track::Producer {
	let info = crate::track::Info::default()
		.with_timescale(crate::Timescale::MILLI)
		.with_max_age(max_age);
	let mut track = track::Producer::new(Arc::new(broadcast::Info::default()), "test", info);
	track.received();
	for key in [0, 2000] {
		track.give_up(key..key + 1, Hole::stale(judged));
		track.skip_groups(key + 1..key + 2000);
	}
	write_group(&mut track, 4000, 4000);
	track
}

/// A live join placed at group 0 whose groups go stale `max` behind the edge.
fn joined_at_zero(max: Option<Duration>) -> lite::Range {
	lite::Range {
		start: Some(lite::Anchor::Joined {
			at: track::Position::group(0),
			max,
		}),
		end: None,
		..lite::Range::OPEN
	}
}

/// What `track` tells a reader of `ranges` it gave up: each key with the max age SUBSCRIBE_OLD
/// names, or `None` for a SUBSCRIBE_DROP.
async fn told(track: &track::Producer, ranges: &[lite::Range]) -> Vec<(Range<u64>, Option<Duration>)> {
	let (mut run, mut writer, _, log) = placed_run(track, ranges);
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	(responses(&mut writer, &log).await.into_iter())
		.filter_map(|msg| match msg {
			lite::SubscribeResponse::Old(old) => Some((old.groups, Some(old.max_age))),
			lite::SubscribeResponse::Drop(drop) => Some((drop.groups, None)),
			_ => None,
		})
		.collect()
}

/// A verdict past the publisher's max age settles every reader, so one a narrower reader left
/// cached is named by the max age this reader asked. No max age outlasts the history range, nor a
/// join without one, so theirs is a drop.
#[kio::test]
async fn lite07_a_cached_verdict_names_the_max_age_each_reader_asked() {
	let secs = Duration::from_secs;
	let history = from_group(0, 0, Order::Descending);
	let live = live_at(secs(3), 0, Order::Descending);
	for (max_age, judged, ranges, named) in [
		(0, 1, vec![live, history], None),
		(0, 1, vec![joined_at_zero(Some(secs(3))), history], None),
		(0, 1, vec![joined_at_zero(Some(secs(3)))], Some(secs(3))),
		(1, 2, vec![joined_at_zero(Some(secs(5)))], Some(secs(5))),
		(0, 1, vec![joined_at_zero(None)], None),
		(0, 1, vec![history], None),
		// No wider than the reader it was judged for: as the upstream named it.
		(0, 2, vec![joined_at_zero(Some(secs(1)))], Some(secs(2))),
	] {
		let track = given_up_for_another(secs(max_age), secs(judged));
		assert_eq!(
			told(&track, &ranges).await,
			[(0..1, named), (2000..2001, named)],
			"max age {max_age}s, judged {judged}s, {ranges:?}"
		);
	}
}

/// One run is named piece by piece where what the reader asked changes: history up to group 1000
/// has no max age, and the live join above it does.
#[kio::test]
async fn lite07_a_cached_verdict_is_cut_where_the_max_age_asked_changes() {
	let secs = Duration::from_secs;
	let mut track = track::Producer::new(
		Arc::new(broadcast::Info::default()),
		"test",
		crate::track::Info::default()
			.with_timescale(crate::Timescale::MILLI)
			.with_max_age(Duration::ZERO),
	);
	track.received();
	track.give_up(0..4000, Hole::stale(secs(1)));
	write_group(&mut track, 4000, 4000);
	let history = lite::Range {
		end: Some(lite::Anchor::Absolute(track::Position::group(1000))),
		..from_group(0, 0, Order::Descending)
	};
	assert_eq!(
		told(&track, &[joined_at_zero(Some(secs(3))), history]).await,
		[(0..1000, None), (1000..4000, Some(secs(3)))]
	);
}

/// A cached verdict below the publisher's max age proves nothing to a wider reader, who is told
/// nothing and asks upstream.
#[kio::test]
async fn lite07_a_cached_verdict_within_the_max_age_leaves_a_wider_reader_asking() {
	let secs = Duration::from_secs;
	let track = given_up_for_another(secs(5), secs(1));
	let requests = track.requests();
	let (mut run, mut writer, _, log) = placed_run(&track, &[joined_at_zero(Some(secs(3)))]);
	let waiter = kio::Waiter::noop();
	while run.poll_step(&mut writer, &waiter).is_ready() {}
	assert_eq!(
		holes(&mut writer, &log)
			.await
			.iter()
			.filter(|(kind, _)| *kind != "skip")
			.count(),
		0
	);
	let mut asked = Vec::new();
	while let Poll::Ready(Ok(Some(fill))) = requests.poll_requested_fill(&waiter) {
		asked.push(fill.start().group..fill.end());
	}
	for key in [0, 2000] {
		assert!(asked.iter().any(|run| run.contains(&key)), "group {key}: {asked:?}");
	}
}

/// A front names a verdict it queued before its reader widened by what the reader asks now.
#[kio::test]
async fn a_front_names_a_queued_verdict_by_the_widened_max_age() {
	let secs = Duration::from_secs;
	let info = crate::track::Info::timed().with_max_age(Duration::ZERO);
	let mut routed = track::Routed::new("test", info);
	routed.copy.received();
	let join = |max| {
		track::Subscription::default().with_ranges([track::Range {
			start: track::Start::live(Some(max)),
			..track::Range::ALL
		}])
	};
	let mut reader = (routed.logical.consume().subscribe(join(secs(1))).now_or_never())
		.expect("an accepted logical track answers at once")
		.unwrap();
	for key in [0, 2000] {
		routed.copy.give_up(key..key + 1, Hole::stale(secs(1)));
	}
	write_group(&mut routed.copy, 4000, 4000);
	let waiter = kio::Waiter::noop();
	assert_eq!(reader.poll_drop(&waiter), Poll::Ready((0..1, Hole::stale(secs(1)))));
	reader.update(join(secs(3))).unwrap();
	assert_eq!(
		reader.poll_drop(&waiter),
		Poll::Ready((2000..2001, Hole::stale(secs(3))))
	);
}

/// A bounded placed join over history the publisher skipped starts where it was placed, though
/// delivery starts past its end at another range, so the skip is named and the one-shot
/// SUBSCRIBE closes at once rather than wait for the track to end.
#[kio::test]
async fn lite07_a_joined_range_below_delivery_names_its_skips() {
	for received in [false, true] {
		let mut track = track_producer("test");
		if received {
			track.received();
		}
		track.skip_groups(0..5);
		for key in [5, 6] {
			write_group(&mut track, key, key);
		}
		let ranges = [
			lite::Range {
				start: Some(lite::Anchor::Joined {
					at: track::Position::group(0),
					max: None,
				}),
				end: position(5, 0),
				..lite::Range::OPEN
			},
			lite::Range {
				start: position(6, 0),
				end: position(7, 0),
				..lite::Range::OPEN
			},
		];
		let (mut run, mut writer, session, log) = placed_run(&track, &ranges);
		run.set_peer_fin();
		let closed = loop {
			match run.poll_step(&mut writer, &kio::Waiter::noop()) {
				Poll::Ready(res) => {
					if res.unwrap().is_break() {
						break true;
					}
				}
				Poll::Pending => break false,
			}
		};
		let answered = responses(&mut writer, &log).await;
		assert_eq!(
			starts(&answered),
			[(0, Some(0)), (1, Some(6))],
			"{received}: {answered:?}"
		);
		assert_eq!(holes(&mut writer, &log).await, [("skip", 0..5)], "received={received}");
		assert_eq!(group_headers(&session, Version::Lite07), [6], "received={received}");
		assert!(closed, "received={received}: closes while the track is live");
	}
}

/// Write a frame to open group `key` of a millisecond track.
fn write_frame(group: &mut group::Producer, millis: u64, payload: &'static [u8]) {
	group
		.write_frame(Frame::new(Timestamp::from_millis(millis).unwrap(), payload))
		.unwrap();
}

/// A live join placed past a group does not cover it, so another range's Position end still cuts
/// that group: whether the join was placed by its subscriber or by this hop.
#[kio::test]
async fn lite07_a_join_placed_past_a_group_leaves_its_stop() {
	let joined = lite::Anchor::Joined {
		at: track::Position::group(3),
		max: None,
	};
	let latest = lite::Anchor::Live {
		latest: true,
		max: None,
	};
	for start in [joined, latest] {
		let mut track = track_producer("test");
		write_group(&mut track, 1, 1);
		let mut group = track.create_empty(group::Info { start: 2 }).unwrap();
		write_frame(&mut group, 2, b"aaaa");
		write_frame(&mut group, 2, b"bbbb");
		write_group(&mut track, 3, 3);
		let ranges = [
			lite::Range {
				start: position(1, 0),
				end: position(2, 1),
				..lite::Range::OPEN
			},
			lite::Range {
				start: Some(start),
				end: None,
				..lite::Range::OPEN
			},
		];
		let (mut run, mut writer, session, _log) = placed_run(&track, &ranges);
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		assert_eq!(group_headers(&session, Version::Lite07), [1, 2, 3], "{start:?}");
		let (_, bytes) = group_stream(&session, Version::Lite07, 2).unwrap();
		assert_eq!(decode_records(&bytes), (vec![b"aaaa".to_vec()], None), "{start:?}");
		assert_eq!(run.machines(), 0, "{start:?}: the slice's stream FINed");
		assert!(session.resets().is_empty(), "{start:?}");
	}
}

/// A live join placed past its own Position end covers no group, so it cuts none: a group in
/// flight for the range it replaced goes on to its GROUP_END. While the join waits to be placed,
/// as on a relay whose upstream has yet to say where the live edge is, it stops nothing either,
/// but it has no max age of its own until then, so the newer group that places it past the group
/// in flight expires that one as OLD: its range was retired, so nobody asks for it.
#[kio::test]
async fn lite07_a_join_placed_past_its_end_cuts_no_group() {
	for (waits, ends) in [(false, 1), (true, 1), (true, 3)] {
		let case = format!("waits={waits} ends={ends}");
		let mut track = track_producer("test");
		if waits {
			track.received();
			track.anchored();
			track.await_edge();
		}
		let mut group = track.create_empty(group::Info { start: 2 }).unwrap();
		write_frame(&mut group, 2, b"aaaa");
		let first = lite::Range {
			start: position(2, 0),
			end: position(3, 0),
			..lite::Range::OPEN
		};
		let (mut run, mut writer, session, _log) = placed_run(&track, &[first]);
		let mut drive = |run: &mut TrackRun| while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {};
		drive(&mut run);
		assert_eq!(group_headers(&session, Version::Lite07), [2], "{case}: in flight");

		if !waits {
			write_group(&mut track, 3, 3);
		}
		let live = lite::Range {
			start: Some(lite::Anchor::Live {
				latest: true,
				max: None,
			}),
			end: position(2, ends),
			..lite::Range::OPEN
		};
		run.update(lite07_add(&run, &[], 1, &[live]));
		drive(&mut run);
		write_frame(&mut group, 2, b"bbbb");
		drive(&mut run);
		if waits {
			assert_eq!(run.track.resolved_range(1), None, "{case}: still waiting");
			write_group(&mut track, 3, 3);
			track.report_latest(Some(track::Latest { through: None }));
			track.answer_edge();
			drive(&mut run);
		}
		let resolved = run.track.resolved_range(1).expect("placed");
		assert!(resolved.end <= Some(resolved.start), "{case}: covers no group");
		write_frame(&mut group, 2, b"cccc");
		group.finish_at(3).unwrap();
		drive(&mut run);
		let (_, bytes) = group_stream(&session, Version::Lite07, 2).unwrap();
		let (frames, end) = decode_records(&bytes);
		if waits {
			assert_eq!(frames, [b"aaaa", b"bbbb"], "{case}: served whole while it waited");
			assert_eq!(session.resets(), [StreamError::Old.to_code()], "{case}");
			continue;
		}
		assert_eq!(frames, [b"aaaa", b"bbbb", b"cccc"], "{case}");
		assert!(end.is_some(), "{case}: GROUP_END follows the last frame");
		assert!(session.resets().is_empty(), "{case}");
	}
}

/// A join still waiting to be placed may cover a group, so another range's stop waits for it, and
/// cuts the group in flight once the join lands past it, with no update to say so.
#[kio::test]
async fn lite07_a_stop_waits_for_a_join_to_be_placed() {
	let mut track = track_producer("test");
	track.received();
	track.anchored();
	track.await_edge();
	let mut group = track.create_empty(group::Info { start: 2 }).unwrap();
	write_frame(&mut group, 2, b"aaaa");
	let ranges = [
		lite::Range {
			start: position(2, 0),
			end: position(2, 1),
			..lite::Range::OPEN
		},
		lite::Range {
			start: Some(lite::Anchor::Live {
				latest: true,
				max: None,
			}),
			end: None,
			..lite::Range::OPEN
		},
	];
	let (mut run, mut writer, session, _log) = placed_run(&track, &ranges);
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	assert_eq!(run.machines(), 1, "group 2 is in flight");

	write_group(&mut track, 3, 3);
	track.report_latest(Some(track::Latest { through: None }));
	track.answer_edge();
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	assert_eq!(run.machines(), 0, "cut and FINed");
	write_frame(&mut group, 2, b"bbbb");
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	let (_, bytes) = group_stream(&session, Version::Lite07, 2).unwrap();
	assert_eq!(decode_records(&bytes), (vec![b"aaaa".to_vec()], None));
	assert!(session.resets().is_empty());
}

/// A time start still waiting to be placed lands at or before every group from its time on, so its
/// range's end cuts the group in flight without waiting for its upstream to answer.
#[kio::test]
async fn lite07_a_waiting_time_start_keeps_its_stop() {
	let track = track_producer("test");
	track.received();
	track.anchored();
	let mut group = track.create_empty(group::Info { start: 9 }).unwrap();
	write_frame(&mut group, 9, b"aaaa");
	write_frame(&mut group, 9, b"bbbb");
	let range = lite::Range {
		start: Some(lite::Anchor::Time(5)),
		end: position(9, 1),
		..lite::Range::OPEN
	};
	let (mut run, mut writer, session, _log) = placed_run(&track, &[range]);
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	assert_eq!(run.track.resolved_range(0), None, "still waits on its upstream");
	assert_eq!(run.machines(), 0, "cut and FINed");
	let (_, bytes) = group_stream(&session, Version::Lite07, 9).unwrap();
	assert_eq!(decode_records(&bytes), (vec![b"aaaa".to_vec()], None));
}

/// A finished group of N frames requested with exclusive End at Position(G, N) still emits
/// GROUP_END (because the group finished at End, not past it), whereas one with more
/// frames past End closes with bare FIN without GROUP_END.
#[kio::test]
async fn lite07_position_end_at_exact_finish_emits_group_end() {
	let track = track::Producer::new(
		Arc::new(broadcast::Info::default()),
		"test",
		crate::track::Info::default(),
	);
	let mut group = track.create_empty(group::Info { start: 0 }).unwrap();
	group
		.write_frame(Frame::new(Timestamp::unscaled(0), b"aaaa".as_slice()))
		.unwrap();
	group
		.write_frame(Frame::new(Timestamp::unscaled(0), b"bbbb".as_slice()))
		.unwrap();
	group.finish_at(1000).unwrap();

	// End at exact frame count (2): delivers both frames AND GROUP_END(1000).
	let exact = lite::Range {
		start: Some(lite::Anchor::Absolute(track::Position::new(0, 0))),
		end: Some(lite::Anchor::Absolute(track::Position::new(0, 2))),
		..lite::Range::OPEN
	};
	let bounds = Bounds::new(&[exact], None);
	let subscriber = track.subscribe(track::Subscription::default().with_ranges(bounds.ranges.iter().copied()));
	let streams = Log::default();
	let (run, mut writer, _log) = lite07_run(SinkSession::new(streams.clone()), subscriber);
	let mut run = TrackRun::new(run.ctx, run.track, bounds, 0, (run.steer_tx, run.steerings));
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	let (_, bytes) = group_stream(&streams, Version::Lite07, 0).expect("group 0 is served");
	let (frames, group_end) = decode_records(&bytes);
	assert_eq!(frames, vec![b"aaaa".to_vec(), b"bbbb".to_vec()]);
	assert_eq!(
		group_end,
		Some(1000),
		"group finishing at exact Position End must emit GROUP_END"
	);
	assert!(streams.resets().is_empty());

	// End before frame count (1): delivers only frame 0 and closes with bare FIN (no GROUP_END).
	let partial = lite::Range {
		start: Some(lite::Anchor::Absolute(track::Position::new(0, 0))),
		end: Some(lite::Anchor::Absolute(track::Position::new(0, 1))),
		..lite::Range::OPEN
	};
	let bounds = Bounds::new(&[partial], None);
	let subscriber = track.subscribe(track::Subscription::default().with_ranges(bounds.ranges.iter().copied()));
	let streams = Log::default();
	let (run, mut writer, _log) = lite07_run(SinkSession::new(streams.clone()), subscriber);
	let mut run = TrackRun::new(run.ctx, run.track, bounds, 0, (run.steer_tx, run.steerings));
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	let (_, bytes) = group_stream(&streams, Version::Lite07, 0).expect("group 0 is served");
	let (frames, group_end) = decode_records(&bytes);
	assert_eq!(frames, vec![b"aaaa".to_vec()]);
	assert_eq!(
		group_end, None,
		"group truncated before its end must close with bare FIN without GROUP_END"
	);
	assert!(streams.resets().is_empty());
}

/// Each reset group stream's key, whether the reset still delivers exactly its GROUP
/// header, and its error, for the streams that wrote one.
fn group_resets(log: &Log, version: Version) -> Vec<(u64, bool, StreamError)> {
	let mut streams = std::collections::BTreeMap::<_, (Vec<u8>, Option<(Option<u64>, u32)>)>::new();
	for (id, sent) in log.trail() {
		let stream = streams.entry(id).or_default();
		match sent {
			Sent::Write(bytes) => stream.0.extend(bytes),
			Sent::Reset(code) => stream.1 = Some((None, code)),
			Sent::ResetAt { offset, code } => stream.1 = Some((Some(offset), code)),
			Sent::Finish => {}
		}
	}
	streams
		.into_values()
		.filter_map(|(bytes, reset)| {
			let (at, code) = reset?;
			let mut buf = bytes.as_slice();
			let group = crate::coding::decode_buf(&mut buf, version, |r, v| {
				lite::DataType::decode(r, v)?;
				lite::Group::decode(r, v)
			})
			.ok()?;
			let header = (bytes.len() - buf.len()) as u64;
			Some((group.key, at == Some(header), StreamError::from_code(code)))
		})
		.collect()
}

/// Group `key`'s Group Stream on `log`'s session, as its Frame Start and the bytes after
/// its GROUP.
fn group_stream(log: &Log, version: Version, key: u64) -> Option<(u64, Vec<u8>)> {
	let mut streams = std::collections::BTreeMap::<_, Vec<u8>>::new();
	for (id, sent) in log.trail() {
		if let Sent::Write(bytes) = sent {
			streams.entry(id).or_default().extend(bytes);
		}
	}
	streams.into_values().find_map(|bytes| {
		let mut buf = bytes.as_slice();
		let group = crate::coding::decode_buf(&mut buf, version, |r, v| {
			lite::DataType::decode(r, v)?;
			lite::Group::decode(r, v)
		})
		.unwrap();
		(group.key == key).then(|| (group.frame_start, buf.to_vec()))
	})
}

/// A long-budget reader warms the relay without changing a live reader's resolved start.
#[kio::test]
async fn cold_and_warm_relays_resolve_the_same_start() {
	fn drive<D: crate::clock::Driver + Send + Unpin + 'static>(mut driver: D) {
		drop(kio::clock::sim::spawn(kio::clock::drive(move |now, waiter| {
			crate::clock::Driver::poll(&mut driver, now, waiter)
		})));
	}

	fn origin(hop: u64) -> origin::Producer {
		let (origin, driver) = origin::Producer::new(origin::Config::new(std::num::NonZeroU64::new(hop).unwrap()));
		drive(driver);
		origin
	}

	async fn connect(
		version: Version,
		publisher: &origin::Producer,
		subscriber: &origin::Producer,
	) -> (crate::Session, crate::Session) {
		let version = crate::Version::lite(version);
		let config = {
			let mut config = crate::transport::memory::Config::default();
			config.protocol = Some(version.alpn().into());
			config
		};
		let (client_transport, server_transport) = crate::transport::memory::pair(config);
		let client = crate::Client::new()
			.with_versions(version.into())
			.with_subscriber(subscriber.clone());
		let server = crate::Server::new()
			.with_versions(version.into())
			.with_publisher(publisher);
		futures_util::future::join(
			async {
				let (session, driver) = client.connect(kio::clock::now(), client_transport).await.unwrap();
				drive(driver);
				session
			},
			async {
				let (session, driver) = server.accept(kio::clock::now(), server_transport).await.unwrap();
				drive(driver);
				session
			},
		)
		.await
	}

	for version in [Version::Lite05, Version::Lite06, Version::Lite07] {
		let mut starts = Vec::new();
		for warm in [false, true] {
			let publisher = origin(1);
			let broadcast = publisher.route("room", crate::origin::RouteOptions::hidden()).unwrap();
			let mut track = broadcast
				.broadcast()
				.create_track("test", crate::track::Info::timed())
				.unwrap();
			track.start_at(0).unwrap();
			broadcast.announce().unwrap();
			// A relay forwards what it learned from its upstream (moq-lite-07).
			let mut config = origin::Config::new(std::num::NonZeroU64::new(2).unwrap());
			config.proxy = true;
			let (relay, driver) = origin::Producer::new(config);
			drive(driver);
			let _upstream = connect(version, &publisher, &relay).await;
			let remote = relay
				.consume()
				.follow("room", None)
				.unwrap()
				.available()
				.await
				.unwrap()
				.unwrap();
			let mut keeper = match warm {
				true => Some(
					remote
						.track("test")
						.unwrap()
						.subscribe(track::Subscription::default().with_max(Duration::from_secs(60)))
						.await
						.unwrap(),
				),
				false => None,
			};
			for key in [0, 10, 20] {
				write_group(&mut track, key, key);
				if let Some(keeper) = &mut keeper {
					assert_eq!(keeper.recv_group().await.unwrap().unwrap().start, key);
				}
			}
			kio::clock::sim::advance(Duration::from_secs(1)).await;
			let subscriber = origin(3);
			let _downstream = connect(version, &relay, &subscriber).await;
			let remote = subscriber
				.consume()
				.follow("room", None)
				.unwrap()
				.available()
				.await
				.unwrap()
				.unwrap();
			let mut live = remote
				.track("test")
				.unwrap()
				.subscribe(track::Subscription::default())
				.await
				.unwrap();
			assert_eq!(live.recv_group().await.unwrap().unwrap().start, 20);
			starts.push(kio::wait(|waiter| live.poll_start(waiter)).await);
		}
		assert_eq!(
			starts,
			[Some(20), Some(20)],
			"{version}: cold and warm relay starts differ"
		);
	}
}

/// A relay's retained stale groups must not change the start it answers downstream.
#[kio::test]
async fn the_start_names_past_the_stale_groups_it_skips() {
	for version in [Version::Lite05, Version::Lite06, Version::Lite07] {
		let mut starts = Vec::new();
		for warm in [false, true] {
			let mut track = track_producer("test");
			track.start_at(if warm { 0 } else { 2 }).unwrap();
			for key in (if warm { 0 } else { 2 })..3 {
				write_group(&mut track, key, key * 10);
			}
			kio::clock::sim::advance(Duration::from_secs(1)).await;
			let subscriber = track.subscribe(track::Subscription::default());
			let (mut run, mut writer, log) = lite_run(version, SinkSession::new(Log::default()), subscriber);
			assert!(
				kio::wait(|waiter| run.poll(&mut writer, waiter))
					.now_or_never()
					.is_none()
			);
			kio::wait(|waiter| writer.poll_flush(waiter)).await.unwrap();
			let writes = log.writes.lock().unwrap().clone();
			let (msg, _) = lite::SubscribeResponse::decode_slice(&writes, version).unwrap();
			let lite::SubscribeResponse::Start(start) = msg else {
				panic!("expected SUBSCRIBE_START, got {msg:?}");
			};
			starts.push(start.start);
		}
		assert_eq!(starts, [Some(2); 2], "{version}: cold and warm relay starts differ");
	}
}

/// Upstream drops received before the start exclude the entire range, even on lite-07.
#[kio::test]
async fn the_start_names_past_the_upstream_dropped_range() {
	for version in [Version::Lite05, Version::Lite06, Version::Lite07] {
		let mut track = track_producer("test");
		track.start_at(0).unwrap();
		let subscriber = track.subscribe(track::Subscription::default());
		let (mut run, mut writer, log) = lite_run(version, SinkSession::new(Log::default()), subscriber);
		track.drop_groups(0..1_000_000);
		write_group(&mut track, 1_000_000, 0);
		assert!(
			kio::wait(|waiter| run.poll(&mut writer, waiter))
				.now_or_never()
				.is_none()
		);
		kio::wait(|waiter| writer.poll_flush(waiter)).await.unwrap();
		let writes = log.writes.lock().unwrap().clone();
		let (msg, _) = lite::SubscribeResponse::decode_slice(&writes, version).unwrap();
		let lite::SubscribeResponse::Start(start) = msg else {
			panic!("expected SUBSCRIBE_START, got {msg:?}");
		};
		assert_eq!(start.start, Some(1_000_000), "{version}: named a dropped group");
	}
}

/// An explicit start can release a drop without a group, but only once the feed answers.
#[kio::test]
async fn held_drops_wait_for_the_feed_start() {
	for version in [Version::Lite05, Version::Lite06, Version::Lite07] {
		for feed in [1, 5] {
			let mut track = track_producer("test");
			track.request_start(Some(1)).unwrap();
			let bounds = Bounds::new(&[lite::Range::span(Some(1), 0, None, None)], None);
			let subscriber = track.subscribe(bounds.groups());
			let (mut run, mut writer, log) = lite_run(version, SinkSession::new(Log::default()), subscriber);
			asked(&mut run, &bounds.ranges);
			track.drop_groups(1..3);
			settle_run(&mut run, &mut writer).await;
			assert_eq!(run.answer.resolved(), None, "{version}");
			assert!(drops(&mut writer, &log, version).await.is_empty());

			track.start_resolved(feed).unwrap();
			settle_run(&mut run, &mut writer).await;
			assert_eq!(run.answer.resolved(), Some(feed), "{version}");
			if feed == 1 {
				assert_eq!(drops(&mut writer, &log, version).await, [(1, 2)], "{version}");
			}
		}
	}
}

#[kio::test]
async fn drops_alone_respect_each_ranges_feed_boundary() {
	let mut track = track_producer("test");
	track.received();
	track.anchored();
	track.request_start(Some(0)).unwrap();
	track.start_resolved(5).unwrap();
	track.report_largest(track::Position::group(9), false);
	track.time_starts([(2, Some(2))]);
	let (mut run, mut writer, log) = lite07_run_ranges(
		&track,
		&[
			lite::Range::span(None, 0, None, None),
			lite::Range::span(Some(2), 0, None, None),
		],
	);
	track.drop_groups(5..7);
	settle_run(&mut run, &mut writer).await;
	assert_eq!(
		starts(&responses(&mut writer, &log).await),
		[(0, Some(5)), (1, Some(2))]
	);
}

#[kio::test]
async fn drops_alone_answer_an_updated_range() {
	let track = track_producer("test");
	let live = lite::Range {
		start: Some(lite::Anchor::live(None)),
		..lite::Range::OPEN
	};
	let (mut run, mut writer, log) = lite07_run_ranges(&track, &[live]);
	let time = lite::Range {
		start: Some(lite::Anchor::Time(0)),
		..lite::Range::OPEN
	};
	run.update(lite07_add(&run, &[], 1, &[time]));
	track.drop_groups(0..2);
	settle_run(&mut run, &mut writer).await;
	assert_eq!(starts(&responses(&mut writer, &log).await), [(1, Some(0))]);
}

#[kio::test]
async fn drops_alone_do_not_name_a_group_below_the_requested_time() {
	let track = track_producer("test");
	let time = lite::Range {
		start: Some(lite::Anchor::Time(2500)),
		..lite::Range::OPEN
	};
	let (mut run, mut writer, log) = lite07_run_ranges(&track, &[time]);
	track.drop_groups(2000..3000);
	settle_run(&mut run, &mut writer).await;
	assert!(responses(&mut writer, &log).await.is_empty());

	// Only now is there no possible group containing the requested time.
	track.drop_groups(0..2000);
	settle_run(&mut run, &mut writer).await;
	assert_eq!(starts(&responses(&mut writer, &log).await), [(0, Some(2500))]);
}

/// A range given up before the start resolves, but above it, is still named promptly.
#[kio::test]
async fn a_range_skipped_above_the_start_is_dropped() {
	for version in [Version::Lite05, Version::Lite06, Version::Lite07] {
		let mut track = track_producer("test");
		track.start_at(0).unwrap();
		let subscriber = track.subscribe(track::Subscription::default().with_max(Duration::from_secs(1)));
		let (mut run, mut writer, log) = lite_run(version, SinkSession::new(Log::default()), subscriber);
		track.drop_groups(2..4);
		write_group(&mut track, 5, 0);
		assert!(
			kio::wait(|waiter| run.poll(&mut writer, waiter))
				.now_or_never()
				.is_none()
		);
		assert_eq!(run.answer.resolved(), Some(0), "{version}");
		assert_eq!(drops(&mut writer, &log, version).await, [(2, 3)], "{version}");
	}
}

/// A time start past the newest group's start lands in that group, the group containing
/// it until a newer one exists, and a group given up while the start was held is still
/// named: the subscriber owes itself every group from the start.
#[kio::test]
async fn a_time_start_past_the_newest_group_starts_there() {
	// Asked on the SUBSCRIBE, or by an update pipelined behind one before it is answered.
	for pipelined in [false, true] {
		let version = Version::Lite07;
		let mut track = track_producer("test");
		track.start_at(0).unwrap();
		write_group(&mut track, 5, 0);
		track.drop_groups(11..12);
		let first = if pipelined { 0 } else { 10 };
		let subscriber = track.subscribe(track::Subscription::default().with_start(first));
		let (run, mut writer, log) = lite_run(version, SinkSession::new(Log::default()), subscriber);
		// Lite-07 resolves the start on its own, so the cursor's floor stays at 0.
		let bounds = Bounds::new(
			&[lite::Range {
				start: Some(lite::Anchor::Time(first)),
				end: None,
				..lite::Range::OPEN
			}],
			None,
		);
		let mut run = TrackRun::new(run.ctx, run.track, bounds, 0, (run.steer_tx, run.steerings));
		if pipelined {
			run.replace(lite::SubscribeUpdate {
				wanted_group: None,
				order: crate::track::Order::Ascending,
				priority: 0,
				max_delay: None,
				ranges: vec![lite::Range {
					start: Some(lite::Anchor::Time(10)),
					end: None,
					..lite::Range::OPEN
				}],
			});
		}
		assert!(
			kio::wait(|waiter| run.poll(&mut writer, waiter))
				.now_or_never()
				.is_none()
		);
		assert_eq!(run.answer.resolved(), Some(5), "pipelined: {pipelined}");
		assert_eq!(
			drops(&mut writer, &log, version).await,
			[(11, 11)],
			"pipelined: {pipelined}"
		);
	}
}

/// A bounded lite-07 subscription is answered once its source gives up every range, even
/// with no group to resolve its start, and not while one range is still open. The stream
/// stays open for an update.
#[kio::test]
async fn giving_up_every_range_before_the_start_answers_it() {
	// Disjoint ranges, the last given up with the group before it, which its time start may
	// reach back to; then one range given up a group at a time with alternating errors.
	for (mut bench, last) in [(CoverageBench::new(3, 2), 3..5), (CoverageBench::adjacent(4), 4..5)] {
		bench.wake();
		bench.wake();
		assert!(bench.run.answer.resolved().is_none(), "a range is still open");
		bench.track.drop_groups(last);
		loop {
			match bench.run.poll_step(&mut bench.writer, &kio::Waiter::noop()) {
				Poll::Ready(Ok(ControlFlow::Continue(()))) => continue,
				Poll::Pending => break,
				other => panic!("the subscription stays open, got {other:?}"),
			}
		}
		assert_eq!(bench.run.answer.resolved(), Some(0), "answered from the floor");
		assert!(bench.run.answer.skipped().is_none(), "every held drop went out");
	}
}

/// A SUBSCRIBE_UPDATE that lowers the start below SUBSCRIBE_START asks for those groups
/// too, so the drops at the end count from there.
#[kio::test]
async fn the_end_drops_below_a_lowered_start() {
	let version = Version::Lite06;
	let mut track = track_producer("test");
	let subscription = track::Subscription::default()
		.with_start(5)
		.with_max(Duration::from_secs(60));
	let subscriber = track.subscribe(subscription);
	let (mut run, mut writer, log) = lite_run(version, SinkSession::new(Log::default()), subscriber);
	write_group(&mut track, 2, 2);
	write_group(&mut track, 5, 5);
	track.finish_at(track::Position::group(7)).unwrap();
	// Serve group 5, which resolves SUBSCRIBE_START.
	while run.answer.resolved().is_none() {
		let step = run.poll_step(&mut writer, &kio::Waiter::noop());
		assert!(step.is_ready(), "the start never resolved");
	}
	assert_eq!(run.answer.resolved(), Some(5));

	run.replace(lite::SubscribeUpdate {
		wanted_group: None,
		order: crate::track::Order::Descending,
		priority: 0,
		max_delay: Some(Duration::from_secs(60)),
		ranges: vec![lite::Range::span(Some(0), 0, None, None)],
	});
	{
		let mut run = std::pin::pin!(kio::wait(|waiter| run.poll(&mut writer, waiter)));
		assert!(futures_util::poll!(run.as_mut()).is_pending());
		drop(track);
		run.await.unwrap();
	}
	// Group 2 arrived before the subscription, but it is cached, so the lowered start
	// serves it and the drops name only what is missing around it.
	assert_eq!(drops(&mut writer, &log, version).await, [(0, 1), (3, 4), (6, 6)]);
}

/// A lowered start with no max age is a history floor, so a group it reaches that arrives
/// long after its successor is served whole, and the drops at the end name only the groups
/// the feed gave up.
#[kio::test]
async fn a_lowered_start_serves_a_late_group_whole() {
	let version = Version::Lite06;
	let mut track = track_producer("test");
	let subscription = track::Subscription::default()
		.with_start(5)
		.with_max(Duration::from_secs(1));
	let subscriber = track.subscribe(subscription);
	let (mut run, mut writer, log) = lite_run(version, SinkSession::new(Log::default()), subscriber);
	write_group(&mut track, 5, 5);
	while run.answer.resolved().is_none() {
		let step = run.poll_step(&mut writer, &kio::Waiter::noop());
		assert!(step.is_ready(), "the start never resolved");
	}

	kio::clock::sim::advance(Duration::from_secs(2)).await;
	run.replace(lite::SubscribeUpdate {
		wanted_group: None,
		order: crate::track::Order::Descending,
		priority: 0,
		max_delay: None,
		ranges: vec![lite::Range::span(Some(0), 0, None, None)],
	});
	{
		let mut run = std::pin::pin!(kio::wait(|waiter| run.poll(&mut writer, waiter)));
		// Group 5 arrived a full max age before group 4, which a live join would judge
		// stale on the wall clock, but the lowered start is history.
		write_group(&mut track, 4, 4);
		write_group(&mut track, 2, 2);
		assert!(futures_util::poll!(run.as_mut()).is_pending());
		track.finish_at(track::Position::group(6)).unwrap();
		drop(track);
		run.await.unwrap();
	}
	// The feed gave up on 0, 1 and 3, so they are misses named as the cursor judges them.
	assert_eq!(drops(&mut writer, &log, version).await, [(0, 1), (3, 3)]);
}

/// After a raised start, lowering it again restarts the gaps below the raised floor, not
/// only those below the lowest start ever asked for.
#[kio::test]
async fn the_end_drops_below_a_start_raised_then_lowered() {
	let version = Version::Lite06;
	let mut track = track_producer("test");
	let subscription = track::Subscription::default()
		.with_start(0)
		.with_max(Duration::from_secs(1));
	let subscriber = track.subscribe(subscription);
	let (mut run, mut writer, log) = lite_run(version, SinkSession::new(Log::default()), subscriber);
	write_group(&mut track, 0, 0);
	while run.answer.resolved().is_none() {
		let step = run.poll_step(&mut writer, &kio::Waiter::noop());
		assert!(step.is_ready(), "the start never resolved");
	}

	let update = |start_group| lite::SubscribeUpdate {
		wanted_group: None,
		order: crate::track::Order::Descending,
		priority: 0,
		max_delay: Some(Duration::from_secs(1)),
		ranges: vec![lite::Range::span(Some(start_group), 0, None, None)],
	};
	run.replace(update(5));
	{
		let mut run = std::pin::pin!(kio::wait(|waiter| run.poll(&mut writer, waiter)));
		write_group(&mut track, 5, 5);
		assert!(futures_util::poll!(run.as_mut()).is_pending());
	}

	kio::clock::sim::advance(Duration::from_millis(900)).await;
	run.replace(update(2));
	kio::clock::sim::advance(Duration::from_millis(200)).await;
	track.finish_at(track::Position::group(6)).unwrap();
	drop(track);
	kio::wait(|waiter| run.poll(&mut writer, waiter)).await.unwrap();
	// The feed gives up on 2..5 once its grace passes, a miss nothing fills. Group 1 lies
	// below the floor the ranges name, so the end sweep owes it nothing.
	assert_eq!(drops(&mut writer, &log, version).await, [(2, 4)]);
}

/// Pre-06 an absent Group Start is the latest group, so an update that drops a named
/// floor re-pins the cursor there: a group created below it afterwards is not served.
#[kio::test]
async fn a_pre06_update_dropping_the_floor_repins_to_the_latest_group() {
	let mut track = track_producer("test");
	let subscriber = track.subscribe(
		track::Subscription::default()
			.with_start(0)
			.with_max(Duration::from_secs(60)),
	);
	let (mut run, mut writer, _log) = lite_run(Version::Lite05, SinkSession::new(Log::default()), subscriber);
	let mut settle = |run: &mut TrackRun| {
		let res = kio::wait(|waiter| run.poll(&mut writer, waiter)).now_or_never();
		assert!(res.is_none(), "the run ended");
		run.ctx.outcomes.opened.load(Ordering::Relaxed)
	};

	write_group(&mut track, 7, 7);
	assert_eq!(settle(&mut run), 1);

	run.replace(lite::SubscribeUpdate {
		wanted_group: None,
		order: crate::track::Order::Descending,
		priority: 0,
		max_delay: Some(Duration::from_secs(60)),
		ranges: vec![lite::Range::span(None, 0, None, None)],
	});
	write_group(&mut track, 5, 5);
	assert_eq!(settle(&mut run), 1, "served a group below the latest");

	write_group(&mut track, 8, 8);
	assert_eq!(settle(&mut run), 2);
}

/// Lite-05/06 make SUBSCRIBE_START the first message, and a SUBSCRIBE_END ahead of it
/// says no group was served. A copy whose end lands before its first group, as a relay's can
/// when its source answered both, holds the end until that group resolves the start.
#[kio::test]
async fn a_pre07_end_declared_before_the_first_group_follows_the_start() {
	for version in [Version::Lite05, Version::Lite06] {
		let mut track = track_producer("test");
		let subscriber = track.subscribe(
			track::Subscription::default()
				.with_start(0)
				.with_max(Duration::from_secs(60)),
		);
		let (mut run, mut writer, log) = lite_run(version, SinkSession::new(Log::default()), subscriber);
		let step = |run: &mut TrackRun, writer: &mut Writer<_, _>| {
			while let Poll::Ready(flow) = run.poll_step(writer, &kio::Waiter::noop()) {
				if flow.unwrap().is_break() {
					break;
				}
			}
		};
		let sent = |log: &Log| {
			let writes = log.writes.lock().unwrap().clone();
			let mut buf = writes.as_slice();
			let mut sent = Vec::new();
			while !buf.is_empty() {
				let (msg, size) = lite::SubscribeResponse::decode_slice(buf, version).unwrap();
				buf = &buf[size..];
				sent.push(match msg {
					lite::SubscribeResponse::Start(start) => format!("start {:?}", start.start),
					lite::SubscribeResponse::End(finish) => format!("finish {}", finish.group),
					other => format!("{other:?}"),
				});
			}
			sent
		};

		track.finish_at(track::Position::group(273)).unwrap();
		step(&mut run, &mut writer);
		kio::wait(|waiter| writer.poll_flush(waiter)).await.unwrap();
		assert_eq!(
			sent(&log),
			Vec::<String>::new(),
			"{version:?}: the end waits for the start"
		);

		write_group(&mut track, 272, 272);
		step(&mut run, &mut writer);
		kio::wait(|waiter| writer.poll_flush(waiter)).await.unwrap();
		// Drops for the starts skipped below the group may go between.
		let sent = sent(&log);
		assert_eq!(
			(sent.first().map(String::as_str), sent.last().map(String::as_str)),
			(Some("start Some(272)"), Some("finish 273")),
			"{version:?}: {sent:?}"
		);
	}
}

/// On an empty track the re-pin has no latest group to name, so the first group the
/// track produces is served, even below the dropped floor.
#[kio::test]
async fn a_pre06_update_dropping_the_floor_on_an_empty_track_serves_the_next_group() {
	let mut track = track_producer("test");
	let subscriber = track.subscribe(
		track::Subscription::default()
			.with_start(5)
			.with_max(Duration::from_secs(60)),
	);
	let (mut run, mut writer, _log) = lite_run(Version::Lite05, SinkSession::new(Log::default()), subscriber);
	run.replace(lite::SubscribeUpdate {
		wanted_group: None,
		order: crate::track::Order::Descending,
		priority: 0,
		max_delay: Some(Duration::from_secs(60)),
		ranges: vec![lite::Range::span(None, 0, None, None)],
	});

	write_group(&mut track, 0, 0);
	let res = kio::wait(|waiter| run.poll(&mut writer, waiter)).now_or_never();
	assert!(res.is_none(), "the run ended");
	assert_eq!(
		run.ctx.outcomes.opened.load(Ordering::Relaxed),
		1,
		"group 0 was not served"
	);
}

/// A never-arrived gap remains owed after the publisher's grace: only the subscriber
/// may age it out, and the end sweep must still name it before the FIN.
#[kio::test]
async fn the_end_drops_a_never_arrived_gap_past_the_grace() {
	let version = Version::Lite06;
	let mut track = track_producer("test");
	let subscriber = track.subscribe(track::Subscription::default().with_max(Duration::from_secs(1)));
	let (mut run, mut writer, log) = lite_run(version, SinkSession::new(Log::default()), subscriber);
	{
		let mut run = std::pin::pin!(kio::wait(|waiter| run.poll(&mut writer, waiter)));
		write_group(&mut track, 0, 0);
		assert!(futures_util::poll!(run.as_mut()).is_pending());
		write_group(&mut track, 2, 2);
		assert!(futures_util::poll!(run.as_mut()).is_pending());

		kio::clock::sim::advance(Duration::from_secs(2)).await;
		write_group(&mut track, 4, 4);
		assert!(futures_util::poll!(run.as_mut()).is_pending());
		track.finish_at(track::Position::group(5)).unwrap();
		drop(track);
		run.await.unwrap();
	}
	assert_eq!(drops(&mut writer, &log, version).await, [(1, 1), (3, 3)]);
}

/// A lite-07 run over a relay's track, whose upstream subscription still waits on the
/// source's SUBSCRIBE_START, on a subscribe stream the test can push updates onto.
struct RelayRun {
	run: TrackRun,
	writer: Writer<crate::transport::boxed::SendStream, Version>,
	session: ScriptedSession,
	outcomes: Arc<GroupOutcomes>,
}

impl RelayRun {
	/// Subscribe to `track` from `start_group`.
	fn new(track: &mut track::Producer, start_group: u64) -> Self {
		track.request_start(Some(0)).unwrap();
		let subscription = track::Subscription::default()
			.with_start(start_group)
			.with_max(Duration::from_secs(30));
		let subscriber = track.subscribe(subscription);

		let session = ScriptedSession::new(Vec::new());
		let writer = Writer::new(
			crate::transport::boxed::SendStream::new(SinkSend::new(session.log.clone())),
			Version::Lite07,
		);
		let steer = kio::Producer::new(Steer::default());
		let outcomes = Arc::<GroupOutcomes>::default();
		let ctx = Subscription {
			session: crate::driver::Transport::new(session.clone()),
			id: 0,
			track_name: "test".into(),
			priority: PriorityQueue::default(),
			publisher: 0,
			group: None,
			steer: steer.consume(),
			steer_seen: Steer::default(),
			version: Version::Lite07,
			stamp: Stamp::new(Version::Lite07, Some(crate::Timescale::MILLI)),
			outcomes: outcomes.clone(),
			object_records: false,
			meta: false,
		};
		let bounds = Bounds::new(&[lite::Range::span(Some(start_group), 0, None, None)], None);
		Self {
			run: TrackRun::new(ctx, subscriber, bounds, 0, (steer, Steerings::default())),
			writer,
			session,
			outcomes,
		}
	}

	/// Drive the run until it parks, which it must.
	fn settle(&mut self) {
		let Self { run, writer, .. } = self;
		let res = kio::wait(|waiter| run.poll(writer, waiter)).now_or_never();
		assert!(res.is_none(), "the run ended");
	}

	/// How many group streams the run opened.
	fn opened(&self) -> u64 {
		self.outcomes.opened.load(Ordering::Relaxed)
	}

	/// Whether the first thing the subscribe stream, the first opened, wrote was
	/// SUBSCRIBE_START at `group`. Lite-07 serves groups before it, on streams of their own.
	fn started_at(&self, group: u64) -> bool {
		use crate::coding::Decode;
		let writes: Vec<u8> = (self.session.log.trail().into_iter())
			.filter_map(|(id, sent)| match (id, sent) {
				(0, Sent::Write(bytes)) => Some(bytes),
				_ => None,
			})
			.flatten()
			.collect();
		matches!(
			lite::SubscribeResponse::decode_slice(&writes, Version::Lite07),
			Ok((lite::SubscribeResponse::Start(start), _)) if start.start == Some(group)
		)
	}
}

/// Widening the floor serves a cached group below the old one, even though it arrived
/// before the groups already served, and serves those only once.
#[kio::test]
async fn a_widening_update_serves_a_cached_group_below_the_old_floor() {
	let mut track = track_producer("test");
	for key in 0..3 {
		write_group(&mut track, key, key);
	}
	let mut relay = RelayRun::new(&mut track, 1);
	relay.settle();
	track.start_at(0).unwrap();
	relay.settle();
	assert_eq!(relay.opened(), 2, "groups 1 and 2 are at or above the floor");

	relay.run.replace(lite::SubscribeUpdate {
		wanted_group: None,
		order: crate::track::Order::Descending,
		priority: 0,
		max_delay: Some(Duration::from_secs(30)),
		ranges: vec![lite::Range::span(None, 0, None, None)],
	});
	relay.settle();
	assert_eq!(relay.opened(), 3, "group 0 is cached and now in range");
}

/// A SUBSCRIBE_UPDATE landing while the first group waits on the source's start keeps
/// the floor it raised: resolving the start from the held group must not lower it.
#[kio::test]
async fn held_first_group_keeps_an_updated_floor() {
	let mut track = track_producer("test");
	let mut relay = RelayRun::new(&mut track, 0);

	write_group(&mut track, 5, 5);
	relay.settle();

	// The subscriber moves its start past the held group before the source resolves.
	let update = lite::SubscribeUpdate {
		wanted_group: None,
		order: crate::track::Order::Descending,
		priority: 0,
		max_delay: Some(Duration::ZERO),
		ranges: vec![lite::Range::span(Some(7), 0, None, None)],
	};
	relay.run.replace(update);
	relay.settle();

	track.start_at(0).unwrap();
	relay.settle();
	assert_eq!(relay.opened(), 1, "the held group is served");

	// A late group 4 is below the group the updated time start landed in.
	write_group(&mut track, 4, 4);
	relay.settle();
	assert_eq!(relay.opened(), 1, "served a group below the floor");
}

/// A source whose feed starts below the subscriber's time start serves the group
/// containing it, so a newer group arriving first must not resolve the start past it:
/// with no group held placing the time yet, the start is where the source's feed starts.
#[kio::test]
async fn held_first_group_resolves_to_the_floor_under_the_source() {
	let mut track = track_producer("test");
	let mut relay = RelayRun::new(&mut track, 5);

	write_group(&mut track, 6, 6);
	relay.settle();
	track.start_at(2).unwrap();
	relay.settle();
	assert_eq!(relay.opened(), 1, "the held group is served");

	write_group(&mut track, 5, 5);
	relay.settle();
	assert_eq!(relay.opened(), 2, "dropped the group containing the start");
	assert!(relay.started_at(2));
}

/// A group skipped for a missing head before the start resolves is never served, so
/// SUBSCRIBE_START must not name it, even where the source's feed starts.
#[kio::test]
async fn held_first_group_starts_past_a_skipped_head() {
	let mut track = track_producer("test");
	let mut relay = RelayRun::new(&mut track, 5);

	// Group 5's first frame is gone.
	let mut headless = track.create_empty(group::Info { start: 5 }).unwrap();
	headless.start_at(1).unwrap();
	headless
		.write_frame(Frame::new(Timestamp::from_millis(5).unwrap(), b"x".as_slice()))
		.unwrap();
	headless.finish().unwrap();
	write_group(&mut track, 6, 6);
	relay.settle();

	track.start_at(5).unwrap();
	relay.settle();
	assert_eq!(relay.opened(), 1, "the held group is served");
	assert!(relay.started_at(6), "named the skipped group");
}

/// Adjacent ranges skipped with different errors before the start resolves are all
/// passed over, so SUBSCRIBE_START names neither.
#[kio::test]
async fn held_first_group_starts_past_adjacent_skips() {
	let mut track = track_producer("test");
	let mut relay = RelayRun::new(&mut track, 4);

	track.give_up(4..5, crate::track::Hole::superseded());
	// Group 5's first frame is gone.
	let mut headless = track.create_empty(group::Info { start: 5 }).unwrap();
	headless.start_at(1).unwrap();
	headless
		.write_frame(Frame::new(Timestamp::from_millis(5).unwrap(), b"x".as_slice()))
		.unwrap();
	headless.finish().unwrap();
	write_group(&mut track, 6, 6);
	relay.settle();

	track.start_at(4).unwrap();
	relay.settle();
	assert_eq!(relay.opened(), 1, "the held group is served");
	assert!(relay.started_at(6), "named a skipped group");
}

/// A track that ends without a group still finishes the subscription, with no stream
/// owed, and the stream stays open.
#[kio::test]
async fn lite07_empty_track_finishes_without_a_start() {
	let track = track_producer("test");
	let subscriber = track.subscribe(None);
	let _track = track.finish().unwrap();

	let (mut run, mut writer, log) = lite07_run(SinkSession::new(Log::default()), subscriber);
	assert!(
		kio::wait(|waiter| run.poll(&mut writer, waiter))
			.now_or_never()
			.is_none()
	);
	assert_eq!(*log.writes.lock().unwrap(), [1, 1, 0]);
}

/// A declared end is sent before stream credit, and a group that expires first is dropped.
#[kio::test]
async fn lite07_end_precedes_blocked_streams_and_reports_expiry() {
	let gate = kio::Producer::new(false);
	let mut track = track_producer("test");
	let subscriber = track.subscribe(None);
	write_group(&mut track, 0, 0);

	let (mut run, mut writer, log) = lite07_run(SinkSession::gated_open_uni(gate.consume()), subscriber);
	let mut run = std::pin::pin!(kio::wait(move |waiter| run.poll(&mut writer, waiter)));
	assert!(futures_util::poll!(run.as_mut()).is_pending());

	// Group 1 lands a second later, expiring group 0 before it ever opened.
	kio::clock::sim::advance(Duration::from_secs(1)).await;
	write_group(&mut track, 1, 1000);
	let _track = track.finish().unwrap();
	assert!(
		futures_util::poll!(run.as_mut()).is_pending(),
		"group 1 is still opening"
	);
	assert_eq!(
		*log.writes.lock().unwrap(),
		// The OLD (5) names groups [0, 1), judged under the reader's max age of zero.
		[4, 6, 0, 1, 2, 0, 0, 1, 5, 3, 0, 1, 0, 1, 1, 2],
		"the expired group is dropped and the end precedes stream credit"
	);

	{
		let Ok(mut open) = gate.write() else {
			panic!("transport gate closed");
		};
		*open = true;
	}
	assert!(futures_util::poll!(run.as_mut()).is_pending(), "the stream stays open");
	assert_eq!(
		*log.writes.lock().unwrap(),
		[4, 6, 0, 1, 2, 0, 0, 1, 5, 3, 0, 1, 0, 1, 1, 2]
	);
}

#[kio::test]
async fn lite07_overlap_publishes_only_policies_that_can_win() {
	let mut track = track_producer("test");
	let session = SinkSession::new(Log::default()).with_groups().with_unacked_fin();
	let ranges = vec![history_at(2, Order::Descending); 1024];
	let (mut run, mut writer, _) = lite07_policy_run(session, &track, &ranges);
	write_group(&mut track, 0, 0);
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	run.update(lite::SubscribeUpdate {
		wanted_group: None,
		priority: 7,
		max_delay: None,
		order: Order::Descending,
		ranges: lite::Applied::Edit {
			retired: vec![],
			added: vec![],
			retuned: vec![(0, history_at(7, Order::Descending))],
		},
	});
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	let group = run.children.iter().next().unwrap();
	assert_eq!(group.policy.priority, 7);
	assert_eq!(group.covers.len(), 1);
}

#[kio::test]
async fn lite07_placed_join_leaves_older_history() {
	let mut track = track_producer("test");
	track.received();
	track.anchored();
	track.await_edge();
	let session = SinkSession::new(Log::default()).with_groups().with_unacked_fin();
	let ranges = [
		history_at(2, Order::Descending),
		live_at(Duration::from_secs(10), 7, Order::Descending),
	];
	let (mut run, mut writer, _) = lite07_policy_run(session, &track, &ranges);
	write_group(&mut track, 0, 0);
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	assert_eq!(run.children.iter().next().unwrap().policy.priority, 7);
	track.report_oldest(Some(crate::track::Oldest {
		group: 5,
		through: None,
	}));
	run.update(lite07_add(
		&run,
		&[(0, ranges[0]), (1, ranges[1])],
		2,
		&[history_at(1, Order::Descending)],
	));
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	assert_eq!(run.children.iter().next().unwrap().policy.priority, 2);
}

#[kio::test]
async fn lite07_relay_batches_coverage() {
	let mut routed = track::Routed::new("test", track::Info::timed());
	routed.copy.starts_at_keys();
	let ranges = [history_at(2, Order::Descending)];
	let session = SinkSession::new(Log::default()).with_groups().with_unacked_fin();
	let (mut run, mut writer, _) = lite07_policy_run(session, &routed.copy, &ranges);
	run.track = routed
		.logical
		.consume()
		.subscribe(Bounds::new(&ranges, None).groups())
		.await
		.unwrap();
	for key in 0..3 {
		write_group(&mut routed.copy, key, key);
	}
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	assert_eq!(run.children.len(), 3);
	track::Subscriber::take_coverage_syncs();
	run.update(lite07_add(
		&run,
		&[(0, ranges[0])],
		1,
		&[history_at(7, Order::Descending)],
	));
	assert_eq!(track::Subscriber::take_coverage_syncs(), 1);
}

/// Sweep subsets in sequence so the same counts see both insertions and withdrawals.
#[test]
fn lite07_frontier_matches_a_full_scan() {
	let mut members = Membership::default();
	let steer = Steer::default();
	let choices: Vec<_> = (0..8)
		.map(|id| Steering {
			policy: lite::Policy {
				priority: if id < 4 { -1 } else { 1 },
				order: if id & 2 == 0 {
					Order::Descending
				} else {
					Order::Ascending
				},
			},
			budget: if id % 2 == 0 {
				Duration::ZERO
			} else {
				Duration::from_secs(1)
			},
		})
		.collect();
	for mask in 0..256 {
		let mut active = Vec::new();
		for (id, &choice) in choices.iter().enumerate() {
			let next = (mask & (1 << id) != 0).then_some(choice);
			members.set(id as u64, next);
			active.extend(next);
		}
		members.publish();
		for age in [None, Some(Duration::ZERO), Some(Duration::from_secs(1))] {
			let wanting = active.iter().filter(|entry| age.is_none_or(|age| entry.budget > age));
			let top = lite::Policy::top(wanting.clone().map(|entry| entry.policy));
			let lasts = wanting
				.clone()
				.filter(|entry| entry.policy == top)
				.map(|entry| entry.budget)
				.max();
			let change = lasts.filter(|last| wanting.clone().any(|entry| entry.budget > *last));
			assert_eq!(steer.serving(&members.frontier, age), (top, change));
		}
	}
}

/// A live join waiting on its upstream's answer covers a history group in flight; once the
/// upstream places it past that group, the group falls to the history range's priority with
/// no SUBSCRIBE_UPDATE, woken by the placement itself.
#[kio::test]
async fn lite07_a_placed_join_reranks_in_flight_history_without_an_edit() {
	let mut track = track_producer("test");
	track.received();
	track.anchored();
	track.await_edge();
	let session = SinkSession::new(Log::default()).with_groups().with_unacked_fin();
	let log = session.log.clone();
	let ranges = [
		history_at(2, Order::Descending),
		live_at(Duration::from_secs(10), 7, Order::Descending),
	];
	let (mut run, mut writer, _) = lite07_policy_run(session, &track, &ranges);
	write_group(&mut track, 0, 0);
	let woken = Arc::new(Woken::default());
	let waiter = kio::Waiter::new(std::task::Waker::from(woken.clone()));
	while run.poll_step(&mut writer, &waiter).is_ready() {}
	assert_eq!(run.children.iter().next().unwrap().policy.priority, 7);
	assert_eq!(log.groups(), [(0, crate::priority::group(7, 0))]);

	woken.0.store(false, Ordering::Relaxed);
	track.report_oldest(Some(crate::track::Oldest {
		group: 5,
		through: None,
	}));
	assert!(woken.0.load(Ordering::Relaxed), "the placement wakes the run");
	while run.poll_step(&mut writer, &waiter).is_ready() {}
	assert_eq!(
		run.children.iter().next().unwrap().policy.priority,
		2,
		"the join placed past the group leaves it to the history range"
	);
	assert_eq!(
		log.groups(),
		[(0, crate::priority::group(7, 0)), (1, crate::priority::group(2, 0))]
	);
	assert_eq!(
		log.joins(),
		[(0, 0), (0, 1)],
		"the stream moves to the history range's group"
	);
}

/// [`lite07_a_placed_join_reranks_in_flight_history_without_an_edit`] through a relay's
/// logical track, which reads its copy's placements through its own window.
#[kio::test]
async fn lite07_a_relay_placed_join_reranks_in_flight_history_without_an_edit() {
	let mut routed = track::Routed::new("test", track::Info::timed());
	routed.copy.received();
	routed.copy.anchored();
	routed.copy.await_edge();
	let ranges = [
		history_at(2, Order::Descending),
		live_at(Duration::from_secs(10), 7, Order::Descending),
	];
	let session = SinkSession::new(Log::default()).with_groups().with_unacked_fin();
	let (mut run, mut writer, _) = lite07_policy_run(session, &routed.copy, &ranges);
	run.track = routed
		.logical
		.consume()
		.subscribe(Bounds::new(&ranges, None).groups())
		.await
		.unwrap();
	write_group(&mut routed.copy, 0, 0);
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	assert_eq!(run.children.iter().next().unwrap().policy.priority, 7);

	routed.copy.report_oldest(Some(crate::track::Oldest {
		group: 5,
		through: None,
	}));
	while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
	assert_eq!(
		run.children.iter().next().unwrap().policy.priority,
		2,
		"the join placed past the group leaves it to the history range"
	);
}

/// [`lite07_a_placed_join_reranks_in_flight_history_without_an_edit`] with an older group
/// waiting for stream credit behind the one in flight, as backpressure leaves it: both fall to
/// the history range's priority, whose oldest-first order puts the waiting group ahead, so it
/// takes the stream's place rather than waiting behind the join's stale urgent rank.
#[kio::test]
async fn lite07_a_placed_join_reranks_a_group_waiting_for_credit() {
	let mut track = track_producer("test");
	track.received();
	track.anchored();
	track.await_edge();
	let gate = kio::Producer::new(true);
	let session = (SinkSession::new(Log::default()).with_groups()).with_open_uni_gate(gate.consume());
	let log = session.log.clone();
	let ranges = [
		history_at(2, Order::Ascending),
		live_at(Duration::from_secs(10), 7, Order::Descending),
	];
	let (mut run, mut writer, _) = lite07_policy_run(session, &track, &ranges);
	let woken = Arc::new(Woken::default());
	let waiter = kio::Waiter::new(std::task::Waker::from(woken.clone()));
	// Left open, so its stream keeps serving.
	let mut newer = track.create_empty(group::Info { start: 1 }).unwrap();
	newer
		.write_frame(Frame::new(Timestamp::from_millis(1).unwrap(), b"x".as_slice()))
		.unwrap();
	while run.poll_step(&mut writer, &waiter).is_ready() {}
	assert_eq!(run.children.iter().next().unwrap().policy.priority, 7);

	*gate.write().ok().unwrap() = false;
	write_group(&mut track, 0, 0);
	while run.poll_step(&mut writer, &waiter).is_ready() {}
	let opening = run.opening.as_ref().expect("group 0 waits for credit");
	assert_eq!((opening.key, opening.policy.priority), (0, 7));
	assert!(
		matches!(run.stuck(), Admit::Above(_)),
		"newest first, group 0 ranks below the stream in flight"
	);
	assert!(log.resets().is_empty());

	woken.0.store(false, Ordering::Relaxed);
	track.report_oldest(Some(crate::track::Oldest {
		group: 5,
		through: None,
	}));
	assert!(woken.0.load(Ordering::Relaxed), "the placement wakes the run");
	while run.poll_step(&mut writer, &waiter).is_ready() {}
	assert_eq!(
		log.joins(),
		[(0, 0), (0, 1)],
		"the stream in flight moves to the history range's group"
	);
	let opening = run.opening.as_ref().expect("group 0 still waits for credit");
	assert_eq!(
		(opening.key, opening.policy.priority),
		(0, 2),
		"the waiting group falls to the history range too"
	);
	assert_eq!(
		log.resets().len(),
		1,
		"oldest first, the waiting group now outranks the stream in flight and takes its place"
	);
	drop(newer);
}

/// A JS reader loses a Rust Group Stream during its first frame, then finishes on a route or flight.
#[kio::test]
#[ignore = "requires Bun; run by just test interop"]
async fn lite07_frame_resume_interop() {
	let log = Log::default();
	let subscription = lite07_subscription(SinkSession::new(log.clone()));
	let track = track::Producer::new(
		Arc::new(broadcast::Info::default()),
		"test",
		crate::track::Info::timed(),
	);
	let mut group = track.create_empty(group::Info { start: 0 }).unwrap();
	let payload = crate::frame::pattern(0, crate::frame::SEGMENT + 17);
	group
		.write_frame(Frame::new(Timestamp::from_millis(0).unwrap(), payload.clone()))
		.unwrap();
	group
		.write_frame(Frame::new(Timestamp::from_millis(1).unwrap(), b"tail".as_slice()))
		.unwrap();
	group.finish_at(2).unwrap();
	let handle = subscription.priority.insert(Priority::new(0, 0, 0));
	subscription
		.serve_group(0, 0, handle, track.consume().peek_group(0).unwrap())
		.await
		.unwrap();
	let (bytes, fin) = first_stream(&log);
	assert!(fin);
	let read = crate::test_interop::bun_with_bytes("frame-resume", serde_json::json!(payload.len()), &bytes);
	assert_eq!(read.len(), payload.len() * 2);
	for frame in read.chunks_exact(payload.len()) {
		assert!(frame == payload);
	}
}

/// A subscription whose track never accounts for the starts between its groups ends with a
/// retryable error past the reader's limit, on served groups and, while a group waits for stream
/// credit and no group is read, on the drops it forwards alone.
#[kio::test]
async fn unnamed_gaps_past_the_limit_end_the_subscription() {
	let limit = crate::ledger::MAX_RUNS as u64;
	for credit in [true, false] {
		let gate = kio::Producer::new(credit);
		let track = track_producer("test");
		track.received();
		track.proven();
		let subscriber = track.subscribe(track::Subscription::default().with_max(None));
		let (mut run, mut writer, _) = lite07_run(SinkSession::gated_open_uni(gate.consume()), subscriber);
		let mut ended = None;
		for n in 0..2 * limit {
			let key = 2 * n;
			match credit || n == 0 {
				true => {
					let frame = Frame::new(Timestamp::from_millis(key).unwrap(), b"x".as_slice());
					track.create_group(frame).unwrap().finish_at(key + 1).unwrap();
				}
				false => track.drop_groups(key..key + 1),
			}
			ended = loop {
				match run.poll_step(&mut writer, &kio::Waiter::noop()) {
					Poll::Ready(Ok(ControlFlow::Continue(()))) => kio::clock::sim::yield_now().await,
					Poll::Ready(Ok(ControlFlow::Break(()))) => panic!("credit={credit}: ended cleanly"),
					Poll::Ready(Err(err)) => break Some((n, err)),
					Poll::Pending => break None,
				}
			};
			if ended.is_some() {
				break;
			}
		}
		let (n, err) = ended.unwrap_or_else(|| panic!("credit={credit}: the subscription never ended"));
		assert!(err.transient(), "credit={credit}: {err}");
		assert!(n >= limit, "credit={credit}: ended after {n} groups");
	}
}

/// A finished track that could not recover the history a subscription is owed fails it, but only
/// once the group still being sent has gone out whole.
#[kio::test]
async fn lite07_lost_history_ends_a_subscription_once_its_groups_drain() {
	let mut track = track_producer("test");
	track.received();
	let requests = track.requests();
	track.start_resolved(2).unwrap();
	write_group(&mut track, 2, 2);
	let gate = kio::Producer::new(false);
	let session = SinkSession::gated_uni(gate.consume());
	let sent = session.log.clone();
	let range = track::Range::groups(0..);
	let subscriber = track.subscribe(track::Subscription::default().with_ranges([range]));
	let (mut run, mut writer, _) = lite07_run(session, subscriber);
	asked(&mut run, &[range]);
	settle_run(&mut run, &mut writer).await;
	let Poll::Ready(Ok(Some(fill))) = requests.poll_requested_fill(&kio::Waiter::noop()) else {
		panic!("the history is asked for");
	};
	track.finish_at(track::Position::group(3)).unwrap();
	fill.refuse_groups(0..2, Error::Stream(crate::StreamError::Internal));

	let end = {
		let mut serving = std::pin::pin!(kio::wait(|waiter| run.poll(&mut writer, waiter)));
		for _ in 0..10 {
			assert!(
				futures_util::poll!(serving.as_mut()).is_pending(),
				"the group in flight was cut"
			);
			kio::clock::sim::yield_now().await;
		}
		*gate.write().ok().expect("credit is live") = true;
		serving.await
	};
	assert!(
		matches!(end, Err(Error::Stream(crate::StreamError::Internal))),
		"{end:?}"
	);
	assert_eq!(group_headers(&sent, Version::Lite07), [2]);
	assert_eq!(sent.resets(), Vec::<u32>::new());
}

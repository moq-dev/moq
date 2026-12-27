use super::*;
use crate::Timescale;
use crate::clock::Instant;
use crate::coding::{Decode, Encode};
use crate::frame::Frame;
use crate::lite::test_transport::SinkSession;
use crate::model::ProduceTest;
use futures_util::FutureExt;

/// A metadata group dropped while its ingest waits to admit a header still finds the
/// GROUP_END buffered behind it: no payload follows that header, so the drain skips none.
#[test]
fn a_paused_metadata_frame_drains_to_its_group_end() {
	/// The rest of the stream in one read, then its FIN.
	struct Once(Option<bytes::Bytes>);
	impl crate::transport::poll::Chunks for Once {
		type Error = Error;
		fn poll_read_chunk(&mut self, _: &kio::Waiter, _: usize) -> Poll<Result<Option<bytes::Bytes>, Self::Error>> {
			Poll::Ready(Ok(self.0.take()))
		}
		fn stop(&mut self, _: u32) {}
	}

	let version = Version::Lite07;
	let info = crate::track::Info::default();
	// Untimed headers each declaring 4 MiB, more than the whole stream holds, so skipping one
	// header's declared size would swallow the GROUP_END. More headers than the pace window
	// holds, then a GROUP_END and the FIN.
	let headers = 400_000;
	let mut header = Vec::new();
	crate::coding::Encoder::new(&mut header, version.into())
		.varint((4 << 20) + 1)
		.unwrap();
	let mut stream = header.repeat(headers);
	stream.extend_from_slice(&[0, 0]);
	let mut reader = crate::coding::Reader::new(
		crate::transport::poll::Buffered::new(Once(Some(bytes::Bytes::from(stream)))),
		version,
	);
	let track = crate::track::Producer::new_meta(Arc::new(crate::broadcast::Info::default()), "test", info.clone());
	let producer = track.create_empty(crate::group::Info { start: 0 }).unwrap();
	let _idle = producer.consume();
	let mut group = crate::recv::Group::new(producer);
	let mut ingest = FrameIngest::new(
		lite::Framing::new(&info, version),
		false,
		0,
		lite::Clock::new(version, 0, 0),
	);
	let waiter = kio::Waiter::noop();
	let mut written = 0;
	loop {
		let polled = ingest.poll(&mut reader, &mut group, &waiter);
		assert!(polled.is_pending(), "{polled:?}");
		if group.frame_count() == written {
			break;
		}
		written = group.frame_count();
	}
	assert!(matches!(ingest.phase, IngestPhase::Admit { .. }), "paused to admit");
	assert!(
		ingest.try_drain_end(&mut reader, false, true).is_some(),
		"the GROUP_END was lost"
	);
}

/// A burst's answers naming the same largest position keep it ended if any says so, in
/// either order: a later one from a copy yet to see the end can't reopen the group.
#[test]
fn newer_keeps_an_ended_largest() {
	let at = |ended| {
		lite::Edge::Largest(lite::Largest {
			position: Position { group: 5, frame: 3 },
			ended,
		})
	};
	assert_eq!(newer(at(true), at(false)), at(true));
	assert_eq!(newer(at(false), at(true)), at(true));
	assert_eq!(newer(at(false), at(false)), at(false));
}

/// The answer to a SUBSCRIBE's one range starting at group 0: on lite-07, `largest` says
/// where the track is, or that it has no group yet.
fn start_answer(version: Version, largest: Option<lite::Largest>) -> lite::SubscribeStart {
	let largest = match largest {
		_ if !version.has_ranges() => lite::Edge::Unknown,
		Some(largest) => lite::Edge::Largest(largest),
		None => lite::Edge::Empty,
	};
	lite::SubscribeStart {
		id: 0,
		start: Some(0),
		largest,
	}
}

const VERSION: Version = Version::Lite05;

/// A pre-lite-05 relay's track, untimed, with a fetch of `key` queued on it.
fn feed_fetch(key: u64) -> (track::Producer, kio::Pending<track::Fetching>, track::FillGroups) {
	let info = track::Info::default().with_timescale(None).with_max_age(None);
	let track = track::Producer::new(std::sync::Arc::new(crate::broadcast::Info::default()), "video", info);
	// The relay's copy of the upstream feed, whose groups may land out of order.
	track.received();
	let dynamic = track.requests();
	let fetching = track.consume().fetch_group(key, None);
	let req = dynamic
		.requested_fill()
		.now_or_never()
		.expect("queued")
		.unwrap()
		.expect("a live track");
	(track, fetching, req)
}

/// A live feed whose ledger is `tail`.
async fn feed_sub(tail: &kio::Producer<Tail>) -> Sub {
	let session = crate::lite::test_transport::ScriptedSession::new(Vec::new());
	Sub::Active(SubStream {
		answers: Default::default(),
		order: crate::track::Order::Descending,
		stream: Stream::open(&crate::driver::Transport::new(session.clone()), Version::Lite04)
			.await
			.unwrap()
			.into(),
		id: 0,
		max_delay: Some(Duration::ZERO),
		drop_budget: None,
		stale_cap: None,
		start: None,
		priority: 0,
		requested: None,
		requested_cap: None,
		reopened: false,
		live: lite::LiveRanges::new(Version::Lite04, &[lite::Range::OPEN]),
		demand: Some(Subscription::default()),
		fill_ids: Default::default(),
		probe_ids: Default::default(),
		fill_groups: Default::default(),
		tail: tail.clone(),
		started: None,
		went_live: false,
		finishing: None,
		parked: false,
		starts: Default::default(),
		join_budgets: Default::default(),
		asked: Default::default(),
		withdrawn: Default::default(),
		doubts: Default::default(),
		declared: None,
		end: None,
		wanted: None,
		held: None,
		fed_dirty: true,
		unanswered: None,
		_working: crate::session::Work::default().start(),
	})
}

/// A group arriving at the relay as its header lands: cached, then accounted for.
fn arrive(track: &track::Producer, tail: &kio::Producer<Tail>, key: u64, now: crate::clock::Instant) {
	let mut group = track.create_empty(group::Info { start: key }).unwrap();
	group
		.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), &b"x"[..]))
		.unwrap();
	group.finish().unwrap();
	let Ok(mut ledger) = tail.write() else {
		panic!("ledger closed")
	};
	ledger.account(key..key + 1, now);
}

/// A fetch held for a pre-lite-05 feed is released once its caller gives up, rather
/// than waiting, track handle and all, for a group the feed may never reach.
#[kio::test]
async fn an_abandoned_feed_fetch_is_released() {
	let start = crate::clock::Instant::now();
	let clock = crate::clock::Deadlines::new(start);
	let tail = kio::Producer::new(Tail::default());
	let sub = feed_sub(&tail).await;
	let (track, fetching, req) = feed_fetch(100);

	let mut fetches = FeedFetches::new(&clock);
	fetches.push(req, &track.consume());
	fetches.poll(&sub, start, &kio::Waiter::noop());
	assert_eq!(fetches.held.len(), 1, "held while its caller waits");

	drop(fetching);
	fetches.poll(&sub, start, &kio::Waiter::noop());
	assert!(fetches.held.is_empty(), "released once abandoned");
}

/// Two fills owing the same group from different frames, as readers of one evicted
/// group at different positions ask, are both held until the feed settles it.
#[kio::test]
async fn feed_fetches_of_one_group_from_different_frames_are_both_held() {
	let start = crate::clock::Instant::now();
	let clock = crate::clock::Deadlines::new(start);
	let tail = kio::Producer::new(Tail::default());
	let sub = feed_sub(&tail).await;
	let (track, _whole, first) = feed_fetch(100);
	let dynamic = track.requests();
	let _partial = track.consume().fetch_group(
		100,
		group::Fetch {
			frame_start: 1,
			..Default::default()
		},
	);
	let second = dynamic
		.requested_fill()
		.now_or_never()
		.expect("queued")
		.unwrap()
		.expect("a live track");

	let mut fetches = FeedFetches::new(&clock);
	fetches.push(first, &track.consume());
	fetches.push(second, &track.consume());
	fetches.poll(&sub, start, &kio::Waiter::noop());
	assert_eq!(fetches.held[&100].len(), 2, "each fill waits on group 100");

	arrive(&track, &tail, 100, start);
	fetches.poll(&sub, start, &kio::Waiter::noop());
	assert!(fetches.held.is_empty(), "the group landing settles both");
}

/// A bounded feed goes live at its answer alone only when its resolved ranges stop short
/// of Largest. One that serves Largest waits for it, so a finite read judges an old
/// cached group against that edge rather than against itself.
#[kio::test]
async fn a_bounded_feed_goes_live_ahead_only_without_largest() {
	let tail = kio::Producer::new(Tail::default());
	let Sub::Active(mut active) = feed_sub(&tail).await else {
		unreachable!("feed_sub is active")
	};
	let largest = Some(Position::group(10));
	let live = |ranges: &[lite::Range]| lite::LiveRanges::new(Version::Lite07, ranges);
	active.live = live(&[lite::Range::span(Some(0), 0, Some(10), None)]);
	active.started = Some(Some(0));
	active.starts = [(0, Some(0))].into();
	assert_eq!(active.never_serves(largest), None, "group 10 is in 0..11");

	active.live = live(&[lite::Range::span(Some(0), 0, Some(3), None)]);
	assert_eq!(active.never_serves(largest), largest, "0..4 never reaches group 10");

	let later = lite::Range::span(Some(10), 0, Some(12), None);
	active.live = live(&[lite::Range::span(Some(0), 0, Some(3), None), later]);
	active.starts = [(0, Some(0)), (1, Some(10))].into();
	assert_eq!(active.never_serves(largest), None, "a later range serves it");
	active.starts.insert(1, None);
	assert_eq!(active.never_serves(largest), largest, "that range served nothing");
	active.starts.remove(&1);
	assert_eq!(
		active.never_serves(largest),
		largest,
		"an unanswered range is not waited on"
	);

	let open = lite::Range { end: None, ..later };
	active.live = live(&[lite::Range::span(Some(0), 0, Some(3), None), open]);
	assert_eq!(active.never_serves(largest), None, "an open feed reaches it");
	assert_eq!(active.never_serves(None), None, "nothing to go live at");
}

/// A demand range added once the live feed started leaves its declared start standing while
/// unanswered when it can't start below it: from a time at or past it, or at the latest
/// group. Only one that may start lower makes the start pending again.
#[kio::test]
async fn a_range_added_past_the_feed_start_keeps_it_declared() {
	let tail = kio::Producer::new(Tail::default());
	let Sub::Active(mut active) = feed_sub(&tail).await else {
		unreachable!("feed_sub is active")
	};
	let first = lite::Range::span(Some(10), 0, None, None);
	active.live = lite::LiveRanges::new(Version::Lite07, &[first]);
	active.starts = [(0, Some(10))].into();
	active.started = Some(Some(10));
	active.start = Some(10);
	assert_eq!(active.feed_start(), Some((Some(10), false)));

	let latest = lite::Range {
		start: Some(lite::Anchor::live(Some(Duration::ZERO))),
		end: None,
		..lite::Range::OPEN
	};
	for added in [lite::Range::span(Some(20), 0, None, None), latest] {
		active.live = lite::LiveRanges::new(Version::Lite07, &[first, added]);
		assert_eq!(active.feed_start(), Some((Some(10), false)), "{added:?}");
	}

	active.live = lite::LiveRanges::new(Version::Lite07, &[first, lite::Range::span(Some(5), 0, None, None)]);
	active.start = Some(5);
	assert_eq!(
		active.feed_start(),
		Some((Some(5), true)),
		"a range from 5 may start below 10"
	);
}

/// A lite-07 range answered with no group to deliver lands none of its groups, so the copy's
/// ordered reads hold no later group back for its time, within the budget it was asked
/// under. Only one whose end takes in its time says so: one ending before it may still have
/// skipped the group containing it. A time inside it is no time it was asked from.
#[kio::test]
async fn an_empty_answer_releases_only_a_range_reaching_its_time() {
	let tail = kio::Producer::new(Tail::default());
	let Sub::Active(mut active) = feed_sub(&tail).await else {
		unreachable!("feed_sub is active")
	};
	// Times 10 through 20, time 30 ending at group 25, below it, and time 66 onward.
	active.live = lite::LiveRanges::new(
		Version::Lite07,
		&[
			lite::Range {
				start: Some(lite::Anchor::Time(10)),
				end: Some(lite::Anchor::Time(20)),
				..lite::Range::OPEN
			},
			lite::Range {
				start: Some(lite::Anchor::Time(30)),
				end: Some(lite::Anchor::Time(24)),
				..lite::Range::OPEN
			},
			lite::Range {
				start: Some(lite::Anchor::Time(66)),
				end: None,
				..lite::Range::OPEN
			},
		],
	);
	active.starts = [(0, None), (1, None), (2, Some(66))].into();
	let info = track::Info::default().with_timescale(None).with_max_age(None);
	let serving = track::Producer::new(Arc::new(crate::broadcast::Info::default()), "video", info);
	serving.received();
	serving.anchored();
	serving
		.create_empty(group::Info { start: 66 })
		.unwrap()
		.finish()
		.unwrap();
	active.report_starts(&serving);

	let read = |time: u64| {
		let mut ordered = serving
			.subscribe(
				track::Subscription::default()
					.with_ranges([track::Range {
						start: crate::track::Start::Time(time),
						end: None,
						..Default::default()
					}])
					.with_max(None),
			)
			.ordered();
		match ordered.next_item().now_or_never() {
			Some(Ok(Some(track::Item::Group(group)))) => Some(group.start),
			None => None,
			Some(res) => panic!("not a group: {:?}", res.map(|item| item.is_some())),
		}
	};
	assert_eq!(read(10), Some(66), "its range reached 20, past it");
	assert_eq!(read(15), None, "inside that range");
	assert_eq!(read(30), None, "its range ended before it");
}

/// An open range answered with no group to deliver takes in every group past its time, so
/// its answer places a reader there as a bounded range's does. Unrecorded, the reader would
/// wait for good on a group held past it, and no probe asks for its time while a demand
/// range starts there.
#[kio::test]
async fn an_open_range_answered_empty_places_its_time() {
	let tail = kio::Producer::new(Tail::default());
	let Sub::Active(mut active) = feed_sub(&tail).await else {
		unreachable!("feed_sub is active")
	};
	active.live = lite::LiveRanges::new(
		Version::Lite07,
		&[lite::Range {
			start: Some(lite::Anchor::Time(40)),
			end: None,
			..lite::Range::OPEN
		}],
	);
	active.starts = [(0, None)].into();
	let info = track::Info::default().with_timescale(None).with_max_age(None);
	let serving = track::Producer::new(Arc::new(crate::broadcast::Info::default()), "video", info);
	serving.received();
	serving.anchored();
	serving
		.create_empty(group::Info { start: 66 })
		.unwrap()
		.finish()
		.unwrap();
	active.report_starts(&serving);

	let mut ordered = serving
		.subscribe(
			track::Subscription::default()
				.with_ranges([track::Range {
					start: crate::track::Start::Time(40),
					end: None,
					..Default::default()
				}])
				.with_max(None),
		)
		.ordered();
	let read = match ordered.next_item().now_or_never() {
		Some(Ok(Some(track::Item::Group(group)))) => Some(group.start),
		None => None,
		Some(res) => panic!("not a group: {:?}", res.map(|item| item.is_some())),
	};
	assert_eq!(read, Some(66), "no group at or before time 40 is left");
}

/// An unanswered time range feeds only groups at or after its requested time.
#[kio::test]
async fn an_unplaced_time_does_not_feed_older_groups() {
	let tail = kio::Producer::new(Tail::default());
	let Sub::Active(mut active) = feed_sub(&tail).await else {
		unreachable!("feed_sub is active")
	};
	active.live = lite::LiveRanges::new(
		Version::Lite07,
		&[lite::Range {
			start: Some(lite::Anchor::Time(10)),
			end: None,
			..lite::Range::OPEN
		}],
	);
	assert!(!active.fed().covers(9));
	assert!(active.fed().covers(10));
}

/// A time range or live join the publisher has yet to place waits on nothing of its own once
/// another of the demand's is answered, whichever was asked first, or one asked after it was, even if
/// retired since: a bounded read of what the copy holds goes on without it, and the route still owes
/// what it may deliver. Beside only an older answer to a range retired since, or any to a fill or a
/// probe, it is all that feeds the copy, so a read of history waits for it rather than ask a fill.
#[kio::test]
async fn an_unplaced_range_holds_back_reads_only_alone() {
	let live = lite::Range {
		start: Some(lite::Anchor::live(Some(Duration::ZERO))),
		end: None,
		..lite::Range::OPEN
	};
	let time = lite::Range {
		start: Some(lite::Anchor::Time(0)),
		end: Some(lite::Anchor::Time(2)),
		..lite::Range::OPEN
	};
	let placed = lite::Range {
		start: Some(lite::Anchor::Absolute(Position::group(20))),
		end: Some(lite::Anchor::Absolute(Position::group(21))),
		..lite::Range::OPEN
	};
	for joins in [live, time] {
		let answered = if joins == live { time } else { live };
		// A group only the range that joins may deliver.
		let key = if joins == live { 5 } else { 1 };
		// What is asked before the edit, whose first range is answered, then after it with how
		// many probes and fills, and whether the range that joins is withheld.
		let cases = [
			("beside the demand", vec![answered], vec![answered, joins], (0, 0), true),
			("asked first", vec![joins, placed], vec![joins, placed], (0, 0), true),
			(
				"passed by one since retired",
				vec![joins, placed],
				vec![joins],
				(0, 0),
				true,
			),
			("replacing it", vec![answered], vec![joins], (0, 0), false),
			("beside a fill", vec![placed], vec![joins, placed], (0, 1), false),
			("beside a probe", vec![placed], vec![joins, placed], (1, 0), false),
			(
				"passed by a fill",
				vec![joins, placed],
				vec![joins, placed],
				(0, 1),
				false,
			),
			(
				"passed by a probe",
				vec![joins, placed],
				vec![joins, placed],
				(1, 0),
				false,
			),
		];
		for (label, before, after, extra, withheld) in cases {
			let label = format!("{joins:?} {label}");
			let tail = kio::Producer::new(Tail::default());
			let Sub::Active(mut active) = feed_sub(&tail).await else {
				unreachable!("feed_sub is active")
			};
			active.live = lite::LiveRanges::new(Version::Lite07, &before);
			let answers = u64::from(before[0] == joins);
			// The answered range was asked for what it still is.
			match extra {
				(0, 0) => {}
				(_, 0) => _ = active.probe_ids.insert(answers),
				_ => _ = active.fill_ids.insert(answers),
			}
			let start = if before[answers as usize] == time { 0 } else { 20 };
			active.started = Some(Some(start));
			active.starts = [(answers, Some(start))].into();
			active.edit(&after, extra).unwrap();

			let mut serving = track::Producer::new(
				Arc::new(crate::broadcast::Info::default()),
				"video",
				track::Info::default()
					.with_timescale(Timescale::MILLI)
					.with_max_age(None),
			);
			serving.received();
			serving.anchored();
			serving.proven();
			for key in [0, 20] {
				serving
					.create_empty(group::Info { start: key })
					.unwrap()
					.finish()
					.unwrap();
			}
			let requests = serving.requests();
			active.declare(&mut serving);
			serving.set_fed_beside(active.fed(), active.unplaced());
			assert_eq!(
				active.fed().covers(key),
				!withheld,
				"{label}: a read waits for the feed"
			);
			assert_eq!(active.unplaced().contains(&key), withheld, "{label}: the route owes it");

			let waiter = kio::Waiter::noop();
			let bounded = track::Subscription::default().with_range(0..1).with_max(None);
			let mut reader = serving.subscribe(bounded);
			let held = reader.poll_recv_group(&waiter);
			assert!(
				matches!(held, Poll::Ready(Ok(Some(group))) if group.start == 0),
				"{label}: a held group is read"
			);
			// A fetch off the wire waits for the feed only where it reaches.
			let mut fetch = serving.subscribe(track::Subscription {
				session: true,
				placed: [(0, key)].into(),
				..track::Subscription::default().with_ranges([track::Range {
					start: track::Start::Time(key),
					end: Some(key),
					..Default::default()
				}])
			});
			assert!(fetch.poll_recv_group(&waiter).is_pending());
			let filled = requests.poll_requested_fill(&waiter).is_ready();
			assert_eq!(filled, withheld, "{label}: a fill is asked");
		}
	}
}

/// An unanswered joined range starts at its resumed group, so it cannot hold back older
/// bounded reads while the publisher waits to answer it.
#[kio::test]
async fn an_unanswered_join_does_not_feed_older_groups() {
	let tail = kio::Producer::new(Tail::default());
	let Sub::Active(mut active) = feed_sub(&tail).await else {
		unreachable!("feed_sub is active")
	};
	active.live = lite::LiveRanges::new(
		Version::Lite07,
		&[lite::Range {
			start: Some(lite::Anchor::Joined {
				at: track::Position { group: 10, frame: 0 },
				max: None,
			}),
			..lite::Range::OPEN
		}],
	);
	assert!(!active.fed().covers(9));
	assert!(active.fed().covers(10));
}

/// A placed join starts no lower than its position, whatever max age it asks, so its answer
/// never places a reader from that time: a group before it may still contain the time.
#[kio::test]
async fn a_placed_join_answers_for_no_history() {
	for max in [Some(Duration::ZERO), None] {
		let tail = kio::Producer::new(Tail::default());
		let Sub::Active(mut active) = feed_sub(&tail).await else {
			unreachable!("feed_sub is active")
		};
		active.live = lite::LiveRanges::new(
			Version::Lite07,
			&[lite::Range {
				start: Some(lite::Anchor::Joined {
					at: track::Position { group: 10, frame: 0 },
					max,
				}),
				end: None,
				..lite::Range::OPEN
			}],
		);
		active.starts = [(0, Some(20))].into();
		let info = track::Info::default().with_timescale(None).with_max_age(None);
		let serving = track::Producer::new(Arc::new(crate::broadcast::Info::default()), "video", info);
		serving.received();
		serving.anchored();
		serving
			.create_empty(group::Info { start: 20 })
			.unwrap()
			.finish()
			.unwrap();
		active.report_starts(&serving);

		let mut ordered = serving
			.subscribe(
				track::Subscription::default()
					.with_ranges([track::Range {
						start: crate::track::Start::Time(10),
						end: None,
						..Default::default()
					}])
					.with_max(None),
			)
			.ordered();
		let read = match ordered.next_item().now_or_never() {
			Some(Ok(Some(track::Item::Group(group)))) => Some(group.start),
			None => None,
			Some(res) => panic!("not a group: {:?}", res.map(|item| item.is_some())),
		};
		assert_eq!(read, None, "max {max:?}");
	}
}

/// QUIC does not order streams, so group 2's header can reach the relay before group 1's.
/// A fetch held for group 1 keeps waiting through the grace and is served when it lands.
#[kio::test]
async fn a_feed_fetch_waits_out_a_reordered_group() {
	let start = crate::clock::Instant::now();
	let clock = crate::clock::Deadlines::new(start);
	let tail = kio::Producer::new(Tail::default());
	let sub = feed_sub(&tail).await;
	let (track, fetching, req) = feed_fetch(1);
	arrive(&track, &tail, 0, start);

	let mut fetches = FeedFetches::new(&clock);
	fetches.push(req, &track.consume());
	arrive(&track, &tail, 2, start);
	let late = start.saturating_add(crate::tail::GRACE / 2);
	fetches.poll(&sub, late, &kio::Waiter::noop());
	assert_eq!(fetches.held.len(), 1, "group 2 alone does not give up on group 1");
	assert_eq!(fetches.fold.deadline(), Some(start.saturating_add(crate::tail::GRACE)));

	arrive(&track, &tail, 1, late);
	fetches.poll(&sub, late, &kio::Waiter::noop());
	assert!(fetches.held.is_empty());
	let group = fetching
		.now_or_never()
		.expect("answered")
		.expect("served from the feed");
	assert_eq!(group.start, 1);
}

/// A group still missing a grace after a later one arrived is a miss, not a hold.
#[kio::test]
async fn a_feed_fetch_misses_once_the_ledger_gives_up() {
	let start = crate::clock::Instant::now();
	let clock = crate::clock::Deadlines::new(start);
	let tail = kio::Producer::new(Tail::default());
	let sub = feed_sub(&tail).await;
	let (track, fetching, req) = feed_fetch(1);
	arrive(&track, &tail, 0, start);
	arrive(&track, &tail, 2, start);

	let mut fetches = FeedFetches::new(&clock);
	fetches.push(req, &track.consume());
	fetches.poll(&sub, start.saturating_add(crate::tail::GRACE), &kio::Waiter::noop());
	assert!(fetches.held.is_empty());
	assert!(matches!(
		fetching.now_or_never(),
		Some(Err(Error::Stream(crate::StreamError::NotFound)))
	));
}

/// A floor lowered by an update, or a fresh SUBSCRIBE starting below earlier arrivals,
/// asks for groups only now, so a fetch held for one waits out a fresh grace rather than
/// the age of the gap below those arrivals.
#[kio::test]
async fn a_lowered_floor_restarts_a_held_fetch_gap() {
	for update in [true, false] {
		let h = Harness::new(Version::Lite04);
		let (mut track, fetching, req) = feed_fetch(3);
		for key in [5, 6] {
			let mut group = track.create_empty(group::Info { start: key }).unwrap();
			group
				.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), &b"x"[..]))
				.unwrap();
			group.finish().unwrap();
		}
		kio::clock::sleep(crate::tail::GRACE * 2).await;

		let lowered = Some(Subscription::default().with_range(2..));
		// The SUBSCRIBE in force, already answered.
		let floor = if update { 5 } else { 2 };
		let mut sub = Sub::Active(SubStream {
			answers: Default::default(),
			order: crate::track::Order::Descending,
			stream: Stream::open(&crate::driver::Transport::new(h.session.clone()), Version::Lite04)
				.await
				.unwrap()
				.into(),
			id: 0,
			max_delay: Some(Duration::ZERO),
			drop_budget: None,
			stale_cap: None,
			start: Some(floor),
			priority: 0,
			requested: Some(floor),
			requested_cap: None,
			reopened: false,
			live: lite::LiveRanges::new(Version::Lite04, &[lite::Range::span(Some(floor), 0, None, None)]),
			demand: Some(Subscription::default()),
			fill_ids: Default::default(),
			probe_ids: Default::default(),
			fill_groups: Default::default(),
			tail: Default::default(),
			started: None,
			went_live: false,
			finishing: None,
			parked: false,
			starts: Default::default(),
			join_budgets: Default::default(),
			asked: Default::default(),
			withdrawn: Default::default(),
			doubts: Default::default(),
			declared: None,
			end: None,
			wanted: None,
			held: None,
			fed_dirty: true,
			unanswered: None,
			_working: crate::session::Work::default().start(),
		});
		if update {
			h.serve
				.handle_subscription(&mut track, &mut sub, lowered, true)
				.await
				.unwrap();
		} else {
			let begin =
				h.serve
					.begin_subscription(&mut track, &mut Sub::None, lowered, &mut RangeFills::default(), true);
			assert!(matches!(begin, Ok(Begin::Establish(_))));
		}

		let now = crate::clock::Instant::now();
		let clock = crate::clock::Deadlines::new(now);
		let mut fetches = FeedFetches::new(&clock);
		fetches.push(req, &track.consume());
		fetches.poll(&sub, now, &kio::Waiter::noop());
		assert_eq!(
			fetches.held.len(),
			1,
			"group 3 was asked for just now (update: {update})"
		);

		let mut group = track.create_empty(group::Info { start: 3 }).unwrap();
		group
			.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), &b"x"[..]))
			.unwrap();
		group.finish().unwrap();
		fetches.poll(&sub, now, &kio::Waiter::noop());
		let group = fetching
			.now_or_never()
			.expect("answered")
			.expect("served from the feed");
		assert_eq!(group.start, 3);
	}
}

/// Many group fetches on one track share model state, but never share readiness.
fn feed_batch(
	keys: impl IntoIterator<Item = u64>,
) -> (
	track::Producer,
	Vec<kio::Pending<track::Fetching>>,
	Vec<track::FillGroups>,
) {
	let info = track::Info::default().with_timescale(None).with_max_age(None);
	let track = track::Producer::new(Arc::new(crate::broadcast::Info::default()), "video", info);
	// The relay's copy of the upstream feed, whose groups may land out of order.
	track.received();
	let dynamic = track.requests();
	let mut callers = Vec::new();
	let mut requests = Vec::new();
	for key in keys {
		callers.push(track.consume().fetch_group(key, None));
		requests.push(
			dynamic
				.requested_fill()
				.now_or_never()
				.expect("queued")
				.unwrap()
				.expect("a live track"),
		);
	}
	(track, callers, requests)
}

/// A held group readied while the poll drains the ready queue, as its fill's waker fires on
/// another thread, is taken by that poll or wakes its owner: never left queued unseen.
#[kio::test]
async fn a_feed_fetch_readied_during_a_drain_is_not_lost() {
	#[derive(Default)]
	struct Wakes(std::sync::atomic::AtomicUsize);
	impl std::task::Wake for Wakes {
		fn wake(self: Arc<Self>) {
			self.0.fetch_add(1, atomic::Ordering::Relaxed);
		}
	}
	let start = crate::clock::Instant::now();
	let clock = crate::clock::Deadlines::new(start);
	let tail = kio::Producer::new(Tail::default());
	let sub = feed_sub(&tail).await;
	let (track, _callers, requests) = feed_batch([100, 101]);
	let mut fetches = FeedFetches::new(&clock);
	for req in requests {
		fetches.push(req, &track.consume());
	}
	let wakes = Arc::new(Wakes::default());
	let waiter = kio::Waiter::new(std::task::Waker::from(wakes.clone()));
	fetches.poll(&sub, start, &waiter);
	assert_eq!(fetches.held.len(), 2, "both held while their callers wait");

	// Group 100 is readied, and group 101's waker fires just as the drain takes it: parked on
	// the queue, it runs once the drain releases the lock.
	fetches.ready.lock().insert(100);
	let racing = kio::Waiter::new(std::task::Waker::from(Arc::new(FetchWake {
		key: 101,
		ready: fetches.ready.clone(),
	})));
	let _ = fetches.ready.poll(&racing, |_| Poll::<()>::Pending);
	wakes.0.store(0, atomic::Ordering::Relaxed);
	fetches.poll(&sub, start, &waiter);
	let queued = !fetches.ready.read().is_empty();
	assert!(
		!queued || wakes.0.load(atomic::Ordering::Relaxed) > 0,
		"group 101 sits readied with nothing to poll it"
	);
}

#[kio::test]
async fn an_abandoned_feed_fetch_wakes_its_owner_without_an_arrival() {
	#[derive(Default)]
	struct Wakes(std::sync::atomic::AtomicUsize);
	impl std::task::Wake for Wakes {
		fn wake(self: Arc<Self>) {
			self.0.fetch_add(1, atomic::Ordering::Relaxed);
		}
	}
	let start = crate::clock::Instant::now();
	let clock = crate::clock::Deadlines::new(start);
	let tail = kio::Producer::new(Tail::default());
	let sub = feed_sub(&tail).await;
	let (track, caller, req) = feed_fetch(100);
	let wakes = Arc::new(Wakes::default());
	let waiter = kio::Waiter::new(std::task::Waker::from(wakes.clone()));
	let mut fetches = FeedFetches::new(&clock);
	fetches.push(req, &track.consume());
	fetches.poll(&sub, start, &waiter);
	wakes.0.store(0, atomic::Ordering::Relaxed);
	drop(caller);
	assert!(
		wakes.0.load(atomic::Ordering::Relaxed) > 0,
		"cancellation wakes the ready queue's owner"
	);
	fetches.poll(&sub, start, &waiter);
	assert!(fetches.held.is_empty());
	arrive(&track, &tail, 200, start);
	fetches.poll(&sub, start.saturating_add(crate::tail::GRACE), &waiter);
	wakes.0.store(0, atomic::Ordering::Relaxed);
	fetches.poll(&sub, start.saturating_add(crate::tail::GRACE), &waiter);
	assert_eq!(
		wakes.0.load(atomic::Ordering::Relaxed),
		0,
		"an empty expired gap does not self-wake"
	);
	fetches.poll(&Sub::None, start, &waiter);
	wakes.0.store(0, atomic::Ordering::Relaxed);
	fetches.poll(&Sub::None, start, &waiter);
	assert_eq!(
		wakes.0.load(atomic::Ordering::Relaxed),
		0,
		"an absent feed does not self-wake"
	);
}

#[kio::test]
async fn a_feed_arrival_polls_only_its_group() {
	let start = crate::clock::Instant::now();
	let clock = crate::clock::Deadlines::new(start);
	let tail = kio::Producer::new(Tail::default());
	let sub = feed_sub(&tail).await;
	let mut fetches = FeedFetches::new(&clock);
	let (track, _callers, requests) = feed_batch(0..32);
	for req in requests {
		fetches.push(req, &track.consume());
	}
	let waiter = kio::Waiter::noop();
	fetches.poll(&sub, start, &waiter);
	let polled = fetches.polled;
	arrive(&track, &tail, 16, start);
	fetches.poll(&sub, start, &waiter);
	assert_eq!(fetches.polled - polled, 1, "an arrival touches its group alone");
	assert_eq!(fetches.held.len(), 31);
	assert_eq!(fetches.fold.deadline(), Some(start.saturating_add(crate::tail::GRACE)));
}

#[kio::test]
async fn a_feed_fold_polls_only_its_expired_gap() {
	let start = crate::clock::Instant::now();
	let clock = crate::clock::Deadlines::new(start);
	let tail = kio::Producer::new(Tail::default());
	let sub = feed_sub(&tail).await;
	let (track, _callers, requests) = feed_batch([1, 3, 5, 1000]);
	let mut fetches = FeedFetches::new(&clock);
	for req in requests {
		fetches.push(req, &track.consume());
	}
	arrive(&track, &tail, 0, start);
	arrive(&track, &tail, 2, start);
	kio::clock::sleep(crate::tail::GRACE / 2).await;
	arrive(&track, &tail, 4, start.saturating_add(crate::tail::GRACE / 2));
	let waiter = kio::Waiter::noop();
	fetches.poll(&sub, start, &waiter);
	let polled = fetches.polled;
	fetches.poll(&sub, start.saturating_add(crate::tail::GRACE), &waiter);
	assert_eq!(fetches.polled - polled, 1);
	assert!(!fetches.held.contains_key(&1));
	assert_eq!(fetches.held.len(), 3);
	assert_eq!(
		fetches.fold.deadline(),
		Some(
			start
				.saturating_add(crate::tail::GRACE)
				.saturating_add(crate::tail::GRACE / 2)
		)
	);
}

#[kio::test]
async fn feed_boundaries_poll_only_the_groups_they_exclude() {
	let start = crate::clock::Instant::now();
	let clock = crate::clock::Deadlines::new(start);
	let tail = kio::Producer::new(Tail::default());
	let sub = feed_sub(&tail).await;
	let (mut track, _callers, requests) = feed_batch([1, 3, 5, 1000]);
	let mut fetches = FeedFetches::new(&clock);
	for req in requests {
		fetches.push(req, &track.consume());
	}
	let waiter = kio::Waiter::noop();
	fetches.poll(&sub, start, &waiter);
	let polled = fetches.polled;
	track.start_at(2).unwrap();
	fetches.poll(&sub, start, &waiter);
	assert_eq!(fetches.polled - polled, 1);
	assert!(!fetches.held.contains_key(&1));
	let polled = fetches.polled;
	track.finish_at(Position::group(5)).unwrap();
	fetches.poll(&sub, start, &waiter);
	assert_eq!(fetches.polled - polled, 2);
	assert_eq!(fetches.held.len(), 1);
	assert!(fetches.held.contains_key(&3));
	track.abort(Error::Stream(crate::StreamError::Cancel)).unwrap();
	fetches.poll(&sub, start, &waiter);
	assert!(fetches.held.is_empty(), "closure releases all remaining held groups");
}

#[kio::test]
async fn a_feed_drop_polls_only_the_groups_it_excludes() {
	let start = crate::clock::Instant::now();
	let clock = crate::clock::Deadlines::new(start);
	let tail = kio::Producer::new(Tail::default());
	let sub = feed_sub(&tail).await;
	let (track, mut callers, requests) = feed_batch([1, 3, 5]);
	let mut fetches = FeedFetches::new(&clock);
	for req in requests {
		fetches.push(req, &track.consume());
	}
	let waiter = kio::Waiter::noop();
	fetches.poll(&sub, start, &waiter);
	let polled = fetches.polled;
	track.drop_groups(1..2);
	fetches.poll(&sub, start, &waiter);
	assert_eq!(fetches.polled - polled, 1);
	assert!(!fetches.held.contains_key(&1));
	assert_eq!(fetches.held.len(), 2);
	// The held fetch ends: the group is not found.
	assert!(matches!(
		callers.remove(0).now_or_never(),
		Some(Err(Error::Stream(crate::StreamError::NotFound)))
	));
}

/// A peer that starts its feed far past a reader's floor makes the reader's miss wide.
/// Holding it settles what the feed gave up by run, in one poll, rather than holding or
/// refusing its groups one at a time.
#[kio::test]
async fn a_wide_feed_fill_settles_by_run() {
	const WIDE: u64 = 1 << 40;
	let start = crate::clock::Instant::now();
	let clock = crate::clock::Deadlines::new(start);
	let tail = kio::Producer::new(Tail::default());
	let sub = feed_sub(&tail).await;
	let info = track::Info::default().with_timescale(None).with_max_age(None);
	let mut track = track::Producer::new(Arc::new(crate::broadcast::Info::default()), "video", info);
	let dynamic = track.requests();
	let mut reader = track.subscribe(
		Subscription::default()
			.with_range(0..)
			.with_max(Duration::from_secs(30)),
	);
	track.start_at(WIDE).unwrap();
	arrive(&track, &tail, WIDE, start);
	let waiter = kio::Waiter::noop();
	// Reading judges the reader's misses.
	let _ = reader.poll_recv_group(&waiter);
	let fill = dynamic
		.requested_fill()
		.now_or_never()
		.expect("queued")
		.unwrap()
		.expect("a live track");
	assert_eq!((fill.start().group, fill.end()), (0, WIDE));

	let mut fetches = FeedFetches::new(&clock);
	fetches.push(fill, &track.consume());
	fetches.poll(&sub, start, &waiter);
	assert!(fetches.held.is_empty(), "the feed starts past every group of it");
	assert_eq!(fetches.polled, 1);
	assert!(reader.poll_recv_group(&waiter).is_pending());
	assert!(
		dynamic.requested_fill().now_or_never().is_none(),
		"a refusal is not asked again"
	);
}

/// A held fill costs one entry, shared by every reader that joins it, until the last leaves.
#[kio::test]
async fn held_feed_fills_follow_shared_demand() {
	let start = crate::clock::Instant::now();
	let clock = crate::clock::Deadlines::new(start);
	let tail = kio::Producer::new(Tail::default());
	let sub = feed_sub(&tail).await;
	let (track, mut callers, requests) = feed_batch([1, 2, 3]);
	let dynamic = track.requests();
	let mut fetches = FeedFetches::new(&clock);
	for req in requests {
		fetches.push(req, &track.consume());
	}
	let waiter = kio::Waiter::noop();
	fetches.poll(&sub, start, &waiter);
	assert_eq!(fetches.held.len(), 3, "one entry per fill");
	assert!(callers.iter_mut().all(|caller| caller.now_or_never().is_none()));

	let mut joined: Vec<_> = (1..=3).map(|key| track.consume().fetch_group(key, None)).collect();
	assert!(
		dynamic.requested_fill().now_or_never().is_none(),
		"joins existing fills"
	);
	drop(callers);
	fetches.poll(&sub, start, &waiter);
	assert_eq!(fetches.held.len(), 3, "the joined readers still own the demand");
	assert!(joined.iter_mut().all(|caller| caller.now_or_never().is_none()));

	drop(joined);
	fetches.poll(&sub, start, &waiter);
	assert!(fetches.held.is_empty(), "the last reader leaving releases every fill");
	assert!(fetches.ready.read().is_empty());
	assert_eq!(fetches.fold.deadline(), None);
	assert!(dynamic.requested_fill().now_or_never().is_none());
}

#[kio::test]
async fn a_feed_fetch_can_replace_an_abandoned_attempt_before_polling() {
	let start = crate::clock::Instant::now();
	let clock = crate::clock::Deadlines::new(start);
	let tail = kio::Producer::new(Tail::default());
	let sub = feed_sub(&tail).await;
	let (track, caller, req) = feed_fetch(1);
	let dynamic = track.requests();
	let mut fetches = FeedFetches::new(&clock);
	fetches.push(req, &track.consume());
	fetches.poll(&sub, start, &kio::Waiter::noop());
	drop(caller);
	let next = track.consume().fetch_group(1, None);
	let req = dynamic
		.requested_fill()
		.now_or_never()
		.expect("replacement queued")
		.unwrap()
		.expect("a live track");
	fetches.push(req, &track.consume());
	fetches.poll(&sub, start, &kio::Waiter::noop());
	assert_eq!(fetches.held.len(), 1);
	arrive(&track, &tail, 1, start);
	fetches.poll(&sub, start, &kio::Waiter::noop());
	assert!(next.now_or_never().unwrap().is_ok());
}

/// Sweep held fetches, unrelated tracks, and live arrival runs independently.
#[kio::test]
#[ignore = "release benchmark, run by nightly"]
async fn benchmark_feed_fetch_wakes() {
	const EVENTS: u64 = 128;
	println!("held,tracks,runs,indexed_ns");
	for held in [1, 64, 1024] {
		for (tracks, runs) in [(1, 1), (8, 1), (32, 1), (1, 64), (1, 1024)] {
			let mut samples = Vec::new();
			for _ in 0..5 {
				let start = crate::clock::Instant::now();
				let clock = crate::clock::Deadlines::new(start);
				let waiter = kio::Waiter::noop();
				let mut fixtures = Vec::new();
				for _ in 0..tracks {
					// The sim counts ready polls per task poll to catch spinning loops, so
					// give each track's setup, and the timed loop below, a poll of its own.
					kio::clock::sim::yield_now().await;
					let (track, callers, requests) = feed_batch(1_000_000..1_000_000 + held);
					let tail = kio::Producer::new(Tail::default());
					let sub = feed_sub(&tail).await;
					for key in 0..runs {
						arrive(&track, &tail, key * 2, start);
					}
					let mut fetches = FeedFetches::new(&clock);
					for req in requests {
						fetches.push(req, &track.consume());
					}
					fetches.poll(&sub, start, &waiter);
					fixtures.push((track, callers, tail, sub, fetches));
				}
				let (track, _callers, tail, sub, fetches) = &mut fixtures[0];
				kio::clock::sim::yield_now().await;
				#[expect(
					clippy::disallowed_methods,
					clippy::disallowed_types,
					reason = "the scan cost is real elapsed time"
				)]
				let began = std::time::Instant::now();
				for key in runs * 2..runs * 2 + EVENTS {
					arrive(track, tail, key, start);
					fetches.poll(sub, start, &waiter);
				}
				#[expect(clippy::disallowed_methods, reason = "the scan cost is real elapsed time")]
				samples.push(began.elapsed().as_nanos() / u128::from(EVENTS));
			}
			samples.sort_unstable();
			println!("{held},{tracks},{runs},{}", samples[2]);
		}
	}
}

/// The oldest group the upstream says it holds places every live join, so the copy hears it
/// from any answered live range reaching back, whatever its max age, and from none asking the
/// latest group alone, a bounded history, or nothing answered yet. Mirrors the JS
/// `the oldest group is what a live range reaching back starts at`.
#[kio::test]
async fn the_oldest_group_is_what_a_live_range_reaching_back_starts_at() {
	let tail = kio::Producer::new(Tail::default());
	let Sub::Active(mut active) = feed_sub(&tail).await else {
		unreachable!("feed_sub is active")
	};
	let live = |max| lite::Range {
		start: Some(lite::Anchor::live(max)),
		..lite::Range::OPEN
	};
	let latest = live(Some(Duration::ZERO));
	let wide = live(Some(Duration::from_secs(5)));
	for (ranges, starts, oldest) in [
		(vec![latest], vec![(0, Some(9))], None),
		(
			vec![lite::Range::span(Some(3), 0, None, None)],
			vec![(0, Some(3))],
			None,
		),
		(vec![latest, wide], vec![(0, Some(9))], None),
		(vec![latest, wide], vec![(0, Some(9)), (1, Some(4))], Some(4)),
		(vec![live(None)], vec![(0, Some(2))], Some(2)),
		(vec![lite::Range::OPEN], vec![(0, Some(0))], Some(0)),
		// An open one says nothing until a group lands.
		(vec![wide], vec![(0, None)], None),
	] {
		active.live = lite::LiveRanges::new(Version::Lite07, &ranges);
		active.starts = starts.into_iter().collect();
		let oldest = oldest.map(|group| track::Oldest { group, through: None });
		assert_eq!(active.oldest(), oldest, "{ranges:?} starting at {:?}", active.starts);
	}

	// A bounded range says so of the readers it covers, beside an open one still unanswered.
	let bounded = lite::Range {
		end: Some(lite::Anchor::Time(7)),
		..wide
	};
	active.live = lite::LiveRanges::new(Version::Lite07, &[bounded, wide]);
	// Holding nothing through its end, the oldest group is past it.
	for (start, group) in [(Some(4), 4), (None, 8)] {
		active.starts = [(0, start)].into();
		let through = Some(7);
		assert_eq!(active.oldest(), Some(track::Oldest { group, through }));
	}
	active.starts.insert(1, Some(5));
	let oldest = track::Oldest {
		group: 5,
		through: None,
	};
	assert_eq!(active.oldest(), Some(oldest), "the open one answers every reader");
}

/// A live range asking the latest group alone is never widened in place: the answer it holds
/// names nothing older, so reaching back takes a Range of its own, and the oldest group is
/// unknown until that is answered. One already reaching back is retuned, keeping its answer.
#[kio::test]
async fn a_latest_range_widened_is_asked_afresh() {
	let tail = kio::Producer::new(Tail::default());
	let Sub::Active(mut active) = feed_sub(&tail).await else {
		unreachable!("feed_sub is active")
	};
	let live = |max| lite::Range {
		start: Some(lite::Anchor::live(max)),
		..lite::Range::OPEN
	};
	let latest = live(Some(Duration::ZERO));
	let [narrow, wide] = [1, 5].map(|secs| live(Some(Duration::from_secs(secs))));
	active.live = lite::LiveRanges::new(Version::Lite07, &[latest]);
	active.starts = [(0, Some(9))].into();

	let (edit, changed) = active.edit(&[narrow], (0, 0)).unwrap();
	assert!(changed);
	assert_eq!(
		edit,
		lite::RangeEdit::Edit {
			remove: vec![0],
			add: vec![narrow],
			retune: Vec::new(),
		}
	);
	assert_eq!(active.oldest(), None, "the latest group is not the oldest");

	active.starts.insert(1, Some(4));
	let (edit, changed) = active.edit(&[wide], (0, 0)).unwrap();
	assert!(!changed);
	assert_eq!(
		edit,
		lite::RangeEdit::Edit {
			remove: Vec::new(),
			add: Vec::new(),
			retune: vec![(1, lite::Retune::max(Some(Duration::from_secs(5))))],
		}
	);
	let oldest = track::Oldest {
		group: 4,
		through: None,
	};
	assert_eq!(active.oldest(), Some(oldest), "its answer names every group held");
}

/// The owed groups start at the floor the demand last asked for, which an update can raise
/// after SUBSCRIBE_START answered the SUBSCRIBE, but not lower below that answer: nothing
/// says the publisher read the update before its FIN.
#[kio::test]
#[expect(
	clippy::single_range_in_vec_init,
	reason = "the owed groups are a list of runs, often one"
)]
async fn the_owed_floor_follows_the_demand() {
	let session = crate::lite::test_transport::ScriptedSession::new(Vec::new());
	let stream = Stream::open(&crate::driver::Transport::new(session.clone()), VERSION)
		.await
		.unwrap();
	let mut sub = SubStream {
		answers: Default::default(),
		order: crate::track::Order::Descending,
		stream: stream.into(),
		id: 0,
		max_delay: Some(Duration::ZERO),
		drop_budget: None,
		stale_cap: None,
		start: Some(2),
		priority: 0,
		requested: Some(2),
		requested_cap: None,
		reopened: false,
		live: lite::LiveRanges::new(VERSION, &[lite::Range::span(Some(2), 0, None, None)]),
		demand: Some(Subscription::default()),
		fill_ids: Default::default(),
		probe_ids: Default::default(),
		fill_groups: Default::default(),
		tail: Default::default(),
		started: None,
		went_live: false,
		finishing: None,
		parked: false,
		starts: Default::default(),
		join_budgets: Default::default(),
		asked: Default::default(),
		withdrawn: Default::default(),
		doubts: Default::default(),
		declared: None,
		end: Some(lite::SubscribeEnd { group: 10 }),
		wanted: None,
		held: None,
		fed_dirty: true,
		unanswered: None,
		_working: crate::session::Work::default().start(),
	};
	assert_eq!(
		sub.owed(None),
		Some(vec![]),
		"without SUBSCRIBE_START nothing was served"
	);

	// An update moves the floor and the ranges together, as `begin_subscription` does.
	let update = |sub: &mut SubStream, start: Option<u64>, ranges: Vec<lite::Range>| {
		sub.start = start;
		sub.edit(&ranges, (0, 0)).unwrap();
	};
	sub.started = Some(None);
	update(&mut sub, Some(1), vec![lite::Range::span(Some(1), 0, None, None)]);
	assert_eq!(
		sub.owed(None),
		Some(vec![1..10]),
		"an update asks from a floor even when SUBSCRIBE_START started no range"
	);

	sub.start = Some(2);
	sub.edit(
		&[
			lite::Range::span(Some(2), 0, Some(3), None),
			lite::Range::span(Some(6), 0, None, None),
		],
		(0, 0),
	)
	.unwrap();
	assert_eq!(
		sub.owed(None),
		Some(vec![2..4, 6..10]),
		"an update that keeps the floor but adds a range still owes it"
	);

	update(&mut sub, Some(2), vec![lite::Range::span(Some(2), 0, None, None)]);
	// A START for the range now live.
	sub.started = Some(Some(4));
	let (id, _) = sub.live.iter().next().unwrap();
	sub.starts = [(id, Some(4))].into();
	assert_eq!(
		sub.owed(None),
		Some(vec![4..10]),
		"the groups below START are accounted for on arrival"
	);
	update(&mut sub, Some(6), vec![lite::Range::span(Some(6), 0, None, None)]);
	assert_eq!(
		sub.owed(None),
		Some(vec![6..10]),
		"a raised floor owes nothing below it"
	);
	update(&mut sub, Some(1), vec![lite::Range::span(Some(1), 0, None, None)]);
	assert_eq!(
		sub.owed(None),
		Some(vec![4..10]),
		"a floor lowered below START owes nothing below it"
	);
	update(&mut sub, None, vec![lite::Range::span(None, 0, None, None)]);
	assert_eq!(
		sub.owed(Some(8)),
		Some(vec![4..8]),
		"a live-edge floor starts where START resolved it"
	);
	update(
		&mut sub,
		Some(4),
		vec![
			lite::Range::span(Some(4), 0, Some(5), None),
			lite::Range::span(Some(7), 0, None, None),
		],
	);
	assert_eq!(
		sub.owed(None),
		Some(vec![4..6, 7..10]),
		"nothing is owed between disjoint ranges"
	);
}

/// A fill asking for exactly what a demand range does is still a fill, judged by its own
/// Range ID, and keeps that ID while it stays held.
#[kio::test]
async fn a_lite07_fill_is_known_by_its_range_id() {
	let session = crate::lite::test_transport::ScriptedSession::new(Vec::new());
	let stream = Stream::open(&crate::driver::Transport::new(session.clone()), Version::Lite07)
		.await
		.unwrap();
	// As a fill asks on the wire.
	let groups = |range: std::ops::Range<u64>| lite::Range {
		start: Some(lite::Anchor::Absolute(Position::group(range.start))),
		end: Some(lite::Anchor::Absolute(Position::group(range.end))),
		..lite::Range::OPEN
	};
	let demand = groups(4..8);
	let mut sub = SubStream {
		answers: Default::default(),
		order: crate::track::Order::Descending,
		stream: stream.into(),
		id: 0,
		max_delay: Some(Duration::ZERO),
		drop_budget: None,
		stale_cap: None,
		start: Some(4),
		priority: 0,
		requested: Some(4),
		requested_cap: None,
		reopened: false,
		live: lite::LiveRanges::new(Version::Lite07, &[demand]),
		demand: Some(Subscription::default()),
		fill_ids: Default::default(),
		probe_ids: Default::default(),
		fill_groups: Default::default(),
		tail: Default::default(),
		started: Some(Some(4)),
		went_live: false,
		finishing: None,
		parked: false,
		starts: [(0, Some(4))].into(),
		join_budgets: Default::default(),
		asked: Default::default(),
		withdrawn: Default::default(),
		doubts: Default::default(),
		declared: None,
		end: None,
		wanted: None,
		held: None,
		fed_dirty: true,
		unanswered: None,
		_working: crate::session::Work::default().start(),
	};
	assert_eq!(sub.fill_range(0), None, "the demand's range is no fill");

	// The same bounds again, as a fill.
	sub.edit(&[demand, demand], (0, 1)).unwrap();
	assert_eq!(sub.fill_range(0), None, "the demand keeps its range");
	assert_eq!(sub.fill_range(1), Some(4..8), "the copy the edit added is the fill");

	// Another fill joins, and the first keeps its Range ID.
	let other = groups(10..12);
	sub.edit(&[demand, demand, other], (0, 2)).unwrap();
	assert_eq!(sub.fill_ids.iter().copied().collect::<Vec<_>>(), [1, 2]);

	// The demand moves away while the fill stays: the fill keeps Range ID 1.
	let moved = lite::Range::span(Some(20), 0, None, None);
	sub.edit(&[moved, demand, other], (0, 2)).unwrap();
	assert_eq!(sub.fill_ids.iter().copied().collect::<Vec<_>>(), [1, 2]);
	assert_eq!(sub.fill_range(1), Some(4..8));
	assert_eq!(sub.fill_range(3), None, "the demand's new range is no fill");

	// Before SUBSCRIBE_START, a fill an update retires keeps its Range ID, since the start
	// still names it, and it must not count as the demand's.
	sub.started = None;
	sub.edit(&[moved, demand], (0, 1)).unwrap();
	assert_eq!(sub.fill_range(2), None, "retired");
	assert!(sub.fill_ids.contains(&2), "still a fill's");
	sub.started = Some(Some(4));
	sub.edit(&[moved, demand], (0, 1)).unwrap();
	assert!(!sub.fill_ids.contains(&2), "forgotten once started");
}

/// A lite-07 range an update adds owes nothing known until SUBSCRIBE_START says where it
/// starts, and then owes from there; one retired since owes nothing.
#[kio::test]
#[expect(
	clippy::single_range_in_vec_init,
	reason = "the owed groups are a list of runs, often one"
)]
async fn a_lite07_added_range_is_owed_from_its_reported_start() {
	let session = crate::lite::test_transport::ScriptedSession::new(Vec::new());
	let stream = Stream::open(&crate::driver::Transport::new(session.clone()), Version::Lite07)
		.await
		.unwrap();
	let first = lite::Range::span(Some(4), 0, None, None);
	let mut sub = SubStream {
		answers: Default::default(),
		order: crate::track::Order::Descending,
		stream: stream.into(),
		id: 0,
		max_delay: Some(Duration::ZERO),
		drop_budget: None,
		stale_cap: None,
		start: Some(4),
		priority: 0,
		requested: Some(4),
		requested_cap: None,
		reopened: false,
		live: lite::LiveRanges::new(Version::Lite07, &[first]),
		demand: Some(Subscription::default()),
		fill_ids: Default::default(),
		probe_ids: Default::default(),
		fill_groups: Default::default(),
		tail: Default::default(),
		started: Some(Some(4)),
		went_live: false,
		finishing: None,
		parked: false,
		starts: [(0, Some(4))].into(),
		join_budgets: Default::default(),
		asked: Default::default(),
		withdrawn: Default::default(),
		doubts: Default::default(),
		declared: None,
		end: Some(lite::SubscribeEnd { group: 10 }),
		wanted: None,
		held: None,
		fed_dirty: true,
		unanswered: None,
		_working: crate::session::Work::default().start(),
	};
	assert_eq!(sub.owed(None), Some(vec![4..10]));

	// A live join, which only the publisher can place.
	let back = lite::Range {
		start: Some(lite::Anchor::live(None)),
		end: None,
		..lite::Range::OPEN
	};
	let (edit, changed) = sub.edit(&[first, back], (0, 0)).unwrap();
	assert!(changed);
	assert_eq!(
		edit,
		lite::RangeEdit::Edit {
			remove: vec![],
			add: vec![back],
			retune: Vec::new(),
		}
	);
	assert_eq!(sub.owed(None), None, "nothing says yet where it starts");
	sub.starts.insert(1, Some(1));
	assert_eq!(sub.owed(None), Some(vec![4..10, 1..10]));

	// Retiring the first range forgets its start.
	sub.edit(&[back], (0, 0)).unwrap();
	assert_eq!(sub.starts.keys().copied().collect::<Vec<_>>(), [1]);
	assert_eq!(sub.owed(Some(8)), Some(vec![1..8]));
}

/// A peer opening streams at once gets a budget of them accepted per poll, leaving the
/// rest for later so the session's other tasks run in between.
#[kio::test]
async fn a_flood_of_uni_streams_yields() {
	use crate::transport::poll::Session as _;

	let (local, peer) = crate::transport::memory::pair(Default::default());
	let subscriber = Subscriber::new(SubscriberConfig {
		link: None,
		runtime: crate::clock::sim(),
		session: crate::driver::Transport::new(local.clone()),
		origin: origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce(),
		recv_bandwidth: None,
		version: Version::Lite07,
		peer_setup: lite::PeerSetup::new(false, crate::transport::Address::Setup),
		peer_node: crate::NodeId::TEST_PEER,
		cost: None,
		going_away: Default::default(),
		auth: crate::auth::Link::new(false),
		announces: Default::default(),
		announce_bytes: Default::default(),
		tracks: Default::default(),
		viewers: Default::default(),
	});
	let mut accept = UniAccept::new(subscriber, Vec::new(), None);
	// Held open and empty, so each accepted stream waits on its type.
	let mut opened = Vec::new();
	for _ in 0..1024 {
		opened.push(peer.open_uni(Default::default()).await.unwrap());
	}

	assert!(accept.poll(&kio::Waiter::noop()).is_pending());
	assert!(
		local.poll_accept_uni(&kio::Waiter::noop()).is_ready(),
		"one poll accepted every stream"
	);
}

/// A peer keeping datagrams ready gets a budget of them routed per poll, leaving the
/// rest for later so the session's other tasks run in between.
#[kio::test]
async fn a_flood_of_datagrams_yields() {
	use crate::transport::poll::Session as _;

	let (local, peer) = crate::transport::memory::pair(Default::default());
	let subscriber = Subscriber::new(SubscriberConfig {
		link: None,
		runtime: crate::clock::sim(),
		session: crate::driver::Transport::new(local.clone()),
		origin: origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce(),
		recv_bandwidth: None,
		version: Version::Lite07,
		peer_setup: lite::PeerSetup::new(false, crate::transport::Address::Setup),
		peer_node: crate::NodeId::TEST_PEER,
		cost: None,
		going_away: Default::default(),
		auth: crate::auth::Link::new(false),
		announces: Default::default(),
		announce_bytes: Default::default(),
		tracks: Default::default(),
		viewers: Default::default(),
	});
	let mut recv = DatagramRecv::new(subscriber);
	assert!(recv.enabled);
	// Each names no subscription, so it is dropped once routed.
	for _ in 0..1024 {
		peer.send_datagram_buf(&mut bytes::Bytes::from_static(b"x"), Default::default())
			.unwrap();
	}

	assert!(recv.poll(&kio::Waiter::noop(), false).is_pending());
	let other = local.clone();
	assert!(
		other.poll_recv_datagram(&kio::Waiter::noop()).is_ready(),
		"one poll routed every datagram"
	);
}

/// Before the sources run, a datagram whose track isn't known yet is held rather than
/// dropped, while known tracks' datagrams go on, and the pass after them routes it to a
/// track registered in between. One that still finds no track is dropped and counted.
#[kio::test]
async fn a_datagram_waits_for_the_sources_before_it_is_dropped() {
	use crate::transport::poll::Session as _;

	let (local, peer) = crate::transport::memory::pair(Default::default());
	let subscriber = Subscriber::new(SubscriberConfig {
		link: None,
		runtime: crate::clock::sim(),
		session: crate::driver::Transport::new(local),
		origin: origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce(),
		recv_bandwidth: None,
		version: Version::Lite07,
		peer_setup: lite::PeerSetup::new(false, crate::transport::Address::Setup),
		peer_node: crate::NodeId::TEST_PEER,
		cost: None,
		going_away: Default::default(),
		auth: crate::auth::Link::new(false),
		announces: Default::default(),
		announce_bytes: Default::default(),
		tracks: Default::default(),
		viewers: Default::default(),
	});
	let mut recv = DatagramRecv::new(subscriber.clone());
	let send = |subscribe| {
		let body = lite::Datagram {
			subscribe,
			sequence: None,
			timestamp: 0,
			payload: bytes::Bytes::from_static(b"x"),
		};
		peer.send_datagram_buf(&mut body.encode_bytes(Version::Lite07).unwrap(), Default::default())
			.unwrap();
	};
	let unrouted = || subscriber.datagrams_unrouted.load(atomic::Ordering::Relaxed);
	let waiter = kio::Waiter::noop();

	send(1);
	assert!(recv.poll(&waiter, true).is_pending());
	assert_eq!(recv.held.len(), 1, "dropped before the sources ran");
	let producer = datagram::Info::default().produce("datagrams");
	let mut received = producer.consume();
	subscriber.datagrams.lock().insert(
		1,
		DatagramEntry {
			producer,
			timescale: None,
		},
	);
	assert!(recv.poll(&waiter, false).is_pending());
	assert!(matches!(received.poll_recv(&waiter), Poll::Ready(Ok(Some(_)))));
	assert_eq!(unrouted(), 0);

	// A held datagram doesn't hold up a known track's behind it, which an end the sources
	// read could otherwise drop.
	send(2);
	send(1);
	assert!(recv.poll(&waiter, true).is_pending());
	assert!(matches!(received.poll_recv(&waiter), Poll::Ready(Ok(Some(_)))));
	assert_eq!(recv.held.len(), 1);
	assert!(recv.poll(&waiter, false).is_pending());
	assert!(recv.held.is_empty());
	assert_eq!(unrouted(), 1);
}

/// A track's end waits for the datagrams queued with it, though they outlast a driver
/// poll's budget, and applies once a pass reads the queue empty.
#[kio::test]
async fn an_end_waits_for_the_datagrams_queued_with_it() {
	use crate::transport::poll::Session as _;

	const QUEUED: u64 = 100;
	let (local, peer) = crate::transport::memory::pair(Default::default());
	let subscriber = Subscriber::new(SubscriberConfig {
		link: None,
		runtime: crate::clock::sim(),
		session: crate::driver::Transport::new(local),
		origin: origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce(),
		recv_bandwidth: None,
		version: Version::Lite07,
		peer_setup: lite::PeerSetup::new(false, crate::transport::Address::Setup),
		peer_node: crate::NodeId::TEST_PEER,
		cost: None,
		going_away: Default::default(),
		auth: crate::auth::Link::new(false),
		announces: Default::default(),
		announce_bytes: Default::default(),
		tracks: Default::default(),
		viewers: Default::default(),
	});
	let mut driver = SubscriberDriver::new(
		subscriber.clone(),
		Vec::new(),
		None,
		false,
		Routes::Streams(route_stream::Publish::idle()),
	);
	let producer = datagram::Info::default().produce("datagrams");
	let mut received = producer.consume();
	subscriber.datagrams.lock().insert(
		1,
		DatagramEntry {
			producer: producer.clone(),
			timescale: None,
		},
	);
	for key in 0..QUEUED {
		let body = lite::Datagram {
			subscribe: 1,
			sequence: None,
			timestamp: key,
			payload: bytes::Bytes::from_static(b"x"),
		};
		peer.send_datagram_buf(&mut body.encode_bytes(Version::Lite07).unwrap(), Default::default())
			.unwrap();
	}
	// As the sources queue an end they read.
	subscriber.datagram_ends.lock().tracks.push((1, producer));

	let waiter = kio::Waiter::noop();
	let mut polls = 0;
	let mut count = 0;
	while !subscriber.datagram_ends.lock().tracks.is_empty() {
		assert!(driver.poll(&waiter).is_pending());
		polls += 1;
		assert!(polls < 16, "the end never applied");
		// The track keeps only so many unread.
		while let Poll::Ready(Ok(Some(_))) = received.poll_recv(&waiter) {
			count += 1;
		}
	}
	assert!(polls > 1, "one poll read the whole queue");
	assert!(matches!(received.poll_recv(&waiter), Poll::Ready(Ok(None))));
	assert_eq!(count, QUEUED);
	assert_eq!(subscriber.datagrams_unrouted.load(atomic::Ordering::Relaxed), 0);
}

/// Poll `running` as the driver does, which applies the datagram ends queued in its pass.
fn poll_run(running: &mut TrackServeRun, waiter: &kio::Waiter) -> Poll<()> {
	let res = kio::Task::poll(running, waiter);
	running.serve.subscriber.end_datagrams();
	match running.state {
		TrackRunState::Ending { .. } => kio::Task::poll(running, waiter),
		_ => res,
	}
}

/// A stream type the version doesn't define, such as lite-07's removed padding (0x2), is
/// stopped without ending the session.
#[kio::test]
async fn an_unknown_stream_type_is_stopped() {
	for version in [
		Version::Lite01,
		Version::Lite02,
		Version::Lite03,
		Version::Lite04,
		Version::Lite05,
		Version::Lite06,
		Version::Lite07,
	] {
		let mut bytes = Vec::new();
		crate::coding::Encoder::new(&mut bytes, version.into())
			.varint(2)
			.unwrap();
		let session = crate::lite::test_transport::ScriptedSession::new(bytes);
		let stream = Stream::open(&crate::driver::Transport::new(session.clone()), version)
			.await
			.unwrap();
		let log = session.log.clone();
		let subscriber = Subscriber::new(SubscriberConfig {
			link: None,
			runtime: crate::clock::sim(),
			session: crate::driver::Transport::new(session.clone()),
			origin: origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce(),
			recv_bandwidth: None,
			version,
			peer_setup: lite::PeerSetup::new(false, crate::transport::Address::Setup),
			peer_node: crate::NodeId::TEST_PEER,
			cost: None,
			going_away: Default::default(),
			auth: crate::auth::Link::new(false),
			announces: Default::default(),
			announce_bytes: Default::default(),
			tracks: Default::default(),
			viewers: Default::default(),
		});
		let mut uni = UniServe {
			subscriber,
			state: UniState::Start { reader: stream.reader },
		};
		assert!(uni.poll_serve(&kio::Waiter::noop()).is_ready());
		drop(uni);
		assert!(!log.stops().is_empty(), "{version}: the stream was not stopped");
		assert!(log.closes().is_empty(), "{version}: the session closed");
	}
}

/// A GROUP needs no negotiated extension, so it proceeds before SETUP, or after a
/// server's gated accept held it.
#[kio::test]
async fn early_group_is_delivered() {
	for version in [Version::Lite05, Version::Lite06, Version::Lite07] {
		for pre_read in [false, true] {
			let mut bytes = Vec::new();
			lite::DataType::Group
				.encode(&mut crate::coding::Encoder::new(&mut bytes, version.into()), version)
				.unwrap();
			lite::Group {
				subscribe: 7,
				key: 3,
				frame_start: 0,
			}
			.encode(&mut crate::coding::Encoder::new(&mut bytes, version.into()), version)
			.unwrap();
			let mut w = crate::coding::Encoder::new(&mut bytes, version.into());
			// Frame 0 at the group's start, 3ms: lite-07 carries no delta for it, and an
			// earlier version keys the group by it.
			if !version.has_group_end() {
				w.varint(crate::coding::varint::zigzag(3)).unwrap();
			}
			w.varint(1).unwrap();
			w.u8(42);
			let mut setup = Vec::new();
			lite::DataType::Setup
				.encode(&mut crate::coding::Encoder::new(&mut setup, version.into()), version)
				.unwrap();
			lite::Setup::default()
				.encode(&mut crate::coding::Encoder::new(&mut setup, version.into()), version)
				.unwrap();
			let session =
				crate::lite::test_transport::ScriptedSession::eof(Vec::new()).with_incoming_unis(if pre_read {
					vec![Vec::new(), vec![42], bytes, setup]
				} else {
					vec![bytes]
				});
			let log = session.log.clone();
			let peer_setup = lite::PeerSetup::new(false, crate::transport::Address::Setup);
			let (early, trailing) = if pre_read {
				let accepted = lite::accept_setup(&crate::driver::Transport::new(session.clone()), version)
					.await
					.unwrap();
				assert_eq!(accepted.early.len(), 2);
				assert!(log.stops().is_empty());
				peer_setup.set(accepted.setup).unwrap();
				(accepted.early, Some(accepted.stream))
			} else {
				(Vec::new(), None)
			};
			let subscriber = Subscriber::new(SubscriberConfig {
				link: None,
				runtime: crate::clock::sim(),
				session: crate::driver::Transport::new(session.clone()),
				origin: origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce(),
				recv_bandwidth: None,
				version,
				peer_setup: peer_setup.clone(),
				peer_node: crate::NodeId::TEST_PEER,
				cost: None,
				going_away: Default::default(),
				auth: crate::auth::Link::new(false),
				announces: Default::default(),
				announce_bytes: Default::default(),
				tracks: Default::default(),
				viewers: Default::default(),
			});
			let track = track::Producer::new(
				std::sync::Arc::new(crate::broadcast::Info::default()),
				"video",
				copy_info(version),
			);
			let mut consumer = track.consume().subscribe(None).await.unwrap();
			subscriber.subscribes.lock().insert(
				7,
				TrackEntry::accepted(
					track,
					lite::Framing {
						timescale: Some(Timescale::MILLI),
						ietf: None,
						compressed: false,
						length_first: false,
					},
					Default::default(),
				),
			);
			let mut accept = UniAccept::new(subscriber, early, trailing);
			assert!(accept.poll(&kio::Waiter::noop()).is_pending());
			// Only the early stream of an unknown type is stopped.
			assert_eq!(log.stops().len(), usize::from(pre_read));
			let mut group = consumer.recv_group().await.unwrap().unwrap();
			assert_eq!(group.start, 3);
			let frame = group.read_frame().await.unwrap().unwrap();
			assert_eq!(frame.payload.as_ref(), &[42]);
			assert!(group.read_frame().await.unwrap().is_none());
		}
	}
}

/// A lite-05/06 publisher stamping wall-clock times on groups numbered `0, 1, 2` still has
/// them keyed `0, 1, 2`: the wire's group sequence is the key, whatever the frames say.
#[kio::test]
async fn lite_05_06_groups_keep_their_wire_sequence() {
	const WALL_CLOCK: u64 = 218_136_418_141;
	for version in [Version::Lite05, Version::Lite06] {
		let track = track::Producer::new(
			std::sync::Arc::new(crate::broadcast::Info::default()),
			"video",
			crate::track::Info::default(),
		);
		track.received();
		let groups = [
			(0, [WALL_CLOCK, WALL_CLOCK]),
			(1, [WALL_CLOCK + 16, WALL_CLOCK + 16]),
			(2, [WALL_CLOCK + 31, WALL_CLOCK + 31]),
		];
		serve_legacy(version, &groups, &track).await;

		let consumer = track.consume();
		for key in 0..3u64 {
			let mut group = consumer
				.peek_group(key)
				.unwrap_or_else(|| panic!("{version}: no group {key}"));
			let frame = group.read_frame().now_or_never().unwrap().unwrap().unwrap();
			assert_eq!(
				frame.timestamp,
				Timestamp::unscaled(key),
				"{version}: frames take their group's key"
			);
		}
	}
}

/// Serve lite-05/06 Group Streams on one subscription 7 accepted into `track`, each `(seq,
/// frame times in ms)`, in order.
async fn serve_legacy(version: Version, groups: &[(u64, [u64; 2])], track: &track::Producer) {
	use crate::transport::poll::Session as _;

	let mut scripts = Vec::new();
	for (seq, times) in groups {
		let mut script = Vec::new();
		let mut encoder = crate::coding::Encoder::new(&mut script, version.into());
		lite::Group {
			subscribe: 7,
			key: *seq,
			frame_start: 0,
		}
		.encode(&mut encoder, version)
		.unwrap();
		let mut prev = 0;
		for time in times {
			encoder
				.varint(crate::coding::varint::zigzag(*time as i64 - prev as i64))
				.unwrap();
			encoder.bytes(b"x").unwrap();
			prev = *time;
		}
		scripts.push(script);
	}
	let session = crate::lite::test_transport::ScriptedSession::per_stream(scripts);
	session.close(crate::lite::test_transport::Close::Fin);
	let subscriber = Subscriber::new(SubscriberConfig {
		link: None,
		runtime: crate::clock::sim(),
		session: crate::driver::Transport::new(session.clone()),
		origin: origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce(),
		recv_bandwidth: None,
		version,
		peer_setup: crate::lite::PeerSetup::new(false, crate::transport::Address::Setup),
		peer_node: crate::NodeId::TEST_PEER,
		cost: None,
		going_away: Default::default(),
		auth: crate::auth::Link::new(false),
		announces: Default::default(),
		announce_bytes: Default::default(),
		tracks: Default::default(),
		viewers: Default::default(),
	});
	subscriber.subscribes.lock().insert(
		7,
		TrackEntry::accepted(
			track.clone(),
			lite::Framing {
				timescale: Some(Timescale::MILLI),
				ietf: None,
				compressed: false,
				length_first: false,
			},
			Default::default(),
		),
	);
	for _ in groups {
		let (_, recv) = session.open_bi(Default::default()).await.unwrap();
		let mut group = GroupRecv::new(
			subscriber.clone(),
			Reader::new(crate::transport::boxed::RecvStream::new(recv), version),
		);
		kio::wait(|waiter| group.poll_serve(waiter)).await.unwrap();
	}
}

/// The track a copy received over `version` is: lite-05/06 drop their frame timestamps, so
/// each frame takes its group's key on a scale-less track.
fn copy_info(version: Version) -> crate::track::Info {
	match version.has_group_end() {
		true => crate::track::Info::timed(),
		false => crate::track::Info::default(),
	}
}

/// Serve one Group Stream for `key` on subscription 7, accepted into `track`.
async fn serve_group(version: Version, key: u64, track: &track::Producer) -> Result<(), Error> {
	use crate::transport::poll::Session as _;

	let mut script = Vec::new();
	let mut encoder = crate::coding::Encoder::new(&mut script, version.into());
	lite::Group {
		subscribe: 7,
		key,
		frame_start: 0,
	}
	.encode(&mut encoder, version)
	.unwrap();
	let session = crate::lite::test_transport::ScriptedSession::eof(script);
	let subscriber = Subscriber::new(SubscriberConfig {
		link: None,
		runtime: crate::clock::sim(),
		session: crate::driver::Transport::new(session.clone()),
		origin: origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce(),
		recv_bandwidth: None,
		version,
		peer_setup: crate::lite::PeerSetup::new(false, crate::transport::Address::Setup),
		peer_node: crate::NodeId::TEST_PEER,
		cost: None,
		going_away: Default::default(),
		auth: crate::auth::Link::new(false),
		announces: Default::default(),
		announce_bytes: Default::default(),
		tracks: Default::default(),
		viewers: Default::default(),
	});
	subscriber.subscribes.lock().insert(
		7,
		TrackEntry::accepted(
			track.clone(),
			lite::Framing {
				timescale: Some(Timescale::MILLI),
				ietf: None,
				compressed: false,
				length_first: false,
			},
			Default::default(),
		),
	);

	let (_, recv) = session.open_bi(Default::default()).await.unwrap();
	let mut group = GroupRecv::new(
		subscriber,
		Reader::new(crate::transport::boxed::RecvStream::new(recv), version),
	);
	kio::wait(|waiter| group.poll_serve(waiter)).await
}

/// A group at or past the end the publisher declared contradicts that end, which no later
/// stream can repair, so the whole track fails rather than ending clean without it. lite-05
/// specified an inclusive end, so there it costs only that group's stream.
#[kio::test]
async fn a_group_past_the_declared_end_aborts_the_track() {
	for version in [Version::Lite05, Version::Lite06, Version::Lite07] {
		let mut track = track::Producer::new(
			std::sync::Arc::new(crate::broadcast::Info::default()),
			"video",
			crate::track::Info::timed(),
		);
		track.finish_at(Position::group(3)).unwrap();
		let res = serve_group(version, 3, &track).await;
		match version {
			Version::Lite05 => {
				assert!(matches!(res, Err(Error::Closed)), "{version:?}: {res:?}");
				assert!(
					track.closed().now_or_never().is_none(),
					"{version:?}: the track lives on"
				);
			}
			_ => {
				assert!(matches!(res, Err(Error::ProtocolViolation)), "{version:?}: {res:?}");
				assert!(matches!(
					track.closed().now_or_never(),
					Some(Err(Error::ProtocolViolation))
				));
			}
		}
	}
}

/// Group `u64::MAX` is reserved, so a stream naming it is refused, and the track lives on.
#[kio::test]
async fn a_group_at_the_reserved_key_is_refused() {
	let track = track::Producer::new(
		std::sync::Arc::new(crate::broadcast::Info::default()),
		"video",
		crate::track::Info::timed(),
	);
	let res = serve_group(Version::Lite07, u64::MAX, &track).await;
	assert!(matches!(res, Err(Error::BoundsExceeded(_))), "{res:?}");
	assert!(track.closed().now_or_never().is_none());
	assert_eq!(track.latest_key(), None);
}

/// A track in `timescale` that a draft-18 moq-transport publisher published.
fn draft18(timescale: Option<Timescale>) -> lite::Framing {
	lite::Framing {
		timescale,
		ietf: Some(crate::ietf::Version::Draft18),
		compressed: false,
		length_first: false,
	}
}

/// Receive group 0 of a track `framing` describes over a lite-07 session that negotiated
/// the `ietf` extension, its stream holding `body` after the GROUP header. Also returns
/// the cache pool the track charges.
async fn receive_ietf(
	framing: lite::Framing,
	body: &[u64],
) -> (Result<(), Error>, track::Producer, crate::cache::Pool) {
	let header = lite::Group {
		subscribe: 7,
		key: 0,
		frame_start: 0,
	};
	receive_lite07(framing, true, header, body).await
}

/// Receive the group `header` opens on a track `framing` describes over a lite-07
/// session, which negotiated the `ietf` extension when `ietf`, its stream holding `body`
/// after the header. Also returns the cache pool the track charges.
async fn receive_lite07(
	framing: lite::Framing,
	ietf: bool,
	header: lite::Group,
	body: &[u64],
) -> (Result<(), Error>, track::Producer, crate::cache::Pool) {
	use crate::transport::poll::Session as _;

	let version = Version::Lite07;
	let mut script = Vec::new();
	let mut encoder = crate::coding::Encoder::new(&mut script, version.into());
	header.encode(&mut encoder, version).unwrap();
	for value in body {
		encoder.varint(*value).unwrap();
	}
	let session = crate::lite::test_transport::ScriptedSession::eof(script);
	let peer_setup = crate::lite::PeerSetup::new(false, crate::transport::Address::Setup).offer_ietf(ietf);
	peer_setup
		.set(lite::Setup {
			ietf,
			..Default::default()
		})
		.unwrap();
	let subscriber = Subscriber::new(SubscriberConfig {
		link: None,
		runtime: crate::clock::sim(),
		session: crate::driver::Transport::new(session.clone()),
		origin: origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce(),
		recv_bandwidth: None,
		version,
		peer_setup,
		peer_node: crate::NodeId::TEST_PEER,
		cost: None,
		going_away: Default::default(),
		auth: crate::auth::Link::new(false),
		announces: Default::default(),
		announce_bytes: Default::default(),
		tracks: Default::default(),
		viewers: Default::default(),
	});
	let pool = crate::cache::Pool::unbounded();
	let mut info = crate::track::Info::default().with_timescale(framing.timescale);
	info.properties = framing.ietf.map(|version| {
		std::sync::Arc::new(crate::model::object::TrackProperties {
			version,
			values: Vec::new(),
		})
	});
	let track = track::Producer::new(
		std::sync::Arc::new(crate::broadcast::Info {
			pool: pool.clone(),
			..Default::default()
		}),
		"video",
		info,
	);
	subscriber
		.subscribes
		.lock()
		.insert(7, TrackEntry::accepted(track.clone(), framing, Default::default()));

	let (_, recv) = session.open_bi(Default::default()).await.unwrap();
	let mut group = GroupRecv::new(
		subscriber,
		Reader::new(crate::transport::boxed::RecvStream::new(recv), version),
	);
	let res = kio::wait(|waiter| group.poll_serve(waiter)).await;
	(res, track, pool)
}

/// A lite-07 track with no extension, in `timescale`.
fn lite07(timescale: Option<Timescale>) -> lite::Framing {
	lite::Framing {
		timescale,
		ietf: None,
		compressed: false,
		length_first: true,
	}
}

/// Group `key`'s header on subscription 7.
fn lite07_header(key: u64) -> lite::Group {
	lite::Group {
		subscribe: 7,
		key,
		frame_start: 0,
	}
}

/// GROUP_END finishes the group whole at its End, and a bare FIN closes it with every frame
/// sent but no end: each frame is its `Payload Length` and the payload, frame 0 carrying no
/// timestamp delta since it sits at the group's start.
#[kio::test]
async fn group_end_finishes_and_a_bare_fin_closes() {
	let x = u64::from(b'x');
	for (body, end) in [(&[2, x, 0, 5][..], Some(5)), (&[2, x][..], None)] {
		let (res, track, _) = receive_lite07(lite07(Some(Timescale::MILLI)), false, lite07_header(0), body).await;
		res.unwrap();
		let mut group = track.consume().peek_group(0).unwrap();
		assert_eq!(
			group.read_frame().now_or_never().unwrap().unwrap().unwrap().payload,
			b"x"[..]
		);
		assert!(group.read_frame().now_or_never().unwrap().unwrap().is_none());
		assert_eq!(group.end(), end, "{body:?}");
	}
}

/// Anything after GROUP_END, an End past 64 bits, GROUP_END before frame 0, or a zero length
/// under object records, where a record would come first, is refused.
#[kio::test]
async fn group_end_refuses_what_cannot_end_a_group() {
	let x = u64::from(b'x');
	for (key, body, reason) in [
		(0, &[2, x, 0, 5, 0][..], "a byte after GROUP_END"),
		(0, &[2, x, 0, 5, 2, 0, x], "a frame after GROUP_END"),
		(5, &[2, x, 2, 4, x, 0, u64::MAX], "an End past 64 bits"),
		(0, &[0], "a stream ending inside GROUP_END"),
		(0, &[0, 5], "GROUP_END before frame 0"),
	] {
		let (res, track, _) = receive_lite07(lite07(Some(Timescale::MILLI)), false, lite07_header(key), body).await;
		assert!(res.is_err(), "accepted {reason}");
		if let Some(mut group) = track.consume().peek_group(key) {
			while let Some(Ok(Some(_))) = group.read_frame().now_or_never() {}
			assert!(group.end().is_none(), "{reason}: the group finished");
		}
	}
	let (res, ..) = receive_ietf(
		lite::Framing {
			length_first: true,
			..draft18(None)
		},
		&[0, 0, 0, 0],
	)
	.await;
	assert!(
		matches!(res, Err(Error::MalformedTrack)),
		"accepted GROUP_END under object records: {res:?}"
	);
}

/// A lite-07 FRAME on a scale-less track carries no timestamp: its time is its group's
/// start, and GROUP_END counts from that start.
#[kio::test]
async fn a_scale_less_frame_takes_its_groups_start() {
	let x = u64::from(b'x');
	let (res, track, _) = receive_lite07(lite07(None), false, lite07_header(9), &[2, x, 2, x, 0, 3]).await;
	res.unwrap();
	let mut group = track.consume().peek_group(9).unwrap();
	for _ in 0..2 {
		let frame = group.read_frame().now_or_never().unwrap().unwrap().unwrap();
		assert_eq!(frame.timestamp, Timestamp::unscaled(9));
	}
	assert_eq!(group.end(), Some(12));
}

/// Frame 0 sits at the group's start, later frames count from the frame before using
/// unsigned non-negative deltas, and GROUP_END from the last frame. The whole group's span
/// holds no other start, so a reader waits for none there.
#[kio::test]
async fn group_end_counts_from_the_highest_frame() {
	let x = u64::from(b'x');
	// Frames at 10, 12 and 12 (frame 0 at the start, then deltas 2 and 0), then an End 3 past 12.
	let body = [2, x, 2, 2, x, 2, 0, x, 0, 3];
	let (res, track, _) = receive_lite07(lite07(Some(Timescale::MILLI)), false, lite07_header(10), &body).await;
	res.unwrap();
	let mut group = track.consume().peek_group(10).unwrap();
	for millis in [10, 12, 12] {
		let frame = group.read_frame().now_or_never().unwrap().unwrap().unwrap();
		assert_eq!(frame.timestamp, Timestamp::from_millis(millis).unwrap());
	}
	assert_eq!(group.end(), Some(15));
	let consumer = track.subscribe(None);
	assert!(consumer.is_skipped(11..15), "no group starts inside the span");
	assert!(!consumer.is_skipped(15..16), "the next group may start at the end");
}

/// Object records: `(Skip << 1) | END`, the properties block's length, then the frame.
#[kio::test]
async fn ietf_records_frame_a_group() {
	// A plain group: Group State 0, then frame 0 with an empty record.
	let (res, track, _) = receive_ietf(draft18(None), &[0, 0, 0, 1, u64::from(b'x')]).await;
	res.unwrap();
	let mut group = track.consume().peek_group(0).unwrap();
	assert_eq!(
		group.read_frame().now_or_never().unwrap().unwrap().unwrap().payload,
		b"x"[..]
	);

	// A relayed group starting at Object 4, then END_OF_GROUP at Object 6.
	let (res, track, _) = receive_ietf(draft18(None), &[0x1, 4 << 1, 0, 1, u64::from(b'x'), (1 << 1) | 1, 0]).await;
	res.unwrap();
	let group = track.consume().peek_group(0).unwrap();
	assert_eq!(group.end_object().map(|end| end.id), Some(6));
	assert_eq!(group.wire().map(|wire| wire.first_id), Some(4));
}

/// A record the Group State does not allow, or bytes past END_OF_GROUP, are refused.
#[kio::test]
async fn ietf_records_refuse_what_their_group_cannot_hold() {
	for (body, reason) in [
		(&[0x20][..], "an unknown Group State bit"),
		(&[0x2][..], "relay state without RELAYED"),
		(&[0, 1 << 1, 0, 1, 0], "a plain group skipping an Object ID"),
		(&[0, 1, 0], "a plain group with END_OF_GROUP"),
		(&[0, 0, 2, 0x10, 0], "a plain group with properties"),
		(&[0x1, 1, 0, 0], "a byte after END_OF_GROUP"),
		(&[0x1, 0, 0], "a stream ending inside a frame"),
	] {
		let (res, ..) = receive_ietf(draft18(None), body).await;
		assert_eq!(
			crate::StreamError::from(&res.unwrap_err()),
			crate::StreamError::MalformedTrack,
			"{reason}"
		);
	}
}

/// A track published over moq-lite has no moq-transport state, so its Group Streams
/// carry no Group State and no records, as on a session without the extension.
#[kio::test]
async fn a_moq_lite_track_has_no_records() {
	let (res, track, _) = receive_ietf(lite::Framing::default(), &[1, u64::from(b'x')]).await;
	res.unwrap();
	let mut group = track.consume().peek_group(0).unwrap();
	let frame = group.read_frame().now_or_never().unwrap().unwrap().unwrap();
	assert_eq!(frame.payload, b"x"[..]);
	assert!(group.read_frame().now_or_never().unwrap().unwrap().is_none());
	assert!(group.wire().is_none());
}

/// A relayed group's records carry properties only when its Group State sets EXTENSIONS,
/// as the moq-transport subgroup it mirrors could hold none otherwise.
#[kio::test]
async fn ietf_records_need_extensions_for_properties() {
	// Object 0 with a draft-18 block holding 0x20 = 1, or a Timestamp.
	for record in [&[2, 0x20, 1][..], &[2, 0x10, 7]] {
		for (state, ok) in [(0x1 | 0x4, true), (0x1, false)] {
			let mut body = vec![state, 0];
			body.extend(record);
			body.push(0);
			let (res, ..) = receive_ietf(draft18(None), &body).await;
			assert_eq!(res.is_ok(), ok, "Group State {state:#x}, record {record:?}");
		}
	}
}

/// A record's Timestamp, mutable or sealed, is a property like any other: nothing reads
/// time from it, so frame 0 keeps its group's start.
#[kio::test]
async fn ietf_records_leave_time_to_their_frame() {
	// Each record after its Object code: Object 0 unless it says otherwise.
	for (record, ok, reason) in [
		(&[0, 0][..], true, "nothing at all"),
		(&[0, 3, 0x10, 500], true, "a mutable Timestamp"),
		(&[0, 2, 0x20, 1], true, "properties without a Timestamp"),
		(&[0, 5, 0x0b, 3, 0x10, 499], true, "a sealed Timestamp"),
		(&[1 << 1, 0], true, "Object 1 without properties"),
	] {
		let mut body = vec![0x1 | 0x4];
		body.extend(record);
		// Frame 0 carries no delta, then its size.
		body.push(0);
		let (res, track, _) = receive_ietf(draft18(Some(Timescale::MILLI)), &body).await;
		assert_eq!(res.is_ok(), ok, "{reason}: {res:?}");
		if ok {
			let mut group = track.consume().peek_group(0).unwrap();
			let frame = group.read_frame().now_or_never().unwrap().unwrap().unwrap();
			assert_eq!(frame.timestamp, Timestamp::from_millis(0).unwrap(), "{reason}");
		}
	}
}

/// A record's properties stay the bytes they arrived as, which the cache charges, rather
/// than a decoded list costing many times as much.
#[kio::test]
async fn ietf_records_hold_properties_at_their_wire_size() {
	const COUNT: u64 = 1000;
	// A relayed group's Object 0, whose draft-18 block holds COUNT two-byte properties
	// (0x20 = 1, then zero deltas), then an empty frame.
	let mut body = vec![0x1 | 0x4, 0, 2 * COUNT, 0x20, 1];
	for _ in 1..COUNT {
		body.extend([0, 1]);
	}
	body.push(0);
	let (res, track, pool) = receive_ietf(draft18(None), &body).await;
	res.unwrap();
	let group = track.consume().peek_group(0).unwrap();
	assert_eq!(group.frame_count(), 1);
	let decoded = COUNT * size_of::<crate::model::object::Property>() as u64;
	assert!(
		(2 * COUNT..decoded / 2).contains(&pool.used()),
		"{} cached for a {}-byte block",
		pool.used(),
		2 * COUNT
	);
}

/// Receive group 5 over `version`, one frame per millisecond timestamp delta, into the
/// copy a subscriber makes there, whose group 4 started at 1000ms, returning the stream's
/// result and the track.
async fn receive_group(version: Version, deltas: &[i64]) -> (Result<(), Error>, track::Producer) {
	receive_after(version, 1000, deltas).await
}

/// [`receive_group`], with group 4's frame at `before` ms.
async fn receive_after(version: Version, before: u64, deltas: &[i64]) -> (Result<(), Error>, track::Producer) {
	use crate::transport::poll::Session as _;

	let mut script = Vec::new();
	let mut encoder = crate::coding::Encoder::new(&mut script, version.into());
	lite::Group {
		subscribe: 7,
		key: 5,
		frame_start: 0,
	}
	.encode(&mut encoder, version)
	.unwrap();
	// Before lite-07 every delta is zigzag, the first from 0. Lite-07's frame 0 carries none,
	// sitting at the group's start, so its entry must be that start; later deltas are unsigned.
	for (index, delta) in deltas.iter().enumerate() {
		match (version.has_group_end(), index) {
			(true, 0) => assert_eq!(*delta, 5, "lite-07's frame 0 sits at its group's start"),
			(true, _) => encoder
				.varint(u64::try_from(*delta).expect("a later lite-07 delta must be non-negative"))
				.unwrap(),
			(false, _) => encoder.varint(crate::coding::varint::zigzag(*delta)).unwrap(),
		}
		encoder.bytes(b"frame").unwrap();
	}
	let session = crate::lite::test_transport::ScriptedSession::eof(script);
	let subscriber = Subscriber::new(SubscriberConfig {
		link: None,
		runtime: crate::clock::sim(),
		session: crate::driver::Transport::new(session.clone()),
		origin: origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce(),
		recv_bandwidth: None,
		version,
		peer_setup: crate::lite::PeerSetup::new(false, crate::transport::Address::Setup),
		peer_node: crate::NodeId::TEST_PEER,
		cost: None,
		going_away: Default::default(),
		auth: crate::auth::Link::new(false),
		announces: Default::default(),
		announce_bytes: Default::default(),
		tracks: Default::default(),
		viewers: Default::default(),
	});

	// Lite-05/06 copies are scale-less: their frames take their group's key.
	let (info, before) = match version.has_group_end() {
		true => (crate::track::Info::timed(), Timestamp::from_millis(before).unwrap()),
		false => (crate::track::Info::default(), Timestamp::unscaled(4)),
	};
	let track = track::Producer::new(std::sync::Arc::new(crate::broadcast::Info::default()), "video", info);
	let mut group = track.create_empty(4u64.into()).unwrap();
	group.write_frame(Frame::new(before, &b"before"[..])).unwrap();
	group.finish().unwrap();
	subscriber.subscribes.lock().insert(
		7,
		TrackEntry::accepted(
			track.clone(),
			lite::Framing {
				timescale: Some(Timescale::MILLI),
				ietf: None,
				compressed: false,
				length_first: false,
			},
			Default::default(),
		),
	);

	let (_, recv) = session.open_bi(Default::default()).await.unwrap();
	let mut group = GroupRecv::new(
		subscriber,
		Reader::new(crate::transport::boxed::RecvStream::new(recv), version),
	);
	let res = kio::wait(|waiter| group.poll_serve(waiter)).await;
	(res, track)
}

/// Lite-05/06 timestamps may be send times, so a copy drops them: a group that "rewinds" is
/// kept at its wire sequence, and each frame takes that key.
#[kio::test]
async fn a_lite06_copy_ignores_received_timestamps() {
	for version in [Version::Lite05, Version::Lite06] {
		// Frame 0 at 500ms, before group 4's 1000ms.
		let (res, track) = receive_group(version, &[500, -400, 1 << 40]).await;
		res.unwrap_or_else(|err| panic!("{version}: {err:?}"));
		assert!(track.closed().now_or_never().is_none(), "{version}");
		let mut group = track.consume().peek_group(5).unwrap();
		for _ in 0..3 {
			let frame = group.read_frame().now_or_never().unwrap().unwrap().unwrap();
			assert_eq!(frame.payload.as_ref(), b"frame", "{version}");
			assert_eq!(frame.timestamp, Timestamp::unscaled(5), "{version}");
		}
	}
}

/// Lite-07 timestamps are media time, so a received group is checked like a local
/// write and one that rewinds is refused.
#[kio::test]
async fn a_lite07_rewind_is_refused() {
	// Frame 0 at group 5's start, 5ms, before group 4's 1000ms.
	let (res, _track) = receive_group(Version::Lite07, &[5]).await;
	assert!(
		matches!(res, Err(Error::Stream(crate::StreamError::TimestampMismatch))),
		"{res:?}"
	);
}

/// A received lite-07 timestamp past 2^61 - 1 is refused, so a relay never holds one that
/// moq-transport could not carry as a Object ID.
#[kio::test]
async fn a_received_timestamp_past_2_61_is_refused() {
	let max: i64 = (1 << 61) - 1;
	// Lite-07's frame 0 sits at group 5's start, so the second frame reaches the limit.
	let (res, track) = receive_after(Version::Lite07, 4, &[5, max - 5]).await;
	res.unwrap();
	let mut group = track.consume().peek_group(5).unwrap();
	group.read_frame().now_or_never().unwrap().unwrap().unwrap();
	let frame = group.read_frame().now_or_never().unwrap().unwrap().unwrap();
	assert_eq!(frame.timestamp.value(), max as u64);
	let (res, _) = receive_after(Version::Lite07, 4, &[5, max - 4]).await;
	assert!(matches!(res, Err(Error::BoundsExceeded(_))), "{res:?}");
}

/// Lite-05/06: an idle copy judges the gap after its cache by SUBSCRIBE_START, whichever
/// lands first. A descending track's newest group overtaking the START waits for it,
/// rather than reading as a feed that skipped past the cache.
#[test]
fn an_idle_copy_judges_the_gap_by_the_start() {
	for header_first in [true, false] {
		let mut track = track::Producer::new(
			std::sync::Arc::new(crate::broadcast::Info::default()),
			"video",
			crate::track::Info::timed(),
		);
		let mut cached = track.create_empty(group::Info { start: 0 }).unwrap();
		cached.write_frame(Frame::new(cached.key_time(), &b"0"[..])).unwrap();
		cached.finish().unwrap();
		track.set_idle();
		let mut entry = TrackEntry::accepted(track.clone(), Default::default(), Default::default());

		// The route resends from the cached head, newest first.
		if header_first {
			entry.answered(None, Some(Position::group(3)));
			assert!(!track.is_live(), "the header waits for the start");
			entry.answered(Some(0), None);
		} else {
			entry.answered(Some(0), None);
			assert!(!track.is_live(), "the start waits for a group");
			entry.answered(None, Some(Position::group(3)));
		}
		let mut newest = track.create_empty(group::Info { start: 3 }).unwrap();
		newest
			.write_frame(Frame::new(Timestamp::from_millis(300).unwrap(), &b"3"[..]))
			.unwrap();
		newest.finish().unwrap();
		assert!(track.is_live(), "header first: {header_first}");

		let subscription = crate::track::Subscription::default()
			.with_max(std::time::Duration::from_secs(10))
			.with_range(0..);
		let mut reader = track.subscribe(subscription);
		let mut keys = Vec::new();
		while let Poll::Ready(Ok(Some(group))) = reader.poll_recv_group(&kio::Waiter::noop()) {
			keys.push(group.start);
		}
		keys.sort();
		assert_eq!(keys, [0, 3], "header first: {header_first}");
	}
}

/// An idle copy that resubscribes gets its newest cached group again. That stream only
/// duplicates the cache, but lite-07's SUBSCRIBE_END still counts it, so the tail must
/// too, or the subscription waits out the grace before it ends.
#[kio::test]
async fn a_duplicate_group_stream_still_counts_toward_the_end() {
	use crate::transport::poll::Session as _;

	let version = Version::Lite07;
	let mut script = Vec::new();
	lite::Group {
		subscribe: 7,
		key: 3,
		frame_start: 0,
	}
	.encode(&mut crate::coding::Encoder::new(&mut script, version.into()), version)
	.unwrap();
	let session = crate::lite::test_transport::ScriptedSession::eof(script);
	let clock = crate::clock::Deadlines::new(crate::clock::Instant::now());
	let subscriber = Subscriber::new(SubscriberConfig {
		link: None,
		runtime: clock.clone(),
		session: crate::driver::Transport::new(session.clone()),
		origin: origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce(),
		recv_bandwidth: None,
		version,
		peer_setup: crate::lite::PeerSetup::new(false, crate::transport::Address::Setup),
		peer_node: crate::NodeId::TEST_PEER,
		cost: None,
		going_away: Default::default(),
		auth: crate::auth::Link::new(false),
		announces: Default::default(),
		announce_bytes: Default::default(),
		tracks: Default::default(),
		viewers: Default::default(),
	});

	let track = track::Producer::new(
		std::sync::Arc::new(crate::broadcast::Info::default()),
		"video",
		crate::track::Info::timed(),
	);
	let mut cached = track.create_empty(group::Info { start: 3 }).unwrap();
	cached.write_frame(Frame::new(cached.key_time(), &b"x"[..])).unwrap();
	cached.finish().unwrap();
	let tail = kio::Producer::new(Tail::default());
	subscriber.subscribes.lock().insert(
		7,
		TrackEntry::accepted(
			track.clone(),
			lite::Framing {
				timescale: Some(Timescale::MILLI),
				ietf: None,
				compressed: false,
				length_first: false,
			},
			tail.clone(),
		),
	);

	let (_, recv) = session.open_bi(Default::default()).await.unwrap();
	let mut group = GroupRecv::new(
		subscriber,
		Reader::new(crate::transport::boxed::RecvStream::new(recv), version),
	);
	let res = kio::wait(|waiter| group.poll_serve(waiter)).await;
	assert!(matches!(res, Err(Error::Duplicate)), "{res:?}");
	drop(group);

	// SUBSCRIBE_END counted one stream: the tail settles without the clock moving.
	let mut settle = Settle::new(&clock, tail.consume());
	assert!(
		settle
			.poll(&kio::Waiter::noop(), |tail, _| tail.streams() >= 1)
			.is_ready()
	);
}

/// A duplicate of a whole copy the cache already holds accounts for the copy's span, which its
/// own GROUP_END would have: the publisher names none of those starts again. The span is read
/// from whichever copy finished the group, even beside a fetched head still open.
#[kio::test]
async fn a_duplicate_of_a_whole_cached_copy_accounts_its_span() {
	use crate::transport::poll::Session as _;

	for beside_a_head in [false, true] {
		let version = Version::Lite07;
		let frame_start = u64::from(beside_a_head);
		let mut script = Vec::new();
		lite::Group {
			subscribe: 7,
			key: 3,
			frame_start,
		}
		.encode(&mut crate::coding::Encoder::new(&mut script, version.into()), version)
		.unwrap();
		let session = crate::lite::test_transport::ScriptedSession::eof(script);
		let clock = crate::clock::Deadlines::new(crate::clock::Instant::now());
		let subscriber = Subscriber::new(SubscriberConfig {
			link: None,
			runtime: clock.clone(),
			session: crate::driver::Transport::new(session.clone()),
			origin: origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce(),
			recv_bandwidth: None,
			version,
			peer_setup: crate::lite::PeerSetup::new(false, crate::transport::Address::Setup),
			peer_node: crate::NodeId::TEST_PEER,
			cost: None,
			going_away: Default::default(),
			auth: crate::auth::Link::new(false),
			announces: Default::default(),
			announce_bytes: Default::default(),
			tracks: Default::default(),
			viewers: Default::default(),
		});

		let track = track::Producer::new(
			std::sync::Arc::new(crate::broadcast::Info::default()),
			"video",
			crate::track::Info::timed(),
		);
		let dynamic = track.requests();
		let mut cached = track.create_empty(group::Info { start: 3 }).unwrap();
		cached.start_at(frame_start).unwrap();
		cached.write_frame(Frame::new(cached.key_time(), &b"x"[..])).unwrap();
		// A fetched head from frame 0, still open beside the live copy from frame 1.
		let mut _head = None;
		if beside_a_head {
			let _fetch = track.consume().fetch_group(3, None);
			let request = dynamic.requested_fill_group().await.unwrap();
			let mut head = request
				.accept(crate::track::Info::timed())
				.unwrap()
				.expect("a fresh group");
			head.write_frame(Frame::new(head.key_time(), &b"snapshot"[..])).unwrap();
			_head = Some(head);
		}
		cached.finish_at(6).unwrap();
		let tail = kio::Producer::new(Tail::default());
		subscriber.subscribes.lock().insert(
			7,
			TrackEntry::accepted(
				track.clone(),
				lite::Framing {
					timescale: Some(Timescale::MILLI),
					ietf: None,
					compressed: false,
					length_first: false,
				},
				tail.clone(),
			),
		);

		let (_, recv) = session.open_bi(Default::default()).await.unwrap();
		let mut group = GroupRecv::new(
			subscriber,
			Reader::new(crate::transport::boxed::RecvStream::new(recv), version),
		);
		let res = kio::wait(|waiter| group.poll_serve(waiter)).await;
		assert!(matches!(res, Err(Error::Duplicate)), "{beside_a_head}: {res:?}");
		drop(group);
		assert!(
			tail.read().covers(3..6),
			"{beside_a_head}: the copy's span is accounted"
		);
	}
}

/// A lite-07 re-offer can overtake the reset of the stream it replaces: its stream waits,
/// unread, until that copy settles. It is discarded once the copy finishes, accounting for
/// the span a whole copy holds, and takes the group once the copy fails, continuing the
/// reads of that copy.
#[kio::test]
async fn a_duplicate_of_an_arriving_copy_waits_for_it_to_settle() {
	use crate::transport::poll::Session as _;

	for first_fails in [false, true] {
		let version = Version::Lite07;
		let mut script = Vec::new();
		let mut encoder = crate::coding::Encoder::new(&mut script, version.into());
		lite::Group {
			subscribe: 7,
			key: 3,
			frame_start: 0,
		}
		.encode(&mut encoder, version)
		.unwrap();
		// Frame 0 carries no delta, sitting at the group's start.
		encoder.bytes(b"first").unwrap();
		encoder.varint(1).unwrap();
		encoder.bytes(b"again").unwrap();
		let session = crate::lite::test_transport::ScriptedSession::eof(script);
		let clock = crate::clock::Deadlines::new(crate::clock::Instant::now());
		let subscriber = Subscriber::new(SubscriberConfig {
			link: None,
			runtime: clock.clone(),
			session: crate::driver::Transport::new(session.clone()),
			origin: origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce(),
			recv_bandwidth: None,
			version,
			peer_setup: crate::lite::PeerSetup::new(false, crate::transport::Address::Setup),
			peer_node: crate::NodeId::TEST_PEER,
			cost: None,
			going_away: Default::default(),
			auth: crate::auth::Link::new(false),
			announces: Default::default(),
			announce_bytes: Default::default(),
			tracks: Default::default(),
			viewers: Default::default(),
		});

		let track = track::Producer::new(
			std::sync::Arc::new(crate::broadcast::Info::default()),
			"video",
			crate::track::Info::timed(),
		);
		let subscription = crate::track::Subscription::default()
			.with_max(std::time::Duration::from_secs(10))
			.with_range(0..);
		let mut reader = track.subscribe(subscription.clone());
		// The original copy, still arriving: one frame in, no end yet.
		let Ok(track::Received::Group(mut first)) = track.create_group_at(group::Info { start: 3 }, 0, 0..0) else {
			panic!("the first copy opens");
		};
		first
			.write_frame(Frame::new(Timestamp::from_millis(300).unwrap(), &b"first"[..]))
			.unwrap();
		let tail = kio::Producer::new(Tail::default());
		subscriber.subscribes.lock().insert(
			7,
			TrackEntry::accepted(
				track.clone(),
				lite::Framing {
					timescale: Some(Timescale::MILLI),
					ietf: None,
					compressed: false,
					length_first: false,
				},
				tail.clone(),
			),
		);

		let (_, recv) = session.open_bi(Default::default()).await.unwrap();
		let mut duplicate = GroupRecv::new(
			subscriber,
			Reader::new(crate::transport::boxed::RecvStream::new(recv), version),
		);
		let waiter = kio::Waiter::noop();
		assert!(duplicate.poll_serve(&waiter).is_pending(), "first fails: {first_fails}");
		assert_eq!(duplicate.state_name(), "Hold", "first fails: {first_fails}");
		// Counted, but not holding the end open while it waits, so the end settles however
		// long the stream of the copy it waits on stalls.
		assert_eq!(tail.read().streams(), 1);
		assert!(!tail.read().is_reading(), "first fails: {first_fails}");
		let mut settle = Settle::new(&clock, tail.consume());
		assert!(settle.poll(&waiter, |tail, _| tail.covers(3..4)).is_ready());

		let mut original = reader.assert_group();
		let frame = original.read_frame().await.unwrap().unwrap();
		assert_eq!(&frame.payload[..], b"first");
		if !first_fails {
			first.finish_at(400).unwrap();
			let res = kio::wait(|waiter| duplicate.poll_serve(waiter)).await;
			assert!(matches!(res, Err(Error::Duplicate)), "{res:?}");
			assert!(original.read_frame().await.unwrap().is_none());
			// The copy finished whole, so the discarded stream accounts for its span too.
			assert!(tail.read().accounted(0..500).eq(std::iter::once(3..400)));
			continue;
		}

		// The reset lands: the reader already handed the original waits on the held stream
		// rather than failing, and continues on it from its frame once it takes the group.
		first.handle().abort(Error::Stream(crate::StreamError::Cancel)).unwrap();
		assert!(original.poll_read_frame(&waiter).is_pending());
		let res = kio::wait(|waiter| duplicate.poll_serve(waiter)).await;
		assert!(res.is_ok(), "{res:?}");
		assert_eq!(&original.read_frame().await.unwrap().unwrap().payload[..], b"again");
		assert!(original.read_frame().await.unwrap().is_none());
		// One that had not reached it reads the re-offer whole.
		let mut later = track.subscribe(subscription);
		let mut group = later.assert_group();
		assert_eq!(group.start, 3);
		assert_eq!(&group.read_frame().await.unwrap().unwrap().payload[..], b"first");
		assert_eq!(&group.read_frame().await.unwrap().unwrap().payload[..], b"again");
		assert!(group.read_frame().await.unwrap().is_none());
	}
}

/// Inflation happens on demand, while the Group Stream may still be waiting for another frame or FIN.
#[kio::test]
async fn lazy_inflation_stops_the_open_group_stream() {
	use crate::transport::poll::Session as _;

	enum Waiting {
		Frame,
		Fin,
		Payload,
	}
	let version = Version::Lite07;
	for (declared, waiting) in [(1, Waiting::Frame), (3, Waiting::Fin), (1, Waiting::Payload)] {
		let mut script = Vec::new();
		let mut enc = crate::coding::Encoder::new(&mut script, version.into());
		lite::DataType::Group.encode(&mut enc, version).unwrap();
		lite::Group {
			subscribe: 7,
			key: 0,
			frame_start: 0,
		}
		.encode(&mut enc, version)
		.unwrap();
		// A non-final stored DEFLATE block with two payload bytes.
		let slice = [0, 2, 0, 253, 255, 1, 2];
		enc.varint(slice.len() as u64 + 1).unwrap();
		enc.varint(declared).unwrap();
		script.extend_from_slice(&slice);
		match waiting {
			Waiting::Frame => {}
			Waiting::Fin => script.extend_from_slice(&[0, 1]),
			Waiting::Payload => script.extend_from_slice(&[8, 2, slice[0]]),
		}
		let session = crate::lite::test_transport::ScriptedSession::new(script);
		let subscriber = pipelining(crate::driver::Transport::new(session.clone()), version);
		let info = crate::track::Info::default().with_compression(crate::track::Compression::Deflate);
		let framing = lite::Framing::new(&info, version);
		let track = track::Producer::new(Arc::new(crate::broadcast::Info::default()), "video", info);
		let mut reader = track.subscribe(crate::track::Subscription::default().with_range(0..));
		subscriber
			.subscribes
			.lock()
			.insert(7, TrackEntry::accepted(track, framing, Default::default()));
		let (_, recv) = session.open_bi(Default::default()).await.unwrap();
		let reader_stream = Reader::new(crate::transport::boxed::RecvStream::new(recv), version);
		let uni = UniServe {
			subscriber,
			state: UniState::Start { reader: reader_stream },
		};
		// No more transport events arrive. Only the failed read can wake the receiver.
		let receiving = kio::clock::sim::spawn(kio::Pending::new(uni));
		let mut group = reader.recv_group().await.unwrap().unwrap();
		if matches!(waiting, Waiting::Payload) {
			// Frame 1 now owns the writer. Its tail, GROUP_END and FIN are buffered by the
			// time the receiver wakes, but the scripted transport sends no wake of its own.
			session.push(&slice[1..]);
			session.push(&[0, 1]);
			session.close(crate::lite::test_transport::Close::Fin);
		}
		assert!(matches!(group.read_frame().await, Err(Error::WrongSize)));
		receiving.await.unwrap();
		assert!(matches!(
			group.poll_closed(&kio::Waiter::noop()),
			Poll::Ready(Err(Error::WrongSize))
		));
		assert_eq!(session.log.stops(), [0x37]);
	}
}

/// A stream reset to make room for a higher-priority one ends its group with the reset's
/// code on every version: the frames that arrived stay, and no later stream continues it.
#[kio::test]
async fn a_group_reset_to_make_room_ends() {
	use crate::lite::test_transport::{Close, ScriptedSession};
	use crate::transport::poll::Session as _;

	for version in [Version::Lite06, Version::Lite07] {
		let length_first = version == Version::Lite07;
		let framing = lite::Framing {
			timescale: Some(Timescale::MILLI),
			ietf: None,
			compressed: false,
			length_first,
		};
		let mut script = Vec::new();
		let mut encoder = crate::coding::Encoder::new(&mut script, version.into());
		lite::Group {
			subscribe: 7,
			key: 3,
			frame_start: 0,
		}
		.encode(&mut encoder, version)
		.unwrap();
		// Frame 0 whole, then frame 1 cut after three bytes.
		for (delta, payload, sent) in [(3, &b"zero"[..], 4), (10, &b"onetwo!"[..], 3)] {
			let mut encoder = crate::coding::Encoder::new(&mut script, version.into());
			if length_first {
				encoder.varint(payload.len() as u64 + 1).unwrap();
				// Lite-07's frame 0 carries no delta, sitting at the group's start; an earlier
				// version keys the group by it.
				if delta != 3 {
					encoder.varint(delta as u64).unwrap();
				}
			} else {
				encoder.varint(crate::coding::varint::zigzag(delta)).unwrap();
				encoder.varint(payload.len() as u64).unwrap();
			}
			script.extend_from_slice(&payload[..sent]);
		}
		let session = ScriptedSession::new(script);
		let clock = crate::clock::Deadlines::new(crate::clock::Instant::now());
		let subscriber = Subscriber::new(SubscriberConfig {
			link: None,
			runtime: clock.clone(),
			session: crate::driver::Transport::new(session.clone()),
			origin: origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce(),
			recv_bandwidth: None,
			version,
			peer_setup: crate::lite::PeerSetup::new(false, crate::transport::Address::Setup),
			peer_node: crate::NodeId::TEST_PEER,
			cost: None,
			going_away: Default::default(),
			auth: crate::auth::Link::new(false),
			announces: Default::default(),
			announce_bytes: Default::default(),
			tracks: Default::default(),
			viewers: Default::default(),
		});
		let track = track::Producer::new(
			std::sync::Arc::new(crate::broadcast::Info::default()),
			"video",
			copy_info(version),
		);
		let subscription = crate::track::Subscription::default()
			.with_max(std::time::Duration::from_secs(10))
			.with_range(0..);
		let mut reader = track.subscribe(subscription);
		let tail = kio::Producer::new(Tail::default());
		subscriber
			.subscribes
			.lock()
			.insert(7, TrackEntry::accepted(track.clone(), framing, tail.clone()));

		let (_, recv) = session.open_bi(Default::default()).await.unwrap();
		let mut stream = GroupRecv::new(
			subscriber.clone(),
			Reader::new(crate::transport::boxed::RecvStream::new(recv), version),
		);
		assert!(stream.poll_serve(&kio::Waiter::noop()).is_pending(), "{version:?}");
		let mut group = reader.assert_group();
		assert_eq!(group.start, 3);
		let read = group.read_frame().await.unwrap().unwrap();
		assert_eq!(&read.payload[..], b"zero", "{version:?}");

		session.close(Close::ResetStream(crate::StreamError::TooFarBehind.to_code()));
		let res = kio::wait(|waiter| stream.poll_serve(waiter)).await;
		assert!(res.is_err(), "{version:?}: {res:?}");
		let read = group.read_frame().await;
		assert!(
			matches!(read, Err(Error::Stream(crate::StreamError::TooFarBehind))),
			"{version:?}: {read:?}"
		);
		assert!(
			!tail.read().is_reading(),
			"{version:?}: the reset stream lets go of the end"
		);
	}
}

/// A SUBSCRIBE_END below a group already received contradicts that group. lite-05
/// specified an inclusive end, and `@moq/net` 0.1.3 to 0.1.9 sent one, so there the FIN
/// ends the track instead; later drafts abort the track.
#[kio::test]
async fn a_subscribe_end_below_a_received_group() {
	for version in [Version::Lite05, Version::Lite06, Version::Lite07] {
		let mut responses = Vec::new();
		lite::SubscribeResponse::Start(start_answer(version, None))
			.encode(
				&mut crate::coding::Encoder::new(&mut responses, version.into()),
				version,
			)
			.unwrap();
		lite::SubscribeResponse::End(lite::SubscribeEnd { group: 2 })
			.encode(
				&mut crate::coding::Encoder::new(&mut responses, version.into()),
				version,
			)
			.unwrap();
		let session = crate::lite::test_transport::ScriptedSession::eof(responses);
		let subscriber = Subscriber::new(SubscriberConfig {
			link: None,
			runtime: crate::clock::sim(),
			session: crate::driver::Transport::new(session.clone()),
			origin: origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce(),
			recv_bandwidth: None,
			version,
			peer_setup: crate::lite::PeerSetup::new(false, crate::transport::Address::Setup),
			peer_node: crate::NodeId::TEST_PEER,
			cost: None,
			going_away: Default::default(),
			auth: crate::auth::Link::new(false),
			announces: Default::default(),
			announce_bytes: Default::default(),
			tracks: Default::default(),
			viewers: Default::default(),
		});
		let serve = TrackServe {
			validity: Default::default(),
			route: None,
			source: None,
			subscriber,
			path: Path::from_static("room"),
			identity: None,
			node: None,
			name: "video".to_string(),
			meta: false,
			share: None,
			told: None,
		};
		let broadcast = crate::broadcast::Info::new().produce();
		let request = broadcast.reserve_track("video").unwrap();
		let serving = ServeLoop::new(&serve, request, crate::track::Info::timed());
		let mut group = serving.serving.create_empty(group::Info { start: 2 }).unwrap();
		group
			.write_frame(Frame::new(group.key_time(), b"2".as_slice()))
			.unwrap();
		group.finish().unwrap();
		let mut reader = broadcast
			.consume()
			.track("video")
			.unwrap()
			.subscribe(None)
			.await
			.unwrap();
		let gate = serve.gate();
		let mut running = TrackServeRun {
			serve,
			state: TrackRunState::Serve(serving),
			gate,
			datagrams: None,
			finished: None,
		};
		// The finished copy stays for its reader, serving fetches: the subscription is what
		// ends.
		kio::wait(|waiter| {
			let _ = poll_run(&mut running, waiter);
			match running.state {
				TrackRunState::Done => Poll::Ready(()),
				_ => Poll::Pending,
			}
		})
		.await;

		let end = loop {
			match reader.recv_group().await {
				Ok(Some(_)) => continue,
				end => break end.map(|group| group.map(|group| group.start)),
			}
		};
		match version {
			Version::Lite05 => assert!(matches!(end, Ok(None)), "{version:?}: {end:?}"),
			_ => assert!(matches!(end, Err(Error::ProtocolViolation)), "{version:?}: {end:?}"),
		}
	}
}

/// A lite-05 SUBSCRIBE_END, which may be inclusive, bounds the drained copy where it says when
/// the copy reached the group below it (or it ends at 0), and otherwise just past the group it
/// names, not past the highest group received: the groups up to it stay fetchable upstream.
#[kio::test]
async fn a_lite05_end_past_the_feed_bounds_the_drained_copy() {
	// The group the feed carried, the end its publisher sent, and where the copy ends.
	for (carried, sent, ends) in [(Some(2), 6, 7), (Some(5), 6, 6), (None, 0, 0)] {
		lite05_end_bounds_the_drained_copy(carried, sent, ends).await;
	}
}

async fn lite05_end_bounds_the_drained_copy(carried: Option<u64>, sent: u64, ends: u64) {
	let version = Version::Lite05;
	let mut responses = Vec::new();
	for response in [
		lite::SubscribeResponse::Start(start_answer(version, None)),
		lite::SubscribeResponse::End(lite::SubscribeEnd { group: sent }),
	] {
		response
			.encode(
				&mut crate::coding::Encoder::new(&mut responses, version.into()),
				version,
			)
			.unwrap();
	}
	let session = crate::lite::test_transport::ScriptedSession::eof(responses);
	let serve = serve_over(session, version);
	let broadcast = crate::broadcast::Info::new().produce();
	let request = broadcast.reserve_track("video").unwrap();
	let serving = ServeLoop::new(&serve, request, crate::track::Info::default());
	if let Some(carried) = carried {
		let mut group = serving.serving.create_empty(group::Info { start: carried }).unwrap();
		group
			.write_frame(Frame::new(crate::Timestamp::unscaled(carried), b"g".as_slice()))
			.unwrap();
		group.finish().unwrap();
	}
	let track = broadcast.consume().track("video").unwrap();
	// A reader keeps the copy wanted, so the run ends by draining rather than idling.
	let _reader = track.clone().subscribe(None).await.unwrap();
	let gate = serve.gate();
	let mut running = TrackServeRun {
		serve,
		state: TrackRunState::Serve(serving),
		gate,
		datagrams: None,
		finished: None,
	};
	kio::wait(|waiter| {
		let _ = poll_run(&mut running, waiter);
		match running.state {
			TrackRunState::Done => Poll::Ready(()),
			_ => Poll::Pending,
		}
	})
	.await;
	assert_eq!(track.final_key(), Some(ends), "{carried:?} then END({sent})");
}

/// Answer a SUBSCRIBE under another identity with a finished, empty track, but only read the
/// answer after `retire` changed its source's selection, then return what the reader got.
async fn answer_after(
	version: Version,
	retire: impl FnOnce(&mut crate::model::TestSelection),
) -> Option<Result<Option<u64>, Error>> {
	let session = crate::lite::test_transport::ScriptedSession::new(Vec::new());
	let subscriber = Subscriber::new(SubscriberConfig {
		link: None,
		runtime: crate::clock::sim(),
		session: crate::driver::Transport::new(session.clone()),
		origin: origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce(),
		recv_bandwidth: None,
		version,
		peer_setup: crate::lite::PeerSetup::new(false, crate::transport::Address::Setup),
		peer_node: crate::NodeId::TEST_PEER,
		cost: None,
		going_away: Default::default(),
		auth: crate::auth::Link::new(false),
		announces: Default::default(),
		announce_bytes: Default::default(),
		tracks: Default::default(),
		viewers: Default::default(),
	});
	let mut selection = crate::model::TestSelection::new();
	let serve = TrackServe {
		validity: selection.validity(),
		route: None,
		source: None,
		subscriber,
		path: Path::from_static("room"),
		identity: None,
		node: None,
		name: "video".to_string(),
		meta: false,
		share: None,
		told: None,
	};
	let broadcast = crate::broadcast::Info::new().produce();
	let request = broadcast.reserve_track("video").unwrap();
	let serving = ServeLoop::new(&serve, request, crate::track::Info::timed());
	let mut reader = broadcast
		.consume()
		.track("video")
		.unwrap()
		.subscribe(None)
		.await
		.unwrap();
	let gate = serve.gate();
	let mut running = TrackServeRun {
		serve,
		state: TrackRunState::Serve(serving),
		gate,
		datagrams: None,
		finished: None,
	};
	assert!(kio::Task::poll(&mut running, &kio::Waiter::noop()).is_pending());

	let mut answer = Vec::new();
	let mut encoder = crate::coding::Encoder::new(&mut answer, version.into());
	lite::SubscribeResponse::Start(start_answer(version, None))
		.encode(&mut encoder, version)
		.unwrap();
	lite::SubscribeResponse::End(lite::SubscribeEnd { group: 0 })
		.encode(&mut encoder, version)
		.unwrap();
	session.push(&answer);
	retire(&mut selection);
	let _ = kio::Task::poll(&mut running, &kio::Waiter::noop());

	reader
		.recv_group()
		.now_or_never()
		.map(|res| res.map(|group| group.map(|group| group.start)))
}

/// An answer read only after another identity took the path may be that identity's,
/// so the replacement refuses the subscription instead, as does a withdrawal followed
/// by a new announcement.
#[kio::test]
async fn an_answer_read_after_a_replacement_is_refused() {
	for version in [Version::Lite05, Version::Lite06, Version::Lite07] {
		let res = answer_after(version, |selection| selection.replace()).await;
		assert!(
			matches!(res, Some(Err(Error::Stream(crate::StreamError::Unroutable)))),
			"{version:?}: {res:?}"
		);
		let res = answer_after(version, |selection| {
			selection.withdraw();
			selection.replace();
		})
		.await;
		assert!(
			matches!(res, Some(Err(Error::Stream(crate::StreamError::Unroutable)))),
			"{version:?}: {res:?}"
		);
	}
}

/// A withdrawal alone leaves the SUBSCRIBE to its answer: the publisher concludes a
/// subscription in flight, so a track that finished as its broadcast ended arrives whole.
#[kio::test]
async fn an_answer_read_after_a_withdrawal_is_kept() {
	for version in [Version::Lite05, Version::Lite06, Version::Lite07] {
		let res = answer_after(version, |selection| selection.withdraw()).await;
		match version {
			// Its end may be inclusive, so only the FIN ends the copy.
			Version::Lite05 => assert!(res.is_none(), "{version:?}: {res:?}"),
			_ => assert!(matches!(res, Some(Ok(None))), "{version:?}: {res:?}"),
		}
	}
}

/// Lite-07's SUBSCRIBE_START says where the track is, so a reader knows its largest
/// frame before any group arrives. The FIN with no SUBSCRIBE_END then aborts the track,
/// and the stream ends with it.
#[kio::test]
async fn subscribe_start_reports_the_largest() {
	let version = Version::Lite07;
	let largest = track::Position { group: 4, frame: 2 };
	let mut responses = Vec::new();
	lite::SubscribeResponse::Start(lite::SubscribeStart {
		id: 0,
		start: Some(4),
		largest: lite::Edge::Largest(lite::Largest {
			position: largest,
			ended: true,
		}),
	})
	.encode(
		&mut crate::coding::Encoder::new(&mut responses, version.into()),
		version,
	)
	.unwrap();
	let session = crate::lite::test_transport::ScriptedSession::eof(responses);
	let subscriber = Subscriber::new(SubscriberConfig {
		link: None,
		runtime: crate::clock::sim(),
		session: crate::driver::Transport::new(session.clone()),
		origin: origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce(),
		recv_bandwidth: None,
		version,
		peer_setup: crate::lite::PeerSetup::new(false, crate::transport::Address::Setup),
		peer_node: crate::NodeId::TEST_PEER,
		cost: None,
		going_away: Default::default(),
		auth: crate::auth::Link::new(false),
		announces: Default::default(),
		announce_bytes: Default::default(),
		tracks: Default::default(),
		viewers: Default::default(),
	});
	let serve = TrackServe {
		validity: Default::default(),
		route: None,
		source: None,
		subscriber,
		path: Path::from_static("room"),
		identity: None,
		node: None,
		name: "video".to_string(),
		meta: false,
		share: None,
		told: None,
	};
	let broadcast = crate::broadcast::Info::new().produce();
	let request = broadcast.reserve_track("video").unwrap();
	let serving = ServeLoop::new(&serve, request, crate::track::Info::timed());
	let mut reader = broadcast
		.consume()
		.track("video")
		.unwrap()
		.subscribe(None)
		.await
		.unwrap();
	let gate = serve.gate();
	let mut running = TrackServeRun {
		serve,
		state: TrackRunState::Serve(serving),
		gate,
		datagrams: None,
		finished: None,
	};
	kio::wait(|waiter| kio::Task::poll(&mut running, waiter)).await;

	// Recorded as ended, so a relay serving this copy says so in its own SUBSCRIBE_START.
	assert!(reader.largest_finished(largest));
	assert_eq!(reader.largest().await, Some(largest));
	assert_eq!(reader.largest().await, None, "the stream ends with the aborted track");
	assert!(matches!(reader.recv_group().await, Err(Error::ProtocolViolation)));
}

/// Every lite-07 SUBSCRIBE_START says where the track is, so one answering a range after
/// the copy went live still moves its largest, and whether its group ended there, which a
/// relay serving the copy forwards in its own SUBSCRIBE_STARTs.
#[kio::test]
async fn a_later_subscribe_start_moves_the_largest() {
	let (serve, mut serving, _tail, _broadcast) = lite07_serving(Duration::from_millis(500)).await;
	let bounded = |start, end| lite::Range {
		start: Some(lite::Anchor::Time(start)),
		end: Some(lite::Anchor::Time(end)),
		..lite::Range::OPEN
	};
	let Sub::Active(active) = &mut serving.sub else {
		unreachable!("the helper opens a subscription");
	};
	active.live = lite::LiveRanges::new(Version::Lite07, &[bounded(0, 1000), bounded(1000, 2000)]);
	let reader = serving.serving.subscribe(track::Subscription::default());
	for (id, position, ended) in [
		(0, track::Position { group: 4, frame: 2 }, false),
		(1, track::Position { group: 6, frame: 1 }, true),
	] {
		let start = lite::SubscribeStart {
			id,
			start: Some(position.group),
			largest: lite::Edge::Largest(lite::Largest { position, ended }),
		};
		let moved = serving.record_start(&serve, &start).unwrap();
		serving.apply_starts(&serve, start.largest, moved).unwrap();
		assert_eq!(serving.serving.largest(), Some(position), "range {id}");
		assert_eq!(reader.largest_finished(position), ended, "range {id}");
	}
}

/// A relay's idle copy holding group 0 keeps it through an ended upstream's answer, its end
/// first, that says the largest is unknown. An answer that says the track holds nothing, or
/// less than the copy does, still fails the copy and drops what it held.
#[kio::test]
async fn an_ended_answer_keeps_an_idle_copy_unless_it_is_behind() {
	let at = |group, frame| {
		lite::Edge::Largest(lite::Largest {
			position: track::Position { group, frame },
			ended: true,
		})
	};
	for (largest, keeps) in [
		(lite::Edge::Unknown, true),
		(at(0, 1), true),
		(at(72, 0), true),
		(lite::Edge::Empty, false),
		(at(0, 0), false),
	] {
		let (serve, mut serving, _tail, _broadcast) = lite07_serving(Duration::from_millis(500)).await;
		let mut group = serving.serving.create_empty(group::Info { start: 0 }).unwrap();
		for _ in 0..2 {
			group.write_frame(Frame::new(group.key_time(), &b"x"[..])).unwrap();
		}
		group.finish().unwrap();
		serving.serving.set_idle();
		let Sub::Active(active) = &mut serving.sub else {
			unreachable!("the helper opens a subscription");
		};
		let range = lite::Range {
			start: Some(lite::Anchor::Time(0)),
			end: Some(lite::Anchor::Time(5)),
			..lite::Range::OPEN
		};
		active.live = lite::LiveRanges::new(Version::Lite07, &[range]);
		let demand = Subscription::default().with_range(0..6);
		let mut reader = serving.serving.subscribe(demand);

		let end = lite::SubscribeResponse::End(lite::SubscribeEnd { group: 73 });
		serving.apply_response(&serve, end).unwrap();
		let start = lite::SubscribeResponse::Start(lite::SubscribeStart {
			id: 0,
			start: Some(0),
			largest,
		});
		let answered = serving.apply_response(&serve, start);
		let held = serving.serving.consume().peek_group(0).is_some();
		assert_eq!(held, keeps, "{largest:?}");
		if !keeps {
			assert!(
				matches!(answered, Err(Error::MalformedTrack)),
				"{largest:?}: {answered:?}"
			);
			continue;
		}
		answered.unwrap();
		let skip = lite::SubscribeResponse::Skip(lite::SubscribeSkip { groups: 1..6 });
		serving.apply_response(&serve, skip).unwrap();
		let noop = kio::Waiter::noop();
		assert!(
			matches!(reader.poll_recv_group(&noop), Poll::Ready(Ok(Some(group))) if group.start == 0),
			"{largest:?}"
		);
	}
}

/// A lite-07 subscription's serve loop with an active SUBSCRIBE under the max age `budget`,
/// its broadcast, and the tail it accounts on.
async fn lite07_serving(budget: Duration) -> (TrackServe, ServeLoop, kio::Producer<Tail>, crate::broadcast::Producer) {
	serving_at(Version::Lite07, budget).await
}

/// [`lite07_serving`] on `version`.
async fn serving_at(
	version: Version,
	budget: Duration,
) -> (TrackServe, ServeLoop, kio::Producer<Tail>, crate::broadcast::Producer) {
	serving_over(
		crate::lite::test_transport::ScriptedSession::new(Vec::new()),
		version,
		budget,
	)
	.await
}

/// [`serving_at`] over `session`, whose first stream carries the SUBSCRIBE.
async fn serving_over(
	session: crate::lite::test_transport::ScriptedSession,
	version: Version,
	budget: Duration,
) -> (TrackServe, ServeLoop, kio::Producer<Tail>, crate::broadcast::Producer) {
	let subscriber = Subscriber::new(SubscriberConfig {
		link: None,
		runtime: crate::clock::sim(),
		session: crate::driver::Transport::new(session.clone()),
		origin: origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce(),
		recv_bandwidth: None,
		version,
		peer_setup: crate::lite::PeerSetup::new(false, crate::transport::Address::Setup),
		peer_node: crate::NodeId::TEST_PEER,
		cost: None,
		going_away: Default::default(),
		auth: crate::auth::Link::new(false),
		announces: Default::default(),
		announce_bytes: Default::default(),
		tracks: Default::default(),
		viewers: Default::default(),
	});
	let serve = TrackServe {
		validity: Default::default(),
		route: None,
		source: None,
		subscriber,
		path: Path::from_static("room"),
		identity: None,
		node: None,
		name: "video".to_string(),
		meta: false,
		share: None,
		told: None,
	};
	let broadcast = crate::broadcast::Info::new().produce();
	let request = broadcast.reserve_track("video").unwrap();
	let mut serving = ServeLoop::new(&serve, request, crate::track::Info::timed());
	let tail = kio::Producer::new(Tail::default());
	serving.sub = Sub::Active(SubStream {
		answers: Default::default(),
		order: crate::track::Order::Descending,
		stream: Stream::open(&crate::driver::Transport::new(session.clone()), version)
			.await
			.unwrap()
			.into(),
		id: 0,
		max_delay: Some(budget),
		drop_budget: Some(budget),
		stale_cap: None,
		start: None,
		priority: 0,
		requested: None,
		requested_cap: None,
		reopened: false,
		live: lite::LiveRanges::new(version, &[lite::Range::OPEN]),
		demand: Some(Subscription::default()),
		fill_ids: Default::default(),
		probe_ids: Default::default(),
		fill_groups: Default::default(),
		tail: tail.clone(),
		started: None,
		went_live: false,
		finishing: None,
		parked: false,
		starts: Default::default(),
		join_budgets: Default::default(),
		asked: Default::default(),
		withdrawn: Default::default(),
		doubts: Default::default(),
		declared: None,
		end: None,
		wanted: None,
		held: None,
		fed_dirty: true,
		unanswered: None,
		_working: crate::session::Work::default().start(),
	});
	(serve, serving, tail, broadcast)
}

/// A publisher that answers a bounded history range while it withholds the default live join
/// asked before it still owes the live edge: its copy counts a live group as owed, which moves
/// the track off a stalled route, though its feed start is resolved and its reads wait only for
/// the history. The join's own answer places it.
#[kio::test]
async fn a_withheld_latest_join_beside_answered_history_owes_the_live_edge() {
	let version = Version::Lite07;
	let start = |id, start, largest| {
		lite::SubscribeResponse::Start(lite::SubscribeStart {
			id,
			start: Some(start),
			largest,
		})
	};
	let answered = start(1, 0, lite::Edge::Unknown);
	let edge = lite::Largest {
		position: Position::group(101),
		ended: false,
	};
	let placed = start(0, 101, lite::Edge::Largest(edge));
	let latest = lite::Range {
		start: Some(lite::Anchor::live(Some(Duration::ZERO))),
		end: None,
		..lite::Range::OPEN
	};
	let history = lite::Range {
		start: Some(lite::Anchor::Time(0)),
		end: Some(lite::Anchor::Time(2)),
		..lite::Range::OPEN
	};
	for (answers, owed) in [
		(vec![answered.clone()], [Some(0), Some(0)]),
		(vec![answered, placed], [None, Some(0)]),
	] {
		let session = crate::lite::test_transport::ScriptedSession::new(encode_responses(version, answers));
		let (serve, mut serving, _tail, _broadcast) = serving_over(session, version, Duration::ZERO).await;
		let Sub::Active(active) = &mut serving.sub else {
			unreachable!("serving_over is active")
		};
		active.live = lite::LiveRanges::new(version, &[latest, history]);
		let _live = serving.serving.subscribe(Subscription::default());
		let _history = serving.serving.subscribe(Subscription::default().with_range(0..3));
		let waiter = kio::Waiter::noop();
		for _ in 0..4 {
			assert!(serving.poll(&serve, &waiter).is_pending());
		}
		let Sub::Active(active) = &serving.sub else {
			panic!("the subscription ended")
		};
		assert_eq!(
			active.feed_start(),
			Some((Some(0), false)),
			"the feed start is resolved"
		);
		assert!(!active.fed().covers(100), "no read waits for group 100");
		let copy = serving.serving.consume();
		assert_eq!([copy.lacking(100), copy.lacking(101)], owed);
	}
}

/// A run no fill owes stays asked while a stream of it still arrives, judged by the copy
/// alone: one the pool evicts mid-stream lets the run go without asking a flight of the
/// group, which nobody here would read.
#[kio::test]
#[expect(clippy::single_range_in_vec_init, reason = "the asked runs are a list, here one")]
async fn a_drained_run_asks_no_flight_for_an_evicted_stream() {
	let (serve, _serving, _tail, _broadcast) = lite07_serving(Duration::from_millis(500)).await;
	let waiter = kio::Waiter::noop();
	let copy = crate::track::Producer::new(
		std::sync::Arc::new(crate::broadcast::Info::default()),
		"video",
		crate::track::Info::default()
			.with_timescale(crate::Timescale::MILLI)
			.with_max_age(None),
	);
	let requests = copy.requests();
	let mut arriving = copy.create_empty(group::Info { start: 0 }).unwrap();
	arriving
		.write_frame(Frame::new(crate::Timestamp::from_millis(0).unwrap(), b"x".as_slice()))
		.unwrap();
	let mut fills = fills::RangeFills::default();
	fills.ask.groups.insert(0..1);
	fills.poll(&serve, &copy, None, true, &waiter).unwrap();
	assert_eq!(
		fills.ask.groups.iter().cloned().collect::<Vec<_>>(),
		[0..1],
		"its stream still arrives"
	);

	copy.evict_expired_group(0);
	assert!(fills.poll(&serve, &copy, None, true, &waiter).unwrap());
	assert!(fills.ask.groups.is_empty(), "the stream ended with its copy");
	assert!(requests.poll_requested_fill(&waiter).is_pending(), "no flight is asked");
	drop(arriving);
}

/// A run no fill owes stays asked for a stream of it still arriving only while someone reads
/// the track: once nobody does, the fills ask for nothing, so the subscription they hold
/// and the copy's linger can end.
#[kio::test]
async fn a_drained_run_goes_once_nobody_reads() {
	let (serve, _serving, _tail, _broadcast) = lite07_serving(Duration::from_millis(500)).await;
	let waiter = kio::Waiter::noop();
	let copy = crate::track::Producer::new(
		std::sync::Arc::new(crate::broadcast::Info::default()),
		"video",
		crate::track::Info::default()
			.with_timescale(crate::Timescale::MILLI)
			.with_max_age(None),
	);
	let mut arriving = copy.create_empty(group::Info { start: 0 }).unwrap();
	arriving
		.write_frame(Frame::new(crate::Timestamp::from_millis(0).unwrap(), b"x".as_slice()))
		.unwrap();
	let mut fills = fills::RangeFills::default();
	fills.ask.groups.insert(0..1);
	assert!(!fills.poll(&serve, &copy, None, true, &waiter).unwrap());
	assert!(!fills.is_empty(), "its stream still arrives for a reader");

	assert!(fills.poll(&serve, &copy, None, false, &waiter).unwrap());
	assert!(fills.is_empty(), "nobody reads the stream still arriving");
	drop(arriving);
}

/// A stale drop of part of a fill's run recovers that part on its own subscription, which
/// takes it out of the copy's ranges at once, though the rest of the run stays asked: the
/// subscription that dropped it never delivers it.
#[kio::test]
#[expect(clippy::single_range_in_vec_init, reason = "the asked runs are a list, here one")]
async fn a_recovered_run_leaves_the_subscription() {
	let (serve, _serving, _tail, _broadcast) = lite07_serving(Duration::from_millis(500)).await;
	let waiter = kio::Waiter::noop();
	let copy = crate::track::Producer::new(
		std::sync::Arc::new(crate::broadcast::Info::default()),
		"video",
		crate::track::Info::default()
			.with_timescale(crate::Timescale::MILLI)
			.with_max_age(None),
	);
	let requests = copy.requests();
	for key in 0..6 {
		let mut group = copy.create_empty(group::Info { start: key }).unwrap();
		group
			.write_frame(Frame::new(
				crate::Timestamp::from_millis(key * 1000).unwrap(),
				b"x".as_slice(),
			))
			.unwrap();
		group.finish().unwrap();
	}
	// From group 0, which a time start names whatever is held, so the reader asks the
	// missing groups straight away rather than looking up where its start falls.
	for key in 0..4 {
		copy.evict_expired_group(key);
	}
	let mut reader = copy
		.subscribe(crate::track::Subscription::default().with_max(None).with_range(0..4))
		.ordered();
	assert!(reader.poll_next_group(&waiter).is_pending(), "groups 0..4 are owed");
	let Poll::Ready(Ok(Some(fill))) = requests.poll_requested_fill(&waiter) else {
		panic!("groups 0..4 are a miss");
	};
	let mut fills = fills::RangeFills::default();
	fills.push(fill);
	assert!(fills.poll(&serve, &copy, None, true, &waiter).unwrap());
	assert_eq!(fills.ask.groups.iter().cloned().collect::<Vec<_>>(), [0..4]);

	fills.refuse(0..2, Refusal::Stale);
	assert!(fills.poll(&serve, &copy, None, true, &waiter).unwrap());
	assert!(fills.recovering(), "0..2 recovered on its own subscription");
	assert_eq!(
		fills.ask.groups.iter().cloned().collect::<Vec<_>>(),
		[2..4],
		"the recovered run is no longer asked"
	);
}

/// A run refused group by group is worked out as often however many groups it has: each pass costs
/// every run the fill owes, so one per refusal would stall the session on a long history.
#[kio::test]
async fn refusals_in_a_row_are_answered_in_one_pass() {
	let (serve, _serving, _tail, _broadcast) = lite07_serving(Duration::from_millis(500)).await;
	let waiter = kio::Waiter::noop();
	let passes = |groups: u64, order: crate::track::Order| {
		let copy = crate::track::Producer::new(
			std::sync::Arc::new(crate::broadcast::Info::default()),
			"video",
			crate::track::Info::default()
				.with_timescale(crate::Timescale::MILLI)
				.with_max_age(None),
		);
		let requests = copy.requests();
		for key in (0..=groups).map(|group| group * 3) {
			let mut group = copy.create_empty(group::Info { start: key }).unwrap();
			group
				.write_frame(Frame::new(crate::Timestamp::from_millis(key).unwrap(), b"x".as_slice()))
				.unwrap();
			group.finish().unwrap();
			copy.skip_groups(key + 1..key + 3);
		}
		for group in 0..groups {
			copy.evict_expired_group(group * 3);
		}
		let range = crate::track::Range::groups(0..groups * 3).with_order(order);
		let mut reader = copy.subscribe(crate::track::Subscription::default().with_ranges([range]));
		assert!(reader.poll_recv_group(&waiter).is_pending(), "the groups are owed");
		let Poll::Ready(Ok(Some(fill))) = requests.poll_requested_fill(&waiter) else {
			panic!("the groups are a miss");
		};
		let mut fills = fills::RangeFills::default();
		fills.push(fill.clone());
		fills.poll(&serve, &copy, None, true, &waiter).unwrap();
		for group in 0..groups {
			fills.refuse(group * 3..group * 3 + 1, Refusal::Passing(crate::StreamError::Cancel));
		}
		assert_eq!(fill.order(), order);
		let before = fill.passes();
		fills.poll(&serve, &copy, None, true, &waiter).unwrap();
		assert_eq!(fill.wanted(), None, "every group is answered");
		fill.passes() - before
	};
	for order in [crate::track::Order::Ascending, crate::track::Order::Descending] {
		assert_eq!(passes(64, order), passes(2, order), "{order:?}");
	}
}

/// Expired groups only declared skips part go upstream as one range, and once the subscription
/// drops each for itself, one recovery asks for them all: a request per group would cost a viewer
/// of a long broadcast's history one stream each.
#[kio::test]
#[expect(clippy::single_range_in_vec_init, reason = "the asked runs are a list, here one")]
async fn expired_groups_between_skips_share_one_recovery() {
	let (serve, _serving, _tail, _broadcast) = lite07_serving(Duration::from_millis(500)).await;
	let waiter = kio::Waiter::noop();
	let copy = crate::track::Producer::new(
		std::sync::Arc::new(crate::broadcast::Info::default()),
		"video",
		crate::track::Info::default()
			.with_timescale(crate::Timescale::MILLI)
			.with_max_age(None),
	);
	let requests = copy.requests();
	for key in [0, 3, 6, 9, 12] {
		let mut group = copy.create_empty(group::Info { start: key }).unwrap();
		group
			.write_frame(Frame::new(crate::Timestamp::from_millis(key).unwrap(), b"x".as_slice()))
			.unwrap();
		group.finish().unwrap();
		copy.skip_groups(key + 1..key + 3);
	}
	for key in [0, 3, 6, 9] {
		copy.evict_expired_group(key);
	}
	let mut reader = copy
		.subscribe(crate::track::Subscription::default().with_max(None).with_range(0..=12))
		.ordered();
	assert!(
		reader.poll_next_group(&waiter).is_pending(),
		"the expired groups are owed"
	);
	let Poll::Ready(Ok(Some(fill))) = requests.poll_requested_fill(&waiter) else {
		panic!("the expired groups are a miss");
	};
	assert!(
		requests.poll_requested_fill(&waiter).is_pending(),
		"one fill owes them all"
	);
	let mut fills = fills::RangeFills::default();
	fills.push(fill);
	assert!(fills.poll(&serve, &copy, None, true, &waiter).unwrap());
	assert_eq!(fills.ask.groups.iter().cloned().collect::<Vec<_>>(), [0..10]);

	let before = serve.subscriber.subscribes.lock().len();
	for key in [0, 3, 6, 9] {
		fills.refuse(key..key + 1, Refusal::Scoped);
	}
	assert!(fills.poll(&serve, &copy, None, true, &waiter).unwrap());
	assert_eq!(serve.subscriber.subscribes.lock().len() - before, 1);
}

/// A publisher answers a history range on the subscription with a verdict per group, sent
/// together. They are taken together too, however many polls that takes: settled one at a time,
/// each would cost an update and a request of its own, and a viewer of a long broadcast's history
/// would wait out every one before the media still held.
#[kio::test]
async fn a_burst_of_verdicts_on_the_subscription_shares_one_recovery() {
	const GROUPS: u64 = 100;
	let version = Version::Lite07;
	let responses = (0..GROUPS).flat_map(|group| {
		let key = group * 3;
		[
			lite::SubscribeResponse::Drop(lite::SubscribeDrop { groups: key..key + 1 }),
			lite::SubscribeResponse::Skip(lite::SubscribeSkip {
				groups: key + 1..key + 3,
			}),
		]
	});
	let session = crate::lite::test_transport::ScriptedSession::per_stream(vec![encode_responses(version, responses)]);
	let (serve, mut serving, tail, _broadcast) =
		serving_over(session.clone(), version, Duration::from_millis(500)).await;
	let newest = GROUPS * 3;
	serving.serving.start_resolved(0).unwrap();
	for key in (0..=newest).step_by(3) {
		let mut group = serving.serving.create_empty(group::Info { start: key }).unwrap();
		group
			.write_frame(Frame::new(crate::Timestamp::from_millis(key).unwrap(), b"x".as_slice()))
			.unwrap();
		group.finish().unwrap();
		serving.serving.skip_groups(key + 1..key + 3);
		if key < newest {
			serving.serving.evict_expired_group(key);
		}
	}
	let mut reader = serving
		.serving
		.subscribe(Subscription::default().with_max(None).with_range(0..newest))
		.ordered();
	let waiter = kio::Waiter::noop();
	assert!(reader.poll_next_group(&waiter).is_pending(), "the history is owed");

	let mut polls = 0;
	while !tail.read().covers(0..newest) {
		assert!(serving.poll(&serve, &waiter).is_pending());
		polls += 1;
		assert!(polls <= GROUPS, "the burst is never read");
	}
	for _ in 0..8 {
		assert!(serving.poll(&serve, &waiter).is_pending());
	}
	assert_eq!(session.log.bi_opens(), 2, "the subscription, and one recovery");
}

/// A group the subscription delivered, recovered once and evicted again before its reader
/// took it, is recovered again rather than refused, and the copy landing is held for the
/// reader: a key a reader is owed is never lost to the cache.
#[kio::test]
async fn an_evicted_recovered_group_is_recovered_again() {
	let (serve, _serving, tail, _broadcast) = lite07_serving(Duration::from_millis(500)).await;
	let waiter = kio::Waiter::noop();
	let copy = crate::track::Producer::new(
		std::sync::Arc::new(crate::broadcast::Info::default()),
		"video",
		crate::track::Info::default()
			.with_timescale(crate::Timescale::MILLI)
			.with_max_age(None),
	);
	let requests = copy.requests();
	let write = |key: u64| {
		let mut group = copy.create_empty(group::Info { start: key }).unwrap();
		group
			.write_frame(Frame::new(
				crate::Timestamp::from_millis(key * 1000).unwrap(),
				b"x".as_slice(),
			))
			.unwrap();
		group.finish().unwrap();
	};
	for key in 0..3 {
		write(key);
	}
	copy.evict_expired_group(0);
	let mut reader = copy
		.subscribe(crate::track::Subscription::default().with_range(0..1))
		.ordered();
	assert!(reader.poll_next_group(&waiter).is_pending(), "group 0 is owed");
	let Poll::Ready(Ok(Some(fill))) = requests.poll_requested_fill(&waiter) else {
		panic!("group 0 is a miss");
	};
	let mut fills = fills::RangeFills::default();
	fills.push(fill);
	// Delivered on the subscription before, and recovered once since.
	let Ok(mut accounted) = tail.write() else {
		unreachable!("the tail is open");
	};
	accounted.account(0..1, serve.subscriber.runtime.now());
	drop(accounted);
	fills.recovered_once(0..1);
	fills.poll(&serve, &copy, Some(&tail), true, &waiter).unwrap();
	assert!(fills.recovering(), "recovered again");
	assert!(reader.poll_next_group(&waiter).is_pending(), "still owed, not given up");

	// The recovered copy lands and is held for the reader, which takes it.
	write(0);
	fills.poll(&serve, &copy, Some(&tail), true, &waiter).unwrap();
	let Poll::Ready(Ok(Some(group))) = reader.poll_next_group(&waiter) else {
		panic!("group 0 reaches the reader");
	};
	assert_eq!(group.start, 0);
}

/// A copy holding groups 0..`groups` of 40 kB, and its pool.
fn full_cache(groups: u64) -> (crate::cache::Pool, crate::track::Producer) {
	let pool = crate::cache::Pool::unbounded();
	let copy = crate::track::Producer::new(
		Arc::new(crate::broadcast::Info {
			pool: pool.clone(),
			..Default::default()
		}),
		"video",
		crate::track::Info::default()
			.with_timescale(Timescale::MILLI)
			.with_max_age(None),
	);
	for key in 0..groups {
		full_cache_write(&copy, key);
	}
	(pool, copy)
}

fn full_cache_write(copy: &crate::track::Producer, key: u64) {
	let mut group = copy.create_empty(group::Info { start: key }).unwrap();
	let timestamp = crate::Timestamp::from_millis(key * 1000).unwrap();
	group.write_frame(Frame::new(timestamp, vec![0; 40_000])).unwrap();
	group.finish().unwrap();
}

/// Groups `keys` of a recovery land with nothing holding them, and the full cache evicts them
/// before a fill answers. Pressure forgets even the record of it.
fn full_cache_evicts(pool: &crate::cache::Pool, copy: &crate::track::Producer, keys: std::ops::Range<u64>) {
	for key in keys.clone() {
		full_cache_write(copy, key);
	}
	pool.resize(pool.used());
	for key in keys {
		copy.evict(key);
		assert!(copy.consume().peek_group(key).is_none());
	}
	copy.forget_lost();
}

/// Take in the fills `requests` queued, returning how many.
fn take_fills(requests: &crate::track::Requests, fills: &mut fills::RangeFills) -> usize {
	let mut taken = 0;
	while let Poll::Ready(Ok(Some(fill))) = requests.poll_requested_fill(&kio::Waiter::noop()) {
		fills.push(fill);
		taken += 1;
	}
	taken
}

/// A fill behind its reader's front holds nothing, so a recovery the full cache evicted is not
/// asked for it again: the reader asks once it gets there, on a fill that holds the group.
#[kio::test]
async fn a_recovery_waits_for_its_reader() {
	let (serve, _serving, tail, _broadcast) = lite07_serving(Duration::from_millis(500)).await;
	let waiter = kio::Waiter::noop();
	let (pool, copy) = full_cache(4);
	let requests = copy.requests();
	copy.evict(0);
	copy.evict(2);
	let mut reader = copy
		.subscribe(crate::track::Subscription::default().with_range(0..3))
		.ordered();
	assert!(reader.poll_next_group(&waiter).is_pending());
	let mut fills = fills::RangeFills::default();
	take_fills(&requests, &mut fills);
	// The main subscription already delivered 2, and a recovery landed while the
	// reader still waited for 0.
	tail.write().ok().unwrap().account(2..3, serve.subscriber.runtime.now());
	fills.recovered_once(2..3);
	full_cache_evicts(&pool, &copy, 2..3);
	fills.poll(&serve, &copy, Some(&tail), true, &waiter).unwrap();
	assert!(!fills.recovering(), "nothing would hold 2 yet");
	assert!(reader.poll_next_group(&waiter).is_pending());
	take_fills(&requests, &mut fills);
	fills.poll(&serve, &copy, Some(&tail), true, &waiter).unwrap();
	assert!(!fills.recovering(), "nor asked for behind 0");

	full_cache_write(&copy, 0);
	fills.poll(&serve, &copy, Some(&tail), true, &waiter).unwrap();
	for key in 0..2 {
		assert!(matches!(reader.poll_next_group(&waiter), Poll::Ready(Ok(Some(group))) if group.start == key));
	}
	assert!(reader.poll_next_group(&waiter).is_pending(), "2 is still owed");
	take_fills(&requests, &mut fills);
	fills.poll(&serve, &copy, Some(&tail), true, &waiter).unwrap();
	assert!(fills.recovering(), "the reader now fronts a fill for 2");
}

/// Readers in both orders share one fill, which holds only the newest answer. A viewer that
/// never takes it must not keep the ordered reader, or a fetch, from the groups the full cache
/// evicted under them.
#[kio::test]
async fn a_stalled_viewer_blocks_no_other_readers_recovery() {
	for fetches in [false, true] {
		let (serve, _serving, tail, _broadcast) = lite07_serving(Duration::from_millis(500)).await;
		let waiter = kio::Waiter::noop();
		let (pool, copy) = full_cache(5);
		let requests = copy.requests();
		for key in 0..4 {
			copy.evict(key);
		}
		let range = || crate::track::Subscription::default().with_range(0..4);
		let mut stalled = copy.subscribe(range().ordered(crate::track::Order::Descending));
		assert!(stalled.poll_recv_group(&waiter).is_pending());
		let mut ordered = copy.subscribe(range()).ordered();
		let mut fetch = copy.consume().fetch_group(0, None);
		assert!(ordered.poll_next_group(&waiter).is_pending());
		if fetches {
			assert!(kio::Task::poll(&mut *fetch, &waiter).is_pending());
		} else {
			drop(fetch);
			fetch = copy.consume().fetch_group(4, None);
		}
		let mut fills = fills::RangeFills::default();
		assert_eq!(take_fills(&requests, &mut fills), 1, "one fill serves them all");
		fills.poll(&serve, &copy, Some(&tail), true, &waiter).unwrap();

		// A recovery of the whole run landed. The fill holds 3, which the ordered reader saw
		// and cannot take yet, and the rest were evicted.
		tail.write().ok().unwrap().account(0..4, serve.subscriber.runtime.now());
		fills.recovered_once(0..4);
		full_cache_write(&copy, 3);
		fills.poll(&serve, &copy, Some(&tail), true, &waiter).unwrap();
		assert!(ordered.poll_next_group(&waiter).is_pending());
		full_cache_evicts(&pool, &copy, 0..3);
		fills.poll(&serve, &copy, Some(&tail), true, &waiter).unwrap();
		assert!(!fills.recovering(), "nothing would hold them");

		// The group reaches whoever polls, though the viewer never does again.
		let mut next = || match fetches {
			true => kio::Task::poll(&mut *fetch, &waiter),
			false => ordered.poll_next_group(&waiter).map_ok(|group| group.expect("group 0")),
		};
		assert!(next().is_pending());
		assert_eq!(take_fills(&requests, &mut fills), 1, "asked again on a fill of its own");
		fills.poll(&serve, &copy, Some(&tail), true, &waiter).unwrap();
		assert!(fills.recovering(), "which holds what lands");
		full_cache_write(&copy, 0);
		fills.poll(&serve, &copy, Some(&tail), true, &waiter).unwrap();
		assert!(matches!(next(), Poll::Ready(Ok(group)) if group.start == 0));
	}
}

/// Whether a fill owing group 0, recovered once already as `size` bytes and evicted for
/// debt, recovers it again once `room` resizes the pool. If `lands`, the recovery landed in
/// the run the fill awaits, held, and was evicted for debt before the fill answered it,
/// and the track forgot every eviction since, as a debt or the miss grace does.
async fn recovers_again(size: usize, room: impl Fn(&crate::cache::Pool), lands: bool) -> bool {
	let (serve, _serving, tail, _broadcast) = lite07_serving(Duration::from_millis(500)).await;
	let waiter = kio::Waiter::noop();
	let pool = crate::cache::Pool::unbounded();
	let copy = crate::track::Producer::new(
		std::sync::Arc::new(crate::broadcast::Info {
			pool: pool.clone(),
			..Default::default()
		}),
		"video",
		crate::track::Info::default()
			.with_timescale(crate::Timescale::MILLI)
			.with_max_age(None),
	);
	let requests = copy.requests();
	for key in 0..3 {
		let mut group = copy.create_empty(group::Info { start: key }).unwrap();
		let frame = vec![0u8; if key == 0 { size } else { 1 }];
		group
			.write_frame(Frame::new(crate::Timestamp::from_millis(key * 1000).unwrap(), frame))
			.unwrap();
		group.finish().unwrap();
	}
	copy.evict(0);
	let mut reader = copy
		.subscribe(crate::track::Subscription::default().with_range(0..1))
		.ordered();
	assert!(reader.poll_next_group(&waiter).is_pending(), "group 0 is owed");
	let Poll::Ready(Ok(Some(fill))) = requests.poll_requested_fill(&waiter) else {
		panic!("group 0 is a miss");
	};
	if lands {
		assert_eq!(fill.next_run(), Some(0..1), "the fill awaits group 0");
		let mut group = copy.create_empty(group::Info { start: 0 }).unwrap();
		group
			.write_frame(Frame::new(crate::Timestamp::ZERO, vec![0u8; size]))
			.unwrap();
		group.finish().unwrap();
		room(&pool);
		copy.evict(0);
		copy.forget_lost();
	}
	let mut fills = fills::RangeFills::default();
	fills.push(fill);
	let Ok(mut accounted) = tail.write() else {
		unreachable!("the tail is open");
	};
	accounted.account(0..1, serve.subscriber.runtime.now());
	drop(accounted);
	fills.recovered_once(0..1);
	room(&pool);
	fills.poll(&serve, &copy, Some(&tail), true, &waiter).unwrap();
	let again = fills.recovering();
	assert_eq!(fills.is_empty(), !again, "refused unless recovered");
	again
}

/// A lite-06 recovery evicted as it lands fails this reader, but a later reader can
/// recover the same group once the pool has room again.
#[kio::test]
async fn lite06_refuses_an_unholdable_recovery_until_demand_ends() {
	let responses = encode_responses(
		Version::Lite06,
		[
			lite::SubscribeResponse::Start(lite::SubscribeStart {
				id: 0,
				start: Some(2),
				largest: lite::Edge::Unknown,
			}),
			lite::SubscribeResponse::End(lite::SubscribeEnd { group: 6 }),
		],
	);
	let Recovering {
		serve,
		copy,
		mut fills,
		held: (mut reader, session, requests),
	} = recovering(
		crate::lite::test_transport::ScriptedSession::per_stream_eof(vec![responses.clone(), responses]),
		Missing {
			read: 2..3,
			..Missing::evicted()
		},
	);
	let waiter = kio::Waiter::noop();
	let land = || {
		let reading = {
			let subscribes = serve.subscriber.subscribes.lock();
			let (_, entry) = subscribes.iter().next().unwrap();
			Reading::open(&entry.tail, Some(2), serve.subscriber.runtime.now())
		};
		let mut group = copy.create_empty(group::Info { start: 2 }).unwrap();
		group
			.write_frame(Frame::new(
				crate::Timestamp::from_millis(2000).unwrap(),
				b"x".as_slice(),
			))
			.unwrap();
		group.finish().unwrap();
		drop(reading);
	};
	let pool = &copy.broadcast().pool;
	pool.resize(0);
	land();
	copy.evict(2);
	fills.poll(&serve, &copy, None, true, &waiter).unwrap();
	assert_eq!(session.log.bi_opens(), 1);
	assert!(copy.consume().peek_group(2).is_none(), "recovery evicted");
	assert!(!fills.recovering(), "recovery completed");
	assert!(matches!(
		reader.poll_next_group(&waiter),
		Poll::Ready(Err(Error::Stream(crate::StreamError::Evicted)))
	));
	drop(reader);

	pool.resize(None);
	let mut later = copy
		.subscribe(track::Subscription::default().with_range(2..3))
		.ordered();
	assert!(later.poll_next_group(&waiter).is_pending());
	let Poll::Ready(Ok(Some(fill))) = requests.poll_requested_fill(&waiter) else {
		panic!("the later read requests group 2");
	};
	fills.push(fill);
	fills.poll(&serve, &copy, None, true, &waiter).unwrap();
	assert_eq!(session.log.bi_opens(), 2);
	land();
	fills.poll(&serve, &copy, None, true, &waiter).unwrap();
	let Poll::Ready(Ok(Some(group))) = later.poll_next_group(&waiter) else {
		panic!("the later read recovered group 2");
	};
	assert_eq!(group.start, 2);
}

/// A group recovered once already is refused rather than recovered again while no hold
/// fits, as in a pool its live edges fill: the pool would evict the copy landing unheld,
/// and each recovery after it would go the same way.
#[kio::test]
async fn a_recovered_group_is_not_recovered_again_without_hold_room() {
	assert!(!recovers_again(1, |pool| pool.resize(0), false).await);
}

/// A group recovered once already is refused rather than recovered again when it is bigger
/// than the room the pool has for a hold, however much room that is: it would land held
/// past the capacity, be evicted again, and be recovered again, forever.
#[kio::test]
async fn a_recovered_group_too_big_to_hold_is_not_recovered_again() {
	// Room for a hold beside what the copy caches, though not for group 0.
	let room = |pool: &crate::cache::Pool| pool.resize(pool.used() + 1_000);
	assert!(!recovers_again(100_000, room, false).await);
	assert!(
		recovers_again(100, room, false).await,
		"one that fits is recovered again"
	);
}

/// A recovery too big to hold, evicted before its fill answered it, is not recovered again
/// once the track forgets the eviction: the fill that held it keeps the verdict.
#[kio::test]
async fn a_recovery_too_big_to_hold_is_not_recovered_again_once_its_eviction_is_forgotten() {
	// Room for a hold beside the copy's live edge, though not for group 0.
	let room = |pool: &crate::cache::Pool| pool.resize(pool.pinned() + 10_000);
	assert!(!recovers_again(100_000, room, true).await);
	assert!(
		recovers_again(100, room, true).await,
		"one that fits is recovered again"
	);
}

/// A recovery the pool can't hold goes back to its reader rather than failing it, where the
/// session serves flights: the publisher still has the group, so its reader boards one for it.
#[kio::test]
async fn a_recovery_too_big_to_hold_reaches_its_reader_on_a_flight() {
	let (serve, _serving, tail, _broadcast) = lite07_serving(Duration::from_millis(500)).await;
	let waiter = kio::Waiter::noop();
	let pool = crate::cache::Pool::unbounded();
	let copy = crate::track::Producer::new(
		std::sync::Arc::new(crate::broadcast::Info {
			pool: pool.clone(),
			..Default::default()
		}),
		"video",
		crate::track::Info::default()
			.with_timescale(crate::Timescale::MILLI)
			.with_max_age(None),
	);
	let requests = copy.requests().partial_groups();
	let write = |mut group: group::Producer| {
		let time = crate::Timestamp::from_millis(group.start).unwrap();
		group.write_frame(Frame::new(time, b"frame".as_slice())).unwrap();
		let end = group.start + 1;
		group.finish_at(end).unwrap();
	};
	for key in 0..3 {
		write(copy.create_empty(group::Info { start: key * 1000 }).unwrap());
	}
	copy.evict(0);
	let mut reader = copy
		.subscribe(crate::track::Subscription::default().with_range(0..1))
		.ordered();
	assert!(reader.poll_next_group(&waiter).is_pending(), "group 0 is owed");
	let next_fill = || match requests.poll_requested_fill(&waiter) {
		Poll::Ready(Ok(fill)) => fill,
		_ => None,
	};
	let fill = next_fill().expect("group 0 is a miss");
	assert_eq!(fill.next_run(), Some(0..1), "the fill awaits group 0");
	// The recovery lands, and a debt evicts it before the fill answers.
	write(copy.create_empty(group::Info { start: 0 }).unwrap());
	pool.resize(0);
	copy.evict(0);
	let mut fills = fills::RangeFills::default();
	fills.push(fill);
	let Ok(mut accounted) = tail.write() else {
		unreachable!("the tail is open");
	};
	accounted.account(0..1, serve.subscriber.runtime.now());
	drop(accounted);
	fills.recovered_once(0..1);
	fills.poll(&serve, &copy, Some(&tail), true, &waiter).unwrap();
	assert!(!fills.recovering(), "not recovered without end");

	let Poll::Ready(Ok(Some(mut group))) = reader.poll_next_group(&waiter) else {
		panic!("group 0 reaches its reader");
	};
	assert!(group.poll_read_frame(&waiter).is_pending());
	let flight = next_fill().expect("a flight is asked");
	assert!(flight.is_flight());
	write(flight.accept(0, None).unwrap().expect("a fresh group"));
	let Poll::Ready(Ok(Some(frame))) = group.poll_read_frame(&waiter) else {
		panic!("the frame is read");
	};
	assert_eq!(frame.payload.as_ref(), b"frame");
	assert!(matches!(group.poll_read_frame(&waiter), Poll::Ready(Ok(None))));
	assert_eq!(group.end(), Some(1));
}

/// A group evicted after the subscription delivered it is recovered again even when the
/// run owing it starts with keys a recovery answered skipped: a refusal answers only its
/// own keys.
#[kio::test]
async fn an_evicted_group_past_a_skipped_run_is_recovered() {
	let (serve, _serving, tail, _broadcast) = lite07_serving(Duration::from_millis(500)).await;
	let waiter = kio::Waiter::noop();
	let copy = crate::track::Producer::new(
		std::sync::Arc::new(crate::broadcast::Info::default()),
		"video",
		crate::track::Info::default()
			.with_timescale(crate::Timescale::MILLI)
			.with_max_age(None),
	);
	let requests = copy.requests();
	let write = |key: u64| {
		let mut group = copy.create_empty(group::Info { start: key }).unwrap();
		group
			.write_frame(Frame::new(
				crate::Timestamp::from_millis(key * 1000).unwrap(),
				b"x".as_slice(),
			))
			.unwrap();
		group.finish().unwrap();
	};
	for key in 0..3 {
		write(key);
	}
	copy.evict_expired_group(0);
	copy.evict_expired_group(1);
	let mut reader = copy
		.subscribe(crate::track::Subscription::default().with_range(0..2))
		.ordered();
	assert!(reader.poll_next_group(&waiter).is_pending(), "groups 0 and 1 are owed");
	let Poll::Ready(Ok(Some(fill))) = requests.poll_requested_fill(&waiter) else {
		panic!("a miss");
	};
	let mut fills = fills::RangeFills::default();
	fills.push(fill);
	let Ok(mut accounted) = tail.write() else {
		unreachable!("the tail is open");
	};
	accounted.account(0..2, serve.subscriber.runtime.now());
	drop(accounted);
	// The run the fill owes starts at the key a recovery answered skipped.
	fills.refused_skipped(0..1);
	fills.poll(&serve, &copy, Some(&tail), true, &waiter).unwrap();
	assert!(fills.recovering(), "group 1 is recovered");

	write(1);
	fills.poll(&serve, &copy, Some(&tail), true, &waiter).unwrap();
	let Poll::Ready(Ok(Some(group))) = reader.poll_next_group(&waiter) else {
		panic!("group 1 reaches the reader");
	};
	assert_eq!(group.start, 1);
}

/// What a lite-06 copy holds and what its reader owes.
struct Missing {
	/// The groups written to the copy.
	written: Vec<u64>,
	/// Those evicted again.
	evicted: std::ops::Range<u64>,
	/// The keys the reader reads in order.
	read: std::ops::Range<u64>,
}

impl Missing {
	/// Groups 0..6 written, 2..4 evicted and read.
	fn evicted() -> Self {
		Self {
			written: (0..6).collect(),
			evicted: 2..4,
			read: 2..4,
		}
	}
}

/// The priority the reader a recovery is for reads at.
const RECOVERY_PRIORITY: i8 = 3;

/// A track served over `session` at `version`.
fn serve_over(session: impl crate::transport::poll::Boxable, version: Version) -> TrackServe {
	let subscriber = Subscriber::new(SubscriberConfig {
		link: None,
		runtime: crate::clock::sim(),
		session: crate::driver::Transport::new(session),
		origin: origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce(),
		recv_bandwidth: None,
		version,
		peer_setup: crate::lite::PeerSetup::new(false, crate::transport::Address::Setup),
		peer_node: crate::NodeId::TEST_PEER,
		cost: None,
		going_away: Default::default(),
		auth: crate::auth::Link::new(false),
		announces: Default::default(),
		announce_bytes: Default::default(),
		tracks: Default::default(),
		viewers: Default::default(),
	});
	TrackServe {
		validity: Default::default(),
		route: None,
		source: None,
		subscriber,
		path: Path::from_static("room"),
		identity: None,
		node: None,
		name: "video".to_string(),
		meta: false,
		share: None,
		told: None,
	}
}

/// A session pair whose streams stay in flight, so a reset after a FIN would replace it.
fn slow_pair() -> (crate::transport::memory::Session, crate::transport::memory::Session) {
	let mut config = crate::transport::memory::Config::default();
	config.latency = Duration::from_millis(1);
	crate::transport::memory::pair(config)
}

#[kio::test]
async fn held_track_drop_preserves_fin() {
	let version = Version::Lite07;
	let (session, mut peer) = slow_pair();
	let serve = serve_over(session, version);
	let mut stream = Stream::open(&serve.subscriber.session, version).await.unwrap();
	stream.writer.encode(&lite::ControlType::Track).await.unwrap();
	drop(HeldTrack::new(stream));

	let mut track = Stream::accept(&mut peer, version).await.unwrap();
	assert_eq!(
		track.reader.decode::<lite::ControlType>().await.unwrap(),
		lite::ControlType::Track
	);
	kio::wait(|w| track.reader.poll_closed(w)).await.unwrap();
}

/// DROP can settle the whole recovery before START arrives. The late answer must
/// neither send a cap after FIN nor let teardown reset the still unread request.
#[kio::test]
async fn recovery_drop_before_start_preserves_fin() {
	for version in [Version::Lite05, Version::Lite06, Version::Lite07] {
		let (session, mut peer) = slow_pair();
		let serve = serve_over(session, version);
		let copy = track::Producer::new(Default::default(), "video", track::Info::default());
		let mut recovery = fills::Recovery::new(&serve, &copy, 2..5, 0, Duration::MAX);
		let waiter = kio::Waiter::noop();
		assert!(recovery.poll(&waiter).is_pending());
		let mut stream = Stream::accept(&mut peer, version).await.unwrap();
		stream
			.writer
			.encode(&lite::SubscribeResponse::Drop(lite::SubscribeDrop { groups: 2..5 }))
			.await
			.unwrap();
		assert!(recovery.poll(&waiter).is_pending());
		stream
			.writer
			.encode(&lite::SubscribeResponse::Start(lite::SubscribeStart {
				id: 0,
				start: Some(5),
				largest: lite::Edge::Unknown,
			}))
			.await
			.unwrap();
		let _closing = stream.writer.closing().unwrap();
		kio::wait(|w| recovery.poll(w)).await.unwrap();
		drop(recovery);

		assert_eq!(
			stream.reader.decode::<lite::ControlType>().await.unwrap(),
			lite::ControlType::Subscribe
		);
		let request = kio::wait(|w| {
			stream
				.reader
				.poll_recv_with(w, |r| lite::Subscribe::decode(r, version).map(|_| ()))
		})
		.await;
		assert!(matches!(request, Recv::Message(())));
		kio::wait(|w| stream.reader.poll_closed(w)).await.unwrap();
	}
}

/// A lite-06 copy over `session` whose reader owes `missing`, its run already recovered on a
/// SUBSCRIBE of its own.
struct Recovering {
	serve: TrackServe,
	copy: crate::track::Producer,
	fills: fills::RangeFills,
	/// The reader, the session, and the copy's requests, held for the test.
	held: (
		crate::track::Ordered,
		crate::lite::test_transport::ScriptedSession,
		crate::track::Requests,
	),
}

fn recovering(session: crate::lite::test_transport::ScriptedSession, missing: Missing) -> Recovering {
	recovering_on(Version::Lite06, session, missing)
}

/// [`recovering`] over `version`.
fn recovering_on(
	version: Version,
	session: crate::lite::test_transport::ScriptedSession,
	missing: Missing,
) -> Recovering {
	let serve = serve_over(session.clone(), version);
	let waiter = kio::Waiter::noop();
	let copy = crate::track::Producer::new(
		std::sync::Arc::new(crate::broadcast::Info::default()),
		"video",
		crate::track::Info::default()
			.with_timescale(crate::Timescale::MILLI)
			.with_max_age(None),
	);
	let requests = copy.requests();
	for &key in &missing.written {
		let mut group = copy.create_empty(group::Info { start: key }).unwrap();
		group
			.write_frame(Frame::new(
				crate::Timestamp::from_millis(key * 1000).unwrap(),
				b"x".as_slice(),
			))
			.unwrap();
		group.finish().unwrap();
	}
	for key in missing.evicted {
		copy.evict_expired_group(key);
	}
	let mut reader = copy
		.subscribe(
			crate::track::Subscription::default()
				.with_range(missing.read)
				.prioritized(RECOVERY_PRIORITY),
		)
		.ordered();
	assert!(reader.poll_next_group(&waiter).is_pending(), "the read is owed");
	let Poll::Ready(Ok(Some(fill))) = requests.poll_requested_fill(&waiter) else {
		panic!("the read is a miss");
	};
	let mut fills = fills::RangeFills::new(version, &serve.subscriber.runtime);
	fills.push(fill);
	fills.poll(&serve, &copy, None, true, &waiter).unwrap();
	// A scripted refusal may already have completed in the first poll.
	Recovering {
		serve,
		copy,
		fills,
		held: (reader, session, requests),
	}
}

/// Encode subscribe `responses` at `version`.
fn encode_responses(version: Version, responses: impl IntoIterator<Item = lite::SubscribeResponse>) -> Vec<u8> {
	let mut bytes = Vec::new();
	for response in responses {
		response
			.encode(&mut crate::coding::Encoder::new(&mut bytes, version.into()), version)
			.unwrap();
	}
	bytes
}

#[kio::test]
#[expect(deprecated, reason = "Preserve the legacy cache duration ceiling until removal")]
async fn a_one_shot_fill_records_old_under_the_smaller_max_age() {
	let version = Version::Lite07;
	let ceiling = Duration::from_secs(2);
	let info = track::Info::default().with_max_age(None);
	for (bound, age, start) in [
		(Some(ceiling), Duration::from_secs(1), Some(4)),
		(Some(ceiling), Duration::from_secs(3), Some(5)),
		(None, Duration::from_secs(1), None),
	] {
		let responses = encode_responses(
			version,
			[
				lite::SubscribeResponse::Start(lite::SubscribeStart {
					id: 0,
					start,
					largest: lite::Edge::Unknown,
				}),
				lite::SubscribeResponse::Old(lite::SubscribeOld {
					groups: 4..5,
					max_age: age,
				}),
			],
		);
		let session = crate::lite::test_transport::ScriptedSession::eof(responses);
		let serve = serve_over(session, version);
		let copy = track::Producer::new(
			Arc::new(crate::broadcast::Info {
				cache_duration: bound,
				..Default::default()
			}),
			"video",
			info.clone(),
		);
		copy.received();
		copy.anchored();
		copy.set_fed(track::Fed::none());
		let dynamic = copy.requests();
		let fetch = copy.consume().fetch_group(4, None);
		let request = dynamic.requested_fill_group().await.unwrap();
		let mut run = SubFillRun::new(serve, request, FetchInfo::Known(info.clone()));
		let waiter = kio::Waiter::noop();
		assert!(kio::Task::poll(&mut run, &waiter).is_ready());
		assert!(matches!(fetch.await, Err(Error::Stream(crate::StreamError::Old))));

		let reader = |max| {
			copy.report_oldest(Some(crate::track::Oldest {
				group: 4,
				through: None,
			}));
			copy.subscribe(
				track::Subscription::default().with_ranges([track::Range::from(track::Start::live(Some(max)))]),
			)
		};
		let judged = bound.map_or(age, |bound| bound.min(age));
		assert_eq!(
			reader(judged).poll_drop(&waiter),
			Poll::Ready((4..5, track::Hole::stale(judged)))
		);
		if age < ceiling {
			assert!(reader(ceiling).poll_drop(&waiter).is_pending());
		}
	}
}

/// A recovery asks at its reader's priority, oldest first: the policy its range carries,
/// which the SUBSCRIBE's own priority and order are read off.
#[kio::test]
async fn a_recovery_asks_at_its_readers_priority_oldest_first() {
	let Recovering {
		held: (_reader, session, _requests),
		..
	} = recovering(
		crate::lite::test_transport::ScriptedSession::new(Vec::new()),
		Missing::evicted(),
	);
	// Lite-06 carries the priority alone, read off the ranges as lite-07 reads each one's.
	let (msg, _) = sent_subscribe(&sent(&session.log, 0), Version::Lite06);
	assert_eq!(msg.priority, RECOVERY_PRIORITY);
}

/// TEMPORARY MIGRATION, delete with `fills::Stall`: a relay of the previous release starts a
/// lite-06 recovery at its floor, sends the next group it holds, and never accounts for the
/// keys between. Once the grace passes, the recovery ends and refuses them for now, asking
/// nothing a key at a time, which a sparse span would make a FETCH per key.
#[kio::test]
async fn a_stalled_recovery_refuses_what_it_owes() {
	let responses = encode_responses(
		Version::Lite06,
		[lite::SubscribeResponse::Start(lite::SubscribeStart {
			id: 0,
			start: Some(2),
			largest: lite::Edge::Unknown,
		})],
	);
	let Recovering {
		serve,
		copy,
		mut fills,
		held: _held,
	} = recovering(
		crate::lite::test_transport::ScriptedSession::new(responses),
		Missing::evicted(),
	);
	let waiter = kio::Waiter::noop();

	// The relay sends group 4, the next it holds, and nothing for 2 or 3.
	{
		let subscribes = serve.subscriber.subscribes.lock();
		let (_, entry) = subscribes.iter().next().expect("the recovery subscribed");
		Reading::open(&entry.tail, Some(4), serve.subscriber.runtime.now());
	}
	fills.poll(&serve, &copy, None, true, &waiter).unwrap();
	assert!(fills.recovering(), "the grace has not passed");

	kio::clock::sleep(crate::tail::GRACE * 2).await;
	fills.poll(&serve, &copy, None, true, &waiter).unwrap();
	assert!(!fills.recovering(), "the stalled recovery ended");
	assert!(fills.is_empty(), "the fill owing 2..4 was answered");
}

/// A lite-06 publisher that finished the track FINs a recovery before the group streams
/// it opened land. Nothing names a key after that FIN, so one that never lands is given up
/// after the grace, even when no max delay bounds the copy's own.
#[kio::test]
async fn a_drained_recovery_gives_up_a_missing_key() {
	let responses = encode_responses(
		Version::Lite06,
		[
			lite::SubscribeResponse::Start(lite::SubscribeStart {
				id: 0,
				start: Some(2),
				largest: lite::Edge::Unknown,
			}),
			lite::SubscribeResponse::End(lite::SubscribeEnd { group: 6 }),
		],
	);
	let Recovering {
		serve,
		copy,
		mut fills,
		held: _held,
	} = recovering(
		crate::lite::test_transport::ScriptedSession::eof(responses),
		Missing::evicted(),
	);
	let waiter = kio::Waiter::noop();

	// The FIN is read, and group 2 never lands.
	fills.poll(&serve, &copy, None, true, &waiter).unwrap();
	assert!(fills.recovering(), "group 2 may still land");

	kio::clock::sleep(crate::tail::GRACE * 2).await;
	fills.poll(&serve, &copy, None, true, &waiter).unwrap();
	assert!(!fills.recovering(), "the drained recovery gave up group 2");
}

/// Lite-05 specified an inclusive SUBSCRIBE_END, which `@moq/net` 0.1.3 to 0.1.9 sent, so a
/// recovery there keeps owing the end group, which may still be in flight.
#[kio::test]
async fn a_lite05_recovery_owes_its_inclusive_end_group_only_if_started() {
	let version = Version::Lite05;
	for started in [false, true] {
		let responses = encode_responses(
			version,
			started
				.then_some(lite::SubscribeResponse::Start(lite::SubscribeStart {
					id: 0,
					start: Some(3),
					largest: lite::Edge::Unknown,
				}))
				.into_iter()
				.chain([lite::SubscribeResponse::End(lite::SubscribeEnd { group: 3 })]),
		);
		let Recovering {
			serve,
			copy,
			mut fills,
			held: _held,
		} = recovering_on(
			version,
			crate::lite::test_transport::ScriptedSession::eof(responses),
			Missing {
				written: (0..6).collect(),
				evicted: 3..4,
				read: 3..4,
			},
		);
		let waiter = kio::Waiter::noop();

		fills.poll(&serve, &copy, None, true, &waiter).unwrap();
		assert_eq!(
			fills.recovering(),
			started,
			"only a started recovery may still deliver group 3"
		);
	}
}

/// A publisher holding its drops until a recovery's SUBSCRIBE_START names the groups below that
/// start dropped right after it. Before lite-07 a drop reads as stale, but the START already
/// answered them: the reader gets NotFound, not Old.
#[kio::test]
async fn a_recovery_drop_below_its_start_leaves_the_start_answer() {
	for version in [Version::Lite05, Version::Lite06] {
		let responses = encode_responses(
			version,
			[
				lite::SubscribeResponse::Start(lite::SubscribeStart {
					id: 0,
					start: Some(4),
					largest: lite::Edge::Unknown,
				}),
				lite::SubscribeResponse::Drop(lite::SubscribeDrop { groups: 2..4 }),
			],
		);
		let session = crate::lite::test_transport::ScriptedSession::new(responses);
		let serve = serve_over(session.clone(), version);
		let waiter = kio::Waiter::noop();
		let copy = crate::track::Producer::new(
			std::sync::Arc::new(crate::broadcast::Info::default()),
			"video",
			crate::track::Info::default()
				.with_timescale(crate::Timescale::MILLI)
				.with_max_age(None),
		);
		let requests = copy.requests();
		// Groups 0..6 written and 2..4 evicted again, which the reader reads.
		for key in 0..6 {
			let mut group = copy.create_empty(group::Info { start: key }).unwrap();
			group
				.write_frame(Frame::new(
					crate::Timestamp::from_millis(key * 1000).unwrap(),
					b"x".as_slice(),
				))
				.unwrap();
			group.finish().unwrap();
		}
		for key in 2..4 {
			copy.evict_expired_group(key);
		}
		let mut reader = copy
			.subscribe(crate::track::Subscription::default().with_range(2..4))
			.ordered();
		assert!(reader.poll_next_group(&waiter).is_pending(), "the read is owed");
		let Poll::Ready(Ok(Some(fill))) = requests.poll_requested_fill(&waiter) else {
			panic!("the read is a miss");
		};
		let mut fills = fills::RangeFills::new(version, &serve.subscriber.runtime);
		fills.push(fill);
		// The recovery opens, reads both responses, and the next poll answers the fill.
		fills.poll(&serve, &copy, None, true, &waiter).unwrap();
		fills.poll(&serve, &copy, None, true, &waiter).unwrap();
		let next = reader
			.poll_next_group(&waiter)
			.map(|next| next.map(|group| group.is_some()));
		assert!(
			matches!(next, Poll::Ready(Err(Error::Stream(crate::StreamError::NotFound)))),
			"{version:?}: {next:?}"
		);
	}
}

#[kio::test]
async fn a_recovery_prefers_old_to_its_start_only_for_the_named_groups() {
	use crate::StreamError;
	use crate::lite::test_transport::{Close, ScriptedSession};

	let version = Version::Lite07;
	let responses = encode_responses(
		version,
		[
			lite::SubscribeResponse::Start(lite::SubscribeStart {
				id: 0,
				start: None,
				largest: lite::Edge::Unknown,
			}),
			lite::SubscribeResponse::Old(lite::SubscribeOld {
				groups: 3..4,
				max_age: Duration::from_secs(1),
			}),
		],
	);
	for (close, fallback) in [
		(Close::Fin, StreamError::NotFound),
		(Close::ResetStream(StreamError::Cancel.to_code()), StreamError::Cancel),
	] {
		let session = ScriptedSession::new(responses.clone());
		session.close(close);
		let serve = serve_over(session, version);
		let copy = crate::track::Producer::new(
			Arc::new(crate::broadcast::Info::default()),
			"video",
			track::Info::default(),
		);
		let mut recovery = fills::Recovery::new(&serve, &copy, 2..5, 0, std::time::Duration::MAX);
		let waiter = kio::Waiter::noop();
		let Poll::Ready(Ok(refused)) = recovery.poll(&waiter) else {
			panic!("the publisher finished the recovery");
		};
		for key in 2..5 {
			let expected = if key == 3 { StreamError::Old } else { fallback.clone() };
			assert!(matches!(refused.get(&key).unwrap().error(), Error::Stream(err) if err == expected));
		}
	}
}

/// The first reader asks for the prefix and the second extends it into an adjacent fill.
/// A single recovery must serve both, even when only one has a finite budget.
#[kio::test]
async fn a_shared_recovery_keeps_the_widest_budget_including_history() {
	let version = Version::Lite07;
	let waiter = kio::Waiter::noop();
	let wide = Duration::from_secs(6);
	let narrow = Some(Duration::from_secs(2));
	for (max, shared) in [(narrow, false), (Some(wide), true), (narrow, true), (None, true)] {
		let response = encode_responses(
			version,
			[
				lite::SubscribeResponse::Start(lite::SubscribeStart {
					id: 0,
					start: None,
					largest: lite::Edge::Unknown,
				}),
				lite::SubscribeResponse::Old(lite::SubscribeOld {
					groups: if shared { 0..1 } else { 0..4 },
					max_age: Duration::from_secs(2),
				}),
			],
		);
		let session = crate::lite::test_transport::ScriptedSession::per_stream_eof(vec![response.clone(), response]);
		let serve = serve_over(session.clone(), version);
		let copy = track::Producer::new(Default::default(), "video", track::Info::default().with_max_age(None));
		let requests = copy.requests();
		for key in 0..5 {
			copy.create_empty(group::Info { start: key }).unwrap().finish().unwrap();
		}
		for key in 0..4 {
			copy.evict_expired_group(key);
		}
		let mut fills = fills::RangeFills::default();
		let mut readers = Vec::new();
		for (last, budget) in [(1, max), (3, narrow)].into_iter().skip(usize::from(!shared)) {
			let mut reader = copy
				.subscribe(
					track::Subscription::default()
						.with_ranges([track::Range::ALL.with_end(last)])
						.with_max(budget),
				)
				.ordered();
			assert!(reader.poll_next_group(&waiter).is_pending());
			let Poll::Ready(Ok(Some(fill))) = requests.poll_requested_fill(&waiter) else {
				panic!("expected a fill")
			};
			fills.push(fill);
			readers.push(reader);
		}
		fills.poll(&serve, &copy, None, true, &waiter).unwrap();
		assert_eq!(fills.ask.max_delay(), max);
		let mut fills = if max.is_some() {
			// An older publisher raises the Joined start to the delivery floor,
			// past this entire fill. Recover it with the same bound.
			let (_, mut serving, _tail, _broadcast) = lite07_serving(wide).await;
			let Sub::Active(active) = &mut serving.sub else {
				unreachable!()
			};
			let ranges: Vec<_> = fills.ask.wire(&fills.ask.groups).collect();
			active.live = lite::LiveRanges::new(version, &ranges);
			active.fill_ids.insert(0);
			serving.range_fills = fills;
			let start = lite::SubscribeStart {
				id: 0,
				start: None,
				largest: lite::Edge::Unknown,
			};
			serving.record_start(&serve, &start).unwrap();
			serving.range_fills
		} else {
			fills.finish_feed()
		};
		fills.poll(&serve, &copy, None, true, &waiter).unwrap();
		let (subscribe, _) = sent_subscribe(&sent(&session.log, 0), version);
		let at = Position::group(0);
		let start = if max.is_some() {
			lite::Anchor::Joined { at, max }
		} else {
			lite::Anchor::Absolute(at)
		};
		assert_eq!(subscribe.ranges[0].start, Some(start));
		assert_eq!(
			subscribe.ranges[0].end,
			Some(lite::Anchor::Absolute(Position::group(4)))
		);
		// OLD for key 0 and START alone for key 1 cannot settle the shorter reader.
		if !shared {
			// The sole reader covers the verdict's entire range at the same budget.
			let _ = readers[0].poll_next_group(&waiter);
			fills.poll(&serve, &copy, None, true, &waiter).unwrap();
			assert!(sent(&session.log, 1).is_empty());
		} else if max.is_some() {
			fills.poll(&serve, &copy, None, true, &waiter).unwrap();
			let (retry, _) = sent_subscribe(&sent(&session.log, 1), version);
			assert_eq!(retry.ranges[0].start, Some(start));
			assert_eq!(retry.ranges[0].end, subscribe.ranges[0].end);
			// An identical OLD and omitted prefix must not start another retry.
			fills.poll(&serve, &copy, None, true, &waiter).unwrap();
			assert!(sent(&session.log, 2).is_empty());
		}
	}
}

#[kio::test]
async fn a_legacy_recovery_uses_an_absolute_start_for_a_finite_max_age() {
	for version in [Version::Lite05, Version::Lite06] {
		let session = crate::lite::test_transport::ScriptedSession::new(Vec::new());
		let serve = serve_over(session.clone(), version);
		let copy = track::Producer::new(
			Arc::new(crate::broadcast::Info::default()),
			"video",
			track::Info::default().with_timescale(crate::Timescale::MILLI),
		);
		let mut recovery = fills::Recovery::new(&serve, &copy, 2..5, 0, Duration::from_secs(1));
		assert!(recovery.poll(&kio::Waiter::noop()).is_pending());
		let (subscribe, _) = sent_subscribe(&sent(&session.log, 0), version);
		assert_eq!(
			subscribe.ranges[0].start,
			Some(lite::Anchor::Absolute(Position::group(2)))
		);
	}
}

#[kio::test]
async fn viewer_lag_excludes_recovery_and_fill_ranges_on_a_live_copy() {
	let version = Version::Lite07;
	let serve = serve_over(crate::lite::test_transport::ScriptedSession::new(Vec::new()), version);
	let copy = track::Producer::new(Default::default(), "video", track::Info::timed());
	copy.received();
	let registry = crate::stats::Registry::new(Default::default());
	let session = registry
		.tier(Default::default())
		.session(crate::stats::SessionInfo::new(crate::Path::empty()))
		.with_peer_acks(true);
	let _viewer = copy
		.consume()
		.with_stats(session.egress(crate::Path::from_static("live")))
		.subscribe(None)
		.await
		.unwrap();
	let mut live = TrackEntry::accepted(copy.clone(), Default::default(), Default::default());
	let write = |entry: &mut TrackEntry, key| {
		let Open::Group(mut opened) = entry
			.open(&lite07_header(key), version, serve.subscriber.runtime.now())
			.unwrap()
		else {
			panic!("a fresh group");
		};
		opened
			.group
			.write_frame(Frame::new(crate::Timestamp::from_millis(key).unwrap(), b"x".as_slice()))
			.unwrap();
		opened.group.finish().unwrap();
	};
	copy.set_fed(track::Fed::Groups(std::iter::once(5..u64::MAX).collect()));
	write(&mut live, 5);
	write(&mut live, 1);
	// A separate recovery can overlap demand and still supplies only history.
	copy.set_fed(track::Fed::All);
	let _recovery = fills::Recovery::new(&serve, &copy, 2..4, 0, std::time::Duration::MAX);
	write(serve.subscriber.subscribes.lock().values_mut().next().unwrap(), 2);
	let mut report = crate::stats::Report::default();
	registry.report(&mut report, kio::clock::now());
	assert_eq!(report.traffic[0].publisher.lag.total(), 1);
}

/// A lite-07 recovery whose proven tail forgot its lowest run still waits, after the publisher's
/// FIN, for the groups above what it forgot, which may still land; only the part below is
/// refused, with a retryable UNROUTABLE.
#[kio::test]
async fn a_recovery_that_lost_proof_waits_for_the_groups_above_it() {
	let version = Version::Lite07;
	let responses = encode_responses(
		version,
		[lite::SubscribeResponse::Start(lite::SubscribeStart {
			id: 0,
			start: Some(2),
			largest: lite::Edge::Unknown,
		})],
	);
	let serve = serve_over(crate::lite::test_transport::ScriptedSession::eof(responses), version);
	let copy = crate::track::Producer::new(
		std::sync::Arc::new(crate::broadcast::Info::default()),
		"video",
		crate::track::Info::default().with_timescale(crate::Timescale::MILLI),
	);
	let mut recovery = fills::Recovery::new(&serve, &copy, 2..6, 0, std::time::Duration::MAX);
	let waiter = kio::Waiter::noop();
	assert!(
		recovery.poll(&waiter).is_pending(),
		"the subscription is being established"
	);
	let tail = {
		let subscribes = serve.subscriber.subscribes.lock();
		let (_, entry) = subscribes.iter().next().expect("the recovery subscribed");
		entry.tail.clone()
	};
	// Group 2 lands, then enough disjoint runs from 6 on that the tail forgets 2.
	if let Ok(mut tail) = tail.write() {
		let now = serve.subscriber.runtime.now();
		tail.account(2..3, now);
		for i in 0..crate::ledger::MAX_RUNS as u64 {
			tail.account(6 + i * 2..7 + i * 2, now);
		}
	}
	assert!(
		tail.read().lost(std::slice::from_ref(&(2..6)), Instant::ZERO),
		"group 2 was forgotten"
	);

	// The FIN is read with 3..6 still on the wire.
	assert!(recovery.poll(&waiter).is_pending(), "3..6 may still land");

	// 3..6 lands, joining the run from 6.
	if let Ok(mut tail) = tail.write() {
		tail.account(3..6, serve.subscriber.runtime.now());
	}
	let Poll::Ready(Ok(refused)) = recovery.poll(&waiter) else {
		panic!("everything above what it forgot is accounted for");
	};
	let refused: Vec<_> = refused
		.iter()
		.map(|(groups, refusal)| (groups.clone(), refusal.error()))
		.collect();
	assert_eq!(refused.len(), 1, "{refused:?}");
	assert_eq!(refused[0].0, 2..3);
	assert!(
		matches!(refused[0].1, Error::Stream(crate::StreamError::Unroutable)),
		"{refused:?}"
	);
}

/// A lite-07 recovery whose group stream was evicted before its GROUP_END refuses, once the
/// rest lands, only the start the span's lost proof named, with a retryable UNROUTABLE, rather
/// than waiting for good for a SKIP the publisher may never send again.
#[kio::test]
async fn a_recovery_refuses_the_start_an_evicted_span_named() {
	let version = Version::Lite07;
	let responses = encode_responses(
		version,
		[lite::SubscribeResponse::Start(lite::SubscribeStart {
			id: 0,
			start: Some(2),
			largest: lite::Edge::Unknown,
		})],
	);
	let serve = serve_over(crate::lite::test_transport::ScriptedSession::eof(responses), version);
	let copy = crate::track::Producer::new(
		std::sync::Arc::new(crate::broadcast::Info::default()),
		"video",
		crate::track::Info::default().with_timescale(crate::Timescale::MILLI),
	);
	let mut recovery = fills::Recovery::new(&serve, &copy, 2..6, 0, std::time::Duration::MAX);
	let waiter = kio::Waiter::noop();
	assert!(
		recovery.poll(&waiter).is_pending(),
		"the subscription is being established"
	);
	let tail = {
		let subscribes = serve.subscriber.subscribes.lock();
		let (_, entry) = subscribes.iter().next().expect("the recovery subscribed");
		entry.tail.clone()
	};
	// Group 2's header lands, then its stream is evicted before its GROUP_END.
	if let Ok(mut tail) = tail.write() {
		let now = serve.subscriber.runtime.now();
		tail.account(2..3, now);
		tail.forget_span(2, now);
	}
	assert!(recovery.poll(&waiter).is_pending(), "4..6 may still land");
	if let Ok(mut tail) = tail.write() {
		tail.account(4..6, serve.subscriber.runtime.now());
	}
	assert!(
		recovery.poll(&waiter).is_pending(),
		"the eviction grace has not passed yet"
	);
	kio::clock::sleep(crate::tail::GRACE).await;
	let Poll::Ready(Ok(refused)) = recovery.poll(&waiter) else {
		panic!("everything above the lost proof is accounted for");
	};
	let refused: Vec<_> = refused
		.iter()
		.map(|(groups, refusal)| (groups.clone(), refusal.error()))
		.collect();
	assert_eq!(refused.len(), 1, "{refused:?}");
	assert_eq!(refused[0].0, 3..4);
	assert!(
		matches!(refused[0].1, Error::Stream(crate::StreamError::Unroutable)),
		"{refused:?}"
	);
}

/// On lite-07 an OLD drop is final, recorded as a stale verdict under the max age it names:
/// a SUBSCRIBE_UPDATE widening the budget reopens nothing, and a drop judged under the
/// wider one is recorded under that, never the narrowest asked.
#[kio::test]
async fn an_update_reopens_no_stale_drop() {
	let budget = Duration::from_millis(500);
	let (serve, mut serving, tail, _broadcast) = lite07_serving(budget).await;
	// A live join under the budget, which the upstream placed at group 0: a stale drop
	// under that budget ends what it reads.
	let mut reader = serving.serving.subscribe(
		crate::track::Subscription::default()
			.with_ranges([crate::track::Range::from(crate::track::Start::live(Some(budget)))]),
	);
	serving.serving.report_oldest(Some(crate::track::Oldest {
		group: 0,
		through: None,
	}));
	let waiter = kio::Waiter::noop();
	let old = |groups: std::ops::Range<u64>, max_age: Duration| {
		lite::SubscribeResponse::Old(lite::SubscribeOld { groups, max_age })
	};
	let covers = |groups: std::ops::Range<u64>| tail.read().covers(groups);

	serving.apply_response(&serve, old(1..3, budget)).unwrap();
	assert!(covers(1..3));
	assert_eq!(
		reader.poll_drop(&waiter),
		Poll::Ready((1..3, track::Hole::stale(budget)))
	);

	{
		let Sub::Active(active) = &mut serving.sub else {
			unreachable!("an active subscription");
		};
		// A live join under a wider max age replaces the range.
		let wider = lite::Range {
			start: Some(lite::Anchor::live(Some(Duration::from_secs(5)))),
			end: None,
			..lite::Range::OPEN
		};
		let ranges = active.live.edit(&[wider]).unwrap();
		buffer_update(active, ranges).unwrap();
	}
	assert!(covers(1..3), "still accounted for");
	assert!(reader.poll_drop(&waiter).is_pending(), "reported once");

	let wider = Duration::from_secs(5);
	serving.apply_response(&serve, old(4..5, wider)).unwrap();
	assert!(covers(4..5));
	assert_eq!(
		reader.poll_drop(&waiter),
		Poll::Ready((4..5, track::Hole::stale(wider)))
	);
}

/// A lite-07 publisher judges a group against every newer one it holds, past where the ranges end
/// too, so its verdict settles a reader of the same bounded range, but not one a local cap keeps
/// from seeing what lies above.
#[kio::test]
async fn a_bounded_joins_stale_drop_settles_only_an_uncapped_reader() {
	let version = Version::Lite07;
	let budget = Duration::from_millis(500);
	let (serve, mut serving, _tail, _broadcast) = lite07_serving(budget).await;
	let live = lite::Range {
		start: Some(lite::Anchor::live(Some(budget))),
		end: Some(lite::Anchor::Time(3)),
		..lite::Range::OPEN
	};
	let Sub::Active(active) = &mut serving.sub else {
		unreachable!("an active subscription");
	};
	active.live = lite::LiveRanges::new(version, &[live]);
	active.stale_cap = cap_of(&active.live);

	let bounded = crate::track::Subscription::default().with_ranges([crate::track::Range {
		start: crate::track::Start::live(Some(budget)),
		end: Some(3),
		..Default::default()
	}]);
	let mut reader = serving.serving.subscribe(bounded.clone());
	let mut capped = serving.serving.subscribe(bounded).with_range(..4);
	serving.serving.report_oldest(Some(crate::track::Oldest {
		group: 0,
		through: None,
	}));
	let old = lite::SubscribeResponse::Old(lite::SubscribeOld {
		groups: 1..3,
		max_age: budget,
	});
	serving.apply_response(&serve, old).unwrap();
	assert_eq!(
		reader.poll_drop(&kio::Waiter::noop()),
		Poll::Ready((1..3, track::Hole::stale(budget)))
	);
	assert!(
		capped.poll_drop(&kio::Waiter::noop()).is_pending(),
		"judged by groups past its cap"
	);
}

/// The cap of a subscription is where its last range ends: none while one follows the live
/// edge, and an empty range reaches nothing. A lite-07 one has none.
#[test]
fn the_cap_is_where_the_last_range_ends() {
	let version = Version::Lite06;
	let ending = |end: Option<lite::Anchor>| lite::Range {
		start: None,
		end,
		..lite::Range::OPEN
	};
	let cap = |ranges: &[lite::Range]| cap_of(&lite::LiveRanges::new(version, ranges));
	let position = |group: u64, frame: u64| lite::Anchor::Absolute(crate::track::Position::new(group, frame));
	assert_eq!(cap(&[ending(Some(lite::Anchor::Time(3)))]), Some(4));
	assert_eq!(
		cap(&[ending(Some(position(5, 0)))]),
		Some(5),
		"a whole group ends before it"
	);
	assert_eq!(
		cap(&[ending(Some(position(5, 2)))]),
		Some(6),
		"a partial one includes it"
	);
	assert_eq!(cap(&[ending(Some(position(0, 0)))]), Some(0), "nothing to reach");
	assert_eq!(
		cap(&[ending(Some(lite::Anchor::Time(3))), ending(Some(position(9, 0)))]),
		Some(9)
	);
	assert_eq!(cap(&[ending(Some(lite::Anchor::Time(3))), ending(None)]), None);
	let lite07 = lite::LiveRanges::new(Version::Lite07, &[ending(Some(position(5, 0)))]);
	assert_eq!(cap_of(&lite07), None, "a lite-07 publisher judges past the end");
}

/// An OLD settles only the readers no wider than the budget it names, though a fill had asked
/// for the group too: the subscription never delivers it, so a wider reader asks for it at once,
/// whether it waited before the verdict or came after the reader whose fill asked left.
#[kio::test]
async fn an_old_group_a_fill_asked_for_is_still_owed_a_wider_reader() {
	for waits_first in [true, false] {
		let budget = Duration::from_millis(500);
		let (serve, mut serving, _tail, _broadcast) = lite07_serving(budget).await;
		let requests = serving.serving.requests();
		let waiter = kio::Waiter::noop();
		serving.serving.start_resolved(0).unwrap();
		for key in [0, 3] {
			let mut group = serving.serving.create_empty(group::Info { start: key }).unwrap();
			group.write_frame(Frame::new(group.key_time(), &b"x"[..])).unwrap();
			group.finish().unwrap();
		}
		// A narrower reader's fill asked for groups 1 and 2, and that reader left.
		let Sub::Active(active) = &mut serving.sub else {
			unreachable!("an active subscription");
		};
		active.fill_groups.insert(1..3);
		serving.range_fills.ask.groups.insert(1..3);

		let every = crate::track::Subscription::default().with_range(..).with_max(None);
		let join = |serving: &ServeLoop| {
			let mut reader = serving.serving.subscribe(every.clone()).ordered();
			let Poll::Ready(Ok(Some(group))) = reader.poll_next_group(&waiter) else {
				panic!("group 0 is held");
			};
			assert_eq!(group.start, 0);
			assert!(reader.poll_next_group(&waiter).is_pending(), "group 1 is owed");
			reader
		};
		let early = waits_first.then(|| join(&serving));
		assert!(
			requests.poll_requested_fill(&waiter).is_pending(),
			"the subscription may still deliver them"
		);

		serving
			.apply_response(
				&serve,
				lite::SubscribeResponse::Old(lite::SubscribeOld {
					groups: 1..3,
					max_age: budget,
				}),
			)
			.unwrap();
		let mut reader = early.unwrap_or_else(|| join(&serving));
		assert!(reader.poll_next_group(&waiter).is_pending());
		let Poll::Ready(Ok(Some(fill))) = requests.poll_requested_fill(&waiter) else {
			panic!("waits_first={waits_first}: the wider reader never asked for what the OLD named");
		};
		assert_eq!((fill.start().group, fill.end()), (1, 3), "waits_first={waits_first}");
	}
}

/// A group that arrives over a lite-07 stale (OLD) drop wins over it in the copy, whichever
/// lands first: the group's stream may overtake the drop, or a recovery may deliver it. A
/// group still arriving is never aborted by the drop, and an update owes none of them again.
#[kio::test]
async fn a_group_wins_over_its_stale_drop() {
	let (serve, mut serving, tail, _broadcast) = lite07_serving(Duration::from_millis(500)).await;
	let now = || serve.subscriber.runtime.now();
	let old = |key: u64| {
		lite::SubscribeResponse::Old(lite::SubscribeOld {
			groups: key..key + 1,
			max_age: Duration::from_millis(500),
		})
	};
	let frame = |mut group: crate::group::Producer| {
		group.write_frame(Frame::new(group.key_time(), &b"x"[..]))?;
		group.finish().map(drop)
	};
	let arrive = |serving: &mut ServeLoop, key| {
		let group = serving.serving.create_empty(crate::group::Info { start: key }).unwrap();
		(group, Reading::open(&tail, Some(key), now()))
	};

	// OLD, then the group, which finishes.
	serving.apply_response(&serve, old(1)).unwrap();
	let (one, reading) = arrive(&mut serving, 1);
	frame(one).unwrap();
	drop(reading);
	// The group first, still arriving when its OLD lands.
	let (two, _two) = arrive(&mut serving, 2);
	serving.apply_response(&serve, old(2)).unwrap();
	// OLD, then the group, still arriving at the update.
	serving.apply_response(&serve, old(3)).unwrap();
	let (three, _three) = arrive(&mut serving, 3);
	// OLD, and no group.
	serving.apply_response(&serve, old(4)).unwrap();

	{
		let Sub::Active(active) = &mut serving.sub else {
			unreachable!("an active subscription");
		};
		let ranges = active.live.unchanged();
		buffer_update(active, ranges).unwrap();
	}
	assert!(tail.read().covers(1..5), "every group stays accounted for");
	frame(two).expect("the drop leaves a group still arriving");
	frame(three).expect("the update leaves a group still arriving");
}

/// A SKIP, or a DROP, that follows an OLD of the same groups replaces it in the copy, and an
/// update reopens none of them. An empty range names nothing.
#[kio::test]
async fn a_skip_or_drop_replaces_an_earlier_stale_one() {
	let budget = Duration::from_millis(500);
	let (serve, mut serving, tail, _broadcast) = lite07_serving(budget).await;
	let old = |first, last: u64| {
		lite::SubscribeResponse::Old(lite::SubscribeOld {
			groups: first..last + 1,
			max_age: budget,
		})
	};
	let covers = |groups: std::ops::Range<u64>| tail.read().covers(groups);

	serving.apply_response(&serve, old(1, 2)).unwrap();
	serving.apply_response(&serve, old(4, 4)).unwrap();
	serving
		.apply_response(
			&serve,
			lite::SubscribeResponse::Skip(lite::SubscribeSkip { groups: 1..3 }),
		)
		.unwrap();
	serving
		.apply_response(
			&serve,
			lite::SubscribeResponse::Drop(lite::SubscribeDrop { groups: 4..5 }),
		)
		.unwrap();
	// Empty ranges.
	serving.apply_response(&serve, old(6, 5)).unwrap();
	serving
		.apply_response(
			&serve,
			lite::SubscribeResponse::Skip(lite::SubscribeSkip { groups: 6..6 }),
		)
		.unwrap();

	{
		let Sub::Active(active) = &mut serving.sub else {
			unreachable!("an active subscription");
		};
		let ranges = active.live.unchanged();
		buffer_update(active, ranges).unwrap();
	}
	assert!(covers(1..3), "the skip is final");
	assert!(covers(4..5), "the drop is final");
	assert!(
		matches!(
			serving.serving.create_empty(crate::group::Info { start: 1 }),
			Err(Error::Skipped)
		),
		"still skipped after the update"
	);
}

/// A SKIP replaces an earlier final DROP of the same groups too: "never produced" is the
/// most authoritative verdict. A later DROP leaves the skip in place, and a SKIP naming a
/// group that arrived keeps the group, without ending the session.
#[kio::test]
async fn a_skip_replaces_a_final_drop_but_not_a_cached_group() {
	let (serve, mut serving, tail, _broadcast) = lite07_serving(Duration::from_millis(500)).await;
	let drop = |first, last: u64| {
		lite::SubscribeResponse::Drop(lite::SubscribeDrop {
			groups: first..last + 1,
		})
	};
	let skip = |first, last: u64| {
		lite::SubscribeResponse::Skip(lite::SubscribeSkip {
			groups: first..last + 1,
		})
	};
	let mut group = serving.serving.create_empty(crate::group::Info { start: 5 }).unwrap();
	group
		.write_frame(Frame::new(crate::Timestamp::from_millis(5).unwrap(), &b"x"[..]))
		.unwrap();
	group.finish().unwrap();

	serving.apply_response(&serve, drop(1, 2)).unwrap();
	serving.apply_response(&serve, skip(1, 2)).unwrap();
	assert!(
		matches!(
			serving.serving.create_empty(crate::group::Info { start: 2 }),
			Err(Error::Skipped)
		),
		"the skip replaced the final drop"
	);
	serving.apply_response(&serve, drop(2, 2)).unwrap();
	assert!(
		matches!(
			serving.serving.create_empty(crate::group::Info { start: 2 }),
			Err(Error::Skipped)
		),
		"a later drop leaves the skip"
	);

	// Group 5 arrived, so the skip names only 4 and 6.
	serving.apply_response(&serve, skip(4, 6)).unwrap();
	assert!(tail.read().covers(4..7));
	let mut reader = serving
		.serving
		.subscribe(crate::track::Subscription::default().with_ranges([crate::track::Range::groups(0..)]));
	let waiter = kio::Waiter::noop();
	assert_eq!(reader.poll_drop(&waiter), Poll::Ready((1..3, track::Hole::Skip)));
	assert_eq!(reader.poll_drop(&waiter), Poll::Ready((4..5, track::Hole::Skip)));
	assert_eq!(reader.poll_drop(&waiter), Poll::Ready((6..7, track::Hole::Skip)));
	assert!(reader.poll_drop(&waiter).is_pending());
	let group = reader.recv_group().await.unwrap().unwrap();
	assert_eq!(group.start, 5, "the group that arrived is kept");
}

#[kio::test]
async fn a_fill_recovery_answers_a_group_the_subscription_drops() {
	for version in [Version::Lite03, Version::Lite04, Version::Lite05, Version::Lite06] {
		// A partial fetch first, and whether it is abandoned before the drop.
		for (partial_first, abandoned) in [(false, false), (true, false), (true, true)] {
			let budget = Duration::from_millis(500);
			let (serve, mut serving, tail, _broadcast) = serving_at(version, budget).await;
			let mut reader = serving.serving.subscribe(
				crate::track::Subscription::default()
					.with_ranges([crate::track::Range::from(crate::track::Start::live(Some(budget)))]),
			);
			serving.serving.report_oldest(Some(crate::track::Oldest {
				group: 0,
				through: None,
			}));
			let _requests = serving.serving.requests();
			let mut partial = partial_first.then(|| {
				serving.serving.consume().fetch_group(
					1,
					group::Fetch {
						frame_start: 5,
						..Default::default()
					},
				)
			});
			let fetch = serving.serving.consume().fetch_group(1, None);
			if abandoned {
				partial = None;
			}
			serving
				.apply_response(
					&serve,
					lite::SubscribeResponse::Drop(lite::SubscribeDrop { groups: 1..3 }),
				)
				.unwrap();
			assert!(tail.read().covers(1..3), "{version:?}: accounted for");
			let expected = if version.has_track_stream() {
				Poll::Pending
			} else {
				Poll::Ready((1..3, track::Hole::superseded()))
			};
			assert_eq!(
				reader.poll_drop(&kio::Waiter::noop()),
				expected,
				"{version:?}, partial first {partial_first}, abandoned {abandoned}"
			);
			drop((fetch, partial));
		}
	}
}

#[kio::test]
async fn a_late_drop_leaves_a_recovery_miss_retryable() {
	for version in [Version::Lite05, Version::Lite06] {
		let (serve, mut serving, _tail, _broadcast) = serving_at(version, Duration::from_millis(500)).await;
		let mut reader = serving.serving.subscribe(
			Subscription::default()
				.with_ranges([track::Range::from(track::Start::live(Some(Duration::from_millis(500))))]),
		);
		serving.serving.report_oldest(Some(crate::track::Oldest {
			group: 0,
			through: None,
		}));
		let requests = serving.serving.requests();
		for attempt in 1..=2 {
			let fetch = serving.serving.consume().fetch_group(1, None);
			let Poll::Ready(Ok(Some(request))) = requests.poll_requested_fill(&kio::Waiter::noop()) else {
				panic!("{version:?}: fetch {attempt} must ask upstream");
			};
			assert!((request.start().group..request.end()).contains(&1));
			request.refuse_groups(1..2, Error::Stream(crate::StreamError::NotFound));
			assert!(matches!(fetch.await, Err(Error::Stream(crate::StreamError::NotFound))));
			if attempt == 1 {
				serving
					.apply_response(
						&serve,
						lite::SubscribeResponse::Drop(lite::SubscribeDrop { groups: 1..2 }),
					)
					.unwrap();
				assert!(reader.poll_drop(&kio::Waiter::noop()).is_pending());
			}
		}
	}
}

/// A late DROP ends only the group being written by its own subscription.
#[kio::test]
async fn a_late_drop_leaves_an_independent_recovery_arriving() {
	for (version, bounded) in [
		(Version::Lite05, false),
		(Version::Lite06, false),
		(Version::Lite05, true),
		(Version::Lite06, true),
		(Version::Lite07, true),
	] {
		let (serve, mut serving, tail, _broadcast) = serving_at(version, Duration::from_millis(500)).await;
		if !bounded && let Sub::Active(active) = &mut serving.sub {
			active.drop_budget = None;
			active.max_delay = None;
		}
		let mut live = TrackEntry::accepted(serving.serving.clone(), lite::Framing::default(), tail.clone());
		let mut recovery = TrackEntry::accepted(
			serving.serving.clone(),
			lite::Framing::default(),
			kio::Producer::new(Tail::proven()),
		);
		let open = |entry: &mut TrackEntry, subscribe, key| {
			let hdr = lite::Group {
				subscribe,
				key,
				frame_start: 0,
			};
			let Open::Group(opened) = entry.open(&hdr, version, serve.subscriber.runtime.now()).unwrap() else {
				panic!("the stream owns the group");
			};
			opened
		};
		let live = open(&mut live, 0, 1);
		let mut recovery = open(&mut recovery, 1, 2);
		recovery
			.group
			.write_frame(Frame::new(
				crate::Timestamp::from_millis(2).unwrap(),
				b"first".as_slice(),
			))
			.unwrap();
		serving
			.apply_response(
				&serve,
				lite::SubscribeResponse::Drop(lite::SubscribeDrop { groups: 1..3 }),
			)
			.unwrap();
		assert!(tail.read().covers(1..3));
		assert!(live.group.handle().is_aborted());
		recovery
			.group
			.write_frame(Frame::new(crate::Timestamp::from_millis(2).unwrap(), b"x".as_slice()))
			.unwrap();
		recovery.group.finish().unwrap();
	}
}

#[kio::test]
async fn a_subscribe_drop_ends_an_arriving_group() {
	for version in [Version::Lite05, Version::Lite06] {
		let (serve, mut serving, tail, broadcast) = serving_at(version, Duration::from_millis(500)).await;
		let producer = serving.serving.clone();
		let mut entry = TrackEntry::accepted(producer.clone(), lite::Framing::default(), tail);
		let hdr = lite::Group {
			subscribe: 0,
			key: 2,
			frame_start: 0,
		};
		let Open::Group(mut arriving) = entry.open(&hdr, version, serve.subscriber.runtime.now()).unwrap() else {
			panic!("the subscription owns the group");
		};
		arriving
			.group
			.write_frame(Frame::new(crate::Timestamp::from_millis(2).unwrap(), b"2".as_slice()))
			.unwrap();
		// From the oldest group, which reads what the copy holds: a live join would wait on
		// the upstream's answer for the live edge.
		let mut reader = broadcast
			.consume()
			.track("video")
			.unwrap()
			.subscribe(crate::track::Subscription::default().with_ranges([crate::track::Range::ALL]))
			.await
			.unwrap();
		let mut group = reader.recv_group().await.unwrap().unwrap();
		assert_eq!(group.read_frame().await.unwrap().unwrap().payload.as_ref(), b"2");

		serving
			.apply_response(
				&serve,
				lite::SubscribeResponse::Drop(lite::SubscribeDrop { groups: 2..3 }),
			)
			.unwrap();
		let res = group.read_frame().now_or_never();
		assert!(
			matches!(&res, Some(Err(Error::Stream(crate::StreamError::Old)))),
			"{version:?}: {res:?}"
		);
		// The track goes on: the next group still reaches the reader.
		let mut following = producer.create_empty(group::Info { start: 3 }).unwrap();
		following
			.write_frame(Frame::new(following.key_time(), b"3".as_slice()))
			.unwrap();
		let mut next = reader
			.recv_group()
			.now_or_never()
			.expect("the next group")
			.unwrap()
			.unwrap();
		assert_eq!(next.start, 3, "{version:?}");
		assert_eq!(next.read_frame().await.unwrap().unwrap().payload.as_ref(), b"3");
	}
}

/// A lite-07 SKIP supersedes a copy that has not finished the group, even after its first
/// frame reached a reader here: the publisher skipped the group after all, so its readers end
/// with SKIP and the key is skipped for good. Only a group that finished here contradicts
/// the skip, which keeps it (and warns).
#[kio::test]
async fn a_skip_supersedes_an_arriving_group_but_not_a_finished_one() {
	let version = Version::Lite07;
	let mut responses = Vec::new();
	for resp in [
		lite::SubscribeResponse::Start(start_answer(version, None)),
		lite::SubscribeResponse::Skip(lite::SubscribeSkip { groups: 1..3 }),
	] {
		resp.encode(
			&mut crate::coding::Encoder::new(&mut responses, version.into()),
			version,
		)
		.unwrap();
	}
	// No FIN: the subscription stays open, so only the SKIP ends the group.
	let session = crate::lite::test_transport::ScriptedSession::new(responses);
	let subscriber = Subscriber::new(SubscriberConfig {
		link: None,
		runtime: crate::clock::sim(),
		session: crate::driver::Transport::new(session.clone()),
		origin: origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce(),
		recv_bandwidth: None,
		version,
		peer_setup: crate::lite::PeerSetup::new(false, crate::transport::Address::Setup),
		peer_node: crate::NodeId::TEST_PEER,
		cost: None,
		going_away: Default::default(),
		auth: crate::auth::Link::new(false),
		announces: Default::default(),
		announce_bytes: Default::default(),
		tracks: Default::default(),
		viewers: Default::default(),
	});
	let serve = TrackServe {
		validity: Default::default(),
		route: None,
		source: None,
		subscriber,
		path: Path::from_static("room"),
		identity: None,
		node: None,
		name: "video".to_string(),
		meta: false,
		share: None,
		told: None,
	};
	let broadcast = crate::broadcast::Info::new().produce();
	let request = broadcast.reserve_track("video").unwrap();
	let serving = ServeLoop::new(&serve, request, crate::track::Info::timed());
	let producer = serving.serving.clone();
	let mut finished = serving.serving.create_empty(group::Info { start: 1 }).unwrap();
	finished
		.write_frame(Frame::new(finished.key_time(), b"1".as_slice()))
		.unwrap();
	finished.finish().unwrap();
	let mut arriving = serving.serving.create_empty(group::Info { start: 2 }).unwrap();
	arriving
		.write_frame(Frame::new(arriving.key_time(), b"2".as_slice()))
		.unwrap();
	let mut reader = broadcast
		.consume()
		.track("video")
		.unwrap()
		.subscribe(
			crate::track::Subscription::default()
				.with_ranges([crate::track::Range::ALL])
				.ordered(crate::track::Order::Ascending),
		)
		.await
		.unwrap();
	let mut first = reader.recv_group().await.unwrap().unwrap();
	assert_eq!(first.start, 1);
	let mut group = reader.recv_group().await.unwrap().unwrap();
	assert_eq!(group.read_frame().await.unwrap().unwrap().payload.as_ref(), b"2");

	let gate = serve.gate();
	let mut running = TrackServeRun {
		serve,
		state: TrackRunState::Serve(serving),
		gate,
		datagrams: None,
		finished: None,
	};
	assert!(kio::Task::poll(&mut running, &kio::Waiter::noop()).is_pending());

	let res = group.read_frame().now_or_never();
	assert!(
		matches!(&res, Some(Err(Error::Stream(crate::StreamError::Skip)))),
		"{res:?}"
	);
	assert!(
		arriving
			.write_frame(Frame::new(arriving.key_time(), b"x".as_slice()))
			.is_err(),
		"the superseded copy takes no more frames"
	);
	assert_eq!(
		producer.skipped(1..3).iter().cloned().collect::<Vec<_>>(),
		vec![2..3],
		"the arriving group is skipped, the finished one kept"
	);
	assert_eq!(first.read_frame().await.unwrap().unwrap().payload.as_ref(), b"1");
	// The contradiction the warning names: a skip of the finished group keeps it. Wider than the
	// last, as a repeat reports nothing.
	assert_eq!(
		producer.skip_received(0..3).iter().cloned().collect::<Vec<_>>(),
		vec![1..2]
	);
}

/// A finished copy still serving fetches while our FIN waits for the publisher ends once
/// the session no longer allows the broadcast, rather than outliving the grant.
#[kio::test]
async fn a_revoked_grant_ends_a_finished_copy_awaiting_its_fin() {
	let (session, _peer) = crate::transport::memory::pair(Default::default());
	let auth = crate::auth::Link::new(false);
	auth.handle().authorize(&crate::auth::Grant::all());
	let subscriber = Subscriber::new(SubscriberConfig {
		link: None,
		runtime: crate::clock::sim(),
		session: crate::driver::Transport::new(session.clone()),
		origin: origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce(),
		recv_bandwidth: None,
		version: Version::Lite07,
		peer_setup: crate::lite::PeerSetup::new(false, crate::transport::Address::Setup),
		peer_node: crate::NodeId::TEST_PEER,
		cost: None,
		going_away: Default::default(),
		auth: auth.clone(),
		announces: Default::default(),
		announce_bytes: Default::default(),
		tracks: Default::default(),
		viewers: Default::default(),
	});
	let serve = TrackServe {
		validity: Default::default(),
		route: None,
		source: None,
		subscriber,
		path: Path::from_static("room"),
		identity: None,
		node: None,
		name: "video".to_string(),
		meta: false,
		share: None,
		told: None,
	};
	let broadcast = crate::broadcast::Info::new().produce();
	let serve_loop = ServeLoop::new(
		&serve,
		broadcast.reserve_track("video").unwrap(),
		crate::track::Info::timed(),
	);
	let track = serve_loop.serving.clone();
	let finished = FinishedServe {
		serving: Some(serve_loop.serving),
		demand: serve_loop.demand,
		dynamic: serve_loop.dynamic,
		fetches: serve_loop.fetches,
		range_fills: RangeFills::per_run(),
		asks: Vec::new(),
		priority: 0,
		probes: Default::default(),
		next_probe: 0,
		placed: Default::default(),
		asked: Default::default(),
		doubts: Default::default(),
		closed: serve_loop.closed,
	};
	// A reader holds the finished copy.
	let _reader = broadcast
		.consume()
		.track("video")
		.unwrap()
		.subscribe(None)
		.await
		.unwrap();
	let gate = serve.gate();
	let mut running = TrackServeRun {
		serve,
		state: TrackRunState::Finish {
			closing: None,
			reader: None,
			_working: crate::session::Work::default().start(),
		},
		gate,
		datagrams: None,
		finished: Some(Box::new(finished)),
	};

	auth.handle().authorize(&crate::auth::Grant::default());
	let waiter = kio::Waiter::noop();
	let _ = kio::Task::poll(&mut running, &waiter);
	assert!(running.finished.is_none(), "the finished copy outlived its grant");
	let closed = track.poll_closed(&waiter);
	assert!(
		matches!(
			closed,
			Poll::Ready(Err(Error::Stream(crate::StreamError::Unauthorized)))
		),
		"{closed:?}"
	);
}

/// A finished copy's reader waiting on a time its probes can't ask, the last key, is failed
/// rather than left waiting for good.
#[kio::test]
async fn a_finished_copy_refuses_a_time_start_at_the_last_key() {
	let (session, _peer) = crate::transport::memory::pair(Default::default());
	let subscriber = Subscriber::new(SubscriberConfig {
		link: None,
		runtime: crate::clock::sim(),
		session: crate::driver::Transport::new(session.clone()),
		origin: origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce(),
		recv_bandwidth: None,
		version: Version::Lite07,
		peer_setup: crate::lite::PeerSetup::new(false, crate::transport::Address::Setup),
		peer_node: crate::NodeId::TEST_PEER,
		cost: None,
		going_away: Default::default(),
		auth: crate::auth::Link::new(false),
		announces: Default::default(),
		announce_bytes: Default::default(),
		tracks: Default::default(),
		viewers: Default::default(),
	});
	let serve = TrackServe {
		validity: Default::default(),
		route: None,
		source: None,
		subscriber,
		path: Path::from_static("room"),
		identity: None,
		node: None,
		name: "video".to_string(),
		meta: false,
		share: None,
		told: None,
	};
	let broadcast = crate::broadcast::Info::new().produce();
	let serve_loop = ServeLoop::new(
		&serve,
		broadcast.reserve_track("video").unwrap(),
		crate::track::Info::timed(),
	);
	let mut track = serve_loop.serving.clone();
	track.finish_at(Position::group(10)).unwrap();
	let mut finished = FinishedServe {
		serving: Some(serve_loop.serving),
		demand: serve_loop.demand,
		dynamic: serve_loop.dynamic,
		fetches: serve_loop.fetches,
		range_fills: RangeFills::per_run(),
		asks: Vec::new(),
		priority: 0,
		probes: Default::default(),
		next_probe: 0,
		placed: Default::default(),
		asked: Default::default(),
		doubts: Default::default(),
		closed: serve_loop.closed,
	};
	let reader = broadcast
		.consume()
		.track("video")
		.unwrap()
		.subscribe(
			track::Subscription::default()
				.with_ranges([track::Range {
					start: crate::track::Start::Time(u64::MAX),
					end: None,
					..Default::default()
				}])
				.with_max(None),
		)
		.await
		.unwrap();
	let mut ordered = reader.ordered();
	assert!(ordered.next_item().now_or_never().is_none(), "waits on its upstream");

	finished.probe(&serve, true, &kio::Waiter::noop()).unwrap();
	assert_eq!(finished.asks, [u64::MAX], "the reader asks the last key");
	let res = ordered.next_item().now_or_never();
	assert!(
		matches!(res, Some(Err(_))),
		"{:?}",
		res.map(|res| res.map(|item| item.is_some()))
	);
}

/// Drive the subscriber with a peer's response bytes followed by FIN.
async fn check_subscription_fin(version: Version, responses: Vec<u8>, clean: bool) {
	let session = crate::lite::test_transport::ScriptedSession::eof(responses);
	let origin = origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
	let subscriber = Subscriber::new(SubscriberConfig {
		link: None,
		runtime: crate::clock::sim(),
		session: crate::driver::Transport::new(session.clone()),
		origin,
		recv_bandwidth: None,
		version,
		peer_setup: crate::lite::PeerSetup::new(false, crate::transport::Address::Setup),
		peer_node: crate::NodeId::TEST_PEER,
		cost: None,
		going_away: Default::default(),
		auth: crate::auth::Link::new(false),
		announces: Default::default(),
		announce_bytes: Default::default(),
		tracks: Default::default(),
		viewers: Default::default(),
	});
	let serve = TrackServe {
		validity: Default::default(),
		route: None,
		source: None,
		subscriber,
		path: Path::from_static("room"),
		identity: None,
		node: None,
		name: "video".to_string(),
		meta: false,
		share: None,
		told: None,
	};
	let broadcast = crate::broadcast::Info::new().produce();
	let request = broadcast.reserve_track("video").unwrap();
	let serving = ServeLoop::new(&serve, request, crate::track::Info::timed());
	let mut reader = broadcast
		.consume()
		.track("video")
		.unwrap()
		.subscribe(None)
		.await
		.unwrap();
	let gate = serve.gate();
	let mut running = TrackServeRun {
		serve,
		state: TrackRunState::Serve(serving),
		gate,
		datagrams: None,
		finished: None,
	};
	// A finished copy stays for its reader, serving fetches; the subscription is what
	// settles.
	let run = poll_run(&mut running, &kio::Waiter::noop());
	assert!(
		matches!(running.state, TrackRunState::Done),
		"{version:?}: FIN must settle immediately"
	);
	assert_eq!(run.is_ready(), !clean, "{version:?}: only a finished copy stays");
	if clean {
		assert!(reader.recv_group().await.unwrap().is_none());
	} else {
		assert!(matches!(reader.recv_group().await, Err(Error::ProtocolViolation)));
	}
}

fn fin_responses(version: Version, started: bool, clean: bool) -> Vec<u8> {
	let mut responses = Vec::new();
	if started {
		lite::SubscribeResponse::Start(start_answer(version, None))
			.encode(
				&mut crate::coding::Encoder::new(&mut responses, version.into()),
				version,
			)
			.unwrap();
	}
	if clean {
		lite::SubscribeResponse::End(lite::SubscribeEnd { group: 0 })
			.encode(
				&mut crate::coding::Encoder::new(&mut responses, version.into()),
				version,
			)
			.unwrap();
	}
	responses
}

#[kio::test]
async fn bare_fin_requires_subscribe_end() {
	for version in [Version::Lite05, Version::Lite06, Version::Lite07] {
		for (started, clean) in [(false, false), (true, false), (false, true)] {
			check_subscription_fin(version, fin_responses(version, started, clean), clean).await;
		}
	}
}

#[kio::test]
#[ignore = "requires Bun; run by just test bare-fin in interop CI"]
async fn bare_fin_interop() {
	for version in [Version::Lite05, Version::Lite06, Version::Lite07] {
		for (started, clean) in [(false, false), (true, false), (false, true)] {
			let responses = fin_responses(version, started, clean);
			let responses = crate::test_interop::fin(crate::Version::from(version).alpn(), started, clean, responses);
			check_subscription_fin(version, responses, clean).await;
		}
	}
}

/// SUBSCRIBE_START at group 0 and SUBSCRIBE_END at 1: the publisher ended the track
/// owing group 0.
fn owed_responses(version: Version) -> Vec<u8> {
	let mut responses = Vec::new();
	let mut encoder = crate::coding::Encoder::new(&mut responses, version.into());
	lite::SubscribeResponse::Start(start_answer(version, None))
		.encode(&mut encoder, version)
		.unwrap();
	lite::SubscribeResponse::End(lite::SubscribeEnd { group: 1 })
		.encode(&mut encoder, version)
		.unwrap();
	responses
}

/// Drive the subscriber with a peer's response bytes and FIN, owing a group that never
/// arrives, then close the session: the track ends with the session's error.
async fn check_owed_tail_death(version: Version, responses: Vec<u8>) {
	let session = crate::lite::test_transport::ScriptedSession::eof(responses);
	let subscriber = Subscriber::new(SubscriberConfig {
		link: None,
		runtime: crate::clock::sim(),
		session: crate::driver::Transport::new(session.clone()),
		origin: origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce(),
		recv_bandwidth: None,
		version,
		peer_setup: crate::lite::PeerSetup::new(false, crate::transport::Address::Setup),
		peer_node: crate::NodeId::TEST_PEER,
		cost: None,
		going_away: Default::default(),
		auth: crate::auth::Link::new(false),
		announces: Default::default(),
		announce_bytes: Default::default(),
		tracks: Default::default(),
		viewers: Default::default(),
	});
	let serve = TrackServe {
		validity: Default::default(),
		route: None,
		source: None,
		subscriber,
		path: Path::from_static("room"),
		identity: None,
		node: None,
		name: "video".to_string(),
		meta: false,
		share: None,
		told: None,
	};
	let broadcast = crate::broadcast::Info::new().produce();
	let serving = ServeLoop::new(&serve, broadcast.reserve_track("video").unwrap(), Default::default());
	let mut reader = broadcast
		.consume()
		.track("video")
		.unwrap()
		.subscribe(None)
		.await
		.unwrap();
	let gate = serve.gate();
	let mut running = TrackServeRun {
		serve,
		state: TrackRunState::Serve(serving),
		gate,
		datagrams: None,
		finished: None,
	};
	assert!(
		poll_run(&mut running, &kio::Waiter::noop()).is_pending(),
		"{version:?}: the tail still owes group 0"
	);
	crate::transport::poll::Session::close(&session, crate::SessionError::App(7).to_code(), "died");
	assert!(poll_run(&mut running, &kio::Waiter::noop()).is_ready());
	let res = reader.recv_group().await.err();
	assert!(matches!(res, Some(Error::Session(_))), "{version:?}: {res:?}");
}

#[kio::test]
async fn an_owed_tail_aborts_at_session_death() {
	for version in [Version::Lite05, Version::Lite06, Version::Lite07] {
		check_owed_tail_death(version, owed_responses(version)).await;
	}
}

/// A failed subscription reads a stream whose header arrived to its end before it gives
/// the track back, but only while someone holds the copy: once nobody does, a stream the
/// publisher never finishes cannot keep the subscription.
#[kio::test]
async fn a_failed_subscription_drains_only_while_wanted() {
	for wanted in [true, false] {
		let version = Version::Lite06;
		let mut responses = Vec::new();
		lite::SubscribeResponse::Start(start_answer(version, None))
			.encode(
				&mut crate::coding::Encoder::new(&mut responses, version.into()),
				version,
			)
			.unwrap();
		let session = crate::lite::test_transport::ScriptedSession::new(responses);
		let subscriber = Subscriber::new(SubscriberConfig {
			link: None,
			runtime: crate::clock::sim(),
			session: crate::driver::Transport::new(session.clone()),
			origin: origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce(),
			recv_bandwidth: None,
			version,
			peer_setup: crate::lite::PeerSetup::new(false, crate::transport::Address::Setup),
			peer_node: crate::NodeId::TEST_PEER,
			cost: None,
			going_away: Default::default(),
			auth: crate::auth::Link::new(false),
			announces: Default::default(),
			announce_bytes: Default::default(),
			tracks: Default::default(),
			viewers: Default::default(),
		});
		let serve = TrackServe {
			validity: Default::default(),
			route: None,
			source: None,
			subscriber,
			path: Path::from_static("room"),
			identity: None,
			node: None,
			name: "video".to_string(),
			meta: false,
			share: None,
			told: None,
		};
		let broadcast = crate::broadcast::Info::new().produce();
		let serving = ServeLoop::new(
			&serve,
			broadcast.reserve_track("video").unwrap(),
			crate::track::Info::timed(),
		);
		let mut reader = broadcast
			.consume()
			.track("video")
			.unwrap()
			.subscribe(None)
			.await
			.unwrap();
		let gate = serve.gate();
		let mut running = TrackServeRun {
			serve,
			state: TrackRunState::Serve(serving),
			gate,
			datagrams: None,
			finished: None,
		};
		assert!(kio::Task::poll(&mut running, &kio::Waiter::noop()).is_pending());

		// A group stream whose header arrived, still being read.
		let reading = {
			let subscribes = running.serve.subscriber.subscribes.lock();
			let (_, entry) = subscribes.iter().next().expect("subscribed");
			Reading::open(&entry.tail, Some(0), running.serve.subscriber.runtime.now())
		};
		session.close(crate::lite::test_transport::Close::ResetStream(64 + 7));
		assert!(
			kio::Task::poll(&mut running, &kio::Waiter::noop()).is_pending(),
			"wanted={wanted}: the stream being read holds the track"
		);

		match wanted {
			true => {
				drop(reading);
				assert!(kio::Task::poll(&mut running, &kio::Waiter::noop()).is_ready());
				assert!(reader.recv_group().await.is_err(), "the track is given back failed");
			}
			false => {
				drop(reader);
				assert!(
					kio::Task::poll(&mut running, &kio::Waiter::noop()).is_ready(),
					"nobody holds the copy"
				);
				assert!(running.serve.subscriber.subscribes.lock().is_empty());
				drop(reading);
			}
		}
	}
}

/// Both runtimes abort a track whose tail the other's publisher still owed when the
/// session died.
#[kio::test]
#[ignore = "requires Bun; run by just test bare-fin in interop CI"]
async fn owed_tail_death_interop() {
	for version in [Version::Lite05, Version::Lite06, Version::Lite07] {
		let responses = crate::test_interop::owed_tail(crate::Version::from(version).alpn(), owed_responses(version));
		check_owed_tail_death(version, responses).await;
	}
}

/// The session routes a datagram to its datagram track's subscription by Subscribe ID,
/// dropping a body past the wire cap.
#[kio::test]
async fn route_datagram_delivers_to_its_subscription() {
	for version in [Version::Lite05, Version::Lite06, Version::Lite07] {
		let origin = origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
		let subscriber = Subscriber::new(SubscriberConfig {
			link: None,
			runtime: crate::clock::sim(),
			session: crate::driver::Transport::new(SinkSession::default()),
			origin,
			recv_bandwidth: None,
			version,
			peer_setup: crate::lite::PeerSetup::new(false, crate::transport::Address::Setup),
			peer_node: crate::NodeId::TEST_PEER,
			cost: None,
			going_away: Default::default(),
			auth: crate::auth::Link::new(false),
			announces: Default::default(),
			announce_bytes: Default::default(),
			tracks: Default::default(),
			viewers: Default::default(),
		});

		let producer = datagram::Info::default()
			.with_timescale(Timescale::MILLI)
			.produce("datagrams");
		let mut received = producer.consume();
		subscriber.datagrams.lock().insert(
			1,
			DatagramEntry {
				producer,
				timescale: Some(Timescale::MILLI),
			},
		);
		let mut witness = received.clone();
		let mut recv = || received.poll_recv(&kio::Waiter::noop());

		let payload = |key, size| {
			lite::Datagram {
				subscribe: 1,
				sequence: (!version.has_datagram_tracks()).then_some(key),
				timestamp: key,
				payload: bytes::Bytes::from(vec![0; size]),
			}
			.encode_bytes(version)
			.unwrap()
		};
		assert_eq!(subscriber.route_datagram(payload(1, 1)).unwrap(), None);
		let Poll::Ready(Ok(Some(datagram))) = recv() else {
			panic!("{version}: the datagram was not delivered");
		};
		assert_eq!(datagram.timestamp, Timestamp::new(1, Timescale::MILLI).unwrap());
		// Lite-05/06 name a sequence the datagram keeps for the next hop; lite-07 has none.
		let Poll::Ready(Ok(Some((_, wire)))) = witness.poll_recv_wire(&kio::Waiter::noop()) else {
			panic!("{version}: the datagram was not buffered");
		};
		assert_eq!(wire, (!version.has_datagram_tracks()).then_some(1), "{version}");

		let max_payload = 1200 - payload(2, 0).len();
		let oversized = payload(2, max_payload + 1);
		assert_eq!(oversized.len(), 1201);
		assert_eq!(subscriber.route_datagram(oversized).unwrap(), None);
		assert!(recv().is_pending(), "oversized body was delivered");
		let boundary = payload(3, max_payload);
		assert_eq!(boundary.len(), 1200);
		assert_eq!(subscriber.route_datagram(boundary).unwrap(), None);
		assert!(matches!(recv(), Poll::Ready(Ok(Some(datagram))) if datagram.timestamp.value() == 3));

		// An unknown subscription's datagram goes nowhere, and names it.
		let mut other = payload(4, 1).to_vec();
		other[usize::from(version.has_datagram_tracks())] = 2;
		assert_eq!(subscriber.route_datagram(other.into()).unwrap(), Some(2));
		assert!(recv().is_pending());
	}
}

/// A lite-05 subscribe still waiting on TRACK_INFO is not in the subscribe map.
/// Dropping that machine must reject the origin request with the session's error.
#[kio::test]
async fn session_death_rejects_a_track_waiting_for_info() {
	let subscriber = Subscriber::new(SubscriberConfig {
		link: None,
		runtime: crate::clock::sim(),
		session: crate::driver::Transport::new(SinkSession::default()),
		origin: origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce(),
		recv_bandwidth: None,
		version: VERSION,
		peer_setup: crate::lite::PeerSetup::new(false, crate::transport::Address::Setup),
		peer_node: crate::NodeId::TEST_PEER,
		cost: None,
		going_away: Default::default(),
		auth: crate::auth::Link::new(false),
		announces: Default::default(),
		announce_bytes: Default::default(),
		tracks: Default::default(),
		viewers: Default::default(),
	});

	let broadcast = crate::broadcast::Info::new().produce();
	let mut dynamic = broadcast.requests();
	let consumer = broadcast.consume();
	let mut waiting = std::pin::pin!(consumer.track("video").unwrap().subscribe(None));
	assert!(
		futures_util::poll!(waiting.as_mut()).is_pending(),
		"waiting on the publisher"
	);
	let request = dynamic.requested_track().now_or_never().unwrap().expect("request");

	let run = TrackServeRun::new(
		TrackServe {
			validity: Default::default(),
			route: None,
			source: None,
			subscriber: subscriber.clone(),
			path: Path::from_static("room"),
			identity: None,
			node: None,
			name: "video".to_string(),
			meta: false,
			share: None,
			told: None,
		},
		request,
	);
	let death = Error::Session(crate::SessionError::App(7));
	subscriber.note_end(&death);
	drop(run);

	let ended = waiting.now_or_never().expect("subscribe must end");
	assert!(
		matches!(ended, Err(Error::Session(crate::SessionError::App(7)))),
		"waiting track did not end with the session error"
	);
}

#[kio::test]
async fn announce_interest_waits_for_credit() {
	for version in [Version::Lite04, Version::Lite06] {
		let origin = origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
		let _interest = origin.consume().routes();
		let session = crate::lite::test_transport::ScriptedSession::new(Vec::new()).without_credit();
		let log = session.log.clone();
		let subscriber = Subscriber::new(SubscriberConfig {
			link: None,
			runtime: crate::clock::sim(),
			session: crate::driver::Transport::new(session.clone()),
			origin,
			recv_bandwidth: None,
			version,
			peer_setup: crate::lite::PeerSetup::new(false, crate::transport::Address::Setup),
			cost: Some(1),
			peer_node: crate::NodeId::TEST_PEER,
			going_away: Default::default(),
			auth: crate::auth::Link::new(false),
			announces: Default::default(),
			announce_bytes: Default::default(),
			tracks: Default::default(),
			viewers: Default::default(),
		});
		let mut driver = SubscriberDriver::new(
			subscriber,
			Vec::new(),
			None,
			false,
			Routes::Streams(route_stream::Publish::idle()),
		);
		assert!(driver.poll(&kio::Waiter::noop()).is_pending());
		kio::clock::sleep(std::time::Duration::from_secs(20)).await;
		assert!(driver.poll(&kio::Waiter::noop()).is_pending());
		assert_eq!(log.bi_opens(), 0, "{version}: interest waits without a stream");
		assert!(log.closes().is_empty(), "{version}: waiting keeps the session");

		session.grant_credit();
		let _ = driver.poll(&kio::Waiter::noop());
		assert_eq!(log.bi_opens(), 1, "{version}: interest opens once credit returns");
	}
}

/// A track still waiting on TRACK_INFO ends once nobody wants it, whether its TRACK
/// transport header never finished, its request is stuck in
/// send, or its peer never answers.
/// Otherwise every request a relay's front abandons (a failover, a reader leaving)
/// holds a task, a stream, and the track until the peer answers, which may be never.
#[kio::test]
async fn an_unused_track_stops_waiting_for_info() {
	// A closed gate holds the TRACK request in its send; an open one sends it to a
	// peer that never answers.
	let (closed, open) = (kio::Producer::new(false), kio::Producer::new(true));
	for (stage, session) in [
		("open", SinkSession::default()),
		("send", SinkSession::gated_bi(closed.consume())),
		("read", SinkSession::gated_bi(open.consume())),
	] {
		let subscriber = Subscriber::new(SubscriberConfig {
			link: None,
			runtime: crate::clock::sim(),
			session: crate::driver::Transport::new(session.clone()),
			origin: origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce(),
			recv_bandwidth: None,
			version: VERSION,
			peer_setup: crate::lite::PeerSetup::new(false, crate::transport::Address::Setup),
			peer_node: crate::NodeId::TEST_PEER,
			cost: None,
			going_away: Default::default(),
			auth: crate::auth::Link::new(false),
			announces: Default::default(),
			announce_bytes: Default::default(),
			tracks: Default::default(),
			viewers: Default::default(),
		});

		let broadcast = crate::broadcast::Info::new().produce();
		let mut dynamic = broadcast.requests();
		let consumer = broadcast.consume();
		let mut waiting = Box::pin(consumer.track("video").unwrap().subscribe(None));
		assert!(
			futures_util::poll!(waiting.as_mut()).is_pending(),
			"{stage}: waiting on the publisher"
		);
		let request = dynamic.requested_track().now_or_never().unwrap().expect("request");

		let mut run = TrackServeRun::new(
			TrackServe {
				validity: Default::default(),
				route: None,
				source: None,
				subscriber,
				path: Path::from_static("room"),
				identity: None,
				node: None,
				name: "video".to_string(),
				meta: false,
				share: None,
				told: None,
			},
			request,
		);
		let waiter = kio::Waiter::noop();
		assert!(
			kio::Task::poll(&mut run, &waiter).is_pending(),
			"{stage}: waits while the track is wanted"
		);

		drop(waiting);
		assert!(
			kio::Task::poll(&mut run, &waiter).is_ready(),
			"{stage}: an unused track kept waiting on TRACK_INFO"
		);
	}
}

/// A subscriber on `version` over `session`, whose peer's SETUP was already read.
fn pipelining(session: crate::driver::Transport, version: Version) -> Subscriber {
	let peer_setup = crate::lite::PeerSetup::new(false, crate::transport::Address::Setup);
	peer_setup.set(lite::Setup::default()).unwrap();
	Subscriber::new(SubscriberConfig {
		link: None,
		runtime: crate::clock::sim(),
		session,
		origin: origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce(),
		recv_bandwidth: None,
		version,
		peer_setup,
		peer_node: crate::NodeId::TEST_PEER,
		cost: None,
		going_away: Default::default(),
		auth: crate::auth::Link::new(false),
		announces: Default::default(),
		announce_bytes: Default::default(),
		tracks: Default::default(),
		viewers: Default::default(),
	})
}

/// A subscription to `video` over `subscriber`, waiting on the run that serves it.
fn subscribing(
	subscriber: &Subscriber,
	subscription: Subscription,
) -> (kio::Pending<crate::track::Subscribing>, TrackServeRun) {
	let broadcast = crate::broadcast::Info::new().produce();
	let mut dynamic = broadcast.requests();
	let mut waiting = broadcast.consume().track("video").unwrap().subscribe(subscription);
	assert!((&mut waiting).now_or_never().is_none(), "waiting on the publisher");
	let request = dynamic.requested_track().now_or_never().unwrap().expect("request");
	(waiting, serving(subscriber, request))
}

/// The run that serves `request` over `subscriber`.
fn serving(subscriber: &Subscriber, request: crate::track::Request) -> TrackServeRun {
	let serve = TrackServe {
		validity: Default::default(),
		route: None,
		source: None,
		subscriber: subscriber.clone(),
		path: Path::from_static("room"),
		identity: None,
		node: None,
		name: "video".to_string(),
		meta: false,
		share: subscriber.version.has_skip().then(|| subscriber.budget.open()),
		told: None,
	};
	TrackServeRun::new(serve, request)
}

/// What `session` wrote on its `stream`th send stream.
fn sent(log: &crate::lite::test_transport::Log, stream: usize) -> Vec<u8> {
	log.trail()
		.into_iter()
		.filter(|(id, _)| *id == stream)
		.filter_map(|(_, sent)| match sent {
			crate::lite::test_transport::Sent::Write(bytes) => Some(bytes),
			_ => None,
		})
		.flatten()
		.collect()
}

/// The SUBSCRIBE a request stream carried, and whether anything followed it.
fn sent_subscribe(wire: &[u8], version: Version) -> (lite::Subscribe<'static>, bool) {
	let mut wire = wire;
	assert_eq!(
		crate::coding::decode_buf(&mut wire, version, |r, v| lite::ControlType::decode(r, v)).unwrap(),
		lite::ControlType::Subscribe
	);
	let msg = crate::coding::decode_from(&mut wire, version, lite::Subscribe::decode).unwrap();
	(msg.into_owned(), !wire.is_empty())
}

/// On lite-05 and later the SUBSCRIBE goes out beside its TRACK, registered before the
/// TRACK_INFO its copy is accepted with.
#[kio::test]
async fn a_subscribe_goes_out_with_its_track() {
	for version in [Version::Lite05, Version::Lite06, Version::Lite07] {
		let session = crate::lite::test_transport::ScriptedSession::per_stream(vec![Vec::new(), Vec::new()]);
		let subscriber = pipelining(crate::driver::Transport::new(session.clone()), version);
		let (mut waiting, mut run) = subscribing(&subscriber, Subscription::default().prioritized(3));
		assert!(kio::Task::poll(&mut run, &kio::Waiter::noop()).is_pending());

		let track = sent(&session.log, 0);
		let mut track = track.as_slice();
		assert_eq!(
			crate::coding::decode_buf(&mut track, version, |r, v| lite::ControlType::decode(r, v)).unwrap(),
			lite::ControlType::Track,
			"{version}: the TRACK opens first"
		);
		let (msg, trailing) = sent_subscribe(&sent(&session.log, 1), version);
		assert_eq!((msg.id, msg.track.as_ref(), msg.priority), (0, "video", 3), "{version}");
		assert!(!trailing, "{version}");
		assert!(
			subscriber
				.subscribes
				.lock()
				.get(&0)
				.is_some_and(|entry| !entry.is_ready()),
			"{version}: registered with its copy pending"
		);
		assert!((&mut waiting).now_or_never().is_none(), "{version}: no TRACK_INFO yet");
	}
}

/// An in-flight TRACK survives withdrawal, like its pipelined SUBSCRIBE, but
/// never accepts a replacement identity's info.
#[kio::test]
async fn an_in_flight_track_info_keeps_its_identity() {
	for version in [Version::Lite05, Version::Lite06, Version::Lite07] {
		for replace in [false, true] {
			let session = crate::lite::test_transport::ScriptedSession::new(Vec::new());
			let subscriber = pipelining(crate::driver::Transport::new(session.clone()), version);
			let (_waiting, mut run) = subscribing(&subscriber, Subscription::default());
			let route = kio::Producer::new(());
			run.serve.route = Some(route.consume());
			let mut selection = crate::model::TestSelection::new();
			run.serve.validity = selection.validity();
			let mut fetch = TrackInfoFetch::new(&run.serve);
			let waiter = kio::Waiter::noop();
			assert!(fetch.poll_fetch(&run.serve, true, &waiter).is_pending());
			drop(route);
			selection.withdraw();
			if replace {
				selection.replace();
			} else {
				assert!(
					fetch.poll_fetch(&run.serve, true, &waiter).is_pending(),
					"{version}: the request already went out"
				);
			}

			let mut info = Vec::new();
			lite::TrackInfo {
				refresh: crate::track::Refresh::default(),
				priority: 0,
				max_age: None,
				timescale: Some(Timescale::MILLI),
				compression: crate::track::Compression::None,
			}
			.encode(&mut crate::coding::Encoder::new(&mut info, version.into()), version)
			.unwrap();
			session.push(&info);
			let result = fetch.poll_fetch(&run.serve, true, &waiter);
			if replace {
				assert!(
					matches!(
						result,
						Poll::Ready(Err(crate::track::Refusal::Failed {
							err: Error::Stream(crate::StreamError::Unroutable),
							..
						}))
					),
					"{version}"
				);
			} else {
				assert!(matches!(result, Poll::Ready(Ok(_))), "{version}");
			}
		}
	}
}

fn track_info_bytes(version: Version) -> Vec<u8> {
	let mut info = Vec::new();
	lite::TrackInfo {
		refresh: crate::track::Refresh::default(),
		priority: 0,
		max_age: Some(Duration::from_secs(1)),
		timescale: Some(Timescale::MILLI),
		compression: crate::track::Compression::None,
	}
	.encode(&mut crate::coding::Encoder::new(&mut info, version.into()), version)
	.unwrap();
	info
}

/// Accepting the TRACK_INFO sends no SUBSCRIBE_UPDATE, even when the publisher keeps
/// groups for less than the subscriber waits: the publisher applies its own max age.
#[kio::test]
async fn accepting_track_info_sends_no_subscribe_update() {
	for version in [Version::Lite05, Version::Lite06, Version::Lite07] {
		let info = track_info_bytes(version);
		let session = crate::lite::test_transport::ScriptedSession::per_stream(vec![info, Vec::new()]);
		let subscriber = pipelining(crate::driver::Transport::new(session.clone()), version);
		let wait = Duration::from_secs(10);
		let (waiting, mut run) = subscribing(&subscriber, Subscription::default().with_max(wait));
		for _ in 0..4 {
			let _ = kio::Task::poll(&mut run, &kio::Waiter::noop());
		}
		waiting.now_or_never().expect("accepted").unwrap();

		let (msg, trailing) = sent_subscribe(&sent(&session.log, 1), version);
		// Lite-07 carries it on the live join, an older wire as the subscription's.
		let max = match version.has_ranges() {
			true => match msg.ranges[..] {
				[
					lite::Range {
						start: Some(lite::Anchor::Live { max, .. }),
						..
					},
				] => max,
				_ => panic!("{version}: one live join, got {:?}", msg.ranges),
			},
			false => msg.max_delay,
		};
		assert_eq!(max, Some(wait), "{version}: the subscriber's own max age");
		assert!(!trailing, "{version}: a SUBSCRIBE_UPDATE followed the accept");
	}
}

/// A wire before lite-07 carries the demand's widest live max as its one Subscriber Max
/// Age, even once its span narrows to a start, here the newest group an idle copy cached.
#[kio::test]
async fn a_span_narrowed_to_a_start_keeps_the_demands_max_age() {
	for version in [Version::Lite05, Version::Lite06] {
		let mut h = Harness::new(version);
		let mut cached = h.producer.create_empty(group::Info { start: 3 }).unwrap();
		cached.write_frame(Frame::new(cached.key_time(), &b"x"[..])).unwrap();
		cached.finish().unwrap();
		h.producer.set_idle();

		let wait = Duration::from_secs(10);
		let mut sub = Sub::None;
		let demand = Subscription::default().with_max(wait);
		h.serve
			.handle_subscription(&mut h.producer, &mut sub, Some(demand), true)
			.await
			.unwrap();

		let (msg, _) = sent_subscribe(&h.wire(), version);
		assert!(
			matches!(
				msg.ranges[..],
				[lite::Range {
					start: Some(lite::Anchor::Absolute(position)),
					..
				}] if position.group == 3
			),
			"{version}: asked from the newest cached group, got {:?}",
			msg.ranges
		);
		assert_eq!(msg.max_delay, Some(wait), "{version}: the demand's max age");
	}
}

/// A TRACK reset while its SUBSCRIBE is live rejects the request, so the origin can try
/// another route, and resets the SUBSCRIBE.
#[kio::test]
async fn a_reset_track_rejects_the_request_and_resets_its_subscribe() {
	for version in [Version::Lite05, Version::Lite06, Version::Lite07] {
		let session = crate::lite::test_transport::ScriptedSession::per_stream_reset(vec![Vec::new(), Vec::new()]);
		let subscriber = pipelining(crate::driver::Transport::new(session.clone()), version);
		let (waiting, mut run) = subscribing(&subscriber, Subscription::default());
		assert!(kio::Task::poll(&mut run, &kio::Waiter::noop()).is_ready());

		assert!(waiting.now_or_never().expect("rejected").is_err(), "{version}");
		assert!(
			session
				.log
				.trail()
				.iter()
				.any(|(stream, sent)| *stream == 1 && matches!(sent, crate::lite::test_transport::Sent::Reset(_))),
			"{version}: the SUBSCRIBE was not reset"
		);
		assert!(subscriber.subscribes.lock().is_empty(), "{version}");
	}
}

/// A group stream that beat its TRACK_INFO has its group opened by the accept. A copy that
/// cancels its subscription before that stream takes the group never held it: with the
/// track's end already declared, the next reader waits for the next subscription to send
/// it, rather than reading a track that ended with nothing.
#[kio::test]
async fn an_idle_cancel_owes_the_group_no_parked_stream_took() {
	let version = Version::Lite07;
	let mut group = Vec::new();
	let mut w = crate::coding::Encoder::new(&mut group, version.into());
	lite::DataType::Group.encode(&mut w, version).unwrap();
	lite::Group {
		subscribe: 0,
		key: 0,
		frame_start: 0,
	}
	.encode(&mut w, version)
	.unwrap();
	w.varint(2).unwrap();
	w.u8(7);
	let session = crate::lite::test_transport::ScriptedSession::eof(Vec::new()).with_incoming_unis(vec![group]);
	let transport = crate::driver::Transport::new(session.clone());
	let subscriber = pipelining(transport.clone(), version);
	subscriber
		.subscribes
		.lock()
		.insert(0, TrackEntry::new(None, Default::default()));
	let mut accept = UniAccept::new(subscriber.clone(), Vec::new(), None);
	assert!(accept.poll(&kio::Waiter::noop()).is_pending());
	assert_eq!(subscriber.park_waits.load(atomic::Ordering::Relaxed), 1);

	// A status written once and finished: its publisher said so before the group's frame.
	let mut track = crate::track::Producer::new(
		Arc::new(crate::broadcast::Info::default()),
		"status",
		crate::track::Info::default(),
	);
	track.received();
	track.proven();
	track.finish_at(Position::group(1)).unwrap();
	let framing = lite::Framing::new(track.info(), version);
	subscriber.subscribes.lock().get_mut(&0).unwrap().accept(
		Accepted {
			recovery: None,
			producer: track.clone(),
			framing,
		},
		version,
		subscriber.runtime.now(),
	);
	assert_eq!(track.latest_key(), Some(0), "the accept opened the parked group");
	// The session settled the tail: SUBSCRIBE_END named group 0, whose header arrived.
	track.finish_shared().unwrap();

	// The last reader leaves before the stream takes its group.
	let serve = TrackServe {
		validity: Default::default(),
		route: None,
		source: None,
		subscriber: subscriber.clone(),
		path: Path::from_static("room/host"),
		identity: None,
		node: None,
		name: "status".to_string(),
		meta: false,
		share: None,
		told: None,
	};
	let mut sub = Sub::Active(SubStream {
		answers: Default::default(),
		order: crate::track::Order::Descending,
		stream: Stream::open(&transport, version).await.unwrap().into(),
		id: 0,
		max_delay: Some(Duration::ZERO),
		drop_budget: None,
		stale_cap: None,
		start: None,
		priority: 0,
		requested: None,
		requested_cap: None,
		reopened: false,
		live: lite::LiveRanges::new(version, &[lite::Range::OPEN]),
		demand: Some(Subscription::default()),
		fill_ids: Default::default(),
		probe_ids: Default::default(),
		fill_groups: Default::default(),
		tail: Default::default(),
		started: None,
		went_live: false,
		finishing: None,
		parked: false,
		starts: Default::default(),
		join_budgets: Default::default(),
		asked: Default::default(),
		withdrawn: Default::default(),
		doubts: Default::default(),
		declared: None,
		end: None,
		wanted: None,
		held: None,
		fed_dirty: true,
		unanswered: None,
		_working: crate::session::Work::default().start(),
	});
	serve
		.handle_subscription(&mut track, &mut sub, None, true)
		.await
		.unwrap();
	assert!(matches!(sub, Sub::None), "the subscription was cancelled");

	let mut reader = track.subscribe(Subscription::default());
	assert!(
		reader.poll_recv_group(&kio::Waiter::noop()).is_pending(),
		"the track ended without its only group"
	);
}

pub(super) fn open_group_bytes(key: u64, payload: u8) -> Vec<u8> {
	let version = Version::Lite07;
	let mut bytes = Vec::new();
	let mut w = crate::coding::Encoder::new(&mut bytes, version.into());
	lite::DataType::Group.encode(&mut w, version).unwrap();
	lite::Group {
		subscribe: 0,
		key,
		frame_start: 0,
	}
	.encode(&mut w, version)
	.unwrap();
	// A one-byte payload's length plus one: frame 0 carries no delta, sitting at the
	// group's key.
	w.varint(2).unwrap();
	w.u8(payload);
	bytes
}

/// A group stream that beats its subscription's TRACK_INFO waits after its header,
/// unread, and the accept opens the groups that waited in the order they arrived.
#[kio::test]
async fn a_group_that_beats_its_track_info_waits_for_it() {
	let version = Version::Lite07;
	let session = crate::lite::test_transport::ScriptedSession::eof(Vec::new())
		.with_incoming_unis(vec![open_group_bytes(3, 30), open_group_bytes(2, 20)]);
	let subscriber = pipelining(crate::driver::Transport::new(session.clone()), version);
	subscriber
		.subscribes
		.lock()
		.insert(0, TrackEntry::new(None, Default::default()));
	let mut accept = UniAccept::new(subscriber.clone(), Vec::new(), None);
	assert!(accept.poll(&kio::Waiter::noop()).is_pending());
	assert_eq!(subscriber.park_waits.load(atomic::Ordering::Relaxed), 2);
	assert!(session.log.stops().is_empty(), "a parked stream is kept");

	let track = crate::track::Producer::new(
		Arc::new(crate::broadcast::Info::default()),
		"video",
		crate::track::Info::default()
			.with_timescale(Timescale::MILLI)
			.with_max_age(None),
	);
	// Every group, oldest first, however late.
	let every = Subscription::default()
		.ordered(crate::track::Order::Ascending)
		.with_start(0)
		.with_max(Duration::from_secs(60));
	let mut consumer = track.consume().subscribe(every).await.unwrap();
	let framing = lite::Framing::new(track.info(), version);
	subscriber.subscribes.lock().get_mut(&0).unwrap().accept(
		Accepted {
			recovery: None,
			producer: track.clone(),
			framing,
		},
		version,
		subscriber.runtime.now(),
	);
	// Both opened at the accept, the first to arrive first.
	assert_eq!(track.latest_key(), Some(3));

	assert!(accept.poll(&kio::Waiter::noop()).is_pending());
	assert_eq!(subscriber.park_waits.load(atomic::Ordering::Relaxed), 0);
	let mut read = Vec::new();
	for _ in 0..2 {
		let mut group = consumer.recv_group().await.unwrap().unwrap();
		read.push((group.start, group.read_frame().await.unwrap().unwrap().payload[0]));
	}
	read.sort_unstable();
	assert_eq!(read, [(2, 20), (3, 30)]);
	assert!(
		subscriber.subscribes.lock().get(&0).unwrap().parked.is_none(),
		"released once every stream took its group"
	);
}

/// Group streams accepted together open their groups in the order they arrived, even
/// once earlier streams freed places in the accept's task set, so a reader following the
/// live edge gets none of them late.
#[kio::test]
async fn a_burst_of_group_streams_opens_its_groups_in_order() {
	let version = Version::Lite07;
	let group = |key: u64| {
		let mut bytes = Vec::new();
		let mut w = crate::coding::Encoder::new(&mut bytes, version.into());
		lite::DataType::Group.encode(&mut w, version).unwrap();
		lite::Group {
			subscribe: 0,
			key,
			frame_start: 0,
		}
		.encode(&mut w, version)
		.unwrap();
		// Frame 0 carries no delta, sitting at the group's key.
		w.varint(2).unwrap();
		w.u8(key as u8);
		bytes
	};
	// Streams ending before their type finish at once and free their places.
	let session = crate::lite::test_transport::ScriptedSession::eof(Vec::new()).with_incoming_unis(vec![Vec::new(); 3]);
	let subscriber = pipelining(crate::driver::Transport::new(session.clone()), version);
	let track = crate::track::Producer::new(
		Arc::new(crate::broadcast::Info::default()),
		"video",
		crate::track::Info::default()
			.with_timescale(Timescale::MILLI)
			.with_max_age(None),
	);
	let live = Subscription::default().with_max(Duration::from_secs(60));
	let mut consumer = track.consume().subscribe(live).await.unwrap();
	let mut entry = TrackEntry::new(None, Default::default());
	let framing = lite::Framing::new(track.info(), version);
	entry.accept(
		Accepted {
			recovery: None,
			producer: track.clone(),
			framing,
		},
		version,
		subscriber.runtime.now(),
	);
	subscriber.subscribes.lock().insert(0, entry);
	let mut accept = UniAccept::new(subscriber.clone(), Vec::new(), None);
	assert!(accept.poll(&kio::Waiter::noop()).is_pending());

	for key in 1..=3 {
		session.push_incoming_uni(group(key));
	}
	assert!(accept.poll(&kio::Waiter::noop()).is_pending());
	let mut read = Vec::new();
	for _ in 0..3 {
		read.push(consumer.recv_group().await.unwrap().unwrap().start);
	}
	assert_eq!(track.arrival_order(), [1, 2, 3], "opened in arrival order");
	// Read newest first, the default Group Order.
	assert_eq!(read, [3, 2, 1]);
}

/// A group stream that waits unread, on its TRACK_INFO, on the copy it duplicates, or on the
/// peer's SETUP, pauses: whatever it leaves in the window must give way to what it waits for.
/// Reading it again returns its credit.
#[kio::test]
async fn a_group_stream_waiting_unread_is_paused() {
	use crate::transport::poll::Session as _;

	let version = Version::Lite07;
	for step in ["Accept", "Hold", "Setup"] {
		let mut script = Vec::new();
		let mut w = crate::coding::Encoder::new(&mut script, version.into());
		lite::Group {
			subscribe: 0,
			key: 3,
			frame_start: 0,
		}
		.encode(&mut w, version)
		.unwrap();
		w.varint(2).unwrap();
		w.u8(7);
		let session = crate::lite::test_transport::ScriptedSession::per_stream(vec![script]);
		let mut subscriber = pipelining(crate::driver::Transport::new(session.clone()), version);
		subscriber.peer_setup =
			lite::PeerSetup::new(false, crate::transport::Address::Setup).offer_ietf(step == "Setup");

		let track = track::Producer::new(
			Arc::new(crate::broadcast::Info::default()),
			"video",
			crate::track::Info::timed(),
		);
		let first = (step == "Hold").then(|| match track.create_group_at(group::Info { start: 3 }, 0, 0..0) {
			Ok(track::Received::Group(first)) => first,
			_ => panic!("the first copy opens"),
		});
		let accepted = Accepted {
			recovery: None,
			producer: track.clone(),
			framing: lite::Framing::new(track.info(), version),
		};
		let mut accepted = Some(accepted);
		let mut entry = TrackEntry::new(None, Default::default());
		if step != "Accept" {
			entry.accept(accepted.take().unwrap(), version, subscriber.runtime.now());
		}
		subscriber.subscribes.lock().insert(0, entry);

		let (_, recv) = session.open_bi(Default::default()).await.unwrap();
		let (recv, windows) = crate::transport::boxed::test::shaped(recv);
		let mut group = GroupRecv::new(subscriber.clone(), Reader::new(recv, version));
		assert!(group.poll_serve(&kio::Waiter::noop()).is_pending());
		assert_eq!(group.state_name(), step);
		assert!(windows.paused(), "{step}");

		if let Some(accepted) = accepted {
			let mut subs = subscriber.subscribes.lock();
			let entry = subs.get_mut(&0).unwrap();
			entry.accept(accepted, version, subscriber.runtime.now());
		}
		if let Some(first) = first {
			first.handle().abort(Error::Stream(crate::StreamError::Cancel)).unwrap();
		}
		subscriber.peer_setup.set(lite::Setup::default()).unwrap();
		assert!(group.poll_serve(&kio::Waiter::noop()).is_pending());
		assert!(!windows.paused(), "{step}: read again");
	}
}

/// Lite-07: a group stream the transport evicts once its header is read, ready or parked on
/// the accept, discards the GROUP_END naming the starts in its span, and the publisher may never
/// name them again: the subscription's tail stops vouching for the first of them, so a reader
/// owed it gives the subscription up rather than waiting for good. Its group is evicted, not
/// failed, so a reader asks for it again.
#[kio::test]
async fn an_evicted_group_stream_gives_up_the_starts_its_span_named() {
	let version = Version::Lite07;
	let group = |key: u64| {
		let mut bytes = Vec::new();
		let mut w = crate::coding::Encoder::new(&mut bytes, version.into());
		lite::DataType::Group.encode(&mut w, version).unwrap();
		lite::Group {
			subscribe: 0,
			key,
			frame_start: 0,
		}
		.encode(&mut w, version)
		.unwrap();
		bytes
	};
	for parked in [true, false] {
		let session = crate::lite::test_transport::ScriptedSession::eof(Vec::new()).with_incoming_unis(vec![group(5)]);
		session.close(crate::lite::test_transport::Close::Evicted);
		let subscriber = pipelining(crate::driver::Transport::new(session.clone()), version);
		let track = crate::track::Producer::new(
			Arc::new(crate::broadcast::Info::default()),
			"video",
			crate::track::Info::default()
				.with_timescale(Timescale::MILLI)
				.with_max_age(None),
		);
		let tail = kio::Producer::new(Tail::proven());
		let mut entry = TrackEntry::new(None, tail.clone());
		let accepted = Accepted {
			recovery: None,
			producer: track.clone(),
			framing: lite::Framing::new(track.info(), version),
		};
		let mut accepted = Some(accepted);
		if !parked {
			entry.accept(accepted.take().unwrap(), version, subscriber.runtime.now());
		}
		subscriber.subscribes.lock().insert(0, entry);
		let mut accept = UniAccept::new(subscriber.clone(), Vec::new(), None);
		assert!(accept.poll(&kio::Waiter::noop()).is_pending());
		kio::clock::sleep(crate::tail::GRACE).await;

		let tail_read = tail.read();
		assert!(
			tail_read.covers(5..6),
			"parked={parked}: the header accounted for its key"
		);
		drop(tail_read);
		let tail_read = tail.read();
		assert!(
			tail_read.lost(std::slice::from_ref(&(6..7)), subscriber.runtime.now()),
			"parked={parked}: the span's next start lost its proof"
		);
		assert!(
			tail_read.lost(std::slice::from_ref(&(7..8)), subscriber.runtime.now()),
			"parked={parked}: the evicted span reaches the next accounted run"
		);
		drop(tail_read);
		if let Some(accepted) = accepted {
			let mut subs = subscriber.subscribes.lock();
			subs.get_mut(&0)
				.unwrap()
				.accept(accepted, version, subscriber.runtime.now());
		}
		assert!(
			track.consume().peek_group(5).is_none(),
			"parked={parked}: the evicted group holds nothing"
		);
	}
}

/// A parked stream that fails before taking its group ends it with the stream's error, whether
/// the accept opened the group before or after, and the rest still open.
#[kio::test]
async fn a_failed_parked_stream_withdraws_its_group() {
	let version = Version::Lite07;
	let header = |key| lite::Group {
		subscribe: 0,
		key,
		frame_start: 0,
	};
	let now = crate::clock::sim().now();
	let mut entry = TrackEntry::new(None, Default::default());
	let (_early_wait, early) = entry.park(&header(1), now);
	let (_late_wait, late) = entry.park(&header(2), now);
	let (_kept_wait, kept) = entry.park(&header(3), now);
	let failure = |err, evicted| Failure {
		err: Error::Stream(err),
		evicted,
	};
	entry.withdraw(early, failure(crate::StreamError::Internal, false));

	let track = crate::track::Producer::new(
		Arc::new(crate::broadcast::Info::default()),
		"video",
		crate::track::Info::default().with_timescale(Timescale::MILLI),
	);
	let every = Subscription::default()
		.ordered(crate::track::Order::Ascending)
		.with_start(0)
		.with_max(Duration::from_secs(60));
	let mut consumer = track.consume().subscribe(every).await.unwrap();
	let framing = lite::Framing::new(track.info(), version);
	entry.accept(
		Accepted {
			recovery: None,
			producer: track.clone(),
			framing,
		},
		version,
		crate::clock::sim().now(),
	);
	let mut opened: Vec<u64> = match entry.parked.as_ref().unwrap().write() {
		Ok(state) => state.opened.keys().copied().collect(),
		Err(_) => panic!("the entry holds the parked streams"),
	};
	opened.sort_unstable();
	assert_eq!(opened, [late, kept], "no stream is left to take the failed one's group");
	entry.withdraw(late, failure(crate::StreamError::Evicted, true));
	let opened = match entry.parked.as_ref().unwrap().write() {
		Ok(state) => state.opened.keys().copied().collect::<Vec<_>>(),
		Err(_) => panic!("the entry holds the parked streams"),
	};
	assert_eq!(opened, [kept], "the withdrawn group is gone");
	let Ok(Open::Group(opened)) = entry.unpark(kept) else {
		panic!("the kept group");
	};
	opened.group.finish().unwrap();
	let _track = track.finish().unwrap();
	// Only the kept group reaches the subscriber: the withdrawn one ended, so nothing
	// waits on it.
	let mut keys = Vec::new();
	while let Some(group) = consumer.recv_group().await.unwrap() {
		keys.push(group.start);
	}
	assert_eq!(keys, [3]);
	assert!(entry.parked.is_none(), "released once the last stream took its group");
	// The withdrawn parked header (key 1) was still accounted in the tail at park time.
	assert!(
		entry.tail.read().covers(1..2),
		"withdrawn parked stream kept its key accounted"
	);
}

/// A fill whose stream failed before TRACK_INFO is answered once the info lands, rather than
/// wait for a stream that is gone.
#[kio::test]
async fn a_fill_whose_parked_stream_failed_is_answered() {
	let hdr = |key| lite::Group {
		subscribe: 0,
		key,
		frame_start: 0,
	};
	let now = crate::clock::sim().now();
	for (evicted, resets) in [(false, 1), (true, 1), (false, MAX_FAILED_PARKED + 1)] {
		let (track, fetching, fill) = feed_fetch(5);
		let mut entry = TrackEntry::new(None, Default::default());
		for key in 5..5 + resets as u64 {
			let (_wait, ticket) = entry.park(&hdr(key), now);
			let err = Error::Stream(crate::StreamError::Internal);
			entry.withdraw(ticket, Failure { err, evicted });
		}
		assert!(entry.tail.read().is_reading(), "the fill waits for the info");

		let info = track.info().clone();
		let framing = lite::Framing::new(&info, Version::Lite07);
		entry.accept_fill(FillTarget {
			request: Some(fill.group(5)),
			info,
			framing,
			frame_end: None,
		});
		assert!(entry.parked.is_none() && !entry.fill_pending());
		assert!(!entry.tail.read().is_reading(), "nothing holds the end open");
		let read = async { fetching.await?.read_frame().await };
		let err = read.now_or_never().expect("answered").expect_err("the stream failed");
		// The fetch finds no copy left, except where the subscription failed as a whole.
		let flooded = resets > MAX_FAILED_PARKED;
		assert_eq!(
			matches!(err, Error::TooManyRequests),
			flooded,
			"evicted {evicted}, {resets} resets: {err}"
		);
	}
}

/// A reset returns the peer's stream credit, so streams reset before TRACK_INFO keep only so
/// many headers. Past that the subscription fails, rather than lose a group silently.
#[kio::test]
async fn parked_resets_past_the_bound_fail_the_subscription() {
	let version = Version::Lite07;
	let now = crate::clock::sim().now();
	for (resets, fails) in [
		(MAX_FAILED_PARKED, false),
		(MAX_FAILED_PARKED + 1, true),
		(MAX_FAILED_PARKED * 3, true),
	] {
		let mut entry = TrackEntry::new(None, Default::default());
		for key in 0..resets as u64 {
			let hdr = lite::Group {
				subscribe: 0,
				key,
				frame_start: 0,
			};
			let (_wait, ticket) = entry.park(&hdr, now);
			let failure = Failure {
				err: Error::Stream(crate::StreamError::Internal),
				evicted: false,
			};
			entry.withdraw(ticket, failure);
		}
		let held = match entry.parked.as_ref().unwrap().write() {
			Ok(state) => state.waiting.len(),
			Err(_) => panic!("the entry holds the parked streams"),
		};
		assert_eq!(held, MAX_FAILED_PARKED, "{resets} resets");

		let track = crate::track::Producer::new(
			Arc::new(crate::broadcast::Info::default()),
			"video",
			crate::track::Info::default().with_timescale(Timescale::MILLI),
		);
		let framing = lite::Framing::new(track.info(), version);
		entry.accept(
			Accepted {
				recovery: None,
				producer: track.clone(),
				framing,
			},
			version,
			now,
		);
		assert!(entry.parked.is_none(), "no parked stream is left");
		assert!(!entry.tail.read().is_reading(), "nothing holds the end open");
		match track.poll_aborted(&kio::Waiter::noop()) {
			Poll::Ready(err) => assert!(fails && matches!(err, Error::TooManyRequests), "{resets} resets: {err}"),
			Poll::Pending => assert!(!fails, "{resets} resets"),
		}
	}
}

/// The front reads whether a source is closing from its broadcast, and takes a failure from a
/// source still open as the track's verdict. So a run that fails its copy, or the query
/// still waiting on TRACK_INFO, with the session's end closes the source first: the front
/// then waits for the next route rather than end a track its relay still shows.
#[kio::test]
async fn a_track_failed_with_its_session_closes_its_source_first() {
	use crate::transport::poll::Session as _;
	// Lite04 serves at once; Lite05 waits on TRACK_INFO.
	for version in [Version::Lite04, Version::Lite05] {
		let (session, peer) = crate::transport::memory::pair(Default::default());
		let subscriber = pipelining(crate::driver::Transport::new(session.clone()), version);
		let source = crate::broadcast::Info::new().produce();
		let consumer = source.consume();
		let mut dynamic = source.requests();
		let mut waiting = consumer.track("video").unwrap().subscribe(None);
		assert!((&mut waiting).now_or_never().is_none(), "waiting on the publisher");
		let request = dynamic.requested_track().now_or_never().unwrap().expect("request");
		let mut run = TrackServeRun::new(
			TrackServe {
				validity: Default::default(),
				route: None,
				source: Some(source.clone()),
				subscriber,
				path: Path::from_static("room"),
				identity: None,
				node: None,
				name: "video".to_string(),
				meta: false,
				share: None,
				told: None,
			},
			request,
		);
		assert!(kio::Task::poll(&mut run, &kio::Waiter::noop()).is_pending());
		assert!(!consumer.is_closed(), "{version:?}: closed before the session ended");

		peer.close(crate::SessionError::Cancel.to_code(), "gone");
		for _ in 0..4 {
			let _ = kio::Task::poll(&mut run, &kio::Waiter::noop());
		}
		let ended = match (&mut waiting).now_or_never().expect("the track ended") {
			Ok(mut copy) => copy.recv_group().now_or_never().expect("the copy ended").err(),
			Err(err) => Some(err),
		};
		assert!(ended.is_some(), "{version:?}: the track ended cleanly");
		assert!(
			consumer.is_closed(),
			"{version:?}: failed the track before closing its source"
		);
	}
}

/// The session's end aborts every subscription still open, so it closes every source first,
/// for the same reason a run does.
#[kio::test]
async fn the_session_end_closes_its_sources_before_its_subscriptions() {
	let (session, _peer) = crate::transport::memory::pair(Default::default());
	let subscriber = pipelining(crate::driver::Transport::new(session), Version::Lite07);
	let source = crate::broadcast::Info::new().produce();
	let consumer = source.consume();
	let route = kio::Producer::new(());
	let _ = subscriber.sources.try_push(MintedSource {
		path: Path::from_static("room"),
		identity: None,
		node: None,
		handlers: crate::model::broadcast::SourceHandlers::new(source.requests()),
		source: crate::model::broadcast::SourceGuard::new(source, true),
		route: Some(route.consume()),
	});
	let mut driver = SubscriberDriver::new(
		subscriber,
		Vec::new(),
		None,
		false,
		Routes::Streams(route_stream::Publish::idle()),
	);
	let _ = driver.poll(&kio::Waiter::noop());
	assert_eq!(driver.sources.len(), 1, "the driver took the source");
	assert!(!consumer.is_closed());
	driver.abort(&Error::IdleTimeout);
	assert!(
		consumer.is_closed(),
		"aborted its subscriptions before closing its sources"
	);
	drop(route);
}

/// A group reader outlives the subscription that delivered it. Dropping the driver
/// must still end its copy, even though the subscription map no longer owns it.
#[kio::test]
async fn dropping_the_driver_ends_an_unsubscribed_copy() {
	for reason in [None, Some(crate::SessionError::Unauthorized)] {
		let waiter = kio::Waiter::noop();
		let session = crate::lite::test_transport::ScriptedSession::per_stream(vec![
			track_info_bytes(Version::Lite07),
			Vec::new(),
		]);
		let (source, consumer, _route) =
			listed_source(session.clone(), crate::auth::Link::new(false), Default::default());
		let subscriber = source.subscriber.clone();
		let mut driver = SubscriberDriver::new(
			subscriber.clone(),
			Vec::new(),
			None,
			false,
			Routes::Streams(route_stream::Publish::idle()),
		);
		driver.sources.push(source);
		let mut waiting = consumer
			.track("video")
			.unwrap()
			.subscribe(Subscription::default().with_ranges([track::Range::groups(0..)]));
		assert!((&mut waiting).now_or_never().is_none());
		assert!(driver.sources.poll(&waiter).is_pending());
		let mut subscription = waiting.now_or_never().expect("accepted").unwrap();
		assert_eq!(subscriber.subscribes.lock().len(), 1);
		session.push_incoming_uni(open_group_bytes(0, 7));
		assert!(driver.uni.poll(&waiter).is_pending());
		let mut reader = subscription.assert_group();
		assert_eq!(reader.read_frame().await.unwrap().unwrap().payload.as_ref(), &[7]);
		drop(subscription);
		assert!(driver.sources.poll(&waiter).is_pending());
		assert!(subscriber.subscribes.lock().is_empty());
		assert!(reader.poll_read_frame(&waiter).is_pending());
		if let Some(reason) = &reason {
			driver.abort(&Error::Session(reason.clone()));
		}
		drop(driver);
		let end = reader.poll_read_frame(&waiter);
		let expected = reason.unwrap_or(crate::SessionError::Cancel);
		assert!(
			matches!(&end, Poll::Ready(Err(Error::Session(err))) if *err == expected),
			"{end:?}"
		);
	}
}

/// A lite-07 source of `room` over `session`, a consumer to list it through, and the
/// route that keeps it served.
fn listed_source(
	session: impl crate::transport::poll::Boxable,
	auth: crate::auth::Link,
	validity: crate::model::broadcast::RequestValidity,
) -> (SourceServe, crate::broadcast::Consumer, kio::Producer<()>) {
	let subscriber = Subscriber::new(SubscriberConfig {
		link: None,
		runtime: crate::clock::sim(),
		session: crate::driver::Transport::new(session),
		origin: origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce(),
		recv_bandwidth: None,
		version: Version::Lite07,
		peer_setup: crate::lite::PeerSetup::new(false, crate::transport::Address::Setup),
		peer_node: crate::NodeId::TEST_PEER,
		cost: None,
		going_away: Default::default(),
		auth,
		announces: Default::default(),
		announce_bytes: Default::default(),
		tracks: Default::default(),
		viewers: Default::default(),
	});
	let broadcast = crate::broadcast::Info::new().produce().with_validity(validity);
	let consumer = broadcast.consume();
	let handlers = crate::model::broadcast::SourceHandlers::new(broadcast.requests());
	let route = kio::Producer::new(());
	let serve = SourceServe::new(
		subscriber,
		MintedSource {
			path: Path::from_static("room"),
			identity: None,
			node: None,
			source: crate::model::broadcast::SourceGuard::new(broadcast, true),
			handlers,
			route: Some(route.consume()),
		},
	);
	(serve, consumer, route)
}

/// A listing is a subscribe: it waits for a token that may cover the broadcast before
/// asking the peer, which would refuse it until then. Its readers sync only when the
/// peer does.
#[kio::test]
async fn a_listing_waits_for_its_token() {
	let auth = crate::auth::Link::new(true);
	let token = auth.present(bytes::Bytes::from_static(b"new"), false).unwrap();
	let open = kio::Producer::new(true);
	let session = SinkSession::gated_bi(open.consume());
	let (mut serve, consumer, _route) = listed_source(session.clone(), auth, Default::default());
	let mut tracks = consumer.tracks().unwrap();

	assert!(kio::Task::poll(&mut serve, &kio::Waiter::noop()).is_pending());
	assert_eq!(session.log.bi_opens(), 0, "asked the peer before the token settled");
	assert!(
		tracks.next().now_or_never().is_none(),
		"synced before the token settled"
	);

	drop(token);
	assert!(kio::Task::poll(&mut serve, &kio::Waiter::noop()).is_pending());
	assert_eq!(session.log.bi_opens(), 1);
	assert!(tracks.next().now_or_never().is_none(), "synced before the peer");
}

/// An identity retired while its listing waits for a token lists nothing: a TRACKS
/// request under another identity would list its replacement. The source ends with it.
#[kio::test]
async fn a_listing_of_a_retired_identity_never_reaches_the_wire() {
	let auth = crate::auth::Link::new(true);
	let token = auth.present(bytes::Bytes::from_static(b"new"), false).unwrap();
	let open = kio::Producer::new(true);
	let session = SinkSession::gated_bi(open.consume());
	let selected = kio::Producer::new(());
	let validity = crate::model::broadcast::RequestValidity::Route(selected.consume());
	let (mut serve, consumer, _route) = listed_source(session.clone(), auth, validity);
	let mut tracks = consumer.tracks().unwrap();

	assert!(kio::Task::poll(&mut serve, &kio::Waiter::noop()).is_pending());
	drop(selected);
	drop(token);
	assert!(kio::Task::poll(&mut serve, &kio::Waiter::noop()).is_ready());
	assert!(matches!(
		tracks.next().now_or_never(),
		Some(Err(Error::Stream(crate::StreamError::Unroutable)))
	));
	assert_eq!(session.log.bi_opens(), 0);
}

/// A listing on the wire but unanswered when another identity takes the path lists
/// nothing: the peer may list that identity.
#[kio::test]
async fn an_unanswered_listing_of_a_replaced_identity_is_refused() {
	let open = kio::Producer::new(true);
	let session = SinkSession::gated_bi(open.consume());
	let mut selection = crate::model::TestSelection::new();
	let (mut serve, consumer, _route) =
		listed_source(session.clone(), crate::auth::Link::new(false), selection.validity());
	let mut tracks = consumer.tracks().unwrap();

	assert!(kio::Task::poll(&mut serve, &kio::Waiter::noop()).is_pending());
	assert_eq!(session.log.bi_opens(), 1);
	assert!(tracks.next().now_or_never().is_none());

	selection.replace();
	let _ = kio::Task::poll(&mut serve, &kio::Waiter::noop());
	assert!(matches!(
		tracks.next().now_or_never(),
		Some(Err(Error::Stream(crate::StreamError::Unroutable)))
	));
	assert_eq!(session.log.resets(), vec![crate::StreamError::Unroutable.to_code()]);
}

/// A listing outside the session's scope is refused before it reaches the wire.
#[kio::test]
async fn a_listing_outside_the_scope_is_refused() {
	let auth = crate::auth::Link::new(false);
	auth.handle().authorize(&crate::auth::Grant::default());
	let open = kio::Producer::new(true);
	let session = SinkSession::gated_bi(open.consume());
	let (mut serve, consumer, _route) = listed_source(session.clone(), auth, Default::default());
	let mut tracks = consumer.tracks().unwrap();

	assert!(kio::Task::poll(&mut serve, &kio::Waiter::noop()).is_pending());
	assert!(matches!(
		tracks.next().now_or_never(),
		Some(Err(Error::Stream(crate::StreamError::Unauthorized)))
	));
	assert_eq!(session.log.bi_opens(), 0);
}

/// A narrower scope resets a live listing with UNAUTHORIZED rather than keep listing
/// what the session no longer allows, and leaves the session up.
#[kio::test]
async fn a_narrower_limit_resets_a_listing() {
	let auth = crate::auth::Link::new(false);
	let open = kio::Producer::new(true);
	let session = SinkSession::gated_bi(open.consume());
	let (mut serve, consumer, _route) = listed_source(session.clone(), auth.clone(), Default::default());
	let mut tracks = consumer.tracks().unwrap();

	assert!(kio::Task::poll(&mut serve, &kio::Waiter::noop()).is_pending());
	assert_eq!(session.log.bi_opens(), 1);
	assert!(tracks.next().now_or_never().is_none());

	auth.handle().authorize(&crate::auth::Grant::default());
	assert!(kio::Task::poll(&mut serve, &kio::Waiter::noop()).is_pending());
	assert!(matches!(
		tracks.next().now_or_never(),
		Some(Err(Error::Stream(crate::StreamError::Unauthorized)))
	));
	assert_eq!(session.log.resets(), vec![crate::StreamError::Unauthorized.to_code()]);
	assert!(session.log.closes().is_empty());
}

/// A track waiting on an unanswered token ends once nobody wants it, rather than
/// holding its task and track until a token that may never be answered.
#[kio::test]
async fn an_unused_track_stops_waiting_for_auth() {
	let auth = crate::auth::Link::new(true);
	let _token = auth.present(bytes::Bytes::from_static(b"new"), false).unwrap();
	let subscriber = Subscriber::new(SubscriberConfig {
		link: None,
		runtime: crate::clock::sim(),
		session: crate::driver::Transport::new(SinkSession::default()),
		origin: origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce(),
		recv_bandwidth: None,
		version: VERSION,
		peer_setup: crate::lite::PeerSetup::new(false, crate::transport::Address::Setup),
		peer_node: crate::NodeId::TEST_PEER,
		cost: None,
		going_away: Default::default(),
		auth,
		announces: Default::default(),
		announce_bytes: Default::default(),
		tracks: Default::default(),
		viewers: Default::default(),
	});

	let broadcast = crate::broadcast::Info::new().produce();
	let mut dynamic = broadcast.requests();
	let consumer = broadcast.consume();
	let mut waiting = Box::pin(consumer.track("video").unwrap().subscribe(None));
	assert!(futures_util::poll!(waiting.as_mut()).is_pending());
	let request = dynamic.requested_track().now_or_never().unwrap().expect("request");

	let mut run = TrackServeRun::new(
		TrackServe {
			validity: Default::default(),
			route: None,
			source: None,
			subscriber,
			path: Path::from_static("room"),
			identity: None,
			node: None,
			name: "video".to_string(),
			meta: false,
			share: None,
			told: None,
		},
		request,
	);
	let waiter = kio::Waiter::noop();
	assert!(
		kio::Task::poll(&mut run, &waiter).is_pending(),
		"waits on the token while the track is wanted"
	);

	drop(waiting);
	assert!(
		kio::Task::poll(&mut run, &waiter).is_ready(),
		"an unused track kept waiting on its token"
	);
}

/// `establish` puts exactly one SUBSCRIBE on the wire, and the id is registered
/// before any of it reaches the transport.
///
/// Both halves matter: a second stream re-requests the same id, which the peer is
/// free to serve twice, and a late insert loses the race with a publisher that
/// serves its first group the instant it reads the request (`recv_group` drops a
/// group whose id isn't in the map yet).
#[kio::test]
async fn establish_sends_one_registered_subscribe() {
	// Writes park until this opens, so the assertions below run at the exact moment
	// the request would hit the wire.
	let gate = kio::Producer::new(false);
	let session = SinkSession::gated_bi(gate.consume());

	let origin = origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
	let subscriber = Subscriber::new(SubscriberConfig {
		link: None,
		runtime: crate::clock::sim(),
		session: crate::driver::Transport::new(session.clone()),
		origin,
		recv_bandwidth: None,
		version: VERSION,
		peer_setup: crate::lite::PeerSetup::new(false, crate::transport::Address::Setup),
		peer_node: crate::NodeId::TEST_PEER,
		cost: None,
		going_away: Default::default(),
		auth: crate::auth::Link::new(false),
		announces: Default::default(),
		announce_bytes: Default::default(),
		tracks: Default::default(),
		viewers: Default::default(),
	});
	let subscribes = subscriber.subscribes.clone();
	let serve = TrackServe {
		validity: Default::default(),
		route: None,
		source: None,
		subscriber,
		path: Path::from_static("room/host"),
		identity: None,
		node: None,
		name: "catalog.json".to_string(),
		meta: false,
		share: None,
		told: None,
	};

	let broadcast = crate::broadcast::Info::new().produce();
	let mut producer = broadcast
		.create_track("catalog.json", crate::track::Info::timed())
		.unwrap();
	let mut sub = Sub::None;
	let mut establish =
		std::pin::pin!(serve.handle_subscription(&mut producer, &mut sub, Some(Subscription::default()), true));

	// Parked on the first write: the stream is open and nothing has been sent yet.
	assert!(futures_util::poll!(establish.as_mut()).is_pending());
	assert_eq!(session.log.bi_opens(), 1);
	assert!(subscribes.lock().contains_key(&0), "registered before the wire");

	{
		let Ok(mut open) = gate.write() else {
			panic!("gate closed")
		};
		*open = true;
	}

	establish.await.unwrap();

	// One request, on one stream, and nothing else behind it.
	assert_eq!(session.log.bi_opens(), 1);

	let writes = session.log.writes.lock().unwrap().clone();
	let mut wire = writes.as_slice();
	assert_eq!(
		crate::coding::decode_buf(&mut wire, VERSION, |r, v| lite::ControlType::decode(r, v)).unwrap(),
		lite::ControlType::Subscribe
	);
	let msg = crate::coding::decode_from(&mut wire, VERSION, lite::Subscribe::decode).unwrap();
	assert_eq!(msg.id, 0);
	assert_eq!(msg.track, "catalog.json");
	assert!(wire.is_empty(), "a second SUBSCRIBE trailed the first");
}

/// A narrower limit landing while SUBSCRIBE is still opening resets it with
/// UNAUTHORIZED, like a live one, and releases its id.
#[kio::test]
async fn a_narrower_limit_resets_a_subscribe_still_opening() {
	// Writes park, so the SUBSCRIBE is on an open stream but not yet flushed.
	let gate = kio::Producer::new(false);
	let session = SinkSession::gated_bi(gate.consume());
	let auth = crate::auth::Link::new(false);

	let origin = origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
	let subscriber = Subscriber::new(SubscriberConfig {
		link: None,
		runtime: crate::clock::sim(),
		session: crate::driver::Transport::new(session.clone()),
		origin,
		recv_bandwidth: None,
		version: VERSION,
		peer_setup: crate::lite::PeerSetup::new(false, crate::transport::Address::Setup),
		peer_node: crate::NodeId::TEST_PEER,
		cost: None,
		going_away: Default::default(),
		auth: auth.clone(),
		announces: Default::default(),
		announce_bytes: Default::default(),
		tracks: Default::default(),
		viewers: Default::default(),
	});
	let subscribes = subscriber.subscribes.clone();
	let serve = TrackServe {
		validity: Default::default(),
		route: None,
		source: None,
		subscriber,
		path: Path::from_static("room/host"),
		identity: None,
		node: None,
		name: "audio".to_string(),
		meta: false,
		share: None,
		told: None,
	};

	let broadcast = crate::broadcast::Info::new().produce();
	let request = broadcast.reserve_track("audio").unwrap();
	let mut serving = ServeLoop::new(&serve, request, Default::default());
	let _reader = serving.serving.subscribe(None);
	let wire = Wire {
		subscription: Subscription::default(),
		demand: Some(Subscription::default()),
		demand_ranges: vec![lite::Range::OPEN],
		probes: 0,
		ranges: vec![lite::Range::OPEN],
		max_age: None,
		reopened: false,
	};
	let establish = serve.prepare_establish(&mut serving.serving, wire, &Default::default());
	serving.mode = ServeMode::Establish(Box::new(establish));
	let gate_run = serve.gate();
	let mut running = TrackServeRun {
		serve,
		state: TrackRunState::Serve(serving),
		gate: gate_run,
		datagrams: None,
		finished: None,
	};

	assert!(kio::Task::poll(&mut running, &kio::Waiter::noop()).is_pending());
	assert_eq!(session.log.bi_opens(), 1, "the SUBSCRIBE stream is open");

	auth.handle().authorize(&crate::auth::Grant::default());
	assert!(kio::Task::poll(&mut running, &kio::Waiter::noop()).is_ready());

	let unauthorized = crate::StreamError::Unauthorized.to_code();
	assert_eq!(session.log.resets(), vec![unauthorized]);
	assert!(subscribes.lock().is_empty(), "the id outlived its subscription");
	drop(gate);
}

/// Losing demand releases setup even when credit, writes, or the answer never arrive.
#[kio::test]
async fn an_abandoned_setup_releases_its_track_and_registration() {
	for stage in ["credit", "write", "answer"] {
		let gate = kio::Producer::new(stage != "write");
		let opening = kio::Producer::new(true);
		let session = SinkSession::gated_bi(gate.consume()).with_open_bi_gate(opening.consume());

		let origin = origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
		let subscriber = Subscriber::new(SubscriberConfig {
			link: None,
			runtime: crate::clock::sim(),
			session: crate::driver::Transport::new(session.clone()),
			origin,
			recv_bandwidth: None,
			version: Version::Lite07,
			peer_setup: crate::lite::PeerSetup::new(false, crate::transport::Address::Setup),
			peer_node: crate::NodeId::TEST_PEER,
			cost: None,
			going_away: Default::default(),
			auth: crate::auth::Link::new(false),
			announces: Default::default(),
			announce_bytes: Default::default(),
			tracks: Default::default(),
			viewers: Default::default(),
		});
		let subscribes = subscriber.subscribes.clone();
		let serve = TrackServe {
			validity: Default::default(),
			route: None,
			source: None,
			subscriber,
			path: Path::from_static("room/host"),
			identity: None,
			node: None,
			name: "audio".to_string(),
			meta: false,
			share: None,
			told: None,
		};

		let broadcast = crate::broadcast::Info::new().produce();
		let request = broadcast.reserve_track("audio").unwrap();
		let mut serving = ServeLoop::new(&serve, request, Default::default());
		let reader = serving.serving.subscribe(None);
		let held = Stream::open(&serve.subscriber.session, Version::Lite07).await.unwrap();
		serving.held = Some(HeldTrack::new(held));
		if stage == "credit" {
			*opening.write().ok().expect("gate live") = false;
		}
		serving.linger.set(Some(serve.subscriber.runtime.now()));
		let pref = serving.serving.subscription();
		serving.begin(&serve, pref).unwrap();
		assert!(serving.linger.deadline().is_none(), "new demand ends the old linger");
		let gate_run = serve.gate();
		let mut running = TrackServeRun {
			serve,
			state: TrackRunState::Serve(serving),
			gate: gate_run,
			datagrams: None,
			finished: None,
		};

		assert!(kio::Task::poll(&mut running, &kio::Waiter::noop()).is_pending());
		assert_eq!(session.log.bi_opens(), if stage == "credit" { 1 } else { 2 });
		assert!(!subscribes.lock().is_empty());
		assert!(
			!session
				.log
				.trail()
				.iter()
				.any(|(_, sent)| matches!(sent, crate::lite::test_transport::Sent::Finish))
		);

		// A canceled fetch must retire even while establishment is blocked.
		let (_track, fetching, fill) = feed_fetch(50);
		let TrackRunState::Serve(serving) = &mut running.state else {
			unreachable!()
		};
		serving.fetches.push(FillServeRun::new(
			running.serve.clone(),
			fill,
			FetchInfo::Known(Default::default()),
		));
		drop(fetching);
		drop(reader);
		let _ = kio::Task::poll(&mut running, &kio::Waiter::noop());

		assert!(
			session
				.log
				.trail()
				.iter()
				.any(|(id, sent)| *id == 0 && matches!(sent, crate::lite::test_transport::Sent::Finish)),
			"TRACK hold released"
		);
		assert!(session.log.closes().is_empty(), "session stays live");
		assert!(subscribes.lock().is_empty(), "the id outlived its subscription");
		let TrackRunState::Serve(serving) = &running.state else {
			panic!("copy should linger")
		};
		assert!(matches!(serving.mode, ServeMode::Select));
		assert!(serving.linger.deadline().is_some());
		assert!(serving.fetches.is_empty());
		drop(gate);
	}
}

/// Equal demand returning between cancellation and Select must open a new setup.
#[kio::test]
async fn identical_demand_after_setup_cancellation_is_not_already_served() {
	let gate = kio::Producer::new(false);
	let opening = kio::Producer::new(true);
	let session = SinkSession::gated_bi(gate.consume()).with_open_bi_gate(opening.consume());

	let origin = origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
	let subscriber = Subscriber::new(SubscriberConfig {
		link: None,
		runtime: crate::clock::sim(),
		session: crate::driver::Transport::new(session.clone()),
		origin,
		recv_bandwidth: None,
		version: Version::Lite07,
		peer_setup: crate::lite::PeerSetup::new(false, crate::transport::Address::Setup),
		peer_node: crate::NodeId::TEST_PEER,
		cost: None,
		going_away: Default::default(),
		auth: crate::auth::Link::new(false),
		announces: Default::default(),
		announce_bytes: Default::default(),
		tracks: Default::default(),
		viewers: Default::default(),
	});
	let subscribes = subscriber.subscribes.clone();
	let serve = TrackServe {
		validity: Default::default(),
		route: None,
		source: None,
		subscriber,
		path: Path::from_static("room/host"),
		identity: None,
		node: None,
		name: "audio".to_string(),
		meta: false,
		share: None,
		told: None,
	};

	let broadcast = crate::broadcast::Info::new().produce();
	let request = broadcast.reserve_track("audio").unwrap();
	let mut serving = ServeLoop::new(&serve, request, Default::default());
	let held = Stream::open(&serve.subscriber.session, Version::Lite07).await.unwrap();
	serving.held = Some(HeldTrack::new(held));
	let wire = Wire {
		subscription: Subscription::default(),
		demand: Some(Subscription::default()),
		demand_ranges: vec![lite::Range::OPEN],
		probes: 0,
		ranges: vec![lite::Range::OPEN],
		max_age: None,
		reopened: false,
	};
	let reader = serving.serving.subscribe(None);
	serving.serving.seen_subscription(Some(Subscription::default()));
	let establish = serve.prepare_establish(&mut serving.serving, wire, &Default::default());
	serving.mode = ServeMode::Establish(Box::new(establish));

	drop(reader);
	serving.abandon_setup();
	let _returning = serving.serving.subscribe(None);
	assert!(matches!(
		serving.serving.poll_subscription_changed(&kio::Waiter::noop()),
		Poll::Ready(Ok(Some(_)))
	));
	let pref = serving.serving.subscription();
	serving.begin(&serve, pref).unwrap();
	assert!(matches!(serving.mode, ServeMode::Establish(_)));
	assert_eq!(subscribes.lock().len(), 1);
}

/// A requester owns setup through metadata acceptance until a reader attaches or
/// the requester disappears, including when no poll ever observed its demand.
#[kio::test]
async fn a_requester_owns_setup_until_attachment_or_cancellation() {
	for attach in [false, true] {
		let gate = kio::Producer::new(false);
		let opening = kio::Producer::new(true);
		let session = SinkSession::gated_bi(gate.consume()).with_open_bi_gate(opening.consume());

		let origin = origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
		let subscriber = Subscriber::new(SubscriberConfig {
			link: None,
			runtime: crate::clock::sim(),
			session: crate::driver::Transport::new(session.clone()),
			origin,
			recv_bandwidth: None,
			version: Version::Lite07,
			peer_setup: crate::lite::PeerSetup::new(false, crate::transport::Address::Setup),
			peer_node: crate::NodeId::TEST_PEER,
			cost: None,
			going_away: Default::default(),
			auth: crate::auth::Link::new(false),
			announces: Default::default(),
			announce_bytes: Default::default(),
			tracks: Default::default(),
			viewers: Default::default(),
		});
		let subscribes = subscriber.subscribes.clone();
		let serve = TrackServe {
			validity: Default::default(),
			route: None,
			source: None,
			subscriber,
			path: Path::from_static("room/host"),
			identity: None,
			node: None,
			name: "audio".to_string(),
			meta: false,
			share: None,
			told: None,
		};

		let broadcast = crate::broadcast::Info::new().produce();
		let request = broadcast.reserve_track("audio").unwrap();
		let requester = request.consume().info();
		let mut serving = ServeLoop::new(&serve, request, Default::default());
		assert!(requester.poll_ok(&kio::Waiter::noop()).is_ready());
		let held = Stream::open(&serve.subscriber.session, Version::Lite07).await.unwrap();
		serving.held = Some(HeldTrack::new(held));
		let wire = Wire {
			subscription: Subscription::default(),
			demand: Some(Subscription::default()),
			demand_ranges: vec![lite::Range::OPEN],
			probes: 0,
			ranges: vec![lite::Range::OPEN],
			max_age: None,
			reopened: false,
		};
		let establish = serve.prepare_establish(&mut serving.serving, wire, &Default::default());
		serving.mode = ServeMode::Establish(Box::new(establish));
		let gate_run = serve.gate();
		let mut running = TrackServeRun {
			serve,
			state: TrackRunState::Serve(serving),
			gate: gate_run,
			datagrams: None,
			finished: None,
		};

		// Cancellation can happen before the first serving poll after metadata acceptance.
		if !attach {
			drop(requester);
			let _ = kio::Task::poll(&mut running, &kio::Waiter::noop());
			assert!(subscribes.lock().is_empty(), "a vanished requester releases setup");
			assert!(
				session
					.log
					.trail()
					.iter()
					.any(|(id, sent)| *id == 0 && matches!(sent, crate::lite::test_transport::Sent::Finish)),
				"a vanished requester releases TRACK"
			);
			continue;
		}
		// The requester still owns setup while no group reader has attached.
		assert!(kio::Task::poll(&mut running, &kio::Waiter::noop()).is_pending());
		let TrackRunState::Serve(serving) = &mut running.state else {
			unreachable!()
		};
		assert!(matches!(serving.mode, ServeMode::Establish(_)));
		assert!(!subscribes.lock().is_empty(), "the fresh setup keeps its registration");
		assert!(
			!session
				.log
				.trail()
				.iter()
				.any(|(_, sent)| matches!(sent, crate::lite::test_transport::Sent::Finish)),
			"a fresh setup keeps its TRACK hold"
		);

		// A reader arriving keeps it, and its leaving is what releases the setup.
		let reader = serving.serving.subscribe(None);
		drop(requester);
		assert!(kio::Task::poll(&mut running, &kio::Waiter::noop()).is_pending());
		drop(reader);
		let _ = kio::Task::poll(&mut running, &kio::Waiter::noop());
		assert!(
			session
				.log
				.trail()
				.iter()
				.any(|(id, sent)| *id == 0 && matches!(sent, crate::lite::test_transport::Sent::Finish)),
			"TRACK hold released once demand left"
		);
		assert!(subscribes.lock().is_empty(), "the id outlived its subscription");
		drop(gate);
	}
}

/// Everything a `handle_subscription` test needs to stay alive for the call.
struct Harness {
	serve: TrackServe,
	session: SinkSession,
	producer: track::Producer,
	_broadcast: crate::broadcast::Producer,
	_gate: kio::Producer<bool>,
}

impl Harness {
	/// A `TrackServe` writing straight to a sink session at `version`.
	fn new(version: Version) -> Self {
		// Open the gate up front: these tests assert what reached the wire, not
		// what was true at the instant it would.
		let gate = kio::Producer::new(true);
		let session = SinkSession::gated_bi(gate.consume());
		let origin = origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
		let subscriber = Subscriber::new(SubscriberConfig {
			link: None,
			runtime: crate::clock::sim(),
			session: crate::driver::Transport::new(session.clone()),
			origin,
			recv_bandwidth: None,
			version,
			peer_setup: crate::lite::PeerSetup::new(false, crate::transport::Address::Setup),
			peer_node: crate::NodeId::TEST_PEER,
			cost: None,
			going_away: Default::default(),
			auth: crate::auth::Link::new(false),
			announces: Default::default(),
			announce_bytes: Default::default(),
			tracks: Default::default(),
			viewers: Default::default(),
		});
		let broadcast = crate::broadcast::Info::new().produce();
		let producer = broadcast
			.create_track("catalog.json", crate::track::Info::timed())
			.unwrap();

		Self {
			serve: TrackServe {
				validity: Default::default(),
				route: None,
				source: None,
				subscriber,
				path: Path::from_static("room/host"),
				identity: None,
				node: None,
				name: "catalog.json".to_string(),
				meta: false,
				share: None,
				told: None,
			},
			session,
			producer,
			_broadcast: broadcast,
			_gate: gate,
		}
	}

	/// Everything written to the session so far.
	fn wire(&self) -> Vec<u8> {
		self.session.log.writes.lock().unwrap().clone()
	}
}

#[kio::test]
async fn internal_cancel_without_a_recorded_session_end_is_cancel() {
	let h = Harness::new(VERSION);
	assert!(matches!(
		h.serve.subscriber.end_reason(),
		Error::Stream(crate::StreamError::Cancel)
	));
}

#[kio::test]
async fn internal_serve_preserves_an_abort_from_a_live_clone() {
	for dynamic_first in [true, false] {
		let h = Harness::new(VERSION);
		let request = h._broadcast.reserve_track("pending").unwrap();
		let mut serving = ServeLoop::new(&h.serve, request, Default::default());
		let other = h._broadcast.create_track("other", None).unwrap();
		if !dynamic_first {
			// Isolate the subscription-changed arm, which can observe a concurrent
			// abort after the dynamic-request poll returned Pending.
			serving.dynamic = other.requests();
		}
		serving.serving.clone().abort(Error::ProtocolViolation).unwrap();
		assert!(matches!(
			serving.poll(&h.serve, &kio::Waiter::noop()),
			Poll::Ready(ServeEnd::GiveBack(Error::ProtocolViolation))
		));
	}
}

/// A session that dies before a tail settles hands the track back with the session's error,
/// even one the publisher ended, and the abort `TrackServeRun` commits then ends readers
/// cleanly only if the declared end settled: SUBSCRIBE_END on lite-05+, the FIN before it.
#[kio::test]
async fn internal_session_end_aborts_an_unsettled_tail() {
	use crate::transport::poll::Session as _;
	// The publisher ended the track; whether its last group finished.
	for (version, ended) in [
		(Version::Lite04, None),
		(Version::Lite04, Some(false)),
		(Version::Lite04, Some(true)),
		(Version::Lite05, Some(false)),
		(Version::Lite05, Some(true)),
	] {
		let (session, peer) = crate::transport::memory::pair(Default::default());
		let subscriber = Subscriber::new(SubscriberConfig {
			link: None,
			runtime: crate::clock::sim(),
			session: crate::driver::Transport::new(session.clone()),
			origin: origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce(),
			recv_bandwidth: None,
			version,
			peer_setup: crate::lite::PeerSetup::new(false, crate::transport::Address::Setup),
			peer_node: crate::NodeId::TEST_PEER,
			cost: None,
			going_away: Default::default(),
			auth: crate::auth::Link::new(false),
			announces: Default::default(),
			announce_bytes: Default::default(),
			tracks: Default::default(),
			viewers: Default::default(),
		});
		let serve = TrackServe {
			validity: Default::default(),
			route: None,
			source: None,
			subscriber,
			path: Path::from_static("room"),
			identity: None,
			node: None,
			name: "video".into(),
			meta: false,
			share: None,
			told: None,
		};
		let broadcast = crate::broadcast::Info::new().produce();
		let mut serving = ServeLoop::new(&serve, broadcast.reserve_track("video").unwrap(), Default::default());
		let _reader = serving.serving.subscribe(None);
		assert!(serving.poll(&serve, &kio::Waiter::noop()).is_pending());
		// Held for the whole round: a dropped tail settles at once.
		let tail = kio::Producer::new(Tail::default());
		let mut group = Some(serving.serving.append_next().unwrap());
		if let Some(finished) = ended {
			if finished {
				group.take().unwrap().finish().unwrap();
			}
			if version.has_track_stream() {
				serving.serving.finish_at(Position::group(1)).unwrap();
			}
			// Nothing says which groups are owed, so only the grace settles it, which has not passed.
			serving.mode = ServeMode::Tail {
				settle: Settle::new(&serve.subscriber.runtime, tail.consume()),
				requested_end: None,
			};
			assert!(serving.poll(&serve, &kio::Waiter::noop()).is_pending());
		}
		peer.close(crate::SessionError::Unauthorized.to_code(), "revoked");
		let end = serving.poll(&serve, &kio::Waiter::noop());
		let Poll::Ready(ServeEnd::GiveBack(err @ Error::Session(crate::SessionError::Unauthorized))) = end else {
			panic!("{version:?} {ended:?}: the tail must hand the track back");
		};
		let track = serving.serving.clone();
		serving.serving.abort(err).unwrap();
		let outcome = track.poll_closed(&kio::Waiter::noop());
		match ended {
			Some(true) => assert!(matches!(outcome, Poll::Ready(Ok(()))), "{version:?}: {outcome:?}"),
			_ => assert!(
				matches!(
					outcome,
					Poll::Ready(Err(Error::Session(crate::SessionError::Unauthorized)))
				),
				"{version:?} {ended:?}: {outcome:?}"
			),
		}
		drop(group);
	}
}

/// A scoped DROP accounts for the live stream. The reader still gets the group on
/// its own subscription, whether it asks before or after the live feed's FIN.
#[kio::test]
async fn a_dropped_final_group_is_recovered_independently_of_the_finished_feed() {
	use crate::transport::poll::{SendStream as _, Session as _};

	let version = Version::Lite07;
	let waiter = kio::Waiter::noop();
	for early in [false, true] {
		let (session, mut peer) = crate::transport::memory::pair(Default::default());
		let serve = serve_over(session, version);
		let broadcast = crate::broadcast::Info::new().produce();
		let serving = ServeLoop::new(&serve, broadcast.reserve_track("video").unwrap(), track::Info::timed());
		let mut reader = serving
			.serving
			.subscribe(Subscription::default().with_ranges([track::Range::groups(0..)]));
		let mut uni = UniAccept::new(serve.subscriber.clone(), Vec::new(), None);
		let mut running = TrackServeRun {
			gate: serve.gate(),
			serve,
			state: TrackRunState::Serve(serving),
			datagrams: None,
			finished: None,
		};
		assert!(poll_run(&mut running, &waiter).is_pending());
		let mut feed = Stream::accept(&mut peer, version).await.unwrap();
		let ty: lite::ControlType = kio::wait(|waiter| feed.reader.poll_decode(waiter)).await.unwrap();
		assert!(matches!(ty, lite::ControlType::Subscribe));
		let Recv::Message(()) = kio::wait(|waiter| {
			feed.reader
				.poll_recv_with(waiter, |r| lite::Subscribe::decode(r, version).map(|_| ()))
		})
		.await
		else {
			panic!("missing feed request")
		};
		let start = |key| {
			lite::SubscribeResponse::Start(lite::SubscribeStart {
				id: 0,
				start: Some(key),
				largest: lite::Edge::Largest(lite::Largest {
					position: Position::group(1),
					ended: true,
				}),
			})
		};
		let drop = lite::SubscribeResponse::Drop(lite::SubscribeDrop { groups: 1..2 });
		let skip = lite::SubscribeResponse::Skip(lite::SubscribeSkip { groups: 0..1 });
		let end = lite::SubscribeResponse::End(lite::SubscribeEnd { group: 2 });
		feed.writer.buffer(&start(0)).unwrap();
		feed.writer.buffer(&end).unwrap();
		let now = kio::clock::now();

		// Leave one outstanding key in the original feed when the reader asks early.
		let mut recovery = if early {
			feed.writer.buffer(&drop).unwrap();
			assert!(matches!(feed.writer.poll_flush(&waiter), Poll::Ready(Ok(()))));
			assert!(poll_run(&mut running, &waiter).is_pending());
			assert!(reader.poll_recv_group(&waiter).is_pending());
			assert!(poll_run(&mut running, &waiter).is_pending());
			let Poll::Ready(Ok(recovery)) = Stream::poll_accept(&peer, version, &waiter) else {
				panic!("the reader opened a recovery before the original feed settled");
			};
			Some(recovery)
		} else {
			None
		};
		feed.writer.buffer(&skip).unwrap();
		if !early {
			feed.writer.buffer(&drop).unwrap();
		}
		assert!(matches!(feed.writer.poll_flush(&waiter), Poll::Ready(Ok(()))));
		assert!(poll_run(&mut running, &waiter).is_pending());
		let finished = loop {
			match feed.reader.poll_decode_maybe::<lite::SubscribeUpdate>(&waiter) {
				Poll::Ready(Ok(Some(_))) => (),
				other => break other,
			}
		};
		assert!(
			matches!(finished, Poll::Ready(Ok(None))),
			"the original subscription FINs without waiting for recovery: {finished:?}"
		);
		assert_eq!(kio::clock::now(), now, "no grace passed");
		let _closing = feed.writer.closing().unwrap();

		assert!(
			reader.poll_recv_group(&waiter).is_pending(),
			"the reader still wants group 1"
		);
		assert!(poll_run(&mut running, &waiter).is_pending());
		let mut recovery = recovery.take().unwrap_or_else(|| {
			let Poll::Ready(Ok(recovery)) = Stream::poll_accept(&peer, version, &waiter) else {
				panic!("the reader opened a recovery after the original feed settled");
			};
			recovery
		});
		let ty: lite::ControlType = kio::wait(|waiter| recovery.reader.poll_decode(waiter)).await.unwrap();
		assert!(matches!(ty, lite::ControlType::Subscribe));
		let Recv::Message(ask) = kio::wait(|waiter| {
			recovery.reader.poll_recv_with(waiter, |r| {
				lite::Subscribe::decode(r, version).map(lite::Subscribe::into_owned)
			})
		})
		.await
		else {
			panic!("missing recovery request")
		};
		assert_eq!(ask.ranges.len(), 1);
		assert_eq!(ask.ranges[0].start, Some(lite::Anchor::Absolute(Position::group(1))));
		assert_eq!(ask.ranges[0].end, Some(lite::Anchor::Absolute(Position::group(2))));
		recovery.writer.buffer(&start(1)).unwrap();
		assert!(matches!(recovery.writer.poll_flush(&waiter), Poll::Ready(Ok(()))));
		assert!(poll_run(&mut running, &waiter).is_pending());

		let mut bytes = Vec::new();
		let mut encoder = crate::coding::Encoder::new(&mut bytes, version.into());
		lite::DataType::Group.encode(&mut encoder, version).unwrap();
		lite::Group {
			subscribe: ask.id,
			key: 1,
			frame_start: 0,
		}
		.encode(&mut encoder, version)
		.unwrap();
		encoder.varint(2).unwrap();
		encoder.u8(b'x');
		encoder.varint(0).unwrap();
		encoder.varint(2).unwrap();
		let mut group = kio::wait(|waiter| peer.poll_open_uni(waiter, Default::default()))
			.await
			.unwrap();
		kio::wait(|waiter| group.poll_write(waiter, &bytes)).await.unwrap();
		group.finish().unwrap();
		let _ = uni.poll(&waiter);
		let mut group = reader.recv_group().now_or_never().unwrap().unwrap().unwrap();
		assert_eq!(group.start, 1);
		assert_eq!(
			group.read_frame().now_or_never().unwrap().unwrap().unwrap().payload,
			b"x"[..]
		);
		assert!(matches!(reader.poll_recv_group(&waiter), Poll::Ready(Ok(None))));
	}
}

/// A publisher that finishes the track stops reading its subscribe stream, so a
/// SUBSCRIBE_UPDATE written then fails. The track still ends with the publisher's
/// finish; a reset still hands it back with the reset's error.
#[kio::test]
async fn an_update_the_publisher_stopped_reading_defers_to_its_end() {
	use crate::transport::poll::{RecvStream as _, SendStream as _, Session as _};
	for reset in [false, true] {
		let version = Version::Lite06;
		let (session, peer) = crate::transport::memory::pair(Default::default());
		let subscriber = Subscriber::new(SubscriberConfig {
			link: None,
			runtime: crate::clock::sim(),
			session: crate::driver::Transport::new(session.clone()),
			origin: origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce(),
			recv_bandwidth: None,
			version,
			peer_setup: crate::lite::PeerSetup::new(false, crate::transport::Address::Setup),
			peer_node: crate::NodeId::TEST_PEER,
			cost: None,
			going_away: Default::default(),
			auth: crate::auth::Link::new(false),
			announces: Default::default(),
			announce_bytes: Default::default(),
			tracks: Default::default(),
			viewers: Default::default(),
		});
		let serve = TrackServe {
			validity: Default::default(),
			route: None,
			source: None,
			subscriber,
			path: Path::from_static("room"),
			identity: None,
			node: None,
			name: "video".into(),
			meta: false,
			share: None,
			told: None,
		};
		let broadcast = crate::broadcast::Info::new().produce();
		let mut serving = ServeLoop::new(&serve, broadcast.reserve_track("video").unwrap(), Default::default());
		let mut reader = serving.serving.subscribe(None);
		assert!(serving.poll(&serve, &kio::Waiter::noop()).is_pending());
		assert!(matches!(serving.sub, Sub::Active(_)), "the SUBSCRIBE is on the wire");

		// The publisher ends the subscription and stops reading the stream.
		let (mut send, mut recv) = kio::wait(|waiter| peer.poll_accept_bi(waiter)).await.unwrap();
		recv.stop(crate::StreamError::Cancel.to_code());
		if reset {
			send.reset(crate::StreamError::NotFound.to_code());
		} else {
			let mut end = Vec::new();
			lite::SubscribeResponse::End(lite::SubscribeEnd { group: 0 })
				.encode(&mut crate::coding::Encoder::new(&mut end, version.into()), version)
				.unwrap();
			kio::wait(|waiter| send.poll_write(waiter, &end)).await.unwrap();
			send.finish().unwrap();
		}

		// The update races it, and its write fails.
		reader.update(Subscription::default().prioritized(1)).unwrap();
		let gate = serve.gate();
		let mut running = TrackServeRun {
			serve,
			state: TrackRunState::Serve(serving),
			gate,
			datagrams: None,
			finished: None,
		};
		// A finished copy stays for its reader, serving fetches; a reset one is gone.
		let run = poll_run(&mut running, &kio::Waiter::noop());
		assert!(matches!(running.state, TrackRunState::Done));
		assert_eq!(run.is_ready(), reset);
		let end = reader.recv_group().now_or_never().expect("the track ended").map(|_| ());
		match reset {
			false => assert!(matches!(end, Ok(())), "{end:?}"),
			true => assert!(
				matches!(end, Err(Error::Stream(crate::StreamError::NotFound))),
				"{end:?}"
			),
		}
	}
}

/// A publisher FINing a subscription bounded below its track's end accounts for that range alone:
/// its reader ends, and a wider one on the same copy subscribes again, though nothing was served
/// and however long after. One FINing at the end of the range ended the whole track.
#[kio::test]
async fn a_finished_bounded_feed_ends_only_its_range() {
	for (version, end, late) in [Version::Lite05, Version::Lite06]
		.into_iter()
		.flat_map(|version| [(version, 8, false), (version, 8, true), (version, 2, false)])
	{
		let case = format!("{version:?} ending at {end}, late {late}");
		let responses = encode_responses(
			version,
			[lite::SubscribeResponse::End(lite::SubscribeEnd { group: end })],
		);
		let session = crate::lite::test_transport::ScriptedSession::per_stream_eof(vec![responses.clone(), responses]);
		let subscriber = pipelining(crate::driver::Transport::new(session.clone()), version);
		let serve = TrackServe {
			validity: Default::default(),
			route: None,
			source: None,
			subscriber,
			path: Path::from_static("room"),
			identity: None,
			node: None,
			name: "video".into(),
			meta: false,
			share: None,
			told: None,
		};
		let broadcast = crate::broadcast::Info::new().produce();
		let serving = ServeLoop::new(&serve, broadcast.reserve_track("video").unwrap(), Default::default());
		let copy = serving.serving.clone();
		let mut bounded = copy.subscribe(Subscription::default().with_range(0..2)).ordered();
		let gate = serve.gate();
		let mut running = TrackServeRun {
			serve,
			state: TrackRunState::Serve(serving),
			gate,
			datagrams: None,
			finished: None,
		};
		let mut read = async |reader: &mut track::Ordered| {
			let read = kio::wait(|waiter| {
				let _ = poll_run(&mut running, waiter);
				reader.poll_next_group(waiter)
			});
			let timeout = crate::tail::GRACE * 2;
			let group = kio::clock::timeout(timeout, read).await.expect("the read stalled");
			assert!(group.unwrap().is_none(), "nothing was served");
		};
		read(&mut bounded).await;
		assert_eq!(session.log.bi_opens(), 1, "{case}: a settled range is asked once");
		if late {
			kio::clock::sleep(crate::tail::GRACE * 2).await;
		}

		let mut wide = copy.subscribe(Subscription::default().with_range(0..)).ordered();
		read(&mut wide).await;
		let asked = session.log.bi_opens();
		assert_eq!(asked, if end == 2 { 1 } else { 2 }, "{case}");
		if asked == 2 {
			let (msg, _) = sent_subscribe(&sent(&session.log, 1), version);
			assert_eq!(msg.ranges[0].end, None, "{case}");
		}
		read(&mut bounded).await;
	}
}

/// An end declared after an update widened an empty bounded feed says nothing of the range first
/// asked: the feed is delivering the wider one, whose open groups it never sends again.
#[kio::test]
async fn an_end_after_a_widening_keeps_the_feed_live() {
	for version in [Version::Lite05, Version::Lite06] {
		let (serve, mut serving, _tail, _broadcast) = serving_at(version, Duration::from_millis(500)).await;
		let Sub::Active(active) = &mut serving.sub else {
			unreachable!("the helper opens a subscription");
		};
		let bounded = Subscription::default().with_range(1..3);
		active.live = lite::LiveRanges::new(version, &[lite::Range::span(Some(1), 0, Some(2), None)]);
		(active.start, active.requested, active.requested_cap) = (Some(1), Some(1), Some(3));
		active.demand = Some(bounded.clone());
		let _bounded = serving.serving.subscribe(bounded);
		let start = lite::SubscribeStart {
			id: 0,
			start: Some(3),
			largest: lite::Edge::Unknown,
		};
		serving
			.apply_response(&serve, lite::SubscribeResponse::Start(start))
			.unwrap();

		let _wide = serving.serving.subscribe(Subscription::default().with_range(1..));
		let wide = serving.serving.subscription();
		serving.begin(&serve, wide).unwrap();
		let mut group = serving.serving.create_empty(group::Info { start: 5 }).unwrap();
		group.write_frame(Frame::new(group.key_time(), &b"x"[..])).unwrap();
		assert!(serving.serving.consume().peek_group(5).is_some(), "{version}: widened");

		let end = lite::SubscribeResponse::End(lite::SubscribeEnd { group: 6 });
		serving.apply_response(&serve, end).unwrap();
		assert!(
			serving.serving.consume().peek_group(5).is_some(),
			"{version}: still arriving"
		);
	}
}

/// SKIP is a Group Stream's verdict on its own group. A publisher resetting the whole SUBSCRIBE
/// with it says nothing of the groups still arriving, which end as cut off rather than as never
/// produced: a relay would otherwise name each skipped downstream.
#[kio::test]
async fn a_subscribe_reset_with_skip_retracts_no_group() {
	use crate::transport::poll::{SendStream as _, Session as _};
	for version in [Version::Lite05, Version::Lite06, Version::Lite07] {
		let (session, peer) = crate::transport::memory::pair(Default::default());
		let subscriber = Subscriber::new(SubscriberConfig {
			link: None,
			runtime: crate::clock::sim(),
			session: crate::driver::Transport::new(session.clone()),
			origin: origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce(),
			recv_bandwidth: None,
			version,
			peer_setup: crate::lite::PeerSetup::new(false, crate::transport::Address::Setup),
			peer_node: crate::NodeId::TEST_PEER,
			cost: None,
			going_away: Default::default(),
			auth: crate::auth::Link::new(false),
			announces: Default::default(),
			announce_bytes: Default::default(),
			tracks: Default::default(),
			viewers: Default::default(),
		});
		let serve = TrackServe {
			validity: Default::default(),
			route: None,
			source: None,
			subscriber,
			path: Path::from_static("room"),
			identity: None,
			node: None,
			name: "video".into(),
			meta: false,
			share: None,
			told: None,
		};
		let broadcast = crate::broadcast::Info::new().produce();
		let mut serving = ServeLoop::new(
			&serve,
			broadcast.reserve_track("video").unwrap(),
			crate::track::Info::timed(),
		);
		let mut reader = serving.serving.subscribe(Some(Subscription::default().with_start(22)));
		let mut open = serving.serving.create_empty(group::Info { start: 22 }).unwrap();
		open.write_frame(Frame::new(open.key_time(), b"x".as_slice())).unwrap();
		assert!(serving.poll(&serve, &kio::Waiter::noop()).is_pending());
		let mut group = reader.recv_group().now_or_never().unwrap().unwrap().unwrap();
		assert!(group.read_frame().now_or_never().unwrap().unwrap().is_some());

		let (mut send, _recv) = kio::wait(|waiter| peer.poll_accept_bi(waiter)).await.unwrap();
		send.reset(crate::StreamError::Skip.to_code());
		let gate = serve.gate();
		let mut running = TrackServeRun {
			serve,
			state: TrackRunState::Serve(serving),
			gate,
			datagrams: None,
			finished: None,
		};
		assert!(poll_run(&mut running, &kio::Waiter::noop()).is_ready(), "{version:?}");
		let cut = group.read_frame().now_or_never().expect("the group ended");
		assert!(
			matches!(cut, Err(Error::Stream(crate::StreamError::Internal))),
			"{version:?}: {cut:?}"
		);
	}
}

/// A live read and a bounded one share the upstream SUBSCRIBE, so its reset ends both, each with the
/// publisher's own error: a copy given up as merely dropped would be asked of the same source again,
/// past a refusal, and never of a standby.
#[kio::test]
async fn a_subscribe_reset_ends_live_and_bounded_reads_with_its_error() {
	use crate::StreamError;
	use crate::track::{Range, Start};
	use crate::transport::poll::{SendStream as _, Session as _};
	for code in [
		StreamError::Unauthorized,
		StreamError::NotFound,
		StreamError::Unroutable,
		StreamError::MalformedTrack,
	] {
		let (session, peer) = crate::transport::memory::pair(Default::default());
		let serve = serve_over(session, Version::Lite07);
		let broadcast = crate::broadcast::Info::new().produce();
		let mut serving = ServeLoop::new(
			&serve,
			broadcast.reserve_track("video").unwrap(),
			crate::track::Info::timed(),
		);
		let live = Range::from(Start::LATEST);
		let bounded = Range::groups(0..1);
		let mut readers = [vec![live], vec![bounded], vec![live, bounded]].map(|ranges| {
			serving
				.serving
				.subscribe(Some(Subscription::default().with_ranges(ranges)))
		});
		assert!(serving.poll(&serve, &kio::Waiter::noop()).is_pending());
		let Sub::Active(active) = &serving.sub else {
			panic!("the SUBSCRIBE is on the wire");
		};
		let (open, capped): (Vec<_>, Vec<_>) = active.live.iter().partition(|(_, range)| range.end.is_none());
		assert!(!open.is_empty() && !capped.is_empty(), "one SUBSCRIBE carries both");

		let (mut send, _recv) = kio::wait(|waiter| peer.poll_accept_bi(waiter)).await.unwrap();
		send.reset(code.to_code());
		let gate = serve.gate();
		let mut running = TrackServeRun {
			serve,
			state: TrackRunState::Serve(serving),
			gate,
			datagrams: None,
			finished: None,
		};
		assert!(poll_run(&mut running, &kio::Waiter::noop()).is_ready(), "{code:?}");
		for reader in &mut readers {
			let end = reader.recv_group().now_or_never().expect("the track ended").map(|_| ());
			assert!(
				matches!(&end, Err(Error::Stream(got)) if *got == code),
				"{code:?}: {end:?}"
			);
		}
	}
}

/// Before lite-07 nothing answers a SUBSCRIBE_UPDATE, so a floor a reader lowers below
/// SUBSCRIBE_START as the publisher ends the track may never reach it: the publisher FINs
/// first and ignores the update. The copy then FINs its side at once, rather than after a
/// grace for groups nobody will send, which would hold the publisher's draining close.
#[kio::test]
async fn a_floor_lowered_as_the_publisher_ends_owes_nothing_below_start() {
	use crate::transport::poll::{RecvStream as _, SendStream as _, Session as _};
	for version in [Version::Lite05, Version::Lite06] {
		let (session, peer) = crate::transport::memory::pair(Default::default());
		let subscriber = Subscriber::new(SubscriberConfig {
			link: None,
			runtime: crate::clock::sim(),
			session: crate::driver::Transport::new(session.clone()),
			origin: origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce(),
			recv_bandwidth: None,
			version,
			peer_setup: crate::lite::PeerSetup::new(false, crate::transport::Address::Setup),
			peer_node: crate::NodeId::TEST_PEER,
			cost: None,
			going_away: Default::default(),
			auth: crate::auth::Link::new(false),
			announces: Default::default(),
			announce_bytes: Default::default(),
			tracks: Default::default(),
			viewers: Default::default(),
		});
		let serve = TrackServe {
			validity: Default::default(),
			route: None,
			source: None,
			subscriber,
			path: Path::from_static("room"),
			identity: None,
			node: None,
			name: "video".into(),
			meta: false,
			share: None,
			told: None,
		};
		let broadcast = crate::broadcast::Info::new().produce();
		let mut serving = ServeLoop::new(&serve, broadcast.reserve_track("video").unwrap(), Default::default());
		let _live = serving.serving.subscribe(None);
		assert!(serving.poll(&serve, &kio::Waiter::noop()).is_pending());

		let (mut send, mut recv) = kio::wait(|waiter| peer.poll_accept_bi(waiter)).await.unwrap();
		let respond = |msg: lite::SubscribeResponse| {
			let mut buf = Vec::new();
			msg.encode(&mut crate::coding::Encoder::new(&mut buf, version.into()), version)
				.unwrap();
			buf
		};
		let start = respond(lite::SubscribeResponse::Start(lite::SubscribeStart {
			id: 0,
			start: Some(2),
			largest: lite::Edge::Unknown,
		}));
		kio::wait(|waiter| send.poll_write(waiter, &start)).await.unwrap();
		assert!(serving.poll(&serve, &kio::Waiter::noop()).is_pending());

		// A reader asking from group 0 lowers the floor, which goes out as an update.
		let _history = serving.serving.subscribe(Some(Subscription::default().with_start(0)));
		assert!(serving.poll(&serve, &kio::Waiter::noop()).is_pending());

		// The publisher had already ended the track, so it never applies the update.
		let end = respond(lite::SubscribeResponse::End(lite::SubscribeEnd { group: 2 }));
		kio::wait(|waiter| send.poll_write(waiter, &end)).await.unwrap();
		send.finish().unwrap();
		let gate = serve.gate();
		let mut running = TrackServeRun {
			serve,
			state: TrackRunState::Serve(serving),
			gate,
			datagrams: None,
			finished: None,
		};
		let _ = poll_run(&mut running, &kio::Waiter::noop());

		// No time passed, so no grace did: the SUBSCRIBE and its update, then the FIN.
		let mut chunks = 0;
		loop {
			match recv.poll_read_chunk(&kio::Waiter::noop(), usize::MAX) {
				Poll::Ready(Ok(Some(_))) => chunks += 1,
				Poll::Ready(Ok(None)) => break,
				other => panic!("{version:?}: no FIN after {chunks} chunks: {other:?}"),
			}
		}
	}
}

/// A SUBSCRIBE_UPDATE the publisher has no credit for holds back only the next demand
/// change, which goes out once it is on the wire: the serve loop still reads responses, so a
/// publisher blocked writing them while it reads none of ours is no deadlock, and still
/// cancels once the last reader leaves.
#[kio::test]
async fn an_update_waiting_on_credit_still_reads_and_cancels() {
	use crate::transport::poll::{RecvStream as _, SendStream as _, Session as _};
	for version in [Version::Lite06, Version::Lite07] {
		// Draining: lite-07 fills still ask for a run whose stream arrives, which only a reader keeps.
		for (cancel, draining) in [(false, false), (true, false), (true, true)] {
			if draining && !version.has_ranges() {
				continue;
			}
			// One queued message per stream, so a peer that stops reading stalls the writer.
			let config = {
				let mut config = crate::transport::memory::Config::default();
				config.stream_buffer = 0;
				config
			};
			let (session, peer) = crate::transport::memory::pair(config);
			let subscriber = Subscriber::new(SubscriberConfig {
				link: None,
				runtime: crate::clock::sim(),
				session: crate::driver::Transport::new(session.clone()),
				origin: origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce(),
				recv_bandwidth: None,
				version,
				peer_setup: crate::lite::PeerSetup::new(false, crate::transport::Address::Setup),
				peer_node: crate::NodeId::TEST_PEER,
				cost: None,
				going_away: Default::default(),
				auth: crate::auth::Link::new(false),
				announces: Default::default(),
				announce_bytes: Default::default(),
				tracks: Default::default(),
				viewers: Default::default(),
			});
			let serve = TrackServe {
				validity: Default::default(),
				route: None,
				source: None,
				subscriber,
				path: Path::from_static("room"),
				identity: None,
				node: None,
				name: "video".into(),
				meta: false,
				share: None,
				told: None,
			};
			let waiter = kio::Waiter::noop();
			let broadcast = crate::broadcast::Info::new().produce();
			// Timed, for the group a draining run waits on.
			let info = track::Info::timed();
			let mut serving = ServeLoop::new(&serve, broadcast.reserve_track("video").unwrap(), info);
			let live = serving.serving.subscribe(None);
			assert!(serving.poll(&serve, &waiter).is_pending());
			let (mut send, mut recv) = kio::wait(|waiter| peer.poll_accept_bi(waiter)).await.unwrap();

			// The SUBSCRIBE fills the stream, so the update a lowered floor sends waits on credit,
			// and the change after it waits for that one.
			let history = serving.serving.subscribe(Some(Subscription::default().with_start(0)));
			assert!(serving.poll(&serve, &waiter).is_pending());
			let urgent = serving
				.serving
				.subscribe(Some(Subscription::default().with_start(0).prioritized(5)));
			#[derive(Default)]
			struct Wakes(std::sync::atomic::AtomicUsize);
			impl std::task::Wake for Wakes {
				fn wake(self: Arc<Self>) {
					self.0.fetch_add(1, atomic::Ordering::Relaxed);
				}
			}
			let wakes = Arc::new(Wakes::default());
			let counted = kio::Waiter::new(std::task::Waker::from(wakes.clone()));
			assert!(serving.poll(&serve, &counted).is_pending());
			assert!(serving.deferred, "{version:?}: the change waits on the update");
			// The change after the deferred one still wakes the loop, as a cancel must.
			let later = serving
				.serving
				.subscribe(Some(Subscription::default().with_start(0).prioritized(9)));
			assert!(
				wakes.0.load(atomic::Ordering::Relaxed) > 0,
				"{version:?}: a change after a deferred one wakes the loop"
			);
			drop(later);
			assert!(serving.poll(&serve, &waiter).is_pending());

			if cancel {
				let mut _arriving = None;
				if draining {
					let mut group = serving.serving.create_empty(group::Info { start: 0 }).unwrap();
					group
						.write_frame(Frame::new(group.key_time(), b"x".as_slice()))
						.unwrap();
					_arriving = Some(group);
					serving.range_fills.ask.groups.insert(0..1);
				}
				drop((live, history, urgent));
				assert!(serving.poll(&serve, &waiter).is_pending());
				assert!(
					matches!(serving.sub, Sub::None),
					"{version:?} draining {draining}: the subscription is cancelled with its update unsent"
				);
				assert!(
					!serving.deferred,
					"{version:?} draining {draining}: nothing is left to apply"
				);
				continue;
			}

			// Each change goes out once its turn comes: the SUBSCRIBE, then one update each.
			let mut chunks = 0;
			while let Poll::Ready(Ok(Some(_))) = recv.poll_read_chunk(&waiter, usize::MAX) {
				chunks += 1;
				assert!(serving.poll(&serve, &waiter).is_pending());
			}
			assert_eq!(chunks, 3, "{version:?}");

			// Stalled again: one update unread, the next waiting on it.
			drop(urgent);
			assert!(serving.poll(&serve, &waiter).is_pending());
			drop(history);
			assert!(serving.poll(&serve, &waiter).is_pending());

			// The publisher gives up the subscription without reading the update.
			send.reset(crate::StreamError::Cancel.to_code());
			let end = serving.poll(&serve, &waiter);
			assert!(
				matches!(end, Poll::Ready(ServeEnd::GiveBack(_))),
				"{version:?}: the reset is read behind the unsent update"
			);
			drop(live);
		}
	}
}

/// Malformed bytes on a Subscribe Stream close the session at once, on every version, even
/// with a group stream still being read: the close never waits on a drain that a reader
/// leaving meanwhile would cut short.
#[kio::test]
async fn a_malformed_subscribe_response_closes_the_session_at_once() {
	for version in [Version::Lite06, Version::Lite07] {
		malformed_subscribe_response_closes_at_once(version).await;
	}
}

async fn malformed_subscribe_response_closes_at_once(version: Version) {
	use crate::transport::poll::{SendStream as _, Session as _};
	let (session, peer) = crate::transport::memory::pair(Default::default());
	let subscriber = Subscriber::new(SubscriberConfig {
		link: None,
		runtime: crate::clock::sim(),
		session: crate::driver::Transport::new(session.clone()),
		origin: origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce(),
		recv_bandwidth: None,
		version,
		peer_setup: crate::lite::PeerSetup::new(false, crate::transport::Address::Setup),
		peer_node: crate::NodeId::TEST_PEER,
		cost: None,
		going_away: Default::default(),
		auth: crate::auth::Link::new(false),
		announces: Default::default(),
		announce_bytes: Default::default(),
		tracks: Default::default(),
		viewers: Default::default(),
	});
	let serve = TrackServe {
		validity: Default::default(),
		route: None,
		source: None,
		subscriber,
		path: Path::from_static("room"),
		identity: None,
		node: None,
		name: "video".into(),
		meta: false,
		share: None,
		told: None,
	};
	let broadcast = crate::broadcast::Info::new().produce();
	let mut serving = ServeLoop::new(&serve, broadcast.reserve_track("video").unwrap(), Default::default());
	let reader = serving.serving.subscribe(None);
	assert!(serving.poll(&serve, &kio::Waiter::noop()).is_pending());
	let Sub::Active(active) = &serving.sub else {
		panic!("the SUBSCRIBE is on the wire");
	};
	// A group stream the publisher has yet to finish keeps the tail busy.
	let _reading = Reading::open(&active.tail, Some(0), serve.subscriber.runtime.now());

	// The publisher answers with an unknown response type.
	let (mut send, _recv) = kio::wait(|waiter| peer.poll_accept_bi(waiter)).await.unwrap();
	kio::wait(|waiter| send.poll_write(waiter, &[0x3f, 0x00]))
		.await
		.unwrap();
	let _reader = reader;

	let gate = serve.gate();
	let mut running = TrackServeRun {
		serve,
		state: TrackRunState::Serve(serving),
		gate,
		datagrams: None,
		finished: None,
	};
	let _ = poll_run(&mut running, &kio::Waiter::noop());
	let closed = peer.poll_closed(&kio::Waiter::noop());
	let Poll::Ready(err) = closed else {
		panic!("{version:?}: the session is still open");
	};
	assert_eq!(
		crate::transport::Error::session_error(&err).map(|(code, _)| code),
		Some(crate::SessionError::ProtocolViolation.to_code()),
		"{version:?}"
	);
}

/// A PROBE stream the peer ends, by FIN or reset, leaves no estimate behind: the
/// session gives up probing, so a held consumer must not keep its last rate.
#[kio::test]
async fn an_ended_probe_clears_the_estimate() {
	use crate::transport::poll::{SendStream as _, Session as _};
	for reset in [false, true] {
		let version = Version::Lite04;
		let (session, peer) = crate::transport::memory::pair(Default::default());
		let producer = bandwidth::Producer::new();
		let mut estimate = producer.consume();
		let subscriber = Subscriber::new(SubscriberConfig {
			link: None,
			runtime: crate::clock::sim(),
			session: crate::driver::Transport::new(session.clone()),
			origin: origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce(),
			recv_bandwidth: Some(producer),
			version,
			peer_setup: crate::lite::PeerSetup::new(false, crate::transport::Address::Setup),
			peer_node: crate::NodeId::TEST_PEER,
			cost: None,
			going_away: Default::default(),
			auth: crate::auth::Link::new(false),
			announces: Default::default(),
			announce_bytes: Default::default(),
			tracks: Default::default(),
			viewers: Default::default(),
		});
		let mut probe = RecvBandwidth::new(subscriber);
		assert!(probe.poll(&kio::Waiter::noop()).is_pending());

		// The peer reports once.
		let (mut send, _recv) = kio::wait(|waiter| peer.poll_accept_bi(waiter)).await.unwrap();
		let mut report = Vec::new();
		lite::Probe {
			bitrate: Some(1_000_000),
			rtt: None,
		}
		.encode(&mut crate::coding::Encoder::new(&mut report, version.into()), version)
		.unwrap();
		kio::wait(|waiter| send.poll_write(waiter, &report)).await.unwrap();
		let rate = kio::wait(|waiter| {
			let _ = probe.poll(waiter);
			estimate.poll_changed(waiter)
		})
		.await
		.unwrap();
		assert_eq!(rate, Some(bandwidth::Rate::from_bps(1_000_000)));

		// Then ends the stream.
		if reset {
			send.reset(crate::StreamError::Cancel.to_code());
		} else {
			send.finish().unwrap();
		}
		kio::wait(|waiter| probe.poll(waiter)).await.unwrap();
		assert_eq!(estimate.peek(), None, "reset: {reset}");
	}
}

/// A peer that stops reading holds one PROBE target, and once it drains, only the
/// latest is sent: the targets set while the writer was stalled never pile up behind it.
#[kio::test]
async fn a_stalled_probe_writer_sends_only_the_latest_target() {
	use crate::transport::poll::{RecvStream as _, Session as _};
	let version = Version::Lite06;
	// One queued message per stream, so a peer that stops reading stalls the writer.
	let config = {
		let mut config = crate::transport::memory::Config::default();
		config.stream_buffer = 0;
		config
	};
	let (session, peer) = crate::transport::memory::pair(config);
	let producer = bandwidth::Producer::new();
	let _estimate = producer.consume();
	let peer_setup = lite::PeerSetup::new(false, crate::transport::Address::Setup);
	peer_setup
		.set(lite::Setup {
			probe: lite::ProbeLevel::Increase,
			..Default::default()
		})
		.unwrap();
	let subscriber = Subscriber::new(SubscriberConfig {
		link: None,
		runtime: crate::clock::sim(),
		session: crate::driver::Transport::new(session.clone()),
		origin: origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce(),
		recv_bandwidth: Some(producer),
		version,
		peer_setup,
		peer_node: crate::NodeId::TEST_PEER,
		cost: None,
		going_away: Default::default(),
		auth: crate::auth::Link::new(false),
		announces: Default::default(),
		announce_bytes: Default::default(),
		tracks: Default::default(),
		viewers: Default::default(),
	});
	let viewer = subscriber.viewers.watch(bandwidth::Rate::from_mbps(1)).unwrap();
	let mut probe = RecvBandwidth::new(subscriber);

	// The stream type fills the stream, so the first target waits in the writer.
	let (_send, mut recv) = kio::wait(|waiter| {
		let _ = probe.poll(waiter);
		peer.poll_accept_bi(waiter)
	})
	.await
	.unwrap();
	assert!(probe.poll(&kio::Waiter::noop()).is_pending());
	for mbps in 2..=4 {
		viewer.update(bandwidth::Rate::from_mbps(mbps)).unwrap();
		assert!(probe.poll(&kio::Waiter::noop()).is_pending());
	}

	let target = |mbps| lite::Probe {
		bitrate: Some(bandwidth::Rate::from_mbps(mbps).as_bps()),
		rtt: None,
	};
	let expected = [
		lite::ControlType::Probe.encode_bytes(version).unwrap(),
		target(1).encode_bytes(version).unwrap(),
		target(4).encode_bytes(version).unwrap(),
	];
	for expected in expected {
		let chunk = kio::wait(|waiter| {
			let _ = probe.poll(waiter);
			recv.poll_read_chunk(waiter, usize::MAX)
		})
		.await
		.unwrap()
		.expect("the stream stays open");
		assert_eq!(chunk, expected);
	}
	assert!(probe.poll(&kio::Waiter::noop()).is_pending());
	assert!(recv.poll_read_chunk(&kio::Waiter::noop(), usize::MAX).is_pending());
}

/// The model's groups map to wire ranges starting and ending at a group's first frame,
/// with empty ranges dropped. Off by one here would silently drop or duplicate a group
/// at every relay hop.
#[test]
fn wire_ranges_name_whole_groups() {
	let group = |group| Some(lite::Anchor::Absolute(Position::group(group)));
	let time = |t| Some(lite::Anchor::Time(t));
	let ranges = wire_ranges(&Subscription::default().with_range(5..6), true);
	assert_eq!(
		ranges,
		Some(vec![lite::Range {
			start: time(5),
			end: time(5),
			..lite::Range::OPEN
		}])
	);
	// Pre-lite-07 carries absolute group bounds.
	assert_eq!(
		wire_ranges(&Subscription::default().with_range(5..6), false),
		Some(vec![lite::Range {
			start: group(5),
			end: group(6),
			..lite::Range::OPEN
		}])
	);
	assert_eq!(wire_ranges(&Subscription::default().with_end(0), true), None);

	// A time anchor names a time on lite-07, and a group start on older wires.
	let timed = Subscription::default().with_ranges([track::Range {
		start: crate::track::Start::Time(5),
		end: Some(9),
		..Default::default()
	}]);
	assert_eq!(
		wire_ranges(&timed, true),
		Some(vec![lite::Range {
			start: time(5),
			end: time(9),
			..lite::Range::OPEN
		}])
	);
	assert_eq!(
		wire_ranges(&timed, false),
		Some(vec![lite::Range {
			start: group(5),
			end: group(10),
			..lite::Range::OPEN
		}])
	);
	// An end before its start asks for nothing.
	let empty = Subscription::default().with_ranges([track::Range {
		start: crate::track::Start::Time(5),
		end: Some(4),
		..Default::default()
	}]);
	assert_eq!(wire_ranges(&empty, true), None);

	// The oldest group goes out as no start, and a live join as itself.
	let all = Subscription::default().with_ranges([track::Range::ALL]);
	assert_eq!(wire_ranges(&all, true), Some(vec![lite::Range::OPEN]));
	assert_eq!(
		wire_ranges(&Subscription::default(), true),
		Some(vec![lite::Range {
			start: Some(lite::Anchor::live(Some(Duration::ZERO))),
			end: None,
			..lite::Range::OPEN
		}])
	);
}

/// A live join already placed goes out as `Joined`, from the frame a switch resumes at,
/// on lite-07, and as a start at its group on a wire without ranges, whose one max age
/// still takes its `max`.
#[test]
fn a_placed_join_goes_out_joined() {
	let max = Some(Duration::from_secs(2));
	let join = track::Range::from(crate::track::Start::live(max));
	let mut placed = Subscription {
		ranges: vec![join, join],
		placed: [(1, 5)].into(),
		..Default::default()
	};
	let joined = |frame| lite::Range {
		start: Some(lite::Anchor::Joined {
			at: Position { group: 5, frame },
			max,
		}),
		end: None,
		..lite::Range::OPEN
	};
	let live = lite::Range {
		start: Some(lite::Anchor::live(max)),
		end: None,
		..lite::Range::OPEN
	};
	assert_eq!(wire_ranges(&placed, true), Some(vec![live, joined(0)]));
	placed.resume = Some(Position::new(5, 2));
	assert_eq!(wire_ranges(&placed, true), Some(vec![live, joined(2)]));

	placed.ranges.remove(0);
	placed.placed = [(0, 5)].into();
	assert_eq!(placed.max_age(), max);
	let span = wire_span(placed);
	assert_eq!((span.start(), span.end()), (Some(5), None));
	assert_eq!(
		wire_ranges(&span, false),
		Some(vec![lite::Range {
			start: Some(lite::Anchor::Absolute(Position::new(5, 2))),
			end: None,
			..lite::Range::OPEN
		}])
	);
}

/// A wire without ranges has no Position end, so a switch's frame cap goes out as the whole
/// group, the update byte for byte the one an uncapped switch sends: lite-06 is the wire a
/// relay of the previous release speaks.
#[test]
fn lite06_caps_a_switch_by_whole_group() {
	use crate::coding::Encoder;
	use crate::lite::Message;
	let uncapped = Subscription::default().with_range(3..6);
	let mut capped = uncapped.clone();
	capped.cap = Some(Position::new(5, 2));
	let update = |subscription: &Subscription| {
		let ranges = wire_ranges(&wire_span(subscription.clone()), false).unwrap();
		let msg = lite::SubscribeUpdate {
			wanted_group: None,
			priority: 0,
			max_delay: None,
			ranges: lite::RangeEdit::Replace(ranges),
			order: track::Order::default(),
		};
		let mut buf = Vec::new();
		msg.encode_msg(&mut Encoder::new(&mut buf, Version::Lite06.into()), Version::Lite06)
			.unwrap();
		buf
	};
	assert_eq!(update(&capped), update(&uncapped));
}

/// A wire without ranges asks from group 0 when no single start covers both a range
/// with no start and one with a start.
#[test]
fn wire_span_covers_mixed_starts_from_group_zero() {
	let mixed = Subscription {
		ranges: vec![track::Range::ALL, track::Range::groups(5..6)],
		..Default::default()
	};
	let span = wire_span(mixed);
	assert_eq!((span.start(), span.end()), (Some(0), None));
	assert_eq!(wire_span(Subscription::default()).start(), None);
}

/// A subscription that asks for nothing opens nothing.
///
/// An end of group 0 is the empty range: nothing sorts below it. The wire cannot
/// say that, and the nearest thing it can say is "through group 0", which would
/// deliver the single group the caller excluded.
#[kio::test]
async fn an_empty_range_opens_no_subscription() {
	let mut h = Harness::new(Version::Lite06);
	let mut sub = Sub::None;

	let empty = Subscription::default().with_end(0);
	h.serve
		.handle_subscription(&mut h.producer, &mut sub, Some(empty), true)
		.await
		.unwrap();

	assert!(matches!(sub, Sub::None), "must not open a subscription");
	assert!(h.wire().is_empty(), "nothing reached the wire");
}

/// Demand collapsing to nothing cancels the upstream rather than sending a bound
/// that means the opposite.
#[kio::test]
async fn an_empty_range_cancels_a_live_subscription() {
	let mut h = Harness::new(Version::Lite06);
	let mut sub = Sub::None;

	h.serve
		.handle_subscription(&mut h.producer, &mut sub, Some(Subscription::default()), true)
		.await
		.unwrap();
	assert!(matches!(sub, Sub::Active(_)), "the first subscriber opens one");
	let established = h.wire().len();

	let empty = Subscription::default().with_end(0);
	h.serve
		.handle_subscription(&mut h.producer, &mut sub, Some(empty), true)
		.await
		.unwrap();

	assert!(matches!(sub, Sub::None), "the upstream must be canceled");
	assert_eq!(h.wire().len(), established, "no SUBSCRIBE_UPDATE claiming group 0");
}

/// Bounds that meet anywhere in the track are just as empty as ones that meet at the
/// first position.
///
/// The wire has no encoding for either: an exclusive end at a group head floors to
/// the group below it, so group 5 through group 5 would go out as `start_group = 5`,
/// `end_group = 4`, an inverted range the publisher happily parks on.
#[kio::test]
async fn a_nonzero_empty_range_opens_no_subscription() {
	let mut h = Harness::new(Version::Lite06);
	let mut sub = Sub::None;

	let empty = Subscription::default().with_start(5).with_end(5);
	h.serve
		.handle_subscription(&mut h.producer, &mut sub, Some(empty), true)
		.await
		.unwrap();

	assert!(matches!(sub, Sub::None), "must not open a subscription");
	assert!(h.wire().is_empty(), "nothing reached the wire");
}

/// Demand collapsing to an empty range mid-track cancels the upstream, the same way
/// it does at the first position.
#[kio::test]
async fn a_nonzero_empty_range_cancels_a_live_subscription() {
	let mut h = Harness::new(Version::Lite06);
	let mut sub = Sub::None;

	h.serve
		.handle_subscription(&mut h.producer, &mut sub, Some(Subscription::default()), true)
		.await
		.unwrap();
	assert!(matches!(sub, Sub::Active(_)), "the first subscriber opens one");
	let established = h.wire().len();

	let empty = Subscription::default().with_start(5).with_end(5);
	h.serve
		.handle_subscription(&mut h.producer, &mut sub, Some(empty), true)
		.await
		.unwrap();

	assert!(matches!(sub, Sub::None), "the upstream must be canceled");
	assert_eq!(h.wire().len(), established, "no SUBSCRIBE_UPDATE inverting the range");
}

/// Concurrent joins over the refresh ratio send one SUBSCRIBE_UPDATE upstream, a new
/// group past the largest sends the next, and every update restates the latest.
#[kio::test]
async fn refresh_joins_coalesce_upstream() {
	let h = Harness::new(Version::Lite07);
	let request = h._broadcast.reserve_track("refresh").unwrap();
	let mut serving = ServeLoop::new(
		&h.serve,
		request,
		track::Info::default().with_refresh(crate::track::Refresh::default().with_ratio(1)),
	);
	let track = h._broadcast.consume().track("refresh").unwrap();
	let _baseline = track.subscribe(None).await.unwrap();
	assert!(serving.poll(&h.serve, &kio::Waiter::noop()).is_pending());
	assert!(matches!(serving.sub, Sub::Active(_)), "the reader opens the upstream");
	let established = h.wire().len();

	let arrive = |serving: &ServeLoop, key| {
		let mut group = serving.serving.create_empty(group::Info { start: key }).unwrap();
		for frame in [&b"key"[..], b"abc", b"d"] {
			group
				.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), frame))
				.unwrap();
		}
		group.finish().unwrap();
	};
	let wanted = |h: &Harness| {
		let wire = h.wire();
		let mut wire = &wire[established..];
		let mut wanted = Vec::new();
		while !wire.is_empty() {
			let msg = crate::coding::decode_buf(&mut wire, Version::Lite07, |r, v| lite::SubscribeUpdate::decode(r, v))
				.unwrap();
			wanted.extend(msg.wanted_group);
		}
		wanted
	};

	// The publisher answers each live join still waiting at `group`, which a join's refresh
	// waits on before it goes out.
	let answer = |serving: &mut ServeLoop, group| {
		let Sub::Active(active) = &serving.sub else {
			unreachable!("the reader opens the upstream");
		};
		let waiting: Vec<u64> = (active.live.iter())
			.map(|(id, _)| id)
			.filter(|id| !active.starts.contains_key(id))
			.collect();
		for id in waiting {
			let position = track::Position { group, frame: 2 };
			let start = lite::SubscribeStart {
				id,
				start: Some(group),
				largest: lite::Edge::Largest(lite::Largest { position, ended: false }),
			};
			let moved = serving.record_start(&h.serve, &start).unwrap();
			serving.apply_starts(&h.serve, start.largest, moved).unwrap();
		}
		assert!(serving.poll(&h.serve, &kio::Waiter::noop()).is_pending());
	};

	// The deltas outweigh the first frame, so every join asks for group 1.
	arrive(&serving, 0);
	let mut joins = Vec::new();
	for _ in 0..8 {
		joins.push(track.subscribe(None).await.unwrap());
		assert!(serving.poll(&h.serve, &kio::Waiter::noop()).is_pending());
	}
	assert!(wanted(&h).is_empty(), "the joins wait on their answer");
	answer(&mut serving, 0);
	assert_eq!(wanted(&h), [1], "joins coalesce into one request");

	arrive(&serving, 1);
	joins.push(track.subscribe(None).await.unwrap());
	assert!(serving.poll(&h.serve, &kio::Waiter::noop()).is_pending());
	// The range the first joins were answered for places this one, so it waits on nothing.
	assert_eq!(wanted(&h), [1, 2], "the requested group re-arms the next request");

	// A parameter change restates the pending wanted group rather than clearing it.
	let _urgent = track.subscribe(Subscription::default().prioritized(9)).await.unwrap();
	assert!(serving.poll(&h.serve, &kio::Waiter::noop()).is_pending());
	assert_eq!(wanted(&h), [1, 2, 2], "every update restates the wanted group");
}

/// A refresh asked before the upstream edge is known stays unsent: no SUBSCRIBE_UPDATE can
/// carry it yet, so its caller is not told it went out.
#[kio::test]
async fn a_refresh_before_the_upstream_edge_stays_unsent() {
	let h = Harness::new(Version::Lite07);
	let request = h._broadcast.reserve_track("refresh").unwrap();
	let mut serving = ServeLoop::new(
		&h.serve,
		request,
		track::Info::default().with_refresh(crate::track::Refresh::default().with_interval(Duration::ZERO)),
	);
	let track = h._broadcast.consume().track("refresh").unwrap();
	let reader = track.subscribe(None).await.unwrap();
	assert!(serving.poll(&h.serve, &kio::Waiter::noop()).is_pending());
	assert!(matches!(serving.sub, Sub::Active(_)), "the reader opens the upstream");
	let established = h.wire().len();

	// A group lands before SUBSCRIBE_START, so a refresh is admitted with no largest known.
	serving.serving.set_idle();
	let mut group = serving.serving.create_empty(group::Info { start: 0 }).unwrap();
	group
		.write_frame(Frame::new(crate::Timestamp::unscaled(0), &b"key"[..]))
		.unwrap();
	group.finish().unwrap();
	let mut refreshing = reader.refresh();
	assert!(serving.poll(&h.serve, &kio::Waiter::noop()).is_pending());
	assert_eq!(
		h.wire().len(),
		established,
		"no SUBSCRIBE_UPDATE without a largest group"
	);
	assert!(
		refreshing.poll(&kio::Waiter::noop()).is_pending(),
		"the refresh resolves only once sent"
	);
}

/// One reader caps its old copy before the other. The still-live range covers it
/// until both have moved, so only the final cap should reach the wire.
#[kio::test]
async fn a_handover_sends_one_cap_even_when_readers_move_separately() {
	let mut h = Harness::new(Version::Lite07);
	let mut sub = Sub::None;
	let mut demand = Subscription::default().with_max(Duration::from_secs(2));
	h.serve
		.handle_subscription(&mut h.producer, &mut sub, Some(demand.clone()), true)
		.await
		.unwrap();
	let established = h.wire().len();
	let Sub::Active(active) = &mut sub else {
		panic!("missing subscription")
	};
	active.starts.insert(0, Some(5));
	let capped = demand.ranges[0].with_end(5);
	demand.ranges.push(capped);
	demand.placed.insert(1, 5);
	h.serve
		.handle_subscription(&mut h.producer, &mut sub, Some(demand), true)
		.await
		.unwrap();
	assert_eq!(h.wire().len(), established);

	let final_cap = Subscription {
		ranges: vec![capped],
		placed: [(0, 5)].into(),
		cap: Some(Position::new(5, 1)),
		..Default::default()
	};
	h.serve
		.handle_subscription(&mut h.producer, &mut sub, Some(final_cap.clone()), true)
		.await
		.unwrap();
	let bytes = h.wire();
	let mut wire = &bytes[established..];
	let update =
		crate::coding::decode_buf(&mut wire, Version::Lite07, |r, v| lite::SubscribeUpdate::decode(r, v)).unwrap();
	assert_eq!(
		update.ranges,
		lite::RangeEdit::Edit {
			remove: vec![0],
			add: wire_ranges(&final_cap, true).unwrap(),
			retune: vec![],
		}
	);
	assert!(wire.is_empty());
}

/// The copy records the narrowest live join's max age its SUBSCRIBE and each update asked,
/// before either reaches the wire, so a group its publisher resets as too old under any of
/// them stands only for a reader no wider (see `resume::Recover::outgrows_judging`).
#[kio::test]
async fn a_copy_records_the_narrowest_budget_its_upstream_may_judge_under() {
	let mut h = Harness::new(Version::Lite07);
	let mut sub = Sub::None;
	let live = |millis| Some(Subscription::default().with_max(Duration::from_millis(millis)));
	for (millis, judged) in [(500, 500), (100, 100), (2000, 100)] {
		h.serve
			.handle_subscription(&mut h.producer, &mut sub, live(millis), true)
			.await
			.unwrap();
		assert_eq!(
			h.producer.consume().judged_under(),
			Some(Duration::from_millis(judged)),
			"after asking {millis} ms"
		);
	}
}

/// A second announce for a live path is a protocol error whatever its hops say. It
/// must be caught before the reflection drops, because the caller has already bound
/// an announce id to it: dropping it silently leaves that id pointing at a path
/// owned by the earlier announce, and the `ANNOUNCE_END` that follows retires the
/// wrong route.
#[kio::test]
async fn a_double_announce_is_an_error_even_when_reflected() {
	let assigned = crate::Hop::new(777).unwrap();
	let origin = origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
	let mut subscriber = Subscriber::new(SubscriberConfig {
		link: None,
		runtime: crate::clock::sim(),
		session: crate::driver::Transport::new(SinkSession::new(Default::default())),
		origin,
		recv_bandwidth: None,
		version: VERSION,
		peer_setup: crate::lite::PeerSetup::new(false, crate::transport::Address::Setup),
		cost: None,
		peer_node: crate::NodeId::new(assigned.id()).unwrap(),
		going_away: Default::default(),
		auth: crate::auth::Link::new(false),
		announces: Default::default(),
		announce_bytes: Default::default(),
		tracks: Default::default(),
		viewers: Default::default(),
	});

	let path = Path::from_static("room/host");
	let mut announced = Announced::default();
	assert!(
		subscriber
			.start_announce(
				path.clone(),
				None,
				crate::Hops::new(),
				crate::origin::Cost::default(),
				0,
				Some(assigned),
				&mut announced,
			)
			.unwrap()
	);

	// The same path again, this time with a chain that names the sender.
	let mut reflected = crate::Hops::new();
	reflected.push(assigned).unwrap();
	assert!(
		matches!(
			subscriber.start_announce(
				path.clone(),
				None,
				reflected,
				crate::origin::Cost::default(),
				0,
				Some(assigned),
				&mut announced,
			),
			Err(Error::ProtocolViolation)
		),
		"the double announce must be reported, not silently dropped",
	);
}

/// Announce streams overlapping at a path share the identity minted for it, but a
/// replacement delivered on both, interleaved, is a new stream on each: holder counts
/// alone would hand it the old identity, splicing the two.
#[test]
fn an_interleaved_replacement_mints_a_fresh_identity() {
	let slots = crate::session::Slots::default();
	let minted = Minted::default();
	let mut first = Announced::new(slots.clone(), minted.clone());
	let mut second = Announced::new(slots, minted.clone());
	let path = Path::from_static("room/host");
	let identity = |announced: &Announced| announced.identity(&path).unwrap().0;

	first.reserve(path.clone(), None).unwrap();
	second.reserve(path.clone(), None).unwrap();
	let old = identity(&first);
	assert!(old.is_minted());
	assert_eq!(identity(&second), old, "one advertisement on two streams is one stream");

	// END1, START1, END2, START2.
	first.withdraw(&path);
	first.reserve(path.clone(), None).unwrap();
	let new = identity(&first);
	assert_ne!(new, old, "the replacement inherited the old identity");
	second.withdraw(&path);
	second.reserve(path.clone(), None).unwrap();
	assert_eq!(
		identity(&second),
		new,
		"both streams carry the replacement as one stream"
	);

	// A stream closing ends nothing: the other's advertisement keeps its identity.
	drop(first);
	let mut third = Announced::new(Default::default(), minted);
	third.reserve(path.clone(), None).unwrap();
	assert_eq!(identity(&third), new);
}

/// A serve pass polls only the routes whose request queue woke. The driver runs a
/// pass on every wake, which is once per group the session carries, so polling
/// every announced route there made each group cost the whole announce set.
#[kio::test]
async fn a_request_readies_only_its_route() {
	let origin = origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
	let mut subscriber = Subscriber::new(SubscriberConfig {
		link: None,
		runtime: crate::clock::sim(),
		session: crate::driver::Transport::new(SinkSession::new(Default::default())),
		origin: origin.clone(),
		recv_bandwidth: None,
		version: VERSION,
		peer_setup: crate::lite::PeerSetup::new(false, crate::transport::Address::Setup),
		cost: None,
		peer_node: crate::NodeId::new(777).unwrap(),
		going_away: Default::default(),
		auth: crate::auth::Link::new(false),
		announces: Default::default(),
		announce_bytes: Default::default(),
		tracks: Default::default(),
		viewers: Default::default(),
	});

	let mut announced = Announced::default();
	for i in 0..64 {
		assert!(
			subscriber
				.start_announce(
					Path::new(&format!("room/{i}")).unwrap(),
					None,
					crate::Hops::new(),
					crate::origin::Cost::default(),
					0,
					None,
					&mut announced,
				)
				.unwrap()
		);
	}

	// Attaching queues each route for its first pass, and that pass leaves none queued.
	assert_eq!(announced.ready.len(), 64);
	announced.poll_serve(&subscriber, &kio::Waiter::noop());
	assert!(announced.ready.is_empty());

	let consumer = origin.consume();
	let request = kio::clock::sim::spawn(async move { consumer.request("room/7", None).await });

	let ready = kio::wait(|waiter| announced.ready.poll_pop(waiter)).await.unwrap();
	assert_eq!(ready.as_str(), "room/7");
	assert!(announced.ready.is_empty(), "only the requested route is ready");

	// Hand it back, as its waker did, and serve it.
	announced.ready.try_push(ready).unwrap();
	announced.poll_serve(&subscriber, &kio::Waiter::noop());
	request.await.unwrap().expect("the requested route serves it");
}

/// A source minted under a claim goes once nothing holds it: the front that read it
/// ended, so the session keeps nothing for the path, and a later request asks the
/// route afresh. Withdrawing the claim still closes a source in use at once.
#[kio::test]
async fn an_unheld_source_is_retired() {
	let origin = origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
	let mut subscriber = Subscriber::new(SubscriberConfig {
		link: None,
		runtime: crate::clock::sim(),
		session: crate::driver::Transport::new(SinkSession::new(Default::default())),
		origin: origin.clone(),
		recv_bandwidth: None,
		version: VERSION,
		peer_setup: crate::lite::PeerSetup::new(false, crate::transport::Address::Setup),
		cost: None,
		peer_node: crate::NodeId::new(777).unwrap(),
		going_away: Default::default(),
		auth: crate::auth::Link::new(false),
		announces: Default::default(),
		announce_bytes: Default::default(),
		tracks: Default::default(),
		viewers: Default::default(),
	});
	let path = Path::from_static("pool");
	let mut announced = Announced::default();
	subscriber
		.start_announce(
			path.clone(),
			None,
			crate::Hops::new(),
			crate::origin::Cost::default(),
			0,
			None,
			&mut announced,
		)
		.unwrap();

	// Serve one request for `pool/p`, returning what the requester resolved and the
	// machine serving the source minted for it.
	async fn serve_one(
		origin: &origin::Producer,
		subscriber: &Subscriber,
		announced: &mut Announced,
	) -> (crate::broadcast::Consumer, SourceServe) {
		let consumer = origin.consume();
		let request = kio::clock::sim::spawn(async move { consumer.request("pool/p", None).await });
		let ready = kio::wait(|waiter| announced.ready.poll_pop(waiter)).await.unwrap();
		announced.ready.try_push(ready).unwrap();
		announced.poll_serve(subscriber, &kio::Waiter::noop());
		let minted = subscriber.sources.try_pop().unwrap().expect("a source was minted");
		let resolved = request.await.unwrap().expect("resolves");
		(resolved, SourceServe::new(subscriber.clone(), minted))
	}

	announced.poll_serve(&subscriber, &kio::Waiter::noop());
	let (resolved, mut serve) = serve_one(&origin, &subscriber, &mut announced).await;
	assert!(kio::Task::poll(&mut serve, &kio::Waiter::noop()).is_pending());

	// The requester leaves without reading: its front ends, and the source with it.
	drop(resolved);
	kio::clock::timeout(
		std::time::Duration::from_secs(1),
		kio::wait(|waiter| kio::Task::poll(&mut serve, waiter)),
	)
	.await
	.expect("the unheld source was retired");

	// Nothing cached it for the path: the route is asked again, and withdrawing the
	// claim closes the new source though its requester still holds it.
	let (_resolved, mut serve) = serve_one(&origin, &subscriber, &mut announced).await;
	assert!(kio::Task::poll(&mut serve, &kio::Waiter::noop()).is_pending());
	announced.withdraw(&path);
	assert!(kio::Task::poll(&mut serve, &kio::Waiter::noop()).is_ready());
}

/// A track read before the minted source's serve machine first runs queues for that
/// machine, rather than the front finding no handler and ending the track `NotFound`.
#[kio::test]
async fn a_track_read_before_its_source_is_served_queues() {
	let origin = origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
	let mut subscriber = Subscriber::new(SubscriberConfig {
		link: None,
		runtime: crate::clock::sim(),
		session: crate::driver::Transport::new(SinkSession::new(Default::default())),
		origin: origin.clone(),
		recv_bandwidth: None,
		version: VERSION,
		peer_setup: crate::lite::PeerSetup::new(false, crate::transport::Address::Setup),
		cost: None,
		peer_node: crate::NodeId::new(777).unwrap(),
		going_away: Default::default(),
		auth: crate::auth::Link::new(false),
		announces: Default::default(),
		announce_bytes: Default::default(),
		tracks: Default::default(),
		viewers: Default::default(),
	});
	let mut announced = Announced::default();
	subscriber
		.start_announce(
			Path::from_static("pool"),
			None,
			crate::Hops::new(),
			crate::origin::Cost::default(),
			0,
			None,
			&mut announced,
		)
		.unwrap();
	announced.poll_serve(&subscriber, &kio::Waiter::noop());

	let consumer = origin.consume();
	let request = kio::clock::sim::spawn(async move { consumer.request("pool/p", None).await });
	let ready = kio::wait(|waiter| announced.ready.poll_pop(waiter)).await.unwrap();
	announced.ready.try_push(ready).unwrap();
	announced.poll_serve(&subscriber, &kio::Waiter::noop());
	let resolved = request.await.unwrap().expect("resolves");

	// The front asks the source for the track while its serve machine is still queued.
	let track = resolved.track("video").unwrap();
	let _subscribing = track.subscribe(None);
	kio::clock::sleep(std::time::Duration::from_millis(1)).await;

	let minted = subscriber.sources.try_pop().unwrap().expect("a source was minted");
	let mut serve = SourceServe::new(subscriber.clone(), minted);
	match serve.dynamic.poll_requested_track(&kio::Waiter::noop()) {
		Poll::Ready(Ok(request)) => assert_eq!(request.name(), "video"),
		other => panic!("the track never queued for the source: {:?}", other.map(|r| r.err())),
	}
}

/// A datagram track read before the minted source's serve machine first runs queues for
/// that machine too, rather than finding no handler and failing `NotFound`.
#[kio::test]
async fn a_datagram_track_read_before_its_source_is_served_queues() {
	let origin = origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
	let mut subscriber = Subscriber::new(SubscriberConfig {
		link: None,
		runtime: crate::clock::sim(),
		session: crate::driver::Transport::new(SinkSession::new(Default::default())),
		origin: origin.clone(),
		recv_bandwidth: None,
		version: Version::Lite07,
		peer_setup: crate::lite::PeerSetup::new(false, crate::transport::Address::Setup),
		cost: None,
		peer_node: crate::NodeId::new(777).unwrap(),
		going_away: Default::default(),
		auth: crate::auth::Link::new(false),
		announces: Default::default(),
		announce_bytes: Default::default(),
		tracks: Default::default(),
		viewers: Default::default(),
	});
	let mut announced = Announced::default();
	subscriber
		.start_announce(
			Path::from_static("pool"),
			None,
			crate::Hops::new(),
			crate::origin::Cost::default(),
			0,
			None,
			&mut announced,
		)
		.unwrap();
	announced.poll_serve(&subscriber, &kio::Waiter::noop());

	let consumer = origin.consume();
	let request = kio::clock::sim::spawn(async move { consumer.request("pool/p", None).await });
	let ready = kio::wait(|waiter| announced.ready.poll_pop(waiter)).await.unwrap();
	announced.ready.try_push(ready).unwrap();
	announced.poll_serve(&subscriber, &kio::Waiter::noop());
	let resolved = request.await.unwrap().expect("resolves");

	// The reader asks the source for the datagram track while its serve machine is still queued.
	let _reading = resolved.datagrams("events").expect("queued for the source's handler");

	let minted = subscriber.sources.try_pop().unwrap().expect("a source was minted");
	let mut serve = SourceServe::new(subscriber.clone(), minted);
	match serve.datagram_requests.poll_requested(&kio::Waiter::noop()) {
		Poll::Ready(Ok(request)) => assert_eq!(request.name(), "events"),
		other => panic!(
			"the datagram track never queued for the source: {:?}",
			other.map(|r| r.err())
		),
	}
}

/// Every path out of `start_announce` that declines an announce records it first.
///
/// The decline paths are a list one edit can fall off the end of, and a miss is silent:
/// the path reads as free, a later announce takes it, and the declined one's
/// `ANNOUNCE_END` retires that route instead. This walks a reflection: the chain
/// already names this session.
#[kio::test]
async fn every_declined_announce_is_recorded() {
	let assigned = crate::Hop::new(777).unwrap();
	let origin = origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
	let mut subscriber = Subscriber::new(SubscriberConfig {
		link: None,
		runtime: crate::clock::sim(),
		session: crate::driver::Transport::new(SinkSession::new(Default::default())),
		origin,
		recv_bandwidth: None,
		version: Version::Lite03,
		peer_setup: crate::lite::PeerSetup::new(false, crate::transport::Address::Setup),
		cost: None,
		peer_node: crate::NodeId::new(assigned.id()).unwrap(),
		going_away: Default::default(),
		auth: crate::auth::Link::new(false),
		announces: Default::default(),
		announce_bytes: Default::default(),
		tracks: Default::default(),
		viewers: Default::default(),
	});

	let path = Path::from_static("room/host");
	let mut announced = Announced::default();

	// A chain that already names us is a reflection, declined but still recorded.
	let hops = crate::Hops::try_from(vec![crate::Hop::new(1).unwrap()]).unwrap();
	assert!(
		!subscriber
			.start_announce(
				path.clone(),
				None,
				hops,
				crate::origin::Cost::default(),
				0,
				None,
				&mut announced
			)
			.unwrap(),
		"a chain that already names this session must be declined",
	);

	// Declined, but still the peer's advertisement at that path.
	let mut fresh = crate::Hops::new();
	fresh.push(crate::Hop::new(7).unwrap()).unwrap();
	assert!(
		matches!(
			subscriber.start_announce(
				path.clone(),
				None,
				fresh,
				crate::origin::Cost::default(),
				0,
				None,
				&mut announced
			),
			Err(Error::ProtocolViolation)
		),
		"a declined announce still holds its path, so a second start for it is a violation",
	);
}

/// A dropped announce still holds its path until the peer retracts it.
#[kio::test]
async fn a_dropped_announce_still_holds_its_path() {
	let assigned = crate::Hop::new(777).unwrap();
	let origin = origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
	let consumer = origin.consume();
	let mut subscriber = Subscriber::new(SubscriberConfig {
		link: None,
		runtime: crate::clock::sim(),
		session: crate::driver::Transport::new(SinkSession::new(Default::default())),
		origin,
		recv_bandwidth: None,
		version: VERSION,
		peer_setup: crate::lite::PeerSetup::new(false, crate::transport::Address::Setup),
		cost: None,
		peer_node: crate::NodeId::new(assigned.id()).unwrap(),
		going_away: Default::default(),
		auth: crate::auth::Link::new(false),
		announces: Default::default(),
		announce_bytes: Default::default(),
		tracks: Default::default(),
		viewers: Default::default(),
	});

	let path = Path::from_static("room/host");
	let mut announced = Announced::default();
	let mut reflected = crate::Hops::new();
	reflected.push(assigned).unwrap();
	assert!(
		!subscriber
			.start_announce(
				path.clone(),
				None,
				reflected,
				crate::origin::Cost::default(),
				0,
				Some(assigned),
				&mut announced,
			)
			.unwrap(),
		"a chain naming its own sender must be dropped",
	);
	assert!(consumer.get_broadcast("room/host").is_none());

	let mut hops = crate::Hops::new();
	hops.push(crate::Hop::new(7).unwrap()).unwrap();
	let err = subscriber
		.start_announce(
			path.clone(),
			None,
			hops,
			crate::origin::Cost::default(),
			0,
			Some(assigned),
			&mut announced,
		)
		.expect_err("a second start for the peer-owned path must be rejected");
	assert!(matches!(err, Error::ProtocolViolation));
}

/// An announce whose chain already names the sender came back through the sender.
/// Appending it again would name one identity twice, which is tolerated in a lite
/// chain but is a PROTOCOL_VIOLATION for an IETF peer the route is later forwarded
/// to, so the route must never enter the model carrying it.
#[kio::test]
async fn an_announce_reflected_by_its_sender_is_dropped() {
	let assigned = crate::Hop::new(777).unwrap();

	let origin = origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
	let consumer = origin.consume();
	let mut subscriber = Subscriber::new(SubscriberConfig {
		link: None,
		runtime: crate::clock::sim(),
		session: crate::driver::Transport::new(SinkSession::new(Default::default())),
		origin,
		recv_bandwidth: None,
		version: VERSION,
		peer_setup: crate::lite::PeerSetup::new(false, crate::transport::Address::Setup),
		cost: None,
		peer_node: crate::NodeId::new(assigned.id()).unwrap(),
		going_away: Default::default(),
		auth: crate::auth::Link::new(false),
		announces: Default::default(),
		announce_bytes: Default::default(),
		tracks: Default::default(),
		viewers: Default::default(),
	});

	// The sender's identity is already in the chain: the route came back through it.
	let mut hops = crate::Hops::new();
	hops.push(assigned).unwrap();

	let mut announced = Announced::default();
	let accepted = subscriber
		.start_announce(
			Path::from_static("room/host"),
			None,
			hops,
			crate::origin::Cost::default(),
			0,
			Some(assigned),
			&mut announced,
		)
		.unwrap();
	assert!(!accepted, "a chain naming its own sender must not become a route");

	kio::clock::sleep(std::time::Duration::from_millis(1)).await;
	assert!(consumer.get_broadcast("room/host").is_none());
}

/// A peer that was advertised a local path and announces it back with this
/// origin's hop in the chain is a reflection, not a new path. The announce
/// is dropped, the local front keeps serving, and the peer's own
/// subscription (split-horizon excluded) still reads from it.
#[kio::test]
async fn a_reflected_announce_does_not_displace_the_local_front() {
	let relay = crate::Hop::new(1).unwrap();
	let origin = origin::Config::from(relay).produce();
	let assigned = crate::Hop::new(777).unwrap();

	let local = origin
		.route("room/host", crate::origin::RouteOptions::default())
		.unwrap();
	let track = local
		.broadcast()
		.create_track("video", crate::track::Info::timed())
		.unwrap();
	let mut group = track.append_next().unwrap();
	group
		.write_frame(Frame::new(group.key_time(), b"local".as_ref()))
		.unwrap();
	group.finish().unwrap();

	// The peer's own subscription, excluding the hop the server minted for
	// it, is served from the local front before anything is announced back.
	let peer = origin.consume().excluding(assigned);
	let resolved = peer.request("room/host", None).await.expect("resolves");
	let mut sub = resolved
		.track("video")
		.unwrap()
		.subscribe(None)
		.await
		.expect("subscribe");
	let mut group = sub.recv_group().await.expect("recv group").expect("track ended early");
	assert_eq!(
		&group.read_frame().await.expect("read frame").expect("frame").payload[..],
		b"local"
	);

	let mut subscriber = Subscriber::new(SubscriberConfig {
		link: None,
		runtime: crate::clock::sim(),
		session: crate::driver::Transport::new(SinkSession::new(Default::default())),
		origin: origin.clone(),
		recv_bandwidth: None,
		version: VERSION,
		peer_setup: crate::lite::PeerSetup::new(false, crate::transport::Address::Setup),
		cost: None,
		peer_node: crate::NodeId::new(assigned.id()).unwrap(),
		going_away: Default::default(),
		auth: crate::auth::Link::new(false),
		announces: Default::default(),
		announce_bytes: Default::default(),
		tracks: Default::default(),
		viewers: Default::default(),
	});

	// The path as advertised to the peer: our hop is already in the chain.
	let mut hops = crate::Hops::new();
	hops.push(relay).unwrap();
	let mut announced = Announced::default();
	let accepted = subscriber
		.start_announce(
			Path::from_static("room/host"),
			None,
			hops,
			crate::origin::Cost::default(),
			0,
			Some(assigned),
			&mut announced,
		)
		.unwrap();
	assert!(!accepted, "an announce that already names this origin must be dropped");

	// The local front is still the one at the path, and still serving: the
	// peer's next request joins it rather than minting another.
	let still = peer
		.request("room/host", None)
		.await
		.expect("the local front keeps serving");
	assert!(
		still.is_clone(&resolved),
		"the reflected announce must not replace the local front"
	);

	let mut group = track.append_next().unwrap();
	group
		.write_frame(Frame::new(group.key_time(), b"still".as_ref()))
		.unwrap();
	group.finish().unwrap();
	let mut group = sub.recv_group().await.expect("recv group").expect("track ended early");
	assert_eq!(
		&group.read_frame().await.expect("read frame").expect("frame").payload[..],
		b"still"
	);
}

/// A peer that declares no identity is marked anonymous (hop 0). The assigned
/// identity stays on `via` for split-horizon and is never written into the chain.
#[kio::test]
async fn assigned_peer_node_attributes_announces() {
	let session = SinkSession::new(Default::default());
	let assigned = crate::Hop::new(777).unwrap();

	let origin = origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
	let consumer = origin.consume();
	let mut subscriber = Subscriber::new(SubscriberConfig {
		link: None,
		runtime: crate::clock::sim(),
		session: crate::driver::Transport::new(session.clone()),
		origin,
		recv_bandwidth: None,
		version: VERSION,
		peer_setup: crate::lite::PeerSetup::new(false, crate::transport::Address::Setup),
		peer_node: crate::NodeId::new(assigned.id()).unwrap(),
		cost: None,
		going_away: Default::default(),
		auth: crate::auth::Link::new(false),
		announces: Default::default(),
		announce_bytes: Default::default(),
		tracks: Default::default(),
		viewers: Default::default(),
	});

	// An announce with an empty chain and no responder id: the versions that
	// carry no hop information on the wire.
	let mut announced = Announced::default();
	let accepted = subscriber
		.start_announce(
			Path::from_static("room/host"),
			None,
			crate::Hops::new(),
			crate::origin::Cost::UNKNOWN,
			0,
			None,
			&mut announced,
		)
		.unwrap();
	assert!(accepted);

	// The route is announced synchronously: hop 0 on the wire, assigned id local.
	let mut cursor = consumer.routes();
	let route = cursor.expect_next_active("room/host").await;
	let hops: Vec<_> = route.hops.iter().copied().collect();
	assert_eq!(hops, vec![crate::Hop::UNKNOWN]);
	assert!(route.is_anonymous());

	let mut hidden = consumer.excluding(assigned).routes();
	hidden.assert_next_wait();
}

/// Lite03 hop-count placeholders stay 0 and count as anonymous; they are not
/// rewritten with the assigned identity.
#[kio::test]
async fn lite03_placeholders_stay_anonymous() {
	let assigned = crate::Hop::new(777).unwrap();
	let origin = origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
	let consumer = origin.consume();
	let mut subscriber = Subscriber::new(SubscriberConfig {
		link: None,
		runtime: crate::clock::sim(),
		session: crate::driver::Transport::new(SinkSession::new(Default::default())),
		origin,
		recv_bandwidth: None,
		version: Version::Lite03,
		peer_setup: crate::lite::PeerSetup::new(false, crate::transport::Address::Setup),
		cost: None,
		peer_node: crate::NodeId::new(assigned.id()).unwrap(),
		going_away: Default::default(),
		auth: crate::auth::Link::new(false),
		announces: Default::default(),
		announce_bytes: Default::default(),
		tracks: Default::default(),
		viewers: Default::default(),
	});

	let hops = crate::Hops::try_from(vec![crate::Hop::UNKNOWN, crate::Hop::UNKNOWN]).unwrap();
	let mut announced = Announced::default();
	assert!(
		subscriber
			.start_announce(
				Path::from_static("room/host"),
				None,
				hops,
				crate::origin::Cost::UNKNOWN,
				0,
				None,
				&mut announced,
			)
			.unwrap()
	);

	let mut cursor = consumer.routes();
	let route = cursor.expect_next_active("room/host").await;
	let hops: Vec<_> = route.hops.iter().copied().collect();
	assert_eq!(hops, vec![crate::Hop::UNKNOWN, crate::Hop::UNKNOWN]);
	assert!(route.is_anonymous());
}

/// A publisher that names nobody keeps the anonymous mark, and nothing in front of it:
/// naming the stream is the route identity's job, so the relay never names the publisher. A
/// reprice on the same connection keeps it and updates in place.
#[kio::test]
async fn an_unnamed_publisher_stays_anonymous() {
	let (mut subscriber, consumer) = restart_subscriber(SinkSession::new(Default::default()), false);

	let mut announced = Announced::default();
	subscriber
		.start_announce(
			Path::from_static("room/host"),
			None,
			crate::Hops::new(),
			crate::origin::Cost::UNKNOWN,
			0,
			Some(crate::Hop::UNKNOWN),
			&mut announced,
		)
		.unwrap();

	let mut cursor = consumer.routes();
	kio::clock::sim::yield_now().await;
	let route = cursor.expect_next_active("room/host").await;
	let hops: Vec<_> = route.hops.iter().copied().collect();
	assert_eq!(hops, vec![crate::Hop::UNKNOWN]);

	// A reprice from the same unnamed publisher stays anonymous and in place.
	subscriber
		.update_announce(
			Path::from_static("room/host"),
			crate::Hops::new(),
			crate::origin::Cost::UNKNOWN,
			4,
			Some(crate::Hop::UNKNOWN),
			&mut announced,
		)
		.unwrap();
	kio::clock::sim::yield_now().await;
	let route = cursor.expect_next_active("room/host").await;
	let hops: Vec<_> = route.hops.iter().copied().collect();
	assert_eq!(hops, vec![crate::Hop::UNKNOWN]);
}

/// A subscriber on a fresh origin, which forwards what it learned when `proxy`.
pub(super) fn restart_subscriber(session: SinkSession, proxy: bool) -> (Subscriber, crate::origin::Consumer) {
	let mut config = origin::Config::new(std::num::NonZeroU64::new(1).unwrap());
	config.proxy = proxy;
	let origin = config.produce();
	let consumer = origin.consume();
	let subscriber = Subscriber::new(SubscriberConfig {
		link: None,
		runtime: crate::clock::sim(),
		session: crate::driver::Transport::new(session.clone()),
		origin,
		recv_bandwidth: None,
		version: VERSION,
		peer_setup: crate::lite::PeerSetup::new(false, crate::transport::Address::Setup),
		cost: None,
		peer_node: crate::NodeId::TEST_PEER,
		going_away: Default::default(),
		auth: crate::auth::Link::new(false),
		announces: Default::default(),
		announce_bytes: Default::default(),
		tracks: Default::default(),
		viewers: Default::default(),
	});
	(subscriber, consumer)
}

/// An announce stream that dies without an explicit `ended` retracts the route
/// as promptly as an explicit retraction: a route into a dead session must not
/// stay announced.
///
/// This falls out of `Announced` being a local whose announcements drop,
/// which is exactly what makes it worth pinning: a refactor that hoisted the map
/// to the session (outliving the stream) would leak the announcement instead.
#[kio::test]
async fn a_lost_announce_stream_retracts_the_route() {
	let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
	let consumer = origin.consume();
	let mut subscriber = Subscriber::new(SubscriberConfig {
		link: None,
		runtime: crate::clock::sim(),
		session: crate::driver::Transport::new(SinkSession::new(Default::default())),
		origin,
		recv_bandwidth: None,
		version: VERSION,
		peer_setup: crate::lite::PeerSetup::new(false, crate::transport::Address::Setup),
		cost: None,
		peer_node: crate::NodeId::TEST_PEER,
		going_away: Default::default(),
		auth: crate::auth::Link::new(false),
		announces: Default::default(),
		announce_bytes: Default::default(),
		tracks: Default::default(),
		viewers: Default::default(),
	});

	let path = Path::from_static("room/host");
	let hops = crate::Hops::try_from(vec![crate::Hop::new(7).unwrap()]).unwrap();
	let mut announced = Announced::default();
	subscriber
		.start_announce(
			path.clone(),
			None,
			hops,
			crate::origin::Cost::default(),
			1,
			None,
			&mut announced,
		)
		.unwrap();
	let mut cursor = consumer.routes();
	cursor.expect_next_active("room/host").await;

	// The stream ends without retracting anything: the map dies with it and the
	// route retracts.
	drop(announced);
	cursor.expect_next_offline("room/host").await;

	// An explicit retraction retracts it the same way.
	let hops = crate::Hops::try_from(vec![crate::Hop::new(7).unwrap()]).unwrap();
	let mut announced = Announced::default();
	subscriber
		.start_announce(
			path.clone(),
			None,
			hops,
			crate::origin::Cost::default(),
			1,
			None,
			&mut announced,
		)
		.unwrap();
	cursor.expect_next_active("room/host").await;
	assert!(announced.contains(&path.clone()), "the announce was not recorded");
	announced.withdraw(&path);
	cursor.expect_next_ended("room/host").await;
}

/// lite-07 defines every message its Announce Stream carries, so an unknown type closes
/// the session instead of being skipped as on lite-06.
#[kio::test]
async fn an_unknown_lite07_announce_type_closes_the_session() {
	const VERSION: Version = Version::Lite07;
	let mut script = announce_script(VERSION, &[&announce_ok(VERSION, 0), &announce_start(VERSION, "a")]);
	// An unknown type with an empty body, then a start that must never be read.
	script.extend([0x3f, 0x00]);
	script.extend(announce_script(VERSION, &[&announce_start(VERSION, "b")]));
	let session = crate::lite::test_transport::ScriptedSession::new(script);
	let log = session.log.clone();
	let (mut routes, _consumer) = root_prefix(VERSION, session);
	let result = routes.poll(&kio::Waiter::noop());
	assert!(
		matches!(result, Poll::Ready(Err(Error::ProtocolViolation))),
		"{result:?}"
	);
	assert_eq!(log.closes()[0].0, crate::SessionError::ProtocolViolation.to_code());
}

/// An unknown announce type between two starts is skipped without ending the
/// stream.
#[kio::test]
async fn an_unknown_announce_type_keeps_the_stream() {
	const VERSION: Version = Version::Lite06;
	let start = |suffix| lite::AnnounceBroadcast::Active {
		suffix: lite::PathRef::literal(Path::new(suffix).unwrap()),
		hops: crate::Hops::new(),
		cost: crate::origin::Cost::default(),
	};
	let mut script = Vec::new();
	lite::AnnounceOk {
		origin: crate::Hop::new(9).unwrap(),
		active: 2,
	}
	.encode(&mut crate::coding::Encoder::new(&mut script, VERSION.into()), VERSION)
	.unwrap();
	start("a")
		.encode(&mut crate::coding::Encoder::new(&mut script, VERSION.into()), VERSION)
		.unwrap();
	// An unknown announce type with an empty body, which decodes as `Skipped`.
	script.extend([0x3f, 0x00]);
	start("b")
		.encode(&mut crate::coding::Encoder::new(&mut script, VERSION.into()), VERSION)
		.unwrap();

	let origin = origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
	let consumer = origin.consume();
	let subscriber = Subscriber::new(SubscriberConfig {
		link: None,
		runtime: crate::clock::sim(),
		session: crate::driver::Transport::new(crate::lite::test_transport::ScriptedSession::new(script)),
		origin,
		recv_bandwidth: None,
		version: VERSION,
		peer_setup: crate::lite::PeerSetup::new(false, crate::transport::Address::Setup),
		cost: Some(1),
		peer_node: crate::NodeId::TEST_PEER,
		going_away: Default::default(),
		auth: crate::auth::Link::new(false),
		announces: Default::default(),
		announce_bytes: Default::default(),
		tracks: Default::default(),
		viewers: Default::default(),
	});
	let mut prefix = AnnouncePrefix::new(
		subscriber.clone(),
		Path::from_static(""),
		subscriber.origin.snapshot(""),
	);
	let mut cursor = consumer.routes();

	let mut run = std::pin::pin!(kio::wait(|waiter| prefix.poll(waiter)));
	assert!(futures_util::poll!(run.as_mut()).is_pending());

	cursor.expect_next_active("a").await;
	cursor.expect_next_active("b").await;
}

/// A peer's announce stream for the root, encoded for `version`.
fn announce_script(version: Version, messages: &[&dyn Fn(&mut crate::coding::Encoder<'_>)]) -> Vec<u8> {
	let mut script = Vec::new();
	for message in messages {
		message(&mut crate::coding::Encoder::new(&mut script, version.into()));
	}
	script
}

/// An ANNOUNCE_OK counting `active` starts into the initial set, or a lite-07 one
/// answering the root's request.
fn announce_ok(version: Version, active: u64) -> impl Fn(&mut crate::coding::Encoder<'_>) {
	move |w| {
		if version.has_routes() {
			return lite::AnnounceBroadcast::Ok.encode(w, version).unwrap();
		}
		lite::AnnounceOk {
			origin: crate::Hop::new(9).unwrap(),
			active,
		}
		.encode(w, version)
		.unwrap()
	}
}

/// A lite-07 claim `above` segments broader than the path it is shown at.
fn claim(above: u64) -> crate::route::node::Claim {
	crate::route::relay::Claim {
		item: crate::route::node::Attr { epoch: 0, above },
		cost: 0,
		priority: i8::MAX,
		draining: false,
		unavailable: false,
		chain: Vec::new(),
		marked: false,
	}
}

/// An ANNOUNCE_START for `suffix`.
fn announce_start(version: Version, suffix: &'static str) -> impl Fn(&mut crate::coding::Encoder<'_>) {
	move |w| {
		let suffix = lite::PathRef::literal(Path::new(suffix).unwrap());
		let start = match version.has_routes() {
			true => lite::AnnounceBroadcast::Start {
				suffix,
				identity: crate::Identity::random(),
				claim: claim(0),
			},
			false => lite::AnnounceBroadcast::Active {
				suffix,
				hops: crate::Hops::new(),
				cost: crate::origin::Cost::default(),
			},
		};
		start.encode(w, version).unwrap()
	}
}

/// The lite-07 message `message`.
fn wire(message: lite::AnnounceBroadcast) -> impl Fn(&mut crate::coding::Encoder<'_>) {
	move |w| message.encode(w, Version::Lite07).unwrap()
}

/// What reads a peer's announces of the root: its stream, or from lite-07 the
/// session's route layer.
enum Announcing {
	Prefix(Box<AnnouncePrefix>),
	Routes(Box<(route_stream::RouteStream, Subscriber)>),
}

impl Announcing {
	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		match self {
			Self::Prefix(prefix) => prefix.poll(waiter),
			Self::Routes(routes) => routes.0.poll(waiter).map(Err),
		}
	}

	fn poll_run(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		match self {
			Self::Prefix(prefix) => prefix.poll(waiter),
			Self::Routes(routes) => routes.0.poll_run(waiter),
		}
	}
}

/// The announce stream for the root of a fresh origin, its peer replaying `session`.
fn root_prefix(
	version: Version,
	session: crate::lite::test_transport::ScriptedSession,
) -> (Announcing, origin::Consumer) {
	root_prefix_counted(version, session, Default::default())
}

/// [`root_prefix`], counting the session's stats into `stats`.
fn root_prefix_counted(
	version: Version,
	session: crate::lite::test_transport::ScriptedSession,
	stats: crate::stats::Session,
) -> (Announcing, origin::Consumer) {
	let origin = origin::Config::new(std::num::NonZeroU64::new(1).unwrap())
		.produce()
		.with_stats(stats);
	prefix_on(version, session, origin)
}

/// [`root_prefix`] into `origin`.
fn prefix_on(
	version: Version,
	session: crate::lite::test_transport::ScriptedSession,
	origin: origin::Producer,
) -> (Announcing, origin::Consumer) {
	let consumer = origin.consume();
	let subscriber = Subscriber::new(SubscriberConfig {
		link: None,
		runtime: crate::clock::sim(),
		session: crate::driver::Transport::new(session.clone()),
		origin,
		recv_bandwidth: None,
		version,
		peer_setup: crate::lite::PeerSetup::new(false, crate::transport::Address::Setup),
		cost: Some(1),
		peer_node: crate::NodeId::TEST_PEER,
		going_away: Default::default(),
		auth: crate::auth::Link::new(false),
		announces: Default::default(),
		announce_bytes: Default::default(),
		tracks: Default::default(),
		viewers: Default::default(),
	});
	let snapshot = subscriber.origin.snapshot("");
	if !version.has_routes() {
		let prefix = AnnouncePrefix::new(subscriber.clone(), Path::from_static(""), snapshot);
		return (Announcing::Prefix(Box::new(prefix)), consumer);
	}
	// The peer's SETUP arrived, and it opened its Announce Stream.
	subscriber.peer_setup.set(lite::Setup::default()).unwrap();
	let recv = crate::transport::boxed::RecvStream::new(session.recv());
	let _ = subscriber
		.announce_streams
		.try_push(Box::new(route_stream::Reader::new(recv, version)));
	let mut routes = route_stream::RouteStream::new(subscriber.clone(), route_stream::Publish::idle());
	routes.update(std::iter::once(crate::discovery::Change::Open(Path::empty(), snapshot)));
	(Announcing::Routes(Box::new((routes, subscriber))), consumer)
}

/// A session whose announcements fail before its peer's initial set is in never reads as holding
/// it, since its close is published only once the failed stream is gone.
#[kio::test]
async fn a_failed_announce_stream_never_syncs_the_session() {
	use crate::lite::test_transport::ScriptedSession;
	for version in [Version::Lite05, Version::Lite07] {
		let (landing, unsynced) = crate::model::Landing::new();
		let origin = origin::Config::new(std::num::NonZeroU64::new(1).unwrap())
			.produce()
			.with_landing(landing);
		// The peer answers the one request twice, before the initial set.
		let session = ScriptedSession::new(announce_script(
			version,
			&[&announce_ok(version, 1), &announce_ok(version, 1)],
		));
		let (mut announcing, _consumer) = prefix_on(version, session, origin);
		let waiter = kio::Waiter::noop();
		let failed = match &mut announcing {
			Announcing::Prefix(prefix) => matches!(kio::Task::poll(&mut **prefix, &waiter), Poll::Ready(Err(_))),
			Announcing::Routes(routes) => kio::Task::poll(&mut routes.0, &waiter).is_ready(),
		};
		assert!(failed, "{version}: the stream still runs");
		drop(announcing);
		assert_ne!(*unsynced.read(), 0, "{version}");
	}
}

/// A lite-07 peer keeps one Announce Stream for the session: a second one closes the
/// session, and so does one it resets. One it finishes means it is leaving, which
/// ends its routes and keeps the session.
#[kio::test]
async fn a_lite07_peer_keeps_one_announce_stream() {
	const VERSION: Version = Version::Lite07;
	use crate::lite::test_transport::{Close, ScriptedSession};
	let script = || announce_script(VERSION, &[&announce_ok(VERSION, 0), &announce_start(VERSION, "room")]);
	let waiter = kio::Waiter::noop();

	let session = ScriptedSession::new(script());
	let (mut routes, consumer) = root_prefix(VERSION, session.clone());
	let mut cursor = consumer.routes();
	assert!(routes.poll(&waiter).is_pending());
	cursor.assert_next_active("room");
	let Announcing::Routes(running) = &routes else {
		unreachable!("lite-07 runs the route layer");
	};
	let subscriber = &running.1;
	let second = crate::transport::boxed::RecvStream::new(session.recv());
	let _ = (subscriber.announce_streams).try_push(Box::new(route_stream::Reader::new(second, VERSION)));
	let result = routes.poll(&waiter);
	assert!(
		matches!(result, Poll::Ready(Err(Error::ProtocolViolation))),
		"a second stream: {result:?}"
	);
	assert_eq!(
		session.log.closes()[0].0,
		crate::SessionError::ProtocolViolation.to_code()
	);

	let session = ScriptedSession::new(script());
	let (mut routes, _consumer) = root_prefix(VERSION, session.clone());
	assert!(routes.poll(&waiter).is_pending());
	session.close(Close::ResetStream(7));
	let result = routes.poll(&waiter);
	assert!(
		matches!(result, Poll::Ready(Err(Error::ProtocolViolation))),
		"a reset stream: {result:?}"
	);

	// A read that fails with the session's close, before the session reports it ending,
	// ends with that close, as a WebTransport reader learns of the close first.
	let session = ScriptedSession::new(script());
	let (mut routes, _consumer) = root_prefix(VERSION, session.clone());
	assert!(routes.poll(&waiter).is_pending());
	session.close(Close::Reset);
	let result = routes.poll(&waiter);
	assert!(
		matches!(result, Poll::Ready(Err(Error::Session(_)))),
		"a session's close: {result:?}"
	);
	assert!(session.log.closes().is_empty(), "{:?}", session.log.closes());

	let session = ScriptedSession::new(script());
	let (mut routes, consumer) = root_prefix(VERSION, session.clone());
	let mut cursor = consumer.routes();
	assert!(routes.poll(&waiter).is_pending());
	cursor.assert_next_active("room");
	session.close(Close::Fin);
	assert!(routes.poll(&waiter).is_pending());
	assert!(session.log.closes().is_empty(), "{:?}", session.log.closes());
	// Unavailable until the reader's debounce runs out, on a timer the origin's driver
	// fires.
	kio::clock::sleep(crate::route::relay::debounce(crate::route::relay::HOP) * 2).await;
	consumer.route_node().timeout();
	assert!(routes.poll(&waiter).is_pending());
	cursor.expect_next_offline("room").await;
}

/// Nothing comes between the ANNOUNCE_REQUESTs of one edit.
#[kio::test]
async fn a_message_inside_an_edit_closes_the_session() {
	const VERSION: Version = Version::Lite07;
	let part = |w: &mut crate::coding::Encoder<'_>| {
		lite::AnnounceBroadcast::Request {
			more: true,
			remove: Vec::new(),
			add: vec![(Path::from_static("a"), false)],
		}
		.encode(w, VERSION)
		.unwrap()
	};
	let script = announce_script(
		VERSION,
		&[&announce_ok(VERSION, 0), &part, &announce_start(VERSION, "room")],
	);
	let (mut routes, _consumer) = root_prefix(VERSION, crate::lite::test_transport::ScriptedSession::new(script));
	let result = routes.poll(&kio::Waiter::noop());
	assert!(
		matches!(result, Poll::Ready(Err(Error::ProtocolViolation))),
		"{result:?}"
	);
}

/// A grant that widens to cover a claim the answer already held back sends it at once,
/// though the node queues nothing behind it to flush it out.
#[kio::test]
async fn a_widened_grant_flushes_the_claim_it_shows() {
	use crate::model::ProduceTest as _;
	const VERSION: Version = Version::Lite07;
	let publish = origin::Config::new(std::num::NonZeroU64::new(2).unwrap()).produce();
	let route = publish.route("room", crate::origin::RouteOptions::hidden()).unwrap();
	route.announce().unwrap();
	// The peer asks for the whole tree, hidden paths included.
	let request = |w: &mut crate::coding::Encoder<'_>| {
		lite::AnnounceBroadcast::Request {
			more: false,
			remove: Vec::new(),
			add: vec![(Path::empty(), true)],
		}
		.encode(w, VERSION)
		.unwrap()
	};
	let session = crate::lite::test_transport::ScriptedSession::new(announce_script(VERSION, &[&request]));
	// Only the half answering the peer is limited, so a change to it is all that happens.
	let auth = crate::auth::Link::new(false);
	auth.handle().authorize(&crate::auth::Grant::default());
	let subscriber = Subscriber::new(SubscriberConfig {
		link: None,
		runtime: crate::clock::sim(),
		session: crate::driver::Transport::new(session.clone()),
		origin: origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce(),
		recv_bandwidth: None,
		version: VERSION,
		peer_setup: crate::lite::PeerSetup::new(false, crate::transport::Address::Setup),
		cost: Some(1),
		peer_node: crate::NodeId::TEST_PEER,
		going_away: Default::default(),
		auth: crate::auth::Link::new(false),
		announces: Default::default(),
		announce_bytes: Default::default(),
		tracks: Default::default(),
		viewers: Default::default(),
	});
	subscriber.peer_setup.set(lite::Setup::default()).unwrap();
	let recv = crate::transport::boxed::RecvStream::new(session.recv());
	let _ = (subscriber.announce_streams).try_push(Box::new(route_stream::Reader::new(recv, VERSION)));
	let mut routes = route_stream::RouteStream::new(
		subscriber.clone(),
		route_stream::Publish {
			origin: Arc::new(publish.consume()),
			auth: auth.clone(),
			withdrawal: Default::default(),
			start: route_stream::Start::Now,
		},
	);
	let written = || session.log.writes.lock().unwrap().len();
	// Run until everything parks: the request answered, the claim held back.
	let settled = kio::clock::timeout(
		std::time::Duration::from_millis(1),
		kio::wait(|waiter| routes.poll(waiter).map(|err| panic!("{err:?}"))),
	)
	.await;
	assert!(settled.is_err(), "the session ended");
	let held = written();

	// The grant change is the one wakeup: the pass it runs must send what it shows,
	// since nothing else is queued to wake the session again.
	auth.handle().authorize(&crate::auth::Grant::all());
	assert!(routes.poll(&kio::Waiter::noop()).is_pending());
	assert!(written() > held, "the claim the grant now shows stayed buffered");
}

/// A peer streaming announces gets a budget of them read per poll, so the session's
/// other tasks run between them, and the announce behind the flood still arrives.
#[kio::test]
async fn a_flood_of_announces_yields() {
	const VERSION: Version = Version::Lite06;
	/// `AnnouncePrefix`'s announces per poll.
	const BUDGET: usize = 32;
	const SKIPS: usize = 4096;
	let mut script = announce_script(VERSION, &[&announce_ok(VERSION, 0)]);
	for _ in 0..SKIPS {
		// An unknown announce type with an empty body: no change.
		script.extend([0x3f, 0x00]);
	}
	script.extend(announce_script(VERSION, &[&announce_start(VERSION, "a")]));
	let (mut prefix, consumer) = root_prefix(VERSION, crate::lite::test_transport::ScriptedSession::new(script));
	let mut cursor = consumer.routes();

	let mut polls = 0;
	kio::wait(|waiter| {
		assert!(prefix.poll(waiter).is_pending(), "the announce stream ended");
		polls += 1;
		if cursor.try_next().is_some() {
			return Poll::Ready(());
		}
		assert!(polls <= SKIPS, "the announces stalled");
		Poll::Pending
	})
	.await;
	assert!(polls * BUDGET >= SKIPS, "{SKIPS} announces read in {polls} polls");
}

/// The origin's consumers sync once the counted starts are in and read, never before.
#[kio::test]
async fn a_counted_initial_set_catches_up() {
	const VERSION: Version = Version::Lite06;
	let script = announce_script(
		VERSION,
		&[
			&announce_ok(VERSION, 2),
			&announce_start(VERSION, "a"),
			&announce_start(VERSION, "b"),
		],
	);
	let (mut prefix, consumer) = root_prefix(VERSION, crate::lite::test_transport::ScriptedSession::new(script));
	let mut cursor = consumer.routes();
	assert!(!cursor.is_synced(), "held from the request on");

	let mut run = std::pin::pin!(kio::wait(|waiter| prefix.poll(waiter)));
	assert!(futures_util::poll!(run.as_mut()).is_pending());

	cursor.assert_next_active("a");
	assert!(!cursor.is_synced(), "never before an earlier event is read");
	cursor.assert_next_active("b");
	assert!(cursor.is_synced());
	// A consumer created after the boundary syncs on its replay.
	let mut late = consumer.routes();
	late.assert_next_active("a");
	late.assert_next_active("b");
	assert!(late.is_synced());
}

/// Part of a counted set is not synced, however much of it was read.
#[kio::test]
async fn a_partial_initial_set_holds() {
	const VERSION: Version = Version::Lite06;
	let script = announce_script(VERSION, &[&announce_ok(VERSION, 2), &announce_start(VERSION, "a")]);
	let (mut prefix, consumer) = root_prefix(VERSION, crate::lite::test_transport::ScriptedSession::new(script));
	let mut cursor = consumer.routes();
	let mut run = std::pin::pin!(kio::wait(|waiter| prefix.poll(waiter)));
	assert!(futures_util::poll!(run.as_mut()).is_pending());

	cursor.assert_next_active("a");
	assert!(!cursor.is_synced());
}

/// An empty lite-07 set waits for the ordered SYNCED event.
#[kio::test]
async fn an_empty_initial_set_catches_up_at_once() {
	const VERSION: Version = Version::Lite07;
	let synced = |w: &mut crate::coding::Encoder<'_>| {
		lite::AnnounceBroadcast::Synced { prefix: 0 }
			.encode(w, VERSION)
			.unwrap()
	};
	let script = announce_script(VERSION, &[&announce_ok(VERSION, 0), &synced]);
	let (mut prefix, consumer) = root_prefix(VERSION, crate::lite::test_transport::ScriptedSession::new(script));
	let cursor = consumer.routes();
	let mut run = std::pin::pin!(kio::wait(|waiter| prefix.poll(waiter)));
	assert!(futures_util::poll!(run.as_mut()).is_pending());
	assert!(cursor.is_synced());
}

/// A complete body cannot be repaired by bytes from the next announcement.
/// Keep the peer stream open: FIN must not be what discovers the malformed body.
#[kio::test]
async fn malformed_complete_announce_closes_before_more_bytes() {
	for version in [Version::Lite05, Version::Lite06, Version::Lite07] {
		let mut script = announce_script(version, &[&announce_ok(version, 1)]);
		script.extend_from_slice(match version {
			Version::Lite05 => &[1, 1],
			_ => &[0, 1, 5],
		});
		let session = crate::lite::test_transport::ScriptedSession::new(script);
		let log = session.log.clone();
		let (mut prefix, _consumer) = root_prefix(version, session);
		let result = prefix.poll(&kio::Waiter::noop());
		assert!(
			matches!(result, Poll::Ready(Err(Error::ProtocolViolation))),
			"{version:?}: {result:?}"
		);
		assert_eq!(log.closes()[0].0, crate::SessionError::ProtocolViolation.to_code());
	}
}

/// Only an incomplete outer frame waits, then resumes on its missing byte.
#[kio::test]
async fn an_incomplete_announce_waits_for_its_body() {
	for version in [Version::Lite05, Version::Lite06, Version::Lite07] {
		let mut script = announce_script(version, &[&announce_ok(version, 1), &announce_start(version, "room")]);
		let last = script.pop().unwrap();
		let session = crate::lite::test_transport::ScriptedSession::new(script);
		let log = session.log.clone();
		let (mut prefix, consumer) = root_prefix(version, session.clone());
		let mut cursor = consumer.routes();
		assert!(prefix.poll(&kio::Waiter::noop()).is_pending());
		assert!(log.closes().is_empty());
		session.push(&[last]);
		assert!(prefix.poll(&kio::Waiter::noop()).is_pending());
		cursor.assert_next_active("room");
		assert!(log.closes().is_empty());
	}
}

/// A lite-07 peer that declared no Node ID answering the root with the claims `a`
/// and `b`.
fn two_claims() -> Vec<u8> {
	const VERSION: Version = Version::Lite07;
	announce_script(
		VERSION,
		&[
			&announce_ok(VERSION, 0),
			&announce_start(VERSION, "a"),
			&announce_start(VERSION, "b"),
		],
	)
}

/// A stats registry and one session counting into it.
fn counted() -> (crate::stats::Registry, crate::stats::Session) {
	let registry = crate::stats::Registry::new(crate::stats::Config::new());
	let session = (registry.tier(crate::stats::Tier::default()))
		.session(crate::stats::SessionInfo::new(Path::from_static("peer")));
	(registry, session)
}

/// The claims `registry`'s sessions refused, by reason.
fn refusals(registry: &crate::stats::Registry) -> crate::stats::RouteRefusals {
	let mut refused = crate::stats::RouteRefusals::default();
	for (_, presence) in registry.snapshot().sessions() {
		refused.add(presence.routes.refused);
	}
	refused
}

/// A lite-07 ANNOUNCE_START at `suffix`, `above` segments broader than it.
fn start_at(suffix: lite::PathRef, above: u64) -> impl Fn(&mut crate::coding::Encoder<'_>) {
	wire(lite::AnnounceBroadcast::Start {
		suffix,
		identity: crate::Identity::random(),
		claim: claim(above),
	})
}

/// Fields valid alone can still resolve past the path limits: that claim is refused
/// and counted, keeps its Announce ID, and the stream keeps going.
#[kio::test]
async fn a_claim_resolved_too_deep_is_refused() {
	let session = crate::lite::test_transport::ScriptedSession::new(two_claims());
	let log = session.log.clone();
	let (registry, stats) = counted();
	let (mut prefix, consumer) = root_prefix_counted(Version::Lite07, session.clone(), stats);
	let mut cursor = consumer.routes();
	assert!(prefix.poll(&kio::Waiter::noop()).is_pending());
	cursor.assert_next_active("a");
	cursor.assert_next_active("b");

	// Id 2 sits at the depth limit; id 3 keeps all of it and adds a segment.
	let deep = vec!["s"; Path::MAX_PARTS].join("/");
	let past = lite::PathRef {
		base: 1,
		keep: Path::MAX_PARTS as u64,
		rest: Path::from_static("z"),
	};
	session.push(&announce_script(
		Version::Lite07,
		&[
			&start_at(lite::PathRef::literal(Path::new(&deep).unwrap()), 0),
			&start_at(past, 0),
			&announce_start(Version::Lite07, "c"),
			// The refused claim still holds id 3.
			&wire(lite::AnnounceBroadcast::End { id: 3, lost: false }),
		],
	));
	assert!(prefix.poll(&kio::Waiter::noop()).is_pending());
	assert!(log.closes().is_empty(), "{:?}", log.closes());
	// The node serves a burst in the order of its paths.
	cursor.assert_next_active("c");
	cursor.assert_next_active(&deep);
	cursor.assert_next_wait();
	let refused = refusals(&registry);
	assert_eq!((refused.path, refused.total()), (1, 1), "{refused:?}");
}

/// A peer that declared no Node ID and sends a route closes the session, counted under
/// its label as a close for its role.
#[kio::test]
async fn a_route_from_a_peer_without_a_node_counts_its_close() {
	let node = crate::route::NodeName::new(crate::NodeId::new(7).unwrap());
	let offer = crate::route::relay::Offer {
		path: vec![crate::route::relay::Hop { node, session: 0 }].into(),
		draining: false,
		priority: i8::MAX,
		cost: 0,
		marked: false,
	};
	let mut script = two_claims();
	script.extend(announce_script(
		Version::Lite07,
		&[&wire(lite::AnnounceBroadcast::Route { offer })],
	));
	let session = crate::lite::test_transport::ScriptedSession::new(script);
	let (registry, stats) = counted();
	let (mut prefix, _consumer) = root_prefix_counted(Version::Lite07, session, stats);
	let err = kio::wait(|waiter| prefix.poll_run(waiter)).await.unwrap_err();
	assert!(matches!(err, Error::ProtocolViolation), "{err}");
	let closed: Vec<_> = (registry.snapshot().sessions().into_iter())
		.map(|(_, presence)| presence.routes.closed)
		.collect();
	assert_eq!(closed.len(), 1);
	assert_eq!((closed[0].role, closed[0].total()), (1, 1), "{closed:?}");
}

/// A claim shown below the requested prefix may still be broader than its path, as a
/// relay forwards one it learned from a narrower stream; one broader than its path has
/// segments cannot be, and closes the session.
#[kio::test]
async fn a_claim_above_its_path_stays_within_the_path() {
	let at = || lite::PathRef::literal(Path::from_static("x/y"));
	let session = crate::lite::test_transport::ScriptedSession::new(two_claims());
	let (mut prefix, consumer) = root_prefix(Version::Lite07, session.clone());
	let mut cursor = consumer.routes();
	assert!(prefix.poll(&kio::Waiter::noop()).is_pending());
	cursor.assert_next_active("a");
	cursor.assert_next_active("b");
	session.push(&announce_script(Version::Lite07, &[&start_at(at(), 2)]));
	assert!(prefix.poll(&kio::Waiter::noop()).is_pending());
	cursor.assert_next_active("x/y");

	let mut script = two_claims();
	script.extend(announce_script(Version::Lite07, &[&start_at(at(), 3)]));
	let (mut prefix, _consumer) = root_prefix(
		Version::Lite07,
		crate::lite::test_transport::ScriptedSession::new(script),
	);
	let err = kio::wait(|waiter| prefix.poll_run(waiter)).await.unwrap_err();
	assert!(matches!(err, Error::ProtocolViolation), "{err}");
}

/// The bound counts the segments of the path as the peer names it, beneath the session's
/// root: under the root `tenant`, a claim at `x` is at most one above, though its absolute
/// path has two segments.
#[kio::test]
async fn a_claim_above_its_path_counts_from_the_sessions_root() {
	for (above, closes) in [(1, false), (2, true)] {
		let mut script = two_claims();
		let at = lite::PathRef::literal(Path::from_static("x"));
		script.extend(announce_script(Version::Lite07, &[&start_at(at, above)]));
		let origin = origin::Config::new(std::num::NonZeroU64::new(1).unwrap())
			.produce()
			.scope("tenant", &crate::Prefixes::all())
			.unwrap();
		let session = crate::lite::test_transport::ScriptedSession::new(script);
		let (mut prefix, _consumer) = prefix_on(Version::Lite07, session, origin);
		match closes {
			true => {
				let err = kio::wait(|waiter| prefix.poll_run(waiter)).await.unwrap_err();
				assert!(matches!(err, Error::ProtocolViolation), "above {above}: {err}");
			}
			false => assert!(prefix.poll(&kio::Waiter::noop()).is_pending(), "above {above}"),
		}
	}
}

/// A claim its publisher withdrew ends, and its Announce ID is retired: naming
/// it again, or one the peer never assigned, closes the session.
#[kio::test]
async fn an_unknown_announce_id_closes_the_session() {
	let end = |id| lite::AnnounceBroadcast::End { id, lost: false };
	let session = crate::lite::test_transport::ScriptedSession::new(two_claims());
	let (mut prefix, consumer) = root_prefix(Version::Lite07, session.clone());
	let mut cursor = consumer.routes();
	assert!(prefix.poll(&kio::Waiter::noop()).is_pending());
	cursor.assert_next_active("a");
	cursor.assert_next_active("b");
	session.push(&announce_script(Version::Lite07, &[&wire(end(0))]));
	assert!(prefix.poll(&kio::Waiter::noop()).is_pending());
	cursor.expect_next_ended("a").await;

	let change = |id| lite::AnnounceBroadcast::Change { id, claim: claim(0) };
	for (what, message) in [
		("an end of a retired id", end(0)),
		("a change of a retired id", change(0)),
		("an end of an unassigned id", end(9)),
		("a change of an unassigned id", change(9)),
	] {
		let mut script = two_claims();
		script.extend(announce_script(Version::Lite07, &[&wire(end(0)), &wire(message)]));
		let (mut prefix, _consumer) = root_prefix(
			Version::Lite07,
			crate::lite::test_transport::ScriptedSession::new(script),
		);
		let err = kio::wait(|waiter| prefix.poll_run(waiter)).await.unwrap_err();
		assert!(matches!(err, Error::ProtocolViolation), "{what}: {err}");
	}
}

/// Two nodes exchange routes only when both declared a Node ID: from any other peer a
/// route, its end, a floor, a dead hop, or a drain closes the session.
#[kio::test]
async fn a_peer_that_declared_no_node_sends_no_routes() {
	use crate::route::relay::{Hop, NodeName, Offer};
	let node = NodeName {
		relay: crate::NodeId::new(7).unwrap(),
		marked: false,
	};
	let hop = Hop { node, session: 0 };
	let offer = Offer {
		path: [hop].into(),
		draining: false,
		priority: i8::MAX,
		cost: 0,
		marked: false,
	};
	for (what, message) in [
		("ROUTE", lite::AnnounceBroadcast::Route { offer }),
		("ROUTE_END", lite::AnnounceBroadcast::RouteEnd { id: 0 }),
		("ANNOUNCE_FLOOR", lite::AnnounceBroadcast::Floor { id: 0, revision: 1 }),
		("DEAD", lite::AnnounceBroadcast::Dead { hop, far: node }),
		("DRAIN", lite::AnnounceBroadcast::Drain { node }),
	] {
		let mut script = two_claims();
		script.extend(announce_script(Version::Lite07, &[&wire(message)]));
		let (mut prefix, _consumer) = root_prefix(
			Version::Lite07,
			crate::lite::test_transport::ScriptedSession::new(script),
		);
		let err = kio::wait(|waiter| prefix.poll_run(waiter)).await.unwrap_err();
		assert!(matches!(err, Error::ProtocolViolation), "{what}: {err}");
	}
}

/// A duplicate SYNCED, or anything but a start inside the counted initial set (another
/// message, or the stream ending), is a protocol violation.
#[kio::test]
async fn an_initial_set_cut_short_is_refused() {
	use crate::lite::test_transport::{Close, ScriptedSession};
	let (lite06, lite07) = (Version::Lite06, Version::Lite07);
	let synced =
		|w: &mut crate::coding::Encoder<'_>| lite::AnnounceBroadcast::Synced { prefix: 0 }.encode(w, lite07).unwrap();
	let end =
		|w: &mut crate::coding::Encoder<'_>| lite::AnnounceBroadcast::EndedId { id: 0 }.encode(w, lite06).unwrap();
	let (ok, start) = (announce_ok(lite06, 2), announce_start(lite06, "a"));
	for (what, version, script, fin) in [
		(
			"a duplicate SYNCED",
			lite07,
			announce_script(lite07, &[&announce_ok(lite07, 0), &synced, &synced]),
			false,
		),
		("an end", lite06, announce_script(lite06, &[&ok, &start, &end]), false),
		("a FIN", lite06, announce_script(lite06, &[&ok, &start]), true),
	] {
		let session = ScriptedSession::new(script);
		if fin {
			session.close(Close::Fin);
		}
		let (mut prefix, _consumer) = root_prefix(version, session);
		let err = kio::wait(|waiter| prefix.poll_run(waiter)).await.unwrap_err();
		assert!(matches!(err, Error::ProtocolViolation), "{what}: {err}");
	}
}

/// Lite03/04 mark no initial set: synced, best effort, once the request is sent.
#[kio::test]
async fn an_unmarked_version_catches_up_on_the_request() {
	const VERSION: Version = Version::Lite04;
	let (mut prefix, consumer) = root_prefix(VERSION, crate::lite::test_transport::ScriptedSession::new(Vec::new()));
	let cursor = consumer.routes();
	assert!(!cursor.is_synced());
	let mut run = std::pin::pin!(kio::wait(|waiter| prefix.poll(waiter)));
	assert!(futures_util::poll!(run.as_mut()).is_pending());
	assert!(cursor.is_synced());
}

/// Lite01/02 mark the initial set with ANNOUNCE_INIT.
#[kio::test]
async fn announce_init_is_the_initial_set() {
	const VERSION: Version = Version::Lite02;
	let init = |w: &mut crate::coding::Encoder<'_>| {
		lite::AnnounceInit {
			suffixes: vec![Path::from_static("a")],
		}
		.encode(w, VERSION)
		.unwrap()
	};
	let (mut prefix, consumer) = root_prefix(
		VERSION,
		crate::lite::test_transport::ScriptedSession::new(announce_script(VERSION, &[&init])),
	);
	let mut cursor = consumer.routes();
	let mut run = std::pin::pin!(kio::wait(|waiter| prefix.poll(waiter)));
	assert!(futures_util::poll!(run.as_mut()).is_pending());
	assert!(!cursor.is_synced());
	cursor.assert_next_active("a");
	assert!(cursor.is_synced());
}

/// An announce past the session's cap fails the session with TOO_MANY_REQUESTS, and
/// the stream gives its slots back once the session drops it.
#[kio::test]
async fn announces_past_the_cap_close_the_session() {
	const VERSION: Version = Version::Lite06;
	let start = |suffix| lite::AnnounceBroadcast::Active {
		suffix: lite::PathRef::literal(Path::new(suffix).unwrap()),
		hops: crate::Hops::new(),
		cost: crate::origin::Cost::default(),
	};
	let mut script = Vec::new();
	lite::AnnounceOk {
		origin: crate::Hop::new(9).unwrap(),
		active: 3,
	}
	.encode(&mut crate::coding::Encoder::new(&mut script, VERSION.into()), VERSION)
	.unwrap();
	for suffix in ["a", "b", "c"] {
		start(suffix)
			.encode(&mut crate::coding::Encoder::new(&mut script, VERSION.into()), VERSION)
			.unwrap();
	}

	let origin = origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
	let session = crate::lite::test_transport::ScriptedSession::new(script);
	let mut subscriber = Subscriber::new(SubscriberConfig {
		link: None,
		runtime: crate::clock::sim(),
		session: crate::driver::Transport::new(session.clone()),
		origin,
		recv_bandwidth: None,
		version: VERSION,
		peer_setup: crate::lite::PeerSetup::new(false, crate::transport::Address::Setup),
		cost: Some(1),
		peer_node: crate::NodeId::TEST_PEER,
		going_away: Default::default(),
		auth: crate::auth::Link::new(false),
		announces: Default::default(),
		announce_bytes: Default::default(),
		tracks: Default::default(),
		viewers: Default::default(),
	});
	let slots = crate::session::Slots::new(2);
	subscriber.announces = slots.clone();
	let mut prefix = AnnouncePrefix::new(
		subscriber.clone(),
		Path::from_static(""),
		subscriber.origin.snapshot(""),
	);

	let err = kio::wait(|waiter| prefix.poll(waiter))
		.await
		.expect_err("an announce past the cap must fail the session");
	assert_eq!(crate::SessionError::from(&err), crate::SessionError::TooManyRequests);

	// The session's end drops the stream, which gives its slots back.
	drop(prefix);
	let _a = slots.acquire().expect("the failed stream kept a slot");
	let _b = slots.acquire().expect("the failed stream kept a slot");
}

/// Distinct live GROUP starts are copies of the same group, including while
/// readers retain every earlier tail. Exercise the real header/ingest path.
#[kio::test]
async fn live_group_tails_share_content_held_by_earlier_readers() {
	use crate::transport::poll::Session as _;
	let version = Version::Lite07;
	let session = crate::lite::test_transport::ScriptedSession::eof(Vec::new());
	let subscriber = Subscriber::new(SubscriberConfig {
		link: None,
		runtime: crate::clock::sim(),
		session: crate::driver::Transport::new(session),
		origin: origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce(),
		recv_bandwidth: None,
		version,
		peer_setup: crate::lite::PeerSetup::new(false, crate::transport::Address::Setup),
		peer_node: crate::NodeId::TEST_PEER,
		cost: None,
		going_away: Default::default(),
		auth: crate::auth::Link::new(false),
		announces: Default::default(),
		announce_bytes: Default::default(),
		tracks: Default::default(),
		viewers: Default::default(),
	});
	let track = track::Producer::new(
		std::sync::Arc::new(crate::broadcast::Info::default()),
		"video",
		crate::track::Info::timed(),
	);
	subscriber.subscribes.lock().insert(
		7,
		TrackEntry::accepted(
			track.clone(),
			lite::Framing {
				timescale: Some(Timescale::MILLI),
				ietf: None,
				compressed: false,
				length_first: true,
			},
			Default::default(),
		),
	);
	let mut held = Vec::new();
	for start in (1..=8).rev() {
		let mut script = Vec::new();
		let mut encoder = crate::coding::Encoder::new(&mut script, version.into());
		lite::Group {
			subscribe: 7,
			key: 0,
			frame_start: start,
		}
		.encode(&mut encoder, version)
		.unwrap();
		// A slice's first frame counts its delta from the group's start.
		for index in start..9 {
			encoder.varint(1025).unwrap();
			encoder.varint(0).unwrap();
			encoder.slice(&[index as u8; 1024]);
		}
		let incoming = crate::lite::test_transport::ScriptedSession::eof(script);
		let (_, recv) = incoming.open_bi(Default::default()).await.unwrap();
		let mut group = GroupRecv::new(
			subscriber.clone(),
			Reader::new(crate::transport::boxed::RecvStream::new(recv), version),
		);
		kio::wait(|waiter| group.poll_serve(waiter)).await.unwrap();
		held.push((start, track.consume().peek_group(0).unwrap().with_range(start..)));
	}
	let mut pointers = std::collections::BTreeMap::new();
	for (start, reader) in &mut held {
		for index in *start..9 {
			assert_eq!(reader.index(), index);
			let frame = reader.read_frame().await.unwrap().unwrap();
			assert_eq!(frame.payload.as_ref(), vec![index as u8; 1024]);
			if let Some(prior) = pointers.insert(index, frame.payload.as_ptr() as usize) {
				assert_eq!(
					prior,
					frame.payload.as_ptr() as usize,
					"live GROUP frame {index} has one physical payload across held tails"
				);
			}
		}
		assert!(reader.read_frame().await.unwrap().is_none());
	}
	assert!(track.closed().now_or_never().is_none());
}

#[kio::test]
async fn datagram_control_ends() {
	use crate::lite::test_transport::{Close, ScriptedSession};
	let reset = |bytes| {
		let transport = ScriptedSession::new(bytes);
		transport.close(Close::ResetStream(crate::StreamError::Internal.to_code()));
		transport
	};
	let info = lite::DatagramsInfo::from(datagram::Info::default())
		.encode_bytes(Version::Lite07)
		.unwrap()
		.to_vec();
	for (session, violation) in [
		(ScriptedSession::new(vec![0]), true),
		(ScriptedSession::new([info.clone(), vec![0x80]].concat()), true),
		(ScriptedSession::new(info.repeat(2)), true),
		(ScriptedSession::eof(info.clone()), false),
		(reset(info), false),
		(ScriptedSession::eof(Vec::new()), false),
		(reset(Vec::new()), false),
	] {
		let log = session.log.clone();
		let (mut serve, consumer, _route) = listed_source(
			session.with_datagrams(1200),
			crate::auth::Link::new(false),
			Default::default(),
		);
		let _reading = consumer.datagrams("events").unwrap();
		let waiter = &kio::Waiter::noop();
		let _ = kio::Task::poll(&mut serve, waiter);
		// DATAGRAMS_INFO yields once to route queued datagrams before reading the end.
		let _ = kio::Task::poll(&mut serve, waiter);
		assert_eq!(log.bi_opens(), 1);
		assert_eq!(
			log.closes().first().map(|(code, _)| *code),
			violation.then(|| crate::SessionError::ProtocolViolation.to_code())
		);
	}
}

/// Exercise the real request machines with a FIN, a stream reset, or a malformed
/// complete message while the stream stays open.
#[kio::test]
async fn control_reply_ends() {
	use crate::lite::test_transport::{Close, ScriptedSession};
	let waiter = &kio::Waiter::noop();
	for close in [
		Some(Close::Fin),
		Some(Close::ResetStream(crate::StreamError::Internal.to_code())),
		None,
	] {
		let session = |prefix: &[u8], bad: &[u8]| {
			let session = ScriptedSession::new(prefix.to_vec());
			if let Some(close) = close {
				session.close(close);
			} else {
				session.push(bad);
			}
			session
		};
		let expected = close
			.is_none()
			.then(|| crate::SessionError::ProtocolViolation.to_code());
		for version in [Version::Lite02, Version::Lite06] {
			let transport = session(&[], &[0]);
			let log = transport.log.clone();
			let (mut prefix, _origin) = root_prefix(version, transport);
			assert!(prefix.poll(waiter).is_ready());
			assert_eq!(
				log.closes().first().map(|c| c.0),
				expected,
				"announce {version} {close:?}"
			);
		}
		let transport = session(&[], &[0, 0]);
		let log = transport.log.clone();
		let (mut source, consumer, _route) =
			listed_source(transport, crate::auth::Link::new(false), Default::default());
		let _tracks = consumer.tracks().unwrap();
		let _ = kio::Task::poll(&mut source, waiter);
		assert_eq!(log.bi_opens(), 1);
		assert_eq!(log.closes().first().map(|c| c.0), expected, "listing {close:?}");

		for properties in [false, true] {
			let info = lite::TrackInfo::serve(&track::Info::timed(), Version::Lite07)
				.encode_bytes(Version::Lite07)
				.unwrap();
			let transport = session(if properties { &info } else { &[] }, &[0]);
			let log = transport.log.clone();
			let serve = serve_over(transport, Version::Lite07);
			serve
				.subscriber
				.peer_setup
				.clone()
				.offer_ietf(properties)
				.set(lite::Setup {
					ietf: properties,
					..Default::default()
				})
				.unwrap();
			let mut fetch = TrackInfoFetch::new(&serve);
			assert!(matches!(fetch.poll_fetch(&serve, false, waiter), Poll::Ready(Err(_))));
			assert_eq!(
				log.closes().first().map(|c| c.0),
				expected,
				"track properties {properties}"
			);
		}

		let transport = session(&[], &[0, 0]);
		let log = transport.log.clone();
		let serve = serve_over(transport, Version::Lite04);
		let broadcast = crate::broadcast::Info::new().produce();
		let mut producer = broadcast.create_track("video", crate::track::Info::timed()).unwrap();
		assert!(
			serve
				.handle_subscription(&mut producer, &mut Sub::None, Some(Subscription::default()), true)
				.await
				.is_err()
		);
		assert_eq!(log.closes().first().map(|c| c.0), expected, "subscribe {close:?}");
	}
}

pub(super) mod accounting;
mod announce_model;
mod budget;
mod capped;
mod finished_probes;
mod judging_model;
mod relay_model;
mod repeats;
mod retracted_answers;
mod tail_model;

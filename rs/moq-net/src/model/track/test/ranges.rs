//! Several ranges in one subscription, moved while it reads.

use super::*;

/// A live join added behind a reader caught up at the live edge hands out the cached
/// groups it reaches back to, though the reader's own budget already gave up everything
/// below the groups it read: no range covered those, so none was judged.
#[test]
fn a_join_added_behind_a_caught_up_read_hands_out_what_it_reaches() {
	let producer = track_producer_aged(Duration::from_secs(30));
	write_group(&producer, 0);
	write_group(&producer, 1000);
	let edge = Range::from(Start::LATEST);
	let mut subscriber = producer.subscribe(Subscription::default().with_ranges([edge]));
	assert_eq!(drain_groups(&mut subscriber), [1000]);
	write_group(&producer, 2000);
	assert_eq!(drain_groups(&mut subscriber), [2000]);
	let behind = Range::from(Start::live(Some(Duration::from_secs(30))));
	subscriber
		.edit(Edit {
			placed: Default::default(),
			retire: Vec::new(),
			add: vec![(1, behind)],
			feed: false,
		})
		.unwrap();
	assert_eq!(drain_groups(&mut subscriber), [0]);
}

/// A range added behind a reader caught up at the live edge of a relay's copy holding only
/// its newest groups hands out the older group its upstream sends after the update, though
/// the reader's own budget folded that gap before any range held it.
#[test]
fn a_range_added_behind_a_caught_up_relay_read_hands_out_what_arrives_later() {
	let mut producer = track_producer("test", Info::default().with_max_age(None));
	producer.received();
	producer.set_idle();
	producer.start_at(5).unwrap();
	producer.set_live(Some(Position::group(5)), Some(false), None).unwrap();
	framed(&producer, 5, 1).finish().unwrap();
	let mut subscriber = producer.subscribe(Subscription::default().with_ranges([Range::from(Start::LATEST)]));
	assert_eq!(drain_groups(&mut subscriber), [5]);
	framed(&producer, 6, 1).finish().unwrap();
	framed(&producer, 7, 1).finish().unwrap();
	assert_eq!(drain_groups(&mut subscriber), [7, 6]);
	assert!(subscriber.record().delivered.contains(3), "the budget folded the gap");
	subscriber
		.edit(Edit {
			placed: Default::default(),
			retire: Vec::new(),
			add: vec![(1, Range::groups(3..=3))],
			feed: false,
		})
		.unwrap();
	assert_eq!(
		drain_groups(&mut subscriber),
		Vec::<u64>::new(),
		"nothing held there yet"
	);
	framed(&producer, 3, 1).finish().unwrap();
	assert_eq!(drain_groups(&mut subscriber), [3]);
}

/// A time range added behind a reader caught up at the live edge hands out the group its
/// lookup finds, though the reader's budget folded that gap before any range held it: the
/// window moves when the answer lands, not when the ranges change.
#[test]
#[cfg(feature = "async")]
fn a_time_range_added_behind_a_caught_up_read_hands_out_the_group_it_looks_up() {
	let mut producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	producer.start_at(10).unwrap();
	write_group(&producer, 10);
	let mut subscriber = producer.subscribe(Subscription::default().with_ranges([Range::from(Start::LATEST)]));
	assert_eq!(drain_groups(&mut subscriber), [10]);
	write_group(&producer, 11);
	write_group(&producer, 12);
	assert_eq!(drain_groups(&mut subscriber), [12, 11]);
	assert!(subscriber.record().delivered.contains(5), "the budget folded the gap");
	subscriber
		.edit(Edit {
			placed: Default::default(),
			retire: Vec::new(),
			add: vec![(
				1,
				Range {
					start: Start::Time(5),
					end: Some(5),
					..Default::default()
				},
			)],
			feed: false,
		})
		.unwrap();
	assert_eq!(
		drain_groups(&mut subscriber),
		Vec::<u64>::new(),
		"nothing until it is found"
	);
	let waiter = kio::Waiter::noop();
	let Poll::Ready(Ok(Some(start))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("the time start asks for its group");
	};
	assert_eq!(start.start().group, 5);
	write_filled(start.accept(5, None), 5);
	drop(start);
	assert_eq!(drain_groups(&mut subscriber), [5]);
}

/// A reader at the live edge of a relay's copy, adding and retiring history ranges behind
/// it at random while older groups land late, hands out each group a history range holds
/// when it lands, and none twice while a range holds it: what its budget folded before a
/// range held it never stands in for a hand-out, nor makes one again.
#[test]
fn ranges_added_behind_a_live_read_hand_out_every_late_group_they_hold() {
	use rand::{RngExt, SeedableRng};
	let mut rng = rand::rngs::StdRng::seed_from_u64(0x666f6c64);
	for _ in 0..50 {
		let mut producer = track_producer("test", Info::default().with_max_age(None));
		producer.received();
		producer.set_idle();
		producer.start_at(100).unwrap();
		producer
			.set_live(Some(Position::group(100)), Some(false), None)
			.unwrap();
		framed(&producer, 100, 1).finish().unwrap();
		let mut subscriber = producer.subscribe(Subscription::default().with_ranges([Range::from(Start::LATEST)]));
		let mut handed: BTreeSet<u64> = drain_groups(&mut subscriber).into_iter().collect();
		let mut written = BTreeSet::from([100]);
		let mut ranges: BTreeMap<u64, ops::RangeInclusive<u64>> = BTreeMap::new();
		let mut owed = BTreeSet::new();
		let (mut edge, mut next_key) = (100, 1);
		for _ in 0..60 {
			match rng.random_range(0..4) {
				0 => {
					edge += rng.random_range(1..4);
					framed(&producer, edge, 1).finish().unwrap();
					written.insert(edge);
				}
				1 => {
					let start = rng.random_range(0..edge);
					let end = rng.random_range(start..edge);
					ranges.insert(next_key, start..=end);
					subscriber
						.edit(Edit {
							placed: Default::default(),
							retire: Vec::new(),
							add: vec![(next_key, Range::groups(start..=end))],
							feed: false,
						})
						.unwrap();
					next_key += 1;
				}
				2 if !ranges.is_empty() => {
					let key = *ranges.keys().nth(rng.random_range(0..ranges.len())).unwrap();
					ranges.remove(&key);
					// A record retires what its ranges left behind, so ranges holding it again
					// may hand it out again (see `Record::retire`).
					handed.retain(|key| *key >= 100 || ranges.values().any(|range| range.contains(key)));
					subscriber
						.edit(Edit {
							placed: Default::default(),
							retire: vec![key],
							add: Vec::new(),
							feed: false,
						})
						.unwrap();
				}
				_ => {
					let key = rng.random_range(0..edge);
					if written.insert(key) {
						framed(&producer, key, 1).finish().unwrap();
						if ranges.values().any(|range| range.contains(&key)) {
							owed.insert(key);
						}
					}
				}
			}
			for key in drain_groups(&mut subscriber) {
				assert!(handed.insert(key), "group {key} handed out twice");
				owed.remove(&key);
			}
			// A late group a range held as it landed is handed out, unless a retire since let it go.
			owed.retain(|key| ranges.values().any(|range| range.contains(key)));
			assert_eq!(owed, BTreeSet::new(), "late groups the ranges hold, with {ranges:?}");
		}
	}
}

/// Ranges edited one key at a time resolve and cover what the same ranges given whole do,
/// so an edit leaves the subscriber as a fresh subscription to the ranges it keeps would be.
#[test]
#[cfg(feature = "async")]
fn edited_ranges_match_the_same_ranges_given_whole() {
	use rand::{RngExt, SeedableRng};
	let mut rng = rand::rngs::StdRng::seed_from_u64(0x65646974);
	let producer = track_producer("test", Info::timed());
	for key in (0..20_000).step_by(1000) {
		write_group(&producer, key);
	}
	let range = |rng: &mut rand::rngs::StdRng| {
		let start = match rng.random_range(0..4) {
			0 => Start::Oldest,
			_ => Start::Time(rng.random_range(0..24_000)),
		};
		let end = rng.random_bool(0.6).then(|| rng.random_range(0..24_000));
		Range {
			start,
			end,
			..Default::default()
		}
	};
	// Key 0 is the default subscription's one range.
	let mut live = BTreeMap::from([(0, Range::ALL)]);
	let mut next = 0;
	let mut edited = producer.subscribe(Subscription::default());
	for step in 0..400 {
		let retire: Vec<u64> = live.keys().copied().filter(|_| rng.random_bool(0.2)).collect();
		let add: Vec<(u64, Range)> = (0..rng.random_range(0..3))
			.map(|_| {
				next += 1;
				(next, range(&mut rng))
			})
			.collect();
		for key in &retire {
			live.remove(key);
		}
		live.extend(add.iter().copied());
		edited
			.edit(Edit {
				placed: Default::default(),
				retire,
				add,
				feed: false,
			})
			.unwrap();
		let mut whole = producer.subscribe(Subscription::default().with_ranges(live.values().copied()));
		for (index, key) in live.keys().enumerate() {
			assert_eq!(
				edited.resolved_range(*key),
				whole.resolved_range(index as u64),
				"step {step}, key {key}"
			);
		}
		assert_eq!(
			edited.runs_in_range(0, 30_000),
			whole.runs_in_range(0, 30_000),
			"step {step}"
		);
	}
}

/// A live join the subscriber placed stays where it was placed after more edits than the
/// change log holds: the subscriber reads what one that saw only the last edit reads,
/// whatever that edit did to the other ranges, rather than placing the join afresh at the
/// live edge, past its end.
#[test]
fn a_placed_live_join_keeps_its_place_once_the_change_log_overflows() {
	let read = |overflow: bool, last: Edit| {
		let producer = track_producer("test", Info::timed());
		for key in 0..=10 {
			write_group(&producer, key);
		}
		let join = Range {
			start: Start::LATEST,
			end: Some(12),
			..Default::default()
		};
		let ahead = Range {
			start: Start::Time(15),
			end: Some(17),
			..Default::default()
		};
		let mut subscriber = producer.subscribe(
			Subscription::default()
				.with_ranges([join, ahead])
				.ordered(Order::Ascending),
		);
		let Poll::Ready(Ok(Some(group))) = subscriber.poll_recv_group(&kio::Waiter::noop()) else {
			panic!("a group to read")
		};
		assert_eq!(group.start, 10);
		for key in 11..=20 {
			write_group(&producer, key);
		}
		// Edited behind the subscriber's back until the log no longer reaches its revision.
		let preferences = subscriber.preferences().clone();
		for _ in 0..if overflow { 40 } else { 0 } {
			let add = Edit {
				add: vec![(2, Range::ALL)],
				..Default::default()
			};
			preferences.edit(add).unwrap();
			let retire = Edit {
				retire: vec![2],
				..Default::default()
			};
			preferences.edit(retire).unwrap();
		}
		preferences.edit(last).unwrap();
		let read = drain_groups(&mut subscriber);
		assert!(read.contains(&12), "{read:?}");
		read
	};
	let lasts = [
		Edit::default(),
		Edit {
			add: vec![(3, Range::span(Some(500), Some(600)).unwrap())],
			..Default::default()
		},
		Edit {
			retire: vec![1],
			..Default::default()
		},
	];
	for last in lasts {
		let name = format!("{last:?}");
		assert_eq!(read(true, last.clone()), read(false, last), "{name}");
	}
}

/// A track whose newest group is `newest`, every group fresh to [`replay`].
#[cfg(feature = "async")]
fn quiet_track(newest: u64) -> Producer {
	let mut producer = track_producer("test", Info::timed());
	for millis in 0..=newest {
		append_at(&mut producer, millis);
	}
	producer
}

/// A live range merged with one starting past the live edge still starts at the newest
/// group, and the aggregate keeps both rather than flooring the live one at the higher
/// start. The later start is a time the newest group contains, so both read it.
#[test]
#[cfg(feature = "async")]
fn a_live_range_merged_with_one_above_the_live_edge_gets_the_newest_group() {
	let mut producer = quiet_track(3);
	let mut ahead = producer.subscribe(replay().with_range(4..));
	let mut live = producer.subscribe(live_join());
	assert_eq!(
		producer.subscription().unwrap().ranges,
		[vec![Range::groups(4..)], live_join().ranges].concat()
	);
	assert_eq!(drain(&mut ahead), vec![3]);
	assert_eq!(drain(&mut live), vec![3]);

	append_at(&mut producer, 4);
	assert_eq!(drain(&mut ahead), vec![4]);
	assert_eq!(drain(&mut live), vec![4]);
}

/// A live range on a track with no groups yet starts at the first one to arrive.
#[test]
#[cfg(feature = "async")]
fn a_live_range_on_an_empty_track_starts_at_the_first_group() {
	let mut producer = track_producer("test", Info::timed());
	let mut live = producer.subscribe(live_join());
	assert_eq!(drain(&mut live), Vec::<u64>::new());
	append_at(&mut producer, 0);
	assert_eq!(drain(&mut live), vec![0]);
	append_at(&mut producer, 1);
	assert_eq!(drain(&mut live), vec![1]);
}

/// A received copy's fetched backfill past the newest group its feed delivered moves no
/// live join, whether the copy had a group at subscribe or not.
#[kio::test]
#[cfg(feature = "async")]
async fn a_live_range_ignores_a_fetched_group_past_the_newest_group() {
	let producer = track_producer("test", Info::timed());
	producer.received();
	let dynamic = producer.requests();
	let consumer = producer.consume();
	let mut early = producer.subscribe(live_join());
	let _fetching = consumer.fetch_group(5, None);
	let req = dynamic.requested_fill_group().now_or_never().unwrap().unwrap();
	req.accept(None).unwrap().expect("a fresh group").finish().unwrap();
	producer
		.create_empty(group::Info { start: 0 })
		.unwrap()
		.finish()
		.unwrap();
	let mut late = producer.subscribe(live_join());
	assert_eq!(drain(&mut early), vec![0]);
	assert_eq!(drain(&mut late), vec![0]);
}

/// A live join on an empty track starts at the first group to arrive, even once that group
/// is evicted before the subscriber reads.
#[test]
#[cfg(feature = "async")]
fn a_live_join_on_an_empty_track_survives_its_first_group_leaving() {
	let producer = untimed_producer();
	let mut behind = producer.subscribe(live_join());
	let write = |key| {
		let mut group = producer.create_empty(group::Info { start: key }).unwrap();
		group
			.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), &b"x"[..]))
			.unwrap();
		group.finish().unwrap();
	};
	write(10);
	elapse(&producer, cache::DEFAULT_EXPIRY + Duration::from_secs(1));
	write(11);
	assert!(!producer.state.read().data.lookup.contains_key(&10), "group 10 evicted");
	write(8);
	assert_eq!(drain(&mut behind), vec![11], "8 starts below the join, at 10");
}

/// A live join takes every group within its max age, whatever a range starting past the
/// edge merged beside it asks for: that one reads from the newest group, which contains its
/// start.
#[test]
#[cfg(feature = "async")]
fn a_buffering_join_merged_with_one_above_the_live_edge_keeps_its_backlog() {
	let mut producer = quiet_track(5);
	let mut ahead = producer.subscribe(replay().with_range(8..));
	let live = Range::from(Start::live(Some(Duration::from_millis(2))));
	let mut behind = producer.subscribe(Subscription::default().with_ranges([live]));
	assert_eq!(producer.subscription().unwrap().ranges, vec![Range::groups(8..), live]);
	assert_eq!(drain(&mut behind), vec![5, 4, 3]);

	for millis in 6..=8 {
		append_at(&mut producer, millis);
	}
	assert_eq!(drain(&mut behind), vec![8, 7, 6]);
	assert_eq!(drain(&mut ahead), vec![8, 7, 6, 5]);
}

/// A join on an untimed track reaching back past every group replays only what the wall
/// clock hasn't made stale.
#[test]
#[cfg(feature = "async")]
fn an_untimed_join_reaching_back_replays_what_is_still_fresh() {
	let mut producer = untimed_producer();
	for _ in 0..5 {
		append_untimed(&mut producer);
		elapse(&producer, Duration::from_secs(1));
	}
	let mut subscriber = producer.subscribe(within(Duration::from_millis(1500), None));
	assert_eq!(drain(&mut subscriber), vec![4, 3]);
}

/// A newest group replaced once its copy aborted is the live edge again.
#[test]
fn a_replaced_newest_group_is_the_live_edge() {
	let producer = track_producer("test", Info::timed());
	write_group(&producer, 0);
	let group = start_at_millis(&producer, 10_000, 10_000).unwrap();
	group.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
	let _group = start_at_millis(&producer, 10_000, 10_000).unwrap();
	let edge = producer.state.read().live_edge(&Servable::ALL).unwrap();
	assert_eq!((edge.key, edge.timestamp.value()), (10_000, 10_000));
}

/// A cold lite-07 copy whose upstream starts it at group 0.
#[cfg(feature = "async")]
fn cold_copy() -> Producer {
	let mut producer = received_producer(Info::timed());
	producer.anchored();
	producer.proven();
	producer.start_resolved(0).unwrap();
	producer
}

/// The largest group upstream reported convicts a group by its own end before anything lands
/// above it, waking a reader that already holds it.
#[test]
#[cfg(feature = "async")]
fn a_reported_largest_expires_a_held_group() {
	let producer = cold_copy();
	let mut subscriber = producer.subscribe(as_session(within(Duration::from_millis(1500), None)));
	let mut open = producer.create_empty(group::Info { start: 0 }).unwrap();
	open.write_frame(Frame::new(Timestamp::from_millis(0).unwrap(), &b"x"[..]))
		.unwrap();
	let Poll::Ready(Ok(Some(mut held))) = subscriber.poll_recv_group(&kio::Waiter::noop()) else {
		panic!("nothing says the group is old yet");
	};
	open.finish_at(1000).unwrap();
	let (woken, waiter) = Flag::waiter();
	assert!(!held.poll_expired(&waiter));
	producer.report_largest(Position::group(4000), false);
	assert!(woken.take(), "the report wakes it");
	assert!(held.poll_expired(&waiter));
}

/// A group's end landing after the report expires it the same, waking a reader that waits on nothing else.
#[test]
#[cfg(feature = "async")]
fn an_end_expires_a_held_group_behind_a_reported_largest() {
	let producer = cold_copy();
	let mut subscriber = producer.subscribe(as_session(within(Duration::from_millis(1500), None)));
	producer.report_largest(Position::group(4000), false);
	let mut open = producer.create_empty(group::Info { start: 0 }).unwrap();
	open.write_frame(Frame::new(Timestamp::from_millis(0).unwrap(), &b"x"[..]))
		.unwrap();
	let Poll::Ready(Ok(Some(mut held))) = subscriber.poll_recv_group(&kio::Waiter::noop()) else {
		panic!("nothing says the group is old yet");
	};
	let (woken, waiter) = Flag::waiter();
	assert!(!held.poll_expired(&waiter));
	open.finish_at(1000).unwrap();
	assert!(woken.take(), "the end wakes it");
	assert!(held.poll_expired(&waiter));
}

/// A reported largest judges nothing where keys say nothing of time, outside a bounded range, or
/// once skipped, and never proves a group fresh.
#[test]
#[cfg(feature = "async")]
fn a_reported_largest_judges_only_by_time_within_the_window() {
	let budget = Duration::from_millis(1500);
	let stale = |producer: &Producer, servable: &Servable, budget: Duration| {
		let state = producer.state.read();
		state.is_stale(0, &state.drift_edge(servable), budget)
	};
	let report = |producer: &Producer| {
		let mut group = producer.create_empty(group::Info { start: 0 }).unwrap();
		group
			.write_frame(Frame::new(Timestamp::from_millis(0).unwrap(), &b"x"[..]))
			.unwrap();
		group.finish_at(1000).unwrap();
		producer.report_largest(Position::group(4000), false);
	};
	let producer = cold_copy();
	report(&producer);
	assert!(stale(&producer, &Servable::ALL, budget));
	assert!(
		!stale(&producer, &Servable::ALL.below(Some(4000)), budget),
		"past the range"
	);
	assert!(
		!stale(&producer, &Servable::ALL, Duration::from_secs(4)),
		"within the budget"
	);
	producer.skip_received(4000..4001);
	assert!(!stale(&producer, &Servable::ALL, budget), "skipped");
	producer.modify().unwrap().forget_drops(4000..4001);
	assert!(
		!stale(&producer, &Servable::ALL, budget),
		"skipped, even once forgotten"
	);

	let sequenced = cold_copy();
	sequenced.starts_at_keys();
	report(&sequenced);
	assert!(!stale(&sequenced, &Servable::ALL, budget), "sequence numbers");
}

/// A group that does not say where it ends is delivered at once while the edge is only reported: one
/// slightly past the budget beats a wait. What already proves it stale still gives it up.
#[test]
#[cfg(feature = "async")]
fn an_unended_group_waits_on_no_reported_edge() {
	let open = |budget: u64| {
		let producer = cold_copy();
		let mut subscription = as_session(within(Duration::from_millis(budget), None));
		subscription.ranges[0].order = Order::Ascending;
		let subscriber = producer.subscribe(subscription);
		producer.report_largest(Position::group(10_000), false);
		write_group(&producer, 0);
		(producer, subscriber)
	};

	// Under a budget shorter than the subscription's grace too.
	for budget in [500, 5000] {
		let (_producer, mut subscriber) = open(budget);
		assert_eq!(drain_groups(&mut subscriber), [0], "budget={budget}");

		let (_producer, subscriber) = open(budget);
		assert_eq!(
			held_next(&mut subscriber.ordered()),
			Some(Ok(0)),
			"budget={budget}: ordered"
		);

		let (_producer, mut subscriber) = open(budget);
		let Poll::Ready(Ok(Some(group))) = subscriber.poll_recv_group_above(None, &kio::Waiter::noop()) else {
			panic!("budget={budget}: ranked");
		};
		assert_eq!(group.start, 0);
	}

	// A closer successor already held proves it stale, and is delivered in its place.
	let (producer, mut subscriber) = open(5000);
	write_group(&producer, 1000);
	assert_eq!(drain_groups(&mut subscriber), [1000]);
	write_group(&producer, 10_000);
	assert_eq!(drain_groups(&mut subscriber), [10_000]);
}

/// A live join on a copy with groups cached takes none of them until upstream answers where the live
/// edge is, whose report then gives up the ones past the budget.
#[test]
#[cfg(feature = "async")]
fn cached_groups_wait_for_the_live_subscription() {
	let mut producer = received_producer(Info::timed());
	producer.anchored();
	producer.proven();
	producer.start_resolved(0).unwrap();
	producer.await_edge();
	for key in [0, 1000, 9000] {
		write_group(&producer, key);
	}
	let mut subscriber = producer.subscribe(as_session(within(Duration::from_secs(5), None)));
	assert_eq!(drain_groups(&mut subscriber), Vec::<u64>::new(), "the edge is unknown");
	producer.report_oldest(Some(Oldest {
		group: 0,
		through: None,
	}));
	producer.report_latest(Some(Latest { through: None }));
	producer.report_largest(Position::group(10_000), false);
	// Group 1000 may reach 9000, but group 0 ended by 1000.
	assert_eq!(drain_groups(&mut subscriber), [9000, 1000]);
}

/// A group below one held waits on the reader's own fill between them, as it does without a reported
/// edge: whatever the fill brings may bound it sooner.
#[test]
#[cfg(feature = "async")]
fn a_fill_below_a_held_group_is_waited_on_behind_a_reported_edge() {
	let mut producer = received_producer(Info::timed());
	producer.anchored();
	producer.proven();
	let requests = producer.requests();
	let mut subscriber = producer.subscribe(as_session(replay().with_range(4000..)));
	producer.start_resolved(4000).unwrap();
	producer.report_largest(Position::group(10_000), false);
	write_group(&producer, 4000);
	assert_eq!(drain_groups(&mut subscriber), [4000]);
	let mut subscription = as_session(within(Duration::from_secs(7), None));
	subscription.ranges[0].order = Order::Ascending;
	subscriber.update(subscription).unwrap();
	assert_eq!(drain_groups(&mut subscriber), Vec::<u64>::new());
	let Poll::Ready(Ok(fill)) = requests.poll_requested_fill(&kio::Waiter::noop()) else {
		panic!("asked below the start");
	};
	write_group(&producer, 0);
	assert_eq!(drain_groups(&mut subscriber), Vec::<u64>::new(), "still owed 1..4000");
	write_group(&producer, 1000);
	assert_eq!(
		drain_groups(&mut subscriber),
		Vec::<u64>::new(),
		"group 0 is stale, 1000 waits"
	);
	drop(fill);
	assert_eq!(drain_groups(&mut subscriber), [1000]);
}

/// A fetched copy's start neither displaces the live departure above it nor outlives a skip.
#[test]
#[cfg(feature = "async")]
fn a_fetched_start_yields_to_a_live_departure_and_a_skip() {
	let stale = |producer: &Producer, key: u64, budget: u64| {
		let state = producer.state.read();
		state.is_stale(key, &state.drift_edge(&Servable::ALL), Duration::from_secs(budget))
	};
	let producer = track_producer("test", Info::timed());
	for key in [0, 20_000, 1_000_000, 1_020_000] {
		write_group(&producer, key);
	}
	producer.modify().unwrap().evict_group(20_000, group::Abort::Evicted);
	for again in [false, true] {
		let group = fetch_group(&producer, 10_000);
		assert!(stale(&producer, 10_000, 100), "again={again}: the departure bounds it");
		group.finish().unwrap();
		producer.modify().unwrap().uncache(10_000);
	}

	let producer = track_producer("test", Info::timed());
	write_group(&producer, 0);
	write_group(&producer, 1_000_000);
	let group = fetch_group(&producer, 10_000);
	assert!(stale(&producer, 0, 500));
	group.skip();
	assert!(!stale(&producer, 0, 500), "a group never produced bounds nothing");

	// Skipped once its abandoned copy left the cache too.
	drop(fetch_group(&producer, 20_000));
	producer.modify().unwrap().uncache(20_000);
	assert!(stale(&producer, 0, 500));
	producer.modify().unwrap().skip_groups(20_000..20_001);
	assert!(!stale(&producer, 0, 500), "skipped out of the cache");
}

/// A live group leaving the cache above an abandoned fetch keeps both starts: the fetch's still bounds
/// the group below it, and the departed one's the keys between them.
#[test]
#[cfg(feature = "async")]
fn a_departure_keeps_a_lower_fetched_bound() {
	let producer = track_producer("test", Info::timed());
	for key in [0, 500_000, 1_000_000] {
		write_group(&producer, key);
	}
	drop(fetch_group(&producer, 10_000));
	drop(fetch_group(&producer, 20_000));
	for key in [10_000, 20_000] {
		producer.modify().unwrap().uncache(key);
	}
	producer.modify().unwrap().evict_group(500_000, group::Abort::Evicted);
	let state = producer.state.read();
	assert_eq!(
		(state.data.stamps.read().unwrap().keys().copied()).collect::<Vec<_>>(),
		[0, 10_000, 500_000, 1_000_000]
	);
	assert!(state.is_stale(0, &state.drift_edge(&Servable::ALL), Duration::from_secs(990)));
}

/// A group received from past its first frame stamps a later frame, which may overlap
/// the next group's start. It has no known start, so it is neither checked nor a bound.
#[test]
fn a_resumed_partial_group_is_neither_checked_nor_a_bound() {
	let producer = track_producer("test", Info::timed());
	start_at_millis(&producer, 0, 1000).unwrap().finish().unwrap();
	let mut partial = producer.create_empty(group::Info { start: 1 }).unwrap();
	partial.start_at(3).unwrap();
	partial
		.write_frame(Frame::new(Timestamp::from_millis(2100).unwrap(), &b"x"[..]))
		.unwrap();
	start_at_millis(&producer, 2, 2000).unwrap().finish().unwrap();
}

/// An untimed track has no timeline, so its groups land in any order.
#[test]
fn an_untimed_track_takes_groups_in_any_order() {
	let producer = untimed_producer();
	for key in [5, 3, 4] {
		let mut group = producer.create_empty(group::Info { start: key }).unwrap();
		group
			.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), &b"x"[..]))
			.unwrap();
	}
}

/// A subscriber reads only its own ranges, whatever another subscriber's widen the
/// aggregate to, in arrival order and in key order alike.
#[test]
#[cfg(feature = "async")]
fn a_subscriber_reads_only_its_own_ranges() {
	let mut producer = track_producer("test", Info::timed());
	let mut everything = producer.subscribe(replay());
	let ranges = [Range::groups(1..3), Range::groups(5..)];
	let mut mine = producer.subscribe(replay().with_ranges(ranges));
	let mut ordered = producer.subscribe(replay().with_ranges(ranges)).ordered();
	for second in 0..7 {
		append_at(&mut producer, second * 1000);
	}
	assert_eq!(drain(&mut everything), vec![6, 5, 4, 3, 2, 1, 0]);
	assert_eq!(drain(&mut mine), vec![6, 5, 2, 1]);
	assert_eq!(drain_ordered(&mut ordered), vec![1, 2, 5, 6]);
}

/// Replacing the ranges re-offers what the old ones held back, and a live join starts at
/// the latest group as of the update, not the subscribe.
#[test]
#[cfg(feature = "async")]
fn replaced_ranges_resolve_again() {
	let mut producer = track_producer("test", Info::timed());
	let mut subscriber = producer.subscribe(replay().with_range(0..2));
	for second in 0..4 {
		append_at(&mut producer, second * 1000);
	}
	assert_eq!(drain(&mut subscriber), vec![1, 0]);

	subscriber.update(replay().with_range(0..)).unwrap();
	assert_eq!(
		drain(&mut subscriber),
		vec![3, 2],
		"held back, now in range, newest first"
	);

	// The latest group is 3 now, so the join starts there.
	let mut late = producer.subscribe(replay().with_range(..1));
	assert_eq!(drain(&mut late), vec![0]);
	late.update(live_join()).unwrap();
	assert_eq!(drain(&mut late), vec![3]);
	append_at(&mut producer, 4000);
	assert_eq!(drain(&mut late), vec![4]);
}

/// A cap moving beside fixed ranges owes, of every cached group, exactly what was owed and
/// is still admitted, and what is newly admitted: what the cap gains is owed where the
/// cache holds a group now, and what it loses is cut from what is owed.
#[test]
fn a_moving_cap_owes_what_it_newly_admits() {
	let seed = std::cell::Cell::new(0x2545_f491_4f6c_dd1d_u64);
	let next = |bound: u64| {
		let mut x = seed.get();
		x ^= x << 13;
		x ^= x >> 7;
		x ^= x << 17;
		seed.set(x);
		x % bound
	};
	let at = |millis| Timestamp::from_millis(millis).unwrap();
	const KEYS: u64 = 40;
	let mut owed = 0;
	for round in 0..150 {
		let producer = track_producer("test", Info::timed());
		// One open range, and fixed ranges around and above where the feed starts.
		let ranges = std::iter::once(Range {
			start: crate::track::Start::Time(next(KEYS)),
			end: None,
			..Default::default()
		})
		.chain((0..1 + next(6)).map(|_| {
			let start = next(KEYS);
			Range::groups(start..start + 1 + next(3))
		}));
		let mut subscriber = producer.subscribe(Subscription::default().with_ranges(ranges));
		let mut groups = Vec::new();
		for step in 0..30 {
			let key = next(KEYS);
			match next(5) {
				0 | 1 => {
					if let Ok(mut group) = producer.create_empty(group::Info { start: key }) {
						if next(2) == 0 {
							group
								.write_frame(Frame::new(at(key * 20), bytes::Bytes::from_static(b"x")))
								.unwrap();
						}
						groups.push(group);
					}
				}
				2 => {
					if let Some(group) = groups.iter_mut().find(|group| group.start == key)
						&& group.handle().timestamp().is_none()
					{
						let _ = group.write_frame(Frame::new(at(key * 20), bytes::Bytes::from_static(b"x")));
					}
				}
				3 => match next(4) {
					// The cap moves, and now and then lifts.
					0 => subscriber.set_range(..),
					_ => subscriber.set_range(..next(KEYS + 1)),
				},
				_ => {
					// Read now and then, so the walk passes groups and owes them again.
					let _ = subscriber.poll_recv_group(&kio::Waiter::noop());
				}
			}
			let Inner::Plain(cursor) = &mut subscriber.inner else {
				unreachable!("a local subscriber reads its own cursor");
			};
			cursor.sync();
			let (before, was, primed) = (
				cursor.filter.admitted.runs(),
				cursor.filter.owed.clone(),
				cursor.filter.admitted_at.is_some(),
			);
			cursor.admit();
			let now = cursor.filter.admitted.runs();
			let held = |runs: &[ops::RangeInclusive<u64>], key: u64| runs.iter().any(|run| run.contains(&key));
			let cached: Vec<u64> = cursor.state.read().data.lookup.keys().copied().collect();
			for key in cached {
				let expected = primed && held(&now, key) && (was.contains(&key) || !held(&before, key));
				assert_eq!(
					cursor.filter.owed.contains(&key),
					expected,
					"round {round} step {step}: group {key}, admitted {before:?} then {now:?}, owed {was:?}"
				);
				owed += usize::from(expected);
			}
			for run in cursor.filter.owed.iter() {
				assert!(
					cursor.filter.admitted.overlapping(run.clone()) == vec![run.clone()],
					"round {round} step {step}: owed {run:?} beyond {now:?}"
				);
			}
		}
	}
	assert!(owed > 100, "only {owed} groups owed");
}

/// A narrow reader under an open aggregate passes the groups outside its range holding
/// nothing for them, however many arrive, and widening its ranges still serves the
/// ones the cache holds in the new span, newest first and once each.
#[test]
#[cfg(feature = "async")]
fn a_narrow_reader_holds_nothing_for_excluded_groups() {
	let producer = track_producer("test", Info::timed());
	let _wide = producer.subscribe(replay());
	let mut narrow = producer.subscribe(replay().with_range(0..2));
	for key in 0..1000 {
		producer
			.create_empty(group::Info { start: key })
			.unwrap()
			.finish()
			.unwrap();
	}
	assert_eq!(drain(&mut narrow), vec![1, 0]);
	let Inner::Plain(cursor) = &narrow.inner else {
		unreachable!()
	};
	assert!(cursor.filter.owed.is_empty(), "nothing owed for excluded groups");
	assert_eq!(cursor.filter.admitted.runs().len(), 1, "only the range is kept");

	narrow
		.update(replay().with_ranges([Range::groups(0..2), Range::groups(5..8)]))
		.unwrap();
	assert_eq!(drain(&mut narrow), vec![7, 6, 5]);
	narrow.set_range(..9);
	narrow.update(replay().with_range(0..)).unwrap();
	assert_eq!(drain(&mut narrow), vec![8, 4, 3, 2]);
	narrow.set_range(..);
	assert_eq!(drain(&mut narrow), (9..1000).rev().collect::<Vec<_>>());
}

/// Lowering the floor re-offers the cached groups the arrival walk passed below it,
/// as widening any range does.
#[test]
#[cfg(feature = "async")]
fn a_lowered_floor_reoffers_what_arrived_below_it() {
	let mut producer = track_producer("test", Info::timed());
	for second in 0..6 {
		append_at(&mut producer, second * 1000);
	}
	let mut subscriber = producer.subscribe(replay().with_range(5..));
	assert_eq!(drain(&mut subscriber), vec![5]);

	subscriber.update(replay().with_range(2..)).unwrap();
	assert_eq!(
		drain(&mut subscriber),
		vec![4, 3, 2],
		"passed below the floor, now in range"
	);
	subscriber.update(replay().with_range(0..)).unwrap();
	assert_eq!(drain(&mut subscriber), vec![1, 0]);

	// Raising and lowering it again re-offers only what is cached in between, and
	// nothing already served goes out twice.
	subscriber.update(replay().with_range(4..)).unwrap();
	assert_eq!(drain(&mut subscriber), Vec::<u64>::new());
	subscriber.update(replay().with_range(0..)).unwrap();
	assert_eq!(drain(&mut subscriber), Vec::<u64>::new());
	append_at(&mut producer, 6000);
	assert_eq!(drain(&mut subscriber), vec![6]);
}

/// Lowering a reader's local floor offers the cached groups below the old one that it
/// passed over, in its order, and never a group twice.
#[test]
#[cfg(feature = "async")]
fn a_lowered_range_reoffers_the_unread_cached_groups() {
	let mut producer = track_producer("test", Info::timed());
	for second in 0..6 {
		append_at(&mut producer, second * 1000);
	}
	let mut subscriber = producer.subscribe(replay()).with_range(4..);
	assert_eq!(drain(&mut subscriber), vec![5, 4]);

	let mut subscriber = subscriber.with_range(1..);
	assert_eq!(drain(&mut subscriber), vec![3, 2, 1], "passed below the floor");
	let mut subscriber = subscriber.with_range(..=1);
	assert_eq!(drain(&mut subscriber), vec![0], "the floor and the cap both assign");
	let mut subscriber = subscriber.with_range(..);
	assert_eq!(drain(&mut subscriber), Vec::<u64>::new(), "nothing goes out twice");
	append_at(&mut producer, 6000);
	assert_eq!(drain(&mut subscriber), vec![6]);
}

/// Only the keys a subscriber asked for are named dropped to it.
#[test]
#[cfg(feature = "async")]
fn drops_are_named_only_within_the_ranges() {
	let producer = track_producer("test", Info::timed());
	// Held, so each range's time start names its own group.
	write_group(&producer, 2);
	write_group(&producer, 6);
	let mut subscriber = producer.subscribe(replay().with_ranges([Range::groups(2..4), Range::groups(6..8)]));
	for keys in [0..2, 3..6, 7..10] {
		producer.drop_groups(keys);
	}
	let waiter = kio::Waiter::noop();
	let mut dropped = Vec::new();
	while let Poll::Ready(range) = subscriber.poll_drop(&waiter) {
		dropped.push(range);
	}
	assert_eq!(dropped, vec![(3..4, Hole::Drop), (7..8, Hole::Drop)]);
}

/// A received stale run settles at once only a live reader no wider than the budget it was
/// judged under, wherever its range ends; any other reader, history or one a local cap keeps
/// from the groups above included, treats it as unknown. A skip settles every reader.
#[test]
#[cfg(feature = "async")]
fn a_received_stale_drop_settles_only_the_readers_it_covers() {
	let producer = track_producer("test", Info::timed());
	// A received copy's serving session keeps a handler, so an unsettled run is asked
	// rather than given up as unfillable.
	let _dynamic = producer.requests();
	let budget = Duration::from_millis(500);
	let reader = |max: Duration, last: Option<u64>| producer.subscribe(within(max, last));
	let mut covering = reader(budget, None);
	let mut narrower = reader(Duration::from_millis(100), None);
	let mut wider = reader(Duration::from_secs(5), None);
	let mut history = producer.subscribe(Subscription::default().with_range(0..));
	let mut bounded = reader(budget, Some(4));
	let mut capped = reader(budget, None).with_range(..5);
	write_group(&producer, 3);
	let mut above = Subscription::default().with_ranges([Range::from(Start::live(Some(budget)))]);
	above.placed = [(0, 3)].into();
	let mut above = producer.subscribe(above);
	producer.give_up(1..3, Hole::stale(budget));
	producer.skip_groups(4..5);
	let waiter = kio::Waiter::noop();
	let dropped = |subscriber: &mut Subscriber| {
		let mut runs = Vec::new();
		while let Poll::Ready(run) = subscriber.poll_drop(&waiter) {
			runs.push(run);
		}
		runs
	};
	let settled = vec![(1..3, Hole::stale(budget)), (4..5, Hole::Skip)];
	assert_eq!(dropped(&mut covering), settled);
	assert_eq!(dropped(&mut narrower), settled, "a narrower budget is settled too");
	assert_eq!(dropped(&mut wider), [(4..5, Hole::Skip)], "a wider budget waits");
	assert_eq!(dropped(&mut history), [(4..5, Hole::Skip)], "so does history");
	assert_eq!(
		dropped(&mut capped),
		[(4..5, Hole::Skip)],
		"a capped reader may judge otherwise"
	);
	assert_eq!(dropped(&mut bounded), settled, "a range's end hides nothing");
	assert_eq!(
		dropped(&mut above),
		[(4..5, Hole::Skip)],
		"the stale run is outside its range"
	);
}

/// The group streams and a stale drop are unordered, so a drop may reach the copy before the
/// groups it rests on. A reader capped where the upstream judged sees the same groups above
/// the run, so it takes the verdict instead of fetching a group the groups above would
/// still convict. A reader capped elsewhere may see other groups above the run. One whose
/// range merely ends there is judged against every group, so it needs no match. Mirrors JS.
#[test]
#[cfg(feature = "async")]
fn a_received_stale_drop_settles_a_reader_capped_where_the_upstream_judged_it() {
	let producer = track_producer("test", Info::timed());
	let _dynamic = producer.requests();
	let budget = Duration::from_millis(500);
	// Only group 0 is held: the groups above the run have not arrived.
	write_group(&producer, 0);
	let reader = |max: Duration, cap: u64| producer.subscribe(within(max, None)).with_range(..cap);
	let mut same = reader(budget, 4);
	let mut narrower = reader(Duration::from_millis(100), 4);
	let mut wider = reader(Duration::from_secs(5), 4);
	let mut lower = reader(budget, 3);
	let mut higher = reader(budget, 5);
	// Without a cap there is none to match, wherever its range ends.
	let mut open = producer.subscribe(within(budget, None));
	let mut bounded = producer.subscribe(within(budget, 2));
	let verdict = Hole::stale(budget).capped(Some(4));
	producer.give_up(1..3, verdict.clone());
	let waiter = kio::Waiter::noop();
	assert_eq!(same.poll_drop(&waiter), Poll::Ready((1..3, verdict.clone())));
	assert_eq!(narrower.poll_drop(&waiter), Poll::Ready((1..3, verdict.clone())));
	assert_eq!(open.poll_drop(&waiter), Poll::Ready((1..3, verdict.clone())));
	assert_eq!(bounded.poll_drop(&waiter), Poll::Ready((1..3, verdict)));
	for (name, subscriber) in [
		("a wider budget", &mut wider),
		("a lower cap", &mut lower),
		("a higher cap", &mut higher),
	] {
		assert!(subscriber.poll_drop(&waiter).is_pending(), "{name} still asks");
	}
}

/// A received stale run in a reader's live range settles it only once a group arriving places its
/// joins: until then the reader has started nowhere, so the run may lie outside what it reads.
#[test]
#[cfg(feature = "async")]
fn a_stale_run_settles_once_the_joins_are_placed() {
	let producer = track_producer("test", Info::timed());
	// An unsettled run is asked of a handler rather than given up as unfillable.
	let _dynamic = producer.requests();
	let budget = Duration::from_millis(500);
	// Neither join is placed before a group arrives: the first then reaches back to group 0
	// through 5, and the open one lands on the group that arrived.
	let first = Range {
		start: Start::live(Some(budget)),
		end: Some(5),
		..Default::default()
	};
	let open = Range::from(Start::live(Some(budget)));
	let mut reader = producer.subscribe(Subscription::default().with_ranges([first, open]));
	producer.give_up(5..6, Hole::stale(budget));
	let waiter = kio::Waiter::noop();
	assert!(reader.poll_drop(&waiter).is_pending(), "no join is placed");
	let _group = producer.create_empty(group::Info { start: 6 }).unwrap();
	assert_eq!(reader.poll_drop(&waiter), Poll::Ready((5..6, Hole::stale(budget))));
}

/// A run asked of a fill before the track's stale drop settles it is no longer owed once the
/// drop is reported: the fill's late answer is not handed out after it.
#[test]
#[cfg(feature = "async")]
fn a_reported_stale_run_is_not_filled_later() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let budget = Duration::from_millis(500);
	let first = Range {
		start: Start::live(Some(budget)),
		end: Some(5),
		..Default::default()
	};
	let open = Range::from(Start::live(Some(budget)));
	let mut reader = producer.subscribe(Subscription::default().with_ranges([first, open]));
	producer.give_up(5..6, Hole::stale(budget));
	let noop = kio::Waiter::noop();
	assert!(reader.poll_drop(&noop).is_pending());
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&noop) else {
		panic!("the unsettled run is asked of a fill");
	};
	let _group = producer.create_empty(group::Info { start: 6 }).unwrap();
	assert_eq!(reader.poll_drop(&noop), Poll::Ready((5..6, Hole::stale(budget))));
	write_filled(fill.accept(5, None), 5);
	drop(fill);
	assert!(!drain_groups(&mut reader).contains(&5), "5 was reported dropped");
}

/// Lifting only the cap can settle a drop that landed before, so the fill asked under it is
/// withdrawn as the drop is reported.
#[test]
#[cfg(feature = "async")]
fn a_stale_run_a_lifted_cap_settles_is_not_filled_later() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let budget = Duration::from_millis(500);
	let _group = producer.create_empty(group::Info { start: 6 }).unwrap();
	producer.give_up(5..6, Hole::stale(budget));
	let mut reader = producer.subscribe(within(budget, None)).with_range(..6);
	let noop = kio::Waiter::noop();
	assert!(reader.poll_drop(&noop).is_pending(), "nothing above 5 is seen");
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&noop) else {
		panic!("the unsettled run is asked of a fill");
	};
	reader.set_range(..);
	assert_eq!(reader.poll_drop(&noop), Poll::Ready((5..6, Hole::stale(budget))));
	// In order, so no skip lands that has the reader look at its drops again.
	for key in 0..=5 {
		write_filled(fill.accept(key, None), key);
	}
	drop(fill);
	assert!(!drain_groups(&mut reader).contains(&5), "5 was reported dropped");
}

/// Expanding the local cap reveals a drop with no track write. An unchanged poll
/// by another task must also arm that task for the next drop.
#[test]
fn a_parked_drop_scan_follows_the_cap_and_waiter() {
	let producer = track_producer("test", Info::timed());
	let mut reader = producer.subscribe(replay().with_range(0..));
	producer.skip_groups(2..3);
	reader.set_range(0..2);
	let noop = kio::Waiter::noop();
	assert!(reader.poll_queued_drop(&noop).is_pending());
	reader.set_range(0..4);
	assert_eq!(reader.poll_queued_drop(&noop), Poll::Ready((2..3, Hole::Skip)));
	assert!(reader.poll_queued_drop(&noop).is_pending());
	let (flag, waiter) = Flag::waiter();
	assert!(reader.poll_queued_drop(&waiter).is_pending());
	assert!(!flag.take());
	producer.skip_groups(3..4);
	assert!(flag.take());
	assert_eq!(reader.poll_queued_drop(&waiter), Poll::Ready((3..4, Hole::Skip)));
}

/// A probe can ask a fill and hear its refusal even when a queue-only poll has
/// already seen the current track version.
#[test]
fn a_parked_drop_scan_still_probes_and_hears_a_fill() {
	let mut producer = track_producer("test", Info::timed());
	let requests = producer.requests();
	producer.start_at(1).unwrap();
	write_group(&producer, 1);
	let mut reader = producer.subscribe(replay().with_range(0..));
	let (flag, waiter) = Flag::waiter();
	assert!(reader.poll_queued_drop(&waiter).is_pending());
	assert!(requests.poll_requested_fill(&waiter).is_pending());
	assert!(reader.poll_drop(&waiter).is_pending());
	let Poll::Ready(Ok(Some(fill))) = requests.poll_requested_fill(&waiter) else {
		panic!("the probe asks for group 0");
	};
	assert!(reader.poll_drop(&waiter).is_pending());
	flag.take();
	fill.refuse_groups(0..1, Error::Stream(StreamError::NotFound));
	assert!(flag.take());
	assert!(matches!(reader.poll_drop(&waiter), Poll::Ready((run, _)) if run == (0..1)));
}

/// A queue-only poll, which judges no drift, still reports the received stale runs the
/// last probing poll found settled, rather than forgetting them until the next probe.
#[test]
#[cfg(feature = "async")]
fn a_queued_drop_poll_keeps_the_last_drift() {
	let producer = track_producer("test", Info::timed());
	let budget = Duration::from_millis(500);
	// Held above the runs, so the join reaching back past it reads every group above them.
	write_group(&producer, 4);
	let mut subscriber = producer.subscribe(within(budget, None));
	producer.give_up(1..2, Hole::stale(budget));
	producer.give_up(3..4, Hole::stale(budget));
	let waiter = kio::Waiter::noop();
	assert_eq!(subscriber.poll_drop(&waiter), Poll::Ready((1..2, Hole::stale(budget))));
	assert_eq!(
		subscriber.poll_queued_drop(&waiter),
		Poll::Ready((3..4, Hole::stale(budget)))
	);
	assert!(subscriber.poll_queued_drop(&waiter).is_pending());
}

#[test]
fn recovery_waits_for_a_successors_first_frame() {
	let producer = track_producer("test", Info::timed());
	producer.received();
	let _requests = producer.requests();
	let mut reader = producer.subscribe(within(Duration::from_millis(6500), None));
	write_group(&producer, 9000);
	assert_eq!(drain_groups(&mut reader), [9000]);
	let mut next = producer.create_empty(group::Info { start: 2000 }).unwrap();
	assert_eq!(drain_groups(&mut reader), [2000]);
	write_group(&producer, 1000);
	assert!(drain_groups(&mut reader).is_empty());
	next.write_frame(Frame::new(Timestamp::from_millis(2000).unwrap(), &b"x"[..]))
		.unwrap();
	next.finish().unwrap();
	assert!(drain_groups(&mut reader).is_empty());
	reader.update(within(Duration::from_secs(10), None)).unwrap();
	assert_eq!(drain_groups(&mut reader), [1000]);
}

/// A finished group that landed since the reader joined waits on no successor's first frame: a
/// default reader gets it however many newer ones overtook it.
#[test]
#[cfg(feature = "async")]
fn a_landed_group_waits_on_no_successors_first_frame() {
	let producer = track_producer("test", Info::timed());
	producer.received();
	let _requests = producer.requests();
	let mut reader = producer.subscribe(None);
	write_group(&producer, 1000);
	assert_eq!(drain_groups(&mut reader), [1000]);
	write_group(&producer, 2000);
	let _pending = producer.create_empty(group::Info { start: 3000 }).unwrap();
	write_group(&producer, 9000);
	let mut read = drain_groups(&mut reader);
	read.sort_unstable();
	assert_eq!(read, [2000, 9000]);
}

/// A stale run that settled a reader is no verdict once the reader's budget widens past
/// the one it was judged under: the wider reader asks a fill for it, as one that was
/// always that wide does.
#[test]
#[cfg(feature = "async")]
fn a_widened_budget_asks_a_fill_for_a_stale_run() {
	let mut producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	producer.start_at(3).unwrap();
	write_group(&producer, 3);
	let budget = Duration::from_millis(500);
	producer.give_up(0..3, Hole::stale(budget));
	let narrow = within(budget, None);
	let mut subscriber = producer.subscribe(narrow.clone());
	let waiter = kio::Waiter::noop();
	assert_eq!(drain_groups(&mut subscriber), [3]);
	assert!(
		dynamic.poll_requested_fill(&waiter).is_pending(),
		"the stale run settles the reader"
	);

	subscriber.update(narrow.with_max(Duration::from_secs(60))).unwrap();
	assert!(subscriber.poll_next_group(&waiter).is_pending());
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("the wider budget asks for the stale run");
	};
	assert_eq!((fill.start().group, fill.end()), (0, 3));
}

/// A fill's OLD answer under the publisher's max age binds every reader, so the track holds
/// it as a stale verdict under that age rather than a loss for good: the readers waiting now
/// are refused, a later reader no wider is settled without asking, and once the verdict is
/// forgotten, as a new upstream subscription or the drop set's expiry window forgets one, a
/// reader asks again. Mirrors JS.
#[test]
#[cfg(feature = "async")]
#[expect(clippy::single_range_in_vec_init, reason = "the forgotten runs are a set, here one")]
fn a_fills_old_answer_under_the_max_age_is_held_until_forgotten() {
	let max_age = Duration::from_secs(10);
	let mut producer = track_producer("test", Info::timed().with_max_age(max_age));
	let dynamic = producer.requests();
	producer.start_at(3).unwrap();
	write_group(&producer, 3);
	// No subscription feeds the copy, so nothing below the start arrives but what a fill does.
	producer.set_fed(Fed::none());
	let terms = || {
		Subscription::default()
			.with_ranges([Range::groups(0..)])
			.with_max(Duration::from_secs(60))
	};
	let mut subscriber = producer.subscribe(terms());
	let waiter = kio::Waiter::noop();
	assert_eq!(drain_groups(&mut subscriber), [3]);
	// A reader of the run alone, which the verdict does not settle, waits on the same fill.
	let mut bounded = producer.subscribe(terms().with_ranges([Range::groups(0..3)]));
	assert!(drain_groups(&mut bounded).is_empty());
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("a fill is asked below the start");
	};
	fill.reject_groups(0..3, Error::Stream(StreamError::Old));
	drop(fill);
	assert_eq!(drained_drops(&mut subscriber), [(0, 3)]);
	assert_eq!(
		drained_drops(&mut bounded),
		[(0, 3)],
		"the readers waiting now are refused"
	);
	assert!(dynamic.poll_requested_fill(&waiter).is_pending());
	assert_eq!(
		producer.state.read().data.drops.map.get(&0),
		Some(&Hole::stale(max_age)),
		"held under the max age, which a widening reverses"
	);

	let mut later = producer.subscribe(terms());
	assert_eq!(drain_groups(&mut later), [3]);
	assert_eq!(drained_drops(&mut later), [(0, 3)]);
	assert!(
		dynamic.poll_requested_fill(&waiter).is_pending(),
		"the verdict is not asked again"
	);

	assert_eq!(producer.supersede_stale(), RangeSet::from_iter([0..3]));
	let mut again = producer.subscribe(terms());
	assert_eq!(drain_groups(&mut again), [3]);
	assert!(
		matches!(dynamic.poll_requested_fill(&waiter), Poll::Ready(Ok(Some(_)))),
		"a forgotten verdict is asked again"
	);
}

/// A received stale run settles only a reader no wider than the budget it was judged under
/// that sees every group above it: a locally capped reader or a wider one asks a fill for the run
/// instead, since the subscription that dropped it never delivers it. Group 3 is received,
/// so the readers have a newest group to judge against. Mirrors JS.
#[test]
#[cfg(feature = "async")]
fn a_received_stale_run_settles_only_a_reader_that_sees_everything_above_it() {
	let producer = track_producer("test", Info::timed());
	producer.received();
	producer.anchored();
	let dynamic = producer.requests();
	let budget = Duration::from_millis(500);
	producer.give_up(0..2, Hole::stale(budget));
	// Its frame is the live edge a join measures from.
	write_group(&producer, 3);
	let reader = |max: Duration, last: Option<u64>| producer.subscribe(within(max, last));
	let waiter = kio::Waiter::noop();
	let mut open = reader(budget, None);
	assert_eq!(open.poll_drop(&waiter), Poll::Ready((0..2, Hole::stale(budget))));
	assert_eq!(drain_groups(&mut open), [3]);
	assert!(dynamic.poll_requested_fill(&waiter).is_pending(), "nothing is asked");

	let mut bounded = reader(budget, Some(1));
	assert_eq!(bounded.poll_drop(&waiter), Poll::Ready((0..2, Hole::stale(budget))));
	assert!(
		dynamic.poll_requested_fill(&waiter).is_pending(),
		"nor for a bounded one"
	);

	let mut capped = reader(budget, None).with_range(..2);
	assert!(
		capped.poll_recv_group(&waiter).is_pending(),
		"it still wants the groups"
	);
	let mut wider = reader(Duration::from_secs(5), None);
	assert_eq!(drain_groups(&mut wider), [3]);
	assert!(wider.poll_drop(&waiter).is_pending(), "it still wants the groups");
	let mut asked = Vec::new();
	while let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) {
		asked.push((fill.start().group, fill.end()));
	}
	assert_eq!(asked, [(0, 2)], "one fill, which both join");
}

/// A received stale run starting in a hole between a reader's ranges settles the part of it
/// inside a later range: that piece is reported, while the keys in the hole are none of the
/// reader's. Mirrors JS.
#[test]
#[cfg(feature = "async")]
fn a_stale_run_from_a_hole_settles_its_part_in_a_later_range() {
	let producer = track_producer("test", Info::timed());
	producer.received();
	producer.anchored();
	let _dynamic = producer.requests();
	write_group(&producer, 20);
	let budget = Duration::from_millis(500);
	let join = |end| Range {
		start: Start::live(Some(budget)),
		end,
		..Default::default()
	};
	// Placed at 0 through 3, and from 10 on.
	let mut placed = Subscription::default().with_ranges([join(Some(3)), join(None)]);
	placed.placed = [(0, 0), (1, 10)].into();
	let mut reader = producer.subscribe(placed);
	producer.give_up(5..12, Hole::stale(budget));
	let waiter = kio::Waiter::noop();
	assert_eq!(reader.poll_drop(&waiter), Poll::Ready((10..12, Hole::stale(budget))));
	assert!(reader.poll_drop(&waiter).is_pending(), "nothing in the hole");
}

/// A received stale run over history and a live join settles the part under the join's budget:
/// that part is reported and asked of no fill, while the history is still asked. Mirrors JS.
#[test]
#[cfg(feature = "async")]
fn a_stale_run_settles_a_live_join_beside_history() {
	// The history ends short of the join, or meets it.
	for (last, asked) in [(1, None), (3, Some(2..4))] {
		let producer = track_producer("test", Info::timed());
		producer.received();
		producer.anchored();
		let dynamic = producer.requests();
		let budget = Duration::from_secs(1);
		let mut ranges =
			Subscription::default().with_ranges([Range::groups(0..last + 1), Range::from(Start::live(Some(budget)))]);
		ranges.placed = [(1, 4)].into();
		let mut reader = producer.subscribe(ranges);
		write_group(&producer, 0);
		write_group(&producer, 1);
		write_group(&producer, 6);
		producer.give_up(2..6, Hole::stale(budget));
		let waiter = kio::Waiter::noop();
		assert_eq!(drain(&mut reader), [6, 1, 0], "history through {last}");
		assert_eq!(
			reader.poll_drop(&waiter),
			Poll::Ready((4..6, Hole::stale(budget))),
			"history through {last}"
		);
		assert!(reader.poll_drop(&waiter).is_pending(), "history through {last}");
		let fill = match dynamic.poll_requested_fill(&waiter) {
			Poll::Ready(Ok(Some(fill))) => Some(fill.start().group..fill.end()),
			_ => None,
		};
		assert_eq!(fill, asked, "history through {last}");
	}
}

/// A wider coverage settling a received stale run wholly below a reader's floor owes
/// nothing, rather than a run read backwards from the floor.
#[test]
#[cfg(feature = "async")]
fn a_stale_run_below_the_floor_settles_nothing() {
	let producer = track_producer("test", Info::timed());
	producer.received();
	let _dynamic = producer.requests();
	let budget = Duration::from_millis(500);
	// The open range starts above the floor, so widening it to every group settles a run
	// from below the floor up.
	let mut reader = producer
		.subscribe(Subscription::default().with_ranges([Range::groups(0..2), Range::groups(12..)]))
		.with_range(9..);
	producer.give_up(1..2, Hole::stale(budget));
	// A cached group, so a run read backwards would panic looking it up.
	write_group(&producer, 12);
	let waiter = kio::Waiter::noop();
	assert!(reader.poll_drop(&waiter).is_pending(), "the run is below the floor");
	reader
		.update(Subscription::default().with_ranges([Range::groups(0..)]))
		.unwrap();
	assert!(
		reader.poll_drop(&waiter).is_pending(),
		"the run is still below the floor"
	);
}

/// A fill taken before the last handler closed still answers an unsettled stale run: a
/// reader that asks afterwards joins it while it runs, and reads its groups from the cache
/// once it is done.
#[test]
#[cfg(feature = "async")]
fn a_taken_fill_answers_an_unsettled_stale_run_after_its_handler_closes() {
	let producer = track_producer("test", Info::timed());
	producer.received();
	let dynamic = producer.requests();
	let budget = Duration::from_millis(500);
	producer.give_up(0..2, Hole::stale(budget));
	producer.give_up(4..6, Hole::stale(budget));
	// Stops at 2, though the upstream judged 0..2 against what is above it: the run is
	// unknown to it.
	let reader = || {
		producer.subscribe(
			Subscription::default()
				.with_ranges([Range::groups(0..2)])
				.with_max(budget),
		)
	};
	let waiter = kio::Waiter::noop();
	let mut first = reader();
	assert!(first.poll_recv_group(&waiter).is_pending());
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("the unsettled stale run is asked for");
	};
	assert_eq!((fill.start().group, fill.end()), (0, 2));
	drop(dynamic);
	let mut joined = reader();
	assert!(joined.poll_recv_group(&waiter).is_pending(), "it joins the taken fill");
	for key in 0..2 {
		let mut group = fill.accept(key, None).unwrap().expect("a fresh group");
		group
			.write_frame(Frame::new(Timestamp::from_millis(key).unwrap(), &b"x"[..]))
			.unwrap();
		group.finish().unwrap();
	}
	drop(fill);
	let mut late = reader();
	for subscriber in [&mut first, &mut joined, &mut late] {
		let mut got = drain_groups(subscriber);
		got.sort_unstable();
		assert_eq!(got, [0, 1]);
		assert!(matches!(subscriber.poll_recv_group(&waiter), Poll::Ready(Ok(None))));
	}
}

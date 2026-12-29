//! Groups a new feed lapses past the max age.

use super::*;

/// A lite-07 copy nothing feeds, of a track whose publisher keeps groups for `max_age`, holding
/// groups 0 and 1000 whole.
fn unfed_copy(max_age: impl Into<Option<Duration>>) -> Producer {
	let mut producer = received_producer(Info::timed().with_max_age(max_age));
	producer.anchored();
	producer.proven();
	producer.start_resolved(0).unwrap();
	producer.set_fed(Fed::none());
	for key in [0, 1000] {
		land(&producer, key);
	}
	producer
}

/// A read of groups 0 through `end`, placed at 0 as a lite-07 Position is.
fn placed_through(end: u64) -> Subscription {
	let mut subscription = Subscription::default().with_range(0..end + 1);
	subscription.placed = [(0, 0)].into();
	subscription
}

/// A closed copy leaves a new read of a group past the publisher's max age to upstream, whether a
/// successor or its own arrival dates it, but still serves a read that reached it in time.
#[test]
fn a_closed_copy_answers_only_within_the_max_age() {
	const SECOND: Duration = Duration::from_secs(1);
	for (max_age, at_once) in [(None, true), (Some(SECOND), true), (Some(Duration::ZERO), false)] {
		let producer = unfed_copy(max_age);
		// Skipped, so the bounded read below is owed nothing between the groups.
		producer.skip_groups(1..1000);
		let (weak, consumer) = (producer.weak(), producer.consume());
		drop(producer.finish().unwrap());
		assert!(!crate::model::weak_cache::WeakEntry::is_live(&weak), "the copy closed");
		let answers = |label: &str, expected: bool| {
			for key in [0, 1000] {
				let answered = weak.answers(Read::Fetch(key), true);
				assert_eq!(answered, expected, "{max_age:?}, {label}: a fetch of {key}");
			}
			let read = placed_through(1000);
			let answered = weak.answers(Read::Subscribe(&read), true);
			assert_eq!(answered, expected, "{max_age:?}, {label}: a bounded read");
		};
		answers("at once", at_once);
		let pool = consumer.with_state(|state| state.unwrap().read().cache.pool().clone());
		pool.step(SECOND - Duration::from_millis(1));
		answers("just before", at_once);
		pool.step(Duration::from_millis(1));
		answers("after", max_age.is_none());

		// Nothing could ask for it again, so a read already here takes what the copy holds.
		let mut fetch = consumer.fetch_group(1000, None);
		let Poll::Ready(Ok(group)) = kio::Task::poll(&mut *fetch, &kio::Waiter::noop()) else {
			panic!("{max_age:?}: the group held is served");
		};
		assert_eq!(group.start, 1000);
	}
}

/// A new feed marks every group that sat unfed past the max age, not only the newest: an older one
/// is as unknown at the publisher, so a new read of either asks upstream. One a feed already
/// reaches past is judged by that feed instead.
#[test]
fn a_new_feed_lapses_every_group_past_the_max_age() {
	const SECOND: Duration = Duration::from_secs(1);
	for (age, fed, lapsed) in [(SECOND, false, true), (SECOND / 2, false, false), (SECOND, true, false)] {
		let producer = unfed_copy(SECOND);
		if fed {
			producer.set_fed(Fed::Groups(std::iter::once(0..u64::MAX).collect()));
		}
		elapse(&producer, age);
		producer.set_fed(Fed::All);
		for key in [0, 1000] {
			let marked = producer.state.read().data.lookup[&key].lapsed;
			assert_eq!(marked, lapsed, "group {key} after {age:?}, fed={fed}");
		}
	}
}

/// A read resumes a copy that sat unfed. If the new feed aborts before it can replace
/// the expired group, the reader can drain only the fresh successor.
#[test]
fn an_aborted_feed_leaves_no_lapsed_group_to_drain() {
	let age = Duration::from_secs(1);
	let producer = unfed_copy(age);
	elapse(&producer, age);
	let mut reader = producer.subscribe(Subscription::default().with_range(1000..));
	producer.set_fed(Fed::All);
	land(&producer, 2000);
	producer.abort(Error::Stream(StreamError::Cancel)).unwrap();
	assert_eq!(drain_groups(&mut reader), [2000]);
}

/// A bounded feed can fail without another subscription ever replacing it.
#[test]
fn a_bounded_feed_checks_for_lapses_when_it_aborts() {
	let age = Duration::from_secs(1);
	let producer = unfed_copy(age);
	producer.set_fed(Fed::Groups(std::iter::once(0..1001).collect()));
	let mut reader = producer.subscribe(Subscription::default().with_range(1000..));
	elapse(&producer, age);
	producer.abort(Error::Stream(StreamError::Cancel)).unwrap();
	assert!(drain_groups(&mut reader).is_empty());
}

#[test]
fn a_whole_final_group_stays_available_on_a_live_feed() {
	let age = Duration::from_secs(1);
	let mut producer = unfed_copy(age);
	producer.set_fed(Fed::All);
	producer.finish_at(Position::group(1001)).unwrap();
	elapse(&producer, age);
	let mut next = producer.subscribe(Subscription::default().with_range(1000..));
	assert_eq!(drain_groups(&mut next), [1000]);
}

/// Closing the session after a settled end leaves the last group for a reader
/// that opened in time but has yet to drain it.
#[test]
fn a_settled_end_keeps_the_last_group_on_teardown() {
	let age = Duration::from_secs(1);
	let mut producer = unfed_copy(age);
	producer.set_fed(Fed::Groups(std::iter::once(0..1001).collect()));
	producer.skip_groups(1..1000);
	let mut read = placed_through(1000);
	read.ranges[0].order = Order::Ascending;
	let mut reader = producer.subscribe(read);
	producer.finish_at(Position::group(1001)).unwrap();
	producer.finish_shared().unwrap();
	assert_eq!(reader.assert_group().start, 0);
	elapse(&producer, age);
	producer.abort(Error::Timeout).unwrap();
	assert_eq!(reader.assert_group().start, 1000);
	assert!(matches!(
		reader.poll_recv_group(&kio::Waiter::noop()),
		Poll::Ready(Ok(None))
	));
}

/// A fill may be visible on the live feed too. Another reader joins its
/// response even if it has been open for a whole max age.
#[test]
fn readers_share_a_fill_of_the_open_tail() {
	let age = Duration::from_secs(1);
	let mut producer = unfed_copy(age);
	producer.set_fed(Fed::All);
	producer.finish_at(Position::group(2001)).unwrap();
	let Received::Group(mut group) = producer.fill_group_at(group::Info { start: 2000 }, 0, age).unwrap() else {
		panic!("no earlier copy");
	};
	group.put_at(2000, "x");
	elapse(&producer, age);
	let mut next = producer.subscribe(Subscription::default().with_range(2000..));
	assert_eq!(drain_groups(&mut next), [2000]);
	group.finish().unwrap();
}

/// The final group's stream can outlive the track's end. A later lookup must
/// revalidate it, while a reader holding it still gets the stream's end.
#[test]
fn a_declared_tail_can_expire_while_open() {
	let age = Duration::from_secs(1);
	let mut producer = unfed_copy(age);
	producer.set_fed(Fed::All);
	let group = start_at_millis(&producer, 2000, 2000).unwrap();
	let mut first = producer.subscribe(Subscription::default().with_range(2000..));
	let held = first.recv_group().now_or_never().unwrap().unwrap().unwrap();
	producer.finish_at(Position::group(2001)).unwrap();
	elapse(&producer, age);
	let mut next = producer.subscribe(Subscription::default().with_range(2000..));
	assert!(drain_groups(&mut next).is_empty());
	group.finish().unwrap();
	assert!(held.is_finished());
}

/// What starts the clock over for a group held, in [`a_lapsed_group_stays_lapsed`].
#[derive(Clone, Copy, Debug)]
enum Restart {
	/// A live feed that would bring its successor.
	Feed,
	/// A successor.
	Successor,
	/// The successor it had, sent again.
	Refetched,
	/// The same, by a live feed that would bring it.
	Resent,
}

/// A group past the max age with nothing feeding the copy stays past it: neither a feed nor a
/// successor landing since makes it fresh, so a new read misses it, and the feed may send it again.
#[test]
fn a_lapsed_group_stays_lapsed() {
	const SECOND: Duration = Duration::from_secs(1);
	let peek = |producer: &Producer, key: u64| producer.consume().peek_group(key).is_some();
	for restart in [Restart::Feed, Restart::Successor, Restart::Refetched, Restart::Resent] {
		for lapsed in [false, true] {
			for open in [false, true] {
				let label = format!("{restart:?}, lapsed={lapsed}, open={open}");
				let producer = unfed_copy(SECOND);
				let _requests = producer.requests();
				elapse(&producer, SECOND - Duration::from_millis(if lapsed { 0 } else { 500 }));
				let key = match restart {
					Restart::Feed => {
						producer.set_fed(Fed::All);
						1000
					}
					Restart::Successor => {
						land(&producer, 2000);
						1000
					}
					Restart::Refetched => {
						land(&producer, 1000);
						0
					}
					Restart::Resent => {
						producer.set_fed(Fed::All);
						land(&producer, 1000);
						0
					}
				};
				let held = producer.state.read().holding_group(key, 0).is_some();
				assert_eq!(held, !lapsed, "{label}: holds it against the feed");
				elapse(&producer, Duration::from_millis(1));
				let mut reader = match open {
					true => producer.subscribe(replay().with_range(key..)),
					false => producer.subscribe(replay().with_range(key..key + 1)),
				};
				let first = ready_groups(&mut reader).contains(&key);
				assert_eq!(first, !lapsed, "{label}: served");
				assert_eq!(peek(&producer, key), !lapsed, "{label}: cached");
				if lapsed {
					land(&producer, key);
					assert!(
						ready_groups(&mut reader).contains(&key),
						"{label}: served once sent again"
					);
				}
			}
		}
	}
}

proptest::proptest! {
	#![proptest_config(proptest::prelude::ProptestConfig::with_cases(64))]
	/// Whether or not the copy has room to remember a skip, `skipped_since` never misses one, and for a
	/// watched group it counts nothing but that group's first.
	#[test]
	fn a_watched_group_counts_only_its_own_first_skip(
		full in proptest::bool::ANY,
		ops in proptest::collection::vec((0..3u8, 0..12u64, 1..4u64), 1..40),
	) {
		let producer = track_producer("test", Info::timed());
		producer.received();
		if full {
			for run in 0..=MAX_FINAL_RUNS as u64 {
				producer.skip_groups(100 + 2 * run..101 + 2 * run);
			}
		}
		// What a range could be asked at: between the operations.
		let mut revisions = vec![producer.drops_revision()];
		// Each skip of each key that said something new, and when each watched key's watch began.
		let mut skips: BTreeMap<u64, Vec<u64>> = BTreeMap::new();
		let mut watched: BTreeMap<u64, u64> = BTreeMap::new();
		for (op, key, len) in ops {
			let before = producer.drops_revision();
			if op == 0 {
				let keys: BTreeSet<_> = (key..key + len).collect();
				producer.watch_skips(keys.iter().copied());
				watched.retain(|key, _| keys.contains(key));
				for key in keys {
					watched.entry(key).or_insert(before);
				}
			} else {
				let new: Vec<_> = (key..key + len).filter(|key| full || !skips.contains_key(key)).collect();
				producer.skip_groups(key..key + len);
				for key in new {
					skips.entry(key).or_default().push(producer.drops_revision());
				}
			}
			revisions.push(producer.drops_revision());
			for key in 0..16 {
				let of = skips.get(&key).map_or(&[][..], |of| of);
				for &revision in &revisions {
					let since = producer.skipped_since(key, revision);
					let first = of.first().is_some_and(|&at| at > revision);
					proptest::prop_assert!(since || !first, "missed the skip of {} since {}", key, revision);
					if let Some(&from) = watched.get(&key).filter(|from| **from <= revision) {
						// One remembered as the watch began is already final.
						let known = !full && of.first().is_some_and(|&at| at <= from);
						let exact = !known && of.iter().find(|at| **at > from).is_some_and(|&at| at > revision);
						proptest::prop_assert_eq!(since, exact, "{} watched from {}, since {}", key, from, revision);
					}
				}
			}
		}
	}
}

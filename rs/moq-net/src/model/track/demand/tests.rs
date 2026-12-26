use super::super::super::subscription::Combined;
use super::super::{Range, Start};

/// The ranges an update moves are its multiset difference, in either direction.
#[test]
fn an_update_moves_only_the_ranges_it_changes() {
	let range = |start| Range {
		start: Start::Time(start),
		end: None,
		..Default::default()
	};
	let sorted = |(mut gone, mut came): (Vec<Range>, Vec<Range>)| {
		gone.sort();
		came.sort();
		(gone, came)
	};
	let old = [range(1), range(2), range(2), range(3)];
	assert_eq!(sorted(super::moved(&old, &old)), (vec![], vec![]));
	assert_eq!(
		sorted(super::moved(&old, &[range(3), range(2), range(4), range(1)])),
		(vec![range(2)], vec![range(4)])
	);
	assert_eq!(sorted(super::moved(&[], &old[..2])), (vec![], vec![range(1), range(2)]));
}
use super::*;
use rand::{RngExt, SeedableRng};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::Wake;

#[test]
fn counted_demand_matches_a_full_fold() {
	let broadcast = crate::broadcast::Info::default().produce();
	let producer = broadcast.create_track("demand", None).unwrap();
	let mut rng = rand::rngs::StdRng::seed_from_u64(0x64656d616e64);
	let mut slots: Vec<Option<(super::super::Subscriber, Subscription)>> = (0..64).map(|_| None).collect();
	for step in 0..10_000 {
		let index = rng.random_range(0..slots.len());
		let start = |rng: &mut rand::rngs::StdRng| match rng.random_range(0..4) {
			0 => Start::Oldest,
			1 => Start::Live {
				min: (rng.random_bool(0.8)).then(|| Duration::from_millis(rng.random_range(0..8))),
				max: rng
					.random_bool(0.8)
					.then(|| Duration::from_millis(rng.random_range(0..8))),
			},
			_ => Start::Time(rng.random_range(0..8)),
		};
		let ranges: Vec<Range> = (0..rng.random_range(0..3))
			.map(|_| Range {
				start: start(&mut rng),
				end: rng.random_bool(0.5).then(|| rng.random_range(0..8)),
				priority: rng.random_range(0..3),
				order: match rng.random_bool(0.5) {
					true => super::super::Order::Ascending,
					false => super::super::Order::Descending,
				},
			})
			.collect();
		// Some live joins already placed, as a route switch asks them.
		let mut placed = BTreeMap::new();
		for (index, range) in (0..).zip(&ranges) {
			if range.is_live() && rng.random_bool(0.5) {
				placed.insert(index, rng.random_range(0..8));
			}
		}
		let next = Subscription {
			ranges,
			feed: rng.random_bool(0.25),
			session: false,
			resume: rng
				.random_bool(0.5)
				.then(|| Position::new(rng.random_range(0..8), rng.random_range(1..4))),
			placed,
			cap: rng
				.random_bool(0.5)
				.then(|| Position::new(rng.random_range(0..8), rng.random_range(1..4))),
			asks: Vec::new(),
		};
		match (&mut slots[index], rng.random_range(0..3)) {
			(slot @ None, _) => *slot = Some((producer.subscribe(next.clone()), next)),
			(Some((subscriber, value)), 0) => {
				subscriber.update(next.clone()).unwrap();
				*value = next;
			}
			(Some((subscriber, value)), 1) => {
				subscriber.control().update(next.clone()).unwrap();
				*value = next;
			}
			(slot, _) => *slot = None,
		}
		let mut expected = Combined::default();
		for (_, value) in slots.iter().flatten() {
			expected.add(value);
		}
		let expected = expected.finish();
		assert_eq!(producer.subscription(), expected, "operation {step}");
	}
	drop(slots);
	assert_eq!(producer.subscription(), None);
}

/// The fetch tallies a change keeps for the ranges it names agree with judging every range.
#[test]
fn counted_fetches_match_judging_every_range() {
	let mut rng = rand::rngs::StdRng::seed_from_u64(0x6665746368);
	let range = |rng: &mut rand::rngs::StdRng| {
		let start = match rng.random_range(0..4) {
			0 => Start::Oldest,
			1 => Start::Live { min: None, max: None },
			_ => Start::Time(rng.random_range(0..8)),
		};
		let end = match rng.random_range(0..5) {
			0 => None,
			1 => Some(u64::MAX),
			_ => Some(rng.random_range(0..8)),
		};
		Range {
			start,
			end,
			..Default::default()
		}
	};
	let subscription = |rng: &mut rand::rngs::StdRng, history: bool| {
		let ranges: Vec<Range> = (0..rng.random_range(0..4)).map(|_| range(rng)).collect();
		let placed = (0..)
			.zip(&ranges)
			.filter(|_| rng.random_bool(0.7))
			.map(|(index, range)| (index, range.time().unwrap_or(0)))
			.collect();
		Subscription {
			ranges,
			feed: rng.random_bool(0.2),
			session: history,
			placed,
			..Default::default()
		}
	};
	for seed in 0..200 {
		let history = seed % 4 != 0;
		let preferences = Preferences::from(subscription(&mut rng, history));
		let mut next_key = 8;
		for step in 0..50 {
			match rng.random_range(0..6) {
				0 => preferences.update(subscription(&mut rng, history)).unwrap(),
				1 => preferences.restate(subscription(&mut rng, history)).unwrap(),
				2 => {
					let held = preferences.read().ranges.len() as u64;
					preferences.rekey((0..held).map(|index| 100 * seed + index)).unwrap();
				}
				_ => {
					let keys: Vec<u64> = preferences.read().ranges.keys().copied().collect();
					let mut edit = Edit::default();
					for key in &keys {
						if rng.random_bool(0.3) {
							edit.retire.push(*key);
						}
					}
					for _ in 0..rng.random_range(0..3) {
						let key = match keys.is_empty() || rng.random_bool(0.5) {
							true => {
								next_key += 1;
								100_000 + next_key
							}
							false => keys[rng.random_range(0..keys.len())],
						};
						let added = range(&mut rng);
						if rng.random_bool(0.7) {
							edit.placed.insert(key, added.time().unwrap_or(0));
						}
						edit.add.push((key, added));
					}
					preferences.edit(edit).unwrap();
				}
			}
			let prefs = preferences.read();
			let expected = prefs.session && prefs.subscription().exact_bounded();
			assert_eq!(prefs.fetches(), expected, "seed {seed} step {step}");
		}
	}
}

struct Count(AtomicUsize);
impl Wake for Count {
	fn wake(self: Arc<Self>) {
		self.0.fetch_add(1, Ordering::SeqCst);
	}
	fn wake_by_ref(self: &Arc<Self>) {
		self.0.fetch_add(1, Ordering::SeqCst);
	}
}

#[test]
fn unchanged_demand_does_not_wake_the_publisher() {
	let broadcast = crate::broadcast::Info::default().produce();
	let mut producer = broadcast.create_track("demand", None).unwrap();
	// History from the oldest group covers every range the weak reader adds.
	let strong = producer.subscribe(Subscription::default().with_ranges([Range::ALL.with_priority(10)]));
	let count = Arc::new(Count(AtomicUsize::new(0)));
	let waiter = kio::Waiter::new(std::task::Waker::from(count.clone()));
	assert!(producer.poll_subscription_changed(&waiter).is_ready());
	assert!(producer.poll_subscription_changed(&waiter).is_pending());
	let mut weak = producer.subscribe(
		Subscription::default()
			.with_range(100..200)
			.ordered(super::super::Order::Ascending),
	);
	weak.update(Subscription::default().prioritized(5)).unwrap();
	drop(weak);
	assert_eq!(count.0.load(Ordering::SeqCst), 0);
	drop(strong);
	assert_eq!(count.0.load(Ordering::SeqCst), 1);
	assert!(matches!(
		producer.poll_subscription_changed(&waiter),
		Poll::Ready(Ok(None))
	));
}

#[test]
fn controls_and_pending_subscriptions_share_one_contribution() {
	let broadcast = crate::broadcast::Info::default().produce();
	let producer = broadcast.create_track("demand", None).unwrap();
	let pending = producer.consume().subscribe(Subscription::default().prioritized(3));
	let Poll::Ready(Ok(subscriber)) = pending.poll_ok(&kio::Waiter::noop()) else {
		panic!("known track");
	};
	let control = subscriber.control();
	drop(pending);
	drop(subscriber);
	assert_eq!(producer.subscription().unwrap().policy().priority, 3);
	control.update(Subscription::default().prioritized(8)).unwrap();
	assert_eq!(producer.subscription().unwrap().policy().priority, 8);
	drop(control);
	assert_eq!(producer.subscription(), None);
}

/// A subscription's request time moves only when an edit or replacement asks for groups the
/// ranges it changed did not: a retune keeps it, so a group held from before keeps aging.
#[test]
fn only_a_widening_change_moves_the_request_time() {
	let range = |start, end, priority| Range {
		start: Start::Time(start),
		end: Some(end),
		priority,
		..Default::default()
	};
	kio::clock::sim::run(async {
		let broadcast = crate::broadcast::Info::default().produce();
		let producer = broadcast.create_track("demand", None).unwrap();
		let mut subscriber =
			producer.subscribe(Subscription::default().with_ranges([range(0, 10, 0), range(20, 30, 0)]));
		let opened = subscriber.preferences().opened();
		let later = |subscriber: &super::super::Subscriber| subscriber.preferences().opened() > opened;

		kio::clock::sleep(std::time::Duration::from_secs(1)).await;
		// The same span under a new priority, keyed afresh or in place, asks for nothing new.
		subscriber
			.edit(Edit {
				retire: vec![0],
				add: vec![(2, range(0, 10, 5))],
				..Default::default()
			})
			.unwrap();
		subscriber
			.edit(Edit {
				add: vec![(1, range(20, 30, 5))],
				..Default::default()
			})
			.unwrap();
		subscriber
			.update(Subscription::default().with_ranges([range(0, 10, 1), range(20, 30, 1)]))
			.unwrap();
		assert!(!later(&subscriber), "a retune keeps the request time");

		subscriber
			.edit(Edit {
				add: vec![(3, range(40, 50, 0))],
				..Default::default()
			})
			.unwrap();
		assert!(later(&subscriber), "a new span moves it");
	});
}

#[cfg(feature = "async")]
mod fold_model;

/// Every pair of up to two small spans, against the definition read off directly.
#[test]
fn narrowing_matches_its_definition() {
	let span = |start: u64, end: u64| {
		let range = Range {
			start: Start::Time(start),
			end: Some(end),
			..Default::default()
		};
		(range, Some(start))
	};
	let spans: Vec<(u64, u64)> = (0..4)
		.flat_map(|start| (start..4).map(move |end| (start, end)))
		.collect();
	for a in &spans {
		for b in &spans {
			for next in &spans {
				let was = [span(a.0, a.1), span(b.0, b.1)];
				let inside = [a, b].iter().any(|was| was.0 <= next.0 && next.1 <= was.1);
				assert_eq!(
					narrows(&was, &[span(next.0, next.1)]),
					inside,
					"{next:?} in {a:?}, {b:?}"
				);
			}
		}
	}
	let live = (Range::default(), None);
	assert!(!narrows(&[live], &[span(0, 0)]) && !narrows(&[span(0, 3)], &[live]));
}

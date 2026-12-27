use std::collections::HashSet;

use proptest::prelude::*;

use super::*;

fn counted() -> kio::Shared<Counted> {
	kio::Shared::new(Counted::new(4))
}

fn total(counted: &kio::Shared<Counted>) -> u64 {
	counted.read().total()
}

/// A stream, a report, or both, in either order, account for a group once.
#[test]
fn a_group_counts_once() {
	let counted = counted();
	drop(Arrival::new(counted.clone(), 1));
	counted.lock().dropped(1);
	assert_eq!(total(&counted), 1, "reported after its stream ended");

	counted.lock().dropped(2);
	drop(Arrival::new(counted.clone(), 2));
	assert_eq!(total(&counted), 2, "reported before its stream arrived");

	let arrival = Arrival::new(counted.clone(), 3);
	counted.lock().dropped(3);
	drop(arrival);
	assert_eq!(total(&counted), 3, "reported while its stream was open");

	counted.lock().dropped(1);
	assert_eq!(total(&counted), 3, "reported twice");
}

/// A group that stays open longer than ended ones are remembered still counts once, and what is
/// remembered stays bounded.
#[test]
fn a_long_group_is_not_forgotten() {
	let counted = counted();
	let long = Arrival::new(counted.clone(), 0);
	let groups = 3 * RECENT as u64;
	for start in 1..groups {
		drop(Arrival::new(counted.clone(), start));
	}
	counted.lock().dropped(0);
	drop(long);
	counted.lock().dropped(0);
	assert_eq!(total(&counted), groups);
	assert_eq!(counted.read().past.len(), RECENT);
	assert_eq!(counted.read().known.len(), RECENT);
}

/// A group whose stream outlasts the memory of its report is still known, and forgotten in turn.
#[test]
fn a_stream_outlasts_its_report() {
	let counted = counted();
	counted.lock().dropped(0);
	let long = Arrival::new(counted.clone(), 0);
	for start in 1..=RECENT as u64 {
		counted.lock().dropped(start);
	}
	assert_eq!(counted.read().known[&0], None, "still carried");
	drop(long);
	for start in 1..=RECENT as u64 {
		counted.lock().dropped(RECENT as u64 + start);
	}
	assert!(!counted.read().known.contains_key(&0));
	assert_eq!(total(&counted), 2 * RECENT as u64 + 1);
}

/// A group reported before its stream passes twice. Forgetting the first pass leaves it known for as
/// long after its stream ended as any other, so a report trailing the stream still counts once.
#[test]
fn a_reported_stream_is_remembered_from_its_end() {
	let recent = RECENT as u64;
	let counted = counted();
	counted.lock().dropped(0);
	for start in 1..recent {
		counted.lock().dropped(start);
	}
	drop(Arrival::new(counted.clone(), 0));
	for start in recent..2 * recent - 1 {
		assert!(counted.read().known.contains_key(&0), "forgotten before group {start}");
		counted.lock().dropped(start);
	}
	counted.lock().dropped(0);
	assert_eq!(total(&counted), 2 * recent - 1, "group 0 counted once");
	counted.lock().dropped(2 * recent - 1);
	assert!(!counted.read().known.contains_key(&0), "forgotten in turn");
}

/// A link that takes more groups at once remembers as many.
#[test]
fn a_wide_link_remembers_more() {
	let groups = 4 * RECENT as u64;
	let mut counted = Counted::new(groups as usize);
	(0..groups).for_each(|start| counted.dropped(start));
	(0..groups).for_each(|start| counted.dropped(start));
	assert_eq!(counted.total(), groups);
}

/// Streams that name a group another still carries change nothing as they end.
#[test]
fn a_second_stream_leaves_the_first() {
	let counted = counted();
	let first = Arrival::new(counted.clone(), 5);
	drop(Arrival::new(counted.clone(), 5));
	assert_eq!(counted.read().known[&5], None, "still carried");
	drop(first);
	assert!(counted.read().known[&5].is_some());
	assert_eq!(total(&counted), 1);
}

proptest! {
	/// However streams and reports interleave, the total is that of the distinct groups they name.
	#[test]
	fn the_total_is_of_distinct_groups(steps in proptest::collection::vec((0..40u64, 0..3u8), 0..RECENT)) {
		let counted = counted();
		let mut open = std::collections::HashMap::new();
		let mut named = HashSet::new();
		for (start, step) in steps {
			match step {
				0 => counted.lock().dropped(start),
				1 => _ = open.entry(start).or_insert_with(|| Arrival::new(counted.clone(), start)),
				_ => {
					open.remove(&start);
					continue;
				}
			}
			named.insert(start);
			prop_assert_eq!(total(&counted), named.len() as u64);
		}
	}
}

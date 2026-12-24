use std::{
	collections::BTreeMap,
	hash::{DefaultHasher, Hash, Hasher},
	ops::Bound,
};

use super::Few;

const KEYS: u8 = 3;

fn hash(value: &impl Hash) -> u64 {
	let mut hasher = DefaultHasher::new();
	value.hash(&mut hasher);
	hasher.finish()
}

/// `few` answers as `map` does, and holds a lone entry inline.
fn check(few: &Few<u8, usize>, map: &BTreeMap<u8, usize>) {
	assert_eq!(few.is_empty(), map.is_empty());
	assert_eq!(few.len(), map.len());
	assert_eq!(matches!(few, Few::One(..)), map.len() == 1);
	assert!(few.iter().eq(map));
	assert!(few.keys().eq(map.keys()));
	assert!(few.values().eq(map.values()));
	assert_eq!(few.last_key(), map.keys().next_back());
	for key in 0..KEYS {
		assert_eq!(few.get(&key), map.get(&key));
		assert_eq!(few.clone().get_mut(&key), map.clone().get_mut(&key));
		for start in [Bound::Included(&key), Bound::Excluded(&key), Bound::Unbounded] {
			assert!(few.range_from(start).eq(map.range((start, Bound::Unbounded))));
		}
	}

	// What it went through leaves no trace.
	let mut afresh = Few::default();
	for (key, value) in map {
		afresh.insert(*key, *value);
	}
	assert_eq!(*few, afresh);
	assert_eq!(hash(few), hash(&afresh));
}

/// Apply every edit there is, `left` deep.
fn explore(few: &Few<u8, usize>, map: &BTreeMap<u8, usize>, left: usize) {
	check(few, map);
	if left == 0 {
		return;
	}
	for key in 0..KEYS {
		let (mut few_next, mut map_next) = (few.clone(), map.clone());
		assert_eq!(few_next.insert(key, left), map_next.insert(key, left));
		explore(&few_next, &map_next, left - 1);

		let (mut few_next, mut map_next) = (few.clone(), map.clone());
		assert_eq!(few_next.remove(&key), map_next.remove(&key));
		explore(&few_next, &map_next, left - 1);
	}
}

/// Whatever comes and goes, it answers as a map does: every run of five edits over three keys.
#[test]
fn answers_as_a_map_does() {
	explore(&Few::default(), &BTreeMap::new(), 5);
}

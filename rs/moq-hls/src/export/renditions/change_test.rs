use std::collections::BTreeMap;
use std::sync::Arc;

use super::{Change, Key, next_change};
use crate::export::Kind;

type Set = BTreeMap<Key, Arc<usize>>;

/// The definition: the first entry seen that is no longer current, else the first current one
/// not seen.
fn searched<'a>(current: &'a Set, seen: &'a Set) -> Option<Change<'a, usize>> {
	let same = |key, value| current.get(key).is_some_and(|current| Arc::ptr_eq(current, value));
	let removed = seen.iter().find(|(key, value)| !same(key, value));
	let added = current.iter().find(|(key, _)| !seen.contains_key(*key));
	removed
		.map(|(key, _)| Change::Removed(key))
		.or(added.map(|(_, value)| Change::Added(value)))
}

/// Every way four renditions can each be unseen or seen, and unlisted, kept or replaced.
#[test]
fn a_cursor_reports_removals_then_additions() {
	const KEYS: usize = 4;
	for case in 0..6usize.pow(KEYS as u32) {
		let (mut current, mut seen) = (Set::new(), Set::new());
		for index in 0..KEYS {
			let state = case / 6usize.pow(index as u32) % 6;
			let key = ([Kind::Video, Kind::Audio][index / 2], format!("{}", index % 2));
			let old = Arc::new(index);
			match state % 3 {
				0 => {}
				1 => drop(current.insert(key.clone(), old.clone())),
				_ => drop(current.insert(key.clone(), Arc::new(index))),
			}
			if state >= 3 {
				seen.insert(key, old);
			}
		}
		assert_eq!(
			next_change(&current, &seen),
			searched(&current, &seen),
			"{current:?} {seen:?}"
		);
	}
}

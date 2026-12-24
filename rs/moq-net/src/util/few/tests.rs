use std::collections::BTreeMap;

use proptest::prelude::*;

use super::Few;

proptest! {
	/// Whatever comes and goes, it answers as a map does, and a lone entry is held inline.
	#[test]
	fn answers_as_a_map_does(edits in prop::collection::vec((any::<bool>(), 0..4u8, any::<u8>()), 0..32)) {
		let (mut few, mut map) = (Few::default(), BTreeMap::new());
		for (insert, key, value) in edits {
			match insert {
				true => prop_assert_eq!(few.insert(key, value), map.insert(key, value)),
				false => prop_assert_eq!(few.remove(&key), map.remove(&key)),
			}
			prop_assert_eq!(few.is_empty(), map.is_empty());
			prop_assert_eq!(matches!(few, Few::One(..)), map.len() == 1);
			prop_assert!(few.keys().eq(map.keys()));
			for key in 0..4 {
				prop_assert_eq!(few.get(&key), map.get(&key));
				prop_assert_eq!(few.get_mut(&key), map.get_mut(&key));
			}
		}
	}
}

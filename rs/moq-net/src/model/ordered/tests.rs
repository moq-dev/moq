use super::*;

fn order(map: &Ordered<&'static str, u32>) -> Vec<(&'static str, u32)> {
	map.iter().map(|(key, value)| (*key, *value)).collect()
}

/// An insert goes to its end whether or not the key was there, as a linked hash map's does.
#[test]
fn inserts_move_to_their_end() {
	let mut map = Ordered::default();
	assert_eq!(map.insert("a", 1), None);
	assert_eq!(map.insert("b", 2), None);
	assert_eq!(map.insert_front("c", 3), None);
	assert_eq!(order(&map), [("c", 3), ("a", 1), ("b", 2)]);

	assert_eq!(map.insert("a", 4), Some(1));
	assert_eq!(map.insert_front("b", 5), Some(2));
	assert_eq!(order(&map), [("b", 5), ("c", 3), ("a", 4)]);

	assert_eq!(map.pop_front(), Some(("b", 5)));
	assert_eq!(map.insert("b", 5), None);
	assert_eq!(order(&map), [("c", 3), ("a", 4), ("b", 5)]);
	assert_eq!(map.pop_front(), Some(("c", 3)));
	assert_eq!(map.remove_entry("b"), Some(("b", 5)));
	assert_eq!(map.keys().copied().collect::<Vec<_>>(), ["a"]);
	assert_eq!(map.len(), 1);
	assert_eq!(map.pop_front(), Some(("a", 4)));
	assert!(map.is_empty() && map.pop_front().is_none());
}

proptest::proptest! {
	/// Any run of operations leaves the same entries, in the same order, as a plain list.
	#[test]
	fn matches_a_list(ops in proptest::collection::vec((0u8..5, 0u8..8, 0u32..100), 0..64)) {
		let mut map: Ordered<_, _> = Ordered::default();
		let mut list: Vec<(u8, u32)> = Vec::new();
		for (op, key, value) in ops {
			let at = list.iter().position(|(k, _)| *k == key);
			match op {
				0 | 1 => {
					let old = at.map(|at| list.remove(at).1);
					let got = match op {
						0 => { list.push((key, value)); map.insert(key, value) }
						_ => { list.insert(0, (key, value)); map.insert_front(key, value) }
					};
					proptest::prop_assert_eq!(got, old);
				}
				2 => proptest::prop_assert_eq!(map.remove(&key), at.map(|at| list.remove(at).1)),
				// Rotate the front to the back, as `WeakCache`'s sweep does.
				3 => {
					if !list.is_empty() {
						let entry = list.remove(0);
						list.push(entry);
					}
					if let Some((key, value)) = map.pop_front() {
						map.insert(key, value);
					}
				}
				_ => proptest::prop_assert_eq!(map.pop_front(), (!list.is_empty()).then(|| list.remove(0))),
			}
			let entries: Vec<_> = map.iter().map(|(k, v)| (*k, *v)).collect();
			proptest::prop_assert_eq!(&entries, &list);
			proptest::prop_assert_eq!(map.len(), list.len());
		}
	}
}

use super::*;
use proptest::prelude::*;
use std::collections::{HashMap, HashSet};

fn path(path: &str) -> Path {
	Path::new(path).unwrap()
}

/// Count `at`, creating its row if need be, as the registry does.
fn count(rows: &mut Rows, held: &mut HashSet<Path>, at: &Path, max: usize) -> Path {
	if held.contains(at) {
		return at.clone();
	}
	let row = rows.place(at, max);
	if held.insert(row.clone()) {
		rows.insert(&row);
	}
	row
}

#[test]
fn a_full_prefix_counts_new_children_itself() {
	let (mut rows, mut held) = Default::default();
	let mut at = |name: &str| count(&mut rows, &mut held, &path(name), 2).to_string();
	assert_eq!(at("a/1/deep"), "a/1/deep");
	assert_eq!(at("a/2"), "a/2");
	assert_eq!(at("a/3/deep"), "a");
	assert_eq!(
		at("a/1/deeper"),
		"a/1/deeper",
		"a child already counted has room of its own"
	);
	assert_eq!(at("b/1"), "b/1");
	assert_eq!(at("c"), "", "the root has two children too");
	assert_eq!(at("a/2"), "a/2", "a row outlives its prefix filling up");
}

#[test]
fn a_level_is_never_rolled_up_past() {
	let (mut rows, mut held) = Default::default();
	for name in ["a", "b"] {
		count(&mut rows, &mut held, &path(name), 2);
	}
	assert_eq!(rows.place(&path("c/room/1"), 2), path(""));
	rows.hold(&path("c/room"));
	rows.hold(&path("c/room"));
	assert_eq!(rows.place(&path("c/room/1"), 2), path("c/room/1"));
	assert_eq!(rows.place(&path("c/room"), 0), path("c/room"));
	assert_eq!(rows.place(&path("c/room/1"), 0), path("c/room"));
	assert_eq!(rows.place(&path("c/other"), 2), path(""), "beside the level");
	rows.release(&path("c/room"));
	assert_eq!(rows.levels().collect::<Vec<_>>(), [&path("c/room")]);
	rows.release(&path("c/room"));
	assert_eq!(rows.levels().count(), 0);
}

/// Children multiply with depth, so a level is held to a total whatever the shape of its paths.
#[test]
fn a_level_holds_a_bounded_total() {
	let (mut rows, mut held) = Default::default();
	for index in 0..1 << 12 {
		let name: Vec<_> = (0..12)
			.map(|bit| if index >> bit & 1 == 0 { "0" } else { "1" })
			.collect();
		count(&mut rows, &mut held, &path(&name.join("/")), 2);
	}
	assert!(held.len() <= 2 * (Path::MAX_PARTS + 1) + 1, "{} rows", held.len());
}

proptest! {
	/// However rows and levels come and go, the counts match a scan of the rows, a path's row is
	/// always at or above it and at or beneath the deepest level covering it, and no prefix gains
	/// a child once full unless a level lies beneath it.
	#[test]
	fn placement_matches_a_scan(steps in prop::collection::vec((0u8..8, "[ab]?(/[a-d]){1,4}"), 1..80)) {
		const MAX: usize = 2;
		let mut rows = Rows::default();
		let mut held: HashSet<Path> = HashSet::new();
		let mut levels: Vec<Path> = Vec::new();
		for (step, name) in steps {
			let at = path(name.trim_start_matches('/'));
			match step {
				0 => {
					rows.hold(&at);
					levels.push(at);
				}
				1 if !levels.is_empty() => rows.release(&levels.swap_remove(0)),
				2 | 3 => if let Some(row) = held.iter().min().cloned() {
					held.remove(&row);
					rows.remove(&row);
				},
				_ => {
					let children = |held: &HashSet<Path>, prefix: &Path| {
						let depth = prefix.parts().count();
						(held.iter().filter(|row| row.has_prefix(prefix)).filter_map(|row| row.head(depth + 1)))
							.collect::<HashSet<_>>()
							.len()
					};
					let before = held.clone();
					let row = count(&mut rows, &mut held, &at, MAX);
					prop_assert!(at.has_prefix(&row));
					let floor = levels.iter().filter(|level| at.has_prefix(level)).map(|level| level.parts().count()).max();
					prop_assert!(row.parts().count() >= floor.unwrap_or(0));
					for depth in floor.unwrap_or(0)..row.parts().count() {
						let prefix = row.head(depth).unwrap();
						let (had, has) = (children(&before, &prefix), children(&held, &prefix));
						prop_assert!(has == had || has <= MAX, "{prefix} grew to {has}");
					}
				}
			}
			let mut expected: HashMap<Path, (usize, HashSet<Path>)> = HashMap::new();
			for row in &held {
				for depth in 0..=row.parts().count() {
					let beneath = expected.entry(row.head(depth).unwrap()).or_default();
					beneath.0 += 1;
					beneath.1.extend(row.head(depth + 1));
				}
			}
			let counted: HashMap<_, _> = (rows.prefixes.iter())
				.map(|(prefix, beneath)| (prefix.clone(), (beneath.rows, beneath.children)))
				.collect();
			let expected: HashMap<_, _> = (expected.into_iter())
				.map(|(prefix, (rows, children))| (prefix, (rows, children.len())))
				.collect();
			prop_assert_eq!(counted, expected);
		}
	}
}

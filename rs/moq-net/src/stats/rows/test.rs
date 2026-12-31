use super::*;
use crate::Path;

fn path(value: &str) -> Path {
	Path::new(value).unwrap()
}

#[test]
fn bucket_depth_isolates_inner_floods() {
	let mut rows = Rows::default();
	let depth = 2;
	let admitted = |rows: &mut Rows, name: &str| {
		let row = rows.place(&path(name), 2, depth, 2, 100);
		if !rows.prefixes.contains_key(&row) {
			rows.insert(&row, depth);
		}
		row
	};
	for i in 0..20 {
		let row = admitted(&mut rows, &format!("cdn/a/{i}/x"));
		assert!(row.as_str().starts_with("cdn/a"));
	}
	let sibling = admitted(&mut rows, "cdn/b/live");
	assert_eq!(Rows::bucket_key(&sibling, depth), path("cdn/b"));
	assert_eq!(rows.bucket_count(), 2);
}

#[test]
fn distinct_bucket_cap_rolls_to_root() {
	let mut rows = Rows::default();
	for i in 0..4 {
		let row = rows.place(&path(&format!("cdn/p{i}/x")), 8, 2, 2, 100);
		if !rows.prefixes.contains_key(&row) {
			rows.insert(&row, 2);
		}
	}
	assert_eq!(rows.bucket_count(), 2);
	assert_eq!(rows.place(&path("cdn/p3/x"), 8, 2, 2, 100), Path::empty());
	assert!(rows.overflow() > 0);
}

#[test]
fn global_row_cap_tracks_overflow() {
	let mut rows = Rows::default();
	for i in 0..4 {
		let row = rows.place(&path(&format!("r/{i}")), 1, 1, 8, 2);
		if !rows.prefixes.contains_key(&row) {
			rows.insert(&row, 1);
		}
	}
	assert!(rows.overflow() > 0);
	assert!(rows.rows <= 2);
}

#[test]
fn global_row_cap_keeps_new_buckets_in_the_built_in_overflow_row() {
	let mut rows = Rows::default();
	let first = rows.place(&path("cdn/a/live"), 8, 2, 8, 1);
	assert_eq!(first, path("cdn/a/live"));
	rows.insert(&first, 2);

	let second = rows.place(&path("cdn/b/live"), 8, 2, 8, 1);
	assert_eq!(second, Path::empty());
	assert!(rows.contains(&second));
	rows.insert(&second, 2);
	assert_eq!(rows.rows, 1);
}

#[test]
fn negative_control_short_prefix_cannot_bypass_bucket_cap() {
	let mut rows = Rows::default();
	let first = rows.place(&path("r1/a/live"), 8, 2, 1, 100);
	rows.insert(&first, 2);
	assert_eq!(Rows::bucket_key(&first, 2), path("r1/a"));

	let short = rows.place(&path("r1"), 8, 2, 1, 100);
	assert_eq!(short, Path::empty());
	assert!(rows.overflow() > 0);
}

#[test]
fn zero_entry_budget_uses_the_root_without_allocating_a_bucket_row() {
	let mut rows = Rows::default();
	let admitted = rows.place(&path("cdn/a/live"), 0, 2, 8, 100);
	assert_eq!(admitted, Path::empty());
	rows.insert(&admitted, 2);
	assert_eq!(rows.rows, 0);
	assert_eq!(rows.bucket_count(), 0);
}

#[test]
fn shared_rows_release_only_after_the_last_owner() {
	let mut rows = Rows::default();
	let row = path("tenant/customer");
	rows.insert(&row, 1);
	rows.insert(&row, 1);
	assert_eq!(rows.rows, 1);
	rows.remove(&row, 1);
	assert!(rows.contains(&row));
	assert_eq!(rows.bucket_count(), 1);
	rows.remove(&row, 1);
	assert!(!rows.contains(&row));
	assert_eq!(rows.rows, 0);
	assert_eq!(rows.bucket_count(), 0);
}

proptest::proptest! {
	#![proptest_config(proptest::prelude::ProptestConfig::with_cases(64))]

	#[test]
	fn bounded_admission_preserves_global_and_bucket_caps(
		paths in proptest::collection::vec((0u8..8, 0u8..8, 0u8..8), 1..80),
	) {
		let max_rows = 12;
		let max_buckets = 3;
		let max_entries = 2;
		let depth = 2;
		let mut rows = Rows::default();
		for (tenant, process, leaf) in paths {
			let name = path(&format!("cdn/{tenant}/{process}/{leaf}"));
			let admitted = rows.place(&name, max_entries, depth, max_buckets, max_rows);
			if !rows.contains(&admitted) {
				rows.insert(&admitted, depth);
			}
			proptest::prop_assert!(rows.rows <= max_rows);
			proptest::prop_assert!(rows.bucket_count() <= max_buckets);
			let per_bucket = max_entries * (Path::MAX_PARTS + 1 - depth);
			for (bucket, count) in &rows.buckets {
				if !bucket.is_empty() {
					proptest::prop_assert!(*count <= per_bucket);
				}
			}
		}
	}

	#[test]
	fn admission_and_release_match_the_live_row_set(
		ops in proptest::collection::vec((0u8..8, 0u8..8, 0u8..8, proptest::prelude::any::<bool>()), 1..80),
	) {
		let max_rows = 12;
		let max_buckets = 3;
		let max_entries = 2;
		let depth = 2;
		let mut rows = Rows::default();
		for (tenant, process, leaf, release) in ops {
			let name = path(&format!("cdn/{tenant}/{process}/{leaf}"));
			let admitted = rows.place(&name, max_entries, depth, max_buckets, max_rows);
			rows.insert(&admitted, depth);
			if release {
				rows.remove(&admitted, depth);
			}
			proptest::prop_assert_eq!(rows.rows, rows.paths.len());
			proptest::prop_assert!(rows.rows <= max_rows);
			proptest::prop_assert!(rows.bucket_count() <= max_buckets);
		}
	}
}

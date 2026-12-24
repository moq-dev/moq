use super::*;

fn p(path: &str) -> Path {
	Path::new(path).expect("a path")
}

fn map(paths: &[&str]) -> BTreeMap<Path, ()> {
	paths.iter().map(|path| (p(path), ())).collect()
}

fn set(paths: &[&str]) -> BTreeSet<Path> {
	paths.iter().map(|path| p(path)).collect()
}

fn keys<'a>(entries: impl Iterator<Item = (&'a Path, &'a ())>) -> Vec<String> {
	entries.map(|(path, _)| path.to_string()).collect()
}

/// Each skip keeps its own entry and drops what lies strictly below it, whatever sorts
/// between its siblings and its subtree, and a skip at or above the prefix skips nothing.
#[test]
fn below_except_jumps_each_skipped_subtree() {
	let map = map(&[
		"", "a", "a/b", "a/b/c", "a/b/d", "a/b0", "a/b-", "a/c", "a/c/d", "b", "b/a",
	]);
	let below = |prefix: &str, skips: &[&str]| keys(below_except(&map, &p(prefix), &set(skips)));
	assert_eq!(
		below("a", &[]),
		["a/b", "a/b-", "a/b/c", "a/b/d", "a/b0", "a/c", "a/c/d"]
	);
	assert_eq!(below("a", &["a/b"]), ["a/b", "a/b-", "a/b0", "a/c", "a/c/d"]);
	assert_eq!(below("a", &["a/b", "a/c"]), ["a/b", "a/b-", "a/b0", "a/c"]);
	assert_eq!(below("a", &["a/b/c"]), below("a", &[]));
	assert_eq!(below("a", &["a", ""]), below("a", &[]));
	assert_eq!(below("", &["a"]), ["a", "b", "b/a"]);
	assert_eq!(below("", &["a", "b"]), ["a", "b"]);
}

/// What a reader moving between `a` and `a/live` reads otherwise: beside the subtree both
/// read, and the boundary itself.
#[test]
fn reshaped_reads_past_what_both_sides_read() {
	let map = map(&["", "a", "a/live", "a/live/x", "a/live/x/y", "a/other", "a/other/z", "b"]);
	let reshaped = |region: &str, other: &[&str]| keys(reshaped(&map, &p(region), &set(other), None));
	// Narrowing `a` to `a/live`: what `a` showed beside `a/live`, and `a/live` itself.
	assert_eq!(reshaped("a", &["a/live"]), ["a", "a/live", "a/other", "a/other/z"]);
	// Only `a/live` itself reads otherwise once asked for directly rather than within `a`.
	assert_eq!(reshaped("a/live", &["a"]), ["a/live"]);
	assert_eq!(reshaped("a/live", &["", "b"]), ["a/live"]);
	// The same prefix on both sides reads alike.
	assert_eq!(reshaped("a", &["a"]), Vec::<String>::new());
	// Nothing on the other side: the whole region.
	assert_eq!(
		reshaped("a", &["b"]),
		["a", "a/live", "a/live/x", "a/live/x/y", "a/other", "a/other/z"]
	);
	assert_eq!(
		reshaped("", &["a/live", "a/other"]),
		["", "a", "a/live", "a/other", "b"]
	);
}

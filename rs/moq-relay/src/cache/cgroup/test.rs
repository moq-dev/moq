use std::path::Path;

use super::*;

/// Write `files` (name, contents) into `dir`, creating it.
fn cgroup(dir: &Path, files: &[(&str, &str)]) {
	std::fs::create_dir_all(dir).unwrap();
	for (name, contents) in files {
		std::fs::write(dir.join(name), contents).unwrap();
	}
}

/// A unit bounded only by `MemoryHigh=` is bounded, not read as the whole host.
#[test]
fn leaf_high_with_max_unset() {
	let root = tempfile::tempdir().unwrap();
	let leaf = root.path().join("system.slice/relay.service");
	cgroup(
		&leaf,
		&[
			("memory.max", "max\n"),
			("memory.high", "1000\n"),
			("memory.current", "400\n"),
		],
	);
	assert_eq!(
		walk(&leaf, root.path()),
		Some(Limit {
			total: 1000,
			available: 600
		})
	);
}

/// A slice's `memory.high` tighter than its unit's bounds the unit, against the slice's
/// own usage.
#[test]
fn tighter_ancestor_high() {
	let root = tempfile::tempdir().unwrap();
	let slice = root.path().join("relay.slice");
	let leaf = slice.join("relay.service");
	cgroup(
		&slice,
		&[
			("memory.max", "max\n"),
			("memory.high", "800\n"),
			("memory.current", "700\n"),
		],
	);
	cgroup(
		&leaf,
		&[
			("memory.max", "max\n"),
			("memory.high", "1000\n"),
			("memory.current", "400\n"),
		],
	);
	assert_eq!(
		walk(&leaf, root.path()),
		Some(Limit {
			total: 800,
			available: 100
		})
	);
}

/// With both set, the lower of `memory.max` and `memory.high` bounds.
#[test]
fn both_set_takes_the_min() {
	let root = tempfile::tempdir().unwrap();
	let leaf = root.path().join("relay.service");
	cgroup(
		&leaf,
		&[
			("memory.max", "900\n"),
			("memory.high", "1000\n"),
			("memory.current", "100\n"),
		],
	);
	assert_eq!(
		walk(&leaf, root.path()),
		Some(Limit {
			total: 900,
			available: 800
		})
	);

	cgroup(&leaf, &[("memory.max", "2000\n"), ("memory.high", "1000\n")]);
	assert_eq!(
		walk(&leaf, root.path()),
		Some(Limit {
			total: 1000,
			available: 900
		})
	);
}

/// No limit anywhere, missing files, garbage, or an unreadable usage leave the host's
/// memory in charge.
#[test]
fn unset_or_unreadable_falls_back() {
	let root = tempfile::tempdir().unwrap();
	let leaf = root.path().join("a/b");
	cgroup(
		&root.path().join("a"),
		&[("memory.high", "garbage\n"), ("memory.current", "1\n")],
	);
	cgroup(
		&leaf,
		&[
			("memory.max", "max\n"),
			("memory.high", "max\n"),
			("memory.current", "1\n"),
		],
	);
	assert_eq!(walk(&leaf, root.path()), None);

	// A limit without a readable usage adds no bound either.
	cgroup(&leaf, &[("memory.high", "1000\n")]);
	std::fs::remove_file(leaf.join("memory.current")).unwrap();
	assert_eq!(walk(&leaf, root.path()), None);
}

/// Nothing above `root` is read.
#[test]
fn stops_at_root() {
	let outer = tempfile::tempdir().unwrap();
	cgroup(outer.path(), &[("memory.high", "1\n"), ("memory.current", "0\n")]);
	let root = outer.path().join("root");
	let leaf = root.join("leaf");
	cgroup(&leaf, &[]);
	assert_eq!(walk(&leaf, &root), None);
}

/// Reclaimable (inactive) page cache counts as room, so a
/// slice held at its `memory.high` by cache doesn't pin the pool at its floor.
#[test]
fn inactive_page_cache_is_room() {
	let root = tempfile::tempdir().unwrap();
	let leaf = root.path().join("background.slice");
	cgroup(
		&leaf,
		&[
			("memory.high", "1000\n"),
			("memory.current", "990\n"),
			(
				"memory.stat",
				"anon 290\nfile 700\nactive_file 100\ninactive_file 600\n",
			),
		],
	);
	assert_eq!(
		walk(&leaf, root.path()),
		Some(Limit {
			total: 1000,
			available: 610
		})
	);
}

#[test]
fn detects_v1_memory_controller_only() {
	assert!(!has_v1_memory_in(""));
	assert!(!has_v1_memory_in("0::/user.slice/user-1000.slice\n"));
	assert!(!has_v1_memory_in(
		"1:name=systemd:/\n2:cpu,cpuacct:/\n3:memory_extra:/\n"
	));
	assert!(!has_v1_memory_in("0:memory:/\n"));
	assert!(!has_v1_memory_in(":memory:/\n8:memory\n"));
	assert!(has_v1_memory_in("8:memory:/docker/abc\n0::/\n"));
	assert!(has_v1_memory_in("4:cpu,memory,blkio:/kubepods\n"));
}

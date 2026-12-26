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
		walk(&leaf, root.path(), v2),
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
		walk(&leaf, root.path(), v2),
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
		walk(&leaf, root.path(), v2),
		Some(Limit {
			total: 900,
			available: 800
		})
	);

	cgroup(&leaf, &[("memory.max", "2000\n"), ("memory.high", "1000\n")]);
	assert_eq!(
		walk(&leaf, root.path(), v2),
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
	assert_eq!(walk(&leaf, root.path(), v2), None);

	// A limit without a readable usage adds no bound either.
	cgroup(&leaf, &[("memory.high", "1000\n")]);
	std::fs::remove_file(leaf.join("memory.current")).unwrap();
	assert_eq!(walk(&leaf, root.path(), v2), None);
}

/// Nothing above `root` is read.
#[test]
fn stops_at_root() {
	let outer = tempfile::tempdir().unwrap();
	cgroup(outer.path(), &[("memory.high", "1\n"), ("memory.current", "0\n")]);
	let root = outer.path().join("root");
	let leaf = root.join("leaf");
	cgroup(&leaf, &[]);
	assert_eq!(walk(&leaf, &root, v2), None);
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
		walk(&leaf, root.path(), v2),
		Some(Limit {
			total: 1000,
			available: 610
		})
	);
}

#[test]
fn finds_v1_memory_controller_only() {
	assert_eq!(v1_memory_in(""), None);
	assert_eq!(v1_memory_in("0::/user.slice/user-1000.slice\n"), None);
	assert_eq!(
		v1_memory_in("1:name=systemd:/\n2:cpu,cpuacct:/\n3:memory_extra:/\n"),
		None
	);
	assert_eq!(v1_memory_in("0:memory:/\n"), None);
	assert_eq!(v1_memory_in(":memory:/\n8:memory\n"), None);
	assert_eq!(
		v1_memory_in("8:memory:/docker/abc\n0::/\n"),
		Some(Path::new("/docker/abc"))
	);
	assert_eq!(
		v1_memory_in("4:cpu,memory,blkio:/kubepods/a:b\n"),
		Some(Path::new("/kubepods/a:b"))
	);
}

/// Mounts as a hybrid host lists them: v2 beside the v1 controllers.
const HOST_MOUNTS: &str = "\
25 30 0:23 / /sys rw,nosuid shared:7 - sysfs sysfs rw
31 25 0:27 / /sys/fs/cgroup/unified rw,nosuid shared:9 - cgroup2 cgroup2 rw,nsdelegate
35 25 0:31 / /sys/fs/cgroup/cpu,cpuacct rw,nosuid shared:15 - cgroup cgroup rw,cpu,cpuacct
36 25 0:32 / /sys/fs/cgroup/memory rw,nosuid shared:16 master:2 - cgroup cgroup rw,memory
";

fn mounted(path: &str, mountinfo: &str) -> Option<(PathBuf, PathBuf)> {
	v1_mount_in(Path::new(path), mountinfo)
}

#[test]
fn v1_mount_on_the_host() {
	let root = PathBuf::from("/sys/fs/cgroup/memory");
	assert_eq!(
		mounted("/system.slice/relay.service", HOST_MOUNTS),
		Some((root.join("system.slice/relay.service"), root.clone()))
	);
	assert_eq!(mounted("/", HOST_MOUNTS), Some((root.clone(), root)));
	assert_eq!(
		mounted("/", "36 25 0:32 / /sys/fs/cgroup/memory rw\ngarbage - cgroup\n"),
		None
	);
	assert_eq!(mounted("/", ""), None);
}

/// Docker on cgroup v1 reports the host's path but mounts the container's cgroup as the root.
#[test]
fn v1_mount_in_a_container() {
	let mountinfo = "\
700 690 0:31 /docker/abc /sys/fs/cgroup/cpu ro,nosuid master:15 - cgroup cgroup rw,cpu
701 690 0:32 /docker/abc /sys/fs/cgroup/memory ro,nosuid master:16 - cgroup cgroup rw,memory
";
	let root = PathBuf::from("/sys/fs/cgroup/memory");
	assert_eq!(mounted("/docker/abc", mountinfo), Some((root.clone(), root.clone())));
	assert_eq!(
		mounted("/docker/abc/system.slice", mountinfo),
		Some((root.join("system.slice"), root))
	);

	// Another cgroup's mount, or a path outside this namespace, is not this process's limit.
	assert_eq!(mounted("/docker/abcdef", mountinfo), None);
	assert_eq!(mounted("/../other", HOST_MOUNTS), None);
}

/// systemd escapes a dash in a unit name as `\x2d`, whose backslash mountinfo escapes again.
#[test]
fn v1_mount_unescapes() {
	let mountinfo = r"701 690 0:32 /machine.slice/a\134x2db\040c /mnt/my\040cgroup ro - cgroup cgroup rw,memory";
	let root = PathBuf::from("/mnt/my cgroup");
	assert_eq!(
		mounted(r"/machine.slice/a\x2db c", mountinfo),
		Some((root.clone(), root))
	);
}

/// The tightest `memory.limit_in_bytes` and least room bound a v1 cgroup, wherever each is set,
/// counting its whole subtree's inactive page cache as room.
#[test]
fn v1_limits_across_ancestors() {
	let root = tempfile::tempdir().unwrap();
	let parent = root.path().join("kubepods");
	let leaf = parent.join("pod");
	let unlimited = ("memory.limit_in_bytes", "9223372036854771712\n");
	cgroup(root.path(), &[unlimited, ("memory.usage_in_bytes", "5000\n")]);
	cgroup(
		&parent,
		&[
			("memory.limit_in_bytes", "2000\n"),
			("memory.usage_in_bytes", "1950\n"),
			(
				"memory.stat",
				"cache 900\ninactive_file 1\ntotal_cache 900\ntotal_inactive_file 150\ntotal_active_file 700\n",
			),
		],
	);
	cgroup(
		&leaf,
		&[("memory.limit_in_bytes", "1000\n"), ("memory.usage_in_bytes", "400\n")],
	);
	assert_eq!(
		walk(&leaf, root.path(), v1),
		Some(Limit {
			total: 1000,
			available: 200
		})
	);
}

/// An unlimited v1 cgroup leaves the host's memory in charge, as do missing files.
#[test]
fn v1_unlimited_or_unreadable_falls_back() {
	let root = tempfile::tempdir().unwrap();
	let leaf = root.path().join("relay.service");
	let host = Limit {
		total: 64 << 30,
		available: 32 << 30,
	};
	cgroup(
		&leaf,
		&[
			("memory.limit_in_bytes", "9223372036854771712\n"),
			("memory.usage_in_bytes", "400\n"),
		],
	);
	assert_eq!(walk(&leaf, root.path(), v1).unwrap().min(host), host);

	std::fs::remove_file(leaf.join("memory.usage_in_bytes")).unwrap();
	assert_eq!(walk(&leaf, root.path(), v1), None);
}

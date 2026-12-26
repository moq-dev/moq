//! This process's cgroup memory limits: v2's `memory.high` as well as `memory.max`, or v1's
//! `memory.limit_in_bytes`.
//!
//! Page cache the kernel reclaims first is not counted as used, so a slice full of it doesn't
//! look full.

use std::path::{Path, PathBuf};

/// Where the cgroup v2 hierarchy is mounted.
const ROOT: &str = "/sys/fs/cgroup";

/// The tightest memory limit over a cgroup and its ancestors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Limit {
	/// The smallest limit set on any of them.
	pub total: u64,
	/// The least room left under any of their limits.
	pub available: u64,
}

impl Limit {
	/// The bound under both limits.
	pub fn min(self, other: Self) -> Self {
		Self {
			total: self.total.min(other.total),
			available: self.available.min(other.available),
		}
	}
}

/// This process's cgroup v2 directory. Inside a private cgroup namespace the process
/// reports the root, and `/sys/fs/cgroup` is the container's own cgroup; on a host's
/// root it is the host's. `None` for a cgroup outside this namespace, which reports a
/// `..` path this process cannot see.
#[cfg(target_os = "linux")]
pub(super) fn own() -> Option<PathBuf> {
	let cgroups = std::fs::read_to_string("/proc/self/cgroup").ok()?;
	own_in(&cgroups)
}

fn own_in(cgroups: &str) -> Option<PathBuf> {
	let path = Path::new(
		cgroups
			.lines()
			.find_map(|line| line.strip_prefix("0::"))?
			.trim_start_matches('/'),
	);
	if path.components().any(|part| part == std::path::Component::ParentDir) {
		return None;
	}
	Some(Path::new(ROOT).join(path))
}

/// The cgroup v1 `memory` controller's path in `/proc/self/cgroup` contents.
fn v1_memory_in(cgroups: &str) -> Option<&Path> {
	cgroups.lines().find_map(|line| {
		let (id, rest) = line.split_once(':')?;
		let (controllers, path) = rest.split_once(':')?;
		// Hierarchy 0 is the cgroup v2 unified hierarchy; v1 controllers have a non-zero numeric ID
		// and a comma-separated controller list.
		let v1 = id.parse::<u64>().is_ok_and(|id| id != 0);
		(v1 && controllers.split(',').any(|controller| controller == "memory")).then_some(Path::new(path))
	})
}

/// Where `/proc/self/mountinfo` contents mount the cgroup v1 `memory` controller's `path`: its
/// directory and the mount point above it. A container usually keeps the host's path but
/// mounts only its own cgroup, so the path is relative to the mount's root. `None` for a path
/// no mount covers, which this process cannot see.
fn v1_mount_in(path: &Path, mountinfo: &str) -> Option<(PathBuf, PathBuf)> {
	mountinfo.lines().find_map(|line| {
		// `ID PARENT MAJOR:MINOR ROOT MOUNT OPTIONS [OPTIONAL...] - TYPE SOURCE SUPER_OPTIONS`
		let (mount, filesystem) = line.split_once(" - ")?;
		let mut filesystem = filesystem.split(' ');
		if filesystem.next()? != "cgroup" || !filesystem.nth(1)?.split(',').any(|option| option == "memory") {
			return None;
		}
		let mut mount = mount.split(' ').skip(3).map(unescape);
		let (root, point) = (mount.next()?, PathBuf::from(mount.next()?));
		let relative = path.strip_prefix(root).ok()?;
		if relative
			.components()
			.any(|part| part == std::path::Component::ParentDir)
		{
			return None;
		}
		Some((point.join(relative), point))
	})
}

/// Undo mountinfo's octal escapes of a space and a backslash, which systemd puts in unit names.
fn unescape(field: &str) -> String {
	field.replace("\\040", " ").replace("\\134", "\\")
}

/// The tightest memory limit on this process's own cgroup or its ancestors, preferring cgroup
/// v2 and reading v1 only where v2 sets none. `None` when neither bounds this process.
pub(super) fn lookup() -> Option<Limit> {
	let cgroups = std::fs::read_to_string("/proc/self/cgroup").ok()?;
	if let Some(leaf) = own_in(&cgroups)
		&& let Some(limit) = walk(&leaf, Path::new(ROOT), v2)
	{
		return Some(limit);
	}
	let path = v1_memory_in(&cgroups)?;
	let mountinfo = std::fs::read_to_string("/proc/self/mountinfo").ok()?;
	let (leaf, root) = v1_mount_in(path, &mountinfo)?;
	walk(&leaf, &root, v1)
}

/// Walk from `leaf` up to `root` inclusive, taking the minimum limit and room across every
/// directory where `limit` ([`v2`] or [`v1`]) finds one.
fn walk(leaf: &Path, root: &Path, limit: fn(&Path) -> Option<Limit>) -> Option<Limit> {
	leaf.ancestors()
		.take_while(|dir| dir.starts_with(root))
		.filter_map(limit)
		.reduce(Limit::min)
}

/// One cgroup v2 directory's own limit. Limit files that are missing or read `max`, or an
/// unreadable `memory.current`, add no bound.
fn v2(dir: &Path) -> Option<Limit> {
	let total = [read(&dir.join("memory.max")), read(&dir.join("memory.high"))]
		.into_iter()
		.flatten()
		.min()?;
	room(dir, total, "memory.current", "inactive_file")
}

/// One cgroup v1 `memory` directory's own limit. An unlimited cgroup reads a value near
/// `i64::MAX`, which the host's memory always undercuts.
///
/// `memory.usage_in_bytes` counts descendants, so the cache does too (`total_inactive_file`).
fn v1(dir: &Path) -> Option<Limit> {
	let total = read(&dir.join("memory.limit_in_bytes"))?;
	room(dir, total, "memory.usage_in_bytes", "total_inactive_file")
}

/// Room is the limit minus the `usage` file, less the `inactive` page cache in `memory.stat`
/// that the kernel reclaims first when the cgroup reaches its limit: a narrower take on the
/// host's `MemAvailable`, which also counts some active file pages.
/// Counting that cache as used would pin the pool at its floor under any slice whose
/// members write files, since reclaim holds such a slice at its limit.
fn room(dir: &Path, total: u64, usage: &str, inactive: &str) -> Option<Limit> {
	let current = read(&dir.join(usage))?;
	let reclaimable = stat(&dir.join("memory.stat"), inactive).unwrap_or(0);
	Some(Limit {
		total,
		available: total.saturating_sub(current.saturating_sub(reclaimable)),
	})
}

/// A byte count from a cgroup file; `None` when missing, unparsable, or `max`.
fn read(path: &Path) -> Option<u64> {
	std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

/// One key's byte count from a `memory.stat` file.
fn stat(path: &Path, key: &str) -> Option<u64> {
	let stats = std::fs::read_to_string(path).ok()?;
	stats
		.lines()
		.find_map(|line| line.strip_prefix(key)?.strip_prefix(' '))?
		.trim()
		.parse()
		.ok()
}

#[cfg(test)]
mod test;

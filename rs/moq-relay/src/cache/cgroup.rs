//! This process's cgroup v2 memory limits, counting `memory.high` as well as `memory.max`.
//!
//! sysinfo reads only `memory.max` and counts page cache as used, so a systemd unit bounded
//! by `MemoryHigh=` alone would look unlimited, and a slice full of reclaimable page cache
//! would look full.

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

/// This process's cgroup v2 directory. Inside a private cgroup namespace the process
/// reports the root, and `/sys/fs/cgroup` is the container's own cgroup; on a host's
/// root it is the host's. `None` for a cgroup outside this namespace, which reports a
/// `..` path this process cannot see.
pub(super) fn own() -> Option<PathBuf> {
	let cgroups = std::fs::read_to_string("/proc/self/cgroup").ok()?;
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

/// The tightest `memory.max` or `memory.high` from this process's cgroup up to the root,
/// or `None` when none is set (or this is not Linux cgroup v2).
pub(super) fn limit() -> Option<Limit> {
	walk(&own()?, Path::new(ROOT))
}

/// Walk from `leaf` up to `root` inclusive, taking the minimum limit and room across every
/// directory that sets one. A directory whose limit files are missing or read `max`, or
/// whose `memory.current` is unreadable, adds no bound.
///
/// Room is the limit minus `memory.current`, less the `inactive_file` page cache the kernel
/// reclaims first when the cgroup reaches its limit: a narrower take on the host's
/// `MemAvailable`, which also counts some active file pages.
/// Counting that cache as used would pin the pool at its floor under any slice whose
/// members write files, since reclaim holds such a slice at its `memory.high`.
fn walk(leaf: &Path, root: &Path) -> Option<Limit> {
	leaf.ancestors()
		.take_while(|dir| dir.starts_with(root))
		.filter_map(|dir| {
			let total = [read(&dir.join("memory.max")), read(&dir.join("memory.high"))]
				.into_iter()
				.flatten()
				.min()?;
			let current = read(&dir.join("memory.current"))?;
			let reclaimable = stat(&dir.join("memory.stat"), "inactive_file").unwrap_or(0);
			Some(Limit {
				total,
				available: total.saturating_sub(current.saturating_sub(reclaimable)),
			})
		})
		.reduce(|a, b| Limit {
			total: a.total.min(b.total),
			available: a.available.min(b.available),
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

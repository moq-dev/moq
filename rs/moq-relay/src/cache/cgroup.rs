//! This process's cgroup v2 memory limits, counting `memory.high` as well as `memory.max`.
//!
//! sysinfo reads only `memory.max`, so a systemd unit bounded by `MemoryHigh=` alone
//! (the kernel throttles and reclaims it there) would look unlimited and size the cache
//! against the whole host.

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
/// root it is the host's.
pub(super) fn own() -> Option<PathBuf> {
	let cgroups = std::fs::read_to_string("/proc/self/cgroup").ok()?;
	let path = cgroups.lines().find_map(|line| line.strip_prefix("0::"))?;
	Some(Path::new(ROOT).join(path.trim_start_matches('/')))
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
/// Room is `limit - memory.current`, page cache included: the kernel throttles at
/// `memory.high` by that same count, so this never reports room the kernel would reclaim
/// or throttle to give.
fn walk(leaf: &Path, root: &Path) -> Option<Limit> {
	leaf.ancestors()
		.take_while(|dir| dir.starts_with(root))
		.filter_map(|dir| {
			let total = [read(&dir.join("memory.max")), read(&dir.join("memory.high"))]
				.into_iter()
				.flatten()
				.min()?;
			let current = read(&dir.join("memory.current"))?;
			Some(Limit {
				total,
				available: total.saturating_sub(current),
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

#[cfg(test)]
mod test;

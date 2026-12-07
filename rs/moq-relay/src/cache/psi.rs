//! Linux memory pressure (PSI) triggers that wake the headroom governor.
//!
//! A trigger fires when tasks stall on memory for more than a threshold within a
//! window: the kernel reclaiming or swapping because something outside the cache
//! took the room. See the kernel's `Documentation/accounting/psi.rst`.

use std::fs::File;
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use tokio::io::Interest;
use tokio::io::unix::AsyncFd;

/// Fire once some task stalled on memory for 100 ms within a 2 s window. Two seconds
/// is the shortest window Linux lets an unprivileged process arm (since 6.5; earlier
/// kernels refuse unprivileged triggers, and the governor falls back to its interval).
const TRIGGER: &str = "some 100000 2000000";

/// The host-wide pressure file, which counts every task's stalls.
const HOST: &str = "/proc/pressure/memory";

/// Armed triggers, not yet registered with a runtime.
pub(super) struct Triggers(Vec<(PathBuf, File)>);

impl Triggers {
	/// Arm a trigger on this process's own cgroup and one on the host, keeping each
	/// that arms. `None` when neither does: no PSI, cgroup v1, or not permitted.
	pub(super) fn arm() -> Option<Self> {
		let mut paths = Vec::new();
		if let Some(cgroup) = own_cgroup() {
			paths.push(cgroup.join("memory.pressure"));
		}
		paths.push(PathBuf::from(HOST));

		let mut armed = Vec::new();
		for path in paths {
			match open(&path) {
				Ok(file) => armed.push((path, file)),
				Err(err) => tracing::debug!(path = %path.display(), %err, "memory pressure trigger unavailable"),
			}
		}
		(!armed.is_empty()).then_some(Self(armed))
	}

	/// Register every trigger with the current tokio runtime.
	pub(super) fn watch(self) -> io::Result<Watch> {
		let fds = self
			.0
			.into_iter()
			.map(|(_, file)| AsyncFd::with_interest(file, Interest::PRIORITY))
			.collect::<io::Result<_>>()?;
		Ok(Watch(fds))
	}
}

impl std::fmt::Debug for Triggers {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_list()
			.entries(self.0.iter().map(|(path, _)| path.display()))
			.finish()
	}
}

/// Registered triggers.
pub(super) struct Watch(Vec<AsyncFd<File>>);

impl Watch {
	/// Resolve once any trigger fires, or with the error that one reports.
	pub(super) async fn fired(&self) -> io::Result<()> {
		let waits = self.0.iter().map(|fd| {
			Box::pin(async move {
				let mut guard = fd.ready(Interest::PRIORITY).await?;
				if guard.ready().is_error() {
					return Err(io::Error::other("pressure trigger reported an error"));
				}
				guard.clear_ready();
				Ok(())
			})
		});
		futures::future::select_all(waits).await.0
	}
}

/// This process's cgroup v2 directory, unless it sits in the root, whose pressure is
/// the host's.
fn own_cgroup() -> Option<PathBuf> {
	let cgroups = std::fs::read_to_string("/proc/self/cgroup").ok()?;
	let path = cgroups.lines().find_map(|line| line.strip_prefix("0::"))?;
	let path = path.trim_start_matches('/');
	(!path.is_empty()).then(|| Path::new("/sys/fs/cgroup").join(path))
}

/// Open `path` and arm [`TRIGGER`] on it; the trigger lives as long as the file.
fn open(path: &Path) -> io::Result<File> {
	let mut file = std::fs::OpenOptions::new()
		.read(true)
		.write(true)
		.custom_flags(libc::O_NONBLOCK)
		.open(path)?;
	// One write: the kernel parses the whole trigger from a single buffer.
	let written = file.write(TRIGGER.as_bytes())?;
	if written != TRIGGER.len() {
		return Err(io::Error::other("short write arming the pressure trigger"));
	}
	Ok(file)
}

#[cfg(test)]
mod tests {
	use super::*;

	/// Every trigger that arms registers with the runtime, so the governor never fails
	/// starting on a host that offers PSI. A host without it arms none, which the
	/// governor answers with its interval.
	#[tokio::test]
	async fn armed_triggers_register() {
		if let Some(triggers) = Triggers::arm() {
			let count = triggers.0.len();
			assert_eq!(triggers.watch().expect("register").0.len(), count);
		}
	}
}

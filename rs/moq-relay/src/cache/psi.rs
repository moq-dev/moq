//! Linux memory pressure (PSI) triggers that wake the headroom governor.
//!
//! A trigger fires when tasks stall on memory for more than a threshold within a
//! window: the kernel reclaiming or swapping because something outside the cache
//! took the room. See the kernel's `Documentation/accounting/psi.rst`.

use std::fs::File;
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};

use futures::StreamExt;
use futures::channel::mpsc;

/// Fire once some task stalled on memory for 100 ms within a 2 s window. Two seconds
/// is the shortest window Linux lets an unprivileged process arm (since 6.5; earlier
/// kernels refuse unprivileged triggers, and the governor falls back to its interval).
///
/// NUL-terminated: `/proc/pressure/*` overwrites the last byte written with one, which
/// would otherwise cut the window to 200 ms and fail the unprivileged arm.
const TRIGGER: &[u8] = b"some 100000 2000000\0";

/// The host-wide pressure file, which counts every task's stalls.
const HOST: &str = "/proc/pressure/memory";

/// Armed triggers, watched from a thread of their own blocked in `poll(2)` so the
/// governor runs on any executor (the cluster driver needs no Tokio runtime). Dropping it
/// ends the thread and disarms the triggers.
pub(super) struct Watch {
	paths: Vec<PathBuf>,
	// Whether the trigger on this process's own cgroup armed, not just the host's.
	cgroup: bool,
	wakes: mpsc::Receiver<io::Result<()>>,
	// Dropping it hangs up the thread's end, which wakes the thread to return.
	_stop: UnixStream,
}

impl Watch {
	/// Arm a trigger on this process's own cgroup and one on the host, keeping each that
	/// arms, and start watching them. `None` when neither arms: no PSI, or not permitted.
	pub(super) fn start() -> io::Result<Option<Self>> {
		let cgroup = own_cgroup().map(|cgroup| cgroup.join("memory.pressure"));
		let candidates = cgroup
			.map(|path| (path, true))
			.into_iter()
			.chain([(PathBuf::from(HOST), false)]);

		let mut paths = Vec::new();
		let mut files = Vec::new();
		let mut covers_cgroup = false;
		for (path, is_cgroup) in candidates {
			match open(&path) {
				Ok(file) => {
					covers_cgroup |= is_cgroup;
					paths.push(path);
					files.push(file);
				}
				Err(err) => tracing::debug!(path = %path.display(), %err, "memory pressure trigger unavailable"),
			}
		}
		if files.is_empty() {
			return Ok(None);
		}
		Self::spawn(paths, files, covers_cgroup).map(Some)
	}

	/// Watch `files` from a thread of their own.
	fn spawn(paths: Vec<PathBuf>, files: Vec<File>, cgroup: bool) -> io::Result<Self> {
		let (stop, hangup) = UnixStream::pair()?;
		// One slot: a wake already pending covers any that fire before the governor takes it.
		let (fired, wakes) = mpsc::channel(0);
		std::thread::Builder::new()
			.name("moq-relay-psi".into())
			.spawn(move || wait(files, hangup, fired))?;
		Ok(Self {
			paths,
			cgroup,
			wakes,
			_stop: stop,
		})
	}

	/// A watch whose trigger never fires, standing in for an armed one in tests.
	/// `/dev/null` never reports `POLLPRI` and never hangs up.
	#[cfg(test)]
	pub(super) fn idle(cgroup: bool) -> Self {
		let file = File::open("/dev/null").expect("open /dev/null");
		Self::spawn(vec![PathBuf::from("/dev/null")], vec![file], cgroup).expect("watch")
	}

	/// Whether this process's own cgroup has a trigger armed, not only the host. Linux
	/// weights each group's stall time by that group's own busy CPUs, so a stall confined
	/// to a small cgroup can stay below the host trigger's threshold.
	pub(super) fn covers_cgroup(&self) -> bool {
		self.cgroup
	}

	/// Resolve once any trigger fires, or with the error that one reports.
	pub(super) async fn fired(&mut self) -> io::Result<()> {
		self.wakes
			.next()
			.await
			.unwrap_or_else(|| Err(io::Error::other("memory pressure watch ended")))
	}
}

impl std::fmt::Debug for Watch {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_list()
			.entries(self.paths.iter().map(|path| path.display()))
			.finish()
	}
}

/// Block on every trigger and `hangup`, sending a wake on each firing until `hangup` is
/// hung up or the governor stops listening.
fn wait(files: Vec<File>, hangup: UnixStream, mut fired: mpsc::Sender<io::Result<()>>) {
	let pollfd = |fd: i32, events: i16| libc::pollfd { fd, events, revents: 0 };
	let mut fds: Vec<_> = files
		.iter()
		.map(|file| pollfd(file.as_raw_fd(), libc::POLLPRI))
		.chain([pollfd(hangup.as_raw_fd(), libc::POLLIN)])
		.collect();
	let count = libc::nfds_t::try_from(fds.len()).expect("a handful of descriptors");

	loop {
		// SAFETY: `fds` holds `count` initialized entries, whose descriptors `files` and
		// `hangup` keep open for the call.
		let ready = unsafe { libc::poll(fds.as_mut_ptr(), count, -1) };
		if ready < 0 {
			// Only a signal or a transient allocation failure can fail it; poll again.
			continue;
		}
		let (triggers, stop) = fds.split_at_mut(files.len());
		if stop[0].revents != 0 || fired.is_closed() {
			return;
		}
		let mut any = false;
		for fd in triggers.iter_mut() {
			let revents = std::mem::take(&mut fd.revents);
			if revents & (libc::POLLERR | libc::POLLNVAL) != 0 {
				let _ = fired.try_send(Err(io::Error::other("pressure trigger reported an error")));
				return;
			}
			any |= revents & libc::POLLPRI != 0;
		}
		if any {
			// Full means a wake is already pending, which covers this one.
			let _ = fired.try_send(Ok(()));
		}
	}
}

/// This process's cgroup v2 directory. Inside a private cgroup namespace the process
/// reports the root, and `/sys/fs/cgroup` is the container's own cgroup; on a host's
/// root it is the host's, which only repeats [`HOST`].
fn own_cgroup() -> Option<PathBuf> {
	let cgroups = std::fs::read_to_string("/proc/self/cgroup").ok()?;
	let path = cgroups.lines().find_map(|line| line.strip_prefix("0::"))?;
	Some(Path::new("/sys/fs/cgroup").join(path.trim_start_matches('/')))
}

/// Open `path` and arm [`TRIGGER`] on it; the trigger lives as long as the file.
fn open(path: &Path) -> io::Result<File> {
	let mut file = std::fs::OpenOptions::new().read(true).write(true).open(path)?;
	// One write: the kernel parses the whole trigger from a single buffer.
	let written = file.write(TRIGGER)?;
	if written != TRIGGER.len() {
		return Err(io::Error::other("short write arming the pressure trigger"));
	}
	Ok(file)
}

#[cfg(test)]
mod tests {
	use super::*;

	/// Whatever triggers arm are watched outside any async runtime, so the governor never
	/// fails starting on a host that offers PSI. A host without it arms none, which the
	/// governor answers with its interval.
	#[test]
	fn armed_triggers_watch_without_a_runtime() {
		drop(Watch::start().expect("watch"));
	}

	/// The trigger the kernel parses, after it NUL-terminates the buffer in place, keeps
	/// its 2 s window.
	#[test]
	fn trigger_survives_the_kernel_terminator() {
		let mut parsed = TRIGGER.to_vec();
		*parsed.last_mut().unwrap() = 0;
		let text = std::ffi::CStr::from_bytes_until_nul(&parsed).unwrap().to_str().unwrap();
		assert_eq!(text, "some 100000 2000000");
	}
}

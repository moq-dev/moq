//! Which sockets this process holds, so a test can prove an owner closed its own.
//!
//! Record the owner's sockets while it serves, then ask which are [`still_open`] once it stops.
//! Binding the freed port again proves less: another process or a sibling test may have taken
//! it, and a sibling spawning a child lends that child every descriptor until it execs.
//!
//! Sockets are told apart by inode, read from this process's own descriptors: `/proc/net/udp`
//! is served in chunks that skip entries while other processes churn sockets.

use std::collections::HashSet;
use std::io;
use std::net::SocketAddr;
use std::os::fd::RawFd;
use std::path::Path;

/// The inodes of the UDP sockets this process holds bound to `addr`.
pub fn udp(addr: SocketAddr) -> HashSet<u64> {
	bound(libc::SOCK_DGRAM, addr, |_| {})
}

/// The inodes of the TCP listeners this process holds bound to `addr`. Accepted connections
/// share the address, but are not the listener's owner's to close.
pub fn tcp_listeners(addr: SocketAddr) -> HashSet<u64> {
	bound(libc::SOCK_STREAM, addr, |_| {})
}

/// Those of `sockets` some descriptor in this process still names.
///
/// A new socket never takes an open one's inode, so whoever binds the freed address next is
/// not mistaken for its previous owner.
pub fn still_open(sockets: &HashSet<u64>) -> HashSet<u64> {
	descriptors()
		.filter_map(|(_, path)| inode(&path))
		.filter(|inode| sockets.contains(inode))
		.collect()
}

/// `inspecting` runs on each match before it is confirmed, for a test to close it there.
fn bound(kind: libc::c_int, addr: SocketAddr, mut inspecting: impl FnMut(RawFd)) -> HashSet<u64> {
	let mut bound = HashSet::new();
	for (fd, path) in descriptors() {
		let Some(found) = inode(&path) else { continue };
		// Asked by number rather than through a duplicate, which would keep a socket open
		// after another thread closed it, and fail that thread's own check.
		let matches = option(fd, libc::SO_TYPE).is_ok_and(|found| found == kind)
			&& (kind != libc::SOCK_STREAM || option(fd, libc::SO_ACCEPTCONN).is_ok_and(|listening| listening != 0))
			&& local_addr(fd).is_ok_and(|local| local == Some(addr));
		if !matches {
			continue;
		}
		inspecting(fd);
		// The number may have passed to another socket since, so the answers above only count
		// if it still names the one it did before them.
		if inode(&path) == Some(found) {
			bound.insert(found);
		}
	}
	bound
}

/// Every descriptor this process has open, with the path that names it.
fn descriptors() -> impl Iterator<Item = (RawFd, std::path::PathBuf)> {
	std::fs::read_dir("/proc/self/fd")
		.expect("read /proc/self/fd")
		.filter_map(|entry| {
			let entry = entry.expect("read /proc/self/fd");
			let fd = entry.file_name().to_str()?.parse().ok()?;
			Some((fd, entry.path()))
		})
}

/// The inode of the socket at a `/proc/self/fd` path, or `None` for anything else.
fn inode(path: &Path) -> Option<u64> {
	use std::os::unix::fs::{FileTypeExt, MetadataExt};

	let meta = std::fs::metadata(path).ok()?;
	meta.file_type().is_socket().then(|| meta.ino())
}

/// An integer `SOL_SOCKET` option of whatever `fd` names.
fn option(fd: RawFd, name: libc::c_int) -> io::Result<libc::c_int> {
	let mut value: libc::c_int = 0;
	let mut len = size_of_val(&value) as libc::socklen_t;
	// SAFETY: `value` and `len` are valid for the kernel to write. A closed `fd` is an error.
	let rc = unsafe { libc::getsockopt(fd, libc::SOL_SOCKET, name, (&raw mut value).cast(), &mut len) };
	match rc {
		0 => Ok(value),
		_ => Err(io::Error::last_os_error()),
	}
}

/// The IP address `fd` is bound to, or `None` for another family's.
fn local_addr(fd: RawFd) -> io::Result<Option<SocketAddr>> {
	// SAFETY: `getsockname` initializes the storage and its length, or fails.
	let ((), addr) = unsafe {
		socket2::SockAddr::try_init(|storage, len| match libc::getsockname(fd, storage.cast(), len) {
			0 => Ok(()),
			_ => Err(io::Error::last_os_error()),
		})
	}?;
	Ok(addr.as_socket())
}

#[cfg(test)]
mod test;

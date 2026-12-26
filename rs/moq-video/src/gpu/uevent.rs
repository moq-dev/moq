//! The kernel's one-shot notices that a GPU was reset or given up, over netlink.

use std::io::ErrorKind;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::Path;

#[cfg(test)]
mod test;

/// What a driver announced about its device.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
	/// It was reset and works again.
	Reset,
	/// It does not work until something outside the driver recovers it.
	Wedged,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Event {
	/// The kernel's number for it, which only grows and is the same for every listener.
	pub sequence: u64,
	pub kind: Kind,
}

/// The number of the kernel's last event of any device, or 0 where sysfs does not show it.
pub(super) fn sequence() -> u64 {
	std::fs::read_to_string("/sys/kernel/uevent_seqnum")
		.ok()
		.and_then(|number| number.trim_end().parse().ok())
		.unwrap_or(0)
}

/// Collects one device's events from when it opens, for a poller to read later.
pub(super) struct Listener {
	socket: OwnedFd,
	/// The device's `DEVPATH`, up to its DRM nodes.
	prefix: String,
}

impl Listener {
	/// Listen for events of the device at sysfs path `device`, or `None` where the kernel
	/// offers this process no uevents.
	pub(super) fn open(device: &Path) -> Option<Self> {
		let prefix = format!("{}/drm/", device.to_str()?.strip_prefix("/sys")?);
		match socket() {
			Ok(socket) => Some(Self { socket, prefix }),
			Err(err) => {
				tracing::debug!(%err, "no kernel device events");
				None
			}
		}
	}

	/// Take the events that arrived since the last call, oldest first.
	///
	/// The socket's receive buffer bounds them: a caller that rarely drains loses the newest.
	pub(super) fn drain(&mut self) -> Vec<Event> {
		let mut events = Vec::new();
		// Larger than the kernel's own uevent buffer.
		let mut buffer = [0; 8192];
		loop {
			match receive(&self.socket, &mut buffer) {
				Ok(Some(message)) => events.extend(parse(message, &self.prefix)),
				Ok(None) => {}
				// `Other` includes `ENOBUFS`, which reports lost messages once and clears.
				Err(err) if err.kind() == ErrorKind::Interrupted || err.raw_os_error() == Some(libc::ENOBUFS) => {}
				Err(_) => return events,
			}
		}
	}
}

/// The event `message` carries for the device whose `DEVPATH` starts with `prefix`.
///
/// Every driver sends `WEDGED` with the recovery its device needs, `none` meaning it already
/// recovered. i915 predates that for a reset it recovered from, and ends one with `ERROR=0`.
fn parse(message: &[u8], prefix: &str) -> Option<Event> {
	let field = |key: &str| {
		message
			.split(|byte| *byte == 0)
			.filter_map(|field| std::str::from_utf8(field).ok())
			.find_map(|field| field.strip_prefix(key)?.strip_prefix('='))
	};
	if !field("DEVPATH")?.starts_with(prefix) {
		return None;
	}
	let kind = match (field("WEDGED"), field("ERROR")) {
		(Some("none"), _) => Kind::Reset,
		(Some(_), _) => Kind::Wedged,
		(None, Some("0")) => Kind::Reset,
		(None, _) => return None,
	};
	Some(Event {
		sequence: field("SEQNUM")?.parse().ok()?,
		kind,
	})
}

fn address(groups: u32) -> libc::sockaddr_nl {
	// SAFETY: all zeroes is a valid address.
	let mut address: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
	address.nl_family = libc::AF_NETLINK as libc::sa_family_t;
	address.nl_groups = groups;
	address
}

fn socket() -> std::io::Result<OwnedFd> {
	/// The kernel's own events, before udev reworks them.
	const KERNEL: u32 = 1;
	let flags = libc::SOCK_DGRAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK;
	// SAFETY: no pointers.
	let fd = unsafe { libc::socket(libc::AF_NETLINK, flags, libc::NETLINK_KOBJECT_UEVENT) };
	if fd < 0 {
		return Err(std::io::Error::last_os_error());
	}
	// SAFETY: the kernel just returned this descriptor, which nothing else owns.
	let socket = unsafe { OwnedFd::from_raw_fd(fd) };
	let address = address(KERNEL);
	// SAFETY: the address is live and its own size.
	let bound = unsafe {
		libc::bind(
			socket.as_raw_fd(),
			(&raw const address).cast(),
			size_of_val(&address) as libc::socklen_t,
		)
	};
	match bound {
		0 => Ok(socket),
		_ => Err(std::io::Error::last_os_error()),
	}
}

/// The next message, or `None` for one that did not come from the kernel.
fn receive<'a>(socket: &OwnedFd, buffer: &'a mut [u8]) -> std::io::Result<Option<&'a [u8]>> {
	let mut sender = address(0);
	let mut length = size_of_val(&sender) as libc::socklen_t;
	// SAFETY: both buffers are live, writable, and passed with their sizes.
	let read = unsafe {
		libc::recvfrom(
			socket.as_raw_fd(),
			buffer.as_mut_ptr().cast(),
			buffer.len(),
			0,
			(&raw mut sender).cast(),
			&mut length,
		)
	};
	let read = usize::try_from(read).map_err(|_| std::io::Error::last_os_error())?;
	Ok((sender.nl_pid == 0).then(|| &buffer[..read]))
}

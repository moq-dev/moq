//! The host's physical memory, read directly from each OS.

use std::io;

use super::cgroup::Limit;

/// Physical memory installed, and what could still be taken without swapping.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub(super) fn memory() -> io::Result<Limit> {
	let meminfo = std::fs::read_to_string("/proc/meminfo")?;
	parse(&meminfo).ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "/proc/meminfo lists no memory"))
}

/// Parse `/proc/meminfo` contents, whose values are in KiB. Linux before 3.14 lists no
/// `MemAvailable`, where `MemFree` stands in: it counts no page cache, so it reads low.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn parse(meminfo: &str) -> Option<Limit> {
	let field = |key: &str| -> Option<u64> {
		let value = meminfo
			.lines()
			.find_map(|line| line.strip_prefix(key)?.strip_prefix(':'))?;
		let kib: u64 = value.trim().strip_suffix("kB")?.trim_end().parse().ok()?;
		kib.checked_mul(1024)
	};
	Some(Limit {
		total: field("MemTotal")?,
		available: field("MemAvailable").or_else(|| field("MemFree"))?,
	})
}

/// Physical memory installed, and what could still be taken without swapping: the active,
/// inactive, and free pages, which XNU calls available non-compressed memory.
#[cfg(target_vendor = "apple")]
pub(super) fn memory() -> io::Result<Limit> {
	/// The host port, looked up once because every lookup takes another reference to it.
	#[expect(deprecated, reason = "one call does not earn a dependency on mach2")]
	static HOST: std::sync::LazyLock<libc::mach_port_t> = std::sync::LazyLock::new(|| {
		// SAFETY: takes no arguments and only returns a port name.
		unsafe { libc::mach_host_self() }
	});

	let mut total = 0u64;
	let mut len = size_of::<u64>();
	// SAFETY: the name is NUL-terminated, `hw.memsize` is a u64, and `len` is the size of the
	// u64 it is written to.
	let result = unsafe {
		libc::sysctlbyname(
			c"hw.memsize".as_ptr(),
			(&raw mut total).cast(),
			&mut len,
			std::ptr::null_mut(),
			0,
		)
	};
	if result != 0 {
		return Err(io::Error::last_os_error());
	}

	// SAFETY: a plain struct of integers, for which all zeroes is a value.
	let mut stats: libc::vm_statistics64 = unsafe { std::mem::zeroed() };
	let mut count = libc::HOST_VM_INFO64_COUNT;
	// SAFETY: `count` is the size of `stats` in the integers HOST_VM_INFO64 is written as, so the
	// kernel writes no further.
	let result = unsafe { libc::host_statistics64(*HOST, libc::HOST_VM_INFO64, (&raw mut stats).cast(), &mut count) };
	if result != libc::KERN_SUCCESS {
		return Err(io::Error::other(format!("host_statistics64 failed: {result}")));
	}
	// SAFETY: reads a constant and touches no memory of ours.
	let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
	let page = u64::try_from(page).map_err(|_| io::Error::last_os_error())?;

	let pages = u64::from(stats.active_count) + u64::from(stats.inactive_count) + u64::from(stats.free_count);
	Ok(Limit {
		total,
		available: pages.saturating_mul(page),
	})
}

/// Physical memory installed, and what could still be taken without swapping.
#[cfg(windows)]
pub(super) fn memory() -> io::Result<Limit> {
	use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};

	let mut status = MEMORYSTATUSEX {
		dwLength: size_of::<MEMORYSTATUSEX>() as u32,
		..Default::default()
	};
	// SAFETY: `status` is a live MEMORYSTATUSEX whose `dwLength` is its size, as the call requires.
	if unsafe { GlobalMemoryStatusEx(&mut status) } == 0 {
		return Err(io::Error::last_os_error());
	}
	Ok(Limit {
		total: status.ullTotalPhys,
		available: status.ullAvailPhys,
	})
}

/// BSDs and other hosts without a memory probe can use a fixed cache budget.
/// Disable headroom and set pins and any capacity in bytes to avoid the probe.
#[cfg(not(any(target_os = "linux", target_os = "android", target_vendor = "apple", windows)))]
pub(super) fn memory() -> io::Result<Limit> {
	Err(io::Error::new(
		io::ErrorKind::Unsupported,
		"host memory inspection is unavailable on this platform. Set cache.headroom = \"none\" \
		 and cache.pins in bytes. For a byte cap, set cache.capacity in bytes. Avoid percentages.",
	))
}

#[cfg(test)]
mod test;

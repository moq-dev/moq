//! NVIDIA Jetson's userspace V4L2 codec path.
//!
//! On a Jetson, `/dev/v4l2-nvdec` and `/dev/v4l2-nvenc` are placeholders: character device 1,3,
//! the same as `/dev/null`, so the kernel never sees an ioctl meant for the codec. `libnvv4l2`
//! opens them and routes every V4L2 call on the descriptor it returns to the hardware in
//! userspace, so a node it opened is driven only through its `v4l2_*` entry points. Its buffers
//! are the exception: each plane is exported as a DMA-BUF, which maps like any other.
//!
//! The library is loaded at runtime, the way the NVDEC, NVENC and VA-API backends load theirs,
//! so a build carries no `NEEDED libnvv4l2` and behaves as before wherever the library is absent.

use std::ffi::{CString, c_char, c_int, c_ulong, c_void};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::OnceLock;

/// Where to look for the library: its own name, which resolves through `LD_LIBRARY_PATH`, then
/// where JetPack installs it. The installed copy's soname is `libv4l2.so.0`, so the loader cache
/// files it under the stock libv4l's name and a bare `libnvv4l2.so` finds nothing; JetPack 7 puts
/// it in `nvidia/`, earlier releases in `tegra/`.
const LIBRARY: [&str; 3] = [
	"libnvv4l2.so",
	"/usr/lib/aarch64-linux-gnu/nvidia/libnvv4l2.so",
	"/usr/lib/aarch64-linux-gnu/tegra/libnvv4l2.so",
];

/// The placeholder nodes `libnvv4l2` drives, which no `/dev/video*` search finds.
pub(super) const NODES: [&str; 2] = ["/dev/v4l2-nvdec", "/dev/v4l2-nvenc"];

type Open = unsafe extern "C" fn(*const c_char, c_int, ...) -> c_int;
type Close = unsafe extern "C" fn(c_int) -> c_int;
type Ioctl = unsafe extern "C" fn(c_int, c_ulong, ...) -> c_int;

/// `libnvv4l2`'s entry points, kept alongside the library that backs them.
pub(super) struct Lib {
	open: Open,
	close: Close,
	ioctl: Ioctl,
	_library: libloading::Library,
}

/// The process's `libnvv4l2`, loaded on first use, or `None` where it is absent.
pub(super) fn lib() -> Option<&'static Lib> {
	static LIB: OnceLock<Option<Lib>> = OnceLock::new();
	LIB.get_or_init(|| match Lib::load() {
		Ok(lib) => Some(lib),
		Err(err) => {
			tracing::debug!(%err, "libnvv4l2 not loaded");
			None
		}
	})
	.as_ref()
}

impl Lib {
	fn load() -> Result<Self, libloading::Error> {
		// SAFETY: loading runs the library's initializers, which for libnvv4l2 only set up its
		// plugin table; nothing else in the process depends on the order they run in.
		let mut library = Err(libloading::Error::DlOpenUnknown);
		for name in LIBRARY {
			library = unsafe { libloading::Library::new(name) };
			if library.is_ok() {
				break;
			}
		}
		let library = library?;
		// SAFETY: each type is the prototype the library exports the symbol with: libv4l2's
		// `v4l2_open`, `v4l2_close` and `v4l2_ioctl`.
		unsafe {
			Ok(Self {
				open: *library.get::<Open>(b"v4l2_open\0")?,
				close: *library.get::<Close>(b"v4l2_close\0")?,
				ioctl: *library.get::<Ioctl>(b"v4l2_ioctl\0")?,
				_library: library,
			})
		}
	}
}

/// A node `libnvv4l2` opened, closed through it on drop.
pub(super) struct Fd {
	lib: &'static Lib,
	fd: c_int,
}

impl Fd {
	/// Open `path` through `lib` with `flags`.
	pub(super) fn open(lib: &'static Lib, path: &Path, flags: c_int) -> io::Result<Self> {
		let path =
			CString::new(path.as_os_str().as_bytes()).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
		// SAFETY: a NUL-terminated path, and flags with no `O_CREAT`, so no mode is read.
		match unsafe { (lib.open)(path.as_ptr(), flags) } {
			-1 => Err(io::Error::last_os_error()),
			fd => Ok(Self { lib, fd }),
		}
	}

	/// Issue `request` with `arg`.
	///
	/// # Safety
	///
	/// `arg` must point to the struct `request` is defined for, valid for the call.
	pub(super) unsafe fn ioctl(&self, request: c_ulong, arg: *mut c_void) -> io::Result<()> {
		// SAFETY: the caller's contract.
		match unsafe { (self.lib.ioctl)(self.fd, request, arg) } {
			-1 => Err(io::Error::last_os_error()),
			_ => Ok(()),
		}
	}
}

impl Drop for Fd {
	fn drop(&mut self) {
		// SAFETY: this descriptor came from `v4l2_open` and is closed once, here.
		unsafe { (self.lib.close)(self.fd) };
	}
}

#[cfg(test)]
mod tests {
	/// Wherever the library is absent, loading it fails quietly rather than taking the process
	/// down, and its nodes are never opened.
	#[test]
	fn an_absent_library_is_none() {
		if std::path::Path::new("/dev/v4l2-nvdec").exists() {
			return;
		}
		assert!(super::lib().is_none());
	}
}

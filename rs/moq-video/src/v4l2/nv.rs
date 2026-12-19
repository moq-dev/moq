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

use std::ffi::{CStr, CString, c_char, c_int, c_ulong, c_void};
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
///
/// JetPack is aarch64 only, and the structs [`super::nvbuf`] mirrors are its layouts, so no other
/// target looks for the library.
pub(super) fn lib() -> Option<&'static Lib> {
	static LIB: OnceLock<Option<Lib>> = OnceLock::new();
	if !cfg!(target_arch = "aarch64") {
		return None;
	}
	LIB.get_or_init(|| match Lib::load(&LIBRARY) {
		Ok(lib) => Some(lib),
		Err(err) => {
			tracing::debug!(%err, "libnvv4l2 not loaded");
			None
		}
	})
	.as_ref()
}

impl Lib {
	/// Load the first of `candidates` that loads.
	fn load(candidates: &[&str]) -> Result<Self, libloading::Error> {
		// SAFETY: loading runs the library's initializers, which for libnvv4l2 only set up its
		// plugin table; nothing else in the process depends on the order they run in.
		let mut library = Err(libloading::Error::DlOpenUnknown);
		for &name in candidates {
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
		let before = loaded();
		// SAFETY: a NUL-terminated path, and flags with no `O_CREAT`, so no mode is read.
		match unsafe { (lib.open)(path.as_ptr(), flags) } {
			-1 => Err(io::Error::last_os_error()),
			fd => {
				pin(&before);
				Ok(Self { lib, fd })
			}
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

/// The shared objects the process has loaded, by the path each was loaded from.
fn loaded() -> Vec<CString> {
	unsafe extern "C" fn collect(info: *mut libc::dl_phdr_info, _size: usize, names: *mut c_void) -> c_int {
		// SAFETY: `dl_iterate_phdr` passes a valid entry, and `names` is the vector below, which
		// outlives the iteration.
		unsafe {
			let name = (*info).dlpi_name;
			if !name.is_null() && *name != 0 {
				(*names.cast::<Vec<CString>>()).push(CStr::from_ptr(name).to_owned());
			}
		}
		0
	}
	let mut names = Vec::<CString>::new();
	// SAFETY: the callback only reads each entry while the loader holds it, and the pointer it
	// is handed is to `names`, live for the call.
	unsafe { libc::dl_iterate_phdr(Some(collect), (&raw mut names).cast()) };
	names
}

/// Keep every shared object loaded since `before` in the process for good.
///
/// `v4l2_open` loads `libnvv4l2`'s codec plugin, and with it libraries such as `libEGL` that
/// register per-thread destructors, then `v4l2_close` unloads the plugin and everything only it
/// held. On JetPack 6 that leaves the destructor pointing into unmapped code, and the next
/// thread to exit that had touched it crashes. Pinned, they outlive every descriptor, as they
/// would in a process that linked them.
fn pin(before: &[CString]) {
	for name in loaded() {
		if before.contains(&name) {
			continue;
		}
		// SAFETY: `RTLD_NOLOAD` only looks the object up, so no initializer runs; the handle it
		// returns holds a reference that is deliberately never released, and `RTLD_NODELETE`
		// keeps the object mapped even past that.
		let handle = unsafe { libc::dlopen(name.as_ptr(), libc::RTLD_NOW | libc::RTLD_NOLOAD | libc::RTLD_NODELETE) };
		if handle.is_null() {
			tracing::debug!(library = ?name, "could not pin a library libnvv4l2 loaded");
		}
	}
}

#[cfg(test)]
mod tests {
	/// Wherever the library is absent, loading it fails quietly rather than taking the process
	/// down.
	#[test]
	fn an_absent_library_is_an_error() {
		assert!(super::Lib::load(&["libmoq-video-absent-nvv4l2.so"]).is_err());
	}

	/// The libraries are loaded at runtime, so no build depends on them: nothing this binary
	/// links names `libnvv4l2` (whose soname is `libv4l2.so.0`) or NVIDIA's surface libraries.
	/// The reader below takes ELF64, which every target that looks for them builds.
	#[cfg(target_pointer_width = "64")]
	#[test]
	fn the_binary_needs_no_jetson_library() {
		let needed = needed(&std::fs::read("/proc/self/exe").expect("read the test binary"));
		assert!(!needed.is_empty(), "found no DT_NEEDED at all, so the reader is wrong");
		for name in needed {
			assert!(
				!["libnvv4l2", "libv4l2", "libnvbufsurface", "libnvbufsurftransform"]
					.iter()
					.any(|library| name.starts_with(library)),
				"the binary links {name}"
			);
		}
	}

	/// The `DT_NEEDED` names of a little-endian ELF64 file, read through its section headers:
	/// `.dynamic` and the string table its `sh_link` names.
	#[cfg(target_pointer_width = "64")]
	fn needed(elf: &[u8]) -> Vec<String> {
		const SHT_DYNAMIC: u32 = 6;
		const DT_NEEDED: u64 = 1;
		let u16_at = |at: usize| u16::from_le_bytes(elf[at..at + 2].try_into().unwrap()) as usize;
		let u32_at = |at: usize| u32::from_le_bytes(elf[at..at + 4].try_into().unwrap());
		let u64_at = |at: usize| u64::from_le_bytes(elf[at..at + 8].try_into().unwrap());
		assert_eq!(&elf[..6], b"\x7fELF\x02\x01", "not a little-endian ELF64 file");

		let (headers, size, count) = (u64_at(0x28) as usize, u16_at(0x3a), u16_at(0x3c));
		let section = |index: usize| headers + index * size;
		let Some(dynamic) = (0..count).map(section).find(|&at| u32_at(at + 4) == SHT_DYNAMIC) else {
			return Vec::new();
		};
		let strings = u64_at(section(u32_at(dynamic + 0x28) as usize) + 0x18) as usize;
		let (offset, length) = (u64_at(dynamic + 0x18) as usize, u64_at(dynamic + 0x20) as usize);

		(offset..offset + length)
			.step_by(16)
			.filter(|&entry| u64_at(entry) == DT_NEEDED)
			.map(|entry| {
				let name = &elf[strings + u64_at(entry + 8) as usize..];
				String::from_utf8_lossy(&name[..name.iter().position(|&b| b == 0).unwrap()]).into_owned()
			})
			.collect()
	}
}

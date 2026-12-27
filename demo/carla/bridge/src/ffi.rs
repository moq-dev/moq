//! The C ABI the CARLA plugin calls, declared in `include/carla_bridge.h`.
//!
//! One bridge per process, created by the first source that names a socket.
//! Every entry point reports failure through its return value and
//! [`carla_bridge_error`]; a panic is caught at the boundary and reported the
//! same way rather than unwinding into Unreal.

use std::cell::RefCell;
use std::ffi::{CStr, CString, c_char, c_int};
use std::os::fd::{FromRawFd, OwnedFd};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::sync::Once;

use anyhow::{Context, Result, anyhow, bail};
use parking_lot::Mutex;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::filter::LevelFilter;

use crate::{Bridge, Device, Format, Previous, Size, Source};

static BRIDGE: Mutex<Option<Bridge>> = Mutex::new(None);

thread_local! {
	static ERROR: RefCell<CString> = RefCell::new(CString::default());
}

/// The header's `CARLA_BRIDGE_ABI_VERSION`.
const ABI_VERSION: u32 = 1;

/// Opaque to C.
pub struct CarlaBridgeSource(Source);

/// `CarlaBridgeAcquired` in the header, filled in by `carla_bridge_source_acquire`.
#[repr(C)]
pub struct CarlaBridgeAcquired {
	slot: u32,
	previous: u32,
	wait: u64,
	ready: u64,
}

/// The header's channel orders for `carla_bridge_source_open`.
const RGBA: u32 = 0;
const BGRA: u32 = 1;

/// The header's `CARLA_BRIDGE_SLOT_*` values for [`CarlaBridgeAcquired::previous`].
const SLOT_FRESH: u32 = 0;
const SLOT_ENCODED: u32 = 1;
const SLOT_SKIPPED: u32 = 2;

/// Log to the simulator's stderr as `RUST_LOG` says, else at info.
///
/// Unreal installs no subscriber, and without one every event is dropped. A
/// Rust host that installed its own keeps it.
fn init_log() {
	static INIT: Once = Once::new();
	INIT.call_once(|| {
		let filter = EnvFilter::builder()
			.with_default_directive(LevelFilter::INFO.into())
			.from_env_lossy();
		let _ = tracing_subscriber::fmt()
			.with_env_filter(filter)
			.with_writer(std::io::stderr)
			.try_init();
	});
}

fn guard<T>(failed: T, body: impl FnOnce() -> Result<T>) -> T {
	let error = match catch_unwind(AssertUnwindSafe(body)) {
		Ok(Ok(value)) => return value,
		Ok(Err(err)) => format!("{err:#}"),
		Err(panic) => {
			let message = panic
				.downcast_ref::<&str>()
				.map(|s| s.to_string())
				.or_else(|| panic.downcast_ref::<String>().cloned())
				.unwrap_or_default();
			format!("CARLA bridge panicked: {message}")
		}
	};
	tracing::error!(%error, "CARLA bridge call failed");
	let error = CString::new(error.replace('\0', " ")).expect("NULs replaced");
	ERROR.with(|slot| *slot.borrow_mut() = error);
	failed
}

/// # Safety
/// `value` is NULL or a NUL-terminated string.
unsafe fn text<'a>(value: *const c_char, what: &str) -> Result<&'a str> {
	if value.is_null() {
		bail!("{what} is NULL");
	}
	// SAFETY: the caller passes a NUL-terminated string.
	unsafe { CStr::from_ptr(value) }
		.to_str()
		.with_context(|| format!("{what} is not UTF-8"))
}

/// # Safety
/// `source` is NULL or a live pointer from `carla_bridge_source_open`.
unsafe fn source<'a>(source: *const CarlaBridgeSource) -> Result<&'a Source> {
	// SAFETY: the caller passes a live source.
	unsafe { source.as_ref() }
		.map(|source| &source.0)
		.ok_or_else(|| anyhow!("source is NULL"))
}

/// The C ABI version this library implements; matches `CARLA_BRIDGE_ABI_VERSION` in `include/carla_bridge.h`.
#[unsafe(no_mangle)]
pub extern "C" fn carla_bridge_abi_version() -> u32 {
	ABI_VERSION
}

/// Register a camera; see `include/carla_bridge.h`.
///
/// # Safety
/// `socket` and `stream` are NUL-terminated strings, and `device_uuid` and
/// `driver_uuid` each point at 16 bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn carla_bridge_source_open(
	socket: *const c_char,
	stream: *const c_char,
	device_uuid: *const u8,
	driver_uuid: *const u8,
	width: u32,
	height: u32,
	channels: u32,
	slots: u32,
) -> *mut CarlaBridgeSource {
	guard(std::ptr::null_mut(), || {
		init_log();
		// SAFETY: forwarded from the caller.
		let socket = unsafe { text(socket, "socket") }?;
		// SAFETY: forwarded from the caller.
		let stream = unsafe { text(stream, "stream") }?;
		if device_uuid.is_null() || driver_uuid.is_null() {
			bail!("device or driver UUID is NULL");
		}
		// SAFETY: the caller passes 16 readable bytes for each.
		let device = Device {
			device_uuid: unsafe { *device_uuid.cast::<[u8; 16]>() },
			driver_uuid: unsafe { *driver_uuid.cast::<[u8; 16]>() },
			render_node: None,
		};
		let format = match channels {
			RGBA => Format::Rgba8,
			BGRA => Format::Bgra8,
			other => bail!("unknown channel order {other}"),
		};

		let mut bridge = BRIDGE.lock();
		let bridge = match &mut *bridge {
			Some(bridge) if bridge.path() == Path::new(socket) => bridge,
			Some(bridge) => bail!("the bridge already listens on {}", bridge.path().display()),
			None => bridge.insert(Bridge::listen(socket)?),
		};
		let source = bridge.source(stream, device, Size::new(width, height), format, slots as usize)?;
		Ok(Box::into_raw(Box::new(CarlaBridgeSource(source))))
	})
}

/// # Safety
/// `source` is a live source; the descriptors are owned by the caller and
/// consumed by this call whatever it returns. They export the image and
/// timeline semaphore the header describes, kept alive until the source closes
/// and the producer's own last copy into the slot has finished.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn carla_bridge_source_import(
	source_: *mut CarlaBridgeSource,
	slot: u32,
	memory_fd: c_int,
	timeline_fd: c_int,
	allocation_size: u64,
	memory_type: u32,
) -> c_int {
	// Owned first, so an early error still closes them.
	// SAFETY: the caller transfers ownership of both descriptors.
	let memory = (memory_fd >= 0).then(|| unsafe { OwnedFd::from_raw_fd(memory_fd) });
	// SAFETY: as above.
	let timeline = (timeline_fd >= 0).then(|| unsafe { OwnedFd::from_raw_fd(timeline_fd) });
	guard(-1, || {
		let (Some(memory), Some(timeline)) = (memory, timeline) else {
			bail!("invalid file descriptor");
		};
		// SAFETY: forwarded from the caller, including `Source::import`'s contract.
		unsafe { source(source_)?.import(slot as usize, memory, timeline, allocation_size, memory_type) }?;
		Ok(0)
	})
}

/// # Safety
/// `source` is a live source.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn carla_bridge_source_wanted(source_: *const CarlaBridgeSource) -> bool {
	// SAFETY: forwarded from the caller.
	guard(false, || Ok(unsafe { source(source_) }?.wanted()))
}

/// # Safety
/// `source` is a live source and `acquired` is writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn carla_bridge_source_acquire(
	source_: *mut CarlaBridgeSource,
	acquired: *mut CarlaBridgeAcquired,
) -> c_int {
	guard(-1, || {
		if acquired.is_null() {
			bail!("output pointer is NULL");
		}
		// SAFETY: forwarded from the caller.
		let Some(slot) = unsafe { source(source_) }?.acquire()? else {
			return Ok(0);
		};
		let (previous, wait) = match slot.previous {
			Previous::Fresh => (SLOT_FRESH, 0),
			Previous::Encoded { complete } => (SLOT_ENCODED, complete),
			Previous::Skipped { ready } => (SLOT_SKIPPED, ready),
		};
		// SAFETY: the caller passes a writable output.
		unsafe {
			acquired.write(CarlaBridgeAcquired {
				slot: slot.index as u32,
				previous,
				wait,
				ready: slot.ready,
			});
		}
		Ok(1)
	})
}

/// # Safety
/// `source` is a live source, and the producer queued the slot's handoff as
/// the header's per-frame sequence describes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn carla_bridge_source_submit(
	source_: *mut CarlaBridgeSource,
	slot: u32,
	frame: u64,
	timestamp_us: u64,
) -> c_int {
	guard(-1, || {
		// SAFETY: forwarded from the caller, including `Source::submit`'s contract.
		unsafe { source(source_)?.submit(slot as usize, frame, timestamp_us) }?;
		Ok(0)
	})
}

/// # Safety
/// `source` is a live source.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn carla_bridge_source_cancel(source_: *mut CarlaBridgeSource, slot: u32) -> c_int {
	guard(-1, || {
		// SAFETY: forwarded from the caller.
		unsafe { source(source_) }?.cancel(slot as usize)?;
		Ok(0)
	})
}

/// Report that the producer can no longer feed a camera; see
/// `include/carla_bridge.h`.
///
/// # Safety
/// `source` is a live source and `message` a NUL-terminated string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn carla_bridge_source_fail(source_: *mut CarlaBridgeSource, message: *const c_char) -> c_int {
	guard(-1, || {
		// SAFETY: forwarded from the caller.
		let message = unsafe { text(message, "message") }?;
		// SAFETY: forwarded from the caller.
		unsafe { source(source_) }?.fail(message);
		Ok(0)
	})
}

/// # Safety
/// `source` is NULL or a live source, which this call frees.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn carla_bridge_source_close(source_: *mut CarlaBridgeSource) {
	guard((), || {
		if !source_.is_null() {
			// SAFETY: the caller hands back the pointer `open` returned, once.
			drop(unsafe { Box::from_raw(source_) });
		}
		Ok(())
	})
}

/// The calling thread's last error, valid until its next bridge call.
#[unsafe(no_mangle)]
pub extern "C" fn carla_bridge_error() -> *const c_char {
	ERROR.with(|slot| slot.borrow().as_ptr())
}

#[cfg(test)]
mod test;

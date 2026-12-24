//! NVIDIA's management library, which ships with the driver and is loaded at runtime.

use std::ffi::{CString, c_char, c_int, c_uint, c_ulonglong, c_void};

use libloading::Library;

use super::{Memory, Reading, Utilization};

#[cfg(test)]
mod test;

/// NVIDIA's PCI vendor ID.
pub(super) const VENDOR: u32 = 0x10de;

/// An `nvmlReturn_t`.
type Status = c_int;
type Handle = *mut c_void;

const SUCCESS: Status = 0;
/// The GPU fell off the bus or is otherwise inaccessible.
const GPU_IS_LOST: Status = 15;
const RESET_REQUIRED: Status = 16;

#[repr(C)]
#[derive(Default)]
struct RawMemory {
	total: c_ulonglong,
	free: c_ulonglong,
	used: c_ulonglong,
}

type Lifecycle = unsafe extern "C" fn() -> Status;
type ByUuid = unsafe extern "C" fn(*const c_char, *mut Handle) -> Status;
type MemoryInfo = unsafe extern "C" fn(Handle, *mut RawMemory) -> Status;
type EncoderStats = unsafe extern "C" fn(Handle, *mut c_uint, *mut c_uint, *mut c_uint) -> Status;
type EngineUtilization = unsafe extern "C" fn(Handle, *mut c_uint, *mut c_uint) -> Status;

/// The entry points used here, as `nvml.h` declares them.
struct Api {
	shutdown: Lifecycle,
	memory: MemoryInfo,
	encoder_stats: EncoderStats,
	encoder: EngineUtilization,
	decoder: EngineUtilization,
}

pub(super) struct Device {
	api: Api,
	handle: Handle,
	/// Keeps the entry points valid. Tests supply their own instead.
	_library: Option<Library>,
}

// SAFETY: NVML is thread-safe, and its device handles belong to the process rather than a thread.
unsafe impl Send for Device {}
unsafe impl Sync for Device {}

impl Device {
	/// `None` when the host has no NVML or it does not know the device.
	pub(super) fn open(uuid: [u8; 16]) -> Option<Self> {
		match Self::load(uuid) {
			Ok(device) => Some(device),
			Err(err) => {
				tracing::debug!(%err, "no NVML device");
				None
			}
		}
	}

	fn load(uuid: [u8; 16]) -> anyhow::Result<Self> {
		// SAFETY: the driver's library is sound to load, each signature is the one `nvml.h`
		// declares, and the device holds the library for as long as the pointers.
		unsafe {
			let library = Library::new("libnvidia-ml.so.1")?;
			let init = *library.get::<Lifecycle>(b"nvmlInit_v2\0")?;
			let by_uuid = *library.get::<ByUuid>(b"nvmlDeviceGetHandleByUUID\0")?;
			let api = Api {
				shutdown: *library.get(b"nvmlShutdown\0")?,
				memory: *library.get(b"nvmlDeviceGetMemoryInfo\0")?,
				encoder_stats: *library.get(b"nvmlDeviceGetEncoderStats\0")?,
				encoder: *library.get(b"nvmlDeviceGetEncoderUtilization\0")?,
				decoder: *library.get(b"nvmlDeviceGetDecoderUtilization\0")?,
			};
			let status = init();
			anyhow::ensure!(status == SUCCESS, "nvmlInit_v2: status {status}");
			// From here the drop shuts NVML down.
			let mut device = Self {
				api,
				handle: std::ptr::null_mut(),
				_library: Some(library),
			};
			let name = CString::new(name(uuid))?;
			let status = by_uuid(name.as_ptr(), &mut device.handle);
			anyhow::ensure!(status == SUCCESS, "nvmlDeviceGetHandleByUUID: status {status}");
			Ok(device)
		}
	}

	pub(super) fn read(&self) -> Reading {
		let mut lost = false;
		let mut value = |status| {
			lost |= matches!(status, GPU_IS_LOST | RESET_REQUIRED);
			(status == SUCCESS).then_some(())
		};
		let mut memory = RawMemory::default();
		let (mut sessions, mut fps, mut latency) = (0, 0, 0);
		let (mut encoder, mut decoder, mut period) = (0, 0, 0);
		// SAFETY: the handle is this library's, and every pointer is to a live local.
		let [memory_status, sessions_status, encoder_status, decoder_status] = unsafe {
			[
				(self.api.memory)(self.handle, &mut memory),
				(self.api.encoder_stats)(self.handle, &mut sessions, &mut fps, &mut latency),
				(self.api.encoder)(self.handle, &mut encoder, &mut period),
				(self.api.decoder)(self.handle, &mut decoder, &mut period),
			]
		};
		let percent = |percent: c_uint| percent.min(100) as f32 / 100.0;
		Reading {
			memory: value(memory_status).map(|()| Memory {
				used: memory.used,
				total: memory.total,
			}),
			encoders: value(sessions_status).map(|()| sessions),
			utilization: Utilization {
				encoder: value(encoder_status).map(|()| percent(encoder)),
				decoder: value(decoder_status).map(|()| percent(decoder)),
			},
			lost,
		}
	}
}

impl Drop for Device {
	fn drop(&mut self) {
		// SAFETY: pairs with the init in `load`; NVML counts them, so other users keep theirs.
		unsafe { (self.api.shutdown)() };
	}
}

/// NVML's spelling of the UUID that Vulkan and CUDA report as bytes.
fn name(uuid: [u8; 16]) -> String {
	let hex = crate::frame::vulkan::uuid(uuid);
	format!(
		"GPU-{}-{}-{}-{}-{}",
		&hex[..8],
		&hex[8..12],
		&hex[12..16],
		&hex[16..20],
		&hex[20..]
	)
}

//! What one GPU has left and whether it still works, for deciding if another
//! encode or decode fits.
//!
//! Open a [`Monitor`] for the device a [`Surface::Vulkan`](crate::Surface::Vulkan)
//! names and call [`Monitor::snapshot`] about once a second. The caller writes no
//! vendor code: each value comes from the narrowest source that reports it, and is
//! `None` where the driver, its version, or this process's permissions provide none.
//! Policy (thresholds, admission, draining) is the caller's.
//!
//! | Value | NVIDIA | AMD (`amdgpu`) | Intel (`i915`) |
//! |---|---|---|---|
//! | [`Process`] sessions | counted here | counted here | counted here |
//! | [`Process::memory_available`] | Vulkan | Vulkan | Vulkan |
//! | [`Device::encoders`] | NVML | none | none |
//! | [`Device::memory`] | NVML | sysfs | none |
//! | [`Device::utilization`] | NVML | sysfs, while the GPU is awake | perf, with `CAP_PERFMON` |
//! | [`Device::health`] | NVML, codec errors | reset events, codec errors | reset and wedge events, codec errors |
//!
//! Intel's `xe` driver reports what `i915` does except utilization, and no event for a
//! reset it recovered from. VA-API and NVDEC have no device-lost status, so a device lost
//! under them shows only through what the driver reports.

#[cfg(all(test, feature = "nvidia"))]
mod nvidia;
#[cfg(test)]
mod test;
#[cfg(all(test, feature = "vaapi"))]
mod vaapi_gpu;

mod amdgpu;
mod i915;
#[cfg(feature = "nvidia")]
mod nvml;
pub(crate) mod record;
mod uevent;
pub(crate) mod vulkan;

use std::sync::Arc;

use crate::Error;
use record::{Identity, Record};

/// A device's capacity and health at one moment.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct Snapshot {
	/// What this process uses and may still use.
	pub process: Process,
	/// What the device reports across every process.
	pub device: Device,
}

/// This process's share of a device.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct Process {
	/// Hardware encoder sessions this crate holds open, in this process.
	pub encoders: usize,
	/// Hardware decoder sessions this crate holds open, in this process.
	pub decoders: usize,
	/// Bytes of GPU memory the driver estimates this process can still allocate, given
	/// what other processes use. Covers the one heap with the most room.
	pub memory_available: Option<u64>,
}

/// A device as a whole, across every process using it.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct Device {
	/// The model name its Vulkan driver reports.
	pub model: String,
	/// Whether the device works.
	pub health: Health,
	/// Encoder sessions open in every process.
	pub encoders: Option<u32>,
	/// The most encoder sessions the driver allows at once. No driver known today
	/// reports its limit, including NVIDIA's on consumer cards.
	pub max_encoders: Option<u32>,
	/// Dedicated memory in use and installed.
	pub memory: Option<Memory>,
	/// How busy the video engines are.
	pub utilization: Utilization,
}

/// Whether a device works.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Health {
	/// Nothing says otherwise.
	Usable,
	/// The device reset since the last snapshot and works again, but lost the work it held.
	Reset,
	/// The driver gave the device up, or a codec here lost it and nothing has shown it work since.
	Lost,
}

/// Device memory, in bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Memory {
	/// Bytes in use by every process and the driver.
	pub used: u64,
	/// Bytes installed.
	pub total: u64,
}

/// The busy share of a device's video engines, from 0.0 to 1.0.
///
/// A device that encodes and decodes on the same engines reports them as both.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
#[non_exhaustive]
pub struct Utilization {
	/// The engines that encode.
	pub encoder: Option<f32>,
	/// The engines that decode.
	pub decoder: Option<f32>,
}

impl Utilization {
	/// The same engines doing both.
	fn shared(busy: Option<f32>) -> Self {
		Self {
			encoder: busy,
			decoder: busy,
		}
	}
}

/// What a driver reports for the whole device.
#[derive(Debug, Default, PartialEq)]
struct Reading {
	lost: bool,
	encoders: Option<u32>,
	memory: Option<Memory>,
	utilization: Utilization,
}

/// The device-wide source for the driver running a device.
enum Driver {
	#[cfg(feature = "nvidia")]
	Nvidia(nvml::Device),
	Amdgpu(amdgpu::Device),
	I915(i915::Device),
	/// Reports nothing beyond Vulkan and this process's own sessions.
	Other,
}

impl Driver {
	fn read(&mut self) -> Reading {
		match self {
			#[cfg(feature = "nvidia")]
			Self::Nvidia(device) => device.read(),
			Self::Amdgpu(device) => device.read(),
			Self::I915(device) => device.read(),
			Self::Other => Reading::default(),
		}
	}
}

/// Watches one GPU, holding what its values are measured against between snapshots.
pub struct Monitor {
	physical: vulkan::Physical,
	/// CUDA names the device by UUID, and every other API by render node.
	records: Vec<Watch>,
	events: Option<uevent::Listener>,
	driver: Driver,
}

/// A process-wide record and the last recovery this monitor reported from it.
struct Watch {
	record: Arc<Record>,
	recovered: u64,
}

impl Watch {
	fn new(identity: Identity) -> Self {
		let record = Record::of(identity);
		let recovered = record.read().recovered;
		Self { record, recovered }
	}
}

/// Record a driver's `event` for a device known by `records`.
fn announce(records: &[Watch], event: uevent::Event) {
	match event.kind {
		uevent::Kind::Reset => records.iter().for_each(|watch| watch.record.reset(event.sequence)),
		// Only on the render node's record, which a device with events always has: every codec
		// here on a driver that sends this records there, so work on a recovered device clears it.
		uevent::Kind::Wedged => {
			if let Some(node) = records.last() {
				node.record.wedged(event.sequence);
			}
		}
	}
}

impl Monitor {
	/// Watch the GPU with `device`'s UUID.
	///
	/// Fails when no Vulkan driver here exposes it. A driver interface that is missing
	/// only leaves its values out of each [`Snapshot`].
	pub fn new(device: &crate::frame::vulkan::Device) -> Result<Self, Error> {
		let physical = vulkan::Physical::open(device.device_uuid)?;
		let node = physical.render_node.or(device.render_node);
		let kernel = node.and_then(crate::device::Kernel::of);
		let driver = match &kernel {
			Some(kernel) if kernel.driver == "amdgpu" => Some(Driver::Amdgpu(amdgpu::Device::new(&kernel.path))),
			Some(kernel) if kernel.driver == "i915" => i915::Device::open(&kernel.path).map(Driver::I915),
			// The proprietary driver needs no render node, so its devices are known by vendor.
			#[cfg(feature = "nvidia")]
			_ if physical.vendor == nvml::VENDOR => nvml::Device::open(device.device_uuid).map(Driver::Nvidia),
			_ => None,
		};
		Ok(Self {
			physical,
			records: std::iter::once(Identity::Uuid(device.device_uuid))
				.chain(node.map(Identity::RenderNode))
				.map(Watch::new)
				.collect(),
			events: kernel.and_then(|kernel| uevent::Listener::open(&kernel.path)),
			driver: driver.unwrap_or(Driver::Other),
		})
	}

	/// Read the device now.
	///
	/// [`Health::Reset`] covers the time since the previous snapshot, or since
	/// [`new`](Self::new) for the first. So does `i915`'s [`Utilization`], while NVIDIA's and
	/// AMD's covers a recent window that their driver picks.
	pub fn snapshot(&mut self) -> Snapshot {
		for event in self.events.iter_mut().flat_map(uevent::Listener::drain) {
			announce(&self.records, event);
		}
		let reading = self.driver.read();
		let mut lost = reading.lost;
		let mut reset = false;
		let (mut encoders, mut decoders) = (0, 0);
		for watch in &mut self.records {
			let state = watch.record.read();
			encoders += state.encoders;
			decoders += state.decoders;
			lost |= state.is_lost();
			reset |= state.recovered != watch.recovered;
			watch.recovered = state.recovered;
		}
		Snapshot {
			process: Process {
				encoders,
				decoders,
				memory_available: self.physical.memory_available(),
			},
			device: Device {
				model: self.physical.model.clone(),
				health: match (lost, reset) {
					(true, _) => Health::Lost,
					(false, true) => Health::Reset,
					(false, false) => Health::Usable,
				},
				encoders: reading.encoders,
				max_encoders: None,
				memory: reading.memory,
				utilization: reading.utilization,
			},
		}
	}
}

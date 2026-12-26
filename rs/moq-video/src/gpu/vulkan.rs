//! A physical device as any Vulkan driver describes it, without opening a logical one.

use ash::vk;

use crate::Error;

#[cfg(test)]
mod test;

/// A loaded Vulkan instance, destroyed as it drops.
pub(crate) struct Instance {
	pub(crate) raw: ash::Instance,
	#[cfg_attr(
		not(feature = "vulkan-video"),
		expect(
			dead_code,
			reason = "held so the library outlives the instance; only Vulkan Video calls it"
		)
	)]
	pub(crate) entry: ash::Entry,
}

impl Instance {
	pub(crate) fn open() -> Result<Self, Error> {
		// SAFETY: the entry outlives every object whose functions come from it.
		let entry =
			unsafe { ash::Entry::load() }.map_err(|e| Error::Unsupported(format!("Vulkan is unavailable: {e}")))?;
		let app = vk::ApplicationInfo::default().api_version(vk::API_VERSION_1_3);
		// SAFETY: the create info only borrows the live application info.
		let raw = unsafe { entry.create_instance(&vk::InstanceCreateInfo::default().application_info(&app), None) }
			.map_err(failed("create instance"))?;
		Ok(Self { raw, entry })
	}

	/// The first physical device whose identity `matches`.
	pub(crate) fn find(
		&self,
		matches: impl Fn(&vk::PhysicalDeviceIDProperties) -> bool,
	) -> Result<Option<vk::PhysicalDevice>, Error> {
		// SAFETY: the instance is live.
		let devices = unsafe { self.raw.enumerate_physical_devices() }.map_err(failed("enumerate devices"))?;
		Ok(devices.into_iter().find(|&physical| {
			let mut id = vk::PhysicalDeviceIDProperties::default();
			let mut properties = vk::PhysicalDeviceProperties2::default().push_next(&mut id);
			// SAFETY: the device belongs to this instance and the chain is live.
			unsafe { self.raw.get_physical_device_properties2(physical, &mut properties) };
			matches(&id)
		}))
	}

	/// Whether the driver of `physical`, a device of this instance, has the extension `name`.
	fn supports(&self, physical: vk::PhysicalDevice, name: &std::ffi::CStr) -> Result<bool, Error> {
		// SAFETY: the device belongs to this instance.
		let extensions = unsafe { self.raw.enumerate_device_extension_properties(physical) }
			.map_err(failed("enumerate extensions"))?;
		Ok(extensions.iter().any(|e| e.extension_name_as_c_str() == Ok(name)))
	}

	/// The render node's `dev_t` of `physical`, a device of this instance, where its driver names one.
	pub(crate) fn render_node(&self, physical: vk::PhysicalDevice) -> Result<Option<u64>, Error> {
		if !self.supports(physical, ash::ext::physical_device_drm::NAME)? {
			return Ok(None);
		}
		let mut node = vk::PhysicalDeviceDrmPropertiesEXT::default();
		let mut properties = vk::PhysicalDeviceProperties2::default().push_next(&mut node);
		// SAFETY: the device belongs to this instance, and its driver supports the chained structure.
		unsafe { self.raw.get_physical_device_properties2(physical, &mut properties) };
		Ok((node.has_render == vk::TRUE).then(|| libc::makedev(node.render_major as u32, node.render_minor as u32)))
	}
}

impl Drop for Instance {
	fn drop(&mut self) {
		// SAFETY: devices own this instance and are destroyed first.
		unsafe { self.raw.destroy_instance(None) };
	}
}

fn failed(operation: &str) -> impl FnOnce(vk::Result) -> Error {
	move |error| Error::codec(anyhow::anyhow!("Vulkan {operation}: {error}"))
}

/// One physical device and the properties of it that never change.
pub(super) struct Physical {
	instance: Instance,
	raw: vk::PhysicalDevice,
	/// Whether the driver reports `VK_EXT_memory_budget`.
	budget: bool,
	pub(super) model: String,
	/// The PCI vendor ID.
	#[cfg(feature = "nvidia")]
	pub(super) vendor: u32,
	/// The render node's `dev_t`, where the driver names one.
	pub(super) render_node: Option<u64>,
}

impl Physical {
	pub(super) fn open(uuid: [u8; 16]) -> Result<Self, Error> {
		let instance = Instance::open()?;
		let raw = instance.find(|id| id.device_uuid == uuid)?.ok_or_else(|| {
			Error::Unsupported(format!(
				"no Vulkan driver exposes device {}",
				crate::frame::vulkan::uuid(uuid)
			))
		})?;
		// SAFETY: the device was found on this instance.
		let properties = unsafe { instance.raw.get_physical_device_properties(raw) };
		Ok(Self {
			budget: instance.supports(raw, ash::ext::memory_budget::NAME)?,
			model: properties
				.device_name_as_c_str()
				.unwrap_or_default()
				.to_string_lossy()
				.into_owned(),
			#[cfg(feature = "nvidia")]
			vendor: properties.vendor_id,
			render_node: instance.render_node(raw)?,
			instance,
			raw,
		})
	}

	/// Bytes this process may still allocate on the device.
	pub(super) fn memory_available(&self) -> Option<u64> {
		if !self.budget {
			return None;
		}
		let mut budget = vk::PhysicalDeviceMemoryBudgetPropertiesEXT::default();
		let mut memory = vk::PhysicalDeviceMemoryProperties2::default().push_next(&mut budget);
		// SAFETY: the driver supports the chained structure, and the device is on this instance.
		unsafe {
			self.instance
				.raw
				.get_physical_device_memory_properties2(self.raw, &mut memory)
		};
		let memory = memory.memory_properties;
		headroom(memory.memory_heaps_as_slice(), &budget)
	}
}

/// The most room in any one device-local heap: an allocation cannot span heaps, and some
/// drivers list a CPU-visible window over the same memory as a heap of its own.
///
/// `heapUsage` may pass `heapBudget`, which leaves none.
fn headroom(heaps: &[vk::MemoryHeap], budget: &vk::PhysicalDeviceMemoryBudgetPropertiesEXT) -> Option<u64> {
	heaps
		.iter()
		.zip(budget.heap_budget.iter().zip(&budget.heap_usage))
		.filter(|(heap, _)| heap.flags.contains(vk::MemoryHeapFlags::DEVICE_LOCAL))
		.map(|(_, (budget, usage))| budget.saturating_sub(*usage))
		.max()
}

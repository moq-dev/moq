use std::os::fd::{AsRawFd, OwnedFd};
use std::sync::Arc;

use ash::vk;

use super::{check, device::Device, unsupported};
use crate::Error;

pub(super) struct Command {
	device: Arc<Device>,
	pool: vk::CommandPool,
	pub(super) raw: vk::CommandBuffer,
}

impl Command {
	pub(super) fn new(device: &Arc<Device>, family: u32) -> Result<Self, Error> {
		// SAFETY: the queue family was enabled on this device.
		let pool = check("create command pool", unsafe {
			device
				.raw
				.create_command_pool(&vk::CommandPoolCreateInfo::default().queue_family_index(family), None)
		})?;
		let mut command = Self {
			device: device.clone(),
			pool,
			raw: vk::CommandBuffer::null(),
		};
		let info = vk::CommandBufferAllocateInfo::default()
			.command_pool(pool)
			.level(vk::CommandBufferLevel::PRIMARY)
			.command_buffer_count(1);
		// SAFETY: this pool is new and belongs to the same device.
		command.raw = check("allocate command buffer", unsafe {
			device.raw.allocate_command_buffers(&info)
		})?[0];
		Ok(command)
	}

	/// The caller waits for previous submissions of this command before recording again.
	pub(super) unsafe fn record(&mut self, record: impl FnOnce(vk::CommandBuffer)) -> Result<(), Error> {
		// SAFETY: the command isn't pending, and this is its only host recording.
		unsafe {
			let raw = &self.device.raw;
			check(
				"reset command pool",
				raw.reset_command_pool(self.pool, vk::CommandPoolResetFlags::empty()),
			)?;
			check(
				"begin command",
				raw.begin_command_buffer(self.raw, &vk::CommandBufferBeginInfo::default()),
			)?;
			record(self.raw);
			check("end command", raw.end_command_buffer(self.raw))
		}
	}
}

impl Drop for Command {
	fn drop(&mut self) {
		// SAFETY: the owner drained any work using the pool.
		unsafe { self.device.raw.destroy_command_pool(self.pool, None) };
	}
}

pub(super) struct Image {
	device: Arc<Device>,
	pub(super) raw: vk::Image,
	pub(super) view: vk::ImageView,
	memory: vk::DeviceMemory,
}

impl Image {
	pub(super) fn new(
		device: &Arc<Device>,
		info: &vk::ImageCreateInfo<'_>,
		import: Option<(OwnedFd, u32, u64)>,
	) -> Result<Self, Error> {
		let api = &device.raw;
		// SAFETY: the format, usage and extent were selected for this device.
		unsafe {
			let mut image = Self {
				device: device.clone(),
				raw: check("create image", api.create_image(info, None))?,
				view: vk::ImageView::null(),
				memory: vk::DeviceMemory::null(),
			};
			let requirements = api.get_image_memory_requirements(image.raw);
			let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image.raw);
			let allocation = vk::MemoryAllocateInfo::default().push_next(&mut dedicated);
			image.memory = if let Some((fd, memory_type, size)) = import {
				if size < requirements.size || requirements.memory_type_bits & (1 << memory_type) == 0 {
					return Err(unsupported(
						"the Vulkan image allocation does not meet the import requirements",
					));
				}
				let mut external = vk::ImportMemoryFdInfoKHR::default()
					.handle_type(vk::ExternalMemoryHandleTypeFlags::OPAQUE_FD)
					.fd(fd.as_raw_fd());
				let allocation = allocation
					.allocation_size(size)
					.memory_type_index(memory_type)
					.push_next(&mut external);
				let memory = check("import opaque image memory", api.allocate_memory(&allocation, None))?;
				// A successful import transfers ownership of the fd to Vulkan.
				std::mem::forget(fd);
				memory
			} else {
				let memory_type =
					device.memory_type(requirements.memory_type_bits, vk::MemoryPropertyFlags::DEVICE_LOCAL)?;
				let allocation = allocation
					.allocation_size(requirements.size)
					.memory_type_index(memory_type);
				check("allocate image memory", api.allocate_memory(&allocation, None))?
			};
			check("bind image memory", api.bind_image_memory(image.raw, image.memory, 0))?;
			let range = vk::ImageSubresourceRange {
				aspect_mask: vk::ImageAspectFlags::COLOR,
				base_mip_level: 0,
				level_count: 1,
				base_array_layer: 0,
				layer_count: info.array_layers,
			};
			let view = vk::ImageViewCreateInfo::default()
				.image(image.raw)
				.view_type(if info.array_layers == 1 {
					vk::ImageViewType::TYPE_2D
				} else {
					vk::ImageViewType::TYPE_2D_ARRAY
				})
				.format(info.format)
				.subresource_range(range);
			image.view = check("create image view", api.create_image_view(&view, None))?;
			Ok(image)
		}
	}
}

impl Drop for Image {
	fn drop(&mut self) {
		// SAFETY: the owner drained work before dropping the image (or setup failed).
		unsafe {
			self.device.raw.destroy_image_view(self.view, None);
			self.device.raw.destroy_image(self.raw, None);
			self.device.raw.free_memory(self.memory, None);
		}
	}
}

pub(super) struct Buffer {
	device: Arc<Device>,
	pub(super) raw: vk::Buffer,
	pub(super) size: u64,
	memory: vk::DeviceMemory,
}

impl Buffer {
	pub(super) fn new(
		device: &Arc<Device>,
		info: &vk::BufferCreateInfo<'_>,
		memory: vk::MemoryPropertyFlags,
	) -> Result<Self, Error> {
		let api = &device.raw;
		// SAFETY: the create info and profile, if any, are valid for this device.
		unsafe {
			let mut buffer = Self {
				device: device.clone(),
				raw: check("create buffer", api.create_buffer(info, None))?,
				size: info.size,
				memory: vk::DeviceMemory::null(),
			};
			let requirements = api.get_buffer_memory_requirements(buffer.raw);
			let kind = device.memory_type(requirements.memory_type_bits, memory)?;
			let info = vk::MemoryAllocateInfo::default()
				.allocation_size(requirements.size)
				.memory_type_index(kind);
			buffer.memory = check("allocate buffer memory", api.allocate_memory(&info, None))?;
			check(
				"bind buffer memory",
				api.bind_buffer_memory(buffer.raw, buffer.memory, 0),
			)?;
			Ok(buffer)
		}
	}

	/// Copy a completed bitstream out of a host-coherent allocation.
	pub(super) unsafe fn append(&self, payload: &mut Vec<u8>, offset: u64, size: u64) -> Result<(), Error> {
		if size == 0 || offset > self.size || size > self.size - offset {
			return Err(unsupported("Vulkan returned an invalid bitstream range"));
		}
		let api = &self.device.raw;
		// SAFETY: the range was checked above. The encode fence has been waited
		// and this host-coherent allocation is not mapped on another thread.
		unsafe {
			let data = check(
				"map encoded bitstream",
				api.map_memory(self.memory, 0, self.size, vk::MemoryMapFlags::empty()),
			)?;
			payload.extend_from_slice(std::slice::from_raw_parts(
				data.cast::<u8>().add(offset as usize),
				size as usize,
			));
			api.unmap_memory(self.memory);
		}
		Ok(())
	}
}

impl Drop for Buffer {
	fn drop(&mut self) {
		// SAFETY: the owning slot drained its submits.
		unsafe {
			self.device.raw.destroy_buffer(self.raw, None);
			self.device.raw.free_memory(self.memory, None);
		}
	}
}

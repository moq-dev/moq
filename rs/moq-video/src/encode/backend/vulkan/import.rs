use std::os::fd::AsRawFd;
use std::sync::{Arc, mpsc};

use ash::vk;

use crate::Error;
use crate::frame::vulkan::{self, Complete, Reader, ash_contract};

use super::device::Device;
use super::resources::{Command, Image};
use super::{check, unsupported};

pub(super) struct Import {
	device: Arc<Device>,
	pub(super) image: Image,
	semaphore: vk::Semaphore,
	fence: vk::Fence,
	acquire: Command,
	release: Command,
}

pub(super) struct Completion {
	import: Arc<Import>,
	slot: Box<dyn Complete>,
}

impl Completion {
	fn wait(self) {
		let Self { import, slot } = self;
		// SAFETY: this completion owns the import until its release has run.
		let result = import.device.check("wait for release", unsafe {
			import.device.raw.wait_for_fences(&[import.fence], true, u64::MAX)
		});
		if let Err(error) = &result {
			tracing::warn!(%error, "Vulkan external image completion failed");
			import.wait_idle();
		}
		slot.complete(result.is_ok());
	}
}

pub(super) fn completions() -> Result<mpsc::Sender<Completion>, Error> {
	let (sender, receiver) = mpsc::channel::<Completion>();
	std::thread::Builder::new()
		.name("moq-vulkan-completion".into())
		.spawn(move || {
			for completion in receiver {
				completion.wait();
			}
		})
		.map_err(|e| Error::codec(e.into()))?;
	Ok(sender)
}

impl Import {
	pub(super) fn get(device: &Arc<Device>, frame: &vulkan::Frame) -> Result<Arc<Self>, Error> {
		// An encoder reopened after a device loss is on a new device, where the slot's last
		// import means nothing.
		let import = frame.import(
			|import: &Self| Arc::ptr_eq(&import.device, device),
			|| Self::new(device, frame),
		)?;
		frame.read(import.clone())?;
		Ok(import)
	}

	fn new(device: &Arc<Device>, frame: &vulkan::Frame) -> Result<Self, Error> {
		let contract = frame.image();
		let vulkan::Memory::OpaqueFd { memory_type } = contract.memory else {
			return Err(unsupported("Vulkan Video requires an OPAQUE_FD image"));
		};
		let handles = frame.handles()?;
		let mut external =
			vk::ExternalMemoryImageCreateInfo::default().handle_types(vk::ExternalMemoryHandleTypeFlags::OPAQUE_FD);
		let info = ash_contract::image(contract.size, contract.format).push_next(&mut external);
		let image = Image::new(
			device,
			&info,
			Some((handles.memory, memory_type, contract.allocation_size)),
		)?;
		let family = device.compute.family;
		let mut acquire = Command::new(device, family)?;
		let mut release = Command::new(device, family)?;
		let api = &device.raw;
		let ownership = |command, before, after, barrier| {
			// SAFETY: the command records on this device, for this slot's image.
			unsafe {
				api.cmd_pipeline_barrier(
					command,
					before,
					after,
					vk::DependencyFlags::empty(),
					&[],
					&[],
					&[barrier],
				)
			};
		};
		// SAFETY: these are fresh command buffers, and Slot::publish's documented
		// contract (not yet `unsafe`) requires the matching producer transfer
		// before each semaphore signal.
		unsafe {
			acquire.record(|command| {
				ownership(
					command,
					vk::PipelineStageFlags::TOP_OF_PIPE,
					vk::PipelineStageFlags::COMPUTE_SHADER,
					ash_contract::ownership(image.raw, vk::QUEUE_FAMILY_EXTERNAL, family)
						.dst_access_mask(vk::AccessFlags::SHADER_READ),
				)
			})?;
			release.record(|command| {
				ownership(
					command,
					vk::PipelineStageFlags::COMPUTE_SHADER,
					vk::PipelineStageFlags::BOTTOM_OF_PIPE,
					ash_contract::ownership(image.raw, family, vk::QUEUE_FAMILY_EXTERNAL)
						.src_access_mask(vk::AccessFlags::SHADER_READ),
				)
			})?;
		}

		let mut kind = vk::SemaphoreTypeCreateInfo::default().semaphore_type(vk::SemaphoreType::TIMELINE);
		// SAFETY: the device enabled timeline semaphores. Slot::new's documented
		// contract (not yet `unsafe`) requires that the exported descriptor
		// denotes a compatible timeline semaphore.
		unsafe {
			let mut import = Self {
				device: device.clone(),
				image,
				acquire,
				release,
				fence: vk::Fence::null(),
				semaphore: check(
					"create import semaphore",
					api.create_semaphore(&vk::SemaphoreCreateInfo::default().push_next(&mut kind), None),
				)?,
			};
			import.fence = check(
				"create release fence",
				api.create_fence(&vk::FenceCreateInfo::default(), None),
			)?;
			let info = vk::ImportSemaphoreFdInfoKHR::default()
				.semaphore(import.semaphore)
				.handle_type(vk::ExternalSemaphoreHandleTypeFlags::OPAQUE_FD)
				.fd(handles.timeline.as_raw_fd());
			check(
				"import producer timeline",
				device.semaphore_fd.import_semaphore_fd(&info),
			)?;
			std::mem::forget(handles.timeline);
			Ok(import)
		}
	}

	fn wait_idle(&self) {
		self.device.compute.wait_idle(&self.device);
	}
}

impl Reader for Import {
	fn wait(&self, value: u64) -> Result<(), Error> {
		// SAFETY: this reader is installed once per publication, after any
		// preceding release signalled completion. The slot owns the import.
		unsafe {
			self.device.compute.submit(
				&self.device,
				self.acquire.raw,
				Some((self.semaphore, value)),
				None,
				vk::Fence::null(),
			)
		}
	}

	fn finish(self: Arc<Self>, value: u64, slot: Box<dyn Complete>) {
		// SAFETY: all compute reads were submitted before the final frame clone
		// was released. This command returns ownership and signals completion.
		let released = || unsafe {
			check("reset release fence", self.device.raw.reset_fences(&[self.fence]))?;
			self.device.compute.submit(
				&self.device,
				self.release.raw,
				None,
				Some((self.semaphore, value)),
				self.fence,
			)
		};
		if let Err(error) = released() {
			tracing::warn!(%error, "Vulkan external image release failed");
			self.wait_idle();
			slot.complete(false);
			return;
		}
		let completion = Completion {
			import: self.clone(),
			slot,
		};
		if let Err(failed) = self.device.completions.send(completion) {
			failed.0.wait();
		}
	}
}

impl Drop for Import {
	fn drop(&mut self) {
		// SAFETY: the completion worker holds this import until release finishes.
		unsafe {
			self.device.raw.destroy_fence(self.fence, None);
			self.device.raw.destroy_semaphore(self.semaphore, None);
		};
	}
}

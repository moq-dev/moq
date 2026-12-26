use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak, mpsc};

use ash::vk;

use crate::Error;
use crate::frame::vulkan;
use crate::gpu::record as gpu;
use crate::gpu::vulkan::Instance;

use super::{check, import, unsupported};

pub(super) struct Device {
	pub(super) instance: Instance,
	pub(super) physical: vk::PhysicalDevice,
	pub(super) raw: ash::Device,
	pub(super) compute: Arc<Queue>,
	pub(super) video: Arc<Queue>,
	pub(super) video_queue: ash::khr::video_queue::Device,
	pub(super) encode_queue: ash::khr::video_encode_queue::Device,
	pub(super) completions: mpsc::Sender<import::Completion>,
	pub(super) semaphore_fd: ash::khr::external_semaphore_fd::Device,
	pub(super) memory: vk::PhysicalDeviceMemoryProperties,
	pub(super) limits: vk::PhysicalDeviceLimits,
	operations: vk::VideoCodecOperationFlagsKHR,
	pub(super) gpu: gpu::Context,
	/// Set once Vulkan reports it lost, which is for good: a new encoder needs a new device.
	lost: AtomicBool,
}

type Identity = ([u8; vk::UUID_SIZE], [u8; vk::UUID_SIZE]);

impl Device {
	/// One logical device and compute queue for all renditions of a frame.
	pub(super) fn get(input: vulkan::Device, operation: vk::VideoCodecOperationFlagsKHR) -> Result<Arc<Self>, Error> {
		static DEVICES: Mutex<Option<HashMap<Identity, Weak<Device>>>> = Mutex::new(None);
		let mut devices = DEVICES.lock().unwrap();
		let devices = devices.get_or_insert_with(HashMap::new);
		let key = (input.device_uuid, input.driver_uuid);
		devices.retain(|_, device| device.strong_count() != 0);
		let device = if let Some(device) = devices
			.get(&key)
			.and_then(Weak::upgrade)
			.filter(|device| !device.lost.load(Ordering::Acquire))
		{
			device
		} else {
			let device = Arc::new(Self::open(input)?);
			devices.insert(key, Arc::downgrade(&device));
			device
		};
		if !device.operations.contains(operation) {
			return Err(unsupported(format!(
				"the RADV encode queue does not support {operation:?}"
			)));
		}
		Ok(device)
	}

	fn open(input: vulkan::Device) -> Result<Self, Error> {
		let instance = Instance::open()?;
		let physical = instance
			.find(|id| id.device_uuid == input.device_uuid && id.driver_uuid == input.driver_uuid)?
			.ok_or_else(|| unsupported(format!("no physical device matches {input}")))?;
		let mut driver = vk::PhysicalDeviceDriverProperties::default();
		let mut properties = vk::PhysicalDeviceProperties2::default().push_next(&mut driver);
		// SAFETY: the physical device belongs to this instance and the chain is live.
		unsafe { instance.raw.get_physical_device_properties2(physical, &mut properties) };
		let properties = properties.properties;
		if driver.driver_id != vk::DriverId::MESA_RADV || properties.api_version < vk::API_VERSION_1_3 {
			return Err(unsupported("the input device needs RADV with Vulkan 1.3"));
		}
		let node = instance.render_node(physical)?.or(input.render_node);
		let identity = node.map_or(gpu::Identity::Uuid(input.device_uuid), gpu::Identity::RenderNode);
		// Before the device opens, so a loss while opening it counts against it.
		Self::create(instance, physical, properties.limits, gpu::Context::open(identity))
	}

	fn create(
		instance: Instance,
		physical: vk::PhysicalDevice,
		limits: vk::PhysicalDeviceLimits,
		gpu: gpu::Context,
	) -> Result<Self, Error> {
		let api = &instance.raw;
		let required = [
			ash::khr::video_queue::NAME,
			ash::khr::video_encode_queue::NAME,
			ash::khr::video_encode_h264::NAME,
			ash::khr::video_encode_h265::NAME,
			ash::khr::external_memory_fd::NAME,
			ash::khr::external_semaphore_fd::NAME,
		];
		// SAFETY: the physical device was found on this instance, and all query
		// and creation data is live until Vulkan returns.
		unsafe {
			let extensions = check(
				"enumerate extensions",
				api.enumerate_device_extension_properties(physical),
			)?;
			let missing: Vec<_> = required
				.iter()
				.filter(|&&name| !extensions.iter().any(|e| e.extension_name_as_c_str() == Ok(name)))
				.map(|name| name.to_string_lossy())
				.collect();
			if !missing.is_empty() {
				return Err(unsupported(format!("RADV is missing {}", missing.join(", "))));
			}

			let mut timeline = vk::PhysicalDeviceTimelineSemaphoreFeatures::default();
			let mut sync = vk::PhysicalDeviceSynchronization2Features::default();
			let mut features = vk::PhysicalDeviceFeatures2::default()
				.push_next(&mut timeline)
				.push_next(&mut sync);
			api.get_physical_device_features2(physical, &mut features);
			if timeline.timeline_semaphore == vk::FALSE || sync.synchronization2 == vk::FALSE {
				return Err(unsupported("RADV requires timeline semaphores and synchronization2"));
			}

			let count = api.get_physical_device_queue_family_properties2_len(physical);
			let mut video = vec![vk::QueueFamilyVideoPropertiesKHR::default(); count];
			let mut status = vec![vk::QueueFamilyQueryResultStatusPropertiesKHR::default(); count];
			let mut families: Vec<_> = video
				.iter_mut()
				.zip(&mut status)
				.map(|(video, status)| vk::QueueFamilyProperties2::default().push_next(video).push_next(status))
				.collect();
			api.get_physical_device_queue_family_properties2(physical, &mut families);
			let family = |flag| {
				families
					.iter()
					.position(|family| family.queue_family_properties.queue_flags.contains(flag))
					.map(|index| index as u32)
			};
			let compute = family(vk::QueueFlags::COMPUTE).ok_or_else(|| unsupported("RADV has no compute queue"))?;
			let encode = family(vk::QueueFlags::VIDEO_ENCODE_KHR)
				.ok_or_else(|| unsupported("RADV has no video encode queue"))?;
			let operations = video[encode as usize].video_codec_operations;
			if status[encode as usize].query_result_status_support == vk::FALSE {
				return Err(unsupported("the RADV encode queue cannot report encode status"));
			}
			let completions = import::completions()?;
			let mut queues = vec![
				vk::DeviceQueueCreateInfo::default()
					.queue_family_index(compute)
					.queue_priorities(&[1.0]),
			];
			if encode != compute {
				queues.push(
					vk::DeviceQueueCreateInfo::default()
						.queue_family_index(encode)
						.queue_priorities(&[1.0]),
				);
			}
			let names = required.map(|name| name.as_ptr());
			let mut timeline = vk::PhysicalDeviceTimelineSemaphoreFeatures::default().timeline_semaphore(true);
			let mut sync = vk::PhysicalDeviceSynchronization2Features::default().synchronization2(true);
			let info = vk::DeviceCreateInfo::default()
				.queue_create_infos(&queues)
				.enabled_extension_names(&names)
				.push_next(&mut timeline)
				.push_next(&mut sync);
			let raw = check("create device", api.create_device(physical, &info, None))?;
			let queue = |family| {
				Arc::new(Queue {
					family,
					raw: raw.get_device_queue(family, 0),
					lock: Mutex::default(),
				})
			};
			let compute = queue(compute);
			let video = if encode == compute.family {
				compute.clone()
			} else {
				queue(encode)
			};
			Ok(Self {
				physical,
				video_queue: ash::khr::video_queue::Device::new(api, &raw),
				encode_queue: ash::khr::video_encode_queue::Device::new(api, &raw),
				completions,
				semaphore_fd: ash::khr::external_semaphore_fd::Device::new(api, &raw),
				memory: api.get_physical_device_memory_properties(physical),
				compute,
				video,
				instance,
				raw,
				limits,
				operations,
				gpu,
				lost: AtomicBool::new(false),
			})
		}
	}

	/// Name a failed operation on this device, and record the device as lost if that is why.
	pub(super) fn check<T>(&self, operation: &str, result: Result<T, vk::Result>) -> Result<T, Error> {
		if let Err(vk::Result::ERROR_DEVICE_LOST) = result {
			// Recorded first: a replacement opened once the flag shows must know of this loss, or
			// its work would never show the GPU recovered.
			self.gpu.lost();
			self.lost.store(true, Ordering::Release);
		}
		check(operation, result)
	}

	pub(super) fn memory_type(&self, bits: u32, flags: vk::MemoryPropertyFlags) -> Result<u32, Error> {
		(0..self.memory.memory_type_count)
			.find(|&index| {
				bits & (1 << index) != 0 && self.memory.memory_types[index as usize].property_flags.contains(flags)
			})
			.ok_or_else(|| unsupported(format!("no usable {flags:?} memory type")))
	}
}

impl Drop for Device {
	fn drop(&mut self) {
		// SAFETY: all resource owners held this device until their work finished.
		unsafe { self.raw.destroy_device(None) };
	}
}

pub(super) struct Queue {
	pub(super) family: u32,
	raw: vk::Queue,
	lock: Mutex<()>,
}

impl Queue {
	pub(super) fn wait_idle(&self, device: &Device) {
		let _lock = self.lock.lock().unwrap();
		// SAFETY: the lock serializes host operations on the queue.
		if let Err(error) = device.check("drain queue", unsafe { device.raw.queue_wait_idle(self.raw) }) {
			tracing::warn!(%error, "Vulkan queue did not drain");
		}
	}

	/// Submit a command and order any ownership transfers at ALL_COMMANDS.
	pub(super) unsafe fn submit(
		&self,
		device: &Device,
		command: vk::CommandBuffer,
		wait: Option<(vk::Semaphore, u64)>,
		signal: Option<(vk::Semaphore, u64)>,
		fence: vk::Fence,
	) -> Result<(), Error> {
		let semaphore = |(semaphore, value)| {
			vk::SemaphoreSubmitInfo::default()
				.semaphore(semaphore)
				.value(value)
				.stage_mask(vk::PipelineStageFlags2::ALL_COMMANDS)
		};
		let waits = wait.map(semaphore);
		let signals = signal.map(semaphore);
		let commands = [vk::CommandBufferSubmitInfo::default().command_buffer(command)];
		let info = vk::SubmitInfo2::default()
			.command_buffer_infos(&commands)
			.wait_semaphore_infos(waits.as_slice())
			.signal_semaphore_infos(signals.as_slice());
		let _lock = self.lock.lock().unwrap();
		// SAFETY: caller keeps the submission resources alive and the lock
		// serializes submissions to this VkQueue across all renditions.
		device.check("submit", unsafe { device.raw.queue_submit2(self.raw, &[info], fence) })
	}
}

/// Treat the open device for `input` as if Vulkan had just reported it lost.
#[cfg(test)]
pub(crate) fn lose(input: vulkan::Device) {
	let device = Device::get(input, vk::VideoCodecOperationFlagsKHR::empty()).expect("open device");
	device
		.check::<()>("test", Err(vk::Result::ERROR_DEVICE_LOST))
		.expect_err("lost");
}

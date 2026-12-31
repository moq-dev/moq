use std::ffi::CStr;
use std::os::fd::{FromRawFd, OwnedFd};
use std::sync::atomic::AtomicPtr;

use ash::vk;

use super::*;

#[cfg(feature = "nvidia")]
mod nvidia {
	use super::*;
	use cudarc::driver::sys;

	/// Real hardware only: a native Vulkan producer clears one exportable image to
	/// distinct identities, CUDA imports it once, and the same producer slot makes
	/// sixteen synchronized round trips. The one CUDA-to-host copy per iteration is
	/// test instrumentation; the production API exposes no CPU pixel path.
	#[tokio::test]
	#[ignore = "requires a Linux NVIDIA GPU with Vulkan/CUDA external-memory support; run just rs nvidia"]
	async fn vulkan_cuda_slot_reuse_and_teardown() {
		let producer = Producer::new(Size::new(64, 32)).expect("NVIDIA Vulkan device required by opted-in test");

		let importer = crate::frame::cuda_vulkan::Importer::new(0).expect("CUDA importer");
		let image = producer.contract();
		let (released, release) = tokio::sync::oneshot::channel();
		let owner = Owner(Some(released));
		// SAFETY: the slot owns the exact producer whose handles it exports.
		let mut slot =
			unsafe { Slot::new(producer.export(), image, (producer, owner)) }.expect("import Vulkan image into CUDA");

		for identity in 1u8..=16 {
			let ready = u64::from(identity) * 2 - 1;
			let complete = ready + 1;
			slot.owner_mut()
				.0
				.clear(identity, (ready > 1).then_some(ready - 1), ready);
			eprintln!("vulkan clear identity={identity} ready={ready}");

			// SAFETY: clear submitted the release and timeline signal.
			let (frame, mut completion) = unsafe { slot.publish(Timeline::new(ready, complete).unwrap()) }.unwrap();
			let held = frame.clone();
			let imported = importer.import(&frame).expect("CUDA image import");
			let pixels = readback(&imported);
			drop(imported);
			eprintln!("cuda validation readback identity={identity} bytes={}", pixels.len());
			assert_eq!(&pixels[..4], &[identity, 255 - identity, identity / 2, 255]);

			drop(frame);
			assert!(
				completion.try_wait().unwrap().is_none(),
				"a held reader returned the producer slot"
			);
			drop(held);
			slot = completion.wait().await.expect("completion worker stopped");
			eprintln!("cuda complete={complete}; producer slot returned");
		}

		// Cancellation drops the receiver, but the completion worker still makes
		// progress and release the producer-owned slot after GPU completion.
		let ready = 33;
		slot.owner_mut().0.clear(33, Some(32), ready);
		// SAFETY: clear submitted the release and timeline signal.
		let (frame, completion) = unsafe { slot.publish(Timeline::new(ready, 34).unwrap()) }.unwrap();
		drop(completion);
		drop(importer.import(&frame).expect("CUDA image import"));
		drop(frame);
		drop(importer);
		release.await.expect("owner release sender dropped");
		eprintln!("cancelled consumer drained; imported resources and producer owner released");
	}

	#[derive(Debug)]
	struct Owner(Option<tokio::sync::oneshot::Sender<()>>);

	impl Drop for Owner {
		fn drop(&mut self) {
			if let Some(released) = self.0.take() {
				let _ = released.send(());
			}
		}
	}

	fn readback(frame: &crate::frame::cuda_vulkan::Frame) -> Vec<u8> {
		let width = frame.width() as usize;
		let height = frame.height() as usize;
		let mut pixels = vec![0u8; width * height * 4];
		let copy = sys::CUDA_MEMCPY2D {
			srcXInBytes: 0,
			srcY: 0,
			srcMemoryType: sys::CUmemorytype::CU_MEMORYTYPE_ARRAY,
			srcHost: std::ptr::null(),
			srcDevice: 0,
			srcArray: frame.cuda_array(),
			srcPitch: 0,
			dstXInBytes: 0,
			dstY: 0,
			dstMemoryType: sys::CUmemorytype::CU_MEMORYTYPE_HOST,
			dstHost: pixels.as_mut_ptr().cast(),
			dstDevice: 0,
			dstArray: std::ptr::null_mut(),
			dstPitch: width * 4,
			WidthInBytes: width * 4,
			Height: height,
		};
		// SAFETY: the frame owns a live CUDA array and `pixels` remains allocated
		// until the stream synchronization below completes the asynchronous copy.
		unsafe { sys::cuMemcpy2DAsync_v2(&copy, frame.cuda_stream().cu_stream()) }
			.result()
			.expect("CUDA image readback");
		frame
			.cuda_stream()
			.synchronize()
			.expect("CUDA validation synchronization");
		pixels
	}
}

/// A native Vulkan producer of one exportable image, shared with the CUDA
/// conversion test next door.
pub(crate) struct Producer {
	_entry: ash::Entry,
	instance: ash::Instance,
	device: ash::Device,
	queue: vk::Queue,
	command_pool: vk::CommandPool,
	queue_family: u32,
	format: Format,
	image: vk::Image,
	memory: vk::DeviceMemory,
	semaphore: vk::Semaphore,
	/// Host-visible staging for `upload`, mapped for the producer's lifetime.
	staging: vk::Buffer,
	staging_memory: vk::DeviceMemory,
	staging_ptr: AtomicPtr<u8>,
	pub(crate) uuid: [u8; 16],
	pub(crate) driver_uuid: [u8; 16],
	pub(crate) memory_type: u32,
	pub(crate) size: Size,
	pub(crate) allocation_size: u64,
	first: bool,
	fence: vk::Fence,
	command: vk::CommandBuffer,
}

impl Producer {
	#[cfg(feature = "nvidia")]
	pub(crate) fn new(size: Size) -> anyhow::Result<Self> {
		Self::on(size, 0x10de, Format::Rgba8)
	}

	pub(crate) fn on(size: Size, vendor: u32, format: Format) -> anyhow::Result<Self> {
		// SAFETY: ash loads the system Vulkan loader and all owned handles are
		// destroyed in reverse order by Producer::drop.
		unsafe { Self::open(size, vendor, format) }
	}

	unsafe fn open(size: Size, vendor: u32, format: Format) -> anyhow::Result<Self> {
		let entry = unsafe { ash::Entry::load()? };
		let app = vk::ApplicationInfo::default().api_version(vk::API_VERSION_1_2);
		let instance =
			unsafe { entry.create_instance(&vk::InstanceCreateInfo::default().application_info(&app), None)? };

		let mut selected = None;
		for physical in unsafe { instance.enumerate_physical_devices()? } {
			let properties = unsafe { instance.get_physical_device_properties(physical) };
			if properties.vendor_id != vendor {
				continue;
			}
			let queue_family = unsafe { instance.get_physical_device_queue_family_properties(physical) }
				.iter()
				.position(|family| {
					family
						.queue_flags
						.contains(vk::QueueFlags::COMPUTE | vk::QueueFlags::TRANSFER)
				})
				.map(|index| index as u32);
			if let Some(queue_family) = queue_family {
				selected = Some((physical, queue_family, properties));
				break;
			}
		}
		let (physical, queue_family, properties) =
			selected.ok_or_else(|| anyhow::anyhow!("no Vulkan device for vendor {vendor:#x}"))?;

		let mut id = vk::PhysicalDeviceIDProperties::default();
		let mut properties2 = vk::PhysicalDeviceProperties2::default().push_next(&mut id);
		unsafe { instance.get_physical_device_properties2(physical, &mut properties2) };
		let uuid = id.device_uuid;
		let name = unsafe { CStr::from_ptr(properties.device_name.as_ptr()) }.to_string_lossy();
		eprintln!(
			"hardware Vulkan={} vendor={:#x} device={:#x} driver={} uuid={}",
			name,
			properties.vendor_id,
			properties.device_id,
			properties.driver_version,
			super::uuid(uuid)
		);

		let priority = [1.0];
		let queues = [vk::DeviceQueueCreateInfo::default()
			.queue_family_index(queue_family)
			.queue_priorities(&priority)];
		let extensions = [
			ash::khr::external_memory_fd::NAME.as_ptr(),
			ash::khr::external_semaphore_fd::NAME.as_ptr(),
		];
		let mut timeline_features = vk::PhysicalDeviceTimelineSemaphoreFeatures::default().timeline_semaphore(true);
		let create = vk::DeviceCreateInfo::default()
			.queue_create_infos(&queues)
			.enabled_extension_names(&extensions)
			.push_next(&mut timeline_features);
		let device = unsafe { instance.create_device(physical, &create, None)? };
		let queue = unsafe { device.get_device_queue(queue_family, 0) };

		let mut external =
			vk::ExternalMemoryImageCreateInfo::default().handle_types(vk::ExternalMemoryHandleTypeFlags::OPAQUE_FD);
		let image_info = ash_contract::image(size, format).push_next(&mut external);
		let image = unsafe { device.create_image(&image_info, None)? };
		let requirements = unsafe { device.get_image_memory_requirements(image) };
		let memory_properties = unsafe { instance.get_physical_device_memory_properties(physical) };
		let memory_type_with = |bits: u32, flags: vk::MemoryPropertyFlags| {
			(0..memory_properties.memory_type_count).find(|index| {
				bits & (1 << index) != 0
					&& memory_properties.memory_types[*index as usize]
						.property_flags
						.contains(flags)
			})
		};
		let memory_type = memory_type_with(requirements.memory_type_bits, vk::MemoryPropertyFlags::DEVICE_LOCAL)
			.ok_or_else(|| anyhow::anyhow!("no device-local memory type for exportable image"))?;
		let mut export =
			vk::ExportMemoryAllocateInfo::default().handle_types(vk::ExternalMemoryHandleTypeFlags::OPAQUE_FD);
		let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image);
		let allocation = vk::MemoryAllocateInfo::default()
			.allocation_size(requirements.size)
			.memory_type_index(memory_type)
			.push_next(&mut export)
			.push_next(&mut dedicated);
		let memory = unsafe { device.allocate_memory(&allocation, None)? };
		unsafe { device.bind_image_memory(image, memory, 0)? };

		let mut semaphore_type = vk::SemaphoreTypeCreateInfo::default()
			.semaphore_type(vk::SemaphoreType::TIMELINE)
			.initial_value(0);
		let mut semaphore_export =
			vk::ExportSemaphoreCreateInfo::default().handle_types(vk::ExternalSemaphoreHandleTypeFlags::OPAQUE_FD);
		let semaphore_info = vk::SemaphoreCreateInfo::default()
			.push_next(&mut semaphore_type)
			.push_next(&mut semaphore_export);
		let semaphore = unsafe { device.create_semaphore(&semaphore_info, None)? };
		let command_pool = unsafe {
			device.create_command_pool(
				&vk::CommandPoolCreateInfo::default()
					.queue_family_index(queue_family)
					.flags(vk::CommandPoolCreateFlags::TRANSIENT),
				None,
			)?
		};

		let staging_len = u64::from(size.width) * u64::from(size.height) * 4;
		let staging = unsafe {
			device.create_buffer(
				&vk::BufferCreateInfo::default()
					.size(staging_len)
					.usage(vk::BufferUsageFlags::TRANSFER_SRC)
					.sharing_mode(vk::SharingMode::EXCLUSIVE),
				None,
			)?
		};
		let staging_requirements = unsafe { device.get_buffer_memory_requirements(staging) };
		let staging_type = memory_type_with(
			staging_requirements.memory_type_bits,
			vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
		)
		.ok_or_else(|| anyhow::anyhow!("no host-visible memory type for the staging buffer"))?;
		let staging_memory = unsafe {
			device.allocate_memory(
				&vk::MemoryAllocateInfo::default()
					.allocation_size(staging_requirements.size)
					.memory_type_index(staging_type),
				None,
			)?
		};
		unsafe { device.bind_buffer_memory(staging, staging_memory, 0)? };
		let staging_ptr = unsafe {
			device
				.map_memory(staging_memory, 0, staging_len, vk::MemoryMapFlags::empty())?
				.cast::<u8>()
		};

		// SAFETY: the command pool belongs to this device and the fence is idle.
		let fence = unsafe { device.create_fence(&vk::FenceCreateInfo::default(), None)? };
		let command = unsafe {
			device.allocate_command_buffers(
				&vk::CommandBufferAllocateInfo::default()
					.command_pool(command_pool)
					.level(vk::CommandBufferLevel::PRIMARY)
					.command_buffer_count(1),
			)?
		}[0];

		Ok(Self {
			_entry: entry,
			instance,
			device,
			queue,
			command_pool,
			queue_family,
			format,
			image,
			memory,
			semaphore,
			staging,
			staging_memory,
			staging_ptr: AtomicPtr::new(staging_ptr),
			uuid,
			driver_uuid: id.driver_uuid,
			memory_type,
			size,
			allocation_size: requirements.size,
			first: true,
			fence,
			command,
		})
	}

	pub(crate) fn slot(self) -> Slot<Self> {
		// SAFETY: the slot owns the exact producer whose handles it exports.
		unsafe { Slot::new(self.export(), self.contract(), self) }.unwrap()
	}

	pub(crate) fn contract(&self) -> Image {
		Image {
			device: Device {
				device_uuid: self.uuid,
				driver_uuid: self.driver_uuid,
				render_node: None,
			},
			memory: Memory::OpaqueFd {
				memory_type: self.memory_type,
			},
			size: self.size,
			allocation_size: self.allocation_size,
			format: self.format,
		}
	}

	pub(crate) fn export(&self) -> Handles {
		let memory_fd = ash::khr::external_memory_fd::Device::new(&self.instance, &self.device);
		let semaphore_fd = ash::khr::external_semaphore_fd::Device::new(&self.instance, &self.device);
		let memory = unsafe {
			memory_fd
				.get_memory_fd(
					&vk::MemoryGetFdInfoKHR::default()
						.memory(self.memory)
						.handle_type(vk::ExternalMemoryHandleTypeFlags::OPAQUE_FD),
				)
				.expect("export Vulkan image memory")
		};
		let timeline = unsafe {
			semaphore_fd
				.get_semaphore_fd(
					&vk::SemaphoreGetFdInfoKHR::default()
						.semaphore(self.semaphore)
						.handle_type(vk::ExternalSemaphoreHandleTypeFlags::OPAQUE_FD),
				)
				.expect("export Vulkan timeline semaphore")
		};
		// SAFETY: Vulkan returned fresh owned opaque fds to the caller.
		unsafe {
			Handles {
				memory: OwnedFd::from_raw_fd(memory),
				timeline: OwnedFd::from_raw_fd(timeline),
			}
		}
	}

	/// Clear the whole image to a color derived from `identity`.
	#[cfg(feature = "nvidia")]
	fn clear(&mut self, identity: u8, wait: Option<u64>, signal: u64) {
		let color = vk::ClearColorValue {
			float32: [
				f32::from(identity) / 255.0,
				f32::from(255 - identity) / 255.0,
				f32::from(identity / 2) / 255.0,
				1.0,
			],
		};
		self.submit(wait, signal, |device, command, image, range| unsafe {
			device.cmd_clear_color_image(command, image, vk::ImageLayout::GENERAL, &color, &[range]);
		});
	}

	/// Upload `pixels` (tightly packed, four bytes each, in the image's own
	/// channel order) through the staging buffer.
	pub(crate) fn upload(&mut self, pixels: &[u8], wait: Option<u64>, signal: u64) {
		assert_eq!(
			pixels.len() as u64,
			u64::from(self.size.width) * u64::from(self.size.height) * 4
		);
		// SAFETY: the mapping is `pixels.len()` bytes and stays mapped until
		// drop; the previous upload's copy finished before the slot came back.
		unsafe { std::ptr::copy_nonoverlapping(pixels.as_ptr(), *self.staging_ptr.get_mut(), pixels.len()) };
		let staging = self.staging;
		let extent = vk::Extent3D {
			width: self.size.width,
			height: self.size.height,
			depth: 1,
		};
		self.submit(wait, signal, |device, command, image, range| unsafe {
			let region = vk::BufferImageCopy::default()
				.image_subresource(vk::ImageSubresourceLayers {
					aspect_mask: range.aspect_mask,
					mip_level: 0,
					base_array_layer: 0,
					layer_count: 1,
				})
				.image_extent(extent);
			device.cmd_copy_buffer_to_image(command, staging, image, vk::ImageLayout::GENERAL, &[region]);
		});
	}

	/// Record one transfer into the image between the layout barrier and the
	/// timeline signal, waiting on `wait` first when given.
	fn submit(
		&mut self,
		wait: Option<u64>,
		signal: u64,
		record: impl FnOnce(&ash::Device, vk::CommandBuffer, vk::Image, vk::ImageSubresourceRange),
	) {
		let command = self.command;
		if !self.first {
			// SAFETY: the previous submission owns this fence. Waiting locally
			// makes its command buffer reusable independently of the importer's timeline.
			unsafe {
				self.device
					.wait_for_fences(&[self.fence], true, u64::MAX)
					.expect("wait for producer transfer");
				self.device.reset_fences(&[self.fence]).expect("reset producer fence");
				self.device
					.reset_command_pool(self.command_pool, vk::CommandPoolResetFlags::empty())
					.expect("reset producer command buffer");
			}
		}
		let range = ash_contract::RANGE;
		unsafe {
			self.device
				.begin_command_buffer(
					command,
					&vk::CommandBufferBeginInfo::default().flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
				)
				.expect("begin Vulkan commands");
			let acquire = if self.first {
				ash_contract::ownership(self.image, vk::QUEUE_FAMILY_IGNORED, vk::QUEUE_FAMILY_IGNORED)
					.old_layout(vk::ImageLayout::UNDEFINED)
			} else {
				ash_contract::ownership(self.image, vk::QUEUE_FAMILY_EXTERNAL, self.queue_family)
			}
			.dst_access_mask(vk::AccessFlags::TRANSFER_WRITE);
			self.device.cmd_pipeline_barrier(
				command,
				vk::PipelineStageFlags::TOP_OF_PIPE,
				vk::PipelineStageFlags::TRANSFER,
				vk::DependencyFlags::empty(),
				&[],
				&[],
				&[acquire],
			);
			record(&self.device, command, self.image, range);
			let release = ash_contract::ownership(self.image, self.queue_family, vk::QUEUE_FAMILY_EXTERNAL)
				.src_access_mask(vk::AccessFlags::TRANSFER_WRITE);
			self.device.cmd_pipeline_barrier(
				command,
				vk::PipelineStageFlags::TRANSFER,
				vk::PipelineStageFlags::BOTTOM_OF_PIPE,
				vk::DependencyFlags::empty(),
				&[],
				&[],
				&[release],
			);
			self.device.end_command_buffer(command).expect("end Vulkan commands");
		}

		let waits = wait.map_or_else(Vec::new, |value| vec![value]);
		let signals = [signal];
		let mut timeline = vk::TimelineSemaphoreSubmitInfo::default()
			.wait_semaphore_values(&waits)
			.signal_semaphore_values(&signals);
		let wait_semaphores = wait.map_or_else(Vec::new, |_| vec![self.semaphore]);
		let stages = wait.map_or_else(Vec::new, |_| vec![vk::PipelineStageFlags::ALL_COMMANDS]);
		let commands = [command];
		let signal_semaphores = [self.semaphore];
		let submit = vk::SubmitInfo::default()
			.push_next(&mut timeline)
			.wait_semaphores(&wait_semaphores)
			.wait_dst_stage_mask(&stages)
			.command_buffers(&commands)
			.signal_semaphores(&signal_semaphores);
		unsafe { self.device.queue_submit(self.queue, &[submit], self.fence) }.expect("submit Vulkan transfer");
		self.first = false;
	}
}

impl Drop for Producer {
	fn drop(&mut self) {
		unsafe {
			let _ = self.device.device_wait_idle();
			self.device.unmap_memory(self.staging_memory);
			self.device.destroy_buffer(self.staging, None);
			self.device.free_memory(self.staging_memory, None);
			self.device.destroy_fence(self.fence, None);
			self.device.destroy_command_pool(self.command_pool, None);
			self.device.destroy_semaphore(self.semaphore, None);
			self.device.destroy_image(self.image, None);
			self.device.free_memory(self.memory, None);
			self.device.destroy_device(None);
			self.instance.destroy_instance(None);
		}
	}
}

/// The GPU recipe must distinguish a driverless GPU from a GPU-less host.
#[test]
#[ignore = "requires the host PCI GPU's Vulkan driver; run just rs gpu"]
fn vulkan_gpu_device() {
	let vendor = std::env::var("MOQ_GPU_VENDOR").expect("just rs gpu supplies the PCI vendor");
	let vendor = u32::from_str_radix(vendor.trim_start_matches("0x"), 16).unwrap();
	let entry = unsafe { ash::Entry::load() }.expect("Vulkan loader missing");
	let instance = unsafe { entry.create_instance(&vk::InstanceCreateInfo::default(), None) }.expect("Vulkan instance");
	let devices = unsafe { instance.enumerate_physical_devices() }.expect("Vulkan devices");
	let found = devices
		.into_iter()
		.any(|physical| unsafe { instance.get_physical_device_properties(physical) }.vendor_id == vendor);
	unsafe { instance.destroy_instance(None) };
	assert!(found, "no Vulkan driver exposes detected PCI GPU vendor {vendor:#x}");
}

#[cfg(feature = "vulkan-video")]
#[tokio::test]
#[ignore = "requires AMD RADV with H.264 and H.265 Vulkan Video encode; run just rs gpu"]
async fn radv_encodes_a_native_bgra_slot_at_two_sizes() {
	use crate::encode::{Codec, Config, Encoder};
	use crate::{Color, FrameRate, Surface};
	use moq_net::Timestamp;

	let size = Size::new(320, 192);
	let producer = Producer::on(size, 0x1002, Format::Bgra8).expect("AMD RADV producer");
	let device = producer.contract().device;
	let mut slot = producer.slot();
	let mut renditions = Vec::new();
	let mut reopen = None;
	for codec in [Codec::H264, Codec::H265] {
		for output in [size, Size::new(166, 98)] {
			let mut config = Config::new(output.width, output.height, FrameRate::new(30, 1).unwrap());
			config.input = Some(device);
			config.color = Some(Color::BT709);
			config.codec = codec;
			let rendition = config
				.probe()
				.await
				.expect("describe the external rendition before any frame arrives");
			assert_eq!(rendition.coded_width, Some(output.width));
			assert_eq!(rendition.coded_height, Some(output.height));
			let encoder = Encoder::new(&config).expect("open an AMD Vulkan encoder with this profile");
			assert_eq!(encoder.name(), "vulkan");
			renditions.push((codec, output, encoder));
			reopen.get_or_insert(config);
		}
	}
	let mut monitor = crate::gpu::Monitor::new(&device).expect("monitor the producer's GPU");
	assert_eq!(monitor.snapshot().process.encoders, renditions.len());
	// Vary both axes and the capture identity. Decoding on the host verifies
	// cropping, chroma order, scaling, references, and which capture survived.
	for capture in 0..6 {
		let red = 240 - capture as u8 * 20;
		let mut bgra = Vec::new();
		for y in 0..size.height {
			for x in 0..size.width {
				bgra.extend_from_slice(&[
					if y >= size.height / 2 { 220 } else { 0 },
					if x >= size.width / 2 { 180 } else { 0 },
					red,
					255,
				]);
			}
		}
		let ready = capture * 2 + 1;
		slot.owner_mut()
			.upload(&bgra, (capture > 0).then_some(ready - 1), ready);
		// SAFETY: the upload acquired a reused slot and queued the release before ready.
		let (surface, completion) = unsafe { slot.publish(Timeline::new(ready, ready + 1).unwrap()) }.unwrap();
		let timestamp = Timestamp::from_micros(capture * 33_333).unwrap();
		let frame = crate::Frame::new(timestamp, Surface::Vulkan(surface));
		for (_, _, encoder) in &mut renditions {
			if capture == 2 {
				// A raise past the advertised level's limit is refused and changes
				// nothing; adapting downwards retunes live.
				let opening = encoder.bitrate();
				let past = moq_net::bandwidth::Rate::from_bps(1_000_000_000);
				assert!(encoder.set_bitrate(past).is_err());
				assert_eq!(encoder.bitrate(), opening);
				let half = moq_net::bandwidth::Rate::from_bps(opening.as_bps() / 2);
				encoder.set_bitrate(half).unwrap();
			}
			if capture == 4 {
				encoder.cut().unwrap();
			}
			encoder.encode(&frame).unwrap();
		}
		drop(frame);
		slot = completion.wait().await.unwrap();
	}
	assert_eq!(monitor.snapshot().device.health, crate::gpu::Health::Usable);

	// An encoder reopened after a loss gets a new device, so it must not read the slot
	// through the import the lost one left on it.
	crate::encode::backend::vulkan::lose(device);
	assert_eq!(monitor.snapshot().device.health, crate::gpu::Health::Lost);
	let mut reopened = Encoder::new(&reopen.unwrap()).expect("reopen after a loss");
	slot.owner_mut()
		.upload(&vec![90; size.pixels() as usize * 4], Some(12), 13);
	// SAFETY: the upload acquired the reused slot and queued the release before ready.
	let (surface, completion) = unsafe { slot.publish(Timeline::new(13, 14).unwrap()) }.unwrap();
	reopened
		.encode(&crate::Frame::new(Timestamp::ZERO, Surface::Vulkan(surface)))
		.unwrap();
	reopened.flush().unwrap();
	let packet = reopened.receive().unwrap().expect("a picture from the new device");
	completion.wait().await.expect("the new device releases the slot");
	let picture = decode_rgb(Codec::H264, &[packet]);
	assert!(picture.iter().all(|channel| channel.abs_diff(90) < 5));
	assert_eq!(monitor.snapshot().device.health, crate::gpu::Health::Reset);
	assert_eq!(monitor.snapshot().device.health, crate::gpu::Health::Usable);

	for (codec, size, mut encoder) in renditions {
		let mut packets = Vec::new();
		encoder.flush().unwrap();
		while let Some(packet) = encoder.receive().unwrap() {
			packets.push(packet);
		}
		assert_eq!(packets.len(), 6);
		for (i, packet) in packets.iter().enumerate() {
			assert_eq!(packet.keyframe, i == 0 || i == 4);
			assert_eq!(packet.timestamp, Timestamp::from_micros(i as u64 * 33_333).unwrap());
		}
		// Decode each group independently to prove a reader can join at the cut.
		let mut frames = decode_rgb(codec, &packets[..4]);
		frames.extend(decode_rgb(codec, &packets[4..]));
		let stride = size.width as usize * 3;
		let bytes = stride * size.height as usize;
		assert_eq!(frames.len(), bytes * 6);
		for (i, frame) in frames.chunks_exact(bytes).enumerate() {
			for (x, y, green, blue) in [(1, 1, 0, 0), (3, 1, 180, 0), (1, 3, 0, 220), (3, 3, 180, 220)] {
				let offset = y * size.height as usize / 4 * stride + x * size.width as usize / 4 * 3;
				let expected = [240 - i as u8 * 20, green, blue];
				for (actual, expected) in frame[offset..offset + 3].iter().zip(expected) {
					assert!(
						actual.abs_diff(expected) < 22,
						"{codec:?} {size} frame {i} at {x},{y}: {:?}, expected channel {expected}",
						&frame[offset..offset + 3]
					);
				}
			}
		}
	}
}

#[cfg(feature = "vulkan-video")]
#[tokio::test]
#[ignore = "requires AMD RADV H.265 Vulkan Video encode; run just rs gpu"]
async fn radv_h265_textured_motion_pixel_accuracy() {
	use crate::encode::{Codec, Config, Encoder};
	use crate::{Color, FrameRate, Surface};
	use moq_net::{Timestamp, bandwidth::Rate};
	use std::fmt::Write as _;

	// Move fine detail across a slower gradient so P pictures need transform
	// splits. Keep chroma constant to isolate corruption from 4:2:0 subsampling.
	fn scene(size: Size, t: u32) -> Vec<u8> {
		let mut bgra = Vec::with_capacity(size.pixels() as usize * 4);
		for y in 0..size.height {
			for x in 0..size.width {
				let ramp = (x + 2 * y + t) % 128;
				let detail = ((x + 3 * t) ^ (y + 2 * t)) % 64;
				let luma = (ramp + detail) as u8;
				bgra.extend_from_slice(&[luma, luma + 24, luma + 48, 255]);
			}
		}
		bgra
	}

	const GOP: usize = 16;
	for size in [Size::new(640, 360), Size::new(1280, 720), Size::new(638, 358)] {
		let producer = Producer::on(size, 0x1002, Format::Bgra8).expect("AMD RADV producer");
		let mut config = Config::new(size.width, size.height, FrameRate::new(30, 1).unwrap());
		config.input = Some(producer.contract().device);
		config.color = Some(Color::BT709);
		config.codec = Codec::H265;
		config.bitrate = Some(Rate::from_bps(12_000_000));
		let mut encoder = Encoder::new(&config).unwrap();
		assert_eq!(encoder.name(), "vulkan");
		if let Some(headers) = encoder.parameter_sets() {
			let mut hex = String::with_capacity(headers.len() * 2);
			for byte in headers {
				write!(hex, "{byte:02x}").unwrap();
			}
			eprintln!("RADV H.265 {size} emitted VPS/SPS/PPS: {hex}");
		}
		let mut slot = producer.slot();
		let mut packets = Vec::new();
		for i in 0..2 * GOP {
			if i == GOP / 2 {
				encoder.set_bitrate(Rate::from_bps(6_000_000)).unwrap();
			}
			if i == GOP {
				encoder.cut().unwrap();
			}
			let ready = i as u64 * 2 + 1;
			slot.owner_mut()
				.upload(&scene(size, i as u32), (i > 0).then_some(ready - 1), ready);
			// SAFETY: upload queued the image release and the ready signal.
			let (surface, completion) = unsafe { slot.publish(Timeline::new(ready, ready + 1).unwrap()) }.unwrap();
			let timestamp = Timestamp::from_micros(i as u64 * 33_333).unwrap();
			packets.extend(
				encoder
					.encode_all(&crate::Frame::new(timestamp, Surface::Vulkan(surface)))
					.unwrap(),
			);
			slot = completion.wait().await.unwrap();
		}
		packets.extend(encoder.flush_all().unwrap());
		assert_eq!(packets.len(), 2 * GOP);
		// Decode from each IDR independently, including the forced cut.
		let bytes = size.pixels() as usize * 3;
		for (group, packets) in packets.as_chunks::<GOP>().0.iter().enumerate() {
			let decoded = decode_rgb(Codec::H265, packets);
			assert_eq!(decoded.len(), bytes * GOP, "{size} group {group}");
			for (index, frame) in decoded.chunks_exact(bytes).enumerate() {
				let i = group * GOP + index;
				assert_eq!(packets[index].keyframe, index == 0, "{size} frame {i}");
				let source = scene(size, i as u32);
				let rgb = source.as_chunks::<4>().0.iter().flat_map(|p| [p[2], p[1], p[0]]);
				let error: u64 = frame
					.iter()
					.zip(rgb)
					.map(|(&a, b)| u64::from(a.abs_diff(b)).pow(2))
					.sum();
				let mse = error as f64 / bytes as f64;
				let psnr = 10.0 * (255.0 * 255.0 / mse).log10();
				eprintln!("{size} frame {i} PSNR {psnr:.4} dB");
				assert!(psnr >= 30.0, "{size} frame {i} PSNR {psnr:.4} dB");
			}
		}
	}
}

#[cfg(feature = "vulkan-video")]
fn decode_rgb(codec: crate::encode::Codec, packets: &[crate::encode::Encoded]) -> Vec<u8> {
	use std::{
		io::Write,
		process::{Command, Stdio},
	};
	let format = match codec {
		crate::encode::Codec::H264 => "h264",
		crate::encode::Codec::H265 => "hevc",
		crate::encode::Codec::Av1 => unreachable!("Vulkan Video encodes no AV1"),
	};
	let mut ffmpeg = Command::new("ffmpeg")
		.args([
			"-hide_banner",
			"-loglevel",
			"error",
			"-xerror",
			"-threads",
			"1",
			"-f",
			format,
			"-i",
			"pipe:0",
			"-f",
			"rawvideo",
			"-threads",
			"1",
			"-pix_fmt",
			"rgb24",
			"pipe:1",
		])
		.stdin(Stdio::piped())
		.stdout(Stdio::piped())
		.stderr(Stdio::piped())
		.spawn()
		.expect("ffmpeg software decoder");
	let mut input = ffmpeg.stdin.take().unwrap();
	let result = std::thread::scope(|scope| {
		let write = scope.spawn(move || {
			for packet in packets {
				input.write_all(&packet.payload)?;
			}
			Ok::<_, std::io::Error>(())
		});
		let result = ffmpeg.wait_with_output().unwrap();
		let written = write.join().unwrap();
		assert!(
			result.status.success() && result.stderr.is_empty(),
			"ffmpeg: {}",
			String::from_utf8_lossy(&result.stderr)
		);
		written.unwrap();
		result
	});
	result.stdout
}

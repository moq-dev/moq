use std::sync::Arc;

use ash::vk;

use crate::Error;
use crate::encode::{Codec, Config};

use super::codec::{self, Order, Rate};
use super::convert::image_barrier;
use super::device::Device;
use super::resources::{Buffer, Image};
use super::{check, unsupported};

pub(super) const NV12: vk::Format = vk::Format::G8_B8R8_2PLANE_420_UNORM;
const INPUT: vk::ImageUsageFlags = vk::ImageUsageFlags::from_raw(
	vk::ImageUsageFlags::VIDEO_ENCODE_SRC_KHR.as_raw() | vk::ImageUsageFlags::TRANSFER_DST.as_raw(),
);
const FEEDBACK: vk::VideoEncodeFeedbackFlagsKHR = vk::VideoEncodeFeedbackFlagsKHR::from_raw(
	vk::VideoEncodeFeedbackFlagsKHR::BITSTREAM_BUFFER_OFFSET.as_raw()
		| vk::VideoEncodeFeedbackFlagsKHR::BITSTREAM_BYTES_WRITTEN.as_raw(),
);

pub(super) struct Session {
	pub(super) device: Arc<Device>,
	pub(super) raw: vk::VideoSessionKHR,
	params: vk::VideoSessionParametersKHR,
	memory: Vec<vk::DeviceMemory>,
	pub(super) codec: Codec,
	pub(super) coded: vk::Extent2D,
	pub(super) headers: bytes::Bytes,
	pub(super) max_bitrate: u64,
	pub(super) qp: (i32, i32),
	bitstream_size: u64,
	dpb: Option<Image>,
	input_flags: vk::ImageCreateFlags,
}

impl Session {
	pub(super) fn new(device: Arc<Device>, config: &Config) -> Result<Self, Error> {
		codec::profile(config.codec, |profile| {
			let mut encode = vk::VideoEncodeCapabilitiesKHR::default();
			let mut codec_limits = codec::Limits::new(config.codec);
			let mut caps = codec_limits
				.chain(vk::VideoCapabilitiesKHR::default())
				.push_next(&mut encode);
			let instance = ash::khr::video_queue::Instance::new(&device.instance.entry, &device.instance.raw);
			let query = instance.fp().get_physical_device_video_capabilities_khr;
			// SAFETY: the profile and capabilities include the matching codec structures.
			check(
				"query encode capabilities",
				unsafe { query(device.physical, profile, &mut caps) }.result(),
			)?;

			let access = caps.picture_access_granularity;
			let min_size = caps.min_coded_extent;
			let max_size = caps.max_coded_extent;
			let dpb_slots = caps.max_dpb_slots;
			let active_references = caps.max_active_reference_pictures;
			let alignment = caps.min_bitstream_buffer_size_alignment;
			let header_version = caps.std_header_version;

			let granularity = |access: u32, encode: u32| access.max(encode).max(16);
			let aligned = |n: u32, align: u32| n.div_ceil(align).checked_mul(align);
			let width = aligned(
				config.width.max(min_size.width),
				granularity(access.width, encode.encode_input_picture_granularity.width),
			);
			let height = aligned(
				config.height.max(min_size.height),
				granularity(access.height, encode.encode_input_picture_granularity.height),
			);
			let (Some(width), Some(height)) = (width, height) else {
				return Err(unsupported("invalid coded size"));
			};
			let coded = vk::Extent2D { width, height };
			if !config.width.is_multiple_of(2)
				|| !config.height.is_multiple_of(2)
				|| width > max_size.width
				|| height > max_size.height
			{
				return Err(unsupported(format!(
					"RADV requires even dimensions and supports coded sizes up to {}x{}",
					max_size.width, max_size.height,
				)));
			}
			let (min_qp, max_qp, references, requires_gop_remaining) = codec_limits.limits();
			if !encode
				.rate_control_modes
				.contains(vk::VideoEncodeRateControlModeFlagsKHR::CBR)
				|| encode.max_rate_control_layers < 1
				|| !encode.supported_encode_feedback_flags.contains(FEEDBACK)
				|| dpb_slots < 2
				|| active_references < 1
				|| references < 1
				|| requires_gop_remaining
			{
				return Err(unsupported(
					"RADV needs CBR, one predictive reference, app-driven GOPs, and bitstream feedback",
				));
			}
			let (min, max) = config.qp.resolve(min_qp.max(0) as u8);
			if i32::from(min) < min_qp || i32::from(max) > max_qp {
				return Err(unsupported(format!("RADV QP range is {min_qp}..={max_qp}")));
			}
			let bitrate = config.resolved_bitrate().as_bps();
			if bitrate == 0 || bitrate > encode.max_bitrate {
				return Err(unsupported(format!(
					"RADV supports nonzero bitrates up to {} bps",
					encode.max_bitrate
				)));
			}
			let pixels = u64::from(width) * u64::from(height);
			if pixels * 3 / 2 > u64::from(device.limits.max_storage_buffer_range) {
				return Err(unsupported(
					"coded image exceeds the compute device's storage buffer range",
				));
			}
			let align = alignment.max(1);
			let bitstream_size = (pixels * 3 + 65_536).div_ceil(align) * align;
			let profiles = vk::VideoProfileListInfoKHR::default().profiles(std::slice::from_ref(profile));
			let input_flags = Self::format(&device, profiles, INPUT)?;
			let dpb_flags = Self::format(&device, profiles, vk::ImageUsageFlags::VIDEO_ENCODE_DPB_KHR)?;
			let info = vk::VideoSessionCreateInfoKHR::default()
				.queue_family_index(device.video.family)
				.video_profile(profile)
				.picture_format(NV12)
				.reference_picture_format(NV12)
				.max_coded_extent(coded)
				.max_dpb_slots(2)
				.max_active_reference_pictures(1)
				.std_header_version(&header_version);
			let create = device.video_queue.fp().create_video_session_khr;
			let mut raw = vk::VideoSessionKHR::null();
			// SAFETY: profile, DPB and source format are supported.
			check(
				"create video session",
				unsafe { create(device.raw.handle(), &info, std::ptr::null(), &mut raw) }.result(),
			)?;
			let mut session = Self {
				device,
				raw,
				params: vk::VideoSessionParametersKHR::null(),
				memory: Vec::new(),
				codec: config.codec,
				coded,
				headers: bytes::Bytes::new(),
				max_bitrate: encode.max_bitrate,
				qp: (i32::from(min), i32::from(max)),
				bitstream_size,
				dpb: None,
				input_flags,
			};
			session.bind()?;
			codec_limits.parameters(&mut session, config)?;
			let dpb = session
				.image_info(vk::ImageUsageFlags::VIDEO_ENCODE_DPB_KHR, dpb_flags)
				.array_layers(2);
			session.dpb = Some(Image::new(
				&session.device,
				&dpb.push_next(&mut profiles.clone()),
				None,
			)?);
			Ok(session)
		})
	}

	fn format(
		device: &Device,
		mut profiles: vk::VideoProfileListInfoKHR<'_>,
		usage: vk::ImageUsageFlags,
	) -> Result<vk::ImageCreateFlags, Error> {
		let instance = ash::khr::video_queue::Instance::new(&device.instance.entry, &device.instance.raw);
		let query = instance.fp().get_physical_device_video_format_properties_khr;
		let info = vk::PhysicalDeviceVideoFormatInfoKHR::default()
			.image_usage(usage)
			.push_next(&mut profiles);
		// SAFETY: count and initialized output entries are writable, and the profile lives through both calls.
		let formats = unsafe {
			let mut count = 0;
			check(
				"count video formats",
				query(device.physical, &info, &mut count, std::ptr::null_mut()).result(),
			)?;
			let mut formats = vec![vk::VideoFormatPropertiesKHR::default(); count as usize];
			check(
				"query video formats",
				query(device.physical, &info, &mut count, formats.as_mut_ptr()).result(),
			)?;
			formats.truncate(count as usize);
			formats
		};
		formats
			.into_iter()
			.find(|format| {
				format.format == NV12
					&& format.image_tiling == vk::ImageTiling::OPTIMAL
					&& format.image_type == vk::ImageType::TYPE_2D
					&& format.image_usage_flags.contains(usage)
			})
			.map(|format| format.image_create_flags)
			.ok_or_else(|| unsupported(format!("RADV does not expose optimal NV12 for {usage:?}")))
	}

	fn bind(&mut self) -> Result<(), Error> {
		let api = &self.device.raw;
		let fp = self.device.video_queue.fp();
		// SAFETY: requirements are queried for this new session and each returned
		// memory binding gets its own suitably sized allocation at offset zero.
		unsafe {
			let mut count = 0;
			check(
				"count video session memory bindings",
				(fp.get_video_session_memory_requirements_khr)(
					api.handle(),
					self.raw,
					&mut count,
					std::ptr::null_mut(),
				)
				.result(),
			)?;
			let mut requirements = vec![vk::VideoSessionMemoryRequirementsKHR::default(); count as usize];
			check(
				"query video session memory bindings",
				(fp.get_video_session_memory_requirements_khr)(
					api.handle(),
					self.raw,
					&mut count,
					requirements.as_mut_ptr(),
				)
				.result(),
			)?;
			let mut bindings = Vec::new();
			for requirement in &requirements[..count as usize] {
				let requirements = requirement.memory_requirements;
				let kind = self
					.device
					.memory_type(requirements.memory_type_bits, vk::MemoryPropertyFlags::empty())?;
				let allocation = vk::MemoryAllocateInfo::default()
					.allocation_size(requirements.size)
					.memory_type_index(kind);
				let memory = check("allocate video session memory", api.allocate_memory(&allocation, None))?;
				self.memory.push(memory);
				bindings.push(
					vk::BindVideoSessionMemoryInfoKHR::default()
						.memory_bind_index(requirement.memory_bind_index)
						.memory(memory)
						.memory_size(requirements.size),
				);
			}
			if !bindings.is_empty() {
				check(
					"bind video session memory",
					(fp.bind_video_session_memory_khr)(
						api.handle(),
						self.raw,
						bindings.len() as u32,
						bindings.as_ptr(),
					)
					.result(),
				)?;
			}
		}
		Ok(())
	}

	pub(super) fn parameters(
		&mut self,
		create: &vk::VideoSessionParametersCreateInfoKHR<'_>,
		get: &vk::VideoEncodeSessionParametersGetInfoKHR<'_>,
	) -> Result<(), Error> {
		let api = self.device.raw.handle();
		let create_fn = self.device.video_queue.fp().create_video_session_parameters_khr;
		let get_fn = self.device.encode_queue.fp().get_encoded_video_session_parameters_khr;
		// SAFETY: all standard parameters and their chains live through creation.
		unsafe {
			check(
				"create video parameters",
				create_fn(api, create, std::ptr::null(), &mut self.params).result(),
			)?;
			let get = get.video_session_parameters(self.params);
			let mut feedback = vk::VideoEncodeSessionParametersFeedbackInfoKHR::default();
			let mut size = 0;
			check(
				"size parameter sets",
				get_fn(api, &get, &mut feedback, &mut size, std::ptr::null_mut()).result(),
			)?;
			let mut headers = vec![0u8; size];
			check(
				"read parameter sets",
				get_fn(api, &get, &mut feedback, &mut size, headers.as_mut_ptr().cast()).result(),
			)?;
			headers.truncate(size);
			self.headers = headers.into();
		}
		Ok(())
	}

	fn image_info(&self, usage: vk::ImageUsageFlags, flags: vk::ImageCreateFlags) -> vk::ImageCreateInfo<'static> {
		vk::ImageCreateInfo::default()
			.flags(flags)
			.image_type(vk::ImageType::TYPE_2D)
			.format(NV12)
			.extent(vk::Extent3D {
				width: self.coded.width,
				height: self.coded.height,
				depth: 1,
			})
			.mip_levels(1)
			.array_layers(1)
			.samples(vk::SampleCountFlags::TYPE_1)
			.tiling(vk::ImageTiling::OPTIMAL)
			.usage(usage)
			.initial_layout(vk::ImageLayout::UNDEFINED)
	}

	pub(super) fn input(&self) -> Result<Image, Error> {
		codec::profile(self.codec, |profile| {
			let mut profiles = vk::VideoProfileListInfoKHR::default().profiles(std::slice::from_ref(profile));
			let families = [self.device.compute.family, self.device.video.family];
			let mut info = self.image_info(INPUT, self.input_flags).push_next(&mut profiles);
			if families[0] != families[1] {
				info = info
					.sharing_mode(vk::SharingMode::CONCURRENT)
					.queue_family_indices(&families);
			}
			Image::new(&self.device, &info, None)
		})
	}

	pub(super) fn bitstream(&self) -> Result<Buffer, Error> {
		codec::profile(self.codec, |profile| {
			let mut profiles = vk::VideoProfileListInfoKHR::default().profiles(std::slice::from_ref(profile));
			let info = vk::BufferCreateInfo::default()
				.usage(vk::BufferUsageFlags::VIDEO_ENCODE_DST_KHR)
				.size(self.bitstream_size)
				.push_next(&mut profiles);
			Buffer::new(
				&self.device,
				&info,
				vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
			)
		})
	}

	pub(super) fn query(&self) -> Result<vk::QueryPool, Error> {
		codec::profile(self.codec, |profile| {
			let mut profile = *profile;
			let mut feedback = vk::QueryPoolVideoEncodeFeedbackCreateInfoKHR::default().encode_feedback_flags(FEEDBACK);
			let info = vk::QueryPoolCreateInfo::default()
				.query_type(vk::QueryType::VIDEO_ENCODE_FEEDBACK_KHR)
				.query_count(1)
				.push_next(&mut feedback)
				.push_next(&mut profile);
			// SAFETY: the profile and feedback flags were validated at session setup.
			check("create feedback query", unsafe {
				self.device.raw.create_query_pool(&info, None)
			})
		})
	}
}

impl Drop for Session {
	fn drop(&mut self) {
		// SAFETY: the encoder drained its command pools before destroying the session.
		unsafe {
			let api = &self.device.raw;
			let fp = self.device.video_queue.fp();
			(fp.destroy_video_session_parameters_khr)(api.handle(), self.params, std::ptr::null());
			(fp.destroy_video_session_khr)(api.handle(), self.raw, std::ptr::null());
			for memory in self.memory.drain(..) {
				api.free_memory(memory, None);
			}
		}
	}
}

pub(super) struct Picture<'a> {
	pub(super) session: &'a Session,
	pub(super) command: vk::CommandBuffer,
	pub(super) input: &'a Image,
	pub(super) output: &'a Buffer,
	pub(super) query: vk::QueryPool,
	pub(super) applied: Option<Rate>,
	pub(super) desired: Rate,
}

impl Picture<'_> {
	pub(super) fn encode<Setup, CodecInfo>(
		self,
		current: Order,
		previous: Option<Order>,
		setup: &mut Setup,
		reference: Option<&mut Setup>,
		codec: &mut CodecInfo,
	) where
		Setup: for<'a> vk::ExtendsVideoReferenceSlotInfoKHR,
		CodecInfo: for<'a> vk::ExtendsVideoEncodeInfoKHR,
	{
		let session = self.session;
		let api = &session.device.raw;
		let fp = session.device.video_queue.fp();
		let raw_encode = session.device.encode_queue.fp().cmd_encode_video_khr;
		let command = self.command;
		let dpb = session.dpb.as_ref().expect("session has its DPB");
		let resource = |view, layer| {
			vk::VideoPictureResourceInfoKHR::default()
				.coded_extent(session.coded)
				.image_view_binding(view)
				.base_array_layer(layer)
		};
		let input = resource(self.input.view, 0);
		let destination = resource(dpb.view, u32::from(current.slot));
		let setup = vk::VideoReferenceSlotInfoKHR::default()
			.slot_index(i32::from(current.slot))
			.picture_resource(&destination)
			.push_next(setup);
		let old_picture = previous.map(|old| resource(dpb.view, u32::from(old.slot)));
		let old = previous
			.zip(old_picture.as_ref())
			.zip(reference)
			.map(|((old, picture), info)| {
				vk::VideoReferenceSlotInfoKHR::default()
					.slot_index(i32::from(old.slot))
					.picture_resource(picture)
					.push_next(info)
			});
		// A negative slot index binds the reconstructed image for use in this
		// coding scope. The encode command associates it with its actual slot.
		let mut slots = vec![
			vk::VideoReferenceSlotInfoKHR::default()
				.slot_index(-1)
				.picture_resource(&destination),
		];
		slots.extend(old);
		let begin = vk::VideoBeginCodingInfoKHR::default()
			.video_session(session.raw)
			.video_session_parameters(session.params)
			.reference_slots(&slots);
		// SAFETY: the job owns the command, query and pictures for this submit.
		// All reference resources are in the two layers of this session's DPB.
		unsafe {
			api.cmd_reset_query_pool(command, self.query, 0, 1);
			let barrier = image_barrier(dpb.raw)
				.subresource_range(vk::ImageSubresourceRange {
					layer_count: 2,
					..crate::frame::vulkan::ash_contract::RANGE
				})
				.old_layout(if self.applied.is_some() {
					vk::ImageLayout::VIDEO_ENCODE_DPB_KHR
				} else {
					vk::ImageLayout::UNDEFINED
				})
				.new_layout(vk::ImageLayout::VIDEO_ENCODE_DPB_KHR)
				.src_stage_mask(vk::PipelineStageFlags2::VIDEO_ENCODE_KHR)
				.src_access_mask(vk::AccessFlags2::VIDEO_ENCODE_WRITE_KHR)
				.dst_stage_mask(vk::PipelineStageFlags2::VIDEO_ENCODE_KHR)
				.dst_access_mask(vk::AccessFlags2::VIDEO_ENCODE_READ_KHR | vk::AccessFlags2::VIDEO_ENCODE_WRITE_KHR);
			api.cmd_pipeline_barrier2(
				command,
				&vk::DependencyInfo::default().image_memory_barriers(&[barrier]),
			);
			if let Some(applied) = self.applied {
				applied.control(session.codec, |rate| {
					(fp.cmd_begin_video_coding_khr)(command, &begin.push_next(rate))
				});
			} else {
				(fp.cmd_begin_video_coding_khr)(command, &begin);
				(fp.cmd_control_video_coding_khr)(
					command,
					&vk::VideoCodingControlInfoKHR::default().flags(vk::VideoCodingControlFlagsKHR::RESET),
				);
			}
			if self.applied.is_none_or(|rate| rate.bitrate != self.desired.bitrate) {
				self.desired.control(session.codec, |rate| {
					let control = vk::VideoCodingControlInfoKHR::default()
						.flags(vk::VideoCodingControlFlagsKHR::ENCODE_RATE_CONTROL)
						.push_next(rate);
					(fp.cmd_control_video_coding_khr)(command, &control);
				});
			}
			let encode = vk::VideoEncodeInfoKHR::default()
				.dst_buffer(self.output.raw)
				.dst_buffer_range(self.output.size)
				.src_picture_resource(input)
				.setup_reference_slot(&setup)
				.reference_slots(old.as_slice())
				.push_next(codec);
			api.cmd_begin_query(command, self.query, 0, vk::QueryControlFlags::empty());
			raw_encode(command, &encode);
			api.cmd_end_query(command, self.query, 0);
			(fp.cmd_end_video_coding_khr)(command, &vk::VideoEndCodingInfoKHR::default());
			let host = vk::MemoryBarrier2::default()
				.src_stage_mask(vk::PipelineStageFlags2::VIDEO_ENCODE_KHR)
				.src_access_mask(vk::AccessFlags2::VIDEO_ENCODE_WRITE_KHR)
				.dst_stage_mask(vk::PipelineStageFlags2::HOST)
				.dst_access_mask(vk::AccessFlags2::HOST_READ);
			api.cmd_pipeline_barrier2(command, &vk::DependencyInfo::default().memory_barriers(&[host]));
		}
	}
}

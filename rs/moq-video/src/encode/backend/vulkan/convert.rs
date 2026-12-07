use std::sync::Arc;

use ash::vk;

use crate::{Color, Error, Size};

use super::check;
use super::device::Device;
use super::resources::{Buffer, Image};

const BINDINGS: [vk::DescriptorType; 3] = [
	vk::DescriptorType::SAMPLED_IMAGE,
	vk::DescriptorType::SAMPLER,
	vk::DescriptorType::STORAGE_BUFFER,
];

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct Conversion {
	visible: [u32; 2],
	coded: [u32; 2],
	y: [f32; 4],
	u: [f32; 4],
	v: [f32; 4],
}

pub(super) struct Pipeline {
	device: Arc<Device>,
	descriptors: vk::DescriptorSetLayout,
	layout: vk::PipelineLayout,
	sampler: vk::Sampler,
	pipeline: vk::Pipeline,
	conversion: Conversion,
}

impl Pipeline {
	pub(super) fn new(device: &Arc<Device>, size: Size, coded: vk::Extent2D, color: Color) -> Result<Self, Error> {
		let coefficients = color.coefficients();
		let mut pipeline = Self {
			device: device.clone(),
			descriptors: vk::DescriptorSetLayout::null(),
			layout: vk::PipelineLayout::null(),
			sampler: vk::Sampler::null(),
			pipeline: vk::Pipeline::null(),
			conversion: Conversion {
				visible: [size.width, size.height],
				coded: [coded.width, coded.height],
				y: coefficients.y,
				u: coefficients.u,
				v: coefficients.v,
			},
		};
		let module = naga::front::wgsl::parse_str(include_str!("nv12.wgsl")).map_err(|e| Error::codec(e.into()))?;
		let info = naga::valid::Validator::new(
			naga::valid::ValidationFlags::all(),
			naga::valid::Capabilities::IMMEDIATES,
		)
		.validate(&module)
		.map_err(|e| Error::codec(e.into()))?;
		let mut options = naga::back::spv::Options {
			lang_version: (1, 3),
			..Default::default()
		};
		for binding in 0..3 {
			options.binding_map.insert(
				naga::ResourceBinding { group: 0, binding },
				naga::back::spv::BindingInfo {
					descriptor_set: 0,
					binding,
					binding_array_size: None,
				},
			);
		}
		let words = naga::back::spv::write_vec(&module, &info, &options, None).map_err(|e| Error::codec(e.into()))?;
		let bindings = BINDINGS.map(|kind| {
			vk::DescriptorSetLayoutBinding::default()
				.descriptor_type(kind)
				.descriptor_count(1)
				.stage_flags(vk::ShaderStageFlags::COMPUTE)
		});
		let bindings = std::array::from_fn::<_, 3, _>(|i| bindings[i].binding(i as u32));
		let api = &device.raw;
		// SAFETY: the shader and the pipeline describe the same bindings and
		// push-constant layout. The device owns every created object.
		unsafe {
			pipeline.descriptors = check(
				"create conversion bindings",
				api.create_descriptor_set_layout(
					&vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings),
					None,
				),
			)?;
			let ranges = [vk::PushConstantRange::default()
				.stage_flags(vk::ShaderStageFlags::COMPUTE)
				.size(std::mem::size_of::<Conversion>() as u32)];
			pipeline.layout = check(
				"create conversion layout",
				api.create_pipeline_layout(
					&vk::PipelineLayoutCreateInfo::default()
						.set_layouts(std::slice::from_ref(&pipeline.descriptors))
						.push_constant_ranges(&ranges),
					None,
				),
			)?;
			pipeline.sampler = check(
				"create linear sampler",
				api.create_sampler(
					&vk::SamplerCreateInfo::default()
						.mag_filter(vk::Filter::LINEAR)
						.min_filter(vk::Filter::LINEAR)
						.address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
						.address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE)
						.address_mode_w(vk::SamplerAddressMode::CLAMP_TO_EDGE),
					None,
				),
			)?;
			let shader = check(
				"create conversion shader",
				api.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&words), None),
			)?;
			let stage = vk::PipelineShaderStageCreateInfo::default()
				.stage(vk::ShaderStageFlags::COMPUTE)
				.module(shader)
				.name(c"convert");
			let result = api.create_compute_pipelines(
				vk::PipelineCache::null(),
				&[vk::ComputePipelineCreateInfo::default()
					.stage(stage)
					.layout(pipeline.layout)],
				None,
			);
			api.destroy_shader_module(shader, None);
			pipeline.pipeline = match result {
				Ok(pipelines) => pipelines[0],
				Err((pipelines, error)) => {
					for handle in pipelines {
						api.destroy_pipeline(handle, None);
					}
					return Err(super::vk_error("create conversion pipeline", error));
				}
			};
		}
		Ok(pipeline)
	}

	pub(super) fn bindings(&self) -> Result<Bindings, Error> {
		let sizes = BINDINGS.map(|kind| vk::DescriptorPoolSize::default().ty(kind).descriptor_count(1));
		// SAFETY: the pool has one entry for each binding of this one set.
		unsafe {
			let pool = check(
				"create descriptor pool",
				self.device.raw.create_descriptor_pool(
					&vk::DescriptorPoolCreateInfo::default().max_sets(1).pool_sizes(&sizes),
					None,
				),
			)?;
			let mut bindings = Bindings {
				device: self.device.clone(),
				pool,
				set: vk::DescriptorSet::null(),
			};
			bindings.set = check(
				"allocate conversion bindings",
				self.device.raw.allocate_descriptor_sets(
					&vk::DescriptorSetAllocateInfo::default()
						.descriptor_pool(pool)
						.set_layouts(std::slice::from_ref(&self.descriptors)),
				),
			)?[0];
			Ok(bindings)
		}
	}

	/// Convert and scale into a packed device-local buffer, then copy its planes
	/// into the video input image. RADV exposes TRANSFER_DST on the NV12 profile.
	pub(super) unsafe fn record(
		&self,
		command: vk::CommandBuffer,
		bindings: &Bindings,
		source: &Image,
		packed: &Buffer,
		target: &Image,
		reused: bool,
	) {
		let input = [vk::DescriptorImageInfo::default()
			.image_view(source.view)
			.image_layout(vk::ImageLayout::GENERAL)];
		let sampler = [vk::DescriptorImageInfo::default().sampler(self.sampler)];
		let output = [vk::DescriptorBufferInfo::default()
			.buffer(packed.raw)
			.range(packed.size)];
		let write = |i: usize| {
			vk::WriteDescriptorSet::default()
				.dst_set(bindings.set)
				.dst_binding(i as u32)
				.descriptor_type(BINDINGS[i])
		};
		let writes = [
			write(0).image_info(&input),
			write(1).image_info(&sampler),
			write(2).buffer_info(&output),
		];
		let [width, height] = self.conversion.coded;
		let api = &self.device.raw;
		// SAFETY: the slot is idle, the source has been acquired, and its
		// lifetime spans compute. The bitstream fence covers reuse of target.
		unsafe {
			api.update_descriptor_sets(&writes, &[]);
			api.cmd_bind_pipeline(command, vk::PipelineBindPoint::COMPUTE, self.pipeline);
			api.cmd_bind_descriptor_sets(
				command,
				vk::PipelineBindPoint::COMPUTE,
				self.layout,
				0,
				&[bindings.set],
				&[],
			);
			api.cmd_push_constants(
				command,
				self.layout,
				vk::ShaderStageFlags::COMPUTE,
				0,
				bytemuck::bytes_of(&self.conversion),
			);
			api.cmd_dispatch(command, width.div_ceil(32), height.div_ceil(16), 1);
			let buffer = vk::MemoryBarrier2::default()
				.src_stage_mask(vk::PipelineStageFlags2::COMPUTE_SHADER)
				.src_access_mask(vk::AccessFlags2::SHADER_STORAGE_WRITE)
				.dst_stage_mask(vk::PipelineStageFlags2::COPY)
				.dst_access_mask(vk::AccessFlags2::TRANSFER_READ);
			let transfer = image_barrier(target.raw)
				.old_layout(if reused {
					vk::ImageLayout::VIDEO_ENCODE_SRC_KHR
				} else {
					vk::ImageLayout::UNDEFINED
				})
				.new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
				.dst_stage_mask(vk::PipelineStageFlags2::COPY)
				.dst_access_mask(vk::AccessFlags2::TRANSFER_WRITE);
			api.cmd_pipeline_barrier2(
				command,
				&vk::DependencyInfo::default()
					.memory_barriers(&[buffer])
					.image_memory_barriers(&[transfer]),
			);
			let plane = |aspect, offset, width, height| {
				vk::BufferImageCopy::default()
					.buffer_offset(offset)
					.image_subresource(vk::ImageSubresourceLayers::default().aspect_mask(aspect).layer_count(1))
					.image_extent(vk::Extent3D {
						width,
						height,
						depth: 1,
					})
			};
			let planes = [
				plane(vk::ImageAspectFlags::PLANE_0, 0, width, height),
				plane(
					vk::ImageAspectFlags::PLANE_1,
					u64::from(width) * u64::from(height),
					width / 2,
					height / 2,
				),
			];
			api.cmd_copy_buffer_to_image(
				command,
				packed.raw,
				target.raw,
				vk::ImageLayout::TRANSFER_DST_OPTIMAL,
				&planes,
			);
			let video = image_barrier(target.raw)
				.old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
				.new_layout(vk::ImageLayout::VIDEO_ENCODE_SRC_KHR)
				.src_stage_mask(vk::PipelineStageFlags2::COPY)
				.src_access_mask(vk::AccessFlags2::TRANSFER_WRITE);
			api.cmd_pipeline_barrier2(command, &vk::DependencyInfo::default().image_memory_barriers(&[video]));
		}
	}
}

impl Drop for Pipeline {
	fn drop(&mut self) {
		// SAFETY: the slots have drained before destroying the pipeline.
		unsafe {
			let api = &self.device.raw;
			api.destroy_pipeline(self.pipeline, None);
			api.destroy_sampler(self.sampler, None);
			api.destroy_pipeline_layout(self.layout, None);
			api.destroy_descriptor_set_layout(self.descriptors, None);
		}
	}
}

pub(super) struct Bindings {
	device: Arc<Device>,
	pool: vk::DescriptorPool,
	set: vk::DescriptorSet,
}

impl Drop for Bindings {
	fn drop(&mut self) {
		// SAFETY: the slot is no longer pending.
		unsafe { self.device.raw.destroy_descriptor_pool(self.pool, None) };
	}
}

pub(super) fn image_barrier(image: vk::Image) -> vk::ImageMemoryBarrier2<'static> {
	vk::ImageMemoryBarrier2::default()
		.image(image)
		.src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
		.dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
		.subresource_range(crate::frame::vulkan::ash_contract::RANGE)
}

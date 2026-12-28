use std::sync::mpsc;
use std::sync::{
	Arc,
	atomic::{AtomicBool, Ordering},
};

use super::super::renderer::tests::{assert_close, gpu, readback, solid};
use super::*;
use crate::render::Conversion;

/// A caller's own pass, drawing each layer it is handed into its own column of
/// a target: the shape of a compositor, built from nothing but the public API.
struct Compositor {
	device: wgpu::Device,
	queue: wgpu::Queue,
	pipeline: wgpu::RenderPipeline,
	sampler: wgpu::Sampler,
	target: wgpu::Texture,
}

impl Compositor {
	const SHADER: &str = "
		@group(0) @binding(0) var<uniform> conversion: MoqConversion;
		@group(0) @binding(1) var samp: sampler;
		@group(0) @binding(2) var plane0: texture_2d<f32>;
		@group(0) @binding(3) var plane1: texture_2d<f32>;
		@group(0) @binding(4) var plane2: texture_2d<f32>;

		@vertex
		fn vertex(@builtin(vertex_index) index: u32) -> @builtin(position) vec4<f32> {
			let uv = vec2<f32>(f32((index << 1u) & 2u), f32(index & 2u));
			return vec4<f32>(uv * 2.0 - 1.0, 0.0, 1.0);
		}

		@fragment
		fn i420() -> @location(0) vec4<f32> {
			let uv = vec2<f32>(0.5);
			let y = textureSample(plane0, samp, uv).r;
			let u = textureSample(plane1, samp, uv).r;
			let v = textureSample(plane2, samp, uv).r;
			return vec4<f32>(moq_yuv_to_rgb(vec3<f32>(y, u, v), conversion), 1.0);
		}
	";

	const SIZE: Size = Size { width: 64, height: 32 };

	fn new(device: &wgpu::Device, queue: &wgpu::Queue) -> Self {
		let format = wgpu::TextureFormat::Rgba8Unorm;
		let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
			label: None,
			source: wgpu::ShaderSource::Wgsl([Conversion::WGSL, Self::SHADER].concat().into()),
		});
		let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
			label: None,
			layout: None,
			vertex: wgpu::VertexState {
				module: &module,
				entry_point: Some("vertex"),
				compilation_options: Default::default(),
				buffers: &[],
			},
			primitive: Default::default(),
			depth_stencil: None,
			multisample: Default::default(),
			fragment: Some(wgpu::FragmentState {
				module: &module,
				entry_point: Some("i420"),
				compilation_options: Default::default(),
				targets: &[Some(format.into())],
			}),
			multiview_mask: None,
			cache: None,
		});
		let target = device.create_texture(&wgpu::TextureDescriptor {
			label: None,
			size: wgpu::Extent3d {
				width: Self::SIZE.width,
				height: Self::SIZE.height,
				depth_or_array_layers: 1,
			},
			mip_level_count: 1,
			sample_count: 1,
			dimension: wgpu::TextureDimension::D2,
			format,
			usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
			texture_binding_view_dimension: None,
			view_formats: &[],
		});
		Self {
			device: device.clone(),
			queue: queue.clone(),
			pipeline,
			sampler: device.create_sampler(&Default::default()),
			target,
		}
	}

	/// Draw every layer in one pass and one submission.
	fn draw(&self, layers: &[Imported]) -> wgpu::SubmissionIndex {
		let binds: Vec<_> = layers
			.iter()
			.map(|layer| {
				assert_eq!(layer.layout, Layout::I420);
				let conversion = Conversion::new(layer.color.expect("YUV names its color")).to_bytes();
				let uniform = self.device.create_buffer(&wgpu::BufferDescriptor {
					label: None,
					size: conversion.len() as u64,
					usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
					mapped_at_creation: false,
				});
				self.queue.write_buffer(&uniform, 0, &conversion);

				let mut entries = vec![
					wgpu::BindGroupEntry {
						binding: 0,
						resource: uniform.as_entire_binding(),
					},
					wgpu::BindGroupEntry {
						binding: 1,
						resource: wgpu::BindingResource::Sampler(&self.sampler),
					},
				];
				entries.extend((2..).zip(&layer.planes).map(|(binding, plane)| wgpu::BindGroupEntry {
					binding,
					resource: wgpu::BindingResource::TextureView(plane),
				}));
				self.device.create_bind_group(&wgpu::BindGroupDescriptor {
					label: None,
					layout: &self.pipeline.get_bind_group_layout(0),
					entries: &entries,
				})
			})
			.collect();

		let view = self.target.create_view(&Default::default());
		let mut encoder = self.device.create_command_encoder(&Default::default());
		{
			let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
				color_attachments: &[Some(wgpu::RenderPassColorAttachment {
					view: &view,
					resolve_target: None,
					depth_slice: None,
					ops: Default::default(),
				})],
				..Default::default()
			});
			pass.set_pipeline(&self.pipeline);
			let width = Self::SIZE.width / binds.len() as u32;
			for (column, bind) in (0..).zip(&binds) {
				pass.set_scissor_rect(column * width, 0, width, Self::SIZE.height);
				pass.set_bind_group(0, bind, &[]);
				pass.draw(0..3, 0..1);
			}
		}
		self.queue.submit([encoder.finish()]).expect("submit render")
	}
}

/// Uploads land before the submission that draws them, so the planes of two CPU
/// videos in one submission have to be separate textures or both draw the later
/// picture.
#[tokio::test]
#[ignore = "needs a GPU; run by just rs render-sw"]
async fn cpu_streams_batched_in_one_submission_stay_apart() {
	let (device, queue) = gpu().await;
	let compositor = Compositor::new(&device, &queue);
	let mut importer = Importer::new(&device, &queue);
	let mut uploads = [Upload::new(), Upload::new()];

	// A second round reuses each video's textures for a new picture.
	for colors in [
		[[255, 0, 0, 255], [0, 0, 255, 255]],
		[[0, 255, 0, 255], [255, 255, 0, 255]],
	] {
		let layers: Vec<_> = uploads
			.iter_mut()
			.zip(colors)
			.map(|(upload, color)| {
				importer
					.import(&solid(Size::new(64, 64), color), upload)
					.expect("an uploaded frame")
			})
			.collect();
		let submission = compositor.draw(&layers);
		importer.retain(submission, layers.iter().filter_map(|layer| layer.keepalive.clone()));

		let pixels = readback(&device, &queue, &compositor.target).await;
		assert_close(pixels[16 * 64 + 16], colors[0]);
		assert_close(pixels[16 * 64 + 48], colors[1]);
	}
	assert!(importer.completion.is_none(), "CPU frames need no thread");
}

/// A stream that moves to another device, as after a lost one, gets textures
/// there instead of handing back the old device's.
#[tokio::test]
#[ignore = "needs a GPU; run by just rs render-sw"]
async fn an_upload_follows_the_device() {
	let mut upload = Upload::new();
	for _ in 0..2 {
		let (device, queue) = gpu().await;
		let color = [255, 0, 0, 255];
		let layer = Importer::new(&device, &queue)
			.import(&solid(Size::new(64, 64), color), &mut upload)
			.expect("an uploaded frame");
		let compositor = Compositor::new(&device, &queue);
		compositor.draw(&[layer]);
		assert_close(readback(&device, &queue, &compositor.target).await[16 * 64 + 16], color);
	}
}

/// A producer's lease, reporting as it is released whether the GPU had finished.
struct Lease {
	finished: Arc<AtomicBool>,
	released: mpsc::Sender<bool>,
}

impl Drop for Lease {
	fn drop(&mut self) {
		let _ = self.released.send(self.finished.load(Ordering::SeqCst));
	}
}

/// A layer drawn over several ticks is released once the caller has replaced it
/// *and* every submission reading it is done, whichever comes last.
#[tokio::test]
#[ignore = "needs a GPU; run by just rs render-sw"]
async fn a_keepalive_outlives_the_layer_and_its_submissions() {
	let (device, queue) = gpu().await;
	let compositor = Compositor::new(&device, &queue);
	let mut upload = Upload::new();

	// The layer goes last: the submissions finish while the caller holds it.
	let mut importer = Importer::new(&device, &queue);
	let (released, release) = mpsc::channel();
	let mut layer = importer
		.import(&solid(Size::new(64, 64), [255, 0, 0, 255]), &mut upload)
		.expect("an uploaded frame");
	layer.keepalive = Some(Keepalive::new(Lease {
		finished: Arc::new(AtomicBool::new(true)),
		released: released.clone(),
	}));
	for _ in 0..3 {
		let submission = compositor.draw(std::slice::from_ref(&layer));
		importer.retain(submission, layer.keepalive.clone());
	}
	// Joins the worker, so every wait it was given is over.
	drop(importer);
	assert_eq!(release.try_recv(), Err(mpsc::TryRecvError::Empty), "the layer holds it");
	drop(layer);
	assert_eq!(release.try_recv(), Ok(true));

	// The submission goes last: the caller drops the layer right after it, then
	// never touches the device again. wgpu only marks the work finished when
	// something polls, so a release that skipped the wait would see it pending.
	let mut importer = Importer::new(&device, &queue);
	let finished = Arc::new(AtomicBool::new(false));
	let mut layer = importer
		.import(&solid(Size::new(64, 64), [255, 0, 0, 255]), &mut upload)
		.expect("an uploaded frame");
	layer.keepalive = Some(Keepalive::new(Lease {
		finished: finished.clone(),
		released,
	}));
	let submission = compositor.draw(std::slice::from_ref(&layer));
	queue.on_submitted_work_done(move || finished.store(true, Ordering::SeqCst));
	importer.retain(submission, layer.keepalive.take());
	drop(layer);
	assert_eq!(release.recv(), Ok(true), "released once the GPU was done");
}

/// A surface kind with no importer is an error naming the output that avoids
/// it, never a download, and leaves the importer working.
#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "needs a GPU; run by just rs render-sw"]
async fn an_unimportable_surface_is_refused() {
	use crate::frame::vulkan;

	let (device, queue) = gpu().await;
	let mut importer = Importer::new(&device, &queue);
	let mut upload = Upload::new();
	let (memory, timeline) = std::os::unix::net::UnixStream::pair().expect("a pair of descriptors");
	let (frame, _completion) = vulkan::mock_frame(
		vulkan::Handles {
			memory: memory.into(),
			timeline: timeline.into(),
		},
		vulkan::Image {
			device: vulkan::Device {
				device_uuid: [0xaa; 16],
				driver_uuid: [0xbb; 16],
				render_node: None,
			},
			memory: vulkan::Memory::OpaqueFd { memory_type: 1 },
			size: Size::new(4, 2),
			allocation_size: 4096,
			format: vulkan::Format::Rgba8,
		},
	);

	let error = importer
		.import(
			&Frame::new(moq_net::Timestamp::ZERO, Surface::Vulkan(frame)),
			&mut upload,
		)
		.expect_err("a surface with no importer");
	assert!(
		error.to_string().contains("render::output(&device)"),
		"the error names the fix: {error}"
	);
	importer
		.import(&solid(Size::new(8, 8), [255, 0, 0, 255]), &mut upload)
		.expect("a CPU frame after the refusal");
}

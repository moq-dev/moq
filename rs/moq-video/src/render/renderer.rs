//! The wgpu pipeline: plane textures in, one RGBA texture out.

use super::color::Conversion;
use super::import::{Imported, Importer, Layout, Upload, check_limit};
use crate::{Color, Error, Frame, Size};

/// Renderer configuration.
///
/// `#[non_exhaustive]`: build via [`Config::new`] (or `default()`) and set the
/// fields you care about, so future knobs stay additive.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Config {
	/// Output texture size. `None` renders each frame at its own size, which
	/// means the output texture is recreated whenever the stream changes
	/// resolution. Set it to your target (a widget, a swapchain) to render at a
	/// fixed size instead: the GPU scales for free while sampling.
	///
	/// The frame is stretched to fill the output. Aspect ratio is the caller's
	/// policy, so pick a size that matches the frame's if you want it preserved.
	pub size: Option<Size>,

	/// Output texture format. Defaults to [`wgpu::TextureFormat::Rgba8Unorm`].
	///
	/// The renderer converts between color models (YUV to RGB), not between
	/// transfer functions, so the output holds gamma-encoded values. Presenting
	/// it to a non-sRGB surface is a straight copy. To sample it into a
	/// linear-light pipeline, take an sRGB view: the matching
	/// `*Srgb`/non-`Srgb` sibling of this format is always available as a view
	/// format.
	pub format: wgpu::TextureFormat,

	/// Usages the output texture is created with, on top of the
	/// `RENDER_ATTACHMENT | TEXTURE_BINDING` it always has. Add
	/// [`wgpu::TextureUsages::COPY_SRC`] to read frames back.
	pub usage: wgpu::TextureUsages,

	/// How to interpret the frame's YUV samples, overriding what the frame says
	/// about itself.
	///
	/// `None` takes the frame's own [`I420::color`](crate::I420::color), or the
	/// range its GPU pixel format names, and falls back to
	/// [`Color::infer`](crate::Color::infer) for pixels that carry neither. Set
	/// it when you know the stream's color space and the frame does not, which is
	/// whenever it came off the wire: the authoritative answer is in the
	/// bitstream's VUI and does not survive decoding.
	pub color: Option<Color>,
}

impl Default for Config {
	fn default() -> Self {
		Self {
			size: None,
			format: wgpu::TextureFormat::Rgba8Unorm,
			usage: wgpu::TextureUsages::empty(),
			color: None,
		}
	}
}

impl Config {
	/// A default config: output at each frame's own size, `Rgba8Unorm`, inferred
	/// color space.
	pub fn new() -> Self {
		Self::default()
	}
}

/// Draws decoded [`Frame`]s into a `wgpu` texture you present.
///
/// The egress end of the pipeline, and the seam an application integrates at:
/// [`render`](Self::render) hands back a plain [`wgpu::Texture`], so what draws
/// it (a swapchain blit, an egui image, a bevy material) stays entirely yours.
///
/// A CPU frame ([`Surface::I420`](crate::Surface::I420)) is uploaded. A GPU
/// frame is imported without a round trip through the CPU, and one this
/// platform has no importer for is an error rather than a hidden download: ask
/// the decoder or capture for [`output`](super::output) of the device and it
/// only hands over frames that draw here.
///
/// One renderer draws one video. It caches the pipeline, the plane textures and
/// the output texture, so keep it alive across frames rather than rebuilding it
/// per frame.
pub struct Renderer {
	device: wgpu::Device,
	queue: wgpu::Queue,
	config: Config,

	shader: Pipelines,
	uniform: wgpu::Buffer,
	/// What the uniform buffer currently holds, so a steady stream writes it once.
	color: Option<Color>,

	importer: Importer,
	upload: Upload,
	output: Option<wgpu::Texture>,
}

/// The compiled pipeline, one variant per plane layout, and everything they share.
struct Pipelines {
	layout: wgpu::BindGroupLayout,
	sampler: wgpu::Sampler,
	rgba: wgpu::RenderPipeline,
	nv12: wgpu::RenderPipeline,
	i420: wgpu::RenderPipeline,
}

impl Renderer {
	/// Build a renderer on an existing `wgpu` device.
	///
	/// The device and queue are the application's: the renderer draws into
	/// textures that application already owns, so it never creates a device of
	/// its own. Both handles are cheap to clone and are kept. On Linux, a device
	/// that will be handed DMA-BUFs needs
	/// [`wgpu::Features::VULKAN_EXTERNAL_MEMORY_DMA_BUF`].
	pub fn new(device: &wgpu::Device, queue: &wgpu::Queue, config: Config) -> Result<Self, Error> {
		if let Some(size) = config.size {
			size.validate_nonzero("render output")?;
		}

		let shader = Pipelines::new(device, config.format)?;
		let uniform = device.create_buffer(&wgpu::BufferDescriptor {
			label: Some("moq-video color conversion"),
			size: std::mem::size_of_val(&Conversion::default().to_bytes()) as u64,
			usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
			mapped_at_creation: false,
		});

		Ok(Self {
			device: device.clone(),
			queue: queue.clone(),
			config,
			shader,
			uniform,
			color: None,
			importer: Importer::new(device, queue),
			upload: Upload::new(),
			output: None,
		})
	}

	/// Draw `frame` and hand back the texture holding it.
	///
	/// The returned handle aliases a texture the renderer reuses, so the next
	/// call overwrites what you are holding. Present or copy it before rendering
	/// again.
	///
	/// Errors on a GPU frame this renderer cannot import: a surface kind with no
	/// importer on this platform, a pixel format its importer cannot alias, a
	/// device opened without the feature the import needs, or an import the
	/// driver refuses. The message names the fix.
	pub fn render(&mut self, frame: &Frame) -> Result<wgpu::Texture, Error> {
		let imported = self.importer.import(frame, &mut self.upload)?;
		self.draw(imported, frame.size())
	}

	/// Draw an imported frame of `size` into the output texture.
	fn draw(&mut self, source: Imported, size: Size) -> Result<wgpu::Texture, Error> {
		if let Some(source_color) = source.color {
			let color = self.config.color.unwrap_or(source_color);
			if self.color != Some(color) {
				self.queue
					.write_buffer(&self.uniform, 0, &Conversion::new(color).to_bytes());
				self.color = Some(color);
			}
		}

		let output = self.output(size)?;
		let view = output.create_view(&wgpu::TextureViewDescriptor::default());

		let bind = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
			label: Some("moq-video planes"),
			layout: &self.shader.layout,
			entries: &[
				wgpu::BindGroupEntry {
					binding: 0,
					resource: self.uniform.as_entire_binding(),
				},
				wgpu::BindGroupEntry {
					binding: 1,
					resource: wgpu::BindingResource::Sampler(&self.shader.sampler),
				},
				wgpu::BindGroupEntry {
					binding: 2,
					resource: wgpu::BindingResource::TextureView(&source.planes[0]),
				},
				wgpu::BindGroupEntry {
					binding: 3,
					resource: wgpu::BindingResource::TextureView(&source.planes[1]),
				},
				wgpu::BindGroupEntry {
					binding: 4,
					resource: wgpu::BindingResource::TextureView(&source.planes[2]),
				},
			],
		});

		let pipeline = match source.layout {
			Layout::Rgba => &self.shader.rgba,
			Layout::Nv12 => &self.shader.nv12,
			Layout::I420 => &self.shader.i420,
		};

		let mut encoder = self.device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
			label: Some("moq-video render"),
		});
		{
			let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
				label: Some("moq-video yuv to rgb"),
				color_attachments: &[Some(wgpu::RenderPassColorAttachment {
					view: &view,
					resolve_target: None,
					depth_slice: None,
					ops: wgpu::Operations {
						// The triangle covers every pixel, so there is nothing to clear.
						load: wgpu::LoadOp::Load,
						store: wgpu::StoreOp::Store,
					},
				})],
				depth_stencil_attachment: None,
				timestamp_writes: None,
				occlusion_query_set: None,
				multiview_mask: None,
			});
			pass.set_pipeline(pipeline);
			pass.set_bind_group(0, &bind, &[]);
			pass.draw(0..3, 0..1);
		}
		let submission = self.queue.submit([encoder.finish()]);
		self.importer.retain(submission, source.keepalive);

		Ok(output)
	}

	/// The output texture, recreated when the size it should have changes.
	fn output(&mut self, frame: Size) -> Result<wgpu::Texture, Error> {
		let size = self.config.size.unwrap_or(frame);
		if let Some(output) = &self.output
			&& output.width() == size.width
			&& output.height() == size.height
		{
			return Ok(output.clone());
		}

		size.validate_nonzero("render output")?;
		check_limit(&self.device, size)?;

		// Let the caller reinterpret between the sRGB and non-sRGB siblings,
		// since the samples are gamma-encoded either way. A format with no
		// sibling maps to itself, and listing it twice is a validation error, so
		// only the one that actually differs goes in.
		let format = self.config.format;
		let sibling = match format == format.add_srgb_suffix() {
			true => format.remove_srgb_suffix(),
			false => format.add_srgb_suffix(),
		};
		let view_formats: &[wgpu::TextureFormat] = match sibling == format {
			true => &[],
			false => &[sibling],
		};

		let texture = self.device.create_texture(&wgpu::TextureDescriptor {
			label: Some("moq-video output"),
			size: wgpu::Extent3d {
				width: size.width,
				height: size.height,
				depth_or_array_layers: 1,
			},
			mip_level_count: 1,
			sample_count: 1,
			dimension: wgpu::TextureDimension::D2,
			format,
			usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING | self.config.usage,
			view_formats,
		});

		self.output = Some(texture.clone());
		Ok(texture)
	}
}

impl Pipelines {
	fn new(device: &wgpu::Device, format: wgpu::TextureFormat) -> Result<Self, Error> {
		let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
			label: Some("moq-video yuv"),
			source: wgpu::ShaderSource::Wgsl([Conversion::WGSL, include_str!("shader.wgsl")].concat().into()),
		});

		let plane = |binding: u32| wgpu::BindGroupLayoutEntry {
			binding,
			visibility: wgpu::ShaderStages::FRAGMENT,
			ty: wgpu::BindingType::Texture {
				sample_type: wgpu::TextureSampleType::Float { filterable: true },
				view_dimension: wgpu::TextureViewDimension::D2,
				multisampled: false,
			},
			count: None,
		};

		let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
			label: Some("moq-video planes"),
			entries: &[
				wgpu::BindGroupLayoutEntry {
					binding: 0,
					visibility: wgpu::ShaderStages::FRAGMENT,
					ty: wgpu::BindingType::Buffer {
						ty: wgpu::BufferBindingType::Uniform,
						has_dynamic_offset: false,
						min_binding_size: None,
					},
					count: None,
				},
				wgpu::BindGroupLayoutEntry {
					binding: 1,
					visibility: wgpu::ShaderStages::FRAGMENT,
					ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
					count: None,
				},
				plane(2),
				plane(3),
				plane(4),
			],
		});

		let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
			label: Some("moq-video yuv"),
			bind_group_layouts: &[Some(&layout)],
			immediate_size: 0,
		});

		let pipeline = |entry: &str| {
			device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
				label: Some("moq-video yuv to rgb"),
				layout: Some(&pipeline_layout),
				vertex: wgpu::VertexState {
					module: &module,
					entry_point: Some("vertex"),
					compilation_options: Default::default(),
					buffers: &[],
				},
				primitive: wgpu::PrimitiveState::default(),
				depth_stencil: None,
				multisample: wgpu::MultisampleState::default(),
				fragment: Some(wgpu::FragmentState {
					module: &module,
					entry_point: Some(entry),
					compilation_options: Default::default(),
					targets: &[Some(wgpu::ColorTargetState {
						format,
						blend: None,
						write_mask: wgpu::ColorWrites::ALL,
					})],
				}),
				multiview_mask: None,
				cache: None,
			})
		};

		// Chroma is half resolution in both directions, so it is upsampled by
		// the sampler rather than in the shader. Linear on luma too, since the
		// output size need not match the frame's.
		let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
			label: Some("moq-video planes"),
			address_mode_u: wgpu::AddressMode::ClampToEdge,
			address_mode_v: wgpu::AddressMode::ClampToEdge,
			address_mode_w: wgpu::AddressMode::ClampToEdge,
			mag_filter: wgpu::FilterMode::Linear,
			min_filter: wgpu::FilterMode::Linear,
			mipmap_filter: wgpu::MipmapFilterMode::Nearest,
			..Default::default()
		});

		Ok(Self {
			rgba: pipeline("rgba"),
			nv12: pipeline("nv12"),
			i420: pipeline("i420"),
			layout,
			sampler,
		})
	}
}

#[cfg(test)]
pub(super) mod tests {
	use moq_net::Timestamp;

	use super::*;
	use crate::Surface;

	/// A GPU frame the renderer cannot import is an error that names the fix,
	/// never a download. A DMA-BUF on a device opened without the import feature
	/// is the case every Linux device can stage.
	#[cfg(target_os = "linux")]
	#[tokio::test]
	#[ignore = "needs a Vulkan device; run by just rs render-sw"]
	async fn an_unimportable_gpu_frame_is_refused() {
		use crate::frame::{DmaBuf, DmaBufLayout, DmaBufPlane};

		let (device, queue) = gpu().await;
		assert!(
			!device
				.features()
				.contains(wgpu::Features::VULKAN_EXTERNAL_MEMORY_DMA_BUF)
		);
		let mut renderer = Renderer::new(&device, &queue, Config::new()).expect("a renderer");

		let layout = DmaBufLayout::new(
			crate::DrmFormat::NV12,
			Size::new(8, 8),
			vec![DmaBufPlane::new(0, 8), DmaBufPlane::new(64, 8)],
		);
		let fd = std::fs::File::open("/dev/zero").expect("open /dev/zero").into();
		let buffer = DmaBuf::new(fd, layout, ()).expect("a well-formed DMA-BUF");
		let error = renderer
			.render(&Frame::new(Timestamp::ZERO, Surface::DmaBuf(buffer)))
			.expect_err("a DMA-BUF this device cannot import");
		assert!(
			error.to_string().contains("VULKAN_EXTERNAL_MEMORY_DMA_BUF"),
			"the error names the missing feature: {error}"
		);
		assert!(
			error.to_string().contains("render::output(&device)"),
			"the error names the fix: {error}"
		);

		// The renderer is not poisoned: the next CPU frame still draws.
		renderer
			.render(&solid(Size::new(8, 8), [255, 0, 0, 255]))
			.expect("a CPU frame after the refusal");
	}

	/// [`output`](super::super::output) keeps GPU frames only for a device that
	/// imports them, so a source feeding a device without the import feature
	/// decodes to the CPU instead of handing over DMA-BUFs it would refuse.
	///
	/// Mesa's software driver cannot import DMA-BUFs, so the supported half
	/// asks for the device's answer with the feature present instead of
	/// opening a second device that has it.
	#[cfg(target_os = "linux")]
	#[tokio::test]
	#[ignore = "needs a Vulkan device; run by just rs render-sw"]
	async fn the_output_follows_the_device() {
		use super::super::import::output_with;

		let (device, _queue) = gpu().await;
		let import = wgpu::Features::VULKAN_EXTERNAL_MEMORY_DMA_BUF;
		assert!(
			!device.features().contains(import),
			"the device was opened without import"
		);
		assert_eq!(super::super::output(&device), crate::Output::Cpu);

		assert_eq!(output_with(&device, device.features()), crate::Output::Cpu);
		assert_eq!(output_with(&device, device.features() | import), crate::Output::Render);
	}

	/// Capture packed PipeWire DMA-BUFs, import them through Vulkan, and turn
	/// over enough frames to exercise the producer lease and completion worker.
	/// Ignored because it needs a Linux desktop, PipeWire, a Vulkan GPU, and a
	/// human selecting a screen in the portal picker. Run with
	/// `cargo test -p moq-video --no-default-features --features pipewire,render packed_dmabuf_renders_through_vulkan -- --ignored`.
	#[cfg(all(target_os = "linux", feature = "pipewire"))]
	#[tokio::test]
	#[ignore = "requires a PipeWire desktop, Vulkan GPU and manual portal selection"]
	async fn packed_dmabuf_renders_through_vulkan() {
		let instance = wgpu::Instance::default();
		let adapter = instance
			.request_adapter(&wgpu::RequestAdapterOptions::default())
			.await
			.expect("a GPU adapter");
		assert_eq!(
			adapter.get_info().backend,
			wgpu::Backend::Vulkan,
			"DMA-BUF import needs Vulkan"
		);

		let external_memory = wgpu::Features::VULKAN_EXTERNAL_MEMORY_DMA_BUF;
		assert!(
			adapter.features().contains(external_memory),
			"Vulkan adapter does not support DMA-BUF external memory"
		);
		let (device, queue) = adapter
			.request_device(&wgpu::DeviceDescriptor {
				required_features: external_memory,
				..Default::default()
			})
			.await
			.expect("a DMA-BUF-capable GPU device");
		let mut renderer = Renderer::new(&device, &queue, Config::new()).expect("a renderer");

		let capture = crate::capture::Config {
			source: crate::capture::Source::Portal(crate::capture::portal::Selection::new(
				crate::capture::portal::Kind::Screen,
			)),
			..Default::default()
		};
		let mut stream = crate::capture::open(&capture).await.expect("portal screen capture");

		for index in 0..16 {
			let frame = kio::clock::timeout(std::time::Duration::from_secs(5), stream.read())
				.await
				.unwrap_or_else(|_| panic!("timed out waiting for frame {index}"))
				.unwrap_or_else(|error| panic!("capture failed before frame {index}: {error}"))
				.unwrap_or_else(|| panic!("capture ended before frame {index}"));
			let Surface::DmaBuf(buffer) = &frame.surface else {
				panic!("frame {index} used shared memory instead of DMA-BUF");
			};
			assert!(
				matches!(
					buffer.format(),
					crate::DrmFormat::XRGB8888
						| crate::DrmFormat::ARGB8888
						| crate::DrmFormat::XBGR8888
						| crate::DrmFormat::ABGR8888
				),
				"frame {index} negotiated unsupported DMA-BUF format {:#x}",
				buffer.format().as_raw()
			);

			let imported = renderer
				.importer
				.import(&frame, &mut Upload::new())
				.expect("Vulkan DMA-BUF import");
			assert_eq!(imported.layout, Layout::Rgba);
			drop(imported);

			let texture = renderer.render(&frame).expect("a zero-copy rendered frame");
			assert_eq!((texture.width(), texture.height()), (stream.width(), stream.height()));
		}

		drop(renderer);
		device
			.poll(wgpu::PollType::wait_indefinitely())
			.expect("all imported frame reads completed");
	}

	/// Every test here draws on a real GPU, which a headless CI runner does not
	/// have (wgpu finds no adapter and `Renderer::new` never gets built). The
	/// color math itself is covered by [`super::super::color`]'s tests, which
	/// need no device and do run in CI.
	pub(in crate::render) async fn gpu() -> (wgpu::Device, wgpu::Queue) {
		let instance = crate::render::tests::instance();
		let adapter = instance
			.request_adapter(&wgpu::RequestAdapterOptions::default())
			.await
			.expect("a GPU adapter");
		adapter
			.request_device(&wgpu::DeviceDescriptor::default())
			.await
			.expect("a GPU device")
	}

	/// A solid `rgba` frame of `size`, as a CPU I420 surface.
	pub(in crate::render) fn solid(size: Size, rgba: [u8; 4]) -> Frame {
		let pixels: Vec<u8> = rgba.iter().copied().cycle().take(size.pixels() as usize * 4).collect();
		let surface = Surface::rgba(&pixels, size).expect("a valid RGBA frame");
		Frame::new(Timestamp::ZERO, surface)
	}

	/// Read an RGBA texture back to the CPU, honoring the 256-byte row
	/// alignment `copy_texture_to_buffer` requires.
	pub(in crate::render) async fn readback(
		device: &wgpu::Device,
		queue: &wgpu::Queue,
		texture: &wgpu::Texture,
	) -> Vec<[u8; 4]> {
		let (width, height) = (texture.width(), texture.height());
		let row = (width * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
		let buffer = device.create_buffer(&wgpu::BufferDescriptor {
			label: Some("readback"),
			size: (row * height) as u64,
			usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
			mapped_at_creation: false,
		});

		let mut encoder = device.create_command_encoder(&Default::default());
		encoder.copy_texture_to_buffer(
			wgpu::TexelCopyTextureInfo {
				texture,
				mip_level: 0,
				origin: wgpu::Origin3d::ZERO,
				aspect: wgpu::TextureAspect::All,
			},
			wgpu::TexelCopyBufferInfo {
				buffer: &buffer,
				layout: wgpu::TexelCopyBufferLayout {
					offset: 0,
					bytes_per_row: Some(row),
					rows_per_image: Some(height),
				},
			},
			wgpu::Extent3d {
				width,
				height,
				depth_or_array_layers: 1,
			},
		);
		queue.submit([encoder.finish()]);

		let (send, recv) = tokio::sync::oneshot::channel();
		buffer.map_async(wgpu::MapMode::Read, .., |result| {
			let _ = send.send(result);
		});
		device
			.poll(wgpu::PollType::wait_indefinitely())
			.expect("the copy to complete");
		recv.await.expect("a mapping result").expect("a mapped buffer");

		let view = buffer.slice(..).get_mapped_range().expect("a mapped range");
		let mut pixels = Vec::with_capacity((width * height) as usize);
		for y in 0..height as usize {
			let start = y * row as usize;
			for x in 0..width as usize {
				let px = &view[start + x * 4..start + x * 4 + 4];
				pixels.push([px[0], px[1], px[2], px[3]]);
			}
		}
		pixels
	}

	pub(in crate::render) fn assert_close(actual: [u8; 4], expected: [u8; 4]) {
		// Two lossy conversions stack up: RGBA -> I420 on the way in (chroma
		// subsampling plus 8-bit rounding) and the shader's matrix on the way
		// out. A few codes of drift is the format, not a bug.
		for channel in 0..3 {
			let (a, e) = (actual[channel] as i32, expected[channel] as i32);
			assert!((a - e).abs() <= 6, "got {actual:?}, expected about {expected:?}");
		}
		assert_eq!(actual[3], 255, "alpha should be opaque");
	}

	/// The frame's declared color space wins over the guess its size would
	/// suggest, or saturated colors skew: red came back as roughly (255, 25, 0)
	/// when the two disagreed.
	///
	/// The crate's RGB conversions now convert *into* the inferred space, so the
	/// two agree by construction and that half of this cannot fail on its own.
	/// The second half is the one with teeth: a frame converted at SD and scaled
	/// past 576 lines keeps its BT.601 samples while its size says BT.709, which
	/// is exactly the case `Surface::color` exists to report.
	///
	/// The sibling tests all run at 64x64, below the threshold where the guess
	/// happens to agree.
	#[tokio::test]
	#[ignore = "needs a GPU; run by just rs render-sw"]
	async fn the_declared_color_space_beats_the_size_guess() {
		let (device, queue) = gpu().await;
		let size = Size::new(1280, 720);
		let config = Config {
			usage: wgpu::TextureUsages::COPY_SRC,
			..Config::new()
		};
		let mut renderer = Renderer::new(&device, &queue, config).expect("a renderer");

		// Saturated primaries, where a mismatched matrix shows up. A gray ramp
		// would pass either way.
		for rgba in [[255, 0, 0, 255], [0, 255, 0, 255], [0, 0, 255, 255]] {
			let frame = solid(size, rgba);
			assert_eq!(
				frame.surface.color(),
				Some(crate::Color::infer(size)),
				"the RGB conversion reports the space it converted into"
			);

			let texture = renderer.render(&frame).expect("a rendered frame");
			let pixels = readback(&device, &queue, &texture).await;
			let center = (size.height as usize / 2) * size.width as usize + size.width as usize / 2;
			assert_close(pixels[center], rgba);

			// Convert at SD, where the crate picks BT.601, then scale past the
			// threshold. The samples stay BT.601 while the size now implies
			// BT.709, so rendering by size alone skews this back.
			let sd = solid(Size::new(640, 480), rgba);
			assert_eq!(sd.surface.color(), Some(crate::Color::BT601));
			let scaled = sd
				.resize(size, &crate::resize::Config::default())
				.expect("scale past 576 lines");
			assert_eq!(
				scaled.surface.color(),
				Some(crate::Color::BT601),
				"resize carries the space across rather than re-guessing"
			);
			assert_ne!(scaled.surface.color(), Some(crate::Color::infer(size)));

			let texture = renderer.render(&scaled).expect("a rendered frame");
			let pixels = readback(&device, &queue, &texture).await;
			assert_close(pixels[center], rgba);
		}
	}

	/// The universal path end to end: a CPU frame uploaded as three planes,
	/// converted by the shader, read back.
	#[tokio::test]
	#[ignore = "needs a GPU; run by just rs render-sw"]
	async fn cpu_frames_survive_the_round_trip() {
		let (device, queue) = gpu().await;
		let size = Size::new(64, 64);
		let config = Config {
			usage: wgpu::TextureUsages::COPY_SRC,
			..Config::new()
		};
		let mut renderer = Renderer::new(&device, &queue, config).expect("a renderer");

		for rgba in [
			[255, 0, 0, 255],
			[0, 255, 0, 255],
			[0, 0, 255, 255],
			[255, 255, 255, 255],
			[0, 0, 0, 255],
			[77, 153, 230, 255],
		] {
			let texture = renderer.render(&solid(size, rgba)).expect("a rendered frame");
			assert_eq!((texture.width(), texture.height()), (size.width, size.height));

			let pixels = readback(&device, &queue, &texture).await;
			// Sample the interior: the very edge of a subsampled solid color is
			// still solid, but this keeps the assertion about conversion rather
			// than about the sampler's clamp behavior.
			assert_close(
				pixels[(size.height as usize / 2) * size.width as usize + size.width as usize / 2],
				rgba,
			);
		}
	}

	/// A publisher picks its frame size, so one past the device's texture limit is
	/// an error rather than wgpu's panic, as a source and as an output.
	#[tokio::test]
	#[ignore = "needs a GPU; run by just rs render-sw"]
	async fn an_oversized_frame_is_refused() {
		let (device, queue) = gpu().await;
		let limit = device.limits().max_texture_dimension_2d;
		let mut renderer = Renderer::new(&device, &queue, Config::new()).expect("a renderer");

		let oversized = Size::new(limit + 2, 2);
		let error = renderer
			.render(&solid(oversized, [255, 0, 0, 255]))
			.expect_err("a source past the limit");
		assert!(error.to_string().contains("max_texture_dimension_2d"), "{error}");
		renderer.output(oversized).expect_err("an output past the limit");

		renderer
			.render(&solid(Size::new(8, 8), [255, 0, 0, 255]))
			.expect("a frame within it after the refusal");
	}

	/// A packed frame draws opaque whatever its alpha byte holds, since an XRGB
	/// buffer leaves that byte undefined.
	#[tokio::test]
	#[ignore = "needs a GPU; run by just rs render-sw"]
	async fn packed_frames_ignore_alpha() {
		let (device, queue) = gpu().await;
		let config = Config {
			usage: wgpu::TextureUsages::COPY_SRC,
			..Config::new()
		};
		let mut renderer = Renderer::new(&device, &queue, config).expect("a renderer");

		let texture = device.create_texture(&wgpu::TextureDescriptor {
			label: None,
			size: Default::default(),
			mip_level_count: 1,
			sample_count: 1,
			dimension: wgpu::TextureDimension::D2,
			format: wgpu::TextureFormat::Bgra8Unorm,
			usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
			view_formats: &[],
		});
		queue.write_texture(
			texture.as_image_copy(),
			&[30, 20, 10, 0],
			wgpu::TexelCopyBufferLayout::default(),
			texture.size(),
		);
		let view = texture.create_view(&Default::default());
		let imported = Imported {
			layout: Layout::Rgba,
			color: None,
			planes: [view.clone(), view.clone(), view],
			keepalive: None,
		};

		let output = renderer.draw(imported, Size::new(2, 2)).expect("a rendered frame");
		assert_eq!(readback(&device, &queue, &output).await, [[10, 20, 30, 255]; 4]);
	}

	/// The output follows `Config::size` rather than the frame's, so a caller
	/// can render straight into a fixed target.
	#[tokio::test]
	#[ignore = "needs a GPU; run by just rs render-sw"]
	async fn config_size_overrides_the_frame_size() {
		let (device, queue) = gpu().await;
		let config = Config {
			size: Some(Size::new(32, 16)),
			usage: wgpu::TextureUsages::COPY_SRC,
			..Config::new()
		};
		let mut renderer = Renderer::new(&device, &queue, config).expect("a renderer");

		let texture = renderer
			.render(&solid(Size::new(64, 64), [255, 0, 0, 255]))
			.expect("a rendered frame");
		assert_eq!((texture.width(), texture.height()), (32, 16));

		let pixels = readback(&device, &queue, &texture).await;
		assert_close(pixels[8 * 32 + 16], [255, 0, 0, 255]);
	}

	#[cfg(all(target_os = "linux", feature = "vaapi"))]
	mod vaapi_gpu;

	/// A pool-backed NV12 surface, shaped like a hardware decode's output.
	#[cfg(apple)]
	fn pooled(size: Size, rgba: [u8; 4]) -> crate::Surface {
		let uploaded = solid(size, rgba).surface.into_pixel_buffer().expect("a pixel buffer");
		let planar = crate::Surface::PixelBuffer(uploaded);
		// The transfer session's pool is NV12 and IOSurface-backed, which is what
		// makes the result importable; a plain upload is neither.
		planar
			.resize(size, &crate::resize::Config::default())
			.expect("a transfer into the NV12 pool")
	}

	/// Rendering must survive the decoder recycling its buffers underneath us.
	///
	/// The hazard the import's keepalive exists for: a submitted draw still
	/// samples a surface after the caller drops the frame, so if nothing holds
	/// the pixel buffer open the pool can hand it out and overwrite it mid-draw.
	/// Each frame here comes from the same fixed-size pool, so buffers do get
	/// recycled, and each is dropped immediately after `render` returns.
	///
	/// A race, so passing is evidence rather than proof. It fails loudly when the
	/// keepalive is missing and the pool turns over fast enough. Ignored: needs a
	/// GPU. Run with `--ignored`.
	#[cfg(apple)]
	#[tokio::test]
	#[ignore = "needs a Metal GPU; run by just rs macos-test"]
	async fn imports_survive_decoder_pool_recycling() {
		let (device, queue) = gpu().await;
		let size = Size::new(256, 256);
		let config = Config {
			usage: wgpu::TextureUsages::COPY_SRC,
			..Config::new()
		};
		let mut renderer = Renderer::new(&device, &queue, config).expect("a renderer");

		let colors = [[255, 0, 0, 255], [0, 255, 0, 255], [0, 0, 255, 255], [255, 255, 0, 255]];
		for round in 0..24 {
			let rgba = colors[round % colors.len()];
			// Built and dropped inside the loop, so its buffer returns to the
			// pool the moment `render` returns. A pixel buffer only renders by
			// import, so `Ok` means the fast path ran.
			let surface = pooled(size, rgba);
			assert!(matches!(surface, crate::Surface::PixelBuffer(_)));
			let texture = renderer
				.render(&Frame::new(Timestamp::ZERO, surface))
				.unwrap_or_else(|err| panic!("round {round}: {err}"));

			let pixels = readback(&device, &queue, &texture).await;
			assert_close(pixels[128 * 256 + 128], rgba);
		}
	}

	/// The zero-copy import has to produce the same pixels as the upload of the
	/// same picture. Ignored: needs a GPU. Run with `--ignored`.
	#[cfg(apple)]
	#[tokio::test]
	#[ignore = "needs a Metal GPU; run by just rs macos-test"]
	async fn the_metal_import_matches_the_cpu_path() {
		let (device, queue) = gpu().await;
		let size = Size::new(64, 64);
		let rgba = [77, 153, 230, 255];
		let config = Config {
			usage: wgpu::TextureUsages::COPY_SRC,
			..Config::new()
		};

		let uploaded = {
			let mut renderer = Renderer::new(&device, &queue, config.clone()).expect("a renderer");
			let texture = renderer.render(&solid(size, rgba)).expect("a rendered frame");
			readback(&device, &queue, &texture).await
		};

		// The surface a hardware decode hands back: NV12 and IOSurface-backed.
		// A pixel buffer only renders by import, so `Ok` means the fast path ran.
		let surface = pooled(size, rgba);
		assert!(matches!(surface, crate::Surface::PixelBuffer(_)));

		let mut renderer = Renderer::new(&device, &queue, config).expect("a renderer");
		let texture = renderer
			.render(&Frame::new(Timestamp::ZERO, surface))
			.expect("the Metal import");

		let imported = readback(&device, &queue, &texture).await;
		assert_eq!(uploaded.len(), imported.len());
		for (upload, import) in uploaded.iter().zip(imported.iter()) {
			assert_close(*import, *upload);
		}
	}
}

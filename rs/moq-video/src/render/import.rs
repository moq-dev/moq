//! Getting a frame's pixels into textures a shader can sample: a zero-copy
//! import for a GPU frame, an upload for a CPU one.

use std::sync::Arc;

use super::completion::{self, Completion, Keepalive};
use crate::{Color, Error, Frame, I420, Output, Size, Surface};

/// How a frame's pixels are split across [`Imported::planes`], which decides
/// how to sample them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Layout {
	/// One packed texture, read as RGB in that order whatever the memory order.
	///
	/// Always opaque: ignore the sampled alpha and use `1.0`. The Linux DMA-BUF
	/// formats `XRGB8888`, `ARGB8888`, `XBGR8888` and `ABGR8888` all import as
	/// this, and the `X` ones leave the alpha byte undefined.
	Rgba,
	/// A luma plane in `r`, then a half-resolution plane with U in `r` and V in
	/// `g`.
	Nv12,
	/// A luma plane, then half-resolution U and V planes, each in `r`.
	I420,
}

/// One frame's planes as textures, ready to bind and sample.
///
/// A CPU frame's planes belong to the [`Upload`] it went through, so its next
/// import overwrites them. A GPU frame's planes alias the producer's memory,
/// which stays valid for as long as [`keepalive`](Self::keepalive) says.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Imported {
	/// How to sample [`planes`](Self::planes).
	pub layout: Layout,
	/// The color space of the samples, for [`Conversion::new`](super::Conversion::new).
	/// `None` for [`Layout::Rgba`], which needs no conversion.
	pub color: Option<Color>,
	/// The layout's planes in order. A layout with fewer than three repeats its
	/// last one, so one bind group layout serves every frame.
	pub planes: [wgpu::TextureView; 3],
	/// The producer's lease on the planes' memory. `None` when the textures hold
	/// everything they need themselves.
	///
	/// Keep it while the frame may be drawn again, and give a clone to
	/// [`Importer::retain`] for each submission that draws it. Dropped any
	/// earlier, the producer may overwrite the frame while the GPU reads it.
	pub keepalive: Option<Keepalive>,
}

/// Turns [`Frame`]s into textures for a render pass of your own.
///
/// One importer serves any number of videos: an application compositing several
/// binds each frame's planes in one pass and submits once, where a
/// [`Renderer`](super::Renderer) per video would draw and submit each into a
/// texture first. Keep it alive across frames, since it holds what the
/// platform's importer reuses and the one thread that waits on the GPU.
///
/// Dropping it blocks until the submissions given to [`retain`](Self::retain)
/// finish.
pub struct Importer {
	device: wgpu::Device,
	queue: wgpu::Queue,
	/// Tells an [`Upload`] whose device its textures are on. wgpu compares devices
	/// by an id that repeats across instances, so that cannot.
	identity: Arc<()>,
	/// Started with the first frame that has a keepalive, so an application
	/// drawing only CPU frames runs no thread.
	completion: Option<Completion>,
	/// Built on first use, since it needs the device's underlying `MTLDevice`.
	#[cfg(apple)]
	metal: Option<super::metal::Import>,
}

impl Importer {
	/// Build an importer on an existing `wgpu` device. Both handles are cheap to
	/// clone and are kept.
	///
	/// On Linux, open the device with [`request_device`](super::request_device)
	/// to import DMA-BUFs.
	pub fn new(device: &wgpu::Device, queue: &wgpu::Queue) -> Self {
		Self {
			device: device.clone(),
			queue: queue.clone(),
			identity: Arc::new(()),
			completion: None,
			#[cfg(apple)]
			metal: None,
		}
	}

	/// Get `frame`'s planes as textures: a GPU frame's memory aliased in place,
	/// or a CPU frame written into `upload`.
	///
	/// Pass each video its own `upload`. The write lands before the next
	/// submission runs, so two frames sharing one in the same submission would
	/// both draw the later picture.
	///
	/// Errors on a GPU frame this device cannot import rather than downloading
	/// it: decode or capture with [`output`] of the device to receive only frames
	/// that import.
	pub fn import(&mut self, frame: &Frame, upload: &mut Upload) -> Result<Imported, Error> {
		let imported = match &frame.surface {
			Surface::I420(i420) => upload.write(self, i420)?,
			surface => self.alias(surface)?,
		};
		// Start the worker while there is still a caller to report a failure to.
		if imported.keepalive.is_some() {
			self.completion()?;
		}
		Ok(imported)
	}

	/// Alias a GPU surface's memory, erroring for one this platform has no
	/// importer for.
	fn alias(&mut self, surface: &Surface) -> Result<Imported, Error> {
		match surface {
			#[cfg(target_os = "linux")]
			Surface::DmaBuf(buffer) => super::dmabuf::import(&self.device, buffer),
			#[cfg(apple)]
			Surface::PixelBuffer(buffer) => {
				let metal = match &mut self.metal {
					Some(metal) => metal,
					None => self.metal.insert(super::metal::Import::new(&self.device)?),
				};
				metal.import(&self.device, buffer)
			}
			other => Err(Error::Unsupported(format!(
				"the renderer has no importer for {} surfaces; decode or capture with render::output(&device), which delivers them as CPU frames",
				kind(other)
			))),
		}
	}

	/// Hold `keepalives` until `submission` finishes on the GPU, without
	/// blocking.
	///
	/// Call it after each submission that draws imported frames, with a clone of
	/// every [`Imported::keepalive`] it read. `submission` must come from this
	/// importer's queue.
	pub fn retain(&mut self, submission: wgpu::SubmissionIndex, keepalives: impl IntoIterator<Item = Keepalive>) {
		let keepalives: Vec<_> = keepalives.into_iter().collect();
		if keepalives.is_empty() {
			return;
		}
		match self.completion() {
			Ok(completion) => completion.submit(submission, keepalives),
			// Only for a keepalive another importer made, since `import` started
			// the worker for our own.
			Err(err) => {
				tracing::warn!(%err, "waiting for the GPU inline");
				completion::finish(&self.device, (submission, keepalives));
			}
		}
	}

	fn completion(&mut self) -> Result<&Completion, Error> {
		if self.completion.is_none() {
			self.completion = Some(Completion::new(&self.device)?);
		}
		Ok(self.completion.as_ref().expect("the worker was just started"))
	}
}

/// The textures one video's CPU frames are uploaded into, reused while its size
/// holds.
///
/// Empty until a CPU frame arrives, so a video of GPU frames costs nothing here.
/// Moving to another [`Importer`] starts over with new textures.
#[derive(Debug, Default)]
pub struct Upload {
	planes: Option<Planes>,
}

/// Three single-channel textures: Y at full size, U and V at quarter size.
#[derive(Debug)]
struct Planes {
	importer: Arc<()>,
	size: Size,
	y: wgpu::Texture,
	u: wgpu::Texture,
	v: wgpu::Texture,
	views: [wgpu::TextureView; 3],
}

impl Upload {
	/// An upload with no textures yet.
	pub fn new() -> Self {
		Self::default()
	}

	/// Write a CPU frame's planes, recreating the textures if they do not fit.
	fn write(&mut self, importer: &Importer, i420: &I420) -> Result<Imported, Error> {
		let size = Size::new(i420.width(), i420.height());
		size.validate("render source")?;
		check_limit(&importer.device, size)?;

		let planes = match self.planes.take() {
			Some(planes) if planes.size == size && Arc::ptr_eq(&planes.importer, &importer.identity) => planes,
			_ => Planes::new(importer, size),
		};
		let planes = self.planes.insert(planes);

		let half = Size::new(size.width / 2, size.height / 2);
		write(&importer.queue, &planes.y, size, i420.y());
		write(&importer.queue, &planes.u, half, i420.u());
		write(&importer.queue, &planes.v, half, i420.v());

		Ok(Imported {
			layout: Layout::I420,
			// The conversion that produced these samples says which space they
			// are in where it knows. Only a passthrough (a decode, a camera)
			// leaves it open, and then the resolution is all there is to go on.
			color: Some(i420.color().unwrap_or_else(|| Color::infer(size))),
			planes: planes.views.clone(),
			keepalive: None,
		})
	}
}

/// The [`Output`] to decode and capture with for an [`Importer`] or
/// [`Renderer`](super::Renderer) on `device`.
///
/// [`Output::Render`] when `device` can import this platform's GPU frames, and
/// [`Output::Cpu`] when it cannot, such as wgpu's GL backend, a Linux device
/// opened without [`wgpu::Features::VULKAN_EXTERNAL_MEMORY_DMA_BUF`], or a
/// platform with no importer.
pub fn output(device: &wgpu::Device) -> Output {
	output_with(device, device.features())
}

/// [`output`] for `device` as if it had been opened with `features`, which
/// lets a test cover both answers on a device that has only one of them.
pub(super) fn output_with(device: &wgpu::Device, features: wgpu::Features) -> Output {
	#[cfg(target_os = "linux")]
	let imports = {
		let _ = device;
		super::dmabuf::supports(features)
	};
	#[cfg(apple)]
	let imports = {
		let _ = features;
		super::metal::supports(device)
	};
	#[cfg(not(any(apple, target_os = "linux")))]
	let imports = {
		let _ = (device, features);
		false
	};
	if imports { Output::Render } else { Output::Cpu }
}

/// Whether [`Importer::import`] takes `surface` on a device [`output`] picks
/// [`Output::Render`] for: what that output keeps on the GPU.
pub(crate) fn imports(surface: &Surface) -> bool {
	match surface {
		#[cfg(target_os = "linux")]
		Surface::DmaBuf(buffer) => super::dmabuf::imports(buffer.format()),
		#[cfg(apple)]
		Surface::PixelBuffer(buffer) => super::metal::imports(buffer),
		_ => false,
	}
}

/// A GPU surface's kind, as an error names it.
fn kind(surface: &Surface) -> &'static str {
	match surface {
		#[cfg(target_os = "windows")]
		Surface::Texture(_) => "Direct3D11",
		#[cfg(all(target_os = "linux", feature = "nvidia"))]
		Surface::Cuda(_) => "CUDA",
		#[cfg(target_os = "linux")]
		Surface::Vulkan(_) => "external Vulkan",
		#[cfg(all(target_os = "android", feature = "mediacodec"))]
		Surface::HardwareBuffer(_) => "Android hardware buffer",
		_ => "these",
	}
}

/// Refuse a texture larger than `device` allows, which wgpu would panic on: a
/// publisher picks its own frame size.
pub(super) fn check_limit(device: &wgpu::Device, size: Size) -> Result<(), Error> {
	let limit = device.limits().max_texture_dimension_2d;
	if size.width.max(size.height) > limit {
		return Err(Error::Unsupported(format!(
			"a {size} texture exceeds the wgpu device's max_texture_dimension_2d of {limit}"
		)));
	}
	Ok(())
}

impl Planes {
	fn new(importer: &Importer, size: Size) -> Self {
		let plane = |label: &str, size: Size| {
			importer.device.create_texture(&wgpu::TextureDescriptor {
				label: Some(label),
				size: wgpu::Extent3d {
					width: size.width,
					height: size.height,
					depth_or_array_layers: 1,
				},
				mip_level_count: 1,
				sample_count: 1,
				dimension: wgpu::TextureDimension::D2,
				format: wgpu::TextureFormat::R8Unorm,
				usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
				view_formats: &[],
			})
		};

		let half = Size::new(size.width / 2, size.height / 2);
		let (y, u, v) = (
			plane("moq-video luma", size),
			plane("moq-video chroma u", half),
			plane("moq-video chroma v", half),
		);
		let views = [
			y.create_view(&Default::default()),
			u.create_view(&Default::default()),
			v.create_view(&Default::default()),
		];

		Self {
			importer: importer.identity.clone(),
			size,
			y,
			u,
			v,
			views,
		}
	}
}

/// Upload one tightly-packed plane. `Queue::write_texture` stages the copy
/// itself, so the rows need no alignment padding.
fn write(queue: &wgpu::Queue, texture: &wgpu::Texture, size: Size, data: &[u8]) {
	queue.write_texture(
		wgpu::TexelCopyTextureInfo {
			texture,
			mip_level: 0,
			origin: wgpu::Origin3d::ZERO,
			aspect: wgpu::TextureAspect::All,
		},
		data,
		wgpu::TexelCopyBufferLayout {
			offset: 0,
			bytes_per_row: Some(size.width),
			rows_per_image: Some(size.height),
		},
		wgpu::Extent3d {
			width: size.width,
			height: size.height,
			depth_or_array_layers: 1,
		},
	);
}

#[cfg(test)]
mod tests;

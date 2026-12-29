//! Draw decoded frames on the GPU, handing back a texture you present.
//!
//! The egress half of the zero-copy story, and the fourth role module alongside
//! capture, [`encode`](crate::encode) and
//! [`decode`](crate::decode). [`decode`](crate::decode) keeps a hardware-decoded
//! frame on the GPU; this draws it there too, converting YUV to RGB in a shader
//! instead of downloading pixels to convert them on the CPU.
//!
//! [`Renderer::render`] returns a plain [`wgpu::Texture`], which is the whole
//! integration seam: presenting it to a window, feeding it to egui or bevy, or
//! copying it back is yours to do, so this module carries no windowing or UI
//! dependency.
//!
//! ```no_run
//! # fn example(device: &wgpu::Device, queue: &wgpu::Queue) -> Result<(), moq_video::Error> {
//! use moq_video::render::{Config, Renderer};
//!
//! let mut renderer = Renderer::new(device, queue, Config::new())?;
//! # let frame: moq_video::Frame = todo!();
//! let texture = renderer.render(&frame)?;
//! # let _ = texture;
//! # Ok(())
//! # }
//! ```
//!
//! ## Compositing
//!
//! A [`Renderer`] draws one video into a texture of its own. To draw several in
//! one pass, share an [`Importer`]: it hands back each frame's planes to bind
//! and sample yourself, with [`Conversion`] supplying the YUV to RGB math as a
//! uniform and a WGSL function. Each video keeps its own [`Upload`].
//!
//! ```no_run
//! # fn example(device: &wgpu::Device, queue: &wgpu::Queue) -> Result<(), moq_video::Error> {
//! use moq_video::render::{Importer, Upload};
//!
//! let mut importer = Importer::new(device, queue);
//! # let mut videos: Vec<(moq_video::Frame, Upload)> = Vec::new();
//! let mut layers = Vec::new();
//! for (frame, upload) in &mut videos {
//!     layers.push(importer.import(frame, upload)?);
//! }
//!
//! // Bind each layer's `planes` and draw them all in one pass.
//! # let draw = |_: &[moq_video::render::Imported]| -> wgpu::CommandBuffer { todo!() };
//! let submission = queue.submit([draw(&layers)]).expect("submit render");
//! importer.retain(submission, layers.iter().filter_map(|layer| layer.keepalive.clone()));
//! # Ok(())
//! # }
//! ```
//!
//! ## Zero-copy
//!
//! A hardware-decoded frame is imported by aliasing the decoder's surface as a
//! texture rather than copying it: `CVMetalTextureCache` on macOS and iOS for the
//! `PixelBuffer` variant of [`Surface`](crate::Surface), and Vulkan external
//! memory on Linux for DMA-BUFs, packed or planar. A planar one is imported a
//! memory plane at a time, since Vulkan will not take an NV12 or YU12 buffer as
//! a single image, and the shader was already sampling planes.
// `PixelBuffer` is deliberately not a doc link: the variant is Apple-only, so a
// link to it fails the `-D warnings` rustdoc build on every other platform.
//!
//! Linux callers open the device with [`request_device`]. wgpu enables DMA-BUF
//! import wherever the Vulkan driver supports it. A CPU
//! frame is uploaded as planes. Any other GPU surface, and any import that
//! fails, is an error rather than a download, so a frame's path is settled
//! where it is produced: decode or capture with [`output`] of the device to
//! receive only frames that draw here.
//!
//! ## Export
//!
//! [`export`] runs the other way, handing a texture you drew to an encoder as a
//! [`Frame`](crate::Frame): on the GPU when the encoder reads this platform's
//! GPU surface, read back to the CPU when it does not. [`readback`] is that
//! read back on its own, for a consumer that wants the picture's RGBA pixels
//! with no encoder behind it.
//!
//! Enabled by the non-default `render` feature, which is what pulls in `wgpu`
//! with one backend: Metal on Apple platforms, DX12 on Windows, and Vulkan
//! elsewhere. Enable any other, such as `gles`, on your own `wgpu` dependency.

mod color;
mod completion;
mod device;
pub mod export;
mod import;
pub mod readback;
mod renderer;

pub(crate) use import::imports;

#[cfg(target_os = "linux")]
mod dmabuf;

#[cfg(apple)]
mod metal;

pub use color::Conversion;
pub use completion::Keepalive;
pub use device::request_device;
pub use import::{Imported, Importer, Layout, Upload, output};
pub use renderer::{Config, Renderer};

#[cfg(test)]
pub(crate) mod tests {
	/// The instance tests open devices on: Direct3D12 alone on Windows, which is
	/// what [`export`](super::export) shares textures through there.
	///
	/// Vulkan and OpenGL on Windows load NVIDIA's ICD, whose thread-detach
	/// handler and instance creation take the loader lock and the driver's own
	/// lock in opposite orders. Creating an instance while another test's thread
	/// exits then deadlocks the whole test process.
	pub(crate) fn instance() -> wgpu::Instance {
		#[cfg(target_os = "windows")]
		let backends = wgpu::Backends::DX12;
		#[cfg(not(target_os = "windows"))]
		let backends = wgpu::Backends::all();
		wgpu::Instance::new(wgpu::InstanceDescriptor {
			backends,
			..wgpu::InstanceDescriptor::new_without_display_handle()
		})
	}

	/// An application typically decodes on one task and draws on another, so
	/// the renderer and importer have to cross threads like the rest of the crate's handles.
	/// Compile-time check; fails per-platform if an imported GPU handle
	/// regresses it.
	#[test]
	fn handles_are_thread_safe() {
		fn assert_send<T: Send>() {}
		fn assert_sync<T: Sync>() {}
		assert_send::<super::Renderer>();
		assert_send::<super::Importer>();
		assert_send::<super::Upload>();
		assert_send::<super::Imported>();
		assert_sync::<super::Imported>();
		assert_send::<super::Keepalive>();
		assert_sync::<super::Keepalive>();
	}
}

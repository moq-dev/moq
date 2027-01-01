//! Zero-copy import of a decoded `CVPixelBuffer` into `wgpu`, on macOS and iOS.
//!
//! VideoToolbox hands back IOSurface-backed pixel buffers, and Metal can address
//! an IOSurface directly. `CVMetalTextureCache` is the bridge: it wraps one
//! plane of a pixel buffer as an `MTLTexture` aliasing the same memory, and
//! recycles those wrappers as the decoder cycles its pool. `wgpu` then adopts
//! the texture through its `hal` seam. No download, no upload, no copy.
//!
//! The IOSurface backing is the load-bearing part: a pixel buffer allocated
//! without it (a plain `CVPixelBufferCreate`, as
//! [`Surface::into_pixel_buffer`](crate::Surface::into_pixel_buffer) does when
//! uploading a CPU frame) has no handle Metal can address, and the import fails.
//! Capture and decoder pools always set it, so their frames arrive importable.

use std::ptr::NonNull;

use objc2_core_foundation::{CFDictionary, CFRetained};
use objc2_core_video::{
	CVMetalTexture, CVMetalTextureCache, CVMetalTextureGetTexture, CVPixelBuffer, CVPixelBufferGetHeightOfPlane,
	CVPixelBufferGetPixelFormatType, CVPixelBufferGetWidthOfPlane, kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
	kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange, kCVPixelFormatType_420YpCbCr8Planar,
};
use objc2_metal::{MTLPixelFormat, MTLTextureType};

use super::import::{Imported, Layout, check_limit};
use crate::color::Range;
use crate::frame::apple::PixelBuffer;
use crate::{Color, Error, Size};

fn err(message: impl std::fmt::Display) -> Error {
	Error::render(anyhow::anyhow!("{message}"))
}

/// Holds the CoreVideo wrapper for as long as wgpu keeps the texture made from
/// it.
///
/// CoreVideo's contract is that the `CVMetalTexture` outlives the GPU's use of
/// the `MTLTexture` inside it, and it is the wrapper (not the Metal texture)
/// that holds the source `CVPixelBuffer` open. Release it when the import
/// returns and the buffer goes back to the decoder's pool as soon as the caller
/// drops the frame, free to be handed out and overwritten while a submitted draw
/// is still sampling it. That is a torn frame under pool pressure and nothing at
/// all when the pool is idle, which is the worst way for a bug to behave.
///
/// So the wrapper rides along in the texture's drop callback, which wgpu invokes
/// once it no longer references the texture (after the submissions using it
/// retire).
pub(super) struct Keepalive(
	#[expect(dead_code, reason = "held for its release, never read")] pub(super) CFRetained<CVMetalTexture>,
);

// SAFETY: CoreVideo objects are CoreFoundation types whose retain/release are
// thread-safe. Nothing here dereferences the wrapper after construction; it is
// moved into the drop callback and only ever dropped, which wgpu may do from
// whichever thread retires the submission.
unsafe impl Send for Keepalive {}
unsafe impl Sync for Keepalive {}

/// The layout and range (video swing vs full swing) a pixel format imports as,
/// or `None` when it does not.
fn layout_of(format: u32) -> Option<(Layout, Range)> {
	match format {
		f if f == kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange => Some((Layout::Nv12, Range::Limited)),
		f if f == kCVPixelFormatType_420YpCbCr8BiPlanarFullRange => Some((Layout::Nv12, Range::Full)),
		// Rare: a pool configured for planar output rather than the NV12 every
		// hardware decoder produces. Cheap to support and it keeps the import
		// from being NV12-only by construction.
		f if f == kCVPixelFormatType_420YpCbCr8Planar => Some((Layout::I420, Range::Limited)),
		_ => None,
	}
}

/// Whether [`Import::import`] takes `buffer`'s pixel format.
pub(super) fn imports(buffer: &PixelBuffer) -> bool {
	layout_of(CVPixelBufferGetPixelFormatType(&buffer.buffer)).is_some()
}

/// Whether [`Import::new`] takes `device`: only a Metal one has the `MTLDevice`
/// the texture cache binds to.
pub(super) fn supports(device: &wgpu::Device) -> bool {
	// SAFETY: the handle is only checked for presence and dropped at once.
	unsafe { device.as_hal::<wgpu::hal::api::Metal>() }.is_some()
}

/// A `CVMetalTextureCache` on `device`'s `MTLDevice`, making every texture
/// with `textures` as its attributes.
///
/// Errors when the device is not a Metal one.
pub(super) fn texture_cache(
	device: &wgpu::Device,
	textures: Option<&CFDictionary>,
) -> Result<CFRetained<CVMetalTextureCache>, Error> {
	// SAFETY: the handle is only read to create the cache, and it is dropped
	// before this returns, so nothing outlives the guard.
	let metal =
		unsafe { device.as_hal::<wgpu::hal::api::Metal>() }.ok_or_else(|| err("wgpu device is not a Metal device"))?;

	let mut ptr: *mut CVMetalTextureCache = std::ptr::null_mut();
	// SAFETY: `textures` is a CFDictionary of CoreVideo texture attributes, and
	// `ptr` is a valid out-pointer for the duration.
	let status = unsafe {
		CVMetalTextureCache::create(
			None,
			None,
			metal.raw_device(),
			textures,
			NonNull::new(&mut ptr).expect("stack pointer is non-null"),
		)
	};
	drop(metal);

	NonNull::new(ptr)
		.filter(|_| status == 0)
		// SAFETY: CVMetalTextureCacheCreate returns a +1 reference.
		.map(|ptr| unsafe { CFRetained::from_raw(ptr) })
		.ok_or_else(|| err(format!("CVMetalTextureCacheCreate failed: {status}")))
}

/// A `CVMetalTextureCache` bound to the renderer's Metal device.
///
/// Held across frames on purpose: the cache is what recycles the per-IOSurface
/// texture wrappers, so recreating it per frame would defeat the point.
pub(super) struct Import {
	cache: CFRetained<CVMetalTextureCache>,
}

// SAFETY: CVMetalTextureCache is a CoreFoundation type with thread-safe
// retain/release, and every use here goes through `&mut Import` (an importer
// owns exactly one), so the cache is never touched concurrently. objc2 leaves
// CoreVideo types !Send out of conservatism, but an Importer has to be movable
// between threads like the rest of the crate's handles.
unsafe impl Send for Import {}

impl Import {
	/// Build a texture cache on the same `MTLDevice` wgpu is rendering with.
	///
	/// Errors when the device is not a Metal one, for which
	/// [`output`](super::output) picks `Output::Cpu`.
	pub fn new(device: &wgpu::Device) -> Result<Self, Error> {
		if !supports(device) {
			return Err(err(
				"the wgpu device cannot import pixel buffers: open it on Metal, or decode or capture with render::output(&device)",
			));
		}
		Ok(Self {
			cache: texture_cache(device, None)?,
		})
	}

	/// Alias each plane of `buffer` as a texture.
	pub fn import(&mut self, device: &wgpu::Device, buffer: &PixelBuffer) -> Result<Imported, Error> {
		let size = Size::new(buffer.width(), buffer.height());
		check_limit(device, size)?;
		let format = CVPixelBufferGetPixelFormatType(&buffer.buffer);
		let Some((layout, range)) = layout_of(format) else {
			return Err(err(format!(
				"cannot import pixel format {format:#x}; decode or capture with render::output(&device), which delivers it as CPU frames"
			)));
		};

		// The matrix comes off the buffer's own attachment, which VideoToolbox
		// copies out of the stream's VUI, so an imported frame and the same frame
		// downloaded to the CPU are read the same way. The planar format carries no
		// such attachment, so it falls back to the size guess.
		let color = buffer.color().unwrap_or_else(|| Color::infer(size).with_range(range));

		let planes = match layout {
			Layout::Nv12 => {
				let y = self.plane(device, buffer, 0, MTLPixelFormat::R8Unorm, wgpu::TextureFormat::R8Unorm)?;
				let uv = self.plane(
					device,
					buffer,
					1,
					MTLPixelFormat::RG8Unorm,
					wgpu::TextureFormat::Rg8Unorm,
				)?;
				// The I420 binding goes unread by the NV12 shader, so it just
				// needs something of the right kind bound.
				[y, uv.clone(), uv]
			}
			Layout::I420 => [
				self.plane(device, buffer, 0, MTLPixelFormat::R8Unorm, wgpu::TextureFormat::R8Unorm)?,
				self.plane(device, buffer, 1, MTLPixelFormat::R8Unorm, wgpu::TextureFormat::R8Unorm)?,
				self.plane(device, buffer, 2, MTLPixelFormat::R8Unorm, wgpu::TextureFormat::R8Unorm)?,
			],
			Layout::Rgba => unreachable!("layout_of has no packed format"),
		};

		// Release the wrappers the cache has been holding for buffers the
		// decoder has already recycled. Cheap, and skipping it grows the cache
		// without bound.
		self.cache.flush(0);

		Ok(Imported {
			layout,
			color: Some(color),
			planes,
			// Each texture's drop callback holds its own `Keepalive`.
			keepalive: None,
		})
	}

	/// Wrap one plane as an `MTLTexture` and hand it to wgpu.
	fn plane(
		&self,
		device: &wgpu::Device,
		buffer: &PixelBuffer,
		index: usize,
		metal: MTLPixelFormat,
		format: wgpu::TextureFormat,
	) -> Result<wgpu::TextureView, Error> {
		let image: &CVPixelBuffer = &buffer.buffer;
		let width = CVPixelBufferGetWidthOfPlane(image, index);
		let height = CVPixelBufferGetHeightOfPlane(image, index);
		if width == 0 || height == 0 {
			return Err(err(format!("pixel buffer has no plane {index}")));
		}

		let mut ptr: *mut CVMetalTexture = std::ptr::null_mut();
		// SAFETY: `image` is a live pixel buffer, no attribute dictionary is
		// passed, the plane index is in range (checked above via its extent),
		// and `ptr` is a valid out-pointer.
		let status = unsafe {
			CVMetalTextureCache::create_texture_from_image(
				None,
				&self.cache,
				image,
				None,
				metal,
				width,
				height,
				index,
				NonNull::new(&mut ptr).expect("stack pointer is non-null"),
			)
		};
		let texture = NonNull::new(ptr)
			.filter(|_| status == 0)
			// SAFETY: the create call returns a +1 reference.
			.map(|ptr| unsafe { CFRetained::from_raw(ptr) })
			.ok_or_else(|| err(format!("CVMetalTextureCacheCreateTextureFromImage failed: {status}")))?;

		let raw =
			CVMetalTextureGetTexture(&texture).ok_or_else(|| err("CVMetalTextureGetTexture returned no texture"))?;
		let keepalive = Keepalive(texture);

		let extent = wgpu::Extent3d {
			width: width as u32,
			height: height as u32,
			depth_or_array_layers: 1,
		};
		let descriptor = wgpu::TextureDescriptor {
			label: Some("moq-video imported plane"),
			size: extent,
			mip_level_count: 1,
			sample_count: 1,
			dimension: wgpu::TextureDimension::D2,
			format,
			usage: wgpu::TextureUsages::TEXTURE_BINDING,
			texture_binding_view_dimension: None,
			view_formats: &[],
		};

		// SAFETY: the texture was created by CoreVideo on this device's
		// MTLDevice as a 2D, single-level, single-layer texture of exactly this
		// format and extent, matching `descriptor`. It holds decoded pixels, so
		// it is initialized, and `RESOURCE` is the state a sampled texture is
		// already in. `raw` transfers ownership of our retain into the texture,
		// and the drop callback holds the CoreVideo wrapper for as long as wgpu
		// keeps that texture (see `Keepalive`).
		let texture = unsafe {
			let hal = wgpu::hal::metal::Device::texture_from_raw(
				raw,
				format,
				MTLTextureType::Type2D,
				1,
				1,
				wgpu::hal::CopyExtent {
					width: extent.width,
					height: extent.height,
					depth: 1,
				},
				Some(Box::new(move || drop(keepalive))),
			);
			device.create_texture_from_hal::<wgpu::hal::api::Metal>(hal, &descriptor, wgpu::TextureUses::RESOURCE, true)
		};

		Ok(texture.create_view(&Default::default()))
	}
}

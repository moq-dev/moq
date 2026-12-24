//! [`Frame`]: one raw picture, and [`Surface`]: its pixels and where they live.
//!
//! Representations chosen so the common path stays zero-copy:
//! - `Surface::PixelBuffer` is an Apple `CVPixelBuffer` (IOSurface-backed NV12).
//!   Capture and the VideoToolbox decoder both produce it, and the VideoToolbox
//!   encoder consumes it directly, no copy and no color conversion.
//! - `Surface::Texture` is a Windows Direct3D11 NV12 texture, produced by Media
//!   Foundation capture/decode and Windows.Graphics.Capture, one GPU blit removed from their pools
//!   (which they recycle, so a frame has to be lifted out of them), and consumed
//!   by the hardware encoder MFT on the same device with no copy at all, so a
//!   camera or a decoder reaches an encoder without touching the CPU. Drawing one
//!   still goes through `into_i420`, since the render module imports a
//!   `PixelBuffer` but has no Direct3D11 path yet.
// `render` is deliberately not a doc link: the module sits behind a non-default
// feature, so linking it fails the `-D warnings` rustdoc build of a plain build.
//! - `Surface::DmaBuf` is a Linux DRM allocation, produced by PipeWire capture.
//!   The Vulkan renderer imports supported packed formats directly, while CPU
//!   consumers map linear allocations only.
//! - `Surface::Vulkan` is an external Linux Vulkan image with an explicit
//!   timeline semaphore. Encoders import and convert it on its device, with
//!   no CPU download fallback, then return its producer slot after GPU completion.
//! - `Surface::HardwareBuffer` is an Android `AHardwareBuffer`, produced by the
//!   MediaCodec decoder rendering into an `ImageReader`. A GPU consumer imports
//!   it as a GL or Vulkan image; `into_i420` reads the planes back instead.
//! - `Surface::I420` is CPU-resident planar I420, for the CPU encode path and
//!   platforms without a zero-copy capture.
//!
//! A backend that consumes a GPU surface takes the frame as-is; a CPU encoder
//! asks for I420 via [`Surface::into_i420`], which downloads GPU frames that
//! permit readback. External Vulkan surfaces intentionally refuse that fallback.

use std::borrow::Cow;

#[cfg(target_os = "linux")]
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
#[cfg(target_os = "linux")]
use std::sync::Arc;

use moq_net::Timestamp;

use yuv::{
	BufferStoreMut, YuvConversionMode, YuvError, YuvPlanarImageMut, YuvRange, YuvStandardMatrix, bgra_to_yuv420,
	rgb_to_yuv420, rgba_to_yuv420,
};

use crate::{Color, Error, Size};

#[cfg(any(target_os = "windows", test))]
mod processor;
#[cfg(all(target_os = "linux", feature = "v4l2"))]
mod v4l2;

/// One raw (uncompressed) video frame: the pixels plus when they are shown.
///
/// The currency of the crate's raw side: capture sources and
/// [`decode`](crate::decode) produce these, and
/// [`encode::Encoder::encode`](crate::encode::Encoder::encode) consumes them,
/// handing back the compressed [`encode::Encoded`](crate::encode::Encoded).
#[non_exhaustive]
pub struct Frame {
	/// Presentation timestamp. It rides through the encoder with the picture, so a
	/// backend that buffers or reorders still stamps each packet with the time of
	/// the frame it actually encoded. Capture streams use a monotonic timeline
	/// private to that stream; turnkey publishing maps it to the broadcast clock.
	pub timestamp: Timestamp,
	/// The pixels, and where they currently live.
	pub surface: Surface,
}

/// Prints the timestamp and size, never the pixels.
impl std::fmt::Debug for Frame {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Frame")
			.field("timestamp", &self.timestamp)
			.field("size", &self.size())
			.finish_non_exhaustive()
	}
}

impl Frame {
	/// A frame shown at `timestamp`.
	pub fn new(timestamp: Timestamp, surface: Surface) -> Self {
		Self { timestamp, surface }
	}

	/// The frame resolution, from the surface itself.
	pub fn size(&self) -> Size {
		Size::new(self.surface.width(), self.surface.height())
	}

	/// A copy of this frame scaled to exactly `size` (both dimensions even and
	/// non-zero), preserving the timestamp. GPU-backed surfaces scale on the GPU
	/// and stay there unless `config` says otherwise or the device can't, as
	/// [`Surface::resize`] lists. The exact-size operation;
	/// [`decode::Config::scale_hint`](crate::decode::Config::scale_hint) is the
	/// best-effort request that lets a decoder with a hardware scaler skip it.
	pub fn resize(&self, size: Size, config: &crate::resize::Config) -> Result<Frame, Error> {
		Ok(Frame {
			timestamp: self.timestamp,
			surface: self.surface.resize(size, config)?,
		})
	}
}

/// A DRM pixel format code carried by a Linux DMA-BUF.
///
/// The four bytes are the kernel DRM fourcc, kept as a newtype so a stride,
/// PipeWire format id, or another bare integer cannot be passed accidentally.
#[cfg(target_os = "linux")]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct DrmFormat(u32);

#[cfg(target_os = "linux")]
impl DrmFormat {
	/// Semi-planar 8-bit 4:2:0 YUV: one luma plane, one interleaved Cb/Cr plane.
	pub const NV12: Self = Self::from_bytes(*b"NV12");
	/// Fully planar 8-bit 4:2:0 YUV as named by DRM (`YU12`): luma, then Cb, then Cr.
	pub const YUV420: Self = Self::from_bytes(*b"YU12");
	/// Packed BGRx8888 as named by DRM (`XR24`).
	pub const XRGB8888: Self = Self::from_bytes(*b"XR24");
	/// Packed BGRA8888 as named by DRM (`AR24`).
	pub const ARGB8888: Self = Self::from_bytes(*b"AR24");
	/// Packed RGBx8888 as named by DRM (`XB24`).
	pub const XBGR8888: Self = Self::from_bytes(*b"XB24");
	/// Packed RGBA8888 as named by DRM (`AB24`).
	pub const ABGR8888: Self = Self::from_bytes(*b"AB24");

	/// Build a DRM fourcc from its four ASCII bytes.
	pub const fn from_bytes(bytes: [u8; 4]) -> Self {
		Self(u32::from_le_bytes(bytes))
	}

	/// The integer value used by DRM, Vulkan, EGL, and VAAPI descriptors.
	pub const fn as_raw(self) -> u32 {
		self.0
	}
}

/// One plane within a Linux DMA-BUF allocation.
#[cfg(target_os = "linux")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DmaBufPlane {
	offset: u32,
	stride: u32,
}

#[cfg(target_os = "linux")]
impl DmaBufPlane {
	/// Describe a plane's byte offset and row stride.
	pub const fn new(offset: u32, stride: u32) -> Self {
		Self { offset, stride }
	}

	/// Byte offset of this plane from the start of the exported allocation.
	pub const fn offset(&self) -> u32 {
		self.offset
	}

	/// Bytes between adjacent rows in this plane.
	pub const fn stride(&self) -> u32 {
		self.stride
	}
}

/// An exported Linux DMA-BUF descriptor and its producer lease.
///
/// Keep this value alive for as long as an external device may read from the
/// descriptor returned by [`as_fd`](Self::as_fd). Dropping it releases the
/// producer's buffer when no other frame or export still owns that lease.
#[cfg(target_os = "linux")]
pub struct DmaBufExport {
	fd: OwnedFd,
	#[cfg_attr(
		not(feature = "render"),
		expect(
			dead_code,
			reason = "the producer's lease, held so its buffer outlives the descriptor. Only the renderer ever reads it back out, through `into_parts`, so without that feature the field is pure keepalive rather than dead"
		)
	)]
	inner: Arc<dyn DmaBufFrame>,
}

/// How long to wait on a producer's write fence before giving up.
///
/// Vulkan does not adopt a DMA-BUF's implicit fence, so a reader has to wait for
/// it here. A screen frame's fence signals within a frame time; anything past
/// this is a wedged compositor, and the caller's CPU fallback beats blocking a
/// render thread forever.
#[cfg(target_os = "linux")]
const DMA_BUF_FENCE_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(500);

#[cfg(target_os = "linux")]
pub(crate) fn wait_dma_buf_readable(fd: BorrowedFd<'_>) -> std::io::Result<()> {
	let mut event = libc::pollfd {
		fd: fd.as_raw_fd(),
		events: libc::POLLIN,
		revents: 0,
	};
	let deadline = kio::clock::now().saturating_add(DMA_BUF_FENCE_TIMEOUT);
	loop {
		// A signal restarts the wait against the same deadline rather than
		// granting a fresh budget, so the total stall stays bounded.
		let remaining = deadline.saturating_duration_since(kio::clock::now());
		if remaining.is_zero() {
			return Err(std::io::Error::from(std::io::ErrorKind::TimedOut));
		}
		// SAFETY: `event` is valid for this call and `fd` remains borrowed until
		// the producer's current write fence has completed.
		let result = unsafe {
			libc::poll(
				&mut event,
				1,
				remaining.as_millis().min(i32::MAX as u128) as libc::c_int,
			)
		};
		if result > 0 && event.revents & libc::POLLIN != 0 {
			return Ok(());
		}
		if result == 0 {
			return Err(std::io::Error::from(std::io::ErrorKind::TimedOut));
		}
		if result < 0 {
			let error = std::io::Error::last_os_error();
			if error.kind() == std::io::ErrorKind::Interrupted {
				continue;
			}
			return Err(error);
		}
		return Err(std::io::Error::other(format!(
			"DMA-BUF poll returned events {:#x}",
			event.revents
		)));
	}
}

#[cfg(target_os = "linux")]
impl DmaBufExport {
	/// Borrow the exported descriptor without separating it from its producer lease.
	pub fn as_fd(&self) -> std::os::fd::BorrowedFd<'_> {
		std::os::fd::AsFd::as_fd(&self.fd)
	}

	/// Split the descriptor from the lease that keeps the producer's buffer alive,
	/// for a consumer that has to own the two separately. Only the renderer does.
	#[cfg(feature = "render")]
	pub(crate) fn into_parts(self) -> (OwnedFd, Arc<dyn DmaBufFrame>) {
		(self.fd, self.inner)
	}
}

#[cfg(target_os = "linux")]
impl std::os::fd::AsFd for DmaBufExport {
	fn as_fd(&self) -> std::os::fd::BorrowedFd<'_> {
		std::os::fd::AsFd::as_fd(&self.fd)
	}
}

#[cfg(target_os = "linux")]
impl std::fmt::Debug for DmaBufExport {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("DmaBufExport").finish_non_exhaustive()
	}
}

/// A Linux DMA-BUF surface with an on-demand exported descriptor.
///
/// Cloning this value retains the producer's surface but opens no file
/// descriptor. [`export`](Self::export) duplicates the descriptor only when a
/// consumer is ready to import it, avoiding one open fd for every buffered
/// frame. Dropping the last clone or [`DmaBufExport`] releases the producer's
/// buffer.
#[cfg(target_os = "linux")]
#[derive(Clone)]
pub struct DmaBuf {
	format: DrmFormat,
	modifier: u64,
	width: u32,
	height: u32,
	planes: Vec<DmaBufPlane>,
	color: Option<Color>,
	inner: Arc<dyn DmaBufFrame>,
}

#[cfg(target_os = "linux")]
impl std::fmt::Debug for DmaBuf {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("DmaBuf")
			.field("format", &self.format)
			.field("modifier", &format_args!("{:#x}", self.modifier))
			.field("width", &self.width)
			.field("height", &self.height)
			.field("planes", &self.planes)
			.finish_non_exhaustive()
	}
}

#[cfg(any(test, feature = "vaapi", feature = "v4l2", feature = "pipewire"))]
#[cfg(target_os = "linux")]
impl DmaBufLayout {
	/// Whether [`DmaBuf::adopt`] takes this layout.
	pub(crate) fn validate(&self) -> Result<(), Error> {
		self.size.validate("DMA-BUF")?;
		if self.planes.is_empty() || self.planes.len() > 4 || self.planes.iter().any(|plane| plane.stride == 0) {
			return Err(Error::Unsupported(
				"DMA-BUF requires one to four planes with non-zero strides".into(),
			));
		}
		Ok(())
	}
}

#[cfg(target_os = "linux")]
impl DmaBuf {
	/// Retain an external DMA-BUF and its producer's release guard.
	///
	/// Clones share the descriptor and guard; exports duplicate the FD as needed.
	/// External buffers refuse CPU download, including linear allocations.
	#[cfg(test)]
	pub(crate) fn new<T: Send + Sync + 'static>(fd: OwnedFd, layout: DmaBufLayout, owner: T) -> Result<Self, Error> {
		Self::adopt(layout, Arc::new(ExternalDmaBuf { fd, _owner: owner }))
	}

	#[cfg(any(test, feature = "vaapi", feature = "v4l2", feature = "pipewire"))]
	pub(crate) fn adopt(layout: DmaBufLayout, inner: Arc<dyn DmaBufFrame>) -> Result<Self, Error> {
		layout.validate()?;
		let DmaBufLayout {
			format,
			modifier,
			size,
			planes,
			color,
		} = layout;
		Ok(Self {
			format,
			modifier,
			width: size.width,
			height: size.height,
			planes,
			color,
			inner,
		})
	}

	/// The producer's own surface, when it is a `T`.
	#[cfg_attr(
		not(all(target_os = "linux", feature = "v4l2")),
		expect(dead_code, reason = "only the Jetson's codecs take a producer's surface as it is")
	)]
	pub(crate) fn producer<T: 'static>(&self) -> Option<&T> {
		self.inner.as_any()?.downcast_ref()
	}

	/// Wait for producer writes, then export the descriptor with its producer lease.
	pub fn export(&self) -> std::io::Result<DmaBufExport> {
		let fd = self.inner.export()?;
		wait_dma_buf_readable(fd.as_fd())?;
		Ok(DmaBufExport {
			fd,
			inner: self.inner.clone(),
		})
	}

	/// DRM fourcc describing the plane layout.
	pub const fn format(&self) -> DrmFormat {
		self.format
	}

	/// DRM format modifier describing the allocation's tiling.
	pub const fn modifier(&self) -> u64 {
		self.modifier
	}

	/// Visible width in pixels.
	///
	/// Not the extent the producer allocated, which is padded: the padding is in
	/// each plane's [`stride`](DmaBufPlane::stride) and in where the next plane
	/// [`starts`](DmaBufPlane::offset), and neither follows from this.
	pub const fn width(&self) -> u32 {
		self.width
	}

	/// Visible height in pixels. As [`width`](Self::width), this is not the
	/// allocated extent.
	pub const fn height(&self) -> u32 {
		self.height
	}

	/// Plane offsets and row strides, in format order.
	pub fn planes(&self) -> &[DmaBufPlane] {
		&self.planes
	}

	/// The color space of these samples where the producer named one.
	///
	/// `None` for the usual case of a producer that says nothing, which for YUV
	/// pixels means the consumer falls back to [`Color::infer`]. Packed RGB
	/// needs no answer at all.
	pub const fn color(&self) -> Option<Color> {
		self.color
	}
}

/// The format, tiling, and plane layout of an external DMA-BUF.
#[cfg(all(
	target_os = "linux",
	any(test, feature = "vaapi", feature = "v4l2", feature = "pipewire")
))]
#[derive(Clone, Debug)]
pub(crate) struct DmaBufLayout {
	/// DRM fourcc describing the pixel format.
	pub(crate) format: DrmFormat,
	/// DRM modifier describing memory tiling; defaults to linear.
	pub(crate) modifier: u64,
	/// Visible image dimensions.
	pub(crate) size: Size,
	/// Plane offsets and row strides, in format order.
	pub(crate) planes: Vec<DmaBufPlane>,
	/// Color space of YUV samples, when the producer knows it.
	pub(crate) color: Option<Color>,
}

#[cfg(all(test, target_os = "linux"))]
impl DmaBufLayout {
	/// Describe linear planes and set optional tiling and color fields afterward.
	pub(crate) fn new(format: DrmFormat, size: Size, planes: Vec<DmaBufPlane>) -> Self {
		Self {
			format,
			modifier: 0,
			size,
			planes,
			color: None,
		}
	}
}

#[cfg(all(test, target_os = "linux"))]
struct ExternalDmaBuf<T: Send + Sync + 'static> {
	fd: OwnedFd,
	_owner: T,
}

#[cfg(all(test, target_os = "linux"))]
impl<T: Send + Sync + 'static> DmaBufFrame for ExternalDmaBuf<T> {
	fn export(&self) -> std::io::Result<OwnedFd> {
		self.fd.try_clone()
	}
	fn download_i420(&self) -> Result<I420, Error> {
		Err(Error::Unsupported(
			"external DMA-BUF surfaces have no CPU download fallback".into(),
		))
	}
}

/// The producer-owned half of a DMA-BUF surface.
///
/// Kept private to the crate so backend lifetimes and download mechanisms do
/// not become public implementable API. [`DmaBuf`] is the stable consumer seam.
#[cfg(target_os = "linux")]
pub(crate) trait DmaBufFrame: Send + Sync {
	fn export(&self) -> std::io::Result<OwnedFd>;
	fn download_i420(&self) -> Result<I420, Error>;
	/// The producer's own surface, for a consumer on the same hardware that can use it as it
	/// is rather than through an exported descriptor.
	fn as_any(&self) -> Option<&dyn std::any::Any> {
		None
	}
}

/// Where a frame's pixels currently live.
///
/// Decoders and capture sources hand these out; encoders and renderers consume
/// them. Match to take a zero-copy fast path for the representation you can use,
/// and fall back to [`into_i420`](Self::into_i420) for representations that
/// permit CPU readback. `Surface::Vulkan` intentionally refuses that fallback:
///
/// ```ignore
/// match surface {
///     #[cfg(any(target_os = "macos", target_os = "ios"))]
///     Surface::PixelBuffer(buffer) => draw_metal(buffer),
///     other => upload(other.into_i420()?),
/// }
/// ```
///
/// Variants are platform-gated, and the enum is `#[non_exhaustive]` so new
/// representations stay additive: write that `other` arm and your code keeps
/// building everywhere.
#[non_exhaustive]
pub enum Surface {
	/// Zero-copy GPU surface (Apple `CVPixelBuffer`), from capture or a
	/// VideoToolbox decode.
	#[cfg(apple)]
	PixelBuffer(apple::PixelBuffer),
	/// Zero-copy GPU texture (Windows Direct3D11 NV12).
	#[cfg(target_os = "windows")]
	Texture(d3d11::Texture),
	/// GPU buffer (Linux CUDA NV12). Produced by the NVDEC decoder or the GPU
	/// color converter, and scaled on the GPU into the NVENC encoder's input.
	#[cfg(all(target_os = "linux", feature = "nvidia"))]
	Cuda(cuda::Frame),
	/// External Vulkan RGBA8 / BGRA8 image with explicit GPU synchronization.
	#[cfg(target_os = "linux")]
	Vulkan(vulkan::Frame),
	/// Linux DMA-BUF, exported on access and retained until the last clone drops.
	#[cfg(target_os = "linux")]
	DmaBuf(DmaBuf),
	/// Zero-copy GPU buffer (Android `AHardwareBuffer`, 4:2:0 8-bit). Produced
	/// only by the MediaCodec decoder.
	#[cfg(all(target_os = "android", feature = "mediacodec"))]
	HardwareBuffer(android::HardwareBuffer),
	/// CPU-resident planar I420.
	I420(I420),
}

impl Surface {
	/// The frame width in pixels.
	pub fn width(&self) -> u32 {
		match self {
			#[cfg(apple)]
			Surface::PixelBuffer(s) => s.width,
			#[cfg(target_os = "windows")]
			Surface::Texture(t) => t.width,
			#[cfg(all(target_os = "linux", feature = "nvidia"))]
			Surface::Cuda(c) => c.width,
			#[cfg(target_os = "linux")]
			Surface::Vulkan(v) => v.width(),
			#[cfg(target_os = "linux")]
			Surface::DmaBuf(d) => d.width,
			#[cfg(all(target_os = "android", feature = "mediacodec"))]
			Surface::HardwareBuffer(b) => b.width,
			Surface::I420(i) => i.width,
		}
	}

	/// The frame height in pixels.
	pub fn height(&self) -> u32 {
		match self {
			#[cfg(apple)]
			Surface::PixelBuffer(s) => s.height,
			#[cfg(target_os = "windows")]
			Surface::Texture(t) => t.height,
			#[cfg(all(target_os = "linux", feature = "nvidia"))]
			Surface::Cuda(c) => c.height,
			#[cfg(target_os = "linux")]
			Surface::Vulkan(v) => v.height(),
			#[cfg(target_os = "linux")]
			Surface::DmaBuf(d) => d.height,
			#[cfg(all(target_os = "android", feature = "mediacodec"))]
			Surface::HardwareBuffer(b) => b.height,
			Surface::I420(i) => i.height,
		}
	}

	/// A second handle on this picture, which capture keeps to repeat a still
	/// screen. A GPU surface is retained rather than copied. `None` for an Android
	/// buffer, which holds a decoder's queue slot and never comes from capture.
	#[cfg(feature = "capture")]
	pub(crate) fn retain(&self) -> Option<Self> {
		Some(match self {
			#[cfg(apple)]
			Surface::PixelBuffer(s) => Surface::PixelBuffer(apple::PixelBuffer {
				buffer: s.buffer.clone(),
				width: s.width,
				height: s.height,
				color: s.color,
			}),
			#[cfg(target_os = "windows")]
			Surface::Texture(t) => Surface::Texture(d3d11::Texture {
				device: t.device.clone(),
				texture: t.texture.clone(),
				width: t.width,
				height: t.height,
				color: t.color,
			}),
			#[cfg(all(target_os = "linux", feature = "nvidia"))]
			Surface::Cuda(c) => Surface::Cuda(c.clone()),
			#[cfg(target_os = "linux")]
			Surface::Vulkan(v) => Surface::Vulkan(v.clone()),
			#[cfg(target_os = "linux")]
			Surface::DmaBuf(d) => Surface::DmaBuf(d.clone()),
			#[cfg(all(target_os = "android", feature = "mediacodec"))]
			Surface::HardwareBuffer(_) => return None,
			Surface::I420(i) => Surface::I420(i.clone()),
		})
	}

	/// Convert tightly-packed RGBA (`width * height * 4` bytes, no row padding) to
	/// a CPU I420 surface in [`Color::infer`]'s color space for `size`, limited
	/// range. The result reports it via [`I420::color`], and an encoder writes it
	/// into the bitstream, so the pixels and their label cannot disagree.
	///
	/// The bring-your-own-pixels entry point: wrap the result in a [`Frame`] to
	/// encode it. A capture source or decoder hands you a surface directly, often a
	/// GPU one, so don't route those through here. For RGB or BGRA pixels, a padded
	/// row pitch, or a color space of your choosing, use [`I420::from_rgb`],
	/// [`I420::from_rgba`], or [`I420::from_bgra`].
	pub fn rgba(rgba: &[u8], size: Size) -> Result<Self, Error> {
		size.validate("RGBA frame")?;
		let expected = size.byte_len(4, "RGBA frame")?;
		if rgba.len() != expected {
			return Err(Error::codec(anyhow::anyhow!(
				"RGBA buffer is {} bytes, expected {expected} for {size}",
				rgba.len()
			)));
		}
		let stride = size.width.checked_mul(4).ok_or_else(|| {
			Error::codec(anyhow::anyhow!(
				"RGBA frame {size}: row stride is too large to represent"
			))
		})?;
		Ok(Surface::I420(I420::from_rgba(rgba, stride, size, Color::infer(size))?))
	}

	/// A copy scaled to `size`. GPU-backed surfaces stay on the GPU, except as
	/// below. The pixel half of [`Frame::resize`],
	/// which is what you usually want since it carries the timestamp across too.
	///
	/// A GPU scaler that a driver refuses falls back to downloading and scaling
	/// on the CPU where the surface permits readback. A Direct3D 11 texture
	/// resized along one axis only, such as 1920x1080 to 640x1080, also scales on
	/// the CPU, because the video processor can corrupt that shape. External
	/// Vulkan surfaces fail instead because their contract forbids CPU pixel access.
	///
	/// The result keeps the source's [`color`](Self::color). An unlabelled source
	/// means what [`Color::infer`] guesses for its own size, so the result is
	/// labelled with that: scaling across 576 lines would otherwise change the
	/// guess without changing the samples.
	pub fn resize(&self, size: Size, config: &crate::resize::Config) -> Result<Surface, Error> {
		let output = config.output.resolve(self);
		// Counts as a use on builds where every GPU arm is compiled out.
		let _ = output;
		size.validate("resize to")?;

		let implied = self
			.color()
			.unwrap_or_else(|| Color::infer(Size::new(self.width(), self.height())));
		let mut resized = match self {
			Surface::I420(i420) => Surface::I420(i420.resize(size)?),
			#[cfg(apple)]
			Surface::PixelBuffer(pixels) if output == crate::Output::Cpu => Surface::I420(pixels.download_i420()?.resize(size)?),
			#[cfg(apple)]
			Surface::PixelBuffer(pixels) => match pixels.resize(size.width, size.height) {
				Ok(scaled) => Surface::PixelBuffer(scaled),
				// A transfer session or pool can fail on older hardware. Keep the
				// stream alive with the universal CPU path.
				Err(err) => {
					static WARN_ONCE: std::sync::Once = std::sync::Once::new();
					WARN_ONCE.call_once(|| tracing::warn!(%err, "GPU resize failed; falling back to the CPU"));
					Surface::I420(pixels.download_i420()?.resize(size)?)
				}
			},
			#[cfg(all(target_os = "linux", feature = "nvidia"))]
			Surface::Cuda(cuda) if output == crate::Output::Cpu => Surface::I420(cuda.download_i420()?.resize(size)?),
			#[cfg(all(target_os = "linux", feature = "nvidia"))]
			Surface::Cuda(cuda) => match cuda.resize(size) {
				Ok(scaled) => Surface::Cuda(scaled),
				// E.g. the driver rejected the vendored PTX: degrade to a CPU
				// resize (download once) instead of killing the stream.
				Err(err) => {
					static WARN_ONCE: std::sync::Once = std::sync::Once::new();
					WARN_ONCE.call_once(|| tracing::warn!(%err, "GPU resize failed; falling back to the CPU"));
					Surface::I420(cuda.download_i420()?.resize(size)?)
				}
			},
			#[cfg(target_os = "linux")]
			Surface::Vulkan(_) => {
				return Err(Error::Unsupported(
					"External Vulkan surfaces require a GPU consumer and cannot be resized or downloaded".into(),
				));
			}
			#[cfg(target_os = "windows")]
			Surface::Texture(texture) if output == crate::Output::Cpu => Surface::I420(texture.download_i420()?.resize(size)?),
			// The video processor can corrupt a resize along one axis, so that
			// shape always scales on the CPU, without the warning below.
			#[cfg(target_os = "windows")]
			Surface::Texture(texture) if processor::Plan::one_axis(Size::new(texture.width, texture.height), size) => {
				Surface::I420(texture.download_i420()?.resize(size)?)
			}
			#[cfg(target_os = "windows")]
			Surface::Texture(texture) => match texture.resize(size.width, size.height) {
				Ok(scaled) => Surface::Texture(scaled),
				// A driver that won't render to NV12 has no video-processor path
				// at all: degrade to a CPU resize (download once) instead of
				// killing the stream.
				Err(err) => {
					static WARN_ONCE: std::sync::Once = std::sync::Once::new();
					WARN_ONCE.call_once(|| tracing::warn!(%err, "GPU resize failed; falling back to the CPU"));
					Surface::I420(texture.download_i420()?.resize(size)?)
				}
			},
			// A Jetson's decoded and scaled frames stay in NVMM, scaled by the VIC
			// into a surface the Jetson's encoder takes as it is. A named render node
			// is where the caller wants the scaled buffer, so it takes the VA-API path.
			#[cfg(all(target_os = "linux", feature = "v4l2"))]
			Surface::DmaBuf(buffer)
				if output == crate::Output::Native
					&& config.device.render().is_none()
					&& crate::device::v4l2::jetson::nvmm(buffer).is_some() =>
			{
				let source = crate::device::v4l2::jetson::nvmm(buffer).expect("checked by the guard");
				match crate::device::v4l2::jetson::resize(source, size) {
					Ok(scaled) => Surface::DmaBuf(scaled),
					Err(err) => {
						static WARN_ONCE: std::sync::Once = std::sync::Once::new();
						WARN_ONCE.call_once(|| tracing::warn!(%err, "VIC resize failed; falling back to the CPU"));
						Surface::I420(buffer.inner.download_i420()?.resize(size)?)
					}
				}
			}
			// Scaled by the VA-API video processor, which also converts packed
			// RGB to NV12 on the way, so the result is ready for the VAAPI
			// encoder to import. If VA-API is missing or refuses the buffer,
			// download and resize on the CPU.
			#[cfg(all(target_os = "linux", feature = "vaapi"))]
			Surface::DmaBuf(buffer) if output == crate::Output::Native => {
				match vaapi::resize(buffer, size, config.device.render()) {
					Ok(scaled) => Surface::DmaBuf(scaled),
					Err(err) => {
						static WARN_ONCE: std::sync::Once = std::sync::Once::new();
						WARN_ONCE.call_once(|| tracing::warn!(%err, "GPU resize failed; falling back to the CPU"));
						Surface::I420(buffer.inner.download_i420()?.resize(size)?)
					}
				}
			}
			#[cfg(any(target_os = "linux", all(target_os = "android", feature = "mediacodec")))]
			other => Surface::I420(other.to_i420()?.into_owned().resize(size)?),
		};
		resized.label(implied);
		Ok(resized)
	}

	/// The pixels as tightly-packed I420 (YUV 4:2:0): Y (`width * height` bytes),
	/// then U, then V (`width/2 * height/2` each), no row padding.
	///
	/// Free for `Surface::I420`; downloads native GPU surfaces that permit
	/// readback, so it is the universal arm of a `match` on every other
	/// platform. A external Vulkan surface returns [`Error::Unsupported`] because
	/// its contract deliberately exposes no CPU pixel path.
	pub fn into_i420(self) -> Result<I420, Error> {
		match self {
			Surface::I420(i420) => Ok(i420),
			#[cfg(any(
				apple,
				target_os = "windows",
				target_os = "linux",
				all(target_os = "android", feature = "mediacodec")
			))]
			other => Ok(other.to_i420()?.into_owned()),
		}
	}

	/// Convert to owned, tightly packed RGBA8 pixels on the CPU.
	///
	/// Native GPU surfaces that permit readback are downloaded first; CPU I420 is
	/// converted directly. External Vulkan surfaces return [`Error::Unsupported`].
	/// The conversion honors [`color`](Self::color) and otherwise falls back to
	/// [`Color::infer`].
	pub fn to_rgba(&self, config: &crate::convert::Config) -> Result<crate::convert::Rgba, Error> {
		crate::convert::rgba(self, config)
	}

	/// The pixels as a CoreVideo pixel buffer, the mirror of
	/// [`into_i420`](Self::into_i420) pointing the other way.
	///
	/// Free for `Surface::PixelBuffer` (a retain, staying on the GPU);
	/// a CPU frame is uploaded into a fresh buffer, so this always yields something
	/// drawable rather than making you write the upload. Wrap its
	/// [`buffer`](apple::PixelBuffer::buffer) in a `CVMetalTextureCache` to render it.
	///
	/// Check `CVPixelBufferGetPixelFormatType` before sampling: a hardware decode
	/// gives NV12 (bi-planar), an uploaded CPU frame planar I420.
	///
	/// A decoded buffer comes from the decoder's pool, so holding many frames holds
	/// pool slots and eventually stalls decoding. Draw and drop.
	#[cfg(apple)]
	pub fn into_pixel_buffer(self) -> Result<apple::PixelBuffer, Error> {
		match self {
			Surface::PixelBuffer(pixels) => Ok(pixels),
			Surface::I420(i420) => {
				let mut pixels = apple::PixelBuffer::new(apple::upload_i420(&i420)?, i420.width, i420.height);
				pixels.color = i420.color;
				Ok(pixels)
			}
		}
	}

	/// The color space these samples are in, when it is known rather than
	/// guessed. A decoded frame carries its stream's; `None` for pixels that
	/// merely passed through without anything naming their space, a camera's raw
	/// YUYV among them.
	///
	/// Worth reading before encoding pixels you resized or decoded: they keep
	/// their source's space, which need not match what an encoder sized for them
	/// would infer. Pass this to
	/// [`encode::Config::color`](crate::encode::Config::color) to keep the label
	/// honest; the encoder refuses a frame that disagrees with it.
	pub fn color(&self) -> Option<Color> {
		match self {
			#[cfg(apple)]
			Surface::PixelBuffer(s) => s.color(),
			#[cfg(target_os = "windows")]
			Surface::Texture(texture) => texture.color,
			#[cfg(all(target_os = "linux", feature = "nvidia"))]
			Surface::Cuda(c) => c.color(),
			#[cfg(target_os = "linux")]
			Surface::Vulkan(_) => None,
			#[cfg(target_os = "linux")]
			Surface::DmaBuf(d) => d.color,
			#[cfg(all(target_os = "android", feature = "mediacodec"))]
			Surface::HardwareBuffer(b) => b.color,
			Surface::I420(i) => i.color(),
		}
	}

	/// Name the space of a surface that names none, leaving one that does alone.
	///
	/// For what the crate knows and the surface cannot carry on its own: the
	/// stream a decoder read, or the size a frame had before a resize. A CoreVideo
	/// buffer's attachment names only the matrix, so a label overrides it; an
	/// external Vulkan image is RGB and takes none.
	pub(crate) fn label(&mut self, color: Color) {
		let slot = match self {
			#[cfg(apple)]
			Surface::PixelBuffer(buffer) => &mut buffer.color,
			#[cfg(target_os = "windows")]
			Surface::Texture(texture) => &mut texture.color,
			#[cfg(all(target_os = "linux", feature = "nvidia"))]
			Surface::Cuda(cuda) => &mut cuda.color,
			#[cfg(target_os = "linux")]
			Surface::Vulkan(_) => return,
			#[cfg(target_os = "linux")]
			Surface::DmaBuf(buffer) => &mut buffer.color,
			#[cfg(all(target_os = "android", feature = "mediacodec"))]
			Surface::HardwareBuffer(buffer) => &mut buffer.color,
			Surface::I420(i420) => &mut i420.color,
		};
		slot.get_or_insert(color);
	}

	/// A CPU I420 view, downloading a GPU frame only if necessary.
	///
	/// Borrowed for `Surface::I420`, owned for a GPU surface that permits
	/// readback, and unsupported for external Vulkan. The borrowing counterpart to
	/// [`into_i420`](Self::into_i420), for a
	/// caller that cannot give up the surface: a publisher's preview frame is
	/// shared with every rendition's encoder, so its `Arc` never has a refcount
	/// of one and no consuming exit is reachable from it.
	pub fn to_i420(&self) -> Result<Cow<'_, I420>, Error> {
		match self {
			#[cfg(apple)]
			Surface::PixelBuffer(s) => Ok(Cow::Owned(s.download_i420()?)),
			#[cfg(target_os = "windows")]
			Surface::Texture(t) => Ok(Cow::Owned(t.download_i420()?)),
			#[cfg(all(target_os = "linux", feature = "nvidia"))]
			Surface::Cuda(c) => Ok(Cow::Owned(c.download_i420()?)),
			#[cfg(target_os = "linux")]
			Surface::Vulkan(_) => Err(Error::Unsupported(
				"External Vulkan surfaces have no CPU mapping or download fallback".into(),
			)),
			#[cfg(target_os = "linux")]
			Surface::DmaBuf(d) => {
				let mut i420 = d.inner.download_i420()?;
				if let Some(color) = d.color {
					i420.color.get_or_insert(color);
				}
				Ok(Cow::Owned(i420))
			}
			#[cfg(all(target_os = "android", feature = "mediacodec"))]
			Surface::HardwareBuffer(b) => Ok(Cow::Owned(b.download_i420()?)),
			Surface::I420(i) => Ok(Cow::Borrowed(i)),
		}
	}
}

/// A raw video frame in planar I420 (YUV 4:2:0), tightly packed (no padding),
/// at the encoder resolution. Width and height are even (chroma is 2x2).
#[derive(Clone)]
pub struct I420 {
	pub(crate) width: u32,
	pub(crate) height: u32,
	/// Y plane (`width * height`) then U then V (`width/2 * height/2` each).
	pub(crate) data: Vec<u8>,
	/// The color space these samples are in, when it is known rather than
	/// guessed. Set by the conversions that pick a matrix themselves; `None`
	/// where the pixels only passed through (a decode, a camera) and the
	/// bitstream's answer did not come with them.
	pub(crate) color: Option<Color>,
}

impl I420 {
	/// Wrap tightly-packed I420 planes: Y (`width * height`), then U, then V
	/// (`width/2 * height/2` each), no row padding.
	///
	/// Both dimensions must be even and non-zero (4:2:0 chroma is 2x2), and `data`
	/// must be exactly [`I420::len`] bytes. Checked here so a short buffer can't
	/// reach a plane split and panic downstream.
	pub fn new(size: Size, data: Vec<u8>) -> Result<Self, Error> {
		size.validate("I420")?;
		let expected = Self::len(size)?;
		if data.len() != expected {
			return Err(Error::codec(anyhow::anyhow!(
				"I420 {size} needs {expected} bytes, got {}",
				data.len()
			)));
		}
		Ok(Self {
			width: size.width,
			height: size.height,
			data,
			color: None,
		})
	}

	/// The frame resolution.
	pub fn size(&self) -> Size {
		Size::new(self.width, self.height)
	}

	/// The frame width in pixels.
	pub fn width(&self) -> u32 {
		self.width
	}

	/// The frame height in pixels.
	pub fn height(&self) -> u32 {
		self.height
	}

	/// The packed planes, Y then U then V.
	pub fn data(&self) -> &[u8] {
		&self.data
	}

	/// Consume the image and return its packed planes.
	pub fn into_data(self) -> Vec<u8> {
		self.data
	}

	/// The color space these samples are in, or `None` when the crate does not
	/// know: the pixels came out of a decoder or a camera, and the bitstream's
	/// color description did not travel with them.
	///
	/// Anything converting these samples to RGB needs an answer either way, so
	/// treat `None` as "fall back to [`Color::infer`]" rather than "does not
	/// matter". Use [`with_color`](Self::with_color) if you know better.
	pub fn color(&self) -> Option<Color> {
		self.color
	}

	/// Declare the color space of these samples, for a caller who knows it (the
	/// stream's VUI, a camera's documented output) where the crate cannot.
	pub fn with_color(mut self, color: Color) -> Self {
		self.color = Some(color);
		self
	}

	/// Tightly-packed I420 byte length for the given even dimensions.
	pub fn len(size: Size) -> Result<usize, Error> {
		size.validate("I420")?;
		let luma = size.byte_len(1, "I420")?;
		luma.checked_add(luma / 2)
			.ok_or_else(|| Error::codec(anyhow::anyhow!("I420 {size}: byte length is too large to represent")))
	}

	/// Convert packed 8-bit RGB (3 bytes per pixel, R first) to I420 in `color`.
	///
	/// The bring-your-own-pixels entry point for an image you rendered or decoded
	/// yourself: wrap the result in [`Surface::I420`] and a [`Frame`] to encode it.
	/// `stride` is the source row pitch in bytes, at least `width * 3`, so a
	/// GPU readback can keep its row padding. `rgb` must
	/// hold `stride * height` bytes, padding of the last row included. Both
	/// dimensions must be even and non-zero, so a caller rendering at an odd
	/// size (a resizable window) crops or pads to an even one first.
	///
	/// The matrix and range in `color` determine the conversion. The frame carries
	/// the full color label. If it differs from [`Color::infer`] for the encoder
	/// size, set [`Config::color`](crate::encode::Config::color) to `Some(color)`
	/// before opening the encoder or encoding fails with [`Error::ColorMismatch`].
	///
	/// [`Color::infer`] picks the matrix by
	/// resolution, as [`Surface::rgba`] does, but labels standard-definition
	/// frames with BT.601 primaries. sRGB content has BT.709 primaries at any
	/// size, so pass [`Color::BT709`] for it, or
	/// `Color { primaries: Primaries::Bt709, ..Color::infer(size) }` to keep the
	/// matrix the size suggests. The RGB values are taken as already gamma-encoded,
	/// what an 8-bit image holds, so no transfer function is applied. Each chroma
	/// sample is the average of its 2x2 block. The conversion is SIMD where the
	/// CPU supports it.
	pub fn from_rgb(rgb: &[u8], stride: u32, size: Size, color: Color) -> Result<Self, Error> {
		Self::convert(rgb, stride, 3, size, color, "RGB", |planar, range, matrix| {
			rgb_to_yuv420(planar, rgb, stride, range, matrix, YuvConversionMode::Balanced)
		})
	}

	/// Convert packed 8-bit RGBA (4 bytes per pixel, R first, alpha ignored) to
	/// I420 in `color`. `stride` is at least `width * 4`; otherwise the same as
	/// [`from_rgb`](Self::from_rgb).
	pub fn from_rgba(rgba: &[u8], stride: u32, size: Size, color: Color) -> Result<Self, Error> {
		Self::convert(rgba, stride, 4, size, color, "RGBA", |planar, range, matrix| {
			rgba_to_yuv420(planar, rgba, stride, range, matrix, YuvConversionMode::Balanced)
		})
	}

	/// Convert packed 8-bit BGRA (4 bytes per pixel, B first, alpha ignored; also
	/// BGRX) to I420 in `color`. `stride` is at least `width * 4`; otherwise the
	/// same as [`from_rgb`](Self::from_rgb).
	pub fn from_bgra(bgra: &[u8], stride: u32, size: Size, color: Color) -> Result<Self, Error> {
		Self::convert(bgra, stride, 4, size, color, "BGRA", |planar, range, matrix| {
			bgra_to_yuv420(planar, bgra, stride, range, matrix, YuvConversionMode::Balanced)
		})
	}

	/// Tightly packed RGBA in [`Color::infer`]'s space, the reference picture
	/// the backend tests compare against.
	#[cfg(test)]
	pub(crate) fn from_rgba_inferred(rgba: &[u8], size: Size) -> Result<Self, Error> {
		Self::from_rgba(rgba, size.width * 4, size, Color::infer(size))
	}

	/// Run one of the `yuv` crate's RGB to 4:2:0 conversions straight into a
	/// tightly packed buffer, labelled with the `color` it converted to.
	fn convert(
		pixels: &[u8],
		stride: u32,
		bytes_per_pixel: u32,
		size: Size,
		color: Color,
		what: &str,
		convert: impl FnOnce(&mut YuvPlanarImageMut<'_, u8>, YuvRange, YuvStandardMatrix) -> Result<(), YuvError>,
	) -> Result<Self, Error> {
		size.validate(what)?;
		// Check the stride before allocating: with a short stride the length
		// check below passes for a buffer far smaller than the picture, and the
		// output would be sized from `size` alone.
		let row = size.width.checked_mul(bytes_per_pixel);
		if row.is_none_or(|row| stride < row) {
			return Err(Error::codec(anyhow::anyhow!(
				"{what} {size} to I420: stride {stride} is smaller than a row of {bytes_per_pixel}-byte pixels"
			)));
		}
		// `yuv` accepts a last row without its padding but then skips the
		// final row pair, leaving it unconverted, so insist on whole rows.
		let needed = (stride as usize).checked_mul(size.height as usize).ok_or_else(|| {
			Error::codec(anyhow::anyhow!(
				"{what} {size} to I420: stride {stride} is too large to represent"
			))
		})?;
		if pixels.len() < needed {
			return Err(Error::codec(anyhow::anyhow!(
				"{what} {size} to I420: {} bytes, need {needed} for stride {stride}",
				pixels.len()
			)));
		}
		let (range, matrix) = color.yuv();
		let mut data = vec![0u8; Self::len(size)?];
		convert(&mut Self::planes(&mut data, size), range, matrix)
			.map_err(|e| Error::codec(anyhow::anyhow!("{what} {size} to I420: {e}")))?;
		let mut i420 = Self::new(size, data)?;
		i420.color = Some(color);
		Ok(i420)
	}

	/// Borrow a tightly packed I420 buffer as the `yuv` crate's three planes.
	/// `data` is [`I420::len`] bytes for an even `size`.
	fn planes(data: &mut [u8], size: Size) -> YuvPlanarImageMut<'_, u8> {
		let Size { width, height } = size;
		let luma = width as usize * height as usize;
		let (y, chroma) = data.split_at_mut(luma);
		let (u, v) = chroma.split_at_mut(luma / 4);
		YuvPlanarImageMut {
			y_plane: BufferStoreMut::Borrowed(y),
			y_stride: width,
			u_plane: BufferStoreMut::Borrowed(u),
			u_stride: width / 2,
			v_plane: BufferStoreMut::Borrowed(v),
			v_stride: width / 2,
			width,
			height,
		}
	}

	/// Pack strided Y/U/V planes (4:2:0, full-size luma, half-size chroma) into a
	/// tightly-packed I420 buffer. `y_stride` / `uv_stride` are the source row
	/// strides, which a decoder may pad wider than the visible width; the last row
	/// may end at its last sample. Width and height must be even (4:2:0 chroma).
	pub(crate) fn from_planes(
		y: &[u8],
		u: &[u8],
		v: &[u8],
		y_stride: usize,
		uv_stride: usize,
		size: Size,
	) -> Result<Self, Error> {
		size.validate("I420 planes")?;
		let Size { width, height } = size;
		let (w, h) = (width as usize, height as usize);
		let (cw, ch) = (w / 2, h / 2);
		if y_stride < w || uv_stride < cw {
			return Err(Error::codec(anyhow::anyhow!(
				"I420 {size}: strides {y_stride}/{uv_stride} are smaller than plane widths {w}/{cw}"
			)));
		}
		let y_need = y_stride
			.checked_mul(h - 1)
			.and_then(|len| len.checked_add(w))
			.ok_or_else(|| Error::codec(anyhow::anyhow!("I420 {size}: luma plane length overflows")))?;
		let uv_need = uv_stride
			.checked_mul(ch - 1)
			.and_then(|len| len.checked_add(cw))
			.ok_or_else(|| Error::codec(anyhow::anyhow!("I420 {size}: chroma plane length overflows")))?;
		if y.len() < y_need || u.len() < uv_need || v.len() < uv_need {
			return Err(Error::codec(anyhow::anyhow!(
				"I420 {size}: source planes are shorter than their declared strides"
			)));
		}

		let mut data = vec![0u8; Self::len(size)?];
		let (luma, chroma) = data.split_at_mut(w * h);
		let (u_dst, v_dst) = chroma.split_at_mut(cw * ch);

		for row in 0..h {
			luma[row * w..row * w + w].copy_from_slice(&y[row * y_stride..row * y_stride + w]);
		}
		for row in 0..ch {
			u_dst[row * cw..row * cw + cw].copy_from_slice(&u[row * uv_stride..row * uv_stride + cw]);
			v_dst[row * cw..row * cw + cw].copy_from_slice(&v[row * uv_stride..row * uv_stride + cw]);
		}

		Ok(Self {
			width,
			height,
			data,
			color: None,
		})
	}

	/// Decode one Motion-JPEG frame to I420 in [`Color::infer`]'s color space.
	/// Used by the Linux V4L2 and PipeWire camera paths.
	///
	/// The stream reports the negotiated size and the encoder is built from it,
	/// so a frame that decodes to another size is an error rather than a frame
	/// published as this stream's.
	#[cfg(all(target_os = "linux", feature = "capture"))]
	pub(crate) fn from_mjpeg(jpeg: &[u8], size: Size) -> Result<Self, Error> {
		use zune_jpeg::zune_core::bytestream::ZCursor;

		// zune-jpeg 0.5 reads through a seekable cursor, not a bare slice.
		let mut decoder = zune_jpeg::JpegDecoder::new(ZCursor::new(jpeg));
		let rgb = decoder
			.decode()
			.map_err(|e| Error::codec(anyhow::anyhow!("MJPEG decode: {e:?}")))?;
		let (w, h) = decoder
			.dimensions()
			.ok_or_else(|| Error::codec(anyhow::anyhow!("MJPEG frame had no dimensions")))?;
		if w as u32 != size.width || h as u32 != size.height {
			return Err(Error::codec(anyhow::anyhow!(
				"MJPEG frame is {w}x{h}, not the negotiated {size}"
			)));
		}
		let stride = size.width.checked_mul(3).ok_or_else(|| {
			Error::codec(anyhow::anyhow!(
				"MJPEG frame {size}: row stride is too large to represent"
			))
		})?;
		Self::from_rgb(&rgb, stride, size, Color::infer(size))
	}

	/// Convert packed YUYV (YUV 4:2:2, `stride` bytes per row) to I420. A chroma
	/// resample (4:2:2 -> 4:2:0), no color-space conversion. Used for the raw
	/// V4L2 and PipeWire camera capture paths (Linux).
	#[cfg(all(target_os = "linux", feature = "capture"))]
	pub(crate) fn from_yuyv(yuyv: &[u8], stride: u32, size: Size) -> Result<Self, Error> {
		use yuv::{YuvPackedImage, yuyv422_to_yuv420};

		size.validate("YUYV frame")?;
		let Size { width, height } = size;
		let mut data = vec![0u8; Self::len(size)?];
		let packed = YuvPackedImage {
			yuy: yuyv,
			yuy_stride: stride,
			width,
			height,
		};
		yuyv422_to_yuv420(&mut Self::planes(&mut data, size), &packed)
			.map_err(|e| Error::codec(anyhow::anyhow!("yuyv422_to_yuv420 failed for {width}x{height}: {e}")))?;
		// A chroma resample, not a color conversion: these samples are in
		// whatever space the camera produced, which the caller names if it can.
		Self::new(size, data)
	}

	/// Split tightly-packed NV12 (Y plane `width * height`, then interleaved UV
	/// `width/2 * height/2` pairs) into planar I420. A chroma deinterleave, no
	/// color-space conversion. Used by the Windows Media Foundation and Linux
	/// PipeWire capture paths, and by the VAAPI decoder.
	#[cfg(any(
		target_os = "windows",
		all(target_os = "linux", any(feature = "pipewire", feature = "vaapi")),
		all(target_os = "linux", feature = "nvidia", test)
	))]
	pub(crate) fn from_nv12(nv12: &[u8], size: Size) -> Result<Self, Error> {
		size.validate("NV12 frame")?;
		let Size { width, height } = size;
		let luma = size.byte_len(1, "NV12 frame")?;
		let chroma = luma / 4;
		let need = Self::len(size)?;
		if nv12.len() < need {
			return Err(Error::codec(anyhow::anyhow!(
				"NV12 buffer too small: {} < {need} for {width}x{height}",
				nv12.len()
			)));
		}

		let mut data = vec![0u8; need];
		data[..luma].copy_from_slice(&nv12[..luma]);
		let (u_dst, v_dst) = data[luma..].split_at_mut(chroma);
		deinterleave_uv(&nv12[luma..need], u_dst, v_dst);
		Ok(Self {
			width,
			height,
			data,
			color: None,
		})
	}

	/// Resize to `width` x `height` (both even) with a per-plane SIMD bilinear
	/// convolution: Y at full size, U/V at quarter size. The CPU half of
	/// [`Frame::resize`].
	pub(crate) fn resize(&self, size: Size) -> Result<Self, Error> {
		use std::cell::RefCell;

		use fast_image_resize::images::{Image, ImageRef};
		use fast_image_resize::{FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer};

		// The resizer caches its convolution state; recreating it per frame on a
		// live path would throw that away, so keep one per thread (decode/encode
		// loops are single-threaded).
		thread_local! {
			static RESIZER: RefCell<Resizer> = RefCell::new(Resizer::new());
		}

		// Bilinear convolution: proper filter support at any downscale factor,
		// the cheapest option that doesn't alias.
		let options = ResizeOptions::new().resize_alg(ResizeAlg::Convolution(FilterType::Bilinear));

		let plane = |resizer: &mut Resizer,
		             src: &[u8],
		             sw: u32,
		             sh: u32,
		             dst: &mut [u8],
		             dw: u32,
		             dh: u32|
		 -> Result<(), Error> {
			let src = ImageRef::new(sw, sh, src, PixelType::U8)
				.map_err(|e| Error::codec(anyhow::anyhow!("resize source: {e}")))?;
			let mut dst = Image::from_slice_u8(dw, dh, dst, PixelType::U8)
				.map_err(|e| Error::codec(anyhow::anyhow!("resize destination: {e}")))?;
			resizer
				.resize(&src, &mut dst, &options)
				.map_err(|e| Error::codec(anyhow::anyhow!("resize: {e}")))
		};

		let Size { width, height } = size;
		let luma = size.byte_len(1, "I420 resize")?;
		let mut data = vec![0u8; Self::len(size)?];
		let (y_dst, chroma) = data.split_at_mut(luma);
		let (u_dst, v_dst) = chroma.split_at_mut(luma / 4);

		RESIZER.with_borrow_mut(|resizer| {
			plane(resizer, self.y(), self.width, self.height, y_dst, width, height)?;
			let (sw2, sh2) = (self.width / 2, self.height / 2);
			let (dw2, dh2) = (width / 2, height / 2);
			plane(resizer, self.u(), sw2, sh2, u_dst, dw2, dh2)?;
			plane(resizer, self.v(), sw2, sh2, v_dst, dw2, dh2)
		})?;

		// Resampling moves samples around, it does not reinterpret them.
		Ok(Self {
			width,
			height,
			data,
			color: self.color,
		})
	}

	fn luma_len(&self) -> usize {
		self.width as usize * self.height as usize
	}

	fn chroma_len(&self) -> usize {
		self.luma_len() / 4
	}

	/// The Y (luma) plane, `width * height` bytes.
	pub fn y(&self) -> &[u8] {
		&self.data[..self.luma_len()]
	}

	/// The U (chroma) plane, `width/2 * height/2` bytes.
	pub fn u(&self) -> &[u8] {
		let start = self.luma_len();
		&self.data[start..start + self.chroma_len()]
	}

	/// The V (chroma) plane, `width/2 * height/2` bytes.
	pub fn v(&self) -> &[u8] {
		let start = self.luma_len() + self.chroma_len();
		&self.data[start..start + self.chroma_len()]
	}
}

/// Interleave separate U and V planes into a packed NV12 chroma plane
/// (`u[i], v[i]` -> `uv[2i], uv[2i+1]`). `uv` must be twice the length of `u`.
#[cfg(any(
	target_os = "windows",
	all(target_os = "linux", any(feature = "nvidia", feature = "v4l2"))
))]
pub(crate) fn interleave_uv(u: &[u8], v: &[u8], uv: &mut [u8]) {
	for (pair, (u, v)) in uv.as_chunks_mut::<2>().0.iter_mut().zip(u.iter().zip(v)) {
		pair[0] = *u;
		pair[1] = *v;
	}
}

/// Split a packed NV12 chroma plane into separate U and V planes, the inverse of
/// [`interleave_uv`].
#[cfg(any(
	target_os = "windows",
	all(target_os = "linux", any(feature = "pipewire", feature = "vaapi", feature = "v4l2")),
	all(target_os = "linux", feature = "nvidia", test)
))]
pub(crate) fn deinterleave_uv(uv: &[u8], u: &mut [u8], v: &mut [u8]) {
	for (pair, (u, v)) in uv.as_chunks::<2>().0.iter().zip(u.iter_mut().zip(v)) {
		*u = pair[0];
		*v = pair[1];
	}
}

/// A bounded least-recently-used cache that never evicts a value in use.
///
/// The GPU scalers want the same thing: the object that does the scaling is
/// expensive to build, cheap to reuse, and not safe to drive from two threads at
/// once, while a rendition ladder resizes on a thread per rung. So each key owns
/// a serialized value, rungs share rather than contend, and a long-lived process
/// does not retain every size it has ever seen. A Jetson keeps its pools of scaled
/// surfaces the same way.
#[cfg(any(apple, target_os = "windows", all(target_os = "linux", feature = "v4l2")))]
pub(crate) struct Cache<K, T> {
	values: std::collections::HashMap<K, std::sync::Arc<std::sync::Mutex<T>>>,
	order: std::collections::VecDeque<K>,
	capacity: usize,
}

#[cfg(any(apple, target_os = "windows", all(target_os = "linux", feature = "v4l2")))]
impl<K: Clone + Eq + std::hash::Hash, T> Cache<K, T> {
	pub(crate) fn new(capacity: usize) -> Self {
		Self {
			values: std::collections::HashMap::new(),
			order: std::collections::VecDeque::new(),
			capacity,
		}
	}

	pub(crate) fn get_or_insert_with<E>(
		&mut self,
		key: K,
		create: impl FnOnce() -> Result<T, E>,
	) -> Result<std::sync::Arc<std::sync::Mutex<T>>, E> {
		if let Some(value) = self.values.get(&key).cloned() {
			self.touch(&key);
			return Ok(value);
		}

		let value = std::sync::Arc::new(std::sync::Mutex::new(create()?));
		self.values.insert(key.clone(), std::sync::Arc::clone(&value));
		self.touch(&key);
		self.prune();
		Ok(value)
	}

	fn touch(&mut self, key: &K) {
		self.order.retain(|entry| entry != key);
		self.order.push_back(key.clone());
	}

	fn prune(&mut self) {
		let mut remaining = self.order.len();
		while self.values.len() > self.capacity && remaining > 0 {
			let key = self.order.pop_front().expect("remaining entries");
			let idle = self
				.values
				.get(&key)
				.is_some_and(|value| std::sync::Arc::strong_count(value) == 1);
			if idle {
				self.values.remove(&key);
			} else {
				self.order.push_back(key);
			}
			remaining -= 1;
		}
	}
}

#[cfg(all(test, any(apple, target_os = "windows", all(target_os = "linux", feature = "v4l2"))))]
mod cache_tests {
	use super::Cache;

	/// Every frame of a ladder scales to each rung's size in turn, the order that defeats a
	/// least-recently-used cache one entry too small.
	#[test]
	fn a_ladder_builds_each_size_once() {
		let mut cache = Cache::new(16);
		let mut built = 0;
		for _frame in 0..3 {
			for rung in 0..16 {
				let value = cache.get_or_insert_with(rung, || {
					built += 1;
					Ok::<_, ()>(())
				});
				drop(value.unwrap());
			}
		}
		assert_eq!(built, 16);
	}

	#[test]
	fn evicts_the_least_recently_used_idle_value() {
		let mut cache = Cache::new(2);

		let first = cache.get_or_insert_with((1, 1), || Ok::<_, ()>(())).unwrap();
		drop(first);
		let second = cache.get_or_insert_with((2, 2), || Ok::<_, ()>(())).unwrap();
		drop(second);

		let first = cache
			.get_or_insert_with((1, 1), || Err::<(), _>("cached value was recreated"))
			.unwrap();
		drop(first);
		let third = cache.get_or_insert_with((3, 3), || Ok::<_, ()>(())).unwrap();
		drop(third);

		assert!(cache.values.contains_key(&(1, 1)));
		assert!(!cache.values.contains_key(&(2, 2)));
		assert!(cache.values.contains_key(&(3, 3)));
		assert_eq!(cache.values.len(), 2);
	}

	#[test]
	fn defers_eviction_until_an_active_value_is_released() {
		let mut cache = Cache::new(1);
		let first = cache.get_or_insert_with((1, 1), || Ok::<_, ()>(())).unwrap();
		let second = cache.get_or_insert_with((2, 2), || Ok::<_, ()>(())).unwrap();
		assert_eq!(cache.values.len(), 2);

		drop(first);
		cache.prune();
		assert!(!cache.values.contains_key(&(1, 1)));
		assert!(cache.values.contains_key(&(2, 2)));
		assert_eq!(cache.values.len(), 1);
		drop(second);
	}

	#[test]
	fn caches_failure_markers() {
		let mut attempts = 0;
		let mut cache = Cache::new(1);
		let failed = cache
			.get_or_insert_with(1, || {
				attempts += 1;
				Ok::<_, ()>(Err::<(), _>("unsupported"))
			})
			.unwrap();
		drop(failed);
		let failed = cache
			.get_or_insert_with(1, || {
				attempts += 1;
				Ok::<_, ()>(Ok::<_, &str>(()))
			})
			.unwrap();

		assert_eq!(attempts, 1);
		assert!(failed.lock().unwrap().is_err());
	}
}

#[cfg(all(target_os = "android", feature = "mediacodec"))]
pub mod android {
	//! Android graphics surfaces: the [`HardwareBuffer`] behind
	//! `Surface::HardwareBuffer`, plus the read-back to CPU I420.

	use std::ffi::c_void;
	use std::ptr::NonNull;
	use std::sync::Arc;

	use ndk::media::image_reader::{Image, ImageReader};

	use super::I420;
	use crate::{Color, Error, Size};

	// Plane indices of an `AIMAGE_FORMAT_YUV_420_888` image. The format always
	// reports three planes in this order, whether the device laid the picture out
	// planar (I420) or semi-planar (NV12/NV21); only the pixel strides differ, and
	// `HardwareBuffer::plane` reads those rather than assuming a layout.
	const Y: i32 = 0;
	const U: i32 = 1;
	const V: i32 = 2;

	/// The `ImageReader` a decoded picture came out of.
	///
	/// A newtype rather than the `ndk` type directly so the thread-safety
	/// assertion lives in one place that the decoder and the frames outliving it
	/// both share.
	pub(crate) struct Reader(ImageReader);

	// SAFETY: frames on other threads share the reader through an `Arc`, so the
	// last one dropped deletes it wherever it is. The NDK serializes every
	// `AImageReader` entry point (acquire, delete, the listener setters) on the
	// reader's own mutex (AOSP `media/ndk/NdkImageReader.cpp`), and the `ndk`
	// wrapper's other `&self` methods (checked against `ndk` 0.9) only read fields
	// fixed at creation (size, format, window). The listeners it stores are
	// `Send`, are unreachable through `&ImageReader`, and are invoked only by the
	// reader's callback thread.
	unsafe impl Send for Reader {}
	unsafe impl Sync for Reader {}

	impl Reader {
		pub(crate) fn new(reader: ImageReader) -> Self {
			Self(reader)
		}
	}

	impl std::ops::Deref for Reader {
		type Target = ImageReader;

		fn deref(&self) -> &ImageReader {
			&self.0
		}
	}

	/// A decoded picture still in GPU memory, as an Android `AHardwareBuffer`.
	///
	/// The MediaCodec decoder renders into an `ImageReader` and hands out the
	/// images it acquires, so the picture reaches a GL or Vulkan consumer without
	/// a CPU round trip. [`buffer`](Self::buffer) is that handle; everything else
	/// goes through [`Surface::into_i420`](crate::Surface::into_i420), which reads
	/// the planes back.
	///
	/// A frame occupies a slot in the decoder's fixed-size buffer queue for as long
	/// as it lives, and the decoder stalls once the queue is empty. Draw and drop
	/// rather than holding a backlog.
	pub struct HardwareBuffer {
		/// Declared before `_reader` so it is dropped first: deleting the reader
		/// invalidates images still acquired from it.
		image: Image,
		/// The reader owns the queue each image is a slot in, so a frame outliving
		/// its decoder has to keep the reader alive too.
		_reader: Arc<Reader>,
		/// The image's own `AHardwareBuffer`, borrowed: valid while `image` is.
		buffer: NonNull<c_void>,
		pub(crate) left: u32,
		pub(crate) top: u32,
		pub(crate) width: u32,
		pub(crate) height: u32,
		/// The space the samples are in, from the stream the decoder read.
		pub(crate) color: Option<Color>,
	}

	// SAFETY: an `AImage` is an owned handle to one buffer-queue slot, so it is not
	// tied to the thread that acquired it. Every method here is a read
	// (`AImage_getPlane*`) of an image nothing else can reach: the decoder acquires
	// it and hands ownership straight out, and it is never re-acquired. The cached
	// `AHardwareBuffer*` is the image's own, only ever handed out, and valid for as
	// long as the image is. The reader alongside it is `Send + Sync` itself. `Sync`
	// is load-bearing the same way it is for the CoreVideo pixel buffer, since
	// moq-transcode fans decoded frames out as `Arc<Frame>`.
	unsafe impl Send for HardwareBuffer {}
	unsafe impl Sync for HardwareBuffer {}

	impl HardwareBuffer {
		/// Fails when the image has no hardware buffer behind it, which is what a
		/// reader created without hardware buffer usage reports.
		pub(crate) fn new(
			reader: Arc<Reader>,
			image: Image,
			left: u32,
			top: u32,
			width: u32,
			height: u32,
		) -> Result<Self, Error> {
			// The getter borrows: the handle belongs to the image and lives as long as it.
			let buffer = image
				.hardware_buffer()
				.map_err(|e| Error::codec(anyhow::anyhow!("AImage_getHardwareBuffer failed: {e}")))?;
			let buffer = NonNull::new(buffer.as_ptr())
				.expect("AImage_getHardwareBuffer never returns null")
				.cast();
			Ok(Self {
				_reader: reader,
				image,
				buffer,
				left,
				top,
				width,
				height,
				color: None,
			})
		}

		/// The visible picture's horizontal offset within the hardware buffer.
		pub fn left(&self) -> u32 {
			self.left
		}

		/// The visible picture's vertical offset within the hardware buffer.
		pub fn top(&self) -> u32 {
			self.top
		}

		/// The picture width in pixels.
		pub fn width(&self) -> u32 {
			self.width
		}

		/// The picture height in pixels.
		pub fn height(&self) -> u32 {
			self.height
		}

		/// The borrowed `AHardwareBuffer*` holding the pixels, valid while this is
		/// held, to import as a GL image (`EGL_ANDROID_image_native_buffer`) or a
		/// Vulkan one (`VK_ANDROID_external_memory_android_hardware_buffer`).
		///
		/// A raw pointer, so this crate's NDK bindings are not part of its API. Call
		/// `AHardwareBuffer_acquire` to keep the allocation past this surface, but
		/// only this surface keeps the *picture* in it: dropping it returns the slot
		/// to the decoder, which writes the next picture over the same memory. Sample
		/// the visible rectangle reported by [`left`](Self::left), [`top`](Self::top),
		/// [`width`](Self::width), and [`height`](Self::height) while you still hold
		/// the surface.
		pub fn buffer(&self) -> NonNull<c_void> {
			self.buffer
		}

		/// Read the picture back to packed I420 (the CPU path).
		///
		/// A layout change, not a color conversion, so the samples keep whatever
		/// space they arrived in. The device chooses the layout and the strides, and
		/// both are read off the image rather than assumed, so a planar device and a
		/// semi-planar one produce the same bytes here.
		pub(crate) fn download_i420(&self) -> Result<I420, Error> {
			let (w, h) = (self.width as usize, self.height as usize);
			let (cw, ch) = (w / 2, h / 2);

			let mut data = vec![0u8; I420::len(Size::new(self.width, self.height))?];
			let (luma, chroma) = data.split_at_mut(w * h);
			let (u_dst, v_dst) = chroma.split_at_mut(cw * ch);

			self.plane(Y)?
				.gather(luma, self.left as usize, self.top as usize, w, h)?;
			self.plane(U)?
				.gather(u_dst, self.left as usize / 2, self.top as usize / 2, cw, ch)?;
			self.plane(V)?
				.gather(v_dst, self.left as usize / 2, self.top as usize / 2, cw, ch)?;

			Ok(I420 {
				width: self.width,
				height: self.height,
				data,
				color: self.color,
			})
		}

		/// One plane's bytes and the two strides needed to walk them.
		fn plane(&self, index: i32) -> Result<Plane<'_>, Error> {
			let fail = |what: &str, e: ndk::media_error::MediaError| {
				Error::codec(anyhow::anyhow!("AImage_getPlane{what} failed for plane {index}: {e}"))
			};
			Ok(Plane {
				data: self.image.plane_data(index).map_err(|e| fail("Data", e))?,
				row: self.image.plane_row_stride(index).map_err(|e| fail("RowStride", e))? as usize,
				pixel: self
					.image
					.plane_pixel_stride(index)
					.map_err(|e| fail("PixelStride", e))? as usize,
			})
		}
	}

	/// A borrowed image plane: its bytes, its row pitch, and the gap between
	/// horizontally adjacent samples (2 where the device interleaved U and V).
	struct Plane<'a> {
		data: &'a [u8],
		row: usize,
		pixel: usize,
	}

	impl Plane<'_> {
		/// Copy a `width` x `height` sample window into `dst`, tightly packed.
		///
		/// # Errors
		///
		/// Fails when the plane is shorter than its own strides say it should be,
		/// rather than reading past the mapping.
		fn gather(&self, dst: &mut [u8], left: usize, top: usize, width: usize, height: usize) -> Result<(), Error> {
			let (Some(rows), Some(cols)) = (height.checked_sub(1), width.checked_sub(1)) else {
				return Ok(());
			};
			let needed = top
				.checked_add(rows)
				.and_then(|row| row.checked_mul(self.row))
				.and_then(|offset| {
					left.checked_add(cols)
						.and_then(|col| col.checked_mul(self.pixel))
						.and_then(|col| offset.checked_add(col))
				})
				.and_then(|offset| offset.checked_add(1))
				.ok_or_else(|| Error::codec(anyhow::anyhow!("image plane strides overflow the address space")))?;
			if self.data.len() < needed {
				return Err(Error::codec(anyhow::anyhow!(
					"image plane is {} bytes, needs {needed} for {width}x{height} at ({left}, {top}), row stride {}, and pixel stride {}",
					self.data.len(),
					self.row,
					self.pixel
				)));
			}

			for (row, out) in dst.chunks_exact_mut(width).enumerate().take(height) {
				let offset = (top + row) * self.row + left * self.pixel;
				let src = &self.data[offset..];
				if self.pixel == 1 {
					out.copy_from_slice(&src[..width]);
				} else {
					for (col, sample) in out.iter_mut().enumerate() {
						*sample = src[col * self.pixel];
					}
				}
			}
			Ok(())
		}
	}

	#[cfg(test)]
	mod tests {
		use super::*;

		#[test]
		fn plane_gather_applies_the_crop_origin() {
			let data: Vec<u8> = (0..24).collect();
			let plane = Plane {
				data: &data,
				row: 6,
				pixel: 2,
			};
			let mut out = [0; 4];
			plane.gather(&mut out, 1, 1, 2, 2).unwrap();
			assert_eq!(out, [8, 10, 14, 16]);
		}
	}
}

#[cfg(apple)]
pub mod apple {
	//! CoreVideo surfaces on macOS and iOS: the [`PixelBuffer`] behind
	//! `Surface::PixelBuffer`, GPU resize, and download/upload between it and CPU
	//! I420.

	use std::ffi::c_void;
	use std::ptr;
	use std::ptr::NonNull;
	use std::sync::{LazyLock, Mutex};

	use objc2_core_foundation::{CFDictionary, CFNumber, CFNumberType, CFRetained, CFString};
	use objc2_core_video::{
		CVPixelBuffer, CVPixelBufferCreate, CVPixelBufferGetBaseAddressOfPlane, CVPixelBufferGetBytesPerRowOfPlane,
		CVPixelBufferGetHeightOfPlane, CVPixelBufferGetPixelFormatType, CVPixelBufferGetPlaneCount,
		CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags, CVPixelBufferPool, CVPixelBufferUnlockBaseAddress,
		kCVImageBufferYCbCrMatrix_ITU_R_601_4, kCVImageBufferYCbCrMatrix_ITU_R_709_2, kCVImageBufferYCbCrMatrixKey,
		kCVPixelBufferHeightKey, kCVPixelBufferIOSurfacePropertiesKey, kCVPixelBufferPixelFormatTypeKey,
		kCVPixelBufferWidthKey, kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
		kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange, kCVPixelFormatType_420YpCbCr8Planar,
	};
	use objc2_video_toolbox::VTPixelTransferSession;

	use super::{Cache, I420};
	use crate::{Color, Error, Size};

	/// Read-only lock flag (`kCVPixelBufferLock_ReadOnly`).
	const LOCK_READ_ONLY: CVPixelBufferLockFlags = CVPixelBufferLockFlags(1);

	/// Enough reusable scalers for a large rendition ladder without retaining
	/// every resolution a long-lived process has ever seen.
	const SCALER_CACHE_CAPACITY: usize = 16;

	/// Transfer sessions and destination pools are reusable, but VideoToolbox does
	/// not promise concurrent access to a session. Each cached output size gets
	/// its own serialized scaler so independent ladder rungs do not contend.
	type ScalerCache = Mutex<Cache<(u32, u32), Scaler>>;
	static SCALERS: LazyLock<ScalerCache> = LazyLock::new(|| Mutex::new(Cache::new(SCALER_CACHE_CAPACITY)));

	/// A captured GPU surface. Cloning is a cheap retain (no pixel copy), which
	/// is what keeps the capture -> encode path zero-copy.
	pub struct PixelBuffer {
		pub(crate) buffer: CFRetained<CVPixelBuffer>,
		pub(crate) width: u32,
		pub(crate) height: u32,
		/// The space the decoder read from the stream's VUI, which names the
		/// primaries and transfer the matrix attachment leaves out.
		pub(crate) color: Option<Color>,
	}

	// SAFETY: CVPixelBuffer is a reference-counted CoreFoundation wrapper around
	// an IOSurface. Retain/release are thread-safe, every &self access is a
	// plain field read or a read-only CVPixelBufferLockBaseAddress, and no code
	// path write-locks a shared surface, so the handle can move between threads
	// (capture delegate -> encode loop, decode callback -> consumer) and be
	// shared by reference. objc2 leaves CoreVideo types !Send/!Sync out of
	// conservatism. Sync is load-bearing: the VideoToolbox decoder hands these
	// out as decoded frames, and moq-transcode shares them as Arc<Frame>
	// across its rung fanout.
	unsafe impl Send for PixelBuffer {}
	unsafe impl Sync for PixelBuffer {}

	impl PixelBuffer {
		/// The borrowed `CVPixelBufferRef`, to hand to Metal or another CoreVideo
		/// consumer, valid while this is held. Borrowing keeps it on the GPU.
		///
		/// A raw pointer, so this crate's CoreVideo bindings are not part of its API.
		pub fn buffer(&self) -> NonNull<c_void> {
			NonNull::from(&*self.buffer).cast()
		}

		/// The buffer width in pixels.
		pub fn width(&self) -> u32 {
			self.width
		}

		/// The buffer height in pixels.
		pub fn height(&self) -> u32 {
			self.height
		}

		pub(crate) fn new(buffer: CFRetained<CVPixelBuffer>, width: u32, height: u32) -> Self {
			Self {
				buffer,
				width,
				height,
				color: None,
			}
		}

		/// Scale into an NV12 buffer owned by the destination-size pool.
		pub(crate) fn resize(&self, width: u32, height: u32) -> Result<Self, Error> {
			let scaler = {
				let mut scalers = SCALERS
					.lock()
					.map_err(|_| Error::codec(anyhow::anyhow!("pixel-transfer scaler cache lock poisoned")))?;
				scalers.get_or_insert_with((width, height), || Scaler::new(width, height))?
			};

			let result = scaler
				.lock()
				.map_err(|_| Error::codec(anyhow::anyhow!("pixel-transfer scaler lock poisoned")))?
				.resize(self);
			drop(scaler);
			if let Ok(mut scalers) = SCALERS.lock() {
				scalers.prune();
			}
			result
		}

		/// The color space this buffer's matrix attachment names, falling back to
		/// [`Color::infer`] when it carries none.
		///
		/// VideoToolbox copies the matrix out of the stream's VUI onto every decoded
		/// buffer, so this is the source's own answer wherever the source gave one.
		/// The range is not in this attachment; the caller pairs it with the one the
		/// pixel format names.
		fn matrix(&self) -> Color {
			let inferred = Color::infer(Size::new(self.width, self.height));
			// SAFETY: a null attachment mode is documented as "don't report it".
			let Some(value) = (unsafe { self.buffer.attachment(kCVImageBufferYCbCrMatrixKey, ptr::null_mut()) }) else {
				return inferred;
			};
			let Some(name) = value.downcast_ref::<CFString>() else {
				return inferred;
			};

			// Compare against the constants rather than the string literals: these
			// are CFString identities Apple owns, not values we should spell out.
			if name == unsafe { kCVImageBufferYCbCrMatrix_ITU_R_709_2 } {
				Color::BT709
			} else if name == unsafe { kCVImageBufferYCbCrMatrix_ITU_R_601_4 } {
				Color::BT601
			} else {
				// BT.2020 and the P3 matrices land here. A decoded buffer carries the
				// decoder's label instead, so only an unlabelled one guesses.
				inferred
			}
		}

		/// The color space these samples are in: the decoder's label, or else the
		/// matrix from the buffer's attachment, paired with the range its pixel
		/// format names (VideoToolbox converts to the format it was asked for).
		/// `None` for a format that names no range.
		pub(crate) fn color(&self) -> Option<Color> {
			let format = CVPixelBufferGetPixelFormatType(&self.buffer);
			let range = if format == kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange {
				crate::color::Range::Limited
			} else if format == kCVPixelFormatType_420YpCbCr8BiPlanarFullRange {
				crate::color::Range::Full
			} else {
				return None;
			};
			Some(self.color.unwrap_or_else(|| self.matrix()).with_range(range))
		}

		/// Download an NV12 surface to packed I420 (the CPU encode path).
		///
		/// A deinterleave, not a color conversion, so the samples keep whatever
		/// space they arrived in. The pixel format names the range and the buffer's
		/// matrix attachment names the matrix, so a decoded frame reports the space
		/// its own bitstream declared rather than one guessed from its size.
		pub(crate) fn download_i420(&self) -> Result<I420, Error> {
			let format = CVPixelBufferGetPixelFormatType(&self.buffer);
			if format != kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
				&& format != kCVPixelFormatType_420YpCbCr8BiPlanarFullRange
			{
				return Err(Error::codec(anyhow::anyhow!(
					"cannot download pixel format {format:#x}; expected NV12"
				)));
			}

			let color = self.color();

			let (w, h) = (self.width as usize, self.height as usize);
			let (cw, ch) = (w / 2, h / 2);

			let locked = Locked::new(&self.buffer, LOCK_READ_ONLY)?;

			let mut data = vec![0u8; I420::len(Size::new(self.width, self.height))?];
			let (luma, chroma) = data.split_at_mut(w * h);
			let (u_plane, v_plane) = chroma.split_at_mut(cw * ch);

			// Plane 0: Y, copied row by row honoring stride.
			let (y_base, y_stride) = locked.plane(0, w, h)?;
			for row in 0..h {
				unsafe {
					ptr::copy_nonoverlapping(y_base.add(row * y_stride), luma[row * w..].as_mut_ptr(), w);
				}
			}

			// Plane 1: interleaved UV -> split into U and V.
			let (uv_base, uv_stride) = locked.plane(1, cw * 2, ch)?;
			for row in 0..ch {
				let src = unsafe { uv_base.add(row * uv_stride) };
				for col in 0..cw {
					unsafe {
						u_plane[row * cw + col] = *src.add(col * 2);
						v_plane[row * cw + col] = *src.add(col * 2 + 1);
					}
				}
			}

			Ok(I420 {
				width: self.width,
				height: self.height,
				data,
				color,
			})
		}
	}

	/// One VideoToolbox transfer session and destination pool for an output size.
	struct Scaler {
		session: CFRetained<VTPixelTransferSession>,
		pool: CFRetained<CVPixelBufferPool>,
		width: u32,
		height: u32,
	}

	// SAFETY: the cache only exposes a Scaler behind its per-size Mutex, so the
	// transfer session and pool are used and released serially even when resize
	// calls arrive on different executor threads.
	unsafe impl Send for Scaler {}

	impl Scaler {
		fn new(width: u32, height: u32) -> Result<Self, Error> {
			let mut session_ptr: *mut VTPixelTransferSession = std::ptr::null_mut();
			let status = unsafe {
				VTPixelTransferSession::create(None, NonNull::new(&mut session_ptr).expect("stack pointer is non-null"))
			};
			let session = NonNull::new(session_ptr)
				.filter(|_| status == 0)
				.map(|ptr| unsafe { CFRetained::from_raw(ptr) })
				.ok_or_else(|| Error::codec(anyhow::anyhow!("VTPixelTransferSessionCreate failed: {status}")))?;

			let attributes = pool_attributes(width, height)?;
			let mut pool_ptr: *mut CVPixelBufferPool = std::ptr::null_mut();
			let status = unsafe {
				CVPixelBufferPool::create(
					None,
					None,
					Some(&attributes),
					NonNull::new(&mut pool_ptr).expect("stack pointer is non-null"),
				)
			};
			let pool = NonNull::new(pool_ptr)
				.filter(|_| status == 0)
				.map(|ptr| unsafe { CFRetained::from_raw(ptr) })
				.ok_or_else(|| Error::codec(anyhow::anyhow!("CVPixelBufferPoolCreate failed: {status}")))?;

			Ok(Self {
				session,
				pool,
				width,
				height,
			})
		}

		fn resize(&mut self, source: &PixelBuffer) -> Result<PixelBuffer, Error> {
			let mut output_ptr: *mut CVPixelBuffer = std::ptr::null_mut();
			let status = unsafe {
				CVPixelBufferPool::create_pixel_buffer(
					None,
					&self.pool,
					NonNull::new(&mut output_ptr).expect("stack pointer is non-null"),
				)
			};
			let output = NonNull::new(output_ptr)
				.filter(|_| status == 0)
				.map(|ptr| unsafe { CFRetained::from_raw(ptr) })
				.ok_or_else(|| Error::codec(anyhow::anyhow!("CVPixelBufferPoolCreatePixelBuffer failed: {status}")))?;

			let status = unsafe { self.session.transfer_image(&source.buffer, &output) };
			if status != 0 {
				return Err(Error::codec(anyhow::anyhow!(
					"VTPixelTransferSessionTransferImage failed: {status}"
				)));
			}

			Ok(PixelBuffer::new(output, self.width, self.height))
		}
	}

	/// Build a reusable NV12 IOSurface pool for one output size.
	fn pool_attributes(width: u32, height: u32) -> Result<CFRetained<CFDictionary>, Error> {
		let width =
			i32::try_from(width).map_err(|_| Error::codec(anyhow::anyhow!("pixel-buffer width is too large")))?;
		let height =
			i32::try_from(height).map_err(|_| Error::codec(anyhow::anyhow!("pixel-buffer height is too large")))?;
		let format = kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange as i32;

		let width = cf_number(width)?;
		let height = cf_number(height)?;
		let format = cf_number(format)?;
		let iosurface = unsafe {
			CFDictionary::new(
				None,
				std::ptr::null_mut(),
				std::ptr::null_mut(),
				0,
				&objc2_core_foundation::kCFTypeDictionaryKeyCallBacks,
				&objc2_core_foundation::kCFTypeDictionaryValueCallBacks,
			)
		}
		.ok_or_else(|| Error::codec(anyhow::anyhow!("failed to build IOSurface attributes dictionary")))?;

		let mut keys = [
			(unsafe { kCVPixelBufferPixelFormatTypeKey } as *const CFString).cast::<c_void>(),
			(unsafe { kCVPixelBufferWidthKey } as *const CFString).cast::<c_void>(),
			(unsafe { kCVPixelBufferHeightKey } as *const CFString).cast::<c_void>(),
			(unsafe { kCVPixelBufferIOSurfacePropertiesKey } as *const CFString).cast::<c_void>(),
		];
		let mut values = [
			(format.as_ref() as *const CFNumber).cast::<c_void>(),
			(width.as_ref() as *const CFNumber).cast::<c_void>(),
			(height.as_ref() as *const CFNumber).cast::<c_void>(),
			(iosurface.as_ref() as *const CFDictionary).cast::<c_void>(),
		];
		unsafe {
			CFDictionary::new(
				None,
				keys.as_mut_ptr(),
				values.as_mut_ptr(),
				4,
				&objc2_core_foundation::kCFTypeDictionaryKeyCallBacks,
				&objc2_core_foundation::kCFTypeDictionaryValueCallBacks,
			)
		}
		.ok_or_else(|| {
			Error::codec(anyhow::anyhow!(
				"failed to build pixel-buffer pool attributes dictionary"
			))
		})
	}

	fn cf_number(value: i32) -> Result<CFRetained<CFNumber>, Error> {
		unsafe { CFNumber::new(None, CFNumberType::SInt32Type, (&value as *const i32).cast::<c_void>()) }
			.ok_or_else(|| Error::codec(anyhow::anyhow!("failed to build CFNumber")))
	}

	/// A pixel buffer with its base address locked, unlocked on drop so no early
	/// return leaks the lock.
	struct Locked<'a> {
		buffer: &'a CVPixelBuffer,
		flags: CVPixelBufferLockFlags,
	}

	impl<'a> Locked<'a> {
		fn new(buffer: &'a CVPixelBuffer, flags: CVPixelBufferLockFlags) -> Result<Self, Error> {
			let status = unsafe { CVPixelBufferLockBaseAddress(buffer, flags) };
			if status != 0 {
				return Err(Error::codec(anyhow::anyhow!(
					"CVPixelBufferLockBaseAddress failed: {status}"
				)));
			}
			Ok(Self { buffer, flags })
		}

		/// Plane `index`'s base address and row stride, checked to hold `rows`
		/// rows of `row_bytes` each, so copying that much stays inside it.
		fn plane(&self, index: usize, row_bytes: usize, rows: usize) -> Result<(*mut u8, usize), Error> {
			let planes = CVPixelBufferGetPlaneCount(self.buffer);
			if index >= planes {
				return Err(Error::codec(anyhow::anyhow!(
					"pixel buffer has {planes} planes, not plane {index}"
				)));
			}
			let base = CVPixelBufferGetBaseAddressOfPlane(self.buffer, index).cast::<u8>();
			let stride = CVPixelBufferGetBytesPerRowOfPlane(self.buffer, index);
			let height = CVPixelBufferGetHeightOfPlane(self.buffer, index);
			if base.is_null() {
				return Err(Error::codec(anyhow::anyhow!(
					"pixel buffer plane {index} has no base address"
				)));
			}
			if stride < row_bytes || height < rows {
				return Err(Error::codec(anyhow::anyhow!(
					"pixel buffer plane {index} is {stride} bytes by {height} rows, too small for {row_bytes} by {rows}"
				)));
			}
			Ok((base, stride))
		}
	}

	impl Drop for Locked<'_> {
		fn drop(&mut self) {
			unsafe { CVPixelBufferUnlockBaseAddress(self.buffer, self.flags) };
		}
	}

	/// Upload a packed I420 test picture as NV12, including CoreVideo row
	/// padding, so a test starts from the decoder's surface format rather than
	/// the planar layout [`upload_i420`] produces.
	#[cfg(test)]
	pub(crate) fn nv12_surface(frame: &I420) -> PixelBuffer {
		use std::ptr::{self, NonNull};

		use objc2_core_foundation::CFRetained;
		use objc2_core_video::{
			CVPixelBuffer, CVPixelBufferCreate, CVPixelBufferGetBaseAddressOfPlane, CVPixelBufferGetBytesPerRowOfPlane,
			CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress,
			kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
		};

		let mut raw: *mut CVPixelBuffer = ptr::null_mut();
		let status = unsafe {
			CVPixelBufferCreate(
				None,
				frame.width as usize,
				frame.height as usize,
				kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
				None,
				NonNull::new(&mut raw).expect("stack pointer is non-null"),
			)
		};
		assert_eq!(status, 0, "CVPixelBufferCreate failed");
		let buffer = unsafe { CFRetained::from_raw(NonNull::new(raw).expect("CoreVideo returned a buffer")) };

		let flags = CVPixelBufferLockFlags(0);
		assert_eq!(unsafe { CVPixelBufferLockBaseAddress(&buffer, flags) }, 0);
		let width = frame.width as usize;
		let height = frame.height as usize;
		let y_base = CVPixelBufferGetBaseAddressOfPlane(&buffer, 0) as *mut u8;
		let y_stride = CVPixelBufferGetBytesPerRowOfPlane(&buffer, 0);
		for row in 0..height {
			unsafe {
				ptr::copy_nonoverlapping(frame.y()[row * width..].as_ptr(), y_base.add(row * y_stride), width);
			}
		}

		let (chroma_width, chroma_height) = (width / 2, height / 2);
		let uv_base = CVPixelBufferGetBaseAddressOfPlane(&buffer, 1) as *mut u8;
		let uv_stride = CVPixelBufferGetBytesPerRowOfPlane(&buffer, 1);
		for row in 0..chroma_height {
			let output = unsafe { uv_base.add(row * uv_stride) };
			for col in 0..chroma_width {
				unsafe {
					*output.add(col * 2) = frame.u()[row * chroma_width + col];
					*output.add(col * 2 + 1) = frame.v()[row * chroma_width + col];
				}
			}
		}
		unsafe { CVPixelBufferUnlockBaseAddress(&buffer, flags) };

		PixelBuffer::new(buffer, frame.width, frame.height)
	}

	/// Allocate a planar I420 `CVPixelBuffer` and copy the frame into it: the
	/// upload half of [`Surface::into_i420`], for when the pixels are on the
	/// CPU but a CoreVideo consumer (the VideoToolbox encoder, a renderer) needs a
	/// buffer. Note the format is planar I420, not the NV12 a hardware decode
	/// hands back, so callers query `CVPixelBufferGetPixelFormatType`.
	pub(crate) fn upload_i420(frame: &I420) -> Result<CFRetained<CVPixelBuffer>, Error> {
		let (w, h) = (frame.width as usize, frame.height as usize);
		let (cw, ch) = (w / 2, h / 2);

		let mut ptr: *mut CVPixelBuffer = std::ptr::null_mut();
		let status = unsafe {
			CVPixelBufferCreate(
				None,
				w,
				h,
				kCVPixelFormatType_420YpCbCr8Planar,
				None,
				NonNull::new(&mut ptr).unwrap(),
			)
		};
		let buffer = NonNull::new(ptr)
			.filter(|_| status == 0)
			.map(|p| unsafe { CFRetained::from_raw(p) })
			.ok_or_else(|| Error::codec(anyhow::anyhow!("CVPixelBufferCreate failed: {status}")))?;

		{
			let locked = Locked::new(&buffer, CVPixelBufferLockFlags(0))?;
			copy_plane(&locked, 0, frame.y(), w, h)?;
			copy_plane(&locked, 1, frame.u(), cw, ch)?;
			copy_plane(&locked, 2, frame.v(), cw, ch)?;
		}
		Ok(buffer)
	}

	/// Copy a tightly-packed source plane into a pixel-buffer plane, honoring its
	/// (possibly padded) row stride.
	fn copy_plane(locked: &Locked, plane: usize, src: &[u8], row_bytes: usize, rows: usize) -> Result<(), Error> {
		let (base, stride) = locked.plane(plane, row_bytes, rows)?;
		for y in 0..rows {
			let row = &src[y * row_bytes..(y + 1) * row_bytes];
			// SAFETY: `plane` checked the plane holds `rows` rows of `row_bytes`.
			unsafe { std::ptr::copy_nonoverlapping(row.as_ptr(), base.add(y * stride), row_bytes) };
		}
		Ok(())
	}
}

#[cfg(target_os = "linux")]
#[path = "frame/vulkan.rs"]
pub mod vulkan;

#[cfg(all(target_os = "linux", feature = "nvidia"))]
#[path = "frame/cuda_vulkan.rs"]
mod cuda_vulkan;

#[cfg(all(target_os = "linux", feature = "nvidia"))]
#[path = "frame/cuda.rs"]
pub mod cuda;

#[cfg(all(target_os = "linux", feature = "vaapi"))]
#[path = "frame/vaapi.rs"]
pub(crate) mod vaapi;

// Compiled for every test build so its policy tests run without a GPU.
#[cfg(any(test, all(target_os = "linux", feature = "nvidia")))]
#[path = "frame/pool.rs"]
mod pool;

#[cfg(target_os = "windows")]
pub mod d3d11 {
	//! Windows Direct3D11 surfaces: the NV12 [`Texture`] behind
	//! `Surface::Texture`, shared by Media Foundation capture, decode, and encode.

	use std::ffi::c_void;
	use std::ptr;
	use std::ptr::NonNull;
	use std::sync::{LazyLock, Mutex};

	use windows::Win32::Foundation::{HMODULE, RECT};
	use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_UNKNOWN};
	use windows::Win32::Graphics::Direct3D10::ID3D10Multithread;
	use windows::Win32::Graphics::Direct3D11::{
		D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_BIND_VIDEO_ENCODER, D3D11_BOX,
		D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
		D3D11_FORMAT_SUPPORT, D3D11_FORMAT_SUPPORT_RENDER_TARGET, D3D11_FORMAT_SUPPORT_SHADER_SAMPLE,
		D3D11_FORMAT_SUPPORT_VIDEO_ENCODER, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION,
		D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING,
		D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_COLOR_SPACE, D3D11_VIDEO_PROCESSOR_CONTENT_DESC,
		D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_INPUT, D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_OUTPUT,
		D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0,
		D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_STREAM,
		D3D11_VIDEO_USAGE_PLAYBACK_NORMAL, D3D11_VPIV_DIMENSION_TEXTURE2D, D3D11_VPOV_DIMENSION_TEXTURE2D,
		D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, ID3D11VideoContext, ID3D11VideoDevice,
		ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator, ID3D11VideoProcessorInputView,
		ID3D11VideoProcessorOutputView,
	};
	use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_RATIONAL, DXGI_SAMPLE_DESC};
	use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12};
	use windows::Win32::Graphics::Dxgi::IDXGIAdapter;
	use windows::Win32::Media::MediaFoundation::{IMFDXGIBuffer, IMFSample};
	use windows::core::Interface;

	use super::processor::Plan;
	use super::{Cache, I420};
	use crate::{Color, Error, Size};

	fn err(ctx: &str, e: windows::core::Error) -> Error {
		Error::codec(anyhow::anyhow!("{ctx}: {e}"))
	}

	/// Create a hardware Direct3D11 device on `adapter`, or the default one,
	/// multithread-protected (Media Foundation's internal threads or WGC and our
	/// capture thread both touch it). The shared low-level constructor behind the
	/// Media Foundation device manager, Windows.Graphics.Capture, and the render
	/// export.
	pub(crate) fn create_device(adapter: Option<&IDXGIAdapter>) -> Result<ID3D11Device, Error> {
		// A named adapter picks the driver itself.
		let driver = match adapter {
			Some(_) => D3D_DRIVER_TYPE_UNKNOWN,
			None => D3D_DRIVER_TYPE_HARDWARE,
		};
		let mut device: Option<ID3D11Device> = None;
		unsafe {
			D3D11CreateDevice(
				adapter,
				driver,
				HMODULE::default(),
				D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
				None,
				D3D11_SDK_VERSION,
				Some(&mut device),
				None,
				None,
			)
			.map_err(|e| err("D3D11CreateDevice", e))?;
		}
		let device = device.ok_or_else(|| Error::codec(anyhow::anyhow!("D3D11CreateDevice returned null")))?;

		let multithread = device
			.cast::<ID3D10Multithread>()
			.map_err(|e| err("query ID3D10Multithread", e))?;
		unsafe {
			let _ = multithread.SetMultithreadProtected(true);
		}
		Ok(device)
	}

	/// A GPU texture (NV12) on its producer's Direct3D11 device: a Media Foundation
	/// source reader, DXVA decoder, or Windows.Graphics.Capture session. Holds
	/// that device so the download fallback and the hardware encoder run on the
	/// device that owns the texture. Cloning the COM handles is a cheap `AddRef`,
	/// which is what keeps capture -> encode and decode -> encode zero-copy.
	pub struct Texture {
		pub(crate) device: ID3D11Device,
		pub(crate) texture: ID3D11Texture2D,
		pub(crate) width: u32,
		pub(crate) height: u32,
		pub(crate) color: Option<Color>,
	}

	impl Texture {
		/// Blit the `width` x `height` picture out of a Media Foundation sample into
		/// a texture we own, staying on `device` and on the GPU.
		///
		/// The exit from a Media Foundation pool, which a frame cannot simply be
		/// handed out of. Both producers here allocate their output from a pool and
		/// recycle a slot the moment its sample is released, so a texture handle
		/// alone is not ownership: the next picture is written over a frame a
		/// consumer is still holding. Keeping the sample instead is worse, because a
		/// decoder's pool is short (8 slices on the hardware this was written
		/// against) and it has no error to report when it runs dry: the MFT blocks
		/// inside `ProcessInput` waiting for a picture buffer a consumer is holding.
		/// A decoder's slices are bound `D3D11_BIND_DECODER` and nothing else, on
		/// top of that, so no shader can sample one and no encoder can read it.
		///
		/// One GPU-to-GPU copy buys a frame that outlives its producer, holds
		/// nothing back, and can be bound. It also crops the coded size (a decoder
		/// allocates in whole macroblocks) to the display size, so the result is
		/// exactly the picture. `width` and `height` are that display size, which
		/// the texture itself does not know.
		///
		/// Errors if the sample is system-memory backed, which is the caller's cue
		/// to take its CPU path.
		pub(crate) fn copy_from_sample(
			device: &ID3D11Device,
			sample: &IMFSample,
			width: u32,
			height: u32,
		) -> Result<Self, Error> {
			let (source, subresource) = resolve(sample)?;

			// One plain slice in the producer's own format.
			let mut desc = D3D11_TEXTURE2D_DESC::default();
			unsafe { source.GetDesc(&mut desc) };
			let texture = alloc(device, width, height, desc.Format)?;

			// Every edge has to be even for 4:2:0 chroma; the decoder's frame size is
			// validated even before it reaches here.
			let region = D3D11_BOX {
				left: 0,
				top: 0,
				front: 0,
				right: width,
				bottom: height,
				back: 1,
			};
			let context = unsafe { device.GetImmediateContext() }.map_err(|e| err("GetImmediateContext", e))?;
			unsafe {
				context.CopySubresourceRegion(&texture, 0, 0, 0, 0, &source, subresource, Some(&region));
			}

			Ok(Self {
				device: device.clone(),
				texture,
				width,
				height,
				color: None,
			})
		}

		/// Converts a BGRA surface someone else recycles (a WGC frame, an exported
		/// render target) to an owned, even-sized NV12 texture.
		///
		/// With `scaled` set, the texture has that size instead, so that a
		/// capture that wants a small picture of a large screen never converts
		/// it at full size. The conversion scales each axis by at most a half,
		/// and the NV12 scaler does the rest, on both axes or not at all
		/// ([`Plan::capture_stage`]). A driver
		/// that refuses the NV12 pass gets one conversion straight to `scaled`.
		/// Either way the frame has the color [`Color::infer`] gives its output
		/// size.
		#[cfg(any(feature = "capture", feature = "render"))]
		pub(crate) fn capture(
			device: &ID3D11Device,
			source: &ID3D11Texture2D,
			size: Size,
			scaled: Option<Size>,
		) -> Result<Self, Error> {
			// Validates the size the caller asked for, and evens it.
			let direct = Plan::capture(size, scaled)?;
			let target = direct.target;
			// The color of the output size, not of the stage, so that a source
			// does not change its color when its size crosses a halving.
			let color = Color::infer(target);
			let stage = Plan::capture_stage(direct.picture, target);
			if stage == target {
				return Self::convert(device, source, size, direct, color);
			}
			// A driver that refused the NV12 pass refuses it again, so skip the
			// stage it would throw away. A transient failure is not remembered,
			// so the next frame tries both passes again.
			if refused(device, Plan::resize(stage, target, Some(color))?) {
				return Self::convert(device, source, size, direct, color);
			}
			let plan = Plan::capture(size, Some(stage))?.with_color(color)?;
			match Self::convert(device, source, size, plan, color)?.resize(target.width, target.height) {
				Ok(scaled) => Ok(scaled),
				// E.g. no video-processor input view over NV12. One BGRA pass
				// can alias where the two passes would not, but it keeps the
				// capture running, as `Surface::resize` does.
				Err(err) => {
					static WARN_ONCE: std::sync::Once = std::sync::Once::new();
					WARN_ONCE.call_once(|| tracing::warn!(%err, "NV12 scale failed; converting in one pass"));
					Self::convert(device, source, size, direct, color)
				}
			}
		}

		/// Converts `source` to NV12 in one video-processor pass, as `plan` says,
		/// into `color`, which `plan` converts to.
		#[cfg(any(feature = "capture", feature = "render"))]
		fn convert(
			device: &ID3D11Device,
			source: &ID3D11Texture2D,
			size: Size,
			plan: Plan,
			color: Color,
		) -> Result<Self, Error> {
			let mut desc = D3D11_TEXTURE2D_DESC::default();
			unsafe { source.GetDesc(&mut desc) };
			if desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM || desc.Width < size.width || desc.Height < size.height {
				return Err(Error::codec(anyhow::anyhow!(
					"invalid WGC BGRA surface geometry or format"
				)));
			}
			Ok(Self {
				device: device.clone(),
				texture: process(device, source, plan)?,
				width: plan.target.width,
				height: plan.target.height,
				color: Some(color),
			})
		}

		/// The Direct3D11 texture holding the pixels. Borrowing keeps them on the
		/// GPU.
		///
		/// NV12, one slice, exactly [`width`](Self::width) x
		/// [`height`](Self::height), and bound for everything the driver supports
		/// for the format: sampling in a shader, drawing into, and the hardware
		/// encoder. This crate allocated it, so none of that is the producer's
		/// choice leaking through.
		///
		/// The borrowed `ID3D11Texture2D*`, valid while this is held: a raw pointer, so
		/// this crate's Windows bindings are not part of its API.
		pub fn texture(&self) -> NonNull<c_void> {
			NonNull::new(self.texture.as_raw()).expect("a COM interface is never null")
		}

		/// The Direct3D11 device the texture belongs to, as a borrowed `ID3D11Device*`
		/// valid while this is held. Anything reading the texture has to run on this device.
		pub fn device(&self) -> NonNull<c_void> {
			NonNull::new(self.device.as_raw()).expect("a COM interface is never null")
		}

		/// The frame width in pixels.
		pub fn width(&self) -> u32 {
			self.width
		}

		/// The frame height in pixels.
		pub fn height(&self) -> u32 {
			self.height
		}

		/// Copy the NV12 texture to a CPU-readable staging texture and
		/// deinterleave it into packed I420 (the CPU encode path, when the encoder
		/// can't consume the GPU texture directly).
		pub(crate) fn download_i420(&self) -> Result<I420, Error> {
			let context = unsafe { self.device.GetImmediateContext() }.map_err(|e| err("GetImmediateContext", e))?;

			// A CPU-readable copy of the source texture's single slice.
			let mut desc = D3D11_TEXTURE2D_DESC::default();
			unsafe { self.texture.GetDesc(&mut desc) };
			desc.ArraySize = 1;
			desc.MipLevels = 1;
			desc.Usage = D3D11_USAGE_STAGING;
			desc.BindFlags = 0;
			desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
			desc.MiscFlags = 0;

			let mut staging: Option<ID3D11Texture2D> = None;
			unsafe {
				self.device
					.CreateTexture2D(&desc, None, Some(&mut staging))
					.map_err(|e| err("CreateTexture2D (staging)", e))?;
			}
			let staging = staging.ok_or_else(|| Error::codec(anyhow::anyhow!("CreateTexture2D returned null")))?;

			unsafe {
				context.CopySubresourceRegion(&staging, 0, 0, 0, 0, &self.texture, 0, None);
			}

			let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
			unsafe {
				context
					.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
					.map_err(|e| err("Map (staging)", e))?;
			}
			let _guard = UnmapGuard {
				context: &context,
				resource: &staging,
			};

			let (w, h) = (self.width as usize, self.height as usize);
			let (cw, ch) = (w / 2, h / 2);
			let pitch = mapped.RowPitch as usize;
			let base = mapped.pData as *const u8;
			// The UV plane begins after the *texture's* Y plane, which spans the
			// allocated height, not the display height. A DXVA decode pool allocates
			// textures at the coded size (e.g. 1088 rows for a 1080p display), so
			// keying the offset off `self.height` would read chroma from inside the
			// still-luma padding rows and produce garbage color.
			let tex_height = desc.Height as usize;

			let mut data = vec![0u8; I420::len(Size::new(self.width, self.height))?];
			let (luma, chroma) = data.split_at_mut(w * h);
			let (u_plane, v_plane) = chroma.split_at_mut(cw * ch);

			// Y plane: h rows of `pitch` bytes, only the first w used.
			for row in 0..h {
				unsafe {
					ptr::copy_nonoverlapping(base.add(row * pitch), luma[row * w..].as_mut_ptr(), w);
				}
			}
			// Interleaved UV plane sits right after the full Y plane, h/2 rows.
			let uv_base = unsafe { base.add(pitch * tex_height) };
			for row in 0..ch {
				let src = unsafe { uv_base.add(row * pitch) };
				for col in 0..cw {
					unsafe {
						u_plane[row * cw + col] = *src.add(col * 2);
						v_plane[row * cw + col] = *src.add(col * 2 + 1);
					}
				}
			}

			Ok(I420 {
				width: self.width,
				height: self.height,
				data,
				color: self.color,
			})
		}

		/// Scale to `width` x `height` on the GPU, staying on this texture's device.
		/// The Windows GPU path used by
		/// [`Frame::resize`](crate::Frame::resize).
		///
		/// Errors rather than falling back, so the caller decides. Two things a
		/// driver can refuse: rendering to NV12 at all (no output view, so no
		/// scale), and an input view over a texture bound only for shader
		/// sampling. [`bind_flags`] asks for render-target and video-encoder
		/// support up front, so both come down to what the driver granted. It
		/// also refuses a resize that keeps one axis, which a video processor
		/// can corrupt ([`Plan::resize`]).
		pub(crate) fn resize(&self, width: u32, height: u32) -> Result<Self, Error> {
			let source = Size::new(self.width, self.height);
			let target = Size::new(width, height);
			let texture = process(&self.device, &self.texture, Plan::resize(source, target, self.color)?)?;
			Ok(Self {
				device: self.device.clone(),
				texture,
				width,
				height,
				color: self.color,
			})
		}
	}

	fn process(device: &ID3D11Device, source: &ID3D11Texture2D, plan: Plan) -> Result<ID3D11Texture2D, Error> {
		let key = ScalerKey {
			device: device.as_raw() as usize,
			plan,
		};
		let scaler = {
			let mut scalers = SCALERS
				.lock()
				.map_err(|_| Error::codec(anyhow::anyhow!("video-processor cache lock poisoned")))?;
			scalers
				.get_or_insert_with(key, || {
					Ok::<_, std::convert::Infallible>(ScalerState::discover(device, plan))
				})
				.expect("processor discovery is infallible")
		};
		let mut state = scaler
			.lock()
			.map_err(|_| Error::codec(anyhow::anyhow!("video processor lock poisoned")))?;
		let result = match &*state {
			ScalerState::Ready(scaler) => scaler.scale(source),
			ScalerState::Unsupported { reason, .. } => {
				return Err(Error::codec(anyhow::anyhow!("GPU processing is unsupported: {reason}")));
			}
		};
		let texture = match result {
			Ok(texture) => texture,
			Err(ScaleError::Unsupported(err)) => {
				*state = ScalerState::Unsupported {
					_device: device.clone(),
					reason: err.to_string(),
				};
				return Err(err);
			}
			Err(ScaleError::Transient(err)) => return Err(err),
		};
		drop(state);
		drop(scaler);
		if let Ok(mut scalers) = SCALERS.lock() {
			scalers.prune();
		}
		Ok(texture)
	}

	/// Whether `device` has refused `plan` before, as [`process`] remembers a
	/// capability failure. Looks without building a processor.
	#[cfg(any(feature = "capture", feature = "render"))]
	fn refused(device: &ID3D11Device, plan: Plan) -> bool {
		let key = ScalerKey {
			device: device.as_raw() as usize,
			plan,
		};
		let Some(scaler) = SCALERS
			.lock()
			.ok()
			.and_then(|scalers| scalers.values.get(&key).cloned())
		else {
			return false;
		};
		scaler
			.lock()
			.is_ok_and(|state| matches!(*state, ScalerState::Unsupported { .. }))
	}

	/// Enough reusable video processors for a large rendition ladder without
	/// retaining every device and scale a long-lived process has ever seen.
	const SCALER_CACHE_CAPACITY: usize = 16;

	/// Building a video processor costs orders of magnitude more than using one,
	/// and `ID3D11VideoContext` is not safe to drive from two threads at once, so
	/// each device and scale gets one serialized processor that its ladder rungs
	/// share.
	static SCALERS: LazyLock<Mutex<Cache<ScalerKey, ScalerState>>> =
		LazyLock::new(|| Mutex::new(Cache::new(SCALER_CACHE_CAPACITY)));

	/// A usable scaler, or a remembered capability failure for this exact key.
	enum ScalerState {
		Ready(Scaler),
		Unsupported {
			/// Keeps the pointer in the cache key unique while this marker exists.
			_device: ID3D11Device,
			reason: String,
		},
	}

	impl ScalerState {
		fn discover(device: &ID3D11Device, plan: Plan) -> Self {
			match Scaler::new(device, plan) {
				Ok(scaler) => Self::Ready(scaler),
				Err(err) => Self::Unsupported {
					_device: device.clone(),
					reason: err.to_string(),
				},
			}
		}
	}

	/// Which device and which scale a cached processor is for.
	///
	/// The device is keyed by pointer because `ID3D11Device` is not hashable. That
	/// is sound only because every cached [`ScalerState`] holds a reference to the
	/// same device: the address cannot be freed and handed to a different device
	/// while an entry keyed on it is alive.
	#[derive(Clone, PartialEq, Eq, Hash)]
	struct ScalerKey {
		device: usize,
		plan: Plan,
	}

	/// One Direct3D11 video processor, configured for a single source and target
	/// size, crop, format and color conversion. Shared by resize and WGC capture.
	struct Scaler {
		/// Keeps the device keying this entry alive, so its address stays unique.
		device: ID3D11Device,
		video: ID3D11VideoDevice,
		context: ID3D11VideoContext,
		enumerator: ID3D11VideoProcessorEnumerator,
		processor: ID3D11VideoProcessor,
		target: Size,
		input_format: DXGI_FORMAT,
	}

	/// Whether a failed scale proves this key unsupported or can succeed later.
	enum ScaleError {
		Unsupported(Error),
		Transient(Error),
	}

	impl Scaler {
		fn new(device: &ID3D11Device, plan: Plan) -> Result<Self, Error> {
			let (source, target) = (plan.source, plan.target);
			let video = device
				.cast::<ID3D11VideoDevice>()
				.map_err(|e| err("query ID3D11VideoDevice", e))?;
			let immediate = unsafe { device.GetImmediateContext() }.map_err(|e| err("GetImmediateContext", e))?;
			let context = immediate
				.cast::<ID3D11VideoContext>()
				.map_err(|e| err("query ID3D11VideoContext", e))?;

			// The frame rates are what a processor uses to decide it should
			// deinterlace or interpolate; matching them says neither.
			let rate = DXGI_RATIONAL {
				Numerator: 30,
				Denominator: 1,
			};
			let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
				InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
				InputFrameRate: rate,
				InputWidth: source.width,
				InputHeight: source.height,
				OutputFrameRate: rate,
				OutputWidth: target.width,
				OutputHeight: target.height,
				Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
			};

			let enumerator = unsafe { video.CreateVideoProcessorEnumerator(&desc) }
				.map_err(|e| err("CreateVideoProcessorEnumerator", e))?;
			let input_format = if plan.bgra {
				DXGI_FORMAT_B8G8R8A8_UNORM
			} else {
				DXGI_FORMAT_NV12
			};
			for (format, required) in [
				(input_format, D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_INPUT),
				(DXGI_FORMAT_NV12, D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_OUTPUT),
			] {
				let support = unsafe { enumerator.CheckVideoProcessorFormat(format) }
					.map_err(|e| err("CheckVideoProcessorFormat", e))?;
				if support & required.0 as u32 == 0 {
					return Err(Error::codec(anyhow::anyhow!(
						"video processor does not support {format:?} as {required:?}"
					)));
				}
			}
			let processor =
				unsafe { video.CreateVideoProcessor(&enumerator, 0) }.map_err(|e| err("CreateVideoProcessor", e))?;

			let full = RECT {
				left: 0,
				top: 0,
				right: plan.picture.width as i32,
				bottom: plan.picture.height as i32,
			};
			let scaled = RECT {
				left: 0,
				top: 0,
				right: target.width as i32,
				bottom: target.height as i32,
			};
			unsafe {
				context.VideoProcessorSetStreamFrameFormat(&processor, 0, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE);
				// Capture crops odd edges; resize maps the entire input picture.
				context.VideoProcessorSetStreamSourceRect(&processor, 0, true, Some(&full));
				context.VideoProcessorSetStreamDestRect(&processor, 0, true, Some(&scaled));
				// Drivers ship denoise and edge enhancement on by default here.
				// This is a resize, not a filter chain, so a rung must not come out
				// looking different from the frame it was scaled from.
				context.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
				let input = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
					_bitfield: plan.input_space(),
				};
				let output = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: plan.space };
				context.VideoProcessorSetStreamColorSpace(&processor, 0, &input);
				context.VideoProcessorSetOutputColorSpace(&processor, &output);
				context.VideoProcessorSetOutputTargetRect(&processor, true, Some(&scaled));
			}

			Ok(Self {
				device: device.clone(),
				video,
				context,
				enumerator,
				processor,
				target,
				input_format,
			})
		}

		/// Blit `source` into a new texture at the target size.
		fn scale(&self, source: &ID3D11Texture2D) -> Result<ID3D11Texture2D, ScaleError> {
			let mut desc = D3D11_TEXTURE2D_DESC::default();
			unsafe { source.GetDesc(&mut desc) };
			if desc.Format != self.input_format {
				return Err(ScaleError::Transient(Error::codec(anyhow::anyhow!(
					"video processor input format changed"
				))));
			}
			let output = alloc(&self.device, self.target.width, self.target.height, DXGI_FORMAT_NV12)
				.map_err(ScaleError::Transient)?;

			let input_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
				FourCC: 0,
				ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
				Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
					Texture2D: D3D11_TEX2D_VPIV {
						MipSlice: 0,
						ArraySlice: 0,
					},
				},
			};
			let mut input: Option<ID3D11VideoProcessorInputView> = None;
			unsafe {
				self.video
					.CreateVideoProcessorInputView(source, &self.enumerator, &input_desc, Some(&mut input))
					.map_err(|e| ScaleError::Unsupported(err("CreateVideoProcessorInputView", e)))?;
			}
			let input =
				input.ok_or_else(|| ScaleError::Unsupported(Error::codec(anyhow::anyhow!("input view is null"))))?;

			let output_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
				ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
				Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
					Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
				},
			};
			let mut view: Option<ID3D11VideoProcessorOutputView> = None;
			unsafe {
				self.video
					.CreateVideoProcessorOutputView(&output, &self.enumerator, &output_desc, Some(&mut view))
					.map_err(|e| ScaleError::Unsupported(err("CreateVideoProcessorOutputView", e)))?;
			}
			let view =
				view.ok_or_else(|| ScaleError::Unsupported(Error::codec(anyhow::anyhow!("output view is null"))))?;

			let streams = [D3D11_VIDEO_PROCESSOR_STREAM {
				Enable: true.into(),
				OutputIndex: 0,
				InputFrameOrField: 0,
				PastFrames: 0,
				FutureFrames: 0,
				ppPastSurfaces: ptr::null_mut(),
				pInputSurface: std::mem::ManuallyDrop::new(Some(input)),
				ppFutureSurfaces: ptr::null_mut(),
				ppPastSurfacesRight: ptr::null_mut(),
				pInputSurfaceRight: std::mem::ManuallyDrop::new(None),
				ppFutureSurfacesRight: ptr::null_mut(),
			}];
			let result = unsafe { self.context.VideoProcessorBlt(&self.processor, &view, 0, &streams) };
			// The stream struct holds the view in a `ManuallyDrop`, so releasing it
			// is ours to do whether or not the blit succeeded.
			// SAFETY: the field is live and read exactly once.
			drop(std::mem::ManuallyDrop::into_inner(unsafe {
				ptr::read(&streams[0].pInputSurface)
			}));
			result.map_err(|e| ScaleError::Transient(err("VideoProcessorBlt", e)))?;

			Ok(output)
		}
	}

	/// A plain single-slice texture on `device`, bound for whatever the driver
	/// supports. Where every frame this module hands out is allocated.
	fn alloc(device: &ID3D11Device, width: u32, height: u32, format: DXGI_FORMAT) -> Result<ID3D11Texture2D, Error> {
		let desc = D3D11_TEXTURE2D_DESC {
			Width: width,
			Height: height,
			MipLevels: 1,
			ArraySize: 1,
			Format: format,
			SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
			Usage: D3D11_USAGE_DEFAULT,
			BindFlags: bind_flags(device, format),
			CPUAccessFlags: 0,
			MiscFlags: 0,
		};

		let mut texture: Option<ID3D11Texture2D> = None;
		unsafe {
			device
				.CreateTexture2D(&desc, None, Some(&mut texture))
				.map_err(|e| err("CreateTexture2D", e))?;
		}
		texture.ok_or_else(|| Error::codec(anyhow::anyhow!("CreateTexture2D returned null")))
	}

	/// Upload packed I420 as an NV12 texture on `device`, the inverse of
	/// [`Texture::download_i420`]. Only the tests need it: every texture in a live
	/// pipeline comes from a producer that already put it on the GPU.
	#[cfg(test)]
	pub(crate) fn upload_i420(device: &ID3D11Device, frame: &I420) -> Result<Texture, Error> {
		let (width, height) = (frame.width, frame.height);
		let texture = alloc(device, width, height, DXGI_FORMAT_NV12)?;

		let (w, h) = (width as usize, height as usize);
		let mut nv12 = vec![0u8; w * h * 3 / 2];
		let (luma, chroma) = nv12.split_at_mut(w * h);
		luma.copy_from_slice(frame.y());
		super::interleave_uv(frame.u(), frame.v(), chroma);

		let context = unsafe { device.GetImmediateContext() }.map_err(|e| err("GetImmediateContext", e))?;
		// Tightly packed, so the row pitch is the width and the depth pitch is
		// the whole buffer.
		unsafe {
			context.UpdateSubresource(
				&texture,
				0,
				None,
				nv12.as_ptr().cast::<c_void>(),
				width,
				nv12.len() as u32,
			);
		}

		Ok(Texture {
			device: device.clone(),
			texture,
			width,
			height,
			color: frame.color,
		})
	}

	/// A synthetic pool surface for the opt-in WGC conversion/encoding tests.
	#[cfg(all(test, feature = "capture"))]
	pub(crate) fn upload_bgra(device: &ID3D11Device, size: Size, pixels: &[u8]) -> ID3D11Texture2D {
		assert_eq!(pixels.len(), size.pixels() as usize * 4);
		let texture = alloc(device, size.width, size.height, DXGI_FORMAT_B8G8R8A8_UNORM).unwrap();
		let context = unsafe { device.GetImmediateContext() }.unwrap();
		unsafe {
			context.UpdateSubresource(
				&texture,
				0,
				None,
				pixels.as_ptr().cast(),
				size.width * 4,
				pixels.len() as u32,
			);
		}
		texture
	}

	/// The Direct3D11 texture behind a Media Foundation sample, and which slice of
	/// it this sample is. Errors if the sample is system-memory backed.
	fn resolve(sample: &IMFSample) -> Result<(ID3D11Texture2D, u32), Error> {
		let buffer = unsafe { sample.GetBufferByIndex(0) }.map_err(|e| err("get sample buffer", e))?;
		let dxgi = buffer
			.cast::<IMFDXGIBuffer>()
			.map_err(|e| err("sample buffer is not a DXGI surface", e))?;

		// GetResource returns a fresh ref (`AddRef`) we take ownership of.
		let mut raw: *mut c_void = ptr::null_mut();
		unsafe {
			dxgi.GetResource(&ID3D11Texture2D::IID, &mut raw)
				.map_err(|e| err("get DXGI resource", e))?;
		}
		let texture = unsafe { ID3D11Texture2D::from_raw(raw) };
		let subresource = unsafe { dxgi.GetSubresourceIndex() }.map_err(|e| err("get subresource index", e))?;
		Ok((texture, subresource))
	}

	/// What a texture of `format` can be bound as on this device: everything a
	/// consumer might want (sampling it in a shader, drawing into it, feeding it to
	/// the hardware encoder) that the driver actually supports for the format.
	///
	/// Asked rather than assumed, because NV12 is exactly the format a driver is
	/// allowed to be picky about, and `CreateTexture2D` fails outright on a flag it
	/// does not support. Whatever comes back, the texture is still copyable and
	/// downloadable, so a bare-bones driver costs a consumer a copy rather than the
	/// frame.
	fn bind_flags(device: &ID3D11Device, format: DXGI_FORMAT) -> u32 {
		let support = unsafe { device.CheckFormatSupport(format) }.unwrap_or_default();
		let supports = |flag: D3D11_FORMAT_SUPPORT| support & flag.0 as u32 != 0;

		let mut flags = 0;
		if supports(D3D11_FORMAT_SUPPORT_SHADER_SAMPLE) {
			flags |= D3D11_BIND_SHADER_RESOURCE.0 as u32;
		}
		if supports(D3D11_FORMAT_SUPPORT_RENDER_TARGET) {
			flags |= D3D11_BIND_RENDER_TARGET.0 as u32;
		}
		if supports(D3D11_FORMAT_SUPPORT_VIDEO_ENCODER) {
			flags |= D3D11_BIND_VIDEO_ENCODER.0 as u32;
		}
		flags
	}

	/// Whether explicit GPU-resize tests can render to an NV12 destination.
	#[cfg(test)]
	pub(crate) fn supports_nv12_render_target(device: &ID3D11Device) -> bool {
		let support = unsafe { device.CheckFormatSupport(DXGI_FORMAT_NV12) }.unwrap_or_default();
		support & D3D11_FORMAT_SUPPORT_RENDER_TARGET.0 as u32 != 0
	}

	struct UnmapGuard<'a> {
		context: &'a ID3D11DeviceContext,
		resource: &'a ID3D11Texture2D,
	}

	impl Drop for UnmapGuard<'_> {
		fn drop(&mut self) {
			unsafe { self.context.Unmap(self.resource, 0) };
		}
	}

	#[cfg(all(test, feature = "capture"))]
	mod tests {
		use super::*;

		#[test]
		#[ignore = "requires a Windows GPU with BGRA-to-NV12 video processing"]
		fn wgc_conversion_crops_odd_edges_and_preserves_color() {
			let device = create_device(None).expect("D3D11 hardware device");
			for size in [Size::new(641, 481), Size::new(1281, 721)] {
				let mut pixels = Vec::with_capacity(size.pixels() as usize * 4);
				for y in 0..size.height {
					for x in 0..size.width {
						// A green odd edge must be cropped, not scaled into the red picture.
						pixels.extend_from_slice(if x + 1 == size.width || y + 1 == size.height {
							&[0, 255, 0, 255]
						} else {
							&[0, 0, 255, 255]
						});
					}
				}
				let source = upload_bgra(&device, size, &pixels);
				let output = Texture::capture(&device, &source, size, None).expect("BGRA to NV12");
				let expected_size = Size::new(size.width & !1, size.height & !1);
				let color = Color::infer(expected_size);
				assert_eq!(Size::new(output.width, output.height), expected_size);
				assert_eq!(output.color, Some(color));
				assert_eq!(output.device.as_raw(), device.as_raw());
				assert_ne!(output.texture.as_raw(), source.as_raw(), "must own the output");

				// Simulate immediate reuse of a WGC pool frame after conversion.
				pixels.fill(0);
				unsafe {
					device.GetImmediateContext().unwrap().UpdateSubresource(
						&source,
						0,
						None,
						pixels.as_ptr().cast(),
						size.width * 4,
						pixels.len() as u32,
					);
				}
				drop(source);
				assert_red(&output.download_i420().unwrap(), color);
				// HD -> SD scaling must keep 709, not infer 601 from the new height.
				let scaled = output.resize(320, 240).expect("NV12 GPU resize");
				assert_eq!(scaled.color, Some(color));
				assert_red(&scaled.download_i420().unwrap(), color);
			}
		}

		#[test]
		#[ignore = "requires a Windows GPU with BGRA-to-NV12 video processing"]
		fn wgc_conversion_scales_to_the_asked_size() {
			let device = create_device(None).expect("D3D11 hardware device");
			let size = Size::new(3072, 1920);
			let source = upload_bgra(&device, size, &[0, 0, 255, 255].repeat(size.pixels() as usize));
			// Two passes halving both axes, two passes halving one, one pass for
			// an axis kept at the picture size, and one pass for less than a
			// halving.
			for scaled in [
				Size::new(641, 360),
				Size::new(640, 960),
				Size::new(640, 1500),
				Size::new(640, 1920),
				Size::new(2000, 1500),
			] {
				let output = Texture::capture(&device, &source, size, Some(scaled)).expect("BGRA to NV12");
				let expected = Size::new(scaled.width & !1, scaled.height & !1);
				let color = Color::infer(expected);
				assert_eq!(Size::new(output.width, output.height), expected);
				assert_eq!(output.color, Some(color));
				assert_red(&output.download_i420().unwrap(), color);
			}
		}

		#[test]
		#[ignore = "requires a Windows GPU with BGRA-to-NV12 video processing"]
		fn a_refused_nv12_pass_skips_the_stage() {
			let device = create_device(None).expect("D3D11 hardware device");
			let key = |plan| ScalerKey {
				device: device.as_raw() as usize,
				plan,
			};
			let (size, target) = (Size::new(2562, 1442), Size::new(640, 360));
			let stage = Plan::capture_stage(size, target);
			assert_ne!(stage, target, "the test needs a two-pass capture");
			let color = Color::infer(target);
			// What `process` remembers when the driver refuses the NV12 pass.
			SCALERS
				.lock()
				.unwrap()
				.get_or_insert_with(key(Plan::resize(stage, target, Some(color)).unwrap()), || {
					Ok::<_, std::convert::Infallible>(ScalerState::Unsupported {
						_device: device.clone(),
						reason: "refused in a test".into(),
					})
				})
				.unwrap();

			let source = upload_bgra(&device, size, &[0, 0, 255, 255].repeat(size.pixels() as usize));
			let output = Texture::capture(&device, &source, size, Some(target)).expect("one-pass fallback");
			assert_eq!(Size::new(output.width, output.height), target);
			assert_red(&output.download_i420().unwrap(), color);
			let staged = key(Plan::capture(size, Some(stage)).unwrap().with_color(color).unwrap());
			assert!(
				!SCALERS.lock().unwrap().values.contains_key(&staged),
				"converted to the stage anyway"
			);
		}

		fn assert_red(frame: &I420, color: Color) {
			assert_eq!(frame.color(), Some(color));
			let expected = color.coefficients().apply([255, 0, 0]);
			let width = frame.width();
			let planes = [
				("Y", frame.y(), width),
				("U", frame.u(), width / 2),
				("V", frame.v(), width / 2),
			];
			for ((name, plane, stride), value) in planes.into_iter().zip(expected) {
				let off = |sample: &u8| sample.abs_diff(value) > 3;
				if let Some(index) = plane.iter().position(off) {
					panic!(
						"{}x{} {color:?}: {name} expected {value}, saw {} at ({}, {}), {} of {} samples off",
						width,
						frame.height(),
						plane[index],
						index as u32 % stride,
						index as u32 / stride,
						plane.iter().filter(|sample| off(sample)).count(),
						plane.len(),
					);
				}
			}
		}

		#[test]
		#[ignore = "Windows GPU workload; reports submission and batch completion, not capture latency"]
		#[expect(
			clippy::disallowed_methods,
			clippy::disallowed_types,
			reason = "the workload measures itself on the host clock"
		)]
		fn wgc_conversion_workload() {
			let device = create_device(None).expect("D3D11 hardware device");
			for size in [Size::new(640, 480), Size::new(1280, 720), Size::new(1920, 1080)] {
				let pixels = [0, 0, 255, 255].repeat(size.pixels() as usize);
				let source = upload_bgra(&device, size, &pixels);
				Texture::capture(&device, &source, size, None)
					.unwrap()
					.download_i420()
					.unwrap();
				let start = std::time::Instant::now();
				let mut output = None;
				for _ in 0..32 {
					output = Some(Texture::capture(&device, &source, size, None).unwrap());
				}
				let submitted = start.elapsed();
				// Mapping the final result fences the preceding ordered GPU blits.
				output.unwrap().download_i420().unwrap();
				eprintln!(
					"WGC {size}: 32 frames, submit={submitted:?}, complete_with_one_readback={:?}",
					start.elapsed()
				);
			}
		}
	}
}

#[cfg(test)]
mod tests {
	/// A conversion that picks a matrix says so; one that only moves samples
	/// around must not.
	///
	/// The distinction decides whether a renderer trusts the frame or guesses
	/// from the resolution, and guessing wrong tints saturated colors (see the
	/// render module's HD test). Labeling everything with the RGB matrix would be
	/// worse than labeling nothing: a 720p camera's BT.709 samples would be
	/// pinned to BT.601 rather than inferring BT.709 correctly.
	#[test]
	fn only_a_real_color_conversion_labels_its_output() {
		use super::I420;
		use crate::{Color, Size};

		let size = Size::new(64, 64);
		let rgba = vec![0u8; size.pixels() as usize * 4];
		let converted = I420::from_rgba(&rgba, size.width * 4, size, crate::Color::infer(size)).expect("rgba to i420");
		assert_eq!(
			converted.color(),
			Some(Color::BT601),
			"an RGB conversion knows the matrix it used"
		);

		// Resampling moves samples around; it does not reinterpret them.
		let resized = converted.resize(Size::new(32, 32)).expect("resize");
		assert_eq!(resized.color(), Some(Color::BT601), "resize preserves the space");

		// A passthrough leaves it open for the consumer to infer.
		let size = Size::new(64, 64);
		let raw = I420::new(size, vec![0; I420::len(size).unwrap()]).expect("i420");
		assert_eq!(raw.color(), None);
		assert_eq!(
			raw.with_color(Color::BT709.with_range(crate::color::Range::Full))
				.color(),
			Some(Color::BT709.with_range(crate::color::Range::Full))
		);
	}

	/// An unlabelled 720p frame means BT.709 to every player. Scaled to 480p it
	/// would read as BT.601, so the resize names the space it came from.
	#[test]
	fn resize_labels_the_space_an_unlabelled_source_implied() {
		use super::{I420, Surface};
		use crate::{Color, Size};

		let hd = Size::new(1280, 720);
		let sd = Size::new(640, 480);
		let raw = Surface::I420(I420::new(hd, vec![0x80; I420::len(hd).unwrap()]).unwrap());
		assert_eq!(raw.color(), None);

		let config = crate::resize::Config::default();
		let scaled = raw.resize(sd, &config).unwrap();
		assert_eq!(scaled.color(), Some(Color::BT709));

		// A labelled source keeps its own label, not the size guess.
		let full = Surface::I420(
			I420::new(hd, vec![0x80; I420::len(hd).unwrap()])
				.unwrap()
				.with_color(Color::BT601.with_range(crate::color::Range::Full)),
		);
		assert_eq!(
			full.resize(sd, &config).unwrap().color(),
			Some(Color::BT601.with_range(crate::color::Range::Full))
		);
	}

	/// V4L2 hands back YUYV already in the camera's color space, so the 4:2:2 ->
	/// 4:2:0 chroma resample must not claim it is BT.601: a 720p camera is
	/// usually BT.709, and mislabeling pins it to the wrong matrix instead of
	/// letting the resolution heuristic get it right.
	#[cfg(all(target_os = "linux", feature = "capture"))]
	#[test]
	fn yuyv_capture_keeps_its_color_space_open() {
		let (width, height) = (1280, 720);
		// YUYV packs two pixels into four bytes.
		let yuyv = vec![0u8; width as usize * height as usize * 2];
		let frame = super::I420::from_yuyv(&yuyv, width * 2, Size::new(width, height)).expect("yuyv to i420");
		assert_eq!(frame.color(), None, "a chroma resample names no color space");
	}

	/// The MJPEG half of camera capture, which the nightly `vivid` lane cannot
	/// reach: the driver offers raw formats only. The fixture is one solid red
	/// 32x16 baseline JPEG, as a UVC camera would send it.
	#[cfg(all(target_os = "linux", feature = "capture"))]
	#[test]
	fn mjpeg_capture_decodes_at_the_negotiated_size() {
		const RED: &[u8] = include_bytes!("frame/test_data/red_32x16.jpg");
		let size = Size::new(32, 16);
		let frame = super::I420::from_mjpeg(RED, size).expect("mjpeg to i420");
		assert_eq!(frame.size(), size);
		let luma = size.pixels() as usize;
		let (u, v) = frame.data()[luma..].split_at(luma / 4);
		assert!(
			u.iter().all(|&u| u < 128) && v.iter().all(|&v| v > 192),
			"red decodes to low U and high V"
		);

		assert!(
			super::I420::from_mjpeg(RED, Size::new(16, 16)).is_err(),
			"size mismatch"
		);
		assert!(
			super::I420::from_mjpeg(&RED[..RED.len() / 2], size).is_err(),
			"truncated"
		);
	}

	/// A real frame from a Sony ZV-E10 (MJPEG-only UVC, 4:2:2, sent without an
	/// end-of-image marker), byte for byte as the V4L2 and PipeWire paths
	/// receive it. Each 80x80 block of the luma, and the mean of each chroma
	/// plane, must match ffmpeg's decode of the same file, so a squashed,
	/// shifted, or torn picture fails. ffmpeg's full-to-limited range scaling
	/// rounds a little higher than the RGB round trip does, up to 4 on a block.
	#[cfg(all(target_os = "linux", feature = "capture"))]
	#[test]
	fn mjpeg_capture_decodes_a_real_camera_frame() {
		const FRAME: &[u8] = include_bytes!("frame/test_data/zv_e10_1280x720.jpg");
		#[rustfmt::skip]
		const FFMPEG_LUMA: [u8; 144] = [
			18, 17, 19, 25, 39, 34, 33, 27, 21, 19, 20, 19, 23, 31, 30, 24,
			18, 18, 20, 24, 29, 26, 35, 28, 56, 21, 36, 25, 27, 30, 31, 27,
			18, 19, 20, 20, 20, 40, 51, 55, 66, 19, 32, 17, 24, 31, 30, 24,
			18, 18, 19, 17, 20, 36, 114, 54, 30, 18, 32, 19, 28, 29, 29, 24,
			17, 18, 17, 18, 19, 48, 121, 69, 39, 20, 26, 21, 23, 26, 20, 22,
			17, 17, 16, 28, 24, 35, 80, 62, 53, 24, 24, 25, 28, 25, 19, 21,
			17, 17, 16, 34, 43, 61, 86, 62, 20, 22, 24, 27, 26, 24, 20, 18,
			19, 18, 16, 21, 38, 27, 54, 30, 18, 18, 24, 20, 22, 19, 17, 20,
			19, 19, 16, 16, 19, 18, 54, 23, 17, 17, 19, 17, 19, 17, 17, 17,
		];
		let size = Size::new(1280, 720);
		let frame = super::I420::from_mjpeg(FRAME, size).expect("camera frame to i420");
		assert_eq!(frame.size(), size);
		let luma = size.pixels() as usize;
		let (width, block) = (1280, 80);
		for (index, want) in FFMPEG_LUMA.iter().enumerate() {
			let (column, row) = (index % 16, index / 16);
			let sum: usize = (0..block)
				.flat_map(|y| (0..block).map(move |x| (row * block + y) * width + column * block + x))
				.map(|offset| usize::from(frame.data()[offset]))
				.sum();
			let got = sum / (block * block);
			assert!(
				got.abs_diff(usize::from(*want)) <= 4,
				"block {column},{row}: {got}, ffmpeg {want}"
			);
		}
		let chroma = luma / 4;
		let mean = |plane: &[u8]| plane.iter().map(|&c| usize::from(c)).sum::<usize>() / chroma;
		let (u, v) = frame.data()[luma..].split_at(chroma);
		assert!(
			mean(u).abs_diff(125) <= 1 && mean(v).abs_diff(133) <= 1,
			"chroma {} {}",
			mean(u),
			mean(v)
		);
	}

	/// A short buffer is rejected at construction rather than panicking later: the
	/// plane splits in `y`/`u`/`v` and the CoreVideo upload both index blindly, so
	/// a public `I420` has to be impossible to build malformed.
	#[test]
	fn i420_new_rejects_a_short_buffer() {
		use super::I420;

		let size = crate::Size::new(64, 32);
		let len = I420::len(size).unwrap();
		assert!(I420::new(size, vec![0; len]).is_ok());
		assert!(I420::new(size, vec![0; len - 1]).is_err());
		assert!(I420::new(size, Vec::new()).is_err());
		// Odd and zero dimensions have no valid 4:2:0 chroma.
		assert!(I420::len(crate::Size::new(63, 32)).is_err());
		assert!(I420::new(crate::Size::new(0, 32), Vec::new()).is_err());
	}

	/// Derived byte counts must fail before allocation when the declared image is
	/// too large for the host address space.
	#[test]
	fn public_pixel_boundaries_reject_overflow() {
		use super::{I420, Surface};

		let huge = crate::Size::new(u32::MAX - 1, u32::MAX - 1);
		assert!(I420::len(huge).is_err());
		assert!(I420::new(huge, Vec::new()).is_err());
		assert!(Surface::rgba(&[], huge).is_err());
	}

	use super::{Frame, I420, Surface};
	use crate::Size;

	/// The counterpart for the RGBA entry point: a buffer that isn't exactly one
	/// frame of the declared size is a caller mistake, not slack to truncate.
	#[test]
	fn surface_rgba_rejects_a_mismatched_buffer() {
		let ok = vec![0x80u8; 64 * 32 * 4];
		assert!(Surface::rgba(&ok, Size::new(64, 32)).is_ok());
		assert!(Surface::rgba(&ok[..ok.len() - 4], Size::new(64, 32)).is_err());
		assert!(Surface::rgba(&ok, Size::new(32, 32)).is_err());
		assert!(Surface::rgba(&ok, Size::new(0, 32)).is_err());
	}

	/// One picture in every packed layout the public conversions take, built
	/// from the same RGB pixels so the three must agree.
	fn packed_layouts(rgb: &[u8]) -> [(&'static str, Vec<u8>); 3] {
		let rgba = rgb
			.as_chunks::<3>()
			.0
			.iter()
			.flat_map(|&[r, g, b]| [r, g, b, 255])
			.collect();
		let bgra = rgb
			.as_chunks::<3>()
			.0
			.iter()
			.flat_map(|&[r, g, b]| [b, g, r, 255])
			.collect();
		[("rgb", rgb.to_vec()), ("rgba", rgba), ("bgra", bgra)]
	}

	fn from_packed(
		layout: &str,
		pixels: &[u8],
		stride: u32,
		size: Size,
		color: crate::Color,
	) -> Result<I420, crate::Error> {
		match layout {
			"rgb" => I420::from_rgb(pixels, stride, size, color),
			"rgba" => I420::from_rgba(pixels, stride, size, color),
			"bgra" => I420::from_bgra(pixels, stride, size, color),
			other => unreachable!("{other}"),
		}
	}

	fn bytes_per_pixel(layout: &str) -> u32 {
		match layout {
			"rgb" => 3,
			_ => 4,
		}
	}

	/// Solid colors land on the textbook 8-bit Y'CbCr values of the requested
	/// space, whatever the layout, and the result is labelled with that space.
	#[test]
	fn packed_rgb_converts_to_the_textbook_values() {
		use crate::Color;
		use crate::color::Range;

		let full = |color: Color| color.with_range(Range::Full);
		let cases: [(Color, [u8; 3], [u8; 3]); 9] = [
			(Color::BT601, [255, 0, 0], [81, 90, 240]),
			(Color::BT601, [0, 255, 0], [145, 54, 34]),
			(Color::BT601, [0, 0, 255], [41, 240, 110]),
			(Color::BT601, [255, 255, 255], [235, 128, 128]),
			(Color::BT601, [0, 0, 0], [16, 128, 128]),
			(Color::BT709, [255, 0, 0], [63, 102, 240]),
			(Color::BT709, [0, 255, 0], [173, 42, 26]),
			(full(Color::BT709), [255, 0, 0], [54, 99, 255]),
			(full(Color::BT601), [255, 255, 255], [255, 128, 128]),
		];
		// Small enough to infer BT.601, so a BT.709 result shows the requested
		// space was used rather than the guess.
		let size = Size::new(8, 4);
		for (color, rgb, expected) in cases {
			let pixels = rgb.repeat(size.pixels() as usize);
			for (layout, packed) in packed_layouts(&pixels) {
				let stride = size.width * bytes_per_pixel(layout);
				let i420 = from_packed(layout, &packed, stride, size, color).unwrap();
				assert_eq!(i420.color(), Some(color), "{layout} label");
				for (plane, (name, want)) in [i420.y(), i420.u(), i420.v()].into_iter().zip([
					("Y", expected[0]),
					("U", expected[1]),
					("V", expected[2]),
				]) {
					for &got in plane {
						assert!(
							got.abs_diff(want) <= 1,
							"{layout} {color:?} {rgb:?}: {name} is {got}, expected {want}"
						);
					}
				}
			}
		}
	}

	/// Each chroma sample covers its whole 2x2 block, not just the top-left
	/// pixel: a block of two red and two blue pixels gets the chroma of their
	/// average, not of red.
	#[test]
	fn packed_rgb_chroma_averages_each_block() {
		use crate::Color;

		let size = Size::new(2, 2);
		let rgb = [255, 0, 0, 0, 0, 255, 0, 0, 255, 255, 0, 0];
		let average = Color::BT601.coefficients().apply([128, 0, 128]);
		for (layout, packed) in packed_layouts(&rgb) {
			let stride = size.width * bytes_per_pixel(layout);
			let i420 = from_packed(layout, &packed, stride, size, Color::BT601).unwrap();
			let got = [i420.u()[0], i420.v()[0]];
			assert!(
				got[0].abs_diff(average[1]) <= 1 && got[1].abs_diff(average[2]) <= 1,
				"{layout}: chroma {got:?}, expected the block average {:?}",
				&average[1..]
			);
		}
	}

	/// A padded row pitch converts the same pixels as a tight one; anything that
	/// is not a whole even-sized picture is refused rather than read short.
	#[test]
	fn packed_rgb_checks_its_geometry() {
		use crate::Color;

		let size = Size::new(6, 4);
		let rgb: Vec<u8> = (0..size.pixels() as usize * 3).map(|i| (i * 7) as u8).collect();
		for (layout, packed) in packed_layouts(&rgb) {
			let bpp = bytes_per_pixel(layout);
			let row = (size.width * bpp) as usize;
			let tight = from_packed(layout, &packed, row as u32, size, Color::BT601).unwrap();

			let pad = 10;
			let padded: Vec<u8> = packed
				.chunks_exact(row)
				.flat_map(|line| line.iter().copied().chain(std::iter::repeat_n(0xee, pad)))
				.collect();
			let strided = from_packed(layout, &padded, (row + pad) as u32, size, Color::BT601).unwrap();
			assert_eq!(strided.data(), tight.data(), "{layout}: padding changed the picture");
			assert!(
				from_packed(
					layout,
					&padded[..padded.len() - pad],
					(row + pad) as u32,
					size,
					Color::BT601
				)
				.is_err(),
				"{layout}: last row without its padding"
			);

			let convert = |pixels: &[u8], stride: usize, size: Size| {
				from_packed(layout, pixels, stride as u32, size, Color::BT601)
			};
			assert!(convert(&packed, row, Size::new(5, 4)).is_err(), "{layout}: odd width");
			assert!(convert(&packed, row, Size::new(6, 3)).is_err(), "{layout}: odd height");
			assert!(convert(&packed, row, Size::new(0, 4)).is_err(), "{layout}: zero width");
			assert!(
				convert(&packed[..packed.len() - 1], row, size).is_err(),
				"{layout}: short buffer"
			);
			assert!(convert(&packed, row - 1, size).is_err(), "{layout}: stride below a row");
		}
	}

	/// A stride below one row is refused before the output is allocated, so a
	/// huge size with an empty buffer errors instead of allocating for it.
	#[test]
	fn packed_rgb_checks_the_stride_before_allocating() {
		let huge = Size::new(u32::MAX - 1, 1 << 31);
		for layout in ["rgb", "rgba", "bgra"] {
			for stride in [0, 1, u32::MAX] {
				assert!(
					from_packed(layout, &[], stride, huge, crate::Color::BT601).is_err(),
					"{layout}: stride {stride} with no pixels"
				);
			}
		}
	}

	/// Converting to I420 and back through [`Surface::to_rgba`] returns a smooth
	/// picture close to what went in, in a space the size would not have
	/// guessed: the label the conversion writes is the one the way back reads.
	#[test]
	fn packed_rgb_round_trips_through_to_rgba() {
		use crate::Color;
		use crate::color::Range;

		let size = Size::new(64, 48);
		// Keep each 2x2 chroma block uniform to isolate matrix and range
		// rounding from the intentional loss of color detail in I420.
		let rgb: Vec<u8> = (0..size.height)
			.flat_map(|y| {
				(0..size.width).flat_map(move |x| {
					let (x, y) = (x / 2, y / 2);
					[(x * 8) as u8, (y * 10) as u8, (255 - x * 4 - y * 2) as u8]
				})
			})
			.collect();
		let full709 = Color::BT709.with_range(Range::Full);
		for color in [Color::BT601, Color::BT709, full709] {
			for (layout, packed) in packed_layouts(&rgb) {
				let stride = size.width * bytes_per_pixel(layout);
				let i420 = from_packed(layout, &packed, stride, size, color).unwrap();
				let back = Surface::I420(i420).to_rgba(&crate::convert::Config::default()).unwrap();
				let mut worst = 0;
				for (src, out) in rgb.as_chunks::<3>().0.iter().zip(back.data().as_chunks::<4>().0) {
					for c in 0..3 {
						worst = worst.max(src[c].abs_diff(out[c]));
					}
				}
				assert!(worst <= 3, "{layout} {color:?}: round trip is off by up to {worst}");
			}
		}
	}

	/// Consuming a CPU surface moves its allocation without dropping the size or
	/// color. A transposed image has the same byte count, so bytes alone could not
	/// preserve which geometry the caller declared.
	#[test]
	fn consuming_i420_preserves_type_metadata_and_allocation() {
		use crate::Color;

		let size = Size::new(64, 32);
		let transposed = Size::new(32, 64);
		assert_eq!(I420::len(size).unwrap(), I420::len(transposed).unwrap());

		let pixels = I420::new(size, vec![0x80; I420::len(size).unwrap()])
			.unwrap()
			.with_color(Color::BT709.with_range(crate::color::Range::Full));
		let allocation = pixels.data().as_ptr();
		let pixels = Surface::I420(pixels).into_i420().unwrap();

		assert_eq!(pixels.size(), size);
		assert_ne!(pixels.size(), transposed);
		assert_eq!(pixels.color(), Some(Color::BT709.with_range(crate::color::Range::Full)));
		assert_eq!(pixels.data().as_ptr(), allocation);
		assert_eq!(pixels.into_data().len(), I420::len(size).unwrap());
	}

	/// CPU I420 is borrowed in place, while a native allocation is downloaded
	/// into owned pixels. Callers can delay either result without confusing the
	/// ownership model.
	#[test]
	fn to_i420_distinguishes_borrowed_and_owned_pixels() {
		use std::borrow::Cow;

		let size = Size::new(64, 32);
		let surface = Surface::I420(I420::new(size, vec![0x80; I420::len(size).unwrap()]).unwrap());
		assert!(matches!(surface.to_i420().unwrap(), Cow::Borrowed(_)));
	}

	#[cfg(target_os = "linux")]
	#[test]
	fn to_i420_owns_downloaded_native_pixels() {
		use std::borrow::Cow;
		use std::sync::Arc;

		use super::{DmaBuf, DmaBufFrame, DmaBufPlane, DrmFormat};

		struct Native(I420);

		impl DmaBufFrame for Native {
			fn export(&self) -> std::io::Result<std::os::fd::OwnedFd> {
				Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
			}

			fn download_i420(&self) -> Result<I420, crate::Error> {
				Ok(self.0.clone())
			}
		}

		let size = Size::new(64, 32);
		let pixels = I420::new(size, vec![0x80; I420::len(size).unwrap()]).unwrap();
		let surface = Surface::DmaBuf(DmaBuf {
			format: DrmFormat::YUV420,
			modifier: 0,
			width: size.width,
			height: size.height,
			planes: vec![DmaBufPlane::new(0, size.width)],
			color: None,
			inner: Arc::new(Native(pixels)),
		});

		assert!(matches!(surface.to_i420().unwrap(), Cow::Owned(_)));
	}

	/// Software decoders may align each plane beyond its visible width. Padding
	/// must not leak into the packed fallback or shift a later row.
	#[test]
	fn decoder_planes_discard_row_padding() {
		let y = [
			1, 2, 3, 4, 200, 201, 202, 5, 6, 7, 8, 203, 204, 205, 9, 10, 11, 12, 206, 207, 208, 13, 14, 15, 16, 209,
			210, 211,
		];
		let u = [21, 22, 220, 221, 23, 24, 222, 223];
		let v = [31, 32, 230, 231, 33, 34, 232, 233];

		let frame = I420::from_planes(&y, &u, &v, 7, 4, Size::new(4, 4)).unwrap();
		assert_eq!(frame.y(), &(1..=16).collect::<Vec<_>>());
		assert_eq!(frame.u(), &[21, 22, 23, 24]);
		assert_eq!(frame.v(), &[31, 32, 33, 34]);

		// The last row may stop at its last sample, but no sooner.
		let size = Size::new(4, 4);
		let trimmed = I420::from_planes(&y[..25], &u[..6], &v[..6], 7, 4, size).unwrap();
		assert_eq!(trimmed.data(), frame.data());
		assert!(I420::from_planes(&y[..24], &u, &v, 7, 4, size).is_err());
		assert!(I420::from_planes(&y, &u, &v[..5], 7, 4, size).is_err());

		let packed = I420::from_planes(frame.y(), frame.u(), frame.v(), 4, 2, size).unwrap();
		assert_eq!(packed.data(), frame.data());
	}

	/// The conversion picks its matrix by resolution, matching what a player
	/// assumes for an untagged stream, and reports the one it used.
	///
	/// The regression: every RGB conversion hardcoded BT.601. A 1080p screen
	/// capture was converted with BT.601, encoded untagged, and decoded with the
	/// BT.709 inverse, which turns pure red into roughly (255, 24, 0). Grays are
	/// unaffected, which is why it survived casual inspection.
	#[test]
	fn rgb_conversion_follows_the_size_heuristic() {
		use yuv::{YuvPlanarImage, yuv420_to_rgba};

		use crate::Color;

		let red = |size: Size| {
			let rgba = [255u8, 0, 0, 255].repeat(size.pixels() as usize);
			I420::from_rgba(&rgba, size.width * 4, size, crate::Color::infer(size)).unwrap()
		};

		// Decode with the matrix a player picks for an untagged stream of this
		// size, and sample the middle of the frame.
		let decode = |i420: &I420| {
			let (w, h) = (i420.width, i420.height);
			let (range, matrix) = Color::infer(Size::new(w, h)).yuv();
			let planar = YuvPlanarImage {
				y_plane: i420.y(),
				y_stride: w,
				u_plane: i420.u(),
				u_stride: w / 2,
				v_plane: i420.v(),
				v_stride: w / 2,
				width: w,
				height: h,
			};
			let mut rgba = vec![0u8; (w * h * 4) as usize];
			yuv420_to_rgba(&planar, &mut rgba, w * 4, range, matrix).unwrap();
			let px = ((h / 2 * w + w / 2) * 4) as usize;
			[rgba[px], rgba[px + 1], rgba[px + 2]]
		};

		for (size, expected) in [
			(Size::new(720, 480), Color::BT601),
			(Size::new(720, 576), Color::BT601),
			(Size::new(1280, 720), Color::BT709),
			(Size::new(1920, 1080), Color::BT709),
		] {
			let i420 = red(size);
			assert_eq!(i420.color(), Some(expected), "{size} reported color");

			// Red survives the round trip at every size. Before the fix the 720p and
			// 1080p cases came back around (255, 24, 0).
			let rgb = decode(&i420);
			assert!(
				rgb[1] <= 2 && rgb[2] <= 2,
				"{size} red came back as {rgb:?}, so the matrix and the label disagree"
			);
		}
	}

	/// The frame's size comes from the surface rather than a field alongside it,
	/// so the two cannot drift apart, and a resize carries the timing across.
	#[test]
	fn frame_size_follows_the_surface() {
		let rgba = vec![0x80u8; 64 * 32 * 4];
		let surface = Surface::rgba(&rgba, Size::new(64, 32)).unwrap();

		let frame = Frame::new(moq_net::Timestamp::from_micros(1234).unwrap(), surface);
		assert_eq!(frame.size(), Size::new(64, 32));

		let scaled = frame
			.resize(Size::new(32, 16), &crate::resize::Config::default())
			.unwrap();
		assert_eq!(scaled.size(), Size::new(32, 16));
		assert_eq!(scaled.timestamp, frame.timestamp);
	}

	/// `into_pixel_buffer` is total: a CPU frame uploads rather than failing, so a
	/// renderer never has to write the upload itself. Software-decoded frames take
	/// this path.
	#[cfg(apple)]
	#[test]
	fn into_pixel_buffer_uploads_a_cpu_frame() {
		use objc2_core_video::{CVPixelBufferGetHeight, CVPixelBufferGetWidth};

		let size = Size::new(64, 32);
		let i420 = I420::new(size, vec![0x80; I420::len(size).unwrap()]).unwrap();
		let frame = Frame::new(moq_net::Timestamp::from_micros(0).unwrap(), Surface::I420(i420));

		let buffer = frame.surface.into_pixel_buffer().expect("upload a CPU frame");
		assert_eq!(CVPixelBufferGetWidth(&buffer.buffer), 64);
		assert_eq!(CVPixelBufferGetHeight(&buffer.buffer), 32);
	}

	/// A gradient I420 frame with structure in every plane, so resize bugs
	/// (plane swaps, stride mistakes) shift the averages measurably.
	pub(super) fn gradient_i420(width: u32, height: u32) -> I420 {
		let (w, h) = (width as usize, height as usize);
		let (cw, ch) = (w / 2, h / 2);
		let mut data = vec![0u8; I420::len(Size::new(width, height)).unwrap()];
		let (y, chroma) = data.split_at_mut(w * h);
		let (u, v) = chroma.split_at_mut(cw * ch);
		for row in 0..h {
			for col in 0..w {
				y[row * w + col] = ((col * 255) / w) as u8;
			}
		}
		for row in 0..ch {
			for col in 0..cw {
				u[row * cw + col] = ((row * 255) / ch) as u8;
				v[row * cw + col] = (((row + col) * 255) / (ch + cw)) as u8;
			}
		}
		I420 {
			width,
			height,
			data,
			color: None,
		}
	}

	/// Mean absolute error between two equal-length planes.
	fn mae(a: &[u8], b: &[u8]) -> u64 {
		assert_eq!(a.len(), b.len());
		a.iter().zip(b).map(|(x, y)| x.abs_diff(*y) as u64).sum::<u64>() / a.len() as u64
	}

	/// The CPU resize follows the source gradients at any downscale factor: a
	/// horizontal luma ramp stays a ramp, and the chroma ramps follow too.
	#[test]
	fn i420_resize_follows_gradients() {
		let src = gradient_i420(320, 240);
		let dst = src.resize(Size::new(128, 96)).unwrap();
		assert_eq!((dst.width, dst.height), (128, 96));

		// Reference: the same gradients sampled at the destination geometry.
		let expected = gradient_i420(128, 96);
		assert!(mae(dst.y(), expected.y()) < 4, "luma ramp drifted");
		assert!(mae(dst.u(), expected.u()) < 4, "u ramp drifted");
		assert!(mae(dst.v(), expected.v()) < 4, "v ramp drifted");
	}

	/// VideoToolbox and the CPU convolution agree on a smooth NV12 gradient.
	/// The result remains a pixel buffer, pinning the residency regression.
	#[cfg(apple)]
	#[test]
	fn pixel_buffer_resize_matches_cpu() {
		let src_i420 = gradient_i420(320, 240);
		let src = Surface::PixelBuffer(nv12_surface(&src_i420));
		let scaled = src
			.resize(Size::new(160, 120), &crate::resize::Config::default())
			.unwrap();
		let Surface::PixelBuffer(scaled) = scaled else {
			panic!("VideoToolbox resize downloaded to the CPU");
		};

		let gpu = scaled.download_i420().unwrap();
		let cpu = src_i420.resize(Size::new(160, 120)).unwrap();

		assert_eq!((gpu.width, gpu.height), (160, 120));
		assert!(mae(gpu.y(), cpu.y()) < 4, "GPU and CPU luma disagree");
		assert!(mae(gpu.u(), cpu.u()) < 4, "GPU and CPU u disagree");
		assert!(mae(gpu.v(), cpu.v()) < 4, "GPU and CPU v disagree");
	}

	/// CPU output downloads a CoreVideo pixel buffer before scaling.
	#[cfg(apple)]
	#[test]
	fn pixel_buffer_resize_can_force_the_cpu() {
		let config = crate::resize::Config {
			output: crate::Output::Cpu,
			..Default::default()
		};
		let source = Surface::PixelBuffer(nv12_surface(&gradient_i420(320, 240)));
		let scaled = source.resize(Size::new(160, 120), &config).unwrap();

		assert!(matches!(scaled, Surface::I420(_)), "CPU resize stayed on the GPU");
	}

	/// The packed-pixel exit is total for a hardware surface and produces the
	/// same image as its CPU representation, including padded CoreVideo rows.
	#[cfg(apple)]
	#[test]
	fn pixel_buffer_converts_to_rgba() {
		let source = gradient_i420(322, 242);
		let expected = Surface::I420(source.clone())
			.to_rgba(&crate::convert::Config::default())
			.unwrap();
		let actual = Surface::PixelBuffer(nv12_surface(&source))
			.to_rgba(&crate::convert::Config::default())
			.unwrap();

		assert_eq!(actual.width(), 322);
		assert_eq!(actual.height(), 242);
		assert_eq!(actual.stride(), 322 * 4);
		assert_eq!(actual.data(), expected.data());
	}

	/// A pixel buffer that claims a larger picture than CoreVideo allocated is
	/// refused rather than read past its planes, and leaves it unlocked.
	#[cfg(apple)]
	#[test]
	fn pixel_buffer_download_refuses_a_size_past_its_planes() {
		let surface = nv12_surface(&gradient_i420(64, 48));
		let oversized = super::apple::PixelBuffer::new(surface.buffer.clone(), 64, 480);
		assert!(oversized.download_i420().is_err());

		// The failed download released its lock, so the buffer still reads.
		assert_eq!(surface.download_i420().unwrap().height, 48);
	}

	#[cfg(apple)]
	use super::apple::nv12_surface;

	/// A Direct3D11 texture stays on the GPU by default.
	#[cfg(target_os = "windows")]
	#[test]
	#[ignore = "D3D11 GPU reproducer; VideoProcessorBlt can hang on affected drivers"]
	fn d3d11_resize_defaults_to_the_gpu() {
		let Ok(device) = super::d3d11::create_device(None) else {
			eprintln!("skipping: no Direct3D11 hardware device");
			return;
		};
		let Ok(texture) = super::d3d11::upload_i420(&device, &gradient_i420(320, 240)) else {
			eprintln!("skipping: driver will not allocate a usable NV12 texture");
			return;
		};
		if !super::d3d11::supports_nv12_render_target(&device) {
			eprintln!("skipping: driver cannot render to NV12");
			return;
		}

		let scaled = Surface::Texture(texture)
			.resize(crate::Size::new(160, 120), &crate::resize::Config::default())
			.unwrap();
		assert!(
			matches!(scaled, Surface::Texture(_)),
			"Direct3D11 resize downloaded to the CPU"
		);
		assert_eq!((scaled.width(), scaled.height()), (160, 120));
	}

	/// Direct3D11 resize can be forced onto the CPU.
	#[cfg(target_os = "windows")]
	#[test]
	fn d3d11_resize_can_force_the_cpu() {
		let Ok(device) = super::d3d11::create_device(None) else {
			eprintln!("skipping: no Direct3D11 hardware device");
			return;
		};
		let Ok(texture) = super::d3d11::upload_i420(&device, &gradient_i420(320, 240)) else {
			eprintln!("skipping: driver will not allocate a usable NV12 texture");
			return;
		};

		let config = crate::resize::Config {
			output: crate::Output::Cpu,
			..Default::default()
		};
		let scaled = Surface::Texture(texture)
			.resize(crate::Size::new(160, 120), &config)
			.unwrap();
		assert!(matches!(scaled, Surface::I420(_)), "Direct3D11 resize ignored CPU mode");
	}

	/// GPU (video processor) and CPU (bilinear convolution) resizes agree on a
	/// smooth gradient, so the scaler is scaling rather than merely not failing.
	/// Runs on real hardware; skips without a Direct3D11 device.
	#[cfg(target_os = "windows")]
	#[test]
	#[ignore = "explicit D3D11 GPU probe; VideoProcessorBlt can hang on affected drivers"]
	fn d3d11_resize_matches_cpu() {
		let Ok(device) = super::d3d11::create_device(None) else {
			eprintln!("skipping: no Direct3D11 hardware device");
			return;
		};
		let source = gradient_i420(320, 240);
		let Ok(texture) = super::d3d11::upload_i420(&device, &source) else {
			eprintln!("skipping: driver will not allocate a usable NV12 texture");
			return;
		};
		if !super::d3d11::supports_nv12_render_target(&device) {
			eprintln!("skipping: driver cannot render to NV12");
			return;
		}

		let gpu = texture.resize(160, 120).unwrap().download_i420().unwrap();
		let cpu = source.resize(crate::Size::new(160, 120)).unwrap();

		assert_eq!((gpu.width, gpu.height), (160, 120));
		assert!(mae(gpu.y(), cpu.y()) < 4, "GPU and CPU luma disagree");
		assert!(mae(gpu.u(), cpu.u()) < 4, "GPU and CPU u disagree");
		assert!(mae(gpu.v(), cpu.v()) < 4, "GPU and CPU v disagree");
	}

	/// A Direct3D11 resize matches an explicit CPU resize row by row, whether it
	/// changes one axis (which the video processor can corrupt, so it takes the
	/// CPU) or both (which stays on the GPU). Luma steps 9 levels a row, so a
	/// doubled or shifted row shows; a solid picture would hide it.
	#[cfg(target_os = "windows")]
	#[test]
	#[ignore = "explicit D3D11 GPU probe; VideoProcessorBlt can hang on affected drivers"]
	fn d3d11_resize_along_one_axis_keeps_every_row() {
		let device = super::d3d11::create_device(None).expect("D3D11 hardware device");
		let source = banded_i420(1920, 1080);
		let texture = super::d3d11::upload_i420(&device, &source).expect("NV12 texture");
		assert!(
			super::d3d11::supports_nv12_render_target(&device),
			"driver cannot render to NV12"
		);
		let surface = Surface::Texture(texture);
		let cpu_config = crate::resize::Config {
			output: crate::Output::Cpu,
			..Default::default()
		};
		for (target, gpu) in [
			(crate::Size::new(640, 1080), false),
			(crate::Size::new(1920, 360), false),
			(crate::Size::new(640, 360), true),
		] {
			let native = surface.resize(target, &crate::resize::Config::default()).unwrap();
			assert_eq!(matches!(native, Surface::Texture(_)), gpu, "{target:?}");
			let cpu = surface.resize(target, &cpu_config).unwrap();
			let (native, cpu) = (native.to_i420().unwrap(), cpu.to_i420().unwrap());
			assert_eq!((native.width, native.height), (target.width, target.height));
			let planes = [
				("Y", native.y(), cpu.y(), target.width),
				("U", native.u(), cpu.u(), target.width / 2),
				("V", native.v(), cpu.v(), target.width / 2),
			];
			for (name, native, cpu, width) in planes {
				let rows = native.chunks(width as usize).zip(cpu.chunks(width as usize));
				for (row, (native, cpu)) in rows.enumerate() {
					assert!(
						mae(native, cpu) < 4,
						"{target:?}: {name} row {row} differs from the CPU"
					);
				}
			}
		}
	}

	/// Luma in a triangle wave down the rows, 9 levels a row with a 48-row
	/// period, and smooth chroma ramps across each axis.
	#[cfg(target_os = "windows")]
	fn banded_i420(width: u32, height: u32) -> I420 {
		let (w, h) = (width as usize, height as usize);
		let (cw, ch) = (w / 2, h / 2);
		let mut data = vec![0u8; I420::len(Size::new(width, height)).unwrap()];
		let (y, chroma) = data.split_at_mut(w * h);
		let (u, v) = chroma.split_at_mut(cw * ch);
		for row in 0..h {
			let phase = row % 48;
			let level = 16 + 9 * phase.min(48 - phase);
			y[row * w..(row + 1) * w].fill(level as u8);
		}
		for row in 0..ch {
			for col in 0..cw {
				u[row * cw + col] = (16 + (col * 224) / cw) as u8;
				v[row * cw + col] = (16 + (row * 224) / ch) as u8;
			}
		}
		I420 {
			width,
			height,
			data,
			color: None,
		}
	}
}

#[cfg(all(test, target_os = "linux"))]
mod external_dmabuf_tests {
	use super::*;
	use std::sync::atomic::{AtomicUsize, Ordering};

	#[test]
	fn external_buffer_retains_lease_and_refuses_cpu_download() {
		struct Guard(Arc<AtomicUsize>);
		impl Drop for Guard {
			fn drop(&mut self) {
				self.0.fetch_add(1, Ordering::SeqCst);
			}
		}
		let released = Arc::new(AtomicUsize::new(0));
		let layout = DmaBufLayout::new(
			DrmFormat::NV12,
			Size::new(4, 2),
			vec![DmaBufPlane::new(0, 4), DmaBufPlane::new(8, 4)],
		);
		let buffer = DmaBuf::new(
			std::fs::File::open("/dev/zero").unwrap().into(),
			layout,
			Guard(released.clone()),
		)
		.unwrap();
		assert!(Surface::DmaBuf(buffer.clone()).to_i420().is_err());
		let export = buffer.export().unwrap();
		drop(buffer);
		assert_eq!(released.load(Ordering::SeqCst), 0);
		drop(export);
		assert_eq!(released.load(Ordering::SeqCst), 1);
	}

	#[test]
	fn external_buffer_refuses_empty_or_zero_stride_planes() {
		for planes in [vec![], vec![DmaBufPlane::new(0, 0)]] {
			let layout = DmaBufLayout::new(DrmFormat::NV12, Size::new(4, 2), planes);
			assert!(DmaBuf::new(std::fs::File::open("/dev/zero").unwrap().into(), layout, ()).is_err());
		}
	}
}

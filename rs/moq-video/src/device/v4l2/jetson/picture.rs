//! Moving pictures between a Jetson's codec buffers, NVMM surfaces, and the CPU.

use std::os::fd::OwnedFd;
use std::sync::Arc;

use kodecs_v4l::m2m::{Component, Layout, Rect};

use super::{Device, Queue, nvbuf};
use crate::frame::{DmaBufFrame, DmaBufLayout, I420};
use crate::{DmaBuf, DmaBufPlane, DrmFormat, Error, Size, Surface};

/// Reads a Jetson decoder's pictures, which are block-linear: the CPU cannot address the tiles,
/// so the VIC copies the visible rectangle of each picture into a pitch-linear NV12 surface
/// through `NvBufSurfTransform`.
///
/// Under [`Output::Native`](crate::Output::Native) each picture is a surface of its own, handed
/// out as a [`DmaBuf`] that the VIC can scale and the Jetson's encoder take without the CPU
/// touching a pixel. Otherwise one surface is reused and read out into I420.
///
/// The surfaces take the colour format `libnvv4l2` gave the decoder's buffers, so the copy moves
/// the stream's samples unchanged; the pool follows the format if a later sequence changes it.
pub(crate) struct Reader {
	lib: &'static nvbuf::Lib,
	visible: Rect,
	native: bool,
	/// Surfaces in the format of the pictures read so far, from the first picture on.
	pool: Option<Arc<nvbuf::Pool>>,
	/// The surface every picture is read out of, when pictures go out as I420.
	scratch: Option<nvbuf::Nvmm>,
}

impl Reader {
	/// A reader for the `visible` part of `device`'s pictures. `native` hands each picture out as
	/// NVMM rather than reading it out.
	pub(crate) fn new(device: &Device, visible: Rect, native: bool) -> Result<Self, Error> {
		let path = device.path().display();
		let lib = nvbuf::lib().ok_or_else(|| {
			Error::codec(anyhow::anyhow!(
				"{path}: block-linear pictures need libnvbufsurface and libnvbufsurftransform"
			))
		})?;
		nvbuf::gpu()
			.map_err(|err| Error::codec(anyhow::anyhow!("{path}: block-linear pictures need the GPU: {err}")))?;
		Ok(Self {
			lib,
			visible,
			native,
			pool: None,
			scratch: None,
		})
	}

	/// Copy the visible picture out of buffer `index`.
	pub(crate) fn read(&mut self, queue: &Queue, index: u32) -> Result<Surface, Error> {
		let fd = queue
			.dmabuf(index, 0)
			.ok_or_else(|| Error::codec(anyhow::anyhow!("a Jetson picture with no DMA-BUF")))?;
		let transform = |err| Error::codec(anyhow::anyhow!("NvBufSurfTransform: {err}"));
		let allocate = |err| Error::codec(anyhow::anyhow!("NvBufSurfaceAllocate: {err}"));
		let format = self
			.lib
			.pooled_format(fd)
			.map_err(|err| Error::codec(anyhow::anyhow!("NvBufSurfaceFromFd: {err}")))?
			.ok_or_else(|| Error::UnsupportedCodec("a Jetson's pictures are read as 8-bit 4:2:0 only".into()))?;
		let pool = match &self.pool {
			Some(pool) if pool.format() == format => pool.clone(),
			_ => {
				let size = Size::new(self.visible.width, self.visible.height);
				let pool = nvbuf::Pool::new(self.lib, size, format);
				self.scratch = None;
				self.pool = Some(pool.clone());
				pool
			}
		};
		if self.native {
			let mut picture = pool.take().map_err(allocate)?;
			picture.fill_from_fd(fd, self.visible).map_err(transform)?;
			return Ok(Surface::DmaBuf(dmabuf(picture)?));
		}
		let scratch = match &mut self.scratch {
			Some(scratch) => scratch,
			None => self.scratch.insert(pool.take().map_err(allocate)?),
		};
		scratch.fill_from_fd(fd, self.visible).map_err(transform)?;
		Ok(Surface::I420(scratch.download_i420()?))
	}
}

/// Hand a pooled surface out as a frame's DMA-BUF.
fn dmabuf(nvmm: nvbuf::Nvmm) -> Result<DmaBuf, Error> {
	let planes = nvmm
		.planes()
		.into_iter()
		.map(|(offset, stride)| DmaBufPlane::new(offset, stride))
		.collect();
	DmaBuf::adopt(
		DmaBufLayout {
			format: DrmFormat::NV12,
			// Pitch-linear, which is what DRM calls linear.
			modifier: 0,
			size: nvmm.size(),
			planes,
			color: None,
		},
		Arc::new(nvmm),
	)
}

/// Where NV12 sits in two planes of their own.
pub(crate) fn semi_planar(y_stride: usize, uv_stride: usize) -> Layout {
	let at = |plane, stride| Component {
		plane,
		offset: 0,
		stride,
	};
	Layout {
		y: at(0, y_stride),
		u: at(1, uv_stride),
		v: None,
	}
}

impl DmaBufFrame for nvbuf::Nvmm {
	fn export(&self) -> std::io::Result<OwnedFd> {
		nvbuf::Nvmm::export(self)
	}

	fn download_i420(&self) -> Result<I420, Error> {
		self.read(|pitch| {
			let planes = [pitch.y, pitch.uv];
			let layout = semi_planar(pitch.y_stride, pitch.uv_stride);
			I420::read_planes(&layout, self.size(), |plane| planes.get(plane).copied())
		})
		.map_err(|err| Error::codec(anyhow::anyhow!("NvBufSurfaceSyncForCpu: {err}")))?
	}

	fn as_any(&self) -> Option<&dyn std::any::Any> {
		Some(self)
	}
}

/// The Jetson surface behind `buffer`, when a Jetson decoder or scaler produced it.
pub(crate) fn nvmm(buffer: &DmaBuf) -> Option<&nvbuf::Nvmm> {
	buffer.producer()
}

/// Scale a Jetson surface to `size` on the VIC, into a new surface.
pub(crate) fn resize(source: &nvbuf::Nvmm, size: Size) -> Result<DmaBuf, Error> {
	let mut scaled = source
		.take_scaled(size)
		.map_err(|err| Error::codec(anyhow::anyhow!("NvBufSurfaceAllocate: {err}")))?;
	scaled
		.fill_from(source)
		.map_err(|err| Error::codec(anyhow::anyhow!("NvBufSurfTransform: {err}")))?;
	dmabuf(scaled)
}

/// Copy a Jetson surface into raw buffer `index` of an encoder's queue on the VIC, when that
/// buffer has the surface's colour format. Returns `false`, writing nothing, when it has another,
/// which the VIC would convert the samples to: see [`nvbuf::Nvmm::copy_to_fd`].
pub(crate) fn write_nvmm(queue: &Queue, index: u32, source: &nvbuf::Nvmm) -> Result<bool, Error> {
	let fd = queue
		.dmabuf(index, 0)
		.ok_or_else(|| Error::codec(anyhow::anyhow!("a Jetson encoder buffer with no DMA-BUF")))?;
	source
		.copy_to_fd(fd)
		.map_err(|err| Error::codec(anyhow::anyhow!("NvBufSurfTransform: {err}")))
}

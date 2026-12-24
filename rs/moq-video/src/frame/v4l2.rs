//! Copying [`I420`] pictures into and out of the buffers of a V4L2 codec.
//!
//! The driver, not the caller, decides a buffer's layout: its own fourcc, stride,
//! and padded height. [`Layout`] works out where that puts each component, and is
//! the only thing consulted here.

use kodecs_v4l::m2m::{Component, Frame, Layout, OutputBuffer};

use super::{I420, deinterleave_uv, interleave_uv};
use crate::{Error, Size};

impl I420 {
	/// Copy the picture into a raw buffer, each component where `layout` puts it.
	pub(crate) fn write_v4l2(&self, buffer: &mut OutputBuffer<'_>, layout: &Layout) -> Result<(), Error> {
		self.write_planes(layout, buffer, |buffer, plane| buffer.plane_mut(plane))
	}

	/// Copy a `size` picture out of a decoded buffer, undoing the driver's `layout`.
	pub(crate) fn read_v4l2(frame: &Frame<'_>, layout: &Layout, size: Size) -> Result<Self, Error> {
		Self::read_planes(layout, size, |plane| frame.plane(plane))
	}

	/// Write into `buffer`, whose planes `plane` borrows by index.
	pub(crate) fn write_planes<B: ?Sized>(
		&self,
		layout: &Layout,
		buffer: &mut B,
		plane: impl for<'a> Fn(&'a mut B, usize) -> Option<&'a mut [u8]>,
	) -> Result<(), Error> {
		let width = self.width as usize;
		let chroma_width = width / 2;

		let mut scatter = |src: &[u8], at: Component, width: usize| {
			let dst = plane(buffer, at.plane).unwrap_or_default();
			for (row, src) in src.chunks_exact(width).enumerate() {
				line_mut(dst, at, row, width)?.copy_from_slice(src);
			}
			Ok::<_, Error>(())
		};
		scatter(self.y(), layout.y, width)?;
		match layout.v {
			Some(at) => {
				scatter(self.u(), layout.u, chroma_width)?;
				scatter(self.v(), at, chroma_width)?;
			}
			None => {
				let dst = plane(buffer, layout.u.plane).unwrap_or_default();
				let (u, v) = (self.u().chunks_exact(chroma_width), self.v().chunks_exact(chroma_width));
				for (row, (u, v)) in u.zip(v).enumerate() {
					interleave_uv(u, v, line_mut(dst, layout.u, row, width)?);
				}
			}
		}
		Ok(())
	}

	/// Read a `size` picture from the planes `plane` returns by index.
	pub(crate) fn read_planes<'a>(
		layout: &Layout,
		size: Size,
		plane: impl Fn(usize) -> Option<&'a [u8]>,
	) -> Result<Self, Error> {
		let (width, height) = (size.width as usize, size.height as usize);
		let chroma_width = width / 2;

		let mut data = vec![0u8; Self::len(size)?];
		let (luma, chroma) = data.split_at_mut(width * height);
		let (u, v) = chroma.split_at_mut(chroma_width * (height / 2));

		let gather = |dst: &mut [u8], at: Component, width: usize| {
			let src = plane(at.plane).unwrap_or_default();
			for (row, dst) in dst.chunks_exact_mut(width).enumerate() {
				dst.copy_from_slice(line(src, at, row, width)?);
			}
			Ok::<_, Error>(())
		};
		gather(luma, layout.y, width)?;
		match layout.v {
			Some(at) => {
				gather(u, layout.u, chroma_width)?;
				gather(v, at, chroma_width)?;
			}
			None => {
				let src = plane(layout.u.plane).unwrap_or_default();
				let chroma = u.chunks_exact_mut(chroma_width).zip(v.chunks_exact_mut(chroma_width));
				for (row, (u, v)) in chroma.enumerate() {
					deinterleave_uv(line(src, layout.u, row, width)?, u, v);
				}
			}
		}
		Self::new(size, data)
	}
}

/// The `width` bytes of one `row` of the component `at`.
fn line(plane: &[u8], at: Component, row: usize, width: usize) -> Result<&[u8], Error> {
	let start = at.offset + row * at.stride;
	plane
		.get(start..start + width)
		.ok_or_else(|| short(plane.len(), start + width))
}

/// [`line`], writable.
fn line_mut(plane: &mut [u8], at: Component, row: usize, width: usize) -> Result<&mut [u8], Error> {
	let len = plane.len();
	let start = at.offset + row * at.stride;
	plane
		.get_mut(start..start + width)
		.ok_or_else(|| short(len, start + width))
}

fn short(len: usize, needed: usize) -> Error {
	Error::codec(anyhow::anyhow!(
		"V4L2 buffer of {len} bytes is too small for the {needed} its format implies"
	))
}

#[cfg(test)]
mod test;

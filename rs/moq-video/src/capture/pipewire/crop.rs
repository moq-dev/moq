use super::{Dequeued, FrameLayout, MetaVideoCrop, VideoFormat, spa};

impl Dequeued<'_> {
	pub(super) fn crop(&self) -> Option<spa::utils::Region> {
		// SAFETY: MetaVideoCrop is a transparent wrapper around spa_meta_region.
		let region = unsafe { self.meta::<MetaVideoCrop>() }?.meta_region();
		region.is_valid().then_some(*region.region())
	}
}

/// The first visible pixel, its byte offset, and the plane layout relative to it.
pub(super) fn apply(
	layout: FrameLayout,
	format: VideoFormat,
	region: spa::utils::Region,
) -> Option<((u32, u32), usize, FrameLayout)> {
	// Keep only complete chroma cells inside both the crop and the buffer.
	// Rounding an odd NV12 origin down would reveal pixels outside the crop.
	let nv12 = format == VideoFormat::NV12;
	let axis = |start: i32, length: u32, limit: u32| {
		let end = (i64::from(start) + i64::from(length)).clamp(0, i64::from(limit)) as u32;
		let start = start.max(0) as u32;
		let start = if nv12 { start.next_multiple_of(2) } else { start };
		let length = end.checked_sub(start)? & !1;
		(length > 0).then_some((start, length))
	};
	let (x, width) = axis(region.position.x, region.size.width, layout.width)?;
	let (y, height) = axis(region.position.y, region.size.height, layout.height)?;
	let bytes = if nv12 { 1 } else { 4 };
	if (x + width).checked_mul(bytes)? > layout.stride {
		return None;
	}
	let offset = (y as usize)
		.checked_mul(layout.stride as usize)?
		.checked_add((x * bytes) as usize)?;
	// Moving down y rows advances NV12 luma by y strides but UV by only y/2.
	Some((
		(x, y),
		offset,
		FrameLayout {
			width,
			height,
			source_height: layout.source_height - y / 2,
			..layout
		},
	))
}

#[cfg(test)]
mod test;

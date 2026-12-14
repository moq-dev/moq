use super::{Dequeued, FrameLayout, VideoFormat, spa};
use spa::pod::{Property, Value};

pub(super) fn offer() -> Vec<u8> {
	let obj = spa::pod::Object {
		type_: spa::utils::SpaTypes::ObjectParamMeta.as_raw(),
		id: spa::param::ParamType::Meta.as_raw(),
		properties: vec![
			Property::new(
				spa::sys::SPA_PARAM_META_type,
				Value::Id(spa::utils::Id(spa::sys::SPA_META_VideoCrop)),
			),
			Property::new(
				spa::sys::SPA_PARAM_META_size,
				Value::Int(size_of::<spa::sys::spa_meta_region>() as i32),
			),
		],
	};
	spa::pod::serialize::PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &Value::Object(obj))
		.expect("serializing a static crop pod cannot fail")
		.0
		.into_inner()
}

impl Dequeued<'_> {
	pub(super) fn crop(&self) -> Option<spa::utils::Region> {
		// SAFETY: PipeWire owns the SPA buffer and metadata until requeue. The
		// lookup checks the payload size and we copy the region before returning.
		unsafe {
			let buffer = (*self.raw).buffer;
			if buffer.is_null() {
				return None;
			}
			let meta = spa::sys::spa_buffer_find_meta_data(
				buffer,
				spa::sys::SPA_META_VideoCrop,
				size_of::<spa::sys::spa_meta_region>(),
			)
			.cast::<spa::sys::spa_meta_region>()
			.as_ref()?;
			let region = meta.region;
			// SPA marks an unused region with a zero dimension.
			(region.size.width != 0 && region.size.height != 0).then_some(region)
		}
	}
}

/// Byte offset and plane layout relative to the first visible pixel.
pub(super) fn apply(
	layout: FrameLayout,
	format: VideoFormat,
	region: spa::utils::Region,
) -> Option<(usize, FrameLayout)> {
	let x = u32::try_from(region.position.x).ok()?;
	let y = u32::try_from(region.position.y).ok()?;
	let width = region.size.width & !1;
	let height = region.size.height & !1;
	if width == 0
		|| height == 0
		|| x.checked_add(region.size.width)? > layout.width
		|| y.checked_add(region.size.height)? > layout.height
	{
		return None;
	}
	let bytes = if format == VideoFormat::NV12 {
		if x % 2 != 0 || y % 2 != 0 {
			return None;
		}
		1
	} else {
		4
	};
	if (x + width).checked_mul(bytes)? > layout.stride {
		return None;
	}
	let offset = (y as usize)
		.checked_mul(layout.stride as usize)?
		.checked_add((x * bytes) as usize)?;
	// Moving down y rows advances NV12 luma by y strides but UV by only y/2.
	Some((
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

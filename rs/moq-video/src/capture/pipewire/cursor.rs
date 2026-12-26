//! Reads the pointer a compositor puts beside each buffer in the portal's
//! metadata cursor mode.
//!
//! A buffer can carry the pointer alone, in which case the compositor flags its
//! pixels as corrupted, so this runs before the frame is looked at. The bitmap
//! comes only when it changes, so the last one stands until then, even across
//! reopens of one session.

use std::sync::Arc;

use spa::pod::{ChoiceValue, Property, Value};
use spa::sys::{spa_meta_bitmap, spa_meta_cursor};
use spa::utils::{Choice, ChoiceEnum, ChoiceFlags};

use super::{Dequeued, spa};
use crate::capture::cursor::{Consumer, Hotspot, Pointer, Position, Producer, Shape, unpremultiply};
use crate::capture::portal::Carried;
use crate::{Error, Size};
use moq_net::Timestamp;

/// The metadata that holds a square cursor image of `side` pixels.
const fn size(side: usize) -> i32 {
	(size_of::<spa_meta_cursor>() + size_of::<spa_meta_bitmap>() + side * side * 4) as i32
}

/// Ask for room for the image. The compositor picks the size: 256 pixels square
/// on KDE and 384 on GNOME.
pub(super) fn offer() -> Vec<u8> {
	let obj = spa::pod::Object {
		type_: spa::utils::SpaTypes::ObjectParamMeta.as_raw(),
		id: spa::param::ParamType::Meta.as_raw(),
		properties: vec![
			Property::new(
				spa::sys::SPA_PARAM_META_type,
				Value::Id(spa::utils::Id(spa::sys::SPA_META_Cursor)),
			),
			Property::new(
				spa::sys::SPA_PARAM_META_size,
				Value::Choice(ChoiceValue::Int(Choice(
					ChoiceFlags::empty(),
					ChoiceEnum::Range {
						default: size(64),
						min: size(1),
						max: size(1024),
					},
				))),
			),
		],
	};
	spa::pod::serialize::PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &Value::Object(obj))
		.expect("serializing a static cursor pod cannot fail")
		.0
		.into_inner()
}

impl Dequeued<'_> {
	/// The cursor metadata, or `None` when the buffer has none.
	pub(super) fn cursor(&self) -> Option<&[u8]> {
		// SAFETY: PipeWire owns the SPA buffer and its metadata until requeue,
		// which needs this wrapper dropped, and `data` holds `size` bytes.
		unsafe {
			let buffer = (*self.raw).buffer.as_ref()?;
			if buffer.metas.is_null() {
				return None;
			}
			let meta = std::slice::from_raw_parts(buffer.metas, buffer.n_metas as usize)
				.iter()
				.find(|meta| meta.type_ == spa::sys::SPA_META_Cursor && !meta.data.is_null())?;
			Some(std::slice::from_raw_parts(meta.data.cast::<u8>(), meta.size as usize))
		}
	}
}

/// The pixels of the producer's buffer that the last frame showed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Region {
	pub x: u32,
	pub y: u32,
	pub size: Size,
}

/// The pointer as the metadata so far describes it.
pub(super) struct Follower {
	producer: Producer,
	/// The hotspot in the producer's buffer, or `None` while the pointer is
	/// hidden or off the stream.
	position: Option<(i32, i32)>,
	/// Holds the shape of the last bitmap, which an earlier open may have received.
	carried: Arc<Carried>,
	/// `None` until the first frame.
	region: Option<Region>,
}

impl Follower {
	/// Start with no pointer, as of `now`, on a node whose earlier opens left
	/// `carried`.
	pub fn new(now: Timestamp, carried: Arc<Carried>) -> (Self, Consumer) {
		let producer = Producer::new(now, None);
		let consumer = producer.consume();
		let follower = Self {
			producer,
			position: None,
			carried,
			region: None,
		};
		(follower, consumer)
	}

	/// Follow the metadata of one buffer.
	pub fn observe(&mut self, now: Timestamp, meta: &[u8]) -> Result<(), Error> {
		let malformed = || Error::codec(anyhow::anyhow!("the compositor sent malformed cursor metadata"));
		// SAFETY: both are plain integers.
		let cursor: spa_meta_cursor = unsafe { read(meta) }.ok_or_else(malformed)?;
		if cursor.id == 0 {
			self.position = None;
		} else {
			self.position = Some((cursor.position.x, cursor.position.y));
			if cursor.bitmap_offset != 0 {
				let meta = meta.get(cursor.bitmap_offset as usize..).ok_or_else(malformed)?;
				// SAFETY: as above.
				let bitmap: spa_meta_bitmap = unsafe { read(meta) }.ok_or_else(malformed)?;
				// PipeWire documents format 0 as no news of the bitmap.
				if bitmap.format != 0 {
					let size = Size::new(bitmap.size.width, bitmap.size.height);
					// Nothing to draw: the compositor hid the pointer.
					let shape = if bitmap.offset == 0 || size.width == 0 || size.height == 0 {
						None
					} else {
						let pixels = pixels(meta, &bitmap)?.ok_or_else(malformed)?;
						let hotspot = Hotspot {
							x: cursor.hotspot.x,
							y: cursor.hotspot.y,
						};
						Shape::visible(size, pixels, hotspot)
					};
					*self.carried.shape.lock().unwrap() = shape;
				}
			}
		}
		self.report(now);
		Ok(())
	}

	/// Follow the part of the buffer that frames show.
	pub fn frame(&mut self, now: Timestamp, region: Region) {
		self.region = Some(region);
		self.report(now);
	}

	fn report(&self, now: Timestamp) {
		let Some(region) = self.region else { return };
		let pointer = self
			.position
			.and_then(|(x, y)| {
				Position::within(
					i64::from(x) - i64::from(region.x),
					i64::from(y) - i64::from(region.y),
					region.size,
				)
			})
			.zip(self.carried.shape.lock().unwrap().clone())
			.map(|(position, shape)| Pointer { shape, position });
		self.producer.update(now, pointer);
	}
}

/// Copy a bitmap's rows out as straight-alpha RGBA, or `None` when they do not
/// fit in `meta`, which starts at `bitmap`.
fn pixels(meta: &[u8], bitmap: &spa_meta_bitmap) -> Result<Option<Vec<u8>>, Error> {
	let swapped = match spa::param::video::VideoFormat::from_raw(bitmap.format) {
		spa::param::video::VideoFormat::RGBA => false,
		spa::param::video::VideoFormat::BGRA => true,
		format => {
			return Err(Error::Unsupported(format!(
				"a {format:?} cursor image from the compositor"
			)));
		}
	};
	let copy = || {
		let row = (bitmap.size.width as usize).checked_mul(4)?;
		let rows = bitmap.size.height as usize;
		let stride = usize::try_from(bitmap.stride).ok().filter(|stride| *stride >= row)?;
		let end = rows.checked_sub(1)?.checked_mul(stride)?.checked_add(row)?;
		let source = meta.get(bitmap.offset as usize..)?.get(..end)?;
		let mut pixels = Vec::with_capacity(row * rows);
		for line in source.chunks(stride) {
			pixels.extend_from_slice(&line[..row]);
		}
		Some(pixels)
	};
	let Some(mut pixels) = copy() else {
		return Ok(None);
	};
	if swapped {
		for pixel in pixels.as_chunks_mut::<4>().0 {
			pixel.swap(0, 2);
		}
	}
	// Compositors paint it like any surface, with premultiplied alpha.
	unpremultiply(&mut pixels);
	Ok(Some(pixels))
}

/// Read a `T` from the start of `bytes`, or `None` when it does not fit.
///
/// # Safety
///
/// Every bit pattern must be a valid `T`.
unsafe fn read<T: Copy>(bytes: &[u8]) -> Option<T> {
	let bytes = bytes.get(..size_of::<T>())?;
	// SAFETY: `bytes` holds a whole `T`, which the caller says any bits make.
	Some(unsafe { bytes.as_ptr().cast::<T>().read_unaligned() })
}

#[cfg(test)]
pub(super) mod test;

use std::mem::offset_of;

use super::*;
use crate::capture::cursor::State;

const HEADER: usize = size_of::<spa_meta_cursor>();
const BITMAP: usize = size_of::<spa_meta_bitmap>();
pub(in crate::capture::pipewire) const RGBA: u32 = spa::sys::SPA_VIDEO_FORMAT_RGBA;

fn bytes<T: Copy>(value: &T) -> &[u8] {
	// SAFETY: only used on the two SPA structs, which are integers without padding.
	unsafe { std::slice::from_raw_parts(std::ptr::from_ref(value).cast(), size_of::<T>()) }
}

fn cursor(id: u32, (x, y): (i32, i32), hotspot: (i32, i32), bitmap_offset: usize) -> spa_meta_cursor {
	spa_meta_cursor {
		id,
		flags: 0,
		position: spa::sys::spa_point { x, y },
		hotspot: spa::sys::spa_point {
			x: hotspot.0,
			y: hotspot.1,
		},
		bitmap_offset: bitmap_offset as u32,
	}
}

pub(in crate::capture::pipewire) fn bitmap(format: u32, width: u32, height: u32, stride: i32) -> spa_meta_bitmap {
	spa_meta_bitmap {
		format,
		size: spa::sys::spa_rectangle { width, height },
		stride,
		offset: BITMAP as u32,
	}
}

/// The metadata of a pointer at `at` whose image is `pixels`.
pub(in crate::capture::pipewire) fn shaped(
	at: (i32, i32),
	hotspot: (i32, i32),
	bitmap: spa_meta_bitmap,
	pixels: &[u8],
) -> Vec<u8> {
	[bytes(&cursor(1, at, hotspot, HEADER)), bytes(&bitmap), pixels].concat()
}

pub(in crate::capture::pipewire) fn moved(at: (i32, i32)) -> Vec<u8> {
	bytes(&cursor(1, at, (0, 0), 0)).to_vec()
}

/// The metadata of a pointer that is hidden or off the stream.
pub(in crate::capture::pipewire) fn hidden() -> Vec<u8> {
	bytes(&cursor(0, (5, 5), (0, 0), 0)).to_vec()
}

fn at(micros: u64) -> Timestamp {
	Timestamp::from_micros(micros).unwrap()
}

fn position(state: &State) -> Option<(u32, u32)> {
	state
		.pointer
		.as_ref()
		.map(|pointer| (pointer.position.x, pointer.position.y))
}

const FRAME: Region = Region {
	x: 0,
	y: 0,
	size: Size { width: 100, height: 50 },
};

const WHITE: [u8; 4] = [255; 4];

#[test]
fn offers_a_range_that_holds_every_compositors_size() {
	let bytes = offer();
	let (rest, value) = spa::pod::deserialize::PodDeserializer::deserialize_any_from(&bytes).unwrap();
	assert!(rest.is_empty());
	let Value::Object(object) = value else {
		panic!("cursor offer is not an object");
	};
	let size = |side: usize| (HEADER + BITMAP + side * side * 4) as i32;
	let Value::Choice(ChoiceValue::Int(Choice(_, ChoiceEnum::Range { default, min, max }))) =
		object.properties[1].value
	else {
		panic!("cursor size is not a range");
	};
	assert!(min <= default && default <= max);
	for side in [1, 256, 384] {
		assert!((min..=max).contains(&size(side)), "{side}");
	}
}

#[test]
fn the_shape_outlives_buffers_that_only_move_or_hide_it() {
	let (mut follower, consumer) = Follower::new(at(0), Arc::default());
	let meta = shaped((10, 20), (3, 4), bitmap(RGBA, 1, 1, 4), &WHITE);
	follower.observe(at(1), &meta).unwrap();
	// The frame's geometry is not known yet.
	assert_eq!(consumer.state().pointer, None);
	follower.frame(at(2), FRAME);
	let state = consumer.state();
	assert_eq!((state.timestamp, position(&state)), (at(2), Some((10, 20))));
	let shape = state.pointer.unwrap().shape;
	assert_eq!(shape.hotspot(), Hotspot { x: 3, y: 4 });

	follower.observe(at(3), &moved((99, 49))).unwrap();
	let state = consumer.state();
	assert_eq!((state.timestamp, position(&state)), (at(3), Some((99, 49))));
	// A move carries no hotspot, so the shape keeps its own.
	assert_eq!(state.pointer.unwrap().shape.hotspot(), shape.hotspot());

	// The pointer left the stream, then came back without its bitmap.
	follower.observe(at(4), &hidden()).unwrap();
	assert_eq!(consumer.state().pointer, None);
	follower.observe(at(5), &moved((5, 6))).unwrap();
	let state = consumer.state();
	assert_eq!(position(&state), Some((5, 6)));
	assert_eq!(state.pointer.unwrap().shape, shape);
}

/// Wayland clients may place their image right of and below the pointer.
#[test]
fn an_image_away_from_the_pointer_has_a_negative_hotspot() {
	let (mut follower, consumer) = Follower::new(at(0), Arc::default());
	follower.frame(at(1), FRAME);
	follower
		.observe(at(2), &shaped((10, 20), (-5, -7), bitmap(RGBA, 1, 1, 4), &WHITE))
		.unwrap();
	let shape = consumer.state().pointer.unwrap().shape;
	assert_eq!(shape.hotspot(), Hotspot { x: -5, y: -7 });
}

#[test]
fn an_empty_or_transparent_bitmap_hides_the_pointer() {
	let empty = spa_meta_bitmap {
		format: RGBA,
		size: spa::sys::spa_rectangle { width: 0, height: 0 },
		stride: 0,
		offset: 0,
	};
	for hidden in [
		shaped((10, 20), (0, 0), empty, &[]),
		shaped((10, 20), (0, 0), bitmap(RGBA, 1, 1, 4), &[0; 4]),
	] {
		let (mut follower, consumer) = Follower::new(at(0), Arc::default());
		follower.frame(at(1), FRAME);
		let visible = shaped((10, 20), (0, 0), bitmap(RGBA, 1, 1, 4), &WHITE);
		follower.observe(at(2), &visible).unwrap();
		assert!(consumer.state().pointer.is_some());
		follower.observe(at(3), &hidden).unwrap();
		assert_eq!(consumer.state().pointer, None);
		// Moving a hidden pointer does not show it.
		follower.observe(at(4), &moved((11, 21))).unwrap();
		assert_eq!(consumer.state().pointer, None);
	}
}

#[test]
fn a_bitmap_without_a_format_leaves_the_shape() {
	let (mut follower, consumer) = Follower::new(at(0), Arc::default());
	follower.frame(at(1), FRAME);
	let visible = shaped((10, 20), (0, 0), bitmap(RGBA, 1, 1, 4), &WHITE);
	follower.observe(at(2), &visible).unwrap();
	let shape = consumer.state().pointer.unwrap().shape;
	let unknown = shaped((11, 21), (0, 0), bitmap(0, 1, 1, 4), &WHITE);
	follower.observe(at(3), &unknown).unwrap();
	let state = consumer.state();
	assert_eq!(position(&state), Some((11, 21)));
	assert_eq!(state.pointer.unwrap().shape, shape);
}

#[test]
fn positions_are_relative_to_the_cropped_frame() {
	let (mut follower, consumer) = Follower::new(at(0), Arc::default());
	let meta = shaped((10, 20), (0, 0), bitmap(RGBA, 1, 1, 4), &WHITE);
	follower.observe(at(1), &meta).unwrap();
	follower.frame(at(2), Region { x: 4, y: 8, ..FRAME });
	assert_eq!(position(&consumer.state()), Some((6, 12)));
	follower.observe(at(3), &moved((3, 20))).unwrap();
	assert_eq!(position(&consumer.state()), None);
	follower.observe(at(4), &moved((103, 57))).unwrap();
	assert_eq!(position(&consumer.state()), Some((99, 49)));
}

#[test]
fn padded_and_swapped_rows_become_straight_rgba() {
	// Two rows of one premultiplied BGRA pixel and four bytes of padding. The
	// last row's padding is not there to read.
	let pixels = [0, 64, 128, 128, 9, 9, 9, 9, 1, 2, 3, 255];
	let format = spa::sys::SPA_VIDEO_FORMAT_BGRA;
	let (mut follower, consumer) = Follower::new(at(0), Arc::default());
	follower.frame(at(1), FRAME);
	follower
		.observe(at(2), &shaped((0, 0), (0, 1), bitmap(format, 1, 2, 8), &pixels))
		.unwrap();
	let shape = consumer.state().pointer.unwrap().shape;
	assert_eq!(shape.image().size(), Size::new(1, 2));
	assert_eq!(shape.image().data(), [255, 128, 0, 128, 3, 2, 1, 255]);
}

#[test]
fn metadata_outside_its_bounds_is_refused() {
	let good = shaped((1, 1), (0, 0), bitmap(RGBA, 2, 2, 8), &[255; 16]);
	let patched = |offset: usize, value: u32| {
		let mut meta = good.clone();
		meta[offset..offset + 4].copy_from_slice(&value.to_ne_bytes());
		meta
	};
	let width = HEADER + offset_of!(spa_meta_bitmap, size);
	let cases = [
		("no header", Vec::new()),
		("short header", good[..HEADER - 1].to_vec()),
		("short bitmap header", good[..HEADER + BITMAP - 1].to_vec()),
		("short pixels", good[..good.len() - 1].to_vec()),
		(
			"bitmap past the end",
			patched(offset_of!(spa_meta_cursor, bitmap_offset), u32::MAX),
		),
		(
			"pixels past the end",
			patched(HEADER + offset_of!(spa_meta_bitmap, offset), u32::MAX),
		),
		("huge width", patched(width, u32::MAX)),
		("huge height", patched(width + 4, u32::MAX)),
		(
			"stride under a row",
			patched(HEADER + offset_of!(spa_meta_bitmap, stride), 7),
		),
		(
			"negative stride",
			patched(HEADER + offset_of!(spa_meta_bitmap, stride), u32::MAX),
		),
	];
	let (mut follower, _consumer) = Follower::new(at(0), Arc::default());
	follower.observe(at(1), &good).unwrap();
	for (name, meta) in cases {
		assert!(follower.observe(at(2), &meta).is_err(), "{name}");
	}
	let format = patched(
		HEADER + offset_of!(spa_meta_bitmap, format),
		spa::sys::SPA_VIDEO_FORMAT_NV12,
	);
	assert!(matches!(follower.observe(at(3), &format), Err(Error::Unsupported(_))));
}
